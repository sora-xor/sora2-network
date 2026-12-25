//! SORA v2 authorizations for commitments produced by the native Liberland channel.
use crate::{
    BridgeDataSigner, BridgeMaxMessagePayloadSize, BridgeMaxMessagesPerCommit, Runtime,
    RuntimeOrigin, System, ThisNetworkId,
};
use alloc::vec::Vec;
use bridge_types::{
    recovery,
    substrate::{BridgeCall, Commitment, SubstrateAppCall},
    types::{AuxiliaryDigest, AuxiliaryDigestItem, MessageDirection, MessageId, MessageStatus},
    GenericAccount, GenericCommitment, GenericNetworkId, SubNetworkId, H256,
};
use codec::{Decode, DecodeAll, DecodeWithMemTracking, Encode};
use frame_support::{
    ensure,
    pallet_prelude::{Identity, Twox64Concat},
    weights::Weight,
    BoundedVec,
};
use scale_info::TypeInfo;
use sp_runtime::{
    traits::{Hash, Keccak256},
    DispatchError,
};

pub(crate) type Batch = Commitment<BridgeMaxMessagesPerCommit, BridgeMaxMessagePayloadSize>;
/// Original message ID, original commitment hash, and both proved endpoints.
pub(crate) type Original = ([u8; 32], [u8; 32], [u8; 32], [u8; 32]);

/// Governance evidence for one SORA v2 → Liberland batch that neither the
/// historical migration nor the live hook could register: a batch an older
/// runtime issued after the compiled records, or an acknowledgement of a
/// transfer an older runtime accepted. Governance attests the batch, the
/// complete auxiliary digest of the block that committed it and each
/// acknowledged transfer as delivered (its sender and payload recipient). The
/// runtime compares the newest batch with the channel record and each
/// acknowledgement with SORA's record of the incoming transfer; an older batch,
/// the digest, the original commitment hash and the payload recipient stay
/// attested. A batch acknowledging a transfer SORA credited to the attacker
/// migration account is recorded held, whatever recipient is attested.
#[derive(Encode, Decode, DecodeWithMemTracking, Clone, PartialEq, Eq, Debug, TypeInfo)]
pub struct LiberlandSource {
    pub batch: Batch,
    pub digest: AuxiliaryDigest,
    pub originals: BoundedVec<Original, BridgeMaxMessagesPerCommit>,
}

#[derive(Encode, Decode, Clone, PartialEq, Eq)]
struct Approval {
    nonce: u64,
    commitment: H256,
    entries: Vec<Entry>,
}
#[derive(Encode, Decode, Clone, PartialEq, Eq)]
struct Entry {
    message: H256,
    original: Option<(H256, H256)>,
    endpoints: Option<([u8; 32], [u8; 32])>,
}

// Only bounded batches that `record_verified_batch` verified populate these maps:
// built locally by the migration and the live hook, or supplied with evidence by
// Root `register_source`. Retain an approval identity after closing it so
// repeating a migration cannot reopen it.
#[frame_support::storage_alias]
type LiberlandSourceApprovals = StorageMap<BridgeDataSigner, Identity, H256, Approval>;
#[frame_support::storage_alias]
type LiberlandInboundOrigins =
    StorageMap<BridgeDataSigner, Identity, H256, (H256, [u8; 32], [u8; 32])>;
// Every registration path binds an issued nonce to one approval identity (its
// batch commitment and verified entries), so a nonce never carries two batches.
#[frame_support::storage_alias]
type LiberlandSourceNonces = StorageMap<BridgeDataSigner, Twox64Concat, u64, H256>;

pub struct LiberlandSigning;

fn network() -> GenericNetworkId {
    SubNetworkId::Liberland.into()
}
fn actor_held(account: &[u8; 32]) -> bool {
    account == &common::recovery::ATTACKER_ACCOUNT
        || sp_io::storage::exists(&common::recovery::attacker_registry_account_key(account))
}
impl Approval {
    fn allowed(&self, digest: H256) -> bool {
        let net = network();
        !recovery::batch_quarantined(1, net, self.nonce)
            && !recovery::commitment_quarantined(net, self.commitment)
            && !recovery::commitment_quarantined(net, digest)
            && self.entries.iter().all(|entry| {
                !recovery::message_quarantined(net, entry.message)
                    && entry.original.is_none_or(|(id, hash)| {
                        !recovery::message_quarantined(net, id)
                            && !recovery::commitment_quarantined(net, hash)
                    })
                    && entry
                        .endpoints
                        .is_none_or(|(a, b)| !actor_held(&a) && !actor_held(&b))
            })
    }
}
impl bridge_data_signer::ApprovalGuard for LiberlandSigning {
    type Source = LiberlandSource;

    fn allowed(net: GenericNetworkId, digest: H256) -> bool {
        if net != network() {
            return true;
        }
        !BridgeDataSigner::source_window_closed(net, digest)
            && LiberlandSourceApprovals::get(digest)
                .is_some_and(|approval| approval.allowed(digest))
    }

