//! Firecracker on Linux: one VM per box, its VMM in the jail `box up`
//! builds. Completed image roots come from the isolated image service.

pub mod jail;
pub mod preflight;
pub(crate) mod vm;

use std::io;
use std::process::ExitStatus;

pub use vm::{Prepared, Proxy, Vm, prepare, proxy};

use crate::core::ownership;
use crate::core::runtime::{Runtime, output, running};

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

    // An orphan is not our child to reap. A VMM killed with its owner keeps
    // its image locks until the kernel has torn down its guest memory.
    fn down(&self, name: &str) -> io::Result<()> {
        match ownership::record(name)? {
            Some(record) if running(&record)? == Some(true) => {
                Err(io::Error::other("a VMM still holds the box's images"))
            }
            _ => Ok(()),
        }
    }

    // `root_owner` gives the new disk's root to the box user.
    fn create_disk(&self, name: &str, bytes: u64) -> io::Result<()> {
        super::create_disk_image(name, bytes, |path| {
            let mkfs = preflight::mkfs_ext4()?;
            let mut argv = vec![mkfs.to_string_lossy().into_owned()];
            argv.extend(super::disk_mkfs_options());
            argv.push(path.to_string_lossy().into_owned());
            output(&argv.iter().map(String::as_str).collect::<Vec<_>>()).map(drop)
        })
    }

    fn describe(&self) -> &'static str {
        "Firecracker (one VM per box, pinned guest kernel)"
    }

    fn version(&self) -> io::Result<String> {
        Ok(crate::core::artifacts::vmm_version().to_owned())
    }
}

/// A VMM's exit code, or `128+n` for signal `n`, as the exit status a
/// runtime client would report: `exited` names 137 for a SIGKILLed VMM.
fn exit_status(code: i32) -> ExitStatus {
    std::os::unix::process::ExitStatusExt::from_raw((code & 0xff) << 8)
}
