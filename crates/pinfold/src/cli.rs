use crate::core::process::CommandGuard;
use std::collections::{BTreeMap, BTreeSet};

use std::fs;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::config::Config;
use crate::core::artifacts;
use crate::core::r#box::{Box, Refusal, RefusalReason, Shutdown, Signals, UpError};
use crate::core::image::{self, Build, Context, ImageError, ImageRequest, Source};
use crate::core::plan::{Plan, Route};
use crate::core::profile::{self, Profile};
use crate::core::runtime::{self, BoxInfo};
use crate::core::{clean, disk, runs};
use crate::dirs;
use crate::formatting::terminal_text;
use crate::pi::launch::utf8;

/// Shadows std's `println!` here and where imported, which panics when the
/// reader of stdout has gone (#359). A report then dies of SIGPIPE, as a
/// Unix filter's writer does; a command that [`finishes_without_reader`]
/// drops the line and carries on. SIGPIPE stays ignored for everything
/// else: owners, relays, sessions and the Git remote helper handle EPIPE
/// on their own pipes and sockets.
macro_rules! println {
    ($($arg:tt)*) => {{
        use ::std::io::Write as _;
        $crate::cli::printed(writeln!(::std::io::stdout(), $($arg)*))
    }};
}
pub(crate) use println;

static FINISHES: AtomicBool = AtomicBool::new(false);

/// For commands that change state or answer the process interface: a
/// closed stdout must not cut short their work or change their status.
pub fn finishes_without_reader() {
    FINISHES.store(true, Ordering::Relaxed);
}

pub(crate) fn printed(result: io::Result<()>) {
    match result {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => {
            if FINISHES.load(Ordering::Relaxed) {
                return;
            }
            use nix::sys::signal::{SigHandler, Signal, raise, signal};
            // SAFETY: the default disposition installs no handler.
            let _ = unsafe { signal(Signal::SIGPIPE, SigHandler::SigDfl) };
            let _ = raise(Signal::SIGPIPE);
            // An inherited signal mask can block SIGPIPE.
            std::process::exit(141);
        }
        Err(error) => panic!("failed printing to stdout: {error}"),
    }
}

pub fn print_intro() {
    let mut unconfigured = false;
    match project_intro(&mut unconfigured) {
        Ok(Some(git_disk)) => {
            println!("\nRun a command    pinfold -- CMD\nKeep it running  pinfold start");
            if let Some(root) = git_disk {
                if !crate::pi::remote::has_box_remote(&root) {
                    println!(
                        "Add Git remote   git remote add box {}",
                        crate::pi::remote::pinfold_url(&root)
                    );
                }
                println!("Send a branch    git push box BRANCH\nBring work back  git fetch box");
            }
            println!("Change settings  pinfold config edit\nAll commands     pinfold --help");
        }
        Ok(None) => println!(
            "\nSet up and run     pinfold -- CMD     (e.g. pinfold -- claude)\nChange settings    pinfold config edit   (creates the settings file)\nAll commands       pinfold --help"
        ),
        Err(error) => {
            println!(
                "Project details unavailable. {}",
                terminal_text(&error.to_string())
            );
            println!("\nRun a command    pinfold -- CMD");
            if unconfigured {
                println!("Change settings  pinfold config edit   (creates the settings file)");
            }
            println!("All commands     pinfold --help");
        }
    }
}

/// `None` without a configuration; otherwise the root of a Git disk
/// project, whose branches cross through the remote `box`.
/// `unconfigured` is set once known, so a later failure's footer has it.
fn project_intro(unconfigured: &mut bool) -> io::Result<Option<Option<PathBuf>>> {
    use crate::pi::session::{ProjectStatus, project_status};

    let context = crate::pi::context::Context::discover(&std::env::current_dir()?)?;
    let root = &context.root;
    println!("Project   {}", terminal_text(&root.to_string_lossy()));
    let loaded = Config::load(root);
    let configured = !loaded.as_ref().is_err_and(|error| {
        error
            .get_ref()
            .is_some_and(|e| e.is::<crate::config::NoConfig>())
    });
    *unconfigured = !configured;
    let status = project_status(root);
    match &status {
        Ok(ProjectStatus::Stopped) if !configured => println!("Box       not set up"),
        Ok(ProjectStatus::Stopped) => println!("Box       stopped"),
        Ok(ProjectStatus::Starting) => println!("Box       starting"),
        Ok(ProjectStatus::Stopping) => println!("Box       stopping"),
        Ok(ProjectStatus::Running { profile, mount }) => {
            match profile {
                Some(profile) => {
                    println!("Box       running with profile {}", terminal_text(profile))
                }
                None => println!("Box       running"),
            }
            println!("Box files {}", project_files(*mount, root));
        }
        Ok(ProjectStatus::Unavailable) | Err(_) => println!("Box       status unavailable"),
    }
    if matches!(status, Ok(ProjectStatus::Running { .. })) {
        println!("\nThe next launch uses these settings.");
    }
    let config = if configured {
        loaded?
    } else {
        println!(
            "\nThe first run asks you to confirm{}:",
            if cfg!(target_os = "macos") {
                ", and lets you pick a disk instead"
            } else {
                ""
            }
        );
        Config::first_run_preview(root)?
    };
    context.check_metadata(config.mount)?;
    config.check_host_paths(root)?;
    let profile = terminal_text(&config.profile.name) + &profile_override(&config);
    println!("Profile   {profile}");
    println!("Files     {}", project_files(config.mount, root));
    let reference = crate::pi::launch::resolve_image(&config, &crate::pi::state::project_id(root));
    // Only a definite absence earns a line; an unknown answer stays quiet.
    if matches!(image::resolve_image(&reference), Ok(None)) {
        match (&config.image, configured) {
            (Some(image), _) => println!(
                "Image     {} is not available locally. Make it available before running.",
                terminal_text(image)
            ),
            (None, false) => println!("Image     not built yet. The first run offers to build it."),
            (None, true) => println!("Image     not built yet. Build it with `pinfold build`."),
        }
    }
    if configured {
        println!(
            "Settings  {}",
            terminal_text(&config.path.to_string_lossy())
        );
    }
    let git_disk = config.mount == crate::config::ProjectMount::Disk && context.repository;
    Ok(configured.then(|| git_disk.then(|| root.clone())))
}

