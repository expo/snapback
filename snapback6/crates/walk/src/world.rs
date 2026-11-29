use crate::{
    Admission, Candidate, Client, Handle, Op,
    client::Faults as ClientFaults,
    events::{Event, trigger},
    host::{Host, Kind, Probe},
    stub::{Faults as ServerFaults, Server, Turn as ServerTurn},
    wire,
};
use notes_reference::{Action, Commit, Edit, Model, Turn};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

mod observations;

const PEER: u64 = 7;
const INSTALLATION: [u8; 16] = [45; 16];
const NOTES: [&str; 2] = ["a", "b"];

pub type Check<T = ()> = Result<T, String>;

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Faults {
    pub client: ClientFaults,
    pub server: ServerFaults,
}

type Packet = Vec<u8>;

#[derive(Default)]
struct Queue {
    ready: VecDeque<Packet>,
    late: VecDeque<Packet>,
}

impl Queue {
    fn event(&mut self, arg: u8) -> Option<Packet> {
        match (arg % 8) % 6 {
            0 => self.ready.pop_front(),
            1 => {
                self.ready.pop_front();
                None
            }
            2 => {
                let copy = self.ready.front()?.clone();
                self.ready.push_back(copy);
                None
            }
            3 => {
                let packet = self.ready.pop_front()?;
                self.late.push_back(packet);
                None
            }
            4 => self.late.pop_front(),
            _ => self.ready.pop_back(),
        }
    }
}

#[derive(Clone, Copy)]
enum AppHandle {
    Saved(Handle),
    Unknown,
    NotSaved,
}

pub(crate) struct World {
    kind: Kind,
    faults: Faults,
    owner: Option<Client<Probe>>,
    server: Server,
    model: Model,
    pub host: Host,
    grant: u64,
    step: u64,
    power: bool,
    recovery: Option<(u64, Candidate)>,
    handles: BTreeMap<u64, AppHandle>,
    requests: Queue,
    responses: Queue,
    archived: Vec<Packet>,
    previously_accepted: BTreeSet<u64>,
    reverted: BTreeSet<u64>,
    pub reaccepted: usize,
}

impl World {
    pub fn new(kind: Kind, faults: Faults) -> Check<Self> {
        let mut world = Self {
            kind,
            faults,
            owner: None,
            server: Server::with_faults(PEER, INSTALLATION, faults.server),
            model: Model::new(PEER, INSTALLATION),
            host: Host::new(kind),
            grant: 0,
            step: 0,
            power: false,
            recovery: None,
            handles: BTreeMap::new(),
            requests: Queue::default(),
            responses: Queue::default(),
            archived: vec![],
            previously_accepted: BTreeSet::new(),
            reverted: BTreeSet::new(),
            reaccepted: 0,
        };
        world.open()?;
        world.observe()?;
        Ok(world)
    }

    pub fn event(&mut self, event: Event) -> Check {
        self.step += 1;
        self.host.begin(self.step);
        match event {
            Event::Kill => {
                self.owner = None;
            }
            Event::Reopen => self.open()?,
            Event::Certify => self.certify()?,
            Event::Power(selection) if self.kind == Kind::Native => {
                self.owner = None;
                self.host.power_cut(selection);
                self.power = true;
            }
            Event::Send if self.owner.is_some() => self.send()?,
            Event::Request(arg) => {
                if let Some(packet) = self.requests.event(arg) {
                    self.deliver_request(packet, arg / 8)?;
                }
            }
            Event::Response(arg) if arg % 8 == 6 => self.corrupt_response(),
            Event::Response(arg) => {
                if self.writable()
                    && let Some(packet) = self.responses.event(arg % 8)
                {
                    self.deliver_response(&packet)?;
                }
            }
            Event::Replay(arg) => self.replay_packet(arg),
            Event::Other(arg) => self.other(arg)?,
            Event::Add(arg) if self.writable() => self.action(arg, Action::Add(title(arg)))?,
            Event::Replace(arg) if self.writable() => self.action(
                arg,
                Action::Edit(Edit::Replace(note(arg).into(), title(arg))),
            )?,
            Event::Remove(arg) if self.writable() => {
                self.action(arg, Action::Edit(Edit::Remove(note(arg).into())))?
            }
            Event::Append(arg) if self.writable() => {
                self.action(arg, Action::Edit(Edit::Append(note(arg).into(), text(arg))))?
            }
            Event::Type(arg) if self.writable() => {
                self.action(arg, Action::Type(note(arg).into(), text(arg)))?
            }
            Event::Save(arg) if self.writable() => {
                self.action(arg, Action::Save(note(arg).into()))?
            }
            _ => {}
        }
        self.process_stop();
        self.observe()?;
        self.process_stop();
        self.host.flush_trace();
        if let Event::Arm(arg) = event
            && let Some(trigger) = trigger(arg, self.kind == Kind::Native)
        {
            self.host.arm(trigger);
        }
        Ok(())
    }

    fn writable(&self) -> bool {
        self.owner.is_some() && self.recovery.is_none()
    }

