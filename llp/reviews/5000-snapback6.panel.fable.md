# Panel review of LLP 5000 (Draft, 2026-11-30): fable

**Seat:** Fable (claude -p, claude-fable-5-2, effort xhigh, read tools only)
**Revision reviewed:** 49921f58e5 on `sb6/rfc`, as a copy with the owner's name, local paths and the author line removed
**Mode:** blind to the other seats, read-only, one pass; fundamental issues only
**Brief:** [5000-snapback6.panel.brief.md](./5000-snapback6.panel.brief.md)
**Received:** 2026-11-30 17:14 local; exit 0; verbatim below, unedited.

---

# Review of LLP 5000 (Snapback 6)

The server side holds up: a new data plane, one order a store, reads by partition membership, no write id, and a wire held to a reference. My concerns are mostly on the device half and the author's surface, which the RFC treats most briefly.

## Fundamental issues

### 1. Lists that span partitions have no device design, and §12 does not ask for what they need

**The issue.** §3.5 makes "my conversations, newest first" an order over an eager group, held whole on the device. In the fixture that is 801 partitions (§2.6). Three statements elsewhere do not fit it:

- **Layout.** §2.1 says the device's layout prefixes every key by its partition. Under that layout `latest desc` across partitions is a merge over 801 prefixes, not a key range. Under Exact's layout ("one order a collection", LLP 1203 D1) the list is a key range but a partition is not, so fill and detach stop being range operations. LLP 3000.043 §8 agrees that only a single index range is a simple list.
- **Coverage.** The engine's coverage describes ranges of an order. A partition that is behind or not attached can sit anywhere in `latest desc`, so the list cannot say what it lacks. §12.1 asks for *not attached* and *behind* on a read of one partition only.
- **Limit and fill order.** "Eager, to a limit" (§2.5) does not say which partitions are left out at the limit, or in what order a new device fills.

**Why fundamental.** This is the first screen of the slice's app, and the window, coverage and layout are Exact's, so the gap is at the port. LLP 3000.043 questions 1 and 10 already list what the engine must gain; none of it is in §12.

**Instead.** Write the device half as a child document before step 1 fixes the promises. My choice:

- Treat an account's eager roots as one unit: the server's directory for that account (§2.3), delivered with each partition's root row.
- Give that unit one coverage, fill it in the list's declared order, and let the limit cut the tail of that order.
- Keep the partition-prefixed, versioned layout for rows that belong to a root.

Add to §12:

- A partition version staged in bounded steps, published or unpublished by one small batch, and reclaimed in bounded steps. A detach larger than one batch needs this.
- A window over an order that spans partitions, with coverage that names the partitions not held; and more than one order a collection.
- What `pending(row)` and `waiting` say for an action that is decided but still laid over a behind partition. LLP 3000.043 §4 retires by partition; LLP 1203.000 §3.3 has pending as exactly the numbers above *F*.
- The declarations (group key, readers, eager) as an artifact Contract emits for a server it does not name (§6.4, §7.2). LLP 1203 D4 runs the other way, importing a backend's schema.

### 2. Whole-or-nothing holding has not replaced what the horizon did

**The issue.** Snapback 4's `last N by` gave a new member the newest rows of every group at join (LLP 4000 §2). Here a group is eager (everything) or lazy (nothing until opened) (§2.5).

- **First rows.** A first fill has no old version to read (LLP 3000.043 §7), so a never-held partition shows nothing until all of it is staged and published. For 100,000 messages that is 25.5 MB in 51 batches (LLP 3000.043 §12, S1). §7.1's own example says "Loading earlier messages", which assumes the newest are already on screen.
- **Bucket inputs.** Segments are the only remedy, and §2.4 presents them as the exception. Both example buckets use values the device lacks at save: `made at` is unset on a pending row (LLP 1203.001 D5), and an ordinal is server-assigned (LLP 3000.043 §6). So §13.5's stated reason for a declared bucket does not hold for its own examples.
- **Skew.** A calendar bucket does not track size: one busy thread's month is as slow to open as the unsegmented thread.

**Why fundamental.** "Fast" is judged at this moment and §9 has no cell for it. LLP 1205 §4 (step 6) lists "a page read before its partition is whole" among three cases able to end the direction. Every chat or feed collection will need segments, so the author's bucket becomes the common path. That brings back the bounds vocabulary LLP 4000 §1 counts as the most-named learning cost.

**Instead.** Keep whole-or-nothing as the invariant, and:

- Build segments in: a fixed count on a per-root ordinal the server maintains. Size is then bounded whatever the skew, and a device derives the segment list from the root row.
- Place a pending row in the newest segment and let the outcome's partitions correct it.
- Add an attach policy between eager and lazy: the newest *k* segments of each gained root.
- Add a §9 cell: the first 50 correct rows of a never-held thread of 10,000 and of 100,000 rows, against Snapback 4.

