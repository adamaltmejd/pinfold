//! The formatter (Image preparation): a VM that makes an ext4 image with
//! the builder root's `mkfs.ext4`, and for an image preparation input
//! copies a host tree onto it from the copy stream; or makes a Disk with
//! `mkfs.xfs` and grows one with `xfs_growfs`. Its attachments are exactly
//! the builder root, read-only, and the one image it formats or grows. It
//! has no network device, proxy or workload.

use std::ffi::CString;
use std::fs;
use std::io::{self, Read, Seek, SeekFrom};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::RecvTimeoutError;
use std::thread;
use std::time::{Duration, Instant};

use nix::fcntl::FlockArg;

use super::{Config, Event, Vm};
use crate::core::{artifacts, disk, ownership, pipe};
use crate::init::exec_wire::{FAILED, FrameReader, write_frame};
use crate::init::{BOOT, CLEAN, CONTROL_PORT, FORMAT, READY, RESIZE, wire};

/// The `/tmp` scratch image's size (Always applied).
const TMP_BYTES: u64 = 64 << 30;
/// The options every host-made ext4 image starts with.
const MKFS_BASE: [&str; 4] = ["-q", "-F", "-m", "0"];
/// `mkfs.ext4`'s options for a `/tmp` image. No journal: the contents go
/// with the box, and one would allocate on every start.
const TMP_MKFS_OPTIONS: [&str; 2] = ["-O", "^has_journal"];
/// `mkfs.xfs`'s options for a Disk. `-K` skips discarding the new sparse
/// image; reflink is named so a changed default cannot drop it.
const DISK_MKFS_OPTIONS: [&str; 4] = ["-q", "-K", "-m", "reflink=1"];

const COMMAND_LINE: &str = "console=hvc0 reboot=k panic=1 -- init format";
const MEMORY_MIB: u64 = 256;
/// The job's deadline, from the VM's start to VZ's stopped state.
const DEADLINE: Duration = Duration::from_secs(120);
/// How often the owner looks at cancellation while it waits.
const POLL: Duration = Duration::from_millis(50);
/// The most of the guest's console a failure reports.
const CONSOLE_TAIL: u64 = 64 * 1024;

/// Already-verified VM artifacts for a formatter run inside a build transaction.
pub(crate) struct Artifacts<'a> {
    pub kernel: &'a Path,
    pub root: &'a Path,
    pub initramfs: &'a Path,
}

fn run_with_artifacts(
    cancel: Option<&AtomicBool>,
    f: impl FnOnce(&Artifacts<'_>) -> io::Result<()>,
) -> io::Result<()> {
    let kernel = artifacts::kernel(cancel)?;
    let root = artifacts::builder(cancel)?;
    let initramfs = artifacts::initramfs()?;
    f(&Artifacts {
        kernel: &kernel,
        root: &root,
        initramfs: &initramfs,
    })
}

/// Create and format an empty sparse 0600 ext4 image, verifying artifacts first.
fn new_image(
    path: &Path,
    bytes: u64,
    options: &[impl AsRef<str>],
    cancel: Option<&AtomicBool>,
) -> io::Result<()> {
    run_with_artifacts(cancel, |artifacts| {
        new_image_with(path, bytes, options, None, artifacts, cancel)
    })
}

/// Create and format a sparse 0600 ext4 image using pre-verified `artifacts`.
pub(crate) fn new_image_with(
    path: &Path,
    bytes: u64,
    options: &[impl AsRef<str>],
    input: Option<&Path>,
    artifacts: &Artifacts<'_>,
    cancel: Option<&AtomicBool>,
) -> io::Result<()> {
    let payload = wire::encode_format(
        "vdb",
        wire::Filesystem::Ext4,
        MKFS_BASE
            .into_iter()
            .chain(options.iter().map(AsRef::as_ref)),
        input.is_some(),
    );
    format(path, bytes, &payload, input, artifacts, cancel)
}

/// Create a sparse 0600 Disk image of `bytes` with an XFS filesystem, its
/// root owned by `uid:gid`.
pub(crate) fn new_disk(path: &Path, bytes: u64, (uid, gid): (u32, u32)) -> io::Result<()> {
    let payload = wire::encode_format(
        "vdb",
        wire::Filesystem::Xfs { uid, gid },
        DISK_MKFS_OPTIONS,
        false,
    );
    run_with_artifacts(None, |artifacts| {
        format(path, bytes, &payload, None, artifacts, None)
    })
}

/// Create `path`, size it and run the `FORMAT` request `payload` on it,
/// removing it on failure.
fn format(
    path: &Path,
    bytes: u64,
    payload: &[u8],
    input: Option<&Path>,
    artifacts: &Artifacts<'_>,
    cancel: Option<&AtomicBool>,
) -> io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    cancel.map_or(Ok(()), pipe::check_cancel)?;
    let sized = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(nix::libc::O_NOFOLLOW)
        .open(path)?
        .set_len(bytes);
    let made = sized.and_then(|()| run_vm(path, artifacts, FORMAT, payload, input, cancel));
    if made.is_err() {
        let _ = fs::remove_file(path);
    }
    made
}

