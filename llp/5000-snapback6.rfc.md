# LLP 5000: Snapback 6: the server behind the ordered wire

**Type:** RFC
**Status:** Draft
**Role:** Root of a proposed Snapback 6 corpus (LLPs 5000 and up)
**Systems:** a new server core and device driver under `snapback6/`; the numbered wire's SQLite server (`snapback4-core/src/engine/numbered2/`, behind a test gate today); the Snapback 4 server's perimeter (sessions, releases, the worker); Exact3's collection port, `sync/` pieces and conformance check; Contract's `collection` and `group`
**Author:** Claude Fable 5.2 (for Charlie Cheever)
**Date:** 2026-11-30
**Related:** [LLP 3000.043](./3000.043-a-client-core-designed-for-bounded-batches.rfc.md) (the device core and the cut, which this builds on) and [LLP 3000.043.000](./3000.043.000-the-snapback-4-server-against-the-ordered-form.research.md) (the Snapback 4 server read against it); [LLP 3000](./3000-snapback4.explainer.md); [LLP 4000](./4000-snapback5.rfc.md) and [LLP 4001](./4001-snapback5-sql-front-end.rfc.md) (shelved). In `expo/exact3`: LLP 1203 (what Exact owns, and backends by tier), LLP 1203.000 (a synced collection and the smallest server behind it), LLP 1203.001 (what an author needs beyond one row). In `expo/exact-llp`: LLP 1202 (one value), LLP 1205 (the plan across repositories)

## Summary

What is written about Snapback 6 so far goes from the device upward: a client core for bounded batches (LLP 3000.043), a wire that is a function, and the smallest server behind it (Exact3 LLP 1203.000), which Snapback's SQLite server already equals byte for byte for one collection. This RFC is the view from the other end: what Snapback 6 is as a server and a product.

Snapback 6 is the top tier of Exact3 LLP 1203: many partitions that move at one cut, membership as data, and a restored server or a copied device repaired. It is grown upward from the numbered wire, and each step is specified the way that wire is: promises to the app, then a wire that is a function, then a server held to a reference server's bytes.

It keeps Snapback 4's unit (a partition that a viewer reads whole), its three audiences, one order a store and one SQLite file. It does not keep Snapback 4's device, text rows, watermark, write ids, read rules evaluated on rows, or Quarry as the language an author writes. An author writes Contract, Rust and TypeScript, and an app that needs only the generic operations writes no server code.

Each section gives the options, a recommendation and a confidence. §12 lists what the full server needs that the public contract or the port does not give; three of those are cheap to settle now and dear later. §13 lists the decisions under 80%.

Nothing here is built except what §11 names as existing. The four properties every part is judged by are the owner's (2026-11-29): fast; ergonomic in Contract, Rust and TypeScript; suited to verification; and clean to reason about across the device, its store and the server.

## Terms

- **Store.** One app instance's data on a server: one database file, one incarnation and one sequence of positions.
- **Account.** A principal the server knows. **Installation:** one device store of one account, which numbers the actions it saves (Exact3 LLP 1203.000 §3.1).
- **Group.** A declared set of collections that one operation and one rule see together (Exact3 LLP 1203.001 D4).
- **Partition.** One instance of a group: a root row and the rows that belong to it. It is the unit a viewer may read, a device holds, a reply moves and a rule's reads are bounded by.
- **Position.** A length of the store's one history. An accepted or refused decision, a service's write and a membership change each add one. The *cut* of LLP 3000.043 §4 is a position.
- **Attached.** A partition an installation holds and the server keeps at the installation's cut. A partition that is being filled or has fallen too far back is **behind**: readable, at a cut of its own (LLP 3000.043 §4 and §7).
- **Action, number, chain, verdict, rule.** As in Exact3 LLP 1203.000 §3.1 and §5.3.

## 1. What it is, beside Snapback 4

### 1.1 A new data plane, and Snapback 4's perimeter carried

