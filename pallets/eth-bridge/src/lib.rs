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

/*!
# Multi-network Ethereum Bridge pallet

## Description
Provides functionality for cross-chain transfers of assets between Sora and Ethereum-based networks.

## Overview
Bridge can be divided into 3 main parts:
1. Bridge pallet. A Substrate pallet (this one).
2. Middle-layer. A part of the bridge pallet, more precisely, off-chain workers.
3. [Bridge contracts](https://github.com/sora-xor/sora2-evm-contracts). A set of smart-contracts
deployed on Ethereum-based networks.

## Definitions
_Thischain_ - working chain/network.
_Sidechain_ - external chain/network.
_Network_ - an ethereum-based network with a bridge contract.

## Bridge pallet
Stores basic information about networks: peers' accounts, requests and registered assets/tokens.
Networks can be added and managed through requests. Requests can be [incoming](`IncomingRequest`)
(came from sidechain) or [outgoing](`OutgoingRequest`) (to sidechain). Each request has it's own
hash (differs from extrinsic hash), status (`RequestStatus`), some specific data and additional information.
The requests life-cycle consists of 3 stages: validation, preparation and finalization.
Requests are registered by accounts and finalized by _bridge peers_.

## Middle-layer
Works through off-chain workers. Any substrate node can be a bridge peer with its own
secret key (differs from validator's key) and participate in bridge consensus (after election).
The bridge peer set (`Peers` in storage) forms an n-of-m-multisignature account (`BridgeAccount`
in storage), which is used to finalize all requests.

Each peer signs an outgoing request only after `Config::OutgoingApprovalDelayMs` has passed on its
own clock, counted from the first time its off-chain worker was ready to sign that request. The
start time is kept in the peer's offchain storage; block and transaction timestamps are not used.

## Bridge contract
Persists the same multi-sig account (+- 1 signatory) for validating all its incoming requests.
*/

#![cfg_attr(not(feature = "std"), no_std)]
#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![allow(
    clippy::style,
    clippy::complexity,
    reason = "Defer legacy style and complexity cleanup while enforcing correctness, suspicious, and performance lints"
)]

#[macro_use]
extern crate alloc;

pub mod recovery;
extern crate jsonrpc_core as jsonrpc;

use crate::offchain::SignatureParams;
use crate::util::majority;
use alloc::string::String;
use bridge_types::traits::BridgeApp;
use bridge_types::GenericNetworkId;
use codec::{Decode, DecodeWithMemTracking, Encode};
use common::prelude::Balance;
use common::{
    AssetInfoProvider, AssetName, AssetSymbol, BalancePrecision, Denominator,
    DEFAULT_BALANCE_PRECISION,
};
use core::stringify;
use frame_support::__private::log::{debug, error, info, warn};
use frame_support::dispatch::{
    DispatchErrorWithPostInfo, DispatchResult, DispatchResultWithPostInfo, GetDispatchInfo, Pays,
};
use frame_support::sp_runtime::app_crypto::{ecdsa, sp_core};
use frame_support::sp_runtime::offchain::storage::StorageValueRef;
use frame_support::sp_runtime::offchain::storage_lock::{StorageLock, Time};
use frame_support::sp_runtime::traits::{
    AtLeast32Bit, BlockNumberProvider, IdentifyAccount, MaybeSerializeDeserialize, Member, One,
    UniqueSaturatedInto,
};
use frame_support::sp_runtime::KeyTypeId;
use frame_support::sp_runtime::RuntimeAppPublic;
use frame_support::traits::Get;
use frame_support::weights::Weight;
use frame_support::{ensure, Parameter};
use frame_system::offchain::{AppCrypto, CreateSignedTransaction};
use frame_system::pallet_prelude::OriginFor;
use frame_system::{ensure_root, ensure_signed};
use hex_literal::hex;
pub use pallet::*;
use permissions::{Scope, BURN, MINT};
use requests::*;
use serde::{Deserialize, Serialize};
use sp_core::{H160, H256};
use sp_runtime::DispatchError;
use sp_std::borrow::Cow;
use sp_std::collections::btree_set::BTreeSet;
use sp_std::fmt::{self, Debug};
use sp_std::marker::PhantomData;
use sp_std::prelude::*;
#[cfg(feature = "std")]
use std::collections::HashMap;
pub use weights::WeightInfo;

type EthAddress = H160;

pub mod weights;

mod benchmarking;
mod contract;
mod deposit;
// Public host fixture tooling uses the exact native event decoder; no Wasm API changes.
#[cfg(feature = "std")]
pub use contract::{
    ContractEvent as PublicFixtureContractEvent, DepositEvent as PublicFixtureDepositEvent,
};
pub mod cutover;
mod macros;
pub mod migration;
pub mod offchain;
pub mod peer_repair;
pub mod requests;
mod rpc;
#[cfg(test)]
mod tests;
pub mod types;
mod util;
mod val_master;
mod val_rotation;
pub use val_rotation::ValRotationAction;
mod val_reapproval;
pub use val_master::ValMasterDomain;
pub use val_reapproval::ValReapproval;
/// Bounded Substrate trie nodes for the fixed recovery checkpoint.
pub type ValCheckpointProof = frame_support::BoundedVec<
    frame_support::BoundedVec<u8, frame_support::traits::ConstU32<4096>>,
    frame_support::traits::ConstU32<128>,
>;

/// Substrate node RPC URL.
const SUB_NODE_URL: &str = "http://127.0.0.1:9954";
const HTTP_REQUEST_TIMEOUT_SECS: u64 = 10;
/// Substrate maximum amount of blocks for which an extrinsic is expecting to be finalized.
const SUBSTRATE_MAX_BLOCK_NUM_EXPECTING_UNTIL_FINALIZATION: u32 = 50;
/// Maximum substrate blocks can be handled during single offchain procedure.
const SUBSTRATE_HANDLE_BLOCK_COUNT_PER_BLOCK: u32 = 20;
#[cfg(not(test))]
const MAX_FAILED_SEND_SIGNED_TX_RETRIES: u16 = 2000;
#[cfg(test)]
const MAX_FAILED_SEND_SIGNED_TX_RETRIES: u16 = 10;
const MAX_SUCCESSFUL_SENT_SIGNED_TX_PER_ONCE: u8 = 5;

pub const TECH_ACCOUNT_PREFIX: &[u8] = b"bridge";
pub const TECH_ACCOUNT_MAIN: &[u8] = b"main";
pub const TECH_ACCOUNT_AUTHORITY: &[u8] = b"authority";

pub const KEY_TYPE: KeyTypeId = KeyTypeId(*b"ethb");
/// A number of sidechain blocks needed to consider transaction as confirmed.
pub const CONFIRMATION_INTERVAL: u64 = 30;
/// Maximum number of sidechain blocks per `eth_getLogs` request.
pub const MAX_GET_LOGS_ITEMS: u64 = 50;

// Off-chain worker storage paths.
pub const STORAGE_SUB_NODE_URL_KEY: &[u8] = b"eth-bridge-ocw::sub-node-url";
/// Non-secret OCW activation marker (current format).
pub const STORAGE_PEER_MARKER_KEY: &[u8] = b"eth-bridge-ocw::peer-marker";
/// Legacy OCW activation key (historically used for raw seed bytes).
/// Kept for backward compatibility with existing offchain DBs.
pub const STORAGE_PEER_SECRET_KEY: &[u8] = b"eth-bridge-ocw::secret-key";
pub const STORAGE_BOOTSTRAP_READY_KEY: &[u8] = b"eth-bridge-ocw::bootstrap-ready";
pub const STORAGE_LOCAL_SIGNING_KEY_READY_KEY: &[u8] = b"eth-bridge-ocw::local-signing-key-ready";
pub const STORAGE_SUBSTRATE_RPC_CONFIGURED_KEY: &[u8] = b"eth-bridge-ocw::substrate-rpc-configured";
/// Persistent first-unscanned Ethereum block, also restored by the peer node.
pub fn eth_scan_cursor_key<N: core::fmt::Debug>(network: N) -> Vec<u8> {
    alloc::format!("eth-bridge-ocw::eth-to-handle-from-height-{network:?}").into_bytes()
}

/// Read-only OCW host capability. Supporting nodes synthesize this value; it is
/// never persisted, so downgrading a node cannot leave a stale permission behind.
pub const STORAGE_LIVE_SIGNING_GUARD_KEY: &[u8] = b"eth-bridge-ocw::live-signing-guard:v1";
/// v2 adds exclusive, process-lifetime ownership for the entire HASHI pass.
pub const STORAGE_SERIAL_SIGNING_GUARD_KEY: &[u8] = b"eth-bridge-ocw::live-signing-guard:v2";
/// The host supplies this scheduling hint only to the owner of a synthetic scan cursor.
pub const STORAGE_PRIORITY_LEASE_ACTIVE_KEY: &[u8] = b"eth-bridge-node::priority-lease-active-v1";
pub const STORAGE_WORKER_LOCK_KEY: &[u8] = b"eth-bridge-ocw::lock";
/// The guardian signal covered by this node's exact local observed-halt acknowledgement,
/// as a SCALE `common::bridge_halt::GuardianHalt`. The node writes it at startup after
/// `--bridge-resume-after-observed-halt <digest>` succeeds. The durable local stop and
/// completed-recovery acknowledgement remain separate worker gates.
pub const STORAGE_RESUMED_AFTER_HALT_KEY: &[u8] = b"eth-bridge-ocw::resumed-after-halt";
/// Metric: the number of the guardian halt that stopped this node's workers, or 0 while
/// they may run. `u64::MAX` when the halt on chain does not decode.
pub const STORAGE_GUARDIAN_HALT_STOPPED_KEY: &[u8] = b"eth-bridge-ocw::guardian-halt-stopped";
/// The guardian halt last reported in the log, so the warning appears once per halt.
pub const STORAGE_GUARDIAN_HALT_REPORTED_KEY: &[u8] = b"eth-bridge-ocw::guardian-halt-reported";
pub const STORAGE_ETH_NODE_PARAMS: &str = "eth-bridge-ocw::node-params";
pub const STORAGE_NETWORK_IDS_KEY: &[u8] = b"eth-bridge-ocw::network-ids";
pub const STORAGE_PENDING_TRANSACTIONS_KEY: &[u8] = b"eth-bridge-ocw::pending-transactions";
pub const STORAGE_FAILED_PENDING_TRANSACTIONS_KEY: &[u8] =
    b"eth-bridge-ocw::failed-pending-transactions";
pub const STORAGE_SUB_TO_HANDLE_FROM_HEIGHT_KEY: &[u8] =
    b"eth-bridge-ocw::sub-to-handle-from-height";
pub const STORAGE_SIDECHAIN_RPC_CONFIGURED_KEY: &str = "eth-bridge-ocw::sidechain-rpc-configured";
pub const STORAGE_LOCAL_PEER_READY_KEY: &str = "eth-bridge-ocw::local-peer-ready";
pub const STORAGE_OUTGOING_PENDING_REQUESTS_KEY: &str = "eth-bridge-ocw::outgoing-pending-requests";
pub const STORAGE_OUTGOING_ZERO_APPROVAL_REQUESTS_KEY: &str =
    "eth-bridge-ocw::outgoing-zero-approval-requests";
pub const STORAGE_OUTGOING_APPROVAL_FAILURES_KEY: &str =
    "eth-bridge-ocw::outgoing-approval-failures";
/// Prefix for local signing-delay timers scoped to a network, request and peer public key.
pub const STORAGE_OUTGOING_APPROVAL_DELAY_START_KEY: &str =
    "eth-bridge-ocw::outgoing-approval-delay-start-v2";
pub const OUTGOING_APPROVAL_FAILURE_NO_LOCAL_PEER_KEY: &str = "no_local_peer_key";
pub const OUTGOING_APPROVAL_FAILURE_FAILED_SIGN: &str = "failed_sign";
pub const OUTGOING_APPROVAL_FAILURE_FAILED_SEND_SIGNED_TX: &str = "failed_send_signed_tx";
pub const OUTGOING_APPROVAL_FAILURE_SIDECHAIN_RPC_PREFLIGHT: &str =
    "failed_sidechain_rpc_preflight";

/// Contract's `Deposit(bytes32,uint256,address,bytes32)` event topic.
pub const DEPOSIT_TOPIC: H256 = H256(hex!(
    "85c0fa492ded927d3acca961da52b0dda1debb06d8c27fe189315f06bb6e26c8"
));
/// Contract's `Withdrawal(bytes32)` event topic. The data is the outgoing request hash.
pub const WITHDRAWAL_TOPIC: H256 = H256(hex!(
    "0ce781a18c10c8289803c7c4cfd532d797113c4b41c9701ffad7d0a632ac555b"
));
pub const LEGACY_ETHEREUM_XOR_TOKEN_ADDRESS: EthAddress =
    H160(hex!("40fd72257597aa14c7231a7b1aaa29fce868f677"));
pub const LEGACY_ETHEREUM_XOR_MASTER_CONTRACT_ADDRESS: EthAddress =
    H160(hex!("c08edf13be9b9cc584c5da8004ce7e6be63c1316"));
pub const OFFCHAIN_TRANSACTION_WEIGHT_LIMIT: Weight =
    Weight::from_parts(10_000_000_000_000_000u64, 10_000_000_000_000_000u64);
const MAX_PENDING_TX_BLOCKS_PERIOD: u32 = 100;
const RE_HANDLE_TXS_PERIOD: u32 = 200;
pub const ZERO_APPROVAL_OUTGOING_RETRY_PERIOD: u32 = 10;
/// Minimum peers required to start bridge migration
pub const MINIMUM_PEERS_FOR_MIGRATION: usize = 3;

type AssetIdOf<T> = <T as assets::Config>::AssetId;
type Timepoint<T> =
    bridge_multisig::BridgeTimepoint<frame_system::pallet_prelude::BlockNumberFor<T>>;
type BridgeTimepoint<T> = Timepoint<T>;
type BridgeNetworkId<T> = <T as Config>::NetworkId;

/// Ethereum node parameters (url, credentials).
#[derive(Encode, Decode, Eq, PartialEq, Clone, PartialOrd, Ord, Debug, scale_info::TypeInfo)]
#[cfg_attr(feature = "std", derive(Serialize, Deserialize))]
pub struct NodeParams {
    url: String,
    credentials: Option<String>,
}

/// Local peer config. Contains a set of networks that the peer is responsible for.
#[cfg(feature = "std")]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PeerConfig<NetworkId: std::hash::Hash + Eq> {
    pub networks: HashMap<NetworkId, NodeParams>,
}

/// Network-specific parameters.
#[cfg_attr(feature = "std", derive(Serialize, Deserialize))]
#[derive(Clone, Encode, Decode, PartialEq, Eq, Debug, scale_info::TypeInfo)]
pub struct NetworkParams<AccountId: Ord> {
    pub bridge_contract_address: EthAddress,
    pub initial_peers: BTreeSet<AccountId>,
}

/// Network configuration.
#[cfg_attr(not(feature = "std"), derive(Serialize, Deserialize))]
#[cfg_attr(feature = "std", derive(Serialize, Deserialize))]
#[cfg_attr(
    not(feature = "std"),
    serde(bound(
        serialize = "<T as frame_system::pallet::Config>::AccountId: Serialize, <T as assets::Config>::AssetId: Serialize",
        deserialize = "<T as frame_system::pallet::Config>::AccountId: Deserialize<'de>, <T as assets::Config>::AssetId: Deserialize<'de>"
    ))
)]
#[cfg_attr(
    feature = "std",
    serde(bound(
        serialize = "<T as frame_system::pallet::Config>::AccountId: Serialize, <T as assets::Config>::AssetId: Serialize",
        deserialize = "<T as frame_system::pallet::Config>::AccountId: Deserialize<'de>, <T as assets::Config>::AssetId: Deserialize<'de>"
    ))
)]
#[derive(Clone, Encode, Decode, PartialEq, Eq, Debug, scale_info::TypeInfo)]
#[scale_info(skip_type_params(T))]
pub struct NetworkConfig<T: Config> {
    pub initial_peers: BTreeSet<<T as frame_system::pallet::Config>::AccountId>,
    pub bridge_account_id: <T as frame_system::pallet::Config>::AccountId,
    pub assets: Vec<AssetConfig<T::AssetId>>,
    pub bridge_contract_address: EthAddress,
    pub reserves: Vec<(T::AssetId, Balance)>,
}

#[derive(Clone, Encode)]
pub struct BridgeAssetData<T: Config> {
    pub asset_id: T::AssetId,
    pub name: AssetName,
    pub symbol: AssetSymbol,
    pub sidechain_precision: BalancePrecision,
    pub sidechain_asset_id: sp_core::H160,
}

impl<T: Config> BridgeAssetData<T> {
    pub fn new(
        name: &'static str,
        symbol: &'static str,
        sidechain_precision: BalancePrecision,
        sidechain_asset_id: sp_core::H160,
    ) -> Self {
        let name: Cow<'_, str> = if name.contains(".") {
            name.replacen(".", " ", 2).into()
        } else {
            name.into()
        };
        let mut data = Self {
            asset_id: T::AssetId::from(H256::zero()),
            name: AssetName(name.as_bytes().to_vec()),
            symbol: AssetSymbol(symbol.as_bytes().to_vec()),
            sidechain_precision,
            sidechain_asset_id,
        };
        let asset_id =
            assets::Pallet::<T>::gen_asset_id_from_any(&("BridgeAssetData", data.clone()));
        data.asset_id = asset_id;
        data
    }
}

/// Bridge status.
#[cfg_attr(feature = "std", derive(Serialize, Deserialize))]
#[derive(Clone, Copy, PartialEq, Eq, Encode, Decode, Debug, scale_info::TypeInfo)]
pub enum BridgeStatus {
    Initialized,
    Migrating,
}

impl Default for BridgeStatus {
    fn default() -> Self {
        Self::Initialized
    }
}

/// Bridge asset parameters.
#[cfg_attr(not(feature = "std"), derive(Serialize, Deserialize))]
#[cfg_attr(feature = "std", derive(Serialize, Deserialize))]
#[derive(Clone, Encode, Decode, PartialEq, Eq, Debug, scale_info::TypeInfo)]
pub enum AssetConfig<AssetId> {
    Thischain {
        id: AssetId,
    },
    Sidechain {
        id: AssetId,
        sidechain_id: sp_core::H160,
        owned: bool,
        precision: BalancePrecision,
    },
}

impl<AssetId> AssetConfig<AssetId> {
    pub fn sidechain(
        id: AssetId,
        sidechain_id: sp_core::H160,
        precision: BalancePrecision,
    ) -> Self {
        Self::Sidechain {
            id,
            sidechain_id,
            owned: false,
            precision,
        }
    }

    pub fn asset_id(&self) -> &AssetId {
        match self {
            AssetConfig::Thischain { id, .. } => id,
            AssetConfig::Sidechain { id, .. } => id,
        }
    }

    pub fn kind(&self) -> AssetKind {
        match self {
            AssetConfig::Thischain { .. } => AssetKind::Thischain,
            AssetConfig::Sidechain { owned: false, .. } => AssetKind::Sidechain,
            AssetConfig::Sidechain { owned: true, .. } => AssetKind::SidechainOwned,
        }
    }
}

/// Bridge function signature version
#[cfg_attr(feature = "std", derive(Serialize, Deserialize))]
#[derive(
    Clone, Copy, Encode, Decode, DecodeWithMemTracking, PartialEq, Eq, Debug, scale_info::TypeInfo,
)]
pub enum BridgeSignatureVersion {
    V1,
    // Fix signature overlapping for addPeer, removePeer and prepareForMigration
    // Add bridge contract address to the signature
    V2,
    // Use abi.encode instead of abi.encodePacked and add prefix for each function
    V3,
}

#[frame_support::pallet]
pub mod pallet {
    use super::*;
    use crate::offchain::SignatureParams;
    use bridge_types::traits::{BridgeAssetLockChecker, MessageStatusNotifier};
    use codec::Codec;
    use common::prelude::constants::EXTRINSIC_FIXED_WEIGHT;
    use common::{ContentSource, Description};
    use frame_support::__private::log;
    use frame_support::pallet_prelude::*;
    use frame_support::traits::{GetCallMetadata, IsSubType, StorageVersion};
    use frame_support::transactional;
    use frame_support::weights::WeightToFeePolynomial;
    use frame_system::pallet_prelude::*;
    use frame_system::RawOrigin;

    #[pallet::config]
    pub trait Config:
        frame_system::Config
        + CreateSignedTransaction<Call<Self>>
        + CreateSignedTransaction<bridge_multisig::Call<Self>>
        + assets::Config
        + permissions::Config
        + bridge_multisig::Config<RuntimeCall = <Self as Config>::RuntimeCall>
        + fmt::Debug
    {
        #[allow(deprecated)]
        type RuntimeEvent: From<Event<Self>> + IsType<<Self as frame_system::Config>::RuntimeEvent>;
        /// The identifier type for an offchain worker.
        type PeerId: AppCrypto<Self::Public, Self::Signature>;
        /// The overarching dispatch call type.
        type RuntimeCall: From<Call<Self>>
            + From<bridge_multisig::Call<Self>>
            + IsSubType<Call<Self>>
            + IsSubType<bridge_multisig::Call<Self>>
            + Codec
            + Clone
            + GetCallMetadata
            + GetDispatchInfo;
        /// Sidechain network ID.
        type NetworkId: Parameter
            + Member
            + AtLeast32Bit
            + Copy
            + MaybeSerializeDeserialize
            + Ord
            + Default
            + Debug;
        type GetEthNetworkId: Get<Self::NetworkId>;
        /// Weight information for extrinsics in this pallet.
        type WeightInfo: WeightInfo;
        #[cfg(test)]
        type Mock: tests::mock::Mock;

        type MessageStatusNotifier: MessageStatusNotifier<
            Self::AssetId,
            <Self as frame_system::Config>::AccountId,
            Balance,
        >;

        type BridgeAssetLockChecker: BridgeAssetLockChecker<Self::AssetId, Balance>;

        /// Permanent beneficiary/query ownership resolution after native authentication.
        type IncomingAccountResolver: crate::recovery::IncomingAccountResolver<Self::AccountId>;

        type WeightToFee: WeightToFeePolynomial<Balance = Balance>;

        /// To retrieve asset info
        type AssetInfoProvider: AssetInfoProvider<
            Self::AssetId,
            <Self as frame_system::Config>::AccountId,
            AssetSymbol,
            AssetName,
            BalancePrecision,
            ContentSource,
            Description,
        >;

        type Denominator: common::Denominator<Self::AssetId, Balance>;
        /// Maximum number of requests that can be queued per network.
        type MaxRequestsPerQueue: Get<u32>;
        /// Maximum number of recent requests retained in the per-account RPC index.
        type MaxRequestsPerAccount: Get<u32>;
        /// How long, in milliseconds, a peer's off-chain worker waits before signing an
        /// outgoing request. The worker starts a timer for each eligible signing key and
        /// request, measuring on its local clock; block and transaction
        /// timestamps are never used. Zero disables the delay.
        #[pallet::constant]
        type OutgoingApprovalDelayMs: Get<u64>;
    }

