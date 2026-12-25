// SPDX-License-Identifier: BSD-4-Clause

use super::*;
use crate::requests::{CurrencyIdEncoded, OutgoingTransferEncoded};
use ethabi::Token;

/// The calldata comes from an independent ABI encoder, as it would from the client.
pub(crate) fn synthetic_mint_evidence(
    master: H160,
    expected: &OutgoingTransferEncoded,
    height: u64,
) -> (Log, Transaction, TransactionReceipt) {
    let CurrencyIdEncoded::TokenAddress(token) = expected.currency_id else {
        panic!("a VAL master mint uses the token address")
    };
    let mut input = hex!("78749620").to_vec();
    input.extend(ethabi::encode(&[
        Token::Address(types::H160(token.0)),
        Token::Uint(types::U256(expected.amount.0)),
        Token::Address(types::H160(expected.to.0)),
        Token::FixedBytes(expected.tx_hash.0.to_vec()),
        Token::Array(
            [27, 28, 27]
                .into_iter()
                .map(|v: u8| Token::Uint(v.into()))
                .collect(),
        ),
        Token::Array(
            [1, 2, 3]
                .into_iter()
                .map(|v| Token::FixedBytes(vec![v; 32]))
                .collect(),
        ),
        Token::Array(
            [4, 5, 6]
                .into_iter()
                .map(|v| Token::FixedBytes(vec![v; 32]))
                .collect(),
        ),
        Token::Address(types::H160(expected.from.0)),
    ]));
    let tx = Transaction {
        hash: types::H256::repeat_byte(0x67),
        block_hash: Some(types::H256::repeat_byte(0x45)),
        block_number: Some(height.into()),
        transaction_index: Some(1.into()),
        from: types::H160::repeat_byte(0xa2),
        to: Some(types::H160(master.0)),
        input: types::Bytes(input),
        ..Default::default()
    };
    let log = Log {
        address: types::H160(master.0),
        topics: vec![types::H256(WITHDRAWAL_TOPIC.0)],
        data: types::Bytes(expected.tx_hash.0.to_vec()),
        transaction_hash: Some(tx.hash),
        transaction_index: tx.transaction_index,
        block_number: tx.block_number,
        block_hash: tx.block_hash,
        log_index: Some(3.into()),
        removed: Some(false),
        ..Default::default()
    };
    let effect = Log {
        address: types::H160(token.0),
        topics: vec![
            TRANSFER,
            types::H256::zero(),
            types::H256::from(types::H160(expected.to.0)),
        ],
        data: types::Bytes(expected.amount.to_big_endian().to_vec()),
        log_index: Some(2.into()),
        ..log.clone()
    };
    let receipt = TransactionReceipt {
        transaction_hash: tx.hash,
        transaction_index: 1.into(),
        block_hash: tx.block_hash,
        block_number: tx.block_number,
        from: tx.from,
        to: tx.to,
        status: Some(1.into()),
        logs: vec![effect, log.clone()],
        ..Default::default()
    };
    (log, tx, receipt)
}

fn expected() -> OutgoingTransferEncoded {
    OutgoingTransferEncoded {
        currency_id: CurrencyIdEncoded::TokenAddress(crate::val_master::VAL_TOKEN),
        amount: U256::from(u128::MAX) + U256::one(),
        to: H160::repeat_byte(0x73),
        from: H160::repeat_byte(0x81),
        tx_hash: H256::repeat_byte(0x14),
        network_id: H256::default(),
        raw: vec![],
    }
}

#[test]
fn mint_effect_requires_the_exact_val_token_zero_source_recipient_and_amount_word() {
    let expected = expected();
    let (_, _, receipt) = synthetic_mint_evidence(H160::repeat_byte(0x91), &expected, 123);
    let effect = &receipt.logs[0];
    assert_eq!(minted_amount(effect, expected.to), Some(expected.amount));
    let rejected = |change: fn(&mut Log)| {
        let mut wrong = effect.clone();
        change(&mut wrong);
        assert_eq!(minted_amount(&wrong, expected.to), None);
    };
    rejected(|log| log.address.0[0] ^= 1);
    rejected(|log| log.topics[0].0[0] ^= 1);
    rejected(|log| log.topics[1].0[31] = 1);
    rejected(|log| log.topics[2].0[31] ^= 1);
    rejected(|log| log.topics[2].0[0] = 1);
    rejected(|log| log.topics.push(types::H256::zero()));
    rejected(|log| log.data.0.truncate(31));
    rejected(|log| log.data.0.push(0));
}

