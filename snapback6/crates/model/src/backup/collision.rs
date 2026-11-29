pub(crate) mod attached;

use super::{Event, PACKETS};
use crate::client::Disk;
use crate::data::{Action, Defect, Inputs, Mutation, Part, Scope, WriteId};
use crate::oracle::{History, Observation, ReadAt};
use crate::protocol::{Form, Token};
use crate::search::{Model, bounded};
use crate::server::{Answer, JoinReady, Reply, Response, Server, Submission};
use crate::store::{Commit, Durability, Store};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

const REUSED: WriteId = 7;

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct Replica {
    store: Store<Disk>,
    observation: Store<Observation>,
    saved: BTreeMap<WriteId, Action>,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct ImageRequest {
    epoch: u32,
    ack: u32,
    exact: BTreeSet<Token>,
    scope: Scope,
    behind: [Option<JoinReady>; 2],
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
enum Packet {
    Submit(usize, Vec<Submission>, Option<Arc<ImageRequest>>),
    Reply(usize, Reply),
    Sync(usize, Arc<Response>, ReadAt),
}

// Reuse the backup event alphabet, packet bound, and strict snapshot semantics.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct Collision {
    form: Form,
    defect: Defect,
    server: Server,
    history: History,
    replicas: [Option<Replica>; 2],
    backup: Option<Replica>,
    packets: Vec<Packet>,
    admissions: usize,
    booted: bool,
    exception: bool,
    compose_join: bool,
}

impl Collision {
    fn new(form: Form, defect: Defect, exception: bool) -> Self {
        let server = Server::new().with_form(form);
        let history = History::new(&server);
        let mut disk = Disk::new(&server);
        if form.shared() {
            disk = disk.use_shared_cut();
        }
        Self {
            form,
            defect,
            server,
            history,
            replicas: [
                Some(Replica {
                    store: Store::new(disk),
                    observation: Store::new(Observation::default()),
                    saved: BTreeMap::new(),
                }),
                None,
            ],
            backup: None,
            packets: vec![],
            admissions: 0,
            booted: false,
            exception,
            compose_join: false,
        }
    }

    fn image_request(&self, slot: usize) -> ImageRequest {
        let replica = self.replicas[slot].as_ref().unwrap();
        let durable = replica.store.durable();
        ImageRequest {
            epoch: durable.epoch,
            ack: durable.ack(self.defect),
            exact: durable.exact_acks(self.defect),
            scope: if self.compose_join {
                replica
                    .store
                    .current()
                    .attached_scope()
                    .unwrap_or(Scope::Both)
            } else {
                Scope::Both
            },
            behind: Part::BOTH.map(|part| durable.join_base(part)),
        }
    }

    fn capture_image(&mut self, slot: usize, request: &ImageRequest) -> Packet {
        self.server.acknowledge_exact(request.epoch, &request.exact);
        let mut response = self
            .server
            .sync(request.scope, request.epoch, request.ack, false);
        if self.compose_join {
            // This composition grants enough room for all of its changed keys.
            self.server
                .carry_join_tails(&mut response, request.behind, 32);
        }
        Packet::Sync(slot, Arc::new(response), self.history.last())
    }

    fn capture(&mut self, slot: usize) -> Packet {
        let request = self.image_request(slot);
        if self.form == Form::O2 {
            let run = self.replicas[slot]
                .as_ref()
                .unwrap()
                .store
                .current()
                .run(PACKETS, self.defect);
            self.submit_all(&run);
        }
        self.capture_image(slot, &request)
    }

    fn receive(&mut self, packet: Packet) {
        match packet {
            Packet::Sync(slot, response, read) => {
                let Some(replica) = &mut self.replicas[slot] else {
                    return;
                };
                let mut image = replica.store.current().clone();
                let installed = image.install(&response, self.defect);
                if &image == replica.store.current() {
                    return;
                }
                let mut observation = replica.observation.current().clone();
                for (part, installed) in installed.into_iter().enumerate() {
                    if installed {
                        observation.images[part] = read;
                    }
                }
                let class = if response.refusals.is_empty() {
                    Durability::Relaxed
                } else {
                    Durability::Strict
                };
                replica.store.commit(image, class, Commit::Known);
                replica
                    .observation
                    .commit(observation, class, Commit::Known);
            }
            Packet::Reply(slot, reply) => {
                if let Some(replica) = &mut self.replicas[slot]
                    && let Answer::Outcome(decision) = reply.answer
                {
                    let mut image = replica.store.current().clone();
                    image.install_reply(reply, decision, self.defect);
                    if &image != replica.store.current() {
                        replica
                            .store
                            .commit(image, Durability::Strict, Commit::Known);
                        replica.observation.maintenance_complete();
                    }
                }
            }
            Packet::Submit(..) => unreachable!(),
        }
    }

    fn admit(&mut self, slot: usize, part: Part) {
        let replica = self.replicas[slot].as_mut().unwrap();
        let mut image = replica.store.current().clone();
        let (id, mutation, tag) = if self.booted || !self.exception {
            let tag = slot as u8 + 1;
            (REUSED, Mutation::Send(part, tag), tag)
        } else {
            (1, Mutation::Increment(Part::A), 1)
        };
        let action = Action {
            number: image.next_number,
            id,
            mutation,
            pinned: Inputs {
                message_id: id,
                body_tag: tag,
                generation: 1,
            },
        };
        image.admit(action, self.defect);
        replica
            .store
            .commit(image, Durability::Strict, Commit::Known);
        replica.observation.maintenance_complete();
        replica.saved.insert(id, action);
        self.admissions += 1;
    }

    fn request(&self, slot: usize, disk: &Disk, number: u32) -> Packet {
        let image = self
            .compose_join
            .then(|| Arc::new(self.image_request(slot)));
        let run = self.request_run(disk, number);
        Packet::Submit(slot, run, image)
    }

    fn request_run(&self, disk: &Disk, number: u32) -> Vec<Submission> {
        if self.form == Form::O2 {
            disk.run(number as usize, self.defect)
        } else {
            vec![disk.packet(disk.intents[&number].action)]
        }
    }

    fn submit_all(&mut self, submissions: &[Submission]) -> Vec<Reply> {
        if self.form == Form::O2 {
            return self
                .server
                .submit_run(submissions, self.defect, |server, decision| {
                    self.history.record(server, Some(decision));
                })
                .replies;
        }
        let head = self.server.head();
        let reply = self.server.submit(submissions[0], self.defect);
        if self.server.head() != head {
            let Answer::Outcome(decision) = reply.answer else {
                unreachable!()
            };
            self.history.record(&self.server, Some(decision));
        }
        vec![reply]
    }

    fn submit(&mut self, index: usize) {
        let Packet::Submit(slot, submissions, image) = self.packets.remove(index) else {
            unreachable!()
        };
        let replies = self.submit_all(&submissions);
        if let Some(request) = image {
            let packet = self.capture_image(slot, &request);
            self.packets.push(packet);
        } else {
            for reply in replies {
                self.packets.push(Packet::Reply(slot, reply));
            }
        }
    }
}

impl Model for Collision {
    type Event = Event;

    fn events(&self) -> Vec<Event> {
        let mut events = vec![];
        if !self.booted {
            if self.backup.is_some() {
                events.extend([true, false].map(|keep_original| Event::Boot { keep_original }));
            } else if self.admissions == usize::from(self.exception) {
                events.push(Event::Snapshot);
            }
        }
        for (slot, replica) in self.replicas.iter().enumerate() {
            let Some(replica) = replica else { continue };
            let disk = replica.store.current();
            let admit = if self.booted {
                !replica.saved.contains_key(&REUSED)
            } else {
                self.exception && self.admissions == 0
            };
            if admit && self.admissions < 3 {
                events.extend(Part::BOTH.map(|part| Event::Admit(slot, part)));
            }
            if self.packets.len() < PACKETS {
                for (&number, intent) in &disk.intents {
                    if self.exception && intent.action.id != REUSED {
                        continue;
                    }
                    let packet = self.request(slot, disk, number);
                    if matches!(&packet, Packet::Submit(_, run, _) if run.is_empty()) {
                        continue;
                    }
                    if !self.packets.contains(&packet) {
                        events.push(Event::Offer(slot, number));
                    }
                }
                events.push(Event::SendSync(slot));
            }
            events.push(Event::Sync(slot));
            if disk != replica.store.durable() {
                events.push(Event::Barrier(slot));
            }
        }
        for (index, packet) in self.packets.iter().enumerate() {
            events.push(match packet {
                Packet::Submit(..) => Event::Submit(index),
                _ => Event::Receive(index),
            });
            events.push(Event::Lose(index));
            if self.packets.len() < PACKETS {
                events.push(Event::Duplicate(index));
            }
        }
        events
    }

    fn apply(&mut self, event: &Event) {
        match *event {
            Event::Snapshot => {
                let original = self.replicas[0].as_ref().unwrap();
                self.backup = Some(Replica {
                    store: Store::new(original.store.durable().clone()),
                    observation: Store::new(original.observation.durable().clone()),
                    saved: original.saved.clone(),
                });
            }
            Event::Boot { keep_original } => {
                self.replicas[1] = self.backup.take();
                self.booted = true;
                if !keep_original {
                    self.replicas[0] = None;
                }
            }
            Event::Admit(slot, part) => self.admit(slot, part),
            Event::Offer(slot, number) => {
                let disk = self.replicas[slot].as_ref().unwrap().store.current();
                self.packets.push(self.request(slot, disk, number));
            }
            Event::Submit(index) => self.submit(index),
            Event::Receive(index) => {
                let packet = self.packets.remove(index);
                self.receive(packet);
            }
            Event::Lose(index) => {
                self.packets.remove(index);
            }
            Event::Duplicate(index) => self.packets.push(self.packets[index].clone()),
            Event::Sync(slot) => {
                let packet = self.capture(slot);
                self.receive(packet);
            }
            Event::SendSync(slot) => {
                let packet = self.capture(slot);
                self.packets.push(packet);
            }
            Event::Barrier(slot) => {
                let replica = self.replicas[slot].as_mut().unwrap();
                replica.store.maintenance_complete();
                replica.observation.maintenance_complete();
            }
            Event::Recover(_) | Event::Rebase => unreachable!(),
        }
    }

    fn violation(&self, _: Option<(&Self, &Event)>) -> Option<String> {
        for (slot, replica) in self.replicas.iter().enumerate() {
            let Some(replica) = replica else { continue };
            let disk = replica.store.current();
            let observed = replica.observation.current();
            for action in replica.saved.values().copied() {
                if disk.intents.contains_key(&action.number) {
                    continue;
                }
                let needed = self.history.needed(action, self.form);
                if observed.images.into_iter().enumerate().any(|(part, read)| {
                    needed[part] && self.history.decision_at(action, read, self.form).is_none()
                }) {
                    return Some(format!(
                        "Reused id: replica {slot} retired its {:?} for id {} without that submission's decision",
                        action.mutation, action.id
                    ));
                }
            }
        }
        None
    }

    fn summary(&self) -> String {
        let decisions: Vec<_> = self
            .history
            .decisions_through(self.history.last())
            .map(|d| (d.action.number, d.action.id, d.action.mutation))
            .collect();
        let copies = self.replicas.each_ref().map(|replica| {
            replica.as_ref().map(|replica| {
                let disk = replica.store.current();
                (
                    replica.saved.get(&REUSED).map(|a| a.mutation),
                    Part::BOTH.map(|p| disk.cut(p).decided),
                    disk.intents
                        .values()
                        .map(|i| i.action.id)
                        .collect::<Vec<_>>(),
                )
            })
        });
        format!(
            "Server decisions {decisions:?}. Copies (action, prefixes, pending ids) {copies:?}."
        )
    }
}

pub(crate) fn reading(form: Form) {
    for exception in [false, true] {
        if exception && form != Form::H {
            continue;
        }
        for defect in [Defect::None, Defect::IgnoreSettlementDigest] {
            let result = bounded(Collision::new(form, defect, exception), 10, 300_000);
            assert!(result.complete);
            let search = result.search;
            println!(
                "{form:?} reused id ({}, {defect:?}): depth {}, {} states",
                if exception {
                    "above prefix"
                } else {
                    "first write"
                },
                search.depth,
                search.states
            );
            assert_eq!(search.failure.is_some(), defect != Defect::None);
            if let Some(failure) = search.failure {
                println!("{failure}");
            }
        }
    }
    collected_retry(form);
}

fn collected_retry(form: Form) {
    use Event::*;
    use Part::A;
    let mut world = Collision::new(form, Defect::None, false);
    for event in [
        Snapshot,
        Boot {
            keep_original: true,
        },
        Admit(0, A),
        Admit(1, A),
        Offer(0, 1),
        Submit(0),
        Sync(0),
        Barrier(0),
        Sync(0),
    ] {
        assert!(world.events().contains(&event));
        world.apply(&event);
        assert!(world.violation(None).is_none());
    }
    assert_eq!(world.server.retained(), 0);
    let other = world.replicas[1].as_ref().unwrap().store.current();
    let retry = other.packet(other.intents[&1].action);
    assert_eq!(
        world.server.submit(retry, Defect::None).answer,
        Answer::Mismatch
    );
    assert_eq!(
        world
            .server
            .submit(retry, Defect::IgnoreSettlementDigest)
            .answer,
        Answer::Decided
    );
    println!(
        "{form:?} after outcome collection: mismatched retry rejected, blind seed returned Decided."
    );
}
