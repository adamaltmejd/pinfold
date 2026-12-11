//! `pinfold disk list|rm|resize|export` handlers.

use std::collections::BTreeMap;
use std::io;
use std::path::Path;

use super::{human_size, print_table, println, refused, usage};
use crate::core::r#box::RefusalReason;
use crate::core::{disk, profile, runtime};
use crate::formatting::terminal_text;

pub fn disk(args: &[String]) -> io::Result<i32> {
    let json = args.last().is_some_and(|arg| arg == "--json");
    let args = if json { &args[..args.len() - 1] } else { args };
    if let [verb, name, destination, rest @ ..] = args
        && verb == "export"
    {
        if profile::check_name("disk", name).is_err() {
            return Err(usage("disk export", "spec: invalid disk name"));
        }
        let image = match rest {
            [] => None,
            [flag, image] if flag == "--image" && !image.is_empty() => Some(image.as_str()),
            _ => return Err(usage("disk export", "expected NAME DEST [--image IMAGE]")),
        };
        let status = crate::core::disk_export::run(name, Path::new(destination), image)?;
        if status == 0 {
            if json {
                println!(
                    "{}",
                    serde_json::json!({"event":"exported", "disk":name, "destination":destination})
                );
            } else {
                println!(
                    "Exported {} to {} (untrusted files).",
                    terminal_text(name),
                    terminal_text(destination)
                );
            }
        }
        return Ok(status);
    }
    match args {
        [verb] if verb == "list" => {
            let attached = disk::attachments(None)?;
            let mut disks = runtime::list_disks()?;
            if json {
                for found in disks {
                    let clean = !disk::unclean(&found.name)?;
                    let usage = if disk::unfilled(&found.name)? {
                        None
                    } else {
                        found.usage
                    };
                    let boxes: Vec<_> = attached
                        .get(&found.name)
                        .into_iter()
                        .flatten()
                        .map(|(name, readonly)| {
                            serde_json::json!({ "box": name, "readonly": readonly })
                        })
                        .collect();
                    println!(
                        "{}",
                        serde_json::json!({
                            "name": found.name,
                            "size": found.size,
                            "allocated": found.allocated,
                            "used": usage.map(|u| u.used),
                            "free": usage.map(|u| u.free),
                            "inodes_used": usage.map(|u| u.inodes_used),
                            "inodes_total": usage.map(|u| u.inodes_total),
                            "attached": boxes,
                            "clean": clean,
                        })
                    );
                }
                return Ok(0);
            }
            let mut origins = BTreeMap::new();
            for project in crate::pi::state::state_dirs()? {
                for name in crate::pi::state::disk_names(&project.id) {
                    origins.insert(name, project.root.clone());
                }
            }
            disks.sort_by(|left, right| left.name.cmp(&right.name));
            let mut rows = vec![
                [
                    "NAME",
                    "USED",
                    "FREE",
                    "ALLOCATED",
                    "CAPACITY",
                    "INODES",
                    "STATE",
                    "ATTACHED",
                    "ORIGIN",
                ]
                .map(String::from)
                .to_vec(),
            ];
            for found in disks {
                let clean = !disk::unclean(&found.name)?;
                let usage = if disk::unfilled(&found.name)? {
                    None
                } else {
                    found.usage
                };
                let holders = attached
                    .get(&found.name)
                    .into_iter()
                    .flatten()
                    .map(|(name, readonly)| {
                        format!(
                            "{} ({})",
                            terminal_text(name),
                            if *readonly { "ro" } else { "rw" }
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                let origin = origins
                    .get(&found.name)
                    .map(|root| terminal_text(&root.to_string_lossy()))
                    .unwrap_or_else(|| "—".to_string());
                let used = usage.map_or_else(|| "—".to_string(), |u| human_size(u.used));
                let free = usage.map_or_else(|| "—".to_string(), |u| human_size(u.free));
                let inodes = usage.filter(|u| u.inodes_total > 0).map_or_else(
                    || "—".to_string(),
                    |u| format!("{}%", u.inodes_used * 100 / u.inodes_total),
                );
                rows.push(vec![
                    terminal_text(&found.name),
                    used,
                    free,
                    human_size(found.allocated),
                    human_size(found.size),
                    inodes,
                    if clean { "clean" } else { "unclean" }.to_string(),
                    if holders.is_empty() {
                        "—".to_string()
                    } else {
                        holders
                    },
                    origin,
                ]);
            }
            print_table(&rows);
            Ok(0)
        }
        [verb, name] if verb == "rm" && name == "--all" => {
            let mut names: Vec<String> = runtime::list_disks()?
                .into_iter()
                .map(|disk| disk.name)
                .collect();
            names.sort();
            let mut status = 0;
            for name in names {
                match remove_disk(&name, json) {
                    Ok(code) => status |= code,
                    Err(error) => {
                        if json {
                            println!(
                                "{}",
                                serde_json::json!({"event":"failed", "disk":name, "detail":error.to_string()})
                            );
                        } else {
                            eprintln!(
                                "pinfold disk rm: {}: {}",
                                terminal_text(&name),
                                terminal_text(&error.to_string())
                            );
                        }
                        status = 1;
                    }
                }
            }
            Ok(status)
        }
        [verb, name] if verb == "rm" => remove_disk(name, json),
        [verb, name, size] if verb == "resize" => resize_disk(name, size, json),
        [verb, ..] if matches!(verb.as_str(), "list" | "export" | "rm" | "resize") => {
            Err(usage(&format!("disk {verb}"), "invalid arguments"))
        }
        _ => Err(usage(
            "disk",
            "expected list, rm NAME|--all, resize NAME SIZE, or export NAME DEST [--image IMAGE], with optional --json",
        )),
    }
}

fn disk_refused(verb: &str, name: &str, json: bool, reason: RefusalReason, detail: &str) -> i32 {
    if json {
        refused("disk", Some(name), reason, detail)
    } else {
        eprintln!(
            "pinfold disk {verb}: {}: {}",
            reason.token(),
            terminal_text(detail)
        );
        1
    }
}

fn remove_disk(name: &str, json: bool) -> io::Result<i32> {
    if let Err(error) = profile::check_name("disk", name) {
        return Ok(disk_refused(
            "rm",
            name,
            json,
            RefusalReason::Spec,
            &error.to_string(),
        ));
    }
    match disk::remove(name)? {
        disk::Removal::InUse(holder) => Ok(disk_refused(
            "rm",
            name,
            json,
            RefusalReason::DiskInUse,
            &format!("box {holder:?} attaches disk {name:?}"),
        )),
        disk::Removal::Removed { existed } => {
            if json {
                println!(
                    "{}",
                    serde_json::json!({ "event": "removed", "disk": name, "existed": existed })
                );
            } else {
                println!(
                    "{} {}",
                    if existed {
                        "Removed"
                    } else {
                        "Already absent:"
                    },
                    terminal_text(name)
                );
            }
            Ok(0)
        }
    }
}

fn resize_disk(name: &str, size: &str, json: bool) -> io::Result<i32> {
    if let Err(error) = profile::check_name("disk", name) {
        return Ok(disk_refused(
            "resize",
            name,
            json,
            RefusalReason::Spec,
            &error.to_string(),
        ));
    }
    let Some(gib) = crate::core::plan::disk_gibibytes(size) else {
        return Ok(disk_refused(
            "resize",
            name,
            json,
            RefusalReason::Spec,
            &format!("disk {name:?}: size {size:?} must be a whole number of G, at least 1G"),
        ));
    };
    match disk::resize(name, gib << 30)? {
        disk::Resize::Missing => Ok(disk_refused(
            "resize",
            name,
            json,
            RefusalReason::DiskMissing,
            &format!("disk {name:?} is absent or unfilled"),
        )),
        disk::Resize::InUse(holder) => Ok(disk_refused(
            "resize",
            name,
            json,
            RefusalReason::DiskInUse,
            &format!("box {holder:?} attaches disk {name:?}"),
        )),
        disk::Resize::Unclean => Ok(disk_refused(
            "resize",
            name,
            json,
            RefusalReason::DiskUnclean,
            &format!("disk {name:?} is unclean; attach it writable once to recover it"),
        )),
        disk::Resize::Smaller { current, target } => Ok(disk_refused(
            "resize",
            name,
            json,
            RefusalReason::Spec,
            &format!(
                "disk {name:?}: target {} is smaller than current {}",
                human_size(target),
                human_size(current)
            ),
        )),
        disk::Resize::Resized { old_size, new_size } => {
            if json {
                println!(
                    "{}",
                    serde_json::json!({
                        "event": "resized",
                        "disk": name,
                        "old_size": old_size,
                        "new_size": new_size,
                    })
                );
            } else if old_size == new_size {
                println!(
                    "Unchanged {} ({})",
                    terminal_text(name),
                    human_size(new_size)
                );
            } else {
                println!(
                    "Resized {} ({} -> {})",
                    terminal_text(name),
                    human_size(old_size),
                    human_size(new_size)
                );
            }
            Ok(0)
        }
    }
}
