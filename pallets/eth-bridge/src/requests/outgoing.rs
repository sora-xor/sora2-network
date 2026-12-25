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
use crate::requests::{Assets, RequestStatus};
use crate::util::Decoder;
use crate::{
    types, AssetIdOf, AssetKind, BridgeNetworkId, BridgeSignatureVersion, BridgeSignatureVersions,
    BridgeStatus, BridgeTimepoint, Config, Error, EthAddress, OffchainRequest, OutgoingRequest,
    Pallet, RequestStatuses, MAX_PEERS, MIN_PEERS,
};
use alloc::collections::BTreeSet;
use alloc::string::String;
use bridge_types::traits::BridgeAssetLockChecker;
use bridge_types::types::MessageStatus;
use bridge_types::{GenericAccount, GenericNetworkId, GenericTimepoint};
use codec::{Decode, Encode};
use common::prelude::Balance;
#[cfg(feature = "std")]
use common::utils::string_serialization;
use common::{AssetInfoProvider, AssetName, AssetSymbol, IsValid, VAL};
use ethabi::{FixedBytes, Token};
use frame_support::sp_runtime::app_crypto::sp_core;
use frame_support::sp_runtime::traits::{
    Bounded, CheckedAdd, CheckedSub, One, UniqueSaturatedInto, Zero,
};
use frame_support::traits::Get;
use sp_runtime::DispatchError;

use super::encode_packed::{encode_packed, TokenWrapper};
use bridge_types::traits::MessageStatusNotifier;
use frame_support::ensure;
use frame_system::RawOrigin;
#[cfg(feature = "std")]
use serde::{Deserialize, Serialize};
use sp_core::{H256, U256};
use sp_std::convert::TryInto;
use sp_std::prelude::*;

fn encode_network_id<T: Config>(network_id: BridgeNetworkId<T>) -> Result<H256, Error<T>> {
    let mut encoded_network_id: H256 = H256::default();
    let network_as_u128 = <T::NetworkId as TryInto<u128>>::try_into(network_id)
        .map_err(|_| Error::<T>::InvalidUint)?;
    encoded_network_id.0 = U256::from(network_as_u128).to_big_endian();
    Ok(encoded_network_id)
}

/// Outgoing request for transferring the given asset from Thischain to Sidechain.
#[derive(Clone, Encode, Decode, PartialEq, Eq, Debug, scale_info::TypeInfo)]
#[cfg_attr(feature = "std", derive(Serialize, Deserialize))]
#[scale_info(skip_type_params(T))]
pub struct OutgoingTransfer<T: Config> {
    pub from: <T as frame_system::pallet::Config>::AccountId,
    pub to: EthAddress,
    pub asset_id: AssetIdOf<T>,
    #[cfg_attr(feature = "std", serde(with = "string_serialization"))]
    pub amount: Balance,
    pub nonce: <T as frame_system::pallet::Config>::Nonce,
    pub network_id: BridgeNetworkId<T>,
    pub timepoint: BridgeTimepoint<T>,
}

impl<T: Config> OutgoingTransfer<T> {
    pub(crate) fn uses_legacy_master_contract_path(&self) -> bool {
        self.network_id == T::GetEthNetworkId::get() && self.asset_id == VAL.into()
    }

    pub fn sidechain_amount(&self) -> Result<(u128, Balance), Error<T>> {
        let sidechain_precision =
            crate::SidechainAssetPrecision::<T>::get(self.network_id, &self.asset_id);
        let thischain_precision = assets::Pallet::<T>::get_asset_info(&self.asset_id).2;
        Pallet::<T>::convert_precision(thischain_precision, sidechain_precision, self.amount)
    }

    pub fn to_eth_abi(&self, tx_hash: H256) -> Result<OutgoingTransferEncoded, Error<T>> {
        let committed = crate::OutgoingSigningDigests::<T>::contains_key(self.network_id, tx_hash);
        self.encode_transfer(tx_hash, committed)
    }

    pub(crate) fn to_legacy_val_abi(
        &self,
        hash: H256,
    ) -> Result<OutgoingTransferEncoded, Error<T>> {
        ensure!(
            self.uses_legacy_master_contract_path()
                && Pallet::<T>::registered_sidechain_token(self.network_id, &self.asset_id)
                    == Some(crate::val_master::VAL_TOKEN),
            Error::<T>::UnsupportedToken
        );
        self.encode_transfer(hash, false)
    }

    pub(crate) fn to_current_eth_abi(
        &self,
        tx_hash: H256,
    ) -> Result<OutgoingTransferEncoded, Error<T>> {
        self.encode_transfer(tx_hash, true)
    }

    fn encode_transfer(
        &self,
        tx_hash: H256,
        committed: bool,
    ) -> Result<OutgoingTransferEncoded, Error<T>> {
        // Historical Ethereum ABI uses the first 20 bytes. The request hash
        // also commits to the complete native sender.
        let encoded_sender = self.from.encode();
        let from = EthAddress::from_slice(
            encoded_sender
                .get(..20)
                .ok_or(Error::<T>::InvalidFunctionInput)?,
        );
        let to = self.to;
        let token = Pallet::<T>::registered_sidechain_token(self.network_id, &self.asset_id);
        let denomination_factor =
            Pallet::<T>::bridge_denomination_factor(self.network_id, &self.asset_id);
        let mut currency_id = match token {
            Some(address) => CurrencyIdEncoded::TokenAddress(address),
            None => CurrencyIdEncoded::AssetId(self.asset_id.into()),
        };
        let amount = match token {
            Some(_) => U256::from(self.sidechain_amount()?.0),
            None => U256::from(self.amount),
        };
        if committed {
            let kind = crate::RegisteredAsset::<T>::get(self.network_id, self.asset_id)
                .ok_or(Error::<T>::UnsupportedToken)?;
            match (kind, token) {
                (AssetKind::Thischain, None) if !self.uses_legacy_master_contract_path() => {}
                (AssetKind::Sidechain | AssetKind::SidechainOwned, Some(address)) => {
                    ensure!(
                        crate::RegisteredSidechainAsset::<T>::get(self.network_id, address)
                            == Some(self.asset_id)
                            && crate::SidechainAssetPrecision::<T>::contains_key(
                                self.network_id,
                                self.asset_id
                            ),
                        Error::<T>::UnsupportedToken
                    );
                    if self.uses_legacy_master_contract_path() {
                        ensure!(
                            kind == AssetKind::SidechainOwned
                                && address == crate::val_master::VAL_TOKEN,
                            Error::<T>::UnsupportedToken
                        );
                    } else if kind.is_owned() {
                        // The V3 mint method takes the SORA ID used as the
                        // _sidechainTokens mapping key in the bridge contract.
                        currency_id = CurrencyIdEncoded::AssetId(self.asset_id.into());
                    }
                }
                _ => return Err(Error::<T>::UnsupportedToken),
            }
        }
        let amount = amount
            .checked_mul(denomination_factor.into())
            .ok_or(Error::<T>::FailedToApplyDenomination)?;
        let tx_hash = H256(tx_hash.0);
        let network_id = encode_network_id::<T>(self.network_id)?;
        let is_old_contract = self.uses_legacy_master_contract_path();
        let raw = if is_old_contract && committed {
            let domain = Pallet::<T>::active_val_master_domain()?;
            domain.mint(
                token.ok_or(Error::<T>::UnsupportedToken)?,
                amount,
                to,
                tx_hash,
                from,
            )
        } else if is_old_contract {
            encode_packed(&[
                currency_id.to_token().into(),
                Token::Uint(types::U256(amount.0)).into(),
                Token::Address(types::H160(to.0)).into(),
                Token::FixedBytes(tx_hash.0.to_vec()).into(),
                Token::Address(types::H160(from.0)).into(),
            ])
        } else {
            let signature_version = BridgeSignatureVersions::<T>::get(self.network_id);
            match signature_version {
                BridgeSignatureVersion::V1 => encode_packed(&[
                    currency_id.to_token().into(),
                    Token::Uint(types::U256(amount.0)).into(),
                    Token::Address(types::H160(to.0)).into(),
                    Token::Address(types::H160(from.0)).into(),
                    Token::FixedBytes(tx_hash.0.to_vec()).into(),
                    Token::FixedBytes(network_id.0.to_vec()).into(),
                ]),
                BridgeSignatureVersion::V2 => encode_packed(&[
                    Token::Address(
                        crate::BridgeContractAddress::<T>::get(self.network_id)
                            .0
                            .into(),
                    )
                    .into(),
                    currency_id.to_token().into(),
                    Token::Uint(types::U256(amount.0)).into(),
                    Token::Address(types::H160(to.0)).into(),
                    Token::Address(types::H160(from.0)).into(),
                    Token::FixedBytes(tx_hash.0.to_vec()).into(),
                    Token::FixedBytes(network_id.0.to_vec()).into(),
                ]),
                BridgeSignatureVersion::V3 => {
                    let kind = crate::RegisteredAsset::<T>::get(self.network_id, &self.asset_id)
                        .ok_or(Error::<T>::UnsupportedToken)?;
                    let prefix = if kind.is_owned() {
                        "transferOwned"
                    } else {
                        "transfer"
                    };
                    ethabi::encode(&[
                        Token::String(prefix.into()),
                        Token::Address(
                            crate::BridgeContractAddress::<T>::get(self.network_id)
                                .0
                                .into(),
                        ),
                        currency_id.to_token(),
                        Token::Uint(types::U256(amount.0)),
                        Token::Address(types::H160(to.0)),
                        Token::Address(types::H160(from.0)),
                        Token::FixedBytes(tx_hash.0.to_vec()),
                        Token::FixedBytes(network_id.0.to_vec()),
                    ])
                }
            }
        };
        Ok(OutgoingTransferEncoded {
            from,
            to,
            currency_id,
            amount,
            tx_hash,
            network_id,
            raw,
        })
    }

