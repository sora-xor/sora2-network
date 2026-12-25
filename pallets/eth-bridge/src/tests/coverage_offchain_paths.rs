use super::*;
use crate::requests::{encode_outgoing_request_eth_call, OutgoingTransfer, RequestStatus};
use crate::tests::{mock::*, Error, ETH_NETWORK_ID};
use crate::types::{self, Log, SubstrateHeaderLimited, Transaction, TransactionReceipt};
use common::mock::alice;
use ethabi::Token;
use frame_support::{assert_ok, traits::Hooks, weights::Weight};
use sp_core::H160;
use sp_keystore::{testing::MemoryKeystore, KeystoreExt};
use sp_runtime::offchain::storage_lock::{StorageLock, Time};

pub(super) fn header(number: u64) -> SubstrateHeaderLimited {
    SubstrateHeaderLimited {
        parent_hash: Default::default(),
        number: number.into(),
        state_root: Default::default(),
        extrinsics_root: Default::default(),
        digest: (),
    }
}

pub(super) fn outgoing() -> OutgoingRequest<Runtime> {
    OutgoingRequest::Transfer(OutgoingTransfer {
        from: alice(),
        to: H160::repeat_byte(3),
        asset_id: common::XOR,
        amount: 10,
        nonce: 0,
        network_id: 0,
        timepoint: Default::default(),
    })
}

pub(super) fn registered_outgoing() -> H256 {
    let sender = get_account_id_from_seed::<sp_core::sr25519::Public>("Alice");
    Assets::mint_to(&common::XOR.into(), &sender, &sender, 100).unwrap();
    assert_ok!(EthBridge::transfer_to_sidechain(
        RuntimeOrigin::signed(sender),
        common::XOR.into(),
        H160::repeat_byte(3),
        100,
        ETH_NETWORK_ID,
    ));
    crate::tests::last_outgoing_request(ETH_NETWORK_ID)
        .unwrap()
        .1
}

#[test]
fn outgoing_approval_requires_matching_finalized_state_for_this_peer() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        let hash = registered_outgoing();
        let finalized = mock_finalized_head(1);
        System::set_block_number(2);
        let peer = EthBridge::get_keystore_accounts().pop().unwrap();
        let digest = EthBridge::outgoing_approval_digest(0, hash, &peer).unwrap();
        let request_args = types::Bytes((0u32, hash, peer).encode());

        // Absent, differently authorized, and trailing bytes all hold the signature.
        let mut trailing = Some(digest).encode();
        trailing.push(0);
        for bytes in [
            None::<[u8; 32]>.encode(),
            Some([1u8; 32]).encode(),
            trailing,
        ] {
            push_global_json_rpc_response(types::Bytes(bytes));
            assert_eq!(
                EthBridge::handle_outgoing_request(0, hash, finalized),
                Err(Error::FinalizedApprovalUnavailable)
            );
            assert!(state.pool_state.read().transactions.is_empty());
            assert!(state.pending_txs().is_empty());
        }
        push_global_json_rpc_response(types::Bytes(Some(digest).encode()));
        assert_ok!(EthBridge::handle_outgoing_request(0, hash, finalized));
        let requests = state.http_requests();
        assert_eq!(requests.len(), 4);
        for request in requests {
            assert_eq!(request["method"], "state_call");
            assert_eq!(
                request["params"],
                serde_json::json!([
                    "EthBridgeSigningApi_outgoing_approval_digest",
                    request_args,
                    finalized.hash
                ])
            );
        }
        assert_eq!(state.pool_state.read().transactions.len(), 1);
    });
}

#[test]
fn outgoing_approval_holds_changed_or_uncommitted_requests_even_at_finality() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        let hash = registered_outgoing();
        let finalized = mock_finalized_head(1);
        let peer = EthBridge::get_keystore_accounts().pop().unwrap();
        let contract = EthBridge::bridge_contract_address(0);
        let expected = EthBridge::outgoing_approval_digest(0, hash, &peer).unwrap();

        // A configuration change in the registration block is visible to both
        // the worker and finality. The registration-time commitment still wins.
        crate::BridgeContractAddress::<Runtime>::insert(0, H160::repeat_byte(0x57));
        assert_eq!(EthBridge::outgoing_approval_digest(0, hash, &peer), None);
        assert_eq!(
            EthBridge::handle_outgoing_request(0, hash, finalized),
            Err(Error::FinalizedApprovalUnavailable)
        );
        crate::BridgeContractAddress::<Runtime>::insert(0, contract);
        assert_eq!(
            EthBridge::outgoing_approval_digest(0, hash, &peer),
            Some(expected)
        );

        crate::OutgoingSigningDigests::<Runtime>::remove(0, hash);
        assert_eq!(EthBridge::outgoing_approval_digest(0, hash, &peer), None);
        assert_eq!(
            EthBridge::handle_outgoing_request(0, hash, finalized),
            Err(Error::FinalizedApprovalUnavailable)
        );
        assert!(state.pool_state.read().transactions.is_empty());
        assert!(state.http_requests().is_empty());
    });
}

