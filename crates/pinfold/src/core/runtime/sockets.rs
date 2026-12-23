//! Sockets in the checked host directory, independent of the state root.

use std::ffi::{CString, OsStr};
use std::fs::{self, File, Permissions};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Component, Path, PathBuf};

use nix::fcntl::{OFlag, openat};
use nix::libc;
use nix::sys::stat::{Mode, mkdirat};
use nix::unistd::Uid;

use crate::core::process::fork_guard;

/// The socket a project's clients use to reach the owner of `generation`.
pub(crate) fn control(generation: &str) -> String {
    format!("c-{generation}.sock")
}

/// The socket the owner relays to the exec service of `generation`.
pub(crate) fn exec(generation: &str) -> String {
    format!("v-{generation}.sock")
}

#[derive(Debug)]
struct PathError(String);

impl std::fmt::Display for PathError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "runtime-path: {}", self.0)
    }
}

impl std::error::Error for PathError {}

pub(crate) fn is_path_error(error: &io::Error) -> bool {
    error.get_ref().is_some_and(|error| error.is::<PathError>())
}

fn failure(error: impl std::fmt::Display) -> io::Error {
    io::Error::other(PathError(error.to_string()))
}

fn name(value: &OsStr) -> io::Result<CString> {
    CString::new(value.as_bytes()).map_err(failure)
}

fn open_at(parent: &File, value: &OsStr, flags: OFlag, mode: Mode) -> io::Result<File> {
    let flags = flags | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW;
    Ok(openat(parent, name(value)?.as_c_str(), flags, mode)?.into())
}

fn directory_at(parent: &File, value: &OsStr) -> io::Result<File> {
    open_at(
        parent,
        value,
        OFlag::O_RDONLY | OFlag::O_DIRECTORY,
        Mode::empty(),
    )
}

fn mkdir_at(parent: &File, value: &OsStr) -> io::Result<()> {
    Ok(mkdirat(parent, name(value)?.as_c_str(), Mode::S_IRWXU)?)
}

fn check(directory: &File) -> io::Result<()> {
    let metadata = directory.metadata().map_err(failure)?;
    if !metadata.is_dir()
        || metadata.uid() != nix::unistd::getuid().as_raw()
        || metadata.mode() & 0o7777 != 0o700
    {
        return Err(failure("unsafe socket or claims directory"));
    }
    Ok(())
}

/// The checked host directory; `None` when it is absent and not created.
fn host(create: bool) -> io::Result<Option<PathBuf>> {
    let path = crate::core::ownership::host_dir()?;
    Ok(open_private(&path, create, Uid::from_raw(0))?.map(|_| path))
}

/// Open the user's private directory `path` without following a link in any
/// component. Its parent is `owner`'s; other users write it only if sticky.
pub(crate) fn open_private(path: &Path, create: bool, owner: Uid) -> io::Result<Option<File>> {
    let parent = path.parent().expect("a private directory has a parent");
    let mut base = File::open("/")?;
    for component in parent.components() {
        if let Component::Normal(value) = component {
            base = directory_at(&base, value).map_err(failure)?;
        }
    }
    let metadata = base.metadata().map_err(failure)?;
    if metadata.uid() != owner.as_raw()
        || (metadata.mode() & 0o022 != 0 && metadata.mode() & 0o1000 == 0)
    {
        return Err(failure("unsafe parent of a private directory"));
    }
    let leaf = path.file_name().expect("a private directory has a name");
    if create
        && let Err(error) = mkdir_at(&base, leaf)
        && error.kind() != io::ErrorKind::AlreadyExists
    {
        return Err(failure(error));
    }
    let directory = match directory_at(&base, leaf) {
        Err(error) if !create && error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(failure(error)),
        Ok(directory) => directory,
    };
    check(&directory)?;
    Ok(Some(directory))
}

/// Every generation's sockets: the generation and the path.
pub(crate) fn generations() -> io::Result<Vec<(String, PathBuf)>> {
    let Some(host) = host(false)? else {
        return Ok(Vec::new());
    };
    let sockets = crate::dirs::entries(&host)?
        .into_iter()
        .filter_map(|entry| {
            let leaf = entry.file_name();
            let leaf = leaf.to_str()?.strip_suffix(".sock")?;
            let generation = leaf.strip_prefix("c-").or(leaf.strip_prefix("v-"))?;
            crate::core::runs::valid_id(generation).then(|| (generation.to_owned(), entry.path()))
        });
    Ok(sockets.collect())
}

/// Bind `leaf`, replacing a socket left there. The caller holds the
/// exclusion that makes it the only live user of `leaf`.
pub(crate) fn bind(leaf: &str) -> io::Result<UnixListener> {
    let host = host(true)?.ok_or_else(|| failure("host socket directory disappeared"))?;
    let path = host.join(leaf);
    check_length(&path)?;
    unlink(&path)?;
    // The standard library sets close-on-exec after it makes the socket.
    let _guard = fork_guard();
    let listener =
        UnixListener::bind(&path).map_err(|error| failure(format!("bind socket: {error}")))?;
    fs::set_permissions(&path, Permissions::from_mode(0o600)).map_err(failure)?;
    Ok(listener)
}

/// Connecting never blocks: macOS refuses at once when the backlog is full.
/// A failed connect keeps its kind, by which callers retry.
pub(crate) fn connect(leaf: &str) -> io::Result<UnixStream> {
    let host = host(false)?.ok_or_else(|| failure("missing host socket directory"))?;
    let _guard = fork_guard();
    UnixStream::connect(host.join(leaf)).map_err(|error| {
        let detail = PathError(format!("connect socket: {error}"));
        io::Error::new(error.kind(), detail)
    })
}

/// Unlink a socket at `leaf`, under the same exclusion as [`bind`].
pub(crate) fn remove(leaf: &str) -> io::Result<()> {
    host(false)?.map_or(Ok(()), |host| unlink(&host.join(leaf)))
}

/// Unlink the user's own socket at `path`, if there is one.
pub(crate) fn unlink(path: &Path) -> io::Result<()> {
    match identity(path)? {
        Some(_) => crate::core::absent_ok(fs::remove_file(path)).map_err(failure),
        None => Ok(()),
    }
}

/// The device and inode of the user's own socket at `path`.
fn identity(path: &Path) -> io::Result<Option<(u64, u64)>> {
    let metadata = match fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        metadata => metadata.map_err(failure)?,
    };
    if !metadata.file_type().is_socket() || metadata.uid() != nix::unistd::getuid().as_raw() {
        return Err(failure("unsafe socket"));
    }
    Ok(Some((metadata.dev(), metadata.ino())))
}

/// One bind of a leaf that a later bind may replace.
pub(crate) struct HostSocket {
    path: PathBuf,
    identity: Option<(u64, u64)>,
}

impl HostSocket {
    pub(crate) fn bind(leaf: &str) -> io::Result<(Self, UnixListener)> {
        let listener = bind(leaf)?;
        let path = crate::core::ownership::host_dir()?.join(leaf);
        let identity = identity(&path)?;
        Ok((Self { path, identity }, listener))
    }

    /// Unlink the socket only while it is still this bind's.
    pub(crate) fn remove(&self) -> io::Result<()> {
        if identity(&self.path)? == self.identity {
            unlink(&self.path)?;
        }
        Ok(())
    }
}

pub(crate) fn check_length(path: &Path) -> io::Result<()> {
    // SAFETY: only the fixed-size array's capacity is read.
    let address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if path.as_os_str().as_bytes().len() + 1 > address.sun_path.len() {
        return Err(failure("socket path exceeds sockaddr_un capacity"));
    }
    Ok(())
}
