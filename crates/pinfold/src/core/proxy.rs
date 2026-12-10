//! The per-box egress proxy.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Cursor, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream, ToSocketAddrs};
use std::os::fd::{AsFd, AsRawFd};
#[cfg(target_os = "linux")]
use std::os::unix::net::UnixListener;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, Weak, mpsc};

use std::thread;
use std::time::{Duration, Instant};
use tokio::sync::oneshot;

use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use nix::sys::socket::{MsgFlags, recv};
use rustls::pki_types::ServerName;
use rustls::{
    ClientConfig, ClientConnection, RootCertStore, ServerConfig, ServerConnection, StreamOwned,
};

use crate::core::login;
use crate::core::plan::{Egress, Route, Target, Values};
use crate::core::{ca, network, now, rfc3339, runs, tls};
use crate::init::Deadline;

/// The loopback URL clients reach through `pinfold init`'s relay.
pub const PROXY_URL: &str = "http://127.0.0.1:3128";

/// The box's `NO_PROXY`: its own loopback servers are not egress (#497).
pub const NO_PROXY: &str = "localhost,127.0.0.1,::1";

/// Whether clients honouring [`NO_PROXY`] skip the proxy for `name`, as
/// curl does: an entry matches itself and, as a domain, its subdomains,
/// ignoring one trailing dot.
pub fn bypassed(name: &str) -> bool {
    let name = name.strip_suffix('.').unwrap_or(name).to_ascii_lowercase();
    NO_PROXY
        .split(',')
        .any(|entry| name == entry || name.ends_with(&format!(".{entry}")))
}

/// One request head, or an upstream's status line. The cap only keeps a
/// client or upstream from growing the buffer without bound.
const MAX_HEAD: usize = 8 * 1024;

const MAX_HEADERS: usize = 64;

/// How long the proxy waits for the next bytes of a request head or
/// ClientHello.
const HEADER_TIMEOUT: Duration = Duration::from_secs(10);

const LOOKUP_TIMEOUT: Duration = Duration::from_secs(10);

/// Per-address and total connect deadlines when dialing an upstream.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const DIAL_TIMEOUT: Duration = Duration::from_secs(30);

/// How long a forwarded body may go without data, or a tunnel with no
/// bytes in either direction, before the proxy closes it.
const IDLE_TIMEOUT: Duration = Duration::from_secs(300);

const MAX_CONNECTIONS: usize = 64;

static LOOKUPS: AtomicUsize = AtomicUsize::new(0);

struct LookupSlot;

impl Drop for LookupSlot {
    fn drop(&mut self) {
        LOOKUPS.fetch_sub(1, Ordering::AcqRel);
    }
}

const MAX_LOG_BYTES: u64 = 128 * 1024 * 1024;

/// A proxy's listener, request workers and in-memory credentials.
pub struct Server {
    pub failure: oneshot::Receiver<()>,
    control: Arc<Control>,
    worker: Option<thread::JoinHandle<io::Result<()>>>,
}

/// The times of a [`Handoff`]'s refusals the proxy has not logged yet.
type Refusals = Arc<Mutex<Vec<u64>>>;

/// At most this many refusals wait to be logged; one more marks the
/// overflow, which fails the audit as a full log does.
const MAX_PENDING_REFUSALS: usize = 4096;

