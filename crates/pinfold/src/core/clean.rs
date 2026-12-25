//! Automatic maintenance: pinfold only removes what it created.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use nix::fcntl::Flock;

use crate::core::image::{self, ImageInfo};
use crate::core::runtime::{self, BoxInfo, sockets};
use crate::core::{ownership, runs};
use crate::dirs;

pub const PROFILE_LABEL: &str = "dev.pinfold.profile";
/// The label naming a project source on an image, and the project on a box.
pub const PROJECT_LABEL: &str = "dev.pinfold.project";
/// The two labels naming a profile's or a project's source on an image. A
/// caller's name lives only in its `localhost/pinfold/image-<NAME>` tags.
pub const FAMILY_LABELS: [&str; 2] = [PROFILE_LABEL, PROJECT_LABEL];
/// The label recording the digest of the image an image was built from.
pub const BASE_LABEL: &str = "dev.pinfold.base";
pub const OWNER_LABEL: &str = "dev.pinfold.owner";
const PASS_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);

/// Run the daily pass if a day has passed. A problem goes to stderr; the
/// caller's command continues.
pub fn maintain() {
    if let Err(error) = maintain_due() {
        eprintln!("pinfold: maintenance: {error}");
    }
}

/// The stamp's mtime is the last pass.
fn maintain_due() -> io::Result<()> {
    let state = dirs::state_dir()?;
    let stamp = state.join("maintenance");
    if fs::metadata(&stamp)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|last| last.elapsed().ok())
        .is_some_and(|age| age < PASS_INTERVAL)
    {
        return Ok(());
    }
    // Claim the day before the work, so a failed pass waits for the next day
    // instead of running before every command.
    fs::create_dir_all(&state)?;
    fs::write(&stamp, [])?;
    // Every step is attempted; a failure is reported and the rest continue.
    // A dead box's claim stays until `clean` or `box down` retires it.
    report("runs", runs::retired().and_then(remove_paths));
    report("images", image::collect_unreferenced());
    report("sockets", sweep_sockets());
    Ok(())
}

fn report(what: &str, result: io::Result<()>) {
    if let Err(error) = result {
        eprintln!("pinfold: maintenance: {what}: {error}");
    }
}

/// One runtime box list, split for Maintenance.
pub struct Boxes {
    /// The state dirs of pinfold boxes whose owner is gone.
    pub dead: Vec<PathBuf>,
    /// Pinfold boxes the runtime reports running, with their memory limit,
    /// for doctor.
    pub running: Vec<(String, u64)>,
}

/// Read the runtime's box list once.
pub fn boxes() -> io::Result<Boxes> {
    let mut dead = Vec::new();
    let mut running = Vec::new();
    for box_ in runtime::list()? {
        let observed = (|| {
            if owner(&box_)?.1 {
                return Ok(None);
            }
            Ok::<_, io::Error>(ownership::record(&box_.id)?.map(|record| record.state_dir))
        })();
        match observed {
            Ok(state_dir) => dead.extend(state_dir),
            Err(error) => eprintln!("pinfold: box inventory {:?}: {error}", box_.id),
        }
        if box_.running {
            running.push((box_.id, box_.memory_limit));
        }
    }
    Ok(Boxes { dead, running })
}

/// Labels identify the generation; the stable lock decides its liveness.
pub fn owner(box_: &BoxInfo) -> io::Result<(Option<i32>, bool)> {
    let owner = box_
        .labels
        .get(OWNER_LABEL)
        .and_then(|pid| pid.parse::<i32>().ok());
    let matching = ownership::record(&box_.id)?.is_some_and(|record| {
        box_.labels.get(ownership::GENERATION_LABEL) == Some(&record.generation)
    });
    let alive = matching && ownership::name_alive(&box_.id)?;
    Ok((owner, alive))
}

/// Remove the observed generation only while its name is unowned.
/// Return whether a matching runtime box was removed.
pub fn remove_orphan(
    name: &str,
    generation: Option<&str>,
    _lock: &Flock<File>,
) -> io::Result<bool> {
    if let Some(record) = ownership::record(name)? {
        if Some(record.generation.as_str()) != generation {
            return Ok(false);
        }
        let removed = !record.retiring && record.described.is_some();
        ownership::remove_record(name, &record.generation)?;
        return Ok(removed);
    }
    let _ = fs::remove_dir_all(dirs::box_state_dir(name)?);
    Ok(false)
}

/// Remove the artifact versions this binary does not pin, unless another
/// version may be about to boot a VM from one: while a box of this state
/// root starts, a disk of it is resized, or a build of this cache root runs.
/// A VM that has started needs none, so a ready box does not count; its
/// owner installs a missing Codex helper again when it refreshes a login.
/// Return whether they went.
pub fn remove_unpinned(versions: Vec<PathBuf>) -> io::Result<bool> {
    let state = dirs::resolve_host_path(&dirs::state_dir()?)?;
    let cache = dirs::resolve_host_path(&dirs::cache_dir()?)?;
    for record in ownership::records()? {
        let dir = dirs::resolve_host_path(&record.state_dir)?;
        if !record.ready
            && (dir.starts_with(&state) || dir.starts_with(&cache))
            && ownership::name_alive(&record.name)?
        {
            return Ok(false);
        }
    }
    for disk in runtime::list_disks()? {
        if ownership::disk_busy(&disk.name)? {
            return Ok(false);
        }
    }
    remove_paths(versions)?;
    Ok(true)
}