    /// Root only (checked by the caller). Accepts only nonces issued after the
    /// compiled records that no other path registered: one nonce, one
    /// registration. Never reopens a digest that has a row, a closed window, a
    /// pending bit or votes. Records a batch held if SORA credited any
    /// acknowledged transfer to the attacker migration account. A round opened
    /// while the guardian halt is active waits until the relayers resume.
    fn register_source(
        net: GenericNetworkId,
        source: LiberlandSource,
    ) -> Result<(H256, bool), DispatchError> {
        use bridge_data_signer::Error;
        ensure!(net == network(), Error::<Runtime>::NetworkNotSupported);
        ensure!(
            crate::liberland_history::RegisterHistoricalLiberlandBatches::on_reviewed_chain(),
            Error::<Runtime>::SourceChainNotReviewed
        );
        let LiberlandSource {
            batch,
            digest,
            originals,
        } = source;
        let src = SubNetworkId::Liberland;
        let issued = substrate_bridge_channel::outbound::ChannelNonces::<Runtime>::get(src);
        ensure!(
            batch.nonce > crate::liberland_history::last_historical_nonce()
                && batch.nonce <= issued,
            Error::<Runtime>::SourceNotIssued
        );
        // The live hook owns the batch committed in the parent block. After
        // that block the newest batch must equal the channel's own record.
        ensure!(
            batch.nonce < issued
                || substrate_bridge_channel::outbound::LatestCommitment::<Runtime>::get(src)
                    .is_some_and(|record| {
                        record.block_number.saturating_add(1) < System::block_number()
                            && matches!(&record.commitment, GenericCommitment::Sub(current) if *current == batch)
                    }),
            Error::<Runtime>::SourceNotLatest
        );
        // The same bound as the leaf provider and `record_verified_batch`,
        // applied before the digest is hashed.
        ensure!(digest.logs.len() <= 64, Error::<Runtime>::SourceRejected);
        let key = Keccak256::hash_of(&digest);
        ensure!(
            !LiberlandSourceNonces::contains_key(batch.nonce)
                && !LiberlandSourceApprovals::contains_key(key),
            Error::<Runtime>::SourceAlreadyRegistered
        );
        ensure!(
            !BridgeDataSigner::source_window_closed(net, key)
                && !BridgeDataSigner::pending_approval(net, key)
                && BridgeDataSigner::approvals(net, key).is_empty(),
            Error::<Runtime>::SourceWindowInUse
        );
        // A witness recorded by this runtime's delivery observer outranks evidence.
        ensure!(
            originals.iter().all(|(id, commitment, sender, recipient)| {
                LiberlandInboundOrigins::get(H256(*id))
                    .is_none_or(|known| known == (H256(*commitment), *sender, *recipient))
            }),
            Error::<Runtime>::SourceWitnessMismatch
        );
        let migrated = transfers_recorded(&batch, &originals)
            .ok_or(Error::<Runtime>::SourceTransferMismatch)?;
        // Only the attested payload recipient tells an attacker-attributed
        // credit from a direct transfer to the migration account, so such a
        // batch never opens on that attestation: Root opens it with
        // `register_pending_approval` after checking the delivered payload, and
        // the guard still refuses an attacker endpoint.
        let opened = record_verified_batch(&batch, &digest, &originals, !migrated);
        ensure!(
            LiberlandSourceApprovals::contains_key(key),
            Error::<Runtime>::SourceRejected
        );
        // Supplied originals took the place of these witnesses; retire them as
        // the hook retires the ones it uses.
        for (id, ..) in originals.iter() {
            LiberlandInboundOrigins::remove(H256(*id));
        }
        Ok((key, opened))
    }

    fn source_weight(net: GenericNetworkId) -> Weight {
        if net != network() {
            return Weight::zero();
        }
        // Channel state, index, window and leftover checks; per message a
        // witness, two bridge-proxy rows, a replacement lookup (two policy
        // reads) and two attacker-registry reads; then the same row checks and
        // opening as the live hook, for a full batch; witnesses retired.
        let count = BridgeMaxMessagesPerCommit::get() as u64;
        let reads = 56 + 24 * count;
        <Runtime as frame_system::Config>::DbWeight::get()
            .reads_writes(reads, 8 + 2 * count)
            .saturating_add(Weight::from_parts(
                150_000_000 + 25_000_000 * count,
                4096 * reads,
            ))
    }

    fn signature_allowed(net: GenericNetworkId, sig: &sp_core::ecdsa::Signature) -> bool {
        !matches!(net, GenericNetworkId::Sub(_))
            || common::eth::is_canonical_ecdsa_signature(&sig.0)
    }

    fn weight(net: GenericNetworkId) -> Weight {
        if net != network() {
            return Weight::zero();
        }
        let reads = 6 + 8 * BridgeMaxMessagesPerCommit::get() as u64;
        <Runtime as frame_system::Config>::DbWeight::get()
            .reads(reads)
            .saturating_add(Weight::from_parts(25_000_000, reads * 4096))
    }
}

