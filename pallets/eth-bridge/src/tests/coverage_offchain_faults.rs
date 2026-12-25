use super::coverage_paths::{deposit_log, header, outgoing, registered_outgoing};
use super::*;
use crate::requests::{OutgoingRemovePeer, RequestStatus};
use crate::tests::{mock::*, Error};
use crate::types::{self, Log, Transaction};
use common::mock::alice;
use ethabi::Token;
use frame_support::assert_ok;
use sp_core::{crypto::KeyTypeId, ecdsa, ed25519, sr25519, H160};
use sp_keystore::{testing::MemoryKeystore, Error as KeystoreError, Keystore, KeystoreExt};
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Clone, Copy)]
enum SigningResponse {
    Valid,
    Prohibited,
    Unavailable,
    OtherDigest,
    NonCanonicalParity,
    NonCanonicalScalar,
}
struct BridgeKeystore {
    inner: MemoryKeystore,
    reads: AtomicUsize,
    visible_reads: usize,
    signing: SigningResponse,
}

macro_rules! forward_keystore {
    ($(fn $name:ident($($arg:ident: $ty:ty),*) -> $result:ty;)*) => {
        $(fn $name(&self, $($arg: $ty),*) -> $result {
            self.inner.$name($($arg),*)
        })*
    };
}

impl Keystore for BridgeKeystore {
    forward_keystore! {
        fn sr25519_public_keys(key_type: KeyTypeId) -> Vec<sr25519::Public>;
        fn sr25519_generate_new(key_type: KeyTypeId, seed: Option<&str>) -> Result<sr25519::Public, KeystoreError>;
        fn sr25519_sign(key_type: KeyTypeId, public: &sr25519::Public, msg: &[u8]) -> Result<Option<sr25519::Signature>, KeystoreError>;
        fn sr25519_vrf_sign(key_type: KeyTypeId, public: &sr25519::Public, data: &sr25519::vrf::VrfSignData) -> Result<Option<sr25519::vrf::VrfSignature>, KeystoreError>;
        fn sr25519_vrf_pre_output(key_type: KeyTypeId, public: &sr25519::Public, input: &sr25519::vrf::VrfInput) -> Result<Option<sr25519::vrf::VrfPreOutput>, KeystoreError>;
        fn ed25519_public_keys(key_type: KeyTypeId) -> Vec<ed25519::Public>;
        fn ed25519_generate_new(key_type: KeyTypeId, seed: Option<&str>) -> Result<ed25519::Public, KeystoreError>;
        fn ed25519_sign(key_type: KeyTypeId, public: &ed25519::Public, msg: &[u8]) -> Result<Option<ed25519::Signature>, KeystoreError>;
        fn ecdsa_generate_new(key_type: KeyTypeId, seed: Option<&str>) -> Result<ecdsa::Public, KeystoreError>;
        fn ecdsa_sign(key_type: KeyTypeId, public: &ecdsa::Public, msg: &[u8]) -> Result<Option<ecdsa::Signature>, KeystoreError>;
        fn insert(key_type: KeyTypeId, suri: &str, public: &[u8]) -> Result<(), ()>;
        fn keys(key_type: KeyTypeId) -> Result<Vec<Vec<u8>>, KeystoreError>;
        fn has_keys(public_keys: &[(Vec<u8>, KeyTypeId)]) -> bool;
    }

    fn ecdsa_public_keys(&self, key_type: KeyTypeId) -> Vec<ecdsa::Public> {
        if self.reads.fetch_add(1, Ordering::SeqCst) < self.visible_reads {
            self.inner.ecdsa_public_keys(key_type)
        } else {
            vec![]
        }
    }

    fn ecdsa_sign_prehashed(
        &self,
        key_type: KeyTypeId,
        public: &ecdsa::Public,
        msg: &[u8; 32],
    ) -> Result<Option<ecdsa::Signature>, KeystoreError> {
        assert!(
            !matches!(self.signing, SigningResponse::Prohibited),
            "ineligible master approval reached the keystore"
        );
        if matches!(self.signing, SigningResponse::Unavailable) {
            return Err(KeystoreError::Unavailable);
        }
        let digest = match self.signing {
            SigningResponse::OtherDigest => &[0u8; 32],
            _ => msg,
        };
        let mut signature = self.inner.ecdsa_sign_prehashed(key_type, public, digest)?;
        if let Some(value) = &mut signature {
            match self.signing {
                SigningResponse::NonCanonicalParity => value.0[64] = 27,
                SigningResponse::NonCanonicalScalar => value.0[32..64].fill(0xff),
                _ => {}
            }
        }
        Ok(signature)
    }
}

