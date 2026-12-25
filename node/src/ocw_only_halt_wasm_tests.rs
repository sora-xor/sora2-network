//! Execute the exact candidate through Wasmtime and production host functions.
//! All keys, balances and recovery records below are disposable local fixtures.
//! No RPC, production key, mocked signature, or native dispatch shortcut is used.

use codec::{DecodeAll, Encode};
use common::{recovery, AssetInfoProvider, PSWAP};
use eth_bridge::requests::{
    AssetKind, IncomingMarkAsDoneRequest, IncomingMetaRequestKind, IncomingRequest,
    LoadIncomingMetaRequest, OffchainRequest, OutgoingRequest, RequestStatus,
};
use frame_support::{dispatch::GetDispatchInfo, storage::storage_prefix, traits::Currency};
use framenode_runtime::{
    eth_bridge, AccountId, Assets, Balances, BridgeMultisig, Runtime, RuntimeCall, Signature,
    SignedExtra, System, UncheckedExtrinsic,
};
use sc_executor::WasmExecutor;
use sp_core::traits::{CallContext, CodeExecutor, RuntimeCode, WrappedRuntimeCode};
use sp_core::{
    ecdsa, offchain::testing::TestOffchainExt, offchain::OffchainWorkerExt, Pair, H160, H256,
};
use sp_runtime::{
    generic::Era,
    traits::IdentifyAccount,
    transaction_validity::{
        InvalidTransaction, TransactionSource, TransactionValidity, TransactionValidityError,
    },
    BuildStorage, MultiSigner,
};
use std::{collections::BTreeSet, str::FromStr};

fn account(key: &ecdsa::Pair) -> AccountId {
    MultiSigner::Ecdsa(key.public()).into_account()
}

fn network_key(item: &[u8]) -> Vec<u8> {
    [
        storage_prefix(b"EthBridge", item).to_vec(),
        sp_io::hashing::twox_64(&0u32.encode()).to_vec(),
        0u32.encode(),
    ]
    .concat()
}

pub(super) fn setup(wasm: &[u8]) -> (sp_io::TestExternalities, Vec<ecdsa::Pair>, ecdsa::Pair) {
    let policy = framenode_runtime::incident_recovery::compiled_policy()
        .expect("verified compiled recovery policy");
    setup_with_commitments(wasm, policy.commitment(), policy.terminal_audit_commitment)
}

pub(super) fn setup_with_public_policy(
    wasm: &[u8],
) -> (sp_io::TestExternalities, Vec<ecdsa::Pair>, ecdsa::Pair) {
    // Native dev builds omit the release policy overlay. Use the public
    // completed-state commitment for the disposable host fixture.
    let controls: Vec<(sp_core::Bytes, Option<sp_core::Bytes>)> = serde_json::from_str(
        include_str!("../../runtime/src/liberland_history/incident-controls.json"),
    )
    .unwrap();
    let raw = controls
        .iter()
        .find(|(k, _)| k.0 == recovery::TERMINAL_AUDIT_STORAGE_KEY)
        .and_then(|(_, v)| v.as_ref())
        .expect("completed recovery audit");
    let (commitment, terminal, _) =
        <([u8; 32], [u8; 32], u32)>::decode_all(&mut &raw.0[..]).unwrap();
    setup_with_commitments(wasm, commitment, terminal)
}

