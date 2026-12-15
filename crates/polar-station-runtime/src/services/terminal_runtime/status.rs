//! The private attach receipt can arrive after the first redraw. Status work
//! must never hold up PTY output, control claims or recovery.
use super::{BackendPty, TerminalConsumerState, TerminalServices};
use crate::services::settings_service::SettingsSessionAccess;
use anyhow::{Context, Result};
use std::{sync::Arc, time::Duration};
use tokio::time::timeout;

impl TerminalServices {
    pub(super) fn start_status_bar(&self, backend: &BackendPty, consumer: &TerminalConsumerState) {
        let (Some(pane), Some(binding)) =
            (consumer.binding().cloned(), backend.tmux_binding.clone())
        else {
            return;
        };
        let mut receipt = backend.client_identity.clone();
        let client = backend.tmux_client.clone();
        let lifecycle = self.session_lifecycle.clone();
        let terminals = self.terminal_consumers.clone();
        let targets = self.targets.clone();
        let ssh = self.ssh_connections.clone();
        let workspace = self.workspace_name.clone();
        let id = consumer.status().consumer_id.clone();
        let generation = consumer.status().consumer_generation;
        tokio::spawn(async move {
            let resolve = async {
                let identity = receipt
                    .wait_for(Option::is_some)
                    .await
                    .context("terminal closed before status setup")?
                    .clone()
                    .unwrap();
                let view = Arc::new(client.status_client(&binding, &identity).await?);
                anyhow::ensure!(
                    terminals
                        .register_status_client(&id, generation, &pane, &view)
                        .await,
                    "terminal binding changed during status setup"
                );
                Ok::<_, anyhow::Error>(view)
            };
            let result: Result<_> = timeout(Duration::from_secs(5), resolve)
                .await
                .context("timed out resolving tmux status client")
                .and_then(|r| r);
            let view = match result {
                Ok(view) => view,
                Err(error) => {
                    tracing::warn!(%error, consumer_id=%id, "Could not identify tmux status client");
                    return;
                }
            };
            let result = {
                #[cfg(feature = "codex-control")]
                let codex = lifecycle.codex.get().and_then(std::sync::Weak::upgrade);
                let access = SettingsSessionAccess {
                    lifecycle: &lifecycle,
                    terminals: &terminals,
                    targets: &targets,
                    ssh: &ssh,
                    #[cfg(feature = "codex-control")]
                    codex: codex.as_deref(),
                };
                timeout(
                    Duration::from_secs(8),
                    lifecycle.attach_status_bar(
                        access,
                        &pane,
                        &client,
                        &view,
                        workspace.as_deref(),
                    ),
                )
                .await
                .context("timed out applying tmux status")
                .and_then(|r| r)
            };
            if let Err(error) = result {
                tracing::warn!(%error, consumer_id=%id, "Could not apply tmux client status");
            }
            // BackendPty's reader owns the sender. Its exit retires this exact
            // client, even on SSH loss or a replacement in the same Pane.
            while receipt.changed().await.is_ok() {}
            if let Err(error) = client.clear_client_status(&view).await {
                tracing::debug!(%error, consumer_id=%id, "tmux status client retired offline");
            }
        });
    }
}
