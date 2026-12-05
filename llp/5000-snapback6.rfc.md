# LLP 5000: Snapback 6: the server behind the ordered wire

**Type:** RFC
**Status:** Draft
**Role:** Root of a proposed Snapback 6 corpus (LLPs 5000 and up)
**Systems:** a new server core and device driver under `snapback6/`; the numbered wire's SQLite server (`snapback4-core/src/engine/numbered2/`, behind a test gate today); the Snapback 4 server's perimeter (sessions, releases, the worker); Exact3's collection port, `sync/` pieces and conformance check; Contract's `collection` and `group`
**Author:** Claude Fable 5.2 (for Charlie Cheever)
**Date:** 2026-11-30
**Revised:** 2026-11-30, once, after a panel of four (§15)
**Related:** [LLP 5000.000](./5000.000-what-an-app-is-promised-across-many-partitions.spec.md) (promises); [LLP 5000.001](./5000.001-wiggle-room.research.md) (Wiggle Room research); [LLP 5000.002](./5000.002-pure-rust-clients-for-exact-and-standalone.rfc.md) (pure-Rust clients for Exact and standalone Rust); [LLP 5000.003](./5000.003-local-first-accounts-oauth-and-deletion.rfc.md) (local-first accounts, OAuth and compliant deletion); [LLP 5000.004](./5000.004-merge-operations-public-reads-and-static-assets.rfc.md) (convergent schemas, closed-form operations, public cached reads and editorial assets); [LLP 5000.005](./5000.005-online-backups-and-long-lived-clients.rfc.md) (off-machine durability, compliance barriers and long-lived clients); [LLP 3000.043](./3000.043-a-client-core-designed-for-bounded-batches.rfc.md) (the device core and the cut, which this builds on) and [LLP 3000.043.000](./3000.043.000-the-snapback-4-server-against-the-ordered-form.research.md) (the Snapback 4 server read against it); [LLP 3000](./3000-snapback4.explainer.md); [LLP 4000](./4000-snapback5.rfc.md) and [LLP 4001](./4001-snapback5-sql-front-end.rfc.md) (shelved). In `expo/exact3`: LLP 1203 (what Exact owns, and backends by tier), LLP 1203.000 (a synced collection and the smallest server behind it), LLP 1203.001 (what an author needs beyond one row), LLP 1203.002 (declared operations), LLP 1209.000 (durability, scale and evolution). In `expo/exact-llp`: LLP 1202 (one value), LLP 1205 (the plan across repositories)

## Summary

What is written about Snapback 6 so far goes from the device upward: a client core for bounded batches (LLP 3000.043), a wire that is a function, and the smallest server behind it (Exact3 LLP 1203.000), which Snapback's SQLite server already equals byte for byte for one collection. This RFC is the view from the other end: what Snapback 6 is as a server and a product.

Snapback 6 is the top tier of Exact3 LLP 1203: many partitions that move at one cut, membership as data, and a restored server or a copied device repaired. It is grown upward from the numbered wire, and each step is specified the way that wire is: promises to the app, then a wire that is a function, then a server held to a reference server's bytes.

It keeps Snapback 4's partition as the unit a viewer may read, its audiences, one order a store and one SQLite file. It does not keep Snapback 4's device, text rows, watermark, write ids, read rules evaluated on rows, or Quarry as the language an author writes. An author writes Contract, Rust and TypeScript, and an app that needs only the generic operations writes no server code.

Each section gives the options, a recommendation and a confidence. §12 lists what the full server needs that the public contract or the port does not give; its first three items decide whether the device half can be built at all. §13 lists the decisions that are the owner's.

Nothing here is built except what §11 names as existing. The four properties every part is judged by are the owner's (2026-11-29): fast; ergonomic in Contract, Rust and TypeScript; suited to verification; and clean to reason about across the device, its store and the server.

## Terms

- **Store.** One app instance's data on a server: one database file, one incarnation and one sequence of positions.
- **Account.** A principal the server knows. **Installation:** one device store of one account, which numbers the actions it saves (Exact3 LLP 1203.000 §3.1). To Exact's port an installation is one source, whatever groups the app declares.
- **Group.** Declared collections under one root collection, with who may read them.
- **Partition.** One instance of a group: a root row and the rows that belong to it. It is the unit of read authority and of membership.
- **Segment.** The part of a partition a device holds whole or not at all: the partition's eager rows, or one run of a lazy collection's order (§2.4).
- **Position.** A length of the store's one history. An accepted or refused decision, a service's write and a membership change each add one. The *cut* of LLP 3000.043 §4 is a position.
- **Attached.** A segment an installation holds and the server keeps at the installation's cut. A segment that is being filled or has fallen too far back is **behind**: readable, at a cut of its own (LLP 3000.043 §4 and §7).
- **Action, number, chain, verdict, rule.** As in Exact3 LLP 1203.000 §3.1 and §5.3.

## 1. What it is, beside Snapback 4

### 1.1 A new data plane, and Snapback 4's perimeter carried

LLP 3000.043 proposed keeping the Snapback 4 server and changing its wire, and LLP 3000.043.000 sized that at about 4,950 lines in six patches inside `snapback4-core`. The server that was then built for the numbered wire took another road: six tables of its own and direct SQL, using only the engine's SQLite handle. Beside the first version, which ran the engine's fixture, a send of one row is 15 statements against 37, and a live row with its indexes stores 32 bytes against 339 (`SQL2-REPORT.md` on `sb6/wire2`).

Options:

1. **Extend Snapback 4's engine** with the ordered wire behind a protocol version. Every Snapback 4 feature is inherited, with its 31 internal tables, its meter and its partition log, and each rule of the new wire must be reconciled with them (LLP 3000.043.000 Part 2 lists fifteen).
2. **A new data plane.** Rows, the order, the rule, the wire and the reply are written new under `snapback6/`, from the numbered server. Snapback 4's perimeter is carried where it stands apart from rows: sessions and the provider protocol, release directories and hot activation, the worker with its effect ledger, the HTTP host.
3. **Everything new.**