impl Server {
    /// Stop admission and interrupt every registered stream before joining.
    pub fn stop(&mut self) -> io::Result<()> {
        self.control.stop();
        self.worker.take().map_or(Ok(()), |worker| {
            worker
                .join()
                .map_err(|_| io::Error::other("proxy worker panicked"))?
        })
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

#[derive(Default)]
struct Control {
    cancelled: AtomicBool,
    connections: Mutex<Vec<Weak<Connection>>>,
}

impl Control {
    fn stop(&self) {
        self.cancelled.store(true, Ordering::Release);
        for connection in self
            .connections
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .filter_map(Weak::upgrade)
        {
            connection.stop();
        }
    }
}

struct Connection {
    control: Arc<Control>,
    client: UnixStream,
    server: Mutex<Option<TcpStream>>,
}

impl Connection {
    fn cancelled(&self) -> bool {
        self.control.cancelled.load(Ordering::Acquire)
    }

    fn stop(&self) {
        let _ = self.client.shutdown(Shutdown::Both);
        if let Some(server) = self
            .server
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
        {
            let _ = server.shutdown(Shutdown::Both);
        }
    }

    fn set_server(&self, server: &TcpStream) -> io::Result<()> {
        let mut slot = self.server.lock().unwrap_or_else(PoisonError::into_inner);
        if self.cancelled() {
            let _ = server.shutdown(Shutdown::Both);
            return Err(io::ErrorKind::Interrupted.into());
        }
        *slot = Some(server.try_clone()?);
        Ok(())
    }

    fn clear_server(&self) {
        *self.server.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }
}

/// Where guest connections arrive: a bound socket (Firecracker's
/// `v.sock_3128`), or VZ's listener handing over one stream per
/// connection.
pub enum Incoming {
    #[cfg(target_os = "linux")]
    Listener(UnixListener),
    /// From a [`Handoff`]: its connections, and when it refused others.
    #[cfg(target_os = "macos")]
    Handed(mpsc::Receiver<UnixStream>, Refusals),
}

/// How VZ's listener hands each connection to the proxy, never blocking
/// VZ's queue. Past the connection cap of waiting connections it refuses
/// one itself, with the proxy's 503 written nonblocking, and the proxy
/// logs the refusal.
#[cfg(target_os = "macos")]
#[derive(Clone)]
pub struct Handoff {
    sender: mpsc::SyncSender<UnixStream>,
    refused: Refusals,
}

#[cfg(target_os = "macos")]
pub fn handoff() -> (Incoming, Handoff) {
    let (sender, receiver) = mpsc::sync_channel(MAX_CONNECTIONS);
    let refused = Refusals::default();
    (
        Incoming::Handed(receiver, refused.clone()),
        Handoff { sender, refused },
    )
}

#[cfg(target_os = "macos")]
impl Handoff {
    /// Whether VZ should accept `client`: false once the proxy has ended.
    pub fn hand(&self, client: UnixStream) -> bool {
        match self.sender.try_send(client) {
            Ok(()) => true,
            Err(mpsc::TrySendError::Full(client)) => {
                // A new connection's empty buffer takes the short response.
                if client.set_nonblocking(true).is_ok() {
                    let _ = (&client).write(refusal(None, 503, "connection cap").as_bytes());
                }
                // Held only to push; the drain records after releasing it.
                let mut pending = self.refused.lock().unwrap_or_else(PoisonError::into_inner);
                if pending.len() <= MAX_PENDING_REFUSALS {
                    pending.push(now());
                }
                true
            }
            Err(mpsc::TrySendError::Disconnected(_)) => false,
        }
    }
}

/// Log the refusals a [`Handoff`] made since the last call. Only the
/// serving thread calls it.
fn log_refused(refused: &Mutex<Vec<u64>>, log: &AuditLog) {
    if !log.has_log {
        refused
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        return;
    }
    let pending = std::mem::take(&mut *refused.lock().unwrap_or_else(PoisonError::into_inner));
    let overflowed = pending.len() > MAX_PENDING_REFUSALS;
    for time in pending {
        let _ = record_at(log, time, "", "refused", "connection cap", None);
    }
    if overflowed {
        log.fail();
    }
}

impl Incoming {
    /// The next connection, or `None` after 100 ms without one.
    fn next(&self) -> io::Result<Option<UnixStream>> {
        match self {
            #[cfg(target_os = "linux")]
            Self::Listener(listener) => {
                let mut ready = [PollFd::new(listener.as_fd(), PollFlags::POLLIN)];
                match poll(&mut ready, 100u16) {
                    Ok(0) | Err(nix::errno::Errno::EINTR) => return Ok(None),
                    Err(error) => return Err(error.into()),
                    Ok(_) => {}
                }
                let accepted = {
                    let _guard = crate::core::process::fork_guard();
                    listener.accept()
                };
                match accepted {
                    Ok((client, _)) => Ok(Some(client)),
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(None),
                    Err(error) => Err(error),
                }
            }
            #[cfg(target_os = "macos")]
            Self::Handed(handed, _) => match handed.recv_timeout(Duration::from_millis(100)) {
                Ok(client) => Ok(Some(client)),
                Err(mpsc::RecvTimeoutError::Timeout) => Ok(None),
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    Err(io::Error::other("the proxy's connection source closed"))
                }
            },
        }
    }
}

/// Serve a box's connections and create its log. All request workers,
/// including a synchronous token refresh, are joined by `Server::stop`.
/// `issued` is the leaf routed hosts are served with.
pub fn start(
    listener: Incoming,
    egress: &Egress,
    values: &Values,
    codex: Option<login::Token>,
    issued: Option<ca::Issued>,
    log: PathBuf,
) -> io::Result<Server> {
    let rules = Rules::new(egress, values, codex, issued)?;
    let file = runs::open_log(&log)?;
    serve_with(listener, rules, Some(file))
}

/// Serve a build's RUN steps: any name, with no routes and no log, under
/// every other check a box's proxy makes (Image preparation).
pub fn start_build(listener: Incoming) -> io::Result<Server> {
    let rules = Rules {
        allow: Allow::Any,
        routes: BTreeMap::new(),
        routed: BTreeMap::new(),
        server: None,
    };
    serve_with(listener, rules, None)
}

fn serve_with(listener: Incoming, rules: Rules, file: Option<File>) -> io::Result<Server> {
    let rules = Arc::new(rules);
    let refused = match &listener {
        #[cfg(target_os = "linux")]
        Incoming::Listener(listener) => {
            listener.set_nonblocking(true)?;
            Refusals::default()
        }
        #[cfg(target_os = "macos")]
        Incoming::Handed(_, refused) => refused.clone(),
    };
    let (failure, failed) = oneshot::channel();
    let log = Arc::new(AuditLog {
        has_log: file.is_some(),
        state: Mutex::new(AuditState {
            file,
            failure: Some(failure),
        }),
    });
    let control = Arc::new(Control::default());
    let worker_control = control.clone();
    let worker = thread::Builder::new()
        .spawn(move || serve(listener, refused, rules, log, worker_control))?;
    Ok(Server {
        failure: failed,
        control,
        worker: Some(worker),
    })
}

struct Rules {
    allow: Allow,
    /// Lowercased names of plain routes, served over plain HTTP, mapped to
    /// where they lead.
    routes: BTreeMap<String, Upstream>,
    /// Lowercased routed hosts, served over TLS the proxy terminates.
    routed: BTreeMap<String, Upstream>,
    /// The box-side TLS server for routed hosts; `None` without one.
    server: Option<Arc<ServerConfig>>,
}

/// The names the proxy lets out, before its address checks.
enum Allow {
    /// A box's allowlist, lowercased: a name, or `.name` for the name and
    /// its subdomains.
    Listed(Vec<String>),
    /// Any name. Only [`start_build`] serves it, so no box spec reaches it.
    Any,
}

#[derive(Clone, Default)]
struct Scope {
    methods: Vec<String>,
    paths: Vec<String>,
}

/// A route's upstream. No `Debug`: an injected header holds a credential.
enum Upstream {
    /// A host service at `host:port`, dialed unchecked. The box's own
    /// authority stays the Host header.
    Address(Target),
    /// An injecting route's target and its headers, values already read.
    /// Static login routes apply the login credential policy. `base_path`
    /// goes before each request's path.
    Inject {
        target: Target,
        base_path: &'static str,
        headers: Vec<(String, String)>,
        login: bool,
        scope: Scope,
    },
    /// The target of a login route on the host's Codex login; its headers
    /// come from the live token on each request. Every such route in a box
    /// shares one token and its refresh.
    Codex {
        target: Target,
        login: Arc<login::Codex>,
        scope: Scope,
    },
}

impl Upstream {
    fn scope(&self) -> Option<&Scope> {
        match self {
            Upstream::Address(_) => None,
            Upstream::Inject { scope, .. } | Upstream::Codex { scope, .. } => Some(scope),
        }
    }
}

impl Rules {
    /// The rules for one box. Injected header values come from `values`; a
    /// codex login route takes `codex`. Two routes that share a routed host
    /// serve it alike (`validate`), so either's entry stands.
    fn new(
        egress: &Egress,
        values: &Values,
        codex: Option<login::Token>,
        issued: Option<ca::Issued>,
    ) -> io::Result<Rules> {
        let codex = codex.map(|token| Arc::new(login::Codex::new(token)));
        let mut routes = BTreeMap::new();
        let mut routed = BTreeMap::new();
        for (name, route) in &egress.routes {
            match route {
                Route::Address(address) => {
                    let (host, port) = network::authority_host(address, 0)
                        .expect("validate refuses a route target that is not host:port");
                    let target = Target {
                        https: false,
                        host: host.to_string(),
                        port,
                        authority: address.clone(),
                    };
                    routes.insert(name.to_ascii_lowercase(), Upstream::Address(target));
                }
                Route::Inject(inject) => {
                    let (target, headers) =
                        inject.resolve(name, values).map_err(io::Error::other)?;
                    let (https, host) = (target.https, target.host.to_ascii_lowercase());
                    let upstream = Upstream::Inject {
                        target,
                        base_path: "",
                        headers,
                        login: false,
                        scope: Scope {
                            methods: inject.methods.clone(),
                            paths: inject.paths.clone(),
                        },
                    };
                    if https {
                        routed.insert(host, upstream);
                    } else {
                        routes.insert(name.to_ascii_lowercase(), upstream);
                    }
                }
                Route::Login(login) if login.uses_host_codex() => {
                    let scope = Scope {
                        methods: login.methods.clone(),
                        paths: login.paths.clone(),
                    };
                    for serving in login.served().map_err(io::Error::other)? {
                        let upstream = Upstream::Codex {
                            target: login.target().map_err(io::Error::other)?,
                            login: codex.clone().expect("up resolves a Codex login's token"),
                            scope: scope.clone(),
                        };
                        routed.insert(serving.name, upstream);
                    }
                }
                Route::Login(login) => {
                    let served = login.resolve(name, values).map_err(|error| {
                        io::Error::other(format!("{} login route {name:?}: {error}", login.login))
                    })?;
                    let scope = Scope {
                        methods: login.methods.clone(),
                        paths: login.paths.clone(),
                    };
                    for served in served {
                        routed.insert(
                            served.name,
                            Upstream::Inject {
                                target: served.target,
                                base_path: served.base_path,
                                headers: served.headers,
                                login: true,
                                scope: scope.clone(),
                            },
                        );
                    }
                }
            }
        }
        let server = match issued {
            Some(issued) => {
                let mut config = ServerConfig::builder()
                    .with_no_client_auth()
                    .with_single_cert(vec![issued.leaf], issued.key)
                    .map_err(|error| io::Error::other(format!("box TLS server: {error}")))?;
                config.alpn_protocols = vec![b"http/1.1".to_vec()];
                Some(Arc::new(config))
            }
            None => None,
        };
        Ok(Rules {
            allow: Allow::Listed(
                egress
                    .allowed()
                    .iter()
                    .map(|entry| entry.to_ascii_lowercase())
                    .collect(),
            ),
            routes,
            routed,
            server,
        })
    }

