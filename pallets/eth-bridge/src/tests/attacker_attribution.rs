use super::coverage_paths::deposit_log;
use super::*;
use crate::requests::{AssetKind, IncomingTransfer};
use crate::tests::{mock::*, Error};
use crate::types::{self, TransactionReceipt};
use common::mock::{alice, bob};
use frame_support::assert_ok;
use sp_core::H160;

fn receipt(hash: H256) -> TransactionReceipt {
    let mut log = deposit_log(hash);
    let block_hash = types::H256::repeat_byte(7);
    log.block_hash = Some(block_hash);
    log.log_index = Some(0.into());
    TransactionReceipt {
        transaction_hash: types::H256(hash.0),
        transaction_index: 0.into(),
        block_hash: Some(block_hash),
        block_number: Some(5.into()),
        from: types::H160(common::recovery::ATTACKER_EVM),
        to: Some(types::H160(EthBridge::bridge_contract_address(0).0)),
        logs: vec![log],
        status: Some(1.into()),
        ..Default::default()
    }
}

fn load(hash: H256) -> LoadIncomingTransactionRequest<Runtime> {
    LoadIncomingTransactionRequest::new(
        alice(),
        hash,
        bridge_multisig::Pallet::<Runtime>::sidechain_timepoint(5, 0),
        IncomingTransactionRequestKind::Transfer,
        0,
    )
}

fn enable_policy() {
    common::recovery::bridge_admission_fixtures::complete([1; 32]);
}

fn transfer(request: IncomingRequest<Runtime>) -> IncomingTransfer<Runtime> {
    let IncomingRequest::Transfer(transfer) = request else {
        panic!("deposit must parse as transfer")
    };
    transfer
}

#[test]
fn recovery_requested_deposit_binds_sender_without_changing_historical_parser() {
    let (mut ext, _) = ExtBuilder::default().build();
    ext.execute_with(|| {
        let hash = H256::repeat_byte(9);
        let receipt = receipt(hash);
        let historical = EthBridge::parse_incoming_request(receipt.clone(), load(hash)).unwrap();
        assert_eq!(transfer(historical.clone()).from, H160::zero());
        enable_policy();
        let attributed = EthBridge::parse_incoming_request(receipt, load(hash)).unwrap();
        assert_eq!(
            transfer(attributed.clone()).from,
            H160(common::recovery::ATTACKER_EVM)
        );
        let mut only_sender = transfer(historical);
        only_sender.from = H160(common::recovery::ATTACKER_EVM);
        assert_eq!(
            attributed.encode(),
            IncomingRequest::Transfer(only_sender).encode()
        );
    });
}

#[test]
fn recovery_receipt_attribution_rejects_inconsistent_rpc_metadata() {
    for scenario in 0..11 {
        let (mut ext, _) = ExtBuilder::default().build();
        ext.execute_with(|| {
            enable_policy();
            let hash = H256::repeat_byte(9);
            let mut receipt = receipt(hash);
            match scenario {
                0 => receipt.transaction_hash = types::H256::repeat_byte(10),
                1 => receipt.from = types::H160::zero(),
                2 => receipt.block_number = None,
                3 => receipt.block_hash = None,
                4 => receipt.status = Some(0.into()),
                5 => receipt.logs[0].transaction_hash = Some(types::H256::repeat_byte(10)),
                6 => receipt.logs[0].block_number = Some(6.into()),
                7 => receipt.logs[0].block_hash = Some(types::H256::repeat_byte(10)),
                8 => receipt.logs[0].transaction_index = Some(1.into()),
                9 => receipt.logs[0].removed = Some(true),
                10 => receipt.logs[0].address = types::H160::repeat_byte(92),
                _ => unreachable!(),
            }
            assert_eq!(
                EthBridge::parse_attributed_transfer(receipt, load(hash), None),
                Err(Error::JsonDeserializationError),
                "scenario {scenario}"
            );
        });
    }
}

#[test]
fn pre_recovery_finalization_reconstructs_the_deposit_from_the_current_receipt() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        let hash = H256::repeat_byte(9);
        let receipt = receipt(hash);
        let registered = EthBridge::parse_incoming_request(receipt.clone(), load(hash)).unwrap();
        push_global_json_rpc_response(receipt.clone());
        assert_eq!(registered.check_existence(), Ok(true));
        let mut changed = transfer(registered.clone());
        changed.amount += 1;
        push_global_json_rpc_response(receipt.clone());
        assert_eq!(
            IncomingRequest::Transfer(changed).check_existence(),
            Err(Error::JsonDeserializationError)
        );
        let mut changed_receipt = receipt;
        changed_receipt.logs.clear();
        push_global_json_rpc_response(changed_receipt);
        assert_eq!(
            registered.check_existence(),
            Err(Error::JsonDeserializationError)
        );
        assert!(state.pool_state.read().transactions.is_empty());
    });
}