/// The project mount as the intro, a running box and `pinfold config` state it.
fn project_files(mount: crate::config::ProjectMount, root: &Path) -> String {
    let guest = crate::pi::state::guest_root(mount, root);
    let root = terminal_text(&root.to_string_lossy());
    match mount {
        crate::config::ProjectMount::Share => format!("Shared: the box edits {root}"),
        crate::config::ProjectMount::Disk => format!(
            "Isolated disk: the box has its own files at {}, separate from {root}.",
            terminal_text(&guest.to_string_lossy())
        ),
    }
}

pub fn print_help() {
    println!(
        "Usage: pinfold -- CMD [args…]
       pinfold COMMAND [options]

Project
  -- CMD          Run a command in the project box
  config          Show or edit this project's settings
  build           Build the selected image, then its home.sh step
  start           Keep the box running between commands
  stop            Shut down the project box, or another project's by NAME

Isolated disk: the box has its own files, separate from your folder; work crosses through Git
  git push|fetch  Move branches and tags with remote box; first: git remote add box pinfold::ROOT

Maintenance
  doctor          Check the runtime, project setup and disk use
  clean           Reclaim disk space; --idle AGE also removes this project's state and disks if idle
  update          Check for or install a release

Advanced
  profile         List profiles, or copy one to customize
  disk            List, export or remove managed disks"
    );
    #[cfg(target_os = "linux")]
    println!("  apparmor-profile  Print the AppArmor policy for installation");
    println!(
        "  box             Process interface for integrators
  image           Build or remove a caller image

Run pinfold COMMAND --help for options. Use --version to show the version."
    );
}

const SYNTAX: &str = "\
pinfold init
pinfold -- CMD [args…]
pinfold start
pinfold stop [NAME]
pinfold build [--profile NAME] [--no-cache] [--home]
pinfold image build NAME --containerfile PATH --context DIR [--label KEY=VALUE]… [--no-cache] [--json]
pinfold image rm NAME [--json]
pinfold profile
pinfold profile list
pinfold profile new NAME [--from PROFILE]
pinfold clean [--dry-run] [--idle AGE [--all-projects]]   AGE is a whole number and s, m, h or d, like 30d
pinfold doctor [--artifacts] [--json]
pinfold apparmor-profile
pinfold update [--check]
pinfold config [ROOT] [--json]
pinfold config edit
pinfold disk list [--json]
pinfold disk rm NAME|--all [--json]
pinfold disk export NAME DEST [--image IMAGE] [--json]
pinfold box up < spec.json
pinfold box exec BOX [--tty] -- argv…
pinfold box stat BOX
pinfold box down BOX
pinfold box list --label KEY[=VALUE]…
pinfold box prune
pinfold box inspect RUN
pinfold box events RUN [--limit N] [--after CURSOR] [--follow]";

pub fn report(verb: &str, result: io::Result<i32>) -> i32 {
    result.unwrap_or_else(|error| {
        if verb == "__project-owner" {
            // The client forwards the owner's stderr by line, so an error's
            // external text must not add one.
            let text = crate::formatting::terminal_text(&error.to_string());
            let _ = writeln!(io::stderr(), "pinfold {verb}: {text}");
        } else if verb == "--" {
            let _ = writeln!(io::stderr(), "pinfold: {error}");
        } else {
            let _ = writeln!(io::stderr(), "pinfold {verb}: {error}");
        }
        if project_verb(verb) { 125 } else { 1 }
    })
}

