//! The trusted Linux image job. Host inputs are read-only; output is bytes.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;

use nix::libc;
use nix::mount::MsFlags;
use serde::Deserialize;

use super::bootstrap;
use super::exec_wire::{FAILED, write_frame};
use super::{OCI_BYTES, READY, ROOT_BYTES};

/// What BuildKit's garbage collection keeps of the 24 GiB cache disk when a
/// builder starts. One build then adds at most a root and its OCI export on
/// the same disk, with room left for ingest.
const CACHE_KEEP_BYTES: u64 = 8 << 30;
const PATH: &str = "/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
const PROXY: &str = "http://127.0.0.1:3128";
const SOCKET: &str = "unix:///run/buildkit/buildkitd.sock";
const LOG_BYTES: usize = 64 * 1024;
const JSON_BYTES: u64 = 1024 * 1024;
/// The guest's own architecture, which every image it builds targets.
const ARCH: &str = "arm64";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Job {
    phase: Phase,
    cache: bool,
    build_args: BTreeMap<String, String>,
    labels: BTreeMap<String, String>,
    bases: Vec<Base>,
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Phase {
    Build,
    Convert,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Base {
    reference: String,
    digest: String,
    directory: String,
}

/// PID 1's exit would restart the guest, so after its last frame it waits
/// for the owner to stop the VM. A bare FAILED, with no end frame, first
/// closes the connection.
pub(super) fn boot() -> ! {
    let mut host = bootstrap::start("builder");
    if let Err(error) = run(&mut host) {
        let _ = fs::write("/sys/fs/cgroup/work/cgroup.kill", "1");
        nix::unistd::sync();
        let detail = last_log_bytes(error.to_string());
        let _ = write_frame(&mut host, FAILED, detail.as_bytes());
        drop(host);
    }
    loop {
        nix::unistd::pause();
    }
}

fn run(host: &mut UnixStream) -> io::Result<()> {
    // `/work`, open since before its first write, so a sync of it reports
    // every failed write back of file data, whoever synced before. Another
    // sync can take the report of a metadata write; ext4 then aborts its
    // journal and leaves it for the next mount to replay.
    let (request, control, work) = bootstrap::prepare(host)?;
    drop(control);
    bootstrap::mount(
        "tmpfs",
        Path::new("/run"),
        "tmpfs",
        MsFlags::MS_NOSUID | MsFlags::MS_NODEV,
        Some("mode=0755"),
    )?;
    fs::write(
        format!("{}/cgroup.subtree_control", bootstrap::WORK),
        "+pids +memory",
    )?;
    fs::create_dir(format!("{}/service", bootstrap::WORK))?;
    fs::create_dir(format!("{}/jobs", bootstrap::WORK))?;
    let relay = request.relay;
    let bytes = read_bounded("/input/job.json", "builder job metadata")?;
    let job: Job = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
    if relay == (job.phase == Phase::Convert) {
        return Err(io::Error::other("invalid builder egress role"));
    }
    bootstrap::image_job_capabilities()?;
    if relay {
        let relay = std::net::TcpListener::bind(super::pid1::RELAY_LISTEN)?;
        super::pid1::serve_relay(relay)?;
    }
    fs::create_dir("/run/docker")?;
    match fs::remove_dir_all("/work/oci") {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let log = Arc::new(Mutex::new(Tail::default()));
    let daemon_log = Arc::new(Mutex::new(Tail::default()));
    let mut daemon =
        Daemon::start(&job, Arc::clone(&daemon_log)).map_err(|error| failed(error, &daemon_log))?;
    let built = (|| {
        let mut build = frontend_command(&job)?;
        build.arg("--output").arg(if job.phase == Phase::Convert {
            "type=tar,dest=/work/root.tar"
        } else {
            "type=oci,dest=/work/oci,tar=false,oci-mediatypes=true"
        });
        logged(build, Arc::clone(&log))
    })();
    let pruning = if built.is_err() && relay {
        let mut prune = command("buildctl", false);
        prune.args(["prune", "--filter", "type==exec.cachemount"]);
        logged(prune, Arc::clone(&daemon_log))
    } else {
        Ok(())
    };
    let stopped = daemon.stop();
    stopped.map_err(|error| failed(error, &daemon_log))?;
    if let Err(error) = built {
        let detail = last_log_bytes(failed(error, &log).to_string());
        if let Err(error) = pruning {
            return Err(io::Error::other(format!(
                "{detail}\ncache cleanup failed: {error}"
            )));
        }
        return finish(host, work, relay, Some(&detail))
            .map_err(|error| io::Error::other(format!("{detail}\n{error}")));
    }
    let output = match job.phase {
        Phase::Build => Path::new("/work/oci"),
        Phase::Convert => {
            convert(Arc::clone(&log)).map_err(|error| failed(error, &log))?;
            Path::new("/work/root.ext4")
        }
    };
    // No RUN descendant may keep changing an output after its daemon exited.
    bootstrap::stop_work(None)?;
    bootstrap::sync(&work)?;
    let (files, limit) = match job.phase {
        Phase::Convert => (vec![(b'D', output.to_path_buf())], ROOT_BYTES),
        Phase::Build => {
            let mut blobs =
                fs::read_dir(output.join("blobs/sha256"))?.collect::<Result<Vec<_>, _>>()?;
            blobs.sort_by_key(|entry| entry.file_name());
            let mut files = vec![(b'I', output.join("index.json"))];
            files.extend(blobs.into_iter().map(|entry| (b'B', entry.path())));
            (files, OCI_BYTES)
        }
    };
    // Refuse before READY switches the receiver to the image stream.
    let mut total = 0_u64;
    let mut sized = Vec::with_capacity(files.len());
    for (kind, path) in files {
        let metadata = fs::symlink_metadata(&path)?;
        total = total
            .checked_add(metadata.len())
            .filter(|size| metadata.is_file() && *size <= limit)
            .ok_or_else(|| io::Error::other("resource: image output file"))?;
        sized.push((kind, path, metadata.len()));
    }
    write_frame(host, READY, &[])?;
    for (kind, path, size) in sized {
        send(host, kind, &path, size)?;
    }
    if job.phase == Phase::Build {
        fs::remove_dir_all(output)?;
    }
    finish(host, work, relay, None)
}

/// The JSON file at `path`, refused as `resource: {what}` above [`JSON_BYTES`].
fn read_bounded(path: &str, what: &str) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    File::open(path)?
        .take(JSON_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > JSON_BYTES {
        return Err(io::Error::other(format!("resource: {what}")));
    }
    Ok(bytes)
}

/// Its end frame lets the host keep the disk, so it follows a checked sync.
/// With `reclaim`, for a build's cache, a trim first returns freed blocks to
/// the host.
fn finish(
    host: &mut UnixStream,
    work: Vec<OwnedFd>,
    reclaim: bool,
    failure: Option<&str>,
) -> io::Result<()> {
    bootstrap::stop_work(None)?;
    bootstrap::sync(&work)?;
    if reclaim {
        work.iter().for_each(bootstrap::trim);
    }
    // A held descriptor would make the unmount EBUSY.
    drop(work);
    nix::mount::umount("/input")?;
    nix::mount::umount("/work")?;
    if let Some(detail) = failure {
        write_frame(host, FAILED, detail.as_bytes())?;
    }
    write_frame(host, b'E', b"{}")?;
    host.flush()
}

/// The last `LOG_BYTES` of `text`, from a character boundary.
fn last_log_bytes(mut text: String) -> String {
    let start = text.ceil_char_boundary(text.len().saturating_sub(LOG_BYTES));
    text.drain(..start);
    text
}

fn command(program: &str, proxy: bool) -> Command {
    let mut command = Command::new(program);
    command
        .env_clear()
        .env("PATH", PATH)
        .env("HOME", "/run")
        .env("DOCKER_CONFIG", "/run/docker")
        .env("BUILDKIT_HOST", SOCKET)
        .env("NO_PROXY", "")
        .env("no_proxy", "")
        .stdin(Stdio::null());
    if proxy {
        for name in ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"] {
            command.env(name, PROXY);
        }
    }
    // SAFETY: only async-signal-safe calls run between fork and exec. Writing
    // zero moves the writing child into the cgroup, including its descendants.
    unsafe {
        command.pre_exec(|| {
            let file = libc::open(
                c"/sys/fs/cgroup/work/service/cgroup.procs".as_ptr(),
                libc::O_WRONLY | libc::O_CLOEXEC,
            );
            if file < 0 {
                return Err(io::Error::last_os_error());
            }
            let written = libc::write(file, b"0".as_ptr().cast(), 1);
            let error = io::Error::last_os_error();
            libc::close(file);
            if written == 1 { Ok(()) } else { Err(error) }
        });
    }
    command
}

#[derive(Default)]
struct Tail {
    bytes: VecDeque<u8>,
    newlines: usize,
}

impl Tail {
    fn push(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.bytes.push_back(byte);
            self.newlines += usize::from(byte == b'\n');
            while self.bytes.len() > LOG_BYTES
                || self.newlines + usize::from(self.bytes.back() != Some(&b'\n')) > 40
            {
                self.newlines -= usize::from(self.bytes.pop_front() == Some(b'\n'));
            }
        }
    }

    fn text(&self) -> String {
        let bytes: Vec<_> = self.bytes.iter().copied().collect();
        last_log_bytes(String::from_utf8_lossy(&bytes).into_owned())
    }
}

fn failed(error: io::Error, log: &Mutex<Tail>) -> io::Error {
    let mut tail = log.lock().unwrap_or_else(|poison| poison.into_inner());
    if tail.bytes.is_empty() {
        return error;
    }
    if tail.bytes.back().copied() != Some(b'\n') {
        tail.push(b"\n");
    }
    // A resource refusal must retain its reason after progress diagnostics.
    tail.push(error.to_string().as_bytes());
    io::Error::other(tail.text())
}

struct Daemon {
    child: Child,
    reader: Option<thread::JoinHandle<io::Result<()>>>,
    stopped: bool,
}

impl Daemon {
    fn start(job: &Job, log: Arc<Mutex<Tail>>) -> io::Result<Self> {
        let (mut reader, writer) = io::pipe()?;
        let mut command = command("buildkitd", job.phase != Phase::Convert);
        command
            .args([
                "--addr",
                SOCKET,
                "--root",
                "/work/cache",
                "--oci-worker-snapshotter=overlayfs",
                "--oci-worker-net=host",
                "--containerd-worker=false",
            ])
            // BuildKit collects about a second after it starts, and after
            // each solve; this flag counts decimal megabytes.
            .arg(format!(
                "--oci-worker-gc-keepstorage={}",
                CACHE_KEEP_BYTES / 1_000_000
            ))
            .stdout(writer.try_clone()?)
            .stderr(writer);
        let child = command.spawn()?;
        drop(command);
        let (ready, started) = mpsc::sync_channel(1);
        let reader = thread::spawn(move || {
            let mut pending = Some(ready);
            let mut line = VecDeque::new();
            record(&mut reader, &log, |chunk| {
                for &byte in chunk {
                    line.push_back(byte);
                    if line.len() > 4096 {
                        line.pop_front();
                    }
                    if byte == b'\n' {
                        if pending.is_some()
                            && line
                                .make_contiguous()
                                .windows(b"running server".len())
                                .any(|word| word == b"running server")
                        {
                            let _ = pending.take().unwrap().send(());
                        }
                        line.clear();
                    }
                }
            })
        });
        let mut daemon = Self {
            child,
            reader: Some(reader),
            stopped: false,
        };
        if started.recv().is_err() {
            let _ = daemon.stop();
            return Err(io::Error::other("BuildKit exited before ready"));
        }
        Ok(daemon)
    }

    fn stop(&mut self) -> io::Result<()> {
        if self.stopped {
            return Ok(());
        }
        self.stopped = true;
        match nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(self.child.id() as i32),
            nix::sys::signal::Signal::SIGTERM,
        ) {
            Ok(()) | Err(nix::errno::Errno::ESRCH) => {}
            Err(error) => return Err(error.into()),
        }
        self.child.wait()?;
        bootstrap::stop_work(None)?;
        if let Some(reader) = self.reader.take() {
            reader
                .join()
                .map_err(|_| io::Error::other("BuildKit log reader panicked"))??;
        }
        Ok(())
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

/// Push everything `reader` yields into `log`, until its end.
fn record(
    reader: &mut io::PipeReader,
    log: &Mutex<Tail>,
    mut inspect: impl FnMut(&[u8]),
) -> io::Result<()> {
    let mut buffer = [0; 4096];
    loop {
        let count = reader.read(&mut buffer)?;
        if count == 0 {
            return Ok(());
        }
        let chunk = &buffer[..count];
        log.lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .push(chunk);
        inspect(chunk);
    }
}

fn logged(mut command: Command, log: Arc<Mutex<Tail>>) -> io::Result<()> {
    let (mut reader, writer) = io::pipe()?;
    command.stdout(writer.try_clone()?).stderr(writer);
    let child = command.spawn();
    drop(command);
    let mut child = child?;
    if let Err(error) = record(&mut reader, &log, |_| {}) {
        let _ = child.kill();
        let _ = child.wait();
        return Err(error);
    }
    let status = child.wait()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!("image job: {status}")))
    }
}

