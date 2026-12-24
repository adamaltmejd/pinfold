//! What the host and `pinfold init` share: wire formats, constants and
//! guest paths. The PID 1 verbs are in `init/pid1.rs`, built for Linux
//! only; a macOS host embeds the Linux build (`build.rs`).

use std::io::{self, Write};
use std::os::fd::{AsRawFd, BorrowedFd};
use std::time::{Duration, Instant};

use nix::poll::{PollFd, PollFlags, PollTimeout, poll};

/// Image preparation's bounds on a converted root and an OCI export.
pub(crate) const ROOT_BYTES: u64 = 8 << 30;
pub(crate) const OCI_BYTES: u64 = 4 << 30;

#[cfg(target_os = "linux")]
#[path = "init/bootstrap.rs"]
pub(crate) mod bootstrap;
#[cfg(target_os = "linux")]
#[path = "init/builder.rs"]
mod builder;
#[path = "init/exec_wire.rs"]
pub(crate) mod exec_wire;
#[cfg(target_os = "linux")]
#[path = "init/export.rs"]
mod export;
#[cfg(target_os = "linux")]
#[path = "init/formatter.rs"]
mod formatter;
#[path = "formatting.rs"]
pub(crate) mod formatting;
#[cfg(target_os = "linux")]
#[path = "init/guest.rs"]
mod guest;
#[cfg(target_os = "linux")]
#[path = "init/pid1.rs"]
mod pid1;
#[cfg(target_os = "linux")]
#[path = "init/session.rs"]
mod session;
#[cfg(target_os = "linux")]
#[path = "init/session_io.rs"]
mod session_io;
#[cfg(target_os = "linux")]
#[path = "init/sys.rs"]
pub(crate) mod sys;
#[path = "init/wire.rs"]
pub(crate) mod wire;

/// A blocking socket's writes, each failing with `TimedOut` after `timeout`
/// without progress. `SO_SNDTIMEO` is not enough: Linux's timer wheel
/// rounds a five-minute timeout up by up to half a minute, and a partial
/// write returns only at the timeout, restarting it for the rest.
pub(crate) struct Deadline<'a>(pub BorrowedFd<'a>, pub Duration);