    /// Checks that the given asset can be transferred through the bridge.
    pub fn validate(&self) -> Result<(), DispatchError> {
        ensure!(self.amount > 0, Error::<T>::InvalidAmount);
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
            crate::RegisteredAsset::<T>::contains_key(self.network_id, &self.asset_id),
            Error::<T>::UnsupportedToken
        );
        // The encoder converts every token-address transfer, including assets
        // held in bridge custody. Never sign a rounded amount.
        if crate::RegisteredSidechainToken::<T>::contains_key(self.network_id, &self.asset_id) {
            let (_, dust) = self.sidechain_amount()?;
            ensure!(dust == 0, Error::<T>::NonZeroDust);
        }
        Ok(())
    }

    /// Transfers the given `amount` of `asset_id` to the bridge account and reserve it.
    pub fn prepare(&self, tx_hash: H256) -> Result<(), DispatchError> {
        ensure!(
            !self.uses_legacy_master_contract_path()
                || !crate::ReauthorizedValWithdrawals::<T>::contains_key(tx_hash),
            Error::<T>::RequestIsNotReady
        );
        crate::recovery::ensure_outgoing_active::<T>(self.network_id, tx_hash)?;
        let bridge_account = crate::Pallet::<T>::bridge_account(self.network_id)
            .ok_or(Error::<T>::UnknownNetwork)?;
        common::with_transaction(|| {
            let generic_network_id =
                GenericNetworkId::EVMLegacy(self.network_id.unique_saturated_into());
            let asset_kind: AssetKind =
                crate::Pallet::<T>::registered_asset(self.network_id, self.asset_id)
                    .ok_or(Error::<T>::UnknownAssetId)?;
            let asset_kind = if asset_kind.is_owned() {
                bridge_types::types::AssetKind::Thischain
            } else {
                bridge_types::types::AssetKind::Sidechain
            };
            T::BridgeAssetLockChecker::before_asset_lock(
                generic_network_id,
                asset_kind,
                &self.asset_id,
                &self.amount,
            )?;
            Assets::<T>::transfer_from(&self.asset_id, &self.from, &bridge_account, self.amount)?;
            Assets::<T>::reserve(&self.asset_id, &bridge_account, self.amount)?;
            T::MessageStatusNotifier::outbound_request(
                GenericNetworkId::EVMLegacy(self.network_id.unique_saturated_into()),
                tx_hash,
                self.from.clone(),
                GenericAccount::EVM(self.to),
                self.asset_id,
                self.amount,
                MessageStatus::InQueue,
            );
            Ok(())
        })
    }

    pub fn cancel(&self) -> Result<(), DispatchError> {
        if self.uses_legacy_master_contract_path() {
            let hash =
                super::OffchainRequest::outgoing(super::OutgoingRequest::Transfer(self.clone()))
                    .hash();
            ensure!(
                !crate::ReauthorizedValWithdrawals::<T>::contains_key(hash),
                Error::<T>::PublicApprovalsRequireSettlement
            );
        }
        crate::recovery::ensure_outgoing_active::<T>(
            self.network_id,
            super::OffchainRequest::outgoing(super::OutgoingRequest::Transfer(self.clone())).hash(),
        )?;
        let bridge_account = crate::Pallet::<T>::bridge_account(self.network_id)
            .ok_or(Error::<T>::UnknownNetwork)?;
        let generic_network_id =
            GenericNetworkId::EVMLegacy(self.network_id.unique_saturated_into());
        common::with_transaction(|| {
            let remainder = Assets::<T>::unreserve(&self.asset_id, &bridge_account, self.amount)?;
            ensure!(remainder == 0, Error::<T>::FailedToUnreserve);
            if let Some(asset_kind) =
                crate::Pallet::<T>::registered_asset(self.network_id, self.asset_id)
            {
                let asset_kind = if asset_kind.is_owned() {
                    bridge_types::types::AssetKind::Thischain
                } else {
                    bridge_types::types::AssetKind::Sidechain
                };
                T::BridgeAssetLockChecker::before_asset_unlock(
                    generic_network_id,
                    asset_kind,
                    &self.asset_id,
                    &self.amount,
                )?;
            }
            Assets::<T>::transfer_from(&self.asset_id, &bridge_account, &self.from, self.amount)?;
            Ok(())
        })
    }

    /// Validates the request again, then, if the asset is originated in Sidechain, it gets burned.
    pub fn finalize(&self, tx_hash: H256) -> Result<(), DispatchError> {
        ensure!(
            !self.uses_legacy_master_contract_path()
                || !crate::ReauthorizedValWithdrawals::<T>::get(tx_hash)
                    .is_some_and(|r| r.locally_finalized),
            Error::<T>::RequestIsNotReady
        );
        crate::recovery::ensure_outgoing_active::<T>(self.network_id, tx_hash)?;
        self.validate()?;
        let bridge_acc = crate::Pallet::<T>::bridge_account(self.network_id)
            .ok_or(Error::<T>::UnknownNetwork)?;
        common::with_transaction(|| {
            let remainder = Assets::<T>::unreserve(&self.asset_id, &bridge_acc, self.amount)?;
            ensure!(remainder == 0, Error::<T>::FailedToUnreserve);
            let asset_kind: AssetKind =
                crate::Pallet::<T>::registered_asset(self.network_id, &self.asset_id)
                    .ok_or(Error::<T>::UnknownAssetId)?;
            if !asset_kind.is_owned() {
                // The burn shouldn't fail, because we've just unreserved the needed amount of the asset,
                // the only case it can fail is if the bridge account doesn't have `BURN` permission,
                // but this permission is always granted when adding sidechain asset to bridge
                // (see `Pallet::register_sidechain_asset`).
                Assets::<T>::burn_from(&self.asset_id, &bridge_acc, &bridge_acc, self.amount)?;
            }
            T::MessageStatusNotifier::update_status(
                GenericNetworkId::EVMLegacy(self.network_id.unique_saturated_into()),
                tx_hash,
                MessageStatus::Approved,
                // In HASHI bridge we don't check if transaction was finished, so put Unknown timepoint here
                GenericTimepoint::Unknown,
            );
            Ok(())
        })
    }
}

/// Thischain or Sidechain asset id.
#[derive(Clone, PartialEq, Eq, Encode, Decode, Debug, scale_info::TypeInfo)]
#[cfg_attr(feature = "std", derive(Serialize, Deserialize))]
pub enum CurrencyIdEncoded {
    AssetId(H256),
    TokenAddress(EthAddress),
}

impl CurrencyIdEncoded {
    pub fn to_token(&self) -> Token {
        match self {
            CurrencyIdEncoded::AssetId(asset_id) => Token::FixedBytes(asset_id.encode()),
            CurrencyIdEncoded::TokenAddress(address) => Token::Address(types::H160(address.0)),
        }
    }
}

