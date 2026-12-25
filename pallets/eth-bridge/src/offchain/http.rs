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

use crate::jsonrpc::Params;
#[cfg(test)]
use crate::tests::mock::Mock;
use crate::types::{
    BlockNumber, Bytes, CallRequest, FilterBuilder, Log, SubstrateBlockLimited, Transaction,
    TransactionReceipt,
};
use crate::util::serialize;
use crate::{
    types, BridgeContractAddress, Config, Error, NodeParams, Pallet, DEPOSIT_TOPIC,
    HTTP_REQUEST_TIMEOUT_SECS, STORAGE_ETH_NODE_PARAMS, STORAGE_SUB_NODE_URL_KEY, SUB_NODE_URL,
    WITHDRAWAL_TOPIC,
};
use alloc::borrow::ToOwned;
use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use codec::{DecodeAll, Encode};
use frame_support::__private::log::{error, trace, warn};
use frame_support::fail;
use frame_support::sp_runtime::offchain as rt_offchain;
use frame_support::sp_runtime::offchain::storage::StorageValueRef;
use frame_support::traits::Get;
use frame_system::offchain::CreateSignedTransaction;
use hex_literal::hex;
use serde::de::{IgnoredAny, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{value::RawValue, Value};
use sp_core::{H160, H256};
use sp_std::convert::TryInto;

const MAX_HTTP_RESPONSE_BYTES: usize = 1024 * 1024;
// A 7 MiB Substrate block expands to almost 14 MiB when its extrinsics are JSON hex strings.
// Ethereum blocks can likewise produce multi-megabyte transaction, receipt, and log responses.
pub(crate) const MAX_LARGE_JSON_RPC_RESPONSE_BYTES: usize = 16 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(bound(deserialize = "O: Deserialize<'de>"))]
struct TypedJsonRpcResponse<O> {
    id: jsonrpc::Id,
    #[serde(default)]
    result: TypedJsonRpcResult<O>,
    #[serde(default)]
    error: Option<TypedJsonRpcError>,
}

#[derive(Debug, Deserialize)]
struct TypedJsonRpcError {
    code: i64,
    message: String,
}

enum TypedJsonRpcResult<O> {
    Missing,
    Present(Option<O>),
}

impl<O> Default for TypedJsonRpcResult<O> {
    fn default() -> Self {
        Self::Missing
    }
}

impl<'de, O: Deserialize<'de>> Deserialize<'de> for TypedJsonRpcResult<O> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Option::<O>::deserialize(deserializer).map(Self::Present)
    }
}

const MAX_DISCOVERY_REPAIRS: usize = 4;

enum DiscoveryPage {
    Rows {
        logs: Vec<Log>,
        repairs: Vec<(usize, Box<RawValue>)>,
    },
    TooManyRepairs,
}

impl<'de> Deserialize<'de> for DiscoveryPage {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct PageVisitor;
        impl<'de> Visitor<'de> for PageVisitor {
            type Value = DiscoveryPage;
            fn expecting(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                f.write_str("an array of discovery logs")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut logs = Vec::new();
                let mut repairs = Vec::new();
                // Borrow each wire row and retain raw JSON only when its typed log needs repair.
                while let Some(raw) = seq.next_element::<&'de RawValue>()? {
                    match serde_json::from_str(raw.get()) {
                        Ok(log) => logs.push(log),
                        Err(_) => {
                            if repairs.len() == MAX_DISCOVERY_REPAIRS {
                                // Consume the rest without allocating one large Log per malformed token.
                                while seq.next_element::<IgnoredAny>()?.is_some() {}
                                return Ok(DiscoveryPage::TooManyRepairs);
                            }
                            repairs.push((logs.len(), raw.to_owned()));
                            logs.push(Log::default());
                        }
                    }
                }
                Ok(DiscoveryPage::Rows { logs, repairs })
            }
        }
        deserializer.deserialize_seq(PageVisitor)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DiscoveryAnchor<'a> {
    block_number: types::U64,
    block_hash: types::H256,
    transaction_hash: types::H256,
    transaction_index: types::Index,
    log_index: types::U256,
    #[serde(borrow)]
    address: Option<&'a RawValue>,
    #[serde(borrow)]
    data: Option<&'a RawValue>,
    #[serde(borrow)]
    topics: Option<&'a RawValue>,
    #[serde(borrow)]
    removed: Option<&'a RawValue>,
    #[serde(borrow)]
    log_type: Option<&'a RawValue>,
}

fn discovery_hint_agrees<T: for<'de> Deserialize<'de> + PartialEq>(
    hint: Option<&RawValue>,
    expected: &T,
) -> bool {
    hint.and_then(|raw| serde_json::from_str::<T>(raw.get()).ok())
        .is_none_or(|value| value == *expected)
}

