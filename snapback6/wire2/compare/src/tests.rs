use super::*;
use check::{Held, Stopped, Wire, hold, three};
use history::MOST_STATES;
use notes_reference_server_g as g;
use notes_reference_server_s as s;

#[test]
fn generator_is_deterministic() {
    let a = run_history(three, 11, Limits::SEARCH, 60);
    let b = run_history(three, 11, Limits::SEARCH, 60);
    assert_eq!(a.calls, b.calls);
}

#[test]
fn generator_sends_every_kind_of_call() {
    let mut kinds = [0usize; 7];
    let mut refusals = std::collections::BTreeSet::new();
    let mut response_kinds = std::collections::BTreeSet::new();
    let mut other_exhausted = 0;
    for seed in 0..60 {
        let h = run_history(three, seed, Limits::SEARCH, 150);
        let mut held = Held::<m::Server>::start("ref-m", h.incarnation, Limits::SEARCH, h.start);
        for c in &h.calls {
            kinds[match c {
                Call::Register(_) => 0,
                Call::Request(_) => 1,
                Call::Other(_) => 2,
                Call::Restart => 3,
                Call::Start { .. } => 4,
                Call::StopRequest(..) => 5,
                Call::StopOther(..) => 6,
            }] += 1;
            let r = held.call(c).expect("ref-m conforms");
            match (c, r.first()) {
                (Call::Request(_), Some(3)) => {
                    refusals.insert(r[1]);
                }
                (Call::Request(_), Some(2)) => {
                    response_kinds.insert(r[1]);
                }
                (Call::Other(_), _) if r == [2, 5] => other_exhausted += 1,
                _ => {}
            }
        }
    }
    assert!(kinds.iter().all(|&k| k > 0), "{kinds:?}");
    // every reason a request can be refused with, exhausted too, and every response kind
    assert!([1, 2, 3, 4, 5].iter().all(|r| refusals.contains(r)), "{refusals:?}");
    assert_eq!(response_kinds.len(), 5, "{response_kinds:?}");
    assert!(other_exhausted > 0);
}

/// The three servers, the same calls, at the page's three limits values.
#[test]
fn three_servers_small_count() {
    for limits in Limits::PAGE {
        let c = count(three, 1, 150, limits, 150, 1);
        println!("{}", report(three, &c));
        assert_eq!(c.histories, 150);
        assert_eq!(c.differing, 0, "{}", report(three, &c));
    }
}

/// A group label cut inside a multi-byte character once stopped a measure run (round 2,
/// `append-too-long-removed`: "end byte index 60 ... inside '…' (bytes 58..61)").
#[test]
fn cut_keeps_characters_whole() {
    let s = format!("{}…{}", "x".repeat(58), "y".repeat(10));
    assert_eq!(cut(s.clone(), 60), format!("{}…y…", "x".repeat(58)));
    assert_eq!(cut("short".into(), 60), "short");
}

fn show(id: [u8; 16], incarnation: u64, frontier: u64, chain: [u8; 32]) -> Vec<u8> {
    wire::Request { incarnation, installation: id, base: 0, acknowledged: 0, first: frontier + 1, chain, ops: Vec::new() }
        .encode()
}

/// A stopped request: ref-s makes it, ref-g does not, ref-m makes it for an odd number. The
/// check takes each, and the call after it tells the two states apart.
#[test]
fn stopped_call_each_choice_is_taken() {
    let id = [7; 16];
    let inc = 5;
    let c0 = wire::chain0(&id, inc);
    let op = wire::op(wire::ADD, b"k", Some(b"t"));
    let c1 = wire::chain_next(&c0, &op);
    let run = wire::Request { incarnation: inc, installation: id, base: 0, acknowledged: 0, first: 1, chain: c1, ops: vec![op] }
        .encode();
    for (choice, made_m) in [(1, true), (2, false)] {
        let calls = [Call::Register(id), Call::StopRequest(run.clone(), choice)];
        let mut servers = three(inc, Limits::SEARCH, 0);
        for c in &calls {
            for s in servers.iter_mut() {
                s.call(c).unwrap();
            }
        }
        assert!(servers.iter().all(|s| s.held() == 2));
        // The installation from base 0, with the chain each state ends at: one of the two is a
        // mismatch or a gap in one state and a response in the other.
        for (k, s) in servers.iter_mut().enumerate() {
            let made = [made_m, true, false][k];
            let probe = if made { show(id, inc, 1, c1) } else { show(id, inc, 0, c0) };
            let r = s.call(&Call::Request(probe)).unwrap_or_else(|_| panic!("{} conforms", s.name()));
            assert_eq!(r[1], 0, "{}: changes", s.name());
            assert_eq!(s.held(), 1, "{}: told apart", s.name());
        }
    }
}

