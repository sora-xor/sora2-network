// SPDX-License-Identifier: BSD-4-Clause

use crate::*;
use bridge_types::recovery as markers;
use codec::{DecodeAll, MaxEncodedLen};
use common::recovery as policy;
use sp_io::hashing::blake2_256;

/// The governance attestation identifies Ethereum state. Each OCW checks the
/// canonical finalized anchor, implementation and unused bit before signing.
#[derive(
    Clone,
    Encode,
    Decode,
    DecodeWithMemTracking,
    MaxEncodedLen,
    scale_info::TypeInfo,
    Debug,
    PartialEq,
    Eq,
)]
pub struct ValReapproval {
    pub ethereum_height: u64,
    pub ethereum_hash: H256,
    pub retired_approvals: [u8; 32],
    pub custody_review: Option<H256>,
    pub digest: [u8; 32],
    pub epoch: u64,
    pub queued_at: u64,
    pub locally_finalized: bool,
    sender: [u8; 32],
    recipient: H160,
    historical_markers: Option<([u8; 32], Option<[u8; 32]>)>,
}

// Exact wire layouts written by the checkpoint's HASHI ownership and pending
// BridgeProxy liability adapters. Terminal, extinguished and anomaly records
// cannot establish a debited, unsettled withdrawal.
#[derive(Decode)]
struct HistoricalHashi<A> {
    tag: [u8; 8],
    checkpoint: [u8; 32],
    evidence: [u8; 32],
    request: [u8; 32],
    status: [u8; 32],
    owner: [u8; 32],
    effective_owner: [u8; 32],
    transfer: Option<(A, Balance)>,
    extinguished: bool,
    refundable: bool,
}

#[derive(Decode)]
struct HistoricalLiability {
    tag: [u8; 8],
    checkpoint: [u8; 32],
    source: [u8; 32],
    sender: [u8; 32],
    owner: [u8; 32],
    effective_owner: [u8; 32],
    evidence: [u8; 32],
    extinguished: bool,
    refundable: bool,
}

impl<T: Config> Pallet<T> {
    pub fn val_reapproval_weight() -> Weight {
        let max_payload = *T::BlockLength::get()
            .max
            .get(frame_support::dispatch::DispatchClass::Operational);
        common::prelude::constants::EXTRINSIC_FIXED_WEIGHT
            .saturating_add(T::DbWeight::get().reads_writes(80, 13))
            .saturating_add(Self::approval_reconciliation_weight_for(MAX_PEERS as u32))
            .saturating_add(Self::approval_message_weight(u64::from(max_payload)))
            .saturating_add(Self::approval_message_weight(512 * 1024))
            .saturating_add(Weight::from_parts(2_000_000_000, 336 * 1024))
    }

    pub(crate) fn val_counterpart_allowed(
        network: T::NetworkId,
        hash: H256,
        sender: &[u8; 32],
        recipient: H160,
    ) -> Result<(), Error<T>> {
        ensure!(
            network == T::GetEthNetworkId::get()
                && network == 0u32.into()
                && !crate::recovery::recovery_in_progress()
                && !sp_io::storage::exists(&markers::hashi_key(network, hash))
                && !sp_io::storage::exists(&markers::message_key(
                    GenericNetworkId::EVMLegacy(0),
                    hash
                ))
                && sender != &policy::ATTACKER_ACCOUNT
                && recipient.0 != policy::ATTACKER_EVM
                && !sp_io::storage::exists(&policy::attacker_registry_account_key(sender))
                && !sp_io::storage::exists(&policy::attacker_registry_evm_key(&recipient.0)),
            Error::<T>::RecoveryHalted
        );
        Ok(())
    }

    // These records have fixed layouts and fit in 512 bytes. Refuse unrecognized
    // sizes before allocation, including a malformed value behind a known prefix.
    fn val_marker_bytes(key: &[u8]) -> Result<Option<Vec<u8>>, Error<T>> {
        let mut buf = [0u8; 512];
        match sp_io::storage::read(key, &mut buf, 0) {
            None => Ok(None),
            Some(n) if n as usize <= buf.len() => Ok(Some(buf[..n as usize].to_vec())),
            _ => Err(Error::<T>::RecoveryHalted),
        }
    }

