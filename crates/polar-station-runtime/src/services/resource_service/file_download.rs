//! Materialize remote files through the existing verified host connection.

use std::{
    io,
    os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    pin::Pin,
    task::{Context, Poll},
};

use polar_station_resources::{FileOpenFailure, FileOpenStage, ResolvedFile};
use polar_station_store_sqlite::{
    read_document, write_document, DownloadCodexSession, FileDownloadRecord, HostDocument,
    SqliteFileDownloads, SqliteFileUploads,
};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWrite;

use super::{HostDatabase, ResourceService};

pub(super) struct Downloads {
    pub(super) upload_root: PathBuf,
    pub(super) uploads: SqliteFileUploads,
    pub(super) history: SqliteFileDownloads,
    pub(super) transfers: super::file_transfer::Transfers,
    pub(super) database: HostDatabase,
}

impl Downloads {
    pub(super) fn new(database: HostDatabase) -> Option<Self> {
        let root = database.path().parent()?.join("uploads");
        root.is_absolute().then(|| Self {
            upload_root: root,
            uploads: SqliteFileUploads::new(database.clone()),
            transfers: Default::default(),
            database: database.clone(),
            history: SqliteFileDownloads::new(database),
        })
    }
}

fn resolve_directory(custom: Option<String>) -> io::Result<(String, bool)> {
    if let Some(path) = custom {
        if !Path::new(&path).is_absolute() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        return Ok((path, true));
    }
    let base = dirs::download_dir()
        .or_else(|| dirs::home_dir().map(|home| home.join("Downloads")))
        .filter(|dir| dir.is_absolute())
        .ok_or(io::ErrorKind::NotFound)?;
    let path = base
        .join("Polar Station")
        .into_os_string()
        .into_string()
        .map_err(|_| io::ErrorKind::InvalidData)?;
    Ok((path, false))
}

pub(super) fn download_directory(database: &HostDatabase) -> io::Result<(String, bool)> {
    let bytes = database
        .runtime()
        .map_err(io::Error::other)?
        .read_blocking(|db| read_document(db, HostDocument::FileDownloadDirectory))
        .map_err(io::Error::other)?;
    resolve_directory(serde_json::from_slice(bytes.as_deref().unwrap_or(b"null"))?)
}

fn default_destination(database: &HostDatabase, filename: &Path) -> io::Result<PathBuf> {
    let (folder, custom) = download_directory(database)?;
    if !custom {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&folder)?;
    }
    Ok(Path::new(&folder).join(filename))
}

// Let the filesystem decide collisions, including simultaneous transfers and symlinks.
fn publish(
    mut staged: tempfile::NamedTempFile,
    path: PathBuf,
    automatic: bool,
) -> io::Result<PathBuf> {
    let mut candidate = path.clone();
    for number in 2usize.. {
        match staged.persist_noclobber(&candidate) {
            Ok(_) => return Ok(candidate),
            Err(error) if automatic && error.error.kind() == io::ErrorKind::AlreadyExists => {
                staged = error.file;
                let mut name = path
                    .file_stem()
                    .ok_or(io::ErrorKind::InvalidInput)?
                    .to_os_string();
                name.push(format!(" ({number})"));
                if let Some(extension) = path.extension() {
                    name.push(".");
                    name.push(extension);
                }
                candidate = path.with_file_name(name);
            }
            Err(error) => return Err(error.error),
        }
    }
    unreachable!()
}

pub(super) fn directory(root: &Path) -> io::Result<tempfile::TempDir> {
    let mut builder = std::fs::DirBuilder::new();
    builder.mode(0o700);
    match builder.create(root) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    let metadata = std::fs::symlink_metadata(root)?;
    // SAFETY: geteuid has no preconditions.
    if !metadata.is_dir()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.permissions().mode() & 0o077 != 0
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "The download directory is not private",
        ));
    }
    tempfile::tempdir_in(root)
}

