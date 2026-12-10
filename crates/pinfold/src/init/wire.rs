//! Typed host↔guest wire codecs for `BOOT` and `FORMAT` frames, shared
//! between the host CLI and `pinfold-init`.

use std::ffi::{OsStr, OsString};
use std::io;
use std::os::unix::ffi::OsStrExt;
#[cfg(target_os = "linux")]
use std::os::unix::ffi::OsStringExt;
#[cfg(target_os = "linux")]
use std::path::Component;
use std::path::{Path, PathBuf};

/// Append a length-prefixed byte slice (`u32` big-endian length + bytes).
#[allow(dead_code)]
pub(crate) fn put(payload: &mut Vec<u8>, bytes: &[u8]) {
    payload.extend((bytes.len() as u32).to_be_bytes());
    payload.extend(bytes);
}

/// A frame payload's fields, read in order.
#[allow(dead_code)]
pub(crate) struct Fields<'a>(pub(crate) &'a [u8]);

#[allow(dead_code)]
impl<'a> Fields<'a> {
    pub(crate) fn take(&mut self, count: usize) -> io::Result<&'a [u8]> {
        if self.0.len() < count {
            return Err(io::Error::other("a frame ended early"));
        }
        let (head, rest) = self.0.split_at(count);
        self.0 = rest;
        Ok(head)
    }

    pub(crate) fn u8(&mut self) -> io::Result<u8> {
        Ok(self.take(1)?[0])
    }

    pub(crate) fn u32(&mut self) -> io::Result<u32> {
        Ok(u32::from_be_bytes(self.take(4)?.try_into().unwrap()))
    }

    pub(crate) fn bytes(&mut self) -> io::Result<&'a [u8]> {
        let length = self.u32()? as usize;
        self.take(length)
    }

    pub(crate) fn os(&mut self) -> io::Result<OsString> {
        Ok(OsStr::from_bytes(self.bytes()?).to_os_string())
    }

    pub(crate) fn end(self) -> io::Result<()> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(io::Error::other("a frame has trailing bytes"))
        }
    }
}

/// One attachment entry in a `BOOT` frame.
#[allow(dead_code)]
pub(crate) struct BootAttachment {
    /// Host side: block device name (`vdb`) or virtio-fs tag (`m0`).
    /// Guest side after decode: `/dev/<name>` or virtio-fs tag.
    pub(crate) device: String,
    pub(crate) virtiofs: bool,
    pub(crate) guest: PathBuf,
    pub(crate) writable: bool,
    pub(crate) fresh: bool,
    pub(crate) deferred: bool,
}

/// The `BOOT` frame's decoded payload (guest side).
#[cfg(target_os = "linux")]
pub(crate) struct BootRequest {
    pub(crate) uid: u32,
    pub(crate) gid: u32,
    pub(crate) relay: bool,
    pub(crate) root: String,
    pub(crate) tmp: Option<String>,
    pub(crate) attachments: Vec<BootAttachment>,
    pub(crate) fills: Vec<(PathBuf, bool)>,
    pub(crate) directories: Vec<(PathBuf, PathBuf)>,
    pub(crate) trust: Vec<u8>,
}

/// Encode a `BOOT` frame payload on the host.
#[allow(dead_code, clippy::too_many_arguments)]
pub(crate) fn encode_boot(
    owner: (u32, u32),
    relay: bool,
    root: &str,
    tmp: &str,
    attachments: &[(String, &Path, bool, bool, bool, bool)],
    fills: &[(PathBuf, bool)],
    directories: &[(&Path, &Path)],
    trust: &[u8],
) -> Vec<u8> {
    let mut payload = Vec::new();
    payload.extend(owner.0.to_be_bytes());
    payload.extend(owner.1.to_be_bytes());
    payload.push(u8::from(relay));
    put(&mut payload, root.as_bytes());
    put(&mut payload, tmp.as_bytes());
    payload.extend((attachments.len() as u32).to_be_bytes());
    for (source, guest, writable, fresh, deferred, virtiofs) in attachments {
        put(&mut payload, source.as_bytes());
        put(&mut payload, guest.as_os_str().as_bytes());
        payload.push(u8::from(*writable));
        payload.push(u8::from(*fresh));
        payload.push(u8::from(*deferred));
        payload.push(u8::from(*virtiofs));
    }
    payload.extend((fills.len() as u32).to_be_bytes());
    for (guest, missing) in fills {
        put(&mut payload, guest.as_os_str().as_bytes());
        payload.push(u8::from(*missing));
    }
    payload.extend((directories.len() as u32).to_be_bytes());
    for (disk, relative) in directories {
        put(&mut payload, disk.as_os_str().as_bytes());
        put(&mut payload, relative.as_os_str().as_bytes());
    }
    put(&mut payload, trust);
    payload
}

