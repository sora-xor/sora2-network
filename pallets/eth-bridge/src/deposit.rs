//! Native replay identities for receipts containing several Hashi deposits.
use super::*;
use frame_support::pallet_prelude::{Identity, Twox64Concat};

// Before LoadToIncomingRequestHash, the incoming row itself lived at the raw
// Ethereum tx key under this prefix (b42e3f42d^). Presence alone is a hold;
// historical value layouts are deliberately never decoded or rewritten.
#[frame_support::storage_alias]
type IncomingRequests<T: Config> =
    StorageDoubleMap<Pallet<T>, Twox64Concat, BridgeNetworkId<T>, Identity, H256, ()>;

impl<T: Config> Pallet<T> {
    /// Only an authenticated, completed transfer with an intact native replay link
    /// can establish which log a historical payment covered. Peers must also find
    /// exactly one matching event in the canonical receipt before attesting its ordinal.
    pub(crate) fn legacy_deposit_transfer(
        network: T::NetworkId,
        tx: H256,
    ) -> Option<(H256, IncomingTransfer<T>)> {
        if DepositFirstLog::<T>::contains_key(network, tx) {
            return None;
        }
        Self::completed_legacy_deposit(network, tx)
    }

    fn completed_legacy_deposit(
        network: T::NetworkId,
        tx: H256,
    ) -> Option<(H256, IncomingTransfer<T>)> {
        if IncomingRequests::<T>::contains_key(network, tx) {
            return None;
        }
        let native = LoadToIncomingRequestHash::<T>::try_get(network, tx).ok()?;
        if RequestStatuses::<T>::get(network, tx) != Some(RequestStatus::Done)
            || RequestStatuses::<T>::get(network, native) != Some(RequestStatus::Done)
            || crate::recovery::ensure_outgoing_active::<T>(network, native).is_err()
        {
            return None;
        }
        let stored = Requests::<T>::get(network, native)?;
        let (IncomingRequest::Transfer(transfer), id) = stored.into_incoming()? else {
            return None;
        };
        if id != native
            || transfer.tx_hash != tx
            || transfer.network_id != network
            || transfer.should_take_fee
            || OffchainRequest::incoming(IncomingRequest::Transfer(transfer.clone())).hash()
                != native
        {
            return None;
        }
        Some((native, transfer))
    }

    pub(super) fn has_pre_index_incoming(network: T::NetworkId, key: H256) -> bool {
        IncomingRequests::<T>::contains_key(network, key)
    }

    pub(super) fn deposit_key_available(network: T::NetworkId, key: H256) -> bool {
        if IncomingRequests::<T>::contains_key(network, key) {
            return false;
        }
        (!LoadToIncomingRequestHash::<T>::contains_key(network, key)
            && !RequestStatuses::<T>::contains_key(network, key)
            && !Requests::<T>::contains_key(network, key))
            || Self::unconsumed_public_transaction_load(network, key)
    }

    pub(crate) fn should_import_deposit_log(
        network: T::NetworkId,
        tx: H256,
        pos: DepositPosition,
    ) -> bool {
        if crate::recovery::recovery_in_progress()
            || pos.index < pos.first
            || crate::recovery::ensure_outgoing_active::<T>(network, tx).is_err()
            || crate::recovery::ensure_outgoing_active::<T>(network, pos.replay_key(tx)).is_err()
            || !Self::deposit_key_available(network, pos.replay_key(tx))
        {
            return false;
        }
        match DepositFirstLog::<T>::get(network, tx) {
            Some(first) => first == pos.first,
            None => {
                Self::deposit_key_available(network, tx)
                    || (pos.index != pos.first
                        && Self::legacy_deposit_transfer(network, tx).is_some())
            }
        }
    }

