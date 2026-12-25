use super::*;
use bridge_types::{
    substrate::{BridgeCall, SubstrateAppCall},
    types::MessageId,
    GenericAccount, GenericNetworkId,
};
use codec::{Compact, Decode, Encode};
use sp_core::{storage::StateVersion, Bytes};
use sp_runtime::serde::Deserialize;
use sp_runtime::traits::{BlakeTwo256, Hash};
use sp_trie::{LayoutV1, StorageProof};

#[derive(Deserialize)]
#[serde(crate = "sp_runtime::serde")]
struct Issuance {
    nonce: u64,
    at: H256,
    header: crate::Header,
    nodes: Vec<Bytes>,
}

#[test]
fn all_twenty_liberland_issuance_headers_and_sixty_values_match_the_upgrade() {
    let proofs: Vec<Issuance> = serde_json::from_str(include_str!("issuance-proofs.json")).unwrap();
    assert_eq!(proofs.len(), records::BATCHES.len());
    let latest_key = hex!("c1332d01afb161d79c4c0965aa569c63d19481c5f3479fc638825856d8cf0e0a05");
    let nonce_key = ChannelNonces::<Runtime>::hashed_key_for(SubNetworkId::Liberland);
    let digest_key = hex!("9d36bbde60f9d07916b00d68c84b8a9b05877f9809105c712970e578b59d8694");
    for (proof, row) in proofs.into_iter().zip(records::BATCHES) {
        assert_eq!(proof.nonce, row.nonce);
        assert_eq!(proof.at, H256(row.block_hash));
        assert_eq!(proof.header.hash(), proof.at);
        assert_eq!(proof.header.number, row.height);
        let db =
            StorageProof::new(proof.nodes.into_iter().map(|x| x.0)).into_memory_db::<BlakeTwo256>();
        let read = |key: &[u8]| {
            sp_trie::read_trie_value::<LayoutV1<BlakeTwo256>, _>(
                &db,
                &proof.header.state_root,
                key,
                None,
                None,
            )
            .unwrap()
            .unwrap()
        };
        let encoded = [row.height.encode(), vec![0], row.batch.to_vec()].concat();
        assert_eq!(read(&latest_key), encoded);
        assert_eq!(read(&nonce_key), row.nonce.encode());
        assert_eq!(read(&digest_key), row.digest);
        let batch = liberland_signing::Batch::decode_all(&mut &row.batch[..]).unwrap();
        assert_eq!(batch.nonce, row.nonce);
        let digest = AuxiliaryDigest::decode_all(&mut &row.digest[..]).unwrap();
        assert!(digest
            .logs
            .contains(&bridge_types::types::AuxiliaryDigestItem::Commitment(
                SubNetworkId::Liberland.into(),
                batch.hash()
            )));
    }
}

#[derive(Deserialize)]
#[serde(crate = "sp_runtime::serde")]
struct Origin {
    nonce: u64,
    index: usize,
    origin_nonce: u64,
    source_index: usize,
    commitment: Bytes,
    native_block_hash: H256,
    native_header: crate::Header,
    native_extrinsics: Vec<Bytes>,
    native_extrinsic_index: usize,
}

#[test]
fn all_nineteen_liberland_acknowledgements_match_native_submit_extrinsics_and_signed_endpoints() {
    let origins: Vec<Origin> = serde_json::from_str(include_str!("origin-transfers.json")).unwrap();
    assert_eq!(origins.len(), 19);
    assert_eq!(
        records::BATCHES
            .iter()
            .map(|b| b.originals.len())
            .sum::<usize>(),
        origins.len()
    );
    for origin in origins {
        let row = &records::BATCHES[(origin.nonce - 1327) as usize];
        let (id, hash, sender, recipient) = row.originals[origin.index];
        assert_eq!(origin.native_header.hash(), origin.native_block_hash);
        let extrinsics = origin
            .native_extrinsics
            .into_iter()
            .map(|x| x.0)
            .collect::<Vec<_>>();
        assert_eq!(
            BlakeTwo256::ordered_trie_root(extrinsics.clone(), StateVersion::V0),
            origin.native_header.extrinsics_root
        );
        let mut input = extrinsics[origin.native_extrinsic_index].as_slice();
        let Compact(size) = Compact::<u32>::decode(&mut input).unwrap();
        assert_eq!(size as usize, input.len());
        // Bare v4 native call, SubstrateBridgeInboundChannel.submit; source Liberland.
        assert_eq!(&input[..4], &[4, 106, 0, 5]);
        let mut args = &input[4..];
        assert_eq!(u8::decode(&mut args).unwrap(), 0); // GenericCommitment::Sub
        let accepted = liberland_signing::Batch::decode(&mut args).unwrap();
        assert_eq!(accepted.encode(), origin.commitment.0);
        assert_eq!(accepted.hash().0, hash);
        assert_eq!(accepted.nonce, origin.origin_nonce);
        let original = &accepted.messages[origin.source_index];
        let BridgeCall::SubstrateApp(SubstrateAppCall::Transfer {
            sender: GenericAccount::Liberland(s),
            recipient: GenericAccount::Sora(r),
            ..
        }) = BridgeCall::decode_all(&mut &original.payload[..]).unwrap()
        else {
            panic!("original must be the accepted transfer")
        };
        assert_eq!(<[u8; 32]>::from(s), sender);
        assert_eq!(<[u8; 32]>::from(r), recipient);
        let expected = MessageId::batched(
            SubNetworkId::Liberland.into(),
            SubNetworkId::Mainnet.into(),
            accepted.nonce,
            origin.source_index as u64,
        )
        .hash();
        assert_eq!(expected.0, id);
        let outgoing = liberland_signing::Batch::decode_all(&mut &row.batch[..]).unwrap();
        let call =
            BridgeCall::decode_all(&mut &outgoing.messages[origin.index].payload[..]).unwrap();
        assert!(
            matches!(call,BridgeCall::SubstrateApp(SubstrateAppCall::ReportTransferResult {message_id,..}) if message_id==expected)
        );
    }
}

fn incident_fixture() -> Vec<(Bytes, Option<Bytes>)> {
    serde_json::from_str(include_str!("incident-controls.json")).unwrap()
}