/// SORA's own record of each acknowledged incoming transfer: a `Done` receipt
/// needs the bridge-proxy row the successful mint wrote, with the same sender
/// and the account the dispatcher credited for the payload recipient; a
/// `Failed` receipt needs its absence (a failed mint writes none). The row keeps
/// the payload endpoints, as the compiled records and delivery witnesses do.
/// `None` on any mismatch; otherwise whether a `Done` receipt's transfer was
/// credited to the attacker migration account.
fn transfers_recorded(batch: &Batch, originals: &[Original]) -> Option<bool> {
    let net = network();
    let mut migrated = false;
    for message in batch.messages.iter() {
        let Ok(BridgeCall::SubstrateApp(SubstrateAppCall::ReportTransferResult {
            message_id,
            message_status,
        })) = BridgeCall::decode_all(&mut &message.payload[..])
        else {
            // `record_verified_batch` judges every other message.
            continue;
        };
        let recipient = bridge_proxy::Pallet::<Runtime>::sender(net, message_id);
        match message_status {
            MessageStatus::Done => {
                let (Some(recorded), Some((_, (sender, expected)))) =
                    (recipient, original_entry(message_id, originals))
                else {
                    return None;
                };
                let credited_account = <[u8; 32]>::from(recorded.clone());
                let minted = credited(&credited_account, &sender, &expected)
                    && bridge_proxy::Pallet::<Runtime>::transactions((net, recorded), message_id)
                        .is_some_and(|request| {
                            request.direction() == MessageDirection::Inbound
                                && request.status() == MessageStatus::Done
                                && matches!(request.source(),
                                    GenericAccount::Liberland(account) | GenericAccount::Sora(account)
                                        if <[u8; 32]>::from(account.clone()) == sender)
                        });
                if !minted {
                    return None;
                }
                migrated |= credited_account == common::recovery::ATTACKER_MIGRATION_ACCOUNT;
            }
            MessageStatus::Failed if recipient.is_none() => {}
            _ => return None,
        }
    }
    Some(migrated)
}

/// After the recovery the inbound dispatcher credits an attacker-attributed
/// transfer to the attacker migration account and a SORA recipient with a
/// recovery replacement to that replacement
/// (`incident_recovery_incoming::dispatch_authenticated`); otherwise it credits
/// the payload recipient. A credit to the migration account therefore passes
/// with either an attacker endpoint or that account as the supplied recipient
/// (a direct transfer to it); `register_source` records either batch held.
fn credited(recorded: &[u8; 32], sender: &[u8; 32], recipient: &[u8; 32]) -> bool {
    recorded == recipient
        || (recorded == &common::recovery::ATTACKER_MIGRATION_ACCOUNT
            && (actor_held(sender) || actor_held(recipient)))
        || crate::incident_recovery::replacement(&crate::AccountId::from(*recipient))
            .ok()
            .flatten()
            .is_some_and(|replacement| <[u8; 32]>::from(replacement) == *recorded)
}

fn original_entry(
    id: H256,
    originals: &[Original],
) -> Option<((H256, H256), ([u8; 32], [u8; 32]))> {
    let (commitment, sender, recipient) = if originals.is_empty() {
        LiberlandInboundOrigins::get(id)?
    } else {
        let mut matches = originals.iter().filter(|(original, ..)| *original == id.0);
        let (_, commitment, sender, recipient) = *matches.next()?;
        if matches.next().is_some() {
            return None;
        }
        (H256(commitment), sender, recipient)
    };
    Some(((id, commitment), (sender, recipient)))
}

/// The historical caller authenticates its complete digest and original transfers
/// against pinned source evidence. The live caller reads only the parent-block
/// digest, channel nonce and channel commitment. The only extrinsic entry point is
/// Root `register_source`, for nonces issued after the compiled records that no
/// other path registered.
pub(crate) fn register_verified_batch(
    batch: &Batch,
    digest: &AuxiliaryDigest,
    originals: &[Original],
) -> bool {
    record_verified_batch(batch, digest, originals, true)
}

/// Preserve the historical signing identity without opening its approval window.
pub(crate) fn record_held_batch(batch: &Batch, digest: &AuxiliaryDigest, originals: &[Original]) {
    record_verified_batch(batch, digest, originals, false);
}