#[test]
fn recovery_pending_deposit_requires_exact_canonical_economic_fields_and_sender() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        enable_policy();
        let hash = H256::repeat_byte(9);
        let receipt = receipt(hash);
        let original = EthBridge::parse_incoming_request(receipt.clone(), load(hash)).unwrap();
        push_global_json_rpc_response(receipt.clone());
        assert_eq!(original.check_existence(), Ok(true));
        for scenario in 0..8 {
            let mut forged = transfer(original.clone());
            match scenario {
                0 => forged.from = H160::zero(),
                1 => forged.from = H160::repeat_byte(11),
                2 => forged.to = bob(),
                3 => forged.amount += 1,
                4 => forged.asset_id = common::DAI,
                5 => forged.asset_kind = AssetKind::Sidechain,
                6 => forged.at_height += 1,
                7 => forged.should_take_fee = true,
                _ => unreachable!(),
            }
            let forged = IncomingRequest::Transfer(forged);
            let original_bytes = forged.encode();
            push_global_json_rpc_response(receipt.clone());
            assert_eq!(
                forged.check_existence(),
                Err(Error::JsonDeserializationError),
                "scenario {scenario}"
            );
            assert_eq!(
                forged.encode(),
                original_bytes,
                "stored request is immutable"
            );
        }
        assert!(state.pool_state.read().transactions.is_empty());
    });
}

#[test]
fn recovery_invalid_public_hints_stop_retrying_but_pending_deposits_stay_held() {
    for scenario in 0..3 {
        let (mut ext, state) = ExtBuilder::default().build();
        ext.execute_with(|| {
            enable_policy();
            let hash = H256::repeat_byte(9);
            let valid_receipt = receipt(hash);
            let pending =
                EthBridge::parse_incoming_request(valid_receipt.clone(), load(hash)).unwrap();
            let mut invalid = valid_receipt.clone();
            let expected = match scenario {
                0 => {
                    invalid.status = Some(0.into());
                    invalid.logs.clear();
                    Error::EthTransactionIsFailed
                }
                1 => {
                    invalid.logs.clear();
                    Error::UnknownEvent
                }
                2 => {
                    invalid.logs[0].address = types::H160::repeat_byte(92);
                    Error::UnknownEvent
                }
                _ => unreachable!(),
            };
            crate::tests::request_incoming(
                alice(),
                hash,
                IncomingTransactionRequestKind::Transfer.into(),
                0,
            )
            .unwrap();
            let hint = crate::Requests::<Runtime>::get(0, hash).unwrap();
            push_global_json_rpc_response(invalid.clone());
            let error = EthBridge::handle_offchain_request(hint).unwrap_err();
            assert_eq!(error, expected);
            assert!(!error.should_retry());

            // The same RPC response cannot authorize abandoning an already
            // parsed monetary request, or skipping an independently seen log.
            push_global_json_rpc_response(invalid.clone());
            assert_eq!(
                pending.check_existence(),
                Err(Error::JsonDeserializationError)
            );
            assert_eq!(
                EthBridge::parse_attributed_transfer(
                    invalid.clone(),
                    load(hash),
                    Some(&valid_receipt.logs[0]),
                ),
                Err(Error::JsonDeserializationError)
            );
            // An incomplete receipt still provides no deterministic rejection.
            invalid.block_hash = None;
            assert_eq!(
                EthBridge::parse_incoming_request(invalid, load(hash)),
                Err(Error::JsonDeserializationError)
            );
            assert!(state.pending_txs().is_empty());
            assert!(state.pool_state.read().transactions.is_empty());
        });
    }
}

#[test]
fn recovery_null_receipt_rejects_public_hint_but_holds_pending_transfer() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        enable_policy();
        let hash = H256::repeat_byte(9);
        let valid_receipt = receipt(hash);
        let pending = EthBridge::parse_incoming_request(valid_receipt.clone(), load(hash)).unwrap();
        let original = pending.encode();
        crate::tests::request_incoming(
            alice(),
            hash,
            IncomingTransactionRequestKind::Transfer.into(),
            0,
        )
        .unwrap();
        let hint = crate::Requests::<Runtime>::get(0, hash).unwrap();
        push_global_json_rpc_response(Option::<TransactionReceipt>::None);
        let hint_error = EthBridge::handle_offchain_request(hint).unwrap_err();
        assert_eq!(hint_error, Error::FailedToLoadTransaction);
        assert!(!hint_error.should_retry());

        push_global_json_rpc_response(Option::<TransactionReceipt>::None);
        assert_eq!(
            pending.check_existence(),
            Err(Error::JsonDeserializationError)
        );
        push_global_json_rpc_response(Option::<TransactionReceipt>::None);
        let error = EthBridge::handle_offchain_request(OffchainRequest::incoming(pending.clone()))
            .unwrap_err();
        assert_eq!(error, Error::JsonDeserializationError);
        assert!(error.should_retry(), "the worker must not submit an abort");
        assert_eq!(pending.encode(), original);

        push_global_http_failure();
        assert_eq!(pending.check_existence(), Err(Error::HttpFetchingError));
        push_global_json_rpc_response(vec![valid_receipt.logs[0].clone()]);
        push_global_json_rpc_response(Option::<TransactionReceipt>::None);
        let mut cursor = 5;
        assert_eq!(
            EthBridge::handle_logs(5, 7, &mut cursor, 0),
            Err(Error::FailedToLoadTransaction)
        );
        assert_eq!(cursor, 5);
        assert!(state.pending_txs().is_empty());
        assert!(state.pool_state.read().transactions.is_empty());
    });
}

