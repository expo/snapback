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
| 6,509 | `rule 8: untrue outcome (refused reported accepted)` | `generated_boundaries` seed 10042, one event `Boundary(0)` (`1900`) + drain; exchange 1 of 1 | a 64-submission run `remove note-1 … remove note-64` against no rows; the stub answers sync with 64 × `Unchanged` (accepted without a write); B owes 64 × refused (2, missing note) |
| 351 | `rule 7 (with rule 6): untrue answer for another writer` | `seeded_prefixes_drain` memory seed 53, depth 19; exchange 5 of 7 | `other remove b` after `b` was removed; the stub answers `Done`; B owes `Refused(2)` |
| 8 | `rule 3: a gap reply was owed` | `generated_boundaries` seed 10000, depth 6 (`060000010002070008001700`); exchange 3 of 3 | a run `[2, 2]` at frontier 2 whose number 2 is not the recorded submission: the stub answers mismatch (tag 2); B owes gap (tag 1) |

Every one of the 6,509 in the first group is a `remove` of an absent ID
(checked: each refused exchange's run contains a remove); the first two
groups are one cause at two doors. Rows, classification and the rest of the
table are in Part 2.
