// This file is part of the SORA network and Polkaswap app.
// SPDX-License-Identifier: BSD-4-Clause

use crate::{
    BridgeAccount, BridgeContractAddress, BridgeSignatureVersion, BridgeSignatureVersions,
    BridgeStatus, BridgeStatuses, Config, PeerAccountId, PeerAddress, Peers, PendingPeer,
    RepairedPeerReferences,
};
use codec::{Decode, Encode};
use frame_support::{
    __private::log,
    storage::generator::StorageDoubleMap as _,
    traits::{Get, OnRuntimeUpgrade},
    weights::Weight,
};
use hex_literal::hex;
use sp_core::{H160, H256};
use sp_runtime::{traits::Zero, AccountId32};
use sp_std::{collections::btree_set::BTreeSet, marker::PhantomData, vec::Vec};

// The first two peers had neither binding at finalized block 28,480,344. The third
// peer's existing pair independently identifies the observed deployment.
const PEERS: [([u8; 32], H160); 3] = [
    (
        hex!("297c03e65c2930daa7c6067a2bb853819b61ed49b70de2f3219a2eb6ec0364aa"),
        H160(hex!("ef22d478a53bc8bbe854cef8ba2eb79c49a1a171")),
    ),
    (
        hex!("a3bcbf3044069ac13c30d662a204d8368c266e2f0e8cf603c7bfb2b7b5daae55"),
        H160(hex!("6c9e8391a0444c739e7e2edd37a2c6e3381b1cbf")),
    ),
    (
        hex!("614e20b93522be9874e48f1e18b9bf2dfd4cdc4dafc1887ca353d544c92526cc"),
        H160(hex!("6219d0ba6a0bafa69cd2b1b15633a3fd864dd371")),
    ),
];
const GENESIS: H256 = H256(hex!(
    "7e4e32d0feafd4f9c9414b0be86373f9a1efa904809b683453a9af6856d38ad5"
));
const BRIDGE: H160 = H160(hex!("313416870a4da6f12505a550b67bb73c8e21d5d3"));
const MULTISIG: [u8; 32] = hex!("54734f90f971a02c609b2d684e61b557cb8494021fd01de35d3cae2f0670cb9c");

/// A peer operation can prevent the live cutover roster from being snapshotted.
/// The retired VAL signatures for checkpoint-marked transfers use the historical
/// deployment identities independently confirmed by native approvals and Ethereum membership.
pub(crate) fn archived_val_roster<T: Config>(network: T::NetworkId) -> Option<BTreeSet<Vec<u8>>> {
    let genesis = frame_system::Pallet::<T>::block_hash(
        frame_system::pallet_prelude::BlockNumberFor::<T>::zero(),
    );
    (network == 0u32.into()
        && T::GetEthNetworkId::get() == network
        && genesis.encode() == GENESIS.as_bytes()
        && crate::Pallet::<T>::bridge_contract_address(network) == BRIDGE
        && crate::Pallet::<T>::val_master_contract_address() == crate::val_master::VAL_MASTER_PROXY
        && crate::Pallet::<T>::bridge_account(network).is_some_and(|who| who.encode() == MULTISIG))
    .then(|| PEERS.iter().map(|(id, _)| id.to_vec()).collect())
}

#[derive(Clone, Copy, Eq, PartialEq, Debug, Decode, Encode, scale_info::TypeInfo)]
pub enum Reference {
    /// The migration successfully incremented the FRAME counter.
    Held,
    /// The account had pre-existing consumers whose ownership was unknown.
    Unattributed,
    /// The peer was removed and the migration's increment was released.
    Released,
}

pub(crate) fn release_removed_peer<T: Config>(network: T::NetworkId, who: &T::AccountId) {
    if network != T::GetEthNetworkId::get()
        || !who.using_encoded(|id| PEERS[..2].iter().any(|(account, _)| id == account))
    {
        return;
    }
    if RepairedPeerReferences::<T>::get(network, who) == Some(Reference::Held) {
        frame_system::Pallet::<T>::dec_consumers(who);
        RepairedPeerReferences::<T>::insert(network, who, Reference::Released);
    }
}

