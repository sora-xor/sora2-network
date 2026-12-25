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

#![warn(unused_extern_crates)]

//! Service implementation. Specialized wrapper over substrate service.

use codec::Encode;
use framenode_runtime::eth_bridge::{
    self, STORAGE_BOOTSTRAP_READY_KEY, STORAGE_ETH_NODE_PARAMS,
    STORAGE_LOCAL_SIGNING_KEY_READY_KEY, STORAGE_NETWORK_IDS_KEY, STORAGE_PEER_MARKER_KEY,
    STORAGE_PEER_SECRET_KEY, STORAGE_SIDECHAIN_RPC_CONFIGURED_KEY,
    STORAGE_SUBSTRATE_RPC_CONFIGURED_KEY, STORAGE_SUB_NODE_URL_KEY,
};
use framenode_runtime::opaque::Block;
use framenode_runtime::{self, BeefyId, RuntimeApi};
use log::debug;
use prometheus_endpoint::Registry;
use sc_client_api::{Backend, BlockBackend, StorageProvider};
use sc_executor::WasmExecutor;
use sc_network::{config::MultiaddrWithPeerId, multiaddr::Protocol, Multiaddr, NetworkBackend};
use sc_network_sync::strategy::warp::WarpSyncConfig;
use sc_service::config::PrometheusConfig;
use sc_service::error::Error as ServiceError;
use sc_service::{Configuration, TaskManager};
use sc_transaction_pool_api::OffchainTransactionPoolFactory;
use sp_blockchain::HeaderBackend;
use sp_consensus_babe::inherents::BabeCreateInherentDataProviders;
use sp_core::offchain::OffchainStorage;
use sp_core::ByteArray;
use sp_keystore::Keystore;
use sp_runtime::offchain::STORAGE_PREFIX;
use sp_runtime::traits::{Block as BlockT, IdentifyAccount};
use std::collections::BTreeSet;
use std::fs::File;
use std::net::{IpAddr, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use telemetry::{Telemetry, TelemetryWorker, TelemetryWorkerHandle};

// Historical SORA runtimes on mainnet require these imports during sync, so the
// node must expose them even in non-benchmark release builds.
pub(crate) type HostFunctions = sc_executor::sp_wasm_interface::ExtendedHostFunctions<
    (
        sp_io::SubstrateHostFunctions,
        frame_benchmarking::benchmarking::HostFunctions,
    ),
    crate::bridge_local_quarantine::storage::HostFunctions,
>;
pub(crate) type FullClient =
    sc_service::TFullClient<Block, RuntimeApi, WasmExecutor<HostFunctions>>;
pub(crate) type FullBackend = sc_service::TFullBackend<Block>;
type FullSelectChain = sc_consensus::LongestChain<FullBackend, Block>;
type TransactionPool = sc_transaction_pool::TransactionPoolHandle<Block, FullClient>;
type FullGrandpaBlockImport =
    sc_finality_grandpa::GrandpaBlockImport<FullBackend, Block, FullClient, FullSelectChain>;
type FullBeefyBlockImport = beefy_gadget::import::BeefyBlockImport<
    Block,
    FullBackend,
    FullClient,
    FullGrandpaBlockImport,
    BeefyId,
>;
type FullBabeBlockImport = sc_consensus_babe::BabeBlockImport<
    Block,
    FullClient,
    FullBeefyBlockImport,
    BabeCreateInherentDataProviders<Block>,
    FullSelectChain,
>;
type RecoveryBabeBlockImport = crate::recovery::RecoveryBlockImport<FullBabeBlockImport>;
#[derive(Clone, Debug, serde::Deserialize)]
struct BridgePeerConfig {
    networks: std::collections::BTreeMap<framenode_runtime::NetworkId, eth_bridge::NodeParams>,
    #[serde(default)]
    recovery_scan_start: Option<crate::bridge_scan_cursor::ScanStart>,
}
const GRANDPA_JUSTIFICATION_PERIOD: u32 = 512;

// If we're using prometheus, use a registry with a prefix of `polkadot`.
#[allow(
    clippy::result_large_err,
    reason = "preserve the upstream SDK service error type at the node integration boundary"
)]
fn set_prometheus_registry(config: &mut Configuration) -> Result<(), ServiceError> {
    if let Some(PrometheusConfig { registry, .. }) = config.prometheus_config.as_mut() {
        *registry = Registry::new_custom(Some("polkadot".into()), None)?;
    }

    Ok(())
}

#[allow(
    clippy::result_large_err,
    reason = "preserve the upstream SDK service error type at the node integration boundary"
)]
fn bridge_config_path(config: &Configuration) -> Result<PathBuf, ServiceError> {
    let path = config
        .network
        .net_config_path
        .clone()
        .or(config.database.path().map(|path| path.to_owned()))
        .ok_or_else(|| ServiceError::Other("Expected network or database path.".into()))?;

    path.ancestors()
        .nth(1)
        .map(|ancestor| {
            let mut bridge_path = ancestor.to_owned();
            bridge_path.push("bridge/eth.json");
            bridge_path
        })
        .ok_or_else(|| {
            ServiceError::Other(format!(
                "Failed to resolve ethereum bridge config path from {:?}",
                path
            ))
        })
}

fn resolve_libp2p_bootnodes(config: &mut Configuration) {
    if !matches!(
        config.network.network_backend,
        sc_network::config::NetworkBackendType::Libp2p
    ) {
        return;
    }

    let mut resolved = Vec::new();

    for bootnode in &config.network.boot_nodes {
        let mut protocols = bootnode.multiaddr.iter();
        let host = match protocols.next() {
            Some(Protocol::Dns(host)) | Some(Protocol::Dns4(host)) | Some(Protocol::Dns6(host)) => {
                host.into_owned()
            }
            _ => continue,
        };
        let port = match protocols.next() {
            Some(Protocol::Tcp(port)) => port,
            _ => continue,
        };
        let tail: Vec<_> = protocols.collect();

        match (host.as_str(), port).to_socket_addrs() {
            Ok(addresses) => {
                for address in addresses {
                    let mut multiaddr = Multiaddr::empty();
                    match address.ip() {
                        IpAddr::V4(ip) => multiaddr.push(Protocol::Ip4(ip)),
                        IpAddr::V6(ip) => multiaddr.push(Protocol::Ip6(ip)),
                    }
                    multiaddr.push(Protocol::Tcp(address.port()));
                    for protocol in &tail {
                        multiaddr.push(protocol.clone());
                    }

                    let candidate = MultiaddrWithPeerId {
                        multiaddr,
                        peer_id: bootnode.peer_id,
                    };
                    if !config.network.boot_nodes.contains(&candidate)
                        && !resolved.contains(&candidate)
                    {
                        resolved.push(candidate);
                    }
                }
            }
            Err(error) => {
                log::warn!(
                    "Failed to resolve libp2p bootnode {}:{}: {}",
                    host,
                    port,
                    error
                );
            }
        }
    }

    if !resolved.is_empty() {
        log::info!(
            "Resolved {} libp2p bootnode address(es) from DNS bootnodes",
            resolved.len()
        );
        config.network.boot_nodes.extend(resolved);
    }
}

#[allow(
    clippy::result_large_err,
    reason = "preserve the upstream SDK service error type at the node integration boundary"
)]
fn load_bridge_peer_config(path: &Path) -> Result<BridgePeerConfig, ServiceError> {
    let file = File::open(path).map_err(|error| {
        ServiceError::Other(format!(
            "Ethereum bridge node config not found at {:?}: {}",
            path, error
        ))
    })?;

    serde_json::from_reader(&file).map_err(|error| {
        ServiceError::Other(format!(
            "Invalid ethereum bridge node config at {:?}: {}",
            path, error
        ))
    })
}

