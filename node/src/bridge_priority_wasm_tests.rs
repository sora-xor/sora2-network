//! Offline acceptance tests using a pinned runtime artifact, a real confirmed
//! Deposit receipt and proven asset/contract storage. Peers, signing keys, pool
//! and remaining chain state belong to the disposable mainnet test fixture.

use codec::{DecodeAll, Encode};
use common::recovery;
use framenode_runtime::{eth_bridge, Header, RuntimeCall, UncheckedExtrinsic};
use serde_json::{json, Value};
use sp_core::{
    offchain::{
        testing::{
            PendingRequest, TestOffchainExt, TestPersistentOffchainDB, TestTransactionPoolExt,
        },
        OffchainStorage, OffchainWorkerExt, TransactionPoolExt,
    },
    Bytes, H256,
};
use sp_keystore::{testing::MemoryKeystore, Keystore, KeystoreExt};
use sp_runtime::{offchain::STORAGE_PREFIX, traits::Header as _};
use std::{collections::BTreeSet, str::FromStr, sync::Arc};

fn recorded_bytes(value: &Value) -> Vec<u8> {
    serde_json::from_value::<Bytes>(value.clone()).unwrap().0
}

fn response(url: &str, method: &str, params: Value, result: Value) -> PendingRequest {
    let body = format!(r#"{{"jsonrpc":"2.0","method":"{method}","params":{params},"id":0}}"#);
    PendingRequest {
        method: "POST".to_owned(),
        uri: url.to_owned(),
        body: body.into_bytes(),
        headers: vec![("content-type".into(), "application/json".into())],
        sent: true,
        response: Some(
            serde_json::to_vec(&json!({"jsonrpc":"2.0", "id":0, "result":result})).unwrap(),
        ),
        ..Default::default()
    }
}

// A node discards the worker's on-chain overlay after each invocation. It
// retains local storage and submitted pool transactions across blocks.
fn execute_worker(
    executor: &sc_executor::WasmExecutor<crate::service::HostFunctions>,
    wasm: &[u8],
    ext: &mut sp_io::TestExternalities,
    header: &Header,
) {
    ext.execute_with(sp_io::storage::start_transaction);
    crate::ocw_only_halt_wasm_tests::execute(
        executor,
        wasm,
        ext,
        "OffchainWorkerApi_offchain_worker",
        &header.encode(),
    );
    ext.execute_with(sp_io::storage::rollback_transaction);
}

#[test]
#[ignore = "requires a pinned public receipt/storage fixture and published spec 142 Wasm"]
fn spec142_priority_pass_checks_the_receipt_and_submits_a_canonical_import_only_to_the_test_pool() {
    let _ = sc_cli::LoggerBuilder::new("").init();
    for history_offset in [-1_000, 1_000] {
        check_canonical_import(history_offset, ScanCase::Point);
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum ScanCase {
    Point,
    Confirmed,
    BeforeConfirmations,
    ReplacedReceipt,
    RegressedEthereumHead,
    ProviderCooldown,
    ProviderProbe,
    LargeProviderProbe,
    HistoricalWithdrawal,
    WalletBatch,
}

#[test]
#[ignore = "requires a pinned public receipt/storage fixture and published spec 142 Wasm"]
fn spec142_continuation_obeys_confirmations_and_rejects_a_replaced_receipt() {
    let _ = sc_cli::LoggerBuilder::new("").init();
    for case in [
        ScanCase::BeforeConfirmations,
        ScanCase::RegressedEthereumHead,
        ScanCase::ReplacedReceipt,
        ScanCase::Confirmed,
        ScanCase::ProviderCooldown,
        ScanCase::ProviderProbe,
        ScanCase::LargeProviderProbe,
    ] {
        check_canonical_import(-1000, case);
    }
}

#[test]
#[ignore = "requires the independently pinned spec 144 Wasm and public receipt/storage fixture"]
fn spec144_worker_authenticates_a_confirmed_deposit_and_rejects_replaced_or_early_receipts() {
    let executor = sc_executor::WasmExecutor::<crate::service::HostFunctions>::builder().build();
    for case in [
        ScanCase::Confirmed,
        ScanCase::ReplacedReceipt,
        ScanCase::BeforeConfirmations,
    ] {
        run_receipt_fixture(0, case, true, &executor);
    }
}

/// Extend the pinned receipt with a synthetic identical payment to the same disposable account.
/// This exercises two independent imports against the exact candidate Wasm.
#[test]
#[ignore = "requires the independently pinned spec 144 Wasm and public receipt/storage fixture"]
fn spec144_batch_deposit_quorum_credits_each_receipt_log_once() {
    let executor = sc_executor::WasmExecutor::<crate::service::HostFunctions>::builder().build();
    run_receipt_fixture(0, ScanCase::WalletBatch, true, &executor);
}

#[test]
#[ignore = "requires the independently pinned spec 144 Wasm"]
fn spec144_backfills_both_paid_hashi_withdrawals_through_quorum() {
    let cases: [Value; 2] = serde_json::from_str(include_str!(
        "test-data/paid-hashi-withdrawals-spec142.json"
    ))
    .unwrap();
    let executor = sc_executor::WasmExecutor::<crate::service::HostFunctions>::builder().build();
    let payments = [
        (
            "0x7e0869e4ac5c747ede0a3f0274e1ee82d4626e3f48768d1ebcbd9523fef77b94",
            "0x366e892a3866cc4ef5ca33ff37e7b1b0792f9a582d8e9947bc81d0a2dc0b1d43",
        ),
        (
            "0x928376233a160f5773b472be734bbfead25c409ceb168795f8c74319ba9f4f92",
            "0x96ce35ccb0e8abdf856ae57d82bd1e4bbbb3633da2425fc9e2071c325d0600b4",
        ),
    ];
    for (fixture, (request, transaction)) in cases.into_iter().zip(payments) {
        assert_eq!(fixture["outgoingHash"], request);
        assert_eq!(fixture["log"]["data"], request);
        assert_eq!(fixture["receipt"]["transactionHash"], transaction);
        assert_eq!(fixture["receipt"]["status"], "0x1");
        assert_eq!(
            fixture["log"]["address"],
            "0x313416870a4da6f12505a550b67bb73c8e21d5d3"
        );
        assert_eq!(
            fixture["nativeHash"],
            "0xf4faf3f433df86ea0ef63eefe5362e475a245e085b951ffd3b1c9c272d7e7981"
        );
        check_recorded_event(&fixture, 1, ScanCase::HistoricalWithdrawal, true, &executor);
    }
}

fn check_canonical_import(history_offset: i64, case: ScanCase) {
    let executor = sc_executor::WasmExecutor::<crate::service::HostFunctions>::builder().build();
    run_receipt_fixture(history_offset, case, false, &executor);
}

fn run_receipt_fixture(
    history_offset: i64,
    case: ScanCase,
    candidate: bool,
    executor: &sc_executor::WasmExecutor<crate::service::HostFunctions>,
) {
    let path =
        std::env::var("SORA_HASHI_PRIORITY_FIXTURE").expect("path to reviewed offline fixture");
    let data = std::fs::read(path).unwrap();
    let pin = H256::from_str(
        &std::env::var("SORA_HASHI_PRIORITY_FIXTURE_SHA256")
            .expect("independently checked fixture SHA-256"),
    )
    .unwrap();
    assert_eq!(H256(sp_io::hashing::sha2_256(&data)), pin);
    let fixture: Value = serde_json::from_slice(&data).unwrap();
    check_recorded_event(&fixture, history_offset, case, candidate, executor);
}

fn check_recorded_event(
    fixture: &Value,
    history_offset: i64,
    case: ScanCase,
    candidate: bool,
    executor: &sc_executor::WasmExecutor<crate::service::HostFunctions>,
) {
    let recorded_header: Header = serde_json::from_value(fixture["header"].clone()).unwrap();
    assert_eq!(
        recorded_header.hash(),
        serde_json::from_value::<H256>(fixture["nativeHash"].clone()).unwrap()
    );
    let keys: Vec<_> = fixture["storage"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| recorded_bytes(&row["key"]))
        .collect();
    let nodes: BTreeSet<_> = fixture["proof"]
        .as_array()
        .unwrap()
        .iter()
        .map(recorded_bytes)
        .collect();
    let values = sp_state_machine::read_proof_check::<sp_core::Blake2Hasher, _>(
        *recorded_header.state_root(),
        DecodeAll::decode_all(&mut &nodes.encode()[..]).unwrap(),
        &keys,
    )
    .unwrap();
    let wasm = std::fs::read(std::env::var("SORA_OCW_ONLY_WASM").unwrap()).unwrap();
    let expected_code = if candidate {
        H256::from_str(
            &std::env::var("SORA_OCW_ONLY_WASM_BLAKE2")
                .expect("independently sealed candidate digest"),
        )
        .unwrap()
    } else {
        H256::from_str("d601b781566850086b9341552bcde75b43902665a01fc94897da2adf3cac9a26").unwrap()
    };
    assert_eq!(H256(sp_io::hashing::blake2_256(&wasm)), expected_code);
    let (mut ext, peers, user) = if candidate {
        crate::ocw_only_halt_wasm_tests::setup_with_public_policy(&wasm)
    } else {
        crate::ocw_only_halt_wasm_tests::setup(&wasm)
    };
    let (acknowledgement, guardian, parent) = ext.execute_with(|| {
        for (entry, key) in fixture["storage"].as_array().unwrap().iter().zip(&keys) {
            let actual = values[key].as_ref().unwrap();
            assert_eq!(*actual, recorded_bytes(&entry["value"]));
            sp_io::storage::set(key, actual);
        }
        // A real node retains predecessor hashes for the mortal signature. Build
        // the corresponding local fixture header instead of borrowing a live hash.
        let now = *recorded_header.number();
        let era = sp_runtime::generic::Era::mortal(
            u64::from(framenode_runtime::BlockHashCount::get()),
            u64::from(now - 1),
        );
        let birth = u32::try_from(era.birth(u64::from(now))).unwrap();
        assert_eq!(birth, now - 1);
        let previous_root =
            H256::from_slice(&sp_io::storage::root(sp_core::storage::StateVersion::V1));
        let parent = Header::new(
            birth,
            H256::zero(),
            previous_root,
            H256::zero(),
            Default::default(),
        )
        .hash();
        frame_system::BlockHash::<framenode_runtime::Runtime>::insert(birth, parent);
        framenode_runtime::System::set_block_number(now);
        let completion = bridge_types::recovery::completion().unwrap().unwrap();
        let acknowledgement = bridge_types::recovery::RecoveryAcknowledgement::new(
            recovery::GENESIS_HASH,
            &completion,
        );
        (
            acknowledgement,
            common::bridge_halt::latest_guardian_halt()
                .unwrap()
                .unwrap(),
            parent,
        )
    });
    // Execute against the disposable state under its own header. The public
    // header authenticates the copied registry fields and is never presented
    // as the state root of this local signer fixture.
    let local_root = ext.execute_with(|| {
        H256::from_slice(&sp_io::storage::root(sp_core::storage::StateVersion::V1))
    });
    let header = Header::new(
        *recorded_header.number(),
        H256::zero(),
        local_root,
        parent,
        Default::default(),
    );
    assert_ne!(header.hash(), recorded_header.hash());
    let keystore = MemoryKeystore::new();
    // This publicly documented disposable seed matches the fixture peer initialized by setup().
    let signer = keystore
        .ecdsa_generate_new(
            eth_bridge::KEY_TYPE,
            Some(&format!("0x{}", "51".repeat(32))),
        )
        .unwrap();
    assert_eq!(signer, sp_core::Pair::public(&peers[0]));
    let native_url = "http://native.invalid";
    let ethereum_url = "http://ethereum.invalid";
    let target = fixture["ethereumBlock"].as_u64().unwrap();
    let history = target.checked_add_signed(history_offset).unwrap();
    let cursor = eth_bridge::eth_scan_cursor_key(0);
    let mut db = TestPersistentOffchainDB::new();
    for (key, value) in [
        (
            eth_bridge::STORAGE_NETWORK_IDS_KEY,
            BTreeSet::from([0u32]).encode(),
        ),
        (
            eth_bridge::STORAGE_PEER_MARKER_KEY,
            signer.0.to_vec().encode(),
        ),
        (
            eth_bridge::STORAGE_RESUMED_AFTER_HALT_KEY,
            guardian.encode(),
        ),
        (
            bridge_types::recovery::RECOVERY_ACK_STORAGE_KEY,
            acknowledgement.encode(),
        ),
        (
            eth_bridge::STORAGE_SUB_TO_HANDLE_FROM_HEIGHT_KEY,
            (header.number() + 1).encode(),
        ),
        (eth_bridge::STORAGE_SUB_NODE_URL_KEY, native_url.encode()),
        (
            b"eth-bridge-ocw::node-params-0",
            (ethereum_url, Option::<String>::None).encode(),
        ),
        (cursor.as_slice(), history.encode()),
    ] {
        db.set(STORAGE_PREFIX, key, &value);
    }

    let withdrawal_page_key = format!(
        "eth-bridge-ocw::withdrawal-backfill-v1-0-{}",
        fixture["log"]["address"]
            .as_str()
            .unwrap()
            .trim_start_matches("0x")
    );
    if case == ScanCase::HistoricalWithdrawal {
        // This is the persisted page after seven ordinary scan passes. The
        // next worker pass must read history without moving its live cursor.
        let page = (Some(target), None::<u64>, 4096u64, 32u8, 0u8).encode();
        db.set(STORAGE_PREFIX, withdrawal_page_key.as_bytes(), &page);
    }
    let (points, boundary) = if case == ScanCase::Point {
        (vec![target], None)
    } else {
        (Vec::new(), Some(target - 1))
    };
    let plan = crate::bridge_priority_scan::PriorityScanPlan::from_manifest(
        H256::repeat_byte(7),
        points,
        boundary,
    )
    .unwrap();
    let requested = match case {
        ScanCase::ProviderCooldown => 2u64,
        ScanCase::ProviderProbe => 4,
        ScanCase::LargeProviderProbe => 30,
        _ => 1,
    };
    if matches!(
        case,
        ScanCase::ProviderCooldown | ScanCase::ProviderProbe | ScanCase::LargeProviderProbe
    ) {
        // Model the scoped state produced by an earlier runtime provider-limit response.
        // A fresh Wasm invocation must use the small span before the deadline and
        // perform exactly one doubled probe when its own retry timer expires.
        let old = plan.begin(&mut db, history).unwrap().unwrap();
        let ceiling = if case == ScanCase::LargeProviderProbe {
            15
        } else {
            2
        };
        let retry_after = if case != ScanCase::ProviderCooldown {
            0
        } else {
            u64::MAX
        };
        plan.finish_continuous(
            &mut db,
            &old,
            None,
            Some(ceiling),
            Some(Some((ceiling, retry_after))),
        )
        .unwrap();
        assert!(plan.begin(&mut db, history).unwrap().is_none());
    }
    let observation = plan.clone();
    let progress_key = plan.progress_key().to_vec();
    let passes =
        crate::guardian_halt::worker_guard::WorkerPasses::new((!candidate).then_some(plan));
    let (offchain, state) = TestOffchainExt::new();
    let (pool, pool_state) = TestTransactionPoolExt::new();
    ext.register_extension(passes.test_extension(db.clone()));
    ext.register_extension(OffchainWorkerExt::new(offchain));
    ext.register_extension(TransactionPoolExt::new(pool));
    ext.register_extension(KeystoreExt(Arc::new(keystore)));
    ext.register_extension(crate::bridge_local_quarantine::extension());
    let mut log = fixture["log"].clone();
    let mut receipt = fixture["receipt"].clone();
    let mut page = vec![log.clone()];
    if case == ScanCase::WalletBatch {
        use sp_core::Pair;
        use sp_runtime::traits::IdentifyAccount;
        let recipient = sp_runtime::MultiSigner::from(peers[1].public()).into_account();
        let tx = json!(H256::repeat_byte(0xad));
        let mut data = recorded_bytes(&log["data"]);
        data[..32].copy_from_slice(&recipient.encode());
        log["data"] = json!(Bytes(data));
        log["transactionHash"] = tx.clone();
        receipt["transactionHash"] = tx.clone();
        let logs = receipt["logs"].as_array_mut().unwrap();
        assert_eq!(
            logs.len(),
            2,
            "the reference receipt contains ERC20 Transfer then Deposit"
        );
        logs[0]["transactionHash"] = tx;
        logs[1] = log.clone();
        let mut second = log.clone();
        let first_index = u64::from_str_radix(
            log["logIndex"].as_str().unwrap().trim_start_matches("0x"),
            16,
        )
        .unwrap();
        second["logIndex"] = json!(format!("{:#x}", first_index + 1));
        logs.push(second.clone());
        page = vec![log.clone(), second];
    }
    let log = &log;
    let receipt = &receipt;
    assert_eq!(receipt["transactionHash"], log["transactionHash"]);
    let eth_height = match case {
        ScanCase::Point => target + 10_000,
        ScanCase::BeforeConfirmations => target + 29,
        ScanCase::RegressedEthereumHead => target - 1,
        ScanCase::ProviderCooldown | ScanCase::ProviderProbe | ScanCase::LargeProviderProbe => {
            target + 70
        }
        _ => target + 30,
    };
    let topics = if candidate {
        json!([[log["topics"][0], eth_bridge::WITHDRAWAL_TOPIC]])
    } else {
        log["topics"].clone()
    };
    let filter = json!([{"address":log["address"],"fromBlock":log["blockNumber"],"toBlock":format!("{:#x}",target + requested - 1),"topics":topics}]);
    let filter = if case == ScanCase::HistoricalWithdrawal {
        json!([{"address":log["address"], "fromBlock":format!("{:#x}", target - 4095), "toBlock":log["blockNumber"], "topics":log["topics"]}])
    } else {
        filter
    };
    let mut expected = vec![
        response(
            native_url,
            "chain_getFinalizedHead",
            Value::Null,
            json!(header.hash()),
        ),
        response(
            native_url,
            "chain_getHeader",
            json!([header.hash()]),
            json!({"number":format!("{:#x}",header.number())}),
        ),
        response(
            ethereum_url,
            "eth_blockNumber",
            Value::Null,
            json!(format!("{eth_height:#x}")),
        ),
    ];
    if eth_height >= target + 30 {
        let mut observed = receipt.clone();
        if case == ScanCase::ReplacedReceipt {
            observed["blockHash"] = json!(H256::repeat_byte(97));
        }
        expected.push(response(
            ethereum_url,
            "eth_getLogs",
            filter.clone(),
            json!(page),
        ));
        expected.push(response(
            ethereum_url,
            "eth_getTransactionReceipt",
            json!([log["transactionHash"]]),
            observed,
        ));
    }
    for request in expected {
        state.write().expect_request(request);
    }

    if candidate
        && matches!(
            case,
            ScanCase::Confirmed | ScanCase::WalletBatch | ScanCase::HistoricalWithdrawal
        )
    {
        let raw = crate::ocw_only_halt_wasm_tests::execute(
            executor,
            &wasm,
            &mut ext,
            "Core_version",
            &[],
        );
        assert_eq!(
            sc_executor::RuntimeVersion::decode_all(&mut &raw[..])
                .unwrap()
                .spec_version,
            144
        );
    }
    execute_worker(executor, &wasm, &mut ext, &header);
    assert_eq!(
        OffchainStorage::get(&db, STORAGE_PREFIX, &cursor),
        Some(
            (history
                + u64::from(
                    candidate && matches!(case, ScanCase::Confirmed | ScanCase::WalletBatch)
                ))
            .encode()
        )
    );
    let metric = |key: &[u8]| {
        OffchainStorage::get(&db, STORAGE_PREFIX, key)
            .and_then(|bytes| u64::decode_all(&mut &bytes[..]).ok())
    };
    assert_eq!(
        metric(eth_bridge::STORAGE_LOCAL_SIGNING_KEY_READY_KEY),
        Some(1),
        "fixture key lookup"
    );
    assert_eq!(
        metric(eth_bridge::STORAGE_BOOTSTRAP_READY_KEY),
        Some(1),
        "fixture marker, membership and primary cursor"
    );
    if candidate {
        assert!(OffchainStorage::get(&db, STORAGE_PREFIX, &progress_key).is_none());
    } else if case == ScanCase::Point {
        assert!(OffchainStorage::get(&db, STORAGE_PREFIX, &progress_key).is_some());
    } else {
        assert_eq!(
            observation.continuation_height(&db),
            Some(
                target
                    + if matches!(
                        case,
                        ScanCase::Confirmed
                            | ScanCase::ProviderCooldown
                            | ScanCase::ProviderProbe
                            | ScanCase::LargeProviderProbe
                    ) {
                        requested
                    } else {
                        0
                    }
            )
        );
    }
    assert_eq!(
        metric(b"eth-bridge-ocw::local-peer-ready-0"),
        Some(1),
        "finalized native HTTP and enrolled network peer"
    );
    assert_eq!(
        metric(b"eth-bridge-ocw::eth-height-0"),
        Some(eth_height),
        "Ethereum height HTTP"
    );
    // The mock HTTP state reports any unused expected requests when the fixture drops.
    let pending = pool_state.read();
    if case == ScanCase::WalletBatch {
        assert_eq!(
            pending.transactions.len(),
            2,
            "one worker proposal per payment"
        );
        let transactions = pending
            .transactions
            .iter()
            .map(|bytes| UncheckedExtrinsic::decode_all(&mut &bytes[..]).unwrap())
            .collect::<Vec<_>>();
        drop(pending);
        settle_wallet_batch(
            executor,
            &wasm,
            &mut ext,
            &peers,
            &user,
            fixture,
            log,
            transactions,
        );
        return;
    }
    if !matches!(
        case,
        ScanCase::HistoricalWithdrawal
            | ScanCase::Point
            | ScanCase::Confirmed
            | ScanCase::ProviderCooldown
            | ScanCase::ProviderProbe
            | ScanCase::LargeProviderProbe
    ) {
        assert!(pending.transactions.is_empty());
        return;
    }
    assert_eq!(pending.transactions.len(), 1);
    let xt = UncheckedExtrinsic::decode_all(&mut &pending.transactions[0][..]).unwrap();
    let sp_runtime::generic::Preamble::Signed(who, signature, extra) = &xt.preamble else {
        panic!("expected a signed Hashi proposal");
    };
    if candidate {
        use sp_runtime::traits::{IdentifyAccount, Verify};
        assert_eq!(who, &sp_runtime::MultiSigner::from(signer).into_account());
        ext.execute_with(|| {
            let payload =
                framenode_runtime::SignedPayload::new(xt.function.clone(), extra.clone()).unwrap();
            assert!(payload.using_encoded(|bytes| signature.verify(bytes, who)));
        });
    }
    if case == ScanCase::HistoricalWithdrawal {
        use eth_bridge::requests::{IncomingRequest, RequestStatus};
        use framenode_runtime::Runtime;
        let hash: H256 = serde_json::from_value(fixture["outgoingHash"].clone()).unwrap();
        let status = || eth_bridge::RequestStatuses::<Runtime>::get(0, hash);
        assert_eq!(
            ext.execute_with(status),
            Some(RequestStatus::ApprovalsReady)
        );
        let RuntimeCall::BridgeMultisig(bridge_multisig::Call::as_multi { call, .. }) =
            &xt.function
        else {
            panic!("expected threshold acknowledgment");
        };
        let RuntimeCall::EthBridge(eth_bridge::Call::import_incoming_request {
            load_incoming_request,
            incoming_request_result: Ok(IncomingRequest::MarkAsDone(mark)),
        }) = RuntimeCall::decode_all(&mut call.as_slice()).unwrap()
        else {
            panic!("expected a paid-withdrawal acknowledgment");
        };
        assert_eq!(mark.outgoing_request_hash, hash);
        assert_eq!(mark.initial_request_hash, load_incoming_request.hash());
        assert_eq!(mark.at_height, target);
        let timepoint = framenode_runtime::BridgeMultisig::sidechain_timepoint(
            target,
            u32::from_str_radix(
                log["transactionIndex"]
                    .as_str()
                    .unwrap()
                    .strip_prefix("0x")
                    .unwrap(),
                16,
            )
            .unwrap(),
        );
        assert_eq!(mark.timepoint, timepoint);
        let call = xt.function.clone();
        drop(pending);
        assert_eq!(
            crate::ocw_only_halt_wasm_tests::apply(executor, &wasm, &mut ext, xt),
            Ok(Ok(()))
        );
        assert_eq!(
            ext.execute_with(status),
            Some(RequestStatus::ApprovalsReady)
        );
        for peer in &peers[1..] {
            let tx = ext
                .execute_with(|| crate::ocw_only_halt_wasm_tests::signed(call.clone(), peer, peer));
            assert_eq!(
                crate::ocw_only_halt_wasm_tests::apply(executor, &wasm, &mut ext, tx),
                Ok(Ok(()))
            );
        }
        assert_eq!(ext.execute_with(status), Some(RequestStatus::Done));
        // Revisit the same historical page after settlement. A completed
        // outgoing cannot produce another receipt request or signed proposal,
        // even for a worker with no memory of its first submission.
        db.remove(STORAGE_PREFIX, eth_bridge::STORAGE_PENDING_TRANSACTIONS_KEY);
        db.set(
            STORAGE_PREFIX,
            withdrawal_page_key.as_bytes(),
            &(Some(target), None::<u64>, 4096u64, 32u8, 0u8).encode(),
        );
        let root = ext.execute_with(|| {
            H256::from_slice(&sp_io::storage::root(sp_core::storage::StateVersion::V1))
        });
        let replay = Header::new(
            *header.number(),
            H256::zero(),
            root,
            *header.parent_hash(),
            Default::default(),
        );
        // The first backfill also scheduled a pending-multisig check. Let the
        // normal worker spend that turn before it revisits the historical page.
        for read_page in [false, true] {
            for request in [
                response(
                    native_url,
                    "chain_getFinalizedHead",
                    Value::Null,
                    json!(replay.hash()),
                ),
                response(
                    native_url,
                    "chain_getHeader",
                    json!([replay.hash()]),
                    json!({"number":format!("{:#x}", replay.number())}),
                ),
                response(
                    ethereum_url,
                    "eth_blockNumber",
                    Value::Null,
                    json!(format!("{eth_height:#x}")),
                ),
            ] {
                state.write().expect_request(request);
            }
            if read_page {
                state.write().expect_request(response(
                    ethereum_url,
                    "eth_getLogs",
                    filter.clone(),
                    json!([log]),
                ));
            }
            execute_worker(executor, &wasm, &mut ext, &replay);
        }
        assert_eq!(pool_state.read().transactions.len(), 1);
        assert_eq!(ext.execute_with(status), Some(RequestStatus::Done));
        assert_eq!(
            OffchainStorage::get(&db, STORAGE_PREFIX, &cursor),
            Some(history.encode())
        );
        return;
    }
    let RuntimeCall::BridgeMultisig(bridge_multisig::Call::as_multi { call, .. }) = xt.function
    else {
        panic!("expected the ordinary multisig proposal")
    };
    let RuntimeCall::EthBridge(eth_bridge::Call::import_incoming_request {
        load_incoming_request,
        incoming_request_result,
    }) = RuntimeCall::decode_all(&mut call.as_slice()).unwrap()
    else {
        panic!("expected authenticated deposit import")
    };
    let transfer = match incoming_request_result.unwrap() {
        eth_bridge::requests::IncomingRequest::Transfer(transfer) => transfer,
        _ => panic!("expected transfer"),
    };
    assert_eq!(
        load_incoming_request.hash(),
        serde_json::from_value(log["transactionHash"].clone()).unwrap()
    );
    assert_eq!(
        transfer.from,
        serde_json::from_value(receipt["from"].clone()).unwrap()
    );
    let expected = &fixture["expectedTransfer"];
    assert_eq!(transfer.to.encode(), recorded_bytes(&expected["recipient"]));
    assert_eq!(
        transfer.asset_id.encode(),
        recorded_bytes(&expected["asset"])
    );
    assert_eq!(
        transfer.amount,
        expected["amount"]
            .as_str()
            .unwrap()
            .parse::<u128>()
            .unwrap()
    );
}

fn settle_wallet_batch(
    executor: &sc_executor::WasmExecutor<crate::service::HostFunctions>,
    wasm: &[u8],
    ext: &mut sp_io::TestExternalities,
    peers: &[sp_core::ecdsa::Pair],
    user: &sp_core::ecdsa::Pair,
    fixture: &Value,
    log: &Value,
    transactions: Vec<UncheckedExtrinsic>,
) {
    use crate::ocw_only_halt_wasm_tests::{apply, signed};
    use common::{AssetInfoProvider, AssetRegulator};
    use eth_bridge::requests::{
        DepositPosition, IncomingRequest, IncomingTransactionRequestKind, LoadIncomingRequest,
        OffchainRequest, RequestStatus,
    };
    use framenode_runtime::{AccountId, AssetId, Assets, BridgeProxy, Permissions, Runtime};
    use sp_core::Pair;
    use sp_runtime::traits::IdentifyAccount;

    let raw: H256 = serde_json::from_value(log["transactionHash"].clone()).unwrap();
    let who = sp_runtime::MultiSigner::from(peers[1].public()).into_account();
    let asset =
        AssetId::decode_all(&mut &recorded_bytes(&fixture["expectedTransfer"]["asset"])[..])
            .unwrap();
    let amount: u128 = fixture["expectedTransfer"]["amount"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let network = bridge_types::GenericNetworkId::EVMLegacy(0);
    let keys = [raw, eth_bridge::requests::deposit_log_key(raw, 2)];
    let balances = || {
        (
            Assets::free_balance(&asset, &who).unwrap(),
            Assets::total_issuance(&asset).unwrap(),
            BridgeProxy::locked_assets(network, asset),
        )
    };
    let before = ext.execute_with(|| {
        // The pinned proof supplies asset metadata and registry mappings. Complete
        // the disposable genesis fixture with a local owner and bridge mint permission.
        let bridge = eth_bridge::BridgeAccount::<Runtime>::get(0).unwrap();
        framenode_runtime::assets::AssetOwners::<Runtime>::insert(asset, &bridge);
        <Permissions as AssetRegulator<AccountId, AssetId>>::assign_permission(
            &bridge,
            &asset,
            &common::permissions::MINT,
        )
        .unwrap();
        balances()
    });
    let public = RuntimeCall::EthBridge(eth_bridge::Call::request_from_sidechain {
        eth_tx_hash: raw,
        kind: IncomingTransactionRequestKind::TransferAt(2).into(),
        network_id: 0,
    });
    let hint = ext.execute_with(|| signed(public, user, user));
    assert_eq!(apply(executor, wasm, ext, hint), Ok(Ok(())));
    let mut calls = Vec::new();
    for (i, xt) in transactions.into_iter().enumerate() {
        let wrapped = xt.function.clone();
        let RuntimeCall::BridgeMultisig(bridge_multisig::Call::as_multi { call, .. }) = &wrapped
        else {
            panic!("expected a worker multisig proposal");
        };
        let RuntimeCall::EthBridge(eth_bridge::Call::import_incoming_request {
            load_incoming_request,
            incoming_request_result: Ok(incoming),
        }) = RuntimeCall::decode_all(&mut call.as_slice()).unwrap()
        else {
            panic!("expected a canonical import");
        };
        let pos = DepositPosition {
            first: 1,
            index: i as u32 + 1,
        };
        assert!(
            matches!(&load_incoming_request, LoadIncomingRequest::DepositLog(_, actual) if *actual == pos)
        );
        assert!(
            matches!(&incoming, IncomingRequest::DepositLog(row, actual) if *actual == pos && row.tx_hash == raw && row.to == who && row.asset_id == asset && row.amount == amount)
        );
        assert_eq!(load_incoming_request.hash(), keys[i]);
        let native = OffchainRequest::incoming(incoming).hash();
        assert_eq!(apply(executor, wasm, ext, xt), Ok(Ok(())));
        assert_eq!(ext.execute_with(balances), before);
        calls.push((wrapped, keys[i], native));
    }
    let mut credited = 0;
    for (wrapped, key, native) in calls.iter().rev() {
        for (i, peer) in peers[1..].iter().enumerate() {
            let vote = ext.execute_with(|| signed(wrapped.clone(), peer, peer));
            assert_eq!(apply(executor, wasm, ext, vote), Ok(Ok(())));
            if i == 0 {
                assert_eq!(
                    ext.execute_with(balances),
                    (
                        before.0 + credited,
                        before.1 + credited,
                        before.2 + credited
                    )
                );
            }
        }
        credited += amount;
        assert_eq!(
            ext.execute_with(balances),
            (
                before.0 + credited,
                before.1 + credited,
                before.2 + credited
            )
        );
        ext.execute_with(|| {
            assert_eq!(eth_bridge::DepositFirstLog::<Runtime>::get(0, raw), Some(1));
            assert_eq!(
                eth_bridge::LoadToIncomingRequestHash::<Runtime>::get(0, key),
                *native
            );
            assert_eq!(
                eth_bridge::RequestStatuses::<Runtime>::get(0, native),
                Some(RequestStatus::Done)
            );
            assert_eq!(BridgeProxy::sender(network, key), Some(who.clone()));
            let row = BridgeProxy::transactions((network, who.clone()), key).unwrap();
            assert_eq!(row.asset_id(), &asset);
            assert_eq!(row.amount(), amount);
            assert_eq!(row.status(), bridge_types::types::MessageStatus::Done);
            let from: sp_core::H160 =
                serde_json::from_value(fixture["receipt"]["from"].clone()).unwrap();
            assert_eq!(row.source(), &bridge_types::GenericAccount::EVM(from));
        });
        let duplicate = ext.execute_with(|| signed(wrapped.clone(), &peers[0], &peers[0]));
        assert_ne!(apply(executor, wasm, ext, duplicate), Ok(Ok(())));
    }
    assert_eq!(
        ext.execute_with(balances),
        (
            before.0 + 2 * amount,
            before.1 + 2 * amount,
            before.2 + 2 * amount
        )
    );
}
