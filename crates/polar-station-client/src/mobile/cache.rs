//! Mobile-private SQLite projections and durable compose state.

use anyhow::{ensure, Result};
use polar_station_protocol::mobile_wire::{MobileAddressV1, MobileInboxItemV1, MobileInboxPageV1, MOBILE_ADDRESS_LIMIT};
use polar_station_protocol::{
    MobileCatalogChangeV1, MobileSessionLocatorV1, MobileStationSessionV1,
};
use polar_station_session::session_list::{
    project_session_list, SessionListEntry, SessionListInput, SessionListSort,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashSet},
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

pub struct MobileCache {
    cache: Connection,
    durable: Connection,
    pub terminal: super::terminal_cache::TerminalCache,
}

#[derive(Serialize)]
pub struct CachedCatalog {
    pub host_label: String,
    pub sync_cursor: Option<String>,
    pub updated_at_ms: i64,
    pub sessions: Vec<MobileStationSessionV1>,
}

#[derive(Deserialize)]
pub struct CatalogQuery {
    pub hosts: Vec<String>,
    #[serde(default)]
    pub rows: Option<Vec<MobileStationSessionV1>>,
    #[serde(default)]
    pub excluding: HashSet<MobileSessionLocatorV1>,
    pub query: String,
    pub kind: String,
    pub host: String,
    pub project: String,
    pub status: String,
    pub sort: SessionListSort,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct SavedDraft {
    pub text: String,
    pub pending: Option<String>,
}

impl MobileCache {
    pub fn open(directory: &Path) -> Result<Self> {
        ensure!(
            directory.is_absolute(),
            "Station cache requires an absolute application directory"
        );
        std::fs::create_dir_all(directory)?;
        let cache = Connection::open(directory.join("station-cache.sqlite3"))?;
        let durable = Connection::open(directory.join("station-state.sqlite3"))?;
        cache.busy_timeout(Duration::from_secs(2))?;
        durable.busy_timeout(Duration::from_secs(2))?;
        cache.execute_batch(
            "PRAGMA page_size=4096;
             PRAGMA journal_mode=DELETE;
             PRAGMA max_page_count=1536;
             PRAGMA temp_store=MEMORY;
             CREATE TABLE IF NOT EXISTS session_summary (
                 host TEXT NOT NULL, locator TEXT NOT NULL,
                 value TEXT NOT NULL, read_at INTEGER NOT NULL,
                 PRIMARY KEY(host, locator)
             ) STRICT;
             CREATE TABLE IF NOT EXISTS sync_cursor (
                 host TEXT PRIMARY KEY, label TEXT NOT NULL, cursor TEXT,
                 updated_at_ms INTEGER NOT NULL
             ) STRICT;
             CREATE TABLE IF NOT EXISTS inbox_notice (
                 host TEXT PRIMARY KEY, value TEXT NOT NULL, read_at INTEGER NOT NULL
             ) STRICT;
             CREATE TABLE IF NOT EXISTS screen_snapshot (
                 host TEXT NOT NULL, locator TEXT NOT NULL, value TEXT NOT NULL,
                 read_at INTEGER NOT NULL, PRIMARY KEY(host, locator)
             ) STRICT;
             CREATE TABLE IF NOT EXISTS conversation_page (
                 host TEXT NOT NULL, locator TEXT NOT NULL, cursor TEXT NOT NULL,
                 revision TEXT NOT NULL, value TEXT NOT NULL, read_at INTEGER NOT NULL,
                 PRIMARY KEY(host, locator, cursor)
             ) STRICT;",
        )?;
        durable.execute_batch(
            "PRAGMA page_size=4096;
             PRAGMA journal_mode=DELETE;
             PRAGMA max_page_count=512;
             PRAGMA synchronous=FULL;
             CREATE TABLE IF NOT EXISTS input_snapshot (
                 locator TEXT PRIMARY KEY, value TEXT NOT NULL
             ) STRICT;
             CREATE TABLE IF NOT EXISTS host_addresses (
                 host TEXT PRIMARY KEY, value TEXT NOT NULL
             ) STRICT;
             CREATE TABLE IF NOT EXISTS host_known_addresses (
                 host TEXT PRIMARY KEY, value TEXT NOT NULL
             ) STRICT;
             CREATE TABLE IF NOT EXISTS host_connected_lan (
                 host TEXT PRIMARY KEY, value TEXT NOT NULL
             ) STRICT;
             CREATE TABLE IF NOT EXISTS host_alias (
                 host TEXT PRIMARY KEY, name TEXT NOT NULL
             ) STRICT;",
        )?;
        Ok(Self { cache, durable, terminal: super::terminal_cache::TerminalCache::new(directory.join("station-terminal.sqlite3")) })
    }

