//! A box on macOS: one VZ VM booted from the initramfs with the catalog
//! root, driven by its `box up` (Transport). A watcher thread owns the VM:
//! it hands over the boot connection, writes the memory stream, and
//! classifies an end the owner did not ask for. A broker on the
//! generation's vsock socket relays other processes' exec connections.

use std::collections::BTreeMap;
use std::ffi::CStr;
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::fd::AsFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use tokio::sync::{oneshot, watch};

use super::balloon::{self, Controller};
use super::{Config, Connector, Event, State, Vm, formatter};
use crate::core::disk::{Directory, Seeding};
use crate::core::image::preparation;
use crate::core::ownership;
use crate::core::plan::{Plan, Values};
use crate::core::runtime::boot::{self, Boot, Drives};
use crate::core::runtime::sockets;
use crate::core::runtime::vsock;
use crate::core::runtime::{PAUSED, Stopped, running, tmp_image};
use crate::core::{artifacts, host_space, pipe, process, proxy};
use crate::init::exec_wire::{FrameReader, FrameWriter, write_frame};
use crate::init::{CONTROL_PORT, EXEC_PORT, HEARTBEAT};

/// `psi=1`: the guest reports pressure for the memory controller (Memory).
const COMMAND_LINE: &str = "console=hvc0 reboot=k panic=1 psi=1 -- init boot";
/// The memory stream's interval: the owner writes, and reads the host's
/// free space, at least this often.
const HEARTBEAT_INTERVAL: Duration = Duration::from_millis(100);
/// How long an end in a passing VZ state may take to settle.
const SETTLE: Duration = Duration::from_secs(10);
/// How long a dead owner's VM may take to lock its images or end:
/// launchd ends an orphaned Virtualization service by then.
const ORPHAN_WAIT: Duration = Duration::from_secs(5);
/// A broker client's deadline for the guest's connection; also the
/// memory stream's for its handshake.
const BROKER_DEADLINE: Duration = Duration::from_secs(10);

/// Refuse a host the runtime cannot serve, before `up` or a build
/// creates any state.
pub fn preflight() -> io::Result<()> {
    let mut missing = Vec::new();
    match macos_major() {
        Ok(major) if major >= 26 => {}
        Ok(major) => missing.push(format!("macos: macOS {major} is older than 26")),
        Err(error) => missing.push(format!("macos: {error}")),
    }
    if !entitled() {
        missing.push(
            "entitlement: pinfold is not signed with com.apple.security.virtualization".to_string(),
        );
    }
    match on_apfs(&crate::dirs::state_dir()?) {
        Ok(true) => {}
        Ok(false) => missing
            .push("apfs: the state root is not on APFS, which /tmp cloning needs".to_string()),
        Err(error) => missing.push(format!("apfs: {error}")),
    }
    if !missing.is_empty() {
        return Err(io::Error::other(missing.join("; ")));
    }
    Ok(())
}

/// Refuse while a VM of the claim `name` holds its images, after the
/// wait a dead owner's VM gets (Lifecycle): its claim is then not
/// retired.
pub fn down(name: &str) -> io::Result<()> {
    // A dead owner's VM may not hold its image locks yet, so retirement
    // first waits until ORPHAN_WAIT has passed since this process first
    // saw the claim's owner dead (Lifecycle). An owner retires its own
    // claim before removing it, which skips this.
    static SEEN: Mutex<BTreeMap<String, Instant>> = Mutex::new(BTreeMap::new());
    let Some(record) = ownership::record(name)? else {
        return Ok(());
    };
    let first = *SEEN
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .entry(record.generation.clone())
        .or_insert_with(Instant::now);
    while let Some(left) = (first + ORPHAN_WAIT).checked_duration_since(Instant::now()) {
        if crate::core::process::is_cancelled() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        thread::sleep(left.min(Duration::from_millis(50)));
    }
    if running(&record)? == Some(true) {
        return Err(io::Error::other("a VM still holds the box's images"));
    }
    Ok(())
}

/// The runtime's name and the isolation it gives each box, for `doctor`.
pub fn describe() -> &'static str {
    "Virtualization.framework (one VM per box, pinned guest kernel)"
}

/// The box runtime's version (the macOS version).
pub fn version() -> io::Result<String> {
    sysctl_text(c"kern.osproductversion")
}

