//! A finite build transaction. The VMM sees only its fixed role's disks.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use nix::dir::{Dir, Type};
use nix::fcntl::{AtFlags, Flock, OFlag};
use nix::sys::stat::{Mode, SFlag, fstatat};
use serde::Serialize;
use tokio::signal::unix::{SignalKind, signal};

use super::LOCAL_BASE_BYTES;
use super::catalog::{self, Verified};
use super::vz;
use crate::core::image::BuildRequest;
use crate::core::ownership::{self, Claim};
use crate::core::pipe::check_cancel;
use crate::core::runtime::boot;
use crate::core::{artifacts, clean, pipe, proxy, sha256_hex};
use crate::formatting::terminal_text;
use crate::init::OCI_BYTES;
use crate::init::exec_wire::{FAILED, write_frame};
use crate::init::{BOOT, READY};

/// The builder's `CACHE_KEEP_BYTES` (init/builder.rs) assumes this size.
const CACHE_BYTES: u64 = 24 << 30;
/// The build phase's work disk, in the cache directory.
const CACHE_DISK: &str = "cache.ext4";
/// The conversion's work disk, in the job's state directory. Shares the
/// 24 GiB macOS work-disk template with [`CACHE_DISK`].
const CONVERTER_DISK: &str = "converter.ext4";
/// A job's input disk, in its phase directory.
const INPUT_DISK: &str = "input.ext4";
const WORK_BYTES: u64 = CACHE_BYTES;
/// A guard against a hung job, not a budget: passing it costs the cache.
const JOB_TIME: Duration = Duration::from_secs(30 * 60);
const INPUT_BYTES: u64 = 512 << 20;
const JSON_BYTES: usize = 1 << 20;
const LOG_BYTES: usize = 64 << 10;

#[derive(Serialize)]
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
    build_args: &'a BTreeMap<String, String>,
    labels: &'a BTreeMap<String, String>,
    bases: Vec<Base>,
}

struct Prepared {
    boot: vz::Boot,
    cache_disk: PathBuf,
    input: PathBuf,
    dirty: PathBuf,
    /// Held until publication, so no removal takes a base from under the build.
    _leases: Vec<(String, PathBuf, Flock<File>)>,
}

