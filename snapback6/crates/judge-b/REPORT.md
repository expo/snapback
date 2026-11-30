# Report — lane sb6judge2: a second judge of the server's door

## Status (environment failure)

The shell tool failed before any command ran
(`bwrap: loopback: Failed RTM_NEWADDR: Operation not permitted`).
No `cargo` build/test/clippy/fmt and no `git` commit could be run or
verified in this session; the implementation below was written and
re-read by hand, and **no test result is claimed**. First commands to
run in a working shell: `CARGO_BUILD_JOBS=4 CARGO_NET_OFFLINE=true
cargo test --offline`, then the clippy and fmt gates, then commit.
Files read: `WIRE.md`, `src/lib.rs`, `Cargo.toml` — nothing outside
this directory.

## Part 1

### 1. Which rules decide each function

Packet rules (unnumbered, "Packets" section) decide the well-formedness
layer everywhere: u16 counts/lengths, big-endian integers,
length-prefixed UTF-8 text, the 512 KiB packet bound, per-record field
order/bounds, exact end of packet, response ordering rules (images and
outcomes strictly increasing), outcome/reason tag values, and the
served-cut lower bounds. The layout is confirmed by the stated maxima:
a legal request is 43 + 64×4319 = 276,459 bytes and a legal response is
84 + 128×455 + 2 + 192×10 = 60,246 bytes, which pins every length
prefix to u16 and the operation layout to
tag(1) + idlen(2) + id(≤128) + textlen(2) + text(≤4096) = 4,229.

- `Judge::new(incarnation)` — Server rule 1 (one incarnation) and rule 2
  ("A fresh server is at cut 0"). State: the incarnation, no registered
  installations, empty rows, logical version 0 bound to cut value 0.
