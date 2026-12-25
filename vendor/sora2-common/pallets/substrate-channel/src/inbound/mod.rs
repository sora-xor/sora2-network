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

//! Channel for passing messages from ethereum to substrate.

use bridge_types::traits::{MessageDispatch, MessageDispatchOutcome, Verifier};
use bridge_types::types::MessageId;
use bridge_types::SubNetworkId;
use frame_support::dispatch::{DispatchResult, Pays};
use frame_support::traits::Get;

#[cfg(feature = "runtime-benchmarks")]
mod benchmarking;

pub mod weights;
pub use weights::WeightInfo;

#[cfg(test)]
mod test;

pub use pallet::*;

/// Record provenance only after verification and dispatch of a native source message.
pub trait DeliveryObserver {
    fn delivered(
        network: bridge_types::SubNetworkId,
        commitment: bridge_types::H256,
        id: bridge_types::H256,
        payload: &[u8],
    );
    fn weight(messages: u32) -> frame_support::weights::Weight;
}
impl DeliveryObserver for () {
    fn delivered(
        _: bridge_types::SubNetworkId,
        _: bridge_types::H256,
        _: bridge_types::H256,
        _: &[u8],
    ) {
    }
    fn weight(_: u32) -> frame_support::weights::Weight {
        frame_support::weights::Weight::zero()
    }
}

#[frame_support::pallet]
pub mod pallet {
    use super::DeliveryObserver;
    use super::*;
    use bridge_types::GenericNetworkId;
    use frame_support::pallet_prelude::*;
    use frame_support::traits::StorageVersion;
    use frame_support::weights::Weight;
    use frame_system::pallet_prelude::*;
    use sp_std::prelude::*;

    #[pallet::config]
    pub trait Config:
        frame_system::Config<RuntimeEvent: From<Event<Self>>> + pallet_timestamp::Config
    {
        /// Verifier module for message verification.
        type Verifier: Verifier;

        /// Verifier module for message verification.
        type MessageDispatch: MessageDispatch<Self, SubNetworkId, MessageId, ()>;

        /// A configuration for base priority of unsigned transactions.
        #[pallet::constant]
        type UnsignedPriority: Get<TransactionPriority>;

        /// A configuration for longevity of unsigned transactions.
        #[pallet::constant]
        type UnsignedLongevity: Get<u64>;

        #[pallet::constant]
        type ThisNetworkId: Get<GenericNetworkId>;

        /// Max bytes in a message payload
        type MaxMessagePayloadSize: Get<u32>;

        /// Max number of messages that can be queued and committed in one go for a given channel.
        type MaxMessagesPerCommit: Get<u32>;

        /// Reserve room for at most one protocol response per incoming message
        /// before consuming its nonce. The runtime must account for queued output.
        type DeliveryObserver: DeliveryObserver;
        type ResponseCapacity: frame_support::traits::Contains<(SubNetworkId, u32)>;

        /// Weight information for extrinsics in this pallet
        type WeightInfo: WeightInfo;
    }

    #[pallet::storage]
    pub type ChannelNonces<T: Config> = StorageMap<_, Identity, SubNetworkId, u64, ValueQuery>;

    /// The current storage version.
    const STORAGE_VERSION: StorageVersion = StorageVersion::new(1);

    #[pallet::pallet]
    #[pallet::storage_version(STORAGE_VERSION)]
    #[pallet::without_storage_info]
    pub struct Pallet<T>(PhantomData<T>);

    #[pallet::hooks]
    impl<T: Config> Hooks<BlockNumberFor<T>> for Pallet<T> {}

    #[pallet::event]
    // #[pallet::generate_deposit(pub(super) fn deposit_event)]
    // This pallet don't have events
    pub enum Event<T: Config> {}

