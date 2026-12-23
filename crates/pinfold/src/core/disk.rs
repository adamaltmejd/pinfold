//! Disks: named images that outlive boxes. Attachments are recorded under
//! each box's claim; a writable attachment marks the disk unclean until
//! `down` confirms it. A disk pinfold creates is marked unfilled until its
//! box is admitted; an unfilled disk counts as absent. A failed start
//! rolls nothing back: its claim's retirement releases the disks, and the
//! marks stay.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use nix::fcntl::{Flock, FlockArg};

use crate::core::r#box::RefusalReason;
use crate::core::ownership::{self, Attachment, Claim};
use crate::core::pipe::check_cancel;
use crate::core::plan::{Disk, Plan};
use crate::core::process::diagnostic;
use crate::core::profile::Seed;
use crate::core::runtime;
use crate::dirs;
use crate::init::{STREAM_DIR, STREAM_END, STREAM_FILE, STREAM_SYMLINK};

/// One entry of a `from` tree, relative to its root.
#[derive(Clone)]
pub enum Entry {
    Dir { path: PathBuf, mode: u32 },
    File(PathBuf),
    Symlink { path: PathBuf, target: PathBuf },
}

/// A new disk whose `from` the box copies in before ready.
#[derive(Clone)]
pub struct Fill {
    pub guest: PathBuf,
    pub from: PathBuf,
    pub entries: Vec<Entry>,
}

/// A profile's `home/` seeds and the writable disk behind `$HOME` to copy
/// them into, in the box before ready.
#[derive(Clone)]
pub struct Seeding {
    /// The disk's guest root.
    pub guest: PathBuf,
    /// The plain path from the disk's guest root to `$HOME`.
    pub relative: PathBuf,
    pub seeds: Vec<Seed>,
}

/// A directory prepared as the box user below a writable disk.
#[derive(Clone)]
pub struct Directory {
    pub disk: PathBuf,
    pub relative: PathBuf,
}

/// What [`claim`] did: the disks it created and the copies they need.
#[derive(Default)]
pub struct Claimed {
    pub created: Vec<Disk>,
    pub fills: Vec<Fill>,
}

/// Each named disk's lock, taken in sorted order so two `up`s never wait
/// on each other's locks in a cycle.
fn startup_locks(names: &BTreeSet<&str>, cancel: &AtomicBool) -> io::Result<Vec<Flock<File>>> {
    let mut held = Vec::new();
    for name in names {
        loop {
            check_cancel(cancel)?;
            if let Some(lock) = ownership::try_disk_lock(name)? {
                held.push(lock);
                break;
            }
            match nix::poll::poll(&mut [], 20u16) {
                Ok(_) | Err(nix::errno::Errno::EINTR) => {}
                Err(error) => return Err(error.into()),
            }
        }
    }
    Ok(held)
}

