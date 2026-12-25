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

use crate::contract::{ContractEvent, DepositEvent};
use crate::offchain::SignatureParams;
use crate::{
    BridgeNetworkId, BridgeSignatureVersion, BridgeSignatureVersions, BridgeTimepoint, Config,
    Error, EthAddress, Pallet, PeerAccountId, RequestStatuses, SidechainAssetPrecision, Timepoint,
};
use codec::{Decode, DecodeWithMemTracking, Encode};
use common::AssetInfoProvider;
use ethabi::Token;
use ethereum_types::U256;
use frame_support::__private::log::warn;
use frame_support::dispatch::DispatchResult;
use frame_support::ensure;
use frame_support::sp_runtime::app_crypto::sp_core;
use frame_support::traits::Get;
pub use incoming::*;
pub use outgoing::*;
#[cfg(feature = "std")]
use serde::{Deserialize, Serialize};
use sp_core::H256;
use sp_io::hashing::blake2_256;
use sp_runtime::DispatchError;
use sp_std::prelude::*;

pub mod encode_packed;
mod incoming;
mod outgoing;

type Assets<T> = assets::Pallet<T>;

/// Outgoing (Thischain->Sidechain) request.
///
/// Each request, has the following properties: author, nonce, network ID, and hash (calculates
/// just-in-time).
/// And the following methods: validate, prepare, finalize, cancel.
#[derive(Clone, Encode, Decode, PartialEq, Eq, Debug, scale_info::TypeInfo)]
#[cfg_attr(feature = "std", derive(Serialize, Deserialize))]
#[scale_info(skip_type_params(T))]
pub enum OutgoingRequest<T: Config> {
    /// Outgoing transfer from Substrate to Ethereum request.
    Transfer(OutgoingTransfer<T>),
    /// 'Add new Substrate asset' request.
    AddAsset(OutgoingAddAsset<T>),
    /// 'Add new Ethereum token' request.
    AddToken(OutgoingAddToken<T>),
    /// 'Add peer' request.
    AddPeer(OutgoingAddPeer<T>),
    /// 'Remove peer' request.
    RemovePeer(OutgoingRemovePeer<T>),
    /// 'Prepare for migration' request.
    PrepareForMigration(OutgoingPrepareForMigration<T>),
    /// 'Migrate' request.
    Migrate(OutgoingMigrate<T>),
    /// 'Add peer compat' request.
    AddPeerCompat(OutgoingAddPeerCompat<T>),
    /// 'Remove peer compat' request.
    RemovePeerCompat(OutgoingRemovePeerCompat<T>),
}

impl<T: Config> OutgoingRequest<T> {
    pub fn author(&self) -> &<T as frame_system::pallet::Config>::AccountId {
        match self {
            OutgoingRequest::Transfer(transfer) => &transfer.from,
            OutgoingRequest::AddAsset(request) => &request.author,
            OutgoingRequest::AddToken(request) => &request.author,
            OutgoingRequest::AddPeer(request) => &request.author,
            OutgoingRequest::RemovePeer(request) => &request.author,
            OutgoingRequest::PrepareForMigration(request) => &request.author,
            OutgoingRequest::Migrate(request) => &request.author,
            OutgoingRequest::AddPeerCompat(request) => &request.author,
            OutgoingRequest::RemovePeerCompat(request) => &request.author,
        }
    }

    /// Encodes the request to a corresponding Ethereum contract function's arguments.
    /// Also, serializes some parameters with `encode` to be signed by peers.
    pub fn to_eth_abi(&self, tx_hash: H256) -> Result<OutgoingRequestEncoded, Error<T>> {
        match self {
            OutgoingRequest::Transfer(transfer) => transfer
                .to_eth_abi(tx_hash)
                .map(OutgoingRequestEncoded::Transfer),
            OutgoingRequest::AddAsset(request) => request
                .to_eth_abi(tx_hash)
                .map(OutgoingRequestEncoded::AddAsset),
            OutgoingRequest::AddToken(request) => request
                .to_eth_abi(tx_hash)
                .map(OutgoingRequestEncoded::AddToken),
            OutgoingRequest::AddPeer(request) => request
                .to_eth_abi(tx_hash)
                .map(OutgoingRequestEncoded::AddPeer),
            OutgoingRequest::RemovePeer(request) => request
                .to_eth_abi(tx_hash)
                .map(OutgoingRequestEncoded::RemovePeer),
            OutgoingRequest::PrepareForMigration(request) => request
                .to_eth_abi(tx_hash)
                .map(OutgoingRequestEncoded::PrepareForMigration),
            OutgoingRequest::Migrate(request) => request
                .to_eth_abi(tx_hash)
                .map(OutgoingRequestEncoded::Migrate),
            OutgoingRequest::AddPeerCompat(request) => request
                .to_eth_abi(tx_hash)
                .map(OutgoingRequestEncoded::AddPeer),
            OutgoingRequest::RemovePeerCompat(request) => request
                .to_eth_abi(tx_hash)
                .map(OutgoingRequestEncoded::RemovePeer),
        }
    }

    pub(crate) fn to_eth_abi_for_registration(
        &self,
        hash: H256,
    ) -> Result<OutgoingRequestEncoded, Error<T>> {
        match self {
            Self::Transfer(r) => r
                .to_current_eth_abi(hash)
                .map(OutgoingRequestEncoded::Transfer),
            Self::AddPeerCompat(r) => r
                .encode_compat(hash, true)
                .map(OutgoingRequestEncoded::AddPeer),
            Self::RemovePeerCompat(r) => r
                .encode_compat(hash, true)
                .map(OutgoingRequestEncoded::RemovePeer),
            _ => self.to_eth_abi(hash),
        }
    }

    pub(crate) fn to_eth_abi_for_settlement(
        &self,
        hash: H256,
    ) -> Result<OutgoingRequestEncoded, Error<T>> {
        let encoded = self.to_eth_abi(hash)?;
        if let Some(original) = crate::OutgoingSigningDigests::<T>::get(self.network_id(), hash) {
            if self.requires_val_master_domain() {
                crate::Pallet::<T>::ensure_val_master_epoch(hash)?;
            }
            ensure!(
                common::eth::prepare_message(encoded.as_raw()).serialize() == original,
                Error::<T>::RequestIsNotReady
            );
        }
        Ok(encoded)
    }

    pub fn network_id(&self) -> T::NetworkId {
        match self {
            OutgoingRequest::Transfer(request) => request.network_id,
            OutgoingRequest::AddAsset(request) => request.network_id,
            OutgoingRequest::AddToken(request) => request.network_id,
            OutgoingRequest::AddPeer(request) => request.network_id,
            OutgoingRequest::RemovePeer(request) => request.network_id,
            OutgoingRequest::PrepareForMigration(request) => request.network_id,
            OutgoingRequest::Migrate(request) => request.network_id,
            OutgoingRequest::AddPeerCompat(request) => request.network_id,
            OutgoingRequest::RemovePeerCompat(request) => request.network_id,
        }
    }

    fn timepoint(&self) -> Timepoint<T> {
        match self {
            OutgoingRequest::Transfer(request) => request.timepoint,
            OutgoingRequest::AddAsset(request) => request.timepoint,
            OutgoingRequest::AddToken(request) => request.timepoint,
            OutgoingRequest::AddPeer(request) => request.timepoint,
            OutgoingRequest::RemovePeer(request) => request.timepoint,
            OutgoingRequest::PrepareForMigration(request) => request.timepoint,
            OutgoingRequest::Migrate(request) => request.timepoint,
            OutgoingRequest::AddPeerCompat(request) => request.timepoint,
            OutgoingRequest::RemovePeerCompat(request) => request.timepoint,
        }
    }

