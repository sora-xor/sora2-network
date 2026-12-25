// This file is part of the SORA network and Polkaswap app.

// Copyright (c) 2020, 2021, Polka Biome Ltd. All rights reserved.
// SPDX-License-Identifier: BSD-4-Clause

// Redistribution and use in source and binary forms, with or without modification,
// are permitted provided that the following conditions are met:

// Redistributions of source code must retain the above copyright notice, this list
// of conditions and the following disclaimer.
// Redistributions in binary form must reproduce the above copyright notice, this
// list of conditions and the following disclaimer in the documentation and/or other
// materials provided with the distribution.
//
// All advertising materials mentioning features or use of this software must display
// the following acknowledgement: This product includes software developed by Polka Biome
// Ltd., SORA, and Polkaswap.
//
// Neither the name of the Polka Biome Ltd. nor the names of its contributors may be used
// to endorse or promote products derived from this software without specific prior written permission.

// THIS SOFTWARE IS PROVIDED BY Polka Biome Ltd. AS IS AND ANY EXPRESS OR IMPLIED WARRANTIES,
// INCLUDING, BUT NOT LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR
// A PARTICULAR PURPOSE ARE DISCLAIMED. IN NO EVENT SHALL Polka Biome Ltd. BE LIABLE FOR ANY
// DIRECT, INDIRECT, INCIDENTAL, SPECIAL, EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING,
// BUT NOT LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES; LOSS OF USE, DATA, OR PROFITS;
// OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY THEORY OF LIABILITY, WHETHER IN CONTRACT,
// STRICT LIABILITY, OR TORT (INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE
// USE OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.

use crate::offchain::val_mint_receipt::ValMintObservation;
use crate::offchain::{
    get_storage_value_or_clear, increment_offchain_metric_u64, set_offchain_metric_u64,
    FinalizedHead, SignedTransactionData,
};
#[cfg(test)]
use crate::requests::LoadIncomingTransactionRequest;
use crate::requests::{
    IncomingMarkAsDoneRequest, IncomingMetaRequestKind, IncomingRequest,
    IncomingTransactionRequestKind, LoadIncomingMetaRequest, LoadIncomingRequest, OffchainRequest,
    OutgoingRequest,
};
use crate::types::{Log, SubstrateBlockLimited};
use crate::{
    Call, Config, Error, Pallet, RequestApprovals, RequestStatuses, Requests, RequestsQueue,
    CONFIRMATION_INTERVAL, MAX_FAILED_SEND_SIGNED_TX_RETRIES, MAX_GET_LOGS_ITEMS,
    MAX_PENDING_TX_BLOCKS_PERIOD, MAX_SUCCESSFUL_SENT_SIGNED_TX_PER_ONCE,
    OUTGOING_APPROVAL_FAILURE_FAILED_SEND_SIGNED_TX, OUTGOING_APPROVAL_FAILURE_FAILED_SIGN,
    OUTGOING_APPROVAL_FAILURE_NO_LOCAL_PEER_KEY, OUTGOING_APPROVAL_FAILURE_SIDECHAIN_RPC_PREFLIGHT,
    RE_HANDLE_TXS_PERIOD, STORAGE_FAILED_PENDING_TRANSACTIONS_KEY, STORAGE_LOCAL_PEER_READY_KEY,
    STORAGE_OUTGOING_APPROVAL_DELAY_START_KEY, STORAGE_OUTGOING_APPROVAL_FAILURES_KEY,
    STORAGE_OUTGOING_PENDING_REQUESTS_KEY, STORAGE_OUTGOING_ZERO_APPROVAL_REQUESTS_KEY,
    STORAGE_PENDING_TRANSACTIONS_KEY, STORAGE_SUB_TO_HANDLE_FROM_HEIGHT_KEY,
    SUBSTRATE_HANDLE_BLOCK_COUNT_PER_BLOCK, SUBSTRATE_MAX_BLOCK_NUM_EXPECTING_UNTIL_FINALIZATION,
    ZERO_APPROVAL_OUTGOING_RETRY_PERIOD,
};
use alloc::string::String;
use alloc::vec::Vec;
use bridge_multisig::MultiChainHeight;
#[cfg(test)]
use codec::Decode;
use codec::Encode;
use frame_support::__private::log::{debug, error, info, trace, warn};
use frame_support::sp_runtime::app_crypto::ecdsa;
use frame_support::sp_runtime::offchain::storage::StorageValueRef;
use frame_support::sp_runtime::traits::{
    IdentifyAccount, One, Saturating, UniqueSaturatedInto, Zero,
};
use frame_support::sp_runtime::RuntimeAppPublic;
use frame_support::traits::Get;
use frame_support::{ensure, fail};
use frame_system::offchain::{AppCrypto, CreateSignedTransaction, Signer};
use rustc_hex::ToHex;
use sp_core::ByteArray;
use sp_core::H256;
use sp_io::hashing::blake2_256;
use sp_std::collections::btree_map::BTreeMap;
use sp_std::collections::btree_set::BTreeSet;

// Revisit learned provider/body limits without retrying a rejected range every other scan.
const LOG_RANGE_LIMIT_RETRY_DELAY_MS: u64 = 30 * 60 * 1000;

#[derive(Debug, Eq, PartialEq)]
enum RequestHandling {
    Handled,
    WaitingForPeerDelay,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum WithdrawalImport {
    Submitted(u64),
    Skipped,
    OtherMethod,
    Deferred,
}

#[cfg(test)]
#[path = "../tests/coverage_offchain_paths.rs"]
mod coverage_paths;

#[cfg(test)]
#[path = "../tests/coverage_offchain_faults.rs"]
mod coverage_faults;

#[cfg(test)]
#[path = "../tests/attacker_attribution.rs"]
mod attacker_attribution;

#[cfg(test)]
#[path = "../tests/withdrawal_logs.rs"]
mod withdrawal_logs;

#[cfg(test)]
#[path = "../tests/val_mint_import.rs"]
mod val_mint_import;

#[path = "withdrawal_backfill.rs"]
mod withdrawal_backfill;

#[path = "val_mint_backfill.rs"]
mod val_mint_backfill;

#[cfg(test)]
#[path = "../tests/withdrawal_backfill.rs"]
mod withdrawal_backfill_tests;

#[cfg(test)]
#[path = "../ocw_only_failed_queue_tests.rs"]
mod ocw_only_failed_queue_tests;

impl<T: Config> Pallet<T> {
    fn pending_multisig_rehandle_key(
        prefix: &str,
        network_id: T::NetworkId,
        call_hash: &[u8; 32],
        sidechain_height: u64,
        timepoint_index: u32,
    ) -> Vec<u8> {
        format!(
            "{}-v2-{:?}-{}-{}-{}",
            prefix,
            network_id,
            call_hash.to_hex::<String>(),
            sidechain_height,
            timepoint_index,
        )
        .into_bytes()
    }

    fn per_network_metric_key(prefix: &str, network_id: T::NetworkId) -> Vec<u8> {
        format!("{}-{:?}", prefix, network_id).into_bytes()
    }

    fn per_network_reason_metric_key(
        prefix: &str,
        network_id: T::NetworkId,
        reason: &str,
    ) -> Vec<u8> {
        format!("{}-{:?}-{}", prefix, network_id, reason).into_bytes()
    }

    fn set_local_peer_ready_metric(network_id: T::NetworkId, is_ready: bool) {
        let key = Self::per_network_metric_key(STORAGE_LOCAL_PEER_READY_KEY, network_id);
        set_offchain_metric_u64(&key, u64::from(is_ready));
    }

    fn record_outgoing_approval_failure(network_id: T::NetworkId, reason: &str) {
        let key = Self::per_network_reason_metric_key(
            STORAGE_OUTGOING_APPROVAL_FAILURES_KEY,
            network_id,
            reason,
        );
        increment_offchain_metric_u64(&key);
    }

    fn outgoing_queue_metrics(network_id: T::NetworkId) -> (u64, u64) {
        RequestsQueue::<T>::get(network_id)
            .into_iter()
            .filter_map(|hash| Requests::<T>::get(network_id, hash).map(|request| (hash, request)))
            .filter(|(_, request)| matches!(request, OffchainRequest::Outgoing(_, _)))
            .fold((0u64, 0u64), |(pending, zero_approval), (hash, _)| {
                let is_pending = RequestStatuses::<T>::get(network_id, &hash)
                    == Some(crate::requests::RequestStatus::Pending);
                let zero_approval_pending =
                    is_pending && RequestApprovals::<T>::get(network_id, &hash).is_empty();
                (
                    pending.saturating_add(u64::from(is_pending)),
                    zero_approval.saturating_add(u64::from(zero_approval_pending)),
                )
            })
    }

