mod boxes;
mod build;
mod clean;
mod config;
mod disk;
mod image;
mod profile;

pub use boxes::{project_cp, project_events, project_stat, run};
pub use build::build;
pub use clean::clean;
pub use config::{config, doctor};
pub use disk::disk;
pub use image::image;
pub use profile::profile;

use std::collections::BTreeSet;
use std::io::{self, Write};
use std::process::ExitStatus;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::core::r#box::RefusalReason;
use crate::core::image as core_image;
use crate::formatting::terminal_text;
use crate::pi::config::Config;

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

pub fn print_intro(project_flag: Option<&str>) {
    let selected = match crate::pi::state::optional_project(None, project_flag) {
        Ok(selected) => selected,
        Err(error) => {
            println!("{}", terminal_text(&error.to_string()));
            println!("\nList projects    pinfold list\nAll commands     pinfold --help");
            return;
        }
    };
    if let Some(project) = selected {
        let mut unconfigured = false;
        match project_intro(&project, &mut unconfigured) {
            Ok(true) => {
                println!(
                    "\nRun a command    pinfold -p {project} -- CMD\nCopy files       pinfold cp {project}:PATH .\nKeep it running  pinfold start {project}\nChange settings  pinfold config edit {project}\nAll commands     pinfold --help"
                );
            }
            Ok(false) => println!(
                "\nSet up and run     pinfold -p {project} -- CMD   (e.g. pinfold -p {project} -- claude)\nChange settings    pinfold config edit {project}  (creates the settings file)\nAll commands       pinfold --help"
            ),
            Err(error) => {
                println!(
                    "Project details unavailable. {}",
                    terminal_text(&error.to_string())
                );
                println!("\nRun a command    pinfold -p {project} -- CMD");
                if unconfigured {
                    println!(
                        "Change settings  pinfold config edit {project}  (creates the settings file)"
                    );
                }
                println!("All commands     pinfold --help");
            }
        }
        return;
    }
    let _ = print_projects_summary();
    println!(
        "\nRun a command    pinfold -p NAME -- CMD\nList projects    pinfold list\nKeep it running  pinfold start NAME\nChange settings  pinfold config edit NAME\nAll commands     pinfold --help"
    );
}

fn print_projects_summary() -> io::Result<()> {
    let projects = collect_projects()?;
    if projects.is_empty() {
        println!("No projects configured or running.");
        return Ok(());
    }
    let mut rows = vec![vec![
        "NAME".to_string(),
        "STATUS".to_string(),
        "PROFILE".to_string(),
    ]];
    for entry in projects {
        rows.push(vec![
            terminal_text(&entry.name),
            entry.status.to_string(),
            entry
                .profile
                .as_deref()
                .map(terminal_text)
                .unwrap_or_else(|| "—".to_string()),
        ]);
    }
    print_table(&rows);
    Ok(())
}

struct ProjectEntry {
    name: String,
    status: &'static str,
    profile: Option<String>,
    configured: bool,
}

fn collect_projects() -> io::Result<Vec<ProjectEntry>> {
    use crate::pi::session::{ProjectStatus, project_status, running_owners};

    let configured: BTreeSet<String> = crate::pi::state::configured_projects()?
        .into_iter()
        .collect();
    let mut names = configured.clone();
    for owner in running_owners()? {
        names.insert(owner.project);
    }
    let mut entries = Vec::with_capacity(names.len());
    for name in names {
        let is_configured = configured.contains(&name);
        let (status, running_profile) = match project_status(&name) {
            Ok(ProjectStatus::Stopped) => ("stopped", None),
            Ok(ProjectStatus::Starting) => ("starting", None),
            Ok(ProjectStatus::Stopping) => ("stopping", None),
            Ok(ProjectStatus::Running { profile }) => ("running", profile),
            Ok(ProjectStatus::Unavailable) | Err(_) => ("unavailable", None),
        };
        let profile =
            running_profile.or_else(|| Config::load(&name).ok().map(|config| config.profile.name));
        entries.push(ProjectEntry {
            name,
            status,
            profile,
            configured: is_configured,
        });
    }
    Ok(entries)
}

/// `pinfold list [--json]`: list configured and running projects.
pub fn list(args: &[String]) -> io::Result<i32> {
    let json = match args {
        [] => false,
        [flag] if flag == "--json" => true,
        _ => return Err(usage("list", "list takes only --json")),
    };
    let entries = collect_projects()?;
    if json {
        for entry in entries {
            println!(
                "{}",
                serde_json::json!({
                    "name": entry.name,
                    "status": entry.status,
                    "profile": entry.profile,
                    "configured": entry.configured,
                })
            );
        }
        return Ok(0);
    }
    if entries.is_empty() {
        println!(
            "No projects configured or running. Create one with `pinfold config edit NAME` or `pinfold -p NAME -- CMD`."
        );
        return Ok(0);
    }
    let mut rows = vec![vec![
        "NAME".to_string(),
        "STATUS".to_string(),
        "PROFILE".to_string(),
    ]];
    for entry in entries {
        rows.push(vec![
            terminal_text(&entry.name),
            entry.status.to_string(),
            entry
                .profile
                .as_deref()
                .map(terminal_text)
                .unwrap_or_else(|| "—".to_string()),
        ]);
    }
    print_table(&rows);
    Ok(0)
}

