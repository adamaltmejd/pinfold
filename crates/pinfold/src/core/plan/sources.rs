//! Secret source declarations (`from` env var / `op://` reference) and resolved values.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};

use super::Plan;
use crate::core::login;

/// Where a secret's value comes from, as a `from` key names it: a
/// 1Password reference when it starts with `op://`, else a host variable.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Source {
    From(String),
    Op(String),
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

/// The host values a plan's sources name, keyed by source. A process
/// reads them once, and its later readers take this table. A project's owner
/// reads the variables from the environment its client gave it, and takes the
/// `op` values that client read. An unset variable, and a reference not yet
/// read, has no entry; a failed read keeps its cause. No `Debug`: it holds
/// secrets.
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

impl Values {
    /// The `op` values read, by reference.
    pub(crate) fn op_values(&self) -> BTreeMap<String, String> {
        self.values
            .iter()
            .filter_map(|(source, value)| match source {
                Source::Op(reference) => Some((reference.clone(), value.to_str()?.to_owned())),
                Source::From(_) => None,
            })
            .collect()
    }

    /// Take the `op` values another process read. A reference it did not
    /// send counts as read, so as missing.
    pub(crate) fn receive_op(&mut self, read: BTreeMap<String, String>) {
        self.op_read = true;
        for (reference, value) in read {
            self.values.insert(Source::Op(reference), value.into());
        }
    }

    /// Each variable `plan` names, from this process's environment. A name
    /// validation refuses is never read; nor is any `op` reference.
    pub fn read(plan: &Plan) -> Values {
        let mut values = Values::default();
        for (_, _, source) in plan.sources() {
            if let Ok(key @ Source::From(_)) = source
                && !values.values.contains_key(&key)
                && let Some(value) = std::env::var_os(key.name())
            {
                values.values.insert(key, value);
            }
        }
        values
    }

    /// Read each distinct `op` reference `plan` names, once, in `plan.sources()`
    /// order (env, injecting routes, then login routes), stopping at the first
    /// failure so a failed or timed-out read triggers no further `op` prompts.
    /// Only the process that starts a box calls this.
    pub fn read_op(&mut self, plan: &Plan) {
        self.op_read = true;
        let mut seen = BTreeSet::new();
        for (_, _, source) in plan.sources() {
            let Ok(Source::Op(reference)) = source else {
                continue;
            };
            if !seen.insert(reference.clone()) {
                continue;
            }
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
    pub(super) fn pending(&self, source: &Source) -> bool {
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
    pub(super) fn lacks(&self, source: &Source) -> bool {
        match source {
            Source::From(_) => self.get(source).is_none(),
            Source::Op(reference) => self.failed.contains_key(reference),
        }
    }
}

/// `kind` is `env` or `route`, `name` its key; never a value.
pub(super) fn unset(kind: &str, name: &str, values: &Values, source: &Source) -> String {
    format!("{kind} {name:?} {}", values.missing(source))
}
