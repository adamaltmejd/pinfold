//! `pinfold build`: managed multi-stage image and home-script orchestration.

use std::io;

use super::{println, usage};
use crate::core::clean;
use crate::core::image::{self, Build, Context, Source};
use crate::core::profile::Profile;
use crate::project::config::Config;

pub fn build(project_flag: Option<&str>, args: &[String]) -> io::Result<i32> {
    let mut cache = true;
    let mut profile_name = None;
    let mut explicit = None;
    let mut forced = false;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--no-cache" => cache = false,
            "--home" => forced = true,
            "--profile" if profile_name.is_none() => {
                profile_name = Some(
                    args.next()
                        .ok_or_else(|| usage("build", "--profile needs a name"))?,
                );
            }
            name if !name.starts_with('-') && explicit.is_none() => explicit = Some(name),
            option => {
                return Err(usage("build", &format!("unknown build option {option:?}")));
            }
        }
    }
    if profile_name.is_some() && (forced || explicit.is_some() || project_flag.is_some()) {
        return Err(usage("build", "--profile builds a profile, not a project"));
    }
    let (loaded, configured) = match profile_name {
        Some(name) => (Some(Profile::load(name)?), None),
        None => {
            let project = crate::project::state::select_project(explicit, project_flag)?;
            let config = Config::load(&project)?;
            if config.image.is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "image-no-recipe: an explicit image is selected; there is nothing to build",
                ));
            }
            (None, Some((project, config)))
        }
    };
    let (profile, project) = match &configured {
        None => (loaded.as_ref().expect("--profile loaded its profile"), None),
        Some((name, config)) => (
            &config.profile,
            config
                .containerfile
                .as_ref()
                .map(|(_, bytes)| (name.clone(), bytes.clone())),
        ),
    };
    let project_selected = project.is_some();
    if project.is_none() && profile.recipe().is_none() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "image-no-recipe: profile has no Containerfile; there is nothing to build",
        ));
    }
    // `base` first: each image records the identity of the one just built
    // beneath it, and the build binds its source to it. Each is published
    // on its own, so a later failure leaves the lower ones published. The
    // agent stage, when the profile has a recipe for it, is last.
    let recipes: Vec<_> = profile
        .links()
        .into_iter()
        .filter_map(|link| {
            Some((
                Recipe::Profile,
                link.name.clone(),
                link.containerfile.clone()?,
                link.share.as_slice(),
            ))
        })
        .chain(project.map(|(id, bytes)| (Recipe::Project, id, bytes, &[][..])))
        .chain(
            profile
                .agents
                .clone()
                .map(|bytes| (Recipe::Agents, String::new(), bytes, &[][..])),
        )
        .collect();
    // The project's source is its opaque id, so progress names it in words.
    let names: Vec<&str> = recipes
        .iter()
        .map(|(recipe, source, ..)| match recipe {
            Recipe::Profile => source,
            Recipe::Project => "the project image",
            Recipe::Agents => "the agents",
        })
        .collect();
    let count = names.len();
    let selected = if project_selected {
        "this project"
    } else {
        &profile.name
    };
    if count > 1 {
        let order = names.join(", ");
        eprintln!("pinfold: {selected} needs {count} images, built in order: {order}");
    }
    let mut below: Option<image::Built> = None;
    for (index, (recipe, source, bytes, share)) in recipes.iter().enumerate() {
        let name = names[index];
        let base = below.as_ref().map(|built| built.id.clone());
        let convert = index + 1 == count || (*recipe == Recipe::Profile && source == "base");
        let source = match recipe {
            Recipe::Profile => Source::Profile(source),
            Recipe::Project => Source::Project(source),
            Recipe::Agents => {
                Source::Agents(below.as_ref().expect("the agent stage builds on an image"))
            }
        };
        let log_stage = |verb: &str| match count {
            1 if name == selected || *recipe == Recipe::Project => {
                eprintln!("pinfold: {verb} {name}")
            }
            1 => eprintln!("pinfold: {verb} {name} for {selected}"),
            _ => eprintln!("pinfold: {verb} {name} ({}/{count})", index + 1),
        };
        if cache
            && let Some(reused) = image::reuse(&source, bytes, share, base.as_deref(), convert)?
        {
            log_stage("reusing");
            below = Some(reused);
            continue;
        }
        log_stage("building");
        let built = image::build(Build {
            source,
            context: Context::Alone {
                containerfile: bytes,
                share,
            },
            cache,
            convert,
            labels: base
                .map(|digest| (clean::BASE_LABEL.to_string(), digest))
                .into_iter()
                .collect(),
        })?
        .map_err(|output| {
            eprintln!("{}", output.trim_end());
            io::Error::other("the image build failed")
        })?;
        below = Some(built);
    }
    let built = below.expect("a build has a recipe");
    println!("{}", built.latest);
    match configured {
        Some((name, config)) => crate::project::home::run(&name, &config, &built.id, forced),
        None => Ok(0),
    }
}

/// One step of a managed build, in [`build`]'s order.
#[derive(PartialEq)]
enum Recipe {
    Profile,
    Project,
    Agents,
}
