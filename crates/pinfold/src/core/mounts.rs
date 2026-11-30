//! Share admission.

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use super::plan::{MountKind, Plan, guest_path};
use super::profile::{Profile, Share};
use crate::dirs;

/// Reused by project admission, for the project root and each read-only
/// folder.
pub(crate) fn check_paths_outside(
    root: &Path,
    paths: impl IntoIterator<Item = PathBuf>,
    bidirectional: bool,
) -> io::Result<()> {
    // A folder is checked before its box start, which refuses a
    // missing one as `spec` naming it.
    let root = dirs::resolve_host_path(root)?;
    for path in paths {
        if source_beneath(&path, &root)? || (bidirectional && source_beneath(&root, &path)?) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "host-path-in-project: {} {} {}",
                    crate::formatting::terminal_text(&path.to_string_lossy()),
                    if bidirectional {
                        "overlaps"
                    } else {
                        "resolves inside"
                    },
                    crate::formatting::terminal_text(&root.to_string_lossy())
                ),
            ));
        }
    }
    Ok(())
}

/// `extra` names the project's configuration files too.
pub(crate) fn protected_paths(
    profile: Option<&Profile>,
    extra: impl IntoIterator<Item = PathBuf>,
) -> io::Result<BTreeSet<PathBuf>> {
    let config = dirs::config_dir()?;
    let mut paths = vec![
        config.clone(),
        dirs::state_dir()?,
        dirs::cache_dir()?,
        dirs::artifacts_dir()?,
        super::ownership::host_dir()?,
    ];
    // `artifacts/init` and any directory below it may be a symlink
    // resolving elsewhere. Its top always resolves, even as a stray file;
    // the initramfs's own directory then fails with ENOTDIR and is covered
    // by the top. On Linux the init is pinfold's own executable: protecting
    // its directory would refuse a checkout holding a pinfold build.
    #[cfg(target_os = "macos")]
    {
        paths.push(dirs::artifacts_dir()?.join("init"));
        match dirs::resolve_host_path(&super::artifacts::initramfs_dir()?) {
            Ok(path) => paths.push(path),
            Err(error) if error.kind() == io::ErrorKind::NotADirectory => {}
            Err(error) => return Err(error),
        }
    }
    paths.extend(extra);
    if let Some(profile) = profile {
        // Every profile in the chain configures the box.
        for link in profile.links() {
            let dir = config.join("profiles").join(&link.name);
            for file in ["pinfold.toml", "Containerfile", "home", "share"] {
                paths.push(dir.join(file));
            }
            paths.push(dir);
        }
        // A copied share lives in the box's state dir, under the state root.
        if let Some(Share::Directory(path)) = &profile.share {
            paths.push(path.clone());
        }
    }
    paths
        .into_iter()
        .map(|path| dirs::resolve_host_path(&path))
        .collect()
}

/// Runs as the host uid, before credentials, claims or preparation writes.
pub(crate) fn prepare(plan: &mut Plan, profile: Option<&Profile>) -> io::Result<()> {
    let shares = plan
        .mounts
        .iter()
        .any(|mount| mount.kind == MountKind::Share);
    if !shares {
        return Ok(());
    }
    // Resolved strictly: an unusable init refuses here, before maintenance.
    #[cfg(target_os = "macos")]
    let init = Some(dirs::resolve_host_path(&super::artifacts::initramfs_dir()?)?);
    #[cfg(not(target_os = "macos"))]
    let init = None::<PathBuf>;
    let paths = protected_paths(profile, init)?;
    for mount in plan.mounts.iter_mut() {
        mount.guest = guest_path(&mount.guest);
        if mount.kind == MountKind::Share {
            // A trailing `/` would make the lstat below follow a final symlink.
            mount.host = mount.host.components().collect();
            if mount.guest.file_name() == Some(std::ffi::OsStr::new("*")) {
                return Err(invalid(
                    "share destination would be a Git safe.directory pattern",
                ));
            }
            if !fs::symlink_metadata(&mount.host)?.is_dir() {
                return Err(invalid("share source must be a plain directory"));
            }
            mount.host = fs::canonicalize(&mount.host)?;
            check_paths_outside(&mount.host, paths.iter().cloned(), true)?;
        } else {
            mount.host = dirs::resolve_host_path(&mount.host)?;
        }
    }
    // PID 1 would make and follow that destination inside the live share.
    let guests: Vec<_> = plan
        .mounts
        .iter()
        .map(|mount| mount.guest.clone())
        .chain(plan.disks.iter().map(|disk| guest_path(&disk.guest)))
        .collect();
    for share in plan
        .mounts
        .iter()
        .filter(|mount| mount.kind == MountKind::Share)
    {
        if let Some(below) = guests
            .iter()
            .find(|guest| **guest != share.guest && guest.starts_with(&share.guest))
        {
            return Err(invalid(format!(
                "{} lies below the share at {}",
                below.display(),
                share.guest.display()
            )));
        }
    }
    Ok(())
}

// realpath retains alternate-case spellings on some host filesystems.
pub(crate) fn source_beneath(path: &Path, root: &Path) -> io::Result<bool> {
    if path.starts_with(root) {
        return Ok(true);
    }
    let root = match fs::symlink_metadata(root) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    for ancestor in path.ancestors() {
        match fs::symlink_metadata(ancestor) {
            Ok(metadata) if (metadata.dev(), metadata.ino()) == (root.dev(), root.ino()) => {
                return Ok(true);
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(false)
}

fn invalid(detail: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, detail.into())
}
