//! Governed peer receipt admission against a pinned SORA v2 runtime, with a
//! pre-upgrade raw registration and a disposable three-peer bridge.

use crate::ocw_only_halt_wasm_tests::{apply, execute, setup_with_public_policy, signed};
use codec::{DecodeAll, Encode};
use eth_bridge::requests::{
    IncomingChangePeers, IncomingRequest, IncomingTransactionRequestKind, LoadIncomingRequest,
    LoadIncomingTransactionRequest, OffchainRequest, RequestStatus,
};
use frame_support::{assert_ok, dispatch::GetDispatchInfo};
use framenode_runtime::{
    eth_bridge, AccountId, BridgeMultisig, EthBridge, Runtime, RuntimeCall, RuntimeOrigin, System,
};
use sc_executor::WasmExecutor;
use sp_core::{Pair, H160, H256};
use sp_runtime::{traits::IdentifyAccount, MultiSigner};
use std::str::FromStr;

#[test]
#[ignore = "requires the independently pinned spec 144 Wasm"]
fn spec144_preserves_registered_raw_peer_receipt_and_admits_the_other_scoped_leg() {
    let wasm = std::fs::read(std::env::var("SORA_OCW_ONLY_WASM").unwrap()).unwrap();
    let pin = H256::from_str(&std::env::var("SORA_OCW_ONLY_WASM_BLAKE2").unwrap()).unwrap();
    assert_eq!(H256(sp_io::hashing::blake2_256(&wasm)), pin);
    let executor = WasmExecutor::<crate::service::HostFunctions>::builder().build();
    let (mut ext, peers, user) = setup_with_public_policy(&wasm);
    let version = execute(&executor, &wasm, &mut ext, "Core_version", &[]);
    let version = sc_executor::RuntimeVersion::decode_all(&mut &version[..]).unwrap();
    assert_eq!(
        (version.spec_version, version.transaction_version),
        (144, 134)
    );

    let tx = H256::repeat_byte(0x51);
    let user_id = MultiSigner::Ecdsa(user.public()).into_account();
    let old_author = MultiSigner::Ecdsa(peers[0].public()).into_account();
    let primary = IncomingTransactionRequestKind::AddPeer;
    let compat = IncomingTransactionRequestKind::AddPeerCompat;
    let scoped =
        |kind| H256((b"hashi-peer-receipt-v1", tx, kind).using_encoded(sp_io::hashing::blake2_256));
    let (original_id, old_load, operations, bridge) = ext.execute_with(|| {
        // Seed a governed pair and the raw storage layout written by a prior runtime.
        let candidate = AccountId::new([90; 32]);
        let address = H160::repeat_byte(90);
        let master = H160::from_str("d1eeb2f30016fffd746233ee12c486e7ca8efef1").unwrap();
        assert_eq!(EthBridge::val_master_contract_address(), master);
        System::inc_providers(&candidate);
        assert_ok!(EthBridge::set_val_master_domain(
            RuntimeOrigin::root(),
            Some(eth_bridge::ValMasterDomain {
                version: 2,
                chain_id: 1,
                master,
                implementation: H160::repeat_byte(22),
                runtime_code_hash: H256::repeat_byte(23),
            })
        ));
        assert_ok!(EthBridge::add_peer(
            RuntimeOrigin::root(),
            candidate.clone(),
            address,
            0
        ));
        let queued = eth_bridge::RequestsQueue::<Runtime>::get(0);
        let operations: [H256; 2] = queued[queued.len() - 2..].try_into().unwrap();
        for op in operations {
            eth_bridge::RequestStatuses::<Runtime>::insert(0, op, RequestStatus::ApprovalsReady);
        }
        let mut timepoint = BridgeMultisig::thischain_timepoint();
        timepoint.index = 17;
        let raw = LoadIncomingTransactionRequest::<Runtime>::new(
            old_author.clone(),
            tx,
            timepoint,
            primary,
            0,
        );
        let old_load =
            OffchainRequest::LoadIncoming(LoadIncomingRequest::PeerChange(raw, operations[0]));
        let original = OffchainRequest::<Runtime>::incoming(IncomingRequest::ChangePeers(
            IncomingChangePeers {
                peer_account_id: Some(candidate),
                peer_address: address,
                removed: false,
                author: old_author,
                tx_hash: tx,
                at_height: 101,
                timepoint,
                network_id: 0,
            },
        ));
        let id = original.hash();
        eth_bridge::Requests::<Runtime>::insert(0, tx, &old_load);
        eth_bridge::RequestStatuses::<Runtime>::insert(0, tx, RequestStatus::Done);
        eth_bridge::LoadToIncomingRequestHash::<Runtime>::insert(0, tx, id);
        eth_bridge::Requests::<Runtime>::insert(0, id, original);
        eth_bridge::RequestStatuses::<Runtime>::insert(0, id, RequestStatus::Pending);
        eth_bridge::RequestsQueue::<Runtime>::insert(0, vec![id]);
        (
            id,
            old_load,
            operations,
            EthBridge::bridge_account(0).unwrap(),
        )
    });
    let hint = |kind: IncomingTransactionRequestKind| {
        RuntimeCall::EthBridge(eth_bridge::Call::request_from_sidechain {
            eth_tx_hash: tx,
            kind: kind.into(),
            network_id: 0,
        })
    };
    let same_leg = ext.execute_with(|| signed(hint(primary), &user, &user));
    assert_eq!(
        apply(&executor, &wasm, &mut ext, same_leg),
        Ok(Err(
            eth_bridge::Error::<Runtime>::RequestIsAlreadyRegistered.into()
        ))
    );
    let sibling = ext.execute_with(|| signed(hint(compat), &user, &user));
    assert_eq!(apply(&executor, &wasm, &mut ext, sibling), Ok(Ok(())));
    let finalize = ext.execute_with(|| {
        assert_eq!(eth_bridge::Requests::<Runtime>::get(0, tx), Some(old_load.clone()));
        assert!(!eth_bridge::Requests::<Runtime>::contains_key(0, scoped(primary)));
        assert!(matches!(eth_bridge::Requests::<Runtime>::get(0, scoped(compat)),
            Some(OffchainRequest::LoadIncoming(LoadIncomingRequest::GovernedPeerChange(_, bound))) if bound == operations[1]));
        // Also exercise previously stored scoped hints: the registered raw leg
        // still owns the timepoint and author checked during finalization.
        let timepoint = BridgeMultisig::thischain_timepoint();
        let later = LoadIncomingTransactionRequest::<Runtime>::new(user_id, tx, timepoint, primary, 0);
        eth_bridge::Requests::<Runtime>::insert(0, scoped(primary), OffchainRequest::LoadIncoming(
            LoadIncomingRequest::GovernedPeerChange(later, operations[0])));
        let inner = RuntimeCall::EthBridge(eth_bridge::Call::finalize_incoming_request { hash: original_id, network_id: 0 });
        type Multi = frame_support::dispatch::CallableCallFor<BridgeMultisig, Runtime>;
        RuntimeCall::BridgeMultisig(Multi::as_multi {
            id: bridge, maybe_timepoint: Some(old_load.timepoint()), max_weight: inner.get_dispatch_info().total_weight(), call: inner.encode(), store_call: true,
        })
    });
    for (index, peer) in peers.iter().enumerate() {
        let vote = ext.execute_with(|| signed(finalize.clone(), peer, peer));
        assert_eq!(apply(&executor, &wasm, &mut ext, vote), Ok(Ok(())));
        ext.execute_with(|| {
            assert_eq!(
                eth_bridge::RequestStatuses::<Runtime>::get(0, original_id),
                Some(if index == 2 {
                    RequestStatus::Done
                } else {
                    RequestStatus::Pending
                })
            )
        });
    }
    ext.execute_with(|| {
        assert_eq!(eth_bridge::Requests::<Runtime>::get(0, tx), Some(old_load));
        assert_eq!(
            eth_bridge::LoadToIncomingRequestHash::<Runtime>::get(0, tx),
            original_id
        );
        assert!(
            !eth_bridge::LoadToIncomingRequestHash::<Runtime>::contains_key(0, scoped(primary))
        );
        assert_eq!(
            eth_bridge::ValMasterPeerAck::<Runtime>::get(operations[0]),
            Some(operations[1])
        );
        assert_eq!(
            eth_bridge::RequestStatuses::<Runtime>::get(0, scoped(compat)),
            Some(RequestStatus::Pending)
        );
    });
}
