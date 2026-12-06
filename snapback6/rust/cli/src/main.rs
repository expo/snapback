//! Deployable single-binary Snapback 6 server & toolchain CLI (`snapback6`).
//!
//! Commands:
//! - `snapback6 serve`: serves HTTP/HTTPS with `.serve.lock` single-writer custody,
//!   Directory or S3/R2 SigV4 off-machine archive, Apple `.p8` ES256 signing, and JWKS OAuth.
//! - `snapback6 backup`: live non-blocking `VACUUM INTO` snapshot + integrity check + signed manifest.
//! - `snapback6 restore`: safe restore from snapshot + contiguous archive + erasure log, minting
//!   a strictly new incarnation and refusing lossy restores unless `--accept-data-loss` is given.
//! - `snapback6 codegen`: emits typed `#![forbid(unsafe_code)]` Rust structs, `Row` codecs,
//!   and collection handle helpers from a `snapback6-schema` JSON file.
//!
//! `#![forbid(unsafe_code)]`.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use snapback6_schema::{FieldType, Schema, validate};
use snapback6_server::archive::{
    ArchiveSink, DirectoryArchive, DurabilityMode, ServeLock, backup_sqlite_file,
    restore_from_archive_sink,
};
use snapback6_server::auth_crypto::{AppleP8Signer, JwksOAuthVerifier, ProviderOidcConfig};
use snapback6_server::engine::{CompatibilityPolicy, ServerEngine};
use snapback6_server::http::{HttpServerState, RunningServer};
use snapback6_server::runtime::{UnifiedServerConfig, UnifiedServerHandle};
use snapback6_server::s3_archive::{S3Archive, S3Config};
use snapback6_tier3::types::Tier3Schema;
use snapback6_wire::Limits;

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("snapback6: {msg}");
            ExitCode::FAILURE
        }
    }
}

pub fn run(args: &[String]) -> Result<(), String> {
    let Some((cmd, rest)) = args.split_first() else {
        print_usage();
        return Err("missing command (expected: serve | backup | restore | codegen)".into());
    };
    match cmd.as_str() {
        "serve" => cmd_serve(rest),
        "backup" => cmd_backup(rest),
        "restore" => cmd_restore(rest),
        "codegen" => cmd_codegen(rest),
        "-h" | "--help" | "help" => {
            print_usage();
            Ok(())
        }
        other => Err(format!("unknown command `{other}` (expected: serve | backup | restore | codegen)")),
    }
}

fn print_usage() {
    println!(
        "snapback6 — Snapback 6 server & Rust toolchain\n\n\
         USAGE:\n\
           snapback6 serve   --dir <data-dir> --schema <schema.json> [--tier3-schema <tier3.json>]\n\
                             [--bind 127.0.0.1:8080] [--durability ephemeral|async|sync] [--archive-dir <path>]\n\
                             [--s3-endpoint <url> --s3-bucket <bucket> --s3-region <r> --s3-prefix <p>]\n\
                             [--tls-cert <cert.pem> --tls-key <key.pem>]\n\
                             [--service-token <tok>] [--redirect-scheme <scheme://>]\n\
                             [--apple-p8 <key.p8> --apple-key-id <kid> --apple-team-id <tid> --apple-client-id <cid>]\n\
                             [--jwks-config <jwks.json>] [--once-ready-exit]\n\
           snapback6 backup  --db <store.sqlite> --out <backup.sqlite>\n\
           snapback6 restore --backup <backup.sqlite> --out <restored.sqlite>\n\
                             [--archive-dir <dir> | --s3-endpoint <url> --s3-bucket <bucket> ...]\n\
                             [--accept-data-loss]\n\
           snapback6 codegen --schema <schema.json> --out <generated.rs>\n"
    );
}

fn parse_flags(args: &[String]) -> Result<BTreeMap<String, String>, String> {
    let mut map = BTreeMap::new();
    let mut i = 0;
    while i < args.len() {
        let k = &args[i];
        if !k.starts_with("--") {
            return Err(format!("unexpected positional argument `{k}`"));
        }
        if matches!(k.as_str(), "--accept-data-loss" | "--once-ready-exit") {
            map.insert(k.clone(), "true".into());
            i += 1;
            continue;
        }
        let val = args
            .get(i + 1)
            .ok_or_else(|| format!("missing value for `{k}`"))?;
        map.insert(k.clone(), val.clone());
        i += 2;
    }
    Ok(map)
}

