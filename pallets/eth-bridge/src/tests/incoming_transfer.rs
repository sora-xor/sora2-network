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

use super::assert_last_event;
use super::mock::*;
use super::Error;
use crate::contract::{ContractEvent, DepositEvent};
use crate::requests::{
    AssetKind, IncomingRequest, IncomingRequestKind, IncomingTransactionRequestKind,
    LoadIncomingRequest, LoadIncomingTransactionRequest, OffchainRequest, RequestStatus,
};
use crate::tests::mock::{get_account_id_from_seed, ExtBuilder};
use crate::tests::{
    approve_last_request, assert_incoming_request_done,
    assert_incoming_request_registration_failed, request_incoming, Assets, ETH_NETWORK_ID,
};
use crate::types::{Log, TransactionReceipt};
use crate::{
    types, AssetConfig, DeprecatedSidechainTokens, EthAddress, RegisteredSidechainToken,
    CONFIRMATION_INTERVAL, LEGACY_ETHEREUM_XOR_TOKEN_ADDRESS,
};
use codec::Encode;
use common::{
    balance, AssetId32, AssetInfoProvider, Balance, PredefinedAssetId, DEFAULT_BALANCE_PRECISION,
    PSWAP, USDT, VAL, XOR,
};
use ethereum_types::U256;
use frame_support::assert_noop;
use frame_support::dispatch::{DispatchErrorWithPostInfo, Pays, PostDispatchInfo};
use frame_support::{assert_err, assert_ok};
use hex_literal::hex;
use sp_core::{sr25519, H256};
use sp_runtime::DispatchError;
use std::str::FromStr;

#[test]
fn incoming_transfer_prepare_should_fail_for_unknown_network() {
    let (mut ext, _state) = ExtBuilder::default().build();

    ext.execute_with(|| {
        let alice = get_account_id_from_seed::<sr25519::Public>("Alice");
        let request = crate::IncomingTransfer::<Runtime> {
            from: EthAddress::from([1; 20]),
            to: alice.clone(),
            asset_id: XOR.into(),
            asset_kind: AssetKind::Thischain,
            amount: 100u32.into(),
            author: alice,
            tx_hash: H256::repeat_byte(0xCD),
            at_height: 1,
            timepoint: Default::default(),
            network_id: ETH_NETWORK_ID + 1,
            should_take_fee: false,
        };
        assert_err!(request.prepare(), Error::UnknownNetwork);
    });
}

#[test]
fn should_not_accept_duplicated_incoming_transfer() {
    let (mut ext, _state) = ExtBuilder::default().build();

    ext.execute_with(|| {
        let net_id = ETH_NETWORK_ID;
        let alice = get_account_id_from_seed::<sr25519::Public>("Alice");
        assert_ok!(EthBridge::request_from_sidechain(
            RuntimeOrigin::signed(alice.clone()),
            H256::from_slice(&[1u8; 32]),
            IncomingTransactionRequestKind::Transfer.into(),
            net_id,
        ));
        assert_err!(
            EthBridge::request_from_sidechain(
                RuntimeOrigin::signed(alice.clone()),
                H256::from_slice(&[1u8; 32]),
                IncomingTransactionRequestKind::Transfer.into(),
                net_id,
            ),
            Error::DuplicatedRequest
        );
    });
}

#[test]
fn should_not_accept_approved_incoming_transfer() {
    let (mut ext, state) = ExtBuilder::default().build();

    ext.execute_with(|| {
        let net_id = ETH_NETWORK_ID;
        let alice = get_account_id_from_seed::<sr25519::Public>("Alice");
        let tx_hash = request_incoming(
            alice.clone(),
            H256::from_slice(&[1u8; 32]),
            IncomingTransactionRequestKind::Transfer.into(),
            net_id,
        )
        .unwrap();
        let incoming_transfer = IncomingRequest::Transfer(crate::IncomingTransfer {
            from: EthAddress::from([1; 20]),
            to: alice.clone(),
            asset_id: XOR.into(),
            asset_kind: AssetKind::Thischain,
            amount: 100u32.into(),
            author: alice.clone(),
            tx_hash,
            at_height: 1,
            timepoint: Default::default(),
            network_id: ETH_NETWORK_ID,
            should_take_fee: false,
        });
        assert_incoming_request_done(&state, incoming_transfer.clone()).unwrap();
        assert_err!(
            EthBridge::request_from_sidechain(
                RuntimeOrigin::signed(alice.clone()),
                H256::from_slice(&[1u8; 32]),
                IncomingTransactionRequestKind::Transfer.into(),
                net_id,
            ),
            Error::DuplicatedRequest
        );
    });
}

#[test]
fn should_success_incoming_transfer() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        let net_id = ETH_NETWORK_ID;
        let alice = get_account_id_from_seed::<sr25519::Public>("Alice");
        let tx_hash = request_incoming(
            alice.clone(),
            H256::from_slice(&[1u8; 32]),
            IncomingTransactionRequestKind::Transfer.into(),
            net_id,
        )
        .unwrap();
        let incoming_transfer = IncomingRequest::Transfer(crate::IncomingTransfer {
            from: EthAddress::from([1; 20]),
            to: alice.clone(),
            asset_id: XOR.into(),
            asset_kind: AssetKind::Thischain,
            amount: 100u32.into(),
            author: alice.clone(),
            tx_hash,
            at_height: 1,
            timepoint: Default::default(),
            network_id: ETH_NETWORK_ID,
            should_take_fee: false,
        });
        assert_eq!(Assets::total_balance(&XOR.into(), &alice).unwrap(), 0);
        assert_incoming_request_done(&state, incoming_transfer.clone()).unwrap();
        assert_eq!(
            Assets::total_balance(&XOR.into(), &alice).unwrap(),
            100u32.into()
        );
    });
}

#[test]
fn should_reject_direct_incoming_transfer_when_xor_mapping_points_to_legacy_ethereum_token() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        let net_id = ETH_NETWORK_ID;
        let alice = get_account_id_from_seed::<sr25519::Public>("Alice");
        RegisteredSidechainToken::<Runtime>::insert(net_id, XOR, LEGACY_ETHEREUM_XOR_TOKEN_ADDRESS);
        let tx_hash = request_incoming(
            alice.clone(),
            H256::from_slice(&[9u8; 32]),
            IncomingTransactionRequestKind::Transfer.into(),
            net_id,
        )
        .unwrap();
        let incoming_transfer = IncomingRequest::Transfer(crate::IncomingTransfer {
            from: EthAddress::from([1; 20]),
            to: alice.clone(),
            asset_id: XOR.into(),
            asset_kind: AssetKind::Thischain,
            amount: 100u32.into(),
            author: alice.clone(),
            tx_hash,
            at_height: 1,
            timepoint: Default::default(),
            network_id: ETH_NETWORK_ID,
            should_take_fee: false,
        });

        assert_incoming_request_registration_failed(
            &state,
            incoming_transfer,
            Error::DeprecatedLegacyXor,
        )
        .unwrap();
        assert_eq!(Assets::total_balance(&XOR.into(), &alice).unwrap(), 0);
    });
}

#[test]
fn should_reject_direct_incoming_transfer_when_any_asset_points_to_legacy_ethereum_xor_token() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        let net_id = ETH_NETWORK_ID;
        let alice = get_account_id_from_seed::<sr25519::Public>("Alice");
        RegisteredSidechainToken::<Runtime>::insert(net_id, VAL, LEGACY_ETHEREUM_XOR_TOKEN_ADDRESS);
        let tx_hash = request_incoming(
            alice.clone(),
            H256::from_slice(&[11u8; 32]),
            IncomingTransactionRequestKind::Transfer.into(),
            net_id,
        )
        .unwrap();
        let incoming_transfer = IncomingRequest::Transfer(crate::IncomingTransfer {
            from: EthAddress::from([1; 20]),
            to: alice.clone(),
            asset_id: VAL.into(),
            asset_kind: AssetKind::Thischain,
            amount: 100u32.into(),
            author: alice.clone(),
            tx_hash,
            at_height: 1,
            timepoint: Default::default(),
            network_id: ETH_NETWORK_ID,
            should_take_fee: false,
        });

        assert_incoming_request_registration_failed(
            &state,
            incoming_transfer,
            Error::DeprecatedLegacyXor,
        )
        .unwrap();
        assert_eq!(Assets::total_balance(&VAL.into(), &alice).unwrap(), 0);
    });
}

#[test]
fn should_reject_direct_incoming_xor_transfer_after_legacy_ethereum_xor_decommission() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        let net_id = ETH_NETWORK_ID;
        let alice = get_account_id_from_seed::<sr25519::Public>("Alice");
        crate::migration::decommission_legacy_ethereum_xor::<Runtime>();
        let tx_hash = request_incoming(
            alice.clone(),
            H256::from_slice(&[12u8; 32]),
            IncomingTransactionRequestKind::Transfer.into(),
            net_id,
        )
        .unwrap();
        let incoming_transfer = IncomingRequest::Transfer(crate::IncomingTransfer {
            from: EthAddress::from([1; 20]),
            to: alice.clone(),
            asset_id: XOR.into(),
            asset_kind: AssetKind::Thischain,
            amount: 100u32.into(),
            author: alice.clone(),
            tx_hash,
            at_height: 1,
            timepoint: Default::default(),
            network_id: ETH_NETWORK_ID,
            should_take_fee: false,
        });

        assert_incoming_request_registration_failed(
            &state,
            incoming_transfer,
            Error::DeprecatedLegacyXor,
        )
        .unwrap();
        assert_eq!(Assets::total_balance(&XOR.into(), &alice).unwrap(), 0);
    });
}

#[test]
fn should_accept_direct_incoming_xor_transfer_after_thischain_reregistration() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        let net_id = ETH_NETWORK_ID;
        let alice = get_account_id_from_seed::<sr25519::Public>("Alice");
        crate::migration::decommission_legacy_ethereum_xor::<Runtime>();
        assert_ok!(EthBridge::add_asset(
            RuntimeOrigin::root(),
            XOR.into(),
            net_id
        ));
        approve_last_request(&state, net_id).expect("request wasn't approved");
        let bridge_acc_id = state.networks[&net_id].config.bridge_account_id.clone();
        Assets::mint_to(&XOR.into(), &bridge_acc_id, &bridge_acc_id, 100u32.into()).unwrap();

        let tx_hash = request_incoming(
            alice.clone(),
            H256::from_slice(&[15u8; 32]),
            IncomingTransactionRequestKind::Transfer.into(),
            net_id,
        )
        .unwrap();
        let incoming_transfer = IncomingRequest::Transfer(crate::IncomingTransfer {
            from: EthAddress::from([1; 20]),
            to: alice.clone(),
            asset_id: XOR.into(),
            asset_kind: AssetKind::Thischain,
            amount: 100u32.into(),
            author: alice.clone(),
            tx_hash,
            at_height: 1,
            timepoint: Default::default(),
            network_id: ETH_NETWORK_ID,
            should_take_fee: false,
        });

        assert_eq!(Assets::total_balance(&XOR.into(), &alice).unwrap(), 0);
        assert_incoming_request_done(&state, incoming_transfer).unwrap();
        assert_eq!(
            Assets::total_balance(&XOR.into(), &alice).unwrap(),
            100u32.into()
        );
    });
}

