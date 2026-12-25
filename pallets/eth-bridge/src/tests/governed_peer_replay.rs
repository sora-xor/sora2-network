// SPDX-License-Identifier: BSD-4-Clause

use super::*;
use crate::requests::{LoadIncomingRequest, RequestStatus};
use frame_support::assert_noop;

#[test]
fn a_pending_raw_registration_keeps_its_replay_key_and_canonical_load() {
    for leg in [0, 1] {
        let (mut ext, state) = ExtBuilder::default().build();
        ext.execute_with(|| {
            let f = Rotation::new(&state);
            let tx = H256(f.tx.hash.0);
            let kind = f.kinds[leg];
            let bridge = state.networks[&0].config.bridge_account_id.clone();
            let original = LoadIncomingTransactionRequest::<Runtime>::new(
                AccountId::new([37; 32]),
                tx,
                bridge_multisig::Pallet::<Runtime>::thischain_timepoint(),
                kind,
                0,
            );
            let raw = LoadIncomingRequest::PeerChange(original.clone(), f.operations[leg]);
            crate::Requests::<Runtime>::insert(0, tx, OffchainRequest::LoadIncoming(raw.clone()));
            crate::RequestStatuses::<Runtime>::insert(0, tx, RequestStatus::Pending);
            crate::RequestsQueue::<Runtime>::mutate(0, |queue| queue.push(tx));
            assert_ok!(raw.validate());
            let mut rpc = RpcScript::new(&state);
            f.queue_evidence(&mut rpc, leg, Fault::None);
            let incoming =
                EthBridge::parse_incoming_request(f.receipt.clone(), original.clone()).unwrap();
            rpc.verify(&state);
            let id = OffchainRequest::incoming(incoming.clone()).hash();
            assert_ok!(EthBridge::register_incoming_request(
                RuntimeOrigin::signed(bridge.clone()),
                incoming.clone()
            ));
            assert_eq!(crate::LoadToIncomingRequestHash::<Runtime>::get(0, tx), id);
            assert_eq!(
                crate::RequestStatuses::<Runtime>::get(0, id),
                Some(RequestStatus::Pending)
            );

            System::set_block_number(System::block_number() + 1);
            let later = LoadIncomingTransactionRequest::<Runtime>::new(
                AccountId::new([42; 32]),
                tx,
                bridge_multisig::Pallet::<Runtime>::thischain_timepoint(),
                kind,
                0,
            );
            assert_ne!(later.timepoint, original.timepoint);
            assert_noop!(
                EthBridge::request_from_sidechain(
                    RuntimeOrigin::signed(later.author.clone()),
                    tx,
                    IncomingRequestKind::Transaction(kind),
                    0
                ),
                Error::<Runtime>::RequestIsAlreadyRegistered
            );

            // Mixed-version storage can contain both encodings. Only the
            // registered raw load supplies the author and native timepoint.
            let scoped = LoadIncomingRequest::GovernedPeerChange(later, f.operations[leg]);
            let key = scoped.hash();
            crate::Requests::<Runtime>::insert(0, key, OffchainRequest::LoadIncoming(scoped));
            assert_eq!(
                EthBridge::peer_change_load(0, tx, kind),
                Some((original, f.operations[leg]))
            );
            assert_eq!(incoming.replay_key(), tx);
            let mut rpc = RpcScript::new(&state);
            rpc.reply("eth_getTransactionReceipt", json!([f.tx.hash]), &f.receipt);
            f.queue_evidence(&mut rpc, leg, Fault::None);
            assert_ok!(incoming.check_existence(), true);
            rpc.verify(&state);
            assert_ok!(EthBridge::finalize_incoming_request(
                RuntimeOrigin::signed(bridge),
                id,
                0
            ));
            assert_eq!(
                crate::RequestStatuses::<Runtime>::get(0, id),
                Some(RequestStatus::Done)
            );
            assert!(!crate::LoadToIncomingRequestHash::<Runtime>::contains_key(
                0, key
            ));

            let other = 1 - leg;
            let load = f.hint(other);
            let mut rpc = RpcScript::new(&state);
            f.queue_evidence(&mut rpc, other, Fault::None);
            let sibling = EthBridge::parse_incoming_request(f.receipt.clone(), load).unwrap();
            rpc.verify(&state);
            assert_eq!(
                sibling.replay_key(),
                LoadIncomingRequest::<Runtime>::peer_receipt_key(tx, f.kinds[other])
            );
            assert_ok!(EthBridge::register_incoming_request(
                RuntimeOrigin::signed(state.networks[&0].config.bridge_account_id.clone()),
                sibling
            ));
            assert_eq!(crate::LoadToIncomingRequestHash::<Runtime>::get(0, tx), id);
        });
    }
}