fn install_bridge_keystore(
    ext: &mut sp_io::TestExternalities,
    state: &State,
    visible_reads: usize,
    signing: SigningResponse,
) {
    let key = &state.networks[&0].ocw_keypairs[0];
    let inner = MemoryKeystore::new();
    inner
        .insert(
            crate::KEY_TYPE,
            &format!("0x{}", key.2.to_hex::<String>()),
            key.0.as_ref(),
        )
        .unwrap();
    ext.register_extension(KeystoreExt::new(BridgeKeystore {
        inner,
        reads: AtomicUsize::new(0),
        visible_reads,
        signing,
    }));
}

#[test]
fn outgoing_signing_failure_and_key_removal_are_distinct_from_submission_failure() {
    for (visible_reads, signing) in [
        (usize::MAX, SigningResponse::Unavailable),
        (2, SigningResponse::Valid),
        (usize::MAX, SigningResponse::OtherDigest),
        (usize::MAX, SigningResponse::NonCanonicalParity),
        (usize::MAX, SigningResponse::NonCanonicalScalar),
    ] {
        let (mut ext, state) = ExtBuilder::default().build();
        install_bridge_keystore(&mut ext, &state, visible_reads, signing);
        ext.execute_with(|| {
            let hash = registered_outgoing();
            assert_eq!(
                EthBridge::handle_outgoing_request(0, hash, mock_finalized_head(1)),
                Err(Error::FailedToSignMessage)
            );
            let metric = EthBridge::per_network_reason_metric_key(
                STORAGE_OUTGOING_APPROVAL_FAILURES_KEY,
                0,
                OUTGOING_APPROVAL_FAILURE_FAILED_SIGN,
            );
            assert_eq!(
                StorageValueRef::persistent(&metric).get::<u64>().unwrap(),
                Some(1)
            );
            assert!(state.pending_txs().is_empty());
            assert!(state.pool_state.read().transactions.is_empty());
        });
    }
}

#[test]
fn governed_signing_delay_restarts_for_each_request_epoch() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        OutgoingApprovalDelayMsConst::set(500);
        let hash = H256::repeat_byte(19);
        let peer = sp_io::crypto::ecdsa_public_keys(crate::KEY_TYPE)
            .pop()
            .unwrap();
        let elapsed = || EthBridge::outgoing_approval_delay_elapsed(0, hash, &peer);
        state.offchain_state.write().timestamp = 1000u64.into();
        assert!(!elapsed());
        state.offchain_state.write().timestamp = 1500u64.into();
        assert!(elapsed());
        crate::ValMasterRequestEpoch::<Runtime>::insert(hash, 1);
        assert!(!elapsed());
        state.offchain_state.write().timestamp = 2000u64.into();
        assert!(elapsed());
        crate::ValMasterRequestEpoch::<Runtime>::insert(hash, 2);
        assert!(!elapsed());
        state.offchain_state.write().timestamp = 2499u64.into();
        assert!(!elapsed());
        state.offchain_state.write().timestamp = 2500u64.into();
        assert!(elapsed());
    });
}

