// SPDX-License-Identifier: BSD-4-Clause

use super::*;
use crate::requests::{encode_outgoing_request_eth_call, IncomingRequestKind};
use crate::tests::mock::*;
use crate::ValMasterDomain;
use ethabi::Token;
use frame_support::assert_ok;
use serde_json::{json, Value};

const HEIGHT: u64 = 101;
const CODE: &[u8] = &[0x60, 0x00];

struct Rotation {
    domain: ValMasterDomain,
    operations: [H256; 2],
    kinds: [IncomingTransactionRequestKind; 2],
    tx: Transaction,
    receipt: TransactionReceipt,
}

fn safe_multisend(calls: [(H160, Vec<u8>); 2]) -> Vec<u8> {
    let mut packed = Vec::new();
    for (to, data) in calls {
        packed.push(0); // MultiSend CALL
        packed.extend_from_slice(to.as_bytes());
        packed.extend_from_slice(&[0; 32]);
        packed.extend(ethabi::encode(&[Token::Uint(data.len().into())]));
        packed.extend(data);
    }
    let mut multisend = hex!("8d80ff0a").to_vec(); // multiSend(bytes)
    multisend.extend(ethabi::encode(&[Token::Bytes(packed)]));
    let mut input = hex!("6a761202").to_vec(); // Safe.execTransaction
    input.extend(ethabi::encode(&[
        Token::Address(types::H160::repeat_byte(0xf0)),
        Token::Uint(0.into()),
        Token::Bytes(multisend),
        Token::Uint(1.into()), // DELEGATECALL to MultiSend
        Token::Uint(0.into()),
        Token::Uint(0.into()),
        Token::Uint(0.into()),
        Token::Address(types::H160::zero()),
        Token::Address(types::H160::zero()),
        Token::Bytes(vec![1; 65]),
    ]));
    input
}

impl Rotation {
    fn new(state: &State) -> Self {
        let domain = ValMasterDomain {
            version: 2,
            chain_id: 1,
            master: crate::val_master::VAL_MASTER_PROXY,
            implementation: H160::repeat_byte(0x16),
            runtime_code_hash: H256(sp_io::hashing::keccak_256(CODE)),
        };
        crate::ValMasterContractAddress::<Runtime>::put(domain.master);
        assert_ok!(EthBridge::set_val_master_domain(
            RuntimeOrigin::root(),
            Some(domain)
        ));
        let candidate = AccountId::new([90; 32]);
        let peer = H160::repeat_byte(90);
        let bridge = H160::repeat_byte(0x33);
        crate::BridgeContractAddress::<Runtime>::insert(0, bridge);
        System::inc_providers(&candidate);
        assert_ok!(EthBridge::add_peer(
            RuntimeOrigin::root(),
            candidate,
            peer,
            0
        ));
        let operations = [false, true].map(|compat| {
            crate::PendingPeerOperation::<Runtime>::get(0, compat)
                .unwrap()
                .0
        });
        for _ in 0..2 {
            crate::tests::approve_next_request(state, 0).expect("native peer leg reaches quorum");
        }
        let selector = *ADD_PEER_BY_PEER_ID.get_or_init(init_add_peer_by_peer_fn);
        let mut calls = operations.map(|operation| {
            let (request, _) = crate::Requests::<Runtime>::get(0, operation)
                .unwrap()
                .into_outgoing()
                .unwrap();
            encode_outgoing_request_eth_call::<Runtime>(selector, &request, operation).unwrap()
        });
        // Valid EVM calls can include trailing calldata after their ABI parameters.
        calls[0].extend([0xba, 0xbc]);
        let [v3_call, val_call] = calls;
        let tx = Transaction {
            hash: types::H256::repeat_byte(0x51),
            from: types::H160::repeat_byte(0x52),
            to: Some(types::H160::repeat_byte(0x53)),
            block_number: Some(HEIGHT.into()),
            block_hash: Some(types::H256::repeat_byte(0x54)),
            transaction_index: Some(4.into()),
            input: types::Bytes(safe_multisend([
                (bridge, v3_call),
                (domain.master, val_call),
            ])),
            ..Default::default()
        };
        let kinds = [
            IncomingTransactionRequestKind::AddPeer,
            IncomingTransactionRequestKind::AddPeerCompat,
        ];
        let first = Log {
            address: types::H160(bridge.0),
            topics: vec![CHANGE_PEERS],
            data: types::Bytes(ethabi::encode(&[
                Token::Address(types::H160(peer.0)),
                Token::Bool(false),
            ])),
            block_number: tx.block_number,
            block_hash: tx.block_hash,
            transaction_hash: Some(tx.hash),
            transaction_index: tx.transaction_index,
            log_index: Some(8.into()),
            removed: Some(false),
            ..Default::default()
        };
        let mut word = [0; 32];
        word[12..].copy_from_slice(peer.as_bytes());
        let second = Log {
            address: types::H160(domain.master.0),
            topics: vec![
                types::H256(sp_io::hashing::keccak_256(
                    b"MasterPeerChange(address,bool,bytes32)",
                )),
                types::H256(word),
            ],
            data: types::Bytes(ethabi::encode(&[
                Token::Bool(false),
                Token::FixedBytes(operations[1].0.to_vec()),
            ])),
            log_index: Some(9.into()),
            ..first.clone()
        };
        let receipt = TransactionReceipt {
            transaction_hash: tx.hash,
            transaction_index: tx.transaction_index.unwrap(),
            from: tx.from,
            to: tx.to,
            block_hash: tx.block_hash,
            block_number: tx.block_number,
            status: Some(1.into()),
            logs: vec![first, second],
            ..Default::default()
        };
        Self {
            domain,
            operations,
            kinds,
            tx,
            receipt,
        }
    }

