//! Pure-Rust HTTP/1.1 & HTTPS (`rustls` + `webpki-roots`) client transport and
//! Tier-3 sync / hint / presence client (`LLP 5000.007 D3.2–D3.4`).
//!
//! Zero `tokio`, zero SQLite, `#![forbid(unsafe_code)]`.

// @ref LLP 5000.007#d3-atomic-single-wal-snapshot-replies-off-writer-through-aware--4-kib-hints-presence--http-client — built-in pure-Rust rustls HTTP/HTTPS transport and Tier-3 sync/hint/presence client
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use rustls_pki_types::{CertificateDer, ServerName};
use serde::{Deserialize, Serialize};
use snapback6_wire::tier3_wire::{
    PartitionId, Tier3SyncReply, Tier3SyncRequest, decode_tier3_reply, encode_tier3_request,
};

use crate::{HttpResponse, OnlineError, parse_error_status, parse_http_response, url_encode};

/// Parsed HTTP/HTTPS endpoint supporting both plain HTTP (with HTTP/1.1 keep-alive pooling)
/// and pure-Rust `rustls` HTTPS (`webpki-roots` or custom test root CA).
#[derive(Clone)]
pub struct EndpointTransport {
    scheme_https: bool,
    host: String,
    port: u16,
    explicit_addr: Option<SocketAddr>,
    timeout: Duration,
    tls_config: Option<Arc<ClientConfig>>,
    keep_alive_pool: Arc<Mutex<Vec<TcpStream>>>,
    reused_connections: Arc<AtomicUsize>,
}

impl std::fmt::Debug for EndpointTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EndpointTransport")
            .field("https", &self.scheme_https)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("timeout", &self.timeout)
            .finish()
    }
}

impl EndpointTransport {
    pub fn from_addr(addr: SocketAddr) -> Self {
        Self {
            scheme_https: false,
            host: addr.ip().to_string(),
            port: addr.port(),
            explicit_addr: Some(addr),
            timeout: Duration::from_secs(10),
            tls_config: None,
            keep_alive_pool: Arc::new(Mutex::new(Vec::new())),
            reused_connections: Arc::new(AtomicUsize::new(0)),
        }
    }

    pub fn from_url(url: &str) -> Result<Self, OnlineError> {
        let (scheme_https, rest) = if let Some(r) = url.strip_prefix("https://") {
            (true, r)
        } else if let Some(r) = url.strip_prefix("http://") {
            (false, r)
        } else {
            return Err(OnlineError::Codec(format!(
                "URL must start with http:// or https://: `{url}`"
            )));
        };
        let authority = rest.split('/').next().unwrap_or(rest);
        let (host, port) = if let Some((h, p)) = authority.rsplit_once(':') {
            let parsed = p
                .parse::<u16>()
                .map_err(|_| OnlineError::Codec(format!("invalid port in URL `{url}`")))?;
            (h.to_owned(), parsed)
        } else {
            (authority.to_owned(), if scheme_https { 443 } else { 80 })
        };
        let tls_config = if scheme_https {
            Some(build_webpki_tls_config(&[])?)
        } else {
            None
        };
        Ok(Self {
            scheme_https,
            host,
            port,
            explicit_addr: None,
            timeout: Duration::from_secs(15),
            tls_config,
            keep_alive_pool: Arc::new(Mutex::new(Vec::new())),
            reused_connections: Arc::new(AtomicUsize::new(0)),
        })
    }