#[test]
fn a_failed_unconsumed_public_hint_yields_only_its_own_scoped_slot() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        let f = Rotation::new(&state);
        let tx = H256(f.tx.hash.0);
        let key = LoadIncomingRequest::<Runtime>::peer_receipt_key(tx, f.kinds[0]);
        let previous_author = AccountId::new([38; 32]);
        let hint = LoadIncomingTransactionRequest::<Runtime>::new(
            previous_author.clone(),
            key,
            bridge_multisig::Pallet::<Runtime>::thischain_timepoint(),
            IncomingTransactionRequestKind::Transfer,
            0,
        );
        crate::Requests::<Runtime>::insert(
            0,
            key,
            OffchainRequest::LoadIncoming(LoadIncomingRequest::Transaction(hint)),
        );
        crate::RequestStatuses::<Runtime>::insert(
            0,
            key,
            RequestStatus::Failed(Error::<Runtime>::UnknownEvent.into()),
        );
        EthBridge::record_account_request(&previous_author, 0, key);

        let new = f.hint(0);
        assert_eq!(
            crate::Requests::<Runtime>::get(0, key),
            Some(OffchainRequest::LoadIncoming(
                LoadIncomingRequest::GovernedPeerChange(new.clone(), f.operations[0])
            ))
        );
        assert!(!crate::AccountRequests::<Runtime>::get(previous_author).contains(&(0, key)));
        assert!(crate::AccountRequests::<Runtime>::get(new.author).contains(&(0, key)));
        assert_eq!(
            crate::RequestStatuses::<Runtime>::get(0, key),
            Some(RequestStatus::Pending)
        );
        assert_eq!(
            crate::RequestsQueue::<Runtime>::get(0)
                .iter()
                .filter(|row| **row == key)
                .count(),
            1
        );
        assert!(!crate::LoadToIncomingRequestHash::<Runtime>::contains_key(
            0, key
        ));
        assert!(!crate::Requests::<Runtime>::contains_key(0, tx));
    });
}

#[test]
fn raw_and_scoped_holds_apply_to_peer_admission_observation_and_finalization() {
    for leg in [0, 1] {
        for (hashi_hold, scoped_hold) in
            [(true, false), (false, false), (true, true), (false, true)]
        {
            let (mut ext, state) = ExtBuilder::default().build();
            ext.execute_with(|| {
                let f = Rotation::new(&state);
                let tx = H256(f.tx.hash.0);
                let bridge = state.networks[&0].config.bridge_account_id.clone();
                let held = if scoped_hold {
                    LoadIncomingRequest::<Runtime>::peer_receipt_key(tx, f.kinds[leg])
                } else {
                    tx
                };
                let marker = if hashi_hold {
                    bridge_types::recovery::hashi_key(0u32, held)
                } else {
                    bridge_types::recovery::message_key(
                        bridge_types::GenericNetworkId::EVMLegacy(0),
                        held,
                    )
                };
                sp_io::storage::set(&marker, &[1]);
                assert_noop!(
                    EthBridge::request_from_sidechain(
                        RuntimeOrigin::signed(AccountId::new([42; 32])),
                        tx,
                        IncomingRequestKind::Transaction(f.kinds[leg]),
                        0
                    ),
                    Error::<Runtime>::RecoveryHalted
                );
                sp_io::storage::clear(&marker);
                let load = f.hint(leg);
                let scoped =
                    LoadIncomingRequest::GovernedPeerChange(load.clone(), f.operations[leg]);
                let mut rpc = RpcScript::new(&state);
                f.queue_evidence(&mut rpc, leg, Fault::None);
                let incoming =
                    EthBridge::parse_incoming_request(f.receipt.clone(), load.clone()).unwrap();
                rpc.verify(&state);
                sp_io::storage::set(&marker, &[1]);
                let observations = state.http_requests().len();
                assert_eq!(
                    crate::recovery::ensure_request_active::<Runtime>(
                        &OffchainRequest::LoadIncoming(scoped.clone())
                    ),
                    Err(Error::<Runtime>::RecoveryHalted)
                );
                assert_eq!(
                    EthBridge::parse_incoming_request(f.receipt.clone(), load),
                    Err(Error::<Runtime>::RecoveryHalted)
                );
                assert_eq!(state.http_requests().len(), observations);
                assert_noop!(
                    EthBridge::register_incoming_request(
                        RuntimeOrigin::signed(bridge.clone()),
                        incoming.clone()
                    ),
                    Error::<Runtime>::RecoveryHalted
                );
                sp_io::storage::clear(&marker);
                assert_ok!(EthBridge::register_incoming_request(
                    RuntimeOrigin::signed(bridge.clone()),
                    incoming.clone()
                ));
                let id = crate::LoadToIncomingRequestHash::<Runtime>::get(0, scoped.hash());
                sp_io::storage::set(&marker, &[1]);
                assert_eq!(
                    incoming.check_existence(),
                    Err(Error::<Runtime>::RecoveryHalted)
                );
                assert_eq!(state.http_requests().len(), observations);
                assert_noop!(
                    EthBridge::validate_peer_protocol_call(
                        &bridge,
                        &crate::Call::finalize_incoming_request {
                            hash: id,
                            network_id: 0
                        }
                    ),
                    Error::<Runtime>::RecoveryHalted
                );
                assert_noop!(
                    EthBridge::finalize_incoming_request(RuntimeOrigin::signed(bridge), id, 0),
                    Error::<Runtime>::RecoveryHalted
                );
                assert_eq!(
                    crate::RequestStatuses::<Runtime>::get(0, id),
                    Some(RequestStatus::Pending)
                );
            });
        }
    }
}