    /// Checks that the request can be initiated (e.g., verifies that an account has
    /// sufficient funds for transfer).
    fn validate(&self) -> Result<(), DispatchError> {
        crate::recovery::ensure_outgoing_active::<T>(
            self.network_id(),
            OffchainRequest::outgoing(self.clone()).hash(),
        )?;
        self.validate_payload()
    }

    pub(crate) fn validate_payload(&self) -> Result<(), DispatchError> {
        match self {
            OutgoingRequest::Transfer(request) => request.validate(),
            OutgoingRequest::AddAsset(request) => request.validate(),
            OutgoingRequest::AddToken(request) => request.validate().map(|_| ()),
            OutgoingRequest::AddPeer(request) => request.validate().map(|_| ()),
            OutgoingRequest::RemovePeer(request) => request.validate().map(|_| ()),
            OutgoingRequest::PrepareForMigration(request) => request.validate().map(|_| ()),
            OutgoingRequest::Migrate(request) => request.validate().map(|_| ()),
            OutgoingRequest::AddPeerCompat(request) => request.validate().map(|_| ()),
            OutgoingRequest::RemovePeerCompat(request) => request.validate().map(|_| ()),
        }
    }

    fn prepare(&self, tx_hash: H256) -> Result<(), DispatchError> {
        crate::recovery::ensure_outgoing_active::<T>(self.network_id(), tx_hash)?;
        match self {
            OutgoingRequest::Transfer(request) => request.prepare(tx_hash),
            OutgoingRequest::AddAsset(request) => request.prepare(()),
            OutgoingRequest::AddToken(request) => request.prepare(()),
            OutgoingRequest::AddPeer(request) => request.prepare(()),
            OutgoingRequest::RemovePeer(request) => request.prepare(()),
            OutgoingRequest::PrepareForMigration(request) => request.prepare(()),
            OutgoingRequest::Migrate(request) => request.prepare(tx_hash),
            OutgoingRequest::AddPeerCompat(request) => request.prepare(()),
            OutgoingRequest::RemovePeerCompat(request) => request.prepare(()),
        }?;
        let (compat, address, added) = match self {
            Self::AddPeer(r) => (false, r.peer_address, true),
            Self::RemovePeer(r) => (false, r.peer_address, false),
            Self::AddPeerCompat(r) => (true, r.peer_address, true),
            Self::RemovePeerCompat(r) => (true, r.peer_address, false),
            _ => return Ok(()),
        };
        crate::PendingPeerOperation::<T>::insert(
            self.network_id(),
            compat,
            (tx_hash, address, added),
        );
        Ok(())
    }

    pub(crate) fn finalize(&self, tx_hash: H256) -> Result<(), DispatchError> {
        if self.requires_val_master_domain()
            && self.peer_change().is_some()
            && crate::ValPeerApplied::<T>::contains_key(tx_hash)
        {
            Pallet::<T>::ensure_val_master_epoch(tx_hash)?;
            crate::recovery::ensure_outgoing_active::<T>(self.network_id(), tx_hash)?;
            return Ok(());
        }
        if let Self::Transfer(transfer) = self {
            if transfer.uses_legacy_master_contract_path()
                && crate::ReauthorizedValWithdrawals::<T>::contains_key(tx_hash)
            {
                crate::Pallet::<T>::ensure_val_approval_or_settlement(
                    transfer.network_id,
                    tx_hash,
                )?;
                crate::Pallet::<T>::ensure_val_master_epoch(tx_hash)?;
                let encoded = transfer.to_current_eth_abi(tx_hash)?;
                crate::Pallet::<T>::committed_approval_message(
                    transfer.network_id,
                    tx_hash,
                    &encoded.raw,
                )?;
                if !crate::ReauthorizedValWithdrawals::<T>::get(tx_hash)
                    .is_some_and(|r| r.locally_finalized)
                {
                    transfer.finalize(tx_hash)?;
                    crate::ReauthorizedValWithdrawals::<T>::mutate(tx_hash, |record| {
                        if let Some(record) = record {
                            record.locally_finalized = true;
                        }
                    });
                }
                // ApprovalsReady at reauthorization proves the original native
                // finalization already completed all custody and notifier work.
                return Ok(());
            }
        }
        crate::recovery::ensure_outgoing_active::<T>(self.network_id(), tx_hash)?;
        match self {
            OutgoingRequest::Transfer(request) => request.finalize(tx_hash),
            OutgoingRequest::AddAsset(request) => request.finalize(),
            OutgoingRequest::AddToken(request) => request.finalize(),
            OutgoingRequest::AddPeer(request) => request.finalize(),
            OutgoingRequest::RemovePeer(request) => request.finalize(),
            OutgoingRequest::PrepareForMigration(request) => request.finalize(),
            OutgoingRequest::Migrate(request) => request.finalize(tx_hash),
            OutgoingRequest::AddPeerCompat(request) => request.finalize(),
            OutgoingRequest::RemovePeerCompat(request) => request.finalize(),
        }
    }

    pub fn cancel(&self) -> Result<(), DispatchError> {
        let hash = OffchainRequest::outgoing(self.clone()).hash();
        let network = self.network_id();
        crate::recovery::ensure_outgoing_active::<T>(network, hash)?;
        let compat = match self {
            Self::AddPeer(_) | Self::RemovePeer(_) => Some(false),
            Self::AddPeerCompat(_) | Self::RemovePeerCompat(_) => Some(true),
            _ => None,
        };
        if let Some(compat) = compat {
            ensure!(
                crate::PendingPeerOperation::<T>::get(network, compat)
                    .is_some_and(|(operation, _, _)| operation == hash),
                Error::<T>::WrongPendingPeer
            );
        }
        match self {
            OutgoingRequest::Transfer(request) => request.cancel(),
            OutgoingRequest::AddAsset(request) => request.cancel(),
            OutgoingRequest::AddToken(request) => request.cancel(),
            OutgoingRequest::AddPeer(request) => request.cancel(),
            OutgoingRequest::RemovePeer(request) => request.cancel(),
            OutgoingRequest::PrepareForMigration(request) => request.cancel(),
            OutgoingRequest::Migrate(request) => request.cancel(hash),
            OutgoingRequest::AddPeerCompat(request) => request.cancel(),
            OutgoingRequest::RemovePeerCompat(request) => request.cancel(),
        }?;
        if let Some(compat) = compat {
            if crate::ValMasterRequestEpoch::<T>::contains_key(hash) {
                crate::ValMasterPeerAck::<T>::remove(hash);
            }
            crate::PendingPeerOperation::<T>::remove(network, compat);
            if !compat && network == T::GetEthNetworkId::get() {
                crate::PendingEthPeersSync::<T>::kill();
            }
        }
        Ok(())
    }

    pub fn is_allowed_during_migration(&self) -> bool {
        matches!(self, OutgoingRequest::Migrate(_))
    }

    pub fn should_be_skipped(&self) -> bool {
        match self {
            OutgoingRequest::AddPeerCompat(req) => req.should_be_skipped(),
            OutgoingRequest::RemovePeer(req) => req.should_be_skipped(),
            _ => false,
        }
    }

    pub(crate) fn peer_change(&self) -> Option<(&T::AccountId, EthAddress, bool, bool)> {
        match self {
            Self::AddPeer(r) => Some((&r.peer_account_id, r.peer_address, true, false)),
            Self::RemovePeer(r) => Some((&r.peer_account_id, r.peer_address, false, false)),
            Self::AddPeerCompat(r) => Some((&r.peer_account_id, r.peer_address, true, true)),
            Self::RemovePeerCompat(r) => Some((&r.peer_account_id, r.peer_address, false, true)),
            _ => None,
        }
    }

