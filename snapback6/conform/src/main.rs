use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

use exact_sync_conformance::check::{self, Checked, Held, Make, Miss, Stopped, Wire};
use exact_sync_conformance::history::Call;
use exact_sync_conformance::wire::Limits;
use exact_sync_conformance::{describe_call, describe_reply};
use snapback4_core::{RuntimeError, ids, store};
use store::Store;

#[path = "../../../snapback4/crates/snapback4-core/src/engine/numbered2/ledger.rs"]
mod ledger;
#[path = "../../../snapback4/crates/snapback4-core/src/engine/numbered2/packets.rs"]
mod packets;
#[path = "../../../snapback4/crates/snapback4-core/src/engine/numbered2/server.rs"]
mod server;

use server::Exchange;

struct Sqlite<const FULL: bool>(server::Server);

fn open<const FULL: bool>(path: &Path) -> Result<Store, RuntimeError> {
    let store = Store::open(path)?;
    let conn = store.test_support_conn();
    let journal: String = conn.query_row("PRAGMA journal_mode", [], |row| row.get(0))?;
    assert_eq!(journal, "wal");
    if !FULL {
        conn.execute_batch("PRAGMA synchronous = NORMAL")?;
    }
    let synchronous: u8 = conn.query_row("PRAGMA synchronous", [], |row| row.get(0))?;
    assert_eq!(synchronous, if FULL { 2 } else { 1 });
    Ok(store)
}

impl<const FULL: bool> Wire for Sqlite<FULL> {
    fn start(incarnation: u64, limits: Limits, position: u64) -> Self {
        let parent = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/databases");
        let Limits {
            run,
            kept,
            rows,
            gone,
        } = limits;
        Self(server::Server::start(
            &parent,
            open::<FULL>,
            incarnation,
            server::Limits {
                run,
                kept,
                rows,
                gone,
            },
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
        // SQL2's stop policy commits even choices and rolls back odd choices.
        self.0.exchange(call, choice & 1 == 0);
        self.restart();
    }
}

fn sqlite<const FULL: bool>(
    incarnation: u64,
    limits: Limits,
    position: u64,
) -> Vec<Box<dyn Checked>> {
    vec![Box::new(Held::<Sqlite<FULL>>::start(
        "numbered2",
        incarnation,
        limits,
        position,
    ))]
}

struct ProfilePair {
    full: Held<Sqlite<true>>,
    normal: Held<Sqlite<false>>,
}

impl Checked for ProfilePair {
    fn name(&self) -> &'static str {
        "numbered2 FULL"
    }

    fn call(&mut self, call: &Call) -> Result<Vec<u8>, Miss> {
        let full = self.full.call(call)?;
        let normal = self.normal.call(call)?;
        if full == normal {
            Ok(full)
        } else {
            Err(Miss {
                reply: full,
                expected: vec![normal],
            })
        }
    }

    fn held(&self) -> usize {
        self.full.held()
    }
}

fn profile_pair(incarnation: u64, limits: Limits, position: u64) -> Vec<Box<dyn Checked>> {
    vec![Box::new(ProfilePair {
        full: Held::start("numbered2 FULL", incarnation, limits, position),
        normal: Held::start("numbered2 NORMAL", incarnation, limits, position),
    })]
}

fn describe_miss(make: Make, incarnation: u64, limits: Limits, start: u64, calls: &[Call]) {
    let Some(found) = check::replay(make, incarnation, limits, start, calls) else {
        eprintln!("The first miss did not reproduce on replay.");
        return;
    };
    let (name, reply) = found.replies.into_iter().next().unwrap();
    let miss = reply.expect_err("numbered2 misses");
    let call = &calls[found.at];
    let (nearest, _, field) = check::nearest(call, &miss.reply, &miss.expected, limits);
    eprintln!(
        "First miss, call {} in the original history: {}",
        found.at + 1,
        describe_call(call, limits)
    );
    eprintln!("{name}: {}", describe_reply(call, &miss.reply, limits));
    eprintln!(
        "Nearest of {} expected replies: {}",
        miss.expected.len(),
        describe_reply(call, &nearest, limits)
    );
    eprintln!("First differing field: {field}");
}

fn run(profile: &str, make: Make, seeds: &[u64], limits: &[Limits], budget: usize) -> ExitCode {
    for &seed in seeds {
        for &limits in limits {
            let started = Instant::now();
            let written = std::cell::Cell::new(0);
            let result = check::hold_using(
                &[limits],
                seed,
                budget,
                |source, i, l, p| {
                    if matches!(source, check::HistorySource::Handwritten(_)) {
                        written.set(written.get() + 1);
                    }
                    make(i, l, p)
                },
                |history| {
                    if let Some(at) = history.differ_at {
                        describe_miss(
                            make,
                            history.incarnation,
                            limits,
                            history.start,
                            &history.calls[..=at],
                        );
                    }
                },
            );
            match result {
                Ok(passed) => println!(
                    "{profile} initial seed {seed}: {passed:?}, {} handwritten histories in {:.3}s",
                    written.get(),
                    started.elapsed().as_secs_f64()
                ),
                Err(failure) => {
                    if matches!(failure.source, check::HistorySource::Handwritten(_)) {
                        describe_miss(
                            make,
                            failure.incarnation,
                            limits,
                            failure.start,
                            &failure.shortened,
                        );
                    }
                    eprintln!("{profile} initial seed {seed}: {}", failure.decoded);
                    return ExitCode::FAILURE;
                }
            }
        }
    }
    ExitCode::SUCCESS
}

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    match (args.next().as_deref(), args.next()) {
        (Some("first"), None) => run(
            "NORMAL",
            sqlite::<false>,
            &[1],
            &Limits::CONFORMANCE,
            20_000,
        ),
        (Some("larger"), None) => run(
            "NORMAL",
            sqlite::<false>,
            &[1, 1001],
            &Limits::CONFORMANCE,
            200_000,
        ),
        (Some("shipped"), None) => {
            run("FULL and NORMAL", profile_pair, &[1], &[Limits::V1], 50_000)
        }
        _ => {
            eprintln!("usage: snapback6-conform first|larger|shipped");
            ExitCode::from(2)
        }
    }
}
