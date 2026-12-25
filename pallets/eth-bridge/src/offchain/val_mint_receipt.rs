// SPDX-License-Identifier: BSD-4-Clause

use super::{Config, Error, Log, Pallet, Transaction, TransactionReceipt};
use crate::requests::{OffchainRequest, OutgoingRequest, OutgoingTransfer};
use crate::{types, WITHDRAWAL_TOPIC};
use codec::Encode;
use frame_support::{ensure, traits::Get};
use hex_literal::hex;
use sp_core::{H160, H256, U256};
use sp_std::collections::btree_set::BTreeSet;
use sp_std::vec::Vec;

const TRANSFER: types::H256 = types::H256(hex!(
    "ddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef"
));
const WITHDRAW: [u8; 4] = hex!("eea29e3e");
const UPGRADED: types::H256 = types::H256(hex!(
    "bc7cd75a20ee27fd9adebab32041f755214dbc6bffa90cc0225b39da2e5c2d3b"
));

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct UpgradeFilter {
    block_hash: types::H256,
    address: types::H160,
    topics: [types::H256; 1],
}

/// The reviewed master calls the fixed VAL token's owner-only mintTokens and
/// immediately emits Withdrawal. The token emits only Transfer(0, to, amount).
fn minted_amount(effect: &Log, beneficiary: H160) -> Option<U256> {
    let [topic, from, to] = effect.topics.as_slice() else {
        return None;
    };
    if effect.address.0 != crate::val_master::VAL_TOKEN.0
        || *topic != TRANSFER
        || !from.is_zero()
        || *to != types::H256::from(types::H160(beneficiary.0))
        || effect.data.0.len() != 32
    {
        return None;
    }
    Some(U256::from_big_endian(&effect.data.0))
}

#[derive(Debug, PartialEq)]
struct MinedWithdrawal<'a> {
    request_hash: H256,
    previous_log: Option<&'a Log>,
    repeated: bool,
}

/// Authenticate the withdrawal's inclusion and the immediately preceding receipt log.
fn mined_withdrawal<'a>(
    master: H160,
    observed: &Log,
    tx: &Transaction,
    receipt: &'a TransactionReceipt,
) -> Option<MinedWithdrawal<'a>> {
    let height = receipt.block_number?;
    let block_hash = receipt.block_hash?;
    let index = observed.log_index?;
    if master.is_zero()
        || block_hash.is_zero()
        || tx.hash.is_zero()
        || tx.from.is_zero()
        || tx.hash != receipt.transaction_hash
        || tx.from != receipt.from
        || tx.to != receipt.to
        || tx.block_hash != Some(block_hash)
        || tx.block_number != Some(height)
        || tx.transaction_index != Some(receipt.transaction_index)
        || receipt.status != Some(1u64.into())
        || tx.to.is_none() != receipt.contract_address.is_some()
        || observed.is_removed()
        || observed.address.0 != master.0
        || observed.topics.as_slice() != [types::H256(WITHDRAWAL_TOPIC.0)]
    {
        return None;
    }
    let request_hash = H256(observed.data.0.as_slice().try_into().ok()?);
    let mut matched = None;
    let mut repeated = false;
    let mut previous: Option<(&Log, types::U256)> = None;
    for log in &receipt.logs {
        let log_index = log.log_index?;
        if previous.is_some_and(|(_, last)| last.checked_add(1.into()) != Some(log_index))
            || log.is_removed()
            || log.block_number != Some(height)
            || log.block_hash != Some(block_hash)
            || log.transaction_hash != Some(tx.hash)
            || log.transaction_index != Some(receipt.transaction_index)
        {
            return None;
        }
        if log_index == index {
            if !observed.same_event(log) {
                return None;
            }
            matched = Some(previous.map(|(event, _)| event));
        } else if log.address == observed.address
            && log.topics == observed.topics
            && log.data == observed.data
        {
            repeated = true;
        }
        previous = Some((log, log_index));
    }
    Some(MinedWithdrawal {
        request_hash,
        previous_log: matched?,
        repeated,
    })
}