#[test]
fn should_reject_stale_incoming_xor_asset_kind_after_thischain_reregistration() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        let net_id = ETH_NETWORK_ID;
        let alice = get_account_id_from_seed::<sr25519::Public>("Alice");

        crate::migration::decommission_legacy_ethereum_xor::<Runtime>();
        assert_ok!(EthBridge::add_asset(
            RuntimeOrigin::root(),
            XOR.into(),
            net_id
        ));
        approve_last_request(&state, net_id).expect("request wasn't approved");
        assert!(EthBridge::is_ethereum_xor_thischain_registration(
            net_id,
            &XOR.into()
        ));

        for (asset_kind, tx_hash) in [
            (AssetKind::Sidechain, H256::from_slice(&[16u8; 32])),
            (AssetKind::SidechainOwned, H256::from_slice(&[17u8; 32])),
        ] {
            let incoming_transfer = IncomingRequest::Transfer(crate::IncomingTransfer {
                from: EthAddress::from([1; 20]),
                to: alice.clone(),
                asset_id: XOR.into(),
                asset_kind,
                amount: 100u32.into(),
                author: alice.clone(),
                tx_hash,
                at_height: 1,
                timepoint: Default::default(),
                network_id: net_id,
                should_take_fee: false,
            });

            assert_incoming_request_registration_failed(
                &state,
                incoming_transfer,
                Error::DeprecatedLegacyXor,
            )
            .unwrap();
        }

        assert_eq!(Assets::total_balance(&XOR.into(), &alice).unwrap(), 0);
    });
}

#[test]
fn should_reject_imported_legacy_transfer_xor_after_thischain_reregistration() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        let net_id = ETH_NETWORK_ID;
        let alice = get_account_id_from_seed::<sr25519::Public>("Alice");
        let bridge_acc_id = state.networks[&net_id].config.bridge_account_id.clone();

        crate::migration::decommission_legacy_ethereum_xor::<Runtime>();
        assert_ok!(EthBridge::add_asset(
            RuntimeOrigin::root(),
            XOR.into(),
            net_id
        ));
        approve_last_request(&state, net_id).expect("request wasn't approved");
        assert!(EthBridge::is_ethereum_xor_thischain_registration(
            net_id,
            &XOR.into()
        ));

        let load_request = LoadIncomingRequest::Transaction(LoadIncomingTransactionRequest::new(
            alice.clone(),
            H256::from_slice(&[18u8; 32]),
            Default::default(),
            IncomingTransactionRequestKind::TransferXOR,
            net_id,
        ));
        let load_request_hash = load_request.hash();
        let incoming_transfer = IncomingRequest::Transfer(crate::IncomingTransfer {
            from: EthAddress::from([1; 20]),
            to: alice.clone(),
            asset_id: XOR.into(),
            asset_kind: AssetKind::Thischain,
            amount: 100u32.into(),
            author: alice.clone(),
            tx_hash: load_request_hash,
            at_height: 1,
            timepoint: Default::default(),
            network_id: net_id,
            should_take_fee: false,
        });
        let queue = crate::RequestsQueue::<Runtime>::get(net_id);

        let error = EthBridge::import_incoming_request(
            RuntimeOrigin::signed(bridge_acc_id),
            load_request,
            Ok(incoming_transfer),
        )
        .unwrap_err();
        let expected_error: DispatchError = Error::DeprecatedLegacyXor.into();
        assert_eq!(error.error, expected_error);
        assert_eq!(error.post_info.pays_fee, Pays::Yes.into());

        assert_eq!(crate::RequestsQueue::<Runtime>::get(net_id), queue);
        assert!(crate::Requests::<Runtime>::get(net_id, load_request_hash).is_none());
        assert!(crate::RequestStatuses::<Runtime>::get(net_id, load_request_hash).is_none());
        assert_eq!(Assets::total_balance(&XOR.into(), &alice).unwrap(), 0);
    });
}

#[test]
fn should_reject_stale_pending_xor_sidechain_transfer_on_finalize_after_reregistration() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        let net_id = ETH_NETWORK_ID;
        let alice = get_account_id_from_seed::<sr25519::Public>("Alice");
        let bridge_acc_id = state.networks[&net_id].config.bridge_account_id.clone();

        crate::migration::decommission_legacy_ethereum_xor::<Runtime>();
        assert_ok!(EthBridge::add_asset(
            RuntimeOrigin::root(),
            XOR.into(),
            net_id
        ));
        approve_last_request(&state, net_id).expect("request wasn't approved");
        assert!(EthBridge::is_ethereum_xor_thischain_registration(
            net_id,
            &XOR.into()
        ));

        let stale_transfer = IncomingRequest::Transfer(crate::IncomingTransfer {
            from: EthAddress::from([1; 20]),
            to: alice.clone(),
            asset_id: XOR.into(),
            asset_kind: AssetKind::Sidechain,
            amount: 100u32.into(),
            author: alice.clone(),
            tx_hash: H256::from_slice(&[19u8; 32]),
            at_height: 1,
            timepoint: Default::default(),
            network_id: net_id,
            should_take_fee: false,
        });
        let stale_request = OffchainRequest::incoming(stale_transfer);
        let stale_request_hash = stale_request.hash();
        crate::Requests::<Runtime>::insert(net_id, stale_request_hash, stale_request);
        crate::RequestStatuses::<Runtime>::insert(
            net_id,
            stale_request_hash,
            RequestStatus::Pending,
        );
        crate::RequestsQueue::<Runtime>::mutate(net_id, |queue| queue.push(stale_request_hash));

        assert_ok!(EthBridge::finalize_incoming_request(
            RuntimeOrigin::signed(bridge_acc_id),
            stale_request_hash,
            net_id,
        ));

        assert_eq!(
            crate::RequestStatuses::<Runtime>::get(net_id, stale_request_hash),
            Some(RequestStatus::Failed(Error::DeprecatedLegacyXor.into()))
        );
        assert!(!crate::RequestsQueue::<Runtime>::get(net_id).contains(&stale_request_hash));
        assert_eq!(Assets::total_balance(&XOR.into(), &alice).unwrap(), 0);
    });
}

#[test]
fn should_reject_direct_incoming_add_token_for_legacy_ethereum_xor_address() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        let net_id = ETH_NETWORK_ID;
        let alice = get_account_id_from_seed::<sr25519::Public>("Alice");
        let tx_hash = request_incoming(
            alice.clone(),
            H256::from_slice(&[10u8; 32]),
            IncomingTransactionRequestKind::AddAsset.into(),
            net_id,
        )
        .unwrap();
        let incoming_add_token = IncomingRequest::AddToken(crate::IncomingAddToken {
            token_address: LEGACY_ETHEREUM_XOR_TOKEN_ADDRESS,
            asset_id: VAL.into(),
            precision: DEFAULT_BALANCE_PRECISION,
            symbol: Default::default(),
            name: Default::default(),
            author: alice,
            tx_hash,
            at_height: 1,
            timepoint: Default::default(),
            network_id: net_id,
        });

        assert_incoming_request_registration_failed(
            &state,
            incoming_add_token,
            Error::DeprecatedLegacyXor,
        )
        .unwrap();
    });
}

#[test]
fn should_reject_direct_incoming_add_token_for_deprecated_sidechain_token_storage() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        let net_id = ETH_NETWORK_ID;
        let alice = get_account_id_from_seed::<sr25519::Public>("Alice");
        let deprecated_token = EthAddress::from([66; 20]);
        DeprecatedSidechainTokens::<Runtime>::insert(net_id, deprecated_token, true);
        let tx_hash = request_incoming(
            alice.clone(),
            H256::from_slice(&[13u8; 32]),
            IncomingTransactionRequestKind::AddAsset.into(),
            net_id,
        )
        .unwrap();
        let incoming_add_token = IncomingRequest::AddToken(crate::IncomingAddToken {
            token_address: deprecated_token,
            asset_id: VAL.into(),
            precision: DEFAULT_BALANCE_PRECISION,
            symbol: Default::default(),
            name: Default::default(),
            author: alice,
            tx_hash,
            at_height: 1,
            timepoint: Default::default(),
            network_id: net_id,
        });

        assert_incoming_request_registration_failed(
            &state,
            incoming_add_token,
            Error::DeprecatedLegacyXor,
        )
        .unwrap();
    });
}

#[test]
fn should_fail_preexisting_incoming_add_token_for_legacy_ethereum_xor_on_finalize() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        let net_id = ETH_NETWORK_ID;
        let alice = get_account_id_from_seed::<sr25519::Public>("Alice");
        let incoming_add_token = IncomingRequest::AddToken(crate::IncomingAddToken {
            token_address: LEGACY_ETHEREUM_XOR_TOKEN_ADDRESS,
            asset_id: VAL.into(),
            precision: DEFAULT_BALANCE_PRECISION,
            symbol: Default::default(),
            name: Default::default(),
            author: alice,
            tx_hash: H256::from_slice(&[14u8; 32]),
            at_height: 1,
            timepoint: Default::default(),
            network_id: net_id,
        });
        let request = OffchainRequest::incoming(incoming_add_token);
        let request_hash = request.hash();
        crate::Requests::<Runtime>::insert(net_id, request_hash, request);
        crate::RequestStatuses::<Runtime>::insert(net_id, request_hash, RequestStatus::Pending);
        crate::RequestsQueue::<Runtime>::mutate(net_id, |queue| queue.push(request_hash));

        let bridge_acc_id = state.networks[&net_id].config.bridge_account_id.clone();
        assert_ok!(EthBridge::finalize_incoming_request(
            RuntimeOrigin::signed(bridge_acc_id),
            request_hash,
            net_id,
        ));

        let expected_error: DispatchError = Error::DeprecatedLegacyXor.into();
        assert_eq!(
            crate::RequestStatuses::<Runtime>::get(net_id, request_hash),
            Some(RequestStatus::Failed(expected_error))
        );
        assert!(!crate::RequestsQueue::<Runtime>::get(net_id).contains(&request_hash));
        assert!(crate::RegisteredSidechainAsset::<Runtime>::get(
            net_id,
            LEGACY_ETHEREUM_XOR_TOKEN_ADDRESS
        )
        .is_none());
    });
}