#[test]
fn ties_one_master_event_to_the_successful_mined_transaction() {
    let master = H160::repeat_byte(0x91);
    let expected = expected();
    let (log, tx, receipt) = synthetic_mint_evidence(master, &expected, 123);
    assert_eq!(
        mined_withdrawal(master, &log, &tx, &receipt),
        Some(MinedWithdrawal {
            request_hash: expected.tx_hash,
            previous_log: Some(&receipt.logs[0]),
            repeated: false
        })
    );
    let mut ordinary = log.clone();
    ordinary.address = types::H160::repeat_byte(0x42);
    ordinary.topics = vec![types::H256::repeat_byte(7)];
    ordinary.log_index = Some(1.into());
    let mut with_token_event = receipt.clone();
    with_token_event.logs.insert(0, ordinary);
    assert!(mined_withdrawal(master, &log, &tx, &with_token_event).is_some());

    let missing = |log: &Log, tx: &Transaction, receipt: &TransactionReceipt| {
        assert!(mined_withdrawal(master, log, tx, receipt).is_none());
    };
    macro_rules! mutate {
        (tx, $change:expr) => {{
            let mut candidate = tx.clone();
            ($change)(&mut candidate);
            missing(&log, &candidate, &receipt);
        }};
        (receipt, $change:expr) => {{
            let mut candidate = receipt.clone();
            ($change)(&mut candidate);
            missing(&log, &tx, &candidate);
        }};
        (log, $change:expr) => {{
            let mut candidate = log.clone();
            ($change)(&mut candidate);
            missing(&candidate, &tx, &receipt);
        }};
    }
    mutate!(tx, |t: &mut Transaction| t.hash = types::H256::zero());
    mutate!(tx, |t: &mut Transaction| t.from =
        types::H160::repeat_byte(1));
    mutate!(tx, |t: &mut Transaction| t.to = None);
    mutate!(tx, |t: &mut Transaction| t.block_hash =
        Some(types::H256::repeat_byte(1)));
    mutate!(tx, |t: &mut Transaction| t.block_number = None);
    mutate!(tx, |t: &mut Transaction| t.transaction_index =
        Some(2.into()));
    mutate!(receipt, |r: &mut TransactionReceipt| r.status =
        Some(0.into()));
    mutate!(receipt, |r: &mut TransactionReceipt| r.status = None);
    mutate!(receipt, |r: &mut TransactionReceipt| r.to = None);
    mutate!(receipt, |r: &mut TransactionReceipt| r.logs.clear());
    mutate!(receipt, |r: &mut TransactionReceipt| r.logs.swap(0, 1));
    mutate!(receipt, |r: &mut TransactionReceipt| r.logs[0].log_index =
        None);
    mutate!(receipt, |r: &mut TransactionReceipt| r.logs[0].log_index =
        Some(1.into()));
    mutate!(receipt, |r: &mut TransactionReceipt| r.logs[0].log_index =
        Some(3.into()));
    mutate!(receipt, |r: &mut TransactionReceipt| r.logs[0].removed =
        Some(true));
    mutate!(receipt, |r: &mut TransactionReceipt| r.logs[0]
        .block_number =
        None);
    mutate!(receipt, |r: &mut TransactionReceipt| r.logs[0]
        .transaction_index =
        None);
    mutate!(receipt, |r: &mut TransactionReceipt| r
        .logs
        .push(r.logs[0].clone()));
    let mut duplicate = receipt.clone();
    let mut second = log.clone();
    second.log_index = Some(4.into());
    duplicate.logs.push(second);
    assert!(
        mined_withdrawal(master, &log, &tx, &duplicate)
            .unwrap()
            .repeated
    );
    mutate!(log, |l: &mut Log| l.address = types::H160::repeat_byte(2));
    mutate!(log, |l: &mut Log| l.topics.push(types::H256::zero()));
    mutate!(log, |l: &mut Log| l.log_index = None);
    mutate!(log, |l: &mut Log| l.block_hash = None);
    mutate!(log, |l: &mut Log| l.transaction_hash = None);
    mutate!(log, |l: &mut Log| l.data.0.truncate(31));
    mutate!(log, |l: &mut Log| l.log_type = Some("removed".into()));
}

