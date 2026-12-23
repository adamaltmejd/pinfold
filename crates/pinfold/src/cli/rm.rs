//! `pinfold rm NAME`: delete one project's disks, images and state.

use std::collections::BTreeSet;
use std::io;

use super::{human_size, println, usage};
use crate::core::image::preparation::catalog;
use crate::core::{clean, disk, image, ownership, runtime};
use crate::formatting::terminal_text;
use crate::pi::{config, session, state};

pub fn rm(project_flag: Option<&str>, args: &[String]) -> io::Result<i32> {
    let mut yes = false;
    let mut explicit = None;
    for arg in args {
        match arg.as_str() {
            "--yes" => yes = true,
            name if !name.starts_with('-') && explicit.is_none() => explicit = Some(name),
            _ => return Err(usage("rm", &format!("unexpected argument {arg:?}"))),
        }
    }
    let Some(project) = state::explicit_project(explicit, project_flag)? else {
        return Err(usage(
            "rm",
            "rm needs a project NAME; PINFOLD_PROJECT is not used",
        ));
    };
    let in_use = |what: &str| {
        io::Error::other(format!(
            "project-in-use: {what}; nothing removed. `pinfold stop {project}` stops the project"
        ))
    };
    // Held to the end: a box, a start and the home step each hold it shared,
    // so what is listed is what goes.
    let Some(_ownership) = ownership::try_project_lock(&project)? else {
        return Err(in_use(
            "a box, a command or the home step of the project runs",
        ));
    };
    if session::retire_dead(&project)? {
        return Err(in_use("another command holds the project's box"));
    }

    let names = state::disk_names(&project);
    let disks: Vec<_> = runtime::list_disks()?
        .into_iter()
        .filter(|disk| names.contains(&disk.name))
        .collect();
    for disk in &disks {
        if let Some(detail) = disk::in_use(&disk.name)? {
            return Err(in_use(&detail));
        }
    }
    let images: BTreeSet<String> = image::list_images()?
        .into_iter()
        .filter(|image| image.labels.get(clean::PROJECT_LABEL) == Some(&project))
        .map(|image| image.id)
        .collect();
    let state_dir = state::project_state(&project)?;
    if disks.is_empty() && images.is_empty() && !state_dir.exists() {
        println!("Project {project} has no disks, images or state.");
        return Ok(0);
    }
    println!("Project {project}:");
    for disk in &disks {
        println!("  disk {}: {}", disk.name, human_size(disk.allocated));
    }
    let mut image_bytes = 0;
    for id in &images {
        image_bytes += clean::path_bytes(&catalog::image_dir(id)?);
    }
    println!("  images: {}, {}", images.len(), human_size(image_bytes));
    println!("  state: {}", human_size(clean::path_bytes(&state_dir)));
    if !yes {
        if !session::interactive() {
            return Err(usage(
                "rm",
                "nothing removed: without a terminal to ask on, rm needs --yes",
            ));
        }
        if !session::confirm_removal(&project)? {
            println!("Nothing removed.");
            return Ok(1);
        }
    }

    let removed = (|| {
        // The mark refuses a start until the state directory, which holds
        // it, goes last.
        state::mark_removing(&project)?;
        for disk in &disks {
            if let disk::Removal::InUse(detail) = disk::remove(&disk.name)? {
                return Err(io::Error::other(detail));
            }
        }
        let images = clean::remove_images(Some(clean::PROJECT_LABEL), &project)?;
        for id in images.in_use {
            println!("Kept image {id}: a box uses it; `pinfold clean` removes it later.");
        }
        clean::remove_paths(vec![state_dir])
    })();
    removed.map_err(|error: io::Error| {
        io::Error::other(format!(
            "{error}; the removal is unfinished, run `pinfold rm {project}` again"
        ))
    })?;
    println!(
        "Removed project {project}. Its configuration stays in {}",
        terminal_text(&config::project_dir(&project)?.to_string_lossy())
    );
    Ok(0)
}
