// SPDX-License-Identifier: BSD-4-Clause
use super::mock::*;
use crate::*;
use bridge_multisig::{BridgeTimepoint, MultiChainHeight};
use common::recovery as policy;
use common::{AssetInfoProvider, VAL};
use frame_support::{assert_noop, assert_ok};
use orml_traits::MultiReservableCurrency;
use sp_io::hashing::blake2_256;

fn domain() -> ValMasterDomain {
    ValMasterDomain {
        version: 2,
        chain_id: 1,
        master: H160(hex!("d1eeb2f30016fffd746233ee12c486e7ca8efef1")),
        implementation: H160::repeat_byte(57),
        runtime_code_hash: H256::repeat_byte(58),
    }
}

fn setup(state: &State) -> (OutgoingRequest<Runtime>, H256) {
    let domain = domain();
    LegacyValApprovalPeers::<Runtime>::put(Peers::<Runtime>::get(0));
    ValMasterContractAddress::<Runtime>::put(domain.master);
    RegisteredAsset::<Runtime>::insert(0, VAL, AssetKind::SidechainOwned);
    RegisteredSidechainToken::<Runtime>::insert(0, VAL, crate::val_master::VAL_TOKEN);
    RegisteredSidechainAsset::<Runtime>::insert(0, crate::val_master::VAL_TOKEN, VAL);
    SidechainAssetPrecision::<Runtime>::insert(0, VAL, 18);
    let outgoing = OutgoingRequest::Transfer(OutgoingTransfer::<Runtime> {
        from: [51; 32].into(),
        to: H160::repeat_byte(52),
        asset_id: VAL,
        amount: 123,
        nonce: 9,
        network_id: 0,
        timepoint: BridgeTimepoint {
            height: MultiChainHeight::Thischain(50),
            index: 3,
        },
    });
    let stored = OffchainRequest::outgoing(outgoing.clone());
    let hash = stored.hash();
    Requests::<Runtime>::insert(0, hash, &stored);
    RequestStatuses::<Runtime>::insert(0, hash, RequestStatus::ApprovalsReady);
    super::restore_stored_quorum(state, &outgoing, hash);
    RequestApprovers::<Runtime>::remove(0, hash);
    let owner = [51u8; 32];
    let m1 = (
        *b"snxhash1",
        policy::CHECKPOINT_HASH,
        [1u8; 32],
        stored.using_encoded(blake2_256),
        RequestStatus::ApprovalsReady.using_encoded(blake2_256),
        owner,
        owner,
        Some((VAL, 123u128)),
        false,
        false,
    )
        .encode();
    let m2 = (
        *b"snxpend1",
        policy::CHECKPOINT_HASH,
        [4u8; 32],
        blake2_256(&owner),
        owner,
        owner,
        [8u8; 32],
        false,
        false,
    )
        .encode();
    sp_io::storage::set(
        &bridge_types::recovery::historical_hashi_key(0u32, hash),
        &m1,
    );
    sp_io::storage::set(
        &bridge_types::recovery::historical_message_key(GenericNetworkId::EVMLegacy(0), hash),
        &m2,
    );
    (outgoing, hash)
}

fn reopen(hash: H256) -> DispatchResult {
    EthBridge::reauthorize_val_withdrawal(RuntimeOrigin::root(), hash, 80, H256::repeat_byte(80))
}

fn balances() -> (Balance, Balance, Balance, Balance) {
    let bridge = EthBridge::bridge_account(0).unwrap();
    let sender = [51u8; 32].into();
    (
        Assets::total_issuance(&VAL).unwrap(),
        Assets::free_balance(&VAL, &bridge).unwrap(),
        <Runtime as assets::Config>::Currency::reserved_balance(VAL, &bridge),
        Assets::free_balance(&VAL, &sender).unwrap(),
    )
}

