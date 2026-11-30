use crate::{
    Client, Handle,
    client::{Faults as ClientFaults, with_fault},
    doors::{Doors, Plain},
    events::{Event, trigger},
    host::{Host, Kind, Probe},
    stub::{Faults as ServerFaults, Server},
};
use notes_reference::{Action, Edit, Model, WriteId};
use std::collections::BTreeSet;

mod actions;
mod cuts;
mod observations;
mod secondary;
mod stimulus;
mod transport;

use observations::client_error;
use transport::{Packet, Queue};

pub(crate) const INCARNATION: u64 = 7;
pub(crate) const INSTALLATION: [u8; 16] = [45; 16];
pub(crate) const SECOND_INSTALLATION: [u8; 16] = [46; 16];

pub type Check<T = ()> = Result<T, String>;

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Faults {
    pub client: ClientFaults,
    pub server: ServerFaults,
}

pub(crate) struct World {
    kind: Kind,
    faults: Faults,
    owner: Option<Client<Probe>>,
    second: Option<secondary::Secondary>,
    server: Box<dyn Doors>,
    pub(crate) judges: crate::compare::Shared,
    model: Model,
    pub host: Host,
    grant: u64,
    step: u64,
    power: bool,
    handles: Vec<Handle>,
    drafts: BTreeSet<String>,
    last_note: Option<String>,
    last_explicit: Option<(WriteId, Action)>,
    requests: Queue,
    responses: Queue,
    archived: Vec<Packet>,
    last_response: Option<Packet>,
    previously_accepted: BTreeSet<(u64, WriteId)>,
    reverted: BTreeSet<(u64, WriteId)>,
    pub reaccepted: usize,
    pub refused_rebase_cuts: usize,
    pub unoffered: usize,
    save_sides: Option<(String, u64)>,
    pub saved_images: usize,
    last_installed: bool,
    pub forged: bool,
    refused_rebase: Option<u64>,
    fence_probed: bool,
}

impl World {
    pub fn new(kind: Kind, faults: Faults) -> Check<Self> {
        let mut server = Server::with_faults(INCARNATION, INSTALLATION, faults.server);
        server.register_installation(SECOND_INSTALLATION);
        let transcript = (faults.client == ClientFaults::None
            && faults.server == ServerFaults::None)
            .then(|| crate::compare::transcript::Transcript::new(false))
            .flatten();
        Self::with_recording(kind, faults, Box::new(server), transcript)
    }

    pub fn plain(kind: Kind) -> Check<Self> {
        let mut server = Server::new(INCARNATION, INSTALLATION);
        server.register_installation(SECOND_INSTALLATION);
        Self::with_recording(
            kind,
            Faults::default(),
            Box::new(Plain(server)),
            crate::compare::transcript::Transcript::new(true),
        )
    }

    pub fn with_server(kind: Kind, faults: Faults, server: Box<dyn Doors>) -> Check<Self> {
        Self::with_recording(kind, faults, server, None)
    }

    fn with_recording(
        kind: Kind,
        faults: Faults,
        mut server: Box<dyn Doors>,
        transcript: Option<crate::compare::transcript::Transcript>,
    ) -> Check<Self> {
        let judges = crate::compare::ledger(format!(
            "{:?}/{:?}{}",
            faults.client,
            faults.server,
            if server.stops().is_some() {
                ""
            } else {
                "/doors-only"
            }
        ));
        let server = Box::new(crate::compare::Recorded {
            inner: server,
            ledger: judges.clone(),
            transcript,
        });
        let mut world = Self {
            judges,
            kind,
            faults,
            owner: None,
            second: None,
            server,
            model: Model::new(INCARNATION, INSTALLATION),
            host: Host::new(kind),
            grant: 0,
            step: 0,
            power: false,
            handles: vec![],
            drafts: BTreeSet::from(["a".to_owned(), "b".to_owned()]),
            last_note: None,
            last_explicit: None,
            requests: Queue::default(),
            responses: Queue::default(),
            archived: vec![],
            last_response: None,
            previously_accepted: BTreeSet::new(),
            reverted: BTreeSet::new(),
            reaccepted: 0,
            refused_rebase_cuts: 0,
            unoffered: 0,
            save_sides: None,
            saved_images: 0,
            last_installed: false,
            forged: false,
            refused_rebase: None,
            fence_probed: false,
        };
        world.model.register_installation(SECOND_INSTALLATION);
        world.open(false)?;
        world.observe()?;
        Ok(world)
    }