    pub(crate) fn ensure_val_master_actors(&self) -> Result<(), Error<T>> {
        use common::recovery::{
            attacker_registry_account_key, attacker_registry_evm_key, ATTACKER_ACCOUNT,
            ATTACKER_EVM,
        };
        let guard = |account: &T::AccountId| -> Result<(), Error<T>> {
            let native: [u8; 32] = account
                .encode()
                .try_into()
                .map_err(|_| Error::<T>::InvalidFunctionInput)?;
            ensure!(
                native != ATTACKER_ACCOUNT
                    && !sp_io::storage::exists(&attacker_registry_account_key(&native)),
                Error::<T>::RecoveryHalted
            );
            Ok(())
        };
        let address_guard = |address: EthAddress| -> Result<(), Error<T>> {
            ensure!(
                address.0 != ATTACKER_EVM
                    && !sp_io::storage::exists(&attacker_registry_evm_key(&address.0)),
                Error::<T>::RecoveryHalted
            );
            Ok(())
        };
        if let Self::Transfer(t) = self {
            guard(&t.from)?;
            return address_guard(t.to);
        }
        if let Some((who, address, _, _)) = self.peer_change() {
            guard(self.author())?;
            guard(who)?;
            return address_guard(address);
        }
        Err(Error::<T>::InvalidFunctionInput)
    }

    pub(crate) fn signs_val_master(&self) -> bool {
        self.network_id() == T::GetEthNetworkId::get()
            && match self {
                Self::Transfer(r) => r.uses_legacy_master_contract_path(),
                Self::AddPeerCompat(_) | Self::RemovePeerCompat(_) => true,
                _ => false,
            }
    }

    pub(crate) fn requires_val_master_domain(&self) -> bool {
        self.network_id() == T::GetEthNetworkId::get()
            && match self {
                Self::Transfer(r) => r.uses_legacy_master_contract_path(),
                Self::AddPeer(_)
                | Self::RemovePeer(_)
                | Self::AddPeerCompat(_)
                | Self::RemovePeerCompat(_) => true,
                _ => false,
            }
    }

    /// Whether this request can produce a new, operation-specific sidechain approval.
    /// Keep the historical encoders available for settlement of existing approvals.
    pub(crate) fn ensure_signing_domain(&self) -> Result<(), Error<T>> {
        let network = self.network_id();
        let permitted = match self {
            _ if self.requires_val_master_domain() => {
                crate::Pallet::<T>::active_val_master_domain()?;
                BridgeSignatureVersions::<T>::get(network) == BridgeSignatureVersion::V3
            }
            Self::AddPeerCompat(_) | Self::RemovePeerCompat(_) => false,
            Self::Migrate(migration)
                if migration.new_signature_version != BridgeSignatureVersion::V3 =>
            {
                false
            }
            // V1 and V2 share packed signing domains across contract methods.
            _ => BridgeSignatureVersions::<T>::get(network) == BridgeSignatureVersion::V3,
        };
        ensure!(permitted, Error::<T>::WeakLegacySigningDisabled);
        Ok(())
    }
}

/// Types of transaction-requests that can be made from a sidechain.
#[derive(
    Clone, Copy, Encode, Decode, DecodeWithMemTracking, Debug, PartialEq, Eq, scale_info::TypeInfo,
)]
#[cfg_attr(feature = "std", derive(Serialize, Deserialize))]
pub enum IncomingTransactionRequestKind {
    Transfer,
    AddAsset,
    AddPeer,
    RemovePeer,
    PrepareForMigration,
    Migrate,
    AddPeerCompat,
    RemovePeerCompat,
    /// A special case of transferring XOR asset with post-taking fees.
    TransferXOR,
    /// Public hint for a secondary deposit at this receipt-local log ordinal.
    TransferAt(u32),
}

/// Types of meta-requests that can be made.
#[derive(
    Clone, Copy, Encode, Decode, DecodeWithMemTracking, Debug, PartialEq, Eq, scale_info::TypeInfo,
)]
#[cfg_attr(feature = "std", derive(Serialize, Deserialize))]
pub enum IncomingMetaRequestKind {
    CancelOutgoingRequest,
    MarkAsDone,
}

/// Types of requests that can be made from a sidechain.
#[derive(
    Clone, Copy, Encode, Decode, DecodeWithMemTracking, Debug, PartialEq, Eq, scale_info::TypeInfo,
)]
#[cfg_attr(feature = "std", derive(Serialize, Deserialize))]
pub enum IncomingRequestKind {
    Transaction(IncomingTransactionRequestKind),
    Meta(IncomingMetaRequestKind),
}

impl From<IncomingTransactionRequestKind> for IncomingRequestKind {
    fn from(v: IncomingTransactionRequestKind) -> Self {
        Self::Transaction(v)
    }
}

impl From<IncomingMetaRequestKind> for IncomingRequestKind {
    fn from(v: IncomingMetaRequestKind) -> Self {
        Self::Meta(v)
    }
}

impl IncomingTransactionRequestKind {
    pub(crate) fn peer_change_direction(self) -> Option<bool> {
        match self {
            Self::AddPeer | Self::AddPeerCompat => Some(true),
            Self::RemovePeer | Self::RemovePeerCompat => Some(false),
            _ => None,
        }
    }

    /// Returns `true` if the request should be used with XOR and VAL contracts.
    pub fn is_compat(&self) -> bool {
        *self == Self::AddPeerCompat || *self == Self::RemovePeerCompat
    }
}

/// Offsets into the complete ordered Ethereum transaction receipt, including non-deposit logs.
#[derive(
    Clone, Copy, Encode, Decode, DecodeWithMemTracking, PartialEq, Eq, Debug, scale_info::TypeInfo,
)]
#[cfg_attr(feature = "std", derive(Serialize, Deserialize))]
pub struct DepositPosition {
    pub first: u32,
    pub index: u32,
}

impl DepositPosition {
    pub fn replay_key(self, transaction: H256) -> H256 {
        if self.first == self.index {
            transaction
        } else {
            deposit_log_key(transaction, self.index)
        }
    }
}

pub fn deposit_log_key(transaction: H256, index: u32) -> H256 {
    (b"hashi-deposit-log-v1", transaction, index)
        .using_encoded(blake2_256)
        .into()
}

/// Incoming (Sidechain->Thischain) request.
///
/// Each request, has the following properties: transaction hash, height, network ID, and timepoint.
/// And the following methods: validate, prepare, finalize, cancel.
#[derive(Clone, Encode, Decode, PartialEq, Eq, Debug, scale_info::TypeInfo)]
#[cfg_attr(feature = "std", derive(Serialize, Deserialize))]
#[scale_info(skip_type_params(T))]
pub enum IncomingRequest<T: Config> {
    Transfer(IncomingTransfer<T>),
    AddToken(IncomingAddToken<T>),
    ChangePeers(IncomingChangePeers<T>),
    CancelOutgoingRequest(IncomingCancelOutgoingRequest<T>),
    MarkAsDone(IncomingMarkAsDoneRequest<T>),
    PrepareForMigration(IncomingPrepareForMigration<T>),
    Migrate(IncomingMigrate<T>),
    ChangePeersCompat(IncomingChangePeersCompat<T>),
    #[codec(index = 8)]
    DepositLog(IncomingTransfer<T>, DepositPosition),
}

impl<T: Config> codec::DecodeWithMemTracking for IncomingRequest<T> {}

impl<T: Config> IncomingRequest<T> {
    pub(crate) fn as_transfer(&self) -> Option<&IncomingTransfer<T>> {
        match self {
            Self::Transfer(transfer) | Self::DepositLog(transfer, _) => Some(transfer),
            _ => None,
        }
    }

