//! The box spec: the JSON a caller gives `box up`, parsed into a [`Plan`].

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::core::r#box::{Refusal, RefusalReason};
use crate::core::{ca, login, network, profile, proxy};

/// A parsed box spec.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    pub name: String,
    /// The image to run. When absent, the profile's image is used.
    pub image: Option<String>,
    /// The profile to apply: its image when `image` is absent and its
    /// `home/` seeds.
    pub profile: Option<String>,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    #[serde(default)]
    pub mounts: Vec<Mount>,
    #[serde(default)]
    pub disks: Vec<Disk>,
    /// Exact environment. `{ "from": "NAME" }` takes the caller's value.
    #[serde(default, deserialize_with = "env_entries")]
    pub env: BTreeMap<String, Env>,
    /// Present means the box gets a proxy; absent means no way out at all.
    pub egress: Option<Egress>,
    #[serde(default, deserialize_with = "cpus_value")]
    pub cpus: Option<u32>,
    pub memory: Option<String>,
    /// The box CA, PEM, for a box with a routed host: set at start, never
    /// read from a spec.
    #[serde(skip)]
    pub trust: Option<String>,
}

/// The box's egress allowlist and routes.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Egress {
    /// Exact host names, or `.suffix` for a name and its subdomains.
    #[serde(default)]
    pub allow: Vec<String>,
    /// Routes by label, each mapped to a host service, an injecting route
    /// or a login route.
    #[serde(default)]
    pub routes: BTreeMap<String, Route>,
}

/// The release redirect targets a github login route allows exactly, as
/// `gh release download` follows them. They carry their own signature, so
/// the proxy passes them through and adds no credential.
pub const GITHUB_REDIRECTS: [&str; 2] = [
    "release-assets.githubusercontent.com",
    "codeload.github.com",
];

impl Egress {
    /// Each routed host, lowercased, once.
    pub fn routed_hosts(&self) -> BTreeSet<String> {
        self.routes
            .iter()
            .flat_map(|(label, route)| route.serving(label).unwrap_or_default())
            .filter(|serving| serving.routed)
            .map(|serving| serving.name)
            .collect()
    }

    /// The allowlist the proxy applies: the spec's, then the redirect hosts
    /// a github login route allows.
    pub fn allowed(&self) -> Vec<String> {
        let mut allow = self.allow.clone();
        if self
            .routes
            .values()
            .any(|route| matches!(route, Route::Login(login) if login.is_github()))
        {
            for host in GITHUB_REDIRECTS {
                if !allow.iter().any(|entry| entry.eq_ignore_ascii_case(host)) {
                    allow.push(host.to_string());
                }
            }
        }
        allow
    }
}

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
enum Credential<'a> {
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

    fn scope_key(&self) -> (&[String], &[String]) {
        match self {
            Route::Address(_) => (&[], &[]),
            Route::Inject(inject) => (&inject.methods, &inject.paths),
            Route::Login(login) => (&login.methods, &login.paths),
        }
    }

    fn credential(&self) -> Result<Credential<'_>, String> {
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

/// Where a secret's value comes from, as a `from` key names it: a
/// 1Password reference when it starts with `op://`, else a host variable.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Source {
    From(String),
    Op(String),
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

/// The box spec's env map, each entry's decoding error naming its key.
fn cpus_value<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<u32>, D::Error> {
    Option::<u32>::deserialize(deserializer)
        .map_err(|_| serde::de::Error::custom("cpus must be a positive integer"))
}

fn env_entries<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<String, Env>, D::Error> {
    struct Visitor;
    impl<'de> serde::de::Visitor<'de> for Visitor {
        type Value = BTreeMap<String, Env>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a map of environment variables")
        }

        fn visit_map<A: serde::de::MapAccess<'de>>(
            self,
            mut map: A,
        ) -> Result<Self::Value, A::Error> {
            let mut env = BTreeMap::new();
            while let Some(name) = map.next_key::<String>()? {
                let value = map
                    .next_value::<Env>()
                    .map_err(|error| serde::de::Error::custom(format!("env {name}: {error}")))?;
                env.insert(name, value);
            }
            Ok(env)
        }
    }
    deserializer.deserialize_map(Visitor)
}

