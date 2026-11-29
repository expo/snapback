//! Headless strictly-frozen-clock simulator speaking the newline-delimited JSON
//! `SimBackend` protocol (`snapback4 sim`).
//!
//! Runs the real `snapback4_core::Engine` over a private temporary SQLite store
//! with zero wall-clock reads, enabling external UI explorers to drive multi-replica
//! schedules, inject revocations/restarts, and branch via `snapshot`/`restore`.

use crate::project::Project;
use crate::verbs::Options;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value as Json};
use snapback4_core::device_protocol::DeviceEngine;
use snapback4_core::{wire, Context, Engine, Store, Value, WriteState};
use snapback4_lang::Bound;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

const DEFAULT_CLOCK_MS: u64 = 1_700_000_000_000;

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case", tag = "op")]
enum Request {
    Provenance,
    Reset {
        seed: u64,
        clock_ms: u64,
    },
    SetClock {
        clock_ms: u64,
    },
    HandleRequest {
        #[allow(dead_code)]
        replica: u32,
        request: HttpRequest,
    },
    InjectFault {
        fault: Fault,
    },
    Snapshot,
    Restore {
        id: u64,
    },
}

#[derive(Deserialize)]
struct HttpRequest {
    method: String,
    path: String,
    #[serde(default)]
    headers: BTreeMap<String, String>,
    #[serde(default)]
    body: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case", tag = "fault")]
enum Fault {
    ServerCrashRestart,
    RevokeSession { subject: String },
    RevokeScope { scope: String, subject: String },
    AdoptSchema {
        #[allow(dead_code)]
        generation: u64,
    },
    DiskFsyncFail,
    Custom { name: String, payload_json: String },
}

#[derive(Serialize)]
struct HttpResponse {
    status: u16,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    headers: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    body: String,
}

#[derive(Serialize)]
#[serde(rename_all = "kebab-case", tag = "kind")]
enum Reply {
    Ok,
    Provenance { provenance: Json },
    Response { response: HttpResponse },
    Snapshot { id: Option<u64> },
    Error { error: ReplyError },
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "kebab-case", tag = "error")]
enum ReplyError {
    Io { message: String },
    Protocol { message: String },
    Rejected { code: String, message: String },
    Unsupported { message: String },
}

struct SnapshotMeta {
    dir: PathBuf,
    clock_ms: i64,
    revoked_sessions: BTreeSet<String>,
    revoked_scopes: BTreeSet<(String, String)>,
}

struct SimHarness {
    project: Project,
    bound: Bound,
    root: PathBuf,
    active_db: PathBuf,
    engine: Option<Engine>,
    clock_ms: i64,
    revoked_sessions: BTreeSet<String>,
    revoked_scopes: BTreeSet<(String, String)>,
    snapshots: BTreeMap<u64, SnapshotMeta>,
    next_snapshot: u64,
}

