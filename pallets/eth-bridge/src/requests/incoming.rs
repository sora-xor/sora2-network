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

use crate::contract::MethodId;
use crate::offchain::SignatureParams;
use crate::requests::Assets;
use crate::{
    AssetIdOf, AssetKind, BridgeNetworkId, BridgeStatus, BridgeTimepoint, Config, Error,
    EthAddress, EthPeersSync, OffchainRequest, OutgoingRequest, RequestStatus, Timepoint,
    WeightInfo,
};
use alloc::collections::BTreeSet;
use bridge_types::traits::BridgeAssetLockChecker;
use bridge_types::traits::MessageStatusNotifier;
use bridge_types::types::MessageStatus;
use bridge_types::{GenericAccount, GenericNetworkId, GenericTimepoint};
use codec::{Decode, Encode};
use common::prelude::Balance;
#[cfg(feature = "std")]
use common::utils::string_serialization;
use common::{AssetName, AssetSymbol, BalancePrecision};
use frame_support::dispatch::DispatchResult;
use frame_support::ensure;
use frame_support::sp_runtime::app_crypto::sp_core;
use frame_support::sp_runtime::traits::UniqueSaturatedInto;
use frame_support::traits::Get;
use frame_support::weights::WeightToFee;
use frame_system::RawOrigin;
#[cfg(feature = "std")]
use serde::{Deserialize, Serialize};
use sp_core::H256;
use sp_runtime::DispatchError;
use sp_std::prelude::*;

pub const MIN_PEERS: usize = 4;
pub const MAX_PEERS: usize = 100;

/// Incoming request for adding Sidechain token to a bridge.
#[derive(Clone, Encode, Decode, PartialEq, Eq, Debug, scale_info::TypeInfo)]
#[cfg_attr(feature = "std", derive(Serialize, Deserialize))]
#[scale_info(skip_type_params(T))]
pub struct IncomingAddToken<T: Config> {
    pub token_address: EthAddress,
    pub asset_id: T::AssetId,
    pub precision: BalancePrecision,
    pub symbol: AssetSymbol,
    pub name: AssetName,
    pub author: <T as frame_system::pallet::Config>::AccountId,
    pub tx_hash: H256,
    pub at_height: u64,
    pub timepoint: BridgeTimepoint<T>,
    pub network_id: BridgeNetworkId<T>,
}

impl<T: Config> IncomingAddToken<T> {
    pub fn validate(&self) -> Result<(), DispatchError> {
        ensure!(
            !crate::Pallet::<T>::is_deprecated_sidechain_token(
                self.network_id,
                &self.token_address
            ),
            Error::<T>::DeprecatedLegacyXor
        );
        Ok(())
    }

    /// Registers the sidechain asset.
    pub fn finalize(&self) -> Result<H256, DispatchError> {
        common::with_transaction(|| {
            crate::Pallet::<T>::register_sidechain_asset(
                self.token_address,
                self.precision,
                self.symbol.clone(),
                self.name.clone(),
                self.network_id,
            )
        })?;
        Ok(self.tx_hash)
    }

    pub fn timepoint(&self) -> Timepoint<T> {
        self.timepoint
    }

    pub fn author(&self) -> &<T as frame_system::pallet::Config>::AccountId {
        &self.author
    }
}

/// Incoming request for adding/removing peer in a bridge.
#[derive(Clone, Encode, Decode, PartialEq, Eq, Debug, scale_info::TypeInfo)]
#[cfg_attr(feature = "std", derive(Serialize, Deserialize))]
#[scale_info(skip_type_params(T))]
pub struct IncomingChangePeers<T: Config> {
    pub peer_account_id: Option<<T as frame_system::pallet::Config>::AccountId>,
    pub peer_address: EthAddress,
    pub removed: bool,
    pub author: <T as frame_system::pallet::Config>::AccountId,
    pub tx_hash: H256,
    pub at_height: u64,
    pub timepoint: BridgeTimepoint<T>,
    pub network_id: BridgeNetworkId<T>,
}

