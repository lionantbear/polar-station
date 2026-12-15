//! PSH-owned compact records. Only committed user input is persisted.
use anyhow::{Context, Result};
use polar_station_session::discovery::{SessionDocument, SessionHit};

use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
mod classifier;
mod capture;
mod history;
pub use history::export_inputs;
pub use capture::CaptureStats;
mod review;
mod storage;
mod explorer;
mod saved_trees;
mod active_classifications;
use polar_local_access_runtime::readonly_page::PublishedPage;

type ResultPages = std::collections::VecDeque<(uuid::Uuid, Arc<PublishedPage>)>;

type ProjectionSnapshots = std::collections::VecDeque<(String, Arc<str>)>;

pub(super) fn is_assistant_workdir(cwd: &str) -> bool {
    Path::new(cwd).ends_with("columbus/assistant-work")
}

#[derive(Clone)]
pub struct ColumbusStore {
    directory: PathBuf,
    capture: capture::Writer,
    changed: tokio::sync::watch::Sender<u64>,
    snapshots: Arc<Mutex<ProjectionSnapshots>>,
    pages: Arc<Mutex<ResultPages>>,
    reviews: Arc<Mutex<review::Searches>>,
    classifications: Arc<Mutex<Option<polar_ideacave_runtime::compact_documents::CompactDocuments>>>,
    active_classifications: Arc<Mutex<Option<polar_ideacave_runtime::active_itree::ActiveTreeStore>>>,
    history_slots: Arc<tokio::sync::Semaphore>,
    history_jobs: Arc<Mutex<std::collections::BTreeSet<(String, u64)>>>,
    archive: Arc<Mutex<Option<storage::Archive>>>,
}

type SharedArchive = Arc<Mutex<Option<storage::Archive>>>;
fn with_archive<T>(
    directory: &Path,
    archive: &SharedArchive,
    operation: impl FnOnce(&Path, &mut storage::Archive) -> Result<T>,
) -> Result<T> {
    let mut guard = archive
        .lock()
        .map_err(|_| anyhow::anyhow!("Columbus index unavailable"))?;
    if guard.is_none() {
        *guard = Some(storage::Archive::open(directory)?);
    }
    let archive = guard.as_mut().expect("archive initialized");
    let result = operation(directory, archive);
    if archive.needs_reopen() {
        guard.take();
    }
    result
}

impl ColumbusStore {
    pub(super) async fn matches_assistant_binding(&self, endpoint: &str, thread: &str) -> bool {
        classifier::matches_assistant_binding(self, endpoint, thread).await
    }

    pub(super) fn new(database: &Path) -> Self {
        let directory = database.with_file_name("columbus").join("sessions");
        let archive = Default::default();
        let changed = tokio::sync::watch::channel(0).0;
        let capture = capture::Writer::new(&directory, &archive, &changed);
        Self {
            directory,
            archive,
            changed,
            capture,
            classifications: Default::default(),
            active_classifications:Default::default(),
            snapshots: Default::default(),
            pages:Default::default(),
            reviews: Default::default(),
            history_slots: Arc::new(tokio::sync::Semaphore::new(2)),
            history_jobs: Default::default(),
        }
    }

    async fn access<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&Path, &mut storage::Archive) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            with_archive(&store.directory, &store.archive, operation)
        })
        .await?
    }

    

    

    // A reconnect can finish paging after a newer connection has already
    // advanced the cursor. Its observations are valid, its captured head is stale.
    async fn merge_inputs(
        &self,
        mut incoming: SessionDocument,
        history_start: Option<Option<String>>,
    ) -> Result<()> {
        if incoming.path.as_deref().is_some_and(is_assistant_workdir) {
            return Ok(());
        }
        incoming.normalize_inputs();
        let updated = self
            .access(move |_, archive| archive.merge(incoming, history_start))
            .await?;
        if updated {
            self.changed
                .send_modify(|version| *version = version.wrapping_add(1));
        }
        Ok(())
    }

    pub(super) fn backfill(
        &self,
        client: Arc<super::codex_endpoint::CodexEndpoint>,
        generation: u64,
        document: SessionDocument,
    ) {
        let job = (document.source.key(), generation);
        if !self
            .history_jobs
            .lock()
            .expect("history scheduler")
            .insert(job.clone())
        {
            return;
        }
        let store = self.clone();
        tokio::spawn(async move {
            if let Ok(_permit) = store.history_slots.acquire().await {
                if let Err(error) = store.read_history(&client, document).await {
                    tracing::debug!(%error, "Columbus history reconciliation deferred");
                }
            }
            store
                .history_jobs
                .lock()
                .expect("history scheduler")
                .remove(&job);
        });
    }

    pub async fn search(
        &self,
        query: String,
        offset: usize,
        limit: usize,
    ) -> Result<(usize, Vec<SessionHit>)> {
        anyhow::ensure!(
            query.len() <= 4096 && (1..=100).contains(&limit),
            "invalid Columbus search range"
        );
        self.ranked_page(
            polar_station_session::discovery::SessionQuery::new(&query),
            offset,
            limit,
        )
        .await
    }

    pub async fn natural_candidates(&self, question: &str) -> Result<(usize, Vec<SessionHit>)> {
        let query = polar_station_session::discovery::SessionQuery::natural(question);
        self.ranked_page(query, 0, 100).await
    }

    async fn ranked_page(
        &self,
        query: polar_station_session::discovery::SessionQuery,
        offset: usize,
        limit: usize,
    ) -> Result<(usize, Vec<SessionHit>)> {
        let snapshot = self.capture.snapshot()?.await??;
        tokio::task::spawn_blocking(move || {
            storage::Archive::search_at(&snapshot, query, offset, limit, true)
        })
        .await?
    }

    pub fn capture_stats(&self) -> CaptureStats {
        self.capture.stats()
    }

    pub async fn drain_capture(&self) -> Result<()> {
        let reply = self.capture.close()?;
        let result = tokio::time::timeout(std::time::Duration::from_secs(2), reply).await;
        let stats = self.capture.stats();
        tracing::info!(
            accepted = stats.accepted,
            written = stats.written,
            searchable = stats.searchable,
            dropped = stats.dropped,
            failed = stats.failed,
            "Columbus capture drain"
        );
        result???;
        Ok(())
    }



}

