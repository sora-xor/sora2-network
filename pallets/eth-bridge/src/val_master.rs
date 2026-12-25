// SPDX-License-Identifier: BSD-4-Clause

use crate::types;
use crate::{Config, Error, Pallet, ValMasterEpoch, ValMasterRequestEpoch, ValMasterSigningDomain};
use codec::{Decode, DecodeWithMemTracking, Encode, MaxEncodedLen};
use ethabi::Token;
use frame_support::ensure;
use hex_literal::hex;
use sp_core::{H160, H256, U256};
use sp_std::vec::Vec;

pub const VAL_MASTER_PROXY: H160 = H160(hex!("d1eeb2f30016fffd746233ee12c486e7ca8efef1"));
pub(crate) const VAL_TOKEN: H160 = H160(hex!("e88f8313e61a97cec1871ee37fbbe2a8bf3ed1e4"));
const MINT: [u8; 32] = hex!("22afc8d2d45b53305719293b51016dd09197b7ff3faf72fcf019b8e9bae0c6db");
const ADD: [u8; 32] = hex!("27e1a11c52678fd19ca0afc6bf15ef333d8992bada2e3402e655d67d8fb8eb57");
const REMOVE: [u8; 32] = hex!("1a26d9401de7f8a78345d7b180ad875965555433bb2eb1c1cac6b83c44ec0772");

#[derive(
    Clone,
    Copy,
    Debug,
    Eq,
    PartialEq,
    Encode,
    Decode,
    DecodeWithMemTracking,
    MaxEncodedLen,
    scale_info::TypeInfo,
)]
pub struct ValMasterDomain {
    pub version: u8,
    pub chain_id: u64,
    pub master: H160,
    pub implementation: H160,
    pub runtime_code_hash: H256,
}

impl<T: Config> Pallet<T> {
    pub(crate) fn validate_val_master_domain(d: &ValMasterDomain) -> Result<(), Error<T>> {
        ensure!(
            d.version == 2
                && d.chain_id == 1
                && d.master == VAL_MASTER_PROXY
                && d.master == Self::val_master_contract_address()
                && d.master != Self::xor_master_contract_address()
                && !d.implementation.is_zero()
                && d.implementation != d.master
                && !d.runtime_code_hash.is_zero(),
            Error::<T>::WeakLegacySigningDisabled
        );
        Ok(())
    }

    pub fn active_val_master_domain() -> Result<ValMasterDomain, Error<T>> {
        let d = ValMasterSigningDomain::<T>::get().ok_or(Error::<T>::WeakLegacySigningDisabled)?;
        Self::validate_val_master_domain(&d)?;
        Ok(d)
    }

    pub(crate) fn val_master_domain_for_epoch(epoch: u64) -> Result<ValMasterDomain, Error<T>> {
        let domain = crate::ValMasterDomainHistory::<T>::get(epoch)
            .ok_or(Error::<T>::WeakLegacySigningDisabled)?;
        Self::validate_val_master_domain(&domain)?;
        Ok(domain)
    }

    pub(crate) fn val_master_domain_for_receipt(
        hash: H256,
        implementation: H160,
        code_hash: H256,
    ) -> Result<ValMasterDomain, Error<T>> {
        let epoch = crate::ValMasterReceiptEpoch::<T>::get(hash, (implementation, code_hash))
            .ok_or(Error::<T>::WeakLegacySigningDisabled)?;
        let domain = Self::val_master_domain_for_epoch(epoch)?;
        ensure!(
            domain.implementation == implementation && domain.runtime_code_hash == code_hash,
            Error::<T>::WeakLegacySigningDisabled
        );
        Ok(domain)
    }

    pub(crate) fn ensure_val_rotation_mapping(
        network: T::NetworkId,
        account: &T::AccountId,
        address: H160,
        existing: bool,
    ) -> Result<(), Error<T>> {
        ensure!(!address.is_zero(), Error::<T>::WrongPendingPeer);
        if existing {
            ensure!(
                crate::PeerAccountId::<T>::get(network, address).as_ref() == Some(account)
                    && crate::PeerAddress::<T>::get(network, account) == address,
                Error::<T>::WrongPendingPeer
            );
        } else {
            ensure!(
                !crate::PeerAccountId::<T>::contains_key(network, address)
                    && !crate::PeerAddress::<T>::contains_key(network, account),
                Error::<T>::WrongPendingPeer
            );
        }
        Ok(())
    }