/// Sidechain-compatible version of `OutgoingTransfer`.
#[derive(Clone, PartialEq, Eq, Encode, Decode, Debug, scale_info::TypeInfo)]
#[cfg_attr(feature = "std", derive(Serialize, Deserialize))]
pub struct OutgoingTransferEncoded {
    pub currency_id: CurrencyIdEncoded,
    pub amount: U256,
    pub to: EthAddress,
    pub from: EthAddress,
    pub tx_hash: H256,
    pub network_id: H256,
    /// EABI-encoded data to be signed.
    pub raw: Vec<u8>,
}

impl OutgoingTransferEncoded {
    pub fn input_tokens(&self, signatures: Option<Vec<SignatureParams>>) -> Vec<Token> {
        let mut tokens = vec![
            self.currency_id.to_token(),
            Token::Uint(types::U256(self.amount.0)),
            Token::Address(types::H160(self.to.0)),
            Token::Address(types::H160(self.from.0)),
            Token::FixedBytes(self.tx_hash.0.to_vec()),
        ];

        if let Some(sigs) = signatures {
            let sig_tokens = signature_params_to_tokens(sigs);
            tokens.extend(sig_tokens);
        }
        tokens
    }
}

/// Outgoing request for adding a Thischain asset.
#[derive(Clone, Encode, Decode, PartialEq, Eq, Debug, scale_info::TypeInfo)]
#[cfg_attr(feature = "std", derive(Serialize, Deserialize))]
#[scale_info(skip_type_params(T))]
pub struct OutgoingAddAsset<T: Config> {
    pub author: <T as frame_system::pallet::Config>::AccountId,
    pub asset_id: AssetIdOf<T>,
    pub nonce: <T as frame_system::pallet::Config>::Nonce,
    pub network_id: BridgeNetworkId<T>,
    pub timepoint: BridgeTimepoint<T>,
}

impl<T: Config> OutgoingAddAsset<T> {
    pub fn to_eth_abi(&self, tx_hash: H256) -> Result<OutgoingAddAssetEncoded, Error<T>> {
        let hash = H256(tx_hash.0);
        let (symbol, name, precision, ..) = Assets::<T>::get_asset_info(&self.asset_id);
        let symbol: String = String::from_utf8_lossy(&symbol.0).into();
        let name: String = String::from_utf8_lossy(&name.0).into();
        let asset_id_code = <AssetIdOf<T> as Into<H256>>::into(self.asset_id);
        let sidechain_asset_id = asset_id_code.0.to_vec();
        let network_id = encode_network_id::<T>(self.network_id)?;
        let signature_version = BridgeSignatureVersions::<T>::get(self.network_id);
        let raw = match signature_version {
            BridgeSignatureVersion::V1 => encode_packed(&[
                Token::String(name.clone()).into(),
                Token::String(symbol.clone()).into(),
                TokenWrapper::UintSized(precision.into(), 8),
                Token::FixedBytes(sidechain_asset_id.clone()).into(),
                Token::FixedBytes(tx_hash.0.to_vec()).into(),
                Token::FixedBytes(network_id.0.to_vec()).into(),
            ]),
            BridgeSignatureVersion::V2 => encode_packed(&[
                Token::Address(
                    crate::BridgeContractAddress::<T>::get(self.network_id)
                        .0
                        .into(),
                )
                .into(),
                Token::String(name.clone()).into(),
                Token::String(symbol.clone()).into(),
                TokenWrapper::UintSized(precision.into(), 8),
                Token::FixedBytes(sidechain_asset_id.clone()).into(),
                Token::FixedBytes(tx_hash.0.to_vec()).into(),
                Token::FixedBytes(network_id.0.to_vec()).into(),
            ]),
            BridgeSignatureVersion::V3 => ethabi::encode(&[
                Token::String("addAsset".into()),
                Token::Address(
                    crate::BridgeContractAddress::<T>::get(self.network_id)
                        .0
                        .into(),
                ),
                Token::String(name.clone()),
                Token::String(symbol.clone()),
                Token::Uint(precision.into()),
                Token::FixedBytes(sidechain_asset_id.clone()),
                Token::FixedBytes(tx_hash.0.to_vec()),
                Token::FixedBytes(network_id.0.to_vec()),
            ]),
        };

        Ok(OutgoingAddAssetEncoded {
            name,
            symbol,
            decimal: precision,
            sidechain_asset_id,
            hash,
            network_id,
            raw,
        })
    }

    /// Checks that the asset isn't registered yet.
    pub fn validate(&self) -> Result<(), DispatchError> {
        Assets::<T>::ensure_asset_exists(&self.asset_id)?;
        let registered_asset = crate::RegisteredAsset::<T>::get(self.network_id, &self.asset_id);
        ensure!(
            !crate::Pallet::<T>::is_legacy_ethereum_xor_mapping(self.network_id, &self.asset_id),
            Error::<T>::DeprecatedLegacyXor
        );
        if self.network_id == T::GetEthNetworkId::get()
            && crate::Pallet::<T>::is_legacy_ethereum_xor_asset(&self.asset_id)
            && registered_asset.is_none()
        {
            ensure!(
                !crate::RegisteredSidechainToken::<T>::contains_key(
                    self.network_id,
                    &self.asset_id
                ),
                Error::<T>::DeprecatedLegacyXor
            );
            ensure!(
                crate::migration::is_legacy_ethereum_xor_decommissioned::<T>(),
                Error::<T>::DeprecatedLegacyXor
            );
        }
        ensure!(registered_asset.is_none(), Error::<T>::TokenIsAlreadyAdded);
        Ok(())
    }

    pub fn prepare(&self, _validated_state: ()) -> Result<(), DispatchError> {
        Ok(())
    }

    /// Calls `validate` again and registers the asset.
    pub fn finalize(&self) -> Result<(), DispatchError> {
        self.validate()?;
        crate::RegisteredAsset::<T>::insert(self.network_id, &self.asset_id, AssetKind::Thischain);
        Ok(())
    }

    pub fn cancel(&self) -> Result<(), DispatchError> {
        Ok(())
    }
}

/// Sidechain-compatible version of `OutgoingAddAsset`.
#[derive(Clone, PartialEq, Eq, Encode, Decode, Debug, scale_info::TypeInfo)]
#[cfg_attr(feature = "std", derive(Serialize, Deserialize))]
pub struct OutgoingAddAssetEncoded {
    pub symbol: String,
    pub name: String,
    pub decimal: u8,
    pub sidechain_asset_id: FixedBytes,
    pub hash: H256,
    pub network_id: H256,
    /// EABI-encoded data to be signed.
    pub raw: Vec<u8>,
}

impl OutgoingAddAssetEncoded {
    pub fn input_tokens(&self, signatures: Option<Vec<SignatureParams>>) -> Vec<Token> {
        let mut tokens = vec![
            Token::String(self.name.clone()),
            Token::String(self.symbol.clone()),
            Token::Uint(self.decimal.into()),
            Token::FixedBytes(self.sidechain_asset_id.clone()),
            Token::FixedBytes(self.hash.0.to_vec()),
        ];
        if let Some(sigs) = signatures {
            let sig_tokens = signature_params_to_tokens(sigs);
            tokens.extend(sig_tokens);
        }
        tokens
    }
}

/// Outgoing request for adding a Sidechain token.
#[derive(Clone, Encode, Decode, PartialEq, Eq, Debug, scale_info::TypeInfo)]
#[cfg_attr(feature = "std", derive(Serialize, Deserialize))]
#[scale_info(skip_type_params(T))]
pub struct OutgoingAddToken<T: Config> {
    pub author: <T as frame_system::pallet::Config>::AccountId,
    pub token_address: EthAddress,
    pub symbol: String,
    pub name: String,
    pub decimals: u8,
    pub nonce: <T as frame_system::pallet::Config>::Nonce,
    pub network_id: BridgeNetworkId<T>,
    pub timepoint: BridgeTimepoint<T>,
}

#[derive(Default)]
pub struct Encoder {
    tokens: Vec<Token>,
}

impl Encoder {
    pub fn new() -> Self {
        Encoder::default()
    }

    pub fn write_address(&mut self, val: &EthAddress) {
        self.tokens.push(Token::Address(types::H160(val.0)));
    }