    fn update_outgoing_queue_metrics(network_id: T::NetworkId) -> (u64, u64) {
        let (pending_requests, zero_approval_requests) = Self::outgoing_queue_metrics(network_id);
        let pending_key =
            Self::per_network_metric_key(STORAGE_OUTGOING_PENDING_REQUESTS_KEY, network_id);
        set_offchain_metric_u64(&pending_key, pending_requests);
        let zero_approval_key =
            Self::per_network_metric_key(STORAGE_OUTGOING_ZERO_APPROVAL_REQUESTS_KEY, network_id);
        set_offchain_metric_u64(&zero_approval_key, zero_approval_requests);
        (pending_requests, zero_approval_requests)
    }

    pub(crate) fn handled_request_key(network: T::NetworkId, hash: H256) -> String {
        format!(
            "eth-bridge-ocw::handled-request-v2-{:?}-{:?}",
            network, hash
        )
    }

    pub(super) fn reschedule_queued_request(network_id: T::NetworkId, hash: H256) {
        if RequestStatuses::<T>::get(network_id, hash)
            == Some(crate::requests::RequestStatus::Pending)
        {
            let key = Self::handled_request_key(network_id, hash);
            StorageValueRef::persistent(key.as_bytes()).clear();
        }
    }

    fn has_pending_approval_tx(network_id: T::NetworkId, request_hash: H256) -> bool {
        let mut storage = StorageValueRef::persistent(STORAGE_PENDING_TRANSACTIONS_KEY);
        get_storage_value_or_clear::<BTreeMap<H256, SignedTransactionData<T>>>(
            &mut storage,
            "pending transactions",
        )
        .is_some_and(|transactions| {
            transactions.values().any(|tx| {
                matches!(frame_support::traits::IsSubType::<Call<T>>::is_sub_type(&tx.call),
                Some(Call::approve_request { network_id: network, hash, .. })
                    if *network == network_id && *hash == request_hash)
            })
        })
    }

    /// Whether this peer key's signing delay for an outgoing request has passed.
    ///
    /// On the first run eligible to sign with this key, the worker stores its local time in
    /// persistent offchain storage, then signs only after its clock has moved on by
    /// `OutgoingApprovalDelayMs`. Block and transaction timestamps are never consulted, so
    /// nothing on chain can shorten the wait. A start time in the future (the local clock
    /// went backwards) or an unreadable entry restarts the wait instead of blocking signing.
    fn outgoing_approval_delay_elapsed(
        network_id: T::NetworkId,
        request_hash: H256,
        peer: &ecdsa::Public,
    ) -> bool {
        let delay = T::OutgoingApprovalDelayMs::get();
        if delay == 0 {
            return true;
        }
        let now = sp_io::offchain::timestamp().unix_millis();
        let mut key = (
            STORAGE_OUTGOING_APPROVAL_DELAY_START_KEY,
            network_id,
            request_hash,
            peer,
        )
            .encode();
        if network_id == T::GetEthNetworkId::get() {
            if let Some(epoch) = crate::ValMasterRequestEpoch::<T>::get(request_hash) {
                epoch.encode_to(&mut key);
            }
        }
        let timer = StorageValueRef::persistent(&key);
        if let Ok(Some(started_at)) = timer.get::<u64>() {
            if started_at <= now {
                return now - started_at >= delay;
            }
        }
        let started_at = timer.mutate::<u64, (), _>(|stored| match stored {
            Ok(Some(started_at)) if started_at <= now => Ok(started_at),
            _ => Ok(now),
        });
        match started_at {
            Ok(started_at) => now.saturating_sub(started_at) >= delay,
            // Another worker changed the entry meanwhile; look again on the next run.
            Err(_) => false,
        }
    }

    /// Encodes the given outgoing request to Ethereum ABI, then signs the data by off-chain worker's
    /// key and sends the approve as a signed transaction.
    fn handle_outgoing_request(
        network_id: T::NetworkId,
        hash: H256,
        finalized: FinalizedHead<frame_system::pallet_prelude::BlockNumberFor<T>>,
    ) -> Result<RequestHandling, Error<T>> {
        Self::ensure_val_approval_or_settlement(network_id, hash)?;
        let signer = Signer::<T, T::PeerId>::any_account();
        if !signer.can_sign() {
            error!(
                "No local account available for outgoing approval. network_id={:?} request_hash={:?}",
                network_id,
                hash,
            );
            return Err(<Error<T>>::NoLocalAccountForSigning);
        }
        let peers = Self::peers(network_id);
        let mut waiting_for_delay = false;
        let mut found_local_peer_key = false;
        let mut finalized_mismatch = false;
        let mut attempted_submission = false;

        for runtime_key in
            <T::PeerId as AppCrypto<T::Public, T::Signature>>::RuntimeAppPublic::all()
        {
            let ocw_public_raw = runtime_key.to_raw_vec();
            let Ok(ocw_public) = ecdsa::Public::from_slice(&ocw_public_raw) else {
                error!("Failed to parse local bridge peer public key");
                continue;
            };
            let runtime_key: <T::PeerId as AppCrypto<T::Public, T::Signature>>::GenericPublic =
                runtime_key.into();
            let runtime_public: T::Public = runtime_key.into();
            let signer_account = runtime_public.clone().into_account();
            if !peers.contains(&signer_account) {
                continue;
            }
            found_local_peer_key = true;

            let signer = Signer::<T, T::PeerId>::any_account().with_filter(vec![runtime_public]);
            if !signer.can_sign() {
                continue;
            }

            if !Self::outgoing_approval_delay_elapsed(network_id, hash, &ocw_public) {
                waiting_for_delay = true;
                continue;
            }
            let current_number = frame_system::Pallet::<T>::block_number();
            ensure!(
                finalized.number <= current_number
                    && frame_system::BlockHash::<T>::contains_key(finalized.number)
                    && frame_system::Pallet::<T>::block_hash(finalized.number).as_ref()
                        == finalized.hash.as_bytes(),
                Error::<T>::FinalizedApprovalUnavailable
            );
            let message = Self::outgoing_approval_digest(network_id, hash, &signer_account)
                .ok_or(Error::<T>::FinalizedApprovalUnavailable)?;
            // Executive records the worker header hash in System::BlockHash. When the
            // worker is executing at finality, its own state already supplies both checks.
            if finalized.number != current_number
                && Self::finalized_outgoing_approval_digest(
                    finalized.hash,
                    network_id,
                    hash,
                    &signer_account,
                )
                .map_err(|_| Error::<T>::FinalizedApprovalUnavailable)?
                    != Some(message)
            {
                finalized_mismatch = true;
                continue;
            }
            if network_id == T::GetEthNetworkId::get()
                && crate::ValMasterRequestEpoch::<T>::contains_key(hash)
            {
                ensure!(
                    crate::ValMasterDomainChangedAt::<T>::get()
                        .is_some_and(|changed_at| changed_at <= finalized.number),
                    Error::<T>::FinalizedApprovalUnavailable
                );
                let confirmed = Self::confirmed_val_master_block(network_id)
                    .map_err(|_| Error::<T>::FinalizedApprovalUnavailable)?;
                match crate::Requests::<T>::get(network_id, hash) {
                    Some(OffchainRequest::Outgoing(
                        crate::requests::OutgoingRequest::Transfer(_)
                        | crate::requests::OutgoingRequest::AddPeerCompat(_)
                        | crate::requests::OutgoingRequest::RemovePeerCompat(_),
                        _,
                    )) => Self::check_val_reapproval_anchor(network_id, hash, confirmed),
                    Some(OffchainRequest::Outgoing(
                        crate::requests::OutgoingRequest::AddPeer(_)
                        | crate::requests::OutgoingRequest::RemovePeer(_),
                        _,
                    )) => Self::verify_val_master_at(network_id, confirmed),
                    _ => Err(Error::<T>::FinalizedApprovalUnavailable),
                }
                .map_err(|_| Error::<T>::FinalizedApprovalUnavailable)?;
            }
            let Some(signature) =
                sp_io::crypto::ecdsa_sign_prehashed(crate::KEY_TYPE, &ocw_public, &message)
            else {
                error!(
                    "[{:?}] Failed to sign approve payload. network_id={:?} request_hash={:?}",
                    signer_account, network_id, hash,
                );
                continue;
            };
            let signature_params =
                crate::offchain::SignatureParams::from_ecdsa_signature(&signature);
            if !common::eth::is_canonical_ecdsa_signature(&signature.0)
                || Self::recover_prepared_message_signer(
                    &secp256k1::Message::parse(&message),
                    &signature_params,
                )
                .as_ref()
                    != Some(&ocw_public)
            {
                error!(
                    "Keystore returned an invalid outgoing approval for {:?}",
                    hash
                );
                continue;
            }
            let call = Call::approve_request {
                ocw_public,
                hash,
                signature_params,
                network_id,
            };
            match Self::send_signed_transaction(&signer, &call) {
                Some((account, res)) => match res {
                    Ok(_) => {
                        trace!("Signed transaction sent");
                        return Ok(RequestHandling::Handled);
                    }
                    Err(e) => {
                        // A signed transaction exists in the retry cache even if the pool refused it.
                        attempted_submission = true;
                        error!(
                                "[{:?}] Failed in handle_outgoing_transfer. network_id={:?} request_hash={:?} error={:?}",
                                account.id,
                                network_id,
                                hash,
                                e,
                            );
                    }
                },
                None => {
                    error!(
                        "[{:?}] Failed in handle_outgoing_transfer. network_id={:?} request_hash={:?}",
                        signer_account,
                        network_id,
                        hash,
                    );
                }
            }
        }

        if !found_local_peer_key {
            error!(
                "No local bridge peer key available for outgoing approval. network_id={:?} request_hash={:?}",
                network_id,
                hash,
            );
            Self::record_outgoing_approval_failure(
                network_id,
                OUTGOING_APPROVAL_FAILURE_NO_LOCAL_PEER_KEY,
            );
            return Err(Error::<T>::NoLocalAccountForSigning);
        }
        if waiting_for_delay && !attempted_submission {
            return Ok(RequestHandling::WaitingForPeerDelay);
        }
        if finalized_mismatch && !attempted_submission {
            return Err(Error::<T>::FinalizedApprovalUnavailable);
        }
        if !attempted_submission {
            error!(
                "Failed to sign outgoing approval payload. network_id={:?} request_hash={:?}",
                network_id, hash,
            );
            Self::record_outgoing_approval_failure(
                network_id,
                OUTGOING_APPROVAL_FAILURE_FAILED_SIGN,
            );
            return Err(Error::<T>::FailedToSignMessage);
        }
        Self::record_outgoing_approval_failure(
            network_id,
            OUTGOING_APPROVAL_FAILURE_FAILED_SEND_SIGNED_TX,
        );
        Err(Error::<T>::FailedToSendSignedTransaction)
    }

