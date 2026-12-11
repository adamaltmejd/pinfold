//! `pinfold config` and `pinfold doctor` handlers.

use std::fs;
use std::io;
use std::path::Path;

use super::clean::CleanPlan;
use super::{
    exit_code, human_size, print_profile, print_table, println, project_config, project_files,
    usage,
};
use crate::core::artifacts;
use crate::core::image;
use crate::core::plan::Route;
use crate::core::process::CommandGuard;
use crate::core::runtime;
use crate::formatting::terminal_text;
use crate::pi::config::Config;
use crate::pi::launch::utf8;

/// `pinfold doctor`: print one report of what project commands depend on and
/// what state it is in. Reads only: nothing is created, downloaded or fixed.
pub fn doctor(args: &[String]) -> io::Result<i32> {
    let mut json = false;
    let mut only_pins = false;
    for arg in args {
        match arg.as_str() {
            "--json" if !json => json = true,
            "--artifacts" if !only_pins => only_pins = true,
            _ => return Err(usage("doctor", &format!("unexpected argument {arg:?}"))),
        }
    }
    if only_pins {
        let pins = artifacts::pins()?;
        if json {
            println!("{}", serde_json::to_string(&pins)?);
        } else {
            for pin in pins {
                let status = if pin.cached { "cached" } else { "not cached" };
                println!("{}  {}  ({status})", pin.name, pin.version);
                println!("  {}", terminal_text(&pin.path.to_string_lossy()));
            }
        }
        return Ok(0);
    }

    let cwd = std::env::current_dir()?;
    let mut findings = Vec::new();
    let project = project_config(&cwd).and_then(|(root, config)| {
        config.check_host_paths(&root)?;
        Ok((root, config))
    });
    let root = project.as_ref().map_or(&cwd, |(root, _)| root);
    let version = runtime::version()
        .map_err(|e| findings.push(format!("Runtime version: {e}")))
        .ok();
    let ready = runtime::preflight()
        .map_err(|e| findings.push(format!("Runtime: {e}")))
        .is_ok();
    let kernel = nix::sys::utsname::uname()
        .map(|uname| {
            format!(
                "{} {}",
                uname.sysname().to_string_lossy(),
                uname.release().to_string_lossy()
            )
        })
        .map_err(|e| findings.push(format!("Kernel: {e}")))
        .ok();
    let pins = artifacts::pins()
        .map_err(|e| findings.push(format!("Artifacts: {e}")))
        .ok();
    let mut image = None;
    let mut configuration = None;
    match &project {
        Ok((root, config)) => {
            let project = crate::pi::state::project_id(root);
            let reference = crate::pi::launch::resolve_image(config, &project);
            let resolved = image::resolve_image(&reference);
            let found = match &resolved {
                Ok(found) => {
                    crate::pi::launch::outdated_images(config, &project, &reference, found.as_ref())
                }
                Err(error) => Err(io::Error::other(error.to_string())),
            };
            match found {
                Ok(found) => findings.extend(found),
                Err(error) => findings.push(format!("Image: {error}")),
            }
            if json {
                configuration = Some(config_report(root, config, &reference, &resolved)?);
            }
            image = Some(reference);
            if config.mount == crate::pi::config::ProjectMount::Disk
                && let Ok(exe) = crate::update::installed()
            {
                let finding = match crate::update::helper_on_path() {
                    None => Some(format!(
                        "Git remote: no git-remote-pinfold on PATH; {}",
                        crate::update::link_remedy(&exe)
                    )),
                    Some(helper) if fs::canonicalize(&helper).ok().as_ref() != Some(&exe) => {
                        Some(format!(
                            "Git remote: {} is not this pinfold ({})",
                            helper.to_string_lossy(),
                            exe.to_string_lossy()
                        ))
                    }
                    Some(_) => None,
                };
                findings.extend(finding);
            }
        }
        Err(error) => findings.push(error.to_string()),
    }

    let disk = CleanPlan::measure(None)
        .map_err(|e| findings.push(format!("Disk usage: {e}")))
        .ok();
    if let Some(plan) = &disk
        && plan.total() > 20 << 30
    {
        findings.push(format!(
            "Pinfold uses {}. Run `pinfold clean --dry-run` to inspect reclaimable space.",
            human_size(plan.total())
        ));
    }
    // The disk measurement's one box list.
    let boxes = match &disk {
        Some(plan) if ready => plan.boxes.running.clone(),
        _ => Vec::new(),
    };
    if json {
        // `json!` panics on a path that is not UTF-8.
        let pins = serde_json::to_value(&pins)?;
        let what = if project.is_ok() {
            "project root"
        } else {
            "working directory"
        };
        let boxes: Vec<_> = boxes
            .iter()
            .map(|(name, limit)| serde_json::json!({"box": name, "memory_limit": limit}))
            .collect();
        let disk = match &disk {
            Some(plan) => Some(serde_json::json!({
                "automatic_bytes": plan.automatic_bytes, "run_bytes": plan.run_bytes,
                "build_cache_bytes": plan.build_cache_bytes, "project_state_bytes": plan.project_state,
                "disk_bytes": plan.disk_bytes, "moved": serde_json::to_value(&plan.moved)?
            })),
            None => None,
        };
        println!(
            "{}",
            serde_json::json!({
                "root": utf8(root, what)?, "runtime": runtime::describe(), "runtime_ready": ready,
                "version": version, "kernel": kernel, "config": configuration, "image": image,
                "artifacts": pins, "findings": findings, "boxes": boxes, "disk": disk
            })
        );
        return Ok(0);
    }

    if findings.is_empty() {
        println!("No issues found.");
    } else {
        for finding in findings {
            println!("- {}", terminal_text(&finding));
        }
    }
    println!("\nProject   {}", terminal_text(&root.to_string_lossy()));
    println!(
        "Runtime   {} ({})",
        runtime::describe(),
        terminal_text(version.as_deref().unwrap_or("version unknown"))
    );
    if let Some(kernel) = kernel {
        println!("Kernel    {}", terminal_text(&kernel));
    }
    if let Ok((_, config)) = &project {
        print_profile(config)?;
    }
    if let Some(image) = image {
        println!("Image     {}", terminal_text(&image));
    }
    if let Ok((_, config)) = &project {
        let logins: Vec<String> = config
            .routes
            .iter()
            .filter_map(|(name, route)| match route {
                Route::Login(login) => Some(format!(
                    "{} ({})",
                    terminal_text(name),
                    terminal_text(&match &login.provider {
                        Some(provider) => format!("{} {provider}", login.login),
                        None => login.login.clone(),
                    })
                )),
                _ => None,
            })
            .collect();
        println!(
            "Logins    {}",
            if logins.is_empty() {
                "none; agents log in inside the box".to_string()
            } else {
                logins.join(", ")
            }
        );
    }
    if !boxes.is_empty() {
        println!("Running boxes (memory limit)");
        let rows: Vec<Vec<String>> = boxes
            .iter()
            .map(|(name, limit)| vec![format!("  {}", terminal_text(name)), human_size(*limit)])
            .collect();
        print_table(&rows);
    }
    if let Some(plan) = disk {
        println!("Disk usage");
        plan.print(false);
    }
    Ok(0)
}