    fn allows(&self, host: &str) -> bool {
        let Allow::Listed(allow) = &self.allow else {
            return true;
        };
        let host = host.to_ascii_lowercase();
        allow.iter().any(|entry| match entry.strip_prefix('.') {
            Some(name) if !name.is_empty() => host == name || host.ends_with(entry.as_str()),
            _ => host == *entry,
        })
    }
}

/// The TLS client for `https` routes, built on the first one. It verifies
/// against the host's roots; roots that fail to load are skipped, and with
/// none every `https` route fails verification. ring is rustls's only
/// provider feature, so `builder` picks it.
fn tls_config() -> Arc<ClientConfig> {
    static CONFIG: OnceLock<Arc<ClientConfig>> = OnceLock::new();
    let config = CONFIG.get_or_init(|| {
        let mut roots = RootCertStore::empty();
        roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
        let config = ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        Arc::new(config)
    });
    Arc::clone(config)
}

fn serve(
    listener: Incoming,
    refused: Refusals,
    rules: Arc<Rules>,
    log: Arc<AuditLog>,
    control: Arc<Control>,
) -> io::Result<()> {
    let mut workers: Vec<thread::JoinHandle<()>> = Vec::new();
    let accepted: io::Result<()> = (|| {
        while !control.cancelled.load(Ordering::Acquire) && !log.failed() {
            for worker in workers.extract_if(.., |worker| worker.is_finished()) {
                worker
                    .join()
                    .map_err(|_| io::Error::other("proxy request worker panicked"))?;
            }
            log_refused(&refused, &log);
            let Some(mut client) = listener.next()? else {
                continue;
            };
            // Darwin may inherit the listener's nonblocking flag. A failure
            // here, such as fd exhaustion, drops this connection only.
            let Ok(stoppable) = client
                .set_nonblocking(false)
                .and_then(|()| client.set_write_timeout(Some(IDLE_TIMEOUT)))
                .and_then(|()| client.try_clone())
            else {
                continue;
            };
            let connection = Arc::new(Connection {
                control: control.clone(),
                client: stoppable,
                server: Mutex::new(None),
            });
            {
                let mut connections = control
                    .connections
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                connections.retain(|connection| connection.strong_count() > 0);
                connections.push(Arc::downgrade(&connection));
                if connection.cancelled() {
                    connection.stop();
                }
            }
            if workers.len() >= MAX_CONNECTIONS {
                refuse(
                    &mut Client::plain(&mut client),
                    &log,
                    "",
                    None,
                    503,
                    "connection cap",
                );
                continue;
            }
            let rules = Arc::clone(&rules);
            let log = log.clone();
            workers.push(
                thread::Builder::new().spawn(move || handle(client, &rules, &log, &connection))?,
            );
        }
        Ok(())
    })();
    // An exit the owner did not ask for is a failure: the box can no longer
    // be served or recorded. It is latched before teardown, and it is not
    // a teardown error for `Server::stop`.
    if accepted.is_err() {
        log.fail();
    }
    log_refused(&refused, &log);
    drop(listener);
    control.stop();
    let mut joined = Ok(());
    for worker in workers {
        if worker.join().is_err() {
            joined = Err(io::Error::other("proxy request worker panicked"));
        }
    }
    // The owner's notification sees the worker's exit, which ends
    // recording.
    log.close();
    joined
}

fn handle(mut socket: UnixStream, rules: &Rules, log: &AuditLog, connection: &Connection) {
    if connection.cancelled()
        || log.failed()
        || socket.set_read_timeout(Some(HEADER_TIMEOUT)).is_err()
    {
        return;
    }
    let mut client = Client::plain(&mut socket);
    let Some((method, version, target, headers)) = parse_head(&mut client, log, "") else {
        return;
    };
    if method == "CONNECT" {
        let leftover = client.into_buffer();
        return connect(&mut socket, &leftover, rules, log, &target, connection);
    }
    match parse_plain(&method, version, &target, &headers) {
        Ok(request) => plain(&mut client, rules, log, &request, connection),
        Err(reason) => refuse(&mut client, log, "", None, 400, reason),
    }
}

/// Read one head and return its method, minor version, target and headers,
/// or `None` once it is refused or the read fails. One parse for every
/// head; httparse rejects a folded header, a fourth token on the request
/// line and more than MAX_HEADERS headers.
#[allow(clippy::type_complexity)]
fn parse_head(
    client: &mut Client,
    log: &AuditLog,
    host: &str,
) -> Option<(String, u8, String, Vec<(String, Vec<u8>)>)> {
    // A bare-LF blank line also ends the read, so it is refused below
    // instead of blocking. EOF and a head over the cap end silently.
    let head = match read_head(client) {
        Ok(Some(head)) => head,
        Ok(None) => return None,
        Err(error) if timed_out(&error) => {
            let _ = record(log, host, "refused", "header timeout", None);
            return None;
        }
        Err(_) => return None,
    };
    let head = head.as_slice();
    if !head_well_formed(head) {
        refuse(client, log, host, None, 400, "ambiguous framing");
        return None;
    }
    let mut headers = [httparse::EMPTY_HEADER; MAX_HEADERS];
    let mut request = httparse::Request::new(&mut headers);
    let (Ok(httparse::Status::Complete(_)), Some(method), Some(version), Some(target)) = (
        request.parse(head),
        request.method,
        request.version,
        request.path,
    ) else {
        refuse(client, log, host, None, 400, "malformed request");
        return None;
    };
    let headers = request
        .headers
        .iter()
        .map(|header| (header.name.to_string(), header.value.to_vec()))
        .collect();
    Some((method.to_string(), version, target.to_string(), headers))
}

/// Handle one CONNECT on port 443 only: to a routed host, terminated
/// whether or not the allowlist also names it; else to an allowlisted
/// host, with the ClientHello's SNI checked before the server is dialed.
fn connect(
    socket: &mut UnixStream,
    leftover: &[u8],
    rules: &Rules,
    log: &AuditLog,
    target: &str,
    connection: &Connection,
) {
    let client = &mut Client::plain(&mut *socket);
    let Some((host, port)) = target.rsplit_once(':').filter(|(host, _)| !host.is_empty()) else {
        return refuse(client, log, "", None, 400, "malformed request");
    };
    if network::literal(host).is_some() {
        return refuse(client, log, host, Some("CONNECT"), 403, "ip literal");
    }
    let lower = host.to_ascii_lowercase();
    if rules.routes.contains_key(&lower) {
        return refuse(client, log, host, Some("CONNECT"), 403, "route");
    }
    // The routed set comes first: an allowlist entry naming a routed host
    // must not open a tunnel the proxy cannot read.
    let routed = rules.routed.get(&lower);
    if routed.is_none() && !rules.allows(host) {
        return refuse(client, log, host, Some("CONNECT"), 403, "not allowlisted");
    }
    if port.parse::<u16>() != Ok(443) {
        return refuse(client, log, host, Some("CONNECT"), 403, "port not allowed");
    }
    if let Some(upstream) = routed {
        return intercept(socket, leftover, rules, log, host, upstream, connection);
    }
    let Some(addresses) = resolve_checked(
        client,
        log,
        host,
        Some("CONNECT"),
        None,
        host,
        443,
        connection,
    ) else {
        return;
    };
    // Forwarded unchanged once the SNI checks out.
    let Some((_, hello, trailing)) = client_hello(socket, leftover, log, host) else {
        return;
    };
    if record(log, host, "allowed", "allowlisted", None).is_err() {
        return;
    }
    if let Some(server) = dial(&addresses, connection) {
        let mut writer = Deadline(server.as_fd(), IDLE_TIMEOUT);
        if writer.write_all(&hello).is_err() || writer.write_all(&trailing).is_err() {
            return;
        }
        tunnel(socket, server, log, host);
    }
}

/// Answer a CONNECT with 200, then read the ClientHello the client sends
/// only after it, with its bytes and any unread pipelined bytes; an
/// unreadable one or a name other than HOST is logged as refused.
fn client_hello(
    socket: &mut UnixStream,
    leftover: &[u8],
    log: &AuditLog,
    host: &str,
) -> Option<(rustls::server::Accepted, Vec<u8>, Vec<u8>)> {
    respond(&mut Client::plain(&mut *socket), 200).ok()?;
    let mut reader = Cursor::new(leftover).chain(&mut *socket);
    let (accepted, hello) = tls::read_client_hello(&mut reader, host)
        .map_err(|reason| {
            let _ = record(log, host, "refused", reason, None);
        })
        .ok()?;
    let cursor = reader.into_inner().0;
    let trailing = leftover[cursor.position() as usize..].to_vec();
    Some((accepted, hello, trailing))
}

/// End the box's TLS to a routed host with the box's leaf, then serve one
/// origin-form request under the route rules. A handshake the box aborts,
/// as one that does not trust its CA does, is logged.
fn intercept(
    socket: &mut UnixStream,
    leftover: &[u8],
    rules: &Rules,
    log: &AuditLog,
    host: &str,
    upstream: &Upstream,
    connection: &Connection,
) {
    let config = rules
        .server
        .clone()
        .expect("a box with a routed host has a TLS server");
    let Some((accepted, _, trailing)) = client_hello(socket, leftover, log, host) else {
        return;
    };
    let mut side = BoxSide(socket);
    let mut server = match accepted.into_connection(config) {
        Ok(server) => server,
        Err((_, mut alert)) => {
            let _ = alert.write_all(&mut side);
            let _ = record(log, host, "closed", "tls handshake", None);
            return;
        }
    };
    if !trailing.is_empty() {
        let mut pending = Cursor::new(&trailing);
        while pending.position() < trailing.len() as u64 {
            if server.read_tls(&mut pending).is_err() || server.process_new_packets().is_err() {
                let _ = record(log, host, "closed", "tls handshake", None);
                return;
            }
        }
    }
    while server.is_handshaking() {
        if server.complete_io(&mut side).is_err() {
            let _ = record(log, host, "closed", "tls handshake", None);
            return;
        }
    }
    let client = &mut Client::tls(StreamOwned::new(server, side));
    let Some((method, version, target, headers)) = parse_head(client, log, host) else {
        return;
    };
    let request = match parse_origin(&method, version, &target, host, &headers) {
        Ok(request) => request,
        // Unparsed, so empty, as plain HTTP's.
        Err(reason) => return refuse(client, log, host, None, 400, reason),
    };
    route(client, log, &request, upstream, connection);
}

/// Handle one plain HTTP request: an allowlisted host or a route, port 80
/// only, framed by Content-Length, one request per connection.
fn plain(
    client: &mut Client,
    rules: &Rules,
    log: &AuditLog,
    request: &Plain,
    connection: &Connection,
) {
    let deny = |client: &mut Client, code: u16, reason: &'static str| {
        refuse(
            client,
            log,
            &request.host,
            Some(&request.method),
            code,
            reason,
        )
    };
    let host = request.host.to_ascii_lowercase();
    // Before any other check; a route's or routed host's refusal names the
    // request as its other lines do.
    if request.expect == Some(false) {
        let routed = rules.routes.contains_key(&host) || rules.routed.contains_key(&host);
        return refuse_with(
            client,
            log,
            &request.host,
            Some(&request.method),
            routed.then(|| route_fields(request, None)),
            417,
            "expectation unsupported",
        );
    }
    if request.port != 80 {
        return deny(client, 403, "port not allowed");
    }
    if network::literal(&request.host).is_some() {
        return deny(client, 403, "ip literal");
    }
    // A routed host takes TLS only, so a credential is never sent in clear.
    if rules.routed.contains_key(&host) {
        return deny(client, 403, "route");
    }
    if let Some(upstream) = rules.routes.get(&host) {
        route(client, log, request, upstream, connection);
        return;
    }
    if !rules.allows(&host) {
        return deny(client, 403, "not allowlisted");
    }
    let Some(addresses) = resolve_checked(
        client,
        log,
        &request.host,
        Some(&request.method),
        None,
        &host,
        80,
        connection,
    ) else {
        return;
    };
    if record(log, &request.host, "allowed", "allowlisted", None).is_err() {
        return;
    }
    let _ = forward(
        client,
        dial(&addresses, connection).map(|server| DeadlineStream(Some(server))),
        request,
        &request.authority,
        "",
        &[],
        &[],
        &mut |_| Ok(()),
    );
}