### 3. The restore path loses every decided action since the backup, because devices have already dropped them

**The issue.** §10.2's first-built path has each device "submit again what it still holds". A device holds only undecided actions:

- An install removes each entry it passes (LLP 1203.000 §5.7, row 7).
- The full driver drops an intent once its partitions are past the decision (LLP 3000.043 §4).

So everything accepted after the backup is gone, and a device can report it at most as a count of numbers. LLP 3000.043 question 11 rejected devices replaying decided actions because a replay cannot reproduce told outcomes. §10.2 now accepts changed outcomes, so that objection no longer applies, but the mechanism was not taken up again.

**Why fundamental.** This is the one place a local-first system can do better than its server's backup. It changes what a device stores and what a reply states, which is cheap now and dear once devices ship.

**Instead.**

- Every reply states a position that is durable off the machine (archived or backed up).
- A device keeps a decided action's operation, verdict and chain value until that position passes its decision.
- After a restore, devices resubmit from the restored frontier in number order. A verdict that differs is reported with the author's turn in hand (LLP 1203.001 D7).
- The archive-before-reply setting then only shortens the window.

### 4. A rule function is required to run identically on both ends, which nothing needs and which leaves TypeScript authors without invariants

**The issue.**

- §7.3 holds TypeScript rules until Exact3's engine runs a function identically on both ends. LLP 1205 §2 reports that engine failed its first gate and that no product links it.
- Real apps need a rule function at once. §3.5 and §2.4 make every list app maintain root fields by hand (`latest`, counts), and §3.3's guards cannot protect them. In §7.1 any member who may bump `latest` may set it to any instant, since the value is the device's `now`.
- No promise reads the device's verdict. The server decides (LLP 1203.000 P4, P7), and §6.2 already says the two ends differ whenever their rows or releases do.
- §7.3's claim that native Rust and WebAssembly agree once floating point is excluded is not true in general (pointer width, hash iteration order). Step 7's end condition would fire on correct programs.

**Why fundamental.** Ergonomic in TypeScript is one of the four properties, and identical dual execution is the costliest way to get a prediction.

**Instead.**

- Require only that the server's run is a function of its inputs.
- Rust: WebAssembly under fuel on the server.
- TypeScript: a small interpreter under an instruction limit on the server, which can sit in the same sandbox.
- The device runs the same source on its own engine as a predictor, with a differential test as a lint.
- Separately, let a root declare maintained fields (newest, count over the rows that belong to it), so the generic rule computes them in the deciding transaction.

### 5. The read model is narrower than the one the RFC's own evidence calls too narrow, and no author reads the design until step 9

**The issue.**

- §3.1 cites builders who needed a fourth audience shape and "made private rows public or dropped a reader". Snapback 6 offers the same three plus *through*, and removes unions.
- The RFC does not say what the fourth shape was, or show that a partition expresses it. "A partition whose members are both" is a fan-out of membership rows the author maintains.
- §1.5 binds the RFC to Snapback 5's lessons, yet the only builder reading is the last step. Decisions 4 to 7 sit at 65% to 75% on argument alone.

**Why fundamental.** Builder cost is what both shelved bets were judged on (LLP 4000 §1 and §13).

**Instead.**

- Let a group's readers be a union of the declared sources. It is still one partition a row with no rule on a row, and the directory keeps a count for each account and partition.
- Before step 1 fixes the promises, count in the 652 builds how many used each feature §1.2 drops, and what the fourth shape was.
- Have blind builders write the calibration brief's data model in §7.1's forms on paper, with the reading's rule written first. LLP 1203.000 §3.7 (item 3) already does this for Notes.

## The ten decisions

1. **A new data plane (option 2).** Carry a perimeter piece only where it already stands apart from the engine; otherwise rewrite it small. **80**
2. **Quarry is not Snapback 6's language.** **80**
3. **Rewrite to move; nothing upgrades in place.** **80**
4. **Drop row-level unions, the in-partition horizon and Following.** Not listed: keep a union of reader sources at the partition level, and design assets before step 4, since LLP 1205 §4 names an upload under ordered decisions as able to end the direction. **60**
5. **Whole or not at all: yes.** Not listed, for segments: built-in fixed-count segments on a server-maintained ordinal with a "newest *k*" attach policy, in place of an author's bucket or a server range split. **55**
6. **Readers are the partition's members, with no rule on a row.** Readers may be a union of declared sources. **75**
7. **Nothing fans out to readers: yes.** Not listed: the list is one unit an account (the directory with root rows, one coverage, filled in list order), not many eager partitions. **60**
8. **Not listed:** Rust and TypeScript together at step 7, requiring only that the server's run be deterministic. **55**
9. **A new incarnation first, the archive as a later setting.** Add that devices keep decided actions until a server-stated durable position. **70**
10. **Show the count, and name it.** **65**
