//! In-process Notes wire v1 entry. The parent compiles it only into core's tests.

#[path = "../../../../../../snapback6/crates/walk/src/doors/api.rs"]
mod doors;
#[path = "../../../../../../snapback6/crates/core/src/wire.rs"]
#[allow(dead_code)] // The shared codec also contains client prediction helpers.
mod wire;

mod exchange;
mod program;
mod tests;

use crate::{Engine, RuntimeError};
use notes_reference::ServerError;
use wire::{Edit, Installation, Outcome, Request, chain_start};

#[derive(Debug)]
enum Error {
    Protocol(ServerError),
    Engine(RuntimeError),
}

impl From<ServerError> for Error {
    fn from(value: ServerError) -> Self {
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
}

impl Server {
    fn new(engine: Engine, incarnation: u64) -> Self {
        Self {
            engine,
            incarnation,
        }
    }

    fn initialize(&mut self, peer: Installation) -> Result<(), RuntimeError> {
        let tx = self.engine.store.transaction()?;
        let ledger = tx.numbered()?;
        ledger.initialize()?;
        ledger.register(&peer, &chain_start(peer, self.incarnation))?;
        tx.commit()
    }

    fn register(&mut self, peer: Installation) -> Result<(), RuntimeError> {
        let tx = self.engine.store.transaction()?;
        tx.numbered()?
            .register(&peer, &chain_start(peer, self.incarnation))?;
        tx.commit()
    }

    fn respond_v1(&mut self, bytes: &[u8], after_images: impl FnOnce()) -> Result<Vec<u8>, Error> {
        let request = Request::decode(bytes).map_err(|_| ServerError::InvalidPacket)?;
        if request.incarnation != self.incarnation {
            return Err(ServerError::WrongPeer.into());
        }
        if request.run.is_empty() && request.ack == 0 {
            let tx = self.engine.store.read_transaction()?;
            let reply = exchange::read(&tx, &request, after_images)?;
            tx.rollback()?;
            Ok(reply)
        } else {
            let (host, store) = program::host_and_store(&mut self.engine);
            // The host needs only the evaluator's fields. Borrow the writer
            // separately, with the same admission fence as a serial batch.
            exchange::send(host, store, &request)
        }
    }

    fn other(&mut self, edit: &Edit) -> Result<(), Error> {
        edit.validate_id().map_err(|_| ServerError::InvalidPacket)?;
        let (host, store) = program::host_and_store(&mut self.engine);
        let tx = store.transaction()?;
        let verdict = program::run(&host, &tx, edit, "other", 0)?;
        match verdict {
            Outcome::Accepted { wrote: true } => {
                let ledger = tx.numbered()?;
                let cut = exchange::next_cut(ledger.cut()?)?;
                ledger.mark_change(edit.id(), cut)?;
                ledger.set_cut(cut)?;
            }
            Outcome::Accepted { wrote: false } => {}
            Outcome::Refused(reason) => {
                return Err(ServerError::OtherWriterRefused(reason as u8).into());
            }
        }
        tx.commit()?;
        Ok(())
    }
}