/// Lifecycle step 2: claim `disks` for the box `claim` holds, creating any
/// that are new. Every refusal comes before anything is created.
pub fn claim(
    claim: &mut Claim,
    plan: &Plan,
    existing_only: bool,
    cancel: &AtomicBool,
) -> Result<Claimed, Result<(RefusalReason, String), io::Error>> {
    let (name, disks) = (plan.name.as_str(), plan.disks.as_slice());
    if disks.is_empty() {
        return Ok(Claimed::default());
    }
    let names: BTreeSet<&str> = disks.iter().map(|disk| disk.name.as_str()).collect();
    let _locks = startup_locks(&names, cancel).map_err(Err)?;
    check_cancel(cancel).map_err(Err)?;
    let existing: BTreeSet<String> = runtime::list_disks()
        .map_err(Err)?
        .into_iter()
        .map(|disk| disk.name)
        .collect();
    let attached = if disks.iter().any(|disk| existing.contains(&disk.name)) {
        complete_attachments(Some(name)).map_err(|error| {
            Ok((
                RefusalReason::DiskInUse,
                format!("cannot verify existing disk attachments: {error}"),
            ))
        })?
    } else {
        attachments(Some(name)).map_err(Err)?
    };
    let mut claimed = Claimed::default();
    for disk in disks {
        check_cancel(cancel).map_err(Err)?;
        let others = attached.get(&disk.name).map(Vec::as_slice).unwrap_or(&[]);
        if existing_only {
            // Export reads a disk no other box holds; a writable disk's
            // holders refuse below.
            if disk.readonly && !others.is_empty() {
                return Err(Ok((
                    RefusalReason::DiskInUse,
                    "export requires an unattached read-only disk".to_string(),
                )));
            }
            if !existing.contains(&disk.name) || unfilled(&disk.name).map_err(Err)? {
                return Err(Ok((
                    RefusalReason::DiskMissing,
                    "the requested disk is absent or unfilled".to_string(),
                )));
            }
        }
        if let Some((holder, _)) = others
            .iter()
            .find(|(_, readonly)| !disk.readonly || !readonly)
        {
            return Err(Ok((
                RefusalReason::DiskInUse,
                format!("disk {:?} is attached by box {holder:?}", disk.name),
            )));
        }
        let fresh = !existing.contains(&disk.name) || unfilled(&disk.name).map_err(Err)?;
        if disk.readonly && !fresh && unclean(&disk.name).map_err(Err)? {
            return Err(Ok((
                RefusalReason::DiskUnclean,
                format!(
                    "disk {:?} was not detached cleanly; attach it writable once to recover it",
                    disk.name
                ),
            )));
        }
        if !fresh {
            continue;
        }
        if let Some(from) = &disk.from {
            let (entries, bytes) = walk(from, cancel).map_err(Err)?;
            if bytes > disk.bytes() {
                return Err(Ok((
                    RefusalReason::Limit,
                    format!(
                        "disk {:?}: from {} holds {bytes} bytes, past its size of {}",
                        disk.name,
                        from.display(),
                        disk.bytes()
                    ),
                )));
            }
            claimed.fills.push(Fill {
                guest: disk.guest.clone(),
                from: from.clone(),
                entries,
            });
        }
        claimed.created.push(disk.clone());
    }
    let new: BTreeSet<String> = claimed
        .created
        .iter()
        .map(|disk| disk.name.clone())
        .collect();
    let attachments = |formatting: bool| {
        disks
            .iter()
            .map(|disk| Attachment {
                name: disk.name.clone(),
                readonly: disk.readonly && !(formatting && new.contains(&disk.name)),
            })
            .collect()
    };
    let result = (|| {
        // The claim records every disk before any is made, and a new one
        // as written, so its liveness covers a formatter VM writing one
        // (Disks).
        claim.attach(attachments(true))?;
        for disk in &claimed.created {
            check_cancel(cancel)?;
            // The held disk locks keep `attached` current.
            if existing.contains(&disk.name) && attached.contains_key(&disk.name) {
                return Err(io::Error::other(format!(
                    "disk {:?} is still attached",
                    disk.name
                )));
            }
            // Marked first, so a crash anywhere in the fill leaves the mark.
            mark(&disk.name, UNFILLED)?;
            if existing.contains(&disk.name) && !runtime::remove_disk(&disk.name)? {
                return Err(io::Error::other(held(&disk.name)));
            }
            runtime::create_disk(&disk.name, disk.bytes())?;
            // A new disk carries no earlier start's mark.
            unmark(&disk.name, UNCLEAN)?;
        }
        claim.attach(attachments(false))?;
        check_cancel(cancel)?;
        for disk in disks.iter().filter(|disk| !disk.readonly) {
            if !unclean(&disk.name)? {
                mark(&disk.name, UNCLEAN)?;
            }
        }
        Ok(())
    })();
    result.map_err(Err)?;
    Ok(claimed)
}

