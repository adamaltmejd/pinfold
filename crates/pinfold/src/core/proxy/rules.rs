//! Egress allowlist, route matching, scope checks, and login sanitization.

use std::collections::BTreeMap;
use std::io;
use std::sync::Arc;

use rustls::ServerConfig;

use super::http::Plain;
use crate::core::login;
use crate::core::plan::{Egress, Route, Target, Values};
use crate::core::{ca, network};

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

pub(super) struct Rules {
    pub allow: Allow,
    /// Lowercased names of plain routes, served over plain HTTP, mapped to
    /// where they lead.
    pub routes: BTreeMap<String, Upstream>,
    /// Lowercased routed hosts, served over TLS the proxy terminates.
    pub routed: BTreeMap<String, Upstream>,
    /// The box-side TLS server for routed hosts; `None` without one.
    pub server: Option<Arc<ServerConfig>>,
}

/// The names the proxy lets out, before its address checks.
pub(super) enum Allow {
    /// A box's allowlist, lowercased: a name, or `.name` for the name and
    /// its subdomains.
    Listed(Vec<String>),
    /// Any name. Only [`super::start_build`] serves it, so no box spec reaches it.
    Any,
}

#[derive(Clone, Default)]
pub(super) struct Scope {
    pub methods: Vec<String>,
    pub paths: Vec<String>,
}

/// A route's upstream. No `Debug`: an injected header holds a credential.
pub(super) enum Upstream {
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
    pub(super) fn scope(&self) -> Option<&Scope> {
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
    pub(super) fn new(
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
                    let served = login.resolve(values).map_err(|error| {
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
                // rustls 0.23.49 deprecated ring::default_provider for lacking post-quantum;
                // revisit if ARCHITECTURE.md switches TLS crypto away from ring.
                #[allow(deprecated)]
                let provider = rustls::crypto::ring::default_provider().into();
                let mut config = ServerConfig::builder_with_provider(provider)
                    .with_safe_default_protocol_versions()
                    .map_err(|error| io::Error::other(format!("box TLS server: {error}")))?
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

    pub(super) fn allows(&self, host: &str) -> bool {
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

/// Enforce optional method and segment-boundary path-prefix rules on a
/// route. Refuses raw or percent-encoded traversal characters (`..`, `.`,
/// `//`, `\`, `%2e`, `%2f`, `%5c`, NUL/CTL) so upstream decoding cannot
/// escape an allowed prefix.
pub(super) fn check_scope(scope: &Scope, request: &Plain) -> Result<(), (u16, &'static str)> {
    if !scope.methods.is_empty() && !scope.methods.iter().any(|m| m == &request.method) {
        return Err((403, "route scope"));
    }
    if scope.paths.is_empty() {
        return Ok(());
    }
    let path = request.target.split('?').next().unwrap_or("");
    if !path.starts_with('/') || path.contains("//") || path.contains(['\\', ';']) {
        return Err((403, "route scope"));
    }
    let mut bytes = path.bytes();
    while let Some(byte) = bytes.next() {
        if byte < 0x20 || byte == 0x7f {
            return Err((403, "route scope"));
        }
        if byte == b'%' {
            let decoded = hex_escape(&mut bytes).ok_or((400, "malformed request"))?;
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
pub(super) fn login_removals(request: &Plain) -> Result<Vec<&str>, (u16, &'static str)> {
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
    Ok(request
        .headers
        .iter()
        .filter_map(|(name, _)| {
            (CREDENTIALS
                .iter()
                .any(|known| name.eq_ignore_ascii_case(known))
                || name
                    .get(..6)
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case("proxy-")))
            .then_some(name.as_str())
        })
        .collect())
}

fn hex_escape(bytes: &mut std::str::Bytes<'_>) -> Option<u8> {
    let high = char::from(bytes.next()?).to_digit(16)?;
    let low = char::from(bytes.next()?).to_digit(16)?;
    Some((high * 16 + low) as u8)
}

/// Decode query bytes once, including strict escapes in parameter values.
fn query_decode(value: &str) -> Option<Vec<u8>> {
    let mut decoded = Vec::with_capacity(value.len());
    let mut bytes = value.bytes();
    while let Some(byte) = bytes.next() {
        decoded.push(match byte {
            b'%' => hex_escape(&mut bytes)?,
            b'+' => b' ',
            _ => byte,
        });
    }
    Some(decoded)
}
