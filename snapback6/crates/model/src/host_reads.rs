use crate::client::Disk;
use crate::data::{Defect, Mutation, Part, Rows, Scope, VersionId, WriteId};
use crate::protocol::Form;
use crate::runs::selected;
use crate::search::{self, Model};
use crate::server::Restore as Policy;
use crate::store::{Commit, Store};
use crate::world::{Event, World};
use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

const A: usize = Part::A.index();

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct Reader {
    snapshot: Option<Arc<Disk>>,
    version: VersionId,
    summary: Option<(i32, i32)>,
    started_rows: bool,
}

impl Reader {
    fn begin(store: &Store<Disk>, pin: bool) -> Self {
        // @ref LLP 3000.043#14-open-questions — the snapshot must cover the pointer and every later key lookup.
        let snapshot = pin.then(|| store.pin());
        let lookup = snapshot.as_deref().unwrap_or_else(|| store.current());
        Self {
            version: lookup.current[A],
            snapshot,
            summary: None,
            started_rows: false,
        }
    }

    fn source<'a>(&'a self, store: &'a Store<Disk>) -> &'a Disk {
        self.snapshot.as_deref().unwrap_or_else(|| store.current())
    }

    fn summarize(&mut self, store: &Store<Disk>) {
        self.summary = self
            .source(store)
            .versions
            .get(&(Part::A, self.version))
            .map(|version| (version.rows.counter, version.rows.count));
        self.started_rows = true;
    }

    fn complete(self, store: &Store<Disk>) -> Returned {
        let source = self.source(store);
        Returned {
            summary: self.summary,
            messages: source
                .versions
                .get(&(Part::A, self.version))
                .map(|version| version.rows.messages.clone()),
            projected: source.visible(Defect::None)[A].clone(),
        }
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct Returned {
    summary: Option<(i32, i32)>,
    messages: Option<BTreeMap<WriteId, u8>>,
    projected: Rows,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct ReadWorld {
    core: World,
    pin: bool,
    reader: Option<Reader>,
    expected: Option<Returned>,
    returned: Option<Returned>,
    replaced: bool,
    changed: bool,
    allow_change: bool,
}

#[derive(Clone, Copy, Debug)]
enum ReadEvent {
    Begin,
    ReadSummary,
    ReadRowsAndProjection,
    Core(Event),
}

impl ReadWorld {
    fn new(core: World, pin: bool) -> Self {
        Self {
            core,
            pin,
            reader: None,
            expected: None,
            returned: None,
            replaced: false,
            changed: false,
            allow_change: true,
        }
    }
}

impl Model for ReadWorld {
    type Event = ReadEvent;

    fn events(&self) -> Vec<ReadEvent> {
        if self.returned.is_some() {
            return vec![];
        }
        let mut reader = match &self.reader {
            None => vec![ReadEvent::Begin],
            Some(reader) if !reader.started_rows => vec![ReadEvent::ReadSummary],
            Some(_) => vec![ReadEvent::ReadRowsAndProjection],
        };
        reader.extend(self.core.events().into_iter().filter_map(|event| {
            use Commit::Known;
            use Event::*;
            let allow = match event {
                Start(Part::A, Known) => !self.replaced,
                Other(Part::A) => self.allow_change && !self.changed,
                Step(Part::A, _, _, Known)
                | Tail(Part::A, Known)
                | Publish(Part::A, _, _, Known)
                | Reclaim(Part::A, _, Known) => true,
                _ => false,
            };
            allow.then_some(ReadEvent::Core(event))
        }));
        reader
    }

    fn apply(&mut self, event: &ReadEvent) {
        match *event {
            ReadEvent::Begin => {
                let observation = self.core.observed.current();
                let old = self.core.history.at(observation.images[A]).rows[A].clone();
                let (projected, _) = if let Some(form) = self.core.server.form() {
                    self.core.history.view_form(form, observation, None)
                } else {
                    self.core.history.view(observation, None)
                };
                self.expected = Some(Returned {
                    summary: Some((old.counter, old.count)),
                    messages: Some(old.messages),
                    projected: projected[A].clone(),
                });
                self.reader = Some(Reader::begin(&self.core.store, self.pin));
            }
            ReadEvent::ReadSummary => self.reader.as_mut().unwrap().summarize(&self.core.store),
            ReadEvent::ReadRowsAndProjection => {
                self.returned = Some(self.reader.take().unwrap().complete(&self.core.store));
            }
            ReadEvent::Core(event) => {
                self.core.apply(&event);
                self.replaced |= matches!(event, Event::Start(..));
                self.changed |= matches!(event, Event::Other(..));
            }
        }
    }

    fn violation(&self, previous: Option<(&Self, &ReadEvent)>) -> Option<String> {
        if let Some((before, ReadEvent::Core(event))) = previous
            && let Some(failure) = self.core.violation(Some((&before.core, event)))
        {
            return Some(failure);
        }
        if self.returned.is_some() && self.returned != self.expected {
            return Some(
                "Invariant 6: split read mixed rows, counts, or overlay from different host views"
                    .into(),
            );
        }
        None
    }

    fn summary(&self) -> String {
        format!(
            "observed pointer cut requires {:?}; reader returned {:?}",
            self.expected, self.returned
        )
    }
}

impl fmt::Display for ReadEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Begin => f.write_str("Look up the current pointer for the read"),
            Self::ReadSummary => {
                f.write_str("Read the counter and message count through that pointer")
            }
            Self::ReadRowsAndProjection => {
                f.write_str("Read message keys and overlay, then return the view")
            }
            Self::Core(event) => event.fmt(f),
        }
    }
}