#[test]
fn governed_retired_val_quorum_can_only_reapprove_and_settle_the_original_withdrawal() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        let (outgoing, hash) = setup(&state);
        let bridge = EthBridge::bridge_account(0).unwrap();
        assert_ok!(Assets::reserve(&VAL, &bridge, 500));
        let before = balances();
        let old = RequestApprovals::<Runtime>::get(0, hash);
        let legacy = outgoing.to_eth_abi(hash).unwrap();
        assert!(reopen(hash).is_err());
        assert_ok!(EthBridge::set_val_master_domain(
            RuntimeOrigin::root(),
            Some(domain())
        ));
        assert!(EthBridge::reauthorize_val_withdrawal(
            RuntimeOrigin::signed(bridge.clone()),
            hash,
            80,
            H256::repeat_byte(80)
        )
        .is_err());
        assert_ok!(reopen(hash));
        assert!(RequestApprovals::<Runtime>::get(0, hash).is_empty());
        assert_eq!(
            ReauthorizedValWithdrawals::<Runtime>::get(hash)
                .unwrap()
                .retired_approvals,
            old.using_encoded(blake2_256)
        );
        assert_ne!(legacy.as_raw(), outgoing.to_eth_abi(hash).unwrap().as_raw());
        assert_eq!(balances(), before);
        assert!(crate::recovery::ensure_outgoing_active::<Runtime>(0, hash).is_err());
        assert!(outgoing.cancel().is_err());
        assert_eq!(
            EthBridge::requests_queue(0)
                .iter()
                .filter(|id| **id == hash)
                .count(),
            1
        );
        assert_ok!(reopen(hash));
        let (_, account, _) = &state.networks[&0].ocw_keypairs[0];
        assert_eq!(
            EthBridge::outgoing_approval_digest(0, hash, account),
            OutgoingSigningDigests::<Runtime>::get(0, hash)
        );
        assert!(EthBridge::finalize_approved_request(
            RuntimeOrigin::signed(account.clone()),
            0,
            hash
        )
        .is_err());
        assert_ok!(super::approve_request(&state, outgoing.clone(), hash));
        assert_eq!(
            RequestStatuses::<Runtime>::get(0, hash),
            Some(RequestStatus::ApprovalsReady)
        );
        assert_eq!(balances(), before);
        assert_ok!(reopen(hash));
        let mark = IncomingMarkAsDoneRequest::<Runtime> {
            outgoing_request_hash: hash,
            initial_request_hash: H256::repeat_byte(71),
            author: account.clone(),
            at_height: 90,
            timepoint: BridgeTimepoint {
                height: MultiChainHeight::Sidechain(90),
                index: 0,
            },
            network_id: 0,
        };
        assert_ok!(crate::recovery::ensure_incoming_active::<Runtime>(
            &IncomingRequest::MarkAsDone(mark.clone())
        ));
        assert_ok!(mark.finalize());
        assert!(reopen(hash).is_err());
        assert_eq!(balances(), before);
    });
}

