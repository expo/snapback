# sb6real1 — the real SQLite server behind Notes wire v1

## Part 1 — before implementation

Work started at 03:15 CET on 2026-11-30 from `d236b2e191`. This plan was
recorded before source changes.

1. **Atomic write.** Yes, with new ledger storage. The existing
   `AnyStore::transaction` / SQLite `Store::transaction` opens a fenced
   `BEGIN IMMEDIATE`. `Committer::execute` and `mutation::program_attempt`
   can run each program against that same `AnyTx`, with one ordinary
   savepoint-scoped program member per fresh number and one physical
   `AnyTx::commit` for the run. Existing mutation code writes managed rows,
   commit/log events and the outbox. Add SQLite-owned decision, installation,
   write-id, and cut/change records to the same transaction. The legacy
   `_ops` receipt has neither the sequence/chain nor this wire's binding.
   Do an exact response-envelope check before commit so a bounds refusal
   rolls back the run as well. The existing `ProgramRelease` test fault runs
   after evaluation writes the row and before the program savepoint releases.
2. **One read snapshot.** Yes. `AnyStore::read_transaction` / SQLite
   `Store::read_transaction` gives a `ReadSnapshot` pinned by the activation
   identity read. It holds the same SQLite snapshot for images, protocol cut,
   frontier, chain and outcomes. `Engine::reader` gives a detached WAL reader.
   Use a rendezvous after materializing images and before reading the frontier,
   following the `certified_stream_at` interleave witness. A sending response
   can materialize against its own writer transaction and expose only after
   commit. An empty read can use the detached reader. H2 will force an ordinary
   other-writer edit and a numbered installation send during that read.
3. **Entry and operations.** Use the existing Rust engine in process. The
   numbered byte entry is compiled only for tests. It reuses the v1 codec
   and leaves HTTP admission and encoding untouched. The fixture's managed
   public Notes table and four Quarry mutations are compiled and installed by
   the usual engine. Add inserts an empty-body note, replace sets the title,
   remove deletes the row, and append concatenates text in the interpreter.
   A trusted adapter supplies UTF-8 byte lengths, since Quarry text bounds
   and `len` count characters. The program checks title length first (1),
   then checks existence for replace/append (2) or absence for add (3).
   Remove of an absent note succeeds without a row write. Append checks the
   resulting byte count (6) while holding the writer.
   A hash-valid envelope whose edit cannot decode becomes a durable refusal
   (4) before program dispatch. The ledger checks global write ID and digest
   under the same writer and decides conflicts (5) before interpreting an edit.
   It reuses the stored verdict on an exact write-id match. The v1 note key
   needs a unique text column because some wire IDs exceed engine ID bounds.
   Wire text can include controls Quarry rejects, so the binding escapes
   those values. Ordinary text stays readable by the legacy path.
4. **Incarnation custody.** The operating guide's “Stopped backup and
   isolated restore” copies the stopped deployment with `cp -a`. That
   includes SQLite and its sidecars, assets, release metadata, and the
   optional supervised completion ledger. It can lose exposed decisions
   made after the copy. The test profile will require an operator-owned
   file outside both the deployment and its backups, with the incarnation,
   store identity and a cut witness written durably before reply exposure.
   An ordinary start checks that witness. An explicit stopped restore
   validates the copied store, advances the incarnation outside the copy
   and reports any known lost suffix. It must fence old-incarnation sends
   before evaluating or changing acknowledgement state. This profile
   exercises the explicit committed-data-loss branch of LLP 3000.043 §4.
   The stopped copy supplies no archive from which to recover the suffix.
5. **Order and first failing checks.** H1 first. Send add, replace and
   append together and require frontier 3 and the final image on the first
   reply. Then replay, gap and divergent number 2, measure that the DB did
   not change, and fault after a row write before commit and reopen. H2
   next. Require a pre-writer image and the pre-writer header after the writer
   has committed inside the reader rendezvous. A follow-up must see the
   entire new state. H3 last. Require a raw stopped copy at an older cut to
   refuse startup with the current external witness. Run the explicit restore
   and check old-peer fencing and the new incarnation. Run existing tests and
   the legacy bytes/corpus/device controls, including a route comparison.
