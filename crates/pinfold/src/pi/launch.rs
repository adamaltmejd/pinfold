//! Assemble one project's box and run a command in it.

use std::collections::BTreeMap;
use std::env;
use std::io;
use std::os::fd::BorrowedFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use tokio::runtime::Builder;

use crate::config::{Config, ProjectMount};
use crate::core::r#box::{Box, RefusalReason, Shutdown, Signals, UpError};
use crate::core::clean;
use crate::core::crossing::CrossingError;
use crate::core::image::ImageInfo;
use crate::core::plan::{Disk, Egress, Env, Mount, MountKind, Plan};
use crate::core::{disk, image};
use crate::formatting::terminal_text;
use crate::pi::context::Context;
use crate::pi::state::{self, project_id};

/// One crossing for the Git remote helper: find the disk project at the
/// current directory, let CHECK refuse its root, then run WORK against the
/// box that attaches its project disk, or a transient box on that disk,
/// without egress, when none does. WORK gets the box's name,
/// the root, its guest path and a flag that a signal, the box's end
/// or Git closing GIT, the helper's input, sets.
pub(crate) fn cross<T, W>(
    check: impl FnOnce(&Path) -> io::Result<()>,
    git: BorrowedFd<'_>,
    work: W,
) -> io::Result<Result<T, CrossingError>>
where
    T: Send + 'static,
    W: FnOnce(&str, &Path, &str, &AtomicBool) -> Result<T, CrossingError> + Send + 'static,
{
    let runtime = Builder::new_current_thread().enable_all().build()?;
    runtime.block_on(async {
        // Git sends nothing while it waits on the helper, so its input
        // closing means Git is gone: every wait below, the crossing
        // included, ends as on SIGHUP. Cancelling the crossing closes the
        // box command's connection, so the box stops it as a departed
        // client's.
        let mut signals = Signals::new()?.with_closing(git)?;
        let interrupted = |signal: nix::sys::signal::Signal| {
            io::Error::new(io::ErrorKind::Interrupted, format!("interrupted by {signal}"))
        };
        let cwd = state::canonical(&env::current_dir()?)?;
        crate::pi::session::refuse_covering_share(&cwd, &mut signals).await?;
        let context = Context::candidate(&cwd)?;
        let root = context.root.clone();
        check(&root)?;
        let mut lease = match crate::pi::session::borrow(&root, &mut signals).await {
            Ok(lease) => lease,
            Err(error) => return Err(signals.last().map_or(error, interrupted)),
        };
        let result = async {
            // The owner's root probe precedes reading a different configuration root.
            let mut config = Config::load(&root)?;
            // Shares never grant crossing leases; a live lease is a disk owner.
            if lease.name().is_some() {
                config.mount = ProjectMount::Disk;
            }
            context.check_worktree(config.mount)?;
            config.check_host_paths(&root)?;
            // Admission precedes automatic maintenance; the lease still
            // holds shared project ownership.
            clean::maintain();
            let id = project_id(&root);
            let [_, disk] = state::disk_names(&id);
            utf8(&root, "project root")?;
            let guest = state::guest_root(ProjectMount::Disk, &root)
                .to_string_lossy()
                .into_owned();
            let no_disk = || {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    "this project has no project disk yet; start it with `pinfold -- CMD`",
                )
            };
            let (name, mut box_) = if let Some(name) = lease.name().map(str::to_string) {
                lease.release_launch();
                (name, None)
            } else {
                if !crate::core::runtime::list_disks()?
                    .iter()
                    .any(|listed| listed.name == disk)
                    || disk::unfilled(&disk)?
                {
                    return Err(no_disk());
                }
                let image = resolve_image(&config, &id);
                let plan = Plan {
                    disks: vec![empty_writable_disk(disk, Path::new(state::WORK), None)],
                    ..box_plan(&config, &id, &image)?
                };
                // A disk removed since the check above fails the claim
                // instead of being created empty.
                let box_ = match Box::up_existing(&plan, &mut signals).await {
                    Ok(box_) => box_,
                    Err(UpError::Control) => {
                        return Ok(Err(CrossingError::Failed(
                            "the transient box was stopped before ready".to_string(),
                        )));
                    }
                    Err(UpError::Signal) => {
                        return Err(interrupted(
                            signals
                                .last()
                                .unwrap_or(nix::sys::signal::Signal::SIGTERM),
                        ));
                    }
                    Err(UpError::Refused(refusal))
                        if refusal.reason == RefusalReason::DiskMissing =>
                    {
                        return Err(no_disk());
                    }
                    Err(UpError::Refused(refusal)) => {
                        return Ok(Err(CrossingError::Refused(refusal.reason, refusal.detail)));
                    }
                    Err(error) => return Err(error.into()),
                };
                (plan.name, Some(box_))
            };
            let cancel = std::sync::Arc::new(AtomicBool::new(false));
            let worker_cancel = cancel.clone();
            let target = name.clone();
            let mut worker = tokio::task::spawn_blocking(move || {
                work(&target, &root, &guest, &worker_cancel)
            });
            let (crossed, terminal) = tokio::select! {
                biased;
                crossed = &mut worker => (
                    crossed.map_err(|error| io::Error::other(format!("crossing failed: {error}"))),
                    Some(Shutdown::Signal.terminal()),
                ),
                ended = async {
                    match box_.as_mut() {
                        Some(box_) => box_.ended().await,
                        None => {
                            let _ = lease.ended().await;
                            Ok(Shutdown::Signal)
                        },
                    }
                } => {
                    cancel.store(true, Ordering::Release);
                    let _ = worker.await;
                    let generation = box_.as_ref().map_or(name.as_str(), |box_| box_.run_id.as_str());
                    match ended {
                        Ok(ended) => (
                            Err(io::Error::other(format!("the box ended during the transfer ({generation})"))),
                            Some(ended.terminal()),
                        ),
                        Err(error) => (
                            Err(io::Error::other(crate::pi::session::ended_line(
                                &error.to_string(),
                                generation,
                            ))),
                            None,
                        ),
                    }
                },
                signal = signals.recv() => {
                    cancel.store(true, Ordering::Release);
                    let _ = worker.await;
                    (Err(interrupted(signal)), Some(Shutdown::Signal.terminal()))
                },
            };
            let down = match box_.as_mut() {
                Some(box_) => box_.down(terminal).await,
                None => Ok(()),
            };
            let crossed = crossed?;
            down?;
            Ok(crossed)
        }
        .await;
        let left = lease.leave(&mut signals).await;
        match left {
            Ok(()) => result,
            Err(error) if matches!(result, Ok(Ok(_))) => Err(error),
            Err(error) => {
                eprintln!("pinfold: {}", terminal_text(&error.to_string()));
                result
            }
        }
    })
}

