//! Shared PID 1 bootstrap for Linux VMs (boxes, builders, converters and
//! macOS formatters): leaving an initramfs, parsing `BOOT`, mounting the
//! root overlay and attachments, cgroups, capabilities, vsock helpers, and
//! the `init format` verb.

use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::net::UnixStream;
use std::path::{Component, Path, PathBuf};
use std::process;
use std::time::Instant;

use nix::libc;
use nix::mount::{MntFlags, MsFlags};
use nix::poll::{PollFd, PollFlags, PollTimeout};
use nix::sys::socket::{AddressFamily, Backlog, SockFlag, SockType, VsockAddr};
use nix::unistd::{ForkResult, Gid, Uid};

use super::exec_wire::read_frame;
use super::{BOOT, BOOT_PORT, CONTROL_PORT};

const HOST_CID: u32 = libc::VMADDR_CID_HOST;
/// The work cgroup's pids cap.
const PIDS_MAX: u32 = 2048;
pub(super) const WORK: &str = "/sys/fs/cgroup/work";

/// Where PID 1 builds the box's tree before `pivot_root`. The init disk
/// is the kernel's root and holds `/pinfold`, `/dev` and `/mnt`.
const STAGE: &str = "/mnt";
const NEW_ROOT: &str = "/mnt/root";

/// An image job's capability bound (Image preparation).
const IMAGE_JOB_CAPABILITIES: u64 = 0xa82425fb;

/// Start PID 1 of a VM for the init `verb`: leave an initramfs and connect
/// to the host's boot port. Whether init ran from an initramfs, and the
/// connection; any failure ends PID 1.
pub(super) fn start(verb: &str) -> (bool, UnixStream) {
    let started = (|| {
        if process::id() != 1 {
            return Err(io::Error::other("runs only as PID 1"));
        }
        let vz = leave_initramfs()
            .map_err(|error| io::Error::other(format!("leave the initramfs: {error}")))?;
        let host = vsock_connect(BOOT_PORT)
            .map_err(|error| io::Error::other(format!("connect to the host: {error}")))?;
        Ok((vz, host))
    })();
    started.unwrap_or_else(|error| {
        eprintln!("pinfold init {verb}: {error}");
        process::exit(1)
    })
}

/// On macOS init is PID 1 of an initramfs, which gets no devtmpfs from the
/// kernel and whose root `pivot_root` cannot move. Bind the root, move the
/// bind over `/` and chroot into it, so [`prepare`] can leave it as it
/// leaves an init disk. An init disk's root is ext4, and this does nothing.
/// Returns whether init ran from an initramfs, as it does only under VZ.
fn leave_initramfs() -> io::Result<bool> {
    // ramfs's magic, and tmpfs's, which an initramfs is with CONFIG_TMPFS.
    const ROOTFS: [i64; 2] = [0x8584_58f6, 0x0102_1994];
    let kind = nix::sys::statfs::statfs("/")?.filesystem_type().0;
    if !ROOTFS.contains(&(kind as i64)) {
        return Ok(false);
    }
    nix::mount::mount(
        Some("/"),
        STAGE,
        None::<&str>,
        MsFlags::MS_BIND,
        None::<&str>,
    )?;
    nix::unistd::chdir(STAGE)?;
    nix::mount::mount(Some("."), "/", None::<&str>, MsFlags::MS_MOVE, None::<&str>)?;
    nix::unistd::chroot(".")?;
    nix::unistd::chdir("/")?;
    mount(
        "devtmpfs",
        Path::new("/dev"),
        "devtmpfs",
        MsFlags::MS_NOSUID | MsFlags::MS_NOEXEC,
        None,
    )?;
    Ok(true)
}

/// The box's tree, as the BOOT frame gives it.
pub(super) struct Request {
    pub(super) uid: u32,
    pub(super) gid: u32,
    /// Whether the box has a proxy for `127.0.0.1:3128` to reach.
    pub(super) relay: bool,
    pub(super) root: String,
    /// The scratch disk for `/tmp`; `None` for a tmpfs.
    pub(super) tmp: Option<String>,
    /// In mount order: a parent before anything nested in it.
    pub(super) attachments: Vec<Attachment>,
    /// Each fill's guest path and whether it writes only what is missing.
    pub(super) fills: Vec<(PathBuf, bool)>,
    /// Paths created as the box user before their read-only mount attaches.
    pub(super) directories: Vec<(PathBuf, PathBuf)>,
    /// The box CA, PEM, to append to the image's bundle; empty for none.
    pub(super) trust: Vec<u8>,
}

