//! Thin native FFI shim over `libsnapback4_device` (`LLP 1198` S1).
//!
//! Wraps Snapback 4's C ABI (`sb4_engine_info`, `sb4_open`, `sb4_open_reason`,
//! `sb4_call`, `sb4_free`, `sb4_close`) with explicit synchronous
//! [`SnapbackNativeHandle::on_suspend`] fencing matching Exact3's
//! `NativeLifecycle::on_suspend` contract. Because `snapback4-device` opens its
//! SQLite store with `SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE = true`, calling
//! `sb4_close` during background suspension releases the file lock immediately
//! without triggering WAL checkpoint work (`0xdead10cc`-safe on iOS).

use serde_json::Value;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::fmt;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::Arc;

type Sb4EngineInfoFn = unsafe extern "C" fn() -> *mut c_char;
type Sb4OpenFn = unsafe extern "C" fn(*const c_char, *const c_char) -> *mut c_void;
type Sb4OpenReasonFn = unsafe extern "C" fn(*const c_char, *const c_char) -> *mut c_char;
type Sb4CallFn = unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_char;
type Sb4FreeFn = unsafe extern "C" fn(*mut c_char);
type Sb4CloseFn = unsafe extern "C" fn(*mut c_void);

#[cfg(unix)]
const RTLD_NOW: c_int = 0x2;
#[cfg(all(unix, target_vendor = "apple"))]
const RTLD_LOCAL: c_int = 0x4;
#[cfg(all(unix, not(target_vendor = "apple")))]
const RTLD_LOCAL: c_int = 0x0;

#[cfg(unix)]
unsafe extern "C" {
    fn dlopen(filename: *const c_char, flags: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    fn dlclose(handle: *mut c_void) -> c_int;
    fn dlerror() -> *const c_char;
}

/// Errors produced by loading or calling `libsnapback4_device`.
#[derive(Debug)]
pub enum NativeError {
    LibraryLoad { path: PathBuf, message: String },
    MissingSymbol { symbol: &'static str, message: String },
    InvalidInput(String),
    OpenRefused { refusal: Value },
    Suspended,
    InvalidReply(String),
}

impl fmt::Display for NativeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LibraryLoad { path, message } => {
                write!(f, "failed to load {}: {message}", path.display())
            }
            Self::MissingSymbol { symbol, message } => {
                write!(f, "missing C ABI symbol `{symbol}`: {message}")
            }
            Self::InvalidInput(msg) => write!(f, "invalid input: {msg}"),
            Self::OpenRefused { refusal } => write!(f, "sb4_open refused: {refusal}"),
            Self::Suspended => write!(f, "snapback native handle is suspended/closed"),
            Self::InvalidReply(msg) => write!(f, "invalid JSON reply from libsnapback4_device: {msg}"),
        }
    }
}

impl std::error::Error for NativeError {}

/// Dynamically loaded `libsnapback4_device` library exposing Snapback 4's C ABI.
pub struct SnapbackLibrary {
    handle: *mut c_void,
    path: PathBuf,
    sb4_engine_info: Sb4EngineInfoFn,
    sb4_open: Sb4OpenFn,
    sb4_open_reason: Sb4OpenReasonFn,
    sb4_call: Sb4CallFn,
    sb4_free: Sb4FreeFn,
    sb4_close: Sb4CloseFn,
}

// SAFETY: The resolved function pointers and `dlopen` handle remain valid and
// immutable for the lifetime of `SnapbackLibrary`; individual device handles
// own their mutable `*mut c_void` pointer separately.
unsafe impl Send for SnapbackLibrary {}
unsafe impl Sync for SnapbackLibrary {}

