// This file is part of the SORA network and Polkaswap app.
// SPDX-License-Identifier: BSD-4-Clause

use super::*;
use crate::tests::{mock::*, ETH_NETWORK_ID};
use crate::WITHDRAWAL_TOPIC;
use sp_core::H160;

fn master() -> H160 {
    crate::val_master::VAL_MASTER_PROXY
}

fn log(height: u64, index: u64, block_hash: u8) -> Log {
    Log {
        address: types::H160(master().0),
        topics: vec![types::H256(WITHDRAWAL_TOPIC.0)],
        data: types::Bytes(vec![index as u8; 32]),
        block_hash: Some(types::H256::repeat_byte(block_hash)),
        block_number: Some(height.into()),
        transaction_hash: Some(types::H256::repeat_byte(0x42)),
        transaction_index: Some(1.into()),
        log_index: Some(index.into()),
        ..Default::default()
    }
}

fn next_slot(scan: &mut Scan, head: u64) -> (Direction, u64, u64) {
    for _ in 0..ORDINARY_PASSES {
        assert!(scan.reserve(head, None).is_none());
    }
    scan.reserve(head, None)
        .expect("expected one reserved VAL-only slot")
}

#[test]
fn split_covers_the_original_cursor_and_follows_new_confirmed_blocks() {
    let mut scan = Scan::new(100);
    let head = 150 + CONFIRMATION_INTERVAL;
    let (forward, from, to) = next_slot(&mut scan, head);
    assert!(forward == Direction::Forward);
    assert_eq!((from, to), (100, 150));
    scan.forward.finish(forward, from, to);
    let (backward, from, to) = next_slot(&mut scan, head + 2);
    assert!(backward == Direction::Backward);
    assert_eq!((from, to), (0, 99));
    scan.backward.finish(backward, from, to);
    assert!(scan.backward.next.is_none());
    let (forward, from, to) = next_slot(&mut scan, head + 2);
    assert!(forward == Direction::Forward);
    assert_eq!((from, to), (151, 152));
    scan.forward.finish(forward, from, to);
    for _ in 0..16 {
        assert!(scan.reserve(head + 2, None).is_none());
    }
    assert_eq!(next_slot(&mut scan, head + 3).1, 153);
}

#[test]
fn rpc_failure_or_block_range_limit_in_one_lane_does_not_starve_the_other() {
    let mut scan = Scan::new(7000);
    let head = 15000;
    let (dir, from, to) = next_slot(&mut scan, head);
    assert!(dir == Direction::Forward);
    assert_eq!((from, to), (7000, 11095));
    scan.forward.reduce_range(from, to);
    let (dir, from, to) = next_slot(&mut scan, head);
    assert!(dir == Direction::Backward);
    assert_eq!((from, to), (2904, 6999));
    // A transient historical failure retains this page, then yields to forward.
    let (dir, from, to) = next_slot(&mut scan, head);
    assert!(dir == Direction::Forward);
    assert_eq!((from, to), (7000, 9047));
    scan.forward.finish(dir, from, to);
    let (dir, from, to) = next_slot(&mut scan, head);
    assert!(dir == Direction::Backward);
    assert_eq!((from, to), (2904, 6999));
}

#[test]
fn sparse_and_repeated_heights_do_not_jump_over_genesis_or_confirmations() {
    let mut scan = Scan::new(0);
    for _ in 0..16 {
        assert!(scan.reserve(CONFIRMATION_INTERVAL - 1, None).is_none());
    }
    let (dir, from, to) = next_slot(&mut scan, CONFIRMATION_INTERVAL);
    assert!(dir == Direction::Forward);
    assert_eq!((from, to), (0, 0));
    scan.forward.finish(dir, from, to);
    assert!(scan.backward.next.is_none());
    assert!(scan.reserve(CONFIRMATION_INTERVAL, None).is_none());
    assert_eq!(next_slot(&mut scan, CONFIRMATION_INTERVAL + 3).1, 1);
}