#[test]
fn should_fail_preexisting_incoming_transfer_if_mapping_becomes_deprecated_before_finalize() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        let net_id = ETH_NETWORK_ID;
        let alice = get_account_id_from_seed::<sr25519::Public>("Alice");
        let val_token = RegisteredSidechainToken::<Runtime>::get(net_id, VAL).unwrap();
        let incoming_transfer = IncomingRequest::Transfer(crate::IncomingTransfer {
            from: EthAddress::from([1; 20]),
            to: alice.clone(),
            asset_id: VAL.into(),
            asset_kind: AssetKind::Sidechain,
            amount: 100u32.into(),
            author: alice.clone(),
            tx_hash: H256::from_slice(&[15u8; 32]),
            at_height: 1,
            timepoint: Default::default(),
            network_id: net_id,
            should_take_fee: false,
        });
        let request = OffchainRequest::incoming(incoming_transfer);
        let request_hash = request.hash();
        crate::Requests::<Runtime>::insert(net_id, request_hash, request);
        crate::RequestStatuses::<Runtime>::insert(net_id, request_hash, RequestStatus::Pending);
        crate::RequestsQueue::<Runtime>::mutate(net_id, |queue| queue.push(request_hash));

        DeprecatedSidechainTokens::<Runtime>::insert(net_id, val_token, true);

        let bridge_acc_id = state.networks[&net_id].config.bridge_account_id.clone();
        assert_ok!(EthBridge::finalize_incoming_request(
            RuntimeOrigin::signed(bridge_acc_id),
            request_hash,
            net_id,
        ));

        let expected_error: DispatchError = Error::DeprecatedLegacyXor.into();
        assert_eq!(
            crate::RequestStatuses::<Runtime>::get(net_id, request_hash),
            Some(RequestStatus::Failed(expected_error))
        );
        assert!(!crate::RequestsQueue::<Runtime>::get(net_id).contains(&request_hash));
        assert_eq!(Assets::total_balance(&VAL.into(), &alice).unwrap(), 0);
    });
}

#[test]
fn should_cancel_incoming_transfer() {
    let mut builder = ExtBuilder::new();
    let net_id = builder.add_network(
        vec![AssetConfig::Sidechain {
            id: XOR.into(),
            sidechain_id: sp_core::H160::from_str("41fd72257597aa14c7231a7b1aaa29fce868f677")
                .unwrap(),
            owned: true,
            precision: DEFAULT_BALANCE_PRECISION,
        }],
        Some(vec![(XOR.into(), Balance::from(100u32))]),
        None,
        Default::default(),
    );
    let (mut ext, state) = builder.build();
    ext.execute_with(|| {
        let bridge_acc_id = state.networks[&net_id].config.bridge_account_id.clone();
        let alice = get_account_id_from_seed::<sr25519::Public>("Alice");
        Assets::mint_to(&XOR.into(), &alice, &alice, 100000u32.into()).unwrap();
        let bob = get_account_id_from_seed::<sr25519::Public>("Bob");
        let tx_hash = request_incoming(
            alice.clone(),
            H256::from_slice(&[1u8; 32]),
            IncomingTransactionRequestKind::Transfer.into(),
            net_id,
        )
        .unwrap();
        let incoming_transfer = IncomingRequest::Transfer(crate::IncomingTransfer {
            from: EthAddress::from([1; 20]),
            to: alice.clone(),
            asset_id: XOR.into(),
            asset_kind: AssetKind::Thischain,
            amount: 100u32.into(),
            author: alice.clone(),
            tx_hash,
            at_height: 1,
            timepoint: Default::default(),
            network_id: ETH_NETWORK_ID,
            should_take_fee: false,
        });
        assert_ok!(EthBridge::register_incoming_request(
            RuntimeOrigin::signed(bridge_acc_id.clone()),
            incoming_transfer.clone(),
        ));
        assert_eq!(
            Assets::total_balance(&XOR.into(), &alice).unwrap(),
            100000u32.into()
        );
        Assets::unreserve(&XOR.into(), &bridge_acc_id, 100u32.into()).unwrap();
        Assets::transfer_from(&XOR.into(), &bridge_acc_id, &bob, 100u32.into()).unwrap();
        let req_hash = crate::LoadToIncomingRequestHash::<Runtime>::get(net_id, tx_hash);
        assert_ok!(
            EthBridge::finalize_incoming_request(
                RuntimeOrigin::signed(bridge_acc_id.clone()),
                req_hash,
                net_id,
            ),
            PostDispatchInfo {
                pays_fee: Pays::Yes.into(),
                actual_weight: None
            }
        );
        assert_last_event::<Runtime>(crate::Event::CancellationFailed(req_hash).into());
        assert!(matches!(
            crate::RequestStatuses::<Runtime>::get(net_id, req_hash).unwrap(),
            RequestStatus::Broken(_, _)
        ));
        assert_eq!(
            Assets::total_balance(&XOR.into(), &alice).unwrap(),
            100000u32.into()
        );
    });
}

#[test]
fn should_fail_incoming_transfer() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        let net_id = ETH_NETWORK_ID;
        let bridge_acc_id = state.networks[&net_id].config.bridge_account_id.clone();
        let alice = get_account_id_from_seed::<sr25519::Public>("Alice");
        Assets::mint_to(&XOR.into(), &alice, &alice, 100000u32.into()).unwrap();
        let tx_hash = request_incoming(
            alice.clone(),
            H256::from_slice(&[1u8; 32]),
            IncomingTransactionRequestKind::Transfer.into(),
            net_id,
        )
        .unwrap();
        let incoming_transfer = IncomingRequest::Transfer(crate::IncomingTransfer {
            from: EthAddress::from([1; 20]),
            to: alice.clone(),
            asset_id: XOR.into(),
            asset_kind: AssetKind::Thischain,
            amount: 100u32.into(),
            author: alice.clone(),
            tx_hash,
            at_height: 1,
            timepoint: Default::default(),
            network_id: ETH_NETWORK_ID,
            should_take_fee: false,
        });
        assert_ok!(EthBridge::register_incoming_request(
            RuntimeOrigin::signed(bridge_acc_id.clone()),
            incoming_transfer.clone(),
        ));
        let req_hash = crate::LoadToIncomingRequestHash::<Runtime>::get(net_id, tx_hash);
        assert!(crate::RequestsQueue::<Runtime>::get(net_id).contains(&req_hash));
        assert_eq!(
            *crate::Requests::get(net_id, &req_hash)
                .unwrap()
                .as_incoming()
                .unwrap()
                .0,
            incoming_transfer
        );
        assert_eq!(
            Assets::total_balance(&XOR.into(), &alice).unwrap(),
            100000u32.into()
        );
        assert_ok!(EthBridge::abort_request(
            RuntimeOrigin::signed(bridge_acc_id),
            req_hash,
            Error::Other.into(),
            net_id,
        ));
        assert!(matches!(
            crate::RequestStatuses::<Runtime>::get(net_id, &req_hash).unwrap(),
            RequestStatus::Failed(_)
        ));
        assert!(!crate::RequestsQueue::<Runtime>::get(net_id).contains(&req_hash));
        assert_eq!(
            Assets::total_balance(&XOR.into(), &alice).unwrap(),
            100000u32.into()
        );
    });
}

#[test]
fn should_take_fee_in_incoming_transfer() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        let net_id = ETH_NETWORK_ID;
        let alice = get_account_id_from_seed::<sr25519::Public>("Alice");
        let tx_hash = request_incoming(
            alice.clone(),
            H256::from_slice(&[1u8; 32]),
            IncomingTransactionRequestKind::Transfer.into(),
            net_id,
        )
        .unwrap();
        let incoming_transfer = IncomingRequest::Transfer(crate::IncomingTransfer {
            from: EthAddress::from([1; 20]),
            to: alice.clone(),
            asset_id: PredefinedAssetId::XOR.into(),
            asset_kind: AssetKind::SidechainOwned,
            amount: balance!(100),
            author: alice.clone(),
            tx_hash,
            at_height: 1,
            timepoint: Default::default(),
            network_id: ETH_NETWORK_ID,
            should_take_fee: true,
        });
        assert_eq!(
            assets::Pallet::<Runtime>::total_balance(&PredefinedAssetId::XOR.into(), &alice)
                .unwrap(),
            0
        );
        assert_incoming_request_done(&state, incoming_transfer.clone()).unwrap();
        let fee_amount = crate::IncomingTransfer::<Runtime>::fee_amount();
        assert_eq!(
            assets::Pallet::<Runtime>::total_balance(&PredefinedAssetId::XOR.into(), &alice)
                .unwrap(),
            balance!(100) - fee_amount
        );
    });
}

#[test]
fn should_fail_take_fee_in_incoming_transfer() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        let net_id = ETH_NETWORK_ID;
        let alice = get_account_id_from_seed::<sr25519::Public>("Alice");
        let tx_hash = request_incoming(
            alice.clone(),
            H256::from_slice(&[1u8; 32]),
            IncomingTransactionRequestKind::Transfer.into(),
            net_id,
        )
        .unwrap();
        let incoming_transfer = IncomingRequest::Transfer(crate::IncomingTransfer {
            from: EthAddress::from([1; 20]),
            to: alice.clone(),
            asset_id: PredefinedAssetId::XOR.into(),
            asset_kind: AssetKind::SidechainOwned,
            amount: 100u32.into(),
            author: alice.clone(),
            tx_hash,
            at_height: 1,
            timepoint: Default::default(),
            network_id: ETH_NETWORK_ID,
            should_take_fee: true,
        });
        assert_incoming_request_registration_failed(
            &state,
            incoming_transfer.clone(),
            Error::UnableToPayFees,
        )
        .unwrap();
    });
}

