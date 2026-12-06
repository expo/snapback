//! S3 / Cloudflare R2 / MinIO compatible off-machine archive sink using real
//! AWS Signature Version 4 (`AWS4-HMAC-SHA256`) request signing over HTTP or
//! `rustls` HTTPS.
//!
//! Layout under `<prefix>/`:
//! - `log/<incarnation>/<position:020>.json`: immutable position logical log record
//! - `erasure/<incarnation>/<position:020>.json`: filtered erasure log record
//! - `manifest/index.jsonl`: append-safe index of archived keys (or listed via prefix)
//! - `manifest/advertised_d.txt`: highest contiguous off-machine durable position `D`
//!
//! `#![forbid(unsafe_code)]`.

// @ref LLP 5000.005#d1-unified-off-machine-archive--live-snapshots-compliance-barriers-and-p9p11-amendments-amending-llp-5000-102--llp-5000000 — S3/R2-compatible off-machine archive sink with SigV4 auth
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use hmac::{Hmac, Mac};
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use sha2::Sha256;
use snapback6_wire::{hex_encode, sha256};

use crate::archive::{ArchiveSink, LogicalLogRecord};

type HmacSha256 = Hmac<Sha256>;

#[derive(Clone, Debug)]
pub struct S3Config {
    /// Endpoint URL, e.g. `https://<account>.r2.cloudflarestorage.com` or `http://127.0.0.1:9000`.
    pub endpoint: String,
    pub bucket: String,
    pub region: String,
    pub prefix: String,
    pub access_key_id: String,
    pub secret_access_key: String,
    pub timeout_secs: u64,
}

pub struct S3Archive {
    cfg: S3Config,
    contiguous_acked: u64,
    highest_advertised_d: u64,
    archived_positions: Vec<(u64, u64, bool)>,
    tls_config: Arc<ClientConfig>,
}

impl S3Archive {
    pub fn open(cfg: S3Config) -> Result<Self, String> {
        let mut root_store = RootCertStore::empty();
        root_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let tls_config = Arc::new(
            ClientConfig::builder()
                .with_root_certificates(root_store)
                .with_no_client_auth(),
        );
        let mut s3 = Self {
            cfg,
            contiguous_acked: 0,
            highest_advertised_d: 0,
            archived_positions: Vec::new(),
            tls_config,
        };
        // Best-effort hydrate existing index & advertised_d on reopen.
        if let Ok(Some(d_bytes)) = s3.get_object("manifest/advertised_d.txt")
            && let Ok(text) = std::str::from_utf8(&d_bytes)
            && let Ok(d) = text.trim().parse::<u64>()
        {
            s3.highest_advertised_d = d;
            s3.contiguous_acked = d;
        }
        if let Ok(Some(idx_bytes)) = s3.get_object("manifest/index.jsonl")
            && let Ok(text) = std::str::from_utf8(&idx_bytes)
        {
            for line in text.lines() {
                let parts: Vec<&str> = line.split(',').collect();
                if parts.len() == 3
                    && let (Ok(inc), Ok(pos)) = (parts[0].parse::<u64>(), parts[1].parse::<u64>())
                {
                    let is_erasure = parts[2] == "1";
                    s3.archived_positions.push((inc, pos, is_erasure));
                    if pos > s3.contiguous_acked {
                        s3.contiguous_acked = pos;
                    }
                }
            }
        }
        Ok(s3)
    }

    fn object_path(&self, rel: &str) -> String {
        let prefix = self.cfg.prefix.trim_matches('/');
        let rel = rel.trim_start_matches('/');
        if prefix.is_empty() {
            format!("/{}/{rel}", self.cfg.bucket)
        } else {
            format!("/{}/{prefix}/{rel}", self.cfg.bucket)
        }
    }

    fn put_object(&self, rel: &str, body: &[u8]) -> Result<(), String> {
        let path = self.object_path(rel);
        let (status, resp_body) = self.signed_request("PUT", &path, body)?;
        if !(200..300).contains(&status) {
            return Err(format!(
                "S3 PUT {path} failed with HTTP {status}: {}",
                String::from_utf8_lossy(&resp_body)
            ));
        }
        Ok(())
    }

    fn get_object(&self, rel: &str) -> Result<Option<Vec<u8>>, String> {
        let path = self.object_path(rel);
        let (status, resp_body) = self.signed_request("GET", &path, &[])?;
        if status == 404 {
            return Ok(None);
        }
        if !(200..300).contains(&status) {
            return Err(format!(
                "S3 GET {path} failed with HTTP {status}: {}",
                String::from_utf8_lossy(&resp_body)
            ));
        }
        Ok(Some(resp_body))
    }

