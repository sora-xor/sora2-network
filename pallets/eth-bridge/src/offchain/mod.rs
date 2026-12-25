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

use crate::contract::{
    functions, init_add_peer_by_peer_fn, init_remove_peer_by_peer_fn, ContractEvent, DepositEvent,
    ADD_PEER_BY_PEER_FN, ADD_PEER_BY_PEER_ID, ADD_PEER_BY_PEER_TX_HASH_ARG_POS, FUNCTIONS,
    METHOD_ID_SIZE, REMOVE_PEER_BY_PEER_FN, REMOVE_PEER_BY_PEER_ID,
    REMOVE_PEER_BY_PEER_TX_HASH_ARG_POS,
};
use crate::requests::{
    parse_hash_from_call, AssetKind, ChangePeersContract, IncomingChangePeersCompat,
    IncomingRequest, IncomingTransactionRequestKind, LoadIncomingMetaRequest,
    LoadIncomingTransactionRequest, OffchainRequest, OutgoingRequest,
};
use crate::types::{Log, Transaction, TransactionReceipt};
use crate::util::Decoder;
use crate::{
    BridgeContractAddress, Config, Error, EthAddress, Pallet, Requests, DEPOSIT_TOPIC,
    STORAGE_NETWORK_IDS_KEY,
};
use alloc::string::String;
use codec::{Decode, DecodeWithMemTracking, Encode};
use common::eth;
use ethabi::ParamType;
use ethereum_types::U256;
use frame_support::sp_runtime::app_crypto::{ecdsa, sp_core};
use frame_support::sp_runtime::offchain::storage::{StorageRetrievalError, StorageValueRef};
use frame_support::sp_runtime::traits::IdentifyAccount;
use frame_support::sp_runtime::MultiSigner;
use frame_support::traits::Get;
use frame_support::{ensure, fail};
use frame_system::offchain::CreateSignedTransaction;
#[allow(unused_imports)]
pub use handle::*;
use hex_literal::hex;
#[allow(unused_imports)]
pub use http::*;
use rustc_hex::ToHex;
#[cfg(feature = "std")]
use serde::{Deserialize, Serialize};
use sp_core::{H160, H256};
use sp_std::collections::btree_set::BTreeSet;
use sp_std::fmt;
use sp_std::fmt::Formatter;
pub use transaction::*;

mod deposits;
mod handle;
mod http;
mod peer_receipt;
mod transaction;
pub(crate) mod val_mint_receipt;

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub(crate) struct FinalizedHead<N> {
    pub(crate) number: N,
    pub(crate) hash: H256,
}

#[cfg(test)]
#[path = "../tests/coverage_offchain.rs"]
mod coverage_tests;

pub(crate) fn get_storage_value_or_clear<T: Decode>(
    storage: &mut StorageValueRef<'_>,
    description: &str,
) -> Option<T> {
    match storage.get::<T>() {
        Ok(value) => value,
        Err(StorageRetrievalError::Undecodable) => {
            frame_support::__private::log::error!(
                "Failed to decode {} offchain value. Clearing stale entry.",
                description
            );
            storage.clear();
            None
        }
    }
}

pub(crate) fn set_offchain_metric_u64(key: &[u8], value: u64) {
    StorageValueRef::persistent(key).set(&value);
}

/// Recovery completion permits consensus execution. Workers still require a
/// separate, exact local operator acknowledgement; no on-chain restart call exists.
pub(crate) fn stopped_by_recovery<T: frame_system::Config>() -> bool {
    use bridge_types::recovery::{acknowledgement_matches, completion, RECOVERY_ACK_STORAGE_KEY};
    match completion() {
        Ok(None) => false,
        Err(_) => true,
        Ok(Some(completion)) => {
            let hash = frame_system::Pallet::<T>::block_hash(
                frame_system::pallet_prelude::BlockNumberFor::<T>::from(0u32),
            );
            let Ok(genesis) = <[u8; 32]>::try_from(hash.as_ref()) else {
                return true;
            };
            let acknowledgement = sp_io::offchain::local_storage_get(
                sp_core::offchain::StorageKind::PERSISTENT,
                RECOVERY_ACK_STORAGE_KEY,
            );
            !acknowledgement_matches(genesis, &completion, acknowledgement.as_deref())
        }
    }
}

