use super::*;
use crate::tests::mock::{EthBridge, ExtBuilder, Runtime, RuntimeOrigin, State};
use common::PSWAP;
use orml_traits::MultiCurrency;

type Migration = MigratePendingHashi<Runtime>;
type Currency = <Runtime as assets::Config>::Currency;

fn enqueue(body: OutgoingRequest<Runtime>) -> H256 {
    let entry = OffchainRequest::outgoing(body);
    let hash = entry.hash();
    Requests::<Runtime>::insert(0, hash, entry);
    RequestsQueue::<Runtime>::append(0, hash);
    RequestStatuses::<Runtime>::insert(0, hash, RequestStatus::Pending);
    hash
}

fn transfer(nonce: u32, amount: Balance) -> H256 {
    enqueue(OutgoingRequest::Transfer(OutgoingTransfer {
        from: AccountId32::new([5; 32]),
        to: H160::repeat_byte(19),
        asset_id: PSWAP.into(),
        amount,
        nonce: nonce.into(),
        network_id: 0,
        timepoint: Default::default(),
    }))
}

fn reserve(value: Balance) {
    let bridge = BridgeAccount::<Runtime>::get(0).unwrap();
    Currency::deposit(PSWAP.into(), &bridge, value).unwrap();
    Currency::reserve(PSWAP.into(), &bridge, value).unwrap();
}

fn begin() {
    frame_system::BlockHash::<Runtime>::insert(0, H256(common::recovery::GENESIS_HASH));
    SnapshotPendingHashi::<Runtime>::on_runtime_upgrade();
}

fn finish() {
    let mut cursor = None;
    // Room for a full-depth authority index search.
    for _ in 0..(12 + PEER_SEARCH_DEPTH / PEER_SEARCH_PER_STEP + 1) {
        let weight = Migration::step_weight(cursor.unwrap_or(Phase::Inventory(0)));
        let mut meter = WeightMeter::with_limit(weight);
        cursor = Migration::step(cursor, &mut meter).unwrap();
        assert!(meter.consumed().all_lte(weight));
        if cursor.is_none() {
            return;
        }
    }
    panic!("bounded fixture failed to finish");
}

fn record_signature(state: &State, hash: H256, idx: usize) -> SignatureParams {
    let r = Migration::outgoing(hash).unwrap().unwrap();
    let (_, account, seed) = &state.networks[&0].ocw_keypairs[idx];
    let key = secp256k1::SecretKey::parse(seed).unwrap();
    let raw = r.to_eth_abi(hash).unwrap();
    let (sig, parity) = secp256k1::sign(&common::eth::prepare_message(raw.as_raw()), &key);
    let mut proof = SignatureParams {
        r: [0; 32],
        s: [0; 32],
        v: parity.serialize(),
    };
    proof.r.copy_from_slice(&sig.serialize()[..32]);
    proof.s.copy_from_slice(&sig.serialize()[32..]);
    RequestApprovals::<Runtime>::mutate(0, hash, |v| v.insert(proof.clone()));
    RequestApprovers::<Runtime>::mutate(0, hash, |v| v.insert(account.clone()));
    proof
}

#[test]
fn cutover_preserves_current_quorum_and_binds_only_valid_partial_approvals() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        BridgeSignatureVersions::<Runtime>::insert(0, BridgeSignatureVersion::V3);
        reserve(400);
        let zero = transfer(1, 100);
        let partial = transfer(2, 100);
        let quorum = transfer(3, 100);
        let invalid = transfer(4, 100);
        record_signature(&state, partial, 0);
        let peers = Peers::<Runtime>::get(0);
        for i in 0..majority(peers.len()) {
            record_signature(&state, quorum, i);
        }
        let proof = record_signature(&state, invalid, 1);
        RequestApprovers::<Runtime>::remove(0, invalid);
        let snapshot = RequestsQueue::<Runtime>::get(0);
        begin();
        let first = Migration::step_weight(Phase::Inventory(0));
        let before = sp_io::storage::root(sp_runtime::StateVersion::V1);
        assert!(matches!(
            Migration::step(
                None,
                &mut WeightMeter::with_limit(first.saturating_sub(Weight::from_parts(1, 0)))
            ),
            Err(SteppedMigrationError::InsufficientWeight { .. })
        ));
        assert_eq!(before, sp_io::storage::root(sp_runtime::StateVersion::V1));
        finish();
        for h in [zero, partial] {
            let req = Migration::outgoing(h).unwrap().unwrap();
            assert_eq!(
                OutgoingSigningDigests::<Runtime>::get(0, h),
                Some(Pallet::<Runtime>::registration_digest(&req, h, false).unwrap())
            );
        }
        assert!(OutgoingSigningDigests::<Runtime>::get(0, quorum).is_none());
        assert_eq!(
            RequestStatuses::<Runtime>::get(0, quorum),
            Some(RequestStatus::Pending)
        );
        assert!(AwaitingReconciliation::<Runtime>::contains_key(0, invalid));
        assert!(RequestApprovals::<Runtime>::get(0, invalid).contains(&proof));
        assert!(!RequestsQueue::<Runtime>::get(0).contains(&invalid));
        assert_eq!(RequestsQueue::<Runtime>::get(0).len() + 1, snapshot.len());
        assert_eq!(
            Currency::reserved_balance(PSWAP.into(), &BridgeAccount::<Runtime>::get(0).unwrap()),
            400
        );
        let after = sp_io::storage::root(sp_runtime::StateVersion::V1);
        begin();
        finish();
        assert_eq!(after, sp_io::storage::root(sp_runtime::StateVersion::V1));
    })
}

