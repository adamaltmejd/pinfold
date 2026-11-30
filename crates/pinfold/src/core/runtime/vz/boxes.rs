//! A box on macOS: one VZ VM booted from the initramfs with the catalog
//! root, driven by its `box up` (Transport). A watcher thread owns the VM:
//! it hands over the boot connection, writes the memory stream, and
//! classifies an end the owner did not ask for. A broker on the
//! generation's vsock socket relays other processes' exec connections.

use std::collections::BTreeMap;
use std::ffi::{CString, OsString};
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::fd::AsFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use tokio::sync::{oneshot, watch};

use super::balloon::{self, Controller, Sample};
use super::{Config, Connector, Disk, Event, State, Vm, formatter};
use crate::core::disk::{Directory, Fill, Seeding};
use crate::core::image::preparation;
use crate::core::ownership;
use crate::core::plan::{Plan, Values};
use crate::core::runtime::boot::{self, Boot, Drives};
use crate::core::runtime::sockets::Sockets;
use crate::core::runtime::vsock::{self, Dial};
use crate::core::runtime::{Runtime, create_disk_image, disk_mkfs_options, running, tmp_image};
use crate::core::{artifacts, pipe, proxy};
use crate::init::exec_wire::{FrameReader, read_frame, write_frame};
use crate::init::{CONTROL_PORT, EXEC_PORT, HEARTBEAT};

/// `psi=1`: the guest reports pressure for the memory controller (Memory).
const COMMAND_LINE: &str = "console=hvc0 reboot=k panic=1 psi=1 -- init boot";
/// The memory stream's interval: the owner writes at least this often.
const HEARTBEAT_INTERVAL: Duration = Duration::from_millis(100);
/// How long an end in a passing VZ state may take to settle.
const SETTLE: Duration = Duration::from_secs(10);
/// How long a dead owner's VM may take to lock its images or end:
/// launchd ends an orphaned Virtualization service by then.
const ORPHAN_WAIT: Duration = Duration::from_secs(5);
/// A broker client's deadline for its request and the guest's connection;
/// also the memory stream's for its handshake.
const BROKER_DEADLINE: Duration = Duration::from_secs(10);

/// VZ, driven by pinfold itself.
pub struct Vz;