    pub fn event(&mut self, event: Event) -> Check {
        with_fault(self.faults.client, || self.step_event(event))
    }

    fn step_event(&mut self, event: Event) -> Check {
        self.step += 1;
        self.host.begin(self.step);
        match event {
            Event::Kill => self.kill(),
            Event::Reopen | Event::ReopenDurable => self.open(event == Event::ReopenDurable)?,
            Event::Certify => self.certify()?,
            Event::Power(selection) if self.kind == Kind::Native => {
                self.kill();
                self.cut(selection)?;
            }
            Event::Send | Event::FinalAck if self.owner.is_some() => {
                self.send(event == Event::FinalAck)?
            }
            Event::Request(arg) => {
                if let Some(packet) = self.requests.event(arg) {
                    self.deliver_request(&packet, arg / 8)?;
                }
            }
            Event::Response(arg) if arg % 8 == 6 => self.corrupt_response(arg / 8),
            Event::Response(arg) => {
                if self.owner.is_some()
                    && let Some(packet) = self.responses.event(arg % 8)
                {
                    self.deliver_response(&packet)?;
                }
            }
            Event::Replay(arg) => self.replay_packet(arg),
            Event::Other(arg) => {
                let edit = self.other_edit(arg);
                self.other(&edit)?;
            }
            Event::NamedOther(arg) => {
                self.other(&Edit::Add(format!("row-{arg:03}"), "note".into()))?;
            }
            Event::RestartServer => self.server.restart(),
            Event::RequestVariant(arg) => self.offer_request(arg)?,
            Event::ResponseVariant(arg) if self.owner.is_some() => self.offer_reply(arg)?,
            Event::Envelope(arg) => self.offer_envelope(arg)?,
            Event::Boundary(arg) if self.owner.is_some() => self.boundary(arg)?,
            Event::Second(arg) => self.second(arg)?,
            Event::Add(arg) if self.owner.is_some() => {
                self.action(Self::write_id(arg), Action::Add(actions::title(arg)))?
            }
            Event::Replace(arg) if self.owner.is_some() => self.action(
                Self::write_id(arg),
                Action::Edit(Edit::Replace(self.note(arg), actions::title(arg))),
            )?,
            Event::Remove(arg) if self.owner.is_some() => {
                self.action(
                    Self::write_id(arg),
                    Action::Edit(Edit::Remove(self.note(arg))),
                )?;
            }
            Event::Append(arg) if self.owner.is_some() => {
                self.action(
                    Self::write_id(arg),
                    Action::Edit(Edit::Append(self.note(arg), actions::text(arg))),
                )?;
            }
            Event::Type(arg) if self.owner.is_some() => {
                self.action(None, Action::Type(self.note(arg), actions::text(arg)))?;
            }
            Event::Save(arg) if self.owner.is_some() => {
                self.action(None, Action::Save(self.note(arg)))?
            }
            Event::Dismiss(arg) if self.owner.is_some() && !self.handles.is_empty() => {
                let handle = self.handles[usize::from(arg) % self.handles.len()];
                self.dismiss(handle)?;
            }
            Event::Retry if self.owner.is_some() => {
                if let Some((id, action)) = self.last_explicit.clone() {
                    self.action(Some(id), action)?;
                }
            }
            _ => {}
        }
        self.observe()?;
        self.process_stop()?;
        self.host.flush_trace();
        if let Event::Arm(arg) = event
            && let Some(trigger) = trigger(arg, self.kind == Kind::Native)
        {
            self.host.arm(trigger);
        }
        Ok(())
    }

    fn kill(&mut self) {
        self.owner = None;
    }

    fn cut(&mut self, selection: u8) -> Check {
        self.host.power_cut(selection);
        self.recover_cut()
    }

    fn process_stop(&mut self) -> Check {
        if self.host.power_pending() {
            self.kill();
            self.host.stop();
            self.recover_cut()?;
        } else if self.host.stopped() {
            self.host.stop();
        }
        Ok(())
    }

    fn recover_cut(&mut self) -> Check {
        self.power = true;
        let rebased = self.refused_rebase.take();
        let next_fault = self.host.pause();
        self.open(false)?;
        if self.owner.is_none() {
            return Err("power-cut image did not reopen".into());
        }
        self.observe()?;
        self.host.cuts_opened += 1;
        if rebased == Some(self.model.live_cut()) && self.model.pending_count() == 1 {
            self.refused_rebase_cuts += 1;
        }
        if let Some(trigger) = next_fault {
            self.host.arm(trigger);
        }
        Ok(())
    }