    pub fn host_aliases(&self) -> Result<BTreeMap<String, String>> {
        let mut query = self.durable.prepare("SELECT host,name FROM host_alias")?;
        let aliases = query
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(aliases)
    }

    pub fn save_host_alias(&self, host: &str, name: &str) -> Result<Option<String>> {
        let name = name.trim();
        if name.is_empty() {
            self.durable.execute("DELETE FROM host_alias WHERE host=?1", [host])?;
            return Ok(None);
        }
        ensure!(
            name.len() <= 96 && !name.chars().any(char::is_control),
            "Enter a single-line name up to 96 UTF-8 bytes."
        );
        self.durable.execute(
            "INSERT INTO host_alias VALUES (?1,?2)
             ON CONFLICT(host) DO UPDATE SET name=excluded.name",
            params![host, name],
        )?;
        Ok(Some(name.to_owned()))
    }

    pub fn addresses(&self, host: &str) -> Result<Vec<MobileAddressV1>> {
        address_list(&self.durable, "SELECT value FROM host_addresses WHERE host=?1", host)
    }

    pub fn save_addresses(&self, host: &str, addresses: &[polar_station_protocol::mobile_wire::MobileAddressV1]) -> Result<()> {
        write_addresses(&self.durable, host, addresses)
    }

    pub fn edit_address(
        &mut self,
        host: &str,
        previous: Option<&MobileAddressV1>,
        address: MobileAddressV1,
    ) -> Result<Vec<MobileAddressV1>> {
        let transaction = self.durable.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mut addresses = address_list(
            &transaction, "SELECT value FROM host_addresses WHERE host=?1", host)?;
        let replaced = previous.unwrap_or(&address).authority();
        let authority = address.authority();
        addresses.retain(|saved| {
            let saved = saved.authority();
            !saved.eq_ignore_ascii_case(&replaced) && !saved.eq_ignore_ascii_case(&authority)
        });
        addresses.push(address);
        write_addresses(&transaction, host, &addresses)?;
        transaction.commit()?;
        Ok(addresses)
    }

    pub fn known_addresses(&self, host: &str) -> Result<Vec<MobileAddressV1>> {
        address_list(&self.durable, "SELECT value FROM host_known_addresses WHERE host=?1", host)
    }

    pub fn connected_lan(&self, host: &str) -> Result<Option<MobileAddressV1>> {
        let value: Option<String> = self.durable.query_row(
            "SELECT value FROM host_connected_lan WHERE host=?1", [host], |row| row.get(0),
        ).optional()?;
        value.map(|value| serde_json::from_str(&value)).transpose().map_err(Into::into)
    }

    pub fn remember_connected_lan(&self, host: &str, address: &MobileAddressV1) -> Result<()> {
        if address.network == polar_station_protocol::mobile_wire::MobileNetworkV1::LocalNetwork {
            self.durable.execute(
                "INSERT INTO host_connected_lan VALUES (?1,?2)
                 ON CONFLICT(host) DO UPDATE SET value=excluded.value WHERE value<>excluded.value",
                params![host, serde_json::to_string(address)?],
            )?;
        }
        Ok(())
    }