fn frontend_command(job: &Job) -> io::Result<Command> {
    let mut build = command("buildctl", job.phase != Phase::Convert);
    build.args([
        "build",
        "--frontend",
        "dockerfile.v0",
        // Presence suppresses caller #syntax forwarding in the pinned frontend.
        "--opt",
        "cmdline=",
    ]);
    if !job.cache {
        build.arg("--no-cache");
    }
    build.args([
        "--source-policy-file",
        "/input/source-policy.json",
        "--local",
        "context=/input/context",
        "--local",
        "dockerfile=/input/recipe",
        "--opt",
    ]);
    build
        .arg(format!("build-arg:TARGETARCH={ARCH}"))
        .arg("--opt")
        .arg(format!("platform=linux/{ARCH}"))
        .args(["--opt", "cgroup-parent=/work/jobs"]);
    for (name, value) in &job.build_args {
        build.arg("--opt").arg(format!("build-arg:{name}={value}"));
    }
    if job.phase != Phase::Convert {
        build.args(["--opt", "image-resolve-mode=pull"]);
        for name in ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"] {
            build.arg("--opt").arg(format!("build-arg:{name}={PROXY}"));
        }
        for name in ["NO_PROXY", "no_proxy"] {
            build.arg("--opt").arg(format!("build-arg:{name}="));
        }
    }
    for (key, value) in &job.labels {
        build.arg("--opt").arg(format!("label:{key}={value}"));
    }
    for (index, base) in job.bases.iter().enumerate() {
        if !base
            .directory
            .strip_prefix("/input/bases/")
            .is_some_and(|value| {
                !value.is_empty()
                    && value.len() <= 4
                    && value.bytes().all(|byte| byte.is_ascii_digit())
            })
        {
            return Err(io::Error::other("invalid local base directory"));
        }
        build
            .arg("--oci-layout")
            .arg(format!("base{index}={}", base.directory));
        build.arg("--opt").arg(format!(
            "context:{}=oci-layout://base{index}@{}",
            base.reference, base.digest
        ));
    }
    Ok(build)
}

