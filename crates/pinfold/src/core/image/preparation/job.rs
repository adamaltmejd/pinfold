//! A finite build transaction. The VMM sees only its fixed role's disks.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nix::dir::{Dir, Type};
use nix::fcntl::{AtFlags, Flock, OFlag};
use nix::sys::stat::{Mode, SFlag, fstatat};
use serde::{Deserialize, Serialize};
use tokio::signal::unix::{SignalKind, signal};

use super::catalog::{self, Verified};
use super::vmm;
use super::{LOCAL_BASE_BYTES, OCI_BYTES};
use crate::core::image::BuildRequest;
use crate::core::ownership::Claim;
use crate::core::pipe::check_cancel;
use crate::core::plan::Egress;
use crate::core::runtime::exec_transport::put;
use crate::core::{artifacts, clean, pipe, proxy, runs, sha256_hex};
use crate::formatting::terminal_text;
use crate::init::exec_wire::{FAILED, write_frame};
use crate::init::{BOOT, READY};

const CACHE_BYTES: u64 = 8 << 30;
/// The build phase's work disk, in the cache directory.
const CACHE_DISK: &str = "cache.ext4";
/// The conversion's work disk, in the job's state directory.
const CONVERTER_DISK: &str = "converter.ext4";
/// A job's input disk and selected-bases staging, in its phase directory.
const INPUT_DISK: &str = "input.ext4";
const STAGING_DISK: &str = "selected.staging.ext4";
const WORK_BYTES: u64 = 7 << 30;
pub(super) const JOB_TIME: Duration = Duration::from_secs(300);
const INPUT_BYTES: u64 = 512 << 20;
// Context and selected bases have independent limits. Each charged entry
// costs at least 4 KiB; include the uncharged tree roots before overhead.
const SELECTED_BYTES: u64 = {
    let entries = (INPUT_BYTES + LOCAL_BASE_BYTES) / 4096 + 3;
    let kib = entries * 4;
    (kib + kib / 10 + entries / 4 + 16384).div_ceil(4) * 4096
};
const JSON_BYTES: usize = 1 << 20;
/// The longest a stopped job's VMs may hold their images.
const STOPPED_WAIT: std::time::Duration = std::time::Duration::from_secs(5);
const LOG_BYTES: usize = 64 << 10;
const BUILD_HOSTS: &[&str] = &[
    "registry-1.docker.io",
    "auth.docker.io",
    "production.cloudfront.docker.com",
    "docker-images-prod.s3.dualstack.us-east-1.amazonaws.com",
    "deb.debian.org",
    "github.com",
    "api.github.com",
    "release-assets.githubusercontent.com",
    "downloads.claude.ai",
    "registry.npmjs.org",
    "cli.github.com",
];

#[derive(Clone, Serialize)]
struct Base {
    reference: String,
    digest: String,
    directory: String,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "lowercase")]
enum Phase {
    Build,
    Convert,
}

impl Phase {
    fn egress(self) -> bool {
        !matches!(self, Self::Convert)
    }
}

#[derive(Serialize)]
struct Job<'a> {
    phase: Phase,
    cache: bool,
    build_arg: Option<&'a (String, String)>,
    labels: &'a BTreeMap<String, String>,
    bases: Vec<Base>,
}

struct Prepared {
    boot: vmm::Boot,
    cache_disk: PathBuf,
    input: PathBuf,
    dirty: PathBuf,
    cache: bool,
    input_bytes: u64,
    inputs: Arc<Mutex<Inputs>>,
}

#[derive(Default)]
struct Inputs {
    build_arg: Option<(String, String)>,
    contexts: Vec<Base>,
    metadata: Vec<catalog::BaseMetadata>,
    served: BTreeSet<usize>,
    sources: Vec<catalog::Source>,
    // Only native discovery's actual local inputs remain leased to publication.
    leases: Vec<(String, PathBuf, Flock<File>)>,
}

impl Inputs {
    fn local_resolutions(&self) -> Vec<catalog::Resolution> {
        self.served
            .iter()
            .map(|index| {
                let base = &self.contexts[*index];
                let identifier = format!("oci-layout://{}@{}", base.reference, base.digest);
                catalog::Resolution {
                    requested: identifier.clone(),
                    effective: identifier,
                    digest: base.digest.clone(),
                    store: Some(format!("base{index}")),
                }
            })
            .collect()
    }

    fn config(&mut self, bytes: &[u8]) -> io::Result<&[u8]> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Query {
            store: String,
            reference: String,
        }
        let query: Query = serde_json::from_slice(bytes).map_err(io::Error::other)?;
        let index = query
            .store
            .strip_prefix("base")
            .and_then(|index| index.parse::<usize>().ok())
            .filter(|index| query.store == format!("base{index}"))
            .ok_or_else(|| io::Error::other("image-output: invalid metadata store"))?;
        let base = self
            .contexts
            .get(index)
            .filter(|base| query.reference == format!("{}@{}", base.reference, base.digest))
            .ok_or_else(|| io::Error::other("image-output: unknown metadata binding"))?;
        let id = base.digest.clone();
        // Selection is host authority, recorded before any configuration byte is sent.
        self.served.insert(index);
        catalog::discovery(&serde_json::to_vec(&serde_json::json!({
            "resolutions": self.local_resolutions()
        }))?)?;
        let ids: BTreeSet<_> = self
            .served
            .iter()
            .map(|index| self.contexts[*index].digest.as_str())
            .collect();
        let mut budget = InputBudget::new(catalog::METADATA_BYTES);
        for image in self
            .metadata
            .iter()
            .filter(|image| ids.contains(image.id.as_str()))
        {
            budget.charge(image.config.len() as u64)?;
        }
        self.metadata
            .iter()
            .find(|image| image.id == id)
            .map(|image| image.config.as_slice())
            .ok_or_else(|| io::Error::other("image-base-changed: frozen metadata missing"))
    }
}

pub(super) struct InputBudget {
    bytes: u64,
    limit: u64,
}

impl Default for InputBudget {
    fn default() -> Self {
        Self::new(INPUT_BYTES)
    }
}

impl InputBudget {
    fn new(limit: u64) -> Self {
        Self { bytes: 0, limit }
    }

