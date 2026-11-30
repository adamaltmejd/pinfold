//! A box's boot, on both VMMs: the drives in device order, the BOOT
//! request PID 1 reads (`init/firecracker.rs`), and the host's side of the
//! boot connection.

use std::ffi::OsString;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use super::exec_transport::{Cancellable, put};
use super::vsock::{self, Dial};
use crate::core::disk::{self, Directory, Fill, Seeding};
use crate::core::plan::{Plan, Values};
use crate::formatting::terminal_text;
use crate::init::exec_wire::{FAILED, read_frame, write_frame};
use crate::init::{BOOT, READY};

/// The VM size when the spec names none.
pub(crate) const DEFAULT_VCPUS: usize = 4;
const DEFAULT_MIB: u64 = 1024;
/// OCI runtimes' PATH for an image that sets none.
const DEFAULT_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// The VM's memory for a validated spec `memory`.
pub fn memory_mib(memory: Option<&str>) -> u64 {
    memory
        .and_then(crate::core::plan::memory_mib)
        .unwrap_or(DEFAULT_MIB)
}

/// The guest's name for the block device at `index`.
pub(crate) fn device(index: usize) -> String {
    format!("vd{}", char::from(b'a' + index as u8))
}

/// The box's writable and read-only images after its root, in device
/// order: its disks, the mounts' images, then the `/tmp` image. Each but
/// `/tmp` is an attachment, whose device follows the root's `root`.
pub(crate) struct Drives {
    /// Each image and whether the VM writes it.
    pub images: Vec<(PathBuf, bool)>,
    root: usize,
    attachments: Vec<(PathBuf, bool, bool, bool)>,
}

impl Drives {
    pub(crate) fn new(
        plan: &Plan,
        mounts: &[(PathBuf, PathBuf)],
        generated: &[PathBuf],
        tmp: &Path,
        root: usize,
    ) -> io::Result<Drives> {
        let mut images = Vec::new();
        let mut attachments = Vec::new();
        for disk in &plan.disks {
            images.push((super::disk_path(&disk.name)?, !disk.readonly));
            let fresh = !disk.readonly && disk::unfilled(&disk.name)?;
            attachments.push((
                crate::core::plan::guest_path(&disk.guest),
                !disk.readonly,
                fresh,
                false,
            ));
        }
        for (image, guest) in mounts {
            images.push((image.clone(), false));
            let guest = crate::core::plan::guest_path(guest);
            let deferred = generated.contains(&guest);
            attachments.push((guest, false, false, deferred));
        }
        images.push((tmp.to_path_buf(), true));
        Ok(Drives {
            images,
            root,
            attachments,
        })
    }
}

/// What the boot connection carries.
pub(crate) struct Boot {
    request: Vec<u8>,
    fills: Vec<Fill>,
    seeding: Option<Seeding>,
    env: Vec<(OsString, OsString)>,
}

impl Boot {
    /// `relay` for a box with a proxy; `image_env` the image's `Env`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        plan: &Plan,
        values: &Values,
        image_env: Vec<(OsString, OsString)>,
        relay: bool,
        drives: &Drives,
        fills: &[Fill],
        seeding: Option<&Seeding>,
        directories: &[Directory],
    ) -> Boot {
        let (uid, gid) = (nix::unistd::getuid(), nix::unistd::getgid());
        let mut request = Vec::new();
        request.extend(uid.as_raw().to_be_bytes());
        request.extend(gid.as_raw().to_be_bytes());
        request.push(u8::from(relay));
        put(&mut request, device(drives.root).as_bytes());
        put(
            &mut request,
            device(drives.root + drives.images.len()).as_bytes(),
        );
        request.extend((drives.attachments.len() as u32).to_be_bytes());
        for (index, (guest, writable, fresh, deferred)) in drives.attachments.iter().enumerate() {
            put(&mut request, device(drives.root + 1 + index).as_bytes());
            put(&mut request, guest.as_os_str().as_bytes());
            request.push(u8::from(*writable));
            request.push(u8::from(*fresh));
            request.push(u8::from(*deferred));
        }
        // Population precedes nested attachments, so its streams follow the
        // same stable parent-first order as the guest's mount traversal.
        let mut fills = fills.to_vec();
        for fill in &mut fills {
            fill.guest = crate::core::plan::guest_path(&fill.guest);
        }
        fills.sort_by_key(|fill| fill.guest.components().count());
        let filled = fills
            .iter()
            .map(|fill| (fill.guest.clone(), false))
            .chain(seeding.map(|seeding| (crate::core::plan::guest_path(&seeding.guest), true)));
        let filled: Vec<_> = filled.collect();
        request.extend((filled.len() as u32).to_be_bytes());
        for (guest, missing) in filled {
            put(&mut request, guest.as_os_str().as_bytes());
            request.push(u8::from(missing));
        }
        request.extend((directories.len() as u32).to_be_bytes());
        for directory in directories {
            put(&mut request, directory.disk.as_os_str().as_bytes());
            put(&mut request, directory.relative.as_os_str().as_bytes());
        }
        put(
            &mut request,
            plan.trust.as_deref().unwrap_or_default().as_bytes(),
        );
        Boot {
            request,
            fills,
            seeding: seeding.cloned(),
            env: env(plan, values, image_env),
        }
    }

    /// Answer the guest's boot connection: BOOT, the fills' streams, then
    /// READY or FAILED; then the box's environment over the exec port.
    pub(crate) fn run(
        self,
        stream: UnixStream,
        guest: &impl Dial,
        cancel: &AtomicBool,
    ) -> io::Result<()> {
        stream.set_nonblocking(true)?;
        let mut transport = Cancellable::startup(&stream, cancel);
        let sent = (|| {
            write_frame(&mut transport, BOOT, &self.request)?;
            for fill in &self.fills {
                disk::send(fill, &mut transport)?;
            }
            if let Some(seeding) = &self.seeding {
                disk::send_seeds(&seeding.relative, &seeding.seeds, &mut transport)?;
            }
            Ok::<_, io::Error>(())
        })();
        // A guest that failed early has stopped reading; its FAILED says why.
        let answer = read_frame(&mut transport);
        match answer {
            Ok((READY, _)) => sent?,
            Ok((FAILED, text)) => {
                return Err(io::Error::other(terminal_text(&String::from_utf8_lossy(
                    &text,
                ))));
            }
            Ok((kind, _)) => {
                return Err(io::Error::other(format!(
                    "the box answered boot with frame {kind}"
                )));
            }
            Err(error) => {
                sent?;
                return Err(io::Error::other(format!(
                    "box exited before ready: {error}"
                )));
            }
        }
        drop(stream);
        vsock::set_env(guest, &self.env, cancel)
    }
}

/// The box's environment: the image's `Env`, under the spec's, under the
/// always-applied variables.
fn env(
    plan: &Plan,
    values: &Values,
    image_env: Vec<(OsString, OsString)>,
) -> Vec<(OsString, OsString)> {
    let mut vars: std::collections::BTreeMap<OsString, OsString> = image_env.into_iter().collect();
    vars.entry("PATH".into())
        .or_insert_with(|| DEFAULT_PATH.into());
    vars.extend(
        super::guest_vars(plan, values)
            .into_iter()
            .map(|(name, value)| (name.into(), value)),
    );
    vars.into_iter().collect()
}