/// A verb whose own failures exit 125, so a command's exit codes pass through.
pub fn project_verb(verb: &str) -> bool {
    matches!(verb, "--" | "start" | "stop" | "__project-owner")
}

/// A malformed invocation: `message`, then the verb's syntax from [`syntax`].
pub(crate) fn usage(verb: &str, message: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("{message}\nusage: {}", syntax(verb)),
    )
}

fn syntax(verb: &str) -> String {
    let prefix = format!("pinfold {verb}");
    SYNTAX
        .lines()
        .filter(|line| {
            line.strip_prefix(&prefix)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Print help for host verbs without interpreting project-command argv.
pub fn help(verb: &str, args: &[String]) -> bool {
    let asks = verb != "--"
        && args
            .iter()
            .take_while(|arg| arg.as_str() != "--")
            .any(|arg| arg == "--help" || arg == "-h");
    if asks {
        let specific = args
            .first()
            .map(|sub| syntax(&format!("{verb} {sub}")))
            .filter(|line| !line.is_empty());
        println!("{}", specific.unwrap_or_else(|| syntax(verb)));
    }
    asks
}

pub fn run(args: &[String]) -> io::Result<i32> {
    match args.first().map(String::as_str) {
        Some("up") => up(&args[1..]),
        Some("exec") => exec(&args[1..]),
        Some("stat") => stat(&args[1..]),
        Some("down") => {
            crate::core::r#box::down(&single_name(&args[1..], "down")?)?;
            Ok(0)
        }
        Some("list") => list(&args[1..]),
        Some("prune") => prune(&args[1..]),
        Some("inspect") => inspect(&args[1..]),
        Some("events") => events(&args[1..]),
        Some(verb) => Err(usage("box", &format!("unknown box verb {verb:?}"))),
        None => Err(usage("box", "a box verb is required")),
    }
}

fn up(args: &[String]) -> io::Result<i32> {
    if !args.is_empty() {
        return Err(usage("box up", "up takes no arguments"));
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let result = runtime.block_on(async {
        // This process owns the box, so it takes SIGTERM and SIGINT. The
        // handlers come before the spec read, so a signal
        // from the first instant ends the stream with one `down` line, its
        // box null until the spec parsed.
        let mut signals = Signals::new()?;
        let plan = tokio::select! {
            biased;
            _ = signals.recv() => return Ok(down(None, None, Shutdown::Signal)),
            plan = tokio::task::spawn_blocking(|| {
                Plan::from_reader(io::stdin())
            }) => match plan.map_err(io::Error::other)? {
                Ok(plan) => plan,
                Err(refusal) => return Ok(refused_box(&refusal)),
            }
        };
        match hold_up(&plan, signals).await {
            Ok(code) => Ok(code),
            Err(error) => {
                println!(
                    "{}",
                    serde_json::json!({
                        "event": "failed",
                        "box": &plan.name,
                        "detail": error.to_string(),
                    })
                );
                Ok(1)
            }
        }
    });
    // `Box::hold` watches stdin through tokio's blocking pool. A caller that
    // keeps stdin open leaves that read parked, and dropping the runtime
    // waits for it forever. Teardown is done, so leak the read and let the
    // process exit. The spec read above parks the same way when a signal
    // ends `up` first.
    runtime.shutdown_background();
    result
}

async fn hold_up(plan: &Plan, mut signals: Signals) -> io::Result<i32> {
    let mut box_ = match Box::up(plan, &mut signals).await {
        Ok(box_) => box_,
        Err(UpError::Refused(refusal)) => return Ok(refused_box(&refusal)),
        Err(UpError::Signal | UpError::Control) => {
            return Ok(down(Some(&plan.name), None, Shutdown::Signal));
        }
        Err(UpError::Other(error)) => return Err(error),
    };
    let ready = (|| {
        let egress_log = box_
            .egress_log
            .as_deref()
            .map(|path| utf8(path, "egress log"))
            .transpose()?;
        let line = serde_json::to_string(&serde_json::json!({
            "event": "ready",
            "box": &plan.name,
            "run_id": &box_.run_id,
            "owner": std::process::id(),
            "labels": &box_.labels,
            "image": { "id": &box_.image_id, "ref": &box_.image_ref },
            "egress_log": egress_log,
        }))
        .map_err(io::Error::other)?;
        let mut stdout = io::stdout();
        writeln!(stdout, "{line}")?;
        stdout.flush()
    })();
    if let Err(error) = ready {
        // No ready reached the caller: a failed start retains no run.
        // Removed even when teardown fails, as `Box::up`'s abort does.
        let down = box_.down(None).await;
        if let Err(cleanup) = crate::core::runs::remove(&box_.run_id) {
            eprintln!("pinfold: startup cleanup: {cleanup}");
        }
        down?;
        return Err(error);
    }
    let shutdown = box_.hold(&mut signals).await?;
    Ok(down(Some(&plan.name), Some(&box_.run_id), shutdown))
}

/// `name` is null when a signal ends `up` before its spec parses, and
/// `run_id` when `up` ends before ready.
fn down(name: Option<&str>, run_id: Option<&str>, shutdown: Shutdown) -> i32 {
    let mut line = serde_json::json!({
        "event": "down",
        "box": name,
        "run_id": run_id,
        "reason": shutdown.as_str(),
    });
    if let Some(detail) = shutdown.detail() {
        line["detail"] = detail.into();
    }
    let code = match shutdown {
        Shutdown::BoxExited(_) | Shutdown::AuditLog => 1,
        Shutdown::StdinEof | Shutdown::Signal => 0,
    };
    println!("{line}");
    code
}

fn refused(kind: &str, name: Option<&str>, reason: RefusalReason, detail: &str) -> i32 {
    println!(
        "{}",
        serde_json::json!({
            "event": "refused",
            kind: name,
            "reason": reason,
            "detail": detail,
        })
    );
    1
}

fn refused_box(refusal: &Refusal) -> i32 {
    refused(
        "box",
        refusal.box_name.as_deref(),
        refusal.reason,
        &refusal.detail,
    )
}

fn exec(args: &[String]) -> io::Result<i32> {
    let (name, tty, argv) = parse_exec(args)?;
    let Some(box_) = found("exec", &name)? else {
        return Ok(3);
    };
    let lock = match box_.labels.get(crate::core::ownership::GENERATION_LABEL) {
        Some(generation) => crate::core::ownership::exec_lock(&name, generation)?,
        None => None,
    };
    let Some(_dispatch) = lock else {
        eprintln!("pinfold box exec: box {name:?} has not completed startup");
        return Ok(3);
    };
    // A TTY only makes sense when both ends are terminals; `--tty` forces it
    // for callers that drive pinfold through their own pty.
    let tty = tty || (io::stdin().is_terminal() && io::stdout().is_terminal());
    let status = runtime::exec(
        &name,
        &crate::core::runtime::ExecContext {
            tty,
            ..Default::default()
        },
        &argv,
    )?;
    Ok(exit_code(status))
}

fn stat(args: &[String]) -> io::Result<i32> {
    let name = single_name(args, "stat")?;
    if found("stat", &name)?.is_none() {
        return Ok(3);
    }
    let report = serde_json::to_string(&runtime::stat(&name)?).map_err(io::Error::other)?;
    println!("{report}");
    Ok(0)
}

/// The runtime's pinfold box `name`. An absent box is pinfold's own failure,
/// which `exec` and `stat` tell apart from the command's by exit 3.
fn found(verb: &str, name: &str) -> io::Result<Option<BoxInfo>> {
    let found = runtime::inspect(name)?;
    if found.is_none() {
        eprintln!("pinfold box {verb}: no box named {name:?}");
    }
    Ok(found)
}

fn list(args: &[String]) -> io::Result<i32> {
    let filters = parse_labels(args)?;
    for box_ in runtime::list()? {
        let matches = filters.iter().all(|(key, value)| match value {
            Some(value) => box_.labels.get(key) == Some(value),
            None => box_.labels.contains_key(key),
        });
        if !matches {
            continue;
        }
        let (owner, owner_alive) = clean::owner(&box_)?;
        println!(
            "{}",
            serde_json::json!({
                "name": box_.id,
                "labels": box_.labels,
                "image": { "id": box_.image_id, "ref": box_.image_ref },
                "owner": owner,
                "owner_alive": owner_alive,
                "created": box_.created,
                "state": if !owner_alive {
                    "unclean"
                } else if box_.running {
                    "running"
                } else {
                    "stopped"
                },
            })
        );
    }
    Ok(0)
}

fn prune(args: &[String]) -> io::Result<i32> {
    if !args.is_empty() {
        return Err(usage("box prune", "prune takes no arguments"));
    }
    let removed = clean::boxes().map(|boxes| clean::prune_boxes(&boxes));
    clean::prune_leftover_states()?;
    for dead in &removed? {
        println!(
            "{}",
            serde_json::json!({
                "event": "pruned",
                "box": dead.id,
                "owner": dead.owner,
            })
        );
    }
    Ok(0)
}

fn inspect(args: &[String]) -> io::Result<i32> {
    let [run_id] = args else {
        return Err(usage("box inspect", "inspect needs exactly one run id"));
    };
    let run_id = parse_run_id("box inspect", run_id)?;
    answer("inspect", run_id, runs::inspect(run_id)?)
}

/// `box events RUN [--limit N] [--after CURSOR] [--follow]`: one page of
/// the run's egress log, or a live JSON-lines stream with `--follow`. Every
/// argument is checked before any path is built.
fn events(args: &[String]) -> io::Result<i32> {
    let Some((run_id, options)) = args.split_first() else {
        return Err(usage("box events", "events needs a run id"));
    };
    let run_id = parse_run_id("box events", run_id)?;
    let mut limit = None;
    let mut after = None;
    let mut follow = false;
    let mut options = options.iter();
    while let Some(option) = options.next() {
        match option.as_str() {
            "--follow" => {
                follow = true;
            }
            "--limit" => {
                let Some(value) = options.next() else {
                    return Err(usage("box events", "--limit needs a value"));
                };
                limit = Some(
                    value
                        .parse()
                        .ok()
                        .filter(|limit| (1..=runs::MAX_EVENTS).contains(limit))
                        .ok_or_else(|| {
                            usage("box events", &format!("--limit {value:?} is not 1 to 100"))
                        })?,
                );
            }
            "--after" => {
                let Some(value) = options.next() else {
                    return Err(usage("box events", "--after needs a value"));
                };
                after = Some(runs::Cursor::parse(run_id, value).ok_or_else(|| {
                    usage(
                        "box events",
                        &format!("--after {value:?} is not a cursor of this run"),
                    )
                })?);
            }
            _ => {
                return Err(usage(
                    "box events",
                    &format!("unknown events option {option:?}"),
                ));
            }
        }
    }
    if follow {
        if limit.is_some() {
            return Err(usage(
                "box events",
                "--follow cannot be combined with --limit",
            ));
        }
        return match runs::follow_events(run_id, after)? {
            Some(()) => Ok(0),
            None => no_run("events", run_id),
        };
    }
    answer(
        "events",
        run_id,
        runs::events(run_id, limit.unwrap_or(runs::MAX_EVENTS), after)?,
    )
}

fn parse_run_id<'a>(verb: &str, run_id: &'a str) -> io::Result<&'a str> {
    if runs::valid_id(run_id) {
        Ok(run_id)
    } else {
        Err(usage(
            verb,
            &format!("run id {run_id:?} is not 64 lowercase hex characters"),
        ))
    }
}

fn no_run(verb: &str, run_id: &str) -> io::Result<i32> {
    eprintln!("pinfold box {verb}: no run {run_id:?}");
    Ok(3)
}

fn answer(verb: &str, run_id: &str, answer: Option<serde_json::Value>) -> io::Result<i32> {
    match answer {
        Some(answer) => {
            println!("{answer}");
            Ok(0)
        }
        None => no_run(verb, run_id),
    }
}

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
            let mut origins = BTreeMap::new();
            if !json {
                for project in crate::pi::state::state_dirs()? {
                    for name in crate::pi::state::disk_names(&project.id) {
                        origins.insert(name, project.root.clone());
                    }
                }
            }
            let mut disks = runtime::list_disks()?;
            let mut rows = vec![
                [
                    "NAME",
                    "ALLOCATED",
                    "CAPACITY",
                    "STATE",
                    "ATTACHED",
                    "ORIGIN",
                ]
                .map(String::from)
                .to_vec(),
            ];
            if !json {
                disks.sort_by(|left, right| left.name.cmp(&right.name));
            }
            for found in disks {
                let clean = !disk::unclean(&found.name)?;
                if !json {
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
                    rows.push(vec![
                        terminal_text(&found.name),
                        human_size(found.allocated),
                        human_size(found.size),
                        if clean { "clean" } else { "unclean" }.to_string(),
                        if holders.is_empty() {
                            "—".to_string()
                        } else {
                            holders
                        },
                        origin,
                    ]);
                    continue;
                }
                let boxes: Vec<_> = attached
                    .get(&found.name)
                    .into_iter()
                    .flatten()
                    .map(
                        |(name, readonly)| serde_json::json!({ "box": name, "readonly": readonly }),
                    )
                    .collect();
                println!(
                    "{}",
                    serde_json::json!({
                        "name": found.name,
                        "size": found.size,
                        "allocated": found.allocated,
                        "attached": boxes,
                        "clean": clean,
                    })
                );
            }
            if !json {
                print_table(&rows);
            }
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
        [verb, ..] if matches!(verb.as_str(), "list" | "export" | "rm") => {
            Err(usage(&format!("disk {verb}"), "invalid arguments"))
        }
        _ => Err(usage(
            "disk",
            "expected list, rm NAME|--all, or export NAME DEST [--image IMAGE], with optional --json",
        )),
    }
}

