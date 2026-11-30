//! One box's VM: what a start prepares, the boot handshake, and `down`.

use std::ffi::OsString;
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::core::process::Listener as UnixListener;

use super::super::boot::{self, Boot, Drives, memory_mib};
use super::super::exec_transport::cancelled;
use super::super::vsock;
use super::jail;
use crate::core::artifacts;
use crate::core::disk::{Directory, Fill, Seeding};
use crate::core::image::preparation;
use crate::core::plan::{Plan, Values};
use crate::core::proxy;
use crate::core::runtime::sockets::Sockets;
use crate::core::runtime::{output, tmp_image};

/// Exactly these: no secret ever reaches a kernel command line.
const BOOT_ARGS: &str = "console=ttyS0 reboot=k panic=1 pci=off init=/pinfold -- init boot";
/// The guest's CID; the host is always 2.
const GUEST_CID: u32 = 3;

/// A box's proxy endpoint: Firecracker finds its socket, `v.sock_3128`,
/// in the generation's vsock directory, so nothing is handed to the VM.
#[derive(Clone)]
pub struct Proxy;

pub fn proxy(sockets: &Sockets) -> io::Result<(proxy::Incoming, Proxy)> {
    Ok((proxy::Incoming::Listener(sockets.bind_proxy()?), Proxy))
}

/// What [`prepare`] made for one start.
pub struct Prepared {
    state_dir: PathBuf,
    sockets: Sockets,
    vmm: artifacts::Vmm,
    root_disk: PathBuf,
    init_disk: PathBuf,
    /// The `/tmp` scratch image.
    tmp: PathBuf,
    /// Each mount's read-only image and its guest path.
    mounts: Vec<(PathBuf, PathBuf)>,
    /// The image's `Env`, the defaults under the spec's.
    image_env: Vec<(OsString, OsString)>,
    generated: Vec<PathBuf>,
}

/// Install the VMM and make the root disk from `image_id`, this start's
/// init disk, `/tmp` scratch image and the mounts' images.
pub fn prepare(
    plan: &Plan,
    state_dir: &Path,
    sockets: &Sockets,
    image_id: &str,
    cancel: &AtomicBool,
    generated: &[PathBuf],
) -> io::Result<Prepared> {
    sockets.validate()?;
    let vmm = artifacts::vmm(Some(cancel))?;
    cancelled(Some(cancel))?;
    let (root_disk, image_env) = preparation::catalog::root(image_id)?;
    cancelled(Some(cancel))?;
    let init_disk = state_dir.join("init.ext4");
    write_init_disk(&init_disk)?;
    let tmp = tmp_image(state_dir);
    scratch_image(&tmp)?;
    let mut mounts = Vec::new();
    for (index, mount) in plan.mounts.iter().enumerate() {
        cancelled(Some(cancel))?;
        let disk = state_dir.join(format!("mount{index}.ext4"));
        mount_image(&mount.host, &disk)?;
        mounts.push((disk, mount.guest.clone()));
    }
    Ok(Prepared {
        state_dir: state_dir.to_path_buf(),
        sockets: sockets.clone(),
        vmm,
        root_disk,
        init_disk,
        tmp,
        mounts,
        generated: generated.to_vec(),
        image_env: image_env
            .into_iter()
            .map(|(key, value)| (key.into(), value.into()))
            .collect(),
    })
}

/// Write a read-only ext4 init disk at `disk` holding this executable as
/// `/pinfold`, and the empty `/dev` and `/mnt` PID 1 mounts on: a Linux
/// CLI's init for a box, and the guest kernel's root.
pub(crate) fn write_init_disk(disk: &Path) -> io::Result<()> {
    let tree = disk.with_extension("tree");
    let _ = fs::remove_dir_all(&tree);
    fs::create_dir(&tree)?;
    let made = (|| {
        fs::create_dir(tree.join("dev"))?;
        fs::create_dir(tree.join("mnt"))?;
        let init = tree.join("pinfold");
        fs::copy(std::env::current_exe()?, &init)?;
        fs::set_permissions(&init, fs::Permissions::from_mode(0o755))?;
        mount_image(&tree, disk)
    })();
    let _ = fs::remove_dir_all(&tree);
    made
}