    pub fn remember_addresses(&mut self, host: &str, fresh: Vec<MobileAddressV1>) -> Result<()> {
        let transaction = self.durable.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let previous = address_list(
            &transaction, "SELECT value FROM host_known_addresses WHERE host=?1", host)?;
        let mut seen = std::collections::HashSet::new();
        let addresses: Vec<_> = fresh.into_iter().chain(previous)
            .filter(|address| address.validate() && seen.insert(address.authority().to_ascii_lowercase()))
            .take(MOBILE_ADDRESS_LIMIT)
            .collect();
        transaction.execute(
            "INSERT INTO host_known_addresses VALUES (?1,?2)
             ON CONFLICT(host) DO UPDATE SET value=excluded.value",
            params![host, serde_json::to_string(&addresses)?],
        )?;
        transaction.commit()?;
        Ok(())
    }

    pub fn catalog(&self, host: &str) -> Result<CachedCatalog> {
        let (host_label, sync_cursor, updated_at_ms) = self
            .cache
            .query_row(
                "SELECT label,cursor,updated_at_ms FROM sync_cursor WHERE host=?1",
                [host],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?
            .unwrap_or_default();
        let mut query = self.cache.prepare(
            "SELECT value FROM session_summary WHERE host=?1 ORDER BY locator LIMIT 1000",
        )?;
        let values = query.query_map([host], |row| row.get::<_, String>(0))?;
        let sessions = values
            .map(|data| Ok(serde_json::from_str(&data?)?))
            .collect::<Result<Vec<_>>>()?;
        Ok(CachedCatalog {
            host_label,
            sync_cursor,
            updated_at_ms,
            sessions,
        })
    }

    /// Apply the desktop Sessions ordering and filtering to already cached
    /// mobile rows. Opening list options does not request data from any Host.
    pub fn project_catalog(&self, query: CatalogQuery) -> Result<Vec<MobileSessionLocatorV1>> {
        let mut sessions = if let Some(rows) = query.rows {
            rows
        } else {
            let mut sessions = Vec::new();
            for host in query.hosts {
                sessions.extend(self.catalog(&host)?.sessions);
            }
            sessions
        };
        sessions.retain(|row| !query.excluding.contains(&row.locator));
        let rows = sessions
            .iter()
            .map(|row| SessionListEntry {
                title: row.title.as_str().into(),
                identity: "".into(),
                summary: None,
                kind: row.kind.as_str().into(),
                host: row.locator.host_node_id.as_str().into(),
                project: row.project.as_ref().map(|project| project.key.to_string().into()),
                status: Some(row.status.as_str().into()),
                activity: row.updated_at_ms.and_then(|time| i64::try_from(time).ok()),
                completed: row.completed_at_ms,
                pane_order: None,
            })
            .collect();
        let order = project_session_list(&SessionListInput {
            rows,
            query: query.query,
            kind: query.kind,
            host: query.host,
            project: query.project,
            status: query.status,
            sort: query.sort,
        });
        Ok(order.into_iter().map(|index| sessions[index].locator.clone()).collect())
    }

    pub fn apply(
        &mut self,
        host: &str,
        label: &str,
        replace: bool,
        cursor: Option<&str>,
        changes: &[MobileCatalogChangeV1],
        first_page: bool,
    ) -> Result<CachedCatalog> {
        let now = now_ms();
        let transaction = self.cache.transaction()?;
        if replace {
            transaction.execute("DELETE FROM session_summary WHERE host=?1", [host])?;
        }
        for change in changes {
            match change {
                MobileCatalogChangeV1::Upsert { session, replaces } => {
                    ensure!(
                        session.locator.host_node_id == host,
                        "Mismatched cached Host"
                    );
                    if let Some(locator) = replaces {
                        ensure!(locator.host_node_id == host, "Mismatched replaced Host");
                        transaction.execute(
                            "DELETE FROM session_summary WHERE host=?1 AND locator=?2",
                            params![host, serde_json::to_string(locator)?],
                        )?;
                    }
                    transaction.execute(
                        "INSERT INTO session_summary VALUES (?1,?2,?3,?4)
                         ON CONFLICT(host,locator) DO UPDATE SET value=excluded.value, read_at=excluded.read_at",
                        params![host, serde_json::to_string(&session.locator)?, serde_json::to_string(session)?, now],
                    )?;
                }
                MobileCatalogChangeV1::Remove { locator } => {
                    ensure!(locator.host_node_id == host, "Mismatched removed Host");
                    transaction.execute(
                        "DELETE FROM session_summary WHERE host=?1 AND locator=?2",
                        params![host, serde_json::to_string(locator)?],
                    )?;
                }
            }
        }
        transaction.execute(
            "INSERT INTO sync_cursor VALUES (?1,?2,?3,?4)
             ON CONFLICT(host) DO UPDATE SET label=excluded.label,cursor=excluded.cursor,
             updated_at_ms=CASE WHEN excluded.updated_at_ms>0 THEN excluded.updated_at_ms ELSE sync_cursor.updated_at_ms END",
            params![host, label, cursor, if first_page { now } else { 0 }],
        )?;
        transaction.execute(
            "UPDATE sync_cursor SET cursor=NULL WHERE host IN (
                SELECT host FROM session_summary ORDER BY read_at DESC,rowid DESC LIMIT -1 OFFSET 1000
             )", [],
        )?;
        transaction.execute(
            "DELETE FROM session_summary WHERE rowid IN (
                SELECT rowid FROM session_summary ORDER BY read_at DESC,rowid DESC LIMIT -1 OFFSET 1000
             )", [],
        )?;
        transaction.commit()?;
        self.catalog(host)
    }