impl<T: Config> IncomingChangePeers<T> {
    /// Checks if the pending peer matches with a peer in the request, then adds a signatory to the
    /// bridge multisig account and to the peers set (if `added` is true), otherwise does nothing,
    /// because the peer was removed early (in the corresponding outgoing request). Finally, it
    /// cleans the pending peer value.
    #[frame_support::transactional]
    pub fn finalize(&self) -> Result<H256, DispatchError> {
        let pending_peer =
            crate::PendingPeer::<T>::get(self.network_id).ok_or(Error::<T>::NoPendingPeer)?;
        let peer = self
            .peer_account_id
            .as_ref()
            .ok_or(Error::<T>::UnknownPeerAddress)?;
        ensure!(&pending_peer == peer, Error::<T>::WrongPendingPeer);
        let is_eth_network = self.network_id == T::GetEthNetworkId::get();
        let governed_ready = if is_eth_network {
            crate::Pallet::<T>::record_val_peer_ack(self.network_id, false)?
        } else {
            None
        };
        let eth_sync_peers_opt = if is_eth_network && governed_ready.is_none() {
            let mut eth_sync_peers: EthPeersSync = crate::PendingEthPeersSync::<T>::get();
            eth_sync_peers.bridge_ready();
            Some(eth_sync_peers)
        } else {
            None
        };
        let is_ready = governed_ready
            .or_else(|| eth_sync_peers_opt.as_ref().map(|x| x.is_ready()))
            .unwrap_or(true);
        if is_ready {
            if self.removed {
                frame_system::Pallet::<T>::dec_consumers(peer);
            } else {
                ensure!(
                    crate::Peers::<T>::get(self.network_id).len() < MAX_PEERS,
                    Error::<T>::CantAddMorePeers
                );
                let account_id = peer.clone();
                let bridge_account = crate::Pallet::<T>::bridge_account(self.network_id)
                    .ok_or(Error::<T>::UnknownNetwork)?;
                bridge_multisig::Pallet::<T>::add_signatory(
                    RawOrigin::Signed(bridge_account).into(),
                    account_id.clone(),
                )
                .map_err(|e| e.error)?;
                crate::Peers::<T>::mutate(self.network_id, |set| set.insert(account_id));
            }
            crate::PendingPeer::<T>::remove(self.network_id);
            crate::PendingPeerOperation::<T>::remove(self.network_id, false);
            if is_eth_network {
                crate::PendingPeerOperation::<T>::remove(self.network_id, true);
            }
        }
        if let Some(mut eth_sync_peers) = eth_sync_peers_opt {
            if is_ready {
                eth_sync_peers.reset();
            }
            crate::PendingEthPeersSync::<T>::set(eth_sync_peers);
        }
        Ok(self.tx_hash)
    }

    pub fn timepoint(&self) -> Timepoint<T> {
        self.timepoint
    }

    pub fn author(&self) -> &<T as frame_system::pallet::Config>::AccountId {
        &self.author
    }
}

#[derive(Clone, Encode, Decode, PartialEq, Eq, Debug, scale_info::TypeInfo)]
#[cfg_attr(feature = "std", derive(Serialize, Deserialize))]
pub enum ChangePeersContract {
    XOR,
    VAL,
}

#[derive(Clone, Encode, Decode, PartialEq, Eq, Debug, scale_info::TypeInfo)]
#[cfg_attr(feature = "std", derive(Serialize, Deserialize))]
#[scale_info(skip_type_params(T))]
pub struct IncomingChangePeersCompat<T: Config> {
    pub peer_account_id: <T as frame_system::pallet::Config>::AccountId,
    pub peer_address: EthAddress,
    pub added: bool,
    pub contract: ChangePeersContract,
    pub author: <T as frame_system::pallet::Config>::AccountId,
    pub tx_hash: H256,
    pub at_height: u64,
    pub timepoint: BridgeTimepoint<T>,
    pub network_id: BridgeNetworkId<T>,
}

impl<T: Config> IncomingChangePeersCompat<T> {
    pub fn validate(&self) -> Result<(), DispatchError> {
        ensure!(
            self.contract != ChangePeersContract::XOR,
            Error::<T>::DeprecatedLegacyXor
        );
        Ok(())
    }