pub(super) fn setup_with_commitments(
    wasm: &[u8],
    commitment: [u8; 32],
    terminal_audit: [u8; 32],
) -> (sp_io::TestExternalities, Vec<ecdsa::Pair>, ecdsa::Pair) {
    let mut storage = framenode_chain_spec::main_net_coded()
        .build_storage()
        .expect("offline mainnet genesis fixture");
    // Native harness compilation may omit its embedded Wasm. The fixture must
    // always execute the separately built, hash-checked candidate.
    storage.top.insert(
        sp_core::storage::well_known_keys::CODE.to_vec(),
        wasm.to_vec(),
    );
    let mut ext = sp_io::TestExternalities::new(storage);
    let (keys, user_key) = ext.execute_with(|| {
        assert_eq!(
            H256(commitment),
            H256::from_str("1f4e11427a9c0a61a4868af40c9e0bdf263bb44a9ee59886a537c52164f3cdbb")
                .unwrap()
        );
        let keys: Vec<_> = [81u8, 82, 83]
            .into_iter()
            .map(|seed| ecdsa::Pair::from_seed(&[seed; 32]))
            .collect();
        let peers: BTreeSet<_> = keys.iter().map(account).collect();
        let peers_vec: Vec<_> = peers.iter().cloned().collect();
        System::set_block_number(recovery::CHECKPOINT_NUMBER + 100);
        frame_system::BlockHash::<Runtime>::insert(0, H256(recovery::GENESIS_HASH));
        for peer in &peers {
            let _ = Balances::make_free_balance_be(peer, common::balance!(100));
        }
        let bridge =
            BridgeMultisig::register_multisig_inner(peers_vec[0].clone(), peers_vec).unwrap();
        assert_eq!(
            BridgeMultisig::accounts(&bridge).unwrap().threshold_num(),
            3
        );
        eth_bridge::Peers::<Runtime>::insert(0, peers);
        eth_bridge::BridgeAccount::<Runtime>::insert(0, &bridge);

        // Fund the disposable genesis balances before switching to the release
        // policy. The separately executed Wasm enforces that policy thereafter.
        let user_key = ecdsa::Pair::from_seed(&[84; 32]);
        let user = account(&user_key);
        let _ = Balances::make_free_balance_be(&user, common::balance!(10000));
        Assets::mint_unchecked(&PSWAP, &user, 1_000).unwrap();

        // Coherent completed recovery is retained, including its historical
        // halt marker. There is deliberately no peer/governance release record.
        sp_io::storage::set(recovery::POLICY_STORAGE_KEY, &commitment);
        sp_io::storage::set(recovery::ACTIVE_POLICY_STORAGE_KEY, &commitment);
        sp_io::storage::set(recovery::RECOVERY_ANCHOR_STORAGE_KEY, &[12; 32]);
        sp_io::storage::set(
            recovery::STATUS_STORAGE_KEY,
            &recovery::RecoveryStatus {
                format_version: 1,
                policy: commitment,
                phase: recovery::RecoveryPhase::Complete,
                next_chunk: 1,
                operation_counter: 0,
                failure: None,
            }
            .encode(),
        );
        sp_io::storage::set(
            recovery::TERMINAL_AUDIT_STORAGE_KEY,
            &(commitment, terminal_audit, 1u32).encode(),
        );
        sp_io::storage::set(recovery::INCOMING_AUDIT_PENDING_KEY, &0u32.encode());
        for key in recovery::TRANSIENT_CONTEXT_KEYS {
            sp_io::storage::clear(key);
        }
        sp_io::storage::set(recovery::BRIDGE_HALT_STORAGE_KEY, &[1]);
        let guardian = common::bridge_halt::GuardianHalt {
            number: 1,
            block: System::block_number(),
        };
        sp_io::storage::set(
            common::bridge_halt::GUARDIAN_HALT_STORAGE_KEY,
            &guardian.encode(),
        );
        assert!(bridge_types::recovery::completion().unwrap().is_some());
        // This signal still stops unacknowledged OCW workers. It is not a
        // consensus veto on independently signed normal bridge transactions.
        assert!(!common::bridge_halt::workers_may_run(
            &Ok(Some(guardian)),
            None
        ));

        sp_io::storage::set(
            &network_key(b"BridgeStatuses"),
            &eth_bridge::BridgeStatus::Initialized.encode(),
        );
        sp_io::storage::set(
            &network_key(b"BridgeSignatureVersions"),
            &eth_bridge::BridgeSignatureVersion::V3.encode(),
        );
        sp_io::storage::set(
            &network_key(b"BridgeContractAddress"),
            &H160::repeat_byte(66).encode(),
        );
        sp_io::storage::set(
            &[network_key(b"RegisteredAsset"), PSWAP.encode()].concat(),
            &AssetKind::Thischain.encode(),
        );
        sp_io::storage::clear(
            &[
                network_key(b"RegisteredSidechainToken"),
                sp_io::hashing::blake2_128(&PSWAP.encode()).to_vec(),
                PSWAP.encode(),
            ]
            .concat(),
        );
        sp_io::storage::clear(
            &[
                storage_prefix(b"BridgeProxy", b"LimitedAssets").to_vec(),
                sp_io::hashing::blake2_128(&PSWAP.encode()).to_vec(),
                PSWAP.encode(),
            ]
            .concat(),
        );
        System::inc_providers(&bridge);
        (keys, user_key)
    });
    (ext, keys, user_key)
}

