//! Project owner locators, launch locks, and orphan/claim discovery.

use std::fs::{self, File};
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use nix::fcntl::{Flock, FlockArg};
use nix::libc;
use serde::{Deserialize, Serialize};
use tokio::time::Instant;

use super::CONTROL;
use super::control::{
    control_work, forward_diagnostics, timed_out, unavailable, unavailable_at, wait_tick,
};
use crate::core::r#box::Signals;
use crate::core::runtime::{self, sockets};
use crate::core::{clean, ownership, runs};
use crate::formatting::terminal_text;
use crate::pi::config::ProjectMount;
use crate::pi::context::Context;
use crate::pi::session_snapshot::Roots;
use crate::pi::session_wire::{self as wire, Reply, Request};
use crate::pi::state;

pub(super) fn key(root: &Path) -> String {
    use std::os::unix::ffi::OsStrExt;
    let mut key = b"project-owner:".to_vec();
    key.extend(root.as_os_str().as_bytes());
    crate::core::sha256_hex(key)
}

pub(super) fn launch_key(root: &Path) -> String {
    format!("project-launch:{}", key(root))
}

fn locator_path(root: &Path) -> io::Result<PathBuf> {
    Ok(sockets::host()?.0.join(format!("{}.project", key(root))))
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Locator {
    pub version: u8,
    pub root: PathBuf,
    pub name: String,
    pub generation: Option<String>,
    pub mount: ProjectMount,
}

impl Locator {
    pub(super) fn validate(&self, root: &Path) -> io::Result<()> {
        if self.version != 1
            || self.root != root
            || !crate::core::plan::valid_name(&self.name)
            || self.generation.as_ref().is_some_and(|g| !runs::valid_id(g))
        {
            return Err(unavailable());
        }
        Ok(())
    }

    pub(super) fn publish(&self) -> io::Result<()> {
        crate::core::write_atomic(&locator_path(&self.root)?, &serde_json::to_vec(self)?)?;
        sockets::host()?.1.sync_all()
    }

    pub(super) fn remove(&self) -> io::Result<()> {
        let Some(current) = read_locator(&self.root)? else {
            return Ok(());
        };
        if current.name != self.name || current.generation != self.generation {
            return Err(unavailable());
        }
        fs::remove_file(locator_path(&self.root)?)?;
        sockets::host()?.1.sync_all()
    }
}

pub(super) fn read_locator(root: &Path) -> io::Result<Option<Locator>> {
    let Some((host, _)) = sockets::open_host(false)? else {
        return Ok(None);
    };
    let Some(locator) = read_locator_file(&host.join(format!("{}.project", key(root))))? else {
        return Ok(None);
    };
    locator.validate(root)?;
    Ok(Some(locator))
}

fn read_locator_file(path: &Path) -> io::Result<Option<Locator>> {
    let mut file = match File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(unavailable()),
    };
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.uid() != nix::unistd::geteuid().as_raw()
        || metadata.mode() & 0o7777 != 0o600
        || metadata.len() > 65536
    {
        return Err(unavailable());
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|_| unavailable())
}

/// The host's live project owners, by root, read from their locators and
/// name locks. Starts and selects nothing.
fn running_owners() -> io::Result<Vec<Locator>> {
    let Some((host, _)) = sockets::open_host(false)? else {
        return Ok(Vec::new());
    };
    let mut owners = Vec::new();
    for entry in crate::dirs::entries(&host)? {
        let path = entry.path();
        if path.extension().is_none_or(|e| e != "project") {
            continue;
        }
        // An unreadable locator is a claim another command resolves.
        let Ok(Some(locator)) = read_locator_file(&path) else {
            continue;
        };
        if path.file_stem() == Some(key(&locator.root).as_ref())
            && locator.validate(&locator.root).is_ok()
            && ownership::name_alive(&locator.name)?
        {
            owners.push(locator);
        }
    }
    owners.sort_by(|a, b| a.root.cmp(&b.root));
    Ok(owners)
}

/// How `stop` names `root` to a caller: its project name, or its id when
/// another running project shares the name.
fn stop_target_name(root: &Path, owners: &[Locator]) -> String {
    let name = state::project_name(root);
    if owners
        .iter()
        .filter(|other| state::project_name(&other.root) == name)
        .count()
        > 1
    {
        state::project_id(root)
    } else {
        name
    }
}

