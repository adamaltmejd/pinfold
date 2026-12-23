//! `pinfold clean` orchestration and disk-usage measurement shared with `doctor`.

use std::fs;
use std::io::{self, Write};
use std::path::PathBuf;

use super::{human_size, println, usage};
use crate::core::{artifacts, clean, image, profile, runs, runtime};
use crate::dirs;
use crate::formatting::terminal_text;

pub fn clean(args: &[String]) -> io::Result<i32> {
    let dry_run = match args {
        [] => false,
        [flag] if flag == "--dry-run" => true,
        _ => return Err(usage("clean", "clean takes only --dry-run")),
    };
    let plan = CleanPlan::measure()?;
    let total = human_size(plan.total());
    let action = if dry_run {
        format!("dry run; {total} measured")
    } else {
        format!("{total} measured; removing unused data")
    };
    println!("pinfold clean: {action}");
    plan.print();
    // An image inventory failure keeps every image, and the rest of clean
    // goes on.
    let retired = retired_sources().unwrap_or_else(|error| {
        let _ = writeln!(io::stderr(), "pinfold clean: retired images: {error}");
        Vec::new()
    });
    for (label, source, in_use) in retired {
        let name = terminal_text(&retired_name(label, &source));
        match (in_use, dry_run) {
            (false, true) => println!("  would remove retired image: {name}"),
            (false, false) => println!("  removes retired image: {name}"),
            (true, true) => println!("  would keep retired image: {name}: a box uses it"),
            (true, false) => println!("  keeps retired image: {name}: a box uses it"),
        }
    }
    if !dry_run {
        let (disk_count, before) = (plan.disk_count, plan.sizes());
        let removal = plan.remove();
        // A failed measurement leaves the removal's outcome as it was.
        match CleanPlan::measure() {
            Ok(after) => {
                // Saturating: run records and a box's disk may grow meanwhile.
                let freed: Vec<_> = before
                    .into_iter()
                    .zip(after.sizes())
                    .map(|((what, was), (_, now))| (what, was.saturating_sub(now)))
                    .collect();
                let total = freed.iter().map(|(_, bytes)| bytes).sum();
                println!("pinfold clean: freed {}", human_size(total));
                for (what, bytes) in freed.into_iter().filter(|(_, bytes)| *bytes > 0) {
                    println!("  {what}: {}", human_size(bytes));
                }
            }
            Err(error) => {
                let _ = writeln!(
                    io::stderr(),
                    "pinfold clean: measuring what was freed: {error}"
                );
            }
        }
        removal?;
        if disk_count > 0 {
            println!("pinfold clean: disks kept (pinfold disk list)");
        }
    }
    Ok(0)
}

/// The managed sources whose source is gone (Maintenance), as `(label,
/// source, in use)`: a profile with no user directory and no built-in of
/// its name, a project with no state directory. A profile path that cannot
/// be read keeps its images.
fn retired_sources() -> io::Result<Vec<(&'static str, String, bool)>> {
    let profiles = profile::user_dir()?;
    let mut retired = Vec::new();
    for ((label, source), in_use) in clean::managed_sources()? {
        let gone = if label == clean::PROFILE_LABEL {
            profile::check_name("profile", &source).is_ok()
                && !profile::BUILT_IN.contains(&source.as_str())
                && matches!(fs::metadata(profiles.join(&source)),
                    Err(error) if error.kind() == io::ErrorKind::NotFound)
        } else {
            !project_state_exists(&source)?
        };
        if gone {
            retired.push((label, source, in_use));
        }
    }
    Ok(retired)
}

/// Whether `projects/<id>` exists under the state root.
fn project_state_exists(id: &str) -> io::Result<bool> {
    Ok(crate::pi::state::state_dirs()?.iter().any(|dir| dir == id))
}

/// `profile-<name>` or `project-<id>`, as the image's repository names it.
fn retired_name(label: &str, source: &str) -> String {
    format!("{}-{source}", label.trim_start_matches("dev.pinfold."))
}

fn disks_text(count: usize) -> String {
    format!("{count} disk{}", if count == 1 { "" } else { "s" })
}

/// Disk categories and paths for one `clean` pass, measured before removal.
/// `doctor` measures with it too, and removes nothing.
pub(super) struct CleanPlan {
    /// The pass's box list from `measure`.
    pub(super) boxes: clean::Boxes,
    /// Unpinned artifact versions. Dead boxes' state dirs count in
    /// `unused_bytes` only.
    unpinned: Vec<PathBuf>,
    /// Retired runs' directories.
    runs: Vec<PathBuf>,
    run_bytes: u64,
    /// Every disk's allocated bytes, a category of its own.
    disk_bytes: u64,
    disk_count: usize,
    unused_bytes: u64,
    build_cache_bytes: u64,
}