fn seed_mainnet() {
    let incident = incident_fixture();
    assert_eq!(incident.len(), 146);
    for (k, val) in incident {
        if let Some(v) = val {
            sp_io::storage::set(&k.0, &v.0);
        }
    }
    let (key, peers): (Bytes, Bytes) =
        serde_json::from_str(include_str!("signer-peers.json")).unwrap();
    sp_io::storage::set(&key.0, &peers.0);
    frame_system::BlockHash::<Runtime>::insert(0, H256(common::recovery::GENESIS_HASH));
    System::set_block_number(28_476_754);
    ChannelNonces::<Runtime>::insert(SubNetworkId::Liberland, 1346);
}

fn replay() {
    let mut cursor = None;
    loop {
        cursor = RegisterHistoricalLiberlandBatches::step(cursor, &mut WeightMeter::new()).unwrap();
        if cursor.is_none() {
            break;
        }
    }
}

#[test]
fn historical_liberland_rounds_preserve_every_control_and_never_reopen_cleared_votes() {
    sp_io::TestExternalities::default().execute_with(|| {
        seed_mainnet();
        assert!(RegisterHistoricalLiberlandBatches::on_reviewed_chain());
        assert!(RegisterHistoricalLiberlandBatches::step_weight()
            .all_lte(crate::MigrationMaxServiceWeight::get()));
        replay();
        let net: GenericNetworkId = SubNetworkId::Liberland.into();
        for row in records::BATCHES {
            let hash = H256(sp_io::hashing::keccak_256(row.digest));
            assert_eq!(
                crate::BridgeDataSigner::pending_approval(net, hash),
                !matches!(row.nonce, 1328..=1330 | 1344),
                "historical batch {}",
                row.nonce
            );
        }
        for (key, expected) in incident_fixture() {
            assert_eq!(
                sp_io::storage::get(&key.0).map(|x| x.to_vec()),
                expected.map(|x| x.0)
            );
        }
        let first = H256(sp_io::hashing::keccak_256(records::BATCHES[0].digest));
        crate::BridgeDataSigner::clear_pending_approval(crate::RuntimeOrigin::root(), net, first)
            .unwrap();
        replay();
        assert!(!crate::BridgeDataSigner::pending_approval(net, first));
        assert_eq!(ChannelNonces::<Runtime>::get(SubNetworkId::Liberland), 1346);
    });
}

#[test]
fn historical_liberland_migration_checks_branch_budget_and_source_ancestry() {
    sp_io::TestExternalities::default().execute_with(|| {
        seed_mainnet();
        let net = GenericNetworkId::Sub(SubNetworkId::Liberland);
        let row = &records::BATCHES[0];
        let digest = H256(sp_io::hashing::keccak_256(row.digest));
        let before = sp_io::storage::root(StateVersion::V1);
        assert!(matches!(
            RegisterHistoricalLiberlandBatches::step(
                None,
                &mut WeightMeter::with_limit(Weight::zero())
            ),
            Err(SteppedMigrationError::InsufficientWeight { .. })
        ));
        assert_eq!(sp_io::storage::root(StateVersion::V1), before);
        frame_system::BlockHash::<Runtime>::insert(0, H256::repeat_byte(3));
        assert_eq!(
            RegisterHistoricalLiberlandBatches::step(None, &mut WeightMeter::new()).unwrap(),
            None
        );
        frame_system::BlockHash::<Runtime>::insert(0, H256(common::recovery::GENESIS_HASH));
        frame_system::BlockHash::<Runtime>::insert(row.height, H256::repeat_byte(5));
        RegisterHistoricalLiberlandBatches::step(None, &mut WeightMeter::new()).unwrap();
        assert!(!crate::BridgeDataSigner::pending_approval(net, digest));
        frame_system::BlockHash::<Runtime>::insert(row.height, H256(row.block_hash));
        ChannelNonces::<Runtime>::insert(SubNetworkId::Liberland, 1326);
        RegisterHistoricalLiberlandBatches::step(None, &mut WeightMeter::new()).unwrap();
        assert!(!crate::BridgeDataSigner::pending_approval(net, digest));
    });
}

#[test]
fn liberland_adoption_fixture_proves_all_migration_inputs_at_the_spec142_header() {
    #[derive(Deserialize)]
    #[serde(crate = "sp_runtime::serde")]
    struct Adoption {
        header: crate::Header,
        at: H256,
        storage: Vec<(Bytes, Option<Bytes>)>,
        nodes: Vec<Bytes>,
    }
    let proof: Adoption =
        serde_json::from_str(include_str!("spec142-adoption-proof.json")).unwrap();
    assert_eq!(
        proof.at,
        H256(hex!(
            "f4faf3f433df86ea0ef63eefe5362e475a245e085b951ffd3b1c9c272d7e7981"
        ))
    );
    assert_eq!(proof.header.hash(), proof.at);
    assert_eq!(proof.header.number, 28_480_724);
    assert_eq!(proof.storage.len(), 245);
    let db = StorageProof::new(proof.nodes.into_iter().map(|bytes| bytes.0))
        .into_memory_db::<BlakeTwo256>();
    for (key, value) in proof.storage {
        assert_eq!(
            sp_trie::read_trie_value::<LayoutV1<BlakeTwo256>, _>(
                &db,
                &proof.header.state_root,
                &key.0,
                None,
                None,
            )
            .unwrap(),
            value.map(|v| v.0)
        );
    }
}