/// The running project owner `target` names, by project name or id: the
/// observation `stop` then targets, so it never stops a replacement.
pub(crate) fn named_owner(target: &str) -> io::Result<Locator> {
    let owners = running_owners()?;
    let matches: Vec<&Locator> = owners
        .iter()
        .filter(|o| state::project_name(&o.root) == target || state::project_id(&o.root) == target)
        .collect();
    let list = |selected: &[&Locator]| {
        selected
            .iter()
            .map(|o| {
                format!(
                    "{} ({})",
                    stop_target_name(&o.root, &owners),
                    terminal_text(&o.root.to_string_lossy())
                )
            })
            .collect::<Vec<_>>()
            .join(", ")
    };
    match matches[..] {
        [owner] => Ok(owner.clone()),
        [] if owners.is_empty() => Err(io::Error::other(format!(
            "no running project box is named {}; none is running",
            terminal_text(target)
        ))),
        [] => Err(io::Error::other(format!(
            "no running project box is named {}; running: {}",
            terminal_text(target),
            list(&owners.iter().collect::<Vec<_>>())
        ))),
        _ => Err(io::Error::other(format!(
            "{} names more than one running project box; stop one by its id: {}",
            terminal_text(target),
            list(&matches)
        ))),
    }
}

// Flock's destructor explicitly unlocks the shared open description. These
// files instead release ownership only when the last inherited copy closes.
pub(super) fn close_only(lock: Flock<File>) -> File {
    let lock = std::mem::ManuallyDrop::new(lock);
    unsafe { File::from_raw_fd(lock.as_raw_fd()) }
}

pub(super) fn try_launch(root: &Path) -> io::Result<Option<File>> {
    Ok(ownership::try_lock(&launch_key(root), FlockArg::LockExclusiveNonblock)?.map(close_only))
}

pub(super) async fn maintenance(root: &Path, signals: &mut Signals) -> io::Result<File> {
    let deadline = Instant::now() + CONTROL;
    let key = format!("project:{}", state::project_id(root));
    loop {
        if let Some(lock) = ownership::try_lock(&key, FlockArg::LockSharedNonblock)? {
            return Ok(close_only(lock));
        }
        wait_tick(signals, Some(deadline)).await?;
    }
}

pub(super) async fn launch_lock(
    root: &Path,
    signals: &mut Signals,
    noticed: &mut bool,
) -> io::Result<File> {
    loop {
        if let Some(lock) = try_launch(root)? {
            return Ok(lock);
        }
        if !*noticed {
            *noticed = true;
            forward_diagnostics("pinfold: waiting for the project box to start", signals).await?;
        }
        wait_tick(signals, None).await?;
    }
}

/// Only relevant readable claims take part in project discovery. Core still
/// refuses existing-disk admission if any claim's attachments are unreadable.
fn matching_claims(root: &Path) -> io::Result<Vec<ownership::Record>> {
    let id = state::project_id(root);
    let disks = state::disk_names(&id);
    let mut claims = Vec::new();
    for result in ownership::record_results()? {
        match result {
            Ok(record)
                if record.disks.iter().any(|a| disks.contains(&a.name))
                    || record
                        .described
                        .as_ref()
                        .is_some_and(|d| d.labels.get(clean::PROJECT_LABEL) == Some(&id)) =>
            {
                claims.push(record)
            }
            Ok(_) => {}
            Err(error) => crate::core::process::diagnostic(error),
        }
    }
    Ok(claims)
}

/// Take the launch lock and discover the owner within one control deadline.
pub(super) async fn locked_discovery(
    root: &Path,
    signals: &mut Signals,
    noticed: &mut bool,
) -> io::Result<(File, Instant, Option<Locator>)> {
    loop {
        let launch = launch_lock(root, signals, noticed).await?;
        let deadline = Instant::now() + CONTROL;
        let discovery_root = root.to_path_buf();
        match control_work(signals, Some(deadline), move || {
            Ok(discover(&discovery_root, false)?.0)
        })
        .await
        {
            Ok(discovered) => return Ok((launch, deadline, discovered)),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                wait_tick(signals, Some(deadline)).await?;
            }
            Err(error) => return Err(error),
        }
    }
}

