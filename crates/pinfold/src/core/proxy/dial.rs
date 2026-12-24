//! Upstream DNS resolution, TCP/TLS dialing, ClientHello sniffer, and tunnel relay.

use std::io::{self, Cursor, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use nix::sys::socket::{MsgFlags, recv};
use rustls::pki_types::ServerName;
use rustls::server::{Accepted, Acceptor};
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};

use super::audit::{AuditLog, record};
use super::http::{Client, Plain, refuse_with, respond, route_fields};
use super::{Connection, IDLE_TIMEOUT, MAX_CONNECTIONS, lock};
use crate::core::network;
use crate::init::Deadline;

const LOOKUP_TIMEOUT: Duration = Duration::from_secs(10);

/// Per-address and total connect deadlines when dialing an upstream.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const DIAL_TIMEOUT: Duration = Duration::from_secs(30);

static LOOKUPS: AtomicUsize = AtomicUsize::new(0);

struct LookupSlot;

impl Drop for LookupSlot {
    fn drop(&mut self) {
        LOOKUPS.fetch_sub(1, Ordering::AcqRel);
    }
}

pub(super) fn timed_out(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

/// The most that is buffered before the ClientHello is complete. Real ones
/// are under 2 KiB; the cap only stops a client growing the buffer without
/// bound.
const MAX_HELLO: usize = 16 * 1024;
const MALFORMED: &str = "malformed clienthello";

/// A reader that keeps every byte it passes on, up to [`MAX_HELLO`].
struct Tee<'a, R> {
    reader: &'a mut R,
    bytes: Vec<u8>,
}

impl<R: Read> Read for Tee<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let room = MAX_HELLO - self.bytes.len();
        if room == 0 {
            return Err(io::Error::other("clienthello too large"));
        }
        let end = buf.len().min(room);
        let read = self.reader.read(&mut buf[..end])?;
        self.bytes.extend_from_slice(&buf[..read]);
        Ok(read)
    }
}

/// Read until rustls has one whole ClientHello, and check that its SNI
/// names `host`. It also returns every byte read, the ClientHello and
/// anything the client sent after it in the same reads, for a tunnel to
/// forward to the server unchanged; the error is the refusal's log reason.
fn read_client_hello(
    reader: &mut impl Read,
    host: &str,
) -> Result<(Accepted, Vec<u8>), &'static str> {
    let mut tee = Tee {
        reader,
        bytes: Vec::new(),
    };
    let mut acceptor = Acceptor::default();
    let accepted = loop {
        match acceptor.read_tls(&mut tee) {
            Ok(0) => return Err(MALFORMED),
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return Err(MALFORMED),
        }
        match acceptor.accept() {
            Ok(Some(accepted)) => break accepted,
            Ok(None) => {}
            Err(_) => return Err(MALFORMED),
        }
    };
    match accepted.client_hello().server_name() {
        None => Err("sni missing"),
        Some(sni) if !sni.eq_ignore_ascii_case(host) => Err("sni mismatch"),
        Some(_) => Ok((accepted, tee.bytes)),
    }
}

/// Answer a CONNECT with 200, then read the ClientHello the client sends
/// only after it, with its bytes and any unread pipelined bytes; an
/// unreadable one or a name other than HOST is logged as refused.
pub(super) fn client_hello(
    socket: &mut UnixStream,
    leftover: &[u8],
    log: &AuditLog,
    host: &str,
) -> Option<(Accepted, Vec<u8>, Vec<u8>)> {
    respond(&mut Client::plain(&mut *socket), 200).ok()?;
    let mut reader = Cursor::new(leftover).chain(&mut *socket);
    let (accepted, hello) = read_client_hello(&mut reader, host)
        .map_err(|reason| {
            let _ = record(log, host, "refused", reason, None);
        })
        .ok()?;
    let cursor = reader.into_inner().0;
    let trailing = leftover[cursor.position() as usize..].to_vec();
    Some((accepted, hello, trailing))
}

/// Resolve once and check every address before anything is dialed. A
/// forbidden address is refused 403 with its reason, an unresolved name 502;
/// a route request's refusal names it as its other lines do.
#[allow(clippy::too_many_arguments)]
pub(super) fn resolve_checked(
    client: &mut Client,
    log: &AuditLog,
    log_host: &str,
    method: Option<&str>,
    route: Option<&Plain>,
    host: &str,
    port: u16,
    connection: &Connection,
) -> Option<Vec<SocketAddr>> {
    let resolved = lookup(host, port, true, connection);
    if connection.cancelled() {
        return None;
    }
    match resolved {
        Ok(addresses) => Some(addresses),
        Err(error) => {
            let (code, reason) = match error {
                network::ResolveError::Forbidden(reason) => (403, reason),
                network::ResolveError::Unresolved => (502, "resolve failed"),
            };
            let fields = route.map(|request| route_fields(request, None));
            refuse_with(client, log, log_host, method, fields, code, reason);
            None
        }
    }
}