    /// Procedure for handling incoming requests.
    ///
    /// For an incoming request, a premise for its finalization will be block confirmation in PoW
    /// consensus. Since the confirmation is probabilistic, we need to choose a relatively large
    /// number of how many blocks should be mined after a corresponding transaction
    /// (`CONFIRMATION_INTERVAL`).
    ///
    /// An off-chain worker keeps track of already handled requests in local storage.
    fn handle_pending_incoming_requests(
        request: IncomingRequest<T>,
        hash: H256,
    ) -> Result<(), Error<T>> {
        let network_id = request.network_id();
        // TODO (optimization): send results as batch.
        // Load the transaction receipt again to check that it still exists.
        let exists = request.check_existence()?;
        ensure!(exists, Error::<T>::EthTransactionIsFailed);
        Self::send_finalize_incoming_request(hash, request.timepoint(), network_id)
    }

    /// Retire included transactions and rebuild overdue work from the canonical
    /// request queue or confirmed sidechain logs.
    fn handle_substrate_block(
        block: SubstrateBlockLimited,
        current_height: frame_system::pallet_prelude::BlockNumberFor<T>,
    ) -> Result<(), Error<T>>
    where
        T: CreateSignedTransaction<<T as Config>::RuntimeCall>,
    {
        let mut s_pending_txs = StorageValueRef::persistent(STORAGE_PENDING_TRANSACTIONS_KEY);
        if let Some(mut txs) = get_storage_value_or_clear::<BTreeMap<H256, SignedTransactionData<T>>>(
            &mut s_pending_txs,
            "pending transactions",
        ) {
            debug!("Pending txs count: {}", txs.len());
            for ext in block.extrinsics {
                let vec = ext.encode();
                let hash = H256(blake2_256(&vec));
                // Transaction has been finalized, remove it from pending txs.
                txs.remove(&hash);
            }
            let mut rescheduled = 0;
            let mut failed_txs_tmp = Vec::new();
            let txs = txs
                .into_iter()
                .filter_map(|(hash, tx)| {
                    if tx.submitted_at.is_some_and(|height| {
                        current_height
                            <= height.saturating_add(
                                SUBSTRATE_MAX_BLOCK_NUM_EXPECTING_UNTIL_FINALIZATION.into(),
                            )
                    }) || rescheduled >= MAX_SUCCESSFUL_SENT_SIGNED_TX_PER_ONCE
                    {
                        return Some((hash, tx));
                    }
                    rescheduled += 1;
                    // A failed submission may be rebuilt with a new extrinsic hash.
                    // Count consecutive failures against the underlying call.
                    let counter_key = tx.retry_counter_key();
                    let mut storage = StorageValueRef::persistent(&counter_key);
                    if tx.submitted_at.is_none() {
                        let retries = storage.get::<u16>().ok().flatten().unwrap_or_default();
                        if retries >= MAX_FAILED_SEND_SIGNED_TX_RETRIES {
                            storage.clear();
                            failed_txs_tmp.push(tx);
                            return None;
                        }
                        storage.set(&retries.saturating_add(1));
                    } else {
                        storage.clear();
                    }
                    tx.reschedule();
                    None
                })
                .collect::<BTreeMap<_, _>>();
            if !failed_txs_tmp.is_empty() {
                let mut s_failed_pending_txs =
                    StorageValueRef::persistent(STORAGE_FAILED_PENDING_TRANSACTIONS_KEY);
                let mut failed_txs = get_storage_value_or_clear::<
                    BTreeMap<H256, SignedTransactionData<T>>,
                >(
                    &mut s_failed_pending_txs, "failed pending transactions"
                )
                .unwrap_or_default();
                for tx in failed_txs_tmp {
                    failed_txs.insert(tx.extrinsic_hash, tx);
                }
                s_failed_pending_txs.set(&failed_txs);
            }
            s_pending_txs.set(&txs);
        }
        Ok(())
    }

    /// Retry through the worker that originally collected the evidence. Saved calls
    /// can outlive a reorganization, a registry change, or a recovery policy change.
    pub(crate) fn reschedule_incoming_call(call: &crate::Call<T>) {
        let (network_id, hash) = match call {
            crate::Call::register_incoming_request { incoming_request } => {
                (incoming_request.network_id(), incoming_request.replay_key())
            }
            crate::Call::finalize_incoming_request { network_id, hash }
            | crate::Call::abort_request {
                network_id, hash, ..
            } => (*network_id, *hash),
            crate::Call::import_incoming_request {
                load_incoming_request,
                incoming_request_result,
                ..
            } => {
                let network = load_incoming_request.network_id();
                let hash = load_incoming_request.hash();
                if let MultiChainHeight::Sidechain(height) =
                    load_incoming_request.timepoint().height
                {
                    if let (
                        LoadIncomingRequest::Meta(load, _),
                        Ok(IncomingRequest::MarkAsDone(mark)),
                    ) = (load_incoming_request, incoming_request_result)
                    {
                        if load.kind == IncomingMetaRequestKind::MarkAsDone
                            && load.hash == mark.outgoing_request_hash
                            && network == mark.network_id
                            && load.timepoint == mark.timepoint
                            && mark.at_height == height
                            && Self::registered_val_mint(network, mark.outgoing_request_hash)
                                .is_ok_and(|v| v.is_some())
                        {
                            Self::remember_val_mint_retry(network, height);
                            return;
                        }
                    }
                    let retry_scanner = match load_incoming_request {
                        LoadIncomingRequest::DepositLog(load, pos)
                        | LoadIncomingRequest::LegacyDepositLog(load, pos, _) => {
                            if Self::validate_deposit_import(
                                load_incoming_request,
                                incoming_request_result,
                            )
                            .is_err()
                            {
                                return;
                            }
                            let kind = if pos.index == pos.first {
                                IncomingTransactionRequestKind::Transfer
                            } else {
                                IncomingTransactionRequestKind::TransferAt(pos.index)
                            };
                            if matches!(
                                Requests::<T>::get(network, hash),
                                Some(OffchainRequest::LoadIncoming(LoadIncomingRequest::Transaction(hint)))
                                    if hint.hash == load.hash && hint.kind == kind && hint.network_id == network
                                    && matches!(hint.timepoint.height, MultiChainHeight::Thischain(_))
                                    && RequestStatuses::<T>::get(network, hash) == Some(crate::requests::RequestStatus::Pending)
                            ) {
                                // A public hint may target the VAL master outside the bridge
                                // scanner's filter. Reopen the original queue item so the
                                // worker reads the receipt again and checks confirmation depth.
                                Self::reschedule_queued_request(network, hash);
                                return;
                            }
                            Self::should_import_deposit_log(network, load.hash, *pos)
                        }
                        _ => Self::should_import_sidechain_transaction(network, hash),
                    };
                    if retry_scanner {
                        let key = crate::eth_scan_cursor_key(network);
                        let cursor = StorageValueRef::persistent(&key);
                        // A retry can rewind a valid cursor. It cannot repair a
                        // corrupt cursor or supply the audited recovery starting point.
                        let rewind = match Self::eth_scan_cursor(network) {
                            Ok(Some(from)) => from > height,
                            Ok(None) => {
                                !sp_io::storage::exists(common::recovery::POLICY_STORAGE_KEY)
                            }
                            Err(_) => false,
                        };
                        if rewind {
                            cursor.set(&height);
                        }
                    }
                    return;
                }
                (network, hash)
            }
            _ => return,
        };
        Self::reschedule_queued_request(network_id, hash);
    }