pub(super) struct Attachment {
    /// A block device's path, or a virtio-fs tag.
    pub(super) device: String,
    pub(super) virtiofs: bool,
    pub(super) guest: PathBuf,
    pub(super) writable: bool,
    pub(super) fresh: bool,
    pub(super) deferred: bool,
}

fn parse_request(payload: &[u8]) -> io::Result<Request> {
    let mut fields = Fields(payload);
    let uid = fields.u32()?;
    let gid = fields.u32()?;
    let relay = fields.u8()? != 0;
    let root = device(fields.bytes()?)?;
    let tmp = match fields.bytes()? {
        [] => None,
        name => Some(device(name)?),
    };
    let mut attachments = Vec::new();
    for _ in 0..fields.u32()? {
        let source = fields.bytes()?.to_vec();
        let guest = guest_path(&mut fields)?;
        let (writable, fresh, deferred) = (fields.u8()? != 0, fields.u8()? != 0, fields.u8()? != 0);
        let virtiofs = fields.u8()? != 0;
        attachments.push(Attachment {
            device: if virtiofs {
                tag(&source)?
            } else {
                device(&source)?
            },
            virtiofs,
            guest,
            writable,
            fresh,
            deferred,
        });
    }
    let mut fills = Vec::new();
    for _ in 0..fields.u32()? {
        fills.push((guest_path(&mut fields)?, fields.u8()? != 0));
    }
    // The host checked this layout before it built the request.
    let mut directories = Vec::new();
    for _ in 0..fields.u32()? {
        let disk = guest_path(&mut fields)?;
        let relative = PathBuf::from(OsString::from_vec(fields.bytes()?.to_vec()));
        directories.push((disk, relative));
    }
    let trust = fields.bytes()?.to_vec();
    fields.end()?;
    attachments.sort_by_key(|attachment| attachment.guest.components().count());
    Ok(Request {
        uid,
        gid,
        relay,
        root,
        tmp,
        attachments,
        fills,
        directories,
        trust,
    })
}

pub(super) fn device(name: &[u8]) -> io::Result<String> {
    let name = String::from_utf8(name.to_vec())
        .ok()
        .filter(|name| !name.is_empty() && name.bytes().all(|byte| byte.is_ascii_lowercase()))
        .ok_or_else(|| io::Error::other("a device name is not a block device's"))?;
    Ok(format!("/dev/{name}"))
}

fn tag(name: &[u8]) -> io::Result<String> {
    String::from_utf8(name.to_vec())
        .ok()
        .filter(|name| !name.is_empty() && name.bytes().all(|byte| byte.is_ascii_alphanumeric()))
        .ok_or_else(|| io::Error::other("a virtio-fs tag is not alphanumeric"))
}

/// A plain absolute path below `/`, as [`mount_at`] walks it. The host's
/// plan already refuses the kernel's and hidden paths.
fn guest_path(fields: &mut Fields) -> io::Result<PathBuf> {
    let path = PathBuf::from(OsString::from_vec(fields.bytes()?.to_vec()));
    let mut components = path.components();
    if components.next() != Some(Component::RootDir)
        || path.components().count() < 2
        || !components.all(|component| matches!(component, Component::Normal(_)))
    {
        return Err(io::Error::other(format!(
            "guest path {} must be plain, absolute and below /",
            path.display()
        )));
    }
    Ok(path)
}

