//! `pinfold init format`: PID 1 of the macOS formatter VM.

use std::ffi::OsStr;
use std::fs;
use std::io::{self, BufReader, Read};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Command, Stdio};

use nix::mount::MsFlags;

use super::bootstrap::{accept_host, image_job_capabilities, mount, prepare, start};
use super::exec_wire::{FAILED, read_frame, write_frame};
use super::wire::{FormatRequest, decode_resize};
use super::{CLEAN, FORMAT, READY, RESIZE};

/// The most of the formatter's tool stderr its FAILED frame carries.
const FORMAT_STDERR_BYTES: usize = 64 * 1024;

/// Run as PID 1 of the macOS formatter: mount the builder root as a box
/// root, run its ext4 tool on the device the request names (`FORMAT` or
/// `RESIZE`), sync, answer, then wait for the host to stop the VM. PID 1
/// never exits after BOOT: its exit would restart the guest.
pub(super) fn format() -> ! {
    let mut host = start("format");
    let answer = prepare(&mut host, false).and_then(|(_, control, trims)| {
        drop(trims);
        let (kind, payload) = read_frame(&mut host)?;
        match kind {
            FORMAT => {
                let request = FormatRequest::decode(&payload)?;
                image_job_capabilities()?;
                let args: Vec<&OsStr> = request
                    .options
                    .iter()
                    .map(AsRef::as_ref)
                    .chain([OsStr::new(&request.device)])
                    .collect();
                run_tool("/usr/sbin/mkfs.ext4", &args, |code| code == Some(0))?;
                finish_image(&mut host, &control, &request.device, request.input)
            }
            RESIZE => {
                let device = decode_resize(&payload)?;
                image_job_capabilities()?;
                run_tool(
                    "/usr/sbin/e2fsck",
                    &[OsStr::new("-f"), OsStr::new("-p"), OsStr::new(&device)],
                    |code| matches!(code, Some(0 | 1)),
                )?;
                run_tool("/usr/sbin/resize2fs", &[OsStr::new(&device)], |code| {
                    code == Some(0)
                })
            }
            _ => Err(io::Error::other(format!(
                "expected FORMAT or RESIZE, got frame {kind}"
            ))),
        }
    });
    let _ = match answer {
        Ok(()) => write_frame(&mut host, CLEAN, &[]),
        Err(error) => write_frame(&mut host, FAILED, error.to_string().as_bytes()),
    };
    loop {
        nix::unistd::pause();
    }
}

fn run_tool(
    program: &str,
    args: &[&OsStr],
    ok: impl FnOnce(Option<i32>) -> bool,
) -> io::Result<()> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let stderr = stderr_tail(child.stderr.take().expect("stderr is piped"));
    let status = child.wait()?;
    nix::unistd::sync();
    if !ok(status.code()) {
        // Lossy decoding can grow the bytes; bound the text too.
        let text = String::from_utf8_lossy(&stderr?).into_owned();
        let text = text.trim();
        let text = &text[text.ceil_char_boundary(text.len().saturating_sub(FORMAT_STDERR_BYTES))..];
        return Err(io::Error::other(format!("{program}: {status}: {text}")));
    }
    Ok(())
}

/// Mount the formatted `device`, remove mkfs's empty `lost+found`, write
/// the owner's copy stream onto it if asked, then sync and unmount it.
fn finish_image(
    host: &mut UnixStream,
    control: &OwnedFd,
    device: &str,
    input: bool,
) -> io::Result<()> {
    let target = Path::new("/mnt");
    mount(
        device,
        target,
        "ext4",
        MsFlags::MS_NOSUID | MsFlags::MS_NODEV,
        None,
    )?;
    fs::remove_dir(target.join("lost+found"))?;
    if input {
        write_frame(host, READY, &[])?;
        let mut input = loop {
            if let Some(input) = accept_host(control) {
                break input;
            }
        };
        super::pid1::receive_into(target, &mut BufReader::new(&mut input), false)
            .map_err(|error| io::Error::other(format!("copy in the input: {error}")))?;
    }
    nix::unistd::sync();
    nix::mount::umount(target)?;
    nix::unistd::sync();
    Ok(())
}

/// The last [`FORMAT_STDERR_BYTES`] of a tool's stderr, bounded while
/// reading.
fn stderr_tail(mut stderr: impl Read) -> io::Result<Vec<u8>> {
    let mut tail = Vec::new();
    let mut chunk = [0; 8192];
    loop {
        let read = match stderr.read(&mut chunk) {
            Ok(0) => return Ok(tail),
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        tail.extend_from_slice(&chunk[..read]);
        tail.drain(..tail.len().saturating_sub(FORMAT_STDERR_BYTES));
    }
}
