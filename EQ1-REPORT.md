# EQ1 — byte equality at the Notes server doors

## Part 1 — first count, every switch off

Started 2026-11-29 at 20:07 PST on `sb6/real` at `fdc729635c`.
Merge `b60103c58a` brings in `sb6/road` at `007f8693c7`.
Recorder commit `b3b093e121` passed the release walk (20 passed, 6
ignored). The two doors are the unchanged Notes stub and the numbered
Snapback 4 SQLite profile. [WIRE.md](snapback6/crates/core/WIRE.md) defines
the packet fields. LLP 3000.043 §4 governs the physical transaction and
snapshot boundaries. [CMP1's record](CMP1-REPORT.md#1-the-record) locates
the walk's doors.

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
| Walk histories represented in the SQLite replay | 132,118 |
| Complete histories, byte-for-byte equal at every door | **130,541** |
| Histories stopped at the first interrupted exchange | 1,577 |
| Stopped histories with an equal prefix | 1,577 |
| Complete histories with a differing exchange | **0** |

The first pass replayed **1,623 distinct complete door transcripts** from
fresh file-backed SQLite servers. Exact duplicate transcripts account for
the remaining lines in the table. The distinct set has 1,205 complete
histories and 418 stopped histories, with every compared exchange equal.
The per-line independent run is in progress. Across all lines before the
first stop, there are 196,150 request comparisons, 24,598 other-writer
comparisons, and 8,266 restarts. The recorder as a whole saw 203,831
requests, 25,800 other-writer calls, 8,793 restarts, and 1,746 stops.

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
