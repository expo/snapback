use crate::{
    events::Event,
    host::Kind,
    world::{Check, Faults, World},
};
use std::{
    fmt,
    panic::{AssertUnwindSafe, catch_unwind},
};

fn attempt<T>(step: impl FnOnce() -> Check<T>) -> Check<T> {
    match catch_unwind(AssertUnwindSafe(step)) {
        Ok(result) => result,
        Err(panic) => Err(panic
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| panic.downcast_ref::<&str>().copied())
            .unwrap_or("walk panicked")
            .to_owned()),
    }
}

#[derive(Debug)]
pub(crate) struct Failure {
    seed: u64,
    prefix: Vec<Event>,
    drain: Vec<Event>,
    finding: String,
}

pub(crate) fn encode(history: &[Event]) -> String {
    history
        .iter()
        .map(|event| {
            let (op, arg) = event.pair();
            format!("{op:02x}{arg:02x}")
        })
        .collect()
}

pub(crate) fn decode(trace: &str) -> Vec<Event> {
    assert_eq!(trace.len() % 4, 0);
    (0..trace.len())
        .step_by(4)
        .map(|i| {
            let byte = |at| u8::from_str_radix(&trace[at..at + 2], 16).unwrap();
            Event::from_pair(byte(i), byte(i + 2)).unwrap()
        })
        .collect()
}

impl Failure {
    /// The whole event list of the failing run, drain included.
    pub fn events(&self) -> String {
        encode(&self.prefix) + &encode(&self.drain)
    }

    pub fn coordinates(&self) -> (u64, usize, usize) {
        (
            self.seed,
            self.prefix.len(),
            self.prefix.len() + self.drain.len(),
        )
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "seed {} depth {} event {}: {}\nprefix {:?}\ndrain {:?}\nreplay {}",
            self.seed,
            self.prefix.len(),
            self.prefix.len() + self.drain.len(),
            self.finding,
            self.prefix,
            self.drain,
            encode(&self.prefix)
        )
    }
}

#[derive(Default)]
pub(crate) struct Totals {
    walks: usize,
    events: usize,
    pub cuts: usize,
    pub images: usize,
    boundaries: usize,
    pub reaccepted: usize,
    pub refused_rebase_cuts: usize,
    pub unoffered: usize,
}

impl Totals {
    pub(crate) fn add(&mut self, world: World, events: usize) {
        self.walks += 1;
        self.events += events;
        assert_eq!(
            world.host.cuts, world.host.cuts_opened,
            "a cut must reopen before the next cut"
        );
        self.cuts += world.host.cuts;
        self.images += world.host.images;
        self.boundaries += world.host.boundaries;
        self.reaccepted += world.reaccepted;
        self.refused_rebase_cuts += world.refused_rebase_cuts;
        self.unoffered += world.unoffered;
    }
}

impl fmt::Display for Totals {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} walks, {} events, {} file operations, {} cuts, {} enumerated images, {} observed acceptance reversals completed",
            self.walks, self.events, self.boundaries, self.cuts, self.images, self.reaccepted
        )
    }
}

pub(crate) fn replay(
    seed: u64,
    events: &[Event],
    kind: Kind,
    faults: Faults,
    totals: &mut Totals,
) -> Result<(), Failure> {
    crate::compare::label(Some(serde_json::json!({
        "seed": seed,
        "kind": kind.name(),
        "client": format!("{:?}", faults.client),
        "server": format!("{:?}", faults.server),
        "history": encode(events),
        "depth": events.len(),
    })));
    let mut judges = None;
    let result = replaying(seed, events, kind, faults, totals, &mut judges);
    if let Some(judges) = judges {
        let finding = result.as_ref().err().map(|failure| failure.finding.clone());
        judges.borrow_mut().emit(finding.as_deref());
    }
    crate::compare::label(None);
    result
}

fn replaying(
    seed: u64,
    events: &[Event],
    kind: Kind,
    faults: Faults,
    totals: &mut Totals,
    judges: &mut crate::compare::Shared,
) -> Result<(), Failure> {
    let mut world = attempt(|| World::new(kind, faults)).map_err(|finding| Failure {
        seed,
        prefix: vec![],
        drain: vec![],
        finding,
    })?;
    judges.clone_from(&world.judges);
    for (index, event) in events.iter().enumerate() {
        attempt(|| world.event(*event)).map_err(|finding| Failure {
            seed,
            prefix: events[..=index].to_vec(),
            drain: vec![],
            finding,
        })?;
    }
    // A forged packet the subjects accepted leaves nothing to drain against.
    if world.forged
        || events
            .iter()
            .any(|event| matches!(event, Event::RequestVariant(_) | Event::Envelope(_)))
    {
        totals.add(world, events.len());
        return Ok(());
    }
    let mut drain = Vec::new();
    match attempt(|| world.drain(|event| drain.push(event))) {
        Ok(()) => attempt(|| {
            totals.add(world, events.len() + drain.len());
            Ok(())
        }),
        Err(finding) => Err(finding),
    }
    .map_err(|finding| Failure {
        seed,
        prefix: events.to_vec(),
        drain,
        finding,
    })
}

pub(crate) fn clean(seed: u64, history: &[Event], kind: Kind, totals: &mut Totals) {
    if let Err(failure) = replay(seed, history, kind, Faults::default(), totals) {
        panic!("{}: {failure}", kind.name());
    }
}
