//! What the host and `pinfold init` share: wire formats, constants and
//! guest paths. The PID 1 verbs are in `init/pid1.rs`, built for Linux
//! only; a macOS host embeds the Linux build (`build.rs`).

use std::io::{self, Write};
use std::os::fd::{AsRawFd, BorrowedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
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
/// PID 1's own port: a box's unmount at `down`, clock and memory stream,
/// the formatter's input.
pub const CONTROL_PORT: u32 = 1025;
/// The host port of a box's or a build's proxy.
pub const PROXY_PORT: u32 = 3128;
/// The most relays a guest holds open to [`PROXY_PORT`]; further clients
/// wait. Apple's VM process holds one descriptor per vsock connection and
/// crashes at its limit of 256, which execs and disks share
/// (docs/archive/2026-12-22-vsock-burst-crash.md).
pub const MAX_RELAYS: usize = 96;
pub const BOOT: u8 = b'B';
pub const CLEAN: u8 = b'C';
pub const READY: u8 = b'R';
pub const ENV_SET: u8 = b'v';
pub const STAT: u8 = b'S';
pub const UNMOUNT: u8 = b'U';
/// The host's wall clock, nanoseconds since the Unix epoch as a u64 (Time).
pub const TIME: u8 = b'T';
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

#[derive(Default)]
pub struct ExecMetadata {
    pub agent: Option<String>,
    pub project_directory: Option<PathBuf>,
    pub window: Option<(u16, u16)>,
    pub term: Option<Vec<u8>>,
    pub colorterm: Option<Vec<u8>>,
}

impl ExecMetadata {
    pub fn encode(&self) -> String {
        let optional = |value: Option<&[u8]>| value.map_or_else(|| "-".to_string(), hex);
        let window = self
            .window
            .map_or_else(|| "-".to_string(), |(rows, cols)| format!("{rows},{cols}"));
        let root = self
            .project_directory
            .as_ref()
            .map(|root| root.as_os_str().as_bytes());
        format!(
            "{window}:{}:{}:{}:{}",
            optional(self.agent.as_deref().map(str::as_bytes)),
            optional(self.term.as_deref()),
            optional(self.colorterm.as_deref()),
            optional(root),
        )
    }
}

/// `bytes` as lowercase hex.
pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub(crate) fn decode_hex(value: &[u8]) -> io::Result<Vec<u8>> {
    let decoded: Option<Vec<u8>> = value
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| {
            std::str::from_utf8(pair)
                .ok()
                .and_then(|pair| u8::from_str_radix(pair, 16).ok())
        })
        .collect();
    decoded
        .filter(|_| value.len().is_multiple_of(2))
        .ok_or_else(|| io::Error::other("invalid encoded environment"))
}

/// The guest path of the CA bundle a box with a routed host trusts: the
/// image's own, with the box CA appended.
pub const BUNDLE: &str = "/etc/ssl/certs/ca-certificates.crt";

/// One entry of a copy stream: a tag byte, the relative path as a u32
/// length and bytes, then the payload: a u32 mode for a directory, a u32
/// mode, a u64 length and the bytes for a file, a u32 length and the
/// target for a symlink. [`STREAM_END`] ends the stream. A disk export
/// (`init send`) carries no mode: its files are [`STREAM_FILE`] or
/// [`STREAM_EXECUTABLE`]. [`STREAM_CHUNKED_FILE`] streams a file in
/// `(u32 len, bytes)` chunks terminated by a zero-length chunk.
pub const STREAM_DIR: u8 = b'd';
pub const STREAM_FILE: u8 = b'f';
pub const STREAM_EXECUTABLE: u8 = b'x';
pub const STREAM_CHUNKED_FILE: u8 = b'c';
pub const STREAM_SYMLINK: u8 = b'l';
pub const STREAM_END: u8 = 0;

/// A disk export (`init send`) stream's abort tag.
pub(crate) const ABORT: u8 = b'!';