    fn hint(&self, leg: usize) -> LoadIncomingTransactionRequest<Runtime> {
        let hash = H256(self.tx.hash.0);
        let kind = self.kinds[leg];
        assert_ok!(EthBridge::request_from_sidechain(
            RuntimeOrigin::signed(AccountId::new([42; 32])),
            hash,
            IncomingRequestKind::Transaction(kind),
            0
        ));
        let (load, operation) = EthBridge::peer_change_load(0, hash, kind).unwrap();
        assert_eq!(operation, self.operations[leg]);
        load
    }

    fn corrupt_event(&mut self, leg: usize, fault: Fault) {
        let log = &mut self.receipt.logs[leg];
        match fault {
            Fault::CrossLeg => {
                self.receipt.logs.remove(leg);
            }
            Fault::WrongEmitter => log.address = types::H160::repeat_byte(0xee),
            Fault::WrongTopic => log.topics[0] = types::H256::repeat_byte(0xab),
            Fault::WrongDirection => log.data.0[if leg == 0 { 63 } else { 31 }] = 1,
            Fault::WrongOperation => log.data.0[32..].copy_from_slice(&self.operations[0].0),
            Fault::DuplicateReceipt => {
                let mut repeated = log.clone();
                repeated.log_index = Some(10.into());
                self.receipt.logs.push(repeated);
            }
            Fault::UpgradeInTx | Fault::UpgradeInTxMismatch => {
                self.receipt.logs.push(self.upgrade(true));
            }
            _ => {}
        }
    }

    fn upgrade(&self, same_tx: bool) -> Log {
        Log {
            address: types::H160(self.domain.master.0),
            topics: vec![
                types::H256(sp_io::hashing::keccak_256(b"Upgraded(address)")),
                types::H256::from(types::H160(self.domain.implementation.0)),
            ],
            data: types::Bytes(vec![]),
            log_index: Some(10.into()),
            transaction_hash: Some(if same_tx {
                self.tx.hash
            } else {
                types::H256::repeat_byte(0xdd)
            }),
            transaction_index: if same_tx {
                self.tx.transaction_index
            } else {
                Some(5.into())
            },
            ..self.receipt.logs[1].clone()
        }
    }

    fn queue_confirmation(&self, rpc: &mut RpcScript, fault: Fault) {
        let confirmed = HEIGHT + crate::CONFIRMATION_INTERVAL - u64::from(fault == Fault::Shallow);
        rpc.reply("eth_blockNumber", Value::Null, types::U64::from(confirmed));
        if fault == Fault::Shallow {
            return;
        }
        let tx = match fault {
            Fault::NullTransaction => Value::Null,
            Fault::WrongTransaction => {
                let mut wrong = self.tx.clone();
                wrong.hash = types::H256::repeat_byte(0x91);
                json!(wrong)
            }
            _ => json!(self.tx),
        };
        rpc.reply(
            "eth_getTransactionByBlockHashAndIndex",
            json!([self.tx.block_hash, self.tx.transaction_index]),
            tx,
        );
        if matches!(fault, Fault::WrongTransaction | Fault::NullTransaction) {
            return;
        }
        rpc.reply(
            "eth_chainId",
            json!([]),
            types::U64::from(if fault == Fault::WrongChain { 2 } else { 1 }),
        );
        if fault == Fault::WrongChain {
            return;
        }
        self.queue_header(rpc, fault);
    }

