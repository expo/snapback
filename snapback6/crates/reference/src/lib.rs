#![forbid(unsafe_code)]

mod client;
mod image;
mod install;
mod observations;
mod server;
pub mod stimulus;
pub mod wire;

pub use client::{Action, Model};
pub use image::{Commit, CommitResult, HostFault, StoreTrace};
pub use observations::{ClientError, Handle, OpenFault, Status, ViewRow, Write};
pub use server::{ServerError, Turn};

use std::collections::BTreeMap;

pub type WriteId = [u8; 16];
pub type Chain = [u8; 32];
type Rows = BTreeMap<String, Row>;
type Check<T = ()> = Result<T, String>;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Row {
    pub title: String,
    pub body: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Edit {
    Add(String, String),
    Replace(String, String),
    Remove(String),
    Append(String, String),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Verdict {
    Wrote,
    Unchanged,
    Either,
    Refused(u8),
}

impl Edit {
    fn apply(&self, rows: &mut Rows, deciding: bool) -> Verdict {
        use Verdict::*;
        if deciding
            && matches!(self, Self::Add(_, title) | Self::Replace(_, title) if title.len() > 64)
        {
            return Refused(1);
        }
        let before = if deciding {
            rows.get(self.id()).cloned()
        } else {
            None
        };
        match self {
            Self::Add(id, title) => {
                if rows.contains_key(id) {
                    return Refused(3);
                }
                rows.insert(
                    id.clone(),
                    Row {
                        title: title.clone(),
                        body: String::new(),
                    },
                );
            }
            Self::Replace(id, title) => {
                let Some(row) = rows.get_mut(id) else {
                    return Refused(2);
                };
                row.title.clone_from(title);
            }
            Self::Remove(id) => {
                return if rows.remove(id).is_some() {
                    Wrote
                } else if deciding {
                    Either
                } else {
                    Unchanged
                };
            }
            Self::Append(id, text) => {
                let Some(row) = rows.get_mut(id) else {
                    return Refused(2);
                };
                if row.body.len() + text.len() > 256 {
                    return Refused(6);
                }
                row.body.push_str(text);
            }
        }
        if deciding && before.as_ref() == rows.get(self.id()) {
            Either
        } else {
            Wrote
        }
    }

    pub fn id(&self) -> &str {
        match self {
            Self::Add(id, _) | Self::Replace(id, _) | Self::Remove(id) | Self::Append(id, _) => id,
        }
    }
}

fn require(ok: bool, message: impl FnOnce() -> String) -> Check {
    if ok { Ok(()) } else { Err(message()) }
}

#[cfg(test)]
#[test]
fn has_no_subject_dependency() {
    let manifest = include_str!("../Cargo.toml");
    assert_eq!(
        manifest
            .lines()
            .filter(|line| line.starts_with('['))
            .collect::<Vec<_>>(),
        ["[package]", "[dependencies]"]
    );
    let dependencies: Vec<_> = manifest
        .lines()
        .skip_while(|line| *line != "[dependencies]")
        .skip(1)
        .filter(|line| !line.trim().is_empty())
        .collect();
    assert_eq!(dependencies, [r#"sha2 = "=0.10.9""#]);
}
