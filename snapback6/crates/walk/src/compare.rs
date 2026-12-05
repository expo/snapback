//! A second judge of the server's door, fed what the walk's doors saw.
//!
//! When `CMP1_OUT` names a file, every world records its server doors in judge B's terms
//! (`notes-server-judge-b`, written from `WIRE.md` alone) and appends one JSON line per
//! history: its exchanges, judge B's first refusal, the reference's first refusal at a door,
//! and what each judge did in the exchange after each stop. Unset, nothing is recorded and
//! the walk runs as before. Nothing here changes what either judge decides.

pub(crate) mod transcript;

use crate::{
    doors::{Doors, Stops},
    world::{INCARNATION, INSTALLATION, SECOND_INSTALLATION},
};
use notes_reference::{
    Edit, ServerError, Turn,
    wire::{Entry, Reply, Request},
};
use notes_server_judge_b::{Judge, OtherSeen, Refusal, Seen};
use serde_json::{Value, json};
use std::{
    cell::RefCell,
    fs::{File, OpenOptions},
    io::Write,
    rc::Rc,
    sync::{Mutex, OnceLock},
};

fn out() -> Option<&'static Mutex<File>> {
    static OUT: OnceLock<Option<Mutex<File>>> = OnceLock::new();
    OUT.get_or_init(|| {
        let path = std::env::var_os("CMP1_OUT")?;
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .expect("CMP1_OUT must be writable");
        Some(Mutex::new(file))
    })
    .as_ref()
}

thread_local! {
    /// The history the current thread is replaying, set by `trace::replay`.
    static LABEL: RefCell<Option<Value>> = const { RefCell::new(None) };
}

pub(crate) fn label(value: Option<Value>) {
    LABEL.with(|label| *label.borrow_mut() = value);
}

pub(crate) type Shared = Option<Rc<RefCell<Ledger>>>;

/// One history's record: judge B, fed as the doors are used, and both judges' verdicts.
pub(crate) struct Ledger {
    judge: Judge,
    exchanges: usize,
    requests: usize,
    others: usize,
    restarts: usize,
    stops: usize,
    /// Door results judge B's interface cannot express, and how they were fed.
    inexpressible: Vec<String>,
    /// The latest exchange, described for the table.
    last: String,
    /// Judge B's verdict on the latest exchange (`None` once it has refused earlier).
    last_b: Option<Result<(), String>>,
    b_first: Option<(usize, String, String)>,
    reference_first: Option<(usize, String, String)>,
    /// The turn of the latest stop, until the next exchange.
    after_stop: Option<String>,
    /// Per stop: the turn, the next exchange, judge B's verdict and the reference's.
    follows: Vec<(String, String, Option<String>, Option<String>)>,
    /// The world's client and server switches.
    switches: String,
    emitted: bool,
}

pub(crate) fn ledger(switches: String) -> Shared {
    out()?;
    let mut judge = Judge::new(INCARNATION);
    judge.register(INSTALLATION);
    judge.register(SECOND_INSTALLATION);
    Some(Rc::new(RefCell::new(Ledger {
        judge,
        exchanges: 0,
        requests: 0,
        others: 0,
        restarts: 0,
        stops: 0,
        inexpressible: vec![],
        last: String::new(),
        last_b: None,
        b_first: None,
        reference_first: None,
        after_stop: None,
        follows: vec![],
        switches,
        emitted: false,
    })))
}

/// The reference's verdict on the exchange the doors just recorded.
pub(crate) fn reference<T>(shared: &Shared, judged: &Result<T, String>) {
    let Some(ledger) = shared else { return };
    let mut ledger = ledger.borrow_mut();
    let ledger = &mut *ledger;
    let verdict = judged.as_ref().err().cloned();
    if let Some(follow) = ledger.follows.last_mut()
        && follow.3.is_none()
        && follow.1 == ledger.last
    {
        follow.3 = Some(verdict.clone().unwrap_or_else(|| "ok".into()));
    }
    if let Some(why) = verdict
        && ledger.reference_first.is_none()
    {
        let at = ledger.exchanges;
        let last = ledger.last.clone();
        ledger.reference_first = Some((at, why, last));
    }
}