    fn queue_header(&self, rpc: &mut RpcScript, fault: Fault) {
        rpc.reply("eth_getBlockByNumber", json!([types::U64::from(HEIGHT), false]), json!({
            "number": self.tx.block_number,
            "hash": if fault == Fault::Noncanonical { Some(types::H256::repeat_byte(0x99)) } else { self.tx.block_hash },
            "parentHash": types::H256::repeat_byte(0x55)
        }));
    }

    fn queue_evidence(&self, rpc: &mut RpcScript, leg: usize, fault: Fault) {
        self.queue_confirmation(rpc, fault);
        if matches!(
            fault,
            Fault::Shallow
                | Fault::WrongTransaction
                | Fault::NullTransaction
                | Fault::WrongChain
                | Fault::Noncanonical
        ) {
            return;
        }
        let block = self.tx.block_hash.unwrap();
        let canonical = json!({"blockHash":block, "requireCanonical":true});
        let master = types::H160(self.domain.master.0);
        let bridge = types::H160(EthBridge::bridge_contract_address(0).0);
        if leg == 1 {
            if matches!(
                fault,
                Fault::CrossLeg
                    | Fault::WrongEmitter
                    | Fault::WrongTopic
                    | Fault::WrongDirection
                    | Fault::WrongOperation
                    | Fault::DuplicateReceipt
            ) {
                return;
            }
            let changes = match fault {
                Fault::UpgradeBeforeTx => vec![Log {
                    transaction_index: Some(3.into()),
                    log_index: Some(7.into()),
                    ..self.upgrade(false)
                }],
                Fault::UpgradeInTx => vec![self.upgrade(true)],
                Fault::UpgradeAfterTx | Fault::UpgradeSlotMismatch => vec![self.upgrade(false)],
                _ => vec![],
            };
            rpc.reply("eth_getLogs", json!([{"blockHash":block, "address":master, "topics":[types::H256(sp_io::hashing::keccak_256(b"Upgraded(address)"))]}]), changes);
            if fault == Fault::UpgradeInTxMismatch {
                return;
            }
        }
        rpc.reply("eth_chainId", json!([]), types::U64::from(1));
        self.queue_header(rpc, Fault::None);
        let implementation = types::H160(self.domain.implementation.0);
        rpc.reply(
            "eth_getStorageAt",
            json!([
                master,
                "0xe84b754805c0b529c1ebb3b9972b2564544c206b18645a0d8c778fece9059869",
                canonical
            ]),
            types::H256::from(if fault == Fault::UpgradeSlotMismatch {
                types::H160::repeat_byte(0xab)
            } else {
                implementation
            }),
        );
        if matches!(
            fault,
            Fault::UpgradeInTx | Fault::UpgradeAfterTx | Fault::UpgradeSlotMismatch
        ) {
            return;
        }
        rpc.reply(
            "eth_getCode",
            json!([implementation, canonical]),
            types::Bytes(if fault == Fault::WrongCode {
                vec![0x61]
            } else {
                CODE.to_vec()
            }),
        );
        if fault == Fault::WrongCode {
            return;
        }
        let used = json!({"to": if leg == 0 {bridge} else {master}, "data":types::Bytes([hex!("b07c411f").as_slice(), &self.operations[leg].0].concat())});
        let flag = |value| types::Bytes(ethabi::encode(&[Token::Bool(value)]));
        if leg == 0 {
            let mut logs: Vec<_> = self
                .receipt
                .logs
                .iter()
                .filter(|log| log.address == bridge && log.topics.first() == Some(&CHANGE_PEERS))
                .cloned()
                .collect();
            if fault == Fault::OtherTransaction {
                logs[0].transaction_hash = Some(types::H256::repeat_byte(0xdd));
            } else if fault == Fault::DuplicateBlockEntry {
                logs.push(logs[0].clone());
            } else if fault == Fault::AmbiguousBlock {
                logs.push(Log {
                    transaction_hash: Some(types::H256::repeat_byte(0xdd)),
                    transaction_index: Some(7.into()),
                    log_index: Some(11.into()),
                    ..logs[0].clone()
                });
            } else if fault == Fault::MissingBlockEvent {
                logs.clear();
            }
            rpc.reply(
                "eth_getLogs",
                json!([{"blockHash":block,"address":bridge,"topics":[CHANGE_PEERS]}]),
                logs,
            );
            if matches!(
                fault,
                Fault::OtherTransaction
                    | Fault::DuplicateBlockEntry
                    | Fault::AmbiguousBlock
                    | Fault::DuplicateReceipt
                    | Fault::MissingBlockEvent
                    | Fault::CrossLeg
                    | Fault::WrongEmitter
                    | Fault::WrongTopic
                    | Fault::WrongDirection
            ) {
                return;
            }
            rpc.reply(
                "eth_call",
                json!([used, {"blockHash":types::H256::repeat_byte(0x55),"requireCanonical":true}]),
                flag(fault == Fault::AlreadyUsed),
            );
            if fault == Fault::AlreadyUsed {
                return;
            }
        }
        rpc.reply(
            "eth_call",
            json!([used, canonical]),
            flag(fault != Fault::Unused),
        );
    }
}