    pub fn write_string(&mut self, val: String) {
        self.tokens.push(Token::String(val));
    }

    pub fn write_u8(&mut self, val: u8) {
        self.tokens.push(Token::Uint(types::U256::from(val)));
    }

    pub fn into_inner(self) -> Vec<Token> {
        self.tokens
    }
}

/// Converts signature params to Sidechain-compatible tokens.
pub fn signature_params_to_tokens(sig_params: Vec<SignatureParams>) -> Vec<Token> {
    let mut vs = Vec::new();
    let mut rs = Vec::new();
    let mut ss = Vec::new();
    for sig_param in sig_params {
        // The contract passes v directly to ecrecover. RPC approvals carry
        // raw parity, while retained approvals may already carry Ethereum v.
        let v = match sig_param.v {
            0 | 1 => sig_param.v + 27,
            v => v,
        };
        vs.push(Token::Uint(types::U256::from(v)));
        rs.push(Token::FixedBytes(sig_param.r.to_vec()));
        ss.push(Token::FixedBytes(sig_param.s.to_vec()));
    }
    vec![Token::Array(vs), Token::Array(rs), Token::Array(ss)]
}

impl<T: Config> OutgoingAddToken<T> {
    pub fn to_eth_abi(&self, tx_hash: H256) -> Result<OutgoingAddTokenEncoded, Error<T>> {
        let hash = H256(tx_hash.0);
        let token_address = self.token_address;
        let symbol = self.symbol.clone();
        let name = self.name.clone();
        let decimals = self.decimals;
        let network_id = encode_network_id::<T>(self.network_id)?;
        let signature_version = BridgeSignatureVersions::<T>::get(self.network_id);
        let raw = match signature_version {
            BridgeSignatureVersion::V1 => encode_packed(&[
                Token::Address(types::H160(token_address.0)).into(),
                Token::String(symbol.clone()).into(),
                Token::String(name.clone()).into(),
                TokenWrapper::UintSized(decimals.into(), 8),
                Token::FixedBytes(tx_hash.0.to_vec()).into(),
                Token::FixedBytes(network_id.0.to_vec()).into(),
            ]),
            BridgeSignatureVersion::V2 => encode_packed(&[
                Token::Address(
                    crate::BridgeContractAddress::<T>::get(self.network_id)
                        .0
                        .into(),
                )
                .into(),
                Token::Address(types::H160(token_address.0)).into(),
                Token::String(symbol.clone()).into(),
                Token::String(name.clone()).into(),
                TokenWrapper::UintSized(decimals.into(), 8),
                Token::FixedBytes(tx_hash.0.to_vec()).into(),
                Token::FixedBytes(network_id.0.to_vec()).into(),
            ]),
            BridgeSignatureVersion::V3 => ethabi::encode(&[
                Token::String("addToken".into()),
                Token::Address(
                    crate::BridgeContractAddress::<T>::get(self.network_id)
                        .0
                        .into(),
                ),
                Token::Address(types::H160(token_address.0)),
                Token::String(symbol.clone()),
                Token::String(name.clone()),
                Token::Uint(decimals.into()),
                Token::FixedBytes(tx_hash.0.to_vec()),
                Token::FixedBytes(network_id.0.to_vec()),
            ]),
        };
        Ok(OutgoingAddTokenEncoded {
            token_address,
            symbol,
            name,
            decimals,
            hash,
            network_id,
            raw,
        })
    }

    /// Checks that the asset isn't registered yet and the given symbol is valid.
    pub fn validate(&self) -> Result<(AssetSymbol, AssetName), DispatchError> {
        ensure!(
            !crate::Pallet::<T>::is_deprecated_sidechain_token(
                self.network_id,
                &self.token_address
            ),
            Error::<T>::DeprecatedLegacyXor
        );
        ensure!(
            self.decimals <= common::DEFAULT_BALANCE_PRECISION,
            Error::<T>::UnsupportedAssetPrecision
        );
        ensure!(
            crate::RegisteredSidechainAsset::<T>::get(self.network_id, &self.token_address)
                .is_none(),
            Error::<T>::SidechainAssetIsAlreadyRegistered
        );
        let symbol = AssetSymbol(self.symbol.as_bytes().to_vec());
        ensure!(&symbol.is_valid(), assets::Error::<T>::InvalidAssetSymbol);

        let name = AssetName(self.name.as_bytes().to_vec());
        ensure!(&name.is_valid(), assets::Error::<T>::InvalidAssetName);

        Ok((symbol, name))
    }

    pub fn prepare(&self, _validated_state: ()) -> Result<(), DispatchError> {
        Ok(())
    }

    /// Calls `validate` again and registers the sidechain asset.
    pub fn finalize(&self) -> Result<(), DispatchError> {
        let (symbol, name) = self.validate()?;
        common::with_transaction(|| {
            crate::Pallet::<T>::register_sidechain_asset(
                self.token_address,
                self.decimals,
                symbol,
                name,
                self.network_id,
            )
        })?;
        Ok(())
    }

    pub fn cancel(&self) -> Result<(), DispatchError> {
        Ok(())
    }
}

/// Sidechain-compatible version of `OutgoingAddToken`.
#[derive(Clone, PartialEq, Eq, Encode, Decode, Debug, scale_info::TypeInfo)]
#[cfg_attr(feature = "std", derive(Serialize, Deserialize))]
pub struct OutgoingAddTokenEncoded {
    pub token_address: EthAddress,
    pub symbol: String,
    pub name: String,
    pub decimals: u8,
    pub hash: H256,
    pub network_id: H256,
    /// EABI-encoded data to be signed.
    pub raw: Vec<u8>,
}

impl OutgoingAddTokenEncoded {
    pub fn input_tokens(&self, signatures: Option<Vec<SignatureParams>>) -> Vec<Token> {
        let mut tokens = vec![
            Token::Address(types::H160(self.token_address.0)),
            Token::String(self.symbol.clone()),
            Token::String(self.name.clone()),
            Token::Uint(self.decimals.into()),
            Token::FixedBytes(self.hash.0.to_vec()),
        ];
        if let Some(sigs) = signatures {
            let sig_tokens = signature_params_to_tokens(sigs);
            tokens.extend(sig_tokens);
        }
        tokens
    }
}

/// Outgoing request for adding a peer.
#[derive(Clone, Encode, Decode, PartialEq, Eq, Debug, scale_info::TypeInfo)]
#[cfg_attr(feature = "std", derive(Serialize, Deserialize))]
#[scale_info(skip_type_params(T))]
pub struct OutgoingAddPeer<T: Config> {
    pub author: <T as frame_system::pallet::Config>::AccountId,
    pub peer_address: EthAddress,
    pub peer_account_id: <T as frame_system::pallet::Config>::AccountId,
    pub nonce: <T as frame_system::pallet::Config>::Nonce,
    pub network_id: BridgeNetworkId<T>,
    pub timepoint: BridgeTimepoint<T>,
}

impl<T: Config> OutgoingAddPeer<T> {
    pub fn to_eth_abi(&self, tx_hash: H256) -> Result<OutgoingAddPeerEncoded, Error<T>> {
        let tx_hash = H256(tx_hash.0);
        let peer_address = self.peer_address;
        let network_id = encode_network_id::<T>(self.network_id)?;
        let signature_version = BridgeSignatureVersions::<T>::get(self.network_id);
        let raw = match signature_version {
            BridgeSignatureVersion::V1 => encode_packed(&[
                Token::Address(types::H160(peer_address.0)).into(),
                Token::FixedBytes(tx_hash.0.to_vec()).into(),
                Token::FixedBytes(network_id.0.to_vec()).into(),
            ]),
            BridgeSignatureVersion::V2 => encode_packed(&[
                Token::Address(
                    crate::BridgeContractAddress::<T>::get(self.network_id)
                        .0
                        .into(),
                )
                .into(),
                Token::String("addPeer".into()).into(),
                Token::Address(types::H160(peer_address.0)).into(),
                Token::FixedBytes(tx_hash.0.to_vec()).into(),
                Token::FixedBytes(network_id.0.to_vec()).into(),
            ]),
            BridgeSignatureVersion::V3 => ethabi::encode(&[
                Token::String("addPeer".into()),
                Token::Address(
                    crate::BridgeContractAddress::<T>::get(self.network_id)
                        .0
                        .into(),
                ),
                Token::Address(types::H160(peer_address.0)),
                Token::FixedBytes(tx_hash.0.to_vec()),
                Token::FixedBytes(network_id.0.to_vec()),
            ]),
        };
        Ok(OutgoingAddPeerEncoded {
            peer_address,
            tx_hash,
            network_id,
            raw,
        })
    }