fn require_flag<'a>(flags: &'a BTreeMap<String, String>, name: &str) -> Result<&'a str, String> {
    flags
        .get(name)
        .map(String::as_str)
        .ok_or_else(|| format!("missing required flag `{name}`"))
}

fn load_schema(path: &Path) -> Result<Schema, String> {
    let text = fs::read_to_string(path)
        .map_err(|e| format!("read schema {}: {e}", path.display()))?;
    let schema: Schema =
        serde_json::from_str(&text).map_err(|e| format!("parse schema {}: {e}", path.display()))?;
    validate(&schema).map_err(|e| format!("invalid schema {}: {e}", path.display()))?;
    Ok(schema)
}

fn build_archive_sink(flags: &BTreeMap<String, String>) -> Result<Option<Box<dyn ArchiveSink>>, String> {
    if let Some(dir) = flags.get("--archive-dir") {
        let arch = DirectoryArchive::open(dir)?;
        return Ok(Some(Box::new(arch)));
    }
    if let Some(endpoint) = flags.get("--s3-endpoint") {
        let bucket = require_flag(flags, "--s3-bucket")?.to_owned();
        let region = flags
            .get("--s3-region")
            .cloned()
            .unwrap_or_else(|| "auto".into());
        let prefix = flags.get("--s3-prefix").cloned().unwrap_or_default();
        let access_key_id = flags
            .get("--s3-access-key")
            .cloned()
            .or_else(|| env::var("SNAPBACK6_S3_ACCESS_KEY_ID").ok())
            .or_else(|| env::var("AWS_ACCESS_KEY_ID").ok())
            .ok_or("S3 archive requires --s3-access-key or AWS_ACCESS_KEY_ID")?;
        let secret_access_key = flags
            .get("--s3-secret-key")
            .cloned()
            .or_else(|| env::var("SNAPBACK6_S3_SECRET_ACCESS_KEY").ok())
            .or_else(|| env::var("AWS_SECRET_ACCESS_KEY").ok())
            .ok_or("S3 archive requires --s3-secret-key or AWS_SECRET_ACCESS_KEY")?;
        let s3 = S3Archive::open(S3Config {
            endpoint: endpoint.clone(),
            bucket,
            region,
            prefix,
            access_key_id,
            secret_access_key,
            timeout_secs: 15,
        })?;
        return Ok(Some(Box::new(s3)));
    }
    Ok(None)
}

