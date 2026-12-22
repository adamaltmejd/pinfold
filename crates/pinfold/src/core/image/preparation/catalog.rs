//! Verified OCI receipt and the image store. Guest bytes supply no host paths.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use nix::fcntl::{Flock, FlockArg};
use ring::digest;
use serde::{Deserialize, Serialize};

use crate::core::image::ImageInfo;
use crate::core::pipe::check_cancel;
use crate::core::{hex, ownership, sha256_hex};
use crate::dirs;

use crate::init::{OCI_BYTES, ROOT_BYTES};

const HEADER_MAX: usize = 8 << 10;
const JSON_MAX: u64 = 1 << 20;
const METADATA_BYTES: u64 = 512 << 20;
const OBJECT_MAX: usize = 4096;
const INDEX: &str = "application/vnd.oci.image.index.v1+json";
const MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";
const CONFIG: &str = "application/vnd.oci.image.config.v1+json";
/// The one OCI architecture images have here: the host's own, which its
/// guest kernel runs.
pub(super) const ARCHITECTURE: &str = "arm64";

fn invalid(detail: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, detail.into())
}

pub(super) fn digest_hex(digest: &str) -> io::Result<&str> {
    digest
        .strip_prefix("sha256:")
        .filter(|value| {
            value.len() == 64
                && value
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        })
        .ok_or_else(|| invalid("image-output: invalid sha256 digest"))
}

pub(super) fn new_file(path: &Path) -> io::Result<File> {
    File::options()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(nix::libc::O_NOFOLLOW)
        .open(path)
}

pub(super) fn directory(path: &Path) -> io::Result<()> {
    fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(path)
}

/// The single-manifest OCI index both build output and the store use.
pub(super) fn canonical_index(digest: &str, size: u64) -> io::Result<Vec<u8>> {
    Ok(serde_json::to_vec(&serde_json::json!({
        "schemaVersion": 2,
        "mediaType": INDEX,
        "manifests": [{
            "mediaType": MANIFEST, "digest": digest, "size": size,
            "platform": { "os": "linux", "architecture": ARCHITECTURE }
        }]
    }))?)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    /// A blob's name, `sha256:` and hex; absent from I and D frames.
    digest: Option<String>,
    size: u64,
}

pub(super) fn frame_header_with(
    stream: &mut impl Read,
    limit: impl FnOnce(u8) -> usize,
    error: &str,
) -> io::Result<(u8, Vec<u8>)> {
    let mut prefix = [0u8; 5];
    stream.read_exact(&mut prefix)?;
    let length = u32::from_be_bytes(prefix[1..].try_into().unwrap()) as usize;
    if length > limit(prefix[0]) {
        return Err(invalid(error));
    }
    let mut bytes = vec![0; length];
    stream.read_exact(&mut bytes)?;
    Ok((prefix[0], bytes))
}

fn frame_header(stream: &mut impl Read) -> io::Result<(u8, Vec<u8>)> {
    frame_header_with(stream, |_| HEADER_MAX, "image-output: header limit")
}

/// After E, `end` lets the VMM end the stream: under VZ the guest waits
/// for the owner to stop the VM instead of exiting.
fn success(stream: &mut impl Read, bytes: &[u8], end: &dyn Fn()) -> io::Result<()> {
    if bytes != b"{}" {
        return Err(invalid("image-output: malformed end frame"));
    }
    end();
    let mut trailing = [0];
    if stream.read(&mut trailing)? != 0 {
        return Err(invalid("image-output: trailing bytes"));
    }
    Ok(())
}

/// A handled job failure is clean only after its final empty end frame and EOF.
pub(super) fn receive_failure_end(stream: &mut impl Read, end: &dyn Fn()) -> io::Result<()> {
    let (kind, bytes) = frame_header(stream)?;
    if kind != b'E' {
        return Err(invalid("image-output: missing clean failure end"));
    }
    success(stream, &bytes, end)
}

/// The native frontend's external metadata receipt has the original JSON bounds.
pub(super) fn discovery(payload: &[u8]) -> io::Result<Vec<Resolution>> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Discovery {
        resolutions: Vec<Resolution>,
    }
    if payload.len() as u64 > JSON_MAX {
        return Err(invalid("image-output: discovery JSON limit"));
    }
    let discovery: Discovery = serde_json::from_slice(payload).map_err(invalid_json)?;
    if discovery.resolutions.len() > OBJECT_MAX {
        return Err(invalid("image-output: discovery resolution limit"));
    }
    for resolution in &discovery.resolutions {
        for value in [
            Some(resolution.requested.as_str()),
            Some(resolution.effective.as_str()),
            resolution.store.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            if value.is_empty()
                || value.len() > HEADER_MAX
                || !value.is_ascii()
                || value
                    .bytes()
                    .any(|byte| byte.is_ascii_control() || byte.is_ascii_whitespace())
            {
                return Err(invalid("image-output: invalid discovery resolution"));
            }
        }
        digest_hex(&resolution.digest)?;
    }
    Ok(discovery.resolutions)
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Resolution {
    pub(super) requested: String,
    pub(super) effective: String,
    pub(super) digest: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) store: Option<String>,
}

