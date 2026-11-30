//! Virtualization.framework on macOS: one VM per box or job, run in Apple's
//! sandboxed Virtualization service and driven from one serial dispatch
//! queue. This is the one module that talks to VZ.
//!
//! VZ's callbacks run on the queue and reach the owner as [`Event`]s in
//! the queue's order. The service takes an exclusive `flock` on each image
//! it attaches writable and a shared one on each read-only image, for the
//! VM's life (Transport); pinfold holds no descriptor on them.

pub(crate) mod balloon;
pub(crate) mod boxes;
pub(crate) mod formatter;
pub(crate) mod initramfs;
pub(crate) mod tar;

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::io::{self, Write as _};
use std::os::fd::FromRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchRetained};
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::{AnyThread, DefinedClass, Message, define_class, msg_send};
use objc2_foundation::{NSArray, NSError, NSObject, NSObjectProtocol, NSString, NSURL};
use objc2_virtualization::{
    VZDiskImageCachingMode, VZDiskImageStorageDeviceAttachment, VZDiskImageSynchronizationMode,
    VZFileSerialPortAttachment, VZLinuxBootLoader, VZSharedDirectory, VZSingleDirectoryShare,
    VZVirtioBlockDeviceConfiguration, VZVirtioConsoleDeviceSerialPortConfiguration,
    VZVirtioEntropyDeviceConfiguration, VZVirtioFileSystemDeviceConfiguration,
    VZVirtioSocketConnection, VZVirtioSocketDevice, VZVirtioSocketDeviceConfiguration,
    VZVirtioSocketListener, VZVirtioSocketListenerDelegate, VZVirtioTraditionalMemoryBalloonDevice,
    VZVirtioTraditionalMemoryBalloonDeviceConfiguration, VZVirtualMachine,
    VZVirtualMachineConfiguration, VZVirtualMachineDelegate, VZVirtualMachineState,
};

use crate::core::proxy::Handoff;
use crate::init::{BOOT_PORT, PROXY_PORT};

/// VZ's limit on a VM's virtio devices, of every kind together. Its
/// validation misses it: a VM past it fails only at start, with an internal
/// error.
const VIRTIO_DEVICES: usize = 27;
/// The longest VZ's start may take to complete.
const START_TIMEOUT: Duration = Duration::from_secs(30);
/// The longest a requested stop may take to reach VZ's stopped state.
const STOP_TIMEOUT: Duration = Duration::from_secs(10);

/// One disk image, attached in VZ's cached caching mode
/// (apple/container#614) and full synchronization mode, so a guest flush
/// reaches stable storage.
pub(crate) struct Disk<'a> {
    pub path: &'a Path,
    pub writable: bool,
}

/// One VM, built as data. It has no network device.
pub(crate) struct Config<'a> {
    pub kernel: &'a Path,
    pub initramfs: &'a Path,
    /// The kernel command line. It never carries a secret.
    pub command_line: &'a str,
    pub cpus: usize,
    pub memory_mib: u64,
    /// In device order: the first is the guest's `vda`.
    pub disks: &'a [Disk<'a>],
    /// Where VZ writes the guest's console.
    pub console: &'a Path,
    /// Where guest connections to host port 3128 go; without it the port
    /// has no listener and resets them. A full channel refuses one.
    pub proxy: Option<&'a Handoff>,
    /// A box's memory balloon (Memory), at its full size.
    pub balloon: bool,
    /// Each virtio-fs device's tag, host directory and whether the guest
    /// may write it; VZ shares any other read-only.
    pub directories: &'a [(String, PathBuf, bool)],
}

/// VZ's state of a VM, as the owner classifies an end (Transport).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum State {
    Stopped,
    Error,
    Running,
    /// Starting, pausing, stopping or any other passing state.
    Other,
}