/// Under launch ownership, find the live owner. A dead claim refuses a
/// launch; `stop` (`resolve`) retires it. Also returns whether it removed
/// an orphan box.
pub(super) fn discover(root: &Path, resolve: bool) -> io::Result<(Option<Locator>, bool)> {
    let unclean = || {
        io::Error::other(
            "owner-unavailable: the project's last box ended uncleanly; `pinfold stop` or `pinfold clean` resolves it",
        )
    };
    let locator = read_locator(root)?;
    let claims = matching_claims(root)?;
    let mut live = Vec::new();
    let mut removed = false;
    for record in claims {
        if ownership::name_alive(&record.name)? {
            live.push(record);
            continue;
        }
        let Some(lock) = ownership::try_name_lock(&record.name)? else {
            return Err(unavailable());
        };
        if !resolve {
            // An owner that ended cleanly since the listing removed its record.
            if ownership::record(&record.name)?.is_some_and(|r| r.generation == record.generation) {
                return Err(unclean());
            }
            continue;
        }
        // Strict targeted removal checks liveness and resumes durable retirement.
        removed |= clean::remove_orphan(&record.name, Some(&record.generation), &lock)?;
    }
    if live.len() > 1 {
        return Err(unavailable());
    }
    match (locator, live.pop()) {
        (None, None) => Ok((None, removed)),
        (None, Some(_)) => Err(unavailable()),
        (Some(mut locator), Some(record)) => {
            if locator.name != record.name
                || locator
                    .generation
                    .as_ref()
                    .is_some_and(|g| *g != record.generation)
            {
                return Err(unavailable());
            }
            if let Some(actual) =
                runtime::inspect(&record.name).map_err(|_| unavailable_at("inspect"))?
                && (actual.labels.get(ownership::GENERATION_LABEL) != Some(&record.generation)
                    || actual.labels.get(clean::PROJECT_LABEL) != Some(&state::project_id(root)))
            {
                return Err(unavailable());
            }
            if locator.generation.is_none() {
                locator.generation = Some(record.generation);
                locator.publish()?;
            }
            Ok((Some(locator), removed))
        }
        (Some(locator), None) => {
            let Some(lock) = ownership::try_name_lock(&locator.name)? else {
                return Err(io::ErrorKind::WouldBlock.into());
            };
            let record = ownership::record(&locator.name)?;
            if record.is_some() && !resolve {
                return Err(unclean());
            }
            if record.as_ref().is_some_and(|r| {
                locator
                    .generation
                    .as_ref()
                    .is_some_and(|g| g != &r.generation)
            }) {
                return Err(unavailable());
            }
            removed |= clean::remove_orphan(
                &locator.name,
                record.as_ref().map(|r| r.generation.as_str()),
                &lock,
            )?;
            locator.remove()?;
            Ok((None, removed))
        }
    }
}

pub(super) fn running_profile(locator: &Locator) -> Option<String> {
    runs::launch_profile(locator.generation.as_deref()?, &locator.name)
}

pub(crate) enum ProjectStatus {
    Stopped,
    Starting,
    Running {
        profile: Option<String>,
        mount: ProjectMount,
    },
    Stopping,
    Unavailable,
}

