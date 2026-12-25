// Dependency versions used for the offline rehearsal: @polkadot/util 14,
// @polkadot/util-crypto 14, @polkadot/wasm-util and @noble/curves 1.9.
// node scripts/rehearse-bridge-signing-wasm.cjs <compressed-wasm> <independently-verified-sha256> [relayer-fixture.json]
'use strict';
const fs = require('node:fs');
const path = require('node:path');
const assert = require('node:assert/strict');
const crypto = require('node:crypto');
const { bnToU8a, compactToU8a } = require('@polkadot/util');
const { xxhashAsHex, keccakAsHex, blake2AsHex, cryptoWaitReady } = require('@polkadot/util-crypto');
const { secp256k1 } = require('@noble/curves/secp256k1');
const root = path.resolve(__dirname, '..');
const evidenceDir = path.join(root, 'runtime/src/liberland_history');
const executorDir = path.join(root, 'vendor/chopsticks-executor/dist/cjs');
const executor = require(executorDir);
const read = (name) => JSON.parse(fs.readFileSync(name));
const bytes = (b) => Buffer.from(b.slice(2), 'hex');
const hex = (b) => '0x' + Buffer.from(b).toString('hex');
const concat = (...b) => hex(Buffer.concat(b.map(bytes)));
const key = (p, s, extra = '0x') => concat(xxhashAsHex(p, 128), xxhashAsHex(s, 128), extra);
const le = (value, width) => hex(bnToU8a(value, { bitLength: width * 8, isLe: true }));
const compact = (value) => hex(compactToU8a(value));
const zero = '0x' + '00'.repeat(32);
const net = '0x0105';
const header = (h, slot = 500000000, parentHash = '0x' + 'ee'.repeat(32)) =>
  concat(parentHash, compact(h), zero, zero, '0x040642414245340200000000', le(slot, 8));