    fn val_markers(
        network: T::NetworkId,
        hash: H256,
    ) -> Result<Option<(Vec<u8>, Option<Vec<u8>>)>, Error<T>> {
        let native = Self::val_marker_bytes(&markers::historical_hashi_key(network, hash))?;
        let proxy = Self::val_marker_bytes(&markers::historical_message_key(
            GenericNetworkId::EVMLegacy(0),
            hash,
        ))?;
        match (native, proxy) {
            (None, None) => Ok(None),
            (Some(native), proxy) => Ok(Some((native, proxy))),
            _ => Err(Error::<T>::RecoveryHalted),
        }
    }

    fn proxy_keys(hash: H256, sender: &[u8; 32]) -> [Vec<u8>; 2] {
        use frame_support::{Blake2_128Concat, StorageHasher, Twox64Concat};
        let network = GenericNetworkId::EVMLegacy(0);
        let message = Blake2_128Concat::hash(hash.as_bytes());
        let sender_key = [
            frame_support::storage::storage_prefix(b"BridgeProxy", b"Senders").as_slice(),
            &network.using_encoded(Twox64Concat::hash),
            &message,
        ]
        .concat();
        let tx_key = [
            frame_support::storage::storage_prefix(b"BridgeProxy", b"Transactions").as_slice(),
            &(network, sender).using_encoded(Blake2_128Concat::hash),
            &message,
        ]
        .concat();
        [sender_key, tx_key]
    }

    fn val_checkpoint_items(
        network: T::NetworkId,
        hash: H256,
        request: &[u8],
        votes: &[u8],
        proxy_keys: &[Vec<u8>; 2],
    ) -> [(Vec<u8>, Option<Vec<u8>>); 5] {
        [
            (
                Requests::<T>::hashed_key_for(network, hash),
                Some(request.to_vec()),
            ),
            (
                RequestStatuses::<T>::hashed_key_for(network, hash),
                Some(RequestStatus::ApprovalsReady.encode()),
            ),
            (
                RequestApprovals::<T>::hashed_key_for(network, hash),
                Some(votes.to_vec()),
            ),
            (proxy_keys[0].clone(), None),
            (proxy_keys[1].clone(), None),
        ]
    }

    /// The recovery checkpoint used state trie V0. Its long values remain inline.
    /// The five expected values are derived from current storage.
    fn verified_val_checkpoint(
        root: H256,
        proof: &ValCheckpointProof,
        items: &[(Vec<u8>, Option<Vec<u8>>); 5],
    ) -> bool {
        let nodes: Vec<_> = proof.iter().map(|n| n.to_vec()).collect();
        sp_trie::verify_trie_proof::<sp_trie::LayoutV0<sp_runtime::traits::BlakeTwo256>, _, _, _>(
            &root, &nodes, items,
        )
        .is_ok()
    }

    fn checked_val_native_marker(
        transfer: &OutgoingTransfer<T>,
        sender: [u8; 32],
        request: &[u8],
        native: &[u8],
    ) -> Result<HistoricalHashi<AssetIdOf<T>>, Error<T>> {
        let h = HistoricalHashi::<AssetIdOf<T>>::decode_all(&mut &native[..])
            .map_err(|_| Error::<T>::RecoveryHalted)?;
        ensure!(
            h.tag == *b"snxhash1"
                && h.checkpoint == policy::CHECKPOINT_HASH
                && h.evidence != [0; 32]
                && h.request == blake2_256(request)
                && h.status == RequestStatus::ApprovalsReady.using_encoded(blake2_256)
                && h.owner == sender
                && h.effective_owner == sender
                && h.transfer == Some((transfer.asset_id, transfer.amount))
                && !h.extinguished
                && !h.refundable,
            Error::<T>::RecoveryHalted
        );
        Ok(h)
    }