#[test]
fn a_failed_raw_sidechain_load_preserves_its_leg_without_consuming_the_other_leg() {
    for authenticated in [true, false] {
        let (mut ext, state) = ExtBuilder::default().build();
        ext.execute_with(|| {
            let f = Rotation::new(&state);
            let tx = H256(f.tx.hash.0);
            let timepoint = if authenticated {
                bridge_multisig::Pallet::<Runtime>::sidechain_timepoint(HEIGHT, 4)
            } else {
                bridge_multisig::Pallet::<Runtime>::thischain_timepoint()
            };
            let load = LoadIncomingTransactionRequest::<Runtime>::new(
                AccountId::new([37; 32]),
                tx,
                timepoint,
                f.kinds[0],
                0,
            );
            crate::Requests::<Runtime>::insert(
                0,
                tx,
                OffchainRequest::LoadIncoming(LoadIncomingRequest::PeerChange(
                    load,
                    f.operations[0],
                )),
            );
            crate::RequestStatuses::<Runtime>::insert(
                0,
                tx,
                RequestStatus::Failed(Error::<Runtime>::UnknownEvent.into()),
            );
            assert!(!crate::LoadToIncomingRequestHash::<Runtime>::contains_key(
                0, tx
            ));
            if authenticated {
                assert!(EthBridge::peer_change_load(0, tx, f.kinds[0]).is_none());
                assert_noop!(
                    EthBridge::request_from_sidechain(
                        RuntimeOrigin::signed(AccountId::new([42; 32])),
                        tx,
                        IncomingRequestKind::Transaction(f.kinds[0]),
                        0,
                    ),
                    Error::<Runtime>::RequestIsAlreadyRegistered
                );
            } else {
                f.hint(0);
            }
            f.hint(1);
        });
    }
}

