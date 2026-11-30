use crate::events::{Event, Event::*, WIDTH};
use notes_reference::stimulus::REPLY_VARIANTS;

pub(super) const EXCHANGE: [Event; 3] = [Send, Request(0), Response(0)];

fn family(seed: u64) -> Vec<Event> {
    let cycle = (seed / 8 % 16) as u8;
    let id = 8 * cycle + 1;
    let mut run = vec![Other(0)];
    run.extend(EXCHANGE);
    match seed % 8 {
        0 => {
            // Settle the same operation and then submit a different operation under its ID.
            let target = if cycle.is_multiple_of(2) { 0 } else { 7 };
            let id = id & !7 | target;
            run.push(Append(id));
            run.extend(EXCHANGE);
            run.extend([Replay(if cycle % 4 < 2 { 7 } else { 9 }), Request(5)]);
            run.push(Append(id));
            run.extend(EXCHANGE);
            run.push(Replace(id));
            run.extend(EXCHANGE);
        }
        1 => {
            run.extend([
                Type(1),
                Arm(10),
                Save(id),
                Send,
                Reopen,
                Read,
                Certify,
                Retry,
            ]);
            // Lose a default admission before it reaches the store, then reuse its number.
            run.extend([Arm(5), Add(129), Reopen, Certify, Add(129)]);
        }
        2 => {
            // A refusal installs a changed base while the second intent stays pending.
            run.extend([
                Replace(0),
                Append(id),
                Send,
                Request(1),
                Replay(8),
                Request(61),
                Response(0),
                Power(cycle * 7),
                Reopen,
                Certify,
            ]);
        }
        3 => {
            run.extend([
                Add(137),
                Send,
                Replay(4),
                Request(5),
                Replay(5),
                Request(5),
                Request(0),
                Response(14),
                Response(0),
                Response(22),
                Response(0),
                Response(0),
                Certify,
                Replay(6),
                Request(5),
                Replay(1),
                Request(5),
                Replay(2),
                Request(5),
                Response(0),
            ]);
        }
        4 => {
            run.push(Other(5));
            run.extend(EXCHANGE);
            run.push(Other(17));
            run.extend(EXCHANGE);
            run.push(Add(137));
            run.extend(EXCHANGE);
            run.extend([
                Replace(6),
                Append(14),
                Append(19),
                Append(17),
                Replace(5),
                Remove(22),
                Remove(29),
            ]);
            run.extend(EXCHANGE);
        }
        5 => {
            run.extend([
                Append(id),
                Send,
                Request(0),
                Arm(10),
                Response(0),
                Send,
                Type(1),
                Save(2),
                Reopen,
                Certify,
                Retry,
            ]);
            run.extend(EXCHANGE);
        }
        6 => {
            run.extend([
                Append(24),
                Append(id & 23),
                Kill,
                Reopen,
                Certify,
                Send,
                Replay(0),
                Request(5),
                Request(48),
                RestartServer,
                Send,
                Request(56),
                Response(0),
                Response(0),
            ]);
            run.extend(EXCHANGE);
        }
        _ => {
            run.push(Append(id));
            run.extend(EXCHANGE);
            run.extend([Kill, ReopenDurable, Send, Request(0), Response(0), Certify]);
            run.push(Append(id.wrapping_add(8)));
            run.extend(EXCHANGE);
            run.push(Certify);
            run.extend(EXCHANGE);
            run.extend([
                Replay(1),
                Request(5),
                Response(0),
                Replay(3),
                Request(5),
                Response(0),
            ]);
        }
    }
    run
}

pub(super) fn full_log(seed: u8) -> Vec<Event> {
    (0..65)
        .map(|number| {
            // Odd multiplication walks distinct IDs even when a seed wraps the byte.
            let id = seed.wrapping_add(number * 3) & 127;
            Add(id)
        })
        .collect()
}

struct Random(u64);

impl Random {
    fn next(&mut self) -> u8 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1);
        (self.0 >> 32) as u8
    }
}