#[test]
fn retired_val_requires_intact_both_checkpoint_records_and_rejects_new_holds() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        let (_, hash) = setup(&state);
        assert_ok!(EthBridge::set_val_master_domain(
            RuntimeOrigin::root(),
            Some(domain())
        ));
        let proxy =
            bridge_types::recovery::historical_message_key(GenericNetworkId::EVMLegacy(0), hash);
        let native = bridge_types::recovery::historical_hashi_key(0u32, hash);
        for key in [&proxy, &native] {
            let original = sp_io::storage::get(key).unwrap();
            let mut extinguished = original.to_vec();
            let len = extinguished.len();
            extinguished[len - 2] = 1;
            sp_io::storage::set(key, &extinguished);
            assert_noop!(reopen(hash), Error::<Runtime>::RecoveryHalted);
            sp_io::storage::set(key, &original);
        }
        let signatures = RequestApprovals::<Runtime>::take(0, hash);
        RequestApprovals::<Runtime>::insert(
            0,
            hash,
            signatures.iter().take(1).cloned().collect::<BTreeSet<_>>(),
        );
        assert_noop!(reopen(hash), Error::<Runtime>::InsufficientCurrentApprovals);
        RequestApprovals::<Runtime>::insert(0, hash, signatures);
        assert_ok!(reopen(hash));
        let peer = &state.networks[&0].ocw_keypairs[0].1;
        for key in [
            bridge_types::recovery::hashi_key(0u32, hash),
            bridge_types::recovery::message_key(GenericNetworkId::EVMLegacy(0), hash),
            policy::attacker_registry_account_key(&[51; 32]),
            policy::attacker_registry_evm_key(&[52; 20]),
        ] {
            sp_io::storage::set(&key, &[1]);
            assert_eq!(EthBridge::outgoing_approval_digest(0, hash, peer), None);
            assert!(EthBridge::ensure_val_approval_or_settlement(0, hash).is_err());
            sp_io::storage::clear(&key);
        }
        assert!(EthBridge::outgoing_approval_digest(0, hash, peer).is_some());
        sp_io::storage::clear(&proxy);
        assert!(EthBridge::outgoing_approval_digest(0, hash, peer).is_none());
    });
}

#[test]
fn held_unfinalized_val_consumes_its_certified_reserve_once() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        let (outgoing, hash) = setup(&state);
        // A cutover row was prepared while Pending. Its custody disposition is
        // different from the ApprovalsReady historical withdrawals.
        sp_io::storage::clear(&bridge_types::recovery::historical_hashi_key(0u32, hash));
        sp_io::storage::clear(&bridge_types::recovery::historical_message_key(
            GenericNetworkId::EVMLegacy(0),
            hash,
        ));
        RequestApprovals::<Runtime>::remove(0, hash);
        let held = Error::<Runtime>::CutoverReconciliationRequired.into();
        RequestStatuses::<Runtime>::insert(0, hash, RequestStatus::Broken(held, held));
        AwaitingReconciliation::<Runtime>::insert(0, hash, ());
        let bridge = EthBridge::bridge_account(0).unwrap();
        assert_ok!(Assets::reserve(&VAL, &bridge, 500));
        assert_ok!(EthBridge::set_val_master_domain(
            RuntimeOrigin::root(),
            Some(domain())
        ));
        assert!(reopen(hash).is_err());
        ReservedValCutover::<Runtime>::insert(0, hash, 123);
        let before = balances();
        assert_ok!(reopen(hash));
        assert!(!EthBridge::settlement_status(
            0,
            hash,
            &RequestStatus::Pending
        ));
        assert!(
            !ReauthorizedValWithdrawals::<Runtime>::get(hash)
                .unwrap()
                .locally_finalized
        );
        assert_ok!(super::approve_request(&state, outgoing, hash));
        assert!(
            ReauthorizedValWithdrawals::<Runtime>::get(hash)
                .unwrap()
                .locally_finalized
        );
        let after = balances();
        assert_eq!(after, (before.0, before.1 + 123, before.2 - 123, before.3));
        assert_ok!(reopen(hash));
        assert_eq!(balances(), after);
    });
}

