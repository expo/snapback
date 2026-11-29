#![forbid(unsafe_code)]

mod client;
mod drafts;
mod journal;
mod notes;
pub mod wire;

pub use client::{Client, Error, Handle, Status};
pub use drafts::Draft;
pub use notes::Note;
pub use wire::Refusal;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Op {
    Add { title: String },
    Replace { id: String, title: String },
    Remove { id: String },
    Append { id: String, text: String },
}