    fn charge(&mut self, bytes: u64) -> io::Result<()> {
        let allocated = bytes
            .max(1)
            .div_ceil(4096)
            .checked_mul(4096)
            .ok_or_else(|| io::Error::other("resource: build input size"))?;
        self.bytes = self
            .bytes
            .checked_add(allocated)
            .filter(|bytes| *bytes <= self.limit)
            .ok_or_else(|| io::Error::other("resource: build input size"))?;
        Ok(())
    }
}

/// The work disks a build job's VMs may write, from the job's state
/// directory.
fn work_images(state: &Path) -> [PathBuf; 2] {
    let cache = state.parent().unwrap_or(state);
    [cache.join(CACHE_DISK), state.join(CONVERTER_DISK)]
}

/// Every image a job's VMs may write, the macOS formatter's targets
/// included. The claim records them before any VM starts, so its liveness
/// covers them (`runtime::vm_alive`).
fn job_images(state: &Path) -> Vec<PathBuf> {
    let mut images = work_images(state).to_vec();
    images.extend([
        state.join("build").join(INPUT_DISK),
        state.join("build").join(STAGING_DISK),
        state.join("convert").join(INPUT_DISK),
    ]);
    images
}

pub fn build(request: BuildRequest) -> io::Result<Result<(), String>> {
    crate::core::runtime::runtime().preflight()?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(transaction(request))
}

async fn transaction(request: BuildRequest) -> io::Result<Result<(), String>> {
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    let cancel = Arc::new(AtomicBool::new(false));
    let (name, cache) = super::cache()?;
    let claim = tokio::select! {
        result = Claim::take(&name) => result?,
        _ = interrupt.recv() => return Err(io::ErrorKind::Interrupted.into()),
        _ = terminate.recv() => return Err(io::ErrorKind::Interrupted.into()),
    }
    .ok_or_else(|| io::Error::other("builder-in-use: another build owns the cache"))?;
    let state = cache.join("job");
    // Recover a dead owner's claim as prune does, then this version's tree.
    let restoring = {
        let (name, state, cancel) = (name.clone(), state.clone(), cancel.clone());
        tokio::task::spawn_blocking(move || {
            let restored = crate::core::process::with_cancellation(cancel, || {
                super::retire_orphan_job(&name, claim.name_lock())?;
                writable_snapshot(&state)
            });
            (claim, restored)
        })
    };
    tokio::pin!(restoring);
    let restored = tokio::select! {
        result = &mut restoring => Some(result.map_err(io::Error::other)?),
        _ = interrupt.recv() => None,
        _ = terminate.recv() => None,
    };
    let Some((mut claim, restored)) = restored else {
        cancel.store(true, Ordering::Release);
        let _ = restoring.await;
        return Err(io::ErrorKind::Interrupted.into());
    };
    restored?;
    vmm::claimed(&claim)?;
    claim.prepare(&state, false, job_images(&state))?;
    // Only a confirmed cleanup removes the record: a VM may hold its images.
    claim.starting();
    let mut proxy = None;
    let result = {
        let work = run_transaction(
            request,
            state.clone(),
            cancel.clone(),
            &mut claim,
            &mut proxy,
        );
        tokio::pin!(work);
        tokio::select! {
            result = &mut work => result,
            _ = interrupt.recv() => {
                cancel.store(true, Ordering::Release);
                work.await
            },
            _ = terminate.recv() => {
                cancel.store(true, Ordering::Release);
                work.await
            },
        }
    };
    // Proxy workers end before retirement can authorize resource deletion.
    let stopped_proxy = proxy.as_mut().map_or(Ok(()), |(server, _)| server.stop());
    // A wait error is not proof of death. Recheck the VMM's image locks
    // before deleting state. A VM VZ never confirmed stopped may lock its
    // images later: its claim and state stay for recovery.
    let unconfirmed = matches!(&result, Err(error) if crate::core::runtime::unconfirmed(error));
    let cleanup = async {
        stopped_proxy?;
        if unconfirmed {
            claim.finish(false).await?;
            return Err(io::Error::other("a VM may still run; its claim stays"));
        }
        crate::core::runtime::wait_released(&name, STOPPED_WAIT)?;
        claim.retire_previous()?;
        let writable = tokio::task::spawn_blocking(move || {
            writable_snapshot(&state)?;
            crate::core::absent_ok(fs::remove_dir_all(&state))
        })
        .await
        .map_err(io::Error::other)
        .and_then(|result| result);
        let sockets = vmm::released(&claim);
        let cleanup = claim.finish(writable.is_ok() && sockets.is_ok()).await;
        writable.and(sockets).and(cleanup)
    }
    .await;
    if let Err(error) = cleanup {
        eprintln!("pinfold: build cleanup: {error}");
    }
    match result {
        Ok(durability_error) => {
            if let Some(error) = durability_error {
                eprintln!(
                    "pinfold: image-store: build committed; crash durability not confirmed: {error}"
                );
            }
            Ok(Ok(()))
        }
        Err(error) => Ok(Err(error.to_string())),
    }
}