Recommendation: 2. The data plane is where the four properties are won or lost, and a plane specified as a function cannot share state with an engine that is not. The perimeter is ordinary server work that Snapback 4 has already paid for. A perimeter piece is carried only where it already stands apart from the engine and its assumptions about transactions and recovery still hold; otherwise it is rewritten small. Which pieces those are has not been read. 80% for a new data plane; 60% that most of the perimeter separates.

### 1.2 What is kept and what is not

| Kept from Snapback 4 | In Snapback 6 |
|---|---|
| The partition as the unit of read authority | §2.3 |
| Audiences: everyone, one account, a group's members | §3.1 |
| `read through` a parent | §3.1, as readers taken from a parent partition |
| One total order a store, one writer, one SQLite file | §2.2, §2.9 |
| Client-minted row keys | Exact3 LLP 1203.000 §6.2 |
| Effects recorded in the commit that decides | §7.4 |
| Releases as immutable directories, activated without a restart | §6.4 |
| Simulator first; blind readers; every finding kept as a test | §8 |

| Not carried | What stands in its place |
|---|---|
| The device (`snapback4-device`) | Exact3's store, window and port, and a driver over them (LLP 3000.043; Exact3 LLP 1203 D1) |
| Text row images and a JSON wire | LLP 1202's row image, on the wire and at rest (§2.1) |
| The watermark, the send fence, pending-id evidence | The cut, `decided_through` and the chain (LLP 3000.043 §4) |
| Caller-supplied write ids and receipts kept for ever | An action is its installation and number (§2.7) |
| Read rules evaluated on rows; the meter that bounds them | Membership of a partition (§3.1) |
| A read rule with `or` across a row's fields | A row is in one partition; a partition's readers may come from several sources (§3.1) |
| A horizon an author writes (`last N by`) | Segments the server keeps, the newest attached first (§2.4) |
| Following (an engine-kept inbox for each reader) | A list over the account's roots (§3.5); a wide fan-out is not designed |
| `complete` as a class of a device query | Coverage by segment (§2.4) |
| Quarry | Contract, declared fields and bounds, and rule functions (§1.3, §3.3, §7.3) |
| Dormant storage of removed columns | Declarations that only grow (§6.1) |
| Word search, ephemeral tables | A server function (§3.7); a sample (§4.2) |
| Assets | Not in the first server. Designed before step 4 of §11, and the wire keeps LLP 3000.043 §4's rule for an upload (decided at once, its bytes arriving apart) |

What the app farm's builders wrote, counted by text over 1,106 `schema.q` files on 2026-11-30: a horizon in 1,039; a membership audience (`exists`) in 689; `online only` on some table in 333; `read through` in 100; `expire at` in 96; an effect (`emit`) in 51; word search in about 40; an ephemeral table in 25; Following and assets in none. The horizon is the one feature here that nearly every app wrote, so what replaces it may not cost an author a line (§2.4).

### 1.3 Quarry

Quarry is where Snapback 4's builders were charged most: its learning cost is named in all sixteen `data_modeling` calibrations (LLP 4000 §1), and LLP 4001's SQL front end over the same semantics met its stop with 43% to 64% of generated programs refused. In an Exact app the author already declares shapes and collections in Contract and writes logic in Rust or TypeScript; a second declaration language for the same rows would be a second schema authority.

Options: keep Quarry as the server's language with Contract importing its schema (Exact3 LLP 1203 D4); make Contract's declarations the one authority, with writes as generic operations or rule functions (§7.3); or both, with Quarry's evaluator running a Snapback 4 app's mutations as a rule of the app's own.

Recommendation: Contract's declarations are the authority and Quarry is not Snapback 6's language. Snapback 4 remains what it is for the apps on it. 80%.

### 1.4 What an app on Snapback 4 does to move

It is rewritten against the new forms; nothing upgrades in place and the wires do not interoperate. Three steps: a converter drafts Contract declarations from `schema.q` (tables, audiences, `read through`, indexes); each mutation becomes a generic operation or a rule function; data moves by an export and an import into a new store, which is a new incarnation for every device. An app that depends on something §1.2 does not carry waits for it or stays. 75%.

### 1.5 Why this is not Snapback 5's bet

Snapback 5 kept every mechanism of Snapback 4 and changed the words an author writes, and was judged by builder score alone. Nine blind reviews found the bet small (LLP 4000 §13), and LLP 4001 §13 states what a new bet would need: independent evidence that builders stay within an admitted subset, "or an explicitly authorized different engine/semantic contract".

