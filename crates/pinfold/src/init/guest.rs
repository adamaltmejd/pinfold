//! `pinfold init boot`: PID 1 of a box VM.
//!
//! PID 1 connects to the host's boot port, reads the box's tree from the
//! BOOT frame, mounts it, sets `user.max_user_namespaces` to 0 and forks
//! the exec service as the box user with every capability set empty, in
//! the root-owned work cgroup. Preparation populates fresh disks as that
//! user before attaching generated configuration. PID 1 then keeps only
//! `CAP_SYS_ADMIN` and `CAP_SYS_TIME`, reaps, sets the clock and answers
//! the unmount at `down`. The exec service
//! copies missing profile seeds from the boot connection and relays
//! `127.0.0.1:3128` to the host's port 3128 when the
//! box has a proxy, reports ready, and serves exec and stat. PID 1 reads no byte past BOOT.
//!
//! Every connection carries frames: a kind byte, a u32 big-endian payload
//! length, the payload. A payload's strings are a u32 length and bytes.
//! The host never half-closes a stream; stdin's end is the STDIN_END frame.
//!
//! - Boot (guest dials host port [`BOOT_PORT`]): host sends BOOT (see
//!   `init/wire.rs` for the frame layout), then each fill's copy stream.
//!   The guest answers READY or FAILED (text).
//! - Exec (host dials guest [`EXEC_PORT`]): one request per connection.
//!   ENV (count u32, name and value each) sets the box's environment once,
//!   answered ENV_SET; an EXEC that arrives first waits for it. EXEC is
//!   argv (count u32, strings), tty u8, then the
//!   fixed execution metadata string, followed by STDIN,
//!   STDIN_END, RESIZE (rows u16, cols u16) and OUTPUT_END (stream kind) frames.
//!   CREDIT (stream kind, consumed u32) replenishes each 64 KiB stream window.
//!   The guest sends STDOUT, STDERR and EXIT (i32); output may follow EXIT for
//!   up to one second. STAT is answered STAT with the
//!   work cgroup's memory current and peak, the user cgroup's pids current,
//!   max and rejected fork count, and the work cgroup's OOM kills, each a
//!   present u8 and a u64.
//! - Control (host dials guest [`CONTROL_PORT`], PID 1): UNMOUNT kills the
//!   work cgroup, syncs and trims each writable attachment and unmounts
//!   every attachment, answered CLEAN or FAILED (text). HEARTBEAT, a macOS
//!   box's memory stream, is answered HEARTBEAT; PID 1 then sends HEARTBEAT
//!   each second with [`memory_sample`]'s numbers, and sets the clock from
//!   the owner's HEARTBEATs (u64 nanoseconds since the epoch) until the
//!   connection ends.

