// This file is part of the SORA network and Polkaswap app.

// Copyright (c) 2020, 2021, Polka Biome Ltd. All rights reserved.
// SPDX-License-Identifier: BSD-4-Clause

// Redistribution and use in source and binary forms, with or without modification,
// are permitted provided that the following conditions are met:

// Redistributions of source code must retain the above copyright notice, this list
// of conditions and the following disclaimer.
// Redistributions in binary form must reproduce the above copyright notice, this
// list of conditions and the following disclaimer in the documentation and/or other
// materials provided with the distribution.
//
// All advertising materials mentioning features or use of this software must display
// the following acknowledgement: This product includes software developed by Polka Biome
// Ltd., SORA, and Polkaswap.
//
// Neither the name of the Polka Biome Ltd. nor the names of its contributors may be used
// to endorse or promote products derived from this software without specific prior written permission.

// THIS SOFTWARE IS PROVIDED BY Polka Biome Ltd. AS IS AND ANY EXPRESS OR IMPLIED WARRANTIES,
// INCLUDING, BUT NOT LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR
// A PARTICULAR PURPOSE ARE DISCLAIMED. IN NO EVENT SHALL Polka Biome Ltd. BE LIABLE FOR ANY
// DIRECT, INDIRECT, INCIDENTAL, SPECIAL, EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING,
// BUT NOT LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES; LOSS OF USE, DATA, OR PROFITS;
// OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY THEORY OF LIABILITY, WHETHER IN CONTRACT,
// STRICT LIABILITY, OR TORT (INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE
// USE OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.

#[cfg(feature = "try-runtime")]
use alloc::{boxed::Box, format};
use codec::{Decode, Encode};
use frame_support::dispatch::DispatchResult;
use frame_support::storage::storage_prefix;
use frame_support::traits::{Get, GetStorageVersion, Hooks, OnRuntimeUpgrade, StorageVersion};
use frame_support::weights::Weight;
#[cfg(feature = "try-runtime")]
use sp_runtime::TryRuntimeError;
use sp_std::prelude::Vec;

// Existing versioned bridges remain safe when upgrading 4.8.10 to 4.8.11.
// The BABE repair schedules a normal announced epoch transition once on mainnet.
pub type Migrations = (
    crate::incident_recovery::RecoverFeeClocks,
    crate::babe_config::ScheduleMainnetPlainEpochConfig,
    RemapStakingRewardPointsToStash,
    PublishValStakingRewards,
    crate::staking_async_migration::MigrateSyncStaking,
    EthBridgeStorageVersionV3,
    VestedRewardsStorageVersionV4,
    KensetsuStorageVersionV6,
    pallet_polkamarkt::migrations::v6::Migrate<crate::Runtime>,
    pallet_polkamarkt::migrations::v7::Migrate<crate::Runtime>,
    SeedBridgeHaltGuardians,
    eth_bridge::peer_repair::RepairMainnetPeerBindings<crate::Runtime>,
    eth_bridge::cutover::SnapshotPendingHashi<crate::Runtime>,
);

pub type MultiBlockMigrations = (
    eth_bridge::migration::AccountRequestsV3ToV4<crate::Runtime>,
    crate::liberland_history::RegisterHistoricalLiberlandBatches,
    eth_bridge::cutover::MigratePendingHashi<crate::Runtime>,
);

#[cfg(feature = "try-runtime")]
fn decode_storage_version(
    state: Vec<u8>,
    name: &'static str,
) -> Result<StorageVersion, TryRuntimeError> {
    StorageVersion::decode(&mut &state[..]).map_err(|_| {
        TryRuntimeError::Other(Box::leak(
            format!("failed to decode previous storage version for {name}").into_boxed_str(),
        ))
    })
}

#[cfg(feature = "try-runtime")]
fn validate_storage_version_transition(
    name: &'static str,
    previous: StorageVersion,
    expected_after: StorageVersion,
    actual_after: StorageVersion,
) -> Result<(), TryRuntimeError> {
    if actual_after == expected_after {
        Ok(())
    } else {
        Err(TryRuntimeError::Other(Box::leak(
            format!(
                "{name}: expected storage version {:?} after {:?}, found {:?}",
                expected_after, previous, actual_after
            )
            .into_boxed_str(),
        )))
    }
}

#[cfg(feature = "try-runtime")]
fn bridge_peer_audit_error(name: &'static str, err: impl core::fmt::Debug) -> TryRuntimeError {
    TryRuntimeError::Other(Box::leak(
        format!("{name} bridge peer audit failed: {err:?}").into_boxed_str(),
    ))
}

#[cfg(feature = "try-runtime")]
fn audit_bridge_peer_isolation() -> Result<(), TryRuntimeError> {
    bridge_data_signer::Pallet::<crate::Runtime>::ensure_unique_substrate_peers()
        .map_err(|err| bridge_peer_audit_error("BridgeDataSigner", err))?;
    multisig_verifier::Pallet::<crate::Runtime>::ensure_unique_substrate_peers()
        .map_err(|err| bridge_peer_audit_error("MultisigVerifier", err))?;
    Ok(())
}

#[cfg(feature = "try-runtime")]
fn legacy_ethereum_xor_decommission_error(message: &'static str) -> TryRuntimeError {
    TryRuntimeError::Other(message)
}

#[cfg(feature = "try-runtime")]
fn log_legacy_ethereum_xor_decommission_blockers() {
    let blockers =
        eth_bridge::migration::legacy_ethereum_xor_decommission_blockers::<crate::Runtime>();
    if blockers != 0 {
        frame_support::__private::log::warn!(
            "legacy Ethereum XOR decommission will quarantine {blockers} unsafe outgoing transfer requests"
        );
    }
}

#[cfg(feature = "try-runtime")]
fn audit_legacy_ethereum_xor_decommission_cleanup() -> Result<(), TryRuntimeError> {
    let blockers =
        eth_bridge::migration::legacy_ethereum_xor_decommission_blockers::<crate::Runtime>();
    if blockers == 0 {
        Ok(())
    } else {
        Err(TryRuntimeError::Other(Box::leak(
            format!(
            "legacy Ethereum XOR decommission left {blockers} unsafe outgoing transfer requests"
        )
            .into_boxed_str(),
        )))
    }
}

