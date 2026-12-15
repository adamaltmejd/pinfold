//! `pinfold box …` process interface and project `events`/`stat` commands.

use std::io::{self, IsTerminal, Write};

use super::{human_size, println, refused, usage};
use crate::core::r#box::{Box, Refusal, Shutdown, Signals, UpError};
use crate::core::clean as core_clean;
use crate::core::plan::Plan;
use crate::core::runs;
use crate::core::runtime::{self, BoxInfo};
use crate::formatting::terminal_text;
use crate::pi::launch::utf8;

pub fn run(args: &[String]) -> io::Result<i32> {
    match args.first().map(String::as_str) {
        Some("up") => up(&args[1..]),
        Some("exec") => exec(&args[1..]),
        Some("cp") => box_cp(&args[1..]),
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
        let box_result = async {
            let mut box_ = match Box::up(&plan, &mut signals).await {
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
        .await;
        match box_result {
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

fn refused_box(refusal: &Refusal) -> i32 {
    refused(
        "box",
        None,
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
    Ok(super::exit_code(status))
}

fn box_cp(args: &[String]) -> io::Result<i32> {
    let Some((name, rest)) = args.split_first() else {
        return Err(usage("box cp", "cp needs a box name, SRC and DST"));
    };
    let (force, src, dst) = parse_cp_args(rest, "box cp")?;
    let (src_guest, dst_guest) = (src.strip_prefix(':'), dst.strip_prefix(':'));
    let direction = match (src_guest, dst_guest) {
        (Some(guest), None) => crate::core::cp::Direction::FromBox {
            guest,
            host: (dst != "-").then(|| std::path::Path::new(dst.as_str())),
        },
        (None, Some(guest)) => crate::core::cp::Direction::ToBox {
            host: (src != "-").then(|| std::path::Path::new(src.as_str())),
            guest,
        },
        _ => {
            return Err(usage(
                "box cp",
                "exactly one of SRC or DST must start with `:`",
            ));
        }
    };
    let Some(box_) = found("cp", name)? else {
        return Ok(3);
    };
    let lock = match box_.labels.get(crate::core::ownership::GENERATION_LABEL) {
        Some(generation) => crate::core::ownership::exec_lock(name, generation)?,
        None => None,
    };
    let Some(_dispatch) = lock else {
        eprintln!("pinfold box cp: box {name:?} has not completed startup");
        return Ok(3);
    };
    crate::core::cp::run(
        &crate::core::cp::CopyOptions {
            box_name: name,
            base: "",
            force,
        },
        direction,
    )
}

pub fn project_cp(args: &[String]) -> io::Result<i32> {
    let (force, src, dst) = parse_cp_args(args, "cp")?;
    let (src_remote, dst_remote) = (parse_project_remote(&src), parse_project_remote(&dst));
    let (target, guest, from_box, host_arg) = match (src_remote, dst_remote) {
        (Some((target, guest)), None) => (target, guest, true, dst.as_str()),
        (None, Some((target, guest))) => (target, guest, false, src.as_str()),
        _ => {
            return Err(usage(
                "cp",
                "exactly one of SRC or DST must name a box path (:PATH or NAME:PATH)",
            ));
        }
    };
    let (box_name, generation, base) = match target {
        None => {
            let cwd = crate::pi::state::canonical(&std::env::current_dir()?)?;
            let root = crate::pi::session::current_project_root()?;
            let locator = crate::pi::session::live_locator(&root)?
                .filter(|locator| locator.generation.is_some())
                .ok_or_else(|| io::Error::other("no box running"))?;
            let guest_root = crate::pi::state::guest_root(locator.mount, &locator.root);
            let guest_cwd = match cwd.strip_prefix(&locator.root) {
                Ok(rel) if !rel.as_os_str().is_empty() => guest_root.join(rel),
                _ => guest_root,
            };
            (
                locator.name,
                locator.generation,
                utf8(&guest_cwd, "guest project directory")?.to_string(),
            )
        }
        Some(name) => {
            let locator = crate::pi::session::named_owner(name)?;
            if locator.generation.is_none() {
                return Err(io::Error::other("box has not completed startup"));
            }
            let guest_root = crate::pi::state::guest_root(locator.mount, &locator.root);
            (
                locator.name,
                locator.generation,
                utf8(&guest_root, "guest project directory")?.to_string(),
            )
        }
    };
    let _lock = match generation.as_deref() {
        Some(generation) => crate::core::ownership::exec_lock(&box_name, generation)?
            .ok_or_else(|| io::Error::other("box has not completed startup"))?,
        None => return Err(io::Error::other("box has not completed startup")),
    };
    let host = (host_arg != "-").then(|| std::path::Path::new(host_arg));
    let direction = if from_box {
        crate::core::cp::Direction::FromBox { guest, host }
    } else {
        crate::core::cp::Direction::ToBox { host, guest }
    };
    crate::core::cp::run(
        &crate::core::cp::CopyOptions {
            box_name: &box_name,
            base: &base,
            force,
        },
        direction,
    )
}

fn parse_cp_args(args: &[String], verb: &str) -> io::Result<(bool, String, String)> {
    let mut force = false;
    let mut positional = Vec::new();
    let mut literal = false;
    for arg in args {
        if !literal {
            if arg == "--" {
                literal = true;
                continue;
            }
            if arg == "--force" || arg == "-f" {
                force = true;
                continue;
            }
            if arg.starts_with('-') && arg != "-" {
                return Err(usage(verb, &format!("unknown option {arg:?}")));
            }
        }
        positional.push(arg.clone());
    }
    let [src, dst]: [String; 2] = positional
        .try_into()
        .map_err(|_| usage(verb, "expected SRC and DST"))?;
    Ok((force, src, dst))
}

/// Split `:PATH` (current project) or `NAME:PATH` (named running project, no `/`
/// before `:`). Plain host paths and `-` return `None`.
fn parse_project_remote(arg: &str) -> Option<(Option<&str>, &str)> {
    if arg == "-" {
        return None;
    }
    let (prefix, path) = arg.split_once(':')?;
    if prefix.is_empty() {
        return Some((None, path));
    }
    if prefix.contains('/') {
        return None;
    }
    Some((Some(prefix), path))
}

fn stat(args: &[String]) -> io::Result<i32> {
    let name = single_name(args, "stat")?;
    if found("stat", &name)?.is_none() {
        return Ok(3);
    }
    println!(
        "{}",
        serde_json::to_string(&runtime::stat(&name)?).map_err(io::Error::other)?
    );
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
        let (owner, owner_alive) = core_clean::owner(&box_)?;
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
    let removed = core_clean::boxes().map(|boxes| core_clean::prune_boxes(&boxes));
    core_clean::prune_leftover_states()?;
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
struct EventsOptions<'a> {
    limit: usize,
    after: Option<&'a str>,
    follow: bool,
    json: bool,
}

impl EventsOptions<'_> {
    fn cursor(&self, verb: &str, run_id: &str) -> io::Result<Option<runs::Cursor>> {
        self.after
            .map(|value| {
                runs::Cursor::parse(run_id, value).ok_or_else(|| {
                    usage(
                        verb,
                        &format!("--after {value:?} is not a cursor of this run"),
                    )
                })
            })
            .transpose()
    }
}

fn parse_events_options<'a>(
    verb: &str,
    args: &'a [String],
    allow_json: bool,
) -> io::Result<EventsOptions<'a>> {
    let mut limit = None;
    let mut after = None;
    let mut follow = false;
    let mut json = false;
    let mut options = args.iter();
    while let Some(option) = options.next() {
        match option.as_str() {
            "--follow" => follow = true,
            "--json" if allow_json => json = true,
            "--limit" => {
                let value = options
                    .next()
                    .ok_or_else(|| usage(verb, "--limit needs a value"))?;
                limit = Some(
                    value
                        .parse()
                        .ok()
                        .filter(|limit| (1..=runs::MAX_EVENTS).contains(limit))
                        .ok_or_else(|| {
                            usage(verb, &format!("--limit {value:?} is not 1 to 100"))
                        })?,
                );
            }
            "--after" => {
                let value = options
                    .next()
                    .ok_or_else(|| usage(verb, "--after needs a value"))?;
                after = Some(value.as_str());
            }
            _ => return Err(usage(verb, &format!("unknown events option {option:?}"))),
        }
    }
    if follow && limit.is_some() {
        return Err(usage(verb, "--follow cannot be combined with --limit"));
    }
    Ok(EventsOptions {
        limit: limit.unwrap_or(runs::MAX_EVENTS),
        after,
        follow,
        json,
    })
}

fn events(args: &[String]) -> io::Result<i32> {
    let Some((run_id, options)) = args.split_first() else {
        return Err(usage("box events", "events needs a run id"));
    };
    let run_id = parse_run_id("box events", run_id)?;
    let options = parse_events_options("box events", options, false)?;
    let after = options.cursor("box events", run_id)?;
    if options.follow {
        return match runs::follow_events(run_id, after)? {
            Some(()) => Ok(0),
            None => no_run("events", run_id),
        };
    }
    answer(
        "events",
        run_id,
        runs::events(run_id, options.limit, after)?,
    )
}

/// `pinfold stat [--json]`: memory, PIDs and OOM kills for this project's running box.
pub fn project_stat(args: &[String]) -> io::Result<i32> {
    let json = match args {
        [] => false,
        [flag] if flag == "--json" => true,
        _ => return Err(usage("stat", "unexpected arguments")),
    };
    let root = crate::pi::session::current_project_root()?;
    let (name, Some(_)) = crate::pi::session::live_box(&root)?
        .ok_or_else(|| io::Error::other("no box running for this project"))?
    else {
        return Err(io::Error::other("project box is starting"));
    };
    if runtime::inspect(&name)?.is_none() {
        return Err(io::Error::other("no box running for this project"));
    }
    let stats = runtime::stat(&name)?;
    if json {
        println!(
            "{}",
            serde_json::to_string(&stats).map_err(io::Error::other)?
        );
        return Ok(0);
    }
    let opt_size = |bytes: Option<u64>| bytes.map_or_else(|| "n/a".to_string(), human_size);
    let opt_count = |count: Option<u64>| count.map_or_else(|| "n/a".to_string(), |n| n.to_string());
    println!("Box:       {}", terminal_text(&stats.name));
    println!(
        "Memory:    {} / {} (peak {})",
        opt_size(stats.memory.current),
        human_size(stats.memory.limit),
        opt_size(stats.memory.peak),
    );
    println!(
        "PIDs:      {} / {}",
        opt_count(stats.pids.current),
        opt_count(stats.pids.limit),
    );
    println!("OOM kills: {}", opt_count(stats.oom_kills));
    Ok(0)
}

/// `pinfold events [--limit N] [--after CURSOR] [--follow] [--json]`:
/// egress events for this project's running or latest box run.
pub fn project_events(args: &[String]) -> io::Result<i32> {
    let options = parse_events_options("events", args, true)?;
    let root = crate::pi::session::current_project_root()?;
    let run_id = match crate::pi::session::live_box(&root)? {
        Some((_, Some(generation))) => generation,
        _ => runs::latest_for_project(&crate::pi::state::project_id(&root))?
            .ok_or_else(|| io::Error::other("no runs found for this project"))?,
    };
    let after = options.cursor("events", &run_id)?;
    let no_runs = || io::Error::other("no runs found for this project");
    if options.follow {
        let outcome = if options.json {
            runs::follow_events(&run_id, after)?
        } else {
            let mut stdout = io::stdout();
            runs::follow_events_with(&run_id, after, |_cursor, event| {
                writeln!(stdout, "{}", format_event(event))?;
                stdout.flush()
            })?
        };
        return outcome.map(|()| 0).ok_or_else(no_runs);
    }
    let page = runs::events(&run_id, options.limit, after)?.ok_or_else(no_runs)?;
    if options.json {
        println!("{page}");
        return Ok(0);
    }
    match page["state"].as_str() {
        Some("not-applicable") => println!("No egress log for this run."),
        Some("available") => {
            let items = page["events"].as_array().map(Vec::as_slice).unwrap_or(&[]);
            if items.is_empty() {
                println!("No egress events.");
            } else {
                for event in items {
                    println!("{}", format_event(event));
                }
            }
            if page["more"].as_bool() == Some(true)
                && let Some(next) = page["next"].as_str()
            {
                println!("More events available (--after {}).", terminal_text(next));
            }
        }
        _ => return Err(io::Error::other("egress log is unavailable")),
    }
    Ok(0)
}

fn format_event(event: &serde_json::Value) -> String {
    if event["unreadable"].as_bool() == Some(true) {
        return "<unreadable event>".to_string();
    }
    let field = |name: &str| {
        event[name]
            .as_str()
            .map(terminal_text)
            .unwrap_or_else(|| "-".to_string())
    };
    let mut line = format!(
        "{}  {}  {}  {}",
        field("time"),
        field("decision"),
        field("host"),
        field("reason"),
    );
    if let (Some(method), Some(path)) = (event["method"].as_str(), event["path"].as_str()) {
        line.push_str(&format!(
            "  {} {}",
            terminal_text(method),
            terminal_text(path)
        ));
        if let Some(status) = event["status"].as_u64() {
            line.push_str(&format!(" -> {status}"));
        }
    }
    line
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
