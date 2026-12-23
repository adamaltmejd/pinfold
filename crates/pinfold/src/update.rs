//! The daily release check and its notice.

use std::fs::{self, File};
use std::io::{self, IsTerminal, Read, Seek, Write};
use std::path::Path;
use std::time::Duration;

use nix::fcntl::{Flock, FlockArg};
use serde::{Deserialize, Serialize};

use crate::{core, dirs};

const REPOSITORY: &str = "https://api.github.com/repos/adamaltmejd/pinfold";
const DAY: u64 = 24 * 60 * 60;
const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Deserialize)]
struct Release {
    tag_name: String,
}

#[derive(Default, Deserialize, Serialize)]
struct Check {
    checked_at: u64,
    profile: String,
}

fn version(value: &str) -> io::Result<[u64; 3]> {
    let parts = value
        .split('.')
        .map(str::parse::<u64>)
        .collect::<Result<Vec<_>, _>>();
    parts
        .ok()
        .and_then(|parts| parts.try_into().ok())
        .ok_or_else(|| io::Error::other(format!("invalid stable release version: {value}")))
}

fn latest() -> io::Result<String> {
    let bytes = core::download::bytes(
        &format!("{REPOSITORY}/releases/latest"),
        Duration::from_secs(1),
        1024 * 1024,
    )?;
    let release: Release = serde_json::from_slice(&bytes)?;
    let value = release
        .tag_name
        .strip_prefix('v')
        .ok_or_else(|| io::Error::other("release tag must start with v"))?;
    Ok(value.to_string())
}

fn development(path: &Path) -> bool {
    path.components().any(|part| part.as_os_str() == "target")
        && path
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|name| name == "debug" || name == "release")
}

/// Checks are bounded, silent on failure, and confined to interactive launches.
pub fn notice() {
    if std::env::var_os("PINFOLD_NO_UPDATE_CHECK").as_deref() == Some("1".as_ref())
        || !io::stdin().is_terminal()
        || !io::stdout().is_terminal()
        || !io::stderr().is_terminal()
    {
        return;
    }
    let _ = notice_due();
}

fn notice_due() -> io::Result<()> {
    if development(&std::env::current_exe()?) {
        return Ok(());
    }
    let cache = dirs::cache_dir()?;
    fs::create_dir_all(&cache)?;
    let file = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(cache.join("update-check"))?;
    let Ok(mut file) = Flock::lock(file, FlockArg::LockExclusiveNonblock) else {
        return Ok(());
    };
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let mut previous: Check = serde_json::from_slice(&bytes).unwrap_or_default();
    let profile = core::profile::builtin_hash()?;
    let profile_changed = !previous.profile.is_empty() && previous.profile != profile;
    let now = core::now();
    let due = now.saturating_sub(previous.checked_at) >= DAY;
    if previous.profile == profile && !due {
        return Ok(());
    }
    previous.profile = profile;
    if due {
        previous.checked_at = now;
    }
    // Claim the day before the request, including when offline.
    file.rewind()?;
    file.set_len(0)?;
    file.write_all(&serde_json::to_vec(&previous)?)?;
    if profile_changed {
        eprintln!(
            "pinfold: bundled-profiles-changed: bundled profiles updated. Your saved settings were kept."
        );
    }
    if !due {
        return Ok(());
    }
    let release = latest()?;
    if version(&release)? > version(VERSION)? {
        eprintln!(
            "pinfold {release} is available (installed: {VERSION}). Run `brew upgrade pinfold`."
        );
    }
    Ok(())
}