/// Serve one request to a route. A host service is dialed unchecked; an
/// `https` target is resolved and checked like an allowlisted host, then
/// dialed over TLS. A codex login whose token has lapsed is refused before
/// anything is dialed.
fn route(
    client: &mut Client,
    log: &AuditLog,
    request: &Plain,
    upstream: &Upstream,
    connection: &Connection,
) {
    let mut report = |status: Option<u16>| {
        record(
            log,
            &request.host,
            "allowed",
            "route",
            Some(route_fields(request, status)),
        )
    };
    let deny = |client: &mut Client, code: u16, reason: &'static str| {
        refuse_with(
            client,
            log,
            &request.host,
            Some(&request.method),
            Some(route_fields(request, None)),
            code,
            reason,
        )
    };
    if request.expect == Some(false) {
        return deny(client, 417, "expectation unsupported");
    }
    if let Some(scope) = upstream.scope()
        && let Err((status, reason)) = check_scope(scope, request)
    {
        return deny(client, status, reason);
    }
    let login_policy = matches!(
        upstream,
        Upstream::Inject { login: true, .. } | Upstream::Codex { .. }
    );
    let mut remove = if login_policy {
        match login_removals(request) {
            Ok(remove) => remove,
            Err((status, reason)) => {
                return deny(client, status, reason);
            }
        }
    } else {
        Vec::new()
    };
    if let Some(scope) = upstream.scope() {
        if !scope.methods.is_empty() {
            remove.extend([
                "X-HTTP-Method-Override",
                "X-HTTP-Method",
                "X-Method-Override",
            ]);
        }
        if !scope.paths.is_empty() {
            remove.extend(["X-Original-URL", "X-Rewrite-URL"]);
        }
    }
    let (target, host, base_path, headers) = match upstream {
        Upstream::Address(target) => (target, &request.authority, "", Cow::Borrowed(&[][..])),
        Upstream::Inject {
            target,
            base_path,
            headers,
            ..
        } => (
            target,
            &target.authority,
            *base_path,
            Cow::Borrowed(headers.as_slice()),
        ),
        Upstream::Codex { target, login, .. } => match login.headers(&connection.control.cancelled)
        {
            Some(headers) => (target, &target.authority, "", Cow::Owned(headers)),
            None => {
                return deny(client, 403, "login lapsed");
            }
        },
    };
    if !target.https {
        let server = lookup(&target.host, target.port, false, connection)
            .ok()
            .and_then(|addresses| dial(&addresses, connection))
            .map(|server| DeadlineStream(Some(server)));
        let _ = forward(
            client,
            server,
            request,
            host,
            base_path,
            &headers,
            &remove,
            &mut report,
        );
        return;
    }
    let Some(addresses) = resolve_checked(
        client,
        log,
        &request.host,
        Some(&request.method),
        Some(request),
        &target.host,
        target.port,
        connection,
    ) else {
        return;
    };
    let server = dial_tls(&addresses, &target.host, connection);
    let _ = forward(
        client,
        server,
        request,
        host,
        base_path,
        &headers,
        &remove,
        &mut report,
    );
}

