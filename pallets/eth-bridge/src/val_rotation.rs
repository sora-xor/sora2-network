// SPDX-License-Identifier: BSD-4-Clause
//! Bounded governance reconciliation of the one pending Ethereum peer rotation.
use crate::*;
use codec::{DecodeWithMemTracking, MaxEncodedLen};
use sp_runtime::traits::{Bounded, CheckedAdd, CheckedSub, One, Zero};

#[derive(
    Clone,
    Copy,
    Encode,
    Decode,
    DecodeWithMemTracking,
    MaxEncodedLen,
    Debug,
    PartialEq,
    Eq,
    scale_info::TypeInfo,
)]
pub enum ValRotationAction {
    Rebind,
    RebindWithRecordedAcknowledgement { receipt: H256 },
}

impl<T: Config> Pallet<T> {
    fn val_rotation_request(hash: H256) -> Result<OutgoingRequest<T>, Error<T>> {
        let network = T::GetEthNetworkId::get();
        let key = Requests::<T>::hashed_key_for(network, hash);
        ensure!(
            sp_io::storage::read(&key, &mut [], 0).is_some_and(|n| n <= 1024),
            Error::<T>::WrongPendingPeer
        );
        let (r, stored) = Requests::<T>::get(network, hash)
            .and_then(OffchainRequest::into_outgoing)
            .ok_or(Error::<T>::WrongPendingPeer)?;
        ensure!(
            stored == hash
                && r.network_id() == network
                && OffchainRequest::outgoing(r.clone()).hash() == hash,
            Error::<T>::WrongPendingPeer
        );
        Ok(r)
    }

    pub(crate) fn val_rotation_pair(
        primary: H256,
        compat: H256,
    ) -> Result<(OutgoingRequest<T>, OutgoingRequest<T>), Error<T>> {
        let network = T::GetEthNetworkId::get();
        let main = Self::val_rotation_request(primary)?;
        let leg = Self::val_rotation_request(compat)?;
        let (who, address, added, _) = main.peer_change().ok_or(Error::<T>::WrongPendingPeer)?;
        let related = match (&main, &leg) {
            (OutgoingRequest::AddPeer(a), OutgoingRequest::AddPeerCompat(b)) => {
                a.nonce.checked_add(&One::one()).unwrap_or_else(Zero::zero) == b.nonce
                    && a.timepoint == b.timepoint
            }
            (OutgoingRequest::RemovePeer(a), OutgoingRequest::RemovePeerCompat(b)) => {
                a.compat_hash == Some(compat)
                    && a.nonce
                        .checked_sub(&One::one())
                        .unwrap_or_else(Bounded::max_value)
                        == b.nonce
                    && a.timepoint == b.timepoint
            }
            _ => false,
        };
        ensure!(
            related
                && primary != compat
                && !address.is_zero()
                && leg.peer_change() == Some((who, address, added, true))
                && leg.author() == main.author()
                && AuthorityAccount::<T>::get().as_ref() == Some(main.author())
                && PendingPeer::<T>::get(network).as_ref() == Some(who)
                && frame_system::Pallet::<T>::consumers(who) > 0,
            Error::<T>::WrongPendingPeer
        );
        for (key, hash) in [(false, primary), (true, compat)] {
            ensure!(
                PendingPeerOperation::<T>::get(network, key) == Some((hash, address, added)),
                Error::<T>::WrongPendingPeer
            );
            for actor in [who, main.author()] {
                let account: [u8; 32] = actor
                    .encode()
                    .try_into()
                    .map_err(|_| Error::<T>::InvalidFunctionInput)?;
                Self::val_counterpart_allowed(network, hash, &account, address)?;
            }
        }
        Ok((main, leg))
    }

