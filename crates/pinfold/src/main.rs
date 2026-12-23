#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
compile_error!("pinfold supports macOS ARM64 (Apple silicon) hosts only");

mod cli;
mod core;
mod dirs;
use crate::init::formatting;
mod init;
mod pi;
mod update;

use std::io::{self, Write};
use std::process::ExitCode;

use crate::cli::println;
use crate::pi::session;

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let verb_index = match args.first().and_then(|arg| arg.to_str()) {
        Some("-p" | "--project") => 2,
        Some(arg) if arg.starts_with("--project=") => 1,
        _ => 0,
    };
    let project_command = args
        .get(verb_index)
        .and_then(|arg| arg.to_str())
        .is_some_and(cli::project_verb);
    let rest: Vec<String> = match args.into_iter().map(|arg| arg.into_string()).collect() {
        Ok(rest) => rest,
        Err(arg) => {
            eprintln!("pinfold: argument {arg:?} is not valid UTF-8");
            return ExitCode::from(if project_command { 125 } else { 1 });
        }
    };
    let (project_flag, rest) = match rest.first().map(String::as_str) {
        Some("-p" | "--project") => match rest.get(1) {
            Some(name) => (Some(name.as_str()), &rest[2..]),
            None => {
                eprintln!("pinfold: -p/--project needs a project name");
                return ExitCode::from(1);
            }
        },
        Some(arg) if arg.starts_with("--project=") => {
            (Some(&arg["--project=".len()..]), &rest[1..])
        }
        _ => (None, rest.as_slice()),
    };
    if rest.is_empty() {
        cli::print_intro(project_flag);
        return ExitCode::SUCCESS;
    }
    let (verb, args) = (rest[0].as_str(), &rest[1..]);
    let run: fn(Option<&str>, &[String]) -> io::Result<i32> = match verb {
        "--version" | "-V" => {
            println!("pinfold {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        "--help" | "-h" => {
            cli::print_help();
            return ExitCode::SUCCESS;
        }
        "box" => |_, args| cli::run(args),
        "build" => cli::build,
        "image" => |_, args| cli::image(args),
        "clean" => |_, args| cli::clean(args),
        "disk" => |_, args| cli::disk(args),
        "doctor" => cli::doctor,
        "config" => cli::config,
        "cp" => cli::project_cp,
        "events" => cli::project_events,
        "list" => |_, args| cli::list(args),
        "stat" => cli::project_stat,
        "profile" => |_, args| cli::profile(args),
        "rm" => cli::rm,
        "--" => session::run,
        "start" => session::start,
        "stop" => session::stop,
        "__project-owner" => |_, args| session::owner(args),
        "update" => |_, args| update::run(args),
        _ => {
            eprintln!("pinfold: unknown command {verb:?}. Run `pinfold --help` for commands.");
            return ExitCode::from(1);
        }
    };
    if cli::help(verb, args) {
        return ExitCode::SUCCESS;
    }
    if project_flag.is_some()
        && !matches!(
            verb,
            "--" | "start"
                | "stop"
                | "build"
                | "config"
                | "cp"
                | "events"
                | "stat"
                | "rm"
                | "doctor"
        )
    {
        eprintln!("pinfold: -p/--project does not apply to `pinfold {verb}`");
        return ExitCode::from(1);
    }
    if matches!(
        verb,
        "box" | "disk" | "image" | "clean" | "rm" | "build" | "update"
    ) {
        cli::finishes_without_reader();
    }
    // Ignoring a removed override could give a box more than its user meant.
    if matches!(verb, "--" | "start" | "build" | "config")
        && !(verb == "config" && args.first().is_some_and(|arg| arg == "edit"))
        && let Some(name) = ["ALLOW", "ROUTES", "CPUS", "MEMORY", "PROFILE"]
            .map(|key| format!("PINFOLD_{key}"))
            .into_iter()
            .find(|name| std::env::var_os(name).is_some())
    {
        let error = format!("{name} is no longer read. Unset it and use the project's settings");
        return ExitCode::from(cli::report(verb, Err(io::Error::other(error))) as u8);
    }
    let project = cli::project_verb(verb);
    // `update` takes the executable lock itself, exclusively.
    let _executable = if project || verb == "update" {
        None
    } else {
        match update::working() {
            Ok(lock) => Some(lock),
            Err(error) => return ExitCode::from(cli::report(verb, Err(error)) as u8),
        }
    };
    // Project admission and box up install their signal handlers first.
    match (verb, args.first().map(String::as_str)) {
        _ if project => {}
        ("update" | "doctor" | "config" | "cp" | "events" | "list" | "stat", _)
        // A profile listing only reads.
        | ("profile", None | Some("list"))
        | ("box", Some("up" | "list" | "down" | "inspect" | "stat" | "cp"))
        // `clean` removes everything automatic itself; `--dry-run` only lists.
        | ("clean", _)
        // `rm` deletes nothing before its question.
        | ("rm", _) => {}
        _ => crate::core::clean::maintain(),
    }
    let result = run(project_flag, args);
    let restored = crate::core::runtime::terminal::restore();
    let result = match restored {
        Ok(_) => result,
        Err(error) => {
            let error = io::Error::other(format!("restore terminal: {error}"));
            if matches!(result, Ok(0)) {
                Err(error)
            } else {
                let _ = writeln!(io::stderr(), "pinfold {verb}: {error}");
                result
            }
        }
    };
    ExitCode::from(cli::report(verb, result) as u8)
}
