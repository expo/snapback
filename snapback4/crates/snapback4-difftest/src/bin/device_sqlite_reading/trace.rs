//! Instrument the existing SQLite connections, without modifying the device.
//! Statement traces count executed VMs and result bytes. Scanstatus counts
//! visited entries (including both sides of a join); preupdate counts writes.
use rusqlite::ffi as sql;
use serde::Serialize;
use std::{
    cell::RefCell,
    collections::BTreeMap,
    ffi::{CStr, c_char, c_int, c_uint, c_void},
    ptr,
};

#[derive(Default, Serialize)]
struct Statement {
    calls: u64,
    trigger_steps: u64,
    results: u64,
    image_bytes_read: u64,
    visits: BTreeMap<String, u64>,
    loops: BTreeMap<String, u64>,
}

#[derive(Default, Serialize)]
struct Writes {
    inserts: u64,
    updates: u64,
    deletes: u64,
    new_image_bytes: u64,
    old_image_bytes: u64,
    new_mapped_key_bytes: u64,
    old_mapped_key_bytes: u64,
    new_mapped_value_bytes: u64,
}

#[derive(Default, Serialize)]
struct Reading {
    statements: BTreeMap<String, Statement>,
    writes: BTreeMap<String, Writes>,
}

thread_local! {
    static READING: RefCell<Option<Reading>> = const { RefCell::new(None) };
}

pub fn install(with_writes: bool) {
    assert!(
        cfg!(sqlite_scanstats),
        "build SQLite with SQLITE_ENABLE_STMT_SCANSTATUS and the binary with --cfg sqlite_scanstats"
    );
    // SAFETY: the callback owns no context pointer and has static lifetime.
    let rc = unsafe { sql::sqlite3_auto_extension(Some(connect)) };
    assert_eq!(rc, sql::SQLITE_OK);
    if with_writes {
        // SAFETY: the second callback has the same static lifetime.
        let rc = unsafe { sql::sqlite3_auto_extension(Some(connect_writes)) };
        assert_eq!(rc, sql::SQLITE_OK);
    }
}

pub fn measure<T>(label: &str, f: impl FnOnce() -> T) -> T {
    READING.with(|slot| assert!(slot.replace(Some(Reading::default())).is_none()));
    let result = f();
    let reading = READING.with(|slot| slot.take().unwrap());
    println!("{}", serde_json::json!({"call": label, "reading": reading}));
    result
}

unsafe extern "C" fn connect(
    db: *mut sql::sqlite3,
    _: *mut *mut c_char,
    _: *const sql::sqlite3_api_routines,
) -> c_int {
    let mask = sql::SQLITE_TRACE_STMT | sql::SQLITE_TRACE_ROW | sql::SQLITE_TRACE_PROFILE;
    // SAFETY: SQLite supplies a live database handle at auto-extension entry.
    unsafe {
        sql::sqlite3_trace_v2(db, mask, Some(trace), ptr::null_mut());
    }
    sql::SQLITE_OK
}

unsafe extern "C" fn connect_writes(
    db: *mut sql::sqlite3,
    _: *mut *mut c_char,
    _: *const sql::sqlite3_api_routines,
) -> c_int {
    // SAFETY: SQLite supplies a live database handle at auto-extension entry.
    unsafe { sql::sqlite3_preupdate_hook(db, Some(preupdate), ptr::null_mut()) };
    sql::SQLITE_OK
}

