# Notes road wire, version 1

This file is the whole contract between a Notes client, its app and its
server for one partition. A third implementation should need nothing else.
Where a rule leaves a choice, it says so; anything it does not promise is not
promised.

## Packets

Integers are unsigned and big-endian. A count or byte length is a u16.
Text is length-prefixed UTF-8. A packet is at most 512 KiB. The receiver
checks counts, lengths, tags, text, field order where specified, and exact
end of packet; a packet that fails any of these is a packet error. A
submission with a readable envelope and a valid digest but an invalid
operation payload is decided as a refusal (malformed operation), not a packet
error.

| Record | Fields in order |
| --- | --- |
| Request | tag 1 (u8), incarnation (u64), installation (16 B), base cut (u64), acknowledged frontier (u64), submission count (≤64), submissions |
| Submission | number (u64), write ID (16 B), digest (32 B), chain (32 B), operation byte length (≤4,229), operation bytes |
| Operation | tag (u8), nonempty ID (≤128 B), title (≤4,096 B) for add (0) or replace (1), or append text (≤4,096 B) for append (3). Remove (2) has no payload. |
| Response | tag 2 (u8), reply (u8), incarnation (u64), installation (16 B), request base cut (u64), served cut (u64), decided through (u64), chain (32 B), image count (≤128), images, outcome count (≤192), outcomes |
| Image | nonempty ID (≤128 B), presence (u8), title (≤64 B) and body (≤256 B) if present (1). Absent (0) is a tombstone. Images are strictly increasing by ID. |
| Outcome | number (u64), outcome tag (u8), reason (u8) only for a refusal. Outcomes are strictly increasing by number, nonzero, and at most the decided frontier. |

A response's served cut is at least its base and its frontier. Reply tags
are sync (0), gap (1) and chain mismatch (2); a gap or mismatch carries no
images and no outcomes. Outcome tags are accepted without a row write (1),
accepted with a write (2), or refused (3). Refusal reasons are, in this order:
title too long (1), missing note (2), ID already exists (3), malformed
operation (4), write ID conflict (5), and body too long (6).

An otherwise legal request is at most 276,459 bytes and an otherwise legal
response at most 60,246, so the 512 KiB bound is reached only by padding;
both receivers refuse a packet of more than 512 KiB.

SHA-256 inputs are concatenated in order.

| Hash | Input |
| --- | --- |
| Initial chain | ASCII `road1/chain`, installation, incarnation |
| Submission digest | ASCII `road1/submission`, write ID, exact operation bytes |
| Next chain | Previous chain, submission digest |
| Default write ID | First 16 bytes of SHA-256 of ASCII `road1/write`, installation, number |

The fixture uses the in-process call as transport. The protocol has no
session negotiation, transport authentication or replacement frames.

## The server

1. **Peers.** The server has one incarnation and a set of registered
   installations, each with its own numbered history. A request from another
   incarnation or an unregistered installation is refused as a wrong peer and
   changes nothing.
2. **Base and acknowledgement.** A request whose base is above the latest
   cut, or whose acknowledgement is above that installation's decided
   frontier or above the request's base, is refused as a wrong base and
   changes nothing. A cut names one snapshot: cuts increase with each
   decision and each other-writer change, and a repeated cut names the same
   snapshot. A fresh server is at cut 0; how far apart later cuts are is the
   server's choice.
3. **The run.** An empty run is legal. A run's first number is not zero
   (a packet error). If it is above the frontier plus one, or the numbers are
   not consecutive, the reply is a gap. Each submission's digest must be the
   digest of its write ID and operation bytes, and its chain the next chain
   from the previous submission (from the recorded chain at the number before
   the first); a number already decided must carry exactly the recorded write
   ID, digest and chain. Any failure is a chain mismatch. A gap or mismatch
   returns the current cut, frontier and chain and changes nothing.
4. **Bounds.** If the outcomes or images the reply would owe exceed their
   envelope, the exchange refuses with too many changes before changing
   anything. The in-process exchange returns that refusal outside the
   response packet. A legal request of 64 submissions goes through the same
   door as any other.
5. **Acknowledgement.** The stored acknowledgement becomes the larger of the
   stored one and the request's. Outcomes at or below it may be collected;
   the numbered proofs and verdicts survive collection.
6. **Deciding.** Fresh numbers are decided in number order, each advancing
   the cut. A write ID names one operation across numbers and
   installations: if the server has decided that write ID before with the
   same digest, the number gets the recorded verdict (accepted with its
   write bit, or refused with its reason) and nothing is evaluated again; with
   another digest it is refused as a write ID conflict. Otherwise the
   operation is evaluated. An unreadable operation is refused as malformed.
   When two reasons are true, a reason that depends only on the operation
   (its sizes and shape) comes before one that depends on the rows, and
   within each kind the order of the reason list decides. The append limit
   applies to the resulting body's UTF-8 byte length.
7. **The other writer.** A change by another writer with an empty or
   overlong ID is a packet error; otherwise its refusal reasons are those of
   rule 6. A change that is not refused advances the cut, even when it
   changes no row.
