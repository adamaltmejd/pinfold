//! `pinfold init`: the verbs PID 1 of a VM runs (`boot`, `format`,
//! `builder`), the ones the host runs in a box through the exec service,
//! and the helpers they share.

use std::ffi::OsString;
use std::fs;
use std::io::{self, Read};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process;
use std::thread;
use std::time::Duration;

use super::{
    BUNDLE, Deadline, ExecMetadata, STREAM_DIR, STREAM_END, STREAM_FILE, STREAM_SYMLINK,
    decode_hex, export, firecracker, formatting,
};

/// Private exec metadata is removed before restoring caller-named variables.
pub(super) const EXEC_METADATA: &str = "PINFOLD_EXEC_METADATA";

/// The most of an image's bundle pinfold copies; Debian's is about 220 KiB.
const MAX_BUNDLE: usize = 4 * 1024 * 1024;

/// The guest Rex server's socket. pinfold fixes it; guest output never names it.
const REX_SOCKET: &str = "/home/pinfold/.local/state/rex/run/server.sock";

/// The exec service hands box values to `init exec` under these names, so a
/// box name equal to [`EXEC_METADATA`] still arrives. Hex keeps every byte.
pub(super) const BOX_ENV_PREFIX: &str = "PINFOLD_BOX_ENV_";

impl ExecMetadata {
    pub(super) fn decode(value: &str) -> io::Result<Self> {
        let invalid = || io::Error::other("invalid execution metadata");
        let fields: [&str; 6] = value
            .split(':')
            .collect::<Vec<_>>()
            .try_into()
            .map_err(|_| invalid())?;
        let window = if fields[0] == "-" {
            None
        } else {
            let (rows, cols) = fields[0].split_once(',').ok_or_else(invalid)?;
            Some((
                rows.parse().map_err(|_| invalid())?,
                cols.parse().map_err(|_| invalid())?,
            ))
        };
        let optional = |value: &str| {
            if value == "-" {
                Ok(None)
            } else {
                decode_hex(value.as_bytes()).map(Some)
            }
        };
        let project_directory = match (optional(fields[4])?, optional(fields[5])?) {
            (None, None) => None,
            (Some(root), Some(relative)) => Some((
                PathBuf::from(OsString::from_vec(root)),
                PathBuf::from(OsString::from_vec(relative)),
            )),
            _ => return Err(invalid()),
        };
        if window.is_some_and(|(rows, cols)| rows == 0 || cols == 0) {
            return Err(invalid());
        }
        Ok(Self {
            project_directory,
            agent: optional(fields[1])?
                .map(String::from_utf8)
                .transpose()
                .map_err(|_| invalid())?,
            window,
            term: optional(fields[2])?,
            colorterm: optional(fields[3])?,
        })
    }
}

