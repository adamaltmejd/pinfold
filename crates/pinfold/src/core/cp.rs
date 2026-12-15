//! Copy files, symlinks or directories between the host and a running box.
//! Box-to-host copies validate the untrusted guest stream under `disk_export`'s
//! rules and stage writes privately so failures never corrupt host paths.

use std::ffi::CString;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use nix::errno::Errno;
use nix::fcntl::{AtFlags, OFlag, openat, renameat};
use nix::sys::stat::{Mode, fchmod, fstatat, mkdirat};
use nix::unistd::symlinkat;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::r#box::Signals;
use super::disk_export::{self, CONTENT_BYTES, cstring, open_dir};
use super::process::AsyncCommandGuard;
use super::runtime;
use crate::formatting::terminal_text;
use crate::init::{
    ABORT, STREAM_CHUNKED_FILE, STREAM_DIR, STREAM_END, STREAM_EXECUTABLE, STREAM_FILE,
    STREAM_SYMLINK,
};

const TRANSFER_DEADLINE: Duration = Duration::from_secs(300);

pub struct CopyOptions<'a> {
    pub box_name: &'a str,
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
    let mut command = runtime::exec_command(options.box_name, &args)?;
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = tokio::process::Command::from(command)
        .kill_on_drop(true)
        .spawn_guarded()?;
    let mut output = child.stdout.take().expect("piped cp-send stdout");
    let mut stderr = child.stderr.take().expect("piped cp-send stderr");
    let stderr_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        let _ = tokio::io::AsyncReadExt::take(&mut stderr, 4096)
            .read_to_end(&mut buf)
            .await;
        String::from_utf8_lossy(&buf).trim().to_string()
    });
    let transfer = async {
        let tag = output.read_u8().await?;
        if tag == ABORT {
            return Err(abort_error(output.read_u8().await?));
        }
        let mut metadata = 0u64;
        let path = disk_export::bytes(&mut output, &mut metadata).await?;
        if path != b"." {
            return Err(io::Error::other("spec: invalid copy stream root"));
        }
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
        if !child.wait().await?.success() {
            return Err(io::Error::other("failed: copy helper failed"));
        }
        Ok(())
    };
    let result = tokio::select! {
        result = tokio::time::timeout(TRANSFER_DEADLINE, transfer) =>
            result.unwrap_or_else(|_| Err(io::Error::other("limit: copy transfer deadline"))),
        _ = signals.recv() => Err(io::Error::new(io::ErrorKind::Interrupted, "copy interrupted")),
    };
    if result.is_err() {
        let _ = child.kill().await;
        let _ = child.wait().await;
    }
    let detail = stderr_task.await.unwrap_or_default();
    finish_result(result, &detail, signals)
}