pub(super) struct InputBudget {
    bytes: u64,
    limit: u64,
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

/// Every image a job's VMs may write, the macOS formatter's targets
/// included. The claim records them before any VM starts, so its liveness
/// covers them (`runtime::vm_alive`).
fn job_images(state: &Path) -> Vec<PathBuf> {
    vec![
        state.parent().unwrap_or(state).join(CACHE_DISK),
        state.join(CONVERTER_DISK),
        state.join("build").join(INPUT_DISK),
        state.join("convert").join(INPUT_DISK),
    ]
}

pub fn build(request: BuildRequest) -> io::Result<Result<String, String>> {
    crate::core::runtime::preflight()?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(transaction(request))
}

async fn transaction(request: BuildRequest) -> io::Result<Result<String, String>> {
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    let cancel = Arc::new(AtomicBool::new(false));
    let (name, cache) = super::cache()?;
    let mut claim = tokio::select! {
        result = Claim::take(&name) => result?,
        _ = interrupt.recv() => return Err(io::ErrorKind::Interrupted.into()),
        _ = terminate.recv() => return Err(io::ErrorKind::Interrupted.into()),
    }
    .ok_or_else(|| io::Error::other("builder-in-use: another build owns the cache"))?;
    let state = cache.join("job");
    // A dead build's claim stays until `clean` retires it.
    if ownership::record(&name)?.is_some() {
        return Err(io::Error::other(
            "builder-in-use: an earlier build ended uncleanly; `pinfold clean` resolves it",
        ));
    }
    claim.prepare(&state, job_images(&state))?;
    // Only a confirmed cleanup removes the record: a VM may hold its images.
    claim.starting();
    let mut proxy = None;
    let result = {
        let work = run_transaction(request, state.clone(), cancel.clone(), &mut proxy);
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
    // before deleting state: a VM still holding them keeps the claim.
    let cleanup = async {
        stopped_proxy?;
        crate::core::runtime::wait_released(&name)?;
        claim.retire()?;
        let writable = tokio::task::spawn_blocking(move || {
            writable_snapshot(&state)?;
            crate::core::absent_ok(fs::remove_dir_all(&state))
        })
        .await
        .map_err(io::Error::other)
        .and_then(|result| result);
        let cleanup = claim.finish(writable.is_ok()).await;
        writable.and(cleanup)
    }
    .await;
    if let Err(error) = cleanup {
        eprintln!("pinfold: build cleanup: {error}");
    }
    match result {
        Ok((id, durability_error)) => {
            if let Some(error) = durability_error {
                eprintln!(
                    "pinfold: image-store: build committed; crash durability not confirmed: {error}"
                );
            }
            Ok(Ok(id))
        }
        Err(error) => Ok(Err(error.to_string())),
    }
}

/// The version of the conversion: what [`prepare_conversion`] and
/// `Phase::Convert` here and in init/builder.rs, `convert()` included, make
/// of an image. Bump it when the same image should now convert to a
/// different root (its files, their metadata, or the filesystem's options or
/// size), or when a fixed bug may have damaged roots already published, one
/// in the disks or streams they passed through included. Nothing else checks
/// this: without a bump, stored roots stay in use as they are. A bump
/// converts every image again. No other edit needs one.
const CONVERTER: u32 = 1;

/// What a stored root was converted with. The pins count by themselves: the
/// builder root's BuildKit, `tar` and `mkfs.ext4` write the root, from a tree
/// whose ACLs, xattrs and block counts, which size it, are the guest
/// kernel's.
pub(super) fn converter_recipe() -> String {
    format!(
        "{CONVERTER}-{}-{}",
        artifacts::builder_identity(),
        artifacts::kernel_identity()
    )
}

async fn run_transaction(
    request: BuildRequest,
    state: PathBuf,
    cancel: Arc<AtomicBool>,
    proxy: &mut Option<(proxy::Server, proxy::Handoff)>,
) -> io::Result<(String, Option<String>)> {
    let preparing = {
        let state = state.clone();
        let cancel = cancel.clone();
        tokio::task::spawn_blocking(move || {
            let prepared = prepare(&request, &state, &cancel)?;
            Ok::<_, io::Error>((request, prepared))
        })
    };
    let (request, prepared) = preparing.await.map_err(io::Error::other)??;
    check_cancel(&cancel)?;
    let (incoming, port) = proxy::handoff();
    let server = proxy::start_build(incoming)?;
    let port = &proxy.insert((server, port)).1;
    let built = run_job(
        &state.join("build"),
        &prepared,
        &prepared.cache_disk,
        &prepared.input,
        Phase::Build,
        &request.labels,
        &state.join("oci"),
        &cancel,
        port,
    )
    .await?;
    let verified = match built {
        Received::Oci(verified) => verified,
        Received::Failed(detail) => return Err(io::Error::other(detail)),
        _ => return Err(io::Error::other("image-output: unexpected root")),
    };
    let (verified, converted) = if request.convert {
        let recipe = converter_recipe();
        let converting = {
            let state = state.clone();
            let cancel = cancel.clone();
            let recipe = recipe.clone();
            let boot = prepared.boot.clone();
            tokio::task::spawn_blocking(move || {
                check_cancel(&cancel)?;
                let cached = catalog::complete_root(&verified.id, &recipe)?;
                check_cancel(&cancel)?;
                if cached.is_none() {
                    prepare_conversion(&verified, &state, &boot, &cancel)?;
                }
                Ok::<_, io::Error>((verified, cached))
            })
        };
        let (verified, cached) = converting.await.map_err(io::Error::other)??;
        let (path, sha, bytes) = if let Some(cached) = cached {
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
                port,
            )
            .await?
            {
                Received::Root(sha, bytes) => (root_file, sha, bytes),
                Received::Failed(detail) => return Err(io::Error::other(detail)),
                _ => return Err(io::Error::other("image-output: unexpected OCI")),
            }
        };
        (verified, Some((path, sha, bytes, recipe)))
    } else {
        (verified, None)
    };
    check_cancel(&cancel)?;
    let worker_cancel = cancel.clone();
    tokio::task::spawn_blocking(move || {
        check_cancel(&worker_cancel)?;
        let root = converted.as_ref().map(|(path, sha, bytes, recipe)| {
            (path.as_path(), sha.as_str(), *bytes, recipe.as_str())
        });
        catalog::publish(verified, root, &request.tags, &worker_cancel)
    })
    .await
    .map_err(io::Error::other)?
}

fn prepare(request: &BuildRequest, state: &Path, cancel: &AtomicBool) -> io::Result<Prepared> {
    check_cancel(cancel)?;
    let boot = vz::Boot::prepare(state, cancel)?;
    let cache = state.parent().expect("the job is in the cache");
    let cache_disk = cache.join(CACHE_DISK);
    let dirty = cache.join("unclean");
    if dirty.exists() {
        crate::core::absent_ok(fs::remove_file(&cache_disk))?;
        crate::core::absent_ok(fs::remove_file(cache.join("work-template.ext4")))?;
    }
    if !cache_disk.exists() {
        // A kill or power loss may leave it half made.
        mark_dirty(&dirty)?;
        boot.empty_disk(&cache_disk, CACHE_BYTES, cancel)?;
    }
    let input = state.join("input");
    let mut budget = InputBudget::new(INPUT_BYTES);
    catalog::directory(&input.join("context"))?;
    copy_tree(
        &request.context,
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
    // A managed build's CLI resolved the image beneath it before this
    // snapshot: for a profile or project recipe the profile image it
    // `FROM`s by its stable ref, for the agent stage the image its base
    // argument names by unique ref. Bind that ref to the recorded identity
    // even if another publisher has since moved or removed it.
    let bound = match request.labels.get(clean::BASE_LABEL) {
        Some(id) if !id.is_empty() => {
            let reference = match request.build_args.get(crate::core::image::BASE_ARG) {
                Some(reference) => reference.clone(),
                None => catalog::resolve(id)?
                    .and_then(|image| image.labels.get(clean::PROFILE_LABEL).cloned())
                    .filter(|profile| !profile.is_empty())
                    .map(|profile| format!("localhost/pinfold/profile-{profile}"))
                    .ok_or_else(|| {
                        io::Error::other(
                            "image-base-changed: the selected local image beneath is no longer present",
                        )
                    })?,
            };
            Some((reference, id.clone()))
        }
        _ => None,
    };
    let recipe = fs::read(input.join("recipe/Dockerfile"))?;
    let bases = catalog::lease_bases(&String::from_utf8_lossy(&recipe), bound, cancel)?;
    catalog::directory(&input.join("bases"))?;
    let mut base_budget = InputBudget::new(LOCAL_BASE_BYTES);
    let mut layouts = BTreeMap::new();
    for (index, (id, layout, _)) in bases.images.iter().enumerate() {
        let directory = format!("bases/{index}");
        let target = input.join(&directory);
        catalog::directory(&target)?;
        copy_tree(layout, &target, cancel, &mut base_budget)?;
        layouts.insert(id, format!("/input/{directory}"));
    }
    write_job(
        &input,
        &Job {
            phase: Phase::Build,
            cache: request.cache,
            build_args: &request.build_args,
            labels: &request.labels,
            bases: bases
                .names
                .into_iter()
                .map(|(reference, digest)| Base {
                    reference,
                    directory: layouts[&digest].clone(),
                    digest,
                })
                .collect(),
        },
        &mut budget,
    )?;
    // A local image the host did not supply is refused, never pulled.
    source_policy(&input, "docker-image://localhost/pinfold/*", &mut budget)?;
    check_cancel(cancel)?;
    Ok(Prepared {
        boot,
        cache_disk,
        input,
        dirty,
        _leases: bases.images,
    })
}

fn prepare_conversion(
    verified: &Verified,
    state: &Path,
    boot: &vz::Boot,
    cancel: &AtomicBool,
) -> io::Result<()> {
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
    let mut budget = InputBudget::new(INPUT_BYTES);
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
            build_args: &BTreeMap::new(),
            labels: &verified.labels,
            bases: vec![Base {
                reference: "prepared".into(),
                digest: conversion_id,
                directory: "/input/bases/0".into(),
            }],
        },
        &mut budget,
    )?;
    source_policy(&input, "docker-image://*", &mut budget)?;
    boot.empty_disk(&state.join(CONVERTER_DISK), WORK_BYTES, cancel)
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
    port: &proxy::Handoff,
) -> io::Result<Received> {
    check_cancel(cancel)?;
    catalog::directory(state)?;
    let disk = state.join(INPUT_DISK);
    let formatting = {
        let input = input.to_path_buf();
        let disk = disk.clone();
        let cancel = cancel.clone();
        let boot = prepared.boot.clone();
        tokio::task::spawn_blocking(move || boot.input_disk(&input, &disk, &cancel))
    };
    formatting.await.map_err(io::Error::other)??;
    check_cancel(cancel)?;
    let drives = [(work.to_path_buf(), true), (disk, false)];
    if phase.egress() {
        mark_dirty(&prepared.dirty)?;
    }
    let mut vm = vz::Vm::start(
        &prepared.boot,
        state,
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
        }?;
        stream.set_nonblocking(true)?;
        let end = vm.ender();
        let cancellation = cancel.clone();
        let expected = expected.clone();
        let destination = output_path.to_path_buf();
        let reader = tokio::task::spawn_blocking(move || {
            let mut reader = pipe::Bounded {
                stream,
                deadline: Some(deadline),
                cancel: Some(&cancellation),
                operation: "image-job",
            };
            let attachments = [("/work", "vdb"), ("/input", "vdc")]
                .map(|(guest, device)| boot::Attachment {
                    device: device.into(),
                    kind: boot::AttachmentKind::Ext4,
                    guest: guest.into(),
                    writable: guest == "/work",
                });
            let request = boot::BootFrame {
                relay: phase.egress(),
                root: "vda",
                attachments: &attachments,
                ..Default::default()
            };
            write_frame(&mut reader, BOOT, &request.encode())?;
            let (kind, payload) = catalog::frame_header_with(
                &mut reader,
                LOG_BYTES,
                "image-output: job reply limit",
            )?;
            match kind {
                READY if payload.is_empty() => {}
                FAILED => {
                    let detail = String::from_utf8(payload)
                        .map_err(|_| io::Error::other("image-output: invalid failure diagnostic"))?;
                    let detail = terminal_text(&detail);
                    // A bare F still reports its bounded diagnostic, but proves
                    // nothing about the writable cache's shutdown.
                    catalog::receive_failure_end(&mut reader, &end)
                        .map_err(|_| io::Error::other(detail.clone()))?;
                    return Ok(Received::Failed(detail));
                }
                _ => return Err(io::Error::other("image-output: missing successful job handshake")),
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
                let _ = reader.await;
                Err(io::Error::other("resource: builder job deadline"))
            },
        }
    }.await;
    // The job's own error says more than the VM's; the VM's still fails an
    // otherwise complete job.
    let stopped = vm.stop().await;
    let received = received.and_then(|received| stopped.map(|()| received))?;
    if phase.egress() && matches!(&received, Received::Oci(_) | Received::Failed(_)) {
        clean_cache(prepared, cancel).await?;
    }
    Ok(received)
}