pub(crate) fn sysctl_text(name: &CStr) -> io::Result<String> {
    let mut bytes = [0u8; 64];
    let mut length = bytes.len();
    // SAFETY: the buffer and its length are valid for the call.
    let result = unsafe {
        nix::libc::sysctlbyname(
            name.as_ptr(),
            bytes.as_mut_ptr().cast(),
            &mut length,
            std::ptr::null_mut(),
            0,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    let text = bytes[..length]
        .split(|&byte| byte == 0)
        .next()
        .unwrap_or_default();
    Ok(String::from_utf8_lossy(text).into_owned())
}

fn macos_major() -> io::Result<u32> {
    let version = version()?;
    version
        .split('.')
        .next()
        .and_then(|major| major.parse().ok())
        .ok_or_else(|| io::Error::other(format!("unreadable macOS version {version:?}")))
}

unsafe extern "C" {
    fn csops(
        pid: nix::libc::pid_t,
        ops: u32,
        useraddr: *mut nix::libc::c_void,
        usersize: usize,
    ) -> i32;
}

/// Whether this process's code signature grants the virtualization
/// entitlement: its XML entitlements blob, after an 8-byte header.
fn entitled() -> bool {
    const CS_OPS_ENTITLEMENTS_BLOB: u32 = 7;
    let mut blob = vec![0u8; 64 << 10];
    // SAFETY: the buffer and its length are valid for the call.
    let result = unsafe {
        csops(
            std::process::id() as nix::libc::pid_t,
            CS_OPS_ENTITLEMENTS_BLOB,
            blob.as_mut_ptr().cast(),
            blob.len(),
        )
    };
    if result != 0 {
        // An unsigned or ad hoc signed executable without entitlements.
        return false;
    }
    let length = u32::from_be_bytes(blob[4..8].try_into().expect("four bytes")) as usize;
    let xml = String::from_utf8_lossy(&blob[8..length.clamp(8, blob.len())]);
    let compact: String = xml.split_whitespace().collect();
    compact.contains("<key>com.apple.security.virtualization</key><true/>")
}

/// Whether `path`, or its nearest existing ancestor, is on APFS.
pub(crate) fn on_apfs(path: &Path) -> io::Result<bool> {
    let existing = path
        .ancestors()
        .find(|ancestor| ancestor.exists())
        .unwrap_or(Path::new("/"));
    Ok(nix::sys::statfs::statfs(existing)?.filesystem_type_name() == "apfs")
}

/// What [`prepare`] made for one start.
pub struct Prepared {
    state_dir: PathBuf,
    generation: String,
    kernel: PathBuf,
    initramfs: PathBuf,
    root_disk: PathBuf,
    tmp: PathBuf,
    image_env: Vec<(String, String)>,
    /// The generated mounts' guest paths, which status.json omits.
    generated: Vec<PathBuf>,
}

/// Install the kernel and initramfs, find the root of `image_id` and make
/// the `/tmp` image in the state directory. Mounts need nothing here: each
/// is its host directory as a virtio-fs device.
pub fn prepare(
    state_dir: &Path,
    generation: &str,
    image_id: &str,
    cancel: &AtomicBool,
    generated: &[PathBuf],
) -> io::Result<Prepared> {
    let kernel = artifacts::kernel(Some(cancel))?;
    let initramfs = artifacts::initramfs()?;
    pipe::check_cancel(cancel)?;
    let (root_disk, image_env) = preparation::catalog::root(image_id)?;
    pipe::check_cancel(cancel)?;
    let tmp = tmp_image(state_dir);
    formatter::tmp_image(&tmp, Some(cancel))?;
    Ok(Prepared {
        state_dir: state_dir.to_path_buf(),
        generation: generation.to_string(),
        kernel,
        initramfs,
        root_disk,
        tmp,
        generated: generated.to_vec(),
        image_env,
    })
}

/// What the owner asks of the watcher.
enum Request {
    /// The memory stream, once ready.
    Heartbeat(UnixStream),
    /// Stop the VM, unless it already ended, and answer once VZ reports it
    /// stopped: the `exited` detail when it ended on its own.
    Stop(oneshot::Sender<io::Result<Option<String>>>),
    /// Resume the VM if it is paused, and never pause it again. The sender
    /// drops once it is not paused.
    KeepAwake(oneshot::Sender<()>),
}

/// A box's VM, owned by its `box up`.
pub struct Box {
    connector: Connector,
    requests: mpsc::Sender<Request>,
    /// The `exited` detail once the VM ended.
    ended: watch::Receiver<Option<String>>,
    booted: Option<(oneshot::Receiver<UnixStream>, Boot)>,
    handshake: Option<tokio::task::JoinHandle<io::Result<UnixStream>>>,
    boot_cancel: Arc<AtomicBool>,
    /// The guest cannot be ready: it lacks part of its boot input, or its
    /// boot failed. Settled once the handshake is joined; a guest that has
    /// all its input counts as ready, whose READY may be unread.
    unready: Arc<AtomicBool>,
    broker: Option<(Arc<AtomicBool>, thread::JoinHandle<()>)>,
}

impl Box {
    /// Start the VM in VZ, its watcher and the exec broker. The guest dials
    /// the boot listener; [`Box::ready`] answers it. With `keep_awake`, low
    /// host space never pauses it.
    pub fn up(
        prepared: Prepared,
        plan: &Plan,
        values: &Values,
        proxy: Option<&proxy::Handoff>,
        seeding: Option<&Seeding>,
        directories: &[Directory],
        keep_awake: bool,
    ) -> io::Result<Box> {
        // vda is the root disk, then the box's disks and the `/tmp` image.
        let drives = Drives::new(plan, &prepared.tmp)?;
        let boot = Boot::new(
            plan,
            values,
            prepared.image_env,
            proxy.is_some(),
            &drives,
            &prepared.generated,
            seeding,
            directories,
        )?;
        let listener = sockets::bind(&sockets::exec(&prepared.generation))?;
        let memory_mib = boot::memory_mib(plan.memory.as_deref());
        let vm = Vm::start(&Config {
            kernel: &prepared.kernel,
            initramfs: &prepared.initramfs,
            command_line: COMMAND_LINE,
            cpus: plan.cpus.map_or(boot::DEFAULT_VCPUS, |cpus| cpus as usize),
            memory_mib,
            root: &prepared.root_disk,
            drives: &drives.images,
            console: &prepared.state_dir.join("console"),
            proxy,
            balloon: true,
            directories: &drives.directories,
        })?;
        let connector = vm.connector();
        let (booted, boot_stream) = oneshot::channel();
        let (ended, ended_receiver) = watch::channel(None);
        let (requests, received) = mpsc::channel();
        let space = SpaceGuard {
            name: plan.name.clone(),
            tasks: tokio::runtime::Handle::current(),
            keep_awake,
            awake: None,
            told: None,
        };
        thread::Builder::new()
            .name("box-vm".into())
            .spawn(move || watch_vm(vm, memory_mib, space, booted, ended, received))?;
        let stop = Arc::new(AtomicBool::new(false));
        let broker = {
            let (stop, connector) = (stop.clone(), connector.clone());
            thread::Builder::new()
                .name("box-broker".into())
                .spawn(move || serve_broker(listener, &connector, stop))?
        };
        Ok(Box {
            connector,
            requests,
            ended: ended_receiver,
            booted: Some((boot_stream, boot)),
            handshake: None,
            boot_cancel: Arc::default(),
            unready: Arc::new(AtomicBool::new(true)),
            broker: Some((stop, broker)),
        })
    }

    /// Answer the guest's boot: BOOT, the seeds' stream and the box's
    /// environment, then READY or FAILED; then the memory stream over PID
    /// 1's port. The boot listener closes at ready.
    pub async fn ready(&mut self) -> Result<(), String> {
        let (booted, boot) = self.booted.take().ok_or("the box already booted")?;
        let stream = tokio::select! {
            stream = booted => stream.map_err(|_| "box exited before ready".to_string())?,
            detail = self.ended.wait_for(Option::is_some) => {
                let detail = detail.map(|detail| detail.clone()).unwrap_or_default();
                return Err(format!("box exited before ready: {}", detail.unwrap_or_default()));
            },
        };
        let connector = self.connector.clone();
        let cancel = self.boot_cancel.clone();
        let unready = self.unready.clone();
        self.handshake = Some(tokio::task::spawn_blocking(move || {
            boot.run(stream, &cancel, &unready).inspect_err(|_| {
                // A guest whose boot a stop cancelled may still be ready.
                if !cancel.load(Ordering::Acquire) {
                    unready.store(true, Ordering::Release);
                }
            })?;
            memory_stream(&connector, &cancel)
        }));
        let joined = tokio::select! {
            biased;
            _ = self.ended.wait_for(Option::is_some) => None,
            joined = self.handshake.as_mut().expect("retained BOOT worker") => Some(joined),
        };
        let Some(joined) = joined else {
            let _ = self.cancel_boot().await;
            return Err("box exited before ready".to_string());
        };
        self.handshake.take();
        let stream = joined
            .map_err(|error| error.to_string())?
            .map_err(|error| error.to_string())?;
        self.requests
            .send(Request::Heartbeat(stream))
            .map_err(|_| "the box's watcher ended".to_string())?;
        self.connector.close_boot();
        Ok(())
    }

    pub fn exited(&self) -> bool {
        self.ended.borrow().is_some()
    }

    /// Wait until the VM ends on its own or is stopped: the `exited`
    /// detail.
    pub async fn wait(&mut self) -> io::Result<String> {
        let detail = self
            .ended
            .wait_for(Option::is_some)
            .await
            .map(|detail| detail.clone().unwrap_or_default())
            .map_err(|_| io::Error::other("the box's watcher ended"));
        let worker = self.cancel_boot().await;
        detail.and_then(|detail| worker.map(|()| detail))
    }

    async fn cancel_boot(&mut self) -> io::Result<()> {
        self.boot_cancel.store(true, Ordering::Release);
        self.booted.take();
        if let Some(worker) = self.handshake.as_mut() {
            let joined = worker.await;
            self.handshake.take();
            let _ = joined.map_err(io::Error::other)?;
        }
        Ok(())
    }

    /// Keep the VM running from here on, whatever the host's free space.
    /// Waits, bounded, until it is not paused.
    async fn keep_awake(&self) {
        let (awake, waited) = oneshot::channel();
        if self.requests.send(Request::KeepAwake(awake)).is_ok() {
            let _ = tokio::time::timeout(vsock::UNMOUNT_TIMEOUT, waited).await;
        }
    }

    /// Unmount the box's disks through PID 1, end the broker's relays,
    /// then stop the VM through VZ. An error leaves the VM's state
    /// unconfirmed, so the caller keeps the claim. The watcher classifies
    /// an end until the stop: the memory stream outlives the unmount.
    pub async fn down(&mut self) -> io::Result<Stopped> {
        let worker = self.cancel_boot().await;
        let ended = self.ended.borrow().is_some();
        // Nothing in an unready guest answers an unmount, and no box work ran
        // in it. A disk it had mounted replays its log at the next mount.
        let unmounted = if ended || self.unready.load(Ordering::Acquire) {
            Err(io::Error::other("the guest ended first or was never ready"))
        } else {
            self.keep_awake().await;
            let connector = self.connector.clone();
            tokio::task::spawn_blocking(move || vsock::unmount(&connector))
                .await
                .unwrap_or_else(|error| Err(io::Error::other(error)))
        };
        if let Some((stop, broker)) = self.broker.take() {
            stop.store(true, Ordering::Release);
            let _ = tokio::task::spawn_blocking(move || broker.join()).await;
        }
        let (answer, answered) = oneshot::channel();
        let stopped = match self.requests.send(Request::Stop(answer)) {
            Ok(()) => answered
                .await
                .unwrap_or_else(|_| Err(io::Error::other("the box's watcher ended"))),
            Err(_) => Err(io::Error::other("the box's watcher ended")),
        };
        stopped
            .and_then(|exited| worker.map(|()| exited))
            .map(|exited| match (unmounted, exited) {
                (Ok(()), _) => Stopped::Clean,
                (Err(_), Some(detail)) => Stopped::Exited(detail),
                (Err(error), None) => Stopped::Unclean(error.to_string()),
            })
    }
}

/// Open the memory stream: a HEARTBEAT request PID 1 answers, then sends
/// samples on, and sets its clock from the heartbeats (Memory, Time). PID 1
/// outlives the unmount, so only a guest restart or a VM end ends the
/// stream.
fn memory_stream(guest: &Connector, cancel: &AtomicBool) -> io::Result<UnixStream> {
    let deadline = Instant::now() + BROKER_DEADLINE;
    let mut stream = guest.dial(CONTROL_PORT, || {
        pipe::remaining(deadline, Some(cancel), "memory stream").map(drop)
    })?;
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(BROKER_DEADLINE))?;
    write_frame(&mut stream, HEARTBEAT, &[])?;
    vsock::answer(&mut stream, HEARTBEAT)?;
    stream.set_nonblocking(true)?;
    Ok(stream)
}

/// Whether the memory stream still stands: one heartbeat written, with the
/// host's wall clock, and no end read. A full buffer is a busy guest, not
/// an end. A sample read goes to `sampled`: at most one per beat, so the
/// guest cannot hold the watcher.
fn beat(
    stream: &mut UnixStream,
    reader: &mut FrameReader,
    writer: &mut FrameWriter,
    mut sampled: impl FnMut(&[u8]),
) -> bool {
    if !writer.pending() {
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default();
        let _ = writer.start(HEARTBEAT, &(now.as_nanos() as u64).to_be_bytes());
    }
    if writer.flush(stream).is_err() {
        return false;
    }
    match reader.read(stream) {
        Ok(Some((_, payload))) => {
            sampled(&payload);
            true
        }
        Ok(None) => true,
        Err(_) => false,
    }
}

/// Pauses a VM before the host volume with its disks is full, when VZ would
/// drop its writes, and resumes it once space is back.
struct SpaceGuard {
    name: String,
    tasks: tokio::runtime::Handle,
    /// Resume the VM if it is paused, and pause it no more.
    keep_awake: bool,
    /// Dropped once the VM is not paused, for an owner that waits for it.
    awake: Option<oneshot::Sender<()>>,
    /// Whether VZ did the pause the user was last told of, until space is
    /// back.
    told: Option<bool>,
}

impl SpaceGuard {
    /// One beat. VZ's own state decides, so a change it refused is tried
    /// again and one it finished late is seen.
    fn check(&mut self, vm: &Vm) {
        let free = if self.keep_awake {
            u64::MAX
        } else if let Ok(free) = host_space::free() {
            free
        } else {
            return;
        };
        if free >= host_space::RESUME {
            self.told = None;
        }
        match vm.state() {
            State::Paused if free >= host_space::RESUME => {
                let _ = vm.set_paused(false);
            }
            State::Running if free < host_space::PAUSE => {
                let result = vm.set_paused(true);
                if self.told.replace(result.is_ok()) != Some(result.is_ok()) {
                    self.tell(result);
                }
            }
            _ => {}
        }
    }

    fn tell(&self, result: Result<(), String>) {
        let (text, what) = match result {
            Ok(()) => (host_space::paused(), "is paused"),
            Err(error) => (host_space::unpaused(&error), "is not paused"),
        };
        let title = format!("pinfold: {} {what}", self.name);
        process::diagnostic(&text);
        self.tasks
            .spawn(async move { host_space::notify(&text, &title).await });
    }
}

/// The watcher: owns the VM until the owner's stop or its own end, runs
/// its balloon controller on the memory stream's samples, and pauses it
/// while the host is nearly out of disk space.
fn watch_vm(
    vm: Vm,
    memory_mib: u64,
    mut space: SpaceGuard,
    booted: oneshot::Sender<UnixStream>,
    ended: watch::Sender<Option<String>>,
    requests: mpsc::Receiver<Request>,
) {
    let mut vm = Some(vm);
    let mut booted = Some(booted);
    let mut heartbeat = None::<(UnixStream, FrameReader, FrameWriter)>;
    let mut controller = Controller::new(memory_mib);
    // The stop's outcome when the watcher stopped the VM itself.
    let mut stopped: Option<io::Result<()>> = None;
    let end = |detail: &str| {
        ended.send_if_modified(|ended| {
            ended.get_or_insert_with(|| detail.to_string());
            true
        });
    };
    loop {
        let request = match requests.try_recv() {
            Ok(request) => Some(request),
            Err(mpsc::TryRecvError::Empty) => None,
            // The owner is gone: its VM ends with it.
            Err(mpsc::TryRecvError::Disconnected) => Some(Request::Stop(oneshot::channel().0)),
        };
        match request {
            Some(Request::Heartbeat(stream)) => {
                heartbeat = Some((stream, FrameReader::default(), FrameWriter::default()))
            }
            Some(Request::Stop(answer)) => {
                let result = match (vm.take(), stopped.take()) {
                    (Some(vm), _) => vm.stop().map(|()| None),
                    (None, Some(result)) => result.map(|()| ended.borrow().clone()),
                    (None, None) => Ok(None),
                };
                end("stopped");
                let _ = answer.send(result);
                return;
            }
            Some(Request::KeepAwake(sender)) => {
                space.keep_awake = true;
                space.awake = Some(sender);
            }
            None => {}
        }
        let Some(running) = vm.as_ref() else {
            space.awake = None;
            thread::sleep(HEARTBEAT_INTERVAL);
            continue;
        };
        // From ready, when box work can start.
        if heartbeat.is_some() {
            space.check(running);
        }
        let paused = running.state() == State::Paused;
        if !paused {
            space.awake = None;
        }
        let ending = match running.events().recv_timeout(HEARTBEAT_INTERVAL) {
            Ok(Event::Boot(stream)) => match booted.take() {
                Some(booted) => {
                    let _ = booted.send(stream);
                    None
                }
                None => Some(State::Running),
            },
            Ok(Event::Stopped(_)) => Some(running.state()),
            Ok(_) => None,
            Err(mpsc::RecvTimeoutError::Timeout) => None,
            Err(mpsc::RecvTimeoutError::Disconnected) => Some(State::Error),
        }
        .or_else(|| {
            // A paused guest reads no heartbeats.
            let (stream, reader, writer) = heartbeat.as_mut().filter(|_| !paused)?;
            let standing = beat(stream, reader, writer, |payload| {
                if let Some(target) =
                    controller.sample(payload, balloon::host_pressure(), Instant::now())
                {
                    running.set_balloon(target);
                }
            });
            (!standing).then(|| settle(running))
        });
        let Some(state) = ending else {
            continue;
        };
        heartbeat = None;
        end(match state {
            State::Stopped => "stopped",
            State::Running => "restarted",
            State::Error | State::Paused | State::Other => "error",
        });
        stopped = Some(match state {
            State::Stopped | State::Error => {
                vm = None;
                Ok(())
            }
            // Other is unresolved: stop it, and keep the claim if VZ never
            // confirms.
            State::Running | State::Paused | State::Other => {
                vm.take().expect("a running VM").stop()
            }
        });
    }
}

/// VZ's state after the memory stream ended, waiting up to SETTLE for a
/// passing state to settle.
fn settle(vm: &Vm) -> State {
    let deadline = Instant::now() + SETTLE;
    loop {
        let state = vm.state();
        if state != State::Other || Instant::now() >= deadline {
            return state;
        }
        thread::sleep(HEARTBEAT_INTERVAL);
    }
}

/// A relay's sockets: its client's, then its guest's once dialled.
type Relayed = Arc<Mutex<Vec<UnixStream>>>;

/// Relay each connection on the generation's vsock socket to a new
/// connection to the guest's exec service, until `stop`; then end the
/// relays still open and wait for them, so none outlives the VM.
fn serve_broker(listener: UnixListener, connector: &Connector, stop: Arc<AtomicBool>) {
    // Each relay's sockets, both shut at stop: a relay blocked writing to
    // a guest that stopped reading wakes only on its guest side.
    let mut clients = Vec::<(Relayed, thread::JoinHandle<()>)>::new();
    if listener.set_nonblocking(true).is_ok() {
        while !stop.load(Ordering::Acquire) {
            clients.retain(|(_, worker)| !worker.is_finished());
            let ready = pipe::wait_ready(
                Some(listener.as_fd()),
                nix::poll::PollFlags::POLLIN,
                Instant::now() + HEARTBEAT_INTERVAL,
                None,
                "box broker",
            );
            if ready.is_err() {
                continue;
            }
            // macOS has no accept4: close-on-exec is set after the accept.
            let accepted = {
                let _guard = crate::core::process::fork_guard();
                listener.accept()
            };
            let Ok((client, _)) = accepted else {
                // An error such as EMFILE would otherwise repeat at once.
                thread::sleep(HEARTBEAT_INTERVAL);
                continue;
            };
            let Ok(ending) = client.try_clone() else {
                continue;
            };
            let sockets = Arc::new(Mutex::new(vec![ending]));
            let (connector, stop, relayed) = (connector.clone(), stop.clone(), sockets.clone());
            if let Ok(worker) = thread::Builder::new()
                .name("box-broker-client".into())
                .spawn(move || broker_client(client, &connector, &stop, &relayed))
            {
                clients.push((sockets, worker));
            }
        }
    }
    for (sockets, worker) in clients {
        for socket in sockets
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .iter()
        {
            let _ = socket.shutdown(Shutdown::Both);
        }
        let _ = worker.join();
    }
}

/// Tell a client that its box is paused, and hold it until the box resumes.
fn wait_while_paused(
    client: &UnixStream,
    connector: &Connector,
    stop: &AtomicBool,
) -> io::Result<()> {
    if connector.state() != State::Paused {
        return Ok(());
    }
    write_frame(&mut &*client, PAUSED, host_space::paused().as_bytes())?;
    let mut paused = true;
    while paused {
        // Read before the poll, so a client that left before the resume is
        // seen to have.
        paused = connector.state() == State::Paused;
        let hung_up = pipe::wait_ready(
            Some(client.as_fd()),
            nix::poll::PollFlags::POLLHUP,
            Instant::now() + HEARTBEAT_INTERVAL,
            Some(stop),
            "box broker",
        );
        match hung_up {
            Err(error) if error.kind() == io::ErrorKind::TimedOut => {}
            Err(error) => return Err(error),
            Ok(()) => return Err(io::ErrorKind::ConnectionAborted.into()),
        }
    }
    Ok(())
}

fn broker_client(
    client: UnixStream,
    connector: &Connector,
    stop: &AtomicBool,
    sockets: &Mutex<Vec<UnixStream>>,
) {
    let setup = (|| -> io::Result<UnixStream> {
        // Released when the relay ends: VZ holds the connection until then.
        let (guest, _held) = loop {
            wait_while_paused(&client, connector, stop)?;
            let deadline = Instant::now() + BROKER_DEADLINE;
            match connector.connect(EXEC_PORT, || {
                pipe::remaining(deadline, Some(stop), "box broker").map(drop)
            }) {
                // Paused meanwhile, which fails a connection.
                Err(_) if connector.state() == State::Paused => {}
                connected => break connected?,
            }
        };
        sockets
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(guest.try_clone()?);
        // `accept()` on macOS inherits `O_NONBLOCK` from the nonblocking listener.
        client.set_nonblocking(false)?;
        guest.set_nonblocking(false)?;
        Ok(guest)
    })();
    match setup {
        Ok(guest) => relay(&client, &guest),
        Err(_) => {
            let _ = client.shutdown(Shutdown::Both);
        }
    }
}

/// Copy each way until the client or the guest ends, then close both. A
/// client that departs, killed or not, reaches the guest as a hangup on the
/// exec connection (Process supervision); the host never half-closes one
/// (Transport). The broker holds the VZ connection until the relay ends,
/// so only this shutdown ends it before the guest does. A failed write to the guest leaves the
/// guest's side to the other copy, which first relays what the guest sent
/// before it ended: its EXIT among it. A client's hangup is watched apart
/// from the copies: the copy up may block on a guest that stopped reading.
fn relay(client: &UnixStream, guest: &UnixStream) {
    let close = || {
        let _ = client.shutdown(Shutdown::Both);
        let _ = guest.shutdown(Shutdown::Both);
    };
    let done = AtomicBool::new(false);
    thread::scope(|scope| {
        let up = thread::Builder::new().spawn_scoped(scope, || {
            let mut bytes = [0; 64 << 10];
            loop {
                let count = match (&*client).read(&mut bytes) {
                    Ok(0) => break,
                    Ok(count) => count,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                };
                if (&*guest).write_all(&bytes[..count]).is_err() {
                    return;
                }
            }
            close();
        });
        let hangup = thread::Builder::new().spawn_scoped(scope, || {
            // macOS reports POLLHUP once the client's side closed, even
            // with its bytes still unread.
            while !done.load(Ordering::Acquire) {
                let deadline = Instant::now() + BROKER_DEADLINE;
                let hung_up = pipe::wait_ready(
                    Some(client.as_fd()),
                    nix::poll::PollFlags::POLLHUP,
                    deadline,
                    Some(&done),
                    "box broker",
                );
                if hung_up.is_ok() {
                    close();
                    return;
                }
            }
        });
        if up.is_ok() && hangup.is_ok() {
            let _ = io::copy(&mut &*guest, &mut &*client);
        }
        done.store(true, Ordering::Release);
        close();
    });
}
