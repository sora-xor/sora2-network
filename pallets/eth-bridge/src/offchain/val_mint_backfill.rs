// This file is part of the SORA network and Polkaswap app.
// SPDX-License-Identifier: BSD-4-Clause

use super::withdrawal_backfill::{
    validated_withdrawal_page, withdrawal_candidate, MAX_EVENTS_PER_PASS,
};
use super::*;
use crate::types;

const ORDINARY_PASSES: u8 = 7;
const MAX_RANGE: u64 = 4096;
const PAGES_BEFORE_GROWTH: u8 = 32;
const MAX_RECHECK_INTERVALS: usize = 32;

#[derive(Clone, Copy, Eq, PartialEq)]
enum Direction {
    Forward,
    Backward,
    Recheck,
    Exact,
}

#[derive(codec::Decode, Encode, Clone, Copy, PartialEq, Eq, Debug)]
struct DeferredEvent {
    height: u64,
    block: H256,
    tx: H256,
    index: u64,
    request: H256,
    epoch: u64,
}

impl DeferredEvent {
    // Only a validated and representable Withdrawal(bytes32) is enqueued.
    fn identify<T: Config>(log: &Log, epoch: u64) -> Result<Self, Error<T>> {
        Ok(Self {
            height: log
                .block_number
                .ok_or(Error::<T>::EthTransactionIsPending)?
                .as_u64(),
            block: H256(log.block_hash.ok_or(Error::<T>::EthTransactionIsPending)?.0),
            tx: H256(
                log.transaction_hash
                    .ok_or(Error::<T>::EthTransactionIsPending)?
                    .0,
            ),
            index: u64::try_from(log.log_index.ok_or(Error::<T>::EthTransactionIsPending)?)
                .map_err(|_| Error::<T>::InvalidUint)?,
            request: H256(
                log.data
                    .0
                    .as_slice()
                    .try_into()
                    .map_err(|_| Error::<T>::JsonDeserializationError)?,
            ),
            epoch,
        })
    }
}

#[derive(codec::Decode, Encode, Clone, Copy)]
enum QueueChange {
    Append(DeferredEvent),
    Rotate(DeferredEvent),
    Remove(DeferredEvent),
}

#[derive(codec::Decode, Encode, Default)]
struct Ends {
    front: u64,
    end: u64,
    pending: Option<QueueChange>,
}

// Records and the deduplication index have fixed size. A scan or a retry touches
// a constant number of records even if many genuine payouts are ambiguous.
struct EventQueue<'a>(&'a str);

