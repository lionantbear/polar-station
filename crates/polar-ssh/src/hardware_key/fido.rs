//! Use the same system libfido2 as OpenSSH to read CTAP GetInfo.
//! The library is loaded only when the user chooses a security key.
use crate::HardwareKeyType;
#[cfg(target_os = "linux")]
use std::ffi::{c_char, c_int, c_void, CStr};
use std::io;

#[cfg(target_os = "linux")]
type Handle = *mut c_void;

pub(super) fn openssh_names(kind: HardwareKeyType) -> (&'static str, &'static str, i32) {
    match kind {
        HardwareKeyType::EcdsaSk => ("ecdsa-sk", "sk-ecdsa-sha2-nistp256@openssh.com", -7),
        HardwareKeyType::Ecdsa384Sk => ("ecdsa384-sk", "sk-ecdsa-sha2-nistp384@openssh.com", -35),
        HardwareKeyType::Ed25519Sk => ("ed25519-sk", "sk-ssh-ed25519@openssh.com", -8),
        _ => unreachable!("only security key types use OpenSSH security key generation"),
    }
}

fn matching_types<'a>(
    openssh: &'a str,
    cose: &'a [i32],
) -> impl Iterator<Item = HardwareKeyType> + 'a {
    [
        HardwareKeyType::EcdsaSk,
        HardwareKeyType::Ecdsa384Sk,
        HardwareKeyType::Ed25519Sk,
    ]
    .into_iter()
    .filter(move |&kind| {
        let (_, key, alg) = openssh_names(kind);
        openssh.lines().any(|line| line.trim() == key)
            && (cose.contains(&alg) || (cose.is_empty() && alg == -7))
    })
}

#[cfg(target_os = "linux")]
fn device_types(openssh: &str) -> io::Result<Vec<(HardwareKeyType, Option<String>)>> {
    // SAFETY: All function signatures below follow libfido2's installed C ABI.
    // The library remains loaded and each FIDO object is freed before returning.
    unsafe {
        let lib = libloading::Library::new("libfido2.so.1").map_err(|error| {
            io::Error::other(format!("Cannot load the local FIDO2 library: {error}"))
        })?;
        macro_rules! function {
            ($name:literal, $signature:ty) => {
                *lib.get::<$signature>(concat!($name, "\0").as_bytes())
                    .map_err(|_| {
                        io::Error::other(
                            "The installed FIDO2 library cannot report device capabilities.",
                        )
                    })?
            };
        }
        let init = function!("fido_init", unsafe extern "C" fn(c_int));
        let list_new = function!("fido_dev_info_new", unsafe extern "C" fn(usize) -> Handle);
        let list_free = function!(
            "fido_dev_info_free",
            unsafe extern "C" fn(*mut Handle, usize)
        );
        let manifest = function!(
            "fido_dev_info_manifest",
            unsafe extern "C" fn(Handle, usize, *mut usize) -> c_int
        );
        let list_get = function!(
            "fido_dev_info_ptr",
            unsafe extern "C" fn(Handle, usize) -> Handle
        );
        let path_get = function!(
            "fido_dev_info_path",
            unsafe extern "C" fn(Handle) -> *const c_char
        );
        let device_new = function!("fido_dev_new", unsafe extern "C" fn() -> Handle);
        let device_timeout = function!(
            "fido_dev_set_timeout",
            unsafe extern "C" fn(Handle, c_int) -> c_int
        );
        let device_open = function!(
            "fido_dev_open",
            unsafe extern "C" fn(Handle, *const c_char) -> c_int
        );
        let device_close = function!("fido_dev_close", unsafe extern "C" fn(Handle) -> c_int);
        let device_free = function!("fido_dev_free", unsafe extern "C" fn(*mut Handle));
        let info_new = function!("fido_cbor_info_new", unsafe extern "C" fn() -> Handle);
        let info_free = function!("fido_cbor_info_free", unsafe extern "C" fn(*mut Handle));
        let info_get = function!(
            "fido_dev_get_cbor_info",
            unsafe extern "C" fn(Handle, Handle) -> c_int
        );
        let info_count = function!(
            "fido_cbor_info_algorithm_count",
            unsafe extern "C" fn(Handle) -> usize
        );
        let info_alg = function!(
            "fido_cbor_info_algorithm_cose",
            unsafe extern "C" fn(Handle, usize) -> c_int
        );

        const LIMIT: usize = 8;
        init(0);
        let mut list = list_new(LIMIT);
        if list.is_null() {
            return Err(io::Error::other(
                "Could not allocate the local FIDO2 device list.",
            ));
        }
        let mut count = 0;
        let status = manifest(list, LIMIT, &mut count);
        let mut readable = false;
        let mut types = Vec::new();
        if status == 0 {
            for index in 0..count.min(LIMIT) {
                let item = list_get(list, index);
                if item.is_null() {
                    continue;
                }
                let path = path_get(item);
                if path.is_null() {
                    continue;
                }
                let Ok(path_text) = CStr::from_ptr(path).to_str() else {
                    continue;
                };
                let mut device = device_new();
                if device.is_null() {
                    continue;
                }
                let _ = device_timeout(device, 200);
                if device_open(device, path) == 0 {
                    let mut info = info_new();
                    if !info.is_null() {
                        if info_get(device, info) == 0 {
                            readable = true;
                            let algorithms = (0..info_count(info).min(64))
                                .map(|index| info_alg(info, index))
                                .collect::<Vec<_>>();
                            for kind in matching_types(openssh, &algorithms) {
                                if !types.iter().any(|(existing, _)| *existing == kind) {
                                    types.push((kind, Some(path_text.to_owned())));
                                }
                            }
                        }
                        info_free(&mut info);
                    }
                    let _ = device_close(device);
                }
                device_free(&mut device);
            }
        }
        list_free(&mut list, LIMIT);
        if status != 0 {
            return Err(io::Error::other(
                "Could not enumerate local FIDO2 security keys.",
            ));
        }
        if count == 0 {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "No FIDO2 security key detected. Connect one and recheck.",
            ));
        }
        if !readable {
            return Err(io::Error::other("Could not read the security key. Check that it supports FIDO2 and that this user can access it."));
        }
        Ok(types)
    }
}

