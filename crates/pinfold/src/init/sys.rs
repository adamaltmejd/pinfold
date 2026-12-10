//! Low-level OS helpers shared between host and Linux guest init (`pinfold-init`).

use std::io::{self, Write};
use std::os::fd::{AsRawFd, BorrowedFd};
use std::time::{Duration, Instant};

use nix::poll::{PollFd, PollFlags, PollTimeout, poll};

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

/// Drop every capability outside the `keep` mask from the bounding set. Needs
/// `CAP_SETPCAP`, so it comes before [`set_capabilities`]. Only system
/// calls: the VMM jail's child runs it between `clone` and `execve`.
#[cfg(target_os = "linux")]
pub(crate) fn drop_bounding(keep: u64) -> io::Result<()> {
    use nix::libc;
    for capability in 0..64 {
        if keep & (1_u64 << capability) != 0 {
            continue;
        }
        // Safety: prctl with integer arguments, passed as the kernel's
        // unsigned longs.
        if unsafe {
            libc::prctl(
                libc::PR_CAPBSET_DROP,
                capability as libc::c_ulong,
                0 as libc::c_ulong,
                0 as libc::c_ulong,
                0 as libc::c_ulong,
            )
        } < 0
        {
            let error = io::Error::last_os_error();
            // EINVAL: past the kernel's last capability. Capability 0
            // always exists, so EINVAL there is a failure.
            if error.raw_os_error() == Some(libc::EINVAL) && capability > 0 {
                break;
            }
            return Err(error);
        }
    }
    Ok(())
}

/// Make the `keep` mask the only effective and permitted capabilities,
/// with the inheritable and ambient sets empty. Only system calls, like
/// [`drop_bounding`].
#[cfg(target_os = "linux")]
pub(crate) fn set_capabilities(keep: u64) -> io::Result<()> {
    use nix::libc;
    // Safety: prctl with integer arguments, as unsigned longs.
    if unsafe {
        libc::prctl(
            libc::PR_CAP_AMBIENT,
            libc::PR_CAP_AMBIENT_CLEAR_ALL as libc::c_ulong,
            0 as libc::c_ulong,
            0 as libc::c_ulong,
            0 as libc::c_ulong,
        )
    } < 0
    {
        return Err(io::Error::last_os_error());
    }
    #[repr(C)]
    struct Header {
        version: u32,
        pid: i32,
    }
    #[repr(C)]
    struct Data {
        effective: u32,
        permitted: u32,
        inheritable: u32,
    }
    let header = Header {
        version: 0x2008_0522, // _LINUX_CAPABILITY_VERSION_3
        pid: 0,
    };
    let data = [0, 32].map(|shift| Data {
        effective: (keep >> shift) as u32,
        permitted: (keep >> shift) as u32,
        inheritable: 0,
    });
    // Safety: capset reads the header and two data words.
    if unsafe { libc::syscall(libc::SYS_capset, &header, data.as_ptr()) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
pub(crate) fn pidfd_open(pid: i32) -> io::Result<std::os::fd::OwnedFd> {
    use nix::libc;
    use std::os::fd::FromRawFd;
    // Safety: pidfd_open returns a new descriptor or -1.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::c_long, 0 as libc::c_long) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // Safety: the descriptor is new and owned here alone.
    Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd as i32) })
}