#[test]
fn master_signing_requires_finalized_governance_exact_code_and_unused_hash_before_keystore() {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Case {
        Ready,
        Unfinalized,
        WrongCode,
        Spent,
    }
    for case in [Case::Ready, Case::Unfinalized, Case::WrongCode, Case::Spent] {
        let (mut ext, state) = ExtBuilder::default().build();
        let signing = if case == Case::Ready {
            SigningResponse::Valid
        } else {
            SigningResponse::Prohibited
        };
        install_bridge_keystore(&mut ext, &state, usize::MAX, signing);
        ext.execute_with(|| {
            let head = mock_finalized_head(1);
            if case == Case::Unfinalized {
                System::set_block_number(2);
            }
            let code = vec![0x60, 0x11];
            let d = crate::ValMasterDomain {
                version: 2,
                chain_id: 1,
                master: crate::val_master::VAL_MASTER_PROXY,
                implementation: H160::repeat_byte(9),
                runtime_code_hash: H256(sp_io::hashing::keccak_256(&code)),
            };
            let token = crate::val_master::VAL_TOKEN;
            let asset: AssetId = common::VAL.into();
            crate::ValMasterContractAddress::<Runtime>::put(d.master);
            assert_ok!(EthBridge::set_val_master_domain(
                RuntimeOrigin::root(),
                Some(d)
            ));
            let old = crate::RegisteredSidechainToken::<Runtime>::get(0, asset).unwrap();
            crate::RegisteredSidechainAsset::<Runtime>::remove(0, old);
            crate::RegisteredSidechainToken::<Runtime>::insert(0, asset, token);
            crate::RegisteredSidechainAsset::<Runtime>::insert(0, token, asset);
            let user = get_account_id_from_seed::<sr25519::Public>("Alice");
            Assets::mint_to(&asset, &user, &user, 100).unwrap();
            assert_ok!(EthBridge::transfer_to_sidechain(
                RuntimeOrigin::signed(user),
                asset,
                H160::repeat_byte(22),
                100,
                0
            ));
            let hash = crate::tests::last_outgoing_request(0).unwrap().1;
            if case == Case::Unfinalized {
                // Even a matching finalized ABI digest cannot authorize a newly changed code pin.
                let signer = &state.networks[&0].ocw_keypairs[0].1;
                let digest = EthBridge::outgoing_approval_digest(0, hash, signer).unwrap();
                push_global_json_rpc_response(types::Bytes(Some(digest).encode()));
            } else {
                push_global_json_rpc_response(types::U64::from(64));
                push_global_json_rpc_response(types::U64::from(1));
                push_global_json_rpc_response(
                    serde_json::json!({"number":"0x22","hash":types::H256::repeat_byte(4)}),
                );
                let mut word = [0; 32];
                word[12..].copy_from_slice(&d.implementation.0);
                push_global_json_rpc_response(types::H256(word));
                push_global_json_rpc_response(types::Bytes(if case == Case::WrongCode {
                    vec![1]
                } else {
                    code
                }));
                if case != Case::WrongCode {
                    push_global_json_rpc_response(types::Bytes(ethabi::encode(&[Token::Bool(
                        case == Case::Spent,
                    )])));
                }
            }
            let result = EthBridge::handle_outgoing_request(0, hash, head);
            if case == Case::Ready {
                assert_ok!(result);
                assert_eq!(state.pool_state.read().transactions.len(), 1);
            } else {
                assert_eq!(result, Err(Error::FinalizedApprovalUnavailable));
                assert!(state.pool_state.read().transactions.is_empty());
                assert!(state.pending_txs().is_empty());
            }
        });
    }
}

#[test]
fn failed_signed_transaction_construction_never_creates_or_replaces_retry_records() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        let call = crate::Call::<Runtime>::cancel_pending_multisig {
            network_id: 0,
            call_hash: [9; 32],
            timepoint: Default::default(),
        };
        set_signed_transaction_creation_results(&[false]);
        assert_eq!(
            EthBridge::send_transaction(call.clone()),
            Err(Error::NoLocalAccountForSigning)
        );
        assert!(state.pending_txs().is_empty());
        // One signing operation suffices to submit and identify the transaction.
        set_signed_transaction_creation_results(&[true, false]);
        assert_ok!(EthBridge::send_transaction(call.clone()));
        let submitted = state.pool_state.read().transactions[0].clone();
        let sent_hash = H256(blake2_256(&submitted));
        assert!(state.pending_txs().contains_key(&sent_hash));
        assert_eq!(
            EthBridge::send_transaction(call),
            Err(Error::NoLocalAccountForSigning)
        );
        assert_eq!(state.pool_state.read().transactions.len(), 1);
        set_signed_transaction_creation_results(&[false]);
        let hash = registered_outgoing();
        assert_eq!(
            EthBridge::handle_outgoing_request(0, hash, mock_finalized_head(1)),
            Err(Error::FailedToSignMessage)
        );
        assert_eq!(state.pending_txs().len(), 1);
    });
}