    pub fn try_from_contract_event(
        event: ContractEvent<EthAddress, <T as frame_system::pallet::Config>::AccountId, U256>,
        incoming_request: LoadIncomingTransactionRequest<T>,
        at_height: u64,
    ) -> Result<Self, Error<T>> {
        let network_id = incoming_request.network_id;
        let timepoint = incoming_request.timepoint;
        let author = incoming_request.author;
        let tx_hash = incoming_request.hash;

        let req = match event {
            ContractEvent::Deposit(DepositEvent {
                destination: to,
                amount,
                token: token_address,
                sidechain_asset: raw_asset_id,
            }) => {
                let (asset_id, asset_kind) = Pallet::<T>::get_asset_by_raw_asset_id(
                    raw_asset_id,
                    &token_address,
                    network_id,
                )?
                .ok_or(Error::<T>::UnsupportedAssetId)?;
                let denomination_factor =
                    Pallet::<T>::bridge_denomination_factor(network_id, &asset_id);
                let amount = u128::try_from(
                    amount
                        .checked_div(denomination_factor.into())
                        .ok_or(Error::<T>::FailedToApplyDenomination)?,
                )
                .map_err(|_| Error::<T>::InvalidAmount)?;
                let amount = if !asset_kind.is_owned() {
                    let sidechain_precision =
                        SidechainAssetPrecision::<T>::get(network_id, &asset_id);
                    let thischain_precision = assets::Pallet::<T>::get_asset_info(&asset_id).2;
                    Pallet::<T>::convert_precision(
                        sidechain_precision,
                        thischain_precision,
                        amount,
                    )?
                    .0
                } else {
                    amount
                };
                IncomingRequest::Transfer(IncomingTransfer {
                    from: Default::default(),
                    to,
                    asset_id,
                    asset_kind,
                    amount,
                    author,
                    tx_hash,
                    at_height,
                    timepoint,
                    network_id,
                    should_take_fee: false,
                })
            }
            ContractEvent::ChangePeers(peer_address, removed) => {
                let peer_account_id = PeerAccountId::<T>::get(network_id, &peer_address);
                ensure!(
                    removed || peer_account_id.is_some(),
                    Error::<T>::UnknownPeerAddress
                );
                IncomingRequest::ChangePeers(IncomingChangePeers {
                    peer_account_id,
                    peer_address,
                    removed,
                    author,
                    tx_hash,
                    at_height,
                    timepoint,
                    network_id,
                })
            }
            ContractEvent::PreparedForMigration => {
                IncomingRequest::PrepareForMigration(IncomingPrepareForMigration {
                    author,
                    tx_hash,
                    at_height,
                    timepoint,
                    network_id,
                })
            }
            ContractEvent::Migrated(to) => IncomingRequest::Migrate(IncomingMigrate {
                new_contract_address: to,
                author,
                tx_hash,
                at_height,
                timepoint,
                network_id,
            }),
        };
        Ok(req)
    }

    pub fn hash(&self) -> H256 {
        match self {
            IncomingRequest::Transfer(request) | IncomingRequest::DepositLog(request, _) => {
                request.tx_hash
            }
            IncomingRequest::AddToken(request) => request.tx_hash,
            IncomingRequest::ChangePeers(request) => request.tx_hash,
            IncomingRequest::CancelOutgoingRequest(request) => request.initial_request_hash,
            IncomingRequest::MarkAsDone(request) => request.initial_request_hash,
            IncomingRequest::PrepareForMigration(request) => request.tx_hash,
            IncomingRequest::Migrate(request) => request.tx_hash,
            IncomingRequest::ChangePeersCompat(request) => request.tx_hash,
        }
    }

    pub fn network_id(&self) -> T::NetworkId {
        match self {
            IncomingRequest::Transfer(request) | IncomingRequest::DepositLog(request, _) => {
                request.network_id
            }
            IncomingRequest::AddToken(request) => request.network_id,
            IncomingRequest::ChangePeers(request) => request.network_id,
            IncomingRequest::CancelOutgoingRequest(request) => request.network_id,
            IncomingRequest::MarkAsDone(request) => request.network_id,
            IncomingRequest::PrepareForMigration(request) => request.network_id,
            IncomingRequest::Migrate(request) => request.network_id,
            IncomingRequest::ChangePeersCompat(request) => request.network_id,
        }
    }

    /// A sidechain height at which the sidechain transaction was added.
    pub(crate) fn at_height(&self) -> u64 {
        match self {
            IncomingRequest::Transfer(request) | IncomingRequest::DepositLog(request, _) => {
                request.at_height
            }
            IncomingRequest::AddToken(request) => request.at_height,
            IncomingRequest::ChangePeers(request) => request.at_height,
            IncomingRequest::CancelOutgoingRequest(request) => request.at_height,
            IncomingRequest::MarkAsDone(request) => request.at_height,
            IncomingRequest::PrepareForMigration(request) => request.at_height,
            IncomingRequest::Migrate(request) => request.at_height,
            IncomingRequest::ChangePeersCompat(request) => request.at_height,
        }
    }

    pub fn validate(&self) -> Result<(), DispatchError> {
        match self {
            IncomingRequest::Transfer(request) | IncomingRequest::DepositLog(request, _) => {
                request.validate()
            }
            IncomingRequest::AddToken(request) => request.validate(),
            IncomingRequest::ChangePeers(_request) => Ok(()),
            IncomingRequest::CancelOutgoingRequest(request) => request.validate(),
            IncomingRequest::MarkAsDone(request) => request.validate(),
            IncomingRequest::PrepareForMigration(_request) => Ok(()),
            IncomingRequest::Migrate(_request) => Ok(()),
            IncomingRequest::ChangePeersCompat(request) => request.validate(),
        }
    }

    pub fn prepare(&self) -> Result<(), DispatchError> {
        match self {
            IncomingRequest::Transfer(request) | IncomingRequest::DepositLog(request, _) => {
                request.prepare()
            }
            IncomingRequest::AddToken(_request) => Ok(()),
            IncomingRequest::ChangePeers(_request) => Ok(()),
            IncomingRequest::CancelOutgoingRequest(request) => request.prepare(),
            IncomingRequest::MarkAsDone(request) => request.prepare(),
            IncomingRequest::PrepareForMigration(request) => request.prepare(),
            IncomingRequest::Migrate(request) => request.prepare(),
            IncomingRequest::ChangePeersCompat(_request) => Ok(()),
        }
    }

    pub fn cancel(&self) -> Result<(), DispatchError> {
        match self {
            IncomingRequest::Transfer(request) | IncomingRequest::DepositLog(request, _) => {
                request.cancel()
            }
            IncomingRequest::AddToken(_request) => Ok(()),
            IncomingRequest::ChangePeers(_request) => Ok(()),
            IncomingRequest::CancelOutgoingRequest(request) => request.cancel(),
            IncomingRequest::MarkAsDone(request) => request.cancel(),
            IncomingRequest::PrepareForMigration(request) => request.cancel(),
            IncomingRequest::Migrate(request) => request.cancel(),
            IncomingRequest::ChangePeersCompat(_request) => Ok(()),
        }
    }

    pub fn finalize(&self) -> Result<H256, DispatchError> {
        match self {
            IncomingRequest::Transfer(request) => request.finalize(),
            IncomingRequest::DepositLog(request, position) => {
                request.finalize_deposit_log(*position)
            }
            IncomingRequest::AddToken(request) => request.finalize(),
            IncomingRequest::ChangePeers(request) => request.finalize(),
            IncomingRequest::CancelOutgoingRequest(request) => request.finalize(),
            IncomingRequest::MarkAsDone(request) => request.finalize(),
            IncomingRequest::PrepareForMigration(request) => request.finalize(),
            IncomingRequest::Migrate(request) => request.finalize(),
            IncomingRequest::ChangePeersCompat(request) => request.finalize(),
        }
    }

