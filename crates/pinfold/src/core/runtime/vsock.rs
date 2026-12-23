//! The host's half of the guest protocol (`init/guest.rs`): requests
//! over a box's vsock.

use std::ffi::OsString;
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use crate::core::pipe::{Bounded, check_cancel, remaining};
use crate::core::runtime::sockets::Sockets;
use crate::core::runtime::vz::Connector;
use crate::formatting::terminal_text;
use crate::init::exec_wire::{ENV, FAILED, read_frame, write_frame};
use crate::init::wire::put;
use crate::init::{CLEAN, CONTROL_PORT, ENV_SET, EXEC_PORT, STAT, UNMOUNT};

/// The host's absolute deadline for the guest's UNMOUNT answer.
pub(crate) const UNMOUNT_TIMEOUT: Duration = Duration::from_secs(30);

/// Box work runs as the exec service's user and can stop it from
/// answering, so every exec-service handshake and request has a deadline.
pub(crate) const EXEC_DEADLINE: Duration = Duration::from_secs(10);

/// Read the answer to a request: the payload of a frame of `kind`, or the
/// guest's FAILED text as the error.
pub(super) fn answer(stream: &mut impl Read, kind: u8) -> io::Result<Vec<u8>> {
    let (got, payload) = read_frame(stream)?;
    match got {
        _ if got == kind => Ok(payload),
        FAILED => Err(io::Error::other(terminal_text(&String::from_utf8_lossy(
            &payload,
        )))),
        _ => Err(io::Error::other(format!("the box answered frame {got}"))),
    }
}

/// Give the exec service the box's environment, once.
pub fn set_env(
    guest: &Connector,
    vars: &[(OsString, OsString)],
    cancel: &AtomicBool,
) -> io::Result<()> {
    check_cancel(cancel)?;
    let deadline = Instant::now() + EXEC_DEADLINE;
    let stream = guest.dial(EXEC_PORT, || {
        remaining(deadline, Some(cancel), "exec handshake").map(drop)
    })?;
    let mut transport = Bounded {
        stream: &stream,
        deadline: None,
        cancel: Some(cancel),
        operation: "exec handshake",
    };
    let mut payload = Vec::new();
    payload.extend((vars.len() as u32).to_be_bytes());
    for (name, value) in vars {
        put(&mut payload, name.as_bytes());
        put(&mut payload, value.as_bytes());
    }
    write_frame(&mut transport, ENV, &payload)?;
    answer(&mut transport, ENV_SET).map(drop)
}

/// The work cgroup's memory current and peak, the user cgroup's pids current
/// and max, OOM kills, and rejected forks.
pub fn stat(guest: &Sockets) -> io::Result<[Option<u64>; 6]> {
    let deadline = Instant::now() + EXEC_DEADLINE;
    let mut stream = guest.connect(deadline, None)?;
    stream.set_read_timeout(Some(EXEC_DEADLINE))?;
    write_frame(&mut stream, STAT, &[])?;
    let payload = answer(&mut stream, STAT)?;
    let mut values = [None; 6];
    let (fields @ [_, _, _, _, _, _], []) = payload.as_chunks::<9>() else {
        return Err(io::Error::other("the box's STAT has the wrong length"));
    };
    for (value, field) in values.iter_mut().zip(fields) {
        if field[0] != 0 {
            *value = Some(u64::from_be_bytes(field[1..].try_into().unwrap()));
        }
    }
    Ok(values)
}

/// Ask PID 1 to kill the work cgroup, sync and unmount every attachment.
pub fn unmount(guest: &Connector) -> io::Result<()> {
    let deadline = Instant::now() + UNMOUNT_TIMEOUT;
    let stream = guest.dial(CONTROL_PORT, || {
        remaining(deadline, None, "box unmount").map(drop)
    })?;
    let mut transport = Bounded {
        stream: &stream,
        deadline: Some(deadline),
        cancel: None,
        operation: "box unmount",
    };
    write_frame(&mut transport, UNMOUNT, &[])?;
    answer(&mut transport, CLEAN).map(drop)
}
