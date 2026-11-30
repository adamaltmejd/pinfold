//! The formatter's input: a ustar stream the owner writes from its own
//! snapshot of a host tree (`runtime::vz::tar`). It holds directories,
//! regular files and symlinks, each after its directory, with pax `path`
//! and `linkpath` records for long names. Permission bits are kept;
//! ownership and times are not, so every entry is root's.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

const BLOCK: usize = 512;
/// The most a pax header's records may take; the host writes two at most.
const PAX_BYTES: u64 = 64 << 10;

fn invalid(detail: &str) -> io::Error {
    io::Error::other(format!("input stream: {detail}"))
}

/// Unpack `stream` into `root`, an empty directory, until the archive's
/// end. An entry outside a directory the stream made is refused, so none
/// is written through a symlink.
pub(super) fn unpack(stream: &mut impl Read, root: &Path) -> io::Result<()> {
    let mut directories = BTreeSet::from([PathBuf::new()]);
    let (mut long_path, mut long_link) = (None, None);
    loop {
        let mut header = [0; BLOCK];
        stream.read_exact(&mut header)?;
        if header.iter().all(|byte| *byte == 0) {
            stream.read_exact(&mut header)?;
            if header.iter().any(|byte| *byte != 0) {
                return Err(invalid("a lone end block"));
            }
            return Ok(());
        }
        let sum = header[148..156]
            .iter()
            .map(|byte| u64::from(*byte))
            .sum::<u64>();
        let sum = header.iter().map(|byte| u64::from(*byte)).sum::<u64>() - sum + 8 * 32;
        if &header[257..263] != b"ustar\0" || octal(&header[148..156])? != sum {
            return Err(invalid("a damaged header"));
        }
        let size = octal(&header[124..136])?;
        let kind = header[156];
        if kind == b'x' {
            if size > PAX_BYTES {
                return Err(invalid("a pax header over its bound"));
            }
            let mut records = vec![0; size as usize];
            stream.read_exact(&mut records)?;
            padding(stream, size)?;
            (long_path, long_link) = pax(&records)?;
            continue;
        }
        let name = long_path.take().unwrap_or_else(|| {
            let (prefix, name) = (field(&header[345..500]), field(&header[..100]));
            if prefix.is_empty() {
                name.to_vec()
            } else {
                [prefix, b"/", name].concat()
            }
        });
        let link = long_link
            .take()
            .unwrap_or_else(|| field(&header[157..257]).to_vec());
        let relative = relative(&name)?;
        if !directories.contains(relative.parent().unwrap_or(Path::new(""))) {
            return Err(invalid("an entry outside the stream's directories"));
        }
        let mode = fs::Permissions::from_mode(octal(&header[100..108])? as u32 & 0o7777);
        let path = root.join(&relative);
        match kind {
            b'0' | 0 => {
                let mut file = File::options()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .custom_flags(nix::libc::O_NOFOLLOW)
                    .open(&path)?;
                if io::copy(&mut stream.by_ref().take(size), &mut file)? != size {
                    return Err(invalid("a file ended early"));
                }
                padding(stream, size)?;
                file.set_permissions(mode)?;
            }
            b'5' if size == 0 => {
                fs::DirBuilder::new().mode(0o700).create(&path)?;
                fs::set_permissions(&path, mode)?;
                directories.insert(relative);
            }
            b'2' if size == 0 => std::os::unix::fs::symlink(OsStr::from_bytes(&link), &path)?,
            _ => return Err(invalid("an unsupported entry")),
        }
    }
}

/// A NUL-terminated header field's bytes.
fn field(bytes: &[u8]) -> &[u8] {
    let end = bytes
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(bytes.len());
    &bytes[..end]
}

fn octal(bytes: &[u8]) -> io::Result<u64> {
    let text = std::str::from_utf8(field(bytes)).map_err(|_| invalid("a number"))?;
    u64::from_str_radix(text.trim_matches(' '), 8).map_err(|_| invalid("a number"))
}

/// A plain relative path with at least one component.
fn relative(name: &[u8]) -> io::Result<PathBuf> {
    let path = Path::new(OsStr::from_bytes(name));
    if path.as_os_str().is_empty()
        || !path
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
    {
        return Err(invalid("a path that is not plain and relative"));
    }
    Ok(path.to_path_buf())
}

fn padding(stream: &mut impl Read, size: u64) -> io::Result<()> {
    let mut pad = [0; BLOCK];
    stream.read_exact(&mut pad[..(BLOCK - size as usize % BLOCK) % BLOCK])
}

/// The `path` and `linkpath` of a pax header's records, each
/// "LENGTH KEY=VALUE\n".
type Long = (Option<Vec<u8>>, Option<Vec<u8>>);
fn pax(mut records: &[u8]) -> io::Result<Long> {
    let (mut path, mut link) = (None, None);
    while !records.is_empty() {
        let space = records
            .iter()
            .position(|byte| *byte == b' ')
            .ok_or_else(|| invalid("a pax record"))?;
        let length = std::str::from_utf8(&records[..space])
            .ok()
            .and_then(|length| length.parse::<usize>().ok())
            .filter(|length| *length > space + 1 && *length <= records.len())
            .ok_or_else(|| invalid("a pax record"))?;
        let record = records[space + 1..length]
            .strip_suffix(b"\n")
            .ok_or_else(|| invalid("a pax record"))?;
        match record.iter().position(|byte| *byte == b'=') {
            Some(4) if record.starts_with(b"path=") => path = Some(record[5..].to_vec()),
            Some(8) if record.starts_with(b"linkpath=") => link = Some(record[9..].to_vec()),
            _ => return Err(invalid("an unsupported pax record")),
        }
        records = &records[length..];
    }
    Ok((path, link))
}