    #[pallet::error]
    pub enum Error<T> {
        /// Message came from an invalid network.
        InvalidNetwork,
        /// Message came from an invalid outbound channel on the Ethereum side.
        InvalidSourceChannel,
        /// Submitted invalid commitment type.
        InvalidCommitment,
        /// Message has an unexpected nonce.
        InvalidNonce,
        /// Incorrect reward fraction
        InvalidRewardFraction,
        /// This contract already exists
        ContractExists,
        /// Call encoding failed.
        CallEncodeFailed,
        /// Bridge execution remains quarantined by the recovery release.
        RecoveryHalted,
        ResponseQueueFull,
    }

    #[cfg(test)]
    mod boundary_tests {
        include!("boundary_tests.rs");
    }

    impl<T: Config> Pallet<T> {
        // Recheck sequence validity at the mutation boundary after proof verification.
        fn update_channel_nonce(network_id: SubNetworkId, new_nonce: u64) -> DispatchResult {
            <ChannelNonces<T>>::try_mutate(network_id, |nonce| -> DispatchResult {
                if nonce.checked_add(1) != Some(new_nonce) {
                    Err(Error::<T>::InvalidNonce.into())
                } else {
                    *nonce = new_nonce;
                    Ok(())
                }
            })
        }

        /// Read-only admission for a peer-authenticated fresh Substrate batch.
        pub fn validate_submission(
            network_id: SubNetworkId,
            commitment: &bridge_types::GenericCommitment<
                T::MaxMessagesPerCommit,
                T::MaxMessagePayloadSize,
            >,
            proof: &<T::Verifier as Verifier>::Proof,
        ) -> DispatchResult {
            ensure!(
                crate::recovery::inbound_allowed::<T>(),
                Error::<T>::RecoveryHalted
            );
            let bridge_types::GenericCommitment::Sub(batch) = commitment else {
                frame_support::fail!(Error::<T>::InvalidCommitment);
            };
            ensure!(
                ChannelNonces::<T>::get(network_id).checked_add(1) == Some(batch.nonce),
                Error::<T>::InvalidNonce
            );
            // Recovery journals replies without sending them. In ordinary mode,
            // reject a congested batch before dispatch so it remains retryable.
            if !crate::recovery::in_progress() {
                ensure!(
                    <T::ResponseCapacity as frame_support::traits::Contains<_>>::contains(&(
                        network_id,
                        batch.messages.len() as u32
                    )),
                    Error::<T>::ResponseQueueFull
                );
            }
            for index in 0..batch.messages.len() {
                ensure!(
                    !bridge_types::recovery::message_quarantined(
                        network_id.into(),
                        MessageId::batched(
                            network_id.into(),
                            T::ThisNetworkId::get(),
                            batch.nonce,
                            index as u64
                        )
                        .hash(),
                    ),
                    Error::<T>::RecoveryHalted
                );
            }
            T::Verifier::verify(network_id.into(), commitment.hash(), proof)
        }

        fn submit_weight(
            commitment: &bridge_types::GenericCommitment<
                T::MaxMessagesPerCommit,
                T::MaxMessagePayloadSize,
            >,
            proof: &<T::Verifier as Verifier>::Proof,
        ) -> Weight {
            let commitment_weight = match commitment {
                bridge_types::GenericCommitment::EVM(_)
                | bridge_types::GenericCommitment::TON(_) => {
                    <T as frame_system::Config>::BlockWeights::get().max_block
                }
                bridge_types::GenericCommitment::Sub(commitment) => commitment
                    .messages
                    .iter()
                    .map(|m| T::MessageDispatch::dispatch_weight(&m.payload))
                    .fold(Weight::zero(), |acc, w| acc.saturating_add(w)),
            };

            let proof_weight = T::Verifier::verify_weight(proof);

            <T as Config>::WeightInfo::submit()
                .saturating_add(bridge_types::recovery::completion_weight::<T>(4))
                .saturating_add(
                    T::DbWeight::get().reads(3 + 2 * T::MaxMessagesPerCommit::get() as u64),
                )
                .saturating_add(Weight::from_parts(
                    0,
                    8192u64.saturating_add(
                        (T::MaxMessagesPerCommit::get() as u64)
                            .saturating_mul(T::MaxMessagePayloadSize::get() as u64 + 8192),
                    ),
                ))
                .saturating_add(commitment_weight)
                .saturating_add(proof_weight)
                // Signed admission may verify in validation, preparation and dispatch.
                // Keep a conservative bound until new submission benchmarks are collected.
                .saturating_mul(3)
                .saturating_add(T::DeliveryObserver::weight(match commitment {
                    bridge_types::GenericCommitment::Sub(batch) => batch.messages.len() as u32,
                    _ => 0,
                }))
        }
    }

