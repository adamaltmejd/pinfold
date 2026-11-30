//! The formatter (Image preparation): a VM that makes an ext4 image with
//! the builder root's `mkfs.ext4`, and for an image preparation input
//! unpacks a host tree onto it from a tar stream. Its attachments are
//! exactly the builder root, read-only, and the one empty image it
//! formats. It has no network device, proxy or workload.

use std::fs;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::thread;
use std::time::{Duration, Instant};

use nix::fcntl::FlockArg;

use super::{Config, Disk, Event, Vm};
use crate::core::runtime::{Unconfirmed, unconfirmed};
use crate::core::{artifacts, ownership, pipe};
use crate::init::exec_wire::{FAILED, FrameReader, write_frame};
use crate::init::{BOOT, CLEAN, CONTROL_PORT, FORMAT, READY};

const COMMAND_LINE: &str = "console=hvc0 reboot=k panic=1 -- init format";
const MEMORY_MIB: u64 = 256;
/// The job's deadline, from the VM's start to VZ's stopped state.
const DEADLINE: Duration = Duration::from_secs(120);
/// How often the owner looks at cancellation while it waits.
const POLL: Duration = Duration::from_millis(50);
/// The most of the guest's console a failure reports.
const CONSOLE_TAIL: u64 = 64 * 1024;

/// Format `image`, an empty file, as ext4 with `mkfs.ext4`'s `options`,
/// then unpack `input`, a tree pinfold made, onto it. A failure after which
/// the VM may still hold `image` is [`Unconfirmed`].
pub(crate) fn format(
    image: &Path,
    options: &[impl AsRef<str>],
    input: Option<&Path>,
    cancel: Option<&AtomicBool>,
) -> io::Result<()> {
    let kernel = artifacts::vmm(cancel)?.kernel;
    let root = artifacts::builder(cancel)?;
    let initramfs = artifacts::initramfs()?;
    let console = PathBuf::from(format!("{}.console", image.display()));
    let disks = [
        Disk {
            path: &root,
            writable: false,
        },
        Disk {
            path: image,
            writable: true,
        },
    ];
    let deadline = Instant::now() + DEADLINE;
    let result = Vm::start(&Config {
        kernel: &kernel,
        initramfs: &initramfs,
        command_line: COMMAND_LINE,
        cpus: 1,
        memory_mib: MEMORY_MIB,
        disks: &disks,
        console: &console,
        proxy: None,
        balloon: false,
    })
    .and_then(|vm| {
        let formatted = run(&vm, options, input, deadline, cancel);
        match vm.stop_clean() {
            Err(error) if unconfirmed(&error) => return Err(error),
            stopped => formatted.and(stopped)?,
        }
        in_time(deadline)
    })
    .map_err(|error| {
        let text = match console_tail(&console) {
            Some(tail) if !tail.trim().is_empty() => format!(
                "formatter: {error}\nguest console:\n{}",
                crate::formatting::terminal_text(&tail)
            ),
            _ => format!("formatter: {error}"),
        };
        if unconfirmed(&error) {
            io::Error::other(Unconfirmed(text))
        } else {
            io::Error::new(error.kind(), text)
        }
    });
    let _ = fs::remove_file(&console);
    result
}

/// The `/tmp` template in the state root, which each start clones. It is
/// formatted once, on first use, under the state root's template lock, and
/// published by rename.
pub(crate) fn tmp_template(cancel: Option<&AtomicBool>) -> io::Result<PathBuf> {
    let template = crate::dirs::state_dir()?.join("tmp-template.ext4");
    if template.is_file() {
        return Ok(template);
    }
    let key = format!("tmp-template:{}", crate::dirs::state_root_key()?);
    let _lock = loop {
        let lock = ownership::open_lock(&key)?;
        match ownership::try_flock(lock, FlockArg::LockExclusiveNonblock)? {
            Some(lock) => break lock,
            None => {
                cancelled(cancel)?;
                thread::sleep(POLL);
            }
        }
    };
    if template.is_file() {
        return Ok(template);
    }
    fs::create_dir_all(template.parent().expect("the template has a directory"))?;
    let staging = template.with_extension(format!("ext4.{}", std::process::id()));
    let made = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&staging)?
        .set_len(super::super::TMP_BYTES)
        .and_then(|()| format(&staging, &super::super::TMP_MKFS_OPTIONS, None, cancel))
        .and_then(|()| fs::rename(&staging, &template));
    if let Err(error) = made {
        let _ = fs::remove_file(&staging);
        return Err(error);
    }
    Ok(template)
}

