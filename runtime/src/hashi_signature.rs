// This file is part of the SORA network and Polkaswap app.
// SPDX-License-Identifier: BSD-4-Clause

use crate::{EthBridge, RuntimeCall, Signature};
use frame_support::traits::{GetCallIndex, PalletInfoAccess};
use sp_runtime::generic::SignedExtrinsicCheck;
use sp_runtime::transaction_validity::{InvalidTransaction, TransactionValidityError};

/// Enforces a single outer ECDSA representation on transactions issued by Hashi peers.
#[derive(Default)]
pub struct HashiSignatureCheck;

impl HashiSignatureCheck {
    fn is_worker_call(call: &RuntimeCall) -> bool {
        use eth_bridge::Call as HashiCall;
        match call {
            RuntimeCall::EthBridge(
                HashiCall::approve_request { .. } | HashiCall::cancel_pending_multisig { .. },
            ) => true,
            RuntimeCall::BridgeMultisig(bridge_multisig::Call::as_multi_threshold_1 {
                call,
                ..
            }) => {
                matches!(call.as_ref(), RuntimeCall::EthBridge(protocol) if EthBridge::is_ocw_multisig_call_index(protocol.get_call_index()))
            }
            RuntimeCall::BridgeMultisig(bridge_multisig::Call::as_multi { call, .. }) => {
                // The worker supplies a SCALE RuntimeCall. Its first two bytes identify the
                // pallet and call without allocating or decoding its untrusted arguments.
                let [pallet, method, ..] = call.as_slice() else {
                    return false;
                };
                usize::from(*pallet) == EthBridge::index()
                    && EthBridge::is_ocw_multisig_call_index(*method)
            }
            _ => false,
        }
    }
}

impl SignedExtrinsicCheck<RuntimeCall, Signature> for HashiSignatureCheck {
    fn check(call: &RuntimeCall, signature: &Signature) -> Result<(), TransactionValidityError> {
        let raw = match signature {
            Signature::Ecdsa(signature) => &signature.0,
            Signature::Eth(signature) => &signature.0,
            _ => return Ok(()),
        };
        if !common::eth::is_canonical_ecdsa_signature(raw) && Self::is_worker_call(call) {
            return Err(InvalidTransaction::BadProof.into());
        }
        Ok(())
    }
}
