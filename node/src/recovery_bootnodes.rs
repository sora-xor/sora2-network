//! Update the discontinued v7.1 public seeds only after recovery admission.
//! Preserve the pinned file on disk and any additional CLI peers.
use sc_network::config::MultiaddrWithPeerId;

const OLD: [&str; 2] = [
    "/dns/v1.sora2.soramitsu.co.jp/tcp/30333/p2p/12D3KooWLHZRLHeVPdrXuNNdzpKuPqo6Sm6f9rjVtp5XsEvhXvyG",
    "/dns/v2.sora2.soramitsu.co.jp/tcp/30333/p2p/12D3KooWGiemoYceJ1y5nQR1YNxysjbCH8MbW5ps1uApLfN36VQa",
];
const CURRENT: &str = include_str!("../chain_spec/recovery-bootnodes.txt");

pub(crate) fn refresh(
    spec: &[MultiaddrWithPeerId],
    network: &mut Vec<MultiaddrWithPeerId>,
) -> Result<(), String> {
    // sc-cli prepends the specification to --bootnodes. Never add peers to
    // stripped specifications, even if the operator passed both old IDs.
    if spec.len() != OLD.len()
        || !spec
            .iter()
            .zip(OLD)
            .all(|(peer, old)| peer.to_string() == old)
        || !network.starts_with(spec)
    {
        return Ok(());
    }
    let seeds = CURRENT
        .lines()
        .map(str::parse::<MultiaddrWithPeerId>)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("invalid SORA v2 recovery bootnode: {e}"))?;
    network.drain(..spec.len());
    for seed in seeds {
        if !network.contains(&seed) {
            network.push(seed);
        }
    }
    log::info!("Updated legacy SORA v2 recovery bootnodes in memory");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_refresh_original_recovery_defaults() {
        let old = OLD.map(|s| s.parse::<MultiaddrWithPeerId>().unwrap());
        let current: Vec<MultiaddrWithPeerId> =
            CURRENT.lines().map(|s| s.parse().unwrap()).collect();
        assert_eq!(current.len(), 2);
        assert_ne!(current[0].peer_id, current[1].peer_id);
        let mut network = old.to_vec();
        refresh(&old, &mut network).unwrap();
        assert_eq!(network, current);
        let mut extra = current[0].clone();
        extra.multiaddr = "/ip4/127.0.0.1/tcp/30399".parse().unwrap();
        let mut args = old.to_vec();
        args.extend([extra.clone(), current[0].clone()]);
        refresh(&old, &mut args).unwrap();
        assert_eq!(args, [extra, current[0].clone(), current[1].clone()]);
        for spec in [&old[..0], &old[..1], &current[..]] {
            let mut custom = [spec, &old].concat();
            let before = custom.clone();
            refresh(spec, &mut custom).unwrap();
            assert_eq!(custom, before);
        }
    }
}
