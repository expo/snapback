## 5. The numbered wire, version 2

*(Draft for LLP 1203.000 §5 and §6. It replaces both.)*

A server is a function. Its state is decided by the calls made at its doors, in order, and for a state and a request there is one reply, byte for byte. So a server conforms when its replies equal the reference server's on the same calls (§8), and nothing here says *may*. The client's choices (how much of its log to send, when to acknowledge) are inputs to the function.

### 5.1 Limits

| Name | Version 1 | What it bounds |
|---|---|---|
| RUN | 64 | operations in a request |
| KEPT | 192 | verdicts a server keeps for one installation, and outcomes in a reply |
| ROWS | 256 | live rows in the collection, and images in a reply |
| GONE | 256 | removed keys a server remembers |

A limit is at least 1, is the server's and does not change in an incarnation: the search of §3.7 runs the same rules at 2, 4, 2 and 2, and a count is in range by the limits of the server that reads it. The suite of §8 holds a server to its replies at version 1's limits, at the search's, and at 2, 6, 4 and 3: where two limits are equal, or GONE is not below ROWS, a server that read one limit for another or remembered a removal too long would send the same bytes. The byte bounds of text and of an operation do not scale.

### 5.2 Packets

Integers are unsigned and big-endian. A count or a byte length is 16 bits. Text is a length and that many bytes of UTF-8. A packet is read strictly: a count, length or tag out of range, text that is not UTF-8, or a byte after the last field makes it unreadable. Out of range are a response kind above 4, a presence other than 0 or 1, a verdict other than 1 or 2, a refusal's reason outside 1 to 5, and an outcome's reason that is not one of the collection's rule (§5.3).

| Record | Fields in order |
|---|---|
| Request | tag 1 (8 bits); incarnation (64); installation (16 bytes); base (64); acknowledged (64); first number (64); chain (32 bytes); operation count (at most RUN); operations |
| Operation | byte length (0 to 4,229); that many bytes |
| Response | tag 2 (8); kind (8); incarnation (64); installation (16 bytes); the request's base (64); position (64); frontier (64); acknowledged (64); chain (32 bytes); image count (at most ROWS); images; outcome count (at most KEPT); outcomes |
| Image | key (text, 1 to 128 bytes); presence (8 bits: 1 present, 0 removed); if present, the row in the collection's codec |
| Outcome | number (64); verdict (8 bits: 1 accepted, 2 refused); for a refusal, reason (8) |
| Refusal | tag 3 (8); reason (8 bits: 1 unreadable, 2 wrong peer, 3 wrong base, 4 too many, 5 exhausted) |

A request whose first number is 0, whose last number would pass 2^64 − 1, or one of whose operations states a byte length above 4,229, is unreadable. Refusal reasons of the rule are numbered in §5.3; 5 is not one of them. Response kinds are *changes* (0), *gap* (1), *mismatch* (2), *whole* (3) and *stale* (4). Images are in ascending key order and outcomes in ascending number: a response that repeats a key or a number, or has either out of order, is unreadable. Text is compared and ordered by its bytes, and nothing normalizes it. Every response repeats the request's incarnation, installation and base.

**Hashes** are SHA-256 over the concatenation of their inputs, integers as 8 bytes big-endian.

| Value | Input |
|---|---|
| `chain(0)` | ASCII `numbered/1/chain`, installation, incarnation |
| `chain(n)` | `chain(n − 1)`, then the 32 bytes of a second hash: SHA-256 over ASCII `numbered/1/operation` and the exact bytes of operation *n*, without its length field |

A request carries one chain value: the client's `chain` at the last number of its run. An empty run's last number is first number − 1, here and in every rule below.

### 5.3 The rule

The collection supplies `apply(rows, operation bytes)`, a pure function that returns *refused* with a reason, *unchanged*, or *changed* with one key's new image or its removal. It never leaves more than ROWS rows. Operation bytes that are not an operation of the collection are *refused* as malformed; they are not an unreadable packet, so a client cannot stop its own log with one.

For Notes an operation is a tag (8 bits), a key (text, 1 to 128 bytes) and, for add (0) and replace (1), a title or, for append (3), a text, each at most 4,096 bytes; remove (2) has no more. A length outside these bounds, another tag, text that is not UTF-8 or a byte after the last field is not readable as an operation. A row is a title (text, at most 64 bytes) and then a body (text, at most 256 bytes). An operation's fields are in the order given.

