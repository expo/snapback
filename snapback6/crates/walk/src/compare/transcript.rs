//! Whole server-door histories for the SQLite comparison.
use super::{LABEL, hex, operation, turn_name};
use crate::{
    doors::{Doors, Stops},
    stub,
    world::{INCARNATION, INSTALLATION, SECOND_INSTALLATION},
};
use notes_reference::{Edit, ServerError, Turn};
use serde_json::{Value, json};
use std::{
    fs::{File, OpenOptions},
    io::{BufWriter, Write},
    sync::{Mutex, OnceLock},
};

// The file is shared across test threads. Flush each complete history because
// the test process owns the static writer and will never drop it.
fn output() -> Option<&'static Mutex<BufWriter<File>>> {
    static OUT: OnceLock<Option<Mutex<BufWriter<File>>>> = OnceLock::new();
    OUT.get_or_init(|| {
        let path = std::env::var_os("EQ1_OUT")?;
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .expect("EQ1_OUT must be writable");
        Some(Mutex::new(BufWriter::new(file)))
    })
    .as_ref()
}

pub(crate) struct Transcript {
    output: &'static Mutex<BufWriter<File>>,
    test: String,
    label: Option<Value>,
    doors_only: bool,
    events: Vec<Value>,
    shadow: Option<Shadow>,
}

impl Transcript {
    pub(crate) fn new(doors_only: bool) -> Option<Self> {
        let output = output()?;
        let mut transcript = Self {
            output,
            test: std::thread::current().name().unwrap_or("?").to_owned(),
            label: LABEL.with(|label| label.borrow().clone()),
            doors_only,
            events: Vec::new(),
            shadow: Shadow::new(),
        };
        for installation in [INSTALLATION, SECOND_INSTALLATION] {
            transcript.events.push(json!({
                "door": "register",
                "incarnation": hex(&INCARNATION.to_be_bytes()),
                "installation": hex(&installation),
            }));
        }
        Some(transcript)
    }

    pub(super) fn request(
        &mut self,
        request: &[u8],
        turn: &Turn,
        result: &Result<Vec<u8>, ServerError>,
    ) {
        let mut event = json!({
            "door": "request",
            "bytes": hex(request),
            "turn": turn_name(turn),
            "answer": answer(result, |reply| json!({ "bytes": hex(reply) })),
        });
        if let Turn::OtherBeforeSnapshot(edit) = turn {
            event["inside"] = json!(hex(&operation(edit)));
            event["inside_answer"] = json!("unobserved");
        }
        if let Some(shadow) = &mut self.shadow
            && let Some(reply) = shadow.request(request, turn, result)
        {
            event["comparison_answer"] = answer(&reply, |bytes| json!({ "bytes": hex(bytes) }));
        }
        self.events.push(event);
    }

    pub(super) fn other(&mut self, edit: &Edit, result: &Result<(), ServerError>) {
        let mut event = json!({
            "door": "other",
            "bytes": hex(&operation(edit)),
            "answer": answer(result, |_| json!("done")),
        });
        if let Some(shadow) = &mut self.shadow {
            let reply = Doors::other(&mut shadow.server, edit);
            event["comparison_answer"] = answer(&reply, |_| json!("done"));
        }
        self.events.push(event);
    }

    pub(super) fn restart(&mut self) {
        if let Some(shadow) = &mut self.shadow {
            Doors::restart(&mut shadow.server);
        }
        self.events.push(json!({ "door": "restart" }));
    }
}

/// Replay the very same input into a second stub under a stated stop rule.
/// The main walk continues to use its untouched server and judge.
struct Shadow {
    policy: &'static str,
    server: stub::Server,
}

impl Shadow {
    fn new() -> Option<Self> {
        static POLICY: OnceLock<Option<&'static str>> = OnceLock::new();
        let policy = (*POLICY.get_or_init(|| match std::env::var("EQ1_STOP_POLICY").as_deref() {
            Ok("rollback") => Some("rollback"),
            Ok("commit") => Some("commit"),
            Err(std::env::VarError::NotPresent) => None,
            _ => panic!("EQ1_STOP_POLICY must be rollback or commit"),
        }))?;
        let mut server = stub::Server::new(INCARNATION, INSTALLATION);
        server.register_installation(SECOND_INSTALLATION);
        Some(Self { policy, server })
    }

    fn request(
        &mut self,
        bytes: &[u8],
        turn: &Turn,
        observed: &Result<Vec<u8>, ServerError>,
    ) -> Option<Result<Vec<u8>, ServerError>> {
        if observed == &Err(ServerError::Interrupted) {
            // The interruption is an input to the experiment. With a
            // committed reply lost, a valid run still executes in full.
            if self.policy == "commit" {
                let _ = Doors::respond(&mut self.server, bytes);
            }
            return None;
        }
        Some(match turn {
            Turn::OtherBeforeSnapshot(_) => {
                Stops::respond_at(&mut self.server, bytes, turn.clone())
            }
            _ => Doors::respond(&mut self.server, bytes),
        })
    }
}

