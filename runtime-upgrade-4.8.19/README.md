# SORA v2 4.8.19 bridge runtime upgrade

Spec **144**, transaction version **134**, SORA v2 genesis `0x7e4e32d0feafd4f9c9414b0be86373f9a1efa904809b683453a9af6856d38ad5`. The runtime changes consensus validation, repairs bridge state and exposes the finalized signing decision to each Hashi peer. Deployment requires one SORA v2 governance upgrade and matching offchain software.

## Hashi signing and adoption

- Before enactment, every Hashi signer must run the 4.8.19 node with its existing identity, keystore and scan positions. All current signers are needed.
- A signer on the 4.8.19 node does not approve Ethereum withdrawals under spec 142 or 143. With three signers and a threshold of three, new withdrawals stop collecting approvals from the first installation. Ordinary V3 approvals resume once spec 144 is active, its migrations have finished and enough signers are running.
- Users can still submit withdrawals during the pause, and stopping the workers does not prevent that. Announce the pause, let the queue empty before the first installation, and check the queue again before enactment. A queued request that already has a valid quorum keeps it. A queued VAL withdrawal without one is held for reconciliation, with no automatic payment or refund.
- The upgrade runs migrations over several blocks. The chain accepts no signed transactions until they finish. Rehearsals took 21 to 22 blocks.
- The test record below covers disposable signers only. Check each production signer with fresh evidence before enactment: identity, installed node, local readiness, active worker with its recovery acknowledgments, and its place in the signer set and bridge multisig.
- Also check before enactment that the Liberland signer entry exists and the chain carries the reviewed recovery record. Without them the migration finishes but registers no Liberland rounds, and `register_source` cannot register batches up to 1346 later. Postpone enactment if any check fails.
- A finished migration does not prove that every repair was made. Check that both peer address bindings are repaired, that the eligible rounds from 1327 to 1346 are open and that the four holds are in place.
- At the finalized pre-enactment block, recheck the network-zero queue, pending peer and pending signature-version change. Enactment requires an empty requests queue, empty `PendingPeer(0)`, no pending signature-version change and an initialized bridge. Confirm the deployed predecessor and measure the Liberland outbound nonce at that same decision point.
- The runtime commits the exact Ethereum digest at registration and checks canonical signatures. The worker obtains its peer-specific digest from its own node at a finalized SORA v2 block and rechecks the active request before signing. The historical cutover snapshots at most 2,048 queue entries. Its metered steps can admit eligible, correctly reserved requests with valid existing votes and hold requests requiring reconciliation. A held transfer keeps its custody state and receives no automatic refund.
- The runtime repairs the two evidenced peer address bindings and accounts for the consumer references it owns. Check both map directions, the source roster and all three local signing-API responses after enactment.
- The V3 receipt scanner confirms executed Ethereum payments and backfills below the ordinary cursor. For VAL withdrawals approved under the new signing settings, the receipt check also binds the original request, method, amount, recipient, signed domain and implementation at execution. An ambiguous event is kept for retry while unrelated events can advance.

A wallet can forward multiple deposits in one Ethereum transaction. The first eligible deposit keeps the historical transaction-hash identity. Peers identify each later deposit by its zero-based position in the full transaction receipt, counting logs from every emitter. A public `request_from_sidechain` hint with `TransferAt(index)` can recover a missed later deposit. Peers check the mined receipt, its canonical block, confirmation depth, source contract and replay state before importing it. For a transaction already credited by an older runtime, peers can import a later deposit only when the completed native transfer uniquely matches the first eligible event. Ambiguous historical payments stay held for reconciliation. If the first deposit fails preparation, its replay marker still prevents a second import. Each governed peer-change leg in the same transaction can complete under its own receipt key.

### In-flight peer changes at cutover

If a rotation appears between the finalized pre-enactment check and enactment, the migration uses the two original request hashes to identify its legs.

