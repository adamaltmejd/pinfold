//! The free space of the Mac volume holding the disks: the user is warned
//! before it runs out, and boxes pause before it does (Low host space).

use std::io;
use std::process::Stdio;
use std::time::Duration;

use tokio::process::Command;
use tokio::time::{sleep, timeout};

use crate::core::human_size;
use crate::core::process::AsyncCommandGuard;

const LOW: u64 = 10 << 30;
/// A box pauses below this. It must cover what guests can write before the
/// pause takes hold, up to 2 GiB measured, and then the dirty page cache a
/// stop writes out, up to a fifth of a box's memory.
pub(crate) const PAUSE: u64 = 5 << 30;
/// A paused box resumes here, so space hovering at `PAUSE` does not flap.
pub(crate) const RESUME: u64 = PAUSE / 2 * 3;

const NOTIFY: &str = "on run argv
display notification (item 1 of argv) with title (item 2 of argv)
end run";

pub(crate) fn free() -> io::Result<u64> {
    let volume = nix::sys::statfs::statfs(&crate::dirs::state_dir()?)?;
    Ok(volume.blocks_available() * u64::from(volume.block_size()))
}

const FREEING: &str =
    "Files deleted in a running box free their space, and stopping a box frees its /tmp.";

/// Why a box waits.
pub(crate) fn paused() -> String {
    let left = free().map_or_else(|_| "too little".into(), human_size);
    format!(
        "The box is paused to protect its writes: {left} is free on the Mac volume holding box disks, and it resumes at {}. {FREEING}",
        human_size(RESUME)
    )
}

/// VZ refused the pause.
pub(crate) fn unpaused(error: &str) -> String {
    format!(
        "The box could not be paused ({error}), and the Mac volume holding box disks is nearly full: at zero, boxes lose writes. {FREEING}"
    )
}

fn low(free: u64) -> Option<String> {
    (free < LOW).then(|| {
        format!(
            "Only {} is free on the Mac volume holding box disks. Boxes pause below {} until {} is free. {FREEING}",
            human_size(free),
            human_size(PAUSE),
            human_size(RESUME)
        )
    })
}

/// The low-space warning, if it applies now. An unreadable volume gives none.
pub(crate) fn warning() -> Option<String> {
    free().ok().and_then(low)
}

/// Notify once each time free space falls below `LOW`. It must first recover
/// to half as much again, so space hovering at the limit does not repeat it.
pub(crate) async fn watch(project: String) {
    let mut notified = false;
    loop {
        if let Ok(free) = free() {
            if free > LOW / 2 * 3 {
                notified = false;
            } else if !notified && let Some(text) = low(free) {
                notified = true;
                notify(&text, &format!("pinfold: disk space low for {project}")).await;
            }
        }
        sleep(Duration::from_secs(30)).await;
    }
}

/// Best effort: the user may have notifications off, and nothing depends on one.
pub(crate) async fn notify(text: &str, title: &str) {
    let Ok(mut child) = Command::new("/usr/bin/osascript")
        .args(["-e", NOTIFY, text, title])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn_guarded()
    else {
        return;
    };
    if timeout(Duration::from_secs(10), child.wait())
        .await
        .is_err()
    {
        let _ = child.kill().await;
    }
}
