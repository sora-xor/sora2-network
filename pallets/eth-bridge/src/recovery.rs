//! SORA Nexus recovery admission and authenticated maintenance context.
//! A completed recovery marker does not halt consensus; emergency stopping is local to OCW.

use codec::{Decode, Encode};
use frame_support::ensure;
use sp_runtime::{traits::UniqueSaturatedInto, DispatchError};

pub const HASHI_RESOLUTION_KEY: &[u8] = b":sora-nexus:recovery:hashi-resolution:v1";

/// Internal, one-transfer resolution written only by the committed recovery executive.
/// The original peer-approved request remains stored and is used for replay protection.
#[derive(Clone, Encode, Decode, codec::DecodeWithMemTracking)]
pub struct HashiResolution<AccountId> {
    pub block: u32,
    pub request_hash: [u8; 32],
    pub beneficiary: AccountId,
    pub excluded: bool,
    pub consumed: bool,
}

pub(crate) fn transfer_resolution<T: crate::Config>(
    request: &crate::IncomingTransfer<T>,
) -> Result<Option<HashiResolution<T::AccountId>>, DispatchError> {
    ensure_incoming_transaction_active::<T>(request.network_id, request.tx_hash)?;
    if !maintenance_inbound_active::<T>() {
        ensure!(!recovery_in_progress(), crate::Error::<T>::RecoveryHalted);
        return Ok(None);
    }
    ensure!(inbound_allowed::<T>(), crate::Error::<T>::RecoveryHalted);
    let bytes =
        sp_io::storage::get(HASHI_RESOLUTION_KEY).ok_or(crate::Error::<T>::RecoveryHalted)?;
    // AccountId is bounded by frame_system::Config. Reject extra bytes and stale contexts.
    ensure!(bytes.len() <= 1024, crate::Error::<T>::RecoveryHalted);
    let mut input = bytes.as_ref();
    let resolution = HashiResolution::<T::AccountId>::decode(&mut input)
        .map_err(|_| crate::Error::<T>::RecoveryHalted)?;
    let block: u32 = frame_system::Pallet::<T>::block_number()
        .try_into()
        .map_err(|_| crate::Error::<T>::RecoveryHalted)?;
    ensure!(
        input.is_empty()
            && resolution.block == block
            && !resolution.consumed
            && resolution.request_hash == sp_io::hashing::blake2_256(&request.encode()),
        crate::Error::<T>::RecoveryHalted
    );
    Ok(Some(resolution))
}

pub(crate) fn consume_transfer<AccountId: Encode>(mut resolution: HashiResolution<AccountId>) {
    resolution.consumed = true;
    sp_io::storage::set(HASHI_RESOLUTION_KEY, &resolution.encode());
}

#[cfg(test)]
pub(crate) const HALT_KEY: &[u8] = b":sora-nexus:recovery:bridge-halt:v1";

pub(crate) fn recovery_in_progress() -> bool {
    bridge_types::recovery::recovery_in_progress()
}

pub(crate) fn maintenance_inbound_active<T: frame_system::Config>() -> bool {
    let number: Result<u32, _> = frame_system::Pallet::<T>::block_number().try_into();
    number
        .ok()
        .is_some_and(bridge_types::recovery::maintenance_inbound_active)
}

/// The recovery executive sets this exact SCALE u32 only around a committed
/// authenticated inbound operation, and clears it transactionally before return.
pub(crate) fn inbound_allowed<T: frame_system::Config>() -> bool {
    !recovery_in_progress() || maintenance_inbound_active::<T>()
}

/// A request quarantine cannot be reopened by clearing the global maintenance latch.
pub fn ensure_outgoing_active<T: crate::Config>(
    network: T::NetworkId,
    hash: sp_core::H256,
) -> Result<(), crate::Error<T>> {
    ensure!(
        !bridge_types::recovery::hashi_quarantined(network, hash)
            && !bridge_types::recovery::message_quarantined(
                bridge_types::GenericNetworkId::EVMLegacy(network.unique_saturated_into()),
                hash,
            ),
        crate::Error::<T>::RecoveryHalted
    );
    Ok(())
}