    /// Handles a special case of an incoming request - marking as done.
    ///
    /// V2 VAL requests require the scanner’s sidechain position and mint evidence.
    /// Other requests use their established on-chain completion check.
    fn handle_mark_as_done_incoming_request(
        pre_request: LoadIncomingMetaRequest<T>,
        pre_request_hash: H256,
    ) -> Result<(), Error<T>> {
        let network_id = pre_request.network_id;
        let at_height = Self::load_current_height(network_id)?;
        let timepoint = pre_request.timepoint;
        let request = IncomingRequest::MarkAsDone(IncomingMarkAsDoneRequest {
            outgoing_request_hash: pre_request.hash,
            initial_request_hash: pre_request_hash,
            author: pre_request.author,
            at_height,
            timepoint,
            network_id,
        });
        let is_used = request.check_existence()?;
        ensure!(is_used, Error::<T>::RequestNotFinalizedOnSidechain);
        Self::send_register_incoming_request(request, timepoint, network_id)
    }

    /// Load incoming evidence or finalize an incoming request already in the native queue.
    fn handle_offchain_request(request: OffchainRequest<T>) -> Result<RequestHandling, Error<T>> {
        crate::recovery::ensure_request_active::<T>(&request)?;
        debug!("Handling request: {:?}", request.hash());
        match request {
            OffchainRequest::LoadIncoming(request) => {
                let network_id = request.network_id();
                let timepoint = request.timepoint();
                match request {
                    LoadIncomingRequest::Transaction(load)
                        if matches!(
                            load.kind,
                            IncomingTransactionRequestKind::Transfer
                                | IncomingTransactionRequestKind::TransferAt(_)
                        ) =>
                    {
                        let receipt = Self::load_incoming_receipt(&load)?;
                        Self::handle_deposit_hint(receipt, load)
                    }
                    // Full log imports are registered and finalized atomically by the bridge multisig.
                    LoadIncomingRequest::DepositLog(..)
                    | LoadIncomingRequest::LegacyDepositLog(..) => {
                        Err(Error::<T>::FinalizedApprovalUnavailable)
                    }
                    LoadIncomingRequest::Transaction(load)
                        if load.kind.peer_change_direction().is_some() =>
                    {
                        return Err(Error::<T>::JsonDeserializationError);
                    }
                    LoadIncomingRequest::Transaction(request)
                    | LoadIncomingRequest::PeerChange(request, _)
                    | LoadIncomingRequest::GovernedPeerChange(request, _) => {
                        let tx_hash = request.hash;
                        let kind = request.kind;
                        debug!("Loading approved tx {}", tx_hash);
                        ensure!(
                            kind != IncomingTransactionRequestKind::TransferXOR
                                || !crate::migration::is_legacy_ethereum_xor_decommissioned::<T>(),
                            Error::<T>::DeprecatedLegacyXor
                        );
                        let tx = Self::load_incoming_receipt(&request)?;
                        let mut incoming_request = Self::parse_incoming_request(tx, request)?;
                        // Legacy path kept for already queued requests before decommission. New
                        // `TransferXOR` pre-requests are blocked in `request_from_sidechain`.
                        if kind == IncomingTransactionRequestKind::TransferXOR {
                            if let IncomingRequest::Transfer(transfer) = &mut incoming_request {
                                ensure!(
                                    transfer.asset_id == common::XOR.into(),
                                    Error::<T>::ExpectedXORTransfer
                                );
                            } else {
                                fail!(Error::<T>::ExpectedXORTransfer)
                            }
                        }
                        Self::send_register_incoming_request(
                            incoming_request,
                            timepoint,
                            network_id,
                        )
                    }
                    LoadIncomingRequest::Meta(request, hash) => {
                        let kind = request.kind;
                        match kind {
                            IncomingMetaRequestKind::MarkAsDone => {
                                Self::handle_mark_as_done_incoming_request(request, hash)
                            }
                            IncomingMetaRequestKind::CancelOutgoingRequest => {
                                let tx_hash = request.hash;
                                let tx = Self::load_tx_receipt(tx_hash, network_id)?;
                                let incoming_request =
                                    Self::parse_cancel_incoming_request(tx, request, hash)?;
                                Self::send_register_incoming_request(
                                    incoming_request,
                                    timepoint,
                                    network_id,
                                )
                            }
                        }
                    }
                }
            }
            // Outgoing signatures require the queue's trusted network/key and finalized head.
            OffchainRequest::Outgoing(_, _) => Err(Error::<T>::ExpectedIncomingRequest),
            OffchainRequest::Incoming(request, hash) => {
                Self::handle_pending_incoming_requests(request, hash)
            }
        }
        .map(|()| RequestHandling::Handled)
    }

    pub(crate) fn eth_scan_cursor(network: T::NetworkId) -> Result<Option<u64>, Error<T>> {
        sp_io::offchain::local_storage_get(
            sp_core::offchain::StorageKind::PERSISTENT,
            &crate::eth_scan_cursor_key(network),
        )
        .map(|bytes| {
            <[u8; 8]>::try_from(bytes.as_slice())
                .map(u64::from_le_bytes)
                .map_err(|_| Error::<T>::ReadStorageError)
        })
        .transpose()
    }

    fn log_timepoint(
        log: &Log,
        confirmed_range: core::ops::RangeInclusive<u64>,
    ) -> Result<(u64, crate::Timepoint<T>), Error<T>> {
        let at_height = log
            .block_number
            .ok_or(Error::<T>::EthTransactionIsPending)?
            .as_u64();
        ensure!(
            confirmed_range.contains(&at_height),
            Error::<T>::JsonDeserializationError
        );
        let transaction_index = log
            .transaction_index
            .ok_or(Error::<T>::EthTransactionIsPending)?
            .as_u64();
        let transaction_index =
            u32::try_from(transaction_index).map_err(|_| Error::<T>::InvalidUint)?;
        let timepoint =
            bridge_multisig::Pallet::<T>::sidechain_timepoint(at_height, transaction_index);
        Ok((at_height, timepoint))
    }

    fn import_deposit_log(
        log: &Log,
        network_id: T::NetworkId,
        confirmed_range: core::ops::RangeInclusive<u64>,
        attribute_sender: bool,
        imported_deposits: &mut BTreeSet<H256>,
        receipt_cache: &mut Option<super::deposits::DepositReceipt>,
    ) -> Result<Option<u64>, Error<T>> {
        if Self::ensure_known_contract(log.address.0.into(), network_id).is_err() {
            return Ok(None);
        }
        if Self::parse_deposit_event_from_known_contract(network_id, log).is_err() {
            return Ok(None);
        }
        let tx = H256(
            log.transaction_hash
                .ok_or(Error::<T>::EthTransactionIsPending)?
                .0,
        );
        // Raw legacy failures and unauthenticated remnants cannot release any log
        // in this transaction, including siblings. A completed historical transfer
        // still needs its receipt to establish exactly which event was paid.
        if !Self::should_import_sidechain_transaction(network_id, tx)
            && !crate::DepositFirstLog::<T>::contains_key(network_id, tx)
            && Self::legacy_deposit_transfer(network_id, tx).is_none()
        {
            return Ok(None);
        }
        Self::log_timepoint(log, confirmed_range)?;
        if receipt_cache
            .as_ref()
            .is_none_or(|batch| batch.transaction() != tx)
        {
            let receipt = Self::load_transfer_receipt(tx, network_id)?;
            *receipt_cache = Some(
                Self::deposit_receipt(receipt, network_id, tx)
                    .map_err(|_| Error::<T>::JsonDeserializationError)?,
            );
        }
        let batch = receipt_cache
            .as_mut()
            .ok_or(Error::<T>::JsonDeserializationError)?;
        let position = batch.observed::<T>(log)?;
        let key = position.replay_key(tx);
        if imported_deposits.contains(&key) {
            return Ok(None);
        }
        let height = Self::submit_receipt_deposit(batch, position, network_id, attribute_sender)?;
        imported_deposits.insert(key);
        Ok(height)
    }

