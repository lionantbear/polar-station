//! Target-scoped Session preparation and desktop-owned creation preferences.
use crate::{CodexStateV1, ControlConfirmationV1, ProtocolValidationError, SessionIdentityV1};
use serde::{Deserialize, Serialize};

fn is_false(value: &bool) -> bool { !*value }

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum SshHostConfirmationV1 {
    ServerKey { fingerprint: String },
    Identity { host: Box<polar_ssh::SshHostIdentity> },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SshApplyStateV1 {
    Review,
    Saved,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SshSetupPhaseV1 { Running, Exited, Interrupted }

/// Old desktop clients retain external-terminal delivery; native panes opt in.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all="snake_case")]
pub enum ToolSetupDeliveryV1 {
    #[default]
    ExternalTerminal,
    NativePane,
}
impl ToolSetupDeliveryV1 {
    fn is_external(value:&Self)->bool { *value==Self::ExternalTerminal }
}

/// Transient PTY launch material. Persist only id/target, never this command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolSetupLaunchV1 {
    pub id:String,
    pub execution_target_id:String,
    pub title:String,
    pub command:String,
}
impl ToolSetupLaunchV1 {
    pub fn validate(&self)->Result<(),ProtocolValidationError> {
        crate::validate_stable_identifier(&self.id,"setup attempt")?;
        crate::validate_stable_identifier(&self.execution_target_id,"execution target")?;
        if self.title.trim().is_empty() || self.title.chars().any(char::is_control)
            || self.command.trim().is_empty() || self.command.contains('\0')
            || self.command.len()>crate::MAX_APPLICATION_PAYLOAD_BYTES {
            return Err(ProtocolValidationError::InvalidControlCenterCommand);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum SessionEditorRequestV1 {
    ListSshAliases,
    ListSshSetups,
    NoteSshSetup { setup_id: String, phase: SshSetupPhaseV1 },
    ReadCreatedHardwareKey { key: polar_ssh::HardwareKeyRequest },
    ListSshKeys { destination:String, source:polar_ssh::AgentSource },
    ListTpmKeyTypes,
    ListHardwareKeyTypes { source: polar_ssh::HardwareKeySource },
    PrepareHardwareKey { key: polar_ssh::HardwareKeyRequest },
    PrepareDeviceKey {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tpm_key: Option<polar_ssh::HardwareKeyRequest>,
    },
    ReleaseSshKey { identity: polar_ssh::DeviceKey },
    InspectTools { execution_target_id:String },
    DiscoverSshHostKey { destination: String, route_profile: crate::SshRouteProfileV1 },
    ProbeSshDestination { #[serde(default,skip_serializing_if="Option::is_none")] identity:Option<polar_ssh::DeviceKey>, destination: String, #[serde(default, skip_serializing_if = "Option::is_none")] route_profile: Option<crate::SshRouteProfileV1>, #[serde(default, skip_serializing_if = "Option::is_none")] host_id: Option<String> },
    ApplySshHost {
        machine: crate::MachineConnectionV1,
        expected_revision: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        confirmation: Option<SshHostConfirmationV1>,
    },
    PrepareSshLogin { #[serde(default,skip_serializing_if="Option::is_none")] identity:Option<polar_ssh::DeviceKey>, destination: String, #[serde(default, skip_serializing_if = "Option::is_none")] route_profile: Option<crate::SshRouteProfileV1>, #[serde(default, skip_serializing_if = "is_false")] trust_only: bool },
    InstallReplacementSshKey { execution_target_id: String, identity: polar_ssh::DeviceKey, expected_revision: String },
    RevokePreviousSshKey { execution_target_id: String, fingerprint: String, expected_revision: String },
    InspectSshConfiguration { destination: String },
    PrepareTools { execution_target_id:String, tmux:bool, codex:bool, codex_service:bool, #[serde(default, skip_serializing_if = "is_false")] claude:bool, #[serde(default, skip_serializing_if = "is_false")] claude_login:bool, #[serde(default,skip_serializing_if="ToolSetupDeliveryV1::is_external")] delivery:ToolSetupDeliveryV1 },
    SetCreationYolo { yolo: bool },
    CheckEndpoint { execution_target_id: String, endpoint_id: String },
    EnsureLocalCodex { endpoint_id: String },
    HistoryDetail { execution_target_id: String, endpoint_id: String, thread_id: String },
    ReadRunCatalog { execution_target_id: String, endpoint_id: String, model_provider: Option<String> },
    ListCodexTemplates,
    SaveCodexTemplate { template: crate::CodexSessionTemplateV1 },
    History {
        execution_target_id: String,
        endpoint_id: String,
        cursor: Option<String>,
        search_term: Option<String>,
        #[serde(default)]
        archived: bool,
        #[serde(default)]
        include_subagents: bool,
    },
    LaunchContext {
        execution_target_id: String,
        source_session_id: Option<String>,
    },
    BrowseDirectory {
        execution_target_id: String,
        path: String,
        endpoint_id: Option<String>,
    },
    PreviewEndAgent { execution_target_id: String, owner_host_id: String, endpoint_id: String, thread_id: String },
    PreviewEnd {
        execution_target_id: String,
        tmux_session_id: String,
    },
    PreviewCodexRestart {
        execution_target_id: String,
        tmux_session_id: String,
    },
}
impl SessionEditorRequestV1 {
    pub fn is_read_only(&self) -> bool {
        match self {
            Self::InstallReplacementSshKey { .. } | Self::RevokePreviousSshKey { .. } | Self::InspectSshConfiguration { .. } => false,
            Self::NoteSshSetup { .. } | Self::ListSshSetups | Self::ReleaseSshKey { .. } | Self::PrepareDeviceKey { .. } | Self::ReadCreatedHardwareKey { .. } | Self::PrepareHardwareKey { .. } | Self::ListSshKeys { .. } | Self::SetCreationYolo { .. } | Self::PrepareTools { .. } | Self::EnsureLocalCodex { .. } | Self::DiscoverSshHostKey { .. } | Self::ProbeSshDestination { .. } | Self::ApplySshHost { .. } | Self::PrepareSshLogin { .. } | Self::SaveCodexTemplate { .. } => false,
            Self::ListTpmKeyTypes | Self::ListHardwareKeyTypes { .. } | Self::ListSshAliases | Self::InspectTools { .. } | Self::CheckEndpoint { .. } | Self::HistoryDetail { .. }
            | Self::History { .. } | Self::ReadRunCatalog { .. } | Self::ListCodexTemplates
            | Self::LaunchContext { .. }
            | Self::BrowseDirectory { .. }
            | Self::PreviewEndAgent { .. }
            | Self::PreviewEnd { .. } | Self::PreviewCodexRestart { .. } => true,
        }
    }

    pub(crate) fn validate(&self) -> Result<(), ProtocolValidationError> {
        let target = match self {
            Self::InstallReplacementSshKey { execution_target_id, identity, expected_revision } => {
                if !identity.validate() || expected_revision.len() != 64 { return Err(ProtocolValidationError::InvalidControlCenterCommand); }
                execution_target_id
            }
            Self::RevokePreviousSshKey { execution_target_id, fingerprint, expected_revision } => {
                if !polar_ssh::DeviceKey::valid_fingerprint(fingerprint) || expected_revision.len() != 64 {
                    return Err(ProtocolValidationError::InvalidControlCenterCommand);
                }
                execution_target_id
            }
            Self::PrepareTools { execution_target_id,tmux,codex,codex_service,claude,claude_login,.. } => { if (!codex && !tmux && !claude) || (*codex_service && !codex) || (*claude_login && !claude) {return Err(ProtocolValidationError::InvalidControlCenterCommand)} execution_target_id },
            Self::InspectTools { execution_target_id } => execution_target_id,
            Self::ListSshSetups | Self::ListTpmKeyTypes | Self::ListHardwareKeyTypes { .. } | Self::ListSshAliases => return Ok(()),
            Self::PrepareDeviceKey { tpm_key } => return if tpm_key.as_ref().is_none_or(|key| key.kind.source() == polar_ssh::HardwareKeySource::Tpm && key.valid_name()) {
                Ok(())
            } else {
                Err(ProtocolValidationError::InvalidControlCenterCommand)
            },
            Self::ReadCreatedHardwareKey { key } | Self::PrepareHardwareKey { key } => return if key.valid_name() {
                Ok(())
            } else {
                Err(ProtocolValidationError::InvalidControlCenterCommand)
            },
            Self::NoteSshSetup { setup_id, .. } => return crate::validate_stable_identifier(setup_id,"SSH setup"),
            Self::ReleaseSshKey { identity } => return if identity.validate() && identity.wait_for_unlock { Ok(()) } else { Err(ProtocolValidationError::InvalidControlCenterCommand) },
            Self::ListSshKeys { destination, .. } | Self::InspectSshConfiguration { destination } => return if crate::is_canonical_ssh_destination(destination) { Ok(()) } else { Err(ProtocolValidationError::InvalidControlCenterCommand) },
            Self::ApplySshHost { machine, expected_revision, confirmation } => {
                crate::validate_stable_identifier(&machine.id, "execution target")?;
                crate::validate_stable_identifier(expected_revision, "connections revision")?;
                if let Some(SshHostConfirmationV1::ServerKey { fingerprint }) = confirmation {
                    if machine.route_profile.as_ref().and_then(|profile| profile.0.managed_host_key()) != Some(fingerprint) {
                        return Err(ProtocolValidationError::InvalidControlCenterCommand);
                    }
                }
                return Self::ProbeSshDestination {
                    destination: machine.destination.clone(), route_profile: machine.route_profile.clone(),
                    identity: machine.identity.clone(), host_id: None,
                }.validate();
            }
            Self::DiscoverSshHostKey { destination, route_profile } => {
                return if crate::is_canonical_ssh_destination(destination)
                    && route_profile.0.discovery_problem(destination).is_none() {
                    Ok(())
                } else { Err(ProtocolValidationError::InvalidControlCenterCommand) }
            }
            Self::ProbeSshDestination { host_id: Some(id), .. }
                if crate::validate_stable_identifier(id, "execution target").is_err() =>
                return Err(ProtocolValidationError::InvalidControlCenterCommand),
            Self::ProbeSshDestination { destination, route_profile, identity, .. } | Self::PrepareSshLogin { destination, route_profile, identity, .. } => {
                if identity.as_ref().is_some_and(|key| !key.validate()) { return Err(ProtocolValidationError::InvalidControlCenterCommand); }
                if route_profile.as_ref().is_some_and(|profile| profile.connection_problem(destination).is_some()) {
                    return Err(ProtocolValidationError::InvalidControlCenterCommand);
                }
                return if crate::is_canonical_ssh_destination(destination) {
                    Ok(())
                } else {
                    Err(ProtocolValidationError::InvalidControlCenterCommand)
                };
            }
            Self::SetCreationYolo { .. } => return Ok(()),
            Self::EnsureLocalCodex { endpoint_id } => {
                return crate::validate_stable_identifier(endpoint_id, "Codex endpoint");
            }
            Self::CheckEndpoint { execution_target_id, endpoint_id } => {
                crate::validate_stable_identifier(endpoint_id, "Codex endpoint")?;
                execution_target_id
            }
            Self::HistoryDetail { execution_target_id, endpoint_id, thread_id } => {
                crate::CodexCommandV1::ReadHistoryDetail { endpoint_id: endpoint_id.clone(), thread_id: thread_id.clone() }.validate()?;
                execution_target_id
            }
            Self::ReadRunCatalog { execution_target_id, endpoint_id, model_provider } => {
                crate::CodexCommandV1::ReadRunCatalog { endpoint_id: endpoint_id.clone(), model_provider: model_provider.clone() }.validate()?;
                execution_target_id
            }
            Self::ListCodexTemplates => return Ok(()),
            Self::SaveCodexTemplate { template } => {
                template.validate().map_err(|_| ProtocolValidationError::InvalidControlCenterCommand)?;
                crate::validate_stable_identifier(&template.endpoint_id, "Codex endpoint")?;
                &template.execution_target_id
            }
            Self::History { execution_target_id, endpoint_id, cursor, search_term, archived, include_subagents } => {
                crate::CodexCommandV1::ListHistory { endpoint_id: endpoint_id.clone(), cursor: cursor.clone(), search_term: search_term.clone(), archived: *archived, include_subagents: *include_subagents }.validate()?;
                execution_target_id
            }
            Self::LaunchContext {
                execution_target_id,
                source_session_id,
            } => {
                if let Some(id) = source_session_id {
                    crate::validate_stable_identifier(id, "source Session")?;
                }
                execution_target_id
            }
            Self::BrowseDirectory {
                execution_target_id,
                path,
                endpoint_id,
            } => {
                if path.is_empty() || path.len() > 4096 || path.chars().any(char::is_control) {
                    return Err(ProtocolValidationError::InvalidControlCenterCommand);
                }
                if let Some(id) = endpoint_id {
                    crate::validate_stable_identifier(id, "Codex endpoint")?;
                }
                execution_target_id
            }
            Self::PreviewEndAgent { execution_target_id, owner_host_id, endpoint_id, thread_id } => {
                crate::validate_stable_identifier(owner_host_id, "owner Host")?;
                crate::CodexCommandV1::OpenThread { endpoint_id:endpoint_id.clone(), thread_id:thread_id.clone(), yolo:false, options:Default::default() }.validate()?;
                execution_target_id
            }
            Self::PreviewEnd {
                execution_target_id,
                tmux_session_id,
            } | Self::PreviewCodexRestart {
                execution_target_id,
                tmux_session_id,
            } => {
                crate::validate_stable_identifier(tmux_session_id, "Session")?;
                execution_target_id
            }
        };
        crate::validate_stable_identifier(target, "execution target")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionDirectoryV1 {
    pub execution_target_id: String,
    pub home: String,
    pub path: String,
    pub parent: Option<String>,
    pub directories: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionEndPreviewV1 {
    pub session: Option<SessionIdentityV1>,
    pub name: String,
    pub target_label: String,
    pub attached_clients: u32,
    pub confirmation: ControlConfirmationV1,
    pub codex: Option<CodexStateV1>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodexRestartPreviewV1 {
    pub confirmation_id: String,
    pub execution_target_id: String,
    pub endpoint_id: String,
    pub thread_id: String,
    pub title: String,
    pub directory: String,
    pub installed_cli_version: Option<String>,
    pub app_server_version: Option<String>,
    pub model_provider: Option<String>,
    pub model: Option<String>,
    pub tui_workspace: bool,
    pub active: bool,
    pub can_interrupt: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<CodexRestartServerV1>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodexRestartServerV1 {
    pub confirmation_id: String,
    pub managed_version: String,
    pub affected_threads: Vec<String>,
    /// Absent when the server's activity could not be verified.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub busy_threads: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tui_workspace: Option<bool>,
}

/// A refreshable rejection before any daemon or terminal was changed.
pub const CODEX_RESTART_DEFERRED_MESSAGE: &str =
    "Waiting for the shared Codex App Server to become idle.";

#[derive(Debug,Clone,Copy,PartialEq,Eq,Serialize,Deserialize)]
#[serde(rename_all="snake_case")]
pub enum SessionToolStateV1 { Available, Missing, Unavailable }
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SetupAuthenticationV1 {
    Ready,
    SignInRequired,
    Unsupported,
    CheckFailed,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSetupChecksV1 {
    pub codex_auth: Option<SetupAuthenticationV1>,
    pub codex_server_ready: Option<bool>,
    pub claude_auth: Option<SetupAuthenticationV1>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ssh_aliases: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tmux_archive_bytes: Option<usize>,
}
#[derive(Debug,Clone,PartialEq,Eq,Serialize,Deserialize)]
pub struct SessionTargetToolsV1 {
 #[serde(default,skip_serializing_if="is_false")]
 pub native_setup:bool,
 pub execution_target_id:String, pub tmux:SessionToolStateV1, pub codex:SessionToolStateV1, pub codex_control_enabled:bool,
 #[serde(default, skip_serializing_if = "Option::is_none")]
 pub default_local_codex_endpoint: Option<String>,
 #[serde(default, skip_serializing_if = "Option::is_none")]
 pub claude: Option<SessionToolStateV1>,
 #[serde(default, skip_serializing_if = "Option::is_none")]
 pub setup_checks: Option<SessionSetupChecksV1>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SessionEditorResultV1 {
    Tools { tools:Vec<SessionTargetToolsV1> },
    SshKeyReleased,
    SshAuthorizationChanged,
    SshConfiguration { summary: polar_ssh::SshConfigurationSummary },
    SshSetupNoted,
    SshSetups { machines: Vec<crate::MachineConnectionV1> },
    SshKeys { keys: Vec<polar_ssh::AgentKey> },
    TpmKeyTypes { kinds: Vec<polar_ssh::HardwareKeyType> },
    HardwareKeyTypes { kinds: Vec<polar_ssh::HardwareKeyType> },
    SshAliases { aliases: Vec<String> },
    SshDestinationVerified {
        machine: crate::MachineConnectionV1,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        connected_address: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        used_key_fingerprint: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_identity: Option<Box<polar_ssh::SshHostIdentity>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        previous_host_identity: Option<Box<polar_ssh::SshHostIdentity>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        apply_state: Option<SshApplyStateV1>,
    },
    SshHostKeyDiscovered { observation: polar_ssh::SshServerKeyObservation },
    SshHostKeyChanged { change: polar_ssh::SshServerKeyChange },
    HistoryDetail { detail: crate::CodexHistoryDetailV1 },
    RunCatalog { catalog: crate::CodexRunCatalogV1 },
    CodexTemplates { templates: Vec<crate::CodexSessionTemplateV1> },
    History { threads: Vec<crate::CodexHistoryThreadV1>, next_cursor: Option<String> },
    LaunchContext {
        directory: SessionDirectoryV1,
        notice: Option<String>,
        yolo: bool,
        #[serde(default,skip_serializing_if="Option::is_none")]
        tools:Option<Vec<SessionTargetToolsV1>>,
        #[serde(default,skip_serializing_if="Option::is_none")]
        codex_endpoints:Option<Vec<polar_station_settings::CodexEndpointSettingsV1>>,
    },
    ToolsLaunched { execution_target_id:String },
    ToolsPrepared { setup:ToolSetupLaunchV1 },
    CreationYolo { yolo: bool },
    EndpointReady,
    EndpointLoginRequired,
    Directory {
        directory: SessionDirectoryV1,
    },
    EndPreview {
        preview: Box<SessionEndPreviewV1>,
    },
    CodexRestartPreview {
        preview: Box<CodexRestartPreviewV1>,
    },
}

impl SessionEditorResultV1 {
    pub(crate) fn validate(&self) -> Result<(), ProtocolValidationError> {
        match self {
            Self::CodexTemplates { templates } => {
                for template in templates {
                    template.validate().map_err(|_| ProtocolValidationError::InvalidControlCenterCommand)?;
                }
                Ok(())
            }
            Self::SshSetups { machines } => {
                if machines.iter().all(|m| crate::is_canonical_ssh_destination(&m.destination) && m.identity.as_ref().is_some_and(|k| k.validate())) { Ok(()) }
                else { Err(ProtocolValidationError::InvalidControlCenterCommand) }
            }
            Self::SshKeys { keys } => if keys.len() <= 128 && keys.iter().all(|k| k.identity.validate() && k.public_key.len() <= 16384 && k.comment.len() <= 320) { Ok(()) } else { Err(ProtocolValidationError::InvalidControlCenterCommand) },
            Self::TpmKeyTypes { kinds } | Self::HardwareKeyTypes { kinds } => if kinds.len() <= polar_ssh::HardwareKeyType::ALL.len() {
                Ok(())
            } else {
                Err(ProtocolValidationError::InvalidControlCenterCommand)
            },
            Self::SshAliases { aliases } if aliases.len() <= 128 && aliases.iter().all(|s| crate::is_canonical_ssh_destination(s)) => Ok(()),
            Self::SshAliases { .. } => Err(ProtocolValidationError::InvalidControlCenterCommand),
            Self::SshDestinationVerified { machine, used_key_fingerprint, .. } => {
                if used_key_fingerprint.as_ref().is_some_and(|fp| !polar_ssh::DeviceKey::valid_fingerprint(fp)) {
                    return Err(ProtocolValidationError::InvalidControlCenterCommand);
                }
                crate::validate_stable_identifier(&machine.id, "execution target")
            }
            Self::SshHostKeyDiscovered { observation } => {
                if !observation.address.is_empty() && observation.address.len() <= 512
                    && !observation.address.chars().any(char::is_control)
                    && !observation.algorithm.is_empty() && observation.algorithm.len() <= 128
                    && observation.algorithm.bytes().all(|b| b.is_ascii_graphic())
                    && polar_ssh::DeviceKey::valid_fingerprint(&observation.fingerprint) {
                    Ok(())
                } else { Err(ProtocolValidationError::InvalidControlCenterCommand) }
            }
            Self::SshHostKeyChanged { change } => {
                if change.address.len() <= 512 && !change.address.chars().any(char::is_control)
                    && polar_ssh::DeviceKey::valid_fingerprint(&change.expected)
                    && polar_ssh::DeviceKey::valid_fingerprint(&change.presented)
                    && change.expected != change.presented
                {
                    Ok(())
                } else {
                    Err(ProtocolValidationError::InvalidControlCenterCommand)
                }
            }
            Self::SshConfiguration { summary } => {
                if summary.keys.len() <= 128 && summary.keys.iter().all(|key| {
                    polar_ssh::DeviceKey::valid_fingerprint(&key.fingerprint)
                        && key.name.chars().count() <= 320 && key.algorithm.chars().count() <= 80
                }) {
                    Ok(())
                } else {
                    Err(ProtocolValidationError::InvalidControlCenterCommand)
                }
            }
            Self::ToolsPrepared {setup} => setup.validate(),
            Self::ToolsLaunched {execution_target_id} => crate::validate_stable_identifier(execution_target_id,"execution target"),
            Self::Tools { tools } => {
                if tools.len()>2 { return Err(ProtocolValidationError::InvalidControlCenterCommand); }
                for tool in tools {
                    crate::validate_stable_identifier(&tool.execution_target_id,"execution target")?;
                    if let Some(endpoint) = &tool.default_local_codex_endpoint {
                        crate::validate_stable_identifier(endpoint, "default local Codex endpoint")?;
                    }
                }
                Ok(())
            }
            Self::History { .. } | Self::HistoryDetail { .. } | Self::RunCatalog { .. } | Self::CreationYolo { .. }
            | Self::SshSetupNoted | Self::SshKeyReleased | Self::SshAuthorizationChanged | Self::EndpointReady | Self::EndpointLoginRequired => Ok(()),
            Self::LaunchContext { directory, .. } | Self::Directory { directory } => {
                crate::validate_stable_identifier(
                    &directory.execution_target_id,
                    "execution target",
                )?;
                let paths = [&directory.home, &directory.path]
                    .into_iter()
                    .chain(directory.parent.iter())
                    .chain(directory.directories.iter());
                let mut bytes = 0;
                for path in paths {
                    if !path.starts_with('/')
                        || path.len() > 4096
                        || path.chars().any(char::is_control)
                    {
                        return Err(ProtocolValidationError::InvalidControlCenterCommand);
                    }
                    bytes += path.len();
                }
                if bytes > 128 * 1024 || directory.directories.len() > 4096 {
                    return Err(ProtocolValidationError::InvalidControlCenterCommand);
                }
                Ok(())
            }
            Self::CodexRestartPreview { preview } => {
                crate::validate_stable_identifier(&preview.execution_target_id, "execution target")?;
                crate::validate_stable_identifier(&preview.confirmation_id, "confirmation")?;
                crate::CodexCommandV1::OpenThread {
                    endpoint_id: preview.endpoint_id.clone(),
                    thread_id: preview.thread_id.clone(),
                    yolo: false,
                    options: Default::default(),
                }.validate()?;
                if !preview.directory.starts_with('/') || preview.directory.len() > 4096
                    || preview.directory.chars().any(char::is_control) {
                    return Err(ProtocolValidationError::InvalidControlCenterCommand);
                }
                if let Some(server) = &preview.server {
                    crate::validate_stable_identifier(&server.confirmation_id, "server confirmation")?;
                    if server.affected_threads.len() > 128 {
                        return Err(ProtocolValidationError::InvalidControlCenterCommand);
                    }
                }
                Ok(())
            }
            Self::EndPreview { preview } => {
                if let Some(session) = &preview.session {
                crate::validate_stable_identifier(
                    &session.execution_target_id,
                    "execution target",
                )?;
                crate::validate_stable_identifier(&session.tmux_session_id, "Session")?;
                } else if preview.codex.is_none() { return Err(ProtocolValidationError::InvalidControlCenterCommand); }
                crate::validate_stable_identifier(&preview.confirmation.id, "confirmation")
            }
        }
    }
}