fn answer<T>(result: &Result<T, ServerError>, ok: impl FnOnce(&T) -> Value) -> Value {
    match result {
        Ok(value) => ok(value),
        Err(ServerError::Interrupted) => json!("stopped"),
        Err(ServerError::OtherWriterRefused(reason)) => json!({ "other_refused": reason }),
        Err(error) => json!({ "refused": format!("{error:?}") }),
    }
}

impl Drop for Transcript {
    fn drop(&mut self) {
        let line = json!({
            "test": self.test,
            "label": self.label,
            "doors_only": self.doors_only,
            "comparison_policy": self.shadow.as_ref().map(|shadow| shadow.policy),
            "events": self.events,
        });
        let mut output = self.output.lock().unwrap_or_else(|err| err.into_inner());
        serde_json::to_writer(&mut *output, &line).expect("EQ1_OUT write");
        writeln!(output).expect("EQ1_OUT newline");
        output.flush().expect("EQ1_OUT flush");
    }
}

#[test]
#[ignore = "set EQ1_OUT to write isolated alternate wire-choice controls"]
fn eq1_wire_choice_controls() {
    use super::{Recorded, label};
    use notes_reference::{
        Model,
        wire::{Entry, Peer, Request},
    };
    use stub::Faults;

    let peer = Peer(INCARNATION, INSTALLATION);
    let numbered = |edit: Edit| Entry::new(1, peer.write_id(1), &edit, peer.origin());
    for fault in [
        Faults::SparseCuts,
        Faults::IrregularCuts,
        Faults::ExtraImages,
        Faults::ExtraOutcome,
        Faults::SkipUnchangedWrite,
    ] {
        label(Some(json!({ "wire_choice": format!("{fault:?}") })));
        let mut server = stub::Server::with_faults(INCARNATION, INSTALLATION, fault);
        server.register_installation(SECOND_INSTALLATION);
        let mut doors = Recorded {
            inner: Box::new(server),
            ledger: None,
            transcript: Some(Transcript::new(false).expect("set EQ1_OUT")),
        };
        let mut model = Model::new(INCARNATION, INSTALLATION);
        model.register_installation(SECOND_INSTALLATION);
        if fault != Faults::ExtraOutcome {
            let add = Edit::Add("a".into(), "same".into());
            model.other(&add, || doors.other(&add)).unwrap();
        }
        let requests = match fault {
            Faults::SparseCuts | Faults::IrregularCuts => vec![
                (0, 0, vec![]),
                (
                    0,
                    0,
                    vec![numbered(Edit::Append("a".into(), "body".into()))],
                ),
            ],
            Faults::ExtraImages => vec![(1, 0, vec![])],
            Faults::ExtraOutcome => vec![
                (0, 0, vec![numbered(Edit::Remove("a".into()))]),
                (1, 1, vec![]),
            ],
            Faults::SkipUnchangedWrite => {
                vec![(
                    0,
                    0,
                    vec![numbered(Edit::Replace("a".into(), "same".into()))],
                )]
            }
            _ => unreachable!(),
        };
        for (base, ack, entries) in requests {
            let input = Request { base, ack, entries }.encode(peer);
            model
                .delivered_request(&input, Turn::Complete, || doors.respond(&input))
                .unwrap()
                .expect("control request must return a packet");
        }
    }
    label(None);
}

#[test]
#[ignore = "set EQ1_OUT to write a read between a stopped prefix and its retry"]
fn eq1_stop_prefix_probe() {
    use super::{Recorded, label};
    use notes_reference::wire::{Entry, Peer, Reply, Request};

    label(Some(json!({ "stop_probe": "read before retry" })));
    let mut server = stub::Server::new(INCARNATION, INSTALLATION);
    server.register_installation(SECOND_INSTALLATION);
    let mut doors = Recorded {
        inner: Box::new(server),
        ledger: None,
        transcript: Some(Transcript::new(false).expect("set EQ1_OUT")),
    };
    let peer = Peer(INCARNATION, INSTALLATION);
    let entry = |number, name: &str, previous| {
        Entry::new(
            number,
            peer.write_id(number),
            &Edit::Add(name.into(), name.into()),
            previous,
        )
    };
    let first = entry(1, "a", peer.origin());
    let second = entry(2, "b", first.chain);
    let run = Request {
        base: 0,
        ack: 0,
        entries: vec![first, second],
    }
    .encode(peer);
    assert_eq!(
        doors.respond_at(&run, Turn::BetweenDecisions(1)),
        Err(ServerError::Interrupted)
    );
    let read = Request {
        base: 0,
        ack: 0,
        entries: vec![],
    }
    .encode(peer);
    let (_, reply) = Reply::decode(&doors.respond(&read).unwrap()).unwrap();
    assert_eq!((reply.cut, reply.frontier), (1, 1));
    drop(doors);
    label(None);
}
