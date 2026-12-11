//! Box runtime: pinfold's own VMs on macOS Virtualization.framework.
//! A box is its ownership claim, and its VM runs while the images the
//! claim records are locked (Transport).

pub(crate) mod boot;
pub(crate) mod exec_transport;
pub(crate) mod sockets;
pub(crate) mod terminal;
pub(crate) mod vsock;
pub(crate) mod vz;

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::os::fd::BorrowedFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use nix::fcntl::FlockArg;

use crate::core::ownership;

/// What `box up` holds for its box: the VM it drives through VZ.
pub use vz::boxes::{Box as Child, Prepared, describe, down, preflight, prepare, version};

/// How a requested stop left the VM (Transport).
pub enum Stopped {
    /// The guest synced and unmounted the box's disks.
    Clean,
    /// The unmount failed or went unanswered.
    Unclean,
    /// The VM ended on its own before the unmount reply: the `exited`
    /// detail.
    Exited(String),
}

/// One box, from its claim.
#[derive(Debug, Clone)]
pub struct BoxInfo {
    pub id: String,
    pub labels: BTreeMap<String, String>,
    /// The id of the image the box runs, bare hex like [`crate::core::image::ImageInfo::id`].
    pub image_id: String,
    /// The image reference as the spec (or its profile) gave it.
    pub image_ref: String,
    /// When the box was claimed, RFC 3339 in UTC.
    pub created: String,
    /// Whether its VM runs (Transport).
    pub running: bool,
    /// The box's memory limit in bytes.
    pub memory_limit: u64,
}

/// One box's run facts, as `pinfold box stat` reports them. A field is
/// `None` when the runtime cannot answer it.
#[derive(Debug, Clone, serde::Serialize)]
pub struct BoxStat {
    /// The box `list` names.
    #[serde(rename = "box")]
    pub name: String,
    /// The number of times the box's cgroup killed a process for memory.
    /// Monotonic for the box's life; the caller keeps its own baseline.
    pub oom_kills: Option<u64>,
    pub memory: MemoryStat,
    pub pids: PidsStat,
}

/// One box's memory use and limit, in bytes.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct MemoryStat {
    pub current: Option<u64>,
    pub peak: Option<u64>,
    pub limit: u64,
}

/// One box's pids use and limit.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct PidsStat {
    pub current: Option<u64>,
    pub limit: Option<u64>,
}

/// Ext4 filesystem usage read from a disk's primary superblock.
#[derive(Debug, Clone, Copy)]
pub struct DiskUsage {
    pub used: u64,
    pub free: u64,
    pub inodes_used: u64,
    pub inodes_total: u64,
}

/// One disk the runtime stores.
#[derive(Debug, Clone)]
pub struct DiskInfo {
    pub name: String,
    /// The disk's size in bytes.
    pub size: u64,
    /// The host blocks its image holds, in bytes.
    pub allocated: u64,
    /// Filesystem usage from the primary ext4 superblock, when readable.
    pub usage: Option<DiskUsage>,
}

/// Metadata for one command, independent of the box's environment.
#[derive(Default)]
pub struct ExecContext<'a> {
    /// A project command's guest project root and its working directory
    /// relative to it.
    pub project_directory: Option<(&'a Path, &'a Path)>,
    pub tty: bool,
    pub agent: Option<&'a str>,
    pub cancel: Option<&'a AtomicBool>,
    /// A project command's stdin, stdout and stderr in place of pinfold's.
    pub stdio: Option<[BorrowedFd<'a>; 3]>,
}

/// The ownership record of the box `list` names `name`.
fn record(name: &str) -> io::Result<ownership::Record> {
    ownership::record(name)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("no box named {name:?}")))
}

/// Whether the claim's VM runs; `None` once its retirement is published.
fn running(record: &ownership::Record) -> io::Result<Option<bool>> {
    if record.retiring {
        return Ok(None);
    }
    vm_alive(record).map(Some)
}

fn info(record: ownership::Record, running: bool) -> Option<BoxInfo> {
    let described = record.described?;
    Some(BoxInfo {
        memory_limit: boot::memory_mib(described.memory.as_deref()) << 20,
        running,
        id: record.name,
        labels: described.labels,
        image_id: described.image_id,
        image_ref: described.image_ref,
        created: described.created,
    })
}

fn known_info(record: ownership::Record) -> io::Result<Option<BoxInfo>> {
    Ok(running(&record)?.and_then(|running| info(record, running)))
}

/// Every image the claim's VMs may write: a box's writable disks, in its
/// own state root, and its `/tmp` image, and a build job's recorded images.
fn written_images(record: &ownership::Record) -> Vec<PathBuf> {
    // Records are host-wide: a box's disks are in its own state root,
    // `ROOT/boxes/KEY`'s `ROOT/disks`, not the caller's.
    let root = record.state_dir.parent().and_then(Path::parent);
    record
        .disks
        .iter()
        .filter(|disk| !disk.readonly)
        .filter_map(|disk| Some(root?.join("disks").join(format!("{}.ext4", disk.name))))
        .chain([tmp_image(&record.state_dir)])
        .chain(record.images.iter().cloned())
        .collect()
}

