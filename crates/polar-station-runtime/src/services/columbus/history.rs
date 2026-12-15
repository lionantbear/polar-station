//! Source-side projection for background indexing. Interactive reads keep their own RPC.
use super::ColumbusStore;
use crate::services::{
    codex_conversation, codex_endpoint::CodexEndpoint, ssh_socket_forward::SshSocketForward,
};
use anyhow::{ensure, Context, Result};
use polar_station_session::discovery::SessionDocument;
use serde::{Deserialize, Serialize};

use std::{collections::BTreeSet, time::Duration};

use polar_station_codex_inputs::{Batch, Request, Scan, LIMIT};

async fn scan(
    client: &CodexEndpoint,
    thread: &str,
    boundary: Option<&str>,
    cursor: Option<&str>,
) -> Result<Batch> {
    ensure!(
        client.ssh_forward().is_none(),
        "raw history requires a local endpoint"
    );
    let mut scan = Scan::new(boundary, cursor);
    loop {
        let page = match codex_conversation::list_items(client, thread, scan.cursor()).await {
            Ok(page) => page,
            Err("codex_rejected") => return scan.rejected(),
            Err(code) => anyhow::bail!(code),
        };
        if !scan.push(&page)? {
            return Ok(scan.finish());
        }
    }
}

/// Private stdin/stdout command. No Host startup, local database or thread subscription.
pub async fn export_inputs(input: &[u8]) -> Result<Vec<u8>> {
    let req: Request = serde_json::from_slice(input)?;
    ensure!(
        req.socket.is_absolute() && !req.thread.is_empty(),
        "invalid source"
    );
    let (events, _rx) = tokio::sync::mpsc::channel(8);
    let batch = tokio::time::timeout(Duration::from_secs(12), async {
        let client = CodexEndpoint::connect(
            "columbus".into(),
            0,
            req.socket.to_str().context("invalid socket")?,
            events,
            None,
        )
        .await
        .map_err(|_| anyhow::anyhow!("source unavailable"))?;
        scan(
            &client,
            &req.thread,
            req.boundary.as_deref(),
            req.cursor.as_deref(),
        )
        .await
    })
    .await??;
    let out = serde_json::to_vec(&batch)?;
    ensure!(out.len() <= LIMIT, "history batch too large");
    Ok(out)
}

async fn remote(
    client: &CodexEndpoint,
    forward: &SshSocketForward,
    thread: &str,
    progress: &Progress,
) -> Result<Batch> {
    let request = Request {
        socket: forward
            .remote_unix_socket()
            .context("missing history source")?
            .to_owned(),
        thread: thread.to_owned(),
        boundary: progress.boundary.clone(),
        cursor: progress.cursor.clone(),
    };
    let reply = forward
        .exec_with_input(
            crate::services::target_tools::input_filter::ensure_ready(
                &client.input_filter,
                forward,
            )
            .await?,
            &serde_json::to_vec(&request)?,
            Duration::from_secs(16),
            LIMIT,
        )
        .await?;
    ensure!(
        reply.exit == polar_ssh::SshCommandExit::Code(0),
        "remote Columbus input filter failed: {:?}",
        reply.exit
    );
    let batch: Batch = serde_json::from_slice(&reply.stdout)?;
    tracing::debug!(
        bytes = reply.stdout.len(),
        inputs = batch.inputs.len(),
        "Columbus SSH history batch"
    );
    Ok(batch)
}

// Completed scans keep the original plain key format. A partial scan must
// remember both ends of the interval as well as its next provider cursor.
#[derive(Default, Serialize, Deserialize)]
struct Progress {
    boundary: Option<String>,
    head: Option<String>,
    cursor: Option<String>,
}
impl Progress {
    fn load(saved: Option<&str>) -> Result<Self> {
        match saved.and_then(|s| s.strip_prefix("scan:")) {
            Some(json) => Ok(serde_json::from_str(json)?),
            None => Ok(Self {
                boundary: saved.map(str::to_owned),
                ..Self::default()
            }),
        }
    }
    fn advance(&mut self, batch: &Batch) -> Result<Option<String>> {
        if self.head.is_none() {
            self.head.clone_from(&batch.head);
        }
        self.cursor.clone_from(&batch.next);
        if self.cursor.is_some() {
            return Ok(Some(format!("scan:{}", serde_json::to_string(self)?)));
        }
        Ok(self.head.clone().or_else(|| self.boundary.clone()))
    }
}

impl ColumbusStore {
    pub(super) async fn read_history(
        &self,
        client: &CodexEndpoint,
        doc: SessionDocument,
    ) -> Result<()> {
        let key = doc.source.uuid();
        let mut saved = self
            .access(move |_, docs| Ok(docs.metadata(key)?.and_then(|d| d.history_anchor)))
            .await?;
        let mut progress = Progress::load(saved.as_deref())?;
        let mut catch_up = progress.cursor.is_some();
        let mut visited = BTreeSet::new();
        loop {
            ensure!(client.connected(), "endpoint disconnected");
            let batch = match client.ssh_forward() {
                Some(forward) => remote(client, forward, &doc.source.thread, &progress).await?,
                None => {
                    scan(
                        client,
                        &doc.source.thread,
                        progress.boundary.as_deref(),
                        progress.cursor.as_deref(),
                    )
                    .await?
                }
            };
            ensure!(client.connected(), "endpoint disconnected");
            if batch.cursor_rejected {
                // An opaque cursor may become invalid after an upstream restart.
                // Discard only the incomplete interval, never its committed boundary.
                ensure!(
                    catch_up && progress.cursor.is_some(),
                    "rejected history cursor"
                );
                progress.cursor = None;
                progress.head = None;
                catch_up = false;
                visited.clear();
                continue;
            }
            if let Some(next) = &batch.next {
                ensure!(
                    Some(next) != progress.cursor.as_ref() && visited.insert(next.clone()),
                    "repeated history cursor"
                );
            }
            let after = progress.advance(&batch)?;
            let mut page = doc.clone();
            page.history_anchor.clone_from(&after);
            page.inputs = batch.inputs;
            self.merge_inputs(page, Some(saved)).await?;
            saved = after;
            if progress.cursor.is_none() {
                if !catch_up {
                    return Ok(());
                }
                // Resume the interrupted interval first, then pick up anything
                // appended while disconnected without replaying that interval.
                catch_up = false;
                visited.clear();
                progress = Progress::load(saved.as_deref())?;
            }
        }
    }
}

