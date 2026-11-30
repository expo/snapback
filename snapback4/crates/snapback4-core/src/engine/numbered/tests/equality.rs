//! The walk records inputs and observed outputs. Each replay starts at cut zero.
use super::super::exchange::{Schedule, StopState};
use super::*;
use notes_reference::wire::Reply as WireReply;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap},
    io::{BufRead, BufReader},
    sync::Mutex,
};

mod choices;

#[derive(Deserialize)]
struct History {
    #[serde(flatten)]
    occurrence: Occurrence,
    comparison_policy: Option<String>,
    events: Vec<Event>,
}

#[derive(Deserialize, Serialize)]
struct Occurrence {
    #[serde(skip_deserializing)]
    line: usize,
    test: String,
    label: Option<Value>,
    doors_only: bool,
}

#[derive(Deserialize, Eq, Hash, PartialEq)]
#[serde(tag = "door", rename_all = "snake_case")]
enum Event {
    Register {
        incarnation: String,
        installation: String,
    },
    Request {
        bytes: String,
        turn: String,
        inside: Option<String>,
        answer: Answer,
        comparison_answer: Option<Answer>,
    },
    Other {
        bytes: String,
        answer: Answer,
        comparison_answer: Option<Answer>,
    },
    Restart,
}

#[derive(Deserialize, Eq, Hash, PartialEq)]
#[serde(untagged)]
enum Answer {
    Response { bytes: String },
    Refused { refused: String },
    OtherRefused { other_refused: u8 },
    Signal(String),
}

impl Answer {
    fn is_stop(&self) -> bool {
        matches!(self, Self::Signal(value) if value == "stopped")
    }

    fn result(self) -> Result<Vec<u8>, ServerError> {
        match self {
            Self::Response { bytes } => Ok(unhex(&bytes)),
            Self::Refused { refused } => Err(match refused.as_str() {
                "InvalidPacket" => ServerError::InvalidPacket,
                "WrongPeer" => ServerError::WrongPeer,
                "WrongBase" => ServerError::WrongBase,
                "TooManyChanges" => ServerError::TooManyChanges,
                "Exhausted" => ServerError::Exhausted,
                _ => panic!("unrecognized refusal {refused}"),
            }),
            Self::OtherRefused { other_refused } => {
                Err(ServerError::OtherWriterRefused(other_refused))
            }
            Self::Signal(signal) if signal == "done" => Ok(Vec::new()),
            Self::Signal(signal) if signal == "stopped" => Err(ServerError::Interrupted),
            Self::Signal(signal) => panic!("unrecognized answer {signal}"),
        }
    }
}

fn unhex(hex: &str) -> Vec<u8> {
    fn digit(byte: u8) -> u8 {
        match byte {
            b'0'..=b'9' => byte - b'0',
            b'a'..=b'f' => byte - b'a' + 10,
            _ => panic!("invalid hexadecimal digit"),
        }
    }
    assert_eq!(hex.len() % 2, 0);
    hex.as_bytes()
        .chunks_exact(2)
        .map(|pair| (digit(pair[0]) << 4) | digit(pair[1]))
        .collect()
}

// Unlike a submission, the other-writer door takes a typed edit. Preserve
// even an empty/overlong ID so the door, rather than the reader, refuses it.
fn edit(hex: &str) -> Edit {
    fn text(input: &mut &[u8]) -> String {
        let (len, rest) = input.split_at(2);
        let (text, rest) = rest.split_at(u16::from_be_bytes(len.try_into().unwrap()) as usize);
        *input = rest;
        std::str::from_utf8(text).unwrap().to_owned()
    }
    let raw = unhex(hex);
    let (&tag, mut rest) = raw.split_first().unwrap();
    let id = text(&mut rest);
    let edit = match tag {
        0 => Edit::Add {
            id,
            title: text(&mut rest),
        },
        1 => Edit::Replace {
            id,
            title: text(&mut rest),
        },
        2 => Edit::Remove { id },
        3 => Edit::Append {
            id,
            text: text(&mut rest),
        },
        _ => panic!("invalid typed edit tag {tag}"),
    };
    assert!(rest.is_empty());
    edit
}

type DoorResult = Result<Vec<u8>, ServerError>;