    fn validate_val_history(
        transfer: &OutgoingTransfer<T>,
        hash: H256,
        sender: [u8; 32],
        request: &[u8],
        proof: &ValCheckpointProof,
        previous: Option<&ValReapproval>,
    ) -> Result<Option<([u8; 32], Option<[u8; 32]>)>, Error<T>> {
        let Some((native, proxy)) = Self::val_markers(transfer.network_id, hash)? else {
            ensure!(proof.is_empty(), Error::<T>::InvalidFunctionInput);
            return Ok(None);
        };
        let h = Self::checked_val_native_marker(transfer, sender, request, &native)?;
        let native_hash = blake2_256(&native);
        let Some(proxy) = proxy else {
            let keys = Self::proxy_keys(hash, &sender);
            ensure!(
                keys.iter().all(|key| !sp_io::storage::exists(key)),
                Error::<T>::RecoveryHalted
            );
            let prior = previous.is_some_and(|r| r.historical_markers == Some((native_hash, None)));
            if !prior || !proof.is_empty() {
                let key = RequestApprovals::<T>::hashed_key_for(transfer.network_id, hash);
                let mut bytes = [0u8; 5 + 65 * MAX_PEERS];
                let n = sp_io::storage::read(&key, &mut bytes, 0)
                    .filter(|n| *n as usize <= bytes.len())
                    .ok_or(Error::<T>::InsufficientCurrentApprovals)?;
                let items = Self::val_checkpoint_items(
                    transfer.network_id,
                    hash,
                    request,
                    &bytes[..n as usize],
                    &keys,
                );
                ensure!(
                    !proof.is_empty()
                        && Self::verified_val_checkpoint(
                            H256(policy::CHECKPOINT_STATE_ROOT),
                            proof,
                            &items
                        ),
                    Error::<T>::RecoveryHalted
                );
            }
            return Ok(Some((native_hash, None)));
        };
        ensure!(proof.is_empty(), Error::<T>::InvalidFunctionInput);
        let p = HistoricalLiability::decode_all(&mut &proxy[..])
            .map_err(|_| Error::<T>::RecoveryHalted)?;
        ensure!(
            p.tag == *b"snxpend1"
                && p.checkpoint == h.checkpoint
                && p.evidence != [0; 32]
                && p.source != [0; 32]
                && p.owner == sender
                && p.sender == blake2_256(&sender)
                && p.effective_owner == sender
                && !p.extinguished
                && !p.refundable,
            Error::<T>::RecoveryHalted
        );
        Ok(Some((native_hash, Some(blake2_256(&proxy)))))
    }

    /// This capability is checked only for collecting V2 signatures or marking
    /// a paid request done. Ordinary registration, cancellation, refund and
    /// BridgeProxy accounting continue to honor both original markers.
    pub(crate) fn ensure_val_approval_or_settlement(
        network: T::NetworkId,
        hash: H256,
    ) -> Result<(), Error<T>> {
        if network != T::GetEthNetworkId::get() {
            return crate::recovery::ensure_outgoing_active::<T>(network, hash);
        }
        let Some(record) = ReauthorizedValWithdrawals::<T>::get(hash) else {
            ensure!(
                !ReauthorizedValWithdrawals::<T>::contains_key(hash),
                Error::<T>::RecoveryHalted
            );
            return crate::recovery::ensure_outgoing_active::<T>(network, hash);
        };
        Self::val_counterpart_allowed(network, hash, &record.sender, record.recipient)?;
        let markers = Self::val_markers(network, hash)?
            .map(|(a, b)| (blake2_256(&a), b.map(|bytes| blake2_256(&bytes))));
        if matches!(markers, Some((_, None))) {
            ensure!(
                Self::proxy_keys(hash, &record.sender)
                    .iter()
                    .all(|k| !sp_io::storage::exists(k)),
                Error::<T>::RecoveryHalted
            );
        }
        ensure!(
            markers == record.historical_markers
                && OutgoingSigningDigests::<T>::get(network, hash) == Some(record.digest),
            Error::<T>::RecoveryHalted
        );
        Ok(())
    }

