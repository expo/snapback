# READY

## First count

Lane started at 23:34 PST on 2026-11-29 at `4919515651`, branch
`sb6/wire2`. The first count used 50,000 calls from seed 1 at RUN 64,
KEPT 192, ROWS 256 and GONE 256. In this pass a stopped call always
commits before the store closes and reopens.

The adapter uses the engine's existing file-backed SQLite store and write
transaction. The version 2 page governs the codec and decisions. Statement
counts use EQ1's SQLite statement trace.
[WIRE.md](snapback6/wire2/WIRE.md) · [EQ1](EQ1-REPORT.md)

**Passed all 50,000 calls.** Seed 1, 70 histories, 571 stopped calls,
and up to eight carried reference states. Wall time was 4.551 s
(10,987 calls/s). PID 24554 completed normally. Its output is in
`snapback4/target/sql2-first.log`.

| Call | V1 statements | V2 statements | V1 reply bytes | V2 reply bytes |
| --- | ---: | ---: | ---: | ---: |
| Send one add | 37 | 15 | 106 | 114 |
| Replay the same request | 12 | 11 | 106 | 114 |
| EQ1 add, rename, append | 77 | 21 | 128 | 136 |
| Replay the EQ1 request | 14 | 11 | 128 | 136 |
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
profile-owned Notes tables and projected SQL reads. The totals therefore
include the different Notes execution paths. EQ1's 77 statements for the
send and 14 for replay came from **three** decisions, add/rename/append.
Both workloads above were measured with matched inputs. Version 1 caps replies at 128 images and refuses excess.
Its typed other-writer door reports success without response bytes.
[EQ1 cost sample](EQ1-REPORT.md#cost-against-the-first-pass-sqlite-sample)

### Reproduce the first count

From the worktree root, use the native debug build and the default
`CMP2_LONG_EVERY` cadence.

```sh
export CARGO_BUILD_JOBS=8 CARGO_NET_OFFLINE=true
unset CMP2_LONG_EVERY CMP2_ROUND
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

## Three limits and stopped calls

The first count and statement table were committed at `0f1b22e95d` at
23:44 PST, about ten minutes into the lane. With the second policy,
even choices commit and odd choices roll back. Both paths discard the
computed reply and reopen SQLite. The focused stop test passed on both
doors. It checks a stopped two-operation request that also acknowledges
an earlier verdict, then a stopped removal.

**Passed all 1,200,000 calls.** There were 280 histories in each
200,000-call run, 29,804 stopped calls in total, and up to eight carried
reference states. Wall time was 184.11 s (6,518 calls/s overall).
PID 43566 completed normally. Output is in
`snapback4/target/sql2-three.log`.

| Initial seed | RUN / KEPT / ROWS / GONE | Calls | Stopped calls | Seconds | Calls/s |
| ---: | --- | ---: | ---: | ---: | ---: |
| 1 | 64 / 192 / 256 / 256 | 200,000 | 2,536 | 35.618 | 5,615 |
| 1 | 2 / 4 / 2 / 2 | 200,000 | 6,156 | 26.168 | 7,643 |
| 1 | 2 / 6 / 4 / 3 | 200,000 | 6,129 | 30.973 | 6,457 |
| 1,001 | 64 / 192 / 256 / 256 | 200,000 | 2,603 | 29.015 | 6,893 |
| 1,001 | 2 / 4 / 2 / 2 | 200,000 | 6,248 | 23.087 | 8,663 |
| 1,001 | 2 / 6 / 4 / 3 | 200,000 | 6,132 | 39.246 | 5,096 |

```sh
unset CMP2_LONG_EVERY CMP2_ROUND
core numbered2::tests::stopped_calls_commit_or_roll_back_the_whole_transaction
core numbered2::tests::three_limits -- --ignored --nocapture
```

### Default budget

**Passed all 6,000,000 calls** from seed 1, 2,000,000 at each limits
value. There were 8,340 histories, 148,445 stopped calls, and up to
eight carried reference states. Wall time was 1,253.46 s (4,787 calls/s
overall), including the generator, reference server, SQLite calls,
setup and reopen. PID 55022 started at 23:54 PST and completed normally
at 00:15 PST on 2026-11-30. Output is in `snapback4/target/sql2-default.log`.

| RUN / KEPT / ROWS / GONE | Calls passed | Stopped calls | Seconds | Calls/s |
| --- | ---: | ---: | ---: | ---: |
| 64 / 192 / 256 / 256 | 2,000,000 | 24,958 | 516.371 | 3,873 |
| 2 / 4 / 2 / 2 | 2,000,000 | 62,015 | 518.621 | 3,856 |
| 2 / 6 / 4 / 3 | 2,000,000 | 61,472 | 218.466 | 9,155 |

```sh
core numbered2::tests::default_budget -- --ignored --nocapture
```

## State bound

The state audit compares replies and counts every SQLite table after
each call of a single 100,000-call history at each limits value.
**Passed all 300,000 calls** from seed 1, inspecting 30 tables after
every call. Each history reached its KEPT, ROWS and GONE ceilings.
The checker also verifies the exact contiguous verdict interval above
each ACK, a 32-byte chain anchor at ACK, one head, the exact set of
registered installations, no orphan verdicts, and fixed counts in
the engine's own tables. PID 50976 completed normally in 46.29 s.
Output is in `snapback4/target/sql2-bounds.log`.

| RUN / KEPT / ROWS / GONE | Max peers | Max verdicts per peer | Max verdicts total | Max live | Max gone | Calls with floor > 0 | Even / odd stops |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 64 / 192 / 256 / 256 | 5 | 192 | 926 | 256 | 256 | 16,583 | 491 / 526 |
| 2 / 4 / 2 / 2 | 2 | 4 | 8 | 2 | 2 | 18,627 | 1,473 / 1,506 |
| 2 / 6 / 4 / 3 | 4 | 6 | 24 | 4 | 3 | 19,962 | 1,423 / 1,488 |

```sh
core numbered2::tests::bounds::state_bounds -- --ignored --nocapture
```

## Unchanged write

The request replaces a title with the same 64 bytes. Both rows were
created by the other writer before the measured call. The V2 request
uses the current position as its base. The accepted verdict advances
the request position from 2 to 3. The note stays stamped at 2, the
SQLite preupdate observer sees zero note writes, and the reply owes
zero images. The EQ1 V1 control exercises the same replace at base 0
and confirms its wrote verdict and image.

| Wire row bytes | Title / body bytes | V1 statements | V2 statements | V2 comparison statements | V2 row bytes read for equality |
| ---: | --- | ---: | ---: | ---: | ---: |
| 100 | 64 / 32 | 33 | 14 | 1 | 64 |
| 324 (maximum) | 64 / 256 | 33 | 14 | 1 | 64 |

The wire row length includes two 16-bit length fields. The comparison
projects only the stored title, so its logical read is 64 bytes per
call. Pager and filesystem I/O work in pages and are outside this
projection count. V1 always runs its update for this replace and spends zero statements
on equality. Its Quarry serialized row values for these ASCII fixtures are 237 and 462
bytes per full-row projection. The V1 statement trace counts executions
across the request and does not attribute total byte reads. The V2
reply is 103 bytes in both cases.

## Stored bytes

SQLite `dbstat` B-tree payload bytes for isolated records. The row
fixture is key `n`, title `seeded`, empty body. Its add is at position
1, and the removal sample is stamped at position 2. V1's integers use
SQLite's compact representation at these positions. V2 uses fixed
eight-byte ordered BLOBs for positions and per-peer counters.

| Item | V1 payload bytes | V2 payload bytes |
| --- | ---: | ---: |
| Registered installation with no pending verdicts | 62 | 69 |
| One kept accepted add verdict | 107 decision + 53 write-ID row = **160** | **61** |
| One kept malformed refusal | 107 decision + 53 write-ID row = **160** | **62** |
| One live row including its indexes and change stamp | 177 row + 154 Quarry indexes + 8 change marker and index = **339** | 20 row + 12 position index = **32** |
| One remembered removal and its indexes | 5 marker + 5 cut index = **10** | 14 row + 12 position index + 12 removal index = **38** |
| Head, one per database | 3 clock bytes at position 1 | 40 including incarnation, floor and limits |

Each profile-only B-tree occupied one 4,096-byte page in these
fixtures, six pages per profile. This payload accounting excludes
SQLite page and WAL overhead, the V1 custody witness, and Quarry's
separate change history. The V1 fixture also created a 195-byte
`_log` cell for the add.

The V2 acknowledgement fixture spends 12 statements to acknowledge its
one kept verdict, down to zero verdict cells. The V1 empty-reply ACK
control in the first-count inputs takes 11 statements and keeps its
decision evidence. V2 records the ACK chain anchor and executes a
prefix DELETE to enforce §5.4. The storage fixture checks that the
installation payload is still 69 bytes after this prune.

At GONE 3, the other-writer removal executes 11 statements both with
and without evicting a marker. The removal adds one DELETE RETURNING
statement to handle the retention rule, and the selected index costs
12 payload bytes per one-byte removal key in this fixture. A refresh
strictly below the resulting floor executes 9 statements and returns
*whole*. A refresh exactly at the floor returns the three retained
removals.

### Reproduce the unchanged write and stored bytes

Use the V1 sample commands in the first count for the 33-statement
replace on both row sizes and the 11-statement ACK control. The
following commands measure V2 and inspect the closed V1 fixture.

```sh
core numbered2::tests::measurements -- --nocapture --test-threads=1
export SB6REAL1_LEGACY_FIXTURE
SB6REAL1_LEGACY_FIXTURE=$(mktemp -d "$PWD/snapback4/target/sql2-v1-store.XXXXXX")
core prepare_numbered_legacy_http_fixtures -- --ignored --test-threads=1
sqlite3 "file:$SB6REAL1_LEGACY_FIXTURE/numbered/store.sqlite?immutable=1" <<'SQL'
.headers on
SELECT name, SUM(ncell) AS cells, SUM(payload) AS payload_bytes,
       SUM(pgsize) AS allocated_bytes
FROM dbstat
WHERE name IN ('r','i','_log') OR name GLOB '_road1_*'
GROUP BY name ORDER BY name;
WITH sizes(body_bytes) AS (VALUES(32),(256))
SELECT 64+body_bytes+4 AS wire_row_bytes,
       length(CAST(json_set(data, '$.Row.title.String', printf('%.*c',64,'t'),
                                 '$.Row.body.String', printf('%.*c',body_bytes,'b'),
                                 '$.Row.bodyBytes.Int', body_bytes) AS BLOB)) AS v1_data_bytes
FROM r CROSS JOIN sizes;
SQL
```

## What the suite needs from the backend

- **Limits.** `Wire::start` receives the four limits and stores them
  with the incarnation in the head row. Every call reads the relevant
  limits from that database. A deployed host can supply configuration at
  provisioning. The request protocol has no configuration field.
- **Starting position.** Start writes the suite's exact unsigned value
  to the same head row. A deployed service needs fixture provisioning or a
  test control to start near exhaustion in a fresh incarnation.
- **Restart.** The adapter drops its SQLite store handle and opens the
  same path. Store startup and process restart are ordinary lifecycle
  operations. A suite outside the process needs authority over that
  lifecycle to issue a restart on demand.
- **Stopped call.** The test chooses a transaction outcome inside the
  adapter, loses the reply and reopens the database. Ordinary traffic
  cannot choose an outcome or force an in-transaction stop. A deployed
  fault run needs control of the serving process and a way to drop the
  reply. Version 2 lets that suite carry both outcomes.
- **Register and other writer.** The suite directly calls registration
  and the Notes writer in the adapter. A deployed integration can use its
  registration and writer entry points. Every writer must stamp its
  changes and advance the same head in its transaction. [WIRE.md §5.8](snapback6/wire2/WIRE.md#58-what-a-backend-must-be-able-to-do)

The adapter added its own tables in the engine store. The reference check
required zero changes to the existing engine's store or reads. Actual
process termination inside a call is outside this lane.

## Readings of the page

The §5.1 lower bound and §5.2 count width leave two readings of how large
a configured limit can be. The checker and adapter use four unsigned
16-bit values. No tested reply needed a choice between readings.
[SQL2-UNDECIDED.md](SQL2-UNDECIDED.md)

## Verification and commits

- `0f1b22e95d` records commit-only equality and the statement table.
- `f01664fa26` implements and checks both stop outcomes, bounds, and
  storage measurements. The serial `numbered` suite passed 28 tests with 7 ignored.
  The scoped Rust format check and `git diff --check` passed. LLP ref-check
  passed with no errors.
- `b1bd2c2a3c` adds the measured V1 malformed verdict. The three storage
  and write measurement tests passed. PID 59084 completed normally.
- `d25c9c50b5` adds the matched EQ1 sample. The serial numbered suite
  passed all 28 enabled tests again. PID 67387 completed normally.
- The commit-only count passed again on the final server fixture.
  The normal dependency tree has no reference packages, and the existing
  V1 module and both Snapback 6 workspaces retain their original contents.
- This report's final commit records the completed default-budget run.
  The work finished about 41 minutes into the lane. All recorded runs
  exited.

```sh
core numbered -- --nocapture --test-threads=1
./ref-check --verbose
```