Snapback 6 is the second. The contract between device, store and server changes (ordered decisions, one value, segments held whole, a device that is Exact's), the owner authorized it (2026-11-29), and each step of §11 names the reading that ends it. Its evidence is not a builder score: it is LLP 3000.042's reading of the Snapback 4 device on a bounded store, and the counts of LLP 3000.043 §12.

Two lessons of Snapback 5 bind it. "Deleting a word does not delete the behavior the scorer reads": §1.2's right-hand column says where each behaviour went, and a behaviour with no entry is absent. And builders are read early and by a rule written first: on paper before the promises are fixed (§11, step 1), and with a moved app at the end (step 9).

## 2. The server past the smallest tier

The smallest tier is one collection, one partition and one viewer (Exact3 LLP 1203.000 §1). This section is what the server holds beyond it.

### 2.1 Rows at rest

Options:

1. **A table for each collection with typed columns**, as the numbered server has for Notes. SQL can read it; every boundary converts, and the server's rows and the wire's are two forms to prove equal.
2. **One ordered table from key bytes to LLP 1202's row image**, and one of index keys, each key prefixed by its partition. A partition is a key range, so a fill is a range scan and reclaiming a removed partition is a range delete, and a check across tiers compares bytes.
3. **Exact3's byte store on the server.** One store on both ends; no SQL, and a second storage engine to qualify on a server.

Recommendation: 2, decided by LLP 1202's reading R6 taken on this server: a decision's statements and time beside option 1's for the same rows. 70%.

### 2.2 The order

One sequence of positions a store. A decision takes a position whatever its verdict (Exact3 LLP 1203.000 §5.9), and so does a service's write and a change of membership. Every changed row is stamped with the position that changed it. A reply states one position, and its rows, the installation's frontier and its attachments are read at that position. 85%.

A position for each partition would let two partitions be written at once later. It is not taken: a list and its count would then name two states, and LLP 3000.043 §4 has a view the server never held in four events under that form.

### 2.3 What a partition is, and who is in it

A group is declared with a key (§7.1): none, the account, or a root collection. Its partitions are then one for the store, one for each account, or one for each root row, and a row of the group belongs to the partition of its root (Exact3 LLP 1203.001 D1, belonging).

**Creation and removal.** A partition is created by the add of its root row. Removing the root is one small decision: the root row goes and the partition is closed at that position, so from that position no viewer reads it. Its other rows are reclaimed afterwards in bounded steps that no reply depends on. A decision is therefore never the size of a partition.

**Membership is the platform's.** A group with members names its membership collection, whose rows hold an account, a role and optionally an end time. Its operations are built in, with reasons an app's rule can narrow and cannot widen: the add of a root makes its maker the first member at the highest role in the same decision; adding a member, changing a role and removing a member are guarded by a declared role; a member may always leave; and the last holder of the highest role cannot leave or be lowered while other members remain. An app with shared data therefore writes no rule for the collection its security rests on.

**The directory.** The server keeps a directory from account to partition, with a count of the sources that grant it (§3.1), written in the transaction that changes a membership row, and a log of the directory's changes by account and position, so that a reply can say what an account gained and lost since a base. Readers taken *through* a parent are not written out for each child: they are read from the parent's entry, and the children of a gained parent are found by its key. 75%.

### 2.4 How much of a partition a device holds

Exact3 LLP 1203.001 §8 names three holdings: whole in memory, whole in the store, and part held. Under the third a device cannot answer a range or a count over rows it lacks, so the view of a pending action stops being a function of the store, and that document promises no form across it. Snapback 4's `last N by` is the third holding, and 1,039 of 1,106 app-farm schemas wrote one (§1.2). A thread of 100,000 messages is 25.5 MB in 51 batches (LLP 3000.043 §12), so "whole" cannot mean the whole partition on the common path, and whatever bounds it is what nearly every app will use.

Options:

1. **Part held, as Snapback 4.** A horizon the author writes bounds what a device acquires. It needs `complete` as a class, residency classes for each read site, and a rule for a prediction that reads past the horizon.
2. **Whole partitions, and a bucket the author declares** in the group's key for a collection too large to hold. The device computes a new row's partition from its fields. The bucket becomes a line most apps must write, a calendar bucket does not bound size, and the useful bucket inputs (the server's time, a server-kept ordinal) are values a device does not have at the save.
3. **Whole segments that the server keeps.** Holding is separated from authority. A partition has one eager segment: its root row and the rows of the collections declared eager. Each other collection is lazy and is held in segments: runs of its declared order with a bounded row count, whose boundaries the server keeps, stamps with a position and sends with the eager segment. A device holds a segment whole or not at all.

Recommendation: 3, with these rules.

- **Coverage** is a set of segments, which for one collection is ranges of its order: the form Exact's window already reads.
- **Placing a new row** is a function of the operation's bytes and the boundaries the device holds, and never of a value the server will stamp. A row whose order is by a server stamp goes in the newest segment on both ends. Where the boundaries changed before the decision, the server's placement stands and the reply corrects the device (LLP 3000.043 §4 retires by the union of predicted and executed partitions).
- **Attaching.** A lazy collection declares how many of its newest segments a device attaches for each partition it gains (none, or a small count). A member who joins a conversation is sent its newest messages first, and older segments attach as the window reaches them.
- **Size.** A segment is small enough to stage in a few batches of the device's store, so a first screen of a thread never waits on the thread's whole history.

Every promise of Exact3 LLP 1203.000 §3 then holds for each segment as written, and "not held" has one meaning. What it costs: a count over a lazy collection is a maintained field on the root (§3.3); a rule that reads a segment the device lacks is not predicted (§3.4); and an edit that moves a row between segments is one decision that writes both. 65%.

### 2.5 Which segments a device holds

The server keeps each installation's attached set, and a request changes it by naming segments to attach or let go.

The eager segments of every partition an account can read form one unit, the **account's roots**: the account's directory with each partition's eager rows. It is attached without being asked for, filled in a stated order, and has one coverage, so a list across partitions (§3.5) can say what it lacks. Past a limit on its size the unit is partial and says so; it is never silently cut.

A reply moves every attached segment to one cut or marks it behind; a segment with no change since the base costs the reply nothing, which is its evidence that nothing changed. Limits, the server's: the size of an account's roots, segments attached to one installation, and segments one reply may move. 70%.

### 2.6 Finding what changed

The Snapback 4 server answers a viewer who holds 801 partitions in 0.03 ms at the global head and in 6.7 ms after any unrelated commit, because it rebuilds the viewer's membership intervals and probes each (LLP 3000.043.000 Part 4).

Options: a feed written for each reader at each write, which costs a write its readers; a directory of changed partitions by position, scanned from the base, which costs a reply the store's unrelated writes; or one stamp a partition (the position of its last change), kept in memory and probed for each partition the installation holds part of.

Recommendation: the stamp. A write touches one stamp whatever the partition's readers; a reply reads the stamps of the attached set and then only the changed partitions' rows by position. Thresholds, set before any reading: with 801 partitions attached, an idle reply after an unrelated commit takes at most 0.1 ms, and three changed partitions of one row each add at most 0.3 ms. 75%.

### 2.7 At most once

An action is its installation and its number, and nothing else names it (Exact3 LLP 1203.000 §3.1). LLP 3000.043 §4 also carried a write id and kept a record by write id so that a copied store could settle its intents. With no id a caller can supply, that record has nothing to protect.

Recommendation: no write id at any tier.

- **A salt.** Each saved action carries eight random bytes minted at the save and bound into the chain. Without it, two copies of a store that each save the same operation at the same number have equal chains, and the server would decide once what was done twice. The server keeps nothing by the salt.
- **What the server keeps.** For each installation, what Exact3 LLP 1203.000 §5.4 states, and past acknowledgement, for a stated age, each number's chain value and verdict (33 bytes a decision). An installation idle past that age costs one frontier record.
- **A copied store** presents its numbers with their chain values. Up to the first number where the chains part, its actions are the ones the server decided, and it takes their verdicts; from there on they are other actions, and it submits them again as a new installation of the same account. An action older than the stated age that the server decided is reported as decided with its outcome no longer kept.

This restates LLP 3000.043 §4's rule for a copy and removes its case of one id saved with two digests. 75%.

### 2.8 What one transaction holds

A decision is one transaction: the rule's changes to rows and index entries; the fields the generic rule maintains (§3.3); the position; the stamp of each partition written; the installation's frontier, chain value and verdict; a membership change's effect on the directory and its log; the server's stamps for who made a row and when (Exact3 LLP 1203.001 D5); and a record of each effect a worker must deliver (§7.4). A stop leaves all of it or none. Its size is bounded by the turn, which is at most eight writes (Exact3 LLP 1203.001 D1), and a rule's reads are bounded in rows visited.

An action may write rows of more than one partition, of one group or several, and has one verdict.

A reply is one read snapshot: the rows owed, the frontier, the outcomes not yet acknowledged, and the installation's attachments, at one position. Requests that decide are answered one after another. 90%.

### 2.9 The store it runs on

One SQLite file a store, in WAL mode with full synchronisation, and one writer. The core is written against a small storage interface (ordered keys, a transaction, a read snapshot), so the simulator runs the shipped core over a double that drops a reply, rolls back and stops inside a commit.

What comes after one file is more stores in one process, then a larger machine. A second engine, a replica or a shard is not designed here: Snapback 4's Postgres program is ten documents and its commit rate behind the adapter was 120 a second against 3,700 to 4,200 on SQLite (LLP 3000.009.001 §3.3). The reading that reopens it is a real app at one file's limit. 80%.

## 3. Queries, rules and permissions

### 3.1 Who may read a row

Snapback 4 evaluates a table's read rule to decide an audience and refuses every shape but three with `E_SYNC`. About 48 app-farm builds met that refusal on a rule with `or` in it: 24 repaired it with a membership table, 17 gave up offline use of the table, 5 made private rows public and 2 dropped a reader (LLP 3000.036 §1).

Options:

1. **A read rule on each row**, with a rule language, its inversion into audiences, and a recheck when a row a rule reads changes.
2. **Membership of the partition.** A viewer reads a row exactly when the viewer may read its partition, and a row is in one partition. A group's readers are declared from one or more sources: everyone; the account that is the partition's key; the group's members; the readers of the partition's parent in another group (*through*). No rule runs on a row to deliver it.

Recommendation: 2. It is the repair half of those builders found, made the only form. A viewer's image is then the union of whole segments at one cut, which is the sentence the oracle of §8 computes.

The shapes that met the refusal are written this way. *The author's own, or public once approved*: the row is in its author's partition until an approval moves it to a public one, in one decision that writes both. *The poster or the claimant*: a partition whose members are both. One row shared with someone outside its partition has no form but a partition of its own or a copy; that is a named limit, and step 9 of §11 measures what it costs a builder. 75%.

### 3.2 A field some readers may not see

LLP 1202 §2.3 specifies a withheld field: a marker in a viewer's projection, a delta between projections, and types in three languages that cannot read it as a zero. Recommendation: not in the first server. A private field is a row in a partition of its owner. The marker stays specified, since adding it later changes no row already stored. 70%.

### 3.3 Who may write, and what the generic rule computes

The rule decides, and it is given the actor (Exact3 LLP 1203.001 D5). An actor who is not a reader of a partition cannot write it, with one declared exception for a group that takes rows from non-readers (a request to join).

The generic rule takes declarations, each with a contingent reason, so that the common invariants need no code in any language:

- **Guards:** only the row's maker; a role in the actor's membership row.
- **Maintained fields** on a root, computed in the deciding transaction from the rows that belong to it: a count, the newest value of a field, a sum. No device writes one.
- **Bounds:** at most *n* rows that belong to a root; no two rows equal in named fields; a sum that may not pass a field of the root.

Anything else is a rule function (§7.3). 75%.

### 3.4 What a rule may read

Rows by key, ranges of a declared order and counts (Exact3 LLP 1203.001 D1), in the partitions the operation names, and the actor's membership row in each. The server answers every read. A device answers a read of a segment it holds. A read of one it does not hold fails as *not held*, and that is not a value a rule can branch on: it ends the evaluation, so one source cannot decide one way on a device and another on the server. The action is then saved and numbered with no prediction, shows nothing until it is decided, and counts as waiting (LLP 3000.043 §6). 75%.

### 3.5 A list across partitions

"My conversations, newest first" reads one row from each of many partitions. Snapback 4 answers the general case with Following: an inbox the engine keeps for each reader, filled by a background fan-out with pacing and fairness rules. No app-farm schema used it.

Recommendation: a list across partitions is an order over the account's roots (§2.5), which the device holds as one unit with one coverage. The value it sorts by is a field of the root that the server computes: a maintained field (the newest message's time) or the server's stamp of the root's last change. Sending a message is then one write, and the root changes in the same decision. Nothing is written for each reader.

A list too wide for a device to hold its roots (a public feed with a million followers) is a server function (§3.7): online only, and not synced. 68%.

### 3.6 When a rule's answer changes

Only membership changes what a viewer may read, and a membership change is an event at a position.

- **A gain.** The directory's log shows it in the first reply past that position. The partition's eager segment joins the account's roots, behind, and fills as a replacement (LLP 3000.043 §7); its lazy segments attach by their declared count or when opened.
- **A loss.** The reply carries a detach for the partition, installed in the batch that installs the reply: its segments are unpublished at once and reclaimed in bounded steps, or are frozen where the group declares that delivered history is kept. An action still pending on it is refused by the server, as *not a member*, and comes back as a kept refusal.
- **An end time.** A membership row may carry an instant. The server treats the member as gone from the first position after that instant, and the partition's metadata on the device carries the instant, so that a device offline past it shows nothing of the partition (§12).

No list is run again and no delivered row is judged again. A window changes when a batch commits, or at an instant the stored metadata named in advance. 75%.

### 3.7 A query the device cannot answer

Search over what is not held, a count across every partition, a wide feed, an administrator's table: what a third of the app farm's schemas marked `online only`. Each is a server function over one read snapshot, reached as a plain fetch (Exact3 LLP 1203 tier 1), and its type says it is not available offline. It is not part of sync, and nothing a device stores depends on it. 80%.

## 4. How a change reaches other devices

### 4.1 Asking and being told

Of 652 apps built on Snapback 4 none received a pushed change; they polled on a timer, at a median of five seconds (LLP 3000.036, "No build in 652 receives pushed changes").

Recommendation: data travels only in the reply to a request, so the wire stays one function and the device has one way to install. A **hint** travels apart and carries no data: it says that an installation's next reply would not be empty. First as a request the server holds until that is true or a time passes; later as a stream; and through the platform's push service for an app that is suspended. The host arms the hint whenever a synced collection is open, with no line from the author. A hint is lost or repeated without harm, since the host's pace already asks on a timer (Exact3 LLP 1203.000 §5.10). 80%.

### 4.2 Presence and short-lived state

Who is here, who is typing, a cursor. Recommendation: a sample and never a row. The server holds sets by partition with a time to live, in memory, readable and writable by the partition's readers over the hint connection. No rule reads one, no device stores one, and a server restart empties them. An app reads it as a source that is plainly not a collection. 75%.

### 4.3 Expiry

A row that expires is removed by a service write at its instant, which takes a position and reaches devices as any change does; a device that is offline shows the row until it next asks. A membership that ends is also honoured by the device from stored metadata (§3.6), because showing a group's rows to someone who has left is the worse error. 70%.

## 5. Identity, tenants and app instances

| | Recommendation | Conf. |
|---|---|---|
| **A store** | One app instance: one file, one incarnation, one order. Staging and production are two stores. A copy or a restore of a store is a new incarnation (§10.2) | 85% |
| **An account** | A guest minted at first run, which may later link a credential and keeps its id, so its memberships survive; and a service seat for server logic (§7.4). The server verifies a session and passes the account to the door as an argument, so the server stays a function of its calls | 80% |
| **An installation** | Registered under one account for life, in an authenticated call that returns the incarnation, the limits and the protocol's version. A device store belongs to one account in one store; signing out closes it and opens another (Exact3 LLP 1203.000 §6.5) | 85% |
| **A tenant** | Data: a group with members. An app that must separate tenants by file runs a store for each | 80% |
| **Sign-in** | Not the core's. Snapback 4's sessions (bearer tokens kept by digest) and its provider protocol are carried in front of the doors | 75% |

Two accounts merged into one, and an installation moved between accounts, are not designed.

## 6. Schema change

### 6.1 A compatible revision changes no generation

LLP 1202 §2.3: a field's number is permanent, declarations only grow under a checker, the server is the authority for a synced family, and a device on an older revision carries the fields it does not know. In Snapback 4 any change to execution content is a new generation, and every device clears and reacquires every partition (LLP 3000.000.000).

Recommendation: a revision the checker admits (a field or an enum variant added, a field retired, an index added) is activated at a position and changes nothing a device holds. A new index is built beside the old and published at once (LLP 1202 §2.6). 80%.

### 6.2 Operations and reasons grow the same way

An operation's tag and a reason's code are permanent numbers. A server reads every operation a shipped client can write, and a client lists a reason it does not know as a refusal (Exact3 LLP 1203.001 D6). A rule may therefore change between releases with no generation: a device predicts with the rule it was built with and the server decides with the active one. That is two functions, and the checks say so: the oracle of §8.3 is given the identity of each, and a device's prediction is judged against the rule the device holds. 80%.

### 6.3 An incompatible change

A retyped field, a new key, a collection moved between groups. It is a new family, filled by a migration that runs on the server as bounded service writes, each a position. A device built for the old family is told to update; what it had pending is refused and kept, with the author's turn (Exact3 LLP 1203.001 D7), so the new build can offer it again. 65%.

### 6.4 A release

An immutable numbered directory: the declarations the Contract build emitted, the rule module if the app has one (§7.3), and the worker's code (§7.4). It is activated in one transaction at one position without a restart.

A store's declarations, indexes and operations only grow from one activation to the next. Going back to older code is therefore a new release that carries the older rule with the current declarations. Activation refuses a release whose declarations lack anything the active ones hold, or whose rule does not answer every operation a shipped client can write. 75%.

## 7. What a developer writes

### 7.1 On the device

The forms of Exact3 LLP 1203.000 §6 and LLP 1203.001, unchanged, and what a group declares: its key, its members and readers, which collections a device holds lazily, and the fields the server maintains. Spelling is the Contract specification's; this is the shape.

```contract
shape Conversation
  id: string
  title: string
  latest: newest messages.made at
shape Participant
  id: string
  conversation: string belongs conversations
  account: account
  role: enum { owner = 1, member = 2 }
shape Message
  id: string
  conversation: string belongs conversations
  text: string
  made by
  made at
collection conversations: Conversation key id synced
  order (latest desc)
collection participants: Participant key id synced
collection messages: Message key id synced
  order (conversation, made at)

group chats by conversations: conversations, participants, messages
  members participants
  readers members
  hold messages newest 1

component Thread(c: Conversation)
  state draft = ""
  action send
    write messages.add(Message(conversation=c.id, text=draft))
    draft = ""
  view
    column
      if behind(messages.of(c.id))
        text "Loading earlier messages"
      for m in messages.of(c.id)
        text m.text opacity=(pending(m) ? 0.6 : 1)
```

One group holds a conversation, its participants and its messages. The roots and participants are eager, so the list of conversations is on the device and sorts by `latest`, which the server computes when a message is decided. Messages are lazy: a device holds the newest segment of each conversation and attaches older ones as the thread scrolls. `send` is one write. The author wrote no horizon, no bucket, no membership rule and no server code. In Rust and TypeScript the generated handle is the one LLP 1203.001 §9 shows, with a partition opened from its group by key.

### 7.2 On the server, for the generic rule

Nothing. The Contract build emits the declarations, and the server loads them as a release. In development the command that runs the app runs the server beside it and activates each build. 80%.

### 7.3 A rule of the app's own

For what §3.3's declarations cannot say. One pure function of the rows it reads, the operation and the actor (Exact3 LLP 1203.000 §6.3), run on the device to predict and inside the server's transaction to decide.

Options:

1. **Quarry**, whose evaluator already runs on both ends, is metered and records what it read. It is the language §1.3 declines.
2. **Rust compiled twice**: into the app, and to WebAssembly for the server. Two compilations of one source do not agree in general (pointer width, the order a hash map iterates, overflow and panics), and native code has no fuel.
3. **One WebAssembly image on both ends**, built once and run under the same fuel by the same interpreter, as Snapback 4's device and server already run one module for native jobs (LLP 3000, "`wasmi` is built deterministic"). Rust first. An app with no rule function links no interpreter.
4. **Determinism on the server only.** The server's run is a function of its inputs; the device runs the same source on whatever engine it has, as a predictor that is allowed to be wrong, with a differential test as a lint. It admits TypeScript at once. A wrong prediction is then a class of bug no check excludes.
5. **No code in the transaction.** Declared fields and bounds only; other logic runs in the worker as a service account (§7.4) and what it changes is not predicted.

Recommendation: §3.3's declarations first, since they cover the invariants apps name most; then option 3 for Rust. A TypeScript author's own logic runs as option 5 until one engine runs a TypeScript function on both ends under a limit (LLP 1189 in `expo/exact-llp`; LLP 1205 §2 records that its first gate failed), and then as option 3 does. 60%.

### 7.4 Other server logic

Sending a notification after a message, a nightly clean-up, a webhook from a payment provider. Each runs in a worker process beside the server, in Rust or TypeScript, supervised by it:

- **An effect** is recorded in the transaction of the decision that causes it and delivered at least once, with a key the handler can use to make it happen once. It is not delivered before its decision is durable (§10.2).
- **A schedule** fires at an instant.
- **An endpoint** answers an HTTP request from outside.

Each changes rows only by submitting an action as a service account, which the rule decides like any other. So every writer of a collection keeps the rule, which is what Exact3 LLP 1203.000 §5.8 asks of a backend, and no handler holds a transaction. 75%.

## 8. Verification

### 8.1 What is the specification

Two children of this document, written before step 1 of §11 fixes anything.

**The promises** ([LLP 5000.000](./5000.000-what-an-app-is-promised-across-many-partitions.spec.md), a first draft): those of Exact3 LLP 1203.000 §3, restated for many partitions and two viewers. Three change in statement and none in kind. The view is still a function of the store alone: the fold of the pending actions over the confirmed rows of the attached segments, in which an action whose rule meets a segment that is not held leaves the rows as they were, as a refused one does, and a read says which segments it does not hold. The confirmed rows are the server's at one position for every attached segment, and at its own stated position for one that is behind. A reply is installed in one batch for the segments it moves, while a replacement is staged in bounded steps and published by one batch (LLP 3000.043 §7); a staged page is not a view. One promise is added: a viewer's confirmed rows are rows of partitions the viewer could read at that position.

**The device half**: the layout of the account's roots and of segments in Exact's collection engine, coverage for a list across partitions, the order of a first fill, and what `pending(row)` and `waiting` say for an action that is decided but still laid over a segment that is behind. 80%.

### 8.2 The wire is a function, and the server equals a reference

The full wire is specified as the numbered wire is: after any calls at the server's doors one reply is right in every byte. A reference server with no clock, randomness or SQL is that function as code, and the SQLite server is held to it through the same doors, with calls stopped inside and the real process ended and reopened. A table of changed servers, each one sentence left unkept, is the check's own check. Time enters as an argument at the door (Exact3 LLP 1203.001 D5), and so do the account and the salt. 80%.

### 8.3 The oracle and what it may not read

A reference machine that takes only what the world can see (each action, each packet, each service write, each release with the identity of its rule, each stop, reopen, restore and copy, and what each app was shown and told) and derives what is owed before it looks at an answer. It reads nothing from the client or the server it judges, and its stimulus is built by neither. LLP 3000.043 §12 records three passes in which a model's oracle read the client's own log or cursor and passed wrong clients; the rule is from that. 90%.

### 8.4 Disclosure as one property

A viewer's replies are a function of that viewer's projection of the history and of one number: the store's position. Two generated histories that differ only in partitions the viewer cannot read, and have the same count of events, give that viewer the same bytes. The position is the one thing a viewer learns about what it cannot read: how much happened in the store between two of its requests. Hiding it would need a second position for each account, which the tier 2b check, comparing the position of Exact3 LLP 1203.000 §5.4, could not follow. 80% for the property; 72% for showing the position.

### 8.5 What Snapback 6 must pass

- Exact3's conformance check at tier 2b, as a dependency pinned by revision (it passes today for one collection). It is evidence about the server's numbered face only: the full driver's device half is not the owner that check runs behind.
- The full wire's conformance against its reference, at three limits values, with calls stopped inside and the process ended on real SQLite.
- The promises on every small history: two partitions, two viewers, two installations of one account, with a membership gained and lost, a segment split, a release, a restore and a copied store in the alphabet together.
- Each seeded wrong version refused by the promise named.
- §8.4 on generated histories.
- The shipped driver over the shipped store under the byte store's power cuts, judged by the same machine.
- One app that holds a Snapback 6 group, a tier 2b collection of another server and a device-only collection.

A check that has not been seen to fail proves nothing, and a model is not the specification until two blind readers fail to break it (LLP 1205 §8).

## 9. Speed

The numbers that count, each read against Snapback 4 on the same fixture and machine and against a plain SQLite table as the floor, in alternating pairs at equal sync calls, with counts beside times and thresholds written before the reading.

| Cell | Threshold proposed |
|---|---|
| Decisions a second on one file, one row each | at least Snapback 4's 3,700 to 4,200 |
| Statements for one decided row | at most 22 (the numbered server: 15) |
| An idle reply, 801 partitions attached, after an unrelated commit | at most 0.1 ms (Snapback 4: 6.7 ms) |
| A reply of three changed partitions, 801 attached | at most 0.4 ms |
| The first 50 correct rows of a thread never held, of 10,000 and of 100,000 rows | one request, and no slower than Snapback 4's `last 50` |
| A first fill, rows a second | above Snapback 4's snapshot |
| Stored bytes a row with one index, beyond the row's image | at most 48 |
| Memory for one waiting installation | at most 4 KiB |
| What a reply waits for its decision to be durable off the machine (§10.2) | at most 2 ms at the median, to an archive on the same network |
| One device's save to another device's screen, one network | at most 100 ms at the median |

The device's cells are LLP 3000.043 §12's and are not restated. A server reading on a loaded machine is not recorded.

## 10. Running it

### 10.1 The shape

One binary and one directory on a small machine, behind a TLS proxy, with the worker of §7.4 supervised by it. The same binary is what a developer's machine runs beside the app. A managed service is many stores in one process behind a router, and has no design here. 85%.

### 10.2 Backup and restore

LLP 3000.043 §4 requires that a restore keep every decision a device was told. A backup taken on a schedule cannot: decisions after it were told and are gone, and a device has dropped each action it was told the outcome of, so nothing can submit them again.

Options:

1. **A new incarnation, and loss reported.** Devices replace their segments and submit what they still hold, which is only what was undecided.
2. **Durable before exposure.** No reply, fill, hint or effect that depends on a decision leaves until the decision is in an archive of the log, where a restore will find it. A restore then loses nothing told. It costs every group of decisions a wait, and a store needs a second place to write.
3. **Devices keep what the server may lose.** Every reply states the position that is durable off the machine. A device keeps a decided action's operation, verdict and chain value until that position passes it, and after a restore submits again from the restored frontier in number order; a verdict that differs is reported with the author's turn.

Recommendation: 2 is the rule for any store a person may restore, and the wire carries 3's position from the first version, since adding it after devices ship is dear. With the archive on, the durable position is the reply's cut and a device keeps nothing extra. A store run without an archive (a developer's machine, or a setting named as one that can lose data) exposes before durable; its devices keep decided actions as in 3, and restoring it is called data loss: a new incarnation, and each changed outcome reported. 70%.

### 10.3 Scaling

More stores a machine; then a larger machine. One store has one writer. 80%.

## 11. The order to build it

Built today: the numbered wire's server for one collection, equal to Exact3's reference across 7.55 million generated calls (`sb6/wire2`, `sb6/conform1`), and a serving binary for it (`sb6/serve1`); an executable model of LLP 3000.043 §4 to §7 (`sb6/model`), which its readers say is not yet a specification.

Each step ends itself, or the direction, on the reading named.

| Step | What | Ends on |
|---|---|---|
| 0 | Notes on the numbered wire against the real server, end to end (in flight, in the data line) | That line's rules |
| 1 | The two children of §8.1, with §12's first three items answered. Blind builders write the calibration brief's data model in §7.1's forms on paper, by a rule written first. Then the full wire for many partitions and two viewers: a reference server and a search | A promise that cannot hold without an unbounded wait or a batch the size of a segment; builders who cannot write the model without a form §1.2 drops; or a second server written apart from the text that three rounds of corrections to the text do not bring to the first's bytes |
| 2 | The SQLite server held to the reference, and §9's server cells | An idle reply over §9's threshold after the stamp is in memory; a decision past 22 statements |
| 3 | The list app of Exact3 LLP 1203.001 §9 shared between two accounts: the device driver over the port | The driver needs a change to `store/` that names a protocol's noun |
| 4 | The chat slice of LLP 3000.043 §12, on the phones; assets designed before it starts | That section's thresholds, and §9's first-rows cell |
| 5 | Accounts, registration, the carriage and the hint | §9's last cell |
| 6 | A compatible revision, a release and a migration | A device must fetch again for a compatible revision |
| 7 | Declared fields and bounds; then a rule function as one image on both ends; the worker | One image gives two answers on the two ends |
| 8 | The archive, restore and a copied device, on the real process | A told outcome changes with no report; the archive's wait over §9's threshold |
| 9 | One Snapback 4 app moved, as a registered builder comparison that includes sharing one item with a non-member | The comparison's rule, written before it runs |

Step 2 for the parts of the wire that do not wait on §12 (the order, the directory, the stamp, the salt) can start beside step 1.

## 12. What the full server needs that the contract or the port does not give

The first three decide whether the device half can be built. They and the next three are cheap before the door's answer types and the rule's signature are fixed, which Exact3 LLP 1203.001 §7 lists as next, and dear after. The port's owner answered items 2, 4, 5 and 9 to 12 on 2026-11-30, as each records.

1. **A version of a segment that is staged apart and published by one flip, and a read pinned across its calls.** A segment's first fill or replacement takes several batches of the device's store, and must become visible in one bounded commit while the server's cut has not moved; removing one is the same flip followed by bounded reclaiming. Exact's collection engine applies spans in place, the tier 2b client discards a reply at an equal position, and a read is several store calls with no view pinned across them. LLP 3000.043 §14 (question 1) and LLP 1205 §6 name what the engine must gain; no promise of §8.1 can be fixed before it exists as an interface.
2. **An installation is one source.** One numbering, one chain, one header and one backlog across every group, in one device store, and a reply's one batch writes every collection it moves, the header and the retirements. Exact3 LLP 1203.001 D4 as written makes a group its own store with its own numbering and position, held whole by an account that reads it, and refuses a turn that writes two groups. Answered: status (`waiting`, `refused`, dismissal) will be stated as a function of a group's actions in order, whatever log holds them, and the refusal of two groups in a turn becomes the smaller tiers' limit. Still to state there: a group's position is the source's, and "holds all of it" is the smaller tiers' holding. Another backend's collection in the same app is another source, and no action spans two sources.
3. **The door stands apart from its owner.** At tier 2b Exact's `sync/api` owner produces what an author reads (`pending`, `waiting`, a refusal with its turn). At the full tier the driver's core does. The door's types need stating, with a check of their own, so that two owners can stand behind one door; otherwise the full driver is held to an owner it does not run behind.
4. **The door names a partition, and coverage names segments.** An open names a group and one key of opaque bytes (answered: yes, empty below this tier). Coverage says *behind* (answered: yes) and *not attached* (held open). A window over an order that spans partitions, the account's roots, needs a coverage that names what is not held, and a collection needs more than one order.
5. **A rule's read is fallible** (answered: yes). *Not held* ends the evaluation and is not a value. An action saved with no prediction, counted as waiting and marking no row, replaces Exact3 LLP 1203.000 P6 for that action at this tier (held open).
6. **Contract emits the declarations for a server it does not name**: the group's key, members, readers, holding and maintained fields, as an artifact of the build. Exact3 LLP 1203 D4 runs the other way and imports a backend's schema.
7. **How a driver outside Exact's tree is built into an app** (Exact3 LLP 1203 §6, question 1). A prebuilt library sees a shim, and no shim exposes the collection port. Recommendation: an app pins the driver's source, as it pins Exact's; the reason for a prebuilt library (a second SQLite in one process) does not apply to a driver with no database of its own.
8. **A device-only collection in the batch of a synced action.** The right end state; whether today's two writers can become one batch is the carrier owner's to say.
9. **No write id** (§2.7; answered: accepted). Exact3's `sync/api` still owes the call that makes a new installation from a copied store.
10. **A request names neither the declarations its client runs nor the batch its store can take.** Both wait for the revision of the wire that adds a fill in pages (answered).
11. **A hint** is read by the host's pace as *Ready* (answered).
12. **A stored instant an open honours** before it shows a row (§3.6) needs the open given the clock's reading (answered: the engine has it). **A new incarnation** ends exchanging at the smallest tier; the full driver replaces every segment and submits again what it holds (answered: to be worded so).

## 13. Open questions

Each is the owner's to decide. The panel's choices are beside each (A Astra, F Fable, G Grok, M Muse, with the confidence each gave).

1. **A new data plane with Snapback 4's perimeter carried** (§1.1). All four agree (A 90, F 80, G 70, M 70). 80%.
2. **Quarry is not Snapback 6's language** (§1.3). All four agree (A 96, G 82, F 80, M 80). 80%.
3. **An app on Snapback 4 is rewritten to move** (§1.4). All four agree (A 88, F 80, G 74, M 70). 75%.
4. **What is not carried** (§1.2): `or` in a read rule, an authored horizon, Following, a field withheld from some readers, and for now assets. 70%.
5. **A device holds whole segments, and the server keeps them** (§2.4). All four keep "whole or not at all". On who bounds a large collection they split: an author's bucket that a device can compute (A 84); the server, by ranges of the declared order (M 65) or by a count on an ordinal it keeps, with the newest attached first (F 55); either, so long as a device can compute it from what it holds (G 58). Recommendation: the server. 65%.
6. **Readers are a partition's members, from one or more declared sources, and membership is the platform's** (§2.3, §3.1). Agreed on membership of the partition (A 92, G 80, F 75, M 70). 78%.
7. **A list across partitions is the account's roots with fields the server maintains; nothing fans out; a wide feed is a server function** (§3.5). 68%.
8. **An app's own rule** (§7.3). A three-way split: one WebAssembly image on both ends (A 89, G 58); the server alone deterministic, with Rust and TypeScript together and the device's run a predictor (F 55); declared invariants, and code on the server only, unpredicted (M 65). Recommendation: declarations first, one image for Rust, and TypeScript logic in the worker until one engine runs it on both ends. 60%.
9. **Durable before exposure is the rule, and every reply states the durable position** (§10.2). All four reject a restore that loses told decisions as the first path; three ask for the archive (A 99, M 75, G 64) and one for devices that keep decided actions (F 70). The recommendation takes both. It gives every production store a second place to write. 70%.
10. **A reply shows the store's position** (§8.4). Three agree (A 76, G 76, F 65); one would hide it behind a token for each installation (M 65). 72%.
11. **Whether this document merges to `main` as a Draft**, as LLP 3000.043 did. It adds a design document, which this repository's rules reserve to a person.
12. **Whether the revised parts get a second panel pass.** §2.3 to §2.5, §3.3, §7.3 and §10.2 changed after the one pass this document has had.

## 14. The four properties

- **Fast.** A decision is one bounded transaction of about twenty statements; a reply's cost follows what changed for that viewer and not what the viewer holds; a thread's first screen is one segment; a compatible revision moves no data.
- **Ergonomic.** One declaration language; no horizon, bucket or membership rule to write; no server code for the generic rule; a refusal that returns the author's own turn; push with no line written.
- **Suited to verification.** The server is a function of its calls, held to a reference by bytes; the oracle reads only what the world can see; disclosure is one property of replies.
- **Clean across device, store and server.** A view is whole segments at one cut with the pending actions folded over them, in the same bytes on both ends.

## 15. Review

One panel pass on 2026-11-30 at revision 49921f58e5: Astra, Fable, Grok and Muse, blind to each other and asked for fundamental issues only. Each review is under `llp/reviews/` as `5000-snapback6.panel.<seat>.md`, unedited. All four found the server's direction right and the device half and the author's surface under-designed.

| Finding | Seats | Taken |
|---|---|---|
| The port cannot stage a version, publish it by one flip, or pin a read, and §12 did not ask | all four | §12 item 1; §8.1 |
| The example wrote two groups in one action, which the public contract refuses; the unit of a source was unsettled | A, G, M | One group in §7.1; §2.8; §12 item 2 |
| One partition did four jobs; whole-or-nothing with an author's bucket fails on first rows and on bucket inputs a device lacks | F, G, M | §2.4, segments the server keeps; §9's first-rows cell |
| A restore built lossy first drops told decisions, and devices hold nothing to submit again | all four | §10.2 |
| Two compilations of a Rust rule do not agree; TypeScript authors had no invariants | F, G, M | §3.3, §7.3 |
| Removing a root was a decision the size of its partition | A, G | §2.3 |
| A list across partitions had no device design | F | §2.5, §3.5, §8.1; §12 item 4 |
| Membership through the app's rule left the generic app unable to guard it | M | §2.3 |
| Equal chains hide two independent saves on two copies | A | §2.7, the salt |
| Going back to an older release loses operations and index upkeep | A | §6.4 |
| A rule that changes between releases is two functions, and the oracle had one | G | §6.2, §8.3 |
| The dropped read shapes were not named, and no builder read the forms before step 9 | F | §1.2's count, §3.1, §11 step 1 |
| The full driver does not run behind the owner the tier 2b check judges | M | §8.5; §12 item 3 |

Not taken: hiding the store's position behind a token for each installation (M; §8.4 says why); sparse chain checkpoints in place of verdicts kept by age (M; a detail of §2.7's retention for its child specification).
