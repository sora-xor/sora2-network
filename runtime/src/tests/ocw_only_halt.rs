//! Consensus bridge operations ignore emergency/legacy halt markers after coherent recovery.

use crate::{
    AccountId, Balances, BridgeMultisig, Runtime, RuntimeCall, Signature, SignedExtra, System,
    UncheckedExtrinsic,
};
use codec::Encode;
use common::recovery;
use frame_support::traits::Currency;
use sp_core::{ecdsa, Pair, H256};
use sp_runtime::{generic::Era, traits::IdentifyAccount, MultiSigner};

pub(super) fn keys() -> Vec<ecdsa::Pair> {
    [81u8, 82, 83]
        .into_iter()
        .map(|byte| ecdsa::Pair::from_seed(&[byte; 32]))
        .collect()
}
pub(super) fn account(key: &ecdsa::Pair) -> AccountId {
    MultiSigner::Ecdsa(key.public()).into_account()
}

pub(super) fn policy() -> recovery::RecoveryPolicy {
    recovery::RecoveryPolicy {
        format_version: 2,
        checkpoint_hash: recovery::CHECKPOINT_HASH,
        checkpoint_state_root: recovery::CHECKPOINT_STATE_ROOT,
        replacements: vec![],
        council: vec![AccountId::new([91; 32])],
        chunk_hashes: vec![[3; 32]],
        audit_chunk_hashes: vec![[4; 32]],
        authorization_domain: recovery::RecoveryDomain::public_fixture(),
        evidence_commitment: [6; 32],
        terminal_audit_commitment: [7; 32],
    }
}

pub(super) fn setup(policy: &recovery::RecoveryPolicy) -> (Vec<ecdsa::Pair>, AccountId) {
    System::set_block_number(recovery::CHECKPOINT_NUMBER + 100);
    frame_system::BlockHash::<Runtime>::insert(0, H256(recovery::GENESIS_HASH));
    let keys = keys();
    let mut peers: Vec<_> = keys.iter().map(account).collect();
    peers.sort();
    for peer in &peers {
        let _ = Balances::make_free_balance_be(peer, common::balance!(100));
    }
    let bridge = BridgeMultisig::register_multisig_inner(peers[0].clone(), peers.clone()).unwrap();
    eth_bridge::Peers::<Runtime>::insert(
        0,
        peers.into_iter().collect::<std::collections::BTreeSet<_>>(),
    );
    eth_bridge::BridgeAccount::<Runtime>::insert(0, &bridge);
    let commitment = policy.commitment();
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
        &(commitment, policy.terminal_audit_commitment, 1u32).encode(),
    );
    sp_io::storage::set(recovery::INCOMING_AUDIT_PENDING_KEY, &0u32.encode());
    sp_io::storage::set(recovery::BRIDGE_HALT_STORAGE_KEY, &[1]);
    for key in recovery::TRANSIENT_CONTEXT_KEYS {
        sp_io::storage::clear(key);
    }
    (keys, bridge)
}

pub(super) fn signed(call: RuntimeCall, key: &ecdsa::Pair) -> UncheckedExtrinsic {
    let who = account(key);
    let extra: SignedExtra = (
        frame_system::AuthorizeCall::new(),
        frame_system::CheckSpecVersion::<Runtime>::new(),
        frame_system::CheckTxVersion::<Runtime>::new(),
        frame_system::CheckGenesis::<Runtime>::new(),
        frame_system::CheckEra::<Runtime>::from(Era::Immortal),
        frame_system::CheckNonce::<Runtime>::from(System::account_nonce(&who)),
        frame_system::CheckWeight::<Runtime>::new(),
        crate::charge_tx_payment_extension(),
    );
    let payload = crate::SignedPayload::new(call.clone(), extra.clone()).unwrap();
    let signature = payload.using_encoded(|payload| key.sign(payload));
    UncheckedExtrinsic::new_signed(call, who, Signature::Ecdsa(signature), extra)
}

