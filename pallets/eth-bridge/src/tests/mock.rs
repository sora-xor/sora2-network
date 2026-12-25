#![allow(deprecated, dead_code, unused_imports)]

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

// Creating mock Runtime here

use crate::offchain::SignedTransactionData;
use crate::types::{
    SubstrateBlockLimited, SubstrateHeaderLimited, SubstrateSignedBlockLimited, U64,
};
use crate::{
    AssetConfig, Config, NetworkConfig, NodeParams, CONFIRMATION_INTERVAL, STORAGE_ETH_NODE_PARAMS,
    STORAGE_FAILED_PENDING_TRANSACTIONS_KEY, STORAGE_NETWORK_IDS_KEY, STORAGE_PEER_MARKER_KEY,
    STORAGE_PEER_SECRET_KEY, STORAGE_PENDING_TRANSACTIONS_KEY, STORAGE_SUB_NODE_URL_KEY,
    STORAGE_SUB_TO_HANDLE_FROM_HEIGHT_KEY, SUBSTRATE_HANDLE_BLOCK_COUNT_PER_BLOCK,
};
use codec::{Decode, Encode};
use common::mock::{ExistentialDeposits, WeightToFixedFee};
use common::prelude::Balance;
use common::{
    mock_assets_config, mock_bridge_multisig_config, mock_common_config, mock_currencies_config,
    mock_frame_system_config, mock_permissions_config, mock_tokens_config, Amount, AssetId32,
    AssetName, AssetSymbol, DEXId, PredefinedAssetId, DEFAULT_BALANCE_PRECISION, PSWAP, VAL, XOR,
    XST,
};
use core::cell::RefCell;
use currencies::BasicCurrencyAdapter;
use frame_support::sp_runtime::app_crypto::sp_core;
use frame_support::sp_runtime::app_crypto::sp_core::crypto::AccountId32;
use frame_support::sp_runtime::app_crypto::sp_core::offchain::{OffchainDbExt, TransactionPoolExt};
use frame_support::sp_runtime::app_crypto::sp_core::{ecdsa, sr25519, Pair, Public};
use frame_support::sp_runtime::offchain::http;
use frame_support::sp_runtime::offchain::testing::{
    OffchainState, PoolState, TestOffchainExt, TestTransactionPoolExt,
};
use frame_support::sp_runtime::serde::Serialize;
use frame_support::sp_runtime::traits::{IdentifyAccount, Verify};
use frame_support::sp_runtime::{MultiSignature, MultiSigner, Perbill};
use frame_support::traits::{Get, PrivilegeCmp, UnfilteredDispatchable};
use frame_support::weights::Weight;
use frame_support::{construct_runtime, parameter_types};
use frame_system::offchain::{Account, SigningTypes};
use hex_literal::hex;
use parking_lot::RwLock;
use permissions::{Scope, BURN, MINT};
use rustc_hex::ToHex;
use sp_core::offchain::{
    Externalities as OffchainExternalities, HttpError, HttpRequestId, HttpRequestStatus,
    OffchainStorage, OffchainWorkerExt, OpaqueNetworkState, Timestamp,
};
use sp_core::{H160, H256};
use sp_io::TestExternalities;
use sp_keystore::testing::MemoryKeystore;
use sp_keystore::{Keystore, KeystoreExt};
use sp_runtime::BuildStorage;
use sp_std::cmp::Ordering;
use sp_std::collections::btree_map::BTreeMap;
use sp_std::collections::btree_set::BTreeSet;
use sp_std::fmt::Debug;
use sp_std::str::FromStr;
use sp_std::sync::Arc;
use std::borrow::Cow;
use std::collections::HashMap;
use {crate as eth_bridge, frame_system};

pub struct TestDenominator;

impl common::Denominator<AssetId32<PredefinedAssetId>, Balance> for TestDenominator {
    fn current_factor(asset_id: &AssetId32<PredefinedAssetId>) -> Balance {
        if *asset_id == XOR.into() {
            10
        } else {
            1
        }
    }
}

/// An index to a block.
pub type BlockNumber = u64;

pub type Signature = MultiSignature;

/// Some way of identifying an account on the chain. We intentionally make it equivalent
/// to the public key of our transaction signing scheme.
pub type AccountId = AccountId32;
pub type AssetId = AssetId32<PredefinedAssetId>;
type UncheckedExtrinsic = frame_system::mocking::MockUncheckedExtrinsic<Runtime>;
type Block = frame_system::mocking::MockBlock<Runtime>;

parameter_types! {
    pub const GetBaseAssetId: AssetId = XOR;
    pub const UnsignedPriority: u64 = 100;
    pub const EthNetworkId: <Runtime as Config>::NetworkId = 0;
}

pub type TestExtrinsic = UncheckedExtrinsic;

