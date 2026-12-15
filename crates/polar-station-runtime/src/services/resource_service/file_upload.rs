//! Upload a fixed local copy and keep the publication and notification results.

use std::{
    io::{self, Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use polar_ssh::{CreateRemoteFileError, SshCommandExit, SshConnectionLease};
use polar_station_resources::{
    suggested_upload_name, RemoteFileLocation, UploadReview, UploadStatus,
};
use polar_station_store_sqlite::{DownloadCodexSession, FileUploadRecord, SqliteFileUploads};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{file_download, ResourceService, SshConnectionManager, TargetRegistry};

#[cfg(feature = "codex-control")]
pub(super) type NotificationControl = Arc<crate::services::codex_control::CodexControlService>;
#[cfg(not(feature = "codex-control"))]
pub(super) type NotificationControl = Arc<()>;

const UNAVAILABLE: &str = "Upload history is unavailable.";
const MISSING: &str = "The upload no longer exists.";

#[derive(Serialize, Deserialize)]
struct Session {
    owner_host_id: String,
    endpoint_id: String,
    session_id: String,
}

impl From<DownloadCodexSession> for Session {
    fn from(value: DownloadCodexSession) -> Self {
        Self {
            owner_host_id: value.owner_host_id,
            endpoint_id: value.endpoint_id,
            session_id: value.session_id,
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Source {
    snapshot: PathBuf,
    sha256: Option<[u8; 32]>,
    directory: RemoteFileLocation,
    account: String,
    system_identity: Option<String>,
    session: Option<Session>,
}

#[derive(Serialize, Deserialize)]
struct Confirmation {
    destination: RemoteFileLocation,
    notification: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    notification_intent: Option<String>,
}

struct UploadJob {
    store: SqliteFileUploads,
    registry: TargetRegistry,
    ssh: SshConnectionManager,
    transfer: super::file_transfer::Transfer,
}

impl ResourceService {
    pub(super) async fn prepare_download_upload(
        &self,
        download_id: String,
    ) -> Result<UploadReview, String> {
        let history = self.downloads.as_ref().ok_or(UNAVAILABLE)?.history.clone();
        let record = tokio::task::spawn_blocking(move || history.get(&download_id))
            .await
            .map_err(|_| UNAVAILABLE)?
            .map_err(|_| UNAVAILABLE)?
            .ok_or("The download no longer exists.")?;
        let directory = RemoteFileLocation {
            target_id: record.target_id,
            path: Path::new(&record.remote_path)
                .parent()
                .and_then(Path::to_str)
                .ok_or("The saved remote directory is invalid.")?
                .into(),
        };
        self.prepare_upload(
            record.local_path,
            directory,
            record.account,
            record.system_identity,
            record.codex_session.map(|session| (Session::from(session), record.remote_path)),
        )
        .await
    }

    pub(super) async fn prepare_local_upload(
        &self,
        path: String,
        directory: RemoteFileLocation,
    ) -> Result<UploadReview, String> {
        let target = self
            .target_registry
            .as_ref()
            .and_then(|registry| registry.get(&directory.target_id))
            .ok_or("The original SSH host is unavailable.")?;
        let ssh = self.candidate_ssh.as_ref().ok_or("SSH is unavailable.")?;
        let lease = target
            .resource_ssh_lease(ssh)
            .await
            .map_err(|_| "The SSH host could not connect.")?
            .ok_or("Choose an SSH host.")?;
        let identity = ssh
            .execution_identity(&lease)
            .await
            .map_err(|_| "Could not verify the SSH account.")?;
        self.prepare_upload(
            path,
            directory,
            identity.username,
            identity
                .system
                .map(|(kind, digest)| format!("{kind}:{digest}")),
            None,
        )
        .await
    }

    async fn prepare_upload(
        &self,
        local_path: String,
        directory: RemoteFileLocation,
        account: String,
        system_identity: Option<String>,
        origin: Option<(Session, String)>,
    ) -> Result<UploadReview, String> {
        let downloads = self.downloads.as_ref().ok_or(UNAVAILABLE)?;
        let root = downloads.upload_root.clone();
        let store = downloads.uploads.clone();
        let id = polar_identity::generation::new_uuid_v7().to_string();
        tokio::task::spawn_blocking(move || {
            let basename = Path::new(&local_path).file_name().and_then(|name| name.to_str())
                .ok_or("The local file name is invalid.")?;
            polar_station_resources::validate_file_name(basename)?;
            let folder = file_download::directory(&root)
                .map_err(|_| "Could not create a private upload folder.")?;
            let snapshot = folder.path().join("snapshot");
            let digest = snapshot_file(Path::new(&local_path), &snapshot)
                .map_err(|_| "Could not read the local file. Choose a regular file.")?;
            let filename = suggested_upload_name(basename, &digest);
            let review = UploadReview::new(
                id.clone(), directory.clone(), filename,
                origin.as_ref().map(|(session, path)| (session.session_id.clone(), path.as_str())),
            );
            let session = origin.map(|(session, _)| session);
            let source = Source { snapshot, sha256: Some(digest), directory, account, system_identity, session };
            store.prepare(&id, serde_json::to_string(&source).map_err(|_| UNAVAILABLE)?)
                .map_err(|_| UNAVAILABLE)?;
            let _ = folder.keep();
            Ok(review)
        }).await.map_err(|_| UNAVAILABLE)?.map_err(str::to_owned)
    }

    pub(super) async fn cancel_upload(&self, id: String) -> Result<(), String> {
        let store = self.upload_store()?;
        tokio::task::spawn_blocking(move || {
            let (source, _) = lookup(&store, &id)?;
            if store.cancel(&id).map_err(|_| UNAVAILABLE)? {
                remove_snapshot(&source.snapshot);
            }
            Ok::<_, &'static str>(())
        })
        .await
        .map_err(|_| UNAVAILABLE)?
        .map_err(str::to_owned)
    }

    pub(super) async fn confirm_upload(
        &self,
        id: String,
        filename: String,
        notification: Option<String>,
        codex: Option<NotificationControl>,
        wait: bool,
    ) -> Result<UploadStatus, String> {
        let store = self.upload_store()?;
        let registry = self
            .target_registry
            .clone()
            .ok_or("The original SSH host is unavailable.")?;
        let ssh = self.candidate_ssh.clone().ok_or("SSH is unavailable.")?;
        let (source, record) = lookup(&store, &id)?;
        if record.phase != "prepared" {
            return status(&record).map_err(str::to_owned);
        }
        if notification.is_some() && source.session.is_none() {
            return Err("This file has no original Codex session.".into());
        }
        let confirmation = Confirmation {
            destination: source.directory.child(&filename)?,
            notification,
            notification_intent: None,
        };
        let transfer = self.downloads.as_ref().ok_or(UNAVAILABLE)?.transfers.begin(id.clone())?;
        let job = UploadJob { store: store.clone(), registry, ssh, transfer };
        if !store
            .claim(
                &id,
                serde_json::to_string(&confirmation).map_err(|_| UNAVAILABLE)?,
            )
            .map_err(|_| UNAVAILABLE)?
        {
            return self.upload_status(id).await;
        }
        let result = UploadStatus {
            id: id.clone(),
            phase: "uploading".into(),
            notification: None,
            rejected_intent: None,
            message: None,
            destination: confirmation.destination.clone(),
        };
        let task = tokio::spawn(job.run(id, source, confirmation, codex));
        if wait {
            task.await.map_err(|_| UNAVAILABLE)?;
            return status(&store.get(&result.id).map_err(|_| UNAVAILABLE)?.ok_or(MISSING)?)
                .map_err(str::to_owned);
        }
        Ok(result)
    }

    pub(super) async fn upload_status(&self, id: String) -> Result<UploadStatus, String> {
        let store = self.upload_store()?;
        let record = tokio::task::spawn_blocking(move || store.get(&id))
            .await
            .map_err(|_| UNAVAILABLE)?
            .map_err(|_| UNAVAILABLE)?
            .ok_or(MISSING)?;
        let mut upload = status(&record)?;
        if upload.phase == "unknown" {
            let source = serde_json::from_str(&record.source).map_err(|_| UNAVAILABLE)?;
            upload.message = Some(self.check_upload(&source, &upload.destination).await.into());
        }
        Ok(upload)
    }

    async fn check_upload(
        &self,
        source: &Source,
        destination: &RemoteFileLocation,
    ) -> &'static str {
        let Some(expected) = source.sha256 else {
            return "This older upload has no saved checksum. Check the remote folder.";
        };
        let (Some(registry), Some(ssh)) = (&self.target_registry, &self.candidate_ssh) else {
            return "The original SSH host is unavailable.";
        };
        let lease = match verified_lease(registry, ssh, source, destination).await {
            Ok(lease) => lease,
            Err(message) => return message,
        };
        let command = checksum_command(&destination.path);
        let Ok(output) = ssh
            .exec(&lease, &command, Duration::from_secs(20), 512)
            .await
        else {
            return CHECK_FAILED;
        };
        if ssh.validate(&lease).await.is_err() {
            return CHECK_FAILED;
        }
        match output.exit {
            SshCommandExit::Code(0) => compare_checksum(&expected, &output.stdout),
            SshCommandExit::Code(2) => "The remote file was not found or is inaccessible.",
            SshCommandExit::Code(3) => {
                "Choose a regular file. Links and special files cannot be checked."
            }
            _ => CHECK_FAILED,
        }
    }

    pub(super) async fn retry_upload_notification(
        &self,
        id: String,
        rejected_intent: Option<String>,
        codex: Option<NotificationControl>,
    ) -> Result<UploadStatus, String> {
        let store = self.upload_store()?;
        if let Some(control) = codex.as_deref() {
            #[cfg(feature = "codex-control")]
            notification::retry(&store, &id, rejected_intent.as_deref(), control).await?;
            #[cfg(not(feature = "codex-control"))]
            let _ = (control, store, rejected_intent);
        }
        self.upload_status(id).await
    }

    fn upload_store(&self) -> Result<SqliteFileUploads, &'static str> {
        Ok(self.downloads.as_ref().ok_or(UNAVAILABLE)?.uploads.clone())
    }
}

const CHECK_FAILED: &str = "Could not verify the remote file. Check the connection and try again.";

// Hash stdin so unusual filenames never appear in checksum output.
fn checksum_command(path: &str) -> String {
    const SCRIPT: &str = r#"
[ ! -L "$1" ] || exit 3
[ -e "$1" ] || exit 2
[ -f "$1" ] || exit 3
if command -v sha256sum >/dev/null 2>&1; then
    sum=$(sha256sum < "$1") || exit 1
else
    sum=$(shasum -a 256 < "$1") || exit 1
fi
printf '%s' "${sum%% *}"
"#;
    format!(
        "sh -c {} sh {}",
        polar_ssh::quote_posix(SCRIPT),
        polar_ssh::quote_posix(path)
    )
}

fn compare_checksum(expected: &[u8; 32], actual: &[u8]) -> &'static str {
    if actual.len() != 64 || !actual.iter().all(u8::is_ascii_hexdigit) {
        return CHECK_FAILED;
    }
    let digest = sha2::digest::Output::<Sha256>::from(*expected);
    if actual.eq_ignore_ascii_case(format!("{digest:x}").as_bytes()) {
        "Remote content matches this upload. No delivery receipt was received."
    } else {
        "Remote content differs from this upload. Nothing was overwritten."
    }
}

async fn verified_lease(
    registry: &TargetRegistry,
    ssh: &SshConnectionManager,
    source: &Source,
    destination: &RemoteFileLocation,
) -> Result<SshConnectionLease, &'static str> {
    destination.validate()?;
    if destination.target_id != source.directory.target_id {
        return Err("The upload destination changed.");
    }
    let unavailable = || "The original SSH host is unavailable.";
    let target = registry
        .get(&destination.target_id)
        .ok_or_else(unavailable)?;
    let revision = target.configuration_revision();
    let lease = target
        .resource_ssh_lease(ssh)
        .await
        .map_err(|_| unavailable())?
        .ok_or_else(unavailable)?;
    let account = ssh
        .execution_identity(&lease)
        .await
        .map_err(|_| unavailable())?;
    let system = account
        .system
        .map(|(kind, digest)| format!("{kind}:{digest}"));
    if account.username != source.account
        || source
            .system_identity
            .as_ref()
            .is_some_and(|saved| system.as_ref() != Some(saved))
    {
        return Err("The SSH host or account differs from the original download.");
    }
    if registry
        .get(&destination.target_id)
        .map(|target| target.configuration_revision())
        != Some(revision)
    {
        return Err("The SSH host changed during verification. Open Upload again.");
    }
    Ok(lease)
}

impl UploadJob {
    async fn run(
        mut self,
        id: String,
        source: Source,
        confirmation: Confirmation,
        codex: Option<NotificationControl>,
    ) {
        let (phase, message) = match self.publish(&id, &source, &confirmation.destination).await {
            Ok(()) => ("published", None),
            Err((phase, message)) => (phase, Some(message.into())),
        };
        if let Err(error) = self.store.finish(
            &id,
            phase,
            phase == "published" && confirmation.notification.is_some(),
            message,
        ) {
            tracing::error!(%error, upload_id = id, "Could not record Station upload outcome");
            return;
        }
        remove_snapshot(&source.snapshot);
        #[cfg(feature = "codex-control")]
        if phase == "published" && confirmation.notification.is_some() {
            if let Some(control) = codex.as_deref() {
                if let Err(error) = notification::send_initial(&self.store, &id, control).await {
                    tracing::error!(%error, upload_id = id, "Could not record Station upload notification");
                }
            }
        }
        #[cfg(not(feature = "codex-control"))]
        let _ = codex;
    }

    async fn publish(
        &mut self,
        id: &str,
        source: &Source,
        destination: &RemoteFileLocation,
    ) -> Result<(), (&'static str, &'static str)> {
        let rejected = |message| ("rejected", message);
        let prepare = async {
            let snapshot = tokio::fs::File::open(&source.snapshot)
                .await.map_err(|_| rejected("The saved upload copy could not be opened."))?;
            let lease = verified_lease(&self.registry, &self.ssh, source, destination)
                .await.map_err(rejected)?;
            let staging = source.directory.child(&format!(".polar-upload-{id}")).map_err(rejected)?;
            let sftp = self.ssh.open_sftp(&lease).await
                .map_err(|_| rejected("Could not open a file channel on the original SSH host."))?;
            Ok::<_, (&'static str, &'static str)>((snapshot, staging, sftp))
        };
        let (mut snapshot, staging, sftp) = tokio::select! {
            biased;
            _ = &mut self.transfer.cancel => return Err(rejected("Upload cancelled.")),
            result = prepare => result?,
        };
        let result = tokio::time::timeout(
            Duration::from_secs(15 * 60),
            sftp.publish_cancellable(&staging.path, &destination.path, &mut snapshot, &mut self.transfer.cancel),
        )
        .await
        .unwrap_or_else(|_| {
            Err(CreateRemoteFileError::OutcomeUnknown(io::Error::new(
                io::ErrorKind::TimedOut,
                "upload exceeded its time limit",
            )))
        });
        let _ = sftp.close().await;
        result.map(|_| ()).map_err(|error| match error {
            CreateRemoteFileError::Rejected(error) if error.kind() == io::ErrorKind::Interrupted => {
                rejected("Upload cancelled.")
            }
            CreateRemoteFileError::Rejected(error) if error.kind() == io::ErrorKind::TimedOut => {
                rejected("Upload stalled before publication. No new file was published.")
            }
            CreateRemoteFileError::Rejected(error) if error.kind() == io::ErrorKind::BrokenPipe => {
                rejected("The connection closed before publication. No new file was published.")
            }
            CreateRemoteFileError::Rejected(error) => {
                tracing::debug!(%error, upload_id = id, "Station upload rejected by SFTP");
                rejected("The server refused the upload. Check the directory, permissions, and whether that name already exists.")
            }
            CreateRemoteFileError::OutcomeUnknown(error) => {
                tracing::debug!(%error, upload_id = id, "Station upload lost its SFTP confirmation");
                ("unknown", "The server did not confirm the upload. Check the remote directory before trying again.")
            }
        })
    }
}

#[cfg(feature = "codex-control")]
mod notification;

fn lookup(store: &SqliteFileUploads, id: &str) -> Result<(Source, FileUploadRecord), &'static str> {
    let record = store.get(id).map_err(|_| UNAVAILABLE)?.ok_or(MISSING)?;
    let source = serde_json::from_str(&record.source).map_err(|_| UNAVAILABLE)?;
    Ok((source, record))
}

