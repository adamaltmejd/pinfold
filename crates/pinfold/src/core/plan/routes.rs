//! Egress route definitions, login providers, header/target checks, and resolution.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fmt;

use serde::{Deserialize, Serialize};

use super::sources::{Source, Values, unset};
use super::{base64, invalid};
use crate::core::{network, proxy};

/// The release redirect targets a github login route allows exactly, as
/// `gh release download` follows them. They carry their own signature, so
/// the proxy passes them through and adds no credential.
pub const GITHUB_REDIRECTS: [&str; 2] = [
    "release-assets.githubusercontent.com",
    "codeload.github.com",
];

/// One name the proxy serves for a route: a routed host, which the box
/// reaches by its real name over TLS the proxy terminates, or a plain
/// route's own label, served over plain HTTP.
pub struct Serving {
    /// Lowercased for a routed host.
    pub name: String,
    pub routed: bool,
    /// The origin the proxy dials, or a host service's `host:port`.
    pub to: String,
    /// Put before each request's path.
    pub base_path: &'static str,
}

/// What a route sends at a host it serves, to compare two routes that
/// share one.
#[derive(PartialEq)]
pub(super) enum Credential<'a> {
    Inject(&'a BTreeMap<String, Header>),
    Login {
        header: &'static str,
        prefix: &'static str,
        from: Option<&'a str>,
    },
    HostCodex,
    None,
}

impl Route {
    /// The names this route is served at.
    pub fn serving(&self, label: &str) -> Result<Vec<Serving>, String> {
        let plain = |to: &str| {
            vec![Serving {
                name: label.to_string(),
                routed: false,
                to: to.to_string(),
                base_path: "",
            }]
        };
        match self {
            Route::Address(address) => Ok(plain(address)),
            Route::Inject(inject) => {
                let target = inject.check()?;
                if !target.https {
                    return Ok(plain(&inject.to));
                }
                // The box reaches the host on 443, by a name the leaf carries.
                if target.port != 443
                    || network::literal(&target.host).is_some()
                    || target.host.ends_with('.')
                {
                    return Err(invalid(format!(
                        "route {label:?}: an https `to` must name a host, without a trailing dot, on port 443"
                    )));
                }
                Ok(vec![Serving {
                    name: target.host.to_ascii_lowercase(),
                    routed: true,
                    to: inject.to.clone(),
                    base_path: "",
                }])
            }
            Route::Login(login) => login.served(),
        }
    }

    pub(super) fn scope_key(&self) -> (&[String], &[String]) {
        match self {
            Route::Address(_) => (&[], &[]),
            Route::Inject(inject) => (&inject.methods, &inject.paths),
            Route::Login(login) => (&login.methods, &login.paths),
        }
    }

    pub(super) fn credential(&self) -> Result<Credential<'_>, String> {
        Ok(match self {
            Route::Address(_) => Credential::None,
            Route::Inject(inject) => Credential::Inject(&inject.headers),
            Route::Login(login) if login.uses_host_codex() => Credential::HostCodex,
            Route::Login(login) => {
                let (header, prefix) = login.header()?;
                Credential::Login {
                    header,
                    prefix,
                    from: login.from.as_deref(),
                }
            }
        })
    }
}

/// Where a route name leads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum Route {
    /// `host:port`: a host service.
    Address(String),
    /// `{ "to": ORIGIN, "headers": {…} }`: the proxy dials `to` and adds the
    /// headers from the launch's [`Values`].
    Inject(Inject),
    /// `{ "login": HARNESS, "provider"?: P, "from"?: VAR, "to"?: ORIGIN }`:
    /// the proxy dials the harness's origin with the harness's own headers.
    Login(Login),
}