impl Write for Deadline<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let began = Instant::now();
        let mut ready = [PollFd::new(self.0, PollFlags::POLLOUT)];
        // Polling only after a refused send keeps Linux at a blocking
        // send's throughput. Darwin ignores MSG_DONTWAIT on a blocking
        // socket, so there every send waits for POLLOUT first.
        let mut wait = cfg!(target_os = "macos");
        loop {
            if wait {
                let remaining = self
                    .1
                    .checked_sub(began.elapsed())
                    .ok_or(io::ErrorKind::TimedOut)?;
                let timeout = PollTimeout::try_from(remaining.max(Duration::from_millis(1)))
                    .expect("five-minute timeout fits poll");
                match poll(&mut ready, timeout) {
                    Ok(0) => return Err(io::ErrorKind::TimedOut.into()),
                    Err(nix::errno::Errno::EINTR) => continue,
                    Ok(_) => {}
                    Err(error) => return Err(error.into()),
                }
            }
            wait = true;
            // Safety: the fd stays borrowed, and buf is readable for its length.
            let sent = unsafe {
                nix::libc::send(
                    self.0.as_raw_fd(),
                    buf.as_ptr().cast(),
                    buf.len(),
                    nix::libc::MSG_DONTWAIT | nix::libc::MSG_NOSIGNAL,
                )
            };
            if sent >= 0 {
                return Ok(sent as usize);
            }
            let error = io::Error::last_os_error();
            if !matches!(
                error.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
            ) {
                return Err(error);
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(target_os = "linux")]
pub use pid1::run;

/// The host port PID 1 dials for its boot request.
pub const BOOT_PORT: u32 = 1000;
/// The exec service's port. Unprivileged: the service holds no capability.
pub const EXEC_PORT: u32 = 1024;
/// PID 1's own port: a box's unmount at `down`, the memory stream,
/// the formatter's input.
pub const CONTROL_PORT: u32 = 1025;
/// The host port of a box's or a build's proxy.
pub const PROXY_PORT: u32 = 3128;
/// The most relays a guest holds open to [`PROXY_PORT`]; further clients
/// wait. Apple's VM process holds one descriptor per vsock connection and
/// crashes at its limit of 256, which execs and disks share.
pub const MAX_RELAYS: usize = 96;
pub const BOOT: u8 = b'B';
pub const CLEAN: u8 = b'C';
pub const READY: u8 = b'R';
pub const ENV_SET: u8 = b'v';
pub const STAT: u8 = b'S';
pub const UNMOUNT: u8 = b'U';
/// A macOS box's memory stream (Memory), on [`CONTROL_PORT`].
pub const HEARTBEAT: u8 = b'H';
/// The formatter's format request, after BOOT: the device to format, the
/// filesystem u8 (0 ext4; 1 XFS, then the root's uid and gid as u32s), the
/// mkfs options (count u32, strings), then input u8. The guest mounts the
/// new filesystem and removes ext4's `lost+found` or gives XFS's root its
/// owner. With input it answers READY, accepts one connection the owner
/// opens to [`CONTROL_PORT`], and writes the copy stream on it onto the
/// filesystem. It then syncs and unmounts it.
/// Answered CLEAN once the device is synced, or FAILED (text).
pub const FORMAT: u8 = b'M';
/// The formatter's resize request, after BOOT: the device of an XFS Disk to
/// mount and grow to the device's size (`xfs_growfs -d`). Answered CLEAN
/// once unmounted and synced, or FAILED (text).
pub const RESIZE: u8 = b'Z';

/// The guest path of the CA bundle a box with a routed host trusts: the
/// image's own, with the box CA appended.
pub const BUNDLE: &str = "/etc/ssl/certs/ca-certificates.crt";

/// One entry of a copy stream: a tag byte, the relative path as a u32
/// length and bytes, then the payload: a u32 mode for a directory, a u32
/// mode, a u64 length and the bytes for a file, a u32 length and the
/// target for a symlink. [`STREAM_CHUNKED_FILE`] is a file of unknown size:
/// after the mode, `(u32 len, bytes)` chunks ended by a zero-length chunk.
/// [`STREAM_END`] ends the stream. A stream from the guest (`init cp-send`)
/// carries no mode: its files are [`STREAM_FILE`] or [`STREAM_EXECUTABLE`].
pub const STREAM_DIR: u8 = b'd';
pub const STREAM_FILE: u8 = b'f';
pub const STREAM_EXECUTABLE: u8 = b'x';
pub const STREAM_CHUNKED_FILE: u8 = b'c';
pub const STREAM_SYMLINK: u8 = b'l';
pub const STREAM_END: u8 = 0;

/// The name of the one tree in a stream to `init cp-recv`, which gives it
/// the destination's.
pub(crate) const CP_ROOT: &str = "root";

/// Whether a plain rename refused to replace a target because either side is
/// a directory; macOS reports a read-only one as PermissionDenied. It changed
/// nothing, and an exchange can still replace it.
pub(crate) fn rename_needs_exchange(error: &std::io::Error) -> bool {
    use std::io::ErrorKind::{
        AlreadyExists, DirectoryNotEmpty, IsADirectory, NotADirectory, PermissionDenied,
    };
    matches!(
        error.kind(),
        AlreadyExists | DirectoryNotEmpty | IsADirectory | NotADirectory | PermissionDenied
    )
}

pub(crate) fn exchange_failed(error: std::io::Error) -> std::io::Error {
    std::io::Error::other(format!(
        "cannot swap the copy with the old destination, which is unchanged: {error}"
    ))
}

/// A guest stream's (`init cp-send`) abort tag.
pub(crate) const ABORT: u8 = b'!';
