//! Firecracker on Linux: one VM per box, its VMM in the jail `box up`
//! builds. Completed image roots come from the isolated image service.

pub mod jail;
pub mod preflight;
pub(crate) mod vm;

use std::io;

pub use vm::{Prepared, Proxy, Vm, prepare, proxy};

use crate::core::ownership;
use crate::core::runtime::running;

/// Refuse a host the runtime cannot serve, before `up` or a build
/// creates any state.
pub fn preflight() -> io::Result<()> {
    let missing = preflight::host_requirements();
    if !missing.is_empty() {
        return Err(io::Error::other(missing.join("; ")));
    }
    Ok(())
}

/// Refuse while a VM of the claim `name` holds its images, after the
/// wait a dead owner's VM gets (Lifecycle): its claim is then not
/// retired.
pub fn down(name: &str) -> io::Result<()> {
    // An orphan is not our child to reap. Confirm its VMM ended before
    // removing the files it could still use. A VMM killed with its owner
    // keeps its image locks until the kernel has torn down its guest memory,
    // which can take a moment after the owner is gone. One 5 s budget,
    // started by the first wait, covers every orphan this process meets, so
    // a maintenance sweep adds at most that much to a command.
    static BUDGET: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    let Some(record) = ownership::record(name)? else {
        return Ok(());
    };
    let mut waited = false;
    while running(&record)? == Some(true) {
        waited = true;
        let deadline =
            *BUDGET.get_or_init(|| std::time::Instant::now() + std::time::Duration::from_secs(5));
        if crate::core::process::is_cancelled() || std::time::Instant::now() >= deadline {
            return Err(io::Error::other("the orphan VMM is still running"));
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    if waited && crate::core::process::is_cancelled() {
        return Err(io::Error::other("cancelled while the orphan VMM ended"));
    }
    Ok(())
}

/// The runtime's name and the isolation it gives each box, for `doctor`.
pub fn describe() -> &'static str {
    "Firecracker (one VM per box, pinned guest kernel)"
}

/// The box runtime's version.
pub fn version() -> io::Result<String> {
    Ok(crate::core::artifacts::vmm_version().to_owned())
}
