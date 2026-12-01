# Panel brief for LLP 5000 (2026-11-30)

Given to each of four seats (Astra, Fable, Grok, Muse) as the whole prompt, in a directory holding `docs/`: LLP 5000 at 49921f58e5 and nine background documents (LLP 3000, 3000.043, 3000.043.000 and 4000 from this repository; LLP 1203, 1203.000 and 1203.001 from `expo/exact3`; LLP 1202 and 1205 from `expo/exact-llp`), each with the owner's name and local paths removed.

---

You are one reviewer on a panel. Do not spawn agents, clone anything, run remote commands, or edit files. Read only. Other reviewers are reading the same text; you will not see their answers.

The document under review is docs/5000-snapback6.rfc.md in this directory: a root RFC for "Snapback 6", the server and product behind a local-first sync wire. Read it whole first.

Background, in docs/, to consult as you need it (you need not read each whole):
- 3000.043-a-client-core-designed-for-bounded-batches.rfc.md: the device core and the cut the RFC builds on (its section 4 and section 7 are decided).
- 3000.043.000-the-snapback-4-server-against-the-ordered-form.research.md: the existing Snapback 4 server read against that wire.
- 1203-…rfc.md, 1203.000-…spec.md, 1203.001-…rfc.md: the public contract of the framework that owns the device side (the store, the window, the port, the smallest server's wire as a function, and what an author writes). The RFC must fit these like a puzzle piece.
- 1202-…rfc.md: one value (a row as numbered tagged fields) across three languages, the store and the wire.
- 1205-…plan.md: the plan across the two repositories.
- 3000-snapback4.explainer.md: what Snapback 4 is (very long; search it, do not read it whole).
- 4000-snapback5.rfc.md: Snapback 5, shelved; its section 1 is its evidence and section 13 why it was shelved.

Already decided, and not yours to re-argue: the framework owns the device's store, window and port and a public server contract with a conformance suite, and Snapback 6 is the first full driver in its own repository; an installation's submissions are numbered, chained and decided in order, and attached partitions share one header; a row is numbered tagged fields with permanent numbers; the device engine names nothing of a backend's protocol.

The owner judges every part by four properties: fast; ergonomic for developers in Contract, Rust and TypeScript; suited to verification; and clean to reason about and verify across the device, its store and the server.

Report only fundamental issues with the RFC: wrong problem, wrong approach, a load-bearing assumption that does not hold, a materially simpler design, a constraint that breaks it, or something the full server needs from the public contract or the port that section 12 misses. At most five, most serious first. For each: the issue, why it is fundamental, and what you would do instead.

Then, for each of the ten numbered decisions in the RFC's section 13 (items 1 to 10), one line: the option you would choose and your confidence as a number from 0 to 100. Where you would choose something the RFC does not list, say what in one sentence.

Do not report nitpicks, naming, spelling of syntax, edge cases, or details that implementation will surface. If you have no fundamental concerns, say so; that is a useful answer. Where you make a claim about what a background document says, name the document and section so it can be checked.

Write your whole answer as your final message, in Markdown.