const ETHEREUM_XOR_THISCHAIN_ADD_ASSET_QUEUED_KEY: &[u8] =
    b"runtime:migrations:ethereum_xor_thischain_add_asset_queued";

pub fn ethereum_xor_thischain_add_asset_queued() -> bool {
    frame_support::storage::unhashed::get(ETHEREUM_XOR_THISCHAIN_ADD_ASSET_QUEUED_KEY)
        .unwrap_or(false)
}

fn mark_ethereum_xor_thischain_add_asset_queued() {
    frame_support::storage::unhashed::put(ETHEREUM_XOR_THISCHAIN_ADD_ASSET_QUEUED_KEY, &true);
}

fn ethereum_xor_has_sidechain_token_mapping() -> bool {
    let network_id = crate::GetEthNetworkId::get();
    let xor_asset_id: crate::AssetId = common::XOR.into();
    eth_bridge::Pallet::<crate::Runtime>::registered_sidechain_token(network_id, &xor_asset_id)
        .is_some()
}

fn ethereum_bridge_signature_version_is_v3() -> bool {
    eth_bridge::Pallet::<crate::Runtime>::bridge_signature_version(crate::GetEthNetworkId::get())
        == eth_bridge::BridgeSignatureVersion::V3
}

fn ethereum_xor_thischain_add_asset_is_registered() -> bool {
    let network_id = crate::GetEthNetworkId::get();
    let xor_asset_id: crate::AssetId = common::XOR.into();
    eth_bridge::Pallet::<crate::Runtime>::is_ethereum_xor_thischain_registration(
        network_id,
        &xor_asset_id,
    )
}

fn ethereum_xor_thischain_add_asset_is_pending() -> bool {
    let network_id = crate::GetEthNetworkId::get();
    let xor_asset_id: crate::AssetId = common::XOR.into();
    eth_bridge::Pallet::<crate::Runtime>::is_add_asset_request_pending(network_id, xor_asset_id)
}

fn ethereum_xor_thischain_add_asset_is_pending_or_registered() -> bool {
    ethereum_xor_thischain_add_asset_is_registered()
        || ethereum_xor_thischain_add_asset_is_pending()
}

fn ethereum_bridge_is_migrating() -> bool {
    matches!(
        eth_bridge::Pallet::<crate::Runtime>::bridge_contract_status(crate::GetEthNetworkId::get()),
        Some(eth_bridge::BridgeStatus::Migrating)
    )
}

fn ethereum_xor_thischain_add_asset_queue_state_error() -> Option<&'static str> {
    if !eth_bridge::migration::is_legacy_ethereum_xor_decommissioned::<crate::Runtime>() {
        return Some(
            "Ethereum XOR Thischain add-asset marker is set before legacy Ethereum XOR decommission",
        );
    }
    if !ethereum_bridge_signature_version_is_v3() {
        return Some(
            "Ethereum bridge signature version is not V3 after marking XOR Thischain add-asset request queued",
        );
    }
    if ethereum_xor_has_sidechain_token_mapping() {
        return Some(
            "Ethereum XOR has a stale sidechain token mapping after marking XOR Thischain add-asset request queued",
        );
    }
    if ethereum_xor_thischain_add_asset_is_pending() && ethereum_bridge_is_migrating() {
        return Some(
            "Ethereum XOR Thischain add-asset marker is set but pending request cannot finalize while bridge is migrating",
        );
    }
    None
}

fn ethereum_xor_thischain_add_asset_queue_state_is_complete() -> bool {
    if ethereum_xor_thischain_add_asset_queue_state_error().is_some() {
        return false;
    }
    ethereum_xor_thischain_add_asset_is_pending_or_registered()
}

fn queue_ethereum_xor_thischain_add_asset() -> Weight {
    let db_weight = <crate::Runtime as frame_system::Config>::DbWeight::get();
    let mut weight = db_weight.reads(1);
    let was_marked_queued = ethereum_xor_thischain_add_asset_queued();

    if was_marked_queued {
        weight.saturating_accrue(db_weight.reads(7));
        if let Some(error) = ethereum_xor_thischain_add_asset_queue_state_error() {
            frame_support::__private::log::error!("{error}");
            return weight;
        }
        if ethereum_xor_thischain_add_asset_queue_state_is_complete() {
            return weight;
        }
        frame_support::__private::log::warn!(
            "Repairing Ethereum XOR Thischain add-asset marker: request is neither pending nor finalized"
        );
    }

    weight.saturating_accrue(db_weight.reads(1));
    if !eth_bridge::migration::is_legacy_ethereum_xor_decommissioned::<crate::Runtime>() {
        frame_support::__private::log::warn!(
            "Skipping Ethereum XOR Thischain add-asset request: legacy Ethereum XOR is not decommissioned"
        );
        return weight;
    }

    let network_id = crate::GetEthNetworkId::get();
    let xor_asset_id: crate::AssetId = common::XOR.into();

    weight.saturating_accrue(db_weight.reads(1));
    if !ethereum_bridge_signature_version_is_v3() {
        frame_support::__private::log::error!(
            "Skipping Ethereum XOR Thischain add-asset request: Ethereum bridge signature version must be V3"
        );
        return weight;
    }

    weight.saturating_accrue(db_weight.reads(1));
    if ethereum_xor_has_sidechain_token_mapping() {
        frame_support::__private::log::error!(
            "Skipping Ethereum XOR Thischain add-asset request: stale sidechain token mapping remains after legacy decommission"
        );
        return weight;
    }

    weight.saturating_accrue(db_weight.reads(2));
    if ethereum_xor_thischain_add_asset_is_pending_or_registered() {
        weight.saturating_accrue(db_weight.reads(2));
        if ethereum_xor_thischain_add_asset_is_pending() && ethereum_bridge_is_migrating() {
            frame_support::__private::log::error!(
                "Skipping Ethereum XOR Thischain add-asset marker write: pending request cannot finalize while bridge is migrating"
            );
            return weight;
        }
        if !was_marked_queued {
            mark_ethereum_xor_thischain_add_asset_queued();
            weight.saturating_accrue(db_weight.writes(1));
        }
        return weight;
    }

    if eth_bridge::Pallet::<crate::Runtime>::registered_asset(network_id, &xor_asset_id).is_some() {
        frame_support::__private::log::error!(
            "Skipping Ethereum XOR Thischain add-asset request: non-Thischain bridge registration remains after legacy decommission"
        );
        return weight;
    }

    if ethereum_bridge_is_migrating() {
        frame_support::__private::log::error!(
            "Skipping Ethereum XOR Thischain add-asset request: bridge is migrating"
        );
        return weight;
    }

    if let Err(error) = common::with_transaction(|| -> DispatchResult {
        eth_bridge::migration::queue_ethereum_xor_thischain_add_asset_unchecked_capacity::<
            crate::Runtime,
        >()?;
        Ok(())
    }) {
        frame_support::__private::log::error!(
            "Failed to queue Ethereum XOR Thischain add-asset request and rolled back: {:?}",
            error
        );
        return <crate::Runtime as frame_system::Config>::BlockWeights::get().max_block;
    }

    if !was_marked_queued {
        mark_ethereum_xor_thischain_add_asset_queued();
        weight.saturating_accrue(db_weight.writes(1));
    }
    weight
        .saturating_add(common::weights::constants::EXTRINSIC_FIXED_WEIGHT)
        .saturating_add(crate::EthBridge::signing_commitment_weight(0))
}