    fn import_withdrawal_log(
        log: &Log,
        network_id: T::NetworkId,
        confirmed_range: core::ops::RangeInclusive<u64>,
        imported_withdrawals: &mut BTreeSet<H256>,
    ) -> Result<Option<u64>, Error<T>> {
        match Self::observe_withdrawal_log(log, network_id, confirmed_range, imported_withdrawals)?
        {
            WithdrawalImport::Submitted(height) => Ok(Some(height)),
            WithdrawalImport::Skipped | WithdrawalImport::OtherMethod => Ok(None),
            WithdrawalImport::Deferred => Err(Error::<T>::FinalizedApprovalUnavailable),
        }
    }

    fn observe_withdrawal_log(
        log: &Log,
        network_id: T::NetworkId,
        confirmed_range: core::ops::RangeInclusive<u64>,
        imported_withdrawals: &mut BTreeSet<H256>,
    ) -> Result<WithdrawalImport, Error<T>> {
        if log.is_removed()
            || log.topics.as_slice() != [crate::types::H256(crate::WITHDRAWAL_TOPIC.0)]
        {
            return Ok(WithdrawalImport::Skipped);
        }
        let Ok(bytes) = <[u8; 32]>::try_from(log.data.0.as_slice()) else {
            return Ok(WithdrawalImport::Skipped);
        };
        // Hashi emits the native outgoing hash as the sole non-indexed argument.
        let outgoing_hash = H256(bytes);
        if imported_withdrawals.contains(&outgoing_hash) {
            return Ok(WithdrawalImport::Skipped);
        }
        let Some(OffchainRequest::Outgoing(OutgoingRequest::Transfer(transfer), stored_hash)) =
            Requests::<T>::get(network_id, outgoing_hash)
        else {
            return Ok(WithdrawalImport::Skipped);
        };
        let val_mint = transfer.uses_legacy_master_contract_path();
        let emitter = if val_mint {
            if stored_hash != outgoing_hash
                || transfer.network_id != network_id
                || !crate::ValMasterRequestEpoch::<T>::contains_key(outgoing_hash)
            {
                return Ok(WithdrawalImport::Skipped);
            }
            let Some(master) = Self::val_mint_scan_master(network_id) else {
                return Ok(WithdrawalImport::Skipped);
            };
            master
        } else {
            Self::bridge_contract_address(network_id)
        };
        if log.address.0 != emitter.0 {
            return Ok(WithdrawalImport::Skipped);
        }
        let (at_height, timepoint) = Self::log_timepoint(log, confirmed_range)?;
        let meta = LoadIncomingMetaRequest::new(
            transfer.from.clone(),
            outgoing_hash,
            timepoint,
            IncomingMetaRequestKind::MarkAsDone,
            network_id,
        );
        let OffchainRequest::LoadIncoming(load) = OffchainRequest::load_incoming_meta(meta) else {
            unreachable!("load_incoming_meta constructs a LoadIncoming request")
        };
        // Manual and scanned acknowledgements share eligibility and recovery checks.
        if load.validate().is_err() || RequestStatuses::<T>::contains_key(network_id, load.hash()) {
            return Ok(WithdrawalImport::Skipped);
        }

        if val_mint {
            match Self::val_mint_log_matches(network_id, log, &transfer)? {
                ValMintObservation::Mint => {}
                ValMintObservation::OtherMethod => return Ok(WithdrawalImport::OtherMethod),
                ValMintObservation::Defer => return Ok(WithdrawalImport::Deferred),
            }
        } else {
            let tx_hash = log
                .transaction_hash
                .ok_or(Error::<T>::EthTransactionIsPending)?;
            let receipt = Self::load_transfer_receipt(H256(tx_hash.0), network_id)?;
            ensure!(
                receipt.status == Some(1u64.into())
                    && log.block_hash.is_some()
                    && log.log_index.is_some()
                    && receipt.block_hash == log.block_hash
                    && receipt.block_number == log.block_number
                    && Some(receipt.transaction_index) == log.transaction_index
                    && receipt
                        .logs
                        .iter()
                        .any(|event| !event.is_removed() && event.same_event(log)),
                Error::<T>::JsonDeserializationError
            );
        }

        let incoming = IncomingRequest::MarkAsDone(IncomingMarkAsDoneRequest {
            outgoing_request_hash: outgoing_hash,
            initial_request_hash: load.hash(),
            author: transfer.from,
            at_height,
            timepoint,
            network_id,
        });
        Self::send_import_incoming_request(load, Ok(incoming), network_id)?;
        imported_withdrawals.insert(outgoing_hash);
        Ok(WithdrawalImport::Submitted(at_height))
    }

    fn val_mint_log_matches(
        network: T::NetworkId,
        log: &Log,
        transfer: &crate::requests::OutgoingTransfer<T>,
    ) -> Result<ValMintObservation, Error<T>> {
        let hash = H256(
            log.transaction_hash
                .ok_or(Error::<T>::EthTransactionIsPending)?
                .0,
        );
        let receipt = Self::load_transfer_receipt(hash, network)?;
        let block = log.block_hash.ok_or(Error::<T>::EthTransactionIsPending)?;
        let index = log
            .transaction_index
            .ok_or(Error::<T>::EthTransactionIsPending)?;
        let tx = Self::eth_json_rpc_request(
            "eth_getTransactionByBlockHashAndIndex",
            &(block, index),
            network,
        )?;
        Self::verify_val_mint_receipt(network, log, transfer, &tx, &receipt)
    }

    /// Each peer rechecks a V2 mint at the sidechain position carried by the
    /// acknowledgement. A successful call to a different method can also set used(hash).
    pub(crate) fn mark_as_done_exists(
        mark: &IncomingMarkAsDoneRequest<T>,
    ) -> Result<bool, Error<T>> {
        let network = mark.network_id;
        let hash = mark.outgoing_request_hash;
        if let Some(transfer) = Self::registered_val_mint(network, hash)? {
            return Self::reobserve_val_mint(mark, &transfer).map_err(|error| {
                if error.should_retry() {
                    error
                } else {
                    Error::<T>::JsonDeserializationError
                }
            });
        }
        Self::load_is_used_at(hash, network, mark.at_height.into())
    }

    fn registered_val_mint(
        network: T::NetworkId,
        hash: H256,
    ) -> Result<Option<crate::requests::OutgoingTransfer<T>>, Error<T>> {
        if crate::ValMasterRequestEpoch::<T>::contains_key(hash) {
            if let Some(OffchainRequest::Outgoing(OutgoingRequest::Transfer(transfer), stored)) =
                Requests::<T>::get(network, hash)
            {
                if transfer.uses_legacy_master_contract_path() {
                    ensure!(
                        stored == hash && transfer.network_id == network,
                        Error::<T>::FinalizedApprovalUnavailable
                    );
                    return Ok(Some(transfer));
                }
            }
        }
        Ok(None)
    }

    fn reobserve_val_mint(
        mark: &IncomingMarkAsDoneRequest<T>,
        transfer: &crate::requests::OutgoingTransfer<T>,
    ) -> Result<bool, Error<T>> {
        let network = mark.network_id;
        let hash = mark.outgoing_request_hash;
        let height = mark.at_height;
        let original = OffchainRequest::<T>::load_incoming_meta(LoadIncomingMetaRequest::new(
            transfer.from.clone(),
            hash,
            mark.timepoint,
            IncomingMetaRequestKind::MarkAsDone,
            network,
        ));
        ensure!(
            mark.timepoint.height == MultiChainHeight::Sidechain(height)
                && mark.author == transfer.from
                && mark.initial_request_hash == original.hash(),
            Error::<T>::RequestNotFinalizedOnSidechain
        );
        let tip = Self::load_current_height(network)?;
        ensure!(
            tip.checked_sub(CONFIRMATION_INTERVAL)
                .is_some_and(|confirmed| height <= confirmed),
            Error::<T>::RequestNotFinalizedOnSidechain
        );
        for log in Self::load_val_mint_logs(network, height, height)? {
            if log.is_removed()
                || log.address.0 != Self::val_master_contract_address().0
                || log.topics.as_slice() != [crate::types::H256(crate::WITHDRAWAL_TOPIC.0)]
                || log.data.0.as_slice() != hash.as_bytes()
            {
                continue;
            }
            if Self::log_timepoint(&log, height..=height)?.1 == mark.timepoint
                && Self::val_mint_log_matches(network, &log, transfer)? == ValMintObservation::Mint
            {
                return Ok(true);
            }
        }
        // A transient empty/replaced log page is not evidence of a failed payout.
        Err(Error::<T>::FinalizedApprovalUnavailable)
    }