unsafe extern "C" fn trace(
    kind: c_uint,
    _: *mut c_void,
    stmt: *mut c_void,
    arg: *mut c_void,
) -> c_int {
    READING.with_borrow_mut(|reading| {
        let Some(reading) = reading else { return };
        let stmt: *mut sql::sqlite3_stmt = stmt.cast();
        // SAFETY: all three trace events supply a live statement for the
        // callback. SQLite holds its SQL and current column buffers alive.
        unsafe {
            let source = sql::sqlite3_sql(stmt);
            if source.is_null() {
                return;
            }
            let source = CStr::from_ptr(source).to_string_lossy();
            let source = source.trim();
            let count = reading.statements.entry(source.into()).or_default();
            match kind {
                sql::SQLITE_TRACE_STMT => {
                    if !arg.is_null() && CStr::from_ptr(arg.cast()).to_bytes().starts_with(b"--") {
                        count.trigger_steps += 1;
                    } else {
                        #[cfg(sqlite_scanstats)]
                        sql::sqlite3_stmt_scanstatus_reset(stmt);
                        count.calls += 1;
                    }
                }
                sql::SQLITE_TRACE_ROW => {
                    count.results += 1;
                    let column = if source.starts_with("SELECT r.data,")
                        || source.starts_with("SELECT data FROM r")
                    {
                        Some(0)
                    } else if source.starts_with("SELECT t, id, data FROM _device_base")
                        || source.starts_with("SELECT k, t, data FROM _device_snapshot")
                    {
                        Some(2)
                    } else if source.starts_with("SELECT k, data FROM _device_snapshot") {
                        Some(1)
                    } else {
                        None
                    };
                    if let Some(column) = column {
                        count.image_bytes_read += sql::sqlite3_column_bytes(stmt, column) as u64;
                    }
                }
                sql::SQLITE_TRACE_PROFILE => {
                    #[cfg(sqlite_scanstats)]
                    for n in 0.. {
                        let mut name: *const c_char = ptr::null();
                        let flags = 0; // Only query loops, no overlapping plan nodes.
                        if sql::sqlite3_stmt_scanstatus_v2(
                            stmt,
                            n,
                            sql::SQLITE_SCANSTAT_NAME,
                            flags,
                            (&mut name as *mut *const c_char).cast(),
                        ) != 0
                        {
                            break;
                        }
                        if name.is_null() {
                            continue;
                        }
                        let name = CStr::from_ptr(name).to_string_lossy();
                        let mut visits: i64 = 0;
                        let mut loops: i64 = 0;
                        sql::sqlite3_stmt_scanstatus_v2(
                            stmt,
                            n,
                            sql::SQLITE_SCANSTAT_NVISIT,
                            flags,
                            (&mut visits as *mut i64).cast(),
                        );
                        sql::sqlite3_stmt_scanstatus_v2(
                            stmt,
                            n,
                            sql::SQLITE_SCANSTAT_NLOOP,
                            flags,
                            (&mut loops as *mut i64).cast(),
                        );
                        *count.visits.entry(name.to_string()).or_default() += visits.max(0) as u64;
                        *count.loops.entry(name.into_owned()).or_default() += loops.max(0) as u64;
                    }
                }
                _ => {}
            }
        }
    });
    0
}

#[derive(Default)]
struct Sizes {
    key: u64,
    image: u64,
    value: u64,
}

// SAFETY: called only during SQLite's preupdate callback. The column helper
// supplies the byte length of one of its live TEXT/BLOB/NULL values.
unsafe fn sizes(db: *mut sql::sqlite3, table: &str, old: bool) -> Sizes {
    let column = |n| {
        let mut value = ptr::null_mut();
        let get = if old {
            sql::sqlite3_preupdate_old
        } else {
            sql::sqlite3_preupdate_new
        };
        // SAFETY: each accessed column exists on the named table; failed
        // lookups leave no value to dereference.
        unsafe {
            if get(db, n, &mut value) == sql::SQLITE_OK && !value.is_null() {
                sql::sqlite3_value_bytes(value) as u64
            } else {
                0
            }
        }
    };
    // Use fixed 8-byte generation and catalog numbers. The outbox id side
    // key is counted alongside its sequence key. These are payload sizes
    // without allocator/map overhead.
    let (key, image, value) = match table {
        "r" => (17 + column(1), column(2), column(2)),
        "i" | "_device_index_load" => (17 + column(1), 0, column(2)),
        "_device_snapshot" => (1 + column(0), column(2), 8 + column(2)),
        "_device_base" => (9 + column(1), column(2), 1 + column(2)),
        "_device_outbox" => (10 + column(1), 0, 8 + column(2)),
        "_meta" => (1 + column(0), 0, column(1)),
        "_cap_counts" => (9 + column(1), 0, 8),
        _ => (0, 0, 0),
    };
    Sizes { key, image, value }
}

unsafe extern "C" fn preupdate(
    _: *mut c_void,
    db: *mut sql::sqlite3,
    op: c_int,
    _: *const c_char,
    table: *const c_char,
    _: i64,
    _: i64,
) {
    READING.with_borrow_mut(|reading| {
        let Some(reading) = reading else { return };
        // SAFETY: SQLite supplies the named table and both operation images
        // for the lifetime of the preupdate callback.
        let table = unsafe { CStr::from_ptr(table) }.to_string_lossy();
        let writes = reading.writes.entry(table.to_string()).or_default();
        match op {
            sql::SQLITE_INSERT => writes.inserts += 1,
            sql::SQLITE_UPDATE => writes.updates += 1,
            sql::SQLITE_DELETE => writes.deletes += 1,
            _ => return,
        }
        if op != sql::SQLITE_INSERT {
            let old = unsafe { sizes(db, &table, true) };
            writes.old_image_bytes += old.image;
            writes.old_mapped_key_bytes += old.key;
        }
        if op != sql::SQLITE_DELETE {
            let new = unsafe { sizes(db, &table, false) };
            writes.new_image_bytes += new.image;
            writes.new_mapped_key_bytes += new.key;
            writes.new_mapped_value_bytes += new.value;
        }
    });
}
