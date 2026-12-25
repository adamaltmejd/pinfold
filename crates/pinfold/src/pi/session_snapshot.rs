//! In-memory comparison inputs. These are never retained in run records.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use serde::{Deserialize, Deserializer, Serialize};

use crate::core::image;
use crate::core::plan::{self, Env, MountKind, Plan, Source, Values, memory_mib};
use crate::dirs;
use crate::pi::config::Config;
use crate::pi::launch;

#[derive(Clone, PartialEq, Eq, Serialize)]
struct Bytes(String);

impl Bytes {
    fn new(bytes: &[u8]) -> Self {
        Self(crate::core::hex(bytes))
    }

    fn path(path: &Path) -> Self {
        Self::new(path.as_os_str().as_bytes())
    }

    fn canonical(path: &Path) -> io::Result<Self> {
        Ok(Self::path(&dirs::resolve_host_path(path)?))
    }

    fn value(values: &Values, source: &Source) -> Option<Self> {
        values.get(source).map(|value| Self::new(value.as_bytes()))
    }
}

impl<'de> Deserialize<'de> for Bytes {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        if value.len() % 2 != 0
            || !value
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err(serde::de::Error::custom("invalid encoded bytes"));
        }
        Ok(Self(value))
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Roots {
    config: Bytes,
    state: Bytes,
    cache: Bytes,
    home: Bytes,
    codex_home: Option<Bytes>,
}

impl Roots {
    fn resolve() -> io::Result<Self> {
        let home = dirs::home()?;
        Ok(Self {
            config: Bytes::canonical(&dirs::config_dir()?)?,
            state: Bytes::canonical(&dirs::state_dir()?)?,
            cache: Bytes::canonical(&dirs::cache_dir()?)?,
            home: Bytes::canonical(&home)?,
            // The helper inherits this selection. No helper or auth file is opened.
            codex_home: std::env::var_os("CODEX_HOME").map(|value| Bytes::new(value.as_bytes())),
        })
    }