/// A converter emits one `D` frame with its size and opaque root bytes,
/// then `E {}` and EOF. No guest filesystem is read or mounted on the host.
/// The root's digest is the host's own hash of those bytes.
pub fn receive_root(
    stream: &mut impl Read,
    path: &Path,
    end: &dyn Fn(),
) -> io::Result<(String, u64)> {
    let mut file = new_file(path)?;
    let received = (|| {
        let (kind, bytes) = frame_header(stream)?;
        let header: Header = serde_json::from_slice(&bytes).map_err(invalid_json)?;
        if kind != b'D' || header.digest.is_some() || header.size == 0 || header.size > ROOT_BYTES {
            return Err(invalid("image-output: root frame or size limit"));
        }
        let digest = copy_hashed(stream, &mut file, header.size, None)?;
        let (kind, bytes) = frame_header(stream)?;
        if kind != b'E' {
            return Err(invalid("image-output: missing root success"));
        }
        success(stream, &bytes, end)?;
        file.sync_all()?;
        Ok((digest, header.size))
    })();
    if received.is_err() {
        let _ = fs::remove_file(path);
    }
    received
}

/// An admitted single runnable manifest for the native platform and its
/// complete OCI layout.
pub struct Verified {
    pub id: String,
    pub labels: BTreeMap<String, String>,
    pub env: Vec<(String, String)>,
    pub directory: PathBuf,
    pub sources: Vec<Source>,
}

/// Native discovery's resolved image inputs, independent of runnable identity.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Source {
    pub(super) uri: String,
    pub(super) digest: String,
}

/// Frames: kind byte (`I`, `B`, `E`), big-endian u32 JSON-header length,
/// header, then the declared raw payload. An I header holds only the size;
/// a B header the blob's name as its digest, and its size. The host hashes
/// every byte and checks a blob against its name. E is `{}` without payload,
/// followed by EOF. I must be first.
pub fn receive(
    stream: &mut impl Read,
    staging: &Path,
    expected: &BTreeMap<String, String>,
    end: &dyn Fn(),
) -> io::Result<Verified> {
    fs::DirBuilder::new().mode(0o700).create(staging)?;
    let received = (|| {
        directory(&staging.join("blobs/sha256"))?;
        let mut objects = BTreeMap::new();
        let mut total = 0u64;
        let mut indexed = false;
        loop {
            let (kind, bytes) = frame_header(stream)?;
            if kind == b'E' {
                success(stream, &bytes, end)?;
                break;
            }
            let header: Header = serde_json::from_slice(&bytes).map_err(invalid_json)?;
            total = total
                .checked_add(header.size)
                .filter(|total| *total <= OCI_BYTES)
                .ok_or_else(|| invalid("image-output: payload limit"))?;
            let file = match (kind, &header.digest) {
                (b'I', None) if !indexed && objects.is_empty() => {
                    if header.size > JSON_MAX {
                        return Err(invalid("image-output: index limit"));
                    }
                    indexed = true;
                    let mut file = new_file(&staging.join("index.json"))?;
                    copy_hashed(stream, &mut file, header.size, None)?;
                    file
                }
                (b'B', Some(digest)) if indexed => {
                    let path = staging.join("blobs/sha256").join(digest_hex(digest)?);
                    if objects.len() >= OBJECT_MAX
                        || objects.insert(digest.clone(), header.size).is_some()
                    {
                        return Err(invalid("image-output: duplicate object or object limit"));
                    }
                    let mut file = new_file(&path)?;
                    copy_checked(stream, &mut file, header.size, digest, None)?;
                    file
                }
                _ => return Err(invalid("image-output: unexpected frame")),
            };
            file.sync_all()?;
        }
        if !indexed {
            return Err(invalid("image-output: missing index"));
        }
        let verified = validate(staging, &objects, expected, true, None)?;
        let mut layout = new_file(&staging.join("oci-layout"))?;
        layout.write_all(b"{\"imageLayoutVersion\":\"1.0.0\"}")?;
        layout.sync_all()?;
        File::open(staging.join("blobs/sha256"))?.sync_all()?;
        File::open(staging.join("blobs"))?.sync_all()?;
        File::open(staging)?.sync_all()?;
        Ok(verified)
    })();
    if received.is_err() {
        let _ = fs::remove_dir_all(staging);
    }
    received
}

fn invalid_json(error: serde_json::Error) -> io::Error {
    invalid(format!("image-output: invalid JSON: {error}"))
}

fn copy_checked(
    source: &mut impl Read,
    destination: &mut impl Write,
    size: u64,
    digest: &str,
    cancel: Option<&AtomicBool>,
) -> io::Result<()> {
    digest_hex(digest)?;
    if copy_hashed(source, destination, size, cancel)? != digest {
        return Err(invalid("image-output: digest mismatch"));
    }
    Ok(())
}