#[test]
fn outgoing_approval_rejects_unknown_or_unrelated_finalized_head() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        let hash = registered_outgoing();
        let old_head = mock_finalized_head(1);
        System::set_block_number(2);
        for head in [
            FinalizedHead {
                hash: H256::repeat_byte(2),
                ..old_head
            },
            FinalizedHead {
                number: 3,
                ..old_head
            },
        ] {
            assert_eq!(
                EthBridge::handle_outgoing_request(0, hash, head),
                Err(Error::FinalizedApprovalUnavailable)
            );
        }
        frame_system::BlockHash::<Runtime>::remove(old_head.number);
        assert_eq!(
            EthBridge::handle_outgoing_request(0, hash, old_head),
            Err(Error::FinalizedApprovalUnavailable)
        );
        assert!(state.pool_state.read().transactions.is_empty());
        assert!(state.http_requests().is_empty());
    });
}

pub(super) fn deposit_log(hash: H256) -> Log {
    Log {
        address: types::H160(EthBridge::bridge_contract_address(0).0),
        removed: Some(false),
        topics: vec![types::H256(crate::DEPOSIT_TOPIC.0)],
        data: ethabi::encode(&[
            Token::FixedBytes(alice().encode()),
            Token::Uint(10.into()),
            Token::Address(types::H160(
                crate::RegisteredSidechainToken::<Runtime>::get(0, common::XOR)
                    .unwrap()
                    .0,
            )),
            Token::FixedBytes(vec![0; 32]),
        ])
        .into(),
        transaction_hash: Some(types::H256(hash.0)),
        block_number: Some(5.into()),
        transaction_index: Some(0.into()),
        block_hash: Some(types::H256::repeat_byte(1)),
        log_index: Some(0.into()),
        ..Default::default()
    }
}

#[test]
fn finalized_extrinsic_is_removed_without_resubmission() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        let block = SubstrateBlockLimited {
            header: header(10),
            extrinsics: vec![Decode::decode(&mut &vec![1u8, 2, 3].encode()[..]).unwrap()],
        };
        let hash = H256(blake2_256(&block.extrinsics[0].encode()));
        let call = frame_system::Call::<Runtime>::remark { remark: vec![9] };
        let pending = BTreeMap::from([(
            hash,
            SignedTransactionData::<Runtime>::new(hash, None, call),
        )]);
        StorageValueRef::persistent(STORAGE_PENDING_TRANSACTIONS_KEY).set(&pending);
        assert_ok!(EthBridge::handle_substrate_block(block, 10));
        assert!(state.pending_txs().is_empty());
        assert!(state.pool_state.read().transactions.is_empty());
    });
}

#[test]
fn substrate_cursor_survives_unavailable_block_and_rejects_corruption() {
    let (mut ext, _) = ExtBuilder::default().build();
    ext.execute_with(|| {
        push_global_http_failure();
        assert_eq!(EthBridge::handle_substrate(), Err(Error::HttpFetchingError));
        let cursor = StorageValueRef::persistent(STORAGE_SUB_TO_HANDLE_FROM_HEIGHT_KEY);
        cursor.set(&1u8);
        push_global_json_rpc_response(H256::zero());
        push_global_json_rpc_response(header(10));
        assert_eq!(EthBridge::handle_substrate(), Err(Error::ReadStorageError));
        cursor.set(&8u64);
        push_global_json_rpc_response(H256::zero());
        push_global_json_rpc_response(header(10));
        push_global_http_failure();
        assert_eq!(
            EthBridge::handle_substrate().map(|head| head.number),
            Ok(10)
        );
        assert_eq!(cursor.get::<u64>().unwrap(), Some(8));
    });
}

#[test]
fn scanned_deposits_must_be_inside_the_confirmed_query_range() {
    for recovery_active in [false, true] {
        let (mut ext, state) = ExtBuilder::default().build();
        ext.execute_with(|| {
            if recovery_active {
                sp_io::storage::set(common::recovery::POLICY_STORAGE_KEY, &[1]);
            }
            for height in [4u64, 8] {
                let mut log = deposit_log(H256::repeat_byte(9));
                log.block_number = Some(height.into());
                push_global_json_rpc_response(vec![log]);
                let mut cursor = 5;
                assert_eq!(
                    EthBridge::handle_logs(5, 7, &mut cursor, ETH_NETWORK_ID),
                    Err(Error::JsonDeserializationError)
                );
                assert_eq!(cursor, 5);
                assert!(state.pool_state.read().transactions.is_empty());
            }
            assert_eq!(state.http_requests().len(), 2);
        });
    }
}

