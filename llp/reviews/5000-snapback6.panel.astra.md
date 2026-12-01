# Panel review of LLP 5000 (Draft, 2026-11-30): astra

**Seat:** Astra (codex exec, gpt-6.2-astra, reasoning max, read-only sandbox)
**Revision reviewed:** 49921f58e5 on `sb6/rfc`, as a copy with the owner's name, local paths and the author line removed
**Mode:** blind to the other seats, read-only, one pass; fundamental issues only
**Brief:** [5000-snapback6.panel.brief.md](./5000-snapback6.panel.brief.md)
**Received:** 2026-11-30 17:07 local; exit 0; verbatim below, unedited.

---

## Fundamental issues

1. **A restore can silently erase a settled action (§10.2).** Take a backup, accept a reservation, deliver its notification, and let the device acknowledge the decision. The device can now discard the operation. Restoring the backup loses the reservation and its effect record. A new incarnation signals a reset, but neither side may have enough evidence to reconstruct the reservation or tell the app which outcome changed. Make the decision, its writes, and its effect records recoverable before the first exposure, including another viewer’s reply, a snapshot fill, or worker delivery. A restore with a missing suffix should report loss of committed data. [LLP 3000.043 §4](docs/3000.043-a-client-core-designed-for-bounded-batches.rfc.md#4-the-wire-a-response-says-what-it-includes) · [LLP 1203.000 §§3.3–3.4](docs/1203.000-a-synced-collection-and-the-smallest-server-behind-it.spec.md#33-the-state-and-the-calls)

2. **A matching chain can conceal two independent saves (§2.7).** In one history, append `!` to a row and then copy the device store. In another, copy the store first and independently append `!` on each device. Both histories send identical operation bytes at the same installation and number. The first owes one append and the second owes two. Keeping chain values longer cannot distinguish them. Give each save a fresh device-generated nonce, commit it with the action, bind it into the chain, and preserve it across re-registration so the server can settle it within the promised copy-repair period. [LLP 1203.000 §5.2](docs/1203.000-a-synced-collection-and-the-smallest-server-behind-it.spec.md#52-packets) · [LLP 1203.000 §9](docs/1203.000-a-synced-collection-and-the-smallest-server-behind-it.spec.md#9-a-copied-store-and-what-else-version-1-leaves-out)

3. **Section 12 omits how the port publishes a staged partition (§§2.5, 8.1).** A device at cut *c* opens a large lazy thread while the server is idle. The fill takes several batches, and the thread must become visible even if the server is still at *c*. The tier-2 client discards an equal-position reply, and the collection engine applies spans in place. A partition identifier and a page budget solve neither problem. Give the source a way to stage an unpublished version, then switch the visible root, coverage, and driver records in one bounded commit at the same data cut. Pin that root across each read of metadata, indexes, and rows. [LLP 1203.000 §5.7](docs/1203.000-a-synced-collection-and-the-smallest-server-behind-it.spec.md#57-what-the-client-owes) · [LLP 3000.043 §14, question 1](docs/3000.043-a-client-core-designed-for-bounded-batches.rfc.md#14-open-questions) · [LLP 1205 §6](docs/1205-one-store-on-the-device-across-exact3-and-snapback4.plan.md#6-the-native-stores-queue)

4. **The chat example crosses the boundary that owns its rule (§§3.4, 7.1, 12.3).** A message in `threads` belongs to a conversation in `chats`. The public contract gives each group one rule and defines belonging within that group. Sharing an action number leaves open which rule checks the parent and what deleting it does to every message bucket, including ones the device never opened. I would put conversations, participants, and messages under one rule, with eager roots and independently attachable message buckets. Give ordinary range operations a bound on rows visited, and make root removal hide its descendants at one position, with physical reclamation later. [LLP 1203.001 §2, D1](docs/1203.001-what-an-author-needs-beyond-one-row.rfc.md#2-d1-one-operation-many-rows) · [§5, D4](docs/1203.001-what-an-author-needs-beyond-one-row.rfc.md#5-d4-a-group-is-declared) · [§10, question 1](docs/1203.001-what-an-author-needs-beyond-one-row.rfc.md#10-open)

5. **Rolling back a server reassigns write authority (§6.4).** Suppose release 2 adds a field, an index, and an operation that a shipped client uses. Release 1 can preserve the unfamiliar field on an existing row. That ability gives it neither the decoder for the new operation nor the logic to maintain the new index. Keep the active declarations, index maintenance, and shipped operation handlers available across code rollbacks. Have activation reject an older writer that cannot serve that contract. [LLP 1202 §2.3](docs/1202-one-value-across-contract-rust-typescript-the-store-and-the-wire.rfc.md#23-shapes-defaults-and-what-one-image-means) · [LLP 1202 §2.6](docs/1202-one-value-across-contract-rust-typescript-the-store-and-the-wire.rfc.md#26-keys)

## Section 13 decisions

| Item | Choice | Confidence |
|---|---|---:|
| 1 | Build the new data plane and carry over perimeter components whose transaction and recovery assumptions still hold. | 90 |
| 2 | Use Contract as the schema authority, with generic operations and typed rule functions. | 96 |
| 3 | Migrate Snapback 4 apps by rewriting operations and importing data into a new store. | 88 |
| 4 | Defer union audiences, within-partition horizons, Following, assets, search, and ephemeral tables for the first release. | 85 |
| 5 | Hold attached partitions whole and use declared, immutable bucket keys that a device can compute at save time. | 84 |
| 6 | Use partition-level read authority with public, account, membership, and inherited grants. | 92 |
| 7 | Use eager root summaries for bounded inboxes, with explicit partial coverage when the attachment limit is reached. | 78 |
| 8 | Start with Rust compiled once to the same metered WebAssembly module on both ends, and admit TypeScript under the same execution contract. | 89 |
| 9 | Restore under a new incarnation from a log that covers every exposed decision, with an explicit data-loss recovery mode for an incomplete log. | 99 |
| 10 | Expose the global cut and document that successive observations reveal aggregate store activity between polls. | 76 |