impl Runtime for Vz {
    fn preflight(&self) -> io::Result<()> {
        let mut missing = Vec::new();
        match macos_major() {
            Ok(major) if major >= 26 => {}
            Ok(major) => missing.push(format!("macos: macOS {major} is older than 26")),
            Err(error) => missing.push(format!("macos: {error}")),
        }
        match entitled() {
            Ok(true) => {}
            Ok(false) => missing.push(
                "entitlement: pinfold is not signed with com.apple.security.virtualization"
                    .to_string(),
            ),
            Err(error) => missing.push(format!("entitlement: {error}")),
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

    // A dead owner's VM may not hold its image locks yet, so retirement
    // first waits until ORPHAN_WAIT has passed since this process first
    // saw the claim's owner dead (Lifecycle). A claim this process made is
    // its own, and its VMs it saw end.
    fn down(&self, name: &str) -> io::Result<()> {
        static SEEN: Mutex<BTreeMap<String, Instant>> = Mutex::new(BTreeMap::new());
        let Some(record) = ownership::record(name)? else {
            return Ok(());
        };
        if !ownership::claimed_here(&record.generation) {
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
        }
        if running(&record)? == Some(true) {
            return Err(io::Error::other("a VM still holds the box's images"));
        }
        Ok(())
    }

    fn create_disk(&self, name: &str, bytes: u64) -> io::Result<()> {
        create_disk_image(name, bytes, |path| {
            formatter::format(path, &disk_mkfs_options(), None, None)
        })
    }

    fn describe(&self) -> &'static str {
        "Virtualization.framework (one VM per box, pinned guest kernel)"
    }

    fn version(&self) -> io::Result<String> {
        sysctl_string(c"kern.osproductversion")
    }
}

fn sysctl_string(name: &std::ffi::CStr) -> io::Result<String> {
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
    let version = sysctl_string(c"kern.osproductversion")?;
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
fn entitled() -> io::Result<bool> {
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
        return Ok(false);
    }
    let length = u32::from_be_bytes(blob[4..8].try_into().expect("four bytes")) as usize;
    let xml = String::from_utf8_lossy(&blob[8..length.clamp(8, blob.len())]);
    let compact: String = xml.split_whitespace().collect();
    Ok(compact.contains("<key>com.apple.security.virtualization</key><true/>"))
}

/// Whether `path`, or its nearest existing ancestor, is on APFS.
fn on_apfs(path: &Path) -> io::Result<bool> {
    let existing = path
        .ancestors()
        .find(|ancestor| ancestor.exists())
        .unwrap_or(Path::new("/"));
    let path = CString::new(existing.as_os_str().as_bytes())?;
    // SAFETY: zeroed is a valid statfs; the call fills it.
    let mut stat: nix::libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: a valid path and a valid statfs.
    if unsafe { nix::libc::statfs(path.as_ptr(), &mut stat) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the kernel fills the name NUL-terminated.
    let kind = unsafe { std::ffi::CStr::from_ptr(stat.f_fstypename.as_ptr()) };
    Ok(kind.to_bytes() == b"apfs")
}

/// A box's proxy endpoint: VZ's listener for port 3128 hands each
/// connection to the proxy through it.
#[derive(Clone)]
pub struct Proxy(proxy::Handoff);

pub fn proxy(_sockets: &Sockets) -> io::Result<(proxy::Incoming, Proxy)> {
    let (incoming, handoff) = proxy::handoff();
    Ok((incoming, Proxy(handoff)))
}

/// What [`prepare`] made for one start.
pub struct Prepared {
    state_dir: PathBuf,
    sockets: Sockets,
    kernel: PathBuf,
    initramfs: PathBuf,
    root_disk: PathBuf,
    tmp: PathBuf,
    image_env: Vec<(OsString, OsString)>,
    /// The generated mounts' guest paths, attached after the disks' fills.
    generated: Vec<PathBuf>,
}

/// Install the kernel and initramfs, find the root of `image_id` and make
/// the `/tmp` image in the state directory. Mounts need nothing here: each
/// is its host directory as a virtio-fs device.
pub fn prepare(
    _plan: &Plan,
    state_dir: &Path,
    sockets: &Sockets,
    image_id: &str,
    cancel: &AtomicBool,
    generated: &[PathBuf],
) -> io::Result<Prepared> {
    sockets.validate()?;
    let kernel = artifacts::vmm(Some(cancel))?.kernel;
    let initramfs = artifacts::initramfs()?;
    pipe::check_cancel(cancel)?;
    let (root_disk, image_env) = preparation::catalog::root(image_id)?;
    pipe::check_cancel(cancel)?;
    let tmp = tmp_image(state_dir);
    formatter::tmp_image(&tmp, Some(cancel))?;
    Ok(Prepared {
        state_dir: state_dir.to_path_buf(),
        sockets: sockets.clone(),
        kernel,
        initramfs,
        root_disk,
        tmp,
        generated: generated.to_vec(),
        image_env: image_env
            .into_iter()
            .map(|(key, value)| (key.into(), value.into()))
            .collect(),
    })
}

/// The guest's listeners, reached through VZ. The owner's own
/// connections are held for the VM's life.
struct Guest(Connector);

impl Dial for Guest {
    fn dial(
        &self,
        port: u32,
        deadline: Instant,
        cancel: Option<&AtomicBool>,
        operation: &str,
    ) -> io::Result<UnixStream> {
        let (stream, held) = self.0.connect(port, || {
            pipe::remaining(deadline, cancel, operation).map(drop)
        })?;
        held.keep();
        stream.set_nonblocking(true)?;
        Ok(stream)
    }
}

/// What the owner asks of the watcher.
enum Request {
    /// The memory stream, once ready.
    Heartbeat(UnixStream),
    /// Answer once the memory stream stood with no VZ event pending, or
    /// after the VM's end.
    Check(oneshot::Sender<()>),
    /// Stop the VM, unless it already ended, and answer once VZ reports it
    /// stopped.
    Stop(oneshot::Sender<io::Result<()>>),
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
    broker: Option<(Arc<AtomicBool>, thread::JoinHandle<()>)>,
}

impl Box {
    /// Start the VM in VZ, its watcher and the exec broker. The guest dials
    /// the boot listener; [`Box::ready`] answers it.
    pub fn up(
        prepared: Prepared,
        plan: &Plan,
        values: &Values,
        proxy: Option<&Proxy>,
        fills: &[Fill],
        seeding: Option<&Seeding>,
        directories: &[Directory],
    ) -> io::Result<Box> {
        // vda is the root disk, then the box's disks and the `/tmp` image.
        let drives = Drives::new(plan, None, &prepared.generated, &prepared.tmp, 0)?;
        let boot = Boot::new(
            plan,
            values,
            prepared.image_env,
            proxy.is_some(),
            &drives,
            fills,
            seeding,
            directories,
        )?;
        let disks: Vec<_> = [(prepared.root_disk.as_path(), false)]
            .into_iter()
            .chain(
                drives
                    .images
                    .iter()
                    .map(|(path, writable)| (path.as_path(), *writable)),
            )
            .map(|(path, writable)| Disk { path, writable })
            .collect();
        let listener = prepared.sockets.bind_vsock()?;
        let memory_mib = boot::memory_mib(plan.memory.as_deref());
        let vm = Vm::start(&Config {
            kernel: &prepared.kernel,
            initramfs: &prepared.initramfs,
            command_line: COMMAND_LINE,
            cpus: plan.cpus.map_or(boot::DEFAULT_VCPUS, |cpus| cpus as usize),
            memory_mib,
            disks: &disks,
            console: &prepared.state_dir.join("console"),
            proxy: proxy.map(|proxy| &proxy.0),
            balloon: true,
            directories: &drives.directories,
        })?;
        let connector = vm.connector();
        let (booted, boot_stream) = oneshot::channel();
        let (ended, ended_receiver) = watch::channel(None);
        let (requests, received) = mpsc::channel();
        thread::Builder::new()
            .name("box-vm".into())
            .spawn(move || watch_vm(vm, memory_mib, booted, ended, received))?;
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
            broker: Some((stop, broker)),
        })
    }