    /// The current storage version.
    const STORAGE_VERSION: StorageVersion = StorageVersion::new(4);

    #[pallet::pallet]
    #[pallet::storage_version(STORAGE_VERSION)]
    #[pallet::without_storage_info]
    pub struct Pallet<T>(PhantomData<T>);

    #[pallet::hooks]
    impl<T: Config> Hooks<BlockNumberFor<T>> for Pallet<T>
    where
        T: CreateSignedTransaction<<T as Config>::RuntimeCall>,
    {
        fn on_runtime_upgrade() -> Weight {
            migration::migrate::<T>()
        }

        /// Main off-chain worker procedure.
        ///
        /// Note: only one worker is expected to be used.
        fn offchain_worker(block_number: frame_system::pallet_prelude::BlockNumberFor<T>) {
            debug!("Entering off-chain workers {:?}", block_number);
            let marker_ref = StorageValueRef::persistent(STORAGE_PEER_MARKER_KEY);
            let legacy_ref = StorageValueRef::persistent(STORAGE_PEER_SECRET_KEY);
            let marker = marker_ref.get::<Vec<u8>>().ok().flatten();
            let (marker, marker_from_legacy_key) = if let Some(marker) = marker {
                (Some(marker), false)
            } else {
                (legacy_ref.get::<Vec<u8>>().ok().flatten(), true)
            };
            if marker.is_none() {
                crate::offchain::set_offchain_metric_u64(STORAGE_BOOTSTRAP_READY_KEY, 0);
                debug!("Peer marker not found. Skipping off-chain procedure.");
                return;
            }

            let local_keys =
                <T::PeerId as AppCrypto<T::Public, T::Signature>>::RuntimeAppPublic::all();
            if local_keys.is_empty() {
                crate::offchain::set_offchain_metric_u64(STORAGE_LOCAL_SIGNING_KEY_READY_KEY, 0);
                crate::offchain::set_offchain_metric_u64(STORAGE_BOOTSTRAP_READY_KEY, 0);
                debug!(
                    "Bridge peer key not found in local keystore. Skipping off-chain procedure."
                );
                return;
            }
            crate::offchain::set_offchain_metric_u64(STORAGE_LOCAL_SIGNING_KEY_READY_KEY, 1);

            // For the new marker format (public key bytes), ensure the marker corresponds to a
            // currently available local key.
            if let Some(marker) = marker {
                let marker_matches = local_keys.iter().any(|key| key.to_raw_vec() == marker);
                let is_legacy_secret_seed = marker_from_legacy_key && marker.len() == 32;
                if !marker_matches && !is_legacy_secret_seed {
                    crate::offchain::set_offchain_metric_u64(STORAGE_BOOTSTRAP_READY_KEY, 0);
                    debug!(
                        "Bridge peer marker doesn't match a local key. Skipping off-chain procedure."
                    );
                    return;
                }
            }

            let has_local_peer_account = local_keys.into_iter().any(|runtime_key| {
                let runtime_key: <T::PeerId as AppCrypto<T::Public, T::Signature>>::GenericPublic =
                    runtime_key.into();
                let runtime_public: T::Public = runtime_key.into();
                let account = runtime_public.into_account();
                Peers::<T>::iter_values().any(|peers| peers.contains(&account))
            });
            if !has_local_peer_account {
                crate::offchain::set_offchain_metric_u64(STORAGE_BOOTSTRAP_READY_KEY, 0);
                debug!("No local bridge peer account configured. Skipping off-chain procedure.");
                return;
            }
            let cursors_ready = !sp_io::storage::exists(common::recovery::POLICY_STORAGE_KEY)
                || StorageValueRef::persistent(STORAGE_NETWORK_IDS_KEY)
                    .get::<BTreeSet<T::NetworkId>>()
                    .ok()
                    .flatten()
                    .is_some_and(|nets| {
                        !nets.is_empty()
                            && nets
                                .into_iter()
                                .all(|net| matches!(Self::eth_scan_cursor(net), Ok(Some(_))))
                    });
            crate::offchain::set_offchain_metric_u64(
                STORAGE_BOOTSTRAP_READY_KEY,
                u64::from(cursors_ready),
            );

            // A guardian halt stops this node's workers until its operator acknowledges
            // the exact local digest with `--bridge-resume-after-observed-halt`.
            // Nothing on chain restarts them.
            if crate::offchain::stopped_by_guardian_halt()
                || crate::offchain::stopped_by_recovery::<T>()
                || !cursors_ready
            {
                return;
            }
            // A pre-upgrade host only sees the block that spawned this worker.
            // Require the live signing/submission guard before doing any work.
            let guarded_host = sp_io::offchain::local_storage_get(
                sp_core::offchain::StorageKind::PERSISTENT,
                STORAGE_SERIAL_SIGNING_GUARD_KEY,
            );
            if guarded_host.as_deref() != Some(&[1]) {
                return;
            }

            let mut lock = StorageLock::<'_, Time>::with_deadline(
                STORAGE_WORKER_LOCK_KEY,
                sp_core::offchain::Duration::from_millis(100000),
            );
            let guard = lock.try_lock();
            if let Ok(_guard) = guard {
                Self::offchain();
            } else {
                log::debug!("Skip worker {:?}", block_number);
            }
        }
    }

    #[pallet::call]
    impl<T: Config> Pallet<T> {
        /// Register a new bridge.
        ///
        /// Parameters:
        /// - `bridge_contract_address` - address of smart-contract deployed on a corresponding
        /// network.
        /// - `initial_peers` - a set of initial network peers.
        #[transactional]
        #[pallet::call_index(0)]
        // eth-bridge pallet will be deprecated soon, so we set const weight here
        #[pallet::weight((EXTRINSIC_FIXED_WEIGHT).saturating_add(bridge_types::recovery::completion_weight::<T>(4)))]
        pub fn register_bridge(
            origin: OriginFor<T>,
            bridge_contract_address: EthAddress,
            initial_peers: Vec<<T as frame_system::pallet::Config>::AccountId>,
            signature_version: BridgeSignatureVersion,
        ) -> DispatchResultWithPostInfo {
            ensure!(
                !crate::recovery::recovery_in_progress(),
                Error::<T>::RecoveryHalted
            );
            ensure_root(origin)?;
            let net_id = NextNetworkId::<T>::get();
            ensure!(!initial_peers.is_empty(), Error::<T>::NotEnoughPeers);
            ensure!(
                initial_peers.len() <= MAX_PEERS,
                Error::<T>::CantAddMorePeers
            );
            let peers_account_id = bridge_multisig::Pallet::<T>::register_multisig_inner(
                initial_peers[0].clone(),
                initial_peers.clone(),
            )?;
            BridgeContractAddress::<T>::insert(net_id, bridge_contract_address);
            BridgeAccount::<T>::insert(net_id, peers_account_id);
            BridgeStatuses::<T>::insert(net_id, BridgeStatus::Initialized);
            BridgeSignatureVersions::<T>::insert(net_id, signature_version);
            Peers::<T>::insert(net_id, initial_peers.into_iter().collect::<BTreeSet<_>>());
            NextNetworkId::<T>::set(net_id + T::NetworkId::one());
            Ok(().into())
        }

        /// Add a Thischain asset to the bridge whitelist.
        ///
        /// Can only be called by root.
        ///
        /// Parameters:
        /// - `asset_id` - Thischain asset identifier.
        /// - `network_id` - network identifier to which the asset should be added.
        #[transactional]
        #[pallet::call_index(1)]
        #[pallet::weight(EXTRINSIC_FIXED_WEIGHT.saturating_add(Pallet::<T>::signing_commitment_weight(0)).saturating_add(bridge_types::recovery::completion_weight::<T>(4)))]
        pub fn add_asset(
            origin: OriginFor<T>,
            asset_id: AssetIdOf<T>,
            network_id: BridgeNetworkId<T>,
        ) -> DispatchResultWithPostInfo {
            ensure!(
                !crate::recovery::recovery_in_progress(),
                Error::<T>::RecoveryHalted
            );
            ensure_root(origin)?;
            let from = Self::authority_account().ok_or(Error::<T>::AuthorityAccountNotSet)?;
            let nonce = frame_system::Pallet::<T>::account_nonce(&from);
            let timepoint = bridge_multisig::Pallet::<T>::thischain_timepoint();
            Self::add_request(&OffchainRequest::outgoing(OutgoingRequest::AddAsset(
                OutgoingAddAsset {
                    author: from.clone(),
                    asset_id,
                    nonce,
                    network_id,
                    timepoint,
                },
            )))?;
            frame_system::Pallet::<T>::inc_account_nonce(&from);
            Ok(().into())
        }

        /// Add a Sidechain token to the bridge whitelist.
        ///
        /// Parameters:
        /// - `token_address` - token contract address.
        /// - `symbol` - token symbol (ticker).
        /// - `name` - token name.
        /// - `decimals` -  token precision.
        /// - `network_id` - network identifier.
        #[transactional]
        #[pallet::call_index(2)]
        #[pallet::weight(EXTRINSIC_FIXED_WEIGHT.saturating_add(Pallet::<T>::signing_commitment_weight((name.len() as u64).saturating_add(symbol.len() as u64))).saturating_add(bridge_types::recovery::completion_weight::<T>(4)))]
        pub fn add_sidechain_token(
            origin: OriginFor<T>,
            token_address: EthAddress,
            symbol: String,
            name: String,
            decimals: u8,
            network_id: BridgeNetworkId<T>,
        ) -> DispatchResultWithPostInfo {
            ensure!(
                !crate::recovery::recovery_in_progress(),
                Error::<T>::RecoveryHalted
            );
            debug!("called add_sidechain_token");
            ensure_root(origin)?;
            let from = Self::authority_account().ok_or(Error::<T>::AuthorityAccountNotSet)?;
            let nonce = frame_system::Pallet::<T>::account_nonce(&from);
            let timepoint = bridge_multisig::Pallet::<T>::thischain_timepoint();
            Self::add_request(&OffchainRequest::outgoing(OutgoingRequest::AddToken(
                OutgoingAddToken {
                    author: from.clone(),
                    token_address,
                    symbol,
                    name,
                    decimals,
                    nonce,
                    network_id,
                    timepoint,
                },
            )))?;
            frame_system::Pallet::<T>::inc_account_nonce(&from);
            Ok(().into())
        }

        /// Transfer some amount of the given asset to Sidechain address.
        ///
        /// Note: if the asset kind is `Sidechain`, the amount should fit in the asset's precision
        /// on sidechain (`SidechainAssetPrecision`) without extra digits. For example, assume
        /// some ERC-20 (`T`) token has `decimals=6`, and the corresponding asset on substrate has
        /// `7`. Alice's balance on thischain is `0.1000009`. If Alice would want to transfer all
        /// the amount, she will get an error `NonZeroDust`, because of the `9` at the end, so, the
        /// correct amount would be `0.100000` (only 6 digits after the decimal point).
        ///
        /// Parameters:
        /// - `asset_id` - thischain asset id.
        /// - `to` - sidechain account id.
        /// - `amount` - amount of the asset.
        /// - `network_id` - network identifier.
        #[transactional]
        #[pallet::call_index(3)]
        #[pallet::weight(<T as Config>::WeightInfo::transfer_to_sidechain().saturating_add(Pallet::<T>::signing_commitment_weight(0)).saturating_add(bridge_types::recovery::completion_weight::<T>(8)))]
        pub fn transfer_to_sidechain(
            origin: OriginFor<T>,
            asset_id: AssetIdOf<T>,
            to: EthAddress,
            amount: Balance,
            network_id: BridgeNetworkId<T>,
        ) -> DispatchResultWithPostInfo {
            ensure!(
                !crate::recovery::recovery_in_progress(),
                Error::<T>::RecoveryHalted
            );
            debug!("called transfer_to_sidechain");
            let from = ensure_signed(origin)?;
            let nonce = frame_system::Pallet::<T>::account_nonce(&from);
            let timepoint = bridge_multisig::Pallet::<T>::thischain_timepoint();
            Self::add_request(&OffchainRequest::outgoing(OutgoingRequest::Transfer(
                OutgoingTransfer {
                    from: from.clone(),
                    to,
                    asset_id,
                    amount,
                    nonce,
                    network_id,
                    timepoint,
                },
            )))?;
            frame_system::Pallet::<T>::inc_account_nonce(&from);
            Ok(().into())
        }

        /// Load incoming request from Sidechain by the given transaction hash.
        ///
        /// Parameters:
        /// - `eth_tx_hash` - transaction hash on Sidechain.
        /// - `kind` - incoming request type.
        /// - `network_id` - network identifier.

        #[transactional]
        #[pallet::call_index(4)]
        #[pallet::weight(<T as Config>::WeightInfo::request_from_sidechain().saturating_add(bridge_multisig::Pallet::<T>::protocol_validation_weight()).saturating_add(crate::recovery::resolution_weight::<T>()).saturating_add(if matches!(kind, IncomingRequestKind::Transaction(k) if k.peer_change_direction().is_some()) { T::DbWeight::get().reads_writes(41, 2).saturating_add(Weight::from_parts(0, 41 * 4096 + 2 * 131072)) } else { Weight::zero() }).saturating_add(if matches!(kind, IncomingRequestKind::Transaction(IncomingTransactionRequestKind::TransferAt(_))) { Pallet::<T>::deposit_marker_read_weight(26) } else { Pallet::<T>::deposit_marker_read_weight(4) }).saturating_add(bridge_types::recovery::completion_weight::<T>(16)))]
        pub fn request_from_sidechain(
            origin: OriginFor<T>,
            eth_tx_hash: H256,
            kind: IncomingRequestKind,
            network_id: BridgeNetworkId<T>,
        ) -> DispatchResultWithPostInfo {
            ensure!(
                crate::recovery::inbound_allowed::<T>(),
                Error::<T>::RecoveryHalted
            );
            debug!("called request_from_sidechain");
            let from = ensure_signed(origin)?;
            // Public transaction hashes are unauthenticated work hints. Reserve the
            // remaining queue capacity for authenticated imports and bridge operations.
            ensure!(
                RequestsQueue::<T>::get(network_id).len()
                    < (T::MaxRequestsPerQueue::get() / 4) as usize,
                Error::<T>::RequestsQueueFull
            );
            let timepoint = bridge_multisig::Pallet::<T>::thischain_timepoint();
            let request = match kind {
                IncomingRequestKind::Transaction(kind) => {
                    ensure!(
                        kind != IncomingTransactionRequestKind::TransferXOR,
                        Error::<T>::Unavailable
                    );
                    if let IncomingTransactionRequestKind::TransferAt(index) = kind {
                        Self::validate_public_deposit_hint(network_id, eth_tx_hash, index)?;
                    }
                    let load = LoadIncomingTransactionRequest::new(
                        from.clone(),
                        eth_tx_hash,
                        timepoint,
                        kind,
                        network_id,
                    );
                    let request = if let Some(added) = kind.peer_change_direction() {
                        let (operation, _, expected_added) =
                            PendingPeerOperation::<T>::get(network_id, kind.is_compat())
                                .ok_or(Error::<T>::NoPendingPeer)?;
                        ensure!(
                            expected_added == added && PendingPeer::<T>::contains_key(network_id),
                            Error::<T>::WrongPendingPeer
                        );
                        if network_id == T::GetEthNetworkId::get()
                            && ValMasterRequestEpoch::<T>::contains_key(operation)
                        {
                            LoadIncomingRequest::GovernedPeerChange(load, operation)
                        } else {
                            LoadIncomingRequest::PeerChange(load, operation)
                        }
                    } else {
                        LoadIncomingRequest::Transaction(load)
                    };
                    OffchainRequest::LoadIncoming(request)
                }
                IncomingRequestKind::Meta(kind) => {
                    ensure!(
                        kind != IncomingMetaRequestKind::CancelOutgoingRequest,
                        Error::<T>::Unavailable
                    );
                    OffchainRequest::load_incoming_meta(LoadIncomingMetaRequest::new(
                        from.clone(),
                        eth_tx_hash,
                        timepoint,
                        kind,
                        network_id,
                    ))
                }
            };
            Self::add_request(&request)
                .map(|_| Pays::Yes.into())
                .map_err(Into::into)
        }

        /// Finalize incoming request (see `Pallet::finalize_incoming_request_inner`).
        ///
        /// Can be only called from a bridge account.
        ///
        /// Parameters:
        /// - `request` - an incoming request.
        /// - `network_id` - network identifier.
        #[pallet::call_index(5)]
        #[pallet::weight(<T as Config>::WeightInfo::finalize_incoming_request().saturating_mul(3).saturating_add(bridge_multisig::Pallet::<T>::protocol_validation_weight()).saturating_add(crate::recovery::resolution_weight::<T>()).saturating_add(Pallet::<T>::control_acknowledgement_weight()).saturating_add(Pallet::<T>::deposit_marker_read_weight(4)).saturating_add(bridge_types::recovery::completion_weight::<T>(32)))]
        pub fn finalize_incoming_request(
            origin: OriginFor<T>,
            hash: H256,
            network_id: BridgeNetworkId<T>,
        ) -> DispatchResultWithPostInfo {
            ensure!(
                crate::recovery::inbound_allowed::<T>(),
                Error::<T>::RecoveryHalted
            );
            debug!("called finalize_incoming_request");
            let _ = Self::ensure_bridge_account(origin, network_id)?;
            let request =
                Requests::<T>::get(network_id, &hash).ok_or(Error::<T>::UnknownRequest)?;
            let (request, hash) = request
                .as_incoming()
                .ok_or(Error::<T>::ExpectedIncomingRequest)?;
            Self::finalize_incoming_request_inner(request, hash, network_id)
                .map(|_| Pays::Yes.into())
                .map_err(Into::into)
        }

        /// Add a new peer to the bridge peers set.
        ///
        /// Parameters:
        /// - `account_id` - account id on thischain.
        /// - `address` - account id on sidechain.
        /// - `network_id` - network identifier.

        #[transactional]
        #[pallet::call_index(6)]
        #[pallet::weight(EXTRINSIC_FIXED_WEIGHT.saturating_add(Pallet::<T>::signing_commitment_weight(0).saturating_mul(2)).saturating_add(T::DbWeight::get().writes(2)).saturating_add(bridge_types::recovery::completion_weight::<T>(4)))]
        pub fn add_peer(
            origin: OriginFor<T>,
            account_id: <T as frame_system::pallet::Config>::AccountId,
            address: EthAddress,
            network_id: BridgeNetworkId<T>,
        ) -> DispatchResultWithPostInfo {
            ensure!(
                !crate::recovery::recovery_in_progress(),
                Error::<T>::RecoveryHalted
            );
            debug!("called change_peers_out");
            ensure_root(origin)?;
            let from = Self::authority_account().ok_or(Error::<T>::AuthorityAccountNotSet)?;
            let nonce = frame_system::Pallet::<T>::account_nonce(&from);
            let timepoint = bridge_multisig::Pallet::<T>::thischain_timepoint();
            Self::add_request(&OffchainRequest::outgoing(OutgoingRequest::AddPeer(
                OutgoingAddPeer {
                    author: from.clone(),
                    peer_account_id: account_id.clone(),
                    peer_address: address,
                    nonce,
                    network_id,
                    timepoint,
                },
            )))?;
            frame_system::Pallet::<T>::inc_account_nonce(&from);
            if network_id == T::GetEthNetworkId::get() {
                let nonce = frame_system::Pallet::<T>::account_nonce(&from);
                Self::add_request(&OffchainRequest::outgoing(OutgoingRequest::AddPeerCompat(
                    OutgoingAddPeerCompat {
                        author: from.clone(),
                        peer_account_id: account_id,
                        peer_address: address,
                        nonce,
                        network_id,
                        timepoint,
                    },
                )))?;
                frame_system::Pallet::<T>::inc_account_nonce(&from);
            }
            Ok(().into())
        }

        /// Remove peer from the the bridge peers set.
        ///
        /// Parameters:
        /// - `account_id` - account id on thischain.
        /// - `network_id` - network identifier.

        #[transactional]
        #[pallet::call_index(7)]
        #[pallet::weight(EXTRINSIC_FIXED_WEIGHT.saturating_add(Pallet::<T>::signing_commitment_weight(0).saturating_mul(2)).saturating_add(T::DbWeight::get().writes(2)).saturating_add(bridge_types::recovery::completion_weight::<T>(4)))]
        pub fn remove_peer(
            origin: OriginFor<T>,
            account_id: <T as frame_system::pallet::Config>::AccountId,
            peer_address: Option<EthAddress>,
            network_id: BridgeNetworkId<T>,
        ) -> DispatchResultWithPostInfo {
            ensure!(
                !crate::recovery::recovery_in_progress(),
                Error::<T>::RecoveryHalted
            );
            debug!("called change_peers_out");
            ensure_root(origin)?;
            let from = Self::authority_account().ok_or(Error::<T>::AuthorityAccountNotSet)?;
            let peer_address = if PeerAddress::<T>::contains_key(network_id, &account_id) {
                if let Some(peer_address) = peer_address {
                    ensure!(
                        peer_address == Self::peer_address(network_id, &account_id),
                        Error::<T>::UnknownPeerId
                    );
                    peer_address
                } else {
                    Self::peer_address(network_id, &account_id)
                }
            } else {
                peer_address.ok_or(Error::<T>::UnknownPeerId)?
            };
            let timepoint = bridge_multisig::Pallet::<T>::thischain_timepoint();
            let compat_hash = if network_id == T::GetEthNetworkId::get() {
                let nonce = frame_system::Pallet::<T>::account_nonce(&from);
                let request = OffchainRequest::outgoing(OutgoingRequest::RemovePeerCompat(
                    OutgoingRemovePeerCompat {
                        author: from.clone(),
                        peer_account_id: account_id.clone(),
                        peer_address,
                        nonce,
                        network_id,
                        timepoint,
                    },
                ));
                Self::add_request(&request)?;
                frame_system::Pallet::<T>::inc_account_nonce(&from);
                Some(request.hash())
            } else {
                None
            };
            let nonce = frame_system::Pallet::<T>::account_nonce(&from);
            Self::add_request(&OffchainRequest::outgoing(OutgoingRequest::RemovePeer(
                OutgoingRemovePeer {
                    author: from.clone(),
                    peer_account_id: account_id,
                    peer_address,
                    nonce,
                    network_id,
                    timepoint,
                    compat_hash,
                },
            )))?;
            frame_system::Pallet::<T>::inc_account_nonce(&from);
            Ok(().into())
        }

        /// Prepare the given bridge for migration.
        ///
        /// Can only be called by an authority.
        ///
        /// Parameters:
        /// - `network_id` - bridge network identifier.

        #[transactional]
        #[pallet::call_index(8)]
        #[pallet::weight(EXTRINSIC_FIXED_WEIGHT.saturating_add(Pallet::<T>::signing_commitment_weight(0)).saturating_add(bridge_types::recovery::completion_weight::<T>(4)))]
        pub fn prepare_for_migration(
            origin: OriginFor<T>,
            network_id: BridgeNetworkId<T>,
        ) -> DispatchResultWithPostInfo {
            ensure!(
                !crate::recovery::recovery_in_progress(),
                Error::<T>::RecoveryHalted
            );
            debug!("called prepare_for_migration");
            ensure_root(origin)?;
            if BridgeSignatureVersions::<T>::get(network_id) == BridgeSignatureVersion::V1
                && Peers::<T>::get(network_id).len() < MINIMUM_PEERS_FOR_MIGRATION
            {
                return Err(Error::<T>::UnsafeMigration.into());
            }
            let from = Self::authority_account().ok_or(Error::<T>::AuthorityAccountNotSet)?;
            let nonce = frame_system::Pallet::<T>::account_nonce(&from);
            let timepoint = bridge_multisig::Pallet::<T>::thischain_timepoint();
            Self::add_request(&OffchainRequest::outgoing(
                OutgoingRequest::PrepareForMigration(OutgoingPrepareForMigration {
                    author: from.clone(),
                    nonce,
                    network_id,
                    timepoint,
                }),
            ))?;
            frame_system::Pallet::<T>::inc_account_nonce(&from);
            Ok(().into())
        }

        /// Migrate the given bridge to a new smart-contract.
        ///
        /// Can only be called by an authority.
        ///
        /// Parameters:
        /// - `new_contract_address` - new sidechain ocntract address.
        /// - `erc20_native_tokens` - migrated assets ids.
        /// - `network_id` - bridge network identifier.

        #[transactional]
        #[pallet::call_index(9)]
        #[pallet::weight(EXTRINSIC_FIXED_WEIGHT.saturating_add(Pallet::<T>::signing_commitment_weight((erc20_native_tokens.len() as u64).saturating_mul(32))).saturating_add(T::DbWeight::get().reads_writes(2, 1)).saturating_add(Weight::from_parts(0, 8192)).saturating_add(bridge_types::recovery::completion_weight::<T>(4)))]
        pub fn migrate(
            origin: OriginFor<T>,
            new_contract_address: EthAddress,
            erc20_native_tokens: Vec<EthAddress>,
            network_id: BridgeNetworkId<T>,
            new_signature_version: BridgeSignatureVersion,
        ) -> DispatchResultWithPostInfo {
            ensure!(
                !crate::recovery::recovery_in_progress(),
                Error::<T>::RecoveryHalted
            );
            debug!("called prepare_for_migration");
            ensure_root(origin)?;
            let from = Self::authority_account().ok_or(Error::<T>::AuthorityAccountNotSet)?;
            let nonce = frame_system::Pallet::<T>::account_nonce(&from);
            let timepoint = bridge_multisig::Pallet::<T>::thischain_timepoint();
            Self::add_request(&OffchainRequest::outgoing(OutgoingRequest::Migrate(
                OutgoingMigrate {
                    author: from.clone(),
                    new_contract_address,
                    erc20_native_tokens,
                    nonce,
                    network_id,
                    timepoint,
                    new_signature_version,
                },
            )))?;
            frame_system::Pallet::<T>::inc_account_nonce(&from);
            Ok(().into())
        }

        /// Register the given incoming request and add it to the queue.
        ///
        /// Calls `validate` and `prepare` on the request, adds it to the queue and maps it with the
        /// corresponding load-incoming-request and removes the load-request from the queue.
        ///
        /// Can only be called by a bridge account.
        #[pallet::call_index(10)]
        #[pallet::weight(<T as Config>::WeightInfo::register_incoming_request().saturating_mul(3).saturating_add(bridge_multisig::Pallet::<T>::protocol_validation_weight()).saturating_add(crate::recovery::resolution_weight::<T>()).saturating_add(if matches!(incoming_request, IncomingRequest::ChangePeers(_) | IncomingRequest::ChangePeersCompat(_) | IncomingRequest::Migrate(_)) { Pallet::<T>::control_acknowledgement_weight() } else { Weight::zero() }).saturating_add(Pallet::<T>::deposit_marker_read_weight(12)).saturating_add(bridge_types::recovery::completion_weight::<T>(24)))]
        pub fn register_incoming_request(
            origin: OriginFor<T>,
            incoming_request: IncomingRequest<T>,
        ) -> DispatchResultWithPostInfo {
            ensure!(
                crate::recovery::inbound_allowed::<T>(),
                Error::<T>::RecoveryHalted
            );
            debug!("called register_incoming_request");
            let net_id = incoming_request.network_id();
            let _ = Self::ensure_bridge_account(origin, net_id)?;
            ensure!(
                !matches!(incoming_request, IncomingRequest::DepositLog(..)),
                Error::<T>::IncomingRequestHashMismatch
            );
            Self::register_incoming_request_inner(
                &OffchainRequest::incoming(incoming_request),
                net_id,
            )
            .map(|_| Pays::Yes.into())
            .map_err(Into::into)
        }

        /// Import the given incoming request.
        ///
        /// Register's the load request, then registers and finalizes the incoming request if it
        /// succeeded, otherwise aborts the load request.
        ///
        /// Can only be called by a bridge account.
        #[pallet::call_index(11)]
        #[pallet::weight(({
            <T as Config>::WeightInfo::request_from_sidechain()
                .saturating_add(crate::recovery::resolution_weight::<T>())
                .saturating_add(<T as Config>::WeightInfo::register_incoming_request())
                .saturating_add(if incoming_request_result.is_ok() {
                    <T as Config>::WeightInfo::finalize_incoming_request()
                } else {
                    <T as Config>::WeightInfo::abort_request()
                }).saturating_mul(3).saturating_add(bridge_multisig::Pallet::<T>::protocol_validation_weight()).saturating_add(if matches!(load_incoming_request, LoadIncomingRequest::PeerChange(..) | LoadIncomingRequest::GovernedPeerChange(..)) || matches!(incoming_request_result, Ok(IncomingRequest::ChangePeers(_) | IncomingRequest::ChangePeersCompat(_) | IncomingRequest::Migrate(_))) { Pallet::<T>::control_acknowledgement_weight().saturating_mul(3) } else { Weight::zero() })
        }).saturating_add(if matches!(load_incoming_request, LoadIncomingRequest::DepositLog(..) | LoadIncomingRequest::LegacyDepositLog(..)) { Pallet::<T>::deposit_replay_weight() } else { Pallet::<T>::deposit_marker_read_weight(20) }).saturating_add(bridge_types::recovery::completion_weight::<T>(64)))]
        pub fn import_incoming_request(
            origin: OriginFor<T>,
            load_incoming_request: LoadIncomingRequest<T>,
            incoming_request_result: Result<IncomingRequest<T>, DispatchError>,
        ) -> DispatchResultWithPostInfo {
            ensure!(
                crate::recovery::inbound_allowed::<T>(),
                Error::<T>::RecoveryHalted
            );
            debug!("called import_incoming_request");
            let net_id = load_incoming_request.network_id();
            let _ = Self::ensure_bridge_account(origin, net_id)?;
            Self::inner_import_incoming_request(
                net_id,
                load_incoming_request,
                incoming_request_result,
            )
            .map(|_| Pays::Yes.into())
            .map_err(Into::into)
        }

        /// Approve the given outgoing request. The function is used by bridge peers.
        ///
        /// Verifies the peer signature of the given request and adds it to `RequestApprovals`.
        /// Once quorum is collected, the request gets finalized and removed from request queue.
        #[pallet::call_index(12)]
        #[pallet::weight((<T as Config>::WeightInfo::approve_request()
                .max(<T as Config>::WeightInfo::approve_request_finalize())
                .saturating_mul(3)
                .saturating_add(bridge_multisig::Pallet::<T>::protocol_validation_weight())
                .saturating_add(Pallet::<T>::approval_reconciliation_weight(*network_id, *hash).saturating_mul(3))).saturating_add(bridge_types::recovery::completion_weight::<T>(8)))]
        pub fn approve_request(
            origin: OriginFor<T>,
            ocw_public: ecdsa::Public,
            hash: H256,
            signature_params: SignatureParams,
            network_id: BridgeNetworkId<T>,
        ) -> DispatchResultWithPostInfo {
            debug!("called approve_request");
            let author = ensure_signed(origin)?;
            let net_id = network_id;
            let target = Self::ensure_peer(&author, net_id)
                .and_then(|_| Self::retryable_outgoing_request(net_id, hash).map_err(Into::into))
                .map_err(|error| Self::approval_rejection(net_id, hash, error, Weight::zero()))?;
            Self::ensure_new_approval_allowed(&target.0, hash).map_err(|error| {
                Self::approval_rejection(
                    net_id,
                    hash,
                    error.into(),
                    Self::approval_payload_checks_weight(),
                )
            })?;
            Self::inner_approve_request(target, ocw_public, hash, signature_params, author, net_id)
                // Validation and preparation reconcile the same pre-dispatch
                // signatures too. Refund only unused recovery work, keeping the
                // allowance for both admission passes and dispatch.
                .map(|(dispatch_weight, recoveries, message_bytes)| {
                    (
                        Some(Self::approval_actual_weight(
                            dispatch_weight,
                            recoveries,
                            message_bytes,
                        )),
                        Pays::Yes,
                    )
                        .into()
                })
                .map_err(Into::into)
        }

        /// Cancels a registered request.
        ///
        /// Loads request by the given `hash`, cancels it, changes its status to `Failed` and
        /// removes it from the request queues.
        ///
        /// Can only be called from a bridge account.
        #[pallet::call_index(13)]
        #[pallet::weight(<T as Config>::WeightInfo::abort_request().saturating_mul(3).saturating_add(bridge_multisig::Pallet::<T>::protocol_validation_weight()).saturating_add(Pallet::<T>::control_acknowledgement_weight()).saturating_add(Pallet::<T>::deposit_marker_read_weight(4)).saturating_add(bridge_types::recovery::completion_weight::<T>(24)))]
        pub fn abort_request(
            origin: OriginFor<T>,
            hash: H256,
            error: DispatchError,
            network_id: BridgeNetworkId<T>,
        ) -> DispatchResultWithPostInfo {
            debug!(
                "called abort_request. Hash: {:?}, reason: {:?}",
                hash, error
            );
            let _ = Self::ensure_bridge_account(origin, network_id)?;
            let request = Requests::<T>::get(network_id, hash).ok_or(Error::<T>::UnknownRequest)?;
            Self::inner_abort_request(&request, hash, error, network_id)
                .map(|_| Pays::Yes.into())
                .map_err(Into::into)
        }

        /// Add the given peer to the peers set without additional checks.
        ///
        /// Can only be called by a root account.

        #[transactional]
        #[pallet::call_index(14)]
        // eth-bridge pallet will be deprecated soon, so we set const weight here
        #[pallet::weight((EXTRINSIC_FIXED_WEIGHT).saturating_add(bridge_types::recovery::completion_weight::<T>(4)))]
        pub fn force_add_peer(
            origin: OriginFor<T>,
            who: <T as frame_system::pallet::Config>::AccountId,
            address: EthAddress,
            network_id: BridgeNetworkId<T>,
        ) -> DispatchResultWithPostInfo {
            ensure!(
                !crate::recovery::recovery_in_progress(),
                Error::<T>::RecoveryHalted
            );
            let _ = ensure_root(origin)?;
            let mut peers = Peers::<T>::get(network_id);
            if !peers.contains(&who) {
                ensure!(
                    !PendingPeer::<T>::contains_key(network_id),
                    Error::<T>::TooManyPendingPeers
                );
                ensure!(peers.len() < MAX_PEERS, Error::<T>::CantAddMorePeers);
                let bridge_account =
                    Self::bridge_account(network_id).ok_or(Error::<T>::UnknownNetwork)?;
                bridge_multisig::Pallet::<T>::add_signatory(
                    RawOrigin::Signed(bridge_account).into(),
                    who.clone(),
                )
                .map_err(|e| e.error)?;
                PeerAddress::<T>::insert(network_id, &who, address);
                PeerAccountId::<T>::insert(network_id, &address, who.clone());
                peers.insert(who);
                Peers::<T>::insert(network_id, peers);
            }
            Ok(().into())
        }

        /// Remove asset
        ///
        /// Can only be called by root.
        #[pallet::call_index(15)]
        // eth-bridge pallet will be deprecated soon, so we set const weight here
        #[pallet::weight((EXTRINSIC_FIXED_WEIGHT).saturating_add(bridge_types::recovery::completion_weight::<T>(4)))]
        pub fn remove_sidechain_asset(
            origin: OriginFor<T>,
            asset_id: AssetIdOf<T>,
            network_id: BridgeNetworkId<T>,
        ) -> DispatchResultWithPostInfo {
            ensure!(
                !crate::recovery::recovery_in_progress(),
                Error::<T>::RecoveryHalted
            );
            log::debug!("called remove_sidechain_asset. asset_id: {:?}", asset_id);
            ensure_root(origin)?;
            ensure!(
                !Self::has_active_outgoing_transfer_request(network_id, &asset_id),
                Error::<T>::ActiveOutgoingTransferRequest
            );
            T::AssetInfoProvider::ensure_asset_exists(&asset_id)?;
            let token_address = RegisteredSidechainToken::<T>::get(network_id, &asset_id)
                .ok_or(Error::<T>::UnknownAssetId)?;
            RegisteredAsset::<T>::remove(network_id, &asset_id);
            RegisteredSidechainAsset::<T>::remove(network_id, &token_address);
            RegisteredSidechainToken::<T>::remove(network_id, &asset_id);
            SidechainAssetPrecision::<T>::remove(network_id, &asset_id);
            Ok(().into())
        }

        /// Retained for decoding historical calls. New registration requires
        /// `register_existing_sidechain_asset_with_precision`, because local
        /// asset precision cannot establish the remote token's decimals.
        #[pallet::call_index(16)]
        #[pallet::weight((EXTRINSIC_FIXED_WEIGHT).saturating_add(bridge_types::recovery::completion_weight::<T>(4)))]
        pub fn register_existing_sidechain_asset(
            origin: OriginFor<T>,
            asset_id: AssetIdOf<T>,
            token_address: EthAddress,
            network_id: BridgeNetworkId<T>,
        ) -> DispatchResultWithPostInfo {
            ensure!(
                !crate::recovery::recovery_in_progress(),
                Error::<T>::RecoveryHalted
            );
            ensure_root(origin)?;
            let _ = (asset_id, token_address, network_id);
            Err(Error::<T>::Unavailable.into())
        }

        /// Explicitly clear collected signatures for a request.
        ///
        /// Used by operators to recover from failed finalization without implicitly wiping
        /// approvals on-chain.
        #[pallet::call_index(17)]
        #[pallet::weight((EXTRINSIC_FIXED_WEIGHT).saturating_add(bridge_types::recovery::completion_weight::<T>(4)))]
        pub fn reset_request_signatures(
            origin: OriginFor<T>,
            network_id: BridgeNetworkId<T>,
            hash: H256,
        ) -> DispatchResultWithPostInfo {
            ensure!(
                !crate::recovery::recovery_in_progress(),
                Error::<T>::RecoveryHalted
            );
            ensure_root(origin)?;
            crate::recovery::ensure_outgoing_active::<T>(network_id, hash)?;
            let status =
                RequestStatuses::<T>::get(network_id, &hash).ok_or(Error::<T>::UnknownRequest)?;
            ensure!(
                matches!(
                    status,
                    RequestStatus::Failed(_) | RequestStatus::Broken(_, _)
                ) && !matches!(status, RequestStatus::Broken(_, reason) if reason == Error::<T>::CutoverReconciliationRequired.into()),
                Error::<T>::RequestStatusNotResettable
            );
            ensure!(
                Requests::<T>::contains_key(network_id, &hash),
                Error::<T>::UnknownRequest
            );
            Self::clear_request_signatures(network_id, &hash);
            Self::deposit_event(Event::RequestSignaturesCleared(hash));
            Ok(().into())
        }

        /// Approve cancellation of an existing bridge multisig operation.
        ///
        /// The current peer quorum can release abandoned capacity without the
        /// proposer or execution of the proposed call. This does not create a
        /// new multisig operation, so it remains available when its queue is full.
        #[pallet::call_index(18)]
        #[pallet::weight((bridge_multisig::Pallet::<T>::cancellation_weight().saturating_add(bridge_multisig::Pallet::<T>::protocol_validation_weight())).saturating_add(bridge_types::recovery::completion_weight::<T>(4)))]
        pub fn cancel_pending_multisig(
            origin: OriginFor<T>,
            network_id: BridgeNetworkId<T>,
            call_hash: [u8; 32],
            timepoint: Timepoint<T>,
        ) -> DispatchResultWithPostInfo {
            let who = ensure_signed(origin)?;
            let peers = Peers::<T>::get(network_id);
            ensure!(peers.contains(&who), Error::<T>::Forbidden);
            let id = BridgeAccount::<T>::get(network_id).ok_or(Error::<T>::UnknownNetwork)?;
            bridge_multisig::Pallet::<T>::approve_cancellation(
                &who,
                &id,
                timepoint,
                &call_hash,
                |peer| peers.contains(peer),
            )?;
            Ok(().into())
        }

        /// Recheck an already signed request after a peer change or repair of a
        /// failed local finalization. Signatures authorize the operation; the
        /// submitter only pays to retry its bounded local accounting.
        #[pallet::call_index(19)]
        #[pallet::weight((Pallet::<T>::finalization_declared_weight(*network_id, *hash)).saturating_add(bridge_types::recovery::completion_weight::<T>(8)))]
        pub fn finalize_approved_request(
            origin: OriginFor<T>,
            network_id: BridgeNetworkId<T>,
            hash: H256,
        ) -> DispatchResultWithPostInfo {
            let _ = ensure_signed(origin)?;
            let request =
                Self::finalizable_outgoing_request(network_id, hash).map_err(|error| {
                    Self::approval_rejection(network_id, hash, error, Weight::zero())
                })?;
            // Applied signed transactions perform these pre-signature checks in
            // both validate and prepare. Capture their byte bound before local
            // finalization can change any request or bridge metadata. The extra
            // length/tag query is charged explicitly with the two admissions.
            let admission_weight = Self::finalization_admission_weight(
                Self::approval_message_byte_bound(network_id, hash),
            );
            let encoded = request.to_eth_abi(hash)?;
            let (approvals, approvers, recoveries) =
                Self::current_request_approvals(network_id, hash, encoded.as_raw())?;
            ensure!(
                Self::has_current_approval_quorum(network_id, &request, &approvers)?,
                Error::<T>::InsufficientCurrentApprovals
            );
            RequestApprovals::<T>::insert(network_id, hash, approvals);
            RequestApprovers::<T>::insert(network_id, hash, approvers);
            Self::finalize_outgoing_with_public_approvals(&request, hash, network_id);
            Ok((
                Some(
                    <T as Config>::WeightInfo::approve_request_finalize()
                        .saturating_add(Self::approval_reconciliation_weight_for(recoveries))
                        .saturating_add(Self::approval_metadata_read_weight())
                        .saturating_add(
                            Self::approval_message_weight(encoded.as_raw().len() as u64),
                        )
                        .saturating_add(bridge_multisig::Pallet::<T>::protocol_validation_weight())
                        .saturating_add(admission_weight)
                        .saturating_add(bridge_types::recovery::completion_weight::<T>(8)),
                ),
                Pays::Yes,
            )
                .into())
        }

        /// Attach a bridge-owned local representation to a remote token.
        /// Governance must verify and supply the remote token's precision; it
        /// is independent of the local representation's precision. Existing
        /// registrations and partial mappings are never overwritten.
        #[pallet::call_index(20)]
        #[pallet::weight((EXTRINSIC_FIXED_WEIGHT
            .saturating_add(T::DbWeight::get().reads_writes(12, 4))
            .saturating_add(frame_support::weights::Weight::from_parts(0, 32_768))).saturating_add(bridge_types::recovery::completion_weight::<T>(4)))]
        pub fn register_existing_sidechain_asset_with_precision(
            origin: OriginFor<T>,
            asset_id: AssetIdOf<T>,
            token_address: EthAddress,
            sidechain_precision: BalancePrecision,
            network_id: BridgeNetworkId<T>,
        ) -> DispatchResultWithPostInfo {
            ensure!(
                !crate::recovery::recovery_in_progress(),
                Error::<T>::RecoveryHalted
            );
            ensure_root(origin)?;
            let bridge_account =
                Self::bridge_account(network_id).ok_or(Error::<T>::UnknownNetwork)?;
            T::AssetInfoProvider::ensure_asset_exists(&asset_id)?;
            ensure!(
                network_id != T::GetEthNetworkId::get()
                    || !Self::is_legacy_ethereum_xor_asset(&asset_id),
                Error::<T>::DeprecatedLegacyXor
            );
            ensure!(
                !Self::is_deprecated_sidechain_token(network_id, &token_address),
                Error::<T>::DeprecatedLegacyXor
            );
            ensure!(!token_address.is_zero(), Error::<T>::InvalidAddress);
            ensure!(
                !RegisteredAsset::<T>::contains_key(network_id, &asset_id)
                    && !RegisteredSidechainToken::<T>::contains_key(network_id, &asset_id)
                    && !RegisteredSidechainAsset::<T>::contains_key(network_id, &token_address)
                    && !SidechainAssetPrecision::<T>::contains_key(network_id, &asset_id),
                Error::<T>::TokenIsAlreadyAdded
            );
            // Native asset issuers cannot be silently reclassified as remote
            // assets, even though the historical bridge has mint permissions.
            ensure!(
                T::AssetInfoProvider::is_asset_owner(&asset_id, &bridge_account),
                Error::<T>::TokenIsNotOwnedByTheAuthor
            );
            let (_, _, local_precision, ..) = T::AssetInfoProvider::get_asset_info(&asset_id);
            ensure!(
                sidechain_precision <= DEFAULT_BALANCE_PRECISION
                    && local_precision <= DEFAULT_BALANCE_PRECISION,
                Error::<T>::UnsupportedAssetPrecision
            );
            RegisteredAsset::<T>::insert(network_id, &asset_id, AssetKind::Sidechain);
            RegisteredSidechainAsset::<T>::insert(network_id, &token_address, asset_id);
            RegisteredSidechainToken::<T>::insert(network_id, &asset_id, token_address);
            SidechainAssetPrecision::<T>::insert(network_id, &asset_id, sidechain_precision);
            Ok(().into())
        }
        /// Configure the verified VAL proxy implementation on Ethereum mainnet.
        #[pallet::call_index(21)]
        #[pallet::weight(EXTRINSIC_FIXED_WEIGHT.saturating_add(T::DbWeight::get().reads_writes(8, 4)).saturating_add(Weight::from_parts(0, 32 * 1024)))]
        pub fn set_val_master_domain(
            origin: OriginFor<T>,
            domain: Option<ValMasterDomain>,
        ) -> DispatchResultWithPostInfo {
            ensure_root(origin)?;
            if let Some(config) = &domain {
                Self::validate_val_master_domain(config)?;
            }
            if ValMasterSigningDomain::<T>::get() != domain {
                let mut epoch = ValMasterEpoch::<T>::get();
                if let Some(config) = domain {
                    if ValMasterDomainHistory::<T>::get(epoch) != Some(config) {
                        epoch = epoch
                            .checked_add(1)
                            .ok_or(Error::<T>::InvalidFunctionInput)?;
                        ensure!(
                            !ValMasterDomainHistory::<T>::contains_key(epoch),
                            Error::<T>::InvalidFunctionInput
                        );
                        ValMasterDomainHistory::<T>::insert(epoch, config);
                        ValMasterEpoch::<T>::put(epoch);
                    }
                }
                ValMasterDomainChangedAt::<T>::put(frame_system::Pallet::<T>::block_number());
                ValMasterSigningDomain::<T>::set(domain);
                Self::deposit_event(Event::ValMasterDomainChanged(epoch, domain));
            }
            Ok(().into())
        }

        /// Attest a finalized post-upgrade Ethereum block for a previously
        /// debited VAL withdrawal. Each peer independently verifies the anchor.
        #[pallet::call_index(22)]
        #[pallet::weight(Pallet::<T>::val_reapproval_weight())]
        #[frame_support::transactional]
        pub fn reauthorize_val_withdrawal(
            origin: OriginFor<T>,
            hash: H256,
            ethereum_height: u64,
            ethereum_hash: H256,
        ) -> DispatchResult {
            ensure_root(origin)?;
            Self::reauthorize_val(
                hash,
                ethereum_height,
                ethereum_hash,
                None,
                &Default::default(),
            )
        }

        /// Reconcile both exact legs of the pending governance-authorized Ethereum peer change.
        #[pallet::call_index(23)]
        #[pallet::weight(EXTRINSIC_FIXED_WEIGHT.saturating_add(T::DbWeight::get().reads_writes(124, 30))
            .saturating_add(Weight::from_parts(2_000_000_000, 1024 * 1024)))]
        #[frame_support::transactional]
        pub fn reconcile_val_peer_rotation(
            origin: OriginFor<T>,
            primary: H256,
            compat: H256,
            action: ValRotationAction,
        ) -> DispatchResult {
            ensure_root(origin)?;
            Self::reconcile_val_rotation(primary, compat, action)
        }

        /// Attest an original finalized VAL transfer recorded before BridgeProxy tracked
        /// it. Governance attests the original quorum and the independent settlement and
        /// refund review. The proof authenticates the retained native state at the checkpoint.
        #[pallet::call_index(24)]
        #[pallet::weight(Pallet::<T>::val_reapproval_weight())]
        #[frame_support::transactional]
        pub fn reauthorize_val_withdrawal_with_history(
            origin: OriginFor<T>,
            hash: H256,
            ethereum_height: u64,
            ethereum_hash: H256,
            custody_review: H256,
            checkpoint_proof: ValCheckpointProof,
        ) -> DispatchResult {
            ensure_root(origin)?;
            ensure!(
                !custody_review.is_zero() && !checkpoint_proof.is_empty(),
                Error::<T>::InvalidFunctionInput
            );
            ensure!(
                ValCustodyReviewDecisions::<T>::get(hash)
                    == Some((
                        ethereum_height,
                        ethereum_hash,
                        custody_review,
                        ValMasterEpoch::<T>::get()
                    )),
                Error::<T>::CustodyReviewRequired
            );
            Self::reauthorize_val(
                hash,
                ethereum_height,
                ethereum_hash,
                Some(custody_review),
                &checkpoint_proof,
            )?;
            ValCustodyReviewDecisions::<T>::remove(hash);
            Ok(())
        }
        /// Record the bridge multisig's independent reconciliation for a single historical
        /// claim. The attestation alone never opens a signing round. None revokes it.
        #[pallet::call_index(25)]
        #[pallet::weight(Pallet::<T>::val_reapproval_weight())]
        pub fn record_val_custody_review(
            origin: OriginFor<T>,
            hash: H256,
            ethereum_height: u64,
            ethereum_hash: H256,
            custody_review: Option<H256>,
        ) -> DispatchResult {
            let network = T::GetEthNetworkId::get();
            let bridge = Self::ensure_bridge_account(origin, network).map_err(|e| e.error)?;
            Self::set_val_custody_decision(
                network,
                &bridge,
                hash,
                ethereum_height,
                ethereum_hash,
                custody_review,
            )
        }
    }

    #[pallet::event]
    #[pallet::generate_deposit(pub(super) fn deposit_event)]
    pub enum Event<T: Config> {
        /// New request has been registered. [Request Hash]
        RequestRegistered(H256),
        /// The request's approvals have been collected. [Encoded Outgoing Request, Signatures]
        ApprovalsCollected(H256),
        /// The request finalization has been failed. [Request Hash]
        RequestFinalizationFailed(H256),
        /// The incoming request finalization has been failed. [Request Hash]
        IncomingRequestFinalizationFailed(H256),
        /// The incoming request has been finalized. [Request Hash]
        IncomingRequestFinalized(H256),
        /// The request was aborted and cancelled. [Request Hash]
        RequestAborted(H256),
        /// The request wasn't finalized nor cancelled. [Request Hash]
        CancellationFailed(H256),
        /// The request registration has been failed. [Request Hash, Error]
        RegisterRequestFailed(H256, DispatchError),
        /// Operators cleared stored signatures for a request. [Request Hash]
        RequestSignaturesCleared(H256),
        ValMasterDomainChanged(u64, Option<ValMasterDomain>),
        /// The historical request remains in custody pending governed reconciliation.
        CutoverRequestHeld(H256),
        /// The enactment queue could not be classified within the configured bounds.
        CutoverQueueUnreadable,
        /// Original withdrawal, new approval digest and attested Ethereum block.
        ValWithdrawalReauthorized(H256, H256, u64, H256),
        /// Historical request, Ethereum anchor and the reviewed evidence commitment.
        ValCustodyReviewRecorded(H256, u64, H256, Option<H256>),
    }

    #[cfg_attr(test, derive(PartialEq, Eq))]
    #[pallet::error]
    pub enum Error<T> {
        /// Error fetching HTTP.
        HttpFetchingError,
        /// Account not found.
        AccountNotFound,
        /// Forbidden.
        Forbidden,
        /// Request is already registered.
        RequestIsAlreadyRegistered,
        /// Failed to load sidechain transaction.
        FailedToLoadTransaction,
        /// Failed to load token precision.
        FailedToLoadPrecision,
        /// Unknown method ID.
        UnknownMethodId,
        /// Invalid contract function input.
        InvalidFunctionInput,
        /// Invalid peer signature.
        InvalidSignature,
        /// Invalid uint value.
        InvalidUint,
        /// Invalid amount value.
        InvalidAmount,
        /// Invalid balance value.
        InvalidBalance,
        /// Invalid string value.
        InvalidString,
        /// Invalid byte value.
        InvalidByte,
        /// Invalid address value.
        InvalidAddress,
        /// Invalid asset id value.
        InvalidAssetId,
        /// Invalid account id value.
        InvalidAccountId,
        /// Invalid bool value.
        InvalidBool,
        /// Invalid h256 value.
        InvalidH256,
        /// Invalid array value.
        InvalidArray,
        /// Unknown contract event.
        UnknownEvent,
        /// Unknown token address.
        UnknownTokenAddress,
        /// No local account for signing available.
        NoLocalAccountForSigning,
        /// Unsupported asset id.
        UnsupportedAssetId,
        /// Failed to sign message.
        FailedToSignMessage,
        /// Failed to send signed message.
        FailedToSendSignedTransaction,
        /// Token is not owned by the author.
        TokenIsNotOwnedByTheAuthor,
        /// Token is already added.
        TokenIsAlreadyAdded,
        /// Duplicated request.
        DuplicatedRequest,
        /// Token is unsupported.
        UnsupportedToken,
        /// Unknown peer address.
        UnknownPeerAddress,
        /// Ethereum ABI encoding error.
        EthAbiEncodingError,
        /// Ethereum ABI decoding error.
        EthAbiDecodingError,
        /// Ethereum transaction is failed.
        EthTransactionIsFailed,
        /// Ethereum transaction is succeeded.
        EthTransactionIsSucceeded,
        /// Ethereum transaction is pending.
        EthTransactionIsPending,
        /// Ethereum log was removed.
        EthLogWasRemoved,
        /// No pending peer.
        NoPendingPeer,
        /// Wrong pending peer.
        WrongPendingPeer,
        /// Too many pending peers.
        TooManyPendingPeers,
        /// Failed to get an asset by id.
        FailedToGetAssetById,
        /// Can't add more peers.
        CantAddMorePeers,
        /// Can't remove more peers.
        CantRemoveMorePeers,
        /// Peer is already added.
        PeerIsAlreadyAdded,
        /// Unknown peer id.
        UnknownPeerId,
        /// Can't reserve funds.
        CantReserveFunds,
        /// Funds are already claimed.
        AlreadyClaimed,
        /// Failed to load substrate block header.
        FailedToLoadBlockHeader,
        /// Failed to load substrate finalized head.
        FailedToLoadFinalizedHead,
        /// Unknown contract address.
        UnknownContractAddress,
        /// Invalid contract input.
        InvalidContractInput,
        /// Request is not owned by the author.
        RequestIsNotOwnedByTheAuthor,
        /// Failed to parse transaction hash in a call.
        FailedToParseTxHashInCall,
        /// Request is not ready.
        RequestIsNotReady,
        /// Unknown request.
        UnknownRequest,
        /// Request is not finalized on Sidechain.
        RequestNotFinalizedOnSidechain,
        /// Unknown network.
        UnknownNetwork,
        /// Contract is in migration stage.
        ContractIsInMigrationStage,
        /// Contract is not on migration stage.
        ContractIsNotInMigrationStage,
        /// Contract is already in migration stage.
        ContractIsAlreadyInMigrationStage,
        /// Functionality is unavailable.
        Unavailable,
        /// Failed to unreserve asset.
        FailedToUnreserve,
        /// The sidechain asset is alredy registered.
        SidechainAssetIsAlreadyRegistered,
        /// Expected an outgoing request.
        ExpectedOutgoingRequest,
        /// Expected an incoming request.
        ExpectedIncomingRequest,
        /// Unknown asset id.
        UnknownAssetId,
        /// Failed to serialize JSON.
        JsonSerializationError,
        /// Failed to deserialize JSON.
        JsonDeserializationError,
        /// Failed to load sidechain node parameters.
        FailedToLoadSidechainNodeParams,
        /// Failed to load current sidechain height.
        FailedToLoadCurrentSidechainHeight,
        /// Failed to query sidechain 'used' variable.
        FailedToLoadIsUsed,
        /// Sidechain transaction might have failed due to gas limit.
        TransactionMightHaveFailedDueToGasLimit,
        /// A transfer of XOR was expected.
        ExpectedXORTransfer,
        /// Unable to pay transfer fees.
        UnableToPayFees,
        /// The request was purposely cancelled.
        Cancelled,
        /// Unsupported asset precision.
        UnsupportedAssetPrecision,
        /// Non-zero dust.
        NonZeroDust,
        /// Increment account reference error.
        IncRefError,
        /// Unknown error.
        Other,
        /// Expected pending request.
        ExpectedPendingRequest,
        /// Too many requests queued for the network.
        RequestsQueueFull,
        /// Signatures can only be reset when a request failed or is broken.
        RequestStatusNotResettable,
        /// The historical signing format cannot safely authorize this request.
        WeakLegacySigningDisabled,
        /// Expected Ethereum network.
        ExpectedEthNetwork,
        /// Request was removed and refunded.
        RemovedAndRefunded,
        /// Authority account is not set.
        AuthorityAccountNotSet,
        /// Not enough peers provided, need at least 1
        NotEnoughPeers,
        /// Failed to read value from offchain storage.
        ReadStorageError,
        /// Bridge needs to have at least 3 peers for migration. Add new peer
        UnsafeMigration,
        /// Probably denomination factor is too big and we can't apply it
        FailedToApplyDenomination,
        /// Asset can't be removed while it has active outgoing transfer requests.
        ActiveOutgoingTransferRequest,
        /// Legacy Ethereum XOR must not be bridged or registered again.
        DeprecatedLegacyXor,
        /// HTTP response body exceeds the configured maximum size.
        HttpResponseTooLarge,
        /// The incoming request does not match its load request.
        IncomingRequestHashMismatch,
        /// The request has reached the maximum number of stored approvals.
        TooManyApprovals,
        DuplicateApproval,
        /// Bridge execution remains quarantined by the recovery release.
        RecoveryHalted,
        /// Public outgoing approvals require remote settlement, never an automatic refund.
        PublicApprovalsRequireSettlement,
        /// Too few valid signatures from the current peer set.
        InsufficientCurrentApprovals,
        /// The native finalized state and the worker do not authorize the same signature.
        FinalizedApprovalUnavailable,
        CutoverReconciliationRequired,
        /// The bridge multisig has not confirmed this claim, anchor and custody review.
        CustodyReviewRequired,
    }

    impl<T: Config> Error<T> {
        pub fn should_retry(&self) -> bool {
            match self {
                Self::HttpFetchingError
                | Self::HttpResponseTooLarge
                | Self::NoLocalAccountForSigning
                | Self::FailedToSignMessage
                | Self::FailedToLoadSidechainNodeParams
                | Self::FailedToLoadIsUsed
                | Self::FinalizedApprovalUnavailable
                | Self::JsonDeserializationError => true,
                _ => false,
            }
        }

        pub fn should_abort(&self) -> bool {
            match self {
                Self::FailedToSendSignedTransaction => false,
                _ => true,
            }
        }
    }

    /// Registered requests queue handled by off-chain workers.
    #[pallet::storage]
    #[pallet::getter(fn requests_queue)]
    pub type RequestsQueue<T: Config> =
        StorageMap<_, Twox64Concat, BridgeNetworkId<T>, Vec<H256>, ValueQuery>;

    /// Registered requests.
    #[pallet::storage]
    #[pallet::getter(fn request)]
    pub type Requests<T: Config> =
        StorageDoubleMap<_, Twox64Concat, BridgeNetworkId<T>, Identity, H256, OffchainRequest<T>>;

    /// Used to identify an incoming request by the corresponding load request.
    #[pallet::storage]
    #[pallet::getter(fn load_to_incoming_request_hash)]
    pub type LoadToIncomingRequestHash<T: Config> =
        StorageDoubleMap<_, Twox64Concat, BridgeNetworkId<T>, Identity, H256, H256, ValueQuery>;

    /// First eligible receipt-local ordinal agreed by peers for a multi-deposit transaction.
    #[pallet::storage]
    pub type DepositFirstLog<T: Config> =
        StorageDoubleMap<_, Twox64Concat, BridgeNetworkId<T>, Identity, H256, u32>;

    /// Requests statuses.
    #[pallet::storage]
    #[pallet::getter(fn request_status)]
    pub type RequestStatuses<T: Config> =
        StorageDoubleMap<_, Twox64Concat, BridgeNetworkId<T>, Identity, H256, RequestStatus>;

    /// Requests submission height map (on substrate).
    #[pallet::storage]
    #[pallet::getter(fn request_submission_height)]
    pub type RequestSubmissionHeight<T: Config> = StorageDoubleMap<
        _,
        Twox64Concat,
        BridgeNetworkId<T>,
        Identity,
        H256,
        frame_system::pallet_prelude::BlockNumberFor<T>,
        ValueQuery,
    >;

    /// Exact Ethereum signing digest at registration. Historical requests
    /// without a commitment cannot acquire new approvals.
    #[pallet::storage]
    pub type OutgoingSigningDigests<T: Config> =
        StorageDoubleMap<_, Twox64Concat, BridgeNetworkId<T>, Identity, H256, [u8; 32]>;

    #[pallet::storage]
    pub type LegacyValApprovalPeers<T: Config> = StorageValue<_, BTreeSet<T::AccountId>>;
    #[pallet::storage]
    pub type ReauthorizedValWithdrawals<T: Config> = StorageMap<_, Identity, H256, ValReapproval>;

    /// Independent custody decision, consumed by a successful matching Root reapproval.
    #[pallet::storage]
    pub type ValCustodyReviewDecisions<T: Config> =
        StorageMap<_, Identity, H256, (u64, H256, H256, u64), OptionQuery>;
    #[pallet::storage]
    pub type ValMasterSigningDomain<T: Config> = StorageValue<_, ValMasterDomain, OptionQuery>;
    #[pallet::storage]
    pub type ValMasterEpoch<T: Config> = StorageValue<_, u64, ValueQuery>;
    /// Immutable reviewed configurations, available for recognizing earlier receipts.
    #[pallet::storage]
    pub type ValMasterDomainHistory<T: Config> = StorageMap<_, Twox64Concat, u64, ValMasterDomain>;
    /// Observed implementation and bytecode must have been authorized for this exact request.
    #[pallet::storage]
    pub type ValMasterReceiptEpoch<T: Config> =
        StorageDoubleMap<_, Identity, H256, Blake2_128Concat, (H160, H256), u64>;
    /// Finality anchor for implementation changes that preserve the Ethereum wire digest.
    #[pallet::storage]
    pub type ValMasterDomainChangedAt<T: Config> = StorageValue<_, BlockNumberFor<T>>;
    #[pallet::storage]
    pub type ValMasterRequestEpoch<T: Config> = StorageMap<_, Identity, H256, u64>;
    // Acknowledgements for the current governed operation, keyed by each exact leg.
    #[pallet::storage]
    pub type ValMasterPeerAck<T: Config> = StorageMap<_, Identity, H256, H256, OptionQuery>;
    /// The native effects of this re-opened peer leg completed before its latest rebind.
    #[pallet::storage]
    pub type ValPeerApplied<T: Config> = StorageMap<_, Identity, H256, ()>;
    #[pallet::storage]
    pub type ValPeerReboundAt<T: Config> = StorageMap<_, Identity, H256, BlockNumberFor<T>>;
    /// Previous votes remain auditable under the exact request and retired generation.
    #[pallet::storage]
    pub type ValPeerRetiredVotes<T: Config> = StorageDoubleMap<
        _,
        Identity,
        H256,
        Twox64Concat,
        u64,
        (
            RequestStatus,
            BTreeSet<SignatureParams>,
            BTreeSet<T::AccountId>,
        ),
    >;
    /// This precise legacy pair was authenticated by the mainnet cutover inventory.
    #[pallet::storage]
    pub type LegacyValRotationPair<T: Config> = StorageValue<_, (H256, H256)>;
    #[pallet::storage]
    pub type LegacyValRotationProgress<T: Config> =
        StorageMap<_, Identity, H256, (H256, EthPeersSync, Option<H256>)>;

    /// Legacy approvals and custody remain unchanged until an authenticated resolution.
    #[pallet::storage]
    pub type AwaitingReconciliation<T: Config> =
        StorageDoubleMap<_, Twox64Concat, BridgeNetworkId<T>, Identity, H256, ()>;

    /// Cutover proof that this Pending VAL transfer still held its original native reservation.
    #[pallet::storage]
    pub type ReservedValCutover<T: Config> =
        StorageDoubleMap<_, Twox64Concat, BridgeNetworkId<T>, Identity, H256, Balance>;

    /// Outgoing requests approvals.
    #[pallet::storage]
    #[pallet::getter(fn approvals)]
    pub type RequestApprovals<T: Config> = StorageDoubleMap<
        _,
        Twox64Concat,
        BridgeNetworkId<T>,
        Identity,
        H256,
        BTreeSet<SignatureParams>,
        ValueQuery,
    >;

    /// Outgoing request approval authors.
    #[pallet::storage]
    pub type RequestApprovers<T: Config> = StorageDoubleMap<
        _,
        Twox64Concat,
        BridgeNetworkId<T>,
        Identity,
        H256,
        BTreeSet<<T as frame_system::pallet::Config>::AccountId>,
        ValueQuery,
    >;

    /// Requests made by an account.
    #[pallet::storage]
    #[pallet::getter(fn account_requests)]
    pub type AccountRequests<T: Config> = StorageMap<
        _,
        Blake2_128Concat,
        <T as frame_system::pallet::Config>::AccountId,
        Vec<(BridgeNetworkId<T>, H256)>,
        ValueQuery,
    >;

    /// Registered asset kind.
    #[pallet::storage]
    #[pallet::getter(fn registered_asset)]
    pub(super) type RegisteredAsset<T: Config> =
        StorageDoubleMap<_, Twox64Concat, BridgeNetworkId<T>, Identity, T::AssetId, AssetKind>;

    /// Precision (decimals) of a registered sidechain asset. Should be the same as in the ERC-20
    /// contract.
    #[pallet::storage]
    #[pallet::getter(fn sidechain_asset_precision)]
    pub(super) type SidechainAssetPrecision<T: Config> = StorageDoubleMap<
        _,
        Twox64Concat,
        BridgeNetworkId<T>,
        Identity,
        T::AssetId,
        BalancePrecision,
        ValueQuery,
    >;

    /// Registered token `AssetId` on Thischain.
    #[pallet::storage]
    #[pallet::getter(fn registered_sidechain_asset)]
    pub(super) type RegisteredSidechainAsset<T: Config> = StorageDoubleMap<
        _,
        Twox64Concat,
        BridgeNetworkId<T>,
        Blake2_128Concat,
        EthAddress,
        T::AssetId,
    >;

    /// Registered asset address on Sidechain.
    #[pallet::storage]
    #[pallet::getter(fn registered_sidechain_token)]
    pub(super) type RegisteredSidechainToken<T: Config> = StorageDoubleMap<
        _,
        Twox64Concat,
        BridgeNetworkId<T>,
        Blake2_128Concat,
        T::AssetId,
        EthAddress,
    >;

    /// Sidechain tokens that must not be accepted again.
    #[pallet::storage]
    #[pallet::getter(fn deprecated_sidechain_token)]
    pub(super) type DeprecatedSidechainTokens<T: Config> = StorageDoubleMap<
        _,
        Twox64Concat,
        BridgeNetworkId<T>,
        Blake2_128Concat,
        EthAddress,
        bool,
        ValueQuery,
    >;

    /// One-shot marker for the legacy Ethereum XOR decommissioning migration.
    #[pallet::storage]
    pub(super) type LegacyEthereumXorDecommissioned<T: Config> = StorageValue<_, bool, ValueQuery>;

    /// Block at which the legacy Ethereum XOR decommissioning migration ran.
    #[pallet::storage]
    pub(super) type LegacyEthereumXorDecommissionedAt<T: Config> =
        StorageValue<_, frame_system::pallet_prelude::BlockNumberFor<T>>;

    /// Network peers set.
    #[pallet::storage]
    #[pallet::getter(fn peers)]
    pub type Peers<T: Config> = StorageMap<
        _,
        Twox64Concat,
        BridgeNetworkId<T>,
        BTreeSet<<T as frame_system::pallet::Config>::AccountId>,
        ValueQuery,
    >;

    /// Network pending (being added/removed) peer.
    #[pallet::storage]
    #[pallet::getter(fn pending_peer)]
    pub(super) type PendingPeer<T: Config> = StorageMap<
        _,
        Twox64Concat,
        BridgeNetworkId<T>,
        <T as frame_system::pallet::Config>::AccountId,
    >;

    /// Current native peer operation for each of the main and compatibility contracts.
    /// These two fixed slots are cleared upon completion of the rotation.
    #[pallet::storage]
    pub(super) type PendingPeerOperation<T: Config> = StorageDoubleMap<
        _,
        Twox64Concat,
        BridgeNetworkId<T>,
        Twox64Concat,
        bool,
        (H256, EthAddress, bool),
    >;

    /// Used for compatibility with XOR and VAL contracts.
    #[pallet::storage]
    pub(super) type PendingEthPeersSync<T: Config> = StorageValue<_, EthPeersSync, ValueQuery>;

    /// Peer account ID on Thischain.
    #[pallet::storage]
    #[pallet::getter(fn peer_account_id)]
    pub(super) type PeerAccountId<T: Config> = StorageDoubleMap<
        _,
        Twox64Concat,
        BridgeNetworkId<T>,
        Blake2_128Concat,
        EthAddress,
        <T as frame_system::pallet::Config>::AccountId,
        OptionQuery,
    >;

    /// Peer address on Sidechain.
    #[pallet::storage]
    #[pallet::getter(fn peer_address)]
    pub(super) type PeerAddress<T: Config> = StorageDoubleMap<
        _,
        Twox64Concat,
        BridgeNetworkId<T>,
        Blake2_128Concat,
        <T as frame_system::pallet::Config>::AccountId,
        EthAddress,
        ValueQuery,
    >;

    /// One-time mainnet binding repair and ownership of its two consumer references.
    #[pallet::storage]
    pub type RepairedPeerReferences<T: Config> = StorageDoubleMap<
        _,
        Twox64Concat,
        BridgeNetworkId<T>,
        Blake2_128Concat,
        T::AccountId,
        crate::peer_repair::Reference,
    >;

    /// Multi-signature bridge peers' account. `None` if there is no account and network with the given ID.
    #[pallet::storage]
    #[pallet::getter(fn bridge_account)]
    pub type BridgeAccount<T: Config> = StorageMap<
        _,
        Twox64Concat,
        BridgeNetworkId<T>,
        <T as frame_system::pallet::Config>::AccountId,
    >;

    /// Thischain authority account.
    #[pallet::storage]
    #[pallet::getter(fn authority_account)]
    pub(super) type AuthorityAccount<T: Config> =
        StorageValue<_, <T as frame_system::pallet::Config>::AccountId, OptionQuery>;

    /// Bridge status.
    #[pallet::storage]
    #[pallet::getter(fn bridge_contract_status)]
    pub(super) type BridgeStatuses<T: Config> =
        StorageMap<_, Twox64Concat, BridgeNetworkId<T>, BridgeStatus>;

    /// Smart-contract address on Sidechain.
    #[pallet::storage]
    #[pallet::getter(fn bridge_contract_address)]
    pub(super) type BridgeContractAddress<T: Config> =
        StorageMap<_, Twox64Concat, BridgeNetworkId<T>, EthAddress, ValueQuery>;

    /// Sora XOR master contract address.
    #[pallet::storage]
    #[pallet::getter(fn xor_master_contract_address)]
    pub(super) type XorMasterContractAddress<T: Config> = StorageValue<_, EthAddress, ValueQuery>;

    /// Sora VAL master contract address.
    #[pallet::storage]
    #[pallet::getter(fn val_master_contract_address)]
    pub(super) type ValMasterContractAddress<T: Config> = StorageValue<_, EthAddress, ValueQuery>;

    /// Next Network ID counter.
    #[pallet::storage]
    #[pallet::getter(fn next_network_id)]
    pub(super) type NextNetworkId<T: Config> = StorageValue<_, BridgeNetworkId<T>, ValueQuery>;

    /// Requests migrating from version '0.1.0' to '0.2.0'. These requests should be removed from
    /// `RequestsQueue` before migration procedure started.
    #[pallet::storage]
    pub(super) type MigratingRequests<T: Config> = StorageValue<_, Vec<H256>, ValueQuery>;

    #[pallet::storage]
    #[pallet::getter(fn bridge_signature_version)]
    pub(super) type BridgeSignatureVersions<T: Config> = StorageMap<
        _,
        Twox64Concat,
        BridgeNetworkId<T>,
        BridgeSignatureVersion,
        ValueQuery,
        DefaultForBridgeSignatureVersion,
    >;

    #[pallet::type_value]
    pub fn DefaultForBridgeSignatureVersion() -> BridgeSignatureVersion {
        BridgeSignatureVersion::V3
    }

    /// The single root-authorized destination and request hash for this migration.
    #[pallet::storage]
    pub(super) type PendingMigrationTarget<T: Config> =
        StorageMap<_, Twox64Concat, BridgeNetworkId<T>, (H256, EthAddress)>;

    #[pallet::storage]
    #[pallet::getter(fn pending_bridge_signature_version)]
    pub(super) type PendingBridgeSignatureVersions<T: Config> =
        StorageMap<_, Twox64Concat, BridgeNetworkId<T>, BridgeSignatureVersion>;

    #[pallet::genesis_config]
    pub struct GenesisConfig<T: Config> {
        pub authority_account: Option<<T as frame_system::pallet::Config>::AccountId>,
        pub xor_master_contract_address: EthAddress,
        pub val_master_contract_address: EthAddress,
        pub networks: Vec<NetworkConfig<T>>,
    }

    impl<T: Config> Default for GenesisConfig<T> {
        fn default() -> Self {
            #[cfg(feature = "std")]
            let authority_account = Some(
                <T as frame_system::Config>::AccountId::decode(
                    &mut sp_runtime::traits::TrailingZeroInput::zeroes(),
                )
                .expect("trailing zero input should decode a test authority account"),
            );
            #[cfg(not(feature = "std"))]
            let authority_account = Default::default();

            Self {
                authority_account,
                xor_master_contract_address: Default::default(),
                val_master_contract_address: Default::default(),
                networks: Default::default(),
            }
        }
    }

    #[pallet::genesis_build]
    impl<T: Config> BuildGenesisConfig for GenesisConfig<T> {
        fn build(&self) {
            AuthorityAccount::<T>::put(
                self.authority_account
                    .as_ref()
                    .expect("EthBridge genesis authority account is not configured"),
            );
            XorMasterContractAddress::<T>::put(&self.xor_master_contract_address);
            ValMasterContractAddress::<T>::put(&self.val_master_contract_address);
            for network in &self.networks {
                assert!(
                    network.initial_peers.len() <= MAX_PEERS,
                    "EthBridge genesis network exceeds the maximum peer count"
                );
                let net_id = NextNetworkId::<T>::get();
                let peers_account_id = &network.bridge_account_id;
                frame_system::Pallet::<T>::inc_consumers(&peers_account_id).unwrap_or_else(|_| {
                    panic!(
                        "EthBridge genesis failed to increase consumers for bridge account {:?}",
                        peers_account_id
                    )
                });
                BridgeContractAddress::<T>::insert(net_id, network.bridge_contract_address);
                BridgeAccount::<T>::insert(net_id, peers_account_id.clone());
                BridgeStatuses::<T>::insert(net_id, BridgeStatus::Initialized);
                Peers::<T>::insert(net_id, network.initial_peers.clone());
                for asset_config in &network.assets {
                    let kind = asset_config.kind();
                    let asset_id = asset_config.asset_id();
                    if let AssetConfig::Sidechain {
                        sidechain_id,
                        precision,
                        ..
                    } = &asset_config
                    {
                        let token_address = EthAddress::from(sidechain_id.0);
                        RegisteredSidechainAsset::<T>::insert(net_id, token_address, *asset_id);
                        RegisteredSidechainToken::<T>::insert(net_id, asset_id, token_address);
                        SidechainAssetPrecision::<T>::insert(net_id, asset_id, precision);
                    }
                    RegisteredAsset::<T>::insert(net_id, asset_id, kind);
                }
                // TODO: consider to change to Limited.
                let scope = Scope::Unlimited;
                let permission_ids = [MINT, BURN];
                for permission_id in &permission_ids {
                    permissions::Pallet::<T>::assign_permission(
                        peers_account_id.clone(),
                        &peers_account_id,
                        *permission_id,
                        scope,
                    )
                    .unwrap_or_else(|error| {
                        panic!(
                            "EthBridge genesis failed to assign permission {:?} to {:?}: {:?}",
                            permission_id, peers_account_id, error
                        )
                    });
                }
                for (asset_id, balance) in &network.reserves {
                    assets::Pallet::<T>::mint_to(
                        asset_id,
                        &peers_account_id,
                        &peers_account_id,
                        *balance,
                    )
                    .unwrap_or_else(|error| {
                        panic!(
                            "EthBridge genesis failed to mint reserve {:?} for asset {:?}: {:?}",
                            balance, asset_id, error
                        )
                    });
                }
                NextNetworkId::<T>::set(net_id + T::NetworkId::one());
            }
        }
    }
}

