//! `pinfold clean` orchestration and disk-usage measurement shared with `doctor`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Write};
use std::path::PathBuf;
use std::time::Duration;

use super::{human_size, println, usage};
use crate::core::{artifacts, clean, disk, image, profile, runs, runtime};
use crate::dirs;
use crate::formatting::terminal_text;

pub fn clean(args: &[String]) -> io::Result<i32> {
    let (dry_run, idle) = parse_clean(args)?;
    let plan = CleanPlan::measure(idle.as_ref())?;
    let total = human_size(plan.total());
    let action = if dry_run {
        format!("dry run; {total} measured")
    } else {
        format!("{total} measured; removing unused data")
    };
    println!("pinfold clean: {action}");
    match idle.as_ref().map(|idle| &idle.scope) {
        Some(Scope::NoProject) => {
            println!("pinfold clean: this folder is no project pinfold runs; no project removed")
        }
        Some(Scope::Project(id))
            if !crate::pi::state::state_dirs()?
                .iter()
                .any(|project| &project.id == id) =>
        {
            println!("pinfold clean: this folder has no project state; no project removed")
        }
        _ => {}
    }
    plan.print(dry_run);
    // Under `--idle`, the projects the plan removes are gone too.
    let removing: BTreeSet<&str> = plan
        .idle_projects
        .iter()
        .filter(|project| project.attached.is_empty())
        .map(|project| project.id.as_str())
        .collect();
    // An image inventory failure keeps every image, and the rest of clean
    // goes on.
    let retired = retired_sources(&removing).unwrap_or_else(|error| {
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
        let idle_state: Vec<PathBuf> = plan
            .idle_projects
            .iter()
            .map(|project| project.dir.clone())
            .collect();
        let removal = plan.remove();
        // A failed measurement leaves the removal's outcome as it was.
        match CleanPlan::measure(idle.as_ref()) {
            Ok(mut after) => {
                // The same projects as before: one started meanwhile kept
                // its state.
                after.project_state = idle_state.iter().map(|dir| clean::path_bytes(dir)).sum();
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
        let removed = removal?;
        if disk_count > 0 {
            if idle.is_none() {
                println!("pinfold clean: disks kept (pinfold disk list)");
            } else if removed == 0 {
                println!(
                    "pinfold clean: no idle project's disks removed; disks kept (pinfold disk list)"
                );
            } else {
                println!(
                    "pinfold clean: removed {} of idle projects; others kept (pinfold disk list)",
                    disks_text(removed)
                );
            }
        }
    }
    Ok(0)
}

/// The managed sources whose source is gone (Maintenance), as `(label,
/// source, in use)`: a profile with no user directory and no built-in of
/// its name, a project with no state directory or one in `removing`. A
/// profile path that cannot be read keeps its images.
fn retired_sources(removing: &BTreeSet<&str>) -> io::Result<Vec<(&'static str, String, bool)>> {
    let profiles = profile::user_dir()?;
    let mut retired = Vec::new();
    for ((label, source), in_use) in clean::managed_sources()? {
        let gone = if label == clean::PROFILE_LABEL {
            profile::check_name("profile", &source).is_ok()
                && !profile::BUILT_IN.contains(&source.as_str())
                && matches!(fs::metadata(profiles.join(&source)),
                    Err(error) if error.kind() == io::ErrorKind::NotFound)
        } else {
            removing.contains(source.as_str()) || !project_state_exists(&source)?
        };
        if gone {
            retired.push((label, source, in_use));
        }
    }
    Ok(retired)
}

/// Whether `projects/<id>` exists under the state root, with or without a
/// readable `state.json`.
fn project_state_exists(id: &str) -> io::Result<bool> {
    Ok(dirs::entries(&dirs::state_dir()?.join("projects"))?
        .iter()
        .any(|entry| entry.file_name() == id))
}

/// `profile-<name>` or `project-<id>`, as the image's repository names it.
fn retired_name(label: &str, source: &str) -> String {
    format!("{}-{source}", label.trim_start_matches("dev.pinfold."))
}

/// Remove the images of every source gone now. A project's go under its
/// exclusive ownership, with its state's absence checked again: a first
/// start resolves its image before it records its state, under shared
/// ownership.
fn retire_images() -> io::Result<()> {
    for (label, source, _) in retired_sources(&BTreeSet::new())? {
        let name = terminal_text(&retired_name(label, &source));
        let _lock = if label == clean::PROJECT_LABEL {
            match crate::core::ownership::try_project_lock(&source)? {
                Some(lock) if !project_state_exists(&source)? => Some(lock),
                _ => continue,
            }
        } else {
            None
        };
        match clean::remove_images(Some(label), &source) {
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
}

fn disks_text(count: usize) -> String {
    format!("{count} disk{}", if count == 1 { "" } else { "s" })
}

/// Disk categories and paths for one `clean` pass, measured before removal.
/// `doctor` measures with it too, and removes nothing.
pub(super) struct CleanPlan {
    /// The pass's box list from `measure`: dead boxes to remove, and live
    /// projects to protect.
    pub(super) boxes: clean::Boxes,
    /// Unpinned artifact versions. Dead boxes' state dirs and leftover
    /// socket dirs count in `automatic_bytes` only.
    automatic: Vec<PathBuf>,
    /// Retired runs' directories.
    runs: Vec<PathBuf>,
    pub(super) run_bytes: u64,
    /// The projects `--idle` selected.
    idle_projects: Vec<IdleProject>,
    /// The selected projects' disks no live box attaches: those removal
    /// removes, after it prunes the dead boxes.
    idle_disks: usize,
    /// Every disk's allocated bytes, a category of its own.
    pub(super) disk_bytes: u64,
    disk_count: usize,
    /// Recorded checkouts that are gone or moved; their state and disks
    /// stay until `--idle --all-projects` or `disk rm`.
    pub(super) moved: Vec<PathBuf>,
    pub(super) automatic_bytes: u64,
    pub(super) project_state: u64,
    pub(super) build_cache_bytes: u64,
    idle: Option<Idle>,
}

/// A project `--idle` selected, as measured.
struct IdleProject {
    id: String,
    dir: PathBuf,
    /// The checkout its state records.
    root: PathBuf,
    /// Its disks a live box attaches, each with one holder: they stay, and
    /// keep its state.
    attached: Vec<(String, String)>,
}

/// `--idle`: the age, and which projects it may select.
#[derive(Clone)]
pub(super) struct Idle {
    age: Duration,
    scope: Scope,
}

#[derive(Clone)]
enum Scope {
    /// `--all-projects`.
    All,
    /// The project id the current folder resolves to.
    Project(String),
    /// The current folder resolves to no project.
    NoProject,
}

impl CleanPlan {
    pub(super) fn measure(idle: Option<&Idle>) -> io::Result<CleanPlan> {
        let boxes = clean::boxes()?;
        let box_paths: BTreeSet<PathBuf> = boxes
            .dead
            .iter()
            .map(|dead| dead.state_dir.clone())
            .chain(clean::leftover_socket_dirs()?)
            .collect();
        let automatic = artifacts::unpinned_versions()?;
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
        let attached = match idle {
            Some(_) => disk::attachments(None)?,
            None => BTreeMap::new(),
        };
        let dead: BTreeSet<&str> = boxes.dead.iter().map(|dead| dead.id.as_str()).collect();
        let mut idle_projects = Vec::new();
        let mut idle_disks = 0;
        let mut project_state = 0;
        let mut moved = Vec::new();
        for project in crate::pi::state::state_dirs()? {
            if !project.root.exists() {
                moved.push(project.root.clone());
            }
            if !Self::idle(&project, &boxes.live_projects, idle) {
                continue;
            }
            project_state += clean::path_bytes(&project.dir);
            let mut kept = Vec::new();
            for name in crate::pi::state::disk_names(&project.id) {
                if !disks.iter().any(|disk| disk.name == name) {
                    continue;
                }
                // The removal prunes dead boxes first.
                let holder = attached.get(&name).and_then(|holders| {
                    holders
                        .iter()
                        .find(|(holder, _)| !dead.contains(holder.as_str()))
                });
                match holder {
                    Some((holder, _)) => kept.push((name, holder.clone())),
                    None => idle_disks += 1,
                }
            }
            idle_projects.push(IdleProject {
                id: project.id,
                dir: project.dir,
                root: project.root,
                attached: kept,
            });
        }

        Ok(CleanPlan {
            boxes,
            build_cache_bytes: image::build_cache_bytes()?,
            automatic_bytes: automatic
                .iter()
                .chain(&box_paths)
                .map(|path| clean::path_bytes(path))
                .sum(),
            project_state,
            automatic,
            run_bytes,
            runs,
            idle_projects,
            idle_disks,
            disk_bytes: disks.iter().map(|disk| disk.allocated).sum(),
            disk_count: disks.len(),
            moved,
            idle: idle.cloned(),
        })
    }

    /// Measured disk use. Build-cache backing storage includes filesystem
    /// overhead and active records, so pruning may reclaim less.
    pub(super) fn total(&self) -> u64 {
        self.sizes().iter().map(|(_, bytes)| bytes).sum()
    }

    /// Bytes per category, in listing order.
    fn sizes(&self) -> [(&'static str, u64); 5] {
        [
            ("daily cleanup", self.automatic_bytes),
            ("run records", self.run_bytes),
            ("build cache", self.build_cache_bytes),
            ("project state", self.project_state),
            ("disks", self.disk_bytes),
        ]
    }

    pub(super) fn print(&self, dry_run: bool) {
        println!(
            "  reclaimable by daily cleanup: {}",
            human_size(self.automatic_bytes)
        );
        println!("  run records: {}", human_size(self.run_bytes));
        println!(
            "  build cache: {} allocated; clean frees its unused part",
            human_size(self.build_cache_bytes)
        );
        println!("  project state: {}", human_size(self.project_state));
        let disks = human_size(self.disk_bytes);
        if self.disk_count == 0 {
            println!("  disks: {disks}");
        } else if self.idle.is_some() {
            println!(
                "  disks: {disks} in {}; {} {} of idle projects (pinfold disk list)",
                disks_text(self.disk_count),
                if dry_run { "would remove" } else { "removes" },
                disks_text(self.idle_disks)
            );
            println!("    remove others with `pinfold disk rm NAME|--all`");
        } else {
            println!(
                "  disks: {disks} in {}; clean keeps them (pinfold disk list)",
                disks_text(self.disk_count)
            );
            println!(
                "    remove with `pinfold clean --idle AGE` (this folder's project, if not run for AGE; add --all-projects for every project) or `pinfold disk rm NAME|--all`"
            );
        }
        for project in &self.idle_projects {
            let root = terminal_text(&project.root.to_string_lossy());
            if project.attached.is_empty() {
                println!(
                    "  {} idle project: {root}",
                    if dry_run { "would remove" } else { "removes" }
                );
            } else {
                println!(
                    "  {} idle project's state: {root}",
                    if dry_run { "would keep" } else { "keeps" }
                );
                for (name, holder) in &project.attached {
                    println!(
                        "    disk {} is attached to box {}",
                        terminal_text(name),
                        terminal_text(holder)
                    );
                }
            }
        }
        // Under `--idle --all-projects` an idle project's state and disks
        // go too.
        let moved = if self
            .idle
            .as_ref()
            .is_some_and(|idle| matches!(idle.scope, Scope::All))
        {
            "checkout gone"
        } else {
            "checkout gone, state and disks kept"
        };
        for root in &self.moved {
            println!("  {moved}: {}", terminal_text(&root.to_string_lossy()));
        }
    }

    /// Remove everything the plan measured, then the builds older than
    /// each source's newest. Image sizes are unmeasured: the runtime's image
    /// list carries none. Returns how many disks it removed.
    fn remove(self) -> io::Result<usize> {
        clean::prune_boxes(&self.boxes);
        clean::prune_leftover_states()?;
        if let Err(error) = image::purge_build_cache() {
            let _ = writeln!(io::stderr(), "pinfold clean: build cache: {error}; kept");
        }
        clean::remove_paths(self.automatic)?;
        clean::remove_paths(self.runs)?;
        let mut locks = BTreeMap::new();
        for project in &self.idle_projects {
            if let Some(lock) = crate::core::ownership::try_project_lock(&project.id)? {
                locks.insert(project.id.as_str(), lock);
            }
        }
        let mut disk_failure = None;
        let mut removed = 0;
        if !locks.is_empty() {
            // All candidates stay locked through this one fresh snapshot.
            // A dead box a failed prune left behind keeps its project too.
            let fresh = clean::boxes()?;
            let mut live = fresh.live_projects;
            live.extend(fresh.dead.into_iter().filter_map(|dead| dead.project));
            let present: BTreeSet<String> = runtime::list_disks()?
                .into_iter()
                .map(|disk| disk.name)
                .collect();
            for project in crate::pi::state::state_dirs()? {
                if !locks.contains_key(project.id.as_str()) {
                    continue;
                }
                if Self::idle(&project, &live, self.idle.as_ref()) {
                    // Disks first: a kept disk keeps the state that names
                    // its origin, so a later clean still finds it. The
                    // locked inventory, not the measurement, picks the
                    // disks, so one made since goes too. Only a present
                    // disk reaches `disk::remove`, which reads every
                    // attachment record: an unrelated unreadable one must
                    // not keep a diskless project's state.
                    let mut kept = false;
                    for name in crate::pi::state::disk_names(&project.id)
                        .iter()
                        .filter(|name| present.contains(name.as_str()))
                    {
                        match disk::remove(name) {
                            Ok(disk::Removal::Removed { existed }) => {
                                removed += usize::from(existed)
                            }
                            Ok(disk::Removal::InUse(holder)) => {
                                kept = true;
                                println!(
                                    "pinfold clean: disk {} is attached to box {}; kept, with its project's state",
                                    terminal_text(name),
                                    terminal_text(&holder)
                                );
                            }
                            Err(error) => {
                                kept = true;
                                let _ = writeln!(
                                    io::stderr(),
                                    "pinfold clean: disk {name:?}: {error}; kept, with its project's state"
                                );
                                disk_failure.get_or_insert(error);
                            }
                        }
                    }
                    if !kept {
                        clean::remove_paths(vec![project.dir.clone()])?;
                    }
                }
            }
        }
        drop(locks);
        if let Err(error) = retire_images() {
            let _ = writeln!(io::stderr(), "pinfold clean: retired images: {error}; kept");
        }
        if let Err(error) = clean::keep_newest_images(None) {
            let _ = writeln!(io::stderr(), "pinfold clean: images: {error}; kept");
        }
        disk_failure.map_or(Ok(removed), Err)
    }

    /// Whether `--idle` selects the project: in its scope, not run for that
    /// long and no live box, one whose owner holds its lifetime lock. A
    /// moved checkout alone keeps its state and disks.
    fn idle(
        project: &crate::pi::state::StateDir,
        live: &BTreeSet<String>,
        idle: Option<&Idle>,
    ) -> bool {
        let Some(idle) = idle else {
            return false;
        };
        let in_scope = match &idle.scope {
            Scope::All => true,
            Scope::Project(id) => *id == project.id,
            Scope::NoProject => false,
        };
        let since_run = crate::core::now().saturating_sub(project.last_run);
        in_scope && !live.contains(&project.id) && since_run >= idle.age.as_secs()
    }
}

/// The project the current folder resolves to, as project commands
/// resolve it and check its mount. A folder they would refuse, such as a
/// linked worktree of a disk project, selects none.
fn current_scope() -> Scope {
    let accepted = || -> io::Result<Option<String>> {
        let context = crate::pi::context::Context::discover(&std::env::current_dir()?)?;
        match crate::pi::config::project_mount(&context.root)? {
            Some(mount) => context.check_metadata(mount)?,
            // Without a configuration the mount is unknown.
            None if context.worktree.is_some() => return Ok(None),
            None => {}
        }
        Ok(Some(crate::pi::state::project_id(&context.root)))
    };
    match accepted() {
        Ok(Some(id)) => Scope::Project(id),
        _ => Scope::NoProject,
    }
}

fn parse_clean(args: &[String]) -> io::Result<(bool, Option<Idle>)> {
    let mut dry_run = false;
    let mut idle = None;
    let mut all_projects = false;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--dry-run" => dry_run = true,
            "--idle" => {
                let value = args
                    .next()
                    .ok_or_else(|| usage("clean", "--idle needs an age like 30d"))?;
                idle = Some(parse_age(value)?);
            }
            "--all-projects" => all_projects = true,
            option => {
                return Err(usage("clean", &format!("unknown clean option {option:?}")));
            }
        }
    }
    let idle = match (idle, all_projects) {
        (None, true) => return Err(usage("clean", "--all-projects needs --idle AGE")),
        (None, false) => None,
        (Some(age), true) => Some(Idle {
            age,
            scope: Scope::All,
        }),
        (Some(age), false) => Some(Idle {
            age,
            scope: current_scope(),
        }),
    };
    Ok((dry_run, idle))
}

fn parse_age(value: &str) -> io::Result<Duration> {
    let invalid = || {
        usage(
            "clean",
            &format!("invalid age {value:?}; an age is a whole number and a unit, s, m, h or d"),
        )
    };
    let mut chars = value.chars();
    let seconds = match chars.next_back() {
        Some('s') => 1,
        Some('m') => 60,
        Some('h') => 60 * 60,
        Some('d') => 24 * 60 * 60,
        _ => return Err(invalid()),
    };
    chars
        .as_str()
        .parse::<u64>()
        .ok()
        .and_then(|number| number.checked_mul(seconds))
        .map(Duration::from_secs)
        .ok_or_else(invalid)
}