async function run() {
  await cryptoWaitReady();
  const [file, sha, relayerFixture] = process.argv.slice(2);
  assert.match(sha, /^[0-9a-f]{64}$/, 'supply an independently verified SHA-256');
  const code = fs.readFileSync(file);
  assert.equal(crypto.createHash('sha256').update(code).digest('hex'), sha);
  const wasm = hex(code);
  const version = await executor.get_runtime_version(wasm);
  const spec = version.specVersion;
  console.log('Runtime', spec, sha);
  assert([143, 144].includes(spec));
  const base = read(path.join(root, 'node/chain_spec/src/bytes/chain_spec_main.json')).genesis.raw.top;
  base[hex(Buffer.from(':code'))] = wasm;
  const controls = read(path.join(evidenceDir, 'incident-controls.json'));
  assert.equal(controls.length, 146);
  for (const [k, v] of controls) {
    if (v === null) delete base[k];
    else base[k] = v;
  }
  const [peerKey, publicPeers] = read(path.join(evidenceDir, 'signer-peers.json'));
  base[peerKey] = publicPeers;
  const zeroBlockKey = key('System', 'BlockHash', concat(xxhashAsHex(bytes(le(0, 4)), 64), le(0, 4)));
  base[zeroBlockKey] = '0x7e4e32d0feafd4f9c9414b0be86373f9a1efa904809b683453a9af6856d38ad5';
  const lastRuntime = key('System', 'LastRuntimeUpgrade');
  const name = Buffer.from('sora-substrate');
  base[lastRuntime] = concat(compact(spec), compact(name.length), hex(name));
  const next = 1347,
    parent = 28476750,
    now = parent + 1;
  base[key('System', 'Number')] = le(parent, 4);
  const digestKey = key('LeafProvider', 'LatestDigest');
  const latestKey = key('SubstrateBridgeOutboundChannel', 'LatestCommitment', '0x05');
  const nonceKey = key('SubstrateBridgeOutboundChannel', 'ChannelNonces', '0x05');
  const proofs = read(path.join(evidenceDir, 'issuance-proofs.json'));
  assert.equal(proofs.length, 20);
  const records = [];
  for (const proof of proofs) {
    const values = new Map(await executor.decode_proof(proof.header.stateRoot, proof.nodes));
    assert.equal(values.get(nonceKey), le(proof.nonce, 8));
    const raw = bytes(values.get(latestKey));
    assert.equal(raw.readUInt32LE(0), Number(proof.header.number));
    assert.equal(raw[4], 0);
    records.push({
      nonce: proof.nonce,
      batch: raw.subarray(5).toString('hex'),
      digest: values.get(digestKey),
    });
  }
  // Compact fixture with an ordinary source-channel transfer and disposable participants.
  const src = records.find((r) => r.nonce === 1328);
  let batch = Buffer.from(src.batch, 'hex');
  const account = Buffer.from('8a8edcab5c71d33c872cf65e8e2c11f609a4080de38c2f623299a43d3af59337', 'hex');
  const first = batch.indexOf(account),
    last = batch.lastIndexOf(account);
  assert(first > 0 && last > first);
  batch.fill(0x22, first, first + 32);
  batch.fill(0x33, last, last + 32);
  batch.writeBigUInt64LE(BigInt(next), batch.length - 8);
  const commitment = keccakAsHex(batch);
  const queue = batch.subarray(0, batch.length - 8);
  const native = concat('0x000105', commitment);
  const kusamaNonce = 4;
  const kusamaCommitment = keccakAsHex(Buffer.concat([queue, bytes(le(kusamaNonce, 8))]));
  const other = concat('0x000101', kusamaCommitment);
  const full = concat('0x08', other, native);
  const digest = keccakAsHex(bytes(full));
  const seeds = [1, 2, 3, 4].map((n) => Buffer.alloc(32, n));
  base[key('BridgeDataSigner', 'Peers', net)] = hex(
    Buffer.concat([
      Buffer.from([16]),
      ...seeds.map((s) => Buffer.from(secp256k1.getPublicKey(s, true))).sort(Buffer.compare),
    ]),
  );
  const submissions = [];
  const runCalls = async (calls, state) => {
    const keys = Object.keys(state).sort();
    const next = (prefix, k) => {
      let l = 0,
        r = keys.length;
      while (l < r) {
        const m = (l + r) >>> 1;
        if (keys[m] <= k) l = m + 1;
        else r = m;
      }
      return keys[l]?.startsWith(prefix) ? keys[l] : undefined;
    };
    const host = {
      getStorage: async (k) => state[k],
      getNextKey: async (prefix, k) => next(prefix, k),
      offchainGetStorage: async () => undefined,
      offchainTimestamp: async () => 0,
      offchainRandomSeed: async () => zero,
      offchainSubmitTransaction: async (tx) => {
        submissions.push(tx);
        return false;
      },
    };
    const out = await executor.run_task(
      {
        id: 1,
        wasm,
        calls,
        mockSignatureHost: 0,
        allowUnresolvedImports: true,
        runtimeLogLevel: 2,
        storageProofSize: 0,
      },
      host,
    );
    if (!out.Call)
      throw new Error(calls.map(([name]) => name).join(', ') + ' ' + JSON.stringify(out).slice(0, 1400));
    for (const [k, v] of out.Call.storageDiff) {
      if (v === null) delete state[k];
      else state[k] = v;
    }
    return out.Call;
  };
  const call = (method, args, state) => runCalls([[method, args]], state);
  const makeBlock = async (state, height, slot, parentHash) => {
    const timestamp = concat('0x040100', compact(slot * 6000));
    const result = await runCalls(
      [
        ['Core_initialize_block', [header(height, slot, parentHash)]],
        ['BlockBuilder_apply_extrinsic', [concat(compact(bytes(timestamp).length), timestamp)]],
        ['BlockBuilder_finalize_block', []],
      ],
      state,
    );
    assert.equal(state[key('Timestamp', 'Now')], le(slot * 6000, 8));
    assert.equal(state[key('System', 'Number')], le(height, 4));
    return blake2AsHex(bytes(result.result));
  };
  const st = { ...base };
  // Seed only awaiting messages. The actual outbound on_finalize produces both
  // commitments, hashes them, updates their nonces and appends both digest items.
  st[key('System', 'Number')] = le(parent - 1, 4);
  for (const [network, nonce] of [
    ['0x05', next],
    ['0x01', kusamaNonce],
  ]) {
    st[key('SubstrateBridgeOutboundChannel', 'MessageQueues', network)] = hex(queue);
    st[key('SubstrateBridgeOutboundChannel', 'ChannelNonces', network)] = le(nonce - 1, 8);
  }
  const parentHash = await makeBlock(st, parent, 499999999, '0x' + 'ee'.repeat(32));
  assert.equal(st[latestKey], concat(le(parent, 4), '0x00', hex(batch)));
  assert.equal(st[nonceKey], le(next, 8));
  assert.equal(st[digestKey], full);
  const ini = await call('Core_initialize_block', [header(now, 500000000, parentHash)], st);
  const pkey = key('BridgeDataSigner', 'PendingApprovals', concat(net, digest));
  console.log(
    'Init result',
    ini.result,
    'pending',
    st[pkey] || null,
    'changed',
    ini.storageDiff.length,
    'logs',
    ini.runtimeLogs?.slice(-3),
  );
  assert.equal(ini.result, '0x00');
  assert.equal(st[pkey] || null, spec === 144 ? '0x01' : null);
  const txn = (hash, seed) => {
    const sig = secp256k1.sign(bytes(hash), seed, { lowS: true, prehash: false });
    const body = concat('0x046e01', net, hash, hex(sig.toCompactRawBytes()), le(sig.recovery, 1));
    return concat(compact(bytes(body).length), body);
  };
  const validateEncoded = async (state, extrinsic) =>
    (await call('TaggedTransactionQueue_validate_transaction', ['0x02', extrinsic, zero], { ...state })).result;
  const validate = (state, hash, peer) => validateEncoded(state, txn(hash, peer));
  const arbitrary = keccakAsHex(Buffer.from('unregistered rehearsal digest', 'utf8'));
  assert((await validate(st, arbitrary, seeds[0])).startsWith('0x01'));
  const guardian = hex(Buffer.from(':sora-nexus:bridge-halt:latest:v1'));
  const bootstrap = hex(Buffer.from('eth-bridge-ocw::bootstrap-ready'));
  const halted = { ...st, [guardian]: concat(le(8, 4), le(parent, 4)) };
  const worker = await call('OffchainWorkerApi_offchain_worker', [header(now)], halted);
  assert.equal(worker.result, '0x');
  assert(new Map(worker.offchainStorageDiff).get(bootstrap) === le(0, 8));
  assert.deepEqual(submissions, []);
  console.log('PASS unregistered digest rejection and unconfigured Hashi worker suppressed before signing');
  if (spec === 144) {
    const unbound = { ...st, [key('BridgeDataSigner', 'PendingApprovals', concat(net, arbitrary))]: '0x01' };
    assert((await validate(unbound, arbitrary, seeds[0])).startsWith('0x01'));
    const altered = [
      commitment,
      keccakAsHex(bytes(concat('0x04', native))),
      keccakAsHex(bytes(concat('0x08', native, other))),
    ];
    for (const hash of altered) assert((await validate(st, hash, seeds[0])).startsWith('0x01'));
    const invalidParity = bytes(txn(digest, seeds[0]));
    invalidParity[invalidParity.length - 1] = 27;
    const invalidScalar = bytes(txn(digest, seeds[0]));
    invalidScalar.fill(0xff, invalidScalar.length - 33, invalidScalar.length - 1);
    for (const malformed of [invalidParity, invalidScalar]) {
      assert((await validateEncoded(st, hex(malformed))).startsWith('0x01'));
    }
    const votes = key('BridgeDataSigner', 'Approvals', concat(net, digest));
    for (let i = 0; i < 3; i++) {
      assert((await validate(st, digest, seeds[i])).startsWith('0x00'));
      const applied = await call('BlockBuilder_apply_extrinsic', [txn(digest, seeds[i])], st);
      assert.equal(applied.result, '0x0000');
      assert.equal(bytes(st[votes])[0], (i + 1) * 4);
    }
    assert((await validate(st, digest, seeds[0])).startsWith('0x01'));
    const marker = concat(
      hex(Buffer.from(':sora-nexus:attacker-registry:v1:account:')),
      hex(Buffer.alloc(32, 0x22)),
    );
    const impaired = { ...st, [marker]: '0x' };
    assert((await validate(impaired, digest, seeds[3])).startsWith('0x01'));
    assert.equal(impaired[votes], st[votes]);
    console.log(
      'PASS source-registered digest earns three independent votes and refuses noncanonical signatures, duplicates, alternate digests and later held accounts',
    );
  }
  // Exercise the Executive completion phase on a synthetic parent. The historic
  // case starts at the first block of the Liberland continuation after the
  // preceding independent account-index migration has completed.
  const history = { ...base, [peerKey]: publicPeers, [nonceKey]: le(1346, 8) };
  delete history[digestKey];
  delete history[latestKey];
  const cursor = key('MultiBlockMigrations', 'Cursor');
  if (spec === 144) history[cursor] = concat('0x00', le(1, 4), '0x00', le(now, 4));
  const verifyHistory = async (label, history, firstBlock, firstSlot, historyParent) => {
    const lastBlock = spec === 144 ? 20 : 1;

    for (let i = 0; i < lastBlock; i++) {
      historyParent = await makeBlock(history, firstBlock + i, firstSlot + i, historyParent);
      if (spec === 144) {
        const row = records[i],
          hash = keccakAsHex(bytes(row.digest));
        const held = [1328, 1329, 1330, 1344].includes(row.nonce);
        assert.equal(
          history[key('BridgeDataSigner', 'PendingApprovals', concat(net, hash))] || null,
          held ? null : '0x01',
          'historical nonce ' + row.nonce,
        );
      }
    }
    assert.equal(history[cursor], undefined);
    assert.equal(history[lastRuntime], base[lastRuntime]);
    if (spec === 144) {
      let opened = 0;
      for (const row of records) {
        const hash = keccakAsHex(bytes(row.digest));
        const storage = key('BridgeDataSigner', 'PendingApprovals', concat(net, hash));
        const held = [1328, 1329, 1330, 1344].includes(row.nonce);
        assert.equal(history[storage] ?? null, held ? null : '0x01');
        if (history[storage] === '0x01') opened++;
      }
      assert.equal(opened, 16);
      console.log('PASS 16 audited historical rounds open; 4 held');
    }
    for (const [k, v] of controls) assert.equal(history[k] ?? null, v, 'protected control ' + k);
    console.log(label, 'PASS ' + lastBlock + ' Executive block(s) and 146 unchanged recovery controls');
  };
  await verifyHistory('Focused continuation', history, now, 500000000, '0x' + 'ee'.repeat(32));

  // Replace every captured migration input by its pinned mainnet value. The
  // Executive observes the authentic stored previous version and starts its
  // complete normal upgrade path. All unrelated fixture state remains local.
  const proof = read(path.join(evidenceDir, 'spec142-adoption-proof.json'));
  assert.equal(proof.at, '0xf4faf3f433df86ea0ef63eefe5362e475a245e085b951ffd3b1c9c272d7e7981');
  const entries = new Map(await executor.decode_proof(proof.header.stateRoot, proof.nodes));
  const adoption = { ...base };
  for (const [k, v] of proof.storage) {
    assert.equal(entries.get(k) ?? null, v);
    if (v === null) delete adoption[k];
    else adoption[k] = v;
  }
  const prior = compact(142);
  assert.equal(adoption[lastRuntime], concat(prior, compact(name.length), hex(name)));
  assert.equal(adoption[cursor], undefined);
  const migrationId = (pallet, from, to) => {
    const body = Buffer.concat([Buffer.from(pallet), Buffer.from([from, to])]);
    const encoded = concat(compact(body.length), hex(body));
    return key('MultiBlockMigrations', 'Historic', concat(xxhashAsHex(bytes(encoded), 64), encoded));
  };
  assert.equal(adoption[migrationId('eth-bridge', 3, 4)], '0x');
  assert.equal(adoption[migrationId('liberland-rounds', 0, 1)], undefined);
  const height = bytes(adoption[key('System', 'Number')]).readUInt32LE(0);
  const slot = Number(bytes(adoption[key('Babe', 'CurrentSlot')]).readBigUInt64LE(0));
  assert.equal(height, Number(proof.header.number));
  const branchParent = blake2AsHex(
    Buffer.concat([Buffer.from('SORA v2 offline adoption fixture'), bytes(proof.at)]),
  );
  if (spec === 144) {
    // Separate receipt-backed fixture for the three public Hashi identities observed at
    // 28,480,344. The state used for the proof-backed Liberland adoption stays independent.
    const peerState = { ...adoption };
    const observed = [
      ['02aadf7d2aa0d424cd60d6b384647f48e8d00610a631079fa33c1da0d712a71b1d', 877706, 6],
      ['024f206cdff359d50597b3fd41fd17a1b585c7914037eedbd8e4a0d3f213a8ab33', 928980, 6],
      ['026c0d70580c2f781ab1528c8117af852508839c1bfce3f219ec03c483e9c292e6', 181112, 3],
    ];
    const twox = value => concat(xxhashAsHex(bytes(value), 64), value);
    const blake = value => concat(blake2AsHex(bytes(value), 128), value);
    const ethKey = (name, extra = '0x') => key('EthBridge', name, concat(twox(le(0, 4)), extra));
    const multisig = '0x54734f90f971a02c609b2d684e61b557cb8494021fd01de35d3cae2f0670cb9c';
    const bindings = observed.map(([pub, nonce, providers], i) => {
      const compressed = Buffer.from(pub, 'hex');
      const account = blake2AsHex(compressed);
      const expanded = crypto.ECDH.convertKey(compressed, 'secp256k1', undefined, undefined, 'uncompressed');
      const address = '0x' + keccakAsHex(expanded.subarray(1)).slice(-40);
      // The balance fields are disposable. The public receipt supplies the nonce and refs.
      const balance = Buffer.alloc(64);
      balance[63] = 0x80;
      const accountKey = key('System', 'Account', blake(account));
      const accountAt = consumers => concat(le(nonce, 4), le(consumers, 4), le(providers, 4), le(0, 4), hex(balance));
      peerState[accountKey] = accountAt(i === 2 ? 1 : 0);
      return { account, address, accountKey, accountAt, forward: ethKey('PeerAddress', blake(account)),
        reverse: ethKey('PeerAccountId', blake(address)), tag: ethKey('RepairedPeerReferences', blake(account)) };
    });
    const members = concat(compact(3), ...bindings.map(b => b.account).sort());
    peerState[ethKey('Peers')] = members;
    peerState[ethKey('BridgeAccount')] = multisig;
    peerState[ethKey('BridgeContractAddress')] = '0x313416870a4da6f12505a550b67bb73c8e21d5d3';
    peerState[ethKey('BridgeSignatureVersions')] = '0x02';
    peerState[key('EthBridge', 'ValMasterContractAddress')] = '0xd1eeb2f30016fffd746233ee12c486e7ca8efef1';
    delete peerState[key('EthBridge', 'HashiCutoverStarted')];
    delete peerState[key('EthBridge', 'LegacyValApprovalPeers')];
    peerState[ethKey('BridgeStatuses')] = '0x00';
    peerState[key('BridgeMultisig', 'Accounts', twox(multisig))] = concat(members, '0x43');
    delete peerState[ethKey('PendingPeer')];
    for (const k of Object.keys(peerState)) {
      if (['PeerAddress', 'PeerAccountId', 'RepairedPeerReferences'].some(name => k.startsWith(ethKey(name)))) delete peerState[k];
    }
    peerState[bindings[2].forward] = bindings[2].address;
    peerState[bindings[2].reverse] = bindings[2].account;
    let parent = branchParent;
    let elapsed = 0;
    for (let pass = 1; pass <= 2; pass++) {
      if (pass === 2) {
        // Complete the first Executive migration before rehearsing another upgrade.
        while (peerState[cursor] !== undefined && elapsed < 32) {
          elapsed++;
          parent = await makeBlock(peerState, height + elapsed, slot + elapsed, parent);
        }
        assert.equal(peerState[cursor], undefined, 'first upgrade migration did not complete');
      }
      peerState[lastRuntime] = adoption[lastRuntime];
      elapsed++;
      parent = await makeBlock(peerState, height + elapsed, slot + elapsed, parent);
      for (const [i, b] of bindings.entries()) {
        assert.equal(peerState[b.forward], b.address, 'wrong forward peer binding');
        assert.equal(peerState[b.reverse], b.account, 'wrong reverse peer binding');
        assert.equal(peerState[b.accountKey], b.accountAt(1), 'consumer count or unrelated account data changed');
        assert.equal(peerState[b.tag], i < 2 ? '0x00' : undefined, 'incorrect reference ownership');
      }
      assert.equal(peerState[key('EthBridge', 'LegacyValApprovalPeers')], members, 'wrong historical VAL approval roster');
    }
    console.log('PASS Hashi binding repair on a receipt-shaped spec142 deployment, two Executive upgrade passes');
  }
  await verifyHistory('Spec142 Executive adoption', adoption, height + 1, slot + 1, branchParent);
  if (spec === 144) assert.equal(adoption[migrationId('liberland-rounds', 0, 1)], '0x');
  if (relayerFixture) {
    assert.equal(spec, 144);
    const rows = records.map((row) => {
      const keyHash = keccakAsHex(bytes(row.digest));
      const source = adoption[key('BridgeDataSigner', 'LiberlandSourceApprovals', keyHash)];
      assert(source, 'missing source record for nonce ' + row.nonce);
      const pending = adoption[key('BridgeDataSigner', 'PendingApprovals', concat(net, keyHash))] === '0x01';
      return { batch: '0x00' + row.batch, digest: row.digest, keyHash, source, pending };
    });
    const presentControls = controls.filter(([k]) => adoption[k] !== undefined).map(([k]) => k);
    const fixture = { codeBlake2: blake2AsHex(code), presentControls, rows };
    fs.writeFileSync(relayerFixture, JSON.stringify(fixture) + '\n', { flag: 'wx' });
  }

}
run().catch((e) => {
  console.error(e);
  process.exitCode = 1;
});
