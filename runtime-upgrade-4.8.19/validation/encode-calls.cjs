'use strict';

// node encode-calls.cjs <compressed Wasm> <expected BLAKE2-256> <spec142 metadata> <spec143 metadata> <output>
const assert = require('node:assert/strict');
const crypto = require('node:crypto');
const fs = require('node:fs');
const path = require('node:path');
const { TypeRegistry, Metadata } = require('@polkadot/types');
const { decorateExtrinsics } = require('@polkadot/types/metadata');
const { u8aToHex } = require('@polkadot/util');
const { blake2AsHex } = require('@polkadot/util-crypto');

const executor = require('../../vendor/chopsticks-executor/dist/cjs');

async function main() {
    const [wasmPath, codeHash, metadata142, metadata143, out] = process.argv.slice(2);
    const wasm = fs.readFileSync(wasmPath);
    const sha = bytes => crypto.createHash('sha256').update(bytes).digest('hex');
    assert.equal(blake2AsHex(wasm), codeHash);
    assert.equal(wasm.subarray(0, 8).toString('hex'), '52bc537646db8e05');
    const version = await executor.get_runtime_version(u8aToHex(wasm));
    assert.equal(Buffer.from(version.specName.slice(2), 'hex').toString(), 'sora-substrate');
    assert.equal(version.specVersion, 144);
    assert.equal(version.transactionVersion, 134);
    const encodings = [];
    const metadata = {};
    for (const [spec, file] of [[142, metadata142], [143, metadata143]]) {
        const raw = fs.readFileSync(file);
        metadata[spec] = sha(raw);
        const expectedMetadata = spec === 142
            ? 'd25b8a1a50b520fa3f8820db1dfbeaffcf7e8b5f581c8d6f63929607b6912a38'
            : '7fdaed82611e576a010176912f5a743a3c6da204a9156ab9b878b0fb7e2fd33a';
        assert.equal(metadata[spec], expectedMetadata);
        const registry = new TypeRegistry();
        const meta = new Metadata(registry, raw);
        registry.setMetadata(meta);
        const calls = decorateExtrinsics(registry, meta.asLatest, meta.version);
        const setCode = Buffer.from(calls.system.setCode(u8aToHex(wasm)).toU8a());
        const note = Buffer.from(calls.preimage.notePreimage(u8aToHex(setCode)).toU8a());
        for (const [bytes, section, method, payload] of [
            [setCode, 'system', 'setCode', wasm], [note, 'preimage', 'notePreimage', setCode],
        ]) {
            const call = registry.createType('Call', bytes);
            assert.equal(call.section, section);
            assert.equal(call.method, method);
            assert.equal(call.args.length, 1);
            assert.deepEqual(Buffer.from(call.toU8a()), bytes);
            assert.deepEqual(Buffer.from(call.args[0].toU8a(true)), payload);
        }
        encodings.push([setCode, note]);
    }
    assert.deepEqual(encodings[0], encodings[1]);
    const [setCode, note] = encodings[0];
    assert(setCode.length <= 4 * 1024 * 1024, 'setCode exceeds the runtime preimage size limit');
    fs.mkdirSync(out, {recursive: true});
    const files = {
        'system-set-code.scale': setCode,
        'preimage-note-preimage.scale': note,
    };
    const inputs = Object.fromEntries(Object.entries(files).map(([name, bytes]) => {
        fs.writeFileSync(path.join(out, name), bytes);
        return [name, {bytes: bytes.length, blake2_256: blake2AsHex(bytes), sha256: sha(bytes)}];
    }));
    const manifest = {
        chain: 'SORA v2', specName: 'sora-substrate', genesis: '0x7e4e32d0feafd4f9c9414b0be86373f9a1efa904809b683453a9af6856d38ad5',
        runtime: {release: '4.8.19', file: path.basename(wasmPath), spec: 144, transactionVersion: 134, codeHash, bytes: wasm.length, sha256: sha(wasm)},
        verifiedPredecessorMetadataSha256: metadata, calls: inputs,
    };
    fs.writeFileSync(path.join(out, 'upgrade.json'), JSON.stringify(manifest, null, 2) + '\n');
}

main().catch(error => {
    console.error(error);
    process.exitCode = 1;
});
