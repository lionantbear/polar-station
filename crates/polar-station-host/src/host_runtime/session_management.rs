//! Headless access to the same Host registries, target gates and mutation cache.
use super::*;
#[cfg(feature = "codex-control")]
use polar_station_protocol::CodexBindingV1;
use polar_station_session::{
    Catalog, DeliveryStatus, ListRequest, PaneView, Receipt, ReceiptRequest, SendRequest,
    SessionBackend, SessionReference, SessionRuntime, SessionView, TargetView,
};
use sha2::{Digest, Sha256};

fn fingerprint(value: &str) -> String {
    format!("{:x}", Sha256::digest(value.as_bytes()))
}
pub(super) fn pane_fingerprint(pane: &polar_station_protocol::TmuxPane, generation: &str) -> String {
    fingerprint(&format!("{}:{}:{}", pane.id, pane.pid.unwrap_or(0), generation))
}
pub(super) fn agent_context_for_session(
    agents: &[polar_station_protocol::AgentSessionCatalogRowV1],
    target: &str,
    session_id: &str,
    managed_reference: Option<&str>,
    original_agent_id: Option<&str>,
) -> Option<polar_station_session::AgentContext> {
    agents.iter().find(|agent| {
        agent.terminals.iter().any(|terminal| {
            terminal.execution_target_id == target
                && (terminal.tmux_session_id == session_id
                    || managed_reference == Some(terminal.tmux_session_id.as_str()))
        })
    }).or_else(|| agents.iter().find(|agent| {
        agent.execution_target_id == target
            && original_agent_id == Some(agent.thread_id.as_str())
    })).map(|agent| polar_station_session::AgentContext {
        title: agent.display_name.clone(),
        preview: agent.metadata.preview.clone(),
        status: agent.status.clone(),
        updated_at: agent.metadata.updated_at,
        project_directory: agent.metadata.cwd.clone(),
    })
}
pub(super) struct Backend {
    pub(super) state: AppState,
}
#[cfg(unix)]
pub(super) async fn local_request(
    state: &AppState,
    uid: u32,
    request: polar_local_access_contract::LocalExtensionRequestV1,
) -> polar_local_access_contract::LocalExtensionResponseV1 {
    use polar_local_access_contract::{LocalExtensionResponseV1, LocalExtensionResultV1};
    let result = async {
        anyhow::ensure!(request.version == 1, "unsupported session control version");
        let input: polar_station_session::LocalRequest = serde_json::from_value(request.payload)?;
        let runtime = SessionRuntime::default();
        let backend: Arc<dyn SessionBackend> = Arc::new(Backend {
            state: state.clone(),
        });
        runtime.bind(&backend)?;
        Ok::<_, anyhow::Error>(match input {
            polar_station_session::LocalRequest::ResolveTerminalBinding { binding } => {
                let identity = tokio::time::timeout(
                    Duration::from_secs(8),
                    crate::host::terminal_runtime::resolve_terminal_binding(
                        &state.targets,
                        &state.ssh_connections,
                        &state.session_lifecycle,
                        &binding,
                    ),
                ).await??;
                serde_json::to_value(identity)?
            }
            polar_station_session::LocalRequest::Show { principal, input } => serde_json::to_value(
                runtime.show(&format!("session-peer:{uid}:{principal}"), input).await?
            )?,
            polar_station_session::LocalRequest::List { input } => {
                serde_json::to_value(runtime.list(input).await?)?
            }
            polar_station_session::LocalRequest::Send { principal, input } => serde_json::to_value(
                runtime
                    .send(&format!("session-peer:{uid}:{principal}"), input)
                    .await?,
            )?,
            polar_station_session::LocalRequest::Receipt { principal, input } => serde_json::to_value(
                runtime
                    .receipt(&format!("session-peer:{uid}:{principal}"), input)
                    .await?,
            )?,
        })
    }
    .await;
    LocalExtensionResponseV1 {
        extension: request.extension,
        version: request.version,
        request_id: request.request_id,
        result: match result {
            Ok(payload) => LocalExtensionResultV1::Success { payload },
            Err(error) => {
                tracing::warn!(error=%error, "Station Session control request rejected");
                LocalExtensionResultV1::Rejected {
                error: polar_local_access_contract::ProtocolError::new(
                    "session_request_unconfirmed",
                    "The selected Session operation could not be confirmed.",
                    false,
                ),
            }
            },
        },
    }
}
pub(super) fn mount(
    state: &AppState,
    runtime: Option<&Arc<SessionRuntime>>,
) -> Result<Option<Arc<dyn SessionBackend>>> {
    let Some(runtime) = runtime else {
        return Ok(None);
    };
    let backend: Arc<dyn SessionBackend> = Arc::new(Backend {
        state: state.clone(),
    });
    runtime.bind(&backend)?;
    Ok(Some(backend))
}
fn receipt(request: ReceiptRequest, state: DeliveryStatus, error: Option<String>) -> Receipt {
    Receipt {
        intent_id: request.intent_id,
        reference: request.reference,
        state,
        error,
    }
}
fn result_receipt(request: ReceiptRequest, result: &HostResult) -> Receipt {
    let (state, error) = match result {
        HostResult::Accepted => (DeliveryStatus::Delivered, None),
        HostResult::Error { error } if error.code == "input_target_changed_before_write" => {
            (DeliveryStatus::FailedBeforeWrite, Some(error.code.clone()))
        }
        HostResult::Error { error } => (DeliveryStatus::DeliveryUnknown, Some(error.code.clone())),
        _ => (
            DeliveryStatus::DeliveryUnknown,
            Some("unconfirmed_terminal_input".into()),
        ),
    };
    receipt(request, state, error)
}
#[async_trait::async_trait]
impl SessionBackend for Backend {
    async fn read_conversation(
        &self,
        _principal: &str,
        request: polar_station_session::ConversationReadRequest,
    ) -> Result<polar_station_session::ConversationPage> {
        let catalog = self.list(ListRequest { target_id: Some(request.reference.target_id.clone()) }).await?;
        let session = catalog.sessions.iter().find(|session| {
            session.input_pane().is_some_and(|pane| pane.reference == request.reference)
        }).context("The original Station Pane changed")?;
        self.read_bound_conversation(session, request.before).await
            .map_err(|error| anyhow::anyhow!("{}: {}", error.code, error.message))
    }
    async fn show(&self, principal: &str, request: polar_station_session::ShowRequest) -> Result<polar_station_session::ShownSession> {
        let target = self.state.targets.get(&request.reference.target_id).context("unknown execution target")?;
        anyhow::ensure!(request.reference.source_host_id == self.state.host.host_id
            && request.reference.host_epoch == self.state.sessions.snapshot().await.epoch, "stale Host reference");
        let envelope = ClientEnvelope { protocol_version: PROTOCOL_VERSION,
            request_id: request.intent_id, execution_target: ExecutionTarget::new(&request.reference.target_id)?,
            expected_revision: None, command: ClientCommand::Frontend { action: FrontendCommand::ShowSession {
                session: request.reference.session_id.clone(), reason: request.reason,
            } } };
        let reference=request.reference;
        let result = dispatch_cached_mutation(&self.state, principal, target, ClientPolicy::DesktopFull, envelope, Some(reference.clone())).await;
        match result.result {
            HostResult::SessionShown { view } => {
                let observed=self.list(ListRequest{target_id:Some(reference.target_id.clone())}).await?;
                anyhow::ensure!(observed.sessions.iter().any(|session|session.panes.iter().any(|pane|pane.available && pane.reference==reference)), "Session changed while opening; view is unconfirmed");
                Ok(view)
            },
            HostResult::Error { error } => anyhow::bail!("{}: {}", error.code, error.message),
            _ => anyhow::bail!("Session view was not acknowledged"),
        }
    }