use super::{HardwareKeyRequest, HardwareKeySource};
use crate::{AgentKey, AgentSource, DeviceKey};
use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{process::Command, time::timeout};

pub(crate) fn provider() -> io::Result<&'static str> {
    #[cfg(target_os = "linux")]
    {
        Ok("internal")
    }
    #[cfg(target_os = "macos")]
    {
        [
            "/opt/homebrew/opt/openssh-sk-provider/lib/sk-libfido2.dylib",
            "/usr/local/opt/openssh-sk-provider/lib/sk-libfido2.dylib",
        ]
        .into_iter()
        .find(|p| Path::new(p).is_file())
        .ok_or_else(|| {
            io::Error::other(
                "The SSH FIDO2 provider is missing. Install openssh-sk-provider and recheck.",
            )
        })
    }
}

async fn output(tool: &str, args: &[&OsStr]) -> io::Result<String> {
    let output = timeout(
        Duration::from_secs(4),
        Command::new(tool)
            .args(args)
            .env("LC_ALL", "C")
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await??;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "{tool} could not read SSH security key information."
        )));
    }
    String::from_utf8(output.stdout).map_err(io::Error::other)
}

fn token_path(line: &str) -> Option<&str> {
    line.split_once(": vendor=")
        .map(|(path, _)| path)
        .filter(|path| !path.is_empty() && !path.starts_with('-'))
}

fn token_algorithms(info: &str) -> Option<Vec<i32>> {
    // A U2F-only device also produces successful -I output, without GetInfo.
    info.lines()
        .find(|line| line.starts_with("version strings: "))?;
    Some(
        info.lines()
            .find_map(|line| line.strip_prefix("algorithms: "))
            .into_iter()
            .flat_map(|list| list.split(", "))
            .map(|entry| match entry {
                "es256 (public-key)" => -7,
                "es384 (public-key)" => -35,
                "eddsa (public-key)" => -8,
                _ => 0, // An advertised but unsupported type must not trigger the CTAP ES256 default.
            })
            .collect(),
    )
}

async fn tool_device_types(
    tool: &str,
    openssh: &str,
) -> io::Result<Vec<(HardwareKeyType, Option<String>)>> {
    let list = output(tool, &["-L".as_ref()]).await?;
    if list.trim().is_empty() {
        return Err(io::Error::other(
            "No FIDO2 security key detected. Connect one and recheck.",
        ));
    }
    let mut types = Vec::new();
    let mut readable = false;
    for path in list.lines().filter_map(token_path).take(8) {
        let Ok(info) = output(tool, &["-I".as_ref(), path.as_ref()]).await else {
            continue;
        };
        if let Some(algorithms) = token_algorithms(&info) {
            readable = true;
            for kind in matching_types(openssh, &algorithms) {
                if !types.iter().any(|(existing, _)| *existing == kind) {
                    types.push((kind, Some(path.to_owned())));
                }
            }
        }
    }
    if !readable {
        return Err(io::Error::other("Could not read the security key. Check that it supports FIDO2 and that this user can access it."));
    }
    Ok(types)
}

async fn probe_devices(openssh: String) -> io::Result<Vec<(HardwareKeyType, Option<String>)>> {
    let result = tool_device_types("fido2-token", &openssh).await;
    if !matches!(&result, Err(error) if error.kind() == io::ErrorKind::NotFound) {
        return result;
    }
    #[cfg(target_os = "linux")]
    return tokio::task::spawn_blocking(move || device_types(&openssh))
        .await
        .map_err(io::Error::other)?;
    #[cfg(target_os = "macos")]
    {
        let tool = [
            "/opt/homebrew/bin/fido2-token",
            "/usr/local/bin/fido2-token",
        ]
        .into_iter()
        .find(|tool| Path::new(tool).is_file())
        .ok_or_else(|| {
            io::Error::other("Install libfido2 to provide fido2-token, then recheck.")
        })?;
        tool_device_types(tool, &openssh).await
    }
}

