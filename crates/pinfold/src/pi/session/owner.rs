//! Project owner daemon: startup supervision, `c.sock` admission, and teardown drain.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use nix::libc;
use tokio::net::UnixStream;
use tokio::net::unix::OwnedWriteHalf;
use tokio::sync::{mpsc, watch};
use tokio::time::{Instant, timeout_at};

use super::{CONTROL, Locator, launch_key, protocol, read_locator, timed_out, unavailable};
use crate::core::r#box::{Box, Shutdown, Signals};
use crate::core::runtime;
use crate::core::{ownership, runs};
use crate::formatting::terminal_text;
use crate::pi::session_snapshot::Snapshot;
use crate::pi::session_wire::{self as wire, Intent, Reply, Request};
use crate::pi::{rex, state};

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
                ControlPlane {
                    listener,
                    accept_open,
                    tasks: startup_tasks,
                    events,
                    received,
                },
                stop_waiters,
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
        let control = ControlPlane {
            listener,
            accept_open,
            tasks: startup_tasks,
            events,
            received,
        };
        serve(box_, &locator, &root, resolved.snapshot, control, leases, keep, relay, &mut signals).await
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

struct ControlPlane {
    listener: crate::core::process::Listener,
    accept_open: bool,
    tasks: tokio::task::JoinSet<()>,
    events: mpsc::Sender<Event>,
    received: mpsc::Receiver<Event>,
}

#[allow(clippy::too_many_arguments)]
async fn serve(
    mut box_: Box,
    locator: &Locator,
    root: &Path,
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
                    if !request.addresses(root, &generation) {
                        let _ = wire::write::<Reply>(&mut stream, Reply::error("session-protocol")).await; continue;
                    }
                    if matches!(request, Request::Stop { .. }) {
                        accept_stop(stream, &generation, &mut stop_waiters).await;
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
                            control.tasks.spawn(async move {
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
                            control.tasks.spawn(watch_departure(reader, id, control.events.clone()));
                        }
                        _ => unreachable!(),
                    }
                }
            },
            accepted = control.listener.accept(), if control.accept_open => {
                match accepted {
                    Ok((stream, _)) => {
                        if wire::peer(&stream).is_ok() {
                            control.tasks.spawn(read_first(stream, control.events.clone()));
                        }
                    }
                    Err(error) if accept_fatal(&error) => {
                        control.accept_open = false;
                        break Err(error);
                    }
                    Err(_) => tokio::task::yield_now().await,
                }
            },
            Some(_) = control.tasks.join_next(), if !control.tasks.is_empty() => {},
        }
    };
    relay.begin_close();
    let (drain_done, drain) = spawn_drain(
        control,
        stop_waiters,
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

/// Acknowledge a `Request::Stop` client and keep its stream open until teardown completes.
async fn accept_stop(mut stream: UnixStream, generation: &str, stop_waiters: &mut Vec<UnixStream>) {
    let _ = wire::write::<Reply>(
        &mut stream,
        Reply::Stopping {
            generation: generation.into(),
        },
    )
    .await;
    stop_waiters.push(stream);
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
        accept_stop(stream, generation, stop_waiters).await;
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
    mut control: ControlPlane,
    mut stop_waiters: Vec<UnixStream>,
    root: PathBuf,
    generation: String,
) -> (watch::Sender<Option<bool>>, tokio::task::JoinHandle<()>) {
    let (drain_done, mut draining) = watch::channel(None::<bool>);
    let drain = tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;
                _ = draining.changed() => break,
                Some(event) = control.received.recv() => {
                    draining_reply(event, &root, &generation, &mut stop_waiters).await;
                },
                Some(_) = control.tasks.join_next(), if !control.tasks.is_empty() => {},
                accepted = control.listener.accept(), if control.accept_open => {
                    queue_accepted(
                        accepted,
                        &mut control.accept_open,
                        &mut control.tasks,
                        &control.events,
                    )
                    .await;
                },
            }
        }
        let teardown_ok = draining.borrow().unwrap_or(false);
        control.tasks.abort_all();
        while control.tasks.join_next().await.is_some() {}
        notify_stopped(
            &mut stop_waiters,
            &mut control.received,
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
        accept_stop(stream, generation, stop_waiters).await;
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
