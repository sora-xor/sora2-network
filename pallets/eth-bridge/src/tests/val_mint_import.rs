// SPDX-License-Identifier: BSD-4-Clause

use super::withdrawal_logs::signed_import;
use crate::offchain::val_mint_receipt::tests::synthetic_mint_evidence;
use crate::requests::{
    AssetKind, IncomingRequest, OffchainRequest, OutgoingTransfer, RequestStatus,
};
use crate::tests::{mock::*, ETH_NETWORK_ID};
use crate::types::{self, Log, Transaction, TransactionReceipt};
use crate::{OutgoingSigningDigests, RequestStatuses, Requests, ValMasterDomain};
use common::{mock::alice, VAL};
use frame_support::assert_ok;
use serde_json::json;
use sp_core::{H160, H256};
use sp_std::collections::btree_set::BTreeSet;

const HEIGHT: u64 = 101;
const CODE: &[u8] = &[0x60, 0x00];

pub(super) fn authorized_mint() -> (H256, ValMasterDomain, Log, Transaction, TransactionReceipt) {
    let net = ETH_NETWORK_ID;
    let domain = ValMasterDomain {
        version: 2,
        chain_id: 1,
        master: crate::val_master::VAL_MASTER_PROXY,
        implementation: H160::repeat_byte(0xa4),
        runtime_code_hash: sp_io::hashing::keccak_256(CODE).into(),
    };
    crate::ValMasterContractAddress::<Runtime>::put(domain.master);
    crate::ValMasterSigningDomain::<Runtime>::put(domain);
    crate::ValMasterEpoch::<Runtime>::put(7);
    crate::ValMasterDomainHistory::<Runtime>::insert(7, domain);
    let token = crate::val_master::VAL_TOKEN;
    crate::RegisteredAsset::<Runtime>::insert(net, VAL, AssetKind::SidechainOwned);
    crate::RegisteredSidechainToken::<Runtime>::insert(net, VAL, token);
    crate::RegisteredSidechainAsset::<Runtime>::insert(net, token, VAL);
    crate::SidechainAssetPrecision::<Runtime>::insert(net, VAL, 18);
    let transfer = OutgoingTransfer::<Runtime> {
        from: alice(),
        to: H160::repeat_byte(0x38),
        asset_id: VAL,
        amount: 42,
        nonce: 17,
        network_id: net,
        timepoint: Default::default(),
    };
    let request = OffchainRequest::from(transfer.clone());
    let hash = request.hash();
    let encoded = transfer.to_current_eth_abi(hash).unwrap();
    Requests::<Runtime>::insert(net, hash, request);
    RequestStatuses::<Runtime>::insert(net, hash, RequestStatus::ApprovalsReady);
    crate::ValMasterRequestEpoch::<Runtime>::insert(hash, 7);
    crate::ValMasterReceiptEpoch::<Runtime>::insert(
        hash,
        (domain.implementation, domain.runtime_code_hash),
        7,
    );
    OutgoingSigningDigests::<Runtime>::insert(
        net,
        hash,
        common::eth::prepare_message(&encoded.raw).serialize(),
    );
    let (log, tx, receipt) = synthetic_mint_evidence(domain.master, &encoded, HEIGHT);
    (hash, domain, log, tx, receipt)
}

pub(super) fn queue_evidence(
    tx: &Transaction,
    receipt: &TransactionReceipt,
    domain: ValMasterDomain,
    code: &[u8],
) {
    queue_implementation(tx, receipt, domain, code);
    push_global_json_rpc_response(types::H256::from_low_u64_be(1));
}

fn queue_implementation(
    tx: &Transaction,
    receipt: &TransactionReceipt,
    domain: ValMasterDomain,
    code: &[u8],
) {
    push_global_json_rpc_response(receipt);
    push_global_json_rpc_response(tx);
    push_global_json_rpc_response(Vec::<Log>::new());
    push_global_json_rpc_response(types::U64::from(1));
    push_global_json_rpc_response(
        json!({"number":receipt.block_number, "hash":receipt.block_hash}),
    );
    let mut word = [0u8; 32];
    word[12..].copy_from_slice(domain.implementation.as_bytes());
    push_global_json_rpc_response(types::H256(word));
    push_global_json_rpc_response(types::Bytes(code.to_vec()));
}

