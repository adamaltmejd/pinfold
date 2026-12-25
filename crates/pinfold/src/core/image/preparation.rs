//! Image preparation (builds) and completed image representations, owned
//! by pinfold. The job flow and its disks live in `job`; `vz` starts,
//! watches and stops its VMs.

pub(crate) mod catalog;
mod job;
mod vz;

use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};

use nix::fcntl::Flock;

use crate::core::{clean, ownership, sha256_hex};
use crate::dirs;

pub use catalog::{
    collect_unreferenced, list as list_images, remove as remove_image, resolve as resolve_image,
    reuse_managed,
};
pub use job::build;

pub(crate) const LOCAL_BASE_BYTES: u64 = 4 << 30;

/// The claim name of every build in the cache root, whatever its builder
/// root, and the directory of their caches, from one resolution of the cache
/// root, so the paths a claim records are the ones its name covers. The name
/// is no box name (`plan::valid_name`), so no box verb reaches the claim,
/// and no box holds it.
fn caches() -> io::Result<(String, PathBuf)> {
    let root = dirs::resolve_host_path(&dirs::cache_dir()?)?;
    let name = format!(
        "builder:{}",
        &sha256_hex(root.as_os_str().as_encoded_bytes())[..32]
    );
    Ok((name, root.join("builder")))
}

/// Every builder root's cache in `caches`: the directories a digest names.
fn every_cache(caches: &Path) -> io::Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    for entry in dirs::entries(caches)? {
        let digest = format!("sha256:{}", entry.file_name().display());
        if entry.file_type()?.is_dir() && catalog::digest_hex(&digest).is_ok() {
            found.push(entry.path());
        }
    }
    Ok(found)
}

pub fn purge_build_cache() -> io::Result<()> {
    // Immutable output uses the catalog lock and image leases. A live
    // builder prevents only removal of its separate writable cache.
    collect_unreferenced()?;
    let (name, caches) = caches()?;
    let Some(idle) = ownership::try_name_lock(&name)? else {
        return Ok(());
    };
    retire_orphan_job(&name, &idle)?;
    for cache in every_cache(&caches)? {
        // A build that a reboot ended leaves its state but no claim.
        job::writable_snapshot(&cache)?;
        fs::remove_dir_all(cache)?;
    }
    Ok(())
}

/// Retire a dead build owner's claim, under its name lock, once no VM
/// holds an image the claim records (`runtime::down`), restoring
/// permissions on its recorded state first; that state may be another
/// builder version's or another cache root's.
pub(crate) fn retire_orphan_job(name: &str, lock: &Flock<File>) -> io::Result<()> {
    if let Some(record) = ownership::retire_orphan(name, lock)? {
        job::writable_snapshot(&record.state_dir)?;
        ownership::remove_record(name, &record.generation)?;
    }
    Ok(())
}

pub fn build_cache_bytes() -> io::Result<u64> {
    let caches = every_cache(&caches()?.1)?;
    Ok(caches.iter().map(|cache| clean::path_bytes(cache)).sum())
}