#[test]
fn cutover_counts_outgoing_and_prepared_incoming_claims_before_allocating_pooled_reserve() {
    let (mut ext, _) = ExtBuilder::default().build();
    ext.execute_with(|| {
        reserve(200);
        let a = transfer(1, 100);
        let b = transfer(2, 100);
        let incoming =
            OffchainRequest::<Runtime>::incoming(IncomingRequest::Transfer(IncomingTransfer {
                from: H160::repeat_byte(7),
                to: AccountId32::new([6; 32]),
                asset_id: PSWAP.into(),
                asset_kind: AssetKind::Thischain,
                amount: 50,
                author: AccountId32::new([6; 32]),
                tx_hash: H256::repeat_byte(88),
                at_height: 20,
                timepoint: Default::default(),
                network_id: 0,
                should_take_fee: false,
            }));
        let claim = incoming.hash();
        Requests::<Runtime>::insert(0, claim, incoming);
        RequestsQueue::<Runtime>::append(0, claim);
        RequestStatuses::<Runtime>::insert(0, claim, RequestStatus::Pending);
        begin();
        finish();
        for h in [a, b] {
            assert!(AwaitingReconciliation::<Runtime>::contains_key(0, h));
            assert!(OutgoingSigningDigests::<Runtime>::get(0, h).is_none());
        }
        assert_eq!(RequestsQueue::<Runtime>::get(0), vec![claim]);
        assert_eq!(
            Currency::reserved_balance(PSWAP.into(), &BridgeAccount::<Runtime>::get(0).unwrap()),
            200
        );
    })
}

#[test]
fn cutover_quarantine_unknown_liabilities_and_unrelated_new_registrations_remain_closed() {
    let (mut ext, _) = ExtBuilder::default().build();
    ext.execute_with(|| {
        reserve(300);
        let held = transfer(1, 100);
        let unknown = transfer(2, 100);
        let known = transfer(3, 100);
        sp_io::storage::set(
            &bridge_types::recovery::historical_hashi_key(0u32, held),
            &[],
        );
        let malformed = vec![0u8; MAX_REQUEST + 1];
        sp_io::storage::set(&Requests::<Runtime>::hashed_key_for(0, unknown), &malformed);
        begin();
        let fresh = transfer(4, 100);
        OutgoingSigningDigests::<Runtime>::insert(0, fresh, [9u8; 32]);
        finish();
        assert_eq!(
            RequestStatuses::<Runtime>::get(0, held),
            Some(RequestStatus::Pending)
        );
        assert!(RequestsQueue::<Runtime>::get(0).contains(&held));
        assert!(!AwaitingReconciliation::<Runtime>::contains_key(0, held));
        assert!(AwaitingReconciliation::<Runtime>::contains_key(0, known));
        assert!(AwaitingReconciliation::<Runtime>::contains_key(0, unknown));
        assert_eq!(
            sp_io::storage::get(&Requests::<Runtime>::hashed_key_for(0, unknown))
                .unwrap()
                .as_ref(),
            malformed.as_slice()
        );
        assert_eq!(
            OutgoingSigningDigests::<Runtime>::get(0, fresh),
            Some([9u8; 32])
        );
    })
}

fn add_pair() -> (H256, H256, AccountId32, H160) {
    let author = AuthorityAccount::<Runtime>::get().unwrap();
    let who = AccountId32::new([42; 32]);
    let address = H160::repeat_byte(42);
    frame_system::Pallet::<Runtime>::inc_providers(&who);
    frame_system::Pallet::<Runtime>::inc_consumers(&who).unwrap();
    PendingPeer::<Runtime>::insert(0, &who);
    let main = enqueue(OutgoingRequest::AddPeer(OutgoingAddPeer {
        author: author.clone(),
        peer_account_id: who.clone(),
        peer_address: address,
        nonce: 25,
        network_id: 0,
        timepoint: Default::default(),
    }));
    let compat = enqueue(OutgoingRequest::AddPeerCompat(OutgoingAddPeerCompat {
        author,
        peer_account_id: who.clone(),
        peer_address: address,
        nonce: 26,
        network_id: 0,
        timepoint: Default::default(),
    }));
    (main, compat, who, address)
}

#[test]
fn cutover_cancels_only_the_exact_unsigned_peer_pair_and_preserves_published_evidence() {
    for signed in [false, true] {
        let (mut ext, state) = ExtBuilder::default().build();
        ext.execute_with(|| {
            let (main, compat, who, address) = add_pair();
            if signed {
                record_signature(&state, compat, 0);
            }
            begin();
            finish();
            for h in [main, compat] {
                assert!(OutgoingSigningDigests::<Runtime>::get(0, h).is_none());
            }
            assert!(RequestsQueue::<Runtime>::get(0).is_empty());
            if signed {
                assert_eq!(PendingPeer::<Runtime>::get(0), Some(who.clone()));
                assert_eq!(
                    PendingPeerOperation::<Runtime>::get(0, false),
                    Some((main, address, true))
                );
                assert_eq!(
                    PendingPeerOperation::<Runtime>::get(0, true),
                    Some((compat, address, true))
                );
                assert_eq!(RequestApprovals::<Runtime>::get(0, compat).len(), 1);
                assert_eq!(frame_system::Pallet::<Runtime>::consumers(&who), 1);
                assert_eq!(
                    LegacyValRotationPair::<Runtime>::get(),
                    Some((main, compat))
                );
                let domain = crate::ValMasterDomain {
                    version: 2,
                    chain_id: 1,
                    master: crate::val_master::VAL_MASTER_PROXY,
                    implementation: H160::repeat_byte(12),
                    runtime_code_hash: H256::repeat_byte(19),
                };
                ValMasterContractAddress::<Runtime>::put(domain.master);
                frame_support::assert_ok!(EthBridge::set_val_master_domain(
                    RuntimeOrigin::root(),
                    Some(domain)
                ));
                frame_support::assert_ok!(EthBridge::reconcile_val_peer_rotation(
                    RuntimeOrigin::root(),
                    main,
                    compat,
                    ValRotationAction::Rebind
                ));
                assert_eq!(
                    ValPeerRetiredVotes::<Runtime>::get(compat, 0)
                        .unwrap()
                        .1
                        .len(),
                    1
                );
                assert!(RequestApprovals::<Runtime>::get(0, compat).is_empty());
                for h in [main, compat] {
                    assert!(OutgoingSigningDigests::<Runtime>::contains_key(0, h));
                    assert!(RequestsQueue::<Runtime>::get(0).contains(&h));
                }
                assert_eq!(frame_system::Pallet::<Runtime>::consumers(&who), 1);
            } else {
                assert!(PendingPeer::<Runtime>::get(0).is_none());
                assert_eq!(frame_system::Pallet::<Runtime>::consumers(&who), 0);
                for h in [main, compat] {
                    assert!(matches!(
                        RequestStatuses::<Runtime>::get(0, h),
                        Some(RequestStatus::Failed(_))
                    ));
                }
            }
        })
    }
}

