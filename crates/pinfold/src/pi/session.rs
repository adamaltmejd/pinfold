//! Project ownership, admission and connection leases.

mod control;
mod discovery;
mod owner;
mod setup;
mod stop;

pub(crate) use control::forward_diagnostics;
use control::{
    OutputFailure, admission, bootstrap_diagnostics, control_work, join_changed, protocol,
    reply_error, spawn_owner, timed_out, unavailable, wait_tick,
};
pub(crate) use discovery::{ProjectStatus, live_box, project_status, running_projects};
use discovery::{
    discover, elsewhere, launch_key, locked_discovery, maintenance, stop_timed_out, try_launch,
};
pub(crate) use owner::owner;
use setup::{confirm_first_run, confirm_setup, missing_image, run_setup_build};
pub(crate) use setup::{confirm_removal, interactive};
use stop::stop_target;

use std::fs::File;
use std::io::{self, IsTerminal};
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
    generation: String,
    writer: OwnedWriteHalf,
    replies: mpsc::Receiver<io::Result<Reply>>,
    reader: tokio::task::JoinHandle<()>,
    ended: Option<io::Result<()>>,
    reason: Option<String>,
    draining: bool,
}

impl Lease {
    fn new(stream: UnixStream, generation: String) -> Self {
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
            generation,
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
                teardown,
            })) if generation == self.generation => {
                self.reason = Some(reason);
                teardown.result()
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

async fn admit(project: &str, intent: Intent, signals: &mut Signals) -> io::Result<Option<Lease>> {
    let _maintenance = maintenance(project, signals).await?;
    let relay = matches!(intent, Intent::Keep) && rex::wanted();
    let mut noticed = false;
    loop {
        let (launch, deadline, discovered) =
            locked_discovery(project, signals, &mut noticed).await?;
        if let Some(record) = discovered {
            let request = Request::Probe {
                project: project.to_string(),
                generation: record.generation.clone(),
                roots: Roots::resolve()?,
            };
            match admission(&record, request, signals, deadline, None).await? {
                Some((_, Reply::Compatible {})) => {}
                Some((_, other)) => return Err(reply_error(other)),
                None => continue,
            }
            let Resolved { snapshot, .. } = resolve_spec(project, false, signals).await?;
            let generation = record.generation.clone();
            let request = match intent {
                Intent::Join => Request::Join {
                    project: project.to_string(),
                    generation,
                    snapshot,
                },
                Intent::Keep => Request::Keep {
                    project: project.to_string(),
                    generation,
                    snapshot,
                    rex: relay,
                },
            };
            let reply_bound = relay.then_some(rex::REPLY_DEADLINE);
            let Some((stream, reply)) =
                admission(&record, request, signals, deadline, reply_bound).await?
            else {
                continue;
            };
            match reply {
                Reply::Admitted { generation, .. } => {
                    return Ok(Some(Lease::new(stream, generation)));
                }
                Reply::Kept { rex, .. } => {
                    drop(launch);
                    let _ = forward_diagnostics("pinfold start: already running", signals).await;
                    let _ = rex::report(rex, signals).await;
                    return Ok(None);
                }
                Reply::Error { reason, fields } if reason == "config-changed" => {
                    return Err(join_changed(&fields, project));
                }
                other => return Err(reply_error(other)),
            }
        }
        let mut resolved = resolve_spec(project, true, signals).await?;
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
        let (mut stream, mut diagnostics) =
            spawn_owner(&resolved.snapshot, &resolved.values, &launch, &_maintenance)?;
        let snapshot = relay.then(|| resolved.snapshot.clone());
        let sent = wire::write::<Request>(
            &mut stream,
            Request::Bootstrap {
                project: project.to_string(),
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
            Reply::Admitted { generation, .. } => {
                return Ok(Some(Lease::new(stream, generation)));
            }
            Reply::Kept { generation, .. } => {
                drop(launch);
                let _ = forward_diagnostics("pinfold start: started", signals).await;
                if let Some(snapshot) = snapshot {
                    // Writing that line can consume the signal that should end the start.
                    if signals.last().is_some() {
                        return Err(io::ErrorKind::Interrupted.into());
                    }
                    relay_started(project, &generation, snapshot, signals).await?;
                }
                return Ok(None);
            }
            other => return Err(reply_error(other)),
        }
    }
}

/// Ask the box this client started for the relay, as a second start does. If
/// that box has ended, so does the start: nothing asks or starts another.
async fn relay_started(
    project: &str,
    generation: &str,
    snapshot: Snapshot,
    signals: &mut Signals,
) -> io::Result<()> {
    let ended = || io::Error::other(ended_line("ended", generation));
    let record = ownership::record(&state::box_name(project))?
        .filter(|record| record.generation == generation)
        .ok_or_else(ended)?;
    let request = Request::Keep {
        project: project.to_string(),
        generation: generation.to_string(),
        snapshot,
        rex: true,
    };
    let (deadline, bound) = (Instant::now() + CONTROL, Some(rex::REPLY_DEADLINE));
    match admission(&record, request, signals, deadline, bound).await? {
        Some((_, Reply::Kept { rex, .. })) => {
            let _ = rex::report(rex, signals).await;
            Ok(())
        }
        Some((_, other)) => Err(reply_error(other)),
        None => Err(ended()),
    }
}

async fn resolve_spec(project: &str, startup: bool, signals: &mut Signals) -> io::Result<Resolved> {
    let project = project.to_string();
    let (resolved, warnings) = control_work(signals, None, move || {
        let resolved = Snapshot::resolve(&project, None, startup)?;
        let warnings = if startup {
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

pub(crate) fn run(project_flag: Option<&str>, args: &[String]) -> io::Result<i32> {
    if args.first().is_none_or(String::is_empty) {
        return Err(io::Error::other(
            "expected a command after --. Try `pinfold -p <name> -- sh` or `pinfold -p <name> -- pi`.",
        ));
    }
    let project = state::select_project(None, project_flag)?;
    client(&project, Some(args))
}

fn select_optional_arg(
    verb: &str,
    project_flag: Option<&str>,
    args: &[String],
) -> io::Result<String> {
    let explicit = match args {
        [] => None,
        [name] if !name.is_empty() && !name.starts_with('-') => Some(name.as_str()),
        _ => {
            return Err(cli::usage(
                verb,
                &format!("{verb} takes at most a project name"),
            ));
        }
    };
    state::select_project(explicit, project_flag)
}

pub(crate) fn start(project_flag: Option<&str>, args: &[String]) -> io::Result<i32> {
    let project = select_optional_arg("start", project_flag, args)?;
    client(&project, None)
}

fn client(project: &str, args: Option<&[String]>) -> io::Result<i32> {
    let executor = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    executor.block_on(async {
        let mut signals = Signals::with_hangup()?;
        let label = if args.is_some() { "pinfold" } else { "pinfold start" };
        let result = async {
        let intent = if args.is_some() { Intent::Join } else { Intent::Keep };
        let interactive = interactive();
        let mut admitted = admit(project, intent, &mut signals).await;
        let mut set_up = false;
        if interactive
            && admitted.as_ref().err().and_then(io::Error::get_ref)
                .is_some_and(|cause| cause.is::<crate::pi::config::NoConfig>())
        {
            let command = args.and_then(|args| args.first()).map(String::as_str);
            let Some(profile) = confirm_first_run(project, command, &mut signals).await? else {
                return Ok(125);
            };
            if !crate::pi::config::create(project, Some(&profile))?.1 {
                return Err(io::Error::other("project configuration appeared during setup; run the command again"));
            }
            set_up = true;
            admitted = admit(project, intent, &mut signals).await;
        }
        // `start` offers a build only right after its own setup (Configuration).
        if interactive && (args.is_some() || set_up) && let Some(missing) = missing_image(&admitted) {
            let message = format!("The project image {} is missing. Build it now?", missing.reference);
            if !confirm_setup(message, &mut signals).await? {
                return Ok(125);
            }
            let checked = admit(project, intent, &mut signals).await;
            admitted = if missing_image(&checked) == Some(missing) {
                run_setup_build(project, &mut signals).await?;
                admit(project, intent, &mut signals).await
            } else {
                checked
            };
        }
        if let Some(warning) = crate::core::host_space::warning() {
            crate::core::process::diagnostic(warning);
        }
        let Some(mut lease) = admitted? else {
            clean::maintain();
            return Ok(0);
        };
        crate::update::notice();
        let argv = args.expect("join has a command").to_vec();
        let guest = state::guest_root(project);
        let generation = lease.generation.clone();
        let tty = io::stdin().is_terminal() && io::stdout().is_terminal();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = cancel.clone();
        let mut exec = tokio::task::spawn_blocking(move || {
            runtime::exec(&generation, &ExecContext {
                project_directory: Some(&guest), tty, agent: Some(&argv[0]), cancel: Some(&worker_cancel),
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

pub(crate) fn stop(project_flag: Option<&str>, args: &[String]) -> io::Result<i32> {
    let project = select_optional_arg("stop", project_flag, args)?;
    let name = state::box_name(&project);
    let executor = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    executor.block_on(async {
        let mut signals = Signals::with_hangup()?;
        let result = async {
            let _maintenance = maintenance(&project, &mut signals).await?;
            let stopped = async {
                let deadline = Instant::now() + CONTROL;
                loop {
                    if let Some(record) = ownership::record(&name)? {
                        return stop_target(project.clone(), record, &mut signals, deadline).await;
                    }
                    // An owner frees the project lock after its record and
                    // before its name.
                    if let Some(_launch) = try_launch(&project)?
                        && !ownership::name_alive(&name)?
                    {
                        let discovery_project = project.clone();
                        let (live, removed) =
                            control_work(&mut signals, Some(deadline), move || {
                                discover(&discovery_project, true)
                            })
                            .await?;
                        if live.is_none() {
                            return Ok(removed);
                        }
                    }
                    wait_tick(&mut signals, Some(deadline)).await?;
                }
            }
            .await
            .map_err(|error| stop_timed_out(&project, error))?;
            // An owner publishes its record before its relay and removes it
            // after. Under the launch lock with no record, no owner holds a
            // relay and none can start, so a dead owner's Rex socket can go.
            if let Ok(Some(_launch)) = try_launch(&project)
                && matches!(ownership::record(&name), Ok(None))
            {
                rex::remove_left(&project);
            }
            Ok::<_, io::Error>(stopped)
        }
        .await;
        if let Some(signal) = signals.last() {
            return Ok(128 + signal as i32);
        }
        // The exit status is settled; the lines' writes cannot change it.
        let stopped = result?;
        let lines = if stopped {
            vec!["pinfold stop: stopped".to_string()]
        } else {
            elsewhere(&project)
        };
        for line in lines {
            if forward_diagnostics(&line, &mut signals).await.is_err() {
                break;
            }
        }
        Ok(0)
    })
}

/// Retire a dead owner's claims, as `stop` does. Returns whether a claim on
/// the project's box is still held. The caller holds the project's exclusive
/// ownership, so no owner of it runs or starts.
pub(crate) fn retire_dead(project: &str) -> io::Result<bool> {
    let held = discover(project, true)?.0.is_some();
    if !held {
        rex::remove_left(project);
    }
    Ok(held)
}

/// The home step's ownership: the shared maintenance lock and launch
/// ownership, or `None` when a project box runs.
pub(crate) async fn home_ownership(
    project: &str,
    signals: &mut Signals,
) -> io::Result<Option<(File, File)>> {
    let maintenance = maintenance(project, signals).await?;
    let (launch, _, discovered) = locked_discovery(project, signals, &mut false).await?;
    Ok(discovered.is_none().then_some((maintenance, launch)))
}
