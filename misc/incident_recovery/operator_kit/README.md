# SORA v2 4.8.20 operator kit

This Linux AMD64 kit changes peer discovery on the existing recovery network.
It includes the node, chain specification, recovery work bundle and launcher.
It does not enact a runtime upgrade. Hashi signers must follow the coordinated
4.8.19 upgrade schedule. Installing the new signer software early can pause
Ethereum withdrawals. Never use a signer or validator as a public bootnode.

## Verify before use

Authenticate the release checksum file with the SORA release key and check the
downloaded kit against it. Extract to a new directory, enter it, then run
`sha256sum -c --quiet SHA256SUMS`. Keep your old kit and service configuration.
Do not edit the pinned JSON. Keep the chain directory
`chains/sora-nexus-recovery-28191817` and existing keys unchanged.

## Existing full nodes

If your service already runs framenode with the v7.1 recovery spec, stop that
service, install the verified node, preserve all arguments and restart.
4.8.20 replaces the original v7.1 bootnode pair in memory. An empty or
custom list is left alone. Explicit CLI peers remain in effect. Remove any
retired addresses you supplied separately. Check that the node has peers and
its finalized height advances after catch-up.

For services that use the operator kit, point the service at this kit's
`sora-recovery` and keep the existing base path and node options. Do not
unpack another snapshot over an existing database. The launcher is for
archive RocksDB nodes. Preserve a custom pruning mode by continuing to use
your existing direct framenode command.

## New full node

Use a writable, empty base directory. The launcher defaults to validator mode,
so include `--full-node` for public nodes. Full sync starts at genesis and
requires substantial time and archive storage.

```sh
mkdir -p /srv/sora
./sora-recovery run --full-node --base-path /srv/sora --sync full --offchain-worker never
```

With Docker, build the image locally from the verified kit. The base directory
must be writable by UID 10000. The image keeps RPC local to the container.

```sh
docker build --platform linux/amd64 -t sora-v2-operator:4.8.20 .
docker run --init --stop-timeout 120 -v /srv/sora:/chain -p 30333:30333 \
  sora-v2-operator:4.8.20 run --full-node --sync full --offchain-worker never
```

## Existing validators

Stop every other instance using these validator keys. Keep your keystore,
network key, base path and any custom key arguments. Check the service command
first with `./sora-recovery run --base-path /srv/sora --print`. Remove
`--print` to start. Confirm your original peer ID and advancing finality.
The feeder exits once recovery is complete. If the feeder reports STOPPED,
keep the node running and investigate the reported error.

The optional `unpack` command accepts only the original v7.1 snapshot
`sora-nexus-recovery-28191817-db.tar.zst` in an empty destination. It is
unnecessary for a routine restart. The snapshot is distributed separately.

## Standalone chain specification

Direct 4.8.19 full-node users can keep their binary and use the updated
`sora-nexus-recovery-28191817.json` as their `--chain` file. The old kit
checks its own file hash, so do not swap the file inside that kit.
`--chain main` cannot start the recovery network.

The two public full nodes listen on TCP port 30333. Allow outbound connections
to both. These peer addresses are also usable with `--bootnodes`, which adds
to a node's built-in list. A service using `--reserved-only` needs its own
approved reserved peers.

```
/ip4/141.94.30.127/tcp/30333/p2p/12D3KooWQF1YWrmrv26NbhUc98JG3A9cXjyzF45XXf3BUkPF5nDp
/ip4/198.244.229.169/tcp/30333/p2p/12D3KooWER5FWm4hQ7B1reftHLVG1qvbt2QCiybBy2tVMUU5dZfm
```

## Release engineers

The kit already includes the production binary. The public source contains a
placeholder for the production recovery policy. The optional `build` command
requires the approved file through `SORA_RECOVERY_POLICY`, the pinned source
commit and the release toolchain. A different executable digest fails closed.
Do not include the production overlay in the kit.