pub(super) fn signed(
    call: RuntimeCall,
    who: &ecdsa::Pair,
    signer: &ecdsa::Pair,
) -> UncheckedExtrinsic {
    signed_at_version(call, who, signer, &framenode_runtime::VERSION)
}

fn signed_at_version(
    call: RuntimeCall,
    who: &ecdsa::Pair,
    signer: &ecdsa::Pair,
    version: &sc_executor::RuntimeVersion,
) -> UncheckedExtrinsic {
    let extra: SignedExtra = (
        frame_system::AuthorizeCall::new(),
        frame_system::CheckSpecVersion::<Runtime>::new(),
        frame_system::CheckTxVersion::<Runtime>::new(),
        frame_system::CheckGenesis::<Runtime>::new(),
        frame_system::CheckEra::<Runtime>::from(Era::Immortal),
        frame_system::CheckNonce::<Runtime>::from(System::account_nonce(account(who))),
        frame_system::CheckWeight::<Runtime>::new(),
        framenode_runtime::charge_tx_payment_extension(),
    );
    let mut implicit =
        <SignedExtra as sp_runtime::traits::TransactionExtension<RuntimeCall>>::implicit(&extra)
            .unwrap();
    implicit.1 = version.spec_version;
    implicit.2 = version.transaction_version;
    let payload = framenode_runtime::SignedPayload::from_raw(call.clone(), extra.clone(), implicit);
    let signature = payload.using_encoded(|bytes| signer.sign(bytes));
    UncheckedExtrinsic::new_signed(call, account(who), Signature::Ecdsa(signature), extra)
}

pub(super) fn execute(
    executor: &WasmExecutor<crate::service::HostFunctions>,
    wasm: &[u8],
    ext: &mut sp_io::TestExternalities,
    method: &str,
    input: &[u8],
) -> Vec<u8> {
    let code = RuntimeCode {
        code_fetcher: &WrappedRuntimeCode(wasm.into()),
        heap_pages: None,
        hash: sp_io::hashing::blake2_256(wasm).to_vec(),
    };
    let context = if method == "OffchainWorkerApi_offchain_worker" {
        CallContext::Offchain
    } else {
        CallContext::Onchain { import: false }
    };
    let (result, native) = executor.call(&mut ext.ext(), &code, method, input, context);
    assert!(!native);
    result.expect("actual candidate executes through production host functions")
}

fn assert_transfer_fee_is_funded(
    executor: &WasmExecutor<crate::service::HostFunctions>,
    wasm: &[u8],
    ext: &mut sp_io::TestExternalities,
    tx: &UncheckedExtrinsic,
    user: &ecdsa::Pair,
) {
    let len = u32::try_from(tx.encoded_size()).unwrap();
    let raw = execute(
        executor,
        wasm,
        ext,
        "TransactionPaymentApi_query_info",
        &(tx, len).encode(),
    );
    let (_, _, fee) = <(
        frame_support::weights::Weight,
        frame_support::dispatch::DispatchClass,
        u128,
    )>::decode_all(&mut &raw[..])
    .unwrap();
    assert!(fee > 0);
    ext.execute_with(|| {
        let required = fee.checked_add(Balances::minimum_balance()).unwrap();
        assert!(Balances::free_balance(account(user)) >= required);
    });
}