/// The reviewed proxy emits Upgraded(address indexed implementation) after every
/// administrative implementation change. The EIP-1898 slot read is block-end state.
/// It identifies the implementation during the event when all upgrades precede its transaction.
#[derive(Debug, PartialEq, Eq)]
enum UpgradePosition {
    BeforeOrAbsent { last_target: Option<H160> },
    Ambiguous { final_target: H160 },
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ValMintObservation {
    Mint,
    OtherMethod,
    Defer,
}

fn implementation_at_transaction(
    master: H160,
    observed: &Log,
    changes: &mut [Log],
) -> Option<UpgradePosition> {
    let (Some(mint_tx_index), Some(mint_log_index), Some(mint_tx_hash)) = (
        observed.transaction_index,
        observed.log_index,
        observed.transaction_hash,
    ) else {
        return None;
    };
    changes.sort_unstable_by_key(|log| log.log_index);
    let mut previous = None;
    let mut seen_transactions = BTreeSet::new();
    let mut last_implementation = None;
    let mut ambiguous = false;
    for change in changes {
        let [topic, target] = change.topics.as_slice() else {
            return None;
        };
        let (Some(tx_index), Some(log_index), Some(tx_hash)) = (
            change.transaction_index,
            change.log_index,
            change.transaction_hash,
        ) else {
            return None;
        };
        if *topic != UPGRADED
            || target.0[..12] != [0; 12]
            || change.address.0 != master.0
            || !change.data.0.is_empty()
            || change.is_removed()
            || change.block_hash != observed.block_hash
            || change.block_number != observed.block_number
            || tx_hash.is_zero()
            || (tx_hash == mint_tx_hash) != (tx_index == mint_tx_index)
            || log_index == mint_log_index
            || (tx_index < mint_tx_index && log_index > mint_log_index)
            || (tx_index > mint_tx_index && log_index < mint_log_index)
        {
            return None;
        }
        if let Some((last_tx, last_log, last_hash)) = previous {
            if last_log >= log_index
                || last_tx > tx_index
                || (last_tx == tx_index && last_hash != tx_hash)
            {
                return None;
            }
        }
        if previous.is_none_or(|(tx, _, _)| tx != tx_index) && !seen_transactions.insert(tx_hash) {
            return None;
        }
        ambiguous |= tx_index >= mint_tx_index;
        previous = Some((tx_index, log_index, tx_hash));
        last_implementation = Some(H160::from_slice(&target.0[12..]));
    }
    if ambiguous {
        Some(UpgradePosition::Ambiguous {
            final_target: last_implementation?,
        })
    } else {
        Some(UpgradePosition::BeforeOrAbsent {
            last_target: last_implementation,
        })
    }
}

impl<T: Config> Pallet<T> {
    pub(crate) fn verify_val_mint_receipt(
        network_id: T::NetworkId,
        observed: &Log,
        transfer: &OutgoingTransfer<T>,
        tx: &Transaction,
        receipt: &TransactionReceipt,
    ) -> Result<ValMintObservation, Error<T>> {
        ensure!(
            network_id == T::GetEthNetworkId::get()
                && transfer.network_id == network_id
                && transfer.uses_legacy_master_contract_path(),
            Error::<T>::UnsupportedAssetId
        );
        let native_hash =
            OffchainRequest::outgoing(OutgoingRequest::Transfer(transfer.clone())).hash();
        let master = Self::val_master_contract_address();
        let withdrawal = mined_withdrawal(master, observed, tx, receipt)
            .ok_or(Error::<T>::JsonDeserializationError)?;
        ensure!(
            withdrawal.request_hash == native_hash,
            Error::<T>::JsonDeserializationError
        );
        // Only the reviewed method consumes the ID and acknowledges it once. A
        // second well-formed event at a different position is a per-request ambiguity.
        if withdrawal.repeated {
            return Ok(ValMintObservation::Defer);
        }
        let identity = Self::val_execution_order(network_id, receipt, observed, master)?;
        let Some((implementation, code_hash)) = identity
            .filter(|pair| crate::ValMasterReceiptEpoch::<T>::contains_key(native_hash, pair))
        else {
            return Ok(ValMintObservation::Defer);
        };
        let domain = Self::val_master_domain_for_receipt(native_hash, implementation, code_hash)?;
        let at = receipt
            .block_hash
            .ok_or(Error::<T>::JsonDeserializationError)?;
        if !Self::contract_used_at_hash(native_hash, network_id, master, at)? {
            return Ok(ValMintObservation::Defer);
        }

        // The reviewed withdraw method consumes its own request ID before making
        // external calls. Its selector and fixed ABI hash slot can exclude that
        // direct withdrawal, but outer input is never evidence of a mint.
        if tx.to == Some(types::H160(master.0))
            && tx.input.0.starts_with(&WITHDRAW)
            && tx.input.0.get(4 + 3 * 32..4 + 4 * 32) == Some(native_hash.as_bytes())
        {
            return Ok(ValMintObservation::OtherMethod);
        }
        let Some(amount) = withdrawal
            .previous_log
            .and_then(|log| minted_amount(log, transfer.to))
        else {
            return Ok(ValMintObservation::Defer);
        };
        // Use the amount actually emitted on Ethereum. Current precision and
        // denomination settings may differ from those used at registration.
        let sender = transfer.from.encode();
        let from = H160::from_slice(sender.get(..20).ok_or(Error::<T>::InvalidFunctionInput)?);
        let minted = domain.mint(
            crate::val_master::VAL_TOKEN,
            amount,
            transfer.to,
            native_hash,
            from,
        );
        let digest = common::eth::prepare_message(&minted).serialize();
        if crate::OutgoingSigningDigests::<T>::get(network_id, native_hash) == Some(digest) {
            Ok(ValMintObservation::Mint)
        } else {
            Ok(ValMintObservation::Defer)
        }
    }