    async fn list(&self, request: ListRequest) -> Result<Catalog> {
        let state = &self.state;
        let feed = state.sessions.snapshot().await;
        let managed = state.session_lifecycle.snapshot().await;
        #[cfg(feature = "codex-control")]
        let agents = if let Some(codex) = &state.codex {
            codex.session_catalog(&mut []).await
        } else { Vec::new() };
        #[cfg(not(feature = "codex-control"))]
        let agents: Vec<polar_station_protocol::AgentSessionCatalogRowV1> = Vec::new();
        let mut catalog = Catalog {
            source_host_id: state.host.host_id.clone(),
            source_host_name: state.host.host_name.clone(),
            host_epoch: feed.epoch.clone(),
            targets: vec![],
            sessions: vec![],
        };
        for desc in state.targets.descriptors().into_iter().filter(|d| {
            request
                .target_id
                .as_ref()
                .is_none_or(|id| d.id.as_str() == id)
        }) {
            let target = state
                .targets
                .get(desc.id.as_str())
                .context("registered target disappeared")?;
            let gate = target.operation_gate();
            let _lock = gate.read().await;
            let mut view = TargetView {
                target_id: desc.id.to_string(),
                label: desc.display_name,
                available: true,
                error: None,
            };
            let observed = async {
                refresh_target_revision(state, &target)
                    .await
                    .map_err(|e| anyhow::anyhow!(e.code))?;
                let client = target.managed_client(&state.ssh_connections).await?;
                let observation = client.observe_sessions().await?;
                let Some(server) = observation.generation else {
                    return Ok::<_, anyhow::Error>(());
                };
                let generations = client.pane_input_generations().await?;
                for (session, marker) in observation.sessions {
                    let panes = client.list_panes(&session.id).await?;
                    let mut mapped = vec![];
                    for pane in panes {
                        let Some(created) = session.created_unix_seconds else {
                            continue;
                        };
                        mapped.push(PaneView {
                            active: pane.active,
                            reference: SessionReference {
                                source_host_id: catalog.source_host_id.clone(),
                                host_epoch: catalog.host_epoch.clone(),
                                target_id: desc.id.to_string(),
                                target_revision: target.configuration_revision(),
                                server_generation: fingerprint(&server),
                                session_id: session.id.clone(),
                                session_created: created,
                                pane_id: pane.id.clone(),
                                pane_incarnation: pane_fingerprint(&pane, generations.get(&pane.id).map(String::as_str).unwrap_or("")),
                            },
                            working_directory: pane.current_path,
                            available: !pane.dead && pane.pid.is_some_and(|p| p > 0),
                        });
                    }
                    let (kind, original) =
                        polar_station_workspace::SessionKind::from_terminal_name(&session.name)
                            .map(|(k, id)| (k, Some(id.to_string())))
                            .unwrap_or_default();
                    let summary = feed
                        .sessions
                        .iter()
                        .find(|s| {
                            s.key.execution_target == desc.id && s.key.tmux_session_id == session.id
                        })
                        .and_then(|s| s.attention.as_ref())
                        .map(|a| a.summary_sections.clone())
                        .unwrap_or_default();
                    let managed_reference = managed.sessions.iter().find(|record|
                        record.execution_target_id.as_str() == desc.id.as_str()
                            && marker.as_deref() == Some(record.id.to_string().as_str())
                    ).map(polar_station_workspace::ManagedSessionRecord::reference);
                    let agent = agent_context_for_session(&agents, desc.id.as_str(), &session.id,
                        managed_reference.as_deref(), original.as_deref());
                    catalog.sessions.push(SessionView {
                        agent,
                        target_id: desc.id.to_string(),
                        managed_reference,
                        session_id: session.id,
                        name: session.name,
                        kind: serde_json::to_value(kind)?
                            .as_str()
                            .unwrap_or("terminal")
                            .into(),
                        original_agent_id: original,
                        summary,
                        panes: mapped,
                    });
                }
                Ok(())
            }
            .await;
            if observed.is_err() {
                view.available = false;
                view.error = Some("target_observation_unavailable".into());
                catalog.sessions.retain(|s| s.target_id != view.target_id);
            }
            catalog.targets.push(view);
        }
        if let Some(target) = request.target_id {
            anyhow::ensure!(
                catalog.targets.iter().any(|t| t.target_id == target),
                "unknown execution target"
            );
        }
        Ok(catalog)
    }
    async fn send(&self, principal: &str, request: SendRequest) -> Result<Receipt> {
        let query = ReceiptRequest {
            intent_id: request.intent_id.clone(),
            reference: request.reference.clone(),
        };
        if request.reference.source_host_id != self.state.host.host_id
            || request.reference.host_epoch != self.state.sessions.snapshot().await.epoch
        {
            return Ok(receipt(
                query,
                DeliveryStatus::DeliveryUnknown,
                Some("stale_host_epoch".into()),
            ));
        }
        let target = self
            .state
            .targets
            .get(&request.reference.target_id)
            .context("unknown execution target")?;
        let envelope = ClientEnvelope {
            protocol_version: PROTOCOL_VERSION,
            request_id: request.intent_id,
            execution_target: ExecutionTarget::new(&request.reference.target_id)?,
            // The typed path fences the selected binding and pane, not unrelated topology.
            expected_revision: None,
            command: ClientCommand::SendText {
                target: request.reference.pane_id.clone(),
                text: request.text,
                press_enter: request.press_enter,
            },
        };
        let state = self.state.clone();
        let principal = principal.to_owned();
        // Dropping the SDK waiter must not cancel an admitted terminal write.
        let result = tokio::spawn(async move {
            dispatch_cached_mutation(
                &state,
                &principal,
                target,
                ClientPolicy::DesktopFull,
                envelope,
                Some(request.reference),
            )
            .await
        })
        .await?;
        anyhow::ensure!(
            !matches!(&result.result,HostResult::Error{error} if error.code=="request_id_conflict"),
            "intent ID was already used for different terminal input"
        );
        Ok(result_receipt(query, &result.result))
    }
    async fn receipt(&self, principal: &str, request: ReceiptRequest) -> Result<Receipt> {
        let key = RequestCacheKey {
            principal: principal.into(),
            execution_target: request.reference.target_id.clone(),
            request_id: request.intent_id.clone(),
        };
        let entry = self
            .state
            .request_cache
            .lock()
            .await
            .entries
            .get(&key)
            .cloned();
        if let Some(entry) = entry {
            let saved = entry.completed.lock().await;
            if let Some(saved) = saved.as_ref() {
                anyhow::ensure!(
                    saved.reference.as_ref() == Some(&request.reference),
                    "receipt target identity mismatch"
                );
                return Ok(result_receipt(request, &saved.outcome.result));
            }
        }
        Ok(receipt(
            request,
            DeliveryStatus::DeliveryUnknown,
            Some("receipt_unavailable_no_retry".into()),
        ))
    }
}