#[test]
fn recovery_scanner_import_contains_receipt_sender() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        enable_policy();
        let hash = H256::repeat_byte(9);
        let receipt = receipt(hash);
        push_global_json_rpc_response(receipt.logs.clone());
        push_global_json_rpc_response(receipt);
        let mut cursor = 5;
        assert_ok!(EthBridge::handle_logs(5, 7, &mut cursor, 0));
        assert_eq!(cursor, 8);
        assert_eq!(state.pending_txs().len(), 1);
        let tx = state.pending_txs().into_values().next().unwrap();
        let RuntimeCall::Multisig(bridge_multisig::Call::as_multi { call, .. }) = tx.call else {
            panic!("expected multisig import")
        };
        let RuntimeCall::EthBridge(Call::import_incoming_request {
            incoming_request_result,
            ..
        }) = RuntimeCall::decode(&mut &call[..]).unwrap()
        else {
            panic!("expected incoming import")
        };
        let transfer = transfer(incoming_request_result.unwrap());
        assert_eq!(transfer.from, H160(common::recovery::ATTACKER_EVM));
        assert_eq!(transfer.tx_hash, hash);
        assert_eq!(transfer.to, alice());
        // The mock denomination factor is ten; attribution preserves conversion.
        assert_eq!(transfer.amount, 1);
    });
}

#[test]
fn recovery_scanner_receipt_failure_never_submits_failure_or_advances_cursor() {
    for scenario in 0..5 {
        let (mut ext, state) = ExtBuilder::default().build();
        ext.execute_with(|| {
            enable_policy();
            let hash = H256::repeat_byte(9);
            let mut receipt = receipt(hash);
            let mut observed = receipt.logs[0].clone();
            if scenario == 2 {
                observed.block_hash = Some(types::H256::repeat_byte(10));
            }
            if scenario == 3 {
                // A well-formed but different deposit log is not canonical evidence.
                observed.data = ethabi::encode(&[
                    ethabi::Token::FixedBytes(bob().encode()),
                    ethabi::Token::Uint(10.into()),
                    ethabi::Token::Address(types::H160(
                        crate::RegisteredSidechainToken::<Runtime>::get(0, common::XOR)
                            .unwrap()
                            .0,
                    )),
                    ethabi::Token::FixedBytes(vec![0; 32]),
                ])
                .into();
            }
            push_global_json_rpc_response(vec![observed]);
            if scenario == 0 {
                push_global_http_failure();
            } else {
                if scenario == 1 {
                    receipt.transaction_hash = types::H256::repeat_byte(10);
                }
                if scenario == 4 {
                    receipt.from = types::H160::zero();
                }
                push_global_json_rpc_response(receipt);
            }
            let mut cursor = 5;
            let error = EthBridge::handle_logs(5, 7, &mut cursor, 0).unwrap_err();
            assert!(error.should_retry(), "scenario {scenario}: {error:?}");
            assert_eq!(cursor, 5, "scenario {scenario}");
            assert!(state.pending_txs().is_empty());
            assert!(state.pool_state.read().transactions.is_empty());
            assert!(!crate::RequestStatuses::<Runtime>::contains_key(0, hash));
        });
    }
}

#[test]
fn recovery_indirect_requested_deposit_and_pending_confirmation_use_known_emitter() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        enable_policy();
        let hash = H256::repeat_byte(9);
        let mut receipt = receipt(hash);
        receipt.to = Some(types::H160::repeat_byte(90));
        crate::tests::request_incoming(
            alice(),
            hash,
            IncomingTransactionRequestKind::Transfer.into(),
            0,
        )
        .unwrap();
        let request = crate::Requests::<Runtime>::get(0, hash).unwrap();
        push_global_json_rpc_response(receipt.clone());
        assert_ok!(EthBridge::handle_offchain_request(request));
        let tx = state.pending_txs().into_values().next().unwrap();
        let RuntimeCall::Multisig(bridge_multisig::Call::as_multi { call, .. }) = tx.call else {
            panic!("expected multisig registration")
        };
        let RuntimeCall::EthBridge(Call::register_incoming_request { incoming_request }) =
            RuntimeCall::decode(&mut &call[..]).unwrap()
        else {
            panic!("expected incoming registration")
        };
        assert_eq!(
            transfer(incoming_request.clone()).from,
            H160(common::recovery::ATTACKER_EVM)
        );
        push_global_json_rpc_response(receipt.clone());
        assert_eq!(incoming_request.check_existence(), Ok(true));
        // Other protocol paths retain the old known-outer-target restriction.
        push_global_json_rpc_response(receipt);
        assert_eq!(
            EthBridge::load_tx_receipt(hash, 0),
            Err(Error::UnknownContractAddress)
        );
    });
}