fn local_rpc_listen_addr(config: &Configuration) -> Option<std::net::SocketAddr> {
    config
        .rpc
        .addr
        .as_ref()
        .and_then(|endpoints| endpoints.first().map(|endpoint| endpoint.listen_addr))
}

#[allow(
    clippy::result_large_err,
    reason = "preserve the upstream SDK service error type at the node integration boundary"
)]
fn bridge_rpc_url(listen_addr: Option<std::net::SocketAddr>) -> Result<String, ServiceError> {
    listen_addr
        .map(|addr| {
            let normalized = match addr {
                std::net::SocketAddr::V4(addr) if addr.ip().is_unspecified() => {
                    std::net::SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, addr.port()))
                }
                std::net::SocketAddr::V6(addr) if addr.ip().is_unspecified() => {
                    std::net::SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, addr.port()))
                }
                addr => addr,
            };
            format!("http://{}", normalized)
        })
        .ok_or_else(|| {
            ServiceError::Other(
                "HTTP RPC should be enabled for ethereum bridge. Please enable it via `--rpc-port <port>`."
                    .into(),
            )
        })
}

fn set_offchain_u64_metric<S: OffchainStorage>(storage: &mut S, key: &[u8], value: u64) {
    storage.set(STORAGE_PREFIX, key, &value.encode());
}

fn remove_legacy_bridge_secret<S: OffchainStorage>(storage: &mut S) {
    // Signing is handled by the keystore host API. Offchain local storage is
    // readable through unsafe RPC and must never retain a private-key copy.
    storage.remove(STORAGE_PREFIX, STORAGE_PEER_SECRET_KEY);
}

fn set_offchain_network_metric<S: OffchainStorage, N: core::fmt::Debug>(
    storage: &mut S,
    prefix: &str,
    network_id: N,
    value: u64,
) {
    let key = format!("{}-{:?}", prefix, network_id);
    storage.set(STORAGE_PREFIX, key.as_bytes(), &value.encode());
}

#[allow(
    clippy::result_large_err,
    reason = "preserve the upstream SDK service error type at the node integration boundary"
)]
fn resolve_local_bridge_credentials<F>(
    public_keys: Vec<Vec<u8>>,
    mut has_local_keypair: F,
) -> Result<Option<Vec<u8>>, ServiceError>
where
    F: FnMut(&eth_bridge::offchain::crypto::Public) -> Result<bool, ServiceError>,
{
    let mut saw_any_public_key = false;

    for public_key_bytes in public_keys {
        saw_any_public_key = true;

        let bridge_public = eth_bridge::offchain::crypto::Public::from_slice(&public_key_bytes[..])
            .map_err(|_| {
                ServiceError::Other(
                    "Ethereum bridge public key in keystore had an invalid size.".into(),
                )
            })?;
        let substrate_public = sp_core::ecdsa::Public::from(bridge_public.clone());
        let compressed_public = secp256k1::PublicKey::parse_compressed(&substrate_public.0)
            .map_err(|error| {
                ServiceError::Other(format!(
                    "Ethereum bridge public key was invalid: {:?}",
                    error
                ))
            })?;
        let address = common::eth::public_key_to_eth_address(&compressed_public);
        let account = sp_runtime::MultiSigner::Ecdsa(substrate_public.clone()).into_account();
        log::warn!(
            "Peer info: address: {:?}, account: {:?}, {}, public: {:?}",
            address,
            account,
            account,
            substrate_public
        );

        if has_local_keypair(&bridge_public)? {
            return Ok(Some(public_key_bytes));
        }
    }

    if saw_any_public_key {
        log::warn!(
            "Ethereum bridge public key found, but no local signing keypair is available; skipping bridge OCW bootstrap."
        );
    } else {
        log::debug!("Ethereum bridge peer key not found.");
    }

    Ok(None)
}

#[allow(
    clippy::result_large_err,
    reason = "preserve the upstream SDK service error type at the node integration boundary"
)]
fn resolve_local_bridge_bootstrap<F, G>(
    public_keys: Vec<Vec<u8>>,
    has_local_keypair: F,
    load_peer_config: G,
) -> Result<Option<(Vec<u8>, BridgePeerConfig)>, ServiceError>
where
    F: FnMut(&eth_bridge::offchain::crypto::Public) -> Result<bool, ServiceError>,
    G: FnOnce() -> Result<BridgePeerConfig, ServiceError>,
{
    let Some(marker) = resolve_local_bridge_credentials(public_keys, has_local_keypair)? else {
        return Ok(None);
    };

    let peer_config = load_peer_config()?;
    if peer_config.networks.is_empty() {
        return Err(ServiceError::Other(
            "Ethereum bridge node config must contain at least one network.".into(),
        ));
    }
    Ok(Some((marker, peer_config)))
}

#[allow(
    clippy::result_large_err,
    reason = "preserve the upstream SDK service error type at the node integration boundary"
)]
fn initialize_bridge_offchain_storage<S: OffchainStorage>(
    storage: &mut S,
    marker: &[u8],
    peer_config: BridgePeerConfig,
    rpc_listen_addr: Option<std::net::SocketAddr>,
    restored_cursors: std::collections::BTreeMap<framenode_runtime::NetworkId, u64>,
) -> Result<BTreeSet<framenode_runtime::NetworkId>, ServiceError> {
    // Validate all fallible local configuration before publishing a ready marker.
    let rpc_url = bridge_rpc_url(rpc_listen_addr)?;
    if peer_config.networks.is_empty() {
        return Err(ServiceError::Other(
            "Ethereum bridge node config must contain at least one network.".into(),
        ));
    }
    for (network, height) in restored_cursors {
        storage.set(
            STORAGE_PREFIX,
            &eth_bridge::eth_scan_cursor_key(network),
            &height.encode(),
        );
    }
    let mut network_ids = BTreeSet::new();
    for (net_id, params) in peer_config.networks {
        let string = format!("{}-{:?}", STORAGE_ETH_NODE_PARAMS, net_id);
        storage.set(STORAGE_PREFIX, string.as_bytes(), &params.encode());
        set_offchain_network_metric(storage, STORAGE_SIDECHAIN_RPC_CONFIGURED_KEY, net_id, 1);
        network_ids.insert(net_id);
    }
    storage.set(
        STORAGE_PREFIX,
        STORAGE_NETWORK_IDS_KEY,
        &network_ids.encode(),
    );
    storage.set(STORAGE_PREFIX, STORAGE_SUB_NODE_URL_KEY, &rpc_url.encode());
    // This is a public-key activation marker, never a private-key copy.
    storage.set(STORAGE_PREFIX, STORAGE_PEER_MARKER_KEY, &marker.encode());
    set_offchain_u64_metric(storage, STORAGE_BOOTSTRAP_READY_KEY, 1);
    Ok(network_ids)
}

#[allow(
    clippy::result_large_err,
    reason = "preserve the upstream SDK service error type at the node integration boundary"
)]
pub fn new_partial(
    config: &mut Configuration,
    telemetry_worker_handle: Option<TelemetryWorkerHandle>,
    offline: bool,
    recovery_evidence: Option<Arc<crate::recovery_evidence::Recorder>>,
    recovery_bridge_bootstrap: bool,
) -> Result<
    sc_service::PartialComponents<
        FullClient,
        FullBackend,
        FullSelectChain,
        sc_consensus::DefaultImportQueue<Block>,
        TransactionPool,
        (
            impl Fn(
                sc_rpc::SubscriptionTaskExecutor,
            ) -> Result<crate::rpc::RpcExtension, sc_service::Error>,
            (
                RecoveryBabeBlockImport,
                sc_finality_grandpa::LinkHalf<Block, FullClient, FullSelectChain>,
                sc_consensus_babe::BabeLink<Block>,
                beefy_gadget::BeefyVoterLinks<Block, BeefyId>,
            ),
            sc_finality_grandpa::SharedVoterState,
            Option<Telemetry>,
        ),
    >,
    ServiceError,