#[cfg(target_os = "linux")]
impl BootRequest {
    pub(crate) fn decode(payload: &[u8]) -> io::Result<Self> {
        let mut fields = Fields(payload);
        let uid = fields.u32()?;
        let gid = fields.u32()?;
        let relay = fields.u8()? != 0;
        let root = device(fields.bytes()?)?;
        let tmp = match fields.bytes()? {
            [] => None,
            name => Some(device(name)?),
        };
        let mut attachments = Vec::new();
        for _ in 0..fields.u32()? {
            let source = fields.bytes()?.to_vec();
            let guest = guest_path(&mut fields)?;
            let (writable, fresh, deferred) =
                (fields.u8()? != 0, fields.u8()? != 0, fields.u8()? != 0);
            let virtiofs = fields.u8()? != 0;
            attachments.push(BootAttachment {
                device: if virtiofs {
                    tag(&source)?
                } else {
                    device(&source)?
                },
                virtiofs,
                guest,
                writable,
                fresh,
                deferred,
            });
        }
        let mut fills = Vec::new();
        for _ in 0..fields.u32()? {
            fills.push((guest_path(&mut fields)?, fields.u8()? != 0));
        }
        // The host checked this layout before it built the request.
        let mut directories = Vec::new();
        for _ in 0..fields.u32()? {
            let disk = guest_path(&mut fields)?;
            let relative = PathBuf::from(OsString::from_vec(fields.bytes()?.to_vec()));
            directories.push((disk, relative));
        }
        let trust = fields.bytes()?.to_vec();
        fields.end()?;
        attachments.sort_by_key(|attachment| attachment.guest.components().count());
        Ok(Self {
            uid,
            gid,
            relay,
            root,
            tmp,
            attachments,
            fills,
            directories,
            trust,
        })
    }
}

/// The `FORMAT` frame's decoded payload (guest side).
#[cfg(target_os = "linux")]
pub(crate) struct FormatRequest {
    pub(crate) device: String,
    pub(crate) options: Vec<OsString>,
    pub(crate) input: bool,
}

/// Encode a `FORMAT` frame payload on the host.
#[allow(dead_code)]
pub(crate) fn encode_format<'a>(
    device: &str,
    options: impl IntoIterator<Item = &'a str>,
    input: bool,
) -> Vec<u8> {
    let options: Vec<&str> = options.into_iter().collect();
    let mut payload = Vec::new();
    put(&mut payload, device.as_bytes());
    payload.extend((options.len() as u32).to_be_bytes());
    for option in options {
        put(&mut payload, option.as_bytes());
    }
    payload.push(u8::from(input));
    payload
}

#[cfg(target_os = "linux")]
impl FormatRequest {
    pub(crate) fn decode(payload: &[u8]) -> io::Result<Self> {
        let mut fields = Fields(payload);
        let device = device(fields.bytes()?)?;
        let mut options = Vec::new();
        for _ in 0..fields.u32()? {
            options.push(fields.os()?);
        }
        let input = fields.u8()? != 0;
        fields.end()?;
        Ok(Self {
            device,
            options,
            input,
        })
    }
}

#[cfg(target_os = "linux")]
fn device(name: &[u8]) -> io::Result<String> {
    let name = String::from_utf8(name.to_vec())
        .ok()
        .filter(|name| !name.is_empty() && name.bytes().all(|byte| byte.is_ascii_lowercase()))
        .ok_or_else(|| io::Error::other("a device name is not a block device's"))?;
    Ok(format!("/dev/{name}"))
}

#[cfg(target_os = "linux")]
fn tag(name: &[u8]) -> io::Result<String> {
    String::from_utf8(name.to_vec())
        .ok()
        .filter(|name| !name.is_empty() && name.bytes().all(|byte| byte.is_ascii_alphanumeric()))
        .ok_or_else(|| io::Error::other("a virtio-fs tag is not alphanumeric"))
}

/// A plain absolute path below `/`, as `mount_at` walks it. The host's
/// plan already refuses the kernel's and hidden paths.
#[cfg(target_os = "linux")]
fn guest_path(fields: &mut Fields) -> io::Result<PathBuf> {
    let path = PathBuf::from(OsString::from_vec(fields.bytes()?.to_vec()));
    let mut components = path.components();
    if components.next() != Some(Component::RootDir)
        || path.components().count() < 2
        || !components.all(|component| matches!(component, Component::Normal(_)))
    {
        return Err(io::Error::other(format!(
            "guest path {} must be plain, absolute and below /",
            path.display()
        )));
    }
    Ok(path)
}
