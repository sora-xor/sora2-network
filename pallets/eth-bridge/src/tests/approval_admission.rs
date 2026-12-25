use super::mock::*;
use super::{last_outgoing_request, Assets, Error, ETH_NETWORK_ID};
use crate::offchain::SignatureParams;
use crate::requests::{
    IncomingTransactionRequestKind, LoadIncomingRequest, LoadIncomingTransactionRequest,
    OffchainRequest, OutgoingRequest, RequestStatus,
};
use crate::WeightInfo;
use common::{eth, XOR};
use frame_support::dispatch::{extract_actual_weight, GetDispatchInfo, Pays};
use frame_support::weights::Weight;
use frame_support::{assert_err, assert_ok};
use sp_core::{ecdsa, sr25519, H256};
use sp_runtime::traits::Dispatchable;

type BridgeWeights = <Runtime as crate::Config>::WeightInfo;

fn signature(
    request: &OutgoingRequest<Runtime>,
    hash: H256,
    seed: &[u8; 32],
) -> (ecdsa::Public, SignatureParams) {
    let secret = secp256k1::SecretKey::parse(seed).unwrap();
    let encoded = request.to_eth_abi(hash).unwrap();
    let public = secp256k1::PublicKey::from_secret_key(&secret);
    let signed = secp256k1::sign(&eth::prepare_message(encoded.as_raw()), &secret);
    (
        ecdsa::Public::from_raw(public.serialize_compressed()),
        super::get_signature_params(&signed),
    )
}

fn pending_transfer() -> (OutgoingRequest<Runtime>, H256) {
    let alice = get_account_id_from_seed::<sr25519::Public>("Alice");
    Assets::mint_to(&XOR.into(), &alice, &alice, 1000).unwrap();
    assert_ok!(EthBridge::transfer_to_sidechain(
        RuntimeOrigin::signed(alice),
        XOR,
        crate::EthAddress::repeat_byte(42),
        100,
        ETH_NETWORK_ID,
    ));
    let (request, hash) = last_outgoing_request(ETH_NETWORK_ID).unwrap();
    assert_eq!(
        crate::RequestStatuses::<Runtime>::get(ETH_NETWORK_ID, hash),
        Some(RequestStatus::Pending)
    );
    (request, hash)
}

fn approve(public: &ecdsa::Public, hash: H256, proof: &SignatureParams) -> crate::Call<Runtime> {
    crate::Call::approve_request {
        ocw_public: public.clone(),
        hash,
        signature_params: proof.clone(),
        network_id: ETH_NETWORK_ID,
    }
}

fn finalize(hash: H256) -> crate::Call<Runtime> {
    crate::Call::finalize_approved_request {
        network_id: ETH_NETWORK_ID,
        hash,
    }
}

/// Dispatch as the executive does and return the weight CheckWeight retains
/// for the failed call, and the call's declaration.
fn rejected(call: crate::Call<Runtime>, who: &AccountId, expected: Error) -> (Weight, Weight) {
    let info = call.get_dispatch_info();
    let before = sp_io::storage::root(sp_runtime::StateVersion::V1);
    let result = RuntimeCall::EthBridge(call).dispatch(RuntimeOrigin::signed(who.clone()));
    assert_eq!(sp_io::storage::root(sp_runtime::StateVersion::V1), before);
    let retained = extract_actual_weight(&result, &info);
    let error = result.unwrap_err();
    assert_eq!(error.error, expected.into());
    assert_eq!(error.post_info.pays_fee, Pays::Yes);
    assert_eq!(error.post_info.actual_weight, Some(retained));
    // Neither the signature recovery allowance nor the message envelope stays.
    assert!(retained.all_lte(info.call_weight));
    assert!(
        retained.ref_time()
            < EthBridge::approval_reconciliation_weight_for(crate::MAX_PEERS as u32).ref_time()
    );
    (retained, info.call_weight)
}

