//! Send and receive file trees as bytes between host and box, never executing
//! anything from the transferred tree.

use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use super::{
    ABORT, CP_ROOT, STREAM_DIR, STREAM_END, STREAM_EXECUTABLE, STREAM_FILE, STREAM_SYMLINK,
};

pub(crate) fn cp_send(args: &[String]) -> io::Result<()> {
    let [base, path] = args else {
        return Err(io::Error::other("usage: pinfold init cp-send BASE PATH"));
    };
    let target = resolve_guest_path(base, path);
    let metadata = fs::symlink_metadata(&target)?;
    let kind = metadata.file_type();
    if !kind.is_dir() && !kind.is_symlink() && !kind.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "source is a special file",
        ));
    }
    let mut output = io::BufWriter::new(io::stdout().lock());
    // The host's receiver enforces every limit and ends the copy on a breach.
    let sent = (|| -> io::Result<()> {
        if kind.is_dir() {
            write_header(&mut output, STREAM_DIR, b".")?;
            send(&target, Path::new(""), &mut output)?;
        } else if kind.is_symlink() {
            write_header(&mut output, STREAM_SYMLINK, b".")?;
            let link = fs::read_link(&target)?;
            let link = link.as_os_str().as_bytes();
            output.write_all(&(link.len() as u32).to_be_bytes())?;
            output.write_all(link)?;
        } else {
            let tag = if metadata.permissions().mode() & 0o111 == 0 {
                STREAM_FILE
            } else {
                STREAM_EXECUTABLE
            };
            write_header(&mut output, tag, b".")?;
            send_file_body(&target, &mut output)?;
        }
        Ok(())
    })();
    if let Err(error) = sent {
        let reason = match error.kind() {
            io::ErrorKind::InvalidData => b's',
            _ => b'f',
        };
        let _ = output.write_all(&[ABORT, reason]);
        let _ = output.flush();
        return Err(error);
    }
    output.write_all(&[STREAM_END])?;
    output.flush()
}

pub(crate) fn cp_recv(args: &[String]) -> io::Result<()> {
    let [base, path, name, force] = args else {
        return Err(io::Error::other(
            "usage: pinfold init cp-recv BASE PATH NAME FORCE",
        ));
    };
    let force = force == "1";
    let dest = resolve_guest_path(base, path);
    let target = if fs::metadata(&dest).is_ok_and(|meta| meta.is_dir()) {
        if name.is_empty() {
            return Err(io::Error::other(
                "spec: destination is a directory; specify a file path",
            ));
        }
        validate_plain_name(name.as_bytes())?;
        dest.join(name)
    } else {
        dest
    };
    if fs::symlink_metadata(&target).is_ok() && !force {
        return Err(io::Error::other(
            "destination-exists: destination already exists",
        ));
    }
    let parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("/"));
    let temp = parent.join(format!(".pinfold-cp-tmp-{}", std::process::id()));
    let _ = remove_any(&temp);
    fs::create_dir(&temp)?;
    let mut input = io::BufReader::new(io::stdin().lock());
    let received = super::pid1::receive_into(&temp, &mut input, false).and_then(|()| {
        if !force && fs::symlink_metadata(&target).is_ok() {
            return Err(io::Error::other(
                "destination-exists: destination already exists",
            ));
        }
        let new = temp.join(CP_ROOT);
        match fs::rename(&new, &target) {
            // The old target lands in `temp` and is removed with it.
            Err(error) if force && super::rename_needs_exchange(&error) => {
                exchange(&new, &target, &temp.with_extension("old"))
            }
            result => result,
        }
    });
    let removed = fs::remove_dir_all(&temp);
    received?;
    removed.map_err(|error| {
        io::Error::other(format!(
            "copied, but could not remove {}: {error}",
            temp.display()
        ))
    })
}

