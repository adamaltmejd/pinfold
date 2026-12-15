//! `pinfold build`'s home step: the profile's and the project's `home.sh`,
//! run in a transient box on the project's home disk (pi layer, Home step).

use std::io::{self, Write};
use std::os::fd::AsFd;
use std::os::unix::ffi::OsStrExt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::core::r#box::{Box, Shutdown, Signals, UpError};
use crate::core::runtime::{self, ExecContext};
use crate::core::{disk, sha256_hex};
use crate::formatting::terminal_text;
use crate::pi::config::{self, Config};
use crate::pi::{launch, session, state};

/// The guest directory the profile's `home/` files are copied to.
const PROFILE_HOME: &str = "/tmp/pinfold-profile-home";

/// One copy into the box and the shell that follows it: its name for
/// messages, the guest file, its bytes as read once.
struct Step {
    name: String,
    guest: String,
    bytes: Vec<u8>,
    then: &'static str,
}

/// Run the step for the project at `root` on `image`, the agent image's
/// unique ref, after its build. `forced` is `--home`. Returns build's
/// exit code.
pub(crate) fn run(
    project_name: &str,
    config: &Config,
    image: &str,
    forced: bool,
) -> io::Result<i32> {
    let project = config::project_dir(project_name)?.join("home.sh");
    let slots = [
        (
            config.profile.dir()?.map(|dir| dir.join("home.sh")),
            "/tmp/profile-home.sh",
            config.profile.home_script.clone(),
        ),
        (
            Some(project.clone()),
            "/tmp/project-home.sh",
            config::read_optional(&project)?,
        ),
    ];
    // Presence, length and bytes of each, so the boundary counts. Then
    // the profile's home/ files, which adds nothing for a profile without
    // them.
    let mut hashed = Vec::new();
    for (_, _, bytes) in &slots {
        match bytes {
            None => hashed.push(0),
            Some(bytes) => {
                hashed.push(1);
                hashed.extend((bytes.len() as u64).to_be_bytes());
                hashed.extend(bytes);
            }
        }
    }
    // A user's files come in directory order.
    let mut home: Vec<_> = config.profile.home.iter().collect();
    home.sort_by(|a, b| a.path.cmp(&b.path));
    for seed in &home {
        let path = seed.path.as_os_str().as_bytes();
        hashed.extend((path.len() as u64).to_be_bytes());
        hashed.extend(path);
        hashed.push(u8::from(seed.executable));
        hashed.extend((seed.contents.len() as u64).to_be_bytes());
        hashed.extend(&seed.contents);
    }
    let hash = sha256_hex(hashed);
    let scripts: Vec<Step> = slots
        .into_iter()
        .filter_map(|(host, guest, bytes)| {
            Some(Step {
                name: terminal_text(&host?.to_string_lossy()),
                guest: guest.to_string(),
                bytes: bytes?,
                then: r#"cd "$HOME" && exec /bin/sh "$1" < /dev/null"#,
            })
        })
        .collect();
    if scripts.is_empty() || (!forced && state::home_recorded(project_name, &hash)?) {
        return Ok(0);
    }
    // The profile's home/ files go in first, for the scripts to read. A
    // path that is not UTF-8 refuses in the step, after a running box
    // skips it.
    let steps = home
        .into_iter()
        .map(|seed| {
            let name = format!("home/{}", terminal_text(&seed.path.to_string_lossy()));
            let path = seed.path.to_str().ok_or_else(|| name.clone())?;
            Ok(Step {
                name,
                guest: format!("{PROFILE_HOME}/{path}"),
                bytes: seed.contents.clone(),
                then: match seed.executable {
                    true => r#"chmod 755 "$1""#,
                    false => r#"chmod 644 "$1""#,
                },
            })
        })
        .collect::<Result<Vec<_>, String>>()
        .map(|mut steps| {
            steps.extend(scripts);
            steps
        });
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let mut signals = Signals::new()?;
        let result = async {
            // Held through the record's publication: `clean --idle` cannot remove
            // the state before the box claims its disk, and no start joins.
            let Some(_ownership) = session::home_ownership(project_name, &mut signals).await? else {
                let line = format!(
                    "home-skipped: the project box is running; run `pinfold stop {project_name}`, then `pinfold build {project_name}` again"
                );
                if forced {
                    return Err(io::Error::other(line));
                }
                eprintln!("pinfold build: {line}");
                return Ok(0);
            };
            let id = project_name;
            // A build that waited on another's step does not rerun its scripts.
            if !forced && state::home_recorded(id, &hash)? {
                return Ok(0);
            }
            let failed = |detail: String| io::Error::other(format!("home-failed: {detail}"));
            let steps = steps
                .as_deref()
                .map_err(|name| failed(format!("{name}: path-not-utf8")))?;
            state::record_run(project_name)?;
            state::remove_home_record(id)?;
            let plan = launch::home_plan(config, id, image)?;
            eprintln!("pinfold: running home.sh in a box");
            let mut box_ = match Box::up(&plan, &mut signals).await {
                Ok(box_) => box_,
                Err(UpError::Signal) => return Err(io::ErrorKind::Interrupted.into()),
                Err(UpError::Control) => {
                    return Err(failed("the box was stopped before ready".into()));
                }
                Err(error) => {
                    return Err(failed(format!(
                        "the box did not start: {}",
                        io::Error::from(error)
                    )));
                }
            };
            let mut failure = None;
            let mut terminal = Some(Shutdown::Signal.terminal());
            for step in steps {
                match run_step(&mut box_, &plan.name, step, &mut signals).await {
                    Ran::Exited(Ok(status)) if status.success() => {}
                    Ran::Exited(Ok(status)) => {
                        failure = Some(format!(
                            "{} exited with status {}",
                            step.name,
                            crate::cli::exit_code(status)
                        ));
                    }
                    Ran::Exited(Err(error)) => {
                        failure = Some(format!("{}: {error}", step.name));
                    }
                    Ran::Ended(Ok(ended)) => {
                        failure = Some(format!(
                            "the box ended during {}: {}",
                            step.name,
                            ended.as_str()
                        ));
                        terminal = Some(ended.terminal());
                    }
                    Ran::Ended(Err(error)) => {
                        failure = Some(format!("the box ended during {}: {error}", step.name));
                        terminal = None;
                    }
                    Ran::Signal => failure = Some(String::new()),
                }
                if failure.is_some() {
                    break;
                }
            }
            let down = box_.down(terminal).await;
            if signals.last().is_some() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            if let Some(failure) = failure {
                if let Err(error) = down {
                    eprintln!("pinfold build: {}", terminal_text(&error.to_string()));
                }
                return Err(failed(failure));
            }
            down.map_err(|error| failed(format!("the box did not stop: {error}")))?;
            // Only a requested stop that synced and unmounted the home disk clears
            // its mark (Disks), and an audit failure overrides the stop.
            let [home, _] = state::disk_names(id);
            if box_.audit_failed() {
                return Err(failed("the box ended: audit-log".to_string()));
            }
            if disk::unclean(&home)? {
                return Err(failed("the box did not stop cleanly".to_string()));
            }
            state::record_home(id, &hash)?;
            Ok(0)
        }
        .await;
        match signals.last() {
            Some(signal) => Ok(128 + signal as i32),
            None => result,
        }
    })
}

