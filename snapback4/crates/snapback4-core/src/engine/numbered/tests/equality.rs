//! The walk records inputs and observed outputs. Each replay starts at cut zero.
use super::*;
use notes_reference::wire::{Peer, Reply as WireReply};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    io::{BufRead, BufReader},
    sync::Mutex,
};

#[derive(Deserialize)]
struct History {
    test: String,
    label: Option<Value>,
    doors_only: bool,
    events: Vec<Event>,
}

#[derive(Deserialize)]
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
    },
    Other {
        bytes: String,
        answer: Answer,
    },
    Restart,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Answer {
    Response { bytes: String },
    Refused { refused: String },
    OtherRefused { other_refused: u8 },
    Signal(String),
}

impl Answer {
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
            let (Ok((expected_peer, expected)), Ok((actual_peer, actual))) =
                (WireReply::decode(expected), WireReply::decode(actual))
            else {
                return Some("invalid response encoding");
            };
            Some(first_field(expected_peer, &expected, actual_peer, &actual))
        }
        (Err(expected), Err(actual)) if expected != actual => Some("refusal kind"),
        (Ok(_), Err(_)) | (Err(_), Ok(_)) => Some("response versus refusal"),
        _ => None,
    }
}

fn first_field(
    expected_peer: Peer,
    expected: &WireReply,
    actual_peer: Peer,
    actual: &WireReply,
) -> &'static str {
    if expected.tag != actual.tag {
        "reply tag"
    } else if expected_peer != actual_peer {
        "peer"
    } else if expected.base != actual.base {
        "base"
    } else if expected.cut != actual.cut {
        "served cut"
    } else if expected.frontier != actual.frontier {
        "frontier"
    } else if expected.chain != actual.chain {
        "chain"
    } else if expected.images.len() != actual.images.len() {
        "image count"
    } else if expected.images != actual.images {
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
    stub: String,
    real: String,
    input: String,
}

fn evidence(answer: &DoorResult) -> String {
    match answer {
        Ok(bytes) => bytes.iter().map(|byte| format!("{byte:02x}")).collect(),
        Err(problem) => format!("{problem:?}"),
    }
}

fn finding(
    exchange: usize,
    field: &'static str,
    turn: String,
    input: String,
    expected: &DoorResult,
    actual: &DoorResult,
) -> Finding {
    let first_byte = match (expected, actual) {
        (Ok(left), Ok(right)) => Some(
            left.iter()
                .zip(right)
                .position(|(a, b)| a != b)
                .unwrap_or(left.len().min(right.len())),
        ),
        _ => None,
    };
    Finding {
        exchange,
        field,
        turn,
        first_byte,
        stub: evidence(expected),
        real: evidence(actual),
        input,
    }
}

#[derive(Default)]
struct Counts {
    histories: usize,
    equal: usize,
    exchanged: usize,
    requests: usize,
    others: usize,
    restarts: usize,
    stopped: usize,
    equal_prefix: usize,
    inline_edit: usize,
    first: BTreeMap<&'static str, usize>,
    first_before_stop: BTreeMap<&'static str, usize>,
}

impl Counts {
    fn add(&mut self, other: Self) {
        self.histories += other.histories;
        self.equal += other.equal;
        self.exchanged += other.exchanged;
        self.requests += other.requests;
        self.others += other.others;
        self.restarts += other.restarts;
        self.stopped += other.stopped;
        self.equal_prefix += other.equal_prefix;
        self.inline_edit += other.inline_edit;
        for (field, count) in other.first {
            *self.first.entry(field).or_default() += count;
        }
        for (field, count) in other.first_before_stop {
            *self.first_before_stop.entry(field).or_default() += count;
        }
    }
}