    /// Number of HTTP requests served over reused HTTP/1.1 keep-alive TCP connections.
    pub fn reused_connection_count(&self) -> usize {
        self.reused_connections.load(Ordering::Relaxed)
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Attach additional DER root certificates (useful for local TLS integration tests).
    pub fn with_extra_root_certs(
        mut self,
        extra_der_certs: &[Vec<u8>],
    ) -> Result<Self, OnlineError> {
        self.tls_config = Some(build_webpki_tls_config(extra_der_certs)?);
        Ok(self)
    }

    pub fn is_https(&self) -> bool {
        self.scheme_https
    }

    fn host_header(&self) -> String {
        if (self.scheme_https && self.port == 443) || (!self.scheme_https && self.port == 80) {
            self.host.clone()
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    pub fn request(
        &self,
        method: &str,
        target: &str,
        extra_headers: &[(&str, &str)],
        body: &[u8],
    ) -> Result<HttpResponse, OnlineError> {
        self.request_inner(method, target, extra_headers, body, self.timeout, true)
    }

    pub fn request_with_timeout(
        &self,
        method: &str,
        target: &str,
        extra_headers: &[(&str, &str)],
        body: &[u8],
        read_timeout: Duration,
    ) -> Result<HttpResponse, OnlineError> {
        self.request_inner(method, target, extra_headers, body, read_timeout, false)
    }

    fn dial_tcp(&self, read_timeout: Duration) -> Result<TcpStream, OnlineError> {
        let stream = match self.explicit_addr {
            Some(a) => TcpStream::connect_timeout(&a, self.timeout)
                .map_err(|e| OnlineError::Io(e.to_string()))?,
            None => {
                let addrs: Vec<SocketAddr> = (self.host.as_str(), self.port)
                    .to_socket_addrs()
                    .map_err(|e| OnlineError::Io(e.to_string()))?
                    .collect();
                if addrs.is_empty() {
                    return Err(OnlineError::Io(format!("DNS failed for {}", self.host)));
                }
                let mut last_err = None;
                let mut connected = None;
                for a in addrs {
                    match TcpStream::connect_timeout(&a, self.timeout) {
                        Ok(s) => {
                            connected = Some(s);
                            break;
                        }
                        Err(e) => last_err = Some(e),
                    }
                }
                connected.ok_or_else(|| {
                    OnlineError::Io(
                        last_err
                            .map(|e| e.to_string())
                            .unwrap_or_else(|| format!("connect failed for {}", self.host)),
                    )
                })?
            }
        };
        let _ = stream.set_nodelay(true);
        stream
            .set_read_timeout(Some(read_timeout))
            .map_err(|e| OnlineError::Io(e.to_string()))?;
        stream
            .set_write_timeout(Some(self.timeout))
            .map_err(|e| OnlineError::Io(e.to_string()))?;
        Ok(stream)
    }

    fn build_request_head(
        &self,
        method: &str,
        target: &str,
        extra_headers: &[(&str, &str)],
        body_len: usize,
        keep_alive: bool,
    ) -> String {
        let conn = if keep_alive { "keep-alive" } else { "close" };
        let mut head = format!(
            "{method} {target} HTTP/1.1\r\nHost: {}\r\nConnection: {conn}\r\nContent-Length: {body_len}\r\n",
            self.host_header()
        );
        for (k, v) in extra_headers {
            head.push_str(k);
            head.push_str(": ");
            head.push_str(v);
            head.push_str("\r\n");
        }
        head.push_str("\r\n");
        head
    }

    fn request_inner(
        &self,
        method: &str,
        target: &str,
        extra_headers: &[(&str, &str)],
        body: &[u8],
        read_timeout: Duration,
        allow_keep_alive: bool,
    ) -> Result<HttpResponse, OnlineError> {
        let wants_keep_alive = allow_keep_alive && !self.scheme_https;
        if wants_keep_alive {
            // Try an idle pooled HTTP/1.1 keep-alive connection first; transparently reconnect if stale!
            let pooled = { self.keep_alive_pool.lock().unwrap().pop() };
            if let Some(mut tcp) = pooled {
                let _ = tcp.set_read_timeout(Some(read_timeout));
                let _ = tcp.set_write_timeout(Some(self.timeout));
                let head = self.build_request_head(method, target, extra_headers, body.len(), true);
                let send_ok = tcp.write_all(head.as_bytes()).is_ok()
                    && (body.is_empty() || tcp.write_all(body).is_ok())
                    && tcp.flush().is_ok();
                if send_ok
                    && let Ok((resp, server_keep_alive)) = read_http_response_framed(&mut tcp)
                {
                    self.reused_connections.fetch_add(1, Ordering::Relaxed);
                    if server_keep_alive {
                        let mut guard = self.keep_alive_pool.lock().unwrap();
                        if guard.len() < 4 {
                            guard.push(tcp);
                        }
                    }
                    return Ok(resp);
                }
            }
        }

        let stream = self.dial_tcp(read_timeout)?;
        let head = self.build_request_head(
            method,
            target,
            extra_headers,
            body.len(),
            wants_keep_alive,
        );

        if self.scheme_https {
            let cfg = self
                .tls_config
                .as_ref()
                .ok_or_else(|| OnlineError::Io("missing rustls ClientConfig".into()))?;
            let server_name = ServerName::try_from(self.host.clone())
                .map_err(|_| OnlineError::Codec(format!("invalid TLS SNI `{}`", self.host)))?;
            let conn = ClientConnection::new(Arc::clone(cfg), server_name)
                .map_err(|e| OnlineError::Io(e.to_string()))?;
            let mut tls = StreamOwned::new(conn, stream);
            tls.write_all(head.as_bytes())
                .map_err(|e| OnlineError::Io(e.to_string()))?;
            if !body.is_empty() {
                tls.write_all(body)
                    .map_err(|e| OnlineError::Io(e.to_string()))?;
            }
            tls.flush().map_err(|e| OnlineError::Io(e.to_string()))?;
            let (resp, _) = read_http_response_framed(&mut tls)?;
            Ok(resp)
        } else {
            let mut tcp = stream;
            tcp.write_all(head.as_bytes())
                .map_err(|e| OnlineError::Io(e.to_string()))?;
            if !body.is_empty() {
                tcp.write_all(body)
                    .map_err(|e| OnlineError::Io(e.to_string()))?;
            }
            tcp.flush().map_err(|e| OnlineError::Io(e.to_string()))?;
            let (resp, server_keep_alive) = read_http_response_framed(&mut tcp)?;
            if wants_keep_alive && server_keep_alive {
                let mut guard = self.keep_alive_pool.lock().unwrap();
                if guard.len() < 4 {
                    guard.push(tcp);
                }
            }
            Ok(resp)
        }
    }
}

/// Framed HTTP/1.1 response reader supporting exact `Content-Length`, `204`/`304`,
/// `Transfer-Encoding: chunked`, and `Connection: close` fallback so keep-alive connections
/// never block waiting for EOF!
fn read_http_response_framed(reader: &mut impl Read) -> Result<(HttpResponse, bool), OnlineError> {
    let mut buf = Vec::with_capacity(512);
    let mut tmp = [0u8; 4096];
    let head_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        let n = reader
            .read(&mut tmp)
            .map_err(|e| OnlineError::Io(e.to_string()))?;
        if n == 0 {
            return Err(OnlineError::Io("EOF before HTTP response headers".into()));
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.len() > 64 * 1024 {
            return Err(OnlineError::Codec("HTTP response headers too large".into()));
        }
    };
    let mut parsed = parse_http_response(&buf[..head_end + 4])?;
    let mut rest = buf[head_end + 4..].to_vec();
    let conn_close = parsed
        .header("connection")
        .is_some_and(|v| v.to_ascii_lowercase().contains("close"));
    let is_chunked = parsed
        .header("transfer-encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));

    if matches!(parsed.status, 204 | 304) {
        parsed.body = Vec::new();
        return Ok((parsed, !conn_close));
    }

    if let Some(cl_str) = parsed.header("content-length") {
        let cl: usize = cl_str
            .trim()
            .parse()
            .map_err(|_| OnlineError::Codec("invalid Content-Length".into()))?;
        while rest.len() < cl {
            let need = (cl - rest.len()).min(tmp.len());
            let n = reader
                .read(&mut tmp[..need])
                .map_err(|e| OnlineError::Io(e.to_string()))?;
            if n == 0 {
                return Err(OnlineError::Io("EOF before Content-Length body complete".into()));
            }
            rest.extend_from_slice(&tmp[..n]);
        }
        rest.truncate(cl);
        parsed.body = rest;
        return Ok((parsed, !conn_close));
    }

    if is_chunked {
        loop {
            if let Ok(decoded) = decode_chunked_complete(&rest) {
                parsed.body = decoded;
                return Ok((parsed, !conn_close));
            }
            let n = reader
                .read(&mut tmp)
                .map_err(|e| OnlineError::Io(e.to_string()))?;
            if n == 0 {
                break;
            }
            rest.extend_from_slice(&tmp[..n]);
        }
        parsed.body = decode_chunked(&rest)?;
        return Ok((parsed, false));
    }

    // No Content-Length and not chunked -> read until EOF (`Connection: close` semantics).
    let _ = reader.read_to_end(&mut rest);
    parsed.body = rest;
    Ok((parsed, false))
}

fn decode_chunked_complete(mut input: &[u8]) -> Result<Vec<u8>, ()> {
    let mut out = Vec::new();
    loop {
        let crlf = input.windows(2).position(|w| w == b"\r\n").ok_or(())?;
        let len_str = std::str::from_utf8(&input[..crlf])
            .map_err(|_| ())?
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        let len = usize::from_str_radix(len_str, 16).map_err(|_| ())?;
        input = &input[crlf + 2..];
        if len == 0 {
            if input.len() >= 2 && &input[..2] == b"\r\n" {
                return Ok(out);
            }
            return Err(());
        }
        if input.len() < len + 2 {
            return Err(());
        }
        out.extend_from_slice(&input[..len]);
        input = &input[len + 2..];
    }
}

fn build_webpki_tls_config(extra_der_certs: &[Vec<u8>]) -> Result<Arc<ClientConfig>, OnlineError> {
    let mut roots = RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    for der in extra_der_certs {
        roots
            .add(CertificateDer::from(der.clone()))
            .map_err(|e| OnlineError::Codec(format!("bad extra root cert: {e}")))?;
    }
    #[allow(deprecated)]
    let provider = rustls::crypto::ring::default_provider();
    let cfg = ClientConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .map_err(|e| OnlineError::Io(e.to_string()))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(cfg))
}

fn decode_chunked(mut input: &[u8]) -> Result<Vec<u8>, OnlineError> {
    let mut out = Vec::new();
    while let Some(crlf) = input.windows(2).position(|w| w == b"\r\n") {
        let len_str = std::str::from_utf8(&input[..crlf])
            .map_err(|_| OnlineError::Codec("non-UTF8 chunk size".into()))?
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        let len = usize::from_str_radix(len_str, 16)
            .map_err(|_| OnlineError::Codec("invalid hex chunk size".into()))?;
        input = &input[crlf + 2..];
        if len == 0 {
            break;
        }
        if input.len() < len + 2 {
            return Err(OnlineError::Codec("truncated chunked body".into()));
        }
        out.extend_from_slice(&input[..len]);
        input = &input[len + 2..];
    }
    Ok(out)
}

/// Typed wakeup payload returned by `GET /v1/hint` (`LLP 5000.007 D3.2`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HintEvent {
    Sync {
        position: u64,
    },
    Presence {
        partition: String,
    },
    Timeout,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PresenceEntry {
    pub account_id: String,
    pub payload: serde_json::Value,
    pub expires_at_ms: i64,
}

/// Pure-Rust Tier-3 sync + hint + presence HTTP/HTTPS client (`LLP 5000.007 D1, D3`).
#[derive(Clone, Debug)]
pub struct Tier3HttpClient {
    transport: EndpointTransport,
    bearer_token: String,
}

impl Tier3HttpClient {
    pub fn new(transport: EndpointTransport, bearer_token: impl Into<String>) -> Self {
        Self {
            transport,
            bearer_token: bearer_token.into(),
        }
    }

    pub fn from_addr(addr: SocketAddr, bearer_token: impl Into<String>) -> Self {
        Self::new(EndpointTransport::from_addr(addr), bearer_token)
    }

    pub fn from_url(url: &str, bearer_token: impl Into<String>) -> Result<Self, OnlineError> {
        Ok(Self::new(EndpointTransport::from_url(url)?, bearer_token))
    }

    pub fn transport(&self) -> &EndpointTransport {
        &self.transport
    }

    /// `POST /v1/sync` with canonical `#![no_std]` binary Tier-3 request/reply encoding!
    pub fn sync(&self, req: &Tier3SyncRequest) -> Result<Tier3SyncReply, OnlineError> {
        let auth = format!("Bearer {}", self.bearer_token);
        let body = encode_tier3_request(req);
        let resp = self.transport.request(
            "POST",
            "/v1/sync",
            &[
                ("Content-Type", "application/octet-stream"),
                ("Authorization", &auth),
            ],
            &body,
        )?;
        if resp.status != 200 {
            return Err(parse_error_status(&resp));
        }
        decode_tier3_reply(&resp.body)
            .map_err(|_| OnlineError::Codec("invalid binary Tier-3 sync reply".into()))
    }

    /// `GET /v1/hint?after=<pos>&timeout_ms=<ms>`: bearer-authenticated long-poll wakeup
    /// returning typed `HintEvent::Sync` vs. `HintEvent::Presence` vs. `HintEvent::Timeout` (`204`).
    pub fn wait_hint(
        &self,
        after_position: u64,
        timeout_ms: u64,
    ) -> Result<HintEvent, OnlineError> {
        let auth = format!("Bearer {}", self.bearer_token);
        let target = format!("/v1/hint?after={after_position}&timeout_ms={timeout_ms}");
        let resp = self.transport.request_with_timeout(
            "GET",
            &target,
            &[("Authorization", &auth)],
            b"",
            Duration::from_millis(timeout_ms.saturating_add(5_000)),
        )?;
        if resp.status == 204 {
            return Ok(HintEvent::Timeout);
        }
        if resp.status != 200 {
            return Err(parse_error_status(&resp));
        }
        serde_json::from_slice(&resp.body).map_err(|e| OnlineError::Codec(e.to_string()))
    }

    /// `POST /v1/presence`: publish stateless TTL-bounded ephemeral state (typing, cursor, online).
    pub fn post_presence(
        &self,
        partition: &PartitionId,
        ttl_ms: u64,
        payload: &serde_json::Value,
    ) -> Result<(), OnlineError> {
        let auth = format!("Bearer {}", self.bearer_token);
        let body = serde_json::to_vec(&serde_json::json!({
            "partition": partition.canonical_key(),
            "ttlMs": ttl_ms,
            "payload": payload,
        }))
        .unwrap();
        let resp = self.transport.request(
            "POST",
            "/v1/presence",
            &[
                ("Content-Type", "application/json"),
                ("Authorization", &auth),
            ],
            &body,
        )?;
        if resp.status != 200 && resp.status != 204 {
            return Err(parse_error_status(&resp));
        }
        Ok(())
    }

    /// `GET /v1/presence?partition=<key>`: fetch active members' ephemeral state for a partition.
    pub fn get_presence(
        &self,
        partition: &PartitionId,
    ) -> Result<Vec<PresenceEntry>, OnlineError> {
        let auth = format!("Bearer {}", self.bearer_token);
        let target = format!(
            "/v1/presence?partition={}",
            url_encode(&partition.canonical_key())
        );
        let resp = self
            .transport
            .request("GET", &target, &[("Authorization", &auth)], b"")?;
        if resp.status != 200 {
            return Err(parse_error_status(&resp));
        }
        let map: BTreeMap<String, serde_json::Value> =
            serde_json::from_slice(&resp.body).map_err(|e| OnlineError::Codec(e.to_string()))?;
        let entries = map
            .get("entries")
            .cloned()
            .unwrap_or_else(|| serde_json::Value::Array(Vec::new()));
        serde_json::from_value(entries).map_err(|e| OnlineError::Codec(e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_transport_parses_http_and_https_urls_with_webpki_roots() {
        let http = EndpointTransport::from_url("http://127.0.0.1:8080").unwrap();
        assert!(!http.is_https());
        assert_eq!(http.host_header(), "127.0.0.1:8080");

        let https = EndpointTransport::from_url("https://sync.example.com").unwrap();
        assert!(https.is_https());
        assert_eq!(https.host_header(), "sync.example.com");
    }

    #[test]
    fn chunked_transfer_decoding_handles_multi_chunk_payloads() {
        let raw = b"5\r\nHello\r\n7\r\n, world\r\n0\r\n\r\n";
        assert_eq!(decode_chunked(raw).unwrap(), b"Hello, world");
    }
}