/// Observe the existing owner without admitting a client or recovering stale state.
pub(crate) fn project_status(root: &Path) -> io::Result<ProjectStatus> {
    let locator = match read_locator(root)? {
        Some(locator) if locator.generation.is_some() => locator,
        _ if ownership::lock_alive(&launch_key(root))? => return Ok(ProjectStatus::Starting),
        Some(_) => return Ok(ProjectStatus::Unavailable),
        None => return Ok(ProjectStatus::Stopped),
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(1);
    let remaining = || {
        deadline
            .checked_duration_since(std::time::Instant::now())
            .filter(|duration| !duration.is_zero())
            .ok_or_else(timed_out)
    };
    let result = (|| -> io::Result<Reply> {
        let generation = locator.generation.as_deref().ok_or_else(unavailable)?;
        let mut stream = sockets::Sockets::open(generation)?.connect_control_until(deadline)?;
        wire::peer(&stream)?;
        stream.set_write_timeout(Some(remaining()?))?;
        wire::write_blocking(
            &mut stream,
            Request::Probe {
                root: root.into(),
                generation: generation.to_string(),
                roots: Roots::resolve()?,
            },
        )?;
        stream.set_read_timeout(Some(remaining()?))?;
        wire::read_blocking(&mut stream)
    })();
    match result {
        Ok(Reply::Compatible { mount }) => Ok(ProjectStatus::Running {
            profile: running_profile(&locator),
            mount,
        }),
        // The probe compares this caller's settings; the box still runs its own mount.
        Ok(Reply::Error { reason, .. }) if reason == "config-changed" => {
            Ok(ProjectStatus::Running {
                profile: running_profile(&locator),
                mount: locator.mount,
            })
        }
        Ok(Reply::Starting {}) => Ok(ProjectStatus::Starting),
        Ok(Reply::Draining { generation }) if Some(&generation) == locator.generation.as_ref() => {
            Ok(ProjectStatus::Stopping)
        }
        // The owner publishes its generation before it admits its first client.
        Err(error)
            if !matches!(
                error.kind(),
                io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
            ) && ownership::lock_alive(&launch_key(root))?
                && ownership::name_alive(&locator.name)? =>
        {
            Ok(ProjectStatus::Starting)
        }
        _ => Ok(ProjectStatus::Unavailable),
    }
}

/// The canonical project root the current directory targets.
pub(crate) fn current_project_root() -> io::Result<PathBuf> {
    let cwd = state::canonical(&std::env::current_dir()?)?;
    if read_locator(&cwd)?.is_some() {
        return Ok(cwd);
    }
    match Context::discover(&cwd) {
        Ok(context) => Ok(context.root),
        Err(_) if state::recorded(&cwd)? => Ok(cwd),
        Err(error) => Err(error),
    }
}

/// The project's live box name and published run id (`generation`), if an owner
/// is currently alive for `root`.
pub(crate) fn live_box(root: &Path) -> io::Result<Option<(String, Option<String>)>> {
    Ok(live_locator(root)?.map(|locator| (locator.name, locator.generation)))
}

/// The project's live owner locator, if an owner is currently alive for `root`.
pub(crate) fn live_locator(root: &Path) -> io::Result<Option<Locator>> {
    let Some(locator) = read_locator(root)? else {
        return Ok(None);
    };
    if !ownership::name_alive(&locator.name)? {
        return Ok(None);
    }
    Ok(Some(locator))
}

/// `stop`'s report when `root` has no box: the other running project
/// boxes and how to stop one.
pub(super) fn elsewhere(root: &Path) -> Vec<String> {
    let mut lines = vec!["pinfold stop: no box running here".to_string()];
    // The listing is advice; a failure to read it leaves the report as it is.
    let owners = running_owners().unwrap_or_default();
    let others: Vec<&Locator> = owners.iter().filter(|other| other.root != root).collect();
    if others.is_empty() {
        return lines;
    }
    let names: Vec<String> = others
        .iter()
        .map(|other| stop_target_name(&other.root, &owners))
        .collect();
    let width = names.iter().map(String::len).max().unwrap_or(0);
    lines.push("Running project boxes:".to_string());
    for (name, other) in names.iter().zip(&others) {
        lines.push(format!("  {name:width$}  {}", other.root.to_string_lossy()));
    }
    lines.push("Stop one with `pinfold stop NAME`.".to_string());
    lines
}

pub(super) fn remove_matching_locator(root: &Path, observed: &ownership::Record) -> io::Result<()> {
    if let Some(locator) = read_locator(root)?
        && locator.name == observed.name
        && locator
            .generation
            .as_deref()
            .is_none_or(|g| g == observed.generation)
    {
        locator.remove()?;
    }
    Ok(())
}

pub(super) fn retired_or_removing(locator: &Locator) -> io::Result<bool> {
    Ok(match ownership::record(&locator.name)? {
        Some(record) => Some(&record.generation) == locator.generation.as_ref() && record.retiring,
        None => true,
    })
}
