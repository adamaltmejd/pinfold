//! `pinfold profile [list|new]` handlers.

use std::collections::BTreeSet;
use std::fs;
use std::io;

use super::{print_table, usage};
use crate::core::profile::{self, Profile};
use crate::dirs;
use crate::formatting::terminal_text;
use crate::project::config::Config;

pub fn profile(args: &[String]) -> io::Result<i32> {
    match args.first().map(String::as_str) {
        Some("new") => profile_new(&args[1..]).map(|()| 0),
        None => profile_list(),
        Some("list") if args.len() == 1 => profile_list(),
        Some("list") => Err(usage("profile", "list takes no arguments")),
        Some(verb) => Err(usage("profile", &format!("unknown profile verb {verb:?}"))),
    }
}

/// Every profile, built in or the user's, with where it lives. When `PINFOLD_PROJECT` names a configured project, `*` marks its selected profile.
fn profile_list() -> io::Result<i32> {
    let user_dir = profile::user_dir()?;
    let mut names: BTreeSet<String> = profile::BUILT_IN.map(String::from).into();
    for entry in dirs::entries(&user_dir)? {
        if let Some(name) = entry.file_name().to_str()
            && entry.path().is_dir()
            && profile::check_name("profile", name).is_ok()
        {
            names.insert(name.to_string());
        }
    }
    let selected = crate::project::state::optional_project(None, None)
        .ok()
        .flatten()
        .and_then(|name| Config::load(&name).ok())
        .map(|config| config.profile.name);
    let mut rows = vec![["", "PROFILE", "WHERE"].map(String::from).to_vec()];
    for name in names {
        let mark = if selected.as_ref() == Some(&name) {
            "*"
        } else {
            ""
        };
        // A user directory wins whole, as `Profile::link` decides.
        let dir = user_dir.join(&name);
        let place = if dir.is_dir() {
            format!("{} (editable)", terminal_text(&dir.to_string_lossy()))
        } else {
            "built in".to_string()
        };
        rows.push(vec![mark.to_string(), terminal_text(&name), place]);
    }
    print_table(&rows);
    Ok(0)
}

fn profile_new(args: &[String]) -> io::Result<()> {
    let mut name = None;
    let mut from = None;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--from" => {
                from = Some(
                    args.next()
                        .ok_or_else(|| usage("profile", "--from needs a profile name"))?
                        .clone(),
                );
            }
            option if option.starts_with("--") => {
                return Err(usage(
                    "profile",
                    &format!("unknown profile option {option:?}"),
                ));
            }
            value if name.is_none() => name = Some(value.to_string()),
            _ => return Err(usage("profile", "profile new takes one name")),
        }
    }
    let name = name.ok_or_else(|| usage("profile", "profile new needs a name"))?;
    let from = from.unwrap_or_else(|| "default".to_string());
    profile::check_name("profile", &name)?;
    let source = Profile::link(&from);
    let profiles = profile::user_dir()?;
    fs::create_dir_all(&profiles)?;
    let target = profiles.join(&name);
    fs::create_dir(&target).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!(
                "profile {name:?} at {}: {error}",
                terminal_text(&target.to_string_lossy())
            ),
        )
    })?;
    let result = source.and_then(|source| profile::write_profile(&source, &target));
    if result.is_err() {
        // Do not leave a half-written profile behind to load or block a retry.
        let _ = fs::remove_dir_all(&target);
    }
    result
}