    pub(super) fn validate_public_deposit_hint(
        network: T::NetworkId,
        tx: H256,
        index: u32,
    ) -> DispatchResult {
        // Zero can never follow the first deposit. Once peers establish the first
        // ordinal, a public hint can only name an actual candidate successor.
        if let Some(first) = DepositFirstLog::<T>::get(network, tx) {
            ensure!(index > first, Error::<T>::IncomingRequestHashMismatch);
        } else {
            ensure!(index > 0, Error::<T>::IncomingRequestHashMismatch);
            ensure!(
                Self::deposit_key_available(network, tx)
                    || Self::completed_legacy_deposit(network, tx).is_some(),
                Error::<T>::RequestIsAlreadyRegistered
            );
        }
        Ok(())
    }

    pub(crate) fn validate_deposit_load(
        load: &LoadIncomingTransactionRequest<T>,
        pos: DepositPosition,
        witness: Option<H256>,
    ) -> DispatchResult {
        let network = load.network_id;
        let tx = load.hash;
        ensure!(
            !crate::recovery::recovery_in_progress(),
            Error::<T>::RecoveryHalted
        );
        crate::recovery::ensure_outgoing_active::<T>(network, tx)?;
        crate::recovery::ensure_outgoing_active::<T>(network, pos.replay_key(tx))?;
        ensure!(
            pos.index >= pos.first
                && load.kind == IncomingTransactionRequestKind::Transfer
                && matches!(
                    load.timepoint.height,
                    bridge_multisig::MultiChainHeight::Sidechain(_)
                ),
            Error::<T>::IncomingRequestHashMismatch
        );
        ensure!(
            Self::deposit_key_available(network, pos.replay_key(tx)),
            Error::<T>::RequestIsAlreadyRegistered
        );
        // An intact marker comes only from a canonical multisig import. Its raw
        // slot is permanently reserved for this first ordinal, in any arrival order.
        if let Some(first) = DepositFirstLog::<T>::get(network, tx) {
            ensure!(pos.first == first, Error::<T>::IncomingRequestHashMismatch);
            // An attested historical sibling may race another such import.
            if witness.is_none() {
                return Ok(());
            }
        } else if Self::deposit_key_available(network, tx) {
            ensure!(witness.is_none(), Error::<T>::IncomingRequestHashMismatch);
            return Ok(());
        }
        let (old_hash, old) = Self::completed_legacy_deposit(network, tx)
            .ok_or(Error::<T>::RequestIsAlreadyRegistered)?;
        ensure!(
            witness == Some(old_hash)
                && pos.index != pos.first
                && load.timepoint.height
                    == bridge_multisig::MultiChainHeight::Sidechain(old.at_height),
            Error::<T>::IncomingRequestHashMismatch
        );
        Ok(())
    }

    pub(super) fn ensure_registration_replay_slot(
        incoming: &IncomingRequest<T>,
        key: H256,
    ) -> DispatchResult {
        if matches!(incoming, IncomingRequest::DepositLog(..))
            || crate::recovery::maintenance_inbound_active::<T>()
        {
            return Ok(());
        }
        let network = incoming.network_id();
        ensure!(
            !DepositFirstLog::<T>::contains_key(network, key),
            Error::<T>::RequestIsAlreadyRegistered
        );
        if matches!(incoming, IncomingRequest::Transfer(_)) {
            ensure!(
                !IncomingRequests::<T>::contains_key(network, key),
                Error::<T>::RequestIsAlreadyRegistered
            );
            // Before the explicit load-to-incoming link, some canonical failures
            // left only the raw load or its closed status. A standalone registration
            // must respect the same evidence as a scanned import.
            match RequestStatuses::<T>::get(network, key) {
                None if !Requests::<T>::contains_key(network, key) => (),
                Some(RequestStatus::Pending)
                    if matches!(Requests::<T>::get(network, key),
                    Some(OffchainRequest::LoadIncoming(ref load)) if load.network_id() == network && load.hash() == key) =>
                {
                    ()
                }
                Some(RequestStatus::Failed(_))
                    if Self::unconsumed_public_transaction_load(network, key) =>
                {
                    ()
                }
                _ => return Err(Error::<T>::RequestIsAlreadyRegistered.into()),
            }
        }
        Ok(())
    }