impl<T: Config> Pallet<T> {
    pub fn peer_protocol_network(call: &Call<T>) -> Option<T::NetworkId> {
        match call {
            Call::approve_request { network_id, .. }
            | Call::finalize_incoming_request { network_id, .. }
            | Call::abort_request { network_id, .. }
            | Call::cancel_pending_multisig { network_id, .. } => Some(*network_id),
            Call::register_incoming_request { incoming_request } => {
                Some(incoming_request.network_id())
            }
            Call::import_incoming_request {
                load_incoming_request,
                ..
            } => Some(load_incoming_request.network_id()),
            _ => None,
        }
    }

    /// Validate an authenticated peer protocol call without changing storage.
    /// Arbitrary bridge/user/admin calls return false and remain fee-paying.
    /// Protocol calls from accounts that can never make them (non-peers, or
    /// anyone but the bridge account for its calls) and finalizations that
    /// cannot reach quorum are rejected instead. Dispatch would fail them after
    /// a declaration that, for an absent approval request, covers a message of
    /// twice the operational block length.
    pub fn validate_peer_protocol_call(
        account: &T::AccountId,
        call: &Call<T>,
    ) -> Result<bool, DispatchError> {
        if let Call::finalize_approved_request { network_id, hash } = call {
            // Public by design, so it remains fee-paying. A recorded current-peer
            // quorum is only a cheap necessary condition: retained signatures may
            // belong to an earlier contract or signature domain. Admission and
            // fee withdrawal must require the same live-domain quorum as dispatch.
            let request = Self::finalizable_outgoing_request(*network_id, *hash)?;
            let recorded = RequestApprovers::<T>::get(network_id, hash);
            ensure!(
                Self::has_current_approval_quorum(*network_id, &request, &recorded)?,
                Error::<T>::InsufficientCurrentApprovals
            );
            let encoded = request.to_eth_abi(*hash)?;
            let (_, approvers, _) =
                Self::current_request_approvals(*network_id, *hash, encoded.as_raw())?;
            ensure!(
                Self::has_current_approval_quorum(*network_id, &request, &approvers)?,
                Error::<T>::InsufficientCurrentApprovals
            );
            return Ok(false);
        }
        let Some(network) = Self::peer_protocol_network(call) else {
            return Ok(false);
        };
        if let Call::cancel_pending_multisig {
            call_hash,
            timepoint,
            ..
        } = call
        {
            let peers = Peers::<T>::get(network);
            ensure!(peers.contains(account), Error::<T>::Forbidden);
            let id = BridgeAccount::<T>::get(network).ok_or(Error::<T>::UnknownNetwork)?;
            bridge_multisig::Pallet::<T>::validate_cancellation(
                account,
                &id,
                *timepoint,
                call_hash,
                |peer| peers.contains(peer),
            )?;
            return Ok(true);
        }
        if let Call::approve_request {
            ocw_public,
            hash,
            signature_params,
            ..
        } = call
        {
            ensure!(
                Peers::<T>::get(network).contains(account),
                Error::<T>::Forbidden
            );
            Self::validate_outgoing_approval(ocw_public, hash, signature_params, account, network)?;
            return Ok(true);
        }
        // Only the bridge multisig account can make the remaining calls.
        ensure!(
            BridgeAccount::<T>::get(network).as_ref() == Some(account),
            Error::<T>::Forbidden
        );
        ensure!(
            BridgeStatuses::<T>::contains_key(network),
            Error::<T>::UnknownNetwork
        );
        match call {
            Call::register_incoming_request { incoming_request } => {
                ensure!(
                    !matches!(incoming_request, IncomingRequest::DepositLog(..)),
                    Error::<T>::IncomingRequestHashMismatch
                );
                Self::validate_fresh_incoming(incoming_request, network)?
            }
            Call::import_incoming_request {
                load_incoming_request,
                incoming_request_result,
            } => {
                Self::validate_deposit_import(load_incoming_request, incoming_request_result)?;
                load_incoming_request.validate()?;
                let hash = load_incoming_request.hash();
                let retained = Self::retained_recovery_load(load_incoming_request)?;
                ensure!(
                    retained
                        || Self::unconsumed_public_transaction_load(network, hash)
                        || !Requests::<T>::contains_key(network, hash),
                    Error::<T>::DuplicatedRequest
                );
                ensure!(
                    !LoadToIncomingRequestHash::<T>::contains_key(network, hash),
                    Error::<T>::RequestIsAlreadyRegistered
                );
                ensure!(
                    RequestsQueue::<T>::get(network).len() < T::MaxRequestsPerQueue::get() as usize,
                    Error::<T>::RequestsQueueFull
                );
                if let Ok(incoming) = incoming_request_result {
                    ensure!(incoming.network_id() == network, Error::<T>::UnknownNetwork);
                    let replay_key = incoming.replay_key();
                    ensure!(replay_key == hash, Error::<T>::IncomingRequestHashMismatch);
                    Self::validate_fresh_incoming_with_key(incoming, network, replay_key)?;
                }
            }
            Call::finalize_incoming_request { hash, .. } => {
                let request =
                    Requests::<T>::get(network, hash).ok_or(Error::<T>::UnknownRequest)?;
                ensure!(request.network_id() == network, Error::<T>::UnknownNetwork);
                let (incoming, _) = request
                    .as_incoming()
                    .ok_or(Error::<T>::ExpectedIncomingRequest)?;
                ensure!(
                    RequestStatuses::<T>::get(network, hash) == Some(RequestStatus::Pending),
                    Error::<T>::ExpectedPendingRequest
                );
                crate::recovery::ensure_incoming_active::<T>(incoming)?;
                incoming.ensure_control_binding()?;
                incoming.validate()?;
            }
            Call::abort_request { hash, .. } => {
                let request =
                    Requests::<T>::get(network, hash).ok_or(Error::<T>::UnknownRequest)?;
                ensure!(request.network_id() == network, Error::<T>::UnknownNetwork);
                crate::recovery::ensure_request_active::<T>(&request)?;
                Self::ensure_outgoing_refund_unsigned(&request, network, *hash)?;
                ensure!(
                    Requests::<T>::contains_key(network, hash),
                    Error::<T>::UnknownRequest
                );
                ensure!(
                    RequestStatuses::<T>::get(network, hash) == Some(RequestStatus::Pending),
                    Error::<T>::ExpectedPendingRequest
                );
            }
            _ => unreachable!("protocol calls classified above"),
        }
        Ok(true)
    }

