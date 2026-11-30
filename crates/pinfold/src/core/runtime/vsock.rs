//! The host's half of the guest protocol (`init/firecracker.rs`): requests
//! over a box's vsock, and the exec client.

use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;

use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use super::exec_transport::{Cancellable, cancelled, env_payload};
use crate::core::runtime::sockets::Sockets;
use crate::formatting::terminal_text;
use crate::init::exec_wire::{ENV, FAILED, read_frame, write_frame};
use crate::init::{CLEAN, CONTROL_PORT, ENV_SET, EXEC_PORT, STAT, UNMOUNT};

/// The host's absolute deadline for the guest's UNMOUNT answer.
pub(crate) const UNMOUNT_TIMEOUT: Duration = Duration::from_secs(30);

/// Box work runs as the exec service's user and can stop it from
/// answering, so every exec-service handshake and request has a deadline.
const EXEC_DEADLINE: Duration = Duration::from_secs(10);

/// Host-initiated connections to a box's guest listeners.
pub(crate) trait Dial {
    /// A connection to the guest's `port`, bounded by `deadline` and
    /// `cancel`. The stream is nonblocking.
    fn dial(
        &self,
        port: u32,
        deadline: Instant,
        cancel: Option<&AtomicBool>,
        operation: &str,
    ) -> io::Result<UnixStream>;
}

/// Read the answer to a request: the payload of a frame of `kind`, or the
/// guest's FAILED text as the error.
fn answer(stream: &mut impl Read, kind: u8) -> io::Result<Vec<u8>> {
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
    guest: &impl Dial,
    vars: &[(OsString, OsString)],
    cancel: &AtomicBool,
) -> io::Result<()> {
    cancelled(Some(cancel))?;
    let deadline = Instant::now() + EXEC_DEADLINE;
    let stream = guest.dial(EXEC_PORT, deadline, Some(cancel), "exec handshake")?;
    let mut transport = Cancellable::startup(&stream, cancel);
    write_frame(&mut transport, ENV, &env_payload(vars))?;
    answer(&mut transport, ENV_SET).map(drop)
}

/// The work cgroup's memory current and peak, pids current and max, and
/// OOM kills.
pub fn stat(guest: &impl Dial) -> io::Result<[Option<u64>; 5]> {
    let deadline = Instant::now() + EXEC_DEADLINE;
    let mut stream = guest.dial(EXEC_PORT, deadline, None, "box stat")?;
    // After the handshake, each read gets its own timeout.
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(EXEC_DEADLINE))?;
    write_frame(&mut stream, STAT, &[])?;
    let payload = answer(&mut stream, STAT)?;
    let mut values = [None; 5];
    let (fields @ [_, _, _, _, _], []) = payload.as_chunks::<9>() else {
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
pub fn unmount(guest: &impl Dial) -> io::Result<()> {
    let deadline = Instant::now() + UNMOUNT_TIMEOUT;
    let mut stream = guest.dial(CONTROL_PORT, deadline, None, "box unmount")?;
    let mut transport = Bounded {
        stream: &mut stream,
        deadline,
    };
    write_frame(&mut transport, UNMOUNT, &[])?;
    answer(&mut transport, CLEAN).map(drop)
}

struct Bounded<'a> {
    stream: &'a mut UnixStream,
    deadline: Instant,
}

impl Read for Bounded<'_> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        crate::core::pipe::read(self.stream, bytes, self.deadline, None, "box unmount")
    }
}

impl Write for Bounded<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        crate::core::pipe::write_all(self.stream, bytes, self.deadline, None, "box unmount")?;
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn unanswered(port: u32) -> io::Error {
    io::Error::other(format!("the box does not answer on vsock port {port}"))
}

/// The generation's vsock socket: Firecracker's own, or on macOS the box
/// owner's, which hands over a connection it opened through VZ.
impl Dial for Sockets {
    fn dial(
        &self,
        port: u32,
        deadline: Instant,
        cancel: Option<&AtomicBool>,
        operation: &str,
    ) -> io::Result<UnixStream> {
        let mut connection = self.connect(deadline, cancel)?;
        connection.set_nonblocking(true)?;
        crate::core::pipe::write_all(
            &mut connection,
            format!("CONNECT {port}\n").as_bytes(),
            deadline,
            cancel,
            operation,
        )?;
        #[cfg(target_os = "macos")]
        return received(&connection, port, deadline, cancel, operation);
        #[cfg(target_os = "linux")]
        {
            // One byte at a time: what follows the line is the guest's.
            let mut line = Vec::new();
            let mut byte = [0];
            while line.len() < 64 {
                match crate::core::pipe::read(
                    &mut connection,
                    &mut byte,
                    deadline,
                    cancel,
                    operation,
                )? {
                    0 => break,
                    _ if byte[0] == b'\n' => break,
                    _ => line.push(byte[0]),
                }
            }
            if !line.starts_with(b"OK ") {
                return Err(unanswered(port));
            }
            Ok(connection)
        }
    }
}

/// The owner's answer to a CONNECT: `OK` and a newline, carrying the
/// connection (`vz::Box`'s broker).
#[cfg(target_os = "macos")]
fn received(
    owner: &UnixStream,
    port: u32,
    deadline: Instant,
    cancel: Option<&AtomicBool>,
    operation: &str,
) -> io::Result<UnixStream> {
    use nix::sys::socket::{ControlMessageOwned, MsgFlags, recvmsg};
    use std::os::fd::{AsFd, AsRawFd, FromRawFd};
    let (mut line, mut connection) = (Vec::new(), None);
    while !line.ends_with(b"\n") && line.len() < 64 {
        crate::core::pipe::wait_ready(
            Some(owner.as_fd()),
            nix::poll::PollFlags::POLLIN,
            deadline,
            cancel,
            operation,
        )?;
        let mut bytes = [0; 64];
        let mut space = nix::cmsg_space!(std::os::fd::RawFd);
        let mut iov = [io::IoSliceMut::new(&mut bytes)];
        let message = match recvmsg::<()>(
            owner.as_raw_fd(),
            &mut iov,
            Some(&mut space),
            MsgFlags::MSG_DONTWAIT,
        ) {
            Ok(message) => message,
            Err(nix::errno::Errno::EAGAIN | nix::errno::Errno::EINTR) => continue,
            Err(error) => return Err(error.into()),
        };
        for control in message.cmsgs()? {
            if let ControlMessageOwned::ScmRights(fds) = control {
                for fd in fds {
                    // SAFETY: the kernel gave this process the descriptor.
                    let stream = unsafe { UnixStream::from_raw_fd(fd) };
                    connection.get_or_insert(stream);
                }
            }
        }
        let count = message.bytes;
        if count == 0 {
            break;
        }
        line.extend_from_slice(&bytes[..count]);
    }
    match connection {
        Some(connection) if line == b"OK\n" => {
            connection.set_nonblocking(true)?;
            Ok(connection)
        }
        _ => Err(unanswered(port)),
    }
}

/// Run a command over a new exec connection.
pub fn exec(
    guest: &impl Dial,
    context: &crate::core::runtime::ExecContext<'_>,
    argv: &[String],
) -> io::Result<i32> {
    let deadline = Instant::now() + EXEC_DEADLINE;
    let connection = guest.dial(EXEC_PORT, deadline, context.cancel, "exec handshake")?;
    super::exec_transport::exec(&connection, &connection, || Ok(false), context, argv)
}