    /// Checks that the current number of peers is less than `MAX_PEERS` and the given peer
    /// is not presented in the current peer set,
    pub fn validate(
        &self,
    ) -> Result<BTreeSet<<T as frame_system::pallet::Config>::AccountId>, DispatchError> {
        let peers = crate::Peers::<T>::get(self.network_id);
        ensure!(peers.len() < MAX_PEERS, Error::<T>::CantAddMorePeers);
        ensure!(
            !peers.contains(&self.peer_account_id),
            Error::<T>::PeerIsAlreadyAdded
        );
        Ok(peers)
    }

    /// Checks that the current pending peer value is none and inserts the given one.
    pub fn prepare(&self, _validated_state: ()) -> Result<(), DispatchError> {
        let pending_peer = crate::PendingPeer::<T>::get(self.network_id);
        ensure!(pending_peer.is_none(), Error::<T>::TooManyPendingPeers);
        frame_system::Pallet::<T>::inc_consumers(&self.peer_account_id)
            .map_err(|_| Error::<T>::IncRefError)?;
        crate::PendingPeer::<T>::insert(self.network_id, self.peer_account_id.clone());
        Ok(())
    }

    /// Calls `validate` again and inserts the peer account ids on Thischain and Sidechain to
    /// have an association.
    pub fn finalize(&self) -> Result<(), DispatchError> {
        let _peers = self.validate()?;
        crate::PeerAccountId::<T>::insert(
            self.network_id,
            self.peer_address,
            self.peer_account_id.clone(),
        );
        crate::PeerAddress::<T>::insert(self.network_id, &self.peer_account_id, self.peer_address);
        Ok(())
    }

    /// Cleans the current pending peer value.
    pub fn cancel(&self) -> Result<(), DispatchError> {
        if let Some(account_id) = crate::PendingPeer::<T>::take(self.network_id) {
            frame_system::Pallet::<T>::dec_consumers(&account_id);
        }
        Ok(())
    }
}

/// Old contracts-compatible `add peer` request. Will be removed in the future.
#[derive(Clone, Encode, Decode, PartialEq, Eq, Debug, scale_info::TypeInfo)]
#[cfg_attr(feature = "std", derive(Serialize, Deserialize))]
#[scale_info(skip_type_params(T))]
pub struct OutgoingAddPeerCompat<T: Config> {
    pub author: <T as frame_system::pallet::Config>::AccountId,
    pub peer_address: EthAddress,
    pub peer_account_id: <T as frame_system::pallet::Config>::AccountId,
    pub nonce: <T as frame_system::pallet::Config>::Nonce,
    pub network_id: BridgeNetworkId<T>,
    pub timepoint: BridgeTimepoint<T>,
}

impl<T: Config> OutgoingAddPeerCompat<T> {
    fn corresponding_add_peer_status(&self) -> Option<RequestStatus> {
        // add_peer creates the primary request immediately before its compatibility
        // request. Reconstruct its existing hash instead of scanning transfer history;
        // completed primary requests remain addressable after leaving the queue.
        // Match System's wrapping nonce increment at the integer boundary.
        let nonce = self
            .nonce
            .checked_sub(&One::one())
            .unwrap_or_else(Bounded::max_value);
        let expected = OffchainRequest::<T>::outgoing(OutgoingRequest::AddPeer(OutgoingAddPeer {
            author: self.author.clone(),
            peer_address: self.peer_address,
            peer_account_id: self.peer_account_id.clone(),
            nonce,
            network_id: self.network_id,
            timepoint: self.timepoint,
        }));
        let hash = expected.hash();
        let stored = crate::Requests::<T>::get(self.network_id, hash)?;
        if stored.encode() != expected.encode() {
            return None;
        }
        RequestStatuses::<T>::get(self.network_id, hash)
    }

    pub fn to_eth_abi(&self, tx_hash: H256) -> Result<OutgoingAddPeerEncoded, Error<T>> {
        self.encode_compat(
            tx_hash,
            crate::OutgoingSigningDigests::<T>::contains_key(self.network_id, tx_hash),
        )
    }

    pub(crate) fn encode_compat(
        &self,
        tx_hash: H256,
        committed: bool,
    ) -> Result<OutgoingAddPeerEncoded, Error<T>> {
        let peer_address = self.peer_address;
        let network_id = encode_network_id::<T>(self.network_id)?;
        let raw = if committed {
            Pallet::<T>::active_val_master_domain()?.peer(true, peer_address, tx_hash)
        } else {
            encode_packed(&[
                Token::Address(types::H160(peer_address.0)).into(),
                Token::FixedBytes(tx_hash.0.to_vec()).into(),
            ])
        };
        Ok(OutgoingAddPeerEncoded {
            peer_address,
            tx_hash,
            network_id,
            raw,
        })
    }

    pub fn validate(
        &self,
    ) -> Result<BTreeSet<<T as frame_system::pallet::Config>::AccountId>, DispatchError> {
        let peers = crate::Peers::<T>::get(self.network_id);
        ensure!(peers.len() < MAX_PEERS, Error::<T>::CantAddMorePeers);
        ensure!(
            !peers.contains(&self.peer_account_id),
            Error::<T>::PeerIsAlreadyAdded
        );
        let pending_peer = crate::PendingPeer::<T>::get(self.network_id);
        // Previous `OutgoingAddPeer` should set the pending peer.
        ensure!(
            pending_peer.as_ref() == Some(&self.peer_account_id),
            Error::<T>::NoPendingPeer
        );
        Ok(peers)
    }

    pub fn prepare(&self, _validated_state: ()) -> Result<(), DispatchError> {
        Ok(())
    }

    pub fn finalize(&self) -> Result<(), DispatchError> {
        let add_peer_status = self
            .corresponding_add_peer_status()
            .ok_or(Error::<T>::UnknownRequest)?;
        ensure!(
            matches!(
                add_peer_status,
                RequestStatus::ApprovalsReady | RequestStatus::Done
            ),
            Error::<T>::RequestIsNotReady
        );
        Ok(())
    }

    pub fn cancel(&self) -> Result<(), DispatchError> {
        Ok(())
    }

    pub fn should_be_skipped(&self) -> bool {
        matches!(
            self.corresponding_add_peer_status(),
            Some(RequestStatus::Pending)
        )
    }
}

/// Outgoing request for removing a peer.
#[derive(Clone, Encode, Decode, PartialEq, Eq, Debug, scale_info::TypeInfo)]
#[cfg_attr(feature = "std", derive(Serialize, Deserialize))]
#[scale_info(skip_type_params(T))]
pub struct OutgoingRemovePeer<T: Config> {
    pub author: <T as frame_system::pallet::Config>::AccountId,
    pub peer_account_id: <T as frame_system::pallet::Config>::AccountId,
    pub peer_address: EthAddress,
    pub nonce: <T as frame_system::pallet::Config>::Nonce,
    pub network_id: BridgeNetworkId<T>,
    pub timepoint: BridgeTimepoint<T>,
    pub compat_hash: Option<H256>,
}

impl<T: Config> OutgoingRemovePeer<T> {
    pub fn to_eth_abi(&self, tx_hash: H256) -> Result<OutgoingRemovePeerEncoded, Error<T>> {
        let tx_hash = H256(tx_hash.0);
        let peer_address = self.peer_address;
        let network_id = encode_network_id::<T>(self.network_id)?;
        let signature_version = BridgeSignatureVersions::<T>::get(self.network_id);
        let raw = match signature_version {
            BridgeSignatureVersion::V1 => encode_packed(&[
                Token::Address(types::H160(peer_address.0)).into(),
                Token::FixedBytes(tx_hash.0.to_vec()).into(),
                Token::FixedBytes(network_id.0.to_vec()).into(),
            ]),
            BridgeSignatureVersion::V2 => encode_packed(&[
                Token::Address(
                    crate::BridgeContractAddress::<T>::get(self.network_id)
                        .0
                        .into(),
                )
                .into(),
                Token::String("removePeer".into()).into(),
                Token::Address(types::H160(peer_address.0)).into(),
                Token::FixedBytes(tx_hash.0.to_vec()).into(),
                Token::FixedBytes(network_id.0.to_vec()).into(),
            ]),
            BridgeSignatureVersion::V3 => ethabi::encode(&[
                Token::String("removePeer".into()),
                Token::Address(
                    crate::BridgeContractAddress::<T>::get(self.network_id)
                        .0
                        .into(),
                ),
                Token::Address(types::H160(peer_address.0)),
                Token::FixedBytes(tx_hash.0.to_vec()),
                Token::FixedBytes(network_id.0.to_vec()),
            ]),
        };
        Ok(OutgoingRemovePeerEncoded {
            peer_address,
            tx_hash,
            network_id,
            raw,
        })
    }