async fn run_transaction(
    request: BuildRequest,
    state: PathBuf,
    cancel: Arc<AtomicBool>,
    claim: &mut Claim,
    proxy: &mut Option<(proxy::Server, vmm::Proxy)>,
) -> io::Result<Option<String>> {
    let preparing = {
        let state = state.clone();
        let cancel = cancel.clone();
        tokio::task::spawn_blocking(move || {
            let prepared = prepare(&request, &state, &cancel)?;
            Ok::<_, io::Error>((request, prepared))
        })
    };
    let prepared = watch_worker(preparing, &cancel, claim, None).await?;
    let (request, prepared) = prepared;
    check_cancel(&cancel)?;
    let generation = claim.generation().to_string();
    runs::create(&generation)?;
    let mut hosts: Vec<String> = BUILD_HOSTS.iter().map(|host| (*host).to_string()).collect();
    hosts.extend_from_slice(&request.allow);
    runs::write_launch(
        &generation,
        serde_json::json!({
            "kind": "build",
            "pinfold": env!("CARGO_PKG_VERSION"),
            "tags": request.tags,
            "builder": artifacts::builder_identity(),
            "egress": { "allow": hosts, "routes": {} },
            "resources": {
                "policy": "candidate",
                "vcpus": 2, "memory_mib": 2560,
                "cache_bytes": CACHE_BYTES, "converter_work_bytes": WORK_BYTES,
                "input_bytes": INPUT_BYTES,
                "job_deadline_seconds": JOB_TIME.as_secs(),
            },
        }),
    )?;
    let egress_log = runs::egress_log(&generation)?;
    let (incoming, port) = vmm::proxy(&generation)?;
    let server = proxy::start(
        incoming,
        &Egress {
            allow: hosts,
            routes: BTreeMap::new(),
        },
        &Default::default(),
        None,
        None,
        egress_log.clone(),
    )?;
    let (audit, port) = proxy.insert((server, port));
    let port = &*port;
    eprintln!(
        "pinfold: build run {generation}; egress log {}",
        egress_log.display()
    );
    let built = run_job(
        &state.join("build"),
        &prepared,
        &prepared.cache_disk,
        &prepared.input,
        Phase::Build,
        &request.labels,
        &state.join("oci"),
        &cancel,
        claim,
        audit,
        port,
    )
    .await?;
    let mut verified = match built {
        Received::Oci(verified) => verified,
        Received::Failed(detail) => return Err(io::Error::other(detail)),
        _ => return Err(io::Error::other("image-output: unexpected root")),
    };
    verified.sources = prepared
        .inputs
        .lock()
        .map_err(|_| io::Error::other("builder inputs poisoned"))?
        .sources
        .clone();
    let recipe = sha256_hex(
        [
            include_bytes!("../../../../builder.toml").as_slice(),
            include_bytes!("../../../../vmm.toml").as_slice(),
            include_bytes!("job.rs").as_slice(),
            include_bytes!("../../../../src/init/builder.rs").as_slice(),
            include_bytes!("../../../../src/init/firecracker.rs").as_slice(),
        ]
        .into_iter()
        .chain(vmm::SOURCES.iter().copied())
        .collect::<Vec<_>>()
        .concat(),
    );
    let converting = {
        let state = state.clone();
        let cancel = cancel.clone();
        let recipe = recipe.clone();
        tokio::task::spawn_blocking(move || {
            check_cancel(&cancel)?;
            let cached = catalog::complete_root(&verified.id, &recipe)?;
            check_cancel(&cancel)?;
            if cached.is_none() {
                prepare_conversion(&verified, &state, &cancel)?;
            }
            Ok::<_, io::Error>((verified, cached))
        })
    };
    let conversion = watch_worker(converting, &cancel, claim, Some(&mut audit.failure)).await?;
    let (verified, cached) = conversion;
    let converted = if let Some(cached) = cached {
        cached
    } else {
        let root_file = state.join("converted.ext4");
        match run_job(
            &state.join("convert"),
            &prepared,
            &state.join(CONVERTER_DISK),
            &state.join("conversion-input"),
            Phase::Convert,
            &request.labels,
            &root_file,
            &cancel,
            claim,
            audit,
            port,
        )
        .await?
        {
            Received::Root(sha, bytes) => (root_file, sha, bytes),
            Received::Failed(detail) => return Err(io::Error::other(detail)),
            _ => return Err(io::Error::other("image-output: unexpected OCI")),
        }
    };
    check_cancel(&cancel)?;
    // VZ's handoff refuses past the connection cap before the proxy logs it.
    // A refusal that exhausts the log, or a proxy worker that has exited,
    // fails the build before the commit.
    audit.audited()?;
    let worker_cancel = cancel.clone();
    let publishing = tokio::task::spawn_blocking(move || {
        check_cancel(&worker_cancel)?;
        catalog::publish(
            verified,
            &converted.0,
            &converted.1,
            converted.2,
            &recipe,
            &request.tags,
            &worker_cancel,
        )
    });
    watch_publication(publishing, &cancel, claim, &mut audit.failure).await
}