#[test]
fn recorded_log_position_resumes_without_submission_twice_in_either_direction() {
    for dir in [Direction::Forward, Direction::Backward] {
        let mut c = Cursor::new(Some(20));
        let events = vec![log(20, 7, 2), log(20, 2, 2), log(20, 7, 2)];
        let mut processed = Vec::new();
        let mut imported = |log: &Log| {
            processed.push(log.log_index.unwrap().as_u64());
            Ok(Some(20))
        };
        c.consume::<Runtime>(dir, master(), 20, 20, events.clone(), &mut imported)
            .unwrap();
        assert_eq!(c.next, Some(20));
        // Offchain persistent storage restores both the block identity and its log position.
        let mut c = <Cursor as codec::Decode>::decode(&mut &c.encode()[..]).unwrap();
        c.consume::<Runtime>(dir, master(), 20, 20, events, imported)
            .unwrap();
        if dir == Direction::Forward {
            assert_eq!(processed, vec![2, 7]);
            assert_eq!(c.next, Some(21));
        } else {
            assert_eq!(processed, vec![7, 2]);
            assert_eq!(c.next, Some(19));
        }
        assert!(c.last_log.is_none());
    }
}

#[test]
fn a_replaced_block_cannot_hide_new_log_at_an_old_index() {
    let mut c = Cursor::new(Some(20));
    c.last_log = Some((H256::repeat_byte(1), 10));
    let mut processed = false;
    c.consume::<Runtime>(
        Direction::Forward,
        master(),
        20,
        20,
        vec![log(20, 4, 2)],
        |_| {
            processed = true;
            Ok(Some(20))
        },
    )
    .unwrap();
    assert!(processed);
}

#[test]
fn partial_mixed_or_removed_evidence_preserves_the_page_for_retry() {
    let base = log(20, 2, 2);
    let mut partial = log(20, 3, 2);
    partial.transaction_hash = None;
    let mut removed = log(20, 3, 2);
    removed.removed = Some(true);
    let mut contradictory = base.clone();
    contradictory.data.0[0] ^= 1;
    let mut foreign = base.clone();
    foreign.address = types::H160::repeat_byte(0x44);
    let mut deposit = base.clone();
    deposit.topics = vec![types::H256(crate::DEPOSIT_TOPIC.0)];
    for other in [
        partial,
        removed,
        contradictory,
        foreign,
        deposit,
        log(20, 4, 3),
        log(21, 5, 2),
    ] {
        let mut c = Cursor::new(Some(20));
        let before = c.encode();
        let r = c.consume::<Runtime>(
            Direction::Backward,
            master(),
            0,
            20,
            vec![base.clone(), other],
            |_| panic!("invalid page must fail before an import"),
        );
        assert!(r.is_err());
        assert_eq!(c.encode(), before);
    }
    let mut c = Cursor::new(Some(20));
    let before = c.encode();
    assert!(c
        .consume::<Runtime>(
            Direction::Backward,
            master(),
            0,
            20,
            vec![base.clone()],
            |_| Err(Error::<Runtime>::EthTransactionIsPending)
        )
        .is_err());
    assert_eq!(c.encode(), before);
    c.consume::<Runtime>(Direction::Backward, master(), 0, 20, vec![base], |_| {
        Ok(None)
    })
    .unwrap();
    assert!(c.next.is_none());
}

