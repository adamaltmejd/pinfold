//! Per-project state: project name validation, state file, and disk names.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};

use crate::core::now;
use crate::core::plan::PROJECT_PREFIX as PIN;
use crate::dirs;
use crate::formatting::terminal_text;

/// What `state.json` records for Maintenance: the last run timestamp.
#[derive(Serialize, Deserialize)]
struct StateFile {
    /// Seconds since the epoch.
    last_run: u64,
}

/// `$HOME` in a pi box: the home disk's guest path.
pub const HOME: &str = "/home/pinfold";

/// The project disk's guest path.
pub const WORK: &str = "/work";

/// Maximum byte length of a project name.
const MAX_NAME_LEN: usize = 32;

/// Validate a project name: `[a-z0-9][a-z0-9._-]*`, up to 32 bytes.
/// Lowercase-only avoids case-insensitive filesystem collisions on macOS
/// (where sha256-keyed locks would otherwise differ while disks/dirs collide)
/// and satisfies OCI image repository naming.
pub fn validate_name(name: &str) -> io::Result<()> {
    if name.len() <= MAX_NAME_LEN && crate::core::profile::check_name("project", name).is_ok() {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "spec: invalid project name {:?} (use 1–{MAX_NAME_LEN} lowercase ASCII letters, digits, `.`, `_` or `-`, starting with a letter or digit)",
                terminal_text(name)
            ),
        ))
    }
}

/// Resolve an explicitly supplied project name from a positional argument or
/// `-p`/`--project`, refusing conflicting values and validating the name.
/// Returns `Ok(None)` when neither was given (does not read `PINFOLD_PROJECT`).
pub fn explicit_project(explicit: Option<&str>, flag: Option<&str>) -> io::Result<Option<String>> {
    if let (Some(pos), Some(fl)) = (explicit, flag)
        && pos != fl
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "conflicting project names {:?} and {:?}",
                terminal_text(fl),
                terminal_text(pos)
            ),
        ));
    }
    let Some(name) = explicit.or(flag) else {
        return Ok(None);
    };
    validate_name(name)?;
    Ok(Some(name.to_owned()))
}

/// Resolve a project name from an explicit CLI argument, `-p`/`--project`, or
/// the host `PINFOLD_PROJECT` environment variable.
pub fn select_project(explicit: Option<&str>, flag: Option<&str>) -> io::Result<String> {
    optional_project(explicit, flag)?.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "no project specified; pass a project name (e.g. `pinfold -p NAME -- CMD` or `pinfold start NAME`) or set PINFOLD_PROJECT",
        )
    })
}

/// Like [`select_project`], returning `Ok(None)` when no project was named or
/// set in `PINFOLD_PROJECT`.
pub fn optional_project(explicit: Option<&str>, flag: Option<&str>) -> io::Result<Option<String>> {
    if let Some(name) = explicit_project(explicit, flag)? {
        return Ok(Some(name));
    }
    let Some(name) = std::env::var("PINFOLD_PROJECT")
        .ok()
        .filter(|v| !v.is_empty())
    else {
        return Ok(None);
    };
    validate_name(&name)?;
    Ok(Some(name))
}

/// Where the project's files appear in the box: `/work/<name>`.
pub fn guest_root(name: &str) -> PathBuf {
    Path::new(WORK).join(name)
}

/// Record in the project's `state.json` that it runs now: at its start and
/// again at its teardown.
pub fn record_run(name: &str) -> io::Result<()> {
    let dir = project_state(name)?;
    fs::create_dir_all(&dir)?;
    let state = StateFile { last_run: now() };
    let json = serde_json::to_vec(&state).map_err(io::Error::other)?;
    crate::core::write_atomic(&dir.join("state.json"), &json)
}

/// The home step's record: the step's hash and the identity of the home
/// disk it ran on, so a disk created later has no record.
#[derive(Serialize, Deserialize, PartialEq)]
struct HomeRecord {
    hash: String,
    disk: (u64, u64, i128),
}

/// The project's state directory.
fn project_state(name: &str) -> io::Result<PathBuf> {
    Ok(dirs::state_dir()?.join("projects").join(name))
}