impl Drop for SimHarness {
    fn drop(&mut self) {
        self.engine = None;
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl SimHarness {
    fn new(project: Project, bound: Bound, clock_ms: u64) -> Result<Self, String> {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("snapback4-sim-{}-{seq}", std::process::id()));
        std::fs::create_dir_all(&root).map_err(|e| e.to_string())?;
        let active_db = root.join("active.sqlite");
        let mut harness = Self {
            project,
            bound,
            root,
            active_db,
            engine: None,
            clock_ms: clock_ms as i64,
            revoked_sessions: BTreeSet::new(),
            revoked_scopes: BTreeSet::new(),
            snapshots: BTreeMap::new(),
            next_snapshot: 1,
        };
        harness.reset(0, clock_ms).map_err(|e| format!("{e:?}"))?;
        Ok(harness)
    }

    fn provenance(&self) -> Json {
        let info = DeviceEngine::current();
        json!({
            "name": "snapback4-sim",
            "version": info.version,
            "capabilities": info.capabilities,
            "frozen_clock": true,
            "assumed_protocols": ["snapback4-http-v1", "sim-http-jsonl-v1"],
        })
    }

    fn reset(&mut self, _seed: u64, clock_ms: u64) -> Result<(), ReplyError> {
        self.engine = None;
        remove_sqlite_files(&self.active_db);
        for snap in self.snapshots.values() {
            let _ = std::fs::remove_dir_all(&snap.dir);
        }
        self.snapshots.clear();
        self.next_snapshot = 1;
        self.revoked_sessions.clear();
        self.revoked_scopes.clear();
        self.clock_ms = clock_ms as i64;
        let store = Store::open(&self.active_db).map_err(store_err)?;
        let programs = self.bound.programs.iter().map(|p| p.program.clone());
        let engine = Engine::new_at(store, self.bound.schema.clone(), programs, self.clock_ms)
            .map_err(runtime_err)?;
        self.engine = Some(engine);
        Ok(())
    }

    fn reopen(&mut self) -> Result<(), ReplyError> {
        self.engine = None;
        let store = Store::open(&self.active_db).map_err(store_err)?;
        let engine = Engine::open_at(store, self.clock_ms).map_err(runtime_err)?;
        self.engine = Some(engine);
        Ok(())
    }

    fn snapshot(&mut self) -> Result<u64, ReplyError> {
        let id = self.next_snapshot;
        self.next_snapshot += 1;
        let snap_dir = self.root.join(format!("snap-{id}"));
        std::fs::create_dir_all(&snap_dir).map_err(io_err)?;
        self.engine = None;
        copy_sqlite_files(&self.active_db, &snap_dir.join("active.sqlite")).map_err(io_err)?;
        self.snapshots.insert(
            id,
            SnapshotMeta {
                dir: snap_dir,
                clock_ms: self.clock_ms,
                revoked_sessions: self.revoked_sessions.clone(),
                revoked_scopes: self.revoked_scopes.clone(),
            },
        );
        self.reopen()?;
        Ok(id)
    }

    fn restore(&mut self, id: u64) -> Result<(), ReplyError> {
        let Some(meta) = self.snapshots.get(&id) else {
            return Err(ReplyError::Rejected {
                code: "E_SNAPSHOT".into(),
                message: format!("unknown snapshot {id}"),
            });
        };
        let snap_db = meta.dir.join("active.sqlite");
        let clock_ms = meta.clock_ms;
        let revoked_sessions = meta.revoked_sessions.clone();
        let revoked_scopes = meta.revoked_scopes.clone();
        self.engine = None;
        remove_sqlite_files(&self.active_db);
        copy_sqlite_files(&snap_db, &self.active_db).map_err(io_err)?;
        self.clock_ms = clock_ms;
        self.revoked_sessions = revoked_sessions;
        self.revoked_scopes = revoked_scopes;
        self.reopen()?;
        Ok(())
    }

    fn inject_fault(&mut self, fault: Fault) -> Result<(), ReplyError> {
        match fault {
            Fault::ServerCrashRestart => self.reopen(),
            Fault::RevokeSession { subject } => {
                self.revoked_sessions.insert(subject.clone());
                self.revoked_sessions.insert(normalize_principal(&subject));
                Ok(())
            }
            Fault::RevokeScope { scope, subject } => {
                if let Some(rest) = scope.strip_prefix("delete:")
                    && let Some((table, id)) = rest.split_once(':')
                {
                    let engine = self.engine.as_mut().ok_or_else(engine_closed)?;
                    engine
                        .seed_delete_at(table, id, self.clock_ms)
                        .map_err(runtime_err)?;
                }
                self.revoked_scopes
                    .insert((scope.clone(), subject.clone()));
                self.revoked_scopes
                    .insert((scope, normalize_principal(&subject)));
                Ok(())
            }
            Fault::AdoptSchema { .. } => {
                let bound = self.project.compile().map_err(io_err)?;
                if !bound.diagnostics.is_empty() {
                    return Err(ReplyError::Rejected {
                        code: "E_SCHEMA".into(),
                        message: bound.diagnostics[0].to_string(),
                    });
                }
                let engine = self.engine.as_mut().ok_or_else(engine_closed)?;
                let programs = bound.programs.iter().map(|p| p.program.clone());
                engine
                    .adopt_at(bound.schema.clone(), programs, self.clock_ms)
                    .map_err(runtime_err)?;
                self.bound = bound;
                Ok(())
            }
            Fault::DiskFsyncFail => Err(ReplyError::Unsupported {
                message: "disk-fsync-fail is not modeled on the SQLite sim harness".into(),
            }),
            Fault::Custom { name, payload_json } => {
                if name == "delete-row" {
                    let parsed: Json = serde_json::from_str(&payload_json).map_err(|e| {
                        ReplyError::Protocol {
                            message: format!("invalid delete-row payload: {e}"),
                        }
                    })?;
                    let table = parsed["table"].as_str().unwrap_or_default();
                    let id = parsed["id"].as_str().unwrap_or_default();
                    let engine = self.engine.as_mut().ok_or_else(engine_closed)?;
                    engine
                        .seed_delete_at(table, id, self.clock_ms)
                        .map_err(runtime_err)?;
                    Ok(())
                } else {
                    Err(ReplyError::Unsupported {
                        message: format!("unknown custom fault `{name}`"),
                    })
                }
            }
        }
    }

    fn handle_request(&mut self, request: HttpRequest) -> Result<HttpResponse, ReplyError> {
        let viewer = viewer_from_headers(&request.headers);
        let (path, query) = request
            .path
            .split_once('?')
            .map_or((request.path.as_str(), ""), |pair| pair);
        let method = request.method.to_ascii_uppercase();

        if path != "/" && path != "/seed" && self.revoked_sessions.contains(&viewer) {
            return Ok(json_response(
                401,
                json!({ "denied": { "code": "E_AUTH", "family": "auth", "message": "session revoked" } }),
            ));
        }
        if let Some(scope) = header_ci(&request.headers, "x-snapback-scope")
            && self
                .revoked_scopes
                .contains(&(scope.to_owned(), viewer.clone()))
        {
            return Ok(json_response(
                403,
                json!({
                    "denied": {
                        "code": "E_AUTH",
                        "family": "auth",
                        "message": format!("scope `{scope}` revoked for `{viewer}`"),
                    },
                    "tombstone": { "scope": scope, "subject": viewer },
                }),
            ));
        }

        match (method.as_str(), path) {
            ("GET", "/") => Ok(json_response(
                200,
                crate::schema_export::export_snapback(&self.bound),
            )),
            ("GET", "/schema") => {
                let engine = self.engine.as_ref().ok_or_else(engine_closed)?;
                let schema = self.bound.schema.public_projection();
                let programs = snapback4_lang::emit::backend_programs(&self.bound);
                Ok(json_response(
                    200,
                    json!({
                        "generation": engine.generation(),
                        "device_compatibility": snapback4_core::device_protocol::compatibility(&schema),
                        "schema": schema,
                        "programs": programs,
                    }),
                ))
            }
            ("POST", "/seed") => self.handle_seed(&request.body),
            ("GET", "/sync") => self.handle_sync(&viewer, query),
            ("POST", p) if p.starts_with("/q/") => {
                self.handle_query(&viewer, &p[3..], &request.body)
            }
            ("POST", p) if p.starts_with("/m/") => {
                self.handle_mutation(&viewer, &p[3..], &request.body)
            }
            _ => Ok(json_response(
                404,
                json!({ "denied": { "code": "E_ROUTE", "family": "route", "message": format!("unknown route {method} {path}") } }),
            )),
        }
    }

    fn handle_seed(&mut self, body: &str) -> Result<HttpResponse, ReplyError> {
        let parsed: Json = match serde_json::from_str(body) {
            Ok(v) => v,
            Err(e) => {
                return Ok(json_response(
                    400,
                    json!({ "denied": { "code": "E_INPUT", "family": "input", "message": format!("invalid seed JSON: {e}") } }),
                ));
            }
        };
        let mut rows: Vec<(String, Value)> = Vec::new();
        if let Some(arr) = parsed.as_array() {
            for item in arr {
                let Some(table) = item.get("table").and_then(Json::as_str) else {
                    return Ok(json_response(
                        400,
                        json!({ "denied": { "code": "E_INPUT", "family": "input", "message": "seed item requires `table`" } }),
                    ));
                };
                let row = item.get("row").unwrap_or(&Json::Null);
                let val = match json_to_row(&self.bound.schema, table, row) {
                    Ok(v) => v,
                    Err(msg) => {
                        return Ok(json_response(
                            400,
                            json!({ "denied": { "code": "E_INPUT", "family": "input", "message": msg } }),
                        ));
                    }
                };
                rows.push((table.to_owned(), val));
            }
        } else if let Some(obj) = parsed.as_object() {
            for (table, list) in obj {
                let Some(items) = list.as_array() else {
                    return Ok(json_response(
                        400,
                        json!({ "denied": { "code": "E_INPUT", "family": "input", "message": format!("seed table `{table}` must be an array") } }),
                    ));
                };
                for item in items {
                    let val = match json_to_row(&self.bound.schema, table, item) {
                        Ok(v) => v,
                        Err(msg) => {
                            return Ok(json_response(
                                400,
                                json!({ "denied": { "code": "E_INPUT", "family": "input", "message": msg } }),
                            ));
                        }
                    };
                    rows.push((table.clone(), val));
                }
            }
        }
        let engine = self.engine.as_mut().ok_or_else(engine_closed)?;
        match engine.seed_at(rows, self.clock_ms) {
            Ok(seq) => Ok(json_response(200, json!({ "ok": true, "seq": seq }))),
            Err(error) => Ok(json_response(400, json!({ "denied": error.refusal() }))),
        }
    }

    fn handle_query(&mut self, viewer: &str, op: &str, body: &str) -> Result<HttpResponse, ReplyError> {
        let parsed = parse_body_or_empty(body);
        let raw_args = parsed.get("args").unwrap_or(&parsed);
        let engine = self.engine.as_mut().ok_or_else(engine_closed)?;
        let args = match args_of(engine, op, raw_args) {
            Ok(args) => args,
            Err(why) => {
                return Ok(json_response(
                    400,
                    json!({ "denied": { "code": "E_INPUT", "family": "input", "message": why } }),
                ));
            }
        };
        match engine.query(op, Context::new(viewer, args).at(self.clock_ms)) {
            Ok(outcome) => Ok(json_response(
                200,
                json!({
                    "data": wire::to_json(&outcome.data),
                    "complete": outcome.complete,
                    "seq": outcome.seq,
                    "next": outcome.next,
                }),
            )),
            Err(refusal) => {
                let status = if refusal.code == "E_AUTH" { 403 } else { 400 };
                Ok(json_response(status, json!({ "denied": refusal })))
            }
        }
    }

    fn handle_mutation(
        &mut self,
        viewer: &str,
        op: &str,
        body: &str,
    ) -> Result<HttpResponse, ReplyError> {
        let parsed = parse_body_or_empty(body);
        let raw_args = parsed.get("args").unwrap_or(&parsed).clone();
        let write_id = parsed
            .get("id")
            .and_then(Json::as_str)
            .map(str::to_owned);
        let new_ids: Vec<String> = parsed
            .get("newIds")
            .and_then(Json::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Json::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let engine = self.engine.as_mut().ok_or_else(engine_closed)?;
        let args = match args_of(engine, op, &raw_args) {
            Ok(args) => args,
            Err(why) => {
                return Ok(json_response(
                    400,
                    json!({ "state": "failed", "why": { "code": "E_INPUT", "family": "input", "message": why } }),
                ));
            }
        };
        match engine.mutate(
            op,
            write_id.as_deref(),
            Context::new(viewer, args)
                .at(self.clock_ms)
                .with_ids(new_ids)
                .with_wire_args(raw_args),
        ) {
            Ok(outcome) => match outcome.state {
                WriteState::Sent { seq, result } => Ok(json_response(
                    200,
                    json!({
                        "state": "sent",
                        "id": write_id,
                        "seq": seq,
                        "result": wire::to_json(&result),
                        "replayed": outcome.replayed,
                        "generation": engine.generation(),
                    }),
                )),
                WriteState::Failed { why, .. } => {
                    let status = if why.code == "E_AUTH" { 403 } else { 400 };
                    Ok(json_response(
                        status,
                        json!({
                            "state": "failed",
                            "id": write_id,
                            "why": why,
                            "generation": engine.generation(),
                        }),
                    ))
                }
            },
            Err(error) => {
                let refusal = error.refusal();
                let status = if refusal.code == "E_AUTH" { 403 } else { 400 };
                Ok(json_response(
                    status,
                    json!({ "state": "failed", "id": write_id, "why": refusal }),
                ))
            }
        }
    }

    fn handle_sync(&mut self, viewer: &str, query: &str) -> Result<HttpResponse, ReplyError> {
        let from_seq = query
            .split('&')
            .filter_map(|part| part.split_once('='))
            .find_map(|(k, v)| (k == "from").then(|| v.parse::<u64>().ok()).flatten())
            .unwrap_or(0);
        let engine = self.engine.as_mut().ok_or_else(engine_closed)?;
        if from_seq == 0 {
            match engine.snapshot_at(viewer, self.clock_ms) {
                Ok((events, watermark)) => {
                    let events: Vec<Json> = events
                        .iter()
                        .map(|e| {
                            json!({
                                "table": e.table,
                                "kind": e.kind.word(),
                                "id": e.id,
                                "data": e.data.as_ref().map(wire::to_json),
                                "seq": watermark,
                            })
                        })
                        .collect();
                    Ok(json_response(
                        200,
                        json!({
                            "snapshot": true,
                            "events": events,
                            "watermark": watermark,
                            "more": false,
                            "generation": engine.generation(),
                        }),
                    ))
                }
                Err(error) => Ok(json_response(400, json!({ "denied": error.refusal() }))),
            }
        } else {
            match engine.stream_at(viewer, from_seq, 200, self.clock_ms) {
                Ok(page) => {
                    let events: Vec<Json> = page
                        .events
                        .iter()
                        .map(|e| {
                            json!({
                                "table": e.table,
                                "kind": e.kind,
                                "id": e.id,
                                "data": e.data.as_ref().map(wire::to_json),
                                "seq": e.seq,
                            })
                        })
                        .collect();
                    Ok(json_response(
                        200,
                        json!({
                            "snapshot": false,
                            "events": events,
                            "watermark": page.watermark,
                            "more": page.more,
                            "generation": engine.generation(),
                        }),
                    ))
                }
                Err(error) => Ok(json_response(400, json!({ "denied": error.refusal() }))),
            }
        }
    }

    fn dispatch(&mut self, request: Request) -> Reply {
        match request {
            Request::Provenance => Reply::Provenance {
                provenance: self.provenance(),
            },
            Request::Reset { seed, clock_ms } => match self.reset(seed, clock_ms) {
                Ok(()) => Reply::Ok,
                Err(error) => Reply::Error { error },
            },
            Request::SetClock { clock_ms } => {
                self.clock_ms = clock_ms as i64;
                Reply::Ok
            }
            Request::HandleRequest { request, .. } => match self.handle_request(request) {
                Ok(response) => Reply::Response { response },
                Err(error) => Reply::Error { error },
            },
            Request::InjectFault { fault } => match self.inject_fault(fault) {
                Ok(()) => Reply::Ok,
                Err(error) => Reply::Error { error },
            },
            Request::Snapshot => match self.snapshot() {
                Ok(id) => Reply::Snapshot { id: Some(id) },
                Err(error) => Reply::Error { error },
            },
            Request::Restore { id } => match self.restore(id) {
                Ok(()) => Reply::Ok,
                Err(error) => Reply::Error { error },
            },
        }
    }
}

pub fn command(options: &Options) -> i32 {
    let start = match options.positionals.first() {
        Some(dir) => Path::new(dir).to_path_buf(),
        None => match std::env::current_dir() {
            Ok(dir) => dir,
            Err(error) => {
                eprintln!("sim: cannot determine current directory: {error}");
                return 2;
            }
        },
    };
    let clock_ms = match options.flags.get("clock") {
        Some(text) => match text.parse::<u64>() {
            Ok(ms) => ms,
            Err(_) => {
                eprintln!("E_INPUT: sim --clock expects Unix milliseconds, got `{text}`");
                return 2;
            }
        },
        None => DEFAULT_CLOCK_MS,
    };
    let Some(project) = Project::locate(&start) else {
        eprintln!("sim: no snapback/*.q found at or above {}", start.display());
        return 2;
    };
    let bound = match project.compile() {
        Ok(bound) => bound,
        Err(error) => {
            eprintln!("sim: failed to read sources: {error}");
            return 2;
        }
    };
    if !bound.diagnostics.is_empty() {
        for problem in &bound.diagnostics {
            eprintln!("sim: {problem}");
        }
        return 1;
    }
    let mut harness = match SimHarness::new(project, bound, clock_ms) {
        Ok(h) => h,
        Err(error) => {
            eprintln!("sim: failed to initialize engine: {error}");
            return 1;
        }
    };
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let reply = match serde_json::from_str::<Request>(trimmed) {
            Ok(req) => harness.dispatch(req),
            Err(error) => Reply::Error {
                error: ReplyError::Protocol {
                    message: format!("invalid request JSON: {error}"),
                },
            },
        };
        if writeln!(out, "{}", serde_json::to_string(&reply).unwrap()).is_err() {
            break;
        }
        let _ = out.flush();
    }
    0
}

fn args_of(engine: &Engine, op: &str, json: &Json) -> Result<BTreeMap<String, Value>, String> {
    let program = engine
        .program(op)
        .ok_or_else(|| format!("unknown op {op}"))?;
    let mut args = BTreeMap::new();
    if let Json::Object(fields) = json {
        for (name, value) in fields {
            let kind = program
                .args
                .get(name)
                .ok_or_else(|| format!("{op} takes no {name}"))?;
            args.insert(name.clone(), wire::from_json(kind, value)?);
        }
    }
    Ok(args)
}

fn json_to_row(
    schema: &snapback4_core::Schema,
    table: &str,
    json: &Json,
) -> Result<Value, String> {
    let def = schema
        .table(table)
        .ok_or_else(|| format!("unknown table `{table}`"))?;
    wire::row_from_json(def, json)
}

fn parse_body_or_empty(body: &str) -> Json {
    if body.trim().is_empty() {
        json!({})
    } else {
        serde_json::from_str(body).unwrap_or_else(|_| json!({}))
    }
}

fn header_ci<'a>(headers: &'a BTreeMap<String, String>, key: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v.as_str())
}