/// Incoming BridgeProxy identity is the external transaction hash, not the
/// separately hashed native request. Match the notifier's exact domain before
/// reserving, minting, releasing custody, or recording load/replay bookkeeping.
pub(crate) fn ensure_incoming_transaction_active<T: crate::Config>(
    network: T::NetworkId,
    tx_hash: sp_core::H256,
) -> Result<(), crate::Error<T>> {
    ensure!(
        !bridge_types::recovery::message_quarantined(
            bridge_types::GenericNetworkId::EVMLegacy(network.unique_saturated_into()),
            tx_hash,
        ),
        crate::Error::<T>::RecoveryHalted
    );
    Ok(())
}

/// Governed peer acknowledgments can have separate transaction and replay
/// identities. Either identity may be held after a load or incoming was queued.
pub(crate) fn ensure_peer_receipt_active<T: crate::Config>(
    network: T::NetworkId,
    tx: sp_core::H256,
    replay_key: sp_core::H256,
) -> Result<(), crate::Error<T>> {
    ensure_outgoing_active::<T>(network, tx)?;
    if replay_key != tx {
        ensure_outgoing_active::<T>(network, replay_key)?;
    }
    Ok(())
}

/// Resolve incoming cancellation/status work to its original outgoing identity
/// before any cancellation fallback or native status mutation can run.
pub(crate) fn ensure_incoming_active<T: crate::Config>(
    request: &crate::requests::IncomingRequest<T>,
) -> Result<(), crate::Error<T>> {
    ensure_incoming_active_with_key(request, || request.replay_key())
}

pub(super) fn ensure_incoming_active_with_key<T: crate::Config>(
    request: &crate::requests::IncomingRequest<T>,
    peer_replay_key: impl FnOnce() -> sp_core::H256,
) -> Result<(), crate::Error<T>> {
    match request {
        crate::requests::IncomingRequest::DepositLog(request, pos) => {
            ensure!(!recovery_in_progress(), crate::Error::<T>::RecoveryHalted);
            ensure_ordinary_transfer_source::<T>(&request.from)?;
            ensure_outgoing_active::<T>(request.network_id, request.tx_hash)?;
            ensure_outgoing_active::<T>(request.network_id, pos.replay_key(request.tx_hash))
        }
        crate::requests::IncomingRequest::Transfer(request) => {
            if !maintenance_inbound_active::<T>() {
                ensure!(
                    !crate::DepositFirstLog::<T>::contains_key(request.network_id, request.tx_hash),
                    crate::Error::<T>::RequestIsAlreadyRegistered
                );
            }
            ensure_ordinary_transfer_source::<T>(&request.from)?;
            ensure_incoming_transaction_active::<T>(request.network_id, request.tx_hash)
        }
        crate::requests::IncomingRequest::ChangePeers(_)
        | crate::requests::IncomingRequest::ChangePeersCompat(_) => {
            ensure_peer_receipt_active::<T>(request.network_id(), request.hash(), peer_replay_key())
        }
        crate::requests::IncomingRequest::CancelOutgoingRequest(request) => {
            ensure_outgoing_active::<T>(request.network_id, request.outgoing_request_hash)
        }
        crate::requests::IncomingRequest::MarkAsDone(request) => {
            crate::Pallet::<T>::ensure_val_approval_or_settlement(
                request.network_id,
                request.outgoing_request_hash,
            )
        }
        _ => Ok(()),
    }
}

