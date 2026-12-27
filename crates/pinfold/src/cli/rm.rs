//! `pinfold rm NAME`: delete one project's disks, images and state.

use std::collections::BTreeMap;
use std::fs::File;
use std::io;

use super::{human_size, println, usage};
use crate::core::image::preparation::catalog;
use crate::core::{absent_ok, clean, disk, image, ownership, runtime};
use crate::formatting::terminal_text;
use crate::project::{config, session, state};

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
            "project-required: rm needs a project NAME; PINFOLD_PROJECT is not used",
        ));
    };
    let in_use = |what: &str, advice: &str| {
        io::Error::other(format!("project-in-use: {what}; nothing removed. {advice}"))
    };
    // Without a box or command of the project, `pinfold stop` ends nothing.
    let disk_in_use = |what: &str| {
        in_use(
            what,
            "Wait for a running `disk export` or `disk resize`, or end the box that holds it, then retry",
        )
    };
    // Held to the end: a box, a start and the home step each hold it shared,
    // so the disks and state listed are what goes.
    let Some(_ownership) = ownership::try_project_lock(&project)? else {
        return Err(in_use(
            "a box, a command or the home step of the project runs",
            &format!("Run `pinfold stop {project}`, or wait for the home step, then retry"),
        ));
    };
    // `disk export` takes no project ownership. Its live claim on a disk
    // would fail `retire_dead` as `owner-unavailable`.
    let names = state::disk_names(&project);
    for (disk, holders) in disk::attachments(None)? {
        for (holder, _) in holders {
            if names.contains(&disk) && ownership::name_alive(&holder)? {
                return Err(disk_in_use(&format!(
                    "box {holder:?} attaches disk {disk:?}"
                )));
            }
        }
    }
    if session::retire_dead(&project)? {
        return Err(in_use(
            "another command holds the project's box",
            "Retry when it has finished",
        ));
    }

    let disks: Vec<_> = runtime::list_disks()?
        .into_iter()
        .filter(|disk| names.contains(&disk.name))
        .collect();
    // Repeated after the question, for an export started meanwhile.
    let check_disks = || {
        for disk in &disks {
            if let Some(detail) = disk::in_use(&disk.name)? {
                return Err(disk_in_use(&detail));
            }
        }
        Ok(())
    };
    check_disks()?;
    let images = clean::source_images(Some(clean::PROJECT_LABEL), &project)?;
    let state_dir = state::project_state(&project)?;
    if disks.is_empty() && images.is_empty() && !state_dir.exists() {
        println!("Project {project} has no disks, images or state.");
        return Ok(0);
    }
    println!("Project {project}:");
    for disk in &disks {
        println!("  disk {}: {}", disk.name, human_size(disk.allocated));
    }
    let mut refs: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for image in &images {
        refs.entry(&image.id).or_default().push(&image.reference);
    }
    for (id, refs) in refs {
        let bytes = clean::path_bytes(&catalog::image_dir(id)?);
        println!(
            "  image {}: {}",
            terminal_text(&refs.join(", ")),
            human_size(bytes)
        );
    }
    println!("  state: {}", human_size(clean::path_bytes(&state_dir)));
    if !yes {
        if !session::interactive() {
            return Err(usage(
                "rm",
                "confirmation-required: nothing removed; without a terminal to ask on, rm needs --yes",
            ));
        }
        if !session::confirm_removal(&project)? {
            println!("Nothing removed.");
            return Ok(1);
        }
        check_disks()?;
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
        // Durable before the mark goes, an earlier interrupted `rm`'s too: a
        // disk that came back after a crash would have no mark.
        absent_ok(File::open(runtime::disks_dir()?).and_then(|dir| dir.sync_all()))?;
        for id in clean::remove_images(&images)?.in_use {
            println!("Kept image {id}: a box uses it; `pinfold clean` removes it later.");
        }
        // What a rebuild superseded under the project's box has no name to
        // list it by. A failure leaves it to the daily pass.
        if let Err(error) = image::collect_unreferenced() {
            eprintln!("pinfold: maintenance: {error}");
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