    /// Import deposits and acknowledge completed outgoing transfers from confirmed bridge logs.
    fn handle_logs(
        from_block: u64,
        to_block: u64,
        new_to_handle_height: &mut u64,
        network_id: T::NetworkId,
    ) -> Result<(), Error<T>> {
        let mut logs = Self::load_transfers_logs(network_id, from_block, to_block)?;
        // The cursor can stop at the first new block. Process earlier events
        // first even when a provider returns logs in a different order.
        logs.sort_by_key(|log| (log.block_number, log.transaction_index, log.log_index));
        let attribute_sender = sp_io::storage::exists(common::recovery::POLICY_STORAGE_KEY);
        let mut imported_deposits = BTreeSet::new();
        let mut receipt_cache = None;
        let mut imported_withdrawals = BTreeSet::new();
        for log in logs {
            // A mined transaction ordinal outside the native timepoint format
            // cannot produce an import. Continue with the next event in this page.
            if log
                .transaction_index
                .is_some_and(|index| index.as_u64() > u64::from(u32::MAX))
            {
                continue;
            }
            let imported_height = match log.topics.as_slice() {
                [topic] if topic.0 == crate::DEPOSIT_TOPIC.0 => Self::import_deposit_log(
                    &log,
                    network_id,
                    from_block..=to_block,
                    attribute_sender,
                    &mut imported_deposits,
                    &mut receipt_cache,
                )?,
                [topic]
                    if topic.0 == crate::WITHDRAWAL_TOPIC.0
                        && log.address.0 == Self::bridge_contract_address(network_id).0 =>
                {
                    Self::import_withdrawal_log(
                        &log,
                        network_id,
                        from_block..=to_block,
                        &mut imported_withdrawals,
                    )?
                }
                _ => continue,
            };
            let Some(at_height) = imported_height else {
                continue;
            };
            if at_height > *new_to_handle_height {
                // Revisit this block next time to finish any other transfers it contains.
                *new_to_handle_height = at_height;
                return Ok(());
            }
        }
        // All logs in the given range were processed.
        *new_to_handle_height = to_block + 1;
        Ok(())
    }

    fn handle_failed_transactions_queue() {
        let mut s_failed_pending_txs =
            StorageValueRef::persistent(STORAGE_FAILED_PENDING_TRANSACTIONS_KEY);
        let mut failed_txs =
            get_storage_value_or_clear::<BTreeMap<H256, SignedTransactionData<T>>>(
                &mut s_failed_pending_txs,
                "failed pending transactions",
            )
            .unwrap_or_default();
        // Older runtimes left full signed calls in this queue. Recover work
        // through the current producers and retire the old records.
        for key in failed_txs
            .keys()
            .take(MAX_SUCCESSFUL_SENT_SIGNED_TX_PER_ONCE as usize)
            .copied()
            .collect::<Vec<_>>()
        {
            if let Some(tx) = failed_txs.remove(&key) {
                tx.reschedule();
            }
        }
        s_failed_pending_txs.set(&failed_txs);
    }

    pub(crate) fn handle_substrate(
    ) -> Result<FinalizedHead<frame_system::pallet_prelude::BlockNumberFor<T>>, Error<T>>
    where
        T: CreateSignedTransaction<<T as Config>::RuntimeCall>,
    {
        let finalized = match Self::load_substrate_finalized_head() {
            Ok(v) => v,
            Err(e) => {
                info!(
                    "Failed to load substrate finalized block ({:?}). Skipping off-chain procedure.",
                    e
                );
                return Err(e);
            }
        };

        let substrate_finalized_height = finalized.number;
        let height: u64 = substrate_finalized_height.unique_saturated_into();
        let recovery_generation = height / u64::from(RE_HANDLE_TXS_PERIOD);
        let mut s_recovery_generation = StorageValueRef::persistent(
            b"eth-bridge-ocw::failed-transactions-re-handle-generation-v2",
        );
        let previous_generation = get_storage_value_or_clear::<u64>(
            &mut s_recovery_generation,
            "failed transaction recovery generation",
        );
        // Finalized heads can jump past an exact period boundary or be observed repeatedly.
        // Retry once per new generation, retaining the high-water mark if a head regresses.
        if previous_generation
            .map(|previous| recovery_generation > previous)
            .unwrap_or(recovery_generation > 0)
        {
            Self::handle_failed_transactions_queue();
        }
        if previous_generation
            .map(|previous| recovery_generation > previous)
            .unwrap_or(true)
        {
            s_recovery_generation.set(&recovery_generation);
        }

        let s_sub_to_handle_from_height =
            StorageValueRef::persistent(STORAGE_SUB_TO_HANDLE_FROM_HEIGHT_KEY);
        let from_block_opt = s_sub_to_handle_from_height
            .get::<frame_system::pallet_prelude::BlockNumberFor<T>>()
            .map_err(|_| Error::<T>::ReadStorageError)?;
        if from_block_opt.is_none() {
            s_sub_to_handle_from_height.set(&substrate_finalized_height);
        }
        let mut from_block = from_block_opt.unwrap_or(substrate_finalized_height);
        let to_block = from_block + SUBSTRATE_HANDLE_BLOCK_COUNT_PER_BLOCK.into();
        while from_block <= substrate_finalized_height && from_block < to_block {
            debug!(
                "Handle substrate block: {:?}, finalized block: {:?}",
                from_block, substrate_finalized_height
            );
            match Self::load_substrate_block(from_block)
                .and_then(|block| Self::handle_substrate_block(block, from_block))
            {
                Ok(_) => {}
                Err(e) => {
                    info!(
                        "Failed to handle substrate block ({:?}). Skipping off-chain procedure.",
                        e
                    );
                    return Ok(finalized);
                }
            };
            from_block += frame_system::pallet_prelude::BlockNumberFor::<T>::one();
            // Will not process block with height bigger than finalized height
            s_sub_to_handle_from_height.set(&from_block);
        }
        Ok(finalized)
    }

