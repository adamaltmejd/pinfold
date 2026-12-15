//! Send and receive file trees as bytes between host and box, never executing
//! anything from the transferred tree.

use std::ffi::OsStr;
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};

use super::{
    ABORT, STREAM_CHUNKED_FILE, STREAM_DIR, STREAM_END, STREAM_EXECUTABLE, STREAM_FILE,
    STREAM_SYMLINK,
};

pub(crate) fn run(args: &[String]) -> io::Result<()> {
    let [root] = args else {
        return Err(io::Error::other("usage: pinfold init send DIR"));
    };
    let root = Path::new(root);
    if !fs::symlink_metadata(root)?.is_dir() {
        return Err(io::Error::other("spec: export root is not a directory"));
    }
    let mut output = io::BufWriter::new(io::stdout().lock());
    // The host's receiver enforces every limit and stops the box on a breach.
    if let Err(error) = send(root, Path::new(""), &mut output) {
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
    let mut input = io::BufReader::new(io::stdin().lock());
    let tag = read_u8(&mut input)?;
    let entry_path = read_bytes(&mut input)?;
    if entry_path != b"." {
        return Err(io::Error::other("spec: expected root entry in copy stream"));
    }
    let nonce = std::process::id();
    let temp = parent.join(format!(".pinfold-cp-tmp-{nonce}"));
    let _ = remove_any(&temp);
    let result = match tag {
        STREAM_FILE | STREAM_EXECUTABLE | STREAM_CHUNKED_FILE => (|| -> io::Result<()> {
            let mode = if tag == STREAM_EXECUTABLE {
                0o755
            } else {
                0o644
            };
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(mode)
                .open(&temp)?;
            if tag == STREAM_CHUNKED_FILE {
                loop {
                    let len = read_u32(&mut input)? as u64;
                    if len == 0 {
                        break;
                    }
                    if io::copy(&mut Read::by_ref(&mut input).take(len), &mut file)? != len {
                        return Err(io::ErrorKind::UnexpectedEof.into());
                    }
                }
            } else {
                let size = read_u64(&mut input)?;
                if io::copy(&mut Read::by_ref(&mut input).take(size), &mut file)? != size {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
            }
            file.set_permissions(fs::Permissions::from_mode(mode))?;
            file.sync_all()?;
            drop(file);
            expect_end(&mut input)?;
            publish(&temp, &target, force)
        })(),
        STREAM_SYMLINK => (|| -> io::Result<()> {
            let link = read_bytes(&mut input)?;
            expect_end(&mut input)?;
            symlink(OsStr::from_bytes(&link), &temp)?;
            publish(&temp, &target, force)
        })(),
        STREAM_DIR => (|| -> io::Result<()> {
            fs::create_dir(&temp)?;
            fs::set_permissions(&temp, fs::Permissions::from_mode(0o755))?;
            loop {
                let tag = read_u8(&mut input)?;
                if tag == STREAM_END {
                    let mut extra = [0u8; 1];
                    if input.read(&mut extra)? != 0 {
                        return Err(io::Error::other("spec: trailing copy stream"));
                    }
                    break;
                }
                let rel = read_bytes(&mut input)?;
                let rel_path = validate_relative(&rel)?;
                let full = temp.join(rel_path);
                match tag {
                    STREAM_DIR => {
                        fs::create_dir(&full)?;
                        fs::set_permissions(&full, fs::Permissions::from_mode(0o755))?;
                    }
                    STREAM_SYMLINK => {
                        let link = read_bytes(&mut input)?;
                        symlink(OsStr::from_bytes(&link), &full)?;
                    }
                    STREAM_FILE | STREAM_EXECUTABLE => {
                        let size = read_u64(&mut input)?;
                        let mode = if tag == STREAM_EXECUTABLE {
                            0o755
                        } else {
                            0o644
                        };
                        let mut file = fs::OpenOptions::new()
                            .write(true)
                            .create_new(true)
                            .mode(mode)
                            .open(&full)?;
                        if io::copy(&mut Read::by_ref(&mut input).take(size), &mut file)? != size {
                            return Err(io::ErrorKind::UnexpectedEof.into());
                        }
                        file.set_permissions(fs::Permissions::from_mode(mode))?;
                        file.sync_all()?;
                    }
                    _ => return Err(io::Error::other("spec: invalid copy stream entry")),
                }
            }
            publish(&temp, &target, force)
        })(),
        _ => Err(io::Error::other("spec: invalid copy stream root entry")),
    };
    if result.is_err() {
        let _ = remove_any(&temp);
    }
    result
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

fn validate_relative(bytes: &[u8]) -> io::Result<&Path> {
    if bytes.is_empty() || bytes.contains(&0) {
        return Err(io::Error::other("spec: invalid copy path"));
    }
    for part in bytes.split(|b| *b == b'/') {
        if part.is_empty() || part == b"." || part == b".." {
            return Err(io::Error::other("spec: copy path is not plain"));
        }
    }
    Ok(Path::new(OsStr::from_bytes(bytes)))
}

fn remove_any(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn publish(temp: &Path, target: &Path, force: bool) -> io::Result<()> {
    if let Ok(meta) = fs::symlink_metadata(target) {
        if !force {
            return Err(io::Error::other(
                "destination-exists: destination already exists",
            ));
        }
        if meta.file_type().is_dir() {
            fs::remove_dir_all(target)?;
        } else {
            fs::remove_file(target)?;
        }
    }
    fs::rename(temp, target)
}

fn read_u8(input: &mut impl Read) -> io::Result<u8> {
    let mut buf = [0u8; 1];
    input.read_exact(&mut buf)?;
    Ok(buf[0])
}

fn read_u32(input: &mut impl Read) -> io::Result<u32> {
    let mut buf = [0u8; 4];
    input.read_exact(&mut buf)?;
    Ok(u32::from_be_bytes(buf))
}

fn read_u64(input: &mut impl Read) -> io::Result<u64> {
    let mut buf = [0u8; 8];
    input.read_exact(&mut buf)?;
    Ok(u64::from_be_bytes(buf))
}

fn read_bytes(input: &mut impl Read) -> io::Result<Vec<u8>> {
    let len = read_u32(input)? as usize;
    if len == 0 || len > 4096 {
        return Err(io::Error::other("limit: copy path length"));
    }
    let mut buf = vec![0u8; len];
    input.read_exact(&mut buf)?;
    Ok(buf)
}

fn expect_end(input: &mut impl Read) -> io::Result<()> {
    let tag = read_u8(input)?;
    if tag != STREAM_END {
        return Err(io::Error::other("spec: expected end of copy stream"));
    }
    let mut extra = [0u8; 1];
    if input.read(&mut extra)? != 0 {
        return Err(io::Error::other("spec: trailing copy stream"));
    }
    Ok(())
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
            STREAM_DIR => {
                // mkfs leaves this root-owned recovery directory inaccessible
                // to the ordinary box user. Preserve the directory, not its
                // inaccessible contents; a user-owned namesake is ordinary data.
                let housekeeping = relative.as_os_str().is_empty()
                    && entry.file_name() == "lost+found"
                    && metadata.uid() == 0
                    && fs::read_dir(&source)
                        .is_err_and(|error| error.kind() == io::ErrorKind::PermissionDenied);
                if !housekeeping {
                    send(root, &path, output)?;
                }
            }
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