#[test]
fn should_fail_registering_incoming_request_if_preparation_failed() {
    let net_id = ETH_NETWORK_ID;
    let mut builder = ExtBuilder::default();
    builder.add_currency(net_id, AssetConfig::Thischain { id: PSWAP.into() });
    let (mut ext, state) = builder.build();

    ext.execute_with(|| {
        let alice = get_account_id_from_seed::<sr25519::Public>("Alice");
        let tx_hash = request_incoming(
            alice.clone(),
            H256::from_slice(&[1u8; 32]),
            IncomingTransactionRequestKind::Transfer.into(),
            net_id,
        )
        .unwrap();
        let incoming_transfer = IncomingRequest::Transfer(crate::IncomingTransfer {
            from: EthAddress::from([1; 20]),
            to: alice.clone(),
            asset_id: PSWAP.into(),
            asset_kind: AssetKind::Thischain,
            amount: 100u32.into(),
            author: alice.clone(),
            tx_hash,
            at_height: 1,
            timepoint: Default::default(),
            network_id: net_id,
            should_take_fee: false,
        });
        let bridge_acc_id = state.networks[&net_id].config.bridge_account_id.clone();
        assert_ok!(
            EthBridge::register_incoming_request(
                RuntimeOrigin::signed(bridge_acc_id.clone()),
                incoming_transfer.clone(),
            ),
            PostDispatchInfo {
                pays_fee: Pays::Yes.into(),
                actual_weight: None
            }
        );
        let expected_hash = OffchainRequest::incoming(incoming_transfer.clone()).hash();
        let req_hash = crate::LoadToIncomingRequestHash::<Runtime>::get(net_id, tx_hash);
        let event = super::last_event().expect("event expected");
        match event {
            RuntimeEvent::EthBridge(crate::Event::RegisterRequestFailed(hash, dispatch_error)) => {
                assert_eq!(hash, expected_hash);
                let expected_error: DispatchError = tokens::Error::<Runtime>::BalanceTooLow.into();
                match (dispatch_error, expected_error) {
                    (DispatchError::Module(actual), DispatchError::Module(expected)) => {
                        assert_eq!(actual.index, expected.index);
                        assert_eq!(actual.error, expected.error);
                    }
                    other => panic!("unexpected error tuple: {:?}", other),
                }
            }
            other => panic!("unexpected event: {:?}", other),
        }
        assert!(!crate::RequestsQueue::<Runtime>::get(net_id).contains(&tx_hash));
        assert_eq!(req_hash, expected_hash);
        assert_eq!(
            crate::RequestStatuses::<Runtime>::get(net_id, tx_hash),
            crate::RequestStatuses::<Runtime>::get(net_id, expected_hash)
        );
        assert!(!crate::RequestsQueue::<Runtime>::get(net_id).contains(&req_hash));
        assert!(crate::Requests::<Runtime>::get(net_id, &req_hash).is_none());
        assert!(matches!(
            crate::RequestStatuses::<Runtime>::get(net_id, &expected_hash).unwrap(),
            RequestStatus::Failed(_)
        ));
    });
}

#[test]
fn incoming_queue_respects_limit() {
    let (mut ext, _state) = ExtBuilder::default().build();

    ext.execute_with(|| {
        let net_id = ETH_NETWORK_ID;
        let max = MaxRequestsPerQueueConst::get() as usize;
        crate::RequestsQueue::<Runtime>::mutate(net_id, |queue| {
            queue.clear();
            for i in 0..(max - 1) {
                queue.push(H256::from_low_u64_be(i as u64 + 1));
            }
        });

        let alice = get_account_id_from_seed::<sr25519::Public>("Alice");
        let sidechain_tx = H256::from_low_u64_be(42);
        // Internal authenticated work retains the full queue capacity.
        assert_ok!(EthBridge::add_request(&OffchainRequest::LoadIncoming(
            LoadIncomingRequest::Transaction(LoadIncomingTransactionRequest::new(
                alice.clone(),
                sidechain_tx,
                bridge_multisig::Pallet::<Runtime>::sidechain_timepoint(1, 0),
                IncomingTransactionRequestKind::Transfer,
                net_id,
            ))
        )));

        assert_eq!(crate::RequestsQueue::<Runtime>::get(net_id).len(), max);

        assert_noop!(
            EthBridge::request_from_sidechain(
                RuntimeOrigin::signed(alice.clone()),
                H256::from_low_u64_be(43),
                IncomingTransactionRequestKind::Transfer.into(),
                net_id
            ),
            Error::RequestsQueueFull
        );
    });
}

#[test]
fn request_from_sidechain_enforces_queue_limit() {
    let (mut ext, _state) = ExtBuilder::default().build();

    ext.execute_with(|| {
        let net_id = ETH_NETWORK_ID;
        let alice = get_account_id_from_seed::<sr25519::Public>("Alice");
        let max = (MaxRequestsPerQueueConst::get() / 4) as u64;

        for i in 0..max {
            assert_ok!(EthBridge::request_from_sidechain(
                RuntimeOrigin::signed(alice.clone()),
                H256::from_low_u64_be(1000 + i),
                IncomingTransactionRequestKind::Transfer.into(),
                net_id
            ));
        }

        assert_noop!(
            EthBridge::request_from_sidechain(
                RuntimeOrigin::signed(alice.clone()),
                H256::from_low_u64_be(1000 + max),
                IncomingTransactionRequestKind::Transfer.into(),
                net_id
            ),
            Error::RequestsQueueFull
        );
        // Authenticated protocol imports still progress after arbitrary public
        // load hints exhaust their admission budget.
        let load = LoadIncomingTransactionRequest::new(
            alice.clone(),
            H256::repeat_byte(0xb9),
            bridge_multisig::Pallet::<Runtime>::sidechain_timepoint(5, 0),
            IncomingTransactionRequestKind::Transfer,
            net_id,
        );
        let incoming = IncomingRequest::try_from_contract_event(
            ContractEvent::Deposit(DepositEvent::new(
                alice,
                U256::one(),
                crate::RegisteredSidechainToken::<Runtime>::get(net_id, AssetId32::from(XOR))
                    .unwrap(),
                H256::zero(),
            )),
            load.clone(),
            5,
        )
        .unwrap();
        let incoming_hash = OffchainRequest::incoming(incoming.clone()).hash();
        assert_ok!(EthBridge::import_incoming_request(
            RuntimeOrigin::signed(crate::BridgeAccount::<Runtime>::get(net_id).unwrap()),
            LoadIncomingRequest::Transaction(load),
            Ok(incoming)
        ));
        assert_eq!(
            crate::RequestStatuses::<Runtime>::get(net_id, incoming_hash),
            Some(RequestStatus::Done)
        );
        assert_eq!(
            crate::RequestsQueue::<Runtime>::get(net_id).len(),
            max as usize
        );
    });
}

#[test]
fn request_from_sidechain_retains_only_the_latest_account_requests() {
    let (mut ext, _state) = ExtBuilder::default().build();

    ext.execute_with(|| {
        let net_id = ETH_NETWORK_ID;
        let alice = get_account_id_from_seed::<sr25519::Public>("Alice");
        let max = <Runtime as crate::Config>::MaxRequestsPerAccount::get() as usize;
        let existing = (0..(max + 3))
            .map(|index| (net_id, H256::from_low_u64_be(index as u64 + 1)))
            .collect::<Vec<_>>();
        crate::AccountRequests::<Runtime>::insert(&alice, &existing);

        let sidechain_tx_hash = H256::from_low_u64_be(10_000);
        assert_ok!(EthBridge::request_from_sidechain(
            RuntimeOrigin::signed(alice.clone()),
            sidechain_tx_hash,
            IncomingTransactionRequestKind::Transfer.into(),
            net_id,
        ));

        let account_requests = crate::AccountRequests::<Runtime>::get(&alice);
        let request_hash = *crate::RequestsQueue::<Runtime>::get(net_id)
            .last()
            .expect("the load request was queued");
        let mut expected = existing[4..].to_vec();
        expected.push((net_id, request_hash));
        assert_eq!(account_requests.len(), max);
        assert_eq!(account_requests, expected);
    });
}

#[test]
fn should_import_incoming_request() {
    let (mut ext, state) = ExtBuilder::default().build();

    ext.execute_with(|| {
        let net_id = ETH_NETWORK_ID;
        let alice = get_account_id_from_seed::<sr25519::Public>("Alice");
        let load_incoming_transaction_request = LoadIncomingTransactionRequest::new(
            alice.clone(),
            H256([1; 32]),
            Default::default(),
            IncomingTransactionRequestKind::Transfer,
            net_id,
        );
        let incoming_transfer_result = IncomingRequest::try_from_contract_event(
            ContractEvent::Deposit(DepositEvent::new(
                alice.clone(),
                U256::one(),
                crate::RegisteredSidechainToken::<Runtime>::get(net_id, AssetId32::from(XOR))
                    .unwrap(),
                H256::zero(),
            )),
            load_incoming_transaction_request.clone(),
            1,
        )
        .map_err(|e| e.into());
        assert!(incoming_transfer_result.is_ok());
        let bridge_account_id = &state.networks[&net_id].config.bridge_account_id;
        assert_ok!(EthBridge::import_incoming_request(
            RuntimeOrigin::signed(bridge_account_id.clone()),
            LoadIncomingRequest::Transaction(load_incoming_transaction_request),
            incoming_transfer_result
        ));
    });
}

#[test]
fn should_abort_load_request_when_imported_incoming_registration_fails() {
    let (mut ext, state) = ExtBuilder::default().build();

    ext.execute_with(|| {
        let net_id = ETH_NETWORK_ID;
        let alice = get_account_id_from_seed::<sr25519::Public>("Alice");
        let sidechain_tx_hash = H256([7; 32]);
        let load_incoming_transaction_request = LoadIncomingTransactionRequest::new(
            alice.clone(),
            sidechain_tx_hash,
            Default::default(),
            IncomingTransactionRequestKind::Transfer,
            net_id,
        );
        let load_incoming_request =
            LoadIncomingRequest::Transaction(load_incoming_transaction_request.clone());
        let load_hash = OffchainRequest::LoadIncoming(load_incoming_request.clone()).hash();

        let incoming_request = IncomingRequest::try_from_contract_event(
            ContractEvent::Deposit(DepositEvent::new(
                alice.clone(),
                U256::one(),
                crate::RegisteredSidechainToken::<Runtime>::get(net_id, AssetId32::from(XOR))
                    .unwrap(),
                H256::zero(),
            )),
            load_incoming_transaction_request,
            1,
        )
        .expect("incoming request should decode");
        let incoming_hash = OffchainRequest::incoming(incoming_request.clone()).hash();

        let bridge_account_id = &state.networks[&net_id].config.bridge_account_id;
        assert_ok!(EthBridge::import_incoming_request(
            RuntimeOrigin::signed(bridge_account_id.clone()),
            load_incoming_request,
            Ok(incoming_request),
        ));

        assert_eq!(
            crate::RequestStatuses::<Runtime>::get(net_id, load_hash),
            Some(RequestStatus::Done)
        );
        assert_eq!(
            crate::RequestStatuses::<Runtime>::get(net_id, incoming_hash),
            Some(RequestStatus::Done)
        );
        assert!(!crate::RequestsQueue::<Runtime>::get(net_id).contains(&load_hash));
        assert!(crate::Requests::<Runtime>::get(net_id, incoming_hash).is_some());
        assert_ne!(
            crate::LoadToIncomingRequestHash::<Runtime>::get(net_id, load_hash),
            H256::zero()
        );
    });
}