/// Whether a guardian halt keeps this node's workers stopped.
///
/// The workers stop when the chain names a guardian halt that this node's
/// operator has not confirmed locally, and when the chain's halt record does
/// not decode. DevOps uses the exact observed-halt digest printed by the node;
/// the numeric signal alone cannot release a pending durable node stop. Sets the
/// stopped-halt metric each run and logs a warning once per halt.
pub(crate) fn stopped_by_guardian_halt() -> bool {
    let latest = common::bridge_halt::latest_guardian_halt();
    let confirmed = StorageValueRef::persistent(crate::STORAGE_RESUMED_AFTER_HALT_KEY)
        .get::<common::bridge_halt::GuardianHalt>()
        .ok()
        .flatten();
    if common::bridge_halt::workers_may_run(&latest, confirmed) {
        set_offchain_metric_u64(crate::STORAGE_GUARDIAN_HALT_STOPPED_KEY, 0);
        return false;
    }
    let stopped_by = match latest {
        Ok(Some(halt)) => Some(halt),
        _ => None,
    };
    set_offchain_metric_u64(
        crate::STORAGE_GUARDIAN_HALT_STOPPED_KEY,
        stopped_by.map_or(u64::MAX, |halt| u64::from(halt.number)),
    );
    let reported = StorageValueRef::persistent(crate::STORAGE_GUARDIAN_HALT_REPORTED_KEY);
    if reported
        .get::<Option<common::bridge_halt::GuardianHalt>>()
        .ok()
        .flatten()
        != Some(stopped_by)
    {
        reported.set(&stopped_by);
        match stopped_by {
            Some(halt) => frame_support::__private::log::warn!(
                "SORA v2 guardian halt #{} (block #{}) stopped the HASHI bridge workers. After review, DevOps must restart this node with --bridge-resume-after-observed-halt and the exact local digest printed by the node guardian observer.",
                halt.number,
                halt.block,
            ),
            None => frame_support::__private::log::error!(
                "The guardian halt record on chain does not decode; the HASHI bridge workers stay stopped."
            ),
        }
    }
    true
}

pub(crate) fn increment_offchain_metric_u64(key: &[u8]) {
    let storage = StorageValueRef::persistent(key);
    let current = storage.get::<u64>().ok().flatten().unwrap_or_default();
    storage.set(&current.saturating_add(1));
}

/// Cryptography used by off-chain workers.
pub mod crypto {
    use crate::KEY_TYPE;

    use frame_support::sp_runtime::app_crypto::{app_crypto, ecdsa};
    use frame_support::sp_runtime::{MultiSignature, MultiSigner};

    app_crypto!(ecdsa, KEY_TYPE);

    pub struct TestAuthId;

    // implemented for ocw-runtime
    impl frame_system::offchain::AppCrypto<MultiSigner, MultiSignature> for TestAuthId {
        type RuntimeAppPublic = Public;
        type GenericPublic = ecdsa::Public;
        type GenericSignature = ecdsa::Signature;
    }
}

impl<T: Config> Pallet<T> {
    /// All supported Hashi event arguments occupy one fixed ABI word. Reject
    /// trailing data and noncanonical address or boolean padding.
    fn decode_event(types: &[ParamType], data: &[u8]) -> Result<Decoder<T>, Error<T>> {
        ensure!(
            data.len() == types.len() * 32,
            Error::<T>::EthAbiDecodingError
        );
        let tokens = ethabi::decode(types, data).map_err(|_| Error::<T>::EthAbiDecodingError)?;
        ensure!(
            ethabi::encode(&tokens) == data,
            Error::<T>::EthAbiDecodingError
        );
        Ok(Decoder::<T>::new(tokens))
    }

    fn parse_deposit_event(
        log: &Log,
    ) -> Result<
        DepositEvent<EthAddress, <T as frame_system::pallet::Config>::AccountId, U256>,
        Error<T>,
    > {
        if log.removed.unwrap_or(true) || log.is_removed() {
            return Err(Error::<T>::EthLogWasRemoved);
        }
        let types = [
            ParamType::FixedBytes(32),
            ParamType::Uint(256),
            ParamType::Address,
            ParamType::FixedBytes(32),
        ];
        let mut decoder = Self::decode_event(&types, &log.data.0)?;
        let sidechain_asset = decoder.next_h256()?;
        let token = decoder.next_address()?;
        let amount = decoder.next_amount()?;
        let destination = decoder.next_account_id()?;
        Ok(DepositEvent {
            destination,
            amount,
            token,
            sidechain_asset,
        })
    }