    fn handle_ethereum(
        network_id: T::NetworkId,
        skip_log_request: bool,
    ) -> Result<(u64, bool), Error<T>> {
        let key = crate::eth_scan_cursor_key(network_id);
        let s_eth_to_handle_from_height = StorageValueRef::persistent(&key);
        let from_block_opt = Self::eth_scan_cursor(network_id)?;
        if from_block_opt.is_none() && sp_io::storage::exists(common::recovery::POLICY_STORAGE_KEY)
        {
            return Err(Error::<T>::ReadStorageError);
        }
        let string = format!("eth-bridge-ocw::eth-height-{:?}", network_id);
        let s_eth_height = StorageValueRef::persistent(string.as_bytes());
        let current_eth_height = match Self::load_current_height(network_id) {
            Ok(v) => v,
            Err(e) => {
                info!(
                    "Failed to load current ethereum height. Skipping off-chain procedure. {:?}; network={:?}, method=eth_blockNumber",
                    e, network_id
                );
                return Err(e);
            }
        };
        s_eth_height.set(&current_eth_height);

        if from_block_opt.is_none() {
            s_eth_to_handle_from_height.set(&current_eth_height);
        }
        trace!(
            "Handle network {:?}: current height {}, from height {:?}",
            network_id,
            current_eth_height,
            from_block_opt
        );
        let from_block = from_block_opt.unwrap_or(current_eth_height);
        let range_size_key = format!("eth-bridge-ocw::eth-log-range-size-{:?}", network_id);
        let s_log_range_size = StorageValueRef::persistent(range_size_key.as_bytes());
        let log_range_size = s_log_range_size
            .get::<u64>()
            .ok()
            .flatten()
            .unwrap_or(MAX_GET_LOGS_ITEMS)
            .clamp(1, MAX_GET_LOGS_ITEMS);
        if skip_log_request {
            return Ok((current_eth_height, false));
        }
        if Self::backfill_withdrawals(network_id, from_block, current_eth_height) {
            return Ok((current_eth_height, true));
        }
        if Self::backfill_val_mints(network_id, from_block, current_eth_height) {
            return Ok((current_eth_height, true));
        }
        let range_limit_key = format!("eth-bridge-ocw::eth-log-range-limit-v1-{:?}", network_id);
        let mut s_log_range_limit = StorageValueRef::persistent(range_limit_key.as_bytes());
        let learned_limit = s_log_range_limit
            .get::<(u64, u64)>()
            .ok()
            .flatten()
            .map(|(ceiling, retry_after)| (ceiling.clamp(1, MAX_GET_LOGS_ITEMS), retry_after));
        let log_range_size = match learned_limit {
            Some((ceiling, retry_after)) => {
                let normal_range = log_range_size.min(ceiling);
                if u64::from(sp_io::offchain::timestamp()) >= retry_after {
                    // Probe through the usual one-request-per-worker path. A failed probe
                    // retains the old ceiling; a successful larger response removes it.
                    normal_range.saturating_mul(2).min(MAX_GET_LOGS_ITEMS)
                } else {
                    normal_range
                }
            }
            None => log_range_size,
        };
        // The upper bound of range of blocks to download logs for. Limit the value to
        // `MAX_GET_LOGS_ITEMS` if the OCW is lagging behind Ethereum to avoid downloading too many
        // logs.
        let to_block_opt = current_eth_height
            .checked_sub(CONFIRMATION_INTERVAL)
            .map(|to_block| {
                from_block
                    .saturating_add(log_range_size.saturating_sub(1))
                    .min(to_block)
            });
        let mut log_request_attempted = false;
        if let Some(to_block) = to_block_opt {
            if to_block >= from_block {
                log_request_attempted = true;
                let queried_span = to_block - from_block + 1;
                let mut new_height = from_block;
                match Self::handle_logs(from_block, to_block, &mut new_height, network_id) {
                    Ok(()) => {
                        let growth_ceiling = match learned_limit {
                            Some((ceiling, _)) if queried_span > ceiling => {
                                // The entire HTTP response fitted even if import throttling
                                // only processed part of it during this invocation.
                                s_log_range_limit.clear();
                                MAX_GET_LOGS_ITEMS
                            }
                            Some((ceiling, _)) => ceiling,
                            None => MAX_GET_LOGS_ITEMS,
                        };
                        if new_height != from_block {
                            s_eth_to_handle_from_height.set(&new_height);
                        }
                        if new_height > to_block && log_range_size < MAX_GET_LOGS_ITEMS {
                            let increased_range =
                                log_range_size.saturating_mul(2).min(growth_ceiling);
                            s_log_range_size.set(&increased_range);
                        }
                    }
                    Err(Error::<T>::HttpResponseTooLarge) => {
                        // The confirmed tip can shorten a configured range. Reducing the
                        // configured size would otherwise retry the same rejected query.
                        let ceiling = learned_limit
                            .map(|(ceiling, _)| ceiling)
                            .unwrap_or(MAX_GET_LOGS_ITEMS)
                            .min(queried_span.saturating_sub(1).max(1));
                        let reduced_range = (queried_span / 2).max(1).min(ceiling);
                        s_log_range_size.set(&reduced_range);
                        let retry_after = u64::from(sp_io::offchain::timestamp())
                            .saturating_add(LOG_RANGE_LIMIT_RETRY_DELAY_MS);
                        s_log_range_limit.set(&(ceiling, retry_after));
                        if queried_span > 1 {
                            warn!(
                                "Transfer log response for blocks {}..={} was too large; reducing the next query to {} block(s); network={:?}",
                                from_block, to_block, reduced_range, network_id
                            );
                        } else {
                            warn!(
                                "Transfer logs for single block {} exceed the bounded response size; a different sidechain RPC endpoint is required; network={:?}",
                                from_block, network_id
                            );
                        }
                    }
                    Err(err) => {
                        if let Some((ceiling, _)) = learned_limit {
                            if queried_span > ceiling {
                                // A larger probe can also time out or hit a generic provider
                                // failure. Resume the smaller scans until another probe is due.
                                let retry_after = u64::from(sp_io::offchain::timestamp())
                                    .saturating_add(LOG_RANGE_LIMIT_RETRY_DELAY_MS);
                                s_log_range_limit.set(&(ceiling, retry_after));
                            }
                        }
                        warn!(
                            "Failed to load handle logs: {:?}. network={:?}, method=eth_getLogs, blocks={}..={}",
                            err, network_id, from_block, to_block
                        );
                    }
                }
            }
        }
        Ok((current_eth_height, log_request_attempted))
    }

    pub(crate) fn handle_pending_multisig_calls(
        network_id: T::NetworkId,
        current_eth_height: u64,
    ) -> bool {
        let Some(bridge_account) = Self::bridge_account(network_id) else {
            warn!(
                "Failed to find bridge account for network {:?} while selecting a pending multisig to re-handle",
                network_id
            );
            return false;
        };
        let eligible_count = bridge_multisig::Multisigs::<T>::iter_prefix(&bridge_account)
            .filter(|(call_hash, ms)| {
                let MultiChainHeight::Sidechain(sidechain_height) = &ms.when.height else {
                    return false;
                };
                if current_eth_height.saturating_sub(*sidechain_height)
                    < MAX_PENDING_TX_BLOCKS_PERIOD as u64
                {
                    return false;
                }
                let handled_key = Self::pending_multisig_rehandle_key(
                    "eth-bridge-ocw::eth-re-handle-handled",
                    network_id,
                    call_hash,
                    *sidechain_height,
                    ms.when.index,
                );
                !StorageValueRef::persistent(&handled_key)
                    .get::<bool>()
                    .ok()
                    .flatten()
                    .unwrap_or(false)
            })
            .count();
        if eligible_count == 0 {
            return false;
        }

        let cursor_key = format!("eth-bridge-ocw::eth-re-handle-cursor-{:?}", network_id);
        let s_cursor = StorageValueRef::persistent(cursor_key.as_bytes());
        let cursor = s_cursor.get::<u64>().ok().flatten().unwrap_or_default();
        let selected_index = cursor.wrapping_rem(eligible_count as u64) as usize;
        let Some((call_hash, ms)) = bridge_multisig::Multisigs::<T>::iter_prefix(&bridge_account)
            .filter(|(call_hash, ms)| {
                let MultiChainHeight::Sidechain(sidechain_height) = &ms.when.height else {
                    return false;
                };
                if current_eth_height.saturating_sub(*sidechain_height)
                    < MAX_PENDING_TX_BLOCKS_PERIOD as u64
                {
                    return false;
                }
                let handled_key = Self::pending_multisig_rehandle_key(
                    "eth-bridge-ocw::eth-re-handle-handled",
                    network_id,
                    call_hash,
                    *sidechain_height,
                    ms.when.index,
                );
                !StorageValueRef::persistent(&handled_key)
                    .get::<bool>()
                    .ok()
                    .flatten()
                    .unwrap_or(false)
            })
            .nth(selected_index)
        else {
            warn!(
                "Failed to select pending multisig {} for re-handle",
                selected_index
            );
            return false;
        };
        // Advance before making the request so a failing candidate cannot monopolize future
        // re-handle attempts.
        s_cursor.set(&cursor.wrapping_add(1));
        let MultiChainHeight::Sidechain(initial_height) = ms.when.height else {
            return false;
        };
        // +1 block is safe because MAX_PENDING_TX_BLOCKS_PERIOD > CONFIRMATION_INTERVAL.
        let final_height = initial_height.saturating_add(1);
        let handled_key = Self::pending_multisig_rehandle_key(
            "eth-bridge-ocw::eth-re-handle-handled",
            network_id,
            &call_hash,
            initial_height,
            ms.when.index,
        );
        let progress_key = Self::pending_multisig_rehandle_key(
            "eth-bridge-ocw::eth-re-handle-progress",
            network_id,
            &call_hash,
            initial_height,
            ms.when.index,
        );
        let range_key = Self::pending_multisig_rehandle_key(
            "eth-bridge-ocw::eth-re-handle-range-size",
            network_id,
            &call_hash,
            initial_height,
            ms.when.index,
        );
        let s_handled = StorageValueRef::persistent(&handled_key);
        let s_progress = StorageValueRef::persistent(&progress_key);
        let s_range = StorageValueRef::persistent(&range_key);
        let from_block = s_progress
            .get::<u64>()
            .ok()
            .flatten()
            .unwrap_or(initial_height)
            .clamp(initial_height, final_height);
        let range_size = s_range.get::<u64>().ok().flatten().unwrap_or(2).clamp(1, 2);
        let to_block = from_block
            .saturating_add(range_size.saturating_sub(1))
            .min(final_height);
        let mut new_height = from_block;
        debug!("Re-handling ethereum heights {}..={}", from_block, to_block);
        match Self::handle_logs(from_block, to_block, &mut new_height, network_id) {
            Ok(()) if new_height > final_height => s_handled.set(&true),
            Ok(()) if new_height > from_block => s_progress.set(&new_height),
            Ok(()) => warn!(
                "Re-handling ethereum height {} made no progress",
                from_block
            ),
            Err(Error::<T>::HttpResponseTooLarge) if range_size > 1 => {
                s_range.set(&1u64);
                warn!(
                    "Re-handle log response for blocks {}..={} was too large; retrying one block per worker",
                    from_block, to_block
                );
            }
            Err(err) => warn!(
                "Failed to re-handle logs: {:?}. network={:?}, method=eth_getLogs, blocks={}..={}",
                err, network_id, from_block, to_block
            ),
        }
        true
    }