    fn signed_request(
        &self,
        method: &str,
        canonical_uri: &str,
        body: &[u8],
    ) -> Result<(u16, Vec<u8>), String> {
        let parsed = parse_endpoint(&self.cfg.endpoint)?;
        let (amz_date, date_stamp) = utc_sigv4_timestamps();
        let payload_hash = hex_encode(&sha256(body));

        let authorization = sign_aws_v4(
            method,
            canonical_uri,
            &parsed.host_header,
            &amz_date,
            &date_stamp,
            &self.cfg.region,
            "s3",
            &payload_hash,
            &self.cfg.access_key_id,
            &self.cfg.secret_access_key,
        );

        let mut req_head = format!(
            "{method} {canonical_uri} HTTP/1.1\r\n\
             Host: {}\r\n\
             Connection: close\r\n\
             Content-Length: {}\r\n\
             x-amz-content-sha256: {payload_hash}\r\n\
             x-amz-date: {amz_date}\r\n\
             Authorization: {authorization}\r\n\r\n",
            parsed.host_header,
            body.len()
        );
        let timeout = Duration::from_secs(self.cfg.timeout_secs.max(1));
        let tcp = TcpStream::connect((parsed.host.as_str(), parsed.port))
            .map_err(|e| format!("S3 connect {}:{}: {e}", parsed.host, parsed.port))?;
        tcp.set_read_timeout(Some(timeout)).map_err(|e| e.to_string())?;
        tcp.set_write_timeout(Some(timeout)).map_err(|e| e.to_string())?;

        let mut raw = Vec::new();
        if parsed.https {
            let server_name = ServerName::try_from(parsed.host.clone())
                .map_err(|_| format!("invalid TLS hostname {}", parsed.host))?;
            let conn = ClientConnection::new(Arc::clone(&self.tls_config), server_name)
                .map_err(|e| format!("TLS init: {e}"))?;
            let mut tls = StreamOwned::new(conn, tcp);
            tls.write_all(req_head.as_bytes()).map_err(|e| e.to_string())?;
            if !body.is_empty() {
                tls.write_all(body).map_err(|e| e.to_string())?;
            }
            tls.flush().map_err(|e| e.to_string())?;
            tls.read_to_end(&mut raw).map_err(|e| e.to_string())?;
        } else {
            let mut tcp = tcp;
            tcp.write_all(req_head.as_bytes()).map_err(|e| e.to_string())?;
            if !body.is_empty() {
                tcp.write_all(body).map_err(|e| e.to_string())?;
            }
            tcp.flush().map_err(|e| e.to_string())?;
            tcp.read_to_end(&mut raw).map_err(|e| e.to_string())?;
        }
        req_head.clear();
        parse_http_status_and_body(&raw)
    }
}

impl ArchiveSink for S3Archive {
    fn contiguous_acked(&self) -> u64 {
        self.contiguous_acked
    }

    fn highest_advertised_d(&self) -> u64 {
        self.highest_advertised_d
    }

    fn append_contiguous(&mut self, record: &LogicalLogRecord) -> Result<u64, String> {
        if record.position != self.contiguous_acked + 1 && self.contiguous_acked != 0 {
            return Err(format!(
                "non-contiguous S3 archive append: expected {}, got {}",
                self.contiguous_acked + 1,
                record.position
            ));
        }
        let body = serde_json::to_vec(record).map_err(|e| e.to_string())?;
        let log_key = format!("log/{}/{:020}.json", record.incarnation, record.position);
        self.put_object(&log_key, &body)?;

        if record.is_erasure {
            let erasure_key = format!("erasure/{}/{:020}.json", record.incarnation, record.position);
            self.put_object(&erasure_key, &body)?;
        }

        self.archived_positions
            .push((record.incarnation, record.position, record.is_erasure));
        let mut idx = String::new();
        for (inc, pos, er) in &self.archived_positions {
            idx.push_str(&format!("{inc},{pos},{}\n", if *er { 1 } else { 0 }));
        }
        self.put_object("manifest/index.jsonl", idx.as_bytes())?;

        self.contiguous_acked = record.position;
        if self.contiguous_acked > self.highest_advertised_d {
            self.highest_advertised_d = self.contiguous_acked;
            self.put_object(
                "manifest/advertised_d.txt",
                self.highest_advertised_d.to_string().as_bytes(),
            )?;
        }
        Ok(self.contiguous_acked)
    }

