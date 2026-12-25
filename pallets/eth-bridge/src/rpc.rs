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

use crate::offchain::SignatureParams;
use crate::requests::{AssetKind, OffchainRequest, OutgoingRequestEncoded, RequestStatus};
use crate::util::iter_storage;
use crate::{
    AssetIdOf, BridgeAccount, Config, Error, LoadToIncomingRequestHash, Pallet, RegisteredAsset,
    RegisteredSidechainToken, RequestApprovals, Requests, SidechainAssetPrecision,
};
use common::{AssetInfoProvider, BalancePrecision};
use frame_support::sp_runtime::app_crypto::sp_core;
use frame_support::traits::Get;
use sp_core::{H160, H256};
use sp_runtime::DispatchError;
use sp_std::prelude::*;

impl<T: Config> Pallet<T> {
    const ITEMS_LIMIT: usize = 50;

    /// Derive exactly the bytes the peer's keystore may sign in this block's state.
    pub fn outgoing_approval_digest(
        network: T::NetworkId,
        hash: H256,
        peer: &T::AccountId,
    ) -> Option<[u8; 32]> {
        Self::ensure_peer(peer, network).ok()?;
        let (request, _) = Self::new_outgoing_approval_target(network, hash).ok()?;
        let (request, canonical_hash) = OffchainRequest::outgoing(request).into_outgoing()?;
        if canonical_hash != hash {
            return None;
        }
        let encoded = request.to_eth_abi(hash).ok()?;
        Self::committed_approval_message(network, hash, encoded.as_raw())
            .ok()
            .map(|message| message.serialize())
    }

    fn visible_request_status(network_id: T::NetworkId, hash: &H256) -> Option<RequestStatus> {
        let status = Self::request_status(network_id, hash)?;
        if matches!(
            &status,
            RequestStatus::Pending
                | RequestStatus::Frozen
                | RequestStatus::ApprovalsReady
                | RequestStatus::Broken(_, _)
        ) && Self::is_decommissioned_legacy_ethereum_xor_outgoing_transfer_request(
            network_id, hash,
        ) {
            Some(RequestStatus::Failed(
                Error::<T>::DeprecatedLegacyXor.into(),
            ))
        } else {
            Some(status)
        }
    }

    /// Get requests data and their statuses by hash.
    pub fn get_requests(
        hashes: &[H256],
        network_id: Option<T::NetworkId>,
        redirect_finished_load_requests: bool,
    ) -> Result<Vec<(OffchainRequest<T>, RequestStatus)>, DispatchError> {
        Ok(hashes
            .iter()
            .take(Self::ITEMS_LIMIT)
            .flat_map(|hash| {
                if let Some(net_id) = network_id {
                    <Pallet<T>>::get_request_and_status(
                        redirect_finished_load_requests,
                        hash,
                        net_id,
                    )
                } else {
                    <Pallet<T>>::get_all_requests_and_stautses(
                        redirect_finished_load_requests,
                        hash,
                    )
                }
            })
            .collect())
    }

    fn get_all_requests_and_stautses(
        redirect_finished_load_requests: bool,
        hash: &H256,
    ) -> Vec<(OffchainRequest<T>, RequestStatus)> {
        // Public hash lookups must not scan every historical transfer. Networks can only
        // be registered by root, so point lookups keep work independent of request history.
        BridgeAccount::<T>::iter_keys()
            .filter_map(|net_id| {
                let request = Requests::<T>::get(net_id, hash)?;
                let status =
                    Self::visible_request_status(net_id, hash).unwrap_or(RequestStatus::Pending);
                Some((net_id, request, status))
            })
            .filter_map(|(net_id, req, status)| {
                let redirect_to_incoming = redirect_finished_load_requests
                    && req.is_load_incoming()
                    && status == RequestStatus::Done;
                if redirect_to_incoming {
                    let redirect_hash = LoadToIncomingRequestHash::<T>::get(net_id, hash);
                    Requests::<T>::get(net_id, redirect_hash).map(|req| {
                        let status: RequestStatus =
                            Self::visible_request_status(net_id, &redirect_hash)
                                .unwrap_or(RequestStatus::Pending);
                        (req, status)
                    })
                } else {
                    Some((req, status))
                }
            })
            .collect()
    }

    fn get_request_and_status(
        redirect_finished_load_requests: bool,
        hash: &H256,
        net_id: <T as Config>::NetworkId,
    ) -> Vec<(OffchainRequest<T>, RequestStatus)> {
        Requests::<T>::get(net_id, hash)
            .zip({
                let status: Option<RequestStatus> = Self::visible_request_status(net_id, hash);
                status
            })
            .and_then(|(req, status)| {
                let redirect_to_incoming = redirect_finished_load_requests
                    && req.is_load_incoming()
                    && status == RequestStatus::Done;
                if redirect_to_incoming {
                    let redirect_hash = LoadToIncomingRequestHash::<T>::get(net_id, hash);
                    Requests::<T>::get(net_id, redirect_hash).map(|req| {
                        let status: RequestStatus =
                            Self::visible_request_status(net_id, &redirect_hash)
                                .unwrap_or(RequestStatus::Pending);
                        (req, status)
                    })
                } else {
                    Some((req, status))
                }
            })
            .map(|x| vec![x])
            .unwrap_or_default()
    }

