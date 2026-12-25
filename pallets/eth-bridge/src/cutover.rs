//! One-shot classification of the Ethereum queue present at the signing-domain cutover.
use super::*;
use codec::{MaxEncodedLen, MemTrackingInput};
use frame_support::{
    migrations::{MigrationId, SteppedMigration, SteppedMigrationError},
    pallet_prelude::{ConstU32, ValueQuery},
    traits::OnRuntimeUpgrade,
    weights::WeightMeter,
    BoundedVec,
};
use orml_traits::MultiReservableCurrency;
use sp_runtime::{
    traits::{Bounded, CheckedAdd, CheckedSub, Zero},
    AccountId32,
};
use sp_std::collections::btree_map::BTreeMap;

const MAX_QUEUE: u32 = 2048;
const MAX_REQUEST: usize = 8192;
pub(crate) const MAX_METADATA: usize = 8192;
// Resumable discovery of an in-flight peer change whose legs already left the queue,
// newest authority rows first. Every row read is charged a full operational envelope,
// so each step examines a few rows. The search stops at the newest peer change, so
// it costs as many steps as the pair is deep (seven for the 41 rows on mainnet at
// 4.8.19), and it covers the whole index spec 142 retains for one account.
const PEER_SEARCH_PER_STEP: u32 = 6;
const PEER_SEARCH_DEPTH: u32 = 2048;
// One `AccountRequests` row: SCALE `(u32, H256)`.
const ACCOUNT_REQUEST_ROW: u32 = 36;
type Snapshot = BoundedVec<H256, ConstU32<MAX_QUEUE>>;

#[frame_support::storage_alias]
type HashiCutoverSnapshot<T: Config> = StorageValue<Pallet<T>, Snapshot>;
#[frame_support::storage_alias]
type HashiCutoverStarted<T: Config> = StorageValue<Pallet<T>, ()>;
#[frame_support::storage_alias]
type HashiCutoverUnreadable<T: Config> = StorageValue<Pallet<T>, ()>;

// Populated only by inventorying the immutable, bounded snapshot. At most one
// distinct 32-byte asset per slot, and one possible peer operation per network.
#[derive(Default, Encode, Decode)]
struct Inventory {
    reserved: BTreeMap<H256, Balance>,
    unknown: bool,
    primary: Option<H256>,
    peer_conflict: bool,
}
#[frame_support::storage_alias]
type HashiCutoverInventory<T: Config> = StorageValue<Pallet<T>, Inventory, ValueQuery>;

fn read<D: Decode + Encode>(key: &[u8], limit: usize) -> Result<Option<D>, ()> {
    let Some(size) = sp_io::storage::read(key, &mut [], 0) else {
        return Ok(None);
    };
    if size as usize > limit {
        return Err(());
    }
    let mut bytes = vec![0; size as usize];
    if sp_io::storage::read(key, &mut bytes, 0) != Some(size) {
        return Err(());
    }
    let mut input = bytes.as_slice();
    let value = D::decode(&mut MemTrackingInput::new(
        &mut input,
        limit.saturating_mul(8).saturating_add(1024),
    ))
    .map_err(|_| ())?;
    if !input.is_empty() {
        return Err(());
    }
    // In particular, SCALE collections must not conceal duplicates or reordered keys.
    (value.encode() == bytes).then_some(Some(value)).ok_or(())
}

pub struct SnapshotPendingHashi<T>(PhantomData<T>);
pub struct MigratePendingHashi<T>(PhantomData<T>);

impl<T: Config<NetworkId = u32, AccountId = AccountId32, Hash = H256>> OnRuntimeUpgrade
    for SnapshotPendingHashi<T>
{
    fn on_runtime_upgrade() -> Weight {
        let db = T::DbWeight::get();
        if T::GetEthNetworkId::get() != 0
            || frame_system::Pallet::<T>::block_hash(
                frame_system::pallet_prelude::BlockNumberFor::<T>::zero(),
            ) != H256(common::recovery::GENESIS_HASH)
            || HashiCutoverStarted::<T>::exists()
        {
            return db.reads(2).saturating_add(Weight::from_parts(0, 8192));
        }
        let envelope = u64::from(
            *T::BlockLength::get()
                .max
                .get(frame_support::dispatch::DispatchClass::Operational),
        );
        // Charge the optional legacy peer roster as well as the captured queue.
        // Both the native set and bridge multisig are size-checked before decoding.
        let weight = Pallet::<T>::approval_message_weight(envelope)
            .saturating_mul(3)
            .saturating_add(bridge_types::recovery::completion_weight::<T>(1))
            .saturating_add(db.reads_writes(20 + 4 * MAX_PEERS as u64, 5))
            .saturating_add(Weight::from_parts(
                160_000_000,
                160 * 1024 + 2 * MAX_PEERS as u64 * 4096,
            ));
        HashiCutoverStarted::<T>::put(());
        Self::capture_legacy_roster();
        let snapshot = read::<Snapshot>(
            &RequestsQueue::<T>::hashed_key_for(0),
            5 + MAX_QUEUE as usize * 32,
        );
        match snapshot {
            Ok(entries)
                if entries.as_ref().is_none_or(|q| {
                    q.len() <= T::MaxRequestsPerQueue::get() as usize
                        && q.iter().collect::<BTreeSet<_>>().len() == q.len()
                }) =>
            {
                if let Some(q) = entries.filter(|q| !q.is_empty()) {
                    HashiCutoverSnapshot::<T>::put(q)
                } else if PendingPeer::<T>::contains_key(0) {
                    // A peer change approved before the cutover may still await its
                    // Ethereum acknowledgement with neither leg queued. An empty
                    // snapshot runs only the peer phase, which can bind that pair.
                    HashiCutoverSnapshot::<T>::put(Snapshot::default())
                }
            }
            _ => Self::unreadable(),
        }
        weight
    }
}
impl<T: Config<NetworkId = u32, AccountId = AccountId32, Hash = H256>> SnapshotPendingHashi<T> {
    fn capture_legacy_roster() {
        if !LegacyValApprovalPeers::<T>::exists() && !recovery::recovery_in_progress() {
            if let Ok(roster) = Self::legacy_roster() {
                LegacyValApprovalPeers::<T>::put(roster)
            }
        }
    }

