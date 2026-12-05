//! The stopped-copy fixture keeps its incarnation outside the deployment.

use crate::{RuntimeError, store_port::AnyStore};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    io::Write,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::Mutex,
};

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
struct Database {
    path: PathBuf,
    device: u64,
    inode: u64,
}

impl Database {
    fn identify(path: &Path) -> Result<Self, RuntimeError> {
        let path = path.canonicalize().map_err(file_error)?;
        let meta = fs::metadata(&path).map_err(file_error)?;
        if !meta.is_file() {
            return Err(RuntimeError::Store(
                "numbered database must be a file".into(),
            ));
        }
        Ok(Self {
            path,
            device: meta.dev(),
            inode: meta.ino(),
        })
    }

    fn stored(&self) -> Result<(String, u64), RuntimeError> {
        let mut store = AnyStore::open_read_only(&self.path)?;
        let tx = store.read_transaction()?;
        let store_id = tx.store_id()?;
        let cut = tx.numbered()?.cut()?;
        tx.rollback()?;
        Ok((store_id, cut))
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Record {
    database: Database,
    store_id: String,
    incarnation: u64,
    exposed: u64,
}

struct Lease {
    path: PathBuf,
    _lock: File,
}

impl Lease {
    fn acquire(path: &Path, database: &Database) -> Result<Self, RuntimeError> {
        let Some((parent, name)) = path.parent().zip(path.file_name()) else {
            return Err(RuntimeError::Store("invalid incarnation file path".into()));
        };
        let parent = parent.canonicalize().map_err(file_error)?;
        if parent.starts_with(database.path.parent().unwrap()) {
            return Err(RuntimeError::Store(
                "incarnation file must live outside the copied deployment".into(),
            ));
        }
        let path = parent.join(name);
        let mut lock_path = path.as_os_str().to_owned();
        lock_path.push(".lock");
        let lock = crate::private_fs::file(Path::new(&lock_path), false).map_err(file_error)?;
        lock.try_lock()
            .map_err(|error| RuntimeError::Store(format!("numbered incarnation lease: {error}")))?;
        Ok(Self { path, _lock: lock })
    }

    fn read(&self) -> Result<Record, RuntimeError> {
        crate::private_fs::existing_file(&self.path).map_err(file_error)?;
        let bytes = fs::read(&self.path).map_err(|error| {
            RuntimeError::Store(format!("numbered incarnation record unavailable: {error}"))
        })?;
        serde_json::from_slice(&bytes)
            .map_err(|error| RuntimeError::Store(format!("invalid incarnation record: {error}")))
    }

    fn replace(&self, record: &Record) -> Result<(), RuntimeError> {
        let bytes = serde_json::to_vec(record)
            .map_err(|error| RuntimeError::Store(format!("encode incarnation record: {error}")))?;
        let tmp = self
            .path
            .with_extension(format!("new-{:016x}", crate::ids::seed()));
        let mut file = crate::private_fs::file(&tmp, true).map_err(file_error)?;
        let result: std::io::Result<()> = (|| {
            file.write_all(&bytes)?;
            file.sync_all()?;
            fs::rename(&tmp, &self.path)?;
            File::open(self.path.parent().unwrap())?.sync_all()?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(tmp);
        }
        result.map_err(file_error)
    }
}

pub(super) struct Custody {
    lease: Lease,
    record: Mutex<Record>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct RestoreReceipt {
    pub incarnation: u64,
    /// Inclusive range of cuts that might already have been exposed.
    pub lost_cuts: Option<(u64, u64)>,
}

impl Custody {
    pub(super) fn initialize(
        database: &Path,
        witness: &Path,
        incarnation: u64,
        install: impl FnOnce() -> Result<(), RuntimeError>,
    ) -> Result<Self, RuntimeError> {
        let database = Database::identify(database)?;
        let lease = Lease::acquire(witness, &database)?;
        if lease.path.try_exists().map_err(file_error)? {
            return Err(RuntimeError::Store(
                "incarnation record already exists".into(),
            ));
        }
        install()?;
        let (store_id, exposed) = database.stored()?;
        let record = Record {
            database,
            store_id,
            incarnation,
            exposed,
        };
        lease.replace(&record)?;
        Ok(Self {
            lease,
            record: Mutex::new(record),
        })
    }

    pub(super) fn open(database: &Path, witness: &Path) -> Result<Self, RuntimeError> {
        let database = Database::identify(database)?;
        let lease = Lease::acquire(witness, &database)?;
        let record = lease.read()?;
        let (store_id, cut) = database.stored()?;
        if store_id != record.store_id {
            return Err(RuntimeError::Store("numbered store lineage changed".into()));
        }
        if cut < record.exposed {
            return Err(RuntimeError::Store(format!(
                "numbered store ends at cut {cut} after exposure through {}; use the stopped restore procedure",
                record.exposed
            )));
        }
        if database != record.database {
            return Err(RuntimeError::Store(
                "numbered database was copied or replaced; use the stopped restore procedure"
                    .into(),
            ));
        }
        Ok(Self {
            lease,
            record: Mutex::new(record),
        })
    }

    pub(super) fn incarnation(&self) -> u64 {
        self.record.lock().unwrap().incarnation
    }

    pub(super) fn expose(&self, cut: u64) -> Result<(), RuntimeError> {
        let mut record = self.record.lock().unwrap();
        if cut > record.exposed {
            let next = Record {
                exposed: cut,
                ..record.clone()
            };
            self.lease.replace(&next)?;
            *record = next;
        }
        Ok(())
    }

    // @ref LLP 3000.043#4-the-wire-a-response-says-what-it-includes — restore advances the incarnation outside the stopped copy and reports a missing exposed suffix.
    pub(super) fn restore_stopped(
        database: &Path,
        witness: &Path,
    ) -> Result<RestoreReceipt, RuntimeError> {
        let database = Database::identify(database)?;
        let lease = Lease::acquire(witness, &database)?;
        let previous = lease.read()?;
        let (store_id, cut) = database.stored()?;
        if store_id != previous.store_id {
            return Err(RuntimeError::Store(
                "numbered restore has different store lineage".into(),
            ));
        }
        let incarnation = previous
            .incarnation
            .checked_add(1)
            .ok_or_else(|| RuntimeError::Store("numbered incarnation exhausted".into()))?;
        let lost_cuts = (cut < previous.exposed).then(|| (cut + 1, previous.exposed));
        lease.replace(&Record {
            database,
            store_id,
            incarnation,
            exposed: cut,
        })?;
        Ok(RestoreReceipt {
            incarnation,
            lost_cuts,
        })
    }
}

fn file_error(error: std::io::Error) -> RuntimeError {
    RuntimeError::Store(format!("numbered incarnation file: {error}"))
}