    pub(crate) fn validate_deposit_import(
        load: &LoadIncomingRequest<T>,
        incoming: &Result<IncomingRequest<T>, DispatchError>,
    ) -> DispatchResult {
        let (data, pos) = match load {
            LoadIncomingRequest::DepositLog(data, pos)
            | LoadIncomingRequest::LegacyDepositLog(data, pos, _) => (data, pos),
            _ => {
                ensure!(
                    !matches!(incoming, Ok(IncomingRequest::DepositLog(..))),
                    Error::<T>::IncomingRequestHashMismatch
                );
                if !crate::recovery::maintenance_inbound_active::<T>() {
                    ensure!(
                        !DepositFirstLog::<T>::contains_key(load.network_id(), load.hash()),
                        Error::<T>::RequestIsAlreadyRegistered
                    );
                }
                // A public per-log hint cannot itself authorize a financial import.
                ensure!(
                    !matches!(load, LoadIncomingRequest::Transaction(data) if matches!(data.kind, IncomingTransactionRequestKind::TransferAt(_))),
                    Error::<T>::IncomingRequestHashMismatch
                );
                return Ok(());
            }
        };
        load.validate()?;
        if let Ok(incoming) = incoming {
            crate::recovery::ensure_outgoing_active::<T>(
                data.network_id,
                OffchainRequest::incoming(incoming.clone()).hash(),
            )?;
            let IncomingRequest::DepositLog(transfer, actual) = incoming else {
                return Err(Error::<T>::IncomingRequestHashMismatch.into());
            };
            ensure!(
                pos == actual
                    && transfer.tx_hash == data.hash
                    && transfer.network_id == data.network_id
                    && transfer.author == data.author
                    && transfer.to == data.author
                    && transfer.timepoint == data.timepoint
                    && transfer.timepoint.height
                        == bridge_multisig::MultiChainHeight::Sidechain(transfer.at_height)
                    && !transfer.should_take_fee,
                Error::<T>::IncomingRequestHashMismatch
            );
        }
        Ok(())
    }

    pub(super) fn deposit_marker_read_weight(reads: u64) -> Weight {
        if crate::recovery::recovery_in_progress() {
            return Weight::zero();
        }
        T::DbWeight::get()
            .reads(reads)
            .saturating_add(Weight::from_parts(0, reads * 4096))
    }