#[test]
fn non_peer_approval_is_rejected_by_pool_validation() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        let (request, hash) = pending_transfer();
        let (_, peer, seed) = &state.networks[&ETH_NETWORK_ID].ocw_keypairs[0];
        let (public, proof) = signature(&request, hash, seed);
        let outsider = AccountId::new([0x71; 32]);
        let absent = H256::repeat_byte(0x72);
        for target in [hash, absent] {
            // Previously Ok(false): admitted as an ordinary fee-paying call.
            let call = approve(&public, target, &proof);
            assert_err!(
                EthBridge::validate_peer_protocol_call(&outsider, &call),
                Error::Forbidden
            );
            common::recovery::bridge_admission_fixtures::incomplete([1; 32]);
            sp_io::storage::set(crate::recovery::HALT_KEY, &[1]);
            assert_err!(
                EthBridge::validate_peer_protocol_call(&outsider, &call),
                Error::Forbidden
            );
            common::recovery::bridge_admission_fixtures::clear_state();
            sp_io::storage::clear(crate::recovery::HALT_KEY);
        }
        assert_err!(
            EthBridge::validate_peer_protocol_call(peer, &approve(&public, absent, &proof)),
            Error::UnknownRequest
        );
        assert_eq!(
            EthBridge::validate_peer_protocol_call(peer, &approve(&public, hash, &proof)),
            Ok(true)
        );
    });
}

#[test]
fn finalization_is_admitted_only_for_a_request_with_a_recorded_quorum() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        let net = ETH_NETWORK_ID;
        let anyone = AccountId::new([0x73; 32]);
        let absent = H256::repeat_byte(0x74);
        assert_err!(
            EthBridge::validate_peer_protocol_call(&anyone, &finalize(absent)),
            Error::UnknownRequest
        );
        // A public load hint occupying the hash is not an outgoing request.
        let hint = OffchainRequest::LoadIncoming(LoadIncomingRequest::Transaction(
            LoadIncomingTransactionRequest::new(
                anyone.clone(),
                absent,
                Default::default(),
                IncomingTransactionRequestKind::Transfer,
                net,
            ),
        ));
        crate::Requests::<Runtime>::insert(net, absent, hint);
        crate::RequestStatuses::<Runtime>::insert(net, absent, RequestStatus::Pending);
        assert_err!(
            EthBridge::validate_peer_protocol_call(&anyone, &finalize(absent)),
            Error::UnknownRequest
        );

        let (request, hash) = pending_transfer();
        assert_err!(
            EthBridge::validate_peer_protocol_call(&anyone, &finalize(hash)),
            Error::InsufficientCurrentApprovals
        );
        // A pending peer requires all four peers, so three approvals stay pending.
        crate::PendingPeer::<Runtime>::insert(net, AccountId::new([0x75; 32]));
        for (_, peer, seed) in state.networks[&net].ocw_keypairs.iter().take(3) {
            let (public, proof) = signature(&request, hash, seed);
            assert_ok!(EthBridge::approve_request(
                RuntimeOrigin::signed(peer.clone()),
                public,
                hash,
                proof,
                net
            ));
        }
        assert_eq!(
            crate::RequestStatuses::<Runtime>::get(net, hash),
            Some(RequestStatus::Pending)
        );
        assert_err!(
            EthBridge::validate_peer_protocol_call(&anyone, &finalize(hash)),
            Error::InsufficientCurrentApprovals
        );
        crate::PendingPeer::<Runtime>::remove(net);
        common::recovery::bridge_admission_fixtures::incomplete([1; 32]);
        sp_io::storage::set(crate::recovery::HALT_KEY, &[1]);
        assert_err!(
            EthBridge::validate_peer_protocol_call(&anyone, &finalize(hash)),
            Error::RecoveryHalted
        );
        common::recovery::bridge_admission_fixtures::clear_state();
        sp_io::storage::clear(crate::recovery::HALT_KEY);

        // Anyone may finalize the existing quorum; the call remains fee-paying.
        assert_eq!(
            EthBridge::validate_peer_protocol_call(&anyone, &finalize(hash)),
            Ok(false)
        );
        let declared = finalize(hash).get_dispatch_info().call_weight;
        let post =
            EthBridge::finalize_approved_request(RuntimeOrigin::signed(anyone.clone()), net, hash)
                .unwrap();
        assert_eq!(post.pays_fee, Pays::Yes);
        assert!(post.actual_weight.unwrap().all_lte(declared));
        assert_eq!(
            crate::RequestStatuses::<Runtime>::get(net, hash),
            Some(RequestStatus::ApprovalsReady)
        );
        assert_err!(
            EthBridge::validate_peer_protocol_call(&anyone, &finalize(hash)),
            Error::RequestIsNotReady
        );
    });
}

