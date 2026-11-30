use exact_store_api::{Batch, Bound, Durability, Operation, Range, Refusal, Space, Store, Value};
use exact_store_sqlite::SqliteDirectory;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    cell::RefCell,
    fs::OpenOptions,
    io::{self, BufRead, BufReader, Write},
    os::unix::process::ExitStatusExt,
    path::{Path, PathBuf},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
};

type Rows = Vec<(Vec<u8>, Option<Vec<u8>>)>;

#[derive(Serialize, Deserialize)]
enum Call {
    Open(PathBuf),
    Get(Vec<u8>),
    Gather(Vec<Vec<u8>>),
    Range(Bound<Vec<u8>>, Bound<Vec<u8>>, usize, bool),
    Commit(Rows, bool),
    Maintain,
    Space,
}

// A transport failure makes the result uncertain. A refusal returned by the
// worker is an ordinary typed store result.
#[derive(Serialize, Deserialize)]
enum WorkerRefusal {
    KeyOutOfBounds { bytes: usize },
    ReservedKey,
    BatchOutOfBounds,
    Superseded { requested: u64, recorded: u64 },
    Busy,
    Full,
    HostFailure(String),
    NotAByteStore,
    UnsupportedFormat { version: u32 },
    CannotRecover(String),
}

impl From<Refusal> for WorkerRefusal {
    fn from(error: Refusal) -> Self {
        match error {
            Refusal::KeyOutOfBounds { bytes } => Self::KeyOutOfBounds { bytes },
            Refusal::ReservedKey => Self::ReservedKey,
            Refusal::BatchOutOfBounds => Self::BatchOutOfBounds,
            Refusal::Superseded {
                requested,
                recorded,
            } => Self::Superseded {
                requested,
                recorded,
            },
            Refusal::Busy => Self::Busy,
            Refusal::Full => Self::Full,
            Refusal::HostFailure(reason) => Self::HostFailure(reason),
            Refusal::NotAByteStore => Self::NotAByteStore,
            Refusal::UnsupportedFormat { version } => Self::UnsupportedFormat { version },
            Refusal::CannotRecover(reason) => Self::CannotRecover(reason),
        }
    }
}

impl From<WorkerRefusal> for Refusal {
    fn from(error: WorkerRefusal) -> Self {
        match error {
            WorkerRefusal::KeyOutOfBounds { bytes } => Self::KeyOutOfBounds { bytes },
            WorkerRefusal::ReservedKey => Self::ReservedKey,
            WorkerRefusal::BatchOutOfBounds => Self::BatchOutOfBounds,
            WorkerRefusal::Superseded {
                requested,
                recorded,
            } => Self::Superseded {
                requested,
                recorded,
            },
            WorkerRefusal::Busy => Self::Busy,
            WorkerRefusal::Full => Self::Full,
            WorkerRefusal::HostFailure(reason) => Self::HostFailure(reason),
            WorkerRefusal::NotAByteStore => Self::NotAByteStore,
            WorkerRefusal::UnsupportedFormat { version } => Self::UnsupportedFormat { version },
            WorkerRefusal::CannotRecover(reason) => Self::CannotRecover(reason),
        }
    }
}

const CHILD_TEST: &str = "store_child::worker";
const CHILD_MARKER: &str = "--skip=store_child_marker";

struct Pipe {
    child: Child,
    pid: u32,
    running: bool,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
}

pub(crate) struct Process(RefCell<Pipe>);

