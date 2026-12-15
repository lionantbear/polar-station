//! One tmux command queue for a complete Session identity observation.
use crate::{
    parser, TmuxClient, TmuxError, TmuxErrorKind, TmuxResult, MANAGED_SESSION_MARKER,
    SESSION_FORMAT,
};
use polar_tmux_types::{TmuxClientInfo, TmuxSession};

#[derive(Debug, Clone)]
pub struct TmuxSessionObservation {
    pub generation: Option<String>,
    pub sessions: Vec<(TmuxSession, Option<String>)>,
    pub clients: Vec<TmuxClientInfo>,
    pub panes: Vec<(String, String, bool)>,
    /// Active foreground command and exit flag per Session, from the same server queue.
    pub foreground: std::collections::BTreeMap<String, (String, bool)>,
}

impl TmuxClient {
    /// Start an empty server only after the user has approved it. tmux normally
    /// exits immediately without a session. Leave an already running server alone.
    pub async fn start_empty_server(&self) -> TmuxResult<()> {
        self.ensure_mutation_target()?;
        if self.server_generation().await?.is_some() {
            return Ok(());
        }
        self.run_checked_batch(vec![
            vec!["start-server".into()],
            vec![
                "if-shell".into(),
                "-F".into(),
                "#{==:#{server_sessions},0}".into(),
                "set-option -s exit-empty off".into(),
            ],
        ])
        .await?;
        if self.server_generation().await?.is_none() {
            return Err(TmuxError::target_not_found(
                "tmux server did not stay running",
            ));
        }
        Ok(())
    }

    /// Repair only metadata. The identity observed before the external thread
    /// check must still be the active pane of the same unmarked session.
    pub async fn claim_unmarked_session(
        &self,
        binding: &crate::TmuxSessionBinding,
        pane: &polar_tmux_types::TmuxPane,
        name: &str,
        marker: &str,
    ) -> TmuxResult<()> {
        self.claim_session_marker(binding, pane, Some(name), marker).await
    }

    /// Only the physical session and active pane identify an explicitly selected
    /// Shell. Its arbitrary title and current program never enter tmux syntax.
    pub async fn claim_shell_session(
        &self,
        binding: &crate::TmuxSessionBinding,
        pane: &polar_tmux_types::TmuxPane,
        marker: &str,
    ) -> TmuxResult<()> {
        self.claim_session_marker(binding, pane, None, marker).await
    }

    async fn claim_session_marker(
        &self,
        binding: &crate::TmuxSessionBinding,
        pane: &polar_tmux_types::TmuxPane,
        agent_name: Option<&str>,
        marker: &str,
    ) -> TmuxResult<()> {
        self.ensure_mutation_target()?;
        let safe = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
        if binding.managed_marker.is_some()
            || pane.dead
            || !pane.active
            || !safe(marker)
            || agent_name.is_some_and(|name| !safe(name) || !safe(&pane.current_command))
            || !pane
                .id
                .strip_prefix('%')
                .is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
        {
            return Err(TmuxError::invalid_input("invalid session repair"));
        }
        let pid = pane
            .pid
            .ok_or_else(|| TmuxError::target_not_found("pane exited"))?;
        let mut checks = vec![
            binding.condition()?,
            format!("#{{==:#{{pane_id}},{}}}", pane.id),
            format!("#{{==:#{{pane_pid}},{pid}}}"),
            "#{==:#{pane_dead},0}".into(),
        ];
        if let Some(name) = agent_name {
            checks.push(format!("#{{==:#{{session_name}},{name}}}"));
            checks.push(format!("#{{==:#{{pane_current_command}},{}}}", pane.current_command));
        }
        let guard = checks.into_iter()
            .reduce(|a, b| format!("#{{&&:{a},{b}}}"))
        .unwrap();
        let gate = self.mutation_gate();
        let _guard = gate.lock().await;
        let output = self
            .run_checked_owned(vec![
                "-N".into(),
                "if-shell".into(),
                "-F".into(),
                "-t".into(),
                format!("{}:", binding.session_id),
                guard,
                format!(
                    "set-option -t '{}' {MANAGED_SESSION_MARKER} {marker}",
                    binding.session_id
                ),
                "display-message -p POLAR_SESSION_CHANGED".into(),
            ])
            .await?;
        if output.contains("POLAR_SESSION_CHANGED") {
            return Err(TmuxError::target_not_found("The active terminal changed"));
        }
        Ok(())
    }

