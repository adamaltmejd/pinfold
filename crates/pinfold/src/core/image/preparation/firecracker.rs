//! A job VM on Linux: Firecracker in pinfold's VMM jail, booted from an
//! init disk of this executable, its vsock endpoints sockets in a private
//! directory. The host formats every disk with `mkfs.ext4`.

use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use super::catalog;
use super::job::{InputBudget, JOB_TIME, copy_file};
use crate::core::artifacts;
use crate::core::ownership::{self, Claim};
use crate::core::pipe::check_cancel;
use crate::core::plan::Plan;
use crate::core::process::CommandGuard;
use crate::core::process::Listener as UnixListener;
use crate::core::proxy;
use crate::core::runtime::firecracker::{jail, vm};
use crate::core::runtime::sockets;
use crate::init::BOOT_PORT;

/// The files that shape a converted root here, beside the shared ones.
pub(super) const SOURCES: &[&[u8]] = &[include_bytes!("firecracker.rs")];
/// The guest's devices: `vda` is the init disk.
pub(super) const ROOT: &str = "vdb";
pub(super) const ATTACHMENTS: [&str; 3] = ["vdc", "vdd", "vde"];

pub(super) fn preflight() -> io::Result<()> {
    crate::core::runtime::runtime().preflight()
}

/// Retiring the claim waits for its VMM (`Firecracker::down`).
pub(super) fn wait_orphan(_name: &str) -> io::Result<()> {
    Ok(())
}

pub(super) fn wait_stopped(_name: &str) -> io::Result<()> {
    Ok(())
}

/// The bootstrap a job VM boots: the builder root, the VMM and kernel, and
/// an init disk holding this executable.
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
        let init_tree = state.join("init.tree");
        catalog::directory(&init_tree)?;
        fs::create_dir(init_tree.join("dev"))?;
        fs::create_dir(init_tree.join("mnt"))?;
        copy_file(
            &std::env::current_exe()?,
            &init_tree.join("pinfold"),
            cancel,
            &mut InputBudget::default(),
        )?;
        fs::set_permissions(init_tree.join("pinfold"), fs::Permissions::from_mode(0o755))?;
        input_disk(&init_tree, &init, cancel)?;
        fs::remove_dir_all(init_tree)?;
        Ok(Self { root, vmm, init })
    }
}

/// The build phase's proxy endpoint: Firecracker finds its socket in the
/// job's socket directory, so nothing is handed to the VM.
pub(super) struct Proxy;

pub(super) fn proxy(generation: &str) -> io::Result<(proxy::Incoming, Proxy)> {
    let socket = socket_dir(generation, true)?.join("v.sock_3128");
    Ok((proxy::Incoming::Listener(sockets::bind(&socket)?), Proxy))
}

/// Remove an earlier job's socket directories, once this claim is taken.
pub(super) fn claimed(cache_claim: &Claim) -> io::Result<()> {
    cleanup_abandoned_socket_dirs(cache_claim)
}