/// A change to the root this makes needs a `CONVERTER` bump
/// (core/image/preparation/job.rs).
fn convert(log: Arc<Mutex<Tail>>) -> io::Result<()> {
    fs::create_dir("/work/tree")?;
    let mut tar = command("tar", false);
    // fsutil emits raw ACL xattrs. GNU tar's --acls would replace them when
    // its separate textual ACL headers are absent.
    tar.args([
        "--numeric-owner",
        "--same-owner",
        "--same-permissions",
        "--xattrs",
        "--xattrs-include=*",
        "-xpf",
        "/work/root.tar",
        "-C",
        "/work/tree",
    ]);
    logged(tar, Arc::clone(&log))?;
    let (blocks, entries) = tree_blocks(Path::new("/work/tree"), &mut BTreeSet::new())?;
    let kib = blocks.div_ceil(2);
    let size = kib
        .checked_add(kib / 10)
        .and_then(|size| size.checked_add(entries / 4))
        .and_then(|size| size.checked_add(16384))
        .and_then(|size| size.checked_mul(1024))
        .filter(|&size| size <= ROOT_BYTES)
        .ok_or_else(|| io::Error::other("resource: converted root size"))?;
    File::create("/work/root.ext4")?.set_len(size)?;
    let mut mkfs = command("mkfs.ext4", false);
    mkfs.args(["-q", "-F", "-m", "0", "-O", "^has_journal", "-N"])
        .arg((entries + 1024).to_string())
        .args(["-d", "/work/tree", "/work/root.ext4"]);
    logged(mkfs, log)
}