    fn control_acknowledgement_weight() -> Weight {
        if crate::recovery::recovery_in_progress() {
            // The halted recovery wrapper permits authenticated transfers only.
            return Weight::zero();
        }
        // Admission and dispatch check the bound load, outgoing status and active
        // generation. Settlement reads both operation slots and the reciprocal
        // acknowledgement, then updates the pending peer and synchronization slots.
        // Raw replay links and both external-transaction quarantine markers are
        // checked during admission, registration and finalization. Allow up to
        // sixteen resolutions across repeated protocol checks and dispatch, each
        // with five additional reads to identify a failed first deposit. These
        // resolutions read the same five keys for a given external transaction.
        T::DbWeight::get()
            .reads_writes(176, 5)
            .saturating_add(Weight::from_parts(0, 101 * 4096))
    }

    fn validate_fresh_incoming(
        incoming: &IncomingRequest<T>,
        network: T::NetworkId,
    ) -> DispatchResult {
        Self::validate_fresh_incoming_with_key(incoming, network, incoming.replay_key())
    }

    fn validate_fresh_incoming_with_key(
        incoming: &IncomingRequest<T>,
        network: T::NetworkId,
        replay_key: H256,
    ) -> DispatchResult {
        // Admission is read-only. Reuse the resolved identity for quarantine,
        // deposit slot ownership and the existing-incoming check.
        crate::recovery::ensure_incoming_active_with_key::<T>(incoming, || replay_key)?;
        Self::ensure_registration_replay_slot(incoming, replay_key)?;
        ensure!(
            crate::recovery::inbound_allowed::<T>(),
            Error::<T>::RecoveryHalted
        );
        ensure!(
            !LoadToIncomingRequestHash::<T>::contains_key(network, replay_key),
            Error::<T>::RequestIsAlreadyRegistered
        );
        let hash = OffchainRequest::incoming(incoming.clone()).hash();
        ensure!(
            !Requests::<T>::contains_key(network, hash),
            Error::<T>::RequestIsAlreadyRegistered
        );
        // A failed preparation already consumed this attempt; retry requires a distinct authenticated request.
        ensure!(
            !RequestStatuses::<T>::contains_key(network, hash),
            Error::<T>::RequestIsAlreadyRegistered
        );
        ensure!(
            RequestsQueue::<T>::get(network).len() < T::MaxRequestsPerQueue::get() as usize,
            Error::<T>::RequestsQueueFull
        );
        incoming.ensure_control_binding()?;
        incoming.validate()
    }