    fn retired_val_signatures(
        network: T::NetworkId,
        hash: H256,
        transfer: &OutgoingTransfer<T>,
        require_full_quorum: bool,
    ) -> Result<[u8; 32], Error<T>> {
        let key = RequestApprovals::<T>::hashed_key_for(network, hash);
        ensure!(
            sp_io::storage::read(&key, &mut [], 0)
                .is_none_or(|len| len as usize <= 5 + 65 * MAX_PEERS),
            Error::<T>::TooManyApprovals
        );
        let signatures = RequestApprovals::<T>::get(network, hash);
        // A partially executed legacy rotation can postpone or change the live snapshot.
        // Only typed checkpoint withdrawals may consult the independently archived peers.
        let archived = if sp_io::storage::exists(&markers::historical_hashi_key(network, hash)) {
            crate::peer_repair::archived_val_roster::<T>(network)
        } else {
            None
        };
        let members: BTreeSet<Vec<u8>> = match archived {
            Some(ids) => ids,
            None => LegacyValApprovalPeers::<T>::get()
                .ok_or(Error::<T>::InsufficientCurrentApprovals)?
                .iter()
                .map(Encode::encode)
                .collect(),
        };
        ensure!(
            !members.is_empty() && members.len() <= MAX_PEERS && signatures.len() <= members.len(),
            Error::<T>::InsufficientCurrentApprovals
        );
        let legacy = transfer.to_legacy_val_abi(hash)?;
        let digest = common::eth::prepare_message(&legacy.raw);
        let mut recovered = BTreeSet::new();
        for signature in &signatures {
            ensure!(signature.has_low_s(), Error::<T>::InvalidSignature);
            let signature = signature
                .clone()
                .canonical_recovery_id()
                .ok_or(Error::<T>::InvalidSignature)?;

            let key = Self::recover_prepared_message_signer(&digest, &signature)
                .ok_or(Error::<T>::InvalidSignature)?;
            let signer = sp_runtime::MultiSigner::Ecdsa(key).into_account().encode();
            ensure!(
                members.contains(&signer) && recovered.insert(signer),
                Error::<T>::InvalidSignature
            );
        }
        ensure!(
            if require_full_quorum {
                recovered.len() >= majority(members.len())
            } else {
                members.len() == 3 && recovered.len() >= 2
            },
            Error::<T>::InsufficientCurrentApprovals
        );
        Ok(signatures.using_encoded(blake2_256))
    }