    /// Checks that the current number of peers is greater than `MIN_PEERS` and the given peer
    /// is presented in the current peer set,
    pub fn validate(
        &self,
    ) -> Result<BTreeSet<<T as frame_system::pallet::Config>::AccountId>, DispatchError> {
        let peers = crate::Peers::<T>::get(self.network_id);
        ensure!(peers.len() > MIN_PEERS, Error::<T>::CantRemoveMorePeers);
        ensure!(
            peers.contains(&self.peer_account_id),
            Error::<T>::UnknownPeerId
        );
        Ok(peers)
    }

    /// Checks that the current pending peer value is none and inserts the given one.
    pub fn prepare(&self, _validated_state: ()) -> Result<(), DispatchError> {
        let pending_peer = crate::PendingPeer::<T>::get(self.network_id);
        ensure!(pending_peer.is_none(), Error::<T>::TooManyPendingPeers);
        frame_system::Pallet::<T>::inc_consumers(&self.peer_account_id)
            .map_err(|_| Error::<T>::IncRefError)?;
        crate::PendingPeer::<T>::insert(self.network_id, self.peer_account_id.clone());
        Ok(())
    }

    /// Calls `validate` again and removes the peer from the peer set and from the multisig bridge
    /// account.
    pub fn finalize(&self) -> Result<(), DispatchError> {
        if let Some(compat_hash) = self.compat_hash {
            let compat_status = RequestStatuses::<T>::get(self.network_id, compat_hash)
                .ok_or(Error::<T>::UnknownRequest)?;
            ensure!(
                matches!(
                    compat_status,
                    RequestStatus::ApprovalsReady | RequestStatus::Done
                ),
                Error::<T>::RequestIsNotReady
            );
        }
        let mut peers = self.validate()?;
        let bridge_account = crate::Pallet::<T>::bridge_account(self.network_id)
            .ok_or(Error::<T>::UnknownNetwork)?;
        bridge_multisig::Pallet::<T>::remove_signatory(
            RawOrigin::Signed(bridge_account).into(),
            self.peer_account_id.clone(),
        )
        .map_err(|e| e.error)?;
        peers.remove(&self.peer_account_id);
        crate::Peers::<T>::insert(self.network_id, peers);
        crate::PeerAccountId::<T>::take(self.network_id, self.peer_address);
        crate::PeerAddress::<T>::take(self.network_id, &self.peer_account_id);
        crate::peer_repair::release_removed_peer::<T>(self.network_id, &self.peer_account_id);
        Ok(())
    }

    /// Cleans the current pending peer value.
    pub fn cancel(&self) -> Result<(), DispatchError> {
        if let Some(account_id) = crate::PendingPeer::<T>::take(self.network_id) {
            frame_system::Pallet::<T>::dec_consumers(&account_id);
        }
        Ok(())
    }

    pub fn should_be_skipped(&self) -> bool {
        if let Some(compat_hash) = self.compat_hash {
            // RemovePeerCompat request need to be processed first
            matches!(
                RequestStatuses::<T>::get(self.network_id, &compat_hash),
                Some(RequestStatus::Pending)
            )
        } else {
            false
        }
    }
}

/// Old contracts-compatible `remove peer` request. Will be removed in the future.
#[derive(Clone, Encode, Decode, PartialEq, Eq, Debug, scale_info::TypeInfo)]
#[cfg_attr(feature = "std", derive(Serialize, Deserialize))]
#[scale_info(skip_type_params(T))]
pub struct OutgoingRemovePeerCompat<T: Config> {
    pub author: <T as frame_system::pallet::Config>::AccountId,
    pub peer_account_id: <T as frame_system::pallet::Config>::AccountId,
    pub peer_address: EthAddress,
    pub nonce: <T as frame_system::pallet::Config>::Nonce,
    pub network_id: BridgeNetworkId<T>,
    pub timepoint: BridgeTimepoint<T>,
}

impl<T: Config> OutgoingRemovePeerCompat<T> {
    fn hash(&self) -> H256 {
        OffchainRequest::outgoing(OutgoingRequest::RemovePeerCompat(self.clone())).hash()
    }

    fn has_corresponding_remove_peer_request(&self) -> bool {
        // remove_peer creates this compatibility request first, then the primary
        // request with the next nonce and this exact compat_hash. The association
        // is already committed by the request hash and needs no new storage index.
        let nonce = self
            .nonce
            .checked_add(&One::one())
            .unwrap_or_else(Zero::zero);
        let expected =
            OffchainRequest::<T>::outgoing(OutgoingRequest::RemovePeer(OutgoingRemovePeer {
                author: self.author.clone(),
                peer_account_id: self.peer_account_id.clone(),
                peer_address: self.peer_address,
                nonce,
                network_id: self.network_id,
                timepoint: self.timepoint,
                compat_hash: Some(self.hash()),
            }));
        crate::Requests::<T>::get(self.network_id, expected.hash())
            .is_some_and(|stored| stored.encode() == expected.encode())
    }

    pub fn to_eth_abi(&self, tx_hash: H256) -> Result<OutgoingRemovePeerEncoded, Error<T>> {
        self.encode_compat(
            tx_hash,
            crate::OutgoingSigningDigests::<T>::contains_key(self.network_id, tx_hash),
        )
    }

    pub(crate) fn encode_compat(
        &self,
        tx_hash: H256,
        committed: bool,
    ) -> Result<OutgoingRemovePeerEncoded, Error<T>> {
        let peer_address = self.peer_address;
        let network_id = encode_network_id::<T>(self.network_id)?;
        let raw = if committed {
            Pallet::<T>::active_val_master_domain()?.peer(false, peer_address, tx_hash)
        } else {
            encode_packed(&[
                Token::Address(types::H160(peer_address.0)).into(),
                Token::FixedBytes(tx_hash.0.to_vec()).into(),
            ])
        };
        Ok(OutgoingRemovePeerEncoded {
            peer_address,
            tx_hash,
            network_id,
            raw,
        })
    }

    pub fn validate(
        &self,
    ) -> Result<BTreeSet<<T as frame_system::pallet::Config>::AccountId>, DispatchError> {
        let peers = crate::Peers::<T>::get(self.network_id);
        ensure!(peers.len() > MIN_PEERS, Error::<T>::CantRemoveMorePeers);
        ensure!(
            peers.contains(&self.peer_account_id),
            Error::<T>::UnknownPeerId
        );
        Ok(peers)
    }

    pub fn prepare(&self, _validated_state: ()) -> Result<(), DispatchError> {
        Ok(())
    }

    pub fn finalize(&self) -> Result<(), DispatchError> {
        ensure!(
            self.has_corresponding_remove_peer_request(),
            Error::<T>::UnknownRequest
        );
        Ok(())
    }

    pub fn cancel(&self) -> Result<(), DispatchError> {
        Ok(())
    }
}

/// Sidechain-compatible version of `OutgoingAddPeer`.
#[derive(Clone, PartialEq, Eq, Encode, Decode, Debug, scale_info::TypeInfo)]
#[cfg_attr(feature = "std", derive(Serialize, Deserialize))]
pub struct OutgoingAddPeerEncoded {
    pub peer_address: EthAddress,
    pub tx_hash: H256,
    pub network_id: H256,
    /// EABI-encoded data to be signed.
    pub raw: Vec<u8>,
}