pub(super) fn generated(seed: u64, depth: usize) -> Vec<Event> {
    let mut random = Random(seed);
    let mut out = family(seed);
    while out.len() < depth {
        let choice = random.next() % 24;
        let arg = random.next();
        let mut run = match choice {
            0 => vec![Other(arg % 8), Send, Request(0)],
            1 => vec![Send, Request(2), Request(0), Response(0)],
            2 => vec![Send, Request(0), Response(arg % 7)],
            3 => vec![Other(0), Send, Request(0), Append(arg), Response(0)],
            4 => vec![Type(arg), Save(random.next() & !7 | (arg & 7))],
            5 => vec![Certify, Other(0), Append(arg), Append(arg.wrapping_sub(1))],
            6 => vec![Replay(arg % 3), Request(5)],
            7 => vec![Send, Replay(0), Request(5), Response(0)],
            8 => vec![Send, Request(0), Response(6), Response(0)],
            9 => vec![Kill, Arm(arg % 2 * 5 + 1), Reopen, Reopen, Certify],
            10 => vec![
                Arm([0, 5, 10, 15, 20, 25, 30, 35][usize::from(arg % 8)]),
                Type(1),
                Save(arg & !7),
                Reopen,
                Certify,
            ],
            11 => vec![
                Type(1),
                Arm([5, 10, 25][usize::from(arg % 3)]),
                Save(arg & !7),
                Reopen,
                Certify,
            ],
            12 => vec![
                Send,
                Request(0),
                Response(0),
                Power(arg % 2 * 7),
                Reopen,
                Certify,
            ],
            13 => vec![
                Send,
                Request(0),
                Response(0),
                Type(arg),
                Send,
                Request(0),
                Replay(1 + arg % 2),
                Request(5),
                Response(0),
            ],
            14 => vec![
                Send,
                Request((1 + arg % 5) * 8),
                Other(random.next() % 8),
                Send,
                Request(0),
                Response(0),
            ],
            15 => vec![
                Send,
                Request(3),
                Other(arg % 8),
                Send,
                Request(0),
                Request(4),
                Response(3),
                Response(0),
                Response(4),
            ],
            16 => vec![Send, Replay(4 + arg % 3), Request(5), Response(0)],
            17 => vec![
                Add(arg),
                Replace(6 | ((arg.wrapping_add(8)) & 120)),
                Append(134),
                Remove(22),
            ],
            18 => vec![
                Send,
                Request(48),
                RestartServer,
                Send,
                Request(56),
                Response(0),
            ],
            19 => vec![
                Send,
                Request(0),
                Response(14 + (arg % 2) * 8),
                Response(0),
                Response(0),
            ],
            // Packets and inputs the subjects did not build, inside ordinary walks.
            21 => vec![
                Send,
                Request(0),
                ResponseVariant(arg % REPLY_VARIANTS),
                Response(0),
            ],
            // The two reason-order inputs take one value in sixteen; the others keep theirs.
            22 if arg >= 240 => vec![Boundary(16 + arg % 2)],
            22 => vec![Boundary(arg % 16)],
            23 => vec![Second(arg % 6)],
            _ => vec![Event::from_pair(random.next() % WIDTH, arg).unwrap()],
        };
        out.append(&mut run);
    }
    out.truncate(depth);
    out
}

pub(super) fn boundary_inputs() -> Vec<Vec<Event>> {
    use notes_reference::stimulus::{ENVELOPES, REQUEST_VARIANTS};

    let mut inputs = Vec::new();
    for variant in 0..REQUEST_VARIANTS {
        // Repeat a previously decided run against recorded proofs.
        inputs.push(vec![
            Other(0),
            Add(1),
            Add(2),
            Send,
            Request(0),
            RequestVariant(variant),
        ]);
    }
    // The ack exceeds the peer frontier and its base, and a fresh operation can
    // change with a correct proof or carry an invalid payload with a correct proof.
    for variant in [4, 12, 13, 14] {
        inputs.push(vec![Add(1), Add(2), Send, RequestVariant(variant)]);
    }
    for variant in 0..REPLY_VARIANTS {
        let mut history = vec![Other(0)];
        history.extend(EXCHANGE);
        history.extend([Add(1), Add(2), Send, Request(0), ResponseVariant(variant)]);
        inputs.push(history);
    }
    for variant in 0..ENVELOPES {
        inputs.push(vec![Envelope(variant)]);
    }
    inputs.extend(application_inputs());
    inputs
}

