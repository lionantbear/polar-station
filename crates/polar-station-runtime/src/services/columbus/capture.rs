//! A PSH-wide FIFO. Admission and fences share a short lock, never the archive lock.
use super::{with_archive, SessionDocument, SharedArchive};
use anyhow::{Context, Result};
use polar_ideacave_ledger::Snapshot;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{mpsc, Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::{oneshot, watch};

pub(super) const MAX_ITEMS: usize = 1024;
const MAX_BYTES: usize = 4 << 20;
const BATCH: usize = 64;
const WAIT: Duration = Duration::from_millis(15);
// Sparse input is synchronized on demand. Sustained capture publishes in bulk.
const INDEX_ITEMS: usize = 256;

type Reply = oneshot::Sender<Result<Snapshot>>;
enum Command {
    Input(Box<[u8]>),
    Snapshot(Reply),
    Close(Reply),
}

#[derive(Default, Debug, Clone, Copy)]
pub struct CaptureStats {
    pub accepted: u64,
    pub written: u64,
    pub searchable: u64,
    pub dropped: u64,
    pub failed: u64,
}
#[derive(Default)]
struct State {
    stats: CaptureStats,
    items: usize,
    bytes: usize,
    closed: bool,
}
#[derive(Clone)]
pub(super) struct Writer {
    tx: mpsc::Sender<Command>,
    state: Arc<Mutex<State>>,
}
impl Writer {
    pub fn new(directory: &Path, archive: &SharedArchive, changed: &watch::Sender<u64>) -> Self {
        let (tx, rx) = mpsc::channel();
        let state = Arc::<Mutex<State>>::default();
        let worker = Worker {
            directory: directory.to_owned(),
            archive: archive.clone(),
            state: state.clone(),
            changed: changed.clone(),
        };
        std::thread::Builder::new()
            .name("columbus-capture".into())
            .spawn(move || worker.run(rx))
            .expect("start Columbus writer");
        Self { tx, state }
    }
    pub fn stats(&self) -> CaptureStats {
        self.state.lock().expect("capture admission").stats
    }

    pub fn offer(&self, doc: SessionDocument) -> Result<()> {
        // Charge the exact retained heap payload. Per-envelope overhead is bounded by MAX_ITEMS.
        let data = serde_json::to_vec(&doc)?.into_boxed_slice();
        let mut state = self.state.lock().expect("capture admission");
        if state.closed || state.items >= MAX_ITEMS || data.len() > MAX_BYTES - state.bytes {
            state.stats.dropped += 1;
            return Ok(());
        }
        let bytes = data.len();
        self.tx
            .send(Command::Input(data))
            .map_err(|_| anyhow::anyhow!("Columbus writer stopped"))?;
        state.items += 1;
        state.bytes += bytes;
        state.stats.accepted += 1;
        Ok(())
    }

    pub fn snapshot(&self) -> Result<oneshot::Receiver<Result<Snapshot>>> {
        self.fence(false)
    }
    pub fn close(&self) -> Result<oneshot::Receiver<Result<Snapshot>>> {
        self.fence(true)
    }
    fn fence(&self, close: bool) -> Result<oneshot::Receiver<Result<Snapshot>>> {
        let mut state = self.state.lock().expect("capture admission");
        anyhow::ensure!(!state.closed, "Columbus capture closed");
        let (tx, rx) = oneshot::channel();
        state.closed = close;
        self.tx
            .send(if close {
                Command::Close(tx)
            } else {
                Command::Snapshot(tx)
            })
            .map_err(|_| anyhow::anyhow!("Columbus writer stopped"))?;
        Ok(rx)
    }
}

struct Worker {
    directory: PathBuf,
    archive: SharedArchive,
    state: Arc<Mutex<State>>,
    changed: watch::Sender<u64>,
}
impl Worker {
    fn checkpoint(&self) -> Result<Snapshot> {
        let snapshot = with_archive(&self.directory, &self.archive, |_, archive| {
            archive.snapshot()
        })?;
        let mut state = self.state.lock().expect("capture admission");
        state.stats.searchable = state.stats.written;
        Ok(snapshot)
    }
    fn write(&self, batch: &[Box<[u8]>]) {
        let mut groups = BTreeMap::new();
        for bytes in batch {
            let doc: SessionDocument =
                serde_json::from_slice(bytes).expect("serialized Columbus input");
            groups
                .entry(doc.source.uuid())
                .or_insert_with(Vec::new)
                .push(doc);
        }
        let mut written = 0;
        let mut changed = false;
        let mut last_error = None;
        for docs in groups.into_values() {
            let append = |docs: &[SessionDocument]| {
                with_archive(&self.directory, &self.archive, |_, a| a.capture(docs))
            };
            match append(&docs) {
                Ok(updated) => {
                    written += docs.len();
                    changed |= updated;
                }
                Err(e) if docs.len() == 1 => last_error = Some(e),
                // Isolate conflicting provenance. Reopening after ambiguous I/O replays
                // the stable keys before changing any already accepted evidence.
                Err(_) => {
                    for doc in &docs {
                        match append(std::slice::from_ref(doc)) {
                            Ok(updated) => {
                                written += 1;
                                changed |= updated;
                            }
                            Err(e) => last_error = Some(e),
                        }
                    }
                }
            }
        }
        let mut state = self.state.lock().expect("capture admission");
        state.items -= batch.len();
        state.bytes -= batch.iter().map(|b| b.len()).sum::<usize>();
        state.stats.written += written as u64;
        state.stats.failed += (batch.len() - written) as u64;
        drop(state);
        if let Some(error) = last_error {
            tracing::warn!(%error, written, attempted=batch.len(), "Columbus batch incomplete");
        }
        if changed {
            self.changed.send_modify(|v| *v = v.wrapping_add(1));
        }
    }
    fn run(self, rx: mpsc::Receiver<Command>) {
        let mut pending = None;
        let mut since_checkpoint = 0;
        loop {
            let next = pending.take().or_else(|| rx.recv().ok());
            match next {
                Some(Command::Input(first)) => {
                    let until = Instant::now() + WAIT;
                    let mut batch = vec![first];
                    while batch.len() < BATCH && Instant::now() < until {
                        match rx.recv_timeout(until.saturating_duration_since(Instant::now())) {
                            Ok(Command::Input(input)) => batch.push(input),
                            Ok(cmd) => {
                                pending = Some(cmd);
                                break;
                            }
                            Err(_) => break,
                        }
                    }
                    self.write(&batch);
                    since_checkpoint += batch.len();
                    if since_checkpoint >= INDEX_ITEMS {
                        if let Err(error) = self.checkpoint() {
                            tracing::warn!(%error, "Columbus checkpoint deferred");
                        }
                        since_checkpoint = 0;
                    }
                }
                Some(Command::Snapshot(reply)) => {
                    let result = self.checkpoint();
                    if result.is_ok() {
                        since_checkpoint = 0;
                    }
                    let _ = reply.send(result);
                }
                Some(Command::Close(reply)) => {
                    let result = self.checkpoint().context("drain Columbus capture");
                    // A successful shutdown acknowledgment also releases the index writer lock.
                    if let Ok(mut archive) = self.archive.lock() { archive.take(); }
                    let _ = reply.send(result);
                    break;
                }
                None => {
                    if since_checkpoint > 0 {
                        let _ = self.checkpoint();
                    }
                    break;
                }
            }
        }
    }
}
