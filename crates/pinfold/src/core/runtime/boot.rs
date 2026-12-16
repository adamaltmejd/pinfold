//! A box's boot: the drives in device order, the BOOT request PID 1 reads
//! (`init/wire.rs`), and the host's side of the boot connection.

use std::ffi::{OsStr, OsString};
use std::io;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use super::vsock;
use super::vz::Connector;
use crate::core::disk::{self, Directory, Fill, Seeding};
use crate::core::pipe::Bounded;
use crate::core::plan::{Env, MountKind, Plan, Values};
use crate::core::proxy::{NO_PROXY, PROXY_URL};
use crate::formatting::terminal_text;
use crate::init::exec_wire::{FAILED, read_frame, write_frame};
use crate::init::{BOOT, READY, wire};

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

/// The box's block images after its root (`vda`), in device order: its
/// disks, then the `/tmp` image; and its virtio-fs devices. Each but
/// `/tmp` is an attachment.
pub(crate) struct Drives {
    /// Each image and whether the VM writes it.
    pub images: Vec<(PathBuf, bool)>,
    /// Each virtio-fs device's tag, host directory and whether the VM
    /// writes it.
    pub directories: Vec<(String, PathBuf, bool)>,
    attachments: Vec<Attachment>,
}

pub(crate) use wire::{AttachmentKind, BootAttachment as Attachment, BootFrame};

impl Drives {
    /// Each mount's host directory is attached as a virtio-fs device.
    pub(crate) fn new(plan: &Plan, generated: &[PathBuf], tmp: &Path) -> io::Result<Drives> {
        let mut images = Vec::new();
        let mut directories = Vec::new();
        let mut attachments = Vec::new();
        for disk in &plan.disks {
            let source = device(1 + images.len());
            images.push((super::disk_path(&disk.name)?, !disk.readonly));
            attachments.push(Attachment {
                device: source,
                kind: AttachmentKind::Xfs,
                guest: crate::core::plan::guest_path(&disk.guest),
                writable: !disk.readonly,
                deferred: false,
            });
        }
        for (index, mount) in plan.mounts.iter().enumerate() {
            let writable = mount.kind == MountKind::Share;
            let tag = format!("m{index}");
            directories.push((tag.clone(), mount.host.clone(), writable));
            let guest = crate::core::plan::guest_path(&mount.guest);
            attachments.push(Attachment {
                device: tag,
                kind: AttachmentKind::Virtiofs,
                deferred: generated.contains(&guest),
                guest,
                writable,
            });
        }
        images.push((tmp.to_path_buf(), true));
        Ok(Drives {
            images,
            directories,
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
        generated: &[PathBuf],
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
        let dir_pairs: Vec<_> = directories
            .iter()
            .map(|d| (d.disk.as_path(), d.relative.as_path()))
            .collect();
        let status = status_json(plan, generated)?;
        let request = BootFrame {
            owner: (
                nix::unistd::getuid().as_raw(),
                nix::unistd::getgid().as_raw(),
            ),
            relay,
            root: &device(0),
            tmp: &device(drives.images.len()),
            attachments: &drives.attachments,
            fills: &filled,
            directories: &dir_pairs,
            trust: plan.trust.as_deref().unwrap_or_default().as_bytes(),
            status: &status,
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
        guest: &Connector,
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

/// Guest-facing read-only status written to `/etc/pinfold/status.json`.
/// Carries only guest paths and hostnames, never credentials or host paths.
fn status_json(plan: &Plan, generated: &[PathBuf]) -> io::Result<Vec<u8>> {
    let mounts: Vec<_> = plan
        .mounts
        .iter()
        .filter_map(|mount| {
            let guest = crate::core::plan::guest_path(&mount.guest);
            if generated.contains(&guest) {
                return None;
            }
            let kind = match mount.kind {
                MountKind::Readonly => "readonly",
                MountKind::Share => "share",
            };
            Some(serde_json::json!({
                "path": guest.to_string_lossy(),
                "kind": kind,
            }))
        })
        .collect();
    let disks: Vec<_> = plan
        .disks
        .iter()
        .map(|disk| {
            let guest = crate::core::plan::guest_path(&disk.guest);
            serde_json::json!({
                "path": guest.to_string_lossy(),
                "readonly": disk.readonly,
            })
        })
        .collect();
    let egress = plan.egress.as_ref().map(|egress| {
        serde_json::json!({
            "allow": egress.allowed(),
            "routes": egress.routed_hosts().into_iter().collect::<Vec<_>>(),
        })
    });
    let mut bytes = serde_json::to_vec_pretty(&serde_json::json!({
        "box": plan.name,
        "project": plan.project_status,
        "mounts": mounts,
        "disks": disks,
        "egress": egress,
    }))
    .map_err(io::Error::other)?;
    bytes.push(b'\n');
    Ok(bytes)
}
