# CMP1: two judges over the same exchanges

Lane `sb6judgecmp1`, branch `sb6/road`, from `82ea056c15`. Judge A is the
reference (`crates/reference`, as the walk drives it); judge B is
`crates/judge-b`, written from `WIRE.md` alone. Nothing in either judge, the
stub, the core or `WIRE.md` was changed.

## Part 1

### 1. The record

`crates/walk/src/compare.rs` wraps every world's server (`World::with_server`,
so the full stub, the doors-only `Plain` server and the second client's
requests all pass through it) in `Recorded`, a `Doors` + `Stops`
implementation that forwards each call unchanged and, only when `CMP1_OUT`
names a file, feeds a fresh `notes_server_judge_b::Judge` as the call returns.
The four sites where the reference judges a door (`transport.rs`
`deliver_request`, `stimulus.rs` `offer_envelope`, `secondary.rs` mode 0/2,
`world.rs` `other`) now hand the reference's `Check` to
`compare::reference` before propagating it, so both verdicts land on the same
exchange. `trace::replay` labels each history (seed, store, switches, event
list) and emits one JSON line per history: exchanges, judge B's first refusal
(exchange, reason, decoded bytes), the reference's first refusal at a door,
and what both judges said in the exchange after each stop. After judge B's
first refusal it is fed nothing more (its state after a refusal is not
specified by its interface); the reference stops the history at its first
refusal, so each history yields one first verdict per judge.