6. **Reach within three hours.** H1 and H2 are feasible without changing the
   transaction model. H3's storage and fencing are feasible. The full H3
   requirement to judge a new-incarnation reply with this reference is
   impossible as written. The unchanged reference immediately requires
   `WrongPeer` for an incarnation mismatch and rejects any packet in its
   place. Wire v1 has no incarnation-change or data-loss indicator, and
   its client rejects a peer change. The H3 witness will preserve the judge's
   verdict, test the compatible old-peer refusal, and document the missing
   reply and restore handshake. A conforming transition reply is blocked.

## History results

### H1 — ordered, atomic and at most once

Passed both H1 tests. The preupdate hook saw two tentative Notes row
writes and one inserted decision before the engine's existing
`ProgramRelease` fault stopped the second program. After closing and
reopening SQLite, the note, decisions, write IDs, change records and
frontier were absent or zero. The reference judged the following poll,
the three-operation retry, its exact replay, the gap and the divergent
number 2. SQLite's total-change counter stayed constant across replay,
gap and mismatch. A second judged history exercises all six refusal
codes, exact-byte Unicode bounds, a 128-byte ID containing NUL, an
absent remove, and acknowledged replay after reopen.

```sh
CARGO_BUILD_JOBS=8 cargo test --offline --locked --manifest-path snapback4/Cargo.toml -p snapback4-core --lib h1_numbered
```

### H2 — one SQLite snapshot across both interleavings

Passed. A detached engine reader holds a SQLite read transaction open
after reading the image. A second writer first replaces the title through
`other`. In a separate interleaving installation B commits a numbered
append while B's reader is pinned. The reference judged each reply in
snapshot order. The first reader kept cut 1 and the earlier title. The
second kept cut 2, the empty body, B's genesis chain and frontier zero.
Follow-up replies contained the matching new image, cut and frontier.

```sh
CARGO_BUILD_JOBS=8 cargo test --offline --locked --manifest-path snapback4/Cargo.toml -p snapback4-core --lib h2_numbered
```

### H3 — stopped restore and old-peer fence

The storage and fencing test passes. It delivers decisions 1 and 2 through
the unchanged reference, with the documented stopped `cp -a` deployment
copy taken between them. The raw restored copy stops at cut 1 and refuses
to open against the external record of exposure through cut 2. The explicit
restore updates the incarnation from 7 to 8 and reports cut 2 as lost.
Reopening then refuses the old request with the reference's `WrongPeer`
and writes no rows. The reference rejects a hypothetical v1 packet carrying
incarnation 8 in reply to that request. A freshly registered installation
under incarnation 8 gets the saved image from cut 1. The test reconstructs
the new reference session's initial row from the judged backup history
because the frozen reference has no restore action.

```sh
CARGO_BUILD_JOBS=8 cargo test --offline --locked --manifest-path snapback4/Cargo.toml -p snapback4-core --lib h3_numbered
```

The operator keeps `notes-incarnation.json` and its separate `.lock` file
in an operator directory outside the deployment and every backup copy.
The record binds the active database's canonical path and inode to its
store ID, incarnation, and greatest exposed cut. The test profile reserves
that record's lock for the lifetime of the server and its detached readers.
It writes a new record through a temporary file, syncs the file, renames it
and syncs the directory before a reply can expose a higher cut.

Stop all writers and readers, then use the documented `cp -a` procedure
to copy the deployment to backup and the backup to a new isolated path.
Retain the original external record. With the old deployment and restored
copy both stopped, run the test-only `Custody::restore_stopped` against the
restored database and the original record. It checks store lineage, reports
the missing range of exposed cuts, and atomically binds a new incarnation
to the restored file. Open the restored path with that same external record.
No released command or route invokes this procedure.

## Contract findings

1. An old-incarnation request cannot receive a new-incarnation reply
   through the unchanged reference. It requires `WrongPeer`, and the
   client rejects a different peer. V1 has no restore discriminator,
   committed-data-loss status, or handshake to reconcile a positive
   restored frontier with the incarnation-derived genesis. H3 has a
   server-side fence and operator receipt. The requested client-visible
   transition remains blocked.
2. The documented stopped backup cannot retain a post-copy exposed decision.
   The external witness detects the missing suffix and the test restore
   reports loss. Recovering that suffix would require a durable recovery
   source that includes its effects and outcome before exposure.