    fn open(&mut self) -> Check {
        if self.owner.is_some() {
            return Ok(());
        }
        let (probe, stamp) = match self.host.open() {
            Ok(answer) => answer,
            Err(_) if self.host.stopped() || self.host.refused() => return Ok(()),
            Err(error) => return Err(format!("host open failed: {error}")),
        };
        let candidate = self.recovery.map(|(_, candidate)| candidate);
        self.grant += 1;
        let client = Client::open_with_faults(
            probe,
            INSTALLATION,
            PEER,
            self.grant,
            candidate,
            self.faults.client,
        );
        match client {
            Ok(client) => {
                self.model.reopen(stamp, self.power)?;
                self.host.certified_image();
                self.power = false;
                self.owner = Some(client);
                Ok(())
            }
            Err(_) if self.host.stopped() || self.host.refused() => Ok(()),
            Err(error) => Err(format!("client open failed: {error:?}")),
        }
    }

    fn certify(&mut self) -> Check {
        let (Some(client), Some((attempt, _))) = (&mut self.owner, self.recovery) else {
            return Ok(());
        };
        client
            .certify_open()
            .map_err(|error| format!("certify: {error:?}"))?;
        let admission = client.recovered_admission();
        let handle = match admission {
            Some(Admission::Saved(handle)) => AppHandle::Saved(handle),
            Some(Admission::NotSaved) => AppHandle::NotSaved,
            _ => return Err(format!("certification did not resolve attempt {attempt}")),
        };
        self.handles.insert(attempt, handle);
        self.recovery = None;
        self.model.certify();
        Ok(())
    }

    fn process_stop(&mut self) {
        if self.host.stopped() {
            self.owner = None;
            self.power |= self.host.stop();
        }
    }

    fn other(&mut self, arg: u8) -> Check {
        let row = note(arg).into();
        let edit = match arg % 4 {
            0 => Edit::Add(row, "note".into()),
            1 => Edit::Append(row, text(arg)),
            2 => Edit::Replace(row, title(arg)),
            _ => Edit::Remove(row),
        };
        let expected = self.model.other(&edit);
        let actual = self.server.other(wire_edit(&edit)).is_ok();
        if actual != expected {
            return Err(format!("other writer verdict for {edit:?}"));
        }
        Ok(())
    }

    fn action(&mut self, arg: u8, action: Action) -> Check {
        let client = self.owner.as_mut().unwrap();
        let id = [arg; 16];
        let candidate = client
            .candidate(id)
            .map_err(|error| format!("candidate: {error:?}"))?;
        let actual = match &action {
            Action::Type(note, text) => client.type_draft(note, text).map(|()| None),
            Action::Add(title) => client
                .submit_with_write_id(
                    Op::Add {
                        title: title.clone(),
                    },
                    id,
                )
                .map(Some),
            Action::Edit(edit) => client.submit_with_write_id(op(edit), id).map(Some),
            Action::Save(note) => client.save_with_write_id(note, id).map(Some),
        };
        let (host, _) = self.host.result();
        let stamp = self.step;
        let host = if self.host.stopped() && host == Commit::NoCall {
            Commit::Lost {
                image: stamp,
                barrier: false,
            }
        } else if self.host.refused() && host == Commit::NoCall {
            Commit::Refused
        } else {
            host
        };
        let typing = matches!(action, Action::Type(..));
        self.model.action(stamp, id, action.clone(), host)?;
        if typing {
            if actual.is_ok() != matches!(host, Commit::Returned { .. }) {
                return Err(format!("typing result {actual:?} disagrees with {host:?}"));
            }
        } else {
            let got = actual.ok().flatten();
            self.model.check_admission(stamp, got.is_some(), host)?;
            let handle = if let Some(handle) = got {
                AppHandle::Saved(handle)
            } else if matches!(host, Commit::Lost { .. }) {
                self.recovery = Some((stamp, candidate));
                AppHandle::Unknown
            } else {
                AppHandle::NotSaved
            };
            self.handles.insert(stamp, handle);
        }
        Ok(())
    }

    fn send(&mut self) -> Check {
        let packet = self.owner.as_ref().unwrap().request();
        if self.recovery.is_some() {
            return if packet.is_ok() {
                Err("request sent before certification".into())
            } else {
                Ok(())
            };
        }
        if self.host.stopped() || self.host.refused() {
            return Ok(());
        }
        self.model.sent_request(packet.as_deref().ok())?;
        let packet = packet.unwrap();
        self.archived.push(packet.clone());
        self.requests.ready.push_back(packet);
        Ok(())
    }

    fn replay_packet(&mut self, arg: u8) {
        let variant = self
            .archived
            .iter()
            .rev()
            .filter_map(|bytes| request_variant(bytes, arg.is_multiple_of(4), arg % 4 == 1))
            .nth(usize::from(arg / 16));
        if let Some(packet) = variant {
            self.requests.ready.push_back(packet);
        }
    }