    pub(crate) fn set_val_custody_decision(
        network: T::NetworkId,
        bridge: &T::AccountId,
        hash: H256,
        ethereum_height: u64,
        ethereum_hash: H256,
        review: Option<H256>,
    ) -> DispatchResult {
        ensure!(network == 0u32.into(), Error::<T>::UnknownNetwork);
        if let Some(evidence) = review {
            Self::active_val_master_domain()?;
            ensure!(
                ethereum_height != 0 && !ethereum_hash.is_zero() && !evidence.is_zero(),
                Error::<T>::InvalidFunctionInput
            );
            ensure!(
                BridgeStatuses::<T>::get(network) == Some(BridgeStatus::Initialized)
                    && !PendingBridgeSignatureVersions::<T>::contains_key(network)
                    && !PendingPeer::<T>::contains_key(network),
                Error::<T>::ContractIsInMigrationStage
            );
            let roster_key = Peers::<T>::hashed_key_for(network);
            let multisig_key = bridge_multisig::Accounts::<T>::hashed_key_for(bridge);
            ensure!(
                sp_io::storage::read(&roster_key, &mut [], 0)
                    .is_some_and(|n| n as usize <= 5 + 32 * MAX_PEERS)
                    && sp_io::storage::read(&multisig_key, &mut [], 0)
                        .is_some_and(|n| n as usize <= 16 + 32 * MAX_PEERS),
                Error::<T>::NotEnoughPeers
            );
            let peers = Peers::<T>::get(network);
            let multisig =
                bridge_multisig::Accounts::<T>::get(bridge).ok_or(Error::<T>::NotEnoughPeers)?;
            ensure!(
                peers.len() >= 3
                    && peers.len() <= MAX_PEERS
                    && peers.iter().eq(multisig.signatories.iter()),
                Error::<T>::NotEnoughPeers
            );
            ensure!(
                RequestStatuses::<T>::get(network, hash) == Some(RequestStatus::ApprovalsReady)
                    && !OutgoingSigningDigests::<T>::contains_key(network, hash)
                    && !ValMasterRequestEpoch::<T>::contains_key(hash)
                    && !ReauthorizedValWithdrawals::<T>::contains_key(hash),
                Error::<T>::RequestIsNotReady
            );
            let key = Requests::<T>::hashed_key_for(network, hash);
            ensure!(
                sp_io::storage::read(&key, &mut [], 0).is_some_and(|n| n <= 512),
                Error::<T>::UnknownRequest
            );
            let stored = Requests::<T>::get(network, hash).ok_or(Error::<T>::UnknownRequest)?;
            let Some((outgoing @ OutgoingRequest::Transfer(transfer), id)) = stored.as_outgoing()
            else {
                return Err(Error::<T>::ExpectedOutgoingRequest.into());
            };
            ensure!(
                id == hash
                    && OffchainRequest::outgoing(outgoing.clone()).hash() == hash
                    && transfer.network_id == network
                    && transfer.asset_id == common::VAL.into()
                    && transfer.uses_legacy_master_contract_path()
                    && transfer.amount > 0
                    && !transfer.to.is_zero(),
                Error::<T>::InvalidFunctionInput
            );
            let sender = transfer
                .from
                .encode()
                .try_into()
                .map_err(|_| Error::<T>::InvalidFunctionInput)?;
            Self::val_counterpart_allowed(network, hash, &sender, transfer.to)?;
            let Some((native, None)) = Self::val_markers(network, hash)? else {
                return Err(Error::<T>::RecoveryHalted.into());
            };
            Self::checked_val_native_marker(transfer, sender, &stored.encode(), &native)?;
            ensure!(
                Self::proxy_keys(hash, &sender)
                    .iter()
                    .all(|k| !sp_io::storage::exists(k)),
                Error::<T>::RecoveryHalted
            );
            ValCustodyReviewDecisions::<T>::insert(
                hash,
                (
                    ethereum_height,
                    ethereum_hash,
                    evidence,
                    ValMasterEpoch::<T>::get(),
                ),
            );
        } else {
            ensure!(
                ValCustodyReviewDecisions::<T>::contains_key(hash),
                Error::<T>::CustodyReviewRequired
            );
            ValCustodyReviewDecisions::<T>::remove(hash);
        }
        Self::deposit_event(Event::ValCustodyReviewRecorded(
            hash,
            ethereum_height,
            ethereum_hash,
            review,
        ));
        Ok(())
    }