/// What VZ reports to the owner.
pub(crate) enum Event {
    /// VZ's start completion.
    Started(Result<(), String>),
    /// A guest connection to the boot port. A second one is a guest
    /// restart: an exited PID 1 panics the kernel, and VZ reboots the
    /// guest with no callback.
    Boot(UnixStream),
    /// The VM stopped without the owner's request.
    Stopped(String),
    /// The completion of the owner's stop.
    StopDone(Result<(), String>),
}

/// A running VM. The boot listener stays until [`Connector::close_boot`].
pub(crate) struct Vm {
    connector: Connector,
    sender: Sender<Event>,
    events: Receiver<Event>,
}

/// Opens connections to a VM's guest listeners, from any thread.
#[derive(Clone)]
pub(crate) struct Connector {
    queue: DispatchRetained<DispatchQueue>,
    machine: Arc<Mutex<OnQueue>>,
}

struct Machine {
    vm: Retained<VZVirtualMachine>,
    device: Retained<VZVirtioSocketDevice>,
    _listener: Retained<VZVirtioSocketListener>,
    _boot: Retained<BootListener>,
    _proxy: Option<(Retained<VZVirtioSocketListener>, Retained<ProxyListener>)>,
    _delegate: Retained<Delegate>,
    /// The connections the owner opened, each until its [`Held`] drops.
    /// Releasing a connection shuts its socket down, every duplicate's
    /// included.
    connections: RefCell<HashMap<u64, Retained<VZVirtioSocketConnection>>>,
    next: Cell<u64>,
}

impl Machine {
    fn hold(&self, connection: &VZVirtioSocketConnection) -> u64 {
        let key = self.next.get();
        self.next.set(key + 1);
        self.connections
            .borrow_mut()
            .insert(key, connection.retain());
        key
    }
}

/// A guest connection's VZ side, released when this drops.
pub(crate) struct Held {
    connector: Connector,
    key: Option<u64>,
}

impl Held {
    /// Hold the connection for the VM's life: the owner's own few.
    pub(crate) fn keep(mut self) {
        self.key = None;
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        let Some(key) = self.key else { return };
        let machine = Arc::clone(&self.connector.machine);
        // Async: the last holder may drop this on the VM's queue.
        self.connector.queue.exec_async(move || {
            let guard = machine.lock().unwrap_or_else(|error| error.into_inner());
            if let Some(machine) = guard.0.as_ref() {
                machine.connections.borrow_mut().remove(&key);
            }
        });
    }
}

/// The VZ objects. Only closures run on the VM's queue touch them.
struct OnQueue(Option<Machine>);

// SAFETY: every access is from a closure on the VM's serial queue, the one
// thread VZ allows for this VM.
unsafe impl Send for OnQueue {}

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "PinfoldVzBootListener"]
    #[ivars = Sender<Event>]
    struct BootListener;

    unsafe impl NSObjectProtocol for BootListener {}

    unsafe impl VZVirtioSocketListenerDelegate for BootListener {
        #[unsafe(method(listener:shouldAcceptNewConnection:fromSocketDevice:))]
        fn should_accept(
            &self,
            _listener: &VZVirtioSocketListener,
            connection: &VZVirtioSocketConnection,
            _device: &VZVirtioSocketDevice,
        ) -> bool {
            adopt(connection).is_some_and(|stream| self.ivars().send(Event::Boot(stream)).is_ok())
        }
    }
);

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "PinfoldVzProxyListener"]
    #[ivars = Handoff]
    struct ProxyListener;

    unsafe impl NSObjectProtocol for ProxyListener {}

    unsafe impl VZVirtioSocketListenerDelegate for ProxyListener {
        #[unsafe(method(listener:shouldAcceptNewConnection:fromSocketDevice:))]
        fn should_accept(
            &self,
            _listener: &VZVirtioSocketListener,
            connection: &VZVirtioSocketConnection,
            _device: &VZVirtioSocketDevice,
        ) -> bool {
            adopt(connection).is_some_and(|stream| self.ivars().hand(stream))
        }
    }
);