    fn differences(&self, candidate: &Self) -> Vec<String> {
        let mut fields: Vec<String> = [
            (self.config != candidate.config, "roots.config"),
            (self.state != candidate.state, "roots.state"),
            (self.cache != candidate.cache, "roots.cache"),
            (self.home != candidate.home, "roots.home"),
            (self.codex_home != candidate.codex_home, "roots.codex_home"),
        ]
        .into_iter()
        .filter(|(different, _)| *different)
        .map(|(_, field)| field.to_string())
        .collect();
        fields.sort();
        fields
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProfileSelection {
    name: String,
    built_in: bool,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Image {
    source: String,
    reference: String,
    id: Option<String>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Resources {
    cpus: u32,
    memory_mib: u64,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Mount {
    host: Bytes,
    guest: Bytes,
    kind: MountKind,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
enum EnvSource {
    Exact {},
    From {
        name: String,
    },
    /// Compared by its reference: a joining client reads no `op` value.
    Op {
        reference: String,
    },
}

/// No disks: their names and guests follow the root and `project_mount`,
/// and a size applies only to a new disk.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Snapshot {
    roots: Roots,
    profile: ProfileSelection,
    image: Image,
    resources: Resources,
    mounts: Vec<Mount>,
    allow: Vec<String>,
    routes: BTreeMap<String, plan::Route>,
    route_values: BTreeMap<String, Option<Bytes>>,
    env_names: BTreeMap<String, EnvSource>,
    env_values: BTreeMap<String, Option<Bytes>>,
}

pub(crate) struct Resolved {
    pub(crate) snapshot: Snapshot,
    pub(crate) config: Config,
    pub(crate) plan: Plan,
    pub(crate) values: Values,
}

impl Snapshot {
    /// The owner's environment: the fixed names from this process's, and each
    /// `from` variable from `values`, this launch's one read.
    pub(crate) fn owner_environment(&self, values: &Values) -> Vec<(OsString, OsString)> {
        let mut names = std::collections::BTreeSet::from_iter(
            [
                "PATH",
                "HOME",
                "XDG_CONFIG_HOME",
                "XDG_STATE_HOME",
                "XDG_CACHE_HOME",
                "CODEX_HOME",
            ]
            .map(String::from),
        );
        let mut sources = std::collections::BTreeSet::from_iter(self.route_values.keys().cloned());
        for source in self.env_names.values() {
            if let EnvSource::From { name } = source {
                sources.insert(name.clone());
            }
        }
        names.retain(|name| !sources.contains(name));
        let fixed = names
            .into_iter()
            .filter_map(|name| Some((name.clone().into(), std::env::var_os(&name)?)));
        let sources = sources.into_iter().filter_map(|name| {
            let value = values.get(&Source::From(name.clone()))?;
            Some((name.into(), value.to_os_string()))
        });
        fixed.chain(sources).collect()
    }

    /// Resolve the project's configuration. Each `from`
    /// value is read here, once: a client's from its caller's environment,
    /// the owner's from the one its client gave it. A starting client reads
    /// its `op` values afterwards and the owner passes them as `op`. Only a
    /// `start` touches folders on the host: a joining client compares them
    /// as configured.
    pub(crate) fn resolve(
        project: &str,
        op: Option<BTreeMap<String, String>>,
        start: bool,
    ) -> io::Result<Resolved> {
        let roots = Roots::resolve()?;
        let config = Config::load(project)?;
        let image = launch::resolve_image(&config, project);
        // A joining client is compared first: a changed folder list is
        // `config-changed`, never this refusal.
        if start {
            launch::check_folder_guests(&config)?;
        }
        let plan = launch::build_plan(&config, project, &image)?;
        let mut values = Values::read(&plan);
        // The owner compares snapshots before anything checks its table: a
        // source edited since its client resolved is `config-changed`. The
        // box start then refuses a source without a value.
        let check = op.is_none();
        if let Some(op) = op {
            values.receive_op(op);
        }
        // Only a start touches a folder on the host, and admits it before
        // the box layer reads its contents. The snapshot holds each host as
        // written, which a start requires to be its real path.
        let mut checked = plan.clone();
        if start {
            for folder in &config.folders {
                crate::pi::config::admit_folder(project, folder, &config.profile)?;
            }
        } else {
            checked.mounts.clear();
        }
        crate::core::r#box::validate_project(&checked, check.then_some(&values), &config.profile)
            .map_err(io::Error::other)?;
        let memory_mib = memory_mib(&config.memory)
            .ok_or_else(|| io::Error::other("spec-invalid: invalid memory"))?;
        let identity = image::resolve_image(&image)?
            .filter(|image| image.runnable)
            .map(|image| image.id);
        let mounts = plan
            .mounts
            .iter()
            .map(|mount| Mount {
                host: Bytes::path(&mount.host),
                guest: Bytes::path(&mount.guest),
                kind: mount.kind,
            })
            .collect::<Vec<_>>();
        // An `op` source's value is never compared, so it is in neither
        // table: a joining client reads none.
        let route_values = plan
            .sources()
            .filter_map(|(kind, _, source)| match source {
                Ok(Source::From(from)) if kind == "route" => {
                    let value = Bytes::value(&values, &Source::From(from.clone()));
                    Some((from, value))
                }
                _ => None,
            })
            .collect();
        let mut env_names = BTreeMap::new();
        let mut env_values = BTreeMap::new();
        for (name, value) in &plan.env {
            let (source, value) = match (value, value.source()) {
                (Env::Exact(value), _) => (EnvSource::Exact {}, Some(Bytes::new(value.as_bytes()))),
                (_, Some(Ok(Source::Op(reference)))) => (EnvSource::Op { reference }, None),
                (_, Some(Ok(source))) => (
                    EnvSource::From {
                        name: source.name().to_string(),
                    },
                    Bytes::value(&values, &source),
                ),
                (_, _) => return Err(io::Error::other("spec-invalid: invalid env source")),
            };
            env_names.insert(name.clone(), source);
            env_values.insert(name.clone(), value);
        }
        let snapshot = Self {
            roots,
            profile: ProfileSelection {
                name: config.profile.name.clone(),
                built_in: config.profile.built_in,
            },
            image: Image {
                source: config.image_source().to_string(),
                reference: image,
                id: identity,
            },
            resources: Resources {
                cpus: config.cpus,
                memory_mib,
            },
            mounts,
            allow: config.allow.clone(),
            routes: config.routes.clone(),
            route_values,
            env_names,
            env_values,
        };
        Ok(Resolved {
            snapshot,
            config,
            plan,
            values,
        })
    }

    pub(crate) fn image_id(&self) -> Option<&str> {
        self.image.id.as_deref()
    }

    pub(crate) fn differences(&self, candidate: &Self) -> Vec<String> {
        let mut fields = self.roots.differences(&candidate.roots);
        fields.extend(
            [
                (self.profile != candidate.profile, "profile"),
                (self.image.source != candidate.image.source, "image.source"),
                (
                    self.image.reference != candidate.image.reference,
                    "image.ref",
                ),
                (self.image.id != candidate.image.id, "image.id"),
                (self.resources != candidate.resources, "resources"),
                (self.mounts != candidate.mounts, "mounts"),
                (self.allow != candidate.allow, "allow"),
                (self.routes != candidate.routes, "routes.declarations"),
                (self.route_values != candidate.route_values, "routes.values"),
                (self.env_names != candidate.env_names, "env.names"),
                (self.env_values != candidate.env_values, "env.values"),
            ]
            .into_iter()
            .filter(|(different, _)| *different)
            .map(|(_, field)| field.to_string()),
        );
        fields.sort();
        fields
    }
}