/// After a requested stop of a box that ran: the runtime synced and
/// unmounted its disks, so record each writable one clean. A box that ended
/// on its own leaves them unclean.
pub fn detached(disks: &[Disk]) -> io::Result<()> {
    for disk in disks.iter().filter(|disk| !disk.readonly) {
        unmark(&disk.name, UNCLEAN)?;
    }
    Ok(())
}

/// Readable claims pin their named disks in this state root until retirement.
/// Unreadable claims are reported. Existing attachment and deletion need all records.
/// `except` is the caller's own box.
pub fn attachments(except: Option<&str>) -> io::Result<BTreeMap<String, Vec<(String, bool)>>> {
    let mut records = Vec::new();
    for result in ownership::record_results()? {
        match result {
            Ok(record) => records.push(record),
            Err(error) => {
                diagnostic(format_args!("disk attachments: {error}"));
            }
        }
    }
    record_attachments(records, except)
}

// A wholly unreadable claim may name any existing disk. New disks and
// diagnostic inventory do not require knowing its attachments.
fn complete_attachments(except: Option<&str>) -> io::Result<BTreeMap<String, Vec<(String, bool)>>> {
    record_attachments(ownership::records()?, except)
}

fn record_attachments(
    records: Vec<ownership::Record>,
    except: Option<&str>,
) -> io::Result<BTreeMap<String, Vec<(String, bool)>>> {
    let mut attached: BTreeMap<String, Vec<(String, bool)>> = BTreeMap::new();
    let boxes = dirs::resolve_host_path(&dirs::boxes_dir()?)?;
    for record in records {
        if record.disks.is_empty() || Some(record.name.as_str()) == except {
            continue;
        }
        match dirs::resolve_host_path(&record.state_dir) {
            Ok(state) if state.parent() != Some(boxes.as_path()) => continue,
            Ok(_) => {}
            Err(error) => {
                diagnostic(format_args!("disk attachments {:?}: {error}", record.name));
            }
        }
        if record.retiring && !ownership::name_alive(&record.name).unwrap_or(true) {
            continue;
        }
        for disk in record.disks {
            attached
                .entry(disk.name)
                .or_default()
                .push((record.name.clone(), disk.readonly));
        }
    }
    Ok(attached)
}

/// Written before a writable attachment; only a confirmed `down` removes it.
const UNCLEAN: &str = "unclean";
/// Written before pinfold creates a disk; removed once its box is admitted.
const UNFILLED: &str = "unfilled";

fn marker(name: &str, kind: &str) -> io::Result<PathBuf> {
    Ok(runtime::disks_dir()?.join(format!("{name}.{kind}")))
}

/// Whether a writable attachment of the disk ended without `down`.
pub fn unclean(name: &str) -> io::Result<bool> {
    fs::exists(marker(name, UNCLEAN)?)
}

/// Whether pinfold created the disk and its box never came ready: such a
/// disk counts as absent.
pub fn unfilled(name: &str) -> io::Result<bool> {
    fs::exists(marker(name, UNFILLED)?)
}

/// Durably: a lost mark would let a dead box's disk pass as clean or filled.
fn mark(name: &str, kind: &str) -> io::Result<()> {
    let path = marker(name, kind)?;
    let dir = path.parent().expect("a marker has a directory");
    fs::create_dir_all(dir)?;
    File::create(&path)?.sync_all()?;
    File::open(dir)?.sync_all()
}

fn unmark(name: &str, kind: &str) -> io::Result<()> {
    crate::core::absent_ok(fs::remove_file(marker(name, kind)?))
}

/// Once the guest reports ready, its new disks hold their `from`, synced in
/// the guest. Each is made durable before its mark goes, and the removal is
/// durable too: a mark that came back after a crash would have the next
/// `up` replace a disk that holds work.
pub fn filled(created: &[Disk]) -> io::Result<()> {
    for disk in created {
        // Each guest write the VMM completed is in the image file, and VZ's
        // full synchronization makes guest flushes durable; this makes the
        // image's own data and metadata so.
        File::open(runtime::disk_path(&disk.name)?)?.sync_all()?;
        unmark(&disk.name, UNFILLED)?;
    }
    if !created.is_empty() {
        File::open(runtime::disks_dir()?)?.sync_all()?;
    }
    Ok(())
}