async fn from_box_path(
    options: &CopyOptions<'_>,
    guest: &str,
    dest: &Path,
    signals: &mut Signals,
) -> io::Result<i32> {
    let (parent_path, target_name) = resolve_host_dest(dest, guest)?;
    let parent = File::open(&parent_path)?;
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
    let mut command = runtime::exec_command(options.box_name, &args)?;
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = tokio::process::Command::from(command)
        .kill_on_drop(true)
        .spawn_guarded()?;
    let mut output = child.stdout.take().expect("piped cp-send stdout");
    let mut stderr = child.stderr.take().expect("piped cp-send stderr");
    let stderr_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        let _ = tokio::io::AsyncReadExt::take(&mut stderr, 4096)
            .read_to_end(&mut buf)
            .await;
        String::from_utf8_lossy(&buf).trim().to_string()
    });

    let staging_name_str = format!(".pinfold-cp-{}", super::random_hex()?);
    let staging_name = cstring(staging_name_str.as_bytes())?;
    let mut staging = HostStaging {
        parent,
        parent_path: parent_path.clone(),
        name: staging_name,
        path: parent_path.join(&staging_name_str),
        published: false,
    };
    let mut active_file: Option<tokio::fs::File> = None;

    let transfer = async {
        let tag = output.read_u8().await?;
        if tag == ABORT {
            return Err(abort_error(output.read_u8().await?));
        }
        let mut metadata = 0u64;
        let path = disk_export::bytes(&mut output, &mut metadata).await?;
        if path != b"." {
            return Err(io::Error::other("spec: invalid copy stream root"));
        }
        match tag {
            STREAM_DIR => {
                mkdirat(&staging.parent, staging.name.as_c_str(), Mode::S_IRWXU)?;
                let root = open_dir(&staging.parent, &staging.name)?;
                disk_export::receive(&root, &mut output, &mut active_file).await?;
                fchmod(&root, Mode::from_bits_truncate(0o755))?;
            }
            STREAM_SYMLINK => {
                let target = disk_export::bytes(&mut output, &mut metadata).await?;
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
        if !child.wait().await?.success() {
            return Err(io::Error::other("failed: copy helper failed"));
        }
        Ok(())
    };

    let result = tokio::select! {
        result = tokio::time::timeout(TRANSFER_DEADLINE, transfer) =>
            result.unwrap_or_else(|_| Err(io::Error::other("limit: copy transfer deadline"))),
        _ = signals.recv() => Err(io::Error::new(io::ErrorKind::Interrupted, "copy interrupted")),
    };
    if let Some(file) = active_file.take() {
        drop(file.into_std().await);
    }
    if result.is_err() {
        let _ = child.kill().await;
        let _ = child.wait().await;
    }
    let detail = stderr_task.await.unwrap_or_default();
    let code = finish_result(result, &detail, signals)?;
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
    let mut command = runtime::exec_command(options.box_name, &args)?;
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let mut child = tokio::process::Command::from(command)
        .kill_on_drop(true)
        .spawn_guarded()?;
    let mut stdin = child.stdin.take().expect("piped cp-recv stdin");
    let mut stderr = child.stderr.take().expect("piped cp-recv stderr");
    let stderr_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        let _ = tokio::io::AsyncReadExt::take(&mut stderr, 4096)
            .read_to_end(&mut buf)
            .await;
        String::from_utf8_lossy(&buf).trim().to_string()
    });

    let src_owned = host.map(Path::to_path_buf);
    let transfer = async move {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<io::Result<Vec<u8>>>(8);
        let producer = tokio::task::spawn_blocking(move || {
            let mut writer = ChannelWriter(tx);
            let res = match src_owned {
                None => send_host_stdin(&mut writer),
                Some(ref path) => send_host_path(path, &mut writer),
            };
            if let Err(error) = res {
                let _ = writer.0.blocking_send(Err(error));
            }
        });
        while let Some(chunk) = rx.recv().await {
            let bytes = chunk?;
            if let Err(error) = stdin.write_all(&bytes).await {
                if error.kind() == io::ErrorKind::BrokenPipe {
                    break;
                }
                return Err(error);
            }
        }
        let _ = stdin.shutdown().await;
        drop(stdin);
        let _ = producer.await;
        if !child.wait().await?.success() {
            return Err(io::Error::other("failed: copy helper failed"));
        }
        Ok(())
    };

    let result = tokio::select! {
        result = tokio::time::timeout(TRANSFER_DEADLINE, transfer) =>
            result.unwrap_or_else(|_| Err(io::Error::other("limit: copy transfer deadline"))),
        _ = signals.recv() => Err(io::Error::new(io::ErrorKind::Interrupted, "copy interrupted")),
    };
    let detail = stderr_task.await.unwrap_or_default();
    finish_result(result, &detail, signals)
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
    write_header(out, STREAM_CHUNKED_FILE, b".")?;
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
    out.write_all(&0u32.to_be_bytes())?;
    out.write_all(&[STREAM_END])?;
    out.flush()
}

fn send_host_path(src: &Path, out: &mut impl Write) -> io::Result<()> {
    let meta = fs::symlink_metadata(src)?;
    let kind = meta.file_type();
    if kind.is_dir() {
        write_header(out, STREAM_DIR, b".")?;
        send_host_dir(src, Path::new(""), out)?;
    } else if kind.is_symlink() {
        write_header(out, STREAM_SYMLINK, b".")?;
        let target = fs::read_link(src)?;
        let bytes = target.as_os_str().as_bytes();
        out.write_all(&(bytes.len() as u32).to_be_bytes())?;
        out.write_all(bytes)?;
    } else if kind.is_file() {
        let tag = if meta.permissions().mode() & 0o111 == 0 {
            STREAM_FILE
        } else {
            STREAM_EXECUTABLE
        };
        write_header(out, tag, b".")?;
        send_host_file(src, out)?;
    } else {
        return Err(io::Error::other("spec: source is a special file"));
    }
    out.write_all(&[STREAM_END])?;
    out.flush()
}