    pub fn validate_outgoing_approval(
        public: &ecdsa::Public,
        hash: &H256,
        signature: &SignatureParams,
        author: &T::AccountId,
        network: T::NetworkId,
    ) -> DispatchResult {
        Self::ensure_peer(author, network)?;
        let (request, status) = Self::new_outgoing_approval_target(network, *hash)?;
        let encoded = request.to_eth_abi(*hash)?;
        let prepared = Self::committed_approval_message(network, *hash, encoded.as_raw())?;
        ensure!(
            Self::verify_prepared_approval(&prepared, signature, public, author),
            Error::<T>::InvalidSignature
        );
        let (approvals, approvers, _) =
            Self::current_request_approvals(network, *hash, encoded.as_raw())?;
        if approvers.contains(author) {
            ensure!(
                status == RequestStatus::Pending
                    && Self::has_current_approval_quorum(network, &request, &approvers)?,
                Error::<T>::DuplicateApproval
            );
        } else {
            ensure!(
                approvals.len() < MAX_PEERS && approvers.len() < MAX_PEERS,
                Error::<T>::TooManyApprovals
            );
        }
        Ok(())
    }

    /// Charge for the registration-time commitment, including the V3 ABI heads
    /// and bounded asset metadata. Variable token lists and strings are extra.
    pub fn signing_commitment_weight(variable_bytes: u64) -> Weight {
        Self::approval_message_weight(1024u64.saturating_add(variable_bytes))
            .saturating_add(T::DbWeight::get().reads_writes(40, 3))
            .saturating_add(Weight::from_parts(0, 40 * 4096))
    }