/// Resolve once and check every address before anything is dialed. A
/// forbidden address is refused 403 with its reason, an unresolved name 502;
/// a route request's refusal names it as its other lines do.
#[allow(clippy::too_many_arguments)]
fn resolve_checked(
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

// Keep the deadline below TLS: rustls's ciphertext writes must use it,
// including writes while reading or flushing the TLS stream.
struct DeadlineStream(Option<TcpStream>);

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
        #[cfg(target_os = "macos")]
        let result = stream.set_nonblocking(true).and_then(|()| {
            let sent = Deadline(stream.as_fd(), IDLE_TIMEOUT).write(buffer);
            stream.set_nonblocking(false)?;
            sent
        });
        #[cfg(not(target_os = "macos"))]
        let result = Deadline(stream.as_fd(), IDLE_TIMEOUT).write(buffer);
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
fn dial_tls(
    addresses: &[SocketAddr],
    host: &str,
    request: &Connection,
) -> Option<StreamOwned<ClientConnection, DeadlineStream>> {
    let name = ServerName::try_from(host.to_string()).ok()?;
    let mut connection = ClientConnection::new(tls_config(), name).ok()?;
    let mut server = DeadlineStream(Some(dial(addresses, request)?));
    while connection.is_handshaking() {
        connection.complete_io(&mut server).ok()?;
    }
    Some(StreamOwned::new(connection, server))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Body {
    Length(u64),
    Chunked,
}

struct Plain {
    method: String,
    /// The minor version: httparse yields 0 or 1.
    version: u8,
    /// Origin-form target for the upstream server.
    target: String,
    /// The authority from the absolute-form target, for the Host header.
    authority: String,
    host: String,
    /// The authority's port; 80 when it names none.
    port: u16,
    /// The headers to forward, hop-by-hop and Connection-nominated headers
    /// removed.
    headers: Vec<(String, String)>,
    /// The request body framing: Content-Length or HTTP/1.1 chunked.
    body: Body,
    /// An HTTP/1.1 request's `Expect`: `Some(true)` when every member is
    /// `100-continue`, which the proxy answers itself; `Some(false)` is
    /// refused 417.
    expect: Option<bool>,
}

/// Parse and check a plain HTTP request head. The error is the 400's log
/// reason: not absolute-form, `https`, userinfo, ambiguous framing or an
/// invalid header.
fn parse_plain(
    method: &str,
    version: u8,
    raw_target: &str,
    headers: &[(String, Vec<u8>)],
) -> Result<Plain, &'static str> {
    let (url, path) = network::absolute_url(raw_target).ok_or("malformed request")?;
    if url.https {
        return Err("malformed request");
    }
    // A fragment is client-side only; a query without a path still needs the
    // origin-form's leading slash.
    let path = path.split('#').next().unwrap_or("");
    let target = match path {
        "" => "/".to_string(),
        path if path.starts_with('?') => format!("/{path}"),
        path => path.to_string(),
    };
    parse_request(
        method,
        version,
        target,
        url.authority,
        url.host,
        url.port,
        headers,
    )
}

/// Parse and check a request inside TLS to the routed `host`: origin form
/// only. The box's own `Host` is dropped like any other.
fn parse_origin(
    method: &str,
    version: u8,
    target: &str,
    host: &str,
    headers: &[(String, Vec<u8>)],
) -> Result<Plain, &'static str> {
    if !target.starts_with('/') || target.contains('#') {
        return Err("malformed request");
    }
    let host = host.to_ascii_lowercase();
    parse_request(
        method,
        version,
        target.to_string(),
        host.clone(),
        host,
        443,
        headers,
    )
}

fn parse_request(
    method: &str,
    version: u8,
    target: String,
    authority: String,
    host: String,
    port: u16,
    headers: &[(String, Vec<u8>)],
) -> Result<Plain, &'static str> {
    let mut content_length = None;
    let mut chunked = false;
    let mut forwarded = Vec::new();
    let mut nominated: Vec<&str> = Vec::new();
    // Whether the `Expect` list has a member, and whether each is
    // `100-continue`.
    let mut expect: Option<(bool, bool)> = None;
    for (name, value) in headers {
        if name.eq_ignore_ascii_case("connection") {
            let value = std::str::from_utf8(value).map_err(|_| "malformed request")?;
            for option in value
                .split(',')
                .map(|option| option.trim_matches([' ', '\t']))
            {
                if option.is_empty() {
                    continue;
                }
                if !option
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte))
                {
                    return Err("malformed request");
                }
                if option.eq_ignore_ascii_case("content-length")
                    || option.eq_ignore_ascii_case("transfer-encoding")
                {
                    return Err("ambiguous framing");
                }
                nominated.push(option);
            }
            continue;
        }
        if name.eq_ignore_ascii_case("transfer-encoding") {
            if version != 1 || chunked || content_length.is_some() {
                return Err("ambiguous framing");
            }
            let value = std::str::from_utf8(value)
                .map_err(|_| "ambiguous framing")?
                .trim_matches([' ', '\t']);
            if !value.eq_ignore_ascii_case("chunked") {
                return Err("ambiguous framing");
            }
            chunked = true;
            continue;
        }
        let length = name.eq_ignore_ascii_case("content-length");
        if length && (content_length.is_some() || chunked) {
            return Err("ambiguous framing");
        }
        // Never forwarded: the proxy answers it. RFC 9110 has an HTTP/1.0
        // server ignore it. All its fields form one comma list, judged
        // once every field is in.
        if name.eq_ignore_ascii_case("expect") {
            if version == 1 {
                let members = value
                    .split(|byte| *byte == b',')
                    .map(|mut member| {
                        // SP and HTAB only: other bytes, U+00A0 included,
                        // make another expectation.
                        while let [b' ' | b'\t', rest @ ..] = member {
                            member = rest;
                        }
                        while let [rest @ .., b' ' | b'\t'] = member {
                            member = rest;
                        }
                        member
                    })
                    .filter(|member| !member.is_empty());
                let (mut any, mut all) = expect.unwrap_or((false, true));
                for member in members {
                    any = true;
                    all &= member.eq_ignore_ascii_case(b"100-continue");
                }
                expect = Some((any, all));
            }
            continue;
        }
        if name.eq_ignore_ascii_case("host") || hop_by_hop(name) {
            continue;
        }
        let value = std::str::from_utf8(value).map_err(|_| "malformed request")?;
        if length {
            // RFC 9110's 1*DIGIT: `parse` alone would also take a leading `+`.
            let digits = value.bytes().all(|byte| byte.is_ascii_digit());
            let parsed = value.parse::<u64>().ok().filter(|_| digits);
            content_length = Some(parsed.ok_or("ambiguous framing")?);
        }
        forwarded.push((name.clone(), value.to_string()));
    }
    if !nominated.is_empty() {
        forwarded.retain(|(name, _)| {
            !nominated
                .iter()
                .any(|option| option.eq_ignore_ascii_case(name))
        });
    }
    let body = if chunked {
        Body::Chunked
    } else {
        Body::Length(content_length.unwrap_or(0))
    };
    Ok(Plain {
        method: method.to_string(),
        version,
        target,
        authority,
        host,
        port,
        headers: forwarded,
        body,
        expect: expect.map(|(any, all)| any && all),
    })
}

/// Enforce optional method and segment-boundary path-prefix rules on a
/// route. Refuses raw or percent-encoded traversal characters (`..`, `.`,
/// `//`, `\`, `%2e`, `%2f`, `%5c`, NUL/CTL) so upstream decoding cannot
/// escape an allowed prefix.
fn check_scope(scope: &Scope, request: &Plain) -> Result<(), (u16, &'static str)> {
    if !scope.methods.is_empty() && !scope.methods.iter().any(|m| m == &request.method) {
        return Err((403, "route scope"));
    }
    if scope.paths.is_empty() {
        return Ok(());
    }
    let path = request
        .target
        .split_once('?')
        .map_or(request.target.as_str(), |(path, _)| path);
    if !path.starts_with('/') || path.contains("//") || path.contains(['\\', ';']) {
        return Err((403, "route scope"));
    }
    let mut bytes = path.bytes();
    while let Some(byte) = bytes.next() {
        if byte < 0x20 || byte == 0x7f {
            return Err((403, "route scope"));
        }
        if byte == b'%' {
            let Some(high) = bytes.next().and_then(|b| char::from(b).to_digit(16)) else {
                return Err((400, "malformed request"));
            };
            let Some(low) = bytes.next().and_then(|b| char::from(b).to_digit(16)) else {
                return Err((400, "malformed request"));
            };
            let decoded = (high * 16 + low) as u8;
            if matches!(decoded, b'/' | b'\\' | b'.' | b';') || decoded < 0x20 || decoded == 0x7f {
                return Err((403, "route scope"));
            }
        }
    }
    if path
        .split('/')
        .any(|segment| segment == "." || segment == "..")
    {
        return Err((403, "route scope"));
    }
    let allowed = scope.paths.iter().any(|prefix| {
        prefix == "/"
            || path == prefix
            || (path.starts_with(prefix.as_str())
                && path.as_bytes().get(prefix.len()) == Some(&b'/'))
    });
    if !allowed {
        return Err((403, "route scope"));
    }
    Ok(())
}