    #[frame_support::transactional]
    pub fn finalize(&self) -> Result<H256, DispatchError> {
        self.validate()?;
        let pending_peer =
            crate::PendingPeer::<T>::get(self.network_id).ok_or(Error::<T>::NoPendingPeer)?;
        ensure!(
            pending_peer == self.peer_account_id,
            Error::<T>::WrongPendingPeer
        );
        let is_eth_network = self.network_id == T::GetEthNetworkId::get();
        let governed_ready = if is_eth_network {
            crate::Pallet::<T>::record_val_peer_ack(self.network_id, true)?
        } else {
            None
        };
        let eth_sync_peers_opt = if is_eth_network && governed_ready.is_none() {
            let mut eth_sync_peers: EthPeersSync = crate::PendingEthPeersSync::<T>::get();
            match self.contract {
                ChangePeersContract::XOR => eth_sync_peers.xor_ready(),
                ChangePeersContract::VAL => eth_sync_peers.val_ready(),
            };
            Some(eth_sync_peers)
        } else {
            None
        };
        let is_ready = governed_ready
            .or_else(|| eth_sync_peers_opt.as_ref().map(|x| x.is_ready()))
            .unwrap_or(true);
        if is_ready {
            let account_id = self.peer_account_id.clone();
            if self.added {
                ensure!(
                    crate::Peers::<T>::get(self.network_id).len() < MAX_PEERS,
                    Error::<T>::CantAddMorePeers
                );
                let bridge_account = crate::Pallet::<T>::bridge_account(self.network_id)
                    .ok_or(Error::<T>::UnknownNetwork)?;
                bridge_multisig::Pallet::<T>::add_signatory(
                    RawOrigin::Signed(bridge_account).into(),
                    account_id.clone(),
                )
                .map_err(|e| e.error)?;
                crate::Peers::<T>::mutate(self.network_id, |set| set.insert(account_id));
            } else {
                frame_system::Pallet::<T>::dec_consumers(&account_id);
            }
            crate::PendingPeer::<T>::remove(self.network_id);
            crate::PendingPeerOperation::<T>::remove(self.network_id, false);
            if is_eth_network {
                crate::PendingPeerOperation::<T>::remove(self.network_id, true);
            }
        }
        if let Some(mut eth_sync_peers) = eth_sync_peers_opt {
            if is_ready {
                eth_sync_peers.reset();
            }
            crate::PendingEthPeersSync::<T>::set(eth_sync_peers);
        }
        Ok(self.tx_hash)
    }

    pub fn timepoint(&self) -> Timepoint<T> {
        self.timepoint
    }

    pub fn author(&self) -> &<T as frame_system::pallet::Config>::AccountId {
        &self.author
    }
}

/// Incoming request for transferring token from Sidechain to Thischain.
#[derive(Clone, Encode, Decode, PartialEq, Eq, Debug, scale_info::TypeInfo)]
#[cfg_attr(feature = "std", derive(Serialize, Deserialize))]
#[scale_info(skip_type_params(T))]
pub struct IncomingTransfer<T: Config> {
    pub from: EthAddress,
    pub to: <T as frame_system::pallet::Config>::AccountId,
    pub asset_id: AssetIdOf<T>,
    pub asset_kind: AssetKind,
    #[cfg_attr(feature = "std", serde(with = "string_serialization"))]
    pub amount: Balance,
    pub author: <T as frame_system::pallet::Config>::AccountId,
    pub tx_hash: H256,
    pub at_height: u64,
    pub timepoint: BridgeTimepoint<T>,
    pub network_id: BridgeNetworkId<T>,
    pub should_take_fee: bool,
}

impl<T: Config> IncomingTransfer<T> {
    pub fn fee_amount() -> Balance {
        let weight = <T as Config>::WeightInfo::request_from_sidechain();
        <T as Config>::WeightToFee::weight_to_fee(&weight)
    }

