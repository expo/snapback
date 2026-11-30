# NOT READY

## First count

Lane started at 23:34 PST on 2026-11-29 at `4919515651`, branch
`sb6/wire2`. The first count will run 50,000 calls from seed 1 at RUN 64,
KEPT 192, ROWS 256 and GONE 256. In this pass a stopped call always
commits before the store closes and reopens.

The adapter uses the engine's existing file-backed SQLite store and write
transaction. The [version 2 page](snapback6/wire2/WIRE.md) governs the
packet codec and decisions. Statement counts use the same SQLite statement
trace as [EQ1](EQ1-REPORT.md).

**Passed all 50,000 calls.** Seed 1, 70 histories, 571 stopped calls,
and up to eight carried reference states. Wall time was 4.551 s
(10,987 calls/s). PID 24554 completed normally. Its output is in
`snapback4/target/sql2-first.log`.

| Call | V1 statements | V2 statements | V1 reply bytes | V2 reply bytes |
| --- | ---: | ---: | ---: | ---: |
| Send one add | 37 | 15 | 106 | 114 |
| Replay the same request | 12 | 11 | 106 | 114 |
| Send 64 distinct adds | 1,612 | 204 | 1,558 | 1,566 |
| Refresh with no owed rows or verdicts | 10 | 8 | 86 | 94 |
| Refresh owing ten live rows and no verdicts | 20 | 9 | 226 | 234 |
| Whole because 257 keys are owed | — | 10 | — | 3,678 |
| Another writer adds one note | 29 | 10 | — | 1 |

Version 2 stores a durable removal floor and indexes removal positions so
§5.4 can drop the oldest remembered removal and §5.5 can distinguish a
*whole* reply after a dropped removal. At the eviction path, a DELETE
with RETURNING supplies the dropped position and the already-needed head
update persists it. §5.5 also retains the chain at the ACK boundary after
discarding its verdict, so the installation stores this anchor. The
existing version 1 change index covers both live keys and tombstones
with no GONE eviction or floor. Version 2 uses eight-byte ordered BLOBs
for counters to cover the full unsigned range required by §§5.2, 5.5 and
5.6.

The two profiles share the engine's SQLite store, transaction machinery,
WAL durability settings and statement trace. Version 1 runs the Quarry
Notes fixture and maintains its managed rows and indexes. Version 2 uses
profile-owned Notes tables and projected SQL reads, so the full
differences in the table cannot be attributed to the wire design alone.
The [EQ1 report](EQ1-REPORT.md#cost-against-the-first-pass-sqlite-sample)
places 77 statements and 14 on the send and replay of **three**
decisions, add/rename/append. The one-add counts above are from a fresh,
matched run through the unchanged EQ1 controls. Version 1 has a
128-image ceiling and no *whole* response. Its typed other-writer door
reports success without response bytes.

### Reproduce the first count

From the worktree root, use the native debug build and the default
`CMP2_LONG_EVERY` cadence.

```sh
export CARGO_BUILD_JOBS=8 CARGO_NET_OFFLINE=true
unset CMP2_LONG_EVERY
core() {
  cargo test --offline --locked --manifest-path snapback4/Cargo.toml \
    -p snapback4-core --lib "$@"
}
core numbered2::tests::first_count -- --ignored --nocapture
core numbered2::tests::statement_counts -- --nocapture
sample=snapback4/crates/snapback4-core/src/engine/numbered2/v1_samples.py
mkdir -p snapback4/target
python3 "$sample" > snapback4/target/sql2-v1-ten.jsonl
python3 "$sample" --batch --body 256 > snapback4/target/sql2-v1-batch.jsonl
EQ1_IN="$PWD/snapback4/target/sql2-v1-ten.jsonl" \
  core numbered_wire_choice_normalizations -- --ignored --nocapture
EQ1_IN="$PWD/snapback4/target/sql2-v1-batch.jsonl" \
  core numbered_wire_choice_normalizations -- --ignored --nocapture
core numbered_cost_sample -- --nocapture
```

The V1 input fixture changes the expected served cut to make the
existing EQ1 test print its trace count. The test then restores the
dense cut and verifies the entire reply against the expected bytes.
