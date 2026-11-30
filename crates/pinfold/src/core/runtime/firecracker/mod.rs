//! Firecracker on Linux: one VM per box, its VMM in the jail `box up`
//! builds. Completed image roots come from the isolated image service.

pub mod jail;
pub mod preflight;
pub(crate) mod vm;

use std::io;

pub use vm::{Prepared, Proxy, Vm, prepare, proxy};

use crate::core::ownership;
use crate::core::runtime::{Runtime, running};

/// Firecracker, run by pinfold itself.
pub struct Firecracker;

impl Runtime for Firecracker {
    fn preflight(&self) -> io::Result<()> {
        let missing = preflight::host_requirements();
        if !missing.is_empty() {
            return Err(io::Error::other(missing.join("; ")));
        }
        Ok(())
    }

    // An orphan is not our child to reap. Confirm its VMM ended before
    // removing the files it could still use. A VMM killed with its owner
    // keeps its image locks until the kernel has torn down its guest memory,
    // which can take a moment after the owner is gone. One 5 s budget,
    // started by the first wait, covers every orphan this process meets, so
    // a maintenance sweep adds at most that much to a command.
    fn down(&self, name: &str) -> io::Result<()> {
        static BUDGET: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
        let Some(record) = ownership::record(name)? else {
            return Ok(());
        };
        let mut waited = false;
        while running(&record)? == Some(true) {
            waited = true;
            let deadline = *BUDGET
                .get_or_init(|| std::time::Instant::now() + std::time::Duration::from_secs(5));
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

    fn describe(&self) -> &'static str {
        "Firecracker (one VM per box, pinned guest kernel)"
    }

    fn version(&self) -> io::Result<String> {
        Ok(crate::core::artifacts::vmm_version().to_owned())
    }
}