/// A stream on `connection`'s socket. The connection closes its own
/// descriptor when VZ releases it, so this takes a duplicate.
fn adopt(connection: &VZVirtioSocketConnection) -> Option<UnixStream> {
    // SAFETY: the descriptor is the connection's open socket.
    let fd =
        unsafe { nix::libc::fcntl(connection.fileDescriptor(), nix::libc::F_DUPFD_CLOEXEC, 0) };
    // SAFETY: `fd` is a new descriptor this process owns.
    (fd >= 0).then(|| unsafe { UnixStream::from_raw_fd(fd) })
}

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "PinfoldVzDelegate"]
    #[ivars = Sender<Event>]
    struct Delegate;

    unsafe impl NSObjectProtocol for Delegate {}

    unsafe impl VZVirtualMachineDelegate for Delegate {
        #[unsafe(method(guestDidStopVirtualMachine:))]
        fn guest_did_stop(&self, _vm: &VZVirtualMachine) {
            let _ = self.ivars().send(Event::Stopped("the guest stopped".into()));
        }

        #[unsafe(method(virtualMachine:didStopWithError:))]
        fn did_stop_with_error(&self, _vm: &VZVirtualMachine, error: &NSError) {
            let _ = self.ivars().send(Event::Stopped(described(error)));
        }
    }
);

impl BootListener {
    fn new(sender: Sender<Event>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(sender);
        // SAFETY: NSObject's init on a fresh allocation.
        unsafe { msg_send![super(this), init] }
    }
}

impl ProxyListener {
    fn new(handoff: Handoff) -> Retained<Self> {
        let this = Self::alloc().set_ivars(handoff);
        // SAFETY: NSObject's init on a fresh allocation.
        unsafe { msg_send![super(this), init] }
    }
}

impl Delegate {
    fn new(sender: Sender<Event>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(sender);
        // SAFETY: NSObject's init on a fresh allocation.
        unsafe { msg_send![super(this), init] }
    }
}

fn described(error: &NSError) -> String {
    error.localizedDescription().to_string()
}

fn url(path: &Path) -> Retained<NSURL> {
    NSURL::fileURLWithPath(&NSString::from_str(&path.to_string_lossy()))
}

