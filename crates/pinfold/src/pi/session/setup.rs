//! First-run interactive project setup and the offered image build.

use std::fs;
use std::io::{self, IsTerminal, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::process::Stdio;

use nix::libc;

use super::{Lease, forward_diagnostics};
use crate::core::r#box::Signals;
use crate::formatting::terminal_text;
use crate::pi::launch;

/// Whether to prompt. Prompts read lines; a noncanonical terminal is treated
/// as redirected.
pub(crate) fn interactive() -> bool {
    use nix::sys::termios::{LocalFlags, tcgetattr};
    io::stdin().is_terminal()
        && io::stdout().is_terminal()
        && io::stderr().is_terminal()
        && tcgetattr(io::stdin())
            .is_ok_and(|settings| settings.local_flags.contains(LocalFlags::ICANON))
}

/// `rm`'s question. Only an explicit yes agrees.
pub(crate) fn confirm_removal(project: &str) -> io::Result<bool> {
    let executor = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    executor.block_on(async {
        let question = format!("Delete all of this for {project}? This cannot be undone. [y/N]");
        let answer = setup_answer(question, &mut Signals::with_hangup()?).await?;
        Ok(answer.is_some_and(|answer| agrees(&answer)))
    })
}

fn agrees(answer: &str) -> bool {
    answer.eq_ignore_ascii_case("y") || answer.eq_ignore_ascii_case("yes")
}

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
        .is_some_and(|answer| answer.is_empty() || agrees(&answer)))
}

/// First-run setup for `-- CMD` (`command`) and `start` (`None`): each saved
/// setting in turn, then what the file will hold. `repository` is
/// discovery's marker check; setup runs no host Git. `None` when the user
/// declines or closes the terminal.
pub(super) async fn confirm_first_run(
    project: &str,
    command: Option<&str>,
    signals: &mut Signals,
) -> io::Result<Option<String>> {
    forward_diagnostics("Welcome to the fold.", signals).await?;
    let Some(profile) = setup_profile(signals).await? else {
        return Ok(None);
    };
    let (path, lines) = crate::pi::config::setup_summary(project, &profile)?;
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
    Ok(confirm_setup(question, signals).await?.then_some(profile))
}

async fn setup_profile(signals: &mut Signals) -> io::Result<Option<String>> {
    let name = match setup_answer(
        "Choose a profile (default, base, or a saved profile) [default]".into(),
        signals,
    )
    .await?
    {
        None => return Ok(None),
        Some(name) if name.is_empty() => crate::pi::config::DEFAULT_PROFILE.into(),
        Some(name) => name,
    };
    crate::core::profile::Profile::load(&name)?;
    Ok(Some(name))
}

pub(super) fn missing_image(
    result: &io::Result<Option<Lease>>,
) -> Option<&launch::MissingManagedImage> {
    result.as_ref().err()?.get_ref()?.downcast_ref()
}

pub(super) async fn run_setup_build(project: &str, signals: &mut Signals) -> io::Result<()> {
    use crate::core::process::AsyncCommandGuard;
    use nix::sys::signal::{Signal, kill};
    let mut command = tokio::process::Command::new(std::env::current_exe()?);
    command
        .args(["build", project])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .kill_on_drop(true);
    // A closing terminal hangs up the build too, which would end it before it
    // cleans up. This client passes its own hangup on as TERM instead.
    // SAFETY: signal(2) is async-signal-safe.
    unsafe {
        command.pre_exec(|| {
            libc::signal(libc::SIGHUP, libc::SIG_IGN);
            Ok(())
        });
    }
    let mut child = command.spawn_guarded()?;
    let build = nix::unistd::Pid::from_raw(child.id().expect("just spawned") as i32);
    let status = tokio::select! {
        biased;
        _ = signals.recv() => {
            // Ctrl-C reaches the build too, but a `kill` may name only this
            // client. TERM lets the build retire its VM.
            let _ = kill(build, Signal::SIGTERM);
            child.wait().await?;
            return Err(io::ErrorKind::Interrupted.into());
        }
        status = child.wait() => status?,
    };
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(
            "the build failed; the project box did not start",
        ))
    }
}