#[test]
fn hashi_cutover_and_historical_liberland_share_the_runtime_migration_budget() {
    use eth_bridge::cutover::{MigratePendingHashi, Phase, SnapshotPendingHashi};
    use frame_support::{
        migrations::SteppedMigration, traits::OnRuntimeUpgrade, weights::WeightMeter,
    };
    sp_io::TestExternalities::default().execute_with(|| {
        seed_mainnet();
        let budget = crate::MigrationMaxServiceWeight::get();
        let max_block = crate::BlockWeights::get().max_block;
        let initial = SnapshotPendingHashi::<Runtime>::on_runtime_upgrade();
        let framework = crate::MultiBlockMigrations::exec_migration_max_weight();
        let historic = RegisterHistoricalLiberlandBatches::step_weight();
        for phase in [
            Phase::Inventory(0),
            Phase::Peers,
            Phase::PeerSearch(0, 0),
            Phase::Apply(0),
        ] {
            let row = MigratePendingHashi::<Runtime>::step_weight(phase);
            assert!(row.saturating_add(framework).all_lte(budget));
            assert!(initial
                .saturating_add(historic)
                .saturating_add(row)
                .saturating_add(framework.saturating_mul(2))
                .all_lte(max_block));
        }
        let mut meter = WeightMeter::with_limit(budget);
        let next = RegisterHistoricalLiberlandBatches::step(None, &mut meter).unwrap();
        assert!(next.is_some());
        assert!(MigratePendingHashi::<Runtime>::step(None, &mut meter)
            .unwrap()
            .is_none());
        assert!(meter.consumed().all_lte(budget));
    });
}

// Batches issued after the compiled records: governance registration (D-G7).

#[derive(Deserialize)]
#[serde(crate = "sp_runtime::serde")]
struct LateBatch {
    issuance: Issuance,
    proxy_keys: Vec<Bytes>,
    origin: Origin,
}

const LATEST_KEY: [u8; 33] =
    hex!("c1332d01afb161d79c4c0965aa569c63d19481c5f3479fc638825856d8cf0e0a05");
const DIGEST_KEY: [u8; 32] =
    hex!("9d36bbde60f9d07916b00d68c84b8a9b05877f9809105c712970e578b59d8694");

type SignerError = bridge_data_signer::Error<Runtime>;

fn net() -> GenericNetworkId {
    SubNetworkId::Liberland.into()
}

fn digest_key(digest: &AuxiliaryDigest) -> H256 {
    H256(sp_io::hashing::keccak_256(&digest.encode()))
}

fn register(
    origin: crate::RuntimeOrigin,
    source: &liberland_signing::LiberlandSource,
) -> frame_support::dispatch::DispatchResultWithPostInfo {
    crate::BridgeDataSigner::register_source(origin, net(), source.clone())
}

fn refused(source: &liberland_signing::LiberlandSource, error: SignerError) {
    frame_support::assert_noop!(register(crate::RuntimeOrigin::root(), source), error);
}

fn with_payload(
    source: &liberland_signing::LiberlandSource,
    call: BridgeCall,
) -> liberland_signing::LiberlandSource {
    let mut changed = source.clone();
    changed.batch.messages[0].payload = call.encode().try_into().unwrap();
    changed.digest.logs = vec![bridge_types::types::AuxiliaryDigestItem::Commitment(
        net(),
        changed.batch.hash(),
    )];
    changed
}

fn receipt(id: H256, status: bridge_types::types::MessageStatus) -> BridgeCall {
    BridgeCall::SubstrateApp(SubstrateAppCall::ReportTransferResult {
        message_id: id,
        message_status: status,
    })
}

struct Late1347 {
    source: liberland_signing::LiberlandSource,
    latest: Vec<u8>,
    // SORA's bridge-proxy rows for the acknowledged transfer, read at the commit block.
    proxy: Vec<(Vec<u8>, Vec<u8>)>,
}

