//! Zero-replica pure-Rust online client (`snapback6-online`):
//! - [`PublicClient`]: unauthenticated `GET /fn/<name>` with automatic `ETag` / `304` caching
//! - [`AssetCache`]: content-addressed `AssetRef` download, SHA-256 verification, and atomic local cache
//! - [`AuthClient`]: decoupled `ProviderAssertion` auth (exchange, link, redeem, sign-out, delete)
//! - [`ServiceClient`]: separate operator/publisher client for service-seat writes and online backups
//! - [`SyncHttpExchange`]: blocking HTTP/1.1 binary sync carriage implementing [`Exchange`]
//!
//! Zero SQLite, zero local replica, zero Exact dependency, `#![forbid(unsafe_code)]`.

// @ref LLP 5000.002#d1-peer-adapter-crate-stack-and-separate-online-client — lightweight zero-replica online client
#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use snapback6_wire::{
    AssetRef, ClientVersion, SyncReply, SyncRequest, UpdateRequiredInfo, codec, sha256,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: u16,
    pub headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
}

impl HttpResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(&name.to_ascii_lowercase()).map(String::as_str)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OnlineError {
    Io(String),
    HttpStatus { status: u16, body: String },
    UpdateRequired(UpdateRequiredInfo),
    AccountDeleted,
    IdentityClaimed,
    SoleOwnerTransferRequired,
    AssetIntegrityMismatch { expected: String, actual: String },
    AssetSizeMismatch { expected: u64, actual: u64 },
    Codec(String),
}

impl std::fmt::Display for OnlineError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for OnlineError {}

/// Synchronous minimal HTTP/1.1 client over `TcpStream` (no async runtime lock-in).
#[derive(Clone, Debug)]
pub struct HttpTransport {
    addr: SocketAddr,
    host: String,
    timeout: Duration,
}

impl HttpTransport {
    pub fn new(addr: SocketAddr) -> Self {
        Self {
            addr,
            host: addr.to_string(),
            timeout: Duration::from_secs(10),
        }
    }

    pub fn request(
        &self,
        method: &str,
        target: &str,
        extra_headers: &[(&str, &str)],
        body: &[u8],
    ) -> Result<HttpResponse, OnlineError> {
        let mut stream = TcpStream::connect_timeout(&self.addr, self.timeout)
            .map_err(|e| OnlineError::Io(e.to_string()))?;
        stream
            .set_read_timeout(Some(self.timeout))
            .map_err(|e| OnlineError::Io(e.to_string()))?;
        stream
            .set_write_timeout(Some(self.timeout))
            .map_err(|e| OnlineError::Io(e.to_string()))?;

        let mut head = format!(
            "{method} {target} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nContent-Length: {}\r\n",
            self.host,
            body.len()
        );
        for (k, v) in extra_headers {
            head.push_str(k);
            head.push_str(": ");
            head.push_str(v);
            head.push_str("\r\n");
        }
        head.push_str("\r\n");
        stream
            .write_all(head.as_bytes())
            .map_err(|e| OnlineError::Io(e.to_string()))?;
        if !body.is_empty() {
            stream
                .write_all(body)
                .map_err(|e| OnlineError::Io(e.to_string()))?;
        }
        stream.flush().map_err(|e| OnlineError::Io(e.to_string()))?;

        let mut raw = Vec::new();
        stream
            .read_to_end(&mut raw)
            .map_err(|e| OnlineError::Io(e.to_string()))?;
        parse_http_response(&raw)
    }
}

fn parse_http_response(raw: &[u8]) -> Result<HttpResponse, OnlineError> {
    let sep = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| OnlineError::Codec("missing HTTP header terminator".into()))?;
    let head_str = std::str::from_utf8(&raw[..sep])
        .map_err(|_| OnlineError::Codec("non-UTF8 HTTP headers".into()))?;
    let mut lines = head_str.split("\r\n");
    let status_line = lines
        .next()
        .ok_or_else(|| OnlineError::Codec("empty HTTP status line".into()))?;
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| OnlineError::Codec("invalid HTTP status code".into()))?;
    let mut headers = BTreeMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }
    let body = raw[sep + 4..].to_vec();
    Ok(HttpResponse {
        status,
        headers,
        body,
    })
}

