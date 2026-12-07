//! A box's boot, on both VMMs: the drives in device order, the BOOT
//! request PID 1 reads (`init/firecracker.rs`), and the host's side of the
//! boot connection.

use std::ffi::{OsStr, OsString};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use super::exec_transport::put;
use super::vsock::{self, Dial};
use crate::core::disk::{self, Directory, Fill, Seeding};
use crate::core::pipe::Bounded;
use crate::core::plan::{Env, MountKind, Plan, Values};
use crate::core::proxy::{NO_PROXY, PROXY_URL};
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

/// The box's block images after its root, in device order: its disks, the
/// mounts' images, then the `/tmp` image; and its virtio-fs devices. Each
/// but `/tmp` is an attachment.
pub(crate) struct Drives {
    /// Each image and whether the VM writes it.
    pub images: Vec<(PathBuf, bool)>,
    /// Each virtio-fs device's tag, host directory and whether the VM
    /// writes it. Firecracker has none.
    #[cfg_attr(target_os = "linux", expect(dead_code))]
    pub directories: Vec<(String, PathBuf, bool)>,
    root: usize,
    attachments: Vec<Attachment>,
}

pub(crate) struct Attachment {
    /// A block device's name, or a virtio-fs tag.
    pub source: String,
    pub virtiofs: bool,
    pub guest: PathBuf,
    pub writable: bool,
    /// A managed disk not yet filled.
    pub fresh: bool,
    /// A generated mount, attached after the fills.
    pub deferred: bool,
}

/// The BOOT request PID 1 parses (`init/firecracker.rs`). The default is
/// a job VM's: root's ids, a tmpfs `/tmp`, nothing attached or filled,
/// and no box CA.
#[derive(Default)]
pub(crate) struct Request<'a> {
    /// The workload's uid and gid.
    pub owner: (u32, u32),
    pub relay: bool,
    pub root: &'a str,
    /// The `/tmp` image's device; empty for a tmpfs.
    pub tmp: &'a str,
    pub attachments: &'a [Attachment],
    /// Each filled guest path, and whether it is the seeding's.
    pub filled: &'a [(PathBuf, bool)],
    pub directories: &'a [Directory],
    /// The box CA's PEM; empty for none.
    pub trust: &'a [u8],
}

impl Request<'_> {
    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut request = Vec::new();
        request.extend(self.owner.0.to_be_bytes());
        request.extend(self.owner.1.to_be_bytes());
        request.push(u8::from(self.relay));
        put(&mut request, self.root.as_bytes());
        put(&mut request, self.tmp.as_bytes());
        request.extend((self.attachments.len() as u32).to_be_bytes());
        for attachment in self.attachments {
            put(&mut request, attachment.source.as_bytes());
            put(&mut request, attachment.guest.as_os_str().as_bytes());
            request.push(u8::from(attachment.writable));
            request.push(u8::from(attachment.fresh));
            request.push(u8::from(attachment.deferred));
            request.push(u8::from(attachment.virtiofs));
        }
        request.extend((self.filled.len() as u32).to_be_bytes());
        for (guest, seeding) in self.filled {
            put(&mut request, guest.as_os_str().as_bytes());
            request.push(u8::from(*seeding));
        }
        request.extend((self.directories.len() as u32).to_be_bytes());
        for directory in self.directories {
            put(&mut request, directory.disk.as_os_str().as_bytes());
            put(&mut request, directory.relative.as_os_str().as_bytes());
        }
        put(&mut request, self.trust);
        request
    }
}