use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, BufReader, Read};
use std::net::TcpListener;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::process::{self, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use nix::libc;
use nix::mount::MntFlags;
use nix::poll::{PollFd, PollFlags, PollTimeout};
use nix::sys::signal::{SigHandler, Signal};
use nix::unistd::ForkResult;

use super::bootstrap::{
    PIDS_MAX, WORK, accept_host, drop_to_user, prepare, start, stop_work, vsock_listen,
};
use super::exec_wire::{
    ENV, EXEC, FAILED, FrameReader, FrameWriter, STDERR, read_frame, write_frame,
};
use super::sys::{drop_bounding, pidfd_open, set_capabilities};
use super::wire::{BootRequest, Fields};
use super::{CLEAN, ENV_SET, EXEC_PORT, HEARTBEAT, READY, STAT, UNMOUNT};

const CAP_SYS_ADMIN: u32 = 21;
const CAP_SYS_TIME: u32 = 25;

/// Dedicated cgroup headroom for the exec service and proxy relay so a
/// workload hitting `PIDS_MAX` in [`USER_CGROUP`] cannot starve them.
const SERVICE_PIDS_MAX: u32 = 512;
const SERVICE_CGROUP: &str = "/sys/fs/cgroup/work/service";
const USER_CGROUP: &str = "/sys/fs/cgroup/work/user";

/// Run as PID 1 of a box VM. Any failure before ready ends PID 1,
/// which ends the VM.
pub fn boot() -> ! {
    let mut host = start("boot");
    if let Err(error) = nix::sys::prctl::set_no_new_privs() {
        fail(&mut host, &io::Error::from(error))
    }
    let (request, control, trims) = match prepare(&mut host, false) {
        Ok(prepared) => prepared,
        Err(error) => fail(&mut host, &error),
    };
    if let Err(error) = setup_cgroups(request.uid, request.gid) {
        fail(&mut host, &error)
    }
    if let Err(error) = enable_zram() {
        fail(&mut host, &error)
    }
    // The service reports ready only once this pipe closes, after PID 1
    // has dropped to its two capabilities.
    let (dropped, dropping) = io::pipe().unwrap_or_else(|error| fail(&mut host, &error));
    // Safety: PID 1 has started no thread, so the child is a whole copy.
    let service = match unsafe { nix::unistd::fork() } {
        Ok(ForkResult::Child) => {
            drop((control, dropping, trims));
            exec_service(&request, host, dropped)
        }
        Ok(ForkResult::Parent { child }) => child,
        Err(error) => fail(&mut host, &io::Error::from(error)),
    };
    drop((host, dropped));
    let kept = 1_u64 << CAP_SYS_ADMIN | 1_u64 << CAP_SYS_TIME;
    if let Err(error) = drop_bounding(kept).and_then(|()| set_capabilities(kept)) {
        die(&format!(
            "keep only CAP_SYS_ADMIN and CAP_SYS_TIME: {error}"
        ))
    }
    drop(dropping);
    // With SIGCHLD ignored the kernel reaps every exited child, orphans
    // reparented to PID 1 included; the service's exit shows on its pidfd.
    // Safety: SIG_IGN runs no code.
    unsafe { nix::sys::signal::signal(Signal::SIGCHLD, SigHandler::SigIgn) }
        .unwrap_or_else(|error| die(&format!("ignore SIGCHLD: {error}")));
    let service = pidfd_open(service.as_raw())
        .unwrap_or_else(|error| die(&format!("watch the exec service: {error}")));
    serve_control(&request, &control, &service, trims)
}

fn die(detail: &str) -> ! {
    eprintln!("pinfold init boot: {detail}");
    process::exit(1)
}

fn fail(host: &mut UnixStream, error: &io::Error) -> ! {
    // A failed start leaves its disks consistent, like the syncfs at STREAM_END.
    nix::unistd::sync();
    let _ = write_frame(host, FAILED, error.to_string().as_bytes());
    die(&error.to_string())
}

/// How often PID 1 samples a macOS box's memory for its owner (Memory).
const SAMPLE_INTERVAL: Duration = Duration::from_secs(1);

/// How far the guest's wall clock may stray from the host's before a
/// heartbeat steps it (Time).
const CLOCK_SLACK: Duration = Duration::from_secs(1);

/// PID 1 after boot: answer UNMOUNT, hold the memory stream, and
/// unmount and end the VM if the exec service ends before an unmount.
fn serve_control(
    request: &BootRequest,
    control: &OwnedFd,
    service: &OwnedFd,
    mut trims: Vec<OwnedFd>,
) -> ! {
    let mut unmounted = None;
    // The service ended and no stop has asked for the unmount's result.
    let mut ending = false;
    let mut heartbeat: Option<(UnixStream, FrameReader, FrameWriter)> = None;
    let mut ahead = None;
    let mut sampled = Instant::now();
    loop {
        // A sample waits while the last is unsent: PID 1 never blocks on
        // the owner.
        if let Some((stream, _, writer)) = heartbeat.as_mut()
            && sampled.elapsed() >= SAMPLE_INTERVAL
        {
            sampled = Instant::now();
            if !writer.pending()
                && let Some(sample) = memory_sample()
            {
                let _ = writer.start(HEARTBEAT, &sample);
            }
            if writer.flush(stream).is_err() {
                heartbeat = None;
            }
        }
        let timeout = match heartbeat {
            _ if ending => PollTimeout::ZERO,
            Some(_) => PollTimeout::try_from(
                (sampled + SAMPLE_INTERVAL).saturating_duration_since(Instant::now()),
            )
            .unwrap_or(PollTimeout::NONE),
            None => PollTimeout::NONE,
        };
        let (accept, beat, service_ended) = {
            let mut fds = vec![PollFd::new(control.as_fd(), PollFlags::POLLIN)];
            if let Some((stream, ..)) = &heartbeat {
                fds.push(PollFd::new(stream.as_fd(), PollFlags::POLLIN));
            }
            if unmounted.is_none() {
                fds.push(PollFd::new(service.as_fd(), PollFlags::POLLIN));
            }
            match nix::poll::poll(&mut fds, timeout) {
                Ok(_) => {}
                Err(nix::errno::Errno::EINTR) => continue,
                Err(error) => die(&format!("poll: {error}")),
            }
            let ready = |index: usize| {
                fds.get(index)
                    .and_then(PollFd::revents)
                    .is_some_and(|events| !events.is_empty())
            };
            let beat = heartbeat.is_some() && ready(1);
            let service_ended = unmounted.is_none() && ready(1 + usize::from(heartbeat.is_some()));
            (ready(0), beat, service_ended)
        };
        if service_ended {
            // Box work can kill the service; its writes must still reach the
            // disks. A stop sent meanwhile gets the result.
            let result = unmount(request, std::mem::take(&mut trims), false);
            unmounted = Some(result.map_err(|error| error.to_string()));
            ending = true;
            continue;
        }
        if beat && let Some((stream, reader, _)) = heartbeat.as_mut() {
            // Only the newest waiting stamp counts.
            let mut newest = None;
            let standing = loop {
                match reader.read(stream) {
                    Ok(Some((_, stamp))) => newest = Some(stamp),
                    Ok(None) => break true,
                    Err(_) => break false,
                }
            };
            if let Some(stamp) = newest {
                let _ = set_clock(&stamp, &mut ahead);
            }
            if !standing {
                heartbeat = None;
            }
        }
        if !accept {
            if ending {
                die("the exec service ended")
            }
            continue;
        }
        let Some(mut connection) = accept_host(control) else {
            continue;
        };
        let reply = match read_frame(&mut connection) {
            Ok((HEARTBEAT, _)) => {
                if write_frame(&mut connection, HEARTBEAT, &[]).is_ok()
                    && connection.set_nonblocking(true).is_ok()
                {
                    heartbeat = Some((connection, FrameReader::default(), FrameWriter::default()));
                }
                continue;
            }
            Ok((UNMOUNT, _)) => {
                // The owner stops the VM once answered.
                ending = false;
                unmounted
                    .get_or_insert_with(|| {
                        unmount(request, std::mem::take(&mut trims), true)
                            .map_err(|error| error.to_string())
                    })
                    .clone()
            }
            Ok((kind, _)) => Err(format!("unknown control frame {kind}")),
            Err(error) => Err(error.to_string()),
        };
        let _ = match reply {
            Ok(()) => write_frame(&mut connection, CLEAN, &[]),
            Err(detail) => write_frame(&mut connection, FAILED, detail.as_bytes()),
        };
    }
}

/// Step the guest's wall clock to the host's, nanoseconds since the epoch,
/// when they differ by more than [`CLOCK_SLACK`] (Time). A stamp read late
/// makes a right clock look ahead, so a step back waits until the stamps
/// have asked for one for [`CLOCK_SLACK`], since `ahead`.
fn set_clock(payload: &[u8], ahead: &mut Option<Instant>) -> io::Result<()> {
    let mut fields = Fields(payload);
    let host = u64::from_be_bytes(fields.take(8)?.try_into().unwrap());
    fields.end()?;
    let guest = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos() as u64);
    let slack = CLOCK_SLACK.as_nanos() as u64;
    if host.abs_diff(guest) <= slack {
        *ahead = None;
        return Ok(());
    }
    if guest > host && ahead.get_or_insert_with(Instant::now).elapsed() < CLOCK_SLACK {
        return Ok(());
    }
    *ahead = None;
    let time = libc::timespec {
        tv_sec: (host / 1_000_000_000) as _,
        tv_nsec: (host % 1_000_000_000) as _,
    };
    // Safety: clock_settime reads the timespec.
    if unsafe { libc::clock_settime(libc::CLOCK_REALTIME, &time) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// End box work, so nothing keeps a disk busy, then sync each writable
/// disk and unmount every attachment, the nested ones first. With `reclaim`,
/// trimming each writable disk first returns its freed blocks to the host
/// as holes in the image.
fn unmount(request: &BootRequest, trims: Vec<OwnedFd>, reclaim: bool) -> io::Result<()> {
    // The host waits 30 s for the answer. Trims start only in the first
    // 20, so the unmounts keep the rest.
    let started = Instant::now();
    let stopped = stop_work(Some(started + Duration::from_secs(10)));
    // Not a global sync: that would also write back `/tmp`'s dirty pages,
    // which can take the whole deadline. One disk's failure still leaves
    // the others synced and unmounted, so the host keeps their writes.
    let mut synced = Ok(());
    for disk in &trims {
        if let Err(error) = nix::unistd::syncfs(disk)
            && synced.is_ok()
        {
            synced = Err(io::Error::from(error));
        }
    }
    // Work that did not end keeps its disks busy.
    stopped?;
    for disk in trims.iter().filter(|_| reclaim) {
        trim(disk, started + Duration::from_secs(20));
    }
    // A held descriptor would make its unmount EBUSY.
    drop(trims);
    for attachment in request.attachments.iter().rev() {
        nix::mount::umount2(&attachment.guest, MntFlags::UMOUNT_NOFOLLOW).map_err(|error| {
            io::Error::other(format!("unmount {}: {error}", attachment.guest.display()))
        })?;
    }
    synced
}

/// FITRIM the filesystem `disk` is on, 128 MiB at a time, starting no
/// range after `deadline`; one FITRIM cannot be interrupted. Ranges past
/// the end fail, as does any other error, which leaves only space
/// unreclaimed and does not fail the stop.
fn trim(disk: &OwnedFd, deadline: Instant) {
    // linux/fs.h: _IOWR('X', 121, struct fstrim_range).
    const FITRIM: libc::c_ulong = 0xc018_5879;
    // With MINLEN a range sends at most 128 discards, so the last one
    // started ends long before the host's deadline
    // (docs/archive/2026-11-26-linux-disk-discard.md).
    const RANGE: u64 = 128 << 20;
    // XFS keeps no record of what it trimmed, so each stop discards every
    // free extent again; extents under 1 MiB are skipped.
    const MINLEN: u64 = 1 << 20;
    // linux/fs/xfs/libxfs/xfs_fs.h: _IOR('X', 58, struct xfs_fs_eofblocks).
    const FREE_EOFBLOCKS: libc::c_ulong = 0x8080_583a;
    // XFS frees a deleted file's extents in the background, and syncfs does
    // not wait for that. This does; the unmount would wait for it anyway.
    let mut version_1 = [0u32; 32];
    version_1[0] = 1;
    // SAFETY: the kernel only reads the 128-byte xfs_fs_eofblocks.
    unsafe { libc::ioctl(disk.as_raw_fd(), FREE_EOFBLOCKS as _, version_1.as_ptr()) };
    let mut start = 0;
    while Instant::now() < deadline {
        let mut range: [u64; 3] = [start, RANGE, MINLEN];
        // SAFETY: the kernel reads and writes only the 24-byte fstrim_range.
        if unsafe { libc::ioctl(disk.as_raw_fd(), FITRIM as _, range.as_mut_ptr()) } < 0 {
            return;
        }
        start += RANGE;
    }
}

/// The exec service: forked from PID 1, still root until
/// [`become_box_user`].
fn exec_service(request: &BootRequest, host: UnixStream, mut dropped: io::PipeReader) -> ! {
    let mut host = BufReader::new(host);
    let started = (|| -> io::Result<(OwnedFd, Option<TcpListener>)> {
        become_box_user(request.uid, request.gid)?;
        for (fill, _) in request.fills.iter().filter(|(_, missing)| *missing) {
            super::pid1::receive_into(fill, &mut host, true).map_err(|error| {
                io::Error::other(format!("copy into {}: {error}", fill.display()))
            })?;
        }
        let exec = vsock_listen(EXEC_PORT)?;
        // Without a proxy nothing listens, so a request finds no listener.
        let relay = (request.relay)
            .then(|| TcpListener::bind(super::pid1::RELAY_LISTEN))
            .transpose()?;
        Ok((exec, relay))
    })();
    let mut host = host.into_inner();
    let (exec, relay) = match started {
        Ok(listeners) => listeners,
        Err(error) => fail(&mut host, &error),
    };
    if let Some(relay) = relay
        && let Err(error) = super::pid1::serve_relay(relay)
    {
        fail(&mut host, &error)
    }
    // EOF once PID 1 holds only its two capabilities, or has died.
    let _ = dropped.read(&mut [0]);
    drop(dropped);
    if let Err(error) = thread::Builder::new()
        .name("early-oom".into())
        .spawn(early_oom)
    {
        die(&format!("start early-oom: {error}"))
    }
    if let Err(error) = write_frame(&mut host, READY, &[]) {
        die(&format!("report ready: {error}"))
    }
    drop(host);

    let env = Arc::new(Env::default());
    loop {
        if let Some(connection) = accept_host(&exec) {
            let env = Arc::clone(&env);
            // A thread that cannot start, at the pids cap, drops its
            // connection; the service stays up. `thread::spawn` would panic.
            let _ = thread::Builder::new().spawn(move || serve(connection, &env));
        }
    }
}

/// Split `/sys/fs/cgroup/work` into root-owned `service` (exec service and
/// proxy relay) and `user` (all exec'd commands). Only `work/cgroup.procs` and
/// `user/cgroup.procs` are chowned to the box user so the unprivileged exec
/// service can migrate spawned commands into `user`, while `user` cannot
/// migrate back into `service` (root-owned) or `work` (non-leaf, EBUSY).
fn setup_cgroups(uid: u32, gid: u32) -> io::Result<()> {
    use nix::unistd::{Gid, Uid, chown};
    fs::write(
        format!("{WORK}/pids.max"),
        (PIDS_MAX + SERVICE_PIDS_MAX).to_string(),
    )?;
    fs::write(format!("{WORK}/cgroup.subtree_control"), "+pids +memory")?;
    fs::create_dir(SERVICE_CGROUP)?;
    fs::create_dir(USER_CGROUP)?;
    fs::write(
        format!("{SERVICE_CGROUP}/pids.max"),
        SERVICE_PIDS_MAX.to_string(),
    )?;
    fs::write(format!("{USER_CGROUP}/pids.max"), PIDS_MAX.to_string())?;
    let (uid, gid) = (Some(Uid::from_raw(uid)), Some(Gid::from_raw(gid)));
    chown(format!("{WORK}/cgroup.procs").as_str(), uid, gid)?;
    chown(format!("{USER_CGROUP}/cgroup.procs").as_str(), uid, gid)?;
    Ok(())
}

/// Join the service cgroup, out of the OOM killer's reach, then [`drop_to_user`].
fn become_box_user(uid: u32, gid: u32) -> io::Result<()> {
    fs::write(format!("{SERVICE_CGROUP}/cgroup.procs"), "0")?;
    // The modern ABI sets the inherited unprivileged floor. The deprecated
    // ABI keeps the service immune without lowering that floor (#199).
    fs::write("/proc/self/oom_score_adj", "-999")?;
    fs::write("/proc/self/oom_adj", "-17")?;
    drop_to_user(uid, gid)
}

/// The box's environment, set once by `up` and held in memory.
#[derive(Default)]
struct Env {
    vars: Mutex<Option<Vec<(OsString, OsString)>>>,
    set: Condvar,
}

/// Answer one request; a request that fails before its answer gets
/// FAILED with the reason.
fn serve(connection: UnixStream, env: &Env) {
    let Ok(mut failed) = connection.try_clone() else {
        return;
    };
    if let Err(error) = request(connection, env) {
        let _ = write_frame(&mut failed, FAILED, error.to_string().as_bytes());
    }
}

fn request(mut connection: UnixStream, env: &Env) -> io::Result<()> {
    let (kind, payload) = read_frame(&mut connection)?;
    match kind {
        ENV => {
            let vars = decode_env(&payload)?;
            let mut held = env.vars.lock().expect("env lock");
            if held.is_some() {
                return write_frame(&mut connection, FAILED, b"the environment is already set");
            }
            *held = Some(vars);
            env.set.notify_all();
            write_frame(&mut connection, ENV_SET, &[])
        }
        STAT => write_frame(&mut connection, STAT, &stat()),
        EXEC => {
            let vars = env
                .set
                .wait_while(env.vars.lock().expect("env lock"), |vars| vars.is_none())
                .expect("env lock")
                .clone()
                .unwrap_or_default();
            exec(connection, &payload, vars)
        }
        _ => write_frame(
            &mut connection,
            FAILED,
            format!("unknown request {kind}").as_bytes(),
        ),
    }
}

/// An ENV payload's names and values.
fn decode_env(payload: &[u8]) -> io::Result<Vec<(OsString, OsString)>> {
    let mut fields = Fields(payload);
    let vars = (0..fields.u32()?)
        .map(|_| Ok((fields.os()?, fields.os()?)))
        .collect::<io::Result<_>>()?;
    fields.end()?;
    Ok(vars)
}

/// Run one EXEC request in its own session through `init exec`, which sets
/// `oom_score_adj` 1000, and relay its stdio until it exits and its output
/// ends. Project commands stop their process group when their client departs.
/// `vars` is the box's environment for the child.
fn exec(connection: UnixStream, payload: &[u8], vars: Vec<(OsString, OsString)>) -> io::Result<()> {
    let mut fields = Fields(payload);
    let argv: Vec<OsString> = (0..fields.u32()?)
        .map(|_| fields.os())
        .collect::<io::Result<_>>()?;
    let tty = fields.u8()? != 0;
    let mut metadata = super::ExecMetadata::decode(
        fields
            .os()?
            .to_str()
            .ok_or_else(|| io::Error::other("non-UTF-8 execution metadata"))?,
    )?;
    // Apply a known size when creating the PTY; init exec must not
    // apply it a second time after the command's terminal exists.
    let window = metadata.window.take();
    let project = metadata.project_directory.is_some();
    fields.end()?;
    let Some(program) = argv.first() else {
        return Err(io::Error::other("an exec without argv"));
    };

    // The child is a copy of the service, which holds the exec listener,
    // until its first execve; it stays non-dumpable until then (#158). The
    // initramfs holding `/init` is detached, but its magic link execs.
    let mut command = Command::new("/proc/self/exe");
    command.args(["init", "exec"]);
    // `init exec` restores the environment from these transport names, so
    // a name that itself carries the prefix arrives exactly.
    command
        .env_clear()
        .envs(vars.into_iter().map(|(name, value)| {
            let mut key = OsString::from(super::pid1::BOX_ENV_PREFIX);
            key.push(name);
            (key, super::hex(value.as_bytes()))
        }))
        .arg("--")
        .args(&argv)
        .env(super::pid1::EXEC_METADATA, metadata.encode());
    if !project {
        command.current_dir("/");
    }
    let pty = if tty {
        let (master, slave) = open_pty(window)?;
        command
            .stdin(slave.try_clone()?)
            .stdout(slave.try_clone()?)
            .stderr(slave);
        Some(master)
    } else {
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        None
    };
    // Safety: the closure makes only async-signal-safe calls.
    unsafe {
        command.pre_exec(move || {
            let file = libc::open(
                c"/sys/fs/cgroup/work/user/cgroup.procs".as_ptr(),
                libc::O_WRONLY | libc::O_CLOEXEC,
            );
            if file < 0 {
                return Err(io::Error::last_os_error());
            }
            let written = libc::write(file, b"0".as_ptr().cast(), 1);
            let error = io::Error::last_os_error();
            libc::close(file);
            if written != 1 {
                return Err(error);
            }
            if libc::setsid() < 0 || (tty && libc::ioctl(0, libc::TIOCSCTTY, 0) < 0) {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }

    let child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            let mut output = &connection;
            let message = format!(
                "pinfold init exec: {}: {error}\n",
                super::formatting::terminal_text(&program.to_string_lossy())
            );
            if project {
                return write_frame(&mut output, FAILED, message.as_bytes());
            }
            write_frame(&mut output, STDERR, message.as_bytes())?;
            // `init exec` maps a missing program to 127 itself; failing to
            // start it at all is the shell's 126.
            return write_frame(&mut output, super::exec_wire::EXIT, &126i32.to_be_bytes());
        }
    };
    drop(command);

    super::session_io::relay(connection, child, pty, project)
}

fn open_pty(window: Option<(u16, u16)>) -> io::Result<(File, File)> {
    // Safety: posix_openpt returns a new descriptor or -1; the slave path
    // comes from ptsname_r into a local buffer.
    unsafe {
        let master = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC);
        if master < 0 {
            return Err(context("open a pty", io::Error::last_os_error()));
        }
        let master = File::from_raw_fd(master);
        if libc::grantpt(master.as_raw_fd()) < 0 || libc::unlockpt(master.as_raw_fd()) < 0 {
            return Err(context("unlock a pty", io::Error::last_os_error()));
        }
        let mut name = [0 as libc::c_char; 128];
        let failed = libc::ptsname_r(master.as_raw_fd(), name.as_mut_ptr(), name.len());
        if failed != 0 {
            return Err(io::Error::from_raw_os_error(failed));
        }
        let slave = libc::open(
            name.as_ptr(),
            libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC,
        );
        if slave < 0 {
            let path = std::ffi::CStr::from_ptr(name.as_ptr()).to_string_lossy();
            return Err(context(&format!("open {path}"), io::Error::last_os_error()));
        }
        let slave = File::from_raw_fd(slave);
        if let Some((rows, cols)) = window {
            super::pid1::set_window(&master, rows, cols)
                .map_err(|error| context("set the window", error))?;
        }
        Ok((master, slave))
    }
}

fn context(what: &str, error: io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("{what}: {error}"))
}

fn meminfo_kib(meminfo: &str, name: &str) -> Option<u64> {
    meminfo.lines().find_map(|line| {
        let value = line.strip_prefix(name)?.strip_prefix(':')?;
        value.trim().strip_suffix("kB")?.trim().parse::<u64>().ok()
    })
}

fn psi_avg10(pressure: &str, prefix: &str) -> Option<f64> {
    pressure
        .lines()
        .find_map(|line| line.strip_prefix(prefix))?
        .split(' ')
        .find_map(|field| field.strip_prefix("avg10="))?
        .parse::<f64>()
        .ok()
}

/// Enable `/dev/zram0` as swap sized to half of guest RAM (LZ4 default in the
/// pinned kernel). `/sys` is mounted read-only by `bootstrap::prepare`, so it is
/// remounted writable only while setting `disksize` and always restored.
fn enable_zram() -> io::Result<()> {
    use nix::mount::MsFlags;
    use std::io::Write;

    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if page_size < 4096 {
        return Err(io::Error::other(format!(
            "unexpected page size {page_size}"
        )));
    }
    let page_size = page_size as usize;
    let meminfo = fs::read_to_string("/proc/meminfo")?;
    let total_kib = meminfo_kib(&meminfo, "MemTotal")
        .ok_or_else(|| io::Error::other("MemTotal absent from /proc/meminfo"))?;
    let disksize = (total_kib * 1024 / 2) & !(page_size as u64 - 1);
    if disksize < 2 * page_size as u64 {
        return Err(io::Error::other("guest memory too small for zram"));
    }

    let base = MsFlags::MS_REMOUNT | MsFlags::MS_NOSUID | MsFlags::MS_NODEV | MsFlags::MS_NOEXEC;
    nix::mount::mount(None::<&str>, "/sys", None::<&str>, base, None::<&str>)
        .map_err(|error| context("remount /sys writable for zram", error.into()))?;
    let sized = fs::write("/sys/block/zram0/disksize", disksize.to_string())
        .map_err(|error| context("write /sys/block/zram0/disksize", error));
    let ro = nix::mount::mount(
        None::<&str>,
        "/sys",
        None::<&str>,
        base | MsFlags::MS_RDONLY,
        None::<&str>,
    )
    .map_err(|error| context("remount /sys read-only after zram", error.into()));
    sized?;
    ro?;

    // Minimal Linux swap v1 header (<linux/swap.h>) so no mkswap binary is needed.
    let last_page = u32::try_from(disksize / page_size as u64 - 1)
        .map_err(|_| io::Error::other("zram disksize exceeds swap v1 page count"))?;
    let mut header = vec![0u8; page_size];
    header[1024..1028].copy_from_slice(&1u32.to_ne_bytes());
    header[1028..1032].copy_from_slice(&last_page.to_ne_bytes());
    header[page_size - 10..].copy_from_slice(b"SWAPSPACE2");
    {
        let mut dev = fs::OpenOptions::new().write(true).open("/dev/zram0")?;
        dev.write_all(&header)?;
    }
    // Safety: `/dev/zram0` is a NUL-terminated path pointing to the initialized swap device.
    if unsafe { libc::swapon(c"/dev/zram0".as_ptr(), 0) } < 0 {
        return Err(context("swapon /dev/zram0", io::Error::last_os_error()));
    }
    Ok(())
}

/// Kill the single highest-RSS eligible process in the work cgroup when the
/// guest is stuck in sustained memory thrash after the balloon has deflated.
/// Runs inside the unprivileged exec service (`oom_score_adj` -1000) so PID 1
/// keeps only `CAP_SYS_ADMIN` and `CAP_SYS_TIME`.
fn early_oom() {
    const PSI_THRESHOLD: f64 = 50.0;
    const TRIGGER_TICKS: u32 = 10;
    const COOLDOWN: Duration = Duration::from_secs(15);

    let self_pid = process::id();
    let mut high_ticks = 0u32;
    let mut cooldown_until: Option<Instant> = None;

    loop {
        thread::sleep(SAMPLE_INTERVAL);
        if cooldown_until.is_some_and(|until| Instant::now() < until) {
            high_ticks = 0;
            continue;
        }
        let Ok(meminfo) = fs::read_to_string("/proc/meminfo") else {
            continue;
        };
        let Ok(pressure) = fs::read_to_string("/proc/pressure/memory") else {
            continue;
        };
        let (Some(total), Some(avail), Some(full_avg10)) = (
            meminfo_kib(&meminfo, "MemTotal"),
            meminfo_kib(&meminfo, "MemAvailable"),
            psi_avg10(&pressure, "full "),
        ) else {
            continue;
        };
        let balloon = meminfo_kib(&meminfo, "Balloon").unwrap_or(0);
        if balloon == 0 && full_avg10 >= PSI_THRESHOLD && avail.saturating_mul(20) < total {
            high_ticks += 1;
        } else {
            high_ticks = 0;
            continue;
        }
        if high_ticks < TRIGGER_TICKS {
            continue;
        }
        if let Some((pid, mem_kib)) = heaviest_work_process(self_pid) {
            let comm = fs::read_to_string(format!("/proc/{pid}/comm"))
                .map(|s| s.trim().to_string())
                .unwrap_or_else(|_| "?".to_string());
            // Safety: `pid` is a live process in the work cgroup, owned by the box user.
            if unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) } == 0 {
                let mem_mib = mem_kib / 1024;
                eprintln!(
                    "pinfold init: early-oom: killed pid {pid} ({comm}), mem {mem_mib} MiB, psi full avg10={full_avg10:.1}%"
                );
                cooldown_until = Some(Instant::now() + COOLDOWN);
            }
            high_ticks = 0;
        }
    }
}