    fn open(&mut self, known_durable: bool) -> Check {
        if self.owner.is_some() && !self.model.fenced() {
            return Ok(());
        }
        self.kill();
        let (probe, stamp) = match self.host.open() {
            Ok(answer) => answer,
            Err(error) => {
                let trace = self.host.take_record();
                return self.model.reopen(
                    0,
                    self.power,
                    false,
                    &trace,
                    Err(client_error(crate::Error::Store(error))),
                    Some(notes_reference::OpenFault::Directory),
                );
            }
        };
        self.grant += 1;
        let stable = self.kind == Kind::Native || (self.kind == Kind::Memory && known_durable);
        let client = with_fault(self.faults.client, || {
            Client::open(probe, INSTALLATION, INCARNATION, self.grant)
        });
        let trace = self.host.take_record();
        let stamp = match (&self.save_sides, &client) {
            (Some((note, after)), Ok(client)) => {
                let saved = matches!(client.draft(note), Ok(None));
                self.host.take_record();
                self.saved_images += usize::from(saved);
                if saved { *after } else { stamp }
            }
            _ => stamp,
        };
        self.model.reopen(
            stamp,
            self.power,
            stable,
            &trace,
            client
                .as_ref()
                .map(|_| ())
                .map_err(observations::borrow_error),
            trace.open_fault,
        )?;
        let Ok(client) = client else {
            return Ok(());
        };
        self.host.opened_image();
        self.power = false;
        self.owner = Some(client);
        self.fence_probed = false;
        if !self.model.certified() {
            self.probe_fence()?;
        }
        Ok(())
    }

    fn certify(&mut self) -> Check {
        if let Some(client) = self.owner.as_mut() {
            let actual = client.certify().map_err(client_error);
            self.model.certify(&self.host.take_record(), actual)?;
        }
        Ok(())
    }

    fn other(&mut self, edit: &Edit) -> Check {
        let judged = self.model.other(edit, || self.server.other(edit));
        crate::compare::reference(&self.judges, &judged);
        judged
    }

    pub fn blocked(&self) -> bool {
        self.model.blocked()
    }

    pub fn drain(&mut self, mut record: impl FnMut(Event)) -> Check {
        self.host.disarm();
        self.draining(&mut record, Event::Reopen)?;
        if self.owner.is_none() {
            return Err("drain could not reopen the client".into());
        }
        self.draining(&mut record, Event::Certify)?;
        for (request, ready) in [(true, true), (true, false), (false, true), (false, false)] {
            let arg = if ready { 0 } else { 4 };
            let event = if request {
                Event::Request(arg)
            } else {
                Event::Response(arg)
            };
            while {
                let queue = if request {
                    &self.requests
                } else {
                    &self.responses
                };
                !(if ready { &queue.ready } else { &queue.late }).is_empty()
            } {
                self.draining(&mut record, event)?;
            }
        }
        let limit = self.model.pending_count() + 2;
        let mut bounded = false;
        for _ in 0..limit {
            if self.model.settled() {
                break;
            }
            let before = (self.model.pending_count(), self.model.live_cut());
            self.exchange(&mut record, Event::Send)?;
            if self.model.blocked() {
                bounded = true;
                break;
            }
            let after = (self.model.pending_count(), self.model.live_cut());
            if after.0 >= before.0 && after.1 <= before.1 {
                return Err(format!("drain made no progress at pending/cut {before:?}"));
            }
        }
        if !bounded {
            self.model.quiet()?;
            if self.model.needs_final_ack() {
                self.draining(&mut record, Event::Certify)?;
            }
            self.exchange(&mut record, Event::FinalAck)?;
            self.model.quiet()?;
        }
        self.draining(&mut record, Event::Kill)?;
        self.draining(&mut record, Event::Reopen)?;
        if self.owner.is_none() {
            return Err("drain could not reopen the client".into());
        }
        self.draining(&mut record, Event::Certify)?;
        if !bounded {
            self.model.quiet()?;
        }
        Ok(())
    }

    fn exchange(&mut self, record: &mut impl FnMut(Event), send: Event) -> Check {
        for event in [send, Event::Request(0), Event::Response(0)] {
            self.draining(record, event)?;
        }
        Ok(())
    }

    fn draining(&mut self, record: &mut impl FnMut(Event), event: Event) -> Check {
        record(event);
        self.event(event)
    }
}