#[test]
fn recovery_scan_never_defaults_a_missing_or_corrupt_cursor_to_the_tip() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        sp_io::storage::set(common::recovery::POLICY_STORAGE_KEY, &[1]);
        let key = crate::eth_scan_cursor_key(0);
        for raw in [None, Some(vec![0; 9])] {
            if let Some(bytes) = &raw {
                sp_io::offchain::local_storage_set(
                    sp_core::offchain::StorageKind::PERSISTENT,
                    &key,
                    bytes,
                );
            }
            assert_eq!(
                EthBridge::handle_ethereum(0, false),
                Err(Error::ReadStorageError)
            );
            assert_eq!(
                sp_io::offchain::local_storage_get(
                    sp_core::offchain::StorageKind::PERSISTENT,
                    &key
                ),
                raw
            );
            <EthBridge as frame_support::traits::Hooks<BlockNumber>>::offchain_worker(1);
            assert_eq!(
                state.storage_read::<u64>(crate::STORAGE_BOOTSTRAP_READY_KEY),
                Some(0)
            );
        }
        assert!(state
            .http_requests()
            .iter()
            .all(|r| r["method"] != "eth_getLogs"));
    });
}

#[test]
fn http_start_deadline_and_body_errors_are_retryable_and_do_not_advance_scan() {
    for fault in [HttpFault::Start, HttpFault::Deadline, HttpFault::ReadBody] {
        let (mut ext, _) = ExtBuilder::default().build();
        ext.execute_with(|| {
            set_http_fault(Some(fault));
            if fault != HttpFault::Start {
                push_global_json_rpc_response(Vec::<Log>::new());
            }
            let mut cursor = 5;
            assert_eq!(
                EthBridge::handle_logs(5, 7, &mut cursor, 0),
                Err(Error::HttpFetchingError)
            );
            assert_eq!(cursor, 5);
            set_http_fault(None);
            push_global_json_rpc_response(Vec::<Log>::new());
            assert_ok!(EthBridge::handle_logs(5, 7, &mut cursor, 0));
            assert_eq!(cursor, 8);
        });
    }
}

#[test]
fn single_block_provider_limits_do_not_advance_cursor_or_treat_quota_as_size_limit() {
    let (mut ext, _) = ExtBuilder::default().build();
    ext.execute_with(|| {
        StorageValueRef::persistent(b"eth-bridge-ocw::eth-to-handle-from-height-0").set(&5u64);
        StorageValueRef::persistent(b"eth-bridge-ocw::eth-log-range-size-0").set(&1u64);
        push_global_json_rpc_response(types::U64::from(CONFIRMATION_INTERVAL + 5));
        push_global_raw_response(br#"{"jsonrpc":"2.0","error":{"code":-32005,"message":"query is limited to a block range"},"id":0}"#);
        assert_eq!(EthBridge::handle_ethereum(0, false), Ok((CONFIRMATION_INTERVAL + 5, true)));
        assert_eq!(StorageValueRef::persistent(b"eth-bridge-ocw::eth-to-handle-from-height-0").get::<u64>().unwrap(), Some(5));
        for (message, expected) in [
            ("query is limited to a log count", Error::HttpResponseTooLarge),
            ("account is limited to a daily quota", Error::JsonDeserializationError),
        ] {
            push_global_raw_response(serde_json::json!({"jsonrpc":"2.0","error":{"code":-32005,"message":message},"id":0}).to_string().as_bytes());
            assert_eq!(EthBridge::load_transfers_logs(0, 5, 5), Err(expected));
        }
    });
}

#[test]
fn queued_quarantined_and_dependency_blocked_requests_are_retained_without_signing() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        let outgoing = OffchainRequest::outgoing(outgoing());
        let outgoing_hash = outgoing.hash();
        sp_io::storage::set(&bridge_types::recovery::hashi_key(0u32, outgoing_hash), &[]);
        let tx_hash = H256::repeat_byte(9);
        let incoming = OffchainRequest::LoadIncoming(LoadIncomingRequest::Transaction(
            LoadIncomingTransactionRequest::new(
                alice(),
                tx_hash,
                Default::default(),
                IncomingTransactionRequestKind::Transfer,
                0,
            ),
        ));
        sp_io::storage::set(
            &bridge_types::recovery::message_key(
                bridge_types::GenericNetworkId::EVMLegacy(0),
                tx_hash,
            ),
            &[],
        );
        let compat_hash = H256::repeat_byte(10);
        RequestStatuses::<Runtime>::insert(0, compat_hash, RequestStatus::Pending);
        let blocked =
            OffchainRequest::outgoing(OutgoingRequest::RemovePeer(OutgoingRemovePeer::<Runtime> {
                author: alice(),
                peer_account_id: common::mock::bob(),
                peer_address: H160::repeat_byte(3),
                nonce: 0,
                network_id: 0,
                timepoint: Default::default(),
                compat_hash: Some(compat_hash),
            }));
        let requests = [outgoing, incoming, blocked];
        let hashes = requests
            .iter()
            .map(OffchainRequest::hash)
            .collect::<Vec<_>>();
        for request in requests {
            Requests::<Runtime>::insert(0, request.hash(), request);
        }
        RequestsQueue::<Runtime>::insert(0, &hashes);
        push_global_json_rpc_response(types::U64::from(0));
        EthBridge::handle_network(0, mock_finalized_head(1));
        assert_eq!(RequestsQueue::<Runtime>::get(0), hashes);
        assert!(state.pending_txs().is_empty());
        assert!(state.pool_state.read().transactions.is_empty());
    });
}