pub(super) fn apply(
    executor: &WasmExecutor<crate::service::HostFunctions>,
    wasm: &[u8],
    ext: &mut sp_io::TestExternalities,
    tx: UncheckedExtrinsic,
) -> sp_runtime::ApplyExtrinsicResult {
    ext.execute_with(|| {
        frame_system::BlockSize::<Runtime>::kill();
        frame_system::BlockWeight::<Runtime>::kill();
    });
    let bytes = execute(
        executor,
        wasm,
        ext,
        "BlockBuilder_apply_extrinsic",
        &tx.encode(),
    );
    sp_runtime::ApplyExtrinsicResult::decode_all(&mut &bytes[..]).unwrap()
}

fn validate(
    executor: &WasmExecutor<crate::service::HostFunctions>,
    wasm: &[u8],
    ext: &mut sp_io::TestExternalities,
    tx: UncheckedExtrinsic,
) -> TransactionValidity {
    // Pool validation initializes a synthetic next block; do not retain that
    // overlay between cases or alter the completed recovery fixture.
    ext.execute_with(sp_io::storage::start_transaction);
    let bytes = execute(
        executor,
        wasm,
        ext,
        "TaggedTransactionQueue_validate_transaction",
        &(TransactionSource::External, tx, H256::zero()).encode(),
    );
    ext.execute_with(sp_io::storage::rollback_transaction);
    TransactionValidity::decode_all(&mut &bytes[..]).unwrap()
}

fn approval(request: &OutgoingRequest<Runtime>, hash: H256, peer: &ecdsa::Pair) -> RuntimeCall {
    let eth_bridge::requests::OutgoingRequestEncoded::Transfer(encoded) =
        request.to_eth_abi(hash).unwrap()
    else {
        panic!("outgoing transfer ABI");
    };
    let signature = peer.sign_prehashed(&common::eth::prepare_message(&encoded.raw).serialize());
    RuntimeCall::EthBridge(eth_bridge::Call::approve_request {
        ocw_public: peer.public(),
        hash,
        network_id: 0,
        signature_params: eth_bridge::offchain::SignatureParams {
            r: signature.0[..32].try_into().unwrap(),
            s: signature.0[32..64].try_into().unwrap(),
            v: signature.0[64],
        },
    })
}

fn withdrawal_acknowledgement(
    bridge: &AccountId,
    author: &AccountId,
    outgoing: H256,
) -> RuntimeCall {
    let timepoint = BridgeMultisig::sidechain_timepoint(26_000_000, 9);
    let OffchainRequest::LoadIncoming(load) =
        OffchainRequest::<Runtime>::load_incoming_meta(LoadIncomingMetaRequest::new(
            author.clone(),
            outgoing,
            timepoint,
            IncomingMetaRequestKind::MarkAsDone,
            0,
        ))
    else {
        unreachable!("load_incoming_meta produces a load")
    };
    let mark = IncomingRequest::MarkAsDone(IncomingMarkAsDoneRequest {
        outgoing_request_hash: outgoing,
        initial_request_hash: load.hash(),
        author: author.clone(),
        at_height: 26_000_000,
        timepoint,
        network_id: 0,
    });
    let inner = RuntimeCall::EthBridge(eth_bridge::Call::import_incoming_request {
        load_incoming_request: load,
        incoming_request_result: Ok(mark),
    });
    type MultisigCall = frame_support::dispatch::CallableCallFor<BridgeMultisig, Runtime>;
    RuntimeCall::BridgeMultisig(MultisigCall::as_multi {
        id: bridge.clone(),
        maybe_timepoint: Some(timepoint),
        max_weight: inner.get_dispatch_info().total_weight(),
        call: inner.encode(),
        store_call: true,
    })
}

