//! A terminal may observe an original job, but only an explicit action may run it.
use super::*;
use polar_station_protocol::TerminalRecoveryActionV1 as Action;

#[derive(Debug, Clone)]
pub(crate) enum Recheck {
    Tmux,
    Codex(String),
    Session(String),
}

#[derive(Debug)]
pub(crate) struct Choice {
    pub action: Option<Action>,
    pub message: &'static str,
    pub repair: Option<Box<super::thread_repair::ThreadRepair>>,
}
impl std::fmt::Display for Choice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message)
    }
}
impl std::error::Error for Choice {}
pub(super) fn choice(action: Action, message: &'static str) -> Choice {
    Choice {
        action: Some(action),
        message,
        repair: None,
    }
}
pub(super) fn check(message: &'static str) -> Choice {
    Choice {
        action: None,
        message,
        repair: None,
    }
}

pub(super) fn shell(cmd: &str) -> bool {
    matches!(cmd, "bash" | "zsh" | "sh" | "ksh" | "dash" | "fish")
}
pub(super) fn running(kind: SessionKind, cmd: &str) -> bool {
    match kind {
        SessionKind::CodexPlane => cmd == "codex" || cmd.starts_with("codex-"),
        SessionKind::ClaudePlane => cmd == "claude" || cmd.starts_with("claude-"),
        _ => false,
    }
}

impl SessionLifecycle {
    pub(super) async fn saved_agent_id(
        &self,
        target: &ExecutionTargetId,
        launch: &SessionLaunchSpec,
    ) -> Option<ManagedSessionId> {
        let key = original_key(&launch.process)?;
        let state = self.state.lock().await;
        let mut matches = state.sessions.iter().filter(|r| {
            r.execution_target_id == *target
                && r.launch.session_name == launch.session_name
                && original_key(&r.launch.process).as_ref() == Some(&key)
                && r.status != SessionRecoveryStatus::Ending
        });
        let first = matches.next()?;
        matches.next().is_none().then_some(first.id)
    }

    pub(super) async fn ensure_agent(
        &self,
        client: &TmuxClient,
        session: &str,
        launch: &SessionLaunchSpec,
        id: ManagedSessionId,
        command: Option<&str>,
    ) -> Result<()> {
        let kind = SessionKind::from_restore_spec(&launch.process);
        let marker = id.to_string();
        let (bound, pane, _) = client.observe_session_pane(session, None).await?;
        if !pane.dead && running(kind, &pane.current_command) {
            return Ok(());
        }
        if !pane.dead
            && bound.managed_marker.as_ref().is_none_or(|m| m == &marker)
            && shell(&pane.current_command)
        {
            anyhow::ensure!(
                SessionKind::from_terminal_name(&launch.session_name)
                    == launch.process.original_agent_id().map(|id| (kind, id)),
                "Unverified shell. The original work was preserved"
            );
            client
                .open_agent_window(
                    &bound,
                    &pane,
                    &launch.session_name,
                    &marker,
                    launch
                        .working_directory
                        .as_deref()
                        .unwrap_or(&pane.current_path),
                    command.context("Missing launch command")?,
                )
                .await?;
        }
        wait_agent(client, session, kind).await
    }

    pub(crate) fn check_desktop_reference(reference: &str) -> Result<()> {
        let marker = reference.strip_prefix("station-session-")
            .ok_or_else(|| check("This Pane only has an old tmux number. Select the original Session to reconnect."))?;
        ManagedSessionId::parse(marker).map_err(|_| check("Invalid saved Session ID. Select the original Session to reconnect."))?;
        Ok(())
    }