/// Old Deposit events omitted their sender. Keep those signed requests intact,
/// but require explicit maintenance reconciliation before ordinary delivery:
/// a zero source cannot establish that the transfer avoids the attacker registry.
/// This runs before registration/finalization can enter cancellation fallback.
pub(crate) fn ensure_ordinary_transfer_source<T: crate::Config>(
    from: &sp_core::H160,
) -> Result<(), crate::Error<T>> {
    ensure!(
        !sp_io::storage::exists(common::recovery::POLICY_STORAGE_KEY)
            || maintenance_inbound_active::<T>()
            || *from != sp_core::H160::zero(),
        crate::Error::<T>::InvalidAddress
    );
    Ok(())
}

pub(crate) fn ensure_request_active<T: crate::Config>(
    request: &crate::requests::OffchainRequest<T>,
) -> Result<(), crate::Error<T>> {
    match request {
        crate::requests::OffchainRequest::Outgoing(request, hash) => {
            ensure_outgoing_active::<T>(request.network_id(), *hash)
        }
        crate::requests::OffchainRequest::Incoming(request, _) => {
            ensure_incoming_active::<T>(request)
        }
        crate::requests::OffchainRequest::LoadIncoming(
            crate::requests::LoadIncomingRequest::Meta(request, _),
        ) if request.kind == crate::requests::IncomingMetaRequestKind::MarkAsDone => {
            crate::Pallet::<T>::ensure_val_approval_or_settlement(request.network_id, request.hash)
        }
        crate::requests::OffchainRequest::LoadIncoming(
            crate::requests::LoadIncomingRequest::DepositLog(load, pos)
            | crate::requests::LoadIncomingRequest::LegacyDepositLog(load, pos, _),
        ) => {
            ensure!(!recovery_in_progress(), crate::Error::<T>::RecoveryHalted);
            ensure_outgoing_active::<T>(load.network_id, load.hash)?;
            ensure_outgoing_active::<T>(load.network_id, pos.replay_key(load.hash))
        }
        crate::requests::OffchainRequest::LoadIncoming(
            crate::requests::LoadIncomingRequest::Transaction(load),
        ) if matches!(
            load.kind,
            crate::requests::IncomingTransactionRequestKind::TransferAt(_)
        ) =>
        {
            ensure!(!recovery_in_progress(), crate::Error::<T>::RecoveryHalted);
            ensure_outgoing_active::<T>(load.network_id, load.hash)?;
            ensure_outgoing_active::<T>(load.network_id, request.hash())
        }
        crate::requests::OffchainRequest::LoadIncoming(
            crate::requests::LoadIncomingRequest::Transaction(request),
        ) if matches!(
            request.kind,
            crate::requests::IncomingTransactionRequestKind::Transfer
                | crate::requests::IncomingTransactionRequestKind::TransferXOR
        ) =>
        {
            ensure_incoming_transaction_active::<T>(request.network_id, request.hash)
        }
        crate::requests::OffchainRequest::LoadIncoming(
            crate::requests::LoadIncomingRequest::PeerChange(load, _)
            | crate::requests::LoadIncomingRequest::GovernedPeerChange(load, _),
        ) => ensure_peer_receipt_active::<T>(load.network_id, load.hash, request.hash()),
        crate::requests::OffchainRequest::LoadIncoming(_) => Ok(()),
    }
}

/// Resolves an authenticated historical account without changing its authority.
/// The runtime supplies a permanent, policy-bound map; identity is useful for
/// pallets embedded in runtimes without incident recovery.
pub trait IncomingAccountResolver<AccountId> {
    fn resolve(account: &AccountId) -> Result<Option<AccountId>, DispatchError>;

    /// Consulted only by ordinary post-recovery transfer finalization while a
    /// recovery policy is installed, after peers authenticated the request.
    /// `beneficiary` is the recipient the request names. `Some` credits the
    /// returned account instead, with the same asset, amount and fee; the
    /// signed request and its replay identity are unchanged. The default never
    /// redirects. Infallible: finalization errors enter the cancellation path.
    fn redirect_transfer(_from: &sp_core::H160, _beneficiary: &AccountId) -> Option<AccountId> {
        None
    }
}

