# Notes road wire, version 1

Integers are unsigned and big-endian. A count or byte length is a u16.
Text is length-prefixed UTF-8. A packet is at most 512 KiB. The receiver
checks counts, lengths, tags, text, field order where specified, and exact
end of packet. A submission with a readable envelope and a valid digest
but an invalid operation payload gets an ordered refusal. An unreadable
envelope is a packet error.

| Record | Fields in order |
| --- | --- |
| Request | tag 1 (u8), incarnation (u64), installation (16 B), base cut (u64), strict acknowledged frontier (u64), submission count (≤64), submissions |
| Submission | number (u64), write ID (16 B), digest (32 B), chain (32 B), operation byte length (≤4,229), operation bytes |
| Operation | tag (u8), nonempty ID (≤128 B), title (≤4,096 B) for add (0) or replace (1), or append text (≤4,096 B) for append (3). Remove (2) has no payload. |
| Response | tag 2 (u8), reply (u8), incarnation (u64), installation (16 B), request base cut (u64), served cut (u64), decided through (u64), chain (32 B), image count (≤128), images, outcome count (≤192), outcomes |
| Image | nonempty ID (≤128 B), presence (u8), title (≤64 B) and body (≤256 B) if present (1). Absent (0) is a tombstone. Images are strictly increasing by ID. |
| Outcome | number (u64), outcome tag (u8), reason (u8) only for a refusal. Outcomes are strictly increasing by number. |

Reply tags are sync (0), gap (1) and chain mismatch (2). A gap or
mismatch returns the current cut, frontier and chain with empty images
and outcomes. Outcome tags are accepted without a row write (1), accepted with a
write (2), or refused (3).
Refusal reasons are title too long (1), missing note (2), ID already
exists (3), malformed operation (4), write ID conflict (5), and body
too long (6). The append limit applies to the resulting UTF-8 byte length.

The response carries the latest image or tombstone for every ID written
after its base and at or before its served cut. The accepted write bit
denotes the one partition. A response also carries the unacknowledged
outcomes and the verdicts of any already acknowledged submissions
presented again. Their numbered proofs and verdicts survive collection
of the unacknowledged outcome records. The server checks the run's
chain before using those verdicts. It fixes the row images, frontier
and chain together while it has its single mutable turn. The next
request only acknowledges a frontier certified by a strict client
commit.

SHA-256 inputs are concatenated in order.

| Hash | Input |
| --- | --- |
| Initial chain | ASCII `road1/chain`, installation, incarnation |
| Submission digest | ASCII `road1/submission`, write ID, exact operation bytes |
| Next chain | Previous chain, submission digest |
| Client write ID | First 16 bytes of SHA-256 of ASCII `road1/write`, installation, number |

The fixture uses the in-process call as transport. The protocol has no
session negotiation, transport authentication or replacement frames.