- The migration verifies each leg’s surviving approvals under one historical encoding. In the spec 142 source at `92d73f486`, the bridge used a 64-byte ABI encoding for the compatibility **addition** and a 52-byte packed encoding for **removal**. Earlier additions could use the packed encoding. A verified legacy signature establishes which approvals existed on SORA v2. A governed rebind can register fresh approvals. Completing the rotation requires the corresponding Ethereum evidence.
- A removal can start with at least five peers. If the peer being removed signed and has since left the native roster, the migration holds the pair because a recorded approver is outside the current roster. A half-acknowledged change also stays held. Existing readiness flags or bindings prevent the migration from starting an unqueued search that cannot bind the pair. For queued legs, the migration preserves a matching existing pair and holds a conflicting or incomplete legacy binding for reconciliation.
- Before a rebind, a pending spec 142 `Transaction` hint can occupy the raw Ethereum transaction hash. Submitting a new public peer-change hint for that hash returns `DuplicatedRequest`. The raw hint alone cannot authenticate the leg. After a governed rebind, submit the leg-specific hint when the operation is eligible. It has its own key and the worker still verifies the Ethereum receipt. An empty queue at enactment avoids this collision.
- For an eligible pair whose legs left the queue, the migration searches up to 2,048 retained authority-index rows, newest first. A scheduled Root call that changes the index length between search steps stops the search and leaves the pair held. At capacity, appending a row and evicting the oldest keeps the length constant. The next step can revisit a surviving row. If the identifying primary row has been evicted, the pair needs reconciliation.

## Ethereum and VAL

Ordinary transfers through the V3 bridge need no change on Ethereum. Deposits from Ethereum are separate from the withdrawal pause described above.

After enactment, new VAL withdrawals through the Ethereum VAL master contract and changes to the Ethereum signer set stay off. They need a separate governance decision, and a verified Ethereum implementation that matches the configured settings.

## Liberland

The SORA v2 source registers the complete block auxiliary digest for each eligible batch. Acknowledgments also bind the accepted incoming transfer, its commitment and both participants. The bounded historical migration covers batches **1327–1346**. Batches **1328, 1329, 1330 and 1344** retain their quarantine.

From spec 144 on, each new batch is registered automatically when the runtime can verify its source. Its round opens unless a hold applies. Two kinds of later batch can need a registration by governance: batches the older runtime issued, such as **1347** at SORA v2 block **28,521,120**, and batches that acknowledge a transfer the older runtime accepted. A batch from the last block before the upgrade can still be registered automatically, so check for an existing registration first.

### Registering a batch

Root `BridgeDataSigner.register_source` records one batch. It accepts only a nonce after 1346 that SORA v2 issued and that has no registration. Supply:

- the batch
- the complete auxiliary digest of the block that committed it
- for each acknowledged transfer, four fields as delivered: the message ID, the commitment hash, the sender and the payload recipient

Take the payload recipient from the SORA v2 block that delivered the transfer. The bridge proxy may have credited a different account, and that account is not the payload recipient. Transfers may be left out only when the runtime recorded a delivery witness for each one. A recorded witness always takes precedence, and evidence that disagrees with it is refused.

Governance checks each batch and digest against canonical blocks, registers in nonce order and rehearses each call on a mainnet fork first. Each nonce takes one registration. A digest with an existing row, a closed window, a pending bit or votes is refused.

### Cases that need a separate review

Do not handle these with the ordinary procedure. Each needs its own evidence, governance decision and fork rehearsal.

- A batch that acknowledges a transfer credited to the attacker migration account is recorded held. Root opens it with `register_pending_approval` only after checking the delivered payload.
- An acknowledged transfer whose attribution is disputed, or that has no delivery witness and no longer matches the bridge proxy's record.
- A wrong first registration. It locks its nonce until its records are removed by governance.

### Delivery

A held batch stops delivery at its nonce, because Liberland accepts batches strictly in order.

