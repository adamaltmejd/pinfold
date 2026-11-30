//! A newc ("070701") cpio initramfs holding init as `/init`, with the empty
//! `/dev` and `/mnt` it mounts on and `/dev/console` for its output. Every
//! entry is root's, with mtime 0.

use std::io::{self, Write};

/// Write the initramfs for `init`, an aarch64 Linux executable, to `out`.
pub(crate) fn write(out: &mut impl Write, init: &[u8]) -> io::Result<()> {
    const DIRECTORY: u32 = 0o040_000;
    const CHARACTER: u32 = 0o020_000;
    const FILE: u32 = 0o100_000;
    record(out, 1, "dev", DIRECTORY | 0o755, 2, &[], (0, 0))?;
    record(out, 2, "dev/console", CHARACTER | 0o600, 1, &[], (5, 1))?;
    record(out, 3, "mnt", DIRECTORY | 0o755, 2, &[], (0, 0))?;
    record(out, 4, "init", FILE | 0o755, 1, init, (0, 0))?;
    record(out, 0, "TRAILER!!!", 0, 1, &[], (0, 0))
}

fn record(
    out: &mut impl Write,
    inode: u32,
    name: &str,
    mode: u32,
    links: u32,
    data: &[u8],
    (major, minor): (u32, u32),
) -> io::Result<()> {
    let size = u32::try_from(data.len()).map_err(|_| io::Error::other("init is over 4 GiB"))?;
    let name_size = name.len() as u32 + 1;
    // ino, mode, uid, gid, nlink, mtime, filesize, devmajor, devminor,
    // rdevmajor, rdevminor, namesize, check.
    let fields = [
        inode, mode, 0, 0, links, 0, size, 0, 0, major, minor, name_size, 0,
    ];
    let mut header = String::from("070701");
    for field in fields {
        header.push_str(&format!("{field:08x}"));
    }
    out.write_all(header.as_bytes())?;
    out.write_all(name.as_bytes())?;
    out.write_all(&[0])?;
    pad(out, header.len() + name.len() + 1)?;
    out.write_all(data)?;
    pad(out, data.len())
}

/// Pad to the next four-byte boundary after `written` bytes.
fn pad(out: &mut impl Write, written: usize) -> io::Result<()> {
    out.write_all(&[0; 3][..(4 - written % 4) % 4])
}