#[test]
fn log_scanning_skips_foreign_malformed_and_already_imported_events() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        let hash = H256::repeat_byte(8);
        let seen = deposit_log(hash);
        crate::RequestStatuses::<Runtime>::insert(0, hash, RequestStatus::Pending);
        let mut foreign = seen.clone();
        foreign.address = types::H160::repeat_byte(0xee);
        let mut malformed = seen.clone();
        malformed.data = vec![1].into();
        let mut removed = seen.clone();
        removed.removed = Some(true);
        push_global_json_rpc_response(vec![foreign, malformed, removed, seen]);
        let mut cursor = 5;
        assert_ok!(EthBridge::handle_logs(5, 7, &mut cursor, 0));
        assert_eq!(cursor, 8);
        assert!(state.pool_state.read().transactions.is_empty());
        assert_eq!(
            crate::RequestStatuses::<Runtime>::get(0, hash),
            Some(RequestStatus::Pending)
        );
    });
}

#[test]
fn cancellation_handler_never_signs_receipt_based_refunds() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        let outgoing = outgoing();
        let request = OffchainRequest::outgoing(outgoing.clone());
        let hash = request.hash();
        crate::Requests::<Runtime>::insert(0, hash, request);
        crate::contract::FUNCTIONS.get_or_init(crate::contract::functions);
        let input = encode_outgoing_request_eth_call::<Runtime>(
            *crate::contract::RECEIVE_BY_ETHEREUM_ASSET_ADDRESS_ID
                .get()
                .unwrap(),
            &outgoing,
            hash,
        )
        .unwrap();
        let tx_hash = H256::repeat_byte(4);
        let load = LoadIncomingMetaRequest::<Runtime> {
            author: alice(),
            hash: tx_hash,
            kind: IncomingMetaRequestKind::CancelOutgoingRequest,
            timepoint: Default::default(),
            network_id: 0,
        };
        push_global_json_rpc_response(TransactionReceipt {
            transaction_hash: types::H256(tx_hash.0),
            to: Some(types::H160(EthBridge::bridge_contract_address(0).0)),
            status: Some(0.into()),
            block_number: Some(55.into()),
            gas_used: Some(90.into()),
            ..Default::default()
        });
        push_global_json_rpc_response(Transaction {
            hash: types::H256(tx_hash.0),
            to: Some(types::H160(EthBridge::bridge_contract_address(0).0)),
            gas: 100.into(),
            input: input.into(),
            ..Default::default()
        });
        assert_eq!(
            EthBridge::handle_offchain_request(OffchainRequest::LoadIncoming(
                LoadIncomingRequest::Meta(load, hash)
            )),
            Err(Error::PublicApprovalsRequireSettlement)
        );
        assert!(state.pending_txs().is_empty());
        assert!(state.pool_state.read().transactions.is_empty());
    });
}

#[test]
fn failed_multisig_queue_rebuilds_import_from_its_source_block() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        let id = EthBridge::bridge_account(0).unwrap();
        let hash = H256::repeat_byte(40);
        let at = bridge_multisig::Pallet::<Runtime>::sidechain_timepoint(33, 0);
        let load = LoadIncomingRequest::Transaction(LoadIncomingTransactionRequest::new(
            alice(),
            hash,
            at,
            IncomingTransactionRequestKind::Transfer,
            0,
        ));
        let inner: RuntimeCall = Call::<Runtime>::import_incoming_request {
            load_incoming_request: load,
            incoming_request_result: Err(Error::EthTransactionIsFailed.into()),
        }
        .into();
        let retry = bridge_multisig::Call::<Runtime>::as_multi {
            id: id.clone(),
            maybe_timepoint: Some(at),
            call: inner.encode(),
            store_call: true,
            max_weight: Weight::zero(),
        };
        let irrelevant = bridge_multisig::Call::<Runtime>::as_multi_threshold_1 {
            id: id.clone(),
            timepoint: Default::default(),
            call: Box::new(
                Call::<Runtime>::abort_request {
                    hash,
                    error: Error::UnknownRequest.into(),
                    network_id: 0,
                }
                .into(),
            ),
        };
        let unsupported = bridge_multisig::Call::<Runtime>::approve_as_multi {
            id,
            maybe_timepoint: Some(at),
            call_hash: [1; 32],
            max_weight: Weight::zero(),
        };
        let failed = BTreeMap::from([
            (
                hash,
                SignedTransactionData::<Runtime>::new(hash, None, retry),
            ),
            (
                H256::repeat_byte(41),
                SignedTransactionData::<Runtime>::new(H256::repeat_byte(41), None, irrelevant),
            ),
            (
                H256::repeat_byte(42),
                SignedTransactionData::<Runtime>::new(H256::repeat_byte(42), None, unsupported),
            ),
        ]);
        let storage = StorageValueRef::persistent(STORAGE_FAILED_PENDING_TRANSACTIONS_KEY);
        storage.set(&failed);
        let cursor = StorageValueRef::persistent(b"eth-bridge-ocw::eth-to-handle-from-height-0");
        cursor.set(&40u64);
        EthBridge::handle_failed_transactions_queue();
        assert_eq!(cursor.get::<u64>().unwrap(), Some(33));
        assert!(state.pool_state.read().transactions.is_empty());
    });
}