    /// A timepoint at which the request was registered in thischain. Used my the `bridge-multisig`
    /// pallet.
    pub fn timepoint(&self) -> Timepoint<T> {
        match self {
            IncomingRequest::Transfer(request) | IncomingRequest::DepositLog(request, _) => {
                request.timepoint()
            }
            IncomingRequest::AddToken(request) => request.timepoint(),
            IncomingRequest::ChangePeers(request) => request.timepoint(),
            IncomingRequest::CancelOutgoingRequest(request) => request.timepoint(),
            IncomingRequest::MarkAsDone(request) => request.timepoint(),
            IncomingRequest::PrepareForMigration(request) => request.timepoint(),
            IncomingRequest::Migrate(request) => request.timepoint(),
            IncomingRequest::ChangePeersCompat(request) => request.timepoint(),
        }
    }

    pub fn author(&self) -> &<T as frame_system::pallet::Config>::AccountId {
        match self {
            IncomingRequest::Transfer(request) | IncomingRequest::DepositLog(request, _) => {
                request.author()
            }
            IncomingRequest::AddToken(request) => request.author(),
            IncomingRequest::ChangePeers(request) => request.author(),
            IncomingRequest::CancelOutgoingRequest(request) => request.author(),
            IncomingRequest::MarkAsDone(request) => request.author(),
            IncomingRequest::PrepareForMigration(request) => request.author(),
            IncomingRequest::Migrate(request) => request.author(),
            IncomingRequest::ChangePeersCompat(request) => request.author(),
        }
    }

    pub(crate) fn peer_change_kind(&self) -> Option<IncomingTransactionRequestKind> {
        use IncomingTransactionRequestKind as Kind;
        match self {
            Self::ChangePeers(peer) if peer.removed => Some(Kind::RemovePeer),
            Self::ChangePeers(_) => Some(Kind::AddPeer),
            Self::ChangePeersCompat(peer) if peer.added => Some(Kind::AddPeerCompat),
            Self::ChangePeersCompat(_) => Some(Kind::RemovePeerCompat),
            _ => None,
        }
    }

    /// Each governed leg has a scoped replay identity unless it was registered
    /// under the original raw transaction key.
    pub fn replay_key(&self) -> H256 {
        if let Self::DepositLog(transfer, pos) = self {
            return pos.replay_key(transfer.tx_hash);
        }
        self.peer_change_kind()
            .and_then(|kind| {
                Pallet::<T>::peer_change_load_with_key(self.network_id(), self.hash(), kind)
            })
            .map_or_else(|| self.hash(), |(key, _, _)| key)
    }

    /// Administrative acknowledgements can settle only an active native operation.
    /// A later peer rotation cannot consume an old public load.
    pub(crate) fn ensure_control_binding(&self) -> Result<(), Error<T>> {
        let (kind, address, account) = match self {
            Self::Migrate(request) => return request.ensure_approved_target(),
            Self::ChangePeers(peer) => (
                if peer.removed {
                    IncomingTransactionRequestKind::RemovePeer
                } else {
                    IncomingTransactionRequestKind::AddPeer
                },
                peer.peer_address,
                peer.peer_account_id.as_ref(),
            ),
            Self::ChangePeersCompat(peer) => {
                ensure!(
                    peer.contract == ChangePeersContract::VAL,
                    Error::<T>::DeprecatedLegacyXor
                );
                (
                    if peer.added {
                        IncomingTransactionRequestKind::AddPeerCompat
                    } else {
                        IncomingTransactionRequestKind::RemovePeerCompat
                    },
                    peer.peer_address,
                    Some(&peer.peer_account_id),
                )
            }
            _ => return Ok(()),
        };
        let net = self.network_id();
        let hash = self.hash();
        let Some((key, load, bound)) = Pallet::<T>::peer_change_load_with_key(net, hash, kind)
        else {
            return Err(Error::<T>::NoPendingPeer);
        };
        let (active, expected_address, added) =
            crate::PendingPeerOperation::<T>::get(net, kind.is_compat())
                .ok_or(Error::<T>::NoPendingPeer)?;
        let pending = crate::PendingPeer::<T>::get(net).ok_or(Error::<T>::NoPendingPeer)?;
        ensure!(
            load.hash == hash
                && load.network_id == net
                && load.kind == kind
                && &load.author == self.author()
                && load.timepoint == self.timepoint()
                && active == bound
                && expected_address == address
                && Some(added) == kind.peer_change_direction()
                && account == Some(&pending),
            Error::<T>::WrongPendingPeer
        );
        if net == T::GetEthNetworkId::get()
            && crate::ValMasterRequestEpoch::<T>::contains_key(active)
        {
            let epoch = crate::ValMasterRequestEpoch::<T>::get(active)
                .ok_or(Error::<T>::WeakLegacySigningDisabled)?;
            Pallet::<T>::val_master_domain_for_epoch(epoch)?;
            crate::recovery::ensure_peer_receipt_active::<T>(net, hash, key)?;
            let Some(OffchainRequest::Outgoing(outgoing, stored)) =
                crate::Requests::<T>::get(net, active)
            else {
                return Err(Error::<T>::UnknownRequest);
            };
            ensure!(
                stored == active
                    && outgoing.network_id() == net
                    && outgoing.peer_change() == Some((&pending, address, added, kind.is_compat())),
                Error::<T>::WrongPendingPeer
            );
            crate::recovery::ensure_outgoing_active::<T>(net, active)?;
            outgoing.ensure_val_master_actors()?;
        }
        ensure!(
            matches!(
                RequestStatuses::<T>::get(net, active),
                Some(RequestStatus::ApprovalsReady | RequestStatus::Done)
            ) || (net == T::GetEthNetworkId::get()
                && crate::ValPeerApplied::<T>::contains_key(active)),
            Error::<T>::RequestIsNotReady
        );
        Ok(())
    }

    /// Check that the incoming requests still exists on Sidechain.
    pub fn check_existence(&self) -> Result<bool, Error<T>> {
        let network_id = self.network_id();
        let kind = match self {
            IncomingRequest::DepositLog(transfer, position) => {
                return Pallet::<T>::reobserve_deposit_log(transfer, *position);
            }
            IncomingRequest::Transfer(_) => IncomingTransactionRequestKind::Transfer,
            IncomingRequest::ChangePeers(peer) if peer.removed => {
                IncomingTransactionRequestKind::RemovePeer
            }
            IncomingRequest::ChangePeers(_) => IncomingTransactionRequestKind::AddPeer,
            IncomingRequest::ChangePeersCompat(peer) if peer.added => {
                IncomingTransactionRequestKind::AddPeerCompat
            }
            IncomingRequest::ChangePeersCompat(_) => {
                IncomingTransactionRequestKind::RemovePeerCompat
            }
            IncomingRequest::PrepareForMigration(_) => {
                IncomingTransactionRequestKind::PrepareForMigration
            }
            IncomingRequest::Migrate(_) => IncomingTransactionRequestKind::Migrate,
            // The active Hashi ABI has no incoming token-registration event. Keep
            // any retained request pending for reconciliation.
            IncomingRequest::AddToken(_) => return Err(Error::<T>::JsonDeserializationError),
            IncomingRequest::CancelOutgoingRequest(_) => {
                return Err(Error::<T>::PublicApprovalsRequireSettlement)
            }
            IncomingRequest::MarkAsDone(request) => {
                return Pallet::<T>::mark_as_done_exists(request);
            }
        };
        let hash = self.hash();
        let load = LoadIncomingTransactionRequest::new(
            self.author().clone(),
            hash,
            self.timepoint(),
            kind,
            network_id,
        );
        if kind.peer_change_direction().is_some() {
            crate::recovery::ensure_incoming_active::<T>(self)?;
        }
        // Once resources are prepared, missing or changed evidence must neither
        // authorize finalization nor trigger automatic cancellation.
        let canonical = Pallet::<T>::load_incoming_receipt(&load)
            .and_then(|receipt| Pallet::<T>::parse_incoming_request(receipt, load))
            .map_err(|error| {
                if error.should_retry() {
                    error
                } else {
                    Error::<T>::JsonDeserializationError
                }
            })?;
        ensure!(
            canonical.encode() == self.encode(),
            Error::<T>::JsonDeserializationError
        );
        Ok(true)
    }
}