/// A server that makes a stopped call and one change more: its reply equals neither state's.
struct MoreThanWhole(m::Server);

impl Wire for MoreThanWhole {
    fn start(incarnation: u64, limits: Limits, position: u64) -> Self {
        MoreThanWhole(m::Server::start(incarnation, m_limits(limits), position))
    }
    fn register(&mut self, installation: [u8; 16]) {
        self.0.register(installation)
    }
    fn request(&mut self, bytes: &[u8]) -> Vec<u8> {
        self.0.request(bytes)
    }
    fn other(&mut self, operation: &[u8]) -> Vec<u8> {
        self.0.other(operation)
    }
    fn restart(&mut self) {}
    fn stopped(&mut self, call: Stopped<'_>, _choice: u64) {
        match call {
            Stopped::Request(b) => {
                self.0.request(b);
            }
            Stopped::Other(b) => {
                self.0.other(b);
            }
        }
        self.0.other(&wire::op(wire::ADD, b"zz-more", Some(b"t")));
    }
}

#[test]
fn a_reply_equal_to_neither_state_does_not_conform() {
    let f = hold::<MoreThanWhole>(1, 20_000).expect_err("refused");
    println!("{}\n{}", f.field, f.decoded);
    assert!(f.shortened.iter().any(|c| matches!(c, Call::StopRequest(..) | Call::StopOther(..))));
}

/// A server whose start stops near the end of the numbers.
struct StartStopsNearTheEnd(m::Server);

impl Wire for StartStopsNearTheEnd {
    fn start(incarnation: u64, limits: Limits, position: u64) -> Self {
        assert!(position < u64::MAX - 1000, "no start so near the end");
        StartStopsNearTheEnd(m::Server::start(incarnation, m_limits(limits), position))
    }
    fn register(&mut self, installation: [u8; 16]) {
        self.0.register(installation)
    }
    fn request(&mut self, bytes: &[u8]) -> Vec<u8> {
        self.0.request(bytes)
    }
    fn other(&mut self, operation: &[u8]) -> Vec<u8> {
        self.0.other(operation)
    }
    fn restart(&mut self) {
        self.0.restart()
    }
    fn stopped(&mut self, call: Stopped<'_>, choice: u64) {
        match call {
            Stopped::Request(b) => self.0.stopped_request(b, choice),
            Stopped::Other(b) => self.0.stopped_other(b, choice),
        }
    }
}

/// A panic in the first start is a failure the check reports, and does not stop the caller.
#[test]
fn a_start_that_panics_is_refused() {
    let f = hold::<StartStopsNearTheEnd>(1, 200_000).expect_err("refused");
    let near = |p: u64| p >= u64::MAX - 1000;
    let started_near = near(f.start)
        || f.shortened.iter().any(|c| matches!(c, Call::Start { position, .. } if near(*position)));
    assert!(started_near && f.shortened.len() <= 3, "{}", f.decoded);
    println!("{}\n{}", f.field, f.decoded);
    let mut first = Held::<StartStopsNearTheEnd>::start("tested", 1, Limits::APART, u64::MAX);
    assert!(check::Checked::call(&mut first, &Call::Restart).is_err());
}

/// The bound on carried states holds, and is reached past four.
#[test]
fn carried_states_stay_within_the_bound() {
    let mut most = 0;
    let mut past_four = 0;
    for seed in 1..1000 {
        let h = run_history(three, seed, Limits::APART, 200);
        assert!(h.differ_at.is_none());
        assert!(h.most_held <= MOST_STATES, "seed {seed}: {}", h.most_held);
        most = most.max(h.most_held);
        past_four += usize::from(h.most_held > 4);
        if past_four >= 3 && seed >= 200 {
            break;
        }
    }
    assert!(past_four >= 3, "{most}");
}

#[test]
fn ref_s_and_ref_g_are_held_to_ref_m() {
    for limits in Limits::PAGE {
        let p = check::hold_at::<s::Server>(&[limits], 1, 20_000).map_err(|f| f.decoded).unwrap();
        assert!(p.stopped_calls > 0);
        check::hold_at::<g::Server>(&[limits], 1, 20_000).map_err(|f| f.decoded).unwrap();
    }
}

#[test]
fn print_coverage() {
    for limits in Limits::PAGE {
        for (k, v) in coverage(1, 200, limits, 400) {
            println!("{:?} {k}: {v}", (limits.run, limits.kept, limits.rows, limits.gone));
        }
    }
}

/// Prints one history (`CMP2_SEED`, `CMP2_LEN`, `CMP2_LIMITS=run,kept,rows,gone`), decoded.
#[test]
#[ignore]
fn print_history() {
    let seed = std::env::var("CMP2_SEED").ok().and_then(|s| s.parse().ok()).unwrap_or(1);
    let len = std::env::var("CMP2_LEN").ok().and_then(|s| s.parse().ok()).unwrap_or(40);
    let limits = limits_from_env().unwrap_or(Limits::V1);
    let h = run_history(three, seed, limits, len);
    println!("{}", check::describe(three, h.incarnation, limits, h.start, &h.calls));
}