/// The admitted image a launch uses, also reported without resolving the
/// runtime: an explicit image, or the agent image over the selected
/// recipe's, or that image itself when the profile has no agent recipe.
pub(crate) fn resolve_image(config: &Config, project: &str) -> String {
    match &config.image {
        Some(image) => image.clone(),
        None => config.profile.launch_ref(recipe_image(config, project)),
    }
}

/// The selected recipe's image: the project's, else the profile's.
fn recipe_image(config: &Config, project: &str) -> String {
    if config.containerfile.is_some() {
        format!("localhost/pinfold/project-{project}:latest")
    } else {
        config
            .profile
            .recipe()
            .expect("config admitted a recipe")
            .image_ref()
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct MissingManagedImage {
    pub(crate) reference: String,
    pub(crate) mount: ProjectMount,
    build: String,
}

impl std::fmt::Display for MissingManagedImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "image {} is missing; run `{}`",
            self.reference, self.build
        )
    }
}

impl std::error::Error for MissingManagedImage {}

/// The outdated images beneath and including the launched one, `base`
/// first, each with its reason, and the one build that refreshes them all.
#[derive(Default)]
pub(crate) struct Outdated {
    images: Vec<(String, String)>,
    build: String,
}

impl Outdated {
    /// One `image-outdated` warning per image.
    pub(crate) fn warnings(&self) -> Vec<String> {
        self.images
            .iter()
            .map(|(image, reason)| {
                format!(
                    "pinfold: image-outdated: image {image} {reason}; run `{}`",
                    self.build
                )
            })
            .collect()
    }
}