#[derive(Clone, Encode, Decode, PartialEq, Eq, Debug, scale_info::TypeInfo)]
#[cfg_attr(feature = "std", derive(Serialize, Deserialize))]
#[scale_info(skip_type_params(T))]
pub enum LoadIncomingRequest<T: Config> {
    #[codec(index = 0)]
    Transaction(LoadIncomingTransactionRequest<T>),
    #[codec(index = 1)]
    Meta(LoadIncomingMetaRequest<T>, H256),
    /// The outgoing operation authorized when this public hint was queued.
    #[codec(index = 2)]
    PeerChange(LoadIncomingTransactionRequest<T>, H256),
    /// A wallet may execute both governed legs in one Ethereum transaction.
    #[codec(index = 3)]
    GovernedPeerChange(LoadIncomingTransactionRequest<T>, H256),
    #[codec(index = 4)]
    DepositLog(LoadIncomingTransactionRequest<T>, DepositPosition),
    /// Peers matched this completed legacy transfer uniquely to the first eligible receipt log.
    #[codec(index = 5)]
    LegacyDepositLog(LoadIncomingTransactionRequest<T>, DepositPosition, H256),
}

impl<T: Config> codec::DecodeWithMemTracking for LoadIncomingRequest<T> {}

impl<T: Config> LoadIncomingRequest<T> {
    pub(crate) fn peer_receipt_key(hash: H256, kind: IncomingTransactionRequestKind) -> H256 {
        (b"hashi-peer-receipt-v1", hash, kind)
            .using_encoded(sp_io::hashing::blake2_256)
            .into()
    }

    pub fn hash(&self) -> H256 {
        match self {
            Self::GovernedPeerChange(request, _) => {
                Self::peer_receipt_key(request.hash, request.kind)
            }
            Self::DepositLog(load, pos) | Self::LegacyDepositLog(load, pos, _) => {
                pos.replay_key(load.hash)
            }
            Self::Transaction(load) => match load.kind {
                IncomingTransactionRequestKind::TransferAt(index) => {
                    deposit_log_key(load.hash, index)
                }
                _ => load.hash,
            },
            Self::PeerChange(request, _) => request.hash,
            Self::Meta(_, hash) => *hash,
        }
    }

    pub fn set_hash(&mut self, new_hash: H256) {
        match self {
            Self::Transaction(_)
            | Self::PeerChange(_, _)
            | Self::GovernedPeerChange(_, _)
            | Self::DepositLog(..)
            | Self::LegacyDepositLog(..) => {
                warn!("Attempt to set hash for a 'load transaction' request.");
            } // should not be the case
            Self::Meta(_, hash) => *hash = new_hash,
        }
    }

    pub fn network_id(&self) -> T::NetworkId {
        match self {
            Self::Transaction(request)
            | Self::PeerChange(request, _)
            | Self::DepositLog(request, _)
            | Self::LegacyDepositLog(request, _, _)
            | Self::GovernedPeerChange(request, _) => request.network_id,
            Self::Meta(request, _) => request.network_id,
        }
    }

    pub fn timepoint(&self) -> Timepoint<T> {
        match self {
            Self::Transaction(request)
            | Self::PeerChange(request, _)
            | Self::DepositLog(request, _)
            | Self::LegacyDepositLog(request, _, _)
            | Self::GovernedPeerChange(request, _) => request.timepoint,
            Self::Meta(request, _) => request.timepoint,
        }
    }

    pub fn author(&self) -> &<T as frame_system::pallet::Config>::AccountId {
        match self {
            Self::Transaction(request)
            | Self::PeerChange(request, _)
            | Self::DepositLog(request, _)
            | Self::LegacyDepositLog(request, _, _)
            | Self::GovernedPeerChange(request, _) => &request.author,
            Self::Meta(request, _) => &request.author,
        }
    }

    /// Checks that the request can be initiated.
    pub fn validate(&self) -> Result<(), DispatchError> {
        match self {
            Self::DepositLog(load, position) => {
                Pallet::<T>::validate_deposit_load(load, *position, None)
            }
            Self::LegacyDepositLog(load, position, legacy) => {
                Pallet::<T>::validate_deposit_load(load, *position, Some(*legacy))
            }
            Self::PeerChange(load, bound) | Self::GovernedPeerChange(load, bound) => {
                let governed = load.network_id == T::GetEthNetworkId::get()
                    && crate::ValMasterRequestEpoch::<T>::contains_key(bound);
                let scoped = matches!(self, Self::GovernedPeerChange(..));
                if scoped {
                    ensure!(governed, Error::<T>::WrongPendingPeer);
                    ensure!(
                        !Pallet::<T>::consumed_raw_peer_leg(load.network_id, load.hash, load.kind),
                        Error::<T>::RequestIsAlreadyRegistered
                    );
                } else if governed {
                    // Only a retained pre-upgrade binding may use the raw key.
                    ensure!(
                        Pallet::<T>::peer_change_load_with_key(
                            load.network_id,
                            load.hash,
                            load.kind
                        ) == Some((load.hash, load.clone(), *bound)),
                        Error::<T>::WrongPendingPeer
                    );
                }
                if governed {
                    crate::recovery::ensure_peer_receipt_active::<T>(
                        load.network_id,
                        load.hash,
                        self.hash(),
                    )?;
                    crate::recovery::ensure_outgoing_active::<T>(load.network_id, *bound)?;
                }
                let (active, _, added) =
                    crate::PendingPeerOperation::<T>::get(load.network_id, load.kind.is_compat())
                        .ok_or(Error::<T>::NoPendingPeer)?;
                ensure!(
                    active == *bound
                        && load.kind.peer_change_direction() == Some(added)
                        && crate::PendingPeer::<T>::contains_key(load.network_id),
                    Error::<T>::WrongPendingPeer
                );
                Ok(())
            }
            Self::Transaction(request) => {
                ensure!(
                    request.kind != IncomingTransactionRequestKind::TransferXOR
                        || !crate::migration::is_legacy_ethereum_xor_decommissioned::<T>(),
                    Error::<T>::DeprecatedLegacyXor
                );
                Ok(())
            }
            Self::Meta(request, _) => {
                match request.kind {
                    IncomingMetaRequestKind::MarkAsDone => {
                        Pallet::<T>::ensure_val_receipt_timepoint(
                            request.network_id,
                            request.hash,
                            &request.timepoint,
                            None,
                        )?;
                        Pallet::<T>::ensure_val_approval_or_settlement(
                            request.network_id,
                            request.hash,
                        )?;
                        ensure!(
                            !Pallet::<T>::is_decommissioned_legacy_ethereum_xor_outgoing_transfer_request(
                                request.network_id,
                                &request.hash,
                            ),
                            Error::<T>::DeprecatedLegacyXor
                        );
                        let request_status =
                            RequestStatuses::<T>::get(request.network_id, request.hash)
                                .ok_or(Error::<T>::UnknownRequest)?;
                        ensure!(
                            Pallet::<T>::settlement_status(
                                request.network_id,
                                request.hash,
                                &request_status
                            ),
                            Error::<T>::RequestIsNotReady
                        );
                    }
                    _ => (),
                }
                Ok(())
            }
        }
    }

