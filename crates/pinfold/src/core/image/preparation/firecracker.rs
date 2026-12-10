//! A job VM on Linux: Firecracker in pinfold's VMM jail, booted from an
//! init disk of this executable, its vsock endpoints sockets in its claim's
//! generation directory. The host formats every disk with `mkfs.ext4`.

use std::fs;
use std::io;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use super::catalog;
use super::job::JOB_TIME;
use crate::core::artifacts;
use crate::core::plan::Plan;
use crate::core::process::Listener as UnixListener;
use crate::core::runtime;
use crate::core::runtime::firecracker::{jail, vm};
use crate::core::runtime::sockets::Sockets;

/// The files that shape a converted root here, beside the shared ones.
pub(super) const SOURCES: &[&[u8]] = &[include_bytes!("firecracker.rs")];
/// The guest's devices: `vda` is the init disk.
pub(super) const ROOT: &str = "vdb";
pub(super) const ATTACHMENTS: [&str; 3] = ["vdc", "vdd", "vde"];

/// The bootstrap a job VM boots: the builder root, the VMM and kernel, and
/// an init disk holding this executable.
#[derive(Clone)]
pub(super) struct Boot {
    root: PathBuf,
    vmm: artifacts::Vmm,
    init: PathBuf,
}

impl Boot {
    pub(super) fn prepare(state: &Path, cancel: &AtomicBool) -> io::Result<Self> {
        let root = artifacts::builder(Some(cancel))?;
        let vmm = artifacts::vmm(Some(cancel))?;
        let init = state.join("init.ext4");
        vm::write_init_disk(&init, Some(cancel), Some(Instant::now() + JOB_TIME))?;
        Ok(Self { root, vmm, init })
    }

    pub(super) fn empty_disk(
        &self,
        path: &Path,
        bytes: u64,
        cancel: &AtomicBool,
    ) -> io::Result<()> {
        let deadline = Some(Instant::now() + JOB_TIME);
        runtime::new_image(path, bytes, &[] as &[&str], None, Some(cancel), deadline)
    }

    pub(super) fn input_disk(
        &self,
        input: &Path,
        disk: &Path,
        cancel: &AtomicBool,
    ) -> io::Result<()> {
        let deadline = Some(Instant::now() + JOB_TIME);
        let (options, kib) = runtime::input_image(input, Some(cancel))?;
        runtime::new_image(
            disk,
            kib << 10,
            &options,
            Some(input),
            Some(cancel),
            deadline,
        )
    }
}

use crate::core::runtime::Proxy;

/// A running job VMM.
pub(super) struct Vm {
    child: jail::Vmm,
    /// Until the guest dials it, then closed.
    listener: Option<UnixListener>,
}

impl Vm {
    pub(super) fn start(
        boot: &Boot,
        state: &Path,
        sockets: &Sockets,
        proxy: Option<&Proxy>,
        drives: &[(PathBuf, bool)],
    ) -> io::Result<Self> {
        // Both job VMs of a claim use its one vsock directory; each replaces
        // the endpoints the build VM left.
        sockets.remove_vsock("v.sock")?;
        sockets.remove_vsock("v.sock_1000")?;
        if proxy.is_none() {
            // The converter has no egress. The proxy's listener outlives
            // the build phase, so its name goes: nothing can reach a
            // socket without one.
            sockets.remove_vsock("v.sock_3128")?;
        }
        let listener = sockets.bind_vsock("v.sock_1000")?;
        listener.set_nonblocking(true)?;
        let listener = UnixListener::from_std(listener)?;
        let plan = Plan {
            cpus: Some(2),
            memory: Some("2560M".into()),
            ..Plan::default()
        };
        let mut config = vm::config(&plan, drives);
        config["boot-source"]["boot_args"] =
            "console=ttyS0 reboot=k panic=1 pci=off init=/pinfold -- init builder".into();
        let config_path = state.join("config.json");
        fs::write(&config_path, config.to_string())?;
        let jail_root = state.join("jail");
        catalog::directory(&jail_root)?;
        let child = jail::spawn(&jail::Jail {
            root: &jail_root,
            firecracker: &boot.vmm.firecracker,
            kernel: &boot.vmm.kernel,
            root_disk: &boot.root,
            init_disk: &boot.init,
            disks: drives,
            vsock: sockets.vsock_directory()?,
            config: &config_path,
        })?;
        Ok(Self {
            child,
            listener: Some(listener),
        })
    }

    /// The guest's boot connection.
    pub(super) async fn boot(&mut self) -> io::Result<UnixStream> {
        let listener = self.listener.take().expect("one boot connection");
        tokio::select! {
            accepted = listener.accept() => accepted?.0.into_std(),
            status = self.child.wait() => Err(io::Error::other(match status {
                Ok(code) => format!("builder exited before handshake: exit code {code}"),
                Err(error) => format!("builder exited before handshake: {error}"),
            })),
        }
    }

    /// A Firecracker guest that ends closes its connection; nothing else
    /// reports its failure.
    pub(super) async fn failed(&mut self) -> io::Error {
        std::future::pending().await
    }

    /// What the job's reader calls after the terminal frame: the guest
    /// exits, and its VMM with it, by itself.
    pub(super) fn ender(&self) -> impl Fn() + Send + 'static {
        || {}
    }

    /// Kill and reap the VMM.
    pub(super) async fn stop(mut self) -> io::Result<()> {
        let killed = self.child.kill();
        let reaped = self.child.wait().await;
        killed?;
        reaped.map(drop)
    }
}
