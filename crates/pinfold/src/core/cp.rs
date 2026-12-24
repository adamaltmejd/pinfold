//! Copy files, symlinks or directories between the host and a running box.
//! Box-to-host copies validate the untrusted guest stream under `disk_export`'s
//! rules and stage writes privately through pinned directory descriptors so
//! box-planted symlinks are never followed and failures never corrupt host paths.

use std::ffi::{CStr, CString, OsStr};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Stdio;

use nix::dir::Dir;
use nix::errno::Errno;
use nix::fcntl::{AT_FDCWD, AtFlags, OFlag, open, openat, readlinkat};
use nix::libc::{RENAME_EXCL, RENAME_SWAP};
use nix::sys::stat::{Mode, fchmod, fstat, fstatat, mkdirat};
use nix::unistd::{UnlinkatFlags, symlinkat, unlinkat};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::r#box::Signals;
use super::disk::header;
use super::disk_export::{self, CONTENT_BYTES, cstring, open_dir, root_entry};
use super::process::AsyncCommandGuard;
use super::runtime;
use crate::formatting::terminal_text;
use crate::init::{
    ABORT, CP_ROOT, STREAM_CHUNKED_FILE, STREAM_DIR, STREAM_END, STREAM_EXECUTABLE, STREAM_FILE,
    STREAM_SYMLINK, rename_needs_exchange,
};

pub struct CopyOptions<'a> {
    pub generation: &'a str,
    pub base: &'a str,
    pub force: bool,
}

pub enum Direction<'a> {
    FromBox {
        guest: &'a str,
        host: Option<&'a Path>,
    },
    ToBox {
        host: Option<&'a Path>,
        guest: &'a str,
    },
}

pub fn run(options: &CopyOptions<'_>, direction: Direction<'_>) -> io::Result<i32> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let result = rt.block_on(async {
        let mut signals = Signals::with_hangup()?;
        match direction {
            Direction::FromBox { guest, host: None } => {
                from_box_stdout(options, guest, &mut signals).await
            }
            Direction::FromBox {
                guest,
                host: Some(dest),
            } => from_box_path(options, guest, dest, &mut signals).await,
            Direction::ToBox { host, guest } => to_box(options, host, guest, &mut signals).await,
        }
    });
    rt.shutdown_background();
    result
}

struct SpawnedHelper {
    child: tokio::process::Child,
    stderr_task: tokio::task::JoinHandle<String>,
}

fn spawn_helper(
    generation: &str,
    args: &[String],
    stdin: Stdio,
    stdout: Stdio,
) -> io::Result<SpawnedHelper> {
    let mut command = runtime::exec_command(generation, args)?;
    command.stdin(stdin).stdout(stdout).stderr(Stdio::piped());
    let mut child = tokio::process::Command::from(command)
        .kill_on_drop(true)
        .spawn_guarded()?;
    let mut stderr = child.stderr.take().expect("piped cp helper stderr");
    let stderr_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        let _ = tokio::io::AsyncReadExt::take(&mut stderr, 4096)
            .read_to_end(&mut buf)
            .await;
        String::from_utf8_lossy(&buf).trim().to_string()
    });
    Ok(SpawnedHelper { child, stderr_task })
}