#[test]
fn cutover_leaves_conflicting_rotation_and_oversized_snapshot_unchanged() {
    let (mut ext, _) = ExtBuilder::default().build();
    ext.execute_with(|| {
        let (_, compat, who, _) = add_pair();
        let mismatch = (H256::repeat_byte(4), H160::repeat_byte(5), false);
        PendingPeerOperation::<Runtime>::insert(0, true, mismatch);
        begin();
        finish();
        assert_eq!(PendingPeer::<Runtime>::get(0), Some(who));
        assert_eq!(
            PendingPeerOperation::<Runtime>::get(0, true),
            Some(mismatch)
        );
        assert!(AwaitingReconciliation::<Runtime>::contains_key(0, compat));
    });
    let (mut ext, _) = ExtBuilder::default().build();
    ext.execute_with(|| {
        let bytes = vec![3; MAX_QUEUE as usize * 32 + 6];
        let key = RequestsQueue::<Runtime>::hashed_key_for(0);
        sp_io::storage::set(&key, &bytes);
        begin();
        finish();
        assert!(HashiCutoverUnreadable::<Runtime>::exists());
        assert!(HashiCutoverSnapshot::<Runtime>::get().is_none());
        assert_eq!(
            sp_io::storage::get(&key).unwrap().as_ref(),
            bytes.as_slice()
        );
    });
}

#[test]
fn cutover_attests_only_reserved_pending_val_with_the_exact_legacy_route_and_valid_authors() {
    for mismatch in [false, true] {
        let (mut ext, state) = ExtBuilder::default().build();
        ext.execute_with(|| {
            let asset = common::VAL.into();
            BridgeSignatureVersions::<Runtime>::insert(0, BridgeSignatureVersion::V3);
            ValMasterContractAddress::<Runtime>::put(crate::val_master::VAL_MASTER_PROXY);
            let token = crate::val_master::VAL_TOKEN;
            let old = RegisteredSidechainToken::<Runtime>::get(0, asset).unwrap();
            RegisteredSidechainAsset::<Runtime>::remove(0, old);
            RegisteredSidechainToken::<Runtime>::insert(0, asset, token);
            RegisteredSidechainAsset::<Runtime>::insert(0, token, asset);
            let bridge = BridgeAccount::<Runtime>::get(0).unwrap();
            Currency::deposit(asset, &bridge, 125).unwrap();
            Currency::reserve(asset, &bridge, 125).unwrap();
            let hash = enqueue(OutgoingRequest::Transfer(OutgoingTransfer {
                from: AccountId32::new([5; 32]),
                to: H160::repeat_byte(19),
                asset_id: asset,
                amount: 125,
                nonce: 70,
                network_id: 0,
                timepoint: Default::default(),
            }));
            record_signature(&state, hash, 0);
            if mismatch {
                RequestApprovers::<Runtime>::remove(0, hash);
            }
            begin();
            finish();
            assert_eq!(
                ReservedValCutover::<Runtime>::get(0, hash),
                (!mismatch).then_some(125)
            );
            assert!(AwaitingReconciliation::<Runtime>::contains_key(0, hash));
            assert!(OutgoingSigningDigests::<Runtime>::get(0, hash).is_none());
            assert_eq!(Currency::reserved_balance(asset, &bridge), 125);
            assert_eq!(RequestApprovals::<Runtime>::get(0, hash).len(), 1);
        })
    }
}

#[test]
fn cutover_does_not_normalize_legacy_wire_signatures_or_conflicting_peer_bindings() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        reserve(200);
        let wire = transfer(1, 100);
        let mut proof = record_signature(&state, wire, 0);
        proof.v += 27;
        RequestApprovals::<Runtime>::insert(0, wire, BTreeSet::from([proof.clone()]));
        let conflicting = transfer(2, 100);
        record_signature(&state, conflicting, 1);
        let peer = &state.networks[&0].ocw_keypairs[1].1;
        PeerAddress::<Runtime>::insert(0, peer, H160::repeat_byte(31));
        begin();
        finish();
        for hash in [wire, conflicting] {
            assert!(AwaitingReconciliation::<Runtime>::contains_key(0, hash));
            assert!(OutgoingSigningDigests::<Runtime>::get(0, hash).is_none());
            let result = Pallet::<Runtime>::reset_request_signatures(
                crate::tests::mock::RuntimeOrigin::root(),
                0,
                hash,
            )
            .unwrap_err();
            assert_eq!(
                result.error,
                Error::<Runtime>::RequestStatusNotResettable.into()
            );
            assert_eq!(RequestApprovals::<Runtime>::get(0, hash).len(), 1);
        }
    });
}

