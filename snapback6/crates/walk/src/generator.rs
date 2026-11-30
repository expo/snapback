use crate::events::{Event, Event::*, WIDTH};

const EXCHANGE: [Event; 3] = [Send, Request(0), Response(0)];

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
        let choice = random.next() % 21;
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
            _ => vec![Event::from_pair(random.next() % WIDTH, arg).unwrap()],
        };
        out.append(&mut run);
    }
    out.truncate(depth);
    out
}