    fn is_peer_for_network(network_id: T::NetworkId) -> bool {
        let keystore_accounts = Self::get_keystore_accounts();
        let peers = Self::peers(network_id);
        for account in keystore_accounts {
            if peers.contains(&account) {
                return true;
            }
        }
        false
    }

    /// Retrieves latest needed information about networks and handles corresponding
    /// requests queues.
    ///
    /// At first, it loads current Sidechain height and current finalized Thischain height.
    /// Then it handles each request in the requests queue if it was submitted at least at
    /// the finalized height. The same is done with incoming requests queue. All handled requests
    /// are added to local storage to not be handled twice by the off-chain worker.
    pub(crate) fn handle_network(
        network_id: T::NetworkId,
        finalized: FinalizedHead<frame_system::pallet_prelude::BlockNumberFor<T>>,
    ) where
        T: CreateSignedTransaction<<T as Config>::RuntimeCall>,
    {
        let substrate_finalized_height = finalized.number;
        let is_local_peer = Self::is_peer_for_network(network_id);
        Self::set_local_peer_ready_metric(network_id, is_local_peer);
        if !is_local_peer {
            debug!("Node is not peer for network {:?}, skipping", network_id);
            return;
        }
        let (pending_outgoing_requests, _) = Self::update_outgoing_queue_metrics(network_id);

        let rehandle_due_key = format!("eth-bridge-ocw::eth-re-handle-due-{:?}", network_id);
        let s_rehandle_due = StorageValueRef::persistent(rehandle_due_key.as_bytes());
        let rehandle_was_due = s_rehandle_due.get::<bool>().ok().flatten().unwrap_or(false);
        let (current_eth_height, log_request_attempted) =
            match Self::handle_ethereum(network_id, rehandle_was_due) {
                Ok((height, log_request_attempted)) => (Some(height), log_request_attempted),
                Err(_e) => {
                    if pending_outgoing_requests > 0 {
                        Self::record_outgoing_approval_failure(
                            network_id,
                            OUTGOING_APPROVAL_FAILURE_SIDECHAIN_RPC_PREFLIGHT,
                        );
                    }
                    (None, false)
                }
            };

        let finalized_height: u64 = substrate_finalized_height.unique_saturated_into();
        let rehandle_generation = finalized_height / u64::from(RE_HANDLE_TXS_PERIOD);
        let generation_key = format!(
            "eth-bridge-ocw::eth-re-handle-generation-v2-{:?}",
            network_id
        );
        let s_rehandle_generation = StorageValueRef::persistent(generation_key.as_bytes());
        let previous_generation = s_rehandle_generation.get::<u64>().ok().flatten();
        if previous_generation
            .map(|previous| rehandle_generation > previous)
            .unwrap_or(rehandle_generation > 0)
        {
            s_rehandle_due.set(&true);
        }
        if previous_generation
            .map(|previous| rehandle_generation > previous)
            .unwrap_or(true)
        {
            s_rehandle_generation.set(&rehandle_generation);
        }
        if let Some(current_eth_height) = current_eth_height {
            let rehandle_due = s_rehandle_due.get::<bool>().ok().flatten().unwrap_or(false);
            if rehandle_due && !log_request_attempted {
                Self::handle_pending_multisig_calls(network_id, current_eth_height);
                // This worker had an opportunity to inspect one network-scoped candidate (or
                // establish that none exists). A future period will schedule the next attempt.
                s_rehandle_due.set(&false);
            }
        }

        let mut stale_hashes = BTreeSet::new();
        for request_hash in RequestsQueue::<T>::get(network_id) {
            if bridge_types::recovery::hashi_quarantined(network_id, request_hash)
                && Self::ensure_val_approval_or_settlement(network_id, request_hash).is_err()
            {
                continue;
            }
            let request = match Requests::<T>::get(network_id, request_hash) {
                Some(v) => v,
                _ => {
                    stale_hashes.insert(request_hash);
                    continue;
                }
            };
            if request.network_id() != network_id || request.hash() != request_hash {
                continue;
            }
            let active = match &request {
                OffchainRequest::Outgoing(_, _) => {
                    Self::ensure_val_approval_or_settlement(network_id, request_hash)
                }
                other => crate::recovery::ensure_request_active::<T>(other),
            };
            if active.is_err() {
                continue;
            }
            if request.should_be_skipped() {
                debug!("Temporary skip request: {:?}", request_hash);
                continue;
            }
            let request_submission_height: frame_system::pallet_prelude::BlockNumberFor<T> = if matches!(&request, OffchainRequest::Outgoing(OutgoingRequest::Transfer(transfer), _) if transfer.uses_legacy_master_contract_path())
            {
                crate::ReauthorizedValWithdrawals::<T>::get(request_hash)
                    .and_then(|r| r.queued_at.try_into().ok())
                    .unwrap_or_else(|| Self::request_submission_height(network_id, &request_hash))
            } else if network_id == T::GetEthNetworkId::get()
                && matches!(&request,OffchainRequest::Outgoing(r,_) if r.peer_change().is_some())
            {
                crate::ValPeerReboundAt::<T>::get(request_hash)
                    .unwrap_or_else(|| Self::request_submission_height(network_id, &request_hash))
            } else {
                Self::request_submission_height(network_id, &request_hash)
            };
            let number = frame_system::pallet_prelude::BlockNumberFor::<T>::from(
                MAX_PENDING_TX_BLOCKS_PERIOD,
            );
            let zero_approval_retry_period =
                frame_system::pallet_prelude::BlockNumberFor::<T>::from(
                    ZERO_APPROVAL_OUTGOING_RETRY_PERIOD,
                );
            let diff = substrate_finalized_height.saturating_sub(request_submission_height);
            let should_reapprove = diff >= number
                && diff % number == frame_system::pallet_prelude::BlockNumberFor::<T>::zero();
            let should_retry_zero_approval = matches!(&request, OffchainRequest::Outgoing(_, _))
                && RequestStatuses::<T>::get(network_id, &request_hash)
                    == Some(crate::requests::RequestStatus::Pending)
                && RequestApprovals::<T>::get(network_id, &request_hash).is_empty()
                && !Self::has_pending_approval_tx(network_id, request_hash)
                && diff >= zero_approval_retry_period
                && diff % zero_approval_retry_period
                    == frame_system::pallet_prelude::BlockNumberFor::<T>::zero();
            if !should_reapprove
                && !should_retry_zero_approval
                && substrate_finalized_height < request_submission_height
            {
                continue;
            }
            let handled_key = Self::handled_request_key(network_id, request_hash);
            let s_handled_request = StorageValueRef::persistent(handled_key.as_bytes());
            let height_opt = s_handled_request
                .get::<frame_system::pallet_prelude::BlockNumberFor<T>>()
                .ok()
                .flatten();

            let need_to_handle = match height_opt {
                Some(height) => {
                    should_reapprove
                        || should_retry_zero_approval
                        || request_submission_height > height
                }
                None => true,
            };
            let confirmed = match &request {
                OffchainRequest::Incoming(request, _) => current_eth_height
                    .map(|height| {
                        height.saturating_sub(request.at_height()) >= CONFIRMATION_INTERVAL
                    })
                    .unwrap_or(false),
                _ => true,
            };
            if need_to_handle && confirmed {
                let timepoint = request.timepoint();
                let outcome = match request {
                    OffchainRequest::Outgoing(_, _) => {
                        Self::handle_outgoing_request(network_id, request_hash, finalized)
                    }
                    incoming => Self::handle_offchain_request(incoming),
                };
                let error = match outcome {
                    Ok(RequestHandling::WaitingForPeerDelay) => continue,
                    outcome => outcome.err(),
                };
                let mut should_mark_as_handled = true;
                if let Some(e) = error {
                    error!(
                        "An error occurred while processing off-chain request: {:?}",
                        e
                    );
                    if e.should_retry() {
                        should_mark_as_handled = false;
                    } else if e.should_abort() {
                        match Self::send_abort_request(request_hash, e, timepoint, network_id) {
                            Ok(_) => {}
                            Err(abort_err) => {
                                error!(
                                    "An error occurred while trying to send abort request: {:?}",
                                    abort_err
                                );
                                // Keep request eligible for retries if abort submission itself failed.
                                should_mark_as_handled = false;
                            }
                        }
                    }
                }
                if should_mark_as_handled {
                    s_handled_request.set(&request_submission_height);
                }
            }
        }
        if !stale_hashes.is_empty() {
            RequestsQueue::<T>::mutate(network_id, |queue| {
                queue.retain(|hash| !stale_hashes.contains(hash));
            });
        }
        Self::update_outgoing_queue_metrics(network_id);
    }
}
