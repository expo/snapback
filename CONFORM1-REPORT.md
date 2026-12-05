CONFORMS

## First count

The SQLite Notes server from Snapback `2596c0cb16` gave a reply accepted
by exact3 at `c48b0d74d6db333a67ceffe9e641b111477a87d5` for all
**60,000 generated calls across 90 histories, including 1,561 stopped calls**.
Like exact3's `control_conforms`, this starts at seed 1 with a budget of
20,000 generated calls at each limits value and uses the suite's default
history lengths. The suite also accepted its five handwritten histories
before each limits run. The counts in the table cover generated calls.

| RUN / KEPT / ROWS / GONE | Equal calls | Histories | Stopped calls |
| --- | ---: | ---: | ---: |
| 64 / 192 / 256 / 256 | 20,000 | 30 | 301 |
| 2 / 4 / 2 / 2 | 20,000 | 30 | 644 |
| 2 / 6 / 4 / 3 | 20,000 | 30 | 616 |

From the Snapback worktree root, use these commands. The initial build
omitted `--locked` to generate the harness lockfile.

```sh
unset SYNC_CHECK_LONG_EVERY
export CARGO_BUILD_JOBS=4 CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0
harness=snapback6/conform
conform() {
    cargo run --offline --locked --manifest-path "$harness/Cargo.toml" -- "$@"
}
conform first
```

The restored server repeated the same first count with the locked command.

The first and larger counts use SQLite WAL with `synchronous=NORMAL`
set after every engine open and before the Notes transactions. Stop
choices follow SQL2's policy. An even choice commits and loses the
reply. An odd choice rolls back and loses the reply. Both paths close
and reopen the file. The suite carries both reference states until a
reply distinguishes them.

## Differences and corrections

No reply differences surfaced, so no §5 behavior needed correction.
The engine tests and the harness share the extracted `numbered2/server.rs`.
The request and other-writer function bodies match the starting revision
byte for byte. Both use the engine's file-backed `Store` and writer
transaction. The harness uses the core's debug-only test support to
access the transaction's SQLite connection.

The current §5.1 explicitly caps configured limits at 65,535, which
the server's positive `u16` limits already enforce. The changes to
outcome-reason readability in §5.2 and caller-supplied keys in §5.7
concern the reader and client. The server already applies the supplied
operation key and emits the reason given by the Notes rule.

## Larger count

`conform larger` accepted **1,200,000 calls across 1,680 histories,
including 29,804 stopped calls**, with SQLite WAL and
`synchronous=NORMAL`.

| Initial seed | RUN / KEPT / ROWS / GONE | Equal calls | Histories | Stopped calls |
| ---: | --- | ---: | ---: | ---: |
| 1 | 64 / 192 / 256 / 256 | 200,000 | 280 | 2,536 |
| 1 | 2 / 4 / 2 / 2 | 200,000 | 280 | 6,156 |
| 1 | 2 / 6 / 4 / 3 | 200,000 | 280 | 6,129 |
| 1,001 | 64 / 192 / 256 / 256 | 200,000 | 280 | 2,603 |
| 1,001 | 2 / 4 / 2 / 2 | 200,000 | 280 | 6,248 |
| 1,001 | 2 / 6 / 4 / 3 | 200,000 | 280 | 6,132 |

## Changed servers

The suite refused all three patches. Each ran separately through
`conform first` with WAL and `synchronous=NORMAL`. The call numbers below are one-based. For
generated cases, the suite also gives the call number within the
limits run. [changed-servers.patch](snapback6/conform/changed-servers.patch)

- **TitleCountsCharacters.** §5.3 says a row's title is at most 64
  bytes and an add with a longer title is refused. The patch counts
  characters. At `2 / 4 / 2 / 2`, handwritten history
  `title-of-33-two-byte-characters` call 1 sends an other-writer add
  of `"k"` with 33 copies of `é` (66 bytes). The suite's
  `other.result` differs. The changed server gives `other.result=1`.
  The reference gives `other.result=2 other.reason=1`.
- **GapReturnsMismatch.** §5.5 row 4 says first number minus one above
  `frontier` gives a gap. The patch sends a mismatch. At
  `64 / 192 / 256 / 256`, seed 5 call 1,886 (3,486 in the limits run)
  is `request inst ffffffff base 377 ack 63 first 158 chain 5e037981 []`.
  The suite's `kind` differs. The changed server gives `kind=mismatch`.
  The reference gives `kind=gap`, with frontier 64.