    pub(crate) async fn inspect_pane(
        &self,
        client: &TmuxClient,
        target: &str,
        reference: &str,
        transport: Option<&polar_station_protocol::SshTransportGenerationV1>,
    ) -> Result<()> {
        Self::check_desktop_reference(reference)?;
        let mut record = self.record_for(target, reference).await;
        if record.is_none() {
            let snapshot = self
                .observations
                .lock()
                .await
                .get(target)
                .filter(|o| o.available && o.transport.as_ref() == transport)
                .map(|o| o.snapshot.clone());
            if let Some(snapshot) = snapshot {
                if snapshot.generation.is_none() {
                    return Err(choice(Action::StartTmux, "tmux server is stopped").into());
                }
                record = self
                    .register_reference(client, target, reference, &snapshot, false)
                    .await?;
            }
        }
        if record.is_none() {
            return Err(check("No terminal registration for this Pane on this host. Select the original Session to reconnect.").into());
        }
        let snapshot = {
            let observations = self.observations.lock().await;
            let Some(o) = observations
                .get(target)
                .filter(|o| o.available && o.transport.as_ref() == transport)
            else {
                return Ok(());
            };
            if o.snapshot.generation.is_none() {
                return Err(choice(Action::StartTmux, "tmux server is stopped").into());
            }
            let attached = Self::binding_from_snapshot(&o.snapshot, record.as_ref(), reference)
                .ok()
                .flatten();
            if let Some(binding) = attached {
                let agent = record.as_ref().and_then(|r| {
                    r.launch.process.original_agent_id().map(|_| SessionKind::from_restore_spec(&r.launch.process))
                });
                if o.snapshot
                    .foreground
                    .get(&binding.session_id)
                    .is_some_and(|(cmd, dead)| !dead && agent.is_none_or(|kind| running(kind, cmd)))
                {
                    return Ok(());
                }
            }
            o.snapshot.clone()
        };
        match self
            .recovery_choice(client, target, record.as_ref(), &snapshot, false)
            .await?
        {
            None => Ok(()),
            Some(repair) => {
                // Finish the guarded write outside the observation's read lock.
                let mut reconnect = check("Reconnecting to the original Codex thread");
                reconnect.repair = Some(repair);
                Err(reconnect.into())
            }
        }
    }

    async fn recovery_choice(
        &self,
        client: &TmuxClient,
        target: &str,
        record: Option<&ManagedSessionRecord>,
        snapshot: &TargetObservation,
        confirm_thread: bool,
    ) -> Result<Option<Box<super::thread_repair::ThreadRepair>>> {
        if snapshot.generation.is_none() {
            return Err(choice(Action::StartTmux, "tmux server is stopped").into());
        }
        let Some(record) = record else {
            return Err(check(
                "Original Session details are missing. Use New / Resume to select it.",
            )
            .into());
        };
        let launch = &record.launch;
        let kind = SessionKind::from_restore_spec(&launch.process);
        if record.status == SessionRecoveryStatus::Ending {
            return Err(check("Waiting for End Session to finish").into());
        }
        let mut candidates = snapshot.sessions.iter().filter(|s| {
            s.name == launch.session_name
                || snapshot.markers.get(&s.id).and_then(Option::as_deref)
                    == Some(&record.id.to_string())
        });
        let existing = candidates.next();
        if candidates.next().is_some() {
            return Err(check("Multiple terminals match this Session").into());
        }
        if let Some(session) = existing {
            let marker = snapshot.markers.get(&session.id).and_then(Option::as_deref);
            let owned = marker == Some(&record.id.to_string());
            let dedicated = SessionKind::from_terminal_name(&session.name)
                .is_some_and(|(k, id)| k == kind && Some(id) == launch.process.original_agent_id());
            if !owned && (marker.is_some() || !dedicated) {
                return Err(check("Another Session uses this name").into());
            }
            let (command, dead) = snapshot
                .foreground
                .get(&session.id)
                .ok_or_else(|| check("Cannot verify the active terminal"))?;
            let dead = *dead;
            if !dead && (running(kind, command) || launch.process.original_agent_id().is_none()) {
                if owned {
                    return Ok(None);
                }
                if kind == SessionKind::CodexPlane {
                    let repair = self
                        .unmarked_thread(client, record, snapshot, session, confirm_thread)
                        .await?;
                    return Ok(Some(Box::new(repair)));
                }
                return Err(check("Cannot verify the original terminal").into());
            }
            if !dead
                && (!shell(command)
                    || snapshot
                        .panes
                        .iter()
                        .filter(|(s, _, _)| s == &session.id)
                        .count()
                        != 1)
            {
                return Err(check("Another program is using this terminal").into());
            }
        }
        if matches!(launch.process, ProcessRestoreSpec::CodexForwardedCli { .. }) {
            return Err(check(
                "The temporary SSH forward ended. Reopen the thread in New / Resume.",
            )
            .into());
        }
        if let ProcessRestoreSpec::CodexAppServer {
            endpoint_id,
            socket_path,
            ..
        } = &launch.process
        {
            self.verify_codex(client, target, endpoint_id, socket_path, false)
                .await?;
        }
        let message = match (existing, kind) {
            (None, _) => "tmux Session is missing",
            (_, SessionKind::CodexPlane) => "Codex CLI is not running",
            (_, SessionKind::ClaudePlane) => "Claude CLI is not running",
            _ => "The terminal process has ended",
        };
        Err(choice(Action::Resume, message).into())
    }