    fn legacy_roster() -> Result<BTreeSet<AccountId32>, ()> {
        if ValMasterContractAddress::<T>::get() != crate::val_master::VAL_MASTER_PROXY
            || PendingPeer::<T>::contains_key(0)
            || read::<EthPeersSync>(&PendingEthPeersSync::<T>::hashed_key(), 3)?
                .is_some_and(|s| s != EthPeersSync::default())
            || PendingPeerOperation::<T>::contains_key(0, false)
            || PendingPeerOperation::<T>::contains_key(0, true)
        {
            return Err(());
        }
        let bridge = read::<AccountId32>(&BridgeAccount::<T>::hashed_key_for(0), 32)?.ok_or(())?;
        let peers =
            read::<BTreeSet<AccountId32>>(&Peers::<T>::hashed_key_for(0), 5 + 32 * MAX_PEERS)?
                .ok_or(())?;
        let multisig = read::<bridge_multisig::MultisigAccount<AccountId32>>(
            &bridge_multisig::Accounts::<T>::hashed_key_for(&bridge),
            16 + 32 * MAX_PEERS,
        )?
        .ok_or(())?;
        if peers.is_empty()
            || peers.len() > MAX_PEERS
            || !peers.iter().eq(multisig.signatories.iter())
        {
            return Err(());
        }
        for peer in &peers {
            let address = read::<H160>(&PeerAddress::<T>::hashed_key_for(0, peer), 20)?.ok_or(())?;
            if address.is_zero()
                || read::<AccountId32>(&PeerAccountId::<T>::hashed_key_for(0, address), 32)?
                    .as_ref()
                    != Some(peer)
            {
                return Err(());
            }
        }
        Ok(peers)
    }
}
impl<T: Config> SnapshotPendingHashi<T> {
    fn unreadable() {
        HashiCutoverUnreadable::<T>::put(());
        Pallet::<T>::deposit_event(Event::<T>::CutoverQueueUnreadable);
    }
}

#[derive(Clone, Copy, Encode, Decode, MaxEncodedLen, PartialEq, Eq, Debug)]
pub enum Phase {
    Inventory(u16),
    Peers,
    Apply(u16),
    /// Authority index rows already examined while looking for an unqueued peer change,
    /// and the index length seen when the search began.
    PeerSearch(u32, u32),
}

enum Disposition {
    ExistingQuorum,
    Bind([u8; 32]),
    ReservedVal(Balance),
}

type MainnetAccount = AccountId32;

impl<T: Config<NetworkId = u32, AccountId = MainnetAccount, Hash = H256>> MigratePendingHashi<T> {
    fn entry(hash: H256) -> Result<OffchainRequest<T>, ()> {
        let entry =
            read::<OffchainRequest<T>>(&Requests::<T>::hashed_key_for(0, hash), MAX_REQUEST)?
                .ok_or(())?;
        if entry.hash() != hash || entry.network_id() != 0 {
            return Err(());
        }
        let actual = match &entry {
            OffchainRequest::Outgoing(r, _) => OffchainRequest::outgoing(r.clone()).hash(),
            OffchainRequest::Incoming(r, _) => OffchainRequest::incoming(r.clone()).hash(),
            OffchainRequest::LoadIncoming(_) => hash,
        };
        if actual != hash {
            return Err(());
        }
        Ok(entry)
    }
    fn outgoing(hash: H256) -> Result<Option<OutgoingRequest<T>>, ()> {
        Ok(Self::entry(hash)?.into_outgoing().map(|(r, _)| r))
    }

    fn primary_hash(request: &OutgoingRequest<T>, hash: H256) -> Result<Option<H256>, ()> {
        Ok(Some(match request {
            OutgoingRequest::AddPeer(_) | OutgoingRequest::RemovePeer(_) => hash,
            OutgoingRequest::AddPeerCompat(r) => {
                OffchainRequest::<T>::outgoing(OutgoingRequest::AddPeer(OutgoingAddPeer {
                    author: r.author.clone(),
                    peer_address: r.peer_address,
                    peer_account_id: r.peer_account_id.clone(),
                    nonce: r
                        .nonce
                        .checked_sub(&One::one())
                        .unwrap_or_else(Bounded::max_value),
                    network_id: 0,
                    timepoint: r.timepoint,
                }))
                .hash()
            }
            OutgoingRequest::RemovePeerCompat(r) => {
                OffchainRequest::<T>::outgoing(OutgoingRequest::RemovePeer(OutgoingRemovePeer {
                    author: r.author.clone(),
                    peer_address: r.peer_address,
                    peer_account_id: r.peer_account_id.clone(),
                    nonce: r.nonce.checked_add(&One::one()).unwrap_or_else(Zero::zero),
                    network_id: 0,
                    timepoint: r.timepoint,
                    compat_hash: Some(hash),
                }))
                .hash()
            }
            _ => return Ok(None),
        }))
    }

