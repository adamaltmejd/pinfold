//! Box spec parsing and validation: mounts, disks, environment, routes, and PSL checks.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use super::routes::{Login, Route, Serving, valid_route_address, validate_scope};
use super::sources::{Source, Values, unset};
use super::{Env, PROJECT_DISK_PREFIX, Plan, disk_gibibytes, invalid, memory_mib, valid_name};
use crate::core::r#box::{Refusal, RefusalReason};
use crate::core::{ca, login, profile, proxy};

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
            .and_then(|()| match plan
                .disks
                .iter()
                .find(|disk| disk.name.starts_with(PROJECT_DISK_PREFIX))
            {
                Some(disk) => Err(format!(
                    "disk {:?} is pinfold's: a caller disk name may not start with {PROJECT_DISK_PREFIX}",
                    disk.name
                )),
                None => Ok(()),
            })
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
    /// injecting headers, then login routes (`box up`'s check order).
    pub(crate) fn sources(
        &self,
    ) -> impl Iterator<Item = (&'static str, &str, Result<Source, &'static str>)> {
        let env = self
            .env
            .iter()
            .filter_map(|(name, value)| Some(("env", name.as_str(), value.source()?)));
        let inject = self
            .egress
            .iter()
            .flat_map(|egress| &egress.routes)
            .filter_map(|(name, route)| match route {
                Route::Inject(inject) => Some((name.as_str(), inject)),
                _ => None,
            })
            .flat_map(|(name, inject)| {
                inject
                    .headers
                    .values()
                    .map(move |header| ("route", name, header.source()))
            });
        let login = self
            .egress
            .iter()
            .flat_map(|egress| &egress.routes)
            .filter_map(|(name, route)| match route {
                Route::Login(login) => Some(("route", name.as_str(), login.source()?)),
                _ => None,
            });
        env.chain(inject).chain(login)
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
                login.resolve(values).map(|_| ())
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

/// The maximum number of disks and mounts one box attaches.
const MAX_ATTACHMENTS: usize = 13;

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

/// The Public Suffix List, pinned. The proxy admits a `.name` entry's
/// subdomains, so `.name` on or above a public suffix admits names an
/// attacker can register.
const PUBLIC_SUFFIX_LIST: &str = include_str!("../../../public_suffix_list.dat");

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