/// Whether a VM of the claim runs: the VM process holds an exclusive
/// `flock` on each image it writes, for its whole life (Transport). A
/// missing image is held by none.
pub(crate) fn vm_alive(record: &ownership::Record) -> io::Result<bool> {
    for image in written_images(record) {
        let file = match fs::File::open(&image) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        // A shared probe never refuses another probe.
        if ownership::try_flock(file, FlockArg::LockSharedNonblock)?.is_none() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Wait, up to 5 s, until no VM of this process's claim `name` runs: VZ
/// may release a stopped VM's image locks a moment after its stop.
pub(crate) fn wait_released(name: &str) -> io::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(5);
    while let Some(record) = ownership::record(name)?
        && running(&record)? == Some(true)
    {
        if crate::core::process::is_cancelled() || Instant::now() >= deadline {
            return Err(io::Error::other("a VM still holds the claim's images"));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

/// The box's `/tmp` scratch image in its state directory.
pub(crate) fn tmp_image(state_dir: &Path) -> PathBuf {
    state_dir.join("tmp.ext4")
}

/// Create an empty disk of `bytes`, formatted with its root the user's.
pub fn create_disk(name: &str, bytes: u64) -> io::Result<()> {
    let path = disk_path(name)?;
    fs::create_dir_all(path.parent().expect("a disk path has a directory"))?;
    let (uid, gid) = (nix::unistd::getuid(), nix::unistd::getgid());
    let options = [
        "-E".to_string(),
        format!("lazy_itable_init=1,lazy_journal_init=1,root_owner={uid}:{gid}"),
    ];
    vz::formatter::new_image(&path, bytes, &options, None)
}

/// Run offline `e2fsck` + `resize2fs` on `name` in the formatter VM.
pub fn resize_disk(name: &str) -> io::Result<()> {
    vz::formatter::resize_image(&disk_path(name)?, None)
}

/// The box as inventory observes it after init's ready protocol. The
/// caller publishes ready only after this succeeds.
pub fn finish_start(name: &str) -> io::Result<BoxInfo> {
    // The owner holds this name. Other boxes cannot decide its readiness.
    known_info(record(name)?)?
        .filter(|box_| box_.running)
        .ok_or_else(|| {
            io::Error::other(format!(
                "the runtime does not list box {name:?} running after ready"
            ))
        })
}

/// Run `argv` in a running box with inherited or given stdio, through
/// the box's exec service: it raises the command's `oom_score_adj` to
/// 1000, so the kernel's OOM killer takes a box process before init.
/// The process runs as the run's user, so box-created files stay the
/// host user's. TTY exec preserves the host's terminal identity.
pub fn exec(name: &str, context: &ExecContext<'_>, argv: &[String]) -> io::Result<ExitStatus> {
    let sockets = sockets::Sockets::open(&record(name)?.generation)?;
    let deadline = Instant::now() + vsock::EXEC_DEADLINE;
    let connection = sockets.connect(deadline, context.cancel)?;
    let code = exec_transport::exec(&connection, context, argv)?;
    Ok(<ExitStatus as std::os::unix::process::ExitStatusExt>::from_raw((code & 0xff) << 8))
}

/// `box exec` of this executable, for a caller that pipes its stdio.
pub fn exec_command(name: &str, argv: &[String]) -> io::Result<std::process::Command> {
    let program = std::env::current_exe()?;
    let mut command = std::process::Command::new(program);
    command
        .process_group(0)
        .args(["box", "exec", name, "--"])
        .args(argv);
    Ok(command)
}

/// One box's OOM kills, memory and pids facts. `name` is the box
/// `list` names. Fields init cannot answer are `None`.
pub fn stat(name: &str) -> io::Result<BoxStat> {
    let record = record(name)?;
    let sockets = sockets::Sockets::open(&record.generation)?;
    let memory = record.described.and_then(|described| described.memory);
    let [current, peak, pids, pids_max, oom_kills] = vsock::stat(&sockets)?;
    Ok(BoxStat {
        name: name.to_string(),
        oom_kills,
        memory: MemoryStat {
            current,
            peak,
            limit: boot::memory_mib(memory.as_deref()) << 20,
        },
        pids: PidsStat {
            current: pids,
            limit: pids_max,
        },
    })
}

/// pinfold's own described claims, running while their VM lives.
/// Advisory: mutation must recheck the relevant claims.
pub fn list() -> io::Result<Vec<BoxInfo>> {
    let mut boxes = Vec::new();
    for record in ownership::readable_records("box inventory")? {
        if record.described.is_none() {
            continue;
        }
        let running = match running(&record) {
            Ok(None) => continue,
            Ok(Some(running)) => running,
            Err(error) => {
                eprintln!("pinfold: box inventory {:?}: {error}", record.name);
                // A VM that cannot be probed may still write its disks.
                true
            }
        };
        if let Some(box_) = info(record, running) {
            boxes.push(box_);
        }
    }
    Ok(boxes)
}

pub fn inspect(name: &str) -> io::Result<Option<BoxInfo>> {
    ownership::record(name)?.map_or(Ok(None), known_info)
}

/// Every disk in this state root.
pub fn list_disks() -> io::Result<Vec<DiskInfo>> {
    use std::os::unix::fs::MetadataExt;
    let mut disks = Vec::new();
    for entry in crate::dirs::entries(&disks_dir()?)? {
        let path = entry.path();
        let Some(name) = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_suffix(".ext4"))
        else {
            continue;
        };
        let metadata = entry.metadata()?;
        disks.push(DiskInfo {
            name: name.to_string(),
            size: metadata.len(),
            allocated: metadata.blocks() * 512,
            usage: ext4_usage(&path),
        });
    }
    Ok(disks)
}

fn ext4_usage(path: &Path) -> Option<DiskUsage> {
    use std::os::unix::fs::{FileExt, OpenOptionsExt};
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW)
        .open(path)
        .ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut sb = [0u8; 1024];
    file.read_exact_at(&mut sb, 1024).ok()?;
    let u32_at = |offset: usize| u32::from_le_bytes(sb[offset..offset + 4].try_into().unwrap());
    if u16::from_le_bytes(sb[0x38..0x3A].try_into().unwrap()) != 0xEF53 {
        return None;
    }
    let log_block_size = u32_at(0x18);
    if log_block_size > 6 {
        return None;
    }
    let block_size = 1024u64 << log_block_size;
    let is_64bit = u32_at(0x60) & 0x80 != 0;
    let total_blocks = u64::from(u32_at(0x04))
        | if is_64bit {
            u64::from(u32_at(0x150)) << 32
        } else {
            0
        };
    let free_blocks = u64::from(u32_at(0x0C))
        | if is_64bit {
            u64::from(u32_at(0x158)) << 32
        } else {
            0
        };
    let inodes_total = u64::from(u32_at(0x00));
    let inodes_free = u64::from(u32_at(0x10));
    if free_blocks > total_blocks || inodes_free > inodes_total {
        return None;
    }
    Some(DiskUsage {
        used: total_blocks
            .checked_sub(free_blocks)?
            .checked_mul(block_size)?,
        free: free_blocks.checked_mul(block_size)?,
        inodes_used: inodes_total - inodes_free,
        inodes_total,
    })
}

/// Remove a disk no box attaches.
pub fn remove_disk(name: &str) -> io::Result<()> {
    crate::core::absent_ok(std::fs::remove_file(disk_path(name)?))
}

/// `$XDG_STATE_HOME/pinfold/disks`.
pub(crate) fn disks_dir() -> io::Result<PathBuf> {
    Ok(crate::dirs::state_dir()?.join("disks"))
}

pub(crate) fn disk_path(name: &str) -> io::Result<PathBuf> {
    Ok(disks_dir()?.join(format!("{name}.ext4")))
}

/// `mkfs.ext4` options and a size in KiB for a read-only image of `dir`:
/// 4 KiB blocks, as `tree_size` counts them, an inode per entry, and 10%
/// and 16 MiB more for the rest of the metadata.
pub(crate) fn input_image(
    dir: &Path,
    cancel: Option<&AtomicBool>,
) -> io::Result<(Vec<String>, u64)> {
    let (kib, entries) = tree_size(dir, cancel)?;
    let options = ["-O", "^has_journal", "-b", "4096", "-N"]
        .map(String::from)
        .into_iter()
        .chain([(entries + 1024).to_string()])
        .collect();
    // A 256-byte inode per entry.
    Ok((options, kib + kib / 10 + entries / 4 + 16384))
}

/// A tree's KiB in 4 KiB blocks, its directories' entries included, and
/// its entries.
fn tree_size(dir: &Path, cancel: Option<&AtomicBool>) -> io::Result<(u64, u64)> {
    cancel.map_or(Ok(()), crate::core::pipe::check_cancel)?;
    // `.` and `..`, and each entry's record. Twice the records: a hashed
    // directory's leaf blocks may be half full.
    let (mut kib, mut entries, mut records) = (0, 1, 24);
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        records += (8 + entry.file_name().len() as u64).next_multiple_of(4);
        let metadata = entry.metadata()?;
        if metadata.is_dir() {
            let (inner_kib, inner_entries) = tree_size(&entry.path(), cancel)?;
            kib += inner_kib;
            entries += inner_entries;
        } else {
            kib += metadata.len().div_ceil(4096) * 4;
            entries += 1;
        }
        cancel.map_or(Ok(()), crate::core::pipe::check_cancel)?;
    }
    Ok((kib + (2 * records).div_ceil(4096) * 4, entries))
}