fn record_verified_batch(
    batch: &Batch,
    digest: &AuxiliaryDigest,
    originals: &[Original],
    open: bool,
) -> bool {
    let net = network();
    if batch.nonce == 0
        || batch.messages.is_empty()
        || digest.logs.len() > 64
        || originals.len() > batch.messages.len()
        || recovery::recovery_in_progress()
    {
        return false;
    }
    let commitment = batch.hash();
    let mut matches = digest
        .logs
        .iter()
        .filter_map(|AuxiliaryDigestItem::Commitment(n, hash)| (*n == net).then_some(*hash));
    if matches.next() != Some(commitment) || matches.next().is_some() {
        return false;
    }
    let digest = Keccak256::hash_of(digest);
    if LiberlandSourceApprovals::contains_key(digest) {
        return false;
    }
    let mut entries = Vec::with_capacity(batch.messages.len());
    let mut used_originals = 0;
    for (index, message) in batch.messages.iter().enumerate() {
        let Ok(call) = BridgeCall::decode_all(&mut &message.payload[..]) else {
            return false;
        };
        if call.encode().as_slice() != &message.payload[..] {
            return false;
        }
        let (original, endpoints) = match call {
            BridgeCall::SubstrateApp(SubstrateAppCall::ReportTransferResult {
                message_id,
                message_status: MessageStatus::Done | MessageStatus::Failed,
            }) => {
                let Some((original, endpoints)) = original_entry(message_id, originals) else {
                    return false;
                };
                if entries
                    .iter()
                    .any(|entry: &Entry| entry.original.is_some_and(|(id, _)| id == message_id))
                {
                    return false;
                }
                used_originals += 1;
                (Some(original), Some(endpoints))
            }
            BridgeCall::SubstrateApp(SubstrateAppCall::Transfer {
                sender: GenericAccount::Sora(sender),
                recipient: GenericAccount::Liberland(recipient) | GenericAccount::Sora(recipient),
                ..
            }) => (None, Some((sender.into(), recipient.into()))),
            // These channels carry native protocol controls as well as transfers.
            BridgeCall::SubstrateApp(
                SubstrateAppCall::RegisterAsset { .. }
                | SubstrateAppCall::FinalizeAssetRegistration { .. },
            )
            | BridgeCall::MultisigVerifier(_)
            | BridgeCall::DataSigner(_) => (None, None),
            _ => return false,
        };
        entries.push(Entry {
            message: MessageId::batched(ThisNetworkId::get(), net, batch.nonce, index as u64)
                .hash(),
            original,
            endpoints,
        });
    }
    if !originals.is_empty() && used_originals != originals.len() {
        return false;
    }
    let approval = Approval {
        nonce: batch.nonce,
        commitment,
        entries,
    };
    let identity = H256(sp_io::hashing::blake2_256(&approval.encode()));
    let indexed = LiberlandSourceNonces::get(batch.nonce);
    if indexed.is_some_and(|known| known != identity) {
        return false;
    }
    let should_open = open
        && !BridgeDataSigner::source_window_closed(net, digest)
        && approval.allowed(digest)
        && !BridgeDataSigner::pending_approval(net, digest)
        && BridgeDataSigner::approvals(net, digest).is_empty();
    // Root registration and votes require this exact source identity. The hook
    // cannot interleave with another call. Roll back a failed opening before
    // consuming any original witness, so verified source processing can retry.
    LiberlandSourceApprovals::insert(digest, &approval);
    if indexed.is_none() {
        LiberlandSourceNonces::insert(batch.nonce, identity);
    }
    if should_open
        && BridgeDataSigner::register_pending_approval(RuntimeOrigin::root(), net, digest).is_err()
    {
        LiberlandSourceApprovals::remove(digest);
        if indexed.is_none() {
            LiberlandSourceNonces::remove(batch.nonce);
        }
        return false;
    }
    if originals.is_empty() {
        for entry in &approval.entries {
            if let Some((id, _)) = entry.original {
                LiberlandInboundOrigins::remove(id);
            }
        }
    }
    should_open
}

#[cfg(test)]
pub(crate) fn witness_for_tests(id: H256, origin: (H256, [u8; 32], [u8; 32])) {
    LiberlandInboundOrigins::insert(id, origin);
}

#[cfg(test)]
pub(crate) fn source_row_for_tests(digest: H256) -> bool {
    LiberlandSourceApprovals::contains_key(digest)
}

#[cfg(test)]
pub(crate) fn nonce_identity_for_tests(nonce: u64) -> Option<H256> {
    LiberlandSourceNonces::get(nonce)
}

#[cfg(test)]
pub(crate) fn witness_exists_for_tests(id: H256) -> bool {
    LiberlandInboundOrigins::contains_key(id)
}

impl leaf_provider::DigestConsumer<u32> for LiberlandSigning {
    fn consume(parent: u32, digest: AuxiliaryDigest) -> Weight {
        let db = <Runtime as frame_system::Config>::DbWeight::get();
        if !digest
            .logs
            .iter()
            .any(|AuxiliaryDigestItem::Commitment(n, _)| *n == network())
        {
            return Weight::zero();
        }
        let src = SubNetworkId::Liberland;
        let Some(record) =
            substrate_bridge_channel::outbound::LatestCommitment::<Runtime>::get(src)
        else {
            return db.reads(1);
        };
        let GenericCommitment::Sub(batch) = record.commitment else {
            return db.reads(1);
        };
        let count = batch.messages.len() as u64;
        if record.block_number == parent
            && batch.nonce == substrate_bridge_channel::outbound::ChannelNonces::<Runtime>::get(src)
        {
            register_verified_batch(&batch, &digest, &[]);
        }
        let reads = 43 + 18 * count;
        db.reads_writes(reads, 7 + count)
            .saturating_add(Weight::from_parts(
                100_000_000 + 20_000_000 * count,
                4096 * reads,
            ))
    }
}