/// Read-only: do not materialize profiles or record project state.
pub fn config(args: &[String]) -> io::Result<i32> {
    if args.first().is_some_and(|a| a == "edit") {
        return if args.len() == 1 {
            config_edit()
        } else {
            Err(usage("config edit", "edit takes no arguments"))
        };
    }
    let mut json = false;
    let mut path = None;
    for arg in args {
        match arg.as_str() {
            "--json" if !json => json = true,
            arg if arg != "--json" && path.is_none() => path = Some(Path::new(arg)),
            _ => {
                return Err(usage(
                    "config",
                    "expected one optional project root and --json",
                ));
            }
        }
    }
    let (root, config) = match path {
        Some(path) => project_config(path)?,
        None => project_config(&std::env::current_dir()?)?,
    };
    let reference = crate::pi::launch::resolve_image(&config, &crate::pi::state::project_id(&root));
    let resolved = image::resolve_image(&reference);
    let report = config_report(&root, &config, &reference, &resolved)?;
    if json {
        println!("{report}");
        return Ok(0);
    }
    println!("Project   {}", terminal_text(&root.to_string_lossy()));
    println!("Files     {}", project_files(config.mount, &root));
    for folder in &config.folders {
        println!(
            "          {}: {} -> {}",
            if folder.kind == crate::core::plan::MountKind::Share {
                "Shared"
            } else {
                "Read-only"
            },
            terminal_text(&folder.host.to_string_lossy()),
            terminal_text(&folder.guest.to_string_lossy()),
        );
    }
    print_profile(&config)?;
    let availability = match report["image_built"].as_bool() {
        Some(true) => "available locally",
        Some(false) => "missing",
        None => "availability unknown",
    };
    println!(
        "Image     {} ({availability})",
        terminal_text(report["image"].as_str().expect("image reference"))
    );
    if let Some(error) = report["image_error"].as_str() {
        println!("          {}", terminal_text(error));
    }
    if path.is_none() {
        println!("\nEdit these settings with `pinfold config edit`.");
    }
    Ok(0)
}

