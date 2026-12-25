// SPDX-License-Identifier: BSD-4-Clause

use codec::{Decode, Encode};
use framenode_runtime::eth_bridge::{
    NodeParams, STORAGE_BOOTSTRAP_READY_KEY, STORAGE_ETH_NODE_PARAMS, STORAGE_PEER_MARKER_KEY,
    STORAGE_SUB_NODE_URL_KEY,
};
use jsonrpsee::{core::RegisterMethodError, types::ErrorObjectOwned};
use sp_core::offchain::{OffchainStorage, STORAGE_PREFIX};
use sp_io::hashing::sha2_256;
use std::net::SocketAddr;

/// Facts from the bootstrap that selected this process's local key and network-zero configuration.
#[derive(Clone)]
pub(crate) struct Bootstrap {
    marker: [u8; 33],
    listener: SocketAddr,
    params_hash: [u8; 32],
    url_hash: sp_core::H256,
}

impl Bootstrap {
    pub(crate) fn new(
        marker: &[u8],
        params: &NodeParams,
        mut listeners: impl Iterator<Item = SocketAddr>,
    ) -> Option<Self> {
        let listener = listeners.next()?;
        // Every RPC listener shares this module. Publish only on loopback-only nodes.
        if listener.ip() != std::net::Ipv4Addr::LOCALHOST
            || listener.port() == 0
            || listeners.any(|addr| !addr.ip().is_loopback())
        {
            return None;
        }
        let marker = marker.try_into().ok()?;
        secp256k1::PublicKey::parse_compressed(&marker).ok()?;
        let encoded = params.encode();
        // NodeParams starts with a SCALE string URL. Its separately encoded optional
        // credentials are included only in the private comparison with persistent storage.
        let url = String::decode(&mut encoded.as_slice()).ok()?;
        if url.is_empty() {
            return None;
        }
        Some(Self {
            marker,
            listener,
            url_hash: sha2_256(url.as_bytes()).into(),
            params_hash: sha2_256(&encoded),
        })
    }

    fn observe(&self, storage: &impl OffchainStorage, has_key: bool) -> Option<serde_json::Value> {
        let read = |key: &[u8]| storage.get(STORAGE_PREFIX, key);
        if !has_key
            || read(STORAGE_BOOTSTRAP_READY_KEY)? != 1u64.encode()
            || read(STORAGE_PEER_MARKER_KEY)? != self.marker.as_slice().encode()
            || read(STORAGE_SUB_NODE_URL_KEY)? != format!("http://{}", self.listener).encode()
            || sha2_256(&read(format!("{STORAGE_ETH_NODE_PARAMS}-0").as_bytes())?)
                != self.params_hash
        {
            return None;
        }
        Some(serde_json::json!({
            "format": 1,
            "signerPublicKey": format!("0x{}", sp_core::hexdisplay::HexDisplay::from(&self.marker.as_slice())),
            "observedSoraRpcPort": self.listener.port(),
            "soraRpcSource": "persistent",
            "ethereumUrlSha256": format!("{:x}", self.url_hash),
            "ethereumRouteMatchesBootstrap": true,
        }))
    }