fn prepare(request: &BuildRequest, state: &Path, cancel: &AtomicBool) -> io::Result<Prepared> {
    check_cancel(cancel)?;
    let boot = vmm::Boot::prepare(state, cancel)?;
    let cache = state.parent().expect("the job is in the cache");
    let cache_disk = cache.join(CACHE_DISK);
    let dirty = cache.join("unclean");
    if dirty.exists() {
        crate::core::absent_ok(fs::remove_file(&cache_disk))?;
    }
    mark_unclean(&dirty)?;
    if !cache_disk.exists() {
        vmm::empty_disk(&cache_disk, CACHE_BYTES, cancel)?;
    }
    let bases = catalog::base_metadata(cancel)?;
    let input = state.join("input");
    let mut budget = InputBudget::default();
    catalog::directory(&input.join("context"))?;
    copy_tree(
        &fs::canonicalize(&request.context)?,
        &input.join("context"),
        cancel,
        &mut budget,
    )?;
    catalog::directory(&input.join("recipe"))?;
    copy_file(
        &fs::canonicalize(&request.containerfile)?,
        &input.join("recipe/Dockerfile"),
        cancel,
        &mut budget,
    )?;
    // BuildKit reads `<recipe>.dockerignore` beside the recipe in place of
    // the context's `.dockerignore`, which the context copy carries.
    let mut ignore = request.containerfile.clone().into_os_string();
    ignore.push(".dockerignore");
    match fs::canonicalize(&ignore) {
        Ok(ignore) => copy_file(
            &ignore,
            &input.join("recipe/Dockerfile.dockerignore"),
            cancel,
            &mut budget,
        )?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let context_bytes = budget.bytes;
    // A managed build's CLI resolved its base profile image before this
    // snapshot. Keep that identity even if another publisher has since
    // moved latest.
    let selected_base = request
        .labels
        .get(clean::BASE_LABEL)
        .filter(|base| !base.is_empty())
        .filter(|_| {
            [clean::PROJECT_LABEL, clean::PROFILE_LABEL]
                .iter()
                .any(|family| {
                    request
                        .labels
                        .get(*family)
                        .is_some_and(|source| !source.is_empty())
                })
        })
        .map(|expected| {
            bases
                .iter()
                .find(|image| {
                    &image.id == expected
                        && image
                            .labels
                            .get(clean::PROFILE_LABEL)
                            .is_some_and(|profile| !profile.is_empty())
                })
                .ok_or_else(|| {
                    io::Error::other(
                        "image-base-changed: selected local profile is no longer present",
                    )
                })
        })
        .transpose()?;
    let selected_reference = selected_base.map(|image| {
        format!(
            "localhost/pinfold/profile-{}",
            image.labels[clean::PROFILE_LABEL]
        )
    });
    if bases.len() > 4096 {
        return Err(io::Error::other("resource: local base metadata count"));
    }
    let mut contexts = BTreeMap::new();
    for image in &bases {
        check_cancel(cancel)?;
        for reference in &image.references {
            let reference = reference.strip_suffix(":latest").unwrap_or(reference);
            let selected = selected_reference.as_deref() == Some(reference);
            let selected_image = if selected {
                selected_base.expect("a selected reference has a selected base")
            } else {
                image
            };
            contexts.insert(
                reference.to_string(),
                Base {
                    reference: reference.to_string(),
                    digest: selected_image.id.clone(),
                    directory: String::new(),
                },
            );
        }
    }
    let contexts: Vec<_> = contexts.into_values().collect();
    write_job(
        &input,
        &Job {
            phase: Phase::Build,
            cache: request.cache,
            build_arg: request.build_arg.as_ref(),
            labels: &BTreeMap::new(),
            bases: contexts.clone(),
        },
        &mut budget,
    )?;
    source_policy(
        &input,
        "docker-image://localhost/pinfold/*",
        &BTreeMap::new(),
        &mut budget,
    )?;
    check_cancel(cancel)?;
    Ok(Prepared {
        boot,
        cache_disk,
        input,
        dirty,
        cache: request.cache,
        input_bytes: context_bytes,
        inputs: Arc::new(Mutex::new(Inputs {
            build_arg: request.build_arg.clone(),
            contexts,
            metadata: bases,
            ..Inputs::default()
        })),
    })
}

fn select_bases(
    inputs: &mut Inputs,
    input: &Path,
    input_bytes: u64,
    mut resolutions: Vec<catalog::Resolution>,
    labels: &BTreeMap<String, String>,
    cache: bool,
    cancel: &AtomicBool,
) -> io::Result<()> {
    if resolutions.iter().any(|resolution| {
        resolution.store.is_some() || resolution.requested.starts_with("oci-layout://")
    }) {
        return Err(io::Error::other(
            "image-output: guest selected local metadata",
        ));
    }
    resolutions.extend(inputs.local_resolutions());
    catalog::discovery(&serde_json::to_vec(
        &serde_json::json!({"resolutions": resolutions}),
    )?)?;
    let selected: BTreeMap<_, _> = inputs
        .served
        .iter()
        .map(|index| {
            let base = &inputs.contexts[*index];
            (base.reference.clone(), base.clone())
        })
        .collect();
    let mut remote = BTreeMap::new();
    let mut resolved = BTreeMap::new();
    for resolution in resolutions {
        check_cancel(cancel)?;
        if resolution.store.is_some() {
            resolved.insert(resolution.requested, resolution.digest);
        } else {
            let pinned = |identifier: &str| -> io::Result<String> {
                let image = identifier
                    .strip_prefix("docker-image://")
                    .ok_or_else(|| io::Error::other("image-output: unknown discovery source"))?;
                let reference = if let Some((reference, digest)) = image.split_once('@') {
                    if digest != resolution.digest {
                        return Err(io::Error::other("image-output: resolution digest mismatch"));
                    }
                    reference
                } else {
                    image
                };
                if reference.is_empty() || reference.starts_with("localhost/pinfold/") {
                    return Err(io::Error::other(
                        "image-output: invalid or registry-resolved managed base",
                    ));
                }
                Ok(format!("docker-image://{reference}@{}", resolution.digest))
            };
            pinned(&resolution.requested)?;
            let target = pinned(&resolution.effective)?;
            if remote
                .insert(resolution.requested, target.clone())
                .is_some_and(|previous| previous != target)
            {
                return Err(io::Error::other(
                    "image-base-changed: remote source changed during discovery",
                ));
            }
            resolved.insert(target, resolution.digest);
        }
    }
    let ids: BTreeSet<_> = selected.values().map(|base| base.digest.clone()).collect();
    let bases = catalog::lease_bases(&ids, cancel)?;
    catalog::directory(&input.join("bases"))?;
    let mut base_budget = InputBudget::new(LOCAL_BASE_BYTES);
    let mut layouts = BTreeMap::new();
    for (index, (id, path, _lease)) in bases.iter().enumerate() {
        check_cancel(cancel)?;
        let relative = format!("bases/{index}");
        let target = input.join(&relative);
        catalog::directory(&target)?;
        copy_tree(path, &target, cancel, &mut base_budget)?;
        layouts.insert(id.clone(), format!("/selected/{relative}"));
    }
    let mut contexts = Vec::new();
    for mut base in selected.into_values() {
        base.directory = layouts[&base.digest].clone();
        contexts.push(base);
    }
    let mut budget = InputBudget {
        bytes: input_bytes,
        ..InputBudget::default()
    };
    write_job(
        input,
        &Job {
            phase: Phase::Build,
            cache,
            build_arg: inputs.build_arg.as_ref(),
            labels,
            bases: contexts,
        },
        &mut budget,
    )?;
    source_policy(input, "docker-image://*", &remote, &mut budget)?;
    inputs.leases = bases;
    inputs.sources = resolved
        .into_iter()
        .map(|(uri, digest)| catalog::Source { uri, digest })
        .collect();
    Ok(())
}

fn prepare_conversion(verified: &Verified, state: &Path, cancel: &AtomicBool) -> io::Result<()> {
    let input = state.join("conversion-input");
    let mut base_budget = InputBudget::new(OCI_BYTES);
    for path in ["context", "recipe", "bases/0"] {
        catalog::directory(&input.join(path))?;
    }
    copy_tree(
        &verified.directory,
        &input.join("bases/0"),
        cancel,
        &mut base_budget,
    )?;
    let conversion_id = conversion_base(
        &input.join("bases/0"),
        &verified.id,
        cancel,
        &mut base_budget,
    )?;
    let mut budget = InputBudget::default();
    budget.charge(4096)?;
    fs::write(
        input.join("recipe/Dockerfile"),
        format!("FROM --platform=linux/{} prepared\n", catalog::ARCHITECTURE),
    )?;
    write_job(
        &input,
        &Job {
            phase: Phase::Convert,
            cache: false,
            build_arg: None,
            labels: &verified.labels,
            bases: vec![Base {
                reference: "prepared".into(),
                digest: conversion_id,
                directory: "/input/bases/0".into(),
            }],
        },
        &mut budget,
    )?;
    source_policy(&input, "docker-image://*", &BTreeMap::new(), &mut budget)?;
    vmm::empty_disk(&state.join(CONVERTER_DISK), WORK_BYTES, cancel)
}

fn conversion_base(
    layout: &Path,
    id: &str,
    cancel: &AtomicBool,
    budget: &mut InputBudget,
) -> io::Result<String> {
    // This private copy has already passed OCI admission. FROM must flatten its
    // layers without treating inherited ONBUILD instructions as new work.
    let blobs = layout.join("blobs/sha256");
    let mut manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(blobs.join(catalog::digest_hex(id)?))?)
            .map_err(io::Error::other)?;
    let config_id = manifest["config"]["digest"]
        .as_str()
        .ok_or_else(|| io::Error::other("image-prepare: missing configuration digest"))?;
    let mut config: serde_json::Value =
        serde_json::from_slice(&fs::read(blobs.join(catalog::digest_hex(config_id)?))?)
            .map_err(io::Error::other)?;
    let mut removed = false;
    if let Some(fields) = config.as_object_mut() {
        // BuildKit's Go decoder also accepts case-insensitive field aliases.
        for (name, value) in fields {
            if name.eq_ignore_ascii_case("config")
                && let Some(fields) = value.as_object_mut()
            {
                fields.retain(|name, _| {
                    let keep = !name.eq_ignore_ascii_case("OnBuild");
                    removed |= !keep;
                    keep
                });
            }
        }
    }
    if !removed {
        return Ok(id.to_string());
    }
    let mut blob = |bytes: Vec<u8>| -> io::Result<(String, usize)> {
        check_cancel(cancel)?;
        budget.charge(bytes.len() as u64)?;
        let hash = sha256_hex(&bytes);
        catalog::new_file(&blobs.join(&hash))?.write_all(&bytes)?;
        Ok((format!("sha256:{hash}"), bytes.len()))
    };
    let (config_id, config_size) = blob(serde_json::to_vec(&config)?)?;
    manifest["config"]["digest"] = config_id.into();
    manifest["config"]["size"] = config_size.into();
    let (manifest_id, manifest_size) = blob(serde_json::to_vec(&manifest)?)?;
    let index = catalog::canonical_index(&manifest_id, manifest_size as u64)?;
    check_cancel(cancel)?;
    budget.charge(index.len() as u64)?;
    fs::write(layout.join("index.json"), index)?;
    Ok(manifest_id)
}