- **FloorIsInclusive.** §5.5 says a base below `floor` makes the
  response whole. The patch includes equality at a nonzero floor.
  At `2 / 4 / 2 / 2`, seed 5 call 43 (1,643 in the limits run) is
  `request inst ed454d6f base 5 ack 2 first 5 chain 68a5936a`, with
  one 256-byte append to `note-f5b42cc1a967739b58cb2df5a21462a7`.
  The suite's `kind` differs. The changed server gives `kind=whole`
  and zero images. The reference gives `kind=changes` and two
  removals, `"k3"` and `"n2"`. Both give the same three outcomes.

The harness uses the suite's `describe_call` and `describe_reply` on
the original failing call. It uses the suite's `nearest`, which
calls `first_difference`, to describe the first differing field.
The suite also prints the shortened history. To reproduce the runs
and restore each patch, use the `conform` function above.

```sh
(
    set -eu
    for name in TitleCountsCharacters GapReturnsMismatch FloorIsInclusive; do
        (
            patch="$harness/target/$name.diff"
            log="$harness/target/$name.log"
            awk -v name="$name" '$0 == "# BEGIN " name { active=1; next }
                $0 == "# END " name { exit } active' \
                "$harness/changed-servers.patch" > "$patch"
            git apply --check "$patch"
            git apply "$patch"
            trap 'git apply -R "$patch"' EXIT
            status=0
            conform first > "$log" 2>&1 || status=$?
            test "$status" -eq 1
            rg '^First differing field' "$log"
            rg '^First miss|^numbered2:|^Nearest of|^NORMAL initial seed' "$log"
        )
    done
    git diff --exit-code HEAD -- snapback4/crates/snapback4-core/src/engine/numbered2
)
```

## SQLite statements

The engine's statement trace gives the same nine measurements as SQL2
on the restored code. These measurements use the shipped WAL and
`synchronous=FULL` settings.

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

`core numbered` includes the V2 statement trace and the V1 EQ1 trace.
It passed 28 tests with seven ignored. The two explicit V1 fixtures
below passed and measured the remaining V1 rows. The V1 writer door
is typed and has no wire reply bytes.

```sh
harness="$PWD/snapback6/conform"
mkdir -p "$harness/target/statement-db"
export CARGO_BUILD_JOBS=4 CARGO_INCREMENTAL=0 CARGO_PROFILE_TEST_DEBUG=0 CARGO_PROFILE_TEST_OPT_LEVEL=0
export CARGO_TARGET_DIR="$harness/target"
export NUMBERED2_DB_ROOT="$harness/target/statement-db"
export TMPDIR="$NUMBERED2_DB_ROOT"
core() {
    cargo test --offline --locked --manifest-path snapback4/Cargo.toml \
        -p snapback4-core --lib "$@"
}
core numbered -- --nocapture --test-threads=1
sample=snapback4/crates/snapback4-core/src/engine/numbered2/v1_samples.py
python3 "$sample" > "$harness/target/v1-ten.jsonl"
python3 "$sample" --batch --body 256 > "$harness/target/v1-batch.jsonl"
for sample in ten batch; do
    EQ1_IN="$harness/target/v1-$sample.jsonl" \
        core numbered_wire_choice_normalizations -- --ignored --nocapture --test-threads=1
done
```

## Shipped SQLite profile

`conform shipped` compared WAL with the engine's `synchronous=FULL`
setting against WAL with `synchronous=NORMAL` on the same **50,000
generated calls across 70 histories, including 627 stopped calls**.
The two profiles gave identical replies byte for byte and both passed
the exact3 check. This run started at seed 1 with limits
`64 / 192 / 256 / 256` and also passed the five handwritten histories
at their suite-defined limits.

## Dependency and verification

The standalone manifest points to
`../../../exact3-wt-sb6conf1/sync/conformance`. Cargo resolves inherited
fields from the exact3 workspace and builds `sync/reference` as a
transitive dependency. The checkout was clean at the named revision.
All Cargo commands ran serially with four build jobs and offline.
The registry cache supplied every dependency.

Portable options include a Cargo Git dependency pinned to an exact3
revision, a pinned submodule with a path dependency, or publishing
versioned exact3 conformance and reference crates and pinning those
versions. This lane leaves the choice open.

The first legacy test build exposed a limits-type mismatch in the state
audit. The adapter now converts the old checker's limits to the server
type before comparing them with persisted limits. Scoped Rust formatting,
`git diff --check`, and `./ref-check --verbose` passed. Generated
databases lived under the harness target and were removed after each run.
The run logs are in `snapback6/conform/target/`.

## Needs from others

No observed call required a ruling on §5.

## Not done

Process termination and power-loss testing. The stopped calls in this
lane use transaction commit or rollback followed by closing and reopening
the SQLite file.