LLP 3000.043 proposed keeping the Snapback 4 server and changing its wire, and LLP 3000.043.000 sized that at about 4,950 lines in six patches inside `snapback4-core`. The server that was then built for the numbered wire took another road: six tables of its own and direct SQL, using only the engine's SQLite handle. Beside the first version, which ran the engine's fixture, a send of one row is 15 statements against 37, and a live row with its indexes stores 32 bytes against 339 (`SQL2-REPORT.md` on `sb6/wire2`).

Options:

1. **Extend Snapback 4's engine** with the ordered wire behind a protocol version. Every Snapback 4 feature is inherited, with its 31 internal tables, its meter and its partition log, and each rule of the new wire must be reconciled with them (LLP 3000.043.000 Part 2 lists fifteen).
2. **A new data plane.** Rows, the order, the rule, the wire and the reply are written new under `snapback6/`, from the numbered server. Snapback 4's perimeter is carried where it stands apart from rows: sessions and the provider protocol, release directories and hot activation, the worker with its effect ledger, the HTTP host.
3. **Everything new.**

Recommendation: 2. The data plane is where the four properties are won or lost, and a plane specified as a function cannot share state with an engine that is not. The perimeter is ordinary server work that Snapback 4 has already paid for. Whether each perimeter piece separates from the engine has not been read; a piece that does not is rewritten small. 75% for a new data plane; 60% that the perimeter separates.

### 1.2 What is kept and what is not

| Kept from Snapback 4 | In Snapback 6 |
|---|---|
| The partition as the unit of sync and of read authority | §2.3 |
| Three audiences: everyone, one account, a group's members | §3.1 |
| `read through` a parent | §3.1, as a group whose readers are another group's |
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
| Union audiences | Nothing: a row is in one partition (§3.1) |
| A horizon inside a partition (`last N by`) | Whole partitions, and a large collection declared in segments (§2.4) |
| Following (an engine-kept inbox for each reader) | A list over an eager group (§3.5); a wide fan-out is not designed |
| `complete` as a class of a device query | Coverage by partition (§2.4) |
| Quarry | Contract, and rule functions (§1.3, §7) |
| Dormant storage of removed columns | Declarations that only grow (§6.1) |
| Assets, word search, ephemeral tables | Named absences until each has a design of its own (§5.2 for the last) |

### 1.3 Quarry

Quarry is where Snapback 4's builders were charged most: its learning cost is named in all sixteen `data_modeling` calibrations (LLP 4000 §1), and LLP 4001's SQL front end over the same semantics met its stop with 43% to 64% of generated programs refused. In an Exact app the author already declares shapes and collections in Contract and writes logic in Rust or TypeScript; a second declaration language for the same rows would be a second schema authority.

Options: keep Quarry as the server's language with Contract importing its schema (Exact3 LLP 1203 D4); make Contract's declarations the one authority, with writes as generic operations or rule functions (§7.3); or both, with Quarry's evaluator running a Snapback 4 app's mutations as a rule of the app's own.

Recommendation: Contract's declarations are the authority and Quarry is not Snapback 6's language. Snapback 4 remains what it is for the apps on it. 65%.

### 1.4 What an app on Snapback 4 does to move

It is rewritten against the new forms; nothing upgrades in place and the wires do not interoperate. Three steps: a converter drafts Contract declarations from `schema.q` (tables, the three audiences, `read through`, indexes); each mutation becomes a generic operation or a rule function; data moves by an export and an import into a new store, which is a new incarnation for every device. An app that depends on something §1.2 does not carry waits for it or stays. 70%.

### 1.5 Why this is not Snapback 5's bet

Snapback 5 kept every mechanism of Snapback 4 and changed the words an author writes, and was judged by builder score alone. Nine blind reviews found the bet small (LLP 4000 §13), and LLP 4001 §13 states what a new bet would need: independent evidence that builders stay within an admitted subset, "or an explicitly authorized different engine/semantic contract".