At SORA v2 block **28,482,986** and Liberland block **18,980,455**, SORA v2 had issued through **1346** and the Liberland spec 34 destination had received through **1326**. None of the 20 backlogged digests had a registration or a vote. The reverse direction had received all commitments through **1344**. Delivery on Liberland needs three registered relayer votes. In an offline replay on the deployed Liberland spec 34 Wasm, three disposable verifier votes delivered 1327, marked the original 1 LLD request done and preserved balances and issuance. The next required nonce is 1328, which this upgrade keeps on hold. SORA v2 governance can open a held batch after reviewing it. Delivering later batches while 1328 stays held would need a decision on Liberland. The matching Liberland relayer is not part of this release.

## Build and verification

A rehearsal ran the migration on the selected Linux Wasm from three disposable in-flight states. The padded spec 142 addition bound both peer-change legs. Approvals for the wrong message left the pair held. An existing readiness flag left the authority index unread. All three cases preserved the prior votes and created zero new signing digests. [Cutover test output](evidence/spec144-legacy-peer-cutover.log)

The node’s default test run skips `bridge_priority_wasm_tests::spec144_batch_deposit_quorum_credits_each_receipt_log_once`. The release runner invokes it by its full name against the selected Linux Wasm. The `executables.selectedWasmResults` entry in `qualification.json` records the archived log path and SHA-256. [Exact test output](evidence/spec144-batch-deposit.log)

The release base is SORA v2 4.8.18 commit `ef43cb3adf6bcf2071adb8d46e777689a2ee46b1`. The release build uses `nightly-2026-10-23`, the locked dependencies and the production recovery policy overlay with SHA-256 `b0a2c026fea1c33b524f8e0454881d5ab4cb94ae47a8d09fb59dc97ea3cb7a85`. The file committed at the overlay path is a placeholder.

The selected Linux runtime was built from `7f9b78511d7bb6793b6ff7edf65cde88bf559733`. Its 2,282,220-byte compressed Wasm has SHA-256 `d53c8fd4b0bdc05afa664a129ed8eb998b55b140b98868c80716bf3240de490b` and on-chain BLAKE2b-256 `0xd770ffd87981ff00626ec7017668a60aaa6a4aa8c9895bcb9a8914c8de045cce`. The independent macOS build has matching runtime API and host function signatures. Use the selected Linux Wasm for governance.

The unsigned `System.setCode` call is 2,282,226 bytes. Its governance preimage hash is `0x88c2fb01b089c6067262a869440e9042428365801030ed7c4fdcc765ffbd9ef1`. Specs 142 and 143 encode the same call. The companion node source is `519aadd9e99493ebbeb2f10611b155b098d8ad8f` and the Liberland relayer source is `da5a7db2c71268747ab0fb06c8fe7784bbc59417`. The Linux node executable has SHA-256 `3d931c58b404141920298605614aee38e3afaed4825b5776bbf09482d5d2ef55` and the relayer executable has SHA-256 `8b8080e523751c741cbae3bc7e6ee5cb7f470ded8a35413e84648dce3e9a5266`.

The runtime, node and relayer source commits named above are internal build commits and do not resolve in this repository. The release base `ef43cb3ad` does. The release producer compared the published commit with those builds and found the same runtime and node source. It leaves out one test module, whose inputs are not public, and the operator check scripts. The production build also replaces `runtime/src/incident_recovery/generated.rs` with the recovery policy overlay named above. A runtime built from this repository alone contains the placeholder and cannot run on mainnet, so its hash differs from the released Wasm.

A clean checkout cannot repeat every recorded test. Tests that run the selected Wasm need `SORA_OCW_ONLY_WASM` (its path) and `SORA_OCW_ONLY_WASM_BLAKE2` (its BLAKE2b-256 hash). Without them, the mainnet test in `ocw_only_halt_wasm_tests` fails. Some bridge tests also need a receipt fixture through `SORA_HASHI_PRIORITY_FIXTURE` and `SORA_HASHI_PRIORITY_FIXTURE_SHA256`, or the production overlay. Neither is in this repository. The totals in `qualification.json` come from the internal build.

For a signer addition approved under spec 142, `ethBridge_getApprovedRequests` can return a different message from the one the signers signed. Do not use that output as signing evidence.

The council archive is unsigned. Verify it against its checksum before use.