#[test]
fn unsigned_stale_rotation_releases_its_consumer_before_capturing_the_legacy_roster() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        ValMasterContractAddress::<Runtime>::put(crate::val_master::VAL_MASTER_PROXY);
        let roster = Peers::<Runtime>::get(0);
        let bridge = BridgeAccount::<Runtime>::get(0).unwrap();
        bridge_multisig::Accounts::<Runtime>::insert(
            bridge,
            bridge_multisig::MultisigAccount::new(roster.iter().cloned().collect()),
        );
        for (_, id, seed) in &state.networks[&0].ocw_keypairs {
            let secret = secp256k1::SecretKey::parse(seed).unwrap();
            let address = common::eth::public_key_to_eth_address(
                &secp256k1::PublicKey::from_secret_key(&secret),
            );
            PeerAddress::<Runtime>::insert(0, id, address);
            PeerAccountId::<Runtime>::insert(0, address, id);
        }
        let (primary, compat, subject, _) = add_pair();
        begin();
        assert!(LegacyValApprovalPeers::<Runtime>::get().is_none());
        assert_eq!(frame_system::Pallet::<Runtime>::consumers(&subject), 1);
        finish();
        assert_eq!(LegacyValApprovalPeers::<Runtime>::get(), Some(roster));
        assert!(PendingPeer::<Runtime>::get(0).is_none());
        assert_eq!(frame_system::Pallet::<Runtime>::consumers(&subject), 0);
        for hash in [primary, compat] {
            assert_eq!(
                RequestStatuses::<Runtime>::get(0, hash),
                Some(RequestStatus::Failed(
                    Error::<Runtime>::CutoverReconciliationRequired.into()
                ))
            );
            assert!(!RequestsQueue::<Runtime>::get(0).contains(&hash));
        }
    });
}

#[test]
fn cutover_snapshots_the_authenticated_legacy_roster_once_and_declines_partial_bindings() {
    for incomplete in [false, true] {
        let (mut ext, state) = ExtBuilder::default().build();
        ext.execute_with(|| {
            ValMasterContractAddress::<Runtime>::put(crate::val_master::VAL_MASTER_PROXY);
            let roster = Peers::<Runtime>::get(0);
            let bridge = BridgeAccount::<Runtime>::get(0).unwrap();
            bridge_multisig::Accounts::<Runtime>::insert(
                bridge,
                bridge_multisig::MultisigAccount::new(roster.iter().cloned().collect()),
            );
            for (i, (_, id, seed)) in state.networks[&0].ocw_keypairs.iter().enumerate() {
                let secret = secp256k1::SecretKey::parse(seed).unwrap();
                let address = common::eth::public_key_to_eth_address(
                    &secp256k1::PublicKey::from_secret_key(&secret),
                );
                PeerAddress::<Runtime>::insert(0, id, address);
                if i == 0 && incomplete {
                    PeerAccountId::<Runtime>::remove(0, address);
                } else {
                    PeerAccountId::<Runtime>::insert(0, address, id);
                }
            }
            begin();
            assert_eq!(
                LegacyValApprovalPeers::<Runtime>::get(),
                (!incomplete).then_some(roster.clone())
            );
            Peers::<Runtime>::remove(0);
            begin();
            assert_eq!(
                LegacyValApprovalPeers::<Runtime>::get(),
                (!incomplete).then_some(roster)
            );
        });
    }
}

/// An Ethereum peer change approved under the previous runtime whose legs already left the
/// queue: `add_pair` registered by the authority, then both legs finalized as `statuses`.
fn unqueued_pair(statuses: [RequestStatus; 2]) -> (H256, H256, AccountId32, H160) {
    let (main, compat, who, address) = add_pair();
    RequestsQueue::<Runtime>::mutate(0, |queue| queue.retain(|h| *h != main && *h != compat));
    let author = AuthorityAccount::<Runtime>::get().unwrap();
    AccountRequests::<Runtime>::mutate(&author, |requests| {
        requests.push((0, main));
        requests.push((0, compat));
    });
    let [primary_status, compat_status] = statuses;
    RequestStatuses::<Runtime>::insert(0, main, primary_status);
    RequestStatuses::<Runtime>::insert(0, compat, compat_status);
    (main, compat, who, address)
}

