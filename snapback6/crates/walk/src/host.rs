use crate::medium::{FileImage, Medium};
use crate::store_child::Process;
use exact_store_api::{Batch, Durability, Operation, Range, Refusal, Store, StoreDirectory};
use exact_store_faults::NativeOp;
use exact_store_file_host::NativeDirectory;
use exact_store_memory::Directories;
use notes_reference::StoreTrace;
use std::{cell::RefCell, path::Path, rc::Rc};
use tempfile::TempDir;

mod calls;

pub(crate) use calls::{Boundary, Call, Probe, Stop, Trigger};
use calls::{Control, Controls, Stopped, run};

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
    pub cuts_opened: usize,
    pub boundaries: usize,
    /// File and directory syncs the native store has made.
    pub syncs: usize,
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
            unlabelled: false,
            record: StoreTrace::default(),
            fired: vec![],
            save_ops: None,
            recorder,
        }));
        Self {
            directory,
            controls,
            root,
            medium: None,
            images: 0,
            cuts: 0,
            cuts_opened: 0,
            boundaries: 0,
            syncs: 0,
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
        host.record = StoreTrace::default();
    }

    pub fn arm(&mut self, trigger: Trigger) {
        self.controls.borrow_mut().trigger = Some(trigger);
    }

    pub fn disarm(&mut self) {
        self.pause();
    }

    pub fn pause(&mut self) -> Option<Trigger> {
        self.controls.borrow_mut().trigger.take()
    }

    pub fn take_record(&self) -> StoreTrace {
        std::mem::take(&mut self.controls.borrow_mut().record)
    }

    pub fn capture_save(&mut self) -> Medium {
        let root = self.root.as_ref().unwrap().path();
        let baseline = Medium::at(root).with_previous_owner();
        self.controls.borrow_mut().unlabelled = true;
        self.arm(Trigger {
            call: Call::Commit,
            skip: 0,
            stop: Stop::ExploreCommit,
        });
        baseline
    }

    /// Returns the changing file steps, the distinct images, and the searches the
    /// file model sampled instead of enumerating whole.
    pub fn save_images(&self, baseline: Medium) -> (usize, Vec<FileImage>, usize) {
        let ops = {
            let mut host = self.controls.borrow_mut();
            host.unlabelled = false;
            host.save_ops.take().expect("missing Save trace")
        };
        let changing: Vec<_> = ops.iter().filter(|op| op.changes()).collect();
        // There are two one-sector writes before their sync and a one-unit head
        // write afterwards. The content explorer visits at most 13 ordinary
        // histories at any prefix, below its fallback bound. The file model
        // also enumerates its configured sector-mask shapes.
        assert!(
            matches!(changing.as_slice(),
            [NativeOp::Write(first, a, one), NativeOp::Write(second, b, two),
             NativeOp::Sync(log), NativeOp::Write(head, c, bytes)]
            if first == second && first == log && first != head
                && a.is_multiple_of(4096) && b.is_multiple_of(4096) && c.is_multiple_of(4096)
                && one.len() <= 512 && two.len() <= 512 && bytes.len() <= 4096),
            "the Save trace exceeded the exhaustive file shapes"
        );
        let (images, sampled) = baseline.sweep(self.root.as_ref().unwrap().path(), &ops);
        (changing.len(), images, sampled)
    }

    pub fn restore_file_image(&mut self, image: &FileImage) {
        let root = self.root.as_ref().unwrap().path();
        image.restore(root);
        self.medium = Some(Medium::at(root));
        self.cuts += 1;
    }

    pub fn save_memory_image(&self) -> Batch {
        let Directory::Memory(directory) = &self.directory else {
            panic!("expected memory")
        };
        let store = directory.open(Path::new("partition"), 1).unwrap();
        let mut rows = vec![];
        store
            .range(
                Range {
                    lo: std::ops::Bound::Unbounded,
                    hi: std::ops::Bound::Unbounded,
                    limit: usize::MAX,
                    reverse: false,
                },
                &mut |key, value| {
                    rows.push(Operation::Put(key.to_vec(), value.to_vec()));
                    true
                },
            )
            .unwrap();
        Batch::new(rows).unwrap()
    }

    pub fn restore_memory_image(&mut self, image: &Batch) {
        let Directory::Memory(directory) = &self.directory else {
            panic!("expected memory")
        };
        let path = Path::new("partition");
        directory.destroy(path).unwrap();
        directory
            .open(path, 1)
            .unwrap()
            .commit(image, Durability::Strict)
            .unwrap();
        self.cuts += 1;
    }

    pub fn fired(&self) -> Vec<Call> {
        self.controls.borrow().fired.clone()
    }

    pub fn stopped(&self) -> bool {
        self.controls.borrow().stopped.is_some()
    }

    pub fn flush_trace(&mut self) {
        let ops = self.controls.borrow().trace();
        self.boundaries += ops.len();
        self.syncs += ops
            .iter()
            .filter(|op| matches!(op, NativeOp::Sync(_) | NativeOp::Directory(_)))
            .count();
        if let Some(medium) = &mut self.medium {
            medium.step(&ops);
        }
    }

    pub fn opened_image(&mut self) {
        self.flush_trace();
        if self.medium.is_none() && matches!(self.directory, Directory::Native(_)) {
            self.medium = Some(Medium::at(self.root.as_ref().unwrap().path()));
        }
    }

    pub fn power_pending(&self) -> bool {
        self.controls
            .borrow()
            .stopped
            .as_ref()
            .is_some_and(|stop| stop.power.is_some())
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