    fn registration_digest(
        request: &OutgoingRequest<T>,
        hash: H256,
        resubmission: bool,
    ) -> Result<[u8; 32], DispatchError> {
        request.ensure_signing_domain()?;
        if request.requires_val_master_domain() {
            request.ensure_val_master_actors()?;
        }
        if request.network_id() == T::GetEthNetworkId::get() {
            if let Some((account, address, added, _)) = request.peer_change() {
                Self::ensure_val_rotation_mapping(request.network_id(), account, address, !added)?;
            }
        }
        let encoded = request.to_eth_abi_for_registration(hash)?;
        let digest = common::eth::prepare_message(encoded.as_raw()).serialize();
        if resubmission {
            let network = request.network_id();
            if request.requires_val_master_domain() {
                Self::ensure_val_master_epoch(hash)?;
            }
            match OutgoingSigningDigests::<T>::get(network, hash) {
                Some(original) => ensure!(original == digest, Error::<T>::InvalidSignature),
                None => ensure!(
                    !matches!(
                        Requests::<T>::get(network, hash),
                        Some(OffchainRequest::Outgoing(..))
                    ),
                    Error::<T>::RequestIsNotReady
                ),
            }
        }
        Ok(digest)
    }

    /// Registers the given off-chain request.
    ///
    /// Conditions for registering:
    /// 1. Network ID should be valid.
    /// 2. If the bridge is migrating and request is outgoing, it should be allowed during migration.
    /// 3. Request status should be empty or `Failed` (for resubmission).
    /// 4. There is no registered request with the same hash.
    /// 5. The request's `validate` and `prepare` should pass.
    fn add_request(request: &OffchainRequest<T>) -> Result<(), DispatchError> {
        crate::recovery::ensure_request_active::<T>(request)?;
        ensure!(
            !crate::recovery::recovery_in_progress()
                || (request.as_outgoing().is_none() && crate::recovery::inbound_allowed::<T>()),
            Error::<T>::RecoveryHalted
        );
        let net_id = request.network_id();
        crate::recovery::ensure_outgoing_active::<T>(net_id, request.hash())?;
        let bridge_status = BridgeStatuses::<T>::get(net_id).ok_or(Error::<T>::UnknownNetwork)?;
        if request.is_incoming() {
            Self::register_incoming_request_inner(request, net_id)?;
            return Ok(());
        }
        if let Some((outgoing_req, _)) = request.as_outgoing() {
            ensure!(
                bridge_status != BridgeStatus::Migrating
                    || outgoing_req.is_allowed_during_migration(),
                Error::<T>::ContractIsInMigrationStage
            );
            if let OutgoingRequest::AddAsset(add_asset_request) = outgoing_req {
                ensure!(
                    !Self::is_add_asset_request_pending(net_id, add_asset_request.asset_id),
                    Error::<T>::TokenIsAlreadyAdded
                );
            } else if let OutgoingRequest::AddToken(add_token_request) = outgoing_req {
                ensure!(
                    !Self::is_add_token_request_pending(net_id, add_token_request.token_address),
                    Error::<T>::SidechainAssetIsAlreadyRegistered
                );
            }
        }
        let hash = request.hash();
        let previous = Requests::<T>::get(net_id, hash);
        if matches!(request, OffchainRequest::LoadIncoming(_))
            && !crate::recovery::maintenance_inbound_active::<T>()
        {
            ensure!(
                !Self::has_pre_index_incoming(net_id, hash)
                    && (previous.is_some()
                        || (!Requests::<T>::contains_key(net_id, hash)
                            && !RequestStatuses::<T>::contains_key(net_id, hash))),
                Error::<T>::RequestIsAlreadyRegistered
            );
        }
        let can_resubmit = matches!(
            RequestStatuses::<T>::get(net_id, hash),
            Some(RequestStatus::Failed(_))
        );
        let deposit_load = matches!(
            request,
            OffchainRequest::LoadIncoming(
                LoadIncomingRequest::DepositLog(..) | LoadIncomingRequest::LegacyDepositLog(..)
            )
        );
        let governed_hint = matches!(
            request,
            OffchainRequest::LoadIncoming(LoadIncomingRequest::GovernedPeerChange(..))
        );
        // A public caller can supply an arbitrary raw hash, including a governed
        // leg's derived key. Only an unconsumed, unsigned native hint may yield.
        let displaced_author = match previous.as_ref() {
            Some(
                old @ OffchainRequest::LoadIncoming(
                    LoadIncomingRequest::Transaction(_) | LoadIncomingRequest::PeerChange(..),
                ),
            ) if (governed_hint || deposit_load)
                && Self::unconsumed_public_transaction_load(net_id, hash) =>
            {
                Some(crate::recovery::incoming_index_author::<T>(old)?)
            }
            Some(OffchainRequest::LoadIncoming(LoadIncomingRequest::GovernedPeerChange(..)))
                if !governed_hint && !deposit_load =>
            {
                return Err(Error::<T>::DuplicatedRequest.into());
            }
            _ => None,
        };
        ensure!(
            previous.is_none() || can_resubmit || displaced_author.is_some(),
            Error::<T>::DuplicatedRequest
        );
        if matches!(request, OffchainRequest::LoadIncoming(_)) {
            ensure!(
                !LoadToIncomingRequestHash::<T>::contains_key(net_id, hash),
                Error::<T>::RequestIsAlreadyRegistered
            );
            // Do not let a fresh public hint erase a historical failed canonical
            // import whose Sidechain timepoint predates explicit tombstones.
            if matches!(
                request,
                OffchainRequest::LoadIncoming(
                    LoadIncomingRequest::Transaction(_)
                        | LoadIncomingRequest::PeerChange(_, _)
                        | LoadIncomingRequest::GovernedPeerChange(..)
                )
            ) && matches!(
                RequestStatuses::<T>::get(net_id, hash),
                Some(RequestStatus::Failed(_))
            ) {
                ensure!(
                    Self::unconsumed_public_transaction_load(net_id, hash),
                    Error::<T>::RequestIsAlreadyRegistered
                );
            }
        }
        let queue_len = RequestsQueue::<T>::get(net_id).len();
        ensure!(
            queue_len < T::MaxRequestsPerQueue::get() as usize,
            Error::<T>::RequestsQueueFull
        );
        let index_author = crate::recovery::incoming_index_author::<T>(request)?;
        request.validate()?;
        let digest = request
            .as_outgoing()
            .map(|(outgoing, _)| Self::registration_digest(outgoing, hash, can_resubmit))
            .transpose()?;
        request.prepare()?;
        if let Some(digest) = digest {
            if request
                .as_outgoing()
                .is_some_and(|(outgoing, _)| outgoing.requires_val_master_domain())
            {
                Self::commit_val_master_epoch(hash)?;
            }
            OutgoingSigningDigests::<T>::insert(net_id, hash, digest);
        }
        if let Some(previous_author) = displaced_author {
            Self::remove_request_from_queue(net_id, &hash);
            if previous_author != index_author {
                AccountRequests::<T>::mutate(previous_author, |rows| {
                    rows.retain(|row| *row != (net_id, hash))
                });
            }
        }
        Self::clear_request_signatures(net_id, &hash);
        Self::record_account_request(&index_author, net_id, hash);
        Requests::<T>::insert(net_id, &hash, request);
        RequestsQueue::<T>::mutate(net_id, |queue| queue.push(hash));
        RequestStatuses::<T>::insert(net_id, &hash, RequestStatus::Pending);
        let block_number = frame_system::Pallet::<T>::current_block_number();
        RequestSubmissionHeight::<T>::insert(net_id, &hash, block_number);
        Self::deposit_event(Event::RequestRegistered(hash));
        Ok(())
    }

    /// Prepares and validates the request, then adds it to the queue and maps it with the
    /// corresponding load request and removes the load request from the queue.
    fn register_incoming_request_inner(
        incoming_request: &OffchainRequest<T>,
        network_id: T::NetworkId,
    ) -> Result<H256, DispatchError> {
        ensure!(
            incoming_request.network_id() == network_id,
            Error::<T>::UnknownNetwork
        );
        crate::recovery::ensure_request_active::<T>(incoming_request)?;
        ensure!(
            crate::recovery::inbound_allowed::<T>(),
            Error::<T>::RecoveryHalted
        );
        let incoming = incoming_request
            .as_incoming()
            .ok_or(Error::<T>::ExpectedIncomingRequest)?
            .0;
        let replay_key = incoming.replay_key();
        Self::ensure_registration_replay_slot(incoming, replay_key)?;
        incoming.ensure_control_binding()?;
        let incoming_request_hash = incoming_request.hash();
        let request_author = crate::recovery::incoming_index_author::<T>(incoming_request)?;
        ensure!(
            !LoadToIncomingRequestHash::<T>::contains_key(network_id, replay_key),
            Error::<T>::RequestIsAlreadyRegistered
        );
        ensure!(
            !Requests::<T>::contains_key(network_id, incoming_request_hash),
            Error::<T>::RequestIsAlreadyRegistered
        );
        let queue_len = RequestsQueue::<T>::get(network_id).len();
        ensure!(
            queue_len < T::MaxRequestsPerQueue::get() as usize,
            Error::<T>::RequestsQueueFull
        );
        if let Err(e) = incoming_request
            .validate()
            .and_then(|_| incoming_request.prepare())
        {
            RequestStatuses::<T>::insert(
                network_id,
                incoming_request_hash,
                RequestStatus::Failed(e),
            );
            // Failed authenticated attempts consume the canonical external
            // transaction as well, regardless of author/timepoint encoding.
            LoadToIncomingRequestHash::<T>::insert(network_id, replay_key, incoming_request_hash);
            if let Some(load @ OffchainRequest::LoadIncoming(_)) =
                Requests::<T>::get(network_id, replay_key)
            {
                if RequestStatuses::<T>::get(network_id, replay_key) == Some(RequestStatus::Pending)
                {
                    Self::inner_abort_request(&load, replay_key, e, network_id)?;
                }
            }
            warn!("{:?}", e);
            Self::deposit_event(Event::RegisterRequestFailed(incoming_request_hash, e));
            return Ok(incoming_request_hash);
        }
        Requests::<T>::insert(network_id, &incoming_request_hash, incoming_request);
        RequestsQueue::<T>::mutate(network_id, |queue| queue.push(incoming_request_hash));
        RequestStatuses::<T>::insert(network_id, incoming_request_hash, RequestStatus::Pending);
        Self::record_account_request(&request_author, network_id, incoming_request_hash);
        Self::remove_request_from_queue(network_id, &replay_key);
        RequestStatuses::<T>::insert(network_id, replay_key, RequestStatus::Done);
        LoadToIncomingRequestHash::<T>::insert(network_id, replay_key, incoming_request_hash);
        Ok(incoming_request_hash)
    }

    pub(crate) fn record_account_request(
        author: &<T as frame_system::Config>::AccountId,
        network_id: T::NetworkId,
        request_hash: H256,
    ) {
        let max_requests = T::MaxRequestsPerAccount::get() as usize;
        AccountRequests::<T>::mutate(author, |requests| {
            if max_requests == 0 {
                requests.clear();
                return;
            }
            requests.retain(|(stored_network_id, stored_hash)| {
                *stored_network_id != network_id || *stored_hash != request_hash
            });
            let remove_count = requests
                .len()
                .saturating_add(1)
                .saturating_sub(max_requests);
            if remove_count != 0 {
                requests.drain(..remove_count);
            }
            requests.push((network_id, request_hash));
        });
    }

    /// At first, `finalize` is called on the request, if it fails, the `cancel` function
    /// gets called. Request status changes depending on the result (`Done` or `Failed`), and
    /// finally the request gets removed from the queue.
    fn finalize_incoming_request_inner(
        request: &IncomingRequest<T>,
        hash: H256,
        network_id: T::NetworkId,
    ) -> DispatchResult {
        ensure!(
            request.network_id() == network_id,
            Error::<T>::UnknownNetwork
        );
        crate::recovery::ensure_incoming_active::<T>(request)?;
        ensure!(
            crate::recovery::inbound_allowed::<T>(),
            Error::<T>::RecoveryHalted
        );
        ensure!(
            RequestStatuses::<T>::get(network_id, hash).ok_or(Error::<T>::UnknownRequest)?
                == RequestStatus::Pending,
            Error::<T>::ExpectedPendingRequest
        );
        // A policy/resolver failure is not a failed external transfer. Reject it
        // before finalize's ordinary cancellation fallback can alter reserves,
        // request statuses or queue/replay bookkeeping.
        if let Some(transfer) = request.as_transfer() {
            crate::recovery::ordinary_account::<T>(&transfer.to)?;
        }
        request.ensure_control_binding()?;
        let error_opt = request.finalize().err();
        if let Some(e) = error_opt {
            // Recovery's outer transaction owns rollback. The ordinary cancellation
            // path would relock/refund while outbound activity is deliberately halted.
            // Propagate the failure instead of invoking cancellation (which may panic).
            if crate::recovery::maintenance_inbound_active::<T>() {
                return Err(e);
            }
            error!("Incoming request failed {:?} {:?}", hash, e);
            Self::deposit_event(Event::IncomingRequestFinalizationFailed(hash));
            RequestStatuses::<T>::insert(network_id, hash, RequestStatus::Failed(e));
            cancel!(request, hash, network_id, e);
        } else {
            warn!("Incoming request finalized {:?}", hash);
            RequestStatuses::<T>::insert(network_id, hash, RequestStatus::Done);
            Self::deposit_event(Event::IncomingRequestFinalized(hash));
        }
        Self::remove_request_from_queue(network_id, &hash);
        Ok(())
    }

    /// Finds and removes request from `RequestsQueue` by its hash and network id.
    fn remove_request_from_queue(network_id: T::NetworkId, hash: &H256) {
        let was_queued = RequestsQueue::<T>::get(network_id)
            .iter()
            .any(|queued_hash| queued_hash == hash);
        if !was_queued {
            return;
        }
        RequestsQueue::<T>::mutate(network_id, |queue| {
            queue.retain(|queued_hash| queued_hash != hash);
        });
    }

    #[inline]
    pub(crate) fn clear_request_signatures(network_id: T::NetworkId, hash: &H256) {
        if bridge_types::recovery::hashi_quarantined(network_id, *hash) {
            return;
        }
        RequestApprovals::<T>::remove(network_id, hash);
        RequestApprovers::<T>::remove(network_id, hash);
    }

    pub fn is_deprecated_sidechain_token(
        network_id: T::NetworkId,
        token_address: &EthAddress,
    ) -> bool {
        DeprecatedSidechainTokens::<T>::get(network_id, token_address)
            || (network_id == T::GetEthNetworkId::get()
                && *token_address == LEGACY_ETHEREUM_XOR_TOKEN_ADDRESS)
    }

    pub fn is_legacy_ethereum_xor_asset(asset_id: &AssetIdOf<T>) -> bool {
        *asset_id == common::XOR.into()
    }

    pub fn is_ethereum_xor_thischain_registration(
        network_id: T::NetworkId,
        asset_id: &AssetIdOf<T>,
    ) -> bool {
        network_id == T::GetEthNetworkId::get()
            && Self::is_legacy_ethereum_xor_asset(asset_id)
            && crate::migration::is_legacy_ethereum_xor_decommissioned::<T>()
            && matches!(
                RegisteredAsset::<T>::get(network_id, asset_id),
                Some(AssetKind::Thischain)
            )
            && !RegisteredSidechainToken::<T>::contains_key(network_id, asset_id)
    }

    pub fn bridge_denomination_factor(
        network_id: T::NetworkId,
        asset_id: &AssetIdOf<T>,
    ) -> Balance {
        if Self::is_ethereum_xor_thischain_registration(network_id, asset_id) {
            Balance::one()
        } else {
            T::Denominator::current_factor(asset_id)
        }
    }

    pub fn is_decommissioned_legacy_ethereum_xor_asset(
        network_id: T::NetworkId,
        asset_id: &AssetIdOf<T>,
    ) -> bool {
        network_id == T::GetEthNetworkId::get()
            && LegacyEthereumXorDecommissioned::<T>::get()
            && Self::is_legacy_ethereum_xor_asset(asset_id)
            && !Self::is_ethereum_xor_thischain_registration(network_id, asset_id)
    }

    pub fn is_decommissioned_legacy_ethereum_xor_outgoing_transfer_request(
        network_id: T::NetworkId,
        request_hash: &H256,
    ) -> bool {
        let Some(decommissioned_at) = LegacyEthereumXorDecommissionedAt::<T>::get() else {
            return network_id == T::GetEthNetworkId::get()
                && LegacyEthereumXorDecommissioned::<T>::get()
                && matches!(
                    Requests::<T>::get(network_id, request_hash),
                    Some(OffchainRequest::Outgoing(OutgoingRequest::Transfer(request), _))
                        if Self::is_legacy_ethereum_xor_asset(&request.asset_id)
                );
        };

        network_id == T::GetEthNetworkId::get()
            && LegacyEthereumXorDecommissioned::<T>::get()
            && RequestSubmissionHeight::<T>::get(network_id, request_hash) < decommissioned_at
            && matches!(
                Requests::<T>::get(network_id, request_hash),
                Some(OffchainRequest::Outgoing(OutgoingRequest::Transfer(request), _))
                    if Self::is_legacy_ethereum_xor_asset(&request.asset_id)
            )
    }

    pub fn is_legacy_ethereum_xor_mapping(
        network_id: T::NetworkId,
        asset_id: &AssetIdOf<T>,
    ) -> bool {
        if network_id != T::GetEthNetworkId::get() || !Self::is_legacy_ethereum_xor_asset(asset_id)
        {
            return false;
        }
        Self::is_deprecated_sidechain_token_mapping(network_id, asset_id)
    }

    pub fn is_deprecated_sidechain_token_mapping(
        network_id: T::NetworkId,
        asset_id: &AssetIdOf<T>,
    ) -> bool {
        RegisteredSidechainToken::<T>::get(network_id, asset_id)
            .map(|token| Self::is_deprecated_sidechain_token(network_id, &token))
            .unwrap_or(false)
    }

    /// Registers new sidechain asset and grants mint permission to the bridge account.
    fn register_sidechain_asset(
        token_address: EthAddress,
        precision: BalancePrecision,
        symbol: AssetSymbol,
        name: AssetName,
        network_id: T::NetworkId,
    ) -> Result<T::AssetId, DispatchError> {
        ensure!(
            !Self::is_deprecated_sidechain_token(network_id, &token_address),
            Error::<T>::DeprecatedLegacyXor
        );
        ensure!(
            RegisteredSidechainAsset::<T>::get(network_id, &token_address).is_none(),
            Error::<T>::TokenIsAlreadyAdded
        );
        ensure!(
            precision <= DEFAULT_BALANCE_PRECISION,
            Error::<T>::UnsupportedAssetPrecision
        );
        let bridge_account = Self::bridge_account(network_id).ok_or(Error::<T>::UnknownNetwork)?;
        let asset_id = assets::Pallet::<T>::register_from(
            &bridge_account,
            symbol,
            name,
            DEFAULT_BALANCE_PRECISION,
            Balance::from(0u32),
            true,
            common::AssetType::Regular,
            None,
            None,
        )?;
        RegisteredAsset::<T>::insert(network_id, &asset_id, AssetKind::Sidechain);
        RegisteredSidechainAsset::<T>::insert(network_id, &token_address, asset_id);
        RegisteredSidechainToken::<T>::insert(network_id, &asset_id, token_address);
        SidechainAssetPrecision::<T>::insert(network_id, &asset_id, precision);
        let scope = Scope::Limited(common::hash(&asset_id));
        let permission_ids = [MINT, BURN];
        for permission_id in &permission_ids {
            let permission_owner = permissions::Owners::<T>::get(permission_id, &scope)
                .pop()
                .unwrap_or_else(|| bridge_account.clone());
            permissions::Pallet::<T>::grant_permission_with_scope(
                permission_owner,
                bridge_account.clone(),
                *permission_id,
                scope,
            )?;
        }

        Ok(asset_id)
    }