#[test]
fn should_abort_load_request_when_imported_incoming_network_mismatches() {
    let (mut ext, state) = ExtBuilder::default().build();

    ext.execute_with(|| {
        let net_id = ETH_NETWORK_ID;
        let alice = get_account_id_from_seed::<sr25519::Public>("Alice");
        let sidechain_tx_hash = H256([8; 32]);
        let load_incoming_transaction_request = LoadIncomingTransactionRequest::new(
            alice.clone(),
            sidechain_tx_hash,
            Default::default(),
            IncomingTransactionRequestKind::Transfer,
            net_id,
        );
        let load_incoming_request =
            LoadIncomingRequest::Transaction(load_incoming_transaction_request.clone());
        let load_hash = OffchainRequest::LoadIncoming(load_incoming_request.clone()).hash();

        let incoming_request = IncomingRequest::Transfer(crate::IncomingTransfer {
            from: EthAddress::from([2; 20]),
            to: alice.clone(),
            asset_id: XOR.into(),
            asset_kind: AssetKind::Thischain,
            amount: 1u32.into(),
            author: alice,
            tx_hash: sidechain_tx_hash,
            at_height: 1,
            timepoint: Default::default(),
            network_id: net_id + 1,
            should_take_fee: false,
        });
        let incoming_hash = OffchainRequest::incoming(incoming_request.clone()).hash();

        let bridge_account_id = &state.networks[&net_id].config.bridge_account_id;
        assert_ok!(EthBridge::import_incoming_request(
            RuntimeOrigin::signed(bridge_account_id.clone()),
            load_incoming_request,
            Ok(incoming_request),
        ));

        let expected_error: DispatchError = Error::UnknownNetwork.into();
        assert_eq!(
            crate::RequestStatuses::<Runtime>::get(net_id, load_hash),
            Some(RequestStatus::Failed(expected_error))
        );
        assert!(!crate::RequestsQueue::<Runtime>::get(net_id).contains(&load_hash));
        assert!(crate::RequestStatuses::<Runtime>::get(net_id, incoming_hash).is_none());
        assert_eq!(
            crate::LoadToIncomingRequestHash::<Runtime>::get(net_id, load_hash),
            H256::zero()
        );
    });
}

#[test]
fn should_abort_load_request_when_imported_incoming_hash_mismatches() {
    let (mut ext, state) = ExtBuilder::default().build();

    ext.execute_with(|| {
        let net_id = ETH_NETWORK_ID;
        let alice = get_account_id_from_seed::<sr25519::Public>("Alice");
        let load_hash = H256([9; 32]);
        let incoming_hash = H256([10; 32]);
        let load_incoming_request =
            LoadIncomingRequest::Transaction(LoadIncomingTransactionRequest::new(
                alice.clone(),
                load_hash,
                Default::default(),
                IncomingTransactionRequestKind::Transfer,
                net_id,
            ));
        let incoming_request = IncomingRequest::try_from_contract_event(
            ContractEvent::Deposit(DepositEvent::new(
                alice.clone(),
                U256::one(),
                crate::RegisteredSidechainToken::<Runtime>::get(net_id, AssetId32::from(XOR))
                    .unwrap(),
                H256::zero(),
            )),
            LoadIncomingTransactionRequest::new(
                alice.clone(),
                incoming_hash,
                Default::default(),
                IncomingTransactionRequestKind::Transfer,
                net_id,
            ),
            1,
        )
        .expect("incoming request should decode");
        let incoming_request_hash = OffchainRequest::incoming(incoming_request.clone()).hash();

        let bridge_account_id = &state.networks[&net_id].config.bridge_account_id;
        assert_ok!(EthBridge::import_incoming_request(
            RuntimeOrigin::signed(bridge_account_id.clone()),
            load_incoming_request,
            Ok(incoming_request),
        ));

        let expected_error: DispatchError = Error::IncomingRequestHashMismatch.into();
        assert_eq!(
            crate::RequestStatuses::<Runtime>::get(net_id, load_hash),
            Some(RequestStatus::Failed(expected_error))
        );
        assert!(!crate::RequestsQueue::<Runtime>::get(net_id).contains(&load_hash));
        assert!(crate::RequestStatuses::<Runtime>::get(net_id, incoming_request_hash).is_none());
        assert!(!crate::LoadToIncomingRequestHash::<Runtime>::contains_key(
            net_id, load_hash
        ));
        assert!(!crate::LoadToIncomingRequestHash::<Runtime>::contains_key(
            net_id,
            incoming_hash
        ));
        assert_eq!(Assets::total_balance(&XOR.into(), &alice).unwrap(), 0);
        assert_last_event::<Runtime>(crate::Event::RequestAborted(load_hash).into());
    });
}

#[test]
fn should_not_import_incoming_request_twice() {
    let (mut ext, state) = ExtBuilder::default().build();

    ext.execute_with(|| {
        let net_id = ETH_NETWORK_ID;
        let alice = get_account_id_from_seed::<sr25519::Public>("Alice");
        let hash = H256([1; 32]);
        let load_incoming_transaction_request = LoadIncomingTransactionRequest::new(
            alice.clone(),
            hash,
            Default::default(),
            IncomingTransactionRequestKind::Transfer,
            net_id,
        );
        let incoming_transfer_result = IncomingRequest::try_from_contract_event(
            ContractEvent::Deposit(DepositEvent::new(
                alice.clone(),
                U256::one(),
                crate::RegisteredSidechainToken::<Runtime>::get(net_id, AssetId32::from(XOR))
                    .unwrap(),
                H256::zero(),
            )),
            load_incoming_transaction_request.clone(),
            1,
        )
        .map_err(|e| e.into());
        assert!(incoming_transfer_result.is_ok());
        let bridge_account_id = &state.networks[&net_id].config.bridge_account_id;
        assert_ok!(EthBridge::import_incoming_request(
            RuntimeOrigin::signed(bridge_account_id.clone()),
            LoadIncomingRequest::Transaction(load_incoming_transaction_request),
            incoming_transfer_result
        ));
        assert_noop!(
            EthBridge::request_from_sidechain(
                RuntimeOrigin::signed(alice),
                hash,
                IncomingRequestKind::Transaction(IncomingTransactionRequestKind::Transfer),
                net_id
            ),
            Error::DuplicatedRequest
        );
    });
}

#[test]
fn should_reject_manual_transfer_xor_request_kind() {
    let (mut ext, _state) = ExtBuilder::default().build();

    ext.execute_with(|| {
        let net_id = ETH_NETWORK_ID;
        let alice = get_account_id_from_seed::<sr25519::Public>("Alice");
        let hash = H256([9; 32]);
        let queue = crate::RequestsQueue::<Runtime>::get(net_id);

        assert_noop!(
            EthBridge::request_from_sidechain(
                RuntimeOrigin::signed(alice),
                hash,
                IncomingRequestKind::Transaction(IncomingTransactionRequestKind::TransferXOR),
                net_id
            ),
            Error::Unavailable
        );
        assert_eq!(crate::RequestsQueue::<Runtime>::get(net_id), queue);
    });
}

#[test]
fn ocw_should_handle_incoming_request() {
    let mut builder = ExtBuilder::new();
    builder.add_network(
        vec![AssetConfig::Sidechain {
            id: XOR.into(),
            sidechain_id: sp_core::H160::from_str("41fd72257597aa14c7231a7b1aaa29fce868f677")
                .unwrap(),
            owned: true,
            precision: DEFAULT_BALANCE_PRECISION,
        }],
        Some(vec![(XOR.into(), common::balance!(350000))]),
        Some(1),
        Default::default(),
    );
    let (mut ext, mut state) = builder.build();
    ext.execute_with(|| {
        let net_id = ETH_NETWORK_ID;
        let alice = get_account_id_from_seed::<sr25519::Public>("Alice");
        let tx_hash = H256([1; 32]);
        assert_ok!(EthBridge::request_from_sidechain(
            RuntimeOrigin::signed(alice.clone()),
            tx_hash,
            IncomingRequestKind::Transaction(IncomingTransactionRequestKind::Transfer),
            net_id
        ));
        let mut log = Log::default();
        log.topics = vec![types::H256(hex!(
            "85c0fa492ded927d3acca961da52b0dda1debb06d8c27fe189315f06bb6e26c8"
        ))];
        let data = ethabi::encode(&[
            ethabi::Token::FixedBytes(alice.encode()),
            ethabi::Token::Uint(types::U256::from(100)),
            ethabi::Token::Address(types::EthAddress::from(
                crate::RegisteredSidechainToken::<Runtime>::get(net_id, XOR)
                    .unwrap()
                    .0,
            )),
            ethabi::Token::FixedBytes(XOR.code.to_vec()),
        ]);
        log.data = data.into();
        log.removed = Some(false);
        log.block_number = Some(0u64.into());
        log.block_hash = Some(types::H256::repeat_byte(1));
        log.transaction_hash = Some(types::H256(tx_hash.0));
        log.transaction_index = Some(0.into());
        let receipt = TransactionReceipt {
            transaction_hash: types::H256(tx_hash.0),
            block_hash: log.block_hash,
            block_number: log.block_number,
            to: Some(types::H160(
                crate::BridgeContractAddress::<Runtime>::get(net_id).0,
            )),
            logs: vec![log],
            status: Some(1u64.into()),
            ..Default::default()
        };
        state.push_response(receipt.clone());
        state.run_next_offchain_and_dispatch_txs();
        assert_eq!(
            crate::RequestStatuses::<Runtime>::get(net_id, tx_hash).unwrap(),
            RequestStatus::Done
        );
        let hash = crate::LoadToIncomingRequestHash::<Runtime>::get(net_id, &tx_hash);
        assert_eq!(
            crate::RequestStatuses::<Runtime>::get(net_id, hash).unwrap(),
            RequestStatus::Pending
        );
        state.push_response(receipt);
        state.run_next_offchain_and_dispatch_txs();
        // assert_eq!(
        //     crate::RequestStatuses::<Runtime>::get(net_id, hash).unwrap(),
        //     RequestStatus::Done
        // );
    });
}