impl ResourceService {
    pub(super) async fn set_download_directory(
        &self,
        path: Option<String>,
    ) -> Result<polar_station_protocol::FileBrowserResultV1, String> {
        let db = self
            .downloads
            .as_ref()
            .ok_or("Download settings unavailable.")?
            .database
            .clone();
        tokio::task::spawn_blocking(move || {
            if let Some(folder) = &path {
                tempfile::NamedTempFile::new_in(folder).map_err(|_| {
                    "Cannot write to this folder. Choose a different download folder."
                })?;
            }
            let payload = serde_json::to_vec(&path).map_err(|_| "Invalid folder.")?;
            let (download_directory, custom_directory) =
                resolve_directory(path).map_err(|_| "Cannot find the download folder.")?;
            db.runtime()
                .map_err(|_| "Download settings unavailable.")?
                .write_blocking(move |db| {
                    write_document(db, HostDocument::FileDownloadDirectory, &payload)
                })
                .map_err(|_| "Could not save the download folder.")?;
            Ok::<_, String>(
                polar_station_protocol::FileBrowserResultV1::DownloadDirectory {
                    download_directory,
                    custom_directory,
                },
            )
        })
        .await
        .map_err(|_| "Could not save the download folder.")?
    }

    pub(super) async fn download_file(
        &self,
        resolved: &ResolvedFile,
        codex_session: Option<DownloadCodexSession>,
    ) -> Result<FileDownloadRecord, FileOpenFailure> {
        self.download_copy(resolved, codex_session, None, None)
            .await
    }

