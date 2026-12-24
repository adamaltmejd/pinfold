//! pinfold's core: box specs, profiles, runtimes and the box lifecycle.

pub mod artifacts;
pub mod r#box;
pub(crate) mod ca;
pub mod clean;
pub mod cp;
pub mod disk;
pub mod disk_export;
pub mod download;
pub(crate) mod host_space;
pub mod image;
pub mod login;
pub(crate) mod mounts;
pub mod network;
pub mod ownership;
pub(crate) mod pipe;
pub mod plan;
pub(crate) mod process;
pub mod profile;
pub mod proxy;
pub mod runs;
pub mod runtime;

use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

/// Write `bytes` at `path` atomically: a 0600 file beside it, following no
/// symlink, synced and renamed into place.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let staging = path.with_extension(format!("tmp-{}", std::process::id()));
    // A crashed process with our pid may have left one; never reuse its mode.
    let _ = fs::remove_file(&staging);
    let written = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(nix::libc::O_NOFOLLOW)
        .open(&staging)
        .and_then(|mut file| {
            file.write_all(bytes)?;
            file.sync_all()
        })
        .and_then(|()| fs::rename(&staging, path));
    if written.is_err() {
        let _ = fs::remove_file(&staging);
    }
    written
}

/// Rename `old` to `new` inside `directory`. `flags` is `RENAME_EXCL`, which
/// fails with AlreadyExists where plain rename would replace an empty
/// directory, or `RENAME_SWAP`, which exchanges the two.
pub(crate) fn rename_with(
    directory: &fs::File,
    old: &std::ffi::CStr,
    new: &std::ffi::CStr,
    flags: nix::libc::c_uint,
) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    let directory = directory.as_raw_fd();
    // SAFETY: a live directory descriptor and terminated names.
    let result =
        unsafe { nix::libc::renameatx_np(directory, old.as_ptr(), directory, new.as_ptr(), flags) };
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// `result`, with a path that is already gone counted as removed.
pub(crate) fn absent_ok(result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

/// The sha256 of `bytes` as lowercase hex. Ids and cache paths on disk are
/// made of it.
pub(crate) fn sha256_hex(bytes: impl AsRef<[u8]>) -> String {
    hex(ring::digest::digest(&ring::digest::SHA256, bytes.as_ref()).as_ref())
}

/// `bytes` as lowercase hex.
pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub(crate) fn decode_hex(value: &[u8]) -> io::Result<Vec<u8>> {
    let decoded: Option<Vec<u8>> = value
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| {
            std::str::from_utf8(pair)
                .ok()
                .and_then(|pair| u8::from_str_radix(pair, 16).ok())
        })
        .collect();
    decoded
        .filter(|_| value.len().is_multiple_of(2))
        .ok_or_else(|| io::Error::other("invalid encoded environment"))
}

/// A fresh random hex token: SHA-256 of 16 bytes from /dev/urandom.
pub(crate) fn random_hex() -> io::Result<String> {
    let mut bytes = [0; 16];
    fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(sha256_hex(bytes))
}

/// Seconds since the Unix epoch; 0 for a clock before it.
pub(crate) fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs())
}

/// The RFC 3339 UTC time for a Unix timestamp in seconds. `box list`'s
/// `created` and the egress log's `time` share this one shape.
pub(crate) fn rfc3339(seconds: i64) -> String {
    let days = seconds.div_euclid(86_400);
    let time = seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let (hour, minute, second) = (time / 3_600, time % 3_600 / 60, time % 60);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

/// Days since 1970-01-01 to a proleptic Gregorian date, after Howard
/// Hinnant's `civil_from_days` (public domain).
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(month <= 2), month, day)
}

pub(crate) fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 7] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB", "EiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}