fn save_json(path: &Path, value: &impl serde::Serialize) -> Result<()> {
    let directory = path.parent().context("missing Columbus directory")?;
    fs::create_dir_all(directory)?;
    let mut tmp = tempfile::NamedTempFile::new_in(directory)?;
    let mut out = BufWriter::new(tmp.as_file_mut());
    serde_json::to_writer(&mut out, value)?;
    out.flush()?;
    drop(out);
    tmp.as_file().sync_all()?;
    tmp.persist(path)?;
    File::open(directory)?.sync_all()?;
    Ok(())
}
impl super::codex_control::CodexControlService {
    /// A standalone PSH owns collection. Notification-only users of the Codex client do not open a search archive.
    pub async fn attach_columbus(self: &Arc<Self>) {
        if self
            .columbus
            .set(ColumbusStore::new(self.settings.path()))
            .is_err()
        {
            return;
        }
        let store = self.columbus.get().expect("just attached");
        if let Err(error)=store.access(|_,_|Ok(())).await {
            tracing::warn!(%error,"Columbus Ledger initialization will retry on access");
        }
        let mut changes = store.changed.subscribe();
        let publisher = self.publisher.clone();
        tokio::spawn(async move {
            while changes.changed().await.is_ok() {
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                changes.borrow_and_update();
                publisher.publish(polar_station_protocol::ApplicationStateApiV1::ColumbusV1);
            }
        });
        let bindings: Vec<_> = self
            .states
            .read()
            .await
            .values()
            .map(|s| s.binding.clone())
            .collect();
        for binding in bindings {
            let endpoint = self
                .endpoints
                .lock()
                .await
                .get(&binding.endpoint_id)
                .map(|e| (e.client.clone(), e.generation));
            if let Some((client, generation)) = endpoint {
                if let Some(doc) = self
                    .columbus_document(&binding.endpoint_id, &binding.thread_id)
                    .await
                {
                    store.backfill(client, generation, doc);
                }
            }
        }
    }

    /// A released PSH binding may have no live Pane or loaded app-server thread.
    pub(super) fn backfill_closed_columbus(
        &self,
        endpoint: &str,
        host: &str,
        client: Arc<super::codex_endpoint::CodexEndpoint>,
        loaded: &std::collections::BTreeSet<String>,
    ) {
        let Some(store) = self.columbus.get().cloned() else {
            return;
        };
        let ledger = self.ledger.clone();
        let owner = self.owner.clone();
        let endpoint = endpoint.to_owned();
        let host = host.to_owned();
        let loaded = loaded.clone();
        tokio::spawn(async move {
            let Ok(Ok(rows)) = tokio::task::spawn_blocking(move || ledger.bindings()).await else {
                return;
            };
            for row in rows.into_iter().filter(|r| {
                r.owner_host_id == owner
                    && r.endpoint_id == endpoint
                    && !loaded.contains(&r.thread_id)
            }) {
                if !client.connected() {
                    break;
                }
                let Ok(_permit) = store.history_slots.acquire().await else {
                    break;
                };
                let Ok(response) = client
                    .request(
                        "thread/read",
                        serde_json::json!({"threadId":row.thread_id,"includeTurns":false}),
                    )
                    .await
                else {
                    continue;
                };
                let thread = &response["thread"];
                if thread["id"].as_str() != Some(&row.thread_id)
                    || thread["cwd"].as_str().is_some_and(is_assistant_workdir)
                {
                    continue;
                }
                let source = polar_station_session::discovery::SessionSource {
                    owner: owner.clone(),
                    endpoint: endpoint.clone(),
                    thread: row.thread_id,
                };
                let mut doc = SessionDocument::new(
                    source,
                    super::codex_session::history_thread(thread).display_name,
                    host.clone(),
                );
                doc.path = thread["cwd"].as_str().map(str::to_owned);
                doc.project = thread["projectId"].as_str().map(str::to_owned);
                doc.repo = thread["gitInfo"]["originUrl"].as_str().map(str::to_owned);
                if let Err(error) = store.read_history(&client, doc).await {
                    tracing::debug!(%error,"Columbus closed thread reconciliation deferred");
                }
            }
        });
    }

