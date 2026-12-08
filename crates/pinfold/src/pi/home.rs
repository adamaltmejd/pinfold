//! `pinfold build`'s home step: the profile's and the project's `home.sh`,
//! run in a transient box on the project's home disk (pi layer, Home step).

use std::io::{self, Write};
use std::os::fd::AsFd;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::config::{self, Config};
use crate::core::r#box::{Box, Shutdown, Signals, UpError};
use crate::core::runtime::{self, ExecContext};
use crate::core::{disk, sha256_hex};
use crate::formatting::terminal_text;
use crate::pi::{launch, session, state};

/// One script: its host path for messages, the guest file it is copied
/// to, and its bytes as read once.
struct Script {
    host: String,
    guest: &'static str,
    bytes: Vec<u8>,
}

/// Run the step for the project at `root` on `image`, the agent image's
/// unique ref, after its build. `forced` is `--home`. Returns build's
/// exit code.
pub(crate) fn run(root: &Path, config: &Config, image: &str, forced: bool) -> io::Result<i32> {
    let project = config::project_dir(root)?.join("home.sh");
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
    // the profile's share/ files as its image holds them, which adds
    // nothing for a profile without them.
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
    // Built-in tables are not in path order; a user's copy is.
    let mut share: Vec<_> = config.profile.share.iter().collect();
    share.sort_by(|a, b| Path::new(&a.0).cmp(Path::new(&b.0)));
    for (path, bytes, executable) in share {
        hashed.extend((path.len() as u64).to_be_bytes());
        hashed.extend(path.as_bytes());
        hashed.push(u8::from(*executable));
        hashed.extend((bytes.len() as u64).to_be_bytes());
        hashed.extend(bytes);
    }
    let hash = sha256_hex(hashed);
    let scripts: Vec<Script> = slots
        .into_iter()
        .filter_map(|(host, guest, bytes)| {
            Some(Script {
                host: terminal_text(&host?.to_string_lossy()),
                guest,
                bytes: bytes?,
            })
        })
        .collect();
    let id = state::project_id(root);
    if scripts.is_empty() || (!forced && state::home_recorded(&id, &hash)?) {
        return Ok(0);
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let mut signals = Signals::new()?;
        let result = step(root, config, image, forced, &hash, &scripts, &mut signals).await;
        match signals.last() {
            Some(signal) => Ok(128 + signal as i32),
            None => result,
        }
    })
}

async fn step(
    root: &Path,
    config: &Config,
    image: &str,
    forced: bool,
    hash: &str,
    scripts: &[Script],
    signals: &mut Signals,
) -> io::Result<i32> {
    // Held through the record's publication: `clean --idle` cannot remove
    // the state before the box claims its disk, and no start joins.
    let Some(_ownership) = session::home_ownership(root, signals).await? else {
        let line = "home-skipped: the project box is running; run `pinfold stop`, then `pinfold build` again";
        if forced {
            return Err(io::Error::other(line));
        }
        eprintln!("pinfold build: {line}");
        return Ok(0);
    };
    let id = &state::project_id(root);
    // A build that waited on another's step does not rerun its scripts.
    if !forced && state::home_recorded(id, hash)? {
        return Ok(0);
    }
    state::record_run(root)?;
    state::remove_home_record(id)?;
    let failed = |detail: String| io::Error::other(format!("home-failed: {detail}"));
    let plan = launch::home_plan(config, id, image)?;
    eprintln!("pinfold: running home.sh in a box");
    let mut box_ = match Box::up(&plan, signals).await {
        Ok(box_) => box_,
        Err(UpError::Signal) => return Err(io::ErrorKind::Interrupted.into()),
        Err(UpError::Control) => return Err(failed("the box was stopped before ready".into())),
        Err(error) => {
            return Err(failed(format!(
                "the box did not start: {}",
                io::Error::from(error)
            )));
        }
    };
    let mut failure = None;
    let mut terminal = Some(Shutdown::Signal.terminal());
    for script in scripts {
        match run_script(&mut box_, &plan.name, script, signals).await {
            Ran::Exited(Ok(status)) if status.success() => {}
            Ran::Exited(Ok(status)) => {
                failure = Some(format!(
                    "{} exited with status {}",
                    script.host,
                    crate::cli::exit_code(status)
                ));
            }
            Ran::Exited(Err(error)) => {
                failure = Some(format!("{}: {error}", script.host));
            }
            Ran::Ended(Ok(ended)) => {
                failure = Some(format!(
                    "the box ended during {}: {}",
                    script.host,
                    ended.as_str()
                ));
                terminal = Some(ended.terminal());
            }
            Ran::Ended(Err(error)) => {
                failure = Some(format!("the box ended during {}: {error}", script.host));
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
    state::record_home(id, hash)?;
    Ok(0)
}

enum Ran {
    Exited(io::Result<std::process::ExitStatus>),
    Ended(io::Result<Shutdown>),
    Signal,
}

/// Copy `script` into the box's `/tmp` from stdin, then run it under
/// `/bin/sh` in `$HOME` with stdin empty and its output on stderr. The
/// box's end or a signal stops it.
async fn run_script(box_: &mut Box, name: &str, script: &Script, signals: &mut Signals) -> Ran {
    let (reader, mut writer) = match crate::core::process::pipe() {
        Ok(pipe) => pipe,
        Err(error) => return Ran::Exited(Err(error)),
    };
    let bytes = script.bytes.clone();
    // A command that ends early closes the pipe, which ends this write.
    std::thread::spawn(move || {
        let _ = writer.write_all(&bytes);
    });
    // A failed stdin relay ends as plain EOF, so the copy's length is
    // checked: a truncated script must not run and be recorded.
    let argv = [
        "/bin/sh",
        "-c",
        r#"cat > "$1" && [ "$(wc -c < "$1")" -eq "$2" ] && cd "$HOME" && exec /bin/sh "$1" < /dev/null"#,
        "sh",
        script.guest,
        &script.bytes.len().to_string(),
    ]
    .map(String::from);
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