impl EventQueue<'_> {
    fn meta_key(&self) -> String {
        format!("{}:fifo", self.0)
    }
    fn slot_key(&self, slot: u64) -> String {
        format!("{}:slot:{slot}", self.0)
    }
    fn member_key(&self, event: &DeferredEvent) -> String {
        format!("{}:event:{:x}", self.0, H256(blake2_256(&event.encode())))
    }
    fn ends(&self) -> Result<Ends, ()> {
        let mut ends = StorageValueRef::persistent(self.meta_key().as_bytes())
            .get::<Ends>()
            .map_err(|_| ())?
            .unwrap_or_default();
        if ends.front > ends.end {
            return Err(());
        }
        if ends.pending.is_some() {
            self.apply(&mut ends)?;
        }
        Ok(ends)
    }
    fn at(&self, slot: u64) -> Result<DeferredEvent, ()> {
        StorageValueRef::persistent(self.slot_key(slot).as_bytes())
            .get::<DeferredEvent>()
            .map_err(|_| ())?
            .ok_or(())
    }
    fn front(&self) -> Result<Option<DeferredEvent>, ()> {
        let ends = self.ends()?;
        (ends.front < ends.end)
            .then(|| self.at(ends.front))
            .transpose()
    }
    fn contains(&self, event: &DeferredEvent) -> Result<bool, ()> {
        let ends = self.ends()?;
        let slot = StorageValueRef::persistent(self.member_key(event).as_bytes())
            .get::<u64>()
            .map_err(|_| ())?;
        match slot {
            None => Ok(false),
            Some(i) if (ends.front..ends.end).contains(&i) && self.at(i)? == *event => Ok(true),
            Some(_) => Err(()),
        }
    }
    fn apply(&self, ends: &mut Ends) -> Result<(), ()> {
        let change = ends.pending.ok_or(())?;
        let (append, remove, event) = match change {
            QueueChange::Append(e) => (true, false, e),
            QueueChange::Rotate(e) => (true, true, e),
            QueueChange::Remove(e) => (false, true, e),
        };
        if (remove && ends.front == ends.end) || (append && ends.end == u64::MAX) {
            return Err(());
        }
        if append {
            StorageValueRef::persistent(self.slot_key(ends.end).as_bytes()).set(&event);
            StorageValueRef::persistent(self.member_key(&event).as_bytes()).set(&ends.end);
            ends.end += 1;
        } else {
            StorageValueRef::persistent(self.member_key(&event).as_bytes()).clear();
        }
        if remove {
            StorageValueRef::persistent(self.slot_key(ends.front).as_bytes()).clear();
            ends.front += 1;
        }
        ends.pending = None;
        StorageValueRef::persistent(self.meta_key().as_bytes()).set(ends);
        Ok(())
    }
    fn change(&self, mut ends: Ends, change: QueueChange) -> Result<(), ()> {
        ends.pending = Some(change);
        // Replay the intent at startup if interrupted before publishing the new ends.
        StorageValueRef::persistent(self.meta_key().as_bytes()).set(&ends);
        self.apply(&mut ends)
    }
    fn push(&self, event: DeferredEvent) -> Result<(), ()> {
        if self.contains(&event)? {
            return Ok(());
        }
        self.change(self.ends()?, QueueChange::Append(event))
    }
    // A deferred event is durably recorded before the ordinary lane passes it.
    fn observe<T: Config>(
        &self,
        log: &Log,
        epoch: Option<u64>,
        import: impl FnOnce() -> Result<WithdrawalImport, Error<T>>,
    ) -> Result<(Option<u64>, bool), Error<T>> {
        let event = epoch
            .map(|e| DeferredEvent::identify::<T>(log, e))
            .transpose()?;
        if let Some(e) = event {
            if self
                .contains(&e)
                .map_err(|_| Error::<T>::ReadStorageError)?
            {
                return Ok((None, false));
            }
        }
        match import()? {
            WithdrawalImport::Deferred => {
                self.push(event.ok_or(Error::<T>::ReadStorageError)?)
                    .map_err(|_| Error::<T>::ReadStorageError)?;
                Ok((None, false))
            }
            WithdrawalImport::Submitted(h) => Ok((Some(h), true)),
            WithdrawalImport::Skipped => Ok((None, true)),
            WithdrawalImport::OtherMethod => Ok((None, false)),
        }
    }
    fn finish(&self, event: DeferredEvent, keep: bool) -> Result<(), ()> {
        let ends = self.ends()?;
        if ends.front == ends.end || self.at(ends.front)? != event {
            return Err(());
        }
        if keep && ends.end - ends.front == 1 {
            return Ok(());
        }
        self.change(
            ends,
            if keep {
                QueueChange::Rotate(event)
            } else {
                QueueChange::Remove(event)
            },
        )
    }
}

#[derive(codec::Decode, Encode)]
struct Cursor {
    next: Option<u64>,
    // Resume within the same canonical block; re-scan a replacement block from the beginning.
    last_log: Option<(H256, u64)>,
    width: u64,
    pages_until_growth: u8,
}

impl Cursor {
    fn new(next: Option<u64>) -> Self {
        Self {
            next,
            last_log: None,
            width: MAX_RANGE,
            pages_until_growth: PAGES_BEFORE_GROWTH,
        }
    }

