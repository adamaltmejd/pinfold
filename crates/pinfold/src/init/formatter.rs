//! `pinfold init format`: PID 1 of the macOS formatter VM.

use std::fs;
use std::io::{self, BufReader, Read};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Command, Stdio};

use nix::mount::MsFlags;

use super::bootstrap::{
    Fields, accept_host, device, image_job_capabilities, mount, prepare, start,
};
use super::exec_wire::{FAILED, read_frame, write_frame};
use super::{CLEAN, FORMAT, READY};

/// The most of the formatter's mkfs stderr its FAILED frame carries.
const FORMAT_STDERR_BYTES: usize = 64 * 1024;

/// Run as PID 1 of the macOS formatter: mount the builder root as a box
/// root, run its `mkfs.ext4` on the one device FORMAT names, remove its
/// `lost+found`, copy the owner's input onto it if FORMAT asks, sync,
/// answer, then wait for the host to stop the VM. PID 1 never exits after
/// BOOT: its exit would restart the guest.
pub(super) fn format() -> ! {
    let (_, mut host) = start("format");
    let answer = prepare(&mut host, false).and_then(|(_, control, trims)| {
        drop(trims);
        let (kind, payload) = read_frame(&mut host)?;
        if kind != FORMAT {
            return Err(io::Error::other(format!(
                "expected FORMAT, got frame {kind}"
            )));
        }
        let mut fields = Fields(&payload);
        let device = device(fields.bytes()?)?;
        let mut options = Vec::new();
        for _ in 0..fields.u32()? {
            options.push(fields.os()?);
        }
        let input = fields.u8()? != 0;
        fields.end()?;
        image_job_capabilities()?;
        let mut mkfs = Command::new("/usr/sbin/mkfs.ext4")
            .args(options)
            .arg(&device)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?;
        let stderr = stderr_tail(mkfs.stderr.take().expect("stderr is piped"));
        let status = mkfs.wait()?;
        nix::unistd::sync();
        if !status.success() {
            // Lossy decoding can grow the bytes; bound the text too.
            let text = String::from_utf8_lossy(&stderr?).into_owned();
            let text = text.trim();
            let text =
                &text[text.ceil_char_boundary(text.len().saturating_sub(FORMAT_STDERR_BYTES))..];
            return Err(io::Error::other(format!("mkfs.ext4: {status}: {text}")));
        }
        finish_image(&mut host, &control, &device, input)
    });
    let _ = match answer {
        Ok(()) => write_frame(&mut host, CLEAN, &[]),
        Err(error) => write_frame(&mut host, FAILED, error.to_string().as_bytes()),
    };
    loop {
        nix::unistd::pause();
    }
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