#[test]
fn event_validation_rejects_unknown_assets_contracts_and_malformed_migrations() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        let mut log = deposit_log(H256::repeat_byte(1));
        log.address = types::H160(EthBridge::val_master_contract_address().0);
        log.data = ethabi::encode(&[
            Token::FixedBytes(alice().encode()),
            Token::Uint(1.into()),
            Token::Address(types::H160::repeat_byte(99)),
            Token::FixedBytes(vec![0; 32]),
        ])
        .into();
        assert_eq!(
            EthBridge::parse_deposit_event_from_known_contract(0, &log),
            Err(Error::UnsupportedAssetId)
        );
        assert_eq!(
            EthBridge::get_asset_by_raw_asset_id(H256::repeat_byte(99), &H160::zero(), 0),
            Err(Error::UnknownAssetId)
        );
        log.address = types::H160::repeat_byte(99);
        assert_eq!(
            EthBridge::parse_main_event(
                0,
                &[log.clone()],
                IncomingTransactionRequestKind::Transfer
            ),
            Err(Error::UnknownEvent)
        );
        log.address = types::H160(EthBridge::bridge_contract_address(0).0);
        log.topics = vec![types::H256(hex_literal::hex!(
            "a2e7361c23d7820040603b83c0cd3f494d377bac69736377d75bb56c651a5098"
        ))];
        log.data = vec![1].into();
        assert_eq!(
            EthBridge::parse_main_event(0, &[log], IncomingTransactionRequestKind::Migrate),
            Err(Error::EthAbiDecodingError)
        );
        crate::BridgeContractAddress::<Runtime>::insert(1, H160::repeat_byte(2));
        assert_ok!(EthBridge::ensure_known_contract(H160::repeat_byte(2), 1));
        assert_eq!(
            EthBridge::ensure_known_contract(H160::repeat_byte(3), 1),
            Err(Error::UnknownContractAddress)
        );
        push_global_http_failure();
        EthBridge::offchain();
        assert!(state.pending_txs().is_empty());
    });
}

#[test]
fn compatibility_peer_method_rejects_an_unrelated_outgoing_request() {
    let (mut ext, _) = ExtBuilder::default().build();
    ext.execute_with(|| {
        let request = OffchainRequest::outgoing(outgoing());
        let hash = request.hash();
        Requests::<Runtime>::insert(0, hash, request);
        crate::contract::ADD_PEER_BY_PEER_ID.get_or_init(crate::contract::init_add_peer_by_peer_fn);
        let input = crate::contract::ADD_PEER_BY_PEER_FN
            .get()
            .unwrap()
            .encode_input(&[
                Token::Address(types::H160::repeat_byte(2)),
                Token::FixedBytes(hash.0.to_vec()),
                Token::Array(vec![]),
                Token::Array(vec![]),
                Token::Array(vec![]),
            ])
            .unwrap();
        let load = LoadIncomingTransactionRequest::new(
            alice(),
            H256::repeat_byte(2),
            Default::default(),
            IncomingTransactionRequestKind::AddPeerCompat,
            0,
        );
        assert_eq!(
            EthBridge::parse_old_incoming_request_method_call(
                load,
                Transaction {
                    input: input.into(),
                    ..Default::default()
                }
            ),
            Err(Error::InvalidFunctionInput)
        );
    });
}