enum Ran {
    Exited(io::Result<std::process::ExitStatus>),
    Ended(io::Result<Shutdown>),
    Signal,
}

/// Copy `step`'s bytes into the box from stdin, then run its shell with
/// output on stderr. A script runs under `/bin/sh` in `$HOME` with stdin
/// empty. The box's end or a signal stops it.
async fn run_step(box_: &mut Box, name: &str, step: &Step, signals: &mut Signals) -> Ran {
    let (reader, mut writer) = match crate::core::process::pipe() {
        Ok(pipe) => pipe,
        Err(error) => return Ran::Exited(Err(error)),
    };
    let bytes = step.bytes.clone();
    // A command that ends early closes the pipe, which ends this write.
    std::thread::spawn(move || {
        let _ = writer.write_all(&bytes);
    });
    // A failed stdin relay ends as plain EOF, so the copy's length is
    // checked: a truncated file must not be used and recorded.
    let argv = [
        "/bin/sh".to_string(),
        "-c".to_string(),
        format!(
            r#"mkdir -p "${{1%/*}}" && cat > "$1" && [ "$(wc -c < "$1")" -eq "$2" ] && {}"#,
            step.then
        ),
        "sh".to_string(),
        step.guest.clone(),
        step.bytes.len().to_string(),
    ];
    let cancel = Arc::new(AtomicBool::new(false));
    let worker_cancel = cancel.clone();
    let name = name.to_string();
    let mut worker = tokio::task::spawn_blocking(move || {
        let stderr = io::stderr();
        runtime::exec(
            &name,
            &ExecContext {
                cancel: Some(&worker_cancel),
                stdio: Some([reader.as_fd(), stderr.as_fd(), stderr.as_fd()]),
                ..ExecContext::default()
            },
            &argv,
        )
    });
    tokio::select! {
        biased;
        ran = &mut worker => Ran::Exited(
            ran.unwrap_or_else(|_| Err(io::Error::other("home step worker failed"))),
        ),
        ended = box_.ended() => {
            cancel.store(true, Ordering::Release);
            let _ = worker.await;
            Ran::Ended(ended)
        },
        _ = signals.recv() => {
            cancel.store(true, Ordering::Release);
            let _ = worker.await;
            Ran::Signal
        },
    }
}
