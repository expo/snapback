# Undecided places in WIRE.md (server's door)

Written from two readings of `WIRE.md` before any code. Each entry:
the question, the sentences that bear on it, the readings, the one
this judge chooses and why. Entries are ordered in `REPORT.md` by how
much they could change a verdict; here they are in reading order.
Code marks the chosen reading with `// UNDECIDED n`.

## UNDECIDED 1 — Atomicity of a stopped request exchange
Q: If the server stops mid-request, may a strict prefix of the run's
fresh numbers be decided, and may the acknowledgement be stored
without (or before) the decisions?
Bearings: Rule 4 refuses too-many-changes "before changing anything"
(checks precede effects); rule 6 decides "in number order"; rule 9
loses no decision — none states all-or-nothing for a crash.
Readings: (a) exchange is atomic: stopped ⇒ nothing or everything;
(b) any prefix, ack independent. Chosen: (b) — nothing promises
atomicity, and a judge must accept every outcome the text allows.
Worlds branch over prefix × ack.

## UNDECIDED 2 — Hash input encoding of integers
Q: How are `incarnation` (initial chain) and `number` (default write
ID) encoded in SHA-256 inputs?
Bearings: "Integers are unsigned and big-endian" (Packets); "SHA-256
inputs are concatenated in order." Chosen: 8-byte big-endian, the only
integer encoding the text defines. Affects every chain check.

## UNDECIDED 3 — What `replace` and `add` do to the body
Q: `add` carries a title and no body text; is the new body empty?
`replace` carries a title; does it keep the body or clear it?
Bearings: Operation record (title for add/replace, append text for
append); Image has title and body; client rule 7/12 speak of drafts
appended to a note. Nothing defines the row transition. Chosen: add
creates (title, ""); replace sets the title and keeps the body — the
least destructive reading; append is the only body writer.

## UNDECIDED 4 — Remove/append/replace of a missing note; add semantics
Q: Which operations refuse `missing note` (2), and is removing an
already-absent ID refused or accepted without a write?
Bearings: reason list names missing note and ID already exists
without tying them to operation tags. Chosen: replace/append/remove
of an absent ID → missing note; add of a present ID → ID already
exists. (Accepted-idempotent remove is the rival reading.)

## UNDECIDED 5 — Body-too-long: op-only or row-dependent?
Q: Rule 6 orders op-only reasons before row-dependent ones. Append's
limit "applies to the resulting body's UTF-8 byte length" (row
dependent), yet an append text alone over 256 B exceeds any resulting
body regardless of rows. Against a missing note, which reason?
Chosen: if the note exists, resulting-length check (row-dependent);
if the note is missing and the text alone exceeds 256 B, accept
either missing note (2) or body too long (6). Also applies to
title-too-long vs malformed when a title exceeds the 4,096 B packet
bound: accept the list-order winner (1), noting 4 is arguable.