#[test]
fn ocw_only_halt_wasm_accepts_signed_operations_without_unhalt_and_keeps_seven_blocked() {
    let wasm =
        std::fs::read(std::env::var("SORA_OCW_ONLY_WASM").expect("explicit candidate Wasm path"))
            .unwrap();
    let expected = std::env::var("SORA_OCW_ONLY_WASM_BLAKE2").expect("explicit candidate hash");
    let hash = H256(sp_io::hashing::blake2_256(&wasm));
    assert_eq!(format!("{hash:x}"), expected);
    assert!(crate::bridge_local_quarantine::reviewed_code(
        H256(recovery::GENESIS_HASH),
        Some(hash)
    ));
    let executor = WasmExecutor::<crate::service::HostFunctions>::builder().build();
    let (mut ext, peers, user) = setup_with_public_policy(&wasm);
    let raw = execute(&executor, &wasm, &mut ext, "Core_version", &[]);
    let version = sc_executor::RuntimeVersion::decode_all(&mut &raw[..]).unwrap();
    assert!(matches!(version.spec_version, 142..=144));
    let signed = |call, who: &ecdsa::Pair, signer: &ecdsa::Pair| {
        signed_at_version(call, who, signer, &version)
    };
    let transfer = RuntimeCall::EthBridge(eth_bridge::Call::transfer_to_sidechain {
        asset_id: PSWAP,
        to: H160::repeat_byte(86),
        amount: 100,
        network_id: 0,
    });
    let fee_tx = ext.execute_with(|| signed(transfer.clone(), &user, &user));
    assert_transfer_fee_is_funded(&executor, &wasm, &mut ext, &fee_tx, &user);
    let invalid = ext.execute_with(|| signed(transfer.clone(), &user, &peers[0]));
    assert_eq!(
        apply(&executor, &wasm, &mut ext, invalid),
        Err(TransactionValidityError::Invalid(
            InvalidTransaction::BadProof
        ))
    );
    ext.execute_with(|| assert_eq!(System::account_nonce(account(&user)), 0));
    // Fee-paying transfers may enter the pool, but incomplete recovery must
    // reject their dispatch before touching bridge funds or request bookkeeping.
    // Roll back the attempted extrinsic's fee/nonce before the positive case.
    let before_incomplete = ext.execute_with(|| {
        let before = (
            Assets::free_balance(&PSWAP, &account(&user)).unwrap(),
            eth_bridge::RequestsQueue::<Runtime>::get(0),
            Balances::free_balance(account(&user)),
            System::account_nonce(account(&user)),
        );
        sp_io::storage::start_transaction();
        sp_io::storage::clear(recovery::INCOMING_AUDIT_PENDING_KEY);
        before
    });
    let incomplete = ext.execute_with(|| signed(transfer.clone(), &user, &user));
    assert_eq!(
        apply(&executor, &wasm, &mut ext, incomplete),
        Ok(Err(eth_bridge::Error::<Runtime>::RecoveryHalted.into()))
    );
    ext.execute_with(|| {
        assert_eq!(
            Assets::free_balance(&PSWAP, &account(&user)).unwrap(),
            before_incomplete.0
        );
        assert_eq!(
            eth_bridge::RequestsQueue::<Runtime>::get(0),
            before_incomplete.1
        );
        sp_io::storage::rollback_transaction();
        assert_eq!(Balances::free_balance(account(&user)), before_incomplete.2);
        assert_eq!(System::account_nonce(account(&user)), before_incomplete.3);
        assert!(bridge_types::recovery::completion().unwrap().is_some());
    });
    let tx = ext.execute_with(|| signed(transfer, &user, &user));
    assert_eq!(apply(&executor, &wasm, &mut ext, tx), Ok(Ok(())));
    let (request, request_hash) = ext.execute_with(|| {
        assert_eq!(Assets::free_balance(&PSWAP, &account(&user)).unwrap(), 900);
        let queue = eth_bridge::RequestsQueue::<Runtime>::get(0);
        assert_eq!(queue.len(), 1);
        let hash = queue[0];
        let OffchainRequest::Outgoing(request, retained_hash) =
            eth_bridge::Requests::<Runtime>::get(0, hash).unwrap()
        else {
            panic!("transfer was queued");
        };
        assert_eq!(hash, retained_hash);
        (request, hash)
    });
    // A valid extrinsic signature from a non-peer must not approve a request.
    let outsider =
        ext.execute_with(|| signed(approval(&request, request_hash, &peers[0]), &user, &user));
    assert!(validate(&executor, &wasm, &mut ext, outsider).is_err());
    for (index, peer) in peers.iter().enumerate() {
        let tx = ext.execute_with(|| signed(approval(&request, request_hash, peer), peer, peer));
        assert_eq!(apply(&executor, &wasm, &mut ext, tx), Ok(Ok(())));
        ext.execute_with(|| {
            assert_eq!(
                eth_bridge::RequestApprovers::<Runtime>::get(0, request_hash).len(),
                index + 1
            );
            assert_eq!(
                eth_bridge::RequestStatuses::<Runtime>::get(0, request_hash),
                Some(if index == 2 {
                    RequestStatus::ApprovalsReady
                } else {
                    RequestStatus::Pending
                })
            );
            assert_eq!(
                sp_io::storage::get(recovery::BRIDGE_HALT_STORAGE_KEY).as_deref(),
                Some(&[1][..])
            );
            assert!(bridge_types::recovery::completion().unwrap().is_some());
        });
    }

    let bridge = ext.execute_with(|| eth_bridge::BridgeAccount::<Runtime>::get(0).unwrap());
    let acknowledgement =
        ext.execute_with(|| withdrawal_acknowledgement(&bridge, &account(&user), request_hash));
    for peer in &peers {
        let tx = ext.execute_with(|| signed(acknowledgement.clone(), peer, peer));
        assert_eq!(apply(&executor, &wasm, &mut ext, tx), Ok(Ok(())));
    }
    ext.execute_with(|| {
        assert_eq!(
            eth_bridge::RequestStatuses::<Runtime>::get(0, request_hash),
            Some(RequestStatus::Done)
        );
        assert_eq!(Assets::free_balance(&PSWAP, &account(&user)).unwrap(), 900);
    });

    // Disposable aliases model retained requests at the seven exact policy
    // hashes. No chain quarantine markers are created for the local-only test.
    let blocked: Vec<_> = crate::bridge_local_quarantine::REQUESTS
        .iter()
        .map(|hash| H256::from_str(hash).unwrap())
        .collect();
    ext.execute_with(|| {
        for hash in &blocked {
            eth_bridge::Requests::<Runtime>::insert(
                0,
                hash,
                OffchainRequest::Outgoing(request.clone(), *hash),
            );
            eth_bridge::RequestStatuses::<Runtime>::insert(0, hash, RequestStatus::Pending);
            assert!(!bridge_types::recovery::hashi_quarantined(0u32, *hash));
        }
    });
    // The older runtime allowed fresh signatures for these synthetic pending
    // records. Spec 144 requires a canonical registration and its commitment.
    for hash in &blocked {
        let tx = ext.execute_with(|| {
            assert!(!eth_bridge::OutgoingSigningDigests::<Runtime>::contains_key(0, hash));
            signed(approval(&request, *hash, &peers[0]), &peers[0], &peers[0])
        });
        assert_eq!(
            validate(&executor, &wasm, &mut ext, tx).is_ok(),
            version.spec_version < 144,
            "uncommitted approval at {hash:x} under spec {}",
            version.spec_version
        );
    }
    // Confirm the exact scanner import is eligible before enabling the local
    // policy, so a rejection cannot be explained by the request's status.
    let blocked_withdrawal = blocked[0];
    let blocked_ack = ext
        .execute_with(|| withdrawal_acknowledgement(&bridge, &account(&user), blocked_withdrawal));
    ext.execute_with(|| {
        eth_bridge::RequestStatuses::<Runtime>::insert(
            0,
            blocked_withdrawal,
            RequestStatus::ApprovalsReady,
        );
    });
    let tx = ext.execute_with(|| signed(blocked_ack.clone(), &peers[0], &peers[0]));
    assert!(validate(&executor, &wasm, &mut ext, tx).is_ok());
    ext.register_extension(crate::bridge_local_quarantine::extension());
    let (offchain, _) = TestOffchainExt::new();
    ext.register_extension(OffchainWorkerExt::new(offchain));
    let tx = ext.execute_with(|| signed(blocked_ack, &peers[0], &peers[0]));
    assert!(validate(&executor, &wasm, &mut ext, tx).is_err());
    ext.execute_with(|| {
        assert_eq!(
            eth_bridge::RequestStatuses::<Runtime>::get(0, blocked_withdrawal),
            Some(RequestStatus::ApprovalsReady)
        );
        eth_bridge::RequestStatuses::<Runtime>::insert(
            0,
            blocked_withdrawal,
            RequestStatus::Pending,
        );
    });
    for hash in blocked {
        let tx =
            ext.execute_with(|| signed(approval(&request, hash, &peers[0]), &peers[0], &peers[0]));
        assert!(
            validate(&executor, &wasm, &mut ext, tx).is_err(),
            "local block missing for {hash:x}"
        );
        ext.execute_with(|| {
            assert!(eth_bridge::RequestApprovers::<Runtime>::get(0, hash).is_empty());
            assert!(sp_io::storage::get(&bridge_types::recovery::hashi_key(0u32, hash)).is_none());
        });
    }
}