#[test]
fn recovery_scanner_indirect_and_duplicate_logs_do_not_block_later_deposits() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        enable_policy();
        let first_hash = H256::repeat_byte(9);
        let second_hash = H256::repeat_byte(10);
        let mut first = receipt(first_hash);
        first.to = Some(types::H160::repeat_byte(90));
        let mut another_deposit = first.logs[0].clone();
        another_deposit.log_index = Some(1.into());
        first.logs.push(another_deposit);
        let mut second = receipt(second_hash);
        second.transaction_index = 1.into();
        second.logs[0].transaction_index = Some(1.into());
        second.logs[0].log_index = Some(2.into());
        let mut logs = first.logs.clone();
        logs.extend(second.logs.clone());
        push_global_json_rpc_response(logs);
        push_global_json_rpc_response(first);
        push_global_json_rpc_response(second);
        let mut cursor = 5;
        assert_ok!(EthBridge::handle_logs(5, 7, &mut cursor, 0));
        assert_eq!(cursor, 8);
        let pending = state.pending_txs();
        assert_eq!(pending.len(), 3);
        let mut sibling_indices = BTreeSet::new();
        let mut hashes = BTreeSet::new();
        for tx in pending.into_values() {
            let RuntimeCall::Multisig(bridge_multisig::Call::as_multi { call, .. }) = tx.call
            else {
                panic!("expected multisig import")
            };
            let RuntimeCall::EthBridge(Call::import_incoming_request {
                incoming_request_result,
                ..
            }) = RuntimeCall::decode(&mut &call[..]).unwrap()
            else {
                panic!("expected incoming import")
            };
            let incoming = match incoming_request_result.unwrap() {
                IncomingRequest::Transfer(single) => single,
                IncomingRequest::DepositLog(row, pos) => {
                    assert_eq!(row.tx_hash, first_hash);
                    assert_eq!(pos.first, 0);
                    assert!(sibling_indices.insert(pos.index));
                    row
                }
                _ => panic!("unexpected incoming kind"),
            };
            assert_eq!(incoming.from, H160(common::recovery::ATTACKER_EVM));
            hashes.insert(incoming.tx_hash);
        }
        assert_eq!(sibling_indices, BTreeSet::from([0, 1]));
        assert_eq!(hashes, BTreeSet::from([first_hash, second_hash]));
    });
}

#[test]
fn recovery_scanner_canonical_unsupported_asset_does_not_pin_later_deposits() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        enable_policy();
        let invalid_hash = H256::repeat_byte(9);
        let valid_hash = H256::repeat_byte(10);
        let mut invalid = receipt(invalid_hash);
        invalid.logs[0].data = ethabi::encode(&[
            ethabi::Token::FixedBytes(alice().encode()),
            ethabi::Token::Uint(10.into()),
            ethabi::Token::Address(types::H160::repeat_byte(91)),
            ethabi::Token::FixedBytes(vec![0; 32]),
        ])
        .into();
        let mut valid = receipt(valid_hash);
        valid.transaction_index = 1.into();
        valid.logs[0].transaction_index = Some(1.into());
        valid.logs[0].log_index = Some(1.into());
        let mut logs = invalid.logs.clone();
        logs.extend(valid.logs.clone());
        push_global_json_rpc_response(logs);
        push_global_json_rpc_response(invalid);
        push_global_json_rpc_response(valid);
        let mut cursor = 5;
        assert_ok!(EthBridge::handle_logs(5, 7, &mut cursor, 0));
        assert_eq!(cursor, 8);
        assert_eq!(state.pending_txs().len(), 2);
        let mut hashes = BTreeSet::new();
        for tx in state.pending_txs().into_values() {
            let RuntimeCall::Multisig(bridge_multisig::Call::as_multi { call, .. }) = tx.call
            else {
                panic!("expected multisig import")
            };
            let RuntimeCall::EthBridge(Call::import_incoming_request {
                load_incoming_request,
                incoming_request_result,
            }) = RuntimeCall::decode(&mut &call[..]).unwrap()
            else {
                panic!("expected incoming import")
            };
            let hash = load_incoming_request.hash();
            hashes.insert(hash);
            if hash == invalid_hash {
                assert_eq!(
                    incoming_request_result,
                    Err(Error::UnsupportedAssetId.into())
                );
            } else {
                assert_eq!(
                    transfer(incoming_request_result.unwrap()).tx_hash,
                    valid_hash
                );
            }
        }
        assert_eq!(hashes, BTreeSet::from([invalid_hash, valid_hash]));
    });
}