async fn from_box_stdout(
    options: &CopyOptions<'_>,
    guest: &str,
    signals: &mut Signals,
) -> io::Result<i32> {
    let args = [
        "/proc/self/exe".to_string(),
        "init".to_string(),
        "cp-send".to_string(),
        options.base.to_string(),
        guest.to_string(),
    ];
    let mut helper = spawn_helper(options.generation, &args, Stdio::null(), Stdio::piped())?;
    let mut output = helper.child.stdout.take().expect("piped cp-send stdout");
    let transfer = async {
        let tag = root_entry(&mut output).await?;
        if !matches!(tag, STREAM_FILE | STREAM_EXECUTABLE) {
            return Err(io::Error::other(
                "spec: cannot copy a directory or symlink to stdout",
            ));
        }
        let size = output.read_u64().await?;
        if size > CONTENT_BYTES {
            return Err(io::Error::other("limit: copy content"));
        }
        let mut stdout = tokio::io::stdout();
        if tokio::io::copy(&mut (&mut output).take(size), &mut stdout).await? != size {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        stdout.flush().await?;
        expect_end_async(&mut output).await?;
        if !helper.child.wait().await?.success() {
            return Err(io::Error::other("failed: copy helper failed"));
        }
        Ok(())
    };
    let result = tokio::select! {
        result = transfer => result,
        _ = signals.recv() => Err(io::Error::new(io::ErrorKind::Interrupted, "copy interrupted")),
    };
    if result.is_err() {
        let _ = helper.child.kill().await;
        let _ = helper.child.wait().await;
    }
    let detail = helper.stderr_task.await.unwrap_or_default();
    finish_result(result, &detail, false, signals)
}

async fn from_box_path(
    options: &CopyOptions<'_>,
    guest: &str,
    dest: &Path,
    signals: &mut Signals,
) -> io::Result<i32> {
    let (parent, target_name) = resolve_host_dest(dest, guest)?;
    match fstatat(
        &parent,
        target_name.as_c_str(),
        AtFlags::AT_SYMLINK_NOFOLLOW,
    ) {
        Ok(_) if !options.force => {
            return Err(io::Error::other(
                "destination-exists: destination already exists",
            ));
        }
        Ok(_) | Err(Errno::ENOENT) => {}
        Err(error) => return Err(error.into()),
    }

    let args = [
        "/proc/self/exe".to_string(),
        "init".to_string(),
        "cp-send".to_string(),
        options.base.to_string(),
        guest.to_string(),
    ];
    let mut helper = spawn_helper(options.generation, &args, Stdio::null(), Stdio::piped())?;
    let mut output = helper.child.stdout.take().expect("piped cp-send stdout");

    let staging_name = cstring(format!(".pinfold-cp-{}", super::random_hex()?).as_bytes())?;
    let mut staging = HostStaging {
        parent,
        name: staging_name,
        published: false,
    };
    let mut active_file: Option<tokio::fs::File> = None;

    let transfer = async {
        let tag = root_entry(&mut output).await?;
        match tag {
            STREAM_DIR => {
                mkdirat(&staging.parent, staging.name.as_c_str(), Mode::S_IRWXU)?;
                let root = open_dir(&staging.parent, &staging.name)?;
                disk_export::receive(&root, &mut output, &mut active_file).await?;
                fchmod(&root, Mode::from_bits_truncate(0o755))?;
            }
            STREAM_SYMLINK => {
                let target = disk_export::bytes(&mut output, &mut 0).await?;
                expect_end_async(&mut output).await?;
                symlinkat(
                    cstring(&target)?.as_c_str(),
                    &staging.parent,
                    staging.name.as_c_str(),
                )?;
            }
            STREAM_FILE | STREAM_EXECUTABLE => {
                let size = output.read_u64().await?;
                if size > CONTENT_BYTES {
                    return Err(io::Error::other("limit: copy content"));
                }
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
                let file = File::from(openat(
                    &staging.parent,
                    staging.name.as_c_str(),
                    flags,
                    mode,
                )?);
                fchmod(&file, mode)?;
                let file = active_file.insert(tokio::fs::File::from_std(file));
                if tokio::io::copy(&mut (&mut output).take(size), file).await? != size {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
                file.sync_all().await?;
                drop(
                    active_file
                        .take()
                        .expect("active copy file")
                        .into_std()
                        .await,
                );
                expect_end_async(&mut output).await?;
            }
            _ => return Err(io::Error::other("spec: invalid copy entry type")),
        }
        if !helper.child.wait().await?.success() {
            return Err(io::Error::other("failed: copy helper failed"));
        }
        Ok(())
    };

    let result = tokio::select! {
        result = transfer => result,
        _ = signals.recv() => Err(io::Error::new(io::ErrorKind::Interrupted, "copy interrupted")),
    };
    if let Some(file) = active_file.take() {
        drop(file.into_std().await);
    }
    if result.is_err() {
        let _ = helper.child.kill().await;
        let _ = helper.child.wait().await;
    }
    let detail = helper.stderr_task.await.unwrap_or_default();
    let code = finish_result(result, &detail, false, signals)?;
    if code == 0 {
        staging.publish(&target_name, options.force)?;
    }
    Ok(code)
}

async fn to_box(
    options: &CopyOptions<'_>,
    host: Option<&Path>,
    guest: &str,
    signals: &mut Signals,
) -> io::Result<i32> {
    let source_name = match host {
        None => String::new(),
        Some(src) => {
            let meta = fs::symlink_metadata(src)?;
            let kind = meta.file_type();
            if !kind.is_dir() && !kind.is_symlink() && !kind.is_file() {
                return Err(io::Error::other("spec: source is a special file"));
            }
            src.file_name()
                .and_then(|n| n.to_str())
                .filter(|n| !n.is_empty() && *n != "." && *n != "..")
                .unwrap_or("")
                .to_string()
        }
    };
    let args = [
        "/proc/self/exe".to_string(),
        "init".to_string(),
        "cp-recv".to_string(),
        options.base.to_string(),
        guest.to_string(),
        source_name,
        if options.force { "1" } else { "0" }.to_string(),
    ];
    let mut helper = spawn_helper(options.generation, &args, Stdio::piped(), Stdio::null())?;
    let mut stdin = helper.child.stdin.take().expect("piped cp-recv stdin");

    let src_owned = host.map(Path::to_path_buf);
    let transfer = async move {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<io::Result<Vec<u8>>>(8);
        let producer = tokio::task::spawn_blocking(move || {
            let mut writer = ChannelWriter(tx);
            let res = match src_owned {
                None => send_host_stdin(&mut writer),
                Some(ref path) => cstring(path.as_os_str().as_bytes()).and_then(|name| {
                    send_host_entry(AT_FDCWD, &name, Path::new(CP_ROOT), &mut writer)
                }),
            };
            if let Err(error) = res.and_then(|()| writer.write_all(&[STREAM_END])) {
                let _ = writer.0.blocking_send(Err(error));
            }
        });
        let mut early_eof = false;
        while let Some(chunk) = rx.recv().await {
            let bytes = chunk?;
            if let Err(error) = stdin.write_all(&bytes).await {
                if error.kind() == io::ErrorKind::BrokenPipe {
                    early_eof = true;
                    break;
                }
                drop(rx);
                drop(stdin);
                return Err(error);
            }
        }
        // Drop rx before awaiting anything so a blocked producer wakes up
        // immediately instead of deadlocking when the guest exits early.
        drop(rx);
        let _ = stdin.shutdown().await;
        drop(stdin);
        if !early_eof {
            let _ = producer.await;
        }
        if !helper.child.wait().await?.success() {
            return Err(io::Error::other("failed: copy helper failed"));
        }
        Ok(())
    };

    let result = tokio::select! {
        result = transfer => result,
        _ = signals.recv() => Err(io::Error::new(io::ErrorKind::Interrupted, "copy interrupted")),
    };
    let detail = helper.stderr_task.await.unwrap_or_default();
    finish_result(result, &detail, true, signals)
}

struct ChannelWriter(tokio::sync::mpsc::Sender<io::Result<Vec<u8>>>);

impl Write for ChannelWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        self.0
            .blocking_send(Ok(buf.to_vec()))
            .map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn send_host_stdin(out: &mut impl Write) -> io::Result<()> {
    header(out, STREAM_CHUNKED_FILE, Path::new(CP_ROOT))?;
    out.write_all(&0o644u32.to_be_bytes())?;
    let mut stdin = io::stdin().lock();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = stdin.read(&mut buf)?;
        if n == 0 {
            break;
        }
        out.write_all(&(n as u32).to_be_bytes())?;
        out.write_all(&buf[..n])?;
    }
    out.write_all(&0u32.to_be_bytes())
}

/// Send the host entry `name` of `dir` as `path`, strictly through pinned
/// directory descriptors and `O_NOFOLLOW`, so a concurrent rename inside a
/// share can never redirect a read outside the directory tree. Files become
/// 0644 or 0755 by their executable bit, directories 0755.
fn send_host_entry(
    dir: BorrowedFd<'_>,
    name: &CStr,
    path: &Path,
    out: &mut impl Write,
) -> io::Result<()> {
    let stat = fstatat(dir, name, AtFlags::AT_SYMLINK_NOFOLLOW)?;
    match stat.st_mode & nix::libc::S_IFMT {
        nix::libc::S_IFDIR => {
            let child = open_dir_cstr(dir, name)?;
            header(out, STREAM_DIR, path)?;
            out.write_all(&0o755u32.to_be_bytes())?;
            let mut iter = Dir::from_fd(child.try_clone()?.into())?;
            for entry in iter.iter() {
                let entry = entry?;
                let name = entry.file_name();
                if name != c"." && name != c".." {
                    let path = path.join(OsStr::from_bytes(name.to_bytes()));
                    send_host_entry(child.as_fd(), name, &path, out)?;
                }
            }
        }
        nix::libc::S_IFLNK => {
            let target = readlinkat(dir, name)?;
            header(out, STREAM_SYMLINK, path)?;
            out.write_all(&(target.len() as u32).to_be_bytes())?;
            out.write_all(target.as_bytes())?;
        }
        nix::libc::S_IFREG => {
            let flags = OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC;
            let mut file = File::from(openat(dir, name, flags, Mode::empty())?);
            let metadata = file.metadata()?;
            if !metadata.is_file() {
                return Err(io::Error::other("spec: copy source changed type"));
            }
            let executable = metadata.permissions().mode() & 0o111 != 0;
            let mode: u32 = if executable { 0o755 } else { 0o644 };
            let size = metadata.len();
            header(out, STREAM_FILE, path)?;
            out.write_all(&mode.to_be_bytes())?;
            out.write_all(&size.to_be_bytes())?;
            if io::copy(&mut Read::by_ref(&mut file).take(size), out)? != size {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
        }
        _ => return Err(io::Error::other("spec: source contains a special file")),
    }
    Ok(())
}

fn open_dir_cstr(parent: impl AsFd, name: &CStr) -> io::Result<File> {
    let flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
    Ok(openat(parent, name, flags, Mode::empty())?.into())
}

/// Resolve a host destination without following a symlink at `dest`.
/// Only a real directory at `dest` is entered; a symlink at `dest` is treated
/// as an existing non-directory target inside `dest`'s parent.
fn resolve_host_dest(dest: &Path, guest: &str) -> io::Result<(File, CString)> {
    if fs::symlink_metadata(dest).is_ok_and(|meta| meta.file_type().is_dir()) {
        let flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
        let parent = File::from(open(dest, flags, Mode::empty())?);
        let trimmed = guest.trim_end_matches('/');
        let base = Path::new(trimmed)
            .file_name()
            .filter(|name| !name.is_empty() && *name != "." && *name != "..")
            .ok_or_else(|| {
                io::Error::other(
                    "spec: cannot infer destination filename from guest path; specify a destination name",
                )
            })?;
        return Ok((parent, cstring(base.as_bytes())?));
    }
    let filename = dest
        .file_name()
        .filter(|name| !name.is_empty())
        .ok_or_else(|| io::Error::other("spec: invalid destination path"))?;
    let parent_path = fs::canonicalize(
        dest.parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or(Path::new(".")),
    )?;
    let flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
    let parent = File::from(open(&parent_path, flags, Mode::empty())?);
    Ok((parent, cstring(filename.as_bytes())?))
}

/// Remove `name` under pinned `parent`, a directory with its contents,
/// without following any symlink, entering a mount or re-resolving any
/// ancestor by path.
fn remove_at(parent: &File, name: &CStr) -> io::Result<()> {
    let stat = match fstatat(parent, name, AtFlags::AT_SYMLINK_NOFOLLOW) {
        // On exFAT, removing a file also removes its listed `._` twin.
        Err(Errno::ENOENT) => return Ok(()),
        stat => stat?,
    };
    if (stat.st_mode & nix::libc::S_IFMT) != nix::libc::S_IFDIR {
        return Ok(unlinkat(parent, name, UnlinkatFlags::NoRemoveDir)?);
    }
    if stat.st_dev != fstat(parent)?.st_dev {
        return Err(io::Error::other("it holds a mount"));
    }
    let child = open_dir_cstr(parent, name)?;
    let mut entries = Vec::new();
    for entry in Dir::from_fd(child.try_clone()?.into())?.iter() {
        let entry = entry?;
        let name = entry.file_name();
        if name != c"." && name != c".." {
            entries.push(name.to_owned());
        }
    }
    for entry in entries {
        remove_at(&child, &entry)?;
    }
    Ok(unlinkat(parent, name, UnlinkatFlags::RemoveDir)?)
}

struct HostStaging {
    parent: File,
    name: CString,
    published: bool,
}

impl HostStaging {
    /// Rename the staged copy to `target`, without following a symlink there
    /// or re-resolving `parent` by path. An old target stays whole until the
    /// copy takes its place.
    fn publish(&mut self, target: &CStr, force: bool) -> io::Result<()> {
        if !force {
            super::rename_with(&self.parent, &self.name, target, RENAME_EXCL).map_err(|error| {
                if error.kind() == io::ErrorKind::AlreadyExists {
                    io::Error::other("destination-exists: destination already exists")
                } else {
                    error
                }
            })?;
            self.published = true;
            return Ok(());
        }
        match super::rename_with(&self.parent, &self.name, target, 0) {
            Err(error) if rename_needs_exchange(&error) => {
                self.exchange(target)?;
                // The staging name now holds the old target.
                self.published = true;
                remove_at(&self.parent, &self.name).map_err(|error| {
                    io::Error::other(format!(
                        "copied, but could not remove the old destination, now {}: {error}",
                        self.name.to_string_lossy()
                    ))
                })
            }
            result => {
                self.published = result.is_ok();
                result
            }
        }
    }

    fn exchange(&self, target: &CStr) -> io::Result<()> {
        let rename = |old: &CStr, new: &CStr| super::rename_with(&self.parent, old, new, 0);
        match super::rename_with(&self.parent, &self.name, target, RENAME_SWAP) {
            // exFAT and some network filesystems cannot swap.
            Err(error) if error.raw_os_error() == Some(nix::libc::ENOTSUP) => {
                let aside = cstring(&[self.name.to_bytes(), b"-old"].concat())?;
                rename(target, &aside)?;
                if let Err(error) = rename(&self.name, target) {
                    rename(&aside, target)?;
                    return Err(error);
                }
                rename(&aside, &self.name)
            }
            result => result,
        }
    }
}

impl Drop for HostStaging {
    fn drop(&mut self) {
        if !self.published {
            let _ = remove_at(&self.parent, &self.name);
        }
    }
}

fn abort_error(code: u8) -> io::Error {
    io::Error::other(match code {
        b's' => "spec: source contains a special file",
        _ => "failed: copy helper failed",
    })
}

async fn expect_end_async(input: &mut (impl tokio::io::AsyncRead + Unpin)) -> io::Result<()> {
    let tag = input.read_u8().await?;
    if tag == ABORT {
        return Err(abort_error(input.read_u8().await?));
    }
    if tag != STREAM_END {
        return Err(io::Error::other("spec: expected end of copy stream"));
    }
    if input
        .read_u8()
        .await
        .is_err_and(|error| error.kind() == io::ErrorKind::UnexpectedEof)
    {
        return Ok(());
    }
    Err(io::Error::other("spec: trailing copy stream"))
}

fn finish_result(
    result: io::Result<()>,
    detail: &str,
    allow_guest_exists: bool,
    signals: &Signals,
) -> io::Result<i32> {
    match result {
        Ok(()) => Ok(0),
        Err(error) if error.kind() == io::ErrorKind::Interrupted => {
            Ok(128 + signals.last().unwrap_or(nix::sys::signal::Signal::SIGTERM) as i32)
        }
        Err(error) => {
            let trimmed = detail
                .strip_prefix("pinfold init cp-send: ")
                .or_else(|| detail.strip_prefix("pinfold init cp-recv: "))
                .unwrap_or(detail);
            if !trimmed.is_empty()
                && (error.kind() == io::ErrorKind::UnexpectedEof
                    || error.to_string().starts_with("failed:"))
            {
                if allow_guest_exists && trimmed.starts_with("destination-exists:") {
                    return Err(io::Error::other(terminal_text(trimmed)));
                }
                // Prefix untrusted guest diagnostics so box stderr cannot forge
                // host-side refusal tokens.
                return Err(io::Error::other(format!("box: {}", terminal_text(trimmed))));
            }
            if error.kind() == io::ErrorKind::UnexpectedEof {
                return Err(io::Error::other("failed: truncated copy stream"));
            }
            Err(error)
        }
    }
}