    // Some identifies the actual transaction-time implementation. None is backed by a
    // canonical same/later upgrade and matching block-end state and requires reconciliation.
    pub(crate) fn val_execution_order(
        network: T::NetworkId,
        receipt: &TransactionReceipt,
        log: &Log,
        master: H160,
    ) -> Result<Option<(H160, H256)>, Error<T>> {
        let invalid = || Error::<T>::JsonDeserializationError;
        let height = receipt.block_number.ok_or_else(invalid)?;
        let block_hash = receipt.block_hash.ok_or_else(invalid)?;
        ensure!(
            network == T::GetEthNetworkId::get()
                && master == Self::val_master_contract_address()
                && !master.is_zero()
                && receipt.status == Some(1.into())
                && !block_hash.is_zero()
                && !receipt.transaction_hash.is_zero()
                && !receipt.from.is_zero()
                && log.address.0 == master.0
                && !log.is_removed()
                && log.log_index.is_some()
                && log.block_number == Some(height)
                && log.block_hash == Some(block_hash)
                && log.transaction_hash == Some(receipt.transaction_hash)
                && log.transaction_index == Some(receipt.transaction_index),
            invalid()
        );
        let mut matching = receipt
            .logs
            .iter()
            .filter(|event| event.log_index == log.log_index);
        ensure!(
            matching
                .next()
                .is_some_and(|event| !event.is_removed() && event.same_event(log))
                && matching.next().is_none(),
            invalid()
        );
        let filter = UpgradeFilter {
            block_hash,
            address: types::H160(master.0),
            topics: [UPGRADED],
        };
        let mut changes: Vec<Log> = Self::eth_json_rpc_request("eth_getLogs", &(filter,), network)
            .map_err(|_| Error::<T>::FinalizedApprovalUnavailable)?;
        let position =
            implementation_at_transaction(master, log, &mut changes).ok_or_else(invalid)?;
        // Block logs and the transaction receipt independently enumerate
        // proxy upgrades in this transaction. Both lists must agree in EVM order.
        let mut at_transaction = changes
            .iter()
            .filter(|change| change.transaction_hash == Some(receipt.transaction_hash));
        for change in receipt
            .logs
            .iter()
            .filter(|event| event.address.0 == master.0 && event.topics.first() == Some(&UPGRADED))
        {
            ensure!(
                !change.is_removed()
                    && at_transaction
                        .next()
                        .is_some_and(|event| event.same_event(change)),
                invalid()
            );
        }
        ensure!(at_transaction.next().is_none(), invalid());
        match position {
            UpgradePosition::BeforeOrAbsent { last_target } => {
                let (canonical, implementation, code_hash) = Self::observed_val_master_at(
                    network,
                    types::BlockNumber::from(height),
                    Some(block_hash),
                    master,
                )?;
                ensure!(
                    canonical == block_hash
                        && last_target.is_none_or(|last| last == implementation),
                    invalid()
                );
                Ok(Some((implementation, code_hash)))
            }
            UpgradePosition::Ambiguous { final_target } => {
                Self::verify_ambiguous_val_block(
                    network,
                    height,
                    block_hash,
                    master,
                    final_target,
                )?;
                Ok(None)
            }
        }
    }

    fn verify_ambiguous_val_block(
        network: T::NetworkId,
        height: types::U64,
        hash: types::H256,
        master: H160,
        final_target: H160,
    ) -> Result<(), Error<T>> {
        #[derive(serde::Deserialize)]
        struct Header {
            number: types::U64,
            hash: types::H256,
        }
        #[derive(serde::Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Canonical {
            block_hash: types::H256,
            require_canonical: bool,
        }
        let invalid = || Error::<T>::FinalizedApprovalUnavailable;
        let chain: types::U64 =
            Self::eth_json_rpc_request("eth_chainId", &Vec::<u8>::new(), network)?;
        ensure!(chain.as_u64() == 1, invalid());
        let header: Header = Self::eth_json_rpc_request(
            "eth_getBlockByNumber",
            &(types::BlockNumber::from(height), false),
            network,
        )?;
        ensure!(header.number == height && header.hash == hash, invalid());
        let slot = types::H256(hex!(
            "e84b754805c0b529c1ebb3b9972b2564544c206b18645a0d8c778fece9059869"
        ));
        let word: types::H256 = Self::eth_json_rpc_request(
            "eth_getStorageAt",
            &(
                types::H160(master.0),
                slot,
                Canonical {
                    block_hash: hash,
                    require_canonical: true,
                },
            ),
            network,
        )?;
        ensure!(
            word.0[..12] == [0; 12] && word.0[12..] == final_target.0,
            invalid()
        );
        Ok(())
    }
}

#[cfg(test)]
#[path = "val_mint_receipt_tests.rs"]
pub(crate) mod tests;