    fn inspect(inventory: &mut Inventory, hash: H256) {
        let request = match Self::entry(hash) {
            Ok(r) => r,
            Err(()) => {
                inventory.unknown = true;
                return;
            }
        };
        // Both directions use the same asset reserve on the same bridge account.
        // Include held incoming owned-asset claims before attributing any funds.
        let exposure = match &request {
            OffchainRequest::Outgoing(OutgoingRequest::Transfer(r), _) => {
                Some((r.asset_id, r.amount))
            }
            OffchainRequest::Incoming(IncomingRequest::Transfer(r), _)
                if r.asset_kind.is_owned() =>
            {
                Some((r.asset_id, r.amount))
            }
            _ => None,
        };
        if let Some((asset, amount)) = exposure {
            let total = inventory.reserved.entry(asset.into()).or_default();
            match total.checked_add(amount) {
                Some(v) => *total = v,
                None => inventory.unknown = true,
            }
        }
        let OffchainRequest::Outgoing(request, _) = request else {
            return;
        };
        match Self::primary_hash(&request, hash) {
            Ok(None) => (),
            Ok(Some(h)) if inventory.primary.is_none_or(|old| old == h) => {
                inventory.primary = Some(h)
            }
            _ => inventory.peer_conflict = true,
        }
    }

    fn eligible_actor(request: &OutgoingRequest<T>, hash: H256) -> bool {
        use common::recovery::{
            attacker_registry_account_key, attacker_registry_evm_key, ATTACKER_ACCOUNT,
            ATTACKER_EVM,
        };
        let blocked_account = |a: &AccountId32| {
            <AccountId32 as AsRef<[u8; 32]>>::as_ref(a) == &ATTACKER_ACCOUNT
                || sp_io::storage::exists(&attacker_registry_account_key(a.as_ref()))
        };
        let blocked_address = |a: H160| {
            a.0 == ATTACKER_EVM || sp_io::storage::exists(&attacker_registry_evm_key(&a.0))
        };
        if recovery::ensure_outgoing_active::<T>(0, hash).is_err()
            || blocked_account(request.author())
        {
            return false;
        }
        match request {
            OutgoingRequest::Transfer(r) => !blocked_address(r.to),
            OutgoingRequest::AddToken(r) => !blocked_address(r.token_address),
            OutgoingRequest::Migrate(r) => !blocked_address(r.new_contract_address),
            OutgoingRequest::AddPeer(r) => {
                !blocked_account(&r.peer_account_id) && !blocked_address(r.peer_address)
            }
            OutgoingRequest::RemovePeer(r) => {
                !blocked_account(&r.peer_account_id) && !blocked_address(r.peer_address)
            }
            OutgoingRequest::AddPeerCompat(r) => {
                !blocked_account(&r.peer_account_id) && !blocked_address(r.peer_address)
            }
            OutgoingRequest::RemovePeerCompat(r) => {
                !blocked_account(&r.peer_account_id) && !blocked_address(r.peer_address)
            }
            _ => true,
        }
    }

    fn supports_encoding(request: &OutgoingRequest<T>) -> bool {
        let asset = match request {
            OutgoingRequest::AddAsset(r) => r.asset_id,
            OutgoingRequest::Transfer(r)
                if RegisteredSidechainToken::<T>::contains_key(0, r.asset_id) =>
            {
                r.asset_id
            }
            _ => return true,
        };
        sp_io::storage::read(
            &assets::AssetInfosV2::<T>::hashed_key_for(asset),
            &mut [],
            0,
        )
        .is_some_and(|n| n as usize <= MAX_METADATA)
    }

    fn approvals(hash: H256, raw: &[u8]) -> Result<BTreeSet<AccountId32>, ()> {
        let signatures = read::<BTreeSet<SignatureParams>>(
            &RequestApprovals::<T>::hashed_key_for(0, hash),
            5 + MAX_PEERS * 65,
        )?
        .unwrap_or_default();
        let recorded = read::<BTreeSet<AccountId32>>(
            &RequestApprovers::<T>::hashed_key_for(0, hash),
            5 + MAX_PEERS * 32,
        )?
        .unwrap_or_default();
        let peers =
            read::<BTreeSet<AccountId32>>(&Peers::<T>::hashed_key_for(0), 5 + MAX_PEERS * 32)?
                .ok_or(())?;
        if peers.is_empty()
            || peers.len() > MAX_PEERS
            || signatures.len() != recorded.len()
            || !recorded.is_subset(&peers)
        {
            return Err(());
        }
        let digest = common::eth::prepare_message(raw);
        let mut verified = BTreeSet::new();
        for sig in signatures {
            if sig.v > 1 || !sig.has_low_s() {
                return Err(());
            }
            let mut bytes = [0u8; 65];
            bytes[..32].copy_from_slice(&sig.r);
            bytes[32..64].copy_from_slice(&sig.s);
            bytes[64] = sig.v;
            secp256k1::Signature::parse_standard_slice(&bytes[..64]).map_err(|_| ())?;
            let point = sp_io::crypto::secp256k1_ecdsa_recover(&bytes, &digest.serialize())
                .map_err(|_| ())?;
            let mut compressed = [0u8; 33];
            compressed[0] = 2 | (point[63] & 1);
            compressed[1..].copy_from_slice(&point[..32]);
            let id = sp_runtime::MultiSigner::Ecdsa(sp_core::ecdsa::Public::from_raw(compressed))
                .into_account();
            let address = H160::from_slice(&sp_io::hashing::keccak_256(&point)[12..]);
            // The native peer set predates the optional address mappings. Where
            // present, require both directions to identify this exact public key.
            let forward = read::<H160>(&PeerAddress::<T>::hashed_key_for(0, &id), 20)?;
            let reverse = read::<AccountId32>(&PeerAccountId::<T>::hashed_key_for(0, address), 32)?;
            if (forward.is_some() || reverse.is_some())
                && (forward != Some(address) || reverse.as_ref() != Some(&id))
            {
                return Err(());
            }
            if !recorded.contains(&id) || !verified.insert(id) {
                return Err(());
            }
        }
        Ok(verified)
    }