/// `from`'s tree without following symlinks, parents first, and the sum of
/// its regular files' sizes. Other file types are skipped.
pub(crate) fn walk(from: &Path, cancel: &AtomicBool) -> io::Result<(Vec<Entry>, u64)> {
    let mut entries = Vec::new();
    let mut bytes = 0u64;
    let mut pending = vec![PathBuf::new()];
    while let Some(dir) = pending.pop() {
        check_cancel(cancel)?;
        let mut children: Vec<_> = fs::read_dir(from.join(&dir))?.collect::<Result<_, _>>()?;
        children.sort_by_key(|entry| entry.file_name());
        for child in children {
            check_cancel(cancel)?;
            let path = dir.join(child.file_name());
            let metadata = fs::symlink_metadata(child.path())?;
            let kind = metadata.file_type();
            if kind.is_dir() {
                entries.push(Entry::Dir {
                    path: path.clone(),
                    mode: metadata.permissions().mode() & 0o7777,
                });
                pending.push(path);
            } else if kind.is_file() {
                bytes = bytes.saturating_add(metadata.len());
                entries.push(Entry::File(path));
            } else if kind.is_symlink() {
                entries.push(Entry::Symlink {
                    target: fs::read_link(child.path())?,
                    path,
                });
            }
        }
    }
    Ok((entries, bytes))
}

/// One stream entry's tag and path.
pub(crate) fn header(out: &mut impl Write, tag: u8, path: &Path) -> io::Result<()> {
    let bytes = path.as_os_str().as_bytes();
    out.write_all(&[tag])?;
    out.write_all(&(bytes.len() as u32).to_be_bytes())?;
    out.write_all(bytes)
}

/// Write `entries`, [`walk`]ed from `from`, as the copy stream the guest's
/// `receive_into` reads.
pub(crate) fn send(from: &Path, entries: &[Entry], out: &mut dyn Write) -> io::Result<()> {
    let mut out = io::BufWriter::new(out);
    for entry in entries {
        match entry {
            Entry::Dir { path, mode } => {
                header(&mut out, STREAM_DIR, path)?;
                out.write_all(&mode.to_be_bytes())?;
            }
            Entry::File(path) => {
                // Opened without following a symlink swapped in since the walk.
                let mut file = fs::OpenOptions::new()
                    .read(true)
                    .custom_flags(nix::libc::O_NOFOLLOW)
                    .open(from.join(path))?;
                let metadata = file.metadata()?;
                let size = metadata.len();
                header(&mut out, STREAM_FILE, path)?;
                out.write_all(&(metadata.permissions().mode() & 0o7777).to_be_bytes())?;
                out.write_all(&size.to_be_bytes())?;
                let copied = io::copy(&mut io::Read::take(&mut file, size), &mut out)?;
                if copied != size {
                    return Err(io::Error::other(format!(
                        "{} shrank during the copy",
                        from.join(path).display()
                    )));
                }
            }
            Entry::Symlink { path, target } => {
                header(&mut out, STREAM_SYMLINK, path)?;
                let target = target.as_os_str().as_bytes();
                out.write_all(&(target.len() as u32).to_be_bytes())?;
                out.write_all(target)?;
            }
        }
    }
    out.write_all(&[STREAM_END])?;
    out.flush()
}