#[cfg(feature = "try-runtime")]
fn ethereum_xor_thischain_add_asset_error(message: &'static str) -> TryRuntimeError {
    TryRuntimeError::Other(message)
}

#[cfg(feature = "try-runtime")]
#[derive(Encode, Decode)]
enum BandMigrationState {
    Execute(Vec<u8>),
    Skip(StorageVersion),
}

pub struct BandMigrateToV2IfNeeded;

impl OnRuntimeUpgrade for BandMigrateToV2IfNeeded {
    fn on_runtime_upgrade() -> Weight {
        let db_weight = <crate::Runtime as frame_system::Config>::DbWeight::get();
        let on_chain = band::Pallet::<crate::Runtime>::on_chain_storage_version();

        if on_chain == StorageVersion::new(1) {
            return db_weight
                .reads(1)
                .saturating_add(
                    band::migrations::v2::BandUpdateV2::<crate::Runtime>::on_runtime_upgrade(),
                );
        }

        if on_chain != StorageVersion::new(2) {
            frame_support::__private::log::warn!(
                "Band storage version {:?} is neither v1 nor v2, skipping runtime wrapper migration",
                on_chain
            );
        }

        db_weight.reads(1)
    }

    #[cfg(feature = "try-runtime")]
    fn pre_upgrade() -> Result<Vec<u8>, TryRuntimeError> {
        let on_chain = band::Pallet::<crate::Runtime>::on_chain_storage_version();
        let state = if on_chain == StorageVersion::new(1) {
            BandMigrationState::Execute(
                band::migrations::v2::BandUpdateV2::<crate::Runtime>::pre_upgrade()?,
            )
        } else {
            BandMigrationState::Skip(on_chain)
        };
        Ok(state.encode())
    }

    #[cfg(feature = "try-runtime")]
    fn post_upgrade(state: Vec<u8>) -> Result<(), TryRuntimeError> {
        let on_chain = band::Pallet::<crate::Runtime>::on_chain_storage_version();
        let state = BandMigrationState::decode(&mut &state[..])
            .map_err(|_| TryRuntimeError::Other("failed to decode Band migration wrapper state"))?;
        match state {
            BandMigrationState::Execute(state) => {
                band::migrations::v2::BandUpdateV2::<crate::Runtime>::post_upgrade(state)?;
                validate_storage_version_transition(
                    "Band",
                    StorageVersion::new(1),
                    StorageVersion::new(2),
                    on_chain,
                )
            }
            BandMigrationState::Skip(previous) => {
                validate_storage_version_transition("Band", previous, previous, on_chain)
            }
        }
    }
}

pub struct EthBridgeStorageVersionV3;

impl OnRuntimeUpgrade for EthBridgeStorageVersionV3 {
    fn on_runtime_upgrade() -> Weight {
        eth_bridge::migration::migrate::<crate::Runtime>()
    }

    #[cfg(feature = "try-runtime")]
    fn pre_upgrade() -> Result<Vec<u8>, TryRuntimeError> {
        Ok(eth_bridge::Pallet::<crate::Runtime>::on_chain_storage_version().encode())
    }

    #[cfg(feature = "try-runtime")]
    fn post_upgrade(state: Vec<u8>) -> Result<(), TryRuntimeError> {
        let previous = decode_storage_version(state, "EthBridge")?;
        let expected = if previous < StorageVersion::new(3) {
            StorageVersion::new(3)
        } else {
            previous
        };
        validate_storage_version_transition(
            "EthBridge",
            previous,
            expected,
            eth_bridge::Pallet::<crate::Runtime>::on_chain_storage_version(),
        )
    }
}

pub struct VestedRewardsStorageVersionV4;

impl OnRuntimeUpgrade for VestedRewardsStorageVersionV4 {
    fn on_runtime_upgrade() -> Weight {
        let on_chain = vested_rewards::Pallet::<crate::Runtime>::on_chain_storage_version();
        if on_chain == StorageVersion::new(0) {
            StorageVersion::new(4).put::<vested_rewards::Pallet<crate::Runtime>>();
            return <crate::Runtime as frame_system::Config>::DbWeight::get().reads_writes(1, 1);
        }
        if on_chain == StorageVersion::new(3) {
            return vested_rewards::migrations::v4::Migration::<crate::Runtime>::on_runtime_upgrade(
            );
        }
        <crate::Runtime as frame_system::Config>::DbWeight::get().reads(1)
    }

    #[cfg(feature = "try-runtime")]
    fn pre_upgrade() -> Result<Vec<u8>, TryRuntimeError> {
        Ok(vested_rewards::Pallet::<crate::Runtime>::on_chain_storage_version().encode())
    }

