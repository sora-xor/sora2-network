// SPDX-License-Identifier: BSD-4-Clause

use super::*;
use crate::requests::IncomingChangePeers;
use crate::types;
use alloc::vec::Vec;

const CHANGE_PEERS: types::H256 = types::H256(hex!(
    "a9fac23eb012e72fbd1f453498e7069c380385436763ee2c1c057b170d88d9f9"
));

impl<T: Config> Pallet<T> {
    /// A wallet may call either bridge as an internal call. Bind the receipt to the
    /// original outgoing authorization and to the emitting contract at execution.
    pub(super) fn parse_governed_peer_receipt(
        receipt: &TransactionReceipt,
        load: LoadIncomingTransactionRequest<T>,
        operation: H256,
        added: bool,
    ) -> Result<IncomingRequest<T>, Error<T>> {
        let network = load.network_id;
        let compat = load.kind.is_compat();
        let invalid = || Error::<T>::JsonDeserializationError;
        let height = receipt.block_number.ok_or_else(invalid)?;
        let block = receipt.block_hash.ok_or_else(invalid)?;
        crate::recovery::ensure_incoming_transaction_active::<T>(network, load.hash)?;
        crate::recovery::ensure_outgoing_active::<T>(network, operation)?;
        let Some(OffchainRequest::Outgoing(request, recorded)) =
            Requests::<T>::get(network, operation)
        else {
            return Err(Error::<T>::UnknownRequest);
        };
        ensure!(
            recorded == operation
                && request.network_id() == network
                && OffchainRequest::outgoing(request.clone()).hash() == operation,
            Error::<T>::WrongPendingPeer
        );
        request.ensure_val_master_actors()?;
        let (account, peer, outgoing_added, outgoing_compat) =
            request.peer_change().ok_or(Error::<T>::WrongPendingPeer)?;
        ensure!(
            added == outgoing_added && compat == outgoing_compat,
            Error::<T>::WrongPendingPeer
        );
        let incoming = if compat {
            IncomingRequest::ChangePeersCompat(IncomingChangePeersCompat {
                peer_account_id: account.clone(),
                peer_address: peer,
                added,
                contract: ChangePeersContract::VAL,
                author: load.author,
                tx_hash: load.hash,
                at_height: height.as_u64(),
                timepoint: load.timepoint,
                network_id: network,
            })
        } else {
            IncomingRequest::ChangePeers(IncomingChangePeers {
                peer_account_id: Some(account.clone()),
                peer_address: peer,
                removed: !added,
                author: load.author,
                tx_hash: load.hash,
                at_height: height.as_u64(),
                timepoint: load.timepoint,
                network_id: network,
            })
        };
        incoming.ensure_control_binding()?;
        ensure!(
            receipt.to.is_none() == receipt.contract_address.is_some(),
            invalid()
        );
        let parent = Self::confirm_peer_transaction(network, receipt)?;
        let digest = crate::OutgoingSigningDigests::<T>::get(network, operation)
            .ok_or(Error::<T>::FinalizedApprovalUnavailable)?;
        if compat {
            let master = crate::val_master::VAL_MASTER_PROXY;
            let log = Self::verify_val_peer_event(&receipt.logs, master, added, peer, operation)?;
            // A confirmed same-transaction or later upgrade makes attribution from
            // block-end state permanently ambiguous. Retire the hint and leave
            // the outgoing rotation pending for reconciliation.
            let (implementation, code) = Self::val_execution_order(network, receipt, log, master)
                .map_err(Self::retry_missing_peer_evidence)?
                .ok_or(Error::<T>::CutoverReconciliationRequired)?;
            let domain = Self::val_master_domain_for_receipt(operation, implementation, code)?;
            ensure!(
                common::eth::prepare_message(&domain.peer(added, peer, operation)).serialize()
                    == digest,
                Error::<T>::InvalidSignature
            );
            ensure!(
                Self::contract_used_at_hash(operation, network, master, block)?,
                Error::<T>::InvalidContractInput
            );
        } else {
            ensure!(
                crate::BridgeSignatureVersions::<T>::get(network)
                    == crate::BridgeSignatureVersion::V3
                    && common::eth::prepare_message(request.to_eth_abi(operation)?.as_raw())
                        .serialize()
                        == digest,
                Error::<T>::InvalidSignature
            );
            let (_, implementation, code) = Self::observed_val_master_at(
                network,
                height.into(),
                Some(block),
                crate::val_master::VAL_MASTER_PROXY,
            )
            .map_err(Self::retry_missing_peer_evidence)?;
            Self::val_master_domain_for_receipt(operation, implementation, code)?;
            Self::verify_v3_peer_receipt(network, receipt, parent, operation, peer, added)?;
        }
        Ok(incoming)
    }