/// Validate login channels before asking the helper or contacting upstream.
/// Only guest fields are removed; trusted headers are appended afterward.
fn login_removals(request: &Plain) -> Result<Vec<&str>, (u16, &'static str)> {
    let mut remove = Vec::new();
    if let Some((_, query)) = request.target.split_once('?') {
        let mut forbidden = false;
        for field in query.split(['&', ';']) {
            let (name, value) = field.split_once('=').unwrap_or((field, ""));
            let mut name = query_decode(name).ok_or((400, "malformed request"))?;
            query_decode(value).ok_or((400, "malformed request"))?;
            for byte in &mut name {
                *byte = match byte {
                    b'_' => b'-',
                    _ => byte.to_ascii_lowercase(),
                };
            }
            forbidden |= [
                "key",
                "api-key",
                "apikey",
                "x-api-key",
                "access-token",
                "refresh-token",
                "id-token",
                "auth-token",
                "bearer-token",
                "token",
                "client-secret",
                "authorization",
                "chatgpt-account-id",
                "openai-organization",
                "openai-project",
            ]
            .iter()
            .any(|known| name == known.as_bytes());
        }
        if forbidden {
            return Err((403, "login credential query"));
        }
    }
    const CREDENTIALS: [&str; 11] = [
        "Authorization",
        "X-Api-Key",
        "Api-Key",
        "X-Goog-Api-Key",
        "X-Auth-Token",
        "X-Access-Token",
        "ChatGPT-Account-ID",
        "OpenAI-Organization",
        "OpenAI-Project",
        "Cookie",
        "Cookie2",
    ];
    remove.extend(request.headers.iter().filter_map(|(name, _)| {
        (CREDENTIALS
            .iter()
            .any(|known| name.eq_ignore_ascii_case(known))
            || name
                .get(..6)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("proxy-")))
        .then_some(name.as_str())
    }));
    Ok(remove)
}

/// Decode query bytes once, including strict escapes in parameter values.
fn query_decode(value: &str) -> Option<Vec<u8>> {
    let mut decoded = Vec::with_capacity(value.len());
    let mut bytes = value.bytes();
    while let Some(byte) = bytes.next() {
        decoded.push(match byte {
            b'%' => {
                let high = char::from(bytes.next()?).to_digit(16)?;
                let low = char::from(bytes.next()?).to_digit(16)?;
                (high * 16 + low) as u8
            }
            b'+' => b' ',
            _ => byte,
        });
    }
    Some(decoded)
}

/// Forward one parsed request with `host` as its Host header and
/// `base_path` before its path, then its Content-Length body, and stream
/// the response back until the upstream closes; a failed dial (`None`) is
/// answered 502. `report` gets the upstream's status code once its status
/// line has arrived, or `None` when the exchange ends first. One request
/// per connection. Each injected header replaces any the box sent under
/// the same name, and a box-sent header named in `remove` is dropped.
/// There is no upstream half-close: over TLS a close_notify before the
/// response would end the exchange, and the server's close ends the
/// response, with or without its own close_notify.
#[allow(clippy::too_many_arguments)]
fn forward(
    client: &mut Client,
    server: Option<impl Read + Write>,
    request: &Plain,
    host: &str,
    base_path: &str,
    inject: &[(String, String)],
    remove: &[&str],
    report: &mut dyn FnMut(Option<u16>) -> io::Result<()>,
) -> io::Result<()> {
    let Some(server) = server else {
        report(None)?;
        return respond(client, 502);
    };
    let mut server = BufReader::new(server);
    let _ = client.socket().set_read_timeout(Some(IDLE_TIMEOUT));
    let mut head = Vec::with_capacity(256);
    write!(
        head,
        "{} {base_path}{} HTTP/1.{}\r\n",
        request.method, request.target, request.version
    )?;
    write!(head, "Host: {host}\r\n")?;
    for (name, value) in request
        .headers
        .iter()
        .filter(|(name, _)| {
            !inject
                .iter()
                .map(|(injected, _)| injected.as_str())
                .chain(remove.iter().copied())
                .any(|dropped| dropped.eq_ignore_ascii_case(name))
        })
        .chain(inject)
    {
        write!(head, "{name}: {value}\r\n")?;
    }
    if request.body == Body::Chunked {
        head.extend_from_slice(b"Transfer-Encoding: chunked\r\n");
    }
    // Keep-alive is out of scope, so the upstream closes after answering.
    head.extend_from_slice(b"Connection: close\r\n\r\n");
    let mut exchange = || -> io::Result<(Vec<u8>, Option<u16>)> {
        server.get_mut().write_all(&head)?;
        if request.expect == Some(true) {
            client.write_all(b"HTTP/1.1 100 Continue\r\n\r\n")?;
            client.flush()?;
        }
        match request.body {
            Body::Length(length) => {
                let mut body = Read::take(&mut *client, length);
                io::copy(&mut body, server.get_mut())?;
            }
            Body::Chunked => {
                copy_chunked(client, server.get_mut())?;
            }
        }
        server.get_mut().flush()?;
        read_response_head(&mut server)
    };
    let (preamble, status) = match exchange() {
        Ok(sent) => sent,
        Err(error) => {
            report(None)?;
            return Err(error);
        }
    };
    report(status)?;
    client.write_all(&preamble)?;
    io::copy(&mut server, client)?;
    client.finish();
    Ok(())
}

/// Strictly decode an HTTP/1.1 chunked request body and re-encode each
/// chunk cleanly upstream, discarding chunk extensions and trailers.
fn copy_chunked(client: &mut Client, server: &mut impl Write) -> io::Result<()> {
    let malformed = || io::Error::new(io::ErrorKind::InvalidData, "malformed chunked body");
    loop {
        let line = read_crlf_line(client, MAX_HEAD)?.ok_or_else(malformed)?;
        let size_part = match line.iter().position(|&byte| byte == b';') {
            Some(semi) => {
                let (mut size, ext) = (&line[..semi], &line[semi + 1..]);
                if ext
                    .iter()
                    .any(|&byte| (byte < 0x20 && byte != b'\t') || byte == 0x7f)
                {
                    return Err(malformed());
                }
                while let [rest @ .., b' ' | b'\t'] = size {
                    size = rest;
                }
                size
            }
            None => line.as_slice(),
        };
        if size_part.is_empty()
            || size_part.len() > 16
            || !size_part.iter().all(u8::is_ascii_hexdigit)
        {
            return Err(malformed());
        }
        let size_str = std::str::from_utf8(size_part).map_err(|_| malformed())?;
        let size = u64::from_str_radix(size_str, 16).map_err(|_| malformed())?;
        if size == 0 {
            let mut trailer_bytes = 0usize;
            for _ in 0..=MAX_HEADERS {
                let trailer = read_crlf_line(client, MAX_HEAD.saturating_sub(trailer_bytes))?
                    .ok_or_else(malformed)?;
                if trailer.is_empty() {
                    server.write_all(b"0\r\n\r\n")?;
                    return Ok(());
                }
                trailer_bytes = trailer_bytes.saturating_add(trailer.len() + 2);
                if trailer_bytes > MAX_HEAD {
                    return Err(malformed());
                }
            }
            return Err(malformed());
        }
        write!(server, "{size:x}\r\n")?;
        let copied = io::copy(&mut Read::take(&mut *client, size), server)?;
        if copied != size {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        let mut crlf = [0u8; 2];
        client.read_exact(&mut crlf)?;
        if crlf != *b"\r\n" {
            return Err(malformed());
        }
        server.write_all(b"\r\n")?;
    }
}

/// Read the upstream's response status line, skipping interim 1xx header
/// blocks (except 101) so the logged status is the final response's while
/// relaying every byte unchanged.
fn read_response_head(server: &mut impl BufRead) -> io::Result<(Vec<u8>, Option<u16>)> {
    const MAX_INTERIM: usize = 8;
    let mut preamble = read_line_capped(server, MAX_HEAD)?;
    let mut status = parse_status_code(&preamble);
    let mut interim = 0usize;
    while let Some(code) = status
        && (100..200).contains(&code)
        && code != 101
        && interim < MAX_INTERIM
        && preamble.len() < MAX_HEAD
    {
        interim += 1;
        let mut ended = false;
        while preamble.len() < MAX_HEAD {
            let line = read_line_capped(server, MAX_HEAD - preamble.len())?;
            if line.is_empty() {
                break;
            }
            let blank = line == b"\r\n" || line == b"\n";
            preamble.extend_from_slice(&line);
            if blank {
                ended = true;
                break;
            }
        }
        if !ended || preamble.len() >= MAX_HEAD {
            break;
        }
        let next = read_line_capped(server, MAX_HEAD - preamble.len())?;
        status = parse_status_code(&next);
        preamble.extend_from_slice(&next);
    }
    Ok((preamble, status))
}

fn parse_status_code(line: &[u8]) -> Option<u16> {
    line.strip_prefix(b"HTTP/")
        .and_then(|rest| rest.split(|byte| *byte == b' ').nth(1))
        .and_then(|code| std::str::from_utf8(code).ok())
        .and_then(|code| code.parse::<u16>().ok())
}

pub fn hop_by_hop(name: &str) -> bool {
    const HOP_BY_HOP: [&str; 9] = [
        "connection",
        "keep-alive",
        "proxy-authenticate",
        "proxy-authorization",
        "proxy-connection",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
    ];
    HOP_BY_HOP.iter().any(|hop| name.eq_ignore_ascii_case(hop))
}

/// Read an HTTP request head from a buffered reader up to `\r\n\r\n` or
/// `\n\n`, capped at [`MAX_HEAD`]. Returns `Ok(None)` on EOF or overflow.
fn read_head(reader: &mut impl BufRead) -> io::Result<Option<Vec<u8>>> {
    let mut bytes = Vec::with_capacity(256);
    while bytes.len() < MAX_HEAD {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return Ok(None);
        }
        let room = MAX_HEAD - bytes.len();
        let slice = &available[..available.len().min(room)];
        let mut consumed = 0;
        let mut found = false;
        for &byte in slice {
            bytes.push(byte);
            consumed += 1;
            if bytes.ends_with(b"\r\n\r\n") || bytes.ends_with(b"\n\n") {
                found = true;
                break;
            }
        }
        reader.consume(consumed);
        if found {
            return Ok(Some(bytes));
        }
    }
    Ok(None)
}