Snapback 6 is the second. The contract between device, store and server changes (ordered decisions, one value, partitions held whole, a device that is Exact's), the owner authorized it (2026-11-29), and each step of §11 names the reading that ends it. Its evidence is not a builder score: it is LLP 3000.042's reading of the Snapback 4 device on a bounded store, and the counts of LLP 3000.043 §12.

Two lessons of Snapback 5 bind it. "Deleting a word does not delete the behavior the scorer reads": §1.2's right-hand column says where each behaviour went, and a behaviour with no entry is absent. And a builder comparison is a registered experiment with its rule written first, which is §11's last step.

## 2. The server past the smallest tier

The smallest tier is one collection, one partition and one viewer (Exact3 LLP 1203.000 §1). This section is what the server holds beyond it.

### 2.1 Rows at rest

Options:

1. **A table for each collection with typed columns**, as the numbered server has for Notes. SQL can read it; every boundary converts, and the server and the device have two layouts to prove equal.
2. **One ordered table from key bytes to LLP 1202's row image**, and one of index keys, each key prefixed by its partition. This is the device's layout. A partition is a key range, so a fill is a range scan and a detach is a range delete, and a check across tiers compares bytes.
3. **Exact3's byte store on the server.** One store on both ends; no SQL, and a second storage engine to qualify on a server.

Recommendation: 2, decided by LLP 1202's reading R6 taken on this server: a decision's statements and time beside option 1's for the same rows. 70%.

### 2.2 The order

One sequence of positions a store. A decision takes a position whatever its verdict (Exact3 LLP 1203.000 §5.9), and so does a service's write and a change of membership. Every changed row is stamped with the position that changed it. A reply states one position, and its rows, the installation's frontier and its attachments are read at that position. 85%.

A position for each partition would let two partitions be written at once later. It is not taken: a list and its count would then name two states, and LLP 3000.043 §4 has a view the server never held in four events under that form.

### 2.3 What a partition is

A group is declared with a key (§7.1): none, the account, or a root collection. Its partitions are then one for the store, one for each account, or one for each root row, and a row of the group belongs to the partition of its root (Exact3 LLP 1203.001 D1, belonging). A partition is created by the add of its root row and removed with it.

Who may read a partition is §3.1. For a group with members, membership is rows of a collection the group names, written through the group's rule like any other row. The server keeps a directory from account to partition, written in the transaction that changes a membership row, and a log of that directory's changes by account and position, so that a reply can say what an account gained and lost since a base. 75%.

### 2.4 How much of a partition a device holds

Exact3 LLP 1203.001 §8 names three holdings: whole in memory, whole in the store, and part held. Under the third a device cannot answer a range or a count over rows it lacks, so the view of a pending action stops being a function of the store, and that document promises no form across it. Snapback 4's `last N by` is the third holding.

Options:

1. **Part held, as Snapback 4.** A horizon bounds what a device acquires within a partition. It needs `complete` as a class, residency classes for each read site, and a rule for a prediction that reads past the horizon.
2. **Whole or not at all.** A device holds every row of an attached partition, in its store, and none of a partition that is not attached. Coverage is a set of partitions. A collection too large to hold whole is declared in segments: the group's key is the root and a bucket computed from a field (a calendar month, a fixed count of an ordinal), so each segment is a partition and the device attaches the ones its window shows.

Recommendation: 2. Every promise of Exact3 LLP 1203.000 §3 then holds for each partition as written, and "not held" has one meaning. What it costs: an author with a long feed declares a bucket; a rule that reads across segments is not predicted (§3.4); a count across segments is a maintained value on the root. Whether the server should split segments itself, as a range that divides when it grows, is open (§13). 65%.

### 2.5 Which partitions a device holds

The server keeps each installation's attached set, and a request changes it by naming partitions to attach or let go. A group is declared **eager** (the server attaches every partition the account gains, to a limit) or **lazy** (attached when the app opens it). A reply moves every attached partition to one cut or marks it behind; a partition with no change since the base costs the reply nothing, which is its evidence that nothing changed. Limits, the server's: partitions attached to one installation, and partitions one reply may move. 70%.

### 2.6 Finding what changed

The Snapback 4 server answers a viewer who holds 801 partitions in 0.03 ms at the global head and in 6.7 ms after any unrelated commit, because it rebuilds the viewer's membership intervals and probes each (LLP 3000.043.000 Part 4).

Options: a feed written for each reader at each write, which costs a write its readers; a directory of changed partitions by position, scanned from the base, which costs a reply the store's unrelated writes; or one stamp a partition (the position of its last change), kept in memory and probed for each attached partition.

Recommendation: the stamp. A write touches one stamp whatever the partition's readers; a reply reads the stamps of the attached set and then only the changed partitions' rows by position. Thresholds, set before any reading: with 801 attached, an idle reply after an unrelated commit takes at most 0.1 ms, and three changed partitions of one row each add at most 0.3 ms. 75%.

### 2.7 At most once

An action is its installation and its number, and nothing else names it (Exact3 LLP 1203.000 §3.1). LLP 3000.043 §4 also carried a write id and kept a record by write id so that a copied store could settle its intents. With no id a caller can supply, that record has nothing to protect.

Recommendation: no write id at any tier. For each installation the server keeps what Exact3 LLP 1203.000 §5.4 states, and past acknowledgement, for a stated age, each number's chain value and verdict (33 bytes a decision). A copied store presents its numbers with their chain values. Up to the first number where the chains part, its actions are the ones the server decided, and it takes their verdicts; from there on they are other actions, and it submits them again as a new installation of the same account. Past the stated age an action the server cannot place is held and the app is told. 75%.

This restates LLP 3000.043 §4's rule for a copy and removes its case of one id saved with two digests.

### 2.8 What one transaction holds

A decision is one transaction: the rule's changes to rows and index entries; the position; the stamp of each partition written; the installation's frontier, chain value and verdict; a membership change's effect on the directory and its log; the server's stamps for who made a row and when (Exact3 LLP 1203.001 D5); and a record of each effect a worker must deliver (§7.4). A stop leaves all of it or none.

A reply is one read snapshot: the rows owed, the frontier, the outcomes not yet acknowledged, and the installation's attachments, at one position. Requests that decide are answered one after another. 90%.

### 2.9 The store it runs on

One SQLite file a store, in WAL mode with full synchronisation, and one writer. The core is written against a small storage interface (ordered keys, a transaction, a read snapshot), so the simulator runs the shipped core over a double that drops a reply, rolls back and stops inside a commit.

What comes after one file is more stores in one process, then a larger machine. A second engine, a replica or a shard is not designed here: Snapback 4's Postgres program is ten documents and its commit rate behind the adapter was 120 a second against 3,700 to 4,200 on SQLite (LLP 3000.009.001 §3.3). The reading that reopens it is a real app at one file's limit. 80%.

## 3. Queries, rules and permissions

### 3.1 Who may read a row

Snapback 4 evaluates a table's read rule to decide an audience and refuses every shape but three with `E_SYNC`; builders who needed a fourth made private rows public or dropped a reader (LLP 3000.036, item 1).

Options:

1. **A read rule on each row**, with a rule language, its inversion into audiences, and a recheck when a row a rule reads changes.
2. **Membership of the partition.** A viewer reads a row exactly when the viewer may read its partition, and a row is in one partition. A group's readers are declared as one of: everyone; the account that is the partition's key; the accounts in the group's membership collection; or the readers of another group's partition (*through*). No rule runs on a row to deliver it.

Recommendation: 2. It is what Snapback 4's devices already do with delivered rows (LLP 3000.043 §8), stated as the whole rule. A viewer's image is then the union of whole partitions at one cut, which is the sentence the oracle of §8 computes. What an author gives up is a row readable by two unrelated audiences; the remedy is a partition whose members are both. 75%.

### 3.2 A field some readers may not see

LLP 1202 §2.3 specifies a withheld field: a marker in a viewer's projection, a delta between projections, and types in three languages that cannot read it as a zero. Recommendation: not in the first server. A private field is a row in a partition of its owner. The marker stays specified, since adding it later changes no row already stored. 70%.

### 3.3 Who may write

The rule decides, and it is given the actor (Exact3 LLP 1203.001 D5). The generic rule takes declared guards, each a contingent reason: only the row's maker; a role in the actor's membership row. An actor who is not a reader of a partition cannot write it, with one declared exception for a group that takes rows from non-readers (a request to join). Anything else is a rule function (§7.3). 80%.

### 3.4 What a rule may read

Rows by key, ranges of a declared order and counts (Exact3 LLP 1203.001 D1), in the partitions the operation names, and the actor's membership row in each. The server answers every read. A device answers a read of an attached partition, and for a partition it does not hold answers *not held*: the action is then saved and numbered with no prediction, shows nothing until it is decided, and counts as waiting (LLP 3000.043 §6). 75%.

### 3.5 A list across partitions

"My conversations, newest first" reads one row from each of many partitions. Snapback 4 answers the general case with Following: an inbox the engine keeps for each reader, filled by a background fan-out with pacing and fairness rules.

Recommendation: a list across partitions is an order over a collection of an eager group, which the device holds whole. The value it sorts by is a field of the root row, written by the action that changes it: sending a message adds a row to the thread and sets `latest` on the conversation, one action across two partitions. Nothing is written for each reader. A group too wide for its members to hold every root (a public feed with a million followers) is not served by this and has no design here. 65%.

### 3.6 When a rule's answer changes

Only membership changes what a viewer may read, and a membership change is an event at a position.

- **A gain.** The directory's log shows it in the first reply past that position. An eager group's partition is attached behind and fills as a replacement (LLP 3000.043 §7); a lazy one becomes attachable.
- **A loss.** The reply carries a detach for the partition, installed in the batch that installs the reply: its rows go, or are frozen where the group declares that delivered history is kept. An action still pending on it is refused by the server, as *not a member*, and comes back as a kept refusal.
- **An end time.** A membership row may carry an instant. The server treats the member as gone from the first position after that instant, and the partition's metadata on the device carries the instant, so that a device offline past it shows nothing of the partition (§12).

No list is run again and no delivered row is judged again. A window changes when a batch commits, or at an instant the stored metadata named in advance. 75%.

### 3.7 A query the device cannot answer

Search over what is not held, a count across every partition, an administrator's table. Each is a server function over one read snapshot, reached as a plain fetch (Exact3 LLP 1203 tier 1), and its type says it is not available offline. It is not part of sync, and nothing a device stores depends on it. 80%.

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

An operation's tag and a reason's code are permanent numbers. A server reads every operation a shipped client can write, and a client lists a reason it does not know as a refusal (Exact3 LLP 1203.001 D6). A rule may therefore change between releases with no generation: a device predicts with the rule it was built with, the server decides, and the two already differ whenever their rows do. 80%.

### 6.3 An incompatible change

A retyped field, a new key, a collection moved between groups. It is a new family, filled by a migration that runs on the server as bounded service writes, each a position. A device built for the old family is told to update; what it had pending is refused and kept, with the author's turn (Exact3 LLP 1203.001 D7), so the new build can offer it again. 65%.

### 6.4 A release

An immutable numbered directory: the declarations the Contract build emitted, the rule module if the app has one (§7.3), and the worker's code (§7.4). It is activated in one transaction at one position without a restart. Rolling code back over data that has grown is safe by §6.1, since the older code is an older reader of its own rows. 75%.

## 7. What a developer writes

### 7.1 On the device

The forms of Exact3 LLP 1203.000 §6 and LLP 1203.001, unchanged, and three things on a group's declaration: its key, its readers, and whether it is eager. Spelling is the Contract specification's; this is the shape.

```contract
shape Conversation
  id: string
  title: string
  latest: instant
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

group chats by conversations: conversations, participants
  readers participants.account
  eager
group threads by conversations: messages
  readers through chats

component Thread(c: Conversation)
  state draft = ""
  action send
    write messages.add(Message(conversation=c.id, text=draft))
    write conversations.set(c.id, latest=now)
    draft = ""
  view
    column
      if behind(messages.of(c.id))
        text "Loading earlier messages"
      for m in messages.of(c.id)
        text m.text opacity=(pending(m) ? 0.6 : 1)
```

`chats` is eager, so the list of conversations is whole on the device and sorts by `latest`. `threads` is attached when a thread is opened. `send` is one action that writes two partitions and is accepted or refused whole. In Rust and TypeScript the generated handle is the one LLP 1203.001 §9 shows, with a partition opened from its group by key.

### 7.2 On the server, for the generic rule

Nothing. The Contract build emits the declarations, and the server loads them as a release. In development the command that runs the app runs the server beside it and activates each build. 80%.

### 7.3 A rule of the app's own

A sum that must match its parts, a seat that only one may take, a quota. One pure function of the rows it reads, the operation and the actor (Exact3 LLP 1203.000 §6.3), from one source, run on the device to predict and inside the server's transaction to decide.

Options:

1. **Quarry**, whose evaluator already runs on both ends, is metered and records what it read. It is the language §1.3 declines.
2. **Rust**, compiled into the app for the device and to WebAssembly for the server, where it is loaded from the release and run under a fuel limit. Snapback 4 hosts native jobs this way already. Rules have no floating point (LLP 1202 §7, question 3), so the two compilations agree.
3. **TypeScript**, run by one engine on both ends. Hermes on both ends works today and offers neither a fuel limit nor a proof that two runs agree; Exact3's own engine is designed to give both (LLP 1189).

Recommendation: Rust first. TypeScript when Exact3's engine runs a function identically on both ends; until then a TypeScript app uses the generic rule with declared guards, and its other server logic is TypeScript (§7.4). 60%.

### 7.4 Other server logic

Sending a notification after a message, a nightly clean-up, a webhook from a payment provider. Each runs in a worker process beside the server, in Rust or TypeScript, supervised by it:

- **An effect** is recorded in the transaction of the decision that causes it and delivered at least once, with a key the handler can use to make it happen once.
- **A schedule** fires at an instant.
- **An endpoint** answers an HTTP request from outside.

Each changes rows only by submitting an action as a service account, which the rule decides like any other. So every writer of a collection keeps the rule, which is what Exact3 LLP 1203.000 §5.8 asks of a backend, and no handler holds a transaction. 75%.

## 8. Verification

### 8.1 What is the specification

The promises of Exact3 LLP 1203.000 §3, restated for many partitions and two viewers, as a child of this document. Three change in statement and none in kind: the view is a fold for each attached partition and says which partitions it does not hold; the confirmed rows are the server's at one position for every attached partition, and at its own stated position for one that is behind; and a reply is installed in one batch for the attached partitions it moves, while a replacement is published by one batch (LLP 3000.043 §7). One is added: a viewer's confirmed rows are rows of partitions the viewer could read at that position. 85%.

### 8.2 The wire is a function, and the server equals a reference

The full wire is specified as the numbered wire is: after any calls at the server's doors one reply is right in every byte. A reference server with no clock, randomness or SQL is that function as code, and the SQLite server is held to it through the same doors, with calls stopped inside and the real process ended and reopened. A table of changed servers, each one sentence left unkept, is the check's own check. Time enters as an argument at the door (Exact3 LLP 1203.001 D5), and so does the account. 80%.

### 8.3 The oracle and what it may not read

A reference machine that takes only what the world can see (each action, each packet, each service write, each stop, reopen, restore and copy, and what each app was shown and told) and derives what is owed before it looks at an answer. It reads nothing from the client or the server it judges, and its stimulus is built by neither. LLP 3000.043 §12 records three passes in which a model's oracle read the client's own log or cursor and passed wrong clients; the rule is from that. 90%.

### 8.4 Disclosure as one property

A viewer's replies are a function of that viewer's projection of the history. Two generated histories that differ only in partitions the viewer cannot read, or in positions of writes to them, give that viewer the same bytes. Positions are therefore not sent as they are: a reply states its cut as a count of the events the viewer could see, or the property is weakened by name to allow a count of all events. Which of the two is open (§13). 80% for the property.

### 8.5 What Snapback 6 must pass

- Exact3's conformance check at tier 2b, as a dependency pinned by revision (it passes today for one collection).
- The full wire's conformance against its reference, at three limits values, with calls stopped inside and the process ended on real SQLite.
- The promises on every small history: two partitions, two viewers, two installations of one account, with a membership gained and lost, a restore and a copied store in the alphabet together.
- Each seeded wrong version refused by the promise named.
- §8.4 on generated histories.
- The shipped driver over the shipped store under the byte store's power cuts, judged by the same machine.

A check that has not been seen to fail proves nothing, and a model is not the specification until two blind readers fail to break it (LLP 1205 §8).

## 9. Speed

The numbers that count, each read against Snapback 4 on the same fixture and machine and against a plain SQLite table as the floor, in alternating pairs at equal sync calls, with counts beside times and thresholds written before the reading.

| Cell | Threshold proposed |
|---|---|
| Decisions a second on one file, one row each | at least Snapback 4's 3,700 to 4,200 |
| Statements for one decided row | at most 22 (the numbered server: 15) |
| An idle reply, 801 partitions attached, after an unrelated commit | at most 0.1 ms (Snapback 4: 6.7 ms) |
| A reply of three changed partitions, 801 attached | at most 0.4 ms |
| A first fill, rows a second | above Snapback 4's snapshot |
| Stored bytes a row with one index, beyond the row's image | at most 48 |
| Memory for one waiting installation | at most 4 KiB |
| One device's save to another device's screen, one network | at most 100 ms at the median |

The device's cells are LLP 3000.043 §12's and are not restated. A server reading on a loaded machine is not recorded.

## 10. Running it

### 10.1 The shape

One binary and one directory on a small machine, behind a TLS proxy, with the worker of §7.4 supervised by it. The same binary is what a developer's machine runs beside the app. A managed service is many stores in one process behind a router, and has no design here. 85%.

### 10.2 Backup and restore

LLP 3000.043 §4 requires that a restore keep every decision a device was told. A backup taken on a schedule cannot: decisions after it were told and are gone.

Recommendation, in two parts. A restore is always a new incarnation: every device replaces its partitions and submits again what it still holds, and an outcome that differs from one already told is reported to the app as changed. That path is required whatever else is built, and is built first. Then, as a setting for a store that has somewhere else to write: a decision reaches an archive of the log before its reply leaves, so a restore loses nothing told. Its cost is a wait on every decision, and it is read before it is a default. 70%.

### 10.3 Scaling

More stores a machine; then a larger machine. One store has one writer. 80%.

## 11. The order to build it

Built today: the numbered wire's server for one collection, equal to Exact3's reference across 7.55 million generated calls (`sb6/wire2`, `sb6/conform1`), and a serving binary for it (`sb6/serve1`); an executable model of LLP 3000.043 §4 to §7 (`sb6/model`), which its readers say is not yet a specification.

Each step ends itself, or the direction, on the reading named.

| Step | What | Ends on |
|---|---|---|
| 0 | Notes on the numbered wire against the real server, end to end (in flight, in the data line) | That line's rules |
| 1 | The promises and the full wire for many partitions and two viewers: a reference server and a search | A promise that cannot hold without an unbounded wait or a batch the size of a partition; or a second server written apart from the text that three rounds of corrections to the text do not bring to the first's bytes |
| 2 | The SQLite server held to the reference, and §9's server cells | An idle reply over §9's threshold after the stamp is in memory; a decision past 22 statements |
| 3 | The list app of Exact3 LLP 1203.001 §9 shared between two accounts: the device driver over the port | The driver needs a change to `store/` that names a protocol's noun |
| 4 | The chat slice of LLP 3000.043 §12, on the phones | That section's thresholds |
| 5 | Accounts, registration, the carriage and the hint | §9's last cell |
| 6 | A compatible revision, a release and a migration | A device must fetch again for a compatible revision |
| 7 | A rule function in Rust on both ends, and the worker | One source gives two answers on the two ends |
| 8 | Backup, restore and a copied device, on the real process | A told outcome changes with no report |
| 9 | One Snapback 4 app moved, as a registered builder comparison | The comparison's rule, written before it runs |

Steps 1 and 2 are this line's and need nothing from another. Step 3 is the first that needs §12's answers.

## 12. What the full server needs that the contract or the port does not give

The first three are cheap before the door's answer types and the rule's signature are fixed, which Exact3 LLP 1203.001 §7 lists as next, and dear after.

1. **The door has no partition.** An open names a collection, and a read answers rows or a refusal (Exact3 LLP 1203.000 §6.1). The full driver needs an open to name one partition of a group, as opaque bytes beside the collection's name; a read's coverage to say *not attached* and *behind* beside loaded and hole; and a saved action that shows nothing because it could not be predicted, counted as waiting and marking no row.
2. **A rule's read has two answers**, a row or absent. A device that does not hold a partition needs a third, *not held* (§3.4). The second holding never returns it. A signature that cannot say it does not carry a rule, or the bindings generated from it, to the full driver.
3. **A group is its own store with its own numbering** (Exact3 LLP 1203.001 D4). In the full driver an installation has one numbering across every partition, one backlog, and one device store an account. Asked: that `waiting`, `refused` and the limit of 64 be stated so they can be computed for a group from one log; that "a turn that writes two groups is refused" be the tier's limit and not the form's meaning; and that a device-only collection may share a batch with an action on any group.
4. **How a driver outside Exact's tree is built into an app** (Exact3 LLP 1203 §6, question 1). A prebuilt library sees a shim, and no shim exposes the collection port. Recommendation: an app pins the driver's source, as it pins Exact's; the reason for a prebuilt library (a second SQLite in one process) does not apply to a driver with no database of its own.
5. **No write id** (§2.7): Exact3's `sync/api` owes the call that makes a new installation from a copied store (Exact3 LLP 1203.000 §6.5 lists it), and LLP 3000.043 §4's settlement is restated over chain values.
6. **A request names neither the declarations its client runs nor the batch its store can take.** The server's limits stand in for the second, so a server that serves a store with a 1 MiB bulk limit holds every device to it. The revision of the wire that adds a fill in pages (Exact3 LLP 1203.001 §8) is the place for both.
7. **The host's pace has no event for a hint.** *Ready* serves if a hint may be read as one.
8. **An open shows the stored view before anything runs.** A membership that ended while the device was off needs one stored instant for a partition that an open honours before it shows a row (§3.6).
9. **A new incarnation ends exchanging** (*wrong peer*). The full driver replaces every partition and submits again what it holds, and needs the owner to permit that.

## 13. Open questions

Each is under 80% or is the owner's to decide whatever the confidence.

1. **A new data plane with Snapback 4's perimeter carried** (§1.1). 75%.
2. **Quarry is not Snapback 6's language** (§1.3). 65%.
3. **An app on Snapback 4 is rewritten to move; nothing upgrades in place** (§1.4). 70%.
4. **What is not carried** (§1.2): union audiences, a horizon inside a partition, Following, and for now assets, search and ephemeral tables. 70%.
5. **A device holds a partition whole or not at all** (§2.4), and a large collection is declared in segments. Whether the server should instead split a growing partition by range is undecided; a declared bucket lets a device place a new row with no word from the server, which a prediction needs. 65%.
6. **Readers are a partition's members and nothing else** (§3.1). 75%.
7. **A list across partitions is an eager group, and nothing fans out to readers** (§3.5). 65%.
8. **A rule function in Rust first and TypeScript later** (§7.3). 60%.
9. **A restore is a new incarnation that may report changed outcomes; the archive that prevents it is a later setting** (§10.2). 70%.
10. **Whether a reply's cut may reveal the count of events a viewer cannot see** (§8.4). Hiding it costs a count for each account; showing it weakens the disclosure property by one named number. Recommendation: show it, and name it. 60%.
11. **Whether this document merges to `main` as a Draft** after its panel, as LLP 3000.043 did. It adds a design document, which this repository's rules reserve to a person.

## 14. The four properties

- **Fast.** A decision is one transaction of about twenty statements; a reply's cost follows what changed for that viewer and not what the viewer holds; a compatible revision moves no data.
- **Ergonomic.** One declaration language; no server code for the generic rule; a refusal that returns the author's own turn; push with no line written.
- **Suited to verification.** The server is a function of its calls, held to a reference by bytes; the oracle reads only what the world can see; disclosure is one property of replies.
- **Clean across device, store and server.** A view is whole partitions at one cut with the pending actions folded over them, in the same bytes on both ends.