/// Durably mark the cache as one the next build discards, until
/// [`clean_cache`].
fn mark_dirty(dirty: &Path) -> io::Result<()> {
    let mut marker = File::create(dirty)?;
    marker.write_all(b"in-use\n")?;
    marker.sync_all()?;
    File::open(dirty.parent().expect("cache marker has a parent"))?.sync_all()
}

async fn clean_cache(prepared: &Prepared, cancel: &Arc<AtomicBool>) -> io::Result<()> {
    let cache_disk = prepared.cache_disk.clone();
    let dirty = prepared.dirty.clone();
    let worker_cancel = cancel.clone();
    tokio::task::spawn_blocking(move || {
        check_cancel(&worker_cancel)?;
        File::open(cache_disk)?.sync_all()?;
        check_cancel(&worker_cancel)?;
        fs::remove_file(&dirty)?;
        File::open(dirty.parent().expect("cache marker has a parent"))?.sync_all()
    })
    .await
    .map_err(io::Error::other)??;
    // The marker goes only after the VM's stop and the cache's sync, so a
    // failure here leaves a clean cache or its marker; neither needs undoing.
    check_cancel(cancel)
}

async fn cancelled(cancel: &AtomicBool) {
    while !cancel.load(Ordering::Acquire) {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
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

/// Refuse every source matching `identifier`.
fn source_policy(input: &Path, identifier: &str, budget: &mut InputBudget) -> io::Result<()> {
    let rules = [
        serde_json::json!({"action":"DENY","selector":{"identifier":identifier,"match_type":"WILDCARD"}}),
    ];
    let bytes = serde_json::to_vec(&serde_json::json!({"version":1,"rules":rules}))?;
    if bytes.len() > JSON_BYTES {
        return Err(io::Error::other("resource: builder source policy"));
    }
    budget.charge(bytes.len() as u64)?;
    fs::write(input.join("source-policy.json"), bytes)
}
