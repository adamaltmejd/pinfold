//! Stopping running project owners and retiring orphaned boxes.

use std::io;

use tokio::time::Instant;

use super::control::{connect, control_work, timed_out, wait_gone, wait_tick};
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
            return control_work(signals, Some(deadline), move || {
                clean::remove_orphan(&observed.name, Some(&observed.generation), &lock)
            })
            .await;
        }
        match ownership::record(&observed.name)? {
            Some(current) if current.generation == observed.generation => {
                if current.retiring {
                    wait_gone(&observed, signals, Some(deadline)).await?;
                    continue;
                }
            }
            None => {
                wait_gone(&observed, signals, Some(deadline)).await?;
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
                                wait_gone(&observed, signals, Some(deadline)).await?;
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
    wait_gone(&observed, signals, None).await?;
    teardown.result().map(|()| true)
}
