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
use crate::pi::{remote, session};

fn main() -> ExitCode {
    let mut args = std::env::args_os();
    // Git runs the remote helper by this name, a link to pinfold (Git).
    let helper = args.next().is_some_and(|zero| {
        std::path::Path::new(&zero).file_name() == Some(update::HELPER.as_ref())
    });
    let args: Vec<_> = args.collect();
    let project_command = args
        .first()
        .and_then(|arg| arg.to_str())
        .is_some_and(cli::project_verb);
    let rest: Vec<String> = match args.into_iter().map(|arg| arg.into_string()).collect() {
        Ok(rest) => rest,
        Err(arg) => {
            eprintln!("pinfold: argument {arg:?} is not valid UTF-8");
            return ExitCode::from(if project_command { 125 } else { 1 });
        }
    };
    if rest.is_empty() && !helper {
        cli::print_intro();
        return ExitCode::SUCCESS;
    }
    let (verb, args) = if helper {
        ("remote", &rest[..])
    } else {
        (rest[0].as_str(), &rest[1..])
    };
    let run: fn(&[String]) -> io::Result<i32> = match verb {
        "--version" | "-V" => {
            println!("pinfold {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        "--help" | "-h" => {
            cli::print_help();
            return ExitCode::SUCCESS;
        }
        "box" => cli::run,
        "build" => cli::build,
        "image" => cli::image,
        "clean" => cli::clean,
        "disk" => cli::disk,
        "doctor" => cli::doctor,
        "config" => cli::config,
        "cp" => cli::project_cp,
        "events" => cli::project_events,
        "stat" => cli::project_stat,
        "profile" => cli::profile,
        "--" => session::run,
        "start" => session::start,
        "stop" => session::stop,
        "__project-owner" => session::owner,
        "remote" if helper => remote::run,
        "update" => update::run,
        _ => {
            eprintln!("pinfold: unknown command {verb:?}. Run `pinfold --help` for commands.");
            return ExitCode::from(1);
        }
    };
    if !helper && cli::help(verb, args) {
        return ExitCode::SUCCESS;
    }
    if matches!(
        verb,
        "box" | "disk" | "image" | "clean" | "build" | "update"
    ) {
        cli::finishes_without_reader();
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
        ("update" | "doctor" | "config" | "cp" | "events" | "stat" | "remote", _)
        // A profile listing only reads.
        | ("profile", None | Some("list"))
        // `box prune` reports each box it removes; the pass would remove them silently.
        | ("box", Some("up" | "list" | "down" | "inspect" | "events" | "stat" | "prune" | "cp"))
        // `clean` removes everything automatic itself; `--dry-run` only lists.
        | ("clean", _) => {}
        _ => crate::core::clean::maintain(),
    }
    let result = run(args);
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