    fn deliver_request(&mut self, packet: Packet, stop: u8) -> Check {
        let (turn, site) = match stop % 6 {
            0 => (Turn::Complete, ServerTurn::Complete),
            1 => (
                Turn::BeforeAcknowledgement,
                ServerTurn::BeforeAcknowledgement,
            ),
            2 => (Turn::AfterAcknowledgement, ServerTurn::AfterAcknowledgement),
            3 => (Turn::AfterDecision, ServerTurn::AfterDecision),
            4 => (Turn::AfterSnapshot, ServerTurn::AfterSnapshot),
            _ => (Turn::BeforeExposure, ServerTurn::BeforeExposure),
        };
        if let Some(reply) = self.model.delivered_request(&packet, turn, || {
            if site == ServerTurn::Complete {
                self.server.respond(&packet).ok()
            } else {
                self.server.respond_at(&packet, site).ok()
            }
        })? {
            self.responses.ready.push_back(reply);
        }
        Ok(())
    }

    fn deliver_response(&mut self, packet: &[u8]) -> Check {
        let result = self.owner.as_mut().unwrap().install(packet);
        let (host, calls) = self.host.result();
        let host = if (self.host.stopped() || self.host.refused()) && host == Commit::NoCall {
            Commit::Refused
        } else {
            host
        };
        self.model.delivered_response(packet, host)?;
        if calls > 1 {
            return Err(format!("one install issued {calls} store commits"));
        }
        // Install's result does not select an expected view. It may refuse stale or
        // mismatched input; the decoded traffic and host boundary select the image.
        let _ = result;
        Ok(())
    }

    pub fn drain(&mut self, mut record: impl FnMut(Event)) -> Check {
        self.host.disarm();
        self.draining(&mut record, Event::Reopen)?;
        self.draining(&mut record, Event::Certify)?;
        while !self.requests.ready.is_empty() {
            self.draining(&mut record, Event::Request(0))?;
        }
        while !self.requests.late.is_empty() {
            self.draining(&mut record, Event::Request(4))?;
        }
        while !self.responses.ready.is_empty() {
            self.draining(&mut record, Event::Response(0))?;
        }
        while !self.responses.late.is_empty() {
            self.draining(&mut record, Event::Response(4))?;
        }
        for _ in 0..3 {
            for event in [Event::Send, Event::Request(0), Event::Response(0)] {
                self.draining(&mut record, event)?;
            }
        }
        self.model.quiet()
    }

    fn draining(&mut self, record: &mut impl FnMut(Event), event: Event) -> Check {
        record(event);
        self.event(event)
    }

    pub fn corrupt_response(&mut self) {
        if let Some(packet) = self.responses.ready.pop_front() {
            let mut packet = packet;
            packet[50] ^= 1;
            self.responses.ready.push_front(packet);
        }
    }
}

fn note(arg: u8) -> &'static str {
    NOTES[usize::from(usize::from(arg) % 8 == 7)]
}
fn text(arg: u8) -> String {
    if arg.is_multiple_of(19) {
        "é".repeat(128)
    } else {
        ['a', 'b', 'c', 'd'][usize::from(arg % 4)].into()
    }
}
fn title(arg: u8) -> String {
    if arg.is_multiple_of(7) {
        "é".repeat(33)
    } else {
        format!("title {arg}")
    }
}

fn wire_edit(edit: &Edit) -> wire::Edit {
    match edit {
        Edit::Add(id, title) => wire::Edit::Add {
            id: id.clone(),
            title: title.clone(),
        },
        Edit::Replace(id, title) => wire::Edit::Replace {
            id: id.clone(),
            title: title.clone(),
        },
        Edit::Remove(id) => wire::Edit::Remove { id: id.clone() },
        Edit::Append(id, text) => wire::Edit::Append {
            id: id.clone(),
            text: text.clone(),
        },
    }
}

fn op(edit: &Edit) -> Op {
    match edit {
        Edit::Add(_, title) => Op::Add {
            title: title.clone(),
        },
        Edit::Replace(id, title) => Op::Replace {
            id: id.clone(),
            title: title.clone(),
        },
        Edit::Remove(id) => Op::Remove { id: id.clone() },
        Edit::Append(id, text) => Op::Append {
            id: id.clone(),
            text: text.clone(),
        },
    }
}

// Change only the on-wire run or chain. The reference and stub both see the
// altered packet as a network input, independently of how it was produced.
fn request_variant(packet: &[u8], later_only: bool, wrong_chain: bool) -> Option<Vec<u8>> {
    let mut output = packet.to_vec();
    let count = u16::from_be_bytes(output[41..43].try_into().unwrap());
    if later_only {
        if count < 2 {
            return None;
        }
        let first_len = usize::from(u16::from_be_bytes(output[131..133].try_into().unwrap()));
        output.drain(43..133 + first_len);
        output[41..43].copy_from_slice(&(count - 1).to_be_bytes());
    }
    if wrong_chain {
        if count == 0 {
            return None;
        }
        output[99] ^= 1;
    }
    Some(output)
}