#[test]
fn missing_signing_key_prevents_outgoing_approval_retry_and_hook_bootstrap() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.register_extension(KeystoreExt::new(MemoryKeystore::new()));
    ext.execute_with(|| {
        let request = outgoing();
        let hash = OffchainRequest::outgoing(request.clone()).hash();
        assert_eq!(
            EthBridge::handle_outgoing_request(0, hash, mock_finalized_head(1)),
            Err(Error::NoLocalAccountForSigning)
        );
        assert!(matches!(
            EthBridge::get_signer(),
            Err(Error::NoLocalAccountForSigning)
        ));
        <EthBridge as Hooks<BlockNumber>>::offchain_worker(1);
        assert_eq!(
            StorageValueRef::persistent(crate::STORAGE_BOOTSTRAP_READY_KEY)
                .get::<u64>()
                .unwrap(),
            Some(0)
        );
        assert_eq!(
            StorageValueRef::persistent(crate::STORAGE_LOCAL_SIGNING_KEY_READY_KEY)
                .get::<u64>()
                .unwrap(),
            Some(0)
        );
        assert!(state.pool_state.read().transactions.is_empty());
    });
}

#[test]
fn non_peer_key_cannot_approve_or_bootstrap_any_network() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        crate::Peers::<Runtime>::remove(0);
        let request = outgoing();
        let hash = OffchainRequest::outgoing(request.clone()).hash();
        assert_eq!(
            EthBridge::handle_outgoing_request(0, hash, mock_finalized_head(1)),
            Err(Error::NoLocalAccountForSigning)
        );
        EthBridge::handle_network(0, mock_finalized_head(1));
        <EthBridge as Hooks<BlockNumber>>::offchain_worker(1);
        assert_eq!(
            StorageValueRef::persistent(crate::STORAGE_BOOTSTRAP_READY_KEY)
                .get::<u64>()
                .unwrap(),
            Some(0)
        );
        let metric = EthBridge::per_network_reason_metric_key(
            STORAGE_OUTGOING_APPROVAL_FAILURES_KEY,
            0,
            OUTGOING_APPROVAL_FAILURE_NO_LOCAL_PEER_KEY,
        );
        assert_eq!(
            StorageValueRef::persistent(&metric).get::<u64>().unwrap(),
            Some(1)
        );
        assert!(state.http_requests().is_empty());
        assert!(state.pool_state.read().transactions.is_empty());
    });
}

#[test]
fn legacy_seed_marker_bootstraps_but_worker_respects_lock_and_halt() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        StorageValueRef::persistent(crate::STORAGE_PEER_MARKER_KEY).clear();
        StorageValueRef::persistent(crate::STORAGE_PEER_SECRET_KEY).set(&vec![7u8; 32]);
        let mut lock = StorageLock::<'_, Time>::with_deadline(
            b"eth-bridge-ocw::lock",
            sp_core::offchain::Duration::from_millis(100000),
        );
        let guard = lock.try_lock().unwrap();
        <EthBridge as Hooks<BlockNumber>>::offchain_worker(1);
        assert_eq!(
            StorageValueRef::persistent(crate::STORAGE_BOOTSTRAP_READY_KEY)
                .get::<u64>()
                .unwrap(),
            Some(1)
        );
        assert!(state.http_requests().is_empty());
        drop(guard);
        let halt = common::bridge_halt::GuardianHalt {
            number: 1,
            block: 2,
        };
        sp_io::storage::set(
            common::bridge_halt::GUARDIAN_HALT_STORAGE_KEY,
            &halt.encode(),
        );
        <EthBridge as Hooks<BlockNumber>>::offchain_worker(2);
        EthBridge::offchain();
        assert_eq!(
            state.storage_read::<u64>(crate::STORAGE_GUARDIAN_HALT_STOPPED_KEY),
            Some(1)
        );
        assert!(state.http_requests().is_empty());
    });
}