impl Source {
    /// A `from` key's source, or why it cannot be read.
    pub(crate) fn declared(from: &str) -> Result<Source, &'static str> {
        // A 1Password reference is one `op read` argument. No environment
        // holds a variable whose name is empty or holds `=` or NUL, and
        // macOS `getenv` reads `A=B` as `A`.
        if from.starts_with("op://") {
            if !from.chars().any(|c| c.is_ascii_control()) && from.len() <= 1024 {
                Ok(Source::Op(from.to_string()))
            } else {
                Err("its 1Password reference holds a control character or exceeds 1024 bytes")
            }
        } else if !from.is_empty() && !from.contains(['=', '\0']) {
            Ok(Source::From(from.to_string()))
        } else {
            Err("its from variable is empty or holds = or NUL")
        }
    }

    /// The variable's name or the reference: never a value.
    pub fn name(&self) -> &str {
        match self {
            Source::From(name) | Source::Op(name) => name,
        }
    }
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
    fn check(&self) -> Result<Target, String> {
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

pub const PI_PROVIDERS: [PiProvider; 5] = [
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
    fn header(&self) -> Result<(&'static str, &'static str), String> {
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
    fn check(&self, route: &str) -> Result<(), String> {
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
    pub fn resolve(&self, route: &str, values: &Values) -> Result<Vec<Served>, String> {
        let (header, prefix) = self.header()?;
        // Every caller prefixes the agent and route, so these name neither.
        let source = match self.source() {
            Some(source) => source.map_err(invalid)?,
            None => return Err("its token comes from the host's Codex login".to_string()),
        };
        match values.get(&source) {
            None => return Err(values.missing(&source)),
            // An `op` value is never empty: its read refuses one.
            Some(value) if value.is_empty() => {
                return Err(format!("the host variable {} is empty", source.name()));
            }
            Some(_) => {}
        }
        let inject = Inject {
            to: self.origin()?.to_string(),
            headers: BTreeMap::from([(
                header.to_string(),
                Header {
                    from: source.name().to_string(),
                    prefix: prefix.to_string(),
                },
            )]),
            methods: Vec::new(),
            paths: Vec::new(),
        };
        let (_, headers) = inject.resolve(route, values)?;
        // `values` holds the token, so its one header was resolved.
        let token = &headers[0].1;
        let mut served = Vec::new();
        for serving in self.served()? {
            let headers = if !self.is_github() {
                headers.clone()
            } else if serving.name == "github.com" {
                let basic = base64(format!("x-access-token:{token}").as_bytes());
                vec![(header.to_string(), format!("Basic {basic}"))]
            } else {
                vec![(header.to_string(), format!("Bearer {token}"))]
            };
            served.push(Served {
                // `inject.resolve` checked `to`; GitHub's own origins parse.
                target: parse_target(&serving.to).expect("a checked login origin"),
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

/// The host values a plan's sources name, keyed by source. The process
/// that starts a launch reads them once; every later reader takes this
/// table. An unset variable, and a reference not yet read, has no entry; a
/// failed read keeps its cause. No `Debug`: it holds secrets.
#[derive(Clone, Default)]
pub struct Values {
    values: BTreeMap<Source, OsString>,
    /// Each reference whose read failed, with the cause, which names no
    /// value and none of op's output.
    failed: BTreeMap<String, String>,
    /// Whether the 1Password references were read. Until then validation
    /// checks host variables alone.
    op_read: bool,
}

/// Each distinct source `plan` names that validation admits.
fn distinct_sources(plan: &Plan) -> BTreeSet<Source> {
    plan.sources()
        .filter_map(|(_, _, source)| source.ok())
        .collect()
}

/// Each distinct `op` reference `plan` names, in `box up`'s check order:
/// env and injecting routes (`Spec` refusals), then login routes (`Login`
/// refusals). Stopping on the first failure then always fails the exact
/// reference that errored.
fn op_sources(plan: &Plan) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut ordered = Vec::new();
    let mut push = |source: Option<Result<Source, &'static str>>| {
        if let Some(Ok(Source::Op(reference))) = source
            && seen.insert(reference.clone())
        {
            ordered.push(reference);
        }
    };
    for value in plan.env.values() {
        push(value.source());
    }
    if let Some(egress) = &plan.egress {
        for route in egress.routes.values() {
            if let Route::Inject(inject) = route {
                for header in inject.headers.values() {
                    push(Some(header.source()));
                }
            }
        }
        for route in egress.routes.values() {
            if let Route::Login(login) = route {
                push(login.source());
            }
        }
    }
    ordered
}

impl Values {
    /// A table of values another process read and sent.
    pub(crate) fn received(values: BTreeMap<Source, OsString>) -> Values {
        Values {
            values,
            failed: BTreeMap::new(),
            op_read: true,
        }
    }

    /// The `op` values, by reference.
    pub(crate) fn op_values(&self) -> impl Iterator<Item = (&str, &OsStr)> {
        self.values
            .iter()
            .filter_map(|(source, value)| match source {
                Source::Op(reference) => Some((reference.as_str(), value.as_os_str())),
                Source::From(_) => None,
            })
    }

    /// Each variable `plan` names, from this process's environment. A name
    /// validation refuses is never read; nor is any `op` reference.
    pub fn read(plan: &Plan) -> Values {
        let mut values = Values::default();
        for source in distinct_sources(plan) {
            if let Source::From(variable) = &source
                && let Some(value) = std::env::var_os(variable)
            {
                values.values.insert(source, value);
            }
        }
        values
    }

    /// Read each distinct `op` reference `plan` names, once, with the `op`
    /// on PATH, stopping at the first failure so a failed or timed-out read
    /// triggers no further `op` prompts. Only the process that starts a box
    /// calls this.
    pub fn read_op(&mut self, plan: &Plan) {
        self.op_read = true;
        for reference in op_sources(plan) {
            match login::op_read(&reference) {
                Ok(value) => {
                    self.values.insert(Source::Op(reference), value.into());
                }
                Err(cause) => {
                    self.failed.insert(reference, cause);
                    break;
                }
            }
        }
    }

    /// Whether `source` is an `op` reference not read yet.
    fn pending(&self, source: &Source) -> bool {
        matches!(source, Source::Op(_)) && !self.op_read
    }

    pub fn get(&self, source: &Source) -> Option<&OsStr> {
        self.values.get(source).map(OsString::as_os_str)
    }

    /// Why `source` has no value, after the key that names it.
    pub fn missing(&self, source: &Source) -> String {
        match source {
            Source::From(variable) => {
                format!("needs the host variable {variable}, which is not set")
            }
            Source::Op(reference) => format!(
                "needs the 1Password reference {reference}: {}",
                self.failed
                    .get(reference)
                    .map_or("op read did not run", String::as_str)
            ),
        }
    }

    /// Whether `source` was read and has no value: an unset variable, or a
    /// failed `op` read. A reference never read is not missing here.
    fn lacks(&self, source: &Source) -> bool {
        match source {
            Source::From(_) => self.get(source).is_none(),
            Source::Op(reference) => self.failed.contains_key(reference),
        }
    }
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

/// One host directory and where it appears in the box.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Mount {
    pub host: PathBuf,
    pub guest: PathBuf,
    #[serde(default)]
    pub kind: MountKind,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum MountKind {
    #[default]
    Readonly,
    Share,
}

/// One named disk and where it appears in the box.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Disk {
    pub name: String,
    pub guest: PathBuf,
    /// `<n>G`; caps a disk pinfold creates.
    pub size: Option<String>,
    /// A host directory copied in when pinfold creates the disk.
    pub from: Option<PathBuf>,
    #[serde(default)]
    pub readonly: bool,
}

impl Disk {
    /// The size in bytes; `validate` has checked the spelling.
    pub fn bytes(&self) -> u64 {
        disk_gibibytes(self.size.as_deref().unwrap_or(DEFAULT_DISK_SIZE)).unwrap_or_default() << 30
    }
}

/// A disk's `size` when the spec gives none.
pub(crate) const DEFAULT_DISK_SIZE: &str = "64G";

/// A disk size: a whole number of gibibytes, at least 1, then `G`.
pub(crate) fn disk_gibibytes(size: &str) -> Option<u64> {
    digits(size.strip_suffix('G')?).filter(|gib| (1..=u64::MAX >> 30).contains(gib))
}

/// A whole number spelled in ASCII digits only: `parse` alone would take a
/// leading `+`.
fn digits(number: &str) -> Option<u64> {
    number
        .bytes()
        .all(|byte| byte.is_ascii_digit())
        .then(|| number.parse().ok())?
}

/// One environment entry. It serializes as declared, never as a value read
/// from the caller.
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum Env {
    /// A literal value from the spec.
    Exact(String),
    /// `{ "from": SOURCE }`: the caller's value, passed by its source only.
    Secret { from: String },
}

impl Env {
    /// The source of a [`Env::Secret`] entry.
    pub fn source(&self) -> Option<Result<Source, &'static str>> {
        match self {
            Env::Exact(_) => None,
            Env::Secret { from } => Some(Source::declared(from)),
        }
    }
}

impl<'de> Deserialize<'de> for Env {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = Env;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a string or an object with only a from key")
            }

            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Env, E> {
                Ok(Env::Exact(value.to_string()))
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(self, map: A) -> Result<Env, A::Error> {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Secret {
                    from: String,
                }
                let Secret { from } =
                    Secret::deserialize(serde::de::value::MapAccessDeserializer::new(map))?;
                Ok(Env::Secret { from })
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

impl Plan {
    /// Parse `box up`'s spec from a reader, leaving any data after the JSON
    /// value unread so `box up` can watch the same stdin for EOF. Parsing to
    /// a value first keeps a readable `name` even when serde refuses, so a
    /// refusal names the box. A caller's labels may not use pinfold's
    /// namespace, nor its disk names the project disks' prefix; `pinfold --
    /// CMD`'s own plan carries both.
    pub fn from_reader(reader: impl Read) -> Result<Plan, Refusal> {
        let refusal = |box_name, detail| Refusal {
            box_name,
            reason: RefusalReason::Spec,
            detail,
        };
        let value = serde_json::Deserializer::from_reader(reader)
            .into_iter::<serde_json::Value>()
            .next()
            .unwrap_or_else(|| Err(serde::de::Error::custom("no box spec on stdin")))
            .map_err(|error| refusal(None, invalid(error)))?;
        let name = value
            .get("name")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);
        let plan = serde_json::from_value::<Plan>(value)
            .map_err(|error| refusal(name.clone(), invalid(error)))?;
        check_reserved_labels(&plan.labels)
            .and_then(|()| check_reserved_disks(&plan.disks))
            .map_err(|detail| refusal(name, detail))?;
        Ok(plan)
    }

    /// Refuse, naming the first one, when a source the spec reads is an
    /// unset variable or a failed `op` read. Only presence is checked, and
    /// a reference not read is not checked. Declarations are checked first.
    pub(crate) fn check_variables(&self, values: &Values) -> Result<(), String> {
        for (kind, name, source) in self.sources() {
            if let Ok(source) = source
                && values.lacks(&source)
            {
                return Err(unset(kind, name, values, &source));
            }
        }
        Ok(())
    }

    /// Each secret source the spec declares, as (`env` or `route`, the
    /// entry's name, the source or why it is malformed): env entries, then
    /// injecting headers and login routes.
    pub(crate) fn sources(
        &self,
    ) -> impl Iterator<Item = (&'static str, &str, Result<Source, &'static str>)> {
        let env = self
            .env
            .iter()
            .filter_map(|(name, value)| Some(("env", name.as_str(), value.source()?)));
        let routes = self
            .egress
            .iter()
            .flat_map(|egress| &egress.routes)
            .flat_map(|(name, route)| match route {
                Route::Inject(inject) => inject
                    .headers
                    .values()
                    .map(|header| ("route", name.as_str(), header.source()))
                    .collect(),
                Route::Login(login) => login
                    .source()
                    .map(|source| ("route", name.as_str(), source))
                    .into_iter()
                    .collect(),
                Route::Address(_) => Vec::new(),
            });
        env.chain(routes)
    }

    /// Whether a source is a well-formed `op` reference, which only the
    /// process that starts a box reads.
    pub fn reads_op(&self) -> bool {
        self.sources()
            .any(|(_, _, source)| matches!(source, Ok(Source::Op(_))))
    }

    /// Check a parsed spec, and against the values its `from` entries name
    /// when given.
    pub fn validate(&self, values: Option<&Values>) -> Result<(), String> {
        if cfg!(target_os = "linux") && self.mounts.iter().any(|m| m.kind == MountKind::Share) {
            return Err(invalid("share mounts are unsupported on Linux"));
        }
        if !valid_name(&self.name) {
            return Err(invalid(format!(
                "name {:?} must start alphanumeric and hold only [A-Za-z0-9._-]",
                self.name
            )));
        }
        if self.image.as_deref() == Some("") {
            return Err(invalid("image must not be empty"));
        }
        if self.image.is_none() && self.profile.is_none() {
            return Err(invalid("a box spec needs an image or a profile"));
        }
        if let Some(memory) = &self.memory
            && !memory_mib(memory).is_some_and(|mebibytes| mebibytes >= 256)
        {
            return Err(invalid(format!(
                "memory {memory:?} must be a whole number of M or G, at least 256M"
            )));
        }
        if self.cpus == Some(0) {
            return Err(invalid("cpus 0 must be a positive whole number"));
        }
        for mount in &self.mounts {
            if !mount.host.is_absolute() || !mount.guest.is_absolute() {
                return Err(invalid(format!(
                    "mount {}:{} must be absolute",
                    mount.host.display(),
                    mount.guest.display()
                )));
            }
            for path in [&mount.host, &mount.guest] {
                if !valid_mount_path(path) {
                    return Err(invalid(format!(
                        "mount path {:?} must not hold an ASCII control character",
                        path
                    )));
                }
            }
            host_directory("mount host", &mount.host)?;
            // A Linux box copies the whole tree at each start.
            #[cfg(target_os = "linux")]
            unreadable(&mount.host).map_err(|(path, error)| {
                invalid(format!("mount host {}: {error}", path.display()))
            })?;
        }
        let mut names = std::collections::BTreeSet::new();
        for disk in &self.disks {
            if !names.insert(&disk.name) {
                return Err(invalid(format!("disk {:?} is named twice", disk.name)));
            }
            profile::check_name("disk", &disk.name).map_err(invalid)?;
            if let Some(size) = &disk.size
                && disk_gibibytes(size).is_none()
            {
                return Err(invalid(format!(
                    "disk {:?} size {size:?} must be a whole number of G, at least 1G",
                    disk.name
                )));
            }
            if !disk.guest.is_absolute() {
                return Err(invalid(format!(
                    "disk {:?} guest {} must be absolute",
                    disk.name,
                    disk.guest.display()
                )));
            }
            for path in std::iter::once(&disk.guest).chain(&disk.from) {
                if !valid_mount_path(path) {
                    return Err(invalid(format!(
                        "disk path {:?} must not hold an ASCII control character",
                        path
                    )));
                }
            }
            if let Some(from) = &disk.from {
                // A read-only attachment cannot receive the copy.
                if disk.readonly {
                    return Err(invalid(format!(
                        "disk {:?} cannot be readonly with from",
                        disk.name
                    )));
                }
                if !from.is_absolute() {
                    return Err(invalid(format!(
                        "disk {:?} from {} must be absolute",
                        disk.name,
                        from.display()
                    )));
                }
                host_directory("disk from", from)?;
            }
        }
        for (name, value) in &self.env {
            if !valid_env_name(name) {
                return Err(invalid(format!(
                    "env name {name:?} must match [A-Za-z_][A-Za-z0-9_]*"
                )));
            }
            // No execve accepts it; the message names only the variable.
            if let Env::Exact(value) = value
                && value.contains('\0')
            {
                return Err(invalid(format!("env {name} must not hold a NUL byte")));
            }
            let Some(source) = value.source() else {
                continue;
            };
            let source = source.map_err(|error| invalid(format!("env {name}: {error}")))?;
            if let Some(values) = values
                && values.get(&source).is_none()
                && !values.pending(&source)
            {
                return Err(unset("env", name, values, &source));
            }
        }
        if let Some(egress) = &self.egress {
            for entry in &egress.allow {
                // The proxy matches a suffix entry by `ends_with`, so `.com.`
                // would allow every `*.com.` name.
                if entry.ends_with('.') {
                    return Err(invalid(format!(
                        "egress allow entry {entry:?} ends in a dot"
                    )));
                }
                if let Some(suffix) = entry.strip_prefix('.')
                    && on_or_above_public_suffix(suffix)
                {
                    return Err(invalid(format!(
                        "egress allow entry {entry:?} is on or above a public suffix"
                    )));
                }
                // The list spells internationalized suffixes in Unicode, so
                // their Punycode form would pass the check above (#604).
                if let Some(suffix) = entry.strip_prefix('.')
                    && suffix
                        .split('.')
                        .any(|label| label.to_ascii_lowercase().starts_with("xn--"))
                {
                    return Err(invalid(format!(
                        "egress allow entry {entry:?} has a Punycode label"
                    )));
                }
            }
            let mut logins = BTreeSet::new();
            let mut pi_providers = BTreeSet::new();
            let mut labels = BTreeSet::new();
            // Each routed host, with the first route serving it.
            let mut routed: BTreeMap<String, (&str, &Route, Serving)> = BTreeMap::new();
            for (name, route) in &egress.routes {
                if !labels.insert(name.to_ascii_lowercase()) {
                    return Err(invalid(format!(
                        "route {name:?} duplicates a name ignoring ASCII case"
                    )));
                }
                for serving in route.serving(name)?.into_iter().filter(|s| s.routed) {
                    match routed.get(&serving.name) {
                        // Two routes may share a host only to send the same thing.
                        Some((other, first, shared))
                            if shared.to.trim_end_matches('/')
                                != serving.to.trim_end_matches('/')
                                || shared.base_path != serving.base_path
                                || first.credential()? != route.credential()?
                                || first.scope_key() != route.scope_key() =>
                        {
                            return Err(invalid(format!(
                                "routes {other:?} and {name:?} both serve {} with different upstreams, credentials or scopes",
                                serving.name
                            )));
                        }
                        Some(_) => {}
                        None => {
                            routed.insert(serving.name.clone(), (name, route, serving));
                        }
                    }
                }
                match route {
                    Route::Address(address) => {
                        if !valid_route_address(address) {
                            // Never echo the address, as for an injecting route.
                            let mut detail = format!("route {name:?} target must be host:port");
                            if address.contains("://") {
                                detail.push_str(
                                    "; the object form { \"to\": … } is what takes an origin",
                                );
                            }
                            return Err(invalid(detail));
                        }
                    }
                    Route::Inject(inject) => {
                        validate_scope(name, &inject.methods, &inject.paths, false)?;
                        match values {
                            Some(values) => _ = inject.resolve(name, values)?,
                            None => _ = inject.check()?,
                        }
                    }
                    Route::Login(login) => {
                        login.check(name)?;
                        validate_scope(name, &login.methods, &login.paths, login.is_github())?;
                        // pi takes one login route per pi provider, the
                        // other agents one each.
                        if login.is_pi() {
                            let provider = login.pi_provider()?.pi;
                            if !pi_providers.insert(provider) {
                                return Err(invalid(format!(
                                    "login route {name:?} is a second pi login route for {provider:?}"
                                )));
                            }
                        } else if !logins.insert(&login.login) {
                            return Err(invalid(format!(
                                "login route {name:?} is a second {} login route",
                                login.login
                            )));
                        }
                        if login.is_github()
                            && let Some((variable, _)) = login::GITHUB_ENV
                                .iter()
                                .find(|(variable, _)| self.env.contains_key(*variable))
                        {
                            return Err(invalid(format!(
                                "env {variable} is set by the github login route {name:?}"
                            )));
                        }
                    }
                }
            }
            // The box's NO_PROXY sends these names to its own loopback.
            if let Some(name) = labels
                .iter()
                .chain(routed.keys())
                .find(|name| proxy::bypassed(name))
            {
                return Err(invalid(format!(
                    "route name {name:?} is one the box reaches on its own loopback"
                )));
            }
            // A label that is also a routed host would leave the box two
            // meanings for one name.
            if let Some(label) = labels.iter().find(|label| routed.contains_key(*label)) {
                return Err(invalid(format!(
                    "route {label:?} is named for a host a route serves"
                )));
            }
            if !routed.is_empty()
                && let Some(variable) = ca::TRUST_ENV
                    .iter()
                    .find(|variable| self.env.contains_key(**variable))
            {
                return Err(invalid(format!(
                    "env {variable} is set for a box with a routed host"
                )));
            }
        }
        Ok(())
    }

    /// The spec's login routes, with their names.
    pub fn logins(&self) -> impl Iterator<Item = (&str, &Login)> {
        self.egress
            .iter()
            .flat_map(|egress| &egress.routes)
            .filter_map(|(name, route)| match route {
                Route::Login(login) => Some((name.as_str(), login)),
                _ => None,
            })
    }

    /// Resolve each login route's credential before the claim, so a login
    /// that cannot be used refuses as `login` rather than `spec`: from
    /// `values`, or from the host helper for a login on the host's Codex
    /// login. The value never enters the plan; the Codex token
    /// is returned for the proxy. A codex route and pi's `openai-codex`
    /// route share that one token, so the helper is asked once.
    pub fn resolve_login(&self, values: &Values) -> Result<Option<login::Token>, String> {
        let mut token = None;
        for (route, login) in self.logins() {
            let resolved = if login.uses_host_codex() {
                match token {
                    Some(_) => Ok(()),
                    None => login::token_from_helper(None).map(|codex| token = Some(codex)),
                }
            } else {
                login.resolve(route, values).map(|_| ())
            };
            resolved.map_err(|error| format!("{} login route {route:?}: {error}", login.login))?;
        }
        Ok(token)
    }

    /// Refuse two mounts or disks at one lexical guest path, or one on the
    /// kernel's or a hiding path. `Box::up` calls it after `validate`, with
    /// `extra` the paths pinfold adds itself.
    pub fn validate_guests(&self, extra: &[&Path]) -> Result<(), String> {
        let mut guests = BTreeSet::new();
        for guest in self
            .mounts
            .iter()
            .map(|m| m.guest.as_path())
            .chain(self.disks.iter().map(|disk| disk.guest.as_path()))
            .chain(extra.iter().copied())
        {
            if !guest.is_absolute() || !valid_mount_path(guest) {
                return Err(invalid(format!(
                    "guest path {:?} must be absolute and hold no ASCII control character",
                    guest
                )));
            }
            let normalized = guest_path(guest);
            // The guest kernel's filesystems carry the box's controls (the
            // userns sysctl, the work cgroup); a disk or mount there would
            // replace them.
            if KERNEL_PATHS
                .iter()
                .any(|kernel| normalized.starts_with(kernel))
            {
                return Err(invalid(format!(
                    "guest path {} is at or below /proc, /sys or /dev",
                    guest.display()
                )));
            }
            if normalized.starts_with("/tmp")
                || HIDING_PATHS
                    .iter()
                    .any(|path| normalized == Path::new(path))
            {
                return Err(invalid(format!(
                    "guest path {} is at or below /tmp, or is /, /etc or /etc/resolv.conf, which would hide or fill the box's /tmp or empty /etc/resolv.conf",
                    guest.display()
                )));
            }
            if !guests.insert(normalized) {
                return Err(invalid(format!(
                    "two mounts or disks name the same guest path {}",
                    guest.display()
                )));
            }
        }
        // `/tmp`'s scratch image is one more.
        let attachments = guests.len() + 1;
        if attachments > MAX_ATTACHMENTS {
            return Err(invalid(format!(
                "a box attaches at most {MAX_ATTACHMENTS} disks and mounts, pinfold's own mounts and /tmp included; this one has {attachments}"
            )));
        }
        Ok(())
    }
}

/// The disks and mounts one box attaches: what the pinned x86_64
/// Firecracker's 17 VirtIO devices leave after init, root, vsock and the
/// balloon, on both platforms.
const MAX_ATTACHMENTS: usize = 13;

/// Refuse the first entry under `dir` the user cannot read: a directory
/// it cannot list or a file it cannot open. Symlinks are copied as links.
#[cfg(target_os = "linux")]
fn unreadable(dir: &Path) -> Result<(), (PathBuf, std::io::Error)> {
    use nix::unistd::{AccessFlags, access};
    let entries = std::fs::read_dir(dir).map_err(|error| (dir.to_path_buf(), error))?;
    for entry in entries {
        let entry = entry.map_err(|error| (dir.to_path_buf(), error))?;
        let path = entry.path();
        let kind = entry.file_type().map_err(|error| (path.clone(), error))?;
        if kind.is_dir() {
            access(&path, AccessFlags::R_OK | AccessFlags::X_OK)
                .map_err(|error| (path.clone(), error.into()))?;
            unreadable(&path)?;
        } else if kind.is_file() {
            access(&path, AccessFlags::R_OK).map_err(|error| (path.clone(), error.into()))?;
        }
    }
    Ok(())
}

/// Refuse `path` unless it is a host directory.
fn host_directory(what: &str, path: &Path) -> Result<(), String> {
    match std::fs::metadata(path) {
        Ok(metadata) if metadata.is_dir() => Ok(()),
        Ok(_) => Err(invalid(format!(
            "{what} {} is not a directory",
            path.display()
        ))),
        Err(error) => Err(invalid(format!("{what} {}: {error}", path.display()))),
    }
}

/// Guest paths no mount or disk may name, at or below.
const KERNEL_PATHS: [&str; 3] = ["/proc", "/sys", "/dev"];

/// Guest paths no mount or disk may name exactly: one there would cover
/// Always applied's `/tmp` or empty `/etc/resolv.conf`. One below `/tmp`
/// is refused too.
const HIDING_PATHS: [&str; 3] = ["/", "/etc", "/etc/resolv.conf"];

/// Resolve guest components lexically, without consulting the host filesystem.
pub(crate) fn guest_path(path: &Path) -> PathBuf {
    let mut guest = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                guest.pop();
            }
            Component::CurDir => {}
            component => guest.push(component.as_os_str()),
        }
    }
    guest
}

/// The prefix of a project's disk names. Only a project creates such a
/// disk, so a disk of a project's names is that project's.
pub const PROJECT_DISK_PREFIX: &str = "pin-";

fn check_reserved_disks(disks: &[Disk]) -> Result<(), String> {
    match disks
        .iter()
        .find(|disk| disk.name.starts_with(PROJECT_DISK_PREFIX))
    {
        Some(disk) => Err(format!(
            "disk {:?} is pinfold's: a caller disk name may not start with {PROJECT_DISK_PREFIX}",
            disk.name
        )),
        None => Ok(()),
    }
}

/// Refuse a caller label in pinfold's `dev.pinfold.` namespace:
/// `dev.pinfold.owner` drives `list`'s owner and `prune`, and the identity
/// labels name the image.
pub fn check_reserved_labels(labels: &BTreeMap<String, String>) -> Result<(), String> {
    match labels.keys().find(|key| key.starts_with("dev.pinfold.")) {
        Some(key) => Err(format!(
            "label {key:?} is pinfold's: a caller label may not start with dev.pinfold."
        )),
        None => Ok(()),
    }
}

/// A POSIX environment name: `[A-Za-z_][A-Za-z0-9_]*`.
fn valid_env_name(name: &str) -> bool {
    name.bytes()
        .next()
        .is_some_and(|byte| !byte.is_ascii_digit())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

/// A mount or disk path holds no ASCII control character.
pub(crate) fn valid_mount_path(path: &Path) -> bool {
    !path
        .as_os_str()
        .as_encoded_bytes()
        .iter()
        .any(|byte| *byte < 0x20 || *byte == 0x7f)
}

fn validate_scope(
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
fn valid_route_address(address: &str) -> bool {
    // `authority_host` fills in `default` when the authority names no port;
    // 0 is not a valid port, so a missing port and `:0` are refused alike.
    let Some((host, port)) = network::authority_host(address, 0) else {
        return false;
    };
    // A path, query, fragment or userinfo is not a host either.
    port != 0 && !host.contains(['/', '?', '#', '@'])
}

/// The Public Suffix List, pinned. The proxy admits a `.name` entry's
/// subdomains, so `.name` on or above a public suffix admits names an
/// attacker can register.
const PUBLIC_SUFFIX_LIST: &str = include_str!("../../public_suffix_list.dat");

/// Whether `suffix` is a public suffix or has one below it: the list holds
/// a rule that is the suffix or ends with `."suffix"`. Comment and blank
/// lines are skipped, a rule's `*.` or `!` marker is stripped, and the
/// comparison ignores case.
fn on_or_above_public_suffix(suffix: &str) -> bool {
    let name = suffix.to_lowercase();
    let below = format!(".{name}");
    PUBLIC_SUFFIX_LIST.lines().any(|line| {
        let line = line.trim();
        if line.is_empty() || line.starts_with("//") {
            return false;
        }
        let rule = line
            .strip_prefix("*.")
            .or_else(|| line.strip_prefix('!'))
            .unwrap_or(line)
            .to_lowercase();
        rule == name || rule.ends_with(&below)
    })
}

/// A memory value's mebibytes: a whole number, then `M` or `G`.
pub fn memory_mib(memory: &str) -> Option<u64> {
    let multiplier: u64 = match memory.bytes().last() {
        Some(b'M') => 1,
        Some(b'G') => 1024,
        _ => return None,
    };
    digits(&memory[..memory.len() - 1])?.checked_mul(multiplier)
}

pub(crate) fn valid_name(name: &str) -> bool {
    name.bytes()
        .next()
        .is_some_and(|byte| byte.is_ascii_alphanumeric())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
}

/// Standard base64 with padding.
pub(crate) fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, &byte)| n | u32::from(byte) << (16 - 8 * i));
        for i in 0..4 {
            out.push(if i <= chunk.len() {
                ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char
            } else {
                '='
            });
        }
    }
    out
}

fn invalid(message: impl fmt::Display) -> String {
    format!("invalid box spec: {message}")
}

/// `kind` is `env` or `route`, `name` its key; never a value.
fn unset(kind: &str, name: &str, values: &Values, source: &Source) -> String {
    format!("{kind} {name:?} {}", values.missing(source))
}