    pub(crate) fn parse_deposit_event_from_known_contract(
        network_id: T::NetworkId,
        log: &Log,
    ) -> Result<
        DepositEvent<EthAddress, <T as frame_system::pallet::Config>::AccountId, U256>,
        Error<T>,
    > {
        let event = Self::parse_deposit_event(log)?;
        Self::validate_deposit_event_source(network_id, H160(log.address.0), &event)?;
        Ok(event)
    }

    fn validate_deposit_event_source(
        network_id: T::NetworkId,
        contract_address: EthAddress,
        event: &DepositEvent<EthAddress, <T as frame_system::pallet::Config>::AccountId, U256>,
    ) -> Result<(), Error<T>> {
        if network_id != T::GetEthNetworkId::get()
            || contract_address != Self::val_master_contract_address()
        {
            return Ok(());
        }

        ensure!(
            event.sidechain_asset == H256::zero(),
            Error::<T>::UnsupportedAssetId
        );
        let Some((asset_id, _)) =
            Self::get_asset_by_raw_asset_id(event.sidechain_asset, &event.token, network_id)?
        else {
            fail!(Error::<T>::UnsupportedAssetId);
        };
        ensure!(
            asset_id == common::VAL.into(),
            Error::<T>::UnsupportedAssetId
        );
        Ok(())
    }

    /// Loops through the given array of logs and finds the first one that matches the type
    /// and topic.
    pub fn parse_main_event(
        network_id: T::NetworkId,
        logs: &[Log],
        kind: IncomingTransactionRequestKind,
    ) -> Result<
        ContractEvent<EthAddress, <T as frame_system::pallet::Config>::AccountId, U256>,
        Error<T>,
    > {
        let mut last_error = Error::<T>::UnknownEvent;
        for log in logs {
            // Check address to be sure what it came from our contract
            if Self::ensure_known_contract(log.address.0.into(), network_id).is_err() {
                continue;
            }
            if log.removed.unwrap_or(true) || log.is_removed() {
                continue;
            }
            let [topic] = log.topics.as_slice() else {
                continue;
            };
            match Self::decode_main_event(network_id, kind, log, &topic.0) {
                Ok(Some(event)) => return Ok(event),
                Ok(None) => (),
                Err(error) => last_error = error,
            }
        }
        Err(last_error)
    }

    fn decode_main_event(
        network_id: T::NetworkId,
        kind: IncomingTransactionRequestKind,
        log: &Log,
        topic: &[u8; 32],
    ) -> Result<Option<ContractEvent<EthAddress, T::AccountId, U256>>, Error<T>> {
        let is_val_master_log = network_id == T::GetEthNetworkId::get()
            && log.address.0 == Self::val_master_contract_address().0;
        match *topic {
            topic
                if topic == DEPOSIT_TOPIC.0
                    && (kind == IncomingTransactionRequestKind::Transfer
                        || kind == IncomingTransactionRequestKind::TransferXOR) =>
            {
                let event = Self::parse_deposit_event_from_known_contract(network_id, log)?;
                return Ok(Some(ContractEvent::Deposit(event)));
            }
            _ if is_val_master_log => (),
            // ChangePeers(address,bool)
            topic
                if topic
                    == hex!("a9fac23eb012e72fbd1f453498e7069c380385436763ee2c1c057b170d88d9f9")
                    && (kind == IncomingTransactionRequestKind::AddPeer
                        || kind == IncomingTransactionRequestKind::RemovePeer) =>
            {
                let types = [ParamType::Address, ParamType::Bool];
                let mut decoder = Self::decode_event(&types, &log.data.0)?;
                let removed = decoder.next_bool()?;
                let peer_address = decoder.next_address()?;
                if removed != (kind == IncomingTransactionRequestKind::RemovePeer) {
                    return Ok(None);
                }
                return Ok(Some(ContractEvent::ChangePeers(
                    H160(peer_address.0),
                    removed,
                )));
            }
            topic
                if topic
                    == hex!("5389de9593f75e6515eefa796bd2d3324759f441f2c9b2dcda0efb25190378ff")
                    && kind == IncomingTransactionRequestKind::PrepareForMigration =>
            {
                ensure!(log.data.0.is_empty(), Error::<T>::EthAbiDecodingError);
                return Ok(Some(ContractEvent::PreparedForMigration));
            }
            topic
                if topic
                    == hex!("a2e7361c23d7820040603b83c0cd3f494d377bac69736377d75bb56c651a5098")
                    && kind == IncomingTransactionRequestKind::Migrate =>
            {
                let types = [ParamType::Address];
                let mut decoder = Self::decode_event(&types, &log.data.0)?;
                let account_id = decoder.next_address()?;
                return Ok(Some(ContractEvent::Migrated(account_id)));
            }
            _ => (),
        }
        Ok(None)
    }