3. The reference's injected `BetweenDecisions` turn persists a decided
   prefix. H1 requires the whole physical transaction to roll back when it
   stops mid-run. The H1 test uses the reference's zero-durable-progress
   interruption and separately proves the actual SQLite stop happened after
   two tentative row writes. The distinction needs a physical-commit event
   in any shared fault schedule.
4. The reference recognizes only bases previously labeled by a reply.
   The stub accepts an in-range base. V1 does not specify whether an
   unissued in-range number is a valid base. The real fixture bounds bases
   by the served head and H1–H3 use only zero and issued cuts. There can be
   intermediate decision numbers within a physical commit at which no
   response snapshot existed.
5. The refusal table lists “missing note” without specifying which edits
   get it. The reference treats a missing remove as accepted without a
   write and treats replace/append on absence as missing-note refusals.
   The real program follows those semantics.
6. Quarry text and Notes v1 use different length units and string domains.
   The adapter derives byte lengths and escapes wire text controls and the
   escape marker. The program checks the lengths and uses a unique text
   key to avoid the engine row-ID bound. The test store keeps safe text
   unescaped.
7. V1 carries no program generation, authenticated installation binding,
   or bounded partition replacement. The fixed, public Notes schema and
   explicit registration keep those questions outside this test profile.
   The numbered write-ID namespace and legacy receipts are independent.
8. SQLite stores the prototype's cuts and numbers as nonnegative signed
   integers. It refuses exhaustion at that boundary. V1 uses unsigned
   64-bit words and leaves the maximum usable counter unspecified.

## Cost and coverage

Ordinary builds compile out the numbered entry and its SQLite adapter.
The disabled path adds zero bytes and executes zero statements. The
enabled, file-backed fixture used the existing SQLite statement trace
and `dbstat` after three decisions on one note.

| Exchange | SQLite statement events |
| --- | ---: |
| Add, replace and append in one send | 77 |
| Replay the same three-number send | 14 |
| Read one changed image | 11 |
| Read at the head | 10 |

The counts include transaction and existing interpreter activity. The
new decision B-tree held 322 payload bytes and the write-ID B-tree held
159, or 107.3 and 53.0 bytes per record respectively, for **160.3 bytes of SQLite record payload per fresh decision and
write ID** in this run. Each of the six new B-trees occupied one 4 KiB
page, for 24 KiB allocated, excluding SQLite catalog and WAL space.
Repeated write IDs reuse their original record and can retain an image
key in the per-number decision. The external record writes and syncs
once when a response first exposes a higher cut. Polling an already
exposed cut adds no sidecar I/O.

```sh
cd snapback4
CARGO_BUILD_JOBS=8 CARGO_PROFILE_TEST_DEBUG=0 CARGO_PROFILE_DEV_DEBUG=0 cargo test --offline --locked -p snapback4-core --lib numbered_cost_sample -- --nocapture
```

Coverage stops at the test-only public Notes schema and SQLite. It does
not include a release migration, projection of concurrent legacy HTTP
writes into a numbered cut, general authorization, uploads, pagination,
device transport, Postgres, physical power loss, or recovery of an exposed
suffix from an archive. ACKs stop emitting acknowledged outcomes while
retaining their small proof and verdict rows. The opt-in ledger starts
empty, without a backfill of existing notes or legacy receipts.

## Legacy and repository checks

The deterministic HTTP comparison passed. It creates two stopped stores
from the same empty deployment and holds the viewer, clock, store ID,
release and row ID fixed. The judged numbered entry writes the note on
one side and the ordinary engine mutation writes it on the other.
The actual HTTP router serves each stopped store in turn on its own
loopback listener. The test checks status, selected headers and exact
response bytes for `/schema`, snapshot and streaming `/sync`, and
`/m/replaceTitle` on both its first call and replay. Both sync modes
also assert that the legacy client can see the note written by the
numbered entry.

```sh
cd snapback4
export CARGO_BUILD_JOBS=8 CARGO_PROFILE_TEST_DEBUG=0 CARGO_PROFILE_DEV_DEBUG=0
mkdir -p target
export SB6REAL1_LEGACY_FIXTURE
SB6REAL1_LEGACY_FIXTURE=$(mktemp -d "$PWD/target/notes-legacy.XXXXXX")
cargo test --offline --locked -p snapback4-core --lib prepare_numbered_legacy_http_fixtures -- --ignored
cargo test --offline --locked -p snapback4 --bin snapback4 numbered_opt_in_preserves_legacy_route_bytes -- --ignored --test-threads=1
```

