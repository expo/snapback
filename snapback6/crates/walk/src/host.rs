use crate::medium::Medium;
use crate::store_child::Process;
use exact_store_api::{
    Batch, Durability, Operation, Range, Refusal, Space, Store, StoreDirectory, Value,
};
use exact_store_faults::NativeOp;
use exact_store_file_host::NativeDirectory;
use exact_store_memory::Directories;
use notes_reference::Commit;
use std::{cell::RefCell, path::Path, rc::Rc};
use tempfile::TempDir;

// This key belongs to the host adapter. It labels the image with the event whose
// commit included it, even if the core's own keys have a defect.
const WITNESS: &[u8] = b"\xfehost-boundary";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Kind {
    Memory,
    Child,
    Native,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Memory => "memory",
            Self::Child => "sqlite",
            Self::Native => "native",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Call {
    Open,
    Get,
    Gather,
    Range,
    Commit,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Boundary {
    Before,
    Readable,
    Barrier,
    Return,
    File(u8),
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Stop {
    Refuse,
    LoseBefore,
    LoseReturn,
    Power(Boundary, u8),
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Trigger {
    pub call: Call,
    pub skip: u8,
    pub stop: Stop,
}

impl Stop {
    fn before(self) -> bool {
        matches!(
            self,
            Self::Refuse | Self::LoseBefore | Self::Power(Boundary::Before, _)
        )
    }

    fn error(self) -> Refusal {
        match self {
            Self::Refuse => Refusal::Busy,
            _ => Refusal::HostFailure("the host call lost its return".into()),
        }
    }
}

struct Stopped {
    power: Option<u8>,
    prefix: Vec<NativeOp>,
}

struct Control {
    trigger: Option<Trigger>,
    stopped: Option<Stopped>,
    witness: u64,
    result: Commit,
    calls: usize,
    refused: bool,
    recorder: Option<Rc<NativeDirectory>>,
}

impl Control {
    fn trace(&self) -> Vec<NativeOp> {
        self.recorder
            .as_ref()
            .map_or_else(Vec::new, |recorder| recorder.take_file_operations())
    }
}

type Controls = Rc<RefCell<Control>>;

fn run<T>(
    controls: &Controls,
    name: Call,
    strict: bool,
    f: impl FnOnce() -> Result<T, Refusal>,
) -> Result<T, Refusal> {
    let stop = {
        let mut host = controls.borrow_mut();
        if host.stopped.is_some() {
            return Err(Stop::LoseBefore.error());
        }
        if name == Call::Commit {
            host.calls += 1;
        }
        match &mut host.trigger {
            Some(trigger) if trigger.call == name && trigger.skip == 0 => {
                host.trigger.take().map(|t| t.stop)
            }
            Some(trigger) if trigger.call == name => {
                trigger.skip -= 1;
                None
            }
            _ => None,
        }
    };
    let Some(stop) = stop else {
        let result = f();
        if name == Call::Commit {
            let mut host = controls.borrow_mut();
            host.result = if result.is_ok() {
                Commit::Returned {
                    image: host.witness,
                    strict,
                }
            } else if matches!(
                result,
                Err(Refusal::HostFailure(_)
                    | Refusal::Superseded { .. }
                    | Refusal::CannotRecover(_))
            ) {
                Commit::NoCall
            } else {
                Commit::Refused
            };
        }
        return result;
    };

    if matches!(stop, Stop::Refuse) {
        let mut host = controls.borrow_mut();
        host.refused = true;
        if name == Call::Commit {
            host.result = Commit::Refused;
        }
        return Err(stop.error());
    }

    let mut prefix = controls.borrow().trace();
    let returned = !stop.before() && f().is_ok();
    let mut host = controls.borrow_mut();
    let ops = host.trace();
    let barrier_at = ops.iter().position(|op| matches!(op, NativeOp::Sync(_)));
    let (power, count) = match stop {
        Stop::Power(boundary, selection) => {
            let count = match boundary {
                Boundary::Before => 0,
                Boundary::Readable => barrier_at.unwrap_or(ops.len()),
                Boundary::Barrier => barrier_at.map_or(ops.len(), |at| at + 1),
                Boundary::Return => ops.len(),
                Boundary::File(index) => usize::from(index) % (ops.len() + 1),
            };
            (Some(selection), count)
        }
        _ => (None, ops.len()),
    };
    if name == Call::Commit {
        let barrier =
            strict && returned && (power.is_none() || barrier_at.is_some_and(|at| at < count));
        host.result = Commit::Lost {
            image: host.witness,
            barrier,
        };
    }
    prefix.extend(ops.into_iter().take(count));
    host.stopped = Some(Stopped { power, prefix });
    Err(stop.error())
}

pub(crate) struct Probe {
    inner: Box<dyn Store>,
    controls: Controls,
}

impl Store for Probe {
    fn get(&self, key: &[u8]) -> Result<Option<Value>, Refusal> {
        run(&self.controls, Call::Get, false, || self.inner.get(key))
    }

    fn get_many(&self, keys: &[&[u8]]) -> Result<Vec<Option<Value>>, Refusal> {
        run(&self.controls, Call::Gather, false, || {
            self.inner.get_many(keys)
        })
    }

    fn range(
        &self,
        range: Range<'_>,
        visit: &mut dyn FnMut(&[u8], &[u8]) -> bool,
    ) -> Result<(), Refusal> {
        run(&self.controls, Call::Range, false, || {
            self.inner.range(range, visit)
        })
    }

    fn commit(&mut self, batch: &Batch, durability: Durability) -> Result<(), Refusal> {
        let witness = self.controls.borrow().witness;
        let batch = Batch::new(
            batch
                .entries()
                .map(|(key, value)| match value {
                    Some(value) => Operation::Put(key.to_vec(), value.to_vec()),
                    None => Operation::Delete(key.to_vec()),
                })
                .chain([Operation::Put(
                    WITNESS.to_vec(),
                    witness.to_be_bytes().to_vec(),
                )]),
        )?;
        run(
            &self.controls,
            Call::Commit,
            durability == Durability::Strict,
            || self.inner.commit(&batch, durability),
        )
    }

    fn maintain(&mut self) -> Result<bool, Refusal> {
        self.inner.maintain()
    }
    fn space(&self) -> Result<Space, Refusal> {
        self.inner.space()
    }
}

enum Directory {
    Memory(Directories),
    Child,
    Native(Rc<NativeDirectory>),
}

pub(crate) struct Host {
    directory: Directory,
    controls: Controls,
    root: Option<TempDir>,
    medium: Option<Medium>,
    pub images: usize,
    pub cuts: usize,
    pub boundaries: usize,
}

impl Host {
    pub fn new(kind: Kind) -> Self {
        let (directory, recorder) = match kind {
            Kind::Memory => (Directory::Memory(Directories::default()), None),
            Kind::Child => (Directory::Child, None),
            Kind::Native => {
                let mut directory = NativeDirectory::new(1, Default::default()).with_draws(31);
                directory.record_file_operations();
                let directory = Rc::new(directory);
                (Directory::Native(directory.clone()), Some(directory))
            }
        };
        let root = (kind != Kind::Memory).then(|| tempfile::tempdir().unwrap());
        let controls = Rc::new(RefCell::new(Control {
            trigger: None,
            stopped: None,
            witness: 0,
            result: Commit::NoCall,
            calls: 0,
            refused: false,
            recorder,
        }));
        Self {
            directory,
            controls,
            root,
            medium: None,
            images: 0,
            cuts: 0,
            boundaries: 0,
        }
    }

    pub fn open(&self) -> Result<(Probe, u64), Refusal> {
        let root = self.root.as_ref().map_or(Path::new(""), TempDir::path);
        let path = root.join("partition");
        let inner: Box<dyn Store> = run(&self.controls, Call::Open, false, || {
            match &self.directory {
                Directory::Memory(directory) => {
                    directory.open(&path, 1).map(|handle| Box::new(handle) as _)
                }
                Directory::Child => Process::open(&path).map(|handle| Box::new(handle) as _),
                Directory::Native(directory) => if path.exists() {
                    directory.open(&path, 1)
                } else {
                    directory.create(&path, 0, 1)
                }
                .map(|handle| Box::new(handle) as _),
            }
        })?;
        let stamp = inner
            .get(WITNESS)?
            .map_or(0, |bytes| u64::from_be_bytes(bytes.try_into().unwrap()));
        Ok((
            Probe {
                inner,
                controls: self.controls.clone(),
            },
            stamp,
        ))
    }

    pub fn begin(&mut self, stamp: u64) {
        let mut host = self.controls.borrow_mut();
        host.witness = stamp;
        host.result = Commit::NoCall;
        host.calls = 0;
        host.refused = false;
    }

    pub fn arm(&mut self, trigger: Trigger) {
        self.controls.borrow_mut().trigger = Some(trigger);
    }

    pub fn disarm(&mut self) {
        self.controls.borrow_mut().trigger = None;
    }

    pub fn result(&self) -> (Commit, usize) {
        let host = self.controls.borrow();
        (host.result, host.calls)
    }

    pub fn refused(&self) -> bool {
        self.controls.borrow().refused
    }

    pub fn start_read(&self) {
        self.controls.borrow_mut().refused = false;
    }

    pub fn stopped(&self) -> bool {
        self.controls.borrow().stopped.is_some()
    }

    pub fn flush_trace(&mut self) {
        let ops = self.controls.borrow().trace();
        self.boundaries += ops.len();
        if let Some(medium) = &mut self.medium {
            medium.step(&ops);
        }
    }

    pub fn certified_image(&mut self) {
        self.flush_trace();
        if matches!(self.directory, Directory::Native(_)) {
            self.medium = Some(Medium::at(self.root.as_ref().unwrap().path()));
        }
    }

    pub fn stop(&mut self) -> bool {
        let stopped = self.controls.borrow_mut().stopped.take();
        let Some(Stopped { power, prefix }) = stopped else {
            return false;
        };
        self.boundaries += prefix.len();
        if let Some(medium) = &mut self.medium {
            medium.step(&prefix);
        }
        if let Some(selection) = power {
            self.power_cut(selection);
            true
        } else {
            false
        }
    }

    pub fn power_cut(&mut self, selection: u8) {
        self.flush_trace();
        if let Some(medium) = &mut self.medium {
            self.images += medium.power_cut(self.root.as_ref().unwrap().path(), selection);
            self.cuts += 1;
            self.medium = Some(Medium::at(self.root.as_ref().unwrap().path()));
        }
    }
}