#[test]
fn malformed_withdrawals_do_not_hide_mints_or_corrupt_exact_retries() {
    let valid = log(20, 5, 2);
    let event = DeferredEvent::identify::<Runtime>(&valid, 7).unwrap();
    let mut short = log(20, 1, 2);
    short.data.0.truncate(31);
    let mut indexed = log(20, 2, 2);
    indexed.topics.push(types::H256::zero());
    let mut oversized_transaction = log(20, 3, 2);
    oversized_transaction.transaction_index = Some((u64::from(u32::MAX) + 1).into());
    let mut oversized_log = log(20, 4, 2);
    oversized_log.log_index = Some(types::U256::from(u64::MAX) + 1);
    let rows = vec![
        short,
        indexed,
        oversized_transaction,
        oversized_log,
        valid.clone(),
    ];
    for direction in [Direction::Forward, Direction::Backward] {
        let mut c = Cursor::new(Some(20));
        let mut observed = Vec::new();
        c.consume::<Runtime>(direction, master(), 20, 20, rows.clone(), |row| {
            observed.push(row.clone());
            Ok(Some(20))
        })
        .unwrap();
        assert_eq!(observed.as_slice(), core::slice::from_ref(&valid));
        assert!(c.last_log.is_none());
        assert_eq!(
            c.next,
            Some(if direction == Direction::Forward {
                21
            } else {
                19
            })
        );
    }
    assert_eq!(
        EthBridge::canonical_val_retry_log(master(), event, event.block, rows).unwrap(),
        Some(valid.clone())
    );
    // A conflicting description at the exact position cannot erase the retry.
    let mut conflict = valid.clone();
    conflict.data.0.clear();
    assert!(EthBridge::canonical_val_retry_log(
        master(),
        event,
        event.block,
        vec![valid, conflict]
    )
    .is_err());
}

#[test]
fn irrelevant_events_have_bounded_cost_and_do_not_block_a_later_eligible_event() {
    let mut c = Cursor::new(Some(20));
    let events: Vec<_> = (0..10).map(|i| log(20, i, 2)).collect();
    let mut work = 0;
    c.consume::<Runtime>(Direction::Forward, master(), 20, 20, events.clone(), |_| {
        work += 1;
        Ok(None)
    })
    .unwrap();
    assert_eq!(work, MAX_EVENTS_PER_PASS);
    assert_eq!(c.last_log, Some((H256::repeat_byte(2), 7)));
    let mut visited = Vec::new();
    c.consume::<Runtime>(Direction::Forward, master(), 20, 20, events, |row| {
        let i = row.log_index.unwrap().as_u64();
        visited.push(i);
        Ok((i == 9).then_some(20))
    })
    .unwrap();
    assert_eq!(visited, vec![8, 9]);
    assert_eq!(c.next, Some(21));
}

#[test]
fn opt_in_is_required_and_priority_passes_cannot_seed_the_val_checkpoint() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        let mut priority = StorageValueRef::persistent(crate::STORAGE_PRIORITY_LEASE_ACTIVE_KEY);
        let key = format!("eth-bridge-ocw::val-mint-scan-v2-0-{:x}", master());
        for _ in 0..16 {
            assert!(!EthBridge::backfill_val_mints(ETH_NETWORK_ID, 999, 2000));
        }
        assert!(StorageValueRef::persistent(key.as_bytes())
            .get::<Scan>()
            .unwrap()
            .is_none());
        crate::ValMasterContractAddress::<Runtime>::put(master());
        crate::ValMasterEpoch::<Runtime>::put(1);
        let domain = crate::ValMasterDomain {
            version: 2,
            chain_id: 1,
            master: master(),
            implementation: H160::repeat_byte(0x35),
            runtime_code_hash: H256::repeat_byte(0x36),
        };
        crate::ValMasterDomainHistory::<Runtime>::insert(1, domain);
        crate::ValMasterSigningDomain::<Runtime>::put(domain);
        priority.set(&true);
        for _ in 0..16 {
            assert!(!EthBridge::backfill_val_mints(ETH_NETWORK_ID, 999, 2000));
        }
        assert!(StorageValueRef::persistent(key.as_bytes())
            .get::<Scan>()
            .unwrap()
            .is_none());
        priority.clear();
        assert!(!EthBridge::backfill_val_mints(
            ETH_NETWORK_ID + 1,
            888,
            2000
        ));
        assert!(!EthBridge::backfill_val_mints(ETH_NETWORK_ID, 50, 2000));
        let orig = StorageValueRef::persistent(key.as_bytes())
            .get::<Scan>()
            .unwrap()
            .unwrap();
        assert_eq!(orig.forward.next, Some(50));
        assert_eq!(orig.backward.next, Some(49));
        assert!(state.http_requests().is_empty());
    });
}

