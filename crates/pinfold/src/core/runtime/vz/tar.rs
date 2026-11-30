//! The formatter's input stream (`init/unpack.rs`): a ustar archive of a
//! tree pinfold made, its directories, regular files and symlinks in
//! pre-order, with permission bits, root's ownership and time 0. Names or
//! link targets over 100 bytes go in a pax header.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

const BLOCK: usize = 512;

/// Write `tree`'s entries, then the archive's end.
pub(crate) fn write(
    out: &mut impl Write,
    tree: &Path,
    cancel: Option<&AtomicBool>,
) -> io::Result<()> {
    entries(out, tree, Path::new(""), cancel)?;
    out.write_all(&[0; 2 * BLOCK])
}

fn entries(
    out: &mut impl Write,
    directory: &Path,
    relative: &Path,
    cancel: Option<&AtomicBool>,
) -> io::Result<()> {
    let mut names = fs::read_dir(directory)?
        .map(|entry| entry.map(|entry| entry.file_name()))
        .collect::<io::Result<Vec<_>>>()?;
    names.sort();
    for name in names {
        if cancel.is_some_and(|cancel| cancel.load(Ordering::Acquire)) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let path = directory.join(&name);
        let relative = relative.join(&name);
        let metadata = fs::symlink_metadata(&path)?;
        let mode = metadata.permissions().mode() & 0o7777;
        if metadata.is_dir() {
            header(out, &relative, b'5', mode, 0, b"")?;
            entries(out, &path, &relative, cancel)?;
        } else if metadata.is_file() {
            let file = File::options()
                .read(true)
                .custom_flags(nix::libc::O_NOFOLLOW)
                .open(&path)?;
            let size = file.metadata()?.len();
            header(out, &relative, b'0', mode, size, b"")?;
            if io::copy(&mut file.take(size), out)? != size {
                return Err(io::Error::other("build-input: input changed size"));
            }
            padding(out, size)?;
        } else if metadata.is_symlink() {
            let target = fs::read_link(&path)?;
            header(
                out,
                &relative,
                b'2',
                0o777,
                0,
                target.as_os_str().as_bytes(),
            )?;
        } else {
            return Err(io::Error::other("build-input: unsupported file type"));
        }
    }
    Ok(())
}

fn header(
    out: &mut impl Write,
    path: &Path,
    kind: u8,
    mode: u32,
    size: u64,
    link: &[u8],
) -> io::Result<()> {
    let name = path.as_os_str().as_bytes();
    if name.len() > 100 || link.len() > 100 {
        let mut records = Vec::new();
        for (key, value) in [("path", name), ("linkpath", link)] {
            if value.len() > 100 {
                record(&mut records, key, value);
            }
        }
        out.write_all(&block(b"pax", b'x', 0o644, records.len() as u64, b""))?;
        out.write_all(&records)?;
        padding(out, records.len() as u64)?;
    }
    out.write_all(&block(
        &name[..name.len().min(100)],
        kind,
        mode,
        size,
        &link[..link.len().min(100)],
    ))
}

fn block(name: &[u8], kind: u8, mode: u32, size: u64, link: &[u8]) -> [u8; BLOCK] {
    let mut header = [0; BLOCK];
    header[..name.len()].copy_from_slice(name);
    let mut octal = |at: usize, width: usize, value: u64| {
        let digits = format!("{value:0width$o}", width = width - 1);
        header[at..at + width - 1].copy_from_slice(digits.as_bytes());
    };
    octal(100, 8, u64::from(mode));
    octal(108, 8, 0);
    octal(116, 8, 0);
    octal(124, 12, size);
    octal(136, 12, 0);
    header[156] = kind;
    header[157..157 + link.len()].copy_from_slice(link);
    header[257..263].copy_from_slice(b"ustar\0");
    header[263..265].copy_from_slice(b"00");
    header[148..156].fill(b' ');
    let sum: u64 = header.iter().map(|byte| u64::from(*byte)).sum();
    header[148..155].copy_from_slice(format!("{sum:06o}\0").as_bytes());
    header
}

/// One pax record, "LENGTH KEY=VALUE\n", whose length counts its own digits.
fn record(records: &mut Vec<u8>, key: &str, value: &[u8]) {
    let base = key.len() + value.len() + 3;
    let mut length = base + 1;
    while base + length.to_string().len() != length {
        length = base + length.to_string().len();
    }
    records.extend(format!("{length} {key}=").as_bytes());
    records.extend(value);
    records.push(b'\n');
}

fn padding(out: &mut impl Write, size: u64) -> io::Result<()> {
    out.write_all(&[0; BLOCK][..(BLOCK - size as usize % BLOCK) % BLOCK])
}