fn remove_disk(name: &str, json: bool) -> io::Result<i32> {
    if let Err(error) = profile::check_name("disk", name) {
        let detail = error.to_string();
        return Ok(if json {
            refused("disk", Some(name), RefusalReason::Spec, &detail)
        } else {
            eprintln!("pinfold disk rm: spec: {}", terminal_text(&detail));
            1
        });
    }
    match disk::remove(name)? {
        disk::Removal::InUse(holder) => Ok(if json {
            refused(
                "disk",
                Some(name),
                RefusalReason::DiskInUse,
                &format!("box {holder:?} attaches disk {name:?}"),
            )
        } else {
            eprintln!(
                "pinfold disk rm: disk-in-use: {} is attached by {}",
                terminal_text(name),
                terminal_text(&holder)
            );
            1
        }),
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

fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 7] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB", "EiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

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
struct CleanPlan {
    /// The pass's box list from `measure`: dead boxes to remove, and live
    /// projects to protect.
    boxes: clean::Boxes,
    /// Unpinned artifact versions. Dead boxes' state dirs and leftover
    /// socket dirs count in `automatic_bytes` only.
    automatic: Vec<PathBuf>,
    /// Retired runs' directories.
    runs: Vec<PathBuf>,
    run_bytes: u64,
    /// The projects `--idle` selected.
    idle_projects: Vec<IdleProject>,
    /// The selected projects' disks no live box attaches: those removal
    /// removes, after it prunes the dead boxes.
    idle_disks: usize,
    /// Every disk's allocated bytes, a category of its own.
    disk_bytes: u64,
    disk_count: usize,
    /// Recorded checkouts that are gone or moved; their state and disks
    /// stay until `--idle --all-projects` or `disk rm`.
    moved: Vec<PathBuf>,
    automatic_bytes: u64,
    project_state: u64,
    build_cache_bytes: u64,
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
struct Idle {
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
    fn measure(idle: Option<&Idle>) -> io::Result<CleanPlan> {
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
    fn total(&self) -> u64 {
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

    fn print(&self, dry_run: bool) {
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
        match crate::config::project_mount(&context.root)? {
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
            if config.mount == crate::config::ProjectMount::Disk {
                findings.extend(helper_finding());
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
        println!("Logins    {}", logins_description(config));
    }
    if !boxes.is_empty() {
        println!("Running boxes (memory limit)");
        let rows: Vec<Vec<String>> = boxes
            .iter()
            .map(|(name, limit)| {
                vec![
                    format!("  {}", terminal_text(name)),
                    limit.map_or_else(|| "unknown".to_string(), human_size),
                ]
            })
            .collect();
        print_table(&rows);
    }
    if let Some(plan) = disk {
        println!("Disk usage");
        plan.print(false);
    }
    Ok(0)
}

/// A disk project's Git remote needs `git-remote-pinfold` on PATH, and
/// Git runs whichever pinfold that one resolves to.
fn helper_finding() -> Option<String> {
    let exe = crate::update::installed().ok()?;
    let Some(helper) = crate::update::helper_on_path() else {
        return Some(format!(
            "Git remote: no git-remote-pinfold on PATH; {}",
            crate::update::link_remedy(&exe)
        ));
    };
    (fs::canonicalize(&helper).ok()? != exe).then(|| {
        format!(
            "Git remote: {} is not this pinfold ({})",
            helper.to_string_lossy(),
            exe.to_string_lossy()
        )
    })
}

fn profile_override(config: &Config) -> String {
    match config.project_profile.as_deref() {
        Some(saved)
            if std::env::var_os("PINFOLD_PROFILE").is_some() && saved != config.profile.name =>
        {
            format!(" (PINFOLD_PROFILE overrides {})", terminal_text(saved))
        }
        _ => String::new(),
    }
}

/// The selected profile, where it lives, and the settings file over it;
/// labels padded to `WIDTH`.
fn print_profile(config: &Config) -> io::Result<()> {
    const WIDTH: usize = 10;
    let profile = &config.profile;
    println!(
        "{:WIDTH$}{}{}",
        "Profile",
        terminal_text(&profile.name),
        profile_override(config)
    );
    let place = match profile.dir()? {
        Some(dir) => format!("{} (editable)", terminal_text(&dir.to_string_lossy())),
        None => format!(
            "built in; copy it with `pinfold profile new NAME --from {}` to change it",
            terminal_text(&profile.name)
        ),
    };
    println!("{:WIDTH$}{place}", "");
    println!(
        "{:WIDTH$}{} (this project only; overrides the profile)",
        "Settings",
        terminal_text(&config.path.to_string_lossy())
    );
    Ok(())
}

/// `rows` with each column but the last padded to its widest cell.
fn print_table(rows: &[Vec<String>]) {
    let mut widths = Vec::new();
    for row in rows {
        widths.resize(widths.len().max(row.len()), 0);
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.chars().count());
        }
    }
    for row in rows {
        let mut line = String::new();
        for (index, cell) in row.iter().enumerate() {
            line.push_str(cell);
            if index + 1 < row.len() {
                let pad = widths[index] - cell.chars().count() + 2;
                line.extend(std::iter::repeat_n(' ', pad));
            }
        }
        println!("{line}");
    }
}

/// The login routes, whose credentials stay on the host, from configuration
/// alone: no value, and not whether a variable is set.
fn logins_description(config: &Config) -> String {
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
    if logins.is_empty() {
        "none; agents log in inside the box".to_string()
    } else {
        logins.join(", ")
    }
}

/// An unconfined profile that grants only `userns`, named for and attached
/// to this executable's path, so the VMM jail works where AppArmor restricts
/// unprivileged user namespaces.
#[cfg(target_os = "linux")]
pub fn apparmor_profile(args: &[String]) -> io::Result<i32> {
    if !args.is_empty() {
        return Err(usage(
            "apparmor-profile",
            "apparmor-profile takes no arguments",
        ));
    }
    let exe = std::env::current_exe()?;
    // Pattern characters would attach the profile to other paths too.
    let path = exe
        .to_str()
        .filter(|path| {
            !path
                .chars()
                .any(|c| c.is_control() || "\"\\*?[]{}^".contains(c))
        })
        .ok_or_else(|| {
            io::Error::other(format!(
                "{} cannot be named in an AppArmor profile",
                terminal_text(&exe.to_string_lossy())
            ))
        })?;
    println!("abi <abi/4.0>,\n\n\"{path}\" flags=(unconfined) {{\n  userns,\n}}");
    Ok(0)
}

fn project_config(cwd: &Path) -> io::Result<(PathBuf, Config)> {
    let context = crate::pi::context::Context::discover(cwd)?;
    let config = Config::load(&context.root)?;
    context.check_metadata(config.mount)?;
    Ok((context.root, config))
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
            "          {}: {} -> {}{}",
            if folder.kind == crate::core::plan::MountKind::Share {
                "Shared"
            } else {
                "Read-only"
            },
            terminal_text(&folder.host.to_string_lossy()),
            terminal_text(&folder.guest.to_string_lossy()),
            if cfg!(target_os = "linux") {
                " (copied at each start)"
            } else {
                ""
            }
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
        let mount = crate::config::project_mount(&project.root)
            .ok()
            .flatten()
            .unwrap_or(crate::config::ProjectMount::Share);
        project.check_worktree(mount)?;
    }
    let (path, created) = crate::config::create(&project.root, None)?;
    let path_text = terminal_text(&path.to_string_lossy());
    if created {
        let mount = match crate::config::ProjectMount::default_kind() {
            crate::config::ProjectMount::Share => "shared folder",
            crate::config::ProjectMount::Disk => "isolated disk",
        };
        eprintln!("Created {path_text} with the default settings ({mount}).");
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
        Ok(found) => (Some(found.is_some()), None),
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
        "project_disk_size": (config.mount == crate::config::ProjectMount::Disk).then(|| config.project_disk_size.as_deref().unwrap_or(crate::core::plan::DEFAULT_DISK_SIZE)),
        // The project box ignores a configured HOME.
        "env": config.env.iter().filter(|(name, _)| *name != "HOME").collect::<std::collections::BTreeMap<_, _>>(),
        "project": {
            "id": project,
            "home": crate::pi::state::HOME,
            "mount": { "kind": config.mount, "host": utf8(root, "project root")?, "guest": utf8(&crate::pi::state::guest_root(config.mount, root), "project root")? },
            "folders": config.folders.iter().map(|folder| Ok(serde_json::json!({ "host": utf8(&folder.host, "folder")?, "guest": utf8(&folder.guest, "folder")?, "kind": folder.kind }))).collect::<io::Result<Vec<_>>>()?,
            "disks": { "home": home_disk, "project": if config.mount == crate::config::ProjectMount::Disk { Some(project_disk) } else { None } },
        },
    }))
}

fn parse_exec(args: &[String]) -> io::Result<(String, bool, Vec<String>)> {
    let mut args = args.iter();
    let name = args
        .next()
        .ok_or_else(|| usage("box exec", "exec needs a box name"))?
        .clone();
    let mut tty = false;
    loop {
        match args.next().map(String::as_str) {
            Some("--") => break,
            Some("--tty") => tty = true,
            Some(option) => {
                return Err(usage(
                    "box exec",
                    &format!("unknown exec option {option:?}"),
                ));
            }
            None => return Err(usage("box exec", "exec needs `-- argv`")),
        }
    }
    let argv: Vec<String> = args.cloned().collect();
    if argv.is_empty() {
        return Err(usage("box exec", "exec needs a command after `--`"));
    }
    Ok((name, tty, argv))
}

fn single_name(args: &[String], verb: &str) -> io::Result<String> {
    match args {
        [name] => Ok(name.clone()),
        _ => Err(usage(
            &format!("box {verb}"),
            &format!("{verb} needs exactly one box name"),
        )),
    }
}

fn parse_labels(args: &[String]) -> io::Result<Vec<(String, Option<String>)>> {
    let mut filters = Vec::new();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        if arg != "--label" {
            return Err(usage(
                "box list",
                "list takes only --label k=v or --label k",
            ));
        }
        let label = args
            .next()
            .ok_or_else(|| usage("box list", "--label needs k=v or k"))?;
        match label.split_once('=') {
            Some((key, value)) => filters.push((key.to_string(), Some(value.to_string()))),
            None => filters.push((label.to_string(), None)),
        }
    }
    if filters.is_empty() {
        return Err(usage("box list", "list needs at least one --label"));
    }
    Ok(filters)
}

