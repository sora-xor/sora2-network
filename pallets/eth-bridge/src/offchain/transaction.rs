// This file is part of the SORA network and Polkaswap app.

// Copyright (c) 2020, 2021, Polka Biome Ltd. All rights reserved.
// SPDX-License-Identifier: BSD-4-Clause

// Redistribution and use in source and binary forms, with or without modification,
// are permitted provided that the following conditions are met:

// Redistributions of source code must retain the above copyright notice, this list
// of conditions and the following disclaimer.
// Redistributions in binary form must reproduce the above copyright notice, this
// list of conditions and the following disclaimer in the documentation and/or other
// materials provided with the distribution.
//
// All advertising materials mentioning features or use of this software must display
// the following acknowledgement: This product includes software developed by Polka Biome
// Ltd., SORA, and Polkaswap.
//
// Neither the name of the Polka Biome Ltd. nor the names of its contributors may be used
// to endorse or promote products derived from this software without specific prior written permission.

// THIS SOFTWARE IS PROVIDED BY Polka Biome Ltd. AS IS AND ANY EXPRESS OR IMPLIED WARRANTIES,
// INCLUDING, BUT NOT LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR
// A PARTICULAR PURPOSE ARE DISCLAIMED. IN NO EVENT SHALL Polka Biome Ltd. BE LIABLE FOR ANY
// DIRECT, INDIRECT, INCIDENTAL, SPECIAL, EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING,
// BUT NOT LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES; LOSS OF USE, DATA, OR PROFITS;
// OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY THEORY OF LIABILITY, WHETHER IN CONTRACT,
// STRICT LIABILITY, OR TORT (INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE
// USE OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.

use crate::offchain::get_storage_value_or_clear;
use crate::requests::{IncomingRequest, LoadIncomingRequest, RequestStatus};
#[cfg(test)]
use crate::tests::mock::Mock;
use crate::{Config, Error, Pallet, Timepoint, STORAGE_PENDING_TRANSACTIONS_KEY};
use alloc::boxed::Box;
use codec::{Decode, Encode};
use frame_support::__private::log::{debug, error};
use frame_support::sp_runtime::offchain::storage::StorageValueRef;
use frame_support::sp_runtime::traits::{BlockNumberProvider, IdentifyAccount, Saturating};
use frame_support::sp_runtime::RuntimeAppPublic;
use frame_support::traits::{GetCallIndex, GetCallName, IsSubType};
use frame_support::{ensure, fail};
use frame_system::offchain::{
    Account, AppCrypto, CreateSignedTransaction, CreateTransactionBase, Signer,
};
use sp_core::H256;
use sp_io::hashing::blake2_256;
use sp_runtime::DispatchError;
use sp_std::collections::btree_map::BTreeMap;
use sp_std::vec::Vec;

type Call<T> = <T as Config>::RuntimeCall;
type BlockNumber<T> = frame_system::pallet_prelude::BlockNumberFor<T>;

/// Information about an extrinsic sent by an off-chain worker. Used to identify extrinsics in
/// finalized blocks.
#[derive(Encode, Decode, scale_info::TypeInfo)]
#[scale_info(skip_type_params(T))]
pub struct SignedTransactionData<T>
where
    T: Config,
{
    pub extrinsic_hash: H256,
    pub submitted_at: Option<BlockNumber<T>>,
    pub call: Call<T>,
}

impl<T: Config> SignedTransactionData<T> {
    pub fn new(
        extrinsic_hash: H256,
        submitted_at: Option<BlockNumber<T>>,
        call: impl Into<Call<T>>,
    ) -> Self {
        SignedTransactionData {
            extrinsic_hash,
            submitted_at,
            call: call.into(),
        }
    }

    pub(super) fn retry_counter_key(&self) -> sp_std::vec::Vec<u8> {
        format!(
            "eth-bridge-ocw::rebuild-retries-{:?}",
            H256(self.call.using_encoded(blake2_256))
        )
        .into_bytes()
    }

    /// Treat a persisted transaction as a hint to its producer. Its signed call may
    /// describe an old receipt, ABI domain, peer set, or runtime call encoding.
    pub(crate) fn reschedule(&self) {
        if let Some(
            call @ crate::Call::approve_request {
                network_id, hash, ..
            },
        ) = <Call<T> as IsSubType<crate::Call<T>>>::is_sub_type(&self.call)
        {
            if Pallet::<T>::ensure_protocol_not_quarantined(call).is_ok() {
                Pallet::<T>::reschedule_queued_request(*network_id, *hash);
            }
        } else if let Ok((id, inner)) = Pallet::<T>::bridge_multisig_call(&self.call) {
            if let Some(call) = inner.is_sub_type() {
                if Pallet::<T>::ensure_protocol_not_quarantined(call).is_ok()
                    && Pallet::<T>::peer_protocol_network(call)
                        .and_then(Pallet::<T>::bridge_account)
                        .as_ref()
                        == Some(id)
                {
                    Pallet::<T>::reschedule_incoming_call(call);
                }
            }
        }
    }
}