    pub(crate) fn reauthorize_val(
        hash: H256,
        ethereum_height: u64,
        ethereum_hash: H256,
        custody_review: Option<H256>,
        proof: &ValCheckpointProof,
    ) -> DispatchResult {
        let network = T::GetEthNetworkId::get();
        Self::active_val_master_domain()?;
        ensure!(
            ethereum_height != 0 && !ethereum_hash.is_zero(),
            Error::<T>::InvalidFunctionInput
        );
        ensure!(
            BridgeStatuses::<T>::get(network) == Some(BridgeStatus::Initialized)
                && !PendingBridgeSignatureVersions::<T>::contains_key(network),
            Error::<T>::ContractIsInMigrationStage
        );
        let key = Requests::<T>::hashed_key_for(network, hash);
        ensure!(
            sp_io::storage::read(&key, &mut [], 0).is_some_and(|n| n <= 512),
            Error::<T>::UnknownRequest
        );
        let stored = Requests::<T>::get(network, hash).ok_or(Error::<T>::UnknownRequest)?;
        let Some((outgoing @ OutgoingRequest::Transfer(transfer), stored_hash)) =
            stored.as_outgoing()
        else {
            return Err(Error::<T>::ExpectedOutgoingRequest.into());
        };
        ensure!(
            transfer.network_id == network
                && stored_hash == hash
                && OffchainRequest::outgoing(outgoing.clone()).hash() == hash
                && transfer.asset_id == common::VAL.into()
                && transfer.uses_legacy_master_contract_path()
                && transfer.amount != 0
                && !transfer.to.is_zero(),
            Error::<T>::InvalidFunctionInput
        );
        let sender: [u8; 32] = transfer
            .from
            .encode()
            .try_into()
            .map_err(|_| Error::<T>::InvalidFunctionInput)?;
        Self::val_counterpart_allowed(network, hash, &sender, transfer.to)?;
        ensure!(
            sp_io::storage::read(
                &assets::AssetInfosV2::<T>::hashed_key_for(transfer.asset_id),
                &mut [],
                0
            )
            .is_some_and(|n| n as usize <= crate::cutover::MAX_METADATA),
            Error::<T>::InvalidFunctionInput
        );
        transfer.validate()?;
        let previous = ReauthorizedValWithdrawals::<T>::get(hash);
        ensure!(
            previous.is_some() || !ReauthorizedValWithdrawals::<T>::contains_key(hash),
            Error::<T>::RecoveryHalted
        );
        let historical_markers = Self::validate_val_history(
            transfer,
            hash,
            sender,
            &stored.encode(),
            proof,
            previous.as_ref(),
        )?;
        let digest =
            common::eth::prepare_message(outgoing.to_eth_abi_for_registration(hash)?.as_raw())
                .serialize();
        let status = RequestStatuses::<T>::get(network, hash);
        if !proof.is_empty() {
            ensure!(
                status == Some(RequestStatus::ApprovalsReady)
                    && !OutgoingSigningDigests::<T>::contains_key(network, hash)
                    && !ValMasterRequestEpoch::<T>::contains_key(hash)
                    && !ReauthorizedValWithdrawals::<T>::contains_key(hash),
                Error::<T>::RequestIsNotReady
            );
        }
        let retained_review = previous
            .as_ref()
            .and_then(|p| p.custody_review)
            .or(custody_review);
        let epoch = ValMasterEpoch::<T>::get();
        let (retired_approvals, locally_finalized) = if let Some(mut old) = previous {
            ensure!(
                old.digest == digest
                    && old.historical_markers == historical_markers
                    && matches!(
                        status,
                        Some(RequestStatus::ApprovalsReady | RequestStatus::Pending)
                    ),
                Error::<T>::RequestIsNotReady
            );
            if old.epoch == epoch {
                if old.ethereum_height != ethereum_height || old.ethereum_hash != ethereum_hash {
                    // Correct an attested anchor without discarding any votes for
                    // the identical authorization or repeating its custody work.
                    old.ethereum_height = ethereum_height;
                    old.ethereum_hash = ethereum_hash;
                    ReauthorizedValWithdrawals::<T>::insert(hash, old);
                    Self::deposit_event(Event::ValWithdrawalReauthorized(
                        hash,
                        H256(digest),
                        ethereum_height,
                        ethereum_hash,
                    ));
                }
                return Ok(());
            }
            (old.retired_approvals, old.locally_finalized)
        } else if let Some(previous_epoch) = ValMasterRequestEpoch::<T>::get(hash) {
            // A replacement can interrupt a transfer originally registered under
            // V2. Its original status determines whether custody already finalized.
            ensure!(
                previous_epoch < epoch
                    && historical_markers.is_none()
                    && OutgoingSigningDigests::<T>::get(network, hash) == Some(digest)
                    && matches!(
                        status,
                        Some(RequestStatus::Pending | RequestStatus::ApprovalsReady)
                    ),
                Error::<T>::RequestIsNotReady
            );
            let finalized = status == Some(RequestStatus::ApprovalsReady);
            if !finalized {
                use orml_traits::MultiReservableCurrency;
                let bridge = Self::bridge_account(network).ok_or(Error::<T>::UnknownNetwork)?;
                ensure!(
                    <T as assets::Config>::Currency::reserved_balance(transfer.asset_id, &bridge)
                        >= transfer.amount,
                    Error::<T>::FailedToUnreserve
                );
            }
            let key = RequestApprovals::<T>::hashed_key_for(network, hash);
            ensure!(
                sp_io::storage::read(&key, &mut [], 0)
                    .is_none_or(|n| n as usize <= 5 + 65 * MAX_PEERS),
                Error::<T>::TooManyApprovals
            );
            (
                RequestApprovals::<T>::get(network, hash).using_encoded(blake2_256),
                finalized,
            )
        } else if historical_markers.is_none()
            && ReservedValCutover::<T>::get(network, hash) == Some(transfer.amount)
        {
            let held = Error::<T>::CutoverReconciliationRequired.into();
            ensure!(
                status == Some(RequestStatus::Broken(held, held))
                    && AwaitingReconciliation::<T>::contains_key(network, hash)
                    && !OutgoingSigningDigests::<T>::contains_key(network, hash),
                Error::<T>::RequestIsNotReady
            );
            // LS-1 authenticated the signers and the complete reserve inventory.
            let old = RequestApprovals::<T>::get(network, hash);
            ensure!(old.len() <= MAX_PEERS, Error::<T>::TooManyApprovals);
            (old.using_encoded(blake2_256), false)
        } else {
            ensure!(
                status == Some(RequestStatus::ApprovalsReady)
                    && !OutgoingSigningDigests::<T>::contains_key(network, hash)
                    && !ValMasterRequestEpoch::<T>::contains_key(hash),
                Error::<T>::RequestIsNotReady
            );
            (
                if matches!(historical_markers, Some((_, None))) {
                    ensure!(
                        custody_review.is_some_and(|review| !review.is_zero()),
                        Error::<T>::InvalidFunctionInput
                    );
                    Self::retired_val_signatures(network, hash, transfer, false)?
                } else {
                    Self::retired_val_signatures(network, hash, transfer, true)?
                },
                true,
            )
        };
        let max = T::MaxRequestsPerQueue::get().min(2048) as usize;
        let size = sp_io::storage::read(&RequestsQueue::<T>::hashed_key_for(network), &mut [], 0);
        ensure!(
            size.is_none_or(|s| s as usize <= 5 + 32 * max),
            Error::<T>::RequestsQueueFull
        );
        let mut queue = RequestsQueue::<T>::get(network);
        if !queue.contains(&hash) {
            ensure!(queue.len() < max, Error::<T>::RequestsQueueFull);
            queue.push(hash);
        }
        Self::commit_val_master_epoch(hash)?;
        ReauthorizedValWithdrawals::<T>::insert(
            hash,
            ValReapproval {
                ethereum_height,
                ethereum_hash,
                retired_approvals,
                custody_review: retained_review,
                digest,
                epoch,
                queued_at: frame_system::Pallet::<T>::block_number().unique_saturated_into(),
                locally_finalized,
                sender,
                recipient: transfer.to,
                historical_markers,
            },
        );
        if !locally_finalized {
            ReservedValCutover::<T>::remove(network, hash);
            AwaitingReconciliation::<T>::remove(network, hash);
        }
        // Retire only the approval sets. The original custody transition,
        // signed request, account index and reconstruction markers are immutable.
        RequestApprovals::<T>::remove(network, hash);
        RequestApprovers::<T>::remove(network, hash);
        OutgoingSigningDigests::<T>::insert(network, hash, digest);
        RequestStatuses::<T>::insert(network, hash, RequestStatus::Pending);
        RequestsQueue::<T>::insert(network, queue);
        Self::deposit_event(Event::ValWithdrawalReauthorized(
            hash,
            H256(digest),
            ethereum_height,
            ethereum_hash,
        ));
        Ok(())
    }

