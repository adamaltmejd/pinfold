//! Low-level Linux guest syscall helpers for `pinfold-init`.

use std::io;

/// Drop every capability outside the `keep` mask from the bounding set. Needs
/// `CAP_SETPCAP`, so it comes before [`set_capabilities`]. Only system calls.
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

/// Atomically exchange `old` and `new`, neither followed if a symlink.
pub(crate) fn rename_exchange(old: &std::path::Path, new: &std::path::Path) -> io::Result<()> {
    use nix::libc;
    use std::os::unix::ffi::OsStrExt;
    let old = std::ffi::CString::new(old.as_os_str().as_bytes())?;
    let new = std::ffi::CString::new(new.as_os_str().as_bytes())?;
    // Safety: terminated paths and integer arguments. musl has no wrapper.
    if unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD as libc::c_long,
            old.as_ptr(),
            libc::AT_FDCWD as libc::c_long,
            new.as_ptr(),
            libc::RENAME_EXCHANGE as libc::c_ulong,
        )
    } < 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