async fn available() -> io::Result<Vec<(HardwareKeyType, Option<String>)>> {
    provider()?;
    let openssh = output("ssh", &["-Q".as_ref(), "key".as_ref()]).await?;
    let types = timeout(Duration::from_secs(4), probe_devices(openssh)).await??;
    if types.is_empty() {
        return Err(io::Error::other(
            "The security key and OpenSSH have no supported key type in common.",
        ));
    }
    Ok(types)
}

pub(super) async fn supported() -> io::Result<Vec<HardwareKeyType>> {
    Ok(available()
        .await?
        .into_iter()
        .map(|(kind, _)| kind)
        .collect())
}

fn directory() -> io::Result<PathBuf> {
    std::env::home_dir()
        .map(|home| home.join(".ssh/polar-station-fido"))
        .ok_or_else(|| io::Error::other("Cannot locate the local home folder."))
}

pub(super) async fn prepare(request: &HardwareKeyRequest) -> io::Result<String> {
    if !request.valid_name() {
        return Err(io::Error::other(HardwareKeyRequest::NAME_GUIDANCE));
    }
    let device = available()
        .await?
        .into_iter()
        .find(|(kind, _)| *kind == request.kind)
        .and_then(|(_, device)| device)
        .ok_or_else(|| {
            io::Error::other(
                "The selected security key is no longer available. Recheck its capabilities.",
            )
        })?;
    let args = [
        request.name.trim(),
        openssh_names(request.kind).0,
        &device,
        provider()?,
    ]
    .map(crate::quote_posix)
    .join(" ");
    Ok(format!(
        "set -- {args}\n{}",
        include_str!("../setup/create-fido-key.sh")
    ))
}

async fn read_handle(path: &Path) -> io::Result<AgentKey> {
    let meta = tokio::fs::symlink_metadata(path).await?;
    if !meta.is_file() || meta.len() > 64 * 1024 {
        return Err(io::Error::other("Invalid SSH security key handle file."));
    }
    let comment = path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let pem = tokio::fs::read(path).await?;
    if let Ok(handle) = ssh_key::PrivateKey::from_openssh(&pem) {
        let public = handle.public_key();
        if matches!(
            public.algorithm(),
            ssh_key::Algorithm::SkEcdsaSha2NistP256 | ssh_key::Algorithm::SkEd25519
        ) {
            let identity = DeviceKey {
                source: AgentSource::Fido2,
                fingerprint: public.fingerprint(ssh_key::HashAlg::Sha256).to_string(),
                wait_for_unlock: false,
            };
            return Ok(AgentKey {
                identity,
                public_key: public.to_openssh().map_err(io::Error::other)?,
                comment,
            });
        }
        return Err(io::Error::other(
            "This file is not a supported SSH security key handle.",
        ));
    }
    // OpenSSH can support newer SK algorithms than the Rust key decoder.

    let public = output(
        "ssh-keygen",
        &[
            "-y".as_ref(),
            "-P".as_ref(),
            "".as_ref(),
            "-f".as_ref(),
            path.as_os_str(),
        ],
    )
    .await?;
    let public = public.trim();
    let algorithm = public.split_ascii_whitespace().next();
    if !HardwareKeyType::ALL
        .into_iter()
        .filter(|kind| kind.source() == HardwareKeySource::Fido2)
        .any(|kind| Some(openssh_names(kind).1) == algorithm)
    {
        return Err(io::Error::other(
            "This file is not an OpenSSH security key handle.",
        ));
    }
    // Ask OpenSSH for the digest as well: ssh-key 0.6 does not know every SK algorithm.
    let info = output(
        "ssh-keygen",
        &[
            "-lf".as_ref(),
            path.as_os_str(),
            "-E".as_ref(),
            "sha256".as_ref(),
        ],
    )
    .await?;
    let identity = DeviceKey {
        source: AgentSource::Fido2,
        fingerprint: info
            .split_ascii_whitespace()
            .nth(1)
            .unwrap_or_default()
            .into(),
        wait_for_unlock: false,
    };
    if !identity.validate() {
        return Err(io::Error::other("Invalid SSH public key fingerprint."));
    }
    Ok(AgentKey {
        identity,
        public_key: public.into(),
        comment,
    })
}

pub(crate) async fn handles() -> io::Result<Vec<(PathBuf, AgentKey)>> {
    let mut entries = match tokio::fs::read_dir(directory()?).await {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };
    let mut keys = Vec::new();
    while let Some(entry) = entries.next_entry().await? {
        if !entry.file_type().await?.is_file()
            || entry.file_name().as_encoded_bytes().starts_with(b".")
        {
            continue;
        }
        let path = entry.path();
        match read_handle(&path).await {
            Ok(key) => keys.push((path, key)),
            Err(error) => tracing::warn!(%error, "Skipping an unreadable local FIDO2 handle"),
        }
    }
    keys.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(keys)
}

pub(super) async fn created(request: &HardwareKeyRequest) -> io::Result<AgentKey> {
    if !request.valid_name() {
        return Err(io::Error::other(HardwareKeyRequest::NAME_GUIDANCE));
    }
    read_handle(&directory()?.join(request.name.trim())).await
}




