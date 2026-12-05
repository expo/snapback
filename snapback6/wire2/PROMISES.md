## 3. What the app is promised

*(Draft for LLP 1203.000 §3. It replaces "What every driver shares".)*

This section is the specification of a synced collection, under either contract of §1. The wire (§4 to §6) and a client's use of the store exist to keep these promises: a client and a server that follow every wire rule and break a promise show a wrong rule. Each promise is a statement about what the app calls, what it is told, what the store holds and what the server did, so a check needs nothing else.

### 3.1 Terms

- **Owner.** A store has one live owner at a time (LLP 1172.026.004 §2). The calls below are an owner's.
- **Action.** One call by the app that changes the collection: one operation on it, with any edits to device-only collections that belong to the same user action (§2).
- **Number.** An installation numbers the actions it saves 1, 2, 3 and on, in the order saved, leaving no number out. A saved number is never given to another action.
- **Handle.** An installation's id and a number. Nothing else names an action: the caller supplies no id and the wire carries none.
- **The rule.** `apply(rows, operation)` is a pure function of the collection. It gives new rows, or a refusal with one reason, and never more than 256 rows. The server decides with it, and the client lays pending actions with it.
- **Verdict.** The server decides each number of an installation once, in number order: *accepted*, or *refused* with the rule's reason.
- **Position.** The server's history of the collection is one sequence of events: its decisions, accepted and refused, and other writers' changes. A position is a length of that sequence. The rows at a position are the result of the accepted decisions and the changes before it.
- **Certified.** `open` gives an uncertified owner, and the store says whether the image it opened is durable: held as a strict commit that returned is held, so that a power cut takes nothing of it back (§3.6). `certify()` certifies the owner, with no commit when the image is durable and with one strict commit otherwise. A new store holds no image: its first `certify()` commits its installation id. An uncertified owner answers `first_view()`, and `poll` with *uncertified*; every other call but `certify` returns *uncertified* and does nothing. *Lost authority* (P10) comes before *uncertified*.

### 3.2 What may happen

The promises hold across every sequence of these:

- a process stop at any point, inside a store call included;
- a power cut, after which the store holds every strict commit that returned and, of the batches committed after the last of them, a leading part (§3.6);
- a store call that fails, is refused, or whose result is not known;
- a request or a reply lost, delayed, repeated, or delivered out of order;
- a server stop during an exchange, and a server restart;
- changes by other writers.

After a lost result and after a power cut, each batch at issue is in the store or it is not. The promises speak of which, and a check is told which (§3.7); no answer of the client is its evidence.

### 3.3 The state and the calls

A certified owner's store holds one state, and the calls show all of it:

- *L*, the number of the last saved action, 0 when there is none;
- *F*, the frontier, at most *L* and 0 while no action has a verdict. The numbers above *F* through *L* are exactly the **pending** actions, each with its operation;
- *K*, the **kept refusals**: numbers at or below *F*, each with its reason and its operation;
- the **confirmed rows**, and the position they stand at.

| Call | What it does | What it returns |
|---|---|---|
| `open(store, incarnation)` | Takes ownership of a store, choosing an installation id for a new one. | An uncertified owner with authority, whatever became of the owner before it; *wrong peer* for a store of another incarnation; or the store's failure |
| `first_view()` | Reads. | The view (P6) of the image an uncertified owner opened; `window()`'s answer on a certified one |
| `certify()` | Makes durable what the owner found at open. On a certified owner it commits nothing. | *L*; or *unknown* |
| `act(operation, edits)` | Saves an action in one strict batch: the operation at number *L* + 1, and the edits. | *saved* with the handle and, where the operation makes a row, its key; *unknown* with that number; or *not saved* with a reason |
| `poll(handle)` | Reads. | *uncertified*; *not this store's*; *not saved*; *pending*; *refused* with the reason; *settled* (P4) |
| `writes()` | Reads. | The pending actions and *K*, in number order: each handle, *pending* or *refused* with its reason, and the operation's exact bytes |
| `dismiss(handle, edits)` | Removes one kept refusal and makes the edits, in one strict batch. | *dismissed*; *not kept*; or *unknown* |
| `window()` | Reads. | The view (P6): at most 256 rows in key order, each marked pending or not |
| `request()` | Reads. | The bytes of the next request (§5.7) |
| `install(reply)` | Applies a reply in one batch, strict when it keeps a refusal. | *installed*; *nothing new*; *refused by the server* with its reason; *wrong peer*; *copied store* (§9); *not a reply to this store*; or *unknown* |

