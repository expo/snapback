# EQ1 — byte equality at the Notes server doors

## Part 1 — first count, every switch off

Started 2026-11-29 at 20:07 PST on `sb6/real` at `fdc729635c`.
Merge `b60103c58a` brings in `sb6/road` at `007f8693c7`.
Recorder commit `b3b093e121` passed the release walk (20 passed, 6
ignored). The two doors are the Notes stub and the numbered Snapback 4
SQLite profile. The first version of this section was committed at
20:18 PST, 11 minutes from the start.
[WIRE.md](snapback6/crates/core/WIRE.md) ·
[LLP 3000.043 §4](llp/3000.043-a-client-core-designed-for-bounded-batches.rfc.md#4-the-wire-a-response-says-what-it-includes) ·
[CMP1's record](CMP1-REPORT.md#1-the-record)

`EQ1_OUT` writes one JSON line per default world, including the doors-only
`Plain` world. Each line has two registration records and the ordered door
events through the end of the walk, including the drain and exchanges after
stops. Request and response bytes are lowercase hex. Other-writer records
carry the typed edit's operation bytes and the observed result.
`OtherBeforeSnapshot` embeds the edit in its request record. The walk
cannot observe the inner edit's separate result. Refusals and stops are
recorded outside the packet. A restart is a separate event.

| First-pass count | Histories |
| --- | ---: |
| Histories independently replayed, each on fresh SQLite | **132,118** |
| Complete histories, byte-for-byte equal at every door | **130,541** |
| Histories stopped at the first interrupted exchange | 1,577 |
| Stopped histories with an equal prefix | 1,577 |
| Complete histories with a differing exchange | **0** |

The first count used **1,623 distinct door transcripts** and their exact
multiplicities. The distinct set has 1,205 complete histories and 418
stopped histories. The independent run then replayed all **132,118**
lines, using a fresh file-backed server for each, and confirmed every
count. It finished in 3,316.14 seconds with eight replay workers.
The final recorder also produced the same census in a separate run.

Before the first stop, the independent run compared **220,748 exchanges**,
including 196,150 requests and 24,598 other-writer calls, and reopened
SQLite 8,266 times. The recorder as a whole saw 203,831 requests, 25,800
other-writer calls, 8,793 restarts, and 1,746 stops.

Every first-difference group has count **0** in both the complete
histories and the prefixes before stops: reply tag, base, served cut,
frontier, chain, image count, image bytes/order, outcome count, outcome
tag/reason, refusal kind, and response versus refusal. No peer or
encoding discrepancy appeared. The test compares raw byte arrays first
and decodes mismatches for field classification. `EQ1_DETAILS` can save
both full answers and the first differing byte offset for each mismatch.

The real adapter schedules the embedded edit after validation and
decisions, before collecting the reply image and outcome snapshot, using
the same SQLite transaction and Quarry operation. There were 990 of
these request exchanges before the first stop, and 1,485 in the full
record. Both implementations receive the same request bytes. Only the
final answer of that exchange is visible at the walk's door.

## Part 2 — causes and normalization

Ordinary replies needed no normalization. The two servers already use
dense cuts, include exactly the owed images and outcomes, and make the
same choice of accepted write bit. Both accept removal of an absent note
without a write. Both walk a compound gap and mismatch from left to right
and return the first fault encountered. The recorded [2,2] request
variants therefore both answer mismatch. Rule 6 defines refusal
precedence once the true grounds and their kind are known. These choices
show why agreement between the two servers alone cannot certify the text.
[WIRE.md, server rules 2, 3, 6 and 8](snapback6/crates/core/WIRE.md#the-server)
· [CMP1 causes A and B](CMP1-REPORT.md#3-every-switch-off-the-correct-variants-variations-envelopes-boundaries-second-client)

### After a stopped exchange

The ordinary replay ends at the first stop. The stop experiment preserves
the original input bytes and continues through every stop, restart, and
remaining exchange. Its stop policies either roll back the SQLite
transaction, commit the whole valid run and withhold the reply, or retain
the same phase-dependent prefix that the walk's stub retained. The
last policy includes acknowledgement without a decision and one fresh
decision for `BetweenDecisions(1)`. Phase names are fixture inputs.

| SQLite policy, compared to the original stub | Equal through end, of 1,577 | Equal next observed door, of 1,746 | Equal next request reply, of 1,746 |
| --- | ---: | ---: | ---: |
| Roll back all effects | 1,499 | 1,746 | 1,653 |
| Commit the entire valid exchange, withhold reply | 1,577 | 1,746 | 1,746 |
| Keep the stub's phase-dependent prefix | 1,577 | 1,746 | 1,746 |

A stop has no reply to compare. The next-observed columns move past
any intervening stops. The next-request column also moves past
other-writer calls. In all, the stopped-history runs compare 12,172
observable exchanges, including 9,642 request replies and 2,530
other-writer results. Each policy was run with a fresh SQLite
server for every stopped history.

For the rollback comparison, 563 immediate follow-ups are other-writer
calls and 1,183 are requests. Other-writer success can coincide with a state
difference that becomes visible at the next request. The 93 differing
next request replies follow 43 `AfterDecision` stops and 50
`AfterSnapshot` stops. All 78 differing histories first differ in the
outcome tag. Across those histories, 133
exchanges first differ in an outcome tag and 46 later exchanges first
differ in image count. All 133 outcome-tag changes start with stub
`02` (wrote) versus SQLite `03 02` (refused, missing note). With the
refusal, a later response can omit the tombstone that the write bit
would have required.

A small example is `seeded_prefixes_drain`, memory seed 42, depth 17,
exchange 6. The stub stops after the snapshot of numbered append
`a += "b"`, then the other writer removes `a`. The stub replays the
accepted outcome, and rollback SQLite tries the append against the
now-absent row. Both reply at base 3, cut 5 and frontier 2 with the same
chain and tombstone. Their last outcome for number 2 differs at zero-based
byte 98. The stub ends in `02`, SQLite in `03 02`. WIRE rule 6 says
the recorded verdict survives replay and rule 9 preserves a decision
through restart. The text never says which effects of an interrupted
exchange become decisions or whether its acknowledgement survives.
Neither answer violates a stated stop rule. [WIRE.md, rules 6 and 9](snapback6/crates/core/WIRE.md#the-server)

The recorder also fed the same inputs to a second stub that applied a
shared stop rule. The alternate replies came from its own execution
of the original bytes. The complete input and original-answer census
matched across all three recorded files.

| One rule for both servers | Equal stopped histories before → after | Equal next request replies before → after |
| --- | ---: | ---: |
| A stopped turn rolls back the entire exchange, including ACK | 1,499 → 1,577 | 1,653 → 1,746 |
| A stopped turn commits the entire valid exchange and withholds its reply | 1,577 → 1,577 | 1,746 → 1,746 |

An extra probe distinguishes the two policies and the original stub.
Send two adds, stop after the first decision, and poll before retrying.
The original stub answers at cut and frontier 1. SQLite answers at
0 under rollback, 2 under full commit, and 1 under matching prefix
retention. The three packets are 86, 122, and 104 bytes respectively.
Both atomic policies first differ from the original stub at byte 41,
the low byte of served cut. The default walk retries or
catches up before it reveals this intermediate cut. Its full-commit
match cannot establish that full commit is equivalent to prefix progress.

### One rule at a time

The default complete histories start and end at 130,541 equal. The five
positive controls use the walk's conforming server switches, one per
history, and the same request bytes at both doors. They isolate choices
that ordinary equality would otherwise leave untested. The test runs a
fresh SQLite server for each history at each step.

| Rule added in order | Equal default histories (already use the rule) | Equal controls before → after | First field in controls |
| --- | ---: | ---: | --- |
| Increment cut by one per decision or accepted other-writer change | 130,541 → 130,541 | 0 → 2 | Served cut |
| Include exactly the images required by rule 8 | 130,541 → 130,541 | 2 → 3 | Image count |
| Include exactly the outcomes required by rule 8 | 130,541 → 130,541 | 3 → 4 | Outcome count |
| Set the write bit on an accepted replace or append, even if its image is unchanged | 130,541 → 130,541 | 4 → 5 | Outcome tag |

- **Cut.** In both the sparse and irregular variants, byte 41 differs
  while the rest of the reply is equal. SQLite's two cuts are 1 and 2.
  The sparse stub serves 2 and 4, and the irregular stub 3 and 4.
  The requests use base zero, so
  dense relabeling leaves the input legal on both servers. Rule 2 allows
  the difference in “how far apart later cuts are is the server's choice.”
  [WIRE.md, rule 2](snapback6/crates/core/WIRE.md#the-server)
- **Images.** The extra-image server returns one current image on a poll
  at its head, with no written outcomes. The first changed offset is 83
  and the optional image adds 12 bytes. Rule 8 says “further images must
  also describe their key at that cut.” [WIRE.md, rule 8](snapback6/crates/core/WIRE.md#the-server)
- **Outcomes.** An acknowledged absent remove adds one true unchanged
  outcome to the extra-outcome reply. The first changed offset is 85 and
  the outcome adds 9 bytes. Rule 8 says it “may carry further true outcomes
  for numbers already decided.” [WIRE.md, rule 8](snapback6/crates/core/WIRE.md#the-server)
- **Write bit.** Replacing a title with itself yields `01` with the clear-bit
  switch and `02` on SQLite, at byte 106 of both 107-byte packets. The
  image is already owed from the earlier other-writer add. Rule 8 says
  the bit “may be set when it did not” change the key's image.
  [WIRE.md, rule 8](snapback6/crates/core/WIRE.md#the-server)

### Cost against the first-pass SQLite sample

The same three-decision sample adds, renames, and appends to one note.
The send uses 77 SQL statements, identical send replay uses 14, a base-zero
poll uses 11, and a poll at head with unacknowledged wrote outcomes also
uses 11. Each returns 128 bytes, including the one required image.
The counts are executed SQLite statements in the in-process scope.
They exclude custody file operations. The three decision cells carry
325 payload bytes, and the three write-ID cells carry 159 payload bytes.

| Rule | Additional cost to the real server |
| --- | --- |
| Dense cut and serve the latest snapshot | 0 statements and 0 bytes. SQLite already reads and, on an advancing transaction, updates the singleton clock. The clock is one cell with 4 payload bytes on a 4,096-byte page in the sample. The 8-byte wire field stays 8 bytes. |
| Exact image list | 0 statements and 0 stored bytes. The existing changed-key and outcome-key reads supply the union. The existing key map deduplicates it and emits ascending IDs. The control takes 10 SQL statements and emits 86 bytes. The optional image would add 12 wire bytes. |
| Exact outcome list | 0 statements and 0 stored bytes. The existing indexed union reads the re-presented acknowledged interval and the interval above the stored ACK and orders them by number. The control takes 11 SQL statements and emits 86 bytes. The optional outcome would add 9 wire bytes. |
| Fixed write bit | 0 statements and 0 bytes against current SQLite. Quarry already executes an accepted replace or append, records its existing verdict and image key, and uses the ordinary change index. The unchanged-replace control takes 33 statements and emits 107 bytes in either encoding. |
| Absent remove and first-failing request check | 0 statements and 0 bytes against current SQLite. The remove already checks existence and returns unchanged. The ordered validation already uses its normal proof reads. |
| Known rollback or commit of the whole run | 0 extra statements or stored bytes on a successful exchange. The existing outer transaction contains the ACK, decisions, write IDs and effects. Naming the known disposition adds no bytes to a v1 response, which was withheld. |

Rolling the sample back just before exposure executes 77 SQL statements.
The next poll after reopening uses 10 statements and returns 86 bytes,
with no decisions. Keeping the first decision executes 34 statements,
and the next poll uses 11 and returns 106 bytes. Committing the run and
withholding the reply executes 77 statements, and the next poll uses
11 and returns 128 bytes. The sample counts one chosen prefix commit.
Making an arbitrary prefix durable at every possible checkpoint would
require intermediate commits or a separate durable progress record. A
transport status that reports the disposition would need its own encoding.
The measurements contain no bytes for that status.

### Sentences for a unique reply on these histories

1. A cut is the count of fresh numbered decisions and successful
   other-writer changes in this incarnation. Refused numbered decisions
   count. Acknowledgement changes, re-presentations of an already
   decided number, refused other-writer edits, and restarts do not.
   Every base from zero through the current cut is legal as a cut,
   subject to the acknowledgement checks.
2. Validate the packet envelope first, then peer, then base and
   acknowledgement. Check for a zero first number and a missing
   predecessor in that order. Walk the entries in packet order,
   checking each number before that entry's digest, chain and recorded
   proof. Answer at the first failed check.
3. Add creates an empty body. Replace changes the title alone.
   Append concatenates its text to the existing body. Replace and
   append of an absent note are refused as missing note. Remove of
   an absent note succeeds without writing. The body-size refusal
   applies to the resulting body of a present note.
4. An accepted first evaluation of add, replace or append writes
   its key. This includes a same-title replace and an empty append.
   A remove writes its key when the note was present. The same
   choices apply to keys written by the other writer. A repeated
   write ID with the same digest carries its recorded verdict and
   bit without a new row write.
5. Echo the request's peer and base. Serve the current cut and use
   one snapshot for the images, frontier and chain. For a successful
   request, apply the run and any other-writer edit scheduled before
   that snapshot first.
6. Include precisely the outcomes above the stored acknowledgement and
   those re-presented at or below it. Include precisely the union of
   keys written after the request's base and keys whose carried outcome
   has the write bit set. Include each key once at its served image or
   tombstone, even if it has been written back to its earlier value.
   Order images by unsigned UTF-8 bytes of ID and outcomes by number.
7. A reported rollback stop leaves the entire exchange unapplied,
   including its acknowledgement. A committed exchange whose reply
   was lost has every decision, write-ID record, effect and
   acknowledgement durable. Deliver that case as a distinct loss
   event. Ordinary retries and restarts preserve the committed state.

The last rule requires the caller or test to know which disposition
occurred. One undifferentiated timeout can hide either side of the
commit, so a reference cannot predict the next bytes from that timeout
alone. The stop fixture can supply the disposition. The byte contract
would need such a distinction to make equality unconditional on
histories containing a lost reply.

## Coverage and limits

- The default corpus covers exhaustive prefixes, seeded and drained
  histories, the generated boundary suite, default bounds and
  clean mutation controls. It includes memory, SQLite child and native
  client-store histories, plus the doors-only server. Client-only store
  calls, power cuts, dropped packets and local response mutations do
  not enter the server record unless they cause a subsequent door call.
  The ignored file-store boundary matrix, long soak, manual stdin
  traces and mutation-margin experiments were outside this run.
- Default capture excludes the mutation and alternate-wire worlds.
  One `contract_bounds` scenario uses the conservative-ACK client
  switch for the 192/193-outcome boundary and is outside the paired
  default corpus. The largest observed default reply carried 64
  outcomes and the largest image list carried 128 images. The 129-image
  refusal and 64/65-submission boundary were offered. The existing
  SQLite numbered tests separately exercise the 192/193 boundary.
  [REAL2's boundary results](REAL2-REPORT.md#further-boundary-and-fixed-histories)
- Request stimuli sent all 19 request variants and server envelope
  variants 0, 1, 6 and 7. The 19 reply variants and envelope variants
  2–5 and 8–9 go to the client. The largest numbered operation field
  in the default record was 4,102 bytes, below the 4,229-byte envelope
  bound. The walk offered a rehashed invalid operation tag and
  packets padded to 524,288 and 524,289 bytes. Invalid operation UTF-8
  was outside the corpus. All 12 numbered append entries with text
  longer than 256 bytes yielded body-too-long, so the overlong-append
  versus missing-note compound case was also outside the corpus.
- The other-writer door takes a typed edit and cannot be sent a
  structurally broken operation packet. It received invalid IDs and
  valid UTF-8 text, including multi-byte input. No counter was driven
  to exhaustion. The default reply stream contained no numbered
  `ID already exists` outcome, though the typed other-writer door
  returned that reason.
- The record starts with two supported installations on one partition
  and one incarnation. Foreign peers are offered on individual
  requests. Server copy/restore, actual server power failure,
  simultaneous unscheduled writers, arbitrary byte fuzz, and
  registration churn are outside this paired replay. The 1,485
  scheduled inner edits have an observed enclosing reply and no
  separately observable typed-door result.

## Reproduce

From the worktree root, using a fresh output path for each append-only
walk file.

```sh
export CARGO_BUILD_JOBS=8 CARGO_NET_OFFLINE=true
mkdir -p snapback4/target
eq1_dir="$(mktemp -d "$PWD/snapback4/target/eq1.XXXXXX")"
walk() { cargo test --offline --locked --release --manifest-path snapback6/Cargo.toml -p notes-walk "$@"; }
core() { cargo test --offline --locked --manifest-path snapback4/Cargo.toml -p snapback4-core --lib "$@"; }

EQ1_OUT="$eq1_dir/default.jsonl" walk
EQ1_IN="$eq1_dir/default.jsonl" EQ1_THREADS=8 EQ1_DETAILS="$eq1_dir/default-diff.jsonl" \
  core numbered_transcript_equality -- --ignored --nocapture
# Optional exact duplicate folding for a faster census of the same transcript.
EQ1_IN="$eq1_dir/default.jsonl" EQ1_FOLD=1 \
  core numbered_transcript_equality -- --ignored --nocapture

for eq1_mode in rollback commit stub-prefix; do
  EQ1_IN="$eq1_dir/default.jsonl" EQ1_MODE="$eq1_mode" \
    EQ1_DETAILS="$eq1_dir/stops-$eq1_mode.jsonl" \
    core numbered_transcript_equality -- --ignored --nocapture
done
for eq1_mode in rollback commit; do
  EQ1_OUT="$eq1_dir/shadow-$eq1_mode.jsonl" EQ1_STOP_POLICY="$eq1_mode" walk
  EQ1_IN="$eq1_dir/shadow-$eq1_mode.jsonl" EQ1_MODE="$eq1_mode" EQ1_COMPARE=shadow \
    core numbered_transcript_equality -- --ignored --nocapture
done

EQ1_OUT="$eq1_dir/choices.jsonl" walk eq1_wire_choice_controls -- --ignored
EQ1_IN="$eq1_dir/choices.jsonl" core numbered_wire_choice_normalizations -- --ignored --nocapture

EQ1_OUT="$eq1_dir/stop-probe.jsonl" walk eq1_stop_prefix_probe -- --ignored
for eq1_mode in rollback commit stub-prefix; do
  EQ1_IN="$eq1_dir/stop-probe.jsonl" EQ1_MODE="$eq1_mode" \
    EQ1_DETAILS="$eq1_dir/probe-$eq1_mode.jsonl" \
    core numbered_transcript_equality -- --ignored --nocapture
done

walk
core numbered -- --test-threads=1 --nocapture
./ref-check --verbose
git diff --check
```

For this run the raw default transcript is
`snapback4/target/eq1-doors.b5TKUa`, SHA-256
`198a1beb8f30d0ff3eac70bdeeac3f9765cd92914bb92a41488b1ee6a95c37f7`.
The checksum identifies this local test output. Line order may vary
across captures. The independent replay log is
`snapback4/target/eq1-full.log` and its difference file is empty.
Detail files retain the full input and
both answers for every differing exchange. The independent
original-stub versus rollback results are in
`snapback4/target/eq1-independent-rollback.jsonl`. Byte ranges are
zero-based, half-open positional offsets, including any unmatched suffix.

## Verification and commits

- Release walk with capture enabled and disabled, 20 passed and 8
  ignored on the final recorder. The two focused recorder commands
  each passed.
- SQLite numbered fixture and existing conformance cases, 23 passed
  and 3 ignored in serial. The first parallel numbered run hit two
  reopen lease acquisition failures. The serial rerun passed.
- Each of the five independent stop comparisons replayed 1,577
  fresh SQLite worlds and passed. The positive controls and the
  three prefix-probe comparisons also passed.
- `./ref-check --verbose` passed with 0 errors and 0 unchecked
  references. `git diff --check` passed.
- Formatting used `cargo fmt --manifest-path snapback6/Cargo.toml -p notes-walk`
  and `cargo fmt --manifest-path snapback4/Cargo.toml -p snapback4-core`.
  Formatting changes to unrelated files were removed.
- The first counted report landed at minute 11. The full independent
  replay finished at minute 62.
- `b60103c58a` merged the existing comparison recorder from `sb6/road`.
- `b3b093e121` added the default transcript recorder.
- `6ed9f00913` added byte replay and the first counted report.
- `88d2d69afb` added the normalization controls and stop comparison.
- `315dee4922` added a check that an earlier header difference wins over a malformed image order.
- `a063d405f2` recorded the independent stop policy replays.