impl SnapbackLibrary {
    /// Load `libsnapback4_device.{dylib,so}` from `path` and resolve all 6 C ABI symbols.
    #[cfg(unix)]
    pub fn load(path: impl AsRef<Path>) -> Result<Arc<Self>, NativeError> {
        let path = path.as_ref().to_path_buf();
        let c_path = to_cstring(
            path.to_str()
                .ok_or_else(|| NativeError::InvalidInput("library path must be UTF-8".into()))?,
            "library path",
        )?;
        // SAFETY: `c_path` is a valid NUL-terminated string; RTLD_NOW eagerly
        // verifies all symbols at load time.
        let handle = unsafe { dlopen(c_path.as_ptr(), RTLD_NOW | RTLD_LOCAL) };
        if handle.is_null() {
            return Err(NativeError::LibraryLoad {
                path,
                message: last_dlerror(),
            });
        }
        let load_all = || -> Result<Self, NativeError> {
            let sb4_engine_info: Sb4EngineInfoFn =
                unsafe { std::mem::transmute(resolve_symbol(handle, "sb4_engine_info")?) };
            let sb4_open: Sb4OpenFn =
                unsafe { std::mem::transmute(resolve_symbol(handle, "sb4_open")?) };
            let sb4_open_reason: Sb4OpenReasonFn =
                unsafe { std::mem::transmute(resolve_symbol(handle, "sb4_open_reason")?) };
            let sb4_call: Sb4CallFn =
                unsafe { std::mem::transmute(resolve_symbol(handle, "sb4_call")?) };
            let sb4_free: Sb4FreeFn =
                unsafe { std::mem::transmute(resolve_symbol(handle, "sb4_free")?) };
            let sb4_close: Sb4CloseFn =
                unsafe { std::mem::transmute(resolve_symbol(handle, "sb4_close")?) };
            Ok(Self {
                handle,
                path: path.clone(),
                sb4_engine_info,
                sb4_open,
                sb4_open_reason,
                sb4_call,
                sb4_free,
                sb4_close,
            })
        };
        match load_all() {
            Ok(lib) => Ok(Arc::new(lib)),
            Err(err) => {
                // SAFETY: `handle` came from a successful `dlopen` above.
                unsafe {
                    dlclose(handle);
                }
                Err(err)
            }
        }
    }

    #[cfg(not(unix))]
    pub fn load(path: impl AsRef<Path>) -> Result<Arc<Self>, NativeError> {
        Err(NativeError::LibraryLoad {
            path: path.as_ref().to_path_buf(),
            message: "dynamic loading via dlopen is only implemented on Unix hosts".into(),
        })
    }

    /// Path from which this library was loaded.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Read the engine build stamp (`sb4_engine_info`) without opening any store.
    pub fn engine_info(&self) -> Result<Value, NativeError> {
        // SAFETY: `sb4_engine_info` takes no arguments and returns a pointer
        // owned by `libsnapback4_device` to be freed with `sb4_free`.
        let ptr = unsafe { (self.sb4_engine_info)() };
        self.take_json(ptr)
    }

    fn take_json(&self, ptr: *mut c_char) -> Result<Value, NativeError> {
        if ptr.is_null() {
            return Err(NativeError::InvalidReply(
                "libsnapback4_device returned a null string pointer".into(),
            ));
        }
        // SAFETY: `ptr` is a valid NUL-terminated C string returned by
        // `libsnapback4_device`, freed immediately after copying.
        let text = unsafe { CStr::from_ptr(ptr) }
            .to_str()
            .map(str::to_owned)
            .map_err(|e| NativeError::InvalidReply(format!("non-UTF-8 reply: {e}")));
        unsafe {
            (self.sb4_free)(ptr);
        }
        let text = text?;
        serde_json::from_str(&text)
            .map_err(|e| NativeError::InvalidReply(format!("{e}: {text}")))
    }
}

impl Drop for SnapbackLibrary {
    fn drop(&mut self) {
        #[cfg(unix)]
        if !self.handle.is_null() {
            // SAFETY: `handle` came from `dlopen` and all device handles hold
            // an `Arc<SnapbackLibrary>`, so no device pointer outlives it.
            unsafe {
                dlclose(self.handle);
            }
            self.handle = ptr::null_mut();
        }
    }
}

/// Thin native handle over one open Snapback 4 device SQLite store.
///
/// Owns a single `*mut c_void` device handle returned by `sb4_open` and closes
/// it synchronously on [`Self::on_suspend`] or [`Drop`].
pub struct SnapbackNativeHandle {
    lib: Arc<SnapbackLibrary>,
    device: *mut c_void,
    store_path: PathBuf,
    suspended: bool,
}

// SAFETY: `SnapbackNativeHandle` holds exclusive ownership of its `sb4_open`
// device handle and requires `&mut self` for all FFI calls and suspension.
unsafe impl Send for SnapbackNativeHandle {}

