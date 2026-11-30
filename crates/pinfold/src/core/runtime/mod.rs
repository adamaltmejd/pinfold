//! Box runtimes: one per OS, behind a trait. Both are pinfold's own VMs:
//! a box is its ownership claim, and its VM runs while the images the
//! claim records are locked (Transport).

pub(crate) mod boot;
pub(crate) mod exec_transport;
#[cfg(target_os = "linux")]
pub mod firecracker;
pub(crate) mod sockets;
pub(crate) mod terminal;
pub(crate) mod vsock;
#[cfg(target_os = "macos")]
pub(crate) mod vz;

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::os::fd::BorrowedFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use nix::fcntl::FlockArg;

use crate::core::disk::{Directory, Fill, Seeding};
use crate::core::ownership;
use crate::core::plan::{Env, Plan, Values};
use crate::core::proxy::{NO_PROXY, PROXY_URL};

/// The box runtime for this OS: VZ on macOS, Firecracker on Linux, the
/// only targets pinfold builds for.
pub fn runtime() -> &'static dyn Runtime {
    #[cfg(target_os = "linux")]
    return &firecracker::Firecracker;
    #[cfg(target_os = "macos")]
    return &vz::boxes::Vz;
}

/// What `box up` holds for its box: the VM it runs itself on Linux, the
/// VM it drives through VZ on macOS. Each has `ready`, `wait`, `down` and
/// `abort`.
#[cfg(target_os = "linux")]
pub use firecracker::{Prepared, Vm as Child, prepare};
#[cfg(target_os = "macos")]
pub use vz::boxes::{Box as Child, Prepared, prepare};

/// Start the box: boot applies initial fills before generated mounts and
/// seeds before ready.
#[allow(clippy::too_many_arguments)]
pub fn start(
    prepared: Prepared,
    plan: &Plan,
    values: &Values,
    proxy_socket: Option<&Path>,
    fills: &[Fill],
    seeding: Option<&Seeding>,
    directories: &[Directory],
) -> io::Result<Child> {
    Child::up(
        prepared,
        plan,
        values,
        proxy_socket,
        fills,
        seeding,
        directories,
    )
}

/// Turn a failed spawn into pinfold's message. A missing binary is named as
/// missing; any other failure names the program and keeps the OS text.
#[cfg(target_os = "linux")]
pub(crate) fn spawn_error(program: &str, error: io::Error) -> io::Error {
    if error.kind() == io::ErrorKind::NotFound {
        io::Error::new(
            error.kind(),
            format!("{program} is not installed or not on PATH"),
        )
    } else {
        io::Error::new(error.kind(), format!("{program}: {error}"))
    }
}

/// Run `argv` with stdin closed and return its stdout. A failed run's error
/// names the command and carries its stderr; a failed spawn keeps its kind.
#[cfg(target_os = "linux")]
pub(crate) fn output(argv: &[&str]) -> io::Result<Vec<u8>> {
    use crate::core::process::CommandGuard;
    let (program, arguments) = argv.split_first().expect("argv is never empty");
    let output = std::process::Command::new(program)
        .args(arguments)
        .stdin(std::process::Stdio::null())
        .output_guarded()
        .map_err(|error| spawn_error(program, error))?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "{}: {}",
            argv.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(output.stdout)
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
    pub memory_limit: Option<u64>,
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
    pub limit: Option<u64>,
}

/// One box's pids use and limit.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct PidsStat {
    pub current: Option<u64>,
    pub limit: Option<u64>,
}

