//! In-process Notes wire v2 and the adapter for the original engine tests.

mod ledger;
mod packets;
mod server;
mod tests;

use std::path::PathBuf;

use notes_reference_compare::{
    check::{Stopped, Wire},
    wire::Limits,
};

use crate::store::Store;
use server::Exchange;

struct Server<const COMMIT_ONLY: bool = false>(server::Server);

fn target() -> PathBuf {
    std::env::var_os("NUMBERED2_DB_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target"))
}

impl From<Limits> for server::Limits {
    fn from(limits: Limits) -> Self {
        let Limits {
            run,
            kept,
            rows,
            gone,
        } = limits;
        Self {
            run,
            kept,
            rows,
            gone,
        }
    }
}

impl<const COMMIT_ONLY: bool> Wire for Server<COMMIT_ONLY> {
    fn start(incarnation: u64, limits: Limits, position: u64) -> Self {
        Self(server::Server::start(
            &target(),
            Store::open,
            incarnation,
            limits.into(),
            position,
        ))
    }

    fn register(&mut self, installation: [u8; 16]) {
        self.0.register(installation);
    }

    fn request(&mut self, bytes: &[u8]) -> Vec<u8> {
        self.0.exchange(Exchange::Request(bytes), true)
    }

    fn other(&mut self, bytes: &[u8]) -> Vec<u8> {
        self.0.exchange(Exchange::Other(bytes), true)
    }

    fn restart(&mut self) {
        self.0.restart();
    }

    fn stopped(&mut self, call: Stopped<'_>, choice: u64) {
        let call = match call {
            Stopped::Request(bytes) => Exchange::Request(bytes),
            Stopped::Other(bytes) => Exchange::Other(bytes),
        };
        self.0.exchange(call, COMMIT_ONLY || choice & 1 == 0);
        self.restart();
    }
}
