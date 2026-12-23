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
pub(crate) use vz::boxes::sysctl_text;
pub use vz::boxes::{Box as Child, Prepared, describe, down, preflight, prepare, version};

/// How a requested stop left the VM (Transport).
pub enum Stopped {
    /// The guest synced and unmounted the box's disks.
    Clean,
    /// The unmount failed or went unanswered: why.
    Unclean(String),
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

/// One box's pids use, limit, and rejected forks.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct PidsStat {
    pub current: Option<u64>,
    pub limit: Option<u64>,
    pub rejected: Option<u64>,
}

/// A Disk's filesystem usage, read from its primary XFS superblock.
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
    /// Filesystem usage from the primary XFS superblock, when readable.
    pub usage: Option<DiskUsage>,
}

/// Metadata for one command, independent of the box's environment.
#[derive(Default)]
pub struct ExecContext<'a> {
    /// A project command's guest project root (`/work/<name>`).
    pub project_directory: Option<&'a Path>,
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

/// Whether a VM of the claim runs: the VM process holds an exclusive
/// `flock` on each image it writes (writable disks in its own state root,
/// `/tmp`, and recorded build images), for its whole life (Transport). A
/// missing image is held by none.
pub(crate) fn vm_alive(record: &ownership::Record) -> io::Result<bool> {
    // Records are host-wide: a box's disks are in its own state root,
    // `ROOT/boxes/KEY`'s `ROOT/disks`, not the caller's.
    let root = record.state_dir.parent().and_then(Path::parent);
    let images = record
        .disks
        .iter()
        .filter(|disk| !disk.readonly)
        .filter_map(|disk| Some(root?.join("disks").join(format!("{}.xfs", disk.name))))
        .chain([tmp_image(&record.state_dir)])
        .chain(record.images.iter().cloned());
    for image in images {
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
    let owner = (
        nix::unistd::getuid().as_raw(),
        nix::unistd::getgid().as_raw(),
    );
    vz::formatter::new_disk(&path, bytes, owner)
}

/// Grow `name`'s filesystem to its image's size in the formatter VM.
pub fn resize_disk(name: &str) -> io::Result<()> {
    vz::formatter::resize_image(&disk_path(name)?)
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

/// Run `argv` in the running box `generation` with inherited or given stdio, through
/// the box's exec service: it raises the command's `oom_score_adj` to
/// 1000, so the kernel's OOM killer takes a box process before init.
/// The process runs as the run's user, so box-created files stay the
/// host user's. TTY exec preserves the host's terminal identity.
pub fn exec(
    generation: &str,
    context: &ExecContext<'_>,
    argv: &[String],
) -> io::Result<ExitStatus> {
    let sockets = sockets::Sockets::open(generation)?;
    let deadline = Instant::now() + vsock::EXEC_DEADLINE;
    let connection = sockets.connect(deadline, context.cancel)?;
    let code = exec_transport::exec(&connection, context, argv)?;
    Ok(<ExitStatus as std::os::unix::process::ExitStatusExt>::from_raw((code & 0xff) << 8))
}

/// [`exec`] through this executable, for a caller that pipes its stdio.
pub fn exec_command(generation: &str, argv: &[String]) -> io::Result<std::process::Command> {
    let program = std::env::current_exe()?;
    let mut command = std::process::Command::new(program);
    command
        .process_group(0)
        .args(["box", "__exec", generation, "--"])
        .args(argv);
    Ok(command)
}

/// One box's OOM kills, memory and pids facts. `name` is the box
/// `list` names. Fields init cannot answer are `None`.
pub fn stat(name: &str) -> io::Result<BoxStat> {
    let record = record(name)?;
    let sockets = sockets::Sockets::open(&record.generation)?;
    let memory = record.described.and_then(|described| described.memory);
    let [current, peak, pids, pids_max, oom_kills, pids_rejected] = vsock::stat(&sockets)?;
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
            rejected: pids_rejected,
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
        boxes.extend(info(record, running));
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
            .and_then(|name| name.strip_suffix(".xfs"))
        else {
            continue;
        };
        let metadata = entry.metadata()?;
        disks.push(DiskInfo {
            name: name.to_string(),
            size: metadata.len(),
            allocated: metadata.blocks() * 512,
            usage: xfs_usage(&path),
        });
    }
    Ok(disks)
}

/// Usage from the superblock's counters, which are current after an
/// unmount. Free bytes include what XFS reserves for its metadata at mount,
/// which the guest's `df` counts as used; the inode total is `df`'s.
fn xfs_usage(path: &Path) -> Option<DiskUsage> {
    use std::os::unix::fs::{FileExt, OpenOptionsExt};
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW)
        .open(path)
        .ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    // struct xfs_dsb, big-endian, at the start of the image.
    let mut sb = [0u8; 152];
    file.read_exact_at(&mut sb, 0).ok()?;
    let u32_at = |offset: usize| u32::from_be_bytes(sb[offset..offset + 4].try_into().unwrap());
    let u64_at = |offset: usize| u64::from_be_bytes(sb[offset..offset + 8].try_into().unwrap());
    // sb_inprogress is set while mkfs.xfs runs.
    if &sb[0..4] != b"XFSB" || sb[126] != 0 {
        return None;
    }
    let block_size = u64::from(u32_at(4));
    let (blocks, log_start, log_blocks) = (u64_at(8), u64_at(48), u64::from(u32_at(96)));
    let (inodes_per_block_log, max_inode_percent) = (u32::from(sb[123]), u64::from(sb[127]));
    let (inodes, inodes_free, free_blocks) = (u64_at(128), u64_at(136), u64_at(144));
    // An internal log is not space the filesystem offers.
    let total_blocks = blocks.checked_sub(if log_start == 0 { 0 } else { log_blocks })?;
    if !(512..=65536).contains(&block_size)
        || free_blocks > total_blocks
        || inodes_free > inodes
        || inodes_per_block_log > 16
    {
        return None;
    }
    // XFS allocates inodes from free space, up to `imaxpct` of the
    // filesystem, as statfs counts them.
    let per_block = 1u64 << inodes_per_block_log;
    let mut inodes_total = inodes.checked_add(free_blocks.checked_mul(per_block)?)?;
    if max_inode_percent != 0 {
        let cap = (blocks.checked_mul(max_inode_percent)? / 100).checked_mul(per_block)?;
        inodes_total = inodes_total.min(cap);
    }
    Some(DiskUsage {
        used: (total_blocks - free_blocks).checked_mul(block_size)?,
        free: free_blocks.checked_mul(block_size)?,
        inodes_used: inodes - inodes_free,
        inodes_total: inodes_total.max(inodes),
    })
}