fn limits_from_env() -> Option<Limits> {
    let v = std::env::var("CMP2_LIMITS").ok()?;
    let n: Vec<u16> = v.split(',').filter_map(|x| x.trim().parse().ok()).collect();
    match n[..] {
        [run, kept, rows, gone] => Some(Limits { run, kept, rows, gone }),
        _ => None,
    }
}

/// The longer count reported in CMP2-REPORT.md: the three servers at the three limits values.
#[test]
#[ignore]
fn first_count_long() {
    let n: u64 = std::env::var("CMP2_HISTORIES").ok().and_then(|s| s.parse().ok()).unwrap_or(2000);
    let len: usize = std::env::var("CMP2_LEN").ok().and_then(|s| s.parse().ok()).unwrap_or(300);
    for limits in Limits::PAGE {
        let c = count(three, 1, n, limits, len, 3);
        println!("{}", report(three, &c));
    }
}

/// `ref-s` and `ref-g` held to `ref-m` at the default budget, from seed 1 and seed 1,001. Run in
/// release for the report (about a minute for each server and seed).
#[test]
#[ignore]
fn ref_s_and_ref_g_at_the_default_budget() {
    for seed in [1, 1001] {
        let p = hold::<s::Server>(seed, check::DEFAULT_BUDGET).map_err(|f| f.decoded).unwrap();
        println!("ref-s from seed {seed}: {p:?}");
        let p = hold::<g::Server>(seed, check::DEFAULT_BUDGET).map_err(|f| f.decoded).unwrap();
        println!("ref-g from seed {seed}: {p:?}");
    }
}

/// At the end of the numbers (§5.5 row 7, §5.6): the three servers started at 2^64 − 2 take one
/// change, refuse the next at the other door (`2, 5`, the removal of a live row included) and
/// refuse a request with a new number as exhausted. They take an empty request.
#[test]
fn the_end_of_the_numbers() {
    let id = [3; 16];
    let inc = 9;
    let c0 = wire::chain0(&id, inc);
    let op = wire::op(wire::ADD, b"j", Some(b"t"));
    let c1 = wire::chain_next(&c0, &op);
    let one = wire::Request { incarnation: inc, installation: id, base: 0, acknowledged: 0, first: 1, chain: c1, ops: vec![op] }
        .encode();
    let expect: [(Call, Vec<u8>); 6] = [
        (Call::Register(id), vec![]),
        (Call::Other(wire::op(wire::ADD, b"k", Some(b"t"))), vec![1]),
        (Call::Other(wire::op(wire::REMOVE, b"k", None)), vec![2, 5]),
        (Call::Other(wire::op(wire::REMOVE, b"absent", None)), vec![0]),
        (Call::Other(wire::op(wire::REPLACE, b"absent", Some(b"t"))), vec![2, 2]),
        (Call::Request(one), vec![3, 5]),
    ];
    let mut servers = three(inc, Limits::APART, u64::MAX - 1);
    for (call, want) in &expect {
        for s in servers.iter_mut() {
            assert_eq!(&s.call(call).unwrap(), want, "{} at {call:?}", s.name());
        }
    }
    for s in servers.iter_mut() {
        let r = s.call(&Call::Request(show(id, inc, 0, c0))).unwrap();
        let (_, Ok(wire::Reply::Response(resp))) = wire::read_reply(&r, Limits::APART) else { panic!() };
        assert_eq!(resp.position, u64::MAX);
        assert_eq!(resp.images.len(), 1, "{}: the row stays", s.name());
    }
}

/// The comparison names the server that stands alone: here a server that makes a stopped call
/// and one change more, beside `ref-m` and `ref-s`.
#[test]
fn a_difference_names_the_server_that_stands_alone() {
    fn trio(incarnation: u64, limits: Limits, position: u64) -> Vec<Box<dyn check::Checked>> {
        vec![
            Box::new(Held::<m::Server>::start("ref-m", incarnation, limits, position)),
            Box::new(Held::<s::Server>::start("ref-s", incarnation, limits, position)),
            Box::new(Held::<MoreThanWhole>::start("changed", incarnation, limits, position)),
        ]
    }
    let h = (1..200)
        .map(|seed| run_history(trio, seed, Limits::SEARCH, 400))
        .find(|h| h.differ_at.is_some())
        .expect("a miss");
    assert_eq!(h.missed, ["changed"]);
    let g = difference_group(trio, &h);
    assert!(g.starts_with("changed stands alone: "), "{g}");
}