async fn inspect_live_pane(
    state: &AppState,
    target: &RegisteredTarget,
    reference: &SessionReference,
) -> Result<(TmuxClient, polar_tmux_core::TmuxSessionBinding, polar_station_protocol::TmuxPane, String), ProtocolError> {
    inspect_pane(state, target, reference, false).await
}

async fn inspect_pane(
    state: &AppState,
    target: &RegisteredTarget,
    reference: &SessionReference,
    terminal: bool,
) -> Result<(TmuxClient, polar_tmux_core::TmuxSessionBinding, polar_station_protocol::TmuxPane, String), ProtocolError> {
    let client = reference_client(state, target, reference).await?;
    let (binding, pane, generation) = client.observe_session_pane(&reference.session_id, Some(&reference.pane_id))
        .await.map_err(|_| pane_unavailable())?;
    validate_pane_reference(reference, &binding, &pane, &generation, terminal)?;
    Ok((client, binding, pane, generation))
}

async fn reference_client(
    state: &AppState, target: &RegisteredTarget, reference: &SessionReference,
) -> Result<TmuxClient, ProtocolError> {
    if target.configuration_revision() != reference.target_revision
        || state.targets.get(&reference.target_id).is_none_or(|current|
            current.configuration_revision() != reference.target_revision)
    {
        return Err(ProtocolError {
            code: "input_target_changed_before_write".into(),
            message: "original target configuration changed".into(),
            retryable: false,
        });
    }
    target.managed_client(&state.ssh_connections).await.map_err(ssh_protocol_error)
}