    #[cfg(feature = "try-runtime")]
    fn post_upgrade(state: Vec<u8>) -> Result<(), TryRuntimeError> {
        let previous = decode_storage_version(state, "VestedRewards")?;
        let expected = if previous == StorageVersion::new(0) || previous == StorageVersion::new(3) {
            StorageVersion::new(4)
        } else {
            previous
        };
        validate_storage_version_transition(
            "VestedRewards",
            previous,
            expected,
            vested_rewards::Pallet::<crate::Runtime>::on_chain_storage_version(),
        )
    }
}

pub struct KensetsuStorageVersionV6;

impl OnRuntimeUpgrade for KensetsuStorageVersionV6 {
    fn on_runtime_upgrade() -> Weight {
        let on_chain = kensetsu::Pallet::<crate::Runtime>::on_chain_storage_version();
        if on_chain == StorageVersion::new(0) {
            StorageVersion::new(6).put::<kensetsu::Pallet<crate::Runtime>>();
            return <crate::Runtime as frame_system::Config>::DbWeight::get().reads_writes(1, 1);
        }
        if on_chain == StorageVersion::new(5) {
            return kensetsu::migrations::v5_to_v6::PurgeXorCollateral::<crate::Runtime>::on_runtime_upgrade();
        }
        <crate::Runtime as frame_system::Config>::DbWeight::get().reads(1)
    }

    #[cfg(feature = "try-runtime")]
    fn pre_upgrade() -> Result<Vec<u8>, TryRuntimeError> {
        Ok(kensetsu::Pallet::<crate::Runtime>::on_chain_storage_version().encode())
    }

    #[cfg(feature = "try-runtime")]
    fn post_upgrade(state: Vec<u8>) -> Result<(), TryRuntimeError> {
        let previous = decode_storage_version(state, "Kensetsu")?;
        let expected = if previous == StorageVersion::new(0) || previous == StorageVersion::new(5) {
            StorageVersion::new(6)
        } else {
            previous
        };
        validate_storage_version_transition(
            "Kensetsu",
            previous,
            expected,
            kensetsu::Pallet::<crate::Runtime>::on_chain_storage_version(),
        )
    }
}

pub struct StakingStorageVersionV16;

#[derive(Decode, Encode, Clone, Copy, PartialEq, Eq, Debug)]
enum LegacyStakingRelease {
    V5_0_0,
    V6_0_0,
    V7_0_0,
    V8_0_0,
    V9_0_0,
    V10_0_0,
    V11_0_0,
    V12_0_0,
}

impl Default for LegacyStakingRelease {
    fn default() -> Self {
        Self::V12_0_0
    }
}

fn legacy_staking_storage_version_key() -> Vec<u8> {
    storage_prefix(b"Staking", b"StorageVersion").to_vec()
}

fn legacy_staking_release_marker() -> Option<LegacyStakingRelease> {
    let key = legacy_staking_storage_version_key();
    sp_io::storage::get(&key).map(|raw| {
        LegacyStakingRelease::decode(&mut &raw[..])
            .unwrap_or_else(|_| panic!("Staking legacy release marker is corrupt"))
    })
}

fn prepare_legacy_staking_v0_state_for_v15(weight: &mut Weight) {
    let db_weight = <crate::Runtime as frame_system::Config>::DbWeight::get();
    weight.saturating_accrue(db_weight.reads(1));

    let legacy_release = legacy_staking_release_marker().unwrap_or_default();
    if legacy_release != LegacyStakingRelease::V12_0_0 {
        panic!("Unsupported Staking legacy release marker {legacy_release:?}");
    }

    frame_support::storage::unhashed::kill(&legacy_staking_storage_version_key());
    StorageVersion::new(14).put::<pallet_staking::Pallet<crate::Runtime>>();
    weight.saturating_accrue(db_weight.writes(2));
}

// Retained historical bridge: these prefixes belong to the synchronous pallet.
// Keep the original v15/v16 transformations independent of the async Config.
fn run_staking_v16_migration(weight: &mut Weight) {
    let db_weight = <crate::Runtime as frame_system::Config>::DbWeight::get();
    let key = storage_prefix(b"Staking", b"DisabledValidators");
    let disabled = frame_support::storage::unhashed::take::<Vec<u32>>(&key).unwrap_or_default();
    let migrated: Vec<_> = disabled
        .into_iter()
        .map(|index| {
            (
                index,
                sp_staking::offence::OffenceSeverity(sp_runtime::Perbill::from_percent(100)),
            )
        })
        .collect();
    frame_support::storage::unhashed::put(&key, &migrated);
    StorageVersion::new(16).put::<pallet_staking::Pallet<crate::Runtime>>();
    weight.saturating_accrue(db_weight.reads_writes(1, 2));
}

fn run_staking_v15_and_v16_migrations(weight: &mut Weight) {
    let db_weight = <crate::Runtime as frame_system::Config>::DbWeight::get();
    let key = storage_prefix(b"Staking", b"OffendingValidators");
    let offending =
        frame_support::storage::unhashed::take::<Vec<(u32, bool)>>(&key).unwrap_or_default();
    let mut disabled: Vec<_> = offending
        .into_iter()
        .filter_map(|(index, disabled)| disabled.then_some(index))
        .collect();
    disabled.truncate(
        pallet_session::disabling::UpToLimitDisablingStrategy::<3>::disable_limit(
            crate::Session::validators().len(),
        ),
    );
    frame_support::storage::unhashed::put(
        &storage_prefix(b"Staking", b"DisabledValidators"),
        &disabled,
    );
    StorageVersion::new(15).put::<pallet_staking::Pallet<crate::Runtime>>();
    weight.saturating_accrue(db_weight.reads_writes(2, 3));
    run_staking_v16_migration(weight);
}