parameter_types! {
    pub const BlockHashCount: u64 = 250;
    pub const MaximumBlockWeight: Weight = Weight::from_parts(1024, 0);
    pub const MaximumBlockLength: u32 = 2 * 1024;
    pub const AvailableBlockRatio: Perbill = Perbill::from_percent(75);
    pub const ExistentialDeposit: u128 = 0;
    pub const RemovePendingOutgoingRequestsAfter: BlockNumber = 100;
    pub const TrackPendingIncomingRequestsAfter: (BlockNumber, u64) = (0, 0);
    pub const MaxRequestsPerQueueConst: u32 = 64;
    pub static MaxRequestsPerAccountConst: u32 = 3;
    /// Zero by default so existing worker tests sign on their first run.
    pub static OutgoingApprovalDelayMsConst: u64 = 0;
    pub const ReservedBridgeQueueSlotsConst: u32 = 4;
    pub const MaxPendingLoadIncomingRequestsPerAccountConst: u32 = 16;
}

impl pallet_balances::Config for Runtime {
    type AccountStore = System;
    type Balance = Balance;
    type DustRemoval = ();
    type DoneSlashHandler = ();
    type ExistentialDeposit = ExistentialDeposit;
    type FreezeIdentifier = ();
    type MaxFreezes = ();
    type MaxLocks = ();
    type MaxReserves = ();
    type RuntimeFreezeReason = ();
    type RuntimeHoldReason = ();
    type ReserveIdentifier = ();
    type RuntimeEvent = RuntimeEvent;
    type WeightInfo = ();
}

pub struct RemoveTemporaryPeerAccountId;
impl Get<Vec<(AccountId, H160)>> for RemoveTemporaryPeerAccountId {
    fn get() -> Vec<(AccountId, H160)> {
        vec![(
            AccountId32::new(hex!(
                "0000000000000000000000000000000000000000000000000000000000000001"
            )),
            H160(hex!("0000000000000000000000000000000000000001")),
        )]
    }
}

mock_assets_config!(Runtime);
mock_bridge_multisig_config!(Runtime);
mock_common_config!(Runtime);
mock_currencies_config!(Runtime);
mock_frame_system_config!(Runtime);
mock_permissions_config!(Runtime);
mock_tokens_config!(Runtime);

impl<T: SigningTypes> frame_system::offchain::SignMessage<T> for Runtime {
    type SignatureData = ();

    fn sign_message(&self, _message: &[u8]) -> Self::SignatureData {
        unimplemented!()
    }

    fn sign<TPayload, F>(&self, _f: F) -> Self::SignatureData
    where
        F: Fn(&Account<T>) -> TPayload,
        TPayload: frame_system::offchain::SignedPayload<T>,
    {
        unimplemented!()
    }
}

impl<LocalCall> frame_system::offchain::CreateSignedTransaction<LocalCall> for Runtime
where
    RuntimeCall: From<LocalCall>,
{
    fn create_signed_transaction<
        C: frame_system::offchain::AppCrypto<Self::Public, Self::Signature>,
    >(
        call: RuntimeCall,
        _public: <Signature as Verify>::Signer,
        account: <Runtime as frame_system::Config>::AccountId,
        _index: <Runtime as frame_system::Config>::Nonce,
    ) -> Option<Self::Extrinsic> {
        if !SIGNED_TRANSACTION_CREATION_RESULTS
            .with(|results| results.borrow_mut().pop_front().unwrap_or(true))
        {
            return None;
        }
        Some(TestExtrinsic::new_signed(call, account, (), ()))
    }
}

impl frame_system::offchain::SigningTypes for Runtime {
    type Public = <Signature as Verify>::Signer;
    type Signature = Signature;
}

impl<C> frame_system::offchain::CreateTransactionBase<C> for Runtime
where
    RuntimeCall: From<C>,
{
    type Extrinsic = TestExtrinsic;
    type RuntimeCall = RuntimeCall;
}

impl<LocalCall> frame_system::offchain::CreateBare<LocalCall> for Runtime
where
    RuntimeCall: From<LocalCall>,
{
    fn create_bare(call: RuntimeCall) -> Self::Extrinsic {
        TestExtrinsic::new_bare(call)
    }
}

parameter_types! {
    pub const GetBuyBackAssetId: AssetId = XST;
}

/// Used the compare the privilege of an origin inside the scheduler.
pub struct OriginPrivilegeCmp;

impl PrivilegeCmp<OriginCaller> for OriginPrivilegeCmp {
    fn cmp_privilege(left: &OriginCaller, right: &OriginCaller) -> Option<Ordering> {
        if left == right {
            return Some(Ordering::Equal);
        }

        match (left, right) {
            // Root is greater than anything.
            (OriginCaller::system(frame_system::RawOrigin::Root), _) => Some(Ordering::Greater),
            // For every other origin we don't care, as they are not used for `ScheduleOrigin`.
            _ => None,
        }
    }
}

impl pallet_sudo::Config for Runtime {
    type RuntimeCall = RuntimeCall;
    type RuntimeEvent = RuntimeEvent;
    type WeightInfo = ();
}

impl Config for Runtime {
    type RuntimeEvent = RuntimeEvent;
    type PeerId = crate::offchain::crypto::TestAuthId;
    type RuntimeCall = RuntimeCall;
    type NetworkId = u32;
    type GetEthNetworkId = EthNetworkId;
    type WeightInfo = ();
    type Mock = State;
    type WeightToFee = WeightToFixedFee;
    type MessageStatusNotifier = ();
    type BridgeAssetLockChecker = ();
    type IncomingAccountResolver = ();
    type AssetInfoProvider = assets::Pallet<Runtime>;
    type Denominator = TestDenominator;
    type MaxRequestsPerQueue = MaxRequestsPerQueueConst;
    type MaxRequestsPerAccount = MaxRequestsPerAccountConst;
    type OutgoingApprovalDelayMs = OutgoingApprovalDelayMsConst;
}