fn cmd_serve(args: &[String]) -> Result<(), String> {
    let flags = parse_flags(args)?;
    let data_dir = PathBuf::from(require_flag(&flags, "--dir")?);
    let schema_path = PathBuf::from(require_flag(&flags, "--schema")?);
    let schema = load_schema(&schema_path)?;

    // Exclusive `.serve.lock` custody guard (`LLP 5000` §10.1).
    let _lock = ServeLock::acquire(&data_dir)?;

    let durability = match flags
        .get("--durability")
        .map(String::as_str)
        .unwrap_or("ephemeral")
    {
        "ephemeral" => DurabilityMode::Ephemeral,
        "async" => DurabilityMode::AsyncArchive,
        "sync" => DurabilityMode::SyncArchive,
        other => {
            return Err(format!(
                "invalid --durability `{other}` (expected ephemeral|async|sync)"
            ));
        }
    };
    let archive = build_archive_sink(&flags)?;
    if durability != DurabilityMode::Ephemeral && archive.is_none() {
        return Err(
            "non-ephemeral durability requires --archive-dir or --s3-endpoint".into(),
        );
    }

    let service_token = flags
        .get("--service-token")
        .cloned()
        .or_else(|| env::var("SNAPBACK6_SERVICE_TOKEN").ok())
        .unwrap_or_else(|| "dev-service-token".into());
    let bind_addr = flags
        .get("--bind")
        .cloned()
        .unwrap_or_else(|| "127.0.0.1:8080".into());
    let redirect_scheme = flags
        .get("--redirect-scheme")
        .cloned()
        .unwrap_or_else(|| "snapback://".into());

    // Unified concurrent Tier-3 server runtime when `--tier3-schema` is provided (`LLP 5000.007`).
    if let Some(t3_path) = flags.get("--tier3-schema") {
        let t3_text = fs::read_to_string(t3_path)
            .map_err(|e| format!("read --tier3-schema {t3_path}: {e}"))?;
        let tier3_schema: Tier3Schema = serde_json::from_str(&t3_text)
            .map_err(|e| format!("parse --tier3-schema {t3_path}: {e}"))?;
        let mut ucfg = UnifiedServerConfig::dev_default(data_dir.clone(), schema, tier3_schema);
        ucfg.durability = durability;
        ucfg.archive_dir = flags.get("--archive-dir").map(PathBuf::from);
        if let Some(endpoint) = flags.get("--s3-endpoint") {
            let bucket = require_flag(&flags, "--s3-bucket")?.to_owned();
            let region = flags
                .get("--s3-region")
                .cloned()
                .unwrap_or_else(|| "auto".into());
            let prefix = flags.get("--s3-prefix").cloned().unwrap_or_default();
            let access_key_id = flags
                .get("--s3-access-key")
                .cloned()
                .or_else(|| env::var("SNAPBACK6_S3_ACCESS_KEY_ID").ok())
                .or_else(|| env::var("AWS_ACCESS_KEY_ID").ok())
                .ok_or("S3 archive requires --s3-access-key or AWS_ACCESS_KEY_ID")?;
            let secret_access_key = flags
                .get("--s3-secret-key")
                .cloned()
                .or_else(|| env::var("SNAPBACK6_S3_SECRET_ACCESS_KEY").ok())
                .or_else(|| env::var("AWS_SECRET_ACCESS_KEY").ok())
                .ok_or("S3 archive requires --s3-secret-key or AWS_SECRET_ACCESS_KEY")?;
            ucfg.s3_config = Some(S3Config {
                endpoint: endpoint.clone(),
                bucket,
                region,
                prefix,
                access_key_id,
                secret_access_key,
                timeout_secs: 15,
            });
        }
        if let (Some(cert_path), Some(key_path)) =
            (flags.get("--tls-cert"), flags.get("--tls-key"))
        {
            ucfg.tls_cert_pem = Some(
                fs::read(cert_path).map_err(|e| format!("read --tls-cert: {e}"))?,
            );
            ucfg.tls_key_pem = Some(
                fs::read(key_path).map_err(|e| format!("read --tls-key: {e}"))?,
            );
        }
        ucfg.service_token = service_token;
        ucfg.redirect_scheme = redirect_scheme;
        ucfg.bind_addr = bind_addr;
        let running = UnifiedServerHandle::start(ucfg)?;
        println!(
            "snapback6 unified Tier-3 listening on {} (dir={}, durability={durability:?})",
            running.addr,
            data_dir.display()
        );
        if flags.contains_key("--once-ready-exit") {
            drop(running);
            return Ok(());
        }
        loop {
            thread::sleep(Duration::from_secs(1));
        }
    }

    let db_path = data_dir.join("store.sqlite");
    let mut engine = ServerEngine::open_with_sink(
        &db_path,
        schema,
        Limits::default(),
        1,
        durability,
        archive,
        &service_token,
    )?;

    if let Some(p8_path) = flags.get("--apple-p8") {
        let pem = fs::read_to_string(p8_path)
            .map_err(|e| format!("read --apple-p8 {p8_path}: {e}"))?;
        let kid = require_flag(&flags, "--apple-key-id")?;
        let tid = require_flag(&flags, "--apple-team-id")?;
        let cid = require_flag(&flags, "--apple-client-id")?;
        engine.set_apple_signer(AppleP8Signer::from_pkcs8_pem(kid, tid, cid, &pem)?);
    }
    engine.set_compat_policy(CompatibilityPolicy::default());

    let mut state = HttpServerState::new(engine, redirect_scheme);
    if let Some(jwks_path) = flags.get("--jwks-config") {
        let text = fs::read_to_string(jwks_path)
            .map_err(|e| format!("read --jwks-config {jwks_path}: {e}"))?;
        let parsed: BTreeMap<String, serde_json::Value> =
            serde_json::from_str(&text).map_err(|e| format!("parse jwks config: {e}"))?;
        let mut verifier = JwksOAuthVerifier::default();
        for (provider, val) in parsed {
            let issuer = val["issuer"]
                .as_str()
                .ok_or_else(|| format!("jwks provider `{provider}` missing issuer"))?
                .to_owned();
            let allowed_audiences: Vec<String> = val["allowed_audiences"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            let jwks = serde_json::from_value(val["jwks"].clone())
                .map_err(|e| format!("jwks provider `{provider}` bad jwks: {e}"))?;
            let accept_sha256_hashed_nonce = val["accept_sha256_hashed_nonce"]
                .as_bool()
                .unwrap_or(provider == "apple");
            verifier.providers.insert(
                provider,
                ProviderOidcConfig {
                    issuer,
                    allowed_audiences,
                    jwks,
                    accept_sha256_hashed_nonce,
                },
            );
        }
        state.set_oauth_verifier(Arc::new(verifier));
    }

    let running = if let (Some(cert_path), Some(key_path)) =
        (flags.get("--tls-cert"), flags.get("--tls-key"))
    {
        let cert_pem = fs::read(cert_path).map_err(|e| format!("read --tls-cert: {e}"))?;
        let key_pem = fs::read(key_path).map_err(|e| format!("read --tls-key: {e}"))?;
        RunningServer::start_tls(state, &bind_addr, &cert_pem, &key_pem)?
    } else {
        RunningServer::start_on(state, &bind_addr)?
    };

    println!(
        "snapback6 listening on {} (dir={}, durability={durability:?})",
        running.addr,
        data_dir.display()
    );
    if flags.contains_key("--once-ready-exit") {
        drop(running);
        return Ok(());
    }
    loop {
        thread::sleep(Duration::from_secs(1));
    }
}

fn cmd_backup(args: &[String]) -> Result<(), String> {
    let flags = parse_flags(args)?;
    let db_path = PathBuf::from(require_flag(&flags, "--db")?);
    let out_path = PathBuf::from(require_flag(&flags, "--out")?);
    let manifest = backup_sqlite_file(&db_path, &out_path)?;
    println!(
        "{}",
        serde_json::to_string_pretty(&manifest).map_err(|e| e.to_string())?
    );
    Ok(())
}

fn cmd_restore(args: &[String]) -> Result<(), String> {
    let flags = parse_flags(args)?;
    let backup = PathBuf::from(require_flag(&flags, "--backup")?);
    let out = PathBuf::from(require_flag(&flags, "--out")?);
    let accept_loss = flags.contains_key("--accept-data-loss");
    let sink = build_archive_sink(&flags)?
        .ok_or("restore requires --archive-dir or --s3-endpoint")?;
    let (new_inc, pos) = restore_from_archive_sink(&backup, sink.as_ref(), &out, accept_loss)?;
    println!(
        "{}",
        serde_json::to_string_pretty(&serde_json::json!({
            "restoredPath": out.display().to_string(),
            "newIncarnation": new_inc,
            "restoredPosition": pos,
        }))
        .unwrap()
    );
    Ok(())
}

fn cmd_codegen(args: &[String]) -> Result<(), String> {
    let flags = parse_flags(args)?;
    let schema_path = PathBuf::from(require_flag(&flags, "--schema")?);
    let out_path = PathBuf::from(require_flag(&flags, "--out")?);
    let schema = load_schema(&schema_path)?;
    let code = generate_rust_module(&schema);
    if let Some(parent) = out_path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    fs::write(&out_path, code).map_err(|e| e.to_string())?;
    println!("generated {}", out_path.display());
    Ok(())
}

/// Emit clean, `#![forbid(unsafe_code)]`, typed Rust structs, `Row` encode/decode helpers,
/// and collection constants directly from a validated [`Schema`] (`LLP 5000.002` D2).
pub fn generate_rust_module(schema: &Schema) -> String {
    let mut out = String::new();
    out.push_str("// @generated by `snapback6 codegen` — do not edit by hand.\n");
    out.push_str("#![forbid(unsafe_code)]\n\n");
    out.push_str("use snapback6_wire::row::{FieldValue, Operation, Row};\n\n");
    out.push_str(&format!("pub const SCHEMA_FAMILY: u32 = {};\n", schema.family));
    out.push_str(&format!("pub const SCHEMA_REVISION: u32 = {};\n\n", schema.revision));

    for (ename, espec) in &schema.enums {
        let ty = to_pascal_case(ename);
        out.push_str("#[derive(Clone, Copy, Debug, PartialEq, Eq)]\n");
        out.push_str(&format!("pub enum {ty} {{\n"));
        for (tag, vname) in &espec.variants {
            out.push_str(&format!("    {} = {tag},\n", to_pascal_case(vname)));
        }
        if espec.open {
            out.push_str("    Unknown(u32),\n");
        }
        out.push_str("}\n\n");
        out.push_str(&format!("impl {ty} {{\n"));
        out.push_str("    pub fn tag(self) -> u32 {\n        match self {\n");
        for (tag, vname) in &espec.variants {
            out.push_str(&format!("            Self::{} => {tag},\n", to_pascal_case(vname)));
        }
        if espec.open {
            out.push_str("            Self::Unknown(v) => v,\n");
        }
        out.push_str("        }\n    }\n");
        out.push_str("    pub fn from_tag(tag: u32) -> Option<Self> {\n        match tag {\n");
        for (tag, vname) in &espec.variants {
            out.push_str(&format!("            {tag} => Some(Self::{}),\n", to_pascal_case(vname)));
        }
        if espec.open {
            out.push_str("            other => Some(Self::Unknown(other)),\n");
        } else {
            out.push_str("            _ => None,\n");
        }
        out.push_str("        }\n    }\n}\n\n");
    }

    for (gname, gspec) in &schema.groups {
        out.push_str(&format!(
            "// Group `{gname}` (audience: {:?}, write_authority: {:?})\n",
            gspec.audience, gspec.write_authority
        ));
        for (cname, cspec) in &gspec.collections {
            let struct_name = format!("{}Row", to_pascal_case(cname));
            let const_name = format!("COLLECTION_{}", cname.to_ascii_uppercase());
            out.push_str(&format!("pub const {const_name}: &str = \"{cname}\";\n"));
            out.push_str("#[derive(Clone, Debug, Default, PartialEq, Eq)]\n");
            out.push_str(&format!("pub struct {struct_name} {{\n"));
            for field in &cspec.fields {
                let rty = rust_field_type(&field.ty);
                out.push_str(&format!("    pub {}: Option<{rty}>,\n", field.name));
            }
            out.push_str("}\n\n");

            out.push_str(&format!("impl {struct_name} {{\n"));
            out.push_str("    pub fn to_row(&self) -> Row {\n        let mut row = Row::new();\n");
            for field in &cspec.fields {
                let num = field.number;
                let fname = &field.name;
                match &field.ty {
                    FieldType::Int => out.push_str(&format!(
                        "        if let Some(v) = self.{fname} {{ row.set({num}, FieldValue::Int(v)); }}\n"
                    )),
                    FieldType::Text => out.push_str(&format!(
                        "        if let Some(ref v) = self.{fname} {{ row.set({num}, FieldValue::Text(v.clone())); }}\n"
                    )),
                    FieldType::Bool => out.push_str(&format!(
                        "        if let Some(v) = self.{fname} {{ row.set({num}, FieldValue::Bool(v)); }}\n"
                    )),
                    FieldType::Bytes | FieldType::AssetRef => out.push_str(&format!(
                        "        if let Some(ref v) = self.{fname} {{ row.set({num}, FieldValue::Bytes(v.clone())); }}\n"
                    )),
                    FieldType::Enum(_) => out.push_str(&format!(
                        "        if let Some(v) = self.{fname} {{ row.set({num}, FieldValue::EnumTag(v.tag())); }}\n"
                    )),
                }
            }
            out.push_str("        row\n    }\n\n");

            out.push_str("    pub fn from_row(row: &Row) -> Self {\n        Self {\n");
            for field in &cspec.fields {
                let num = field.number;
                let fname = &field.name;
                match &field.ty {
                    FieldType::Int => out.push_str(&format!(
                        "            {fname}: match row.get({num}) {{ Some(FieldValue::Int(v)) => Some(*v), _ => None }},\n"
                    )),
                    FieldType::Text => out.push_str(&format!(
                        "            {fname}: match row.get({num}) {{ Some(FieldValue::Text(v)) => Some(v.clone()), _ => None }},\n"
                    )),
                    FieldType::Bool => out.push_str(&format!(
                        "            {fname}: match row.get({num}) {{ Some(FieldValue::Bool(v)) => Some(*v), _ => None }},\n"
                    )),
                    FieldType::Bytes | FieldType::AssetRef => out.push_str(&format!(
                        "            {fname}: match row.get({num}) {{ Some(FieldValue::Bytes(v)) => Some(v.clone()), _ => None }},\n"
                    )),
                    FieldType::Enum(en) => {
                        let ety = to_pascal_case(en);
                        out.push_str(&format!(
                            "            {fname}: match row.get({num}) {{ Some(FieldValue::EnumTag(t)) => {ety}::from_tag(*t), _ => None }},\n"
                        ));
                    }
                }
            }
            out.push_str("        }\n    }\n\n");

            out.push_str(&format!(
                "    pub fn put_op(&self, key: impl Into<String>) -> Operation {{\n\
                 \x20       Operation::Put {{\n\
                 \x20           collection: {const_name}.into(),\n\
                 \x20           key: key.into(),\n\
                 \x20           row: self.to_row(),\n\
                 \x20       }}\n\
                 \x20   }}\n"
            ));
            out.push_str("}\n\n");
        }
    }

    out
}

fn rust_field_type(ty: &FieldType) -> String {
    match ty {
        FieldType::Int => "i64".into(),
        FieldType::Text => "String".into(),
        FieldType::Bool => "bool".into(),
        FieldType::Bytes | FieldType::AssetRef => "Vec<u8>".into(),
        FieldType::Enum(name) => to_pascal_case(name),
    }
}

fn to_pascal_case(s: &str) -> String {
    let mut out = String::new();
    for part in s.split(['_', '-']) {
        let mut chars = part.chars();
        if let Some(first) = chars.next() {
            out.extend(first.to_uppercase());
            out.push_str(chars.as_str());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use snapback6_schema::{
        Audience, CollectionSpec, Convergence, EnumSpec, FieldSpec, GroupSpec, WriteAuthority,
    };
    use snapback6_wire::row::JoinKind;

    #[test]
    fn cli_serve_lock_backup_restore_and_codegen_round_trip() {
        let tmp = env::temp_dir().join(format!("sb6-cli-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let schema = Schema {
            family: 1,
            revision: 2,
            enums: BTreeMap::from([(
                "puzzle_tier".into(),
                EnumSpec {
                    open: false,
                    variants: BTreeMap::from([(1, "easy".into()), (2, "hard".into())]),
                },
            )]),
            groups: BTreeMap::from([(
                "progress".into(),
                GroupSpec {
                    audience: Audience::Account,
                    write_authority: WriteAuthority::Readers,
                    collections: BTreeMap::from([(
                        "best_times".into(),
                        CollectionSpec {
                            convergence: Convergence::FieldJoins,
                            fields: vec![FieldSpec {
                                number: 1,
                                name: "best_ms".into(),
                                ty: FieldType::Int,
                                join: Some(JoinKind::Min),
                            }],
                        },
                    )]),
                },
            )]),
            read_functions: BTreeMap::new(),
        };
        let schema_path = tmp.join("schema.json");
        fs::write(&schema_path, serde_json::to_vec_pretty(&schema).unwrap()).unwrap();

        // 1. Codegen emits clean typed Rust code!
        let gen_path = tmp.join("generated.rs");
        run(&[
            "codegen".into(),
            "--schema".into(),
            schema_path.display().to_string(),
            "--out".into(),
            gen_path.display().to_string(),
        ])
        .unwrap();
        let generated = fs::read_to_string(&gen_path).unwrap();
        assert!(generated.contains("pub struct BestTimesRow"));
        assert!(generated.contains("pub enum PuzzleTier"));
        assert!(generated.contains("pub fn to_row(&self) -> Row"));

        // 2. Serve boots with .serve.lock, binds cleanly, and releases lock on exit.
        let data_dir = tmp.join("data");
        let arch_dir = tmp.join("archive");
        run(&[
            "serve".into(),
            "--dir".into(),
            data_dir.display().to_string(),
            "--schema".into(),
            schema_path.display().to_string(),
            "--bind".into(),
            "127.0.0.1:0".into(),
            "--durability".into(),
            "sync".into(),
            "--archive-dir".into(),
            arch_dir.display().to_string(),
            "--once-ready-exit".into(),
        ])
        .unwrap();
        assert!(!data_dir.join(".serve.lock").exists());

        // 3. Backup via live VACUUM INTO + restore minting a new incarnation!
        let backup_path = tmp.join("backup.sqlite");
        run(&[
            "backup".into(),
            "--db".into(),
            data_dir.join("store.sqlite").display().to_string(),
            "--out".into(),
            backup_path.display().to_string(),
        ])
        .unwrap();
        assert!(backup_path.exists());
        assert!(backup_path.with_extension("manifest.json").exists());

        let restored_path = tmp.join("restored.sqlite");
        run(&[
            "restore".into(),
            "--backup".into(),
            backup_path.display().to_string(),
            "--archive-dir".into(),
            arch_dir.display().to_string(),
            "--out".into(),
            restored_path.display().to_string(),
        ])
        .unwrap();
        assert!(restored_path.exists());

        let _ = fs::remove_dir_all(&tmp);
    }
}