#[test]
fn val_mint_is_imported_and_independently_reobserved_at_its_sidechain_position() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        let (hash, domain, log, tx, receipt) = authorized_mint();
        let net = ETH_NETWORK_ID;
        let mut seen = BTreeSet::new();
        queue_implementation(&tx, &receipt, domain, &[0x00]);
        assert!(EthBridge::import_withdrawal_log(&log, net, HEIGHT..=HEIGHT, &mut seen).is_err());
        assert!(seen.is_empty());
        assert!(state.pending_txs().is_empty());
        queue_evidence(&tx, &receipt, domain, CODE);
        assert_eq!(
            EthBridge::import_withdrawal_log(&log, net, HEIGHT..=HEIGHT, &mut seen).unwrap(),
            Some(HEIGHT)
        );
        assert!(seen.contains(&hash));
        let (_, incoming) = signed_import(state.pending_txs().into_values().next().unwrap().call);
        let IncomingRequest::MarkAsDone(ref mark) = incoming else {
            panic!("expected withdrawal completion")
        };
        assert_eq!(mark.outgoing_request_hash, hash);
        assert_eq!(
            mark.timepoint,
            bridge_multisig::Pallet::<Runtime>::sidechain_timepoint(HEIGHT, 1)
        );
        let mut wrong_identity = mark.clone();
        wrong_identity.initial_request_hash = H256::repeat_byte(0x7c);
        assert!(IncomingRequest::MarkAsDone(wrong_identity)
            .check_existence()
            .unwrap_err()
            .should_retry());
        let confirmations = types::U64::from(HEIGHT + crate::CONFIRMATION_INTERVAL);
        push_global_json_rpc_response(confirmations);
        push_global_json_rpc_response(Vec::<Log>::new());
        assert!(incoming.check_existence().unwrap_err().should_retry());
        push_global_json_rpc_response(confirmations);
        push_global_json_rpc_response(vec![log.clone()]);
        queue_evidence(&tx, &receipt, domain, CODE);
        assert_ok!(incoming.check_existence(), true);
        let rpc = state.http_requests();
        let block = receipt.block_hash.unwrap();
        let used: Vec<_> = rpc.iter().filter(|r| r["method"] == "eth_call").collect();
        assert_eq!(used.len(), 2);
        let used_calldata = format!("0xb07c411f{hash:x}");
        for r in used {
            assert_eq!(r["params"][0]["to"], json!(types::H160(domain.master.0)));
            assert_eq!(r["params"][0]["data"], used_calldata);
            assert_eq!(
                r["params"][1],
                json!({"blockHash":block,"requireCanonical":true})
            );
        }
        let upgrades: Vec<_> = rpc
            .iter()
            .filter(|r| r["method"] == "eth_getLogs" && r["params"][0].get("blockHash").is_some())
            .collect();
        assert_eq!(upgrades.len(), 3);
        for upgrade in upgrades {
            assert_eq!(
                upgrade["params"],
                json!([{
                    "blockHash": block,
                    "address": types::H160(domain.master.0),
                    "topics": ["0xbc7cd75a20ee27fd9adebab32041f755214dbc6bffa90cc0225b39da2e5c2d3b"]
                }])
            );
        }
        for request in rpc
            .iter()
            .filter(|r| r["method"] == "eth_getTransactionByBlockHashAndIndex")
        {
            assert_eq!(request["params"], json!([block, receipt.transaction_index]));
        }
        for request in rpc
            .iter()
            .filter(|r| r["method"] == "eth_getStorageAt" || r["method"] == "eth_getCode")
        {
            assert_eq!(
                request["params"].as_array().unwrap().last().unwrap(),
                &json!({"blockHash": block, "requireCanonical":true})
            );
        }
    });
}