#[test]
fn rpc_helpers_validate_params_encoding_auth_and_default_substrate_url() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        let body = b"{}".to_vec();
        push_global_raw_response(b"response");
        assert_eq!(
            EthBridge::http_request("http://test", body.clone(), &[], 8),
            Ok(b"response".to_vec())
        );
        push_global_raw_response(b"toolong");
        assert_eq!(
            EthBridge::http_request("http://test", body, &[], 1),
            Err(Error::HttpResponseTooLarge)
        );
        assert_eq!(
            EthBridge::json_rpc_request::<_, u64>("http://test", 0, "number", &3u64, &[]),
            Err(Error::JsonSerializationError)
        );
        push_global_raw_response(&[255]);
        assert_eq!(
            EthBridge::json_rpc_request::<_, u64>("http://test", 0, "number", &(), &[]),
            Err(Error::HttpFetchingError)
        );
        let params = serde_json::json!({"number": 5});
        push_global_json_rpc_response(10u64);
        assert_eq!(
            EthBridge::json_rpc_request::<_, u64>("http://test", 0, "number", &params, &[]),
            Ok(10)
        );
        assert_eq!(state.http_requests().last().unwrap()["params"], params);
        let key = format!("{}-0", crate::STORAGE_ETH_NODE_PARAMS);
        StorageValueRef::persistent(key.as_bytes()).set(&crate::NodeParams {
            url: "http://credential-test".into(),
            credentials: Some("Basic test".into()),
        });
        push_global_json_rpc_response(11u64);
        assert_eq!(
            EthBridge::eth_json_rpc_request::<_, u64>("number", &(), 0),
            Ok(11)
        );
        StorageValueRef::persistent(crate::STORAGE_SUB_NODE_URL_KEY).clear();
        push_global_json_rpc_response(12u64);
        assert_eq!(
            EthBridge::substrate_json_rpc_request::<_, u64>("number", &()),
            Ok(12)
        );
        push_global_http_failure();
        assert_eq!(
            EthBridge::load_is_used(H256::zero(), 0),
            Err(Error::HttpFetchingError)
        );
    });
}

#[test]
fn legacy_xor_guard_and_missing_multisig_account_fail_without_http() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        crate::LegacyEthereumXorDecommissioned::<Runtime>::put(true);
        let load = LoadIncomingTransactionRequest::new(
            alice(),
            H256::repeat_byte(1),
            Default::default(),
            IncomingTransactionRequestKind::TransferXOR,
            0,
        );
        assert_eq!(
            EthBridge::handle_offchain_request(OffchainRequest::LoadIncoming(
                LoadIncomingRequest::Transaction(load)
            )),
            Err(Error::DeprecatedLegacyXor)
        );
        assert!(!EthBridge::handle_pending_multisig_calls(99, 1000));
        assert_eq!(
            EthBridge::send_abort_request(
                H256::zero(),
                Error::UnknownRequest,
                Default::default(),
                0
            ),
            Err(Error::ExpectedPendingRequest)
        );
        assert!(state.http_requests().is_empty());
    });
}

#[test]
fn protocol_signer_requires_an_explicit_full_bridge_call() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        let id = EthBridge::bridge_account(0).unwrap();
        let user_call = Call::<Runtime>::transfer_to_sidechain {
            asset_id: common::XOR,
            to: H160::repeat_byte(2),
            amount: 10,
            network_id: 0,
        };
        assert_eq!(
            EthBridge::send_transaction(user_call.clone()),
            Err(Error::Forbidden)
        );
        for call in [
            RuntimeCall::System(frame_system::Call::remark { remark: vec![1] }),
            RuntimeCall::EthBridge(user_call),
        ] {
            assert_eq!(
                EthBridge::send_transaction(
                    bridge_multisig::Call::<Runtime>::as_multi_threshold_1 {
                        id: id.clone(),
                        timepoint: Default::default(),
                        call: Box::new(call),
                    }
                ),
                Err(Error::Forbidden)
            );
        }
        assert_eq!(
            EthBridge::send_transaction(bridge_multisig::Call::<Runtime>::cancel_as_multi {
                id: id.clone(),
                timepoint: Default::default(),
                call_hash: [9; 32],
            }),
            Err(Error::Forbidden)
        );
        let approve = |call_hash| bridge_multisig::Call::<Runtime>::approve_as_multi {
            id: id.clone(),
            maybe_timepoint: None,
            call_hash,
            max_weight: Weight::zero(),
        };
        // A hash-only wrapper never supplies an OCW signing intent.
        assert_eq!(
            EthBridge::send_transaction(approve([10; 32])),
            Err(Error::Forbidden)
        );
        bridge_multisig::Calls::<Runtime>::insert([11; 32], (vec![255u8], alice(), 0u128));
        assert_eq!(
            EthBridge::send_transaction(approve([11; 32])),
            Err(Error::Forbidden)
        );
        let protocol: RuntimeCall = Call::<Runtime>::import_incoming_request {
            load_incoming_request: LoadIncomingRequest::Transaction(
                LoadIncomingTransactionRequest::new(
                    alice(),
                    H256::repeat_byte(13),
                    Default::default(),
                    IncomingTransactionRequestKind::Transfer,
                    0,
                ),
            ),
            incoming_request_result: Err(Error::EthTransactionIsFailed.into()),
        }
        .into();
        let encoded = protocol.encode();
        let hash = blake2_256(&encoded);
        bridge_multisig::Calls::<Runtime>::insert(hash, (encoded, alice(), 0u128));
        assert_eq!(
            EthBridge::send_transaction(approve(hash)),
            Err(Error::Forbidden)
        );
        assert!(state.pool_state.read().transactions.is_empty());
        assert_eq!(
            EthBridge::send_transaction(bridge_multisig::Call::<Runtime>::as_multi_threshold_1 {
                id: alice(),
                timepoint: Default::default(),
                call: Box::new(protocol.clone()),
            }),
            Err(Error::UnknownNetwork)
        );
        bridge_multisig::Accounts::<Runtime>::remove(&id);
        assert_eq!(
            EthBridge::send_transaction(approve(hash)),
            Err(Error::Forbidden)
        );
        assert!(state.pool_state.read().transactions.is_empty());
    });
}