/// One disk the runtime stores.
#[derive(Debug, Clone)]
pub struct DiskInfo {
    pub name: String,
    /// The disk's size in bytes.
    pub size: u64,
    /// The host blocks its image holds, in bytes.
    pub allocated: u64,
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
        memory_limit: Some(boot::memory_mib(described.memory.as_deref()) << 20),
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

/// Wait, up to `wait`, until no VM of the claim `name` runs.
pub(crate) fn wait_released(name: &str, wait: Duration) -> io::Result<()> {
    let deadline = Instant::now() + wait;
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

/// One OS's box runtime. Its inventory is pinfold's own claims, which no
/// runtime is asked about, so nothing can stall it. Command lines and VM
/// configurations are built as data.
pub trait Runtime: Sync {
    /// Refuse a host the runtime cannot serve, before `up` or a build
    /// creates any state.
    fn preflight(&self) -> io::Result<()>;

    /// Wait for the VM of an owner that is gone to end, before its claim
    /// is retired.
    fn down(&self, name: &str) -> io::Result<()>;

    /// Create an empty disk of `bytes`.
    fn create_disk(&self, name: &str, bytes: u64) -> io::Result<()>;

    /// The runtime's name and the isolation it gives each box, for `doctor`.
    fn describe(&self) -> &'static str;

    /// The box runtime's version.
    fn version(&self) -> io::Result<String>;

    /// The box as inventory observes it after init's ready protocol. The
    /// caller publishes ready only after this succeeds.
    fn finish_start(&self, name: &str) -> io::Result<BoxInfo> {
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
    fn exec(
        &self,
        name: &str,
        context: &ExecContext<'_>,
        argv: &[String],
    ) -> io::Result<ExitStatus> {
        let sockets = sockets::Sockets::open(&record(name)?.generation)?;
        let code = vsock::exec(&sockets, context, argv)?;
        Ok(<ExitStatus as std::os::unix::process::ExitStatusExt>::from_raw((code & 0xff) << 8))
    }

    /// `box exec` of this executable, for a caller that pipes its stdio.
    fn exec_command(&self, name: &str, argv: &[String]) -> io::Result<std::process::Command> {
        #[cfg(target_os = "linux")]
        let program = PathBuf::from("/proc/self/exe");
        #[cfg(target_os = "macos")]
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
    fn stat(&self, name: &str) -> io::Result<BoxStat> {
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
                limit: Some(boot::memory_mib(memory.as_deref()) << 20),
            },
            pids: PidsStat {
                current: pids,
                limit: pids_max,
            },
        })
    }

    /// pinfold's own described claims, running while their VM lives.
    /// Advisory: mutation must recheck the relevant claims.
    fn list(&self) -> io::Result<Vec<BoxInfo>> {
        let mut boxes = Vec::new();
        for result in ownership::record_results()? {
            let record = match result {
                Ok(record) => record,
                Err(error) => {
                    eprintln!("pinfold: box inventory: {error}");
                    continue;
                }
            };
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

    fn inspect(&self, name: &str) -> io::Result<Option<BoxInfo>> {
        ownership::record(name)?.map_or(Ok(None), known_info)
    }

    /// Every disk in this state root.
    fn list_disks(&self) -> io::Result<Vec<DiskInfo>> {
        list_disk_images()
    }

    /// Remove a disk no box attaches.
    fn remove_disk(&self, name: &str) -> io::Result<()> {
        crate::core::absent_ok(std::fs::remove_file(disk_path(name)?))
    }

    /// Make the writes a box finished on the disk durable on the host.
    /// Each guest write the VMM completed is in the image file, and VZ's
    /// full synchronization makes guest flushes durable; this makes the
    /// image's own data and metadata so.
    fn sync_disk(&self, name: &str) -> io::Result<()> {
        std::fs::File::open(disk_path(name)?)?.sync_all()
    }
}

/// The `/tmp` scratch image's size (Always applied).
pub(crate) const TMP_BYTES: u64 = 64 << 30;

/// `mkfs.ext4`'s options for a `/tmp` image, before its device. No journal:
/// the contents go with the box, and one would allocate on every start.
pub(crate) const TMP_MKFS_OPTIONS: [&str; 6] = ["-q", "-F", "-m", "0", "-O", "^has_journal"];

/// `mkfs.ext4`'s options for a new disk, its root the user's, before its
/// device. Inode tables and the journal initialize lazily, so the image
/// stays sparse.
pub(crate) fn disk_mkfs_options() -> Vec<String> {
    let (uid, gid) = (nix::unistd::getuid(), nix::unistd::getgid());
    ["-q", "-F", "-m", "0", "-E"]
        .map(String::from)
        .into_iter()
        .chain([format!(
            "lazy_itable_init=1,lazy_journal_init=1,root_owner={uid}:{gid}"
        )])
        .collect()
}

/// `$XDG_STATE_HOME/pinfold/disks`.
fn disks_dir() -> io::Result<PathBuf> {
    Ok(crate::dirs::state_dir()?.join("disks"))
}

pub(crate) fn disk_path(name: &str) -> io::Result<PathBuf> {
    Ok(disks_dir()?.join(format!("{name}.ext4")))
}

/// Every disk image in this state root.
fn list_disk_images() -> io::Result<Vec<DiskInfo>> {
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
        });
    }
    Ok(disks)
}

/// A failure after which a VM may still run and hold its images: VZ never
/// confirmed its stop. The caller keeps the claim and the images, so
/// recovery can probe them (Transport).
#[derive(Debug)]
pub(crate) struct Unconfirmed(pub String);

impl std::fmt::Display for Unconfirmed {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for Unconfirmed {}

pub(crate) fn unconfirmed(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|inner| inner.is::<Unconfirmed>())
}

/// A new sparse image of `bytes`, mode 0600, that `format` makes ext4. The
/// image is closed before `format` runs, and removed if it fails, unless
/// the formatter's stop is [`Unconfirmed`].
fn create_disk_image(
    name: &str,
    bytes: u64,
    format: impl FnOnce(&Path) -> io::Result<()>,
) -> io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let path = disk_path(name)?;
    std::fs::create_dir_all(path.parent().expect("a disk path has a directory"))?;
    let made = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)?
        .set_len(bytes)
        .and_then(|()| format(&path));
    if made.as_ref().is_err_and(|error| !unconfirmed(error)) {
        let _ = std::fs::remove_file(&path);
    }
    made
}

/// The box's environment in order, a later entry winning: the spec's, a
/// `from` entry's value from `values` under the entry's key, then the
/// always-applied variables.
fn guest_vars(plan: &Plan, values: &Values) -> Vec<(String, OsString)> {
    let mut vars: Vec<(String, OsString)> = plan
        .env
        .iter()
        .filter_map(|(name, value)| {
            let value = match value {
                Env::Exact(value) => Some(OsString::from(value)),
                Env::Secret { .. } => values.get(&value.source()?.ok()?).map(OsString::from),
            };
            Some((name.clone(), value?))
        })
        .collect();
    // Node's fetch reads the proxy variables only with this set. These
    // override any spec entries with the same names.
    vars.push(("NODE_USE_ENV_PROXY".into(), "1".into()));
    if plan.egress.is_some() {
        vars.push(("HTTPS_PROXY".into(), PROXY_URL.into()));
        vars.push(("http_proxy".into(), PROXY_URL.into()));
        for name in ["NO_PROXY", "no_proxy"] {
            vars.push((name.into(), NO_PROXY.into()));
        }
    }
    vars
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
