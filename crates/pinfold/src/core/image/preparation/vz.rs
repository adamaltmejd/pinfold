//! A job VM on macOS: a VZ VM booted from the initramfs, in Apple's
//! sandboxed service. The formatter VM makes every disk it attaches. One
//! watcher thread owns the VM: it hands over the boot connection, fails
//! the job on a guest restart or an unrequested stop, and stops the VM
//! through VZ when asked, waiting for its stopped state.

use std::fs::File;
use std::io;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{self, RecvTimeoutError, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};

use nix::fcntl::FlockArg;
use tokio::sync::oneshot;

use super::catalog;
use super::job::input_geometry;
use crate::core::artifacts;
use crate::core::ownership::{self, Claim};
use crate::core::pipe::check_cancel;
use crate::core::proxy;
use crate::core::runtime::vz::{self, Config, Disk, Event, formatter};

/// The files that shape a converted root here, beside the shared ones.
pub(super) const SOURCES: &[&[u8]] = &[
    include_bytes!("vz.rs"),
    include_bytes!("../../runtime/vz/formatter.rs"),
    include_bytes!("../../runtime/vz/tar.rs"),
    include_bytes!("../../../init/unpack.rs"),
];
/// The guest's devices: a macOS VM has no init disk.
pub(super) const ROOT: &str = "vda";
pub(super) const ATTACHMENTS: [&str; 3] = ["vdb", "vdc", "vdd"];

const COMMAND_LINE: &str = "console=hvc0 reboot=k panic=1 -- init builder";
const MKFS: [&str; 4] = ["-q", "-F", "-m", "0"];
/// How often the watcher looks for a stop request.
const POLL: Duration = Duration::from_millis(50);
/// How long an orphan's VM may hold its images after its owner died.
const ORPHAN_WAIT: Duration = Duration::from_secs(5);

/// VZ's checks are in its start.
pub(super) fn preflight() -> io::Result<()> {
    Ok(())
}

/// Wait until no VM holds an image the claim `name` records. VZ's service
/// ends with its client, but holds an exclusive `flock` on each until it has.
pub(super) fn wait_orphan(name: &str) -> io::Result<()> {
    let Some(record) = ownership::record(name)? else {
        return Ok(());
    };
    let deadline = Instant::now() + ORPHAN_WAIT;
    for image in &record.images {
        loop {
            let file = match File::open(image) {
                Ok(file) => file,
                Err(error) if error.kind() == io::ErrorKind::NotFound => break,
                Err(error) => return Err(error),
            };
            if ownership::try_flock(file, FlockArg::LockSharedNonblock)?.is_some() {
                break;
            }
            if Instant::now() >= deadline || crate::core::process::is_cancelled() {
                return Err(io::Error::other("the orphan builder VM is still running"));
            }
            thread::sleep(Duration::from_millis(20));
        }
    }
    Ok(())
}

pub(super) struct Boot {
    kernel: PathBuf,
    root: PathBuf,
    initramfs: PathBuf,
}

impl Boot {
    pub(super) fn prepare(_state: &Path, cancel: &AtomicBool) -> io::Result<Self> {
        Ok(Self {
            kernel: artifacts::vmm(Some(cancel))?.kernel,
            root: artifacts::builder(Some(cancel))?,
            initramfs: artifacts::initramfs()?,
        })
    }
}

/// The build phase's proxy endpoint: VZ's listener for port 3128 hands
/// each connection to the proxy through it. Past the proxy's connection
/// cap of waiting connections, VZ's listener refuses more.
pub(super) struct Proxy(mpsc::SyncSender<UnixStream>);

pub(super) fn proxy(_generation: &str) -> io::Result<(proxy::Incoming, Proxy)> {
    let (sender, receiver) = mpsc::sync_channel(proxy::MAX_CONNECTIONS);
    Ok((proxy::Incoming::Handed(receiver), Proxy(sender)))
}

pub(super) fn claimed(_claim: &Claim) -> io::Result<()> {
    Ok(())
}

pub(super) fn released(_claim: &Claim) -> io::Result<()> {
    Ok(())
}

pub(super) struct Vm {
    boot: Option<oneshot::Receiver<UnixStream>>,
    failure: Option<oneshot::Receiver<io::Error>>,
    stop: mpsc::Sender<()>,
    watcher: thread::JoinHandle<io::Result<()>>,
}