    fn range(&self, direction: Direction, confirmed: u64) -> Option<(u64, u64)> {
        let at = self.next.filter(|n| *n <= confirmed)?;
        let span = self.width.clamp(1, MAX_RANGE) - 1;
        Some(match direction {
            Direction::Forward => (at, at.saturating_add(span).min(confirmed)),
            Direction::Backward | Direction::Recheck | Direction::Exact => {
                (at.saturating_sub(span), at)
            }
        })
    }

    fn finish(&mut self, direction: Direction, from: u64, to: u64) {
        self.next = match direction {
            Direction::Forward => to.checked_add(1),
            Direction::Backward | Direction::Recheck | Direction::Exact => from.checked_sub(1),
        };
        self.last_log = None;
        self.pages_until_growth = self.pages_until_growth.saturating_sub(1);
        if self.pages_until_growth == 0 {
            self.width = self.width.saturating_mul(2).clamp(1, MAX_RANGE);
            self.pages_until_growth = PAGES_BEFORE_GROWTH;
        }
    }

    fn reduce_range(&mut self, from: u64, to: u64) {
        self.width = ((to - from + 1) / 2).max(1);
        self.pages_until_growth = PAGES_BEFORE_GROWTH;
    }

    fn seen(&self, direction: Direction, height: u64, hash: H256, index: u64) -> bool {
        self.next == Some(height)
            && self.last_log.is_some_and(|(old_hash, old_index)| {
                old_hash == hash
                    && match direction {
                        Direction::Forward => index <= old_index,
                        Direction::Backward | Direction::Recheck | Direction::Exact => {
                            index >= old_index
                        }
                    }
            })
    }

    fn consume<T: Config>(
        &mut self,
        direction: Direction,
        master: sp_core::H160,
        from: u64,
        to: u64,
        logs: Vec<Log>,
        mut import: impl FnMut(&Log) -> Result<Option<u64>, Error<T>>,
    ) -> Result<(), Error<T>> {
        let mut ordered: Vec<_> = validated_withdrawal_page::<T>(master, from, to, logs)?
            .into_iter()
            .filter_map(withdrawal_candidate)
            .filter(|(height, index, hash, _)| !self.seen(direction, *height, *hash, *index))
            .collect();
        if direction != Direction::Forward {
            ordered.reverse();
        }
        let count = ordered.len();
        for (n, (height, index, hash, log)) in ordered.into_iter().enumerate() {
            // Use the same canonical receipt, request, replay and quarantine
            // checks as live imports. A retryable error leaves this event eligible.
            let submitted = import(&log)?.is_some();
            if submitted || n + 1 == MAX_EVENTS_PER_PASS {
                if n + 1 < count {
                    self.next = Some(height);
                    self.last_log = Some((hash, index));
                    return Ok(());
                }
                break;
            }
        }
        self.finish(direction, from, to);
        Ok(())
    }
}

#[derive(codec::Decode, Encode)]
struct Scan {
    forward: Cursor,
    backward: Cursor,
    // The recheck sweeps a bounded interval of heights. Newly deferred heights
    // accumulate separately so a busy tip cannot repeatedly restart that sweep.
    recheck: Cursor,
    recheck_floor: u64,
    active_intervals: Vec<(u64, u64)>,
    deferred: Vec<(u64, u64)>,
    ordinary_scans_before_recheck: u8,
    backward_next: bool,
    ordinary_left: u8,
    ordinary_scans_before_exact: u8,
}

impl Scan {
    fn new(live_from: u64) -> Self {
        Self {
            forward: Cursor::new(Some(live_from)),
            backward: Cursor::new(live_from.checked_sub(1)),
            recheck: Cursor::new(None),
            recheck_floor: 0,
            active_intervals: Vec::new(),
            deferred: Vec::new(),
            ordinary_scans_before_recheck: 0,
            backward_next: false,
            ordinary_left: ORDINARY_PASSES,
            ordinary_scans_before_exact: 0,
        }
    }