    /// Keep a restored login shell intact (including any background jobs).
    /// Only the winner of the server-side identity check opens an agent window.
    pub async fn open_agent_window(
        &self,
        binding: &crate::TmuxSessionBinding,
        pane: &polar_tmux_types::TmuxPane,
        name: &str,
        marker: &str,
        directory: &str,
        command: &str,
    ) -> TmuxResult<()> {
        self.ensure_mutation_target()?;
        if ![name, marker]
            .iter()
            .all(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
            || !matches!(
                pane.current_command.as_str(),
                "sh" | "bash" | "dash" | "zsh" | "fish" | "ksh"
            )
            || pane.dead
            || pane.pid.is_none()
            || !directory.starts_with('/')
            || directory.chars().any(char::is_control)
            || command.trim().is_empty()
            || command.chars().any(char::is_control)
            || binding
                .managed_marker
                .as_deref()
                .is_some_and(|old| old != marker)
        {
            return Err(TmuxError::invalid_input("invalid agent terminal"));
        }
        let clauses = [
            binding.condition()?,
            format!("#{{==:#{{session_name}},{name}}}"),
            format!("#{{==:#{{pane_pid}},{}}}", pane.pid.unwrap_or_default()),
            format!("#{{==:#{{pane_current_command}},{}}}", pane.current_command),
            "#{==:#{session_windows},1}".into(),
            "#{==:#{window_panes},1}".into(),
            "#{==:#{pane_dead},0}".into(),
        ];
        let guard = clauses
            .into_iter()
            .reduce(|a, b| format!("#{{&&:{a},{b}}}"))
            .unwrap();
        let target = format!("{}:", binding.session_id);
        let args = ["new-window", "-t", &target, "-c", directory, command]
            .map(crate::target::quote_tmux_argument)
            .join(" ");
        let action = format!(
            "{args} ; set-option -t '{}' {MANAGED_SESSION_MARKER} {marker} ; set-option -w -t '{target}' remain-on-exit on",
            binding.session_id
        );
        self.run_checked_owned(vec![
            "-N".into(),
            "if-shell".into(),
            "-F".into(),
            "-t".into(),
            target,
            guard,
            action,
            "display-message -p unchanged".into(),
        ])
        .await?;
        Ok(())
    }

    /// Read the active pane of one Session (or a specific pane of its current
    /// window) and its identity in a single tmux command.
    pub async fn observe_session_pane(
        &self,
        session_id: &str,
        pane_id: Option<&str>,
    ) -> TmuxResult<(
        crate::TmuxSessionBinding,
        polar_tmux_types::TmuxPane,
        String,
    )> {
        let (binding, pane, generation, _) =
            self.observe_bound_pane(session_id, pane_id, false).await?;
        Ok((binding, pane, generation))
    }

    pub async fn observe_session_pane_scroll(
        &self,
        session_id: &str,
        pane_id: &str,
    ) -> TmuxResult<(
        crate::TmuxSessionBinding,
        polar_tmux_types::TmuxPane,
        String,
        crate::TmuxPaneScrollViewport,
    )> {
        let (binding, pane, generation, viewport) = self
            .observe_bound_pane(session_id, Some(pane_id), true)
            .await?;
        Ok((
            binding,
            pane,
            generation,
            viewport.ok_or_else(|| TmuxError::parse_failed("missing scroll viewport"))?,
        ))
    }

    async fn observe_bound_pane(
        &self,
        session_id: &str,
        pane_id: Option<&str>,
        with_viewport: bool,
    ) -> TmuxResult<(
        crate::TmuxSessionBinding,
        polar_tmux_types::TmuxPane,
        String,
        Option<crate::TmuxPaneScrollViewport>,
    )> {
        crate::validate_stable_session_id(session_id)?;
        let target = match pane_id {
            None => format!("{session_id}:"),
            Some(id)
                if id
                    .strip_prefix('%')
                    .and_then(|n| n.parse::<u64>().ok())
                    .is_some() =>
            {
                id.to_owned()
            }
            Some(_) => return Err(TmuxError::invalid_input("invalid pane identity")),
        };
        let viewport_prefix = if with_viewport {
            "#{alternate_on} #{mouse_any_flag} #{mouse_sgr_flag}\t#{pane_width}\t#{pane_height}\t"
        } else {
            ""
        };
        let format = format!(
            "#{{session_id}}\t#{{pid}}\t#{{start_time}}\t#{{socket_path}}\t#{{session_created}}\t#{{{MANAGED_SESSION_MARKER}}}\t#{{window_active}}\t#{{@polar_station_input_generation}}\t{viewport_prefix}{}",
            crate::PANE_FORMAT
        );
        let output = self
            .run_checked(["display-message", "-p", "-t", &target, &format])
            .await?;
        let mut fields = output.trim_end_matches(['\r', '\n']).splitn(9, '\t');
        let missing = || TmuxError::target_not_found("original Session or Pane changed");
        if fields.next() != Some(session_id) {
            return Err(missing());
        }
        let pid = fields.next().ok_or_else(missing)?;
        let start = fields.next().ok_or_else(missing)?;
        let socket = fields.next().ok_or_else(missing)?;
        let created = fields
            .next()
            .and_then(|n| n.parse().ok())
            .ok_or_else(missing)?;
        let marker = fields.next().filter(|m| !m.is_empty()).map(str::to_owned);
        if fields.next() != Some("1") {
            return Err(missing());
        }
        let generation = fields.next().ok_or_else(missing)?.to_owned();
        let pane_fields = fields.next().ok_or_else(missing)?;
        let (pane_fields, viewport) = if with_viewport {
            let mut parts = pane_fields.splitn(4, '\t');
            let viewport = crate::parse_pane_scroll_viewport(&mut parts)?;
            (parts.next().ok_or_else(missing)?, Some(viewport))
        } else {
            (pane_fields, None)
        };
        let pane = crate::take_exactly_one(parser::parse_panes(pane_fields)?, "original pane")?;
        if pane_id.is_some_and(|id| pane.id != id) {
            return Err(missing());
        }
        let binding = crate::TmuxSessionBinding {
            session_id: session_id.to_owned(),
            server_generation: format!("{pid}\t{start}\t{socket}"),
            created_unix_seconds: created,
            managed_marker: marker,
        };
        Ok((binding, pane, generation, viewport))
    }

    /// One child/channel; -N forbids starting a server while observing it.
    /// The leading/trailing identity delimit the same native command queue.
    pub async fn observe_sessions(&self) -> TmuxResult<TmuxSessionObservation> {
        let output = self.run_checked_batch(vec![vec![
            "-N".into(), "display-message".into(), "-p".into(), "G\t#{pid}\t#{start_time}\t#{socket_path}".into(),
            ], vec![ "list-sessions".into(), "-F".into(), format!("S\t{SESSION_FORMAT}\t#{{{MANAGED_SESSION_MARKER}}}"),
            ], vec![ "if-shell".into(), "-F".into(), "#{server_sessions}".into(),
                "list-panes -a -F 'P\t#{session_id}\t#{pane_id}\t#{pane_dead}\t#{?window_active,#{?pane_active,+#{pane_current_command},},}' ; list-clients -F 'C\t#{client_name}\t#{client_tty}\t#{session_id}\t#{client_pid}\t#{client_created}\t#{client_last_session}\t#{client_readonly}\t#{client_control_mode}'".into(),
            ], vec![ "display-message".into(), "-p".into(), "E\t#{pid}\t#{start_time}\t#{socket_path}".into(),
        ]]).await;
        match output {
            Err(error) if error.kind() == TmuxErrorKind::NoServer => Ok(TmuxSessionObservation {
                generation: None,
                sessions: vec![],
                clients: vec![],
                panes: vec![],
                foreground: Default::default(),
            }),
            Err(error) => Err(error),
            Ok(output) => parse_observation(&output),
        }
    }
}

#[tracing::instrument(target = "polar_station_operation", name = "session_observation_parse", skip_all,
    fields(component="Tmux", bytes=output.len()))]