    #[pallet::call]
    impl<T: Config> Pallet<T> {
        #[pallet::call_index(0)]
        #[pallet::weight(Pallet::<T>::submit_weight(commitment, proof))]
        pub fn submit(
            origin: OriginFor<T>,
            network_id: SubNetworkId,
            commitment: bridge_types::GenericCommitment<
                T::MaxMessagesPerCommit,
                T::MaxMessagePayloadSize,
            >,
            proof: <T::Verifier as Verifier>::Proof,
        ) -> DispatchResultWithPostInfo {
            let raw: Result<frame_system::RawOrigin<T::AccountId>, OriginFor<T>> = origin.into();
            match raw {
                Ok(frame_system::RawOrigin::Signed(_) | frame_system::RawOrigin::None) => {}
                _ => return Err(sp_runtime::DispatchError::BadOrigin.into()),
            }
            Self::validate_submission(network_id, &commitment, &proof)?;
            let bridge_types::GenericCommitment::Sub(sub_commitment) = commitment else {
                frame_support::fail!(Error::<T>::InvalidCommitment);
            };
            // Verify batch nonce
            Self::update_channel_nonce(network_id, sub_commitment.nonce)?;

            let commitment_hash = sub_commitment.hash();
            let mut outcome = if sub_commitment.messages.is_empty() {
                MessageDispatchOutcome::Failed
            } else {
                MessageDispatchOutcome::Applied
            };
            for (idx, message) in sub_commitment.messages.into_iter().enumerate() {
                let message_id = MessageId::batched(
                    network_id.into(),
                    T::ThisNetworkId::get(),
                    sub_commitment.nonce,
                    idx as u64,
                );
                if T::MessageDispatch::dispatch(
                    network_id,
                    message_id,
                    message.timepoint,
                    &message.payload,
                    (),
                ) == MessageDispatchOutcome::Failed
                {
                    outcome = MessageDispatchOutcome::Failed;
                }
                T::DeliveryObserver::delivered(
                    network_id,
                    commitment_hash,
                    message_id.hash(),
                    &message.payload,
                );
            }
            // Local failure consumes the authenticated batch nonce and remains free.
            let _ = outcome;
            Ok(Pays::No.into())
        }
    }

    // Keep the deployed bridge worker wire format and fee policy during this SDK migration.
    // The FRAME macro recognizes this exact attribute when retaining legacy admission.
    #[allow(deprecated)]
    #[pallet::validate_unsigned]
    impl<T: Config> ValidateUnsigned for Pallet<T> {
        type Call = Call<T>;
        fn validate_unsigned(_source: TransactionSource, call: &Self::Call) -> TransactionValidity {
            let Call::submit {
                network_id,
                commitment,
                proof,
            } = call
            else {
                return InvalidTransaction::Call.into();
            };
            Self::validate_submission(*network_id, commitment, proof)
                .map_err(|_| InvalidTransaction::BadProof)?;
            ValidTransaction::with_tag_prefix("SubstrateBridgeAuthenticatedSubmit")
                .priority(T::UnsignedPriority::get())
                .longevity(T::UnsignedLongevity::get())
                .and_provides((network_id, commitment.hash()))
                .propagate(true)
                .build()
        }

        fn pre_dispatch(
            call: &Self::Call,
        ) -> Result<(), sp_runtime::transaction_validity::TransactionValidityError> {
            Self::validate_unsigned(TransactionSource::InBlock, call).map(drop)
        }
    }
}