impl Vm {
    pub(super) fn start(
        boot: &Boot,
        state: &Path,
        _generation: &str,
        proxy: Option<&Proxy>,
        drives: &[(PathBuf, bool)],
    ) -> io::Result<Self> {
        let disks: Vec<_> = [(boot.root.as_path(), false)]
            .into_iter()
            .chain(
                drives
                    .iter()
                    .map(|(path, writable)| (path.as_path(), *writable)),
            )
            .map(|(path, writable)| Disk { path, writable })
            .collect();
        let vm = vz::Vm::start(&Config {
            kernel: &boot.kernel,
            initramfs: &boot.initramfs,
            command_line: COMMAND_LINE,
            cpus: 2,
            memory_mib: 2560,
            disks: &disks,
            console: &state.join("console"),
            proxy: proxy.map(|proxy| &proxy.0),
        })?;
        let (booted, boot) = oneshot::channel();
        let (failed, failure) = oneshot::channel();
        let (stop, stopping) = mpsc::channel();
        let watcher = thread::Builder::new()
            .name("job-vm".into())
            .spawn(move || watch(vm, booted, failed, stopping))?;
        Ok(Self {
            boot: Some(boot),
            failure: Some(failure),
            stop,
            watcher,
        })
    }

    /// The guest's first boot connection.
    pub(super) async fn boot(&mut self) -> io::Result<UnixStream> {
        let boot = self.boot.as_mut().expect("one boot connection");
        let stream = tokio::select! {
            stream = boot => stream.map_err(|_| io::Error::other("the job VM ended before its boot")),
            error = failure(&mut self.failure) => Err(error),
        };
        self.boot = None;
        stream
    }

    /// A guest restart or a stop the owner did not request.
    pub(super) async fn failed(&mut self) -> io::Error {
        failure(&mut self.failure).await
    }

    /// What the job's reader calls after the terminal frame: stop the VM,
    /// which ends the connection.
    pub(super) fn ender(&self) -> impl Fn() + Send + 'static {
        let stop = self.stop.clone();
        move || {
            let _ = stop.send(());
        }
    }

    /// Stop the VM through VZ, unless it already was, and wait for VZ's
    /// stopped state.
    pub(super) async fn stop(self) -> io::Result<()> {
        let _ = self.stop.send(());
        let watcher = self.watcher;
        tokio::task::spawn_blocking(move || watcher.join())
            .await
            .map_err(io::Error::other)?
            .map_err(|_| io::Error::other("the job VM's watcher panicked"))?
    }
}

/// The watcher's failure, once; after none, never.
async fn failure(slot: &mut Option<oneshot::Receiver<io::Error>>) -> io::Error {
    if let Some(receiver) = slot {
        let failed = receiver.await;
        *slot = None;
        if let Ok(error) = failed {
            return error;
        }
    }
    std::future::pending().await
}

fn watch(
    vm: vz::Vm,
    booted: oneshot::Sender<UnixStream>,
    failed: oneshot::Sender<io::Error>,
    stopping: mpsc::Receiver<()>,
) -> io::Result<()> {
    let mut booted = Some(booted);
    let failure = loop {
        match stopping.try_recv() {
            Ok(()) | Err(TryRecvError::Disconnected) => break None,
            Err(TryRecvError::Empty) => {}
        }
        match vm.events().recv_timeout(POLL) {
            Ok(Event::Boot(stream)) => match booted.take() {
                Some(booted) => {
                    let _ = booted.send(stream);
                }
                None => break Some("the guest restarted".to_owned()),
            },
            Ok(Event::Stopped(detail)) => break Some(detail),
            Ok(_) | Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break Some("VZ's events ended".to_owned()),
        }
    };
    let stopped = vm.stop();
    let Some(detail) = failure else {
        return stopped;
    };
    let detail = format!("builder VM: {detail}");
    let _ = failed.send(io::Error::other(detail.clone()));
    // The join reports the failure too, whichever the job saw first.
    Err(match stopped {
        Ok(()) => io::Error::other(detail),
        Err(error) => io::Error::other(format!("{detail}; stopping it: {error}")),
    })
}

pub(super) fn empty_disk(path: &Path, bytes: u64, cancel: &AtomicBool) -> io::Result<()> {
    check_cancel(cancel)?;
    catalog::new_file(path)?.set_len(bytes)?;
    formatter::format(path, &MKFS, None, Some(cancel))
}

pub(super) fn input_disk(input: &Path, disk: &Path, cancel: &AtomicBool) -> io::Result<()> {
    let (kib, inodes) = input_geometry(input, cancel)?;
    catalog::new_file(disk)?.set_len(kib << 10)?;
    let inodes = inodes.to_string();
    let options = [&MKFS[..], &["-O", "^has_journal", "-N", &inodes]].concat();
    formatter::format(disk, &options, Some(input), Some(cancel))
}
