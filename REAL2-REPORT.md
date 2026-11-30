# sb6real2 — the SQLite server against the third-pass judge

## Part 1 — independent packets and H1–H3

Started 2026-11-29 at 19:45 PST on `sb6/real` (`66fdedde6a`). The clean
merge `2da4524562` includes `sb6/road` at `c3ee7de732`. The numbered
entry stays in the test-only Snapback 4 SQLite profile. LLP 3000.043 §4
governs its physical write and read-snapshot boundaries. The Packets
section of `WIRE.md` alone governs the new codec.

### The text did not decide — packet interpretations before comparison

- «Strictly increasing by ID» does not name a collation. I chose
  lexicographic order of unmodified UTF-8 bytes, with no normalization.
- «Text is length-prefixed UTF-8» supplies encoding and explicit field
  bounds but no additional character policy. I allowed empty payload text,
  control characters and non-normalized text. IDs must be nonempty.
- The hash table specifies concatenation and unsigned big-endian
  integers. I encoded incarnation and number as eight bytes, used the
  supplied byte strings as written (no separator or terminating byte),
  and hash the operation bytes before attempting to decode them.
- A zero-length operation fits the submission envelope and cannot hold a
  valid operation. A digest-valid zero-length operation is decided as
  malformed. A 4,230-byte operation fails envelope parsing. The operation
  decoder rejects trailing bytes and the envelope retains those bytes
  so that a valid digest produces a malformed-operation decision.

### Reference comparison and H1–H3

The request reader and response writer are in `numbered/packets.rs`.
Fixture-only request writing and response reading are in
`numbered/packets/test_io.rs`. The engine owns its refusal type. Only
the test adapter translates refusals into the judge's type.

After writing the codec, I compared it with `reference/src/wire.rs`.
The wire widths, endianness, tags, limits, strict ordering, UTF-8
treatment, empty operation handling and all four hash inputs agree.
The reference's encoders can serialize invalid fixture values, such
as 65 submissions and 4,230 operation bytes. The server writer
validates what it emits, and the fixture writer checks the envelope
while still allowing malformed opaque payloads. Both request readers
accept and refuse the same envelopes. The server reader checks the
operation length before slicing or allocating it. The reference
copies the blob and then checks its length. The readers report
different diagnostic detail through their respective internal error
types, with the same protocol verdict.

| History | Result against the merged judge | Changes for this history |
| --- | --- | --- |
| H1, atomicity and retained replay | 2 passed | The packet dependency moved to the independent codec. The test's generated Alice write IDs now exercise the specified default hash. The existing transaction, fault and replay assertions passed as written. |
| H2, read snapshot across both interleavings | 1 passed | The packet dependency moved to the independent codec. The original interleavings and expected snapshots passed as written. |
| H3, stopped restore and old-peer fence | 1 passed | The packet dependency moved to the independent codec. The original restore and wrong-peer assertions passed as written. |

The Packets sentence “SHA-256 inputs are concatenated in order” and
the accompanying hash table determine the new fixture IDs. No
history-specific semantic change was required for the four H1–H3
tests. The broader `numbered` filter found one separate semantic
failure in the cost sample's unacknowledged poll at its own cut.
The judge observed “server outcome 1 omitted image n.” Rule 8 says
“when [the write bit] is set the reply carries that key's image.”
That fix and its restart checks belong to Part 2.

## Part 2 — server inputs

The tests build input packets with `notes_reference::stimulus` and the
reference's wire fixtures. The server reads those bytes with its own
codec. Every actual response or out-of-band refusal goes through
`Model::delivered_request`, and every other-writer result goes through
`Model::other`. Packets that pass the judge also match its rebuilt
bytes. Each history closes and reopens the real file-backed server
between calls. The bounds tests probe state after a rejected exchange
and retry the same number or read from a newer base. The older
path-import of the walk's test traits is removed.

### Judge-generated requests