#[test]
fn pending_multisig_selector_skips_ineligible_entries_before_retrying_eligible_one() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        let id = EthBridge::bridge_account(0).unwrap();
        for hash in [[1; 32], [2; 32], [3; 32]] {
            bridge_multisig::Multisigs::<Runtime>::insert(
                &id,
                hash,
                bridge_multisig::Multisig {
                    when: Default::default(),
                    deposit: 0,
                    depositor: id.clone(),
                    approvals: vec![id.clone()],
                },
            );
        }
        // Use actual trie order: both ineligible entries must precede the selected
        // candidate in each pass through the network's multisig queue.
        let order = bridge_multisig::Multisigs::<Runtime>::iter_prefix(&id)
            .map(|(hash, _)| hash)
            .collect::<Vec<_>>();
        for (hash, height) in order.iter().zip([
            MultiChainHeight::Thischain(1),
            MultiChainHeight::Sidechain(999),
            MultiChainHeight::Sidechain(0),
        ]) {
            bridge_multisig::Multisigs::<Runtime>::mutate(&id, hash, |value| {
                value.as_mut().unwrap().when.height = height
            });
        }
        push_global_http_failure();
        assert!(EthBridge::handle_pending_multisig_calls(0, 1000));
        assert_eq!(state.http_requests().len(), 1);
        let handled = EthBridge::pending_multisig_rehandle_key(
            "eth-bridge-ocw::eth-re-handle-handled",
            0,
            &order[2],
            0,
            0,
        );
        assert_eq!(
            StorageValueRef::persistent(&handled).get::<bool>().unwrap(),
            None
        );
        push_global_json_rpc_response(Vec::<Log>::new());
        assert!(EthBridge::handle_pending_multisig_calls(0, 1000));
        assert_eq!(
            StorageValueRef::persistent(&handled).get::<bool>().unwrap(),
            Some(true)
        );
        assert!(!EthBridge::handle_pending_multisig_calls(0, 1000));
        assert_eq!(state.http_requests().len(), 2);
    });
}

#[test]
fn retry_batch_limit_preserves_deferred_transactions_for_the_next_block() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        System::set_block_number(20);
        let bridge = EthBridge::bridge_account(0).unwrap();
        let proposer = EthBridge::peers(0).into_iter().next().unwrap();
        let pending = (1..=MAX_SUCCESSFUL_SENT_SIGNED_TX_PER_ONCE + 1)
            .map(|index| {
                let hash = H256::repeat_byte(index);
                let timepoint =
                    bridge_multisig::Pallet::<Runtime>::sidechain_timepoint(10, index.into());
                bridge_multisig::Multisigs::<Runtime>::insert(
                    &bridge,
                    hash.0,
                    bridge_multisig::Multisig {
                        when: timepoint,
                        deposit: 0,
                        depositor: proposer.clone(),
                        approvals: vec![proposer.clone()],
                    },
                );
                (
                    hash,
                    SignedTransactionData::<Runtime>::new(
                        hash,
                        None,
                        Call::<Runtime>::cancel_pending_multisig {
                            network_id: 0,
                            call_hash: hash.0,
                            timepoint,
                        },
                    ),
                )
            })
            .collect::<BTreeMap<_, _>>();
        StorageValueRef::persistent(STORAGE_PENDING_TRANSACTIONS_KEY).set(&pending);
        assert_ok!(EthBridge::handle_substrate_block(
            SubstrateBlockLimited {
                header: header(20),
                extrinsics: vec![]
            },
            20
        ));
        let after = state.pending_txs();
        assert_eq!(after.len(), 1);
        let deferred = H256::repeat_byte(MAX_SUCCESSFUL_SENT_SIGNED_TX_PER_ONCE + 1);
        assert_eq!(after[&deferred].encode(), pending[&deferred].encode());
        assert!(state.pool_state.read().transactions.is_empty());
        assert_ok!(EthBridge::handle_substrate_block(
            SubstrateBlockLimited {
                header: header(21),
                extrinsics: vec![]
            },
            21
        ));
        assert!(state.pending_txs().is_empty());
        assert!(state.pool_state.read().transactions.is_empty());
    });
}

