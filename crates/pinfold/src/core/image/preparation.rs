//! Image preparation (builds) and completed image representations, owned
//! by pinfold. The job flow and its disks are shared; `firecracker` and
//! `vz` start, watch and stop its VMs.

pub(crate) mod catalog;
#[cfg(target_os = "linux")]
mod firecracker;
mod job;
#[cfg(target_os = "macos")]
mod vz;

#[cfg(target_os = "linux")]
use firecracker as vmm;
#[cfg(target_os = "macos")]
use vz as vmm;

use std::fs::{self, File};
use std::io;
use std::path::PathBuf;

use nix::fcntl::Flock;

use crate::core::{artifacts, clean, ownership, sha256_hex};
use crate::dirs;

pub use catalog::{list as list_images, remove as remove_image, resolve as resolve_image};
pub use job::build;

pub(crate) const LOCAL_BASE_BYTES: u64 = 4 << 30;

/// The builder cache's claim name and directory, from one resolution of
/// the cache root, so the paths a claim records are the ones its name
/// covers. The name is no box name (`plan::valid_name`), so no box verb
/// reaches the claim, and no box holds it.
fn cache() -> io::Result<(String, PathBuf)> {
    let root = dirs::resolve_host_path(&dirs::cache_dir()?)?;
    let name = format!(
        "builder:{}",
        &sha256_hex(root.as_os_str().as_encoded_bytes())[..32]
    );
    Ok((
        name,
        root.join("builder").join(artifacts::builder_identity()),
    ))
}

pub fn purge_build_cache() -> io::Result<()> {
    // Immutable output uses the catalog lock and image leases. A live
    // builder prevents only removal of its separate writable cache.
    catalog::collect_unreferenced()?;
    let (name, cache) = cache()?;
    let Some(idle) = ownership::try_name_lock(&name)? else {
        return Ok(());
    };
    retire_orphan_job(&name, &idle)?;
    crate::core::absent_ok(fs::remove_dir_all(cache))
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
    Ok(clean::path_bytes(&cache()?.1))
}