    fn inbox_state(&self, host: &str) -> Result<Value> {
        Ok(self.read_json("SELECT value FROM inbox_notice WHERE host=?1", [host])?.unwrap_or(Value::Null))
    }

    pub fn inbox_cursor(&self, host: &str) -> Result<Option<String>> {
        Ok(self.inbox_state(host)?["cursor"].as_str().map(str::to_owned))
    }

    pub fn inbox(&self, host: &str) -> Result<Value> {
        Self::inbox_items(host, self.inbox_state(host)?)
    }

    pub fn cached_inbox(&self, host: &str) -> Result<Value> {
        let row: Option<(String, i64)> = self.cache.query_row(
            "SELECT value,read_at FROM inbox_notice WHERE host=?1", [host],
            |row| Ok((row.get(0)?, row.get(1)?)),
        ).optional()?;
        let Some((value, time)) = row else {
            return Ok(serde_json::json!({"items": [], "updated_at_ms": 0}));
        };
        let items = Self::inbox_items(host, serde_json::from_str(&value)?)?;
        Ok(serde_json::json!({"items": items, "updated_at_ms": time}))
    }

    fn inbox_items(host: &str, stored: Value) -> Result<Value> {
        if let Some(items) = stored.as_array() {
            // Existing installations retain records with a verified original destination.
            return Ok(Value::Array(items.iter().filter(|item| item.get("locator")
                .and_then(|locator| serde_json::from_value::<MobileSessionLocatorV1>(locator.clone()).ok())
                .is_some_and(|locator| locator.host_node_id == host && locator.validate().is_ok()))
                .cloned().collect()));
        }
        Ok(stored.get("items").cloned().unwrap_or(Value::Array(Vec::new())))
    }

