//! In-process Notes wire v1 entry. The parent compiles it only into core's tests.

mod custody;
mod exchange;
mod packets;
mod program;
mod tests;

use self::{custody::Custody, exchange::Schedule};
use crate::{Engine, RuntimeError, store_port::AnyStore};
use packets::{Edit, Installation, Outcome, Request, chain_start};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

#[derive(Debug)]
enum RefusedExchange {
    InvalidPacket,
    WrongPeer,
    WrongBase,
    TooManyChanges,
    Exhausted,
    OtherWriterRefused(packets::Refusal),
}

#[derive(Debug)]
enum Error {
    Protocol(RefusedExchange),
    Engine(RuntimeError),
    Interrupted,
}

impl From<RefusedExchange> for Error {
    fn from(value: RefusedExchange) -> Self {
        Self::Protocol(value)
    }
}

impl From<RuntimeError> for Error {
    fn from(value: RuntimeError) -> Self {
        Self::Engine(value)
    }
}

struct Server {
    engine: Engine,
    incarnation: u64,
    custody: Arc<Custody>,
}

impl Server {
    fn create(
        mut engine: Engine,
        witness: &Path,
        incarnation: u64,
        peer: Installation,
    ) -> Result<Self, RuntimeError> {
        let database = engine
            .store
            .database_path()
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
            .ok_or_else(|| {
                RuntimeError::Store("numbered test profile requires a file store".into())
            })?;
        let custody = Custody::initialize(&database, witness, incarnation, || {
            let tx = engine.store.transaction()?;
            let ledger = tx.numbered()?;
            ledger.initialize()?;
            ledger.register(&peer, incarnation, &chain_start(peer, incarnation))?;
            tx.commit()
        })?;
        Ok(Self {
            engine,
            incarnation,
            custody: Arc::new(custody),
        })
    }

    fn open(database: &Path, witness: &Path) -> Result<Self, RuntimeError> {
        let custody = Custody::open(database, witness)?;
        let incarnation = custody.incarnation();
        let engine = Engine::open_at(AnyStore::open(database)?, program::NOW)?;
        Ok(Self {
            engine,
            incarnation,
            custody: Arc::new(custody),
        })
    }

    fn detached(&self) -> Result<Self, RuntimeError> {
        Ok(Self {
            engine: self.engine.reader()?,
            incarnation: self.incarnation,
            custody: self.custody.clone(),
        })
    }

    fn register(&mut self, peer: Installation) -> Result<(), RuntimeError> {
        let tx = self.engine.store.transaction()?;
        tx.numbered()?.register(
            &peer,
            self.incarnation,
            &chain_start(peer, self.incarnation),
        )?;
        tx.commit()
    }

    fn respond_v1(&mut self, bytes: &[u8], after_images: impl FnOnce()) -> Result<Vec<u8>, Error> {
        self.respond_v1_at(bytes, after_images, Schedule::Complete)
    }

    // The walk can place an edit before the reply snapshot or stop before exposure.
    fn respond_v1_at(
        &mut self,
        bytes: &[u8],
        after_images: impl FnOnce(),
        schedule: Schedule<'_>,
    ) -> Result<Vec<u8>, Error> {
        let request = Request::decode(bytes).map_err(|_| RefusedExchange::InvalidPacket)?;
        if request.incarnation != self.incarnation {
            return Err(RefusedExchange::WrongPeer.into());
        }
        let reply =
            if request.run.is_empty() && request.ack == 0 && matches!(schedule, Schedule::Complete)
            {
                let tx = self.engine.store.read_transaction()?;
                let reply = exchange::read(&tx, &request, after_images)?;
                tx.rollback()?;
                reply
            } else {
                let (host, store) = program::host_and_store(&mut self.engine);
                // The host needs only the evaluator's fields. Borrow the writer
                // separately, with the same admission fence as a serial batch.
                exchange::send(host, store, &request, schedule)?
            };
        if matches!(schedule, Schedule::Stop(_)) {
            return Err(Error::Interrupted);
        }
        self.custody.expose(reply.cut)?;
        Ok(reply.bytes)
    }

    fn other(&mut self, edit: &Edit) -> Result<(), Error> {
        edit.validate_id()
            .map_err(|_| RefusedExchange::InvalidPacket)?;
        let (host, store) = program::host_and_store(&mut self.engine);
        let tx = store.transaction()?;
        let wrote = match program::run(&host, &tx, edit, "other", 0)? {
            Outcome::Accepted { wrote } => wrote,
            Outcome::Refused(reason) => {
                return Err(RefusedExchange::OtherWriterRefused(reason).into());
            }
        };
        let ledger = tx.numbered()?;
        let cut = exchange::next_cut(ledger.cut()?)?;
        if wrote {
            ledger.mark_change(edit.id(), cut)?;
        }
        ledger.set_cut(cut)?;
        tx.commit()?;
        self.custody.expose(cut)?;
        Ok(())
    }
}