    pub fn validate(&self) -> Result<(), DispatchError> {
        crate::recovery::ensure_ordinary_transfer_source::<T>(&self.from)?;
        crate::recovery::ensure_incoming_transaction_active::<T>(self.network_id, self.tx_hash)?;
        ensure!(
            !crate::Pallet::<T>::is_decommissioned_legacy_ethereum_xor_asset(
                self.network_id,
                &self.asset_id
            ),
            Error::<T>::DeprecatedLegacyXor
        );
        ensure!(
            !crate::Pallet::<T>::is_deprecated_sidechain_token_mapping(
                self.network_id,
                &self.asset_id
            ),
            Error::<T>::DeprecatedLegacyXor
        );
        ensure!(
            !crate::Pallet::<T>::is_legacy_ethereum_xor_mapping(self.network_id, &self.asset_id),
            Error::<T>::DeprecatedLegacyXor
        );
        ensure!(
            !crate::Pallet::<T>::is_ethereum_xor_thischain_registration(
                self.network_id,
                &self.asset_id
            ) || self.asset_kind == AssetKind::Thischain,
            Error::<T>::DeprecatedLegacyXor
        );
        if self.should_take_fee {
            let transfer_fee = Self::fee_amount();
            ensure!(self.amount >= transfer_fee, Error::<T>::UnableToPayFees);
        }
        Ok(())
    }

    /// If the asset kind is owned, then the `amount` of funds is reserved on the bridge account.
    pub fn prepare(&self) -> Result<(), DispatchError> {
        let resolution = crate::recovery::transfer_resolution(self)?;
        // An excluded sidechain claim never creates locally issued backing. An owned
        // claim uses native reservation admission; excluded finalization returns that
        // reservation to pooled custody, and recovery restores its lock accounting.
        if !self.asset_kind.is_owned() && resolution.as_ref().is_some_and(|value| value.excluded) {
            return Ok(());
        }
        let generic_network_id =
            GenericNetworkId::EVMLegacy(self.network_id.unique_saturated_into());
        let asset_kind = if self.asset_kind.is_owned() {
            bridge_types::types::AssetKind::Thischain
        } else {
            bridge_types::types::AssetKind::Sidechain
        };
        common::with_transaction(|| {
            T::BridgeAssetLockChecker::before_asset_unlock(
                generic_network_id,
                asset_kind,
                &self.asset_id,
                &self.amount,
            )?;
            if self.asset_kind.is_owned() {
                let bridge_account = crate::Pallet::<T>::bridge_account(self.network_id)
                    .ok_or(Error::<T>::UnknownNetwork)?;
                Assets::<T>::reserve(&self.asset_id, &bridge_account, self.amount)?;
            }
            Ok(())
        })
    }

    /// Unreserves previously reserved amount of funds if the asset kind is owned.
    pub fn unreserve(&self) -> DispatchResult {
        crate::recovery::ensure_incoming_transaction_active::<T>(self.network_id, self.tx_hash)?;
        if self.asset_kind.is_owned() {
            let bridge_acc = crate::Pallet::<T>::bridge_account(self.network_id)
                .ok_or(Error::<T>::UnknownNetwork)?;
            let remainder = Assets::<T>::unreserve(&self.asset_id, &bridge_acc, self.amount)?;
            ensure!(remainder == 0, Error::<T>::FailedToUnreserve);
        }
        Ok(())
    }

    /// Calls `.unreserve`.
    pub fn cancel(&self) -> Result<(), DispatchError> {
        crate::recovery::ensure_incoming_transaction_active::<T>(self.network_id, self.tx_hash)?;
        let generic_network_id =
            GenericNetworkId::EVMLegacy(self.network_id.unique_saturated_into());
        let asset_kind = if self.asset_kind.is_owned() {
            bridge_types::types::AssetKind::Thischain
        } else {
            bridge_types::types::AssetKind::Sidechain
        };
        common::with_transaction(|| {
            T::BridgeAssetLockChecker::cancel_asset_unlock(
                generic_network_id,
                asset_kind,
                &self.asset_id,
                &self.amount,
            )?;
            self.unreserve()
        })
    }

    /// If the transferring asset kind is owned, the funds are transferred from the bridge account,
    /// otherwise the amount is minted.
    pub fn finalize(&self) -> Result<H256, DispatchError> {
        self.finalize_with::<T::IncomingAccountResolver>()
    }

