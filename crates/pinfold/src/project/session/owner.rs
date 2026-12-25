//! Project owner daemon: startup supervision, control socket admission, and teardown drain.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::MetadataExt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use nix::libc;
use tokio::net::UnixStream;
use tokio::net::unix::OwnedWriteHalf;
use tokio::sync::{mpsc, watch};
use tokio::time::{Instant, timeout_at};

use super::{CONTROL, launch_key, protocol, timed_out, unavailable};
use crate::core::r#box::{Box, Shutdown, Signals};
use crate::core::process::Listener;
use crate::core::runtime::{self, sockets};
use crate::core::{host_space, ownership, runs};
use crate::formatting::terminal_text;
use crate::project::session_snapshot::Snapshot;
use crate::project::session_wire::{self as wire, Intent, Reply, Request, Teardown};
use crate::project::{rex, state};

pub(crate) fn owner(args: &[String]) -> io::Result<i32> {
    // The client starts its owner by path, where an upgrade may have put
    // another version since the client began.
    let Some((env!("CARGO_PKG_VERSION"), descriptors)) = args
        .split_first()
        .map(|(version, rest)| (version.as_str(), rest))
    else {
        return Err(io::Error::other("executable-replaced: rerun the command"));
    };
    let descriptors: Vec<i32> = descriptors
        .iter()
        .map(|arg| arg.parse().map_err(|_| protocol()))
        .collect::<io::Result<_>>()?;
    if descriptors.len() != 3
        || descriptors.iter().any(|fd| *fd < 3)
        || descriptors
            .iter()
            .copied()
            .collect::<std::collections::BTreeSet<_>>()
            .len()
            != 3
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
    let maintenance = files.next().expect("maintenance");
    tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?.block_on(async move {
        let mut signals = Signals::with_hangup()?;
        let mut stream = UnixStream::from_std(socket)?;
        let Request::Bootstrap { project, intent, snapshot, op_values } = wire::read::<Request>(&mut stream, false).await? else { return Err(protocol()) };
        if state::validate_name(&project).is_err() { return Err(protocol()); }
        let own_maintenance = ownership::project_lock(&project)?;
        same_file(&maintenance, &own_maintenance)?;
        same_file(&launch, &ownership::open_lock(&launch_key(&project))?)?;
        if unsafe { libc::flock(launch.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } < 0 { return Err(protocol()); }
        drop(maintenance);
        let (events, mut received) = mpsc::channel(64);
        let (reader, mut writer) = stream.into_split();
        let initial = tokio::spawn(watch_departure(reader, 0, events.clone()));
        let mut heartbeat = tokio::time::interval(Duration::from_secs(2));
        let mut owned_box = None;
        let result = async {
        let setup_cancel = Arc::new(AtomicBool::new(false));
        let setup_flag = setup_cancel.clone();
        let setup_project = project.clone();
        let mut resolving = tokio::task::spawn_blocking(move || {
            crate::core::process::with_cancellation(setup_flag, || Snapshot::resolve(&setup_project, Some(op_values), true))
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
        let (cancel, cancelled) = watch::channel(false);
        let mut disconnected = false;
        let image_id = resolved.snapshot.image_id().ok_or_else(unavailable)?.to_string();
        let values = resolved.values;
        let started = {
        let startup = Box::up_project(&plan, &values, resolved.config.profile, &image_id, &mut signals, cancelled);
        tokio::pin!(startup);
        loop { tokio::select! {
            biased;
            result = &mut startup => break result,
            // Only the starting client's departure: control is not bound yet.
            Some(_) = received.recv() => { let _ = cancel.send(true); disconnected = true; },
            _ = heartbeat.tick() => { let _ = wire::write::<Reply>(&mut writer, Reply::Starting {}).await; },
        }}
        };
        // Admission compares the encoded snapshot; the started proxy holds its own headers.
        drop(values);
        let box_ = match started {
            Ok(box_) => {
                // The box holds its own copy through teardown and drops it before
                // its name, so a `stop` that saw the owner leave finds the project
                // lock free.
                drop(own_maintenance);
                box_
            }
            Err(error) => {
                // Keep project state if startup already created a project disk so
                // `disk list` retains its origin; early owner refusals create
                // neither disks nor state.
                if project_disks_exist(&project).unwrap_or(true) {
                    let _ = state::create_state(&project);
                }
                drop(own_maintenance);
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
        let box_ = owned_box.insert(box_);
        let run_id = box_.run_id.clone();
        // This owner still holds the launch lock, so no client looks for
        // the control socket before the start is acknowledged.
        let ready: Result<Listener, io::Result<Shutdown>> = async {
            state::create_state(&project).map_err(Err)?;
            let listener = sockets::bind(&sockets::control(&run_id))
                .and_then(Listener::from_std)
                .map_err(Err)?;
            let ended = if disconnected {
                Some(Shutdown::Signal)
            } else {
                timeout_at(Instant::now() + CONTROL, box_.ended_if_ready())
                    .await
                    .map_err(|_| timed_out())
                    .and_then(|r| r)
                    .map_err(Err)?
            };
            ended.map_or(Ok(listener), |ended| Err(Ok(ended)))
        }
        .await;
        let relay = rex::Rex::new(&run_id, &project);
        let listener = match ready {
        Ok(listener) => listener,
        Err(reason) => {
            let box_ = owned_box.take().expect("owned box");
            let _ = wire::write::<Reply>(
                &mut writer,
                Reply::Draining {
                    generation: run_id.clone(),
                },
            )
            .await;
            let initial_reason = reason.as_ref().map_or("owner-unavailable", |reason| {
                if *reason == Shutdown::Signal {
                    "stopped"
                } else {
                    reason.as_str()
                }
            });
            let (down, ended, reason_name) = teardown(
                box_,
                &run_id,
                reason.as_ref().ok().map(Shutdown::terminal),
                initial_reason,
                relay,
            )
            .await;
            let _ = wire::write::<Reply>(
                &mut writer,
                Reply::Ended {
                    generation: run_id.clone(),
                    reason: reason_name,
                    teardown: ended,
                },
            )
            .await;
            reason?;
            down?;
            return Ok(125);
        }
        };
        let control = ControlPlane { listener, accept_open: true, tasks: tokio::task::JoinSet::new(), events, received };
        let mut leases = BTreeMap::new();
        let keep = !matches!(intent, Intent::Join);
        nix::unistd::dup2_stderr(File::options().write(true).open("/dev/null")?)?;
        let box_ = owned_box.take().expect("owned box");
        // Commit before acknowledgement, including when that acknowledgement is lost.
        let reply = if keep { Reply::Kept { name: plan.name.clone(), generation: run_id.clone(), rex: None } }
            else { Reply::Admitted { name: plan.name.clone(), generation: run_id.clone() } };
        let acknowledged = wire::write::<Reply>(&mut writer, reply).await;
        drop(launch);
        if !keep && acknowledged.is_ok() {
            leases.insert(0, writer);
        }
        serve(box_, &plan.name, &project, resolved.snapshot, control, leases, keep, relay, &mut signals).await
        }.await;
        initial.abort(); let _ = initial.await;
        if result.is_err() {
            let down = match owned_box.as_mut() { Some(box_) => box_.down(None).await, None => Ok(()) };
            if let Err(error) = down { eprintln!("pinfold: owner cleanup: {}", terminal_text(&error.to_string())); }
        }
        result
    })
}

fn project_disks_exist(project: &str) -> io::Result<bool> {
    for name in state::disk_names(project) {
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

struct ControlPlane {
    listener: Listener,
    accept_open: bool,
    tasks: tokio::task::JoinSet<()>,
    events: mpsc::Sender<Event>,
    received: mpsc::Receiver<Event>,
}

#[allow(clippy::too_many_arguments)]
async fn serve(
    mut box_: Box,
    name: &str,
    project: &str,
    snapshot: Snapshot,
    mut control: ControlPlane,
    mut leases: BTreeMap<u64, OwnedWriteHalf>,
    mut keep: bool,
    relay: rex::Rex,
    signals: &mut Signals,
) -> io::Result<i32> {
    let generation = box_.run_id.clone();
    let mut next = 1u64;
    let mut final_leave = None;
    control.tasks.spawn(host_space::watch(project.to_owned()));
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
            Some(event) = control.received.recv() => match event {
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
                    if !request.addresses(project, &generation) {
                        let _ = wire::write::<Reply>(&mut stream, Reply::error("session-protocol")).await; continue;
                    }
                    let fields = match &request {
                        Request::Join { snapshot: candidate, .. } | Request::Keep { snapshot: candidate, .. } => snapshot.differences(candidate),
                        _ => unreachable!(),
                    };
                    if !fields.is_empty() { let _ = wire::write::<Reply>(&mut stream, Reply::Error { reason: "config-changed".into(), fields }).await; continue; }
                    match request {
                        Request::Keep { rex: false, .. } => { keep = true; let _ = wire::write::<Reply>(&mut stream, Reply::Kept { name: name.to_owned(), generation: generation.clone(), rex: None }).await; },
                        // Relay setup runs exec helpers; admission and box_.ended() keep running.
                        Request::Keep { rex: true, .. } => {
                            keep = true;
                            let (relay, name, generation) = (relay.clone(), name.to_owned(), generation.clone());
                            control.tasks.spawn(async move {
                                // Setup cancelled by shutdown answers as a draining owner does.
                                let reply = match relay.request().await {
                                    Some(status) => Reply::Kept { name, generation, rex: Some(status) },
                                    None => Reply::Draining { generation },
                                };
                                let _ = wire::write::<Reply>(&mut stream, reply).await;
                            });
                        },
                        Request::Join { .. } => {
                            let id = next; next += 1;
                            let (reader, mut writer) = stream.into_split();
                            let reply = wire::write::<Reply>(&mut writer, Reply::Admitted { name: name.to_owned(), generation: generation.clone() }).await;
                            if reply.is_err() { continue; }
                            leases.insert(id, writer);
                            control.tasks.spawn(watch_departure(reader, id, control.events.clone()));
                        }
                        _ => unreachable!(),
                    }
                }
            },
            accepted = control.listener.accept(), if control.accept_open => {
                if let Err(error) = queue_accepted(
                    accepted,
                    &mut control.accept_open,
                    &mut control.tasks,
                    &control.events,
                )
                {
                    break Err(error);
                }
            },
            Some(_) = control.tasks.join_next(), if !control.tasks.is_empty() => {},
        }
    };
    relay.begin_close();
    let drain = tokio::spawn(drain(control, project.to_string(), generation.clone()));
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
        let initial_reason = terminal
            .as_ref()
            .map_or("owner-unavailable", |terminal| terminal.reason);
        let (terminal, serving_error) = match terminal {
            Ok(terminal) => (Some(terminal), None),
            Err(error) => (None, Some(error)),
        };
        let (down, ended, reason) =
            teardown(box_, &generation, terminal, initial_reason, relay).await;
        let reply = || Reply::Ended {
            generation: generation.clone(),
            reason: reason.clone(),
            teardown: ended,
        };
        if let Some(mut writer) = final_leave {
            let reply = if ended == Teardown::Clean && reason == "sessions-ended" {
                Reply::Left {}
            } else {
                reply()
            };
            let _ = wire::write::<Reply>(&mut writer, reply).await;
        }
        for (_, mut writer) in leases {
            let _ = wire::write::<Reply>(&mut writer, reply()).await;
        }
        down.and_then(|()| serving_error.map_or(Ok(0), Err))
    };
    let result = finish.await;
    drain.abort();
    let _ = drain.await;
    result
}

async fn teardown(
    mut box_: Box,
    generation: &str,
    terminal: Option<runs::Terminal>,
    initial_reason: &str,
    relay: rex::Rex,
) -> (io::Result<()>, Teardown, String) {
    relay.close().await;
    let down = box_.down(terminal).await;
    let reason = if box_.audit_failed() {
        "audit-log".into()
    } else {
        initial_reason.to_string()
    };
    if down.is_err() {
        runs::write_teardown_failure(generation);
    }
    let ended = match (&down, box_.unclean()) {
        (Err(_), _) => Teardown::Failed,
        (Ok(()), Some(_)) => Teardown::Unclean,
        (Ok(()), None) => Teardown::Clean,
    };
    (down, ended, reason)
}

fn queue_accepted(
    accepted: io::Result<(UnixStream, std::os::unix::net::SocketAddr)>,
    accept_open: &mut bool,
    tasks: &mut tokio::task::JoinSet<()>,
    events: &mpsc::Sender<Event>,
) -> io::Result<()> {
    match accepted {
        Ok((stream, _)) => {
            if wire::peer(&stream).is_ok() {
                tasks.spawn(read_first(stream, events.clone()));
            }
            Ok(())
        }
        Err(error) if accept_fatal(&error) => {
            *accept_open = false;
            Err(error)
        }
        Err(_) => Ok(()),
    }
}

/// Answer clients while teardown runs: the box is going, so look again.
async fn drain(mut control: ControlPlane, project: String, generation: String) {
    loop {
        tokio::select! {
            Some(event) = control.received.recv() => {
                if let Event::Request { mut stream, request } = event {
                    let reply = if request.addresses(&project, &generation) {
                        Reply::Draining { generation: generation.clone() }
                    } else {
                        Reply::error("session-protocol")
                    };
                    let _ = wire::write::<Reply>(&mut stream, reply).await;
                }
            },
            Some(_) = control.tasks.join_next(), if !control.tasks.is_empty() => {},
            accepted = control.listener.accept(), if control.accept_open => {
                let _ = queue_accepted(
                    accepted,
                    &mut control.accept_open,
                    &mut control.tasks,
                    &control.events,
                );
            },
        }
    }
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