    fn read_all_records(&self) -> Result<Vec<LogicalLogRecord>, String> {
        let mut out = Vec::with_capacity(self.archived_positions.len());
        for &(inc, pos, _) in &self.archived_positions {
            let key = format!("log/{inc}/{pos:020}.json");
            let bytes = self
                .get_object(&key)?
                .ok_or_else(|| format!("missing S3 log object {key}"))?;
            let rec: LogicalLogRecord = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
            if !rec.verify_digest() {
                return Err(format!("corrupt S3 archive record at position {pos}"));
            }
            out.push(rec);
        }
        Ok(out)
    }

    fn read_erasure_records(&self) -> Result<Vec<LogicalLogRecord>, String> {
        let mut out = Vec::new();
        for &(inc, pos, is_erasure) in &self.archived_positions {
            if !is_erasure {
                continue;
            }
            let key = format!("erasure/{inc}/{pos:020}.json");
            let bytes = self
                .get_object(&key)?
                .ok_or_else(|| format!("missing S3 erasure object {key}"))?;
            let rec: LogicalLogRecord = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
            if !rec.verify_digest() {
                return Err(format!("corrupt S3 erasure record at position {pos}"));
            }
            out.push(rec);
        }
        Ok(out)
    }
}

struct ParsedEndpoint {
    https: bool,
    host: String,
    port: u16,
    host_header: String,
}

fn parse_endpoint(url: &str) -> Result<ParsedEndpoint, String> {
    let (https, rest) = if let Some(r) = url.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = url.strip_prefix("http://") {
        (false, r)
    } else {
        return Err(format!("S3 endpoint must start with http:// or https://: {url}"));
    };
    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty() {
        return Err(format!("missing host in S3 endpoint: {url}"));
    }
    let default_port = if https { 443 } else { 80 };
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) if p.chars().all(|c| c.is_ascii_digit()) => {
            let port: u16 = p.parse().map_err(|_| format!("invalid port in {url}"))?;
            (h.to_owned(), port)
        }
        _ => (authority.to_owned(), default_port),
    };
    Ok(ParsedEndpoint {
        https,
        host,
        port,
        host_header: authority.to_owned(),
    })
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut mac = <HmacSha256 as Mac>::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(data);
    mac.finalize().into_bytes().into()
}

/// Real AWS Signature Version 4 (`AWS4-HMAC-SHA256`) Authorization header computation.
#[allow(clippy::too_many_arguments)]
pub fn sign_aws_v4(
    method: &str,
    canonical_uri: &str,
    host: &str,
    amz_date: &str,
    date_stamp: &str,
    region: &str,
    service: &str,
    payload_sha256_hex: &str,
    access_key_id: &str,
    secret_access_key: &str,
) -> String {
    let canonical_headers = format!(
        "host:{host}\nx-amz-content-sha256:{payload_sha256_hex}\nx-amz-date:{amz_date}\n"
    );
    let signed_headers = "host;x-amz-content-sha256;x-amz-date";
    let canonical_request = format!(
        "{method}\n{canonical_uri}\n\n{canonical_headers}\n{signed_headers}\n{payload_sha256_hex}"
    );
    let canonical_hash = hex_encode(&sha256(canonical_request.as_bytes()));
    let scope = format!("{date_stamp}/{region}/{service}/aws4_request");
    let string_to_sign = format!("AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{canonical_hash}");

    let k_date = hmac_sha256(format!("AWS4{secret_access_key}").as_bytes(), date_stamp.as_bytes());
    let k_region = hmac_sha256(&k_date, region.as_bytes());
    let k_service = hmac_sha256(&k_region, service.as_bytes());
    let k_signing = hmac_sha256(&k_service, b"aws4_request");
    let signature = hex_encode(&hmac_sha256(&k_signing, string_to_sign.as_bytes()));

    format!(
        "AWS4-HMAC-SHA256 Credential={access_key_id}/{scope}, SignedHeaders={signed_headers}, Signature={signature}"
    )
}

fn utc_sigv4_timestamps() -> (String, String) {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    let days = secs.div_euclid(86_400);
    let sod = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    let hh = sod / 3600;
    let mm = (sod % 3600) / 60;
    let ss = sod % 60;
    let date_stamp = format!("{y:04}{m:02}{d:02}");
    let amz_date = format!("{date_stamp}T{hh:02}{mm:02}{ss:02}Z");
    (amz_date, date_stamp)
}

/// Howard Hinnant's Euclidean civil-date conversion from Unix days since 1970-01-01.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    let y = if m <= 2 { y + 1 } else { y };
    (y, m, d)
}