    /// Verifies the message signed by a peer. Also, compares the given `AccountId` with the given
    /// public key.
    #[cfg(test)]
    pub(crate) fn verify_message(
        msg: &[u8],
        signature: &SignatureParams,
        ecdsa_public_key: &ecdsa::Public,
        author: &<T as frame_system::pallet::Config>::AccountId,
    ) -> bool {
        Self::verify_prepared_approval(
            &eth::prepare_message(msg),
            signature,
            ecdsa_public_key,
            author,
        )
    }

    pub(crate) fn verify_prepared_approval(
        message: &secp256k1::Message,
        signature: &SignatureParams,
        ecdsa_public_key: &ecdsa::Public,
        author: &<T as frame_system::pallet::Config>::AccountId,
    ) -> bool {
        // New approvals must use the unique low-S representation. The
        // historical recovery path still verifies already published proofs.
        if !signature.has_low_s() {
            return false;
        }
        let Some(recovered) = Self::recover_prepared_message_signer(message, signature) else {
            return false;
        };
        let signer_account = MultiSigner::Ecdsa(recovered.clone()).into_account();
        recovered == *ecdsa_public_key && signer_account.encode() == author.encode()
    }

    /// Recover retained approval ownership when reconciling a changed peer set.
    /// The caller bounds the number of signatures before invoking this helper.
    pub(crate) fn recover_prepared_message_signer(
        message: &secp256k1::Message,
        signature: &SignatureParams,
    ) -> Option<ecdsa::Public> {
        // Preserve the bridge's 0/1/27/28 domain and strict scalar parsing.
        // The v2 host also accepts recovery IDs 2/3, so its checks alone are
        // insufficient. Pass the prepared (reduced) digest used by the original
        // software implementation to keep historical signature semantics.
        let canonical = signature.clone().canonical_recovery_id()?;
        let bytes = canonical.to_bytes();
        secp256k1::Signature::parse_standard_slice(&bytes[..64]).ok()?;
        let public =
            sp_io::crypto::secp256k1_ecdsa_recover_compressed(&bytes, &message.serialize()).ok()?;
        Some(ecdsa::Public::from_raw(public))
    }

    /// Signs a message with a peer's secret key.
    #[allow(dead_code)]
    pub(crate) fn sign_message(
        msg: &[u8],
        secret_key: &secp256k1::SecretKey,
    ) -> (SignatureParams, secp256k1::PublicKey) {
        let message = eth::prepare_message(msg);
        let (sig, v) = secp256k1::sign(&message, secret_key);
        let pk = secp256k1::PublicKey::from_secret_key(secret_key);
        let v = v.serialize();
        let sig_ser = sig.serialize();
        let mut r = [0u8; 32];
        r.copy_from_slice(&sig_ser[..32]);
        let mut s = [0u8; 32];
        s.copy_from_slice(&sig_ser[32..]);
        (SignatureParams { r, s, v }, pk)
    }