> {
    crate::recovery::validate_configuration(config)?;
    let recovery = framenode_chain_spec::recovery::config(&*config.chain_spec).cloned();
    set_prometheus_registry(config)?;

    let telemetry = config
        .telemetry_endpoints
        .clone()
        .filter(|x| !x.is_empty())
        .map(move |endpoints| -> Result<_, telemetry::Error> {
            let (worker, mut worker_handle) = if let Some(worker_handle) = telemetry_worker_handle {
                (None, worker_handle)
            } else {
                let worker = TelemetryWorker::new(16)?;
                let worker_handle = worker.handle();
                (Some(worker), worker_handle)
            };
            let telemetry = worker_handle.new_telemetry(endpoints);
            Ok((worker, telemetry))
        })
        .transpose()?;

    let executor = sc_service::new_wasm_executor(&config.executor);

    let (client, backend, keystore_container, task_manager) =
        sc_service::new_full_parts::<Block, RuntimeApi, _>(
            &config,
            telemetry.as_ref().map(|(_, telemetry)| telemetry.handle()),
            executor,
            vec![],
        )?;
    let client = Arc::new(client);
    if let Some(recorder) = &recovery_evidence {
        use sc_client_api::AuxStore as _;
        let info = client.info();
        let marker = client.get_aux(b"sora-nexus/recovery/checkpoint-imported/v1")?;
        recorder.record(serde_json::json!({"kind":"database-open",
            "bestHash":format!("{:#x}",info.best_hash),"bestNumber":info.best_number,
            "finalizedHash":format!("{:#x}",info.finalized_hash),"finalizedNumber":info.finalized_number,
            "genesisHash":format!("{:#x}",info.genesis_hash),"checkpointMarkerPresent":marker.is_some(),
        }),None).map_err(ServiceError::Other)?;
    }
    crate::recovery::validate_startup_network(
        client.info().genesis_hash,
        recovery.is_some(),
        offline,
    )
    .map_err(ServiceError::Other)?;
    if let Some(recovery) = &recovery {
        crate::recovery::validate_database(&client, recovery)?;
        if let Some(recorder) = &recovery_evidence {
            recorder
                .record_database_admission(&client)
                .map_err(ServiceError::Other)?;
        }
        let grandpa_keys = keystore_container
            .keystore()
            .keys(sp_core::crypto::key_types::GRANDPA)
            .map_err(|error| {
                ServiceError::Other(format!("cannot inspect GRANDPA key identifiers: {error}"))
            })?;
        crate::recovery::validate_grandpa_keys(
            recovery,
            &grandpa_keys,
            config.role.is_authority(),
            crate::recovery::maintenance_active(&client, recovery)?,
        )
        .map_err(ServiceError::Other)?;
    }
    // Purge stale seeds for every startup mode, including recovery/offline modes
    // that deliberately skip bootstrap. Do this before configuration can fail.
    if let Some(mut storage) = backend.offchain_storage() {
        remove_legacy_bridge_secret(&mut storage);
    }
    // Worker readiness is reported by recovery_acknowledgement::on_startup
    // before the runner starts. A legacy raw latch alone is not that decision.
    let bridge_bootstrap = if !crate::bridge_bootstrap_policy::enabled(
        recovery.is_some(),
        offline,
        config.offchain_worker.enabled,
        recovery_bridge_bootstrap,
    ) {
        // Recovery defaults never re-arm HASHI from retained validator keys/files.
        if !offline {
            log::info!(
                target: "eth_bridge",
                "SORA Nexus recovery mode: bridge bootstrap skipped; use --offchain-worker always with the recovery chain's bridge/eth.json to prepare a bridge peer before activation"
            );
        }
        None
    } else {
        let bridge_public_keys = keystore_container
            .keystore()
            .keys(eth_bridge::KEY_TYPE)
            .unwrap_or_default();
        resolve_local_bridge_bootstrap(
            bridge_public_keys,
            |public_key| {
                // Availability checks only need the public key and key type.
                // Do not deserialize a secret pair during bootstrap.
                Ok(keystore_container
                    .keystore()
                    .has_keys(&[(public_key.to_raw_vec(), eth_bridge::KEY_TYPE)]))
            },
            || {
                let path = bridge_config_path(config)?;
                load_bridge_peer_config(&path)
            },
        )?
    };

    if let Some(mut storage) = backend.offchain_storage() {
        set_offchain_u64_metric(
            &mut storage,
            STORAGE_LOCAL_SIGNING_KEY_READY_KEY,
            u64::from(bridge_bootstrap.is_some()),
        );
        set_offchain_u64_metric(&mut storage, STORAGE_BOOTSTRAP_READY_KEY, 0);
        set_offchain_u64_metric(
            &mut storage,
            STORAGE_SUBSTRATE_RPC_CONFIGURED_KEY,
            u64::from(local_rpc_listen_addr(config).is_some()),
        );
    }

    let mut hashi_readiness = None;
    if let Some((marker, peer_config)) = bridge_bootstrap {
        let mut storage = backend.offchain_storage().ok_or_else(|| {
            ServiceError::Other(
                "Ethereum bridge offchain storage is unavailable for local bridge bootstrap."
                    .into(),
            )
        })?;
        let restored_cursors = if recovery.is_some() {
            crate::bridge_scan_cursor::prepare(
                &storage,
                peer_config.networks.keys().copied(),
                peer_config.recovery_scan_start.as_ref(),
                |filename| {
                    let path = bridge_config_path(config)
                        .map_err(|e| e.to_string())?
                        .with_file_name(filename);
                    std::fs::read(&path)
                        .map_err(|e| format!("Cannot read HASHI scan evidence at {path:?}: {e}"))
                },
                |backup| {
                    let info = client.info();
                    let hash = client
                        .hash(backup.source_number)
                        .map_err(|e| e.to_string())?;
                    backup.verify_history(info.genesis_hash, info.finalized_number, hash)
                },
                |reconstruction| {
                    let info = client.info();
                    let hash = client
                        .hash(reconstruction.audit_anchor_number)
                        .map_err(|e| e.to_string())?;
                    reconstruction.verify_history(info.genesis_hash, info.finalized_number, hash)?;
                    for at in [reconstruction.audit_anchor_hash, info.best_hash] {
                        let runtime_code_hash = client
                            .storage_hash(
                                at,
                                &sp_core::storage::StorageKey(
                                    sp_core::storage::well_known_keys::CODE.to_vec(),
                                ),
                            )
                            .map_err(|e| format!("Cannot read HASHI reconstruction runtime: {e}"))?;
                        reconstruction.verify_state(runtime_code_hash, |network| {
                            client
                                .storage(
                                    at,
                                    &sp_core::storage::StorageKey(
                                        crate::bridge_scan_cursor::contract_storage_key(network),
                                    ),
                                )
                                .map(|value| value.map(|value| value.0))
                                .map_err(|e| format!("Cannot read HASHI reconstruction contract: {e}"))
                        })?;
                    }
                    log::warn!(
                        target: "eth_bridge",
                        "SORA Nexus scan reconstruction accepted at audit anchor {:?}; Ethereum log completeness and reconciliation rely on the operator-reviewed audit. Bridge halt and acknowledgement gates remain in force.",
                        reconstruction.audit_anchor_hash
                    );
                    Ok(())
                },
            )
            .map_err(ServiceError::Other)?
        } else {
            Default::default()
        };
        if let Some(params) = peer_config.networks.get(&0) {
            hashi_readiness = crate::hashi_peer_readiness::Bootstrap::new(
                &marker,
                params,
                config
                    .rpc
                    .addr
                    .iter()
                    .flatten()
                    .map(|endpoint| endpoint.listen_addr),
            );
        }
        let network_ids = initialize_bridge_offchain_storage(
            &mut storage,
            &marker,
            peer_config,
            local_rpc_listen_addr(config),
            restored_cursors,
        )?;
        log::info!(
            "Ethereum bridge peer initialized for networks: {:?}",
            network_ids
        );
        if recovery.is_some() {
            log::info!(
                target: "eth_bridge",
                "SORA Nexus recovery bridge configuration prepared; workers remain gated by verified recovery completion and the on-chain bridge halt"
            );
        }
    }
    config
        .prometheus_registry()
        .and_then(|registry| {
            crate::eth_bridge_metrics::Metrics::register(
                registry,
                client.clone(),
                backend.clone(),
                std::time::Duration::from_secs(6),
            )
            .map_err(|e| {
                log::error!("Failed to register metrics: {:?}", e);
            })
            .ok()
        })
        .and_then(|metrics| {
            task_manager.spawn_essential_handle().spawn_blocking(
                "eth-bridge-metrics",
                Some("eth-bridge-metrics"),
                metrics.run(),
            );
            Some(())
        });

    config
        .prometheus_registry()
        .and_then(|registry| {
            crate::data_feed_metrics::Metrics::register(
                Arc::new(registry.clone()),
                client.clone(),
                Duration::from_secs(6),
            )
            .map_err(|e| {
                log::error!("Failed to register metrics: {:?}", e);
            })
            .ok()
        })
        .and_then(|metrics| {
            task_manager.spawn_essential_handle().spawn_blocking(
                "data-feed-metrics",
                Some("data-feed-metrics"),
                metrics.run(),
            );
            Some(())
        });

    let select_chain = sc_consensus::LongestChain::new(backend.clone());

    let transaction_pool = Arc::from(
        sc_transaction_pool::Builder::new(
            task_manager.spawn_essential_handle(),
            client.clone(),
            config.role.is_authority().into(),
        )
        .with_options(config.transaction_pool.clone())
        .with_prometheus(config.prometheus_registry())
        .build(),
    );

    let telemetry = telemetry.map(|(worker, telemetry)| {
        if let Some(worker) = worker {
            task_manager
                .spawn_handle()
                .spawn("telemetry", Some("telemetry"), worker.run());
        }
        telemetry
    });

    let grandpa_hard_forks = crate::recovery::hard_forks(&*config.chain_spec);

    let (grandpa_block_import, grandpa_link) =
        sc_finality_grandpa::block_import_with_authority_set_hard_forks(
            client.clone(),
            GRANDPA_JUSTIFICATION_PERIOD,
            &(client.clone() as Arc<_>),
            select_chain.clone(),
            grandpa_hard_forks,
            telemetry.as_ref().map(|x| x.handle()),
        )?;

    let (beefy_block_import, beefy_voter_links, beefy_rpc_links) =
        beefy_gadget::beefy_block_import_and_links(
            grandpa_block_import.clone(),
            backend.clone(),
            client.clone(),
            config.prometheus_registry().cloned(),
        );

    let babe_config = sc_consensus_babe::configuration(&*client)?;
    let slot_duration = babe_config.slot_duration();
    let (babe_block_import, babe_link) = sc_consensus_babe::block_import(
        babe_config,
        beefy_block_import,
        client.clone(),
        Arc::new(move |_, _| async move {
            let timestamp = sp_timestamp::InherentDataProvider::from_system_time();
            let slot =
                sp_consensus_babe::inherents::InherentDataProvider::from_timestamp_and_slot_duration(
                    *timestamp,
                    slot_duration,
                );
            Ok((slot, timestamp))
        }) as BabeCreateInherentDataProviders<Block>,
        select_chain.clone(),
        OffchainTransactionPoolFactory::new(transaction_pool.clone()),
    )?;
    let babe_block_import = crate::recovery::RecoveryBlockImport::new(
        babe_block_import,
        recovery,
        grandpa_link.shared_authority_set().clone(),
        client.clone(),
    )
    .with_evidence(recovery_evidence);

    let (import_queue, babe_worker_handle) =
        sc_consensus_babe::import_queue(sc_consensus_babe::ImportQueueParams {
            link: babe_link.clone(),
            block_import: babe_block_import.clone(),
            justification_import: Some(Box::new(grandpa_block_import)),
            client: client.clone(),
            slot_duration,
            spawner: &task_manager.spawn_essential_handle(),
            registry: config.prometheus_registry(),
            telemetry: telemetry.as_ref().map(|x| x.handle()),
        })?;

    // `import_queue` spawns the essential `babe-worker` request loop and returns the sender side
    // that keeps it alive. Dropping the handle closes the channel, makes the worker exit, and the
    // service shuts down immediately because the worker task is essential.
    task_manager
        .spawn_handle()
        .spawn("babe-worker-keep-alive", None, async move {
            let _babe_worker_handle = babe_worker_handle;
            futures::future::pending::<()>().await;
        });

    let import_setup = (
        babe_block_import.clone(),
        grandpa_link,
        babe_link.clone(),
        beefy_voter_links,
    );
    let shared_voter_state = sc_finality_grandpa::SharedVoterState::empty();
    let rpc_setup = shared_voter_state.clone();

    let rpc_extensions_builder = {
        let client = client.clone();
        let pool = transaction_pool.clone();
        let backend = backend.clone();
        let keystore = keystore_container.keystore();

        move |subscription_executor| -> Result<crate::rpc::RpcExtension, sc_service::Error> {
            let deps = crate::rpc::FullDeps {
                client: client.clone(),
                pool: pool.clone(),
                backend: backend.clone(),
                deny_unsafe: sc_rpc::DenyUnsafe::Yes,
                beefy: crate::rpc::BeefyDeps {
                    beefy_finality_proof_stream: beefy_rpc_links.from_voter_justif_stream.clone(),
                    beefy_best_block_stream: beefy_rpc_links.from_voter_best_beefy_stream.clone(),
                    subscription_executor,
                },
            };

            let mut rpc = crate::rpc::create_full(deps)?;
            if let (Some(identity), Some(storage)) = (&hashi_readiness, backend.offchain_storage())
            {
                let keystore = keystore.clone();
                identity
                    .register(&mut rpc, storage, move |public| {
                        keystore.has_keys(&[(public.to_vec(), eth_bridge::KEY_TYPE)])
                    })
                    .map_err(|error| ServiceError::Other(error.to_string()))?;
            }

            #[cfg(feature = "wip")]
            let rpc = crate::rpc::add_wip_rpc(rpc, client.clone())?;

            #[cfg(feature = "stage")]
            let rpc = crate::rpc::add_stage_rpc(rpc)?;

            Ok(rpc)
        }
    };

    Ok(sc_service::PartialComponents {
        client,
        backend,
        task_manager,
        keystore_container,
        select_chain,
        import_queue,
        transaction_pool,
        other: (rpc_extensions_builder, import_setup, rpc_setup, telemetry),
    })
}