impl Drives {
    /// `mount_images` holds a read-only ext4 image of each mount, in the
    /// plan's order (Firecracker); without it each mount's host directory
    /// is a virtio-fs device (VZ).
    pub(crate) fn new(
        plan: &Plan,
        mount_images: Option<&[PathBuf]>,
        generated: &[PathBuf],
        tmp: &Path,
        root: usize,
    ) -> io::Result<Drives> {
        let mut images = Vec::new();
        let mut directories = Vec::new();
        let mut attachments = Vec::new();
        for disk in &plan.disks {
            let source = device(root + 1 + images.len());
            images.push((super::disk_path(&disk.name)?, !disk.readonly));
            attachments.push(Attachment {
                source,
                virtiofs: false,
                guest: crate::core::plan::guest_path(&disk.guest),
                writable: !disk.readonly,
                fresh: !disk.readonly && disk::unfilled(&disk.name)?,
                deferred: false,
            });
        }
        for (index, mount) in plan.mounts.iter().enumerate() {
            let writable = mount.kind == MountKind::Share;
            let (source, virtiofs) = match mount_images {
                Some(mount_images) => {
                    let source = device(root + 1 + images.len());
                    images.push((mount_images[index].clone(), false));
                    (source, false)
                }
                None => {
                    let tag = format!("m{index}");
                    directories.push((tag.clone(), mount.host.clone(), writable));
                    (tag, true)
                }
            };
            let guest = crate::core::plan::guest_path(&mount.guest);
            attachments.push(Attachment {
                source,
                virtiofs,
                deferred: generated.contains(&guest),
                guest,
                writable,
                fresh: false,
            });
        }
        images.push((tmp.to_path_buf(), true));
        Ok(Drives {
            images,
            directories,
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
        image_env: Vec<(String, String)>,
        relay: bool,
        drives: &Drives,
        fills: &[Fill],
        seeding: Option<&Seeding>,
        directories: &[Directory],
    ) -> io::Result<Boot> {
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
        let request = Request {
            owner: (
                nix::unistd::getuid().as_raw(),
                nix::unistd::getgid().as_raw(),
            ),
            relay,
            root: &device(drives.root),
            tmp: &device(drives.root + drives.images.len()),
            attachments: &drives.attachments,
            filled: &filled,
            directories,
            trust: plan.trust.as_deref().unwrap_or_default().as_bytes(),
        };
        Ok(Boot {
            request: request.encode(),
            fills,
            seeding: seeding.cloned(),
            env: env(plan, values, image_env)?,
        })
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
        let mut transport = Bounded {
            stream: &stream,
            deadline: None,
            cancel: Some(cancel),
            operation: "box boot",
        };
        let sent = (|| {
            write_frame(&mut transport, BOOT, &self.request)?;
            for fill in &self.fills {
                disk::send(&fill.from, &fill.entries, &mut transport)?;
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

/// The box's environment: the image's `Env`, under the spec's (a `from`
/// entry's value from `values` under the entry's key), under the
/// always-applied variables. Each share's guest root is appended to the
/// box's Git configuration as an exact `safe.directory`: its top may show
/// 0:0 in the guest (Mounts).
fn env(
    plan: &Plan,
    values: &Values,
    image_env: Vec<(String, String)>,
) -> io::Result<Vec<(OsString, OsString)>> {
    let mut vars: std::collections::BTreeMap<OsString, OsString> = image_env
        .into_iter()
        .map(|(key, value)| (key.into(), value.into()))
        .collect();
    vars.entry("PATH".into())
        .or_insert_with(|| DEFAULT_PATH.into());
    vars.extend(plan.env.iter().filter_map(|(name, value)| {
        let value = match value {
            Env::Exact(value) => Some(OsString::from(value)),
            Env::Secret { .. } => values.get(&value.source()?.ok()?).map(OsString::from),
        };
        Some((name.into(), value?))
    }));
    // Node's fetch reads the proxy variables only with this set.
    vars.insert("NODE_USE_ENV_PROXY".into(), "1".into());
    if plan.egress.is_some() {
        vars.insert("HTTPS_PROXY".into(), PROXY_URL.into());
        vars.insert("http_proxy".into(), PROXY_URL.into());
        for name in ["NO_PROXY", "no_proxy"] {
            vars.insert(name.into(), NO_PROXY.into());
        }
    }
    let shares: Vec<_> = plan
        .mounts
        .iter()
        .filter(|mount| mount.kind == MountKind::Share)
        .collect();
    if !shares.is_empty() {
        let mut count = match vars.get(OsStr::new("GIT_CONFIG_COUNT")) {
            None => 0usize,
            Some(value) => value
                .to_str()
                .and_then(|value| value.parse().ok())
                .ok_or_else(|| {
                    io::Error::other("GIT_CONFIG_COUNT must be a nonnegative integer")
                })?,
        };
        for mount in shares {
            vars.insert(
                format!("GIT_CONFIG_KEY_{count}").into(),
                "safe.directory".into(),
            );
            vars.insert(
                format!("GIT_CONFIG_VALUE_{count}").into(),
                crate::core::plan::guest_path(&mount.guest).into_os_string(),
            );
            count = count
                .checked_add(1)
                .ok_or_else(|| io::Error::other("GIT_CONFIG_COUNT is too large"))?;
        }
        vars.insert("GIT_CONFIG_COUNT".into(), count.to_string().into());
    }
    Ok(vars.into_iter().collect())
}