/// Answer the guest's boot with BOOT and FORMAT, write the input when it
/// asks, and wait for its answer. A second boot connection is a guest
/// restart.
fn run(
    vm: &Vm,
    options: &[impl AsRef<str>],
    input: Option<&Path>,
    deadline: Instant,
    cancel: Option<&AtomicBool>,
) -> io::Result<()> {
    let mut boot = loop {
        match next(vm, deadline, cancel)? {
            Some(Event::Boot(stream)) => break stream,
            Some(Event::Stopped(detail)) => return Err(io::Error::other(detail)),
            _ => {}
        }
    };
    boot.set_write_timeout(Some(deadline.saturating_duration_since(Instant::now())))?;
    write_frame(&mut boot, BOOT, &boot_request())?;
    let mut request = Vec::new();
    put(&mut request, b"vdb");
    request.extend((options.len() as u32).to_be_bytes());
    for option in options {
        put(&mut request, option.as_ref().as_bytes());
    }
    request.push(u8::from(input.is_some()));
    write_frame(&mut boot, FORMAT, &request)?;
    boot.set_read_timeout(Some(POLL))?;
    let mut reader = FrameReader::default();
    let mut input = input;
    // Held open until the answer: the guest reads it to the archive's end.
    let mut _connection = None;
    loop {
        if let Some((kind, payload)) = reader.read(&mut boot)? {
            if kind == READY
                && payload.is_empty()
                && let Some(tree) = input.take()
            {
                let connection = vm.connect(CONTROL_PORT, || check(deadline, cancel))?;
                connection.set_nonblocking(true)?;
                let mut writer = io::BufWriter::new(Input {
                    stream: connection,
                    deadline,
                    cancel,
                });
                if let Err(error) =
                    super::tar::write(&mut writer, tree).and_then(|()| writer.flush())
                {
                    check(deadline, cancel)?;
                    return Err(error);
                }
                _connection = Some(
                    writer
                        .into_inner()
                        .map_err(|error| error.into_error())?
                        .stream,
                );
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

/// The input connection. Each write waits for room until the deadline and
/// fails on cancellation, so a slow guest cannot hold a large file's
/// transfer past the deadline.
struct Input<'a> {
    stream: UnixStream,
    deadline: Instant,
    cancel: Option<&'a AtomicBool>,
}

impl Write for Input<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        pipe::write_all(
            &mut self.stream,
            bytes,
            self.deadline,
            self.cancel,
            "build-input",
        )
        .map_err(|error| {
            // Callers of `write` retry Interrupted; cancellation must end them.
            if error.kind() == io::ErrorKind::Interrupted {
                io::Error::new(io::ErrorKind::ConnectionAborted, error)
            } else {
                error
            }
        })?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The next VZ event, or `None` after a poll interval.
fn next(vm: &Vm, deadline: Instant, cancel: Option<&AtomicBool>) -> io::Result<Option<Event>> {
    check(deadline, cancel)?;
    match vm.events().recv_timeout(POLL) {
        Ok(event) => Ok(Some(event)),
        Err(RecvTimeoutError::Timeout) => Ok(None),
        Err(RecvTimeoutError::Disconnected) => Err(io::Error::other("VZ's events ended")),
    }
}

fn check(deadline: Instant, cancel: Option<&AtomicBool>) -> io::Result<()> {
    cancelled(cancel)?;
    in_time(deadline)
}

fn cancelled(cancel: Option<&AtomicBool>) -> io::Result<()> {
    if cancel.is_some_and(|cancel| cancel.load(Ordering::Acquire))
        || crate::core::process::is_cancelled()
    {
        return Err(io::ErrorKind::Interrupted.into());
    }
    Ok(())
}

fn in_time(deadline: Instant) -> io::Result<()> {
    if Instant::now() >= deadline {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "the formatter's deadline passed",
        ));
    }
    Ok(())
}

/// BOOT for a root of the builder root at `vda`: root's, no proxy, a
/// tmpfs `/tmp`, no attachments, fills, directories or CA.
fn boot_request() -> Vec<u8> {
    let mut request = vec![0; 9];
    put(&mut request, b"vda");
    put(&mut request, b"");
    request.extend([0; 12]);
    put(&mut request, b"");
    request
}

fn put(request: &mut Vec<u8>, bytes: &[u8]) {
    request.extend((bytes.len() as u32).to_be_bytes());
    request.extend(bytes);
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