/// Create a new full node of arbitrary runtime and executor.
///
/// This is an advanced feature and not recommended for general use. Generally, `build_full` is
/// a better choice.
#[allow(
    clippy::result_large_err,
    reason = "preserve the upstream SDK service error type at the node integration boundary"
)]
pub fn new_full<FullNetwork>(
    mut config: Configuration,
    disable_beefy: bool,
    telemetry_worker_handle: Option<TelemetryWorkerHandle>,
    recovery_inherent_dir: Option<PathBuf>,
    recovery_evidence_dir: Option<PathBuf>,
    recovery_hashi: Option<(PathBuf, sp_core::H256)>,
    bridge_workers: crate::bridge_bootstrap_policy::BridgeWorkerOptions,
) -> Result<TaskManager, ServiceError>
where
    FullNetwork: NetworkBackend<Block, <Block as BlockT>::Hash> + 'static,
{
    if bridge_workers.priority_scan_sha256.is_some()
        && !(bridge_workers.recovery_bootstrap && config.offchain_worker.enabled)
    {
        return Err(ServiceError::Other(
            "--bridge-priority-scan requires --offchain-worker=always".into(),
        ));
    }
    if recovery_inherent_dir.is_some()
        && framenode_chain_spec::recovery::config(&*config.chain_spec).is_none()
    {
        return Err(ServiceError::Other(
            "--recovery-inherent-dir requires a recovery chain specification".into(),
        ));
    }
    if let Some(directory) = &recovery_inherent_dir {
        if !directory.is_dir() {
            return Err(ServiceError::Other(
                "recovery inherent directory does not exist".into(),
            ));
        }
    }
    let recovery_evidence = recovery_evidence_dir
        .as_deref()
        .map(|directory| crate::recovery_evidence::Recorder::create(directory, &config))
        .transpose()
        .map_err(ServiceError::Other)?;
    // Increase the default value by 2 to make wasm being able to use 128MB, each heap page is 64KiB
    config.executor.default_heap_pages = Some(1024 * 2);

    debug!("using: {:#?}", config);

    let sc_service::PartialComponents {
        client,
        backend,
        mut task_manager,
        import_queue,
        keystore_container,
        select_chain,
        transaction_pool,
        other: (rpc_extensions_builder, import_setup, rpc_setup, mut telemetry),
    } = new_partial(
        &mut config,
        telemetry_worker_handle,
        false,
        recovery_evidence.clone(),
        bridge_workers.recovery_bootstrap,
    )?;
    let priority_scan = if let Some(digest) = bridge_workers.priority_scan_sha256 {
        let info = client.info();
        let code_hash = client
            .storage_hash(
                info.finalized_hash,
                &sp_core::storage::StorageKey(sp_core::storage::well_known_keys::CODE.to_vec()),
            )
            .map_err(|e| ServiceError::Other(format!("Cannot read finalized runtime hash: {e}")))?;
        let contract = client
            .storage(
                info.finalized_hash,
                &sp_core::storage::StorageKey(crate::bridge_scan_cursor::contract_storage_key(0)),
            )
            .map_err(|e| {
                ServiceError::Other(format!("Cannot read finalized bridge contract: {e}"))
            })?;
        let path = bridge_config_path(&config)?.with_file_name("priority-scan.json");
        Some(
            crate::bridge_priority_manifest::load(
                &path,
                digest,
                info.genesis_hash,
                code_hash,
                contract.as_ref().map(|value| value.0.as_slice()),
            )
            .map_err(ServiceError::Other)?,
        )
    } else {
        None
    };
    // Before any offchain worker runs, so a confirmed halt applies from the first block.
    let (guardian_monitor, guardian_observer) = crate::guardian_halt::on_startup(
        client.clone(),
        backend.clone(),
        bridge_workers.resume_after_halt,
        bridge_workers.resume_after_observed_halt,
    );
    task_manager.spawn_handle().spawn(
        "bridge-guardian-observer",
        "offchain-worker",
        guardian_observer,
    );
    crate::recovery_acknowledgement::on_startup(
        &client,
        &backend,
        bridge_workers.resume_after_recovery,
    );
    let hashi_witness_pump = recovery_hashi
        .as_ref()
        .map(|(directory, pin)| {
            crate::recovery_hashi::LocalRequestPump::open(directory, *pin, client.clone(), &config)
        })
        .transpose()
        .map_err(ServiceError::Other)?;
    if framenode_chain_spec::recovery::config(&*config.chain_spec).is_some() && !disable_beefy {
        return Err(ServiceError::Other(
            "BEEFY must remain disabled for production recovery".into(),
        ));
    }
    if framenode_chain_spec::recovery::config(&*config.chain_spec).is_some() {
        crate::recovery_bootnodes::refresh(
            config.chain_spec.boot_nodes(),
            &mut config.network.boot_nodes,
        )
        .map_err(ServiceError::Other)?;
    }
    resolve_libp2p_bootnodes(&mut config);

    let genesis_hash = client
        .block_hash(0)
        .ok()
        .flatten()
        .expect("Genesis block exists; qed");
    let metrics = <FullNetwork as NetworkBackend<Block, <Block as BlockT>::Hash>>::register_notification_metrics(
        config.prometheus_config.as_ref().map(|cfg| &cfg.registry),
    );
    let mut net_config = sc_network::config::FullNetworkConfiguration::<
        Block,
        <Block as BlockT>::Hash,
        FullNetwork,
    >::new(
        &config.network,
        config
            .prometheus_config
            .as_ref()
            .map(|cfg| cfg.registry.clone()),
    );
    let peer_store_handle = net_config.peer_store_handle();

    let grandpa_protocol_name =
        sc_finality_grandpa::protocol_standard_name(&genesis_hash, &config.chain_spec);
    let (grandpa_protocol_config, grandpa_notification_service) =
        sc_finality_grandpa::grandpa_peers_set_config::<Block, FullNetwork>(
            grandpa_protocol_name.clone(),
            metrics.clone(),
            Arc::clone(&peer_store_handle),
        );
    net_config.add_notification_protocol(grandpa_protocol_config);

    let beefy_gossip_proto_name =
        beefy_gadget::gossip_protocol_name(&genesis_hash, config.chain_spec.fork_id());
    let (beefy_on_demand_justifications_handler, beefy_req_resp_cfg) =
        beefy_gadget::communication::request_response::BeefyJustifsRequestHandler::new::<
            _,
            FullNetwork,
        >(
            &genesis_hash,
            config.chain_spec.fork_id(),
            client.clone(),
            config.prometheus_registry().cloned(),
        );
    let (beefy_notification_config, beefy_notification_service) =
        beefy_gadget::communication::beefy_peers_set_config::<Block, FullNetwork>(
            beefy_gossip_proto_name.clone(),
            metrics.clone(),
            Arc::clone(&peer_store_handle),
        );

    let beefy_notification_service = if disable_beefy {
        None
    } else {
        net_config.add_notification_protocol(beefy_notification_config);
        net_config.add_request_response_protocol(beefy_req_resp_cfg);
        Some(beefy_notification_service)
    };

    let grandpa_warp = Arc::new(sc_finality_grandpa::warp_proof::NetworkProvider::new(
        backend.clone(),
        import_setup.1.shared_authority_set().clone(),
        crate::recovery::hard_forks(&*config.chain_spec),
    ));
    let warp_sync = Arc::new(
        crate::recovery::RecoveryWarpProvider::new(
            grandpa_warp,
            client.clone(),
            framenode_chain_spec::recovery::config(&*config.chain_spec).cloned(),
        )
        .with_evidence(recovery_evidence),
    );

    let (network, system_rpc_tx, tx_handler_controller, sync_service, _bitswap_handle) =
        sc_service::build_network(sc_service::BuildNetworkParams {
            config: &config,
            net_config,
            client: client.clone(),
            transaction_pool: transaction_pool.clone(),
            spawn_handle: task_manager.spawn_handle(),
            spawn_essential_handle: task_manager.spawn_essential_handle(),
            import_queue,
            block_announce_validator_builder: None,
            warp_sync_config: Some(WarpSyncConfig::WithProvider(warp_sync)),
            block_relay: None,
            metrics,
            gap_sync_body_policy: None,
        })?;

    if config.offchain_worker.enabled {
        log::warn!("SORA Nexus local OCW quarantine: seven exact network-0 withdrawals blocked; reviewed runtime required; chain state unchanged");
        use crate::guardian_halt::worker_guard::{
            WorkerGuard, WorkerKeystore, WorkerPasses, WorkerPool,
        };
        let guard = WorkerGuard {
            client: client.clone(),
            backend: backend.clone(),
            execution_block: None,
            priority_plan_armed: priority_scan.is_some(),
            guardian_monitor: guardian_monitor.clone(),
        };
        let invocation_guard = guard.clone();
        let worker_keystore = keystore_container.keystore();
        let storage = backend.offchain_storage();
        let passes = WorkerPasses::new(priority_scan);
        let offchain_workers =
            sc_offchain::OffchainWorkers::new(sc_offchain::OffchainWorkerOptions {
                runtime_api_provider: client.clone(),
                is_validator: config.role.is_authority(),
                // Bind each keystore to the exact Wasm invocation's block below.
                keystore: None,
                // Each per-block runtime API gets its own storage extension and
                // pass token; other offchain storage uses the original backend.
                offchain_db: None::<sc_offchain::NoOffchainStorage>,
                transaction_pool: Some(OffchainTransactionPoolFactory::new(WorkerPool {
                    inner: transaction_pool.clone(),
                    guard,
                })),
                network_provider: Arc::new(network.clone()),
                enable_http_requests: true,
                custom_extensions: move |hash| {
                    // Persist queued guardian observations before this invocation
                    // can see a halt and return without touching its signing guard.
                    guardian_monitor.refresh();
                    let mut guard = invocation_guard.clone();
                    guard.execution_block = Some(hash);
                    let mut extensions: Vec<Box<dyn sp_externalities::Extension>> = storage
                        .clone()
                        .map(|db| passes.extension(db, guard.clone()))
                        .into_iter()
                        .collect();
                    extensions.push(crate::bridge_local_quarantine::extension());
                    extensions.push(Box::new(sp_keystore::KeystoreExt(Arc::new(
                        WorkerKeystore {
                            inner: worker_keystore.clone(),
                            guard,
                        },
                    ))));
                    extensions
                },
            })?;
        let worker_client = client.clone();
        let worker_spawner = task_manager.spawn_handle();
        let worker_recovery = framenode_chain_spec::recovery::config(&*config.chain_spec).cloned();
        task_manager.spawn_handle().spawn(
            "offchain-workers-runner",
            "offchain-worker",
            async move {
                if let Some(recovery) = worker_recovery {
                    if let Err(error) =
                        crate::recovery::wait_for_activation(worker_client.clone(), &recovery).await
                    {
                        log::error!("Recovery offchain workers remain stopped: {error}");
                        return;
                    }
                }
                offchain_workers.run(worker_client, worker_spawner).await;
            },
        );
    }

    let is_offchain_indexing_enabled = config.offchain_worker.indexing_enabled;
    let role = config.role.clone();
    let force_authoring = config.force_authoring;
    let name = config.network.node_name.clone();
    let enable_grandpa = !config.disable_grandpa;
    let prometheus_registry = config.prometheus_registry().cloned();

    let (block_import, link_half, babe_link, beefy_links) = import_setup;
    let authoring_recovery = framenode_chain_spec::recovery::config(&*config.chain_spec).cloned();
    let grandpa_recovery = authoring_recovery.clone();
    let grandpa_start_gate = block_import.grandpa_start_gate();

    let _rpc_handlers = sc_service::spawn_tasks(sc_service::SpawnTasksParams {
        network: network.clone(),
        client: client.clone(),
        keystore: keystore_container.keystore(),
        task_manager: &mut task_manager,
        transaction_pool: transaction_pool.clone(),
        rpc_builder: Box::new(rpc_extensions_builder),
        backend: backend.clone(),
        system_rpc_tx,
        config,
        tx_handler_controller,
        sync_service: sync_service.clone(),
        telemetry: telemetry.as_mut(),
        tracing_execute_block: None,
    })?;

    if role.is_authority() {
        let mut proposer = sc_basic_authorship::ProposerFactory::new(
            task_manager.spawn_handle(),
            client.clone(),
            transaction_pool.clone(),
            prometheus_registry.as_ref(),
            telemetry.as_ref().map(|x| x.handle()),
        );
        // Increase default block size to be able to run runtime upgrade with larger runtime wasm
        proposer.set_default_block_size_limit(sc_basic_authorship::DEFAULT_BLOCK_SIZE_LIMIT * 4);

        let backoff_authoring_blocks =
            Some(sc_consensus_slots::BackoffAuthoringOnFinalizedHeadLagging::default());
        let slot_duration = babe_link.config().slot_duration();
        let recovery_client = client.clone();

        let babe_config = sc_consensus_babe::BabeParams {
            keystore: keystore_container.keystore(),
            client: client.clone(),
            select_chain,
            env: proposer,
            block_import,
            sync_oracle: sync_service.clone(),
            justification_sync_link: sync_service.clone(),
            force_authoring,
            babe_link,
            block_proposal_slot_portion: sc_consensus_babe::SlotProportion::new(2f32 / 3f32),
            max_block_proposal_slot_portion: None,
            backoff_authoring_blocks,
            create_inherent_data_providers: move |parent, ()| {
                let recovery_client = recovery_client.clone();
                let directory = recovery_inherent_dir.clone();
                let recovery = authoring_recovery.clone();
                // let client_clone = client_clone.clone();
                // let overseer_handle = overseer_handle.clone();
                async move {
                    let time = sp_timestamp::InherentDataProvider::from_system_time();

                    let slot =
                        sp_consensus_babe::inherents::InherentDataProvider::from_timestamp_and_slot_duration(
                            *time,
                            slot_duration //slot_duration.slot_duration(),
                        );

                    let recovery = crate::recovery::RecoveryInherentProvider::for_parent(
                        &recovery_client,
                        parent,
                        recovery.as_ref(),
                        directory.as_deref(),
                    )?;
                    Ok((slot, time, recovery))
                }
            },
            telemetry: telemetry.as_ref().map(|x| x.handle()),
        };

        let babe = sc_consensus_babe::start_babe(babe_config)?;

        task_manager.spawn_essential_handle().spawn_blocking(
            "babe-proposer",
            Some("babe-proposer"),
            babe,
        );
    }

    // if the node isn't actively participating in consensus then it doesn't
    // need a keystore, regardless of which protocol we use below.
    let keystore = if role.is_authority() {
        Some(keystore_container.keystore())
    } else {
        None
    };

    if !disable_beefy {
        let justifications_protocol_name = beefy_on_demand_justifications_handler.protocol_name();
        let network_params = beefy_gadget::BeefyNetworkParams {
            network: Arc::new(network.clone()),
            sync: sync_service.clone(),
            notification_service: beefy_notification_service
                .expect("BEEFY notification service should exist when BEEFY is enabled"),
            gossip_protocol_name: beefy_gossip_proto_name,
            justifications_protocol_name,
            _phantom: core::marker::PhantomData::<Block>,
        };
        let payload_provider = sp_beefy::mmr::MmrRootProvider::new(client.clone());
        let beefy_params = beefy_gadget::BeefyParams {
            client: client.clone(),
            backend: backend.clone(),
            payload_provider,
            runtime: client.clone(),
            is_authority: role.is_authority(),
            key_store: keystore.clone(),
            network_params,
            min_block_delta: 8,
            prometheus_registry: prometheus_registry.clone(),
            links: beefy_links,
            on_demand_justifications_handler: beefy_on_demand_justifications_handler,
        };

        let gadget = beefy_gadget::start_beefy_gadget::<_, _, _, _, _, _, _, _>(beefy_params);

        task_manager
            .spawn_essential_handle() // FIXME: use `spawn_handle` in non-test case
            .spawn_blocking("beefy-gadget", Some("beefy-gadget"), gadget);

        if is_offchain_indexing_enabled {
            task_manager.spawn_handle().spawn_blocking(
                "mmr-gadget",
                None,
                mmr_gadget::MmrGadget::start(
                    client.clone(),
                    backend.clone(),
                    sp_mmr_primitives::INDEXING_PREFIX.to_vec(),
                ),
            );
        }
    }

    let grandpa_config = sc_finality_grandpa::Config {
        // FIXME #1578 make this available through chainspec
        protocol_name: grandpa_protocol_name,
        gossip_duration: Duration::from_millis(333),
        justification_generation_period: GRANDPA_JUSTIFICATION_PERIOD,
        name: Some(name),
        observer_enabled: false,
        keystore,
        local_role: role,
        telemetry: telemetry.as_ref().map(|x| x.handle()),
    };

    if enable_grandpa {
        let shared_voter_state = rpc_setup;

        // start the full GRANDPA voter
        // NOTE: non-authorities could run the GRANDPA observer protocol, but at
        // this point the full voter should provide better guarantees of block
        // and vote data availability than the observer. The observer has not
        // been tested extensively yet and having most nodes in a network run it
        // could lead to finality stalls.
        let grandpa_authorities = link_half.shared_authority_set().clone();
        let grandpa_config = sc_finality_grandpa::GrandpaParams {
            config: grandpa_config,
            link: link_half,
            network: network.clone(),
            sync: sync_service.clone(),
            notification_service: grandpa_notification_service,
            voting_rule: sc_finality_grandpa::VotingRulesBuilder::default().build(),
            prometheus_registry,
            shared_voter_state,
            telemetry: telemetry.as_ref().map(|x| x.handle()),
            offchain_tx_pool_factory: OffchainTransactionPoolFactory::new(transaction_pool),
        };

        // the GRANDPA voter task is considered infallible, i.e.
        // if it fails we take down the service with it.
        if let Some(recovery) = grandpa_recovery {
            task_manager.spawn_essential_handle().spawn_blocking(
                "sc_finality_grandpa-voter",
                Some("sc_finality_grandpa-voter"),
                async move {
                    if let Err(error) = crate::recovery::wait_for_grandpa_start(
                        client,
                        &recovery,
                        grandpa_authorities,
                        grandpa_start_gate,
                    )
                    .await
                    {
                        log::error!("Recovery GRANDPA voter remains stopped: {error}");
                        return;
                    }
                    // Construction itself must follow the verified import barrier.
                    match sc_finality_grandpa::run_grandpa_voter(grandpa_config) {
                        Ok(voter) => voter.await,
                        Err(error) => {
                            log::error!("Recovery GRANDPA voter failed to start: {error}")
                        }
                    }
                },
            );
        } else {
            task_manager.spawn_essential_handle().spawn_blocking(
                "sc_finality_grandpa-voter",
                Some("sc_finality_grandpa-voter"),
                sc_finality_grandpa::run_grandpa_voter(grandpa_config)?,
            );
        }
    }

    if let Some(pump) = hashi_witness_pump {
        task_manager.spawn_handle().spawn_blocking(
            "recovery-hashi-witness",
            Some("recovery"),
            pump.run(),
        );
    }

    Ok(task_manager)
}