    /// `finalize` with an explicit account resolver. Production always passes the
    /// configured `T::IncomingAccountResolver`; crate tests substitute a recovery
    /// resolver because the mock runtime keeps the identity `()` resolver.
    pub(crate) fn finalize_with<R>(&self) -> Result<H256, DispatchError>
    where
        R: crate::recovery::IncomingAccountResolver<T::AccountId>,
    {
        self.finalize_to_message::<R>(self.tx_hash)
    }

    pub(crate) fn finalize_deposit_log(
        &self,
        position: super::DepositPosition,
    ) -> Result<H256, DispatchError> {
        let message_id = position.replay_key(self.tx_hash);
        crate::recovery::ensure_outgoing_active::<T>(self.network_id, message_id)?;
        self.finalize_to_message::<T::IncomingAccountResolver>(message_id)
    }

    fn finalize_to_message<R: crate::recovery::IncomingAccountResolver<T::AccountId>>(
        &self,
        message_id: H256,
    ) -> Result<H256, DispatchError> {
        self.validate()?;
        let resolution = crate::recovery::transfer_resolution(self)?;
        let bridge_account_id = crate::Pallet::<T>::bridge_account(self.network_id)
            .ok_or(Error::<T>::UnknownNetwork)?;
        if let Some(resolution) = resolution.as_ref().filter(|value| value.excluded) {
            if self.asset_kind.is_owned() {
                // Authentication establishes the incoming claim, not title to the
                // bridge's pooled checkpoint assets. Extinguish it without burning
                // custody or crediting a recipient. The recovery executive restores
                // this native preparation's lock counter in the same outer transaction.
                self.unreserve()?;
            }
            crate::recovery::consume_transfer(resolution.clone());
            return Ok(message_id);
        }
        // Preserve the original request and its authenticated replay identity.
        // A committed maintenance resolution takes precedence; ordinary native
        // delivery uses the permanent map after bridge-account authentication.
        // With a recovery policy installed, the resolver may instead redirect an
        // attacker-attributed transfer; asset, amount and fee are unchanged.
        let beneficiary = match resolution.as_ref() {
            Some(value) => value.beneficiary.clone(),
            None => crate::recovery::ordinary_transfer_beneficiary::<T, R>(&self.from, &self.to)?,
        };
        let transfer_fee = Self::fee_amount();
        let amount = if self.should_take_fee {
            self.amount - transfer_fee
        } else {
            self.amount
        };
        if self.asset_kind.is_owned() {
            common::with_transaction(|| -> Result<_, DispatchError> {
                self.unreserve()?;
                if self.should_take_fee {
                    assets::Pallet::<T>::burn_from(
                        &self.asset_id,
                        &bridge_account_id,
                        &bridge_account_id,
                        transfer_fee,
                    )?;
                }
                Assets::<T>::transfer_from(
                    &self.asset_id,
                    &bridge_account_id,
                    &beneficiary,
                    amount,
                )?;
                Ok(())
            })?;
        } else {
            Assets::<T>::mint_to(&self.asset_id, &bridge_account_id, &beneficiary, amount)?;
        }
        T::MessageStatusNotifier::inbound_request(
            GenericNetworkId::EVMLegacy(self.network_id.unique_saturated_into()),
            message_id,
            GenericAccount::EVM(self.from),
            beneficiary.clone(),
            self.asset_id,
            self.amount,
            GenericTimepoint::EVM(self.at_height),
            MessageStatus::Done,
        );
        if let Some(resolution) = resolution {
            crate::recovery::consume_transfer(resolution);
        }
        Ok(message_id)
    }

    pub fn timepoint(&self) -> Timepoint<T> {
        self.timepoint
    }

    pub fn author(&self) -> &<T as frame_system::pallet::Config>::AccountId {
        &self.author
    }

    pub fn enable_taking_fee(&mut self) {
        self.should_take_fee = true;
    }
}