#[test]
fn val_reapproval_checks_the_post_upgrade_unused_bit_at_both_canonical_heads() {
    for fault in 0..5 {
        let (mut ext, state) = ExtBuilder::default().build();
        ext.execute_with(||{
            let (_,hash)=setup(&state);
            let code=vec![0x60,0x00];
            let d=ValMasterDomain{runtime_code_hash:H256(sp_io::hashing::keccak_256(&code)),..domain()};
            assert_ok!(EthBridge::set_val_master_domain(RuntimeOrigin::root(),Some(d)));
            assert_ok!(reopen(hash));
            let feed=|n:u64,block:types::H256,used:bool| {
                push_global_json_rpc_response(types::U64::from(1u64));
                push_global_json_rpc_response(serde_json::json!({"number":types::U64::from(n),"hash":block}));
                let mut slot=[0;32]; slot[12..].copy_from_slice(&d.implementation.0);
                push_global_json_rpc_response(types::H256(slot));
                push_global_json_rpc_response(types::Bytes(code.clone()));
                let mut word=vec![0u8;32];word[31]=u8::from(used);
                push_global_json_rpc_response(types::Bytes(word));
            };
            feed(90,types::H256::repeat_byte(90),fault==1);
            let finalized=if fault==2 {79u64} else {90};
            push_global_json_rpc_response(serde_json::json!({"number":types::U64::from(finalized),"hash":types::H256::repeat_byte(90)}));
            feed(80,types::H256::repeat_byte(if fault==3 {81}else{80}),fault==4);
            assert_eq!(EthBridge::check_val_reapproval_anchor(0,hash,types::BlockNumber::from(90u64)).is_ok(),fault==0);
            if fault==0 {
                let calls=state.http_requests();
                let used:Vec<_>=calls.iter().filter(|c|c["method"]=="eth_call").collect();
                assert_eq!(used.len(),2);
                for (c,block) in used.iter().zip([90u8,80]) {
                    assert_eq!(c["params"][1],serde_json::json!({"blockHash":types::H256::repeat_byte(block),"requireCanonical":true}));
                }
            }
        });
    }
}

#[test]
fn implementation_replacement_rebinds_fresh_v2_withdrawals_using_original_custody_status() {
    for already_finalized in [false, true] {
        let (mut ext, state) = ExtBuilder::default().build();
        ext.execute_with(|| {
            let (outgoing, hash) = setup(&state);
            sp_io::storage::clear(&bridge_types::recovery::historical_hashi_key(0u32, hash));
            sp_io::storage::clear(&bridge_types::recovery::historical_message_key(
                GenericNetworkId::EVMLegacy(0),
                hash,
            ));
            assert_ok!(EthBridge::set_val_master_domain(
                RuntimeOrigin::root(),
                Some(domain())
            ));
            let encoded = outgoing.to_eth_abi_for_registration(hash).unwrap();
            OutgoingSigningDigests::<Runtime>::insert(
                0,
                hash,
                common::eth::prepare_message(encoded.as_raw()).serialize(),
            );
            assert_ok!(EthBridge::commit_val_master_epoch(hash));
            RequestApprovals::<Runtime>::remove(0, hash);
            if already_finalized {
                super::restore_stored_quorum(&state, &outgoing, hash);
            } else {
                RequestStatuses::<Runtime>::insert(0, hash, RequestStatus::Pending);
            }
            let bridge = EthBridge::bridge_account(0).unwrap();
            assert_ok!(Assets::reserve(&VAL, &bridge, 500));
            let before = balances();
            let next = ValMasterDomain {
                implementation: H160::repeat_byte(61),
                runtime_code_hash: H256::repeat_byte(62),
                ..domain()
            };
            assert_ok!(EthBridge::set_val_master_domain(
                RuntimeOrigin::root(),
                Some(next)
            ));
            assert_ok!(reopen(hash));
            assert_eq!(
                ReauthorizedValWithdrawals::<Runtime>::get(hash)
                    .unwrap()
                    .locally_finalized,
                already_finalized
            );
            assert_eq!(balances(), before);
            assert_ok!(super::approve_request(&state, outgoing, hash));
            if already_finalized {
                assert_eq!(balances(), before)
            } else {
                assert_eq!(
                    balances(),
                    (before.0, before.1 + 123, before.2 - 123, before.3)
                )
            }
            let votes = RequestApprovals::<Runtime>::get(0, hash);
            assert_ok!(EthBridge::reauthorize_val_withdrawal(
                RuntimeOrigin::root(),
                hash,
                81,
                H256::repeat_byte(81)
            ));
            assert_eq!(votes, RequestApprovals::<Runtime>::get(0, hash));
            assert_eq!(
                RequestStatuses::<Runtime>::get(0, hash),
                Some(RequestStatus::ApprovalsReady)
            );
        });
    }
}