enum Received {
    Oci(Verified),
    Root(String, u64),
    Failed(String),
}

#[allow(clippy::too_many_arguments)]
async fn run_job(
    state: &Path,
    prepared: &Prepared,
    work: &Path,
    input: &Path,
    phase: Phase,
    expected: &BTreeMap<String, String>,
    output_path: &Path,
    cancel: &Arc<AtomicBool>,
    claim: &mut Claim,
    audit: &mut proxy::Server,
    port: &vmm::Proxy,
) -> io::Result<Received> {
    check_cancel(cancel)?;
    catalog::directory(state)?;
    let disk = state.join(INPUT_DISK);
    let selected_disk = state.join("selected.ext4");
    let formatting = {
        let input = input.to_path_buf();
        let disk = disk.clone();
        let selected_disk = selected_disk.clone();
        let cancel = cancel.clone();
        tokio::task::spawn_blocking(move || {
            vmm::input_disk(&input, &disk, &cancel)?;
            if phase.egress() {
                let file = catalog::new_file(&selected_disk)?;
                file.set_len(SELECTED_BYTES)?;
                Ok(Some(file))
            } else {
                Ok(None)
            }
        })
    };
    let handoff = watch_worker(formatting, cancel, claim, Some(&mut audit.failure)).await?;
    check_cancel(cancel)?;
    let mut drives = vec![(work.to_path_buf(), true), (disk, false)];
    if handoff.is_some() {
        drives.push((selected_disk.clone(), false));
    }
    let mut vm = vmm::Vm::start(
        &prepared.boot,
        state,
        claim.generation(),
        phase.egress().then_some(port),
        &drives,
    )?;
    let deadline = Instant::now() + JOB_TIME;
    // All fallible work after start is inside this future. Every result flows
    // through the VM's stop below before the caller can release ownership.
    let received = async {
        let stream = tokio::select! {
            stream = vm.boot() => stream,
            _ = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => Err(io::Error::other("resource: builder job deadline")),
            _ = cancelled(cancel) => Err(io::ErrorKind::Interrupted.into()),
            _ = claim.stop_requested() => { cancel.store(true, Ordering::Release); Err(io::ErrorKind::Interrupted.into()) },
            _ = &mut audit.failure => { cancel.store(true, Ordering::Release); Err(io::Error::other("audit-log: builder audit failed")) },
        }?;
        stream.set_nonblocking(true)?;
        let end = vm.ender();
        let cancellation = cancel.clone();
        let expected = expected.clone();
        let destination = output_path.to_path_buf();
        let selected = state.join("selected");
        let staging = state.join(STAGING_DISK);
        let inputs = prepared.inputs.clone();
        let input_bytes = prepared.input_bytes;
        let cache = prepared.cache;
        let reader = tokio::task::spawn_blocking(move || {
            let mut reader = JobReader { stream, deadline, cancel: cancellation };
            let mut request = vec![0; 8];
            request.push(u8::from(phase.egress()));
            put(&mut request, vmm::ROOT.as_bytes());
            put(&mut request, b""); // A build keeps a tmpfs /tmp.
            let [work_device, input_device, selected_device] = vmm::ATTACHMENTS.map(str::as_bytes);
            let mut attachments = vec![
                (work_device, b"/work".as_slice(), true),
                (input_device, b"/input".as_slice(), false),
            ];
            if phase.egress() {
                attachments.push((selected_device, b"/selected", false));
            }
            request.extend((attachments.len() as u32).to_be_bytes());
            for (device, path, writable) in attachments {
                put(&mut request, device); put(&mut request, path);
                request.push(u8::from(writable));
                request.push(0); // Builder attachments are never new managed disks.
                request.push(0); // Builder mounts are not deferred.
                request.push(0); // Each is a block device.
            }
            request.extend(0u32.to_be_bytes());
            request.extend(0u32.to_be_bytes());
            put(&mut request, b""); // No box CA: a build has no routed host.
            write_frame(&mut reader, BOOT, &request)?;
            let mut handoff = handoff;
            let mut lookup_open = phase.egress();
            loop {
                let mut prefix = [0; 5];
                reader.read_exact(&mut prefix)?;
                let length = u32::from_be_bytes(prefix[1..].try_into().unwrap()) as usize;
                let kind = prefix[0];
                if length > if matches!(kind, b'Q' | b'L') { JSON_BYTES } else { LOG_BYTES } {
                    return Err(io::Error::other("image-output: job reply limit"));
                }
                let mut payload = vec![0; length];
                reader.read_exact(&mut payload)?;
                match kind {
                b'Q' if lookup_open => {
                    let mut inputs = inputs.lock().map_err(|_| io::Error::other("builder inputs poisoned"))?;
                    let config = inputs.config(&payload)?;
                    write_frame(&mut reader, b'R', config)?;
                },
                b'L' if lookup_open => {
                    lookup_open = false;
                    let resolutions = catalog::discovery(&payload)?;
                    let mut inputs = inputs.lock().map_err(|_| io::Error::other("builder inputs poisoned"))?;
                    select_bases(&mut inputs, &selected, input_bytes, resolutions, &expected, cache, &reader.cancel)?;
                    vmm::input_disk(&selected, &staging, &reader.cancel)?;
                    populate(handoff.take().ok_or_else(|| io::Error::other("image-output: missing input slot"))?,
                        &staging, &selected_disk, deadline, &reader.cancel)?;
                    write_frame(&mut reader, b'G', &[])?;
                },
                READY if payload.is_empty() && !lookup_open => break,
                FAILED => {
                    let detail = String::from_utf8(payload)
                        .map_err(|_| io::Error::other("image-output: invalid failure diagnostic"))?;
                    let detail = terminal_text(&detail);
                    // A bare F still reports its bounded diagnostic, but proves
                    // nothing about the writable cache's shutdown.
                    catalog::receive_failure_end(&mut reader, &end)
                        .map_err(|_| io::Error::other(detail.clone()))?;
                    return Ok(Received::Failed(detail));
                },
                _ => return Err(io::Error::other("image-output: missing successful job handshake")),
                }
            }
            match phase {
                Phase::Build => catalog::receive(&mut reader, &destination, &expected, &end).map(Received::Oci),
                Phase::Convert => catalog::receive_root(&mut reader, &destination, &end).map(|(sha,size)| Received::Root(sha,size)),
            }
        });
        tokio::pin!(reader);
        tokio::select! {
            result = &mut reader => result.map_err(io::Error::other)?,
            // A FAILED's detail says more than the failure; the reader's
            // own cancellation (`JobReader::error`) says less.
            failure = vm.failed() => {
                cancel.store(true, Ordering::Release);
                match reader.await {
                    Ok(Err(error)) if error.kind() != io::ErrorKind::ConnectionAborted => Err(error),
                    _ => Err(failure),
                }
            },
            _ = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => {
                cancel.store(true, Ordering::Release);
                unconfirmed_or(reader.await, io::Error::other("resource: builder job deadline"))
            },
            _ = claim.stop_requested() => {
                cancel.store(true, Ordering::Release);
                unconfirmed_or(reader.await, io::ErrorKind::Interrupted.into())
            },
            _ = &mut audit.failure => {
                cancel.store(true, Ordering::Release);
                unconfirmed_or(reader.await, io::Error::other("audit-log: builder audit failed"))
            },
        }
    }.await;
    // The job's own error says more than the VM's, unless VZ never
    // confirmed the stop; the VM's still fails an otherwise complete job.
    let received = match vm.stop().await {
        Err(error) if crate::core::runtime::unconfirmed(&error) => return Err(error),
        stopped => received.and_then(|received| stopped.map(|()| received))?,
    };
    if phase.egress() && matches!(&received, Received::Oci(_) | Received::Failed(_)) {
        clean_cache(prepared, cancel, claim, audit).await?;
    }
    Ok(received)
}