#[test]
fn a_failed_first_deposit_preserves_registered_and_fresh_scoped_peer_legs() {
    use crate::requests::DepositPosition;
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        let mut f = Rotation::new(&state);
        let user = common::mock::alice();
        let token = crate::RegisteredSidechainToken::<Runtime>::get(0, common::VAL).unwrap();
        for (index, amount) in [(10u64, common::balance!(34000000)), (11, 1)] {
            f.receipt.logs.push(Log {
                topics: vec![types::H256(crate::DEPOSIT_TOPIC.0)],
                data: ethabi::encode(&[
                    Token::FixedBytes(user.encode()),
                    Token::Uint(amount.into()),
                    Token::Address(types::H160(token.0)),
                    Token::FixedBytes(vec![0; 32]),
                ])
                .into(),
                log_index: Some(index.into()),
                ..f.receipt.logs[0].clone()
            });
        }
        let tx = H256(f.tx.hash.0);
        let bridge = state.networks[&0].config.bridge_account_id.clone();
        let load = f.hint(0);
        let mut rpc = RpcScript::new(&state);
        f.queue_evidence(&mut rpc, 0, Fault::None);
        let v3 = EthBridge::parse_incoming_request(f.receipt.clone(), load).unwrap();
        rpc.verify(&state);
        let scoped = v3.replay_key();
        assert_ok!(EthBridge::register_incoming_request(
            RuntimeOrigin::signed(bridge.clone()),
            v3.clone()
        ));
        let v3_id = crate::LoadToIncomingRequestHash::<Runtime>::get(0, scoped);

        // The first deposit in the same wallet receipt exceeds the bridge's balance.
        let first = EthBridge::deposit_receipt(f.receipt.clone(), 0, tx)
            .unwrap()
            .position::<Runtime>(2)
            .unwrap();
        assert_eq!(first, DepositPosition { first: 2, index: 2 });
        let load = LoadIncomingTransactionRequest::new(
            user,
            tx,
            bridge_multisig::Pallet::<Runtime>::sidechain_timepoint(HEIGHT, 4),
            IncomingTransactionRequestKind::Transfer,
            0,
        );
        let IncomingRequest::Transfer(transfer) = EthBridge::parse_attributed_transfer(
            f.receipt.clone(),
            load.clone(),
            Some(&f.receipt.logs[2]),
        )
        .unwrap() else {
            panic!("expected transfer")
        };
        assert_ok!(transfer.validate());
        let failure = transfer.prepare().unwrap_err();
        let deposit = IncomingRequest::DepositLog(transfer, first);
        let failed_id = OffchainRequest::incoming(deposit.clone()).hash();
        let deposit_load = LoadIncomingRequest::DepositLog(load.clone(), first);
        assert_ok!(EthBridge::import_incoming_request(
            RuntimeOrigin::signed(bridge.clone()),
            deposit_load.clone(),
            Ok(deposit.clone())
        ));
        assert_eq!(
            crate::LoadToIncomingRequestHash::<Runtime>::get(0, tx),
            failed_id
        );
        assert_eq!(
            crate::DepositFirstLog::<Runtime>::get(0, tx),
            Some(first.first)
        );
        for key in [tx, failed_id] {
            assert_eq!(
                crate::RequestStatuses::<Runtime>::get(0, key),
                Some(RequestStatus::Failed(failure))
            );
        }
        assert!(!crate::Requests::<Runtime>::contains_key(0, failed_id));
        assert_noop!(
            EthBridge::import_incoming_request(
                RuntimeOrigin::signed(bridge.clone()),
                deposit_load.clone(),
                Ok(deposit)
            ),
            Error::<Runtime>::RequestIsAlreadyRegistered
        );

        // Inconsistent retained evidence must never open either peer leg.
        let held = || {
            f.kinds
                .into_iter()
                .all(|kind| EthBridge::consumed_raw_peer_leg(0, tx, kind))
        };
        for malformed in [
            LoadIncomingRequest::DepositLog(load.clone(), DepositPosition { first: 1, index: 2 }),
            LoadIncomingRequest::DepositLog(
                LoadIncomingTransactionRequest {
                    network_id: 1,
                    ..load.clone()
                },
                first,
            ),
            LoadIncomingRequest::DepositLog(
                LoadIncomingTransactionRequest {
                    hash: H256::zero(),
                    ..load.clone()
                },
                first,
            ),
            LoadIncomingRequest::DepositLog(
                LoadIncomingTransactionRequest {
                    kind: f.kinds[0],
                    ..load.clone()
                },
                first,
            ),
            LoadIncomingRequest::DepositLog(
                LoadIncomingTransactionRequest {
                    timepoint: bridge_multisig::Pallet::<Runtime>::thischain_timepoint(),
                    ..load.clone()
                },
                first,
            ),
            LoadIncomingRequest::LegacyDepositLog(load, first, failed_id),
        ] {
            crate::Requests::<Runtime>::insert(0, tx, OffchainRequest::LoadIncoming(malformed));
            assert!(held());
        }
        crate::Requests::<Runtime>::insert(0, tx, OffchainRequest::LoadIncoming(deposit_load));
        crate::DepositFirstLog::<Runtime>::remove(0, tx);
        assert!(held());
        crate::DepositFirstLog::<Runtime>::insert(0, tx, 3);
        assert!(held());
        crate::DepositFirstLog::<Runtime>::insert(0, tx, first.first);
        crate::RequestStatuses::<Runtime>::remove(0, failed_id);
        assert!(held());
        crate::RequestStatuses::<Runtime>::insert(0, failed_id, RequestStatus::Pending);
        assert!(held());
        crate::RequestStatuses::<Runtime>::insert(0, failed_id, RequestStatus::Failed(failure));

        crate::RequestStatuses::<Runtime>::insert(
            0,
            tx,
            RequestStatus::Failed(Error::<Runtime>::WrongPendingPeer.into()),
        );
        assert!(held());
        crate::RequestStatuses::<Runtime>::insert(0, tx, RequestStatus::Failed(failure));
        let incoming_key = crate::Requests::<Runtime>::hashed_key_for(0, failed_id);
        sp_io::storage::set(&incoming_key, &[0xff]);
        assert!(held());
        sp_io::storage::clear(&incoming_key);
        // Historical IncomingRequests used the same map key hashers as Requests.
        let mut pre_index_key = crate::Requests::<Runtime>::hashed_key_for(0, tx);
        pre_index_key[16..32].copy_from_slice(&sp_io::hashing::twox_128(b"IncomingRequests"));
        sp_io::storage::set(&pre_index_key, b"old incoming row");
        assert!(held());
        sp_io::storage::clear(&pre_index_key);

        let fresh = f.hint(1);
        let mut rpc = RpcScript::new(&state);
        f.queue_evidence(&mut rpc, 1, Fault::None);
        let val = EthBridge::parse_incoming_request(f.receipt.clone(), fresh.clone()).unwrap();
        rpc.verify(&state);
        for (name, call) in [
            (
                "register",
                crate::Call::register_incoming_request {
                    incoming_request: val.clone(),
                },
            ),
            (
                "import",
                crate::Call::import_incoming_request {
                    load_incoming_request: LoadIncomingRequest::GovernedPeerChange(
                        fresh,
                        f.operations[1],
                    ),
                    incoming_request_result: Ok(val.clone()),
                },
            ),
        ] {
            frame_support::__private::log::trace!("begin failed-deposit {name} admission");
            assert_ok!(EthBridge::validate_peer_protocol_call(&bridge, &call), true);
            frame_support::__private::log::trace!("end failed-deposit {name} admission");
        }
        assert_ok!(EthBridge::register_incoming_request(
            RuntimeOrigin::signed(bridge.clone()),
            val.clone()
        ));
        for (leg, incoming) in [v3, val].into_iter().enumerate() {
            let key = LoadIncomingRequest::<Runtime>::peer_receipt_key(tx, f.kinds[leg]);
            assert_eq!(incoming.replay_key(), key);
            let id = crate::LoadToIncomingRequestHash::<Runtime>::get(0, key);
            assert_eq!(id, OffchainRequest::incoming(incoming.clone()).hash());
            if leg == 0 {
                assert_eq!(id, v3_id);
            }
            let mut rpc = RpcScript::new(&state);
            rpc.reply("eth_getTransactionReceipt", json!([f.tx.hash]), &f.receipt);
            f.queue_evidence(&mut rpc, leg, Fault::None);
            assert_ok!(incoming.check_existence(), true);
            rpc.verify(&state);
            assert_ok!(
                EthBridge::validate_peer_protocol_call(
                    &bridge,
                    &crate::Call::finalize_incoming_request {
                        hash: id,
                        network_id: 0
                    }
                ),
                true
            );
            assert_ok!(EthBridge::finalize_incoming_request(
                RuntimeOrigin::signed(bridge.clone()),
                id,
                0
            ));
            assert_eq!(
                crate::RequestStatuses::<Runtime>::get(0, id),
                Some(RequestStatus::Done)
            );
        }
        assert_eq!(
            crate::LoadToIncomingRequestHash::<Runtime>::get(0, tx),
            failed_id
        );
        assert_eq!(
            crate::RequestStatuses::<Runtime>::get(0, failed_id),
            Some(RequestStatus::Failed(failure))
        );
    });
}