/// Read one `\n`-terminated line from a buffered reader, up to `limit` bytes.
fn read_line_capped(reader: &mut impl BufRead, limit: usize) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::with_capacity(64.min(limit));
    while bytes.len() < limit {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            break;
        }
        let room = limit - bytes.len();
        let slice = &available[..available.len().min(room)];
        if let Some(pos) = slice.iter().position(|&byte| byte == b'\n') {
            bytes.extend_from_slice(&slice[..=pos]);
            reader.consume(pos + 1);
            break;
        }
        bytes.extend_from_slice(slice);
        let len = slice.len();
        reader.consume(len);
    }
    Ok(bytes)
}

/// Read one strict CRLF-terminated line (returning the bytes before `\r\n`),
/// rejecting bare CR, bare LF, EOF, or lines exceeding `limit` bytes.
fn read_crlf_line(reader: &mut impl BufRead, limit: usize) -> io::Result<Option<Vec<u8>>> {
    let line = read_line_capped(reader, limit)?;
    let Some(content) = line.strip_suffix(b"\r\n") else {
        return Ok(None);
    };
    if content.contains(&b'\r') || content.contains(&b'\n') {
        return Ok(None);
    }
    Ok(Some(content.to_vec()))
}

fn timed_out(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

/// A head with only CRLF line endings. httparse accepts bare LF, so this
/// framing check is done on the bytes; a folded header it rejects itself.
fn head_well_formed(head: &[u8]) -> bool {
    head.iter().enumerate().all(|(index, byte)| match byte {
        b'\n' => index > 0 && head[index - 1] == b'\r',
        b'\r' => head.get(index + 1) == Some(&b'\n'),
        _ => true,
    })
}

/// A system resolver may not return. Its worker holds only the name and
/// lookup parameters; cancellation discards its result without dialing.
fn lookup(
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
            let resolved = if checked {
                network::resolve(&host, port)
            } else {
                let addresses: Vec<SocketAddr> = (host.as_str(), port)
                    .to_socket_addrs()
                    .map(|addresses| addresses.collect())
                    .unwrap_or_default();
                if addresses.is_empty() {
                    Err(network::ResolveError::Unresolved)
                } else {
                    Ok(addresses)
                }
            };
            let _ = send.send(resolved);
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
fn dial(addresses: &[SocketAddr], connection: &Connection) -> Option<TcpStream> {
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
        connection.clear_server();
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
    #[cfg(target_os = "macos")]
    let creation = crate::core::process::fork_guard();
    #[cfg(target_os = "linux")]
    let flags = SockFlag::SOCK_CLOEXEC | SockFlag::SOCK_NONBLOCK;
    #[cfg(target_os = "macos")]
    let flags = SockFlag::empty();
    let server = TcpStream::from(socket(domain, SockType::Stream, flags, None).ok()?);
    #[cfg(target_os = "macos")]
    {
        use nix::fcntl::{FcntlArg, FdFlag, fcntl};
        // Process creation is excluded until CLOEXEC is set.
        fcntl(&server, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC)).ok()?;
        drop(creation);
        server.set_nonblocking(true).ok()?;
    }
    connection.set_server(&server).ok()?;
    let pending = match connect(server.as_raw_fd(), &SockaddrStorage::from(address)) {
        Ok(()) => false,
        Err(nix::errno::Errno::EINPROGRESS) => true,
        Err(_) => return None,
    };
    if pending {
        loop {
            if connection.cancelled() {
                return None;
            }
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .filter(|duration| !duration.is_zero())?;
            let wait = remaining.min(Duration::from_millis(100));
            let timeout = PollTimeout::try_from(wait.max(Duration::from_millis(1)))
                .expect("100 ms timeout fits poll");
            let mut ready = [PollFd::new(server.as_fd(), PollFlags::POLLOUT)];
            match poll(&mut ready, timeout) {
                Ok(0) | Err(nix::errno::Errno::EINTR) => continue,
                Err(_) => return None,
                Ok(_) => break,
            }
        }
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
        let elapsed = activity
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .elapsed();
        let Some(remaining) = IDLE_TIMEOUT.checked_sub(elapsed) else {
            return CopyEnd::Idle;
        };
        // Long socket receive timeouts can be rounded up by Linux's timer
        // wheel. Poll waits on the shared deadline without that rounding.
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
        *activity.lock().unwrap_or_else(PoisonError::into_inner) = Instant::now();
    }
}

/// Both sockets are interrupted on failure, including the peer's writer.
/// Ordinary EOF closes only the destination's upload half.
fn tunnel(client: &UnixStream, server: TcpStream, log: &AuditLog, host: &str) {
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

fn respond(client: &mut Client, code: u16) -> io::Result<()> {
    let framing = if code == 200 {
        ""
    } else {
        "Content-Length: 0\r\nConnection: close\r\n"
    };
    client.write_all(format!("HTTP/1.1 {code} {}\r\n{framing}\r\n", phrase(code)).as_bytes())?;
    client.flush()
}

fn phrase(code: u16) -> &'static str {
    match code {
        200 => "Connection Established",
        400 => "Bad Request",
        403 => "Forbidden",
        417 => "Expectation Failed",
        502 => "Bad Gateway",
        _ => "Service Unavailable",
    }
}

/// Log a refusal and answer it with its reason (Egress proxy, Refusal
/// responses). The reason is one of the spec's fixed tokens, so nothing the
/// box sent, not even the host, reaches the header or the body.
/// `method` is the parsed request's, `None` when the refusal comes before
/// a request parsed. Only a parsed request other than `HEAD` gets the text
/// body: a HEAD response ends at its head (RFC 9110, 9.3.2), and an
/// unparsed request may have been a HEAD.
fn refuse(
    client: &mut Client,
    log: &AuditLog,
    host: &str,
    method: Option<&str>,
    code: u16,
    reason: &'static str,
) {
    refuse_with(client, log, host, method, None, code, reason)
}

/// A route request's log fields: its method, its path without the query,
/// and the upstream's status, null when none arrived.
fn route_fields(request: &Plain, status: Option<u16>) -> serde_json::Value {
    let path = request
        .target
        .split_once('?')
        .map_or(request.target.as_str(), |(path, _)| path);
    serde_json::json!({ "method": request.method, "path": path, "status": status })
}

/// [`refuse`], its log line carrying a route request's `fields`.
fn refuse_with(
    client: &mut Client,
    log: &AuditLog,
    host: &str,
    method: Option<&str>,
    fields: Option<serde_json::Value>,
    code: u16,
    reason: &'static str,
) {
    if record(log, host, "refused", reason, fields).is_err() {
        return;
    }
    let response = refusal(method, code, reason);
    if client.write_all(response.as_bytes()).is_ok() {
        client.finish();
    }
}

/// The response for a refusal of `reason`; `method` is the parsed
/// request's, if any.
fn refusal(method: Option<&str>, code: u16, reason: &str) -> String {
    let error = match reason {
        "not allowlisted"
        | "route"
        | "route scope"
        | "port not allowed"
        | "login lapsed"
        | "login credential query" => "http_request_denied",
        "malformed request" | "ambiguous framing" | "expectation unsupported" => {
            "http_request_error"
        }
        "resolve failed" => "dns_error",
        "connection cap" => "proxy_internal_response",
        // `ip literal` and a refused address's class.
        _ => "destination_ip_prohibited",
    };
    // A HEAD's Content-Length must be its GET's (RFC 9110, 8.6), so a
    // refused HEAD sends none; `Connection: close` ends it.
    let (framing, body) = match method {
        None => ("Content-Length: 0\r\n".to_string(), String::new()),
        Some("HEAD") => (String::new(), String::new()),
        Some(_) => {
            let body = format!(
                "The pinfold sandbox refused this request: {reason}.\n\
                 Allowed hosts and routes are set on the host, in pinfold's \
                 configuration; nothing inside the box can change them.\n"
            );
            let framing = format!(
                "Content-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\n",
                body.len()
            );
            (framing, body)
        }
    };
    format!(
        "HTTP/1.1 {code} {}\r\n\
         Proxy-Status: pinfold; error={error}; details=\"{reason}\"\r\n\
         {framing}Connection: close\r\n\r\n{body}",
        phrase(code),
    )
}

/// The box's side of one exchange: its socket, or TLS the proxy ends on it.
enum Client<'a> {
    Plain(BufReader<&'a mut UnixStream>),
    Tls(Box<BufReader<StreamOwned<ServerConnection, BoxSide<'a>>>>),
}

/// The box's socket under TLS, its writes on the idle deadline as a plain
/// client's are, including rustls's writes while reading or flushing.
struct BoxSide<'a>(&'a mut UnixStream);

impl Read for BoxSide<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.0.read(buffer)
    }
}

