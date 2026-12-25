// SPDX-License-Identifier: BSD-4-Clause

use super::*;
use crate::requests::{DepositPosition, IncomingTransfer, LoadIncomingRequest};
use crate::types;
use alloc::vec::Vec;

/// Positions are relative to this transaction's receipt. Block-global indices
/// authenticate discovery logs, but would change if the transaction were re-mined.
pub(super) struct DepositReceipt {
    receipt: TransactionReceipt,
    eligible: Vec<u32>,
    height: u64,
    first_global: types::U256,
    rejected_candidate: bool,
    legacy_matches: Option<bool>,
}

impl DepositReceipt {
    pub(super) fn transaction(&self) -> H256 {
        H256(self.receipt.transaction_hash.0)
    }

    pub(super) fn position<T: Config>(&self, index: u32) -> Result<DepositPosition, Error<T>> {
        ensure!(
            self.eligible.binary_search(&index).is_ok(),
            Error::<T>::UnknownEvent
        );
        Ok(DepositPosition {
            first: self.eligible[0],
            index,
        })
    }

    pub(super) fn observed<T: Config>(&self, log: &Log) -> Result<DepositPosition, Error<T>> {
        let invalid = || Error::<T>::JsonDeserializationError;
        let index = log
            .log_index
            .and_then(|i| i.checked_sub(self.first_global))
            .and_then(|i| u32::try_from(i).ok())
            .ok_or_else(invalid)?;
        ensure!(
            self.receipt
                .logs
                .get(index as usize)
                .is_some_and(|row| row.same_event(log))
                && !log.is_removed()
                && log.removed == Some(false),
            invalid()
        );
        self.position::<T>(index).map_err(|_| invalid())
    }

    fn batch(&self) -> bool {
        self.eligible.len() > 1
    }
}

impl<T: Config> Pallet<T> {
    pub(super) fn deposit_receipt(
        receipt: TransactionReceipt,
        network: T::NetworkId,
        tx: H256,
    ) -> Result<DepositReceipt, Error<T>> {
        let invalid = || Error::<T>::JsonDeserializationError;
        let height = receipt.block_number.ok_or_else(invalid)?;
        let block = receipt.block_hash.ok_or_else(invalid)?;
        ensure!(
            receipt.transaction_hash.0 == tx.0
                && !block.is_zero()
                && receipt.status == Some(1u64.into())
                && !receipt.from.is_zero(),
            invalid()
        );
        let first_global = receipt
            .logs
            .first()
            .and_then(|log| log.log_index)
            .ok_or_else(invalid)?;
        let mut rejected = None;
        let mut eligible = Vec::new();
        for (index, log) in receipt.logs.iter().enumerate() {
            let index = u32::try_from(index).map_err(|_| invalid())?;
            ensure!(
                log.transaction_hash == Some(receipt.transaction_hash)
                    && log.block_number == Some(height)
                    && log.block_hash == Some(block)
                    && log.transaction_index == Some(receipt.transaction_index)
                    && log.log_index == first_global.checked_add(index.into())
                    && log.log_index.is_some()
                    && log
                        .transaction_log_index
                        .is_none_or(|relative| relative == index.into())
                    && !log.is_removed(),
                invalid()
            );
            if log.topics.first().map(|t| t.0) != Some(DEPOSIT_TOPIC.0)
                || Self::ensure_known_contract(H160(log.address.0), network).is_err()
            {
                continue;
            }
            // Missing provider annotations are not a definitive rejection of a payment.
            ensure!(log.removed == Some(false), invalid());
            if log.topics.len() != 1 {
                rejected = Some(Error::<T>::EthAbiDecodingError);
                continue;
            }
            match Self::parse_deposit_event_from_known_contract(network, log) {
                Ok(_) => eligible.push(index),
                Err(error) => rejected = Some(error),
            }
        }
        // An attributable, mined Deposit with invalid ABI or an unsupported source
        // retires a public hint. Re-observation of prepared funds stays retryable.
        if eligible.is_empty() {
            return Err(rejected.unwrap_or_else(invalid));
        }
        Ok(DepositReceipt {
            receipt,
            height: height.as_u64(),
            eligible,
            first_global,
            rejected_candidate: rejected.is_some(),
            legacy_matches: None,
        })
    }

    fn deposit_transfer(
        batch: &DepositReceipt,
        position: DepositPosition,
        load: LoadIncomingTransactionRequest<T>,
        attribute_sender: bool,
    ) -> Result<IncomingTransfer<T>, Error<T>> {
        let event = Self::parse_deposit_event_from_known_contract(
            load.network_id,
            &batch.receipt.logs[position.index as usize],
        )?;
        let IncomingRequest::Transfer(mut transfer) = IncomingRequest::try_from_contract_event(
            crate::contract::ContractEvent::Deposit(event),
            load,
            batch.height,
        )?
        else {
            unreachable!("a deposit builds a transfer")
        };
        if attribute_sender {
            transfer.from = H160(batch.receipt.from.0);
        }
        Ok(transfer)
    }