#[test]
fn ocw_should_not_register_pending_incoming_request() {
    let mut builder = ExtBuilder::new();
    builder.add_network(
        vec![AssetConfig::Sidechain {
            id: XOR.into(),
            sidechain_id: sp_core::H160::from_str("41fd72257597aa14c7231a7b1aaa29fce868f677")
                .unwrap(),
            owned: true,
            precision: DEFAULT_BALANCE_PRECISION,
        }],
        Some(vec![(XOR.into(), common::balance!(350000))]),
        Some(1),
        Default::default(),
    );
    let (mut ext, mut state) = builder.build();
    ext.execute_with(|| {
        let net_id = ETH_NETWORK_ID;
        let alice = get_account_id_from_seed::<sr25519::Public>("Alice");
        let tx_hash = H256([1; 32]);
        assert_ok!(EthBridge::request_from_sidechain(
            RuntimeOrigin::signed(alice.clone()),
            tx_hash,
            IncomingRequestKind::Transaction(IncomingTransactionRequestKind::Transfer),
            net_id
        ));
        let mut log = Log::default();
        log.topics = vec![types::H256(hex!(
            "85c0fa492ded927d3acca961da52b0dda1debb06d8c27fe189315f06bb6e26c8"
        ))];
        let data = ethabi::encode(&[
            ethabi::Token::FixedBytes(alice.encode()),
            ethabi::Token::Uint(types::U256::from(100)),
            ethabi::Token::Address(types::EthAddress::from(
                crate::RegisteredSidechainToken::<Runtime>::get(net_id, XOR)
                    .unwrap()
                    .0,
            )),
            ethabi::Token::FixedBytes(XOR.code.to_vec()),
        ]);
        log.data = data.into();
        log.removed = Some(false);
        let block_number = CONFIRMATION_INTERVAL.into();
        log.block_number = Some(block_number);
        log.block_hash = Some(types::H256::repeat_byte(1));
        log.transaction_hash = Some(types::H256(tx_hash.0));
        log.transaction_index = Some(0.into());
        let receipt = TransactionReceipt {
            transaction_hash: types::H256(tx_hash.0),
            block_hash: log.block_hash,
            block_number: Some(block_number),
            to: Some(types::H160(
                crate::BridgeContractAddress::<Runtime>::get(net_id).0,
            )),
            logs: vec![log],
            status: Some(1u64.into()),
            ..Default::default()
        };
        state.push_response(receipt.clone());
        state.run_next_offchain_and_dispatch_txs();
        assert_eq!(
            crate::RequestStatuses::<Runtime>::get(net_id, tx_hash).unwrap(),
            RequestStatus::Done
        );
        state.push_response(receipt.clone());
        state.run_next_offchain_and_dispatch_txs();
        let hash = crate::LoadToIncomingRequestHash::<Runtime>::get(net_id, &tx_hash);
        assert_eq!(
            crate::RequestStatuses::<Runtime>::get(net_id, hash).unwrap(),
            RequestStatus::Pending
        );
    });
}

#[test]
fn ocw_should_import_incoming_request() {
    let mut builder = ExtBuilder::new();
    builder.add_network(
        vec![AssetConfig::Sidechain {
            id: XOR.into(),
            sidechain_id: sp_core::H160::from_str("41fd72257597aa14c7231a7b1aaa29fce868f677")
                .unwrap(),
            owned: true,
            precision: DEFAULT_BALANCE_PRECISION,
        }],
        Some(vec![(XOR.into(), common::balance!(350000))]),
        Some(1),
        Default::default(),
    );
    let (mut ext, mut state) = builder.build();
    ext.execute_with(|| {
        let net_id = ETH_NETWORK_ID;
        let alice = get_account_id_from_seed::<sr25519::Public>("Alice");
        let mut log = Log::default();
        log.topics = vec![types::H256(hex!(
            "85c0fa492ded927d3acca961da52b0dda1debb06d8c27fe189315f06bb6e26c8"
        ))];
        let data = ethabi::encode(&[
            ethabi::Token::FixedBytes(alice.encode()),
            ethabi::Token::Uint(types::U256::from(100)),
            ethabi::Token::Address(types::EthAddress::from(
                crate::RegisteredSidechainToken::<Runtime>::get(net_id, XOR)
                    .unwrap()
                    .0,
            )),
            ethabi::Token::FixedBytes(XOR.code.to_vec()),
        ]);
        let tx_hash = H256([1; 32]);
        log.data = data.into();
        log.removed = Some(false);
        log.transaction_hash = Some(types::H256(tx_hash.0));
        log.block_number = Some(0u64.into());
        log.transaction_index = Some(0u64.into());
        state.run_next_offchain_with_params(
            0,
            frame_system::Pallet::<Runtime>::block_number() + 1,
            true,
        );
        log.block_hash = Some(types::H256::repeat_byte(1));
        log.log_index = Some(0.into());
        state.push_response([log.clone()]);
        state.push_response(crate::tests::mock::receipt_for_log(&log));
        // "Wait" `CONFIRMATION_INTERVAL` blocks on sidechain.
        state.run_next_offchain_with_params(
            CONFIRMATION_INTERVAL,
            frame_system::Pallet::<Runtime>::block_number() + 1,
            true,
        );
        assert_eq!(
            crate::RequestStatuses::<Runtime>::get(net_id, tx_hash).unwrap(),
            RequestStatus::Done
        );
        let hash = crate::LoadToIncomingRequestHash::<Runtime>::get(net_id, &tx_hash);
        assert_eq!(
            crate::RequestStatuses::<Runtime>::get(net_id, hash).unwrap(),
            RequestStatus::Done
        );
    });
}

#[test]
fn ocw_should_import_incoming_request_raw_response() {
    let mut builder = ExtBuilder::new();
    builder.add_network(
        vec![AssetConfig::Sidechain {
            id: VAL.into(),
            sidechain_id: sp_core::H160::from_str("0x725c6b8cd3621eba4e0ccc40d532e7025b925a65")
                .unwrap(),
            owned: true,
            precision: DEFAULT_BALANCE_PRECISION,
        }],
        Some(vec![(VAL.into(), common::balance!(350000))]),
        Some(1),
        hex!("077c2ec37d28709ce01ae740209bfbe185bd1eaa").into(),
    );
    let (mut ext, mut state) = builder.build();
    ext.execute_with(|| {
        let net_id = ETH_NETWORK_ID;
        let block_num = 0x808b3b;
        state.run_next_offchain_with_params(block_num, frame_system::Pallet::<Runtime>::block_number() + 1,true);
        let raw_response = r#"{
"jsonrpc": "2.0",
  "id": 0,
  "result": [
    {
      "address": "0x077c2ec37d28709ce01ae740209bfbe185bd1eaa",
      "topics": [
        "0x85c0fa492ded927d3acca961da52b0dda1debb06d8c27fe189315f06bb6e26c8"
      ],
      "data": "0x3ec517d6e13491e575b6ab58bfb3c110a7782b4eb065d280a0d1725c4a850f440000000000000000000000000000000000000000000000000de0b6b3a7640000000000000000000000000000725c6b8cd3621eba4e0ccc40d532e7025b925a650000000000000000000000000000000000000000000000000000000000000000",
      "blockNumber": "0x808b3b",
      "transactionHash": "0xfb5ad3cc57f66d9903e70d23fb878634d7119bcff17d25944d21466500ce7238",
      "transactionIndex": "0x5",
      "blockHash": "0x3869ca9d4ad1871291ec2d736ad647e1a5dd2af8d5bf370fa32ec1c54b0502e5",
      "logIndex": "0x3",
      "removed": false
    }
  ]
}"#;
        state.push_response_raw(raw_response.as_bytes().to_owned());
        let response: serde_json::Value = serde_json::from_str(raw_response).unwrap();
        let log: Log = serde_json::from_value(response["result"][0].clone()).unwrap();
        state.push_response(crate::tests::mock::receipt_for_log(&log));
        // "Wait" `CONFIRMATION_INTERVAL` blocks on sidechain.
        state.run_next_offchain_with_params(
            block_num + CONFIRMATION_INTERVAL,
            frame_system::Pallet::<Runtime>::block_number() + 1,true,
        );
        let tx_hash = H256(hex!("fb5ad3cc57f66d9903e70d23fb878634d7119bcff17d25944d21466500ce7238"));
        assert_eq!(
            crate::RequestStatuses::<Runtime>::get(net_id, tx_hash).unwrap(),
            RequestStatus::Done
        );
        let hash = crate::LoadToIncomingRequestHash::<Runtime>::get(net_id, &tx_hash);
        assert_eq!(
            crate::RequestStatuses::<Runtime>::get(net_id, hash).unwrap(),
            RequestStatus::Done
        );
    });
}

#[test]
fn ocw_should_not_import_pending_incoming_request() {
    let mut builder = ExtBuilder::new();
    builder.add_network(
        vec![AssetConfig::Sidechain {
            id: XOR.into(),
            sidechain_id: sp_core::H160::from_str("41fd72257597aa14c7231a7b1aaa29fce868f677")
                .unwrap(),
            owned: true,
            precision: DEFAULT_BALANCE_PRECISION,
        }],
        Some(vec![(XOR.into(), common::balance!(350000))]),
        Some(2),
        Default::default(),
    );
    let (mut ext, mut state) = builder.build();
    ext.execute_with(|| {
        let net_id = ETH_NETWORK_ID;
        let alice = get_account_id_from_seed::<sr25519::Public>("Alice");
        let mut log = Log::default();
        log.topics = vec![types::H256(hex!(
            "85c0fa492ded927d3acca961da52b0dda1debb06d8c27fe189315f06bb6e26c8"
        ))];
        let data = ethabi::encode(&[
            ethabi::Token::FixedBytes(alice.encode()),
            ethabi::Token::Uint(types::U256::from(100)),
            ethabi::Token::Address(types::EthAddress::from(
                crate::RegisteredSidechainToken::<Runtime>::get(net_id, XOR)
                    .unwrap()
                    .0,
            )),
            ethabi::Token::FixedBytes(XOR.code.to_vec()),
        ]);
        let tx_hash = H256([1; 32]);
        log.data = data.into();
        log.removed = Some(false);
        log.transaction_hash = Some(types::H256(tx_hash.0));
        log.block_number = Some(0u64.into());
        state.run_next_offchain_with_params(
            0,
            frame_system::Pallet::<Runtime>::block_number() + 1,
            true,
        );
        state.push_response([log]);
        // "Wait" `CONFIRMATION_INTERVAL` blocks on sidechain.
        state.run_next_offchain_with_params(
            CONFIRMATION_INTERVAL - 1,
            frame_system::Pallet::<Runtime>::block_number() + 1,
            true,
        );
        assert!(crate::RequestStatuses::<Runtime>::get(net_id, tx_hash).is_none(),);
    });
}

