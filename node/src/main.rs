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

//! Substrate Node Template CLI library.
#![warn(missing_docs)]
// Enable correctness, suspicious-code and performance checks while legacy style
// and simplification findings are migrated separately to narrow exceptions.
#![allow(
    clippy::style,
    clippy::complexity,
    reason = "incremental adoption of the shared first-party lint policy"
)]

#[macro_use]
mod service;
mod babe_epoch_repair;
#[cfg(feature = "runtime-benchmarks")]
mod benchmarking;
mod bridge_bootstrap_policy;
mod bridge_local_quarantine;
mod bridge_priority_manifest;
mod bridge_priority_scan;
mod bridge_scan_cursor;
mod cli;
mod command;
mod data_feed_metrics;
mod eth_bridge_metrics;
#[cfg(feature = "private-net")]
mod fork_off;
mod guardian_halt;
mod hashi_peer_readiness;
// This fixture uses mainnet genesis; the mainnet release harness still executes
// the actual-Wasm gate independently of private-network feature checks.
#[cfg(all(test, not(feature = "private-net")))]
mod bridge_priority_wasm_tests;
#[cfg(all(test, not(feature = "private-net")))]
mod governed_peer_admission_wasm_tests;
#[cfg(all(test, not(feature = "private-net")))]
mod ocw_only_halt_wasm_tests;
mod recovery;
mod recovery_acknowledgement;
mod recovery_bootnodes;
mod recovery_evidence;
mod recovery_hashi;
mod rpc;

#[allow(
    clippy::result_large_err,
    reason = "preserve the upstream SDK CLI result type at the command boundary"
)]
fn main() -> sc_cli::Result<()> {
    command::run()
}
