//! Assemble one project's box and run a command in it.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use crate::core::image::ImageInfo;
use crate::core::plan::{Disk, Egress, Env, Plan};
use crate::core::{clean, disk, image};
use crate::formatting::terminal_text;
use crate::pi::config::Config;
use crate::pi::state;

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
}

impl std::fmt::Display for MissingManagedImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "image {} is missing; run `pinfold build`",
            self.reference
        )
    }
}

impl std::error::Error for MissingManagedImage {}

/// One `image-outdated` warning per outdated image beneath and including
/// the launched one, `base` first, each naming the one build that
/// refreshes them all. `resolved` is `image`'s lookup.
pub(crate) fn outdated_images(
    config: &Config,
    project: &str,
    image: &str,
    resolved: Option<&ImageInfo>,
) -> io::Result<Vec<String>> {
    if config.image.is_some() {
        return match resolved.filter(|info| info.runnable) {
            Some(_) => Ok(Vec::new()),
            None => Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "image-missing: image {image} is not present locally; build or pull it explicitly"
                ),
            )),
        };
    }
    let Some(built) = resolved.filter(|info| info.runnable) else {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            MissingManagedImage {
                reference: image.to_owned(),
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
    let mut warnings = Vec::new();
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
            warnings.push(format!(
                "pinfold: image-outdated: image {} {reason}; run `pinfold build`",
                info.reference
            ));
        }
    }
    Ok(warnings)
}

pub(crate) fn build_plan(config: &Config, id: &str, root: &Path, image: &str) -> io::Result<Plan> {
    // HOME is the project box's own; like the always-applied names it wins
    // over configured and forwarded entries.
    let mut env = config.env.clone();
    env.insert("HOME".to_string(), Env::Exact(state::HOME.to_string()));
    let guest = state::guest_root(root);
    let guest_utf8 = utf8(&guest, "project root")?.to_string();
    env.entry("PINFOLD_PROJECT".to_string())
        .or_insert(Env::Exact(guest_utf8.clone()));
    let [home, project] = state::disk_names(id);
    let disks = vec![
        empty_writable_disk(home, Path::new(state::HOME), config.home_disk_size.clone()),
        empty_writable_disk(
            project,
            Path::new(state::WORK),
            config.project_disk_size.clone(),
        ),
    ];
    let mounts = config.folders.clone();
    let project_status = Some(crate::core::plan::BoxProjectStatus {
        name: state::project_name(root),
        path: guest_utf8,
    });
    Ok(Plan {
        profile: Some(config.profile.name.clone()),
        disks,
        mounts,
        env,
        egress: Some(Egress {
            allow: config.allow.clone(),
            routes: config.routes.clone(),
        }),
        project_status,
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
/// nested in the project or home would add a mount point there, in a
/// shared project folder on the host. Guests are canonical (configuration).
pub(crate) fn check_folder_guests(config: &Config) -> io::Result<()> {
    let mut taken = vec![PathBuf::from(state::WORK), PathBuf::from(state::HOME)];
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