impl Vm {
    /// Build and start the VM, listening on the boot port, and wait for
    /// VZ's start completion.
    pub(crate) fn start(config: &Config<'_>) -> io::Result<Self> {
        // The disks, virtio-fs devices, the console, vsock, entropy and
        // balloon devices.
        let devices = config.disks.len() + config.directories.len() + 3;
        if devices + usize::from(config.balloon) > VIRTIO_DEVICES {
            return Err(io::Error::other(format!(
                "a VM has at most {VIRTIO_DEVICES} virtio devices"
            )));
        }
        // A symlink could resolve into a share, which box work writes.
        for path in [config.kernel, config.initramfs]
            .into_iter()
            .chain(config.disks.iter().map(|disk| disk.path))
        {
            if std::fs::symlink_metadata(path)?.is_symlink() {
                return Err(io::Error::other(format!(
                    "VZ boots from {}, a symlink",
                    path.display()
                )));
            }
        }
        let queue = DispatchQueue::new("dev.pinfold.vm", None);
        let (sender, events) = mpsc::channel();
        let machine = Arc::new(Mutex::new(OnQueue(None)));
        let mut built = None;
        let (into, sending) = (&machine, sender.clone());
        let queue_ref = &queue;
        queue.exec_sync(|| built = Some(build(config, queue_ref, into, sending)));
        let vm = Self {
            connector: Connector { queue, machine },
            sender,
            events,
        };
        built.expect("the queue ran the build")?;
        let deadline = Instant::now() + START_TIMEOUT;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match vm.events.recv_timeout(remaining) {
                Ok(Event::Started(Ok(()))) => return Ok(vm),
                Ok(Event::Started(Err(error))) => {
                    return Err(io::Error::other(format!("VZ start: {error}")));
                }
                Ok(Event::Stopped(detail)) => {
                    return Err(io::Error::other(format!("VZ start: {detail}")));
                }
                Ok(_) => {}
                Err(_) => unconfirmed("VZ start timed out"),
            }
        }
    }

    pub(crate) fn events(&self) -> &Receiver<Event> {
        &self.events
    }

    /// Connect to the guest's listener on `port`, while `check`, the
    /// caller's deadline and cancellation, passes. VZ holds the connection
    /// for the VM's life.
    pub(crate) fn connect(
        &self,
        port: u32,
        check: impl Fn() -> io::Result<()>,
    ) -> io::Result<UnixStream> {
        let (stream, held) = self.connector.connect(port, check)?;
        held.keep();
        Ok(stream)
    }

    pub(crate) fn connector(&self) -> Connector {
        self.connector.clone()
    }

    /// VZ's state of the VM now.
    pub(crate) fn state(&self) -> State {
        let mut state = State::Other;
        self.connector.on_queue(|machine| {
            // SAFETY: on the VM's queue.
            state = match unsafe { machine.vm.state() } {
                VZVirtualMachineState::Stopped => State::Stopped,
                VZVirtualMachineState::Error => State::Error,
                VZVirtualMachineState::Running => State::Running,
                _ => State::Other,
            };
        });
        state
    }

    /// Set the balloon's target: the memory the guest may keep (Memory).
    pub(crate) fn set_balloon(&self, mib: u64) {
        self.connector.on_queue(|machine| {
            // SAFETY: on the VM's queue; a box's one balloon device is VZ's
            // traditional one.
            unsafe {
                if let Some(device) = machine.vm.memoryBalloonDevices().firstObject() {
                    let device: Retained<VZVirtioTraditionalMemoryBalloonDevice> =
                        Retained::cast_unchecked(device);
                    device.setTargetVirtualMachineMemorySize(mib << 20);
                }
            }
        });
    }

    /// [`Vm::stop`], where a guest restart or an unrequested stop fails it.
    pub(crate) fn stop_clean(self) -> io::Result<()> {
        match self.stop()? {
            None => Ok(()),
            Some(detail) => Err(io::Error::other(detail)),
        }
    }

    /// Stop the VM through VZ and wait for its stopped state. A VM
    /// already stopped, and VZ's error state, fail it. A confirmed stop
    /// returns what came first of a guest restart or an unrequested stop
    /// not yet taken from [`Vm::events`]. A stop it cannot confirm ends
    /// the process ([`unconfirmed`]).
    pub(crate) fn stop(self) -> io::Result<Option<String>> {
        let (machine, sender) = (Arc::clone(&self.connector.machine), self.sender.clone());
        self.connector.queue.exec_async(move || {
            let guard = machine.lock().unwrap_or_else(|error| error.into_inner());
            let vm = &guard.0.as_ref().expect("the VM is built").vm;
            // SAFETY: on the VM's queue.
            unsafe {
                if vm.state() == VZVirtualMachineState::Stopped {
                    let _ = sender.send(Event::StopDone(Err(
                        "the VM stopped before its stop was requested".into(),
                    )));
                } else if vm.canStop() {
                    let done = sender.clone();
                    let block = RcBlock::new(move |error: *mut NSError| {
                        // SAFETY: VZ passes a valid error or null.
                        let result = match error.as_ref() {
                            None => Ok(()),
                            Some(error) => Err(described(error)),
                        };
                        let _ = done.send(Event::StopDone(result));
                    });
                    vm.stopWithCompletionHandler(&block);
                } else {
                    let _ = sender.send(Event::StopDone(Err(format!(
                        "VZ cannot stop a VM in state {}",
                        vm.state().0
                    ))));
                }
            }
        });
        let deadline = Instant::now() + STOP_TIMEOUT;
        let mut unexpected = None;
        let mut note = |event| match event {
            Event::Boot(_) => {
                unexpected.get_or_insert_with(|| "the guest restarted".to_owned());
            }
            Event::Stopped(detail) => {
                unexpected.get_or_insert(detail);
            }
            Event::Started(_) | Event::StopDone(_) => {}
        };
        let done = loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match self.events.recv_timeout(remaining) {
                Ok(Event::StopDone(result)) => break result,
                Ok(event) => note(event),
                Err(_) => unconfirmed("VZ stop timed out"),
            }
        };
        let state = self.state();
        // VZ sends every event from the queue, so all that came before the
        // state check are in the channel now.
        while let Ok(event) = self.events.try_recv() {
            note(event);
        }
        match (done, state) {
            (Ok(()), State::Stopped) => Ok(unexpected),
            (Err(error), State::Stopped | State::Error) => {
                Err(io::Error::other(format!("VZ stop: {error}")))
            }
            (Err(error), _) => unconfirmed(&format!("VZ stop: {error}")),
            (Ok(()), other) => unconfirmed(&format!(
                "VZ reports the VM in state {other:?} after its stop"
            )),
        }
    }
}