/// [`Outdated`] for `image` from an already resolved lookup.
pub(crate) fn outdated_images(
    config: &Config,
    project: &str,
    image: &str,
    resolved: Option<&ImageInfo>,
) -> io::Result<Outdated> {
    if config.image.is_some() {
        return match resolved {
            Some(_) => Ok(Outdated::default()),
            None => Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "image-missing: image {image} is not present locally; build or pull it explicitly"
                ),
            )),
        };
    }
    let build = match &config.containerfile {
        Some(_) => "pinfold build".to_string(),
        None => format!("pinfold build --profile {}", config.profile.name),
    };
    let Some(built) = resolved else {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            MissingManagedImage {
                reference: image.to_owned(),
                mount: config.mount,
                build,
            },
        ));
    };
    // The launched image and the images it builds on, top first, each with
    // its recipe: the agent stage's, the project's, the profile's and
    // `base`'s, where each has one. The launched image is `built`; an
    // unreadable image beneath counts as missing, since a freshness hint
    // never refuses a launch.
    let mut recipes = Vec::new();
    if let Some(bytes) = &config.profile.agents {
        recipes.push((image.to_owned(), image::recipe_hash(false, bytes, &[])));
    }
    if let Some((_, bytes)) = &config.containerfile {
        let reference = recipe_image(config, project);
        recipes.push((reference, image::recipe_hash(false, bytes, &[])));
    }
    for link in config.profile.links().into_iter().rev() {
        if let Some(bytes) = &link.containerfile {
            recipes.push((
                link.image_ref(),
                image::recipe_hash(true, bytes, &link.share),
            ));
        }
    }
    let images_beneath: Vec<_> = recipes
        .into_iter()
        .enumerate()
        .map(|(index, (reference, hash))| {
            let info = match index {
                0 => Some(built.clone()),
                _ => image::resolve_image(&reference).unwrap_or(None),
            };
            (info, hash)
        })
        .collect();
    // `base` first: an image is outdated when its recipe changed or its
    // recorded base is not the current image beneath it.
    let mut images = Vec::new();
    for index in (0..images_beneath.len()).rev() {
        let Some(info) = &images_beneath[index].0 else {
            continue;
        };
        let recorded = info
            .labels
            .get(clean::BASE_LABEL)
            .filter(|digest| !digest.is_empty())
            .map(String::as_str);
        let reason = if info.labels.get(image::CONTAINERFILE_LABEL)
            != Some(&images_beneath[index].1)
        {
            Some("has changed or unrecorded Containerfile inputs".to_string())
        } else if let Some((base, _)) = images_beneath.get(index + 1) {
            let current = base.as_ref().map(|base| base.id.as_str());
            (recorded != current).then(|| {
                format!(
                    "was built from image {}; its base is now {}",
                    recorded.unwrap_or("(none)"),
                    current.unwrap_or("(none)")
                )
            })
        } else {
            recorded.map(|recorded| format!("was built from image {recorded}; it now has no base"))
        };
        if let Some(reason) = reason {
            images.push((info.reference.clone(), reason));
        }
    }
    Ok(Outdated { images, build })
}

pub(crate) fn build_plan(config: &Config, id: &str, root: &Path, image: &str) -> io::Result<Plan> {
    // HOME is the project box's own; like the always-applied names it wins
    // over configured and forwarded entries.
    let mut env = config.env.clone();
    env.insert("HOME".to_string(), Env::Exact(state::HOME.to_string()));
    let guest = state::guest_root(config.mount, root);
    env.entry("PINFOLD_PROJECT".to_string())
        .or_insert(Env::Exact(utf8(&guest, "project root")?.to_string()));
    let [home, project] = state::disk_names(id);
    let mut disks = vec![empty_writable_disk(
        home,
        Path::new(state::HOME),
        config.home_disk_size.clone(),
    )];
    let mut mounts = match config.mount {
        ProjectMount::Disk => {
            disks.push(empty_writable_disk(
                project,
                Path::new(state::WORK),
                config.project_disk_size.clone(),
            ));
            Vec::new()
        }
        ProjectMount::Share => vec![Mount {
            host: root.to_path_buf(),
            guest: root.to_path_buf(),
            kind: MountKind::Share,
        }],
    };
    mounts.extend(config.folders.iter().cloned());
    Ok(Plan {
        profile: Some(config.profile.name.clone()),
        disks,
        mounts,
        env,
        egress: Some(Egress {
            allow: config.allow.clone(),
            routes: config.routes.clone(),
        }),
        ..box_plan(config, id, image)?
    })
}