#[test]
fn restored_scan_revisits_the_outage_deposit_after_signing_was_refused() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        enable_policy();
        let height = &crate::eth_scan_cursor_key(0);
        StorageValueRef::persistent(height).set(&5u64);
        let deposit = receipt(H256::repeat_byte(11));
        let tip = CONFIRMATION_INTERVAL + 7;
        let scan = || {
            push_global_json_rpc_response(types::U64::from(tip));
            push_global_json_rpc_response(deposit.logs.clone());
            push_global_json_rpc_response(deposit.clone());
            EthBridge::handle_ethereum(0, false)
        };

        set_signed_transaction_creation_results(&[false]);
        assert_ok!(scan());
        assert!(state.pool_state.read().transactions.is_empty());
        assert!(state.pending_txs().is_empty());
        assert_eq!(state.storage_read::<u64>(height), Some(5));

        // Once signing resumes, submit and cache the same extrinsic using one signature.
        set_signed_transaction_creation_results(&[true, false]);
        assert_ok!(scan());
        assert_eq!(state.pool_state.read().transactions.len(), 1);
        assert_eq!(state.pending_txs().len(), 1);
        assert_eq!(state.storage_read::<u64>(height), Some(8));
        let from_blocks: Vec<_> = state
            .http_requests()
            .into_iter()
            .filter(|request| request["method"] == "eth_getLogs")
            .map(|request| request["params"][0]["fromBlock"].clone())
            .collect();
        assert_eq!(from_blocks, vec!["0x5", "0x5"]);
    });
}

#[test]
fn live_and_requested_deposits_pass_a_malformed_event_in_the_same_receipt() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        enable_policy();
        let hash = H256::repeat_byte(9);
        let mut mined = receipt(hash);
        let mut malformed = mined.logs[0].clone();
        malformed.data.0.pop();
        mined.logs[0].log_index = Some(1.into());
        mined.logs.insert(0, malformed);
        let observed = mined.logs[1].clone();
        let canonical = EthBridge::parse_incoming_request(mined.clone(), load(hash)).unwrap();
        assert_eq!(transfer(canonical).tx_hash, hash);

        let mut bad_index = observed;
        bad_index.transaction_index = Some((u64::from(u32::MAX) + 1).into());
        let mut page = mined.logs.clone();
        page.push(bad_index);
        push_global_json_rpc_response(page);
        push_global_json_rpc_response(mined);
        let mut cursor = 5;
        assert_ok!(EthBridge::handle_logs(5, 7, &mut cursor, 0));
        assert_eq!(cursor, 8);
        assert_eq!(state.pending_txs().len(), 1);
    });
}

#[test]
fn later_authentic_deposit_in_a_receipt_does_not_hold_the_next_transaction() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        enable_policy();
        let mut first = receipt(H256::repeat_byte(9));
        let mut later = first.logs[0].clone();
        later.log_index = Some(1.into());
        first.logs.push(later.clone());
        let mut next = receipt(H256::repeat_byte(10));
        next.transaction_index = 1.into();
        next.logs[0].transaction_index = Some(1.into());
        next.logs[0].log_index = Some(2.into());
        push_global_json_rpc_response(vec![later, next.logs[0].clone()]);
        push_global_json_rpc_response(first);
        push_global_json_rpc_response(next);
        let mut cursor = 5;
        assert_ok!(EthBridge::handle_logs(5, 7, &mut cursor, 0));
        assert_eq!(cursor, 8);
        assert_eq!(state.pending_txs().len(), 2);
    });
}

#[test]
fn invalid_deposit_payload_aborts_its_hint_but_incomplete_receipt_evidence_retries() {
    let (mut ext, _) = ExtBuilder::default().build();
    ext.execute_with(|| {
        enable_policy();
        let hash = H256::repeat_byte(9);
        for unsupported_val in [false, true] {
            let mut mined = receipt(hash);
            if unsupported_val {
                mined.logs[0].address = types::H160(EthBridge::val_master_contract_address().0);
            } else {
                mined.logs[0].data.0.pop();
            }
            let expected = if unsupported_val {
                Error::UnsupportedAssetId
            } else {
                Error::EthAbiDecodingError
            };
            assert!(!expected.should_retry());
            assert_eq!(
                EthBridge::parse_incoming_request(mined.clone(), load(hash)),
                Err(expected)
            );
            mined.logs[0].block_hash = None;
            assert_eq!(
                EthBridge::parse_incoming_request(mined, load(hash)),
                Err(Error::JsonDeserializationError)
            );
        }
    });
}