// By hand so an unknown key is refused by name: untagged reports only that
// no variant matched. A `login` key picks [`Login`], else [`Inject`].
impl<'de> Deserialize<'de> for Route {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = Route;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a host:port string or a route object")
            }

            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Route, E> {
                Ok(Route::Address(value.to_string()))
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Route, A::Error> {
                use serde::de::Error;
                // A number is caught before the JSON conversion, which turns
                // TOML's inf and nan into null, read as an absent key. Every
                // route key but `headers` takes a string or null, so a wrong
                // type is refused here, naming the key.
                #[derive(Deserialize)]
                #[serde(untagged)]
                enum Item {
                    Number(#[allow(dead_code)] f64),
                    Other(serde_json::Value),
                }
                let mut object = serde_json::Map::new();
                while let Some(key) = map.next_key::<String>()? {
                    let value = match map.next_value()? {
                        Item::Number(_) => None,
                        Item::Other(value) => Some(value),
                    };
                    match value {
                        Some(value) if key == "headers" => object.insert(key, value),
                        Some(value @ serde_json::Value::Array(_))
                            if matches!(key.as_str(), "methods" | "paths") =>
                        {
                            object.insert(key, value)
                        }
                        Some(value @ (serde_json::Value::String(_) | serde_json::Value::Null))
                            if !matches!(key.as_str(), "methods" | "paths") =>
                        {
                            object.insert(key, value)
                        }
                        _ => {
                            let expected = match key.as_str() {
                                "headers" => "a map",
                                "methods" | "paths" => "an array",
                                _ => "a string",
                            };
                            return Err(A::Error::custom(format!(
                                "route key `{key}`: invalid type, expected {expected}"
                            )));
                        }
                    };
                }
                let login = object.contains_key("login");
                let parse = |object| {
                    let value = serde_json::Value::Object(object);
                    if login {
                        serde_json::from_value(value).map(Route::Login)
                    } else {
                        serde_json::from_value(value).map(Route::Inject)
                    }
                };
                // serde quotes a misplaced value, which may be a literal
                // token: the refusal comes from a copy with every string and
                // number blanked, which fails at the same key.
                parse(object.clone()).map_err(|_| match parse(blank(object)) {
                    Err(error) => A::Error::custom(error),
                    Ok(_) => A::Error::custom("invalid route"),
                })
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

fn blank(
    object: serde_json::Map<String, serde_json::Value>,
) -> serde_json::Map<String, serde_json::Value> {
    use serde_json::Value;
    fn value(item: Value) -> Value {
        match item {
            Value::String(_) => Value::String("…".into()),
            Value::Number(_) => Value::Number(0.into()),
            Value::Array(items) => Value::Array(items.into_iter().map(value).collect()),
            Value::Object(object) => Value::Object(blank(object)),
            other => other,
        }
    }
    object
        .into_iter()
        .map(|(key, item)| (key, value(item)))
        .collect()
}

/// A login route: the token stays in the proxy's process and pinfold
/// supplies the origin, the headers and what the box's harness needs to use
/// the route.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Login {
    /// The agent the login belongs to.
    pub login: String,
    /// pi's provider, one of [`PI_PROVIDERS`]; only pi names one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// The token's [`Source`]. claude, github and pi need one; codex takes
    /// none: its token comes from the host helper.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub from: Option<String>,
    /// The origin to dial instead of the harness's own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    /// Optional HTTP method allowlist (e.g., `["GET", "POST"]`).
    #[serde(
        default,
        deserialize_with = "scope_list",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub methods: Vec<String>,
    /// Optional segment-boundary path prefix allowlist (e.g., `["/v1"]`).
    #[serde(
        default,
        deserialize_with = "scope_list",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub paths: Vec<String>,
}

/// An injecting route: the credential stays in the proxy's process.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Inject {
    /// An `http://` or `https://` origin.
    pub to: String,
    #[serde(default)]
    pub headers: BTreeMap<String, Header>,
    /// Optional HTTP method allowlist (e.g., `["GET", "POST"]`).
    #[serde(
        default,
        deserialize_with = "scope_list",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub methods: Vec<String>,
    /// Optional segment-boundary path prefix allowlist (e.g., `["/v1"]`).
    #[serde(
        default,
        deserialize_with = "scope_list",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub paths: Vec<String>,
}

/// One injected header: `prefix` then the value of its [`Source`]. Only
/// the variable's name or the reference is ever written down.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Header {
    pub from: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub prefix: String,
}

/// A key that is present holds a string: an explicit null is refused,
/// never read as absent.
fn present<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    String::deserialize(deserializer).map(Some)
}

