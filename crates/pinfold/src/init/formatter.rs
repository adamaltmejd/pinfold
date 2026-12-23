//! `pinfold init format`: PID 1 of the macOS formatter VM.

use std::ffi::OsStr;
use std::fs;
use std::io::{self, BufReader, Read};
use std::os::fd::OwnedFd;
use std::path::Path;
use std::process::{Command, Stdio};

use nix::mount::MsFlags;

use super::bootstrap::{accept_host, image_job_capabilities, mount, prepare, start, sync};
use super::exec_wire::{FAILED, read_frame, write_frame};
use super::pid1::open_directory;
use super::wire::{Filesystem, FormatRequest, decode_resize};
use super::{CLEAN, FORMAT, READY, RESIZE};

/// The most of the formatter's tool stderr its FAILED frame carries.
const FORMAT_STDERR_BYTES: usize = 64 * 1024;

/// Run as PID 1 of the macOS formatter: mount the builder root as a box
/// root, make an ext4 or XFS filesystem on the device the request names
/// (`FORMAT`) or grow an XFS Disk's (`RESIZE`), sync, answer, then wait for
/// the host to stop the VM. PID 1 never exits after BOOT: its exit would
/// restart the guest.
pub(super) fn format() -> ! {
    let mut host = start("format");
    let answer = prepare(&mut host).and_then(|(_, control, trims)| {
        drop(trims);
        let (kind, payload) = read_frame(&mut host)?;
        image_job_capabilities()?;
        match kind {
            FORMAT => {
                let request = FormatRequest::decode(&payload)?;
                let (mkfs, filesystem) = match request.filesystem {
                    Filesystem::Ext4 => ("/usr/sbin/mkfs.ext4", "ext4"),
                    Filesystem::Xfs { .. } => ("/usr/sbin/mkfs.xfs", "xfs"),
                };
                run_tool(
                    mkfs,
                    request
                        .options
                        .iter()
                        .map(AsRef::<OsStr>::as_ref)
                        .chain([OsStr::new(&request.device)]),
                )?;
                let target = Path::new("/mnt");
                mount(
                    &request.device,
                    target,
                    filesystem,
                    MsFlags::MS_NOSUID | MsFlags::MS_NODEV,
                    None,
                )?;
                let held = [open_directory(target)?];
                match request.filesystem {
                    Filesystem::Ext4 => fs::remove_dir(target.join("lost+found"))?,
                    // mkfs.xfs has no root owner option.
                    Filesystem::Xfs { uid, gid } => {
                        nix::unistd::chown(target, Some(uid.into()), Some(gid.into()))?
                    }
                }
                if request.input {
                    write_frame(&mut host, READY, &[])?;
                    let mut input = loop {
                        if let Some(input) = accept_host(&control) {
                            break input;
                        }
                    };
                    super::pid1::receive_into(target, &mut BufReader::new(&mut input), false)
                        .map_err(|error| io::Error::other(format!("copy in the input: {error}")))?;
                }
                finish(target, held)
            }
            RESIZE => {
                let device = decode_resize(&payload)?;
                let target = Path::new("/mnt");
                // XFS grows only mounted. The mount replays the log, which
                // a clean Disk's unmount left empty.
                mount(
                    &device,
                    target,
                    "xfs",
                    MsFlags::MS_NOSUID | MsFlags::MS_NODEV,
                    None,
                )?;
                let held = [open_directory(target)?];
                run_tool("/usr/sbin/xfs_growfs", ["-d", "/mnt"]).and(finish(target, held))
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

/// Unmount `target` after a checked sync through `held`, open since the
/// mount. The only other sync of it, at the end of `receive_into`, is
/// checked too, so no failed metadata write goes unreported before the
/// unmount. That matters for a `/tmp` image: it has no journal. A write that
/// fails in the unmount itself leaves an ext4 or XFS journal for the next
/// writable mount to replay.
fn finish(target: &Path, held: [OwnedFd; 1]) -> io::Result<()> {
    let synced = sync(&held);
    // An open descriptor would make the unmount EBUSY.
    drop(held);
    synced.and(nix::mount::umount(target).map_err(io::Error::from))
}

fn run_tool(program: &str, args: impl IntoIterator<Item = impl AsRef<OsStr>>) -> io::Result<()> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let stderr = stderr_tail(child.stderr.take().expect("stderr is piped"));
    let status = child.wait()?;
    if !status.success() {
        // Lossy decoding can grow the bytes; bound the text too.
        let text = String::from_utf8_lossy(&stderr?).into_owned();
        let text = text.trim();
        let text = &text[text.ceil_char_boundary(text.len().saturating_sub(FORMAT_STDERR_BYTES))..];
        return Err(io::Error::other(format!("{program}: {status}: {text}")));
    }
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