impl Write for BoxSide<'_> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        let result = Deadline(self.0.as_fd(), IDLE_TIMEOUT).write(buffer);
        // rustls can defer a write error and write again; a shut socket
        // fails that at once, as DeadlineStream's dropped handle does.
        if result.is_err() {
            let _ = self.0.shutdown(std::net::Shutdown::Both);
        }
        result
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<'a> Client<'a> {
    fn plain(socket: &'a mut UnixStream) -> Self {
        Self::Plain(BufReader::new(socket))
    }

    fn tls(stream: StreamOwned<ServerConnection, BoxSide<'a>>) -> Self {
        Self::Tls(Box::new(BufReader::new(stream)))
    }

    fn into_buffer(self) -> Vec<u8> {
        match self {
            Client::Plain(reader) => reader.buffer().to_vec(),
            Client::Tls(reader) => reader.buffer().to_vec(),
        }
    }

    fn socket(&self) -> &UnixStream {
        match self {
            Client::Plain(reader) => reader.get_ref(),
            Client::Tls(reader) => reader.get_ref().sock.0,
        }
    }

    /// End the box's side for writing: TLS's close_notify, then the
    /// socket's write half.
    fn finish(&mut self) {
        if let Client::Tls(reader) = self {
            let stream = reader.get_mut();
            stream.conn.send_close_notify();
            let _ = stream.flush();
        }
        let _ = self.socket().shutdown(Shutdown::Write);
    }
}

impl Read for Client<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        match self {
            Client::Plain(reader) => reader.read(buffer),
            Client::Tls(reader) => reader.read(buffer),
        }
    }
}

impl BufRead for Client<'_> {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        match self {
            Client::Plain(reader) => reader.fill_buf(),
            Client::Tls(reader) => reader.fill_buf(),
        }
    }

    fn consume(&mut self, amount: usize) {
        match self {
            Client::Plain(reader) => reader.consume(amount),
            Client::Tls(reader) => reader.consume(amount),
        }
    }
}

/// Every write to the box takes the idle deadline.
impl Write for Client<'_> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        match self {
            Client::Plain(reader) => Deadline(reader.get_ref().as_fd(), IDLE_TIMEOUT).write(buffer),
            Client::Tls(reader) => reader.get_mut().write(buffer),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Client::Plain(_) => Ok(()),
            Client::Tls(reader) => reader.get_mut().flush(),
        }
    }
}

/// Append one decision as a JSON line. A route decision also names the
/// method, the request path and the upstream status. No header value is ever
/// written.
fn record(
    log: &AuditLog,
    host: &str,
    decision: &str,
    reason: &str,
    route: Option<serde_json::Value>,
) -> io::Result<()> {
    record_at(log, now(), host, decision, reason, route)
}

/// [`record`] for a decision made at `time`.
fn record_at(
    log: &AuditLog,
    time: u64,
    host: &str,
    decision: &str,
    reason: &str,
    route: Option<serde_json::Value>,
) -> io::Result<()> {
    if !log.has_log {
        return Ok(());
    }
    let mut entry = serde_json::json!({
        "time": rfc3339(time as i64),
        "host": host,
        "decision": decision,
        "reason": reason,
    });
    if let (Some(entry), Some(serde_json::Value::Object(route))) = (entry.as_object_mut(), route) {
        entry.extend(route);
    }
    let mut line = entry.to_string();
    line.push('\n');
    let mut state = log.state.lock().unwrap_or_else(PoisonError::into_inner);
    if state.failure.is_none() {
        return Err(io::Error::other("egress audit log failed"));
    }
    let written = state
        .file
        .as_mut()
        .ok_or_else(|| io::Error::other("egress audit log closed"))
        .and_then(|file| {
            // fstat the held descriptor so external size changes are observed.
            let bytes = file
                .metadata()?
                .len()
                .checked_add(line.len() as u64)
                .ok_or_else(|| io::Error::other("egress audit log size overflow"))?;
            if bytes > MAX_LOG_BYTES {
                return Err(io::Error::other("egress audit log is full"));
            }
            file.write_all(line.as_bytes())
        });
    if written.is_err() {
        if let Some(failure) = state.failure.take() {
            let _ = failure.send(());
        }
        return Err(io::Error::other("egress audit log failed"));
    }
    Ok(())
}

struct AuditState {
    file: Option<File>,
    failure: Option<oneshot::Sender<()>>,
}

/// The append lock also latches the first failure and notifies the owner.
/// The worker's exit drops the notification, which ends recording too.
struct AuditLog {
    /// `false` for a build, which keeps no log.
    has_log: bool,
    state: Mutex<AuditState>,
}

impl AuditLog {
    /// Drop the owner's notification without reporting a failed append.
    fn close(&self) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.failure.take();
        state.file.take();
    }

    /// Latch a failure no append reported, notifying the owner.
    fn fail(&self) {
        if let Some(failure) = self
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .failure
            .take()
        {
            let _ = failure.send(());
        }
    }

    fn failed(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .failure
            .is_none()
    }
}
