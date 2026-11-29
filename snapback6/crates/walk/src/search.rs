use crate::{
    client::Faults as ClientFaults,
    events::{Event, WIDTH},
    host::Kind,
    stub::Faults as ServerFaults,
    trace::{Totals, clean, decode, encode, replay},
    world::Faults,
};
use Event::*;

const DEFAULT_DEPTH: usize = 66;
const MUTATION_BUDGET: u64 = 240;

struct Random(u64);

impl Random {
    fn next(&mut self) -> u8 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1);
        (self.0 >> 32) as u8
    }
}

fn generated(seed: u64, depth: usize) -> Vec<Event> {
    let mut random = Random(seed);
    let mut out = Vec::new();
    while out.len() < depth {
        let choice = random.next() % 17;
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
            _ => vec![Event::from_pair(random.next() % WIDTH, arg).unwrap()],
        };
        out.append(&mut run);
    }
    out.truncate(depth);
    out
}

#[test]
fn replay_event_list() {
    let history = [
        Other(0),
        Send,
        Request(2),
        Request(0),
        Response(3),
        Kill,
        Reopen,
        Response(4),
    ];
    let trace = encode(&history);
    assert_eq!(decode(&trace), history);
    clean(0, &decode(&trace), Kind::Memory, &mut Totals::default());
}

#[test]
fn exhaustive_prefixes() {
    let mut alphabet = Vec::new();
    for op in 0..WIDTH {
        let args: &[u8] = match op {
            8 => &[0, 1, 2, 3, 4, 5, 8, 16, 24, 32, 40],
            9 => &[0, 1, 2, 3, 4, 5, 6],
            10 => &[0, 1, 2],
            14 => &[0, 7],
            15 => &[0, 5, 10, 1, 2, 3, 4, 15, 20, 25, 30, 35],
            _ => &[1],
        };
        for &arg in args {
            alphabet.push(Event::from_pair(op, arg).unwrap());
        }
    }
    let mut totals = Totals::default();
    clean(0, &[], Kind::Memory, &mut totals);
    for &first in &alphabet {
        clean(0, &[first], Kind::Memory, &mut totals);
        for &second in &alphabet {
            clean(0, &[first, second], Kind::Memory, &mut totals);
            for &third in &alphabet {
                clean(0, &[first, second, third], Kind::Memory, &mut totals);
            }
        }
    }
    println!("depth 3, {} letters: {totals}", alphabet.len());
}

#[test]
fn seeded_walks() {
    for (kind, seeds, depth) in [
        (Kind::Memory, 64, DEFAULT_DEPTH),
        (Kind::Child, 12, 40),
        (Kind::Native, 8, 40),
    ] {
        let mut totals = Totals::default();
        for seed in 0..seeds {
            clean(seed, &generated(seed, depth), kind, &mut totals);
        }
        println!("{} seeds 0..{seeds}, depth {depth}: {totals}", kind.name());
    }
}

#[test]
fn seeded_prefixes_drain() {
    let mut totals = Totals::default();
    for seed in 0..64 {
        let history = generated(seed, DEFAULT_DEPTH);
        for end in 0..history.len() {
            clean(seed, &history[..end], Kind::Memory, &mut totals);
        }
    }
    println!("every shorter prefix of memory seeds 0..64: {totals}");
}

#[test]
fn native_store_call_boundaries() {
    let mut all = Totals::default();
    for site in 0..5 {
        for phase in 3..8 {
            let seed = 5 * phase + site;
            let mut history = vec![
                Other(0),
                Send,
                Request(0),
                Response(0),
                Append(1),
                Send,
                Request(0),
                Response(0),
                Type(2),
            ];
            if site == 1 {
                history.push(Kill);
            }
            history.push(Arm(seed));
            history.push(match site {
                0 => Save(3),
                1 => Reopen,
                _ => Read,
            });
            history.extend([Reopen, Certify]);
            let before = all.cuts;
            clean(u64::from(seed), &history, Kind::Native, &mut all);
            assert_eq!(
                all.cuts - before,
                1,
                "store site {site} phase {phase} did not cut"
            );
        }
    }
    println!("native store-call matrix: {all}");
}