## UNDECIDED 6 — Write-bit consistency across replies and replays
Q: Rule 8: the bit "must be set when the decision changed the key's
image and may be set when it did not"; rule 6 replays a verdict
"accepted with its write bit". If the image did not change, must the
same number always report the same bit?
Chosen: no — accept 1 or 2 whenever the image did not change, require
2 (plus the key's image in that reply) whenever it did. The recorded
"bit" is read as the image-change fact.

## UNDECIDED 7 — Refusal precedence across rules
Q: When two refusal grounds from different rules hold (malformed
submissions from a wrong peer; wrong base and a gap; gap and bad
digest), which answer must the server give?
Bearings: rule numbering 1→4 and sentence order inside rule 3 suggest
packet > peer > base > gap > mismatch > bounds, but no sentence says
"first". Chosen: enforce that order, except accept either packet
error or wrong-peer/wrong-base when the header is readable and both
grounds independently hold.

## UNDECIDED 8 — Semantics of a base cut never served
Q: "A cut names one snapshot." What snapshot does a base naming no
issued cut value (between two served values, or beyond all known
values while recent cuts are unrevealed) refer to?
Chosen: threshold reading — the latest snapshot whose cut value is
≤ base; where unrevealed spacing makes this a range of versions,
judge owed images leniently (largest base) for sync replies and
generously (smallest base) when justifying too-many-changes, and
accept either wrong-base or processing when "above the latest cut"
is unknowable from observations.

## UNDECIDED 9 — Does a refused other-writer change advance the cut?
Q: Rule 2 says cuts increase "with each decision and each
other-writer change"; rule 7 says a change "that is not refused
advances the cut". Chosen: refused other-writer changes do not
advance the cut (rule 7's implication, the more specific sentence);
fresh-number decisions advance it even when refused (rule 6, "each
advancing the cut", including write-ID replays and conflicts).

## UNDECIDED 10 — Packet error vs malformed inside `other`
Q: For another writer's operation bytes that are structurally broken
(truncated, bad tag, trailing bytes, bad UTF-8), is the answer a
packet error or refusal reason 4? Rule 7 makes only empty/overlong
ID a packet error and borrows rule 6's reasons otherwise.
Chosen: empty/overlong ID (readable length prefix) ⇒ packet error
only; title/text over 4,096 B ⇒ refusal 4 (or 1 per UNDECIDED 5);
other structural breakage ⇒ accept either packet error or refusal 4.

## UNDECIDED 11 — Served cut when nothing changed
Q: May a sync/gap/mismatch reply serve a cut value larger than the
last revealed one when no decision or change intervened (same
snapshot, new value)? "Cuts increase with each decision…" does not
say *only* then. Chosen: allow it; record the new value as naming the
same snapshot. A repeated value must name the same snapshot (rule 2).

## UNDECIDED 12 — Response echo fields
Q: Must a response's incarnation, installation and request-base-cut
echo the request's, and must gap/mismatch served cut equal the
*current* cut? The Response record names the field "request base cut"
and rule 3 says gap/mismatch "returns the current cut, frontier and
chain". Chosen: yes — echo exactly; frontier and chain exactly the
installation's current ones; served cut consistent with the current
snapshot under UNDECIDED 8/11.

## UNDECIDED 13 — "Written after base" for owed images
Q: Is an ID owed an image if it was written in the window but its
image at the served cut equals its image at the base (written, then
written back)? And do no-change acceptances (append of "", replace
with the same title) count as writes?
Chosen: owed iff the ID's image *changed* at some version in
(base, served]; no-change acceptances do not owe an image (rule 8's
write-bit sentence still lets the server include one).

## UNDECIDED 14 — UTF-8 validity of IDs, titles, bodies
Q: "Text is length-prefixed UTF-8" — are note IDs text? Is invalid
UTF-8 in an operation a packet error or malformed operation?
Bearings: a submission with "a readable envelope and a valid digest
but an invalid operation payload is decided as a refusal (malformed
operation), not a packet error"; receivers check "text". Chosen: IDs
and titles are text; in requests/responses invalid UTF-8 in the
envelope-level records is a packet error, inside an operation payload
it is malformed operation; image text in a response must be UTF-8.

## UNDECIDED 15 — Title limit 64 vs 4,096; body limit 256
Q: Operation titles may be 4,096 B at packet level but images carry
title ≤64 B and body ≤256 B. Are refusal reasons 1 and 6 exactly
"title >64 B" and "resulting body >256 B"?
Chosen: yes — the image bounds are the only smaller bounds the text
states, and reasons 1/6 must attach to something. Byte length, not
char count (rule 6 says byte length for append; symmetry for title).

## UNDECIDED 16 — Bounds refusal counts: owed before or after ack?
Q: Rule 4 triggers when "the outcomes or images the reply would owe
exceed their envelope". Owed outcomes are computed against the stored
acknowledgement — before or after rule 5's update?
Chosen: after (the reply's own rule 8 uses "the stored
acknowledgement" post-update; rule order 5 before 8). Owed outcomes
= decided numbers above the new stored ack, plus re-presented numbers
at or below it; owed images per UNDECIDED 13 at the post-decision cut.