    fn held(hash: H256) {
        let reason: DispatchError = Error::<T>::CutoverReconciliationRequired.into();
        RequestStatuses::<T>::insert(0, hash, RequestStatus::Broken(reason, reason));
        AwaitingReconciliation::<T>::insert(0, hash, ());
        Pallet::<T>::remove_request_from_queue(0, &hash);
        Pallet::<T>::deposit_event(Event::<T>::CutoverRequestHeld(hash));
    }

    fn classify(inventory: &Inventory, unexpected_queue_entries: bool, hash: H256) {
        if RequestStatuses::<T>::get(0, hash) != Some(RequestStatus::Pending)
            || OutgoingSigningDigests::<T>::contains_key(0, hash)
            || AwaitingReconciliation::<T>::contains_key(0, hash)
            || recovery::ensure_outgoing_active::<T>(0, hash).is_err()
        {
            return;
        }
        let request = match Self::outgoing(hash) {
            Ok(Some(r)) => r,
            Ok(None) => return,
            Err(()) => {
                // Only a positively identified outgoing row can leave this queue.
                let mut tag = [255u8];
                if sp_io::storage::read(&Requests::<T>::hashed_key_for(0, hash), &mut tag, 0)
                    .is_some_and(|n| n > 0 && tag[0] == 0)
                {
                    Self::held(hash);
                }
                return;
            }
        };
        if !Self::eligible_actor(&request, hash) {
            // Direct request markers were handled above. A traced endpoint also
            // prevents existing approvals from being finalized automatically.
            Self::held(hash);
            return;
        }
        let authorized = || -> Result<Disposition, ()> {
            if !matches!(request, OutgoingRequest::Transfer(_))
                && AuthorityAccount::<T>::get().as_ref() != Some(request.author())
            {
                return Err(());
            }
            if let Some(primary) = Self::primary_hash(&request, hash)? {
                // Until the exact paired operation was established, even an otherwise
                // complete quorum must not mutate the current rotation.
                if inventory.unknown
                    || inventory.peer_conflict
                    || inventory.primary != Some(primary)
                    || PendingPeerOperation::<T>::get(0, hash != primary)
                        .is_none_or(|op| op.0 != hash)
                {
                    return Err(());
                }
            }
            if Pallet::<T>::is_decommissioned_legacy_ethereum_xor_outgoing_transfer_request(
                0, &hash,
            ) {
                return Err(());
            }
            if !Self::supports_encoding(&request) {
                return Err(());
            }
            if let OutgoingRequest::Transfer(r) = &request {
                let bridge = BridgeAccount::<T>::get(0).ok_or(())?;
                let total = inventory
                    .reserved
                    .get(&r.asset_id.into())
                    .copied()
                    .ok_or(())?;
                if inventory.unknown
                    || unexpected_queue_entries
                    || total
                        > <T as assets::Config>::Currency::reserved_balance(r.asset_id, &bridge)
                {
                    return Err(());
                }
            }
            let old = request.to_eth_abi(hash).map_err(|_| ())?;
            let signers = Self::approvals(hash, old.as_raw())?;
            if Pallet::<T>::has_current_approval_quorum(0, &request, &signers).map_err(|_| ())? {
                return Ok(Disposition::ExistingQuorum);
            }
            if let OutgoingRequest::Transfer(r) = &request {
                if r.uses_legacy_master_contract_path() {
                    let token = crate::val_master::VAL_TOKEN;
                    if ValMasterContractAddress::<T>::get() != crate::val_master::VAL_MASTER_PROXY
                        || r.to.is_zero()
                        || r.amount == 0
                        || BridgeStatuses::<T>::get(0) != Some(BridgeStatus::Initialized)
                        || BridgeSignatureVersions::<T>::get(0) != BridgeSignatureVersion::V3
                        || RegisteredAsset::<T>::get(0, r.asset_id)
                            != Some(AssetKind::SidechainOwned)
                        || RegisteredSidechainToken::<T>::get(0, r.asset_id) != Some(token)
                        || RegisteredSidechainAsset::<T>::get(0, token) != Some(r.asset_id)
                        || !SidechainAssetPrecision::<T>::contains_key(0, r.asset_id)
                        || r.to_legacy_val_abi(hash).map_err(|_| ())?.raw != old.as_raw()
                    {
                        return Err(());
                    }
                    r.validate().map_err(|_| ())?;
                    return Ok(Disposition::ReservedVal(r.amount));
                }
            }
            // A newly installed VAL master never authorizes old master-domain work.
            if request.requires_val_master_domain() {
                return Err(());
            }
            Pallet::<T>::ensure_new_approval_allowed(&request, hash).map_err(|_| ())?;
            let digest = Pallet::<T>::registration_digest(&request, hash, false).map_err(|_| ())?;
            if common::eth::prepare_message(old.as_raw()).serialize() != digest {
                return Err(());
            }
            Ok(Disposition::Bind(digest))
        };
        match authorized() {
            Ok(Disposition::Bind(digest)) => OutgoingSigningDigests::<T>::insert(0, hash, digest),
            Ok(Disposition::ExistingQuorum) => (),
            Ok(Disposition::ReservedVal(amount)) => {
                Self::held(hash);
                ReservedValCutover::<T>::insert(0, hash, amount);
            }
            Err(()) => Self::held(hash),
        }
    }