impl<AccountId> IncomingAccountResolver<AccountId> for () {
    fn resolve(_: &AccountId) -> Result<Option<AccountId>, DispatchError> {
        Ok(None)
    }
}

/// The manifest executor owns its transient resolution and index reconciliation.
/// Ordinary native delivery may use the permanent map only after admission.
pub(crate) fn ordinary_account<T: crate::Config>(
    account: &T::AccountId,
) -> Result<T::AccountId, DispatchError> {
    if maintenance_inbound_active::<T>() {
        return Ok(account.clone());
    }
    ensure!(!recovery_in_progress(), crate::Error::<T>::RecoveryHalted);
    Ok(T::IncomingAccountResolver::resolve(account)?.unwrap_or_else(|| account.clone()))
}

/// Ordinary transfer beneficiary for `IncomingTransfer` finalization without a
/// maintenance resolution. Equals `ordinary_account` unless a recovery policy is
/// installed and `R` redirects the transfer; the redirect takes precedence over
/// the permanent replacement map, whose fail-closed policy check still runs first.
pub(crate) fn ordinary_transfer_beneficiary<T, R>(
    from: &sp_core::H160,
    to: &T::AccountId,
) -> Result<T::AccountId, DispatchError>
where
    T: crate::Config,
    R: IncomingAccountResolver<T::AccountId>,
{
    if maintenance_inbound_active::<T>() {
        return Ok(to.clone());
    }
    ensure!(!recovery_in_progress(), crate::Error::<T>::RecoveryHalted);
    ensure_ordinary_transfer_source::<T>(from)?;
    let account = R::resolve(to)?.unwrap_or_else(|| to.clone());
    if !sp_io::storage::exists(common::recovery::POLICY_STORAGE_KEY) {
        return Ok(account);
    }
    Ok(R::redirect_transfer(from, to).unwrap_or(account))
}

/// AccountRequests indexes the author, independently of a transfer beneficiary.
/// Resolve before preparation or registration writes. Never change outgoing
/// authorization or the original signed Incoming/LoadIncoming request bytes.
pub(crate) fn incoming_index_author<T: crate::Config>(
    request: &crate::OffchainRequest<T>,
) -> Result<T::AccountId, DispatchError> {
    match request {
        crate::OffchainRequest::Outgoing(_, _) => Ok(request.author().clone()),
        // The native load kind need not equal its incoming result kind. These
        // are query references only, including administrative incoming kinds;
        // native validations and signed payloads remain unchanged.
        crate::OffchainRequest::Incoming(_, _) | crate::OffchainRequest::LoadIncoming(_) => {
            ordinary_account::<T>(request.author())
        }
    }
}

/// At most six permanent lookups occur in an incoming import (author and
/// beneficiary preflight, load author, transfer author, beneficiary preflight
/// before cancellation handling, and finalization). Cover all marker/context
/// reads and 78 static-map comparisons; historical no-policy weights are unchanged.
/// Finalization's redirect check adds marker reads, constant comparisons and two
/// attacker-registry reads (sender address and beneficiary). Source admission
/// adds policy/halt reads across preflight, validation and delivery; reserve
/// twenty-four additional reads for their nested paths.
pub(crate) fn resolution_weight<T: crate::Config>() -> frame_support::weights::Weight {
    if !sp_io::storage::exists(b":sora-nexus:recovery:policy:v1")
        || maintenance_inbound_active::<T>()
    {
        // Authenticated manifest work supplies its own bounded executor allowance and
        // never calls the permanent resolver. Preserve its signed max_weight.
        return frame_support::weights::Weight::zero();
    }
    use frame_support::traits::Get;
    frame_support::weights::Weight::from_parts(50_000_000, 32_768)
        .saturating_add(T::DbWeight::get().reads(58))
}
