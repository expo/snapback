# Panel review of LLP 5000 (Draft, 2026-11-30): grok

**Seat:** Grok (grok -p, grok-4.7, reasoning xhigh, edits and writes denied)
**Revision reviewed:** 49921f58e5 on `sb6/rfc`, as a copy with the owner's name, local paths and the author line removed
**Mode:** blind to the other seats, read-only, one pass; fundamental issues only
**Brief:** [5000-snapback6.panel.brief.md](./5000-snapback6.panel.brief.md)
**Received:** 2026-11-30 17:12 local; exit 0; verbatim below, unedited.

---

I'll read the Snapback 6 RFC first, then check the background documents only where a claim needs to be verified.The RFC is in. Next I’ll check the public contract and the decided device cut against the places this design depends on them.The design is the right kind of server for the decided cut. Four places break it, and one more breaks the evaluator the speed and verification claims rely on.

## 1. The chat example is illegal under the contract §12 asks to keep

The product example in §7.1 is one action, `send`, that writes `threads` and `chats`. Those are two groups. Exact3 LLP 1203.001 D4, accepted in direction, says a group is one store with its own numbering, its own history and its own position, that an account which reads the group holds all of it, and that a turn which writes two groups is refused. D1's belonging names another collection of the same group. LLP 1203.000 §2 gives a driver one grant for one source, and a batch that names another source is refused. LLP 3000.043 §4, which is decided, has one header and installs one reply for every attached partition in one batch, because a list and its count must be one state the server held.

§12 item 3 asks for three readings of that text: per-group status computed from one log, the two-group refusal treated as a tier limit, and a device-only collection sharing a batch. It leaves in place the group's own position, the rule as one function over that group's rows, and "holds all of it." With those left standing, `latest` and the new message are two histories, and the one-header rule that LLP 3000.043 §4 exists for does not apply to them. The door's answer types are what LLP 1203.001 §7 says to fix next, and they take the group as the unit of status.

Revise D4 before that door freezes, and say in this RFC that an accepted decision changes. An installation is one source, one numbering, one chain, one header and one backlog. A group is a declaration: collections, a root, readers, eager or lazy. One operation may write several groups and has one verdict. Readership and holding are of one partition. The port's one source owns every synced collection, and the reply's one batch writes every collection it moves, the header and the retirements.

## 2. A partition held whole does not fit the port that would hold it

§2.4 holds a partition whole. The slice this server is for does not fit one install. LLP 3000.043 §12 staged 100,000 messages in 51 batches, none over 512 KiB. LLP 1203.000 §5.1 says a reply the store refuses as too large is refused on every retry, so the device does not sync again. LLP 1203.001 §8 says the first holding has no room to grow, and that a fill in pages is a revision of the promises: P3 and P11 become one publishing commit, and the server answers one position across several requests. LLP 3000.043 §7 is that protocol on the device. Question 1 there, decided, says the collection engine still applies spans in place, and that it must gain a version filled apart and published by one flip. The same reading says a read is several store calls and the store has no view pinned across them, while the installer is a concurrent writer. LLP 1203.000 P6 requires those calls to see one image.

§12 item 1 adds coverage words to the open that exists now. §12 item 6 parks the client's batch size on the page revision. Neither asks for the unpublished version, the publishing commit, or the pin. Coverage words do not create them. Step 1 should be blocked on those three port operations, and the full driver's promises should say a page is not a view.

## 3. One decision is the size of a partition, on the only writer

§2.8 puts the rule's row changes in one transaction, at 90%. §14 then calls a decision about twenty statements. LLP 1203.001 D1 says removing an owner removes the rows that belong to it in that same decision, so no interleaving leaves a child behind. A conversation with the slice's 100,000 messages is one transaction on the one writer of §2.9, and the reply does not fit the client budget, so LLP 3000.043 §7 puts every other device's copy of that partition behind and replaces it. LLP 1203.001 §8 and §10 already leave the bound open: at the bound, belonging refuses, or removal takes several events. This RFC's transaction rule selects the unbounded reading and does not say so.

The visibility rule can be one small decision. The decision removes the root and detaches the partition, so at that one position no viewer can read it. Reclamation is later bounded service writes. A viewer's cut does not depend on those writes.

## 4. The reason for declared buckets does not hold for the bucket in the example

§2.4 and §13 item 5 prefer a declared bucket because the device can place a new row with no word from the server, which a prediction needs, and they give a calendar month as the bucket. LLP 1203.001 D5 fills `made at` and `changed at` on the server after the rule returns, leaves a pending row's times unset, and does not give the rule the time. A month taken from those stamps is not a function of the operation. The device and the server then file the row under different partitions. LLP 3000.043 §4 retires by the union of the predicted partitions and the executed ones, so the write survives, and the view is wrong until the reply. For a feed, that is every new row.

The same hole is on the other side of the fork. A split the device has already stored is as computable as a bucket. What a prediction cannot use is a boundary that comes into existence inside the decision, and a server stamp.

Partition identity for a new row should be a pure function of the operation's bytes and of boundaries already in the device's store. An edit that would move a row is one decision writing both partitions, or it is refused.

## 5. "One function" is false for a shipped rule

LLP 1205 §1 takes one evaluator, predicting on the device and deciding on the server, as one of the five things that stay the same at every tier. §6.2 then changes the rule between releases with no generation, so the device predicts with the function it was built with. LLP 1203.001 D3's search calls a client wrong when the server accepts an operation the device refused at save, or refuses it for another reason. That search is true for one function on two sets of rows. It is false for two releases, and §8 does not give the oracle both identities.

§7.3 recommends Rust compiled into the app and to WebAssembly for the server, and says the absence of floating point (LLP 1202 §7, question 3) makes the two compilations agree. That question is whether a row may hold a binary64. It says nothing about two targets. Step 7 stops the work if one source gives two answers, which is a test after the choice, and the choice is the thing that creates two answers.

Run one WebAssembly image of the rule on both ends. A prediction replays the image the device has. The oracle takes both image identities. An intrinsic refusal belongs to the device's image.

## §13

1. A new data plane, with Snapback 4's perimeter carried where a piece actually separates and rewritten where it does not. 70.
2. Contract is the only schema authority, and Quarry stays on Snapback 4. 82.
3. An app moves by rewrite and by export into a new store. 74.
4. Leave out union audiences, a horizon inside a partition, and Following. Keep LLP 3000.043 §4's upload rule reserved in the wire: an upload is decided at once and its bytes arrive apart, so a later asset design does not put an unbounded wait back into the order. 70.
5. A device holds a partition whole or not at all. Partition identity is any pure function of the operation and of boundaries the device already holds, declared bucket or published split. It is never a server stamp. 58.
6. A viewer reads a row exactly when the viewer may read that partition. 80.
7. A list across partitions is an eager group the device holds whole, with no per-reader fan-out, provided one action may write the root's group and the child's, as in issue 1. A wide public feed stays out. 66.
8. One WebAssembly image of a Rust rule, on the device and on the server. Generic rules until that image exists. TypeScript when Exact3's engine runs one function on both ends. 58.
9. The new incarnation that reports a changed outcome is the failure path, and it is built and tested first. The archive-before-reply is the default before any store a person can restore, because LLP 3000.043 §4 requires a restore to keep every decision a device was told. 64.
10. A reply states the store's position, and the disclosure property names that one number. A per-account visible count would be a second position, and the tier 2b suite compares the position LLP 1203.000 §5.4 and §5.9 define, which counts every event. 76.