impl substrate_bridge_channel::inbound::DeliveryObserver for LiberlandSigning {
    fn delivered(net: SubNetworkId, commitment: H256, id: H256, payload: &[u8]) {
        if net != SubNetworkId::Liberland {
            return;
        }
        let Ok(BridgeCall::SubstrateApp(SubstrateAppCall::Transfer {
            sender: GenericAccount::Liberland(sender) | GenericAccount::Sora(sender),
            recipient: GenericAccount::Sora(recipient) | GenericAccount::Liberland(recipient),
            ..
        })) = BridgeCall::decode_all(&mut &payload[..])
        else {
            return;
        };
        // A rejected dispatch may never have emitted a response. Only keep a
        // witness if the native queue actually ends in the matching acknowledgement.
        let queue = substrate_bridge_channel::outbound::Pallet::<Runtime>::recovery_queue(net);
        if queue.last().is_some_and(|msg| matches!(BridgeCall::decode_all(&mut &msg.payload[..]), Ok(BridgeCall::SubstrateApp(SubstrateAppCall::ReportTransferResult{message_id,..})) if message_id == id)) {
            LiberlandInboundOrigins::insert(id, (commitment, <[u8;32]>::from(sender), <[u8;32]>::from(recipient)));
        }
    }
    fn weight(messages: u32) -> Weight {
        let count = u64::from(messages);
        <Runtime as frame_system::Config>::DbWeight::get()
            .reads_writes(count, count)
            .saturating_add(Weight::from_parts(15_000_000, 16_384).saturating_mul(count))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{LeafProvider, SubstrateBridgeOutboundChannel as Channel, System};
    use bridge_types::{
        traits::{AuxiliaryDigestHandler, OutboundChannel},
        GenericAssetId, GenericBalance,
    };
    use frame_support::{assert_err_ignore_postinfo, assert_ok, traits::Hooks};
    use leaf_provider::DigestConsumer;
    use sp_core::{ecdsa, Pair};
    #[allow(deprecated)]
    use sp_runtime::{traits::ValidateUnsigned, transaction_validity::TransactionSource};
    use substrate_bridge_channel::inbound::DeliveryObserver;

    fn transfer(sender: GenericAccount, recipient: GenericAccount) -> BridgeCall {
        BridgeCall::SubstrateApp(SubstrateAppCall::Transfer {
            sender,
            recipient,
            asset_id: GenericAssetId::Sora(common::DAI.into()),
            amount: GenericBalance::Substrate(10),
        })
    }

    fn setup() -> Vec<ecdsa::Pair> {
        System::set_block_number(10);
        let peers: Vec<_> = (1..=4).map(|v| ecdsa::Pair::from_seed(&[v; 32])).collect();
        assert_ok!(BridgeDataSigner::register_network(
            RuntimeOrigin::root(),
            network(),
            peers
                .iter()
                .map(Pair::public)
                .collect::<Vec<_>>()
                .try_into()
                .unwrap()
        ));
        peers
    }

    fn submit(call: BridgeCall) {
        assert_ok!(Channel::submit(
            SubNetworkId::Liberland,
            &frame_system::RawOrigin::Root,
            &call.encode(),
            ()
        ));
    }

    #[test]
    #[allow(deprecated)]
    fn liberland_parent_digest_opens_only_the_canonical_round_and_keeps_votes_on_replay() {
        sp_io::TestExternalities::default().execute_with(|| {
            let peers = setup();
            let arbitrary = H256::repeat_byte(97);
            assert_err_ignore_postinfo!(
                BridgeDataSigner::register_pending_approval(
                    RuntimeOrigin::root(),
                    network(),
                    arbitrary
                ),
                bridge_data_signer::Error::<Runtime>::RecoveryHalted
            );
            // Model a manual pending bit left by a pre-upgrade runtime.
            let unbound = [
                frame_support::storage::storage_prefix(b"BridgeDataSigner", b"PendingApprovals")
                    .to_vec(),
                network().encode(),
                arbitrary.encode(),
            ]
            .concat();
            sp_io::storage::set(&unbound, &true.encode());
            let signature = peers[0].sign_prehashed(&arbitrary.0);
            let vote = bridge_data_signer::Call::<Runtime>::approve {
                network_id: network(),
                data: arbitrary,
                signature: signature.clone(),
            };
            assert!(
                BridgeDataSigner::validate_unsigned(TransactionSource::External, &vote).is_err()
            );
            assert_err_ignore_postinfo!(
                BridgeDataSigner::approve(RuntimeOrigin::none(), network(), arbitrary, signature),
                bridge_data_signer::Error::<Runtime>::RecoveryHalted
            );
            let actor = [11u8; 32];
            submit(transfer(
                GenericAccount::Sora(actor.into()),
                GenericAccount::Liberland([12; 32].into()),
            ));
            let other =
                AuxiliaryDigestItem::Commitment(SubNetworkId::Kusama.into(), H256::repeat_byte(14));
            LeafProvider::add_item(other);
            Channel::on_finalize(10);
            let logs = LeafProvider::latest_digest().unwrap();
            assert_eq!(logs.len(), 2);
            let target = logs[1];
            let full = AuxiliaryDigest { logs };
            let digest = Keccak256::hash_of(&full);
            let record = substrate_bridge_channel::outbound::LatestCommitment::<Runtime>::get(
                SubNetworkId::Liberland,
            )
            .unwrap();
            assert!(!BridgeDataSigner::pending_approval(network(), digest));
            // An old commitment or two competing items for the same destination
            // supply no signing authority, even if one of their hashes matches.
            LiberlandSigning::consume(9, full.clone());
            LiberlandSigning::consume(
                10,
                AuxiliaryDigest {
                    logs: vec![target, target],
                },
            );
            assert!(!BridgeDataSigner::pending_approval(network(), digest));
            let duplicated = Keccak256::hash_of(&AuxiliaryDigest {
                logs: vec![target, target],
            });
            assert!(!BridgeDataSigner::pending_approval(network(), duplicated));
            System::set_block_number(11);
            LeafProvider::on_initialize(11);
            assert!(LeafProvider::latest_digest().is_none());
            assert!(BridgeDataSigner::pending_approval(network(), digest));
            for wrong in [
                record.commitment.hash(),
                Keccak256::hash_of(&AuxiliaryDigest { logs: vec![target] }),
                Keccak256::hash_of(&AuxiliaryDigest {
                    logs: vec![target, other],
                }),
            ] {
                let wrong_vote = bridge_data_signer::Call::<Runtime>::approve {
                    network_id: network(),
                    data: wrong,
                    signature: peers[0].sign_prehashed(&wrong.0),
                };
                assert!(BridgeDataSigner::validate_unsigned(
                    TransactionSource::External,
                    &wrong_vote
                )
                .is_err());
                assert!(!BridgeDataSigner::pending_approval(network(), wrong));
            }
            let sign = |peer: &ecdsa::Pair| bridge_data_signer::Call::<Runtime>::approve {
                network_id: network(),
                data: digest,
                signature: peer.sign_prehashed(&digest.0),
            };
            let mut noncanonical = peers[0].sign_prehashed(&digest.0);
            noncanonical.0[64] = 27;
            let vote = bridge_data_signer::Call::<Runtime>::approve {
                network_id: network(),
                data: digest,
                signature: noncanonical.clone(),
            };
            assert!(
                BridgeDataSigner::validate_unsigned(TransactionSource::External, &vote).is_err()
            );
            assert_err_ignore_postinfo!(
                BridgeDataSigner::approve(RuntimeOrigin::none(), network(), digest, noncanonical),
                bridge_data_signer::Error::<Runtime>::FailedToVerifySignature
            );
            for peer in &peers[..3] {
                assert_ok!(BridgeDataSigner::validate_unsigned(
                    TransactionSource::External,
                    &sign(peer)
                ));
                assert_ok!(BridgeDataSigner::approve(
                    RuntimeOrigin::none(),
                    network(),
                    digest,
                    peer.sign_prehashed(&digest.0)
                ));
            }
            let approvals = BridgeDataSigner::approvals(network(), digest);
            LiberlandSigning::consume(10, full.clone());
            assert_eq!(BridgeDataSigner::approvals(network(), digest), approvals);
            let marker = common::recovery::attacker_registry_account_key(&actor);
            sp_io::storage::set(&marker, &[]);
            assert!(BridgeDataSigner::validate_unsigned(
                TransactionSource::External,
                &sign(&peers[3])
            )
            .is_err());
            assert_err_ignore_postinfo!(
                BridgeDataSigner::approve(
                    RuntimeOrigin::none(),
                    network(),
                    digest,
                    peers[3].sign_prehashed(&digest.0)
                ),
                bridge_data_signer::Error::<Runtime>::RecoveryHalted
            );
            assert_eq!(BridgeDataSigner::approvals(network(), digest), approvals);
            sp_io::storage::clear(&marker);
            assert_ok!(BridgeDataSigner::clear_pending_approval(
                RuntimeOrigin::root(),
                network(),
                digest
            ));
            LiberlandSigning::consume(10, full);
            assert!(!BridgeDataSigner::pending_approval(network(), digest));
            assert_err_ignore_postinfo!(
                BridgeDataSigner::register_pending_approval(
                    RuntimeOrigin::root(),
                    network(),
                    digest
                ),
                bridge_data_signer::Error::<Runtime>::RecoveryHalted
            );
        });
    }

    #[test]
    fn transfers_recorded_accepts_only_the_account_the_dispatcher_credits() {
        use bridge_types::traits::MessageStatusNotifier;
        sp_io::TestExternalities::default().execute_with(|| {
            System::set_block_number(10);
            let (sender, old, new, other) = ([41u8; 32], [42u8; 32], [43u8; 32], [44u8; 32]);
            let policy = common::recovery::RecoveryPolicy {
                format_version: 2,
                authorization_domain: common::recovery::RecoveryDomain::public_fixture(),
                checkpoint_hash: common::recovery::CHECKPOINT_HASH,
                checkpoint_state_root: common::recovery::CHECKPOINT_STATE_ROOT,
                replacements: vec![common::recovery::AccountReplacement {
                    old: crate::AccountId::new(old),
                    new: crate::AccountId::new(new),
                }],
                council: vec![crate::AccountId::new([8; 32])],
                chunk_hashes: vec![[2; 32]],
                audit_chunk_hashes: vec![[3; 32]],
                evidence_commitment: [4; 32],
                terminal_audit_commitment: [5; 32],
            };
            sp_io::storage::set(common::recovery::POLICY_STORAGE_KEY, &policy.commitment());
            let minted = |id: H256, from: [u8; 32], to: [u8; 32]| {
                <crate::BridgeProxy as MessageStatusNotifier<_, _, _>>::inbound_request(
                    network(),
                    id,
                    GenericAccount::Liberland(from.into()),
                    to.into(),
                    common::DAI.into(),
                    1,
                    bridge_types::GenericTimepoint::Sora(9),
                    MessageStatus::Done,
                );
            };
            let receipt = |id: H256, status: MessageStatus| Batch {
                messages: vec![bridge_types::substrate::BridgeMessage {
                    payload: BridgeCall::SubstrateApp(SubstrateAppCall::ReportTransferResult {
                        message_id: id,
                        message_status: status,
                    })
                    .encode()
                    .try_into()
                    .unwrap(),
                    timepoint: bridge_types::GenericTimepoint::Sora(10),
                }]
                .try_into()
                .unwrap(),
                nonce: 7,
            };
            let original = |id: H256, from: [u8; 32], to: [u8; 32]| -> Vec<Original> {
                vec![(id.0, [6; 32], from, to)]
            };
            crate::incident_recovery::with_test_policy(&policy, || {
                // A payload recipient with a recovery replacement is credited to it.
                let replaced = H256::repeat_byte(1);
                minted(replaced, sender, new);
                let done = receipt(replaced, MessageStatus::Done);
                assert_eq!(
                    transfers_recorded(&done, &original(replaced, sender, old)),
                    Some(false)
                );
                assert_eq!(
                    transfers_recorded(&done, &original(replaced, sender, new)),
                    Some(false)
                );
                assert_eq!(
                    transfers_recorded(&done, &original(replaced, sender, other)),
                    None
                );
                assert_eq!(
                    transfers_recorded(&done, &original(replaced, other, old)),
                    None
                );
                assert_eq!(transfers_recorded(&done, &[]), None);
                // A delivery witness supplies the payload recipient when no
                // originals are given; the redirect is resolved the same way.
                witness_for_tests(replaced, (H256([6; 32]), sender, old));
                assert_eq!(transfers_recorded(&done, &[]), Some(false));
                witness_for_tests(replaced, (H256([6; 32]), sender, other));
                assert_eq!(transfers_recorded(&done, &[]), None);
                LiberlandInboundOrigins::remove(replaced);
                // A minted transfer has no Failed receipt; a failed mint wrote no row.
                assert_eq!(
                    transfers_recorded(
                        &receipt(replaced, MessageStatus::Failed),
                        &original(replaced, sender, old)
                    ),
                    None
                );
                let unminted = H256::repeat_byte(2);
                assert_eq!(
                    transfers_recorded(
                        &receipt(unminted, MessageStatus::Failed),
                        &original(unminted, sender, old)
                    ),
                    Some(false)
                );
                assert_eq!(
                    transfers_recorded(
                        &receipt(unminted, MessageStatus::Done),
                        &original(unminted, sender, old)
                    ),
                    None
                );
                // Attacker proceeds are credited to the migration account. The
                // supplied recipient must be an attacker identity or the
                // migration account itself (a direct transfer to it); either
                // way the batch is reported for a hold.
                let migrated = H256::repeat_byte(3);
                minted(
                    migrated,
                    sender,
                    common::recovery::ATTACKER_MIGRATION_ACCOUNT,
                );
                let done = receipt(migrated, MessageStatus::Done);
                assert_eq!(
                    transfers_recorded(&done, &original(migrated, sender, other)),
                    None
                );
                assert_eq!(
                    transfers_recorded(
                        &done,
                        &original(migrated, sender, common::recovery::ATTACKER_ACCOUNT)
                    ),
                    Some(true)
                );
                assert_eq!(
                    transfers_recorded(
                        &done,
                        &original(
                            migrated,
                            sender,
                            common::recovery::ATTACKER_MIGRATION_ACCOUNT
                        )
                    ),
                    Some(true)
                );
                // The recorded sender still has to match the supplied one.
                assert_eq!(
                    transfers_recorded(
                        &done,
                        &original(migrated, common::recovery::ATTACKER_ACCOUNT, other)
                    ),
                    None
                );
                let from_attacker = H256::repeat_byte(4);
                minted(
                    from_attacker,
                    common::recovery::ATTACKER_ACCOUNT,
                    common::recovery::ATTACKER_MIGRATION_ACCOUNT,
                );
                assert_eq!(
                    transfers_recorded(
                        &receipt(from_attacker, MessageStatus::Done),
                        &original(from_attacker, common::recovery::ATTACKER_ACCOUNT, other)
                    ),
                    Some(true)
                );
                let registered = [45u8; 32];
                sp_io::storage::set(
                    &common::recovery::attacker_registry_account_key(&registered),
                    &[],
                );
                assert_eq!(
                    transfers_recorded(&done, &original(migrated, sender, registered)),
                    Some(true)
                );
                // One migrated acknowledgement marks the whole batch, in either order.
                for ids in [[migrated, replaced], [replaced, migrated]] {
                    let mut both = receipt(ids[0], MessageStatus::Done);
                    both.messages
                        .try_push(receipt(ids[1], MessageStatus::Done).messages[0].clone())
                        .unwrap();
                    let originals = [
                        original(
                            migrated,
                            sender,
                            common::recovery::ATTACKER_MIGRATION_ACCOUNT,
                        ),
                        original(replaced, sender, old),
                    ]
                    .concat();
                    assert_eq!(transfers_recorded(&both, &originals), Some(true));
                }
            });
            // A replacement is credited only under the admitted policy commitment.
            sp_io::storage::set(common::recovery::POLICY_STORAGE_KEY, &[9; 32]);
            crate::incident_recovery::with_test_policy(&policy, || {
                let replaced = H256::repeat_byte(1);
                let done = receipt(replaced, MessageStatus::Done);
                assert_eq!(
                    transfers_recorded(&done, &original(replaced, sender, old)),
                    None
                );
                assert_eq!(
                    transfers_recorded(&done, &original(replaced, sender, new)),
                    Some(false)
                );
            });
        });
    }

    #[test]
    fn liberland_receipt_inherits_original_holds_and_requires_verified_endpoints() {
        sp_io::TestExternalities::default().execute_with(|| {
            setup();
            let actor = [11u8; 32];
            let original = H256::repeat_byte(17);
            let id = H256::repeat_byte(18);
            submit(BridgeCall::SubstrateApp(
                SubstrateAppCall::ReportTransferResult {
                    message_id: id,
                    message_status: MessageStatus::Done,
                },
            ));
            let payload = transfer(
                GenericAccount::Liberland(actor.into()),
                GenericAccount::Sora([12; 32].into()),
            )
            .encode();
            LiberlandSigning::delivered(SubNetworkId::Kusama, original, id, &payload);
            assert!(!LiberlandInboundOrigins::contains_key(id));
            LiberlandSigning::delivered(SubNetworkId::Liberland, original, id, &payload);
            Channel::on_finalize(10);
            let digest = AuxiliaryDigest {
                logs: LeafProvider::latest_digest().unwrap(),
            };
            let hash = Keccak256::hash_of(&digest);
            let peer_key = [
                frame_support::storage::storage_prefix(b"BridgeDataSigner", b"Peers").to_vec(),
                network().encode(),
            ]
            .concat();
            let peers = sp_io::storage::get(&peer_key).unwrap();
            sp_io::storage::clear(&peer_key);
            LiberlandSigning::consume(10, digest.clone());
            assert!(!LiberlandSourceApprovals::contains_key(hash));
            assert!(LiberlandSourceNonces::get(1).is_none());
            assert!(LiberlandInboundOrigins::contains_key(id));
            sp_io::storage::set(&peer_key, &peers);
            let marker = recovery::historical_commitment_key(network(), original);
            sp_io::storage::set(&marker, &[]);
            System::set_block_number(11);
            LeafProvider::on_initialize(11);
            assert!(!BridgeDataSigner::pending_approval(network(), hash));
            assert!(!LiberlandInboundOrigins::contains_key(id));
            assert_err_ignore_postinfo!(
                BridgeDataSigner::register_pending_approval(RuntimeOrigin::root(), network(), hash),
                bridge_data_signer::Error::<Runtime>::RecoveryHalted
            );
            sp_io::storage::clear(&marker);
            // Repeating the block does not reinterpret a previously held round.
            LiberlandSigning::consume(10, digest);
            assert!(!BridgeDataSigner::pending_approval(network(), hash));
            // Governance can explicitly release this authenticated round once
            // the dynamic hold clears. Its approval window was never closed.
            assert_ok!(BridgeDataSigner::register_pending_approval(
                RuntimeOrigin::root(),
                network(),
                hash
            ));
            assert!(BridgeDataSigner::pending_approval(network(), hash));
        });
    }
}