    /// Identify the exact legacy pair for `primary`: the expected compat leg and its hash,
    /// the pending subject, its Ethereum address and the direction. Fails unless the stored
    /// legs, the authority, the pending subject and any existing address bindings agree.
    #[allow(clippy::type_complexity)]
    fn pair_identity(
        primary: H256,
    ) -> Result<
        (
            OutgoingRequest<T>,
            OutgoingRequest<T>,
            H256,
            AccountId32,
            H160,
            bool,
        ),
        (),
    > {
        let request = Self::outgoing(primary)?.ok_or(())?;
        if AuthorityAccount::<T>::get().as_ref() != Some(request.author()) {
            return Err(());
        }
        let (expected, subject, address, add) = match &request {
            OutgoingRequest::AddPeer(r) => (
                OutgoingRequest::AddPeerCompat(OutgoingAddPeerCompat {
                    author: r.author.clone(),
                    peer_account_id: r.peer_account_id.clone(),
                    peer_address: r.peer_address,
                    nonce: r.nonce.checked_add(&One::one()).unwrap_or_else(Zero::zero),
                    network_id: 0,
                    timepoint: r.timepoint,
                }),
                &r.peer_account_id,
                r.peer_address,
                true,
            ),
            OutgoingRequest::RemovePeer(r) => (
                OutgoingRequest::RemovePeerCompat(OutgoingRemovePeerCompat {
                    author: r.author.clone(),
                    peer_account_id: r.peer_account_id.clone(),
                    peer_address: r.peer_address,
                    nonce: r
                        .nonce
                        .checked_sub(&One::one())
                        .unwrap_or_else(Bounded::max_value),
                    network_id: 0,
                    timepoint: r.timepoint,
                }),
                &r.peer_account_id,
                r.peer_address,
                false,
            ),
            _ => return Err(()),
        };
        let compat = OffchainRequest::outgoing(expected.clone()).hash();
        if PendingPeer::<T>::get(0).as_ref() != Some(subject)
            || matches!(&request,OutgoingRequest::RemovePeer(r) if r.compat_hash!=Some(compat))
            || !Self::outgoing(compat)?.is_some_and(|r| r.encode() == expected.encode())
            || !Self::eligible_actor(&request, primary)
            || !Self::eligible_actor(&expected, compat)
            || address.is_zero()
        {
            return Err(());
        }
        let forward = read::<H160>(&PeerAddress::<T>::hashed_key_for(0, subject), 20)?;
        let reverse = read::<AccountId32>(&PeerAccountId::<T>::hashed_key_for(0, address), 32)?;
        if forward.is_some_and(|a| a != address) || reverse.as_ref().is_some_and(|a| a != subject) {
            return Err(());
        }
        let subject = subject.clone();
        Ok((request, expected, compat, subject, address, add))
    }

    /// Up to `count` rows of `who`'s request index, newest first, after skipping the
    /// `skip` newest, and the total row count. Rows have a fixed SCALE size, so only the
    /// needed tail is copied out; an index of any length is accepted.
    fn authority_rows(
        who: &AccountId32,
        skip: u32,
        count: u32,
    ) -> Result<(Vec<(u32, H256)>, u32), ()> {
        let key = AccountRequests::<T>::hashed_key_for(who);
        let mut header = [0u8; 5];
        let Some(size) = sp_io::storage::read(&key, &mut header, 0) else {
            return Ok((Vec::new(), 0));
        };
        let available = &header[..(size as usize).min(header.len())];
        let mut input = available;
        let len = codec::Compact::<u32>::decode(&mut input).map_err(|_| ())?.0;
        let prefix = (available.len() - input.len()) as u64;
        if u64::from(size) != prefix + u64::from(ACCOUNT_REQUEST_ROW) * u64::from(len) {
            return Err(());
        }
        let end = len.saturating_sub(skip);
        let start = end.saturating_sub(count);
        let mut rows = vec![0u8; ((end - start) * ACCOUNT_REQUEST_ROW) as usize];
        if !rows.is_empty() {
            let offset = prefix as u32 + start * ACCOUNT_REQUEST_ROW;
            if sp_io::storage::read(&key, &mut rows, offset) != Some(size - offset) {
                return Err(());
            }
        }
        let mut out = Vec::with_capacity(rows.len() / ACCOUNT_REQUEST_ROW as usize);
        for row in rows.chunks_exact(ACCOUNT_REQUEST_ROW as usize).rev() {
            let mut network = [0u8; 4];
            network.copy_from_slice(&row[..4]);
            out.push((u32::from_le_bytes(network), H256::from_slice(&row[4..])));
        }
        Ok((out, len))
    }

    /// One step of the search for an in-flight legacy peer change with neither leg
    /// queued, for example when both legs already collected their approvals under the
    /// previous runtime and the Ethereum acknowledgement is still outstanding. Spec 142
    /// kept no reference from `PendingPeer` to its requests, so the change is found in
    /// the authority's request index, newest first: every Ethereum peer change is
    /// authored by the authority, and no second one can be registered while one is
    /// pending, so the newest peer-change row is the in-flight change.
    /// `Ok(Some((n, length)))` continues after `n` examined rows of an index of `length`
    /// rows, `Ok(None)` means the pair was bound, and `Err` leaves the change for
    /// reconciliation.
    fn search_unqueued_peer_pair(examined: u32, length: u32) -> Result<Option<(u32, u32)>, ()> {
        let authority = AuthorityAccount::<T>::get().ok_or(())?;
        let count = PEER_SEARCH_PER_STEP.min(PEER_SEARCH_DEPTH.saturating_sub(examined));
        let (rows, total) = Self::authority_rows(&authority, examined, count)?;
        // Offsets count from the newest row, so the index must stay fixed across steps.
        // Signed extrinsics are excluded while migrations run; refuse if it moved anyway.
        if examined != 0 && total != length {
            return Err(());
        }
        for (network, hash) in &rows {
            if *network != 0 {
                continue;
            }
            // A pruned row cannot be the pending change, and no peer-change request is
            // larger than the decoding bound. A malformed row within it could hide it.
            match sp_io::storage::read(&Requests::<T>::hashed_key_for(0, hash), &mut [], 0) {
                None => continue,
                Some(size) if size as usize > MAX_REQUEST => continue,
                Some(_) => (),
            }
            if let Some(OutgoingRequest::AddPeer(_) | OutgoingRequest::RemovePeer(_)) =
                Self::outgoing(*hash)?
            {
                Self::bind_unqueued_peer_pair(*hash)?;
                return Ok(None);
            }
        }
        let next = examined.saturating_add(rows.len() as u32);
        if rows.is_empty() || next >= total || next >= PEER_SEARCH_DEPTH {
            return Err(());
        }
        Ok(Some((next, total)))
    }