struct RpcScript {
    start: usize,
    expected: Vec<(String, Value)>,
}

impl RpcScript {
    fn new(state: &State) -> Self {
        assert!(RESPONSES.with(|responses| responses.borrow().is_empty()));
        Self {
            start: state.http_requests().len(),
            expected: Vec::new(),
        }
    }

    fn reply(&mut self, method: &str, params: Value, response: impl serde::Serialize) {
        self.expected.push((method.to_owned(), params));
        push_global_json_rpc_response(response);
    }

    fn verify(self, state: &State) {
        let actual: Vec<_> = state.http_requests()[self.start..]
            .iter()
            .map(|call| {
                (
                    call["method"].as_str().unwrap().to_owned(),
                    call["params"].clone(),
                )
            })
            .collect();
        assert_eq!(actual, self.expected);
        assert!(RESPONSES.with(|responses| responses.borrow().is_empty()));
    }
}

#[derive(Clone, Copy, Eq, PartialEq, Debug)]
enum Fault {
    None,
    Shallow,
    WrongTransaction,
    NullTransaction,
    WrongChain,
    Noncanonical,
    WrongCode,
    AlreadyUsed,
    Unused,
    OtherTransaction,
    AmbiguousBlock,
    DuplicateBlockEntry,
    DuplicateReceipt,
    MissingBlockEvent,
    CrossLeg,
    WrongTopic,
    WrongEmitter,
    WrongDirection,
    WrongOperation,
    UpgradeBeforeTx,
    UpgradeAfterTx,
    UpgradeInTx,
    UpgradeInTxMismatch,
    UpgradeSlotMismatch,
}

