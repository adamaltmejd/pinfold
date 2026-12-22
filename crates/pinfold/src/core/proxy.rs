//! The per-box egress proxy.

mod audit;
mod dial;
mod http;
mod rules;

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, BufReader, Cursor, Write};
use std::net::{Shutdown, TcpStream};
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak, mpsc};
use std::thread;
use std::time::Duration;

use rustls::{ServerConnection, StreamOwned};
use tokio::sync::oneshot;

use self::audit::{AuditLog, AuditState, MAX_PENDING_REFUSALS, Refusals, log_refused, record};
use self::dial::{DeadlineStream, client_hello, dial, dial_tls, lookup, resolve_checked, tunnel};
use self::http::{
    BoxSide, Client, Plain, forward, parse_head, parse_origin, parse_plain, refusal, refuse,
    refuse_with, route_fields,
};
use self::rules::{Allow, Rules, Upstream, check_scope, login_removals};
use crate::core::login;
use crate::core::plan::{Egress, Values};
use crate::core::{ca, network, now, runs};
use crate::init::{Deadline, MAX_RELAYS};

pub use self::http::hop_by_hop;
pub use self::rules::{NO_PROXY, bypassed};

/// The loopback URL clients reach through `pinfold init`'s relay.
pub const PROXY_URL: &str = "http://127.0.0.1:3128";

/// How long the proxy waits for the next bytes of a request head or
/// ClientHello.
const HEADER_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a forwarded body may go without data, or a tunnel with no
/// bytes in either direction, before the proxy closes it.
const IDLE_TIMEOUT: Duration = Duration::from_secs(300);

/// The owner's own bound, since box work can open vsock itself. Twice the
/// guest's, so a full set of new relays fits beside one still closing here.
const MAX_CONNECTIONS: usize = 2 * MAX_RELAYS;

/// A proxy's listener, request workers and in-memory credentials.
pub struct Server {
    pub failure: oneshot::Receiver<()>,
    control: Arc<Control>,
    worker: Option<thread::JoinHandle<io::Result<()>>>,
}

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

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

impl Control {
    fn stop(&self) {
        self.cancelled.store(true, Ordering::Release);
        for connection in lock(&self.connections).iter().filter_map(Weak::upgrade) {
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
        if let Some(server) = lock(&self.server).as_ref() {
            let _ = server.shutdown(Shutdown::Both);
        }
    }

    fn set_server(&self, server: &TcpStream) -> io::Result<()> {
        let mut slot = lock(&self.server);
        if self.cancelled() {
            let _ = server.shutdown(Shutdown::Both);
            return Err(io::ErrorKind::Interrupted.into());
        }
        *slot = Some(server.try_clone()?);
        Ok(())
    }
}

/// Where guest connections arrive: VZ's listener handing over one stream per
/// connection through a [`Handoff`], and when it refused others.
pub struct Incoming(mpsc::Receiver<UnixStream>, Refusals);

/// How VZ's listener hands each connection to the proxy, never blocking
/// VZ's queue. Past the connection cap of waiting connections it refuses
/// one itself, with the proxy's 503 written nonblocking, and the proxy
/// logs the refusal.
#[derive(Clone)]
pub struct Handoff {
    sender: mpsc::SyncSender<UnixStream>,
    refused: Refusals,
}

pub fn handoff() -> (Incoming, Handoff) {
    let (sender, receiver) = mpsc::sync_channel(MAX_CONNECTIONS);
    let refused = Refusals::default();
    (
        Incoming(receiver, refused.clone()),
        Handoff { sender, refused },
    )
}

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
                let mut pending = lock(&self.refused);
                if pending.len() <= MAX_PENDING_REFUSALS {
                    pending.push(now());
                }
                true
            }
            Err(mpsc::TrySendError::Disconnected(_)) => false,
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
    let worker =
        thread::Builder::new().spawn(move || serve(listener, rules, log, worker_control))?;
    Ok(Server {
        failure: failed,
        control,
        worker: Some(worker),
    })
}

fn serve(
    listener: Incoming,
    rules: Arc<Rules>,
    log: Arc<AuditLog>,
    control: Arc<Control>,
) -> io::Result<()> {
    let Incoming(receiver, refused) = listener;
    let mut workers: Vec<thread::JoinHandle<()>> = Vec::new();
    let accepted: io::Result<()> = (|| {
        while !control.cancelled.load(Ordering::Acquire) && !log.failed() {
            for worker in workers.extract_if(.., |worker| worker.is_finished()) {
                worker
                    .join()
                    .map_err(|_| io::Error::other("proxy request worker panicked"))?;
            }
            log_refused(&refused, &log);
            let mut client = match receiver.recv_timeout(Duration::from_millis(100)) {
                Ok(client) => client,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(io::Error::other("the proxy's connection source closed"));
                }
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
                let mut connections = lock(&control.connections);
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
    drop(receiver);
    control.stop();
    let mut joined = Ok(());
    for worker in workers {
        if worker.join().is_err() {
            joined = Err(io::Error::other("proxy request worker panicked"));
        }
    }
    // The owner's notification sees the worker's exit, which ends
    // recording.
    let mut state = lock(&log.state);
    state.failure.take();
    state.file.take();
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
        let Client::Plain(reader) = client else {
            unreachable!("CONNECT is parsed on a plain client");
        };
        let leftover = reader.buffer().to_vec();
        return connect(&mut socket, &leftover, rules, log, &target, connection);
    }
    match parse_plain(&method, version, &target, &headers) {
        Ok(request) => plain(&mut client, rules, log, &request, connection),
        Err(reason) => refuse(&mut client, log, "", None, 400, reason),
    }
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
    let handshake = (|| -> Result<ServerConnection, ()> {
        let mut server = match accepted.into_connection(config) {
            Ok(server) => server,
            Err((_, mut alert)) => {
                let _ = alert.write_all(&mut side);
                return Err(());
            }
        };
        let mut pending = Cursor::new(&trailing);
        while pending.position() < trailing.len() as u64 {
            if server.read_tls(&mut pending).is_err() || server.process_new_packets().is_err() {
                return Err(());
            }
        }
        while server.is_handshaking() {
            if server.complete_io(&mut side).is_err() {
                return Err(());
            }
        }
        Ok(server)
    })();
    let Ok(server) = handshake else {
        let _ = record(log, host, "closed", "tls handshake", None);
        return;
    };
    let client = &mut Client::Tls(Box::new(BufReader::new(StreamOwned::new(server, side))));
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
    let mut remove = Vec::new();
    if let Some(scope) = upstream.scope() {
        if let Err((status, reason)) = check_scope(scope, request) {
            return deny(client, status, reason);
        }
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
    if matches!(
        upstream,
        Upstream::Inject { login: true, .. } | Upstream::Codex { .. }
    ) {
        match login_removals(request) {
            Ok(login) => remove.extend(login),
            Err((status, reason)) => {
                return deny(client, status, reason);
            }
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