#[test]
fn native_eligibility_or_lost_submission_can_be_rechecked_after_the_original_page() {
    let mut scan = Scan::new(20);
    let head = 30 + CONFIRMATION_INTERVAL;
    let event = log(22, 7, 2);
    let (dir, from, to) = next_slot(&mut scan, head);
    scan.forward
        .consume::<Runtime>(dir, master(), from, to, vec![event.clone()], |_| {
            Scan::defer(&mut scan.deferred, 22);
            Ok(None) // local SORA node has not observed the authorizing request yet
        })
        .unwrap();
    assert_eq!(scan.forward.next, Some(31));
    let (dir, from, to) = next_slot(&mut scan, head);
    assert!(dir == Direction::Recheck);
    assert_eq!((from, to), (22, 22));
    scan.recheck
        .consume::<Runtime>(dir, master(), from, to, vec![event.clone()], |_| {
            Scan::defer(&mut scan.deferred, 22);
            Ok(Some(22)) // submitted to the pool, but not finalized
        })
        .unwrap();

    // Both regular lanes keep their slots. The next sweep can retry the same
    // event if the previous pool transaction expired before acknowledgement.
    let (dir, from, to) = next_slot(&mut scan, head + 1);
    assert!(dir == Direction::Backward);
    scan.backward.finish(dir, from, to);
    let (dir, from, to) = next_slot(&mut scan, head + 1);
    assert!(dir == Direction::Forward);
    scan.forward.finish(dir, from, to);
    let (dir, from, to) = next_slot(&mut scan, head + 1);
    assert!(dir == Direction::Recheck);
    assert_eq!((from, to), (22, 22));
    scan.recheck
        .consume::<Runtime>(dir, master(), from, to, vec![event], |_| {
            // The request is now Done on SORA. No subsequent sweep is required.
            Ok(None)
        })
        .unwrap();
    for _ in 0..16 {
        assert!(scan.reserve(head + 1, None).is_none());
    }
}

#[test]
fn rechecks_are_bounded_and_new_candidates_do_not_preempt_the_current_sweep() {
    let mut scan = Scan::new(15_000);
    let head = 30_000;
    Scan::defer(&mut scan.deferred, 80);
    Scan::defer(&mut scan.deferred, 10_000);
    let (dir, from, to) = next_slot(&mut scan, head);
    assert!(dir == Direction::Recheck);
    assert_eq!((from, to), (10_000, 10_000));
    scan.recheck.finish(dir, from, to);
    Scan::defer(&mut scan.deferred, 25_000);
    for desired in [Direction::Forward, Direction::Backward, Direction::Forward] {
        let (dir, _, _) = next_slot(&mut scan, head);
        assert!(dir == desired);
    }
    let (dir, from, to) = next_slot(&mut scan, head);
    assert!(dir == Direction::Recheck);
    assert_eq!((from, to), (80, 80));
}

#[test]
fn authorized_proxy_scan_retains_its_original_coverage_when_signing_pauses_or_changes() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        let domain = crate::ValMasterDomain {
            version: 2,
            chain_id: 1,
            master: master(),
            implementation: H160::repeat_byte(0x35),
            runtime_code_hash: H256::repeat_byte(0x36),
        };
        crate::ValMasterContractAddress::<Runtime>::put(master());
        EthBridge::set_val_master_domain(RuntimeOrigin::root(), Some(domain)).unwrap();
        assert!(!EthBridge::backfill_val_mints(ETH_NETWORK_ID, 50, 2000));
        EthBridge::set_val_master_domain(RuntimeOrigin::root(), None).unwrap();
        assert!(!EthBridge::backfill_val_mints(ETH_NETWORK_ID, 400, 2100));
        let key = format!("eth-bridge-ocw::val-mint-scan-v2-0-{:x}", master());
        let checkpoint = StorageValueRef::persistent(key.as_bytes());
        let paused = checkpoint.get::<Scan>().unwrap().unwrap();
        assert_eq!(paused.ordinary_left, ORDINARY_PASSES - 2);
        let replacement = crate::ValMasterDomain {
            implementation: H160::repeat_byte(0x70),
            ..domain
        };
        EthBridge::set_val_master_domain(RuntimeOrigin::root(), Some(replacement)).unwrap();
        assert!(!EthBridge::backfill_val_mints(ETH_NETWORK_ID, 500, 2200));
        let cursor = checkpoint.get::<Scan>().unwrap().unwrap();
        assert_eq!(cursor.forward.next, Some(50));
        assert_eq!(cursor.backward.next, Some(49));
        assert_eq!(cursor.ordinary_left, ORDINARY_PASSES - 3);
        assert!(state.http_requests().is_empty());
    });
}

