use exact_store_api::{Batch, Durability, Range, Refusal, Space, Store, StoreDirectory, Value};
use exact_store_file_host::NativeDirectory;
use exact_store_sqlite::SqliteDirectory;
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
    rc::Rc,
};

#[derive(Clone, Copy, Debug)]
pub(crate) enum Kind {
    SQLite,
    Native,
}

pub(crate) const BOTH: [Kind; 2] = [Kind::SQLite, Kind::Native];

pub(crate) struct Location(PathBuf);

impl Location {
    pub(crate) fn new(test: &str, kind: Kind) -> Self {
        let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/road1");
        fs::create_dir_all(&base).unwrap();
        for attempt in 0.. {
            let dir = base.join(format!("{}-{test}-{kind:?}-{attempt}", std::process::id()));
            match fs::create_dir(&dir) {
                Ok(()) => return Self(dir),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => panic!("cannot create test directory: {error}"),
            }
        }
        unreachable!()
    }

    pub(crate) fn copy_store_to(&self, other: &Self) {
        fn copy_directory(from: &Path, to: &Path) {
            fs::create_dir(to).unwrap();
            for entry in fs::read_dir(from).unwrap() {
                let entry = entry.unwrap();
                let target = to.join(entry.file_name());
                if entry.file_type().unwrap().is_dir() {
                    copy_directory(&entry.path(), &target);
                } else {
                    fs::copy(entry.path(), target).unwrap();
                }
            }
        }
        copy_directory(&self.path(), &other.path());
    }

    fn path(&self) -> PathBuf {
        self.0.join("store")
    }
}

impl Drop for Location {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

#[derive(Default)]
pub(crate) struct Counts {
    pub(crate) open: usize,
    pub(crate) get: usize,
    pub(crate) gather: usize,
    pub(crate) range: usize,
    pub(crate) commit: usize,
    pub(crate) maintenance: usize,
    pub(crate) space: usize,
    pub(crate) read: usize,
    pub(crate) misses: usize,
    pub(crate) read_bytes: usize,
    pub(crate) staged: usize,
    pub(crate) staged_bytes: usize,
    pub(crate) strict: usize,
    pub(crate) relaxed: usize,
    pub(crate) by_family: BTreeMap<&'static str, Family>,
}

#[derive(Debug, Default)]
pub(crate) struct Family {
    read: usize,
    missed: usize,
    staged: usize,
    bytes_staged: usize,
}

pub(crate) type Tally = Rc<RefCell<Counts>>;
pub(crate) type Fault = Rc<Cell<Option<usize>>>;

#[derive(Clone)]
pub(crate) struct Meter {
    backend: Rc<RefCell<Box<dyn Store>>>,
    counts: Tally,
    fail_after: Fault,
}

impl Meter {
    pub(crate) fn open(location: &Location, kind: Kind, counts: Tally, fail_after: Fault) -> Self {
        let path = location.path();
        let backend: Box<dyn Store> = match kind {
            Kind::SQLite => Box::new(SqliteDirectory::open_exclusive(&path, 1).unwrap()),
            Kind::Native => {
                let directory = NativeDirectory::new(1, Default::default());
                Box::new(
                    if path.exists() {
                        directory.open(&path, 1)
                    } else {
                        directory.create(&path, 0, 1)
                    }
                    .unwrap(),
                )
            }
        };
        counts.borrow_mut().open += 1;
        Self {
            backend: Rc::new(RefCell::new(backend)),
            counts,
            fail_after,
        }
    }

    fn read(&self, key: &[u8], value: Option<&[u8]>) {
        let mut c = self.counts.borrow_mut();
        c.read += 1;
        c.misses += usize::from(value.is_none());
        c.read_bytes += value.map_or(0, |v| key.len() + v.len());
        let family = c.by_family.entry(family(key)).or_default();
        family.read += 1;
        family.missed += usize::from(value.is_none());
    }
}

fn family(key: &[u8]) -> &'static str {
    match key {
        [b'C', 1, 0, 0, 0, 2, 1, ..] => "draft primary",
        [b'C', 1, 0, 0, 0, 2, 2, ..] => "draft order",
        [b'C', 1, 0, 0, 0, 2, 3, ..] => "draft coverage",
        [b'C', 1, _, _, _, _, 1, ..] => "primary",
        [b'C', 1, _, _, _, _, 2, ..] => "order",
        [b'C', 1, _, _, _, _, 3, ..] => "coverage",
        [b'C', 1, _, _, _, _, 7, ..] => "layout",
        [b'S', 1, _, _, _, _, b'h', ..] => "head",
        [b'S', 1, _, _, _, _, b's', ..] => "state",
        [
            b'S',
            1,
            _,
            _,
            _,
            _,
            b'r',
            b'e',
            b'c',
            b'o',
            b'r',
            b'd',
            b'/',
            b'I',
            ..,
        ] => "intent",
        [
            b'S',
            1,
            _,
            _,
            _,
            _,
            b'r',
            b'e',
            b'c',
            b'o',
            b'r',
            b'd',
            b'/',
            b'R',
            ..,
        ] => "refusal",
        _ => "other",
    }
}

impl Store for Meter {
    fn get(&self, key: &[u8]) -> Result<Option<Value>, Refusal> {
        self.counts.borrow_mut().get += 1;
        let value = self.backend.borrow().get(key)?;
        self.read(key, value.as_deref());
        Ok(value)
    }

    fn get_many(&self, keys: &[&[u8]]) -> Result<Vec<Option<Value>>, Refusal> {
        self.counts.borrow_mut().gather += 1;
        let values = self.backend.borrow().get_many(keys)?;
        for (key, value) in keys.iter().zip(&values) {
            self.read(key, value.as_deref());
        }
        Ok(values)
    }

    fn range(
        &self,
        range: Range<'_>,
        visit: &mut dyn FnMut(&[u8], &[u8]) -> bool,
    ) -> Result<(), Refusal> {
        self.counts.borrow_mut().range += 1;
        self.backend.borrow().range(range, &mut |key, value| {
            self.read(key, Some(value));
            visit(key, value)
        })
    }

    fn commit(&mut self, batch: &Batch, durability: Durability) -> Result<(), Refusal> {
        self.counts.borrow_mut().commit += 1;
        if let Some(left) = self.fail_after.get() {
            if left == 0 {
                self.fail_after.set(None);
                return Err(Refusal::HostFailure(
                    "fixture stopped before commit".to_owned(),
                ));
            }
            self.fail_after.set(Some(left - 1));
        }
        self.backend.borrow_mut().commit(batch, durability)?;
        let mut c = self.counts.borrow_mut();
        match durability {
            Durability::Strict => c.strict += 1,
            Durability::Relaxed => c.relaxed += 1,
        }
        for (key, value) in batch.entries() {
            let bytes =
                exact_store_api::ENTRY_HEADER_BYTES + key.len() + value.map_or(0, <[u8]>::len);
            c.staged += 1;
            c.staged_bytes += bytes;
            let family = c.by_family.entry(family(key)).or_default();
            family.staged += 1;
            family.bytes_staged += bytes;
        }
        Ok(())
    }

    fn maintain(&mut self) -> Result<bool, Refusal> {
        self.counts.borrow_mut().maintenance += 1;
        self.backend.borrow_mut().maintain()
    }

    fn space(&self) -> Result<Space, Refusal> {
        self.counts.borrow_mut().space += 1;
        self.backend.borrow().space()
    }
}
