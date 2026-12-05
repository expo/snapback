//! Isolated positive controls for choices that the default servers resolve alike.
use super::*;
use crate::round_trips::Scope;
use notes_reference::{Edit as WireEdit, Verdict, wire::Request as WireRequest};

#[derive(Clone, Copy, Debug)]
enum Rule {
    DenseCut = 1,
    ExactImages,
    ExactOutcomes,
    WriteBit,
}

impl Rule {
    fn for_choice(choice: &str) -> Self {
        match choice {
            "SparseCuts" | "IrregularCuts" => Self::DenseCut,
            "ExtraImages" => Self::ExactImages,
            "ExtraOutcome" => Self::ExactOutcomes,
            "SkipUnchangedWrite" => Self::WriteBit,
            _ => panic!("unknown wire choice {choice}"),
        }
    }
}

#[derive(Default)]
struct Observed {
    cut: u64,
    frontier: u64,
    ack: u64,
    other_add: Option<(String, String)>,
}

impl Observed {
    fn normalize(&mut self, rule: Rule, input: &[u8], expected: &[u8]) -> Vec<u8> {
        let (peer, request) = WireRequest::decode(input).unwrap();
        let (reply_peer, mut reply) = WireReply::decode(expected).unwrap();
        assert_eq!(peer, reply_peer);
        assert_eq!(reply.tag, 0);
        self.ack = self.ack.max(request.ack);
        self.cut += reply.frontier.checked_sub(self.frontier).unwrap();
        self.frontier = reply.frontier;
        match rule {
            Rule::DenseCut => {
                // This control's requests use base zero in either numbering.
                assert_eq!(request.base, 0);
                reply.cut = self.cut;
            }
            Rule::ExactImages => {
                assert_eq!(
                    reply.base, reply.cut,
                    "a write at a newer cut can owe an image"
                );
                assert!(
                    reply
                        .outcomes
                        .iter()
                        .all(|(_, verdict)| *verdict != Verdict::Wrote)
                );
                reply.images.clear();
            }
            Rule::ExactOutcomes => reply.outcomes.retain(|(number, verdict)| {
                let required = *number > self.ack
                    || request.entries.iter().any(|entry| entry.number == *number);
                assert!(
                    required || *verdict != Verdict::Wrote,
                    "a written outcome can owe an image"
                );
                required
            }),
            Rule::WriteBit => {
                // The only numbered operation here is a replace by the title
                // just written at the typed door. Its image is already owed
                // because the request uses base zero.
                let [entry] = request.entries.as_slice() else {
                    panic!("one replace expected")
                };
                let Some(WireEdit::Replace(id, title)) = entry.edit() else {
                    panic!("replace expected")
                };
                assert_eq!(self.other_add.as_ref(), Some(&(id.clone(), title)));
                assert_eq!(reply.base, 0);
                assert!(
                    reply
                        .images
                        .iter()
                        .any(|(key, row)| *key == id && row.is_some())
                );
                assert_eq!(reply.outcomes, [(entry.number, Verdict::Unchanged)]);
                reply.outcomes[0].1 = Verdict::Wrote;
            }
        }
        reply.encode(peer)
    }
}

fn control(history: History, level: usize) -> (Rule, bool) {
    let label = history.occurrence.label.as_ref().unwrap();
    let choice = label["wire_choice"].as_str().unwrap();
    let rule = Rule::for_choice(choice);
    let mut events = history.events.into_iter();
    let Some(Event::Register {
        incarnation,
        installation,
    }) = events.next()
    else {
        panic!("control must register its first installation");
    };
    let incarnation = u64::from_be_bytes(unhex(&incarnation).try_into().unwrap());
    let dir = Directory::new();
    let mut real = RealDoors::at_peer(&dir, incarnation, unhex(&installation).try_into().unwrap());
    let normalize = level >= rule as usize;
    let mut equal = true;
    let mut observed = Observed::default();
    for event in events {
        match event {
            Event::Register {
                incarnation: later,
                installation,
            } => {
                assert_eq!(
                    incarnation,
                    u64::from_be_bytes(unhex(&later).try_into().unwrap())
                );
                real.server()
                    .register(unhex(&installation).try_into().unwrap())
                    .unwrap();
            }
            Event::Other { bytes, answer, .. } => {
                let op = edit(&bytes);
                let scope = Scope::begin();
                let actual = door_result(real.server().other(&op)).map(|()| Vec::new());
                let statements = scope.counts().sqlite;
                assert_eq!(answer.result(), actual);
                assert_eq!(actual, Ok(Vec::new()));
                observed.cut += 1;
                if let Edit::Add { id, title } = op {
                    observed.other_add = Some((id, title));
                }
                if level == 0 {
                    println!("{choice}: other writer, {statements} SQLite statements");
                }
            }
            Event::Request {
                bytes,
                turn,
                inside,
                answer,
                ..
            } => {
                assert_eq!(turn, "Complete");
                assert!(inside.is_none());
                let raw = unhex(&bytes);
                let scope = Scope::begin();
                let actual = real.respond(&raw);
                let statements = scope.counts().sqlite;
                let expected = answer.result();
                if normalize {
                    let normalized = observed.normalize(rule, &raw, expected.as_ref().unwrap());
                    equal &= actual == Ok(normalized);
                } else if let Some(field) = compare(&expected, &actual) {
                    equal = false;
                    if level == 0 {
                        let left = expected.as_ref().unwrap();
                        let right = actual.as_ref().unwrap();
                        println!(
                            "{choice}: {field}, stub {} B, SQLite {} B, byte ranges {:?}, {statements} SQLite statements",
                            left.len(),
                            right.len(),
                            differing_bytes(left, right),
                        );
                    }
                }
            }
            Event::Restart => real.restart(),
        }
    }
    (rule, equal)
}

#[test]
#[ignore = "set EQ1_IN to the walk's eq1_wire_choice_controls record"]
fn numbered_wire_choice_normalizations() {
    let path = std::env::var_os("EQ1_IN").expect("EQ1_IN must name the control transcript");
    let mut totals = [0; 5];
    for (level, total) in totals.iter_mut().enumerate() {
        let input = BufReader::new(fs::File::open(&path).unwrap());
        let mut histories = 0;
        for line in input.lines() {
            let (rule, equal) = control(serde_json::from_str(&line.unwrap()).unwrap(), level);
            assert_eq!(equal, level >= rule as usize, "{rule:?}, step {level}");
            histories += 1;
            *total += usize::from(equal);
        }
        assert_eq!(histories, 5);
    }
    assert_eq!(totals, [0, 2, 3, 4, 5]);
    println!("control equalities with each cumulative rule: {totals:?} out of 5");
}