/// Read BOOT, mount the box's tree, enter it and make the work cgroup.
/// Runs as root with every capability. Also returns a descriptor on each
/// writable attachment's root for the trim at stop: PID 1 keeps no DAC
/// override, so it could not open a root the box user makes private.
pub(super) fn prepare(
    host: &mut UnixStream,
    builder: bool,
) -> io::Result<(Request, OwnedFd, Vec<OwnedFd>)> {
    let (kind, payload) = read_frame(host)?;
    if kind != BOOT {
        return Err(io::Error::other(format!("expected BOOT, got frame {kind}")));
    }
    let request = parse_request(&payload)?;

    let nodev = MsFlags::MS_NOSUID | MsFlags::MS_NODEV;
    let stage = Path::new(STAGE);
    mount("tmpfs", stage, "tmpfs", nodev, Some("mode=0700"))?;
    for dir in ["lower", "upper/data", "upper/work", "root"] {
        fs::create_dir_all(stage.join(dir))?;
    }
    mount(
        &request.root,
        &stage.join("lower"),
        "ext4",
        nodev | MsFlags::MS_RDONLY,
        None,
    )?;
    // The image's root is read-only; an overlay on tmpfs makes the mount
    // points, the empty resolv.conf and hosts, then becomes read-only itself.
    let root = Path::new(NEW_ROOT);
    mount(
        "overlay",
        root,
        "overlay",
        nodev,
        Some("lowerdir=/mnt/lower,upperdir=/mnt/upper/data,workdir=/mnt/upper/work"),
    )?;
    let etc = root.join("etc");
    fs::create_dir_all(&etc)?;
    // Container runtimes supply /etc/hosts, so images ship without one.
    // Each file is made new, so an image's symlink or mode never carries over.
    for (name, contents) in [
        ("resolv.conf", ""),
        ("hosts", "127.0.0.1\tlocalhost\n::1\tlocalhost\n"),
    ] {
        match fs::remove_file(etc.join(name)) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => fs::write(etc.join(name), contents)?,
        }
    }
    if !request.trust.is_empty() {
        write_bundle(root, &request.trust)
            .map_err(|error| io::Error::other(format!("write {}: {error}", super::BUNDLE)))?;
    }

    let noexec = nodev | MsFlags::MS_NOEXEC;
    mount_at(root, "/proc", "proc", "proc", noexec, None)?;
    mount_at(
        root,
        "/sys",
        "sysfs",
        "sysfs",
        noexec | MsFlags::MS_RDONLY,
        None,
    )?;
    mount_at(root, "/sys/fs/cgroup", "cgroup2", "cgroup2", noexec, None)?;
    mount_at(
        root,
        "/dev",
        "devtmpfs",
        "devtmpfs",
        MsFlags::MS_NOSUID | MsFlags::MS_NOEXEC,
        None,
    )?;
    mount_at(
        root,
        "/dev/pts",
        "devpts",
        "devpts",
        // Not nodev: the ptys are its device nodes.
        MsFlags::MS_NOSUID | MsFlags::MS_NOEXEC,
        Some("newinstance,ptmxmode=0666,mode=0620"),
    )?;
    mount_at(root, "/dev/shm", "tmpfs", "tmpfs", nodev, Some("mode=1777"))?;
    match &request.tmp {
        None => mount_at(root, "/tmp", "tmpfs", "tmpfs", nodev, Some("mode=1777")).map(drop)?,
        Some(device) => {
            // As for the disks below: the host image grows only with what
            // the box writes.
            let tmp = mount_at(
                root,
                "/tmp",
                device,
                "ext4",
                MsFlags::MS_NODEV,
                Some("noinit_itable"),
            )?;
            // The macOS formatter's template has none; Linux's mkfs leaves one.
            match fs::remove_dir(tmp.join("lost+found")) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
                _ => {}
            }
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&tmp, fs::Permissions::from_mode(0o1777))?;
        }
    }
    let mut trims = Vec::new();
    for deferred in [false, true] {
        for attachment in request
            .attachments
            .iter()
            .filter(|attachment| attachment.deferred == deferred)
        {
            if builder && attachment.guest == Path::new("/selected") {
                // The host populates this fixed read-only device after discovery.
                // Do not probe it before that host-authorized transition.
                fs::create_dir(root.join("selected"))?;
                continue;
            }
            let flags = if attachment.writable {
                nodev
            } else {
                nodev | MsFlags::MS_RDONLY
            };
            for (disk, relative) in &request.directories {
                if disk.join(relative) == attachment.guest {
                    let directory = disk_root(root, disk)?;
                    as_box_user(request.uid, request.gid, || {
                        super::pid1::make_directories(directory, relative).map(drop)
                    })
                    .map_err(|error| {
                        let path = disk.join(relative);
                        io::Error::other(format!("prepare {}: {error}", path.display()))
                    })?;
                }
            }
            if attachment.virtiofs {
                // A share is not a disk: PID 1 neither trims nor opens it.
                mount_at(
                    root,
                    attachment.guest.as_os_str(),
                    &attachment.device,
                    "virtiofs",
                    flags,
                    None,
                )?;
                continue;
            }
            // pinfold's disks leave their inode tables uninitialized, and a
            // disk's host image grows only with what the box writes.
            let target = mount_at(
                root,
                attachment.guest.as_os_str(),
                &attachment.device,
                "ext4",
                flags,
                Some("noinit_itable"),
            )?;
            if attachment.writable {
                trims.push(super::pid1::open_directory(&target)?);
                // A fresh disk's root is the box user's. A nonempty
                // recovery directory is never removed.
                if attachment.fresh {
                    let _ = fs::remove_dir(target.join("lost+found"));
                    let (uid, gid) = (Uid::from_raw(request.uid), Gid::from_raw(request.gid));
                    nix::unistd::chown(&target, Some(uid), Some(gid))?;
                }
            }
            for (guest, missing) in &request.fills {
                if !missing && *guest == attachment.guest {
                    let directory = disk_root(root, guest)?;
                    as_box_user(request.uid, request.gid, || {
                        nix::unistd::fchdir(&directory)?;
                        // Unbuffered reads leave the next fill or seed stream for its owner.
                        super::pid1::receive_into(Path::new("."), host, false)
                    })
                    .map_err(|error| {
                        io::Error::other(format!("populate {}: {error}", guest.display()))
                    })?;
                }
            }
        }
    }
    nix::mount::mount(
        None::<&str>,
        root,
        None::<&str>,
        MsFlags::MS_REMOUNT | MsFlags::MS_BIND | MsFlags::MS_RDONLY | nodev,
        None::<&str>,
    )
    .map_err(|error| io::Error::other(format!("make the root read-only: {error}")))?;

    loopback_up()?;
    // Detach the init disk and the staging tree: the box sees only its own.
    nix::unistd::chdir(root)?;
    nix::unistd::pivot_root(".", ".")?;
    nix::mount::umount2(".", MntFlags::MNT_DETACH)?;
    nix::unistd::chdir("/")?;

    fs::write("/proc/sys/user/max_user_namespaces", "0")?;
    let namespaces = fs::read_to_string("/proc/sys/user/max_user_namespaces")?;
    if namespaces.trim() != "0" {
        return Err(io::Error::other(format!(
            "user.max_user_namespaces is {}, not 0",
            namespaces.trim()
        )));
    }
    fs::write("/sys/fs/cgroup/cgroup.subtree_control", "+pids +memory")?;
    fs::create_dir(WORK)?;
    fs::write(format!("{WORK}/pids.max"), PIDS_MAX.to_string())?;
    // Bound while PID 1 still holds every capability; the host dials it.
    let control = vsock_listen(CONTROL_PORT)?;
    Ok((request, control, trims))
}