fn open_disk(name: &str) -> io::Result<Option<fs::File>> {
    match fs::File::open(disk_path(name)?) {
        Ok(image) => Ok(Some(image)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Whether a VM holds the disk, whatever the claims say: exclusively when
/// it is attached writable, shared when read-only.
pub(crate) fn disk_held(name: &str) -> io::Result<bool> {
    let Some(image) = open_disk(name)? else {
        return Ok(false);
    };
    Ok(ownership::try_flock(image, FlockArg::LockExclusiveNonblock)?.is_none())
}

/// Remove a disk no box attaches. False, removing nothing, while a VM
/// holds it.
pub fn remove_disk(name: &str) -> io::Result<bool> {
    let Some(image) = open_disk(name)? else {
        return Ok(true);
    };
    let Some(_held) = ownership::try_flock(image, FlockArg::LockExclusiveNonblock)? else {
        return Ok(false);
    };
    crate::core::absent_ok(fs::remove_file(disk_path(name)?))?;
    Ok(true)
}

/// `$XDG_STATE_HOME/pinfold/disks`.
pub(crate) fn disks_dir() -> io::Result<PathBuf> {
    Ok(crate::dirs::state_dir()?.join("disks"))
}

pub(crate) fn disk_path(name: &str) -> io::Result<PathBuf> {
    Ok(disks_dir()?.join(format!("{name}.xfs")))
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