/// A present route scope list must be non-empty; normalize order and duplicates
/// so equality, shared-host checks and launch records agree.
fn scope_list<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Vec<String>, D::Error> {
    let mut values = Vec::<String>::deserialize(deserializer)?;
    if values.is_empty() {
        return Err(serde::de::Error::custom("must not be empty"));
    }
    values.sort();
    values.dedup();
    Ok(values)
}

impl Header {
    pub fn source(&self) -> Result<Source, &'static str> {
        Source::declared(&self.from)
    }
}

/// An absolute URL's origin, parsed: an injecting route's `to`, or a plain
/// HTTP request's target.
#[derive(Debug, Clone)]
pub struct Target {
    pub https: bool,
    pub host: String,
    pub port: u16,
    /// `to`'s authority, for the upstream Host header.
    pub authority: String,
}

impl Inject {
    /// The parsed target, after checking each header's declaration without
    /// reading its value.
    pub(super) fn check(&self) -> Result<Target, String> {
        // Never echo `to`: a pasted URL may hold a password or token.
        let target = parse_target(&self.to).ok_or_else(|| {
            invalid("a route's `to` must be an http:// or https:// origin".to_string())
        })?;
        for (name, header) in &self.headers {
            if !valid_header_name(name) {
                return Err(invalid(format!("route header {name:?} cannot be injected")));
            }
            header
                .source()
                .map_err(|error| invalid(format!("route header {name:?}: {error}")))?;
            if header.prefix.contains(['\r', '\n', '\0']) {
                return Err(invalid(format!(
                    "route header {name:?}: its prefix holds CR, LF or NUL"
                )));
            }
        }
        Ok(target)
    }

    /// The parsed target and each header with its value from `values`.
    /// Errors name the header and the source, never a value.
    pub fn resolve(
        &self,
        route: &str,
        values: &Values,
    ) -> Result<(Target, Vec<(String, String)>), String> {
        let target = self.check()?;
        let mut headers = Vec::with_capacity(self.headers.len());
        for (name, header) in &self.headers {
            let source = header.source().map_err(invalid)?;
            if values.pending(&source) {
                continue;
            }
            let value = match values.get(&source).map(OsStr::to_str) {
                Some(Some(value)) => value,
                None => return Err(unset("route", route, values, &source)),
                Some(None) => {
                    return Err(invalid(format!(
                        "route header {name:?}: {} is not UTF-8",
                        source.name()
                    )));
                }
            };
            // A line break or NUL would let the value frame its own headers.
            if value.contains(['\r', '\n', '\0']) {
                return Err(invalid(format!(
                    "route header {name:?}: {} holds CR, LF or NUL",
                    source.name()
                )));
            }
            let value = format!("{}{value}", header.prefix);
            headers.push((name.clone(), value));
        }
        Ok((target, headers))
    }
}

/// The box's fixed placeholder for a login token; the proxy injects the
/// real header, so the box never needs the value.
pub(crate) const LOGIN_PLACEHOLDER: &str = "pinfold-placeholder";

/// A pi login route's provider `P`: pi's own provider id, its origin, the
/// base path of its built-in URL in the pinned pi, and its credential.
pub struct PiProvider {
    pub name: &'static str,
    /// pi's provider id; `anthropic` and `anthropic-subscription` share one.
    pub pi: &'static str,
    pub origin: &'static str,
    pub base_path: &'static str,
    pub credential: PiCredential,
}

