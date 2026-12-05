#![forbid(unsafe_code)]

// Build the actual subject modules in the test target so their fault constructors
// exist only in tests. The reference remains a separately compiled dependency.
#[cfg(test)]
extern crate self as snapback6_core;
#[cfg(test)]
#[path = "../../core/src/client.rs"]
mod client;
#[cfg(test)]
#[path = "../../core/src/drafts.rs"]
mod drafts;
#[cfg(test)]
#[path = "../../core/src/journal.rs"]
mod journal;
#[cfg(test)]
#[path = "../../core/src/notes.rs"]
mod notes;
#[cfg(test)]
#[path = "../../core/src/wire.rs"]
pub mod wire;
#[cfg(test)]
pub use client::{Client, Error, Handle, Op, Status, Write, WriteState};
#[cfg(test)]
pub use drafts::Draft;
#[cfg(test)]
pub use notes::Note;
#[cfg(test)]
#[path = "../../stub/src/lib.rs"]
#[allow(dead_code)] // The walk judges packets and never calls the subject's row inspector.
mod stub;

#[cfg(test)]
mod compare;
#[cfg(test)]
mod doors;
#[cfg(test)]
mod events;
#[cfg(test)]
mod generator;
#[cfg(test)]
mod host;
#[cfg(test)]
mod medium;
#[cfg(test)]
mod search;
#[cfg(test)]
mod store_child;
#[cfg(test)]
mod surface;
#[cfg(test)]
mod trace;
#[cfg(test)]
mod world;