fn heaviest_work_process(self_pid: u32) -> Option<(u32, u64)> {
    let procs = fs::read_to_string(format!("{USER_CGROUP}/cgroup.procs")).ok()?;
    let mut best: Option<(u32, u64)> = None;
    for line in procs.lines() {
        let Ok(pid) = line.trim().parse::<u32>() else {
            continue;
        };
        if pid <= 1 || pid == self_pid {
            continue;
        }
        let Ok(adj) = fs::read_to_string(format!("/proc/{pid}/oom_score_adj")) else {
            continue;
        };
        if adj.trim().parse::<i32>().ok() == Some(-1000) {
            continue;
        }
        let Ok(status) = fs::read_to_string(format!("/proc/{pid}/status")) else {
            continue;
        };
        let total = meminfo_kib(&status, "VmRSS")
            .unwrap_or(0)
            .saturating_add(meminfo_kib(&status, "VmSwap").unwrap_or(0));
        if total > 0 && best.is_none_or(|(_, best_total)| total > best_total) {
            best = Some((pid, total));
        }
    }
    best
}

/// A memory stream sample (Memory): `/proc/meminfo`'s MemAvailable and
/// Balloon in KiB, and memory PSI's `some avg10` in hundredths of a
/// percent, each a u64. None when one is unreadable.
fn memory_sample() -> Option<Vec<u8>> {
    let meminfo = fs::read_to_string("/proc/meminfo").ok()?;
    let pressure = fs::read_to_string("/proc/pressure/memory").ok()?;
    let avg10 = psi_avg10(&pressure, "some ")?;
    let mut payload = Vec::new();
    for value in [
        meminfo_kib(&meminfo, "MemAvailable")?,
        meminfo_kib(&meminfo, "Balloon")?,
        (avg10 * 100.0) as u64,
    ] {
        payload.extend(value.to_be_bytes());
    }
    Some(payload)
}

/// The work cgroup's memory and OOM kills, and the user cgroup's pids stats,
/// from the guest kernel.
fn stat() -> Vec<u8> {
    let read = |dir: &str, name: &str| fs::read_to_string(format!("{dir}/{name}")).ok();
    let number = |dir: &str, name: &str| read(dir, name).and_then(|v| v.trim().parse::<u64>().ok());
    let event = |dir: &str, file: &str, key: &str| {
        read(dir, file).and_then(|events| {
            events
                .lines()
                .find_map(|line| line.strip_prefix(key))
                .and_then(|count| count.trim().parse().ok())
        })
    };
    let mut payload = Vec::new();
    for value in [
        number(WORK, "memory.current"),
        number(WORK, "memory.peak"),
        number(USER_CGROUP, "pids.current"),
        number(USER_CGROUP, "pids.max"),
        event(WORK, "memory.events", "oom_kill "),
        event(USER_CGROUP, "pids.events", "max "),
    ] {
        payload.push(u8::from(value.is_some()));
        payload.extend(value.unwrap_or(0).to_be_bytes());
    }
    payload
}