#[test]
fn relaxed_acceptance_can_revert() {
    let history = [
        Other(0),
        Send,
        Request(0),
        Response(0),
        Append(1),
        Send,
        Request(0),
        Response(0),
        Power(0),
        Reopen,
    ];
    let mut totals = Totals::default();
    clean(0, &history, Kind::Native, &mut totals);
    assert_eq!(totals.reaccepted, 1);
    assert!(totals.images > 1);
    println!("acceptance reversal: {totals}");
}

const CLIENT_MUTATIONS: &[ClientFaults] = &[
    ClientFaults::NeverSend,
    ClientFaults::LaterOnly,
    ClientFaults::RetireWithoutCheckingChain,
    ClientFaults::StoreWrongChain,
    ClientFaults::AckFromRelaxedHeader,
    ClientFaults::SortByWriteId,
    ClientFaults::SkipAppendReplay,
    ClientFaults::SavedBeforeReturn,
    ClientFaults::TellBeforeCertification,
    ClientFaults::SplitSave,
];
const SERVER_MUTATIONS: &[ServerFaults] = &[
    ServerFaults::DecideGap,
    ServerFaults::ExecuteTwice,
    ServerFaults::SkipOutcomeCollection,
    ServerFaults::ForgetCollectedVerdict,
    ServerFaults::ReadFrontierBeforeDeciding,
    ServerFaults::SkipRetainedChain,
];

#[test]
fn rejects_mutations() {
    let mut missing = Vec::new();
    let mutations = CLIENT_MUTATIONS
        .iter()
        .map(|&client| Faults {
            client,
            ..Faults::default()
        })
        .chain(SERVER_MUTATIONS.iter().map(|&server| Faults {
            server,
            ..Faults::default()
        }));
    for faults in mutations {
        let mut totals = Totals::default();
        let mut caught = None;
        for seed in 0..MUTATION_BUDGET {
            let history = generated(seed, DEFAULT_DEPTH);
            if let Err(finding) = replay(seed, &history, Kind::Memory, faults, &mut totals) {
                clean(seed, &history, Kind::Memory, &mut Totals::default());
                caught = Some(finding);
                break;
            }
        }
        if let Some(finding) = caught {
            println!("{faults:?} | {finding}");
        } else {
            println!("{faults:?} | NOT CAUGHT ({totals})");
            missing.push(faults);
        }
    }
    assert!(missing.is_empty(), "mutations escaped: {missing:?}");
}

#[test]
#[ignore = "supply a recorded trace on stdin"]
fn replay_from_stdin() {
    if !std::env::args().any(|arg| arg == "--skip=stdin_replay") {
        return;
    }
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).unwrap();
    let mut fields = line.split_whitespace();
    let kind = match fields.next().unwrap() {
        "memory" => Kind::Memory,
        "sqlite" => Kind::Child,
        "native" => Kind::Native,
        other => panic!("unknown backend {other}"),
    };
    let mut num = || fields.next().unwrap().parse::<usize>().unwrap();
    let seed = num() as u64;
    let client = num();
    let server = num();
    let faults = Faults {
        client: if client == 0 {
            ClientFaults::None
        } else {
            CLIENT_MUTATIONS[client - 1]
        },
        server: if server == 0 {
            ServerFaults::None
        } else {
            SERVER_MUTATIONS[server - 1]
        },
    };
    let history = decode(fields.next().unwrap());
    let mut totals = Totals::default();
    if let Err(finding) = replay(seed, &history, kind, faults, &mut totals) {
        panic!("{kind:?} {faults:?}: {finding}");
    }
    println!("{totals}");
}

#[test]
#[ignore = "long deterministic soak"]
fn soak() {
    let mut totals = Totals::default();
    for seed in 1000..1512 {
        println!("soak seed {seed}");
        clean(seed, &generated(seed, 150), Kind::Memory, &mut totals);
    }
    println!("memory: {totals}");
    let mut totals = Totals::default();
    for seed in 2000..2024 {
        println!("native soak seed {seed}");
        clean(seed, &generated(seed, 80), Kind::Native, &mut totals);
    }
    println!("native: {totals}");
    let mut totals = Totals::default();
    for seed in 3000..3024 {
        println!("sqlite soak seed {seed}");
        clean(seed, &generated(seed, 80), Kind::Child, &mut totals);
    }
    println!("{totals}");
}