#[test]
fn native_only_val_requires_an_authenticated_checkpoint_proof() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        let (_, hash) = setup(&state);
        assert_ok!(EthBridge::set_val_master_domain(
            RuntimeOrigin::root(),
            Some(domain())
        ));
        sp_io::storage::clear(&bridge_types::recovery::historical_message_key(
            GenericNetworkId::EVMLegacy(0),
            hash,
        ));
        assert_noop!(reopen(hash), Error::<Runtime>::RecoveryHalted);
        let bogus = vec![vec![1u8, 2].try_into().unwrap()].try_into().unwrap();
        assert_noop!(
            EthBridge::reauthorize_val_withdrawal_with_history(
                RuntimeOrigin::root(),
                hash,
                80,
                H256::repeat_byte(80),
                H256::repeat_byte(42),
                bogus
            ),
            Error::<Runtime>::CustodyReviewRequired
        );
        assert!(ReauthorizedValWithdrawals::<Runtime>::get(hash).is_none());
    });
}

#[test]
fn native_only_custody_review_binds_both_authorities_anchor_report_and_generation() {
    let mut builder = ExtBuilder::default();
    let network = builder.networks.get_mut(&0).unwrap();
    let (_, omitted, _) = network.ocw_keypairs.pop().unwrap();
    assert!(network.config.initial_peers.remove(&omitted));
    let (mut ext, state) = builder.build();
    ext.execute_with(|| {
        let (_, hash) = setup(&state);
        let peer = state.networks[&0].ocw_keypairs[0].1.clone();
        let bridge = EthBridge::bridge_account(0).unwrap();
        RequestApprovals::<Runtime>::mutate(0, hash, |votes| {
            votes.pop_last();
        });
        let anchor = H256::repeat_byte(80);
        let report = H256::repeat_byte(42);
        let record = |origin, height, ethereum_hash, review| {
            EthBridge::record_val_custody_review(origin, hash, height, ethereum_hash, review)
        };
        let queue = EthBridge::requests_queue(0);
        let votes = RequestApprovals::<Runtime>::get(0, hash);
        assert_eq!(votes.len(), 2);
        let before = balances();
        let proxy =
            bridge_types::recovery::historical_message_key(GenericNetworkId::EVMLegacy(0), hash);
        let proxy_value = sp_io::storage::get(&proxy).unwrap();
        sp_io::storage::clear(&proxy);
        let bridge_origin = || RuntimeOrigin::signed(bridge.clone());
        let attest = || record(bridge_origin(), 80, anchor, Some(report));
        assert_noop!(attest(), Error::<Runtime>::WeakLegacySigningDisabled);
        assert_ok!(EthBridge::set_val_master_domain(
            RuntimeOrigin::root(),
            Some(domain())
        ));
        assert_noop!(
            record(RuntimeOrigin::root(), 80, anchor, Some(report)),
            sp_runtime::DispatchError::BadOrigin
        );
        assert_noop!(
            record(
                RuntimeOrigin::signed(peer.clone()),
                80,
                anchor,
                Some(report)
            ),
            Error::<Runtime>::Forbidden
        );
        for (height, block, digest) in [
            (0, anchor, report),
            (80, H256::zero(), report),
            (80, anchor, H256::zero()),
        ] {
            assert_noop!(
                record(bridge_origin(), height, block, Some(digest)),
                Error::<Runtime>::InvalidFunctionInput
            );
        }
        sp_io::storage::set(&proxy, &proxy_value);
        assert_noop!(attest(), Error::<Runtime>::RecoveryHalted);
        sp_io::storage::clear(&proxy);
        let native = bridge_types::recovery::historical_hashi_key(0u32, hash);
        let original_marker = sp_io::storage::get(&native).unwrap();
        for position in [0, original_marker.len() - 2, original_marker.len() - 1] {
            let mut altered = original_marker.to_vec();
            altered[position] ^= 1;
            sp_io::storage::set(&native, &altered);
            assert_noop!(attest(), Error::<Runtime>::RecoveryHalted);
        }
        sp_io::storage::set(&native, &original_marker);
        RequestStatuses::<Runtime>::insert(0, hash, RequestStatus::Done);
        assert_noop!(attest(), Error::<Runtime>::RequestIsNotReady);
        RequestStatuses::<Runtime>::insert(0, hash, RequestStatus::ApprovalsReady);
        let roster = bridge_multisig::Accounts::<Runtime>::take(&bridge).unwrap();
        assert_noop!(attest(), Error::<Runtime>::NotEnoughPeers);
        bridge_multisig::Accounts::<Runtime>::insert(&bridge, roster);
        assert_ok!(attest());
        let epoch = ValMasterEpoch::<Runtime>::get();
        let decision = Some((80, anchor, report, epoch));
        assert_eq!(ValCustodyReviewDecisions::<Runtime>::get(hash), decision);
        assert_eq!(EthBridge::outgoing_approval_digest(0, hash, &peer), None);
        assert_noop!(reopen(hash), Error::<Runtime>::RecoveryHalted);

        // These nodes are invalid at the fixed production checkpoint. The exact
        // decision must be checked first; a later proof failure keeps it for retry.
        let attempt = |origin, height, block, digest| {
            EthBridge::reauthorize_val_withdrawal_with_history(
                origin,
                hash,
                height,
                block,
                digest,
                vec![vec![1u8, 2].try_into().unwrap()].try_into().unwrap(),
            )
        };
        assert_noop!(
            attempt(bridge_origin(), 80, anchor, report),
            sp_runtime::DispatchError::BadOrigin
        );
        for (height, block, digest) in [
            (81, anchor, report),
            (80, H256::repeat_byte(81), report),
            (80, anchor, H256::repeat_byte(43)),
        ] {
            assert_noop!(
                attempt(RuntimeOrigin::root(), height, block, digest),
                Error::<Runtime>::CustodyReviewRequired
            );
        }
        assert_noop!(
            attempt(RuntimeOrigin::root(), 80, anchor, report),
            Error::<Runtime>::RecoveryHalted
        );
        assert_eq!(ValCustodyReviewDecisions::<Runtime>::get(hash), decision);
        let replacement = ValMasterDomain {
            implementation: H160::repeat_byte(92),
            runtime_code_hash: H256::repeat_byte(93),
            ..domain()
        };
        assert_ok!(EthBridge::set_val_master_domain(
            RuntimeOrigin::root(),
            Some(replacement)
        ));
        assert!(ValMasterEpoch::<Runtime>::get() > epoch);
        assert_noop!(
            attempt(RuntimeOrigin::root(), 80, anchor, report),
            Error::<Runtime>::CustodyReviewRequired
        );

        assert_noop!(
            record(RuntimeOrigin::signed(peer.clone()), 80, anchor, None),
            Error::<Runtime>::Forbidden
        );
        assert_ok!(record(bridge_origin(), 80, anchor, None));
        assert!(ValCustodyReviewDecisions::<Runtime>::get(hash).is_none());
        assert_noop!(
            attempt(RuntimeOrigin::root(), 80, anchor, report),
            Error::<Runtime>::CustodyReviewRequired
        );
        assert!(ReauthorizedValWithdrawals::<Runtime>::get(hash).is_none());
        assert_eq!(RequestApprovals::<Runtime>::get(0, hash), votes);
        assert_eq!(
            RequestStatuses::<Runtime>::get(0, hash),
            Some(RequestStatus::ApprovalsReady)
        );
        assert_eq!(EthBridge::requests_queue(0), queue);
        assert_eq!(balances(), before);
        assert_eq!(EthBridge::outgoing_approval_digest(0, hash, &peer), None);
    });
}