    pub fn prepare(&self) -> Result<(), DispatchError> {
        Ok(())
    }

    pub fn cancel(&self) -> Result<(), DispatchError> {
        Ok(())
    }

    pub fn finalize(&self) -> DispatchResult {
        Ok(())
    }
}

/// Information needed for a request to be loaded from sidechain. Basically it's
/// a hash of the transaction and the type of the request.
#[derive(Clone, Encode, Decode, PartialEq, Eq, Debug, scale_info::TypeInfo)]
#[cfg_attr(feature = "std", derive(Serialize, Deserialize))]
#[scale_info(skip_type_params(T))]
pub struct LoadIncomingTransactionRequest<T: Config> {
    pub(crate) author: <T as frame_system::pallet::Config>::AccountId,
    pub(crate) hash: H256,
    pub(crate) timepoint: BridgeTimepoint<T>,
    pub(crate) kind: IncomingTransactionRequestKind,
    pub(crate) network_id: BridgeNetworkId<T>,
}

impl<T: Config> LoadIncomingTransactionRequest<T> {
    pub fn new(
        author: <T as frame_system::pallet::Config>::AccountId,
        hash: H256,
        timepoint: Timepoint<T>,
        kind: IncomingTransactionRequestKind,
        network_id: T::NetworkId,
    ) -> Self {
        LoadIncomingTransactionRequest {
            author,
            hash,
            timepoint,
            kind,
            network_id,
        }
    }
}

/// Information needed for a request to be loaded from sidechain. Basically it's
/// a hash of the transaction and the type of the request.
#[derive(Clone, Encode, Decode, PartialEq, Eq, Debug, scale_info::TypeInfo)]
#[cfg_attr(feature = "std", derive(Serialize, Deserialize))]
#[scale_info(skip_type_params(T))]
pub struct LoadIncomingMetaRequest<T: Config> {
    pub(crate) author: <T as frame_system::pallet::Config>::AccountId,
    pub(crate) hash: H256,
    pub(crate) timepoint: BridgeTimepoint<T>,
    pub(crate) kind: IncomingMetaRequestKind,
    pub(crate) network_id: BridgeNetworkId<T>,
}

impl<T: Config> LoadIncomingMetaRequest<T> {
    pub fn new(
        author: <T as frame_system::pallet::Config>::AccountId,
        hash: H256,
        timepoint: Timepoint<T>,
        kind: IncomingMetaRequestKind,
        network_id: T::NetworkId,
    ) -> Self {
        LoadIncomingMetaRequest {
            author,
            hash,
            timepoint,
            kind,
            network_id,
        }
    }
}

/// A bridge operation handled by off-chain workers.
#[derive(Clone, Encode, Decode, PartialEq, Eq, Debug, scale_info::TypeInfo)]
#[cfg_attr(feature = "std", derive(Serialize, Deserialize))]
#[scale_info(skip_type_params(T))]
pub enum OffchainRequest<T: Config> {
    /// Thischain->Sidechain request with its hash.
    Outgoing(OutgoingRequest<T>, H256),
    /// Information required to load a corresponding incoming request from the sidechain network.
    LoadIncoming(LoadIncomingRequest<T>),
    /// Sidechain->Thischain request with its hash.
    Incoming(IncomingRequest<T>, H256),
}

impl<T: Config> OffchainRequest<T> {
    pub fn outgoing(request: OutgoingRequest<T>) -> Self {
        let mut request = Self::Outgoing(request, H256::zero());
        let hash = request.using_encoded(blake2_256);
        request.set_hash(H256(hash));
        request
    }

    pub fn load_incoming_meta(request: LoadIncomingMetaRequest<T>) -> Self {
        let mut request = Self::LoadIncoming(LoadIncomingRequest::Meta(request, H256::zero()));
        let hash = request.using_encoded(blake2_256);
        request.set_hash(H256(hash));
        request
    }

    pub fn incoming(request: IncomingRequest<T>) -> Self {
        let mut request = Self::Incoming(request, H256::zero());
        let hash = request.using_encoded(blake2_256);
        request.set_hash(H256(hash));
        request
    }

    /// Calculates or returns an already calculated request hash.
    pub fn hash(&self) -> H256 {
        match self {
            OffchainRequest::Outgoing(_request, hash) => *hash,
            OffchainRequest::LoadIncoming(request) => request.hash(),
            OffchainRequest::Incoming(_request, hash) => *hash,
        }
    }

    /// Calculates or returns an already calculated request hash.
    fn set_hash(&mut self, new_hash: H256) {
        match self {
            OffchainRequest::Outgoing(_request, hash) => *hash = new_hash,
            OffchainRequest::LoadIncoming(request) => request.set_hash(new_hash),
            OffchainRequest::Incoming(_request, hash) => *hash = new_hash,
        }
    }

    /// The request's network.
    pub(crate) fn network_id(&self) -> T::NetworkId {
        match self {
            OffchainRequest::Outgoing(request, _) => request.network_id(),
            OffchainRequest::LoadIncoming(request) => request.network_id(),
            OffchainRequest::Incoming(request, _) => request.network_id(),
        }
    }

    /// The request's timepoint.
    pub fn timepoint(&self) -> Timepoint<T> {
        match self {
            OffchainRequest::Outgoing(request, _) => request.timepoint(),
            OffchainRequest::LoadIncoming(request) => request.timepoint(),
            OffchainRequest::Incoming(request, _) => request.timepoint(),
        }
    }

    /// An initiator of the request.
    pub(crate) fn author(&self) -> &<T as frame_system::pallet::Config>::AccountId {
        match self {
            OffchainRequest::Outgoing(request, _) => request.author(),
            OffchainRequest::LoadIncoming(request) => request.author(),
            OffchainRequest::Incoming(request, _) => request.author(),
        }
    }

    /// Checks that the request can be initiated (e.g., verifies that an account has
    /// sufficient funds for transfer).
    pub(crate) fn validate(&self) -> Result<(), DispatchError> {
        crate::recovery::ensure_request_active::<T>(self)?;
        match self {
            OffchainRequest::Outgoing(request, _) => request.validate(),
            OffchainRequest::LoadIncoming(request) => request.validate(),
            OffchainRequest::Incoming(request, _) => request.validate(),
        }
    }

    /// Performs additional state changes for the request (e.g., reserves funds for a transfer).
    pub(crate) fn prepare(&self) -> Result<(), DispatchError> {
        crate::recovery::ensure_request_active::<T>(self)?;
        match self {
            OffchainRequest::Outgoing(request, tx_hash) => request.prepare(*tx_hash),
            OffchainRequest::LoadIncoming(request) => request.prepare(),
            OffchainRequest::Incoming(request, _) => request.prepare(),
        }
    }

    /// Undos the state changes done in the `prepare` function.
    pub fn cancel(&self) -> Result<(), DispatchError> {
        crate::recovery::ensure_request_active::<T>(self)?;
        match self {
            OffchainRequest::Outgoing(request, _) => request.cancel(),
            OffchainRequest::LoadIncoming(request) => request.cancel(),
            OffchainRequest::Incoming(request, _) => request.cancel(),
        }
    }

    pub fn finalize(&self) -> DispatchResult {
        crate::recovery::ensure_request_active::<T>(self)?;
        match self {
            OffchainRequest::Outgoing(r, tx_hash) => r.finalize(*tx_hash),
            OffchainRequest::Incoming(r, _) => r.finalize().map(|_| ()),
            OffchainRequest::LoadIncoming(r) => r.finalize(),
        }
    }