    /// A previously completed native transfer may authorize siblings only when it
    /// identifies exactly the first eligible payment in this receipt.
    fn identifies_legacy_first(
        batch: &DepositReceipt,
        load: &LoadIncomingTransactionRequest<T>,
        old: &IncomingTransfer<T>,
    ) -> bool {
        if batch.rejected_candidate
            || matches!(old.timepoint.height, bridge_multisig::MultiChainHeight::Sidechain(h)
            if h != batch.height || u64::from(old.timepoint.index) != batch.receipt.transaction_index.as_u64())
        {
            return false;
        }
        for &index in &batch.eligible {
            let position = DepositPosition {
                first: batch.eligible[0],
                index,
            };
            let Ok(row) =
                Self::deposit_transfer(batch, position, load.clone(), !old.from.is_zero())
            else {
                return false;
            };
            let same = old.tx_hash == row.tx_hash
                && old.network_id == row.network_id
                && old.at_height == row.at_height
                && old.from == row.from
                && old.to == row.to
                && old.asset_id == row.asset_id
                && old.asset_kind == row.asset_kind
                && old.amount == row.amount
                && old.should_take_fee == row.should_take_fee;
            if same != (index == position.first) {
                return false;
            }
        }
        true
    }

    /// Used by historical Transfer records. Keep their SCALE body and raw tx identity.
    pub(crate) fn parse_attributed_transfer(
        receipt: TransactionReceipt,
        load: LoadIncomingTransactionRequest<T>,
        observed: Option<&Log>,
    ) -> Result<IncomingRequest<T>, Error<T>> {
        let batch = Self::deposit_receipt(receipt, load.network_id, load.hash).map_err(|e| {
            if observed.is_some() {
                Error::<T>::JsonDeserializationError
            } else {
                e
            }
        })?;
        let first = batch.position::<T>(batch.eligible[0])?;
        if let Some(log) = observed {
            ensure!(
                batch.observed::<T>(log)? == first,
                Error::<T>::JsonDeserializationError
            );
        }
        Self::deposit_transfer(&batch, first, load, true).map(IncomingRequest::Transfer)
    }

    pub(crate) fn reobserve_deposit_log(
        transfer: &IncomingTransfer<T>,
        position: DepositPosition,
    ) -> Result<bool, Error<T>> {
        let network = transfer.network_id;
        let receipt = Self::load_transfer_receipt(transfer.tx_hash, network)?;
        let batch = Self::deposit_receipt(receipt, network, transfer.tx_hash)
            .map_err(|_| Error::<T>::JsonDeserializationError)?;
        let load = LoadIncomingTransactionRequest::new(
            transfer.author.clone(),
            transfer.tx_hash,
            transfer.timepoint,
            IncomingTransactionRequestKind::Transfer,
            network,
        );
        let observed = batch
            .position::<T>(position.index)
            .and_then(|actual| {
                ensure!(
                    actual == position && batch.batch(),
                    Error::<T>::JsonDeserializationError
                );
                Self::deposit_transfer(
                    &batch,
                    actual,
                    load,
                    sp_io::storage::exists(common::recovery::POLICY_STORAGE_KEY),
                )
            })
            .map_err(|_| Error::<T>::JsonDeserializationError)?;
        ensure!(
            observed.encode() == transfer.encode(),
            Error::<T>::JsonDeserializationError
        );
        Ok(true)
    }

    pub(super) fn submit_receipt_deposit(
        batch: &mut DepositReceipt,
        position: DepositPosition,
        network: T::NetworkId,
        attribute_sender: bool,
    ) -> Result<Option<u64>, Error<T>> {
        let tx = batch.transaction();
        if batch.batch() {
            if !Self::should_import_deposit_log(network, tx, position) {
                return Ok(None);
            }
        } else if !Self::should_import_sidechain_transaction(network, tx) {
            return Ok(None);
        }
        let event = Self::parse_deposit_event_from_known_contract(
            network,
            &batch.receipt.logs[position.index as usize],
        )?;
        let tx_index = u32::try_from(batch.receipt.transaction_index.as_u64())
            .map_err(|_| Error::<T>::InvalidUint)?;
        let timepoint = bridge_multisig::Pallet::<T>::sidechain_timepoint(batch.height, tx_index);
        let load = LoadIncomingTransactionRequest::new(
            event.destination,
            tx,
            timepoint,
            IncomingTransactionRequestKind::Transfer,
            network,
        );
        let kind = if !batch.batch() {
            LoadIncomingRequest::Transaction(load.clone())
        } else if let Some((hash, old)) = Self::legacy_deposit_transfer(network, tx) {
            if position.first == position.index {
                return Ok(None);
            }
            let matches = match batch.legacy_matches {
                Some(matches) => matches,
                None => {
                    let matches = Self::identifies_legacy_first(batch, &load, &old);
                    batch.legacy_matches = Some(matches);
                    matches
                }
            };
            if !matches {
                return Ok(None);
            }
            LoadIncomingRequest::LegacyDepositLog(load.clone(), position, hash)
        } else {
            LoadIncomingRequest::DepositLog(load.clone(), position)
        };
        let incoming =
            Self::deposit_transfer(batch, position, load, attribute_sender).map(|transfer| {
                if batch.batch() {
                    IncomingRequest::DepositLog(transfer, position)
                } else {
                    IncomingRequest::Transfer(transfer)
                }
            });
        Self::send_import_incoming_request(kind, incoming.map_err(Into::into), network)?;
        Ok(Some(batch.height))
    }