#[test]
fn repeated_retry_hints_are_bounded_without_dropping_a_known_height() {
    let mut ranges = Vec::new();
    let input: Vec<u64> = (0..150).map(|i| i * i * 17 + 20).collect();
    for &height in &input {
        Scan::defer(&mut ranges, height);
        Scan::defer(&mut ranges, height);
    }
    assert_eq!(ranges.len(), MAX_RECHECK_INTERVALS);
    assert!(ranges.windows(2).all(|p| p[0].1 < p[1].0));
    assert!(input
        .iter()
        .all(|height| ranges.iter().any(|(a, b)| (a..=b).contains(&height))));
}

#[test]
fn a_failed_pool_retry_adds_an_exact_val_block_and_leaves_v3_and_scan_seed_alone() {
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        crate::ValMasterContractAddress::<Runtime>::put(master());
        crate::ValMasterEpoch::<Runtime>::put(1);
        let domain = crate::ValMasterDomain {
            version: 2,
            chain_id: 1,
            master: master(),
            implementation: H160::repeat_byte(0x35),
            runtime_code_hash: H256::repeat_byte(0x36),
        };
        crate::ValMasterDomainHistory::<Runtime>::insert(1, domain);
        crate::ValMasterSigningDomain::<Runtime>::put(domain);
        let v3_key = crate::eth_scan_cursor_key(ETH_NETWORK_ID);
        let v3 = StorageValueRef::persistent(&v3_key);
        v3.set(&8000u64);
        let key = format!("eth-bridge-ocw::val-mint-scan-v2-0-{:x}", master());
        let storage = StorageValueRef::persistent(key.as_bytes());
        EthBridge::remember_val_mint_retry(ETH_NETWORK_ID, 9);
        assert!(storage.get::<Scan>().unwrap().is_none());
        assert!(!EthBridge::backfill_val_mints(ETH_NETWORK_ID, 8000, 9000));
        for _ in 0..2 {
            EthBridge::remember_val_mint_retry(ETH_NETWORK_ID, 7);
        }
        let scan = storage.get::<Scan>().unwrap().unwrap();
        assert_eq!(scan.deferred, vec![(7, 7)]);
        assert_eq!(scan.backward.next, Some(7999));
        assert_eq!(scan.forward.next, Some(8000));
        assert_eq!(v3.get::<u64>().unwrap(), Some(8000));
        assert!(state.http_requests().is_empty());
    });
}

#[test]
fn retry_selection_requires_v2_registration_and_an_unblocked_native_val_obligation() {
    use crate::requests::{OutgoingTransfer, RequestStatus};
    let (mut ext, _) = ExtBuilder::default().build();
    ext.execute_with(|| {
        let net = ETH_NETWORK_ID;
        let req = OffchainRequest::from(OutgoingTransfer::<Runtime> {
            from: common::mock::alice(),
            to: H160::repeat_byte(1),
            asset_id: common::VAL,
            amount: 10,
            nonce: 1,
            network_id: net,
            timepoint: Default::default(),
        });
        let hash = req.hash();
        Requests::<Runtime>::insert(net, hash, req);
        RequestStatuses::<Runtime>::insert(net, hash, RequestStatus::ApprovalsReady);
        assert!(!EthBridge::val_mint_recheckable(net, hash));
        crate::ValMasterRequestEpoch::<Runtime>::insert(hash, 1);
        assert!(EthBridge::val_mint_recheckable(net, hash));
        RequestStatuses::<Runtime>::insert(net, hash, RequestStatus::Pending);
        assert!(EthBridge::val_mint_recheckable(net, hash));
        let marker = bridge_types::recovery::hashi_key(net, hash);
        sp_io::storage::set(&marker, &[1]);
        assert!(!EthBridge::val_mint_recheckable(net, hash));
        sp_io::storage::clear(&marker);
        RequestStatuses::<Runtime>::insert(net, hash, RequestStatus::Done);
        assert!(!EthBridge::val_mint_recheckable(net, hash));
    });
}