    /// Record the exact unqueued legacy pair for `primary`, as `peer_pair`'s signed branch
    /// does. Only bookkeeping is restored; each leg's Ethereum acknowledgement or a
    /// governed rebind still has to supply its own exact-operation evidence.
    fn bind_unqueued_peer_pair(primary: H256) -> Result<(), ()> {
        let (request, expected, compat, _, address, add) = Self::pair_identity(primary)?;
        // A spec-142 readiness flag records that some ChangePeers receipt was imported,
        // which cannot be attributed to this exact operation: keep such a change held.
        if !Self::unqueued_pair_bindable()? {
            return Err(());
        }
        let live = read::<Snapshot>(
            &RequestsQueue::<T>::hashed_key_for(0),
            5 + MAX_QUEUE as usize * 32,
        )?
        .unwrap_or_default();
        for (hash, body) in [(primary, &request), (compat, &expected)] {
            // ApprovalsReady: the previous runtime accepted a quorum, so the approvals
            // may already be public. Done: spec 142 confirmed this exact request as used
            // on Ethereum (MarkAsDone). Anything else stays for reconciliation.
            if live.contains(&hash)
                || OutgoingSigningDigests::<T>::contains_key(0, hash)
                || ValMasterRequestEpoch::<T>::contains_key(hash)
                || AwaitingReconciliation::<T>::contains_key(0, hash)
                || !matches!(
                    RequestStatuses::<T>::get(0, hash),
                    Some(RequestStatus::ApprovalsReady | RequestStatus::Done)
                )
            {
                return Err(());
            }
            // Surviving approvals must verify against the preimage they were signed over.
            Self::legacy_approvals(body, hash)?;
        }
        LegacyValRotationPair::<T>::put((primary, compat));
        PendingPeerOperation::<T>::insert(0, false, (primary, address, add));
        PendingPeerOperation::<T>::insert(0, true, (compat, address, add));
        Ok(())
    }

    /// All retained votes on a leg must verify against one preimage. Spec 142 used
    /// ABI-padded (address, bytes32) for compat additions and packed fields for
    /// compat removals. Earlier packed additions can also have surviving votes.
    fn legacy_approvals(
        body: &OutgoingRequest<T>,
        hash: H256,
    ) -> Result<BTreeSet<AccountId32>, ()> {
        if let OutgoingRequest::AddPeerCompat(add) = body {
            let mut padded = [0u8; 64];
            padded[12..32].copy_from_slice(add.peer_address.as_bytes());
            padded[32..].copy_from_slice(hash.as_bytes());
            if let Ok(verified) = Self::approvals(hash, &padded) {
                return Ok(verified);
            }
        }
        let current = body.to_eth_abi(hash).map_err(|_| ())?;
        Self::approvals(hash, current.as_raw())
    }

    /// Before searching: whether a found unqueued pair could be bound at all. A readiness
    /// flag or an existing binding decides the outcome without reading the index.
    fn unqueued_pair_bindable() -> Result<bool, ()> {
        let sync =
            read::<EthPeersSync>(&PendingEthPeersSync::<T>::hashed_key(), 3)?.unwrap_or_default();
        Ok(sync == EthPeersSync::default()
            && !PendingPeerOperation::<T>::contains_key(0, false)
            && !PendingPeerOperation::<T>::contains_key(0, true)
            && !LegacyValRotationPair::<T>::exists())
    }

    /// After the peer phase: an empty snapshot captured only a pending peer change.
    fn after_peers(empty: bool) -> Result<Option<Phase>, SteppedMigrationError> {
        if empty {
            HashiCutoverInventory::<T>::kill();
            HashiCutoverSnapshot::<T>::kill();
            return Ok(None);
        }
        Ok(Some(Phase::Apply(0)))
    }