impl SnapbackNativeHandle {
    /// Open (or create) the Snapback 4 SQLite store at `store_path`.
    ///
    /// Pass `backend_json` (`GET /schema` JSON or `{"initial_backend": ...}`) on
    /// first open, or `None` to reopen an already-installed store offline.
    pub fn open(
        lib: Arc<SnapbackLibrary>,
        store_path: impl AsRef<Path>,
        backend_json: Option<&str>,
    ) -> Result<Self, NativeError> {
        let store_path = store_path.as_ref().to_path_buf();
        let path_str = store_path
            .to_str()
            .ok_or_else(|| NativeError::InvalidInput("store path must be UTF-8".into()))?;
        let c_path = to_cstring(path_str, "store path")?;
        let c_backend = match backend_json {
            Some(text) => Some(to_cstring(text, "backend JSON")?),
            None => None,
        };
        let backend_ptr = c_backend.as_ref().map_or(ptr::null(), |c| c.as_ptr());

        // SAFETY: `c_path` and `backend_ptr` stay alive for the duration of
        // `sb4_open`, and `sb4_open_reason` reads the calling thread's recorded
        // refusal immediately if `sb4_open` returns null.
        let device = unsafe { (lib.sb4_open)(c_path.as_ptr(), backend_ptr) };
        if device.is_null() {
            let reason_ptr = unsafe { (lib.sb4_open_reason)(c_path.as_ptr(), backend_ptr) };
            let refusal = lib.take_json(reason_ptr)?;
            return Err(NativeError::OpenRefused { refusal });
        }

        Ok(Self {
            lib,
            device,
            store_path,
            suspended: false,
        })
    }

    /// Read the engine build stamp (`sb4_engine_info`).
    pub fn engine_info(&self) -> Result<Value, NativeError> {
        self.lib.engine_info()
    }

    /// Execute one JSON device call (`sb4_call`) and decode the JSON answer.
    pub fn call(&mut self, request: &Value) -> Result<Value, NativeError> {
        if self.device.is_null() || self.suspended {
            return Err(NativeError::Suspended);
        }
        let text = serde_json::to_string(request)
            .map_err(|e| NativeError::InvalidInput(format!("serialize request: {e}")))?;
        let c_req = to_cstring(&text, "request JSON")?;
        // SAFETY: `self.device` is live (checked above) and `c_req` is valid
        // NUL-terminated UTF-8 JSON for the duration of `sb4_call`.
        let reply_ptr = unsafe { (self.lib.sb4_call)(self.device, c_req.as_ptr()) };
        self.lib.take_json(reply_ptr)
    }

    /// Whether the underlying SQLite device handle is currently open.
    pub fn is_open(&self) -> bool {
        !self.device.is_null() && !self.suspended
    }

    /// Whether [`Self::on_suspend`] has been called on this handle.
    pub fn is_suspended(&self) -> bool {
        self.suspended
    }

    /// Path to the underlying SQLite store file.
    pub fn store_path(&self) -> &Path {
        &self.store_path
    }

    /// Synchronously close the Snapback 4 device handle and release the SQLite
    /// file lock (matching Exact3's `NativeLifecycle::on_suspend`, LLP 1198).
    ///
    /// Safe to call multiple times (idempotent) and safe during iOS background
    /// suspension (`0xdead10cc`-safe because `snapback4-device` configures
    /// `SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE = true`).
    pub fn on_suspend(&mut self) {
        if !self.device.is_null() {
            let ptr = self.device;
            self.device = ptr::null_mut();
            // SAFETY: `ptr` came from `sb4_open` and is nulled before closing
            // so `sb4_close` runs at most once.
            unsafe {
                (self.lib.sb4_close)(ptr);
            }
        }
        self.suspended = true;
    }
}

impl Drop for SnapbackNativeHandle {
    fn drop(&mut self) {
        self.on_suspend();
    }
}

fn to_cstring(value: &str, label: &str) -> Result<CString, NativeError> {
    CString::new(value)
        .map_err(|e| NativeError::InvalidInput(format!("{label} contains interior NUL: {e}")))
}

#[cfg(unix)]
fn resolve_symbol(handle: *mut c_void, name: &'static str) -> Result<*mut c_void, NativeError> {
    let c_name = to_cstring(name, name)?;
    // SAFETY: `handle` is an open `dlopen` handle and `c_name` is NUL-terminated.
    let sym = unsafe { dlsym(handle, c_name.as_ptr()) };
    if sym.is_null() {
        return Err(NativeError::MissingSymbol {
            symbol: name,
            message: last_dlerror(),
        });
    }
    Ok(sym)
}

