//! Generalized HTTP/1.1 front door for Snapback 6:
//! - Sync binary endpoint (`POST /v1/request`, `POST /v1/register`)
//! - First-party OAuth front door (`POST /auth/oauth/exchange`, `GET /auth/oauth/google/callback`,
//!   Apple `POST /auth/oauth/apple/callback` form_post -> `302` allowlisted deep-link redirect
//!   with one-time handoff code -> `POST /auth/oauth/redeem`, `POST /auth/link`, `POST /auth/logout`,
//!   `POST /auth/delete-account`, and built-in Google Play `GET /auth/delete-account` HTML page)
//! - Hard-fenced `public` `GET /fn/<name>` with response-bytes `ETag`, `304 Not Modified`,
//!   `Cache-Control`, zero guest minting, and zero header-based `426`
//! - Service endpoints (`POST /service/put`, `POST /service/backup`)

// @ref LLP 5000.003#d2-transactional-identity-doors-in-the-server--first-party-oauth-front-door-module — narrow OAuth front door supporting GET, form_post, 302, and deletion HTML page
use std::collections::BTreeMap;
use std::io::{BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::path::PathBuf;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rustls::{ServerConfig, ServerConnection, StreamOwned};
use snapback6_wire::row::{FieldValue, Row};
use snapback6_wire::{ClientVersion, Installation, codec, hex_encode, sha256};

use crate::auth_crypto::OAuthVerifier;
use crate::engine::{ScopedReadSnapshot, ServerEngine, ServerError};

/// Pluggable public §3.7 read function handler operating strictly over a server-scoped
/// `ScopedReadSnapshot` (amending LLP 5000 §3.7 & §7.4).
pub type PublicFnHandler = Box<
    dyn Fn(&ScopedReadSnapshot<'_>, &BTreeMap<String, String>) -> Result<serde_json::Value, ServerError>
        + Send
        + Sync,
>;

#[derive(Clone, Debug)]
struct OneTimeHandoff {
    provider: String,
    subject: String,
    refresh_token: Option<String>,
    expires_at: i64,
}

pub struct HttpServerState {
    pub engine: ServerEngine,
    pub allowlisted_redirect_scheme: String,
    handoff_codes: BTreeMap<String, OneTimeHandoff>,
    public_handlers: BTreeMap<String, PublicFnHandler>,
    oauth_verifier: Option<Arc<dyn OAuthVerifier>>,
}

impl HttpServerState {
    pub fn new(engine: ServerEngine, allowlisted_redirect_scheme: impl Into<String>) -> Self {
        Self {
            engine,
            allowlisted_redirect_scheme: allowlisted_redirect_scheme.into(),
            handoff_codes: BTreeMap::new(),
            public_handlers: BTreeMap::new(),
            oauth_verifier: None,
        }
    }

    pub fn register_public_fn(&mut self, name: impl Into<String>, handler: PublicFnHandler) {
        self.public_handlers.insert(name.into(), handler);
    }

    pub fn set_oauth_verifier(&mut self, verifier: Arc<dyn OAuthVerifier>) {
        self.oauth_verifier = Some(verifier);
    }
}

pub struct RunningServer {
    pub addr: SocketAddr,
    pub state: Arc<Mutex<HttpServerState>>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl RunningServer {
    pub fn start(state: HttpServerState) -> Result<Self, String> {
        Self::start_on(state, "127.0.0.1:0")
    }

    pub fn start_on(state: HttpServerState, bind_addr: &str) -> Result<Self, String> {
        let listener = TcpListener::bind(bind_addr).map_err(|e| e.to_string())?;
        listener.set_nonblocking(true).map_err(|e| e.to_string())?;
        let addr = listener.local_addr().map_err(|e| e.to_string())?;
        let shared = Arc::new(Mutex::new(state));
        let stop = Arc::new(AtomicBool::new(false));

        let shared_bg = Arc::clone(&shared);
        let stop_bg = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                        let _ = handle_connection(&mut stream, &shared_bg);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Ok(Self {
            addr,
            state: shared,
            stop,
            handle: Some(handle),
        })
    }

    /// Start an HTTPS listener backed by `rustls` using PEM certificate chain + private key.
    pub fn start_tls(
        state: HttpServerState,
        bind_addr: &str,
        cert_pem: &[u8],
        key_pem: &[u8],
    ) -> Result<Self, String> {
        let mut cert_reader = BufReader::new(cert_pem);
        let cert_chain = rustls_pemfile::certs(&mut cert_reader)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("parse TLS cert PEM: {e}"))?;
        if cert_chain.is_empty() {
            return Err("TLS cert PEM contains no certificates".into());
        }
        let mut key_reader = BufReader::new(key_pem);
        let key = rustls_pemfile::private_key(&mut key_reader)
            .map_err(|e| format!("parse TLS key PEM: {e}"))?
            .ok_or_else(|| "TLS key PEM contains no private key".to_string())?;

        let tls_cfg = Arc::new(
            ServerConfig::builder()
                .with_no_client_auth()
                .with_single_cert(cert_chain, key)
                .map_err(|e| format!("rustls ServerConfig: {e}"))?,
        );

        let listener = TcpListener::bind(bind_addr).map_err(|e| e.to_string())?;
        listener.set_nonblocking(true).map_err(|e| e.to_string())?;
        let addr = listener.local_addr().map_err(|e| e.to_string())?;
        let shared = Arc::new(Mutex::new(state));
        let stop = Arc::new(AtomicBool::new(false));

        let shared_bg = Arc::clone(&shared);
        let stop_bg = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((tcp, _)) => {
                        let _ = tcp.set_nonblocking(false);
                        let _ = tcp.set_read_timeout(Some(Duration::from_secs(5)));
                        let _ = tcp.set_write_timeout(Some(Duration::from_secs(5)));
                        if let Ok(conn) = ServerConnection::new(Arc::clone(&tls_cfg)) {
                            let mut tls = StreamOwned::new(conn, tcp);
                            let _ = handle_connection(&mut tls, &shared_bg);
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Ok(Self {
            addr,
            state: shared,
            stop,
            handle: Some(handle),
        })
    }
}

impl Drop for RunningServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

struct IncomingRequest {
    method: String,
    path: String,
    query: BTreeMap<String, String>,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

impl IncomingRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(&name.to_ascii_lowercase()).map(String::as_str)
    }

    fn bearer(&self) -> Option<&str> {
        self.header("authorization")?
            .strip_prefix("Bearer ")
            .map(str::trim)
    }

    fn client_version(&self) -> ClientVersion {
        ClientVersion {
            protocol_version: self
                .header("x-snapback-protocol")
                .and_then(|s| s.parse().ok())
                .unwrap_or(snapback6_wire::PROTOCOL_VERSION),
            schema_family: self
                .header("x-snapback-schema-family")
                .and_then(|s| s.parse().ok())
                .unwrap_or(1),
            schema_revision: self
                .header("x-snapback-schema-revision")
                .and_then(|s| s.parse().ok())
                .unwrap_or(1),
            app_build: self
                .header("x-snapback-client-build")
                .and_then(|s| s.parse().ok())
                .unwrap_or(1),
        }
    }
}

fn read_http_request<S: Read>(stream: &mut S) -> Result<IncomingRequest, String> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let head_end;
    loop {
        let n = stream.read(&mut chunk).map_err(|e| e.to_string())?;
        if n == 0 {
            return Err("unexpected EOF".into());
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            head_end = pos;
            break;
        }
        if buf.len() > 64 * 1024 {
            return Err("headers too large".into());
        }
    }
    let head_str = std::str::from_utf8(&buf[..head_end]).map_err(|_| "non-utf8 headers")?;
    let mut lines = head_str.split("\r\n");
    let first = lines.next().ok_or("missing request line")?;
    let mut parts = first.split_whitespace();
    let method = parts.next().ok_or("missing method")?.to_owned();
    let raw_target = parts.next().ok_or("missing target")?;
    let (path, query) = match raw_target.split_once('?') {
        Some((p, q)) => (p.to_owned(), parse_form_pairs(q)),
        None => (raw_target.to_owned(), BTreeMap::new()),
    };

    let mut headers = BTreeMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }
    let content_len: usize = headers
        .get("content-length")
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let mut body = buf[head_end + 4..].to_vec();
    while body.len() < content_len {
        let n = stream.read(&mut chunk).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    body.truncate(content_len);
    Ok(IncomingRequest {
        method,
        path,
        query,
        headers,
        body,
    })
}

fn parse_form_pairs(s: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for pair in s.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        map.insert(url_decode(k), url_decode(v));
    }
    map
}

fn url_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
        } else if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
                && let Ok(v) = u8::from_str_radix(hex, 16)
            {
                out.push(v);
                i += 3;
                continue;
            }
            out.push(bytes[i]);
            i += 1;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn write_response<S: Write>(
    stream: &mut S,
    status: u16,
    reason: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> Result<(), String> {
    let mut head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (k, v) in headers {
        head.push_str(k);
        head.push_str(": ");
        head.push_str(v);
        head.push_str("\r\n");
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).map_err(|e| e.to_string())?;
    if !body.is_empty() {
        stream.write_all(body).map_err(|e| e.to_string())?;
    }
    stream.flush().map_err(|e| e.to_string())
}

fn write_json<S: Write>(stream: &mut S, status: u16, value: &serde_json::Value) -> Result<(), String> {
    let body = serde_json::to_vec(value).unwrap();
    write_response(
        stream,
        status,
        status_reason(status),
        &[("Content-Type", "application/json")],
        &body,
    )
}

fn write_server_error<S: Write>(stream: &mut S, err: ServerError) -> Result<(), String> {
    match err {
        ServerError::UpdateRequired(info) => write_json(
            stream,
            426,
            &serde_json::json!({
                "denied": {
                    "code": "UPDATE_REQUIRED",
                    "minProtocol": info.min_protocol_version,
                    "minSchemaFamily": info.min_schema_family,
                    "minSchemaRevision": info.min_schema_revision,
                    "minBuild": info.min_app_build,
                    "updateUrl": info.update_url,
                    "message": info.message,
                }
            }),
        ),
        ServerError::AccountDeleted => write_json(
            stream,
            410,
            &serde_json::json!({ "denied": { "code": "ACCOUNT_DELETED" } }),
        ),
        ServerError::IdentityClaimed => write_json(
            stream,
            409,
            &serde_json::json!({ "denied": { "code": "E_IDENTITY_CLAIMED" } }),
        ),
        ServerError::SoleOwnerTransferRequired { blocking_partitions } => write_json(
            stream,
            409,
            &serde_json::json!({
                "denied": {
                    "code": "E_SOLE_OWNER_TRANSFER_REQUIRED",
                    "partitions": blocking_partitions,
                }
            }),
        ),
        ServerError::Auth(msg) => write_json(
            stream,
            401,
            &serde_json::json!({ "denied": { "code": "E_AUTH", "message": msg } }),
        ),
        ServerError::Forbidden(msg) => write_json(
            stream,
            403,
            &serde_json::json!({ "denied": { "code": "E_FORBIDDEN", "message": msg } }),
        ),
        ServerError::InvalidInput(msg) => write_json(
            stream,
            400,
            &serde_json::json!({ "denied": { "code": "E_INPUT", "message": msg } }),
        ),
        ServerError::Internal(msg) => write_json(
            stream,
            500,
            &serde_json::json!({ "denied": { "code": "E_INTERNAL", "message": msg } }),
        ),
    }
}

fn status_reason(code: u16) -> &'static str {
    match code {
        200 => "OK",
        302 => "Found",
        304 => "Not Modified",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        409 => "Conflict",
        410 => "Gone",
        426 => "Upgrade Required",
        _ => "Error",
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(1_700_000_000_000)
}

fn handle_connection<S: Read + Write>(
    stream: &mut S,
    shared: &Arc<Mutex<HttpServerState>>,
) -> Result<(), String> {
    let req = read_http_request(stream)?;
    let now = now_ms();
    let mut state = shared.lock().unwrap();

    // 0. Health probe (GET /healthz).
    if req.method == "GET" && req.path == "/healthz" {
        return write_json(
            stream,
            200,
            &serde_json::json!({
                "ok": true,
                "incarnation": state.engine.incarnation(),
                "position": state.engine.position(),
                "durablePosition": state.engine.durable_position(),
            }),
        );
    }

    // 1. Public GET /fn/<name>?... — ZERO auth, ZERO guest minting, ZERO header-based 426!
    if req.method == "GET" && let Some(fn_name) = req.path.strip_prefix("/fn/") {
        let Some(spec) = state.engine.schema().read_functions.get(fn_name).cloned() else {
            return write_json(stream, 404, &serde_json::json!({ "denied": { "code": "E_NOT_FOUND" } }));
        };
        let result = state.engine.run_public_read(fn_name, |snap| {
            let Some(handler) = state.public_handlers.get(fn_name) else {
                return Err(ServerError::Internal(format!("no handler for `{fn_name}`")));
            };
            handler(snap, &req.query)
        });
        return match result {
            Ok(val) => {
                // Canonical response-bytes ETag (never global store position! LLP 5000.004 D2).
                let body = serde_json::to_vec(&val).unwrap();
                let etag = format!("\"{}\"", hex_encode(&sha256(&body)));
                let cache_ctl = spec
                    .cache_control
                    .as_deref()
                    .unwrap_or("public, max-age=300");
                if req.header("if-none-match") == Some(etag.as_str()) {
                    return write_response(
                        stream,
                        304,
                        "Not Modified",
                        &[("ETag", &etag), ("Cache-Control", cache_ctl)],
                        b"",
                    );
                }
                write_response(
                    stream,
                    200,
                    "OK",
                    &[
                        ("Content-Type", "application/json"),
                        ("ETag", &etag),
                        ("Cache-Control", cache_ctl),
                    ],
                    &body,
                )
            }
            Err(e) => write_server_error(stream, e),
        };
    }

    // 2. Built-in Google Play web account-deletion HTML page (GET /auth/delete-account).
    if req.method == "GET" && req.path == "/auth/delete-account" {
        let html = "<!doctype html><html><body><h1>Delete Account</h1><form method=\"POST\" action=\"/auth/delete-account\"><button type=\"submit\">Delete My Account</button></form></body></html>";
        return write_response(
            stream,
            200,
            "OK",
            &[("Content-Type", "text/html; charset=utf-8")],
            html.as_bytes(),
        );
    }

    // 3. Google OAuth GET callback (?code=...&state=...) -> 302 deep-link with one-time handoff code.
    if req.method == "GET" && req.path == "/auth/oauth/google/callback" {
        let Some(code) = req.query.get("code").cloned() else {
            return write_server_error(stream, ServerError::InvalidInput("missing code".into()));
        };
        let Some(state_tok) = req.query.get("state").cloned() else {
            return write_server_error(stream, ServerError::InvalidInput("missing state".into()));
        };
        if state_tok.is_empty() {
            return write_server_error(stream, ServerError::InvalidInput("empty state".into()));
        }
        let handoff = format!("otc_{}", hex_encode(&sha256(format!("g:{code}:{now}").as_bytes()))[..24].to_owned());
        state.handoff_codes.insert(
            handoff.clone(),
            OneTimeHandoff {
                provider: "google".into(),
                subject: format!("google-sub:{code}"),
                refresh_token: None,
                expires_at: now + 60_000,
            },
        );
        let loc = format!("{}auth?code={handoff}&state={state_tok}", state.allowlisted_redirect_scheme);
        return write_response(stream, 302, "Found", &[("Location", &loc)], b"");
    }

    // 4. Apple OAuth POST form_post callback -> 302 deep-link with one-time handoff code.
    if req.method == "POST" && req.path == "/auth/oauth/apple/callback" {
        let form = parse_form_pairs(&String::from_utf8_lossy(&req.body));
        let Some(code) = form.get("code").cloned() else {
            return write_server_error(stream, ServerError::InvalidInput("missing code".into()));
        };
        let state_tok = form.get("state").cloned().unwrap_or_default();
        let subject = form
            .get("id_token_sub")
            .cloned()
            .unwrap_or_else(|| format!("apple-sub:{code}"));
        let handoff = format!("otc_{}", hex_encode(&sha256(format!("a:{code}:{now}").as_bytes()))[..24].to_owned());
        state.handoff_codes.insert(
            handoff.clone(),
            OneTimeHandoff {
                provider: "apple".into(),
                subject,
                refresh_token: Some(format!("apple-rt:{code}")),
                expires_at: now + 60_000,
            },
        );
        let loc = format!("{}auth?code={handoff}&state={state_tok}", state.allowlisted_redirect_scheme);
        return write_response(stream, 302, "Found", &[("Location", &loc)], b"");
    }

    // 5. Redeem single-use handoff code for bearer session (POST /auth/oauth/redeem).
    if req.method == "POST" && req.path == "/auth/oauth/redeem" {
        if let Err(info) = state.engine.check_client_version(&req.client_version()) {
            return write_server_error(stream, ServerError::UpdateRequired(info));
        }
        let val: serde_json::Value = serde_json::from_slice(&req.body)
            .map_err(|_| "invalid json")?;
        let Some(code) = val.get("code").and_then(|c| c.as_str()) else {
            return write_server_error(stream, ServerError::InvalidInput("missing code".into()));
        };
        let Some(entry) = state.handoff_codes.remove(code) else {
            return write_server_error(stream, ServerError::Auth("invalid or already-redeemed code".into()));
        };
        if entry.expires_at <= now {
            return write_server_error(stream, ServerError::Auth("handoff code expired".into()));
        }
        return match state.engine.resolve_or_create_by_identity(
            &entry.provider,
            &entry.subject,
            entry.refresh_token.as_deref(),
            now,
        ) {
            Ok(s) => write_json(
                stream,
                200,
                &serde_json::json!({
                    "account_id": s.account_id,
                    "token": s.token,
                    "incarnation": s.incarnation,
                    "is_new_account": s.is_new_account,
                }),
            ),
            Err(e) => write_server_error(stream, e),
        };
    }

    // 6. Native assertion exchange (POST /auth/oauth/exchange).
    if req.method == "POST" && req.path == "/auth/oauth/exchange" {
        if let Err(info) = state.engine.check_client_version(&req.client_version()) {
            return write_server_error(stream, ServerError::UpdateRequired(info));
        }
        let val: serde_json::Value = serde_json::from_slice(&req.body).map_err(|_| "invalid json")?;
        let (provider, subject, refresh) = match parse_assertion_json(
            &val,
            state.oauth_verifier.as_deref(),
            now / 1000,
        ) {
            Ok(v) => v,
            Err(e) => return write_server_error(stream, e),
        };
        return match state
            .engine
            .resolve_or_create_by_identity(&provider, &subject, refresh.as_deref(), now)
        {
            Ok(s) => write_json(
                stream,
                200,
                &serde_json::json!({
                    "account_id": s.account_id,
                    "token": s.token,
                    "incarnation": s.incarnation,
                    "is_new_account": s.is_new_account,
                }),
            ),
            Err(e) => write_server_error(stream, e),
        };
    }

    // 7. Authenticated link / logout / delete-account / register / sync.
    if req.method == "POST" && req.path == "/auth/link" {
        if let Err(info) = state.engine.check_client_version(&req.client_version()) {
            return write_server_error(stream, ServerError::UpdateRequired(info));
        }
        let Some(tok) = req.bearer() else {
            return write_server_error(stream, ServerError::Auth("missing bearer".into()));
        };
        let acct = match state.engine.resolve_session(tok, now) {
            Ok(a) => a,
            Err(e) => return write_server_error(stream, e),
        };
        let val: serde_json::Value = serde_json::from_slice(&req.body).map_err(|_| "invalid json")?;
        let (provider, subject, refresh) = match parse_assertion_json(
            &val,
            state.oauth_verifier.as_deref(),
            now / 1000,
        ) {
            Ok(v) => v,
            Err(e) => return write_server_error(stream, e),
        };
        return match state
            .engine
            .link_identity(&acct, &provider, &subject, refresh.as_deref())
        {
            Ok(()) => write_json(stream, 200, &serde_json::json!({ "ok": true })),
            Err(e) => write_server_error(stream, e),
        };
    }

    if req.method == "POST" && req.path == "/auth/logout" {
        let Some(tok) = req.bearer() else {
            return write_server_error(stream, ServerError::Auth("missing bearer".into()));
        };
        return match state.engine.revoke_session(tok) {
            Ok(()) => write_json(stream, 200, &serde_json::json!({ "ok": true })),
            Err(e) => write_server_error(stream, e),
        };
    }

    if req.method == "POST" && req.path == "/auth/delete-account" {
        let Some(tok) = req.bearer() else {
            return write_server_error(stream, ServerError::Auth("missing bearer".into()));
        };
        let acct = match state.engine.resolve_session(tok, now) {
            Ok(a) => a,
            Err(e) => return write_server_error(stream, e),
        };
        let close_shared = serde_json::from_slice::<serde_json::Value>(&req.body)
            .ok()
            .and_then(|v| v.get("closeOwnedSharedGroups").and_then(|b| b.as_bool()))
            .unwrap_or(false);
        return match state.engine.delete_account(&acct, close_shared, now) {
            Ok(()) => write_json(stream, 200, &serde_json::json!({ "deleted": true })),
            Err(e) => write_server_error(stream, e),
        };
    }

    if req.method == "POST" && req.path == "/v1/register" {
        if let Err(info) = state.engine.check_client_version(&req.client_version()) {
            return write_server_error(stream, ServerError::UpdateRequired(info));
        }
        let Some(tok) = req.bearer() else {
            return write_server_error(stream, ServerError::Auth("missing bearer".into()));
        };
        let acct = match state.engine.resolve_session(tok, now) {
            Ok(a) => a,
            Err(e) => return write_server_error(stream, e),
        };
        let val: serde_json::Value = serde_json::from_slice(&req.body).map_err(|_| "invalid json")?;
        let Some(hex_str) = val.get("installation").and_then(|s| s.as_str()) else {
            return write_server_error(stream, ServerError::InvalidInput("missing installation".into()));
        };
        let Some(raw) = snapback6_wire::hex_decode(hex_str) else {
            return write_server_error(stream, ServerError::InvalidInput("invalid hex".into()));
        };
        let Ok(inst): Result<Installation, _> = raw.try_into() else {
            return write_server_error(stream, ServerError::InvalidInput("need 16 bytes".into()));
        };
        return match state.engine.register_installation(&acct, inst) {
            Ok(inc) => write_json(
                stream,
                200,
                &serde_json::json!({ "incarnation": inc, "installation": inst }),
            ),
            Err(e) => write_server_error(stream, e),
        };
    }

    if req.method == "POST" && req.path == "/v1/request" {
        let Some(tok) = req.bearer() else {
            return write_server_error(stream, ServerError::Auth("missing bearer".into()));
        };
        let acct = match state.engine.resolve_session(tok, now) {
            Ok(a) => a,
            Err(ServerError::AccountDeleted) => {
                // Return wire-level AccountDeleted refusal so SyncDriver marks terminal cleanly!
                let body = codec::encode_reply(&snapback6_wire::SyncReply::Refusal(
                    snapback6_wire::WireRefusal::AccountDeleted,
                ));
                return write_response(
                    stream,
                    200,
                    "OK",
                    &[("Content-Type", "application/octet-stream")],
                    &body,
                );
            }
            Err(e) => return write_server_error(stream, e),
        };
        let sync_req = match codec::decode_request(&req.body) {
            Ok(r) => r,
            Err(_) => {
                let body = codec::encode_reply(&snapback6_wire::SyncReply::Refusal(
                    snapback6_wire::WireRefusal::Unreadable,
                ));
                return write_response(
                    stream,
                    200,
                    "OK",
                    &[("Content-Type", "application/octet-stream")],
                    &body,
                );
            }
        };
        return match state.engine.handle_sync(&acct, &sync_req) {
            Ok(reply) => {
                let body = codec::encode_reply(&reply);
                write_response(
                    stream,
                    200,
                    "OK",
                    &[("Content-Type", "application/octet-stream")],
                    &body,
                )
            }
            Err(e) => write_server_error(stream, e),
        };
    }

    // 8. Service endpoints (editorial publish & live online backup).
    if req.method == "POST" && req.path == "/service/put" {
        let Some(tok) = req.bearer() else {
            return write_server_error(stream, ServerError::Auth("missing service token".into()));
        };
        if !state.engine.verify_service_token(tok) {
            return write_server_error(stream, ServerError::Forbidden("bad service token".into()));
        }
        let val: serde_json::Value = serde_json::from_slice(&req.body).map_err(|_| "invalid json")?;
        let collection = val["collection"].as_str().unwrap_or("");
        let key = val["key"].as_str().unwrap_or("");
        let mut row = Row::new();
        if let Some(obj) = val["row"].as_object() {
            for (k, v) in obj {
                if let Ok(num) = k.parse::<u32>() {
                    if let Some(i) = v.as_i64() {
                        row.set(num, FieldValue::Int(i));
                    } else if let Some(s) = v.as_str() {
                        row.set(num, FieldValue::Text(s.to_owned()));
                    } else if let Some(b) = v.as_bool() {
                        row.set(num, FieldValue::Bool(b));
                    } else if let Some(bytes) = v.as_array() {
                        let raw: Vec<u8> = bytes
                            .iter()
                            .filter_map(|x| x.as_u64().map(|n| n as u8))
                            .collect();
                        row.set(num, FieldValue::Bytes(raw));
                    }
                }
            }
        }
        return match state.engine.service_put_row(collection, key, &row) {
            Ok(pos) => write_json(stream, 200, &serde_json::json!({ "position": pos })),
            Err(e) => write_server_error(stream, e),
        };
    }

    if req.method == "POST" && req.path == "/service/backup" {
        let Some(tok) = req.bearer() else {
            return write_server_error(stream, ServerError::Auth("missing service token".into()));
        };
        if !state.engine.verify_service_token(tok) {
            return write_server_error(stream, ServerError::Forbidden("bad service token".into()));
        }
        let val: serde_json::Value = serde_json::from_slice(&req.body).map_err(|_| "invalid json")?;
        let Some(dest) = val["destPath"].as_str() else {
            return write_server_error(stream, ServerError::InvalidInput("missing destPath".into()));
        };
        return match state.engine.backup_online(&PathBuf::from(dest)) {
            Ok(manifest) => write_json(stream, 200, &serde_json::to_value(manifest).unwrap()),
            Err(e) => write_server_error(stream, e),
        };
    }

    write_json(stream, 404, &serde_json::json!({ "denied": { "code": "E_NOT_FOUND" } }))
}

fn parse_assertion_json(
    val: &serde_json::Value,
    verifier: Option<&dyn OAuthVerifier>,
    now_secs: i64,
) -> Result<(String, String, Option<String>), ServerError> {
    let resolve_subject = |provider: &str| -> Result<String, ServerError> {
        if let Some(v) = verifier {
            let id_token = val["id_token"]
                .as_str()
                .ok_or_else(|| ServerError::Auth("missing id_token for OAuth verification".into()))?;
            let nonce = val["nonce"].as_str();
            return v
                .verify_id_token(provider, id_token, nonce, now_secs)
                .map_err(ServerError::Auth);
        }
        val["subject"]
            .as_str()
            .ok_or_else(|| ServerError::InvalidInput("missing subject".into()))
            .map(str::to_owned)
    };
    match val.get("kind").and_then(|k| k.as_str()) {
        Some("apple_native") => {
            let subject = resolve_subject("apple")?;
            let auth_code = val["authorization_code"]
                .as_str()
                .ok_or_else(|| ServerError::InvalidInput("missing authorization_code".into()))?;
            Ok(("apple".into(), subject, Some(format!("apple-rt:{auth_code}"))))
        }
        Some("google_native") => {
            let subject = resolve_subject("google")?;
            Ok(("google".into(), subject, None))
        }
        _ => Err(ServerError::InvalidInput("unsupported provider assertion".into())),
    }
}