impl OnRuntimeUpgrade for StakingStorageVersionV16 {
    fn on_runtime_upgrade() -> Weight {
        let db_weight = <crate::Runtime as frame_system::Config>::DbWeight::get();
        let on_chain = pallet_staking::Pallet::<crate::Runtime>::on_chain_storage_version();
        let mut weight = db_weight.reads(1);

        match on_chain {
            v if v == StorageVersion::new(0) => {
                prepare_legacy_staking_v0_state_for_v15(&mut weight);
                run_staking_v15_and_v16_migrations(&mut weight);
            }
            v if v == StorageVersion::new(13) => {
                StorageVersion::new(14).put::<pallet_staking::Pallet<crate::Runtime>>();
                weight.saturating_accrue(db_weight.writes(1));
                run_staking_v15_and_v16_migrations(&mut weight);
            }
            v if v == StorageVersion::new(14) => {
                run_staking_v15_and_v16_migrations(&mut weight);
            }
            v if v == StorageVersion::new(15) => {
                run_staking_v16_migration(&mut weight);
            }
            _ => {}
        }

        weight
    }

    #[cfg(feature = "try-runtime")]
    fn pre_upgrade() -> Result<Vec<u8>, TryRuntimeError> {
        Ok(pallet_staking::Pallet::<crate::Runtime>::on_chain_storage_version().encode())
    }

    #[cfg(feature = "try-runtime")]
    fn post_upgrade(state: Vec<u8>) -> Result<(), TryRuntimeError> {
        let previous = decode_storage_version(state, "Staking")?;
        let expected = match previous {
            version if version == StorageVersion::new(0) => StorageVersion::new(16),
            version if version == StorageVersion::new(13) => StorageVersion::new(16),
            version if version == StorageVersion::new(14) => StorageVersion::new(16),
            version if version == StorageVersion::new(15) => StorageVersion::new(16),
            version => version,
        };
        validate_storage_version_transition(
            "Staking",
            previous,
            expected,
            pallet_staking::Pallet::<crate::Runtime>::on_chain_storage_version(),
        )
    }
}

const STAKING_REWARD_POINTS_STASH_REMAP_KEY: &[u8] =
    b"runtime:migrations:staking_reward_points_stash_remapped";

pub fn staking_reward_points_stash_remapped() -> bool {
    frame_support::storage::unhashed::get(STAKING_REWARD_POINTS_STASH_REMAP_KEY).unwrap_or(false)
}

fn mark_staking_reward_points_stash_remapped() {
    frame_support::storage::unhashed::put(STAKING_REWARD_POINTS_STASH_REMAP_KEY, &true);
}

fn staking_reward_points_stash_for(account: &crate::AccountId) -> crate::AccountId {
    pallet_staking::Ledger::<crate::Runtime>::get(account)
        .map(|ledger| ledger.stash)
        .or_else(|| {
            pallet_staking::Bonded::<crate::Runtime>::contains_key(account).then(|| account.clone())
        })
        .unwrap_or_else(|| account.clone())
}

fn remap_staking_reward_points_to_stash() -> Weight {
    let db_weight = <crate::Runtime as frame_system::Config>::DbWeight::get();
    let mut weight = db_weight.reads(1);

    if staking_reward_points_stash_remapped() {
        return weight;
    }

    let mut changed_eras = 0u64;
    let era_reward_points: Vec<_> =
        pallet_staking::ErasRewardPoints::<crate::Runtime>::iter().collect();
    for (era, era_rewards) in era_reward_points {
        weight.saturating_accrue(db_weight.reads(1));

        let mut changed = false;
        let mut remapped = pallet_staking::EraRewardPoints {
            total: era_rewards.total,
            individual: Default::default(),
        };

        for (account, points) in era_rewards.individual {
            weight.saturating_accrue(db_weight.reads(2));
            let stash = staking_reward_points_stash_for(&account);
            changed |= stash != account;
            let total = remapped
                .individual
                .get(&stash)
                .copied()
                .unwrap_or(0)
                .saturating_add(points);
            remapped
                .individual
                .try_insert(stash, total)
                .expect("remapping accounts cannot increase the bounded reward-point count");
        }

        if changed {
            pallet_staking::ErasRewardPoints::<crate::Runtime>::insert(era, remapped);
            weight.saturating_accrue(db_weight.writes(1));
            changed_eras = changed_eras.saturating_add(1);
        }
    }

    mark_staking_reward_points_stash_remapped();
    weight.saturating_accrue(db_weight.writes(1));

    if changed_eras > 0 {
        frame_support::__private::log::info!(
            "remapped staking reward points from session accounts to stash accounts in {changed_eras} eras"
        );
    }

    weight
}

pub struct RemapStakingRewardPointsToStash;

impl OnRuntimeUpgrade for RemapStakingRewardPointsToStash {
    fn on_runtime_upgrade() -> Weight {
        remap_staking_reward_points_to_stash()
    }

    #[cfg(feature = "try-runtime")]
    fn pre_upgrade() -> Result<Vec<u8>, TryRuntimeError> {
        Ok(staking_reward_points_stash_remapped().encode())
    }

    #[cfg(feature = "try-runtime")]
    fn post_upgrade(state: Vec<u8>) -> Result<(), TryRuntimeError> {
        let was_remapped = bool::decode(&mut &state[..]).map_err(|_| {
            TryRuntimeError::Other("failed to decode staking reward point remap marker")
        })?;
        if was_remapped || staking_reward_points_stash_remapped() {
            Ok(())
        } else {
            Err(TryRuntimeError::Other(
                "staking reward point remap marker was not written",
            ))
        }
    }
}

const VAL_STAKING_REWARDS_PUBLISHED_KEY: &[u8] =
    b"runtime:migrations:val_staking_rewards_published";

pub fn val_staking_rewards_published() -> bool {
    frame_support::storage::unhashed::get(VAL_STAKING_REWARDS_PUBLISHED_KEY).unwrap_or(false)
}

/// Expose recorded VAL budgets to ordinary staking clients without changing claims.
/// Only retained, completed eras with an existing payout entry are updated.
pub struct PublishValStakingRewards;