// EVM LOG0 through LOG4 encode at most four topics. Decode exactly that many
// borrowed tokens so even a malformed topic array has bounded memory cost.
fn discovery_topics_agree(hint: Option<&RawValue>, topics: &[types::H256]) -> bool {
    let Some(array) = hint.filter(|raw| raw.get().starts_with('[')) else {
        return true;
    };
    fn matches<'a, const N: usize>(array: &'a RawValue, topics: &[types::H256]) -> bool
    where
        [&'a RawValue; N]: Deserialize<'a>,
    {
        serde_json::from_str::<[&RawValue; N]>(array.get()).is_ok_and(|items| {
            items
                .into_iter()
                .zip(topics)
                .all(|(raw, topic)| discovery_hint_agrees(Some(raw), topic))
        })
    }
    match topics.len() {
        0 => matches::<0>(array, topics),
        1 => matches::<1>(array, topics),
        2 => matches::<2>(array, topics),
        3 => matches::<3>(array, topics),
        4 => matches::<4>(array, topics),
        _ => false,
    }
}

impl<T: Config> Pallet<T> {
    fn is_log_query_limit_error(error: &TypedJsonRpcError) -> bool {
        // Providers also use -32005 for rate limits and exhausted account quotas.
        // Only an explicit result-size or block-range message warrants smaller scans.
        let message = error.message.to_ascii_lowercase();
        let known_limit_message = [
            "too many results",
            "query returned more than",
            "response size exceeded",
            "response too large",
            "block range is too wide",
            "block range too wide",
            "logs count exceeds the limit",
            "block range limit exceeded",
        ]
        .iter()
        .any(|fragment| message.contains(fragment));
        known_limit_message
            || (message.contains("limited to a")
                && (message.contains("block") || message.contains("log")))
    }

    fn decode_eth_call_bool(result: Bytes) -> Result<bool, Error<T>> {
        const ABI_WORD_BYTES: usize = 32;

        if result.0.len() != ABI_WORD_BYTES
            || result.0[..ABI_WORD_BYTES - 1].iter().any(|byte| *byte != 0)
        {
            return Err(Error::<T>::FailedToLoadIsUsed);
        }

        match result.0[ABI_WORD_BYTES - 1] {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(Error::<T>::FailedToLoadIsUsed),
        }
    }