    pub(super) async fn download_copy(
        &self,
        resolved: &ResolvedFile,
        codex_session: Option<DownloadCodexSession>,
        transfer_id: Option<String>,
        save_to: Option<String>,
    ) -> Result<FileDownloadRecord, FileOpenFailure> {
        let failure = |code, message| FileOpenFailure::new(FileOpenStage::Access, code, message);
        let unavailable = || {
            failure(
                "download_source_unavailable",
                "The original SSH host is unavailable.",
            )
        };
        let local_failure = || {
            failure(
                "download_local_write_failed",
                "Polar Station could not save the local copy.",
            )
        };
        let transfer_failure = |error: io::Error| match error.kind() {
            io::ErrorKind::ConnectionRefused => failure(
                "download_channel_refused",
                "The server declined the SSH channel request. The download did not start.",
            ),
            io::ErrorKind::ConnectionAborted | io::ErrorKind::ConnectionReset | io::ErrorKind::NotConnected => failure(
                "download_disconnected",
                "The source connection closed before the download completed.",
            ),
            io::ErrorKind::NotFound => failure(
                "download_remote_file_missing",
                "The remote file is no longer available.",
            ),
            io::ErrorKind::PermissionDenied => failure(
                "download_remote_file_denied",
                "The remote account cannot read this file.",
            ),
            io::ErrorKind::TimedOut => failure("download_timed_out", "File download timed out."),
            _ => failure(
                "download_failed",
                "The remote file could not be downloaded. Check the connection and try again.",
            ),
        };

        let downloads = self.downloads.as_ref().ok_or_else(local_failure)?;
        let id = polar_identity::generation::new_uuid_v7().to_string();
        let mut transfer = downloads
            .transfers
            .begin(transfer_id.unwrap_or_else(|| id.clone()))
            .map_err(|msg| failure("download_busy", msg))?;
        let cancelled = || failure("download_cancelled", "Download cancelled.");
        let copy = async {
            let target_id = &resolved.source.origin.execution_target_id;
            let target = self
                .target_registry
                .as_ref()
                .and_then(|registry| registry.get(target_id))
                .ok_or_else(unavailable)?;
            let manager = self.candidate_ssh.as_ref().ok_or_else(unavailable)?;
            let gate = target.operation_gate();
            let _guard = gate.read().await;
            self.check_resolved_file(resolved)?;
            let lease = target
                .resource_ssh_lease(manager)
                .await
                .map_err(|_| unavailable())?
                .ok_or_else(unavailable)?;
            drop(_guard);
            let account = manager
                .execution_identity(&lease)
                .await
                .map_err(|error| match error.kind() {
                    io::ErrorKind::PermissionDenied => failure(
                        "download_identity_denied",
                        "The server denied the account check before download.",
                    ),
                    _ => transfer_failure(error),
                })?;

            let filename = Path::new(&resolved.reference.path)
                .file_name()
                .ok_or_else(|| {
                    failure(
                        "download_name_invalid",
                        "The remote file has no valid file name.",
                    )
                })?;
            let database = downloads.database.clone();
            let filename = PathBuf::from(filename);
            let automatic = save_to.is_none();
            let (path, staged_file, file) = tokio::task::spawn_blocking(move || {
                let path = match save_to {
                    Some(path) => PathBuf::from(path),
                    None => default_destination(&database, &filename)?,
                };
                let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
                let staged_file = tempfile::NamedTempFile::new_in(parent)?;
                let file = staged_file.reopen()?;
                Ok::<_, io::Error>((path, staged_file, file))
            })
            .await
            .map_err(|_| local_failure())?
            .map_err(|_| if automatic {
                failure("download_folder_unavailable", "Cannot save to the download folder. Choose a writable folder in File Browser → Download History.")
            } else { local_failure() })?;
            let local_path = path.to_str().ok_or_else(local_failure)?.to_owned();
            let mut writer = DownloadWriter {
                file: tokio::fs::File::from_std(file),
                digest: Sha256::new(),
            };

            let sftp = manager.open_sftp(&lease).await.map_err(transfer_failure)?;
            let size_bytes = sftp
                .download(&resolved.reference.path, &mut writer)
                .await
                .map_err(transfer_failure)?;
            writer.file.sync_all().await.map_err(|_| local_failure())?;
            let sha256 = writer.digest.finalize().into();
            drop(writer.file);
            sftp.close().await.map_err(transfer_failure)?;
            self.check_resolved_file(resolved)?;

            let record = FileDownloadRecord {
                download_id: id,
                created_unix_ms: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis()
                    .try_into()
                    .unwrap_or(i64::MAX),
                target_id: target_id.clone(),
                account: account.username,
                system_identity: account
                    .system
                    .map(|(kind, digest)| format!("{kind}:{digest}")),
                remote_path: resolved.reference.path.clone(),
                local_path: local_path.clone(),
                size_bytes: i64::try_from(size_bytes).map_err(|_| local_failure())?,
                sha256,
                codex_session,
            };
            Ok::<_, FileOpenFailure>((automatic, path, staged_file, record))
        };
        let (automatic, path, staged_file, mut record) = tokio::select! {
            biased;
            _ = &mut transfer.cancel => return Err(cancelled()),
            result = tokio::time::timeout(std::time::Duration::from_secs(15*60),copy) => {
                result.map_err(|_| failure("download_timed_out","File download timed out."))??
            }
        };
        transfer.cancel.close();
        if transfer.cancel.try_recv().is_ok() {
            return Err(cancelled());
        }
        let history = downloads.history.clone();
        let saved = tokio::task::spawn_blocking(move || {
            let path = publish(staged_file, path, automatic).map_err(|e| e.kind())?;
            record.local_path = path.to_str().ok_or(io::ErrorKind::InvalidData)?.to_owned();
            std::fs::File::open(path.parent().unwrap())
                .and_then(|dir| dir.sync_all())
                .map_err(|e| e.kind())?;
            history
                .record(record.clone())
                .map_err(|_| io::ErrorKind::Other)?;
            Ok::<_, io::ErrorKind>(record)
        })
        .await;
        match saved {
            Ok(Ok(record)) => Ok(record),
            Ok(Err(io::ErrorKind::AlreadyExists)) => Err(failure(
                "download_exists",
                "A file already exists there. Choose a different name.",
            )),
            _ => Err(local_failure()),
        }
    }
}

struct DownloadWriter {
    file: tokio::fs::File,
    digest: Sha256,
}

impl AsyncWrite for DownloadWriter {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        match Pin::new(&mut self.file).poll_write(cx, bytes) {
            Poll::Ready(Ok(count)) => {
                self.digest.update(&bytes[..count]);
                Poll::Ready(Ok(count))
            }
            result => result,
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.file).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.file).poll_shutdown(cx)
    }
}