/// A VZ start or stop pinfold cannot confirm leaves a VM that may still
/// hold its images. Ending the owner ends VZ's service with it, and its
/// claim stays for `clean` (Lifecycle), so no cleanup in this process can
/// retire a claim or unlink an image that VM still holds.
fn unconfirmed(what: &str) -> ! {
    // Not eprintln!: it panics on a closed stderr, and the exit must come.
    let _ = writeln!(
        io::stderr(),
        "pinfold: {what}; ending so the VM ends with this process"
    );
    std::process::exit(1)
}

impl Connector {
    /// Connect to the guest's listener on `port`, while `check`, the
    /// caller's deadline and cancellation, passes. The connection stays
    /// open until its [`Held`] drops.
    pub(crate) fn connect(
        &self,
        port: u32,
        check: impl Fn() -> io::Result<()>,
    ) -> io::Result<(UnixStream, Held)> {
        let (sender, connected) = mpsc::channel();
        // Taken when the caller gives up, so a later connection is not
        // held. Only VZ's side holds it strongly: a handler VZ drops
        // uncalled disconnects the caller.
        let answer = Arc::new(Mutex::new(Some(sender)));
        let waiting = Arc::downgrade(&answer);
        let (machine, connector) = (Arc::clone(&self.machine), self.clone());
        self.queue.exec_async(move || {
            let guard = machine.lock().unwrap_or_else(|error| error.into_inner());
            // A broker client may outlive the VM.
            let Some(device) = guard.0.as_ref().map(|machine| &machine.device) else {
                if let Some(sender) = answer.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                    let _ = sender.send(Err("the VM is gone".to_owned()));
                }
                return;
            };
            let held = Arc::clone(&machine);
            let block = RcBlock::new(
                move |connection: *mut VZVirtioSocketConnection, error: *mut NSError| {
                    let caller = answer.lock().unwrap_or_else(|error| error.into_inner());
                    // SAFETY: VZ passes a valid connection or a valid error.
                    let result = match unsafe { (connection.as_ref(), error.as_ref()) } {
                        // Unheld, the connection is released when this returns.
                        (Some(_), _) if caller.is_none() => return,
                        (Some(connection), _) => {
                            let stream = adopt(connection).ok_or_else(|| "dup failed".to_owned());
                            let key = held
                                .lock()
                                .unwrap_or_else(|error| error.into_inner())
                                .0
                                .as_ref()
                                .filter(|_| stream.is_ok())
                                .map(|machine| machine.hold(connection));
                            stream.map(|stream| {
                                (
                                    stream,
                                    Held {
                                        connector: connector.clone(),
                                        key,
                                    },
                                )
                            })
                        }
                        (None, Some(error)) => Err(described(error)),
                        (None, None) => Err("no connection".to_owned()),
                    };
                    if let Some(sender) = caller.as_ref() {
                        let _ = sender.send(result);
                    }
                },
            );
            // SAFETY: on the VM's queue.
            unsafe { device.connectToPort_completionHandler(port, &block) };
        });
        loop {
            match connected.recv_timeout(Duration::from_millis(50)) {
                Ok(result) => {
                    return result.map_err(|error| {
                        io::Error::other(format!("VZ connect to port {port}: {error}"))
                    });
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if let Err(error) = check() {
                        if let Some(answer) = waiting.upgrade() {
                            answer.lock().unwrap_or_else(|e| e.into_inner()).take();
                        }
                        // A connection that came first is released.
                        drop(connected.try_recv());
                        return Err(error);
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(io::Error::other(format!(
                        "VZ connect to port {port}: no answer"
                    )));
                }
            }
        }
    }