fn compare(expected: &DoorResult, actual: &DoorResult) -> Option<&'static str> {
    match (expected, actual) {
        (Ok(expected), Ok(actual)) if expected != actual => {
            // A malformed body must not hide an earlier difference in the fixed header.
            let first = expected
                .iter()
                .zip(actual)
                .position(|(left, right)| left != right);
            let header = match first {
                Some(0) => Some("packet tag"),
                Some(1) => Some("reply tag"),
                Some(2..=25) => Some("peer"),
                Some(26..=33) => Some("base"),
                Some(34..=41) => Some("served cut"),
                Some(42..=49) => Some("frontier"),
                Some(50..=81) => Some("chain"),
                Some(82..=83) => Some("image count"),
                _ => None,
            };
            if header.is_some() {
                return header;
            }
            match (WireReply::decode(expected), WireReply::decode(actual)) {
                (Ok((_, expected)), Ok((_, actual))) => Some(first_body_field(&expected, &actual)),
                (Err(error), _) | (_, Err(error)) => Some(match error.as_str() {
                    "invalid response image order or id" => "image bytes or order",
                    "invalid response outcome order or number" => "outcome number or order",
                    "invalid refusal reason" => "outcome reason",
                    "invalid outcome tag" => "outcome tag",
                    _ => "invalid response encoding",
                }),
            }
        }
        (Err(expected), Err(actual)) if expected != actual => Some("refusal kind"),
        (Ok(_), Err(_)) | (Err(_), Ok(_)) => Some("response versus refusal"),
        _ => None,
    }
}

fn first_body_field(expected: &WireReply, actual: &WireReply) -> &'static str {
    if expected.images != actual.images {
        "image bytes or order"
    } else if expected.outcomes.len() != actual.outcomes.len() {
        "outcome count"
    } else if let Some((left, right)) = expected
        .outcomes
        .iter()
        .zip(&actual.outcomes)
        .find(|(left, right)| left != right)
    {
        if left.0 != right.0 {
            "outcome number or order"
        } else if matches!(
            (left.1, right.1),
            (
                notes_reference::Verdict::Refused(_),
                notes_reference::Verdict::Refused(_)
            )
        ) {
            "outcome reason"
        } else {
            "outcome tag"
        }
    } else {
        "response encoding"
    }
}

#[derive(Serialize)]
struct Finding {
    exchange: usize,
    field: &'static str,
    turn: String,
    first_byte: Option<usize>,
    byte_ranges: Vec<(usize, usize)>,
    stub: String,
    real: String,
    input: String,
    inside: Option<String>,
}

fn evidence(answer: &DoorResult) -> String {
    match answer {
        Ok(bytes) => bytes.iter().map(|byte| format!("{byte:02x}")).collect(),
        Err(problem) => format!("{problem:?}"),
    }
}

fn differing_bytes(left: &[u8], right: &[u8]) -> Vec<(usize, usize)> {
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    for offset in 0..left.len().max(right.len()) {
        if left.get(offset) == right.get(offset) {
            continue;
        }
        if let Some((_, end)) = ranges.last_mut()
            && *end == offset
        {
            *end += 1;
        } else {
            ranges.push((offset, offset + 1));
        }
    }
    ranges
}

impl Finding {
    fn new(
        exchange: usize,
        field: &'static str,
        turn: String,
        input: String,
        inside: Option<String>,
        expected: &DoorResult,
        actual: &DoorResult,
    ) -> Self {
        let byte_ranges = match (expected, actual) {
            (Ok(left), Ok(right)) => differing_bytes(left, right),
            _ => Vec::new(),
        };
        Self {
            exchange,
            field,
            turn,
            first_byte: byte_ranges.first().map(|&(start, _)| start),
            byte_ranges,
            stub: evidence(expected),
            real: evidence(actual),
            input,
            inside,
        }
    }
}

type Groups = BTreeMap<&'static str, usize>;
type Follows = BTreeMap<String, BTreeMap<String, usize>>;

#[derive(Default)]
struct Counts {
    histories: usize,
    fresh_servers: usize,
    equal: usize,
    requests: usize,
    others: usize,
    restarts: usize,
    stopped: usize,
    stop_exchanges: usize,
    equal_prefix: usize,
    equal_through_end: usize,
    inline_edit: usize,
    first: Groups,
    first_before_stop: Groups,
    first_after_stop: Groups,
    next_exchange: Follows,
    next_request: Follows,
}