#[test]
fn should_not_register_same_replay_key_for_different_recipient() {
    let net_id = ETH_NETWORK_ID;
    let mut builder = ExtBuilder::default();
    builder.add_currency(
        net_id,
        AssetConfig::Sidechain {
            id: USDT.into(),
            sidechain_id: sp_core::H160::from_slice(&[0x44; 20]),
            owned: false,
            precision: DEFAULT_BALANCE_PRECISION,
        },
    );
    let (mut ext, state) = builder.build();
    ext.execute_with(|| {
        let bridge_acc_id = state.networks[&net_id].config.bridge_account_id.clone();
        let alice = get_account_id_from_seed::<sr25519::Public>("Alice");
        let bob = get_account_id_from_seed::<sr25519::Public>("Bob");
        let tx_hash = H256::from_slice(&[1u8; 32]);
        let incoming_transfer = IncomingRequest::Transfer(crate::IncomingTransfer {
            from: EthAddress::from([1; 20]),
            to: alice.clone(),
            asset_id: USDT.into(),
            asset_kind: AssetKind::Sidechain,
            amount: 100u32.into(),
            author: alice.clone(),
            tx_hash,
            at_height: 1,
            timepoint: Default::default(),
            network_id: net_id,
            should_take_fee: false,
        });
        let replayed_transfer = IncomingRequest::Transfer(crate::IncomingTransfer {
            from: EthAddress::from([1; 20]),
            to: bob.clone(),
            asset_id: USDT.into(),
            asset_kind: AssetKind::Sidechain,
            amount: 100u32.into(),
            author: alice.clone(),
            tx_hash,
            at_height: 1,
            timepoint: Default::default(),
            network_id: net_id,
            should_take_fee: false,
        });
        let incoming_request_hash = OffchainRequest::incoming(incoming_transfer.clone()).hash();
        let replayed_request_hash = OffchainRequest::incoming(replayed_transfer.clone()).hash();
        assert_ne!(incoming_request_hash, replayed_request_hash);
        let issuance_before = Assets::total_issuance(&USDT.into()).unwrap();

        assert_ok!(EthBridge::register_incoming_request(
            RuntimeOrigin::signed(bridge_acc_id.clone()),
            incoming_transfer.clone(),
        ));
        assert_noop!(
            EthBridge::register_incoming_request(
                RuntimeOrigin::signed(bridge_acc_id.clone()),
                replayed_transfer,
            ),
            DispatchErrorWithPostInfo {
                post_info: Pays::Yes.into(),
                error: Error::RequestIsAlreadyRegistered.into()
            }
        );
        let req_hash = crate::LoadToIncomingRequestHash::<Runtime>::get(net_id, tx_hash);
        assert_eq!(req_hash, incoming_request_hash);
        assert!(crate::Requests::<Runtime>::get(net_id, replayed_request_hash).is_none());
        assert!(crate::RequestStatuses::<Runtime>::get(net_id, replayed_request_hash).is_none());
        assert_ok!(EthBridge::finalize_incoming_request(
            RuntimeOrigin::signed(bridge_acc_id.clone()),
            req_hash,
            net_id,
        ));
        assert_eq!(
            Assets::total_balance(&USDT.into(), &alice).unwrap(),
            100u32.into()
        );
        assert_eq!(Assets::total_balance(&USDT.into(), &bob).unwrap(), 0);
        assert_eq!(
            Assets::total_issuance(&USDT.into()).unwrap(),
            issuance_before + Balance::from(100u32)
        );
    });
}

#[test]
fn failed_incoming_registration_consumes_replay_key_and_closes_pending_load() {
    let net_id = ETH_NETWORK_ID;
    let mut builder = ExtBuilder::default();
    builder.add_currency(
        net_id,
        AssetConfig::Sidechain {
            id: USDT.into(),
            sidechain_id: sp_core::H160::from_slice(&[0x45; 20]),
            owned: false,
            precision: DEFAULT_BALANCE_PRECISION,
        },
    );
    let (mut ext, state) = builder.build();
    ext.execute_with(|| {
        let bridge_acc_id = state.networks[&net_id].config.bridge_account_id.clone();
        let alice = get_account_id_from_seed::<sr25519::Public>("Alice");
        let tx_hash = request_incoming(
            alice.clone(),
            H256::from_slice(&[2u8; 32]),
            IncomingTransactionRequestKind::Transfer.into(),
            net_id,
        )
        .unwrap();
        let invalid_transfer = IncomingRequest::Transfer(crate::IncomingTransfer {
            from: EthAddress::from([1; 20]),
            to: alice.clone(),
            asset_id: USDT.into(),
            asset_kind: AssetKind::Sidechain,
            amount: 100u32.into(),
            author: alice.clone(),
            tx_hash,
            at_height: 1,
            timepoint: Default::default(),
            network_id: net_id,
            should_take_fee: true,
        });
        let invalid_request_hash = OffchainRequest::incoming(invalid_transfer.clone()).hash();
        assert_ok!(EthBridge::register_incoming_request(
            RuntimeOrigin::signed(bridge_acc_id.clone()),
            invalid_transfer,
        ));
        assert_eq!(
            crate::RequestStatuses::<Runtime>::get(net_id, invalid_request_hash),
            Some(RequestStatus::Failed(Error::UnableToPayFees.into()))
        );
        assert_eq!(
            crate::LoadToIncomingRequestHash::<Runtime>::get(net_id, tx_hash),
            invalid_request_hash
        );
        assert_eq!(
            crate::RequestStatuses::<Runtime>::get(net_id, tx_hash),
            Some(RequestStatus::Failed(Error::UnableToPayFees.into()))
        );
        assert!(!crate::RequestsQueue::<Runtime>::get(net_id).contains(&tx_hash));

        let corrected_transfer = IncomingRequest::Transfer(crate::IncomingTransfer {
            from: EthAddress::from([1; 20]),
            to: alice.clone(),
            asset_id: USDT.into(),
            asset_kind: AssetKind::Sidechain,
            amount: 100u32.into(),
            author: get_account_id_from_seed::<sr25519::Public>("Bob"),
            tx_hash,
            at_height: 1,
            timepoint: bridge_multisig::Pallet::<Runtime>::sidechain_timepoint(17, 19),
            network_id: net_id,
            should_take_fee: false,
        });
        let corrected_request_hash = OffchainRequest::incoming(corrected_transfer.clone()).hash();
        assert_err!(
            EthBridge::validate_peer_protocol_call(
                &bridge_acc_id,
                &crate::Call::register_incoming_request {
                    incoming_request: corrected_transfer.clone()
                }
            ),
            Error::RequestIsAlreadyRegistered
        );
        assert_err!(
            EthBridge::register_incoming_request(
                RuntimeOrigin::signed(bridge_acc_id),
                corrected_transfer
            ),
            Error::RequestIsAlreadyRegistered
        );
        assert!(!crate::Requests::<Runtime>::contains_key(
            net_id,
            corrected_request_hash
        ));
        assert_eq!(Assets::total_balance(&USDT.into(), &alice).unwrap(), 0);
    });
}

#[test]
fn replay_keys_are_scoped_by_network() {
    let mut builder = ExtBuilder::default();
    let other_net_id =
        builder.add_network(Vec::new(), None, Some(4), sp_core::H160::repeat_byte(1));
    let (mut ext, state) = builder.build();
    ext.execute_with(|| {
        let alice = get_account_id_from_seed::<sr25519::Public>("Alice");
        let tx_hash = H256::from_slice(&[3u8; 32]);

        for net_id in [ETH_NETWORK_ID, other_net_id] {
            let request =
                IncomingRequest::PrepareForMigration(crate::IncomingPrepareForMigration {
                    author: alice.clone(),
                    tx_hash,
                    at_height: 1,
                    timepoint: Default::default(),
                    network_id: net_id,
                });
            let bridge_acc_id = state.networks[&net_id].config.bridge_account_id.clone();
            assert_ok!(EthBridge::register_incoming_request(
                RuntimeOrigin::signed(bridge_acc_id),
                request,
            ));
            assert!(crate::LoadToIncomingRequestHash::<Runtime>::contains_key(
                net_id, tx_hash
            ));
        }
    });
}

/// Same attacker identities as the runtime's `PersistentAccountResolver`. The mock
/// keeps the identity `()` resolver, so these tests pass this one to
/// `finalize_with`; the pallet itself applies the halt and policy-key gates.
struct AttackerRedirect;

impl crate::recovery::IncomingAccountResolver<AccountId> for AttackerRedirect {
    fn resolve(_: &AccountId) -> Result<Option<AccountId>, DispatchError> {
        Ok(None)
    }

    fn redirect_transfer(from: &EthAddress, beneficiary: &AccountId) -> Option<AccountId> {
        (from.as_fixed_bytes() == &common::recovery::ATTACKER_EVM
            || beneficiary == &AccountId::from(common::recovery::ATTACKER_ACCOUNT))
            .then(|| AccountId::from(common::recovery::ATTACKER_MIGRATION_ACCOUNT))
    }
}

fn attacker_redirect_ext() -> (sp_io::TestExternalities, State) {
    let mut builder = ExtBuilder::default();
    builder.add_currency(
        ETH_NETWORK_ID,
        AssetConfig::Sidechain {
            id: USDT.into(),
            sidechain_id: sp_core::H160::from_slice(&[0x44; 20]),
            owned: false,
            precision: DEFAULT_BALANCE_PRECISION,
        },
    );
    builder.build()
}

fn redirect_transfer_request(
    from: EthAddress,
    to: AccountId,
    asset_id: AssetId,
    asset_kind: AssetKind,
    amount: Balance,
    should_take_fee: bool,
) -> crate::IncomingTransfer<Runtime> {
    crate::IncomingTransfer {
        from,
        to,
        asset_id,
        asset_kind,
        amount,
        author: get_account_id_from_seed::<sr25519::Public>("Alice"),
        tx_hash: H256::repeat_byte(0x5a),
        at_height: 1,
        timepoint: Default::default(),
        network_id: ETH_NETWORK_ID,
        should_take_fee,
    }
}

fn migration_account() -> AccountId {
    AccountId::from(common::recovery::ATTACKER_MIGRATION_ACCOUNT)
}

fn attacker_evm() -> EthAddress {
    EthAddress::from(common::recovery::ATTACKER_EVM)
}