#[test]
fn safe_exec_transaction_can_acknowledge_both_governed_peer_legs() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        let f = Rotation::new(&state);
        let scoped_keys = f.kinds.map(|kind| {
            crate::requests::LoadIncomingRequest::<Runtime>::peer_receipt_key(
                H256(f.tx.hash.0),
                kind,
            )
        });
        assert_ok!(EthBridge::request_from_sidechain(
            RuntimeOrigin::signed(AccountId::new([38; 32])),
            scoped_keys[0],
            IncomingRequestKind::Transaction(IncomingTransactionRequestKind::Transfer),
            0
        ));
        let loads = [f.hint(0), f.hint(1)];
        for key in scoped_keys {
            assert!(!crate::LoadToIncomingRequestHash::<Runtime>::contains_key(
                0, key
            ));
            assert_eq!(
                crate::RequestsQueue::<Runtime>::get(0)
                    .iter()
                    .filter(|hash| **hash == key)
                    .count(),
                1
            );
        }
        // A signing pause after execution cannot invalidate a bound historical receipt.
        assert_ok!(EthBridge::set_val_master_domain(
            RuntimeOrigin::root(),
            None
        ));
        let bridge_account = state.networks[&0].config.bridge_account_id.clone();
        let mut settled = Vec::new();
        for (leg, load) in loads.into_iter().enumerate() {
            let mut rpc = RpcScript::new(&state);
            f.queue_evidence(&mut rpc, leg, Fault::None);
            let parsed =
                EthBridge::parse_incoming_request(f.receipt.clone(), load.clone()).unwrap();
            rpc.verify(&state);
            assert_eq!(parsed.author(), &load.author);
            assert_eq!(parsed.timepoint(), load.timepoint);
            assert_eq!(parsed.at_height(), HEIGHT);
            let key = parsed.replay_key();
            assert_ne!(key, load.hash);
            assert_ok!(EthBridge::register_incoming_request(
                RuntimeOrigin::signed(bridge_account.clone()),
                parsed.clone(),
            ));
            let registered = crate::LoadToIncomingRequestHash::<Runtime>::get(0, key);
            assert_eq!(registered, OffchainRequest::incoming(parsed.clone()).hash());
            let mut rpc = RpcScript::new(&state);
            rpc.reply("eth_getTransactionReceipt", json!([f.tx.hash]), &f.receipt);
            f.queue_evidence(&mut rpc, leg, Fault::None);
            assert_ok!(parsed.check_existence(), true);
            rpc.verify(&state);
            assert_ok!(EthBridge::finalize_incoming_request(
                RuntimeOrigin::signed(bridge_account.clone()),
                registered,
                0,
            ));
            assert_eq!(
                crate::RequestStatuses::<Runtime>::get(0, registered),
                Some(crate::requests::RequestStatus::Done)
            );
            settled.push(key);
        }
        assert_ne!(settled[0], settled[1]);
        assert!(!crate::PendingPeer::<Runtime>::contains_key(0));
        assert!(crate::Peers::<Runtime>::get(0).contains(&AccountId::new([90; 32])));
    });
}

#[test]
fn constructor_relay_keeps_both_governed_peer_events_attributable() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        let mut f = Rotation::new(&state);
        f.tx.to = None;
        f.tx.input = types::Bytes(vec![0x60, 0x80, 0x60, 0x40, 0x52]);
        f.receipt.to = None;
        f.receipt.contract_address = Some(types::H160::repeat_byte(0x63));
        for leg in [0, 1] {
            let load = f.hint(leg);
            let mut rpc = RpcScript::new(&state);
            f.queue_evidence(&mut rpc, leg, Fault::None);
            let parsed = EthBridge::parse_incoming_request(f.receipt.clone(), load).unwrap();
            rpc.verify(&state);
            assert_eq!(parsed.hash(), H256(f.tx.hash.0));
        }
    });
}

fn check_evidence(leg: usize, fault: Fault, error: Error<Runtime>, retry: bool) {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        let mut f = Rotation::new(&state);
        let load = f.hint(leg);
        f.corrupt_event(leg, fault);
        let mut rpc = RpcScript::new(&state);
        f.queue_evidence(&mut rpc, leg, fault);
        let actual =
            EthBridge::parse_incoming_request(f.receipt.clone(), load.clone()).unwrap_err();
        assert_eq!(actual, error, "leg {leg}, {fault:?}");
        assert_eq!(actual.should_retry(), retry, "leg {leg}, {fault:?}");
        rpc.verify(&state);
        if !retry {
            let hint = crate::requests::LoadIncomingRequest::<Runtime>::peer_receipt_key(
                load.hash, load.kind,
            );
            let bridge = state.networks[&0].config.bridge_account_id.clone();
            assert_ok!(EthBridge::abort_request(
                RuntimeOrigin::signed(bridge),
                hint,
                actual.into(),
                0
            ));
            assert!(!crate::RequestsQueue::<Runtime>::get(0).contains(&hint));
            assert_eq!(
                crate::PendingPeerOperation::<Runtime>::get(0, leg == 1)
                    .unwrap()
                    .0,
                f.operations[leg]
            );
            assert_eq!(
                crate::RequestStatuses::<Runtime>::get(0, f.operations[leg]),
                Some(crate::requests::RequestStatus::ApprovalsReady)
            );
        }
    });
}