/// Set the window size of the terminal `fd` refers to.
pub(super) fn set_window(fd: &impl AsRawFd, rows: u16, cols: u16) -> io::Result<()> {
    let size = nix::libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: TIOCSWINSZ reads one winsize.
    if unsafe { nix::libc::ioctl(fd.as_raw_fd(), nix::libc::TIOCSWINSZ, &size) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub(super) const RELAY_LISTEN: &str = "127.0.0.1:3128";

/// Run the `init` verb `args` names. The PID 1 verbs never return.
pub fn run(args: &[String]) -> ! {
    match args.first().map(String::as_str) {
        Some("exec") => exec(&args[1..]),
        Some("send") => exit_with("send", export::run(&args[1..])),
        Some("rex-dial") => exit_with("rex-dial", rex_dial()),
        Some("rex-server") => exit_with("rex-server", Err(rex_server())),
        Some("boot") => firecracker::boot(),
        Some("format") => firecracker::format(),
        Some("builder") => super::builder::boot(),
        _ => {
            eprintln!("pinfold init: unknown verb");
            process::exit(1)
        }
    }
}

/// `init exec -- ARGV...`: raise this process's `oom_score_adj` to 1000
/// and become ARGV, with the box's environment restored from the exec
/// service's transport names.
fn exec(args: &[String]) -> ! {
    let (program, args) = match args {
        [separator, program, args @ ..] if separator == "--" => (program, args),
        _ => {
            eprintln!("pinfold init exec: usage: pinfold init exec -- argv...");
            process::exit(1);
        }
    };
    let metadata = std::env::var(EXEC_METADATA)
        .map_err(io::Error::other)
        .and_then(|value| ExecMetadata::decode(&value));
    let metadata = match metadata {
        Ok(metadata) => metadata,
        Err(error) => {
            eprintln!("pinfold init exec: execution metadata: {error}");
            process::exit(125);
        }
    };
    let project = metadata.project_directory.is_some();
    let setup_code = if project { 125 } else { 1 };
    // Raising a process's own OOM score needs no privilege. Linux work can
    // lower it again only to the floor inherited from the exec service.
    if let Err(error) = fs::write("/proc/self/oom_score_adj", "1000") {
        eprintln!("pinfold init exec: oom_score_adj: {error}");
        process::exit(setup_code);
    }
    if let Some((root, relative)) = &metadata.project_directory
        && let Err(error) = open_project_directory(root, relative)
            .and_then(|directory| nix::unistd::fchdir(&directory).map_err(io::Error::from))
    {
        // A new project disk starts empty (#372).
        let remedy = if error.kind() == io::ErrorKind::NotFound {
            ". If this is a disk project, run from the project root, or push \
             the branch into the box through a pinfold Git remote (`pinfold \
             --help`, Isolated disk) and check it out there"
        } else {
            ""
        };
        eprintln!(
            "pinfold init exec: working-directory: {} below {}: {error}{remedy}",
            formatting::terminal_text(&relative.to_string_lossy()),
            formatting::terminal_text(&root.to_string_lossy())
        );
        process::exit(125);
    }
    if let Some((rows, cols)) = metadata.window
        && let Err(error) = set_window(&io::stdin(), rows, cols)
    {
        eprintln!("pinfold init exec: terminal size: {error}");
        process::exit(125);
    }
    let mut command = process::Command::new(program);
    command.args(args).env_remove(EXEC_METADATA);
    let mut restored = Vec::new();
    for (key, value) in std::env::vars_os() {
        let Some(name) = key
            .to_str()
            .and_then(|key| key.strip_prefix(BOX_ENV_PREFIX))
        else {
            continue;
        };
        command.env_remove(&key);
        let value = value.as_bytes();
        let decoded = match decode_hex(value) {
            Ok(decoded) => decoded,
            Err(error) => {
                eprintln!(
                    "pinfold init exec: encoded box environment for {}: {error}",
                    formatting::terminal_text(name)
                );
                process::exit(setup_code);
            }
        };
        restored.push((OsString::from(name), OsString::from_vec(decoded)));
    }
    // Restore after removing every transport name: a guest variable may
    // itself start with the prefix and must survive that removal pass.
    command.envs(restored);
    for (name, value) in [("TERM", metadata.term), ("COLORTERM", metadata.colorterm)] {
        if let Some(value) = value {
            command.env(name, OsString::from_vec(value));
        }
    }
    if let Some(agent) = metadata.agent {
        command.env("HERDR_AGENT", agent);
    }
    let error = command.exec();
    let program = formatting::terminal_text(program);
    if project && error.kind() == io::ErrorKind::NotFound {
        eprintln!(
            "pinfold: could not start {program:?} in the project image. Check that the command and its interpreter are installed in the image selected by `pinfold config`."
        );
    } else {
        eprintln!("pinfold init exec: {program}: {error}");
    }
    // Public exec keeps the shell's executable lookup codes.
    process::exit(if project {
        125
    } else if error.kind() == io::ErrorKind::NotFound {
        127
    } else {
        126
    });
}

/// `init rex-dial`: copy stdio to and from the guest Rex server. The
/// server's end of the stream ends the command. Plain read loops: with
/// std's `io::copy` here, Rex handshakes stalled until the client timed out.
fn rex_dial() -> io::Result<()> {
    use std::fs::File;
    let server = UnixStream::connect(REX_SOCKET)?;
    let mut upload = server.try_clone()?;
    let mut stdin = File::from(io::stdin().as_fd().try_clone_to_owned()?);
    thread::Builder::new().spawn(move || {
        // EOF half-closes; an error also ends the server's direction.
        let how = match copy_stream(&mut stdin, &mut upload) {
            Ok(()) => Shutdown::Write,
            Err(_) => Shutdown::Both,
        };
        let _ = upload.shutdown(how);
    })?;
    let mut stdout = File::from(io::stdout().as_fd().try_clone_to_owned()?);
    copy_stream(&mut &server, &mut stdout)
}

fn copy_stream(input: &mut impl Read, output: &mut impl io::Write) -> io::Result<()> {
    let mut bytes = [0; 32 * 1024];
    loop {
        let read = match input.read(&mut bytes) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            read => read?,
        };
        if read == 0 {
            return Ok(());
        }
        output.write_all(&bytes[..read])?;
    }
}

/// `init rex-server`: become the guest Rex server. Its panes inherit
/// REX_SERVER, so `rex` there reaches this server instead of autostarting
/// one on its default socket.
fn rex_server() -> io::Error {
    let listen = format!("unix://{REX_SOCKET}");
    process::Command::new("rex")
        .args(["server", "run", "--listen", &listen])
        .env("REX_SERVER", &listen)
        .exec()
}

fn exit_with(verb: &str, result: io::Result<()>) -> ! {
    match result {
        Ok(()) => process::exit(0),
        Err(error) => {
            eprintln!("pinfold init {verb}: {error}");
            process::exit(1)
        }
    }
}

pub(super) fn open_directory(path: &Path) -> io::Result<OwnedFd> {
    use nix::fcntl::OFlag;
    Ok(nix::fcntl::open(
        path,
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
        nix::sys::stat::Mode::empty(),
    )?)
}

/// Hold every directory through a no-follow descriptor walk, then enter the
/// final inode. Project cwd never follows even an in-project symlink. A
/// missing `/work/<name>` is created first, as the box user: a project disk
/// starts without it. Nothing else is created, so a share whose mount point
/// the box moved away fails instead of running on a local directory.
fn open_project_directory(root: &Path, relative: &Path) -> io::Result<OwnedFd> {
    use nix::fcntl::OFlag;
    use nix::sys::stat::Mode;
    let flags = OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
    let root = root
        .strip_prefix("/")
        .map_err(|_| io::Error::other("project root is not absolute"))?;
    let create = root.parent() == Some(Path::new("work"));
    let mut directory = nix::fcntl::open(Path::new("/"), flags, Mode::empty())?;
    for (index, part) in root.components().chain(relative.components()).enumerate() {
        let Component::Normal(name) = part else {
            return Err(io::Error::other(
                "project working directory is not plain and relative",
            ));
        };
        directory = match nix::fcntl::openat(&directory, name, flags, Mode::empty()) {
            // mkdirat never follows a link at `name`; a racing exec's
            // directory is as good as ours.
            Err(nix::errno::Errno::ENOENT) if create && index == 1 => {
                match nix::sys::stat::mkdirat(&directory, name, Mode::from_bits_truncate(0o755)) {
                    Ok(()) | Err(nix::errno::Errno::EEXIST) => {}
                    Err(error) => return Err(error.into()),
                }
                nix::fcntl::openat(&directory, name, flags, Mode::empty())?
            }
            opened => opened?,
        };
    }
    Ok(directory)
}

/// The image's CA bundle below the open root `root`, walked without
/// following a link. Box images are Debian-based, so an image without a
/// regular file there fails the start.
pub(super) fn image_bundle(root: &OwnedFd) -> io::Result<Vec<u8>> {
    use nix::fcntl::OFlag;
    let missing = || {
        io::Error::other(format!(
            "the image has no regular file at {BUNDLE}; box images are Debian-based with the ca-certificates package installed"
        ))
    };
    let path = Path::new(BUNDLE).strip_prefix("/").expect("absolute");
    let mut parts: Vec<_> = path.components().map(|part| part.as_os_str()).collect();
    let file = parts.pop().expect("a file name");
    let mut directory = nix::unistd::dup(root)?;
    for part in parts {
        directory = match nix::fcntl::openat(
            &directory,
            part,
            OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            nix::sys::stat::Mode::empty(),
        ) {
            Ok(directory) => directory,
            Err(_) => return Err(missing()),
        };
    }
    // Non-blocking, so a FIFO there cannot stall the open.
    let bundle = nix::fcntl::openat(
        &directory,
        file,
        OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC,
        nix::sys::stat::Mode::empty(),
    )
    .map(fs::File::from)
    .map_err(|_| missing())?;
    if !bundle.metadata()?.is_file() {
        return Err(missing());
    }
    let mut bytes = Vec::new();
    bundle.take(MAX_BUNDLE as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > MAX_BUNDLE {
        return Err(io::Error::other(format!(
            "the image's {BUNDLE} exceeds 4 MiB"
        )));
    }
    Ok(bytes)
}

/// Descriptor-relative traversal keeps a reused disk's symlinks out of
/// setup. Returns the last directory.
pub(super) fn make_directories(mut root: OwnedFd, relative: &Path) -> io::Result<OwnedFd> {
    use nix::fcntl::OFlag;
    use nix::sys::stat::Mode;
    if relative.as_os_str().is_empty()
        || !relative
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
    {
        return Err(io::Error::other(
            "directory preparation path must be plain and relative",
        ));
    }
    for part in relative.components() {
        let name = part.as_os_str();
        match nix::sys::stat::mkdirat(&root, name, Mode::from_bits_truncate(0o755)) {
            Ok(()) | Err(nix::errno::Errno::EEXIST) => {}
            Err(error) => return Err(error.into()),
        }
        root = nix::fcntl::openat(
            &root,
            name,
            OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::empty(),
        )?;
    }
    Ok(root)
}

/// Write one copy stream from `input` below `root`, up to its
/// [`STREAM_END`], with each entry's permission bits. A directory is made
/// owner-writable and gets its exact mode only at the end, so a read-only
/// one still takes its entries. An entry below a symlink the stream made
/// is refused, so none is written through it. With `missing`, an existing
/// entry is skipped and keeps its mode.
pub(super) fn receive_into(
    root: &Path,
    mut input: &mut impl io::Read,
    missing: bool,
) -> io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
    fn read_bytes(input: &mut impl Read, length: usize) -> io::Result<Vec<u8>> {
        let mut bytes = vec![0; length];
        input.read_exact(&mut bytes)?;
        Ok(bytes)
    }
    fn read_u32(input: &mut impl Read) -> io::Result<u32> {
        Ok(u32::from_be_bytes(
            read_bytes(input, 4)?.try_into().unwrap(),
        ))
    }
    let present = |result: io::Result<()>| match result {
        Err(error) if missing && error.kind() == io::ErrorKind::AlreadyExists => Ok(false),
        result => result.map(|()| true),
    };
    let mut directories = Vec::new();
    let mut symlinks = std::collections::BTreeSet::new();
    loop {
        let tag = read_bytes(&mut input, 1)?[0];
        if tag == STREAM_END {
            for (path, mode) in directories.into_iter().rev() {
                fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
            }
            // Before ready, so the host can make a finished fill durable.
            nix::unistd::syncfs(fs::File::open(root)?)?;
            return Ok(());
        }
        let length = read_u32(&mut input)? as usize;
        let relative = PathBuf::from(OsString::from_vec(read_bytes(&mut input, length)?));
        if !relative
            .components()
            .all(|component| matches!(component, std::path::Component::Normal(_)))
        {
            return Err(io::Error::other(format!(
                "stream path {} is not plain",
                relative.display()
            )));
        }
        if relative
            .ancestors()
            .skip(1)
            .any(|parent| symlinks.contains(parent))
        {
            return Err(io::Error::other(format!(
                "stream path {} is below a symlink the stream made",
                relative.display()
            )));
        }
        let path = root.join(&relative);
        match tag {
            STREAM_DIR => {
                let mode = read_u32(&mut input)? & 0o7777;
                if present(fs::DirBuilder::new().mode(mode | 0o700).create(&path))? {
                    directories.push((path, mode));
                }
            }
            STREAM_FILE => {
                let mode = read_u32(&mut input)? & 0o7777;
                let size = u64::from_be_bytes(read_bytes(&mut input, 8)?.try_into().unwrap());
                let mut payload = (&mut input).take(size);
                let file = fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(&path);
                let mut file = match file {
                    Err(error) if missing && error.kind() == io::ErrorKind::AlreadyExists => {
                        // Present, whatever it is; drain its payload.
                        io::copy(&mut payload, &mut io::sink())?;
                        continue;
                    }
                    file => file?,
                };
                let copied = io::copy(&mut payload, &mut file)?;
                if copied != size {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
                file.set_permissions(fs::Permissions::from_mode(mode))?;
            }
            STREAM_SYMLINK => {
                let length = read_u32(&mut input)? as usize;
                let target = OsString::from_vec(read_bytes(&mut input, length)?);
                if present(std::os::unix::fs::symlink(target, &path))? {
                    symlinks.insert(relative);
                }
            }
            _ => return Err(io::Error::other(format!("unknown stream tag {tag}"))),
        }
    }
}

/// Relay each client `listener` accepts to a new `connect()` stream, each
/// on its own thread.
pub(super) fn serve_relay(listener: TcpListener) -> io::Result<()> {
    thread::Builder::new().spawn(move || {
        loop {
            let Ok((client, _)) = listener.accept() else {
                back_off();
                continue;
            };
            let _ = thread::Builder::new().spawn(move || {
                relay(
                    client,
                    super::firecracker::vsock_connect(super::PROXY_PORT)?,
                )
            });
        }
    })?;
    Ok(())
}

/// Pause after an accept error, such as EMFILE, that would otherwise
/// repeat at once.
pub(super) fn back_off() {
    thread::sleep(Duration::from_millis(100));
}

/// Guest upload EOF preserves the response path. Proxy EOF completes the
/// exchange and interrupts a guest that kept its upload half open.
fn relay(client: TcpStream, mut server: UnixStream) -> io::Result<()> {
    const WRITE_TIMEOUT: Duration = Duration::from_secs(300);
    let mut client_reader = client.try_clone()?;
    let server_writer = server.try_clone()?;
    let up = thread::spawn(move || {
        let mut writer = Deadline(server_writer.as_fd(), WRITE_TIMEOUT);
        if io::copy(&mut client_reader, &mut writer).is_err() {
            let _ = client_reader.shutdown(Shutdown::Both);
            let _ = server_writer.shutdown(Shutdown::Both);
        } else {
            let _ = server_writer.shutdown(Shutdown::Write);
        }
    });
    let _ = io::copy(&mut server, &mut Deadline(client.as_fd(), WRITE_TIMEOUT));
    let _ = client.shutdown(Shutdown::Both);
    let _ = server.shutdown(Shutdown::Both);
    let _ = up.join();
    Ok(())
}
