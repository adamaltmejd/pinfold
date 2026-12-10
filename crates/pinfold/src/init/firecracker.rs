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
//! Firecracker ends a host-initiated stream once the host half-closes it,
//! so the host never does; stdin's end is the STDIN_END frame.
//!
//! - Boot (guest dials host port [`BOOT_PORT`]): host sends BOOT (uid u32,
//!   gid u32, relay u8 for a box with a proxy, root device, `/tmp` device
//!   (empty for a tmpfs `/tmp`), attachment count u32, then device, guest
//!   path, writable u8, fresh u8, deferred u8, virtio-fs u8 each (with
//!   virtio-fs, the device is the virtio-fs tag); fill count u32, then
//!   each fill's guest path and a missing u8; directory count u32, then
//!   each directory's disk guest root and relative path; the box CA, empty
//!   for none), then each fill's copy stream: a new disk's `from`, or with
//!   missing, the profile's seeds, each written only when absent. The
//!   guest answers READY or FAILED (text).
//! - Exec (host dials guest [`EXEC_PORT`]): one request per connection.
//!   ENV (count u32, name and value each) sets the box's environment once,
//!   answered ENV_SET; an EXEC that arrives first waits for it. EXEC is
//!   argv (count u32, strings), tty u8, then the
//!   fixed execution metadata string, followed by STDIN,
//!   STDIN_END, RESIZE (rows u16, cols u16) and OUTPUT_END (stream kind) frames.
//!   CREDIT (stream kind, consumed u32) replenishes each 64 KiB stream window.
//!   The guest sends STDOUT, STDERR and EXIT (i32); output may follow EXIT for
//!   up to one second. STAT is answered STAT with the
//!   work cgroup's memory current and peak, pids current and max, and OOM
//!   kills, each a present u8 and a u64.
//! - Control (host dials guest [`CONTROL_PORT`], PID 1): UNMOUNT kills the
//!   work cgroup, syncs and trims each writable attachment and unmounts
//!   every attachment, answered CLEAN or FAILED (text). TIME (u64
//!   nanoseconds since the epoch) steps the guest's wall clock to it when
//!   they differ by more than [`CLOCK_SLACK`], answered CLEAN or FAILED
//!   (text). HEARTBEAT, a macOS
//!   box's memory stream, is answered HEARTBEAT; PID 1 then sends HEARTBEAT
//!   each second with [`memory_sample`]'s numbers, and reads and discards
//!   the owner's heartbeats until the connection ends.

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
    Fields, Request, WORK, accept_host, drop_bounding, drop_to_user, prepare, set_capabilities,
    start, stop_work, vsock_listen,
};
use super::exec_wire::{ENV, EXEC, FAILED, FrameWriter, STDERR, read_frame, write_frame};
use super::{CLEAN, ENV_SET, EXEC_PORT, HEARTBEAT, READY, STAT, TIME, UNMOUNT};

const CAP_SYS_ADMIN: u32 = 21;
const CAP_SYS_TIME: u32 = 25;

pub(crate) fn pidfd_open(pid: i32) -> io::Result<OwnedFd> {
    // Safety: pidfd_open returns a new descriptor or -1.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::c_long, 0 as libc::c_long) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // Safety: the descriptor is new and owned here alone.
    Ok(unsafe { OwnedFd::from_raw_fd(fd as i32) })
}

