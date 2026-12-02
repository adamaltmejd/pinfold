//! The host's half of the guest protocol (`init/firecracker.rs`): requests
//! over a box's vsock, and the exec client.

use std::ffi::OsString;
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;

use std::sync::atomic::AtomicBool;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use super::exec_transport::put;
use crate::core::pipe::{self, Bounded, check_cancel};
use crate::core::runtime::sockets::Sockets;
use crate::formatting::terminal_text;
use crate::init::exec_wire::{ENV, FAILED, read_frame, write_frame};
use crate::init::{CLEAN, CONTROL_PORT, ENV_SET, EXEC_PORT, STAT, TIME, UNMOUNT};

/// The host's absolute deadline for the guest's UNMOUNT answer.
pub(crate) const UNMOUNT_TIMEOUT: Duration = Duration::from_secs(30);

/// How often the owner sends the host's wall clock to PID 1 (Time).
const CLOCK_INTERVAL: Duration = Duration::from_secs(60);

/// A clock request's deadline. PID 1 steps to the stamp it reads, so a
/// stamp read late would set the guest behind: the request is short, and
/// none is left in flight across the unmount.
const CLOCK_DEADLINE: Duration = Duration::from_secs(5);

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
    check_cancel(cancel)?;
    let deadline = Instant::now() + EXEC_DEADLINE;
    let stream = guest.dial(EXEC_PORT, deadline, Some(cancel), "exec handshake")?;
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
    let stream = guest.dial(CONTROL_PORT, deadline, None, "box unmount")?;
    let mut transport = Bounded {
        stream: &stream,
        deadline: Some(deadline),
        cancel: None,
        operation: "box unmount",
    };
    write_frame(&mut transport, UNMOUNT, &[])?;
    answer(&mut transport, CLEAN).map(drop)
}

/// Send the host's wall clock to PID 1 on `stream`, a new connection to
/// its control port, stamped just before the write.
pub(crate) fn set_time(stream: &UnixStream, deadline: Instant) -> io::Result<()> {
    let mut transport = Bounded {
        stream,
        deadline: Some(deadline),
        cancel: None,
        operation: "box clock",
    };
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_err(io::Error::other)?;
    let nanos = u64::try_from(now.as_nanos()).map_err(io::Error::other)?;
    write_frame(&mut transport, TIME, &nanos.to_be_bytes())?;
    answer(&mut transport, CLEAN).map(drop)
}

/// The owner's half of Time: sends the host's wall clock to PID 1 from
/// ready, and again an interval after each send ends, until stopped.
pub(crate) struct Clock {
    stop: mpsc::Sender<()>,
    worker: thread::JoinHandle<()>,
}

impl Clock {
    /// `send` connects to PID 1 and sends the time once, by its deadline.
    pub(crate) fn start(
        send: impl Fn(Instant) -> io::Result<()> + Send + 'static,
    ) -> io::Result<Clock> {
        let (stop, stopped) = mpsc::channel();
        let worker = thread::Builder::new()
            .name("box-clock".into())
            .spawn(move || {
                loop {
                    // A failed send waits for the next interval; the VM's
                    // end is the runtime's to report.
                    let _ = send(Instant::now() + CLOCK_DEADLINE);
                    if stopped.recv_timeout(CLOCK_INTERVAL) != Err(mpsc::RecvTimeoutError::Timeout)
                    {
                        return;
                    }
                }
            })?;
        Ok(Clock { stop, worker })
    }

    /// Stop sending, and wait out a send in flight, so no stamp reaches PID 1
    /// after the unmount has held it.
    pub(crate) async fn stop(self) {
        let Clock { stop, worker } = self;
        drop(stop);
        let _ = tokio::task::spawn_blocking(move || worker.join()).await;
    }
}

fn unanswered(port: u32) -> io::Error {
    io::Error::other(format!("the box does not answer on vsock port {port}"))
}

/// The generation's vsock socket: Firecracker's own, or on macOS the box
/// owner's broker, which relays a connection it opened through VZ. Both
/// answer a CONNECT with a line starting `OK `.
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
        pipe::write_all(
            &mut connection,
            format!("CONNECT {port}\n").as_bytes(),
            deadline,
            cancel,
            operation,
        )?;
        // What follows the line is the guest's.
        let line = pipe::read_line(&mut connection, deadline, cancel, operation)?;
        if !line.starts_with(b"OK ") {
            return Err(unanswered(port));
        }
        Ok(connection)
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
    super::exec_transport::exec(&connection, context, argv)
}