construct_runtime!(
    pub enum Runtime where
        Block = Block,
        NodeBlock = Block,
        UncheckedExtrinsic = UncheckedExtrinsic
    {
        System: frame_system::{Pallet, Call, Config<T>, Storage, Event<T>},
        Balances: pallet_balances::{Pallet, Call, Storage, Config<T>, Event<T>},
        Multisig: bridge_multisig::{Pallet, Call, Storage, Config<T>, Event<T>},
        Tokens: tokens::{Pallet, Call, Storage, Config<T>, Event<T>},
        Currencies: currencies::{Pallet, Call, Storage},
        Assets: assets::{Pallet, Call, Storage, Config<T>, Event<T>},
        Permissions: permissions::{Pallet, Call, Storage, Config<T>, Event<T>},
        Sudo: pallet_sudo::{Pallet, Call, Storage, Config<T>, Event<T>},
        EthBridge: eth_bridge::{Pallet, Call, Storage, Config<T>, Event<T>},
    }
);

pub type SubstrateAccountId = <<Signature as Verify>::Signer as IdentifyAccount>::AccountId;

pub trait Mock {
    fn on_request(pending_request: &http::PendingRequest, url: &str, body: Cow<'_, str>);
    fn should_fail_send_signed_transaction() -> bool;
}

thread_local! {
    pub static RESPONSES: RefCell<Vec<Option<(u16, Vec<u8>)>>> = const { RefCell::new(Vec::new()) };
    pub static OFFCHAIN_STATE: RefCell<Option<Arc<RwLock<OffchainState>>>> = const { RefCell::new(None) };
    pub static SHOULD_FAIL_SEND_SIGNED_TRANSACTION: RefCell<bool> = const { RefCell::new(false) };
    static HTTP_REQUEST_BODIES: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    static HTTP_RESPONSE_STATUSES: RefCell<BTreeMap<HttpRequestId, u16>> = const { RefCell::new(BTreeMap::new()) };
    static SIGNED_TRANSACTION_CREATION_RESULTS: RefCell<std::collections::VecDeque<bool>> = const { RefCell::new(std::collections::VecDeque::new()) };
    static HTTP_FAULT: RefCell<Option<HttpFault>> = const { RefCell::new(None) };
}

/// Fail at the real offchain externality boundary, before bridge error handling.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum HttpFault {
    Start,
    Deadline,
    ReadBody,
}

pub(crate) fn set_http_fault(fault: Option<HttpFault>) {
    HTTP_FAULT.with(|value| *value.borrow_mut() = fault);
}

pub(crate) fn set_signed_transaction_creation_results(results: &[bool]) {
    SIGNED_TRANSACTION_CREATION_RESULTS.with(|value| {
        *value.borrow_mut() = results.iter().copied().collect();
    });
}

fn push_response(data: Vec<u8>) {
    push_global_http_response(200, data);
}

pub(crate) fn push_global_http_response(status: u16, body: Vec<u8>) {
    RESPONSES.with(|ref_cell| {
        ref_cell.borrow_mut().push(Some((status, body)));
    });
}

/// Preserve the SDK's HTTP test behavior while allowing real non-200 responses.
/// `TestOffchainExt` otherwise hardcodes every completed response to HTTP 200.
struct HttpStatusOffchainExt(TestOffchainExt);

impl OffchainExternalities for HttpStatusOffchainExt {
    fn is_validator(&self) -> bool {
        self.0.is_validator()
    }

    fn network_state(&self) -> Result<OpaqueNetworkState, ()> {
        self.0.network_state()
    }

    fn timestamp(&mut self) -> Timestamp {
        self.0.timestamp()
    }

    fn sleep_until(&mut self, deadline: Timestamp) {
        self.0.sleep_until(deadline)
    }

    fn random_seed(&mut self) -> [u8; 32] {
        self.0.random_seed()
    }

    fn http_request_start(
        &mut self,
        method: &str,
        uri: &str,
        meta: &[u8],
    ) -> Result<HttpRequestId, ()> {
        if HTTP_FAULT.with(|fault| *fault.borrow() == Some(HttpFault::Start)) {
            return Err(());
        }
        let request_id = self.0.http_request_start(method, uri, meta)?;
        HTTP_RESPONSE_STATUSES.with(|statuses| statuses.borrow_mut().remove(&request_id));
        Ok(request_id)
    }

    fn http_request_add_header(
        &mut self,
        request_id: HttpRequestId,
        name: &str,
        value: &str,
    ) -> Result<(), ()> {
        self.0.http_request_add_header(request_id, name, value)
    }

    fn http_request_write_body(
        &mut self,
        request_id: HttpRequestId,
        chunk: &[u8],
        deadline: Option<Timestamp>,
    ) -> Result<(), HttpError> {
        self.0.http_request_write_body(request_id, chunk, deadline)
    }