The decided-run cases mirror the walk's `Other(0), Add(1), Add(2), Send,
Request(0), RequestVariant` order. The archive starts at base and ACK
zero and contains entries 1 and 2. Its first delivery serves cut 3,
frontier 2. Each row starts with a fresh store and reopens it before
delivering the variation. In the fresh-run cases the archive has yet
to be delivered. Packet replies below show wire reply tags `00`
(sync), `01` (gap) and `02` (chain mismatch). Named exchange errors
are out of band.

| Input | SQLite answer | Reference owed | Finding |
| --- | --- | --- | --- |
| Decided 0, first number 1→2, resulting numbers [2,2] | Mismatch, cut 3/frontier 2 | Same | The text does not decide compound-fault precedence |
| Decided 1, first number 1→0 | InvalidPacket | Same | Rule 3 |
| Decided 2, base 0→1 | Sync, cut 3/frontier 2, 2 images and outcomes 1–2 | Same | Rules 2 and 8 |
| Decided 3, base 0→u64::MAX | WrongBase | Same | Rule 2 |
| Decided 4, ACK 0→1 | WrongBase | Same | ACK exceeds base, Rule 2 |
| Decided 5, ACK 0→u64::MAX | WrongBase | Same | ACK exceeds base and frontier, Rule 2 |
| Decided 6, incarnation 7→8 | WrongPeer | Same | Rule 1 |
| Decided 7, incarnation 7→6 | WrongPeer | Same | Rule 1 |
| Decided 8, installation first byte flipped | WrongPeer | Same | Rule 1 |
| Decided 9, drop entry 1 | Sync, cut 3/frontier 2, 3 images and outcomes 1–2 | Same | Rule 3 allows a recorded suffix |
| Decided 10, duplicate entry 1 | Gap, cut 3/frontier 2 | Same | Rule 3 |
| Decided 11, swap entries | Gap, cut 3/frontier 2 | Same | Rule 3 |
| Decided 12, flip operation byte, preserve proofs | Mismatch, cut 3/frontier 2 | Same | Rule 3 |
| Decided 13, flip operation byte, rebuild proofs | Mismatch, cut 3/frontier 2 | Same | Recorded proof differs, Rule 3 |
| Decided 14, set operation tag to `ff`, rebuild proofs | Mismatch, cut 3/frontier 2 | Same | Recorded proof differs, Rule 3 |
| Decided 15, flip digest byte | Mismatch, cut 3/frontier 2 | Same | Rule 3 |
| Decided 16, flip chain byte | Mismatch, cut 3/frontier 2 | Same | Rule 3 |
| Decided 17, truncate last byte | InvalidPacket | Same | Packets |
| Decided 18, append `00` | InvalidPacket | Same | Packets, exact end |
| Fresh 4, ACK 0→1 | WrongBase | Same | Rule 2 |
| Fresh 12, flip operation byte, preserve proofs | Mismatch, cut 0/frontier 0 | Same | Rule 3 |
| Fresh 13, flip operation byte, rebuild proofs | Sync at cut 2/frontier 2 with both changed images and two wrote outcomes | Same | Rules 3 and 6 |
| Fresh 14, invalid operation tag `ff` with rebuilt proofs | Sync at cut 2/frontier 2 with reason 4 at entry 1 and a write with its image at entry 2 | Same | Packets and Rule 6 |
| Envelope 0, 64 consecutive removes of absent keys | Sync at cut 64/frontier 64, 64 unchanged outcomes, zero images; exact after reopen and replay | Same | Packets and Rules 3–4 |
| Envelope 1, 65 consecutive entries | InvalidPacket | Same | Packets, run limit |
| Envelope 6, 524,288-byte padded request | InvalidPacket | Same | Packets, exact end |
| Envelope 7, 524,289-byte padded request | InvalidPacket | Same | Packets, packet-size limit |

The stimulus routes envelopes 2–5 and 8–9 and all 19 reply variations
to the client. The test enumerates the destination flags and verifies
that 0, 1, 6 and 7 are the server envelopes.

### Further boundary and fixed histories

| Input | SQLite answer | Reference owed | Finding |
| --- | --- | --- | --- |
| 128 owed images, ACK/frontier 0 | Sync at cut 128, all 128 images | Same | Packets and Rules 4 and 8 |
| 129 owed images from committed other-writer edits | TooManyChanges from base 0; from base 128, cut 129 with one image | Same | Rule 4 |
| 129th owed image from a tentative numbered write | TooManyChanges; reopen still at cut 128/frontier 0 and no new row. Same entry at base 128 writes it at cut 129/frontier 1 | Same | Rule 4 |
| 192 owed outcomes from three 64-entry runs | Sync at cut/frontier 192, 192 unchanged outcomes, zero images | Same | Packets and Rules 4 and 8 |
| 193rd owed outcome | TooManyChanges; reopen still at 192. ACK 1 plus retry serves cut/frontier 193 with outcomes 2–193. Reopen retains ACK 1 | Same | Rules 4, 5 and 9 |
| Other writer add, empty ID | InvalidPacket; cut 0 on poll | Same | Rule 7 |
| Other writer add, 128-byte ID | Accepted; exact key in poll at cut 1 | Same | Rule 7 |
| Other writer add, 129-byte ID | InvalidPacket; cut 0 on poll | Same | Rule 7 |
| Other writer add, 4,096-byte title | OtherWriterRefused(1); cut 0 on poll | Same | Rules 6–7 |
| Other writer add, 4,097-byte title | OtherWriterRefused(1); cut 0 on poll | Same | The text does not decide whether typed edits inherit the packet payload cap |
| Other writer's absent remove | Accepted; next poll at cut 1 with no images/outcomes. A second absent remove permits base 2 before that cut has ever been served | Cut advances and base 2 is legal | The server was wrong by the text |
| **a.** Base 2 after serving cut 1, with no intervening mutation | WrongBase; next poll returns the same cut and original outcome | Same | Required by Rule 2 |
| **b.** Two-entry replay, second chain's first byte flipped; also a rehashed fork of entry 2 with its title's final byte changed to `21` | Mismatch at cut/base/frontier 2 with original chain, no images/outcomes; ACK 2 in the failed request was ignored | Same | Required by Rules 3 and 5 |
| **c.** 4,229-byte add, ID 128 B, title 4,096 B | Legal envelope; sync with outcome 1 refused, reason 1 | Same | Required by Packets and Rule 6 |
| **c.** 4,230-byte add, ID 128 B, title 4,097 B | InvalidPacket; prior frontier and ACK survive | Same | Required by Packets, before operation evaluation |
| **d.** 4,097-byte add title with 1-byte ID, operation 4,103 B | Sync with outcome 1 refused, reason 4; exact after reopen and replay | Same | Required by Packets and Rule 6 |
| **e.** ACK 2 at request base 2 and installation frontier 1 | WrongBase; ACK 1 still works and survives reopen | Same | Required by Rule 2, independently of the base check |
| **f.** Bob's first valid request before Alice's run | Sync at cut 0 with Bob's genesis chain/frontier 0, zero images/outcomes | Same | Required by Rules 1, 2 and 8 |
| **f.** Bob's first valid request after Alice's two-entry run | Sync at cut 2 with Bob's genesis chain/frontier 0, two Alice images and zero outcomes. Bob can replay a matching global write ID at his fresh number 1 and receives reason 5 for a conflicting reuse | Same | Required by Rules 1, 6 and 8 |
| Poll at the current cut with unacknowledged written outcomes; then ACK and explicitly replay one | Sync includes each written outcome's current image even at that base. After ACK and reopen, replay includes only the requested outcome and its image | Same | The server was wrong by the text |

### The server was wrong by the text

1. **Rule 8, written outcomes owed images at the current base.** The
   sentence is “The write bit must be set when the decision changed
   the key's image and may be set when it did not; when it is set the
   reply carries that key's image.” The old ledger stored an image key
   only for reused write IDs. The cost sample's poll at base 3
   returned cut/frontier 3, image count `0000` and outcomes
   `0003 0000000000000001 02 0000000000000002 02 0000000000000003 02`.
   The judge rejected outcome 1 without image `n`. The two-key
   restart regression independently captured the following rejection.
   The ledger now retains the key for every written verdict. Reply
   construction reads those keys at the pinned cut and unions them
   with the changed keys before encoding, including on acknowledged
   replay.

   ```text
   # Request, base 2, ACK 0, run count 0
   01 0000000000000007 01010101010101010101010101010101
   0000000000000002 0000000000000000 0000
   # Rejected reply, base 2, cut 2, frontier 2
   0200 0000000000000007 01010101010101010101010101010101
   0000000000000002 0000000000000002 0000000000000002
   798d4f140d92e2ab701a293305fac8ea74cbc66f4360723e7252a7634eb1c071
   0000 0002 0000000000000001 02 0000000000000002 02
   ```

2. **Rule 7, successful no-row operations by the other writer still
   advance the cut.** The sentence is “A change that is not refused
   advances the cut, even when it changes no row.” After
   `Other(Remove("absent"))`, the old reply still served cut 0. The
   judge rejected it because revision 1 required cut ≥1. The success
   now advances the clock in the same SQLite transaction. The change
   set records a key only when the program reports a write.

   ```text
   # Request, base 0, ACK 0, run count 0
   01 0000000000000007 01010101010101010101010101010101
   0000000000000000 0000000000000000 0000
   # Rejected reply, base 0, cut 0, frontier 0
   0200 0000000000000007 01010101010101010101010101010101
   0000000000000000 0000000000000000 0000000000000000
   6694f08acb8e7e3047045ed75c7de4d5db0ae515681eb45eceb9dc5477784e0d
   0000 0000
   ```

### The reference requires a choice the text leaves open

The judge accepted every final server answer. It also pins two choices
where the contract permits competing readings. It requires mismatch
for decided request variant 0 and reason 1 for a typed other-writer
add with a 4,097-byte title. The server makes those same choices. See
the overlap between Rules 3 and 6–7 below.

### The text did not decide

1. **Fault precedence within a run.** Rule 3 says “If it is above the
   frontier plus one, or the numbers are not consecutive, the reply is
   a gap.” For digest, chain and recorded-proof checks it also says
   “Any failure is a chain mismatch.” In decided variant 0, the first
   number changes from `0000000000000001` to `0000000000000002`.
   The second is also number 2. A whole-run numbering check would
   produce reply tag `01`. Checking the first entry against recorded
   number 2 before moving to the next entry produces tag `02`.
   The server and judge take the second reading. The reply leaves
   the ledger and ACK untouched either way.
2. **A latest cut versus a previously served cut.** Rule 2 says
   “A request whose base is above the latest cut” is refused, and “A
   cut names one snapshot.” It allows the server to choose cut spacing.
   The text supplies no rule for inputs between cut labels or
   intermediate decision numbers in one physical commit. One reading
   is that only labels pinned to individually servable snapshots are
   valid. Another is that all in-range bases can be used as lower
   bounds, even in the middle of an atomic run. The server uses
   consecutive cuts and the second reading. It accepts a base equal
   to an unserved committed cut and refuses a base over the actual
   head. The judge pins a revision's cut when served and otherwise
   checks what its observed cuts imply.
3. **Typed other-writer payload bounds.** Rule 7 says “otherwise its
   refusal reasons are those of rule 6.” A typed add of ID `78` and
   title `74` repeated 4,097 times has no operation envelope. If the
   Packets table's 4,096-byte field cap applies to that call as well,
   reason 4 is possible. If the cap is specific to packet decoding,
   the typed edit goes to the title rule and gets reason 1. The real
   entry and the judge take the second reading. A serialized payload
   of that shape is tested separately and receives reason 4.
4. **H3 restore signal.** Rule 1 requires wrong peer for the old
   incarnation, and the Packets section has no replacement frame.
   The test-only operator restore reports cut 2 lost and reruns the
   reference under incarnation 8 for the restored row. A
   client-visible loss announcement or reconcile handshake has no
   encoding in v1.
5. The packet-level ordering and text interpretations recorded in
   Part 1 agree with the reference. The SQLite fixture inherits
   signed-64-bit counter storage, so exhaustion is outside these
   histories. WIRE v1 gives fields unsigned widths and no explicit
   exhaustion behavior.

## Scope and verification

The test ledger schema now calls its former repeated-write key column
`image_key` and fills it for original writes as well. These are
disposable test stores. The suite exercises restart and stopped
restore with the current schema. It does not migrate a numbered
scratch store from the first pass. No source under `snapback6/` was
edited beyond the merge. Client-side stimulus and a restore handshake
are outside the server histories. No phone, browser, external service
or database service was used.

The full numbered filter passed **20 tests, 1 ignored** in **3.65 s**
of test execution on the final warm run (**3.77 s** command wall time).
The earlier run with incremental compilation took **19.44 s**. The
ignored case prepares the separate HTTP fixtures.

The ordinary default-feature CLI build succeeded. Its normal Cargo
dependency tree contains no Notes judge, client or walk, and the
binary contains none of the numbered SQLite table names, wire hash
domains or test-profile marker. Those markers are present in the
numbered test binary. The entry and SQLite ledger declarations both
use `cfg(all(test, unix))`.

The stopped-store preparation passed **1 test**. The routed comparison
passed **1 test**, comparing status, selected headers and exact bodies
for five calls per store: schema, snapshot sync, stream sync, mutation,
and its replay. The existing HTTP control command passed **17 tests**
in **0.89 s** with the separately exercised byte comparison ignored
by default. This covers the sync generation and acquisition module,
both serialization controls, both SQLite receipt replay controls,
NUL write-ID refusal, and queued mutation ordering. Each listener
bound to loopback and the fixture closed it on drop.

`./ref-check --verbose` passed with 0 errors and 0 unchecked references.
The package-only format check reported existing drift in 488 files.
It reported zero differences in the numbered entry or its SQLite
adapter. `git diff --check` passed.

## Commands and commits

All Cargo runs used at most eight build jobs, Cargo offline mode, and
the workspace's packaged SQLite flags. Commands run from the worktree
root.

```sh
export CARGO_BUILD_JOBS=8 CARGO_NET_OFFLINE=true
export CARGO_PROFILE_TEST_DEBUG=0 CARGO_PROFILE_DEV_DEBUG=0
export LIBSQLITE3_FLAGS="-DHAVE_FDATASYNC=1 -USQLITE_ENABLE_MEMORY_MANAGEMENT -DSQLITE_DEFAULT_MEMSTATUS=0"

