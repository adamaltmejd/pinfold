//! Send a disk tree as bytes, never executing anything from that disk.

use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;

use super::{ABORT, STREAM_DIR, STREAM_END, STREAM_EXECUTABLE, STREAM_FILE, STREAM_SYMLINK};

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
        output.write_all(&[tag])?;
        output.write_all(&(bytes.len() as u32).to_be_bytes())?;
        output.write_all(bytes)?;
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
            _ => {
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
            }
        }
    }
    Ok(())
}
