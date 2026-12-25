//! Exclude process creation while descriptors temporarily lack CLOEXEC.

use nix::errno::Errno;
use nix::poll::{PollFd, PollFlags, poll};
use nix::sys::select::{FD_SETSIZE, FdSet, select};
use nix::sys::signal::SigSet;
use nix::sys::time::{TimeVal, TimeValLike};
use std::cell::RefCell;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

static FORK: Mutex<()> = Mutex::new(());

thread_local! {
    static CANCELLATION: RefCell<Option<Arc<AtomicBool>>> = const { RefCell::new(None) };
}

/// Apply cancellation to captured subprocesses in one blocking operation.
/// Nested scopes and unwinding restore the preceding thread-local context.
pub(crate) fn with_cancellation<T>(cancel: Arc<AtomicBool>, work: impl FnOnce() -> T) -> T {
    struct Restore(Option<Arc<AtomicBool>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            CANCELLATION.with(|active| {
                active.replace(self.0.take());
            });
        }
    }
    let _restore = Restore(CANCELLATION.with(|active| active.replace(Some(cancel))));
    work()
}

pub(crate) fn is_cancelled() -> bool {
    CANCELLATION.with(|active| {
        active
            .borrow()
            .as_ref()
            .is_some_and(|cancel| cancel.load(Ordering::Acquire))
    })
}

pub(crate) fn fork_guard() -> MutexGuard<'static, ()> {
    FORK.lock().unwrap_or_else(|error| error.into_inner())
}

/// Snapshot inherited descriptors while fork is excluded. Keep the guard
/// through spawn: later descriptors must already be atomically CLOEXEC.
pub(crate) fn open_descriptors(_guard: &MutexGuard<'_, ()>) -> io::Result<Vec<RawFd>> {
    std::fs::read_dir("/dev/fd")?
        .map(|entry| {
            entry?
                .file_name()
                .to_str()
                .and_then(|name| name.parse().ok())
                .ok_or_else(|| io::Error::other("invalid descriptor entry"))
        })
        .collect()
}

/// A private pipe to a thread that copies to or from the caller's stdio.
/// Only this pipe's flags change; a shell may share the caller's open file
/// description with other clients. The thread can block on the caller, so
/// nothing joins it before it has finished.
pub(crate) struct StdioRelay {
    endpoint: Option<OwnedFd>,
    copier: Option<JoinHandle<io::Result<()>>>,
    input: bool,
    stop: Arc<AtomicBool>,
}

impl StdioRelay {
    pub(crate) fn new(caller: RawFd, input: bool) -> io::Result<Self> {
        // SAFETY: the caller keeps its descriptor open during this call.
        let caller = unsafe { BorrowedFd::borrow_raw(caller) }.try_clone_to_owned()?;
        let (read, write) = pipe()?;
        let (endpoint, source, sink) = if input {
            (read.into(), caller, write.into())
        } else {
            (write.into(), read.into(), caller)
        };
        super::pipe::nonblocking(&endpoint, "stdio relay")?;
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let copier = std::thread::Builder::new()
            .name("stdio".into())
            .spawn(move || copy_stdio(source.into(), sink.into(), input, &stopped))?;
        Ok(Self {
            endpoint: Some(endpoint),
            copier: Some(copier),
            input,
            stop,
        })
    }

    /// End the input, or the output once what was written is copied.
    pub(crate) fn close(&mut self) {
        self.endpoint.take();
        if self.input {
            self.stop.store(true, Ordering::Release);
        }
    }

    pub(crate) fn finished(&mut self) -> io::Result<bool> {
        if self
            .copier
            .as_ref()
            .is_some_and(|copier| !copier.is_finished())
        {
            return Ok(false);
        }
        self.copier.take().map_or(Ok(true), |copier| {
            copier
                .join()
                .unwrap_or_else(|_| Err(io::Error::other("stdio relay failed")))
                .map(|()| true)
        })
    }
}

