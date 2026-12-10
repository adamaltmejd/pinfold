//! Project ownership, admission and connection leases.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, IsTerminal, Read};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use nix::fcntl::{Flock, FlockArg};
use nix::libc;
use serde::{Deserialize, Serialize};
use tokio::net::UnixStream;
use tokio::net::unix::OwnedWriteHalf;
use tokio::sync::{mpsc, watch};
use tokio::time::{Instant, timeout_at};

use crate::cli;
use crate::config::ProjectMount;
use crate::core::r#box::{Box, RefusalReason, Shutdown, Signals};
use crate::core::runtime::{self, ExecContext, sockets};
use crate::core::{clean, ownership, runs};
use crate::formatting::terminal_text;
use crate::pi::context::Context;
use crate::pi::session_snapshot::{OpValues, Resolved, Roots, Snapshot};
use crate::pi::session_wire::{self as wire, Intent, Reply, Request};
use crate::pi::{launch, rex, state};

const CONTROL: Duration = Duration::from_secs(10);

pub(crate) fn ended_line(reason: &str, generation: &str) -> String {
    format!(
        "{} ({generation}); pinfold box inspect {generation}",
        terminal_text(reason)
    )
}

fn unavailable_at(source: &str) -> io::Error {
    io::Error::other(format!("owner-unavailable: {source}"))
}
fn unavailable() -> io::Error {
    io::Error::other("owner-unavailable")
}
fn timed_out() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "owner-timeout")
}
#[derive(Debug)]
struct OutputFailure;
impl std::fmt::Display for OutputFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("diagnostic output failed")
    }
}
impl std::error::Error for OutputFailure {}
fn output_failure() -> io::Error {
    io::Error::other(OutputFailure)
}
fn is_output_failure(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|inner| inner.is::<OutputFailure>())
}
fn protocol() -> io::Error {
    io::Error::other("session-protocol")
}
fn changed(fields: &[String], explanation: &str) -> io::Error {
    io::Error::other(format!(
        "config-changed: {explanation} Differing settings: {}.",
        fields.join(", ")
    ))
}
fn join_changed(fields: &[String], locator: &Locator, config: &crate::config::Config) -> io::Error {
    let requested = &config.profile.name;
    if fields.iter().any(|field| field == "profile")
        && let Some(running) = running_profile(locator)
        && running != *requested
    {
        let override_set = std::env::var_os("PINFOLD_PROFILE").is_some();
        let source = if override_set {
            "PINFOLD_PROFILE"
        } else if config.project_profile.is_some() {
            "The project configuration"
        } else {
            "The default configuration"
        };
        let saved = config
            .project_profile
            .as_deref()
            .unwrap_or(crate::config::DEFAULT_PROFILE);
        let hint = if override_set && saved == running {
            "Run `unset PINFOLD_PROFILE` to use the project profile and retry.".to_owned()
        } else {
            format!(
                "To request the running profile, retry with `PINFOLD_PROFILE={running}` before `pinfold`."
            )
        };
        return changed(
            fields,
            &format!(
                "The running box uses profile {running:?}. {source} selects {requested:?}. {hint}"
            ),
        );
    }
    changed(
        fields,
        "This command requests different settings from the running box. Restore the original settings to join it, or finish active sessions and run `pinfold stop` before retrying with the new settings.",
    )
}
fn reply_error(reply: Reply) -> io::Error {
    match reply {
        Reply::Error { reason, fields } if reason == "config-changed" => changed(
            &fields,
            "The project settings have changed. Check `pinfold config` and retry with the original settings.",
        ),
        Reply::Error { reason, .. } if reason == "session-protocol" => protocol(),
        Reply::Error { reason, .. } if reason == "share-no-crossing" => io::Error::other(
            "share-no-crossing: edits in this shared project are already visible on the host and in the box",
        ),
        Reply::Error { reason, .. } if reason == "stopped" => {
            io::Error::other("stopped during startup")
        }
        Reply::Refused { reason, detail }
            if RefusalReason::from_token(&reason).is_some_and(RefusalReason::authored) =>
        {
            io::Error::other(format!("{reason}: {}", terminal_text(&detail)))
        }
        Reply::Error { reason, .. } if RefusalReason::from_token(&reason).is_some() => {
            io::Error::other(format!("{reason}: the project box was refused at startup"))
        }
        Reply::Ended {
            generation,
            reason,
            teardown_ok,
        } => io::Error::other(format!(
            "{}{}",
            ended_line(&reason, &generation),
            if teardown_ok { "" } else { "; teardown-failed" }
        )),
        _ => unavailable(),
    }
}
fn key(root: &Path) -> String {
    use std::os::unix::ffi::OsStrExt;
    let mut key = b"project-owner:".to_vec();
    key.extend(root.as_os_str().as_bytes());
    crate::core::sha256_hex(key)
}
fn launch_key(root: &Path) -> String {
    format!("project-launch:{}", key(root))
}
fn locator_path(root: &Path) -> io::Result<PathBuf> {
    Ok(sockets::host()?.0.join(format!("{}.project", key(root))))
}