impl OnRuntimeUpgrade for PublishValStakingRewards {
    fn on_runtime_upgrade() -> Weight {
        let db_weight = <crate::Runtime as frame_system::Config>::DbWeight::get();
        let mut weight = db_weight.reads(1);
        if val_staking_rewards_published() {
            return weight;
        }

        let active = pallet_staking::ActiveEra::<crate::Runtime>::get();
        let current = pallet_staking::CurrentEra::<crate::Runtime>::get();
        weight.saturating_accrue(db_weight.reads(2));
        if let (Some(active), Some(current)) = (active, current) {
            let depth = <crate::Runtime as pallet_staking::Config>::HistoryDepth::get();
            for era in current.saturating_sub(depth)..active.index.min(current) {
                let standard = pallet_staking::ErasValidatorReward::<crate::Runtime>::get(era);
                let val = xor_fee::ValStakingEraReward::<crate::Runtime>::try_get(era).ok();
                weight.saturating_accrue(db_weight.reads(2));
                if let (Some(standard), Some(val)) = (standard, val) {
                    if standard != val {
                        pallet_staking::ErasValidatorReward::<crate::Runtime>::insert(era, val);
                        weight.saturating_accrue(db_weight.writes(1));
                    }
                }
            }
        }

        frame_support::storage::unhashed::put(VAL_STAKING_REWARDS_PUBLISHED_KEY, &true);
        weight.saturating_accrue(db_weight.writes(1));
        weight
    }

    #[cfg(feature = "try-runtime")]
    fn pre_upgrade() -> Result<Vec<u8>, TryRuntimeError> {
        let mut rewards: Vec<(sp_staking::EraIndex, crate::Balance)> = Vec::new();
        if val_staking_rewards_published() {
            return Ok(rewards.encode());
        }
        if let (Some(active), Some(current)) = (
            pallet_staking::ActiveEra::<crate::Runtime>::get(),
            pallet_staking::CurrentEra::<crate::Runtime>::get(),
        ) {
            let depth = <crate::Runtime as pallet_staking::Config>::HistoryDepth::get();
            for era in current.saturating_sub(depth)..active.index.min(current) {
                if pallet_staking::ErasValidatorReward::<crate::Runtime>::contains_key(era) {
                    if let Ok(val) = xor_fee::ValStakingEraReward::<crate::Runtime>::try_get(era) {
                        rewards.push((era, val));
                    }
                }
            }
        }
        Ok(rewards.encode())
    }

    #[cfg(feature = "try-runtime")]
    fn post_upgrade(state: Vec<u8>) -> Result<(), TryRuntimeError> {
        let expected = Vec::<(sp_staking::EraIndex, crate::Balance)>::decode(&mut &state[..])
            .map_err(|_| TryRuntimeError::Other("failed to decode VAL reward publication state"))?;
        if !val_staking_rewards_published() {
            return Err(TryRuntimeError::Other(
                "VAL reward publication marker was not written",
            ));
        }
        for (era, reward) in expected {
            if pallet_staking::ErasValidatorReward::<crate::Runtime>::get(era) != Some(reward) {
                return Err(TryRuntimeError::Other(
                    "published staking reward does not match VAL budget",
                ));
            }
        }
        Ok(())
    }
}

const BRIDGE_HALT_GUARDIANS_SEEDED_KEY: &[u8] = b"runtime:migrations:bridge_halt_initial_guardians";

pub fn bridge_halt_guardians_seeded() -> bool {
    frame_support::storage::unhashed::get(BRIDGE_HALT_GUARDIANS_SEEDED_KEY).unwrap_or(false)
}

/// Install [`crate::BridgeHaltInitialGuardians`] once, in the upgrade that adds
/// BridgeHalt, so the listed accounts can halt as soon as it is enacted.
///
/// The marker makes this a one-time seed: governance manages the list
/// afterwards, and a later upgrade does not re-add a guardian it removed.
pub struct SeedBridgeHaltGuardians;

impl OnRuntimeUpgrade for SeedBridgeHaltGuardians {
    fn on_runtime_upgrade() -> Weight {
        let db_weight = <crate::Runtime as frame_system::Config>::DbWeight::get();
        let mut weight = db_weight.reads(1);
        if bridge_halt_guardians_seeded() {
            return weight;
        }
        for account in crate::BridgeHaltInitialGuardians::get() {
            // The guardian set, plus the event the insert deposits.
            weight.saturating_accrue(db_weight.reads_writes(1, 2));
            match bridge_halt::Pallet::<crate::Runtime>::insert_guardian(account.clone()) {
                Ok(()) => {
                    frame_support::__private::log::info!(
                        "BridgeHalt: installed initial guardian {account:?}"
                    );
                }
                Err(error) => {
                    frame_support::__private::log::warn!(
                        "BridgeHalt: initial guardian {account:?} not installed: {error:?}"
                    );
                }
            }
        }
        frame_support::storage::unhashed::put(BRIDGE_HALT_GUARDIANS_SEEDED_KEY, &true);
        weight.saturating_accrue(db_weight.writes(1));
        weight
    }

    #[cfg(feature = "try-runtime")]
    fn pre_upgrade() -> Result<Vec<u8>, TryRuntimeError> {
        Ok(bridge_halt_guardians_seeded().encode())
    }

    #[cfg(feature = "try-runtime")]
    fn post_upgrade(state: Vec<u8>) -> Result<(), TryRuntimeError> {
        let was_seeded = bool::decode(&mut &state[..]).map_err(|_| {
            TryRuntimeError::Other("failed to decode BridgeHalt guardian seed marker")
        })?;
        if !bridge_halt_guardians_seeded() {
            return Err(TryRuntimeError::Other(
                "BridgeHalt guardian seed marker was not written",
            ));
        }
        // Only the seeding upgrade itself must leave every listed guardian in place.
        if !was_seeded
            && !crate::BridgeHaltInitialGuardians::get()
                .iter()
                .all(bridge_halt::Pallet::<crate::Runtime>::is_guardian)
        {
            return Err(TryRuntimeError::Other(
                "BridgeHalt initial guardians were not installed",
            ));
        }
        Ok(())
    }
}

pub struct BridgePeerIsolationAudit;

impl OnRuntimeUpgrade for BridgePeerIsolationAudit {
    fn on_runtime_upgrade() -> Weight {
        Weight::zero()
    }

    #[cfg(feature = "try-runtime")]
    fn pre_upgrade() -> Result<Vec<u8>, TryRuntimeError> {
        audit_bridge_peer_isolation()?;
        Ok(Vec::new())
    }

