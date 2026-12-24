//! Launch locks and discovery of the project's box claim.

use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd};
use std::time::Duration;

use nix::fcntl::{Flock, FlockArg};
use tokio::time::Instant;

use super::CONTROL;
use super::control::{control_work, forward_diagnostics, timed_out, wait_tick};
use crate::core::r#box::Signals;
use crate::core::plan::PROJECT_PREFIX;
use crate::core::runtime::sockets;
use crate::core::{clean, ownership, runs};
use crate::formatting::terminal_text;
use crate::pi::session_snapshot::Roots;
use crate::pi::session_wire::{self as wire, Reply, Request};
use crate::pi::state;

pub(super) fn launch_key(project: &str) -> String {
    format!("project-launch:{project}")
}

/// Whether `record` is the box of the project's sessions. Its home step's
/// box has the same name and attaches no project disk. A claim that has not
/// attached its disks yet counts as the sessions' box.
fn serves(project: &str, record: &ownership::Record) -> bool {
    let [_, disk] = state::disk_names(project);
    record.disks.is_empty() || record.disks.iter().any(|attached| attached.name == disk)
}

/// The host's projects with a live box, by name. Starts nothing.
pub(crate) fn running_projects() -> io::Result<Vec<String>> {
    let mut projects = Vec::new();
    // An unreadable record is a claim another command resolves.
    for record in ownership::record_results()?.into_iter().flatten() {
        if let Some(project) = record.name.strip_prefix(PROJECT_PREFIX)
            && serves(project, &record)
            && ownership::name_alive(&record.name)?
        {
            projects.push(project.to_string());
        }
    }
    projects.sort();
    Ok(projects)
}

// Flock's destructor explicitly unlocks the shared open description. These
// files instead release ownership only when the last inherited copy closes.
pub(super) fn close_only(lock: Flock<File>) -> File {
    let lock = std::mem::ManuallyDrop::new(lock);
    unsafe { File::from_raw_fd(lock.as_raw_fd()) }
}

pub(super) fn try_launch(project: &str) -> io::Result<Option<File>> {
    Ok(ownership::try_lock(&launch_key(project), FlockArg::LockExclusiveNonblock)?.map(close_only))
}

pub(super) async fn maintenance(project: &str, signals: &mut Signals) -> io::Result<File> {
    let deadline = Instant::now() + CONTROL;
    let key = format!("project:{project}");
    loop {
        if let Some(lock) = ownership::try_lock(&key, FlockArg::LockSharedNonblock)? {
            return Ok(close_only(lock));
        }
        // Only `rm` and `clean` take it exclusively.
        wait_tick(signals, Some(deadline))
            .await
            .map_err(|error| match error.kind() {
                io::ErrorKind::TimedOut => io::Error::other(format!(
                    "owner-timeout: {project} is being removed: `pinfold rm {project}`, which may be waiting for its answer, or `pinfold clean` is running. Finish it, then retry"
                )),
                _ => error,
            })?;
    }
}

/// `stop`'s expired deadline, with the launch it waited for: a home step
/// serves no control socket, and a start may not yet.
pub(super) fn stop_timed_out(project: &str, error: io::Error) -> io::Error {
    if error.kind() == io::ErrorKind::TimedOut
        && ownership::lock_alive(&launch_key(project)).unwrap_or(false)
    {
        return io::Error::other(format!(
            "owner-timeout: a start of {project} or the home step of `pinfold build {project}` is still running. Wait for it or interrupt it, then retry"
        ));
    }
    error
}

pub(super) async fn launch_lock(
    project: &str,
    signals: &mut Signals,
    noticed: &mut bool,
) -> io::Result<File> {
    loop {
        if let Some(lock) = try_launch(project)? {
            return Ok(lock);
        }
        if !*noticed {
            *noticed = true;
            forward_diagnostics("pinfold: waiting for the project box to start", signals).await?;
        }
        wait_tick(signals, None).await?;
    }
}

/// Take the launch lock and discover the owner within one control deadline.
pub(super) async fn locked_discovery(
    project: &str,
    signals: &mut Signals,
    noticed: &mut bool,
) -> io::Result<(File, Instant, Option<ownership::Record>)> {
    let launch = launch_lock(project, signals, noticed).await?;
    let deadline = Instant::now() + CONTROL;
    let project = project.to_string();
    let (discovered, _) =
        control_work(signals, Some(deadline), move || discover(&project, false)).await?;
    Ok((launch, deadline, discovered))
}