#[test]
fn recovery_policy_credits_attacker_sender_deposit_to_migration_account() {
    let (mut ext, state) = attacker_redirect_ext();
    ext.execute_with(|| {
        let alice = get_account_id_from_seed::<sr25519::Public>("Alice");
        let bridge = state.networks[&ETH_NETWORK_ID]
            .config
            .bridge_account_id
            .clone();
        common::recovery::bridge_admission_fixtures::complete([1; 32]);
        // Minted (Sidechain) asset.
        let minted = redirect_transfer_request(
            attacker_evm(),
            alice.clone(),
            USDT.into(),
            AssetKind::Sidechain,
            100u32.into(),
            false,
        );
        let signed = minted.encode();
        let issuance = Assets::total_issuance(&USDT.into()).unwrap();
        assert_ok!(minted.prepare());
        assert_eq!(
            minted.finalize_with::<AttackerRedirect>(),
            Ok(minted.tx_hash)
        );
        assert_eq!(
            Assets::total_balance(&USDT.into(), &migration_account()).unwrap(),
            100u32.into()
        );
        assert_eq!(Assets::total_balance(&USDT.into(), &alice).unwrap(), 0);
        assert_eq!(
            Assets::total_issuance(&USDT.into()).unwrap(),
            issuance + Balance::from(100u32)
        );
        assert_eq!(minted.encode(), signed);
        // Bridge-owned asset with the transfer fee: the same net amount and fee
        // burn as an ordinary delivery, released from the same custody.
        let owned = crate::IncomingTransfer {
            asset_id: XOR.into(),
            asset_kind: AssetKind::SidechainOwned,
            amount: balance!(100),
            tx_hash: H256::repeat_byte(0x5b),
            should_take_fee: true,
            ..minted
        };
        let fee = crate::IncomingTransfer::<Runtime>::fee_amount();
        let custody = Assets::total_balance(&XOR.into(), &bridge).unwrap();
        let alice_xor = Assets::total_balance(&XOR.into(), &alice).unwrap();
        assert_ok!(owned.prepare());
        assert_eq!(owned.finalize_with::<AttackerRedirect>(), Ok(owned.tx_hash));
        assert_eq!(
            Assets::total_balance(&XOR.into(), &migration_account()).unwrap(),
            balance!(100) - fee
        );
        assert_eq!(
            Assets::total_balance(&XOR.into(), &bridge).unwrap(),
            custody - balance!(100)
        );
        assert_eq!(
            Assets::total_balance(&XOR.into(), &alice).unwrap(),
            alice_xor
        );
    });
}

#[test]
fn recovery_policy_redirects_deposit_to_attacker_account() {
    let (mut ext, state) = attacker_redirect_ext();
    ext.execute_with(|| {
        let attacker = AccountId::from(common::recovery::ATTACKER_ACCOUNT);
        let bridge = state.networks[&ETH_NETWORK_ID]
            .config
            .bridge_account_id
            .clone();
        common::recovery::bridge_admission_fixtures::complete([1; 32]);
        let transfer = redirect_transfer_request(
            EthAddress::from([1; 20]),
            attacker.clone(),
            XOR.into(),
            AssetKind::Thischain,
            100u32.into(),
            false,
        );
        let custody = Assets::total_balance(&XOR.into(), &bridge).unwrap();
        assert_ok!(transfer.prepare());
        assert_eq!(
            transfer.finalize_with::<AttackerRedirect>(),
            Ok(transfer.tx_hash)
        );
        assert_eq!(
            Assets::total_balance(&XOR.into(), &migration_account()).unwrap(),
            100u32.into()
        );
        assert_eq!(Assets::total_balance(&XOR.into(), &attacker).unwrap(), 0);
        assert_eq!(
            Assets::total_balance(&XOR.into(), &bridge).unwrap(),
            custody - Balance::from(100u32)
        );
    });
}

#[test]
fn recovery_policy_leaves_ordinary_sender_deposit_unaffected() {
    let (mut ext, _) = attacker_redirect_ext();
    ext.execute_with(|| {
        let alice = get_account_id_from_seed::<sr25519::Public>("Alice");
        common::recovery::bridge_admission_fixtures::complete([1; 32]);
        let transfer = redirect_transfer_request(
            EthAddress::from([1; 20]),
            alice.clone(),
            USDT.into(),
            AssetKind::Sidechain,
            100u32.into(),
            false,
        );
        assert_ok!(transfer.prepare());
        assert_eq!(
            transfer.finalize_with::<AttackerRedirect>(),
            Ok(transfer.tx_hash)
        );
        assert_eq!(
            Assets::total_balance(&USDT.into(), &alice).unwrap(),
            100u32.into()
        );
        assert_eq!(
            Assets::total_balance(&USDT.into(), &migration_account()).unwrap(),
            0
        );
    });
}

#[test]
fn attacker_deposit_is_not_redirected_without_policy_key_or_inside_maintenance() {
    let (mut ext, _) = attacker_redirect_ext();
    ext.execute_with(|| {
        let alice = get_account_id_from_seed::<sr25519::Public>("Alice");
        let attacker = AccountId::from(common::recovery::ATTACKER_ACCOUNT);
        assert!(!sp_io::storage::exists(
            common::recovery::POLICY_STORAGE_KEY
        ));
        for (index, to) in [alice.clone(), attacker.clone()].into_iter().enumerate() {
            let transfer = crate::IncomingTransfer {
                tx_hash: H256::repeat_byte(0x60 + index as u8),
                ..redirect_transfer_request(
                    attacker_evm(),
                    to.clone(),
                    USDT.into(),
                    AssetKind::Sidechain,
                    100u32.into(),
                    false,
                )
            };
            assert_ok!(transfer.prepare());
            assert_eq!(
                transfer.finalize_with::<AttackerRedirect>(),
                Ok(transfer.tx_hash)
            );
            assert_eq!(
                Assets::total_balance(&USDT.into(), &to).unwrap(),
                100u32.into()
            );
        }
        assert_eq!(
            Assets::total_balance(&USDT.into(), &migration_account()).unwrap(),
            0
        );
        // Only authenticated Applying context belongs to maintenance, never a stale halt marker.
        common::recovery::bridge_admission_fixtures::applying(
            [1; 32],
            System::block_number()
                .try_into()
                .expect("fixture block fits u32"),
        );
        sp_io::storage::set(crate::recovery::HALT_KEY, &[1]);
        assert_eq!(
            crate::recovery::ordinary_transfer_beneficiary::<Runtime, AttackerRedirect>(
                &attacker_evm(),
                &alice
            ),
            Ok(alice)
        );
    });
}

#[test]
fn default_resolver_never_redirects_even_with_recovery_policy() {
    let (mut ext, state) = attacker_redirect_ext();
    ext.execute_with(|| {
        let alice = get_account_id_from_seed::<sr25519::Public>("Alice");
        common::recovery::bridge_admission_fixtures::complete([1; 32]);
        let tx_hash = request_incoming(
            alice.clone(),
            H256::from_slice(&[0x61; 32]),
            IncomingTransactionRequestKind::Transfer.into(),
            ETH_NETWORK_ID,
        )
        .unwrap();
        let transfer = crate::IncomingTransfer {
            tx_hash,
            ..redirect_transfer_request(
                attacker_evm(),
                alice.clone(),
                USDT.into(),
                AssetKind::Sidechain,
                100u32.into(),
                false,
            )
        };
        // The mock's `()` resolver uses the default `redirect_transfer`.
        assert_incoming_request_done(&state, IncomingRequest::Transfer(transfer)).unwrap();
        assert_eq!(
            Assets::total_balance(&USDT.into(), &alice).unwrap(),
            100u32.into()
        );
        assert_eq!(
            Assets::total_balance(&USDT.into(), &migration_account()).unwrap(),
            0
        );
    });
}

#[test]
fn recovery_policy_rejects_zero_source_import_before_any_bookkeeping() {
    let (mut ext, state) = attacker_redirect_ext();
    ext.execute_with(|| {
        let transfer = redirect_transfer_request(
            EthAddress::zero(),
            migration_account(),
            USDT.into(),
            AssetKind::Sidechain,
            100,
            false,
        );
        let load = LoadIncomingTransactionRequest::new(
            transfer.author.clone(),
            transfer.tx_hash,
            transfer.timepoint,
            IncomingTransactionRequestKind::Transfer,
            ETH_NETWORK_ID,
        );
        common::recovery::bridge_admission_fixtures::complete([1; 32]);
        let bridge = state.networks[&ETH_NETWORK_ID]
            .config
            .bridge_account_id
            .clone();
        assert_noop!(
            EthBridge::import_incoming_request(
                RuntimeOrigin::signed(bridge),
                LoadIncomingRequest::Transaction(load),
                Ok(IncomingRequest::Transfer(transfer)),
            ),
            Error::InvalidAddress
        );
    });
}

#[test]
fn recovery_policy_retains_ambiguous_pending_deposit_without_cancel_or_rewrite() {
    let (mut ext, state) = attacker_redirect_ext();
    ext.execute_with(|| {
        let alice = get_account_id_from_seed::<sr25519::Public>("Alice");
        let transfer = redirect_transfer_request(
            EthAddress::zero(),
            alice.clone(),
            XOR.into(),
            AssetKind::Thischain,
            100,
            false,
        );
        assert_ok!(EthBridge::request_from_sidechain(
            RuntimeOrigin::signed(alice),
            transfer.tx_hash,
            IncomingTransactionRequestKind::Transfer.into(),
            ETH_NETWORK_ID,
        ));
        let incoming = IncomingRequest::Transfer(transfer.clone());
        let bridge = state.networks[&ETH_NETWORK_ID]
            .config
            .bridge_account_id
            .clone();
        assert_ok!(EthBridge::register_incoming_request(
            RuntimeOrigin::signed(bridge.clone()),
            incoming.clone(),
        ));
        let hash = OffchainRequest::incoming(incoming).hash();
        assert_eq!(
            crate::RequestStatuses::<Runtime>::get(ETH_NETWORK_ID, hash),
            Some(RequestStatus::Pending)
        );
        common::recovery::bridge_admission_fixtures::complete([1; 32]);
        // No refund, reserve release, queue removal, signature or replay mutation.
        assert_noop!(
            EthBridge::finalize_incoming_request(
                RuntimeOrigin::signed(bridge),
                hash,
                ETH_NETWORK_ID
            ),
            Error::InvalidAddress
        );
        assert_noop!(
            transfer.finalize_with::<AttackerRedirect>(),
            Error::InvalidAddress
        );
        assert_eq!(
            crate::RequestStatuses::<Runtime>::get(ETH_NETWORK_ID, hash),
            Some(RequestStatus::Pending)
        );
        // Authenticated maintenance retains the original zero-source request.
        common::recovery::bridge_admission_fixtures::applying(
            [1; 32],
            System::block_number()
                .try_into()
                .expect("fixture block fits u32"),
        );
        sp_io::storage::set(crate::recovery::HALT_KEY, &[1]);
        assert_ok!(crate::recovery::ensure_ordinary_transfer_source::<Runtime>(
            &EthAddress::zero()
        ));
    });
}