    /// Answer the guest's boot: BOOT, the fills' streams, then READY or
    /// FAILED; then the box's environment over the exec port and the
    /// memory stream over PID 1's. The boot listener closes at ready.
    pub async fn ready(&mut self) -> Result<(), String> {
        let (booted, boot) = self.booted.take().ok_or("the box already booted")?;
        let stream = tokio::select! {
            stream = booted => stream.map_err(|_| "box exited before ready".to_string())?,
            detail = self.ended.wait_for(Option::is_some) => {
                let detail = detail.map(|detail| detail.clone()).unwrap_or_default();
                return Err(format!("box exited before ready: {}", detail.unwrap_or_default()));
            },
        };
        let guest = Guest(self.connector.clone());
        let cancel = self.boot_cancel.clone();
        self.handshake = Some(tokio::task::spawn_blocking(move || {
            boot.run(stream, &guest, &cancel)?;
            memory_stream(&guest, &cancel)
        }));
        let joined = tokio::select! {
            joined = self.handshake.as_mut().expect("retained BOOT worker") => Some(joined),
            _ = self.ended.wait_for(Option::is_some) => None,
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
        if let Some(detail) = self.check().await {
            return Err(format!("box exited before ready: {detail}"));
        }
        self.connector.close_boot();
        Ok(())
    }

    pub fn exited(&mut self) -> io::Result<bool> {
        Ok(self.ended.borrow().is_some())
    }

    /// Whether the VM ended, asked of the watcher now: the final
    /// admission's check.
    pub async fn exited_now(&mut self) -> io::Result<bool> {
        Ok(self.check().await.is_some())
    }

    /// The `exited` detail once the watcher drained VZ's pending events
    /// and beat the memory stream, or `None` while the VM runs.
    async fn check(&self) -> Option<String> {
        let gone = || Some("the box's watcher ended".to_string());
        let (answer, answered) = oneshot::channel();
        if self.requests.send(Request::Check(answer)).is_err() {
            return gone();
        }
        let answered = answered.await;
        let ended = self.ended.borrow().clone();
        match answered {
            Ok(()) => ended,
            Err(_) => ended.or_else(gone),
        }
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

    /// Stop a start that ended before ready, as [`Box::down`].
    pub async fn abort(mut self, name: &str) -> (io::Result<bool>, io::Result<String>) {
        let clean = self.down(name).await;
        (clean, self.wait().await)
    }

    /// Unmount the box's disks through PID 1, end the broker's relays,
    /// then stop the VM through VZ. True when the guest synced and
    /// unmounted them. An error leaves the VM's state unconfirmed, so the
    /// caller keeps the claim. The watcher classifies an end until the
    /// stop: the memory stream outlives the unmount.
    pub async fn down(&mut self, _name: &str) -> io::Result<bool> {
        let worker = self.cancel_boot().await;
        let clean = if self.ended.borrow().is_some() {
            false
        } else {
            let guest = Guest(self.connector.clone());
            matches!(
                tokio::task::spawn_blocking(move || vsock::unmount(&guest)).await,
                Ok(Ok(()))
            )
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
        stopped.and(worker).map(|()| clean)
    }
}

/// Open the memory stream: a HEARTBEAT request PID 1 answers, then sends
/// samples on, and reads and discards what follows (Memory). PID 1
/// outlives the unmount, so only a guest restart or a VM end ends the
/// stream.
fn memory_stream(guest: &Guest, cancel: &AtomicBool) -> io::Result<UnixStream> {
    let deadline = Instant::now() + BROKER_DEADLINE;
    let mut stream = guest.dial(CONTROL_PORT, deadline, Some(cancel), "memory stream")?;
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(BROKER_DEADLINE))?;
    write_frame(&mut stream, HEARTBEAT, &[])?;
    match read_frame(&mut stream)? {
        (HEARTBEAT, _) => {}
        (kind, _) => {
            return Err(io::Error::other(format!(
                "the box answered the memory stream with frame {kind}"
            )));
        }
    }
    stream.set_nonblocking(true)?;
    Ok(stream)
}

/// Whether the memory stream still stands: one heartbeat written, and no
/// end read. A full buffer is a busy guest, not an end. A sample read goes
/// to `sampled`: at most one per beat, so the guest cannot hold the
/// watcher.
fn beat(stream: &mut UnixStream, reader: &mut FrameReader, mut sampled: impl FnMut(&[u8])) -> bool {
    match stream.write(&[0]) {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
        Err(_) => return false,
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

/// The watcher: owns the VM until the owner's stop or its own end, and
/// runs its balloon controller on the memory stream's samples.
fn watch_vm(
    vm: Vm,
    memory_mib: u64,
    booted: oneshot::Sender<UnixStream>,
    ended: watch::Sender<Option<String>>,
    requests: mpsc::Receiver<Request>,
) {
    let mut vm = Some(vm);
    let mut booted = Some(booted);
    let mut heartbeat = None::<(UnixStream, FrameReader)>;
    let mut controller = Controller::new(memory_mib);
    let mut checked = None::<oneshot::Sender<()>>;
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
            Some(Request::Heartbeat(stream)) => heartbeat = Some((stream, FrameReader::default())),
            Some(Request::Check(answer)) => checked = Some(answer),
            Some(Request::Stop(answer)) => {
                let result = match (vm.take(), stopped.take()) {
                    (Some(vm), _) => vm.stop().map(drop),
                    (None, Some(result)) => result,
                    (None, None) => Ok(()),
                };
                end("stopped");
                let _ = answer.send(result);
                return;
            }
            None => {}
        }
        let Some(running) = vm.as_ref() else {
            checked.take();
            thread::sleep(HEARTBEAT_INTERVAL);
            continue;
        };
        // A check drains VZ's pending events, beating the stream after
        // each, before it answers.
        let wait = match checked {
            Some(_) => Duration::ZERO,
            None => HEARTBEAT_INTERVAL,
        };
        let mut drained = false;
        let ending = match running.events().recv_timeout(wait) {
            Ok(Event::Boot(stream)) => match booted.take() {
                Some(booted) => {
                    let _ = booted.send(stream);
                    None
                }
                None => Some(State::Running),
            },
            Ok(Event::Stopped(_)) => Some(running.state()),
            Ok(_) => None,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                drained = true;
                None
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => Some(State::Error),
        }
        .or_else(|| {
            let (stream, reader) = heartbeat.as_mut()?;
            let standing = beat(stream, reader, |payload| {
                if let Some(sample) = Sample::decode(payload)
                    && let Some(target) =
                        controller.sample(&sample, balloon::host_pressure(), Instant::now())
                {
                    running.set_balloon(target);
                }
            });
            (!standing).then(|| settle(running))
        });
        let Some(state) = ending else {
            if drained && let Some(answer) = checked.take() {
                let _ = answer.send(());
            }
            continue;
        };
        heartbeat = None;
        match state {
            State::Stopped | State::Error => {
                end(if state == State::Stopped {
                    "stopped"
                } else {
                    "error"
                });
                vm = None;
                stopped = Some(Ok(()));
            }
            State::Running => {
                end("restarted");
                stopped = Some(vm.take().expect("a running VM").stop().map(drop));
            }
            // Unresolved: stop it, and keep the claim if VZ never confirms.
            State::Other => {
                end("error");
                stopped = Some(vm.take().expect("a running VM").stop().map(drop));
            }
        }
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

/// Relay each `CONNECT 1024` on the generation's vsock socket to a new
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
                continue;
            };
            let Ok(ending) = client.try_clone() else {
                continue;
            };
            let sockets = Arc::new(Mutex::new(vec![ending]));
            let (connector, stop, relayed) = (connector.clone(), stop.clone(), sockets.clone());
            if let Ok(worker) = thread::Builder::new()
                .name("box-broker-client".into())
                .spawn(move || {
                    let _ = broker_client(client, &connector, &stop, &relayed);
                })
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

fn broker_client(
    mut client: UnixStream,
    connector: &Connector,
    stop: &AtomicBool,
    sockets: &Mutex<Vec<UnixStream>>,
) -> io::Result<()> {
    let deadline = Instant::now() + BROKER_DEADLINE;
    client.set_nonblocking(true)?;
    let mut line = Vec::new();
    let mut byte = [0];
    while line.len() < 64 {
        match pipe::read(&mut client, &mut byte, deadline, Some(stop), "box broker")? {
            0 => break,
            _ if byte[0] == b'\n' => break,
            _ => line.push(byte[0]),
        }
    }
    // Only exec: unmount and the boot are the owner's.
    if line != format!("CONNECT {EXEC_PORT}").as_bytes() {
        return Err(io::Error::other("the broker serves only exec"));
    }
    // Released when the relay ends: VZ holds the connection until then.
    let (guest, _held) = connector.connect(EXEC_PORT, || {
        pipe::remaining(deadline, Some(stop), "box broker").map(drop)
    })?;
    let set_up = (|| {
        sockets
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(guest.try_clone()?);
        // Firecracker's answer, so both clients read it alike.
        pipe::write_all(
            &mut client,
            format!("OK {EXEC_PORT}\n").as_bytes(),
            deadline,
            Some(stop),
            "box broker",
        )?;
        client.set_nonblocking(false)?;
        guest.set_nonblocking(false)
    })();
    set_up?;
    relay(&client, &guest);
    Ok(())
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
