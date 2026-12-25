// This file is part of the SORA network and Polkaswap app.
// SPDX-License-Identifier: BSD-4-Clause

use super::*;
use crate::{types, WITHDRAWAL_TOPIC};

pub(super) const MAX_EVENTS_PER_PASS: usize = 8;
const LIVE_PASSES: u8 = 7;
const MAX_RANGE: u64 = 4096;
const PAGES_BEFORE_GROWTH: u8 = 32;

pub(super) fn validated_withdrawal_page<T: Config>(
    contract: sp_core::H160,
    from: u64,
    to: u64,
    logs: Vec<Log>,
) -> Result<Vec<(u64, types::U256, H256, Log)>, Error<T>> {
    let mut ordered = Vec::with_capacity(logs.len());
    // Validate the response before recording any progress or submitting an import.
    for log in logs {
        ensure!(
            !log.is_removed()
                && log.address.0 == contract.0
                && log.topics.first() == Some(&types::H256(WITHDRAWAL_TOPIC.0)),
            Error::<T>::JsonDeserializationError
        );
        let height = log
            .block_number
            .ok_or(Error::<T>::EthTransactionIsPending)?
            .as_u64();
        let hash = H256(log.block_hash.ok_or(Error::<T>::EthTransactionIsPending)?.0);
        let index = log.log_index.ok_or(Error::<T>::EthTransactionIsPending)?;
        ensure!(
            (from..=to).contains(&height)
                && !hash.is_zero()
                && log.transaction_hash.is_some_and(|tx| !tx.is_zero())
                && log.transaction_index.is_some(),
            Error::<T>::JsonDeserializationError
        );
        ordered.push((height, index, hash, log));
    }
    ordered.sort_unstable_by_key(|(height, index, _, _)| (*height, *index));
    for pair in ordered.windows(2) {
        let (a_height, a_index, a_hash, a) = &pair[0];
        let (b_height, b_index, b_hash, b) = &pair[1];
        ensure!(
            a_height != b_height || (a_hash == b_hash && (a_index != b_index || a.same_event(b))),
            Error::<T>::JsonDeserializationError
        );
    }
    ordered.dedup_by(|a, b| (a.0, a.1) == (b.0, b.1));
    Ok(ordered)
}

// eth_getLogs filters by the first topic. An indexed variant or a different
// payload can occupy a real log position without representing Withdrawal(bytes32).
// Discard it only after checking the page for conflicting data at that position.
pub(super) fn withdrawal_candidate(
    (height, index, block, log): (u64, types::U256, H256, Log),
) -> Option<(u64, u64, H256, Log)> {
    if log.topics.len() != 1 || log.data.0.len() != 32 {
        return None;
    }
    // SORA v2 sidechain timepoints carry a u32 transaction index. Both
    // backfill cursors persist the log ordinal as a u64.
    u32::try_from(log.transaction_index?.as_u64()).ok()?;
    Some((height, u64::try_from(index).ok()?, block, log))
}

#[derive(codec::Decode, Encode)]
struct Backfill {
    // None is a durable completion marker, including for a live scan starting at genesis.
    next_block: Option<u64>,
    before_log_index: Option<u64>,
    range: u64,
    pages_until_growth: u8,
    live_passes_left: u8,
}

impl Backfill {
    fn new(live_from: u64) -> Self {
        Self {
            next_block: live_from.checked_sub(1),
            before_log_index: None,
            range: MAX_RANGE,
            pages_until_growth: PAGES_BEFORE_GROWTH,
            live_passes_left: LIVE_PASSES,
        }
    }

    fn finished_page(&mut self, from: u64) {
        self.next_block = from.checked_sub(1);
        self.before_log_index = None;
        self.pages_until_growth = self.pages_until_growth.saturating_sub(1);
        if self.pages_until_growth == 0 {
            self.range = self.range.saturating_mul(2).min(MAX_RANGE);
            self.pages_until_growth = PAGES_BEFORE_GROWTH;
        }
    }
}