    fn defer(intervals: &mut Vec<(u64, u64)>, height: u64) {
        if intervals
            .iter()
            .any(|&(lo, hi)| (lo..=hi).contains(&height))
        {
            return;
        }
        let index = intervals.partition_point(|&(_, hi)| hi < height);
        intervals.insert(index, (height, height));
        // Exact singleton blocks stay independent even when separated by years.
        // Under pressure, coalesce the closest pair rather than dropping work.
        if intervals.len() > MAX_RECHECK_INTERVALS {
            let i = intervals
                .windows(2)
                .enumerate()
                .min_by_key(|(_, pair)| pair[1].0 - pair[0].1)
                .map(|(i, _)| i)
                .unwrap_or(0);
            intervals[i].1 = intervals.remove(i + 1).1;
        }
    }

    fn recheck_range(&mut self, confirmed: u64) -> Option<(u64, u64)> {
        if self
            .recheck
            .next
            .is_none_or(|height| height < self.recheck_floor)
        {
            if self.active_intervals.is_empty() {
                self.active_intervals = core::mem::take(&mut self.deferred);
            }
            let (low, high) = self.active_intervals.pop()?;
            self.recheck = Cursor::new(Some(high));
            self.recheck_floor = low;
        }
        let (from, to) = self.recheck.range(Direction::Recheck, confirmed)?;
        Some((from.max(self.recheck_floor), to))
    }

    fn reserve(&mut self, head: u64, exact_height: Option<u64>) -> Option<(Direction, u64, u64)> {
        let confirmed = head.checked_sub(CONFIRMATION_INTERVAL)?;
        let forward = self.forward.range(Direction::Forward, confirmed);
        let backward = self.backward.range(Direction::Backward, confirmed);
        let regular = match (forward, backward) {
            (Some(_), Some(b)) if self.backward_next => Some((Direction::Backward, b)),
            (Some(f), _) => Some((Direction::Forward, f)),
            (None, Some(b)) => Some((Direction::Backward, b)),
            (None, None) => None,
        };
        let recheck = self.recheck_range(confirmed);
        let regular = match (regular, recheck) {
            (Some(_), Some(r)) if self.ordinary_scans_before_recheck == 0 => {
                Some((Direction::Recheck, r))
            }
            (Some(r), _) => Some(r),
            (None, Some(r)) => Some((Direction::Recheck, r)),
            (None, None) => None,
        };
        let (direction, (from, to)) = match (regular, exact_height.filter(|n| *n <= confirmed)) {
            (Some(r), Some(_)) if self.ordinary_scans_before_exact > 0 => r,
            (_, Some(h)) => (Direction::Exact, (h, h)),
            (Some(r), None) => r,
            _ => return None,
        };
        if self.ordinary_left > 0 {
            self.ordinary_left -= 1;
            return None;
        }
        self.ordinary_left = ORDINARY_PASSES;
        // Alternate even after RPC failures. Each lane owns its own checkpoint and range.
        if direction == Direction::Exact {
            self.ordinary_scans_before_exact = 3;
            return Some((direction, from, to));
        }
        self.ordinary_scans_before_exact = self.ordinary_scans_before_exact.saturating_sub(1);
        if direction == Direction::Recheck {
            self.ordinary_scans_before_recheck = 3;
        } else {
            self.ordinary_scans_before_recheck =
                self.ordinary_scans_before_recheck.saturating_sub(1);
            self.backward_next = direction == Direction::Forward;
        }
        Some((direction, from, to))
    }
}

