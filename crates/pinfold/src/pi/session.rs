//! Project ownership, admission and connection leases.

mod control;
mod discovery;
mod owner;
mod setup;
mod stop;

pub(crate) use control::forward_diagnostics;
use control::{
    OutputFailure, admission, bootstrap_diagnostics, control_work, exchange, join_changed,
    protocol, reply_error, spawn_owner, timed_out, unavailable, wait_name, wait_tick,
};
use discovery::{
    Locator, close_only, discover, elsewhere, launch_key, launch_lock, locked_discovery,
    maintenance, named_owner, read_locator, retired_or_removing, try_launch,
};
pub(crate) use discovery::{ProjectStatus, current_project_root, live_box, project_status};
pub(crate) use owner::owner;
use setup::{confirm_first_run, confirm_setup, missing_image, run_setup_build};
use stop::{remove_orphan_box, stop_target};

use std::fs::File;
use std::io::{self, IsTerminal};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::net::UnixStream;
use tokio::net::unix::OwnedWriteHalf;
use tokio::sync::mpsc;
use tokio::time::{Instant, timeout_at};

use crate::cli;
use crate::core::r#box::Signals;
use crate::core::runtime::{self, ExecContext};
use crate::core::{clean, ownership, runs};
use crate::formatting::terminal_text;
use crate::pi::config::ProjectMount;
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
    crate::pi::config::check_roots_outside(root)?;
    let _maintenance = maintenance(root, signals).await?;
    let mut noticed = false;
    loop {
        let (launch, deadline, discovered) = locked_discovery(root, signals, &mut noticed).await?;
        if let Some(locator) = discovered {
            let request = Request::Probe {
                root: root.into(),
                generation: locator.generation.clone().ok_or_else(unavailable)?,
                roots: Roots::resolve()?,
            };
            let mount = match exchange(&locator, request, signals, deadline, None).await {
                Ok((_, Reply::Compatible { mount })) => mount,
                Ok((_, Reply::Draining { generation }))
                    if Some(&generation) == locator.generation.as_ref() =>
                {
                    wait_name(&locator.name, signals, None).await?;
                    continue;
                }
                _ if retired_or_removing(&locator)? => {
                    wait_name(&locator.name, signals, None).await?;
                    continue;
                }
                Ok((_, other)) => return Err(reply_error(other)),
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
        let mut resolved = resolve_spec(root, None, true, signals).await?;
        candidate
            .as_ref()
            .map_err(|error| io::Error::new(error.kind(), error.to_string()))?
            .check_worktree(resolved.config.mount)?;
        // Read the start's `op` values last, so a join or refused start never waits on 1Password.
        if resolved.plan.reads_op() {
            resolved = control_work(signals, None, move || {
                resolved.values.read_op(&resolved.plan);
                resolved
                    .plan
                    .check_variables(&resolved.values)
                    .map_err(io::Error::other)?;
                Ok(resolved)
            })
            .await?;
        }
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
    expected_mount: Option<crate::pi::config::ProjectMount>,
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
            Err(error) => {
                // Recorded owners are consulted before box-written marker discovery for crossing.
                let mut recorded = None;
                for ancestor in cwd.ancestors() {
                    if read_locator(ancestor)?.is_some() {
                        recorded = Some(ancestor.to_path_buf());
                        break;
                    }
                }
                match recorded {
                    Some(root) => root,
                    None => return Err(io::Error::new(error.kind(), error.to_string())),
                }
            }
        };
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
                .is_some_and(|cause| cause.is::<crate::pi::config::NoConfig>())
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
            if !crate::pi::config::create(&root, Some((&profile, mount)))?.1 {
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
        let Some(mut lease) = admitted? else {
            clean::maintain();
            return Ok(0);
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
                if signals.last().is_none()
                    && !error
                        .get_ref()
                        .is_some_and(|inner| inner.is::<OutputFailure>())
                {
                    let _ = forward_diagnostics(&format!("{label}: {error}"), &mut signals).await;
                }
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
                (current_project_root()?, None)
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
            if let Ok(Some(_launch)) = try_launch(&root)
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
        crate::pi::config::check_roots_outside(root)?;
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
    crate::pi::config::check_roots_outside(root)?;
    let maintenance = maintenance(root, signals).await?;
    let (launch, _, discovered) = locked_discovery(root, signals, &mut false).await?;
    Ok(discovered.is_none().then_some((maintenance, launch)))
}

pub(crate) async fn borrow(root: &Path, signals: &mut Signals) -> io::Result<CrossingLease> {
    crate::pi::config::check_roots_outside(root)?;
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
            if crate::pi::config::project_mount(root)?
                == Some(crate::pi::config::ProjectMount::Share)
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