#[test]
fn wallet_batch_credits_each_recipient_once_through_the_scanner_and_native_import() {
    use common::AssetInfoProvider;
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        enable_policy();
        let hash = H256::repeat_byte(66);
        let mut mined = receipt(hash);
        mined.from = types::H160::repeat_byte(42);
        mined.to = Some(types::H160::repeat_byte(99));
        let mut second = mined.logs[0].clone();
        second.log_index = Some(1.into());
        second.data = ethabi::encode(&[
            ethabi::Token::FixedBytes(bob().encode()),
            ethabi::Token::Uint(170.into()),
            ethabi::Token::Address(types::H160(
                crate::RegisteredSidechainToken::<Runtime>::get(0, common::XOR)
                    .unwrap()
                    .0,
            )),
            ethabi::Token::FixedBytes(vec![0; 32]),
        ])
        .into();
        mined.logs.push(second.clone());
        // Duplicate discovery of a log does not create a third import.
        let mut discovery = mined.logs.clone();
        discovery.push(second);
        push_global_json_rpc_response(discovery);
        push_global_json_rpc_response(mined);
        let mut cursor = 5;
        assert_ok!(EthBridge::handle_logs(5, 7, &mut cursor, 0));
        assert_eq!(cursor, 8);
        let bridge = crate::BridgeAccount::<Runtime>::get(0).unwrap();
        let balance = |who: &AccountId| Assets::free_balance(&common::XOR, who).unwrap();
        let before = [balance(&alice()), balance(&bob())];
        let mut calls = captured_deposit_imports(&state);
        assert_eq!(calls.len(), 2);
        // The second event may reach quorum before the first.
        calls.sort_by_key(|call| match call {
            Call::import_incoming_request {
                incoming_request_result: Ok(IncomingRequest::DepositLog(_, pos)),
                ..
            } => core::cmp::Reverse(pos.index),
            _ => panic!("expected indexed deposit"),
        });
        for call in &calls {
            assert_ok!(EthBridge::validate_peer_protocol_call(&bridge, call), true);
            let Call::import_incoming_request {
                load_incoming_request,
                incoming_request_result,
            } = call
            else {
                unreachable!()
            };
            assert_ok!(EthBridge::import_incoming_request(
                RuntimeOrigin::signed(bridge.clone()),
                load_incoming_request.clone(),
                incoming_request_result.clone()
            ));
            assert!(EthBridge::validate_peer_protocol_call(&bridge, call).is_err());
        }
        assert_eq!(balance(&alice()), before[0] + 1);
        assert_eq!(balance(&bob()), before[1] + 17);
    });
}

fn captured_deposit_imports(state: &State) -> Vec<Call<Runtime>> {
    let mut calls = Vec::new();
    for stored in state.pending_txs().into_values() {
        let RuntimeCall::Multisig(bridge_multisig::Call::as_multi { call, .. }) = stored.call
        else {
            panic!("expected bridge multisig")
        };
        let RuntimeCall::EthBridge(call @ Call::import_incoming_request { .. }) =
            RuntimeCall::decode(&mut &call[..]).unwrap()
        else {
            panic!("expected receipt import")
        };
        calls.push(call);
    }
    calls
}

#[test]
fn historical_wallet_deposit_hint_requires_a_unique_paid_first_log_and_a_confirmed_receipt() {
    use common::AssetInfoProvider;
    for (duplicate, wrong_block) in [(false, false), (true, false), (false, true)] {
        let (mut ext, state) = ExtBuilder::default().build();
        ext.execute_with(|| {
            enable_policy();
            let tx = H256::repeat_byte(77);
            let mut mined = receipt(tx);
            mined.from = types::H160::repeat_byte(42);
            mined.to = Some(types::H160::repeat_byte(99));
            let original = EthBridge::parse_incoming_request(mined.clone(), load(tx)).unwrap();
            let bridge = crate::BridgeAccount::<Runtime>::get(0).unwrap();
            assert_ok!(EthBridge::import_incoming_request(
                RuntimeOrigin::signed(bridge.clone()), LoadIncomingRequest::Transaction(load(tx)),
                Ok(original)
            ));
            let original_key = crate::LoadToIncomingRequestHash::<Runtime>::get(0, tx);
            let mut sibling = mined.logs[0].clone();
            if !duplicate {
                sibling.data = ethabi::encode(&[
                    ethabi::Token::FixedBytes(bob().encode()),
                    ethabi::Token::Uint(170.into()),
                    ethabi::Token::Address(types::H160(
                        crate::RegisteredSidechainToken::<Runtime>::get(0, common::XOR).unwrap().0)),
                    ethabi::Token::FixedBytes(vec![0; 32]),
                ]).into();
            }
            sibling.log_index = Some(1.into());
            mined.logs.push(sibling);
            assert_ok!(EthBridge::request_from_sidechain(
                RuntimeOrigin::signed(alice()), tx, IncomingTransactionRequestKind::TransferAt(1).into(), 0
            ));
            let key = crate::requests::deposit_log_key(tx, 1);
            let hint = crate::Requests::<Runtime>::get(0, key).unwrap();
            let balance = |id: &AccountId| Assets::free_balance(&common::XOR, id).unwrap();
            let before = [balance(&alice()), balance(&bob())];
            let header = if wrong_block { types::H256::repeat_byte(111) } else { mined.block_hash.unwrap() };
            push_global_json_rpc_response(mined);
            push_global_json_rpc_response(types::U64::from(5 + crate::CONFIRMATION_INTERVAL));
            push_global_json_rpc_response(serde_json::json!({"hash": header, "number": "0x5"}));
            let result = EthBridge::handle_offchain_request(hint);
            if wrong_block {
                assert_eq!(result.unwrap_err(), Error::JsonDeserializationError);
            } else if duplicate {
                assert_eq!(result.unwrap_err(), Error::CutoverReconciliationRequired);
            } else {
                assert_ok!(result);
            }
            let calls = captured_deposit_imports(&state);
            if duplicate || wrong_block {
                assert!(calls.is_empty());
                assert_eq!(balance(&bob()), before[1]);
            } else {
                assert_eq!(calls.len(), 1);
                let Call::import_incoming_request { load_incoming_request, incoming_request_result } = &calls[0] else { unreachable!() };
                assert!(matches!(load_incoming_request, LoadIncomingRequest::LegacyDepositLog(_, _, witness) if *witness == original_key));
                assert_ok!(EthBridge::import_incoming_request(RuntimeOrigin::signed(bridge.clone()),
                    load_incoming_request.clone(), incoming_request_result.clone()));
                assert!(EthBridge::validate_peer_protocol_call(&bridge, &calls[0]).is_err());
                assert_eq!(balance(&bob()), before[1] + 17);
            }
            assert_eq!(balance(&alice()), before[0]);
            assert_eq!(crate::LoadToIncomingRequestHash::<Runtime>::get(0, tx), original_key);
        });
    }
}