    fn peer_pair(primary: H256) -> Result<(), ()> {
        let (request, expected, compat, subject, address, add) = Self::pair_identity(primary)?;
        let subject = &subject;
        let legacy = read::<(H256, H256)>(&LegacyValRotationPair::<T>::hashed_key(), 64)?;
        if legacy.is_some_and(|pair| pair != (primary, compat)) {
            return Err(());
        }
        let snapshot = HashiCutoverSnapshot::<T>::get().ok_or(())?;
        let live = read::<Snapshot>(
            &RequestsQueue::<T>::hashed_key_for(0),
            5 + MAX_QUEUE as usize * 32,
        )?
        .ok_or(())?;
        let sync =
            read::<EthPeersSync>(&PendingEthPeersSync::<T>::hashed_key(), 3)?.unwrap_or_default();
        let mut signed = false;
        let mut both_pending = true;
        for (is_compat, hash, body) in [(false, primary, &request), (true, compat, &expected)] {
            let operation = (hash, address, add);
            let bound = read::<(H256, H160, bool)>(
                &PendingPeerOperation::<T>::hashed_key_for(0, is_compat),
                53,
            )?;
            if OutgoingSigningDigests::<T>::contains_key(0, hash)
                || bound.is_some_and(|op| op != operation)
                || (legacy.is_some() && bound.is_none())
            {
                return Err(());
            }
            let status = RequestStatuses::<T>::get(0, hash);
            let verified = Self::legacy_approvals(body, hash)?;
            if status == Some(RequestStatus::ApprovalsReady)
                && Pallet::<T>::has_current_approval_quorum(0, body, &verified).map_err(|_| ())?
            {
                both_pending = false;
            } else if status == Some(RequestStatus::Done) && !live.contains(&hash) {
                // Spec 142 marks an outgoing leg Done only after confirming this exact
                // request as used on Ethereum (MarkAsDone): its approvals were published.
                both_pending = false;
                signed = true;
            } else if status != Some(RequestStatus::Pending)
                || !snapshot.contains(&hash)
                || !live.contains(&hash)
            {
                return Err(());
            }
            signed |= !verified.is_empty();
        }
        if signed || legacy.is_some() {
            // Never cancel a previously bound pair merely because its votes were pruned.
            // A spec-142 readiness flag cannot be attributed to this exact operation, so a
            // change that spec 142 already half-acknowledged stays held for reconciliation.
            if sync != EthPeersSync::default() {
                return Err(());
            }
            LegacyValRotationPair::<T>::put((primary, compat));
            PendingPeerOperation::<T>::insert(0, false, (primary, address, add));
            PendingPeerOperation::<T>::insert(0, true, (compat, address, add));
        } else {
            let peers = Peers::<T>::get(0);
            if !both_pending
                || sync != EthPeersSync::default()
                || frame_system::Pallet::<T>::consumers(subject) == 0
                || peers.contains(subject) == add
            {
                return Err(());
            }
            PendingPeer::<T>::remove(0);
            frame_system::Pallet::<T>::dec_consumers(subject);
            PendingEthPeersSync::<T>::kill();
            for (is_compat, hash) in [(false, primary), (true, compat)] {
                PendingPeerOperation::<T>::remove(0, is_compat);
                RequestStatuses::<T>::insert(
                    0,
                    hash,
                    RequestStatus::Failed(Error::<T>::CutoverReconciliationRequired.into()),
                );
                Pallet::<T>::remove_request_from_queue(0, &hash);
                Pallet::<T>::deposit_event(Event::<T>::RequestAborted(hash));
            }
            // Enactment deliberately defers both operations while membership is
            // in flight. This exact unsigned rollback restores the source roster.
            crate::peer_repair::RepairMainnetPeerBindings::<T>::on_runtime_upgrade();
            SnapshotPendingHashi::<T>::capture_legacy_roster();
        }
        Ok(())
    }

    // Each phase charges before touching the corresponding row. Include the
    // immutable queue and accumulated 2048-asset inventory in the base proof.
    pub fn step_weight(phase: Phase) -> Weight {
        // Hosts must read the full trie value even when Wasm only requests its
        // length. Charge the admitted operational payload envelope per possible
        // large record or metadata value, including rows rejected by the caps.
        let envelope = u64::from(
            *T::BlockLength::get()
                .max
                .get(frame_support::dispatch::DispatchClass::Operational),
        );
        let host_read = Pallet::<T>::approval_message_weight(envelope);
        let fixed = host_read
            .saturating_add(bridge_types::recovery::completion_weight::<T>(1))
            .saturating_add(
                T::DbWeight::get()
                    .reads_writes(14, 5)
                    .saturating_add(Weight::from_parts(450_000_000, 260 * 1024)),
            );
        let fixed = if matches!(phase, Phase::Peers | Phase::PeerSearch(..)) {
            // A compat addition can require one more full approval pass. Each
            // bounded storage read checks the length before reading the value.
            // Include the signature/approver/roster rows, both address mappings
            // per signer, and the sync, operation and legacy pair guard reads.
            fixed
                .saturating_add(Pallet::<T>::approval_reconciliation_weight_for(
                    MAX_PEERS as u32,
                ))
                .saturating_add(T::DbWeight::get().reads(13 + 4 * MAX_PEERS as u64))
                .saturating_add(Weight::from_parts(0, (8 + 2 * MAX_PEERS as u64) * 4096))
                .saturating_add(host_read.saturating_mul(2))
                .saturating_add(T::DbWeight::get().reads_writes(62 + 4 * MAX_PEERS as u64, 9))
                .saturating_add(Weight::from_parts(
                    210_000_000,
                    288 * 1024 + 2 * MAX_PEERS as u64 * 4096,
                ))
        } else {
            fixed
        };
        // A search step also reads the authority index twice (length, then tail) and up
        // to PEER_SEARCH_PER_STEP rows, each charged as a full host read, before binding.
        let fixed = if matches!(phase, Phase::PeerSearch(..)) {
            fixed
                .saturating_add(host_read.saturating_mul(2 + PEER_SEARCH_PER_STEP as u64))
                .saturating_add(
                    T::DbWeight::get().reads_writes(8 + 2 * PEER_SEARCH_PER_STEP as u64, 3),
                )
        } else {
            fixed
        };
        match phase {
            Phase::Inventory(_) => fixed,
            Phase::Apply(_) | Phase::Peers | Phase::PeerSearch(..) => fixed
                .saturating_add(host_read.saturating_mul(2))
                .saturating_add(T::DbWeight::get().reads_writes(100 + 8 * MAX_PEERS as u64, 12))
                .saturating_add(
                    Pallet::<T>::approval_reconciliation_weight_for(MAX_PEERS as u32)
                        .saturating_mul(2),
                )
                .saturating_add(
                    Pallet::<T>::approval_message_weight(
                        (MAX_REQUEST * 2 + MAX_METADATA * 2 + 2048) as u64,
                    )
                    .saturating_mul(5),
                )
                .saturating_add(Weight::from_parts(
                    0,
                    550 * 1024 + 4 * MAX_PEERS as u64 * 4096,
                )),
        }
    }
}