fn confirmation(record: &FileUploadRecord) -> Result<Confirmation, &'static str> {
    serde_json::from_str(
        record
            .confirmation
            .as_deref()
            .ok_or("The upload has not been submitted.")?,
    )
    .map_err(|_| UNAVAILABLE)
}

pub(super) fn status(record: &FileUploadRecord) -> Result<UploadStatus, &'static str> {
    let saved = confirmation(record)?;
    Ok(UploadStatus {
        id: record.id.clone(),
        rejected_intent: (record.notification.as_deref() == Some("rejected"))
            .then(|| saved.notification_intent.unwrap_or_else(|| record.id.clone())),
        phase: record.phase.clone(),
        notification: record.notification.clone(),
        message: record.message.clone(),
        destination: saved.destination,
    })
}

fn snapshot_file(source: &Path, target: &Path) -> io::Result<[u8; 32]> {
    let mut input = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(source)?;
    if !input.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a regular file",
        ));
    }
    let mut output = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(target)?;
    let mut digest = Sha256::new();
    let mut buffer = vec![0; 64 * 1024];
    loop {
        let size = input.read(&mut buffer)?;
        if size == 0 {
            break;
        }
        digest.update(&buffer[..size]);
        output.write_all(&buffer[..size])?;
    }
    output.sync_all()?;
    Ok(digest.finalize().into())
}

fn remove_snapshot(path: &Path) {
    let _ = std::fs::remove_file(path);
    if let Some(folder) = path.parent() {
        let _ = std::fs::remove_dir(folder);
    }
}