/// A system resolver may not return. Its worker holds only the name and
/// lookup parameters; cancellation discards its result without dialing.
pub(super) fn lookup(
    host: &str,
    port: u16,
    checked: bool,
    connection: &Connection,
) -> Result<Vec<SocketAddr>, network::ResolveError> {
    if connection.cancelled() {
        return Err(network::ResolveError::Unresolved);
    }
    LOOKUPS
        .try_update(Ordering::AcqRel, Ordering::Acquire, |count| {
            (count < MAX_CONNECTIONS).then_some(count + 1)
        })
        .map_err(|_| network::ResolveError::Unresolved)?;
    let slot = LookupSlot;
    let host = host.to_string();
    let (send, receive) = mpsc::sync_channel(1);
    let worker = thread::Builder::new()
        .name("proxy-lookup".into())
        .spawn(move || {
            let _slot = slot;
            let _ = send.send(network::resolve(&host, port, checked));
        })
        .map_err(|_| network::ResolveError::Unresolved)?;
    let deadline = Instant::now() + LOOKUP_TIMEOUT;
    loop {
        if connection.cancelled() || Instant::now() >= deadline {
            return Err(network::ResolveError::Unresolved);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        match receive.recv_timeout(remaining.min(Duration::from_millis(50))) {
            Ok(result) => {
                let _ = worker.join();
                return result;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let _ = worker.join();
                return Err(network::ResolveError::Unresolved);
            }
        }
    }
}

/// Try each resolved address in order within [`DIAL_TIMEOUT`] total and
/// [`CONNECT_TIMEOUT`] per address, bounding idle reads/writes on the winner.
pub(super) fn dial(addresses: &[SocketAddr], connection: &Connection) -> Option<TcpStream> {
    let total_deadline = Instant::now() + DIAL_TIMEOUT;
    for &address in addresses {
        if connection.cancelled() {
            return None;
        }
        let now = Instant::now();
        if now >= total_deadline {
            return None;
        }
        let attempt_deadline = (now + CONNECT_TIMEOUT).min(total_deadline);
        if let Some(server) = dial_one(address, attempt_deadline, connection) {
            return Some(server);
        }
        *lock(&connection.server) = None;
    }
    None
}

/// Connect to one already resolved address before `deadline`. The socket is
/// registered before connect so teardown can interrupt a pending dial.
fn dial_one(address: SocketAddr, deadline: Instant, connection: &Connection) -> Option<TcpStream> {
    use nix::sys::socket::{AddressFamily, SockFlag, SockType, SockaddrStorage, connect, socket};
    let domain = if address.is_ipv4() {
        AddressFamily::Inet
    } else {
        AddressFamily::Inet6
    };
    let creation = crate::core::process::fork_guard();
    let server = TcpStream::from(socket(domain, SockType::Stream, SockFlag::empty(), None).ok()?);
    use nix::fcntl::{FcntlArg, FdFlag, fcntl};
    // Process creation is excluded until CLOEXEC is set.
    fcntl(&server, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC)).ok()?;
    drop(creation);
    server.set_nonblocking(true).ok()?;
    // Otherwise the first request after a TLS handshake waits for the
    // server's ACK of the handshake's last write, which may be delayed.
    server.set_nodelay(true).ok()?;
    connection.set_server(&server).ok()?;
    let pending = match connect(server.as_raw_fd(), &SockaddrStorage::from(address)) {
        Ok(()) => false,
        Err(nix::errno::Errno::EINPROGRESS) => true,
        Err(_) => return None,
    };
    if pending {
        crate::core::pipe::wait_ready(
            Some(server.as_fd()),
            PollFlags::POLLOUT,
            deadline,
            Some(&connection.control.cancelled),
            "proxy dial",
        )
        .ok()?;
        if server.take_error().ok()?.is_some() {
            return None;
        }
    }
    if connection.cancelled() {
        return None;
    }
    server.set_nonblocking(false).ok()?;
    server.set_read_timeout(Some(IDLE_TIMEOUT)).ok()?;
    // Deadline still needs this fallback on Darwin's blocking sockets.
    server.set_write_timeout(Some(IDLE_TIMEOUT)).ok()?;
    Some(server)
}

// Keep the deadline below TLS: rustls's ciphertext writes must use it,
// including writes while reading or flushing the TLS stream.
pub(super) struct DeadlineStream(pub Option<TcpStream>);

impl Read for DeadlineStream {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.0
            .as_mut()
            .ok_or(io::ErrorKind::NotConnected)?
            .read(buffer)
    }
}

