"""Feed matched workloads to the existing v1 EQ1 statement-trace test.

That test prints statements on a deliberately different reply, then checks
that its normalization yields the actual v1 reply. These stimuli put the
difference in the served cut, or use the existing extra-image, extra-outcome
and unchanged-write controls. This fixture never opens the SQLite database.
"""

import argparse
import hashlib
import json


INCARNATION = (5).to_bytes(8, "big")
INSTALLATION = bytes([1]) * 16
PEER = INCARNATION + INSTALLATION


def number(value):
    return value.to_bytes(8, "big")


def count(value):
    return value.to_bytes(2, "big")


def field(value):
    return count(len(value)) + value


def sha(*fields):
    return hashlib.sha256(b"".join(fields)).digest()


ORIGIN = sha(b"road1/chain", INSTALLATION, INCARNATION)


def operation(tag, key, text=None):
    return bytes([tag]) + field(key) + (b"" if text is None else field(text))


def submissions(operations):
    previous = ORIGIN
    result = []
    for index, op in enumerate(operations, 1):
        encoded = number(index)
        write_id = sha(b"road1/write", INSTALLATION, encoded)[:16]
        digest = sha(b"road1/submission", write_id, op)
        previous = sha(previous, digest)
        result.append((encoded + write_id + digest + previous + field(op), previous))
    return result


def request(base=0, entries=(), ack=0):
    return (
        b"\x01"
        + PEER
        + number(base)
        + number(ack)
        + count(len(entries))
        + b"".join(encoded for encoded, _ in entries)
    )


def response(base, cut, entries, images=(), verdicts=()):
    frontier = len(entries)
    chain = entries[-1][1] if entries else ORIGIN
    return (
        b"\x02\x00"
        + PEER
        + number(base)
        + number(cut)
        + number(frontier)
        + chain
        + count(len(images))
        + b"".join(field(key) + b"\x01" + field(title) + field(body) for key, title, body in images)
        + count(len(verdicts))
        + b"".join(number(n) + bytes([verdict]) for n, verdict in verdicts)
    )


def exchange(packet, reply):
    return {"door": "request", "turn": "Complete", "bytes": packet.hex(),
            "answer": {"bytes": reply.hex()}}


def other(op):
    return {"door": "other", "bytes": op.hex(), "answer": "done"}


def history(choice, calls):
    register = {"door": "register", "incarnation": INCARNATION.hex(),
                "installation": INSTALLATION.hex()}
    return {"test": "sql2_v1_statement_samples", "doors_only": True,
            "label": {"wire_choice": choice}, "events": [register, *calls]}


def cases(batch, body_size):
    add = operation(0, b"n", b"one")
    one = [(b"n", b"one", b"")]
    entries = submissions([add])
    single = exchange(request(entries=entries), response(0, 2, entries, one, [(1, 2)]))
    yield history("SparseCuts", [exchange(request(), response(0, 1, ())), single, single])

    rows = [(f"n{n:03}".encode(), b"one", b"") for n in range(64 if batch else 10)]
    adds = [operation(0, key, title) for key, title, _ in rows]
    if batch:
        entries = submissions(adds)
        yield history("IrregularCuts", [
            exchange(request(entries=entries), response(0, 65, entries, rows,
                                                         [(n, 2) for n in range(1, 65)]))
        ])
    else:
        yield history("IrregularCuts", [
            *(other(op) for op in adds),
            exchange(request(), response(0, 11, (), rows)),
        ])

    yield history("ExtraImages", [other(add), exchange(request(1), response(1, 1, (), one))])

    remove = submissions([operation(2, b"n")])
    yield history("ExtraOutcome", [
        exchange(request(entries=remove), response(0, 1, remove, verdicts=[(1, 1)])),
        exchange(request(1, ack=1), response(1, 1, remove, verdicts=[(1, 1)])),
    ])

    title, body = b"t" * 64, b"b" * body_size
    replace = submissions([operation(1, b"n", title)])
    yield history("SkipUnchangedWrite", [
        other(operation(0, b"n", title)),
        other(operation(3, b"n", body)),
        exchange(request(entries=replace), response(0, 3, replace, [(b"n", title, body)], [(1, 1)])),
    ])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--batch", action="store_true", help="measure 64 adds instead of ten-row refresh")
    parser.add_argument("--body", type=int, choices=(32, 256), default=32)
    args = parser.parse_args()
    for case in cases(args.batch, args.body):
        print(json.dumps(case))


if __name__ == "__main__":
    main()
