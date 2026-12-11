//! HTTP/1.1 head parsing, chunked forwarding, response framing, and client I/O.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::Shutdown;
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;

use rustls::{ServerConnection, StreamOwned};

use super::IDLE_TIMEOUT;
use super::audit::{AuditLog, record};
use super::dial::timed_out;
use crate::core::network;
use crate::init::Deadline;

/// One request head, or an upstream's status line. The cap only keeps a
/// client or upstream from growing the buffer without bound.
const MAX_HEAD: usize = 8 * 1024;

const MAX_HEADERS: usize = 64;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Body {
    Length(u64),
    Chunked,
}

pub(super) struct Plain {
    pub method: String,
    /// The minor version: httparse yields 0 or 1.
    pub version: u8,
    /// Origin-form target for the upstream server.
    pub target: String,
    /// The authority from the absolute-form target, for the Host header.
    pub authority: String,
    pub host: String,
    /// The authority's port; 80 when it names none.
    pub port: u16,
    /// The headers to forward, hop-by-hop and Connection-nominated headers
    /// removed.
    pub headers: Vec<(String, String)>,
    /// The request body framing: Content-Length or HTTP/1.1 chunked.
    pub body: Body,
    /// An HTTP/1.1 request's `Expect`: `Some(true)` when every member is
    /// `100-continue`, which the proxy answers itself; `Some(false)` is
    /// refused 417.
    pub expect: Option<bool>,
}

/// Read one head and return its method, minor version, target and headers,
/// or `None` once it is refused or the read fails. One parse for every
/// head; httparse rejects a folded header, a fourth token on the request
/// line and more than MAX_HEADERS headers.
#[allow(clippy::type_complexity)]
pub(super) fn parse_head(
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
    // httparse accepts bare LF, so require CRLF line endings here.
    let head = head.as_slice();
    if !head.iter().enumerate().all(|(index, byte)| match byte {
        b'\n' => index > 0 && head[index - 1] == b'\r',
        b'\r' => head.get(index + 1) == Some(&b'\n'),
        _ => true,
    }) {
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

/// Parse and check a plain HTTP request head. The error is the 400's log
/// reason: not absolute-form, `https`, userinfo, ambiguous framing or an
/// invalid header.
pub(super) fn parse_plain(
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
pub(super) fn parse_origin(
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
pub(super) fn forward(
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

pub(super) fn respond(client: &mut Client, code: u16) -> io::Result<()> {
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
pub(super) fn refuse(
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
pub(super) fn route_fields(request: &Plain, status: Option<u16>) -> serde_json::Value {
    let path = request.target.split('?').next().unwrap_or("");
    serde_json::json!({ "method": request.method, "path": path, "status": status })
}

/// [`refuse`], its log line carrying a route request's `fields`.
pub(super) fn refuse_with(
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
pub(super) fn refusal(method: Option<&str>, code: u16, reason: &str) -> String {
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
pub(super) enum Client<'a> {
    Plain(BufReader<&'a mut UnixStream>),
    Tls(Box<BufReader<StreamOwned<ServerConnection, BoxSide<'a>>>>),
}

/// The box's socket under TLS, its writes on the idle deadline as a plain
/// client's are, including rustls's writes while reading or flushing.
pub(super) struct BoxSide<'a>(pub &'a mut UnixStream);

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
    pub(super) fn plain(socket: &'a mut UnixStream) -> Self {
        Self::Plain(BufReader::new(socket))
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