#[test]
fn safe_mint_and_direct_mint_with_trailing_calldata_import_and_reobserve_from_events() {
    use ethabi::Token;
    for safe in [true, false] {
        let (mut ext, state) = ExtBuilder::default().build();
        ext.execute_with(|| {
            let (hash, domain, log, mut tx, mut receipt) = authorized_mint();
            if safe {
                let mut input = hex_literal::hex!("6a761202").to_vec(); // Safe.execTransaction
                input.extend(ethabi::encode(&[
                    Token::Address(types::H160(domain.master.0)),
                    Token::Uint(0.into()),
                    Token::Bytes(tx.input.0.clone()),
                    Token::Uint(0.into()),
                    Token::Uint(0.into()),
                    Token::Uint(0.into()),
                    Token::Uint(0.into()),
                    Token::Address(types::H160::zero()),
                    Token::Address(types::H160::zero()),
                    Token::Bytes(vec![0x77; 65]),
                ]));
                tx.input.0 = input;
                tx.to = Some(types::H160::repeat_byte(0x58));
                tx.value = 1.into();
                receipt.to = tx.to;
            } else {
                // A Solidity ABI decoder accepts trailing data on this call.
                tx.input.0.extend_from_slice(&[0xe1, 0xc8]);
            }
            // The historical digest still binds the executed amount after reconfiguration.
            crate::SidechainAssetPrecision::<Runtime>::insert(ETH_NETWORK_ID, VAL, 5);
            queue_evidence(&tx, &receipt, domain, CODE);
            let mut seen = BTreeSet::new();
            assert_ok!(
                EthBridge::import_withdrawal_log(&log, ETH_NETWORK_ID, HEIGHT..=HEIGHT, &mut seen),
                Some(HEIGHT)
            );
            assert!(seen.contains(&hash));
            let (_, incoming) =
                signed_import(state.pending_txs().into_values().next().unwrap().call);
            push_global_json_rpc_response(types::U64::from(HEIGHT + crate::CONFIRMATION_INTERVAL));
            push_global_json_rpc_response(vec![log.clone()]);
            queue_implementation(&tx, &receipt, domain, CODE);
            push_global_json_rpc_response(types::H256::zero());
            assert!(incoming.check_existence().unwrap_err().should_retry());

            push_global_json_rpc_response(types::U64::from(HEIGHT + crate::CONFIRMATION_INTERVAL));
            push_global_json_rpc_response(vec![log]);
            queue_evidence(&tx, &receipt, domain, CODE);
            assert_ok!(incoming.check_existence(), true);
        });
    }
}

#[test]
fn used_and_withdrawal_cannot_acknowledge_a_missing_unrelated_or_wrong_mint_effect() {
    for mutation in 0..7 {
        let (mut ext, state) = ExtBuilder::default().build();
        ext.execute_with(|| {
            let (hash, domain, log, mut tx, mut receipt) = authorized_mint();
            tx.to = Some(types::H160::repeat_byte(0x58));
            tx.input.0 = vec![0x99, 0x22, 0xaa, 0x11];
            receipt.to = tx.to;
            match mutation {
                0 => {
                    receipt.logs.remove(0);
                }
                1 => receipt.logs[0].address.0[0] ^= 1,
                2 => receipt.logs[0].topics[1] = types::H256::from(types::H160(domain.master.0)),
                3 => receipt.logs[0].topics[2].0[31] ^= 1,
                4 => receipt.logs[0].data.0[31] ^= 1,
                5 => {
                    // Another mint in the same wallet batch already consumed this effect.
                    let mut effect = receipt.logs[0].clone();
                    effect.log_index = Some(1.into());
                    receipt.logs[0] = log.clone();
                    receipt.logs[0].log_index = Some(2.into());
                    receipt.logs[0].data.0[0] ^= 1;
                    receipt.logs.insert(0, effect);
                }
                _ => OutgoingSigningDigests::<Runtime>::insert(ETH_NETWORK_ID, hash, [0; 32]),
            }
            let mut seen = BTreeSet::new();
            queue_evidence(&tx, &receipt, domain, CODE);
            assert!(
                matches!(
                    EthBridge::observe_withdrawal_log(
                        &log,
                        ETH_NETWORK_ID,
                        HEIGHT..=HEIGHT,
                        &mut seen
                    ),
                    Ok(super::WithdrawalImport::Deferred)
                ),
                "case {mutation}"
            );
            assert!(seen.is_empty());
            assert!(state.pending_txs().is_empty());
        });
    }
}

