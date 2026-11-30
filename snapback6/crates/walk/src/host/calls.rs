use super::WITNESS;
use exact_store_api::{Batch, Durability, Operation, Range, Refusal, Space, Store, Value};
use exact_store_faults::NativeOp;
use exact_store_file_host::NativeDirectory;
use notes_reference::{Commit, CommitResult, HostFault, OpenFault, StoreTrace};
use std::{cell::RefCell, rc::Rc};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Call {
    Open,
    Get,
    Gather,
    Range,
    Commit,
    Maintain,
    Space,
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
    ExploreCommit,
    ProvisionalCommit,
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

pub(super) struct Stopped {
    pub power: Option<u8>,
    pub prefix: Vec<NativeOp>,
}

pub(super) struct Control {
    pub trigger: Option<Trigger>,
    pub stopped: Option<Stopped>,
    pub witness: u64,
    /// The Save sweep commits the client's batch as the app makes it.
    pub unlabelled: bool,
    pub record: StoreTrace,
    pub fired: Vec<Call>,
    pub save_ops: Option<Vec<NativeOp>>,
    pub recorder: Option<Rc<NativeDirectory>>,
}

impl Control {
    pub fn trace(&self) -> Vec<NativeOp> {
        self.recorder
            .as_ref()
            .map_or_else(Vec::new, |recorder| recorder.take_file_operations())
    }
}

pub(super) type Controls = Rc<RefCell<Control>>;

pub(super) fn run<T>(
    controls: &Controls,
    name: Call,
    strict: bool,
    f: impl FnOnce() -> Result<T, Refusal>,
) -> Result<T, Refusal> {
    let stop = {
        let mut host = controls.borrow_mut();
        host.record.io += 1;
        if host.stopped.is_some() {
            host.record.fault = Some(HostFault::Lost);
            host.commit(name, strict, CommitResult::NeverMade);
            return Err(Stop::LoseBefore.error());
        }
        match &mut host.trigger {
            Some(trigger) if trigger.call == name && trigger.skip == 0 => {
                host.fired.push(name);
                host.trigger.take().map(|trigger| trigger.stop)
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
        let mut host = controls.borrow_mut();
        let outcome = match &result {
            Ok(_) => CommitResult::Returned,
            Err(Refusal::HostFailure(_)) => {
                host.record.fault = Some(HostFault::Lost);
                CommitResult::Lost { barrier: false }
            }
            Err(Refusal::Busy) => {
                host.record.fault = Some(HostFault::Refused);
                CommitResult::Refused
            }
            Err(Refusal::Full) => {
                host.record.fault = Some(HostFault::Full);
                CommitResult::Refused
            }
            Err(_) => CommitResult::Refused,
        };
        host.commit(name, strict, outcome);
        return result;
    };

    if matches!(stop, Stop::Refuse) {
        let mut host = controls.borrow_mut();
        host.record.fault = Some(HostFault::Refused);
        host.commit(name, strict, CommitResult::Refused);
        return Err(stop.error());
    }

    let mut prefix = controls.borrow().trace();
    let result = (!stop.before()).then(f);
    let mut host = controls.borrow_mut();
    let ops = host.trace();
    if matches!(stop, Stop::ExploreCommit) {
        assert!(result.as_ref().is_some_and(Result::is_ok));
        assert!(prefix.iter().all(|op| !op.changes()));
        host.save_ops = Some(ops.clone());
    }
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
    let outcome = match result {
        None => CommitResult::NeverMade,
        Some(Err(error)) if !matches!(error, Refusal::HostFailure(_)) => CommitResult::Refused,
        Some(result) => CommitResult::Lost {
            // A directory barrier may follow a file barrier. The return boundary
            // (or a returned call without power) proves the entire strict commit.
            barrier: strict
                && result.is_ok()
                && !matches!(stop, Stop::ExploreCommit | Stop::ProvisionalCommit)
                && (power.is_none() || count == ops.len()),
        },
    };
    host.commit(name, strict, outcome);
    host.record.fault = Some(HostFault::Lost);
    prefix.extend(ops.into_iter().take(count));
    host.stopped = Some(Stopped { power, prefix });
    Err(stop.error())
}

impl Control {
    fn commit(&mut self, call: Call, strict: bool, result: CommitResult) {
        if call == Call::Commit {
            self.record.commits.push(Commit {
                image: self.witness,
                strict,
                result,
            });
        }
    }
}

pub(crate) struct Probe {
    pub(super) inner: Box<dyn Store>,
    pub(super) controls: Controls,
}

impl Probe {
    fn open_read<T>(&self, key: &[u8], family: u8, result: &Result<T, Refusal>) {
        if result.is_err()
            && let [b'C', 1, a, b, c, d, kind] = key
            && *kind == family
        {
            self.controls.borrow_mut().record.open_fault =
                Some(OpenFault::Descriptor(u32::from_be_bytes([*a, *b, *c, *d])));
        }
    }
}

impl Store for Probe {
    fn get(&self, key: &[u8]) -> Result<Option<Value>, Refusal> {
        let result = run(&self.controls, Call::Get, false, || self.inner.get(key));
        self.open_read(key, 7, &result);
        result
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
        let result = run(&self.controls, Call::Range, false, || {
            self.inner.range(range, visit)
        });
        if let std::ops::Bound::Included(key) = range.lo {
            self.open_read(key, 4, &result);
        }
        result
    }

    fn commit(&mut self, batch: &Batch, durability: Durability) -> Result<(), Refusal> {
        let (witness, unlabelled) = {
            let host = self.controls.borrow();
            (host.witness, host.unlabelled)
        };
        run(
            &self.controls,
            Call::Commit,
            durability == Durability::Strict,
            || {
                if unlabelled {
                    return self.inner.commit(batch, durability);
                }
                let labeled = Batch::new(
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
                self.inner.commit(&labeled, durability)
            },
        )
    }

    fn maintain(&mut self) -> Result<bool, Refusal> {
        run(&self.controls, Call::Maintain, false, || {
            self.inner.maintain()
        })
    }
    fn space(&self) -> Result<Space, Refusal> {
        run(&self.controls, Call::Space, false, || self.inner.space())
    }
}