#[test]
fn pending_multisig_selection_ignores_thischain_and_unconfirmed_entries() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        let id = EthBridge::bridge_account(0).unwrap();
        for (hash, height) in [
            ([1; 32], MultiChainHeight::Thischain(1)),
            ([2; 32], MultiChainHeight::Sidechain(999)),
        ] {
            bridge_multisig::Multisigs::<Runtime>::insert(
                &id,
                hash,
                bridge_multisig::Multisig {
                    when: bridge_multisig::BridgeTimepoint { height, index: 0 },
                    deposit: 0,
                    depositor: id.clone(),
                    approvals: vec![id.clone()],
                },
            );
        }
        assert!(!EthBridge::handle_pending_multisig_calls(0, 1000));
        assert!(state.http_requests().is_empty());
        assert_eq!(
            bridge_multisig::Multisigs::<Runtime>::iter_prefix(id).count(),
            2
        );
    });
}

#[test]
fn xor_compatibility_receipts_accept_only_xor_deposits() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        crate::LegacyEthereumXorDecommissioned::<Runtime>::put(false);
        let hash = H256::repeat_byte(20);
        let load = LoadIncomingTransactionRequest::new(
            alice(),
            hash,
            Default::default(),
            IncomingTransactionRequestKind::TransferXOR,
            0,
        );
        let mut log = deposit_log(hash);
        log.block_hash = Some(types::H256::repeat_byte(1));
        let receipt = TransactionReceipt {
            transaction_hash: types::H256(hash.0),
            to: Some(types::H160(EthBridge::bridge_contract_address(0).0)),
            status: Some(1.into()),
            block_number: Some(5.into()),
            block_hash: log.block_hash,
            logs: vec![log.clone()],
            ..Default::default()
        };
        push_global_json_rpc_response(receipt.clone());
        assert_ok!(EthBridge::handle_offchain_request(
            OffchainRequest::LoadIncoming(LoadIncomingRequest::Transaction(load.clone()))
        ));
        assert_eq!(state.pool_state.read().transactions.len(), 1);
        let mut other = log;
        other.data = ethabi::encode(&[
            Token::FixedBytes(alice().encode()),
            Token::Uint(10.into()),
            Token::Address(types::H160(
                crate::RegisteredSidechainToken::<Runtime>::get(0, common::VAL)
                    .unwrap()
                    .0,
            )),
            Token::FixedBytes(vec![0; 32]),
        ])
        .into();
        push_global_json_rpc_response(TransactionReceipt {
            logs: vec![other],
            ..receipt
        });
        assert_eq!(
            EthBridge::handle_offchain_request(OffchainRequest::LoadIncoming(
                LoadIncomingRequest::Transaction(load)
            )),
            Err(Error::ExpectedXORTransfer)
        );
        assert_eq!(state.pool_state.read().transactions.len(), 1);
    });
}