/// Independent Solidity ABI oracle for the fixture's V3 receiveBySidechainAssetId.
/// The eight static words are followed by the single dynamic method-name string.
fn fixture_transfer_digest(hash: H256, sender: &AccountId) -> [u8; 32] {
    let mut words = [[0u8; 32]; 10];
    words[0][30..].copy_from_slice(&256u16.to_be_bytes());
    words[1][12..].fill(66); // address(this) from setup_with_commitments
    let asset: H256 = PSWAP.into();
    words[2].copy_from_slice(asset.as_bytes());
    words[3][31] = 100;
    words[4][12..].fill(86); // destination on Ethereum
    words[5][12..].copy_from_slice(&sender.encode()[..20]);
    words[6].copy_from_slice(hash.as_bytes());
    // words[7] is the SORA v2 bridge network identifier 0.
    let method = b"transferOwned";
    words[8][31] = method.len() as u8;
    words[9][..method.len()].copy_from_slice(method);
    let inner = sp_io::hashing::keccak_256(&words.concat());
    let mut personal = b"\x19Ethereum Signed Message:\n32".to_vec();
    personal.extend_from_slice(&inner);
    sp_io::hashing::keccak_256(&personal)
}

#[test]
#[ignore = "requires the independently pinned spec 144 release Wasm"]
fn spec144_outgoing_approval_digest_binds_v3_and_refuses_legacy_or_quarantined_requests() {
    let wasm = std::fs::read(std::env::var("SORA_OCW_ONLY_WASM").unwrap()).unwrap();
    let expected = H256::from_str(&std::env::var("SORA_OCW_ONLY_WASM_BLAKE2").unwrap()).unwrap();
    assert_eq!(H256(sp_io::hashing::blake2_256(&wasm)), expected);
    let executor = WasmExecutor::<crate::service::HostFunctions>::builder().build();
    let (mut ext, peers, user) = setup_with_public_policy(&wasm);
    let version = execute(&executor, &wasm, &mut ext, "Core_version", &[]);
    assert_eq!(
        sc_executor::RuntimeVersion::decode_all(&mut &version[..])
            .unwrap()
            .spec_version,
        144
    );
    let transfer = RuntimeCall::EthBridge(eth_bridge::Call::transfer_to_sidechain {
        asset_id: PSWAP,
        to: H160::repeat_byte(86),
        amount: 100,
        network_id: 0,
    });
    let tx = ext.execute_with(|| signed(transfer, &user, &user));
    assert_transfer_fee_is_funded(&executor, &wasm, &mut ext, &tx, &user);
    assert_eq!(apply(&executor, &wasm, &mut ext, tx), Ok(Ok(())));
    let hash = ext.execute_with(|| {
        *eth_bridge::RequestsQueue::<Runtime>::get(0)
            .last()
            .expect("registered outgoing transfer")
    });
    let digest = fixture_transfer_digest(hash, &account(&user));
    let input = (0u32, hash, account(&peers[0])).encode();
    let api = |ext: &mut sp_io::TestExternalities| {
        let raw = execute(
            &executor,
            &wasm,
            ext,
            "EthBridgeSigningApi_outgoing_approval_digest",
            &input,
        );
        Option::<[u8; 32]>::decode_all(&mut &raw[..]).unwrap()
    };
    assert_eq!(
        ext.execute_with(|| eth_bridge::OutgoingSigningDigests::<Runtime>::get(0, hash)),
        Some(digest)
    );
    assert_eq!(api(&mut ext), Some(digest));
    if let Some(path) = std::env::var_os("SORA_HASHI_RPC_FIXTURE") {
        // Export only changes produced by this disposable test; the operator's local
        // node builds its own public genesis and loads the separately pinned release Wasm.
        let keys = ext
            .overlayed_changes()
            .changes()
            .map(|(key, _)| key.clone())
            .collect::<Vec<_>>();
        let overlay = ext.execute_with(|| {
            keys.into_iter()
                .filter(|key| key != sp_core::storage::well_known_keys::CODE)
                .map(|key| {
                    let value =
                        sp_io::storage::get(&key).map(|value| sp_core::Bytes(value.to_vec()));
                    (sp_core::Bytes(key), value)
                })
                .collect::<std::collections::BTreeMap<_, _>>()
        });
        let inputs = peers
            .iter()
            .map(|key| {
                let peer = account(key);
                let input = (0u32, hash, &peer).encode();
                let raw = execute(
                    &executor,
                    &wasm,
                    &mut ext,
                    "EthBridgeSigningApi_outgoing_approval_digest",
                    &input,
                );
                assert_eq!(raw, Some(digest).encode());
                serde_json::json!({
                    "peer": sp_core::Bytes(peer.encode()),
                    "input": sp_core::Bytes(input),
                })
            })
            .collect::<Vec<_>>();
        let fixture = serde_json::json!({
            "format": 1,
            "codeHash": expected,
            "request": hash,
            "digest": sp_core::Bytes(digest.to_vec()),
            "inputs": inputs,
            "overlay": overlay,
        });
        std::fs::write(path, serde_json::to_vec_pretty(&fixture).unwrap()).unwrap();
    }
    let contract_key = network_key(b"BridgeContractAddress");
    ext.execute_with(|| sp_io::storage::set(&contract_key, &H160::repeat_byte(67).encode()));
    assert_eq!(api(&mut ext), None);
    ext.execute_with(|| sp_io::storage::set(&contract_key, &H160::repeat_byte(66).encode()));
    assert_eq!(api(&mut ext), Some(digest));

    let tombstone = bridge_types::recovery::hashi_key(0u32, hash);
    ext.execute_with(|| sp_io::storage::set(&tombstone, &[1]));
    assert_eq!(api(&mut ext), None);
    ext.execute_with(|| {
        sp_io::storage::clear(&tombstone);
        sp_io::storage::set(
            &network_key(b"BridgeSignatureVersions"),
            &eth_bridge::BridgeSignatureVersion::V2.encode(),
        );
    });
    assert_eq!(api(&mut ext), None);
    ext.execute_with(|| {
        sp_io::storage::set(
            &network_key(b"BridgeSignatureVersions"),
            &eth_bridge::BridgeSignatureVersion::V3.encode(),
        );
        eth_bridge::OutgoingSigningDigests::<Runtime>::remove(0, hash);
    });
    assert_eq!(api(&mut ext), None);
}