pub(crate) fn exit_code(status: ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(0))
}

pub fn build(args: &[String]) -> io::Result<i32> {
    let mut cache = true;
    let mut profile_name = None;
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
            option => {
                return Err(usage("build", &format!("unknown build option {option:?}")));
            }
        }
    }
    if forced && profile_name.is_some() {
        return Err(usage("build", "--home builds a project, not --profile"));
    }
    let (loaded, configured) = match profile_name {
        Some(name) => (Some(Profile::load(name)?), None),
        None => {
            let (root, config) = project_config(&std::env::current_dir()?)?;
            config.check_host_paths(&root)?;
            if config.image.is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "image-no-recipe: an explicit image is selected; there is nothing to build",
                ));
            }
            (None, Some((root, config)))
        }
    };
    let (profile, project) = match &configured {
        None => (loaded.as_ref().expect("--profile loaded its profile"), None),
        Some((root, config)) => (
            &config.profile,
            config
                .containerfile
                .as_ref()
                .map(|(_, bytes)| (crate::pi::state::project_id(root), bytes.clone())),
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
    let selected = match project_selected {
        true => "this project",
        false => &profile.name,
    };
    if count > 1 {
        let order = names.join(", ");
        eprintln!("pinfold: {selected} needs {count} images, built in order: {order}");
    }
    let mut below: Option<image::Built> = None;
    for (index, (recipe, source, bytes, share)) in recipes.iter().enumerate() {
        let name = names[index];
        match count {
            1 if name == selected || *recipe == Recipe::Project => {
                eprintln!("pinfold: building {name}")
            }
            1 => eprintln!("pinfold: building {name} for {selected}"),
            _ => eprintln!("pinfold: building {name} ({}/{count})", index + 1),
        }
        let base = below.as_ref().and_then(|built| built.id.clone());
        if below.is_some() && base.is_none() {
            return Err(io::Error::other(
                "image-base-changed: rebuilt image identity unavailable",
            ));
        }
        let source = match recipe {
            Recipe::Profile => Source::Profile(source),
            Recipe::Project => Source::Project(source),
            Recipe::Agents => {
                Source::Agents(below.as_ref().expect("the agent stage builds on an image"))
            }
        };
        let built = image::build(Build {
            source,
            context: Context::Alone {
                containerfile: bytes,
                share,
            },
            cache,
            labels: base
                .map(|digest| (clean::BASE_LABEL.to_string(), digest))
                .into_iter()
                .collect(),
        })?
        .map_err(|output| {
            eprint!("{output}");
            io::Error::other("the image build failed")
        })?;
        below = Some(built);
    }
    let built = below.expect("a build has a recipe");
    println!("{}", built.latest);
    match configured {
        Some((root, config)) => crate::pi::home::run(&root, &config, &built.reference, forced),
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
    let removed = clean::remove_images(None, name)?;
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

pub fn profile(args: &[String]) -> io::Result<i32> {
    match args.first().map(String::as_str) {
        Some("new") => profile_new(&args[1..]).map(|()| 0),
        None => profile_list(),
        Some("list") if args.len() == 1 => profile_list(),
        Some("list") => Err(usage("profile", "list takes no arguments")),
        Some(verb) => Err(usage("profile", &format!("unknown profile verb {verb:?}"))),
    }
}

/// Every profile, built in or the user's, with where it lives. Inside a configured project, `*` marks the selected one.
fn profile_list() -> io::Result<i32> {
    let mut names: BTreeSet<String> = profile::BUILT_IN.map(String::from).into();
    for entry in dirs::entries(&profile::user_dir()?)? {
        if let Some(name) = entry.file_name().to_str()
            && entry.path().is_dir()
            && profile::check_name("profile", name).is_ok()
        {
            names.insert(name.to_string());
        }
    }
    let selected = std::env::current_dir()
        .and_then(|cwd| project_config(&cwd))
        .ok()
        .map(|(_, config)| config.profile.name);
    let mut rows = vec![["", "PROFILE", "WHERE"].map(String::from).to_vec()];
    for name in names {
        let mark = if selected.as_ref() == Some(&name) {
            "*"
        } else {
            ""
        };
        // A user directory wins whole, as `Profile::link` decides.
        let dir = profile::user_dir()?.join(&name);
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
    let (name, from) = parse_profile_new(args)?;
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

fn parse_profile_new(args: &[String]) -> io::Result<(String, String)> {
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
    Ok((name, from.unwrap_or_else(|| "default".to_string())))
}