#[test]
fn binds_the_val_implementation_to_the_mint_transaction_position() {
    let master = H160::repeat_byte(0x91);
    let implementation = H160::repeat_byte(0x51);
    let old = H160::repeat_byte(0x90);
    let (mut observed, _, _) = synthetic_mint_evidence(master, &expected(), 123);
    observed.transaction_index = Some(4.into());
    observed.log_index = Some(9.into());
    let upgrade = |tx_index: u64, log_index: u64, target: H160| {
        let mut topic = [0u8; 32];
        topic[12..].copy_from_slice(&target.0);
        Log {
            address: observed.address,
            topics: vec![UPGRADED, types::H256(topic)],
            block_hash: observed.block_hash,
            block_number: observed.block_number,
            transaction_hash: if tx_index == 4 {
                observed.transaction_hash
            } else {
                Some(types::H256::from_low_u64_be(tx_index + 1))
            },
            transaction_index: Some(tx_index.into()),
            log_index: Some(log_index.into()),
            removed: Some(false),
            ..Default::default()
        }
    };
    let classify = |changes: &mut [Log]| implementation_at_transaction(master, &observed, changes);
    let before = upgrade(3, 8, implementation);
    for mut changes in [
        vec![before.clone()],
        vec![before.clone(), upgrade(2, 5, old)],
        vec![before.clone(), upgrade(3, 7, old)],
    ] {
        assert_eq!(
            classify(&mut changes),
            Some(UpgradePosition::BeforeOrAbsent {
                last_target: Some(implementation)
            })
        );
    }
    for mut changes in [
        vec![upgrade(4, 8, old)],
        vec![upgrade(4, 10, old)],
        vec![before.clone(), upgrade(5, 10, old)],
    ] {
        assert_eq!(
            classify(&mut changes),
            Some(UpgradePosition::Ambiguous { final_target: old })
        );
    }
    assert_eq!(
        classify(&mut []),
        Some(UpgradePosition::BeforeOrAbsent { last_target: None })
    );
    let accepts = |changes: &mut [Log]| classify(changes).is_some();
    assert_eq!(
        classify(&mut [upgrade(2, 5, old)]),
        Some(UpgradePosition::BeforeOrAbsent {
            last_target: Some(old)
        })
    );
    assert!(!accepts(&mut [before.clone(), before.clone()]));
    assert!(!accepts(&mut [before.clone(), upgrade(1, 8, old)]));
    assert!(!accepts(&mut [before.clone(), upgrade(1, 9, old)]));
    let mut same_tx_different_hash = upgrade(3, 5, old);
    same_tx_different_hash.transaction_hash = Some(types::H256::repeat_byte(0xee));
    assert!(!accepts(&mut [before.clone(), same_tx_different_hash]));
    let mut reused_hash = upgrade(1, 2, old);
    reused_hash.transaction_hash = before.transaction_hash;
    assert!(!accepts(&mut [
        reused_hash,
        upgrade(2, 3, old),
        before.clone()
    ]));

    macro_rules! reject {
        ($change:expr) => {{
            let mut candidate = before.clone();
            ($change)(&mut candidate);
            assert!(!accepts(&mut [candidate]));
        }};
    }
    reject!(|l: &mut Log| l.address = types::H160::repeat_byte(5));
    reject!(|l: &mut Log| l.topics[0] = types::H256::zero());
    reject!(|l: &mut Log| l.topics[1].0[0] = 1);
    reject!(|l: &mut Log| {
        l.topics.pop();
    });
    reject!(|l: &mut Log| l.topics.push(types::H256::zero()));
    reject!(|l: &mut Log| l.data.0.push(0));
    reject!(|l: &mut Log| l.removed = Some(true));
    reject!(|l: &mut Log| l.log_type = Some("removed".into()));
    reject!(|l: &mut Log| l.log_index = None);
    reject!(|l: &mut Log| l.transaction_index = None);
    reject!(|l: &mut Log| l.transaction_hash = observed.transaction_hash);
    reject!(|l: &mut Log| l.transaction_hash = Some(types::H256::zero()));
    reject!(|l: &mut Log| l.transaction_hash = None);
    reject!(|l: &mut Log| l.block_hash = Some(types::H256::zero()));
    reject!(|l: &mut Log| l.block_number = Some(122.into()));
    let hash = observed.block_hash.unwrap();
    let filter = UpgradeFilter {
        block_hash: hash,
        address: types::H160(master.0),
        topics: [UPGRADED],
    };
    assert_eq!(
        serde_json::to_value((filter,)).unwrap(),
        serde_json::json!([
            {"blockHash":hash,"address":types::H160(master.0),"topics":[types::H256(sp_io::hashing::keccak_256(b"Upgraded(address)"))]}
        ])
    );
}