fn application_inputs() -> Vec<Vec<Event>> {
    let mut inputs = vec![
        vec![
            Other(0),
            Boundary(0),
            Save(1),
            Boundary(1),
            Save(1),
            Boundary(2),
        ],
        vec![
            Boundary(3),
            Boundary(4),
            Boundary(5),
            Send,
            Request(0),
            Response(0),
        ],
        vec![Boundary(6), Boundary(7), Boundary(8), Boundary(9)],
        vec![
            Boundary(10),
            Boundary(11),
            Boundary(12),
            Boundary(13),
            Boundary(14),
            Boundary(15),
        ],
        vec![Boundary(16), Boundary(17), Send, Request(0), Response(0)],
        vec![Other(0), Add(1), Send, Request(0), Response(1), Retry],
        vec![Other(0), Kill, Arm(4), Reopen],
        vec![Other(0), Kill, Arm(84), Reopen],
        vec![Other(0), Kill, Arm(2), Reopen],
        vec![Other(0), Kill, Arm(82), Reopen],
        vec![
            Other(0),
            Replace(9),
            Replace(25),
            Send,
            Request(0),
            Response(0),
            Certify,
        ],
        vec![Arm(7), Add(1)],
        vec![Arm(12), Add(1)],
        // Two write IDs replace one note with the same title; the second changes nothing.
        vec![
            Other(0),
            Replace(9),
            Send,
            Request(0),
            Response(0),
            Replace(137),
            Send,
            Request(0),
            Response(0),
        ],
    ];
    let mut multiple = vec![Other(0), Other(76), Add(1), Append(2)];
    multiple.extend(EXCHANGE);
    multiple.extend([
        Other(3),
        Other(0),
        RestartServer,
        Second(0),
        Second(1),
        Second(2),
        Second(3),
        Second(4),
        Second(2),
        Second(5),
    ]);
    inputs.push(multiple);
    // The same two clients in other orders, one across a reopen of the first.
    let orders: [&[Event]; 3] = [
        &[
            Second(0),
            Second(4),
            Second(3),
            Second(2),
            Second(5),
            Other(3),
            Second(2),
        ],
        &[
            Second(0),
            Second(1),
            Second(2),
            Second(4),
            Second(2),
            Second(3),
            Second(2),
            Second(5),
        ],
        &[
            Kill,
            Reopen,
            Certify,
            Second(0),
            Second(3),
            Second(2),
            Second(4),
            Second(2),
            Second(5),
        ],
    ];
    for order in orders {
        let mut multiple = vec![Other(0), Other(76), Add(1), Append(2)];
        multiple.extend(EXCHANGE);
        multiple.extend(order);
        multiple.extend(EXCHANGE);
        inputs.push(multiple);
    }

    // A full log: a retry of a pending id, Save with and without a draft, in
    // several orders and fills, one across a reopen.
    let tails: [&[Event]; 4] = [
        &[Retry, Save(1), Type(1), Save(1)],
        &[Type(1), Save(1), Retry, Save(1)],
        &[Kill, Reopen, Certify, Retry, Save(1), Type(1), Save(1)],
        &[Save(1), Retry, Type(1), Retry, Save(1)],
    ];
    for (seed, tail) in [0, 5, 9, 17].into_iter().zip(tails) {
        let mut full = vec![Other(0), Add(127)];
        full.extend(EXCHANGE);
        full.extend(full_log(seed)[..64].iter().copied());
        full.extend(tail);
        full.extend([Send, Request(0), Response(0)]);
        inputs.push(full);
    }

    // A kept refusal holds its operation after reopening and takes one slot.
    let mut retained = vec![
        Other(0),
        Replace(16),
        Send,
        Request(0),
        Response(0),
        Kill,
        Reopen,
        Certify,
        Replace(16),
    ];
    retained.extend((32..95).map(Add));
    retained.extend([Add(95), Dismiss(0), Add(95), Send, Request(0), Response(0)]);
    inputs.push(retained);

    // A window of exactly its limit, then one over it.
    let mut window = vec![Other(0)];
    window.extend(EXCHANGE);
    window.extend((0..255).map(NamedOther));
    window.extend(EXCHANGE);
    inputs.push(window);

    let mut window = vec![Other(0)];
    window.extend(EXCHANGE);
    for start in (0..=192).step_by(64) {
        window.extend((start..=start + 63).map(NamedOther));
        window.extend(EXCHANGE);
    }
    inputs.push(window);
    inputs
}