fn merge<K: Ord>(into: &mut BTreeMap<K, usize>, from: BTreeMap<K, usize>) {
    for (key, count) in from {
        *into.entry(key).or_default() += count;
    }
}

impl Counts {
    fn add(&mut self, other: Self) {
        self.histories += other.histories;
        self.fresh_servers += other.fresh_servers;
        self.equal += other.equal;
        self.requests += other.requests;
        self.others += other.others;
        self.restarts += other.restarts;
        self.stopped += other.stopped;
        self.stop_exchanges += other.stop_exchanges;
        self.equal_prefix += other.equal_prefix;
        self.equal_through_end += other.equal_through_end;
        self.inline_edit += other.inline_edit;
        merge(&mut self.first, other.first);
        merge(&mut self.first_before_stop, other.first_before_stop);
        merge(&mut self.first_after_stop, other.first_after_stop);
        for (turn, followed) in other.next_exchange {
            merge(self.next_exchange.entry(turn).or_default(), followed);
        }
        for (turn, followed) in other.next_request {
            merge(self.next_request.entry(turn).or_default(), followed);
        }
    }
}

fn following(follows: &mut Follows, waiting: &mut Vec<String>, key: &str, weight: usize) {
    for turn in waiting.drain(..) {
        *follows
            .entry(turn)
            .or_default()
            .entry(key.to_owned())
            .or_default() += weight;
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Mode {
    BeforeStop,
    Rollback,
    Commit,
    StubPrefix,
}

impl Mode {
    fn read() -> Self {
        match std::env::var("EQ1_MODE").as_deref() {
            Err(std::env::VarError::NotPresent) | Ok("before-stop") => Self::BeforeStop,
            Ok("rollback") => Self::Rollback,
            Ok("commit") => Self::Commit,
            Ok("stub-prefix") => Self::StubPrefix,
            _ => panic!("EQ1_MODE must be before-stop, rollback, commit, or stub-prefix"),
        }
    }

    fn stop(self, real: &mut RealDoors<'_>, turn: &str, request: &[u8]) {
        let state = match (self, turn) {
            (Self::BeforeStop, _) => unreachable!(),
            (Self::Rollback | Self::StubPrefix, "BeforeAcknowledgement") => return,
            (Self::Rollback, _) => StopState::Rollback,
            (Self::Commit, _) => StopState::CommitAll,
            (Self::StubPrefix, "AfterAcknowledgement") => StopState::CommitPrefix(0),
            (Self::StubPrefix, "BetweenDecisions(1)") => StopState::CommitPrefix(1),
            (Self::StubPrefix, "AfterDecision" | "AfterSnapshot" | "BeforeExposure") => {
                StopState::CommitAll
            }
            (Self::StubPrefix, _) => panic!("unrecognized stopped turn {turn}"),
        };
        let answer = door_result(real.server().respond_v1_at(
            request,
            || {},
            Schedule::Stop(state),
        ));
        assert!(answer.is_err(), "SQLite exposed a stopped reply");
    }
}

struct Case {
    events: Vec<Event>,
    occurrences: Vec<Occurrence>,
}

fn replay(
    Case {
        events,
        occurrences,
    }: Case,
    mode: Mode,
    shadow: bool,
    differences: Option<&Mutex<fs::File>>,
) -> Counts {
    let mut events = events.into_iter();
    let Some(Event::Register {
        incarnation,
        installation,
    }) = events.next()
    else {
        panic!("history must register its first installation");
    };
    let weight = occurrences.len();
    let mut counts = Counts {
        histories: weight,
        fresh_servers: 1,
        ..Counts::default()
    };
    let directory = Directory::new();
    let mut real = RealDoors::at_peer(
        &directory,
        u64::from_be_bytes(unhex(&incarnation).try_into().unwrap()),
        unhex(&installation).try_into().unwrap(),
    );
    let mut findings = Vec::new();
    let mut next_exchange = Vec::new();
    let mut next_request = Vec::new();
    let mut first_before = None;
    let mut first_after = None;
    let mut exchange = 0;

    for event in events {
        let (input, turn, inside, door, expected, actual) = match event {
            Event::Register {
                incarnation: later,
                installation,
            } => {
                assert_eq!(incarnation, later);
                real.server()
                    .register(unhex(&installation).try_into().unwrap())
                    .unwrap();
                continue;
            }
            Event::Restart => {
                real.restart();
                counts.restarts += weight;
                continue;
            }
            Event::Request {
                bytes,
                turn,
                inside,
                answer,
                comparison_answer,
            } => {
                if answer.is_stop() {
                    counts.stopped = weight;
                    counts.stop_exchanges += weight;
                    if mode == Mode::BeforeStop {
                        break;
                    }
                    exchange += 1;
                    mode.stop(&mut real, &turn, &unhex(&bytes));
                    next_request.push(turn.clone());
                    next_exchange.push(turn);
                    continue;
                }
                counts.requests += weight;
                let request = unhex(&bytes);
                let actual = if let Some(edit_hex) = &inside {
                    assert_eq!(turn, "OtherBeforeSnapshot");
                    counts.inline_edit += weight;
                    door_result(real.server().respond_v1_at(
                        &request,
                        || {},
                        Schedule::OtherBeforeSnapshot(&edit(edit_hex)),
                    ))
                } else {
                    real.respond(&request)
                };
                let expected = if shadow {
                    comparison_answer.unwrap()
                } else {
                    answer
                };
                (bytes, turn, inside, "request", expected.result(), actual)
            }
            Event::Other {
                bytes,
                answer,
                comparison_answer,
            } => {
                if answer.is_stop() {
                    assert!(mode == Mode::BeforeStop, "other-writer stop is unmodeled");
                    counts.stopped = weight;
                    counts.stop_exchanges += weight;
                    break;
                }
                counts.others += weight;
                let actual = door_result(real.server().other(&edit(&bytes))).map(|()| Vec::new());
                let expected = if shadow {
                    comparison_answer.unwrap()
                } else {
                    answer
                };
                (
                    bytes,
                    "Other".into(),
                    None,
                    "other",
                    expected.result(),
                    actual,
                )
            }
        };
        exchange += 1;
        let field = compare(&expected, &actual);
        if let Some(field) = field {
            let first = if counts.stopped == 0 {
                &mut first_before
            } else {
                &mut first_after
            };
            first.get_or_insert(field);
            if differences.is_some() {
                findings.push(Finding::new(
                    exchange, field, turn, input, inside, &expected, &actual,
                ));
            }
        }
        if !next_exchange.is_empty() {
            let result = format!("{door}: {}", field.unwrap_or("equal"));
            following(
                &mut counts.next_exchange,
                &mut next_exchange,
                &result,
                weight,
            );
        }
        if door == "request" {
            following(
                &mut counts.next_request,
                &mut next_request,
                field.unwrap_or("equal"),
                weight,
            );
        }
    }
    if counts.stopped != 0 {
        match first_before {
            Some(field) => {
                counts.first_before_stop.insert(field, weight);
            }
            None => counts.equal_prefix = weight,
        }
        if let Some(field) = first_after {
            counts.first_after_stop.insert(field, weight);
        }
        if first_before.is_none() && first_after.is_none() && mode != Mode::BeforeStop {
            counts.equal_through_end = weight;
        }
        following(
            &mut counts.next_exchange,
            &mut next_exchange,
            "unobserved",
            weight,
        );
        following(
            &mut counts.next_request,
            &mut next_request,
            "unobserved",
            weight,
        );
    } else if let Some(field) = first_before {
        counts.first.insert(field, weight);
    } else {
        counts.equal = weight;
    }
    if let Some(output) = differences.filter(|_| !findings.is_empty()) {
        use std::io::Write;
        let mut output = output.lock().unwrap();
        serde_json::to_writer(
            &mut *output,
            &serde_json::json!({
                "occurrences": occurrences,
                "stopped": counts.stopped != 0, "differences": findings,
            }),
        )
        .unwrap();
        output.write_all(b"\n").unwrap();
    }
    counts
}

fn cases<'a>(
    input: impl Iterator<Item = History> + Send + 'a,
    fold: bool,
) -> Box<dyn Iterator<Item = Case> + Send + 'a> {
    if fold {
        let mut groups: HashMap<Vec<Event>, Vec<Occurrence>> = HashMap::new();
        for history in input {
            // Hashing indexes the map. It still checks the complete event
            // sequence for equality before adding a history to a group.
            groups
                .entry(history.events)
                .or_default()
                .push(history.occurrence);
        }
        Box::new(groups.into_iter().map(|(events, occurrences)| Case {
            events,
            occurrences,
        }))
    } else {
        Box::new(input.map(|history| Case {
            events: history.events,
            occurrences: vec![history.occurrence],
        }))
    }
}