#[test]
fn confirmed_governed_peer_receipt_retires_unattributable_public_hints() {
    type E = Error<Runtime>;
    for leg in [0, 1] {
        for fault in [Fault::WrongEmitter, Fault::WrongTopic, Fault::CrossLeg] {
            check_evidence(leg, fault, E::UnknownEvent, false);
        }
        check_evidence(leg, Fault::Unused, E::InvalidContractInput, false);
        check_evidence(leg, Fault::WrongCode, E::WeakLegacySigningDisabled, false);
    }
    check_evidence(0, Fault::WrongDirection, E::UnknownEvent, false);
    check_evidence(1, Fault::WrongDirection, E::WrongPendingPeer, false);
    check_evidence(1, Fault::WrongOperation, E::UnknownEvent, false);
    check_evidence(1, Fault::DuplicateReceipt, E::InvalidFunctionInput, false);
    for fault in [
        Fault::AlreadyUsed,
        Fault::DuplicateReceipt,
        Fault::AmbiguousBlock,
    ] {
        check_evidence(0, fault, E::InvalidContractInput, false);
    }
}

#[test]
fn incomplete_or_contradictory_governed_peer_evidence_is_retryable() {
    type E = Error<Runtime>;
    for leg in [0, 1] {
        for fault in [Fault::Shallow, Fault::WrongChain, Fault::NullTransaction] {
            check_evidence(leg, fault, E::FinalizedApprovalUnavailable, true);
        }
        for fault in [Fault::WrongTransaction, Fault::Noncanonical] {
            check_evidence(leg, fault, E::JsonDeserializationError, true);
        }
    }
    for fault in [
        Fault::OtherTransaction,
        Fault::MissingBlockEvent,
        Fault::DuplicateBlockEntry,
    ] {
        check_evidence(0, fault, E::JsonDeserializationError, true);
    }
}

#[test]
fn earlier_upgrade_in_confirmed_compat_receipt_block_preserves_attribution() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        let f = Rotation::new(&state);
        let load = f.hint(1);
        let mut rpc = RpcScript::new(&state);
        f.queue_evidence(&mut rpc, 1, Fault::UpgradeBeforeTx);
        let parsed = EthBridge::parse_incoming_request(f.receipt, load.clone()).unwrap();
        assert_eq!(parsed.hash(), load.hash);
        rpc.verify(&state);
    });
}

#[test]
fn confirmed_compat_peer_receipt_with_ambiguous_upgrade_requires_reconciliation() {
    for fault in [Fault::UpgradeAfterTx, Fault::UpgradeInTx] {
        check_evidence(
            1,
            fault,
            Error::<Runtime>::CutoverReconciliationRequired,
            false,
        );
    }
    check_evidence(
        1,
        Fault::UpgradeSlotMismatch,
        Error::<Runtime>::FinalizedApprovalUnavailable,
        true,
    );
    check_evidence(
        1,
        Fault::UpgradeInTxMismatch,
        Error::<Runtime>::JsonDeserializationError,
        true,
    );
}

#[test]
fn governed_peer_evidence_respects_quarantine_after_public_hint_admission() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        let f = Rotation::new(&state);
        for leg in [0, 1] {
            let load = f.hint(leg);
            for key in [
                bridge_types::recovery::hashi_key(0u32, f.operations[leg]).to_vec(),
                bridge_types::recovery::message_key(
                    bridge_types::GenericNetworkId::EVMLegacy(0),
                    load.hash,
                )
                .to_vec(),
                common::recovery::attacker_registry_evm_key(&[90; 20]).to_vec(),
            ] {
                sp_io::storage::set(&key, &[1]);
                assert_eq!(
                    EthBridge::parse_incoming_request(f.receipt.clone(), load.clone()).unwrap_err(),
                    Error::<Runtime>::RecoveryHalted
                );
                sp_io::storage::clear(&key);
            }
        }
        assert!(state.http_requests().is_empty());
    });
}

#[test]
fn a_failed_governed_peer_hint_retries_until_its_transaction_is_canonical_and_confirmed() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        let f = Rotation::new(&state);
        let mut failed = f.receipt.clone();
        failed.status = Some(0.into());
        failed.logs.clear();
        let load = f.hint(0);
        for fault in [
            Fault::Shallow,
            Fault::WrongTransaction,
            Fault::WrongChain,
            Fault::Noncanonical,
            Fault::None,
        ] {
            let mut rpc = RpcScript::new(&state);
            f.queue_confirmation(&mut rpc, fault);
            let error =
                EthBridge::parse_incoming_request(failed.clone(), load.clone()).unwrap_err();
            if fault == Fault::None {
                assert_eq!(error, Error::<Runtime>::EthTransactionIsFailed);
            } else {
                assert!(error.should_retry());
            }
            rpc.verify(&state);
        }
    });
}

#[path = "governed_peer_replay.rs"]
mod replay;