fn pane_unavailable() -> ProtocolError {
    ProtocolError::new("input_reference_changed_no_retry", "Original Pane unavailable", false)
}

fn validate_pane_reference(
    reference: &SessionReference, binding: &polar_tmux_core::TmuxSessionBinding,
    pane: &polar_station_protocol::TmuxPane, generation: &str, terminal: bool,
) -> Result<(), ProtocolError> {
    if fingerprint(&binding.server_generation) != reference.server_generation
        || binding.created_unix_seconds != reference.session_created {
        return Err(ProtocolError::new("input_target_changed_before_write", "Original Session changed", false));
    }
    if pane.dead || (terminal && !pane.active)
        || pane_fingerprint(pane, if terminal { "" } else { generation }) != reference.pane_incarnation {
        return Err(ProtocolError::new("input_reference_changed_no_retry", "Original Pane changed", false));
    }
    Ok(())
}

impl Backend {
    #[cfg(feature = "codex-control")]
    pub(super) async fn original_codex_binding(&self, entry: &SessionView) -> Result<CodexBindingV1, ProtocolError> {
        let changed = || ProtocolError::new("target_changed", "No unique original Codex conversation is available", false);
        if entry.kind != "codex_plane" { return Err(changed()); }
        let service = self.state.codex.as_ref().ok_or_else(changed)?;
        service.original_session_binding(&self.state.host.host_id, &entry.target_id, &entry.session_id,
            entry.managed_reference.as_deref(), entry.original_agent_id.as_deref()).await.ok_or_else(changed)
    }