    // The general RPC decoder represents a null result as a missing transaction.
    // Once a mined receipt exists, a missing corroborating read is inconclusive.
    fn retry_missing_peer_evidence(error: Error<T>) -> Error<T> {
        match error {
            Error::<T>::FailedToLoadTransaction => Error::<T>::FinalizedApprovalUnavailable,
            other => other,
        }
    }

    fn confirm_peer_transaction(
        network: T::NetworkId,
        receipt: &TransactionReceipt,
    ) -> Result<types::H256, Error<T>> {
        let invalid = || Error::<T>::JsonDeserializationError;
        let height = receipt.block_number.ok_or_else(invalid)?;
        let block = receipt.block_hash.ok_or_else(invalid)?;
        let types::BlockNumber::Number(confirmed) =
            Self::confirmed_val_master_block(network).map_err(Self::retry_missing_peer_evidence)?
        else {
            return Err(Error::<T>::FinalizedApprovalUnavailable);
        };
        ensure!(
            height <= confirmed,
            Error::<T>::FinalizedApprovalUnavailable
        );
        ensure!(
            !block.is_zero() && !receipt.transaction_hash.is_zero() && !receipt.from.is_zero(),
            invalid()
        );
        let mut last_log: Option<types::U256> = None;
        for log in &receipt.logs {
            let index = log.log_index.ok_or_else(invalid)?;
            ensure!(
                last_log.is_none_or(|last| last.checked_add(1.into()) == Some(index)),
                invalid()
            );
            last_log = Some(index);
        }
        let tx: Transaction = Self::eth_json_rpc_request(
            "eth_getTransactionByBlockHashAndIndex",
            &(block, receipt.transaction_index),
            network,
        )
        .map_err(Self::retry_missing_peer_evidence)?;
        ensure!(
            tx.hash == receipt.transaction_hash
                && tx.from == receipt.from
                && tx.to == receipt.to
                && tx.block_number == Some(height)
                && tx.block_hash == Some(block)
                && tx.transaction_index == Some(receipt.transaction_index),
            invalid()
        );
        let chain: types::U64 =
            Self::eth_json_rpc_request("eth_chainId", &Vec::<u8>::new(), network)
                .map_err(Self::retry_missing_peer_evidence)?;
        ensure!(
            chain.as_u64() == 1,
            Error::<T>::FinalizedApprovalUnavailable
        );
        Self::canonical_peer_receipt_parent(network, receipt)
            .map_err(Self::retry_missing_peer_evidence)
    }

    pub(super) fn confirm_failed_peer_transaction(
        network: T::NetworkId,
        receipt: &TransactionReceipt,
    ) -> Result<(), Error<T>> {
        Self::confirm_peer_transaction(network, receipt).map(|_| ())
    }

