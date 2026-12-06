//! Snapback 6 Tier-3 multi-partition data plane (`LLP 5000` §11 Steps 1–2):
//! dynamic partitions (`by account`, `by root`), platform-owned membership with
//! last-owner guard and `through` inheritance, account→partition directory log,
//! in-memory partition stamps (`LLP 5000` §9), server-managed lazy segments,
//! pure-Rust reference server, SQLite parity server, and `P1`–`P15` conformance oracle.

#![forbid(unsafe_code)]

pub mod oracle;
pub mod reference;
pub mod sim;
pub mod sqlite;
pub mod types;