    /// Parses a 'cancel' incoming request from the given transaction receipt and pre-request.
    ///
    /// This special flow (unlike `parse_incoming_request`) requires transaction to be _failed_,
    /// because only in this case the initial request can be cancelled.
    fn parse_cancel_incoming_request(
        tx_receipt: TransactionReceipt,
        pre_request: LoadIncomingMetaRequest<T>,
        _pre_request_hash: H256,
    ) -> Result<IncomingRequest<T>, Error<T>> {
        let tx_approved = tx_receipt.is_approved();
        ensure!(!tx_approved, Error::<T>::EthTransactionIsSucceeded);
        let _at_height = tx_receipt
            .block_number
            .ok_or(Error::<T>::EthTransactionIsPending)?
            .as_u64();
        let tx = Self::load_tx(H256(tx_receipt.transaction_hash.0), pre_request.network_id)?;
        ensure!(
            tx_receipt
                .gas_used
                .map(|used| used != tx.gas)
                .unwrap_or(false),
            Error::<T>::TransactionMightHaveFailedDueToGasLimit
        );
        ensure!(
            tx.input.0.len() >= METHOD_ID_SIZE,
            Error::<T>::InvalidFunctionInput
        );
        let mut method_id = [0u8; METHOD_ID_SIZE];
        method_id.clone_from_slice(&tx.input.0[..METHOD_ID_SIZE]);
        let funs = FUNCTIONS.get_or_init(functions);
        let fun_meta = funs.get(&method_id).ok_or(Error::<T>::UnknownMethodId)?;
        let fun = &fun_meta.function;
        let tokens = fun
            // The selector was validated above; ethabi decodes only the arguments.
            .decode_input(&tx.input.0[METHOD_ID_SIZE..])
            .map_err(|_| Error::<T>::InvalidFunctionInput)?;
        let hash = parse_hash_from_call::<T>(tokens, fun_meta.tx_hash_arg_pos)?;
        let oc_request: OffchainRequest<T> =
            crate::Requests::<T>::get(pre_request.network_id, hash)
                .ok_or(Error::<T>::UnknownRequest)?;
        let request = oc_request
            .into_outgoing()
            .ok_or(Error::<T>::ExpectedOutgoingRequest)?
            .0;
        let author = pre_request.author;
        ensure!(
            request.author() == &author,
            Error::<T>::RequestIsNotOwnedByTheAuthor
        );
        // A failed call is still retryable, and a duplicate successful withdrawal
        // also reverts. Neither case is irreversible cancellation evidence.
        Err(Error::<T>::PublicApprovalsRequireSettlement)
    }

    /// Gets Thischain asset id and its kind. If the `raw_asset_id` is `zero`, it means that it's
    /// a Sidechain(Owned) asset, otherwise, Thischain.
    pub(crate) fn get_asset_by_raw_asset_id(
        raw_asset_id: H256,
        token_address: &EthAddress,
        network_id: T::NetworkId,
    ) -> Result<Option<(T::AssetId, AssetKind)>, Error<T>> {
        ensure!(
            !Self::is_deprecated_sidechain_token(network_id, token_address),
            Error::<T>::DeprecatedLegacyXor
        );
        let is_sidechain_token = raw_asset_id == H256::zero();
        if is_sidechain_token {
            let asset_id = match Self::registered_sidechain_asset(network_id, &token_address) {
                Some(asset_id) => asset_id,
                _ => {
                    return Ok(None);
                }
            };
            ensure!(
                network_id != T::GetEthNetworkId::get()
                    || !Self::is_legacy_ethereum_xor_asset(&asset_id)
                    || !crate::migration::is_legacy_ethereum_xor_decommissioned::<T>(),
                Error::<T>::DeprecatedLegacyXor
            );
            Ok(Some((
                asset_id,
                Self::registered_asset(network_id, &asset_id).unwrap_or(AssetKind::Sidechain),
            )))
        } else {
            let asset_id = T::AssetId::from(H256(raw_asset_id.0));
            let asset_kind = Self::registered_asset(network_id, &asset_id);
            if matches!(asset_kind, None | Some(AssetKind::Sidechain)) {
                fail!(Error::<T>::UnknownAssetId);
            }
            Ok(Some((asset_id, AssetKind::Thischain)))
        }
    }

    pub(crate) fn verify_val_peer_event(
        logs: &[Log],
        master: H160,
        added: bool,
        peer: H160,
        operation: H256,
    ) -> Result<&Log, Error<T>> {
        let topic = sp_io::hashing::keccak_256(b"MasterPeerChange(address,bool,bytes32)");
        let mut matches = logs.iter().filter(|log| {
            log.address.0 == master.0
                && log.topics.first().is_some_and(|t| t.0 == topic)
                && log.data.0.get(32..64) == Some(operation.as_bytes())
        });
        let log = matches.next().ok_or(Error::<T>::UnknownEvent)?;
        ensure!(
            matches.next().is_none()
                && log.topics.len() == 2
                && !log.is_removed()
                && log.log_index.is_some(),
            Error::<T>::InvalidFunctionInput
        );
        ensure!(
            log.topics[1].0[..12] == [0u8; 12] && log.topics[1].0[12..] == peer.0,
            Error::<T>::WrongPendingPeer
        );
        let expected = ethabi::encode(&[
            ethabi::Token::Bool(!added),
            ethabi::Token::FixedBytes(operation.0.to_vec()),
        ]);
        ensure!(log.data.0 == expected, Error::<T>::WrongPendingPeer);
        Ok(log)
    }