    pub(crate) fn ensure_val_receipt_timepoint(
        network: T::NetworkId,
        hash: H256,
        timepoint: &BridgeTimepoint<T>,
        expected_height: Option<u64>,
    ) -> Result<(), Error<T>> {
        if network == T::GetEthNetworkId::get()
            && ValMasterRequestEpoch::<T>::contains_key(hash)
            && matches!(
                Requests::<T>::get(network, hash),
                Some(OffchainRequest::Outgoing(OutgoingRequest::Transfer(_), _))
            )
        {
            ensure!(
                matches!(
                    timepoint.height,
                    bridge_multisig::MultiChainHeight::Sidechain(height) if expected_height.is_none_or(|expected| expected == height)
                ),
                Error::<T>::RequestIsNotReady
            );
        }
        Ok(())
    }

    pub(crate) fn settlement_status(
        network: T::NetworkId,
        hash: H256,
        status: &RequestStatus,
    ) -> bool {
        *status == RequestStatus::ApprovalsReady
            || (*status == RequestStatus::Pending
                && network == T::GetEthNetworkId::get()
                && ReauthorizedValWithdrawals::<T>::get(hash).is_some_and(|r| r.locally_finalized))
    }
}

#[cfg(test)]
mod checkpoint_tests {
    use super::*;
    use crate::tests::mock::{EthBridge, Runtime};