impl<T: Config<NetworkId = u32, AccountId = MainnetAccount, Hash = H256>> SteppedMigration
    for MigratePendingHashi<T>
{
    type Cursor = Phase;
    type Identifier = MigrationId<13>;
    fn id() -> Self::Identifier {
        MigrationId {
            pallet_id: *b"hashi-cutover",
            version_from: 0,
            version_to: 1,
        }
    }
    fn max_steps() -> Option<u32> {
        Some(2 * MAX_QUEUE + 4 + PEER_SEARCH_DEPTH / PEER_SEARCH_PER_STEP + 1)
    }
    fn step(
        cursor: Option<Phase>,
        meter: &mut WeightMeter,
    ) -> Result<Option<Phase>, SteppedMigrationError> {
        let phase = cursor.unwrap_or(Phase::Inventory(0));
        let required = Self::step_weight(phase);
        meter
            .try_consume(required)
            .map_err(|_| SteppedMigrationError::InsufficientWeight { required })?;
        let Some(snapshot) = HashiCutoverSnapshot::<T>::get() else {
            return Ok(None);
        };
        if recovery::recovery_in_progress() {
            SnapshotPendingHashi::<T>::unreadable();
            HashiCutoverInventory::<T>::kill();
            HashiCutoverSnapshot::<T>::kill();
            return Ok(None);
        }
        let mut inventory = HashiCutoverInventory::<T>::get();
        match phase {
            Phase::Inventory(i) => {
                if snapshot.is_empty() {
                    // Only a pending peer change was captured: nothing to inventory.
                    return Ok(Some(Phase::Peers));
                }
                let mut next = i as usize;
                for _ in 0..16 {
                    let hash = *snapshot
                        .get(next)
                        .ok_or(SteppedMigrationError::InvalidCursor)?;
                    Self::inspect(&mut inventory, hash);
                    next += 1;
                    if next == snapshot.len() || chunk_finished(meter, required, next - i as usize)
                    {
                        break;
                    }
                }
                HashiCutoverInventory::<T>::put(inventory);
                Ok(Some(if next < snapshot.len() {
                    Phase::Inventory(next as u16)
                } else {
                    Phase::Peers
                }))
            }
            Phase::Peers => {
                if inventory.unknown {
                    SnapshotPendingHashi::<T>::unreadable();
                } else if PendingPeer::<T>::contains_key(0) {
                    match inventory.primary {
                        _ if inventory.peer_conflict => SnapshotPendingHashi::<T>::unreadable(),
                        Some(primary) => {
                            if Self::peer_pair(primary).is_err() {
                                SnapshotPendingHashi::<T>::unreadable();
                            }
                        }
                        // Neither leg was queued: the change may be waiting for its
                        // Ethereum acknowledgement. Look for it in the next steps, unless
                        // it would be held anyway; then spend no inherent-only blocks.
                        None => match Self::unqueued_pair_bindable() {
                            Ok(true) => return Ok(Some(Phase::PeerSearch(0, 0))),
                            _ => SnapshotPendingHashi::<T>::unreadable(),
                        },
                    }
                }
                Self::after_peers(snapshot.is_empty())
            }
            Phase::PeerSearch(examined, length) => {
                match Self::search_unqueued_peer_pair(examined, length) {
                    Ok(Some((next, length))) => return Ok(Some(Phase::PeerSearch(next, length))),
                    Ok(None) => (),
                    Err(()) => SnapshotPendingHashi::<T>::unreadable(),
                }
                Self::after_peers(snapshot.is_empty())
            }
            Phase::Apply(i) => {
                let current = match read::<Snapshot>(
                    &RequestsQueue::<T>::hashed_key_for(0),
                    5 + MAX_QUEUE as usize * 32,
                ) {
                    Ok(q) => q.unwrap_or_default().into_iter().collect::<BTreeSet<_>>(),
                    Err(()) => {
                        SnapshotPendingHashi::<T>::unreadable();
                        HashiCutoverInventory::<T>::kill();
                        HashiCutoverSnapshot::<T>::kill();
                        return Ok(None);
                    }
                };
                let captured = snapshot.iter().copied().collect::<BTreeSet<_>>();
                let unexpected = !current.is_subset(&captured);
                let mut next = i as usize;
                for _ in 0..16 {
                    let hash = *snapshot
                        .get(next)
                        .ok_or(SteppedMigrationError::InvalidCursor)?;
                    if current.contains(&hash) {
                        Self::classify(&inventory, unexpected, hash)
                    }
                    next += 1;
                    if next == snapshot.len() || chunk_finished(meter, required, next - i as usize)
                    {
                        break;
                    }
                }
                if next < snapshot.len() {
                    Ok(Some(Phase::Apply(next as u16)))
                } else {
                    HashiCutoverInventory::<T>::kill();
                    HashiCutoverSnapshot::<T>::kill();
                    Ok(None)
                }
            }
        }
    }
}

// The first row was charged on entry. Charge subsequent rows before processing.
fn chunk_finished(meter: &mut WeightMeter, weight: Weight, completed: usize) -> bool {
    completed >= 16 || meter.try_consume(weight).is_err()
}

#[cfg(test)]
mod tests;
