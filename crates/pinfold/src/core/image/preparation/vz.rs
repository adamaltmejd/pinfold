//! A job VM on macOS: a VZ VM booted from the initramfs, in Apple's
//! sandboxed service. The formatter VM makes every disk it attaches. One
//! watcher thread owns the VM: it hands over the boot connection, fails
//! the job on a guest restart or an unrequested stop, and stops the VM
//! through VZ when asked, waiting for its stopped state.

use std::io;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{self, RecvTimeoutError, TryRecvError};
use std::thread;
use std::time::Duration;

use tokio::sync::oneshot;

use crate::core::artifacts;
use crate::core::runtime::{
    self,
    sockets::Sockets,
    vz::{self, Config, Event, formatter},
};

/// The files that shape a converted root here, beside the shared ones.
pub(super) const SOURCES: &[&[u8]] = &[
    include_bytes!("vz.rs"),
    include_bytes!("../../runtime/vz/formatter.rs"),
    include_bytes!("../../disk.rs"),
    include_bytes!("../../../init/formatter.rs"),
    include_bytes!("../../../init/pid1.rs"),
];
/// The guest's devices: a macOS VM has no init disk.
pub(super) const ROOT: &str = "vda";
pub(super) const ATTACHMENTS: [&str; 3] = ["vdb", "vdc", "vdd"];

const COMMAND_LINE: &str = "console=hvc0 reboot=k panic=1 -- init builder";
/// How often the watcher looks for a stop request.
const POLL: Duration = Duration::from_millis(50);

#[derive(Clone)]
pub(super) struct Boot {
    kernel: PathBuf,
    root: PathBuf,
    initramfs: PathBuf,
    template: PathBuf,
}

impl Boot {
    pub(super) fn prepare(state: &Path, cancel: &AtomicBool) -> io::Result<Self> {
        let cache = state.parent().unwrap_or(state);
        Ok(Self {
            kernel: artifacts::vmm(Some(cancel))?.kernel,
            root: artifacts::builder(Some(cancel))?,
            initramfs: artifacts::initramfs()?,
            template: cache.join("work-template.ext4"),
        })
    }

    fn artifacts(&self) -> formatter::Artifacts<'_> {
        formatter::Artifacts {
            kernel: &self.kernel,
            root: &self.root,
            initramfs: &self.initramfs,
        }
    }

    pub(super) fn empty_disk(
        &self,
        path: &Path,
        bytes: u64,
        cancel: &AtomicBool,
    ) -> io::Result<()> {
        formatter::work_image(&self.template, path, bytes, &self.artifacts(), Some(cancel))
    }

    pub(super) fn input_disk(
        &self,
        input: &Path,
        disk: &Path,
        cancel: &AtomicBool,
    ) -> io::Result<()> {
        let (options, kib) = runtime::input_image(input, Some(cancel))?;
        formatter::new_image_with(
            disk,
            kib << 10,
            &options,
            Some(input),
            &self.artifacts(),
            Some(cancel),
        )
    }
}

use crate::core::runtime::Proxy;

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
        _sockets: &Sockets,
        proxy: Option<&Proxy>,
        drives: &[(PathBuf, bool)],
    ) -> io::Result<Self> {
        let vm = vz::Vm::start(&Config {
            kernel: &boot.kernel,
            initramfs: &boot.initramfs,
            command_line: COMMAND_LINE,
            cpus: 2,
            memory_mib: 2560,
            root: &boot.root,
            drives,
            console: &state.join("console"),
            proxy: proxy.map(|proxy| &proxy.0),
            balloon: false,
            directories: &[],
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