/// Grow an unattached Disk's XFS filesystem to its image's current size.
pub(crate) fn resize_image(path: &Path) -> io::Result<()> {
    run_with_artifacts(None, |artifacts| {
        run_vm(
            path,
            artifacts,
            RESIZE,
            &wire::encode_resize("vdb"),
            None,
            None,
        )
    })
}

fn run_vm(
    path: &Path,
    artifacts: &Artifacts<'_>,
    kind: u8,
    payload: &[u8],
    input: Option<&Path>,
    cancel: Option<&AtomicBool>,
) -> io::Result<()> {
    let console = PathBuf::from(format!("{}.console", path.display()));
    let deadline = Instant::now() + DEADLINE;
    let result = Vm::start(&Config {
        kernel: artifacts.kernel,
        initramfs: artifacts.initramfs,
        command_line: COMMAND_LINE,
        cpus: 1,
        memory_mib: MEMORY_MIB,
        root: artifacts.root,
        drives: &[(path.to_path_buf(), true)],
        console: &console,
        proxy: None,
        balloon: false,
        directories: &[],
    })
    .and_then(|vm| {
        let ran = run(&vm, kind, payload, input, deadline, cancel);
        ran.and(vm.stop())?;
        // After the VM stops, only the deadline: a cancel then would
        // discard a finished job.
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "the formatter's deadline passed",
            ));
        }
        Ok(())
    })
    .map_err(|error| {
        let text = match console_tail(&console) {
            Some(tail) if !tail.trim().is_empty() => format!(
                "formatter: {error}\nguest console:\n{}",
                crate::formatting::terminal_text(&tail)
            ),
            _ => format!("formatter: {error}"),
        };
        io::Error::new(error.kind(), text)
    });
    let _ = fs::remove_file(&console);
    result
}

/// Sync `image`, ensure `template`'s parent exists, APFS-clone `image` to a
/// staging file and atomically rename it to `template`.
fn publish_template(
    image: &Path,
    template: &Path,
    staging: &Path,
    sync_dir: bool,
) -> io::Result<()> {
    let _ = fs::remove_file(staging);
    let published = (|| -> io::Result<()> {
        fs::File::open(image)?.sync_all()?;
        if let Some(parent) = template.parent() {
            fs::create_dir_all(parent)?;
        }
        clone(image, staging)?;
        fs::rename(staging, template)?;
        if sync_dir && let Some(parent) = template.parent() {
            let _ = fs::File::open(parent).and_then(|dir| dir.sync_all());
        }
        Ok(())
    })();
    if published.is_err() {
        let _ = fs::remove_file(staging);
    }
    published
}

/// Make `image`, an empty build cache or converter work disk of `bytes`, an
/// APFS clone of `template` when present. On first use under the build's
/// claim, formats `image` itself (which the claim records for orphan
/// recovery), syncs it, and best-effort publishes its clone at `template` by
/// atomic rename.
pub(crate) fn work_image(
    template: &Path,
    image: &Path,
    bytes: u64,
    artifacts: &Artifacts<'_>,
    cancel: Option<&AtomicBool>,
) -> io::Result<()> {
    if let Ok(metadata) = fs::symlink_metadata(template)
        && metadata.is_file()
        && metadata.len() == bytes
        && clone(template, image).is_ok()
    {
        return Ok(());
    }
    new_image_with(image, bytes, &[] as &[&str], None, artifacts, cancel)?;
    // Publishing the template is a best-effort cache optimization; `image` is
    // already formatted and valid even if caching fails (e.g. non-APFS cache).
    let staging = template.with_extension("ext4.staging");
    let _ = publish_template(image, template, &staging, true);
    Ok(())
}