/// Remove this generation's socket directories, once both VMMs and the
/// host workers ended.
pub(super) fn released(claim: &Claim) -> io::Result<()> {
    cleanup_generation_sockets(claim)
}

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
        generation: &str,
        proxy: Option<&Proxy>,
        drives: &[(PathBuf, bool)],
    ) -> io::Result<Self> {
        let vsock = socket_dir(generation, proxy.is_some())?;
        // These endpoints belong only to the current claimed finite job.
        for name in ["v.sock".to_string(), format!("v.sock_{BOOT_PORT}")] {
            crate::core::absent_ok(fs::remove_file(vsock.join(name)))?;
        }
        let vsock_directory = sockets::checked_directory(&vsock)?;
        let listener =
            sockets::bind_at(&vsock_directory, OsStr::new(&format!("v.sock_{BOOT_PORT}")))?;
        listener.set_nonblocking(true)?;
        let listener = UnixListener::from_std(listener)?;
        let plan = Plan {
            cpus: Some(2.0),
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
            vsock: &vsock_directory,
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

pub(super) fn empty_disk(path: &Path, bytes: u64, cancel: &AtomicBool) -> io::Result<()> {
    check_cancel(cancel)?;
    catalog::new_file(path)?.set_len(bytes)?;
    let mut command = mkfs()?;
    command.arg(path);
    run_process(command, cancel)
}

fn mkfs() -> io::Result<Command> {
    let mut command = Command::new(crate::core::runtime::firecracker::preflight::mkfs_ext4()?);
    command.args(["-q", "-F", "-m", "0"]);
    Ok(command)
}

pub(super) fn input_disk(input: &Path, disk: &Path, cancel: &AtomicBool) -> io::Result<()> {
    let (options, kib) = crate::core::runtime::input_image(input, Some(cancel))?;
    let mut command = mkfs()?;
    command
        .args(options)
        .arg("-d")
        .arg(input)
        .arg(disk)
        .arg(format!("{kib}k"));
    run_process(command, cancel)
}

fn run_process(mut command: Command, cancel: &AtomicBool) -> io::Result<()> {
    check_cancel(cancel)?;
    let child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn_guarded()?;
    let deadline = Instant::now() + JOB_TIME;
    let status = crate::core::process::wait_child(child, deadline, Some(cancel), "image-prepare")?;
    if !status.success() {
        return Err(io::Error::other(format!(
            "image-prepare: mkfs.ext4 exited {status}"
        )));
    }
    check_cancel(cancel)
}

fn socket_prefix() -> io::Result<String> {
    Ok(format!(
        "b-{}-",
        super::cache()?.0.trim_start_matches("builder:")
    ))
}

fn socket_path(generation: &str, build: bool) -> io::Result<PathBuf> {
    if generation.len() != 64 || !generation.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(io::Error::other("invalid builder generation"));
    }
    Ok(ownership::host_dir()?.join(format!(
        "{}{}-{}",
        socket_prefix()?,
        &generation[..24],
        if build { 'b' } else { 'c' }
    )))
}

fn socket_dir(generation: &str, build: bool) -> io::Result<PathBuf> {
    // The cache claim checked this common namespace through open_lock.
    // Only sockets leave the cache path; immutable OCI staging stays there.
    let path = socket_path(generation, build)?;
    match fs::DirBuilder::new().mode(0o700).create(&path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    check_socket_dir(&path)?;
    Ok(path)
}

fn check_socket_dir(path: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir()
        || metadata.uid() != nix::unistd::getuid().as_raw()
        || metadata.mode() & 0o077 != 0
    {
        return Err(io::Error::other("unsafe builder socket directory"));
    }
    Ok(())
}

// Called only after both VMMs and host workers ended, before finishing this
// claim. It names this generation's two paths, never another job's sockets.
fn cleanup_generation_sockets(claim: &Claim) -> io::Result<()> {
    for build in [true, false] {
        let path = socket_path(claim.generation(), build)?;
        match fs::symlink_metadata(&path) {
            Ok(_) => {
                check_socket_dir(&path)?;
                fs::remove_dir_all(path)?;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

// Taking this cache's exclusive Claim precedes orphan recovery. An old job's
// ordinary state may already be pruned, so its cache-specific prefix is durable.
fn cleanup_abandoned_socket_dirs(_cache_claim: &Claim) -> io::Result<()> {
    let prefix = socket_prefix()?;
    for entry in crate::dirs::entries(&ownership::host_dir()?)? {
        let name = entry.file_name();
        let Some(suffix) = name.to_str().and_then(|name| name.strip_prefix(&prefix)) else {
            continue;
        };
        let Some((generation, role)) = suffix.split_once('-') else {
            continue;
        };
        if generation.len() != 24
            || !generation.bytes().all(|byte| byte.is_ascii_hexdigit())
            || !matches!(role, "b" | "c")
        {
            continue;
        }
        check_socket_dir(&entry.path())?;
        fs::remove_dir_all(entry.path())?;
    }
    Ok(())
}
