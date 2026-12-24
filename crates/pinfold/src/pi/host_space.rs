//! Warn before the Mac volume holding the disks fills up.

use std::io;
use std::process::Stdio;
use std::time::Duration;

use tokio::process::Command;
use tokio::time::{sleep, timeout};

use crate::cli::human_size;
use crate::core::process::AsyncCommandGuard;

const LOW: u64 = 10 << 30;

const NOTIFY: &str = "on run argv
display notification (item 1 of argv) with title (item 2 of argv)
end run";

fn free() -> io::Result<u64> {
    let volume = nix::sys::statfs::statfs(&crate::dirs::state_dir()?)?;
    Ok(volume.blocks_available() * u64::from(volume.block_size()))
}

fn low(free: u64) -> Option<String> {
    (free < LOW).then(|| {
        format!(
            "Only {} is free on the Mac volume holding box disks. At zero, boxes lose writes. Stopping a box returns the space of its deleted files.",
            human_size(free)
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
async fn notify(text: &str, title: &str) {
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