fn home_record_path(name: &str) -> io::Result<PathBuf> {
    Ok(project_state(name)?.join("home.json"))
}

/// The home disk's file identity: device, inode and birth time in
/// nanoseconds. `None` when the disk is missing or its birth time unknown.
fn home_disk_identity(name: &str) -> io::Result<Option<(u64, u64, i128)>> {
    use std::os::unix::fs::MetadataExt;
    let [home, _] = disk_names(name);
    let path = crate::core::runtime::disk_path(&home)?;
    let metadata = match fs::metadata(&path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        metadata => metadata?,
    };
    let born = metadata.created()?.duration_since(UNIX_EPOCH);
    Ok(born
        .ok()
        .map(|born| (metadata.dev(), metadata.ino(), born.as_nanos() as i128)))
}

/// Whether the last successful home step on the current home disk ran
/// scripts of `hash`.
pub(crate) fn home_recorded(name: &str, hash: &str) -> io::Result<bool> {
    let bytes = match fs::read(home_record_path(name)?) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    let Ok(record) = serde_json::from_slice::<HomeRecord>(&bytes) else {
        return Ok(false);
    };
    Ok(record.hash == hash && Some(record.disk) == home_disk_identity(name)?)
}

pub(crate) fn remove_home_record(name: &str) -> io::Result<()> {
    crate::core::absent_ok(fs::remove_file(home_record_path(name)?))
}

/// Record a successful home step of `hash` on the current home disk. A
/// disk without a known identity gets no record, so the step reruns.
pub(crate) fn record_home(name: &str, hash: &str) -> io::Result<()> {
    let Some(disk) = home_disk_identity(name)? else {
        return Ok(());
    };
    let record = HomeRecord {
        hash: hash.to_string(),
        disk,
    };
    let json = serde_json::to_vec(&record).map_err(io::Error::other)?;
    crate::core::write_atomic(&home_record_path(name)?, &json)
}

/// The project's home disk, attached at [`HOME`], and its project disk,
/// attached at [`WORK`].
pub fn disk_names(name: &str) -> [String; 2] {
    [format!("{PIN}{name}-home"), format!("{PIN}{name}-project")]
}

/// The one box of the project at a time: its sessions' or its home step's.
pub fn box_name(name: &str) -> String {
    format!("{PIN}{name}")
}

/// Every configured project name under `~/.config/pinfold/projects/`, sorted.
pub fn configured_projects() -> io::Result<Vec<String>> {
    let mut names: Vec<String> = dirs::entries(&dirs::config_dir()?.join("projects"))?
        .into_iter()
        .filter_map(|entry| {
            let name = entry.file_name().to_str()?.to_string();
            if validate_name(&name).is_ok() && entry.path().join("pinfold.toml").exists() {
                Some(name)
            } else {
                None
            }
        })
        .collect();
    names.sort();
    Ok(names)
}

/// One project state dir, as Maintenance sees it.
pub struct StateDir {
    /// The project name under `projects/`, which box labels name.
    pub id: String,
    /// The dir under `projects/`, holding `state.json`.
    pub dir: PathBuf,
    /// Seconds since the epoch of the last run: the recorded time, or a
    /// disk's last write when later, as after an owner that was killed.
    pub last_run: u64,
}

/// Every project state dir with a readable `state.json`.
pub fn state_dirs() -> io::Result<Vec<StateDir>> {
    Ok(dirs::entries(&dirs::state_dir()?.join("projects"))?
        .into_iter()
        .filter_map(|entry| {
            let dir = entry.path();
            let id = entry.file_name().to_str()?.to_string();
            let json = fs::read(dir.join("state.json")).ok()?;
            let state = serde_json::from_slice::<StateFile>(&json).ok()?;
            let written = disk_names(&id).into_iter().filter_map(|name| {
                let path = crate::core::runtime::disk_path(&name).ok()?;
                let modified = fs::metadata(path).ok()?.modified().ok()?;
                Some(modified.duration_since(UNIX_EPOCH).ok()?.as_secs())
            });
            let last_run = written.fold(state.last_run, u64::max);
            Some(StateDir { id, dir, last_run })
        })
        .collect())
}