fn with_one_confirmed_message(mut core: World) -> World {
    use Commit::Known;
    use Event::*;
    selected(&mut core, "save the message", |e| {
        matches!(e, Act(Mutation::Send(Part::A, _), Known))
    });
    if core.server.form() == Some(Form::O2) {
        selected(&mut core, "offer the run", |e| matches!(e, OfferRun(1)));
        selected(&mut core, "server decides the run", |e| {
            matches!(e, DeliverRun(..))
        });
        selected(&mut core, "install the run response", |e| {
            matches!(e, DeliverRunReply(_, Known))
        });
    } else {
        selected(&mut core, "offer the message", |e| matches!(e, Offer(_)));
        selected(&mut core, "server decides the message", |e| {
            matches!(e, DeliverSubmission(..))
        });
        selected(&mut core, "receive the reply", |e| {
            matches!(e, DeliverReply(_, _, Known))
        });
    }
    selected(&mut core, "capture both partitions", |e| {
        matches!(e, SendSync(Scope::Both, false))
    });
    selected(&mut core, "install both partitions", |e| {
        matches!(e, DeliverSync(_, Scope::Both, _, Known))
    });
    assert!(core.quiet());
    core
}

pub(crate) fn reading() {
    let core = with_one_confirmed_message(World::new(Defect::None, Policy::KeepDecisions));
    search::check_clean(
        "host view pinned across lookups",
        ReadWorld::new(core.clone(), true),
        14,
    );
    search::check_seed(
        "read through a current host handle on each call",
        ReadWorld::new(core.clone(), false),
        14,
        "Invariant 6: split read",
    );
    let mut reclaim_only = ReadWorld::new(core, false);
    reclaim_only.allow_change = false;
    search::check_seed(
        "reclaim the old rows between unpinned reads",
        reclaim_only,
        14,
        "Invariant 6: split read",
    );
}

pub(crate) fn forms(form: Form) {
    let core = with_one_confirmed_message(World::new_form(form, Defect::None));
    search::check_clean(
        &format!("{form:?} host view pinned across lookups"),
        ReadWorld::new(core, true),
        14,
    );
}

#[cfg(test)]
mod tests {
    #[test]
    fn host_snapshot_preserves_rows_through_reclamation() {
        super::reading();
    }
}