    fn http_response_wait(
        &mut self,
        ids: &[HttpRequestId],
        deadline: Option<Timestamp>,
    ) -> Vec<HttpRequestStatus> {
        if HTTP_FAULT.with(|fault| *fault.borrow() == Some(HttpFault::Deadline)) {
            return vec![HttpRequestStatus::DeadlineReached; ids.len()];
        }
        let results = self.0.http_response_wait(ids, deadline);
        HTTP_RESPONSE_STATUSES.with(|statuses| {
            let statuses = statuses.borrow();
            ids.iter()
                .zip(results)
                .map(|(id, result)| match result {
                    HttpRequestStatus::Finished(code) => {
                        HttpRequestStatus::Finished(statuses.get(id).copied().unwrap_or(code))
                    }
                    result => result,
                })
                .collect()
        })
    }

    fn http_response_headers(&mut self, request_id: HttpRequestId) -> Vec<(Vec<u8>, Vec<u8>)> {
        self.0.http_response_headers(request_id)
    }

    fn http_response_read_body(
        &mut self,
        request_id: HttpRequestId,
        buffer: &mut [u8],
        deadline: Option<Timestamp>,
    ) -> Result<usize, HttpError> {
        if HTTP_FAULT.with(|fault| *fault.borrow() == Some(HttpFault::ReadBody)) {
            return Err(HttpError::IoError);
        }
        self.0.http_response_read_body(request_id, buffer, deadline)
    }

    fn set_authorized_nodes(&mut self, nodes: Vec<sp_core::OpaquePeerId>, authorized_only: bool) {
        self.0.set_authorized_nodes(nodes, authorized_only)
    }
}

fn json_rpc_response<T: Serialize>(value: T) -> jsonrpc_core::Response {
    use jsonrpc_core::{Output, Response, Success};
    Response::Single(Output::Success(Success {
        jsonrpc: Some(jsonrpc_core::Version::V2),
        result: serde_json::to_value(value).unwrap(),
        id: jsonrpc_core::Id::Num(0),
    }))
}

fn push_json_rpc_response<T: Serialize>(value: T) {
    let json_rpc_response = json_rpc_response(value);
    push_response(serde_json::to_vec(&json_rpc_response).unwrap());
}

pub(crate) fn receipt_for_log(log: &crate::types::Log) -> crate::types::TransactionReceipt {
    crate::types::TransactionReceipt {
        transaction_hash: log.transaction_hash.unwrap(),
        transaction_index: log.transaction_index.unwrap(),
        block_hash: log.block_hash,
        block_number: log.block_number,
        from: crate::types::H160::repeat_byte(1),
        to: Some(log.address),
        logs: vec![log.clone()],
        status: Some(1.into()),
        ..Default::default()
    }
}

pub(crate) fn push_global_json_rpc_response<T: Serialize>(value: T) {
    push_json_rpc_response(value);
}

pub(crate) fn push_global_raw_response(value: &[u8]) {
    push_response(value.to_vec());
}

pub(crate) fn push_global_http_failure() {
    RESPONSES.with(|responses| responses.borrow_mut().push(None));
}

pub(crate) fn mock_finalized_head(
    number: BlockNumber,
) -> crate::offchain::FinalizedHead<BlockNumber> {
    let hash = H256::from_low_u64_be(number);
    // Executive records the worker's known header hash before invoking the pallet hook.
    frame_system::BlockHash::<Runtime>::insert(number, hash);
    crate::offchain::FinalizedHead { number, hash }
}

pub struct State {
    pub networks: HashMap<u32, ExtendedNetworkConfig>,
    pub authority_account_id: AccountId32,
    pub pool_state: Arc<RwLock<PoolState>>,
    pub offchain_state: Arc<RwLock<OffchainState>>,
    responses: Vec<Option<(u16, Vec<u8>)>>,
}

impl Mock for State {
    fn on_request(pending_request: &http::PendingRequest, url: &str, body: Cow<'_, str>) {
        HTTP_REQUEST_BODIES.with(|requests| requests.borrow_mut().push(body.to_string()));
        OFFCHAIN_STATE.with(|oc_state_ref_cell| {
            RESPONSES.with(|ref_cell| {
                let oc_state_opt = oc_state_ref_cell.borrow();
                let mut offchain_state = oc_state_opt.as_ref().unwrap().write();
                let mut responses = ref_cell.borrow_mut();
                assert!(
                    !responses.is_empty(),
                    "expected response to {}:\n{}",
                    url,
                    body
                );
                let response = responses.remove(0);
                if let Some((status, response)) = response {
                    HTTP_RESPONSE_STATUSES.with(|statuses| {
                        statuses.borrow_mut().insert(pending_request.id, status);
                    });
                    offchain_state
                        .requests
                        .get_mut(&pending_request.id)
                        .unwrap()
                        .response = Some(response);
                } else {
                    // TestOffchainExt returns RequestStatus::Invalid when a pending request
                    // disappears, exercising the real HTTP wait -> HttpFetchingError path.
                    offchain_state.requests.remove(&pending_request.id);
                }
            });
        });
    }