    fn peer_method(input: &[u8]) -> Result<(bool, H160, H256), Error<T>> {
        let (fun, arg_pos, tail, added) = if let Some(tail) =
            input.strip_prefix(&*ADD_PEER_BY_PEER_ID.get_or_init(init_add_peer_by_peer_fn))
        {
            (
                &ADD_PEER_BY_PEER_FN,
                ADD_PEER_BY_PEER_TX_HASH_ARG_POS,
                tail,
                true,
            )
        } else if let Some(tail) =
            input.strip_prefix(&*REMOVE_PEER_BY_PEER_ID.get_or_init(init_remove_peer_by_peer_fn))
        {
            (
                &REMOVE_PEER_BY_PEER_FN,
                REMOVE_PEER_BY_PEER_TX_HASH_ARG_POS,
                tail,
                false,
            )
        } else {
            fail!(Error::<T>::UnknownMethodId);
        };

        let tokens = (*fun.get().ok_or(Error::<T>::UnknownMethodId)?)
            .decode_input(tail)
            .map_err(|_| Error::<T>::EthAbiDecodingError)?;
        ensure!(
            ethabi::encode(&tokens) == tail,
            Error::<T>::InvalidFunctionInput
        );
        let argument_peer = tokens
            .first()
            .and_then(|token| token.clone().into_address())
            .ok_or(Error::<T>::InvalidFunctionInput)?;
        let request_hash = parse_hash_from_call::<T>(tokens, arg_pos)?;
        Ok((added, H160(argument_peer.0), request_hash))
    }

    /// Tries to parse a method call on one of old Sora contracts (XOR and VAL).
    ///
    /// Since the XOR and VAL contracts don't have the same interface and events that the modern
    /// bridge contract have, and since they can't be changed we have to provide a special parsing
    /// flow for some of the methods that we might use.
    pub fn parse_old_incoming_request_method_call(
        incoming_request: LoadIncomingTransactionRequest<T>,
        tx: Transaction,
    ) -> Result<IncomingRequest<T>, Error<T>> {
        let (added, argument_peer, request_hash) = Self::peer_method(&tx.input.0)?;
        ensure!(
            incoming_request.network_id == T::GetEthNetworkId::get()
                && incoming_request.kind
                    == if added {
                        IncomingTransactionRequestKind::AddPeerCompat
                    } else {
                        IncomingTransactionRequestKind::RemovePeerCompat
                    },
            Error::<T>::InvalidFunctionInput
        );
        let author = incoming_request.author;
        let oc_request: OffchainRequest<T> =
            Requests::<T>::get(T::GetEthNetworkId::get(), request_hash)
                .ok_or(Error::<T>::UnknownRequest)?;
        let (peer_address, peer_account_id) = match oc_request {
            OffchainRequest::Outgoing(OutgoingRequest::AddPeerCompat(request), _) if added => {
                (request.peer_address, request.peer_account_id)
            }
            OffchainRequest::Outgoing(OutgoingRequest::RemovePeerCompat(request), _) if !added => {
                (request.peer_address, request.peer_account_id)
            }
            _ => fail!(Error::<T>::InvalidFunctionInput),
        };
        ensure!(
            peer_address.0 == argument_peer.0,
            Error::<T>::InvalidFunctionInput
        );
        let contract = match tx.to {
            Some(x) if x.0 == Self::val_master_contract_address().0 => ChangePeersContract::VAL,
            _ => fail!(Error::<T>::UnknownContractAddress),
        };
        let at_height = tx
            .block_number
            .ok_or(Error::<T>::EthTransactionIsPending)?
            .as_u64();
        let request = IncomingRequest::ChangePeersCompat(IncomingChangePeersCompat {
            peer_account_id,
            peer_address,
            added,
            contract,
            author,
            tx_hash: incoming_request.hash,
            at_height,
            timepoint: incoming_request.timepoint,
            network_id: incoming_request.network_id,
        });
        Ok(request)
    }