    /// Makes off-chain HTTP request.
    pub fn http_request(
        url: &str,
        body: Vec<u8>,
        headers: &[(&'static str, String)],
        max_response_bytes: usize,
    ) -> Result<Vec<u8>, Error<T>> {
        Self::http_request_with_log_limits(url, body, headers, max_response_bytes, false)
    }

    fn http_request_with_log_limits(
        url: &str,
        body: Vec<u8>,
        headers: &[(&'static str, String)],
        max_response_bytes: usize,
        reduce_log_range_on_413: bool,
    ) -> Result<Vec<u8>, Error<T>> {
        // Provider URLs can contain API keys in their path, query, or user info.
        // Keep endpoint credentials out of logs even when trace logging is enabled.
        trace!("Sending off-chain HTTP request");
        let mut request = rt_offchain::http::Request::post(url, vec![body.clone()]);
        let timeout = sp_io::offchain::timestamp().add(rt_offchain::Duration::from_millis(
            HTTP_REQUEST_TIMEOUT_SECS * 1000,
        ));
        for (key, value) in headers {
            request = request.add_header(*key, &*value);
        }
        #[allow(unused_mut)]
        let mut pending = request.deadline(timeout).send().map_err(|e| {
            error!("Failed to send a request {:?}", e);
            <Error<T>>::HttpFetchingError
        })?;
        #[cfg(test)]
        T::Mock::on_request(&mut pending, url, String::from_utf8_lossy(&body));
        let response = pending
            .try_wait(timeout)
            .map_err(|e| {
                error!("Failed to get a response: {:?}", e);
                <Error<T>>::HttpFetchingError
            })?
            .map_err(|e| {
                error!("Failed to get a response: {:?}", e);
                <Error<T>>::HttpFetchingError
            })?;
        if response.code != 200 {
            error!("Unexpected http request status code: {}", response.code);
            // Some providers reject oversized eth_getLogs block ranges with HTTP 413.
            // Let the existing scanner reduce that range without advancing its cursor.
            // Other methods and statuses retain their normal HTTP retry behavior.
            if response.code == 413 && reduce_log_range_on_413 {
                return Err(<Error<T>>::HttpResponseTooLarge);
            }
            return Err(<Error<T>>::HttpFetchingError);
        }
        let mut body = response.body();
        body.deadline(timeout);
        let mut resp = Vec::new();
        while let Some(byte) = body.next() {
            if resp.len() >= max_response_bytes {
                warn!(
                    "HTTP response exceeded maximum size: {} bytes",
                    max_response_bytes
                );
                return Err(<Error<T>>::HttpResponseTooLarge);
            }
            resp.push(byte);
        }
        if let Some(error) = body.error() {
            error!("Failed to read response body: {:?}", error);
            return Err(<Error<T>>::HttpFetchingError);
        }
        Ok(resp)
    }

    /// Makes JSON-RPC request.
    pub fn json_rpc_request<I: Serialize, O: for<'de> Deserialize<'de>>(
        url: &str,
        id: u64,
        method: &str,
        params: &I,
        headers: &[(&'static str, String)],
    ) -> Result<O, Error<T>> {
        trace!("Sending JSON-RPC request: method={}, id={}", method, id);
        let params = match serialize(params) {
            Value::Null => Params::None,
            Value::Array(v) => Params::Array(v),
            Value::Object(v) => Params::Map(v),
            _ => {
                error!("json_rpc_request: got invalid params");
                fail!(Error::<T>::JsonSerializationError);
            }
        };

        let max_response_bytes = match method {
            "chain_getBlock"
            | "eth_getLogs"
            | "eth_getTransactionByHash"
            | "eth_getTransactionByBlockHashAndIndex"
            | "eth_getTransactionReceipt" => MAX_LARGE_JSON_RPC_RESPONSE_BYTES,
            _ => MAX_HTTP_RESPONSE_BYTES,
        };

        let raw_response = Self::http_request_with_log_limits(
            url,
            serde_json::to_vec(&jsonrpc::Request::Single(jsonrpc::Call::MethodCall(
                jsonrpc::MethodCall {
                    jsonrpc: Some(jsonrpc::Version::V2),
                    method: method.into(),
                    params,
                    id: jsonrpc::Id::Num(id as u64),
                },
            )))
            .map_err(|_| Error::<T>::JsonSerializationError)?,
            &headers,
            max_response_bytes,
            method == "eth_getLogs",
        )
        .and_then(|x| {
            String::from_utf8(x).map_err(|e| {
                error!("json_rpc_request: from utf8 failed, {}", e);
                Error::<T>::HttpFetchingError
            })
        })?;
        let response =
            serde_json::from_str::<TypedJsonRpcResponse<O>>(&raw_response).map_err(|e| {
                error!("json_rpc_request: typed response decoding failed, {}", e);
                Error::<T>::JsonDeserializationError
            })?;
        frame_support::ensure!(
            response.id == jsonrpc::Id::Num(id),
            Error::<T>::JsonDeserializationError
        );
        match (response.result, response.error) {
            (TypedJsonRpcResult::Present(Some(result)), None) => Ok(result),
            (TypedJsonRpcResult::Present(None), None) => Err(Error::<T>::FailedToLoadTransaction),
            (TypedJsonRpcResult::Missing, Some(rpc_error)) => {
                error!(
                    "json_rpc_request: request failed: code={}, message={:?}",
                    rpc_error.code, rpc_error.message
                );
                if method == "eth_getLogs" && Self::is_log_query_limit_error(&rpc_error) {
                    Err(Error::<T>::HttpResponseTooLarge)
                } else {
                    Err(Error::<T>::JsonDeserializationError)
                }
            }
            _ => {
                error!("json_rpc_request: response must contain exactly one of result or error");
                Err(Error::<T>::JsonDeserializationError)
            }
        }
    }

    /// Makes request to a Sidechain node. The node URL and credentials are stored in the local
    /// storage.
    pub fn eth_json_rpc_request<I: Serialize, O: for<'de> Deserialize<'de>>(
        method: &str,
        params: &I,
        network_id: T::NetworkId,
    ) -> Result<O, Error<T>> {
        let string = format!("{}-{:?}", STORAGE_ETH_NODE_PARAMS, network_id);
        let s_node_params = StorageValueRef::persistent(string.as_bytes());
        let node_params = match s_node_params.get::<NodeParams>().ok().flatten() {
            Some(v) => v,
            None => {
                warn!("Failed to make JSON-RPC request, make sure to set node parameters.");
                fail!(Error::<T>::FailedToLoadSidechainNodeParams);
            }
        };
        let mut headers: Vec<(_, String)> = vec![("content-type", "application/json".into())];
        if let Some(node_credentials) = node_params.credentials {
            headers.push(("Authorization", node_credentials));
        }
        Self::json_rpc_request(&node_params.url, 0, method, params, &headers)
    }

    /// Makes request to the local node. The node URL is stored in the local storage.
    pub fn substrate_json_rpc_request<I: Serialize, O: for<'de> Deserialize<'de>>(
        method: &str,
        params: &I,
    ) -> Result<O, Error<T>> {
        let s_node_url = StorageValueRef::persistent(STORAGE_SUB_NODE_URL_KEY);
        let node_url = s_node_url
            .get::<String>()
            .ok()
            .flatten()
            .unwrap_or_else(|| SUB_NODE_URL.into());
        let headers: Vec<(_, String)> = vec![("content-type", "application/json".into())];

        Self::json_rpc_request(&node_url, 0, method, params, &headers)
    }

    pub(crate) fn confirmed_val_master_block(
        network: T::NetworkId,
    ) -> Result<BlockNumber, Error<T>> {
        let height = Self::load_current_height(network)?
            .checked_sub(crate::CONFIRMATION_INTERVAL)
            .ok_or(Error::<T>::FinalizedApprovalUnavailable)?;
        Ok(BlockNumber::from(height))
    }

    /// Pin both state reads to the same canonical Ethereum block hash (EIP-1898).
    pub(crate) fn verify_val_master_at(
        network: T::NetworkId,
        block: BlockNumber,
    ) -> Result<(), Error<T>> {
        Self::verify_val_master_block(network, block, None)
    }

    pub(crate) fn verify_val_master_block(
        network: T::NetworkId,
        block: BlockNumber,
        expected: Option<types::H256>,
    ) -> Result<(), Error<T>> {
        Self::verified_val_master_hash(network, block, expected).map(|_| ())
    }

    pub(crate) fn verified_val_master_hash(
        network: T::NetworkId,
        block: BlockNumber,
        expected: Option<types::H256>,
    ) -> Result<types::H256, Error<T>> {
        let domain = Self::active_val_master_domain()?;
        Self::verified_val_master_hash_for_domain(network, block, expected, &domain)
    }

    pub(crate) fn verified_val_master_hash_for_domain(
        network: T::NetworkId,
        block: BlockNumber,
        expected: Option<types::H256>,
        domain: &crate::ValMasterDomain,
    ) -> Result<types::H256, Error<T>> {
        Self::validate_val_master_domain(domain)?;
        let (block_hash, implementation, code_hash) =
            Self::observed_val_master_at(network, block, expected, domain.master)?;
        frame_support::ensure!(
            implementation == domain.implementation && code_hash == domain.runtime_code_hash,
            Error::<T>::FinalizedApprovalUnavailable
        );
        Ok(block_hash)
    }

    pub(crate) fn observed_val_master_at(
        network: T::NetworkId,
        block: BlockNumber,
        expected: Option<types::H256>,
        master: H160,
    ) -> Result<(types::H256, H160, H256), Error<T>> {
        #[derive(Deserialize)]
        struct Header {
            hash: types::H256,
            number: types::U64,
        }
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct CanonicalBlock {
            block_hash: types::H256,
            require_canonical: bool,
        }
        let BlockNumber::Number(number) = block else {
            return Err(Error::<T>::FinalizedApprovalUnavailable);
        };
        let rpc = Error::<T>::FinalizedApprovalUnavailable;
        frame_support::ensure!(
            master == crate::val_master::VAL_MASTER_PROXY
                && master == Self::val_master_contract_address()
                && master != Self::xor_master_contract_address(),
            rpc
        );
        frame_support::ensure!(network == T::GetEthNetworkId::get(), rpc);
        let chain: types::U64 =
            Self::eth_json_rpc_request("eth_chainId", &Vec::<u8>::new(), network)?;
        frame_support::ensure!(chain.as_u64() == 1, rpc);
        let header: Header =
            Self::eth_json_rpc_request("eth_getBlockByNumber", &(block, false), network)?;
        frame_support::ensure!(
            header.number == number
                && !header.hash.is_zero()
                && expected.is_none_or(|h| h == header.hash),
            rpc
        );
        let at = CanonicalBlock {
            block_hash: header.hash,
            require_canonical: true,
        };
        let slot = types::H256(hex_literal::hex!(
            "e84b754805c0b529c1ebb3b9972b2564544c206b18645a0d8c778fece9059869"
        ));
        let word: types::H256 = Self::eth_json_rpc_request(
            "eth_getStorageAt",
            &(types::H160(master.0), slot, &at),
            network,
        )?;
        let implementation = H160::from_slice(&word.0[12..]);
        frame_support::ensure!(
            word.0[..12] == [0u8; 12] && !implementation.is_zero() && implementation != master,
            rpc
        );
        let code: types::Bytes = Self::eth_json_rpc_request(
            "eth_getCode",
            &(types::H160(implementation.0), at),
            network,
        )?;
        frame_support::ensure!(!code.0.is_empty(), rpc);
        Ok((
            header.hash,
            implementation,
            H256(sp_io::hashing::keccak_256(&code.0)),
        ))
    }

    /// Check used(bytes32) on the same canonical hash as both implementation
    /// checks. A retired authorization additionally needs a finalized,
    /// post-upgrade anchor at which the request was unused.
    pub(crate) fn check_val_reapproval_anchor(
        network: T::NetworkId,
        hash: H256,
        confirmed: BlockNumber,
    ) -> Result<(), Error<T>> {
        #[derive(Deserialize)]
        struct Finalized {
            number: types::U64,
            hash: types::H256,
        }
        let BlockNumber::Number(number) = confirmed else {
            return Err(Error::<T>::FinalizedApprovalUnavailable);
        };
        let proxy = types::H160(Self::active_val_master_domain()?.master.0);
        let check_unused = |height, expected| {
            let block_hash = Self::verified_val_master_hash(network, height, expected)?;
            let at = serde_json::json!({"blockHash":block_hash,"requireCanonical":true});
            frame_support::ensure!(
                !Self::load_contract_used(hash, network, proxy, at)?,
                Error::<T>::RequestIsNotReady
            );
            Ok::<_, Error<T>>(block_hash)
        };
        let current = check_unused(confirmed, None)?;
        if let Some(record) = crate::ReauthorizedValWithdrawals::<T>::get(hash) {
            let anchor = types::H256(record.ethereum_hash.0);
            let finalized: Finalized =
                Self::eth_json_rpc_request("eth_getBlockByNumber", &("finalized", false), network)?;
            frame_support::ensure!(
                !finalized.hash.is_zero()
                    && record.ethereum_height <= number.as_u64()
                    && record.ethereum_height <= finalized.number.as_u64()
                    && (finalized.number != number || finalized.hash == current)
                    && (finalized.number.as_u64() != record.ethereum_height
                        || finalized.hash == anchor),
                Error::<T>::FinalizedApprovalUnavailable
            );
            if record.ethereum_height == number.as_u64() {
                frame_support::ensure!(current == anchor, Error::<T>::FinalizedApprovalUnavailable);
            } else {
                check_unused(BlockNumber::from(record.ethereum_height), Some(anchor))?;
            }
        }
        Ok(())
    }

    /// Queries Sidechain's contract variable `used`.
    pub fn load_is_used(hash: H256, network_id: T::NetworkId) -> Result<bool, Error<T>> {
        let contract_address = types::H160(BridgeContractAddress::<T>::get(network_id).0);
        let contracts = if network_id == T::GetEthNetworkId::get() {
            vec![
                contract_address,
                types::H160(Self::val_master_contract_address().0),
            ]
        } else {
            vec![contract_address]
        };
        for contract in contracts {
            let is_used =
                Self::load_contract_used(hash, network_id, contract, BlockNumber::Latest)?;
            if is_used {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Read settlement at the block whose confirmation depth the worker is checking.
    pub(crate) fn load_is_used_at(
        hash: H256,
        network_id: T::NetworkId,
        block: BlockNumber,
    ) -> Result<bool, Error<T>> {
        use crate::requests::{OffchainRequest, OutgoingRequest};
        let Some(OffchainRequest::Outgoing(request, _)) =
            crate::Requests::<T>::get(network_id, hash)
        else {
            return Err(Error::<T>::UnknownRequest);
        };
        let legacy = match request {
            OutgoingRequest::Transfer(transfer) => transfer.uses_legacy_master_contract_path(),
            OutgoingRequest::AddPeerCompat(_) | OutgoingRequest::RemovePeerCompat(_) => true,
            _ => false,
        };
        let contract = if legacy {
            Self::val_master_contract_address()
        } else {
            Self::bridge_contract_address(network_id)
        };
        Self::load_contract_used(hash, network_id, types::H160(contract.0), block)
    }

    /// Bind used(bytes32) to the canonical state of the named block (EIP-1898).
    pub(super) fn contract_used_at_hash(
        operation: H256,
        network: T::NetworkId,
        contract: H160,
        block_hash: types::H256,
    ) -> Result<bool, Error<T>> {
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct CanonicalBlock {
            block_hash: types::H256,
            require_canonical: bool,
        }
        frame_support::ensure!(
            !contract.is_zero() && !block_hash.is_zero(),
            Error::<T>::FinalizedApprovalUnavailable
        );
        Self::load_contract_used(
            operation,
            network,
            types::H160(contract.0),
            CanonicalBlock {
                block_hash,
                require_canonical: true,
            },
        )
    }

    fn load_contract_used(
        hash: H256,
        network_id: T::NetworkId,
        contract: types::H160,
        block: impl Serialize,
    ) -> Result<bool, Error<T>> {
        // used(bytes32)
        let mut data = hex!("b07c411f").to_vec();
        data.extend_from_slice(hash.as_bytes());
        let call_result = Self::eth_json_rpc_request::<_, Bytes>(
            "eth_call",
            &vec![
                serialize(&CallRequest {
                    to: Some(contract),
                    data: Some(Bytes(data)),
                    ..Default::default()
                }),
                serialize(&block),
            ],
            network_id,
        )
        // The generic helper reports a null result as a missing transaction. For this
        // contract query, null and incompatible JSON are malformed `used` responses.
        .map_err(|error| match error {
            Error::<T>::FailedToLoadTransaction | Error::<T>::JsonDeserializationError => {
                Error::<T>::FailedToLoadIsUsed
            }
            error => error,
        })?;
        Self::decode_eth_call_bool(call_result)
    }

    /// Queries current height of Sidechain.
    pub fn load_current_height(network_id: T::NetworkId) -> Result<u64, Error<T>> {
        Self::eth_json_rpc_request::<_, types::U64>("eth_blockNumber", &(), network_id)
            .map(|x| x.as_u64())
    }

    /// Loads a Sidechain transaction by the hash and ensures that it came from a known contract.
    pub fn load_tx(hash: H256, network_id: T::NetworkId) -> Result<Transaction, Error<T>> {
        let hash = types::H256(hash.0);
        let tx_receipt = Self::eth_json_rpc_request::<_, Transaction>(
            "eth_getTransactionByHash",
            &vec![hash],
            network_id,
        )?;
        frame_support::ensure!(
            tx_receipt.hash == hash,
            Error::<T>::JsonDeserializationError
        );
        let to = tx_receipt
            .to
            .map(|x| H160(x.0))
            .ok_or(Error::<T>::UnknownContractAddress)?;
        Self::ensure_known_contract(to, network_id)?;
        Ok(tx_receipt)
    }

    pub(crate) fn load_incoming_receipt(
        load: &crate::requests::LoadIncomingTransactionRequest<T>,
    ) -> Result<TransactionReceipt, Error<T>> {
        use crate::requests::IncomingTransactionRequestKind as Kind;
        let forwarded = match load.kind {
            Kind::TransferAt(_) => true,
            Kind::Transfer | Kind::TransferXOR => {
                sp_io::storage::exists(common::recovery::POLICY_STORAGE_KEY)
            }
            kind if kind.peer_change_direction().is_some() => {
                load.network_id == T::GetEthNetworkId::get()
                    && Self::peer_change_load(load.network_id, load.hash, kind).is_some_and(
                        |(_, operation)| crate::ValMasterRequestEpoch::<T>::contains_key(operation),
                    )
            }
            _ => false,
        };
        if forwarded {
            Self::load_transfer_receipt(load.hash, load.network_id)
        } else {
            Self::load_tx_receipt(load.hash, load.network_id)
        }
    }

    /// Load a mined transfer receipt. Helper contracts can call the bridge, so
    /// callers verify the emitting bridge and event within the receipt.
    pub(crate) fn load_transfer_receipt(
        hash: H256,
        network_id: T::NetworkId,
    ) -> Result<TransactionReceipt, Error<T>> {
        let hash = types::H256(hash.0);
        let receipt = Self::eth_json_rpc_request::<_, TransactionReceipt>(
            "eth_getTransactionReceipt",
            &vec![hash],
            network_id,
        )?;
        frame_support::ensure!(
            receipt.transaction_hash == hash && receipt.block_number.is_some(),
            Error::<T>::JsonDeserializationError
        );
        Ok(receipt)
    }

    /// Loads a Sidechain transaction receipt by the hash and ensures that it came from a known contract.
    pub fn load_tx_receipt(
        hash: H256,
        network_id: T::NetworkId,
    ) -> Result<TransactionReceipt, Error<T>> {
        let hash = types::H256(hash.0);
        let tx_receipt = Self::eth_json_rpc_request::<_, TransactionReceipt>(
            "eth_getTransactionReceipt",
            &vec![hash],
            network_id,
        )?;
        frame_support::ensure!(
            tx_receipt.transaction_hash == hash,
            Error::<T>::JsonDeserializationError
        );
        if sp_io::storage::exists(common::recovery::POLICY_STORAGE_KEY) {
            // RPC inconsistencies are retryable; they are not failed transactions.
            frame_support::ensure!(
                tx_receipt.block_number.is_some(),
                Error::<T>::JsonDeserializationError
            );
        }
        let to = tx_receipt
            .to
            .map(|x| H160(x.0))
            .ok_or(Error::<T>::UnknownContractAddress)?;
        Self::ensure_known_contract(to, network_id)?;
        Ok(tx_receipt)
    }

    /// Queries the current finalized block of the local node with `chain_getFinalizedHead` and
    /// `chain_getHeader` RPC calls.
    pub(crate) fn load_substrate_finalized_head(
    ) -> Result<super::FinalizedHead<frame_system::pallet_prelude::BlockNumberFor<T>>, Error<T>>
    where
        T: CreateSignedTransaction<<T as Config>::RuntimeCall>,
    {
        let hash =
            Self::substrate_json_rpc_request::<_, types::H256>("chain_getFinalizedHead", &())?;
        let header = Self::substrate_json_rpc_request::<_, types::SubstrateHeaderLimited>(
            "chain_getHeader",
            &[hash],
        )?;
        let number = header
            .number
            .as_u64()
            .try_into()
            .map_err(|_| Error::<T>::InvalidUint)?;
        Ok(super::FinalizedHead {
            number,
            hash: H256(hash.0),
        })
    }

    /// The trusted native node executes the admission and ABI encoder at the exact GRANDPA head.
    /// The result is compared with an independent derivation in the worker's state.
    pub(super) fn finalized_outgoing_approval_digest(
        head: H256,
        network: T::NetworkId,
        hash: H256,
        peer: &T::AccountId,
    ) -> Result<Option<[u8; 32]>, Error<T>> {
        let result: Bytes = Self::substrate_json_rpc_request(
            "state_call",
            &[
                Value::String("EthBridgeSigningApi_outgoing_approval_digest".into()),
                serialize(&Bytes((network, hash, peer).encode())),
                serialize(&types::H256(head.0)),
            ],
        )?;
        Option::<[u8; 32]>::decode_all(&mut result.0.as_slice())
            .map_err(|_| Error::<T>::JsonDeserializationError)
    }

    /// Queries a block at the given height of the local node with `chain_getBlockHash` and
    /// `chain_getBlock` RPC calls.
    pub fn load_substrate_block(
        number: frame_system::pallet_prelude::BlockNumberFor<T>,
    ) -> Result<SubstrateBlockLimited, Error<T>>
    where
        T: CreateSignedTransaction<<T as Config>::RuntimeCall>,
    {
        let int: u64 = number.try_into().map_err(|_| Error::<T>::InvalidUint)?;
        let hash =
            Self::substrate_json_rpc_request::<_, types::H256>("chain_getBlockHash", &[int])?;
        let block = Self::substrate_json_rpc_request::<_, types::SubstrateSignedBlockLimited>(
            "chain_getBlock",
            &[hash],
        )?;
        Ok(block.block)
    }

    /// Queries the sidechain node for the transfer logs emitted within `from_block` and `to_block`.
    ///
    /// Uses the `eth_getLogs` method with a filter on log topic.
    pub fn load_transfers_logs(
        network_id: T::NetworkId,
        from_block: u64,
        to_block: u64,
    ) -> Result<Vec<Log>, Error<T>> {
        Self::load_bridge_logs(
            network_id,
            from_block,
            to_block,
            vec![
                types::H256(DEPOSIT_TOPIC.0),
                types::H256(WITHDRAWAL_TOPIC.0),
            ],
        )
    }

    pub(super) fn load_bridge_logs(
        network_id: T::NetworkId,
        from_block: u64,
        to_block: u64,
        topics: Vec<types::H256>,
    ) -> Result<Vec<Log>, Error<T>> {
        Self::discover_contract_logs(
            network_id,
            from_block,
            to_block,
            BridgeContractAddress::<T>::get(network_id),
            &topics,
        )
    }

    pub(super) fn val_mint_scan_master(network: T::NetworkId) -> Option<H160> {
        if network != T::GetEthNetworkId::get() {
            return None;
        }
        // Signing may be paused after Ethereum has already paid. The governed
        // implementation history retains the immutable proxy used for receipts.
        Self::val_master_domain_for_epoch(crate::ValMasterEpoch::<T>::get())
            .ok()
            .map(|d| d.master)
    }

    pub(super) fn load_val_mint_logs(
        network_id: T::NetworkId,
        from_block: u64,
        to_block: u64,
    ) -> Result<Vec<Log>, Error<T>> {
        let master = Self::val_mint_scan_master(network_id)
            .ok_or(Error::<T>::FinalizedApprovalUnavailable)?;
        Self::load_contract_logs(
            network_id,
            from_block,
            to_block,
            master,
            &[types::H256(WITHDRAWAL_TOPIC.0)],
        )
    }

    fn load_contract_logs<Page: for<'de> Deserialize<'de>>(
        network_id: T::NetworkId,
        from_block: u64,
        to_block: u64,
        contract: H160,
        topics: &[types::H256],
    ) -> Result<Page, Error<T>> {
        trace!("Loading transfer logs from block {from_block} to {to_block}");
        Self::eth_json_rpc_request(
            "eth_getLogs",
            &[FilterBuilder::default()
                .topics(Some(topics.to_vec()), None, None, None)
                .from_block(BlockNumber::Number(from_block.into()))
                .to_block(BlockNumber::Number(to_block.into()))
                .address(vec![types::H160(contract.0)])
                .build()],
            network_id,
        )
    }

    pub(super) fn discover_contract_logs(
        network_id: T::NetworkId,
        from: u64,
        to: u64,
        contract: H160,
        topics: &[types::H256],
    ) -> Result<Vec<Log>, Error<T>> {
        let DiscoveryPage::Rows { mut logs, repairs } =
            Self::load_contract_logs(network_id, from, to, contract, topics)?
        else {
            // A broad query with many damaged rows can be retried in smaller ranges.
            // A single block over budget stays at its checkpoint for a healthy RPC.
            warn!("Ethereum RPC returned more than {MAX_DISCOVERY_REPAIRS} undecodable discovery rows for blocks {from}..={to}");
            return Err(Error::<T>::HttpResponseTooLarge);
        };
        for (index, raw) in repairs {
            let anchor = serde_json::from_str::<DiscoveryAnchor>(raw.get())
                .map_err(|_| Error::<T>::JsonDeserializationError)?;
            logs[index] =
                Self::recover_discovery_log(network_id, from, to, contract, topics, anchor)?;
        }
        Ok(logs)
    }

    fn recover_discovery_log(
        network_id: T::NetworkId,
        from: u64,
        to: u64,
        contract: H160,
        topics: &[types::H256],
        anchor: DiscoveryAnchor<'_>,
    ) -> Result<Log, Error<T>> {
        let inconsistent = || Error::<T>::JsonDeserializationError;
        let height = anchor.block_number.as_u64();
        frame_support::ensure!(
            (from..=to).contains(&height)
                && !anchor.block_hash.is_zero()
                && !anchor.transaction_hash.is_zero()
                && discovery_hint_agrees(anchor.removed, &false)
                && anchor
                    .log_type
                    .and_then(|v| serde_json::from_str::<String>(v.get()).ok())
                    .as_deref()
                    != Some("removed"),
            inconsistent()
        );
        #[derive(Deserialize)]
        struct CanonicalBlock {
            number: types::U64,
            hash: types::H256,
            transactions: Vec<types::H256>,
        }
        let block: CanonicalBlock = Self::eth_json_rpc_request(
            "eth_getBlockByNumber",
            &(BlockNumber::from(height), false),
            network_id,
        )?;
        let tx_index =
            usize::try_from(anchor.transaction_index.as_u64()).map_err(|_| inconsistent())?;
        frame_support::ensure!(
            block.number == anchor.block_number
                && block.hash == anchor.block_hash
                && block.transactions.get(tx_index) == Some(&anchor.transaction_hash)
                && block
                    .transactions
                    .iter()
                    .filter(|h| **h == anchor.transaction_hash)
                    .count()
                    == 1,
            inconsistent()
        );
        let receipt = Self::load_transfer_receipt(H256(anchor.transaction_hash.0), network_id)?;
        frame_support::ensure!(
            receipt.block_number == Some(block.number)
                && receipt.block_hash == Some(block.hash)
                && receipt.transaction_index == anchor.transaction_index
                && receipt.status == Some(1.into()),
            inconsistent()
        );
        let mut previous: Option<types::U256> = None;
        let mut located = None;
        for log in receipt.logs {
            let index = log.log_index.ok_or_else(inconsistent)?;
            frame_support::ensure!(
                !log.is_removed()
                    && log.block_number == Some(block.number)
                    && log.block_hash == Some(block.hash)
                    && log.transaction_hash == Some(anchor.transaction_hash)
                    && log.transaction_index == Some(anchor.transaction_index)
                    && previous.is_none_or(|last| last.checked_add(1.into()) == Some(index)),
                inconsistent()
            );
            previous = Some(index);
            if index == anchor.log_index {
                located = Some(log);
            }
        }
        let log = located.ok_or_else(inconsistent)?;
        frame_support::ensure!(
            log.address.0 == contract.0
                && log.topics.first().is_some_and(|t| topics.contains(t))
                && discovery_hint_agrees(anchor.address, &log.address)
                && discovery_hint_agrees(anchor.data, &log.data)
                && discovery_topics_agree(anchor.topics, &log.topics),
            inconsistent()
        );
        Ok(log)
    }
}