/// Copies exactly `size` bytes and returns their `sha256:` digest.
fn copy_hashed(
    source: &mut impl Read,
    destination: &mut impl Write,
    size: u64,
    cancel: Option<&AtomicBool>,
) -> io::Result<String> {
    let mut hash = digest::Context::new(&digest::SHA256);
    let mut remaining = size;
    let mut buffer = [0u8; 64 << 10];
    while remaining != 0 {
        cancel.map_or(Ok(()), check_cancel)?;
        let take = remaining.min(buffer.len() as u64) as usize;
        source.read_exact(&mut buffer[..take])?;
        destination.write_all(&buffer[..take])?;
        hash.update(&buffer[..take]);
        remaining -= take as u64;
    }
    Ok(format!("sha256:{}", hex(hash.finish().as_ref())))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Descriptor {
    media_type: String,
    digest: String,
    size: u64,
    #[serde(default)]
    urls: Vec<String>,
    platform: Option<Platform>,
    artifact_type: Option<String>,
    #[serde(default)]
    annotations: BTreeMap<String, String>,
    data: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct Platform {
    architecture: String,
    os: String,
    variant: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Index {
    schema_version: u32,
    media_type: Option<String>,
    manifests: Vec<Descriptor>,
    subject: Option<serde_json::Value>,
    artifact_type: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Manifest {
    schema_version: u32,
    media_type: Option<String>,
    config: Descriptor,
    layers: Option<Vec<Descriptor>>,
    subject: Option<Descriptor>,
    artifact_type: Option<String>,
}

#[derive(Deserialize)]
struct ImageConfig {
    architecture: String,
    os: String,
    variant: Option<String>,
    config: Option<ContainerConfig>,
    rootfs: Rootfs,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct ContainerConfig {
    #[serde(default)]
    labels: BTreeMap<String, String>,
    #[serde(default)]
    env: Vec<String>,
}

#[derive(Deserialize)]
struct Rootfs {
    #[serde(rename = "type")]
    kind: String,
    diff_ids: Option<Vec<String>>,
}

fn native(platform: &Platform) -> bool {
    platform.os == "linux"
        && platform.architecture == ARCHITECTURE
        // `v8` is arm64's baseline, the same platform spelled out.
        && matches!(platform.variant.as_deref(), None | Some("" | "v8"))
}

fn descriptor(
    descriptor: &Descriptor,
    objects: &BTreeMap<String, u64>,
    referenced: &mut BTreeSet<String>,
) -> io::Result<()> {
    digest_hex(&descriptor.digest)?;
    if descriptor.data.is_some()
        || !descriptor.urls.is_empty()
        || descriptor.artifact_type.is_some()
        || descriptor
            .annotations
            .contains_key("vnd.docker.reference.type")
        || descriptor
            .annotations
            .contains_key("vnd.docker.reference.digest")
        || descriptor.platform.as_ref().is_some_and(|p| !native(p))
        || objects.get(&descriptor.digest) != Some(&descriptor.size)
    {
        return Err(invalid("image-output: invalid local descriptor"));
    }
    referenced.insert(descriptor.digest.clone());
    Ok(())
}

fn json_object<T: serde::de::DeserializeOwned>(
    directory: &Path,
    descriptor: &Descriptor,
    json_bytes: &mut u64,
) -> io::Result<T> {
    *json_bytes = json_bytes
        .checked_add(descriptor.size)
        .filter(|size| *size <= JSON_MAX)
        .ok_or_else(|| invalid("image-output: JSON limit"))?;
    let path = directory
        .join("blobs/sha256")
        .join(digest_hex(&descriptor.digest)?);
    serde_json::from_slice(&fs::read(path)?).map_err(invalid_json)
}

fn validate(
    directory: &Path,
    objects: &BTreeMap<String, u64>,
    expected: &BTreeMap<String, String>,
    normalize: bool,
    cancel: Option<&AtomicBool>,
) -> io::Result<Verified> {
    cancel.map_or(Ok(()), check_cancel)?;
    let index_metadata = fs::symlink_metadata(directory.join("index.json"))?;
    if !index_metadata.is_file() || index_metadata.len() > JSON_MAX {
        return Err(invalid("image-output: index limit"));
    }
    let index_bytes = fs::read(directory.join("index.json"))?;
    let mut json_bytes = index_bytes.len() as u64;
    let index: Index = serde_json::from_slice(&index_bytes).map_err(invalid_json)?;
    if index.schema_version != 2
        || index.media_type.as_deref() != Some(INDEX)
        || index.manifests.len() != 1
        || index.subject.is_some()
        || index.artifact_type.is_some()
    {
        return Err(invalid(format!(
            "image-output: invalid OCI index; expected 1 descriptors, received {}",
            index.manifests.len()
        )));
    }
    let mut referenced = BTreeSet::new();
    let runnable = &index.manifests[0];
    // Single-platform OCI export may omit descriptor.platform. The config
    // below always supplies the required native platform check.
    if runnable.media_type != MANIFEST {
        return Err(invalid("image-output: unsupported manifest media"));
    }
    descriptor(runnable, objects, &mut referenced)?;
    let manifest: Manifest = json_object(directory, runnable, &mut json_bytes)?;
    let layers = manifest.layers.unwrap_or_default();
    if manifest.schema_version != 2
        || manifest
            .media_type
            .as_deref()
            .is_some_and(|media| media != MANIFEST)
        || manifest.subject.is_some()
        || manifest.artifact_type.is_some()
        || layers.len() > OBJECT_MAX - 2
        || manifest.config.media_type != CONFIG
    {
        return Err(invalid("image-output: unsupported runnable manifest"));
    }
    descriptor(&manifest.config, objects, &mut referenced)?;
    let config: ImageConfig = json_object(directory, &manifest.config, &mut json_bytes)?;
    // The pinned exporter represents a scratch image's empty layers and diff
    // IDs as null. Their counts must still agree before admitting any image.
    let diff_ids = config.rootfs.diff_ids.unwrap_or_default();
    if !native(&Platform {
        architecture: config.architecture,
        os: config.os,
        variant: config.variant,
    }) || config.rootfs.kind != "layers"
        || diff_ids.len() != layers.len()
    {
        return Err(invalid("image-output: invalid image configuration"));
    }
    for (layer, diff_id) in layers.iter().zip(&diff_ids) {
        cancel.map_or(Ok(()), check_cancel)?;
        if !matches!(
            layer.media_type.as_str(),
            "application/vnd.oci.image.layer.v1.tar"
                | "application/vnd.oci.image.layer.v1.tar+gzip"
                | "application/vnd.oci.image.layer.v1.tar+zstd"
        ) {
            return Err(invalid("image-output: unsupported layer media"));
        }
        digest_hex(diff_id)?;
        descriptor(layer, objects, &mut referenced)?;
    }
    if referenced.len() != objects.len() {
        return Err(invalid("image-output: unreferenced object"));
    }
    let config = config.config.unwrap_or_default();
    if expected
        .iter()
        .any(|(key, value)| config.labels.get(key) != Some(value))
    {
        return Err(invalid("image-output: expected label mismatch"));
    }
    let env = config
        .env
        .into_iter()
        .map(|entry| {
            let (name, value) = entry
                .split_once('=')
                .filter(|(name, value)| {
                    !name.is_empty() && !name.contains('\0') && !value.contains('\0')
                })
                .ok_or_else(|| invalid("image-output: invalid image environment"))?;
            Ok((name.to_string(), value.to_string()))
        })
        .collect::<io::Result<Vec<_>>>()?;
    if normalize {
        // Exporter index annotations vary independently of runnable identity.
        let canonical = canonical_index(&runnable.digest, runnable.size)?;
        cancel.map_or(Ok(()), check_cancel)?;
        let mut index_file = File::options()
            .write(true)
            .truncate(true)
            .open(directory.join("index.json"))?;
        index_file.write_all(&canonical)?;
        index_file.sync_all()?;
    }
    Ok(Verified {
        id: runnable.digest.clone(),
        labels: config.labels,
        env,
        directory: directory.to_path_buf(),
        sources: Vec::new(),
    })
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Catalog {
    references: BTreeMap<String, String>,
    images: BTreeMap<String, Image>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Image {
    labels: BTreeMap<String, String>,
    env: Vec<(String, String)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    recipe: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    root_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    root_bytes: Option<u64>,
    sources: Vec<Source>,
}

impl Image {
    fn root(&self) -> Option<(&str, &str, u64)> {
        match (&self.recipe, &self.root_sha, self.root_bytes) {
            (Some(recipe), Some(root_sha), Some(root_bytes)) => {
                Some((recipe.as_str(), root_sha.as_str(), root_bytes))
            }
            _ => None,
        }
    }
}

fn store() -> io::Result<PathBuf> {
    Ok(dirs::cache_dir()?.join("images"))
}

fn key(suffix: &str) -> io::Result<String> {
    let canonical = dirs::resolve_host_path(&store()?)?;
    Ok(format!(
        "images:{}:{suffix}",
        sha256_hex(canonical.as_os_str().as_bytes())
    ))
}

fn lock(suffix: &str, mode: FlockArg) -> io::Result<Flock<File>> {
    if suffix != "catalog" {
        digest_hex(suffix)?;
    }
    Flock::lock(ownership::open_lock(&key(suffix)?)?, mode).map_err(|(_, error)| error.into())
}

/// Whether an image has a live reader: a lease, or a VM, which holds a shared
/// lock on its root whatever pinfold version started it. The catalog lock
/// prevents new snapshots while a removal uses this answer.
pub fn leased(id: &str) -> io::Result<bool> {
    if ownership::try_lock(&key(id)?, FlockArg::LockExclusiveNonblock)?.is_none() {
        return Ok(true);
    }
    for entry in dirs::entries(&image_dir(id)?)? {
        if entry.path().extension().is_some_and(|e| e == "ext4") {
            let root = File::open(entry.path())?;
            if ownership::try_flock(root, FlockArg::LockExclusiveNonblock)?.is_none() {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn read_catalog() -> io::Result<Catalog> {
    let bytes = match fs::read(store()?.join("catalog.json")) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Catalog::default()),
        Err(error) => return Err(error),
    };
    let catalog: Catalog = serde_json::from_slice(&bytes).map_err(invalid_json)?;
    for (id, image) in &catalog.images {
        digest_hex(id)?;
        match (&image.recipe, &image.root_sha, image.root_bytes) {
            (Some(recipe), Some(root_sha), Some(root_bytes))
                if !recipe.is_empty() && (1..=ROOT_BYTES).contains(&root_bytes) =>
            {
                digest_hex(root_sha)?;
            }
            (None, None, None) => {}
            _ => return Err(invalid("image-store: invalid image root record")),
        }
        for input in &image.sources {
            digest_hex(&input.digest)?;
        }
    }
    if catalog
        .references
        .values()
        .any(|id| !catalog.images.contains_key(id))
    {
        return Err(invalid("image-store: dangling reference"));
    }
    Ok(catalog)
}

fn image_dir(id: &str) -> io::Result<PathBuf> {
    Ok(store()?.join(digest_hex(id)?))
}

fn root_path(id: &str, recipe: &str, root_sha: &str) -> io::Result<PathBuf> {
    let derivation = sha256_hex(format!("{id}\n{recipe}\n"));
    Ok(image_dir(id)?.join(format!("{derivation}-{}.ext4", digest_hex(root_sha)?)))
}

fn info(id: &str, reference: &str, image: &Image) -> ImageInfo {
    ImageInfo {
        id: id.to_string(),
        reference: reference.to_string(),
        labels: image.labels.clone(),
        runnable: image.root().is_some(),
    }
}

/// A read-only atomic generation snapshot. No cache or lock is created.
pub fn list() -> io::Result<Vec<ImageInfo>> {
    let catalog = read_catalog()?;
    Ok(catalog
        .references
        .iter()
        .map(|(reference, id)| info(id, reference, &catalog.images[id]))
        .collect())
}

/// Resolve tags or an admitted runnable manifest digest locally.
pub fn resolve(reference: &str) -> io::Result<Option<ImageInfo>> {
    let catalog = read_catalog()?;
    let id = catalog
        .references
        .get(reference)
        .map(String::as_str)
        .unwrap_or(reference);
    Ok(catalog
        .images
        .get(id)
        .map(|image| info(id, reference, image)))
}

fn startup_lock(suffix: &str) -> io::Result<Flock<File>> {
    let mut file = ownership::open_lock(&key(suffix)?)?;
    loop {
        if crate::core::process::is_cancelled() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        match Flock::lock(file, FlockArg::LockSharedNonblock) {
            Ok(lock) => return Ok(lock),
            Err((held, nix::errno::Errno::EWOULDBLOCK)) => file = held,
            Err((_, error)) => return Err(error.into()),
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// Resolve and protect the same generation before starting a box.
pub fn resolve_leased(reference: &str) -> io::Result<Result<(ImageInfo, Flock<File>), String>> {
    let _lock = startup_lock("catalog")?;
    Ok(match resolve(reference)? {
        Some(image) if image.runnable => {
            let lease = startup_lock(&image.id)?;
            Ok((image, lease))
        }
        Some(_) => Err(
            "image-missing: image has no runnable root; rebuild with pinfold build or pinfold image build"
                .to_string(),
        ),
        None => Err(
            "image-missing: rebuild this image with pinfold build or pinfold image build"
                .to_string(),
        ),
    })
}

/// The completed opaque root and image environment. This never converts.
/// Start checks file type and size only; publication and build reuse verify
/// the root's SHA-256 (Image preparation).
pub fn root(id: &str) -> io::Result<(PathBuf, Vec<(String, String)>)> {
    let catalog = read_catalog()?;
    let image = catalog
        .images
        .get(id)
        .ok_or_else(|| invalid("image-missing: rebuild image"))?;
    Ok((check_root(id, image)?, image.env.clone()))
}

fn check_root(id: &str, image: &Image) -> io::Result<PathBuf> {
    let Some((recipe, root_sha, root_bytes)) = image.root() else {
        return Err(invalid(
            "image-root: image has no runnable root; rebuild with pinfold build or pinfold image build",
        ));
    };
    let path = root_path(id, recipe, root_sha)?;
    let metadata = fs::symlink_metadata(&path)?;
    if !metadata.is_file()
        || root_bytes == 0
        || root_bytes > ROOT_BYTES
        || metadata.len() != root_bytes
    {
        return Err(invalid(
            "image-root: completed root missing or damaged; rebuild image",
        ));
    }
    Ok(path)
}

fn verify_root(
    id: &str,
    image: &Image,
    cancel: Option<&AtomicBool>,
) -> io::Result<(PathBuf, String, u64)> {
    let path = check_root(id, image)?;
    let (_, root_sha, root_bytes) = image.root().expect("checked root");
    let mut file = File::open(&path)?;
    copy_checked(&mut file, &mut io::sink(), root_bytes, root_sha, cancel)?;
    Ok((path, root_sha.to_string(), root_bytes))
}

/// Reuse only a complete verified representation of this manifest and exact
/// converter recipe. Missing or damaged output requires a fresh conversion.
pub fn complete_root(id: &str, recipe: &str) -> io::Result<Option<(PathBuf, String, u64)>> {
    let catalog = read_catalog()?;
    let Some(image) = catalog
        .images
        .get(id)
        .filter(|image| image.recipe.as_deref() == Some(recipe))
    else {
        return Ok(None);
    };
    match verify_root(id, image, None) {
        Ok(verified) => Ok(Some(verified)),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::InvalidData
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

/// Reuse a managed profile or project stage whose `:latest` already has the
/// expected recipe hash, base id, verified OCI layout and, when `convert` is
/// requested, a verified root for the current converter recipe.
pub fn reuse_managed(
    repository: &str,
    expected_hash: &str,
    expected_base: &str,
    convert: bool,
) -> io::Result<Option<crate::core::image::Built>> {
    if !store()?.join("catalog.json").exists() {
        return Ok(None);
    }
    let latest = format!("{repository}:latest");
    let prefix = format!("{repository}:");
    let candidate = {
        let _lock = startup_lock("catalog")?;
        let catalog = read_catalog()?;
        let Some(id) = catalog.references.get(&latest).cloned() else {
            return Ok(None);
        };
        let Some(image) = catalog.images.get(&id) else {
            return Ok(None);
        };
        let hash = image
            .labels
            .get(crate::core::image::CONTAINERFILE_LABEL)
            .map(String::as_str);
        let base = image
            .labels
            .get(crate::core::clean::BASE_LABEL)
            .map_or("", String::as_str);
        if hash != Some(expected_hash) || base != expected_base {
            return Ok(None);
        }
        if convert && image.recipe.as_deref() != Some(&super::job::converter_recipe()) {
            return Ok(None);
        }
        let Some(reference) = catalog.references.iter().rev().find_map(|(tag, target)| {
            (target == &id && tag != &latest && tag.starts_with(&prefix)).then(|| tag.clone())
        }) else {
            return Ok(None);
        };
        let guard = startup_lock(&id)?;
        (id, reference, image.clone(), guard)
    };
    let (id, reference, image, _guard) = candidate;
    let layout = image_dir(&id)?.join("oci");
    let cancel = AtomicBool::new(false);
    let check = verify_stored_layout(
        &layout,
        &id,
        &image.labels,
        &image.env,
        &cancel,
        "image-store: existing OCI identity mismatch",
    )
    .and_then(|()| {
        if convert {
            verify_root(&id, &image, Some(&cancel)).map(|_| ())
        } else {
            Ok(())
        }
    });
    match check {
        Ok(()) => Ok(Some(crate::core::image::Built {
            reference,
            latest,
            id,
            labels: image.labels,
        })),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::InvalidData
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

/// Once the catalog rename succeeds, the build is visible. Later cancellation
/// or directory-sync failure cannot report an unchanged failure.
/// The result holds the directory-sync error, if any.
fn commit(catalog: &Catalog, cancel: Option<&AtomicBool>) -> io::Result<Option<String>> {
    let directory = store()?;
    let bytes = serde_json::to_vec(catalog)?;
    cancel.map_or(Ok(()), check_cancel)?;
    let path = directory.join("catalog.json");
    let staging = path.with_extension(format!("tmp-{}", std::process::id()));
    crate::core::absent_ok(fs::remove_file(&staging))?;
    let written = (|| {
        let mut file = new_file(&staging)?;
        for chunk in bytes.chunks(64 << 10) {
            cancel.map_or(Ok(()), check_cancel)?;
            file.write_all(chunk)?;
        }
        file.sync_all()?;
        // Cancellation must still preserve the prior generation after the
        // potentially slow staging write and sync, immediately before rename.
        cancel.map_or(Ok(()), check_cancel)?;
        fs::rename(&staging, &path)
    })();
    if written.is_err() {
        let _ = fs::remove_file(staging);
    }
    written?;
    // The rename above is the commit point. A later fsync error affects crash
    // durability, not whether the new generation is already visible to callers.
    let durability_error = File::open(directory)
        .and_then(|directory| directory.sync_all())
        .err()
        .map(|error| error.to_string());
    Ok(durability_error)
}

fn verify_layout(
    path: &Path,
    expected: &BTreeMap<String, String>,
    cancel: Option<&AtomicBool>,
) -> io::Result<Verified> {
    cancel.map_or(Ok(()), check_cancel)?;
    for directory in [
        path.to_path_buf(),
        path.join("blobs"),
        path.join("blobs/sha256"),
    ] {
        if !fs::symlink_metadata(directory)?.is_dir() {
            return Err(invalid("image-store: invalid OCI layout directory"));
        }
    }
    let layout_path = path.join("oci-layout");
    let layout_metadata = fs::symlink_metadata(&layout_path)?;
    if !layout_metadata.is_file()
        || layout_metadata.len() > HEADER_MAX as u64
        || fs::read(layout_path)? != b"{\"imageLayoutVersion\":\"1.0.0\"}"
    {
        return Err(invalid("image-store: invalid OCI layout version"));
    }
    let mut objects = BTreeMap::new();
    let mut total = fs::symlink_metadata(path.join("index.json"))?.len();
    for entry in fs::read_dir(path.join("blobs/sha256"))? {
        cancel.map_or(Ok(()), check_cancel)?;
        let entry = entry?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| invalid("image-store: invalid object name"))?;
        let digest = format!("sha256:{name}");
        digest_hex(&digest)?;
        let metadata = fs::symlink_metadata(entry.path())?;
        total = total
            .checked_add(metadata.len())
            .filter(|total| *total <= OCI_BYTES)
            .ok_or_else(|| invalid("image-store: payload limit"))?;
        if !metadata.is_file() || objects.len() >= OBJECT_MAX {
            return Err(invalid("image-store: invalid object or object limit"));
        }
        copy_checked(
            &mut File::open(entry.path())?,
            &mut io::sink(),
            metadata.len(),
            &digest,
            cancel,
        )?;
        objects.insert(digest, metadata.len());
    }
    validate(path, &objects, expected, false, cancel)
}

/// Install immutable verified OCI bytes and a completed conversion before
/// publishing every build ref in one atomic catalog generation.
///
/// The heavy copy and hashing run outside the exclusive catalog lock while a
/// per-image shared lease blocks `remove` and `collect_unreferenced` for this
/// id. No caller ever blocks on an exclusive image lease (`leased` is
/// non-blocking), so acquiring the exclusive catalog lock while holding the
/// shared image lease cannot deadlock.
pub fn publish(
    verified: Verified,
    root: Option<(&Path, &str, u64, &str)>,
    tags: &[String],
    cancel: &AtomicBool,
) -> io::Result<(String, Option<String>)> {
    check_cancel(cancel)?;
    digest_hex(&verified.id)?;
    if tags.is_empty()
        || tags.iter().any(|tag| {
            !tag.starts_with("localhost/pinfold/") || tag.chars().any(char::is_whitespace)
        })
    {
        return Err(invalid("image-store: invalid publication"));
    }
    let mut image = Image {
        labels: verified.labels,
        env: verified.env,
        recipe: None,
        root_sha: None,
        root_bytes: None,
        sources: verified.sources,
    };
    if let Some((_, root_sha, root_bytes, recipe)) = root {
        digest_hex(root_sha)?;
        if root_bytes == 0 || root_bytes > ROOT_BYTES || recipe.is_empty() {
            return Err(invalid("image-store: invalid publication"));
        }
        image.recipe = Some(recipe.to_string());
        image.root_sha = Some(root_sha.to_string());
        image.root_bytes = Some(root_bytes);
    }
    directory(&store()?)?;
    let _lease = {
        let _shared = lock("catalog", FlockArg::LockShared)?;
        check_cancel(cancel)?;
        lock(&verified.id, FlockArg::LockShared)?
    };
    let target = image_dir(&verified.id)?;
    directory(&target)?;
    let layout = target.join("oci");
    let verify_existing = |id: &str, image: &Image| {
        verify_stored_layout(
            &layout,
            id,
            &image.labels,
            &image.env,
            cancel,
            "image-store: existing OCI identity mismatch",
        )
    };
    let mut layout_verified = false;
    if layout.exists() {
        verify_existing(&verified.id, &image)?;
        layout_verified = true;
    }
    let (root_dest, staged_root) = match root {
        Some((root_source, root_sha, root_bytes, recipe)) => {
            let dest = root_path(&verified.id, recipe, root_sha)?;
            let staged = match verify_root(&verified.id, &image, Some(cancel)) {
                Ok(_) => None,
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::InvalidData
                    ) =>
                {
                    let staging = target.join(format!(
                        ".root-{}-{}",
                        std::process::id(),
                        &crate::core::random_hex()?[..16]
                    ));
                    let result = (|| {
                        let mut source = File::open(root_source)?;
                        if source.metadata()?.len() != root_bytes {
                            return Err(invalid("image-output: root size mismatch"));
                        }
                        let mut destination = new_file(&staging)?;
                        copy_checked(
                            &mut source,
                            &mut destination,
                            root_bytes,
                            root_sha,
                            Some(cancel),
                        )?;
                        destination.sync_all()?;
                        Ok(())
                    })();
                    if result.is_err() {
                        let _ = fs::remove_file(&staging);
                    }
                    result?;
                    Some(staging)
                }
                Err(error) => return Err(error),
            };
            (Some(dest), staged)
        }
        None => (None, None),
    };
    let committed = (|| {
        check_cancel(cancel)?;
        let _lock = lock("catalog", FlockArg::LockExclusive)?;
        check_cancel(cancel)?;
        let mut catalog = read_catalog()?;
        if !layout.exists() {
            // The receipt's layout contains only host-created fixed names.
            fs::rename(&verified.directory, &layout)?;
            File::open(&target)?.sync_all()?;
        } else {
            if !layout_verified {
                verify_existing(&verified.id, &image)?;
            }
            fs::remove_dir_all(&verified.directory)?;
        }
        if let (Some(staging), Some(root_dest)) = (&staged_root, &root_dest) {
            check_cancel(cancel)?;
            fs::rename(staging, root_dest)?;
            File::open(&target)?.sync_all()?;
        } else if root.is_none()
            && let Some(existing) = catalog.images.get(&verified.id)
        {
            image.recipe = existing.recipe.clone();
            image.root_sha = existing.root_sha.clone();
            image.root_bytes = existing.root_bytes;
        }
        for tag in tags {
            catalog.references.insert(tag.clone(), verified.id.clone());
        }
        let id = verified.id.clone();
        catalog.images.insert(verified.id, image);
        commit(&catalog, Some(cancel)).map(|durability| (id, durability))
    })();
    if committed.is_err()
        && let Some(staging) = &staged_root
    {
        let _ = fs::remove_file(staging);
    }
    committed
}

pub struct BaseMetadata {
    pub id: String,
    pub references: Vec<String>,
    pub labels: BTreeMap<String, String>,
    pub config: Vec<u8>,
}

fn metadata_blob(layout: &Path, digest: &str, cancel: &AtomicBool) -> io::Result<Vec<u8>> {
    check_cancel(cancel)?;
    let mut file = File::options()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(layout.join("blobs/sha256").join(digest_hex(digest)?))?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() > JSON_MAX {
        return Err(invalid("image-store: invalid base metadata"));
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    copy_checked(&mut file, &mut bytes, metadata.len(), digest, Some(cancel))?;
    Ok(bytes)
}

/// Snapshot only immutable manifest/config metadata. Native frontend discovery
/// needs no layers, and unrelated images acquire no lifetime lease.
pub fn base_metadata(cancel: &AtomicBool) -> io::Result<Vec<BaseMetadata>> {
    check_cancel(cancel)?;
    if !store()?.join("catalog.json").exists() {
        return Ok(Vec::new());
    }
    let _lock = lock("catalog", FlockArg::LockShared)?;
    let catalog = read_catalog()?;
    let mut references: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for (reference, id) in &catalog.references {
        references.entry(id).or_default().push(reference.clone());
    }
    let mut total = 0u64;
    let mut snapshots = Vec::new();
    for (id, references) in references {
        let layout = image_dir(id)?.join("oci");
        let manifest = metadata_blob(&layout, id, cancel)?;
        let parsed: Manifest = serde_json::from_slice(&manifest).map_err(invalid_json)?;
        // Admission validated this hash-verified manifest, but allowed an
        // absent mediaType.
        if parsed.media_type.as_deref() != Some(MANIFEST) {
            return Err(invalid("image-store: invalid base manifest"));
        }
        let config = metadata_blob(&layout, &parsed.config.digest, cancel)?;
        total = total
            .checked_add(manifest.len() as u64 + config.len() as u64)
            .filter(|total| *total <= METADATA_BYTES)
            .ok_or_else(|| invalid("resource: local base metadata size"))?;
        snapshots.push(BaseMetadata {
            id: id.to_string(),
            references,
            labels: catalog.images[id].labels.clone(),
            config,
        });
    }
    Ok(snapshots)
}

/// Only identities selected by native discovery acquire leases and full-layout
/// verification. A removal during discovery refuses rather than retargeting.
pub fn lease_bases(
    ids: &BTreeSet<String>,
    cancel: &AtomicBool,
) -> io::Result<Vec<(String, PathBuf, Flock<File>)>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let leased = {
        let _lock = lock("catalog", FlockArg::LockShared)?;
        let catalog = read_catalog()?;
        let mut leased = Vec::with_capacity(ids.len());
        for id in ids {
            check_cancel(cancel)?;
            let image = catalog
                .images
                .get(id)
                .ok_or_else(|| invalid("image-base-changed: selected local base was removed"))?;
            let guard = lock(id, FlockArg::LockShared)?;
            let layout = image_dir(id)?.join("oci");
            leased.push((
                id.clone(),
                layout,
                image.labels.clone(),
                image.env.clone(),
                guard,
            ));
        }
        leased
    };
    let mut bases = Vec::with_capacity(leased.len());
    for (id, layout, labels, env, guard) in leased {
        check_cancel(cancel)?;
        verify_stored_layout(
            &layout,
            &id,
            &labels,
            &env,
            cancel,
            "image-store: local base OCI identity mismatch",
        )?;
        bases.push((id, layout, guard));
    }
    Ok(bases)
}

fn verify_stored_layout(
    layout: &Path,
    id: &str,
    labels: &BTreeMap<String, String>,
    env: &[(String, String)],
    cancel: &AtomicBool,
    mismatch: &str,
) -> io::Result<()> {
    let existing = verify_layout(layout, labels, Some(cancel))?;
    if existing.id != id || existing.labels != *labels || existing.env != env {
        return Err(invalid(mismatch));
    }
    Ok(())
}

/// Remove a reference; a last reference is retained while a box or build owns
/// its image. Catalog replacement precedes removal of immutable bytes.
pub fn remove(reference: &str) -> io::Result<()> {
    let _lock = lock("catalog", FlockArg::LockExclusive)?;
    let mut catalog = read_catalog()?;
    let Some(id) = catalog.references.get(reference).cloned() else {
        return Ok(());
    };
    let last = catalog
        .references
        .values()
        .filter(|candidate| **candidate == id)
        .count()
        == 1;
    if last && leased(&id)? {
        return Err(io::Error::new(io::ErrorKind::WouldBlock, "image-in-use"));
    }
    catalog.references.remove(reference);
    if last {
        catalog.images.remove(&id);
    }
    if let Some(error) = commit(&catalog, None)? {
        eprintln!("pinfold: image-store: committed removal durability: {error}");
    }
    if last {
        crate::core::absent_ok(fs::remove_dir_all(image_dir(&id)?))?;
    }
    Ok(())
}

/// Collect immutable output left before publication or after the last ref's
/// removal: an image directory the catalog does not name and no lease holds.
/// The exclusive catalog lock excludes new leases, and per-image leases
/// protect active readers and in-flight publishers.
pub fn collect_unreferenced() -> io::Result<()> {
    let directory = store()?;
    match fs::symlink_metadata(&directory) {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => return Err(invalid("image-store: invalid store directory")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    }
    let _lock = lock("catalog", FlockArg::LockExclusive)?;
    let catalog = read_catalog()?;
    let mut removed = false;
    for entry in fs::read_dir(&directory)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let id = format!("sha256:{name}");
        if digest_hex(&id).is_err()
            || !entry.file_type()?.is_dir()
            || catalog.images.contains_key(&id)
            || leased(&id)?
        {
            continue;
        }
        fs::remove_dir_all(entry.path())?;
        removed = true;
    }
    if removed {
        File::open(directory)?.sync_all()?;
    }
    Ok(())
}