pub enum PiCredential {
    /// The proxy sets `header` to `prefix` and `$VAR`; the extension uses
    /// only `placeholder`.
    Key {
        placeholder: &'static str,
        header: &'static str,
        prefix: &'static str,
    },
    /// The host's Codex login sets the headers, as for a codex login route.
    /// pinfold's extension gives pi `placeholder` as the provider's `apiKey`.
    HostCodex { placeholder: &'static str },
}

pub const PI_PROVIDERS: [PiProvider; 6] = [
    PiProvider {
        name: "openrouter",
        pi: "openrouter",
        origin: "https://openrouter.ai",
        base_path: "/api/v1",
        credential: PiCredential::Key {
            placeholder: LOGIN_PLACEHOLDER,
            header: "Authorization",
            prefix: "Bearer ",
        },
    },
    PiProvider {
        name: "openai",
        pi: "openai",
        origin: "https://api.openai.com",
        base_path: "/v1",
        credential: PiCredential::Key {
            placeholder: LOGIN_PLACEHOLDER,
            header: "Authorization",
            prefix: "Bearer ",
        },
    },
    PiProvider {
        name: "anthropic",
        pi: "anthropic",
        origin: "https://api.anthropic.com",
        base_path: "",
        credential: PiCredential::Key {
            placeholder: LOGIN_PLACEHOLDER,
            header: "x-api-key",
            prefix: "",
        },
    },
    PiProvider {
        name: "anthropic-subscription",
        pi: "anthropic",
        origin: "https://api.anthropic.com",
        base_path: "",
        credential: PiCredential::Key {
            // pi sends a subscription's headers only for a key holding
            // `sk-ant-oat` in its placeholder.
            placeholder: "sk-ant-oat-pinfold-placeholder",
            header: "Authorization",
            prefix: "Bearer ",
        },
    },
    PiProvider {
        name: "google",
        pi: "google",
        origin: "https://generativelanguage.googleapis.com",
        base_path: "/v1beta",
        credential: PiCredential::Key {
            placeholder: LOGIN_PLACEHOLDER,
            header: "x-goog-api-key",
            prefix: "",
        },
    },
    PiProvider {
        name: "openai-codex",
        pi: "openai-codex",
        origin: "https://chatgpt.com",
        base_path: "/backend-api",
        credential: PiCredential::HostCodex {
            // pi reads the account id from this JWT's payload with `atob`,
            // so it is plain base64 without `-` or `_`, and unsigned. The
            // payload is {"https://api.openai.com/auth":{"chatgpt_account_id":
            // "pinfold-placeholder"}} padded with spaces. pi takes it
            // literally: no `$`, no leading `!`.
            placeholder: "eyJhbGciOiJub25lIiB9.eyJodHRwczovL2FwaS5vcGVuYWkuY29tL2F1dGgiOnsiY2hhdGdwdF9hY2NvdW50X2lkIjoicGluZm9sZC1wbGFjZWhvbGRlciJ9ICB9.cGluZm9sZA",
        },
    },
];

impl Login {
    /// The origin this login dials: the harness's own, or the spec's `to`.
    pub fn origin(&self) -> Result<&str, String> {
        let default = match self.login.as_str() {
            "claude" => "https://api.anthropic.com",
            "codex" => "https://chatgpt.com",
            "github" => "https://github.com",
            "pi" => self.pi_provider()?.origin,
            login => return Err(invalid(format!("login {login:?} is not supported"))),
        };
        Ok(self.to.as_deref().unwrap_or(default))
    }

    /// Whether this is a codex login, whose token comes from the host
    /// helper and whose box gets a config file rather than env.
    pub fn is_codex(&self) -> bool {
        self.login == "codex"
    }

    /// Whether this is a pi login, whose box gets pinfold's pi extension.
    pub fn is_pi(&self) -> bool {
        self.login == "pi"
    }

    pub fn is_github(&self) -> bool {
        self.login == "github"
    }

    /// The hosts this login is served at, each with the origin it dials
    /// and the path put before each request's. Holds no credential.
    pub fn served(&self) -> Result<Vec<Serving>, String> {
        let origin = self.origin()?;
        let host = |name: &str, to: &str, base_path| Serving {
            name: name.to_string(),
            routed: true,
            to: to.to_string(),
            base_path,
        };
        Ok(match self.login.as_str() {
            "claude" => vec![host("api.anthropic.com", origin, "")],
            "codex" => vec![host("chatgpt.com", origin, "")],
            "pi" => {
                let name = self.pi_provider()?.origin;
                let name = name.strip_prefix("https://").expect("a pi origin is https");
                vec![host(name, origin, "")]
            }
            _ => match self.to {
                // A `to` origin serves all three (Egress proxy).
                Some(_) => vec![
                    host("github.com", origin, ""),
                    host("api.github.com", origin, "/api/v3"),
                    host("uploads.github.com", origin, "/api/uploads"),
                ],
                None => vec![
                    host("github.com", origin, ""),
                    host("api.github.com", "https://api.github.com", ""),
                    host("uploads.github.com", "https://uploads.github.com", ""),
                ],
            },
        })
    }