    pub(super) fn deposit_replay_weight() -> Weight {
        // Includes protocol admission and dispatch, legacy native-link verification,
        // public hint displacement and the first-ordinal marker. Historical halted
        // recovery executives use their original exact weight envelope.
        if crate::recovery::recovery_in_progress() {
            return Weight::zero();
        }
        T::DbWeight::get()
            .reads_writes(105, 4)
            .saturating_add(Weight::from_parts(45_000_000, 105 * 4096 + 2 * 131072))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::mock::{ExtBuilder, Runtime, RuntimeOrigin};
    use common::{
        mock::{alice, bob},
        AssetInfoProvider,
    };
    use frame_support::{assert_err, assert_ok};

    type Bridge = Pallet<Runtime>;

    fn transfer(tx: H256) -> IncomingTransfer<Runtime> {
        IncomingTransfer {
            author: alice(),
            from: H160::repeat_byte(8),
            to: alice(),
            tx_hash: tx,
            network_id: 0,
            at_height: 15,
            timepoint: bridge_multisig::Pallet::<Runtime>::sidechain_timepoint(15, 7),
            asset_id: common::VAL.into(),
            asset_kind: AssetKind::SidechainOwned,
            amount: common::balance!(1),
            should_take_fee: false,
        }
    }

    fn load(t: &IncomingTransfer<Runtime>) -> LoadIncomingTransactionRequest<Runtime> {
        LoadIncomingTransactionRequest::new(
            t.author.clone(),
            t.tx_hash,
            t.timepoint,
            IncomingTransactionRequestKind::Transfer,
            0,
        )
    }

    fn bridge_origin() -> RuntimeOrigin {
        RuntimeOrigin::signed(Bridge::bridge_account(0).unwrap())
    }

    fn import(
        t: &IncomingTransfer<Runtime>,
        p: DepositPosition,
        legacy: Option<H256>,
    ) -> DispatchResult {
        let hint = match legacy {
            Some(witness) => LoadIncomingRequest::LegacyDepositLog(load(t), p, witness),
            None => LoadIncomingRequest::DepositLog(load(t), p),
        };
        Bridge::import_incoming_request(
            bridge_origin(),
            hint,
            Ok(IncomingRequest::DepositLog(t.clone(), p)),
        )
        .map(|_| ())
        .map_err(|e| e.error)
    }

    #[test]
    fn identical_deposits_credit_once_each_in_reverse_order_and_supersede_raw_and_scoped_hints() {
        let (mut ext, _) = ExtBuilder::default().build();
        ext.execute_with(|| {
            let t = transfer(H256::repeat_byte(20));
            let first = DepositPosition { first: 2, index: 2 };
            let second = DepositPosition { first: 2, index: 6 };
            let raw = t.tx_hash;
            let scoped = second.replay_key(raw);
            let balance = || assets::Pallet::<Runtime>::total_balance(&t.asset_id, &t.to).unwrap();
            let original_balance = balance();
            // Both public hints belong to another author. The second is a raw-hash
            // hint on the derived key. Neither has authority over the canonical event.
            for hash in [raw, scoped] {
                assert_ok!(Bridge::request_from_sidechain(
                    RuntimeOrigin::signed(bob()),
                    hash,
                    IncomingTransactionRequestKind::Transfer.into(),
                    0
                ));
            }
            assert_ok!(import(&t, second, None));
            assert_eq!(DepositFirstLog::<Runtime>::get(0, raw), Some(2));
            assert_err!(
                Bridge::register_incoming_request(
                    bridge_origin(),
                    IncomingRequest::Transfer(t.clone())
                ),
                Error::<Runtime>::RequestIsAlreadyRegistered
            );
            assert_err!(
                import(&t, DepositPosition { first: 3, index: 3 }, None),
                Error::<Runtime>::IncomingRequestHashMismatch
            );
            assert_ok!(import(&t, first, None));
            assert_err!(
                import(&t, second, None),
                Error::<Runtime>::RequestIsAlreadyRegistered
            );
            assert_err!(
                import(&t, first, None),
                Error::<Runtime>::RequestIsAlreadyRegistered
            );
            assert_eq!(balance(), original_balance + t.amount * 2);
            let keys = [raw, scoped]
                .map(|key| LoadToIncomingRequestHash::<Runtime>::try_get(0, key).unwrap());
            assert_ne!(keys[0], keys[1]);
            for native in keys {
                assert_eq!(
                    RequestStatuses::<Runtime>::get(0, native),
                    Some(RequestStatus::Done)
                );
            }
            assert!(AccountRequests::<Runtime>::get(bob()).is_empty());
        });
    }

    #[test]
    fn old_completed_transfer_requires_witness_and_incomplete_or_failed_raw_records_remain_closed()
    {
        let (mut ext, _) = ExtBuilder::default().build();
        ext.execute_with(|| {
            let t = transfer(H256::repeat_byte(21));
            assert_ok!(Bridge::import_incoming_request(
                bridge_origin(),
                LoadIncomingRequest::Transaction(load(&t)),
                Ok(IncomingRequest::Transfer(t.clone()))
            ));
            let (native, old) = Bridge::legacy_deposit_transfer(0, t.tx_hash).unwrap();
            assert_eq!(old, t);
            let pos = DepositPosition { first: 1, index: 2 };
            let mut secondary = t.clone();
            secondary.amount += 1;
            assert_err!(
                import(&secondary, pos, None),
                Error::<Runtime>::IncomingRequestHashMismatch
            );
            assert_err!(
                import(&secondary, pos, Some(H256::zero())),
                Error::<Runtime>::IncomingRequestHashMismatch
            );
            assert_ok!(import(&secondary, pos, Some(native)));
            assert!(Bridge::legacy_deposit_transfer(0, t.tx_hash).is_none());
            assert_eq!(
                LoadToIncomingRequestHash::<Runtime>::get(0, t.tx_hash),
                native
            );
            let unlinked = transfer(H256::repeat_byte(25));
            sp_io::storage::set(
                &IncomingRequests::<Runtime>::hashed_key_for(0, unlinked.tx_hash),
                b"old value",
            );
            assert!(!Bridge::should_import_deposit_log(0, unlinked.tx_hash, pos));
            assert_err!(
                import(&unlinked, pos, None),
                Error::<Runtime>::RequestIsAlreadyRegistered
            );
            assert_err!(
                Bridge::register_incoming_request(
                    bridge_origin(),
                    IncomingRequest::Transfer(unlinked)
                ),
                Error::<Runtime>::RequestIsAlreadyRegistered
            );
            let t = transfer(H256::repeat_byte(22));
            for status in [
                RequestStatus::Done,
                RequestStatus::Failed(DispatchError::BadOrigin),
            ] {
                RequestStatuses::<Runtime>::insert(0, t.tx_hash, status);
                assert!(!Bridge::should_import_deposit_log(0, t.tx_hash, pos));
                assert_err!(
                    Bridge::request_from_sidechain(
                        RuntimeOrigin::signed(bob()),
                        t.tx_hash,
                        IncomingTransactionRequestKind::Transfer.into(),
                        0
                    ),
                    Error::<Runtime>::RequestIsAlreadyRegistered
                );
                assert_err!(
                    import(&t, pos, None),
                    Error::<Runtime>::RequestIsAlreadyRegistered
                );
                assert_err!(
                    Bridge::register_incoming_request(
                        bridge_origin(),
                        IncomingRequest::Transfer(t.clone())
                    ),
                    Error::<Runtime>::RequestIsAlreadyRegistered
                );
                assert!(!DepositFirstLog::<Runtime>::contains_key(0, t.tx_hash));
            }
        });
    }

    #[test]
    fn canonical_failure_only_consumes_its_log_and_mismatched_imports_cannot_arm_position() {
        let (mut ext, _) = ExtBuilder::default().build();
        ext.execute_with(|| {
            let t = transfer(H256::repeat_byte(23));
            let first = DepositPosition { first: 1, index: 1 };
            let secondary = DepositPosition { first: 1, index: 3 };
            let scoped = LoadIncomingRequest::DepositLog(load(&t), secondary);
            assert_err!(
                Bridge::import_incoming_request(
                    bridge_origin(),
                    scoped.clone(),
                    Ok(IncomingRequest::DepositLog(t.clone(), first))
                ),
                Error::<Runtime>::IncomingRequestHashMismatch
            );
            assert_err!(
                Bridge::register_incoming_request(
                    bridge_origin(),
                    IncomingRequest::DepositLog(t.clone(), secondary)
                ),
                Error::<Runtime>::IncomingRequestHashMismatch
            );
            assert!(!DepositFirstLog::<Runtime>::contains_key(0, t.tx_hash));
            assert_ok!(Bridge::import_incoming_request(
                bridge_origin(),
                scoped,
                Err(Error::<Runtime>::UnsupportedAssetId.into())
            ));
            assert!(!Bridge::should_import_deposit_log(0, t.tx_hash, secondary));
            assert!(Bridge::should_import_deposit_log(0, t.tx_hash, first));
            assert_ok!(import(&t, first, None));
            assert_err!(
                import(&t, secondary, None),
                Error::<Runtime>::RequestIsAlreadyRegistered
            );
        });
    }
    #[test]
    fn public_index_hints_and_canonical_imports_respect_each_quarantine_identity() {
        for held in 0..3 {
            let (mut ext, _) = ExtBuilder::default().build();
            ext.execute_with(|| {
                let t = transfer(H256::repeat_byte(24));
                let pos = DepositPosition { first: 1, index: 3 };
                let scoped = pos.replay_key(t.tx_hash);
                let canonical = IncomingRequest::DepositLog(t.clone(), pos);
                let native = OffchainRequest::incoming(canonical.clone()).hash();
                let key = [t.tx_hash, scoped, native][held];
                sp_io::storage::set(
                    &bridge_types::recovery::message_key(GenericNetworkId::EVMLegacy(0), key),
                    b"held",
                );
                let kind = IncomingTransactionRequestKind::TransferAt(pos.index).into();
                let hint = Bridge::request_from_sidechain(
                    RuntimeOrigin::signed(bob()),
                    t.tx_hash,
                    kind,
                    0,
                );
                if held == 2 {
                    assert_ok!(hint);
                    assert_eq!(
                        RequestStatuses::<Runtime>::get(0, scoped),
                        Some(RequestStatus::Pending)
                    );
                } else {
                    assert_err!(hint, Error::<Runtime>::RecoveryHalted);
                    assert!(!RequestStatuses::<Runtime>::contains_key(0, scoped));
                }
                let call = Call::import_incoming_request {
                    load_incoming_request: LoadIncomingRequest::DepositLog(load(&t), pos),
                    incoming_request_result: Ok(canonical),
                };
                assert_err!(
                    Bridge::validate_peer_protocol_call(&Bridge::bridge_account(0).unwrap(), &call),
                    Error::<Runtime>::RecoveryHalted
                );
                assert_err!(import(&t, pos, None), Error::<Runtime>::RecoveryHalted);
                assert!(!DepositFirstLog::<Runtime>::contains_key(0, t.tx_hash));
                assert!(!LoadToIncomingRequestHash::<Runtime>::contains_key(
                    0, scoped
                ));
            });
        }
    }
    #[test]
    fn dropped_batch_import_reopens_its_public_hint_or_rewinds_the_unconsumed_log() {
        use sp_runtime::offchain::storage::StorageValueRef;
        let (mut ext, state) = ExtBuilder::default().build();
        ext.execute_with(|| {
            let tx = H256::repeat_byte(26);
            let t = transfer(tx);
            let first = DepositPosition { first: 1, index: 1 };
            let secondary = DepositPosition { first: 1, index: 4 };
            let cached = |position| {
                let inner = Call::<Runtime>::import_incoming_request {
                    load_incoming_request: LoadIncomingRequest::DepositLog(load(&t), position),
                    incoming_request_result: Ok(IncomingRequest::DepositLog(t.clone(), position)),
                };
                crate::offchain::SignedTransactionData::<Runtime>::new(
                    H256::zero(),
                    None,
                    bridge_multisig::Call::as_multi_threshold_1 {
                        id: Bridge::bridge_account(0).unwrap(),
                        call: Box::new(inner.into()),
                        timepoint: t.timepoint,
                    },
                )
            };
            let cursor_key = crate::eth_scan_cursor_key(0u32);
            let cursor = StorageValueRef::persistent(&cursor_key);
            cursor.set(&500u64);
            // Models a VAL-master deposit seen through a public hint. The ordinary
            // scanner never queries that emitter. Retry through this exact queue key.
            assert_ok!(Bridge::request_from_sidechain(
                RuntimeOrigin::signed(bob()),
                tx,
                IncomingTransactionRequestKind::TransferAt(4).into(),
                0
            ));
            let key = Bridge::handled_request_key(0, secondary.replay_key(tx));
            let handled = StorageValueRef::persistent(key.as_bytes());
            handled.set(&8u64);
            cached(secondary).reschedule();
            assert_eq!(handled.get::<u64>().unwrap(), None);
            assert_eq!(Bridge::eth_scan_cursor(0), Ok(Some(500)));
            assert_ok!(import(&t, secondary, None));
            // Source scanner's raw first import was dropped after the sibling won.
            // There is no queued hint for it. Preserve the existing audited cursor's
            // initialization and rewind this available ordinal.
            cached(first).reschedule();
            assert_eq!(Bridge::eth_scan_cursor(0), Ok(Some(t.at_height)));
            cursor.set(&500u64);
            cached(secondary).reschedule();
            assert_eq!(Bridge::eth_scan_cursor(0), Ok(Some(500)));
            assert!(state.pool_state.read().transactions.is_empty());
        });
    }
}
