//! Rebuildable, scoped copies of authorized terminal content.

use anyhow::{ensure, Result};
use polar_station_protocol::{mobile_terminal_wire as wire, MobileSessionLocatorV1};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde_json::Value;
use std::{
    path::PathBuf,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const ACTIVE_PAGES: i64 = 241_664; // 944 MiB, plus a bounded write and rollback journal.
const RETENTION_SECONDS: i64 = 7 * 24 * 60 * 60;

pub struct TerminalCache {
    path: PathBuf,
}

impl TerminalCache {
    pub(super) fn new(path: PathBuf) -> Self {
        Self { path }
    }

    fn open(&self) -> Result<Connection> {
        let db = Connection::open(&self.path)?;
        db.busy_timeout(Duration::from_secs(1))?;
        db.execute_batch(
            "PRAGMA page_size=4096;
             PRAGMA journal_mode=DELETE;
             PRAGMA auto_vacuum=INCREMENTAL;
             PRAGMA max_page_count=249856;
             PRAGMA temp_store=MEMORY;
             CREATE TABLE IF NOT EXISTS scope (
                host TEXT NOT NULL, locator TEXT NOT NULL, identity TEXT NOT NULL,
                PRIMARY KEY (host, locator)
             ) STRICT;
             CREATE TABLE IF NOT EXISTS content (
                id INTEGER PRIMARY KEY, host TEXT NOT NULL, locator TEXT NOT NULL,
                kind INTEGER NOT NULL, page INTEGER NOT NULL, value BLOB NOT NULL, touched INTEGER NOT NULL, captured INTEGER NOT NULL
             ) STRICT;
             CREATE INDEX IF NOT EXISTS scope_content ON content (host, locator, kind, page, id);
             CREATE INDEX IF NOT EXISTS least_recently_read ON content (touched, id);"
        )?;
        Ok(db)
    }

    pub fn bind(&self, locator: &MobileSessionLocatorV1, identity: &str) -> Result<()> {
        ensure!(
            identity.len() == 64 && identity.bytes().all(|byte| byte.is_ascii_hexdigit()),
            "Invalid terminal cache scope"
        );
        let (host, key) = key(locator)?;
        let mut db = self.open()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let previous: Option<String> = tx
            .query_row(
                "SELECT identity FROM scope WHERE host=?1 AND locator=?2",
                params![host, key],
                |row| row.get(0),
            )
            .optional()?;
        if previous.as_deref() != Some(identity) {
            tx.execute(
                "INSERT INTO scope (host,locator,identity) VALUES (?1,?2,?3)
                ON CONFLICT(host,locator) DO UPDATE SET identity=excluded.identity",
                params![host, key, identity],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn history(&self, locator: &MobileSessionLocatorV1, page: u32) -> Result<Option<Value>> {
        self.read(locator, 0, Some(i64::from(page)), None)
    }

    pub fn frame(
        &self,
        locator: &MobileSessionLocatorV1,
        before: Option<i64>,
        after: Option<i64>,
    ) -> Result<Option<Value>> {
        self.read(locator, 1, before, after)
    }

    fn read(
        &self,
        locator: &MobileSessionLocatorV1,
        kind: i64,
        page: Option<i64>,
        after: Option<i64>,
    ) -> Result<Option<Value>> {
        if !self.path.exists() {
            return Ok(None);
        }
        let (host, key) = key(locator)?;
        let mut db = self.open()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let identity: Option<String> = tx
            .query_row(
                "SELECT identity FROM scope WHERE host=?1 AND locator=?2",
                params![host, key],
                |row| row.get(0),
            )
            .optional()?;
        let Some(identity) = identity else {
            return Ok(None);
        };
        let scoped = format!("{key}:{identity}");
        let query = if kind == 0 {
            "SELECT id,value,captured FROM content WHERE host=?1 AND locator=?2 AND kind=?3 AND page=?4 AND touched>=?5 ORDER BY id DESC LIMIT 1"
        } else if after.is_some() {
            "SELECT id,value,captured FROM content WHERE host=?1 AND locator=?2 AND kind=?3 AND id>?4 AND touched>=?5 ORDER BY id LIMIT 1"
        } else {
            "SELECT id,value,captured FROM content WHERE host=?1 AND locator=?2 AND kind=?3 AND id<?4 AND touched>=?5 ORDER BY id DESC LIMIT 1"
        };
        let cursor = after.or(page).unwrap_or(i64::MAX);
        let entry: Option<(i64, Vec<u8>, i64)> = tx
            .query_row(
                query,
                params![host, scoped, kind, cursor, now() - RETENTION_SECONDS],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let Some((id, bytes, captured)) = entry else {
            return Ok(None);
        };
        let value = wire::unpack_terminal_cache(&bytes)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
        if value.is_some() {
            tx.execute(
                "UPDATE content SET touched=?1 WHERE id=?2",
                params![now(), id],
            )?;
        }
        tx.commit()?;
        Ok(value.map(|value| {
            if kind == 1 {
                serde_json::json!({"id":id,"frame":value,"capturedAt":captured})
            } else {
                value
            }
        }))
    }

    pub fn store(
        &self,
        locator: &MobileSessionLocatorV1,
        scope: &str,
        page: Option<u32>,
        value: &Value,
    ) -> Result<()> {
        let (host, key) = key(locator)?;
        let scoped = format!("{key}:{scope}");
        let bytes = wire::pack_terminal_cache(&serde_json::to_vec(value)?)?;
        let mut db = self.open()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let known: Option<String> = tx
            .query_row(
                "SELECT identity FROM scope WHERE host=?1 AND locator=?2",
                params![host, key],
                |row| row.get(0),
            )
            .optional()?;
        if known.as_deref() != Some(scope) {
            return Ok(());
        }
        let kind = i64::from(page.is_none());
        let page = page.map_or(0, i64::from);
        let previous: Option<(i64, Vec<u8>)> = tx.query_row(
            "SELECT id,value FROM content WHERE host=?1 AND locator=?2 AND kind=?3 AND page=?4 ORDER BY id DESC LIMIT 1",
            params![host, scoped, kind, page], |row| Ok((row.get(0)?, row.get(1)?)),
        ).optional()?;
        if let Some((id, existing)) = previous {
            if existing == bytes {
                tx.execute(
                    "UPDATE content SET touched=?1 WHERE id=?2",
                    params![now(), id],
                )?;
                tx.commit()?;
                return Ok(());
            }
            if kind == 0 {
                tx.execute("DELETE FROM content WHERE id=?1", [id])?;
            }
        }
        tx.execute(
            "DELETE FROM content WHERE id IN (
            SELECT id FROM content WHERE touched<?1 ORDER BY touched,id LIMIT 16)",
            [now() - RETENTION_SECONDS],
        )?;
        let used: i64 = tx.pragma_query_value(None, "page_count", |row| row.get(0))?;
        let free: i64 = tx.pragma_query_value(None, "freelist_count", |row| row.get(0))?;
        let low_space = low_disk_space(&self.path);
        if low_space || used - free >= ACTIVE_PAGES {
            tx.execute(
                "DELETE FROM content WHERE id IN (
                SELECT id FROM content ORDER BY touched,id LIMIT 16)",
                [],
            )?;
            let free_after: i64 =
                tx.pragma_query_value(None, "freelist_count", |row| row.get(0))?;
            if low_space || used - free_after >= ACTIVE_PAGES {
                tx.commit()?;
                db.execute_batch("PRAGMA incremental_vacuum(1024);")?;
                return Ok(());
            }
        }
        tx.execute("INSERT INTO content (host,locator,kind,page,value,touched,captured) VALUES (?1,?2,?3,?4,?5,?6,?6)",
            params![host, scoped, kind, page, bytes, now()])?;
        tx.commit()?;
        Ok(())
    }

    pub fn purge(&self, host: &str) -> Result<()> {
        if !self.path.exists() {
            return Ok(());
        }
        let db = self.open()?;
        db.execute("DELETE FROM scope WHERE host=?1", [host])?;
        // Never write a rollback journal proportional to the entire cache.
        while db.execute(
            "DELETE FROM content WHERE id IN (
            SELECT id FROM content WHERE host=?1 LIMIT 16)",
            [host],
        )? != 0
        {}
        Ok(())
    }
}

fn key(locator: &MobileSessionLocatorV1) -> Result<(&str, String)> {
    locator.validate()?;
    Ok((&locator.host_node_id, serde_json::to_string(locator)?))
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

#[cfg(unix)]
fn low_disk_space(path: &std::path::Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    let mut usage = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // statvfs initializes the result only when the call succeeds.
    if unsafe { libc::statvfs(path.as_ptr(), usage.as_mut_ptr()) } != 0 {
        return false;
    }
    let usage = unsafe { usage.assume_init() };
    u128::from(usage.f_bavail) * u128::from(usage.f_frsize) < 64 * 1024 * 1024
}

#[cfg(not(unix))]
fn low_disk_space(_: &std::path::Path) -> bool {
    false
}