impl CleanPlan {
    pub(super) fn measure() -> io::Result<CleanPlan> {
        let boxes = clean::boxes()?;
        let unpinned = artifacts::unpinned_versions()?;
        let runs = match runs::retired() {
            Ok(runs) => runs,
            Err(error) => {
                let _ = writeln!(
                    io::stderr(),
                    "pinfold: run retention: {error}; keeping run records"
                );
                Vec::new()
            }
        };
        let run_bytes = dirs::entries(&dirs::runs_dir()?)?
            .iter()
            .map(|entry| clean::path_bytes(&entry.path()))
            .sum();

        let disks = runtime::list_disks()?;
        Ok(CleanPlan {
            build_cache_bytes: image::build_cache_bytes()?,
            unused_bytes: unpinned
                .iter()
                .chain(&boxes.dead)
                .map(|path| clean::path_bytes(path))
                .sum(),
            boxes,
            unpinned,
            run_bytes,
            runs,
            disk_bytes: disks.iter().map(|disk| disk.allocated).sum(),
            disk_count: disks.len(),
        })
    }

    /// Measured disk use. Build-cache backing storage includes filesystem
    /// overhead and active records, so pruning may reclaim less.
    pub(super) fn total(&self) -> u64 {
        self.sizes().iter().map(|(_, bytes)| bytes).sum()
    }

    /// Bytes per category, in listing order.
    fn sizes(&self) -> [(&'static str, u64); 4] {
        [
            ("unused artifacts and dead boxes", self.unused_bytes),
            ("run records", self.run_bytes),
            ("build cache", self.build_cache_bytes),
            ("disks", self.disk_bytes),
        ]
    }

    pub(super) fn print(&self) {
        println!(
            "  unused artifacts and dead boxes: {}",
            human_size(self.unused_bytes)
        );
        println!("  run records: {}", human_size(self.run_bytes));
        println!(
            "  build cache: {} allocated; clean frees its unused part",
            human_size(self.build_cache_bytes)
        );
        let disks = human_size(self.disk_bytes);
        if self.disk_count == 0 {
            println!("  disks: {disks}");
        } else {
            println!(
                "  disks: {disks} in {}; clean keeps them (pinfold disk list)",
                disks_text(self.disk_count)
            );
            println!("    remove with `pinfold rm PROJECT` or `pinfold disk rm NAME|--all`");
        }
    }

    /// Remove everything the plan measured, then the builds older than
    /// each source's newest. Image sizes are unmeasured: the runtime's image
    /// list carries none.
    fn remove(self) -> io::Result<()> {
        clean::retire_dead_claims()?;
        if let Err(error) = image::purge_build_cache() {
            let _ = writeln!(io::stderr(), "pinfold clean: build cache: {error}; kept");
        }
        if !self.unpinned.is_empty() {
            match clean::remove_unpinned(self.unpinned) {
                Ok(true) => {}
                Ok(false) => println!(
                    "pinfold clean: unused artifacts: a box start, build or resize runs; kept; run `pinfold clean` again later"
                ),
                Err(error) => {
                    let _ = writeln!(io::stderr(), "pinfold clean: unused artifacts: {error}");
                }
            }
        }
        clean::remove_paths(self.runs)?;
        if let Err(error) = (|| -> io::Result<()> {
            for (label, source, _) in retired_sources()? {
                let name = terminal_text(&retired_name(label, &source));
                let _lock = if label == clean::PROJECT_LABEL {
                    match crate::core::ownership::try_project_lock(&source)? {
                        Some(lock) if !project_state_exists(&source)? => Some(lock),
                        _ => continue,
                    }
                } else {
                    None
                };
                match clean::source_images(Some(label), &source)
                    .and_then(|images| clean::remove_images(&images))
                {
                    Ok(removed) if !removed.in_use.is_empty() => {
                        println!("pinfold clean: retired image {name}: a box uses it; kept")
                    }
                    Ok(_) => {}
                    Err(error) => {
                        let _ = writeln!(
                            io::stderr(),
                            "pinfold clean: retired image {name}: {error}; kept"
                        );
                    }
                }
            }
            Ok(())
        })() {
            let _ = writeln!(io::stderr(), "pinfold clean: retired images: {error}; kept");
        }
        if let Err(error) = clean::keep_newest_images(None) {
            let _ = writeln!(io::stderr(), "pinfold clean: images: {error}; kept");
        }
        Ok(())
    }
}