/// Encodes the given outgoing request as it should look when it gets called on Sidechain.
pub fn encode_outgoing_request_eth_call<T: Config>(
    method_id: MethodId,
    request: &OutgoingRequest<T>,
    request_hash: H256,
) -> Result<Vec<u8>, Error<T>> {
    // Legacy master withdrawals use separate contract methods and argument order.
    ensure!(
        !matches!(request, OutgoingRequest::Transfer(transfer) if transfer.uses_legacy_master_contract_path()),
        Error::<T>::UnknownMethodId
    );
    let request_encoded = request.to_eth_abi_for_settlement(request_hash)?;
    let function = request_encoded.main_bridge_function();
    ensure!(
        function.short_signature() == method_id,
        Error::<T>::UnknownMethodId
    );
    let approvals = crate::RequestApprovals::<T>::get(request.network_id(), &request_hash)
        .into_iter()
        .map(SignatureParams::canonical_recovery_id)
        .collect::<Option<BTreeSet<_>>>()
        .ok_or(Error::<T>::InvalidSignature)?;
    let input_tokens = request_encoded.input_tokens(Some(approvals.into_iter().collect()));
    function
        .encode_input(&input_tokens)
        .map_err(|_| Error::EthAbiEncodingError)
}

/// Retained encoding for the legacy failed-receipt cancellation flow.
/// A failed Ethereum transaction does not revoke published signatures or prove
/// non-delivery: it may be a duplicate of an already successful withdrawal.
/// Admission and finalization stay disabled until an irreversible cancellation
/// proof exists in the remote protocol. Ordinary unsigned aborts are separate.
#[derive(Clone, Encode, Decode, PartialEq, Eq, Debug, scale_info::TypeInfo)]
#[cfg_attr(feature = "std", derive(Serialize, Deserialize))]
#[scale_info(skip_type_params(T))]
pub struct IncomingCancelOutgoingRequest<T: Config> {
    pub outgoing_request: OutgoingRequest<T>,
    pub outgoing_request_hash: H256,
    pub initial_request_hash: H256,
    pub tx_input: Vec<u8>,
    pub author: <T as frame_system::pallet::Config>::AccountId,
    pub tx_hash: H256,
    pub at_height: u64,
    pub timepoint: BridgeTimepoint<T>,
    pub network_id: BridgeNetworkId<T>,
}

impl<T: Config> IncomingCancelOutgoingRequest<T> {
    fn is_decommissioned_legacy_ethereum_xor_outgoing_transfer(&self) -> bool {
        crate::Pallet::<T>::is_decommissioned_legacy_ethereum_xor_outgoing_transfer_request(
            self.network_id,
            &self.outgoing_request_hash,
        )
    }

    /// No receipt status or gas comparison proves permanent signature revocation.
    pub fn validate(&self) -> Result<(), DispatchError> {
        crate::recovery::ensure_outgoing_active::<T>(self.network_id, self.outgoing_request_hash)?;
        ensure!(
            !self.is_decommissioned_legacy_ethereum_xor_outgoing_transfer(),
            Error::<T>::DeprecatedLegacyXor
        );
        Err(Error::<T>::PublicApprovalsRequireSettlement.into())
    }

    /// Do not freeze a normally redeemable withdrawal on a failed retry receipt.
    pub fn prepare(&self) -> Result<(), DispatchError> {
        self.validate()
    }

    /// Unprepare a retained cancellation without refunding funds or deleting
    /// signatures. Completed or otherwise changed withdrawals remain unchanged.
    pub fn cancel(&self) -> Result<(), DispatchError> {
        crate::recovery::ensure_outgoing_active::<T>(self.network_id, self.outgoing_request_hash)?;
        crate::RequestStatuses::<T>::mutate(
            self.network_id,
            self.outgoing_request_hash,
            |status| {
                if *status == Some(RequestStatus::Frozen) {
                    *status = Some(RequestStatus::ApprovalsReady);
                }
            },
        );
        Ok(())
    }

    /// Also reject retained/prepared cancellations; never refund or erase their
    /// outgoing approvals merely because an Ethereum transaction reverted.
    pub fn finalize(&self) -> Result<H256, DispatchError> {
        self.validate()?;
        Err(Error::<T>::PublicApprovalsRequireSettlement.into())
    }

    pub fn timepoint(&self) -> Timepoint<T> {
        self.timepoint
    }

