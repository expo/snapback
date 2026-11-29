#![forbid(unsafe_code)]

mod client;
mod journal;
mod notes;

pub use client::{Client, Error, Flight, Handle, Status};
pub use snapback6_core::{
    Draft, Note, Op, Refusal,
    wire::{Content, Edit, Installation, WriteId},
};
use std::collections::BTreeMap;

pub const REQUEST_LIMIT: usize = 64;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Write {
    pub id: WriteId,
    pub edit: Edit,
}

impl Write {
    pub fn digest(&self) -> [u8; 32] {
        journal::digest(&self.edit)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Request {
    pub installation: Installation,
    pub stamp: u64,
    pub writes: Vec<Write>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Verdict {
    Accepted,
    Refused(Refusal),
}

/// The image and the listed decisions must come from the same committed server cut.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Response {
    pub stamp: u64,
    pub rows: BTreeMap<String, Content>,
    pub verdicts: BTreeMap<WriteId, Verdict>,
}

#[cfg(test)]
mod tests;
