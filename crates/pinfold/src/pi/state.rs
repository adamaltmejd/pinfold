//! Per-project state: the state file and the names of the project's disks.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::core::{now, sha256_hex};
use crate::dirs;
use crate::formatting::terminal_text;

/// What `state.json` records for Maintenance: the checkout to check and the
/// last run to age.
#[derive(Serialize, Deserialize)]
struct StateFile {
    /// The canonical project root.
    root: PathBuf,
    /// Seconds since the epoch.
    last_run: u64,
}

/// `$HOME` in a pi box: the home disk's guest path.
pub const HOME: &str = "/home/pinfold";

/// The project disk's guest path.
pub const WORK: &str = "/work";

/// Where the project's files appear in the box: a share at its canonical
/// host root, a disk project at `/work/<name>`.
pub fn guest_root(mount: crate::pi::config::ProjectMount, root: &Path) -> PathBuf {
    match mount {
        crate::pi::config::ProjectMount::Share => root.to_path_buf(),
        crate::pi::config::ProjectMount::Disk => Path::new(WORK).join(project_name(root)),
    }
}
/// Record this run in the project's `state.json`. `root` is canonical.
pub fn record_run(root: &Path) -> io::Result<()> {
    let dir = project_state(&project_id(root))?;
    fs::create_dir_all(&dir)?;
    let state = StateFile {
        root: root.to_path_buf(),
        last_run: now(),
    };
    let json = serde_json::to_vec(&state).map_err(io::Error::other)?;
    fs::write(dir.join("state.json"), json)
}

/// The home step's record: the step's hash and the identity of the home
/// disk it ran on, so a disk created later has no record.
#[derive(Serialize, Deserialize, PartialEq)]
struct HomeRecord {
    hash: String,
    disk: (u64, u64, i128),
}

/// The project's state directory.
fn project_state(id: &str) -> io::Result<PathBuf> {
    Ok(dirs::state_dir()?.join("projects").join(id))
}

fn home_record_path(id: &str) -> io::Result<PathBuf> {
    Ok(project_state(id)?.join("home.json"))
}

/// The home disk's file identity: device, inode and birth time in
/// nanoseconds. `None` when the disk is missing or its birth time unknown.
fn home_disk_identity(id: &str) -> io::Result<Option<(u64, u64, i128)>> {
    let [home, _] = disk_names(id);
    let path = crate::core::runtime::disk_path(&home)?;
    birth(&path)
}

#[cfg(target_os = "macos")]
fn birth(path: &Path) -> io::Result<Option<(u64, u64, i128)>> {
    use std::os::unix::fs::MetadataExt;
    let metadata = match fs::metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        metadata => metadata?,
    };
    let born = metadata.created()?.duration_since(std::time::UNIX_EPOCH);
    Ok(born
        .ok()
        .map(|born| (metadata.dev(), metadata.ino(), born.as_nanos() as i128)))
}

// std reads birth time through statx only on glibc.
#[cfg(target_os = "linux")]
fn birth(path: &Path) -> io::Result<Option<(u64, u64, i128)>> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    let mut stat = std::mem::MaybeUninit::<nix::libc::statx>::uninit();
    // SAFETY: `path` is NUL-terminated and `stat` is written on success.
    let result = unsafe {
        nix::libc::statx(
            nix::libc::AT_FDCWD,
            path.as_ptr(),
            0,
            nix::libc::STATX_INO | nix::libc::STATX_BTIME,
            stat.as_mut_ptr(),
        )
    };
    if result != 0 {
        let error = io::Error::last_os_error();
        return match error.kind() {
            io::ErrorKind::NotFound => Ok(None),
            _ => Err(error),
        };
    }
    // SAFETY: statx succeeded.
    let stat = unsafe { stat.assume_init() };
    if stat.stx_mask & nix::libc::STATX_BTIME == 0 {
        return Ok(None);
    }
    let dev = nix::libc::makedev(stat.stx_dev_major, stat.stx_dev_minor);
    let born =
        i128::from(stat.stx_btime.tv_sec) * 1_000_000_000 + i128::from(stat.stx_btime.tv_nsec);
    Ok(Some((dev, stat.stx_ino, born)))
}