pub(super) fn mount(
    source: &str,
    target: &Path,
    fstype: &str,
    flags: MsFlags,
    data: Option<&str>,
) -> io::Result<()> {
    nix::mount::mount(Some(source), target, Some(fstype), flags, data).map_err(|error| {
        io::Error::other(format!("mount {source} on {}: {error}", target.display()))
    })
}

/// Mount `source` at `guest` inside `root`, making the mount point. Each
/// component is made and opened without following a symlink, which a box
/// may have left on a disk, so PID 1 creates nothing through one and
/// refuses the mount. Mounting by path afterwards is safe: box work has
/// not started, so nothing can swap a component in between.
fn mount_at(
    root: &Path,
    guest: impl AsRef<OsStr>,
    source: &str,
    fstype: &str,
    flags: MsFlags,
    data: Option<&str>,
) -> io::Result<PathBuf> {
    let guest = Path::new(guest.as_ref());
    let relative = guest.strip_prefix("/").unwrap_or(guest);
    let target = root.join(relative);
    // Every walk error is an errno; name it as nix does.
    let walk = |error: io::Error| match error.raw_os_error().map(nix::errno::Errno::from_raw) {
        Some(nix::errno::Errno::ELOOP) => {
            io::Error::other(format!("{} passes through a symlink", guest.display()))
        }
        Some(errno) => io::Error::other(format!("make {}: {errno}", guest.display())),
        None => io::Error::other(format!("make {}: {error}", guest.display())),
    };
    super::pid1::open_directory(root)
        .and_then(|root| super::pid1::make_directories(root, relative))
        .map_err(walk)?;
    mount(source, &target, fstype, flags, data)?;
    Ok(target)
}