impl<T: Config> Pallet<T> {
    fn val_mint_recheckable(network: T::NetworkId, hash: H256) -> bool {
        // Only a V2-authorized obligation can have a verifiable V2 payout. Use
        // the same scoped hold checks as acknowledgement, including reapprovals.
        crate::ValMasterRequestEpoch::<T>::contains_key(hash)
            && matches!(
                RequestStatuses::<T>::get(network, hash),
                Some(
                    crate::requests::RequestStatus::Pending
                        | crate::requests::RequestStatus::ApprovalsReady
                )
            )
            && matches!(Requests::<T>::get(network, hash),
                Some(OffchainRequest::Outgoing(OutgoingRequest::Transfer(t), stored))
                    if stored == hash && t.network_id == network && t.uses_legacy_master_contract_path())
            && Self::ensure_val_approval_or_settlement(network, hash).is_ok()
    }

    fn val_scan_key(network: T::NetworkId) -> Option<String> {
        Self::val_mint_scan_master(network)
            .map(|master| format!("eth-bridge-ocw::val-mint-scan-v2-{network:?}-{master:x}"))
    }

    /// The receipt scanner retains the original cursor across a signing pause or epoch change.
    pub(super) fn remember_val_mint_retry(network: T::NetworkId, height: u64) {
        if let Some(key) = Self::val_scan_key(network) {
            let storage = StorageValueRef::persistent(key.as_bytes());
            if let Ok(Some(mut scan)) = storage.get::<Scan>() {
                Scan::defer(&mut scan.deferred, height);
                storage.set(&scan);
            }
        }
    }

    fn canonical_val_retry_log(
        master: sp_core::H160,
        event: DeferredEvent,
        block: H256,
        rows: Vec<Log>,
    ) -> Result<Option<Log>, Error<T>> {
        let rows = validated_withdrawal_page::<T>(master, event.height, event.height, rows)?;
        ensure!(
            !block.is_zero() && rows.iter().all(|r| r.2 == block),
            Error::<T>::JsonDeserializationError
        );
        if block != event.block {
            return Ok(None);
        }
        let row = rows
            .into_iter()
            .filter_map(withdrawal_candidate)
            .find(|r| r.1 == event.index)
            .ok_or(Error::<T>::JsonDeserializationError)?
            .3;
        ensure!(
            DeferredEvent::identify::<T>(&row, event.epoch)? == event,
            Error::<T>::JsonDeserializationError
        );
        Ok(Some(row))
    }

    // A verified different method or a canonical replacement also resolves this
    // event. Missing, malformed or contradictory observations remain queued.
    fn retry_val_event(
        network: T::NetworkId,
        master: sp_core::H160,
        event: DeferredEvent,
        scan: &mut Scan,
    ) -> Result<bool, Error<T>> {
        if matches!(
            RequestStatuses::<T>::get(network, event.request),
            Some(crate::requests::RequestStatus::Done)
        ) {
            return Ok(true);
        }
        let header: crate::types::BlockHeader = Self::eth_json_rpc_request(
            "eth_getBlockByNumber",
            &(types::BlockNumber::from(event.height), false),
            network,
        )?;
        let block = header
            .hash
            .filter(|h| !h.is_zero())
            .ok_or(Error::<T>::EthTransactionIsPending)?;
        ensure!(
            header.number.is_some_and(|n| n.as_u64() == event.height),
            Error::<T>::JsonDeserializationError
        );
        let Some(row) = Self::canonical_val_retry_log(
            master,
            event,
            H256(block.0),
            Self::load_val_mint_logs(network, event.height, event.height)?,
        )?
        else {
            Scan::defer(&mut scan.deferred, event.height);
            return Ok(true);
        };
        // The event's observed epoch is provenance. Receipt verification checks the
        // implementation and the authorization recorded for this request at payout.
        let result = Self::observe_withdrawal_log(
            &row,
            network,
            event.height..=event.height,
            &mut BTreeSet::new(),
        )?;
        if matches!(result, WithdrawalImport::Submitted(_)) {
            Scan::defer(&mut scan.deferred, event.height);
            return Ok(true);
        }
        Ok(matches!(result, WithdrawalImport::OtherMethod))
    }