impl Write for DeadlineStream {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        let stream = self.0.as_ref().ok_or(io::ErrorKind::NotConnected)?;
        // Darwin ignores MSG_DONTWAIT on blocking sockets. This socket
        // has no parallel reader or cloned handle; restore before reading.
        let result = stream.set_nonblocking(true).and_then(|()| {
            let sent = Deadline(stream.as_fd(), IDLE_TIMEOUT).write(buffer);
            stream.set_nonblocking(false)?;
            sent
        });
        // rustls can defer a write error, then wait for more guest bytes.
        // Close the sole upstream handle before returning that error.
        if result.is_err() {
            drop(self.0.take());
        }
        result
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.as_mut().ok_or(io::ErrorKind::NotConnected)?.flush()
    }
}

/// Connect to a checked address and complete the TLS handshake, with SNI
/// and the certificate checked against `host`.
pub(super) fn dial_tls(
    addresses: &[SocketAddr],
    host: &str,
    request: &Connection,
) -> Option<StreamOwned<ClientConnection, DeadlineStream>> {
    static CONFIG: OnceLock<Arc<ClientConfig>> = OnceLock::new();
    let config = Arc::clone(CONFIG.get_or_init(|| {
        let mut roots = RootCertStore::empty();
        roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
        // rustls 0.23.49 deprecated ring::default_provider for lacking post-quantum;
        // revisit if ARCHITECTURE.md switches TLS crypto away from ring.
        #[allow(deprecated)]
        let provider = rustls::crypto::ring::default_provider().into();
        Arc::new(
            ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .expect("ring supports default TLS versions")
                .with_root_certificates(roots)
                .with_no_client_auth(),
        )
    }));
    let name = ServerName::try_from(host.to_string()).ok()?;
    let mut connection = ClientConnection::new(config, name).ok()?;
    let mut server = DeadlineStream(Some(dial(addresses, request)?));
    while connection.is_handshaking() {
        connection.complete_io(&mut server).ok()?;
    }
    Some(StreamOwned::new(connection, server))
}

/// How one tunnel direction ended. EOF preserves the opposite direction;
/// a failed or idle direction interrupts both sockets before the join.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CopyEnd {
    Eof,
    Idle,
    WriteTimeout,
    Failed,
}

/// Reads share their activity clock, so a one-way active tunnel stays open.
fn copy_direction(reader: impl AsFd, writer: impl AsFd, activity: &Mutex<Instant>) -> CopyEnd {
    let mut writer = Deadline(writer.as_fd(), IDLE_TIMEOUT);
    let mut buffer = [0u8; 8 * 1024];
    let fd = reader.as_fd();
    let mut ready = [PollFd::new(fd, PollFlags::POLLIN)];
    loop {
        let elapsed = lock(activity).elapsed();
        let Some(remaining) = IDLE_TIMEOUT.checked_sub(elapsed) else {
            return CopyEnd::Idle;
        };
        let timeout = PollTimeout::try_from(remaining.max(Duration::from_millis(1)))
            .expect("five-minute timeout fits poll");
        match poll(&mut ready, timeout) {
            Ok(0) | Err(nix::errno::Errno::EINTR) => continue,
            Err(_) => return CopyEnd::Failed,
            Ok(_) => {}
        }
        // MSG_DONTWAIT handles stale readiness without making writes nonblocking.
        let received = match recv(fd.as_raw_fd(), &mut buffer, MsgFlags::MSG_DONTWAIT) {
            Ok(0) => return CopyEnd::Eof,
            Ok(received) => received,
            Err(nix::errno::Errno::EAGAIN | nix::errno::Errno::EINTR) => continue,
            Err(_) => return CopyEnd::Failed,
        };
        if let Err(error) = writer.write_all(&buffer[..received]) {
            return if timed_out(&error) {
                CopyEnd::WriteTimeout
            } else {
                CopyEnd::Failed
            };
        }
        *lock(activity) = Instant::now();
    }
}

/// Both sockets are interrupted on failure, including the peer's writer.
/// Ordinary EOF closes only the destination's upload half.
pub(super) fn tunnel(client: &UnixStream, server: TcpStream, log: &AuditLog, host: &str) {
    let activity = Mutex::new(Instant::now());
    let (upload, download) = thread::scope(|scope| {
        let up = scope.spawn(|| {
            let end = copy_direction(client, &server, &activity);
            let _ = server.shutdown(if end == CopyEnd::Eof {
                Shutdown::Write
            } else {
                let _ = client.shutdown(Shutdown::Both);
                Shutdown::Both
            });
            end
        });
        let end = copy_direction(&server, client, &activity);
        let _ = client.shutdown(if end == CopyEnd::Eof {
            Shutdown::Write
        } else {
            let _ = server.shutdown(Shutdown::Both);
            Shutdown::Both
        });
        (up.join().unwrap_or(CopyEnd::Failed), end)
    });
    if [upload, download].contains(&CopyEnd::Idle) {
        let _ = record(log, host, "closed", "idle timeout", None);
    } else if [upload, download].contains(&CopyEnd::WriteTimeout) {
        let _ = record(log, host, "closed", "write timeout", None);
    }
}