/// Authenticate the batch 1347 evidence exactly as the compiled records are
/// authenticated: the channel values and the bridge-proxy rows by read proof
/// under the commit block's header, the acknowledged transfer by the extrinsics
/// root of the block that delivered it.
fn late_1347() -> Late1347 {
    let late: LateBatch = serde_json::from_str(include_str!("late-batch-1347.json")).unwrap();
    let proof = late.issuance;
    assert_eq!((proof.nonce, proof.header.number), (1347, 28_521_120));
    assert_eq!(proof.header.hash(), proof.at);
    assert_eq!(
        proof.at,
        H256(hex!(
            "98594c6df8810d3f018f3d1ec60fca61b700d8108799ccdfd91f2fac4e8de256"
        ))
    );
    let db =
        StorageProof::new(proof.nodes.into_iter().map(|x| x.0)).into_memory_db::<BlakeTwo256>();
    let read = |key: &[u8]| {
        sp_trie::read_trie_value::<LayoutV1<BlakeTwo256>, _>(
            &db,
            &proof.header.state_root,
            key,
            None,
            None,
        )
        .unwrap()
        .unwrap()
    };
    let latest = read(&LATEST_KEY);
    assert_eq!(latest[..5], [28_521_120u32.encode(), vec![0]].concat());
    let batch = liberland_signing::Batch::decode_all(&mut &latest[5..]).unwrap();
    assert_eq!(batch.nonce, 1347);
    assert_eq!(
        read(&ChannelNonces::<Runtime>::hashed_key_for(
            SubNetworkId::Liberland
        )),
        1347u64.encode()
    );
    let digest = AuxiliaryDigest::decode_all(&mut &read(&DIGEST_KEY)[..]).unwrap();
    assert_eq!(
        digest.logs,
        vec![bridge_types::types::AuxiliaryDigestItem::Commitment(
            net(),
            batch.hash()
        )]
    );
    // The acknowledged transfer, from the native submit extrinsic that delivered it.
    let origin = late.origin;
    assert_eq!(
        (
            origin.nonce,
            origin.index,
            origin.origin_nonce,
            origin.source_index
        ),
        (1347, 0, 1345, 0)
    );
    assert_eq!(origin.native_header.hash(), origin.native_block_hash);
    assert_eq!(
        origin.native_block_hash,
        H256(hex!(
            "3e86631ea037e59c70da81cfd7655560cad5f3e6c4f806edc99b978daa261da0"
        ))
    );
    assert_eq!(origin.native_header.number, 28_521_116);
    let extrinsics = origin
        .native_extrinsics
        .into_iter()
        .map(|x| x.0)
        .collect::<Vec<_>>();
    assert_eq!(
        BlakeTwo256::ordered_trie_root(extrinsics.clone(), StateVersion::V0),
        origin.native_header.extrinsics_root
    );
    let mut input = extrinsics[origin.native_extrinsic_index].as_slice();
    let Compact(size) = Compact::<u32>::decode(&mut input).unwrap();
    assert_eq!(size as usize, input.len());
    assert_eq!(&input[..4], &[4, 106, 0, 5]);
    let mut args = &input[4..];
    assert_eq!(u8::decode(&mut args).unwrap(), 0);
    let accepted = liberland_signing::Batch::decode(&mut args).unwrap();
    assert_eq!(accepted.encode(), origin.commitment.0);
    assert_eq!(accepted.nonce, origin.origin_nonce);
    let BridgeCall::SubstrateApp(SubstrateAppCall::Transfer {
        sender: GenericAccount::Liberland(sender),
        recipient: GenericAccount::Sora(recipient),
        ..
    }) = BridgeCall::decode_all(&mut &accepted.messages[0].payload[..]).unwrap()
    else {
        panic!("original must be the accepted transfer")
    };
    let id = MessageId::batched(
        SubNetworkId::Liberland.into(),
        SubNetworkId::Mainnet.into(),
        1345,
        0,
    )
    .hash();
    assert_eq!(
        id,
        H256(hex!(
            "ac16167100781548a46b7ae4b9be30689b76c1b7ff9eb33e8b2a803dbedc0a66"
        ))
    );
    assert!(matches!(
        BridgeCall::decode_all(&mut &batch.messages[0].payload[..]).unwrap(),
        BridgeCall::SubstrateApp(SubstrateAppCall::ReportTransferResult {
            message_id,
            message_status: bridge_types::types::MessageStatus::Done,
        }) if message_id == id
    ));
    // The successful mint's bridge-proxy rows name the same two accounts.
    let (sender, recipient) = (<[u8; 32]>::from(sender), <[u8; 32]>::from(recipient));
    let net_key = net().encode();
    let senders_key = [
        frame_support::storage::storage_prefix(b"BridgeProxy", b"Senders").to_vec(),
        sp_io::hashing::twox_64(&net_key).to_vec(),
        net_key.clone(),
        sp_io::hashing::blake2_128(&id.0).to_vec(),
        id.0.to_vec(),
    ]
    .concat();
    let first = (net(), crate::AccountId::from(recipient)).encode();
    let transactions_key = [
        frame_support::storage::storage_prefix(b"BridgeProxy", b"Transactions").to_vec(),
        sp_io::hashing::blake2_128(&first).to_vec(),
        first,
        sp_io::hashing::blake2_128(&id.0).to_vec(),
        id.0.to_vec(),
    ]
    .concat();
    let proxy_keys = late.proxy_keys.into_iter().map(|x| x.0).collect::<Vec<_>>();
    assert_eq!(
        proxy_keys,
        vec![senders_key.clone(), transactions_key.clone()]
    );
    assert_eq!(read(&senders_key), recipient.encode());
    let row = read(&transactions_key);
    assert_eq!(row[0], 2); // GenericAccount::Liberland
    assert_eq!(row[1..33], sender);
    assert_eq!(row[33], 1); // GenericAccount::Sora
    assert_eq!(row[34..66], recipient);
    let proxy = vec![(senders_key, recipient.encode()), (transactions_key, row)];
    let originals = vec![(id.0, accepted.hash().0, sender, recipient)];
    Late1347 {
        source: liberland_signing::LiberlandSource {
            batch,
            digest,
            originals: originals.try_into().unwrap(),
        },
        latest,
        proxy,
    }
}

/// Mainnet after enactment: the twenty compiled rounds registered, 1347
/// issued and its acknowledged transfer recorded by the bridge proxy.
fn enacted_with_1347(late: &Late1347) {
    seed_mainnet();
    replay();
    ChannelNonces::<Runtime>::insert(SubNetworkId::Liberland, 1347);
    sp_io::storage::set(&LATEST_KEY, &late.latest);
    for (key, value) in &late.proxy {
        sp_io::storage::set(key, value);
    }
    System::set_block_number(28_531_241);
}

#[test]
fn governance_registers_late_batch_1347_once_from_authenticated_mainnet_evidence() {
    let late = late_1347();
    let source = &late.source;
    sp_io::TestExternalities::default().execute_with(|| {
        enacted_with_1347(&late);
        let key = digest_key(&source.digest);
        assert!(!crate::BridgeDataSigner::pending_approval(net(), key));
        frame_support::assert_noop!(
            register(crate::RuntimeOrigin::none(), source),
            sp_runtime::DispatchError::BadOrigin
        );
        assert_eq!(
            <liberland_signing::LiberlandSigning as bridge_data_signer::ApprovalGuard>::register_source(
                SubNetworkId::Kusama.into(),
                source.clone()
            ),
            Err(SignerError::NetworkNotSupported.into())
        );
        frame_support::assert_ok!(register(crate::RuntimeOrigin::root(), source));
        assert!(crate::BridgeDataSigner::pending_approval(net(), key));
        assert!(crate::BridgeDataSigner::approvals(net(), key).is_empty());
        System::assert_last_event(
            bridge_data_signer::Event::<Runtime>::SourceRegistered {
                network_id: net(),
                data: key,
                opened: true,
            }
            .into(),
        );
        assert!(liberland_signing::nonce_identity_for_tests(1347).is_some());
        // One nonce, one registration; a cleared window is never reopened.
        refused(source, SignerError::SourceAlreadyRegistered);
        frame_support::assert_ok!(crate::BridgeDataSigner::clear_pending_approval(
            crate::RuntimeOrigin::root(),
            net(),
            key
        ));
        refused(source, SignerError::SourceAlreadyRegistered);
        let mut other_digest = source.clone();
        other_digest
            .digest
            .logs
            .push(bridge_types::types::AuxiliaryDigestItem::Commitment(
                SubNetworkId::Kusama.into(),
                H256::repeat_byte(4),
            ));
        refused(&other_digest, SignerError::SourceAlreadyRegistered);
        assert!(!crate::BridgeDataSigner::pending_approval(net(), key));
        // The compiled rounds and every recovery control are untouched.
        for row in records::BATCHES {
            let hash = H256(sp_io::hashing::keccak_256(row.digest));
            assert_eq!(
                crate::BridgeDataSigner::pending_approval(net(), hash),
                !matches!(row.nonce, 1328..=1330 | 1344),
                "historical batch {}",
                row.nonce
            );
            assert!(liberland_signing::nonce_identity_for_tests(row.nonce).is_some());
        }
        for (key, expected) in incident_fixture() {
            assert_eq!(
                sp_io::storage::get(&key.0).map(|x| x.to_vec()),
                expected.map(|x| x.0)
            );
        }
    });
}