#[cfg(test)]
mod tests {
    use super::{
        bridge_rpc_url, initialize_bridge_offchain_storage, load_bridge_peer_config,
        remove_legacy_bridge_secret, resolve_local_bridge_bootstrap, BridgePeerConfig,
        STORAGE_BOOTSTRAP_READY_KEY, STORAGE_ETH_NODE_PARAMS, STORAGE_NETWORK_IDS_KEY,
        STORAGE_PEER_MARKER_KEY, STORAGE_PEER_SECRET_KEY, STORAGE_PREFIX, STORAGE_SUB_NODE_URL_KEY,
    };
    use codec::{Decode, Encode};
    use sp_core::offchain::{storage::InMemOffchainStorage, OffchainStorage};
    use sp_core::Pair;
    use std::cell::Cell;
    use std::fs;
    use std::net::SocketAddr;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn sample_bridge_public_key() -> Vec<u8> {
        sp_core::ecdsa::Pair::from_seed_slice(&[7u8; 32])
            .expect("seed should be valid")
            .public()
            .0
            .to_vec()
    }

    fn sample_bridge_peer_config() -> BridgePeerConfig {
        serde_json::from_value(serde_json::json!({
            "networks": {
                "0": { "url": "http://127.0.0.1:8545", "credentials": null },
                "42": { "url": "http://127.0.0.1:8546", "credentials": null }
            }
        }))
        .expect("bridge config fixture should decode")
    }