fn turn_name(turn: &Turn) -> String {
    match turn {
        Turn::OtherBeforeSnapshot(_) => "OtherBeforeSnapshot".into(),
        other => format!("{other:?}"),
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn describe_request(bytes: &[u8]) -> String {
    match Request::decode(bytes) {
        Ok((peer, request)) => format!(
            "req inst={:02x} inc={} base={} ack={} run={:?} ops={:?}",
            peer.1[0],
            peer.0,
            request.base,
            request.ack,
            request
                .entries
                .iter()
                .map(|entry| entry.number)
                .collect::<Vec<_>>(),
            request
                .entries
                .iter()
                .map(|entry| entry
                    .edit()
                    .map_or_else(|| format!("raw:{}", hex(&entry.operation)), short_edit))
                .collect::<Vec<_>>()
        ),
        Err(why) => format!("req undecodable ({why}) len={}", bytes.len()),
    }
}

fn short(text: &str) -> String {
    if text.len() > 12 {
        {
            let mut end = 8;
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            format!("{}..({}B)", &text[..end], text.len())
        }
    } else {
        text.to_owned()
    }
}

fn short_edit(edit: Edit) -> String {
    match edit {
        Edit::Add(id, title) => format!("add {} {:?}", short(&id), short(&title)),
        Edit::Replace(id, title) => format!("replace {} {:?}", short(&id), short(&title)),
        Edit::Remove(id) => format!("remove {}", short(&id)),
        Edit::Append(id, text) => format!("append {} {:?}", short(&id), short(&text)),
    }
}

fn describe_reply(bytes: &[u8]) -> String {
    match Reply::decode(bytes) {
        Ok((_, reply)) => format!(
            "resp tag={} base={} cut={} frontier={} outcomes={:?} images={:?}",
            reply.tag,
            reply.base,
            reply.cut,
            reply.frontier,
            reply.outcomes,
            reply
                .images
                .iter()
                .map(|(id, row)| format!(
                    "{}{}",
                    short(id),
                    row.as_ref().map_or_else(
                        || "=gone".into(),
                        |row| format!("={:?}/{:?}", short(&row.title), short(&row.body))
                    )
                ))
                .collect::<Vec<_>>()
        ),
        Err(why) => format!("resp undecodable ({why})"),
    }
}

/// The operation bytes of an edit, by the reference's packet code.
fn operation(edit: &Edit) -> Vec<u8> {
    Entry::new(0, [0; 16], edit, [0; 32]).operation
}

impl Ledger {
    fn begin(&mut self, description: String) {
        self.exchanges += 1;
        if let Some(turn) = self.after_stop.take() {
            self.follows.push((turn, description.clone(), None, None));
        }
        self.last = description;
    }

    fn judged(&mut self, verdict: Option<Result<(), String>>) {
        if let Some(follow) = self.follows.last_mut()
            && follow.1 == self.last
            && follow.2.is_none()
        {
            follow.2 = Some(match &verdict {
                Some(Ok(())) => "ok".into(),
                Some(Err(why)) => why.clone(),
                None => "(judge B refused earlier)".into(),
            });
        }
        if let Some(Err(why)) = &verdict
            && self.b_first.is_none()
        {
            self.b_first = Some((self.exchanges, why.clone(), self.last.clone()));
        }
        self.last_b = verdict;
    }

    fn live(&self) -> bool {
        self.b_first.is_none()
    }

    fn request(&mut self, bytes: &[u8], turn: &Turn, result: &Result<Vec<u8>, ServerError>) {
        self.requests += 1;
        if let Turn::OtherBeforeSnapshot(edit) = turn {
            // The walk can place another writer's change inside a request exchange; judge
            // B's interface has no such event. Fed as an other-writer change whose outcome
            // nobody saw, before the request.
            self.inexpressible
                .push("other writer inside a request exchange".into());
            if self.live() {
                let verdict = self.judge.other(&operation(edit), OtherSeen::Stopped);
                if verdict.is_err() {
                    self.begin(format!("(inside) other {}", short_edit(edit.clone())));
                    self.judged(Some(verdict));
                }
            }
        }
        let seen = match result {
            Ok(reply) => Seen::Response(reply),
            Err(ServerError::InvalidPacket) => Seen::Refused(Refusal::PacketError),
            Err(ServerError::WrongPeer) => Seen::Refused(Refusal::WrongPeer),
            Err(ServerError::WrongBase) => Seen::Refused(Refusal::WrongBase),
            Err(ServerError::TooManyChanges) => Seen::Refused(Refusal::TooManyChanges),
            Err(ServerError::Interrupted) => Seen::Stopped,
            Err(other) => {
                self.inexpressible
                    .push(format!("request answered {other:?}"));
                Seen::Stopped
            }
        };
        let answer = match result {
            Ok(reply) => describe_reply(reply),
            Err(error) => format!("{error:?}"),
        };
        self.begin(format!(
            "{} [{}] -> {answer}",
            describe_request(bytes),
            turn_name(turn)
        ));
        if seen == Seen::Stopped {
            self.stops += 1;
            self.after_stop = Some(turn_name(turn));
        }
        let verdict = self.live().then(|| self.judge.request(bytes, seen));
        self.judged(verdict);
    }

    fn other(&mut self, edit: &Edit, result: &Result<(), ServerError>) {
        self.others += 1;
        let seen = match result {
            Ok(()) => OtherSeen::Done,
            Err(ServerError::InvalidPacket) => OtherSeen::PacketError,
            Err(ServerError::OtherWriterRefused(reason)) => OtherSeen::Refused(*reason),
            Err(ServerError::Interrupted) => OtherSeen::Stopped,
            Err(other) => {
                self.inexpressible.push(format!("other answered {other:?}"));
                OtherSeen::Stopped
            }
        };
        self.begin(format!("other {} -> {result:?}", short_edit(edit.clone())));
        let verdict = self
            .live()
            .then(|| self.judge.other(&operation(edit), seen));
        self.judged(verdict);
    }

    fn restart(&mut self) {
        self.restarts += 1;
        self.judge.restart();
    }

    /// Appends this history's line, once.
    pub(crate) fn emit(&mut self, result: Option<&str>) {
        if self.emitted {
            return;
        }
        self.emitted = true;
        let Some(out) = out() else { return };
        let label = LABEL.with(|label| label.borrow().clone());
        let line = json!({
            "test": std::thread::current().name().unwrap_or("?"),
            "label": label,
            "switches": self.switches,
            "result": result,
            "exchanges": self.exchanges,
            "requests": self.requests,
            "others": self.others,
            "restarts": self.restarts,
            "stops": self.stops,
            "inexpressible": self.inexpressible,
            "b": self.b_first,
            "reference": self.reference_first,
            "follows": self.follows,
        });
        let mut file = out.lock().unwrap_or_else(|poison| poison.into_inner());
        writeln!(file, "{line}").expect("CMP1_OUT write");
    }
}

impl Drop for Ledger {
    fn drop(&mut self) {
        self.emit(None);
    }
}

/// The walk's server, with every door use recorded in judge B's terms.
pub(crate) struct Recorded {
    pub inner: Box<dyn Doors>,
    pub ledger: Shared,
    pub transcript: Option<transcript::Transcript>,
}

impl Doors for Recorded {
    fn respond(&mut self, request: &[u8]) -> Result<Vec<u8>, ServerError> {
        let result = self.inner.respond(request);
        if let Some(transcript) = &mut self.transcript {
            transcript.request(request, &Turn::Complete, &result);
        }
        if let Some(ledger) = &self.ledger {
            ledger
                .borrow_mut()
                .request(request, &Turn::Complete, &result);
        }
        result
    }

    fn other(&mut self, edit: &Edit) -> Result<(), ServerError> {
        let result = self.inner.other(edit);
        if let Some(transcript) = &mut self.transcript {
            transcript.other(edit, &result);
        }
        if let Some(ledger) = &self.ledger {
            ledger.borrow_mut().other(edit, &result);
        }
        result
    }

    fn restart(&mut self) {
        self.inner.restart();
        if let Some(transcript) = &mut self.transcript {
            transcript.restart();
        }
        if let Some(ledger) = &self.ledger {
            ledger.borrow_mut().restart();
        }
    }

    fn stops(&mut self) -> Option<&mut dyn Stops> {
        self.inner.stops()?;
        Some(self)
    }
}

impl Stops for Recorded {
    fn respond_at(&mut self, request: &[u8], turn: Turn) -> Result<Vec<u8>, ServerError> {
        let result = self
            .inner
            .stops()
            .expect("checked by stops()")
            .respond_at(request, turn.clone());
        if let Some(transcript) = &mut self.transcript {
            transcript.request(request, &turn, &result);
        }
        if let Some(ledger) = &self.ledger {
            ledger.borrow_mut().request(request, &turn, &result);
        }
        result
    }
}

#[test]
fn records_an_honest_exchange_in_judge_b_terms() {
    // The recorder feeds judge B the same bytes the reference saw. Run without `CMP1_OUT`,
    // so this checks only that recording leaves the walk's verdicts as they were.
    let mut world = crate::world::World::new(crate::host::Kind::Memory, Default::default())
        .expect("world opens");
    for event in [
        crate::events::Event::Other(0),
        crate::events::Event::Send,
        crate::events::Event::Request(0),
        crate::events::Event::Response(0),
    ] {
        world.event(event).expect("honest exchange");
    }
}

enum Call {
    Respond(Vec<u8>),
    RespondAt(Vec<u8>, Turn),
    Other(Edit),
    Restart,
}

/// A server whose stopped exchanges leave nothing behind: on a stop it is rebuilt from
/// every completed door call, so a stopped exchange decided nothing and stored no
/// acknowledgement. `WIRE.md` promises no atomicity either way (judge B's UNDECIDED 1);
/// this is one of the servers it allows if it allows any prefix.
struct Atomic {
    server: crate::stub::Server,
    log: Vec<Call>,
}

impl Atomic {
    fn fresh() -> crate::stub::Server {
        let mut server = crate::stub::Server::new(INCARNATION, INSTALLATION);
        server.register_installation(SECOND_INSTALLATION);
        server
    }

    fn new() -> Self {
        Self {
            server: Self::fresh(),
            log: vec![],
        }
    }

    fn rebuild(&mut self) {
        let mut server = Self::fresh();
        for call in &self.log {
            match call {
                Call::Respond(bytes) => drop(Doors::respond(&mut server, bytes)),
                Call::RespondAt(bytes, turn) => drop(
                    Doors::stops(&mut server)
                        .expect("the stub stops")
                        .respond_at(bytes, turn.clone()),
                ),
                Call::Other(edit) => drop(Doors::other(&mut server, edit)),
                Call::Restart => Doors::restart(&mut server),
            }
        }
        self.server = server;
    }
}

impl Doors for Atomic {
    fn respond(&mut self, request: &[u8]) -> Result<Vec<u8>, ServerError> {
        self.log.push(Call::Respond(request.to_vec()));
        Doors::respond(&mut self.server, request)
    }

    fn other(&mut self, edit: &Edit) -> Result<(), ServerError> {
        self.log.push(Call::Other(edit.clone()));
        Doors::other(&mut self.server, edit)
    }

    fn restart(&mut self) {
        self.log.push(Call::Restart);
        Doors::restart(&mut self.server);
    }

    fn stops(&mut self) -> Option<&mut dyn Stops> {
        Some(self)
    }
}

impl Stops for Atomic {
    fn respond_at(&mut self, request: &[u8], turn: Turn) -> Result<Vec<u8>, ServerError> {
        let result = Doors::stops(&mut self.server)
            .expect("the stub stops")
            .respond_at(request, turn.clone());
        if result == Err(ServerError::Interrupted) {
            self.rebuild();
        } else {
            self.log.push(Call::RespondAt(request.to_vec(), turn));
        }
        result
    }
}

/// Every stopped exchange atomic: the same histories, a server the text also allows.
#[test]
#[ignore = "judge comparison: set CMP1_OUT"]
fn atomic_stops() {
    use crate::{
        generator::{boundary_inputs, generated},
        host::Kind,
        trace::encode,
        world::World,
    };
    let walks = (0..64).map(|seed| (seed, generated(seed, 66)));
    let packets = boundary_inputs()
        .into_iter()
        .enumerate()
        .map(|(index, history)| (10_000 + index as u64, history));
    for (seed, history) in walks.chain(packets) {
        label(Some(json!({
            "seed": seed, "kind": "memory", "client": "None", "server": "Atomic",
            "history": encode(&history), "depth": history.len(),
        })));
        let mut world =
            World::with_server(Kind::Memory, Default::default(), Box::new(Atomic::new()))
                .expect("world opens");
        let judges = world.judges.clone();
        let mut result = Ok(());
        for event in &history {
            result = world.event(*event);
            if result.is_err() {
                break;
            }
        }
        let unjudged = history.iter().any(|event| {
            matches!(
                event,
                crate::events::Event::RequestVariant(_) | crate::events::Event::Envelope(_)
            )
        });
        if result.is_ok() && !world.forged && !unjudged {
            result = world.drain(|_| {});
        }
        if let Some(judges) = judges {
            judges
                .borrow_mut()
                .emit(result.as_ref().err().map(String::as_str));
        }
        label(None);
    }
}