    pub(super) async fn bound_conversation_revision(&self, entry: &SessionView) -> Option<String> {
        #[cfg(feature = "codex-control")]
        {
            let binding = self.original_codex_binding(entry).await.ok()?;
            polar_station_runtime::services::codex_control::CodexControlService::conversation_revision(&binding).ok()
        }
        #[cfg(not(feature = "codex-control"))]
        {
            let _ = entry;
            None
        }
    }

    pub(super) async fn read_bound_conversation(
        &self,
        entry: &SessionView,
        before: Option<polar_station_session::ConversationCursor>,
    ) -> Result<polar_station_session::ConversationPage, ProtocolError> {
        #[cfg(feature = "codex-control")]
        {
            let binding = self.original_codex_binding(entry).await?;
            let service = self.state.codex.as_ref().expect("binding requires a Codex service");
            let page = service.read_conversation(&binding, before).await
                .map_err(|code| ProtocolError::new(code, "Could not read the original Codex conversation", true))?;
            let reference = entry.input_pane().map(|pane| &pane.reference);
            let current = self.list(ListRequest { target_id: Some(entry.target_id.clone()) }).await
                .map_err(|_| ProtocolError::new("target_offline", "The execution target is offline", true))?;
            let current_entry = current.sessions.iter().find(|session| {
                session.session_id == entry.session_id && reference.is_some()
                    && session.input_pane().map(|pane| &pane.reference) == reference
            }).ok_or_else(|| ProtocolError::new("target_changed", "The original Station Pane changed", false))?;
            if self.original_codex_binding(current_entry).await? != binding {
                return Err(ProtocolError::new("target_changed", "The original Codex conversation changed", false));
            }
            Ok(page)
        }
        #[cfg(not(feature = "codex-control"))]
        {
            let _ = (entry, before);
            Err(ProtocolError::new("conversation_unavailable", "Codex history is unavailable", false))
        }
    }

    pub(super) async fn mobile_delivery_state(
        &self,
        principal: &str,
        target: &str,
        intent: &str,
    ) -> Option<DeliveryStatus> {
        let key = RequestCacheKey {
            principal: principal.to_owned(),
            execution_target: target.to_owned(),
            request_id: intent.to_owned(),
        };
        let entry = self.state.request_cache.lock().await.entries.get(&key).cloned()?;
        let completed = entry.completed.lock().await;
        match &completed.as_ref()?.outcome.result {
            HostResult::Accepted => Some(DeliveryStatus::Delivered),
            HostResult::Error { error } if error.code == "input_target_changed_before_write" =>
                Some(DeliveryStatus::FailedBeforeWrite),
            _ => Some(DeliveryStatus::DeliveryUnknown),
        }
    }

    pub(super) async fn mobile_screen(&self, reference: &SessionReference, terminal: bool) -> Result<(String, polar_station_protocol::mobile_wire::MobileScrollMode), ProtocolError> {
        let target = self.state.targets.get(&reference.target_id)
            .ok_or_else(|| ProtocolError::new("target_changed", "Original target unavailable", false))?;
        let gate = target.operation_gate();
        let _guard = gate.read().await;
        let (client, binding, pane, _) = inspect_pane(&self.state, &target, reference, terminal).await?;
        let (screen, mode) = tokio::try_join!(client.capture_bound_pane(&binding, &pane), client.pane_scroll_mode(&pane)).map_err(protocol_error)?;
        Ok((screen.ok_or_else(|| ProtocolError::new("target_changed", "Original Pane changed", false))?, mobile_scroll_mode(mode)))
    }

