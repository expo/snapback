use crate::client::{RowWrite, Segment};
use crate::data::{Cut, Image, Rows};
use crate::search::{self, Model};
use crate::store::{Commit, Durability, Store};
use std::fmt;

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct Delta {
    base: Cut,
    end: Cut,
    writes: Vec<RowWrite>,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct Client {
    store: Store<Image>,
    need_full: bool,
}

impl Client {
    fn apply_delta(&mut self, delta: &Delta, ignore_base: bool) -> bool {
        let base = self.store.current();
        if base.cut != delta.base && !ignore_base {
            self.need_full = true;
            return false;
        }
        let mut target = base.clone();
        for &write in &delta.writes {
            write.apply(&mut target.rows);
        }
        target.cut = delta.end;
        self.store
            .commit(target, Durability::Relaxed, Commit::Known);
        true
    }

    fn apply_full(&mut self, image: Image) {
        self.store.commit(image, Durability::Relaxed, Commit::Known);
        self.need_full = false;
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct DeltaWorld {
    server: Vec<Rows>,
    observed: Store<usize>,
    client: Client,
    full: Option<Image>,
    delta: Option<Delta>,
    used_base: bool,
    requested: bool,
    cut_power: bool,
    unchecked: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Event {
    ServerChange,
    SendFull,
    InstallFull,
    SendDelta,
    CutPower,
    InstallDelta,
}

impl DeltaWorld {
    fn new(unchecked: bool) -> Self {
        let initial = Rows::initial()[0].clone();
        Self {
            server: vec![initial.clone()],
            observed: Store::new(0),
            client: Client {
                store: Store::new(Image {
                    cut: cut(0),
                    rows: initial,
                }),
                need_full: false,
            },
            full: None,
            delta: None,
            used_base: false,
            requested: false,
            cut_power: false,
            unchecked,
        }
    }
}

fn cut(index: usize) -> Cut {
    Cut {
        incarnation: 1,
        generation: 1,
        head: index as u32,
        watermark: index as u32,
        decided: 0,
    }
}

impl Model for DeltaWorld {
    type Event = Event;

    fn events(&self) -> Vec<Event> {
        let mut events = vec![];
        if self.server.len() < 3 {
            events.push(Event::ServerChange);
        }
        if self.full.is_some() {
            events.push(Event::InstallFull);
        } else if (self.server.len() == 2 && !self.used_base) || self.client.need_full {
            events.push(Event::SendFull);
        }
        if !self.requested && self.server.len() == 3 && self.client.store.current().cut == cut(1) {
            events.push(Event::SendDelta);
        }
        if !self.cut_power && self.client.store.relaxed_count() != 0 {
            events.push(Event::CutPower);
        }
        if self.delta.is_some() {
            events.push(Event::InstallDelta);
        }
        events
    }

    fn apply(&mut self, event: &Event) {
        match event {
            Event::ServerChange => {
                let mut rows = self.server.last().unwrap().clone();
                if self.server.len() == 1 {
                    rows.counter += 1;
                } else {
                    rows.messages.insert(1, 7);
                    rows.count += 1;
                }
                self.server.push(rows);
            }
            Event::SendFull => {
                let head = self.server.len() - 1;
                self.full = Some(Image {
                    cut: cut(head),
                    rows: self.server[head].clone(),
                });
                self.used_base = true;
            }
            Event::InstallFull => {
                let image = self.full.take().unwrap();
                self.observed
                    .commit(image.cut.head as usize, Durability::Relaxed, Commit::Known);
                self.client.apply_full(image);
            }
            Event::SendDelta => {
                let base = self.client.store.current().cut;
                let end = self.server.len() - 1;
                let segment = Segment::new(
                    Image {
                        cut: cut(end),
                        rows: self.server[end].clone(),
                    },
                    vec![],
                    Some(&self.server[base.head as usize]),
                );
                self.delta = Some(Delta {
                    base,
                    end: cut(end),
                    writes: segment.writes,
                });
                self.requested = true;
            }
            Event::CutPower => {
                self.client.store.cut(0);
                self.observed.cut(0);
                self.cut_power = true;
            }
            Event::InstallDelta => {
                let delta = self.delta.take().unwrap();
                if self.client.apply_delta(&delta, self.unchecked) {
                    self.observed.commit(
                        delta.end.head as usize,
                        Durability::Relaxed,
                        Commit::Known,
                    );
                }
            }
        }
    }

    fn violation(&self, _: Option<(&Self, &Event)>) -> Option<String> {
        let expected = *self.observed.current();
        let visible = &self.client.store.current().rows;
        (visible != &self.server[expected]).then(|| format!(
            "Invariant 7: materialized delta does not match the physical server snapshot at cut {expected}"
        ))
    }

    fn summary(&self) -> String {
        format!(
            "server snapshots={:?}; visible={:?}; observed cut={}",
            self.server,
            self.client.store.current().rows,
            self.observed.current()
        )
    }
}

impl fmt::Display for Event {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::ServerChange => "Commit the next server edit",
            Self::SendFull => "Capture and send a full image",
            Self::InstallFull => "Install the full image in a relaxed batch",
            Self::SendDelta => "Request a delta based on cut 1 and capture the response",
            Self::CutPower => "Cut power and reopen at the certified cut",
            Self::InstallDelta => "Deliver the captured delta",
        })
    }
}

pub(crate) fn reading() {
    search::check_clean(
        "delta base survives until install",
        DeltaWorld::new(false),
        10,
    );
    search::check_seed(
        "apply a delta after losing its relaxed base",
        DeltaWorld::new(true),
        10,
        "Invariant 7",
    );
    let mut world = DeltaWorld::new(false);
    use Event::*;
    for event in [
        ServerChange,
        SendFull,
        InstallFull,
        ServerChange,
        SendDelta,
        CutPower,
        InstallDelta,
        SendFull,
        InstallFull,
    ] {
        assert!(world.events().contains(&event));
        world.apply(&event);
        assert!(world.violation(None).is_none());
    }
    assert_eq!(world.client.store.current().cut, cut(2));
    assert!(!world.client.need_full);
}

#[cfg(test)]
mod tests {
    #[test]
    fn delta_requires_its_captured_base() {
        super::reading();
    }
}