    #[test]
    fn checkpoint_requires_original_custody_and_both_absence_paths_at_the_same_root() {
        let hash = H256::repeat_byte(12);
        let owner = [11; 32];
        let request = &[0x57; 160];
        let keys = EthBridge::proxy_keys(hash, &owner);
        for fault in 0..5 {
            let mut ext = sp_io::TestExternalities::new_with_state_version(
                Default::default(),
                sp_core::storage::StateVersion::V0,
            );
            ext.execute_with(|| {
                sp_io::storage::set(&Requests::<Runtime>::hashed_key_for(0, hash), request);
                let status = if fault == 1 {
                    RequestStatus::Done
                } else {
                    RequestStatus::ApprovalsReady
                };
                RequestStatuses::<Runtime>::insert(0, hash, status);
                if fault == 2 || fault == 3 {
                    sp_io::storage::set(&keys[fault - 2], b"tracked");
                }
            });
            ext.commit_all().unwrap();
            let votes = vec![0x55u8; 131];
            let votes_key = RequestApprovals::<Runtime>::hashed_key_for(0, hash);
            ext.execute_with(|| sp_io::storage::set(&votes_key, &votes));
            ext.commit_all().unwrap();
            let backend = ext.as_backend();
            let root = *backend.root();
            let items = EthBridge::val_checkpoint_items(0, hash, request, &votes, &keys);
            let nodes =
                sp_trie::generate_trie_proof::<sp_trie::LayoutV0<sp_core::Blake2Hasher>, _, _, _>(
                    backend.backend_storage(),
                    root,
                    items.iter().map(|(key, _)| key),
                )
                .unwrap();
            if fault == 0 {
                assert!(sp_trie::verify_trie_proof::<
                    sp_trie::LayoutV1<sp_core::Blake2Hasher>,
                    _,
                    _,
                    _,
                >(&root, &nodes, &items)
                .is_err());
            }
            let mut proof: ValCheckpointProof = nodes
                .into_iter()
                .map(|n| n.try_into().unwrap())
                .collect::<Vec<_>>()
                .try_into()
                .unwrap();
            if fault == 4 {
                proof.clear();
            }
            assert_eq!(
                EthBridge::verified_val_checkpoint(root, &proof, &items),
                fault == 0
            );
            for i in 0..3 {
                let mut wrong = items.clone();
                wrong[i].1 = Some(b"changed".to_vec());
                assert!(!EthBridge::verified_val_checkpoint(root, &proof, &wrong));
            }
            assert!(!EthBridge::verified_val_checkpoint(
                H256::repeat_byte(99),
                &proof,
                &items
            ));
        }
    }
}