    pub(crate) fn register(
        &self,
        module: &mut crate::rpc::RpcExtension,
        storage: impl OffchainStorage + 'static,
        has_key: impl Fn(&[u8; 33]) -> bool + Send + Sync + 'static,
    ) -> Result<(), RegisterMethodError> {
        let identity = self.clone();
        module.register_method("hashi_peerReadiness", move |params, _, _| {
            if params.as_str().is_some() && params.parse::<[(); 0]>().is_err() {
                return Err(ErrorObjectOwned::owned(
                    -32602,
                    "Expected no parameters",
                    None::<()>,
                ));
            }
            identity
                .observe(&storage, has_key(&identity.marker))
                .ok_or_else(|| {
                    ErrorObjectOwned::owned(
                        -32001,
                        "Hashi peer readiness could not be verified",
                        None::<()>,
                    )
                })
        })?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sp_core::{offchain::storage::InMemOffchainStorage, Pair};

    fn marker() -> [u8; 33] {
        sp_core::ecdsa::Pair::from_seed(&[7; 32]).public().0
    }

    fn params(auth: &str) -> NodeParams {
        serde_json::from_value(serde_json::json!({
            "url": "https://eth.invalid/test-route", "credentials": auth
        }))
        .unwrap()
    }

    fn endpoint(addr: &str) -> SocketAddr {
        addr.parse().unwrap()
    }

    fn setup() -> (Bootstrap, InMemOffchainStorage) {
        let mut db = InMemOffchainStorage::default();
        let params = params("synthetic-test-credential");
        let identity =
            Bootstrap::new(&marker(), &params, [endpoint("127.0.0.1:9944")].into_iter()).unwrap();
        db.set(STORAGE_PREFIX, STORAGE_BOOTSTRAP_READY_KEY, &1u64.encode());
        db.set(
            STORAGE_PREFIX,
            STORAGE_PEER_MARKER_KEY,
            &marker().as_slice().encode(),
        );
        db.set(
            STORAGE_PREFIX,
            STORAGE_SUB_NODE_URL_KEY,
            &"http://127.0.0.1:9944".encode(),
        );
        db.set(
            STORAGE_PREFIX,
            format!("{STORAGE_ETH_NODE_PARAMS}-0").as_bytes(),
            &params.encode(),
        );
        (identity, db)
    }

    #[test]
    fn private_readiness_rejects_external_or_ambiguous_listeners() {
        for addresses in [
            vec![],
            vec!["0.0.0.0:9944"],
            vec!["[::1]:9944"],
            vec!["127.0.0.1:0"],
            vec!["127.0.0.1:9944", "[::]:9945"],
        ] {
            assert!(
                Bootstrap::new(&marker(), &params("x"), addresses.into_iter().map(endpoint))
                    .is_none()
            );
        }
        assert!(Bootstrap::new(
            &[0; 33],
            &params("x"),
            [endpoint("127.0.0.1:9944")].into_iter()
        )
        .is_none());
    }

    #[test]
    fn only_public_observations_leave_the_process() {
        let (identity, db) = setup();
        let public = identity.observe(&db, true).unwrap();
        assert_eq!(public.as_object().unwrap().len(), 6);
        assert_eq!(public["format"], 1);
        assert_eq!(public["observedSoraRpcPort"], 9944);
        assert_eq!(public["soraRpcSource"], "persistent");
        assert_eq!(public["ethereumRouteMatchesBootstrap"], true);
        assert_eq!(
            public["signerPublicKey"],
            format!(
                "0x{}",
                sp_core::hexdisplay::HexDisplay::from(&marker().as_slice())
            )
        );
        assert_eq!(public["signerPublicKey"].as_str().unwrap().len(), 68);
        assert_eq!(
            public["ethereumUrlSha256"],
            format!(
                "{:x}",
                sp_core::H256(sha2_256(b"https://eth.invalid/test-route"))
            )
        );
        assert!(!public.to_string().contains("test-route"));
        assert!(!public.to_string().contains("synthetic-test-credential"));
        assert!(identity.observe(&db, false).is_none());
    }

    #[test]
    fn stale_bootstrap_credential_route_or_marker_refuses_readiness() {
        let route = format!("{STORAGE_ETH_NODE_PARAMS}-0");
        for (key, changed) in [
            (
                route.as_bytes(),
                params("different-test-credential").encode(),
            ),
            (STORAGE_SUB_NODE_URL_KEY, "http://127.0.0.1:9954".encode()),
            (STORAGE_PEER_MARKER_KEY, vec![3u8; 33].encode()),
            (STORAGE_BOOTSTRAP_READY_KEY, 0u64.encode()),
        ] {
            let (identity, mut db) = setup();
            db.set(STORAGE_PREFIX, key, &changed);
            assert!(identity.observe(&db, true).is_none());
            db.remove(STORAGE_PREFIX, key);
            assert!(identity.observe(&db, true).is_none());
        }
    }

    #[tokio::test]
    async fn safe_rpc_has_no_arguments_and_never_reads_a_requested_storage_key() {
        let (identity, db) = setup();
        let mut rpc = crate::rpc::RpcExtension::new(());
        rpc.extensions_mut().insert(sc_rpc::DenyUnsafe::Yes);
        identity
            .register(&mut rpc, db, |key| *key == marker())
            .unwrap();
        let result = rpc
            .call::<_, serde_json::Value>("hashi_peerReadiness", jsonrpsee::rpc_params![])
            .await
            .unwrap();
        assert_eq!(result["observedSoraRpcPort"], 9944);
        let invalid = rpc
            .call::<_, serde_json::Value>("hashi_peerReadiness", jsonrpsee::rpc_params!["other"])
            .await
            .unwrap_err();
        assert!(invalid.to_string().contains("Expected no parameters"));
        assert!(!invalid.to_string().contains("other"));
    }
}
