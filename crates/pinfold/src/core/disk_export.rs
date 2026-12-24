//! Explicit extraction from a read-only guest disk into a new host directory.

use std::collections::BTreeSet;
use std::ffi::CString;
use std::fs::{self, File};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use nix::errno::Errno;
use nix::fcntl::{AtFlags, OFlag, openat};
use nix::sys::stat::{Mode, fchmod, fstatat, mkdirat};
use nix::unistd::symlinkat;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};

use super::r#box::{Box, Shutdown, Signals, UpError};
use super::plan::{Disk, Plan};
use super::process::AsyncCommandGuard;
use super::runtime;
use crate::init::{ABORT, STREAM_DIR, STREAM_END, STREAM_EXECUTABLE, STREAM_FILE, STREAM_SYMLINK};

/// Limits of a disk export stream. The box's side is untrusted.
const ENTRIES: u64 = 65_536;
const PATH_BYTES: usize = 4096;
const METADATA_BYTES: u64 = 16 << 20;
pub(crate) const CONTENT_BYTES: u64 = 64 << 30;

/// The caller chooses files to cross; this operation never reads Pi policy.
pub fn run(name: &str, destination: &Path, image: Option<&str>) -> io::Result<i32> {
    let staging = Staging::new(destination)?;
    let nonce = super::random_hex()?;
    let plan = Plan {
        name: format!("export-{}", &nonce[..24]),
        labels: std::collections::BTreeMap::from([(
            super::clean::PROJECT_LABEL.to_string(),
            String::new(),
        )]),
        image: Some(
            image
                .unwrap_or("localhost/pinfold/profile-base:latest")
                .to_string(),
        ),
        cpus: Some(1),
        memory: Some("1G".to_string()),
        disks: vec![Disk {
            name: name.to_string(),
            guest: PathBuf::from("/export"),
            size: None,
            readonly: true,
        }],
        ..Plan::default()
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let result = runtime.block_on(async {
        let mut signals = Signals::with_hangup()?;
        let mut box_ = match Box::up_existing(&plan, &mut signals).await {
            Ok(box_) => box_,
            Err(UpError::Signal) => return Ok(128 + signals.last().unwrap_or(nix::sys::signal::Signal::SIGTERM) as i32),
            Err(error) => return Err(error.into()),
        };
        // An export is how a user moves data off a full Mac.
        box_.keep_awake().await;
        let args = ["/proc/self/exe".to_string(), "init".to_string(), "cp-send".to_string(), String::new(), "/export".to_string()];
        let mut command = runtime::exec_command(&box_.run_id, &args)?;
        command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
        let mut active_file = None;
        let spawned = tokio::process::Command::from(command)
            .kill_on_drop(true)
            .spawn_guarded();
        let copied = match spawned {
            Err(error) => Err(error),
            Ok(mut child) => {
                let mut output = child.stdout.take().expect("piped export stdout");
                let transfer = async {
                    if root_entry(&mut output).await? != STREAM_DIR {
                        return Err(io::Error::other("spec: export root is not a directory"));
                    }
                    receive(&staging.root, &mut output, &mut active_file, false).await?;
                    if !child.wait().await?.success() {
                        return Err(io::Error::other("failed: disk export helper failed"));
                    }
                    Ok(())
                };
                let result = tokio::select! {
                    result = tokio::time::timeout(Duration::from_secs(300), transfer) =>
                        result.unwrap_or_else(|_| Err(io::Error::other("limit: disk export transfer deadline"))),
                    _ = signals.recv() => Err(io::Error::new(io::ErrorKind::Interrupted, "disk export interrupted")),
                    _ = box_.ended() => Err(io::Error::other("failed: disk export box stopped")),
                };
                if result.is_err() {
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                }
                result
            }
        };
        let down = box_.down(Some(Shutdown::Signal.terminal())).await;
        // A cancelled async file operation can leave a blocking-pool write in
        // flight. Reclaim and close it before removing staging or publishing.
        if let Some(file) = active_file.take() { drop(file.into_std().await); }
        if copied.is_err() && let Err(error) = &down {
            eprintln!("pinfold disk export: teardown failed: {error}");
        }
        if copied.as_ref().is_err_and(|error| error.kind() == io::ErrorKind::Interrupted) {
            down?;
            return Ok(128 + signals.last().unwrap_or(nix::sys::signal::Signal::SIGTERM) as i32);
        }
        copied.map_err(|error| if error.kind() == io::ErrorKind::UnexpectedEof {
            io::Error::other("failed: truncated disk export stream")
        } else { error })?;
        down?;
        let pending = tokio::select! {
            biased;
            signal = signals.recv() => Some(signal),
            _ = std::future::ready(()) => None,
        };
        if let Some(signal) = pending { return Ok(128 + signal as i32); }
        Ok(0)
    });
    runtime.shutdown_background();
    if result.as_ref().is_ok_and(|code| *code == 0) {
        staging.publish()?;
    }
    result
}

struct Staging {
    parent: File,
    root: File,
    path: PathBuf,
    published: bool,
    name: CString,
    destination: CString,
}

impl Staging {
    fn new(destination: &Path) -> io::Result<Self> {
        let filename = destination
            .file_name()
            .filter(|name| !name.is_empty())
            .ok_or_else(|| io::Error::other("spec: export needs a new destination directory"))?;
        let destination_name = cstring(filename.as_bytes())?;
        let parent_path = fs::canonicalize(
            destination
                .parent()
                .filter(|path| !path.as_os_str().is_empty())
                .unwrap_or(Path::new(".")),
        )?;
        let parent = File::open(&parent_path)?;
        // A symlink is an existing destination too. The dirfd pins its parent.
        match fstatat(
            &parent,
            destination_name.as_c_str(),
            AtFlags::AT_SYMLINK_NOFOLLOW,
        ) {
            Ok(_) => {
                return Err(io::Error::other(
                    "destination-exists: export destination already exists",
                ));
            }
            Err(Errno::ENOENT) => {}
            Err(error) => return Err(error.into()),
        }
        let name = format!(".pinfold-export-{}", super::random_hex()?);
        let staging_name = cstring(name.as_bytes())?;
        mkdirat(&parent, staging_name.as_c_str(), Mode::S_IRWXU)?;
        let path = parent_path.join(&name);
        let root = match open_dir(&parent, &staging_name) {
            Ok(root) => root,
            Err(error) => {
                let _ = fs::remove_dir(&path);
                return Err(error);
            }
        };
        Ok(Self {
            parent,
            root,
            path,
            published: false,
            name: staging_name,
            destination: destination_name,
        })
    }

    fn publish(mut self) -> io::Result<()> {
        // Plain rename may replace an empty directory. The no-replace
        // operation also closes destination creation races. This promises
        // atomic visibility, not durability through a host crash.
        super::rename_with(
            &self.parent,
            &self.name,
            &self.destination,
            nix::libc::RENAME_EXCL,
        )
        .map_err(|error| {
            if error.kind() == io::ErrorKind::AlreadyExists {
                io::Error::other("destination-exists: export destination already exists")
            } else {
                error
            }
        })?;
        self.published = true;
        Ok(())
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        if !self.published
            && let Err(error) = fs::remove_dir_all(&self.path)
            && error.kind() != io::ErrorKind::NotFound
        {
            eprintln!("pinfold disk export: private staging cleanup failed");
        }
    }
}

pub(crate) fn cstring(bytes: &[u8]) -> io::Result<CString> {
    CString::new(bytes).map_err(|_| io::Error::other("spec: export path contains NUL"))
}

pub(crate) fn open_dir(parent: &File, name: &CString) -> io::Result<File> {
    let flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
    Ok(openat(parent, name.as_c_str(), flags, Mode::empty())?.into())
}

fn entry_parent(
    root: &File,
    path: &[u8],
    directories: &BTreeSet<Vec<u8>>,
) -> io::Result<(File, CString)> {
    let parts: Vec<_> = path.split(|byte| *byte == b'/').collect();
    if parts.len() > 256
        || parts
            .iter()
            .any(|part| part.is_empty() || *part == b"." || *part == b"..")
    {
        return Err(io::Error::other("spec: export path is not plain"));
    }
    // Exact declared ancestors prevent filesystem case folding or Unicode
    // normalization from merging byte-distinct guest paths.
    for (index, byte) in path.iter().enumerate() {
        if *byte == b'/' && !directories.contains(&path[..index]) {
            return Err(io::Error::other("spec: undeclared export parent"));
        }
    }
    let mut parent = root.try_clone()?;
    for part in &parts[..parts.len() - 1] {
        parent = open_dir(&parent, &cstring(part)?)?;
    }
    Ok((parent, cstring(parts[parts.len() - 1])?))
}

/// A length-prefixed path or target, counted against the metadata budget.
pub(crate) async fn bytes(
    input: &mut (impl AsyncRead + Unpin),
    metadata: &mut u64,
) -> io::Result<Vec<u8>> {
    let length = input.read_u32().await? as usize;
    if length == 0 || length > PATH_BYTES {
        return Err(io::Error::other("limit: export path length"));
    }
    let mut bytes = vec![0; length];
    input.read_exact(&mut bytes).await?;
    *metadata += length as u64;
    if *metadata > METADATA_BYTES {
        return Err(io::Error::other("limit: export metadata"));
    }
    Ok(bytes)
}

/// The type of the tree's root, the first entry `init cp-send` writes.
pub(crate) async fn root_entry(input: &mut (impl AsyncRead + Unpin)) -> io::Result<u8> {
    let tag = input.read_u8().await?;
    if bytes(input, &mut 0).await? != b"." {
        return Err(io::Error::other("spec: invalid copy stream root"));
    }
    Ok(tag)
}

/// Close the written file, reporting every write error, delayed ones on a
/// network filesystem included. `durable` also survives power loss, at about
/// 3 ms a file.
pub(crate) async fn finish_file(
    active_file: &mut Option<tokio::fs::File>,
    durable: bool,
) -> io::Result<()> {
    let file = active_file.as_mut().expect("active file");
    file.flush().await?;
    if durable {
        file.sync_all().await?;
    } else {
        let file = file.try_clone().await?.into_std().await;
        tokio::task::spawn_blocking(move || nix::unistd::fsync(&file))
            .await
            .map_err(io::Error::other)??;
    }
    drop(active_file.take().expect("active file").into_std().await);
    Ok(())
}

pub(crate) async fn receive(
    root: &File,
    input: &mut (impl AsyncRead + Unpin),
    active_file: &mut Option<tokio::fs::File>,
    durable: bool,
) -> io::Result<()> {
    let mut seen = BTreeSet::new();
    let mut directories = BTreeSet::new();
    let (mut metadata, mut content) = (0u64, 0u64);
    loop {
        let tag = input.read_u8().await?;
        if tag == ABORT {
            return Err(io::Error::other(match input.read_u8().await? {
                b's' => "spec: disk export contains a special file",
                _ => "failed: disk export helper failed",
            }));
        }
        if tag == STREAM_END {
            if input
                .read_u8()
                .await
                .is_err_and(|error| error.kind() == io::ErrorKind::UnexpectedEof)
            {
                return Ok(());
            }
            return Err(io::Error::other("spec: trailing export stream"));
        }
        if !matches!(
            tag,
            STREAM_DIR | STREAM_FILE | STREAM_EXECUTABLE | STREAM_SYMLINK
        ) {
            return Err(io::Error::other("spec: invalid export type"));
        }
        if seen.len() as u64 >= ENTRIES {
            return Err(io::Error::other("limit: export entries"));
        }
        let path = bytes(input, &mut metadata).await?;
        if !seen.insert(path.clone()) {
            return Err(io::Error::other("spec: duplicate export path"));
        }
        let (parent, name) = entry_parent(root, &path, &directories)?;
        match tag {
            STREAM_DIR => {
                let mode = Mode::from_bits_truncate(0o755);
                mkdirat(&parent, name.as_c_str(), mode)?;
                fchmod(open_dir(&parent, &name)?, mode)?;
                directories.insert(path);
            }
            STREAM_SYMLINK => {
                let target = bytes(input, &mut metadata).await?;
                symlinkat(cstring(&target)?.as_c_str(), &parent, name.as_c_str())?;
            }
            _ => {
                let size = input.read_u64().await?;
                content = content
                    .checked_add(size)
                    .filter(|size| *size <= CONTENT_BYTES)
                    .ok_or_else(|| io::Error::other("limit: export content"))?;
                let mode = Mode::from_bits_truncate(if tag == STREAM_EXECUTABLE {
                    0o755
                } else {
                    0o644
                });
                let flags = OFlag::O_WRONLY
                    | OFlag::O_CREAT
                    | OFlag::O_EXCL
                    | OFlag::O_NOFOLLOW
                    | OFlag::O_CLOEXEC;
                let file = File::from(openat(&parent, name.as_c_str(), flags, mode)?);
                fchmod(&file, mode)?;
                let file = active_file.insert(tokio::fs::File::from_std(file));
                if tokio::io::copy(&mut (&mut *input).take(size), file).await? != size {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
                finish_file(active_file, durable).await?;
            }
        }
    }
}