fn send_host_dir(root: &Path, relative: &Path, out: &mut impl Write) -> io::Result<()> {
    for entry in fs::read_dir(root.join(relative))? {
        let entry = entry?;
        let path = relative.join(entry.file_name());
        let bytes = path.as_os_str().as_bytes();
        let full = root.join(&path);
        let meta = fs::symlink_metadata(&full)?;
        let kind = meta.file_type();
        if kind.is_dir() {
            write_header(out, STREAM_DIR, bytes)?;
            send_host_dir(root, &path, out)?;
        } else if kind.is_symlink() {
            write_header(out, STREAM_SYMLINK, bytes)?;
            let target = fs::read_link(&full)?;
            let target = target.as_os_str().as_bytes();
            out.write_all(&(target.len() as u32).to_be_bytes())?;
            out.write_all(target)?;
        } else if kind.is_file() {
            let tag = if meta.permissions().mode() & 0o111 == 0 {
                STREAM_FILE
            } else {
                STREAM_EXECUTABLE
            };
            write_header(out, tag, bytes)?;
            send_host_file(&full, out)?;
        } else {
            return Err(io::Error::other("spec: source contains a special file"));
        }
    }
    Ok(())
}

fn send_host_file(path: &Path, out: &mut impl Write) -> io::Result<()> {
    let mut file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::other("spec: copy source changed type"));
    }
    let size = meta.len();
    out.write_all(&size.to_be_bytes())?;
    if io::copy(&mut Read::by_ref(&mut file).take(size), out)? != size {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(())
}

fn write_header(out: &mut impl Write, tag: u8, bytes: &[u8]) -> io::Result<()> {
    out.write_all(&[tag])?;
    out.write_all(&(bytes.len() as u32).to_be_bytes())?;
    out.write_all(bytes)
}

fn resolve_host_dest(dest: &Path, guest: &str) -> io::Result<(PathBuf, CString)> {
    if fs::metadata(dest).is_ok_and(|meta| meta.is_dir()) {
        let parent = fs::canonicalize(dest)?;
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
    let parent = fs::canonicalize(
        dest.parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or(Path::new(".")),
    )?;
    Ok((parent, cstring(filename.as_bytes())?))
}

struct HostStaging {
    parent: File,
    parent_path: PathBuf,
    name: CString,
    path: PathBuf,
    published: bool,
}

impl HostStaging {
    fn publish(&mut self, target: &CString, force: bool) -> io::Result<()> {
        if !force {
            super::rename_noreplace(&self.parent, &self.name, target).map_err(|error| {
                if error.kind() == io::ErrorKind::AlreadyExists {
                    io::Error::other("destination-exists: destination already exists")
                } else {
                    error
                }
            })?;
        } else {
            // Never follow a symlink at `target`: remove an existing real
            // directory first, then atomically rename into place.
            if let Ok(stat) = fstatat(
                &self.parent,
                target.as_c_str(),
                AtFlags::AT_SYMLINK_NOFOLLOW,
            ) && (stat.st_mode & nix::libc::S_IFMT) == nix::libc::S_IFDIR
            {
                let target_os = std::ffi::OsStr::from_bytes(target.as_bytes());
                fs::remove_dir_all(self.parent_path.join(target_os))?;
            }
            renameat(
                &self.parent,
                self.name.as_c_str(),
                &self.parent,
                target.as_c_str(),
            )?;
        }
        self.published = true;
        Ok(())
    }
}

impl Drop for HostStaging {
    fn drop(&mut self) {
        if !self.published {
            match fs::symlink_metadata(&self.path) {
                Ok(meta) if meta.file_type().is_dir() => {
                    let _ = fs::remove_dir_all(&self.path);
                }
                Ok(_) => {
                    let _ = fs::remove_file(&self.path);
                }
                Err(_) => {}
            }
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

fn finish_result(result: io::Result<()>, detail: &str, signals: &Signals) -> io::Result<i32> {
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
                return Err(io::Error::other(terminal_text(trimmed)));
            }
            if error.kind() == io::ErrorKind::UnexpectedEof {
                return Err(io::Error::other("failed: truncated copy stream"));
            }
            Err(error)
        }
    }
}