    fn should_fail_send_signed_transaction() -> bool {
        SHOULD_FAIL_SEND_SIGNED_TRANSACTION.with(|x| *x.borrow())
    }
}

impl State {
    pub fn push_response_raw(&mut self, data: Vec<u8>) {
        self.push_http_response(200, data);
    }

    pub fn push_http_response(&mut self, status: u16, body: Vec<u8>) {
        self.responses.push(Some((status, body)));
    }

    pub fn push_http_failure(&mut self) {
        self.responses.push(None);
    }

    pub fn http_requests(&self) -> Vec<serde_json::Value> {
        HTTP_REQUEST_BODIES.with(|requests| {
            requests
                .borrow()
                .iter()
                .map(|body| serde_json::from_str(body).expect("valid JSON-RPC request"))
                .collect()
        })
    }

    pub fn push_response<T: Serialize>(&mut self, value: T) {
        let data = serde_json::to_vec(&json_rpc_response(value)).unwrap();
        self.push_response_raw(data);
    }

    fn run_next_offchain_inner(
        &mut self,
        sidechain_height: u64,
        finalized_thischain_height: BlockNumber,
        dispatch_txs: bool,
        via_hook: bool,
    ) {
        let sub_block_number = frame_system::Pallet::<Runtime>::block_number();
        let finalized_block_hash = mock_finalized_head(finalized_thischain_height).hash;
        // Thischain finalized head.
        push_json_rpc_response(finalized_block_hash);
        frame_system::Pallet::<Runtime>::set_block_number(sub_block_number + 1);
        // Thischain finalized header.
        push_json_rpc_response(SubstrateHeaderLimited {
            parent_hash: Default::default(),
            number: finalized_thischain_height.into(),
            state_root: Default::default(),
            extrinsics_root: Default::default(),
            digest: (),
        });
        // Thischain block.
        let from_block = self
            .storage_read::<BlockNumber>(STORAGE_SUB_TO_HANDLE_FROM_HEIGHT_KEY)
            .unwrap_or(finalized_thischain_height);
        let handle_count = if finalized_thischain_height < from_block {
            0
        } else {
            (finalized_thischain_height - from_block + 1)
                .min(SUBSTRATE_HANDLE_BLOCK_COUNT_PER_BLOCK as u64)
        };
        for _ in 0..handle_count {
            push_json_rpc_response(finalized_block_hash);
            push_json_rpc_response(SubstrateSignedBlockLimited {
                block: SubstrateBlockLimited {
                    header: SubstrateHeaderLimited {
                        parent_hash: Default::default(),
                        number: finalized_thischain_height.into(),
                        state_root: Default::default(),
                        extrinsics_root: Default::default(),
                        digest: (),
                    },
                    extrinsics: vec![],
                },
            });
        }
        // Sidechain height.
        push_json_rpc_response(U64::from(sidechain_height));

        let mut responses = Vec::new();
        std::mem::swap(&mut self.responses, &mut responses);
        for resp in responses {
            RESPONSES.with(|queued| queued.borrow_mut().push(resp));
        }
        let current_block_number = frame_system::Pallet::<Runtime>::block_number();
        if via_hook {
            <EthBridge as frame_support::traits::Hooks<BlockNumber>>::offchain_worker(
                current_block_number,
            );
        } else {
            EthBridge::offchain();
        }
        if dispatch_txs {
            self.dispatch_offchain_transactions();
        }
    }

    pub fn run_next_offchain_with_params(
        &mut self,
        sidechain_height: u64,
        finalized_thischain_height: BlockNumber,
        dispatch_txs: bool,
    ) {
        self.run_next_offchain_inner(
            sidechain_height,
            finalized_thischain_height,
            dispatch_txs,
            false,
        );
    }

    pub fn run_next_offchain_and_dispatch_txs(&mut self) {
        self.run_next_offchain_with_params(
            CONFIRMATION_INTERVAL,
            frame_system::Pallet::<Runtime>::block_number() + 1,
            true,
        );
    }

    pub fn run_next_offchain_worker_with_params(
        &mut self,
        sidechain_height: u64,
        finalized_thischain_height: BlockNumber,
        dispatch_txs: bool,
    ) {
        self.run_next_offchain_inner(
            sidechain_height,
            finalized_thischain_height,
            dispatch_txs,
            true,
        );
    }

    pub fn run_next_offchain_worker_and_dispatch_txs(&mut self) {
        self.run_next_offchain_worker_with_params(
            CONFIRMATION_INTERVAL,
            frame_system::Pallet::<Runtime>::block_number() + 1,
            true,
        );
    }

    fn dispatch_offchain_transactions(&self) {
        let mut txs = Vec::new();
        let mut guard = self.pool_state.write();
        std::mem::swap(&mut guard.transactions, &mut txs);
        for tx in txs {
            let e = TestExtrinsic::decode(&mut &*tx).unwrap();
            let Some((who, _, _)) = e.preamble.to_signed() else {
                continue;
            };
            let call = e.function;
            // In reality you would do `e.apply`, but this is a test. we assume we don't care
            // about validation etc.
            let origin = Some(who).into();
            if let Err(e) = call.dispatch_bypass_filter(origin) {
                eprintln!("call dispatch error {:?}", e);
            }
        }
    }