    fn approved_request(
        network: T::NetworkId,
        hash: H256,
    ) -> Option<(OutgoingRequestEncoded, Vec<SignatureParams>)> {
        if Self::visible_request_status(network, &hash)? != RequestStatus::ApprovalsReady {
            return None;
        }
        let (request, stored_hash) = Requests::<T>::get(network, hash)?.into_outgoing()?;
        if request.network_id() != network || stored_hash != hash {
            return None;
        }
        // After the first V2 activation raw historical signatures remain queryable,
        // while the executable export requires an authorization for the active domain.
        if request.signs_val_master() && crate::ValMasterEpoch::<T>::get() != 0 {
            request.ensure_val_master_actors().ok()?;
            Self::ensure_val_approval_or_settlement(network, hash).ok()?;
            Self::ensure_val_master_epoch(hash).ok()?;
            crate::OutgoingSigningDigests::<T>::get(network, hash)?;
        }
        let encoded = request.to_eth_abi_for_settlement(hash).ok()?;
        let approvals = Self::get_approvals(&[hash], Some(network)).ok()?.pop()?;
        if request.signs_val_master()
            && crate::ValMasterEpoch::<T>::get() != 0
            && approvals.is_empty()
        {
            return None;
        }
        Some((encoded, approvals))
    }

    /// Get approved outgoing requests data and proofs.
    pub fn get_approved_requests(
        hashes: &[H256],
        network_id: Option<T::NetworkId>,
    ) -> Result<Vec<(OutgoingRequestEncoded, Vec<SignatureParams>)>, DispatchError> {
        let mut items = Vec::new();
        for &hash in hashes.iter().take(Self::ITEMS_LIMIT) {
            if let Some(network) = network_id {
                items.extend(Self::approved_request(network, hash));
            } else {
                items.extend(
                    BridgeAccount::<T>::iter_keys()
                        .filter_map(|network| Self::approved_request(network, hash)),
                );
            }
        }
        Ok(items)
    }

    /// Get requests approvals.
    pub fn get_approvals(
        hashes: &[H256],
        network_id: Option<T::NetworkId>,
    ) -> Result<Vec<Vec<SignatureParams>>, DispatchError> {
        Ok(hashes
            .iter()
            .take(Self::ITEMS_LIMIT)
            .flat_map(|hash| {
                if let Some(net_id) = network_id {
                    if Self::is_decommissioned_legacy_ethereum_xor_outgoing_transfer_request(
                        net_id, hash,
                    ) {
                        vec![Vec::new()]
                    } else {
                        vec![RequestApprovals::<T>::get(net_id, hash)
                            .into_iter()
                            .filter_map(SignatureParams::canonical_recovery_id)
                            .collect::<sp_std::collections::btree_set::BTreeSet<_>>()
                            .into_iter()
                            .collect()]
                    }
                } else {
                    BridgeAccount::<T>::iter_keys()
                        .filter_map(|net_id| {
                            // Preserve the distinction between missing and stored-empty approvals.
                            let approvals = RequestApprovals::<T>::try_get(net_id, hash).ok()?;
                            if Self::is_decommissioned_legacy_ethereum_xor_outgoing_transfer_request(
                                net_id, hash,
                            ) {
                                None
                            } else {
                                // Normalize retained approvals without rewriting history.
                                // Dedupe raw and Ethereum-style spellings of the same proof.
                                Some(approvals.into_iter()
                                    .filter_map(SignatureParams::canonical_recovery_id)
                                    .collect::<sp_std::collections::btree_set::BTreeSet<_>>()
                                    .into_iter().collect::<Vec<_>>())
                            }
                        })
                        .collect()
                }
            })
            .collect())
    }

    /// Get account requests list.
    pub fn get_account_requests(
        account: &<T as frame_system::pallet::Config>::AccountId,
        status_filter: Option<RequestStatus>,
    ) -> Result<Vec<(T::NetworkId, H256)>, DispatchError> {
        let mut requests: Vec<(T::NetworkId, H256)> = Self::account_requests(account);
        if let Some(filter) = status_filter {
            requests.retain(|(net_id, h)| {
                Self::visible_request_status(*net_id, h).as_ref() == Some(&filter)
            })
        }
        Ok(requests)
    }

    /// Get registered assets and tokens.
    pub fn get_registered_assets(
        network_id: Option<T::NetworkId>,
    ) -> Result<
        Vec<(
            AssetKind,
            (AssetIdOf<T>, BalancePrecision),
            Option<(H160, BalancePrecision)>,
        )>,
        DispatchError,
    > {
        let registered_assets = iter_storage::<RegisteredAsset<T>, _, _, _, _, _>(
            network_id,
            |(network_id, asset_id, kind)| {
                if network_id == T::GetEthNetworkId::get()
                    && Self::is_legacy_ethereum_xor_asset(&asset_id)
                    && !Self::is_ethereum_xor_thischain_registration(network_id, &asset_id)
                {
                    return None;
                }
                let token_info = RegisteredSidechainToken::<T>::get(network_id, &asset_id)
                    .map(|x| H160(x.0))
                    .map(|address| {
                        let precision = SidechainAssetPrecision::<T>::get(network_id, &asset_id);
                        (address, precision)
                    });
                if token_info
                    .as_ref()
                    .map(|(address, _)| Self::is_deprecated_sidechain_token(network_id, address))
                    .unwrap_or(false)
                {
                    return None;
                }
                let asset_precision = assets::Pallet::<T>::get_asset_info(&asset_id).2;
                Some((kind, (asset_id, asset_precision), token_info))
            },
        );
        Ok(registered_assets.into_iter().flatten().collect())
    }
}
