//! Recover the reviewed SORA v2 → Liberland approval rounds issued before spec 144.
//! Only the twenty finalized source records compiled into this release are considered.
use crate::{liberland_signing, Runtime, System};
use bridge_types::{recovery, types::AuxiliaryDigest, GenericNetworkId, SubNetworkId};
use codec::DecodeAll;
use frame_support::{
    migrations::{MigrationId, SteppedMigration, SteppedMigrationError},
    weights::{Weight, WeightMeter},
};
use hex_literal::hex;
use sp_core::H256;
use substrate_bridge_channel::outbound::ChannelNonces;

struct HistoricalBatch {
    nonce: u64,
    height: u32,
    block_hash: [u8; 32],
    batch: &'static [u8],
    digest: &'static [u8],
    originals: &'static [liberland_signing::Original],
}

mod records;
const RECOVERY_CONTEXT: [u8; 32] =
    hex!("5eaff6fc578529afe5b48fb695eadcc6c4d5e3160de39993dcf318b0ad41e59e");

pub struct RegisterHistoricalLiberlandBatches;

/// The last nonce compiled into this release; later issuance needs `register_source`.
pub(crate) fn last_historical_nonce() -> u64 {
    records::BATCHES[records::BATCHES.len() - 1].nonce
}

impl RegisterHistoricalLiberlandBatches {
    fn step_weight() -> Weight {
        // At most two messages per reviewed record. Cover lifecycle reads, both
        // approval checks, all original and outer markers, signer state and events.
        <Runtime as frame_system::Config>::DbWeight::get()
            .reads_writes(220, 8)
            .saturating_add(Weight::from_parts(250_000_000, 900 * 1024))
    }

    pub(crate) fn on_reviewed_chain() -> bool {
        let genesis = common::recovery::GENESIS_HASH;
        System::block_hash(0) == H256(genesis)
            && crate::BridgeDataSigner::peers(GenericNetworkId::Sub(SubNetworkId::Liberland))
                .is_some()
            && recovery::completion().is_ok_and(|value| {
                value.is_some_and(|receipt| receipt.context_hash(genesis) == RECOVERY_CONTEXT)
            })
    }

    fn process(record: &HistoricalBatch) -> Result<(), SteppedMigrationError> {
        // Finalized source roots are pinned in this upgrade. Where a block hash
        // is still in System's history it must also match local ancestry.
        let retained = System::block_hash(record.height);
        if System::block_number() <= record.height
            || (retained != H256::zero() && retained != H256(record.block_hash))
            || ChannelNonces::<Runtime>::get(SubNetworkId::Liberland) < record.nonce
        {
            return Ok(());
        }
        let batch = liberland_signing::Batch::decode_all(&mut &record.batch[..])
            .map_err(|_| SteppedMigrationError::Failed)?;
        let digest = AuxiliaryDigest::decode_all(&mut &record.digest[..])
            .map_err(|_| SteppedMigrationError::Failed)?;
        if batch.nonce != record.nonce {
            return Err(SteppedMigrationError::Failed);
        }
        match record.nonce {
            // These three transfers and one commitment were held at review.
            // Never open their rounds as a side effect of this migration.
            1328..=1330 | 1344 => {
                liberland_signing::record_held_batch(&batch, &digest, record.originals);
            }
            _ => {
                liberland_signing::register_verified_batch(&batch, &digest, record.originals);
            }
        }
        Ok(())
    }
}

impl SteppedMigration for RegisterHistoricalLiberlandBatches {
    type Cursor = u8;
    type Identifier = MigrationId<16>;

    fn id() -> Self::Identifier {
        MigrationId {
            pallet_id: *b"liberland-rounds",
            version_from: 0,
            version_to: 1,
        }
    }

    fn max_steps() -> Option<u32> {
        Some(records::BATCHES.len() as u32 + 1)
    }

    fn step(
        cursor: Option<u8>,
        meter: &mut WeightMeter,
    ) -> Result<Option<u8>, SteppedMigrationError> {
        let required = Self::step_weight();
        meter
            .try_consume(required)
            .map_err(|_| SteppedMigrationError::InsufficientWeight { required })?;
        if !Self::on_reviewed_chain() {
            return Ok(None);
        }
        let index = cursor.unwrap_or_default() as usize;
        let record = records::BATCHES
            .get(index)
            .ok_or(SteppedMigrationError::InvalidCursor)?;
        Self::process(record)?;
        Ok((index + 1 < records::BATCHES.len()).then_some((index + 1) as u8))
    }
}

#[cfg(test)]
mod tests;