/// The first receipt entry is an unrelated event. The only eligible deposit is at ordinal one.
fn receipt_with_leading_log(tx: H256) -> TransactionReceipt {
    let mut mined = receipt(tx);
    mined.from = types::H160::repeat_byte(42);
    let mut first = mined.logs[0].clone();
    first.log_index = Some(1.into());
    mined.logs[0].topics.clear();
    mined.logs.push(first);
    mined
}

/// Decode what the receipt worker actually submitted to the local transaction pool.
fn scan_deposit_at(
    state: &State,
    mined: &TransactionReceipt,
    ordinal: usize,
) -> Option<Call<Runtime>> {
    let before = state.pool_state.read().transactions.len();
    push_global_json_rpc_response(vec![mined.logs[ordinal].clone()]);
    push_global_json_rpc_response(mined.clone());
    let mut cursor = 5;
    assert_ok!(EthBridge::handle_logs(5, 7, &mut cursor, 0));
    assert_eq!(cursor, 8);
    let pool = state.pool_state.read();
    let bytes = match &pool.transactions[before..] {
        [] => return None,
        [bytes] => bytes,
        _ => panic!("one discovered log submitted multiple transactions"),
    };
    let xt = TestExtrinsic::decode(&mut &bytes[..]).unwrap();
    let RuntimeCall::Multisig(bridge_multisig::Call::as_multi { call, .. }) = xt.function else {
        panic!("expected a bridge multisig proposal");
    };
    let RuntimeCall::EthBridge(call @ Call::import_incoming_request { .. }) =
        RuntimeCall::decode(&mut &call[..]).unwrap()
    else {
        panic!("expected a deposit import");
    };
    Some(call)
}

#[test]
fn singleton_receipt_rejects_indexed_hints_and_preserves_the_raw_payment() {
    use common::AssetInfoProvider;
    use frame_support::traits::UnfilteredDispatchable;

    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        enable_policy();
        let tx = H256::repeat_byte(83);
        let mut mined = receipt_with_leading_log(tx);
        let mut unrelated = mined.logs[0].clone();
        unrelated.log_index = Some(2.into());
        mined.logs.push(unrelated);
        let bridge = EthBridge::bridge_account(0).unwrap();
        let balance = || Assets::free_balance(&common::XOR, &alice()).unwrap();
        let before = balance();
        for (index, expected) in [(2, Error::UnknownEvent), (1, Error::InvalidFunctionInput)] {
            let key = crate::requests::deposit_log_key(tx, index);
            assert_ok!(EthBridge::request_from_sidechain(
                RuntimeOrigin::signed(bob()),
                tx,
                IncomingTransactionRequestKind::TransferAt(index).into(),
                0
            ));
            let hint = crate::Requests::<Runtime>::get(0, key).unwrap();
            push_global_json_rpc_response(mined.clone());
            push_global_json_rpc_response(types::U64::from(5 + CONFIRMATION_INTERVAL));
            push_global_json_rpc_response(
                serde_json::json!({"hash": mined.block_hash.unwrap(), "number": "0x5"}),
            );
            assert!(!expected.should_retry());
            assert_eq!(EthBridge::handle_offchain_request(hint), Err(expected));
            assert!(state.pool_state.read().transactions.is_empty());
            assert!(state.pending_txs().is_empty());
            assert!(!crate::LoadToIncomingRequestHash::<Runtime>::contains_key(
                0, key
            ));
            assert!(!crate::LoadToIncomingRequestHash::<Runtime>::contains_key(
                0, tx
            ));
            assert_eq!(balance(), before);
        }
        let raw = scan_deposit_at(&state, &mined, 1).unwrap();
        assert!(matches!(&raw, Call::import_incoming_request {
            load_incoming_request: LoadIncomingRequest::Transaction(load),
            incoming_request_result: Ok(IncomingRequest::Transfer(_)),
        } if load.hash == tx));
        assert_ok!(EthBridge::validate_peer_protocol_call(&bridge, &raw), true);
        assert_ok!(raw.dispatch_bypass_filter(RuntimeOrigin::signed(bridge)));
        assert_eq!(balance(), before + 1);
        let native = crate::LoadToIncomingRequestHash::<Runtime>::try_get(0, tx).unwrap();
        assert_eq!(
            crate::RequestStatuses::<Runtime>::get(0, native),
            Some(crate::RequestStatus::Done)
        );
        assert!(!crate::DepositFirstLog::<Runtime>::contains_key(0, tx));
        for index in [1, 2] {
            assert!(!crate::LoadToIncomingRequestHash::<Runtime>::contains_key(
                0,
                crate::requests::deposit_log_key(tx, index)
            ));
        }
    });
}