/// Under launch or exclusive project ownership, find the live owner. An
/// unfinished `rm`, or a dead claim on the name or the project's disks (an
/// export's), refuses a launch; `stop` and `rm` (`resolve`) retire the claim.
/// Also returns whether it removed an orphan box.
pub(super) fn discover(
    project: &str,
    resolve: bool,
) -> io::Result<(Option<ownership::Record>, bool)> {
    if !resolve && state::removing(project)? {
        return Err(io::Error::other(format!(
            "project-removing: an earlier `pinfold rm {project}` did not finish; run it again"
        )));
    }
    let name = state::box_name(project);
    let disks = state::disk_names(project);
    let (mut live, mut removed) = (None, false);
    for record in ownership::readable_records("project box")? {
        if record.name != name && !record.disks.iter().any(|a| disks.contains(&a.name)) {
            continue;
        }
        let Some(lock) = ownership::try_name_lock(&record.name)? else {
            if record.name != name {
                // No other box may attach a project's disks.
                return Err(io::Error::other(format!(
                    "owner-unavailable: a `pinfold disk export` is reading a disk of {project}. Wait for it to end, then retry"
                )));
            }
            live = Some(record);
            continue;
        };
        if resolve {
            // Strict targeted removal checks liveness and resumes durable retirement.
            removed |= clean::remove_orphan(&record.name, Some(&record.generation), &lock)?;
        } else if ownership::record(&record.name)?
            .is_some_and(|current| current.generation == record.generation)
        {
            // An owner that ended cleanly since the listing removed its record.
            return Err(io::Error::other(format!(
                "owner-unavailable: the project's last box ended uncleanly; `pinfold stop {project}` or `pinfold clean` resolves it"
            )));
        }
    }
    Ok((live, removed))
}

fn running_profile(record: &ownership::Record) -> Option<String> {
    runs::launch_profile(&record.generation, &record.name)
}

pub(crate) enum ProjectStatus {
    Stopped,
    Starting,
    Running { profile: Option<String> },
    Stopping,
    Unavailable,
}

/// Observe the existing owner without admitting a client or recovering stale state.
pub(crate) fn project_status(project: &str) -> io::Result<ProjectStatus> {
    let claim = ownership::record(&state::box_name(project))?;
    let record = match claim.filter(|record| serves(project, record)) {
        Some(record) if record.ready => record,
        _ if ownership::lock_alive(&launch_key(project))? => return Ok(ProjectStatus::Starting),
        Some(_) => return Ok(ProjectStatus::Unavailable),
        None => return Ok(ProjectStatus::Stopped),
    };
    let generation = &record.generation;
    let deadline = std::time::Instant::now() + Duration::from_secs(1);
    let remaining = || {
        deadline
            .checked_duration_since(std::time::Instant::now())
            .filter(|duration| !duration.is_zero())
            .ok_or_else(timed_out)
    };
    let result = (|| -> io::Result<Reply> {
        let mut stream = sockets::connect(&sockets::control(generation))?;
        wire::peer(&stream)?;
        stream.set_write_timeout(Some(remaining()?))?;
        wire::write_blocking(
            &mut stream,
            Request::Probe {
                project: project.to_string(),
                generation: generation.clone(),
                roots: Roots::resolve()?,
            },
        )?;
        stream.set_read_timeout(Some(remaining()?))?;
        wire::read_blocking(&mut stream)
    })();
    match result {
        Ok(Reply::Compatible {}) => Ok(ProjectStatus::Running {
            profile: running_profile(&record),
        }),
        Ok(Reply::Error { reason, .. }) if reason == "config-changed" => {
            Ok(ProjectStatus::Running {
                profile: running_profile(&record),
            })
        }
        Ok(Reply::Starting {}) => Ok(ProjectStatus::Starting),
        Ok(Reply::Draining {
            generation: draining,
        }) if draining == *generation => Ok(ProjectStatus::Stopping),
        // The owner is ready before it admits its first client.
        Err(error)
            if !matches!(
                error.kind(),
                io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
            ) && ownership::lock_alive(&launch_key(project))?
                && ownership::name_alive(&record.name)? =>
        {
            Ok(ProjectStatus::Starting)
        }
        _ => Ok(ProjectStatus::Unavailable),
    }
}

/// The claim of the project's box, while its owner lives. It serves commands
/// once `ready`.
pub(crate) fn live_box(project: &str) -> io::Result<Option<ownership::Record>> {
    let record = ownership::record(&state::box_name(project))?;
    Ok(match record.filter(|record| serves(project, record)) {
        Some(record) if ownership::name_alive(&record.name)? => Some(record),
        _ => None,
    })
}

/// `stop`'s report when `project` has no box: the other running project
/// boxes and how to stop one.
pub(super) fn elsewhere(project: &str) -> Vec<String> {
    let mut lines = vec![format!("pinfold stop: no box running for {project}")];
    // The listing is advice; a failure to read it leaves the report as it is.
    let mut others = running_projects().unwrap_or_default();
    others.retain(|other| other != project);
    if others.is_empty() {
        return lines;
    }
    lines.push("Running project boxes:".to_string());
    for other in &others {
        lines.push(format!("  {}", terminal_text(other)));
    }
    lines.push("Stop one with `pinfold stop NAME`.".to_string());
    lines
}
