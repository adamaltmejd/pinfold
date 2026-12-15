//! The box spec: the JSON a caller gives `box up`, parsed into a [`Plan`].

mod routes;
mod sources;
mod validate;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

pub(crate) use routes::LOGIN_PLACEHOLDER;
pub use routes::{GITHUB_REDIRECTS, PiCredential, PiProvider, Route, Target};
pub use sources::{Source, Values};
pub use validate::check_reserved_labels;
pub(crate) use validate::guest_path;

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
    /// Guest-facing project metadata for `/etc/pinfold/status.json`: set by
    /// the pi layer, never read from a box spec.
    #[serde(skip)]
    pub project_status: Option<BoxProjectStatus>,
}

/// Guest-facing project metadata written into `/etc/pinfold/status.json`.
#[derive(Debug, Clone, Serialize)]
pub struct BoxProjectStatus {
    pub name: String,
    pub path: String,
    pub mount: String,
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

/// The prefix of a project's disk names. Only a project creates such a
/// disk, so a disk of a project's names is that project's.
pub const PROJECT_DISK_PREFIX: &str = "pin-";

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