#[test]
fn permanent_ambiguity_passes_only_that_row_and_transport_errors_hold_the_page() {
    let (mut ext, _) = ExtBuilder::default().build();
    ext.execute_with(|| {
        let q = EventQueue("fixture:exact");
        let mut cursor = Cursor::new(Some(20));
        let first = log(20, 1, 2);
        let second = log(20, 2, 2);
        let event = DeferredEvent::identify::<Runtime>(&first, 5).unwrap();
        for retry in [false, true] {
            let mut observed = Vec::new();
            let result = cursor.consume::<Runtime>(
                Direction::Forward,
                master(),
                20,
                20,
                vec![first.clone(), second.clone()],
                |log| {
                    let (result, _) = q.observe::<Runtime>(log, Some(5), || {
                        let index = log.log_index.unwrap().as_u64();
                        observed.push(index);
                        match (index, retry) {
                            (1, _) => Ok(WithdrawalImport::Deferred),
                            (2, false) => Err(Error::<Runtime>::HttpFetchingError),
                            _ => Ok(WithdrawalImport::Submitted(20)),
                        }
                    })?;
                    Ok(result)
                },
            );
            if retry {
                assert!(result.is_ok());
                assert_eq!(observed, [2]);
                assert_eq!(cursor.next, Some(21));
            } else {
                assert!(result.is_err());
                assert_eq!(observed, [1, 2]);
                assert_eq!(cursor.next, Some(20));
            }
            assert_eq!(q.front().unwrap(), Some(event));
            assert_eq!(q.ends().unwrap().end, 1);
        }
    });
}

#[test]
fn interrupted_fifo_mutations_replay_and_exact_records_rotate_without_loss() {
    let (mut ext, _) = ExtBuilder::default().build();
    ext.execute_with(|| {
        let q = EventQueue("fixture:journal");
        let events: Vec<_> = (1..=40)
            .map(|i| DeferredEvent::identify::<Runtime>(&log(20, i, 2), 9).unwrap())
            .collect();
        q.push(events[0]).unwrap();
        let meta_key = q.meta_key();
        let meta = StorageValueRef::persistent(meta_key.as_bytes());
        let mut ends = q.ends().unwrap();
        ends.pending = Some(QueueChange::Append(events[1]));
        meta.set(&ends);
        // Crash after writing one record; cursor and membership must both recover.
        StorageValueRef::persistent(q.slot_key(ends.end).as_bytes()).set(&events[1]);
        for event in &events {
            q.push(*event).unwrap();
        }
        assert_eq!(q.ends().unwrap().end, events.len() as u64);
        for event in &events {
            assert_eq!(q.front().unwrap(), Some(*event));
            q.finish(*event, true).unwrap();
        }
        let mut ends = q.ends().unwrap();
        ends.pending = Some(QueueChange::Remove(events[0]));
        meta.set(&ends);
        StorageValueRef::persistent(q.member_key(&events[0]).as_bytes()).clear();
        assert!(!q.contains(&events[0]).unwrap());
        for event in &events[1..] {
            assert_eq!(q.front().unwrap(), Some(*event));
            q.finish(*event, false).unwrap();
        }
        assert_eq!(q.front().unwrap(), None);
    });
}