    pub fn storage_read_or_default<T: Decode + Default>(&self, key: &[u8]) -> T {
        self.storage_read(key).unwrap_or_default()
    }

    pub fn storage_read<T: Decode + Default>(&self, key: &[u8]) -> Option<T> {
        self.offchain_state
            .read()
            .persistent_storage
            .get(key)
            .and_then(|x| Decode::decode(&mut &x[..]).ok())
    }

    pub fn storage_remove(&self, key: &[u8]) {
        self.offchain_state
            .write()
            .persistent_storage
            .remove(b"", key);
    }

    pub fn pending_txs(&self) -> BTreeMap<H256, SignedTransactionData<Runtime>> {
        self.storage_read_or_default(STORAGE_PENDING_TRANSACTIONS_KEY)
    }

    pub fn failed_pending_txs(&self) -> BTreeMap<H256, SignedTransactionData<Runtime>> {
        self.storage_read_or_default(STORAGE_FAILED_PENDING_TRANSACTIONS_KEY)
    }

    pub fn substrate_to_handle_from_height(&self) -> BlockNumber {
        self.storage_read_or_default(STORAGE_SUB_TO_HANDLE_FROM_HEIGHT_KEY)
    }

    pub fn set_should_fail_send_signed_transactions(&self, flag: bool) {
        SHOULD_FAIL_SEND_SIGNED_TRANSACTION.with(|x| *x.borrow_mut() = flag);
    }
}

#[derive(Clone, Debug)]
pub struct ExtendedNetworkConfig {
    pub ocw_keypairs: Vec<(MultiSigner, AccountId32, [u8; 32])>,
    pub config: NetworkConfig<Runtime>,
}

pub struct ExtBuilder {
    pub networks: HashMap<u32, ExtendedNetworkConfig>,
    last_network_id: u32,
    root_account_id: AccountId32,
    authority_account: Option<AccountId32>,
    omit_authority_account: bool,
    seed_bridge_permissions: bool,
    endow_reserve_assets: bool,
}

impl Default for ExtBuilder {
    fn default() -> Self {
        let mut builder = Self {
            networks: Default::default(),
            last_network_id: Default::default(),
            root_account_id: get_account_id_from_seed::<sr25519::Public>("Alice"),
            authority_account: None,
            omit_authority_account: false,
            seed_bridge_permissions: false,
            endow_reserve_assets: true,
        };
        builder.add_network(
            vec![
                AssetConfig::Thischain { id: PSWAP.into() },
                AssetConfig::Sidechain {
                    id: XOR.into(),
                    sidechain_id: sp_core::H160::from_str(
                        "41fd72257597aa14c7231a7b1aaa29fce868f677",
                    )
                    .unwrap(),
                    owned: true,
                    precision: DEFAULT_BALANCE_PRECISION,
                },
                AssetConfig::Sidechain {
                    id: VAL.into(),
                    sidechain_id: sp_core::H160::from_str(
                        "3f9feac97e5feb15d8bf98042a9a01b515da3dfb",
                    )
                    .unwrap(),
                    owned: true,
                    precision: DEFAULT_BALANCE_PRECISION,
                },
            ],
            Some(vec![
                (XOR.into(), common::balance!(350000)),
                (VAL.into(), common::balance!(33900000)),
            ]),
            Some(4),
            Default::default(),
        );
        builder
    }
}

impl ExtBuilder {
    pub fn new() -> Self {
        Self {
            networks: Default::default(),
            last_network_id: Default::default(),
            root_account_id: get_account_id_from_seed::<sr25519::Public>("Alice"),
            authority_account: None,
            omit_authority_account: false,
            seed_bridge_permissions: false,
            endow_reserve_assets: true,
        }
    }

    pub fn with_authority_account(mut self, authority_account: AccountId32) -> Self {
        self.authority_account = Some(authority_account);
        self.omit_authority_account = false;
        self
    }

    pub fn without_authority_account(mut self) -> Self {
        self.omit_authority_account = true;
        self
    }

    pub fn with_preseeded_bridge_permissions(mut self) -> Self {
        self.seed_bridge_permissions = true;
        self
    }

    pub fn with_endowed_reserve_assets(mut self, endow_reserve_assets: bool) -> Self {
        self.endow_reserve_assets = endow_reserve_assets;
        self
    }

    pub fn add_currency(&mut self, network_id: u32, currency: AssetConfig<AssetId>) {
        self.networks
            .get_mut(&network_id)
            .unwrap()
            .config
            .assets
            .push(currency);
    }

    pub fn add_network(
        &mut self,
        assets: Vec<AssetConfig<AssetId>>,
        reserves: Option<Vec<(AssetId, Balance)>>,
        peers_num: Option<usize>,
        contract_address: H160,
    ) -> u32 {
        let net_id = self.last_network_id;
        let multisig_account_id = bridge_multisig::Pallet::<Runtime>::multi_account_id(
            &self.root_account_id,
            1,
            net_id as u64 + 10,
        );
        let peers_keys = gen_peers_keys(&format!("OCW{}", net_id), peers_num.unwrap_or(4));
        self.networks.insert(
            net_id,
            ExtendedNetworkConfig {
                config: NetworkConfig {
                    initial_peers: peers_keys.iter().map(|(_, id, _)| id).cloned().collect(),
                    bridge_account_id: multisig_account_id.clone(),
                    assets,
                    bridge_contract_address: contract_address,
                    reserves: reserves.unwrap_or_default(),
                },
                ocw_keypairs: peers_keys,
            },
        );
        self.last_network_id += 1;
        net_id
    }