/// The home step's transient box: the project box on `image` with only
/// its home disk and allowlist, and only `HOME` set. With no project
/// mount, `PINFOLD_PROJECT` would name nothing.
pub(crate) fn home_plan(config: &Config, id: &str, image: &str) -> io::Result<Plan> {
    let [home, _] = state::disk_names(id);
    Ok(Plan {
        profile: Some(config.profile.name.clone()),
        disks: vec![empty_writable_disk(
            home,
            Path::new(state::HOME),
            config.home_disk_size.clone(),
        )],
        env: BTreeMap::from([("HOME".to_string(), Env::Exact(state::HOME.to_string()))]),
        egress: Some(Egress {
            allow: config.allow.clone(),
            routes: BTreeMap::new(),
        }),
        ..box_plan(config, id, image)?
    })
}

/// At a box start, refuse a folder destination at, inside or containing
/// another's. The box layer refuses only equal destinations; a folder
/// nested in the project or home would add a mount point there, on macOS
/// in the host's project folder. Guests are canonical (configuration).
pub(crate) fn check_folder_guests(config: &Config, root: &Path) -> io::Result<()> {
    let mut taken = vec![
        match config.mount {
            ProjectMount::Share => root.to_path_buf(),
            ProjectMount::Disk => PathBuf::from(state::WORK),
        },
        PathBuf::from(state::HOME),
    ];
    for folder in &config.folders {
        if let Some(other) = taken
            .iter()
            .find(|other| folder.guest.starts_with(other) || other.starts_with(&folder.guest))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "spec: folder guest {} overlaps {}",
                    terminal_text(&folder.guest.to_string_lossy()),
                    terminal_text(&other.to_string_lossy())
                ),
            ));
        }
        taken.push(folder.guest.clone());
    }
    Ok(())
}

/// The plan both a project box and a transient crossing box start from: the
/// image, the project label and resources, and nothing else.
fn box_plan(config: &Config, id: &str, image: &str) -> io::Result<Plan> {
    Ok(Plan {
        name: format!("pi-{id}-{}", &crate::core::random_hex()?[..12]),
        image: Some(image.to_string()),
        labels: BTreeMap::from([(clean::PROJECT_LABEL.to_string(), id.to_string())]),
        cpus: Some(config.cpus),
        memory: Some(config.memory.clone()),
        ..Plan::default()
    })
}

/// A notice for each disk of `plan` whose configured size differs from the
/// size it already has: a disk keeps the size it was created with. An
/// unfilled disk is created again, at the configured size.
pub(crate) fn disk_size_notices(plan: &Plan, id: &str) -> io::Result<Vec<String>> {
    let sized: Vec<&Disk> = plan.disks.iter().filter(|d| d.size.is_some()).collect();
    if sized.is_empty() {
        return Ok(Vec::new());
    }
    let [home, _] = state::disk_names(id);
    let listed = crate::core::runtime::list_disks()?;
    let gib = |bytes: u64| match bytes % (1 << 30) {
        0 => format!("{}G", bytes >> 30),
        _ => format!("{bytes} bytes"),
    };
    let mut notices = Vec::new();
    for want in sized {
        let Some(have) = listed.iter().find(|disk| disk.name == want.name) else {
            continue;
        };
        if have.size == want.bytes() || disk::unfilled(&want.name)? {
            continue;
        }
        let key = if want.name == home {
            "home_disk_size"
        } else {
            "project_disk_size"
        };
        notices.push(format!(
            "pinfold: {key} is {}, but disk {} exists at {} and keeps that size",
            gib(want.bytes()),
            want.name,
            gib(have.size)
        ));
    }
    Ok(notices)
}

/// An empty writable disk; no host tree is copied into it.
fn empty_writable_disk(name: String, guest: &Path, size: Option<String>) -> Disk {
    Disk {
        name,
        guest: guest.to_path_buf(),
        size,
        from: None,
        readonly: false,
    }
}

/// `path` as a string, for a spec or report value; `what` names it in the
/// error. Both are JSON, so a non-UTF-8 path is refused, not made lossy.
pub(crate) fn utf8<'a>(path: &'a Path, what: &str) -> io::Result<&'a str> {
    path.to_str().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "path-not-utf8: {what} {} is not valid UTF-8",
                terminal_text(&path.to_string_lossy())
            ),
        )
    })
}