#[test]
fn changed_first_receipt_ordinal_cannot_rebind_a_pending_sibling_import() {
    use common::AssetInfoProvider;
    use frame_support::{assert_noop, traits::UnfilteredDispatchable};

    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        enable_policy();
        let tx = H256::repeat_byte(84);
        let mut mined = receipt_with_leading_log(tx);
        let mut sibling = mined.logs[1].clone();
        sibling.log_index = Some(2.into());
        mined.logs.push(sibling);
        let mut changed = mined.clone();
        changed.logs[0].topics = changed.logs[1].topics.clone();
        let bridge = EthBridge::bridge_account(0).unwrap();
        let origin = || RuntimeOrigin::signed(bridge.clone());
        let balance = || Assets::free_balance(&common::XOR, &alice()).unwrap();
        let before = balance();
        let scoped = crate::requests::deposit_log_key(tx, 2);

        // The payment at ordinal two stays in place when the earlier event changes.
        let stale = scan_deposit_at(&state, &changed, 2).unwrap();
        assert!(matches!(&stale, Call::import_incoming_request {
            incoming_request_result: Ok(IncomingRequest::DepositLog(_, pos)), ..
        } if (pos.first, pos.index) == (0, 2)));
        assert_ok!(
            EthBridge::validate_peer_protocol_call(&bridge, &stale),
            true
        );
        let first = scan_deposit_at(&state, &mined, 1).unwrap();
        assert_ok!(first.dispatch_bypass_filter(origin()));
        let raw_native = crate::LoadToIncomingRequestHash::<Runtime>::try_get(0, tx).unwrap();
        assert_eq!(crate::DepositFirstLog::<Runtime>::get(0, tx), Some(1));
        assert_eq!(balance(), before + 1);

        assert!(scan_deposit_at(&state, &changed, 2).is_none());
        assert_noop!(
            EthBridge::validate_peer_protocol_call(&bridge, &stale),
            Error::IncomingRequestHashMismatch
        );
        assert_noop!(
            stale.dispatch_bypass_filter(origin()),
            Error::IncomingRequestHashMismatch
        );
        assert_eq!(balance(), before + 1);
        assert!(!crate::LoadToIncomingRequestHash::<Runtime>::contains_key(
            0, scoped
        ));
        assert!(!crate::RequestStatuses::<Runtime>::contains_key(0, scoped));

        let canonical = scan_deposit_at(&state, &mined, 2).unwrap();
        let Call::import_incoming_request {
            incoming_request_result: Ok(incoming),
            ..
        } = &canonical
        else {
            panic!("expected the parsed sibling transfer");
        };
        push_global_json_rpc_response(changed);
        let error = incoming.check_existence().unwrap_err();
        assert_eq!(error, Error::JsonDeserializationError);
        assert!(error.should_retry());
        push_global_json_rpc_response(mined.clone());
        assert_eq!(incoming.check_existence(), Ok(true));
        assert_ok!(
            EthBridge::validate_peer_protocol_call(&bridge, &canonical),
            true
        );
        assert_ok!(canonical.dispatch_bypass_filter(origin()));
        let sibling_native =
            crate::LoadToIncomingRequestHash::<Runtime>::try_get(0, scoped).unwrap();
        assert_ne!(raw_native, sibling_native);
        assert_eq!(
            crate::LoadToIncomingRequestHash::<Runtime>::get(0, tx),
            raw_native
        );
        assert_eq!(crate::DepositFirstLog::<Runtime>::get(0, tx), Some(1));
        for key in [raw_native, sibling_native] {
            assert_eq!(
                crate::RequestStatuses::<Runtime>::get(0, key),
                Some(crate::RequestStatus::Done)
            );
        }
        assert_eq!(balance(), before + 2);
        assert!(scan_deposit_at(&state, &mined, 2).is_none());
    });
}