#[test]
fn cutover_binds_an_approved_peer_pair_whose_legs_left_the_queue() {
    for (other_work, compat_status) in [
        (false, RequestStatus::ApprovalsReady),
        (true, RequestStatus::ApprovalsReady),
        (false, RequestStatus::Done),
    ] {
        let (mut ext, _) = ExtBuilder::default().build();
        ext.execute_with(|| {
            BridgeSignatureVersions::<Runtime>::insert(0, BridgeSignatureVersion::V3);
            let (main, compat, who, address) =
                unqueued_pair([RequestStatus::ApprovalsReady, compat_status.clone()]);
            let unrelated = other_work.then(|| {
                reserve(100);
                transfer(1, 100)
            });
            begin();
            assert_eq!(
                HashiCutoverSnapshot::<Runtime>::get().map(|s| s.len()),
                Some(usize::from(other_work))
            );
            finish();
            assert!(!HashiCutoverUnreadable::<Runtime>::exists());
            assert!(HashiCutoverSnapshot::<Runtime>::get().is_none());
            assert_eq!(PendingPeer::<Runtime>::get(0), Some(who.clone()));
            assert_eq!(
                PendingPeerOperation::<Runtime>::get(0, false),
                Some((main, address, true))
            );
            assert_eq!(
                PendingPeerOperation::<Runtime>::get(0, true),
                Some((compat, address, true))
            );
            assert_eq!(
                LegacyValRotationPair::<Runtime>::get(),
                Some((main, compat))
            );
            for (h, status) in [
                (main, RequestStatus::ApprovalsReady),
                (compat, compat_status.clone()),
            ] {
                assert_eq!(RequestStatuses::<Runtime>::get(0, h), Some(status));
                assert!(OutgoingSigningDigests::<Runtime>::get(0, h).is_none());
                assert!(!RequestsQueue::<Runtime>::get(0).contains(&h));
            }
            assert_eq!(frame_system::Pallet::<Runtime>::consumers(&who), 1);
            // The governed reconciliation accepts exactly this binding.
            assert!(Pallet::<Runtime>::val_rotation_pair(main, compat).is_ok());
            if let Some(h) = unrelated {
                assert!(
                    OutgoingSigningDigests::<Runtime>::contains_key(0, h)
                        || AwaitingReconciliation::<Runtime>::contains_key(0, h)
                );
            }
        })
    }
}

#[test]
fn cutover_leaves_an_unqueued_peer_pair_unbound_unless_it_is_exactly_identified_and_approved() {
    for case in 0..5 {
        let (mut ext, _) = ExtBuilder::default().build();
        ext.execute_with(|| {
            let statuses = match case {
                // A leg that is neither queued nor approved.
                0 => [RequestStatus::Pending, RequestStatus::ApprovalsReady],
                _ => [RequestStatus::ApprovalsReady, RequestStatus::ApprovalsReady],
            };
            let (main, compat, _, _) = unqueued_pair(statuses);
            let author = AuthorityAccount::<Runtime>::get().unwrap();
            match case {
                // The pending subject is not the newest change's peer.
                1 => PendingPeer::<Runtime>::insert(0, AccountId32::new([43; 32])),
                // A leg already carries a current signing commitment.
                2 => OutgoingSigningDigests::<Runtime>::insert(0, compat, [7; 32]),
                // A malformed newer row could hide the real change: fail closed.
                3 => {
                    let hidden = H256::repeat_byte(9);
                    sp_io::storage::set(
                        &Requests::<Runtime>::hashed_key_for(0, hidden),
                        &[0xff; 3],
                    );
                    AccountRequests::<Runtime>::mutate(&author, |r| r.push((0, hidden)))
                }
                // The pair is older than the bounded search depth.
                4 => AccountRequests::<Runtime>::mutate(&author, |r| {
                    r.extend((0..PEER_SEARCH_DEPTH).map(|n| (0, H256::from_low_u64_be(n.into()))))
                }),
                _ => (),
            }
            begin();
            finish();
            assert!(HashiCutoverUnreadable::<Runtime>::exists());
            assert!(PendingPeerOperation::<Runtime>::get(0, false).is_none());
            assert!(PendingPeerOperation::<Runtime>::get(0, true).is_none());
            assert!(LegacyValRotationPair::<Runtime>::get().is_none());
            assert!(HashiCutoverSnapshot::<Runtime>::get().is_none());
            for h in [main, compat] {
                assert!(!RequestsQueue::<Runtime>::get(0).contains(&h));
            }
        })
    }
}

#[test]
fn cutover_search_reaches_a_peer_pair_behind_newer_authority_rows_and_long_indexes() {
    for (older, newer) in [(0u64, 10u32), (2_099, 0), (2_099, PEER_SEARCH_DEPTH - 2)] {
        let (mut ext, _) = ExtBuilder::default().build();
        ext.execute_with(|| {
            let author = AuthorityAccount::<Runtime>::get().unwrap();
            AccountRequests::<Runtime>::insert(
                &author,
                (0..older)
                    .map(|n| (0, H256::from_low_u64_be(1_000_000 + n)))
                    .collect::<Vec<_>>(),
            );
            let (main, compat, _, address) =
                unqueued_pair([RequestStatus::ApprovalsReady, RequestStatus::ApprovalsReady]);
            // Newer authority rows: some readable non-peer requests, some pruned rows.
            reserve(1_000);
            let mut rows = Vec::new();
            for n in 0..newer {
                rows.push(if n % 2 == 0 && n < 10 {
                    transfer(100 + n, 1)
                } else {
                    H256::from_low_u64_be(n.into())
                });
            }
            AccountRequests::<Runtime>::mutate(&author, |r| {
                r.extend(rows.into_iter().map(|h| (0, h)))
            });
            begin();
            finish();
            assert!(!HashiCutoverUnreadable::<Runtime>::exists());
            assert_eq!(
                PendingPeerOperation::<Runtime>::get(0, false),
                Some((main, address, true))
            );
            assert_eq!(
                PendingPeerOperation::<Runtime>::get(0, true),
                Some((compat, address, true))
            );
            assert_eq!(
                LegacyValRotationPair::<Runtime>::get(),
                Some((main, compat))
            );
        })
    }
}

#[test]
fn cutover_search_steps_fit_the_peer_phase_budget_shape() {
    // A search step costs more than the plain peer phase, but only by its bounded reads.
    let peers = Migration::step_weight(Phase::Peers);
    let search = Migration::step_weight(Phase::PeerSearch(0, 0));
    assert!(peers.all_lte(search));
    assert_eq!(
        search,
        Migration::step_weight(Phase::PeerSearch(PEER_SEARCH_DEPTH - 1, 0))
    );
    assert!(
        Migration::max_steps().unwrap() > 2 * MAX_QUEUE + PEER_SEARCH_DEPTH / PEER_SEARCH_PER_STEP
    );
}