    pub fn build(self) -> (TestExternalities, State) {
        static TEST_LOGGER: std::sync::Once = std::sync::Once::new();
        TEST_LOGGER.call_once(|| {
            let _ = env_logger::Builder::new()
                .filter_level(frame_support::__private::log::LevelFilter::Trace)
                .is_test(true)
                .try_init();
        });
        MaxRequestsPerAccountConst::set(3);
        OutgoingApprovalDelayMsConst::set(0);
        set_http_fault(None);
        set_signed_transaction_creation_results(&[]);
        RESPONSES.with(|responses| responses.borrow_mut().clear());
        HTTP_REQUEST_BODIES.with(|requests| requests.borrow_mut().clear());
        HTTP_RESPONSE_STATUSES.with(|statuses| statuses.borrow_mut().clear());
        let (offchain, offchain_state) = TestOffchainExt::new();
        let (pool, pool_state) = TestTransactionPoolExt::new();
        let default_authority_account_id =
            bridge_multisig::Pallet::<Runtime>::multi_account_id(&self.root_account_id, 1, 0);
        let authority_account_id = self
            .authority_account
            .clone()
            .unwrap_or_else(|| default_authority_account_id.clone());

        let mut bridge_accounts = Vec::new();
        let mut bridge_network_configs = Vec::new();
        let mut endowed_accounts: Vec<(_, AssetId, _)> = Vec::new();
        let network_ids: Vec<_> = self.networks.iter().map(|(id, _)| *id).collect();
        let mut networks: Vec<_> = self.networks.clone().into_iter().collect();
        networks.sort_by(|(x, _), (y, _)| x.cmp(y));
        let mut offchain_guard = offchain.0.write();
        let offchain_storage = &mut offchain_guard.persistent_storage;
        for (net_id, ext_network) in networks {
            let key = format!("{}-{:?}", STORAGE_ETH_NODE_PARAMS, net_id);
            offchain_storage.set(
                b"",
                key.as_bytes(),
                &NodeParams {
                    url: "http://eth.node".to_string(),
                    credentials: None,
                }
                .encode(),
            );
            bridge_network_configs.push(ext_network.config.clone());
            endowed_accounts.extend(ext_network.config.assets.iter().map(|asset_config| {
                (
                    ext_network.config.bridge_account_id.clone(),
                    asset_config.asset_id().clone(),
                    0,
                )
            }));
            if self.endow_reserve_assets {
                endowed_accounts.extend(ext_network.config.reserves.iter().cloned().map(
                    |(asset_id, _balance)| {
                        (ext_network.config.bridge_account_id.clone(), asset_id, 0)
                    },
                ));
            }
            bridge_accounts.push((
                ext_network.config.bridge_account_id.clone(),
                bridge_multisig::MultisigAccount::new(
                    ext_network
                        .ocw_keypairs
                        .iter()
                        .map(|x| x.1.clone())
                        .collect(),
                ),
            ));
        }
        offchain_storage.set(b"", STORAGE_NETWORK_IDS_KEY, &network_ids.encode());
        offchain_storage.set(
            b"",
            STORAGE_SUB_NODE_URL_KEY,
            &String::from("http://sub.node").encode(),
        );
        let ocw_keys = &self.networks[&0].ocw_keypairs[0];
        let ocw_marker = match &ocw_keys.0 {
            MultiSigner::Ecdsa(pubkey) => pubkey.0.to_vec(),
            _ => unreachable!("only ecdsa bridge peers are expected in tests"),
        };
        offchain_storage.set(b"", crate::STORAGE_LIVE_SIGNING_GUARD_KEY, &[1]);
        offchain_storage.set(b"", crate::STORAGE_SERIAL_SIGNING_GUARD_KEY, &[1]);
        offchain_storage.set(b"", STORAGE_PEER_MARKER_KEY, &ocw_marker.encode());
        // Keep legacy key populated for backward-compatibility paths.
        offchain_storage.set(b"", STORAGE_PEER_SECRET_KEY, &ocw_marker.encode());
        drop(offchain_guard);
        let key_store = MemoryKeystore::new();
        key_store
            .insert(
                crate::KEY_TYPE,
                &format!("0x{}", ocw_keys.2.to_hex::<String>()),
                ocw_keys.0.as_ref(),
            )
            .unwrap();

        // pallet_balances and orml_tokens no longer accept duplicate elements.
        let mut unique_endowed_accounts: Vec<(_, AssetId, _)> = Vec::new();
        for acc in endowed_accounts {
            if let Some(unique_acc) = unique_endowed_accounts.iter_mut().find(|a| a.1 == acc.1) {
                unique_acc.2 += acc.2;
            } else {
                unique_endowed_accounts.push(acc);
            }
        }
        let endowed_accounts = unique_endowed_accounts;

        let endowed_assets: BTreeSet<_> = endowed_accounts
            .iter()
            .map(|x| {
                (
                    x.1,
                    self.root_account_id.clone(),
                    AssetSymbol(b"T".to_vec()),
                    AssetName(b"T".to_vec()),
                    DEFAULT_BALANCE_PRECISION,
                    Balance::from(0u32),
                    true,
                    None,
                    None,
                )
            })
            .collect();

        let mut storage = frame_system::GenesisConfig::<Runtime>::default()
            .build_storage()
            .unwrap();

        let mut balances: Vec<_> = endowed_accounts
            .iter()
            .map(|(acc, ..)| acc)
            .chain(vec![&self.root_account_id, &authority_account_id])
            .map(|x| (x.clone(), Balance::from(0u32)))
            .collect();
        balances.extend(bridge_accounts.iter().map(|(acc, _)| (acc.clone(), 0)));
        for (_net_id, ext_network) in &self.networks {
            balances.extend(ext_network.ocw_keypairs.iter().map(|x| (x.1.clone(), 0)));
        }
        balances.sort_by_key(|x| x.0.clone());
        balances.dedup_by_key(|x| x.0.clone());
        BalancesConfig {
            balances,
            dev_accounts: Default::default(),
        }
        .assimilate_storage(&mut storage)
        .unwrap();

        if !endowed_accounts.is_empty() {
            SudoConfig {
                key: Some(endowed_accounts[0].0.clone()),
            }
            .assimilate_storage(&mut storage)
            .unwrap();
        }

        let mut initial_permission_owners = vec![];
        let mut initial_permissions = Vec::new();
        if self.seed_bridge_permissions {
            for (bridge_account_id, _) in &bridge_accounts {
                initial_permission_owners.push((
                    MINT,
                    Scope::Unlimited,
                    vec![bridge_account_id.clone()],
                ));
                initial_permission_owners.push((
                    BURN,
                    Scope::Unlimited,
                    vec![bridge_account_id.clone()],
                ));
                initial_permissions.push((
                    bridge_account_id.clone(),
                    Scope::Unlimited,
                    vec![MINT, BURN],
                ));
            }
        }

        MultisigConfig {
            accounts: bridge_accounts,
        }
        .assimilate_storage(&mut storage)
        .unwrap();

        PermissionsConfig {
            initial_permission_owners,
            initial_permissions,
        }
        .assimilate_storage(&mut storage)
        .unwrap();

        TokensConfig {
            balances: endowed_accounts.clone(),
        }
        .assimilate_storage(&mut storage)
        .unwrap();

        AssetsConfig {
            endowed_assets: endowed_assets.into_iter().collect(),
            regulated_assets: Default::default(),
            sbt_assets: Default::default(),
        }
        .assimilate_storage(&mut storage)
        .unwrap();

        EthBridgeConfig {
            networks: bridge_network_configs,
            authority_account: if self.omit_authority_account {
                None
            } else {
                Some(authority_account_id.clone())
            },
            val_master_contract_address: sp_core::H160::from_str(
                "47e229aa491763038f6a505b4f85d8eb463f0962",
            )
            .unwrap(),
            xor_master_contract_address: sp_core::H160::from_str(
                "12c6a709925783f49fcca0b398d13b0d597e6e1c",
            )
            .unwrap(),
        }
        .assimilate_storage(&mut storage)
        .unwrap();
        let mut t = TestExternalities::from(storage);
        t.register_extension(OffchainDbExt::new(offchain.clone()));
        t.register_extension(OffchainWorkerExt::new(HttpStatusOffchainExt(offchain)));
        t.register_extension(TransactionPoolExt::new(pool));
        t.register_extension(KeystoreExt::new(key_store));
        t.execute_with(|| {
            System::set_block_number(1);
        });

        let state = State {
            networks: self.networks,
            authority_account_id,
            pool_state,
            offchain_state,
            responses: vec![],
        };
        OFFCHAIN_STATE.with(|x| *x.borrow_mut() = Some(state.offchain_state.clone()));
        state.set_should_fail_send_signed_transactions(false);
        (t, state)
    }
}

pub fn get_from_seed<TPublic: Public>(seed: &str) -> <TPublic::Pair as Pair>::Public {
    TPublic::Pair::from_string(&format!("//{}", seed), None)
        .expect("static values are valid; qed")
        .public()
}

pub type AccountPublic = <Signature as Verify>::Signer;

/// Helper function to generate an account ID from seed
pub fn get_account_id_from_seed<TPublic: Public>(seed: &str) -> SubstrateAccountId
where
    AccountPublic: From<<TPublic::Pair as Pair>::Public>,
{
    AccountPublic::from(get_from_seed::<TPublic>(seed)).into_account()
}

pub fn gen_peers_keys(
    prefix: &str,
    peers_num: usize,
) -> Vec<(AccountPublic, AccountId32, [u8; 32])> {
    (0..peers_num)
        .map(|i| {
            let kp = ecdsa::Pair::from_string(&format!("//{}{}", prefix, i), None).unwrap();
            let signer = AccountPublic::from(kp.public());
            (signer.clone(), signer.into_account(), kp.seed())
        })
        .collect()
}