/// Write `seeds` below `home`, a path relative to the disk's root, as the
/// copy stream `receive_into` reads with `missing`: each seed's directories, then
/// the seed.
pub fn send_seeds(home: &Path, seeds: &[Seed], out: &mut dyn Write) -> io::Result<()> {
    let mut out = io::BufWriter::new(out);
    let mut dirs = BTreeSet::new();
    for seed in seeds {
        let path = home.join(&seed.path);
        let mut parents: Vec<&Path> = path
            .ancestors()
            .skip(1)
            .filter(|dir| !dir.as_os_str().is_empty())
            .collect();
        parents.reverse();
        for dir in parents {
            if dirs.insert(dir.to_path_buf()) {
                header(&mut out, STREAM_DIR, dir)?;
                out.write_all(&0o755u32.to_be_bytes())?;
            }
        }
        header(&mut out, STREAM_FILE, &path)?;
        out.write_all(&0o644u32.to_be_bytes())?;
        out.write_all(&(seed.contents.len() as u64).to_be_bytes())?;
        out.write_all(&seed.contents)?;
    }
    out.write_all(&[STREAM_END])?;
    out.flush()
}

/// What `disk rm` did. `InUse` says by what.
pub enum Removal {
    Removed { existed: bool },
    InUse(String),
}

pub(crate) fn attached(name: &str, holder: &str) -> String {
    format!("box {holder:?} attaches disk {name:?}")
}

pub(crate) fn held(name: &str) -> String {
    format!("a running VM holds disk {name:?}")
}

/// Remove a disk no box attaches and no VM holds.
pub fn remove(name: &str) -> io::Result<Removal> {
    let _lock = ownership::disk_lock(name)?;
    if let Some((holder, _)) = complete_attachments(None)?
        .remove(name)
        .and_then(|boxes| boxes.into_iter().next())
    {
        return Ok(Removal::InUse(attached(name, &holder)));
    }
    let existed = runtime::list_disks()?.iter().any(|disk| disk.name == name);
    if existed && !runtime::remove_disk(name)? {
        return Ok(Removal::InUse(held(name)));
    }
    unmark(name, UNCLEAN)?;
    unmark(name, UNFILLED)?;
    Ok(Removal::Removed { existed })
}

/// What `disk resize` did.
pub enum Resize {
    Resized { old_size: u64, new_size: u64 },
    Missing,
    InUse(String),
    Unclean,
    Smaller { current: u64, target: u64 },
}

/// Grow an unattached, clean disk to `target_bytes` offline.
pub fn resize(name: &str, target_bytes: u64) -> io::Result<Resize> {
    let _lock = ownership::disk_lock(name)?;
    if let Some((holder, _)) = complete_attachments(None)?
        .remove(name)
        .and_then(|boxes| boxes.into_iter().next())
    {
        return Ok(Resize::InUse(attached(name, &holder)));
    }
    let path = runtime::disk_path(name)?;
    let file = match fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(nix::libc::O_NOFOLLOW)
        .open(&path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Resize::Missing),
        Err(error) => return Err(error),
    };
    let metadata = file.metadata()?;
    if !metadata.is_file() || unfilled(name)? {
        return Ok(Resize::Missing);
    }
    let Some(file) = ownership::try_flock(file, FlockArg::LockExclusiveNonblock)? else {
        return Ok(Resize::InUse(held(name)));
    };
    if unclean(name)? {
        return Ok(Resize::Unclean);
    }
    let old_size = metadata.len();
    if target_bytes < old_size {
        return Ok(Resize::Smaller {
            current: old_size,
            target: target_bytes,
        });
    }
    if target_bytes == old_size {
        return Ok(Resize::Resized {
            old_size,
            new_size: old_size,
        });
    }
    // Marked unclean before any on-disk mutation; a failed or interrupted
    // resize leaves the larger backing file marked unclean rather than
    // truncating a partially grown filesystem.
    mark(name, UNCLEAN)?;
    file.set_len(target_bytes)?;
    file.sync_all()?;
    drop(file);
    runtime::resize_disk(name)?;
    File::open(&path)?.sync_all()?;
    unmark(name, UNCLEAN)?;
    Ok(Resize::Resized {
        old_size,
        new_size: target_bytes,
    })
}