impl<T: Config> Pallet<T> {
    /// Reserve one log query every eighth regular network pass. Pending multisig
    /// rechecks keep their existing slot. Each history turn reads at most one receipt.
    pub(super) fn backfill_withdrawals(
        network_id: T::NetworkId,
        live_from: u64,
        current_eth_height: u64,
    ) -> bool {
        // The priority scanner substitutes a temporary Ethereum cursor for this
        // invocation. Only an ordinary turn can establish the historical gap.
        if network_id == T::GetEthNetworkId::get()
            && StorageValueRef::persistent(crate::STORAGE_PRIORITY_LEASE_ACTIVE_KEY).get::<bool>()
                == Ok(Some(true))
        {
            return false;
        }
        let contract = Self::bridge_contract_address(network_id);
        let key = format!("eth-bridge-ocw::withdrawal-backfill-v1-{network_id:?}-{contract:x}");
        let mut storage = StorageValueRef::persistent(key.as_bytes());
        let mut scan = get_storage_value_or_clear::<Backfill>(&mut storage, "withdrawal backfill")
            .unwrap_or_else(|| {
                let initial = Backfill::new(live_from);
                storage.set(&initial);
                initial
            });
        let Some(to) = scan.next_block else {
            return false;
        };
        // A newly initialized live cursor can be at the EVM head. Retain the
        // entire gap below that cursor while its newest block gains confirmations.
        if current_eth_height.saturating_sub(to) < CONFIRMATION_INTERVAL {
            return false;
        }
        if scan.live_passes_left > 0 {
            scan.live_passes_left -= 1;
            storage.set(&scan);
            return false;
        }

        scan.live_passes_left = LIVE_PASSES;
        let from = to.saturating_sub(scan.range.clamp(1, MAX_RANGE) - 1);
        let result =
            Self::load_bridge_logs(network_id, from, to, vec![types::H256(WITHDRAWAL_TOPIC.0)]);
        match result {
            Ok(logs) => {
                let resume_key = format!("{key}:resume");
                let resume = StorageValueRef::persistent(resume_key.as_bytes());
                if let Err(error) = Self::import_historical_withdrawal(
                    network_id, &mut scan, &resume, from, to, logs,
                ) {
                    warn!("Retrying withdrawal backfill for network {network_id:?}, blocks {from}..={to}: {error:?}");
                }
            }
            Err(Error::<T>::HttpResponseTooLarge) => {
                scan.range = ((to - from + 1) / 2).max(1);
                scan.pages_until_growth = PAGES_BEFORE_GROWTH;
                warn!("Withdrawal backfill log limit on network {network_id:?}, blocks {from}..={to}; retrying with {} block(s)", scan.range);
            }
            Err(error) => {
                warn!("Withdrawal backfill log query failed on network {network_id:?}, blocks {from}..={to}: {error:?}");
            }
        }
        storage.set(&scan);
        true
    }

    fn import_historical_withdrawal(
        network_id: T::NetworkId,
        scan: &mut Backfill,
        resume: &StorageValueRef<'_>,
        from: u64,
        to: u64,
        mut logs: Vec<Log>,
    ) -> Result<(), Error<T>> {
        let contract = Self::bridge_contract_address(network_id);
        // The V3 scanner historically ignores entries outside its contract/topic
        // filter and removed logs. Only mined withdrawals participate in this page.
        logs.retain(|log| {
            !log.is_removed()
                && log.address.0 == contract.0
                && log.topics.first() == Some(&types::H256(WITHDRAWAL_TOPIC.0))
        });
        let rows = validated_withdrawal_page::<T>(contract, from, to, logs)?;
        // An older checkpoint has no block identity. Revisit that one block in
        // full, as for a reorg or an interrupted two-key checkpoint write.
        let before = scan.before_log_index.and_then(|limit| {
            let (height, index, block) = resume.get::<(u64, u64, H256)>().ok().flatten()?;
            (height == to && index == limit).then_some((limit, block))
        });
        let mut events = rows
            .into_iter()
            .rev()
            .filter_map(withdrawal_candidate)
            .filter(|(height, index, block, _)| {
                *height != to
                    || before.is_none_or(|(limit, saved)| *block != saved || *index < limit)
            })
            .enumerate()
            .peekable();
        let mut seen = BTreeSet::new();
        while let Some((n, (height, index, block, log))) = events.next() {
            let submitted =
                Self::import_withdrawal_log(&log, network_id, from..=to, &mut seen)?.is_some();
            if submitted {
                info!("Submitted historical Hashi withdrawal from network {network_id:?}, block {height}, log {index}");
            }
            if submitted || n + 1 == MAX_EVENTS_PER_PASS {
                if events.peek().is_some() {
                    resume.set(&(height, index, block));
                    scan.next_block = Some(height);
                    scan.before_log_index = Some(index);
                    return Ok(());
                }
                break;
            }
        }
        scan.finished_page(from);
        if scan.next_block.is_none() {
            info!("Completed Hashi withdrawal backfill for network {network_id:?}");
        }
        Ok(())
    }
}