impl OutgoingAddPeerEncoded {
    pub fn input_tokens(&self, signatures: Option<Vec<SignatureParams>>) -> Vec<Token> {
        let mut tokens = vec![
            Token::Address(types::H160(self.peer_address.0)),
            Token::FixedBytes(self.tx_hash.0.to_vec()),
        ];
        if let Some(sigs) = signatures {
            let sig_tokens = signature_params_to_tokens(sigs);
            tokens.extend(sig_tokens);
        }
        tokens
    }
}

/// Sidechain-compatible version of `OutgoingRemovePeer`.
#[derive(Clone, PartialEq, Eq, Encode, Decode, Debug, scale_info::TypeInfo)]
#[cfg_attr(feature = "std", derive(Serialize, Deserialize))]
pub struct OutgoingRemovePeerEncoded {
    pub peer_address: EthAddress,
    pub tx_hash: H256,
    pub network_id: H256,
    /// EABI-encoded data to be signed.
    pub raw: Vec<u8>,
}

impl OutgoingRemovePeerEncoded {
    pub fn input_tokens(&self, signatures: Option<Vec<SignatureParams>>) -> Vec<Token> {
        let mut tokens = vec![
            Token::Address(types::H160(self.peer_address.0)),
            Token::FixedBytes(self.tx_hash.0.to_vec()),
        ];
        if let Some(sigs) = signatures {
            let sig_tokens = signature_params_to_tokens(sigs);
            tokens.extend(sig_tokens);
        }
        tokens
    }
}

/// Outgoing request for preparing bridge for migration.
///
/// The migration is executed in 2 phases:
/// 1. Prepare both chains for migration. After the preparation, Thischain stops collecting
/// signatures for outgoing requests, but accepts all incoming requests. This phase is used to
/// get pending incoming requests to finish and to have both chains as much synchronised
/// as possible.
/// 2. Migrate the bridge. At this stage a new Sidechain contract should be deployed and Thischain
/// should be switched to it, so the old contract can't be used anymore.
#[derive(Clone, Encode, Decode, PartialEq, Eq, Debug, scale_info::TypeInfo)]
#[cfg_attr(feature = "std", derive(Serialize, Deserialize))]
#[scale_info(skip_type_params(T))]
pub struct OutgoingPrepareForMigration<T: Config> {
    pub author: <T as frame_system::pallet::Config>::AccountId,
    pub nonce: <T as frame_system::pallet::Config>::Nonce,
    pub network_id: BridgeNetworkId<T>,
    pub timepoint: BridgeTimepoint<T>,
}

impl<T: Config> OutgoingPrepareForMigration<T> {
    pub fn to_eth_abi(
        &self,
        tx_hash: H256,
    ) -> Result<OutgoingPrepareForMigrationEncoded, Error<T>> {
        let tx_hash = H256(tx_hash.0);
        let network_id = encode_network_id::<T>(self.network_id)?;
        let contract_address: EthAddress = crate::BridgeContractAddress::<T>::get(&self.network_id);
        let signature_version = BridgeSignatureVersions::<T>::get(self.network_id);
        let raw = match signature_version {
            BridgeSignatureVersion::V1 => encode_packed(&[
                Token::Address(types::EthAddress::from(contract_address.0)).into(),
                Token::FixedBytes(tx_hash.0.to_vec()).into(),
                Token::FixedBytes(network_id.0.to_vec()).into(),
            ]),
            BridgeSignatureVersion::V2 => encode_packed(&[
                Token::String("prepareMigration".into()).into(),
                Token::Address(types::EthAddress::from(contract_address.0)).into(),
                Token::FixedBytes(tx_hash.0.to_vec()).into(),
                Token::FixedBytes(network_id.0.to_vec()).into(),
            ]),
            BridgeSignatureVersion::V3 => ethabi::encode(&[
                Token::String("prepareMigration".into()),
                Token::Address(types::EthAddress::from(contract_address.0)),
                Token::FixedBytes(tx_hash.0.to_vec()),
                Token::FixedBytes(network_id.0.to_vec()),
            ]),
        };
        Ok(OutgoingPrepareForMigrationEncoded {
            this_contract_address: contract_address,
            tx_hash,
            network_id,
            raw,
        })
    }

    pub fn validate(&self) -> Result<(), DispatchError> {
        Ok(())
    }

    pub fn prepare(&self, _validated_state: ()) -> Result<(), DispatchError> {
        Ok(())
    }

    pub fn cancel(&self) -> Result<(), DispatchError> {
        Ok(())
    }

    pub fn finalize(&self) -> Result<(), DispatchError> {
        Ok(())
    }
}

/// Sidechain-compatible version of `OutgoingPrepareForMigration`.
#[derive(Clone, PartialEq, Eq, Encode, Decode, Debug, scale_info::TypeInfo)]
#[cfg_attr(feature = "std", derive(Serialize, Deserialize))]
pub struct OutgoingPrepareForMigrationEncoded {
    pub this_contract_address: EthAddress,
    pub tx_hash: H256,
    pub network_id: H256,
    /// EABI-encoded data to be signed.
    pub raw: Vec<u8>,
}

// Encoded requests have a stable SCALE layout across runtime versions.
// V3 migration preimages use ABI words. The packed prepare preimages have
// 84 or 100 bytes, and the packed migrate preimages have 104 + 32n bytes.
pub(super) fn migration_has_contract_argument(raw: &[u8]) -> bool {
    raw.len() % 32 != 0
}

impl OutgoingPrepareForMigrationEncoded {
    pub fn input_tokens(&self, signatures: Option<Vec<SignatureParams>>) -> Vec<Token> {
        let mut tokens = Vec::new();
        if migration_has_contract_argument(&self.raw) {
            tokens.push(Token::Address(self.this_contract_address.0.into()));
        }
        tokens.push(Token::FixedBytes(self.tx_hash.0.to_vec()));
        if let Some(sigs) = signatures {
            let sig_tokens = signature_params_to_tokens(sigs);
            tokens.extend(sig_tokens);
        }
        tokens
    }
}

/// Outgoing request for migrating the bridge. For the full migration process description see
/// `OutgoingPrepareForMigration` request.
#[derive(Clone, Encode, Decode, PartialEq, Eq, Debug, scale_info::TypeInfo)]
#[cfg_attr(feature = "std", derive(Serialize, Deserialize))]
#[scale_info(skip_type_params(T))]
pub struct OutgoingMigrate<T: Config> {
    pub author: <T as frame_system::pallet::Config>::AccountId,
    pub new_contract_address: EthAddress,
    pub erc20_native_tokens: Vec<EthAddress>,
    pub nonce: <T as frame_system::pallet::Config>::Nonce,
    pub network_id: BridgeNetworkId<T>,
    pub timepoint: BridgeTimepoint<T>,
    pub new_signature_version: BridgeSignatureVersion,
}

impl<T: Config> OutgoingMigrate<T> {
    pub fn to_eth_abi(&self, tx_hash: H256) -> Result<OutgoingMigrateEncoded, Error<T>> {
        let tx_hash = H256(tx_hash.0);
        let network_id = encode_network_id::<T>(self.network_id)?;
        let contract_address: EthAddress = crate::BridgeContractAddress::<T>::get(&self.network_id);
        let signature_version = BridgeSignatureVersions::<T>::get(self.network_id);
        let raw = self.encode_migration_message(
            signature_version,
            contract_address,
            tx_hash,
            network_id,
        )?;
        Ok(OutgoingMigrateEncoded {
            this_contract_address: contract_address,
            tx_hash,
            new_contract_address: self.new_contract_address,
            erc20_native_tokens: self.erc20_native_tokens.clone(),
            network_id,
            raw,
        })
    }

