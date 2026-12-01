//! Development carriage for Notes over plain HTTP, without accounts or TLS.

#![forbid(unsafe_code)]

use std::{
    env,
    fs::{File, TryLockError},
    io::{self, Write},
    net::{Shutdown, SocketAddr, TcpListener},
    path::{Path, PathBuf},
    process::ExitCode,
};

use snapback4_core::{RuntimeError, ids, store};
use store::Store;

mod http;

// The conformance runner also uses these engine modules directly.
#[allow(dead_code)]
#[path = "../../../snapback4/crates/snapback4-core/src/engine/numbered2/ledger.rs"]
mod ledger;
#[allow(dead_code)]
#[path = "../../../snapback4/crates/snapback4-core/src/engine/numbered2/packets.rs"]
mod packets;
#[allow(dead_code)]
#[path = "../../../snapback4/crates/snapback4-core/src/engine/numbered2/server.rs"]
mod server;

use packets::Request;
use server::{DATA_LOCK_FILE, Limits, Server};

const USAGE: &str = "Development carriage (plain HTTP, no accounts or TLS)\n    Usage: snapback6-serve --data <existing-dir> --listen <address> --incarnation <n>\n    Optional limits: --run 64 --kept 192 --rows 256 --gone 256";

struct Config {
    data: PathBuf,
    listen: SocketAddr,
    incarnation: u64,
    limits: Limits,
}

impl Config {
    fn parse(args: impl Iterator<Item = String>) -> Result<Self, String> {
        let mut pairs = std::collections::BTreeMap::new();
        let mut args = args.peekable();
        while let Some(flag) = args.next() {
            if !matches!(
                flag.as_str(),
                "--data" | "--listen" | "--incarnation" | "--run" | "--kept" | "--rows" | "--gone"
            ) {
                return Err(format!("unknown option {flag}"));
            }
            if args.peek().is_none_or(|value| value.starts_with("--")) {
                return Err(format!("missing value for {flag}"));
            }
            if pairs.insert(flag.clone(), args.next().unwrap()).is_some() {
                return Err(format!("repeated option {flag}"));
            }
        }
        let mut take = |flag| pairs.remove(flag).ok_or_else(|| format!("missing {flag}"));
        let data = PathBuf::from(take("--data")?);
        let listen = take("--listen")?
            .parse()
            .map_err(|_| "invalid --listen address")?;
        let incarnation = take("--incarnation")?
            .parse()
            .map_err(|_| "invalid --incarnation")?;
        let mut limit = |flag, default| match pairs.remove(flag) {
            Some(value) => match value.parse::<u16>() {
                Ok(n) if n > 0 => Ok(n),
                _ => Err(format!("{flag} must be a positive 16-bit integer")),
            },
            None => Ok(default),
        };
        Ok(Self {
            data,
            listen,
            incarnation,
            limits: Limits {
                run: limit("--run", 64)?,
                kept: limit("--kept", 192)?,
                rows: limit("--rows", 256)?,
                gone: limit("--gone", 256)?,
            },
        })
    }
}

fn shipped_store(path: &Path) -> Result<Store, RuntimeError> {
    let store = Store::open(path)?;
    let conn = store.test_support_conn();
    let journal: String = conn.query_row("PRAGMA journal_mode", [], |row| row.get(0))?;
    assert_eq!(journal, "wal");
    let synchronous: u8 = conn.query_row("PRAGMA synchronous", [], |row| row.get(0))?;
    assert_eq!(synchronous, 2);
    Ok(store)
}

fn serve(config: Config) -> Result<(), Box<dyn std::error::Error>> {
    // Keep the lock file in place so every start locks the same file.
    let data_lock = File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(config.data.join(DATA_LOCK_FILE))
        .map_err(|error| format!("cannot open lock in {}: {error}", config.data.display()))?;
    match data_lock.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => {
            return Err(format!("already serving {}", config.data.display()).into());
        }
        Err(TryLockError::Error(error)) => {
            return Err(format!("cannot lock {}: {error}", config.data.display()).into());
        }
    }
    let mut server = Server::open_persistent(
        &config.data,
        shipped_store,
        config.incarnation,
        config.limits,
    )?;
    let listener = TcpListener::bind(config.listen)?;
    println!("{}", listener.local_addr()?);
    io::stdout().flush()?;
    let max_request = Request::max_encoded_len(config.limits.run);
    for connection in listener.incoming() {
        let mut socket = connection?;
        if let Err(error) = http::serve(&mut socket, &mut server, max_request) {
            eprintln!("development carriage: {error}");
        }
        // Discard queued input in the socket before close so it can deliver the response.
        let _ = socket.shutdown(Shutdown::Read);
    }
    Ok(())
}

fn main() -> ExitCode {
    let mut args = env::args().skip(1).peekable();
    if args.peek().is_some_and(|flag| flag == "--help") {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    let config = match Config::parse(args) {
        Ok(config) => config,
        Err(error) => {
            eprintln!("{error}\n{USAGE}");
            return ExitCode::FAILURE;
        }
    };
    match serve(config) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("development carriage: {error}");
            ExitCode::FAILURE
        }
    }
}