    pub fn as_outgoing(&self) -> Option<(&OutgoingRequest<T>, H256)> {
        match self {
            OffchainRequest::Outgoing(r, h) => Some((r, *h)),
            _ => None,
        }
    }

    pub fn into_outgoing(self) -> Option<(OutgoingRequest<T>, H256)> {
        match self {
            OffchainRequest::Outgoing(r, h) => Some((r, h)),
            _ => None,
        }
    }

    pub fn into_incoming(self) -> Option<(IncomingRequest<T>, H256)> {
        match self {
            OffchainRequest::Incoming(r, h) => Some((r, h)),
            _ => None,
        }
    }

    pub fn as_incoming(&self) -> Option<(&IncomingRequest<T>, H256)> {
        match self {
            OffchainRequest::Incoming(r, h) => Some((r, *h)),
            _ => None,
        }
    }

    pub fn is_load_incoming(&self) -> bool {
        match self {
            OffchainRequest::LoadIncoming(..) => true,
            _ => false,
        }
    }

    pub fn is_incoming(&self) -> bool {
        match self {
            OffchainRequest::Incoming(..) => true,
            _ => false,
        }
    }

    pub fn should_be_skipped(&self) -> bool {
        match self {
            OffchainRequest::Outgoing(req, _) => req.should_be_skipped(),
            _ => false,
        }
    }
}

/// Ethereum-encoded `OutgoingRequest`. Contains a payload for signing by peers. Also, can be used
/// by client apps for more convenient contract function calls.
#[derive(Clone, Encode, Decode, Debug, PartialEq, Eq, scale_info::TypeInfo)]
#[cfg_attr(feature = "std", derive(Serialize, Deserialize))]
pub enum OutgoingRequestEncoded {
    /// ETH-encoded incoming transfer from Substrate to Ethereum request.
    Transfer(OutgoingTransferEncoded),
    /// ETH-encoded 'add new asset' request.
    AddAsset(OutgoingAddAssetEncoded),
    /// ETH-encoded 'add new token' request.
    AddToken(OutgoingAddTokenEncoded),
    /// ETH-encoded 'add peer' request.
    AddPeer(OutgoingAddPeerEncoded),
    /// ETH-encoded 'remove peer' request.
    RemovePeer(OutgoingRemovePeerEncoded),
    /// ETH-encoded 'prepare for migration' request.
    PrepareForMigration(OutgoingPrepareForMigrationEncoded),
    /// ETH-encoded 'migrate' request.
    Migrate(OutgoingMigrateEncoded),
}

impl OutgoingRequestEncoded {
    #[allow(unused)]
    fn hash(&self) -> H256 {
        let hash = match self {
            OutgoingRequestEncoded::Transfer(transfer) => transfer.tx_hash,
            OutgoingRequestEncoded::AddAsset(request) => request.hash,
            OutgoingRequestEncoded::AddToken(request) => request.hash,
            OutgoingRequestEncoded::AddPeer(request) => request.tx_hash,
            OutgoingRequestEncoded::RemovePeer(request) => request.tx_hash,
            OutgoingRequestEncoded::PrepareForMigration(request) => request.tx_hash,
            OutgoingRequestEncoded::Migrate(request) => request.tx_hash,
        };
        H256(hash.0)
    }

    pub(crate) fn as_raw(&self) -> &[u8] {
        match self {
            OutgoingRequestEncoded::Transfer(transfer) => &transfer.raw,
            OutgoingRequestEncoded::AddAsset(request) => &request.raw,
            OutgoingRequestEncoded::AddToken(request) => &request.raw,
            OutgoingRequestEncoded::AddPeer(request) => &request.raw,
            OutgoingRequestEncoded::RemovePeer(request) => &request.raw,
            OutgoingRequestEncoded::PrepareForMigration(request) => &request.raw,
            OutgoingRequestEncoded::Migrate(request) => &request.raw,
        }
    }

    /// Returns the main bridge contract method for this encoded request.
    pub fn main_bridge_function(&self) -> ethabi::Function {
        use crate::contract::eth_bridge_contract::functions;
        let mut function = match self {
            Self::Transfer(request) => match &request.currency_id {
                CurrencyIdEncoded::AssetId(_) => {
                    functions::receive_by_sidechain_asset_id::function()
                }
                CurrencyIdEncoded::TokenAddress(_) => {
                    functions::receive_by_ethereum_asset_address::function()
                }
            },
            Self::AddAsset(_) => functions::add_new_sidechain_token::function(),
            Self::AddToken(_) => functions::add_eth_native_token::function(),
            Self::AddPeer(_) => functions::add_peer_by_peer::function(),
            Self::RemovePeer(_) => functions::remove_peer_by_peer::function(),
            Self::PrepareForMigration(_) => functions::prepare_for_migration::function(),
            Self::Migrate(_) => functions::shut_down_and_migrate::function(),
        };
        if matches!(self, Self::PrepareForMigration(_) | Self::Migrate(_))
            && outgoing::migration_has_contract_argument(self.as_raw())
        {
            function.inputs.insert(
                0,
                ethabi::Param {
                    name: "thisContractAddress".into(),
                    kind: ethabi::ParamType::Address,
                    internal_type: Some("address".into()),
                },
            );
        }
        function
    }

    /// Returns Ethereum tokens needed for the corresponding contract function.
    pub fn input_tokens(&self, signatures: Option<Vec<SignatureParams>>) -> Vec<Token> {
        match self {
            OutgoingRequestEncoded::Transfer(request) => request.input_tokens(signatures),
            OutgoingRequestEncoded::AddAsset(request) => request.input_tokens(signatures),
            OutgoingRequestEncoded::AddToken(request) => request.input_tokens(signatures),
            OutgoingRequestEncoded::AddPeer(request) => request.input_tokens(signatures),
            OutgoingRequestEncoded::RemovePeer(request) => request.input_tokens(signatures),
            OutgoingRequestEncoded::PrepareForMigration(request) => {
                request.input_tokens(signatures)
            }
            OutgoingRequestEncoded::Migrate(request) => request.input_tokens(signatures),
        }
    }
}

/// Status of a registered request.
///
/// - Pending: request hasn't been approved yet.
/// - Frozen: request stopped receiving confirmations (signatures) from peers.
///   E.g. when the request is in 'cancellation' stage.
/// - ApprovalsReady: request was approved and can be used in the sidechain.
/// - Failed: an error occurred in one of the previous stages.
/// - Done: request was finalized.
#[derive(Clone, PartialEq, Eq, Encode, Decode, Debug, scale_info::TypeInfo)]
#[cfg_attr(feature = "std", derive(Serialize, Deserialize))]
pub enum RequestStatus {
    Pending,
    Frozen,
    ApprovalsReady,
    Failed(DispatchError),
    Done,
    /// Request is broken: cancellation failed, or outgoing finalization failed
    /// after public approvals (second error is PublicApprovalsRequireSettlement).
    Broken(DispatchError, DispatchError),
}

/// A type of asset registered on a bridge.
///
/// - Thischain: a Sora asset.
/// - Sidechain: an Ethereum token.
/// - SidechainOwned: an Ethereum token that can be minted on Sora.
#[cfg_attr(feature = "std", derive(Serialize, Deserialize))]
#[derive(Clone, Copy, Encode, Decode, PartialEq, Eq, Debug, scale_info::TypeInfo)]
pub enum AssetKind {
    Thischain,
    Sidechain,
    SidechainOwned,
}

impl AssetKind {
    pub fn is_owned(&self) -> bool {
        self == &Self::Thischain || self == &Self::SidechainOwned
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "../tests/coverage_encoded_requests.rs"]
mod coverage_encoded_requests;