/// `pinfold config edit`: write the project's configuration file when it is
/// missing, then open it in the user's editor and return its exit code.
fn config_edit() -> io::Result<i32> {
    let project = crate::pi::context::Context::discover(&std::env::current_dir()?)?;
    if project.worktree.is_some() {
        let mount = crate::pi::config::project_mount(&project.root)
            .ok()
            .flatten()
            .unwrap_or(crate::pi::config::ProjectMount::Share);
        project.check_worktree(mount)?;
    }
    let (path, created) = crate::pi::config::create(&project.root, None)?;
    let path_text = terminal_text(&path.to_string_lossy());
    if created {
        eprintln!("Created {path_text} with the default settings (shared folder).");
    } else {
        eprintln!("Opening {path_text}");
    }
    let editor = ["VISUAL", "EDITOR"]
        .into_iter()
        .filter_map(std::env::var_os)
        .find(|value| !value.is_empty())
        .unwrap_or_else(|| "vi".into());
    // The editor value may carry arguments (`code -w`), as shells expect.
    let mut script = editor;
    script.push(" \"$1\"");
    let status = std::process::Command::new("sh")
        .arg("-c")
        .arg(script)
        .arg("sh")
        .arg(&path)
        .spawn_guarded()?
        .wait()?;
    let code = exit_code(status);
    if code != 0 {
        eprintln!(
            "pinfold: editor exited with status {code}. Open the file above directly or set VISUAL to a working editor and rerun `pinfold config edit`."
        );
    }
    Ok(code)
}

/// `resolved` is the lookup of `image`, the config's image.
fn config_report(
    root: &Path,
    config: &Config,
    image: &str,
    resolved: &io::Result<Option<image::ImageInfo>>,
) -> io::Result<serde_json::Value> {
    let project = crate::pi::state::project_id(root);
    let [home_disk, project_disk] = crate::pi::state::disk_names(&project);
    let (image_built, image_error) = match resolved {
        Ok(found) => (
            Some(found.as_ref().is_some_and(|image| image.runnable)),
            None,
        ),
        Err(error) => (None, Some(error.to_string())),
    };
    let profile_dir = config.profile.dir()?;
    let profile_path = profile_dir
        .as_deref()
        .map(|dir| utf8(dir, "profile directory"))
        .transpose()?;
    Ok(serde_json::json!({
        "root": utf8(root, "project root")?,
        "config": utf8(&config.path, "configuration file")?,
        "profile": &config.profile.name,
        "profile_path": profile_path,
        "image": image,
        "image_source": config.image_source(),
        "image_built": image_built,
        "image_error": image_error,
        "containerfile": if config.image.is_some() { None } else { Some(match &config.containerfile { Some((path, _)) => utf8(path, "project Containerfile")?, None => "profile" }) },
        "egress": { "allow": &config.allow, "routes": &config.routes },
        "cpus": config.cpus,
        "memory": &config.memory,
        "home_disk_size": config.home_disk_size.as_deref().unwrap_or(crate::core::plan::DEFAULT_DISK_SIZE),
        // A share has no project disk.
        "project_disk_size": (config.mount == crate::pi::config::ProjectMount::Disk).then(|| config.project_disk_size.as_deref().unwrap_or(crate::core::plan::DEFAULT_DISK_SIZE)),
        // The project box ignores a configured HOME.
        "env": config.env.iter().filter(|(name, _)| *name != "HOME").collect::<std::collections::BTreeMap<_, _>>(),
        "project": {
            "id": project,
            "home": crate::pi::state::HOME,
            "mount": { "kind": config.mount, "host": utf8(root, "project root")?, "guest": utf8(&crate::pi::state::guest_root(config.mount, root), "project root")? },
            "folders": config.folders.iter().map(|folder| Ok(serde_json::json!({ "host": utf8(&folder.host, "folder")?, "guest": utf8(&folder.guest, "folder")?, "kind": folder.kind }))).collect::<io::Result<Vec<_>>>()?,
            "disks": { "home": home_disk, "project": if config.mount == crate::pi::config::ProjectMount::Disk { Some(project_disk) } else { None } },
        },
    }))
}