/// Make a new, empty, sparse ext4 image at `disk`, mode 0600.
fn scratch_image(disk: &Path) -> io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(disk)?
        .set_len(crate::core::runtime::TMP_BYTES)?;
    let mkfs = super::preflight::mkfs_ext4()?;
    let (mkfs, disk) = (mkfs.to_string_lossy(), disk.to_string_lossy());
    let mut argv = vec![&*mkfs];
    argv.extend(crate::core::runtime::TMP_MKFS_OPTIONS);
    argv.push(&disk);
    output(&argv).map(drop)
}

/// Copy the host directory `host` into a new read-only ext4 image at
/// `disk`, sized to the tree.
pub(crate) fn mount_image(host: &Path, disk: &Path) -> io::Result<()> {
    let (options, kib) = super::super::input_image(host, None)?;
    let _ = fs::remove_file(disk);
    let mkfs = super::preflight::mkfs_ext4()?;
    let (mkfs, host, disk) = (
        mkfs.to_string_lossy(),
        host.to_string_lossy(),
        disk.to_string_lossy(),
    );
    let size = format!("{kib}k");
    let mut argv = vec![&*mkfs, "-q", "-F", "-m", "0"];
    argv.extend(options.iter().map(String::as_str));
    argv.extend(["-d", &host, &disk, &size]);
    output(&argv).map(drop)
}

/// A box's VM, owned by its `box up`.
pub struct Vm {
    vmm: jail::Vmm,
    sockets: Sockets,
    /// Until the guest dials it, then closed.
    boot: Option<(UnixListener, Boot)>,
    handshake: Option<tokio::task::JoinHandle<io::Result<()>>>,
    boot_cancel: Arc<AtomicBool>,
}

impl Vm {
    /// Write the VM configuration and start the VMM in its jail. The guest
    /// dials the boot listener; [`Vm::ready`] answers it.
    pub fn up(
        prepared: Prepared,
        plan: &Plan,
        values: &Values,
        proxy: Option<&Proxy>,
        fills: &[Fill],
        seeding: Option<&Seeding>,
        directories: &[Directory],
    ) -> io::Result<Vm> {
        let state_dir = prepared.state_dir;
        let sockets = prepared.sockets;
        let vsock_directory = sockets.vsock_directory()?;
        let listener = sockets.bind_boot()?;
        listener.set_nonblocking(true)?;
        let listener = UnixListener::from_std(listener)?;

        // vda is the init disk, vdb the root disk, then the box's disks,
        // the mounts' images and the `/tmp` image in this order.
        let drives = Drives::new(
            plan,
            &prepared.mounts,
            &prepared.generated,
            &prepared.tmp,
            1,
        )?;
        let mut config = config(plan, &drives.images);
        // The guest reports pages it frees, and Firecracker releases them
        // (Memory). Job VMs carry no balloon.
        config["balloon"] = serde_json::json!({
            "amount_mib": 0,
            "deflate_on_oom": true,
            "free_page_reporting": true,
        });
        let config_path = state_dir.join("config.json");
        fs::write(&config_path, config.to_string())?;
        let boot = Boot::new(
            plan,
            values,
            prepared.image_env,
            proxy.is_some(),
            &drives,
            fills,
            seeding,
            directories,
        );

        let root = state_dir.join("jail");
        fs::create_dir_all(&root)?;
        let vmm = jail::spawn(&jail::Jail {
            root: &root,
            firecracker: &prepared.vmm.firecracker,
            kernel: &prepared.vmm.kernel,
            root_disk: &prepared.root_disk,
            init_disk: &prepared.init_disk,
            disks: &drives.images,
            vsock: vsock_directory,
            config: &config_path,
        })?;
        Ok(Vm {
            vmm,
            boot: Some((listener, boot)),
            sockets,
            handshake: None,
            boot_cancel: Arc::default(),
        })
    }