#[test]
fn cutover_holds_a_peer_change_that_spec_142_already_half_acknowledged() {
    // Spec 142 sets a readiness flag when it imports a ChangePeers receipt, but the flag
    // does not identify which Ethereum operation it saw. Never bind such a change.
    for queued in [false, true] {
        let (mut ext, state) = ExtBuilder::default().build();
        ext.execute_with(|| {
            let (main, compat) = if queued {
                let (main, compat, _, _) = add_pair();
                record_signature(&state, compat, 0);
                (main, compat)
            } else {
                let (main, compat, _, _) =
                    unqueued_pair([RequestStatus::ApprovalsReady, RequestStatus::ApprovalsReady]);
                (main, compat)
            };
            let mut sync = EthPeersSync::default();
            sync.bridge_ready();
            PendingEthPeersSync::<Runtime>::put(sync.clone());
            begin();
            finish();
            assert!(HashiCutoverUnreadable::<Runtime>::exists());
            assert!(PendingPeerOperation::<Runtime>::get(0, false).is_none());
            assert!(PendingPeerOperation::<Runtime>::get(0, true).is_none());
            assert!(LegacyValRotationPair::<Runtime>::get().is_none());
            // The historical flag is left exactly as spec 142 wrote it.
            assert!(PendingEthPeersSync::<Runtime>::get() == sync);
            assert!(OutgoingSigningDigests::<Runtime>::get(0, main).is_none());
            assert!(OutgoingSigningDigests::<Runtime>::get(0, compat).is_none());
        })
    }
}

#[test]
fn cutover_binds_a_queued_leg_whose_counterpart_spec_142_marked_done() {
    for acknowledged in [false, true] {
        let (mut ext, _) = ExtBuilder::default().build();
        ext.execute_with(|| {
            let (main, compat, _, address) = add_pair();
            // Addition executes the primary first; MarkAsDone confirmed it as used.
            RequestsQueue::<Runtime>::mutate(0, |q| q.retain(|h| *h != main));
            RequestStatuses::<Runtime>::insert(0, main, RequestStatus::Done);
            if acknowledged {
                let mut sync = EthPeersSync::default();
                sync.bridge_ready();
                PendingEthPeersSync::<Runtime>::put(sync);
            }
            begin();
            finish();
            if acknowledged {
                assert!(HashiCutoverUnreadable::<Runtime>::exists());
                assert!(LegacyValRotationPair::<Runtime>::get().is_none());
                return;
            }
            assert!(!HashiCutoverUnreadable::<Runtime>::exists());
            assert_eq!(
                PendingPeerOperation::<Runtime>::get(0, false),
                Some((main, address, true))
            );
            assert_eq!(
                PendingPeerOperation::<Runtime>::get(0, true),
                Some((compat, address, true))
            );
            assert_eq!(
                LegacyValRotationPair::<Runtime>::get(),
                Some((main, compat))
            );
            assert_eq!(
                RequestStatuses::<Runtime>::get(0, main),
                Some(RequestStatus::Done)
            );
        })
    }
}

#[test]
fn cutover_search_skips_oversized_unrelated_rows_and_refuses_a_moving_index() {
    for moving in [false, true] {
        let (mut ext, _) = ExtBuilder::default().build();
        ext.execute_with(|| {
            let (main, compat, _, _) =
                unqueued_pair([RequestStatus::ApprovalsReady, RequestStatus::ApprovalsReady]);
            let author = AuthorityAccount::<Runtime>::get().unwrap();
            // An unrelated request larger than any peer-change request, then enough
            // pruned rows that the pair is found only in a later step.
            let large = H256::repeat_byte(0x77);
            sp_io::storage::set(
                &Requests::<Runtime>::hashed_key_for(0, large),
                &vec![0u8; MAX_REQUEST + 1],
            );
            AccountRequests::<Runtime>::mutate(&author, |r| {
                r.push((0, large));
                r.extend(
                    (0..2 * PEER_SEARCH_PER_STEP).map(|n| (0, H256::from_low_u64_be(n.into()))),
                );
            });
            begin();
            let mut cursor = None;
            let mut searched = 0;
            loop {
                let phase = cursor.unwrap_or(Phase::Inventory(0));
                if let Phase::PeerSearch(examined, _) = phase {
                    if moving && examined > 0 && searched == 1 {
                        AccountRequests::<Runtime>::mutate(&author, |r| {
                            r.push((0, H256::repeat_byte(0x78)))
                        });
                    }
                    searched += 1;
                }
                let weight = Migration::step_weight(phase);
                cursor = Migration::step(cursor, &mut WeightMeter::with_limit(weight)).unwrap();
                if cursor.is_none() {
                    break;
                }
            }
            assert!(searched > 1, "the pair must be found in a later step");
            if moving {
                assert!(HashiCutoverUnreadable::<Runtime>::exists());
                assert!(LegacyValRotationPair::<Runtime>::get().is_none());
            } else {
                assert!(!HashiCutoverUnreadable::<Runtime>::exists());
                assert_eq!(
                    LegacyValRotationPair::<Runtime>::get(),
                    Some((main, compat))
                );
            }
        })
    }
}