cargo test --offline --locked --manifest-path snapback4/Cargo.toml -p snapback4-core --lib h1_numbered
cargo test --offline --locked --manifest-path snapback4/Cargo.toml -p snapback4-core --lib h2_numbered
cargo test --offline --locked --manifest-path snapback4/Cargo.toml -p snapback4-core --lib h3_numbered
cargo test --offline --locked --manifest-path snapback4/Cargo.toml -p snapback4-core --lib numbered
cargo fmt --manifest-path snapback4/Cargo.toml -p snapback4-core --check
./ref-check --verbose

cargo build --offline --locked --manifest-path snapback4/Cargo.toml -p snapback4 --bin snapback4
cargo tree --offline --locked --manifest-path snapback4/Cargo.toml -p snapback4 -e normal
LC_ALL=C strings -a snapback4/target/debug/snapback4
LC_ALL=C strings -a snapback4/target/debug/deps/snapback4_core-30f1aee659d499c4
# Search the tree for notes-(reference|core|walk), and the two binaries' strings
# for _road1_|road1/(chain|submission|write)|numbered test profile.

export SB6REAL1_LEGACY_FIXTURE
SB6REAL1_LEGACY_FIXTURE=$(mktemp -d "$PWD/snapback4/target/notes-legacy.XXXXXX")
cargo test --offline --locked --manifest-path snapback4/Cargo.toml -p snapback4-core --lib \
  prepare_numbered_legacy_http_fixtures -- --ignored --test-threads=1
cargo test --offline --locked --manifest-path snapback4/Cargo.toml -p snapback4 --bin snapback4 \
  numbered_opt_in_preserves_legacy_route_bytes -- --ignored --test-threads=1
cargo test --offline --locked --manifest-path snapback4/Cargo.toml -p snapback4 --bin snapback4 -- --test-threads=1 \
  serve::tests::sync_generation_tests \
  sync_snapshot_encoding_preserves_plain_values_and_explicit_nulls \
  sync_stream_encoding_preserves_sequences_scopes_and_empty_groups \
  rt3b_historical_replay_sqlite rt3b_replay_and_concurrent_copies_sqlite \
  http_mutation_nul_id_is_refused_without_a_receipt_or_commit \
  queued_http_mutations_keep_receipts_order_and_progress_with_reads_and_ephemeral
```

- `2da4524562` — merge `sb6/road`.
- `400eb4c4f2` — independent packet codec and H1–H3 against the third-pass judge.
- `e8ca9f4765` — request stimuli, envelope bounds, restart histories and the two server fixes.
- Record the numbered server verification — ordinary build and HTTP results.