    #[cfg(feature = "try-runtime")]
    fn post_upgrade(_state: Vec<u8>) -> Result<(), TryRuntimeError> {
        audit_bridge_peer_isolation()
    }
}

pub struct DecommissionLegacyEthereumXor;

impl OnRuntimeUpgrade for DecommissionLegacyEthereumXor {
    fn on_runtime_upgrade() -> Weight {
        eth_bridge::migration::decommission_legacy_ethereum_xor::<crate::Runtime>()
    }

    #[cfg(feature = "try-runtime")]
    fn pre_upgrade() -> Result<Vec<u8>, TryRuntimeError> {
        log_legacy_ethereum_xor_decommission_blockers();
        Ok(Vec::new())
    }

    #[cfg(feature = "try-runtime")]
    fn post_upgrade(_state: Vec<u8>) -> Result<(), TryRuntimeError> {
        audit_legacy_ethereum_xor_decommission_cleanup()?;
        if !eth_bridge::migration::is_legacy_ethereum_xor_decommissioned::<crate::Runtime>() {
            return Err(legacy_ethereum_xor_decommission_error(
                "legacy Ethereum XOR was not decommissioned",
            ));
        }
        if eth_bridge::migration::legacy_ethereum_xor_decommissioned_at::<crate::Runtime>()
            .is_none()
        {
            return Err(legacy_ethereum_xor_decommission_error(
                "legacy Ethereum XOR decommission block was not recorded",
            ));
        }
        Ok(())
    }
}

pub struct QueueEthereumXorThischainAddAsset;

impl OnRuntimeUpgrade for QueueEthereumXorThischainAddAsset {
    fn on_runtime_upgrade() -> Weight {
        queue_ethereum_xor_thischain_add_asset()
    }

    #[cfg(feature = "try-runtime")]
    fn pre_upgrade() -> Result<Vec<u8>, TryRuntimeError> {
        log_legacy_ethereum_xor_decommission_blockers();
        Ok(Vec::new())
    }

    #[cfg(feature = "try-runtime")]
    fn post_upgrade(_state: Vec<u8>) -> Result<(), TryRuntimeError> {
        audit_legacy_ethereum_xor_decommission_cleanup()?;
        if !eth_bridge::migration::is_legacy_ethereum_xor_decommissioned::<crate::Runtime>() {
            return Err(ethereum_xor_thischain_add_asset_error(
                "legacy Ethereum XOR was not decommissioned before queueing the Thischain add-asset request",
            ));
        }
        if !ethereum_bridge_signature_version_is_v3() {
            return Err(ethereum_xor_thischain_add_asset_error(
                "Ethereum bridge signature version is not V3",
            ));
        }
        if ethereum_xor_has_sidechain_token_mapping() {
            return Err(ethereum_xor_thischain_add_asset_error(
                "Ethereum XOR has a stale sidechain token mapping after legacy decommission",
            ));
        }
        if !ethereum_xor_thischain_add_asset_queued() {
            return Err(ethereum_xor_thischain_add_asset_error(
                "Ethereum XOR Thischain add-asset request was not marked as queued",
            ));
        }
        if ethereum_xor_thischain_add_asset_is_pending() && ethereum_bridge_is_migrating() {
            return Err(ethereum_xor_thischain_add_asset_error(
                "Ethereum XOR Thischain add-asset request is pending while bridge is migrating",
            ));
        }
        if !ethereum_xor_thischain_add_asset_is_pending_or_registered() {
            return Err(ethereum_xor_thischain_add_asset_error(
                "Ethereum XOR Thischain add-asset request is neither pending nor finalized",
            ));
        }
        Ok(())
    }
}

const XOR_TBCD_REWARD_DENOMINATION_REPAIR_KEY: &[u8] =
    b"runtime:migrations:xor_tbcd_reward_denomination_repaired";

pub fn xor_tbcd_reward_denomination_repaired() -> bool {
    frame_support::storage::unhashed::get(XOR_TBCD_REWARD_DENOMINATION_REPAIR_KEY).unwrap_or(false)
}

fn mark_xor_tbcd_reward_denomination_repaired() {
    frame_support::storage::unhashed::put(XOR_TBCD_REWARD_DENOMINATION_REPAIR_KEY, &true);
}

fn current_xor_tbcd_denominator() -> crate::Balance {
    <crate::Denomination as common::Denominator<crate::AssetId, crate::Balance>>::current_factor(
        &common::XOR.into(),
    )
}

fn repair_xor_tbcd_reward_denomination() -> Weight {
    let db_weight = <crate::Runtime as frame_system::Config>::DbWeight::get();
    let mut weight = db_weight.reads(1);

    if xor_tbcd_reward_denomination_repaired() {
        return weight;
    }

    let factor = current_xor_tbcd_denominator();
    weight.saturating_accrue(db_weight.reads(1));

    if factor <= 1 {
        mark_xor_tbcd_reward_denomination_repaired();
        return weight.saturating_add(db_weight.writes(1));
    }

    if let Err(error) = common::with_transaction(|| -> DispatchResult {
        apollo_platform::Pallet::<crate::Runtime>::denominate_xor_and_tbcd_state(&factor)?;
        vested_rewards::Pallet::<crate::Runtime>::denominate_crowdloan_reward_storage(&factor)?;
        Ok(())
    }) {
        frame_support::__private::log::error!(
            "Failed to repair stale XOR/TBCD reward denomination state: {:?}",
            error
        );
        return <crate::Runtime as frame_system::Config>::BlockWeights::get().max_block;
    }

    mark_xor_tbcd_reward_denomination_repaired();
    <crate::Runtime as frame_system::Config>::BlockWeights::get().max_block
}

pub struct RepairXorTbcdRewardDenomination;

impl OnRuntimeUpgrade for RepairXorTbcdRewardDenomination {
    fn on_runtime_upgrade() -> Weight {
        repair_xor_tbcd_reward_denomination()
    }

    #[cfg(feature = "try-runtime")]
    fn pre_upgrade() -> Result<Vec<u8>, TryRuntimeError> {
        Ok(xor_tbcd_reward_denomination_repaired().encode())
    }