    fn inner_abort_request(
        request: &OffchainRequest<T>,
        hash: H256,
        error: DispatchError,
        network_id: T::NetworkId,
    ) -> Result<(), DispatchError> {
        ensure!(
            request.network_id() == network_id,
            Error::<T>::UnknownNetwork
        );
        crate::recovery::ensure_request_active::<T>(request)?;
        ensure!(
            !crate::recovery::recovery_in_progress()
                || (request.as_outgoing().is_none() && crate::recovery::inbound_allowed::<T>()),
            Error::<T>::RecoveryHalted
        );
        Self::ensure_outgoing_refund_unsigned(request, network_id, hash)?;
        ensure!(
            RequestStatuses::<T>::get(network_id, hash).ok_or(Error::<T>::UnknownRequest)?
                == RequestStatus::Pending,
            Error::<T>::ExpectedPendingRequest
        );
        crate::recovery::ensure_outgoing_active::<T>(network_id, hash)?;
        cancel!(request, hash, network_id, error);
        Self::remove_request_from_queue(network_id, &hash);
        Self::deposit_event(Event::RequestAborted(hash));
        Ok(())
    }

    /// Old runtimes consumed the raw transaction for a single leg. An existing
    /// incoming row identifies that leg even if the retained public load was
    /// for a different action in the same Ethereum transaction.
    fn consumed_raw_peer_leg(
        network: T::NetworkId,
        tx: H256,
        kind: IncomingTransactionRequestKind,
    ) -> bool {
        let Ok(registered) = LoadToIncomingRequestHash::<T>::try_get(network, tx) else {
            // Older failed canonical imports may have only a retained Sidechain
            // load. A failed public Thischain hint never authenticated this leg.
            return matches!(
                RequestStatuses::<T>::get(network, tx),
                Some(RequestStatus::Failed(_))
            ) && matches!(Requests::<T>::get(network, tx), Some(OffchainRequest::LoadIncoming(
                    LoadIncomingRequest::PeerChange(load, _) | LoadIncomingRequest::Transaction(load)))
                    if load.network_id == network && load.hash == tx && load.kind == kind
                       && matches!(load.timepoint.height, bridge_multisig::MultiChainHeight::Sidechain(_)));
        };
        if let Some(OffchainRequest::Incoming(incoming, stored)) =
            Requests::<T>::get(network, registered)
        {
            return stored != registered
                || incoming.network_id() != network
                || incoming.hash() != tx
                || incoming.peer_change_kind() == Some(kind);
        }
        // Failed preparation can leave a replay link without an incoming row.
        // Attribute it by the retained load; an unidentifiable link stays closed.
        match Requests::<T>::get(network, tx) {
            Some(OffchainRequest::LoadIncoming(
                LoadIncomingRequest::PeerChange(load, _) | LoadIncomingRequest::Transaction(load),
            )) if load.network_id == network && load.hash == tx => load.kind == kind,
            Some(OffchainRequest::LoadIncoming(LoadIncomingRequest::DepositLog(
                load,
                position,
            ))) if load.network_id == network
                && load.hash == tx
                && load.kind == IncomingTransactionRequestKind::Transfer
                && matches!(
                    load.timepoint.height,
                    bridge_multisig::MultiChainHeight::Sidechain(_)
                )
                && position.index == position.first
                && DepositFirstLog::<T>::get(network, tx) == Some(position.first)
                && !Self::has_pre_index_incoming(network, tx)
                && !Requests::<T>::contains_key(network, registered) =>
            {
                // A failed first deposit retains its canonical load, replay link
                // and the same failure on both keys. Only this authenticated
                // deposit owns the raw slot. Each governed leg keeps its own key.
                !matches!(RequestStatuses::<T>::get(network, registered),
                    Some(failed @ RequestStatus::Failed(_))
                        if RequestStatuses::<T>::get(network, tx).as_ref() == Some(&failed))
            }
            _ => true,
        }
    }

    /// Resolve the replay key, original load and authorized operation together.
    /// A registered raw leg keeps the author and timepoint to which peers agreed.
    fn peer_change_load_with_key(
        network: T::NetworkId,
        tx: H256,
        kind: IncomingTransactionRequestKind,
    ) -> Option<(H256, LoadIncomingTransactionRequest<T>, H256)> {
        if !Self::consumed_raw_peer_leg(network, tx, kind) {
            let scoped = LoadIncomingRequest::<T>::peer_receipt_key(tx, kind);
            if let Some(OffchainRequest::LoadIncoming(LoadIncomingRequest::GovernedPeerChange(
                load,
                bound,
            ))) = Requests::<T>::get(network, scoped)
            {
                if load.hash == tx && load.kind == kind && load.network_id == network {
                    return Some((scoped, load, bound));
                }
            }
        }
        match Requests::<T>::get(network, tx)? {
            OffchainRequest::LoadIncoming(LoadIncomingRequest::PeerChange(load, bound))
                if load.hash == tx && load.kind == kind && load.network_id == network =>
            {
                // A failed canonical raw load predating the replay index cannot
                // become a fresh incoming through the legacy registration path.
                if matches!(
                    load.timepoint.height,
                    bridge_multisig::MultiChainHeight::Sidechain(_)
                ) && matches!(
                    RequestStatuses::<T>::get(network, tx),
                    Some(RequestStatus::Failed(_))
                ) && !LoadToIncomingRequestHash::<T>::contains_key(network, tx)
                {
                    return None;
                }
                Some((tx, load, bound))
            }
            _ => None,
        }
    }

    fn peer_change_load(
        network: T::NetworkId,
        tx: H256,
        kind: IncomingTransactionRequestKind,
    ) -> Option<(LoadIncomingTransactionRequest<T>, H256)> {
        Self::peer_change_load_with_key(network, tx, kind)
            .map(|(_, load, operation)| (load, operation))
    }

    /// A public load is only a hint: its author, kind and native timepoint do not
    /// authenticate the sidechain transaction. Canonical peer imports may replace
    /// it until an incoming attempt consumes the external replay identity.
    fn unconsumed_public_transaction_load(network: T::NetworkId, hash: H256) -> bool {
        !crate::recovery::recovery_in_progress()
            && !Self::has_pre_index_incoming(network, hash)
            && !LoadToIncomingRequestHash::<T>::contains_key(network, hash)
            && matches!(
                RequestStatuses::<T>::get(network, hash),
                Some(RequestStatus::Pending | RequestStatus::Failed(_))
            )
            && matches!(Requests::<T>::get(network, hash),
                Some(OffchainRequest::LoadIncoming(load))
                if !matches!(&load, LoadIncomingRequest::Meta(..)) && load.network_id() == network && load.hash() == hash
                    && matches!(load.timepoint().height, bridge_multisig::MultiChainHeight::Thischain(_)))
    }

    fn should_import_sidechain_transaction(network: T::NetworkId, hash: H256) -> bool {
        Self::deposit_key_available(network, hash)
            && !DepositFirstLog::<T>::contains_key(network, hash)
    }

    /// The same exact admission is used by protocol validation and dispatch.
    /// Merely being halted does not authorize reuse outside the internal
    /// authenticated recovery inbound context.
    fn retained_recovery_load(load: &LoadIncomingRequest<T>) -> Result<bool, DispatchError> {
        if !crate::recovery::maintenance_inbound_active::<T>() {
            return Ok(false);
        }
        let network = load.network_id();
        let hash = load.hash();
        if Requests::<T>::get(network, hash) != Some(OffchainRequest::LoadIncoming(load.clone())) {
            return Ok(false);
        }
        ensure!(
            RequestStatuses::<T>::get(network, hash) == Some(RequestStatus::Pending)
                && !LoadToIncomingRequestHash::<T>::contains_key(network, hash)
                && RequestsQueue::<T>::get(network)
                    .iter()
                    .filter(|id| **id == hash)
                    .count()
                    == 1,
            Error::<T>::RequestIsAlreadyRegistered
        );
        Ok(true)
    }

    fn inner_import_incoming_request(
        net_id: T::NetworkId,
        load_incoming_request: LoadIncomingRequest<T>,
        incoming_request_result: Result<IncomingRequest<T>, DispatchError>,
    ) -> Result<(), DispatchError> {
        crate::recovery::ensure_request_active::<T>(&OffchainRequest::LoadIncoming(
            load_incoming_request.clone(),
        ))?;
        Self::validate_deposit_import(&load_incoming_request, &incoming_request_result)?;
        if let Ok(incoming) = &incoming_request_result {
            crate::recovery::ensure_incoming_active::<T>(incoming)?;
            incoming.ensure_control_binding()?;
        }
        ensure!(
            crate::recovery::inbound_allowed::<T>(),
            Error::<T>::RecoveryHalted
        );
        // Resolve both ownership roles before even the nonfinancial load half
        // can be registered. Its kind alone does not establish the type of the
        // authenticated incoming result, and policy failure must not enter the
        // ordinary abort/cancellation fallback after partial bookkeeping.
        if let Some(transfer) = incoming_request_result
            .as_ref()
            .ok()
            .and_then(IncomingRequest::as_transfer)
        {
            crate::recovery::ordinary_account::<T>(&transfer.author)?;
            crate::recovery::ordinary_account::<T>(&transfer.to)?;
        }
        let replay_key = load_incoming_request.hash();
        let canonical_sidechain_load = matches!(
            load_incoming_request.timepoint().height,
            bridge_multisig::MultiChainHeight::Sidechain(_)
        );
        let deposit_position = match &load_incoming_request {
            LoadIncomingRequest::DepositLog(load, pos)
            | LoadIncomingRequest::LegacyDepositLog(load, pos, _) => Some((load.hash, pos.first)),
            _ => None,
        };
        let retained_load = Self::retained_recovery_load(&load_incoming_request)?
            || (deposit_position.is_none()
                && Self::unconsumed_public_transaction_load(net_id, replay_key)
                && RequestStatuses::<T>::get(net_id, replay_key) == Some(RequestStatus::Pending));
        let load_incoming = OffchainRequest::LoadIncoming(load_incoming_request);
        // A checkpoint may already contain the load half of this exact receipt.
        // Recovery still authenticates the complete import with a fresh native
        // quorum; retaining this nonfinancial bookkeeping must not resubmit it,
        // change its author/timepoint, or bypass a consumed replay identity.
        if !retained_load {
            Self::add_request(&load_incoming)?;
        }
        if let Some((tx, first)) = deposit_position {
            DepositFirstLog::<T>::insert(net_id, tx, first);
        }
        match incoming_request_result {
            Ok(incoming_request) => {
                if net_id != incoming_request.network_id() {
                    Self::inner_abort_request(
                        &load_incoming,
                        replay_key,
                        Error::<T>::UnknownNetwork.into(),
                        net_id,
                    )?;
                    return Ok(());
                }
                if replay_key != incoming_request.replay_key() {
                    Self::inner_abort_request(
                        &load_incoming,
                        replay_key,
                        Error::<T>::IncomingRequestHashMismatch.into(),
                        net_id,
                    )?;
                    return Ok(());
                }
                let incoming = OffchainRequest::incoming(incoming_request.clone());
                let incoming_request_hash = incoming.hash();
                if let Err(e) = Self::add_request(&incoming) {
                    Self::inner_abort_request(&load_incoming, replay_key, e, net_id)?;
                    return Ok(());
                }
                match RequestStatuses::<T>::get(net_id, incoming_request_hash) {
                    Some(RequestStatus::Pending) => {
                        Self::finalize_incoming_request_inner(
                            &incoming_request,
                            incoming_request_hash,
                            net_id,
                        )?;
                    }
                    Some(RequestStatus::Failed(e)) => {
                        // Registration may already have closed a pending load
                        // when its authenticated preparation failed.
                        if RequestStatuses::<T>::get(net_id, replay_key)
                            == Some(RequestStatus::Pending)
                        {
                            Self::inner_abort_request(&load_incoming, replay_key, e, net_id)?;
                        }
                    }
                    _ => {
                        Self::inner_abort_request(
                            &load_incoming,
                            replay_key,
                            Error::<T>::ExpectedPendingRequest.into(),
                            net_id,
                        )?;
                    }
                }
            }
            Err(e) => {
                if canonical_sidechain_load {
                    // Preserve the canonical failed load, including when it
                    // superseded a public hint. Its Sidechain timepoint keeps
                    // scanners and public resubmission from reopening it, without
                    // inventing a LoadToIncoming link to a nonexistent incoming.
                    Requests::<T>::insert(net_id, replay_key, &load_incoming);
                }
                Self::inner_abort_request(&load_incoming, replay_key, e, net_id)?;
            }
        }
        Ok(().into())
    }

    /// Checks that precede ABI encoding and signature recovery for both
    /// approval and permissionless finalization.
    fn retryable_outgoing_request(
        net_id: T::NetworkId,
        hash: H256,
    ) -> Result<(OutgoingRequest<T>, RequestStatus), Error<T>> {
        ensure!(
            !crate::recovery::recovery_in_progress(),
            Error::<T>::RecoveryHalted
        );
        Self::ensure_val_approval_or_settlement(net_id, hash)?;
        let (request, stored_hash) = Requests::<T>::get(net_id, hash)
            .and_then(|entry| entry.into_outgoing())
            .ok_or(Error::<T>::UnknownRequest)?;
        ensure!(request.network_id() == net_id, Error::<T>::UnknownNetwork);
        ensure!(stored_hash == hash, Error::<T>::UnknownRequest);
        let current_status =
            RequestStatuses::<T>::get(net_id, &hash).ok_or(Error::<T>::UnknownRequest)?;
        // Ready signatures are the retained Ethereum settlement evidence. Do not
        // reconcile them against today's peers or a missing legacy author map.
        ensure!(
            Self::outgoing_finalization_retryable(&current_status),
            Error::<T>::RequestIsNotReady
        );
        ensure!(
            !Self::is_decommissioned_legacy_ethereum_xor_outgoing_transfer_request(net_id, &hash),
            Error::<T>::DeprecatedLegacyXor
        );
        Ok((request, current_status))
    }

    /// Shared by the OCW before signing and by approval admission and dispatch.
    /// A stored quorum can still settle through `finalize_approved_request`.
    pub(crate) fn new_outgoing_approval_target(
        network: T::NetworkId,
        hash: H256,
    ) -> Result<(OutgoingRequest<T>, RequestStatus), Error<T>> {
        let (request, status) = Self::retryable_outgoing_request(network, hash)?;
        Self::ensure_new_approval_allowed(&request, hash)?;
        Ok((request, status))
    }

    fn ensure_new_approval_allowed(
        request: &OutgoingRequest<T>,
        hash: H256,
    ) -> Result<(), Error<T>> {
        let network = request.network_id();
        request.ensure_signing_domain()?;
        let master_epoch = if request.requires_val_master_domain() {
            request.ensure_val_master_actors()?;
            Some(Self::ensure_val_master_epoch(hash)?)
        } else {
            None
        };
        let bridge_status = BridgeStatuses::<T>::get(network).ok_or(Error::<T>::UnknownNetwork)?;
        ensure!(
            bridge_status != BridgeStatus::Migrating || request.is_allowed_during_migration(),
            Error::<T>::ContractIsInMigrationStage
        );
        let restored_primary = master_epoch.is_some()
            && request.peer_change().is_some()
            && PendingPeerOperation::<T>::get(network, false)
                .is_some_and(|(primary, _, _)| ValPeerApplied::<T>::contains_key(primary));
        if !restored_primary {
            request
                .validate_payload()
                .map_err(|_| Error::<T>::RequestIsNotReady)?;
        }
        if let Some((account, address, added, compat)) = request.peer_change() {
            if let Some(epoch) = master_epoch {
                let (paired, other_address, other_added) =
                    PendingPeerOperation::<T>::get(network, !compat)
                        .ok_or(Error::<T>::WrongPendingPeer)?;
                ensure!(
                    paired != hash && other_address == address && other_added == added,
                    Error::<T>::WrongPendingPeer
                );
                ensure!(
                    ValMasterRequestEpoch::<T>::get(paired) == Some(epoch),
                    Error::<T>::WeakLegacySigningDisabled
                );
                let status = RequestStatuses::<T>::get(network, paired)
                    .ok_or(Error::<T>::RequestIsNotReady)?;
                if added == compat {
                    // Addition commits primary first; removal commits the compat leg first.
                    ensure!(
                        matches!(status, RequestStatus::ApprovalsReady | RequestStatus::Done),
                        Error::<T>::RequestIsNotReady
                    );
                } else {
                    ensure!(
                        matches!(
                            status,
                            RequestStatus::Pending
                                | RequestStatus::ApprovalsReady
                                | RequestStatus::Done
                        ),
                        Error::<T>::RequestIsNotReady
                    );
                }
                if restored_primary {
                    Self::val_rotation_local_state(account, address, added, true)?;
                } else {
                    Self::ensure_val_rotation_mapping(network, account, address, !added || compat)?;
                }
            }
            ensure!(
                PendingPeer::<T>::get(network).as_ref() == Some(account)
                    && PendingPeerOperation::<T>::get(network, compat)
                        == Some((hash, address, added)),
                Error::<T>::WrongPendingPeer
            );
        }
        if let OutgoingRequest::Migrate(migration) = request {
            migration.ensure_reserved(hash)?;
        }
        if let OutgoingRequest::Transfer(transfer) = request {
            use orml_traits::MultiReservableCurrency;
            let bridge = Self::bridge_account(network).ok_or(Error::<T>::UnknownNetwork)?;
            let reserved =
                <T as assets::Config>::Currency::reserved_balance(transfer.asset_id, &bridge);
            ensure!(
                reserved >= transfer.amount
                    || (request.requires_val_master_domain()
                        && ReauthorizedValWithdrawals::<T>::get(hash)
                            .is_some_and(|r| r.locally_finalized)),
                Error::<T>::FailedToUnreserve
            );
        }
        ensure!(!request.should_be_skipped(), Error::<T>::RequestIsNotReady);
        Ok(())
    }

    pub(crate) fn committed_approval_message(
        network: T::NetworkId,
        hash: H256,
        raw: &[u8],
    ) -> Result<secp256k1::Message, Error<T>> {
        let prepared = common::eth::prepare_message(raw);
        ensure!(
            OutgoingSigningDigests::<T>::get(network, hash) == Some(prepared.serialize()),
            Error::<T>::RequestIsNotReady
        );
        Ok(prepared)
    }

    /// The checks `finalize_approved_request` makes before ABI encoding or
    /// signature recovery. Pool validation requires them for this public call.
    fn finalizable_outgoing_request(
        net_id: T::NetworkId,
        hash: H256,
    ) -> Result<OutgoingRequest<T>, DispatchError> {
        let (request, _) = Self::retryable_outgoing_request(net_id, hash)?;
        if request.requires_val_master_domain()
            && OutgoingSigningDigests::<T>::contains_key(net_id, hash)
        {
            request.ensure_val_master_actors()?;
            Self::ensure_val_master_epoch(hash)?;
        }
        ensure!(!request.should_be_skipped(), Error::<T>::RequestIsNotReady);
        Ok(request)
    }

    /// Covers pre-signature request/status/quorum admission without adding a
    /// secp256k1 recovery allowance. The byte bound supplied by finalization
    /// covers at most two full stored-request decodes, including the legacy-XOR
    /// check; unknown/non-outgoing values retain the operational-call envelope.
    /// Keep both applied-extrinsic admission passes in successful actual weight.
    fn approval_pre_signature_weight(message_byte_bound: u64) -> Weight {
        <T as Config>::WeightInfo::approve_request()
            .max(<T as Config>::WeightInfo::approve_request_finalize())
            .saturating_add(Self::approval_metadata_read_weight())
            .saturating_add(Self::approval_message_weight(message_byte_bound))
            .saturating_add(bridge_types::recovery::completion_weight::<T>(8))
    }

    /// Retain both signed-extension admission passes and the dispatch-time
    /// bound capture. Each admission verifies the full current-domain quorum:
    /// add MAX_PEERS reconciliation and a second message envelope for ABI/hash
    /// work alongside the pre-signature storage-decode envelope. The migration
    /// benchmark covers full decoding, ABI construction and hashing; no request
    /// or bound is reread by this pure weight calculation.
    /// The host may read the whole value for the later bound capture even though
    /// Wasm receives only its tag, so retain its message and metadata allowance.
    fn finalization_admission_weight(message_byte_bound: u64) -> Weight {
        Self::approval_pre_signature_weight(message_byte_bound)
            .saturating_add(Self::approval_reconciliation_weight_for(MAX_PEERS as u32))
            .saturating_add(Self::approval_message_weight(message_byte_bound))
            .saturating_mul(2)
            .saturating_add(Self::approval_metadata_read_weight())
            .saturating_add(Self::approval_message_weight(message_byte_bound))
            // A retained migration must still own its destination reservation.
            .saturating_add(Self::approval_metadata_read_weight())
    }