#[cfg(unix)]
fn last_dlerror() -> String {
    // SAFETY: `dlerror` returns either null or a static/thread-local C string.
    let err = unsafe { dlerror() };
    if err.is_null() {
        "unknown dynamic loader error".into()
    } else {
        unsafe { CStr::from_ptr(err) }.to_string_lossy().into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::{BufRead, BufReader, Write};
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

    fn workspace_root() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../..")
            .canonicalize()
            .expect("resolve snapback4 workspace root")
    }

    fn device_library_path() -> PathBuf {
        if let Ok(explicit) = std::env::var("SNAPBACK4_DEVICE_LIB") {
            let path = PathBuf::from(explicit);
            assert!(path.is_file(), "SNAPBACK4_DEVICE_LIB does not exist: {}", path.display());
            return path;
        }
        let lib_name = if cfg!(target_vendor = "apple") {
            "libsnapback4_device.dylib"
        } else if cfg!(target_os = "windows") {
            "snapback4_device.dll"
        } else {
            "libsnapback4_device.so"
        };
        let root = workspace_root();
        let candidates = [
            root.join("target/debug").join(lib_name),
            root.join("target/release").join(lib_name),
        ];
        candidates
            .into_iter()
            .find(|p| p.is_file())
            .unwrap_or_else(|| {
                panic!(
                    "could not find {lib_name}; build it with `cargo build -p snapback4-device` or set SNAPBACK4_DEVICE_LIB"
                )
            })
    }

    fn snapback4_binary_path() -> PathBuf {
        if let Ok(explicit) = std::env::var("SNAPBACK4_BIN") {
            let path = PathBuf::from(explicit);
            assert!(path.is_file(), "SNAPBACK4_BIN does not exist: {}", path.display());
            return path;
        }
        let root = workspace_root();
        let candidates = [
            root.join("target/debug/snapback4"),
            root.join("target/release/snapback4"),
        ];
        candidates
            .into_iter()
            .find(|p| p.is_file())
            .unwrap_or_else(|| {
                panic!(
                    "could not find snapback4 binary; build it with `cargo build -p snapback4 --bin snapback4` or set SNAPBACK4_BIN"
                )
            })
    }

    /// Fetch the real compiled `apps/chat` backend JSON (`generation`, `schema`,
    /// `programs`) via `snapback4 sim apps/chat` (`GET /schema`).
    fn chat_backend_json() -> String {
        let root = workspace_root();
        let chat_dir = root.join("apps/chat");
        let mut child = Command::new(snapback4_binary_path())
            .args([
                "sim",
                chat_dir.to_str().unwrap(),
                "--clock",
                "1700000000000",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn snapback4 sim for apps/chat schema");
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let req = json!({
            "op": "handle-request",
            "replica": 1,
            "request": { "method": "GET", "path": "/schema" }
        });
        writeln!(stdin, "{req}").unwrap();
        stdin.flush().unwrap();
        drop(stdin);
        let mut line = String::new();
        let n = stdout.read_line(&mut line).unwrap();
        assert!(n > 0, "snapback4 sim returned no schema line");
        let status = child.wait().unwrap();
        assert!(status.success(), "snapback4 sim exited with {status}");
        let reply: Value = serde_json::from_str(line.trim()).unwrap();
        assert_eq!(reply["kind"], "response", "{reply}");
        assert_eq!(reply["response"]["status"], 200, "{reply}");
        reply["response"]["body"]
            .as_str()
            .expect("schema JSON body")
            .to_owned()
    }

    fn temp_store_dir(label: &str) -> PathBuf {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "sb4-exact-native-{label}-{}-{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn live_cdylib_opens_chat_store_runs_query_and_mutation_and_suspends_cleanly() {
        let lib = SnapbackLibrary::load(device_library_path()).expect("load libsnapback4_device");

        // 1. sb4_engine_info works without opening any store.
        let info = lib.engine_info().expect("sb4_engine_info");
        assert_eq!(info["format"], 1, "{info}");
        assert!(info["version"].as_str().is_some_and(|v| !v.is_empty()), "{info}");
        assert!(
            info["capabilities"]
                .as_array()
                .is_some_and(|caps| caps.iter().any(|c| c == "sync-generation-v1")),
            "{info}"
        );

        let dir = temp_store_dir("chat");
        let db_path = dir.join("device.sqlite");
        let backend_json = chat_backend_json();

        // 2. sb4_open_reason reports a structured refusal when backend JSON is malformed.
        let err = SnapbackNativeHandle::open(Arc::clone(&lib), &db_path, Some("{"))
            .err()
            .expect("malformed backend JSON must be refused");
        match err {
            NativeError::OpenRefused { refusal } => {
                assert_eq!(refusal["denied"]["code"], "E_INPUT", "{refusal}");
            }
            other => panic!("expected OpenRefused, got {other:?}"),
        }

        // 3. Open temporary SQLite store on the real apps/chat schema.
        let mut handle = SnapbackNativeHandle::open(Arc::clone(&lib), &db_path, Some(&backend_json))
            .expect("open apps/chat store via sb4_open");
        assert!(handle.is_open());
        assert!(!handle.is_suspended());
        assert_eq!(handle.store_path(), db_path.as_path());

        let state = handle.call(&json!({ "op": "state" })).expect("state call");
        assert_eq!(state["ok"]["generation"], 1, "{state}");

        // 4. Apply a sync snapshot page with a conversation + alice membership.
        let applied = handle
            .call(&json!({
                "op": "apply",
                "first": true,
                "page": {
                    "snapshot": true,
                    "watermark": 1,
                    "more": false,
                    "generation": 1,
                    "events": [
                        {
                            "table": "conversations",
                            "kind": "put",
                            "id": "conv-1",
                            "seq": 1,
                            "data": {
                                "id": "conv-1",
                                "title": "General",
                                "creatorId": "dev:alice"
                            }
                        },
                        {
                            "table": "memberships",
                            "kind": "put",
                            "id": "mem-1",
                            "seq": 1,
                            "data": {
                                "id": "mem-1",
                                "conversationId": "conv-1",
                                "principal": "dev:alice",
                                "role": "admin",
                                "joinedAt": 1700000000000i64
                            }
                        }
                    ]
                }
            }))
            .expect("apply snapshot page");
        assert!(applied.get("ok").is_some(), "apply failed: {applied}");

        // 5. Run real `thread` query via sb4_call (initially empty, watermark 1).
        let before = handle
            .call(&json!({
                "op": "query",
                "name": "thread",
                "viewer": "dev:alice",
                "args": { "conversationId": "conv-1" },
                "now": 1700000001000i64
            }))
            .expect("query thread before send");
        assert_eq!(before["ok"]["watermark"], 1, "{before}");
        assert_eq!(before["ok"]["data"], json!([]), "{before}");

        // 6. Run real optimistic `send` mutation prediction via sb4_call.
        let predicted = handle
            .call(&json!({
                "op": "predict",
                "name": "send",
                "viewer": "dev:alice",
                "args": { "conversationId": "conv-1", "body": "hello from native shim" },
                "now": 1700000005000i64,
                "newIds": ["msg-native-1"]
            }))
            .expect("predict send mutation");
        assert!(predicted.get("ok").is_some(), "predict failed: {predicted}");
        assert!(predicted["ok"].get("denied").is_none(), "predict denied: {predicted}");

        // 7. Follow-up `thread` query sees the predicted message immediately.
        let after = handle
            .call(&json!({
                "op": "query",
                "name": "thread",
                "viewer": "dev:alice",
                "args": { "conversationId": "conv-1" },
                "now": 1700000005000i64
            }))
            .expect("query thread after predict");
        assert_eq!(after["ok"]["data"][0]["body"], "hello from native shim", "{after}");
        assert_eq!(after["ok"]["data"][0]["authorId"], "dev:alice", "{after}");
        assert_eq!(after["ok"]["data"][0]["at"], 1700000005000i64, "{after}");

        // 8. Synchronous on_suspend() closes the handle cleanly and is idempotent.
        handle.on_suspend();
        assert!(!handle.is_open());
        assert!(handle.is_suspended());
        handle.on_suspend(); // idempotent second call
        assert!(matches!(
            handle.call(&json!({ "op": "state" })),
            Err(NativeError::Suspended)
        ));

        // 9. SQLite file lock is released: a fresh offline reopen succeeds immediately
        //    with `backend = None`, reads the persisted generation, and closes cleanly.
        let mut reopened = SnapbackNativeHandle::open(Arc::clone(&lib), &db_path, None)
            .expect("reopen persisted store offline after on_suspend");
        let reopened_state = reopened.call(&json!({ "op": "state" })).expect("state after reopen");
        assert_eq!(reopened_state["ok"]["generation"], 1, "{reopened_state}");
        assert_eq!(reopened_state["ok"]["watermark"], 1, "{reopened_state}");
        reopened.on_suspend();
        drop(reopened);
        drop(handle);

        // Verify the SQLite file and sidecars can be unlinked with no lingering locks.
        std::fs::remove_dir_all(&dir).expect("remove temp SQLite store dir after suspend");
    }
}