#[cfg(test)]
mod retained_retry_admission {
    use super::*;
    use frame_support::traits::Hooks;
    use frame_support::weights::Weight;
    use sp_core::offchain::{testing::PendingRequest, StorageKind};
    use sp_core::{crypto::KeyTypeId, ed25519, sr25519};
    use sp_keystore::{Error as KeystoreError, Keystore, KeystoreExt};
    use std::{collections::BTreeMap, str::FromStr};

    // Bootstrap discovers the peer by public key. Any attempt to sign or
    // access a different key type fails the test.
    struct PublicPeerOnly(ecdsa::Public);

    macro_rules! deny_key_access {
    ($(fn $name:ident($($arg:ident: $ty:ty),*) -> $result:ty;)*) => {
        $(fn $name(&self, $($arg: $ty),*) -> $result {
            $(let _ = $arg;)*
            panic!("rejected retry accessed keystore: {}", stringify!($name));
        })*
    };
}

    impl Keystore for PublicPeerOnly {
        fn ecdsa_public_keys(&self, key_type: KeyTypeId) -> Vec<ecdsa::Public> {
            assert_eq!(key_type, eth_bridge::KEY_TYPE);
            vec![self.0]
        }
        deny_key_access! {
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
            fn ecdsa_sign_prehashed(key_type: KeyTypeId, public: &ecdsa::Public, msg: &[u8; 32]) -> Result<Option<ecdsa::Signature>, KeystoreError>;
            fn insert(key_type: KeyTypeId, suri: &str, public: &[u8]) -> Result<(), ()>;
            fn keys(key_type: KeyTypeId) -> Result<Vec<Vec<u8>>, KeystoreError>;
            fn has_keys(public_keys: &[(Vec<u8>, KeyTypeId)]) -> bool;
        }
    }