#[test]
fn late_registration_refuses_unverifiable_or_conflicting_evidence() {
    let late = late_1347();
    let source = &late.source;
    let id = H256(source.originals[0].0);
    sp_io::TestExternalities::default().execute_with(|| {
        enacted_with_1347(&late);
        // The newest nonce must equal the channel's own record.
        let failed = with_payload(
            source,
            receipt(id, bridge_types::types::MessageStatus::Failed),
        );
        refused(&failed, SignerError::SourceNotLatest);
        // Acknowledgements need their accepted transfer, exactly once.
        let mut bare = source.clone();
        bare.originals = Default::default();
        refused(&bare, SignerError::SourceTransferMismatch);
        let mut extra = source.clone();
        extra
            .originals
            .try_push(([9; 32], [9; 32], [9; 32], [9; 32]))
            .unwrap();
        refused(&extra, SignerError::SourceRejected);
        let mut doubled = source.clone();
        doubled.originals.try_push(source.originals[0]).unwrap();
        refused(&doubled, SignerError::SourceTransferMismatch);
        // The digest must carry this batch's commitment once, for Liberland.
        let mut foreign = source.clone();
        foreign.digest.logs = vec![bridge_types::types::AuxiliaryDigestItem::Commitment(
            SubNetworkId::Kusama.into(),
            source.batch.hash(),
        )];
        refused(&foreign, SignerError::SourceRejected);
        let mut twice = source.clone();
        twice.digest.logs.push(twice.digest.logs[0]);
        refused(&twice, SignerError::SourceRejected);
        // Compiled nonces, including the held ones, and unissued nonces are out of range.
        for row in records::BATCHES {
            let compiled = liberland_signing::LiberlandSource {
                batch: liberland_signing::Batch::decode_all(&mut &row.batch[..]).unwrap(),
                digest: AuxiliaryDigest::decode_all(&mut &row.digest[..]).unwrap(),
                originals: row.originals.to_vec().try_into().unwrap(),
            };
            refused(&compiled, SignerError::SourceNotIssued);
        }
        let mut ahead = source.clone();
        ahead.batch.nonce = 1348;
        ahead.digest.logs = vec![bridge_types::types::AuxiliaryDigestItem::Commitment(
            net(),
            ahead.batch.hash(),
        )];
        refused(&ahead, SignerError::SourceNotIssued);
        // The acknowledged transfer must match SORA's bridge-proxy record.
        let mut recipient = source.clone();
        recipient.originals[0].3 = [7; 32];
        refused(&recipient, SignerError::SourceTransferMismatch);
        let mut sender = source.clone();
        sender.originals[0].2 = [7; 32];
        refused(&sender, SignerError::SourceTransferMismatch);
        // A delivery witness recorded by this runtime outranks the evidence.
        liberland_signing::witness_for_tests(
            id,
            (H256([5; 32]), source.originals[0].2, source.originals[0].3),
        );
        refused(source, SignerError::SourceWitnessMismatch);
        liberland_signing::witness_for_tests(
            id,
            (
                H256(source.originals[0].1),
                source.originals[0].2,
                source.originals[0].3,
            ),
        );
        // Leftovers from an older runtime: a pending bit, votes or a closed window.
        let key = digest_key(&source.digest);
        let raw = |item: &[u8]| {
            [
                frame_support::storage::storage_prefix(b"BridgeDataSigner", item).to_vec(),
                net().encode(),
                key.encode(),
            ]
            .concat()
        };
        for (item, value) in [
            (&b"PendingApprovals"[..], true.encode()),
            (&b"ClosedSourceWindows"[..], true.encode()),
            (
                &b"Approvals"[..],
                alloc::collections::BTreeMap::from([(
                    sp_core::ecdsa::Public::from_raw([2; 33]),
                    sp_core::ecdsa::Signature::from_raw([1; 65]),
                )])
                .encode(),
            ),
        ] {
            sp_io::storage::set(&raw(item), &value);
            refused(source, SignerError::SourceWindowInUse);
            sp_io::storage::clear(&raw(item));
        }
        // The live hook owns the batch of the parent block.
        System::set_block_number(28_521_121);
        refused(source, SignerError::SourceNotLatest);
        System::set_block_number(28_521_122);
        frame_support::assert_ok!(register(crate::RuntimeOrigin::root(), source));
        assert!(crate::BridgeDataSigner::pending_approval(net(), key));
        assert!(!liberland_signing::witness_exists_for_tests(id));
    });
}

#[test]
fn bridge_proxy_rows_decide_done_and_failed_receipts_for_older_nonces() {
    let late = late_1347();
    let source = &late.source;
    let id = H256(source.originals[0].0);
    sp_io::TestExternalities::default().execute_with(|| {
        enacted_with_1347(&late);
        // A later issuance makes 1347 an older nonce: its batch is attested.
        ChannelNonces::<Runtime>::insert(SubNetworkId::Liberland, 1348);
        // SORA minted this transfer, so a Failed receipt (a refund on Liberland) is refused.
        let failed = with_payload(
            source,
            receipt(id, bridge_types::types::MessageStatus::Failed),
        );
        refused(&failed, SignerError::SourceTransferMismatch);
        for (key, _) in &late.proxy {
            sp_io::storage::clear(key);
        }
        // Without the row, a Done receipt is refused and a Failed one is accepted.
        refused(source, SignerError::SourceTransferMismatch);
        frame_support::assert_ok!(register(crate::RuntimeOrigin::root(), &failed));
        // One nonce, one registration, whatever the batch, originals or digest.
        for (key, value) in &late.proxy {
            sp_io::storage::set(key, value);
        }
        refused(source, SignerError::SourceAlreadyRegistered);
    });
    sp_io::TestExternalities::default().execute_with(|| {
        enacted_with_1347(&late);
        // Governance-supplied participants still meet the attacker holds: the
        // round is recorded but stays closed, and Root cannot open it.
        let marker = common::recovery::attacker_registry_account_key(&source.originals[0].3);
        sp_io::storage::set(&marker, &[]);
        let key = digest_key(&source.digest);
        frame_support::assert_ok!(register(crate::RuntimeOrigin::root(), source));
        System::assert_last_event(
            bridge_data_signer::Event::<Runtime>::SourceRegistered {
                network_id: net(),
                data: key,
                opened: false,
            }
            .into(),
        );
        assert!(liberland_signing::source_row_for_tests(key));
        assert!(!crate::BridgeDataSigner::pending_approval(net(), key));
        frame_support::assert_noop!(
            crate::BridgeDataSigner::register_pending_approval(
                crate::RuntimeOrigin::root(),
                net(),
                key
            ),
            SignerError::RecoveryHalted
        );
        refused(source, SignerError::SourceAlreadyRegistered);
        // Once governance clears the hold, it can open the recorded round.
        sp_io::storage::clear(&marker);
        frame_support::assert_ok!(crate::BridgeDataSigner::register_pending_approval(
            crate::RuntimeOrigin::root(),
            net(),
            key
        ));
    });
}