fn tree_blocks(path: &Path, seen: &mut BTreeSet<(u64, u64)>) -> io::Result<(u64, u64)> {
    let metadata = fs::symlink_metadata(path)?;
    if !seen.insert((metadata.dev(), metadata.ino())) {
        return Ok((0, 1));
    }
    let (mut blocks, mut entries) = (metadata.blocks(), 1_u64);
    if metadata.is_dir() {
        for entry in fs::read_dir(path)? {
            let (child_blocks, child_entries) = tree_blocks(&entry?.path(), seen)?;
            blocks = blocks
                .checked_add(child_blocks)
                .ok_or_else(|| io::Error::other("resource: root tree size"))?;
            entries = entries
                .checked_add(child_entries)
                .ok_or_else(|| io::Error::other("resource: root entry count"))?;
        }
    }
    Ok((blocks, entries))
}

/// Sends `path` as one frame: its `size`, checked before READY, and for a
/// blob its name. The host hashes what it receives, so the guest does not.
fn send(host: &mut UnixStream, kind: u8, path: &Path, size: u64) -> io::Result<()> {
    let header = if kind == b'B' {
        let name = path.file_name().and_then(|name| name.to_str());
        let name = name.ok_or_else(|| io::Error::other("image output name"))?;
        serde_json::json!({"digest": format!("sha256:{name}"), "size": size})
    } else {
        serde_json::json!({"size": size})
    };
    let file = File::open(path)?;
    write_frame(host, kind, &serde_json::to_vec(&header)?)?;
    let sent = io::copy(&mut file.take(size), host)?;
    if sent != size {
        return Err(io::Error::other("image output changed"));
    }
    Ok(())
}
