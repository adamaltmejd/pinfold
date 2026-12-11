//! `pinfold image build|rm` handlers.

use std::collections::BTreeMap;
use std::io;
use std::path::PathBuf;

use super::{println, refused, usage};
use crate::core::r#box::RefusalReason;
use crate::core::clean as core_clean;
use crate::core::image::{self, ImageError, ImageRequest};
use crate::core::profile;
use crate::formatting::terminal_text;

pub fn image(args: &[String]) -> io::Result<i32> {
    match args.first().map(String::as_str) {
        Some("build") => Ok(image_build(&args[1..])),
        Some("rm") => {
            let json = args.last().is_some_and(|arg| arg == "--json");
            image_rm(&args[1..args.len() - usize::from(json)], json)
        }
        Some(verb) => Err(usage("image", &format!("unknown image verb {verb:?}"))),
        None => Err(usage("image", "an image verb is required")),
    }
}

fn image_build(args: &[String]) -> i32 {
    let name = args
        .first()
        .map(String::as_str)
        .filter(|arg| !arg.starts_with("--"));
    let options = &args[usize::from(name.is_some())..];
    // A malformed invocation still reports in the form it asked for.
    let (json, parsed) = parse_image_build(name, options);
    let result = parsed
        .map_err(|detail| ImageError::Refused(RefusalReason::Spec, detail))
        .and_then(image::build_image);
    let (line, code) = match result {
        Ok(built) if !json => {
            println!("Built {}", terminal_text(&built.latest));
            return 0;
        }
        Ok(built) => (
            serde_json::json!({
                "event": "built",
                "image": name,
                "ref": built.reference,
                "latest": built.latest,
                "id": built.id,
                "labels": built.labels,
            }),
            0,
        ),
        Err(ImageError::Failed(output)) if !json => {
            eprintln!("pinfold image build: build failed");
            for line in output.lines() {
                eprintln!("{}", terminal_text(line));
            }
            return 1;
        }
        Err(ImageError::Failed(output)) => (
            serde_json::json!({ "event": "failed", "image": name, "log": output.lines().collect::<Vec<_>>() }),
            1,
        ),
        Err(ImageError::Refused(reason, detail)) => {
            return image_refused(json, "build", name, reason, &detail);
        }
    };
    println!("{line}");
    code
}

fn image_refused(
    json: bool,
    verb: &str,
    name: Option<&str>,
    reason: RefusalReason,
    detail: &str,
) -> i32 {
    if json {
        return refused("image", name, reason, detail);
    }
    eprintln!(
        "pinfold image {verb}: {}: {}",
        reason.token(),
        terminal_text(detail)
    );
    1
}

fn image_rm(args: &[String], json: bool) -> io::Result<i32> {
    let refused =
        |name, detail: String| image_refused(json, "rm", name, RefusalReason::Spec, &detail);
    let name = args.first().map(String::as_str);
    let Some(name) = name.filter(|arg| !arg.starts_with("--")) else {
        return Ok(refused(name, "image rm needs an image name".to_string()));
    };
    if args.len() > 1 {
        return Ok(refused(
            Some(name),
            format!("unknown image rm argument {:?}", args[1]),
        ));
    }
    if let Err(error) = profile::check_name("image", name) {
        return Ok(refused(Some(name), error.to_string()));
    }
    let removed = core_clean::remove_images(None, name)?;
    if !json {
        if removed.ids.is_empty() && removed.in_use.is_empty() {
            println!("No local image named {name}.");
        }
        for id in removed.ids {
            println!("Removed {name} tags from {}", terminal_text(&id));
        }
        for id in removed.in_use {
            println!(
                "Kept the last tag on {} because a box uses it.",
                terminal_text(&id)
            );
        }
        return Ok(0);
    }
    println!(
        "{}",
        serde_json::json!({
            "event": "removed",
            "image": name,
            "ids": removed.ids,
            "in_use": removed.in_use,
        })
    );
    Ok(0)
}

/// Returns whether `--json` appeared in an option position, even when the
/// invocation is malformed, so an option's value is never read as the flag.
fn parse_image_build(name: Option<&str>, args: &[String]) -> (bool, Result<ImageRequest, String>) {
    let mut json = false;
    let mut error = None;
    let mut containerfile = None;
    let mut context = None;
    let mut labels = BTreeMap::new();
    let mut cache = true;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let mut option = || -> Result<(), String> {
            match arg.as_str() {
                "--containerfile" => {
                    containerfile = Some(PathBuf::from(
                        args.next().ok_or("--containerfile needs a path")?,
                    ));
                }
                "--context" => {
                    context = Some(PathBuf::from(
                        args.next().ok_or("--context needs a directory")?,
                    ));
                }
                "--label" => {
                    let (key, value) = args
                        .next()
                        .and_then(|label| label.split_once('='))
                        .filter(|(key, _)| !key.is_empty())
                        .ok_or("--label needs KEY=VALUE")?;
                    labels.insert(key.to_string(), value.to_string());
                }
                "--no-cache" => cache = false,
                "--json" if !json => json = true,
                option => return Err(format!("unknown image build option {option:?}")),
            }
            Ok(())
        };
        if let Err(problem) = option() {
            error.get_or_insert(problem);
        }
    }
    let request = (|| {
        let name = name.ok_or("image build needs an image name")?.to_string();
        if let Some(error) = error {
            return Err(error);
        }
        Ok(ImageRequest {
            name,
            containerfile: containerfile.ok_or("image build needs --containerfile PATH")?,
            context: context.ok_or("image build needs --context DIR")?,
            labels,
            cache,
        })
    })();
    (json, request)
}
