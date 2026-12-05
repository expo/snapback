# SQL2 — readings of the version 2 page

No reply difference has required a choice between readings. The limit
domain has one open edge outside the suite's input type.

## §5.1 and §5.2 — greatest configurable limit

> A limit is at least 1, is the server's and does not change in an
> incarnation: the search of §3.7 runs the same rules at 2, 4, 2 and 2,
> and a count is in range by the limits of the server that reads it.

> A count or a byte length is 16 bits.

One reading allows arbitrary positive configuration values, with the
count field limiting individual packets. That leaves a case for the
page to decide. For example, with KEPT above 65,535, §5.5 could owe
65,536 verdicts in one response. The other reading limits
configuration to values representable in the count field.

The reference-facing suite takes the second reading through
`compare::wire::Limits`, whose four fields are `u16`. The SQLite
adapter accepts the same domain, then stores and reads each limit.
There is no suite input above that domain with which to make a
reference comparison. [WIRE.md](snapback6/wire2/WIRE.md#51-limits)