impl Process {
    pub fn open(path: &Path) -> Result<Self, Refusal> {
        let mut child = Command::new(std::env::current_exe().map_err(fail)?)
            .args([
                "--ignored",
                "--exact",
                CHILD_TEST,
                CHILD_MARKER,
                "--nocapture",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .map_err(fail)?;
        let pid = child.id();
        let pid_log = path.parent().unwrap().join("store-child.pids");
        let log = OpenOptions::new()
            .create(true)
            .append(true)
            .open(pid_log)
            .and_then(|mut log| writeln!(log, "{pid}"));
        if let Err(error) = log {
            // The child exits normally when its input closes. No unrecorded
            // process is signaled.
            drop(child.stdin.take());
            let _ = child.wait();
            return Err(fail(error));
        }
        let input = child.stdin.take().unwrap();
        let output = BufReader::new(child.stdout.take().unwrap());
        let process = Self(RefCell::new(Pipe {
            child,
            pid,
            running: false,
            input,
            output,
        }));
        process.call::<()>(Call::Open(path.into()))?;
        process.0.borrow_mut().running = true;
        Ok(process)
    }

    fn call<T: DeserializeOwned>(&self, call: Call) -> Result<T, Refusal> {
        let mut pipe = self.0.borrow_mut();
        write_line(&mut pipe.input, &call)?;
        let mut line = String::new();
        loop {
            line.clear();
            if pipe.output.read_line(&mut line).map_err(fail)? == 0 {
                return Err(fail("store child closed its output"));
            }
            if let Some(json) = line.split_once('\u{1e}').map(|(_, suffix)| suffix) {
                let answer: Result<T, WorkerRefusal> = serde_json::from_str(json).map_err(fail)?;
                return answer.map_err(Refusal::from);
            }
        }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let pipe = self.0.get_mut();
        assert_eq!(pipe.child.id(), pipe.pid);
        let signaled = pipe.child.kill();
        let exited = pipe.child.wait();
        if pipe.running && !std::thread::panicking() {
            assert!(
                signaled.is_ok(),
                "failed to kill recorded child {}",
                pipe.pid
            );
            assert!(
                exited.is_ok_and(|status| status.signal() == Some(9)),
                "recorded child {} did not exit on the kill",
                pipe.pid
            );
        }
    }
}

impl Store for Process {
    fn get(&self, key: &[u8]) -> Result<Option<Value>, Refusal> {
        self.call(Call::Get(key.to_vec()))
    }
    fn get_many(&self, keys: &[&[u8]]) -> Result<Vec<Option<Value>>, Refusal> {
        self.call(Call::Gather(keys.iter().map(|key| key.to_vec()).collect()))
    }
    fn range(
        &self,
        range: Range<'_>,
        visit: &mut dyn FnMut(&[u8], &[u8]) -> bool,
    ) -> Result<(), Refusal> {
        let rows: Vec<(Vec<u8>, Vec<u8>)> = self.call(Call::Range(
            range.lo.map(<[u8]>::to_vec),
            range.hi.map(<[u8]>::to_vec),
            range.limit,
            range.reverse,
        ))?;
        for (key, value) in rows {
            if !visit(&key, &value) {
                break;
            }
        }
        Ok(())
    }
    fn commit(&mut self, batch: &Batch, durability: Durability) -> Result<(), Refusal> {
        self.call(Call::Commit(
            batch
                .entries()
                .map(|(k, v)| (k.to_vec(), v.map(<[u8]>::to_vec)))
                .collect(),
            durability == Durability::Strict,
        ))
    }
    fn maintain(&mut self) -> Result<bool, Refusal> {
        self.call(Call::Maintain)
    }
    fn space(&self) -> Result<Space, Refusal> {
        let (disk, reclaimable, allowance) = self.call(Call::Space)?;
        Ok(Space {
            disk,
            reclaimable,
            allowance,
        })
    }
}

#[test]
#[ignore = "subprocess entry point"]
fn worker() {
    if !std::env::args().any(|arg| arg == CHILD_MARKER) {
        return;
    }
    let mut input = io::stdin().lock().lines();
    let Some(line) = input.next() else { return };
    let Call::Open(path) = serde_json::from_str(&line.unwrap()).unwrap() else {
        panic!("the first call opens a store");
    };
    let store = SqliteDirectory::open_exclusive(&path, 1);
    let mut output = io::stdout().lock();
    answer(
        &mut output,
        store.as_ref().map(|_| ()).map_err(Clone::clone),
    );
    let Ok(mut store) = store else { return };
    for line in input {
        let call = serde_json::from_str(&line.unwrap()).unwrap();
        match call {
            Call::Open(_) => panic!("store is already open"),
            Call::Get(key) => answer(&mut output, store.get(&key)),
            Call::Gather(keys) => answer(
                &mut output,
                store.get_many(&keys.iter().map(Vec::as_slice).collect::<Vec<_>>()),
            ),
            Call::Range(lo, hi, limit, reverse) => {
                let mut rows = Vec::new();
                let range = Range {
                    lo: lo.as_ref().map(Vec::as_slice),
                    hi: hi.as_ref().map(Vec::as_slice),
                    limit,
                    reverse,
                };
                let result = store.range(range, &mut |key, value| {
                    rows.push((key.to_vec(), value.to_vec()));
                    true
                });
                answer(&mut output, result.map(|()| rows));
            }
            Call::Commit(rows, strict) => {
                let batch = Batch::new(rows.into_iter().map(|(key, value)| match value {
                    Some(value) => Operation::Put(key, value),
                    None => Operation::Delete(key),
                }));
                let durability = if strict {
                    Durability::Strict
                } else {
                    Durability::Relaxed
                };
                answer(
                    &mut output,
                    batch.and_then(|batch| store.commit(&batch, durability)),
                );
            }
            Call::Maintain => answer(&mut output, store.maintain()),
            Call::Space => answer(
                &mut output,
                store
                    .space()
                    .map(|space| (space.disk, space.reclaimable, space.allowance)),
            ),
        }
    }
}

fn answer(out: &mut impl Write, result: Result<impl Serialize, Refusal>) {
    out.write_all(b"\x1e").unwrap();
    write_line(out, &result.map_err(WorkerRefusal::from)).unwrap();
}

fn write_line(out: &mut impl Write, value: &impl Serialize) -> Result<(), Refusal> {
    serde_json::to_writer(&mut *out, value).map_err(fail)?;
    out.write_all(b"\n")
        .and_then(|()| out.flush())
        .map_err(fail)
}

fn fail(error: impl std::fmt::Display) -> Refusal {
    Refusal::HostFailure(error.to_string())
}