#[test]
fn governance_registers_an_acknowledgement_the_live_hook_could_not_attribute() {
    use bridge_types::traits::{MessageStatusNotifier, OutboundChannel};
    use frame_support::traits::Hooks;
    sp_io::TestExternalities::default().execute_with(|| {
        seed_mainnet();
        replay();
        // A transfer accepted by the older runtime just before enactment: SORA
        // minted it, but its acknowledgement is committed afterwards with no
        // delivery witness.
        let id = H256::repeat_byte(31);
        let (sender, recipient) = ([33u8; 32], [34u8; 32]);
        <crate::BridgeProxy as MessageStatusNotifier<_, _, _>>::inbound_request(
            net(),
            id,
            GenericAccount::Liberland(sender.into()),
            recipient.into(),
            common::DAI.into(),
            1,
            bridge_types::GenericTimepoint::Sora(28_476_755),
            bridge_types::types::MessageStatus::Done,
        );
        frame_support::assert_ok!(crate::SubstrateBridgeOutboundChannel::submit(
            SubNetworkId::Liberland,
            &frame_system::RawOrigin::Root,
            &receipt(id, bridge_types::types::MessageStatus::Done).encode(),
            ()
        ));
        System::set_block_number(28_476_760);
        crate::SubstrateBridgeOutboundChannel::on_finalize(28_476_760);
        let digest = AuxiliaryDigest {
            logs: crate::LeafProvider::latest_digest().unwrap(),
        };
        let key = digest_key(&digest);
        System::set_block_number(28_476_761);
        crate::LeafProvider::on_initialize(28_476_761);
        assert!(!liberland_signing::source_row_for_tests(key));
        assert!(liberland_signing::nonce_identity_for_tests(1347).is_none());
        let record = substrate_bridge_channel::outbound::LatestCommitment::<Runtime>::get(
            SubNetworkId::Liberland,
        )
        .unwrap();
        let bridge_types::GenericCommitment::Sub(batch) = record.commitment else {
            panic!("Liberland commits substrate batches")
        };
        assert_eq!(batch.nonce, 1347);
        let source = liberland_signing::LiberlandSource {
            batch,
            digest,
            originals: vec![(id.0, [32; 32], sender, recipient)]
                .try_into()
                .unwrap(),
        };
        refused(&source, SignerError::SourceNotLatest);
        System::set_block_number(28_476_762);
        frame_support::assert_ok!(register(crate::RuntimeOrigin::root(), &source));
        assert!(crate::BridgeDataSigner::pending_approval(net(), key));
        // A transfer batch the live hook registered cannot be registered again.
        let transfer = BridgeCall::SubstrateApp(SubstrateAppCall::Transfer {
            sender: GenericAccount::Sora([35; 32].into()),
            recipient: GenericAccount::Liberland([36; 32].into()),
            asset_id: bridge_types::GenericAssetId::Sora(common::DAI.into()),
            amount: bridge_types::GenericBalance::Substrate(10),
        });
        frame_support::assert_ok!(crate::SubstrateBridgeOutboundChannel::submit(
            SubNetworkId::Liberland,
            &frame_system::RawOrigin::Root,
            &transfer.encode(),
            ()
        ));
        System::set_block_number(28_476_770);
        crate::SubstrateBridgeOutboundChannel::on_finalize(28_476_770);
        let digest = AuxiliaryDigest {
            logs: crate::LeafProvider::latest_digest().unwrap(),
        };
        System::set_block_number(28_476_771);
        crate::LeafProvider::on_initialize(28_476_771);
        let key = digest_key(&digest);
        assert!(crate::BridgeDataSigner::pending_approval(net(), key));
        let record = substrate_bridge_channel::outbound::LatestCommitment::<Runtime>::get(
            SubNetworkId::Liberland,
        )
        .unwrap();
        let bridge_types::GenericCommitment::Sub(batch) = record.commitment else {
            panic!("Liberland commits substrate batches")
        };
        System::set_block_number(28_476_780);
        refused(
            &liberland_signing::LiberlandSource {
                batch,
                digest,
                originals: Default::default(),
            },
            SignerError::SourceAlreadyRegistered,
        );
    });
}

#[test]
fn late_source_registration_fits_a_scheduled_root_call() {
    use frame_support::dispatch::GetDispatchInfo;
    let late = late_1347();
    let call = crate::RuntimeCall::BridgeDataSigner(bridge_data_signer::Call::register_source {
        network_id: net(),
        source: late.source,
    });
    let weight = call.get_dispatch_info().call_weight;
    assert!(weight.all_lte(crate::SchedulerMaxWeight::get()));
    assert!(weight.all_lte(
        crate::BlockWeights::get()
            .get(frame_support::dispatch::DispatchClass::Normal)
            .max_extrinsic
            .unwrap()
    ));
    assert!(RegisterHistoricalLiberlandBatches::step_weight()
        .all_lte(crate::MigrationMaxServiceWeight::get()));
}