/// Retire every dead claim no VM holds, then sweep leftover sockets.
pub fn retire_dead_claims() -> io::Result<()> {
    for record in ownership::readable_records("dead claims")? {
        let result = (|| {
            let Some(lock) = ownership::try_name_lock(&record.name)? else {
                return Ok(());
            };
            // A claim replaced since inventory is never pruned by it.
            if ownership::record(&record.name)?
                .is_none_or(|current| current.generation != record.generation)
            {
                return Ok(());
            }
            // A build job's claim, from any cache root, is recovered as the
            // build cache's is.
            if !record.images.is_empty() {
                return crate::core::image::preparation::retire_orphan_job(&record.name, &lock);
            }
            ownership::remove_record(&record.name, &record.generation)
        })();
        if let Err(error) = result {
            eprintln!("pinfold: dead claim {:?}: {error}", record.name);
        }
    }
    sweep_sockets()
}

/// Remove generation sockets no claim of any state root names.
fn sweep_sockets() -> io::Result<()> {
    // Read before the claims: a claim is published before its sockets are
    // bound, so a listed socket without one belongs to no start.
    let bound = sockets::generations()?;
    let claimed: BTreeSet<String> = match ownership::records() {
        Ok(records) => records
            .into_iter()
            .map(|record| record.generation)
            .collect(),
        Err(error) => {
            eprintln!("pinfold: socket cleanup: recordless sweep skipped: {error}");
            return Ok(());
        }
    };
    for (generation, path) in bound {
        if !claimed.contains(&generation)
            && let Err(error) = sockets::unlink(&path)
        {
            eprintln!("pinfold: socket cleanup: {error}");
        }
    }
    Ok(())
}

/// Remove each path, a directory with everything under it. A path already
/// gone counts as removed.
pub fn remove_paths(paths: Vec<PathBuf>) -> io::Result<()> {
    for path in paths {
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_dir() => fs::remove_dir_all(&path)?,
            Ok(_) => fs::remove_file(&path)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// The bytes a file or directory allocates on the host, without following
/// symlinks, so a sparse file counts its written blocks, not its length.
/// An unreadable entry counts as nothing.
pub fn path_bytes(path: &Path) -> u64 {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => metadata.blocks() * 512,
        Ok(metadata) if metadata.is_dir() => fs::read_dir(path)
            .map(|entries| {
                entries
                    .flatten()
                    .map(|entry| path_bytes(&entry.path()))
                    .sum()
            })
            .unwrap_or(0),
        _ => 0,
    }
}

/// The `localhost/pinfold/` repository a reference tags.
fn repository(reference: &str) -> Option<&str> {
    let (repository, _) = reference.rsplit_once(':')?;
    repository
        .starts_with("localhost/pinfold/")
        .then_some(repository)
}

/// The caller image name a reference tags, `localhost/pinfold/image-<NAME>:<tag>`.
/// `None` for any other reference.
fn caller_source(reference: &str) -> Option<&str> {
    repository(reference)?.strip_prefix("localhost/pinfold/image-")
}

/// What [`remove_images`] removed, and what a box still uses.
/// `pinfold image rm` prints both lists.
pub struct Removed {
    /// The ids it took a name from, one each.
    pub ids: Vec<String>,
    /// The ids whose last name stayed because a box uses the image.
    pub in_use: Vec<String>,
}

/// The profile and project sources the store's images name, as
/// `(label, source)`, each with whether a box uses one of its
/// images.
pub fn managed_sources() -> io::Result<BTreeMap<(&'static str, String), bool>> {
    let mut sources = BTreeMap::new();
    for image in image::list_images()? {
        let in_use = image::preparation::catalog::leased(&image.id)?;
        for label in FAMILY_LABELS {
            if let Some(source) = image.labels.get(label).filter(|value| !value.is_empty()) {
                *sources.entry((label, source.clone())).or_default() |= in_use;
            }
        }
    }
    Ok(sources)
}

/// The tags of one source: a caller image name (`label` `None`), or a
/// profile or project. A profile or a project, and the agent images built on
/// them, carry `label = source`; a caller name lives only in its
/// `localhost/pinfold/image-<NAME>` tags.
pub fn source_images(label: Option<&str>, source: &str) -> io::Result<Vec<ImageInfo>> {
    let mut images = image::list_images()?;
    images.retain(|image| match label {
        Some(label) => image.labels.get(label).map(String::as_str) == Some(source),
        None => caller_source(&image.reference) == Some(source),
    });
    Ok(images)
}

/// Remove the names in `listed` that still name the image they did, except
/// an image's last name while a box uses it: a project's sessions find its
/// running box's image by that name. Another name of a shared image stays.
pub fn remove_images(listed: &[ImageInfo]) -> io::Result<Removed> {
    let (mut unnamed, mut kept) = (BTreeSet::new(), BTreeSet::new());
    for image in listed {
        if image::remove_image(&image.reference, &image.id)? {
            unnamed.insert(image.id.clone());
        } else {
            kept.insert(image.id.clone());
        }
    }
    Ok(Removed {
        ids: unnamed.difference(&kept).cloned().collect(),
        in_use: kept.into_iter().collect(),
    })
}