    /// Stop listening for the guest's boot connection: a box's ends at
    /// ready (Transport).
    pub(crate) fn close_boot(&self) {
        self.on_queue(|machine| {
            // SAFETY: on the VM's queue.
            unsafe { machine.device.removeSocketListenerForPort(BOOT_PORT) };
        });
    }

    /// Run `work` on the VM's queue with its objects, unless they are
    /// released, and wait for it.
    fn on_queue(&self, work: impl FnOnce(&Machine) + Send) {
        let machine = &self.machine;
        self.queue.exec_sync(|| {
            let guard = machine.lock().unwrap_or_else(|error| error.into_inner());
            if let Some(machine) = guard.0.as_ref() {
                work(machine);
            }
        });
    }
}

impl Drop for Vm {
    /// VZ's objects are released on their queue.
    fn drop(&mut self) {
        let machine = &self.connector.machine;
        self.connector.queue.exec_sync(|| {
            let taken = machine
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .0
                .take();
            drop(taken);
        });
    }
}

/// Make the VM on `queue`, which this runs on, and start it.
fn build(
    config: &Config<'_>,
    queue: &DispatchQueue,
    into: &Mutex<OnQueue>,
    sender: Sender<Event>,
) -> io::Result<()> {
    let error = |what: &str, error: Retained<NSError>| {
        io::Error::other(format!("VZ {what}: {}", described(&error)))
    };
    // SAFETY: the configuration is built and the VM made, set up and
    // started on its own queue; every object outlives its use.
    unsafe {
        if !VZVirtualMachine::isSupported() {
            return Err(io::Error::other("VZ is not supported on this Mac"));
        }
        let boot =
            VZLinuxBootLoader::initWithKernelURL(VZLinuxBootLoader::alloc(), &url(config.kernel));
        boot.setInitialRamdiskURL(Some(&url(config.initramfs)));
        boot.setCommandLine(&NSString::from_str(config.command_line));
        let configuration = VZVirtualMachineConfiguration::new();
        configuration.setBootLoader(Some(&boot));
        configuration.setCPUCount(config.cpus);
        configuration.setMemorySize(config.memory_mib << 20);

        let console = VZFileSerialPortAttachment::initWithURL_append_error(
            VZFileSerialPortAttachment::alloc(),
            &url(config.console),
            false,
        )
        .map_err(|e| error("console", e))?;
        let port = VZVirtioConsoleDeviceSerialPortConfiguration::new();
        port.setAttachment(Some(&console));
        configuration.setSerialPorts(&NSArray::from_retained_slice(&[Retained::into_super(port)]));

        let mut disks = Vec::new();
        for disk in config.disks {
            let attachment =
                VZDiskImageStorageDeviceAttachment::initWithURL_readOnly_cachingMode_synchronizationMode_error(
                    VZDiskImageStorageDeviceAttachment::alloc(),
                    &url(disk.path),
                    !disk.writable,
                    VZDiskImageCachingMode::Cached,
                    VZDiskImageSynchronizationMode::Full,
                )
                .map_err(|e| error(&format!("disk {}", disk.path.display()), e))?;
            disks.push(Retained::into_super(
                VZVirtioBlockDeviceConfiguration::initWithAttachment(
                    VZVirtioBlockDeviceConfiguration::alloc(),
                    &attachment,
                ),
            ));
        }
        configuration.setStorageDevices(&NSArray::from_retained_slice(&disks));
        let mut directories = Vec::new();
        for (tag, path, writable) in config.directories {
            let tag = NSString::from_str(tag);
            VZVirtioFileSystemDeviceConfiguration::validateTag_error(&tag)
                .map_err(|e| error(&format!("tag {tag}"), e))?;
            let shared = VZSharedDirectory::initWithURL_readOnly(
                VZSharedDirectory::alloc(),
                &url(path),
                !writable,
            );
            let share =
                VZSingleDirectoryShare::initWithDirectory(VZSingleDirectoryShare::alloc(), &shared);
            let device = VZVirtioFileSystemDeviceConfiguration::initWithTag(
                VZVirtioFileSystemDeviceConfiguration::alloc(),
                &tag,
            );
            device.setShare(Some(&share));
            directories.push(Retained::into_super(device));
        }
        configuration.setDirectorySharingDevices(&NSArray::from_retained_slice(&directories));
        configuration.setSocketDevices(&NSArray::from_retained_slice(&[Retained::into_super(
            VZVirtioSocketDeviceConfiguration::new(),
        )]));
        // Without it the guest's first getrandom, mkfs.ext4's UUID among
        // them, waits seconds for the kernel's own entropy.
        configuration.setEntropyDevices(&NSArray::from_retained_slice(&[Retained::into_super(
            VZVirtioEntropyDeviceConfiguration::new(),
        )]));
        // At its full size until the owner sets a target, so the guest
        // keeps all of `memory`.
        if config.balloon {
            configuration.setMemoryBalloonDevices(&NSArray::from_retained_slice(&[
                Retained::into_super(VZVirtioTraditionalMemoryBalloonDeviceConfiguration::new()),
            ]));
        }
        configuration
            .validateWithError()
            .map_err(|e| error("configuration", e))?;

        let vm = VZVirtualMachine::initWithConfiguration_queue(
            VZVirtualMachine::alloc(),
            &configuration,
            queue,
        );
        let delegate = Delegate::new(sender.clone());
        vm.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
        let device: Retained<VZVirtioSocketDevice> =
            Retained::cast_unchecked(vm.socketDevices().objectAtIndex(0));
        let boot_listener = BootListener::new(sender.clone());
        let listener = VZVirtioSocketListener::new();
        listener.setDelegate(Some(ProtocolObject::from_ref(&*boot_listener)));
        device.setSocketListener_forPort(&listener, BOOT_PORT);
        let proxy = config.proxy.map(|handoff| {
            let proxy = ProxyListener::new(handoff.clone());
            let listener = VZVirtioSocketListener::new();
            listener.setDelegate(Some(ProtocolObject::from_ref(&*proxy)));
            device.setSocketListener_forPort(&listener, PROXY_PORT);
            (listener, proxy)
        });

        let block = RcBlock::new(move |error: *mut NSError| {
            // SAFETY: VZ passes a valid error or null.
            let result = match error.as_ref() {
                None => Ok(()),
                Some(error) => Err(described(error)),
            };
            let _ = sender.send(Event::Started(result));
        });
        vm.startWithCompletionHandler(&block);
        into.lock().unwrap_or_else(|error| error.into_inner()).0 = Some(Machine {
            vm,
            device,
            _listener: listener,
            _boot: boot_listener,
            _proxy: proxy,
            _delegate: delegate,
            connections: RefCell::default(),
            next: Cell::default(),
        });
    }
    Ok(())
}
