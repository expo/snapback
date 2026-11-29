use exact_store_api::{Batch, Durability, Range, Refusal, Space, Store, StoreDirectory, Value};
use exact_store_file_host::NativeDirectory;
use exact_store_sqlite::SqliteDirectory;
use std::{
    cell::RefCell,
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
    rc::Rc,
};

#[derive(Clone, Copy, Debug)]
pub(super) enum Kind {
    SQLite,
    Native,
}

pub(super) const BOTH: [Kind; 2] = [Kind::SQLite, Kind::Native];

pub(super) struct Location(pub PathBuf);

impl Location {
    pub(super) fn new(name: &str, kind: Kind) -> Self {
        let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/poll");
        fs::create_dir_all(&base).unwrap();
        for n in 0.. {
            let path = base.join(format!("{}-{name}-{kind:?}-{n}", std::process::id()));
            match fs::create_dir(&path) {
                Ok(()) => return Self(path),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(err) => panic!("test directory: {err}"),
            }
        }
        unreachable!()
    }

    pub(super) fn store(&self) -> PathBuf {
        self.0.join("store")
    }
}

impl Drop for Location {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

#[derive(Default)]
pub(super) struct Counts {
    pub calls: [usize; 5],
    pub keys: usize,
    pub misses: usize,
    pub read_bytes: usize,
    pub staged: usize,
    pub staged_bytes: usize,
    pub strict: usize,
    pub relaxed: usize,
    pub maintenance: usize,
    pub space: usize,
    pub families: BTreeMap<&'static str, [usize; 3]>,
}

impl Counts {
    pub(super) fn print(&self, kind: Kind, label: &str) {
        println!(
            "{kind:?} {label}: {:?} / {} ({}) / {} / {} / {} / {} / {}",
            self.calls,
            self.keys,
            self.misses,
            self.read_bytes,
            self.staged,
            self.staged_bytes,
            self.strict,
            self.relaxed
        );
        println!("  families [reads, misses, staged]: {:?}", self.families);
        assert_eq!((self.maintenance, self.space), (0, 0));
    }
}

pub(super) type Tally = Rc<RefCell<Counts>>;

pub(super) struct Meter {
    store: Box<dyn Store>,
    tally: Tally,
    pub boundary: Option<fn(&str)>,
}

impl Meter {
    pub(super) fn open(path: &Path, kind: Kind, tally: Tally) -> Self {
        let store: Box<dyn Store> = match kind {
            Kind::SQLite => Box::new(SqliteDirectory::open_exclusive(path, 1).unwrap()),
            Kind::Native => {
                let directory = NativeDirectory::new(1, Default::default());
                Box::new(
                    if path.exists() {
                        directory.open(path, 1)
                    } else {
                        directory.create(path, 0, 1)
                    }
                    .unwrap(),
                )
            }
        };
        tally.borrow_mut().calls[0] += 1;
        Self {
            store,
            tally,
            boundary: None,
        }
    }

    fn read(&self, key: &[u8], value: Option<&[u8]>) {
        let mut tally = self.tally.borrow_mut();
        let miss = usize::from(value.is_none());
        tally.keys += 1;
        tally.misses += miss;
        tally.read_bytes += value.map_or(0, |v| key.len() + v.len());
        let family = tally.families.entry(family(key)).or_default();
        family[0] += 1;
        family[1] += miss;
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
        [b'S', 1, _, _, _, _, b'h', ..] => "head",
        [b'S', 1, _, _, _, _, b's', ..] => "token",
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
        ] => "pending",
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
            b'V',
            ..,
        ] => "verdict",
        _ => "other",
    }
}

impl Store for Meter {
    fn get(&self, key: &[u8]) -> Result<Option<Value>, Refusal> {
        self.tally.borrow_mut().calls[1] += 1;
        let result = self.store.get(key)?;
        self.read(key, result.as_deref());
        Ok(result)
    }

    fn get_many(&self, keys: &[&[u8]]) -> Result<Vec<Option<Value>>, Refusal> {
        self.tally.borrow_mut().calls[2] += 1;
        let values = self.store.get_many(keys)?;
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
        self.tally.borrow_mut().calls[3] += 1;
        self.store.range(range, &mut |key, value| {
            self.read(key, Some(value));
            visit(key, value)
        })
    }

    fn commit(&mut self, batch: &Batch, durability: Durability) -> Result<(), Refusal> {
        if let Some(boundary) = self.boundary {
            assert_eq!(durability, Durability::Strict);
            boundary("before");
        }
        self.store.commit(batch, durability)?;
        if let Some(boundary) = self.boundary {
            boundary("after");
        }
        let mut tally = self.tally.borrow_mut();
        tally.calls[4] += 1;
        match durability {
            Durability::Strict => tally.strict += 1,
            Durability::Relaxed => tally.relaxed += 1,
        }
        for (key, value) in batch.entries() {
            tally.staged += 1;
            tally.staged_bytes +=
                exact_store_api::ENTRY_HEADER_BYTES + key.len() + value.map_or(0, <[u8]>::len);
            tally.families.entry(family(key)).or_default()[2] += 1;
        }
        Ok(())
    }

    fn maintain(&mut self) -> Result<bool, Refusal> {
        self.tally.borrow_mut().maintenance += 1;
        self.store.maintain()
    }

    fn space(&self) -> Result<Space, Refusal> {
        self.tally.borrow_mut().space += 1;
        self.store.space()
    }
}