    /// Failure before ABI encoding or signature recovery: not a peer, recovery
    /// halt or quarantine, an unknown request or an unready status. Report only
    /// that work, base reads and at most two decodes of the stored value, so
    /// CheckWeight reclaims the rest of the declaration. For an absent request
    /// it covers a message of twice the operational block length; retaining it
    /// would let failed calls, including wrapped ones, fill blocks.
    fn approval_rejection(
        net_id: T::NetworkId,
        hash: H256,
        error: DispatchError,
        eligibility_weight: Weight,
    ) -> DispatchErrorWithPostInfo {
        let stored = sp_io::storage::read(&Requests::<T>::hashed_key_for(net_id, hash), &mut [], 0)
            .map_or(0, u64::from);
        DispatchErrorWithPostInfo {
            post_info: Some(
                Self::approval_pre_signature_weight(stored.saturating_mul(2))
                    .saturating_add(eligibility_weight),
            )
            .into(),
            error,
        }
    }

    fn inner_approve_request(
        (request, current_status): (OutgoingRequest<T>, RequestStatus),
        ocw_public: ecdsa::Public,
        hash: H256,
        signature_params: SignatureParams,
        author: <T as frame_system::pallet::Config>::AccountId,
        net_id: T::NetworkId,
    ) -> Result<(Weight, u32, u64), DispatchError> {
        let request_encoded = request.to_eth_abi(hash)?;
        let prepared = Self::committed_approval_message(net_id, hash, request_encoded.as_raw())?;
        if !Self::verify_prepared_approval(&prepared, &signature_params, &ocw_public, &author) {
            // TODO: punish the peer.
            return Err(Error::<T>::InvalidSignature.into());
        }
        info!("Verified request approve {:?}", request_encoded);
        // Consumers add 27 when encoding Ethereum calls. Store only raw parity,
        // even when a peer submitted the supported historical 27/28 spelling.
        let signature_params = signature_params
            .canonical_recovery_id()
            .ok_or(Error::<T>::InvalidSignature)?;
        let (mut approvals, mut approvers, recoveries) =
            Self::current_request_approvals(net_id, hash, request_encoded.as_raw())?;
        let may_finalize = Self::outgoing_finalization_retryable(&current_status);
        if approvers.contains(&author) {
            // Existing peers can trigger the recheck without collecting a new
            // signature after the threshold drops. Other duplicates stay invalid.
            ensure!(
                current_status == RequestStatus::Pending
                    && Self::has_current_approval_quorum(net_id, &request, &approvers)?,
                Error::<T>::DuplicateApproval
            );
        } else {
            ensure!(
                approvals.len() < MAX_PEERS && approvers.len() < MAX_PEERS,
                Error::<T>::TooManyApprovals
            );
            approvers.insert(author);
            approvals.insert(signature_params);
        }
        RequestApprovals::<T>::insert(net_id, &hash, &approvals);
        RequestApprovers::<T>::insert(net_id, &hash, &approvers);
        if may_finalize && Self::has_current_approval_quorum(net_id, &request, &approvers)? {
            Self::finalize_outgoing_with_public_approvals(&request, hash, net_id);
            return Ok((
                <T as Config>::WeightInfo::approve_request_finalize(),
                recoveries,
                request_encoded.as_raw().len() as u64,
            ));
        }
        Ok((
            <T as Config>::WeightInfo::approve_request(),
            recoveries,
            request_encoded.as_raw().len() as u64,
        ))
    }

    /// Compute the finalization declaration with one request-bound query, as
    /// before admission accounting was added. Reuse that bound for the existing
    /// reconciliation components, both new admissions and the charged capture.
    pub fn finalization_declared_weight(network: BridgeNetworkId<T>, hash: H256) -> Weight {
        let message_byte_bound = Self::approval_message_byte_bound(network, hash);
        <T as Config>::WeightInfo::approve_request_finalize()
            .saturating_add(Self::approval_reconciliation_weight_for(MAX_PEERS as u32))
            .saturating_add(Self::approval_message_weight(message_byte_bound).saturating_mul(2))
            .saturating_add(Self::approval_metadata_read_weight())
            .saturating_add(bridge_multisig::Pallet::<T>::protocol_validation_weight())
            .saturating_add(Self::finalization_admission_weight(message_byte_bound))
    }

    /// Covers at most MAX_PEERS secp256k1 recoveries and the bounded signer sets.
    /// Keep this allowance in both fee validation and dispatch weight accounting.
    pub fn approval_reconciliation_weight(network: BridgeNetworkId<T>, hash: H256) -> Weight {
        Self::approval_reconciliation_weight_for(MAX_PEERS as u32)
            .saturating_add(
                Self::approval_message_weight(Self::approval_message_byte_bound(network, hash))
                    .saturating_mul(2),
            )
            .saturating_add(Self::approval_metadata_read_weight())
            .saturating_add(Self::approval_payload_checks_weight())
    }

    /// Recheck current metadata, registry, bridge stage and escrow before every
    /// fresh signature. The transfer path has the largest set of storage reads.
    fn approval_payload_checks_weight() -> Weight {
        T::DbWeight::get()
            .reads(24)
            .saturating_add(Weight::from_parts(0, 24 * 4096))
    }

    /// Outgoing payloads are content-hashed and retained unchanged. Read only
    /// their enum tag into Wasm; storage::read also returns the full value length.
    /// A public load hint can occupy a future outgoing hash, so every other tag
    /// (or absent value) must retain the full admitted operational-call envelope.
    /// Assuming the stored payload fits that envelope, use the same fixed margin
    /// in both branches so a prior hint never supplies a smaller scalar bound.
    pub fn approval_message_byte_bound(network: BridgeNetworkId<T>, hash: H256) -> u64 {
        let mut tag = [u8::MAX; 1];
        let length =
            sp_io::storage::read(&Requests::<T>::hashed_key_for(network, hash), &mut tag, 0);
        match length {
            Some(length) if length > 0 && tag[0] == 0 => {
                // V3 arrays expand 20-byte addresses to 32-byte ABI words.
                // The fixed margin covers ABI heads and bounded asset metadata.
                u64::from(length).saturating_mul(2).saturating_add(1024)
            }
            _ => u64::from(
                *T::BlockLength::get()
                    .max
                    .get(frame_support::dispatch::DispatchClass::Operational),
            )
            .saturating_mul(2)
            .saturating_add(1024),
        }
    }

    fn approval_metadata_read_weight() -> Weight {
        // Include the bounded request length read and the worst-case governed
        // peer approval: both generation bindings, pairing and domain snapshots.
        T::DbWeight::get()
            .reads(30)
            .saturating_add(Weight::from_parts(0, 30 * 4096))
    }

    // Two compiled-Wasm runs, each with five component levels and 20 repeats.
    // Twice the larger FRAME robust model, rounded up and covering every bucket
    // median; shared-host wall-clock outliers remain in the evidence. See
    // misc/bridge-security-review-2026-10-30/followup/
    // claude-review-findings-2026-10-31/weight-model.json.
    pub fn approval_reconciliation_weight_for(recoveries: u32) -> Weight {
        Weight::from_parts(
            300_000_000u64.saturating_add(
                100_000_000u64.saturating_mul(recoveries.min(MAX_PEERS as u32) as u64),
            ),
            4096 + 128 * MAX_PEERS as u64,
        )
        .saturating_add(T::DbWeight::get().reads(3))
    }

    pub fn approval_message_weight(bytes: u64) -> Weight {
        // Covers both hashing and complete migration storage decoding/ABI
        // construction, including the full operational block address envelope.
        Weight::from_parts(2_100_000_000, 0)
            .saturating_add(Weight::from_parts(7_100, 1).saturating_mul(bytes))
    }

    fn approval_actual_weight(
        dispatch_weight: Weight,
        recoveries: u32,
        message_bytes: u64,
    ) -> Weight {
        <T as Config>::WeightInfo::approve_request()
            .max(<T as Config>::WeightInfo::approve_request_finalize())
            .saturating_mul(2)
            .saturating_add(dispatch_weight)
            .saturating_add(bridge_multisig::Pallet::<T>::protocol_validation_weight())
            .saturating_add(Self::approval_reconciliation_weight_for(recoveries).saturating_mul(3))
            .saturating_add(Self::approval_metadata_read_weight().saturating_mul(3))
            .saturating_add(Self::approval_payload_checks_weight().saturating_mul(3))
            // Each pass hashes the new caller's signature and the retained
            // approval batch. Use the real byte count without truncation.
            .saturating_add(Self::approval_message_weight(message_bytes).saturating_mul(6))
            .saturating_add(bridge_types::recovery::completion_weight::<T>(8))
    }

    fn outgoing_finalization_retryable(status: &RequestStatus) -> bool {
        matches!(status, RequestStatus::Pending)
            || matches!(status, RequestStatus::Broken(_, reason)
                if *reason == Error::<T>::PublicApprovalsRequireSettlement.into())
    }

    fn ensure_outgoing_refund_unsigned(
        request: &OffchainRequest<T>,
        network: T::NetworkId,
        hash: H256,
    ) -> DispatchResult {
        // Once a transfer is queued, its Ethereum signature may have escaped
        // through the pool or an orphaned block before approval storage changed.
        ensure!(
            !matches!(
                request,
                OffchainRequest::Outgoing(OutgoingRequest::Transfer(_), _)
            ),
            Error::<T>::PublicApprovalsRequireSettlement
        );
        if let Some((outgoing, _)) = request.as_outgoing() {
            ensure!(
                !(outgoing.peer_change().is_some()
                    && network == T::GetEthNetworkId::get()
                    && (ValMasterRequestEpoch::<T>::contains_key(hash)
                        || LegacyValRotationPair::<T>::get()
                            .is_some_and(|(primary, compat)| primary == hash || compat == hash))),
                Error::<T>::PublicApprovalsRequireSettlement
            );
            // A historical or pending-peer threshold may differ from today's
            // local threshold. Any published signature requires settlement proof.
            ensure!(
                RequestApprovals::<T>::get(network, hash).is_empty()
                    && RequestApprovers::<T>::get(network, hash).is_empty(),
                Error::<T>::PublicApprovalsRequireSettlement
            );
        }
        Ok(())
    }

    fn current_request_approvals(
        network: T::NetworkId,
        hash: H256,
        message: &[u8],
    ) -> Result<(BTreeSet<SignatureParams>, BTreeSet<T::AccountId>, u32), DispatchError> {
        let stored_signatures = RequestApprovals::<T>::get(network, hash);
        let recorded = RequestApprovers::<T>::get(network, hash);
        ensure!(
            stored_signatures.len() <= MAX_PEERS && recorded.len() <= MAX_PEERS,
            Error::<T>::TooManyApprovals
        );
        let peers = Peers::<T>::get(network);
        ensure!(
            !peers.is_empty() && peers.len() <= MAX_PEERS,
            Error::<T>::NotEnoughPeers
        );
        let by_encoded_account: sp_std::collections::btree_map::BTreeMap<_, _> = recorded
            .intersection(&peers)
            .map(|account| (account.encode(), account.clone()))
            .collect();
        let mut signatures = BTreeSet::new();
        let mut approvers = BTreeSet::new();
        let mut recoveries = 0u32;
        // The signed payload is identical for every peer. Hash it once, so a
        // migration's token-list length does not multiply each curve recovery.
        let prepared = common::eth::prepare_message(message);
        if let Some(committed) = OutgoingSigningDigests::<T>::get(network, hash) {
            ensure!(
                committed == prepared.serialize(),
                Error::<T>::RequestIsNotReady
            );
        }
        for signature in stored_signatures {
            let Some(signature) = signature.canonical_recovery_id() else {
                continue;
            };
            recoveries += 1;
            let Some(public) = Self::recover_prepared_message_signer(&prepared, &signature) else {
                continue;
            };
            let signer = sp_runtime::MultiSigner::Ecdsa(public)
                .into_account()
                .encode();
            if let Some(account) = by_encoded_account.get(&signer) {
                if approvers.insert(account.clone()) {
                    signatures.insert(signature);
                }
            }
        }
        Ok((signatures, approvers, recoveries))
    }

    fn has_current_approval_quorum(
        network: T::NetworkId,
        request: &OutgoingRequest<T>,
        approvers: &BTreeSet<T::AccountId>,
    ) -> Result<bool, DispatchError> {
        let peers = Peers::<T>::get(network);
        ensure!(
            !peers.is_empty() && peers.len() <= MAX_PEERS,
            Error::<T>::NotEnoughPeers
        );
        let reapplied_removal = request.requires_val_master_domain()
            && request.peer_change().is_some_and(|(who, _, added, _)| {
                !added
                    && !peers.contains(who)
                    && PendingPeerOperation::<T>::get(network, false)
                        .is_some_and(|(primary, _, _)| ValPeerApplied::<T>::contains_key(primary))
            });
        let required = if reapplied_removal {
            // The native roster already removed this member. Cover both pre- and
            // post-removal Ethereum thresholds with the remaining eligible peers.
            majority(peers.len() + 1)
        } else {
            majority(peers.len())
                + usize::from(Self::is_additional_signature_needed(network, request))
        };
        Ok(approvers.intersection(&peers).count() >= required)
    }

    fn finalize_outgoing_with_public_approvals(
        request: &OutgoingRequest<T>,
        hash: H256,
        network: T::NetworkId,
    ) {
        // Catching an error must not commit a partial burn, membership change or
        // accounting update. The public signatures remain valid on Ethereum.
        if let Err(error) = common::with_transaction(|| request.finalize(hash)) {
            RequestStatuses::<T>::insert(
                network,
                hash,
                RequestStatus::Broken(error, Error::<T>::PublicApprovalsRequireSettlement.into()),
            );
            Self::deposit_event(Event::RequestFinalizationFailed(hash));
        } else {
            RequestStatuses::<T>::insert(network, hash, RequestStatus::ApprovalsReady);
            Self::deposit_event(Event::ApprovalsCollected(hash));
        }
        Self::remove_request_from_queue(network, &hash);
    }

    fn is_additional_signature_needed(net_id: T::NetworkId, request: &OutgoingRequest<T>) -> bool {
        PendingPeer::<T>::get(net_id).is_some()
            && !matches!(
                &request,
                OutgoingRequest::AddPeer(..) | OutgoingRequest::AddPeerCompat(..)
            )
    }

    fn ensure_generic_network(
        generic_network_id: GenericNetworkId,
    ) -> Result<T::NetworkId, DispatchError> {
        let network_id = T::GetEthNetworkId::get();
        if generic_network_id != GenericNetworkId::EVMLegacy(network_id.unique_saturated_into()) {
            return Err(Error::<T>::UnknownNetwork.into());
        }
        Ok(network_id)
    }

    pub fn remove_thischain_asset(
        network_id: T::NetworkId,
        asset_id: AssetIdOf<T>,
    ) -> DispatchResult {
        ensure!(
            !Self::has_active_outgoing_transfer_request(network_id, &asset_id),
            Error::<T>::ActiveOutgoingTransferRequest
        );
        RegisteredAsset::<T>::remove(network_id, asset_id);
        Ok(())
    }

    pub fn is_add_asset_request_pending(network_id: T::NetworkId, asset_id: AssetIdOf<T>) -> bool {
        RequestsQueue::<T>::get(network_id).into_iter().any(|hash| {
            let is_active = matches!(
                RequestStatuses::<T>::get(network_id, hash),
                Some(
                    RequestStatus::Pending
                        | RequestStatus::ApprovalsReady
                        | RequestStatus::Frozen
                        | RequestStatus::Broken(_, _)
                )
            );
            matches!(
                Requests::<T>::get(network_id, hash),
                Some(OffchainRequest::Outgoing(OutgoingRequest::AddAsset(req), _))
                    if req.asset_id == asset_id
            ) && is_active
        })
    }

    pub fn is_add_token_request_pending(
        network_id: T::NetworkId,
        token_address: EthAddress,
    ) -> bool {
        RequestsQueue::<T>::get(network_id).into_iter().any(|hash| {
            let is_active = matches!(
                RequestStatuses::<T>::get(network_id, hash),
                Some(
                    RequestStatus::Pending
                        | RequestStatus::ApprovalsReady
                        | RequestStatus::Frozen
                        | RequestStatus::Broken(_, _)
                )
            );
            matches!(
                Requests::<T>::get(network_id, hash),
                Some(OffchainRequest::Outgoing(OutgoingRequest::AddToken(req), _))
                    if req.token_address == token_address
            ) && is_active
        })
    }

    fn has_active_outgoing_transfer_request(
        network_id: T::NetworkId,
        asset_id: &AssetIdOf<T>,
    ) -> bool {
        Requests::<T>::iter_prefix(network_id).any(|(hash, request)| {
            let is_matching_outgoing_transfer = matches!(
                request,
                OffchainRequest::Outgoing(OutgoingRequest::Transfer(req), _)
                    if req.asset_id == *asset_id
            );
            let is_active = matches!(
                RequestStatuses::<T>::get(network_id, hash),
                Some(
                    RequestStatus::Pending
                        | RequestStatus::ApprovalsReady
                        | RequestStatus::Frozen
                        | RequestStatus::Broken(_, _)
                )
            );
            is_matching_outgoing_transfer && is_active
        })
    }
}

impl<T: Config>
    BridgeApp<<T as frame_system::pallet::Config>::AccountId, EthAddress, T::AssetId, Balance>
    for Pallet<T>
{
    fn is_asset_supported(network_id: GenericNetworkId, asset_id: T::AssetId) -> bool {
        let Ok(network_id) = Self::ensure_generic_network(network_id) else {
            return false;
        };
        if network_id == T::GetEthNetworkId::get()
            && Self::is_legacy_ethereum_xor_asset(&asset_id)
            && !Self::is_ethereum_xor_thischain_registration(network_id, &asset_id)
        {
            return false;
        }
        if Self::is_deprecated_sidechain_token_mapping(network_id, &asset_id) {
            return false;
        }
        RegisteredAsset::<T>::contains_key(network_id, &asset_id)
    }

    fn transfer(
        network_id: GenericNetworkId,
        asset_id: T::AssetId,
        sender: <T as frame_system::pallet::Config>::AccountId,
        recipient: EthAddress,
        amount: Balance,
    ) -> Result<H256, DispatchError> {
        debug!("called BridgeApp::transfer");
        let network_id = Self::ensure_generic_network(network_id)?;
        let nonce = frame_system::Pallet::<T>::account_nonce(&sender);
        let timepoint = bridge_multisig::Pallet::<T>::thischain_timepoint();
        let request = OffchainRequest::outgoing(OutgoingRequest::Transfer(OutgoingTransfer {
            from: sender.clone(),
            to: recipient,
            asset_id,
            amount,
            nonce,
            network_id,
            timepoint,
        }));
        let tx_hash = request.hash();
        Self::add_request(&request)?;
        frame_system::Pallet::<T>::inc_account_nonce(&sender);
        Ok(tx_hash)
    }

    fn refund(
        _network_id: GenericNetworkId,
        _message_id: H256,
        _recipient: <T as frame_system::pallet::Config>::AccountId,
        _asset_id: T::AssetId,
        _amount: Balance,
    ) -> DispatchResult {
        Err(Error::<T>::Unavailable.into())
    }

    fn list_supported_assets(
        network_id: GenericNetworkId,
    ) -> Vec<bridge_types::types::BridgeAssetInfo> {
        use bridge_types::evm::{EVMAppKind, EVMLegacyAssetInfo};
        use bridge_types::types::BridgeAssetInfo;
        let Ok(network_id) = Self::ensure_generic_network(network_id) else {
            return vec![];
        };
        RegisteredAsset::<T>::iter_prefix(network_id)
            .filter_map(|(asset_id, _kind)| {
                if network_id == T::GetEthNetworkId::get()
                    && Self::is_legacy_ethereum_xor_asset(&asset_id)
                    && !Self::is_ethereum_xor_thischain_registration(network_id, &asset_id)
                {
                    return None;
                }
                let token_address = RegisteredSidechainToken::<T>::get(network_id, &asset_id);
                if token_address
                    .as_ref()
                    .map(|address| Self::is_deprecated_sidechain_token(network_id, address))
                    .unwrap_or(false)
                {
                    return None;
                }
                let evm_address = token_address.map(|x| H160(x.0));
                let precision = evm_address.map(|_address| {
                    let precision = SidechainAssetPrecision::<T>::get(network_id, &asset_id);
                    precision
                });

                let app_kind = if asset_id == common::VAL.into() {
                    EVMAppKind::ValMaster
                } else {
                    EVMAppKind::HashiBridge
                };

                Some(BridgeAssetInfo::EVMLegacy(EVMLegacyAssetInfo {
                    asset_id: asset_id.into(),
                    app_kind,
                    evm_address,
                    precision,
                }))
            })
            .collect()
    }

    fn list_apps() -> Vec<bridge_types::types::BridgeAppInfo> {
        use bridge_types::evm::{EVMAppInfo, EVMAppKind};
        use bridge_types::types::BridgeAppInfo;
        let mut apps = vec![];
        let network_id = T::GetEthNetworkId::get();
        let generic_network_id = GenericNetworkId::EVMLegacy(network_id.unique_saturated_into());
        if let Ok(bridge_address) = BridgeContractAddress::<T>::try_get(network_id) {
            let app = BridgeAppInfo::EVM(
                generic_network_id,
                EVMAppInfo {
                    evm_address: bridge_address,
                    app_kind: EVMAppKind::HashiBridge,
                },
            );
            apps.push(app);
        }
        if let Ok(val_master) = ValMasterContractAddress::<T>::try_get() {
            let app = BridgeAppInfo::EVM(
                generic_network_id,
                EVMAppInfo {
                    evm_address: val_master,
                    app_kind: EVMAppKind::ValMaster,
                },
            );
            apps.push(app);
        }
        apps
    }

    fn is_asset_supported_weight() -> Weight {
        T::DbWeight::get().reads(1)
    }

    fn refund_weight() -> Weight {
        Default::default()
    }

    fn transfer_weight() -> Weight {
        <T as Config>::WeightInfo::transfer_to_sidechain()
            .saturating_add(Self::signing_commitment_weight(0))
    }
}