    // A ready primary has applied the native address/member change exactly once.
    // Addition itself is completed by the second receipt; removal occurs at outgoing quorum.
    pub(crate) fn val_rotation_local_state(
        account: &T::AccountId,
        address: H160,
        added: bool,
        primary_applied: bool,
    ) -> Result<(), Error<T>> {
        let net = T::GetEthNetworkId::get();
        let present = !added && !primary_applied;
        Self::ensure_val_rotation_mapping(net, account, address, added == primary_applied)?;
        let bridge = Self::bridge_account(net).ok_or(Error::<T>::UnknownNetwork)?;
        let multisig =
            bridge_multisig::Accounts::<T>::get(bridge).ok_or(Error::<T>::UnknownPeerId)?;
        ensure!(
            Peers::<T>::get(net).contains(account) == present
                && multisig.is_signatory(account) == present,
            Error::<T>::WrongPendingPeer
        );
        Ok(())
    }

    pub(crate) fn reconcile_val_rotation(
        primary: H256,
        compat: H256,
        action: ValRotationAction,
    ) -> DispatchResult {
        let net = T::GetEthNetworkId::get();
        let (main, leg) = Self::val_rotation_pair(primary, compat)?;
        let (who, address, added, _) = main.peer_change().ok_or(Error::<T>::WrongPendingPeer)?;
        let legacy = LegacyValRotationPair::<T>::get() == Some((primary, compat));
        let old = ValMasterRequestEpoch::<T>::get(primary);
        ensure!(
            old == ValMasterRequestEpoch::<T>::get(compat) && (old.is_some() || legacy),
            Error::<T>::WrongPendingPeer
        );
        let held = Error::<T>::CutoverReconciliationRequired.into();
        let mut statuses = Vec::new();
        for (hash, other) in [(primary, compat), (compat, primary)] {
            let status = RequestStatuses::<T>::get(net, hash).ok_or(Error::<T>::UnknownRequest)?;
            ensure!(
                matches!(
                    status,
                    RequestStatus::Pending | RequestStatus::ApprovalsReady | RequestStatus::Done
                ) || (legacy
                    && status == RequestStatus::Broken(held, held)
                    && AwaitingReconciliation::<T>::contains_key(net, hash)),
                Error::<T>::RequestIsNotReady
            );
            ensure!(
                ValMasterPeerAck::<T>::get(hash).is_none_or(|paired| paired == other),
                Error::<T>::WrongPendingPeer
            );
            ensure!(
                sp_io::storage::read(
                    &RequestApprovals::<T>::hashed_key_for(net, hash),
                    &mut [],
                    0
                )
                .is_none_or(|n| n as usize <= 5 + 65 * MAX_PEERS)
                    && sp_io::storage::read(
                        &RequestApprovers::<T>::hashed_key_for(net, hash),
                        &mut [],
                        0
                    )
                    .is_none_or(|n| n as usize <= 5 + 32 * MAX_PEERS),
                Error::<T>::TooManyApprovals
            );
            statuses.push(status);
        }
        let applied = matches!(
            statuses[0],
            RequestStatus::ApprovalsReady | RequestStatus::Done
        ) || ValPeerApplied::<T>::contains_key(primary);
        Self::val_rotation_local_state(who, address, added, applied)?;
        // Even with empty native vote sets, a quorum for a previously signable
        // governed rotation may have left the peers. Only LS-1 can unwind its
        // explicitly never-authorized unsigned legacy pair; this call only rebinds.
        Self::active_val_master_domain()?;
        let current = ValMasterEpoch::<T>::get();
        ensure!(old != Some(current), Error::<T>::RequestIsNotReady);
        let sync = PendingEthPeersSync::<T>::get();
        match (
            legacy,
            sync.acknowledged(false),
            sync.acknowledged(true),
            action,
        ) {
            (
                true,
                main_done,
                val_done,
                ValRotationAction::RebindWithRecordedAcknowledgement { receipt },
            ) if main_done != val_done => {
                let reference = LoadToIncomingRequestHash::<T>::try_get(net, receipt)
                    .map_err(|_| Error::<T>::WrongPendingPeer)?;
                let key = Requests::<T>::hashed_key_for(net, reference);
                ensure!(
                    sp_io::storage::read(&key, &mut [], 0).is_some_and(|n| n <= 1024),
                    Error::<T>::WrongPendingPeer
                );
                let (observed, stored) = Requests::<T>::get(net, reference)
                    .and_then(OffchainRequest::into_incoming)
                    .ok_or(Error::<T>::WrongPendingPeer)?;
                ensure!(
                    stored == reference
                        && OffchainRequest::incoming(observed.clone()).hash() == reference
                        && observed.hash() == receipt
                        && observed.network_id() == net
                        && RequestStatuses::<T>::get(net, reference) == Some(RequestStatus::Done)
                        && matches!(
                            (&observed, val_done),
                            (IncomingRequest::ChangePeers(_), false)
                                | (IncomingRequest::ChangePeersCompat(_), true)
                        ),
                    Error::<T>::WrongPendingPeer
                );
                observed.ensure_control_binding()?;
                let (ack, other) = if val_done {
                    (compat, primary)
                } else {
                    (primary, compat)
                };
                ValMasterPeerAck::<T>::insert(ack, other);
                LegacyValRotationProgress::<T>::insert(
                    primary,
                    (compat, sync.clone(), Some(receipt)),
                );
                PendingEthPeersSync::<T>::kill();
            }
            (true, false, false, ValRotationAction::Rebind) => {
                LegacyValRotationProgress::<T>::insert(
                    primary,
                    (compat, sync, Option::<H256>::None),
                );
                PendingEthPeersSync::<T>::kill();
            }
            (false, _, _, ValRotationAction::Rebind) => (),
            _ => return Err(Error::<T>::WrongPendingPeer.into()),
        }
        for ((req, hash), status) in [(&main, primary), (&leg, compat)].into_iter().zip(statuses) {
            let digest =
                common::eth::prepare_message(req.to_eth_abi_for_registration(hash)?.as_raw())
                    .serialize();
            if old.is_some() {
                ensure!(
                    OutgoingSigningDigests::<T>::get(net, hash) == Some(digest),
                    Error::<T>::InvalidSignature
                );
            } else {
                ensure!(
                    !OutgoingSigningDigests::<T>::contains_key(net, hash),
                    Error::<T>::InvalidSignature
                );
            }
            let previous = old.unwrap_or(0);
            ensure!(
                !ValPeerRetiredVotes::<T>::contains_key(hash, previous),
                Error::<T>::WrongPendingPeer
            );
            ValPeerRetiredVotes::<T>::insert(
                hash,
                previous,
                (
                    status.clone(),
                    RequestApprovals::<T>::get(net, hash),
                    RequestApprovers::<T>::get(net, hash),
                ),
            );
            if matches!(status, RequestStatus::ApprovalsReady | RequestStatus::Done) {
                ValPeerApplied::<T>::insert(hash, ());
            }
            Self::commit_val_master_epoch(hash)?;
            ValPeerReboundAt::<T>::insert(hash, frame_system::Pallet::<T>::block_number());
            OutgoingSigningDigests::<T>::insert(net, hash, digest);
            AwaitingReconciliation::<T>::remove(net, hash);
            if status == RequestStatus::Done || ValMasterPeerAck::<T>::contains_key(hash) {
                // This leg needs no more signatures, and consumed proofs stay in the archive.
                Self::clear_request_signatures(net, &hash);
                RequestStatuses::<T>::insert(net, hash, RequestStatus::Done);
                Self::remove_request_from_queue(net, &hash);
                continue;
            }
            Self::clear_request_signatures(net, &hash);
            RequestsQueue::<T>::try_mutate(net, |queue| -> DispatchResult {
                if !queue.contains(&hash) {
                    ensure!(
                        queue.len() < T::MaxRequestsPerQueue::get() as usize,
                        Error::<T>::RequestsQueueFull
                    );
                    queue.push(hash);
                }
                Ok(())
            })?;
            RequestStatuses::<T>::insert(net, hash, RequestStatus::Pending);
            Self::deposit_event(Event::<T>::RequestRegistered(hash));
        }
        LegacyValRotationPair::<T>::kill();
        Ok(())
    }
}