    fn encode_migration_message(
        &self,
        signature_version: BridgeSignatureVersion,
        contract_address: EthAddress,
        tx_hash: H256,
        network_id: H256,
    ) -> Result<Vec<u8>, Error<T>> {
        // Preserve each signature version without ethabi's intermediate Vec<Word>
        // reserving byte lengths as counts of 32-byte words. Both the V3 ABI and
        // the legacy packed-array encoder otherwise exceed the Wasm allocation
        // limit for valid migration requests.
        let fixed_len = match signature_version {
            BridgeSignatureVersion::V1 | BridgeSignatureVersion::V2 => 104,
            BridgeSignatureVersion::V3 => 288,
        };
        let encoded_len = self
            .erc20_native_tokens
            .len()
            .checked_mul(32)
            .and_then(|bytes| bytes.checked_add(fixed_len))
            .ok_or(Error::<T>::InvalidArray)?;
        let token_count: u64 = self
            .erc20_native_tokens
            .len()
            .try_into()
            .map_err(|_| Error::<T>::InvalidArray)?;
        let mut raw = Vec::new();
        raw.try_reserve_exact(encoded_len)
            .map_err(|_| Error::<T>::InvalidArray)?;

        match signature_version {
            BridgeSignatureVersion::V1 | BridgeSignatureVersion::V2 => {
                // Packed contract addresses precede the hash and padded array.
                raw.extend_from_slice(&contract_address.0);
                raw.extend_from_slice(&self.new_contract_address.0);
                raw.extend_from_slice(&tx_hash.0);
            }
            BridgeSignatureVersion::V3 => {
                // Six heads: string offset, old/new contract, hash, array offset,
                // network. The string tail occupies two words at byte 192.
                raw.extend_from_slice(&U256::from(192u32).to_big_endian());
                for address in [contract_address, self.new_contract_address] {
                    raw.extend_from_slice(&[0; 12]);
                    raw.extend_from_slice(&address.0);
                }
                raw.extend_from_slice(&tx_hash.0);
                raw.extend_from_slice(&U256::from(256u32).to_big_endian());
                raw.extend_from_slice(&network_id.0);
                raw.extend_from_slice(&U256::from(7u32).to_big_endian());
                raw.extend_from_slice(b"migrate");
                raw.extend_from_slice(&[0; 25]);
                raw.extend_from_slice(&U256::from(token_count).to_big_endian());
            }
        }
        for address in &self.erc20_native_tokens {
            raw.extend_from_slice(&[0; 12]);
            raw.extend_from_slice(&address.0);
        }
        if matches!(
            signature_version,
            BridgeSignatureVersion::V1 | BridgeSignatureVersion::V2
        ) {
            // Legacy arrays have no length/offset word; the network follows them.
            raw.extend_from_slice(&network_id.0);
        }
        debug_assert_eq!(raw.len(), encoded_len);
        Ok(raw)
    }

    pub fn validate(&self) -> Result<(), DispatchError> {
        ensure!(
            crate::BridgeStatuses::<T>::get(self.network_id).ok_or(Error::<T>::UnknownNetwork)?
                == BridgeStatus::Migrating,
            Error::<T>::ContractIsNotInMigrationStage
        );
        Ok(())
    }

    pub(crate) fn ensure_reserved(&self, hash: H256) -> Result<(), Error<T>> {
        ensure!(
            crate::PendingMigrationTarget::<T>::get(self.network_id)
                == Some((hash, self.new_contract_address)),
            Error::<T>::ContractIsNotInMigrationStage
        );
        Ok(())
    }

    pub fn prepare(&self, hash: H256) -> Result<(), DispatchError> {
        // An old approved migration may have a version without a recoverable
        // destination. Preserve it for reconciliation before accepting new work.
        ensure!(
            !crate::PendingMigrationTarget::<T>::contains_key(self.network_id)
                && !crate::PendingBridgeSignatureVersions::<T>::contains_key(self.network_id),
            Error::<T>::ContractIsAlreadyInMigrationStage
        );
        crate::PendingMigrationTarget::<T>::insert(
            self.network_id,
            (hash, self.new_contract_address),
        );
        Ok(())
    }

    pub fn cancel(&self, hash: H256) -> Result<(), DispatchError> {
        self.ensure_reserved(hash)?;
        ensure!(
            !crate::PendingBridgeSignatureVersions::<T>::contains_key(self.network_id),
            Error::<T>::PublicApprovalsRequireSettlement
        );
        crate::PendingMigrationTarget::<T>::remove(self.network_id);
        Ok(())
    }

    pub fn finalize(&self, hash: H256) -> Result<(), DispatchError> {
        self.validate()?;
        self.ensure_reserved(hash)?;
        crate::PendingBridgeSignatureVersions::<T>::insert(
            self.network_id,
            self.new_signature_version,
        );
        Ok(())
    }
}

/// Sidechain-compatible version of `OutgoingMigrate`.
#[derive(Clone, PartialEq, Eq, Encode, Decode, Debug, scale_info::TypeInfo)]
#[cfg_attr(feature = "std", derive(Serialize, Deserialize))]
pub struct OutgoingMigrateEncoded {
    pub this_contract_address: EthAddress,
    pub tx_hash: H256,
    pub new_contract_address: EthAddress,
    pub erc20_native_tokens: Vec<EthAddress>,
    pub network_id: H256,
    /// EABI-encoded data to be signed.
    pub raw: Vec<u8>,
}

impl OutgoingMigrateEncoded {
    pub fn input_tokens(&self, signatures: Option<Vec<SignatureParams>>) -> Vec<Token> {
        let mut tokens = Vec::new();
        if migration_has_contract_argument(&self.raw) {
            tokens.push(Token::Address(self.this_contract_address.0.into()));
        }
        tokens.extend([
            Token::FixedBytes(self.tx_hash.0.to_vec()),
            Token::Address(self.new_contract_address.0.into()),
            Token::Array(
                self.erc20_native_tokens
                    .iter()
                    .map(|token| Token::Address(token.0.into()))
                    .collect(),
            ),
        ]);
        if let Some(sigs) = signatures {
            let sig_tokens = signature_params_to_tokens(sigs);
            tokens.extend(sig_tokens);
        }
        tokens
    }
}

/// A helper structure used to add or remove peer on Ethereum network.
///
/// On Ethereum network, legacy peer compatibility still applies to the Main and VAL contracts.
/// The old XOR contract is deprecated and no longer gates peer readiness.
#[derive(Clone, Default, PartialEq, Eq, Encode, Decode, Debug, scale_info::TypeInfo)]
#[cfg_attr(feature = "std", derive(Serialize, Deserialize))]
pub struct EthPeersSync {
    is_bridge_ready: bool,
    is_xor_ready: bool,
    is_val_ready: bool,
}

impl EthPeersSync {
    pub(crate) fn acknowledged(&self, compat: bool) -> bool {
        if compat {
            self.is_val_ready
        } else {
            self.is_bridge_ready
        }
    }

    pub fn is_ready(&self) -> bool {
        self.is_bridge_ready && self.is_val_ready
    }

    pub fn bridge_ready(&mut self) {
        self.is_bridge_ready = true;
    }

    pub fn xor_ready(&mut self) {
        self.is_xor_ready = true;
    }

    pub fn val_ready(&mut self) {
        self.is_val_ready = true;
    }

    pub fn reset(&mut self) {
        self.is_val_ready = false;
        self.is_xor_ready = false;
        self.is_bridge_ready = false;
    }
}

/// Parses a `tx_hash` argument of a contract call. `tx_hash` is usually a hash of a Thischain's
/// outgoing request (`OutgoingRequest`).
pub fn parse_hash_from_call<T: Config>(
    tokens: Vec<Token>,
    tx_hash_arg_pos: usize,
) -> Result<H256, Error<T>> {
    tokens
        .get(tx_hash_arg_pos)
        .cloned()
        .and_then(Decoder::<T>::parse_h256)
        .ok_or_else(|| Error::<T>::FailedToParseTxHashInCall.into())
}

macro_rules! impl_from_for_outgoing_requests {
    ($($req:ty, $var:ident);+ $(;)?) => {$(
        impl<T: Config> From<$req> for OutgoingRequest<T> {
            fn from(v: $req) -> Self {
                Self::$var(v)
            }
        }

        impl<T: Config> From<$req> for OffchainRequest<T> {
            fn from(v: $req) -> Self {
                Self::outgoing(v.into())
            }
        }
    )+};
}

impl_from_for_outgoing_requests! {
    OutgoingTransfer<T>, Transfer;
    OutgoingAddAsset<T>, AddAsset;
    OutgoingAddToken<T>, AddToken;
    OutgoingAddPeer<T>, AddPeer;
    OutgoingAddPeerCompat<T>, AddPeerCompat;
    OutgoingRemovePeer<T>, RemovePeer;
    OutgoingRemovePeerCompat<T>, RemovePeerCompat;
    OutgoingPrepareForMigration<T>, PrepareForMigration;
    OutgoingMigrate<T>, Migrate;
}