fn normalize_principal(raw: &str) -> String {
    if raw.is_empty() || raw.contains(':') || raw == snapback4_core::SYSTEM_PRINCIPAL {
        raw.to_owned()
    } else {
        format!("dev:{raw}")
    }
}

fn viewer_from_headers(headers: &BTreeMap<String, String>) -> String {
    if let Some(v) = header_ci(headers, "x-snapback-viewer") {
        return normalize_principal(v);
    }
    if let Some(p) = header_ci(headers, "x-snapback-persona") {
        return normalize_principal(p);
    }
    String::new()
}

fn json_response(status: u16, body: Json) -> HttpResponse {
    let mut headers = BTreeMap::new();
    headers.insert("content-type".into(), "application/json".into());
    HttpResponse {
        status,
        headers,
        body: body.to_string(),
    }
}

fn remove_sqlite_files(base: &Path) {
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let mut s = base.as_os_str().to_os_string();
        s.push(suffix);
        let _ = std::fs::remove_file(PathBuf::from(s));
    }
}

fn copy_sqlite_files(from: &Path, to: &Path) -> std::io::Result<()> {
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let mut src = from.as_os_str().to_os_string();
        src.push(suffix);
        let src_path = PathBuf::from(src);
        if src_path.exists() {
            let mut dst = to.as_os_str().to_os_string();
            dst.push(suffix);
            std::fs::copy(&src_path, PathBuf::from(dst))?;
        }
    }
    Ok(())
}

fn io_err(error: std::io::Error) -> ReplyError {
    ReplyError::Io {
        message: error.to_string(),
    }
}

fn store_err(error: snapback4_core::RuntimeError) -> ReplyError {
    ReplyError::Io {
        message: error.to_string(),
    }
}

fn runtime_err(error: snapback4_core::RuntimeError) -> ReplyError {
    let r = error.refusal();
    ReplyError::Rejected {
        code: r.code,
        message: r.message,
    }
}

fn engine_closed() -> ReplyError {
    ReplyError::Io {
        message: "simulator engine is not open".into(),
    }
}