#[test]
fn upgrade_logs_for_the_mint_transaction_must_match_its_receipt() {
    for in_receipt in [true, false] {
        let (mut ext, state) = ExtBuilder::default().build();
        ext.execute_with(|| {
            let (_, domain, log, tx, mut receipt) = authorized_mint();
            let mut change = log.clone();
            change.data.0.clear();
            change.topics = vec![
                types::H256(sp_io::hashing::keccak_256(b"Upgraded(address)")),
                types::H256::from(types::H160(domain.implementation.0)),
            ];
            change.log_index = Some(4.into());
            if in_receipt {
                receipt.logs.push(change.clone());
            }
            push_global_json_rpc_response(&receipt);
            push_global_json_rpc_response(&tx);
            let changes: Vec<_> = (!in_receipt).then_some(change).into_iter().collect();
            push_global_json_rpc_response(changes);
            let mut seen = BTreeSet::new();
            assert!(matches!(
                EthBridge::observe_withdrawal_log(&log, ETH_NETWORK_ID, HEIGHT..=HEIGHT, &mut seen),
                Err(crate::Error::<Runtime>::JsonDeserializationError)
            ));
            assert!(seen.is_empty());
            assert!(state.pending_txs().is_empty());
            assert_eq!(state.http_requests().len(), 3);
        });
    }
}

#[test]
fn earlier_authorized_mint_is_observed_while_signing_is_paused_or_replaced() {
    for replace in [false, true] {
        let (mut ext, state) = ExtBuilder::default().build();
        ext.execute_with(|| {
            let net = ETH_NETWORK_ID;
            let (hash, original, log, tx, receipt) = authorized_mint();
            let next = ValMasterDomain {
                implementation: H160::repeat_byte(0x96),
                runtime_code_hash: sp_io::hashing::keccak_256(&[0x60, 0x01]).into(),
                ..original
            };
            let configured = replace.then_some(next);
            assert_ok!(EthBridge::set_val_master_domain(
                RuntimeOrigin::root(),
                configured
            ));
            if replace {
                assert_eq!(crate::ValMasterEpoch::<Runtime>::get(), 8);
                crate::ValMasterRequestEpoch::<Runtime>::insert(hash, 8);
                crate::ValMasterReceiptEpoch::<Runtime>::insert(
                    hash,
                    (next.implementation, next.runtime_code_hash),
                    8,
                );
            }
            let mut seen = BTreeSet::new();
            queue_evidence(&tx, &receipt, original, CODE);
            assert_eq!(
                EthBridge::import_withdrawal_log(&log, net, HEIGHT..=HEIGHT, &mut seen).unwrap(),
                Some(HEIGHT)
            );
            let (_, incoming) =
                signed_import(state.pending_txs().into_values().next().unwrap().call);
            push_global_json_rpc_response(types::U64::from(HEIGHT + crate::CONFIRMATION_INTERVAL));
            push_global_json_rpc_response(vec![log]);
            queue_evidence(&tx, &receipt, original, CODE);
            assert_ok!(incoming.check_existence(), true);
            assert_eq!(crate::ValMasterSigningDomain::<Runtime>::get(), configured);
        });
    }
}

#[test]
fn paid_event_under_a_domain_authorized_only_for_another_request_is_deferred() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        let net = ETH_NETWORK_ID;
        let (hash, original, log, tx, receipt) = authorized_mint();
        let next = ValMasterDomain {
            implementation: H160::repeat_byte(0x99),
            ..original
        };
        assert_ok!(EthBridge::set_val_master_domain(
            RuntimeOrigin::root(),
            Some(next)
        ));
        let other = H256::repeat_byte(0x97);
        assert_ne!(other, hash);
        crate::ValMasterReceiptEpoch::<Runtime>::insert(
            other,
            (next.implementation, next.runtime_code_hash),
            8,
        );
        let mut seen = BTreeSet::new();
        queue_implementation(&tx, &receipt, next, CODE);
        assert!(matches!(
            EthBridge::observe_withdrawal_log(&log, net, HEIGHT..=HEIGHT, &mut seen),
            Ok(super::WithdrawalImport::Deferred)
        ));
        assert!(seen.is_empty());
        assert!(state.pending_txs().is_empty());
    });
}

#[test]
fn v3_live_query_never_imports_a_master_mint_from_an_out_of_filter_response() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        let (_, _, log, _, _) = authorized_mint();
        push_global_json_rpc_response(vec![log]);
        let mut cursor = HEIGHT;
        assert_ok!(EthBridge::handle_logs(
            HEIGHT,
            HEIGHT,
            &mut cursor,
            ETH_NETWORK_ID
        ));
        assert_eq!(cursor, HEIGHT + 1);
        assert!(state.pending_txs().is_empty());
        let requests = state.http_requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0]["params"][0]["address"],
            json!(types::H160(
                EthBridge::bridge_contract_address(ETH_NETWORK_ID).0
            ))
        );
    });
}