#[test]
fn failed_queue_discards_non_multisig_calls_without_signing_them() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        let hash = H256::repeat_byte(1);
        let record = SignedTransactionData::<Runtime>::new(
            hash,
            None,
            frame_system::Call::<Runtime>::remark { remark: vec![255] },
        );
        let failed = BTreeMap::from([(hash, record)]);
        StorageValueRef::persistent(STORAGE_FAILED_PENDING_TRANSACTIONS_KEY).set(&failed);
        EthBridge::handle_failed_transactions_queue();
        assert!(state.failed_pending_txs().is_empty());
        assert!(state.pending_txs().is_empty());
        assert!(state.pool_state.read().transactions.is_empty());
    });
}

/// This peer's approval of a confirmed deposit, as the scanner builds it from the
/// log page and its receipt. Returns the inner call bytes and the multisig timepoint.
fn scanned_deposit_approval(
    state: &State,
    log: &Log,
    from: u64,
    to: u64,
) -> (
    Vec<u8>,
    Option<bridge_multisig::BridgeTimepoint<BlockNumber>>,
) {
    push_global_json_rpc_response(vec![log.clone()]);
    push_global_json_rpc_response(receipt_for_log(log));
    let mut cursor = from;
    assert_ok!(EthBridge::handle_logs(from, to, &mut cursor, 0));
    assert_eq!(cursor, to + 1);
    let pending = state.pending_txs();
    assert_eq!(pending.len(), 1, "one approval for one deposit");
    let RuntimeCall::Multisig(bridge_multisig::Call::as_multi {
        id,
        maybe_timepoint,
        call,
        ..
    }) = pending.into_values().next().unwrap().call
    else {
        panic!("expected a bridge multisig approval")
    };
    assert_eq!(
        Some(id),
        EthBridge::bridge_account(0),
        "the bridge multisig account"
    );
    let RuntimeCall::EthBridge(Call::import_incoming_request {
        load_incoming_request,
        incoming_request_result,
    }) = RuntimeCall::decode(&mut &call[..]).unwrap()
    else {
        panic!("expected the canonical deposit import")
    };
    assert_eq!(
        load_incoming_request.hash(),
        H256(log.transaction_hash.unwrap().0)
    );
    assert_eq!(Some(load_incoming_request.timepoint()), maybe_timepoint);
    assert!(incoming_request_result.is_ok());
    (call, maybe_timepoint)
}

