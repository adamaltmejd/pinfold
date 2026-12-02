//! Nonblocking pipes and sockets with optional absolute deadlines and
//! cancellation.

use std::io::{self, Read, Write};
use std::os::fd::AsFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use nix::fcntl::{FcntlArg, OFlag, fcntl};
use nix::poll::{PollFd, PollFlags, poll};

const CANCEL_INTERVAL: Duration = Duration::from_millis(100);

pub(crate) fn nonblocking(pipe: &impl AsFd, operation: &str) -> io::Result<()> {
    let failed = |_| io::Error::other(format!("{operation} pipe configuration failed"));
    let flags = OFlag::from_bits_truncate(fcntl(pipe, FcntlArg::F_GETFL).map_err(failed)?);
    fcntl(pipe, FcntlArg::F_SETFL(flags | OFlag::O_NONBLOCK)).map_err(failed)?;
    Ok(())
}

pub(crate) fn check_cancel(cancel: &AtomicBool) -> io::Result<()> {
    if cancel.load(Ordering::Acquire) {
        Err(io::ErrorKind::Interrupted.into())
    } else {
        Ok(())
    }
}

/// `Duration::MAX` with no deadline.
pub(super) fn remaining(
    deadline: impl Into<Option<Instant>>,
    cancel: Option<&AtomicBool>,
    operation: &str,
) -> io::Result<Duration> {
    if cancel.is_some_and(|cancel| cancel.load(Ordering::Acquire)) || super::process::is_cancelled()
    {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            format!("{operation} cancelled"),
        ));
    }
    let Some(deadline) = deadline.into() else {
        return Ok(Duration::MAX);
    };
    deadline
        .checked_duration_since(Instant::now())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                format!("{operation} deadline exceeded"),
            )
        })
}

/// Read what a nonblocking `source` has, waiting for it; 0 at its end.
pub(super) fn read(
    source: &mut (impl Read + AsFd),
    buffer: &mut [u8],
    deadline: impl Into<Option<Instant>>,
    cancel: Option<&AtomicBool>,
    operation: &str,
) -> io::Result<usize> {
    let deadline = deadline.into();
    loop {
        remaining(deadline, cancel, operation)?;
        match source.read(buffer) {
            Ok(read) => return Ok(read),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                wait_ready(
                    Some(source.as_fd()),
                    PollFlags::POLLIN,
                    deadline,
                    cancel,
                    operation,
                )?;
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return Err(io::Error::other(format!("{operation} output failed"))),
        }
    }
}

/// Write all of `bytes` to a nonblocking `sink`, waiting for room.
pub(crate) fn write_all(
    sink: &mut (impl Write + AsFd),
    mut bytes: &[u8],
    deadline: impl Into<Option<Instant>>,
    cancel: Option<&AtomicBool>,
    operation: &str,
) -> io::Result<()> {
    let deadline = deadline.into();
    while !bytes.is_empty() {
        remaining(deadline, cancel, operation)?;
        match sink.write(bytes) {
            Ok(0) => return Err(io::Error::other(format!("{operation} input closed"))),
            Ok(written) => bytes = &bytes[written..],
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                wait_ready(
                    Some(sink.as_fd()),
                    PollFlags::POLLOUT,
                    deadline,
                    cancel,
                    operation,
                )?;
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return Err(io::Error::other(format!("{operation} input failed"))),
        }
    }
    Ok(())
}

/// Read a line of at most 64 bytes, without its newline, one byte at a
/// time: what follows it is the next reader's.
pub(crate) fn read_line(
    source: &mut (impl Read + AsFd),
    deadline: Instant,
    cancel: Option<&AtomicBool>,
    operation: &str,
) -> io::Result<Vec<u8>> {
    let mut line = Vec::new();
    let mut byte = [0];
    while line.len() < 64 {
        match read(source, &mut byte, deadline, cancel, operation)? {
            0 => break,
            _ if byte[0] == b'\n' => break,
            _ => line.push(byte[0]),
        }
    }
    Ok(line)
}

/// A nonblocking stream whose reads and writes wait for it until
/// `deadline`, if any, and fail on cancellation.
pub(crate) struct Bounded<'a, T> {
    pub stream: T,
    pub deadline: Option<Instant>,
    pub cancel: Option<&'a AtomicBool>,
    pub operation: &'a str,
}

/// Not Interrupted: callers of `read` and `write` retry it, and
/// cancellation must end them.
fn aborted(error: io::Error) -> io::Error {
    if error.kind() == io::ErrorKind::Interrupted {
        io::Error::new(io::ErrorKind::ConnectionAborted, error)
    } else {
        error
    }
}

impl<T: Read + AsFd> Read for Bounded<'_, T> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        read(
            &mut self.stream,
            bytes,
            self.deadline,
            self.cancel,
            self.operation,
        )
        .map_err(aborted)
    }
}

impl<T: Write + AsFd> Write for Bounded<'_, T> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        write_all(
            &mut self.stream,
            bytes,
            self.deadline,
            self.cancel,
            self.operation,
        )
        .map_err(aborted)?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// With no fd, wait for the next cancellation check or deadline.
pub(super) fn wait_ready(
    fd: Option<std::os::fd::BorrowedFd<'_>>,
    events: PollFlags,
    deadline: impl Into<Option<Instant>>,
    cancel: Option<&AtomicBool>,
    operation: &str,
) -> io::Result<()> {
    let deadline = deadline.into();
    loop {
        let timeout = remaining(deadline, cancel, operation)?.min(CANCEL_INTERVAL);
        let mut fds: Vec<_> = fd.into_iter().map(|fd| PollFd::new(fd, events)).collect();
        let millis = timeout.as_millis().max(1) as u16;
        match poll(&mut fds, millis) {
            Ok(n) if n > 0 || fd.is_none() => return Ok(()),
            Ok(_) | Err(nix::errno::Errno::EINTR) => continue,
            Err(_) => return Err(io::Error::other(format!("{operation} pipe wait failed"))),
        }
    }
}