/// Exchange `new` and `target`, by way of `aside` where the filesystem
/// cannot do it at once.
fn exchange(new: &Path, target: &Path, aside: &Path) -> io::Result<()> {
    // Such a mount would move along, and removing the old target empty it.
    if holds_mount(target)? {
        return Err(io::Error::other("spec: the destination holds a mount"));
    }
    match super::sys::rename_exchange(new, target) {
        Err(error)
            if matches!(
                error.raw_os_error(),
                Some(nix::libc::EINVAL | nix::libc::ENOTSUP)
            ) =>
        {
            // One left by a killed copy may be the only old target.
            if fs::symlink_metadata(aside).is_ok() {
                return Err(io::Error::other(format!("{} exists", aside.display())));
            }
            fs::rename(target, aside)?;
            if let Err(error) = fs::rename(new, target) {
                fs::rename(aside, target)?;
                return Err(error);
            }
            fs::rename(aside, new)
        }
        result => result,
    }
}

fn holds_mount(target: &Path) -> io::Result<bool> {
    let parent = fs::canonicalize(target.parent().unwrap_or(Path::new("/")))?;
    let target = parent.join(target.file_name().unwrap_or_default());
    Ok(fs::read_to_string("/proc/self/mounts")?
        .lines()
        .filter_map(|line| line.split(' ').nth(1))
        .any(|mount| {
            let mount = mount
                .replace("\\040", " ")
                .replace("\\043", "#")
                .replace("\\134", "\\");
            Path::new(&mount).starts_with(&target)
        }))
}

fn resolve_guest_path(base: &str, path: &str) -> PathBuf {
    let p = Path::new(path);
    if p.is_absolute() {
        return p.to_path_buf();
    }
    let anchor = if !base.is_empty() {
        PathBuf::from(base)
    } else {
        std::env::var_os("HOME")
            .filter(|h| !h.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/"))
    };
    if path.is_empty() {
        anchor
    } else {
        anchor.join(p)
    }
}

fn validate_plain_name(bytes: &[u8]) -> io::Result<()> {
    if bytes.is_empty()
        || bytes == b"."
        || bytes == b".."
        || bytes.contains(&b'/')
        || bytes.contains(&0)
    {
        return Err(io::Error::other("spec: invalid copy entry name"));
    }
    Ok(())
}

fn remove_any(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn write_header(output: &mut impl Write, tag: u8, bytes: &[u8]) -> io::Result<()> {
    output.write_all(&[tag])?;
    output.write_all(&(bytes.len() as u32).to_be_bytes())?;
    output.write_all(bytes)
}

fn send_file_body(source: &Path, output: &mut impl Write) -> io::Result<()> {
    let mut file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(source)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::other("spec: export source changed type"));
    }
    let size = metadata.len();
    output.write_all(&size.to_be_bytes())?;
    if io::copy(&mut Read::by_ref(&mut file).take(size), output)? != size {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(())
}

fn send(root: &Path, relative: &Path, output: &mut impl Write) -> io::Result<()> {
    for entry in fs::read_dir(root.join(relative))? {
        let entry = entry?;
        let path = relative.join(entry.file_name());
        let bytes = path.as_os_str().as_bytes();
        let source = root.join(&path);
        let metadata = fs::symlink_metadata(&source)?;
        let kind = metadata.file_type();
        let tag = if kind.is_dir() {
            STREAM_DIR
        } else if kind.is_symlink() {
            STREAM_SYMLINK
        } else if kind.is_file() {
            if metadata.permissions().mode() & 0o111 == 0 {
                STREAM_FILE
            } else {
                STREAM_EXECUTABLE
            }
        } else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "export contains a special file",
            ));
        };
        write_header(output, tag, bytes)?;
        match tag {
            STREAM_DIR => send(root, &path, output)?,
            STREAM_SYMLINK => {
                let target = fs::read_link(source)?;
                let target = target.as_os_str().as_bytes();
                output.write_all(&(target.len() as u32).to_be_bytes())?;
                output.write_all(target)?;
            }
            _ => send_file_body(&source, output)?,
        }
    }
    Ok(())
}