#[test]
fn legacy_peer_parser_checks_method_abi_and_receipt_compatibility_path() {
    use crate::requests::OutgoingAddPeerCompat;
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        let load = LoadIncomingTransactionRequest::new(
            alice(),
            H256::repeat_byte(30),
            Default::default(),
            IncomingTransactionRequestKind::AddPeerCompat,
            0,
        );
        assert_eq!(
            EthBridge::parse_old_incoming_request_method_call(load.clone(), Transaction::default()),
            Err(Error::UnknownMethodId)
        );
        let selector = *crate::contract::ADD_PEER_BY_PEER_ID
            .get_or_init(crate::contract::init_add_peer_by_peer_fn);
        assert_eq!(
            EthBridge::parse_old_incoming_request_method_call(
                load.clone(),
                Transaction {
                    input: selector.to_vec().into(),
                    ..Default::default()
                }
            ),
            Err(Error::EthAbiDecodingError)
        );
        let request =
            OffchainRequest::outgoing(OutgoingRequest::AddPeerCompat(OutgoingAddPeerCompat::<
                Runtime,
            > {
                author: alice(),
                peer_address: H160::repeat_byte(2),
                peer_account_id: common::mock::bob(),
                nonce: 1,
                network_id: 0,
                timepoint: Default::default(),
            }));
        let hash = request.hash();
        crate::Requests::<Runtime>::insert(0, hash, request);
        crate::PendingPeerOperation::<Runtime>::insert(0, true, (hash, H160::repeat_byte(2), true));
        crate::PendingPeer::<Runtime>::insert(0, common::mock::bob());
        crate::RequestStatuses::<Runtime>::insert(0, hash, RequestStatus::ApprovalsReady);
        crate::Requests::<Runtime>::insert(
            0,
            load.hash,
            OffchainRequest::LoadIncoming(LoadIncomingRequest::PeerChange(load.clone(), hash)),
        );
        let function = crate::contract::ADD_PEER_BY_PEER_FN.get().unwrap();
        let input = function
            .encode_input(&[
                Token::Address(types::H160::repeat_byte(2)),
                Token::FixedBytes(hash.0.to_vec()),
                Token::Array(vec![]),
                Token::Array(vec![]),
                Token::Array(vec![]),
            ])
            .unwrap();
        let block_hash = Some(types::H256::repeat_byte(11));
        let to = Some(types::H160(EthBridge::val_master_contract_address().0));
        push_global_json_rpc_response(Transaction {
            hash: types::H256(load.hash.0),
            block_hash,
            transaction_index: Some(0.into()),
            to,
            input: input.into(),
            block_number: Some(15.into()),
            ..Default::default()
        });
        let parsed = EthBridge::parse_incoming_request(
            TransactionReceipt {
                transaction_hash: types::H256(load.hash.0),
                status: Some(1.into()),
                block_number: Some(15.into()),
                block_hash,
                to,
                ..Default::default()
            },
            load,
        )
        .unwrap();
        let IncomingRequest::ChangePeersCompat(ref change) = parsed else {
            panic!("compatibility peer request expected")
        };
        assert_eq!(change.at_height, 15);
        assert_eq!(change.peer_account_id, common::mock::bob());
        assert!(change.added);
        assert_eq!(state.http_requests().len(), 1);

        let bridge = EthBridge::bridge_account(0).unwrap();
        let incoming_hash = OffchainRequest::incoming(parsed.clone()).hash();
        assert_ok!(EthBridge::register_incoming_request(
            RuntimeOrigin::signed(bridge.clone()),
            parsed
        ));
        // Even a later operation with the same direction and address cannot
        // consume the acknowledgement of the previous rotation.
        crate::PendingPeerOperation::<Runtime>::insert(
            0,
            true,
            (H256::repeat_byte(0xd4), H160::repeat_byte(2), true),
        );
        frame_support::assert_err!(
            EthBridge::finalize_incoming_request(RuntimeOrigin::signed(bridge), incoming_hash, 0),
            Error::WrongPendingPeer
        );
        assert_eq!(
            crate::RequestStatuses::<Runtime>::get(0, incoming_hash),
            Some(RequestStatus::Pending)
        );
        assert!(!crate::PendingEthPeersSync::<Runtime>::get().is_ready());
    });
}