    pub(super) async fn mobile_history(&self, reference: &SessionReference, before: u32) -> Result<(u32, String), ProtocolError> {
        let target = self.state.targets.get(&reference.target_id)
            .ok_or_else(|| ProtocolError::new("target_changed", "Original target unavailable", false))?;
        let gate = target.operation_gate();
        let _guard = gate.read().await;
        let (client, binding, pane, _) = inspect_pane(&self.state, &target, reference, true).await?;
        client.capture_bound_history(&binding, &pane, before).await.map_err(protocol_error)?
            .ok_or_else(|| ProtocolError::new("target_changed", "Original Pane changed", false))
    }

    pub(super) async fn capture_mobile_snapshot(&self, reference: &SessionReference) -> Result<(u16, u16, String), ProtocolError> {
        let target = self.state.targets.get(&reference.target_id)
            .ok_or_else(|| ProtocolError::new("target_changed", "Original target unavailable", false))?;
        let gate = target.operation_gate();
        let _guard = gate.read().await;
        let (client, binding, pane, _) = inspect_pane(&self.state, &target, reference, true).await?;
        client.capture_bound_screen(&binding, &pane).await.map_err(protocol_error)?
            .ok_or_else(|| ProtocolError::new("target_changed", "Original Pane changed", false))
    }

    pub(super) async fn validate_mobile_terminal(&self, reference: &SessionReference) -> Result<(), ProtocolError> {
        let target = self.state.targets.get(&reference.target_id)
            .ok_or_else(|| ProtocolError::new("target_changed", "Original target unavailable", false))?;
        inspect_pane(&self.state, &target, reference, true).await?;
        Ok(())
    }

    pub(super) async fn mobile_terminal_scroll_mode(&self, reference: &SessionReference) -> Result<polar_station_protocol::mobile_wire::MobileScrollMode, ProtocolError> {
        let target = self.state.targets.get(&reference.target_id)
            .ok_or_else(|| ProtocolError::new("target_changed", "Original target unavailable", false))?;
        let (client, _, pane, _) = inspect_pane(&self.state, &target, reference, true).await?;
        client.pane_scroll_mode(&pane).await.map(mobile_scroll_mode).map_err(protocol_error)
    }

    pub(super) async fn mobile_terminal_input(&self, reference: &SessionReference, event: polar_station_protocol::mobile_wire::MobileTerminalEventV1) -> Result<polar_station_protocol::mobile_wire::MobileTerminalInputResultV1, ProtocolError> {
        use polar_station_protocol::mobile_wire::{MobileTerminalEventV1, MobileTerminalInputResultV1};
        if let MobileTerminalEventV1::Scroll { steps, column, row, mode } = event {
            return self.mobile_terminal_scroll(reference, steps, Some((column, row)), mode).await;
        }
        let target = self.state.targets.get(&reference.target_id)
            .ok_or_else(|| ProtocolError::new("target_changed", "Original target unavailable", false))?;
        let (client, binding, pane, generation) = inspect_pane(&self.state, &target, reference, true).await?;
        let written = match event {
            MobileTerminalEventV1::Text(text) if !text.is_empty() && text.len() <= 4096 && !text.contains('\0') =>
                client.send_bound_text(&binding, &pane, &generation, &text, false).await,
            MobileTerminalEventV1::Key(key) => {
                let key = key.tmux_name().ok_or_else(|| ProtocolError::new("invalid_input", "Unsupported terminal key", false))?;
                client.send_bound_key(&binding, &pane, &generation, &key).await
            }
            _ => return Err(ProtocolError::new("invalid_input", "Invalid terminal input", false)),
        }.map_err(protocol_error)?;
        if !written { return Err(ProtocolError::new("target_changed", "The original Pane changed", false)); }
        Ok(MobileTerminalInputResultV1::Accepted)
    }