    fn reconstructed_fixture_cursors(
        storage: &impl OffchainStorage,
        accepted_anchor: bool,
    ) -> Result<std::collections::BTreeMap<framenode_runtime::NetworkId, u64>, String> {
        use sp_core::{H160, H256};
        let audit = br#"{"origin":"operator-reviewed reconstruction"}"#;
        let document = serde_json::to_vec(&serde_json::json!({
            "format": "hashi-scan-reconstruction-v1",
            "genesisHash": H256::repeat_byte(1),
            "auditAnchorNumber": 20,
            "auditAnchorHash": H256::repeat_byte(2),
            "runtimeCodeHash": H256::repeat_byte(3),
            "scanner": "eth-bridge-main-contract-deposits-v1",
            "depositTopic": framenode_runtime::eth_bridge::DEPOSIT_TOPIC,
            "configuredNetworkContracts": {"0": H160::repeat_byte(4), "42": H160::repeat_byte(4)},
            "nextHeights": {"0": 5, "42": 17},
            "auditManifestSha256": H256::from(sp_io::hashing::sha2_256(audit))
        }))
        .unwrap();
        crate::bridge_scan_cursor::prepare(
            storage,
            [0, 42].into_iter(),
            Some(&crate::bridge_scan_cursor::ScanStart::Reconstructed {
                sha256: sp_io::hashing::sha2_256(&document).into(),
            }),
            |name| match name {
                "eth-scan-reconstruction.json" => Ok(document.clone()),
                "eth-scan-reconstruction-audit.json" => Ok(audit.to_vec()),
                _ => unreachable!(),
            },
            |_| unreachable!(),
            |evidence| {
                evidence.verify_history(
                    H256::repeat_byte(1),
                    30,
                    accepted_anchor.then_some(H256::repeat_byte(2)),
                )?;
                evidence.verify_state(Some(H256::repeat_byte(3)), |_| {
                    Ok(Some(H160::repeat_byte(4).encode()))
                })
            },
        )
    }