fn mark_unclean(dirty: &Path) -> io::Result<()> {
    let mut marker = File::create(dirty)?;
    marker.write_all(b"in-use\n")?;
    marker.sync_all()?;
    File::open(dirty.parent().expect("cache marker has a parent"))?.sync_all()
}

async fn clean_cache(
    prepared: &Prepared,
    cancel: &Arc<AtomicBool>,
    claim: &mut Claim,
    audit: &mut proxy::Server,
) -> io::Result<()> {
    let cache_disk = prepared.cache_disk.clone();
    let dirty = prepared.dirty.clone();
    let worker_cancel = cancel.clone();
    let cleaning = tokio::task::spawn_blocking(move || {
        check_cancel(&worker_cancel)?;
        File::open(cache_disk)?.sync_all()?;
        check_cancel(&worker_cancel)?;
        fs::remove_file(&dirty)?;
        File::open(dirty.parent().expect("cache marker has a parent"))?.sync_all()
    });
    let result = watch_worker(cleaning, cancel, claim, Some(&mut audit.failure))
        .await
        .and_then(|()| check_cancel(cancel));
    if let Err(error) = result {
        audit.stop()?;
        claim.retire_previous()?;
        // The watcher joined the cleaner. Try restoring the marker or retiring
        // the cache. A removed marker already followed guest shutdown and host
        // sync, so two recovery errors cannot expose an active cache writer.
        let dirty = prepared.dirty.clone();
        let cache_disk = prepared.cache_disk.clone();
        tokio::task::spawn_blocking(move || {
            mark_unclean(&dirty).or_else(|marker_error| {
                crate::core::absent_ok(fs::remove_file(cache_disk))?;
                File::open(dirty.parent().expect("cache marker has a parent"))?.sync_all()?;
                Err(marker_error)
            })
        })
        .await
        .map_err(io::Error::other)??;
        return Err(error);
    }
    // This watched transition is complete. A later stop need not dirty a
    // cache that no subsequent job has attached writable.
    Ok(())
}