    pub fn author(&self) -> &<T as frame_system::pallet::Config>::AccountId {
        &self.author
    }
}

/// Incoming request that's used to mark outgoing requests as done.
/// Since off-chain workers query Sidechain networks lazily, we should force them to check
/// if some outgoing request was finalized on Sidechain.
#[derive(Clone, Encode, Decode, PartialEq, Eq, Debug, scale_info::TypeInfo)]
#[cfg_attr(feature = "std", derive(Serialize, Deserialize))]
#[scale_info(skip_type_params(T))]
pub struct IncomingMarkAsDoneRequest<T: Config> {
    pub outgoing_request_hash: H256,
    pub initial_request_hash: H256,
    pub author: <T as frame_system::pallet::Config>::AccountId,
    pub at_height: u64,
    pub timepoint: BridgeTimepoint<T>,
    pub network_id: BridgeNetworkId<T>,
}

impl<T: Config> IncomingMarkAsDoneRequest<T> {
    /// Checks that the marking request status is `ApprovalsReady`.
    pub fn validate(&self) -> Result<(), DispatchError> {
        crate::Pallet::<T>::ensure_val_receipt_timepoint(
            self.network_id,
            self.outgoing_request_hash,
            &self.timepoint,
            Some(self.at_height),
        )?;
        crate::Pallet::<T>::ensure_val_approval_or_settlement(
            self.network_id,
            self.outgoing_request_hash,
        )?;
        ensure!(
            !crate::Pallet::<T>::is_decommissioned_legacy_ethereum_xor_outgoing_transfer_request(
                self.network_id,
                &self.outgoing_request_hash,
            ),
            Error::<T>::DeprecatedLegacyXor
        );
        let request_status =
            crate::RequestStatuses::<T>::get(self.network_id, self.outgoing_request_hash)
                .ok_or(Error::<T>::UnknownRequest)?;
        ensure!(
            crate::Pallet::<T>::settlement_status(
                self.network_id,
                self.outgoing_request_hash,
                &request_status
            ),
            Error::<T>::RequestIsNotReady
        );
        Ok(())
    }

    pub fn prepare(&self) -> Result<(), DispatchError> {
        Ok(())
    }

    pub fn cancel(&self) -> Result<(), DispatchError> {
        Ok(())
    }

    /// Validates the request again and changes the status of the marking request to `Done`.
    pub fn finalize(&self) -> Result<H256, DispatchError> {
        self.validate()?;
        crate::RequestStatuses::<T>::insert(
            self.network_id,
            self.outgoing_request_hash,
            RequestStatus::Done,
        );
        if crate::ReauthorizedValWithdrawals::<T>::contains_key(self.outgoing_request_hash) {
            crate::Pallet::<T>::remove_request_from_queue(
                self.network_id,
                &self.outgoing_request_hash,
            );
        }
        Ok(self.initial_request_hash)
    }

    pub fn timepoint(&self) -> Timepoint<T> {
        self.timepoint
    }

    pub fn author(&self) -> &<T as frame_system::pallet::Config>::AccountId {
        &self.author
    }
}

/// Incoming request that acts as an acknowledgement to a corresponding
/// `OutgoingPrepareForMigration` request.
#[derive(Clone, Encode, Decode, PartialEq, Eq, Debug, scale_info::TypeInfo)]
#[cfg_attr(feature = "std", derive(Serialize, Deserialize))]
#[scale_info(skip_type_params(T))]
pub struct IncomingPrepareForMigration<T: Config> {
    pub author: <T as frame_system::pallet::Config>::AccountId,
    pub tx_hash: H256,
    pub at_height: u64,
    pub timepoint: BridgeTimepoint<T>,
    pub network_id: BridgeNetworkId<T>,
}

impl<T: Config> IncomingPrepareForMigration<T> {
    /// Checks that the current bridge status is `Initialized`, otherwise an error is thrown.
    pub fn prepare(&self) -> Result<(), DispatchError> {
        ensure!(
            crate::BridgeStatuses::<T>::get(&self.network_id).ok_or(Error::<T>::UnknownNetwork)?
                == BridgeStatus::Initialized,
            Error::<T>::ContractIsAlreadyInMigrationStage
        );
        Ok(())
    }