| Walk event at the door | Fed to judge B |
| --- | --- |
| `World::new` / `plain`: stub built for `INSTALLATION`, then `register_installation(SECOND_INSTALLATION)` | `Judge::new(7)`, `register([45;16])`, `register([46;16])` |
| `respond(bytes)` → `Ok(reply)` | `request(bytes, Seen::Response(reply))` |
| → `Err(InvalidPacket)` | `Seen::Refused(Refusal::PacketError)` |
| → `Err(WrongPeer)` / `Err(WrongBase)` / `Err(TooManyChanges)` | `Seen::Refused(WrongPeer / WrongBase / TooManyChanges)` |
| → `Err(Interrupted)` (every stopped turn: `BeforeAcknowledgement`, `AfterAcknowledgement`, `BetweenDecisions(1)`, `AfterDecision`, `AfterSnapshot`, `BeforeExposure`) | `Seen::Stopped` |
| → `Err(Exhausted)` | **inexpressible**; fed as `Seen::Stopped` (never reached) |
| `respond_at(bytes, OtherBeforeSnapshot(edit))` → reply | **inexpressible** (another writer's change *inside* a request exchange, its outcome invisible): fed as `other(op(edit), OtherSeen::Stopped)` then `request(bytes, Response(reply))` |
| `other(edit)` → `Ok(())` | `other(op, OtherSeen::Done)`, `op` = `Entry::new(..).operation` (the reference's packet code) |
| → `Err(InvalidPacket)` | `OtherSeen::PacketError` |
| → `Err(OtherWriterRefused(r))` | `OtherSeen::Refused(r)` |
| → `Err(Interrupted)` | `OtherSeen::Stopped` (never reached) |
| → `Err(WrongPeer/WrongBase/TooManyChanges/Exhausted)` | **inexpressible**; fed as `OtherSeen::Stopped` (never reached) |
| `RestartServer` | `restart()` |

What the walk can do at a server's door that judge B's interface cannot
express (findings about the interface):

1. **A change by another writer inside a request exchange**
   (`Turn::OtherBeforeSnapshot`): the stub applies the edit between the
   decisions and the snapshot and the walk never sees its outcome. Judge B
   has no event for "during". The nearest faithful feed is an other-writer
   change *before* the request with an unseen outcome; that is wrong in
   order (B evaluates the run's decisions against rows that already carry
   the change). 1,485 exchanges with every switch off.
2. **A stop is always a crash-and-continue**: the stub's `InterruptedTurn`
   leaves the server running; judge B treats `Stopped` as "the suite knows
   nothing more" and its `restart()` is a no-op, so the two agree only
   because rule 9 makes restart invisible.
3. **`Exhausted`** (cut overflow) has no `Seen`/`OtherSeen`; never reached.
4. **Refusal reasons beyond the four request refusals at the other-writer
   door** (`WrongPeer` etc.) have no `OtherSeen`; the stub cannot produce
   them.

### 2. The first count (every switch off)

`CMP1_OUT=/tmp/cmp1.jsonl cargo test --offline --release -p notes-walk`
records every history of the default walk; with every switch off
(`client None`, `server None`, the full stub or the doors-only `Plain`
server) there are **132,118 histories, 229,631 exchanges** (203,831 requests,
25,800 other-writer changes; 1,746 stopped exchanges; 8,793 restarts). The
reference refuses none (the walk passes). **Judge B refuses in 6,868
histories**, three groups:

| Histories | Judge B's reason | Smallest history | The exchange |
| --- | --- | --- | --- |
| 6,509 | `rule 8: untrue outcome (refused reported accepted)` | `generated_boundaries` seed 10042, one event `Envelope(0)` (`1900`, the reference's own envelope); exchange 1 of 1 | a 64-submission run `remove note-1 … remove note-64` against no rows; the stub answers sync with 64 × `Unchanged` (accepted without a write); B owes 64 × refused (2, missing note) |
| 351 | `rule 7 (with rule 6): untrue answer for another writer` | `seeded_prefixes_drain` memory seed 53, depth 19; exchange 5 of 7 | `other remove b` after `b` was removed; the stub answers `Done`; B owes `Refused(2)` |
| 8 | `rule 3: a gap reply was owed` | `generated_boundaries` seed 10000, depth 6 (`060000010002070008001700`); exchange 3 of 3 | a run `[2, 2]` at frontier 2 whose number 2 is not the recorded submission: the stub answers mismatch (tag 2); B owes gap (tag 1) |

Every one of the 6,509 in the first group is a `remove` of an absent ID
(checked: each refused exchange's run contains a remove); the first two
groups are one cause at two doors. Rows, classification and the rest of the
table are in Part 2.

## Part 2: the table

### 3. Every switch off, the correct variants, variations, envelopes, boundaries, second client

All of these are in the one recorded run: `exhaustive_prefixes`,
`seeded_walks` (memory, sqlite child, native), `seeded_prefixes_drain`,
`generated_boundaries` (seeds 10000+: the reference's request variations
`RequestVariant`, envelopes `Envelope`, `Boundary` inputs and the second
client `Second`), `contract_bounds`, the clean re-runs inside
`rejects_mutations`, and `allowed_wire_choices` (seven switch variants plus
the doors-only `Plain` server = eight).

| Set | Histories | Exchanges | Only B refuses | Only the reference refuses |
| --- | ---: | ---: | ---: | ---: |
| every switch off, full stub | 132,054 | 228,389 | 6,854 | 0 |
| doors-only `Plain` server | 64 | 1,242 | 14 | 0 |
| client `OneEntry` | 142 | 2,536 | 15 | 0 |
| client `ConservativeAck` | 142 | 1,996 | 17 | 0 |
| server `SparseCuts` | 141 | 1,988 | 16 | 0 |
| server `ExtraImages` | 141 | 1,990 | 16 | 0 |
| server `IrregularCuts` | 141 | 1,991 | 16 | 0 |
| server `ExtraOutcome` | 141 | 1,991 | 16 | 0 |
| server `SkipUnchangedWrite` | 141 | 1,991 | 16 | 0 |
| atomic stops (`compare::atomic_stops`, below) | 141 | 1,968 | 16 | 2 |

Every row of "only B refuses" above falls into causes A–C; the five server
variants (sparse, irregular and extra cuts, extra images and outcomes, a
clear write bit) produced no difference of their own. The rows by cause,
most histories first:

**Cause A: removing an absent ID (6,509 + 351 = 6,860 histories off; 7,043
in all sets).** One cause at both doors.

| | |
| --- | --- |
| History | request door: `generated_boundaries` seed 10042, `Envelope(0)`, exchange 1 (and `exhaustive_prefixes` `Remove(1) Send Request(0)`, `020107000800`, exchange 1); other door: `seeded_prefixes_drain` memory seed 53 depth 19, exchange 5 |
| Bytes | operation tag 2 (remove) with an ID that has no row; response outcome tag 1 (accepted without a write) / other-writer answer `Done` |
| Judge B | `rule 8: untrue outcome (refused reported accepted)` / `rule 7 (with rule 6): untrue answer for another writer`: owes refusal 2 (missing note) |
| Reference | accepts: `Edit::apply` gives `Verdict::Either` for a decided remove of an absent ID and `Unchanged` at the other door |
| Class | **The text does not decide: UNDECIDED 4.** The reason list names "missing note" without tying it to an operation tag, and rule 6 does not say a remove of an absent ID is "true" for that reason. Judge B chose the refusing reading; the reference and stub the accepting one. |

**Cause B: gap and mismatch both hold (8 histories off; 87 in all sets, every switch included).**

| | |
| --- | --- |
| History | `generated_boundaries` seed 10000 depth 6, `Other(0) Add(1) Add(2) Send Request(0) RequestVariant(0)` (`060000010002070008001700`), exchange 3 of 3 |
| Bytes | run `[2, 2]` at frontier 2: number 2 is already decided but this submission is not the recorded one (mismatch), and the numbers are not consecutive (gap) |
| Judge B | `rule 3: a gap reply was owed` |
| Reference | accepts reply tag 2 (chain mismatch): `Ledger::validate` walks the run and answers whichever failure it meets first |
| Class | **The text does not decide: UNDECIDED 7.** Rule 3 states both failures ("If … the numbers are not consecutive, the reply is a gap"; "Any failure is a chain mismatch") and no order between them. Judge B reads sentence order as precedence. |

**Cause C: a stopped exchange that the server treats as never having
happened (2 of 26 atomic-stop histories with a stop).**

| | |
| --- | --- |
| History | `atomic_stops` memory seed 42 depth 66 (`AfterSnapshot` stop), exchange 6; seed 30 (`BetweenDecisions(1)`, then `AfterDecision`), exchange 10 |
| Bytes | after the stop, the same number is presented again and decided now: `append a "b"` refused 2 (note `a` removed by another writer meanwhile) |
| Judge B | accepts: a stop may have decided any prefix, the empty one included (its worlds branch) |
| Reference | `server outcome 2 expected Wrote, got Refused(2)`: its `Turn` fixes what the stopped exchange did (here: decided number 2 with a write) |
| Class | **The text does not decide: UNDECIDED 1.** No sentence says what a stopped exchange did; rule 9 speaks of restarts, not of an exchange in progress. The reference refuses what the text allows (by any reading that does not add atomicity in one direction). |

### 4. The 28 server switches

`rejects_mutations`, the history in which the reference first refuses. B's
column is judge B at that exchange; "B earlier" counts the earlier histories
of the same switch where judge B refused, every one of them cause A or B.

| Switch | History (seed, depth) | Reference refuses at | Judge B | B earlier |
| --- | --- | --- | --- | ---: |
| AdoptIncarnation | 10006, 6 | ex 3: expected WrongPeer, got a packet | same: rule 1 wrong peer | 1 |
| ConflictAccepted | 0, 66 | ex 6: outcome 3 expected Refused(5), got Unchanged | same: rule 8 untrue outcome | 2 |
| DecideGap | 3, 66 | ex 12: response tag differs | same: rule 3 gap owed | 3 |
| ExclusiveTitleLimit | 10062, 7 | ex 2: outcome 1 expected Wrote, got Refused(1) | same: rule 8 image | 2 |
| ExecuteSameWrite | 10066, 17 | ex 8: outcome 2 expected Wrote, got Refused(3) | same: rule 8 image | 2 |
| **ExecuteTwice** | 0, 66 | ex 14: `cut 14 cannot name revision 11` | **never** in that history | 2 |
| ForgetCollectedVerdict | 0, 66 | ex 20: omitted outcome 5 | same: rule 8 missing outcome | 2 |
| FutureAck | 10004, 6 | ex 3: expected WrongBase | same: rule 2 wrong base | 1 |
| HistoricalRow | 10067, 17 | ex 7: image a not at revision 7 | same: rule 8 image | 2 |
| IgnorePeer | 10006, 6 | ex 3: expected WrongPeer | same: rule 1 | 1 |
| IgnoreRecordedProof | 10013, 6 | ex 3: tag differs | same: rule 3 mismatch owed | 1 |
| InvertReplay | 10002, 6 | ex 3: expected Wrote, got Refused(5) | same: rule 8 untrue outcome | 1 |
| OtherInvalidId | 10054, 4 | ex 1: other expected InvalidPacket | same: rule 7 | 2 |
| OverwriteVerdict | 16, 66 | ex 5: expected Wrote, got Refused(5) | same: rule 8 missing image | 7 |
| ReadFrontierBeforeDeciding | 10000, 6 | ex 2: frontier 2 owed, got 0 | same: rule 8 frontier | 0 |
| ReevaluateBodyRefusal | 10066, 17 | ex 8: expected Refused(6), got Wrote | same: rule 8 image | 2 |
| RefuseSameWrite | 10066, 17 | ex 8: expected Wrote, got Refused(5) | same: rule 8 missing image | 2 |
| RejectFullRequest | 10042, 1 | ex 1: refused with TooManyChanges | same: rule 4 fit its envelope | 1 |
| RestartLosesDecisions | 10066, 17 | ex 8: expected Wrote, got Refused(3) | same: rule 8 image | 2 |
| RowReasonFirst | 10056, 5 | ex 2: expected Refused(1), got Refused(2) | same: rule 6 reason | 2 |
| SecondaryNumberOne | 10066, 17 | ex 8: refused with WrongPeer | same: rule 8 sync owed | 2 |
| SecondaryZeroBase | 10066, 17 | ex 7: refused with WrongPeer | same | 2 |
| SkipDigest | 10012, 6 | ex 3: tag differs | same: rule 3 mismatch owed | 1 |
| SkipOutcomeCollection | 10023, 9 | ex 4: omitted image | same: rule 8 write bit without image | 1 |
| SkipRetainedChain | 5, 66 | ex 7: tag differs | same: rule 3 mismatch owed | 3 |
| SortByWriteId | 0, 66 | ex 12: expected Wrote, got Refused(2) | same: rule 8 untrue outcome | 2 |
| StaleCut | 10000, 6 | ex 2: omitted image a | same: rule 8 missing image | 0 |
| TruncateNoteId | 10055, 6 | ex 4: expected Wrote, got Refused(2) | same: rule 8 image | 2 |

27 switches: both judges refuse at the same exchange (sometimes for a
different visible symptom: B often names the image, the reference the
outcome). **ExecuteTwice** is the one row:

| | |
| --- | --- |
| History | `rejects_mutations` memory seed 0 depth 66, exchange 14 |
| Bytes | `base=7 ack=3 run=[4,5,6,7]` (all re-presented: add / replace / append / remove of `note-040…`) → `sync cut=14 frontier=7`, outcomes as recorded, image `note-040…` tombstone. The stub re-executed the re-presented operations as other-writer changes: rows end where they were, the cut moves 11 → 14. |
| Judge B | accepts (UNDECIDED 11: a new cut value for the same snapshot is allowed) |
| Reference | `cut 14 cannot name revision 11`: it holds that each snapshot has one cut |
| Class | **The text does not decide: UNDECIDED 11.** "A cut names one snapshot … a repeated cut names the same snapshot" does not say a snapshot has one cut; "how far apart later cuts are is the server's choice". The hidden re-execution changed no row and is visible at this door only as cut spacing; a reader at cut 12 or 13 (none in this history) would see it. The reference refuses what the text, by B's reading, allows; the switch is a real fault only through state the door does not show here. |

### 5. Stopped exchanges and restarts

The walk places six stops inside a request exchange (`Request` arg / 8:
`BeforeAcknowledgement`, `AfterAcknowledgement`, `AfterDecision`,
`AfterSnapshot`, `BeforeExposure`, `BetweenDecisions(1)`) and one
inexpressible event (`OtherBeforeSnapshot`). The reference's `Turn` tells
it exactly how far the stub got; judge B knows only `Stopped`.

| Stop | Stops (off) | Next exchange: both accept | Next: only B refuses | Next: B already out |
| --- | ---: | ---: | ---: | ---: |
| BeforeAcknowledgement | 173 | 170 | 3 (cause A) | 0 |
| AfterAcknowledgement | 220 | 217 | 3 (cause A) | 0 |
| AfterDecision | 241 | 238 | 3 (cause A) | 0 |
| AfterSnapshot | 364 | 347 | 3 (cause A) | 14 |
| BeforeExposure | 275 | 254 | 3 A + 18 A (other door) | 0 |
| BetweenDecisions(1) | 473 | 467 | 0 | 6 |
| OtherBeforeSnapshot (inexpressible, fed as an unseen other-writer change before the request) | 1,485 | 1,485 | 0 | 0 |

With the stub's crash-and-continue server, both judges accept everything
that follows every stop: the stub's after-stop behaviour is within B's
prefix × acknowledgement worlds. What each judge *would* accept differs:
judge B accepts any prefix of the run decided and the acknowledgement
stored or not; the reference accepts only the state its `Turn` names (e.g.
after `AfterAcknowledgement` the acknowledgement stored and nothing decided;
after `BetweenDecisions(1)` exactly the first decision). The atomic-stop
server (cause C) is the measured case: the reference refuses it in 2 of 26
histories with a stop, B in none. Restarts (8,793 off) are invisible to both
(rule 9; B's `restart` is a no-op and the stub keeps everything) and produced
no difference; `RestartLosesDecisions` was caught by both at the same
exchange.

## Part 3: what it means

### 6. The sixteen entries

| # | Reached? | Same reading? |
| --- | --- | --- |
| 1 atomicity of a stop | yes, 1,746 stops off + atomic server | **no**: reference fixes the stopped state by `Turn`; B allows any prefix × ack (cause C) |
| 2 integer hash encoding | yes, every chain and default write ID | yes (8-byte big-endian in both) |
| 3 add/replace body | yes (replace then append in every walk) | yes (replace keeps the body, add starts empty) |
| 4 missing note / remove of absent | yes, 7,043 histories | **no** (cause A) |
| 5 body-too-long against a missing note | not shown: refusals 2 and 6 both occur (seed 47 `(3, Refused(2)), (4, Refused(6))`) but no exchange was found with an over-256 B append to an absent note | gap in the histories |
| 6 write-bit consistency | yes (`SkipUnchangedWrite`, `ExtraOutcome`) | agreed on every exchange; but the reference additionally pins one bit per write ID (`accepted_bits`) where B allows either each time: a server that flips the bit would split them. Not reached |
| 7 refusal precedence | yes, gap vs mismatch | **no** (cause B); peer/base/packet orders agreed (`AdoptIncarnation`, `FutureAck`, envelopes) |
| 8 base cut never served | yes (`SparseCuts`, `IrregularCuts`, the reference's `may_refuse`) | yes on every exchange reached |
| 9 refused other-writer change and the cut | yes (refused other edits off) | yes (neither advances) |
| 10 packet error vs malformed at the other door | only the empty/overlong ID (`OtherInvalidId`); structurally broken operation bytes are unreachable because the walk's other door takes an `Edit` | gap in the histories (and in the walk's door) |
| 11 served cut with nothing changed | yes (`ExecuteTwice`) | **no**: reference one cut per snapshot, B any larger value |
| 12 response echo fields | yes, every reply | yes |
| 13 "written after base" | reached for no-change acceptances (agreed: no image owed); written-then-written-back reached in the walks, where the stub always includes the image | agreed on what was shown; the reference owes an image whenever the key was written after base, B only when the image changed: a server omitting a written-back key would split them. Not reached |
| 14 UTF-8 validity | partly: multi-byte titles and bodies; invalid UTF-8 inside an operation not found in the recorded exchanges | gap in the histories |
| 15 title 64 / body 256 | yes (`ExclusiveTitleLimit`, refusals 1 and 6) | yes |
| 16 bound counts after ack | yes (`contract_bounds` 128/129 images, 192/193 outcomes) | yes |

New entries: none were needed; every difference fell under 1, 4, 7 or 11.
One interface finding is recorded in Part 1 (another writer inside an
exchange), which judge B's `UNDECIDED.md` does not list because it is not a
question of the text but of the suite's events.

### 7. The counts

Exchanges are counted up to each judge's first refusal; after a judge's
first refusal the rest of that history is not compared (judge B is fed
nothing more, the reference ends the history).

| Set | Histories | Both accept | Both refuse | Only B refuses | Only the reference refuses | Not compared (after a first refusal) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| switches off + eight correct variants | 133,107 | 227,013 | 0 | 6,980 | 0 | 10,121 |
| atomic stops | 141 | 1,813 | 0 | 16 | 2 | 137 |
| 28 server switches (every recorded history) | 1,389 | 8,056 | 27 | 51 | 1 | 65 |
| 51 client switches (every recorded history) | 2,498 | 10,440 | 1 | 83 | 0 | 22 |

Every "only B refuses" exchange in every set is cause A or B. The client
"both refuse" is `Accept65Entries` (the walk's built stub shares the switched
decoder and answers a 65-submission request; both judges call it a packet
error). For the 28 switches: **caught by both 27, by the reference only 1
(`ExecuteTwice`), by B only 0.**

### 8. Worth keeping?

Yes, as a standing check, but not yet as a gate. Behind five functions of
what a suite can see, a judge written from `WIRE.md` alone caught 27 of the
28 server faults at the very exchange the reference did, and every one of
its 7,000-odd disagreements with the reference over honest servers traced to
three sentences that do not decide (UNDECIDED 4, 7) or to the reference
building in a choice the text leaves open (1, 11). That is its value: the
reference's writers read the subjects, and B shows exactly where the
reference (and the stub) agree with each other rather than with the text.
Before it can stand in the suite as a pass/fail check, the text must decide
remove-of-absent (whether "missing note" applies to remove), the order
between a gap and a mismatch, what a stopped exchange may leave behind, and
whether a snapshot may be served under more than one cut; and the interface
needs an event for another writer's change inside an exchange. Until then a
standing B produces thousands of refusals per run on an honest server, and
because it is fed nothing after its first refusal, cause A alone hides 10,121
exchanges from it in the default walk.

## What was not reached

- UNDECIDED 5, 10 (structural breakage), 14 (invalid UTF-8 in an operation):
  no recorded exchange.
- UNDECIDED 6 and 13 differences: the readings differ, but no server in the
  suite takes the choice that would split them (a write bit that flips for
  one write ID; a written-back key omitted).
- Exchanges after either judge's first refusal (10,121 off): not compared.
- The boundary histories on the file stores (`generated_boundaries_on_files`,
  ignored) and the soak were not recorded.
- `Exhausted` and the other door's non-packet refusals: never produced.

## Reproduce

From `snapback6/`, with `CARGO_BUILD_JOBS=8 CARGO_NET_OFFLINE=true`:

```sh
# Default walk, unchanged: 20 passed in 5.4-5.9 s (19 passed in 7.8 s before; the 20th is the recorder's own test)
cargo test --offline --release -p notes-walk
# Parts 1, 2.3, 2.4, 2.5 and 3.7 (about 35 s, 136,994 lines)
rm -f /tmp/cmp1.jsonl; CMP1_OUT=/tmp/cmp1.jsonl cargo test --offline --release -p notes-walk
# Cause C: the same histories on a server whose stops are atomic (141 lines)
rm -f /tmp/cmp1-atomic.jsonl; CMP1_OUT=/tmp/cmp1-atomic.jsonl cargo test --offline --release -p notes-walk atomic_stops -- --ignored
# Tables
python3 -I crates/walk/cmp1/tabulate.py /tmp/cmp1.jsonl part1     # Part 1 groups
python3 -I crates/walk/cmp1/tabulate.py /tmp/cmp1.jsonl diff      # per switch set
python3 -I crates/walk/cmp1/tabulate.py /tmp/cmp1.jsonl switches  # the 28 rows
python3 -I crates/walk/cmp1/tabulate.py /tmp/cmp1.jsonl stops     # after each stop
```

## Commits

- `ed0142c10e` Record the walk's server doors in judge B's terms and count its first refusals
- `d001cc6647` Tabulate both judges' first refusals and run the walk on a server whose stops are atomic
- `7dad4efaae` Report the two judges' differences by cause, the 28 switches and the stops