#[test]
fn numbered_transcript_byte_offsets_cover_different_lengths() {
    assert_eq!(
        differing_bytes(&[0, 1, 2, 3, 4], &[0, 9, 8, 3]),
        [(1, 3), (4, 5)]
    );
}

#[test]
fn numbered_transcript_compares_header_before_body_order() {
    let peer = notes_reference::wire::Peer(INCARNATION, ALICE);
    let ordered = WireReply {
        tag: 0,
        base: 0,
        cut: 1,
        frontier: 0,
        chain: peer.origin(),
        images: vec![("a".into(), None), ("b".into(), None)],
        outcomes: Vec::new(),
    };
    let mut reordered = ordered.clone();
    reordered.images.reverse();
    let expected = Ok(ordered.encode(peer));
    assert_eq!(
        compare(&expected, &Ok(reordered.encode(peer))),
        Some("image bytes or order")
    );
    reordered.cut += 1;
    assert_eq!(
        compare(&expected, &Ok(reordered.encode(peer))),
        Some("served cut")
    );
}

#[test]
#[ignore = "set EQ1_IN to the walk's EQ1_OUT history file"]
fn numbered_transcript_equality() {
    let path = std::env::var_os("EQ1_IN").expect("EQ1_IN must name a transcript");
    let input = BufReader::new(fs::File::open(path).unwrap());
    let output =
        std::env::var_os("EQ1_DETAILS").map(|path| Mutex::new(fs::File::create(path).unwrap()));
    let limit = std::env::var("EQ1_LIMIT")
        .ok()
        .map(|value| value.parse().unwrap())
        .unwrap_or(usize::MAX);
    let threads = std::env::var("EQ1_THREADS")
        .ok()
        .map(|value| value.parse().unwrap())
        .unwrap_or(4);
    let mode = Mode::read();
    let shadow = std::env::var("EQ1_COMPARE").as_deref() == Ok("shadow");
    let fold = std::env::var("EQ1_FOLD").as_deref() == Ok("1");
    let histories = input
        .lines()
        .take(limit)
        .enumerate()
        .filter_map(|(index, line)| {
            let mut history: History = serde_json::from_str(&line.unwrap())
                .unwrap_or_else(|error| panic!("transcript line {}: {error}", index + 1));
            if shadow {
                assert!(matches!(
                    history.comparison_policy.as_deref(),
                    Some("commit" | "rollback")
                ));
            }
            history.occurrence.line = index + 1;
            let stopped = history.events.iter().any(|event| match event {
                Event::Request { answer, .. } | Event::Other { answer, .. } => answer.is_stop(),
                _ => false,
            });
            (mode == Mode::BeforeStop || stopped).then_some(history)
        });
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .build()
        .unwrap();
    let counts = pool.install(|| {
        cases(histories, fold)
            .par_bridge()
            .map(|case| replay(case, mode, shadow, output.as_ref()))
            .reduce(Counts::default, |mut total, counts| {
                total.add(counts);
                total
            })
    });
    assert!(counts.histories > 0, "empty transcript selection");
    assert_eq!(
        counts.histories,
        counts.equal + counts.stopped + counts.first.values().sum::<usize>()
    );
    assert_eq!(
        counts.stopped,
        counts.equal_prefix + counts.first_before_stop.values().sum::<usize>()
    );
    println!(
        "histories={} fresh_servers={} equal={} stopped={} equal_prefix={} equal_through_end={} exchanges={} requests={} others={} restarts={} inline_edit={} stops_seen={}",
        counts.histories,
        counts.fresh_servers,
        counts.equal,
        counts.stopped,
        counts.equal_prefix,
        counts.equal_through_end,
        counts.requests + counts.others,
        counts.requests,
        counts.others,
        counts.restarts,
        counts.inline_edit,
        counts.stop_exchanges,
    );
    println!("first differences by field: {:?}", counts.first);
    println!(
        "first differences before stop: {:?}",
        counts.first_before_stop
    );
    println!(
        "first differences after stop: {:?}",
        counts.first_after_stop
    );
    println!(
        "next observed exchange by stop: {}",
        serde_json::to_string(&counts.next_exchange).unwrap()
    );
    println!(
        "next observed request by stop: {}",
        serde_json::to_string(&counts.next_request).unwrap()
    );
}