    /// Tries to parse incoming request from the given pre-request and transaction receipt.
    ///
    /// The transaction should be approved and contain a known event from which the request
    /// is built.
    pub(crate) fn parse_incoming_request(
        tx_receipt: TransactionReceipt,
        incoming_pre_request: LoadIncomingTransactionRequest<T>,
    ) -> Result<IncomingRequest<T>, Error<T>> {
        let inconsistent = || Error::<T>::JsonDeserializationError;
        ensure!(
            tx_receipt.transaction_hash.0 == incoming_pre_request.hash.0,
            inconsistent()
        );
        let height = tx_receipt.block_number.ok_or_else(inconsistent)?;
        let block_hash = tx_receipt.block_hash.ok_or_else(inconsistent)?;
        ensure!(
            tx_receipt.logs.iter().all(|log| {
                log.transaction_hash == Some(tx_receipt.transaction_hash)
                    && log.block_number == Some(height)
                    && log.block_hash == Some(block_hash)
                    && log.transaction_index == Some(tx_receipt.transaction_index)
                    && !log.is_removed()
            }),
            inconsistent()
        );
        if incoming_pre_request.kind.peer_change_direction().is_some() {
            let net = incoming_pre_request.network_id;
            let tx = incoming_pre_request.hash;
            let key = Self::peer_change_load_with_key(net, tx, incoming_pre_request.kind)
                .map_or(tx, |(key, _, _)| key);
            crate::recovery::ensure_peer_receipt_active::<T>(net, tx, key)?;
        }
        if tx_receipt.status == Some(0u64.into()) && tx_receipt.logs.is_empty() {
            let network = incoming_pre_request.network_id;
            let kind = incoming_pre_request.kind;
            if network == T::GetEthNetworkId::get() && kind.peer_change_direction().is_some() {
                if let Some((load, _)) =
                    Self::peer_change_load(network, incoming_pre_request.hash, kind).filter(
                        |(_, operation)| crate::ValMasterRequestEpoch::<T>::contains_key(operation),
                    )
                {
                    ensure!(load == incoming_pre_request, inconsistent());
                    Self::confirm_failed_peer_transaction(network, &tx_receipt)
                        .map_err(|_| Error::<T>::FinalizedApprovalUnavailable)?;
                }
            }
            return Err(Error::<T>::EthTransactionIsFailed);
        }
        ensure!(tx_receipt.status == Some(1u64.into()), inconsistent());
        if sp_io::storage::exists(common::recovery::POLICY_STORAGE_KEY)
            && matches!(
                incoming_pre_request.kind,
                IncomingTransactionRequestKind::Transfer
                    | IncomingTransactionRequestKind::TransferXOR
            )
        {
            ensure!(!tx_receipt.from.is_zero(), inconsistent());
            ensure!(
                tx_receipt.logs.iter().any(|log| {
                    log.topics.first().map(|topic| topic.0) == Some(DEPOSIT_TOPIC.0)
                        && Self::ensure_known_contract(
                            H160(log.address.0),
                            incoming_pre_request.network_id,
                        )
                        .is_ok()
                }),
                Error::<T>::UnknownEvent
            );
            return Self::parse_attributed_transfer(tx_receipt, incoming_pre_request, None);
        }
        let kind = incoming_pre_request.kind;
        let network_id = incoming_pre_request.network_id;

        if let Some(added) = kind.peer_change_direction() {
            let Some((load, bound)) =
                Self::peer_change_load(network_id, incoming_pre_request.hash, kind)
            else {
                // An old load without an operation reference must await reconciliation.
                return Err(Error::<T>::JsonDeserializationError);
            };
            ensure!(load == incoming_pre_request, Error::<T>::WrongPendingPeer);
            if network_id == T::GetEthNetworkId::get()
                && crate::ValMasterRequestEpoch::<T>::contains_key(bound)
            {
                return Self::parse_governed_peer_receipt(&tx_receipt, load, bound, added);
            }

            let tx = Self::load_tx(incoming_pre_request.hash, network_id)?;
            ensure!(
                tx.to == tx_receipt.to
                    && tx.from == tx_receipt.from
                    && tx.block_hash == Some(block_hash)
                    && tx.block_number == Some(height)
                    && tx.transaction_index == Some(tx_receipt.transaction_index),
                inconsistent()
            );
            let (call_added, peer, operation) = Self::peer_method(&tx.input.0)?;
            ensure!(added == call_added, Error::<T>::InvalidFunctionInput);
            ensure!(bound == operation, Error::<T>::WrongPendingPeer);
            let incoming = if kind.is_compat() {
                Self::parse_old_incoming_request_method_call(incoming_pre_request, tx)?
            } else {
                ensure!(
                    tx.to.map(|to| to.0) == Some(Self::bridge_contract_address(network_id).0),
                    Error::<T>::UnknownContractAddress
                );
                let event = Self::parse_main_event(network_id, &tx_receipt.logs, kind)?;
                ensure!(
                    matches!(&event, ContractEvent::ChangePeers(address, removed) if *address == peer && *removed != added),
                    Error::<T>::InvalidFunctionInput
                );
                let mut incoming = IncomingRequest::<T>::try_from_contract_event(
                    event,
                    incoming_pre_request,
                    height.as_u64(),
                )?;
                if let IncomingRequest::ChangePeers(change) = &mut incoming {
                    if !added {
                        change.peer_account_id = crate::PendingPeer::<T>::get(network_id);
                    }
                }
                incoming
            };
            incoming.ensure_control_binding()?;
            return Ok(incoming);
        }

        let at_height = height.as_u64();
        let call = Self::parse_main_event(network_id, &tx_receipt.logs, kind)?;
        let incoming =
            IncomingRequest::<T>::try_from_contract_event(call, incoming_pre_request, at_height)?;
        incoming
            .ensure_control_binding()
            .map_err(|_| inconsistent())?;
        Ok(incoming)
    }