    #[cfg(feature = "try-runtime")]
    fn post_upgrade(state: Vec<u8>) -> Result<(), TryRuntimeError> {
        let was_repaired = bool::decode(&mut &state[..]).map_err(|_| {
            TryRuntimeError::Other("failed to decode XOR/TBCD reward denomination repair marker")
        })?;
        if was_repaired || xor_tbcd_reward_denomination_repaired() {
            Ok(())
        } else {
            Err(TryRuntimeError::Other(
                "XOR/TBCD reward denomination repair marker was not written",
            ))
        }
    }
}

pub struct DemeterFarmingPlatformStorageVersionV3;

impl OnRuntimeUpgrade for DemeterFarmingPlatformStorageVersionV3 {
    fn on_runtime_upgrade() -> Weight {
        <demeter_farming_platform::Pallet<crate::Runtime> as Hooks<crate::BlockNumber>>::on_runtime_upgrade()
    }

    #[cfg(feature = "try-runtime")]
    fn pre_upgrade() -> Result<Vec<u8>, TryRuntimeError> {
        Ok(demeter_farming_platform::PalletStorageVersion::<crate::Runtime>::get().encode())
    }

    #[cfg(feature = "try-runtime")]
    fn post_upgrade(state: Vec<u8>) -> Result<(), TryRuntimeError> {
        let previous =
            demeter_farming_platform::StorageVersion::decode(&mut &state[..]).map_err(|_| {
                TryRuntimeError::Other("failed to decode previous Demeter storage version")
            })?;
        let expected = match previous {
            demeter_farming_platform::StorageVersion::V1
            | demeter_farming_platform::StorageVersion::V2
            | demeter_farming_platform::StorageVersion::V3 => {
                demeter_farming_platform::StorageVersion::V3
            }
        };
        let current = demeter_farming_platform::PalletStorageVersion::<crate::Runtime>::get();
        if current == expected {
            Ok(())
        } else {
            Err(TryRuntimeError::Other(
                "Demeter storage version did not reach the expected version",
            ))
        }
    }
}

macro_rules! version_only_storage_version_v1_migration {
    ($name:ident, $pallet:ty, $label:literal) => {
        pub struct $name;

        impl OnRuntimeUpgrade for $name {
            fn on_runtime_upgrade() -> Weight {
                if <$pallet>::on_chain_storage_version() == StorageVersion::new(0) {
                    StorageVersion::new(1).put::<$pallet>();
                    return <crate::Runtime as frame_system::Config>::DbWeight::get()
                        .reads_writes(1, 1);
                }
                <crate::Runtime as frame_system::Config>::DbWeight::get().reads(1)
            }

            #[cfg(feature = "try-runtime")]
            fn pre_upgrade() -> Result<Vec<u8>, TryRuntimeError> {
                Ok(<$pallet>::on_chain_storage_version().encode())
            }

            #[cfg(feature = "try-runtime")]
            fn post_upgrade(state: Vec<u8>) -> Result<(), TryRuntimeError> {
                let previous = decode_storage_version(state, $label)?;
                let expected = if previous == StorageVersion::new(0) {
                    StorageVersion::new(1)
                } else {
                    previous
                };
                validate_storage_version_transition(
                    $label,
                    previous,
                    expected,
                    <$pallet>::on_chain_storage_version(),
                )
            }
        }
    };
}

version_only_storage_version_v1_migration!(
    OracleProxyStorageVersionV1,
    oracle_proxy::Pallet<crate::Runtime>,
    "OracleProxy"
);
version_only_storage_version_v1_migration!(
    BridgeInboundChannelStorageVersionV1,
    bridge_channel::inbound::Pallet<crate::Runtime>,
    "BridgeInboundChannel"
);
version_only_storage_version_v1_migration!(
    SubstrateBridgeInboundChannelStorageVersionV1,
    substrate_bridge_channel::inbound::Pallet<crate::Runtime>,
    "SubstrateBridgeInboundChannel"
);
version_only_storage_version_v1_migration!(
    SubstrateBridgeOutboundChannelStorageVersionV1,
    substrate_bridge_channel::outbound::Pallet<crate::Runtime>,
    "SubstrateBridgeOutboundChannel"
);

#[cfg(feature = "wip")]
pub type WipMigrations = (
    xor_fee::migrations::add_white_listed_assets_for_xorless_fee::Migrate<crate::Runtime>,
    xor_fee::migrations::v2::Migrate<crate::Runtime>,
);

#[cfg(not(feature = "wip"))]
pub type WipMigrations = ();

#[cfg(feature = "private-net")]
pub type PrivateNetMigrations = (ClearSudoKey,);

#[cfg(not(feature = "private-net"))]
pub type PrivateNetMigrations = ();

#[cfg(feature = "private-net")]
pub struct ClearSudoKey;

#[cfg(feature = "private-net")]
impl OnRuntimeUpgrade for ClearSudoKey {
    fn on_runtime_upgrade() -> Weight {
        let db_weight = <crate::Runtime as frame_system::Config>::DbWeight::get();
        if pallet_sudo::Key::<crate::Runtime>::get().is_some() {
            pallet_sudo::Key::<crate::Runtime>::kill();
            return db_weight.reads_writes(1, 1);
        }
        db_weight.reads(1)
    }

    #[cfg(feature = "try-runtime")]
    fn pre_upgrade() -> Result<Vec<u8>, TryRuntimeError> {
        Ok(pallet_sudo::Key::<crate::Runtime>::get().encode())
    }

    #[cfg(feature = "try-runtime")]
    fn post_upgrade(state: Vec<u8>) -> Result<(), TryRuntimeError> {
        let previous = Option::<crate::AccountId>::decode(&mut &state[..])
            .map_err(|_| TryRuntimeError::Other("failed to decode previous sudo key"))?;
        let current = pallet_sudo::Key::<crate::Runtime>::get();
        if current.is_none() {
            Ok(())
        } else {
            Err(TryRuntimeError::Other(Box::leak(
                format!(
                    "expected sudo key to be cleared after {:?}, found {:?}",
                    previous, current
                )
                .into_boxed_str(),
            )))
        }
    }
}