    pub(super) async fn mobile_terminal_scroll(
        &self,
        reference: &SessionReference,
        steps: i8,
        pointer: Option<(u16, u16)>,
        expected_mode: Option<polar_station_protocol::mobile_wire::MobileScrollMode>,
    ) -> Result<polar_station_protocol::mobile_wire::MobileTerminalInputResultV1, ProtocolError> {
        use polar_station_protocol::mobile_wire::MobileTerminalInputResultV1;
        use polar_tmux_core::TmuxPaneScrollMode;
        let target = self.state.targets.get(&reference.target_id)
            .ok_or_else(|| ProtocolError::new("target_changed", "Original target unavailable", false))?;
        let client = reference_client(&self.state, &target, reference).await?;
        let (binding, pane, generation, viewport) = client.observe_session_pane_scroll(&reference.session_id, &reference.pane_id)
            .await.map_err(|_| pane_unavailable())?;
        validate_pane_reference(reference, &binding, &pane, &generation, true)?;
        let mode = mobile_scroll_mode(viewport.mode);
        if expected_mode.is_some_and(|expected| expected != mode) {
            return Ok(MobileTerminalInputResultV1::ModeChanged(mode));
        }
        let written = match viewport.mode {
            TmuxPaneScrollMode::History => return Ok(MobileTerminalInputResultV1::History),
            TmuxPaneScrollMode::SgrMouse => {
                let (column, row) = pointer.unwrap_or_else(|| viewport.center_cell());
                client.send_bound_wheel(&binding, &pane, &generation, steps, column, row).await
            }
            TmuxPaneScrollMode::PageKeys => {
                let key = if steps > 0 { "PPage" } else { "NPage" };
                client.send_bound_key(&binding, &pane, &generation, key).await
            }
        }.map_err(protocol_error)?;
        if !written { return Err(ProtocolError::new("target_changed", "The original Pane changed", false)); }
        Ok(MobileTerminalInputResultV1::Application)
    }
}

fn mobile_scroll_mode(mode: polar_tmux_core::TmuxPaneScrollMode) -> polar_station_protocol::mobile_wire::MobileScrollMode {
    use polar_station_protocol::mobile_wire::MobileScrollMode;
    use polar_tmux_core::TmuxPaneScrollMode;
    match mode {
        TmuxPaneScrollMode::History => MobileScrollMode::History,
        TmuxPaneScrollMode::SgrMouse => MobileScrollMode::SgrMouse,
        TmuxPaneScrollMode::PageKeys => MobileScrollMode::PageKeys,
    }
}

pub(super) async fn guarded_input(
    state: &AppState,
    target: &RegisteredTarget,
    command: ClientCommand,
    reference: &SessionReference,
) -> DispatchOutcome {
    let gate=target.operation_gate();
    let mut view_guard=if matches!(command,ClientCommand::Frontend{action:FrontendCommand::ShowSession{..}}) {Some(gate.read().await)} else {None};
    let result = async {
        let (client, binding, pane, generation) = inspect_live_pane(state, target, reference).await?;
        if let ClientCommand::Frontend { action: FrontendCommand::ShowSession { session, reason } } = &command {
            drop(view_guard.take());
            let view = state.frontends.dispatch(state.host.platform,
                ExecutionTarget::new(&reference.target_id).expect("validated target"), target.revision(),
                FrontendCommand::ShowSession { session: session.clone(), reason: reason.clone() }, None, None).await;
            if let HostResult::SessionShown { view: shown } = &view {
                for id in [&shown.window_id, &shown.tab_id, &shown.pane_id] {
                    if id.is_empty() { return Err(ProtocolError::new("invalid_view_receipt", "Client returned an empty view identity", false)); }
                }
            }
            return Ok::<_, ProtocolError>(view);
        }
        let ClientCommand::SendText {
            text, press_enter, ..
        } = command
        else {
            unreachable!("only the typed Session SDK mounts guarded input")
        };
        let written = client
            .send_bound_text(
                &binding,
                &pane,
                &generation,
                &text,
                press_enter,
            )
            .await
            .map_err(protocol_error)?;
        if !written {
            return Err(ProtocolError {
                code: "input_reference_changed_no_retry".into(),
                message: "original input reference changed; outcome must be checked, no retry".into(),
                retryable: false,
            });
        }
        Ok::<_, ProtocolError>(HostResult::Accepted)
    }
    .await;
    DispatchOutcome {
        result: result.unwrap_or_else(|error| HostResult::Error { error }),
        revision: target.revision(),
    }
}


