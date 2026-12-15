//! Bind a live Codex CLI to an existing record without restarting it.
use super::pane_recovery::{check, choice, running};
use super::*;
use polar_station_protocol::TerminalRecoveryActionV1 as Action;

#[derive(Debug)]
pub(crate) struct ThreadRepair {
    binding: polar_tmux_core::TmuxSessionBinding,
    pane: polar_station_protocol::TmuxPane,
    record: ManagedSessionRecord,
}

impl ThreadRepair {
    pub(crate) async fn apply(
        &self,
        lifecycle: &SessionLifecycle,
        client: &TmuxClient,
    ) -> Result<ManagedSessionRecord> {
        let target = self.record.execution_target_id.as_str();
        let current = lifecycle
            .record_for(target, &self.record.reference())
            .await
            .ok_or_else(|| check("The original session was removed"))?;
        if current.launch != self.record.launch || current.status == SessionRecoveryStatus::Ending {
            return Err(check("The original session changed").into());
        }
        let name = &current.launch.session_name;
        let marker = current.id.to_string();
        if let Err(error) = client
            .claim_unmarked_session(&self.binding, &self.pane, name, &marker)
            .await
        {
            // A second desktop can have repaired precisely the same association.
            let (now, _, _) = client
                .observe_session_pane(&self.binding.session_id, None)
                .await?;
            let mut expected = self.binding.clone();
            expected.managed_marker = Some(marker);
            if now != expected {
                return Err(error.into());
            }
        }
        let mut saved = current;
        saved.runtime_tmux_session_id = StableTmuxSessionId::new(&self.binding.session_id)?;
        saved
            .server_generation
            .clone_from(&self.binding.server_generation);
        saved.created_unix_seconds = Some(self.binding.created_unix_seconds);
        saved.status = SessionRecoveryStatus::Ready;
        saved.process_completed = false;
        lifecycle.save_session(saved.clone()).await?;
        Ok(saved)
    }
}

impl SessionLifecycle {
    pub(super) async fn unmarked_thread(
        &self,
        client: &TmuxClient,
        record: &ManagedSessionRecord,
        snapshot: &TargetObservation,
        session: &polar_station_protocol::TmuxSession,
        confirmed: bool,
    ) -> Result<ThreadRepair> {
        let ProcessRestoreSpec::CodexAppServer {
            thread_id,
            socket_path,
            ..
        } = &record.launch.process
        else {
            return Err(check("The original Codex endpoint is unavailable").into());
        };
        let name = &record.launch.session_name;
        if record.status == SessionRecoveryStatus::Ending
            || name != &session.name
            || SessionKind::from_terminal_name(name)
                != Some((SessionKind::CodexPlane, thread_id.as_str()))
            || snapshot
                .markers
                .values()
                .any(|m| m.as_deref() == Some(&record.id.to_string()))
            || snapshot
                .panes
                .iter()
                .filter(|(id, _, _)| id == &session.id)
                .count()
                != 1
        {
            return Err(check("Cannot identify a unique terminal for this Codex thread").into());
        }
        let (binding, pane, _) = client.observe_session_pane(&session.id, None).await?;
        if binding.managed_marker.is_some()
            || Some(binding.server_generation.as_str()) != snapshot.generation.as_deref()
            || Some(binding.created_unix_seconds) != session.created_unix_seconds
            || pane.dead
            || !running(SessionKind::CodexPlane, &pane.current_command)
        {
            return Err(check("The original terminal changed").into());
        }
        self.verify_loaded_thread(record).await?;
        let evidence = foreground_resume(client, &pane.tty, thread_id, socket_path).await?;
        match evidence.as_slice() {
            b"exact" => (),
            b"last" if confirmed => (),
            b"last" => {
                return Err(choice(
                    Action::ConfirmThread,
                    "Codex used --last. Is this the open thread?",
                )
                .into())
            }
            b"different" => {
                return Err(check(
                    "This terminal was started with another Codex thread or endpoint",
                )
                .into())
            }
            _ => return Err(check("Cannot verify which Codex thread is running").into()),
        }
        Ok(ThreadRepair {
            binding,
            pane,
            record: record.clone(),
        })
    }

    #[cfg(feature = "codex-control")]
    async fn verify_loaded_thread(&self, record: &ManagedSessionRecord) -> Result<()> {
        let ProcessRestoreSpec::CodexAppServer {
            endpoint_id,
            owner_host_id,
            thread_id,
            socket_path,
            ..
        } = &record.launch.process
        else {
            anyhow::bail!("Not a Codex endpoint")
        };
        let service = self
            .codex
            .get()
            .and_then(std::sync::Weak::upgrade)
            .ok_or_else(|| check("Codex control is unavailable"))?;
        if &service.owner != owner_host_id
            || !service.catalog_endpoints().await.iter().any(|ep| {
                &ep.id == endpoint_id
                    && &ep.owner_host_id == owner_host_id
                    && &ep.socket_path == socket_path
                    && ep.execution_target_id == record.execution_target_id.as_str()
            })
        {
            return Err(check("The original Codex endpoint changed").into());
        }
        let server = service
            .endpoint(endpoint_id)
            .await
            .map_err(|_| check("The original Codex app-server is unavailable"))?;
        let loaded = crate::services::codex_control::loaded(&server)
            .await
            .map_err(|_| check("Cannot check the loaded Codex threads"))?;
        if !loaded.contains(thread_id) {
            return Err(check("The original thread is not loaded on this Codex app-server").into());
        }
        Ok(())
    }
    #[cfg(not(feature = "codex-control"))]
    async fn verify_loaded_thread(&self, _: &ManagedSessionRecord) -> Result<()> {
        Err(check("Codex control is unavailable").into())
    }
}

/// Check only this terminal's foreground process group. Do not transmit argv
/// (which can include prompts or credentials) over SSH or put it in logs.
async fn foreground_resume(
    client: &TmuxClient,
    tty: &str,
    thread: &str,
    socket: &str,
) -> Result<Vec<u8>> {
    anyhow::ensure!(
        tty.starts_with("/dev/") && tty.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'/'),
        "invalid tty"
    );
    let script = format!("station_thread={}; station_socket={}; station_tty={}; export station_thread station_socket\n{}",
        shell_quote(thread),shell_quote(&format!("unix://{socket}")),shell_quote(tty),include_str!("foreground_thread.sh"));
    crate::services::target_directory::client_output(client, &script)
        .await
        .map_err(|_| check("Cannot check the foreground Codex process").into())
}