#[test]
fn exact_event_matches_canonical_identity_and_a_reorg_requires_complete_consistent_evidence() {
    let mut row = log(20, 3, 2);
    let event = DeferredEvent::identify::<Runtime>(&row, 9).unwrap();
    let canonical = H256::repeat_byte(2);
    let replaced = H256::repeat_byte(3);
    let locate = |h, rows| EthBridge::canonical_val_retry_log(master(), event, h, rows);
    assert!(locate(canonical, vec![row.clone()]).unwrap().is_some());
    assert!(locate(canonical, vec![]).is_err());
    assert!(locate(replaced, vec![row.clone()]).is_err());
    row.transaction_hash = Some(types::H256::repeat_byte(0x24));
    assert!(locate(canonical, vec![row.clone()]).is_err());
    row.block_hash = Some(types::H256(replaced.0));
    assert!(locate(replaced, vec![row]).unwrap().is_none());
}

#[test]
fn a_deferred_record_cannot_monopolize_ordinary_scans_or_recheck_work() {
    let mut scan = Scan::new(6000);
    Scan::defer(&mut scan.deferred, 75);
    let turns: Vec<_> = (0..160)
        .filter_map(|_| scan.reserve(10000, Some(10)))
        .collect();
    assert!(turns.iter().any(|t| t.0 == Direction::Forward));
    assert!(turns.iter().any(|t| t.0 == Direction::Backward));
    assert!(turns.iter().any(|t| t.0 == Direction::Recheck));
    assert_eq!(turns.iter().filter(|t| t.0 == Direction::Exact).count(), 5);
}

#[test]
fn canonical_withdraw_at_the_master_does_not_schedule_a_mint_recheck() {
    use super::super::val_mint_import::{authorized_mint, queue_evidence};
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        let (_, domain, row, mut tx, mut receipt) = authorized_mint();
        receipt.logs.retain(|entry| entry.same_event(&row));
        tx.input.0[..4].copy_from_slice(&hex_literal::hex!("eea29e3e"));
        queue_evidence(&tx, &receipt, domain, &[0x60, 0x00]);
        let height = row.block_number.unwrap().as_u64();
        let queue = EventQueue("fixture:withdraw");
        assert_eq!(
            queue
                .observe::<Runtime>(&row, Some(7), || {
                    EthBridge::observe_withdrawal_log(
                        &row,
                        ETH_NETWORK_ID,
                        height..=height,
                        &mut BTreeSet::new(),
                    )
                })
                .unwrap(),
            (None, false)
        );
        assert_eq!(queue.front().unwrap(), None);
        assert!(state.pending_txs().is_empty());
    });
}

#[test]
fn deferred_mint_from_an_earlier_authorization_is_observed_after_reauthorization() {
    use super::super::val_mint_import::{authorized_mint, queue_evidence};
    let (mut ext, state) = ExtBuilder::default().build();
    ext.execute_with(|| {
        let (request, domain, row, tx, receipt) = authorized_mint();
        let old = DeferredEvent::identify::<Runtime>(&row, 7).unwrap();
        let replacement = crate::ValMasterDomain {
            implementation: H160::repeat_byte(0xb2),
            ..domain
        };
        EthBridge::set_val_master_domain(RuntimeOrigin::root(), Some(replacement)).unwrap();
        crate::ValMasterRequestEpoch::<Runtime>::insert(request, 8);
        let mut scan = Scan::new(old.height);
        let header = types::Block::<types::H256> {
            number: receipt.block_number,
            hash: receipt.block_hash,
            logs_bloom: Some(Default::default()),
            ..Default::default()
        };
        push_global_json_rpc_response(header);
        push_global_json_rpc_response(vec![row]);
        queue_evidence(&tx, &receipt, domain, &[0x60, 0x00]);
        assert!(EthBridge::retry_val_event(ETH_NETWORK_ID, domain.master, old, &mut scan).unwrap());
        assert_eq!(scan.deferred, vec![(old.height, old.height)]);
        assert_eq!(state.pending_txs().len(), 1);
    });
}