/// Whether to read the caller's input now, after waiting up to 100 ms: a
/// blocked read would take input typed after the command ended. A background
/// job's read fails at once. `select`, unlike `poll`, handles `/dev/tty`.
fn readable(source: &File) -> io::Result<bool> {
    if source.as_raw_fd() as usize >= FD_SETSIZE
        || nix::unistd::tcgetpgrp(source).is_ok_and(|group| group != nix::unistd::getpgrp())
    {
        return Ok(true);
    }
    let mut set = FdSet::new();
    set.insert(source.as_fd());
    match select(None, &mut set, None, None, &mut TimeVal::milliseconds(100)) {
        Ok(ready) => Ok(ready > 0),
        Err(Errno::EINTR) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn copy_stdio(mut source: File, mut sink: File, input: bool, stop: &AtomicBool) -> io::Result<()> {
    // With SIGTTIN and SIGTTOU blocked, a background job's read fails and its
    // write succeeds; neither stops the job.
    SigSet::all().thread_block()?;
    let mut bytes = [0u8; 16384];
    loop {
        while input && !readable(&source)? {
            if stop.load(Ordering::Acquire) {
                return Ok(());
            }
        }
        let count = super::pipe::read(&mut source, &mut bytes, None, Some(stop), "stdio relay")?;
        if count == 0 {
            return Ok(());
        }
        let mut rest = &bytes[..count];
        while !rest.is_empty() {
            super::pipe::check_cancel(stop)?;
            match sink.write(rest) {
                Ok(written) => rest = &rest[written..],
                Err(error) => match error.kind() {
                    io::ErrorKind::BrokenPipe => return Ok(()),
                    io::ErrorKind::Interrupted => {}
                    io::ErrorKind::WouldBlock => super::pipe::wait_ready(
                        Some(sink.as_fd()),
                        PollFlags::POLLOUT,
                        None,
                        Some(stop),
                        "stdio relay",
                    )?,
                    _ => return Err(error),
                },
            }
        }
    }
}

/// A full caller stderr must not retain an already completed command.
pub(crate) fn diagnostic(message: impl std::fmt::Display) {
    let deadline = Instant::now() + Duration::from_secs(1);
    let _ = (|| -> io::Result<()> {
        let mut relay = StdioRelay::new(2, false)?;
        super::pipe::write_all(
            &mut relay,
            // One record per line: interpolated text, a tool's stderr
            // included, keeps no line break of its own.
            format!(
                "pinfold: {}\n",
                crate::formatting::terminal_text(&message.to_string())
            )
            .as_bytes(),
            deadline,
            None,
            "diagnostic",
        )?;
        relay.close();
        let mut wait = ExitWait::new();
        while !relay.finished()? {
            super::pipe::remaining(deadline, None, "diagnostic")?;
            wait.poll(&mut [])?;
        }
        Ok(())
    })();
}

impl AsRawFd for StdioRelay {
    fn as_raw_fd(&self) -> RawFd {
        self.endpoint.as_ref().map_or(-1, AsRawFd::as_raw_fd)
    }
}

impl AsFd for StdioRelay {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.endpoint.as_ref().expect("open stdio relay").as_fd()
    }
}

impl Write for StdioRelay {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        nix::unistd::write(self, bytes).map_err(io::Error::from)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for StdioRelay {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

pub(crate) fn pipe() -> io::Result<(io::PipeReader, io::PipeWriter)> {
    let _guard = fork_guard();
    io::pipe()
}

pub(crate) struct Listener {
    socket: tokio::io::unix::AsyncFd<std::os::unix::net::UnixListener>,
}

impl Listener {
    pub(crate) fn from_std(socket: std::os::unix::net::UnixListener) -> io::Result<Self> {
        socket.set_nonblocking(true)?;
        Ok(Self {
            // SAFETY: the owned socket keeps the registered descriptor stable.
            socket: unsafe { tokio::io::unix::AsyncFd::register(socket) }?,
        })
    }

    /// An error, such as EMFILE, returns after a pause: a caller that
    /// retries would otherwise spin.
    pub(crate) async fn accept(
        &self,
    ) -> io::Result<(tokio::net::UnixStream, std::os::unix::net::SocketAddr)> {
        loop {
            let mut ready = self.socket.readable().await?;
            match ready.try_io(|socket| {
                let _guard = fork_guard();
                socket.get_ref().accept()
            }) {
                Ok(accepted) => {
                    let (socket, address) = match accepted {
                        Ok(accepted) => accepted,
                        Err(error) => {
                            tokio::time::sleep(Duration::from_millis(100)).await;
                            return Err(error);
                        }
                    };
                    socket.set_nonblocking(true)?;
                    return Ok((tokio::net::UnixStream::from_std(socket)?, address));
                }
                Err(_) => continue,
            }
        }
    }

    /// A connection already in the backlog, which the runtime may not have
    /// reported yet.
    pub(crate) fn accept_queued(&self) -> Option<tokio::net::UnixStream> {
        let _guard = fork_guard();
        let (socket, _) = self.socket.get_ref().accept().ok()?;
        socket.set_nonblocking(true).ok()?;
        tokio::net::UnixStream::from_std(socket).ok()
    }
}

pub(crate) trait CommandGuard {
    fn spawn_guarded(&mut self) -> io::Result<Child>;
}

pub(crate) trait AsyncCommandGuard {
    fn spawn_guarded(&mut self) -> io::Result<tokio::process::Child>;
}

impl AsyncCommandGuard for tokio::process::Command {
    fn spawn_guarded(&mut self) -> io::Result<tokio::process::Child> {
        let _guard = fork_guard();
        self.spawn()
    }
}

impl CommandGuard for Command {
    fn spawn_guarded(&mut self) -> io::Result<Child> {
        let _guard = fork_guard();
        self.spawn()
    }
}

/// Polls a child's pipes. With none left, the exit their EOF announces is
/// usually microseconds away, so the wait starts at 1 ms and doubles to
/// 100 ms: a child that closed its pipes but runs on is not spun on, and
/// cancellation is still checked every 100 ms. Blocking on the exit itself
/// would never see cancellation.
pub(crate) struct ExitWait(u16);

impl ExitWait {
    pub(crate) fn new() -> Self {
        Self(1)
    }

    pub(crate) fn poll(&mut self, fds: &mut [PollFd]) -> io::Result<()> {
        let timeout = if fds.is_empty() {
            let timeout = self.0;
            self.0 = (timeout * 2).min(100);
            timeout
        } else {
            100
        };
        match poll(fds, timeout) {
            Ok(_) | Err(nix::errno::Errno::EINTR) => Ok(()),
            Err(error) => Err(error.into()),
        }
    }
}

pub(crate) fn drain<R: Read>(
    pipe: &mut Option<R>,
    kept: &mut Vec<u8>,
    limit: Option<usize>,
) -> io::Result<()> {
    let Some(reader) = pipe.as_mut() else {
        return Ok(());
    };
    let mut bytes = [0u8; 8192];
    for _ in 0..8 {
        match reader.read(&mut bytes) {
            Ok(0) => {
                pipe.take();
                return Ok(());
            }
            Ok(read) => {
                let retain = limit.map_or(read, |limit| read.min(limit.saturating_sub(kept.len())));
                kept.extend_from_slice(&bytes[..retain]);
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(()),
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// Wait for `child` until `deadline` or cancellation; on either, kill and reap it.
pub(crate) fn wait_child(
    mut child: Child,
    deadline: Instant,
    cancel: Option<&AtomicBool>,
    operation: &str,
) -> io::Result<ExitStatus> {
    let result = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) => {}
            Err(error) => break Err(error),
        }
        if let Err(error) =
            super::pipe::wait_ready(None, PollFlags::empty(), Some(deadline), cancel, operation)
        {
            break Err(error);
        }
    };
    if result.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

/// Retain the leader until group cleanup, so its process-group id stays pinned.
pub(crate) struct GroupChild {
    child: Option<Child>,
}

impl GroupChild {
    pub(crate) fn spawn(command: &mut Command) -> io::Result<Self> {
        Ok(Self {
            child: Some(command.process_group(0).spawn_guarded()?),
        })
    }

    pub(crate) fn pipes(
        &mut self,
    ) -> (Option<ChildStdin>, Option<ChildStdout>, Option<ChildStderr>) {
        let Some(child) = self.child.as_mut() else {
            return (None, None, None);
        };
        (child.stdin.take(), child.stdout.take(), child.stderr.take())
    }

    /// Observe exit without reaping; descendants may still hold captured pipes.
    pub(crate) fn exited(&mut self) -> io::Result<bool> {
        let child = self
            .child
            .as_ref()
            .ok_or_else(|| io::Error::other("helper already reaped"))?;
        let mut info: nix::libc::siginfo_t = unsafe { std::mem::zeroed() };
        let result = unsafe {
            nix::libc::waitid(
                nix::libc::P_PID,
                child.id() as nix::libc::id_t,
                &mut info,
                nix::libc::WEXITED | nix::libc::WNOHANG | nix::libc::WNOWAIT,
            )
        };
        if result < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                return Ok(false);
            }
            if error.raw_os_error() == Some(nix::libc::ECHILD) {
                // Another reaper invalidated the group identity. Never signal it.
                self.child.take();
            }
            return Err(error);
        }
        Ok(unsafe { info.si_pid() } != 0)
    }

    /// Signal the group while the leader is still ours, then reap it once.
    pub(crate) fn finish(&mut self) -> io::Result<ExitStatus> {
        let mut child = self
            .child
            .take()
            .ok_or_else(|| io::Error::other("helper already reaped"))?;
        let _ = nix::sys::signal::killpg(
            nix::unistd::Pid::from_raw(child.id() as i32),
            nix::sys::signal::Signal::SIGKILL,
        );
        let _ = child.kill();
        child.wait()
    }
}

impl Drop for GroupChild {
    fn drop(&mut self) {
        if self.child.is_some() {
            let _ = self.finish();
        }
    }
}