fn parse_observation(output: &str) -> TmuxResult<TmuxSessionObservation> {
    let mut lines = output.lines();
    let generation = lines
        .next()
        .and_then(|line| line.strip_prefix("G\t"))
        .ok_or_else(|| TmuxError::parse_failed("missing observation start"))?;
    let fields: Vec<_> = generation.split('\t').collect();
    if fields.len() != 3
        || fields[0].parse::<u64>().is_err()
        || fields[1].parse::<u64>().is_err()
        || fields[2].is_empty()
    {
        return Err(TmuxError::parse_failed("invalid observation generation"));
    }
    let mut observation = TmuxSessionObservation {
        generation: Some(generation.to_owned()),
        sessions: vec![],
        clients: vec![],
        panes: vec![],
        foreground: Default::default(),
    };
    let end = lines.next_back().and_then(|line| line.strip_prefix("E\t"));
    if end != Some(generation) {
        return Err(TmuxError::parse_failed(
            "tmux server changed during observation",
        ));
    }
    for line in lines {
        if let Some(session) = line.strip_prefix("S\t") {
            let (row, marker) = session
                .rsplit_once('\t')
                .ok_or_else(|| TmuxError::parse_failed("missing Session marker"))?;
            let session = parser::parse_sessions(row)?
                .pop()
                .ok_or_else(|| TmuxError::parse_failed("missing Session"))?;
            observation
                .sessions
                .push((session, Some(marker.to_owned()).filter(|v| !v.is_empty())));
        } else if let Some(pane) = line.strip_prefix("P\t") {
            let fields: Vec<_> = pane.splitn(4, '\t').collect();
            if fields.len() != 4 || !matches!(fields[2], "0" | "1") {
                return Err(TmuxError::parse_failed("invalid observed pane"));
            }
            if let Some(command) = fields[3].strip_prefix('+') {
                observation
                    .foreground
                    .insert(fields[0].into(), (command.into(), fields[2] == "1"));
            }
            observation
                .panes
                .push((fields[0].into(), fields[1].into(), fields[2] == "1"));
        } else if let Some(client) = line.strip_prefix("C\t") {
            observation.clients.extend(parser::parse_clients(client)?);
        } else {
            return Err(TmuxError::parse_failed("unknown observation record"));
        }
    }
    Ok(observation)
}