fn parse_http_status_and_body(raw: &[u8]) -> Result<(u16, Vec<u8>), String> {
    let sep = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or("malformed S3 HTTP response")?;
    let head = std::str::from_utf8(&raw[..sep]).map_err(|_| "non-utf8 S3 headers")?;
    let status_line = head.lines().next().ok_or("empty S3 status line")?;
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or("invalid S3 status code")?;
    Ok((status, raw[sep + 4..].to_vec()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::archive::LogicalChange;
    use std::collections::BTreeMap;
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread;

    #[test]
    fn s3_archive_sigv4_put_get_and_reopen_against_mock_s3() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();

        let objects: Arc<Mutex<BTreeMap<String, Vec<u8>>>> = Arc::new(Mutex::new(BTreeMap::new()));
        let auth_headers: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));

        let obj_bg = Arc::clone(&objects);
        let auth_bg = Arc::clone(&auth_headers);
        let stop_bg = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut s, _)) => {
                        let _ = s.set_nonblocking(false);
                        let mut buf = Vec::new();
                        let mut tmp = [0u8; 4096];
                        let head_end;
                        loop {
                            let n = s.read(&mut tmp).unwrap_or(0);
                            if n == 0 {
                                break;
                            }
                            buf.extend_from_slice(&tmp[..n]);
                            if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                head_end = p;
                                let head = std::str::from_utf8(&buf[..head_end]).unwrap().to_owned();
                                let mut lines = head.split("\r\n");
                                let req_line = lines.next().unwrap();
                                let mut parts = req_line.split_whitespace();
                                let method = parts.next().unwrap().to_owned();
                                let path = parts.next().unwrap().to_owned();
                                let mut content_len = 0usize;
                                for l in lines {
                                    if let Some((k, v)) = l.split_once(':') {
                                        if k.eq_ignore_ascii_case("content-length") {
                                            content_len = v.trim().parse().unwrap_or(0);
                                        }
                                        if k.eq_ignore_ascii_case("authorization") {
                                            auth_bg.lock().unwrap().push(v.trim().to_owned());
                                        }
                                    }
                                }
                                let mut body = buf[head_end + 4..].to_vec();
                                while body.len() < content_len {
                                    let m = s.read(&mut tmp).unwrap_or(0);
                                    if m == 0 {
                                        break;
                                    }
                                    body.extend_from_slice(&tmp[..m]);
                                }
                                body.truncate(content_len);
                                if method == "PUT" {
                                    obj_bg.lock().unwrap().insert(path, body);
                                    let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                                } else if method == "GET" {
                                    if let Some(val) = obj_bg.lock().unwrap().get(&path).cloned() {
                                        let hdr = format!(
                                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                            val.len()
                                        );
                                        let _ = s.write_all(hdr.as_bytes());
                                        let _ = s.write_all(&val);
                                    } else {
                                        let _ = s.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                                    }
                                }
                                break;
                            }
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });

        let cfg = S3Config {
            endpoint: format!("http://{addr}"),
            bucket: "sb6-prod".into(),
            region: "auto".into(),
            prefix: "wiggleroom".into(),
            access_key_id: "AKIAEXAMPLE".into(),
            secret_access_key: "secret-key-example".into(),
            timeout_secs: 5,
        };
        let mut s3 = S3Archive::open(cfg.clone()).unwrap();
        let rec1 = LogicalLogRecord::build(
            1,
            1,
            false,
            vec![LogicalChange::RowPut {
                partition: "acct:1".into(),
                collection: "solved".into(),
                key: "cat:1".into(),
                value: vec![1, 2, 3],
                position: 1,
            }],
        );
        let rec2 = LogicalLogRecord::build(
            1,
            2,
            true,
            vec![LogicalChange::AccountState {
                account_id: "acct:1".into(),
                kind: "standard".into(),
                status: "deleted".into(),
                auth_epoch: 2,
                deleted_at: Some(1_700_000_000),
            }],
        );
        assert_eq!(s3.append_contiguous(&rec1).unwrap(), 1);
        assert_eq!(s3.append_contiguous(&rec2).unwrap(), 2);
        assert_eq!(s3.highest_advertised_d(), 2);

        // Verify SigV4 headers were emitted on every S3 request!
        let auths = auth_headers.lock().unwrap();
        assert!(!auths.is_empty());
        assert!(auths.iter().all(|h| h.starts_with("AWS4-HMAC-SHA256 Credential=AKIAEXAMPLE/")));
        drop(auths);

        // Reopen S3Archive fresh and verify all records & erasure log hydrate cleanly!
        let reopened = S3Archive::open(cfg).unwrap();
        assert_eq!(reopened.highest_advertised_d(), 2);
        assert_eq!(reopened.read_all_records().unwrap(), vec![rec1, rec2.clone()]);
        assert_eq!(reopened.read_erasure_records().unwrap(), vec![rec2]);

        stop.store(true, Ordering::Release);
        let _ = handle.join();
    }
}