    /// Checks that the given contract address is known to the bridge network.
    ///
    /// There are special cases for XOR and VAL contracts.
    pub fn ensure_known_contract(to: EthAddress, network_id: T::NetworkId) -> Result<(), Error<T>> {
        if network_id == T::GetEthNetworkId::get() {
            ensure!(
                to == BridgeContractAddress::<T>::get(network_id)
                    || to == Self::val_master_contract_address(),
                Error::<T>::UnknownContractAddress
            );
        } else {
            ensure!(
                to == BridgeContractAddress::<T>::get(network_id),
                Error::<T>::UnknownContractAddress
            );
        }
        Ok(())
    }

    /// Handles registered networks.
    pub(crate) fn offchain()
    where
        T: CreateSignedTransaction<<T as Config>::RuntimeCall>,
    {
        if stopped_by_guardian_halt() || stopped_by_recovery::<T>() {
            return;
        }
        let s_networks_ids = StorageValueRef::persistent(STORAGE_NETWORK_IDS_KEY);

        let finalized_head = match Self::handle_substrate() {
            Ok(v) => v,
            Err(_e) => {
                return;
            }
        };

        let network_ids = s_networks_ids
            .get::<BTreeSet<T::NetworkId>>()
            .ok()
            .flatten()
            .unwrap_or_default();
        for network_id in network_ids {
            Self::handle_network(network_id, finalized_head);
        }
    }
}

/// Separated components of a secp256k1 signature.
#[derive(
    Encode,
    Decode,
    DecodeWithMemTracking,
    Eq,
    PartialEq,
    Clone,
    PartialOrd,
    Ord,
    Debug,
    scale_info::TypeInfo,
)]
#[cfg_attr(feature = "std", derive(Serialize, Deserialize))]
#[cfg_attr(any(test, feature = "runtime-benchmarks"), derive(Default))]
#[repr(C)]
pub struct SignatureParams {
    pub r: [u8; 32],
    pub s: [u8; 32],
    pub v: u8,
}

impl SignatureParams {
    pub(crate) fn has_low_s(&self) -> bool {
        common::eth::has_low_s(&self.s)
    }

    /// Storage and RPC expose raw parity; Ethereum clients add 27 for `ecrecover`.
    /// Accept the historical wire spelling without exporting 54/55 to those clients.
    pub(crate) fn canonical_recovery_id(mut self) -> Option<Self> {
        self.v = match self.v {
            0 | 1 => self.v,
            27 | 28 => self.v - 27,
            _ => return None,
        };
        Some(self)
    }

    pub(crate) fn from_ecdsa_signature(signature: &ecdsa::Signature) -> Self {
        let mut r = [0u8; 32];
        r.copy_from_slice(&signature.0[..32]);
        let mut s = [0u8; 32];
        s.copy_from_slice(&signature.0[32..64]);
        let v = signature.0[64];
        Self { r, s, v }
    }

    fn to_bytes(&self) -> [u8; 65] {
        let mut arr = [0u8; 65];
        arr[..32].copy_from_slice(&self.r[..]);
        arr[32..64].copy_from_slice(&self.s[..]);
        arr[64] = self.v;
        arr
    }
}

impl fmt::Display for SignatureParams {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(&format!(
            "SignatureParams {{\n\tr: {},\n\ts: {},\n\tv: {}\n}}",
            self.r.to_hex::<String>(),
            self.s.to_hex::<String>(),
            [self.v].to_hex::<String>()
        ))
    }
}