    /// Mark only the two legs of the particular governed rotation. Historical
    /// handshakes retain their existing progress in PendingEthPeersSync.
    pub(crate) fn record_val_peer_ack(
        network: T::NetworkId,
        compat: bool,
    ) -> Result<Option<bool>, Error<T>> {
        let this = crate::PendingPeerOperation::<T>::get(network, compat);
        let other = crate::PendingPeerOperation::<T>::get(network, !compat);
        if ![this, other]
            .into_iter()
            .flatten()
            .any(|(hash, _, _)| ValMasterRequestEpoch::<T>::contains_key(hash))
        {
            return Ok(None);
        }
        let (hash, address, added) = this.ok_or(Error::<T>::WrongPendingPeer)?;
        let (other_hash, other_address, other_added) = other.ok_or(Error::<T>::WrongPendingPeer)?;
        ensure!(
            address == other_address && added == other_added && hash != other_hash,
            Error::<T>::WrongPendingPeer
        );
        for key in [hash, other_hash] {
            let epoch = ValMasterRequestEpoch::<T>::get(key)
                .ok_or(Error::<T>::WeakLegacySigningDisabled)?;
            Self::val_master_domain_for_epoch(epoch)?;
        }
        ensure!(
            !crate::ValMasterPeerAck::<T>::contains_key(hash),
            Error::<T>::WrongPendingPeer
        );
        let ready = if let Some(partner) = crate::ValMasterPeerAck::<T>::get(other_hash) {
            ensure!(partner == hash, Error::<T>::WrongPendingPeer);
            crate::ValMasterPeerAck::<T>::remove(other_hash);
            true
        } else {
            crate::ValMasterPeerAck::<T>::insert(hash, other_hash);
            false
        };
        // A confirmed matched receipt also closes a re-opened, locally applied
        // leg that was paid before enough fresh votes arrived.
        if crate::ValPeerApplied::<T>::contains_key(hash) {
            crate::RequestStatuses::<T>::insert(
                network,
                hash,
                crate::requests::RequestStatus::Done,
            );
            Self::remove_request_from_queue(network, &hash);
        }
        Ok(Some(ready))
    }

    pub(crate) fn commit_val_master_epoch(hash: H256) -> Result<(), Error<T>> {
        let domain = Self::active_val_master_domain()?;
        let epoch = ValMasterEpoch::<T>::get();
        ensure!(
            epoch != 0 && crate::ValMasterDomainHistory::<T>::get(epoch) == Some(domain),
            Error::<T>::WeakLegacySigningDisabled
        );
        crate::ValMasterReceiptEpoch::<T>::insert(
            hash,
            (domain.implementation, domain.runtime_code_hash),
            epoch,
        );
        ValMasterRequestEpoch::<T>::insert(hash, epoch);
        Ok(())
    }

    pub(crate) fn ensure_val_master_epoch(hash: H256) -> Result<u64, Error<T>> {
        Self::active_val_master_domain()?;
        let epoch = ValMasterEpoch::<T>::get();
        ensure!(
            epoch != 0 && ValMasterRequestEpoch::<T>::get(hash) == Some(epoch),
            Error::<T>::WeakLegacySigningDisabled
        );
        Ok(epoch)
    }
}

impl ValMasterDomain {
    pub(crate) fn mint(
        &self,
        token: H160,
        amount: U256,
        to: H160,
        hash: H256,
        from: H160,
    ) -> Vec<u8> {
        ethabi::encode(&[
            Token::FixedBytes(MINT.to_vec()),
            Token::Uint(self.chain_id.into()),
            Token::Address(types::H160(self.master.0)),
            Token::Address(types::H160(token.0)),
            Token::Uint(types::U256(amount.0)),
            Token::Address(types::H160(to.0)),
            Token::FixedBytes(hash.0.to_vec()),
            Token::Address(types::H160(from.0)),
        ])
    }