fn parse_error_status(resp: &HttpResponse) -> OnlineError {
    let text = String::from_utf8_lossy(&resp.body).into_owned();
    if let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) {
        let code = json
            .get("denied")
            .and_then(|d| d.get("code"))
            .and_then(|c| c.as_str())
            .unwrap_or("");
        match code {
            "UPDATE_REQUIRED" => {
                let d = &json["denied"];
                return OnlineError::UpdateRequired(UpdateRequiredInfo {
                    min_protocol_version: d["minProtocol"].as_u64().unwrap_or(2) as u16,
                    min_schema_family: d["minSchemaFamily"].as_u64().unwrap_or(1) as u32,
                    min_schema_revision: d["minSchemaRevision"].as_u64().unwrap_or(1) as u32,
                    min_app_build: d["minBuild"].as_u64().unwrap_or(0) as u32,
                    update_url: d["updateUrl"].as_str().unwrap_or("").to_owned(),
                    message: d["message"].as_str().unwrap_or("").to_owned(),
                });
            }
            "ACCOUNT_DELETED" => return OnlineError::AccountDeleted,
            "E_IDENTITY_CLAIMED" => return OnlineError::IdentityClaimed,
            "E_SOLE_OWNER_TRANSFER_REQUIRED" => return OnlineError::SoleOwnerTransferRequired,
            _ => {}
        }
    }
    OnlineError::HttpStatus {
        status: resp.status,
        body: text,
    }
}

/// Sync wire transport seam (implemented by HTTP or deterministic in-memory doubles).
pub trait Exchange {
    fn exchange(&mut self, req: &SyncRequest) -> Result<SyncReply, OnlineError>;
}

/// Blocking HTTP/1.1 binary sync carriage carrying bearer auth.
pub struct SyncHttpExchange {
    transport: HttpTransport,
    bearer_token: String,
}

impl SyncHttpExchange {
    pub fn new(transport: HttpTransport, bearer_token: String) -> Self {
        Self {
            transport,
            bearer_token,
        }
    }
}

impl Exchange for SyncHttpExchange {
    fn exchange(&mut self, req: &SyncRequest) -> Result<SyncReply, OnlineError> {
        let auth = format!("Bearer {}", self.bearer_token);
        let body = codec::encode_request(req);
        let resp = self.transport.request(
            "POST",
            "/v1/request",
            &[
                ("Content-Type", "application/octet-stream"),
                ("Authorization", &auth),
            ],
            &body,
        )?;
        if resp.status != 200 {
            return Err(parse_error_status(&resp));
        }
        codec::decode_reply(&resp.body).map_err(|_| OnlineError::Codec("invalid sync reply".into()))
    }
}

#[derive(Clone, Debug)]
struct CachedGet {
    etag: String,
    body: serde_json::Value,
}

/// Unauthenticated client for public `GET /fn/<name>` reads with automatic
/// `ETag` / `If-None-Match` -> `304 Not Modified` caching (never mints a guest account!).
// @ref LLP 5000.004#d2-hard-fenced-public-get-read-functions-amending-llp-5000-37 — public cached GET with ETag
pub struct PublicClient {
    transport: HttpTransport,
    cache: BTreeMap<String, CachedGet>,
}

impl PublicClient {
    pub fn new(transport: HttpTransport) -> Self {
        Self {
            transport,
            cache: BTreeMap::new(),
        }
    }