/// Replace the image's CA bundle in the overlay with itself and `ca`
/// appended, walking the path without following a link.
fn write_bundle(root: &Path, ca: &[u8]) -> io::Result<()> {
    use nix::fcntl::OFlag;
    let root = super::pid1::open_directory(root)?;
    let mut bundle = super::pid1::image_bundle(&root)?;
    if !bundle.is_empty() && !bundle.ends_with(b"\n") {
        bundle.push(b'\n');
    }
    bundle.extend_from_slice(ca);
    let path = Path::new(super::BUNDLE)
        .strip_prefix("/")
        .expect("absolute");
    let certs = super::pid1::make_directories(root, path.parent().expect("a directory"))?;
    let name = path.file_name().expect("a file name");
    match nix::unistd::unlinkat(&certs, name, nix::unistd::UnlinkatFlags::NoRemoveDir) {
        Ok(()) | Err(nix::errno::Errno::ENOENT) => {}
        Err(error) => return Err(error.into()),
    }
    let file = nix::fcntl::openat(
        &certs,
        name,
        OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
        nix::sys::stat::Mode::from_bits_truncate(0o644),
    )?;
    File::from(file).write_all(&bundle)
}

/// An open disk descriptor avoids the private staging tree's root-only
/// ancestors.
fn disk_root(root: &Path, disk: &Path) -> io::Result<OwnedFd> {
    super::pid1::open_directory(&root.join(disk.strip_prefix("/").unwrap()))
}

/// The child has no box work or threads and cannot regain root.
fn as_box_user(uid: u32, gid: u32, operation: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
    let (mut errors, mut report) = io::pipe()?;
    // Safety: prepare runs before PID 1 starts threads or ordinary box work.
    let child = match unsafe { nix::unistd::fork() }? {
        ForkResult::Child => {
            drop(errors);
            let result = (|| -> io::Result<()> {
                drop_to_user(uid, gid)?;
                operation()
            })();
            if let Err(error) = result {
                let _ = write!(report, "{error}");
                process::exit(1);
            }
            process::exit(0);
        }
        ForkResult::Parent { child } => child,
    };
    drop(report);
    let mut detail = String::new();
    let read = errors.read_to_string(&mut detail);
    let status = nix::sys::wait::waitpid(child, None)?;
    read?;
    if status != nix::sys::wait::WaitStatus::Exited(child, 0) {
        return Err(io::Error::other(format!(
            "prepare as the box user: {status:?}: {detail}"
        )));
    }
    Ok(())
}

/// From root, become the box user with every capability set empty and `no_new_privs`.
pub(super) fn drop_to_user(uid: u32, gid: u32) -> io::Result<()> {
    drop_bounding(0)?;
    nix::unistd::setgroups(&[])?;
    let (uid, gid) = (Uid::from_raw(uid), Gid::from_raw(gid));
    nix::unistd::setresgid(gid, gid, gid)?;
    // Leaving root also clears dumpable, so the service's /proc entries stay
    // root's and box work cannot take its descriptors with pidfd_getfd.
    // Nothing may set it again (#158).
    nix::unistd::setresuid(uid, uid, uid)?;
    set_capabilities(0)?;
    Ok(nix::sys::prctl::set_no_new_privs()?)
}