    /// Run after the existing V3 historical slot. The two VAL cursors never write the V3 cursor.
    pub(super) fn backfill_val_mints(
        network_id: T::NetworkId,
        live_from: u64,
        current_eth_height: u64,
    ) -> bool {
        if network_id != T::GetEthNetworkId::get()
            || !matches!(
                StorageValueRef::persistent(crate::STORAGE_PRIORITY_LEASE_ACTIVE_KEY).get::<bool>(),
                Ok(None | Some(false))
            )
        {
            return false;
        }
        let Some(master) = Self::val_mint_scan_master(network_id) else {
            return false;
        };
        let key = format!("eth-bridge-ocw::val-mint-scan-v2-{network_id:?}-{master:x}");
        let storage = StorageValueRef::persistent(key.as_bytes());
        let mut scan = match storage.get::<Scan>() {
            Ok(Some(scan)) => scan,
            Ok(None) => Scan::new(live_from),
            Err(_) => {
                warn!("Unreadable VAL scan checkpoint on network {network_id:?}");
                return false;
            }
        };
        let queue = EventQueue(&key);
        let Ok(front) = queue.front() else {
            warn!("Unreadable VAL event queue on network {network_id:?}");
            return false;
        };
        let Some((direction, from, to)) = scan.reserve(current_eth_height, front.map(|e| e.height))
        else {
            storage.set(&scan);
            return false;
        };
        if direction == Direction::Exact {
            // reserve selects an exact turn only if the front record is confirmed.
            if let Some(event) = front {
                let keep = match Self::retry_val_event(network_id, master, event, &mut scan) {
                    Ok(resolved) => !resolved,
                    Err(error) => {
                        warn!("Retrying deferred VAL mint on network {network_id:?}, block {from}: {error:?}");
                        true
                    }
                };
                // Publish any rediscovery hint (including reorgs) before retiring the identity.
                storage.set(&scan);
                if queue.finish(event, keep).is_err() {
                    warn!("Unreadable VAL retry queue on network {network_id:?}");
                }
            }
            return true;
        }
        let cursor = match direction {
            Direction::Forward => &mut scan.forward,
            Direction::Backward => &mut scan.backward,
            Direction::Recheck => &mut scan.recheck,
            Direction::Exact => unreachable!("handled above"),
        };
        match Self::discover_contract_logs(
            network_id,
            from,
            to,
            master,
            &[types::H256(crate::WITHDRAWAL_TOPIC.0)],
        ) {
            Ok(logs) => {
                let mut seen = BTreeSet::new();
                if let Err(error) = cursor.consume::<T>(direction, master, from, to, logs, |log| {
                    let hash = H256::from_slice(&log.data.0);
                    let epoch = crate::ValMasterRequestEpoch::<T>::get(hash);
                    let (result, revisit) = queue.observe::<T>(log, epoch, || {
                        Self::observe_withdrawal_log(log, network_id, from..=to, &mut seen)
                    })?;
                    if revisit && Self::val_mint_recheckable(network_id, hash) {
                        let height = log
                            .block_number
                            .ok_or(Error::<T>::EthTransactionIsPending)?
                            .as_u64();
                        Scan::defer(&mut scan.deferred, height);
                    }
                    Ok(result)
                }) {
                    warn!("Retrying VAL mint logs on network {network_id:?}, blocks {from}..={to}: {error:?}");
                }
            }
            Err(Error::<T>::HttpResponseTooLarge) => {
                cursor.reduce_range(from, to);
                if from == to {
                    warn!("VAL mint provider cannot return even one block on network {network_id:?}, block {from}; preserving the checkpoint");
                }
            }
            Err(error) => {
                warn!("VAL mint log query failed on network {network_id:?}, blocks {from}..={to}: {error:?}");
            }
        }
        storage.set(&scan);
        true
    }
}

#[cfg(test)]
#[path = "../tests/val_mint_backfill.rs"]
mod tests;