#[test]
fn the_worker_retires_a_superseded_pending_raw_hint_and_registers_its_scoped_successor() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        let f = Rotation::new(&state);
        let tx = H256(f.tx.hash.0);
        let bridge = state.networks[&0].config.bridge_account_id.clone();
        let old = LoadIncomingTransactionRequest::<Runtime>::new(
            AccountId::new([37; 32]),
            tx,
            bridge_multisig::Pallet::<Runtime>::thischain_timepoint(),
            f.kinds[0],
            0,
        );
        // Predecessor storage is the only way to seed the old raw hint.
        crate::Requests::<Runtime>::insert(
            0,
            tx,
            OffchainRequest::LoadIncoming(LoadIncomingRequest::PeerChange(
                old.clone(),
                f.operations[0],
            )),
        );
        crate::RequestStatuses::<Runtime>::insert(0, tx, RequestStatus::Pending);
        crate::RequestsQueue::<Runtime>::mutate(0, |queue| queue.push(tx));
        System::set_block_number(System::block_number() + 1);
        let live = f.hint(0);
        assert_ne!(live.author, old.author);
        assert_ne!(live.timepoint, old.timepoint);
        let scoped = LoadIncomingRequest::<Runtime>::peer_receipt_key(tx, f.kinds[0]);
        let mut rpc = RpcScript::new(&state);
        rpc.reply("eth_blockNumber", Value::Null, types::U64::from(0));
        rpc.reply("eth_getTransactionReceipt", json!([f.tx.hash]), &f.receipt);
        rpc.reply("eth_getTransactionReceipt", json!([f.tx.hash]), &f.receipt);
        f.queue_evidence(&mut rpc, 0, Fault::None);
        EthBridge::handle_network(0, mock_finalized_head(System::block_number()));
        rpc.verify(&state);

        let votes = state.pending_txs();
        assert_eq!(votes.len(), 2);
        for vote in votes.into_values() {
            let RuntimeCall::Multisig(bridge_multisig::Call::as_multi {
                call,
                maybe_timepoint,
                ..
            }) = vote.call
            else {
                panic!("expected peer multisig vote")
            };
            let RuntimeCall::EthBridge(call) = RuntimeCall::decode(&mut &call[..]).unwrap() else {
                panic!("expected Hashi vote")
            };
            assert_ok!(EthBridge::validate_peer_protocol_call(&bridge, &call), true);
            match call {
                crate::Call::abort_request {
                    hash,
                    error,
                    network_id,
                } => {
                    assert_eq!(
                        (hash, network_id, maybe_timepoint),
                        (tx, 0, Some(old.timepoint))
                    );
                    assert_eq!(error, Error::<Runtime>::WrongPendingPeer.into());
                    assert_ok!(EthBridge::abort_request(
                        RuntimeOrigin::signed(bridge.clone()),
                        hash,
                        error,
                        network_id
                    ));
                }
                crate::Call::register_incoming_request { incoming_request } => {
                    assert_eq!(incoming_request.replay_key(), scoped);
                    assert_eq!(incoming_request.author(), &live.author);
                    assert_eq!(maybe_timepoint, Some(live.timepoint));
                    assert_ok!(EthBridge::register_incoming_request(
                        RuntimeOrigin::signed(bridge.clone()),
                        incoming_request
                    ));
                }
                _ => panic!("unexpected Hashi vote"),
            }
        }
        assert_eq!(
            crate::RequestStatuses::<Runtime>::get(0, tx),
            Some(RequestStatus::Failed(
                Error::<Runtime>::WrongPendingPeer.into()
            ))
        );
        assert!(!crate::LoadToIncomingRequestHash::<Runtime>::contains_key(
            0, tx
        ));
        assert!(!crate::RequestsQueue::<Runtime>::get(0).contains(&tx));
        let id = crate::LoadToIncomingRequestHash::<Runtime>::try_get(0, scoped).unwrap();
        assert_ok!(EthBridge::finalize_incoming_request(
            RuntimeOrigin::signed(bridge),
            id,
            0
        ));
        assert_eq!(
            crate::RequestStatuses::<Runtime>::get(0, id),
            Some(RequestStatus::Done)
        );
    });
}