    /// The credential header and its prefix. github's prefix is the
    /// scheme's, set per host.
    pub(super) fn header(&self) -> Result<(&'static str, &'static str), String> {
        if self.is_pi() {
            match self.pi_provider()?.credential {
                PiCredential::Key { header, prefix, .. } => Ok((header, prefix)),
                PiCredential::HostCodex { .. } => {
                    Err("its token comes from the host's Codex login".to_string())
                }
            }
        } else if self.is_github() {
            Ok(("Authorization", ""))
        } else {
            Ok(("Authorization", "Bearer "))
        }
    }

    /// Whether the proxy takes this login's headers from the host's Codex
    /// login: codex's, and pi's `openai-codex`.
    pub fn uses_host_codex(&self) -> bool {
        self.is_codex()
            || (self.is_pi()
                && self.pi_provider().is_ok_and(|provider| {
                    matches!(provider.credential, PiCredential::HostCodex { .. })
                }))
    }

    /// A pi login's provider.
    pub fn pi_provider(&self) -> Result<&'static PiProvider, String> {
        let provider = self.provider.as_deref().unwrap_or_default();
        PI_PROVIDERS
            .iter()
            .find(|known| known.name == provider)
            .ok_or_else(|| {
                let names = PI_PROVIDERS.each_ref().map(|known| known.name);
                invalid(format!(
                    "pi login provider {provider:?} is not supported; the providers are {names:?}"
                ))
            })
    }

    /// The token's source; `None` for a login on the host's Codex login.
    pub fn source(&self) -> Option<Result<Source, &'static str>> {
        (!self.uses_host_codex()).then(|| {
            self.from
                .as_deref()
                .map_or(Err("needs a from source"), Source::declared)
        })
    }

    /// Check a login route without reading the environment: this build
    /// serves the login, only pi names a provider, `from` is absent for a
    /// login on the host's Codex login and present otherwise, and `to`
    /// parses like an injecting route's.
    pub(super) fn check(&self, route: &str) -> Result<(), String> {
        self.target()?;
        if !self.is_pi() && self.provider.is_some() {
            return Err(invalid(format!(
                "login route {route:?} takes no provider: only pi's does"
            )));
        }
        match self.source() {
            None if self.from.is_some() => Err(invalid(format!(
                "login route {route:?} takes no from source: its token comes from the host's Codex login"
            ))),
            None => Ok(()),
            Some(source) => source
                .map(|_| ())
                .map_err(|error| invalid(format!("login route {route:?}: {error}"))),
        }
    }

    /// The dialed target.
    pub fn target(&self) -> Result<Target, String> {
        let origin = self.origin()?;
        // Never echo `to`, as for an injecting route.
        let target = parse_target(origin).ok_or_else(|| {
            invalid("a login route's `to` must be an http:// or https:// origin".to_string())
        })?;
        // An injecting route's check, the port aside.
        if target.https && (network::literal(&target.host).is_some() || target.host.ends_with('.'))
        {
            return Err(invalid(
                "a login route's https `to` must name a host, without a trailing dot".to_string(),
            ));
        }
        Ok(target)
    }

    /// claude's, github's or pi's routed hosts, each with its dialed target
    /// and credential header, from `values`. The target and the value rules
    /// are [`Inject::resolve`]'s.
    pub fn resolve(&self, values: &Values) -> Result<Vec<Served>, String> {
        let (header, prefix) = self.header()?;
        // Every caller prefixes the agent and route, so these name neither.
        let source = match self.source() {
            Some(source) => source.map_err(invalid)?,
            None => return Err("its token comes from the host's Codex login".to_string()),
        };
        let value = match values.get(&source) {
            None => return Err(values.missing(&source)),
            // An `op` value is never empty: its read refuses one.
            Some(value) if value.is_empty() => {
                return Err(format!("the host variable {} is empty", source.name()));
            }
            Some(value) => value.to_str().ok_or_else(|| {
                invalid(format!(
                    "route header {header:?}: {} is not UTF-8",
                    source.name()
                ))
            })?,
        };
        if value.contains(['\r', '\n', '\0']) {
            return Err(invalid(format!(
                "route header {header:?}: {} holds CR, LF or NUL",
                source.name()
            )));
        }
        let mut served = Vec::new();
        for serving in self.served()? {
            let headers = if !self.is_github() {
                vec![(header.to_string(), format!("{prefix}{value}"))]
            } else if serving.name == "github.com" {
                let basic = base64(format!("x-access-token:{value}").as_bytes());
                vec![(header.to_string(), format!("Basic {basic}"))]
            } else {
                vec![(header.to_string(), format!("Bearer {value}"))]
            };
            served.push(Served {
                target: parse_target(&serving.to).ok_or_else(|| {
                    invalid(
                        "a login route's `to` must be an http:// or https:// origin".to_string(),
                    )
                })?,
                name: serving.name,
                base_path: serving.base_path,
                headers,
            });
        }
        Ok(served)
    }
}