| Operation | In order, the first that holds |
|---|---|
| any | not readable as above: refused, malformed (4) |
| add | title over 64 bytes: refused, title too long (1). Key present: refused, exists (3). ROWS rows present: refused, full (7). Else changed: the title and an empty body |
| replace | title over 64 bytes: refused (1). Key absent: refused, missing (2). Title equal to the row's: unchanged. Else changed: the new title and the row's body |
| remove | key absent: unchanged. Else changed: removed |
| append | key absent: refused (2). Text empty: unchanged. Body and text over 256 bytes together: refused, body too long (6). Else changed: the row's title, and its body with the text after it |

### 5.4 The server's state

- its incarnation, and the registered installations;
- `position`: where the server started (0, or a suite's choice, §5.6) and the count of events since. An event is a decision, whatever its verdict, or another writer's change that changed a row;
- the live rows, and for each the position of its last change. A key is live or removed and never both: a removed key is absent to `apply`, and an add of it makes it live;
- the removed keys with the position of each removal, the GONE newest of them, and `floor`: the position of the newest removal it has dropped for being beyond GONE, 0 when it has dropped none. An add of a removed key forgets its removal and leaves `floor` as it was. After every removal, at either door, while more than GONE are remembered the oldest is dropped and `floor` becomes its position;
- for each installation: `frontier` (its last decided number), `acknowledged`, and for each number from `acknowledged` to `frontier` its `chain` value and, above `acknowledged`, its verdict.

A fresh server has no rows, remembers no removal, has `floor` 0 and no installation, and is at position 0 unless a suite started it elsewhere. An installation is registered at frontier 0 and acknowledged 0.

### 5.5 A request

The first row that holds decides the reply. Rows 1 to 8 change nothing. Rows 4 and 5 leave first number − 1 from the stored `acknowledged` to `frontier`, where §5.4 keeps its chain value, so row 6 has the value it starts from.

| | Condition | Reply |
|---|---|---|
| 1 | the packet is unreadable | refusal: unreadable |
| 2 | another incarnation, or an installation not registered | refusal: wrong peer |
| 3 | base above `position`; or the request's acknowledged above `frontier` or above first number − 1 | refusal: wrong base |
| 4 | first number − 1 above `frontier` | response: gap |
| 5 | first number − 1 below the stored `acknowledged` | response: stale |
| 6 | the chain computed from the kept `chain(first − 1)` over the run differs from the kept value at one of the run's numbers up to `frontier`, or at the run's last number from the request's | response: mismatch |
| 7 | `position` plus the count of numbers above `frontier` passes 2^64 − 1 | refusal: exhausted |
| 8 | the run's last number, or `frontier` if greater, is more than KEPT above the greater of the stored `acknowledged` and the request's | refusal: too many |
| 9 | otherwise | the server decides, then answers |

**Deciding**, as one change that a stop leaves whole or absent: the stored `acknowledged` becomes the greater of itself and the request's, and the verdicts at or below it and the chain values below it are dropped. Then each number above `frontier`, in order: `position` grows by one; `apply` gives its verdict; a changed row or removal takes that position; the number's verdict and chain value are kept; `frontier` becomes that number.

**Answering**, from the state after deciding:

- Every response carries the server's `position` and the installation's `frontier`, `acknowledged` and chain at `frontier`. A gap, a mismatch and a stale response carry an image count of 0 and an outcome count of 0.
- Otherwise the outcomes are the kept verdicts of every number above `acknowledged` through `frontier`, as first decided. The owed keys are those, live or removed, whose last change is above the request's base. If the base is below `floor`, or the owed keys are more than ROWS, the response is *whole*: every live row and no removal. Else it is *changes*: every owed key, a removal with presence 0.

### 5.6 The other doors

A suite reaches a server through a request and five more doors. They are how a suite drives a server, and no client uses them.

- **Start** a fresh server (§5.4) with an incarnation, the four limits and a position. A position other than 0 is how a suite shows row 7 and the last reply of the other writer's door: no calls bring a server near 2^64 − 1. A server started again inside a history, with the incarnation it had, is a server put back to an earlier state (§5.9).
- **Register** an installation. Registering one already registered changes nothing. How an installation comes to be registered, and how its host learns the incarnation, is the backend's (a sign-in, a provisioning call): version 1's wire has no packet for either, and until then its requests are refused as wrong peer.
- **Another writer's change**: operation bytes, judged by `apply`. Refused or unchanged: nothing changes. Changed: `position` grows by one and the row or removal takes it. The door returns one byte, 0 unchanged, 1 changed or 2 refused, and for a refusal the reason. At `position` 2^64 − 1 the operation is judged as ever, and one that `apply` answers *changed*, a removal included, is not made: the door returns 2 with reason 5, which the rule never gives.
- **Restart.** Nothing in §5.4 is lost.
- **A call stopped inside**: a request or another writer's change whose reply is lost, followed by a restart. A suite holds a real server to it by ending its process inside the call.

A call stopped inside is left whole or absent. Which of the two is the server's to say and nothing on the wire says it, so a suite that stops a server inside a call carries both states, the call made and the call not made, until a reply tells them apart. A stop while states are carried branches each of them. The server conforms when its replies from then on are those of one of them.

### 5.7 What the client owes

- **A request** carries its incarnation and installation; its position as base; as acknowledged, its frontier at its last strict commit; its frontier + 1 as first number; a leading part of its pending log, of any length to RUN and not empty while the log is not; and its chain at the run's end.
- **A reply** is applied by `install`, which answers the first row that holds. *L* and *F* are the client's last saved number and frontier (§3.3).

| | The reply | `install` answers |
|---|---|---|
| 1 | a refusal packet | *refused by the server* with its reason |
| 2 | not a readable response, or one for another installation | *not a reply to this store* |
| 3 | another incarnation | *wrong peer* |
| 4 | a gap or a mismatch; a frontier above *L*; or an `acknowledged` above *F* | *copied store* (§9) |
| 5 | stale; or a position not above the client's | *nothing new* |
| 6 | *changes* with a base above the client's position; a frontier below *F*; a chain that is not the client's own at that frontier; a number above *F* through the frontier with no outcome; or *changes* whose images would leave more than ROWS rows | *not a reply to this store* |
| 7 | otherwise | *installed* |

  Readable is §5.2's reading and no more: a response that no server of §5.5 sends, such as a gap that carries images, is judged by the table as it stands. Rows 1 to 6 change nothing, and nothing is remembered of them: a later reply is judged on its own. A stale response answers a request the client sent before it acknowledged, delivered late. Row 7 is one batch: the images (a *whole* response replaces every row), the position, the frontier, the removal of each entry above *F* through the frontier, and each of those the response refuses kept with its reason. An outcome at or below *F* is not read. The batch is strict when it keeps a refusal.
- **Row 8 of §5.5 never refuses this client.** The limit on its pending actions and kept refusals together (§3.3: 64 in version 1, 2 in the search) is at most the server's KEPT, which is the one row 8 reads, and each was saved by a strict commit at or after the frontier it acknowledges.
- **A new note's key** is `note-` and 32 lowercase hexadecimal digits: the first 16 bytes of SHA-256 over ASCII `numbered/1/note`, the installation and the number.

### 5.8 What a backend must be able to do

A decision's rows, its position and its installation's state change in one transaction; a reply is read at one position; and every writer of the collection's rows advances `position` and stamps the row in the transaction that changes it. A backend whose other writers cannot do the last is not served by this contract.

### 5.9 Decided here

Each was open in version 1 or read two ways by two implementations of it.

| Question | Answer |
|---|---|
| How far apart are positions? | One apart: an event each |
| Which positions may a base name? | Any up to `position`. A base selects keys by their last change and never needs an older image |
| Does a refused or unchanged decision advance? | Yes. A refused or unchanged change by another writer does not |
| A run that is both too far ahead and wrong in its chain | Gap: row 4 precedes row 6 |
| Wrong base or too many? | Wrong base: row 3 precedes row 8 |
| A removal of a key that is absent | Accepted, unchanged |
| The write bit | None. An outcome says accepted or refused; images are owed by position |
| Outcomes beyond those owed; images beyond those owed | None |
| A request whose first number − 1 is below the stored acknowledgement | *Stale*, which ends nothing: it is a request delivered late. A server keeps nothing below the acknowledgement, and a store whose frontier is below the acknowledgement it is shown is a copy |
| A request delivered late whose chain is also wrong | *Stale*: row 5 precedes row 6. A stale request's chain is not judged, since the value it would start from is no longer kept |
| What a stop inside an exchange leaves | All of it or none |
| A client too far behind for one reply | A *whole* response; the rule keeps the collection within one |
| Limits counted before or after the request's acknowledgement | After |
| Is a refusal a packet? | Yes: tag 3 |
| A separate id and digest for each submission | None. A request carries its first number and one chain value |
| A server put back to an earlier state | Nothing in version 1 signals it. A new incarnation is a wrong peer |
| A packet's greatest length | That of the longest readable packet; no other bound |