    pub fn apply_inbox(&self, host: &str, page: MobileInboxPageV1) -> Result<Value> {
        ensure!(page.items.len() <= 20 && page.removed.len() <= 20, "Invalid Station notifications");
        for item in &page.items {
            ensure!(item.locator.host_node_id == host && item.locator.validate().is_ok(),
                "Invalid Station notification destination");
        }
        let Some(cursor) = page.cursor else {
            return Ok(serde_json::json!({"items":page.items,"next":page.next}));
        };
        ensure!(cursor.len() == 64, "Invalid Station Inbox cursor");
        let mut rows = if page.replace {
            Vec::new()
        } else {
            ensure!(self.inbox_cursor(host)?.is_some(), "Missing Station Inbox baseline");
            serde_json::from_value::<Vec<MobileInboxItemV1>>(self.inbox(host)?)?
        };
        rows.retain(|row| !page.removed.contains(&row.id) && !page.items.iter().any(|item| item.id == row.id));
        rows.extend(page.items);
        rows.sort_by(|left, right|
            (right.created_at_ms, right.id.as_str()).cmp(&(left.created_at_ms, left.id.as_str())));
        let view = serde_json::json!({"items":rows,"next":page.next,"cursor":cursor});
        let data = serde_json::to_string(&view)?;
        ensure!(rows.len() <= 20 && data.len() <= 32 * 1024, "Station notifications exceed cache limit");
        self.cache.execute(
            "INSERT INTO inbox_notice VALUES (?1,?2,?3)
             ON CONFLICT(host) DO UPDATE SET value=excluded.value,read_at=excluded.read_at",
            params![host, data, now_ms()],
        )?;
        self.cache.execute(
            "DELETE FROM inbox_notice WHERE host IN (
                SELECT host FROM inbox_notice ORDER BY read_at DESC LIMIT -1 OFFSET 50
             )",
            [],
        )?;
        Ok(view)
    }

    pub fn screen(&self, locator: &MobileSessionLocatorV1) -> Result<Option<Value>> {
        self.read_json(
            "SELECT value FROM screen_snapshot WHERE host=?1 AND locator=?2 AND read_at>=?3",
            params![
                locator.host_node_id,
                serde_json::to_string(locator)?,
                now_ms() - 86_400_000
            ],
        )
    }

    pub fn store_screen(&self, locator: &MobileSessionLocatorV1, value: &Value) -> Result<()> {
        let data = serde_json::to_string(value)?;
        ensure!(data.len() <= 8192, "Station snapshot exceeds cache limit");
        self.cache.execute(
            "INSERT INTO screen_snapshot VALUES (?1,?2,?3,?4)
             ON CONFLICT(host,locator) DO UPDATE SET value=excluded.value,read_at=excluded.read_at",
            params![
                locator.host_node_id,
                serde_json::to_string(locator)?,
                data,
                now_ms()
            ],
        )?;
        self.cache.execute(
            "DELETE FROM screen_snapshot WHERE rowid IN (
                SELECT rowid FROM screen_snapshot ORDER BY read_at DESC,rowid DESC LIMIT -1 OFFSET 20
             )", [],
        )?;
        Ok(())
    }

    pub fn draft(&self, locator: &MobileSessionLocatorV1) -> Result<SavedDraft> {
        let value = self
            .durable
            .query_row(
                "SELECT value FROM input_snapshot WHERE locator=?1",
                [serde_json::to_string(locator)?],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        Ok(value
            .map(|data| serde_json::from_str(&data))
            .transpose()?
            .unwrap_or_default())
    }

    pub fn save_draft(
        &mut self,
        locator: &MobileSessionLocatorV1,
        draft: &SavedDraft,
    ) -> Result<()> {
        ensure!(
            draft.text.len() <= 16 * 1024,
            "Station draft exceeds 16 KiB"
        );
        let key = serde_json::to_string(locator)?;
        if draft.pending.is_none() && draft.text.is_empty() {
            self.durable
                .execute("DELETE FROM input_snapshot WHERE locator=?1", [key])?;
            return Ok(());
        }
        let transaction = self.durable.transaction()?;
        let known: bool = transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM input_snapshot WHERE locator=?1)",
            [&key],
            |row| row.get(0),
        )?;
        if !known {
            let count: u16 =
                transaction
                    .query_row("SELECT COUNT(*) FROM input_snapshot", [], |row| row.get(0))?;
            ensure!(count < 64, "Station draft storage is full");
        }
        transaction.execute(
            "INSERT INTO input_snapshot VALUES (?1,?2) ON CONFLICT(locator) DO UPDATE SET value=excluded.value",
            params![key,serde_json::to_string(draft)?],
        )?;
        transaction.commit()?;
        Ok(())
    }

    pub fn purge_host(&mut self, host: &str) -> Result<()> {
        self.terminal.purge(host)?;
        let transaction = self.cache.transaction()?;
        transaction.execute("DELETE FROM session_summary WHERE host=?1", [host])?;
        transaction.execute("DELETE FROM inbox_notice WHERE host=?1", [host])?;
        transaction.execute("DELETE FROM screen_snapshot WHERE host=?1", [host])?;
        transaction.execute("DELETE FROM conversation_page WHERE host=?1", [host])?;
        transaction.execute("DELETE FROM sync_cursor WHERE host=?1", [host])?;
        transaction.commit()?;
        Ok(())
    }

    pub fn conversation(&self, locator: &MobileSessionLocatorV1, before: Option<&Value>) -> Result<Option<Value>> {
        locator.validate()?;
        let cursor = conversation_cache_cursor(before)?;
        self.read_json(
            "SELECT value FROM conversation_page WHERE host=?1 AND locator=?2 AND cursor=?3 AND read_at>=?4",
            params![locator.host_node_id, serde_json::to_string(locator)?, cursor, now_ms().saturating_sub(7 * 24 * 60 * 60 * 1000)],
        )
    }

    pub fn store_conversation(&mut self, locator: &MobileSessionLocatorV1, before: Option<&Value>, value: &Value) -> Result<()> {
        locator.validate()?;
        let page: polar_station_session::ConversationPage = serde_json::from_value(value.clone())?;
        let data = serde_json::to_string(value)?;
        ensure!(page.revision.len() == 64 && data.len() <= 56 * 1024, "Invalid Station conversation page");
        let locator_json = serde_json::to_string(locator)?;
        let cursor = conversation_cache_cursor(before)?;
        let tx = self.cache.transaction()?;
        tx.execute("DELETE FROM conversation_page WHERE host=?1 AND locator=?2 AND revision<>?3",
            params![locator.host_node_id, locator_json, page.revision])?;
        tx.execute("INSERT OR REPLACE INTO conversation_page VALUES (?1,?2,?3,?4,?5,?6)",
            params![locator.host_node_id, locator_json, cursor, page.revision, data, now_ms()])?;
        tx.execute("DELETE FROM conversation_page WHERE rowid IN
            (SELECT rowid FROM conversation_page ORDER BY read_at DESC, rowid DESC LIMIT -1 OFFSET 32)", [])?;
        tx.commit()?;
        Ok(())
    }

    pub fn retain_conversation_revision(&self, locator: &MobileSessionLocatorV1, revision: Option<&str>) -> Result<()> {
        self.cache.execute(
            "DELETE FROM conversation_page WHERE host=?1 AND locator=?2 AND (?3 IS NULL OR revision<>?3)",
            params![locator.host_node_id, serde_json::to_string(locator)?, revision],
        )?;
        Ok(())
    }

    pub fn clear_conversations(&self, host: &str) -> Result<()> {
        self.cache.execute("DELETE FROM conversation_page WHERE host=?1", [host])?;
        Ok(())
    }

    fn read_json(&self, query: &str, bind: impl rusqlite::Params) -> Result<Option<Value>> {
        let row = self
            .cache
            .query_row(query, bind, |row| row.get::<_, String>(0))
            .optional()?;
        Ok(row.map(|data| serde_json::from_str(&data)).transpose()?)
    }
}

fn conversation_cache_cursor(before: Option<&Value>) -> Result<String> {
    let Some(before) = before else { return Ok(String::new()) };
    let cursor: polar_station_session::ConversationCursor = serde_json::from_value(before.clone())?;
    Ok(serde_json::to_string(&cursor)?)
}

fn address_list(db: &Connection, sql: &str, host: &str) -> Result<Vec<MobileAddressV1>> {
    let value: Option<String> = db.query_row(sql, [host], |row| row.get(0)).optional()?;
    match value {
        Some(value) => Ok(serde_json::from_str(&value)?),
        None => Ok(Vec::new()),
    }
}

fn write_addresses(db: &Connection, host: &str, addresses: &[MobileAddressV1]) -> Result<()> {
    ensure!(
        addresses.len() <= MOBILE_ADDRESS_LIMIT && addresses.iter().all(MobileAddressV1::validate),
        "Enter a valid address. Each Host supports up to eight manual addresses."
    );
    db.execute(
        "INSERT INTO host_addresses (host,value) VALUES (?1,?2)
         ON CONFLICT(host) DO UPDATE SET value=excluded.value",
        params![host, serde_json::to_string(addresses)?],
    )?;
    Ok(())
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}