    #[cfg(feature = "codex-control")]
    pub(super) async fn verify_codex(
        &self,
        client: &TmuxClient,
        target: &str,
        id: &str,
        socket: &str,
        start: bool,
    ) -> Result<()> {
        let service = self
            .codex
            .get()
            .and_then(std::sync::Weak::upgrade)
            .ok_or_else(|| check("Codex control is unavailable"))?;
        let endpoint = service
            .catalog_endpoints()
            .await
            .into_iter()
            .find(|ep| {
                ep.id == id
                    && ep.execution_target_id == target
                    && ep.socket_path == socket
                    && ep.owner_host_id == service.owner
            })
            .ok_or_else(|| check("The original Codex endpoint is unavailable"))?;
        if service.endpoint(&endpoint.id).await.is_ok() {
            return Ok(());
        }
        if service.discover_account_endpoint(target).await.as_deref() != Some(id) {
            return Err(check("The configured Codex app-server is unreachable").into());
        }
        if !start {
            let probe = format!(
                "if test -S {}; then printf present; else printf absent; fi",
                shell_quote(socket)
            );
            let output = super::super::target_directory::client_output(client, &probe).await?;
            if output != b"absent" {
                return Err(check("Codex app-server did not complete its handshake").into());
            }
            return Err(choice(Action::StartCodex, "Codex app-server is stopped").into());
        }
        if target == "local" {
            service
                .connect_or_start_local(id)
                .await
                .map_err(|_| check("Codex app-server startup failed"))?;
        } else {
            let script = format!(
                "{}\n{}\nstation_start_codex_daemon",
                super::super::target_tools::CODEX_RESOLVE,
                super::super::target_tools::START_CODEX_DAEMON
            );
            super::super::target_directory::client_output(client, &script).await?;
            service
                .endpoint(id)
                .await
                .map_err(|_| check("Codex app-server did not connect after startup"))?;
        }
        Ok(())
    }
    #[cfg(not(feature = "codex-control"))]
    pub(super) async fn verify_codex(
        &self,
        _: &TmuxClient,
        _: &str,
        _: &str,
        _: &str,
        _: bool,
    ) -> Result<()> {
        Err(check("Codex control is unavailable").into())
    }