/// Run as PID 1 of a box VM. Any failure before ready ends PID 1,
/// which ends the VM.
pub fn boot() -> ! {
    let (_, mut host) = start("boot");
    if let Err(error) = nix::sys::prctl::set_no_new_privs() {
        fail(&mut host, &io::Error::from(error))
    }
    let (request, control, trims) = match prepare(&mut host, false) {
        Ok(prepared) => prepared,
        Err(error) => fail(&mut host, &error),
    };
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

/// How far the guest's wall clock may stray from the host's before TIME
/// steps it (Time).
const CLOCK_SLACK: Duration = Duration::from_secs(1);

/// PID 1 after boot: answer UNMOUNT and TIME, hold the memory stream, and end the
/// VM if the exec service ends before an unmount.
fn serve_control(
    request: &Request,
    control: &OwnedFd,
    service: &OwnedFd,
    mut trims: Vec<OwnedFd>,
) -> ! {
    let mut unmounted = None;
    let mut heartbeat: Option<(UnixStream, FrameWriter)> = None;
    let mut sampled = Instant::now();
    loop {
        // A sample waits while the last is unsent: PID 1 never blocks on
        // the owner.
        if let Some((stream, writer)) = heartbeat.as_mut()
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
            Some(_) => PollTimeout::try_from(
                (sampled + SAMPLE_INTERVAL).saturating_duration_since(Instant::now()),
            )
            .unwrap_or(PollTimeout::NONE),
            None => PollTimeout::NONE,
        };
        let (accept, beat, service_ended) = {
            let mut fds = vec![PollFd::new(control.as_fd(), PollFlags::POLLIN)];
            if let Some((stream, _)) = &heartbeat {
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
            die("the exec service ended")
        }
        if beat
            && let Some((stream, _)) = heartbeat.as_mut()
            && match stream.read(&mut [0; 512]) {
                Ok(read) => read == 0,
                Err(error) => !matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ),
            }
        {
            heartbeat = None;
        }
        if !accept {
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
                    heartbeat = Some((connection, FrameWriter::default()));
                }
                continue;
            }
            Ok((TIME, payload)) => set_clock(&payload).map_err(|error| error.to_string()),
            Ok((UNMOUNT, _)) => unmounted
                .get_or_insert_with(|| {
                    unmount(request, std::mem::take(&mut trims)).map_err(|error| error.to_string())
                })
                .clone(),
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
/// when they differ by more than [`CLOCK_SLACK`] (Time).
fn set_clock(payload: &[u8]) -> io::Result<()> {
    let mut fields = Fields(payload);
    let host = u64::from_be_bytes(fields.take(8)?.try_into().unwrap());
    fields.end()?;
    let guest = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos());
    if u128::from(host).abs_diff(guest) <= CLOCK_SLACK.as_nanos() {
        return Ok(());
    }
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
/// disk and unmount every attachment, the nested ones first. Trimming each
/// writable disk first returns its freed blocks to the host as holes in
/// the image.
fn unmount(request: &Request, trims: Vec<OwnedFd>) -> io::Result<()> {
    // The host waits 30 s for the answer. Trims start only in the first
    // 20, so the unmounts keep the rest.
    let started = Instant::now();
    stop_work(Some(started + Duration::from_secs(10)))?;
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
    for disk in &trims {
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
    // One ext4 block group. With MINLEN a range sends at most 128 discards,
    // so the last one started ends long before the host's deadline
    // (docs/archive/2026-11-26-linux-disk-discard.md).
    const RANGE: u64 = 128 << 20;
    // ext4 forgets what it trimmed at unmount, so each stop discards every
    // free extent again; extents under 1 MiB are skipped.
    const MINLEN: u64 = 1 << 20;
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
fn exec_service(request: &Request, host: UnixStream, mut dropped: io::PipeReader) -> ! {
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

/// Join the work cgroup, out of the OOM killer's reach, then [`drop_to_user`].
fn become_box_user(uid: u32, gid: u32) -> io::Result<()> {
    fs::write(format!("{WORK}/cgroup.procs"), "0")?;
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
    // init disk holding `/pinfold` is detached, but its magic link execs.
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

/// A memory stream sample (Memory): `/proc/meminfo`'s MemAvailable and
/// Balloon in KiB, and memory PSI's `some avg10` in hundredths of a
/// percent, each a u64. None when one is unreadable.
fn memory_sample() -> Option<Vec<u8>> {
    let meminfo = fs::read_to_string("/proc/meminfo").ok()?;
    let kib = |name: &str| {
        meminfo.lines().find_map(|line| {
            let value = line.strip_prefix(name)?.strip_prefix(':')?;
            value.trim().strip_suffix("kB")?.trim().parse::<u64>().ok()
        })
    };
    let pressure = fs::read_to_string("/proc/pressure/memory").ok()?;
    let avg10 = pressure
        .lines()
        .find_map(|line| line.strip_prefix("some "))?
        .split(' ')
        .find_map(|field| field.strip_prefix("avg10="))?
        .parse::<f64>()
        .ok()?;
    let mut payload = Vec::new();
    for value in [
        kib("MemAvailable")?,
        kib("Balloon")?,
        (avg10 * 100.0) as u64,
    ] {
        payload.extend(value.to_be_bytes());
    }
    Some(payload)
}

/// The work cgroup's memory, pids and OOM kills, from the guest kernel.
fn stat() -> Vec<u8> {
    let read = |name: &str| fs::read_to_string(format!("{WORK}/{name}")).ok();
    let number = |name: &str| read(name).and_then(|value| value.trim().parse::<u64>().ok());
    let oom_kills = read("memory.events").and_then(|events| {
        events
            .lines()
            .find_map(|line| line.strip_prefix("oom_kill "))
            .and_then(|count| count.trim().parse().ok())
    });
    let mut payload = Vec::new();
    for value in [
        number("memory.current"),
        number("memory.peak"),
        number("pids.current"),
        number("pids.max"),
        oom_kills,
    ] {
        payload.push(u8::from(value.is_some()));
        payload.extend(value.unwrap_or(0).to_be_bytes());
    }
    payload
}
