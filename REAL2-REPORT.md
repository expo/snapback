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

In progress.

## Commands and commits

- `2da4524562` — merge `sb6/road`.