    #[test]
    fn legacy_bridge_secret_is_removed_without_removing_public_bootstrap_marker() {
        use super::{STORAGE_PEER_MARKER_KEY, STORAGE_PEER_SECRET_KEY, STORAGE_PREFIX};
        let mut storage = InMemOffchainStorage::default();
        let marker = sample_bridge_public_key();
        // Public dummy fixture, never an operator key.
        storage.set(STORAGE_PREFIX, STORAGE_PEER_SECRET_KEY, &[7; 32]);
        storage.set(STORAGE_PREFIX, STORAGE_PEER_MARKER_KEY, &marker);
        remove_legacy_bridge_secret(&mut storage);
        remove_legacy_bridge_secret(&mut storage);
        assert!(storage
            .get(STORAGE_PREFIX, STORAGE_PEER_SECRET_KEY)
            .is_none());
        assert_eq!(
            storage.get(STORAGE_PREFIX, STORAGE_PEER_MARKER_KEY),
            Some(marker)
        );
    }

    fn unique_temp_path(name: &str) -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system time should be after unix epoch")
            .as_nanos();
        std::env::temp_dir().join(format!("sora2-network-{}-{}", name, nonce))
    }

    #[test]
    #[expect(
        clippy::result_large_err,
        reason = "test callbacks must retain the upstream SDK ServiceError required by the production bootstrap API"
    )]
    fn local_bridge_bootstrap_requires_config_for_local_keypair() {
        let missing_path = unique_temp_path("missing-eth-json");
        let result = resolve_local_bridge_bootstrap(
            vec![sample_bridge_public_key()],
            |_| Ok(true),
            || load_bridge_peer_config(&missing_path),
        );

        assert!(result.is_err());
    }

    #[test]
    #[expect(
        clippy::result_large_err,
        reason = "test callbacks must retain the upstream SDK ServiceError required by the production bootstrap API"
    )]
    fn local_bridge_bootstrap_rejects_invalid_config() {
        let invalid_path = unique_temp_path("invalid-eth-json");
        fs::write(&invalid_path, "{not-json").expect("invalid config fixture should be written");

        let result = resolve_local_bridge_bootstrap(
            vec![sample_bridge_public_key()],
            |_| Ok(true),
            || load_bridge_peer_config(&invalid_path),
        );

        let _ = fs::remove_file(&invalid_path);
        assert!(result.is_err());
    }

    #[test]
    #[expect(
        clippy::result_large_err,
        reason = "test callbacks retain the production bootstrap API's ServiceError"
    )]
    fn local_bridge_bootstrap_rejects_empty_network_configuration() {
        let mut config = sample_bridge_peer_config();
        config.networks.clear();
        let result = resolve_local_bridge_bootstrap(
            vec![sample_bridge_public_key()],
            |_| Ok(true),
            || Ok(config),
        );
        assert!(result.is_err());
    }

    #[test]
    #[expect(
        clippy::result_large_err,
        reason = "test callbacks retain the production bootstrap API's ServiceError"
    )]
    fn recovery_bridge_bootstrap_prepares_networks_without_clearing_halt() {
        let mut externalities = sp_io::TestExternalities::default();
        externalities.execute_with(|| {
            let halt_key = common::recovery::BRIDGE_HALT_STORAGE_KEY;
            sp_io::storage::set(halt_key, &[1]);
            let guardian_halt = common::bridge_halt::GuardianHalt {
                number: 3,
                block: 20,
            };
            sp_io::storage::set(
                common::bridge_halt::GUARDIAN_HALT_STORAGE_KEY,
                &guardian_halt.encode(),
            );
            assert!(crate::bridge_bootstrap_policy::enabled(
                true, false, true, true
            ));
            let (marker, config) = resolve_local_bridge_bootstrap(
                vec![sample_bridge_public_key()],
                |_| Ok(true),
                || Ok(sample_bridge_peer_config()),
            )
            .expect("explicit recovery bootstrap should accept valid configuration")
            .expect("local peer should be found");
            let expected_networks = config.networks.clone();
            let mut storage = InMemOffchainStorage::default();
            storage.set(
                STORAGE_PREFIX,
                &framenode_runtime::eth_bridge::eth_scan_cursor_key(0),
                &3u64.encode(),
            );
            let cursors = reconstructed_fixture_cursors(&storage, true).unwrap();
            let networks = initialize_bridge_offchain_storage(
                &mut storage,
                &marker,
                config,
                Some(SocketAddr::from(([0, 0, 0, 0], 9944))),
                cursors,
            )
            .expect("local bridge initialization should succeed while halted");

            assert_eq!(networks, [0, 42].into_iter().collect());
            for (network, height) in [(0u32, 3u64), (42, 17)] {
                assert_eq!(
                    storage.get(
                        STORAGE_PREFIX,
                        &framenode_runtime::eth_bridge::eth_scan_cursor_key(network)
                    ),
                    Some(height.encode())
                );
            }
            assert_eq!(
                storage.get(STORAGE_PREFIX, STORAGE_NETWORK_IDS_KEY),
                Some(networks.encode())
            );
            assert_eq!(
                storage.get(STORAGE_PREFIX, STORAGE_PEER_MARKER_KEY),
                Some(marker.encode())
            );
            for (network, params) in expected_networks {
                let key = format!("{}-{:?}", STORAGE_ETH_NODE_PARAMS, network);
                assert_eq!(
                    storage.get(STORAGE_PREFIX, key.as_bytes()),
                    Some(params.encode())
                );
            }
            let encoded_url = storage
                .get(STORAGE_PREFIX, STORAGE_SUB_NODE_URL_KEY)
                .expect("local RPC URL must be stored before workers start");
            assert_eq!(
                String::decode(&mut encoded_url.as_slice()).expect("SCALE RPC URL"),
                "http://127.0.0.1:9944"
            );
            assert_eq!(
                storage.get(STORAGE_PREFIX, STORAGE_BOOTSTRAP_READY_KEY),
                Some(1u64.encode())
            );
            assert!(storage
                .get(STORAGE_PREFIX, STORAGE_PEER_SECRET_KEY)
                .is_none());
            assert_eq!(sp_io::storage::get(halt_key).as_deref(), Some(&[1u8][..]));
            assert_eq!(
                common::bridge_halt::latest_guardian_halt(),
                Ok(Some(guardian_halt))
            );
            assert!(!common::bridge_halt::workers_may_run(
                &common::bridge_halt::latest_guardian_halt(),
                None,
            ));
        });
    }

    #[test]
    fn rejected_reconstruction_does_not_publish_bootstrap_or_partial_cursors() {
        let mut storage = InMemOffchainStorage::default();
        let result = reconstructed_fixture_cursors(&storage, false).and_then(|cursors| {
            initialize_bridge_offchain_storage(
                &mut storage,
                &sample_bridge_public_key(),
                sample_bridge_peer_config(),
                Some(SocketAddr::from(([127, 0, 0, 1], 9944))),
                cursors,
            )
            .map_err(|error| error.to_string())
        });
        assert!(result.is_err());
        for key in [
            STORAGE_PEER_MARKER_KEY,
            STORAGE_BOOTSTRAP_READY_KEY,
            STORAGE_NETWORK_IDS_KEY,
        ] {
            assert_eq!(storage.get(STORAGE_PREFIX, key), None);
        }
        for network in [0, 42] {
            assert_eq!(
                storage.get(
                    STORAGE_PREFIX,
                    &framenode_runtime::eth_bridge::eth_scan_cursor_key(network)
                ),
                None
            );
        }
    }

    #[test]
    fn bridge_bootstrap_rpc_failure_does_not_publish_partial_configuration() {
        let mut storage = InMemOffchainStorage::default();
        let result = initialize_bridge_offchain_storage(
            &mut storage,
            &sample_bridge_public_key(),
            sample_bridge_peer_config(),
            None,
            [(0, 5)].into_iter().collect(),
        );
        assert!(result.is_err());
        for key in [
            STORAGE_PEER_MARKER_KEY,
            STORAGE_NETWORK_IDS_KEY,
            STORAGE_SUB_NODE_URL_KEY,
            STORAGE_BOOTSTRAP_READY_KEY,
        ] {
            assert!(storage.get(STORAGE_PREFIX, key).is_none());
        }
        for network in [0, 42] {
            let key = format!("{}-{:?}", STORAGE_ETH_NODE_PARAMS, network);
            assert!(storage.get(STORAGE_PREFIX, key.as_bytes()).is_none());
        }
    }

    #[test]
    #[expect(
        clippy::result_large_err,
        reason = "test callbacks must retain the upstream SDK ServiceError required by the production bootstrap API"
    )]
    fn local_bridge_bootstrap_skips_public_only_keys() {
        let loader_called = Cell::new(false);
        let result = resolve_local_bridge_bootstrap(
            vec![sample_bridge_public_key()],
            |_| Ok(false),
            || {
                loader_called.set(true);
                unreachable!("bridge config should not be loaded without a local keypair")
            },
        )
        .expect("public-only bridge keys should be ignored");

        assert!(result.is_none());
        assert!(!loader_called.get());
    }

    #[test]
    fn bridge_rpc_url_requires_enabled_rpc() {
        let result = bridge_rpc_url(None);
        assert!(result.is_err());
    }

    #[test]
    fn bridge_rpc_url_uses_listen_addr() {
        let url = bridge_rpc_url(Some(SocketAddr::from(([127, 0, 0, 1], 9944))))
            .expect("rpc endpoint should resolve");
        assert_eq!(url, "http://127.0.0.1:9944");
    }

    #[test]
    fn bridge_rpc_url_normalizes_unspecified_listen_addr() {
        let url = bridge_rpc_url(Some(SocketAddr::from(([0, 0, 0, 0], 9944))))
            .expect("rpc endpoint should resolve");
        assert_eq!(url, "http://127.0.0.1:9944");
    }
}