Every call of an owner may also return *lost authority* (P10) or the store's own failure, and then it committed nothing. The types of these calls, their limits, the meaning of each reason and their bindings in Contract, Rust and TypeScript are `sync/api`'s (§10); the bytes of an operation and of a row are the collection's codec. A device-only collection is read through the store's own view of it (§2), not through these calls. The app does not carry bytes: the host makes `request` and `install` over its transport, and P9 counts the exchanges it completes. A handle is plain data: it may be stored, and polled by a later owner. `sync/api` also owes an author: how an owner is closed so that a later one can open; how a device-only collection is read and edited alone, and the limits of a batch; where the incarnation comes from; which contract a collection is on; and what one turn of logic is in each binding.

*Not saved* has these reasons, the first that holds: the operation is not one the collection's codec can write; the pending actions and kept refusals together number 64. An operation the rule would refuse on the rows shown is saved all the same: the server decides it. Where an operation makes a new row, the client derives its key from the installation and the number (§5.7), so the saved operation's bytes are the client's.

The edits of a call are unconditional and applied in order, so the last edit of a key decides it. An app that computes them from something it read (a Save that appends a draft's text and removes the draft) reads and calls in one turn of its logic, so that no other edit comes between.

### 3.4 The promises

**P1. Saved stays saved.** After `act` returns *saved* with number *n*, every certified owner of that store has *L* ≥ *n*, and number *n* is that action.

**P2. A call commits one batch or none, and one number settles an unknown.** A call that returns anything but its success or *unknown* committed no batch. A call that returns *unknown* leaves its owner without authority; its batch is in the store or it is not. For `act` returning *unknown* with number *n*: the first `certify()` of a later owner to succeed gives *L*, and the batch is in the store exactly when *n* ≤ *L*. The app reads it before it acts again, because a number that was not saved is given to the next action. For `dismiss`: the first `writes()` of a later certified owner, read before another dismissal of that handle, lists the refusal exactly when the batch is not in the store.

**P3. One batch.** Each of these is whole or absent in every image of the store, and applied once: an action's operation with its edits; a dismissal with its edits; a reply's rows, position and frontier with the pending actions it retires and the refusals it keeps. This follows from §3.6 and the calls above; it is stated because apps rely on it.

**P4. `poll` reads the state, and the state is true.** For a certified owner of installation *i*, `poll` of installation *j* and number *n* is the first of these that holds: *not this store's* when *j* is not *i*; *not saved* when *n* is 0 or above *L*; *pending* when *n* is above *F*; *refused* with reason *r* when *K* holds *n* with *r*; *settled* otherwise. *K* holds *n* with *r* only when the server refused *n* with *r*. A number at or below *F* that *K* does not hold was accepted by the server, or was refused and a batch dismissing it is in the store.

**P5. A refusal is kept until a batch dismisses it.** Once `install` has returned *installed* for a batch that keeps a refusal, or `certify()` has returned with it in the store, every certified owner has it in *K*, with its reason and its operation's exact bytes, until a batch that dismisses it is in the store. Nothing in §3.2 removes it. *K* changes in two ways only: an `install` adds the refusals among the numbers it passes, and a dismissal removes one. A reply that repeats an older refusal adds nothing.

**P6. The view.** `window()` is `fold(confirmed, pending)`. Begin with the confirmed rows. For each pending action in number order, take `apply` of the rows so far and its operation; where `apply` refuses, keep the rows so far. A row of the result is marked pending when the confirmed rows hold no row of its key, or hold a different image for it. A key the pending actions remove has no row in the view; `writes()` is where a pending removal shows. `first_view()` is the same function of the image an uncertified owner opened; a power cut may take that image back, so it serves the first frame and is evidence of nothing.

**P7. The confirmed rows are the server's at one position.** They equal the server's rows at a position that holds this installation's decisions through *F* and none after it.

**P8. Nothing goes back while an owner lives.** *L*, *F* and the position never decrease, and `install` raises *F* only together with the verdict of every number it passes. A power cut may return the store to an *F* and a position it held before, no earlier than those of its last strict commit that returned. The actions above that *F* are pending again and receive the same verdicts. A power cut takes back nothing else: no saved action, no refusal P5 covers, no dismissal that returned.

**P9. Progress.** A request made while actions are pending carries a leading part of them that is not empty; its length is the client's choice. Take any state §3.2 can reach, with a live certified owner and *p* pending actions. Suppose that from then on the app saves nothing more, no process stops and no power is cut, store calls succeed, no other writer makes a change, no request or reply made before then is delivered, the installation is registered with the server, and each request is answered by the server and `install` is called with its reply before the next request is made. Then each exchange retires the run it sent, and after at most *p* exchanges, or one when *p* is 0, nothing is pending, the position is the server's last, and the view equals the server's rows.

**P10. The fence.** After a store call of an owner fails, is refused, or loses its result, every later call of that owner returns *lost authority*, reads nothing and writes nothing. The app is told nothing computed after a fault.

**P11. A reply changes all or nothing.** `install` applies a reply in one batch or changes nothing. A reply whose position is not above the owner's changes nothing. Under the numbered wire, what `install` answers is the first row of §5.7's table that holds.

P1, P2, P3, P5, P6, P10 and P11 hold whatever bytes a server sends: P6 is a function of the store alone, and `install` takes no row that is not a row. P4, P7, P8 and P9 are about a server that keeps §3.6, under either contract.

### 3.5 Not promised in version 1

- **A copied store.** Two stores with one installation id, as after a restored backup, break P4. The numbered contract detects the copy and tells the app *copied store* (§9); the snapshot contract cannot.
- **A server put back to an earlier state, or replaced.** The owner is told *wrong peer* and nothing repairs it.
- **A collection of more than 256 rows**, more than one partition, and the rest of §9.
- **An action of more than one operation.**
- **Which verdict *settled* stands for** once a batch has dismissed a refusal: the store keeps no record of dismissed numbers.
- **The end of an installation's 64-bit numbers.**
- **Progress while the app keeps saving or other writers keep writing**, at the end of the server's 64-bit count of positions, and any bound in time. P9 counts exchanges.
- **Provisioning.** How an installation is registered with a server and how a host learns the incarnation is the backend's (§5.6).

### 3.6 What the promises rest on

- **The store** (LLP 1172.026.004 §1 and §2, LLP 1172.026.005 §3): one live owner; a batch is whole or absent in every image; a strict commit that returned survives every power cut, and makes durable every batch committed before it; the batches a power cut leaves are a leading part of those committed; at open it says whether the image is durable, and says so only when it is.
- **The port** (§2): a driver's records, its rows and an app's device-only edits commit in one batch.
- **The server**, under either contract: the installation is registered with it; it decides an installation's numbers in order, each once, by the rule, and gives a number the same verdict whenever it is asked; a reply's rows and the frontier it states are read at one position; a stop leaves an exchange whole or absent; a restart loses nothing. Under the numbered contract its reply is also one function of the calls before it (§5).

### 3.7 How they are checked

Every check judges from the calls and their returns, the events of §3.2 with what the store held after each, and the server's history. It reads *L*, the pending actions and *K* from `certify()` and `writes()`, and takes *F* as the number before the first pending action, or *L* when none is pending. It derives what a promise requires before it looks at an answer, and takes nothing it expects from the client under check. P7 is judged twice. From the store: the confirmed rows it holds equal the server's rows at the position it holds, and the installation's frontier at that position is *F*. Through `window()`: those rows folded with the pending operations are exactly the rows shown. The first alone would trust the store's reading; the second alone would pass a confirmed row that a pending removal hides.

1. **A search of every small history.** A reference client and a reference server, each a pure step function, and a store reduced to the laws of §3.6 with a stop at every point. The limits are scaled down (2 pending, 2 rows in the collection, 2 images a reply) so each is reached. Every sequence of §3.2's events to a stated depth is run, and each promise but P9 is a predicate evaluated after every step. P9 is judged from each state reached, by running its supposition for the exchanges it allows.
2. **The same predicates as monitors** on the shipped client over the shipped store, in the conformance walk and the power-cut sweeps (§8).
3. **Notes written against this section and `sync/api`'s interface alone.** What its author had to learn from elsewhere is a defect of one of them.

The search's seeded wrong versions are its `seeded` check: for each promise, at least one small change to the reference client that breaks it and that the search must catch.