#[test]
fn early_approval_and_finalization_failures_report_small_actual_weight() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        let net = ETH_NETWORK_ID;
        let (request, hash) = pending_transfer();
        let (_, peer, seed) = &state.networks[&net].ocw_keypairs[0];
        let (public, proof) = signature(&request, hash, seed);
        let outsider = AccountId::new([0x76; 32]);
        let absent = H256::repeat_byte(0x77);

        // The reported attack: an absent hash declares the full envelope.
        let (retained, declared) = rejected(
            approve(&public, absent, &proof),
            &outsider,
            Error::Forbidden,
        );
        assert!(retained.ref_time().saturating_mul(50) < declared.ref_time());
        let (retained, declared) = rejected(finalize(absent), &outsider, Error::UnknownRequest);
        assert!(retained.ref_time().saturating_mul(20) < declared.ref_time());
        rejected(
            approve(&public, absent, &proof),
            peer,
            Error::UnknownRequest,
        );
        rejected(approve(&public, hash, &proof), &outsider, Error::Forbidden);

        for status in [RequestStatus::Frozen, RequestStatus::ApprovalsReady] {
            crate::RequestStatuses::<Runtime>::insert(net, hash, status);
            rejected(
                approve(&public, hash, &proof),
                peer,
                Error::RequestIsNotReady,
            );
            rejected(finalize(hash), &outsider, Error::RequestIsNotReady);
        }
        crate::RequestStatuses::<Runtime>::insert(net, hash, RequestStatus::Pending);

        common::recovery::bridge_admission_fixtures::incomplete([1; 32]);
        sp_io::storage::set(crate::recovery::HALT_KEY, &[1]);
        for target in [hash, absent] {
            rejected(
                approve(&public, target, &proof),
                peer,
                Error::RecoveryHalted,
            );
            rejected(
                approve(&public, target, &proof),
                &outsider,
                Error::Forbidden,
            );
            rejected(finalize(target), &outsider, Error::RecoveryHalted);
        }
        common::recovery::bridge_admission_fixtures::clear_state();
        sp_io::storage::clear(crate::recovery::HALT_KEY);
        assert!(crate::RequestApprovers::<Runtime>::get(net, hash).is_empty());
    });
}

#[test]
fn peer_approvals_of_a_known_request_are_admitted_and_finalize_as_before() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        let net = ETH_NETWORK_ID;
        let (request, hash) = pending_transfer();
        let message_bytes = request.to_eth_abi(hash).unwrap().as_raw().len() as u64;
        let peers = &state.networks[&net].ocw_keypairs;
        let quorum = crate::util::majority(peers.len());
        for (index, (_, peer, seed)) in peers.iter().take(quorum).enumerate() {
            let (public, proof) = signature(&request, hash, seed);
            let declared = approve(&public, hash, &proof)
                .get_dispatch_info()
                .call_weight;
            assert_eq!(
                EthBridge::validate_peer_protocol_call(peer, &approve(&public, hash, &proof)),
                Ok(true)
            );
            let post = EthBridge::approve_request(
                RuntimeOrigin::signed(peer.clone()),
                public,
                hash,
                proof,
                net,
            )
            .unwrap();
            let finalized = index + 1 == quorum;
            let dispatch = if finalized {
                BridgeWeights::approve_request_finalize()
            } else {
                BridgeWeights::approve_request()
            };
            assert_eq!(post.pays_fee, Pays::Yes);
            assert_eq!(
                post.actual_weight,
                Some(EthBridge::approval_actual_weight(
                    dispatch,
                    index as u32,
                    message_bytes
                ))
            );
            assert!(post.actual_weight.unwrap().all_lte(declared));
            assert_eq!(
                crate::RequestStatuses::<Runtime>::get(net, hash),
                Some(if finalized {
                    RequestStatus::ApprovalsReady
                } else {
                    RequestStatus::Pending
                })
            );
        }
        assert_eq!(
            crate::RequestApprovers::<Runtime>::get(net, hash).len(),
            quorum
        );
        assert!(!crate::RequestsQueue::<Runtime>::get(net).contains(&hash));
        assert_eq!(
            super::last_event(),
            Some(RuntimeEvent::EthBridge(crate::Event::ApprovalsCollected(
                hash
            )))
        );
    });
}