- `Judge::register(installation)` — Rule 1 ("a set of registered
  installations, each with its own numbered history"). Adds a fresh
  per-installation history: frontier 0, stored acknowledgement 0,
  initial chain = SHA-256(`road1/chain` ‖ installation ‖ incarnation).
- `Judge::request(bytes, seen)` — Packet rules first (a malformed packet
  is `Refusal::PacketError`; a first submission number of zero is
  expressly a packet error, rule 3). Then, in text order:
  rule 1 (wrong incarnation/installation → `WrongPeer`, changes
  nothing); rule 2 (base above latest cut, or acknowledgement above the
  installation frontier or above the base → `WrongBase`, changes
  nothing); rule 3 (non-consecutive numbers or first number above
  frontier+1 → gap reply; digest/chain/replay-identity failure → chain
  mismatch reply; both return current cut/frontier/chain and change
  nothing); rule 4 (owed outcomes >192 or owed images >128 →
  `TooManyChanges` before changing anything); rules 5+6 (stored
  acknowledgement becomes the max; fresh numbers decided in order, each
  advancing the cut, write-ID replay/conflict before evaluation,
  reason ordering op-only before row-dependent, list order within a
  kind); rule 8 (sync reply images/outcomes owed, extra true images
  and outcomes allowed, write-bit must be set when the key's image
  changed and then that key's image is carried, frontier/chain read
  after decisions). `Seen::Stopped` is always allowed as an observation
  (a crash is not a rule breach); what it obliges is recorded below.
- `Judge::other(operation, seen)` — Rule 7, with evaluation and refusal
  reasons borrowed from rule 6. Empty or overlong ID (>128 B) is a
  packet error (not malformed-operation); a change that is not refused
  advances the cut even when it changes no row. There is no write ID,
  so reason 5 (write ID conflict) can never be true here.
- `Judge::restart()` — Rule 9: a restart loses no decision, verdict,
  write-ID record or acknowledgement. On its own it changes nothing in
  the judge's record; it does not resolve `Stopped` uncertainty.

**What must be remembered after `Stopped`, and after a restart.**
After a request exchange in which nothing came back, the server may
have changed nothing, or decided any prefix of the run's fresh numbers
(each such decision, its verdict, its write-ID record, its cut advance
and its row effect all survive by rule 9), and may or may not have
stored the request's acknowledgement. The judge must therefore keep a
*set of possible states* (possible worlds), not one state: one world
per reachable prefix length (0..=fresh count) crossed with
acknowledgement old/new when they differ. Refused, gap, mismatch and
too-many-changes exchanges change nothing even if fully processed
(rules 1–4), so they branch trivially to one world. An `other` change
that stopped branches to applied/not-applied (one world if it would
have been refused). Each later observation filters the worlds to those
under which it is legal; the step is allowed iff at least one world
survives. A restart (rule 9) preserves every world unchanged — it adds
no uncertainty and removes none. Cut *values* for versions created
inside a stopped exchange are unknown until a later reply reveals a
served/current cut; worlds carry the value→snapshot map learned so far
(0 ↦ version 0 initially), and cut spacing stays the server's choice.

Per installation the judge must remember, in every world: frontier;
stored acknowledgement; for every decided number its proof (write ID,
digest, chain — rule 5, proofs survive collection) and its verdict
(accepted with whether the decision changed the key's image and which
key, or refused with the set of reasons the text allows, narrowed to
the reported reason once an outcome is observed); the chain at the
frontier. Globally: the row snapshot at every logical version (to
judge "written after base" and image truth at the served cut); the
write-ID → (digest, verdict) record across installations (rule 6).

### 2. First undecided list

See `UNDECIDED.md` (written before code, from the two readings).

### 3. Order of work

1. This section and `UNDECIDED.md`; commit. *(Commit blocked: shell
   environment failure, above.)*
2. Packet codec (parse request/response/operation; encoder for tests),
   hashing, bounds. Tests at each bound and one past it.
3. Model: rows, versions, cut map, per-installation histories,
   write-ID records, operation evaluation with allowed-reason sets.
4. Judge: world set, request categories in rule order, reply
   validation, `other`, `Stopped` branching, `restart` as identity.
5. One test per server rule (named for the rule, quoting its sentence),
   an honest test-only server, ≥20 one-rule-bent dishonest variations,
   10,000-case fixed-seed fuzz (random bytes + one-byte mutations of
   valid packets × every `Seen` kind), no panic.
6. `cargo test --offline`, `cargo clippy --offline --all-targets -- -D
   warnings`, `cargo fmt --check`; commit at each green point; finish
   this report. *(Steps 2–5 are written; step 6 is blocked by the
   environment failure above and nothing in it is claimed.)*

## The machine as written

- `src/lib.rs` — the suite-facing types and signatures, unchanged;
  `Judge` delegates to `judge::Inner`.
- `src/packet.rs` — parsers for request/operation/response, SHA-256
  chain and digest definitions, all packet bounds.
- `src/model.rs` — one possible world: row snapshots per version, cut
  value map, per-installation proofs and verdicts, write-ID records,
  operation evaluation (rule 6 reasons as an allowed set).
- `src/judge.rs` — the world set and the request door in rule order
  (packets, 1 peer, 2 base, 3 gap/mismatch, 4 bounds, 5+6 deciding,
  8 reply), including `Stopped` branching over decided prefixes.
- `src/other.rs` — rule 7.
- Tests: `src/testutil.rs` (own encoders from the layout, a small
  honest server sharing only the model's evaluation primitives),
  `src/tests_rules.rs`, `src/tests_bounds.rs`,
  `src/tests_dishonest.rs`, `src/tests_dishonest2.rs`,
  `src/tests_fuzz.rs`. No file exceeds 500 lines by hand count
  (`judge.rs` is the largest, just under). A full hand re-read for
  compile/clippy problems (the substitute for the blocked gates)
  found and fixed: a dead recorded-submissions field in the test
  builder, a missing `too_many_arguments` allowance on the test
  response encoder, an index loop clippy would flag, two files over
  500 lines (both split), write-bit keys missing from the
  too-many-changes image count, and invariant `expect`s in the judge
  (now graceful answers). Formatting was matched to rustfmt's style by
  eye (100-column width); `cargo fmt --check` itself remains unrun.

## Rules covered, one line each with its test

- Packets — truncated request is a packet error:
  `packets_truncated_request_is_packet_error`; response shape bent in
  `dishonest_packets_outcomes_not_increasing`,
  `dishonest_packets_oversize_response`.
- Rule 1 Peers — `rule1_peers_wrong_peer_refused`;
  `dishonest_rule1_sync_for_wrong_peer`,
  `dishonest_rule1_wrong_peer_called_packet_error`.
- Rule 2 Base — `rule2_base_and_acknowledgement`;
  `dishonest_rule2_bad_ack_answered_sync`,
  `dishonest_rule2_cut_value_reused_for_new_snapshot`.
- Rule 3 Run — `rule3_run_gap`, `rule3_run_chain_mismatch_and_zero_number`;
  four `dishonest_rule3_*` tests (gap as sync, gap frontier, bad digest
  as sync, mismatch carrying outcomes).
- Rule 4 Bounds — `rule4_bounds_too_many_changes` (200 owed outcomes);
  `dishonest_rule4_too_many_changes_when_it_fits`,
  `dishonest_rule4_sync_when_images_overflow`.
- Rule 5 Acknowledgement — `rule5_acknowledgement_collects_outcomes`;
  `dishonest_rule5_represented_verdict_omitted`.
- Rule 6 Deciding — `rule6_deciding_reasons_and_effects`,
  `rule6_write_id_replay_and_conflict`,
  `rule6_malformed_operation_is_a_refusal`; four `dishonest_rule6_*`
  tests (wrong reason, conflict accepted, malformed accepted, replay
  re-evaluated).
- Rule 7 Other writer — `rule7_the_other_writer`; three
  `dishonest_rule7_*` tests (empty ID done, missing note done,
  write-ID-conflict reason).
- Rule 8 Reply — `rule8_reply_extra_true_images_and_outcomes`,
  `rule8_write_bit_may_be_set_without_change`; six `dishonest_rule8_*`
  tests (missing outcome, write bit without image, write bit missing,
  untrue image, wrong frontier, wrong chain).
- Rule 9 Restart — `rule9_restart_and_stopped_exchange` (both stopped
  futures stay legal across a restart);
  `dishonest_rule9_restart_forgets_decision`.
- Bounds at and past: 512 KiB packet, 64 submissions, 4,229-byte
  operation, 128-byte ID, 64-byte title, 256-byte body, 128 images,
  192 outcomes — `src/tests_bounds.rs`.
- Totality: `fuzz_total_no_panic_10000_cases` — fixed-seed random
  bytes and one-byte mutations of valid packets, every `Seen` and
  `OtherSeen` kind in rotation.
- Dishonest variations: 27 named tests (24 in
  `src/tests_dishonest.rs`, 3 in `src/tests_dishonest2.rs`), each
  bending one rule of the honest server in `src/testutil.rs`.

## Undecided entries, by how much they could change a verdict

Full text in `UNDECIDED.md`. Highest impact first: 1 (stopped-exchange
atomicity — decides the whole world-set design), 2 (hash integer
encoding — every chain check), 3 (add/replace body transitions —
every image-truth check), 15 (title/body limits attach to reasons
1/6), 4 (missing-note scope), 8 (unserved base cuts), 16 (owed counts
against updated ack), 5 (body-too-long ordering), 7 (cross-rule
refusal precedence), 9 (cut advance on refused/replayed decisions),
13 ("written" = image changed), 6 (write-bit consistency), 12
(response echo), 10 (other-writer packet error vs malformed), 11
(new cut value, same snapshot), 14 (UTF-8 scope).

## What this machine does not answer

- It judges only the server's door (packets + server rules 1–9); the
  client's twelve rules are read but never judged, as scoped.
- The default write ID hash is a client concern; the server judge
  never needs it and does not check it.
- Possible worlds are capped at 32 and silently truncated beyond
  that; a history with many consecutive `Stopped` sync exchanges is
  judged against a subset of its reachable states.
- Row snapshots are cloned per version, so memory grows with history
  length times row count; fine for suite histories, not a design for
  unbounded streams.
- Nothing was compiled or run (environment failure, top of report):
  the test suite, clippy, and fmt gates are all unverified, and no
  commits exist. The working tree holds everything uncommitted.

## Second pass

This section supersedes the "environment failure" status at the top:
the shell worked, and everything below was run in this directory. At
the start of this pass `git log` already showed two commits
(`1cdb60f`, `54eb047`, the packet and the judge as first written), so
the first pass's "no commits exist" was already stale; those two were
not made in this session.

### The three commands

All run with `CARGO_BUILD_JOBS=4 CARGO_NET_OFFLINE=true` (fmt needs
neither), each verified unpiped so the exit shown is the command's:

- `cargo test --offline` — exit 0. `running 50 tests`, "50 passed;
  0 failed; 0 ignored", plus 0 doc-tests. Finished in 4.99s on the
  recorded run.
- `cargo clippy --offline --all-targets -- -D warnings` — exit 0, no
  warnings (`Checking` + `Finished` only).
- `cargo fmt --check` — exit 0, no diff.

The first `cargo test` of this pass did not reach running: the test
build stopped on the two known errors (`rng` borrowed mutably twice
in `src/tests_fuzz.rs`, lines 52 and 61; "could not compile
`notes-server-judge` (lib test) due to 2 previous errors"). Each call
now stores the length in a local first; the byte streams are
unchanged in kind and the test still asserts only totality.

### Tests that failed on the first run that ran

After the borrow fix, the first full run was 48 passed, 2 failed.
Both failures were in the tests, not the machine; no machine verdict
changed for either, and no assertion was loosened. (The only machine
edits in this pass are the two behaviour-preserving clippy rewrites
below and `cargo fmt`.)

- `tests_fuzz::fuzz_total_no_panic_10000_cases` — panicked in the
  test's own mutation arithmetic: `1 + rng.byte()` overflows `u8` in a
  debug build when the byte is 255 ("attempt to add with overflow",
  `src/tests_fuzz.rs`). The judge was never reached on that case.
  Test side changed: the delta is now `rng.byte().wrapping_add(1)`.
  The test then ran all 10,000 cases with no panic from the machine,
  which is what it asserts.

- `tests_bounds::bound_outcomes_192` — failed at its last assertion,
  that the 193rd request answered `WrongBase` is refused by the
  judge. A temporary probe (added, observed, removed before commit)
  showed why: after the third batch the judge's frontier was 128, not
  192, so base 192 was indeed above the latest cut and `WrongBase`
  was the right answer (rule 2: "A request whose base is above the
  latest cut ... is refused as a wrong base"). The test's premise was
  wrong: its 192 submissions were distinct-key adds, so the third
  batch's reply owed not only 192 outcomes but also 192 write-bit
  images — rule 8, "The write bit must be set when the decision
  changed the key's image ... when it is set the reply carries that
  key's image" — exceeding the packet's "image count (<=128)", so
  rule 4 ("If the outcomes or images the reply would owe exceed their
  envelope, the exchange refuses with too many changes before
  changing anything") already refused the third batch and nothing
  after number 128 was ever decided. Machine unchanged; test
  scenario changed: the submissions are now appends to a missing note
  (refused, missing note (2)), which owe no image, so exactly 192
  owed outcomes fit and the 193rd is refused for the outcome envelope
  alone, as the test's name and assertions intend. The same flaw made
  the later steps of `tests_rules::rule4_bounds_too_many_changes`
  pass without reaching the states its comments describe (its third
  batch of 50 distinct adds owed 150 write-bit images); it received
  the same scenario change, assertions unchanged.

Clippy's first run reported 8 errors under `-D warnings` (4 in the
library, 4 more in test code): a manual `Option::map` in
`model.rs`, collapsible nested `if let`s in `judge.rs`, two
`type_complexity` uses of the image-argument tuple in `testutil.rs`
(now a named alias `ImageArg`), a cloned single-element slice in
`tests_dishonest.rs`, and a useless `vec!` in `tests_fuzz.rs` (now an
array). All are behaviour-preserving rewrites. `cargo fmt` (applied
once, then `--check` clean) reformatted throughout `src/`; in
`src/lib.rs` its only effect is the order of the `#[cfg(test)] mod`
declarations (alphabetical) — every item and signature a suite calls
is byte-for-byte the interface as first written, confirmed by reading
the `lib.rs` diff. No file exceeds 500 lines (largest is now
`judge.rs` at 491) and `Cargo.toml` gained no dependency.

### New undecided places

None added; the sixteen stand unrenumbered and `UNDECIDED.md` is
unchanged. The one candidate running the tests surfaced — whether
write-bit images owed only because an above-acknowledgement outcome
for a pre-base decision is carried again count towards rule 4's
"images the reply would owe" — is decided by composing the text:
rule 8 leaves the server no choice to clear the bit ("must be set
when the decision changed the key's image") and requires the image
in that reply ("when it is set the reply carries that key's image"),
so those images are owed, and a count past 128 can be answered only
through rule 4's door. It is recorded here rather than as
UNDECIDED 17 because no second reading survives those sentences.

### What the machine still does not answer

Unchanged from the first pass, plus two limits this pass made
visible:

- It judges only the server's door (packets + server rules 1-9); the
  client's twelve rules are read but never judged, and the default
  write ID hash is never checked.
- Possible worlds are capped at 32 and silently truncated beyond
  that; row snapshots are cloned per version, so memory grows with
  history length times row count.
- The honest server in `src/testutil.rs` shares the judge's model
  (`World`, `evaluate`), so every `drive` test checks agreement
  between two readers of the same code, not against an independent
  implementation: a shared misreading of `WIRE.md` (any UNDECIDED
  choice taken the same wrong way in both) passes all 50 tests. The
  27 dishonest variations bend one rule each relative to that shared
  model and are all refused, and the fuzz test asserts only that no
  input panics the machine, never that a random exchange's verdict is
  right.

### Files read and commits

Read whole, only in this directory: `WIRE.md`, `REPORT.md`,
`UNDECIDED.md`, `Cargo.toml`, and all of `src/` (`lib.rs`,
`packet.rs`, `model.rs`, `judge.rs`, `other.rs`, `testutil.rs`,
`tests_rules.rs`, `tests_bounds.rs`, `tests_fuzz.rs`,
`tests_dishonest.rs`, `tests_dishonest2.rs`). Nothing outside this
directory was read; `Cargo.lock` and `target/` were listed, not read.

Commits in this directory's repository: `1cdb60f` and `54eb047`
(pre-existing at the start of this pass, above); `9fe3646` "Second
pass: compile, fix two test-side failures, clippy and fmt" (made when
the three commands first passed together); and the commit carrying
this section, made after re-running the three commands on the final
tree.