    pub(crate) async fn recover_pane(
        &self,
        client: &TmuxClient,
        target: &str,
        reference: &str,
        action: Action,
    ) -> Result<()> {
        let observed = TargetObservation::read(client).await?;
        let record = if let Some(existing) = self.record_for(target, reference).await {
            Some(existing)
        } else {
            let registered = self
                .register_reference(
                    client,
                    target,
                    reference,
                    &observed,
                    action == Action::StartCodex,
                )
                .await?;
            if action == Action::StartCodex
                && registered.as_ref().is_some_and(|r| {
                    matches!(r.launch.process, ProcessRestoreSpec::CodexAppServer { .. })
                })
            {
                return Ok(());
            }
            registered
        };
        match self
            .recovery_choice(
                client,
                target,
                record.as_ref(),
                &observed,
                action == Action::ConfirmThread,
            )
            .await
        {
            Ok(None) => return Ok(()),
            Ok(Some(repair)) => return repair.apply(self, client).await.map(|_| ()),
            Err(error) if error.downcast_ref::<Choice>().and_then(|c| c.action) == Some(action) => {
            }
            Err(error) => return Err(error),
        }
        match action {
            Action::ConfirmThread => return Err(check("Cannot confirm this Codex thread").into()),
            Action::StartTmux => client.start_empty_server().await?,
            Action::StartCodex => {
                let record = record.context("missing session")?;
                if let ProcessRestoreSpec::CodexAppServer {
                    endpoint_id,
                    socket_path,
                    ..
                } = &record.launch.process
                {
                    self.verify_codex(client, target, endpoint_id, socket_path, true)
                        .await?;
                }
            }
            Action::Resume => {
                let mut record = record.context("missing recipe")?;
                record.launch.validate()?;
                let launch = &record.launch;
                let command = restore_command(&launch.process);
                let kind = SessionKind::from_restore_spec(&launch.process);
                let marker = record.id.to_string();
                let existing = observed.unique_managed_session(reference).or_else(|| {
                    observed
                        .sessions
                        .iter()
                        .find(|s| s.name == launch.session_name)
                });
                if let Some(session) = existing {
                    let (binding, pane, _) = client.observe_session_pane(&session.id, None).await?;
                    anyhow::ensure!(
                        binding.server_generation
                            == observed.generation.as_deref().unwrap_or_default()
                            && session.created_unix_seconds == Some(binding.created_unix_seconds)
                            && binding.managed_marker
                                == observed.markers.get(&session.id).cloned().flatten(),
                        "Session changed"
                    );
                    let dir = launch
                        .working_directory
                        .as_deref()
                        .unwrap_or(&pane.current_path);
                    if pane.dead {
                        anyhow::ensure!(
                            binding.managed_marker.as_deref() == Some(&marker),
                            "Unknown dead terminal"
                        );
                        client
                            .respawn_bound_pane(
                                &binding,
                                &pane,
                                dir,
                                command.as_deref().unwrap_or("exec \"$SHELL\""),
                            )
                            .await?;
                    } else {
                        client
                            .open_agent_window(
                                &binding,
                                &pane,
                                &session.name,
                                &marker,
                                dir,
                                command.as_deref().context("agent command missing")?,
                            )
                            .await?;
                    }
                    record.runtime_tmux_session_id = StableTmuxSessionId::new(&session.id)?;
                    record.created_unix_seconds = session.created_unix_seconds;
                } else {
                    let session = client
                        .create_managed_session(
                            &launch.session_name,
                            launch.working_directory.as_deref(),
                            command.as_deref(),
                            &marker,
                        )
                        .await?;
                    record.runtime_tmux_session_id = StableTmuxSessionId::new(session.id)?;
                    record.created_unix_seconds = session.created_unix_seconds;
                }
                let id = record.runtime_tmux_session_id.as_str();
                record.server_generation = observed.generation.context("Server stopped")?;
                record.status = SessionRecoveryStatus::Ready;
                record.process_completed = false;
                if launch.process.original_agent_id().is_some() {
                    wait_agent(client, id, kind).await?;
                }
                let (binding, pane, _) = client.observe_session_pane(id, None).await?;
                anyhow::ensure!(
                    !pane.dead
                        && binding.server_generation == record.server_generation
                        && binding.managed_marker.as_deref() == Some(&marker)
                        && Some(binding.created_unix_seconds) == record.created_unix_seconds,
                    "Original session changed"
                );
                self.save_session(record.clone()).await?;

            }
        }
        Ok(())
    }
}

pub(super) async fn wait_agent(
    client: &TmuxClient,
    session: &str,
    kind: SessionKind,
) -> Result<()> {
    for delay in [0, 40, 80, 160, 320, 640, 1000] {
        tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
        let (_, pane, _) = client.observe_session_pane(session, None).await?;
        if pane.dead {
            break;
        }
        if running(kind, &pane.current_command) {
            return Ok(());
        }
    }
    Err(check("The agent CLI did not start. Check its installation and working directory.").into())
}