impl<T: Config> Pallet<T> {
    /// The Hashi call indices an OCW may sign inside either full-call multisig wrapper.
    pub fn is_ocw_multisig_call_index(index: u8) -> bool {
        crate::Call::<T>::get_call_indices()
            .iter()
            .zip(crate::Call::<T>::get_call_names())
            .any(|(entry, name)| {
                *entry == index
                    && matches!(
                        *name,
                        "register_incoming_request"
                            | "import_incoming_request"
                            | "finalize_incoming_request"
                            | "abort_request"
                    )
            })
    }

    /// Only the two full-call wrappers produced by this worker can authorize
    /// a multisig action. Decode the runtime enum, including its pallet tag.
    fn bridge_multisig_call(call: &Call<T>) -> Result<(&T::AccountId, Call<T>), Error<T>> {
        match <Call<T> as IsSubType<bridge_multisig::Call<T>>>::is_sub_type(call) {
            Some(bridge_multisig::Call::as_multi_threshold_1 { id, call, .. }) => {
                Ok((id, call.as_ref().clone()))
            }
            Some(bridge_multisig::Call::as_multi { id, call, .. }) => {
                let inner =
                    bridge_multisig::Pallet::<T>::decode_call(&blake2_256(call), Some(call))
                        .ok_or(Error::<T>::Forbidden)?;
                Ok((id, inner))
            }
            _ => Err(Error::<T>::Forbidden),
        }
    }

    fn signer_for_protocol_call(call: &Call<T>) -> Result<Signer<T, T::PeerId>, Error<T>> {
        if let Some(crate::Call::cancel_pending_multisig { network_id, .. }) =
            <Call<T> as IsSubType<crate::Call<T>>>::is_sub_type(call)
        {
            let id = Self::bridge_account(*network_id).ok_or(Error::<T>::UnknownNetwork)?;
            return Self::network_signer(*network_id, &id);
        }
        let (id, inner) = Self::bridge_multisig_call(call)?;
        let protocol = <Call<T> as IsSubType<crate::Call<T>>>::is_sub_type(&inner)
            .ok_or(Error::<T>::Forbidden)?;
        ensure!(
            Self::is_ocw_multisig_call_index(protocol.get_call_index()),
            Error::<T>::Forbidden
        );
        Self::ensure_protocol_not_quarantined(protocol)?;
        let network = Self::peer_protocol_network(protocol).ok_or(Error::<T>::Forbidden)?;
        ensure!(
            Self::bridge_account(network).as_ref() == Some(id),
            Error::<T>::UnknownNetwork
        );
        Self::network_signer(network, id)
    }

