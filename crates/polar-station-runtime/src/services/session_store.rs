//! Current Session-only document, without layout import or schema conversion.
use polar_station_store_sqlite::{read_document, write_document, HostDatabase, HostDocument};
use polar_station_workspace::SessionRuntimeState;
use rusqlite::TransactionBehavior;

#[derive(Debug, Clone)]
pub struct SessionStore {
    database: HostDatabase,
}

pub(super) struct SessionOperationProgress {
    pub target: Option<String>,
    pub endpoint: Option<String>,
    pub thread: Option<String>,
    pub stage: String,
}
impl SessionStore {
    pub fn from_database(database: HostDatabase) -> Self {
        Self { database }
    }
    pub(super) fn settings_repository(&self) -> polar_station_settings::SettingsRepository {
        polar_station_settings::SettingsRepository::from_database(self.database.clone())
    }
    
    pub fn load_runtime_or_initialize(&self) -> anyhow::Result<SessionRuntimeState> {
        self.database
            .runtime()?
            .write_blocking(|connection| {
                let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let state: SessionRuntimeState = if let Some(bytes) =
                    read_document(&tx, HostDocument::SessionRuntime)?
                {
                    serde_json::from_slice(&bytes)
                        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?
                } else {
                    let state = SessionRuntimeState::new();
                    write_document(
                        &tx,
                        HostDocument::SessionRuntime,
                        &serde_json::to_vec(&state).expect("Session state serializes"),
                    )?;
                    state
                };
                state
                    .validate()
                    .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
                tx.commit()?;
                Ok(state)
            })
            .map_err(Into::into)
    }
    pub(super) fn admit_operation(
        &self,
        key: String,
        fingerprint: String,
    ) -> anyhow::Result<super::session_lifecycle::OperationAdmission> {
        use super::session_lifecycle::OperationAdmission;
        Ok(self.database.runtime()?.write_blocking(move |db| {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let inserted = tx.execute("INSERT INTO station_session_operation(operation_key,fingerprint,stage,updated_ms) VALUES(?1,?2,'admitted',unixepoch('subsec')*1000) ON CONFLICT(operation_key) DO NOTHING", (&key,&fingerprint))?;
            let result = if inserted == 1 { OperationAdmission::Started } else {
                let (old, response): (String,Option<String>) = tx.query_row("SELECT fingerprint,response FROM station_session_operation WHERE operation_key=?1",[key],|r| Ok((r.get(0)?,r.get(1)?)))?;
                if old != fingerprint { OperationAdmission::Conflict } else { response.map_or(OperationAdmission::Unknown,OperationAdmission::Completed) }
            };
            tx.commit()?;
            Ok(result)
        })?)
    }
    pub(super) fn interrupt_previous_operations(&self) -> anyhow::Result<()> {
        self.database.runtime()?.write_blocking(|db| {
            db.execute("UPDATE station_session_operation SET status='interrupted' WHERE status='running' AND response IS NULL",[])?;
            Ok(())
        })?;
        Ok(())
    }
    pub(super) fn operation_step(
        &self,
        key: String,
        stage: String,
        target: Option<String>,
        endpoint: Option<String>,
        thread: Option<String>,
        terminal: Option<String>,
    ) -> anyhow::Result<()> {
        self.database.runtime()?.write_blocking(move |db| {
            db.execute("UPDATE station_session_operation SET stage=?2, updated_ms=unixepoch('subsec')*1000,target_id=coalesce(?3,target_id),endpoint_id=coalesce(?4,endpoint_id),thread_id=coalesce(?5,thread_id),terminal_id=coalesce(?6,terminal_id) WHERE operation_key=?1 AND response IS NULL",rusqlite::params![key,stage,target,endpoint,thread,terminal])?;
            Ok(())
        })?;
        Ok(())
    }
    /// Called only by the live owner of this receipt after verifying its fingerprint.
    pub(super) fn resume_operation(&self, key: String) -> anyhow::Result<()> {
        Ok(self.database.runtime()?.write_blocking(move |db| {
            db.execute("UPDATE station_session_operation SET response=NULL,status='running' WHERE operation_key=?1",[key])?;
            Ok(())
        })?)
    }
    pub(super) fn operation_progress(&self, key: &str) -> anyhow::Result<SessionOperationProgress> {
        let key = key.to_owned();
        Ok(self.database.runtime()?.read_blocking(move |db| db.query_row(
            "SELECT target_id,endpoint_id,thread_id,stage FROM station_session_operation WHERE operation_key=?1",[key],
            |row|Ok(SessionOperationProgress {target:row.get(0)?,endpoint:row.get(1)?,thread:row.get(2)?,stage:row.get(3)?})
        ))?)
    }
    pub(super) fn finish_operation(&self, key: String, response: String) -> anyhow::Result<()> {
        self.database.runtime()?.write_blocking(move |db| {
            let count=db.execute("UPDATE station_session_operation SET response=?2,status=CASE WHEN json_valid(?2) AND json_extract(CASE WHEN json_valid(?2) THEN ?2 ELSE '{}' END,'$.result.type')='error' THEN 'failed' ELSE 'completed' END,updated_ms=unixepoch('subsec')*1000 WHERE operation_key=?1 AND response IS NULL",(&key,response))?;
            if count != 1 { return Err(rusqlite::Error::QueryReturnedNoRows); }
            Ok(())
        })?;
        Ok(())
    }
    pub fn save_runtime(&self, state: &SessionRuntimeState) -> anyhow::Result<()> {
        state.validate()?;
        let bytes = serde_json::to_vec(state)?;
        self.database.runtime()?.write_blocking(move |connection| {
            let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            write_document(&tx, HostDocument::SessionRuntime, &bytes)?;
            tx.commit()?;
            Ok(())
        })?;
        Ok(())
    }
}


