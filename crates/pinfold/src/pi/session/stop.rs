//! Stopping running project owners and retiring orphaned boxes.

use std::fs::File;
use std::io;

use nix::fcntl::Flock;
use tokio::time::Instant;

use super::control::{connect, control_work, timed_out, unavailable, wait_name, wait_tick};
use super::discovery::{Locator, read_locator, remove_matching_locator};
use crate::core::r#box::Signals;
use crate::core::{clean, ownership};
use crate::pi::session_wire::{self as wire, Reply, Request, Teardown};

pub(super) async fn stop_target(
    project: String,
    observed: ownership::Record,
    signals: &mut Signals,
    deadline: Instant,
) -> io::Result<bool> {
    let mut accepted = false;
    let teardown = loop {
        if let Some(lock) = ownership::try_name_lock(&observed.name)? {
            return finish_stopped_orphan(&project, &observed, lock, signals, Some(deadline)).await;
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
                remove_matching_locator(&project, &observed)?;
                return Ok(false);
            }
            Some(_) => return Ok(false),
        }
        match connect(&observed.generation, signals, deadline).await {
            Ok(mut stream) => {
                let send = tokio::select! {
                    biased;
                    _ = signals.recv() => return Err(io::ErrorKind::Interrupted.into()),
                    _ = tokio::time::sleep_until(deadline) => return Err(timed_out()),
                    sent = wire::write(&mut stream, Request::Stop {
                        project: project.clone(),
                        generation: observed.generation.clone(),
                    }) => sent,
                };
                let exchange: io::Result<Teardown> = match send {
                    Ok(()) => loop {
                        let reply = tokio::select! {
                            biased;
                            _ = signals.recv() => return Err(io::ErrorKind::Interrupted.into()),
                            _ = tokio::time::sleep_until(deadline), if !accepted => return Err(timed_out()),
                            reply = wire::read::<Reply>(&mut stream, true) => reply,
                        };
                        match reply {
                            Ok(Reply::Stopping { generation })
                                if generation == observed.generation && !accepted =>
                            {
                                accepted = true;
                            }
                            Ok(Reply::Stopped {
                                generation,
                                teardown,
                            }) if generation == observed.generation => {
                                break if teardown == Teardown::Failed {
                                    Err(io::Error::other("box teardown failed"))
                                } else {
                                    Ok(teardown)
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
                    Ok(teardown) => break teardown,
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
                                remove_matching_locator(&project, &observed)?;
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
    };
    wait_name(&observed.name, signals, None).await?;
    let Some(lock) = ownership::try_name_lock(&observed.name)? else {
        return Err(unavailable());
    };
    let _ = finish_stopped_orphan(&project, &observed, lock, signals, None).await?;
    teardown.result().map(|()| true)
}

async fn finish_stopped_orphan(
    project: &str,
    observed: &ownership::Record,
    lock: Flock<File>,
    signals: &mut Signals,
    deadline: Option<Instant>,
) -> io::Result<bool> {
    let project = project.to_string();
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
        remove_matching_locator(&project, &observed)?;
        Ok(removed)
    })
    .await
}

pub(super) async fn remove_orphan_box(
    locator: &Locator,
    lock: Flock<File>,
    signals: &mut Signals,
    deadline: Instant,
) -> io::Result<bool> {
    let locator = locator.clone();
    control_work(signals, Some(deadline), move || {
        let removed = clean::remove_orphan(&locator.name, locator.generation.as_deref(), &lock)?;
        if let Some(current) = read_locator(&locator.project)?
            && current.name == locator.name
            && current.generation == locator.generation
        {
            current.remove()?;
        }
        Ok(removed)
    })
    .await
}
