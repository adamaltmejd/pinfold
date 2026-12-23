//! Owner control connections, admission, spawning, diagnostics, and protocol errors.

use std::fs::File;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use nix::libc;
use tokio::net::UnixStream;
use tokio::sync::watch;
use tokio::time::{Instant, timeout_at};

use super::ended_line;
use crate::core::r#box::{RefusalReason, Signals};
use crate::core::ownership;
use crate::core::runtime::sockets;
use crate::formatting::terminal_text;
use crate::pi::session_snapshot::Snapshot;
use crate::pi::session_wire::{self as wire, Reply, Request};

pub(super) fn unavailable_at(source: &str) -> io::Error {
    io::Error::other(format!("owner-unavailable: {source}"))
}

pub(super) fn unavailable() -> io::Error {
    io::Error::other("owner-unavailable")
}

pub(super) fn timed_out() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "owner-timeout")
}

#[derive(Debug)]
pub(super) struct OutputFailure;

impl std::fmt::Display for OutputFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("diagnostic output failed")
    }
}

impl std::error::Error for OutputFailure {}

fn output_failure() -> io::Error {
    io::Error::other(OutputFailure)
}

pub(super) fn protocol() -> io::Error {
    io::Error::other("session-protocol")
}

fn changed(fields: &[String], explanation: &str) -> io::Error {
    io::Error::other(format!(
        "config-changed: {explanation} Differing settings: {}.",
        fields.join(", ")
    ))
}

pub(super) fn join_changed(fields: &[String], project: &str) -> io::Error {
    changed(
        fields,
        &format!(
            "This command requests different settings from the running box. Restore the original settings to join it, or finish active sessions and run `pinfold stop {project}` before retrying with the new settings."
        ),
    )
}

pub(super) fn reply_error(reply: Reply) -> io::Error {
    match reply {
        Reply::Error { reason, fields } if reason == "config-changed" => changed(
            &fields,
            "The project settings have changed. Check `pinfold config` and retry with the original settings.",
        ),
        Reply::Error { reason, .. } if reason == "session-protocol" => protocol(),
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
            teardown,
        } => {
            let ended = ended_line(&reason, &generation);
            match teardown.result() {
                Ok(()) => io::Error::other(ended),
                Err(error) => io::Error::other(format!("{ended}; {error}")),
            }
        }
        _ => unavailable(),
    }
}

pub(super) async fn connect(
    generation: &str,
    signals: &mut Signals,
    deadline: Instant,
) -> io::Result<UnixStream> {
    let generation = generation.to_string();
    let socket = control_work(signals, Some(deadline), move || {
        let socket =
            sockets::Sockets::open(&generation)?.connect_control_until(deadline.into_std())?;
        wire::peer(&socket)?;
        socket.set_nonblocking(true)?;
        Ok(socket)
    })
    .await?;
    UnixStream::from_std(socket)
}

/// With `reply_bound`, the reply may idle that long instead of one frame's
/// timeout: relay setup answers within its own bound.
pub(super) async fn exchange(
    record: &ownership::Record,
    request: Request,
    signals: &mut Signals,
    deadline: Instant,
    reply_bound: Option<Duration>,
) -> io::Result<(UnixStream, Reply)> {
    let mut stream = connect(&record.generation, signals, deadline)
        .await
        .map_err(|error| match error.kind() {
            io::ErrorKind::Interrupted => error,
            io::ErrorKind::TimedOut => timed_out(),
            _ => unavailable_at("connect"),
        })?;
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

/// One admission exchange with the discovered owner. `None` means that owner
/// was retiring or draining and has gone, so discovery runs again. After a
/// drain, `launch` is released before the stream closes, so a racing stop
/// takes the lock instead of timing out on it.
pub(super) async fn admission(
    record: &ownership::Record,
    request: Request,
    signals: &mut Signals,
    deadline: Instant,
    reply_bound: Option<Duration>,
) -> io::Result<Option<(UnixStream, Reply)>> {
    let (stream, reply) = match exchange(record, request, signals, deadline, reply_bound).await {
        Ok(value) => value,
        Err(_error)
            if ownership::record(&record.name)?.is_none_or(|current| {
                current.generation != record.generation || current.retiring
            }) =>
        {
            wait_gone(record, signals, None).await?;
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    match &reply {
        Reply::Draining { generation } if *generation == record.generation => {
            wait_gone(record, signals, None).await?;
            Ok(None)
        }
        Reply::Admitted { name, generation }
        | Reply::Kept {
            name, generation, ..
        } if *name != record.name || *generation != record.generation => Err(reply_error(reply)),
        _ => Ok(Some((stream, reply))),
    }
}

pub(super) struct Diagnostics {
    stop: watch::Sender<bool>,
    worker: tokio::task::JoinHandle<io::Result<Vec<u8>>>,
}

pub(super) fn spawn_owner(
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

pub(super) async fn bootstrap_diagnostics(
    drain: &mut Diagnostics,
    signals: &mut Signals,
) -> io::Result<()> {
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

pub(super) async fn control_work<T: Send + 'static>(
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

pub(super) async fn wait_tick(signals: &mut Signals, deadline: Option<Instant>) -> io::Result<()> {
    let tick = Instant::now() + Duration::from_millis(20);
    tokio::select! {
        _ = signals.recv() => Err(io::ErrorKind::Interrupted.into()),
        _ = tokio::time::sleep_until(deadline.map_or(tick, |deadline| tick.min(deadline))) => {
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) { Err(timed_out()) } else { Ok(()) }
        },
    }
}

/// Wait until the observed owner released its name. A replacement takes the
/// same name, so its published claim ends the wait too.
pub(super) async fn wait_gone(
    observed: &ownership::Record,
    signals: &mut Signals,
    deadline: Option<Instant>,
) -> io::Result<()> {
    while ownership::name_alive(&observed.name)?
        && ownership::record(&observed.name)?
            .is_none_or(|current| current.generation == observed.generation)
    {
        wait_tick(signals, deadline).await?;
    }
    Ok(())
}
