//! Whole server-door histories for the SQLite comparison.
use super::{LABEL, hex, operation, turn_name};
use crate::world::{INCARNATION, INSTALLATION, SECOND_INSTALLATION};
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
        }
        self.events.push(event);
    }

    pub(super) fn other(&mut self, edit: &Edit, result: &Result<(), ServerError>) {
        self.events.push(json!({
            "door": "other",
            "bytes": hex(&operation(edit)),
            "answer": answer(result, |_| json!("done")),
        }));
    }

    pub(super) fn restart(&mut self) {
        self.events.push(json!({ "door": "restart" }));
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
            "events": self.events,
        });
        let mut output = self.output.lock().unwrap_or_else(|err| err.into_inner());
        serde_json::to_writer(&mut *output, &line).expect("EQ1_OUT write");
        writeln!(output).expect("EQ1_OUT newline");
        output.flush().expect("EQ1_OUT flush");
    }
}