pub struct RepairMainnetPeerBindings<T>(PhantomData<T>);

fn matches_value(key: &[u8], expected: &[u8]) -> bool {
    let mut raw = sp_std::vec![0; expected.len()];
    sp_io::storage::read(key, &mut raw, 0) == Some(expected.len() as u32) && raw == expected
}

// Check key and value bytes, including orphaned aliases and malformed values. Each
// prefix has exactly three admissible keys; the fourth next_key is the final boundary check.
fn matches_bindings(prefix: Vec<u8>, known: &[(Vec<u8>, Vec<u8>); 3]) -> bool {
    if sp_io::storage::exists(&prefix) {
        return false;
    }
    let mut cursor = prefix.clone();
    for _ in 0..=known.len() {
        let Some(key) = sp_io::storage::next_key(&cursor) else {
            return true;
        };
        if !key.starts_with(&prefix) {
            return true;
        }
        let Some((_, value)) = known.iter().find(|(expected, _)| *expected == key) else {
            return false;
        };
        if !matches_value(&key, value) {
            return false;
        }
        cursor = key;
    }
    false
}

impl<T: Config<NetworkId = u32, AccountId = AccountId32, Hash = H256>> OnRuntimeUpgrade
    for RepairMainnetPeerBindings<T>
{
    fn on_runtime_upgrade() -> Weight {
        let db = T::DbWeight::get();
        if T::GetEthNetworkId::get() != 0
            || frame_system::Pallet::<T>::block_hash(
                frame_system::pallet_prelude::BlockNumberFor::<T>::zero(),
            ) != GENESIS
        {
            return db.reads(1);
        }
        let identities = PEERS.map(|(id, address)| (AccountId32::new(id), address));
        if identities[..2]
            .iter()
            .all(|(id, _)| RepairedPeerReferences::<T>::contains_key(0, id))
        {
            return db.reads(3);
        }
        // Charge the fixed upper bound even on conflicts. No request/history scan is needed.
        let bound = db
            .reads_writes(42, 8)
            .saturating_add(Weight::from_parts(50_000_000, 128 * 1024));
        let bridge = AccountId32::new(MULTISIG);
        let peers = identities
            .iter()
            .map(|(id, _)| id.clone())
            .collect::<BTreeSet<_>>();
        let multisig = bridge_multisig::MultisigAccount::new(peers.iter().cloned().collect());
        if BridgeContractAddress::<T>::get(0) != BRIDGE
            || BridgeStatuses::<T>::get(0) != Some(BridgeStatus::Initialized)
            || BridgeSignatureVersions::<T>::get(0) != BridgeSignatureVersion::V3
            || BridgeAccount::<T>::get(0).as_ref() != Some(&bridge)
            || PendingPeer::<T>::contains_key(0)
            || !matches_value(&Peers::<T>::hashed_key_for(0), &peers.encode())
            || !matches_value(
                &bridge_multisig::Accounts::<T>::hashed_key_for(&bridge),
                &multisig.encode(),
            )
        {
            log::warn!(
                "Hashi mainnet peer binding repair deferred: deployment or membership changed"
            );
            return bound;
        }
        let forward = identities
            .each_ref()
            .map(|(id, address)| (PeerAddress::<T>::hashed_key_for(0, id), address.encode()));
        let reverse = identities
            .each_ref()
            .map(|(id, address)| (PeerAccountId::<T>::hashed_key_for(0, address), id.encode()));
        if !matches_bindings(PeerAddress::<T>::storage_double_map_final_key1(0), &forward)
            || !matches_bindings(
                PeerAccountId::<T>::storage_double_map_final_key1(0),
                &reverse,
            )
            || !sp_io::storage::exists(&forward[2].0)
            || !sp_io::storage::exists(&reverse[2].0)
        {
            log::warn!(
                "Hashi mainnet peer binding repair deferred: conflicting native address bindings"
            );
            return bound;
        }

        for (id, address) in &identities[..2] {
            if RepairedPeerReferences::<T>::contains_key(0, id) {
                continue;
            }
            let reference = if frame_system::Pallet::<T>::consumers(id) == 0 {
                // Zero proves the absence of any consumer. A missing provider must leave
                // both map entries and the ownership receipt untouched.
                if frame_system::Pallet::<T>::inc_consumers(id).is_err() {
                    log::warn!("Hashi mainnet peer binding repair deferred: consumer unavailable");
                    continue;
                }
                Reference::Held
            } else {
                // A positive aggregate can belong to any pallet. It cannot establish
                // either presence or absence of this bridge's legacy reference.
                log::warn!(
                    "Hashi mainnet peer binding repaired with unattributed pre-existing consumers"
                );
                Reference::Unattributed
            };
            if !PeerAddress::<T>::contains_key(0, id) {
                PeerAddress::<T>::insert(0, id, address);
            }
            if !PeerAccountId::<T>::contains_key(0, address) {
                PeerAccountId::<T>::insert(0, address, id);
            }
            RepairedPeerReferences::<T>::insert(0, id, reference);
        }
        bound
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::requests::OutgoingRemovePeer;
    use crate::tests::mock::Runtime;
    use sp_runtime::traits::Zero;

    fn fixture() -> [(AccountId32, H160); 3] {
        frame_system::Pallet::<Runtime>::set_block_number(1);
        frame_system::BlockHash::<Runtime>::insert(0, GENESIS);
        let identities = PEERS.map(|(id, address)| (AccountId32::new(id), address));
        let accounts: BTreeSet<_> = identities.iter().map(|(id, _)| id.clone()).collect();
        let bridge = AccountId32::new(MULTISIG);
        BridgeContractAddress::<Runtime>::insert(0, BRIDGE);
        BridgeStatuses::<Runtime>::insert(0, BridgeStatus::Initialized);
        BridgeSignatureVersions::<Runtime>::insert(0, BridgeSignatureVersion::V3);
        BridgeAccount::<Runtime>::insert(0, &bridge);
        Peers::<Runtime>::insert(0, &accounts);
        bridge_multisig::Accounts::<Runtime>::insert(
            &bridge,
            bridge_multisig::MultisigAccount::new(accounts.into_iter().collect()),
        );
        for (id, _) in &identities {
            frame_system::Pallet::<Runtime>::inc_providers(id);
        }
        let (id, address) = &identities[2];
        PeerAddress::<Runtime>::insert(0, id, address);
        PeerAccountId::<Runtime>::insert(0, address, id);
        frame_system::Pallet::<Runtime>::inc_consumers(id).unwrap();
        identities
    }

    #[test]
    fn observed_public_keys_bind_both_chains() {
        let public_keys = [
            hex!("02aadf7d2aa0d424cd60d6b384647f48e8d00610a631079fa33c1da0d712a71b1d"),
            hex!("024f206cdff359d50597b3fd41fd17a1b585c7914037eedbd8e4a0d3f213a8ab33"),
            hex!("026c0d70580c2f781ab1528c8117af852508839c1bfce3f219ec03c483e9c292e6"),
        ];
        for (key, (account, address)) in public_keys.iter().zip(PEERS) {
            assert_eq!(sp_io::hashing::blake2_256(key), account);
            let public = secp256k1::PublicKey::parse_compressed(key).unwrap();
            assert_eq!(common::eth::public_key_to_eth_address(&public), address);
        }
    }

    #[test]
    fn repairs_only_proven_missing_rows_and_releases_only_tagged_consumer() {
        sp_io::TestExternalities::default().execute_with(|| {
            let ids = fixture();
            let (id, address) = &ids[0];
            // A separately repaired half is compatible and must be preserved.
            PeerAddress::<Runtime>::insert(0, id, address);
            for _ in 0..2 {
                RepairMainnetPeerBindings::<Runtime>::on_runtime_upgrade();
            }
            for (i, (id, address)) in ids.iter().enumerate() {
                assert_eq!(PeerAddress::<Runtime>::get(0, id), *address);
                assert_eq!(PeerAccountId::<Runtime>::get(0, address).as_ref(), Some(id));
                assert_eq!(frame_system::Pallet::<Runtime>::consumers(id), 1);
                assert_eq!(
                    RepairedPeerReferences::<Runtime>::get(0, id),
                    (i < 2).then_some(Reference::Held)
                );
            }
            // Native removal requires more than MIN_PEERS, so first model two later additions.
            for byte in [85u8, 86] {
                let added = AccountId32::new([byte; 32]);
                Peers::<Runtime>::mutate(0, |members| members.insert(added.clone()));
                bridge_multisig::Accounts::<Runtime>::mutate(
                    AccountId32::new(MULTISIG),
                    |account| {
                        let members = &mut account.as_mut().unwrap().signatories;
                        members.push(added);
                        members.sort();
                    },
                );
            }
            // Preserve a subsequently acquired reference on removal and on retry.
            frame_system::Pallet::<Runtime>::inc_consumers(id).unwrap();
            let remove = OutgoingRemovePeer::<Runtime> {
                author: id.clone(),
                peer_account_id: id.clone(),
                peer_address: *address,
                nonce: Zero::zero(),
                network_id: 0,
                timepoint: Default::default(),
                compat_hash: None,
            };
            remove.finalize().unwrap();
            release_removed_peer::<Runtime>(0, id);
            RepairMainnetPeerBindings::<Runtime>::on_runtime_upgrade();
            assert_eq!(
                RepairedPeerReferences::<Runtime>::get(0, id),
                Some(Reference::Released)
            );
            assert_eq!(frame_system::Pallet::<Runtime>::consumers(id), 1);
            assert!(!PeerAddress::<Runtime>::contains_key(0, id));
        });
    }

    #[test]
    fn ambiguous_positive_consumers_are_neither_adopted_nor_released() {
        sp_io::TestExternalities::default().execute_with(|| {
            let ids = fixture();
            let (id, address) = &ids[0];
            frame_system::Pallet::<Runtime>::inc_consumers(id).unwrap();
            RepairMainnetPeerBindings::<Runtime>::on_runtime_upgrade();
            release_removed_peer::<Runtime>(0, id);
            assert_eq!(PeerAccountId::<Runtime>::get(0, address).as_ref(), Some(id));
            assert_eq!(
                RepairedPeerReferences::<Runtime>::get(0, id),
                Some(Reference::Unattributed)
            );
            assert_eq!(frame_system::Pallet::<Runtime>::consumers(id), 1);
            assert_eq!(
                RepairedPeerReferences::<Runtime>::get(0, &ids[1].0),
                Some(Reference::Held)
            );
        });
    }

    #[test]
    fn conflicts_stale_membership_and_missing_provider_cannot_create_a_hold() {
        sp_io::TestExternalities::default().execute_with(|| {
            let ids = fixture();
            let (id, address) = &ids[0];
            let none = || {
                assert!(!PeerAddress::<Runtime>::contains_key(0, id));
                assert!(!RepairedPeerReferences::<Runtime>::contains_key(0, id));
                assert_eq!(frame_system::Pallet::<Runtime>::consumers(id), 0);
            };
            frame_system::BlockHash::<Runtime>::insert(0, H256::repeat_byte(55));
            RepairMainnetPeerBindings::<Runtime>::on_runtime_upgrade();
            none();
            frame_system::BlockHash::<Runtime>::insert(0, GENESIS);
            let outside = AccountId32::new([87; 32]);
            PeerAccountId::<Runtime>::insert(0, address, &outside);
            RepairMainnetPeerBindings::<Runtime>::on_runtime_upgrade();
            none();
            assert_eq!(
                PeerAccountId::<Runtime>::take(0, address),
                Some(outside.clone())
            );
            PeerAddress::<Runtime>::insert(0, &outside, address);
            RepairMainnetPeerBindings::<Runtime>::on_runtime_upgrade();
            none();
            PeerAddress::<Runtime>::remove(0, &outside);
            PendingPeer::<Runtime>::insert(0, &outside);
            RepairMainnetPeerBindings::<Runtime>::on_runtime_upgrade();
            none();
            PendingPeer::<Runtime>::remove(0);
            frame_system::Pallet::<Runtime>::dec_providers(id).unwrap();
            RepairMainnetPeerBindings::<Runtime>::on_runtime_upgrade();
            none();
            assert!(!PeerAccountId::<Runtime>::contains_key(0, address));
        });
    }
}