/// One host a login route serves: where it dials, the path put before
/// each request's, and the credential headers. No `Debug`: the headers
/// hold a credential.
pub struct Served {
    pub name: String,
    pub target: Target,
    pub base_path: &'static str,
    pub headers: Vec<(String, String)>,
}

/// Parse `http(s)://host[:port]`, with at most a trailing `/`. No userinfo,
/// path, query or fragment.
fn parse_target(to: &str) -> Option<Target> {
    let (target, path) = network::absolute_url(to)?;
    if !path.is_empty() && path != "/" {
        return None;
    }
    // The host is the TLS server name, so it must be one.
    if target.https && rustls::pki_types::ServerName::try_from(target.host.as_str()).is_err() {
        return None;
    }
    Some(target)
}

/// An HTTP token that pinfold's own framing does not own.
fn valid_header_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte))
        && !name.eq_ignore_ascii_case("host")
        && !name.eq_ignore_ascii_case("content-length")
        && !name.eq_ignore_ascii_case("expect")
        && !proxy::hop_by_hop(name)
}

pub(super) fn validate_scope(
    name: &str,
    methods: &[String],
    paths: &[String],
    is_github: bool,
) -> Result<(), String> {
    for method in methods {
        let valid = !method.is_empty()
            && method.bytes().all(|byte| {
                byte.is_ascii_uppercase()
                    || byte.is_ascii_digit()
                    || b"!#$%&'*+-.^_`|~".contains(&byte)
            });
        if !valid {
            return Err(invalid(format!(
                "route {name:?} method {method:?} must be an uppercase HTTP method token"
            )));
        }
    }
    if is_github && !paths.is_empty() {
        return Err(invalid(format!(
            "github login route {name:?} does not support `paths`"
        )));
    }
    for path in paths {
        let valid = path.starts_with('/')
            && (path == "/" || !path.ends_with('/'))
            && !path.contains(['?', '#', '\\', '%', ';'])
            && !path.contains("//")
            && !path.bytes().any(|byte| byte < 0x20 || byte == 0x7f)
            && !path
                .split('/')
                .any(|segment| segment == "." || segment == "..");
        if !valid {
            return Err(invalid(format!(
                "route {name:?} path prefix {path:?} must be a canonical path starting with `/` without `%`, `;`, `\\`, `//`, trailing `/`, `.`, or `..`"
            )));
        }
    }
    Ok(())
}

/// A plain route's value: a host and an explicit port in 1–65535, nothing
/// else. A URL-shaped value is a caller reaching for the injecting object
/// form, whose `to` takes the origin, so the refusal points there.
pub(super) fn valid_route_address(address: &str) -> bool {
    // `authority_host` fills in `default` when the authority names no port;
    // 0 is not a valid port, so a missing port and `:0` are refused alike.
    let Some((host, port)) = network::authority_host(address, 0) else {
        return false;
    };
    // A path, query, fragment or userinfo is not a host either.
    port != 0 && !host.contains(['/', '?', '#', '@'])
}