/// Sign `raw` (an Ethereum preimage) as peer `idx` and store it as a legacy approval.
fn record_raw_signature(state: &State, hash: H256, idx: usize, raw: &[u8]) {
    let (_, account, seed) = &state.networks[&0].ocw_keypairs[idx];
    let key = secp256k1::SecretKey::parse(seed).unwrap();
    let (sig, parity) = secp256k1::sign(&common::eth::prepare_message(raw), &key);
    let mut proof = SignatureParams {
        r: [0; 32],
        s: [0; 32],
        v: parity.serialize(),
    };
    proof.r.copy_from_slice(&sig.serialize()[..32]);
    proof.s.copy_from_slice(&sig.serialize()[32..]);
    RequestApprovals::<Runtime>::mutate(0, hash, |v| v.insert(proof));
    RequestApprovers::<Runtime>::mutate(0, hash, |v| v.insert(account.clone()));
}

// Independent historical encoders, using the same public APIs as spec 142.
fn padded_compat_preimage(address: H160, hash: H256) -> Vec<u8> {
    ethabi::encode(&[
        ethabi::Token::Address(types::H160(address.0)),
        ethabi::Token::FixedBytes(hash.0.to_vec()),
    ])
}

fn packed_compat_preimage(address: H160, hash: H256) -> Vec<u8> {
    crate::requests::encode_packed::encode_packed(&[
        ethabi::Token::Address(types::H160(address.0)).into(),
        ethabi::Token::FixedBytes(hash.0.to_vec()).into(),
    ])
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum CompatSignature {
    Padded,
    Packed,
    Mixed,
    Neither,
}

fn sign_compat(state: &State, compat: H256, address: H160, form: CompatSignature) {
    let padded = padded_compat_preimage(address, compat);
    let packed = packed_compat_preimage(address, compat);
    assert_eq!((padded.len(), packed.len()), (64, 52));
    match form {
        CompatSignature::Padded => record_raw_signature(state, compat, 0, &padded),
        CompatSignature::Packed => record_raw_signature(state, compat, 0, &packed),
        CompatSignature::Mixed => {
            record_raw_signature(state, compat, 0, &padded);
            record_raw_signature(state, compat, 1, &packed);
        }
        CompatSignature::Neither => record_raw_signature(state, compat, 0, &[0x11; 64]),
    }
}

#[test]
fn cutover_verifies_unqueued_compat_approvals_over_the_preimage_spec_142_signed() {
    for form in [
        CompatSignature::Padded,
        CompatSignature::Packed,
        CompatSignature::Mixed,
        CompatSignature::Neither,
    ] {
        let (mut ext, state) = ExtBuilder::default().build();
        ext.execute_with(|| {
            let (main, compat, _, address) =
                unqueued_pair([RequestStatus::ApprovalsReady, RequestStatus::ApprovalsReady]);
            // The primary leg's encoding is unchanged since spec 142.
            record_signature(&state, main, 0);
            sign_compat(&state, compat, address, form);
            begin();
            finish();
            if matches!(form, CompatSignature::Neither | CompatSignature::Mixed) {
                assert!(HashiCutoverUnreadable::<Runtime>::exists(), "{form:?}");
                assert!(
                    LegacyValRotationPair::<Runtime>::get().is_none(),
                    "{form:?}"
                );
            } else {
                assert!(!HashiCutoverUnreadable::<Runtime>::exists(), "{form:?}");
                assert_eq!(
                    LegacyValRotationPair::<Runtime>::get(),
                    Some((main, compat))
                );
                assert_eq!(
                    PendingPeerOperation::<Runtime>::get(0, true),
                    Some((compat, address, true))
                );
                // The approvals are kept for the governed rebind's archive.
                assert_eq!(RequestApprovals::<Runtime>::get(0, compat).len(), 1);
            }
        })
    }
}

#[test]
fn cutover_binds_a_queued_pair_whose_compat_leg_carries_spec_142_approvals() {
    for form in [
        CompatSignature::Padded,
        CompatSignature::Packed,
        CompatSignature::Mixed,
        CompatSignature::Neither,
    ] {
        let (mut ext, state) = ExtBuilder::default().build();
        ext.execute_with(|| {
            let (main, compat, who, address) = add_pair();
            sign_compat(&state, compat, address, form);
            begin();
            finish();
            if matches!(form, CompatSignature::Neither | CompatSignature::Mixed) {
                assert!(HashiCutoverUnreadable::<Runtime>::exists(), "{form:?}");
                assert!(
                    LegacyValRotationPair::<Runtime>::get().is_none(),
                    "{form:?}"
                );
                assert_eq!(PendingPeer::<Runtime>::get(0), Some(who.clone()));
                return;
            }
            // Published evidence is preserved and bound, never rolled back.
            assert!(!HashiCutoverUnreadable::<Runtime>::exists(), "{form:?}");
            assert_eq!(PendingPeer::<Runtime>::get(0), Some(who.clone()));
            assert_eq!(
                LegacyValRotationPair::<Runtime>::get(),
                Some((main, compat))
            );
            assert_eq!(
                PendingPeerOperation::<Runtime>::get(0, false),
                Some((main, address, true))
            );
        })
    }
}

#[test]
fn cutover_holds_an_unbindable_unqueued_change_without_searching() {
    let sync = PendingEthPeersSync::<Runtime>::hashed_key().to_vec();
    let pair = LegacyValRotationPair::<Runtime>::hashed_key().to_vec();
    for (key, bytes) in [
        (sync.clone(), vec![1, 0, 0]),
        (sync.clone(), vec![0, 1, 0]),
        (sync.clone(), vec![0, 0, 1]),
        (sync, vec![0xff]),
        (
            PendingPeerOperation::<Runtime>::hashed_key_for(0, false),
            vec![0; 53],
        ),
        (
            PendingPeerOperation::<Runtime>::hashed_key_for(0, true),
            vec![0; 53],
        ),
        (pair.clone(), vec![0; 64]),
    ] {
        let (mut ext, _) = ExtBuilder::default().build();
        ext.execute_with(|| {
            unqueued_pair([RequestStatus::ApprovalsReady, RequestStatus::ApprovalsReady]);
            sp_io::storage::set(&key, &bytes);
            begin();
            let mut cursor = None;
            loop {
                let phase = cursor.unwrap_or(Phase::Inventory(0));
                assert!(
                    !matches!(phase, Phase::PeerSearch(..)),
                    "a change that would be held must not spend blocks searching"
                );
                let weight = Migration::step_weight(phase);
                cursor = Migration::step(cursor, &mut WeightMeter::with_limit(weight)).unwrap();
                if cursor.is_none() {
                    break;
                }
            }
            assert!(HashiCutoverUnreadable::<Runtime>::exists());
            assert_eq!(
                sp_io::storage::get(&key).unwrap().as_ref(),
                bytes.as_slice()
            );
            assert_eq!(LegacyValRotationPair::<Runtime>::exists(), key == pair);
        });
    }
}

#[test]
fn cutover_accepts_only_packed_compat_removal_votes_from_surviving_peers() {
    for queued in [true, false] {
        for form in [CompatSignature::Packed, CompatSignature::Padded] {
            let mut builder = ExtBuilder::default();
            let net = builder.networks.get_mut(&0).unwrap();
            net.ocw_keypairs =
                crate::tests::mock::gen_peers_keys("OCW0", crate::requests::MIN_PEERS + 1);
            net.config.initial_peers = net
                .ocw_keypairs
                .iter()
                .map(|(_, id, _)| id.clone())
                .collect();
            let (mut ext, state) = builder.build();
            ext.execute_with(|| {
                let (_, subject, seed) = state.networks[&0].ocw_keypairs.last().unwrap();
                let address =
                    common::eth::public_key_to_eth_address(&secp256k1::PublicKey::from_secret_key(
                        &secp256k1::SecretKey::parse(seed).unwrap(),
                    ));
                let author = AuthorityAccount::<Runtime>::get().unwrap();
                let compat = enqueue(OutgoingRequest::RemovePeerCompat(
                    OutgoingRemovePeerCompat {
                        author: author.clone(),
                        peer_account_id: subject.clone(),
                        peer_address: address,
                        nonce: 25,
                        network_id: 0,
                        timepoint: Default::default(),
                    },
                ));
                let primary = OutgoingRemovePeer {
                    author: author.clone(),
                    peer_account_id: subject.clone(),
                    peer_address: address,
                    nonce: 26,
                    network_id: 0,
                    timepoint: Default::default(),
                    compat_hash: Some(compat),
                };
                assert_eq!(
                    primary.validate().unwrap().len(),
                    crate::requests::MIN_PEERS + 1
                );
                primary.prepare(()).unwrap();
                let main = enqueue(OutgoingRequest::RemovePeer(primary.clone()));
                AccountRequests::<Runtime>::insert(&author, vec![(0, compat), (0, main)]);
                sign_compat(&state, compat, address, form);
                if !queued {
                    RequestStatuses::<Runtime>::insert(0, compat, RequestStatus::ApprovalsReady);
                    primary.finalize().unwrap();
                    RequestStatuses::<Runtime>::insert(0, main, RequestStatus::ApprovalsReady);
                    RequestsQueue::<Runtime>::remove(0);
                    assert!(!Peers::<Runtime>::get(0).contains(subject));
                }
                assert!(Peers::<Runtime>::get(0).contains(&state.networks[&0].ocw_keypairs[0].1));
                begin();
                finish();
                let accepted = form == CompatSignature::Packed;
                assert_eq!(HashiCutoverUnreadable::<Runtime>::exists(), !accepted);
                assert_eq!(
                    LegacyValRotationPair::<Runtime>::get(),
                    accepted.then_some((main, compat))
                );
                for (is_compat, hash) in [(false, main), (true, compat)] {
                    assert_eq!(
                        PendingPeerOperation::<Runtime>::get(0, is_compat),
                        accepted.then_some((hash, address, false))
                    );
                }
                assert_eq!(RequestApprovals::<Runtime>::get(0, compat).len(), 1);
            });
        }
    }
}

#[test]
fn queued_cutover_preserves_existing_legacy_pair_bindings_and_refuses_conflicts() {
    for scenario in 0..5 {
        let (mut ext, state) = ExtBuilder::default().build();
        ext.execute_with(|| {
            let (main, compat, _, address) = add_pair();
            if scenario != 4 {
                sign_compat(&state, compat, address, CompatSignature::Padded);
            }
            let key = LegacyValRotationPair::<Runtime>::hashed_key();
            let pair = match scenario {
                1 => (compat, main).encode(),
                2 => vec![0xff],
                _ => (main, compat).encode(),
            };
            sp_io::storage::set(&key, &pair);
            for (is_compat, hash) in [(false, main), (true, compat)] {
                if scenario != 3 || !is_compat {
                    PendingPeerOperation::<Runtime>::insert(0, is_compat, (hash, address, true));
                }
            }
            begin();
            finish();
            assert_eq!(
                HashiCutoverUnreadable::<Runtime>::exists(),
                (1..=3).contains(&scenario)
            );
            assert_eq!(sp_io::storage::get(&key).unwrap().as_ref(), pair.as_slice());
            assert_eq!(
                PendingPeerOperation::<Runtime>::get(0, false),
                Some((main, address, true))
            );
            assert_eq!(
                PendingPeerOperation::<Runtime>::get(0, true),
                (scenario != 3).then_some((compat, address, true))
            );
            assert_eq!(
                RequestApprovals::<Runtime>::get(0, compat).len(),
                usize::from(scenario != 4)
            );
        });
    }
}