    /// Calls `GET /fn/<name>?<params>` with no `Authorization` header.
    /// Returns `(json_body, was_304_cache_hit)`.
    pub fn get_cached(
        &mut self,
        fn_name: &str,
        params: &[(&str, &str)],
    ) -> Result<(serde_json::Value, bool), OnlineError> {
        let mut qs = String::new();
        for (i, (k, v)) in params.iter().enumerate() {
            if i > 0 {
                qs.push('&');
            }
            qs.push_str(&url_encode(k));
            qs.push('=');
            qs.push_str(&url_encode(v));
        }
        let target = if qs.is_empty() {
            format!("/fn/{fn_name}")
        } else {
            format!("/fn/{fn_name}?{qs}")
        };

        let mut headers: Vec<(&str, String)> = Vec::new();
        if let Some(entry) = self.cache.get(&target) {
            headers.push(("If-None-Match", entry.etag.clone()));
        }
        let header_refs: Vec<(&str, &str)> =
            headers.iter().map(|(k, v)| (*k, v.as_str())).collect();

        let resp = self.transport.request("GET", &target, &header_refs, b"")?;
        if resp.status == 304
            && let Some(entry) = self.cache.get(&target)
        {
            return Ok((entry.body.clone(), true));
        }
        if resp.status != 200 {
            return Err(parse_error_status(&resp));
        }
        let parsed: serde_json::Value = serde_json::from_slice(&resp.body)
            .map_err(|e| OnlineError::Codec(e.to_string()))?;
        if let Some(etag) = resp.header("etag") {
            self.cache.insert(
                target,
                CachedGet {
                    etag: etag.to_owned(),
                    body: parsed.clone(),
                },
            );
        }
        Ok((parsed, false))
    }
}

/// Content-addressed local cache and SHA-256 verifier for public editorial `AssetRef`s.
/// Lives strictly in `snapback6-online` (outside `snapback6-wire` and `snapback6-core`).
// @ref LLP 5000.004#d3-editorial-assetref-fenced-strictly-to-service-seat-everyone-rows-amending-llp-5000-12 — temp-file download, SHA-256 verification, atomic rename
pub struct AssetCache {
    dir: PathBuf,
}

impl AssetCache {
    pub fn new(dir: impl Into<PathBuf>) -> Result<Self, OnlineError> {
        let dir = dir.into();
        std::fs::create_dir_all(&dir).map_err(|e| OnlineError::Io(e.to_string()))?;
        Ok(Self { dir })
    }

    pub fn path_for(&self, asset: &AssetRef) -> PathBuf {
        self.dir.join(asset.sha256_hex())
    }

    /// Return the verified local cached file if present and intact; otherwise call
    /// `fetch_bytes`, verify exact byte count and SHA-256 into a `.part` temp file,
    /// and atomically rename into place. Returns `(local_path, reused_from_cache)`.
    pub fn ensure_verified<F>(
        &self,
        asset: &AssetRef,
        fetch_bytes: F,
    ) -> Result<(PathBuf, bool), OnlineError>
    where
        F: FnOnce() -> Result<Vec<u8>, OnlineError>,
    {
        let dest = self.path_for(asset);
        if dest.is_file() {
            let existing = std::fs::read(&dest).map_err(|e| OnlineError::Io(e.to_string()))?;
            if existing.len() as u64 == asset.bytes && sha256(&existing) == asset.sha256 {
                return Ok((dest, true));
            }
        }
        let downloaded = fetch_bytes()?;
        if downloaded.len() as u64 != asset.bytes {
            return Err(OnlineError::AssetSizeMismatch {
                expected: asset.bytes,
                actual: downloaded.len() as u64,
            });
        }
        let actual_hash = sha256(&downloaded);
        if actual_hash != asset.sha256 {
            return Err(OnlineError::AssetIntegrityMismatch {
                expected: asset.sha256_hex(),
                actual: snapback6_wire::hex_encode(&actual_hash),
            });
        }
        let tmp = self.dir.join(format!("{}.part", asset.sha256_hex()));
        std::fs::write(&tmp, &downloaded).map_err(|e| OnlineError::Io(e.to_string()))?;
        std::fs::rename(&tmp, &dest).map_err(|e| OnlineError::Io(e.to_string()))?;
        Ok((dest, false))
    }
}