fn loopback_up() -> io::Result<()> {
    let socket = nix::sys::socket::socket(
        AddressFamily::Inet,
        SockType::Datagram,
        SockFlag::SOCK_CLOEXEC,
        None,
    )?;
    // Safety: ifreq is plain data; the ioctls read and write only it.
    unsafe {
        let mut request: libc::ifreq = std::mem::zeroed();
        request.ifr_name[0] = b'l' as libc::c_char;
        request.ifr_name[1] = b'o' as libc::c_char;
        if libc::ioctl(socket.as_raw_fd(), libc::SIOCGIFFLAGS as _, &mut request) < 0 {
            return Err(io::Error::last_os_error());
        }
        request.ifr_ifru.ifru_flags |= libc::IFF_UP as libc::c_short;
        if libc::ioctl(socket.as_raw_fd(), libc::SIOCSIFFLAGS as _, &request) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Limit this process to an image job's capabilities, with `no_new_privs`.
/// The role keeps mount privileges; agent work uses the empty bound.
pub(super) fn image_job_capabilities() -> io::Result<()> {
    drop_bounding(IMAGE_JOB_CAPABILITIES)?;
    nix::sys::prctl::set_no_new_privs()?;
    set_capabilities(IMAGE_JOB_CAPABILITIES)
}

/// Drop every capability outside the `keep` mask from the bounding set. Needs
/// `CAP_SETPCAP`, so it comes before [`set_capabilities`]. Only system
/// calls: the VMM jail's child runs it between `clone` and `execve`.
pub(crate) fn drop_bounding(keep: u64) -> io::Result<()> {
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

/// Kill the work cgroup and wait until it is empty, failing after
/// `deadline` if there is one.
pub(super) fn stop_work(deadline: Option<Instant>) -> io::Result<()> {
    fs::write(format!("{WORK}/cgroup.kill"), "1")?;
    let mut events = File::open(format!("{WORK}/cgroup.events"))?;
    loop {
        // cgroup v2 signals a change with POLLPRI|POLLERR on the descriptor
        // last read, which stays ready until it is read again from 0.
        events.seek(SeekFrom::Start(0))?;
        let mut state = String::new();
        events.read_to_string(&mut state)?;
        if state.lines().any(|line| line == "populated 0") {
            return Ok(());
        }
        let timeout = match deadline {
            None => PollTimeout::NONE,
            Some(deadline) => {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err(io::Error::other("box work did not end"));
                }
                PollTimeout::try_from(left).unwrap_or(PollTimeout::MAX)
            }
        };
        let mut fds = [PollFd::new(
            events.as_fd(),
            PollFlags::POLLPRI | PollFlags::POLLERR,
        )];
        match nix::poll::poll(&mut fds, timeout) {
            Ok(_) | Err(nix::errno::Errno::EINTR) => {}
            Err(error) => return Err(error.into()),
        }
    }
}

fn vsock_socket() -> io::Result<OwnedFd> {
    Ok(nix::sys::socket::socket(
        AddressFamily::Vsock,
        SockType::Stream,
        SockFlag::SOCK_CLOEXEC,
        None,
    )?)
}

/// A vsock stream to the host. It travels as a `UnixStream`, whose read,
/// write, shutdown and clone are the socket calls any stream socket takes;
/// its address methods would be wrong and are never called.
pub(super) fn vsock_connect(port: u32) -> io::Result<UnixStream> {
    let socket = vsock_socket()?;
    nix::sys::socket::connect(socket.as_raw_fd(), &VsockAddr::new(HOST_CID, port))?;
    Ok(UnixStream::from(socket))
}

pub(super) fn vsock_listen(port: u32) -> io::Result<OwnedFd> {
    let socket = vsock_socket()?;
    nix::sys::socket::bind(
        socket.as_raw_fd(),
        &VsockAddr::new(libc::VMADDR_CID_ANY, port),
    )?;
    // -1 takes the kernel's somaxconn, 4096 in the guest: a burst of
    // concurrent execs queues instead of being reset (#484).
    nix::sys::socket::listen(&socket, Backlog::new(-1)?)?;
    Ok(socket)
}

/// Accept the next connection from the host. Any other peer is closed at
/// once. The guest kernel has no vsock loopback, so none can reach a guest
/// listener today; the check keeps that true if one ever does. A failed
/// accept backs off. Either way there is no connection.
pub(super) fn accept_host(listener: &OwnedFd) -> Option<UnixStream> {
    let Ok(connection) = nix::sys::socket::accept4(listener, SockFlag::SOCK_CLOEXEC) else {
        super::pid1::back_off();
        return None;
    };
    match nix::sys::socket::getpeername::<VsockAddr>(connection.as_raw_fd()) {
        Ok(peer) if peer.cid() == HOST_CID => Some(UnixStream::from(connection)),
        _ => None,
    }
}

/// A frame payload's fields, read in order.
pub(super) struct Fields<'a>(pub(super) &'a [u8]);

impl<'a> Fields<'a> {
    pub(super) fn take(&mut self, count: usize) -> io::Result<&'a [u8]> {
        if self.0.len() < count {
            return Err(io::Error::other("a frame ended early"));
        }
        let (head, rest) = self.0.split_at(count);
        self.0 = rest;
        Ok(head)
    }

    pub(super) fn u8(&mut self) -> io::Result<u8> {
        Ok(self.take(1)?[0])
    }

    pub(super) fn u32(&mut self) -> io::Result<u32> {
        Ok(u32::from_be_bytes(self.take(4)?.try_into().unwrap()))
    }

    pub(super) fn bytes(&mut self) -> io::Result<&'a [u8]> {
        let length = self.u32()? as usize;
        self.take(length)
    }

    pub(super) fn os(&mut self) -> io::Result<OsString> {
        Ok(OsStr::from_bytes(self.bytes()?).to_os_string())
    }

    pub(super) fn end(self) -> io::Result<()> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(io::Error::other("a frame has trailing bytes"))
        }
    }
}