    pub(crate) fn peer(&self, added: bool, peer: H160, hash: H256) -> Vec<u8> {
        ethabi::encode(&[
            Token::FixedBytes(if added { ADD } else { REMOVE }.to_vec()),
            Token::Uint(self.chain_id.into()),
            Token::Address(types::H160(self.master.0)),
            Token::Address(types::H160(peer.0)),
            Token::FixedBytes(hash.0.to_vec()),
        ])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::mock::*;
    use frame_support::{assert_noop, assert_ok};

    fn domain() -> ValMasterDomain {
        ValMasterDomain {
            version: 2,
            chain_id: 1,
            master: H160(hex!("d1eeb2f30016fffd746233ee12c486e7ca8efef1")),
            implementation: H160::repeat_byte(9),
            runtime_code_hash: H256::repeat_byte(8),
        }
    }

    fn digest(raw: &[u8]) -> [u8; 32] {
        common::eth::prepare_message(raw).serialize()
    }

    #[test]
    fn master_v2_static_abi_matches_independent_digest_vectors() {
        let d = domain();
        let amount = U256::from(20_601_812_710_481_132_663_598u128);
        let to = H160(hex!("af6fd7a11087bfbaddc5c4e1ab14ab0c592af63f"));
        let hash = H256(hex!(
            "5bd1a0f9d7e2c64b3a8e0c1d9f24765a8b3c2d1e0f9a8b7c6d5e4f3a2b1c0d9e"
        ));
        let from = H160(hex!("4af5aba5f28a3ca0e90f1ae5661acd70aee5485d"));
        let peer = H160(hex!("2a5c7e1b9d3f4a6c8e0b1d2f3a4c5e6f7a8b9c0d"));
        let rotation = H256(hex!(
            "9c1e3a5b7d9f0e2c4a6b8d0f1e3c5a7b9d0f2e4c6a8b0d1f3e5c7a9b0d2f4e6c"
        ));
        let raw = d.mint(VAL_TOKEN, amount, to, hash, from);
        assert_eq!(raw.len(), 256);
        assert_eq!(d.peer(true, peer, rotation).len(), 160);
        let mint = digest(&raw);
        assert_eq!(
            mint,
            hex!("4519ad71876995e0ec465984c524ed547051c825f86a161f0ac9bf0c11887beb")
        );
        assert_ne!(
            mint,
            hex!("553dd2c170beda57f5b0b34fdbaecb49c5536da4b0b09bb4ee6c4cefa0350e59")
        );
        let other_chain = ValMasterDomain {
            chain_id: 11155111,
            ..d
        };
        assert_eq!(
            digest(&other_chain.mint(VAL_TOKEN, amount, to, hash, from)),
            hex!("360f15d72400f23bc2e3e8ddf0ed1d19370e761bcda524db626141a0c26a5004")
        );
        let other_proxy = ValMasterDomain {
            master: H160(hex!("c08edf13be9b9cc584c5da8004ce7e6be63c1316")),
            ..d
        };
        assert_eq!(
            digest(&other_proxy.mint(VAL_TOKEN, amount, to, hash, from)),
            hex!("c605f6b04dc0e33efec254d4d9c76b437df79be311999b3a0c0884b1a0ce67ae")
        );
        assert_eq!(
            digest(&d.peer(true, peer, rotation)),
            hex!("01655bd4c2c76ceb7ad34306a972867b7f5260d2e8dbd62c26fc99bb87bf7484")
        );
        assert_eq!(
            digest(&d.peer(false, peer, rotation)),
            hex!("6f95f46d78557488e94c1d57cdb8357a3b2f1dcd0fa217e6825ade10459695cd")
        );
        assert_eq!(
            digest(&d.mint(
                VAL_TOKEN,
                U256::MAX,
                H160::repeat_byte(255),
                H256::repeat_byte(255),
                H160::zero()
            )),
            hex!("c36171aa4c411cfc946004f5fcf8dc355d10cdf3ccded5811ab0a682f0a00994")
        );
        assert_eq!(
            digest(&d.peer(
                false,
                H160(hex!("6c9e8391a0444c739e7e2edd37a2c6e3381b1cbf")),
                H256::from_low_u64_be(1)
            )),
            hex!("79cafdb6b6bb05f34a42189ed4efe80a5970a90b36617c76da03677d1891bde7")
        );
        assert_eq!(
            digest(&d.mint(VAL_TOKEN, 1.into(), to, H256::repeat_byte(17), from)),
            hex!("e3d2092b7e86a7754d1bf2ba269670bf6adb23cdbef8ce526f11a65f4116a6fb")
        );
    }

    #[test]
    fn historical_compat_peer_calldata_keeps_the_original_packed_digest() {
        use crate::requests::{OutgoingAddPeerCompat, OutgoingRemovePeerCompat};
        let (mut ext, _) = ExtBuilder::default().build();
        ext.execute_with(|| {
            let peer = H160(hex!("2a5c7e1b9d3f4a6c8e0b1d2f3a4c5e6f7a8b9c0d"));
            let hash = H256(hex!(
                "9c1e3a5b7d9f0e2c4a6b8d0f1e3c5a7b9d0f2e4c6a8b0d1f3e5c7a9b0d2f4e6c"
            ));
            let add = OutgoingAddPeerCompat::<Runtime> {
                author: AccountId::new([1; 32]),
                peer_address: peer,
                peer_account_id: AccountId::new([2; 32]),
                nonce: 1,
                network_id: 0,
                timepoint: Default::default(),
            };
            let remove = OutgoingRemovePeerCompat::<Runtime> {
                author: add.author.clone(),
                peer_address: peer,
                peer_account_id: add.peer_account_id.clone(),
                nonce: 2,
                network_id: 0,
                timepoint: Default::default(),
            };
            let raw = add.to_eth_abi(hash).unwrap().raw;
            assert_eq!(raw.len(), 52);
            assert_eq!(raw, [peer.as_bytes(), hash.as_bytes()].concat());
            assert_eq!(raw, remove.to_eth_abi(hash).unwrap().raw);
            assert_eq!(
                digest(&raw),
                hex!("3db9f865218ae67d783cd9021308e2551ec106555159f53aa78fd300ebfaaae5")
            );
            assert!(add.encode_compat(hash, true).is_err());
            assert!(remove.encode_compat(hash, true).is_err());
            // A pre-upgrade quorum stays inspectable, but once the new domain is
            // active the packaged contract call must require a new authorization.
            let entry = crate::requests::OffchainRequest::outgoing(
                crate::requests::OutgoingRequest::AddPeerCompat(add),
            );
            let stored = entry.hash();
            crate::Requests::<Runtime>::insert(0, stored, entry);
            crate::RequestStatuses::<Runtime>::insert(
                0,
                stored,
                crate::requests::RequestStatus::ApprovalsReady,
            );
            let historical = crate::offchain::SignatureParams {
                v: 0,
                r: [1; 32],
                s: [2; 32],
            };
            crate::RequestApprovals::<Runtime>::mutate(0, stored, |set| {
                set.insert(historical.clone())
            });
            assert_eq!(
                EthBridge::get_approved_requests(&[stored], Some(0))
                    .unwrap()
                    .len(),
                1
            );
            let d = domain();
            crate::ValMasterContractAddress::<Runtime>::put(d.master);
            assert_ok!(EthBridge::set_val_master_domain(
                RuntimeOrigin::root(),
                Some(d)
            ));
            assert!(EthBridge::get_approved_requests(&[stored], Some(0))
                .unwrap()
                .is_empty());
            assert!(EthBridge::get_approved_requests(&[stored], None)
                .unwrap()
                .is_empty());
            assert_eq!(
                EthBridge::get_approvals(&[stored], Some(0)).unwrap(),
                vec![vec![historical]]
            );
        });
    }

    #[test]
    fn rotation_registers_both_domains_and_only_opposite_matching_receipts_complete_it() {
        let (mut ext, state) = ExtBuilder::default().build();
        ext.execute_with(|| {
            let d = domain();
            crate::ValMasterContractAddress::<Runtime>::put(d.master);
            let candidate = AccountId::new([90; 32]);
            let p = H160::repeat_byte(90);
            System::inc_providers(&candidate);
            assert_noop!(
                EthBridge::add_peer(RuntimeOrigin::root(), candidate.clone(), p, 0),
                Error::<Runtime>::WeakLegacySigningDisabled
            );
            assert_ok!(EthBridge::set_val_master_domain(
                RuntimeOrigin::root(),
                Some(d)
            ));
            assert_noop!(
                EthBridge::add_peer(RuntimeOrigin::root(), candidate.clone(), H160::zero(), 0),
                Error::<Runtime>::WrongPendingPeer
            );
            crate::PeerAccountId::<Runtime>::insert(0, p, AccountId::new([77; 32]));
            assert_noop!(
                EthBridge::add_peer(RuntimeOrigin::root(), candidate.clone(), p, 0),
                Error::<Runtime>::WrongPendingPeer
            );
            crate::PeerAccountId::<Runtime>::remove(0, p);
            assert_ok!(EthBridge::add_peer(RuntimeOrigin::root(), candidate, p, 0));
            let (primary, _, _) = crate::PendingPeerOperation::<Runtime>::get(0, false).unwrap();
            let (compat, _, _) = crate::PendingPeerOperation::<Runtime>::get(0, true).unwrap();
            assert_ne!(primary, compat);
            assert_ok!(EthBridge::ensure_val_master_epoch(primary));
            assert_ok!(EthBridge::ensure_val_master_epoch(compat));
            let signer = &state.networks[&0].ocw_keypairs[0].1;
            assert!(EthBridge::outgoing_approval_digest(0, primary, signer).is_some());
            assert!(EthBridge::outgoing_approval_digest(0, compat, signer).is_none());
            crate::tests::approve_next_request(&state, 0).expect("primary rotation approved");
            assert_eq!(
                EthBridge::outgoing_approval_digest(0, compat, signer),
                Some(digest(&d.peer(true, p, compat)))
            );
            assert_eq!(
                EthBridge::record_val_peer_ack(0, true).unwrap(),
                Some(false)
            );
            assert!(EthBridge::record_val_peer_ack(0, true).is_err());
            let replacement = H256::repeat_byte(0x18);
            assert_ok!(EthBridge::commit_val_master_epoch(replacement));
            crate::PendingPeerOperation::<Runtime>::insert(0, false, (replacement, p, true));
            assert!(EthBridge::record_val_peer_ack(0, false).is_err());
            assert_eq!(
                crate::ValMasterPeerAck::<Runtime>::get(compat),
                Some(primary)
            );
            crate::PendingPeerOperation::<Runtime>::insert(0, false, (primary, p, true));
            assert_eq!(
                EthBridge::record_val_peer_ack(0, false).unwrap(),
                Some(true)
            );
            assert!(!crate::ValMasterPeerAck::<Runtime>::contains_key(compat));
        });
    }

    #[test]
    fn pair_rebind_archives_quorum_and_applies_each_native_leg_once() {
        let (mut ext, state) = ExtBuilder::default().build();
        ext.execute_with(|| {
            use crate::ValRotationAction;
            let d = domain();
            crate::ValMasterContractAddress::<Runtime>::put(d.master);
            assert_ok!(EthBridge::set_val_master_domain(
                RuntimeOrigin::root(),
                Some(d)
            ));
            let who = AccountId::new([87; 32]);
            let address = H160::repeat_byte(87);
            System::inc_providers(&who);
            assert_ok!(EthBridge::add_peer(
                RuntimeOrigin::root(),
                who.clone(),
                address,
                0
            ));
            let (primary, _, _) = crate::PendingPeerOperation::<Runtime>::get(0, false).unwrap();
            let (compat, _, _) = crate::PendingPeerOperation::<Runtime>::get(0, true).unwrap();
            crate::tests::approve_next_request(&state, 0).unwrap();
            let old = crate::RequestApprovals::<Runtime>::get(0, primary);
            let consumers = System::consumers(&who);
            assert!(!old.is_empty());
            let unsigned = crate::Requests::<Runtime>::get(0, compat).unwrap();
            assert!(EthBridge::ensure_outgoing_refund_unsigned(&unsigned, 0, compat).is_err());
            assert_ok!(EthBridge::set_val_master_domain(
                RuntimeOrigin::root(),
                None
            ));
            assert!(EthBridge::reconcile_val_peer_rotation(
                RuntimeOrigin::root(),
                primary,
                compat,
                ValRotationAction::Rebind
            )
            .is_err());
            let fresh = ValMasterDomain {
                implementation: H160::repeat_byte(11),
                ..d
            };
            assert_ok!(EthBridge::set_val_master_domain(
                RuntimeOrigin::root(),
                Some(fresh)
            ));
            assert_ok!(EthBridge::reconcile_val_peer_rotation(
                RuntimeOrigin::root(),
                primary,
                compat,
                ValRotationAction::Rebind
            ));
            assert!(EthBridge::reconcile_val_peer_rotation(
                RuntimeOrigin::root(),
                primary,
                compat,
                ValRotationAction::Rebind
            )
            .is_err());
            assert_eq!(
                crate::ValPeerRetiredVotes::<Runtime>::get(primary, 1)
                    .unwrap()
                    .1,
                old
            );
            assert!(crate::RequestApprovals::<Runtime>::get(0, primary).is_empty());
            let main = crate::Requests::<Runtime>::get(0, primary)
                .unwrap()
                .into_outgoing()
                .unwrap()
                .0;
            crate::tests::approve_request(&state, main, primary).unwrap();
            let leg = crate::Requests::<Runtime>::get(0, compat)
                .unwrap()
                .into_outgoing()
                .unwrap()
                .0;
            crate::tests::approve_request(&state, leg, compat).unwrap();
            assert_eq!(System::consumers(&who), consumers);
            assert_eq!(crate::PeerAddress::<Runtime>::get(0, &who), address);
            assert_eq!(
                EthBridge::val_master_domain_for_receipt(
                    compat,
                    d.implementation,
                    d.runtime_code_hash
                )
                .unwrap(),
                d
            );
            assert_eq!(
                EthBridge::val_master_domain_for_receipt(
                    compat,
                    fresh.implementation,
                    fresh.runtime_code_hash
                )
                .unwrap(),
                fresh
            );
            assert!(EthBridge::val_master_domain_for_receipt(
                H256::zero(),
                d.implementation,
                d.runtime_code_hash
            )
            .is_err());
        });
    }

    #[test]
    fn governed_removal_requires_both_peer_indices_and_completes_compat_first() {
        let mut builder = ExtBuilder::new();
        builder.add_network(vec![], None, Some(5), Default::default());
        let (mut ext, state) = builder.build();
        ext.execute_with(|| {
            let d = domain();
            crate::ValMasterContractAddress::<Runtime>::put(d.master);
            assert_ok!(EthBridge::set_val_master_domain(
                RuntimeOrigin::root(),
                Some(d)
            ));
            let (_, candidate, seed) = &state.networks[&0].ocw_keypairs[4];
            let public = secp256k1::PublicKey::from_secret_key(
                &secp256k1::SecretKey::parse_slice(seed).unwrap(),
            );
            let address = common::eth::public_key_to_eth_address(&public);
            crate::PeerAddress::<Runtime>::insert(0, candidate, address);
            crate::PeerAccountId::<Runtime>::remove(0, address);
            assert_noop!(
                EthBridge::remove_peer(RuntimeOrigin::root(), candidate.clone(), Some(address), 0),
                Error::<Runtime>::WrongPendingPeer
            );
            crate::PeerAccountId::<Runtime>::insert(0, address, candidate);
            assert_ok!(EthBridge::remove_peer(
                RuntimeOrigin::root(),
                candidate.clone(),
                Some(address),
                0
            ));
            let (primary, _, _) = crate::PendingPeerOperation::<Runtime>::get(0, false).unwrap();
            let (compat, _, _) = crate::PendingPeerOperation::<Runtime>::get(0, true).unwrap();
            let signer = &state.networks[&0].ocw_keypairs[0].1;
            assert!(EthBridge::outgoing_approval_digest(0, primary, signer).is_none());
            assert_eq!(
                EthBridge::outgoing_approval_digest(0, compat, signer),
                Some(digest(&d.peer(false, address, compat)))
            );
            crate::tests::approve_next_request(&state, 0).expect("compat removal approved");
            assert!(EthBridge::outgoing_approval_digest(0, primary, signer).is_some());
            crate::tests::approve_next_request(&state, 0).expect("primary removal approved");
            assert!(!crate::Peers::<Runtime>::get(0).contains(candidate));
        });
    }

    #[test]
    fn governance_epoch_is_bound_to_each_request_and_survives_off_on() {
        let (mut ext, _) = ExtBuilder::default().build();
        ext.execute_with(|| {
            let d = domain();
            crate::ValMasterContractAddress::<Runtime>::put(d.master);
            let h = H256::repeat_byte(4);
            assert!(EthBridge::active_val_master_domain().is_err());
            assert_noop!(
                EthBridge::set_val_master_domain(
                    RuntimeOrigin::root(),
                    Some(ValMasterDomain { chain_id: 2, ..d })
                ),
                Error::<Runtime>::WeakLegacySigningDisabled
            );
            assert_ok!(EthBridge::set_val_master_domain(
                RuntimeOrigin::root(),
                Some(d)
            ));
            assert_ok!(EthBridge::commit_val_master_epoch(h));
            assert_ok!(EthBridge::ensure_val_master_epoch(h));
            assert_ok!(EthBridge::set_val_master_domain(
                RuntimeOrigin::root(),
                None
            ));
            assert!(EthBridge::ensure_val_master_epoch(h).is_err());
            assert_ok!(EthBridge::set_val_master_domain(
                RuntimeOrigin::root(),
                Some(d)
            ));
            assert_ok!(EthBridge::ensure_val_master_epoch(h));
            let original = EthBridge::ensure_val_master_epoch(h).unwrap();
            assert_ok!(EthBridge::set_val_master_domain(
                RuntimeOrigin::root(),
                Some(ValMasterDomain {
                    implementation: H160::repeat_byte(0x22),
                    ..d
                })
            ));
            assert!(EthBridge::ensure_val_master_epoch(h).is_err());
            assert_eq!(EthBridge::val_master_domain_for_epoch(original).unwrap(), d);
            assert!(EthBridge::ensure_val_master_epoch(H256::zero()).is_err());
        });
    }
    #[test]
    fn confirmed_implementation_identity_is_checked_before_master_use() {
        for fault in 0..7 {
            let (mut ext, state) = ExtBuilder::default().build();
            ext.execute_with(|| {
                let code = vec![0x60u8, 0x00];
                let d = ValMasterDomain {
                    runtime_code_hash: H256(sp_io::hashing::keccak_256(&code)),
                    ..domain()
                };
                crate::ValMasterContractAddress::<Runtime>::put(d.master);
                assert_ok!(EthBridge::set_val_master_domain(
                    RuntimeOrigin::root(),
                    Some(d)
                ));
                let block = types::H256::repeat_byte(4);
                push_global_json_rpc_response(types::U64::from(if fault == 1 { 2u64 } else { 1 }));
                push_global_json_rpc_response(serde_json::json!({"number": "0x20", "hash": block}));
                let mut slot = [0; 32];
                slot[12..].copy_from_slice(&d.implementation.0);
                if fault == 2 {
                    slot[0] = 1;
                }
                if fault == 3 {
                    slot[31] ^= 1;
                }
                push_global_json_rpc_response(types::H256(slot));
                push_global_json_rpc_response(types::Bytes(match fault {
                    4 => vec![],
                    6 => vec![0x60, 0xff],
                    _ => code,
                }));
                let expected = if fault == 5 {
                    types::H256::zero()
                } else {
                    block
                };
                let verified = EthBridge::verify_val_master_block(0, 32u64.into(), Some(expected));
                assert_eq!(verified.is_ok(), fault == 0);
                if fault == 0 {
                    let calls = state.http_requests();
                    assert_eq!(calls[0]["method"], "eth_chainId");
                    assert_eq!(calls[1]["method"], "eth_getBlockByNumber");
                    assert_eq!(
                        calls[2]["params"][2],
                        serde_json::json!({"blockHash":block, "requireCanonical":true})
                    );
                    assert_eq!(calls[3]["params"][1], calls[2]["params"][2]);
                }
            });
        }
    }

    #[test]
    fn a_peer_event_must_match_the_exact_direction_operation_and_master() {
        let d = domain();
        let peer = H160::repeat_byte(0x41);
        let op = H256::repeat_byte(0xe4);
        let mut indexed = [0; 32];
        indexed[12..].copy_from_slice(&peer.0);
        let log = types::Log {
            address: types::H160(d.master.0),
            topics: vec![
                types::H256(sp_io::hashing::keccak_256(
                    b"MasterPeerChange(address,bool,bytes32)",
                )),
                types::H256(indexed),
            ],
            data: types::Bytes(ethabi::encode(&[
                Token::Bool(false),
                Token::FixedBytes(op.0.to_vec()),
            ])),
            log_index: Some(0.into()),
            ..Default::default()
        };
        let mut unrelated = log.clone();
        unrelated.log_index = Some(1.into());
        unrelated.data.0[63] ^= 1;
        let batch = [log.clone(), unrelated];
        assert_ok!(EthBridge::verify_val_peer_event(
            &batch, d.master, true, peer, op
        ));
        let single = core::slice::from_ref(&log);
        assert!(EthBridge::verify_val_peer_event(single, d.master, false, peer, op).is_err());
        assert!(
            EthBridge::verify_val_peer_event(single, d.master, true, peer, H256::zero()).is_err()
        );
        assert!(EthBridge::verify_val_peer_event(single, VAL_TOKEN, true, peer, op).is_err());
        assert!(
            EthBridge::verify_val_peer_event(&[log.clone(), log], d.master, true, peer, op)
                .is_err()
        );
    }

    #[test]
    fn val_registration_uses_token_address_for_its_commitment_and_export() {
        use crate::requests::{
            AssetKind, CurrencyIdEncoded, OutgoingRequest, OutgoingRequestEncoded,
        };
        use common::VAL;
        let (mut ext, _) = ExtBuilder::default().build();
        ext.execute_with(|| {
            let d = domain();
            crate::ValMasterContractAddress::<Runtime>::put(d.master);
            let account = get_account_id_from_seed::<sp_core::sr25519::Public>("Alice");
            let who = RuntimeOrigin::signed(account.clone());
            let to = H160::repeat_byte(0xaa);
            assert_ok!(Assets::mint_to(&VAL.into(), &account, &account, 100));
            assert_noop!(
                EthBridge::transfer_to_sidechain(who.clone(), VAL.into(), to, 100, 0),
                Error::<Runtime>::WeakLegacySigningDisabled
            );
            assert_ok!(EthBridge::set_val_master_domain(
                RuntimeOrigin::root(),
                Some(d)
            ));
            let asset: AssetId = VAL.into();
            assert_eq!(
                crate::RegisteredAsset::<Runtime>::get(0, asset),
                Some(AssetKind::SidechainOwned)
            );
            let old = crate::RegisteredSidechainToken::<Runtime>::get(0, asset).unwrap();
            crate::RegisteredSidechainAsset::<Runtime>::remove(0, old);
            crate::RegisteredSidechainToken::<Runtime>::insert(0, asset, VAL_TOKEN);
            crate::RegisteredSidechainAsset::<Runtime>::insert(0, VAL_TOKEN, asset);
            assert_ok!(EthBridge::transfer_to_sidechain(who, asset, to, 100, 0));
            let (request, hash) = crate::tests::last_outgoing_request(0).unwrap();
            let OutgoingRequest::Transfer(t) = &request else {
                panic!("transfer")
            };
            let OutgoingRequestEncoded::Transfer(abi) =
                request.to_eth_abi_for_settlement(hash).unwrap()
            else {
                panic!("encoded transfer")
            };
            assert_eq!(abi.currency_id, CurrencyIdEncoded::TokenAddress(VAL_TOKEN));
            let sender = H160::from_slice(&account.encode()[..20]);
            assert_eq!(abi.raw, d.mint(VAL_TOKEN, abi.amount, to, hash, sender));
            assert_eq!(
                crate::OutgoingSigningDigests::<Runtime>::get(0, hash),
                Some(digest(&abi.raw))
            );
            assert_ne!(abi.raw, t.to_legacy_val_abi(hash).unwrap().raw);
            // A new actor hold must suppress delivery of a previously collected
            // executable package but preserve its separate historical evidence.
            let proof = crate::offchain::SignatureParams {
                v: 0,
                r: [3; 32],
                s: [4; 32],
            };
            crate::RequestApprovals::<Runtime>::mutate(0, hash, |votes| {
                votes.insert(proof.clone());
            });
            crate::RequestStatuses::<Runtime>::insert(
                0,
                hash,
                crate::requests::RequestStatus::ApprovalsReady,
            );
            assert_eq!(
                EthBridge::get_approved_requests(&[hash], Some(0))
                    .unwrap()
                    .len(),
                1
            );
            let blocked = common::recovery::attacker_registry_evm_key(&to.0);
            sp_io::storage::set(&blocked, &[1]);
            assert!(EthBridge::get_approved_requests(&[hash], None)
                .unwrap()
                .is_empty());
            assert_eq!(
                EthBridge::get_approvals(&[hash], Some(0)).unwrap(),
                vec![vec![proof]]
            );
            sp_io::storage::clear(&blocked);
            assert_ok!(EthBridge::set_val_master_domain(
                RuntimeOrigin::root(),
                Some(ValMasterDomain {
                    implementation: H160::repeat_byte(10),
                    ..d
                })
            ));
            assert!(request.to_eth_abi_for_settlement(hash).is_err());
        });
    }
}