/// Make `image`, a box's `/tmp` image, an APFS clone of the state root's
/// template (Disks). On first use, under the state root's template lock,
/// the formatter formats `image` itself, which the box's claim records, so
/// recovery can probe a formatter that may still hold it; the template is
/// then its clone, published by rename.
pub(crate) fn tmp_image(image: &Path, cancel: Option<&AtomicBool>) -> io::Result<()> {
    let template = crate::dirs::state_dir()?.join("tmp-template.ext4");
    if template.is_file() {
        return clone(&template, image);
    }
    let key = format!("tmp-template:{}", crate::dirs::state_root_key()?);
    let _lock = loop {
        match ownership::try_lock(&key, FlockArg::LockExclusiveNonblock)? {
            Some(lock) => break lock,
            None => {
                pipe::remaining(None, cancel, "formatter")?;
                thread::sleep(POLL);
            }
        }
    };
    if template.is_file() {
        return clone(&template, image);
    }
    new_image(image, TMP_BYTES, &TMP_MKFS_OPTIONS, cancel)?;
    let staging = template.with_extension(format!("ext4.{}", std::process::id()));
    publish_template(image, &template, &staging, false)
}

/// An APFS clone of `source` at `target`: it shares the source's blocks
/// until either is written.
fn clone(source: &Path, target: &Path) -> io::Result<()> {
    let (source, target) = (
        CString::new(source.as_os_str().as_bytes())?,
        CString::new(target.as_os_str().as_bytes())?,
    );
    // SAFETY: two valid paths.
    if unsafe { nix::libc::clonefile(source.as_ptr(), target.as_ptr(), 0) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Answer the guest's boot with BOOT and the formatter request (`FORMAT` or
/// `RESIZE`), write the input when it asks, and wait for its answer. A
/// second boot connection is a guest restart.
fn run(
    vm: &Vm,
    kind: u8,
    payload: &[u8],
    input: Option<&Path>,
    deadline: Instant,
    cancel: Option<&AtomicBool>,
) -> io::Result<()> {
    let mut boot = loop {
        check(deadline, cancel)?;
        match vm.events().recv_timeout(POLL) {
            Ok(Event::Boot(stream)) => break stream,
            Ok(Event::Stopped(detail)) => return Err(io::Error::other(detail)),
            Ok(_) | Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                return Err(io::Error::other("VZ's events ended"));
            }
        }
    };
    boot.set_write_timeout(Some(deadline.saturating_duration_since(Instant::now())))?;
    // BOOT for a root of the builder root at `vda`.
    let request = wire::BootFrame {
        root: "vda",
        ..Default::default()
    };
    write_frame(&mut boot, BOOT, &request.encode())?;
    write_frame(&mut boot, kind, payload)?;
    boot.set_read_timeout(Some(POLL))?;
    let mut reader = FrameReader::default();
    let mut input = input;
    // Held open until the answer: the guest reads it to the stream's end.
    let mut _connection = None;
    loop {
        if let Some((kind, payload)) = reader.read(&mut boot)? {
            if kind == READY
                && payload.is_empty()
                && let Some(tree) = input.take()
            {
                let connection = vm
                    .connector()
                    .dial(CONTROL_PORT, || check(deadline, cancel))?;
                // Each write waits for room until the deadline, so a slow
                // guest cannot hold a large file's transfer past it.
                let mut writer = pipe::Bounded {
                    stream: connection,
                    deadline: Some(deadline),
                    cancel,
                    operation: "build-input",
                };
                let never = AtomicBool::new(false);
                if let Err(error) = disk::walk(tree, cancel.unwrap_or(&never))
                    .and_then(|(entries, _)| disk::send(tree, &entries, &mut writer))
                {
                    check(deadline, cancel)?;
                    return Err(error);
                }
                _connection = Some(writer.stream);
                continue;
            }
            return match kind {
                CLEAN if payload.is_empty() && input.is_none() => Ok(()),
                FAILED => Err(io::Error::other(crate::formatting::terminal_text(
                    &String::from_utf8_lossy(&payload),
                ))),
                _ => Err(io::Error::other(format!(
                    "the guest answered with frame {kind}"
                ))),
            };
        }
        while let Ok(event) = vm.events().try_recv() {
            match event {
                Event::Boot(_) => return Err(io::Error::other("the guest restarted")),
                Event::Stopped(detail) => return Err(io::Error::other(detail)),
                _ => {}
            }
        }
        check(deadline, cancel)?;
    }
}

fn check(deadline: Instant, cancel: Option<&AtomicBool>) -> io::Result<()> {
    pipe::remaining(deadline, cancel, "formatter").map(drop)
}

/// The console's last [`CONSOLE_TAIL`] bytes.
fn console_tail(console: &Path) -> Option<String> {
    let mut file = fs::File::open(console).ok()?;
    let length = file.metadata().ok()?.len();
    file.seek(SeekFrom::Start(length.saturating_sub(CONSOLE_TAIL)))
        .ok()?;
    let mut tail = Vec::new();
    file.read_to_end(&mut tail).ok()?;
    Some(String::from_utf8_lossy(&tail).into_owned())
}