8. **The reply.** A sync reply carries the latest image or tombstone for
   every ID written after its base and at or before its served cut;
   further images must also describe their key at that cut. It carries the
   outcome of every decided number above the stored acknowledgement and the
   verdict of every number at or below it presented again; it may carry
   further true outcomes for numbers already decided, inside the bound of
   192. An untrue or missing outcome is wrong. The write bit must be set
   when the decision changed the key's image and may be set when it did not;
   when it is set the reply carries that key's image. The reply's frontier
   and chain are the installation's, read after its decisions.
9. **Restart.** A restart loses no decision, verdict, write ID record or
   acknowledgement.

## The client

1. **One owner.** The client relies on the byte store's law that a store has
   one live owner. In every faulted case (a store call refused, failed, or
   its return lost) the owner refuses every later call with lost authority,
   without contacting the store, until the store is reopened.
2. **Opening.** `open` has one form, and no caller says an open is durable.
   A fresh store makes two strict commits, the engine's own marking commit
   and the source header, and a reopen makes none. A reopen of another
   incarnation is refused as a wrong peer. A failure of the store directory
   is that store error; a failure opening one collection names that
   collection's id with the remedy of the host failure.
3. **Certification.** After a reopen that finds a pending entry or a kept
   refusal, or a decided frontier above the certified one, admissions,
   drafts typed, requests, `writes()` and `dismiss` are refused as awaiting
   certification until `certify()` has made one strict commit that returned.
   `window`, `draft` and `poll` are answered without a commit. A fresh store
   needs no certification. Certification is one call and one strict commit;
   `certify()` on a certified client whose acknowledgement is behind its
   decided frontier makes the same one commit, and otherwise none.
4. **Handles.** A handle is an installation, a number and a write ID, and
   nothing else. It is given only by an admission whose strict commit
   returned, and by `writes()`. A value the client did not issue has no
   promise beyond the poll rule.
5. **Poll.** `poll` never commits. A handle of another installation is
   *unknown*; before certification every handle is *unknown*. At a number
   above the decided frontier it is *pending* when the log holds that number
   with that write ID, and *not saved* otherwise. At or below the frontier it
   is *refused* with its reason when a refusal is kept at that number, and
   *decided* otherwise.
6. **The listing.** After certification `writes()` returns, in number order,
   every pending entry and every kept refusal: its handle, its state
   (pending, or refused with the reason) and its operation. A refused write
   keeps its whole submission on the device, in the batch that retires it,
   until the app dismisses it. `dismiss(handle)` removes one kept refusal in
   one relaxed commit and does nothing, with no commit, for any other
   handle. An accepted decision leaves nothing: its effect is in the rows.
   Pending entries and kept refusals together number at most 64; the next
   admission is refused with the intent limit and makes no commit.
7. **Admission.** `submit` and `submit_with_write_id` admit an operation at
   the next number in one strict commit; `save` admits an append of the
   note's draft and removes the draft in that same commit. An add's note ID
   is `note-` and the write ID as 32 lowercase hexadecimal digits. The
   default write ID is the hash of installation and number.
8. **Retry.** A caller retries a submit with the same write ID and the same
   operation. A write ID found in the log (pending, or a kept refusal) with
   the same digest returns the handle it has and commits nothing, at any
   fill, a full log included. Found with another digest, including a default
   ID that equals an explicit one already in the log, the call is refused as
   a write ID conflict and commits nothing. Not found, it is admitted at a
   fresh number and the server answers by its rule 6. `save` takes no ID from
   its caller: after a Save whose result is unknown, the draft is the
   evidence. Present, the Save did not commit; absent, it did, and the write
   is in `writes()` or was accepted.
9. **Admission results.** *Saved*, with the handle, when the strict commit
   returned. *Unknown* only when a commit call was made and its return was
   lost. A fault before any commit (a read refused, failed, or its return
   lost) returns that fault, and the write is not saved. A missing draft is
   reported before the log's fill. Validation refusals (an invalid ID, a
   draft over 4,096 bytes) make no commit; an empty draft is a draft.
10. **Requests.** A request carries the installation's incarnation, the
    local cut as its base, an acknowledgement at most the frontier certified
    by a strict client commit, and a run that is a nonempty prefix of the
    pending log whenever that log is nonempty. The final acknowledgement,
    sent with nothing pending, carries the certified frontier.
11. **Install.** A reply of another peer is refused as a wrong peer. A reply
    whose served cut is below the local cut changes nothing. A mismatch
    reply, or a frontier or chain that does not match the local log, is a
    chain mismatch; a gap reply is a gap. A reply based above the local cut
    is an invalid response. A reply at the local cut changes nothing if its
    frontier is the local one and is otherwise invalid. Else every number it
    retires needs its outcome, and an accepted-with-write outcome needs its
    key's image; otherwise the reply is invalid and changes nothing. A reply
    that retires a refusal is installed in one strict commit and certifies
    its frontier; any other in one relaxed commit.
12. **Reads.** `window` returns the confirmed rows with the pending log
    replayed over them, in ascending note ID, a row marked pending when a
    pending entry changed it. More than 256 rows is refused with the window
    limit. `draft` returns a note's draft or none.