#[test]
fn ambiguous_domains_reject_fresh_work_and_retained_requests_without_mutation() {
    use crate::BridgeSignatureVersion;
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        let net = ETH_NETWORK_ID;
        let alice = get_account_id_from_seed::<sr25519::Public>("Alice");
        let token = crate::EthAddress::repeat_byte(42);
        let register = || {
            EthBridge::add_sidechain_token(
                RuntimeOrigin::root(),
                token,
                "TST".into(),
                "Test Token".into(),
                18,
                net,
            )
        };
        crate::BridgeSignatureVersions::<Runtime>::insert(net, BridgeSignatureVersion::V2);
        frame_support::assert_storage_noop!(assert_err!(
            register(),
            Error::WeakLegacySigningDisabled
        ));
        crate::BridgeSignatureVersions::<Runtime>::insert(net, BridgeSignatureVersion::V3);
        assert_ok!(register());
        let (request, hash) = last_outgoing_request(net).unwrap();
        crate::BridgeSignatureVersions::<Runtime>::insert(net, BridgeSignatureVersion::V2);
        let (_, peer, seed) = &state.networks[&net].ocw_keypairs[0];
        let (public, proof) = signature(&request, hash, seed);
        frame_support::assert_storage_noop!({
            assert_err!(
                EthBridge::validate_outgoing_approval(&public, &hash, &proof, peer, net),
                Error::WeakLegacySigningDisabled
            );
            frame_support::assert_err_ignore_postinfo!(
                EthBridge::approve_request(
                    RuntimeOrigin::signed(peer.clone()),
                    public,
                    hash,
                    proof,
                    net
                ),
                Error::WeakLegacySigningDisabled
            );
        });
        crate::BridgeSignatureVersions::<Runtime>::insert(net, BridgeSignatureVersion::V3);
        Assets::mint_to(&common::VAL, &alice, &alice, 1000).unwrap();
        frame_support::assert_storage_noop!(assert_err!(
            EthBridge::transfer_to_sidechain(
                RuntimeOrigin::signed(alice),
                common::VAL,
                token,
                100,
                net
            ),
            Error::WeakLegacySigningDisabled
        ));
    });
}

#[test]
fn ethereum_peer_changes_are_rejected_before_either_leg_is_prepared() {
    let mut builder = ExtBuilder::new();
    builder.add_network(vec![], None, Some(5), Default::default());
    let (mut ext, state) = builder.build();
    ext.execute_with(|| {
        let net = ETH_NETWORK_ID;
        let (_, peer, _) = &state.networks[&net].ocw_keypairs[0];
        let address = crate::EthAddress::repeat_byte(42);
        frame_support::assert_storage_noop!({
            assert_err!(
                EthBridge::add_peer(
                    RuntimeOrigin::root(),
                    AccountId::new([77; 32]),
                    address,
                    net
                ),
                Error::WeakLegacySigningDisabled
            );
            assert_err!(
                EthBridge::remove_peer(RuntimeOrigin::root(), peer.clone(), Some(address), net),
                Error::WeakLegacySigningDisabled
            );
        });
    });
}

#[test]
fn stored_approval_target_must_match_its_queue_key_and_network() {
    let (mut ext, _) = ExtBuilder::default().build();
    ext.execute_with(|| {
        let (mut request, hash) = pending_transfer();
        crate::Requests::<Runtime>::insert(
            ETH_NETWORK_ID,
            hash,
            OffchainRequest::Outgoing(request.clone(), H256::zero()),
        );
        assert!(matches!(
            EthBridge::new_outgoing_approval_target(ETH_NETWORK_ID, hash),
            Err(Error::UnknownRequest)
        ));
        let OutgoingRequest::Transfer(transfer) = &mut request else {
            unreachable!()
        };
        transfer.network_id = ETH_NETWORK_ID + 1;
        crate::Requests::<Runtime>::insert(
            ETH_NETWORK_ID,
            hash,
            OffchainRequest::Outgoing(request, hash),
        );
        assert!(matches!(
            EthBridge::new_outgoing_approval_target(ETH_NETWORK_ID, hash),
            Err(Error::UnknownNetwork)
        ));
    });
}

#[test]
fn mapped_owned_tokens_cannot_authorize_rounded_or_overflowing_amounts() {
    let (mut ext, _) = ExtBuilder::default().build();
    ext.execute_with(|| {
        let (request, _) = pending_transfer();
        let OutgoingRequest::Transfer(mut transfer) = request else {
            unreachable!()
        };
        assert_eq!(
            crate::RegisteredAsset::<Runtime>::get(ETH_NETWORK_ID, transfer.asset_id),
            Some(crate::AssetKind::SidechainOwned)
        );
        crate::SidechainAssetPrecision::<Runtime>::insert(ETH_NETWORK_ID, transfer.asset_id, 6);
        transfer.amount = 1;
        assert_err!(transfer.validate(), Error::NonZeroDust);
        transfer.amount = 1_000_000_000_000;
        assert_ok!(transfer.validate());
        assert_eq!(transfer.sidechain_amount().unwrap(), (1, 0));
        for (from, to) in [(0, 255), (255, 0)] {
            assert!(matches!(
                EthBridge::convert_precision(from, to, 1),
                Err(Error::UnsupportedAssetPrecision)
            ));
        }
    });
}