    #[test]
    fn unrecognized_retained_runtime_calls_are_retired_without_signing_or_submission() {
        let mut ext = sp_io::TestExternalities::default();
        let (offchain, rpc) = sp_runtime::offchain::testing::TestOffchainExt::new();
        let (pool, pool_state) = sp_runtime::offchain::testing::TestTransactionPoolExt::new();
        ext.register_extension(sp_core::offchain::OffchainDbExt::new(offchain.clone()));
        ext.register_extension(sp_core::offchain::OffchainWorkerExt::new(offchain));
        ext.register_extension(sp_core::offchain::TransactionPoolExt::new(pool));
        let peer = keys().remove(0);
        ext.register_extension(KeystoreExt::new(PublicPeerOnly(peer.public())));
        ext.execute_with(|| {
            let hash =
                H256::from_str("d3a1de97f04701cbd06c9e2381ede26625470cf139beef9914c9af2a8169142b")
                    .unwrap();
            // Same existence check that the node's exact seven-request host
            // policy supplies during OCW execution; no signing can bypass it
            // by wrapping a retained approval in an unrelated outer call.
            sp_io::storage::set(&bridge_types::recovery::hashi_key(0u32, hash), &[]);
            let blocked = RuntimeCall::EthBridge(eth_bridge::Call::approve_request {
                ocw_public: ecdsa::Public::from_raw([2; 33]),
                hash,
                signature_params: eth_bridge::offchain::SignatureParams {
                    r: [0; 32],
                    s: [0; 32],
                    v: 27,
                },
                network_id: 0,
            });
            let remark = RuntimeCall::System(frame_system::Call::remark { remark: vec![1] });
            let id = AccountId::new([31; 32]);
            let calls = vec![
                blocked.clone(),
                RuntimeCall::Utility(pallet_utility::Call::batch {
                    calls: vec![blocked.clone()],
                }),
                RuntimeCall::Utility(pallet_utility::Call::batch_all {
                    calls: vec![blocked],
                }),
                remark.clone(),
                RuntimeCall::BridgeMultisig(bridge_multisig::Call::as_multi_threshold_1 {
                    id: id.clone(),
                    call: Box::new(remark),
                    timepoint: Default::default(),
                }),
                RuntimeCall::BridgeMultisig(bridge_multisig::Call::as_multi {
                    id: id.clone(),
                    maybe_timepoint: None,
                    call: vec![],
                    store_call: true,
                    max_weight: Weight::zero(),
                }),
                RuntimeCall::BridgeMultisig(bridge_multisig::Call::as_multi {
                    id: id.clone(),
                    maybe_timepoint: None,
                    call: vec![255],
                    store_call: true,
                    max_weight: Weight::zero(),
                }),
                RuntimeCall::BridgeMultisig(bridge_multisig::Call::approve_as_multi {
                    id: id.clone(),
                    maybe_timepoint: None,
                    call_hash: [33; 32],
                    max_weight: Weight::zero(),
                }),
            ];
            let who = account(&peer);
            eth_bridge::Peers::<Runtime>::insert(
                0,
                std::collections::BTreeSet::from([who.clone()]),
            );
            let set = |key: &[u8], value: &[u8]| {
                sp_io::offchain::local_storage_set(StorageKind::PERSISTENT, key, value);
            };
            set(
                eth_bridge::STORAGE_PEER_MARKER_KEY,
                &peer.public().0.to_vec().encode(),
            );
            set(eth_bridge::STORAGE_SERIAL_SIGNING_GUARD_KEY, &[1]);
            let chain = sp_io::storage::root(sp_runtime::StateVersion::V1);
            let nonce = System::account_nonce(&who);
            for (index, call) in calls.into_iter().enumerate() {
                let height = (index as u32 + 1) * 1000;
                let cache_hash = H256::repeat_byte(34);
                let cached = eth_bridge::offchain::SignedTransactionData::<Runtime>::new(
                    cache_hash, None, call,
                );
                set(
                    eth_bridge::STORAGE_FAILED_PENDING_TRANSACTIONS_KEY,
                    &BTreeMap::from([(cache_hash, cached)]).encode(),
                );
                set(
                    eth_bridge::STORAGE_SUB_TO_HANDLE_FROM_HEIGHT_KEY,
                    &(height + 1).encode(),
                );
                let head = format!("{:#x}", H256::from_low_u64_be(u64::from(height)));
                for (method, params, result) in [
                    (
                        "chain_getFinalizedHead",
                        serde_json::Value::Null,
                        serde_json::json!(head),
                    ),
                    (
                        "chain_getHeader",
                        serde_json::json!([head]),
                        serde_json::json!({"number":format!("{height:#x}")}),
                    ),
                ] {
                    rpc.write().expect_request(PendingRequest {
                        method: "POST".into(),
                        uri: "http://127.0.0.1:9954".into(),
                        headers: vec![("content-type".into(), "application/json".into())],
                        body: format!(
                            r#"{{"jsonrpc":"2.0","method":"{method}","params":{params},"id":0}}"#
                        )
                        .into_bytes(),
                        response: Some(
                            serde_json::to_vec(
                                &serde_json::json!({"jsonrpc":"2.0","id":0,"result":result}),
                            )
                            .unwrap(),
                        ),
                        sent: true,
                        ..Default::default()
                    });
                }
                crate::EthBridge::offchain_worker(height);
                assert_eq!(
                    sp_io::offchain::local_storage_get(
                        StorageKind::PERSISTENT,
                        eth_bridge::STORAGE_FAILED_PENDING_TRANSACTIONS_KEY
                    ),
                    Some(vec![0])
                );
                assert!(sp_io::offchain::local_storage_get(
                    StorageKind::PERSISTENT,
                    eth_bridge::STORAGE_PENDING_TRANSACTIONS_KEY
                )
                .is_none());
                assert_eq!(System::account_nonce(&who), nonce);
                assert_eq!(sp_io::storage::root(sp_runtime::StateVersion::V1), chain);
                assert!(pool_state.read().transactions.is_empty());
            }
        });
    }
}