Thirteen existing HTTP controls passed, including both serialization
byte tests, detached sync, four stale-generation cases, generation
discovery, packed acquisition, historical and concurrent receipt replay,
NUL write-ID refusal, and queued committer ordering. All three history
filters also passed individually with the Snapback 4 workspace's SQLite
build settings. The combined HTTP run passed 17 tests, including all
11 default tests in the touched sync module.
The complete `snapback4-core` suite passed, including 846 unit tests,
the 20 corpus tests, both stream-receipt controls, and the serial,
duplicate-ID and unknown-commit tests. The in-process device
differential passed all 15 tests. The `notes-walk` suite passed 17
tests with four default ignores. It includes its existing process
witnesses, which record their own child PIDs before stopping them.

```sh
cd snapback4
export CARGO_BUILD_JOBS=8 CARGO_PROFILE_TEST_DEBUG=0 CARGO_PROFILE_DEV_DEBUG=0
cargo test --offline --locked -p snapback4-core --no-fail-fast
cargo test --offline --locked -p snapback4-difftest --test devices
cargo test --offline --locked -p snapback4 --bin snapback4 -- --test-threads=1 \
  serve::tests::sync_generation_tests \
  sync_snapshot_encoding_preserves_plain_values_and_explicit_nulls \
  sync_stream_encoding_preserves_sequences_scopes_and_empty_groups \
  rt3b_historical_replay_sqlite rt3b_replay_and_concurrent_copies_sqlite \
  http_mutation_nul_id_is_refused_without_a_receipt_or_commit \
  queued_http_mutations_keep_receipts_order_and_progress_with_reads_and_ephemeral
cd ../snapback6
cargo test --offline --locked -p notes-walk
```

The `notes-walk` package format check and scoped rustfmt check passed.
The package-wide Snapback 4 formatting command reported drift on 864
paths, including unchanged files. The exact starting revision's
`snapback4-core/examples/adoption_pause.rs` independently fails
rustfmt. The largest changed source file is 434 lines.
`./ref-check --verbose` passed.

Strict all-target Clippy passed for `notes-walk`. The Snapback 4 core
and CLI commands exited 101 on inherited warnings, beginning with
`snapback4-lang/src/release_changes.rs:57` and, for the CLI,
additional diagnostics in unchanged core sources. Both strict
commands were run with `-D warnings`. An all-targets supplemental run
with `--cap-lints=warn` completed without diagnostics in the new
numbered modules or the shared Doors declarations. The numbered
history tests also passed after registering the old installation in
the H3 oracle, which isolates incarnation mismatch from unknown-peer
admission.

```sh
# From the worktree root
cargo fmt --manifest-path snapback4/Cargo.toml -p snapback4-core -p snapback4 --check
cargo fmt --manifest-path snapback6/Cargo.toml -p notes-walk --check
cd snapback4
export CARGO_BUILD_JOBS=8 CARGO_PROFILE_TEST_DEBUG=0 CARGO_PROFILE_DEV_DEBUG=0
cargo clippy --offline --locked -p snapback4-core --all-targets -- -D warnings
cargo clippy --offline --locked -p snapback4 --all-targets -- -D warnings
RUSTFLAGS=--cap-lints=warn cargo clippy --offline --locked -p snapback4-core -p snapback4 --all-targets
cd ../snapback6
cargo clippy --offline --locked -p notes-walk --all-targets -- -D warnings
```

The HTTP tests above cover the touched sync module and named legacy
controls. Other CLI suites that spawn processes or exercise device,
browser or external-service paths were outside this run.

## Commits

- `bec50e7dcb` — H1.
- `f719fc1059` — H2.
- `b33e64a86f` — H3 storage and fencing.
- `70c10f9f73` — SQLite cost sample and comparison store preparation.
- `2edaa2db76` — routed legacy byte comparison.
- `49212ab739` — H3 retest and repository results.
- Record final verification for the numbered Notes lane — final report.
