//! First-run interactive project setup and managed image build relay.

use std::fs;
use std::io::{self, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use nix::libc;

use super::{Lease, forward_diagnostics};
use crate::core::r#box::Signals;
use crate::formatting::terminal_text;
use crate::pi::config::ProjectMount;
use crate::pi::launch;

async fn setup_answer(message: String, signals: &mut Signals) -> io::Result<Option<String>> {
    // Reopen stdin's terminal so nonblocking reads leave its shared flags alone.
    let terminal = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY | libc::O_NOFOLLOW)
        .open(nix::unistd::ttyname(io::stdin())?)?;
    let original = nix::sys::stat::fstat(io::stdin())?;
    let opened = nix::sys::stat::fstat(&terminal)?;
    if original.st_dev != opened.st_dev || original.st_ino != opened.st_ino {
        return Err(io::Error::other("terminal changed during project setup"));
    }
    // SAFETY: this handle owns the nonblocking terminal descriptor.
    let reader = unsafe { tokio::io::unix::AsyncFd::register(terminal) }?;
    forward_diagnostics(&message, signals).await?;
    // One byte per read: input after the newline belongs to the next prompt or the guest.
    let mut answer = Vec::new();
    loop {
        let mut byte = [0];
        let count = tokio::select! {
            biased;
            _ = signals.recv() => return Err(io::ErrorKind::Interrupted.into()),
            result = reader.async_io(tokio::io::Interest::READABLE, |mut tty| tty.read(&mut byte)) => result?,
        };
        match byte[0] {
            _ if count == 0 => return Ok(None),
            b'\n' => break,
            _ if answer.len() >= 4096 => {
                return Err(io::Error::other("terminal answer is too long"));
            }
            byte => answer.push(byte),
        }
    }
    let line =
        String::from_utf8(answer).map_err(|_| io::Error::other("terminal answer is not UTF-8"))?;
    Ok(Some(line.trim().to_owned()))
}

pub(super) async fn confirm_setup(message: String, signals: &mut Signals) -> io::Result<bool> {
    Ok(setup_answer(format!("{message} [Y/n]"), signals)
        .await?
        .is_some_and(|answer| {
            answer.is_empty()
                || answer.eq_ignore_ascii_case("y")
                || answer.eq_ignore_ascii_case("yes")
        }))
}

/// First-run setup for `-- CMD` (`command`) and `start` (`None`): each saved
/// setting in turn, then what the file will hold. `repository` is
/// discovery's marker check; setup runs no host Git. `None` when the user
/// declines or closes the terminal.
pub(super) async fn confirm_first_run(
    root: &Path,
    repository: bool,
    command: Option<&str>,
    signals: &mut Signals,
) -> io::Result<Option<(String, ProjectMount)>> {
    let Some(profile) = setup_profile(signals).await? else {
        return Ok(None);
    };
    let Some(mount) = setup_mount(root, repository, signals).await? else {
        return Ok(None);
    };
    let (path, lines) = crate::pi::config::setup_summary(root, &profile, mount)?;
    forward_diagnostics(
        &format!(
            "These settings will be saved to {}:",
            terminal_text(&path.to_string_lossy())
        ),
        signals,
    )
    .await?;
    for line in lines {
        forward_diagnostics(&format!("  {line}"), signals).await?;
    }
    let question = match command {
        Some(command) => format!("Save and run {}?", terminal_text(command)),
        None => "Save and start the box?".into(),
    };
    Ok(confirm_setup(question, signals)
        .await?
        .then_some((profile, mount)))
}

/// A set `PINFOLD_PROFILE` decides the profile; otherwise setup asks.
async fn setup_profile(signals: &mut Signals) -> io::Result<Option<String>> {
    let forced = crate::pi::config::override_value("PINFOLD_PROFILE")?;
    let name = match &forced {
        Some(name) => name.clone(),
        None => match setup_answer(
            "Choose a profile (default, base, or a saved profile) [default]".into(),
            signals,
        )
        .await?
        {
            None => return Ok(None),
            Some(name) if name.is_empty() => crate::pi::config::DEFAULT_PROFILE.into(),
            Some(name) => name,
        },
    };
    crate::core::profile::Profile::load(&name)?;
    if forced.is_some() {
        forward_diagnostics(&format!("Profile  {name}  (from PINFOLD_PROFILE)"), signals).await?;
    }
    Ok(Some(name))
}