    fn ensure_protocol_not_quarantined(call: &crate::Call<T>) -> Result<(), Error<T>> {
        match call {
            crate::Call::approve_request {
                network_id, hash, ..
            } => {
                Self::ensure_val_approval_or_settlement(*network_id, *hash)?;
                let request = crate::Requests::<T>::get(network_id, hash)
                    .ok_or(Error::<T>::UnknownRequest)?;
                ensure!(
                    request.network_id() == *network_id,
                    Error::<T>::UnknownNetwork
                );
                Ok(())
            }
            crate::Call::abort_request {
                network_id, hash, ..
            }
            | crate::Call::finalize_incoming_request {
                network_id, hash, ..
            } => {
                let request = crate::Requests::<T>::get(network_id, hash)
                    .ok_or(Error::<T>::UnknownRequest)?;
                ensure!(
                    request.network_id() == *network_id,
                    Error::<T>::UnknownNetwork
                );
                crate::recovery::ensure_request_active::<T>(&request)
            }
            crate::Call::register_incoming_request { incoming_request } => {
                crate::recovery::ensure_incoming_active::<T>(incoming_request)
            }
            crate::Call::import_incoming_request {
                load_incoming_request,
                incoming_request_result,
            } => {
                crate::recovery::ensure_request_active::<T>(
                    &crate::requests::OffchainRequest::LoadIncoming(load_incoming_request.clone()),
                )?;
                if let Ok(request) = incoming_request_result {
                    ensure!(
                        request.network_id() == load_incoming_request.network_id(),
                        Error::<T>::UnknownNetwork
                    );
                    crate::recovery::ensure_incoming_active::<T>(request)?;
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn network_signer(
        network: T::NetworkId,
        multisig: &T::AccountId,
    ) -> Result<Signer<T, T::PeerId>, Error<T>> {
        let peers = Self::peers(network);
        let signatories =
            bridge_multisig::Accounts::<T>::get(multisig).ok_or(Error::<T>::UnknownNetwork)?;
        let public_keys =
            <T::PeerId as AppCrypto<T::Public, T::Signature>>::RuntimeAppPublic::all()
                .into_iter()
                .filter_map(|key| {
                    let generic =
                        <T::PeerId as AppCrypto<T::Public, T::Signature>>::GenericPublic::from(key);
                    let public: T::Public = generic.into();
                    let account = public.clone().into_account();
                    (peers.contains(&account) && signatories.is_signatory(&account))
                        .then_some(public)
                })
                .collect();
        let signer = Signer::<T, T::PeerId>::any_account().with_filter(public_keys);
        ensure!(signer.can_sign(), Error::<T>::NoLocalAccountForSigning);
        Ok(signer)
    }

    #[cfg(test)]
    pub(crate) fn get_signer() -> Result<Signer<T, T::PeerId>, Error<T>> {
        let signer = Signer::<T, T::PeerId>::any_account();
        if !signer.can_sign() {
            error!("[Ethereum bridge] No local account available");
            fail!(<Error<T>>::NoLocalAccountForSigning);
        }
        Ok(signer)
    }

    pub(crate) fn get_keystore_accounts() -> Vec<<T as frame_system::pallet::Config>::AccountId> {
        <<T as Config>::PeerId as AppCrypto<T::Public, T::Signature>>::RuntimeAppPublic::all()
            .into_iter()
            .map(|key| {
                let generic_public = <<T as Config>::PeerId as AppCrypto<
                    T::Public,
                    T::Signature,
                >>::GenericPublic::from(key);
                let public: T::Public = generic_public.into();
                public.into_account()
            })
            .collect()
    }

    /// Sends a substrate transaction signed by an off-chain worker. After a successful signing
    /// information about the extrinsic is added to pending transactions storage, because according
    /// to [`sp_runtime::ApplyExtrinsicResult`](https://substrate.dev/rustdocs/v3.0.0/sp_runtime/type.ApplyExtrinsicResult.html)
    /// an extrinsic may not be imported to the block and thus should be re-sent.
    pub(crate) fn send_transaction<LocalCall>(call: LocalCall) -> Result<(), Error<T>>
    where
        T: CreateSignedTransaction<LocalCall>,
        LocalCall: Clone + GetCallName + Encode + Into<<T as Config>::RuntimeCall>,
    {
        let signer = Self::signer_for_protocol_call(&call.clone().into())?;
        debug!("Sending signed transaction: {}", call.get_call_name());
        let result = Self::send_signed_transaction(&signer, &call);

        match result {
            Some((account, res)) => {
                if let Err(e) = res {
                    error!(
                        "[{:?}] Failed to send signed transaction: {:?}",
                        account.id, e
                    );
                    fail!(<Error<T>>::FailedToSendSignedTransaction);
                }
            }
            _ => {
                error!("Failed to send signed transaction");
                fail!(<Error<T>>::NoLocalAccountForSigning);
            }
        };
        Ok(())
    }

    pub(crate) fn send_multisig_transaction(
        call: crate::Call<T>,
        timepoint: Timepoint<T>,
        network_id: T::NetworkId,
    ) -> Result<(), Error<T>> {
        let bridge_account = Self::bridge_account(network_id).ok_or(Error::<T>::UnknownNetwork)?;
        let threshold = bridge_multisig::Accounts::<T>::get(&bridge_account)
            .ok_or(Error::<T>::UnknownNetwork)?
            .threshold_num();
        let call = if threshold == 1 {
            bridge_multisig::Call::as_multi_threshold_1 {
                id: bridge_account,
                call: Box::new(<<T as Config>::RuntimeCall>::from(call)),
                timepoint,
            }
        } else {
            let runtime_call = <<T as Config>::RuntimeCall>::from(call);
            let max_weight =
                frame_support::dispatch::GetDispatchInfo::get_dispatch_info(&runtime_call)
                    .total_weight();
            let vec = runtime_call.encode();
            bridge_multisig::Call::as_multi {
                id: bridge_account,
                maybe_timepoint: Some(timepoint),
                call: vec,
                store_call: true,
                max_weight,
            }
        };
        Self::send_transaction::<bridge_multisig::Call<T>>(call)
    }

    /// Send a transaction to finalize the incoming request.
    pub(crate) fn send_finalize_incoming_request(
        hash: H256,
        timepoint: Timepoint<T>,
        network_id: T::NetworkId,
    ) -> Result<(), Error<T>> {
        debug!("send_incoming_request_result: {:?}", hash);
        let transfer_call = crate::Call::<T>::finalize_incoming_request { hash, network_id };
        Self::send_multisig_transaction(transfer_call, timepoint, network_id)
    }

    pub(crate) fn send_import_incoming_request(
        load_incoming_request: LoadIncomingRequest<T>,
        incoming_request_result: Result<IncomingRequest<T>, DispatchError>,
        network_id: T::NetworkId,
    ) -> Result<(), Error<T>> {
        let timepoint = load_incoming_request.timepoint();
        debug!(
            "send_import_incoming_request: {:?}",
            incoming_request_result
        );
        let import_call = crate::Call::<T>::import_incoming_request {
            load_incoming_request,
            incoming_request_result,
        };
        Self::send_multisig_transaction(import_call, timepoint, network_id)
    }

    /// Send 'abort request' transaction.
    pub(crate) fn send_abort_request(
        request_hash: H256,
        request_error: Error<T>,
        timepoint: Timepoint<T>,
        network_id: T::NetworkId,
    ) -> Result<(), Error<T>> {
        debug!("send_abort_request: {:?}", request_hash);
        ensure!(
            crate::RequestStatuses::<T>::get(network_id, request_hash)
                == Some(RequestStatus::Pending),
            Error::<T>::ExpectedPendingRequest
        );
        let abort_request_call = crate::Call::<T>::abort_request {
            hash: request_hash,
            error: request_error.into(),
            network_id,
        };
        Self::send_multisig_transaction(abort_request_call, timepoint, network_id)
    }

    fn cache_submission(signed_transaction_data: SignedTransactionData<T>) {
        let mut s_signed_txs = StorageValueRef::persistent(STORAGE_PENDING_TRANSACTIONS_KEY);
        let mut transactions =
            get_storage_value_or_clear::<BTreeMap<H256, SignedTransactionData<T>>>(
                &mut s_signed_txs,
                "pending transactions",
            )
            .unwrap_or_default();
        if signed_transaction_data.submitted_at.is_some() {
            StorageValueRef::persistent(&signed_transaction_data.retry_counter_key()).clear();
        }
        transactions.insert(
            signed_transaction_data.extrinsic_hash,
            signed_transaction_data,
        );
        s_signed_txs.set(&transactions);
    }

    /// Sends a multisig transaction to register the parsed (from pre-incoming) incoming request.
    /// (see `register_incoming_request`).
    pub(crate) fn send_register_incoming_request(
        incoming_request: IncomingRequest<T>,
        timepoint: Timepoint<T>,
        network_id: T::NetworkId,
    ) -> Result<(), Error<T>> {
        let register_call = crate::Call::<T>::register_incoming_request { incoming_request };
        Self::send_multisig_transaction(register_call, timepoint, network_id)
    }

    /// Submit and track the exact signed bytes. Recreating an extrinsic to
    /// obtain its hash assumes a deterministic signer and identical nonce/era.
    pub(super) fn send_signed_transaction<LocalCall: Clone + Into<Call<T>>>(
        signer: &Signer<T, T::PeerId>,
        call: &LocalCall,
    ) -> Option<(Account<T>, Result<(), ()>)>
    where
        T: CreateSignedTransaction<LocalCall>,
    {
        signer.accounts_from_keys().find_map(|account| {
            let mut account_data = frame_system::Account::<T>::get(&account.id);
            let xt =
                <T as CreateSignedTransaction<LocalCall>>::create_signed_transaction::<T::PeerId>(
                    <T as CreateTransactionBase<LocalCall>>::RuntimeCall::from(call.clone()),
                    account.public.clone(),
                    account.id.clone(),
                    account_data.nonce,
                )?;
            let bytes = xt.encode();
            let hash = H256(blake2_256(&bytes));
            #[cfg(test)]
            let result = if T::Mock::should_fail_send_signed_transaction() {
                Err(())
            } else {
                sp_io::offchain::submit_transaction(bytes)
            };
            #[cfg(not(test))]
            let result = sp_io::offchain::submit_transaction(bytes);
            let submitted_at = result.is_ok().then(|| {
                // Match FRAME's offchain nonce handling for subsequent calls in this worker.
                account_data.nonce = account_data.nonce.saturating_add(1u32.into());
                frame_system::Account::<T>::insert(&account.id, account_data);
                frame_system::Pallet::<T>::current_block_number()
            });
            Self::cache_submission(SignedTransactionData::<T>::new(
                hash,
                submitted_at,
                call.clone(),
            ));
            Some((account, result))
        })
    }
}