fn replay(history: History, differences: Option<&Mutex<fs::File>>) -> Counts {
    let mut events = history.events.into_iter();
    let Some(Event::Register {
        incarnation,
        installation,
    }) = events.next()
    else {
        panic!("history must register its first installation");
    };
    let mut counts = Counts {
        histories: 1,
        ..Counts::default()
    };
    let directory = Directory::new();
    let mut real = RealDoors::at_peer(
        &directory,
        u64::from_be_bytes(unhex(&incarnation).try_into().unwrap()),
        unhex(&installation).try_into().unwrap(),
    );
    let mut findings = Vec::new();
    let mut first = None;
    for event in events {
        let (input, turn, expected, actual) = match event {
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
                counts.restarts += 1;
                continue;
            }
            Event::Request {
                bytes,
                turn,
                inside,
                answer,
            } => {
                let expected = answer.result();
                if expected == Err(ServerError::Interrupted) {
                    counts.stopped = 1;
                    break;
                }
                counts.requests += 1;
                let request = unhex(&bytes);
                let actual = if let Some(inside) = inside {
                    assert_eq!(turn, "OtherBeforeSnapshot");
                    counts.inline_edit += 1;
                    door_result(
                        real.server()
                            .respond_v1_at(&request, || {}, Some(&edit(&inside))),
                    )
                } else {
                    real.respond(&request)
                };
                (bytes, turn, expected, actual)
            }
            Event::Other { bytes, answer } => {
                let expected = answer.result();
                if expected == Err(ServerError::Interrupted) {
                    counts.stopped = 1;
                    break;
                }
                counts.others += 1;
                let actual = door_result(real.server().other(&edit(&bytes))).map(|()| Vec::new());
                (bytes, "Other".into(), expected, actual)
            }
        };
        counts.exchanged += 1;
        if let Some(field) = compare(&expected, &actual) {
            first.get_or_insert(field);
            if differences.is_some() {
                findings.push(finding(
                    counts.exchanged,
                    field,
                    turn,
                    input,
                    &expected,
                    &actual,
                ));
            }
        }
    }
    if let Some(first) = first {
        let groups = if counts.stopped == 1 {
            &mut counts.first_before_stop
        } else {
            &mut counts.first
        };
        *groups.entry(first).or_default() += 1;
    } else if counts.stopped == 1 {
        counts.equal_prefix = 1;
    } else {
        counts.equal = 1;
    }
    if let Some(output) = differences.filter(|_| !findings.is_empty()) {
        use std::io::Write;
        let mut output = output.lock().unwrap();
        serde_json::to_writer(
            &mut *output,
            &serde_json::json!({
                "test": history.test, "label": history.label, "doors_only": history.doors_only,
                "stopped": counts.stopped != 0, "differences": findings,
            }),
        )
        .unwrap();
        output.write_all(b"\n").unwrap();
    }
    counts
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
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .build()
        .unwrap();
    let counts = pool.install(|| {
        input
            .lines()
            .take(limit)
            .par_bridge()
            .map(|line| {
                replay(
                    serde_json::from_str(&line.unwrap()).unwrap(),
                    output.as_ref(),
                )
            })
            .reduce(Counts::default, |mut total, counts| {
                total.add(counts);
                total
            })
    });
    assert!(counts.histories > 0, "empty transcript");
    assert_eq!(
        counts.histories,
        counts.equal + counts.stopped + counts.first.values().sum::<usize>()
    );
    assert_eq!(
        counts.stopped,
        counts.equal_prefix + counts.first_before_stop.values().sum::<usize>()
    );
    println!(
        "histories={} equal={} stopped={} equal_prefix={} exchanges={} requests={} others={} restarts={} inline_edit={}",
        counts.histories,
        counts.equal,
        counts.stopped,
        counts.equal_prefix,
        counts.exchanged,
        counts.requests,
        counts.others,
        counts.restarts,
        counts.inline_edit
    );
    println!("first differences by field: {:?}", counts.first);
    println!(
        "first differences before stop: {:?}",
        counts.first_before_stop
    );
}