/// Recorded owners are consulted before box-written marker discovery for crossing.
pub(crate) fn recorded_root(cwd: &Path) -> io::Result<Option<PathBuf>> {
    for root in cwd.ancestors() {
        if read_locator(root)?.is_some() {
            return Ok(Some(root.to_path_buf()));
        }
    }
    Ok(None)
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Locator {
    version: u8,
    root: PathBuf,
    name: String,
    generation: Option<String>,
    mount: ProjectMount,
}
impl Locator {
    fn validate(&self, root: &Path) -> io::Result<()> {
        if self.version != 1
            || self.root != root
            || !crate::core::plan::valid_name(&self.name)
            || self.generation.as_ref().is_some_and(|g| !runs::valid_id(g))
        {
            return Err(unavailable());
        }
        Ok(())
    }
    fn publish(&self) -> io::Result<()> {
        crate::core::write_atomic(&locator_path(&self.root)?, &serde_json::to_vec(self)?)?;
        sockets::host()?.1.sync_all()
    }
    fn remove(&self) -> io::Result<()> {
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
fn read_locator(root: &Path) -> io::Result<Option<Locator>> {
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
fn stop_target_name(root: &Path, running: &[PathBuf]) -> String {
    let name = state::project_name(root);
    if running
        .iter()
        .filter(|other| state::project_name(other) == name)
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
fn named_owner(target: &str) -> io::Result<Locator> {
    let owners = running_owners()?;
    let running: Vec<PathBuf> = owners.iter().map(|o| o.root.clone()).collect();
    let matches: Vec<&PathBuf> = running
        .iter()
        .filter(|root| state::project_name(root) == target || state::project_id(root) == target)
        .collect();
    let list = |roots: &[&PathBuf]| {
        roots
            .iter()
            .map(|root| {
                format!(
                    "{} ({})",
                    stop_target_name(root, &running),
                    terminal_text(&root.to_string_lossy())
                )
            })
            .collect::<Vec<_>>()
            .join(", ")
    };
    match matches[..] {
        [root] => Ok(owners
            .into_iter()
            .find(|o| &o.root == root)
            .expect("a match is a listed owner")),
        [] if running.is_empty() => Err(io::Error::other(format!(
            "no running project box is named {}; none is running",
            terminal_text(target)
        ))),
        [] => Err(io::Error::other(format!(
            "no running project box is named {}; running: {}",
            terminal_text(target),
            list(&running.iter().collect::<Vec<_>>())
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
fn close_only(lock: Flock<File>) -> File {
    let lock = std::mem::ManuallyDrop::new(lock);
    unsafe { File::from_raw_fd(lock.as_raw_fd()) }
}
fn try_launch(root: &Path) -> io::Result<Option<File>> {
    Ok(ownership::try_lock(&launch_key(root), FlockArg::LockExclusiveNonblock)?.map(close_only))
}
async fn maintenance(root: &Path, signals: &mut Signals) -> io::Result<File> {
    let deadline = Instant::now() + CONTROL;
    let key = format!("project:{}", state::project_id(root));
    loop {
        if let Some(lock) = ownership::try_lock(&key, FlockArg::LockSharedNonblock)? {
            return Ok(close_only(lock));
        }
        wait_tick(signals, Some(deadline)).await?;
    }
}
async fn launch_lock(root: &Path, signals: &mut Signals, noticed: &mut bool) -> io::Result<File> {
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
async fn locked_discovery(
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
fn discover(root: &Path, resolve: bool) -> io::Result<(Option<Locator>, bool)> {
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

async fn connect(
    locator: &Locator,
    signals: &mut Signals,
    deadline: Instant,
) -> io::Result<UnixStream> {
    let generation = locator.generation.clone().ok_or_else(unavailable)?;
    let socket = control_work(signals, Some(deadline), move || {
        let socket = sockets::Sockets::open(&generation)?
            .connect_control_until(deadline.into_std())
            .map_err(|error| match error.kind() {
                io::ErrorKind::TimedOut => timed_out(),
                _ => unavailable_at("connect"),
            })?;
        wire::peer(&socket)?;
        socket.set_nonblocking(true)?;
        Ok(socket)
    })
    .await?;
    UnixStream::from_std(socket)
}
/// With `reply_bound`, the reply may idle that long instead of one frame's
/// timeout: relay setup answers within its own bound.
async fn exchange(
    locator: &Locator,
    request: Request,
    signals: &mut Signals,
    deadline: Instant,
    reply_bound: Option<Duration>,
) -> io::Result<(UnixStream, Reply)> {
    let mut stream = connect(locator, signals, deadline).await?;
    wire::write::<Request>(&mut stream, request).await?;
    let reply = match reply_bound {
        None => wire::read::<Reply>(&mut stream, false).await,
        Some(bound) => tokio::select! {
            reply = timeout_at(Instant::now() + bound, wire::read::<Reply>(&mut stream, true)) => reply.map_err(|_| timed_out())?,
            _ = signals.recv() => return Err(io::ErrorKind::Interrupted.into()),
        },
    };
    let reply = reply.map_err(|_| unavailable_at("reply"))?;
    Ok((stream, reply))
}
async fn probe_reply(
    root: &Path,
    locator: &Locator,
    signals: &mut Signals,
    deadline: Instant,
) -> io::Result<Reply> {
    let (_, reply) = exchange(
        locator,
        Request::Probe {
            root: root.into(),
            generation: locator.generation.clone().ok_or_else(unavailable)?,
            roots: Roots::resolve()?,
        },
        signals,
        deadline,
        None,
    )
    .await?;
    Ok(reply)
}

/// One admission exchange with the discovered owner. `None` means that owner
/// was retiring or draining and has gone, so discovery runs again. After a
/// drain, `launch` is released before the stream closes, so a racing stop
/// takes the lock instead of timing out on it.
async fn admission(
    locator: &Locator,
    request: Request,
    signals: &mut Signals,
    deadline: Instant,
    reply_bound: Option<Duration>,
    launch: &mut Option<File>,
) -> io::Result<Option<(UnixStream, Reply)>> {
    let (stream, reply) = match exchange(locator, request, signals, deadline, reply_bound).await {
        Ok(value) => value,
        Err(_error) if retired_or_removing(locator)? => {
            wait_name(&locator.name, signals, None).await?;
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    match &reply {
        Reply::Draining { generation } if Some(generation) == locator.generation.as_ref() => {
            wait_name(&locator.name, signals, None).await?;
            drop(launch.take());
            Ok(None)
        }
        Reply::Admitted { name, generation }
        | Reply::Kept {
            name, generation, ..
        } if name != &locator.name || Some(generation) != locator.generation.as_ref() => {
            Err(reply_error(reply))
        }
        _ => Ok(Some((stream, reply))),
    }
}

fn running_profile(locator: &Locator) -> Option<String> {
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
    let result = (|| -> io::Result<Reply> {
        let generation = locator.generation.as_deref().ok_or_else(unavailable)?;
        let mut stream = sockets::Sockets::open(generation)?.connect_control_until(deadline)?;
        wire::peer(&stream)?;
        let remaining = deadline
            .checked_duration_since(std::time::Instant::now())
            .filter(|duration| !duration.is_zero())
            .ok_or_else(timed_out)?;
        stream.set_write_timeout(Some(remaining))?;
        wire::write_blocking(
            &mut stream,
            Request::Probe {
                root: root.into(),
                generation: generation.to_string(),
                roots: Roots::resolve()?,
            },
        )?;
        let remaining = deadline
            .checked_duration_since(std::time::Instant::now())
            .filter(|duration| !duration.is_zero())
            .ok_or_else(timed_out)?;
        stream.set_read_timeout(Some(remaining))?;
        wire::read_blocking(&mut stream)
    })();
    let mount = match result {
        Ok(Reply::Compatible { mount }) => mount,
        // The probe compares this caller's settings; the box still runs its own mount.
        Ok(Reply::Error { reason, .. }) if reason == "config-changed" => locator.mount,
        Ok(Reply::Starting {}) => return Ok(ProjectStatus::Starting),
        Ok(Reply::Draining { generation }) if Some(&generation) == locator.generation.as_ref() => {
            return Ok(ProjectStatus::Stopping);
        }
        // The owner publishes its generation before it admits its first client.
        Err(error)
            if !matches!(
                error.kind(),
                io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
            ) && ownership::lock_alive(&launch_key(root))?
                && ownership::name_alive(&locator.name)? =>
        {
            return Ok(ProjectStatus::Starting);
        }
        _ => return Ok(ProjectStatus::Unavailable),
    };
    Ok(ProjectStatus::Running {
        profile: running_profile(&locator),
        mount,
    })
}

// Linux shares must refuse before first-owner locks or orphan cleanup can write.
fn check_linux_mount(root: &Path) -> io::Result<()> {
    if cfg!(target_os = "linux") && !ownership::lock_alive(&launch_key(root))? {
        let live = match read_locator(root)? {
            Some(locator) => ownership::name_alive(&locator.name)?,
            None => false,
        };
        if !live {
            crate::config::project_mount(root)?;
        }
    }
    Ok(())
}

struct Lease {
    name: String,
    generation: String,
    mount: ProjectMount,
    writer: OwnedWriteHalf,
    replies: mpsc::Receiver<io::Result<Reply>>,
    reader: tokio::task::JoinHandle<()>,
    ended: Option<io::Result<()>>,
    reason: Option<String>,
    draining: bool,
}
impl Lease {
    fn new(stream: UnixStream, name: String, generation: String, mount: ProjectMount) -> Self {
        let (mut read, writer) = stream.into_split();
        let (send, replies) = mpsc::channel(2);
        let reader = tokio::spawn(async move {
            loop {
                let reply = wire::read::<Reply>(&mut read, true).await;
                let ended =
                    reply.is_err() || matches!(reply, Ok(Reply::Left {} | Reply::Ended { .. }));
                if send.send(reply).await.is_err() || ended {
                    break;
                }
            }
        });
        Self {
            name,
            generation,
            mount,
            writer,
            replies,
            reader,
            ended: None,
            reason: None,
            draining: false,
        }
    }
    fn remember(&mut self, reply: Option<io::Result<Reply>>, leaving: bool) {
        self.ended = Some(match reply {
            Some(Ok(Reply::Ended {
                generation,
                reason,
                teardown_ok,
            })) if generation == self.generation => {
                self.reason = Some(reason);
                if teardown_ok {
                    Ok(())
                } else {
                    Err(io::Error::other("teardown-failed"))
                }
            }
            Some(Ok(Reply::Left {})) if leaving => Ok(()),
            Some(Ok(other)) => Err(reply_error(other)),
            Some(Err(error)) => {
                self.reason = Some(error.to_string());
                Err(error)
            }
            None => {
                self.reason = Some("owner-unavailable".into());
                Err(unavailable())
            }
        });
    }
    async fn report_end(&mut self, signals: &mut Signals) -> io::Result<()> {
        if let Some(reason) = self.reason.take() {
            let message = format!("pinfold: {}", ended_line(&reason, &self.generation));
            forward_diagnostics(&message, signals).await?;
        }
        Ok(())
    }
    fn end_result(&self) -> io::Result<()> {
        match self.ended.as_ref().expect("observed lease departure") {
            Ok(()) => Ok(()),
            Err(error) => Err(io::Error::new(error.kind(), error.to_string())),
        }
    }
    async fn ended(&mut self) -> io::Result<()> {
        while self.ended.is_none() {
            let reply = self.replies.recv().await;
            if matches!(&reply, Some(Ok(Reply::Draining { generation })) if generation == &self.generation)
            {
                self.draining = true;
                return Ok(());
            } else {
                self.remember(reply, false);
            }
        }
        self.end_result()
    }
    async fn leave(mut self, signals: &mut Signals) -> io::Result<()> {
        let deadline = Instant::now() + CONTROL;
        let mut acknowledged = self.draining;
        if self.ended.is_none() {
            let _ = wire::write::<Request>(&mut self.writer, Request::Leave {}).await;
            loop {
                let reply = tokio::select! {
                    biased;
                    reply = self.replies.recv() => reply,
                    _ = signals.recv() => break,
                    _ = tokio::time::sleep_until(deadline), if !acknowledged => {
                        self.ended = Some(Err(timed_out())); break;
                    },
                };
                if matches!(&reply, Some(Ok(Reply::Draining { generation })) if generation == &self.generation)
                {
                    acknowledged = true;
                    continue;
                }
                self.remember(reply, true);
                break;
            }
        }
        let reported = self.report_end(signals).await;
        self.reader.abort();
        let _ = (&mut self.reader).await;
        if signals.last().is_some() && self.ended.is_none() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        self.end_result().and(reported)
    }
}

async fn admit(
    root: &Path,
    candidate: &io::Result<Context>,
    intent: Intent,
    signals: &mut Signals,
    executable: &File,
) -> io::Result<Option<Lease>> {
    crate::config::check_roots_outside(root)?;
    let _maintenance = maintenance(root, signals).await?;
    let mut noticed = false;
    loop {
        let (launch, deadline, discovered) = locked_discovery(root, signals, &mut noticed).await?;
        if let Some(locator) = discovered {
            let mount = match probe_reply(root, &locator, signals, deadline).await {
                Ok(Reply::Compatible { mount }) => mount,
                Ok(Reply::Draining { generation })
                    if Some(&generation) == locator.generation.as_ref() =>
                {
                    wait_name(&locator.name, signals, None).await?;
                    continue;
                }
                _ if retired_or_removing(&locator)? => {
                    wait_name(&locator.name, signals, None).await?;
                    continue;
                }
                Ok(other) => return Err(reply_error(other)),
                Err(error) => return Err(error),
            };
            let Resolved {
                snapshot, config, ..
            } = resolve_spec(root, Some(mount), false, signals).await?;
            candidate
                .as_ref()
                .map_err(|error| io::Error::new(error.kind(), error.to_string()))?
                .check_worktree(config.mount)?;
            let generation = locator.generation.clone().ok_or_else(unavailable)?;
            let request = match intent {
                Intent::Join => Request::Join {
                    root: root.into(),
                    generation,
                    snapshot,
                },
                Intent::Keep | Intent::KeepRex => Request::Keep {
                    root: root.into(),
                    generation,
                    snapshot,
                    rex: matches!(intent, Intent::KeepRex),
                },
            };
            let reply_bound = matches!(intent, Intent::KeepRex).then_some(rex::REPLY_DEADLINE);
            let mut launch = Some(launch);
            let Some((stream, reply)) = admission(
                &locator,
                request,
                signals,
                deadline,
                reply_bound,
                &mut launch,
            )
            .await?
            else {
                continue;
            };
            match reply {
                Reply::Admitted { name, generation } => {
                    return Ok(Some(Lease::new(stream, name, generation, config.mount)));
                }
                Reply::Kept { rex, .. } => {
                    drop(launch);
                    let _ = forward_diagnostics("pinfold start: already running", signals).await;
                    let _ = rex::report(rex, signals).await;
                    return Ok(None);
                }
                Reply::Error { reason, fields } if reason == "config-changed" => {
                    return Err(join_changed(&fields, &locator, &config));
                }
                other => return Err(reply_error(other)),
            }
        }
        let resolved = resolve_spec(root, None, true, signals).await?;
        candidate
            .as_ref()
            .map_err(|error| io::Error::new(error.kind(), error.to_string()))?
            .check_worktree(resolved.config.mount)?;
        let resolved = read_op(resolved, signals).await?;
        let mount = resolved.config.mount;
        let (mut stream, mut diagnostics) = spawn_owner(
            &resolved.snapshot,
            &resolved.values,
            &launch,
            executable,
            &_maintenance,
        )?;
        let sent = wire::write::<Request>(
            &mut stream,
            Request::Bootstrap {
                root: root.into(),
                intent,
                snapshot: resolved.snapshot,
                op_values: OpValues::new(&resolved.values),
            },
        )
        .await;
        if let Err(error) = sent {
            drop(stream);
            bootstrap_diagnostics(&mut diagnostics, signals).await?;
            return Err(error);
        }
        let mut draining = None;
        let reply = loop {
            let reply = tokio::select! {
                biased;
                reply = async {
                    if draining.is_some() {
                        wire::read::<Reply>(&mut stream, true).await
                    } else {
                        timeout_at(Instant::now() + CONTROL, wire::read::<Reply>(&mut stream, true))
                            .await.map_err(|_| timed_out()).and_then(|reply| reply)
                    }
                } => reply,
                _ = signals.recv() => break Err(io::ErrorKind::Interrupted.into()),
            };
            match reply {
                Ok(Reply::Starting {}) => continue,
                Ok(Reply::Draining { generation })
                    if runs::valid_id(&generation)
                        && draining
                            .as_ref()
                            .is_none_or(|observed| observed == &generation) =>
                {
                    draining = Some(generation);
                }
                Ok(Reply::Ended { ref generation, .. })
                    if draining
                        .as_ref()
                        .is_some_and(|observed| observed != generation) =>
                {
                    break Err(protocol());
                }
                reply => break reply,
            }
        };
        // EOF cancels uncommitted bootstrap; wait for diagnostic drain without
        // keeping launch open after the child has completed failed cleanup.
        let reply = match reply {
            Ok(reply) => reply,
            Err(error) => {
                drop(stream);
                bootstrap_diagnostics(&mut diagnostics, signals).await?;
                return Err(error);
            }
        };
        bootstrap_diagnostics(&mut diagnostics, signals).await?;
        match reply {
            Reply::Admitted { name, generation } => {
                return Ok(Some(Lease::new(stream, name, generation, mount)));
            }
            Reply::Kept { rex, .. } => {
                let _ = forward_diagnostics("pinfold start: started", signals).await;
                let _ = rex::report(rex, signals).await;
                return Ok(None);
            }
            other => return Err(reply_error(other)),
        }
    }
}

async fn resolve_spec(
    root: &Path,
    expected_mount: Option<crate::config::ProjectMount>,
    startup: bool,
    signals: &mut Signals,
) -> io::Result<Resolved> {
    let root = root.to_path_buf();
    let (resolved, warnings) = control_work(signals, None, move || {
        let resolved = Snapshot::resolve(&root, expected_mount, None, startup)?;
        let warnings = if startup {
            let project = state::project_id(&root);
            let image = resolved.plan.image.as_deref().ok_or_else(unavailable)?;
            let found = crate::core::image::resolve_image(image)?;
            let mut warnings =
                launch::outdated_images(&resolved.config, &project, image, found.as_ref())?;
            warnings.extend(launch::disk_size_notices(&resolved.plan, &project)?);
            warnings
        } else {
            Vec::new()
        };
        Ok((resolved, warnings))
    })
    .await?;
    for warning in warnings {
        forward_diagnostics(&warning, signals).await?;
    }
    Ok(resolved)
}

/// Read the start's `op` values, the last check before its owner is
/// spawned, so a join or a refused start never waits on 1Password.
async fn read_op(mut resolved: Resolved, signals: &mut Signals) -> io::Result<Resolved> {
    if !resolved.plan.reads_op() {
        return Ok(resolved);
    }
    control_work(signals, None, move || {
        resolved.values.read_op(&resolved.plan);
        resolved
            .plan
            .check_variables(&resolved.values)
            .map_err(io::Error::other)?;
        Ok(resolved)
    })
    .await
}

struct Diagnostics {
    stop: watch::Sender<bool>,
    worker: tokio::task::JoinHandle<io::Result<Vec<u8>>>,
}

fn spawn_owner(
    snapshot: &Snapshot,
    values: &crate::core::plan::Values,
    launch: &File,
    executable: &File,
    maintenance: &File,
) -> io::Result<(UnixStream, Diagnostics)> {
    let (client, owner) = {
        let _guard = crate::core::process::fork_guard();
        std::os::unix::net::UnixStream::pair()?
    };
    client.set_nonblocking(true)?;
    let client = UnixStream::from_std(client)?;
    let descriptors = [
        owner.as_raw_fd(),
        launch.as_raw_fd(),
        executable.as_raw_fd(),
        maintenance.as_raw_fd(),
    ];
    let guard = crate::core::process::fork_guard();
    let inherited = crate::core::process::open_descriptors(&guard)?;
    let mut command = Command::new(std::env::current_exe()?);
    command
        .arg("__project-owner")
        .args(descriptors.map(|fd| fd.to_string()))
        .env_clear()
        .envs(snapshot.owner_environment(values))
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    unsafe {
        command.pre_exec(move || {
            if libc::setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            for &fd in inherited.iter().filter(|fd| **fd >= 3) {
                // Mark unrelated inherited descriptors close-on-exec; keep the
                // stdlib spawn-error pipe alive until exec itself succeeds.
                if libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) < 0
                    && io::Error::last_os_error().raw_os_error() != Some(libc::EBADF)
                {
                    return Err(io::Error::last_os_error());
                }
            }
            for fd in descriptors {
                if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    let mut child = command.spawn()?;
    drop(guard);
    drop((owner, command));
    let stderr = child.stderr.take().ok_or_else(unavailable)?;
    let stderr = File::from(OwnedFd::from(stderr));
    // ChildStderr is a pipe, not a UnixStream; AsyncFd reads the retained fd.
    crate::core::pipe::nonblocking(&stderr, "owner diagnostics")?;
    let (stop, mut stopping) = watch::channel(false);
    let worker = tokio::spawn(async move {
        let mut kept = Vec::new();
        // SAFETY: the owned pipe keeps the registered descriptor stable.
        let reader = unsafe { tokio::io::unix::AsyncFd::register(stderr) }?;
        loop {
            let mut ready = tokio::select! {
                ready = reader.readable() => ready?,
                _ = stopping.changed() => {
                    crate::core::process::drain(&mut Some(reader.get_ref()), &mut kept, Some(65536))?;
                    break;
                },
            };
            let mut bytes = [0u8; 4096];
            let read = ready.try_io(|fd| fd.get_ref().read(&mut bytes));
            match read {
                Ok(Ok(0)) => break,
                Ok(Err(error)) => return Err(error),
                Ok(Ok(n)) => {
                    kept.extend_from_slice(&bytes[..n.min(65536usize.saturating_sub(kept.len()))])
                }
                Err(_) => {}
            }
        }
        Ok(kept)
    });
    Ok((client, Diagnostics { stop, worker }))
}

async fn bootstrap_diagnostics(drain: &mut Diagnostics, signals: &mut Signals) -> io::Result<()> {
    let _ = drain.stop.send(true);
    let bytes = (&mut drain.worker)
        .await
        .map_err(|_| unavailable_at("diagnostics"))??;
    if bytes.is_empty() {
        return Ok(());
    }
    // The owner's stderr is lines; only their contents are escaped.
    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<_> = text
        .strip_suffix('\n')
        .unwrap_or(&text)
        .split('\n')
        .map(terminal_text)
        .collect();
    write_diagnostics(lines.join("\n"), signals).await
}

pub(crate) async fn forward_diagnostics(text: &str, signals: &mut Signals) -> io::Result<()> {
    if text.is_empty() {
        return Ok(());
    }
    write_diagnostics(terminal_text(text), signals).await
}

async fn write_diagnostics(text: String, signals: &mut Signals) -> io::Result<()> {
    let mut escaped = text.into_bytes();
    escaped.push(b'\n');
    let cancel = Arc::new(AtomicBool::new(false));
    let worker_cancel = cancel.clone();
    let mut worker = tokio::task::spawn_blocking(move || {
        let mut stderr =
            crate::core::process::StdioRelay::new(2, false).map_err(|_| output_failure())?;
        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        crate::core::pipe::write_all(
            &mut stderr,
            &escaped,
            deadline,
            Some(&worker_cancel),
            "owner diagnostics",
        )
        .map_err(|_| output_failure())?;
        stderr.close();
        while !stderr.finished().map_err(|_| output_failure())? {
            if worker_cancel.load(Ordering::Acquire) || std::time::Instant::now() >= deadline {
                return Err(output_failure());
            }
            nix::poll::poll(&mut [], 10u16).map_err(|_| output_failure())?;
        }
        Ok(())
    });
    tokio::select! {
        biased;
        result = &mut worker => result.map_err(|_| output_failure())?,
        _ = signals.recv() => {
            cancel.store(true, Ordering::Release);
            let _ = worker.await;
            Err(io::ErrorKind::Interrupted.into())
        }
    }
}

async fn setup_answer(message: String, signals: &mut Signals) -> io::Result<Option<String>> {
    // Reopen stdin's terminal so nonblocking reads leave its shared flags alone.
    let terminal = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY | libc::O_NOFOLLOW)
        .open(nix::unistd::ttyname(io::stdin())?)?;
    let original = nix::sys::stat::fstat(io::stdin())?;
    let opened = nix::sys::stat::fstat(&terminal)?;
    if original.st_dev != opened.st_dev || original.st_ino != opened.st_ino {
        return Err(io::Error::other("terminal changed during project setup"));
    }
    // SAFETY: this handle owns the nonblocking terminal descriptor.
    let reader = unsafe { tokio::io::unix::AsyncFd::register(terminal) }?;
    forward_diagnostics(&message, signals).await?;
    // One byte per read: input after the newline belongs to the next prompt or the guest.
    let mut answer = Vec::new();
    loop {
        let mut byte = [0];
        let count = tokio::select! {
            biased;
            _ = signals.recv() => return Err(io::ErrorKind::Interrupted.into()),
            result = reader.async_io(tokio::io::Interest::READABLE, |mut tty| tty.read(&mut byte)) => result?,
        };
        match byte[0] {
            _ if count == 0 => return Ok(None),
            b'\n' => break,
            _ if answer.len() >= 4096 => {
                return Err(io::Error::other("terminal answer is too long"));
            }
            byte => answer.push(byte),
        }
    }
    let line =
        String::from_utf8(answer).map_err(|_| io::Error::other("terminal answer is not UTF-8"))?;
    Ok(Some(line.trim().to_owned()))
}

async fn confirm_setup(message: String, signals: &mut Signals) -> io::Result<bool> {
    Ok(setup_answer(format!("{message} [Y/n]"), signals)
        .await?
        .is_some_and(|answer| {
            answer.is_empty()
                || answer.eq_ignore_ascii_case("y")
                || answer.eq_ignore_ascii_case("yes")
        }))
}

/// First-run setup for `-- CMD` (`command`) and `start` (`None`): each saved
/// setting in turn, then what the file will hold. `repository` is
/// discovery's marker check; setup runs no host Git. `None` when the user
/// declines or closes the terminal.
async fn confirm_first_run(
    root: &Path,
    repository: bool,
    command: Option<&str>,
    signals: &mut Signals,
) -> io::Result<Option<(String, ProjectMount)>> {
    let Some(profile) = setup_profile(signals).await? else {
        return Ok(None);
    };
    let Some(mount) = setup_mount(root, repository, signals).await? else {
        return Ok(None);
    };
    let (path, lines) = crate::config::setup_summary(root, &profile, mount)?;
    forward_diagnostics(
        &format!(
            "These settings will be saved to {}:",
            terminal_text(&path.to_string_lossy())
        ),
        signals,
    )
    .await?;
    for line in lines {
        forward_diagnostics(&format!("  {line}"), signals).await?;
    }
    let question = match command {
        Some(command) => format!("Save and run {}?", terminal_text(command)),
        None => "Save and start the box?".into(),
    };
    Ok(confirm_setup(question, signals)
        .await?
        .then_some((profile, mount)))
}

/// A set `PINFOLD_PROFILE` decides the profile; otherwise setup asks.
async fn setup_profile(signals: &mut Signals) -> io::Result<Option<String>> {
    let forced = crate::config::override_value("PINFOLD_PROFILE")?;
    let name = match &forced {
        Some(name) => name.clone(),
        None => match setup_answer(
            "Choose a profile (default, base, or a saved profile) [default]".into(),
            signals,
        )
        .await?
        {
            None => return Ok(None),
            Some(name) if name.is_empty() => crate::config::DEFAULT_PROFILE.into(),
            Some(name) => name,
        },
    };
    crate::core::profile::Profile::load(&name)?;
    if forced.is_some() {
        forward_diagnostics(&format!("Profile  {name}  (from PINFOLD_PROFILE)"), signals).await?;
    }
    Ok(Some(name))
}

/// macOS asks for the project mount; Linux has only disks and states it.
async fn setup_mount(
    root: &Path,
    repository: bool,
    signals: &mut Signals,
) -> io::Result<Option<ProjectMount>> {
    if !cfg!(target_os = "macos") {
        // A Linux project is always a Git checkout.
        forward_diagnostics(
            "Files    disk  (the only kind on Linux; a new disk starts empty)",
            signals,
        )
        .await?;
        return Ok(Some(ProjectMount::default_kind()));
    }
    let share = if repository {
        "  share  the box edits this folder directly, including .git"
    } else {
        "  share  the box edits this folder directly"
    };
    for line in [
        format!(
            "Files for the box in {}:",
            terminal_text(&root.to_string_lossy())
        ),
        share.into(),
        "  disk   the box works on an isolated disk; a new disk starts empty".into(),
    ] {
        forward_diagnostics(&line, signals).await?;
    }
    let Some(answer) = setup_answer("Choose [share/disk] (share)".into(), signals).await? else {
        return Ok(None);
    };
    match answer.to_ascii_lowercase().as_str() {
        "" | "share" => Ok(Some(ProjectMount::Share)),
        "disk" => Ok(Some(ProjectMount::Disk)),
        _ => Err(io::Error::other(format!(
            "unknown files choice \"{}\"; answer share or disk",
            terminal_text(&answer)
        ))),
    }
}

fn missing_image(result: &io::Result<Option<Lease>>) -> Option<&launch::MissingManagedImage> {
    result.as_ref().err()?.get_ref()?.downcast_ref()
}

async fn run_setup_build(cwd: &Path, signals: &mut Signals) -> io::Result<()> {
    use crate::core::process::AsyncCommandGuard;
    use nix::sys::signal::{Signal, killpg};
    use nix::unistd::Pid;
    let mut command = tokio::process::Command::new(std::env::current_exe()?);
    command
        .arg("build")
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    command.as_std_mut().process_group(0);
    let mut child = command.kill_on_drop(true).spawn_guarded()?;
    let group = Pid::from_raw(child.id().expect("just spawned") as i32);
    // The build's group is in the background, where `stty tostop` would stop
    // its terminal writes. This foreground client writes them instead.
    let mut relay = tokio::spawn(relay_output(child.stderr.take().expect("piped stderr")));
    let status = tokio::select! {
        biased;
        _ = signals.recv() => {
            // TERM lets the Linux builder retire its VM on cancellation.
            let _ = killpg(group, Signal::SIGTERM);
            child.wait().await?;
            relay.abort();
            return Err(io::ErrorKind::Interrupted.into());
        }
        status = child.wait() => status?,
    };
    tokio::select! {
        biased;
        _ = signals.recv() => {
            relay.abort();
            return Err(io::ErrorKind::Interrupted.into());
        }
        relayed = &mut relay => relayed
            .map_err(|_| io::Error::other("build output relay failed"))?
            .map_err(|error| io::Error::other(format!("build output relay failed: {error}")))?,
    }
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(
            "the build failed; the project box did not start",
        ))
    }
}

async fn relay_output(mut source: tokio::process::ChildStderr) -> io::Result<()> {
    use tokio::io::{AsyncReadExt, Interest, unix::AsyncFd};
    let relay = crate::core::process::StdioRelay::new(2, false)?;
    // SAFETY: the relay owns its pipe endpoint until `into_inner`.
    let mut sink = unsafe { AsyncFd::register_with_interest(relay, Interest::WRITABLE) }?;
    let mut bytes = [0; 8192];
    loop {
        let count = source.read(&mut bytes).await?;
        if count == 0 {
            break;
        }
        let mut rest = &bytes[..count];
        while !rest.is_empty() {
            let written = sink
                .async_io_mut(Interest::WRITABLE, |relay| io::Write::write(relay, rest))
                .await?;
            if written == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
            rest = &rest[written..];
        }
    }
    let mut relay = sink.into_inner();
    relay.close();
    while !relay.finished()? {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    Ok(())
}

pub(crate) fn run(args: &[String]) -> io::Result<i32> {
    if args.first().is_none_or(String::is_empty) {
        return Err(io::Error::other(
            "expected a command after --. Try `pinfold -- sh` or `pinfold -- pi`.",
        ));
    }
    client(Some(args))
}
pub(crate) fn start(args: &[String]) -> io::Result<i32> {
    if !args.is_empty() {
        return Err(cli::usage("start", "start takes no arguments"));
    }
    client(None)
}
const OPTIONAL_LOCKS_WARNING: &str = "pinfold: git-optional-locks: host `git status` can refresh the index when optional locks are enabled, which can make box commits record files as deleted; set GIT_OPTIONAL_LOCKS=0.";

fn client(args: Option<&[String]>) -> io::Result<i32> {
    let executor = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    executor.block_on(async {
        let mut signals = Signals::with_hangup()?;
        let label = if args.is_some() { "pinfold" } else { "pinfold start" };
        let result = async {
        let executable = close_only(crate::update::working()?);
        let cwd = state::canonical(&std::env::current_dir()?)?;
        let candidate = Context::candidate(&cwd);
        let root = match &candidate {
            Ok(context) => context.root.clone(),
            Err(error) => match recorded_root(&cwd)? {
                Some(root) => root,
                _ => return Err(io::Error::new(error.kind(), error.to_string())),
            },
        };
        check_linux_mount(&root)?;
        launch::utf8(&root, "project root")?;
        let intent = if args.is_some() { Intent::Join } else if rex::wanted() { Intent::KeepRex } else { Intent::Keep };
        let discover = || -> io::Result<Context> {
            let current = Context::discover(&cwd)?;
            if current.root != root {
                return Err(io::Error::other("git-discovery: project root changed"));
            }
            Ok(current)
        };
        // Prompts read lines; a noncanonical terminal is treated as redirected.
        let interactive = io::stdin().is_terminal()
            && io::stdout().is_terminal() && io::stderr().is_terminal()
            && nix::sys::termios::tcgetattr(io::stdin()).is_ok_and(|settings| {
                settings.local_flags.contains(nix::sys::termios::LocalFlags::ICANON)
            });
        let mut admitted = admit(&root, &candidate, intent, &mut signals, &executable).await;
        let mut set_up = false;
        if interactive
            && admitted.as_ref().err().and_then(io::Error::get_ref)
                .is_some_and(|cause| cause.is::<crate::config::NoConfig>())
        {
            // Admission has released its locks. Validate the invoking worktree before
            // offering the share, then rediscover it after the user answers.
            let repository = discover()?.repository;
            let command = args.and_then(|args| args.first()).map(String::as_str);
            let Some((profile, mount)) = confirm_first_run(&root, repository, command, &mut signals).await? else {
                return Ok(125);
            };
            let current = discover()?;
            // No host Git here: a live owner's box may write `.git`. Admission
            // runs the disk's Git check and compares the owner after the save.
            current.check_metadata(mount)?;
            if !crate::config::create(&root, Some((&profile, mount)))?.1 {
                return Err(io::Error::other("project configuration appeared during setup; run the command again"));
            }
            set_up = true;
            if mount == ProjectMount::Disk && let Ok(exe) = crate::update::installed() {
                let _ = crate::update::link_helper(&exe);
                if crate::update::helper_on_path().is_none() {
                    let line = format!("Git needs git-remote-pinfold on PATH for this disk project: {}", crate::update::link_remedy(&exe));
                    forward_diagnostics(&line, &mut signals).await?;
                }
            }
            admitted = admit(&root, &Ok(current), intent, &mut signals, &executable).await;
        }
        // `start` offers a build only right after its own setup (Configuration).
        if interactive && (args.is_some() || set_up) && let Some(missing) = missing_image(&admitted) {
            discover()?.check_worktree(missing.mount)?;
            let message = format!("The project image {} is missing. Build it now?", missing.reference);
            if !confirm_setup(message, &mut signals).await? {
                return Ok(125);
            }
            let candidate = Ok(discover()?);
            let checked = admit(&root, &candidate, intent, &mut signals, &executable).await;
            admitted = if missing_image(&checked) == Some(missing) {
                run_setup_build(&cwd, &mut signals).await?;
                let candidate = Ok(discover()?);
                admit(&root, &candidate, intent, &mut signals, &executable).await
            } else {
                checked
            };
        }
        let mut lease = match admitted {
            Ok(Some(lease)) => lease,
            Ok(None) => { clean::maintain(); return Ok(0); },
            Err(_error) if signals.last().is_some() => return Ok(128 + signals.last().expect("received signal") as i32),
            Err(error) => {
                if !is_output_failure(&error) {
                    let report = format!("{label}: {error}");
                    let _ = forward_diagnostics(&report, &mut signals).await;
                    if let Some(signal) = signals.last() { return Ok(128 + signal as i32); }
                }
                return Ok(125);
            },
        };
        crate::update::notice();
        if lease.mount == ProjectMount::Share && std::env::var_os("GIT_OPTIONAL_LOCKS").is_none_or(|value| value != "0") {
            // A failed write is not fatal, but a signal received during it is.
            let _ = forward_diagnostics(OPTIONAL_LOCKS_WARNING, &mut signals).await;
            if signals.last().is_some() {
                return finish_client(lease, Ok(125), None, &mut signals).await;
            }
        }
        let argv = args.expect("join has a command").to_vec();
        let guest = state::guest_root(lease.mount, &root);
        let name = lease.name.clone();
        let tty = io::stdin().is_terminal() && io::stdout().is_terminal();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = cancel.clone();
        let mut exec = tokio::task::spawn_blocking(move || {
            let relative = cwd.strip_prefix(&root)
                .map_err(|_| io::Error::other("working directory is outside the project"))?;
            runtime::exec(&name, &ExecContext {
                project_directory: Some((&guest, relative)), tty, agent: Some(&argv[0]), cancel: Some(&worker_cancel),
                stdio: None,
            }, &argv)
        });
        let (result, exec_finished, completed) = tokio::select! {
            biased;
            result = &mut exec => {
                let result = result.map_err(|_| io::Error::other("command execution worker failed")).and_then(|r| r).map(cli::exit_code);
                let completed = result.as_ref().ok().copied();
                (result, true, completed)
            },
            _ = lease.ended() => (Ok(125), false, None),
            signal = signals.recv() => (Ok(128 + signal as i32), false, None),
        };
        cancel.store(true, Ordering::SeqCst);
        crate::core::runtime::terminal::cancel();
        if !exec_finished {
            // The transport itself can already have observed native completion.
            if let Ok(Ok(status)) = exec.await {
                let code = cli::exit_code(status);
                return finish_client(lease, Ok(code), Some(code), &mut signals).await;
            }
        }
        finish_client(lease, result, completed, &mut signals).await
        }.await;
        match result {
            Ok(code) => Ok(code),
            Err(error) => {
                let _ = forward_diagnostics(&format!("{label}: {error}"), &mut signals).await;
                Ok(signals.last().map_or(125, |signal| 128 + signal as i32))
            }
        }
    })
}
async fn finish_client(
    lease: Lease,
    result: io::Result<i32>,
    completed: Option<i32>,
    signals: &mut Signals,
) -> io::Result<i32> {
    let leave = lease.leave(signals).await;
    let code = match result {
        Ok(code) => code,
        Err(error) => {
            let _ = forward_diagnostics(&format!("pinfold: command: {error}"), signals).await;
            125
        }
    };
    match leave {
        Err(error) => {
            if error.kind() != io::ErrorKind::Interrupted || signals.last().is_none() {
                let _ = forward_diagnostics(&format!("pinfold: leave: {error}"), signals).await;
            }
        }
        Ok(()) if signals.last().is_none() => clean::maintain(),
        Ok(()) => {}
    }
    Ok(completed.unwrap_or_else(|| signals.last().map_or(code, |signal| 128 + signal as i32)))
}

pub(crate) fn owner(args: &[String]) -> io::Result<i32> {
    let descriptors: Vec<i32> = args
        .iter()
        .map(|arg| arg.parse().map_err(|_| protocol()))
        .collect::<io::Result<_>>()?;
    if descriptors.len() != 4
        || descriptors.iter().any(|fd| *fd < 3)
        || descriptors
            .iter()
            .copied()
            .collect::<std::collections::BTreeSet<_>>()
            .len()
            != 4
    {
        return Err(protocol());
    }
    // Rearm before constructing a runtime or spawning any worker/helper.
    for fd in &descriptors {
        if unsafe { libc::fcntl(*fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            return Err(protocol());
        }
    }
    if nix::unistd::getsid(None) != Ok(nix::unistd::getpid()) {
        return Err(protocol());
    }
    let mut files = descriptors
        .into_iter()
        .map(|fd| unsafe { File::from_raw_fd(fd) });
    let socket = std::os::unix::net::UnixStream::from(OwnedFd::from(files.next().expect("socket")));
    wire::peer(&socket)?;
    socket.set_nonblocking(true)?;
    let launch = files.next().expect("launch");
    let executable = files.next().expect("executable");
    let maintenance = files.next().expect("maintenance");
    tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?.block_on(async move {
        let mut signals = Signals::with_hangup()?;
        let mut stream = UnixStream::from_std(socket)?;
        let Request::Bootstrap { root, intent, snapshot, op_values } = wire::read::<Request>(&mut stream, false).await? else { return Err(protocol()) };
        if state::canonical(&root)? != root { return Err(protocol()); }
        let own_executable = crate::update::working()?;
        let own_maintenance = ownership::project_lock(&state::project_id(&root))?;
        same_file(&executable, &own_executable)?;
        same_file(&maintenance, &own_maintenance)?;
        same_file(&launch, &ownership::open_lock(&launch_key(&root))?)?;
        if unsafe { libc::flock(launch.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } < 0 { return Err(protocol()); }
        drop((executable, maintenance));
        let (events, mut received) = mpsc::channel(64);
        let (reader, mut writer) = stream.into_split();
        let initial = tokio::spawn(watch_departure(reader, 0, events.clone()));
        let mut heartbeat = tokio::time::interval(Duration::from_secs(2));
        let mut launch = Some(launch);
        let mut owned_box = None;
        let mut owned_name = None;
        let result = async {
        let setup_cancel = Arc::new(AtomicBool::new(false));
        let setup_flag = setup_cancel.clone();
        let setup_root = root.clone();
        let expected_mount = Some(snapshot.project_mount());
        let values = snapshot.values(op_values).map_err(|_| protocol())?;
        let mut resolving = tokio::task::spawn_blocking(move || {
            crate::core::process::with_cancellation(setup_flag, || Snapshot::resolve(&setup_root, expected_mount, Some(values), true))
        });
        let setup = loop { tokio::select! {
            biased;
            _ = received.recv() => { setup_cancel.store(true, Ordering::Release); let _ = resolving.await; break Err(io::Error::from(io::ErrorKind::Interrupted)) },
            _ = signals.recv() => { setup_cancel.store(true, Ordering::Release); let _ = resolving.await; break Err(io::Error::from(io::ErrorKind::Interrupted)) },
            _ = heartbeat.tick() => { let _ = wire::write::<Reply>(&mut writer, Reply::Starting {}).await; },
            resolved = &mut resolving => break resolved.map_err(|_| io::Error::other("configuration worker failed")).and_then(|r| r),
        }};
        let resolved = setup?;
        let fields = snapshot.differences(&resolved.snapshot);
        if !fields.is_empty() {
            wire::write::<Reply>(&mut writer, Reply::Error { reason: "config-changed".into(), fields }).await?;
            return Ok(125);
        }
        let plan = resolved.plan;
        let mut locator = Locator { version: 1, root: root.clone(), name: plan.name.clone(), generation: None, mount: resolved.snapshot.project_mount() };
        owned_name = Some(locator.name.clone());
        locator.publish()?;
        let (cancel, cancelled) = watch::channel(false);
        let (control_tx, mut control_rx) = tokio::sync::oneshot::channel();
        let mut control_open = true;
        let mut accept_open = true;
        let mut control: Option<(String, crate::core::process::Listener)> = None;
        let mut startup_tasks = tokio::task::JoinSet::new();
        let mut stop_waiters: Vec<UnixStream> = Vec::new();
        let mut stop_requested = false;
        let mut disconnected = false;
        let image_id = resolved.snapshot.image_id().ok_or_else(unavailable)?.to_string();
        let values = resolved.values;
        let started = {
        let startup = Box::up_project(&plan, &values, resolved.config.profile, &image_id, &mut signals, cancelled, control_tx);
        tokio::pin!(startup);
        loop { tokio::select! {
            biased;
            result = &mut startup => break result,
            bound = &mut control_rx, if control_open => {
                control_open = false;
                if let Ok(bound) = bound { control = Some(bound); }
            },
            Some(event) = received.recv() => match event {
                Event::Depart { .. } if !disconnected => { let _ = cancel.send(true); disconnected = true; }
                Event::Depart { .. } => {}
                Event::Request { stream, request } => {
                    if let Some((generation, _)) = control.as_ref() {
                        if handle_startup_request(stream, *request, &root, generation, stop_requested, &mut stop_waiters).await {
                            stop_requested = true;
                            let _ = cancel.send(true);
                        }
                    } else {
                        let mut stream = stream;
                        let _ = wire::write::<Reply>(&mut stream, Reply::error("session-protocol")).await;
                    }
                }
            },
            Some(_) = startup_tasks.join_next(), if !startup_tasks.is_empty() => {},
            _ = heartbeat.tick() => { let _ = wire::write::<Reply>(&mut writer, Reply::Starting {}).await; },
            accepted = accept_control(control.as_ref().map(|(_, listener)| listener)), if control.is_some() && accept_open => {
                queue_accepted(accepted, &mut accept_open, &mut startup_tasks, &events).await;
            },
        }}
        };
        if control.is_none() && control_open
            && let Ok(bound) = control_rx.try_recv()
        {
            control = Some(bound);
        }
        // Admission compares the encoded snapshot; the started proxy holds its own headers.
        drop(values);
        let box_ = match started {
            Ok(box_) => {
                // The box holds its own copy through teardown and drops it first;
                // every locator removal follows, so a `stop` that saw the owner
                // leave finds the project lock free.
                drop(own_maintenance);
                box_
            }
            Err(error) => {
                // Keep project state if startup already created a project disk so
                // `disk list` and `clean --idle` retain its origin; early owner
                // refusals create neither disks nor `state.json`.
                if project_disks_exist(&root).unwrap_or(true) {
                    let _ = state::record_run(&root);
                }
                drop(own_maintenance);
                // The locator is bootstrap evidence only; failed core cleanup
                // keeps the durable claim for checked recovery.
                let cleanup = ownership::record(&plan.name).and_then(|record| {
                    let clean = record.is_none();
                    if clean { locator.remove()?; }
                    Ok(clean)
                });
                let teardown_ok = matches!(cleanup, Ok(true));
                startup_tasks.abort_all();
                while startup_tasks.join_next().await.is_some() {}
                if let Some((generation, _)) = control.as_ref() {
                    notify_stopped(&mut stop_waiters, &mut received, &root, generation, teardown_ok).await;
                }
                cleanup?;
                use crate::core::r#box::UpError;
                // A refusal whose detail pinfold wrote travels as `box up`
                // would print it; any other, which can carry a tool's
                // output, as its token alone.
                let reply = match &error {
                    UpError::Refused(refusal) if refusal.reason.authored() => Reply::Refused { reason: refusal.reason.token(), detail: refusal.detail.clone() },
                    UpError::Refused(refusal) => Reply::error(refusal.reason.token()),
                    UpError::Control | UpError::Signal => Reply::error("stopped"),
                    UpError::Other(_) => Reply::error("owner-unavailable"),
                };
                let _ = wire::write::<Reply>(&mut writer, reply).await;
                // The client may still drain this owner's stderr, so the
                // detail is not reported there too.
                if matches!(error, UpError::Refused(_)) { return Ok(125); }
                return Err(error.into());
            }
        };
        let (_, listener) = control.expect("up_project binds control socket");
        let box_ = owned_box.insert(box_);
        let run_id = box_.run_id.clone();
        let recorded = state::record_run(&root).and_then(|()| {
            locator.generation = Some(run_id.clone());
            locator.publish()
        });
        let stopped = if let Err(error) = recorded {
            Some(Err(error))
        } else if stop_requested || disconnected {
            Some(Ok(Shutdown::Signal))
        } else {
            let checking = timeout_at(Instant::now() + CONTROL, box_.ended_if_ready());
            tokio::pin!(checking);
            loop { tokio::select! {
                biased;
                _ = signals.recv() => break Some(Ok(Shutdown::Signal)),
                Some(event) = received.recv() => match event {
                    Event::Depart { .. } => break Some(Ok(Shutdown::Signal)),
                    Event::Request { stream, request } => {
                        if handle_startup_request(stream, *request, &root, &run_id, false, &mut stop_waiters).await {
                            break Some(Ok(Shutdown::Signal));
                        }
                    }
                },
                result = &mut checking => break result.map_err(|_| timed_out()).and_then(|result| result).transpose(),
                Some(_) = startup_tasks.join_next(), if !startup_tasks.is_empty() => {},
                _ = heartbeat.tick() => { let _ = wire::write::<Reply>(&mut writer, Reply::Starting {}).await; },
                accepted = listener.accept(), if accept_open => {
                    queue_accepted(accepted, &mut accept_open, &mut startup_tasks, &events).await;
                },
            }}
        };
        let relay = rex::Rex::new(&plan.name, &state::project_id(&root));
        // A first start's Rex setup yields to stop, box exit, a signal or the client leaving.
        let (stopped, status) = if stopped.is_none() && matches!(intent, Intent::KeepRex) {
            let request = relay.request();
            tokio::pin!(request);
            loop { tokio::select! {
                biased;
                reason = box_.ended() => break (Some(reason), None),
                _ = signals.recv() => break (Some(Ok(Shutdown::Signal)), None),
                Some(event) = received.recv() => match event {
                    Event::Depart { .. } => break (Some(Ok(Shutdown::Signal)), None),
                    Event::Request { stream, request } => {
                        if handle_startup_request(stream, *request, &root, &run_id, false, &mut stop_waiters).await {
                            break (Some(Ok(Shutdown::Signal)), None);
                        }
                    }
                },
                status = &mut request => break (None, status),
                Some(_) = startup_tasks.join_next(), if !startup_tasks.is_empty() => {},
                _ = heartbeat.tick() => { let _ = wire::write::<Reply>(&mut writer, Reply::Starting {}).await; },
                accepted = listener.accept(), if accept_open => {
                    queue_accepted(accepted, &mut accept_open, &mut startup_tasks, &events).await;
                },
            }}
        } else { (stopped, None) };
        if let Some(reason) = stopped {
            let mut box_ = owned_box.take().expect("owned box");
            let (drain_done, drain) = spawn_drain(
                listener,
                accept_open,
                startup_tasks,
                events,
                &mut received,
                root.clone(),
                run_id.clone(),
            );
            relay.close().await;
            let _ = wire::write::<Reply>(&mut writer, Reply::Draining { generation: run_id.clone() }).await;
            let reason_name = reason.as_ref().map_or("owner-unavailable", |reason| {
                if *reason == Shutdown::Signal { "stopped" } else { reason.as_str() }
            });
            let down = box_.down(reason.as_ref().ok().map(Shutdown::terminal)).await
                .and_then(|()| locator.remove());
            if down.is_err() { runs::write_teardown_failure(&run_id); }
            for mut waiter in stop_waiters {
                let _ = wire::write::<Reply>(&mut waiter, Reply::Stopped { generation: run_id.clone(), teardown_ok: down.is_ok() }).await;
            }
            let _ = drain_done.send(Some(down.is_ok()));
            let _ = drain.await;
            let reason_name = if box_.audit_failed() { "audit-log" } else { reason_name };
            let _ = wire::write::<Reply>(&mut writer, Reply::Ended {
                generation: run_id.clone(), reason: reason_name.into(), teardown_ok: down.is_ok(),
            }).await;
            reason?;
            down?;
            return Ok(125);
        }
        let mut leases = BTreeMap::new();
        let keep = !matches!(intent, Intent::Join);
        nix::unistd::dup2_stderr(File::options().write(true).open("/dev/null")?)?;
        let box_ = owned_box.take().expect("owned box");
        // Commit before acknowledgement, including when that acknowledgement is lost.
        let reply = if keep { Reply::Kept { name: plan.name.clone(), generation: run_id.clone(), rex: status } }
            else { Reply::Admitted { name: plan.name.clone(), generation: run_id.clone() } };
        let acknowledged = if keep {
            wire::write::<Reply>(&mut writer, reply).await
        } else {
            leases.insert(0, writer);
            wire::write::<Reply>(leases.get_mut(&0).expect("initial lease"), reply).await
        };
        drop(launch.take());
        if !keep && acknowledged.is_err() { leases.remove(&0); }
        serve(box_, &locator, &root, resolved.snapshot, listener, accept_open, startup_tasks, events, &mut received, leases, keep, relay, &mut signals).await
        }.await;
        initial.abort(); let _ = initial.await;
        if result.is_err() {
            let down = match owned_box.as_mut() { Some(box_) => box_.down(None).await, None => Ok(()) };
            if down.is_ok() && let Some(name) = owned_name.as_ref()
                && ownership::record(name)?.is_none()
                && let Some(locator) = read_locator(&root)?
                && locator.name == *name { let _ = locator.remove(); }
            if let Err(error) = down { eprintln!("pinfold: owner cleanup: {}", terminal_text(&error.to_string())); }
        }
        drop(own_executable);
        result
    })
}
fn project_disks_exist(root: &Path) -> io::Result<bool> {
    let id = state::project_id(root);
    for name in state::disk_names(&id) {
        match fs::symlink_metadata(runtime::disk_path(&name)?) {
            Ok(_) => return Ok(true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        }
    }
    Ok(false)
}

fn same_file(a: &File, b: &File) -> io::Result<()> {
    let (a, b) = (a.metadata()?, b.metadata()?);
    if a.dev() != b.dev() || a.ino() != b.ino() {
        return Err(protocol());
    }
    Ok(())
}

enum Event {
    Request {
        stream: UnixStream,
        request: std::boxed::Box<Request>,
    },
    Depart {
        id: u64,
        leave: bool,
        bad: bool,
    },
}

#[allow(clippy::too_many_arguments)]
async fn serve(
    mut box_: Box,
    locator: &Locator,
    root: &Path,
    snapshot: Snapshot,
    listener: crate::core::process::Listener,
    mut accept_open: bool,
    mut tasks: tokio::task::JoinSet<()>,
    events: mpsc::Sender<Event>,
    received: &mut mpsc::Receiver<Event>,
    mut leases: BTreeMap<u64, OwnedWriteHalf>,
    mut keep: bool,
    relay: rex::Rex,
    signals: &mut Signals,
) -> io::Result<i32> {
    let generation = box_.run_id.clone();
    let mut next = 1u64;
    let mut final_leave = None;
    let mut stop_waiters: Vec<UnixStream> = Vec::new();
    let terminal = loop {
        if leases.is_empty() && !keep {
            break Ok(runs::Terminal {
                reason: "sessions-ended",
                detail: None,
            });
        }
        tokio::select! {
            biased;
            reason = box_.ended() => break reason.map(|reason| reason.terminal()),
            _ = signals.recv() => break Ok(Shutdown::Signal.terminal()),
            Some(event) = received.recv() => match event {
                Event::Depart { id, leave, bad } => {
                    if let Some(mut writer) = leases.remove(&id) {
                        if bad { let _ = wire::write::<Reply>(&mut writer, Reply::error("session-protocol")).await; }
                        if leave {
                            if leases.is_empty() && !keep { final_leave = Some(writer); }
                            else { let _ = wire::write::<Reply>(&mut writer, Reply::Left {}).await; }
                        }
                    }
                }
                Event::Request { mut stream, request } => {
                    let request = *request;
                    if !request.addresses(root, &generation) {
                        let _ = wire::write::<Reply>(&mut stream, Reply::error("session-protocol")).await; continue;
                    }
                    if matches!(request, Request::Stop { .. }) {
                        let _ = wire::write::<Reply>(&mut stream, Reply::Stopping { generation: generation.clone() }).await;
                        stop_waiters.push(stream);
                        break Ok(Shutdown::Signal.terminal());
                    }
                    if matches!(request, Request::Borrow { share_only: true, .. }) && !snapshot.is_share() {
                        let _ = wire::write::<Reply>(&mut stream, Reply::Compatible { mount: snapshot.project_mount() }).await;
                        continue;
                    }
                    let mut fields = match &request {
                        Request::Join { snapshot: candidate, .. } | Request::Keep { snapshot: candidate, .. } => snapshot.differences(candidate),
                        Request::Probe { roots, .. } | Request::Borrow { roots, .. } => snapshot.roots.differences(roots),
                        _ => unreachable!(),
                    };
                    if fields.is_empty() && snapshot.is_share()
                        && matches!(request, Request::Borrow { .. })
                    {
                        let _ = wire::write::<Reply>(&mut stream, Reply::error("share-no-crossing")).await;
                        continue;
                    }
                    if fields.is_empty() && matches!(request, Request::Probe { .. } | Request::Join { .. } | Request::Keep { .. }) {
                        fields = snapshot.repository_differences(root);
                    }
                    if !fields.is_empty() { let _ = wire::write::<Reply>(&mut stream, Reply::Error { reason: "config-changed".into(), fields }).await; continue; }
                    match request {
                        Request::Probe { .. } => { let _ = wire::write::<Reply>(&mut stream, Reply::Compatible { mount: snapshot.project_mount() }).await; },
                        Request::Keep { rex: false, .. } => { keep = true; let _ = wire::write::<Reply>(&mut stream, Reply::Kept { name: locator.name.clone(), generation: generation.clone(), rex: None }).await; },
                        // Relay setup runs exec helpers; admission and box_.ended() keep running.
                        Request::Keep { rex: true, .. } => {
                            keep = true;
                            let (relay, name, generation) = (relay.clone(), locator.name.clone(), generation.clone());
                            tasks.spawn(async move {
                                // Setup cancelled by shutdown answers as a draining owner does.
                                let reply = match relay.request().await {
                                    Some(status) => Reply::Kept { name, generation, rex: Some(status) },
                                    None => Reply::Draining { generation },
                                };
                                let _ = wire::write::<Reply>(&mut stream, reply).await;
                            });
                        },
                        Request::Join { .. } | Request::Borrow { .. } => {
                            let id = next; next += 1;
                            let (reader, writer) = stream.into_split();
                            leases.insert(id, writer);
                            let reply = wire::write::<Reply>(leases.get_mut(&id).expect("registered lease"), Reply::Admitted { name: locator.name.clone(), generation: generation.clone() }).await;
                            if reply.is_err() { leases.remove(&id); continue; }
                            tasks.spawn(watch_departure(reader, id, events.clone()));
                        }
                        _ => unreachable!(),
                    }
                }
            },
            accepted = listener.accept(), if accept_open => {
                match accepted {
                    Ok((stream, _)) => {
                        if wire::peer(&stream).is_ok() {
                            tasks.spawn(read_first(stream, events.clone()));
                        }
                    }
                    Err(error) if accept_fatal(&error) => {
                        accept_open = false;
                        break Err(error);
                    }
                    Err(_) => tokio::task::yield_now().await,
                }
            },
            Some(_) = tasks.join_next(), if !tasks.is_empty() => {},
        }
    };
    relay.begin_close();
    let (drain_done, drain) = spawn_drain(
        listener,
        accept_open,
        tasks,
        events,
        received,
        root.to_path_buf(),
        generation.clone(),
    );
    let finish = async {
        for writer in final_leave.iter_mut().chain(leases.values_mut()) {
            let _ = wire::write::<Reply>(
                writer,
                Reply::Draining {
                    generation: generation.clone(),
                },
            )
            .await;
        }
        // Admission is now closed, before any resource teardown.
        let mut reason = terminal
            .as_ref()
            .map_or("owner-unavailable", |terminal| terminal.reason)
            .to_string();
        let (terminal, serving_error) = match terminal {
            Ok(terminal) => (Some(terminal), None),
            Err(error) => (None, Some(error)),
        };
        relay.close().await;
        let teardown = box_.down(terminal).await;
        if box_.audit_failed() {
            reason = "audit-log".into();
        }
        let teardown = teardown.and_then(|()| locator.remove());
        if teardown.is_err() {
            runs::write_teardown_failure(&generation);
        }
        let ended = || Reply::Ended {
            generation: generation.clone(),
            reason: reason.clone(),
            teardown_ok: teardown.is_ok(),
        };
        if let Some(mut writer) = final_leave {
            let reply = if teardown.is_ok() && reason == "sessions-ended" {
                Reply::Left {}
            } else {
                ended()
            };
            let _ = wire::write::<Reply>(&mut writer, reply).await;
        }
        for (_, mut writer) in leases {
            let _ = wire::write::<Reply>(&mut writer, ended()).await;
        }
        for mut waiter in stop_waiters {
            let _ = wire::write::<Reply>(
                &mut waiter,
                Reply::Stopped {
                    generation: generation.clone(),
                    teardown_ok: teardown.is_ok(),
                },
            )
            .await;
        }
        let _ = drain_done.send(Some(teardown.is_ok()));
        teardown.and_then(|()| serving_error.map_or(Ok(0), Err))
    };
    let result = finish.await;
    let _ = drain.await;
    result
}

async fn accept_control(
    listener: Option<&crate::core::process::Listener>,
) -> io::Result<(UnixStream, std::os::unix::net::SocketAddr)> {
    match listener {
        Some(listener) => listener.accept().await,
        None => std::future::pending().await,
    }
}

async fn queue_accepted(
    accepted: io::Result<(UnixStream, std::os::unix::net::SocketAddr)>,
    accept_open: &mut bool,
    tasks: &mut tokio::task::JoinSet<()>,
    events: &mpsc::Sender<Event>,
) {
    match accepted {
        Ok((stream, _)) => {
            if wire::peer(&stream).is_ok() {
                tasks.spawn(read_first(stream, events.clone()));
            }
        }
        Err(error) if accept_fatal(&error) => *accept_open = false,
        Err(_) => tokio::task::yield_now().await,
    }
}

/// Handle a `c.sock` request arriving before `serve()` begins. Returns `true`
/// when `Request::Stop` was accepted.
async fn handle_startup_request(
    mut stream: UnixStream,
    request: Request,
    root: &Path,
    generation: &str,
    draining: bool,
    stop_waiters: &mut Vec<UnixStream>,
) -> bool {
    if !request.addresses(root, generation) {
        let _ = wire::write::<Reply>(&mut stream, Reply::error("session-protocol")).await;
        return false;
    }
    if matches!(request, Request::Stop { .. }) {
        let _ = wire::write::<Reply>(
            &mut stream,
            Reply::Stopping {
                generation: generation.into(),
            },
        )
        .await;
        stop_waiters.push(stream);
        return true;
    }
    let reply = if draining {
        Reply::Draining {
            generation: generation.into(),
        }
    } else {
        Reply::Starting {}
    };
    let _ = wire::write::<Reply>(&mut stream, reply).await;
    false
}

/// Keep answering `c.sock` while teardown runs: `Request::Stop` waits for
/// `Reply::Stopped`, other valid requests receive `Reply::Draining`.
fn spawn_drain(
    listener: crate::core::process::Listener,
    mut accept_open: bool,
    mut tasks: tokio::task::JoinSet<()>,
    events: mpsc::Sender<Event>,
    received: &mut mpsc::Receiver<Event>,
    root: PathBuf,
    generation: String,
) -> (watch::Sender<Option<bool>>, tokio::task::JoinHandle<()>) {
    let (drain_done, mut draining) = watch::channel(None::<bool>);
    let (_, placeholder) = mpsc::channel(1);
    let mut draining_received = std::mem::replace(received, placeholder);
    let drain = tokio::spawn(async move {
        let mut draining_stops: Vec<UnixStream> = Vec::new();
        loop {
            tokio::select! {
                biased;
                _ = draining.changed() => break,
                Some(event) = draining_received.recv() => {
                    draining_reply(event, &root, &generation, &mut draining_stops).await;
                },
                Some(_) = tasks.join_next(), if !tasks.is_empty() => {},
                accepted = listener.accept(), if accept_open => {
                    queue_accepted(accepted, &mut accept_open, &mut tasks, &events).await;
                },
            }
        }
        let teardown_ok = draining.borrow().unwrap_or(false);
        tasks.abort_all();
        while tasks.join_next().await.is_some() {}
        notify_stopped(
            &mut draining_stops,
            &mut draining_received,
            &root,
            &generation,
            teardown_ok,
        )
        .await;
    });
    (drain_done, drain)
}

/// An accept error that ends the listener; any other is retried. The owner's
/// stderr is /dev/null by now, so nothing is reported.
fn accept_fatal(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(libc::EBADF | libc::EINVAL | libc::ENOTSOCK)
    )
}

/// Read an accepted client's first request into the owner's events.
async fn read_first(mut stream: UnixStream, events: mpsc::Sender<Event>) {
    match wire::read::<Request>(&mut stream, false).await {
        Ok(request) => {
            let _ = events
                .send(Event::Request {
                    stream,
                    request: std::boxed::Box::new(request),
                })
                .await;
        }
        Err(_) => {
            let _ = wire::write::<Reply>(&mut stream, Reply::error("session-protocol")).await;
        }
    }
}

/// Report a lease's end: its `Leave`, its connection closing, or a bad frame.
async fn watch_departure(
    mut reader: tokio::net::unix::OwnedReadHalf,
    id: u64,
    events: mpsc::Sender<Event>,
) {
    let request = wire::read::<Request>(&mut reader, true).await;
    let leave = matches!(request, Ok(Request::Leave {}));
    let bad = match &request {
        Ok(_) => !leave,
        Err(error) => error.kind() != io::ErrorKind::ConnectionAborted,
    };
    let _ = events.send(Event::Depart { id, leave, bad }).await;
}

async fn draining_reply(
    event: Event,
    root: &Path,
    generation: &str,
    stop_waiters: &mut Vec<UnixStream>,
) {
    let Event::Request {
        mut stream,
        request,
    } = event
    else {
        return;
    };
    if !request.addresses(root, generation) {
        let _ = wire::write::<Reply>(&mut stream, Reply::error("session-protocol")).await;
        return;
    }
    if matches!(*request, Request::Stop { .. }) {
        let _ = wire::write::<Reply>(
            &mut stream,
            Reply::Stopping {
                generation: generation.into(),
            },
        )
        .await;
        stop_waiters.push(stream);
        return;
    }
    let _ = wire::write::<Reply>(
        &mut stream,
        Reply::Draining {
            generation: generation.into(),
        },
    )
    .await;
}

/// Complete every waiting `Request::Stop` client (and any queued requests)
/// once teardown has finished.
async fn notify_stopped(
    stop_waiters: &mut Vec<UnixStream>,
    received: &mut mpsc::Receiver<Event>,
    root: &Path,
    generation: &str,
    teardown_ok: bool,
) {
    while let Ok(event) = received.try_recv() {
        draining_reply(event, root, generation, stop_waiters).await;
    }
    for mut waiter in stop_waiters.drain(..) {
        let _ = wire::write::<Reply>(
            &mut waiter,
            Reply::Stopped {
                generation: generation.into(),
                teardown_ok,
            },
        )
        .await;
    }
}

pub(crate) fn stop(args: &[String]) -> io::Result<i32> {
    let named = match args {
        [] => None,
        [name] if !name.is_empty() && !name.starts_with('-') => Some(name.as_str()),
        _ => return Err(cli::usage("stop", "stop takes at most a project name")),
    };
    let executor = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    executor.block_on(async {
        let mut signals = Signals::with_hangup()?;
        let _executable = crate::update::working()?;
        let result = async {
            let (root, observed) = if let Some(named) = named {
                let owner = named_owner(named)?;
                (owner.root.clone(), Some(owner))
            } else {
                (here()?, None)
            };
            let _maintenance = maintenance(&root, &mut signals).await?;
            let stopped = async {
                let deadline = Instant::now() + CONTROL;
                let mut target: Option<Locator> = observed;
                loop {
                    if target.is_none() {
                        target = read_locator(&root)?;
                    }
                    if let Some(locator) = &target {
                        if let Some(record) = ownership::record(&locator.name)? {
                            if locator
                                .generation
                                .as_ref()
                                .is_some_and(|g| g != &record.generation)
                            {
                                return Ok(false);
                            }
                            return stop_target(root.clone(), record, &mut signals, deadline).await;
                        }
                        if locator.generation.is_some() {
                            // A completed observation remains the target across replacement.
                            wait_name(&locator.name, &mut signals, Some(deadline)).await?;
                            let Some(lock) = ownership::try_name_lock(&locator.name)? else {
                                continue;
                            };
                            if ownership::record(&locator.name)?.is_some() {
                                continue;
                            }
                            return remove_orphan_box(locator, lock, &mut signals, deadline).await;
                        }
                    }
                    if let Some(_launch) = try_launch(&root)? {
                        if let Some(locator) = &target {
                            if ownership::record(&locator.name)?.is_some() {
                                continue;
                            }
                            let Some(lock) = ownership::try_name_lock(&locator.name)? else {
                                return Err(unavailable());
                            };
                            return remove_orphan_box(locator, lock, &mut signals, deadline).await;
                        }
                        let discovery_root = root.clone();
                        match control_work(&mut signals, Some(deadline), move || {
                            discover(&discovery_root, true)
                        })
                        .await?
                        {
                            (Some(locator), _) => {
                                target = Some(locator);
                                continue;
                            }
                            (None, removed) => return Ok(removed),
                        }
                    }
                    wait_tick(&mut signals, Some(deadline)).await?;
                }
            }
            .await?;
            // An owner publishes its locator before its relay and removes it
            // after. Under the launch lock with no locator, no owner holds a
            // relay and none can start, so a dead owner's Rex socket can go.
            if cfg!(target_os = "macos")
                && let Ok(Some(_launch)) = try_launch(&root)
                && matches!(read_locator(&root), Ok(None))
            {
                rex::remove_left(&state::project_id(&root));
            }
            Ok::<_, io::Error>((root, stopped))
        }
        .await;
        if let Some(signal) = signals.last() {
            return Ok(128 + signal as i32);
        }
        // The exit status is settled; the lines' writes cannot change it.
        let (root, stopped) = result?;
        let lines = match (stopped, named) {
            (true, _) => vec!["pinfold stop: stopped".to_string()],
            (false, Some(_)) => vec!["pinfold stop: no box running".to_string()],
            (false, None) => elsewhere(&root),
        };
        for line in lines {
            if forward_diagnostics(&line, &mut signals).await.is_err() {
                break;
            }
        }
        Ok(0)
    })
}

/// The canonical project root `stop` without a name targets.
fn here() -> io::Result<PathBuf> {
    let cwd = state::canonical(&std::env::current_dir()?)?;
    if cfg!(target_os = "macos") && read_locator(&cwd)?.is_some() {
        return Ok(cwd);
    }
    match Context::discover(&cwd) {
        Ok(context) => Ok(context.root),
        Err(_) if cfg!(target_os = "macos") && state::recorded(&cwd)? => Ok(cwd),
        Err(error) => Err(error),
    }
}

/// `stop`'s report when `root` has no box: the other running project
/// boxes and how to stop one.
fn elsewhere(root: &Path) -> Vec<String> {
    let mut lines = vec!["pinfold stop: no box running here".to_string()];
    // The listing is advice; a failure to read it leaves the report as it is.
    let running: Vec<PathBuf> = running_owners()
        .map(|owners| owners.into_iter().map(|o| o.root).collect())
        .unwrap_or_default();
    let others: Vec<&PathBuf> = running.iter().filter(|other| *other != root).collect();
    if others.is_empty() {
        return lines;
    }
    let names: Vec<String> = others
        .iter()
        .map(|other| stop_target_name(other, &running))
        .collect();
    let width = names.iter().map(String::len).max().unwrap_or(0);
    lines.push("Running project boxes:".to_string());
    for (name, other) in names.iter().zip(&others) {
        lines.push(format!("  {name:width$}  {}", other.to_string_lossy()));
    }
    lines.push("Stop one with `pinfold stop NAME`.".to_string());
    lines
}

async fn stop_target(
    root: PathBuf,
    observed: ownership::Record,
    signals: &mut Signals,
    deadline: Instant,
) -> io::Result<bool> {
    let mut accepted = false;
    loop {
        if let Some(lock) = ownership::try_name_lock(&observed.name)? {
            return finish_stopped_orphan(&root, &observed, lock, signals, Some(deadline)).await;
        }
        match ownership::record(&observed.name)? {
            Some(current) if current.generation == observed.generation => {
                if current.retiring {
                    wait_name(&observed.name, signals, Some(deadline)).await?;
                    continue;
                }
            }
            None => {
                wait_name(&observed.name, signals, Some(deadline)).await?;
                remove_matching_locator(&root, &observed)?;
                return Ok(false);
            }
            Some(_) => return Ok(false),
        }
        let generation = observed.generation.clone();
        let connected = control_work(signals, Some(deadline), move || {
            let socket =
                sockets::Sockets::open(&generation)?.connect_control_until(deadline.into_std())?;
            wire::peer(&socket)?;
            socket.set_nonblocking(true)?;
            Ok(socket)
        })
        .await;
        match connected {
            Ok(socket) => {
                let mut stream = UnixStream::from_std(socket)?;
                let send = tokio::select! {
                    biased;
                    _ = signals.recv() => return Err(io::ErrorKind::Interrupted.into()),
                    _ = tokio::time::sleep_until(deadline) => return Err(timed_out()),
                    sent = wire::write(&mut stream, Request::Stop {
                        root: root.clone(),
                        generation: observed.generation.clone(),
                    }) => sent,
                };
                let exchange: io::Result<bool> = match send {
                    Ok(()) => loop {
                        let reply = if accepted {
                            tokio::select! {
                                biased;
                                _ = signals.recv() => return Err(io::ErrorKind::Interrupted.into()),
                                reply = wire::read::<Reply>(&mut stream, true) => reply,
                            }
                        } else {
                            tokio::select! {
                                biased;
                                _ = signals.recv() => return Err(io::ErrorKind::Interrupted.into()),
                                _ = tokio::time::sleep_until(deadline) => return Err(timed_out()),
                                reply = wire::read::<Reply>(&mut stream, true) => reply,
                            }
                        };
                        match reply {
                            Ok(Reply::Stopping { generation })
                                if generation == observed.generation && !accepted =>
                            {
                                accepted = true;
                            }
                            Ok(Reply::Stopped {
                                generation,
                                teardown_ok,
                            }) if generation == observed.generation => {
                                break if teardown_ok {
                                    Ok(true)
                                } else {
                                    Err(io::Error::other("box teardown failed"))
                                };
                            }
                            Ok(_) => {
                                break Err(io::Error::other("invalid box teardown reply"));
                            }
                            Err(error) => break Err(error),
                        }
                    },
                    Err(error) => Err(error),
                };
                match exchange {
                    Ok(true) => break,
                    Ok(false) => return Ok(false),
                    Err(error)
                        if !accepted
                            && matches!(
                                error.kind(),
                                io::ErrorKind::ConnectionAborted
                                    | io::ErrorKind::UnexpectedEof
                                    | io::ErrorKind::ConnectionReset
                                    | io::ErrorKind::BrokenPipe
                            ) => {}
                    Err(error) => {
                        if accepted {
                            return Err(io::Error::new(
                                error.kind(),
                                format!("teardown-failed: {error}"),
                            ));
                        }
                        match ownership::record(&observed.name)? {
                            None => {
                                wait_name(&observed.name, signals, Some(deadline)).await?;
                                remove_matching_locator(&root, &observed)?;
                                return Ok(false);
                            }
                            Some(current) if current.generation != observed.generation => {
                                return Ok(false);
                            }
                            Some(_) => return Err(error),
                        }
                    }
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => return Err(error),
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => return Err(error),
            // Between publish() and bind_control(), or during teardown before
            // retiring is visible, r-<gen>/ or c.sock can be transiently absent
            // (wrapped by sockets.rs as ErrorKind::Other). Retry until deadline.
            Err(_) => {}
        }
        wait_tick(signals, Some(deadline)).await?;
    }
    wait_name(&observed.name, signals, None).await?;
    let Some(lock) = ownership::try_name_lock(&observed.name)? else {
        return Err(unavailable());
    };
    let _ = finish_stopped_orphan(&root, &observed, lock, signals, None).await?;
    Ok(true)
}

async fn finish_stopped_orphan(
    root: &Path,
    observed: &ownership::Record,
    lock: Flock<File>,
    signals: &mut Signals,
    deadline: Option<Instant>,
) -> io::Result<bool> {
    let root = root.to_path_buf();
    let observed = observed.clone();
    control_work(signals, deadline, move || {
        let mut removed = false;
        match ownership::record(&observed.name)? {
            Some(record) if record.generation == observed.generation => {
                removed = clean::remove_orphan(&record.name, Some(&record.generation), &lock)?;
                if ownership::record(&observed.name)?.is_some() {
                    return Err(unavailable());
                }
            }
            _ => {}
        }
        remove_matching_locator(&root, &observed)?;
        Ok(removed)
    })
    .await
}

fn remove_matching_locator(root: &Path, observed: &ownership::Record) -> io::Result<()> {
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

async fn control_work<T: Send + 'static>(
    signals: &mut Signals,
    deadline: Option<Instant>,
    work: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    let cancel = Arc::new(AtomicBool::new(false));
    let worker_cancel = cancel.clone();
    let mut worker = tokio::task::spawn_blocking(move || {
        crate::core::process::with_cancellation(worker_cancel, work)
    });
    tokio::select! {
        biased;
        result = &mut worker => result.map_err(|_| io::Error::other("project control worker failed"))?,
        _ = signals.recv() => {
            cancel.store(true, Ordering::Release);
            let _ = worker.await;
            Err(io::ErrorKind::Interrupted.into())
        }
        _ = async {
            match deadline {
                Some(deadline) => tokio::time::sleep_until(deadline).await,
                None => std::future::pending().await,
            }
        } => {
            cancel.store(true, Ordering::Release);
            let _ = worker.await;
            Err(timed_out())
        }
    }
}
async fn remove_orphan_box(
    locator: &Locator,
    lock: Flock<File>,
    signals: &mut Signals,
    deadline: Instant,
) -> io::Result<bool> {
    let locator = locator.clone();
    control_work(signals, Some(deadline), move || {
        let removed = clean::remove_orphan(&locator.name, locator.generation.as_deref(), &lock)?;
        if let Some(current) = read_locator(&locator.root)?
            && current.name == locator.name
            && current.generation == locator.generation
        {
            current.remove()?;
        }
        Ok(removed)
    })
    .await
}
fn retired_or_removing(locator: &Locator) -> io::Result<bool> {
    Ok(match ownership::record(&locator.name)? {
        Some(record) => Some(&record.generation) == locator.generation.as_ref() && record.retiring,
        None => true,
    })
}
async fn wait_tick(signals: &mut Signals, deadline: Option<Instant>) -> io::Result<()> {
    let tick = Instant::now() + Duration::from_millis(20);
    tokio::select! {
        _ = signals.recv() => Err(io::ErrorKind::Interrupted.into()),
        _ = tokio::time::sleep_until(deadline.map_or(tick, |deadline| tick.min(deadline))) => {
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) { Err(timed_out()) } else { Ok(()) }
        },
    }
}
async fn wait_name(name: &str, signals: &mut Signals, deadline: Option<Instant>) -> io::Result<()> {
    while ownership::name_alive(name)? {
        wait_tick(signals, deadline).await?;
    }
    Ok(())
}

/// The locator filters candidates; only the live owner can refuse crossing.
pub(crate) async fn refuse_covering_share(cwd: &Path, signals: &mut Signals) -> io::Result<()> {
    for root in cwd.ancestors() {
        let Some(locator) = read_locator(root)? else {
            continue;
        };
        if locator.mount != ProjectMount::Share
            || (!ownership::name_alive(&locator.name)?
                && !ownership::lock_alive(&launch_key(root))?)
        {
            continue;
        }
        crate::config::check_roots_outside(root)?;
        let mut noticed = false;
        let _launch = launch_lock(root, signals, &mut noticed).await?;
        let Some(locator) = read_locator(root)? else {
            continue;
        };
        if locator.mount != ProjectMount::Share || !ownership::name_alive(&locator.name)? {
            continue;
        }
        let generation = locator.generation.clone().ok_or_else(unavailable)?;
        let (_, reply) = match exchange(
            &locator,
            Request::Borrow {
                root: root.into(),
                generation: generation.clone(),
                roots: Roots::resolve()?,
                share_only: true,
            },
            signals,
            Instant::now() + CONTROL,
            None,
        )
        .await
        {
            Ok(value) => value,
            Err(_) if !ownership::name_alive(&locator.name)? || retired_or_removing(&locator)? => {
                continue;
            }
            Err(error) => return Err(error),
        };
        match reply {
            Reply::Compatible {
                mount: ProjectMount::Disk,
            } => {}
            Reply::Draining {
                generation: observed,
            } if observed == generation => {}
            other => return Err(reply_error(other)),
        }
    }
    Ok(())
}

/// A disk crossing lease, or launch ownership for a transient disk box.
pub(crate) struct CrossingLease {
    _maintenance: File,
    launch: Option<File>,
    lease: Option<Lease>,
}
impl CrossingLease {
    pub(crate) fn name(&self) -> Option<&str> {
        self.lease.as_ref().map(|lease| lease.name.as_str())
    }
    pub(crate) async fn ended(&mut self) -> io::Result<()> {
        match self.lease.as_mut() {
            Some(lease) => lease.ended().await,
            None => std::future::pending().await,
        }
    }
    pub(crate) async fn leave(self, signals: &mut Signals) -> io::Result<()> {
        if let Some(lease) = self.lease {
            lease.leave(signals).await?;
        }
        Ok(())
    }
    pub(crate) fn release_launch(&mut self) {
        self.launch.take();
    }
}
/// The home step's ownership: the shared maintenance lock and launch
/// ownership, or `None` when a project box runs.
pub(crate) async fn home_ownership(
    root: &Path,
    signals: &mut Signals,
) -> io::Result<Option<(File, File)>> {
    check_linux_mount(root)?;
    crate::config::check_roots_outside(root)?;
    let maintenance = maintenance(root, signals).await?;
    let (launch, _, discovered) = locked_discovery(root, signals, &mut false).await?;
    Ok(discovered.is_none().then_some((maintenance, launch)))
}
pub(crate) async fn borrow(root: &Path, signals: &mut Signals) -> io::Result<CrossingLease> {
    check_linux_mount(root)?;
    crate::config::check_roots_outside(root)?;
    let maintenance = maintenance(root, signals).await?;
    let mut noticed = false;
    loop {
        let (launch, deadline, discovered) = locked_discovery(root, signals, &mut noticed).await?;
        let lease = if let Some(locator) = discovered {
            let generation = locator.generation.clone().ok_or_else(unavailable)?;
            let request = Request::Borrow {
                root: root.into(),
                generation,
                roots: Roots::resolve()?,
                share_only: false,
            };
            let Some((stream, reply)) =
                admission(&locator, request, signals, deadline, None, &mut None).await?
            else {
                continue;
            };
            match reply {
                Reply::Admitted { name, generation } => {
                    Some(Lease::new(stream, name, generation, ProjectMount::Disk))
                }
                other => return Err(reply_error(other)),
            }
        } else {
            if cfg!(target_os = "macos")
                && crate::config::project_mount(root)? == Some(crate::config::ProjectMount::Share)
            {
                return Err(reply_error(Reply::error("share-no-crossing")));
            }
            None
        };
        return Ok(CrossingLease {
            _maintenance: maintenance,
            launch: Some(launch),
            lease,
        });
    }
}