    /// Answer the guest's boot: BOOT, the fills' streams, then READY or
    /// FAILED; then the box's environment over the exec port.
    pub async fn ready(&mut self) -> Result<(), String> {
        let (listener, boot) = self.boot.take().ok_or("the box already booted")?;
        let accepted = tokio::select! {
            accepted = listener.accept() => accepted,
            _ = self.vmm.wait() => return Err("box exited before ready".to_string()),
        };
        drop(listener);
        let (stream, _) = accepted.map_err(|error| format!("boot connection: {error}"))?;
        let stream = stream
            .into_std()
            .and_then(|stream| stream.set_nonblocking(false).map(|()| stream))
            .map_err(|error| format!("boot connection: {error}"))?;
        let sockets = self.sockets.clone();
        let cancel = self.boot_cancel.clone();
        self.handshake = Some(tokio::task::spawn_blocking(move || {
            boot.run(stream, &sockets, &cancel)
        }));
        let result = tokio::select! {
            booted = self.handshake.as_mut().expect("retained BOOT worker") => {
                booted.map_err(|error| error.to_string()).and_then(|result| result.map_err(|error| error.to_string()))
            },
            _ = self.vmm.wait() => {
                let _ = self.cancel_boot().await;
                Err("box exited before ready".to_string())
            },
        };
        self.handshake.take();
        result
    }

    pub fn exited(&mut self) -> io::Result<bool> {
        self.vmm.exited()
    }

    /// Whether the VM ended: the final admission's check.
    pub async fn exited_now(&mut self) -> io::Result<bool> {
        self.vmm.exited()
    }

    /// Wait until the VM ends on its own or is stopped: the `exited`
    /// detail, the VMM's exit status.
    pub async fn wait(&mut self) -> io::Result<String> {
        let status = self
            .vmm
            .wait()
            .await
            .map(|code| super::exit_status(code).to_string());
        let worker = self.cancel_boot().await;
        status.and_then(|status| worker.map(|()| status))
    }

    async fn cancel_boot(&mut self) -> io::Result<()> {
        self.boot_cancel.store(true, Ordering::Release);
        self.boot.take();
        if let Some(worker) = self.handshake.as_mut() {
            let joined = worker.await;
            self.handshake.take();
            let _ = joined.map_err(io::Error::other)?;
        }
        Ok(())
    }

    /// Stop a start that ended before ready, as [`Vm::down`].
    pub async fn abort(mut self, name: &str) -> (io::Result<bool>, io::Result<String>) {
        let clean = self.down(name).await;
        (clean, self.wait().await)
    }

    /// Unmount the box's disks through PID 1, then end the VMM. True when
    /// the guest synced and unmounted them.
    pub async fn down(&mut self, _name: &str) -> io::Result<bool> {
        let worker = self.cancel_boot().await;
        // A failed check takes the full path: unmount, then kill.
        if matches!(self.vmm.exited(), Ok(true)) {
            self.vmm.wait().await?;
            return worker.map(|()| false);
        }
        let sockets = self.sockets.clone();
        let clean = matches!(
            tokio::task::spawn_blocking(move || vsock::unmount(&sockets)).await,
            Ok(Ok(()))
        );
        self.vmm.kill()?;
        self.vmm.wait().await?;
        worker.map(|()| clean)
    }
}

/// The VM configuration, read by Firecracker inside the jail: paths are
/// the jail's.
pub(crate) fn config(plan: &Plan, drives: &[(PathBuf, bool)]) -> serde_json::Value {
    let drive = |id: String, path: &str, root: bool, read_only: bool| {
        let mut drive = serde_json::json!({
            "drive_id": id,
            "path_on_host": path,
            "is_root_device": root,
            "is_read_only": read_only,
        });
        // Firecracker offers discard only on writable drives; a guest trim
        // then punches holes in the image.
        if !read_only {
            drive["discard"] = true.into();
        }
        drive
    };
    let mut all = vec![
        drive("init".into(), jail::INIT_DISK, true, true),
        drive("root".into(), jail::ROOT_DISK, false, true),
    ];
    for (index, (_, writable)) in drives.iter().enumerate() {
        all.push(drive(
            format!("disk{index}"),
            &jail::disk(index),
            false,
            !writable,
        ));
    }
    let vcpus = plan.cpus.map_or(boot::DEFAULT_VCPUS, |cpus| cpus as usize);
    let mib = memory_mib(plan.memory.as_deref());
    serde_json::json!({
        "boot-source": {
            "kernel_image_path": jail::KERNEL,
            "boot_args": BOOT_ARGS,
        },
        "drives": all,
        "machine-config": {
            "vcpu_count": vcpus,
            "mem_size_mib": mib,
        },
        "vsock": {
            "guest_cid": GUEST_CID,
            "uds_path": jail::VSOCK_PATH,
        },
    })
}