    fn verify_v3_peer_receipt(
        network: T::NetworkId,
        receipt: &TransactionReceipt,
        parent: types::H256,
        operation: H256,
        peer: H160,
        added: bool,
    ) -> Result<(), Error<T>> {
        #[derive(serde::Serialize)]
        #[serde(rename_all = "camelCase")]
        struct PeerFilter {
            block_hash: types::H256,
            address: types::H160,
            topics: [types::H256; 1],
        }
        let invalid = || Error::<T>::JsonDeserializationError;
        let height = receipt.block_number.ok_or_else(invalid)?;
        let block = receipt.block_hash.ok_or_else(invalid)?;
        let address = Self::bridge_contract_address(network);
        let data = ethabi::encode(&[
            ethabi::Token::Address(types::H160(peer.0)),
            ethabi::Token::Bool(!added),
        ]);
        // ChangePeers has no operation ID. Both the block-wide peer/direction event
        // and the used flag transition must resolve to this receipt. A second
        // matching event (including another transaction) defeats that attribution.
        let filter = PeerFilter {
            block_hash: block,
            address: types::H160(address.0),
            topics: [CHANGE_PEERS],
        };
        let mut logs: Vec<Log> = Self::eth_json_rpc_request("eth_getLogs", &(filter,), network)
            .map_err(Self::retry_missing_peer_evidence)?;
        logs.sort_unstable_by_key(|log| log.log_index);
        let mut in_receipt = receipt
            .logs
            .iter()
            .filter(|log| log.address.0 == address.0 && log.topics.first() == Some(&CHANGE_PEERS));
        let mut previous = None;
        let mut transactions = BTreeSet::new();
        let mut matches = 0;
        let mut here = false;
        for log in &logs {
            let tx_hash = log.transaction_hash.ok_or_else(invalid)?;
            let tx_index = log.transaction_index.ok_or_else(invalid)?;
            let index = log.log_index.ok_or_else(invalid)?;
            ensure!(
                log.address.0 == address.0
                    && log.topics.first() == Some(&CHANGE_PEERS)
                    && log.block_number == Some(height)
                    && log.block_hash == Some(block)
                    && !tx_hash.is_zero()
                    && !log.is_removed()
                    && (tx_hash == receipt.transaction_hash)
                        == (tx_index == receipt.transaction_index),
                invalid()
            );
            if let Some((last_index, last_tx, last_hash)) = previous {
                ensure!(
                    last_index < index
                        && last_tx <= tx_index
                        && (last_tx == tx_index) == (last_hash == tx_hash),
                    invalid()
                );
            }
            if previous.is_none_or(|(_, _, hash)| hash != tx_hash) {
                ensure!(transactions.insert(tx_hash), invalid());
            }
            previous = Some((index, tx_index, tx_hash));
            if tx_hash == receipt.transaction_hash {
                ensure!(
                    in_receipt.next().is_some_and(|event| event.same_event(log)),
                    invalid()
                );
            } else if tx_index < receipt.transaction_index {
                ensure!(
                    receipt
                        .logs
                        .first()
                        .and_then(|event| event.log_index)
                        .is_none_or(|first| index < first),
                    invalid()
                );
            } else {
                ensure!(
                    receipt
                        .logs
                        .last()
                        .and_then(|event| event.log_index)
                        .is_none_or(|last| index > last),
                    invalid()
                );
            }
            if log.topics.as_slice() == [CHANGE_PEERS] && log.data.0 == data {
                matches += 1;
                here |= tx_hash == receipt.transaction_hash;
            }
        }
        // A disagreement about this transaction is retryable. Once both sources
        // agree, missing or non-unique evidence cannot acknowledge this operation.
        ensure!(in_receipt.next().is_none(), invalid());
        ensure!(here, Error::<T>::UnknownEvent);
        ensure!(matches == 1, Error::<T>::InvalidContractInput);
        ensure!(
            !Self::contract_used_at_hash(operation, network, address, parent)?
                && Self::contract_used_at_hash(operation, network, address, block)?,
            Error::<T>::InvalidContractInput
        );
        Ok(())
    }

    fn canonical_peer_receipt_parent(
        network: T::NetworkId,
        receipt: &TransactionReceipt,
    ) -> Result<types::H256, Error<T>> {
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Header {
            number: types::U64,
            hash: types::H256,
            parent_hash: types::H256,
        }
        let invalid = || Error::<T>::JsonDeserializationError;
        let height = receipt.block_number.ok_or_else(invalid)?;
        let block = receipt.block_hash.ok_or_else(invalid)?;
        let header: Header = Self::eth_json_rpc_request(
            "eth_getBlockByNumber",
            &(types::BlockNumber::from(height), false),
            network,
        )?;
        ensure!(
            header.number == height
                && header.hash == block
                && !height.is_zero()
                && !header.parent_hash.is_zero()
                && header.parent_hash != block,
            invalid()
        );
        Ok(header.parent_hash)
    }
}

#[cfg(test)]
#[path = "../tests/governed_peer_receipt.rs"]
mod tests;