/// macOS asks for the project mount; Linux has only disks and states it.
async fn setup_mount(
    root: &Path,
    repository: bool,
    signals: &mut Signals,
) -> io::Result<Option<ProjectMount>> {
    if !cfg!(target_os = "macos") {
        // A Linux project is always a Git checkout.
        forward_diagnostics(
            "Files    disk  (the only kind on Linux; a new disk starts empty)",
            signals,
        )
        .await?;
        return Ok(Some(ProjectMount::default_kind()));
    }
    let share = if repository {
        "  share  the box edits this folder directly, including .git"
    } else {
        "  share  the box edits this folder directly"
    };
    for line in [
        format!(
            "Files for the box in {}:",
            terminal_text(&root.to_string_lossy())
        ),
        share.into(),
        "  disk   the box works on an isolated disk; a new disk starts empty".into(),
    ] {
        forward_diagnostics(&line, signals).await?;
    }
    let Some(answer) = setup_answer("Choose [share/disk] (share)".into(), signals).await? else {
        return Ok(None);
    };
    match answer.to_ascii_lowercase().as_str() {
        "" | "share" => Ok(Some(ProjectMount::Share)),
        "disk" => Ok(Some(ProjectMount::Disk)),
        _ => Err(io::Error::other(format!(
            "unknown files choice \"{}\"; answer share or disk",
            terminal_text(&answer)
        ))),
    }
}

pub(super) fn missing_image(
    result: &io::Result<Option<Lease>>,
) -> Option<&launch::MissingManagedImage> {
    result.as_ref().err()?.get_ref()?.downcast_ref()
}

pub(super) async fn run_setup_build(cwd: &Path, signals: &mut Signals) -> io::Result<()> {
    use crate::core::process::AsyncCommandGuard;
    use nix::sys::signal::{Signal, killpg};
    use nix::unistd::Pid;
    let mut command = tokio::process::Command::new(std::env::current_exe()?);
    command
        .arg("build")
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    command.as_std_mut().process_group(0);
    let mut child = command.kill_on_drop(true).spawn_guarded()?;
    let group = Pid::from_raw(child.id().expect("just spawned") as i32);
    // The build's group is in the background, where `stty tostop` would stop
    // its terminal writes. This foreground client writes them instead.
    let mut relay = tokio::spawn(relay_output(child.stderr.take().expect("piped stderr")));
    let status = tokio::select! {
        biased;
        _ = signals.recv() => {
            // TERM lets the Linux builder retire its VM on cancellation.
            let _ = killpg(group, Signal::SIGTERM);
            child.wait().await?;
            relay.abort();
            return Err(io::ErrorKind::Interrupted.into());
        }
        status = child.wait() => status?,
    };
    tokio::select! {
        biased;
        _ = signals.recv() => {
            relay.abort();
            return Err(io::ErrorKind::Interrupted.into());
        }
        relayed = &mut relay => relayed
            .map_err(|_| io::Error::other("build output relay failed"))?
            .map_err(|error| io::Error::other(format!("build output relay failed: {error}")))?,
    }
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(
            "the build failed; the project box did not start",
        ))
    }
}

async fn relay_output(mut source: tokio::process::ChildStderr) -> io::Result<()> {
    use tokio::io::{AsyncReadExt, Interest, unix::AsyncFd};
    let relay = crate::core::process::StdioRelay::new(2, false)?;
    // SAFETY: the relay owns its pipe endpoint until `into_inner`.
    let mut sink = unsafe { AsyncFd::register_with_interest(relay, Interest::WRITABLE) }?;
    let mut bytes = [0; 8192];
    loop {
        let count = source.read(&mut bytes).await?;
        if count == 0 {
            break;
        }
        let mut rest = &bytes[..count];
        while !rest.is_empty() {
            let written = sink
                .async_io_mut(Interest::WRITABLE, |relay| io::Write::write(relay, rest))
                .await?;
            if written == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
            rest = &rest[written..];
        }
    }
    let mut relay = sink.into_inner();
    relay.close();
    while !relay.finished()? {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    Ok(())
}