// 2026-11-22 review: a stock peer whose provider answers eth_getLogs for an old
// block with an empty page (not an error) retires a waiting proposal locally and
// never approves it through re-handling. The 4.8.19 code keeps that behaviour.
// This pins it, and pins that the retirement marker is local to re-handling: a
// scan of the same block (the chronological scanner, or a node priority plan
// that points the scanner at it) still authenticates the receipt and signs the
// same call at the same timepoint. Dispatching that approval adds it to the
// waiting proposal instead of opening another one. The test calls the scanner's
// `handle_logs` directly; scheduling the scan is not exercised here.
#[test]
fn empty_rehandle_page_retires_a_waiting_proposal_but_a_scan_of_its_block_still_joins_it() {
    let (height, index) = (5u64, 0u32);
    let deposit = H256::repeat_byte(0x61);
    // The call this peer signs for the deposit, from an independent worker state.
    let (canonical, canonical_timepoint) = {
        let (mut ext, state) = ExtBuilder::default().build();
        ext.execute_with(|| {
            common::recovery::bridge_admission_fixtures::complete([1; 32]);
            scanned_deposit_approval(&state, &deposit_log(deposit), height, height)
        })
    };

    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        common::recovery::bridge_admission_fixtures::complete([1; 32]);
        let log = deposit_log(deposit);
        let timepoint = bridge_multisig::Pallet::<Runtime>::sidechain_timepoint(height, index);
        assert_eq!(canonical_timepoint, Some(timepoint));
        let id = EthBridge::bridge_account(0).unwrap();
        let proposal = blake2_256(&canonical);
        let peers = state.networks[&0]
            .ocw_keypairs
            .iter()
            .map(|key| key.1.clone())
            .collect::<Vec<_>>();
        // This worker signs as the first peer. Another configured peer's import of
        // this deposit waits for its approval (4 peers, so 3 are needed).
        let other_peer = peers[1].clone();
        bridge_multisig::Multisigs::<Runtime>::insert(
            &id,
            proposal,
            bridge_multisig::Multisig {
                when: timepoint,
                deposit: 0,
                depositor: other_peer.clone(),
                approvals: vec![other_peer.clone()],
            },
        );
        let handled = EthBridge::pending_multisig_rehandle_key(
            "eth-bridge-ocw::eth-re-handle-handled",
            0,
            &proposal,
            height,
            index,
        );
        let head = height + MAX_PENDING_TX_BLOCKS_PERIOD as u64;
        // Too young for re-handling: nothing is selected and nothing is fetched.
        assert!(!EthBridge::handle_pending_multisig_calls(0, head - 1));
        assert!(state.http_requests().is_empty());

        // The provider answers the old [h, h + 1] query with an empty page.
        push_global_json_rpc_response(Vec::<Log>::new());
        assert!(EthBridge::handle_pending_multisig_calls(0, head));
        assert_eq!(state.http_requests().len(), 1);
        assert_eq!(state.http_requests()[0]["method"], "eth_getLogs");
        assert_eq!(
            StorageValueRef::persistent(&handled).get::<bool>().unwrap(),
            Some(true)
        );
        assert!(state.pending_txs().is_empty());
        assert!(state.pool_state.read().transactions.is_empty());
        // Retired on this peer: later re-handle turns never select it again.
        assert!(!EthBridge::handle_pending_multisig_calls(0, head + 10_000));
        assert_eq!(state.http_requests().len(), 1);
        let waiting = bridge_multisig::Multisigs::<Runtime>::get(&id, proposal).unwrap();
        assert_eq!(waiting.approvals, vec![other_peer.clone()]);

        // A scan of the deposit's block is unaffected by the re-handle marker.
        let (call, maybe_timepoint) = scanned_deposit_approval(&state, &log, height, height);
        assert_eq!(state.http_requests().len(), 3);
        assert_eq!(call, canonical);
        assert_eq!(blake2_256(&call), proposal);
        assert_eq!(maybe_timepoint, Some(waiting.when));

        // Dispatch the queued call with its signer's origin (the mock signature is `()`,
        // so signing and block inclusion are not exercised): it joins the waiting
        // proposal, which now holds two of the three approvals it needs.
        use frame_support::traits::UnfilteredDispatchable;
        let queued = std::mem::take(&mut state.pool_state.write().transactions);
        assert_eq!(queued.len(), 1);
        let xt = TestExtrinsic::decode(&mut &*queued[0]).unwrap();
        let (signer, _, _) = xt.preamble.to_signed().expect("a signed worker approval");
        assert_eq!(signer, peers[0]);
        assert_ok!(xt
            .function
            .dispatch_bypass_filter(Some(signer.clone()).into()));
        let joined = bridge_multisig::Multisigs::<Runtime>::get(&id, proposal).unwrap();
        assert_eq!(joined.when, timepoint);
        let mut approvals = vec![other_peer, signer];
        approvals.sort();
        assert_eq!(joined.approvals, approvals);
        assert_eq!(
            bridge_multisig::Multisigs::<Runtime>::iter_prefix(&id).count(),
            1,
            "no second proposal was opened"
        );
    });
}

#[test]
fn hook_bootstraps_and_releases_worker_lock_after_rpc_failure() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        for block in [1, 2] {
            push_global_http_failure();
            <EthBridge as frame_support::traits::Hooks<BlockNumber>>::offchain_worker(block);
            assert_eq!(state.http_requests().len(), block as usize);
            assert_eq!(
                StorageValueRef::persistent(crate::STORAGE_BOOTSTRAP_READY_KEY)
                    .get::<u64>()
                    .unwrap(),
                Some(1)
            );
            assert_eq!(
                StorageValueRef::persistent(crate::STORAGE_LOCAL_SIGNING_KEY_READY_KEY)
                    .get::<u64>()
                    .unwrap(),
                Some(1)
            );
        }
        assert!(state.pending_txs().is_empty());
        assert!(state.pool_state.read().transactions.is_empty());
    });
}