/// Decoupled provider assertions obtained by the host (native Apple sheet,
/// Android Credential Manager, or browser OAuth callback handoff code).
/// `ServiceToken` is deliberately excluded and lives on [`ServiceClient`].
// @ref LLP 5000.002#d4-pure-rust-exact-game-boundary-and-decoupled-auth — ProviderAssertion separated from UI ceremony and ServiceClient
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProviderAssertion {
    AppleNative {
        subject: String,
        identity_token: String,
        authorization_code: String,
        nonce: String,
    },
    GoogleNative {
        subject: String,
        id_token: String,
        nonce: String,
    },
    OAuthRedeemCode {
        code: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthSession {
    pub account_id: String,
    pub token: String,
    pub incarnation: u64,
    pub is_new_account: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegistrationResult {
    pub incarnation: u64,
    pub installation: [u8; 16],
}

/// End-user authentication client (never opens UI/browsers).
pub struct AuthClient {
    transport: HttpTransport,
    version: ClientVersion,
}

impl AuthClient {
    pub fn new(transport: HttpTransport, version: ClientVersion) -> Self {
        Self { transport, version }
    }

    fn version_headers(&self) -> Vec<(&'static str, String)> {
        vec![
            ("Content-Type", "application/json".into()),
            ("X-Snapback-Protocol", self.version.protocol_version.to_string()),
            ("X-Snapback-Schema-Family", self.version.schema_family.to_string()),
            ("X-Snapback-Schema-Revision", self.version.schema_revision.to_string()),
            ("X-Snapback-Client-Build", self.version.app_build.to_string()),
        ]
    }

    pub fn exchange(&self, assertion: &ProviderAssertion) -> Result<AuthSession, OnlineError> {
        let path = match assertion {
            ProviderAssertion::OAuthRedeemCode { .. } => "/auth/oauth/redeem",
            _ => "/auth/oauth/exchange",
        };
        let hdrs = self.version_headers();
        let refs: Vec<(&str, &str)> = hdrs.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let body = serde_json::to_vec(assertion).unwrap();
        let resp = self.transport.request("POST", path, &refs, &body)?;
        if resp.status != 200 {
            return Err(parse_error_status(&resp));
        }
        serde_json::from_slice(&resp.body).map_err(|e| OnlineError::Codec(e.to_string()))
    }

    pub fn link(
        &self,
        bearer_token: &str,
        assertion: &ProviderAssertion,
    ) -> Result<(), OnlineError> {
        let mut hdrs = self.version_headers();
        hdrs.push(("Authorization", format!("Bearer {bearer_token}")));
        let refs: Vec<(&str, &str)> = hdrs.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let body = serde_json::to_vec(assertion).unwrap();
        let resp = self.transport.request("POST", "/auth/link", &refs, &body)?;
        if resp.status != 200 {
            return Err(parse_error_status(&resp));
        }
        Ok(())
    }

    pub fn register_installation(
        &self,
        bearer_token: &str,
        installation: [u8; 16],
    ) -> Result<RegistrationResult, OnlineError> {
        let mut hdrs = self.version_headers();
        hdrs.push(("Authorization", format!("Bearer {bearer_token}")));
        let refs: Vec<(&str, &str)> = hdrs.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let payload = serde_json::json!({
            "installation": snapback6_wire::hex_encode(&installation),
        });
        let resp = self.transport.request(
            "POST",
            "/v1/register",
            &refs,
            &serde_json::to_vec(&payload).unwrap(),
        )?;
        if resp.status != 200 {
            return Err(parse_error_status(&resp));
        }
        serde_json::from_slice(&resp.body).map_err(|e| OnlineError::Codec(e.to_string()))
    }

    pub fn sign_out(&self, bearer_token: &str) -> Result<(), OnlineError> {
        let mut hdrs = self.version_headers();
        hdrs.push(("Authorization", format!("Bearer {bearer_token}")));
        let refs: Vec<(&str, &str)> = hdrs.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let resp = self.transport.request("POST", "/auth/logout", &refs, b"{}")?;
        if resp.status != 200 {
            return Err(parse_error_status(&resp));
        }
        Ok(())
    }

    pub fn delete_account(
        &self,
        bearer_token: &str,
        close_owned_shared_groups: bool,
    ) -> Result<(), OnlineError> {
        let mut hdrs = self.version_headers();
        hdrs.push(("Authorization", format!("Bearer {bearer_token}")));
        let refs: Vec<(&str, &str)> = hdrs.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let body = serde_json::to_vec(&serde_json::json!({
            "closeOwnedSharedGroups": close_owned_shared_groups,
        }))
        .unwrap();
        let resp = self
            .transport
            .request("POST", "/auth/delete-account", &refs, &body)?;
        if resp.status != 200 {
            return Err(parse_error_status(&resp));
        }
        Ok(())
    }
}

/// Separate operator/editorial publisher client using a service credential.
/// Zero local replica; every service write waits behind the server's contiguous
/// off-machine durability barrier before returning HTTP 200 (LLP 5000.005 D1).
// @ref LLP 5000.002#d4-pure-rust-exact-game-boundary-and-decoupled-auth — ServiceClient separate from end-user AuthClient
pub struct ServiceClient {
    transport: HttpTransport,
    service_token: String,
}

impl ServiceClient {
    pub fn new(transport: HttpTransport, service_token: impl Into<String>) -> Self {
        Self {
            transport,
            service_token: service_token.into(),
        }
    }

    /// Put a row in a service-writable collection (e.g. publishing a daily puzzle entry).
    pub fn publish_row(
        &self,
        collection: &str,
        key: &str,
        row_json: &serde_json::Value,
    ) -> Result<u64, OnlineError> {
        let auth = format!("Bearer {}", self.service_token);
        let payload = serde_json::json!({
            "collection": collection,
            "key": key,
            "row": row_json,
        });
        let resp = self.transport.request(
            "POST",
            "/service/put",
            &[
                ("Content-Type", "application/json"),
                ("Authorization", &auth),
            ],
            &serde_json::to_vec(&payload).unwrap(),
        )?;
        if resp.status != 200 {
            return Err(parse_error_status(&resp));
        }
        let val: serde_json::Value = serde_json::from_slice(&resp.body)
            .map_err(|e| OnlineError::Codec(e.to_string()))?;
        Ok(val["position"].as_u64().unwrap_or(0))
    }

    /// Trigger a live non-blocking `VACUUM INTO` online backup while the server serves traffic.
    pub fn trigger_backup(&self, dest_path: &Path) -> Result<serde_json::Value, OnlineError> {
        let auth = format!("Bearer {}", self.service_token);
        let payload = serde_json::json!({
            "destPath": dest_path.to_string_lossy(),
        });
        let resp = self.transport.request(
            "POST",
            "/service/backup",
            &[
                ("Content-Type", "application/json"),
                ("Authorization", &auth),
            ],
            &serde_json::to_vec(&payload).unwrap(),
        )?;
        if resp.status != 200 {
            return Err(parse_error_status(&resp));
        }
        serde_json::from_slice(&resp.body).map_err(|e| OnlineError::Codec(e.to_string()))
    }
}

pub fn url_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asset_cache_rejects_tampered_bytes_and_reuses_verified_file() {
        let dir = std::env::temp_dir().join(format!("sb6-asset-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cache = AssetCache::new(&dir).unwrap();

        let real_bytes = b"ASTC-TEXTURE-BYTES-4MB-SAMPLE".to_vec();
        let asset = AssetRef {
            sha256: sha256(&real_bytes),
            bytes: real_bytes.len() as u64,
            content_type: "application/octet-stream".into(),
            path: "textures/day-001.tex".into(),
        };

        // Tampered bytes rejected without creating destination file.
        let mut tampered = real_bytes.clone();
        tampered[0] ^= 0xff;
        assert!(matches!(
            cache.ensure_verified(&asset, || Ok(tampered)),
            Err(OnlineError::AssetIntegrityMismatch { .. })
        ));
        assert!(!cache.path_for(&asset).exists());

        // Matching bytes downloaded and verified.
        let (path, reused1) = cache.ensure_verified(&asset, || Ok(real_bytes.clone())).unwrap();
        assert!(!reused1);
        assert_eq!(std::fs::read(&path).unwrap(), real_bytes);

        // Reopen reuses verified local file with zero fetch!
        let mut fetched_again = false;
        let (_, reused2) = cache
            .ensure_verified(&asset, || {
                fetched_again = true;
                Ok(vec![])
            })
            .unwrap();
        assert!(reused2);
        assert!(!fetched_again);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
