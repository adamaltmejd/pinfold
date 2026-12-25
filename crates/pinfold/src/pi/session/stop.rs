//! Stopping the observed box of a project.

use std::io;

use tokio::time::Instant;

use super::control::{control_work, timed_out, wait_gone, wait_tick};
use super::discovery::attaches_project;
use crate::core::r#box::{DISKS_UNCLEAN, Signals};
use crate::core::clean;
use crate::core::ownership::{self, StopAnswer};

/// Stop the observed generation with the request `box down` sends, or retire
/// its dead owner's claim. Returns whether this ended a box. `deadline` bounds
/// the wait for a claim that is a home step's or may yet be.
pub(super) async fn stop_target(
    project: &str,
    mut observed: ownership::Record,
    signals: &mut Signals,
    deadline: Instant,
) -> io::Result<bool> {
    // A live home step's box is not `stop`'s to end, and a claim shows whose
    // it is only once it records its disks.
    while !attaches_project(project, &observed) && ownership::name_alive(&observed.name)? {
        wait_tick(signals, Some(deadline)).await?;
        match ownership::record(&observed.name)? {
            Some(current) if current.generation == observed.generation => observed = current,
            _ => {
                wait_gone(&observed, signals, Some(deadline)).await?;
                return Ok(false);
            }
        }
    }
    let target = observed.clone();
    let answer = control_work(signals, None, move || {
        let (name, generation) = (&target.name, &target.generation);
        loop {
            if let Some(lock) = ownership::try_name_lock(name)? {
                return Ok(match clean::remove_orphan(name, Some(generation), &lock)? {
                    true => StopAnswer::Done,
                    false => StopAnswer::Gone,
                });
            }
            let answer =
                ownership::request_stop(name, Some(&target)).map_err(|error| {
                    match error.kind() {
                        io::ErrorKind::TimedOut => timed_out(),
                        kind => io::Error::new(kind, format!("teardown-failed: {error}")),
                    }
                })?;
            // An owner that died unasked left its claim to retire.
            let left = matches!(answer, StopAnswer::Gone)
                && ownership::record(name)?.is_some_and(|left| left.generation == *generation);
            if !left {
                return Ok(answer);
            }
        }
    })
    .await?;
    wait_gone(&observed, signals, None).await?;
    match answer {
        StopAnswer::Done => Ok(true),
        StopAnswer::Unclean => Err(io::Error::other(DISKS_UNCLEAN)),
        StopAnswer::Gone => Ok(false),
    }
}