    fn confirm_deposit_receipt(
        receipt: &TransactionReceipt,
        network: T::NetworkId,
        tx: H256,
    ) -> Result<(), Error<T>> {
        let height = receipt
            .block_number
            .ok_or(Error::<T>::JsonDeserializationError)?
            .as_u64();
        ensure!(
            receipt.transaction_hash.0 == tx.0
                && receipt.block_hash.is_some_and(|hash| !hash.is_zero()),
            Error::<T>::JsonDeserializationError
        );
        let head = Self::load_current_height(network)?;
        ensure!(
            head.checked_sub(crate::CONFIRMATION_INTERVAL)
                .is_some_and(|confirmed| height <= confirmed),
            Error::<T>::FinalizedApprovalUnavailable
        );
        #[derive(serde::Deserialize)]
        struct Header {
            hash: types::H256,
            number: types::U64,
        }
        let header: Header = Self::eth_json_rpc_request(
            "eth_getBlockByNumber",
            &(types::BlockNumber::from(height), false),
            network,
        )
        .map_err(|_| Error::<T>::FinalizedApprovalUnavailable)?;
        ensure!(
            Some(header.hash) == receipt.block_hash && header.number.as_u64() == height,
            Error::<T>::JsonDeserializationError
        );
        Ok(())
    }

    /// A public hint may arrive before the live scanner. Full indexed imports settle
    /// immediately, so establish the same depth and canonical receipt block first.
    pub(super) fn handle_deposit_hint(
        receipt: TransactionReceipt,
        load: LoadIncomingTransactionRequest<T>,
    ) -> Result<(), Error<T>> {
        use IncomingTransactionRequestKind as Kind;
        let network = load.network_id;
        let indexed = matches!(load.kind, Kind::TransferAt(_));
        if indexed {
            Self::confirm_deposit_receipt(&receipt, network, load.hash)?;
        }
        let candidate_count = receipt
            .logs
            .iter()
            .filter(|log| {
                log.topics.first().is_some_and(|t| t.0 == DEPOSIT_TOPIC.0)
                    && Self::ensure_known_contract(H160(log.address.0), network).is_ok()
            })
            .take(2)
            .count();
        let attribute_sender = sp_io::storage::exists(common::recovery::POLICY_STORAGE_KEY);
        if receipt.status != Some(1u64.into())
            || candidate_count == 0
            || (!indexed && !attribute_sender && candidate_count == 1)
        {
            if indexed {
                ensure!(
                    receipt.status == Some(1u64.into())
                        || (receipt.status == Some(0u64.into()) && receipt.logs.is_empty()),
                    Error::<T>::JsonDeserializationError
                );
                return Err(Error::<T>::UnknownEvent);
            }
            let incoming = Self::parse_incoming_request(receipt, load.clone())?;
            return Self::send_register_incoming_request(incoming, load.timepoint, network);
        }
        let mut batch = Self::deposit_receipt(receipt, network, load.hash)?;
        if !batch.batch() && load.kind == Kind::Transfer {
            let pos = batch.position::<T>(batch.eligible[0])?;
            let transfer = Self::deposit_transfer(&batch, pos, load.clone(), attribute_sender)?;
            return Self::send_register_incoming_request(
                IncomingRequest::Transfer(transfer),
                load.timepoint,
                network,
            );
        }
        if !indexed {
            Self::confirm_deposit_receipt(&batch.receipt, network, load.hash)?;
        }
        let index = match load.kind {
            Kind::Transfer => batch.eligible[0],
            Kind::TransferAt(index) if index != batch.eligible[0] => index,
            _ => return Err(Error::<T>::InvalidFunctionInput),
        };
        let position = batch.position::<T>(index)?;
        ensure!(
            Self::submit_receipt_deposit(&mut batch, position, network, attribute_sender)?
                .is_some(),
            Error::<T>::CutoverReconciliationRequired
        );
        Ok(())
    }
}