#[test]
fn canonical_log_import_supersedes_public_pending_or_failed_wrong_kind_load() {
    use common::AssetInfoProvider;
    for failed in [false, true] {
        let (mut ext, state) = ExtBuilder::default().build();
        ext.execute_with(|| {
            let network = ETH_NETWORK_ID;
            let tx_hash = H256::repeat_byte(0xab);
            let author = common::mock::alice();
            let bridge = crate::BridgeAccount::<Runtime>::get(network).unwrap();
            assert_ok!(EthBridge::request_from_sidechain(
                RuntimeOrigin::signed(author.clone()),
                tx_hash,
                IncomingTransactionRequestKind::AddAsset.into(),
                network
            ));
            if failed {
                assert_ok!(EthBridge::abort_request(
                    RuntimeOrigin::signed(bridge.clone()),
                    tx_hash,
                    Error::UnknownEvent.into(),
                    network
                ));
            }
            assert!(!crate::LoadToIncomingRequestHash::<Runtime>::contains_key(
                network, tx_hash
            ));
            let log = deposit_log(tx_hash);
            push_global_json_rpc_response(vec![log.clone()]);
            push_global_json_rpc_response(receipt_for_log(&log));
            let mut cursor = 5;
            assert_ok!(EthBridge::handle_logs(5, 7, &mut cursor, network));
            assert_eq!(
                state.pool_state.read().transactions.len(),
                1,
                "a public wrong-kind hint cannot suppress the genuine deposit log"
            );
            let load = crate::requests::LoadIncomingTransactionRequest::new(
                author.clone(),
                tx_hash,
                bridge_multisig::Pallet::<Runtime>::sidechain_timepoint(5, 0),
                IncomingTransactionRequestKind::Transfer,
                network,
            );
            let incoming = IncomingRequest::try_from_contract_event(
                crate::contract::ContractEvent::Deposit(crate::contract::DepositEvent::new(
                    author.clone(),
                    10.into(),
                    crate::RegisteredSidechainToken::<Runtime>::get(network, common::XOR).unwrap(),
                    H256::zero(),
                )),
                load.clone(),
                5,
            )
            .unwrap();
            let IncomingRequest::Transfer(ref transfer) = incoming else {
                panic!("deposit fixture")
            };
            let expected_amount = transfer.amount;
            assert!(expected_amount > 0);
            let incoming_hash = crate::requests::OffchainRequest::incoming(incoming.clone()).hash();
            let load = crate::requests::LoadIncomingRequest::Transaction(load);
            let call = crate::Call::import_incoming_request {
                load_incoming_request: load.clone(),
                incoming_request_result: Ok(incoming.clone()),
            };
            assert_eq!(
                EthBridge::validate_peer_protocol_call(&bridge, &call),
                Ok(true)
            );
            let before = Assets::free_balance(&common::XOR, &author).unwrap();
            assert_ok!(EthBridge::import_incoming_request(
                RuntimeOrigin::signed(bridge.clone()),
                load.clone(),
                Ok(incoming.clone())
            ));
            assert_eq!(
                crate::RequestStatuses::<Runtime>::get(network, incoming_hash),
                Some(RequestStatus::Done)
            );
            assert_eq!(
                Assets::free_balance(&common::XOR, &author).unwrap(),
                before + expected_amount
            );
            assert!(!EthBridge::should_import_sidechain_transaction(
                network, tx_hash
            ));
            assert!(EthBridge::validate_peer_protocol_call(&bridge, &call).is_err());
            assert!(EthBridge::import_incoming_request(
                RuntimeOrigin::signed(bridge),
                load,
                Ok(incoming)
            )
            .is_err());
            assert_eq!(
                Assets::free_balance(&common::XOR, &author).unwrap(),
                before + expected_amount
            );
            assert!(!crate::RequestsQueue::<Runtime>::get(network).contains(&tx_hash));
        });
    }
}

#[test]
fn failed_canonical_import_is_not_reopened_by_a_public_hint_or_log_scan() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        let network = ETH_NETWORK_ID;
        let tx_hash = H256::repeat_byte(0xac);
        let author = common::mock::alice();
        let bridge = crate::BridgeAccount::<Runtime>::get(network).unwrap();
        let load = crate::requests::LoadIncomingRequest::Transaction(
            crate::requests::LoadIncomingTransactionRequest::new(
                author.clone(),
                tx_hash,
                bridge_multisig::Pallet::<Runtime>::sidechain_timepoint(5, 0),
                IncomingTransactionRequestKind::Transfer,
                network,
            ),
        );
        assert_ok!(EthBridge::import_incoming_request(
            RuntimeOrigin::signed(bridge),
            load,
            Err(Error::UnknownAssetId.into())
        ));
        assert!(!crate::LoadToIncomingRequestHash::<Runtime>::contains_key(
            network, tx_hash
        ));
        for redirect in [false, true] {
            let requests = EthBridge::get_requests(&[tx_hash], Some(network), redirect).unwrap();
            assert_eq!(requests.len(), 1);
            assert!(matches!(
                &requests[0],
                (OffchainRequest::LoadIncoming(_), RequestStatus::Failed(_))
            ));
        }
        for consumed_incoming in [false, true] {
            if consumed_incoming {
                crate::LoadToIncomingRequestHash::<Runtime>::insert(
                    network,
                    tx_hash,
                    H256::repeat_byte(0xad),
                );
            }
            assert!(!EthBridge::should_import_sidechain_transaction(
                network, tx_hash
            ));
            assert!(EthBridge::request_from_sidechain(
                RuntimeOrigin::signed(author.clone()),
                tx_hash,
                IncomingTransactionRequestKind::Transfer.into(),
                network
            )
            .is_err());
            push_global_json_rpc_response(vec![deposit_log(tx_hash)]);
            let mut cursor = 5;
            assert_ok!(EthBridge::handle_logs(5, 7, &mut cursor, network));
            assert!(state.pool_state.read().transactions.is_empty());
        }
    });
}