/// Whether the project has a configuration file.
/// `unconfigured` is set once known, so a later failure's footer has it.
fn project_intro(project: &str, unconfigured: &mut bool) -> io::Result<bool> {
    use crate::pi::session::{ProjectStatus, project_status};

    println!("Project   {}", terminal_text(project));
    let loaded = Config::load(project);
    let configured = !loaded.as_ref().is_err_and(|error| {
        error
            .get_ref()
            .is_some_and(|e| e.is::<crate::pi::config::NoConfig>())
    });
    *unconfigured = !configured;
    let status = project_status(project);
    match &status {
        Ok(ProjectStatus::Stopped) if !configured => println!("Box       not set up"),
        Ok(ProjectStatus::Stopped) => println!("Box       stopped"),
        Ok(ProjectStatus::Starting) => println!("Box       starting"),
        Ok(ProjectStatus::Stopping) => println!("Box       stopping"),
        Ok(ProjectStatus::Running { profile }) => {
            match profile {
                Some(profile) => {
                    println!("Box       running with profile {}", terminal_text(profile))
                }
                None => println!("Box       running"),
            }
            println!("Box files {}", project_files(project));
            println!("\nThe next launch uses these settings.");
        }
        Ok(ProjectStatus::Unavailable) | Err(_) => println!("Box       status unavailable"),
    }
    let config = if configured {
        loaded?
    } else {
        println!("\nThe first run asks you to confirm:");
        Config::first_run_preview(project)?
    };
    let profile = terminal_text(&config.profile.name) + &profile_override(&config);
    println!("Profile   {profile}");
    println!("Files     {}", project_files(project));
    let reference = crate::pi::launch::resolve_image(&config, project);
    // Only a definite absence earns a line; an unknown answer stays quiet.
    if matches!(
        core_image::resolve_image(&reference).map(|found| found.filter(|image| image.runnable)),
        Ok(None)
    ) {
        match (&config.image, configured) {
            (Some(image), _) => println!(
                "Image     {} is not available locally. Make it available before running.",
                terminal_text(image)
            ),
            (None, false) => println!("Image     not built yet. The first run offers to build it."),
            (None, true) => println!(
                "Image     not built yet. Build it with `pinfold build {}`.",
                terminal_text(project)
            ),
        }
    }
    if configured {
        println!(
            "Settings  {}",
            terminal_text(&config.path.to_string_lossy())
        );
    }
    Ok(configured)
}

/// The project disk as the intro, a running box and `pinfold config` state it.
fn project_files(project: &str) -> String {
    let guest = crate::pi::state::guest_root(project);
    format!(
        "Isolated disk at {}",
        terminal_text(&guest.to_string_lossy())
    )
}

pub fn print_help() {
    println!(
        "Usage: pinfold [-p NAME] -- CMD [args…]
       pinfold [-p NAME] COMMAND [options]

Project (pass NAME, -p NAME, or set PINFOLD_PROJECT)
  -- CMD          Run a command in the project box
  list            List configured and running projects
  cp              Copy files or directories between host and a running box
  config          Show or edit a project's settings
  build           Build images for a project or a profile
  start           Keep a project box running between commands
  stop            Shut down a project box
  events          Show or follow egress events for a project's box
  stat            Show memory, PIDs and OOM kills for a project's running box

Maintenance
  doctor          Check the runtime, project setup and disk use
  clean           Reclaim disk space; --idle AGE also removes a project's state and disks if idle
  update          Check for or install a release

Advanced
  profile         List profiles, or copy one to customize
  disk            List, resize, export or remove managed disks
  box             Process interface for integrators
  image           Build or remove a caller image

Run pinfold COMMAND --help for options. Use --version to show the version."
    );
}

const SYNTAX: &str = "\
pinfold [-p NAME] -- CMD [args…]
pinfold list [--json]
pinfold cp [--force|-f] SRC DST
pinfold start [NAME]
pinfold stop [NAME]
pinfold build [NAME] [--no-cache] [--home]
pinfold build --profile NAME [--no-cache]
pinfold image build NAME --containerfile PATH --context DIR [--label KEY=VALUE]… [--no-cache] [--json]
pinfold image rm NAME [--json]
pinfold profile
pinfold profile list
pinfold profile new NAME [--from PROFILE]
pinfold clean [--dry-run] [--idle AGE (NAME|--all-projects)]   AGE is a whole number and s, m, h or d, like 30d
pinfold doctor [NAME] [--artifacts] [--json]
pinfold update [--check]
pinfold config [NAME] [--json]
pinfold config edit [NAME]
pinfold events [NAME] [--limit N] [--after CURSOR] [--follow] [--json]
pinfold stat [NAME] [--json]
pinfold disk list [--json]
pinfold disk rm NAME|--all [--json]
pinfold disk resize NAME SIZE [--json]
pinfold disk export NAME DEST [--image IMAGE] [--json]
pinfold box up < spec.json
pinfold box exec BOX [--tty] -- argv…
pinfold box cp BOX [--force|-f] SRC DST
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

fn refused(
    kind: &str,
    human: Option<&str>,
    name: Option<&str>,
    reason: RefusalReason,
    detail: &str,
) -> i32 {
    if let Some(verb) = human {
        eprintln!(
            "pinfold {kind} {verb}: {}: {}",
            reason.token(),
            terminal_text(detail)
        );
    } else {
        println!(
            "{}",
            serde_json::json!({
                "event": "refused",
                kind: name,
                "reason": reason,
                "detail": detail,
            })
        );
    }
    1
}

pub(super) fn human_size(bytes: u64) -> String {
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

pub(super) fn project_config(project: &str) -> io::Result<Config> {
    Config::load(project)
}

pub(crate) fn exit_code(status: ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(0))
}