/// Whether the last successful home step on the current home disk ran
/// scripts of `hash`.
pub(crate) fn home_recorded(id: &str, hash: &str) -> io::Result<bool> {
    let bytes = match fs::read(home_record_path(id)?) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    let Ok(record) = serde_json::from_slice::<HomeRecord>(&bytes) else {
        return Ok(false);
    };
    Ok(record.hash == hash && Some(record.disk) == home_disk_identity(id)?)
}

pub(crate) fn remove_home_record(id: &str) -> io::Result<()> {
    crate::core::absent_ok(fs::remove_file(home_record_path(id)?))
}

/// Record a successful home step of `hash` on the current home disk. A
/// disk without a known identity gets no record, so the step reruns.
pub(crate) fn record_home(id: &str, hash: &str) -> io::Result<()> {
    let Some(disk) = home_disk_identity(id)? else {
        return Ok(());
    };
    let record = HomeRecord {
        hash: hash.to_string(),
        disk,
    };
    let json = serde_json::to_vec(&record).map_err(io::Error::other)?;
    crate::core::write_atomic(&home_record_path(id)?, &json)
}

/// Read only this root's record when damaged Git metadata prevents discovery.
pub(crate) fn recorded(root: &Path) -> io::Result<bool> {
    let path = project_state(&project_id(root))?.join("state.json");
    match fs::read(path) {
        Ok(bytes) => {
            Ok(serde_json::from_slice::<StateFile>(&bytes).is_ok_and(|state| state.root == root))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// The project's home disk, attached at [`HOME`], and its project disk,
/// attached at [`WORK`]. `id` is a [`project_id`].
pub fn disk_names(id: &str) -> [String; 2] {
    use crate::core::plan::PROJECT_DISK_PREFIX as PIN;
    [format!("{PIN}{id}-home"), format!("{PIN}{id}-project")]
}

/// Canonicalize `path`, naming it in the error.
pub(crate) fn canonical(path: &Path) -> io::Result<PathBuf> {
    fs::canonicalize(path).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!(
                "canonicalize {}: {error}",
                terminal_text(&path.to_string_lossy())
            ),
        )
    })
}

/// The project name (Terms) of an already canonical `root`.
pub fn project_name(root: &Path) -> String {
    let mut name = root
        .file_name()
        .and_then(|name| name.to_str())
        .map(|name| {
            name.replace(
                |ch: char| !(ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.')),
                "-",
            )
        })
        .unwrap_or_else(|| "root".to_string());
    name.truncate(32);
    name
}

/// The project id (Terms) of an already canonical `root`. The project's
/// configuration directory uses the same id.
pub fn project_id(root: &Path) -> String {
    let hash = sha256_hex(root.as_os_str().as_encoded_bytes());
    format!("{}-{}", project_name(root), &hash[..12])
}

/// One project state dir, as Maintenance sees it.
pub struct StateDir {
    /// The id under `projects/`, which box labels name.
    pub id: String,
    /// The dir under `projects/`, holding `state.json`.
    pub dir: PathBuf,
    /// The checkout the dir records.
    pub root: PathBuf,
    /// Seconds since the epoch of the last run.
    pub last_run: u64,
}

/// Every project state dir with a readable `state.json`. A dir without one
/// is a first start that failed before it recorded anything; it names no
/// checkout, so Maintenance leaves it alone.
pub fn state_dirs() -> io::Result<Vec<StateDir>> {
    Ok(dirs::entries(&dirs::state_dir()?.join("projects"))?
        .into_iter()
        .filter_map(|entry| {
            let dir = entry.path();
            let id = entry.file_name().to_str()?.to_string();
            let json = fs::read(dir.join("state.json")).ok()?;
            let state = serde_json::from_slice::<StateFile>(&json).ok()?;
            Some(StateDir {
                id,
                dir,
                root: state.root,
                last_run: state.last_run,
            })
        })
        .collect())
}