fn minted(id: H256, sender: [u8; 32], credited: [u8; 32]) {
    use bridge_types::traits::MessageStatusNotifier;
    <crate::BridgeProxy as MessageStatusNotifier<_, _, _>>::inbound_request(
        net(),
        id,
        GenericAccount::Liberland(sender.into()),
        credited.into(),
        common::DAI.into(),
        1,
        bridge_types::GenericTimepoint::Sora(28_531_000),
        bridge_types::types::MessageStatus::Done,
    );
}

fn receipts(ids: &[H256], nonce: u64) -> liberland_signing::Batch {
    liberland_signing::Batch {
        messages: ids
            .iter()
            .map(|id| bridge_types::substrate::BridgeMessage {
                payload: receipt(*id, bridge_types::types::MessageStatus::Done)
                    .encode()
                    .try_into()
                    .unwrap(),
                timepoint: bridge_types::GenericTimepoint::Sora(28_531_100),
            })
            .collect::<Vec<_>>()
            .try_into()
            .unwrap(),
        nonce,
    }
}

fn late_source(
    batch: liberland_signing::Batch,
    originals: Vec<liberland_signing::Original>,
) -> liberland_signing::LiberlandSource {
    let digest = AuxiliaryDigest {
        logs: vec![bridge_types::types::AuxiliaryDigestItem::Commitment(
            net(),
            batch.hash(),
        )],
    };
    liberland_signing::LiberlandSource {
        batch,
        digest,
        originals: originals.try_into().unwrap(),
    }
}

#[test]
fn attacker_proceeds_credited_to_the_migration_account_register_held() {
    let late = late_1347();
    sp_io::TestExternalities::default().execute_with(|| {
        enacted_with_1347(&late);
        ChannelNonces::<Runtime>::insert(SubNetworkId::Liberland, 1348);
        // The dispatcher credited this attacker-attributed transfer to the
        // migration account and reported it Done.
        let id = H256::repeat_byte(51);
        let sender = [52u8; 32];
        minted(id, sender, common::recovery::ATTACKER_MIGRATION_ACCOUNT);
        let held = late_source(
            receipts(&[id], 1347),
            vec![(id.0, [53; 32], sender, common::recovery::ATTACKER_ACCOUNT)],
        );
        let innocent = late_source(
            receipts(&[id], 1347),
            vec![(id.0, [53; 32], sender, [54; 32])],
        );
        refused(&innocent, SignerError::SourceTransferMismatch);
        let key = digest_key(&held.digest);
        frame_support::assert_ok!(register(crate::RuntimeOrigin::root(), &held));
        System::assert_last_event(
            bridge_data_signer::Event::<Runtime>::SourceRegistered {
                network_id: net(),
                data: key,
                opened: false,
            }
            .into(),
        );
        assert!(liberland_signing::source_row_for_tests(key));
        assert!(!crate::BridgeDataSigner::pending_approval(net(), key));
        frame_support::assert_noop!(
            crate::BridgeDataSigner::register_pending_approval(
                crate::RuntimeOrigin::root(),
                net(),
                key
            ),
            SignerError::RecoveryHalted
        );
    });
}

#[test]
fn a_credit_to_the_migration_account_waits_for_root_whatever_recipient_is_attested() {
    let late = late_1347();
    sp_io::TestExternalities::default().execute_with(|| {
        enacted_with_1347(&late);
        ChannelNonces::<Runtime>::insert(SubNetworkId::Liberland, 1348);
        // SORA credited an innocent sender's transfer to the migration account:
        // a direct transfer to it, or an attacker-attributed transfer attested
        // without its attacker recipient. The batch's other acknowledgement is
        // ordinary.
        let (migrated, plain) = (H256::repeat_byte(81), H256::repeat_byte(82));
        let (sender, recipient) = ([83u8; 32], [84u8; 32]);
        let migration = common::recovery::ATTACKER_MIGRATION_ACCOUNT;
        minted(migrated, sender, migration);
        minted(plain, sender, recipient);
        let source = late_source(
            receipts(&[migrated, plain], 1347),
            vec![
                (migrated.0, [85; 32], sender, migration),
                (plain.0, [86; 32], sender, recipient),
            ],
        );
        let key = digest_key(&source.digest);
        frame_support::assert_ok!(register(crate::RuntimeOrigin::root(), &source));
        System::assert_last_event(
            bridge_data_signer::Event::<Runtime>::SourceRegistered {
                network_id: net(),
                data: key,
                opened: false,
            }
            .into(),
        );
        assert!(liberland_signing::source_row_for_tests(key));
        assert!(!crate::BridgeDataSigner::pending_approval(net(), key));
        refused(&source, SignerError::SourceAlreadyRegistered);
        // Root opens it explicitly once the delivered payload is checked.
        frame_support::assert_ok!(crate::BridgeDataSigner::register_pending_approval(
            crate::RuntimeOrigin::root(),
            net(),
            key
        ));
        assert!(crate::BridgeDataSigner::pending_approval(net(), key));
    });
}

#[test]
fn a_witnessed_redirect_keeps_the_payload_recipient_and_its_hold() {
    let late = late_1347();
    sp_io::TestExternalities::default().execute_with(|| {
        enacted_with_1347(&late);
        ChannelNonces::<Runtime>::insert(SubNetworkId::Liberland, 1348);
        // A spec 144 delivery the hook did not register: the dispatcher
        // credited an attacker-attributed transfer to the migration account and
        // the observer kept the payload recipient as its witness.
        let (redirected, attested) = (H256::repeat_byte(71), H256::repeat_byte(72));
        let (sender, recipient) = ([73u8; 32], [74u8; 32]);
        let attacker = common::recovery::ATTACKER_ACCOUNT;
        minted(
            redirected,
            sender,
            common::recovery::ATTACKER_MIGRATION_ACCOUNT,
        );
        minted(attested, sender, recipient);
        liberland_signing::witness_for_tests(redirected, (H256([75; 32]), sender, attacker));
        let source = |to: [u8; 32]| {
            late_source(
                receipts(&[redirected, attested], 1347),
                vec![
                    (redirected.0, [75; 32], sender, to),
                    (attested.0, [76; 32], sender, recipient),
                ],
            )
        };
        // The witness fixes the payload recipient; the credited account cannot
        // stand in for it.
        refused(
            &source(common::recovery::ATTACKER_MIGRATION_ACCOUNT),
            SignerError::SourceWitnessMismatch,
        );
        let held = source(attacker);
        let key = digest_key(&held.digest);
        frame_support::assert_ok!(register(crate::RuntimeOrigin::root(), &held));
        System::assert_last_event(
            bridge_data_signer::Event::<Runtime>::SourceRegistered {
                network_id: net(),
                data: key,
                opened: false,
            }
            .into(),
        );
        assert!(!liberland_signing::witness_exists_for_tests(redirected));
        // The attacker endpoint keeps the round closed to Root too.
        frame_support::assert_noop!(
            crate::BridgeDataSigner::register_pending_approval(
                crate::RuntimeOrigin::root(),
                net(),
                key
            ),
            SignerError::RecoveryHalted
        );
    });
}