async fn cancelled(cancel: &AtomicBool) {
    while !cancel.load(Ordering::Acquire) {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn watch_worker<T>(
    mut worker: tokio::task::JoinHandle<io::Result<T>>,
    cancel: &AtomicBool,
    claim: &mut Claim,
    audit: Option<&mut tokio::sync::oneshot::Receiver<()>>,
) -> io::Result<T> {
    let audit_failed = async {
        if let Some(audit) = audit {
            let _ = audit.await;
        } else {
            std::future::pending::<()>().await;
        }
    };
    tokio::select! {
        result = &mut worker => result.map_err(io::Error::other)?,
        _ = claim.stop_requested() => {
            cancel.store(true, Ordering::Release);
            unconfirmed_or(worker.await, io::ErrorKind::Interrupted.into())
        },
        _ = audit_failed => {
            cancel.store(true, Ordering::Release);
            unconfirmed_or(worker.await, io::Error::other("audit-log: builder audit failed"))
        },
    }
}

/// A cancelled worker's formatter VZ never confirmed stopped is its
/// failure; otherwise `stopped`, what cancelled it.
fn unconfirmed_or<T>(
    joined: Result<io::Result<T>, tokio::task::JoinError>,
    stopped: io::Error,
) -> io::Result<T> {
    match joined {
        Ok(Err(error)) if crate::core::runtime::unconfirmed(&error) => Err(error),
        _ => Err(stopped),
    }
}

async fn watch_publication(
    mut worker: tokio::task::JoinHandle<io::Result<Option<String>>>,
    cancel: &AtomicBool,
    claim: &mut Claim,
    audit: &mut tokio::sync::oneshot::Receiver<()>,
) -> io::Result<Option<String>> {
    let stopped = tokio::select! {
        result = &mut worker => return result.map_err(io::Error::other)?,
        _ = claim.stop_requested() => io::Error::from(io::ErrorKind::Interrupted),
        _ = audit => io::Error::other("audit-log: builder audit failed"),
    };
    cancel.store(true, Ordering::Release);
    // A request before the rename prevents publication. If the worker already
    // committed, its visible generation and successful outcome must agree.
    match worker.await.map_err(io::Error::other)? {
        Ok(committed) => Ok(committed),
        Err(_) => Err(stopped),
    }
}

struct JobReader {
    stream: UnixStream,
    deadline: Instant,
    cancel: Arc<AtomicBool>,
}
impl JobReader {
    fn error(error: io::Error) -> io::Error {
        // read_exact and write_all retry Interrupted. Cancellation ends this
        // stream; ordinary syscall interruptions are handled inside pipe.
        if error.kind() == io::ErrorKind::Interrupted {
            io::Error::new(io::ErrorKind::ConnectionAborted, error)
        } else {
            error
        }
    }
}
impl Read for JobReader {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        pipe::read(
            &mut self.stream,
            buffer,
            self.deadline,
            Some(&self.cancel),
            "image-output",
        )
        .map_err(Self::error)
    }
}
impl Write for JobReader {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        pipe::write_all(
            &mut self.stream,
            buffer,
            self.deadline,
            Some(&self.cancel),
            "image-input",
        )
        .map_err(Self::error)?;
        Ok(buffer.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn populate(
    mut destination: File,
    staging: &Path,
    backing: &Path,
    deadline: Instant,
    cancel: &AtomicBool,
) -> io::Result<()> {
    let capacity = SELECTED_BYTES;
    let original = destination.metadata()?;
    let same_backing = || -> io::Result<()> {
        let named = fs::symlink_metadata(backing)?;
        if !named.is_file()
            || named.dev() != original.dev()
            || named.ino() != original.ino()
            || named.len() != capacity
        {
            return Err(io::Error::other("image-input: handoff backing changed"));
        }
        Ok(())
    };
    if !original.is_file() || original.len() != capacity {
        return Err(io::Error::other("image-input: invalid handoff backing"));
    }
    same_backing()?;
    let mut source = File::options()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(staging)?;
    let metadata = source.metadata()?;
    if !metadata.is_file()
        || metadata.len() == 0
        || metadata.len() > capacity
        || !metadata.len().is_multiple_of(512)
    {
        return Err(io::Error::other("resource: handoff staging size"));
    }
    // The formatter has exited and was reaped. Only this retained FD ever
    // writes the live backing inode; its fresh zero tail is left untouched.
    destination.seek(SeekFrom::Start(0))?;
    let mut remaining = metadata.len();
    let mut buffer = [0; 64 << 10];
    while remaining != 0 {
        check_cancel(cancel)?;
        if Instant::now() >= deadline {
            return Err(io::Error::other("resource: builder job deadline"));
        }
        let size = remaining.min(buffer.len() as u64) as usize;
        source.read_exact(&mut buffer[..size])?;
        destination.write_all(&buffer[..size])?;
        remaining -= size as u64;
    }
    if source.read(&mut [0])? != 0 || source.metadata()?.len() != metadata.len() {
        return Err(io::Error::other("image-input: handoff staging changed"));
    }
    same_backing()?;
    destination.sync_all()?;
    drop(destination);
    check_cancel(cancel)?;
    if Instant::now() >= deadline {
        return Err(io::Error::other("resource: builder job deadline"));
    }
    Ok(())
}

pub(super) fn copy_file(
    from: &Path,
    to: &Path,
    cancel: &AtomicBool,
    budget: &mut InputBudget,
) -> io::Result<()> {
    let source = File::options()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(from)?;
    copy_open_file(source, to, cancel, budget)
}

fn copy_open_file(
    mut source: File,
    to: &Path,
    cancel: &AtomicBool,
    budget: &mut InputBudget,
) -> io::Result<()> {
    let metadata = source.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::other("build-input: input changed file type"));
    }
    budget.charge(metadata.len())?;
    let mut destination = catalog::new_file(to)?;
    let mut bytes = [0; 64 << 10];
    let mut copied = 0u64;
    loop {
        check_cancel(cancel)?;
        let read = source.read(&mut bytes)?;
        if read == 0 {
            break;
        }
        copied = copied
            .checked_add(read as u64)
            .filter(|bytes| *bytes <= metadata.len())
            .ok_or_else(|| io::Error::other("build-input: input changed size"))?;
        destination.write_all(&bytes[..read])?;
    }
    if copied != metadata.len() {
        return Err(io::Error::other("build-input: input changed size"));
    }
    fs::set_permissions(to, metadata.permissions())
}

fn copy_tree(
    from: &Path,
    to: &Path,
    cancel: &AtomicBool,
    budget: &mut InputBudget,
) -> io::Result<()> {
    let from = fs::canonicalize(from)?;
    if fs::canonicalize(to)?.starts_with(&from) {
        return Err(io::Error::other(
            "build-input: context contains its own snapshot directory",
        ));
    }
    // Keep the parent inode open while resolving each child. A caller changing
    // a directory into a symlink cannot turn the copy into an outside-tree read.
    let directory = File::options()
        .read(true)
        .custom_flags(nix::libc::O_DIRECTORY | nix::libc::O_NOFOLLOW)
        .open(from)?;
    copy_directory(&directory, to, cancel, budget)
}

fn copy_directory(
    directory: &File,
    to: &Path,
    cancel: &AtomicBool,
    budget: &mut InputBudget,
) -> io::Result<()> {
    budget.charge(4096)?;
    let mut entries = Dir::from_fd(directory.try_clone()?.into())?;
    for entry in entries.iter() {
        check_cancel(cancel)?;
        let entry = entry?;
        let name = OsStr::from_bytes(entry.file_name().to_bytes());
        if name == "." || name == ".." {
            continue;
        }
        let target = to.join(name);
        // Every snapshot entry is created exclusively. Two context names one
        // filesystem keeps apart and the cache's folds together (`assets`
        // and `Assets` on case-insensitive APFS) fail instead of merging.
        let collided = |error: io::Error| {
            if error.kind() == io::ErrorKind::AlreadyExists {
                io::Error::other(format!(
                    "build-input: {name:?} collides with another name in its directory on this filesystem"
                ))
            } else {
                error
            }
        };
        let kind = match entry.file_type() {
            Some(kind) => kind,
            None => {
                let mode = fstatat(directory, name, AtFlags::AT_SYMLINK_NOFOLLOW)?.st_mode;
                match SFlag::from_bits_truncate(mode & SFlag::S_IFMT.bits()) {
                    SFlag::S_IFDIR => Type::Directory,
                    SFlag::S_IFREG => Type::File,
                    SFlag::S_IFLNK => Type::Symlink,
                    _ => Type::Fifo,
                }
            }
        };
        if kind == Type::Directory {
            let child = File::from(nix::fcntl::openat(
                directory,
                name,
                OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
                Mode::empty(),
            )?);
            fs::DirBuilder::new()
                .mode(0o700)
                .create(&target)
                .map_err(collided)?;
            copy_directory(&child, &target, cancel, budget)?;
        } else if kind == Type::File {
            let source = File::from(nix::fcntl::openat(
                directory,
                name,
                OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC,
                Mode::empty(),
            )?);
            copy_open_file(source, &target, cancel, budget).map_err(collided)?;
        } else if kind == Type::Symlink {
            budget.charge(4096)?;
            std::os::unix::fs::symlink(nix::fcntl::readlinkat(directory, name)?, target)
                .map_err(collided)?;
        } else {
            return Err(io::Error::other(
                "build-input: unsupported context file type",
            ));
        }
    }
    fs::set_permissions(to, directory.metadata()?.permissions())
}

fn write_job(input: &Path, job: &Job<'_>, budget: &mut InputBudget) -> io::Result<()> {
    let bytes = serde_json::to_vec(job)?;
    if bytes.len() > JSON_BYTES {
        return Err(io::Error::other("resource: builder job metadata"));
    }
    budget.charge(bytes.len() as u64)?;
    fs::write(input.join("job.json"), bytes)
}

// Snapshot directory modes belong in the input disk. Restore owner access only
// after teardown, so ordinary cleanup can retire a caller's read-only tree.
pub(super) fn writable_snapshot(path: &Path) -> io::Result<()> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if metadata.is_dir() {
        fs::set_permissions(
            path,
            fs::Permissions::from_mode(metadata.permissions().mode() | 0o700),
        )?;
        for entry in fs::read_dir(path)? {
            writable_snapshot(&entry?.path())?;
        }
    }
    Ok(())
}

fn source_policy(
    input: &Path,
    identifier: &str,
    converts: &BTreeMap<String, String>,
    budget: &mut InputBudget,
) -> io::Result<()> {
    // Conversion restarts policy evaluation. Deny first, then exact pinned
    // ALLOW rules override it after a floating reference has been converted.
    let mut rules = vec![
        serde_json::json!({"action":"DENY","selector":{"identifier":identifier,"match_type":"WILDCARD"}}),
    ];
    for (source, target) in converts {
        rules.push(serde_json::json!({
            "action":"CONVERT", "selector":{"identifier":source,"match_type":"EXACT"},
            "updates":{"identifier":target}
        }));
    }
    for target in converts.values().collect::<BTreeSet<_>>() {
        rules.push(serde_json::json!({
            "action":"ALLOW", "selector":{"identifier":target,"match_type":"EXACT"}
        }));
    }
    let bytes = serde_json::to_vec(&serde_json::json!({"version":1,"rules":rules}))?;
    if bytes.len() > JSON_BYTES {
        return Err(io::Error::other("resource: builder source policy"));
    }
    budget.charge(bytes.len() as u64)?;
    fs::write(input.join("source-policy.json"), bytes)
}