    pub fn cancel(&self) -> Result<(), DispatchError> {
        Ok(())
    }

    /// Sets the bridge status to `Migrating`.
    pub fn finalize(&self) -> Result<H256, DispatchError> {
        self.prepare()?;
        crate::BridgeStatuses::<T>::insert(self.network_id, BridgeStatus::Migrating);
        Ok(self.tx_hash)
    }

    pub fn timepoint(&self) -> Timepoint<T> {
        self.timepoint
    }

    pub fn author(&self) -> &<T as frame_system::pallet::Config>::AccountId {
        &self.author
    }
}

/// Incoming request that acts as an acknowledgement to a corresponding
/// `OutgoingMigrate` request.
#[derive(Clone, Encode, Decode, PartialEq, Eq, Debug, scale_info::TypeInfo)]
#[cfg_attr(feature = "std", derive(Serialize, Deserialize))]
#[scale_info(skip_type_params(T))]
pub struct IncomingMigrate<T: Config> {
    pub new_contract_address: EthAddress,
    pub author: <T as frame_system::pallet::Config>::AccountId,
    pub tx_hash: H256,
    pub at_height: u64,
    pub timepoint: BridgeTimepoint<T>,
    pub network_id: BridgeNetworkId<T>,
}

impl<T: Config> IncomingMigrate<T> {
    pub(crate) fn ensure_approved_target(&self) -> Result<(), Error<T>> {
        ensure!(
            crate::BridgeStatuses::<T>::get(self.network_id).ok_or(Error::<T>::UnknownNetwork)?
                == BridgeStatus::Migrating
                && crate::PendingMigrationTarget::<T>::get(self.network_id)
                    .is_some_and(|(_, target)| target == self.new_contract_address)
                && crate::PendingBridgeSignatureVersions::<T>::contains_key(self.network_id),
            Error::<T>::ContractIsNotInMigrationStage
        );
        Ok(())
    }

    pub fn prepare(&self) -> Result<(), DispatchError> {
        self.ensure_approved_target().map_err(Into::into)
    }

    pub fn cancel(&self) -> Result<(), DispatchError> {
        Ok(())
    }

    /// Updates the bridge's contract address and sets its status to `Initialized`.
    pub fn finalize(&self) -> Result<H256, DispatchError> {
        self.ensure_approved_target()?;
        let signature_version = crate::PendingBridgeSignatureVersions::<T>::take(self.network_id)
            .ok_or(Error::<T>::ContractIsNotInMigrationStage)?;
        crate::PendingMigrationTarget::<T>::remove(self.network_id);
        crate::BridgeContractAddress::<T>::insert(self.network_id, self.new_contract_address);
        crate::BridgeStatuses::<T>::insert(self.network_id, BridgeStatus::Initialized);
        crate::BridgeSignatureVersions::<T>::insert(self.network_id, signature_version);
        Ok(self.tx_hash)
    }

    pub fn timepoint(&self) -> Timepoint<T> {
        self.timepoint
    }

    pub fn author(&self) -> &<T as frame_system::pallet::Config>::AccountId {
        &self.author
    }
}
macro_rules! impl_from_for_incoming_requests {
    ($($req:ty, $var:ident);+ $(;)?) => {$(
        impl<T: Config> From<$req> for crate::IncomingRequest<T> {
            fn from(v: $req) -> Self {
                Self::$var(v)
            }
        }

        impl<T: Config> From<$req> for OffchainRequest<T> {
            fn from(v: $req) -> Self {
                Self::incoming(v.into())
            }
        }
    )+};
}

impl_from_for_incoming_requests! {
    IncomingTransfer<T>, Transfer;
    IncomingAddToken<T>, AddToken;
    IncomingChangePeers<T>, ChangePeers;
    IncomingChangePeersCompat<T>, ChangePeersCompat;
    IncomingPrepareForMigration<T>, PrepareForMigration;
    IncomingMigrate<T>, Migrate;
    IncomingCancelOutgoingRequest<T>, CancelOutgoingRequest;
}