#[test]
fn a_mixed_batch_needs_every_original_and_honours_its_witness() {
    let late = late_1347();
    sp_io::TestExternalities::default().execute_with(|| {
        enacted_with_1347(&late);
        ChannelNonces::<Runtime>::insert(SubNetworkId::Liberland, 1348);
        let (witnessed, attested) = (H256::repeat_byte(61), H256::repeat_byte(62));
        let (sender, recipient) = ([63u8; 32], [64u8; 32]);
        minted(witnessed, sender, recipient);
        minted(attested, sender, recipient);
        liberland_signing::witness_for_tests(witnessed, (H256([65; 32]), sender, recipient));
        let both = vec![
            (witnessed.0, [65; 32], sender, recipient),
            (attested.0, [66; 32], sender, recipient),
        ];
        let source = late_source(receipts(&[witnessed, attested], 1347), both.clone());
        // Supplied originals replace witnesses for the whole batch.
        let mut partial = source.clone();
        partial.originals.pop();
        refused(&partial, SignerError::SourceTransferMismatch);
        let mut bare = source.clone();
        bare.originals = Default::default();
        refused(&bare, SignerError::SourceTransferMismatch);
        let mut wrong = source.clone();
        wrong.originals[0].1 = [67; 32];
        refused(&wrong, SignerError::SourceWitnessMismatch);
        // Two receipts of one transfer are refused.
        let twice = late_source(
            receipts(&[attested, attested], 1347),
            vec![(attested.0, [66; 32], sender, recipient)],
        );
        refused(&twice, SignerError::SourceRejected);
        frame_support::assert_ok!(register(crate::RuntimeOrigin::root(), &source));
        assert!(crate::BridgeDataSigner::pending_approval(
            net(),
            digest_key(&source.digest)
        ));
        assert!(!liberland_signing::witness_exists_for_tests(witnessed));
    });
}

#[test]
fn late_registration_needs_the_reviewed_chain_and_completed_recovery() {
    let late = late_1347();
    sp_io::TestExternalities::default().execute_with(|| {
        enacted_with_1347(&late);
        frame_system::BlockHash::<Runtime>::insert(0, H256::repeat_byte(3));
        refused(&late.source, SignerError::SourceChainNotReviewed);
        frame_system::BlockHash::<Runtime>::insert(0, H256(common::recovery::GENESIS_HASH));
        let status = b":sora-nexus:recovery:status:v1";
        let completed = sp_io::storage::get(status).unwrap();
        sp_io::storage::set(status, &[0xff]);
        refused(&late.source, SignerError::RecoveryHalted);
        sp_io::storage::set(status, &completed);
        let mut oversized = late.source.clone();
        oversized.digest.logs = vec![oversized.digest.logs[0]; 65];
        // The bound applies before the digest is hashed: a pending bit under
        // the oversized digest's key would otherwise refuse it as in use.
        let pending = [
            frame_support::storage::storage_prefix(b"BridgeDataSigner", b"PendingApprovals")
                .to_vec(),
            net().encode(),
            digest_key(&oversized.digest).encode(),
        ]
        .concat();
        sp_io::storage::set(&pending, &true.encode());
        refused(&oversized, SignerError::SourceRejected);
        sp_io::storage::clear(&pending);
        frame_support::assert_ok!(register(crate::RuntimeOrigin::root(), &late.source));
    });
}

#[test]
#[allow(deprecated)]
fn three_peers_can_approve_a_round_governance_registered() {
    use sp_core::{ecdsa, Pair};
    use sp_runtime::{traits::ValidateUnsigned, transaction_validity::TransactionSource};
    let late = late_1347();
    sp_io::TestExternalities::default().execute_with(|| {
        enacted_with_1347(&late);
        frame_support::assert_ok!(register(crate::RuntimeOrigin::root(), &late.source));
        let key = digest_key(&late.source.digest);
        let peers: Vec<_> = (1..=4).map(|v| ecdsa::Pair::from_seed(&[v; 32])).collect();
        frame_support::assert_ok!(crate::BridgeDataSigner::force_set_peers(
            crate::RuntimeOrigin::root(),
            net(),
            peers
                .iter()
                .map(Pair::public)
                .collect::<Vec<_>>()
                .try_into()
                .unwrap()
        ));
        for peer in &peers[..3] {
            let signature = peer.sign_prehashed(&key.0);
            // The relayers submit votes as unsigned transactions.
            frame_support::assert_ok!(crate::BridgeDataSigner::validate_unsigned(
                TransactionSource::External,
                &bridge_data_signer::Call::<Runtime>::approve {
                    network_id: net(),
                    data: key,
                    signature: signature.clone(),
                }
            ));
            frame_support::assert_ok!(crate::BridgeDataSigner::approve(
                crate::RuntimeOrigin::none(),
                net(),
                key,
                signature
            ));
        }
        assert_eq!(crate::BridgeDataSigner::approvals(net(), key).len(), 3);
        assert!(System::events().iter().any(|record| matches!(
            &record.event,
            crate::RuntimeEvent::BridgeDataSigner(bridge_data_signer::Event::Approved { data, .. })
                if *data == key
        )));
    });
}