#[test]
fn committed_owned_transfers_bind_the_minted_sora_id_and_rpc_rejects_domain_drift() {
    use crate::requests::{CurrencyIdEncoded, OutgoingRequestEncoded};
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        let net = ETH_NETWORK_ID;
        let (request, hash) = pending_transfer();
        let committed = crate::OutgoingSigningDigests::<Runtime>::get(net, hash).unwrap();
        let asset_id: H256 = XOR.into();
        let OutgoingRequestEncoded::Transfer(transfer) = request.to_eth_abi(hash).unwrap() else {
            unreachable!()
        };
        assert_eq!(transfer.currency_id, CurrencyIdEncoded::AssetId(asset_id));
        assert_eq!(eth::prepare_message(&transfer.raw).serialize(), committed);
        let (_, peer, seed) = &state.networks[&net].ocw_keypairs[0];
        let (key, proof) = signature(&request, hash, seed);
        assert_ok!(EthBridge::validate_outgoing_approval(
            &key, &hash, &proof, peer, net
        ));

        // An old request without a registration commitment keeps its original encoding.
        crate::OutgoingSigningDigests::<Runtime>::remove(net, hash);
        let OutgoingRequestEncoded::Transfer(legacy) = request.to_eth_abi(hash).unwrap() else {
            unreachable!()
        };
        assert!(matches!(
            legacy.currency_id,
            CurrencyIdEncoded::TokenAddress(_)
        ));
        let (key, proof) = signature(&request, hash, seed);
        assert_err!(
            EthBridge::validate_outgoing_approval(&key, &hash, &proof, peer, net),
            Error::RequestIsNotReady
        );

        crate::OutgoingSigningDigests::<Runtime>::insert(net, hash, committed);
        assert_ok!(super::approve_request(&state, request.clone(), hash));
        assert_eq!(
            EthBridge::get_approved_requests(&[hash], Some(net))
                .unwrap()
                .len(),
            1
        );
        let wrong_key = H256::repeat_byte(241);
        crate::Requests::<Runtime>::insert(
            net,
            wrong_key,
            OffchainRequest::Outgoing(request, hash),
        );
        crate::RequestStatuses::<Runtime>::insert(net, wrong_key, RequestStatus::ApprovalsReady);
        for network in [Some(net), None] {
            assert!(EthBridge::get_approved_requests(&[wrong_key], network)
                .unwrap()
                .is_empty());
        }
        crate::BridgeContractAddress::<Runtime>::insert(net, crate::EthAddress::repeat_byte(242));
        for network in [Some(net), None] {
            assert!(EthBridge::get_approved_requests(&[hash], network)
                .unwrap()
                .is_empty());
        }
    });
}

#[test]
fn fresh_transfer_encoding_rejects_inconsistent_mappings() {
    use crate::requests::{AssetKind, CurrencyIdEncoded, OutgoingRequestEncoded};
    let (mut ext, _) = ExtBuilder::default().build();
    ext.execute_with(|| {
        let net = ETH_NETWORK_ID;
        let (request, hash) = pending_transfer();
        let token = crate::RegisteredSidechainToken::<Runtime>::get(net, XOR).unwrap();
        crate::RegisteredAsset::<Runtime>::insert(net, XOR, AssetKind::Sidechain);
        let OutgoingRequestEncoded::Transfer(transfer) =
            request.to_eth_abi_for_registration(hash).unwrap()
        else {
            unreachable!()
        };
        assert_eq!(transfer.currency_id, CurrencyIdEncoded::TokenAddress(token));
        crate::RegisteredSidechainAsset::<Runtime>::remove(net, token);
        assert!(matches!(
            request.to_eth_abi_for_registration(hash),
            Err(Error::UnsupportedToken)
        ));
        crate::RegisteredAsset::<Runtime>::insert(net, XOR, AssetKind::Thischain);
        assert!(matches!(
            request.to_eth_abi_for_registration(hash),
            Err(Error::UnsupportedToken)
        ));
        crate::RegisteredSidechainToken::<Runtime>::remove(net, XOR);
        let OutgoingRequestEncoded::Transfer(transfer) =
            request.to_eth_abi_for_registration(hash).unwrap()
        else {
            unreachable!()
        };
        assert_eq!(transfer.currency_id, CurrencyIdEncoded::AssetId(XOR.into()));
    });
}