    pub(super) async fn columbus_document(
        &self,
        endpoint: &str,
        thread: &str,
    ) -> Option<SessionDocument> {
        self.columbus.get()?;
        let (name, metadata, session) = self
            .states
            .read()
            .await
            .values()
            .find(|s| s.binding.endpoint_id == endpoint && s.binding.thread_id == thread)
            .map(|s| {
                (
                    s.thread_name.clone(),
                    s.metadata.clone(),
                    s.binding.session.clone(),
                )
            })?;
        if metadata.cwd.as_deref().is_some_and(is_assistant_workdir) {
            return None;
        }
        let host = self
            .config
            .read()
            .await
            .endpoints
            .iter()
            .find(|e| e.id == endpoint)?
            .execution_target_id
            .clone();
        let source = polar_station_session::discovery::SessionSource {
            owner: self.owner.clone(),
            endpoint: endpoint.to_owned(),
            thread: thread.to_owned(),
        };
        let mut doc = SessionDocument::new(source, name.unwrap_or_else(|| thread.to_owned()), host);
        doc.path = metadata.cwd;
        doc.repo = metadata.repo_url;
        doc.project = metadata.project_id;
        if let (Some(lifecycle), Some(key)) = (self.lifecycle.get(), session) {
            if let Some(record) = lifecycle
                .record_for(key.execution_target.as_str(), &key.tmux_session_id)
                .await
            {
                doc.repo = doc
                    .repo
                    .or_else(|| record.launch.startup_git.map(|git| git.worktree));
                doc.path = doc.path.or(record.launch.working_directory);
            }
        }
        Some(doc)
    }
}

impl super::codex_control::CodexControlService {
    pub async fn preview_columbus(
        &self, source: polar_station_session::discovery::SessionSource,
        input_id: Option<String>, before: Option<polar_station_session::ConversationCursor>,
    ) -> Result<polar_station_protocol::columbus::ColumbusResult> {
        anyhow::ensure!(source.owner == self.owner, "Original host unavailable");
        let key = source.key();
        let mut content = String::new();
        if let Some(id) = input_id.filter(|_| before.is_none()) {
            let matched = self.columbus.get().context("Columbus unavailable")?.access({
                let stream = source.uuid();
                move |_, docs| Ok(docs.get::<polar_station_session::discovery::CollectedInput>(stream, &format!("input/{id}"))?.map(|i| i.text.chars().take(4096).collect::<String>()))
            }).await?;
            if let Some(text) = matched {
                content = format!("Matched user input\n{text}\n\n");
            }
        }
        let page = self.read_conversation_page(&source.endpoint, &source.thread, key, before).await.map_err(anyhow::Error::msg)?;
        for part in page.parts.iter().rev() {
            use std::fmt::Write;
            let role = match part.role {
                polar_station_session::ConversationRole::User => "User",
                polar_station_session::ConversationRole::Assistant => "Assistant",
            };
            writeln!(content, "{role}\n{}\n", part.text)?;
        }
        Ok(polar_station_protocol::columbus::ColumbusResult::Preview { content, before: page.next })
    }

    pub async fn open_columbus(&self, sources: Vec<polar_station_session::discovery::SessionSource>)
        -> Result<polar_station_protocol::columbus::ColumbusResult> {
        use polar_station_protocol::columbus::{ColumbusResult, OpenedSession};
        use futures_util::{stream, StreamExt};
        let sessions = stream::iter(sources).map(|source| async move {
            let target = self.config.read().await.endpoints.iter().find(|e|
                e.id == source.endpoint && e.owner_host_id == source.owner
            ).map(|e| e.execution_target_id.clone());
            let result = match target {
                Some(target) => self.create_terminal(target, Some(source.endpoint.clone()), None, None, None,
                    super::codex_session::CodexTerminalStart { thread_id: Some(source.thread.clone()), ..Default::default() })
                    .await.map(|fact| polar_station_protocol::SessionIdentityV1 {
                        execution_target_id: fact.identity.execution_target_id.as_str().to_owned(),
                        tmux_session_id: fact.identity.tmux_session_id.as_str().to_owned(),
                    }).map_err(|e| e.message),
                None => Err("Original endpoint unavailable".into()),
            };
            match result {
                Ok(id) => OpenedSession { source, terminal: Some(id), error: None },
                Err(message) => OpenedSession { source, terminal: None, error: Some(message) },
            }
        }).buffered(4).collect().await;
        Ok(ColumbusResult::Opened { sessions })
    }
}






