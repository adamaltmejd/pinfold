//! Image builds. One path builds every family: a profile's or a project's
//! image from its recipe alone, the agent stage on the image beneath from a
//! profile's agent recipe, and a caller's image from the caller's own
//! context.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::core::r#box::RefusalReason;
use crate::core::clean;
use crate::core::plan;
use crate::core::profile;
pub(crate) mod preparation;

use crate::dirs;
pub use preparation::{
    build_cache_bytes, list_images, purge_build_cache, remove_image, resolve_image,
};

/// The recipe a managed image was built from ([`recipe_hash`]).
pub const CONTAINERFILE_LABEL: &str = "dev.pinfold.containerfile-sha256";

/// The agent build's argument naming the image beneath by unique ref.
pub const BASE_ARG: &str = "PINFOLD_BASE";
/// The agent build's argument that is new on every build, so a stage
/// declaring it reruns.
const RESOLVE_ARG: &str = "PINFOLD_AGENT_RESOLVE";

/// The agent image's stable ref over the image `beneath` names, a
/// `localhost/pinfold/<stem>:<tag>` ref.
pub fn agents_ref(beneath: &str) -> String {
    let stem = beneath
        .strip_prefix("localhost/pinfold/")
        .and_then(|rest| rest.rsplit_once(':'))
        .map_or(beneath, |(stem, _)| stem);
    format!("localhost/pinfold/agents-{stem}:latest")
}

/// A recipe's identity: the SHA-256 of the Containerfile its build runs,
/// or with share files, that of it and the files together. Hashing the
/// generated text outdates every image built without pinfold's current
/// steps.
pub fn recipe_hash(profile: bool, containerfile: &[u8], share: &[profile::ShareFile]) -> String {
    let generated = generated(profile, containerfile, share);
    if share.is_empty() {
        return super::sha256_hex(generated);
    }
    super::sha256_hex(serde_json::to_vec(&(generated, share)).expect("bytes serialize"))
}

/// The Containerfile a managed build runs: the recipe's own, then for a
/// profile the steps that make [`profile::SHARE_GUEST`] its own `share/`,
/// not what its base image holds.
fn generated(profile: bool, containerfile: &[u8], share: &[profile::ShareFile]) -> Vec<u8> {
    let mut recipe = containerfile.to_vec();
    if profile {
        recipe.extend(format!("\nRUN rm -rf {}\n", profile::SHARE_GUEST).as_bytes());
    }
    if !share.is_empty() {
        recipe.extend(format!("\nCOPY share/ {}/\n", profile::SHARE_GUEST).as_bytes());
    }
    recipe
}

/// Where a build's files come from.
pub enum Context<'a> {
    /// A fresh context holding only a recipe: the Containerfile and a
    /// profile's own `share/` files. A profile build replaces
    /// [`profile::SHARE_GUEST`] with them as its last step.
    Alone {
        containerfile: &'a [u8],
        share: &'a [profile::ShareFile],
    },
    /// A directory the caller vouches for, and a Containerfile that may lie
    /// outside it.
    Dir {
        dir: &'a Path,
        containerfile: &'a Path,
    },
}

/// What a build makes, which names its repository and its family labels.
pub enum Source<'a> {
    /// A profile's image, by profile name.
    Profile(&'a str),
    /// A project's image, by project id.
    Project(&'a str),
    /// The agent stage on the image just built beneath it, whose family
    /// labels it keeps.
    Agents(&'a Built),
    /// A caller's image, by name; the name lives only in its tags.
    Caller(&'a str),
}

/// One build of one source.
pub struct Build<'a> {
    pub source: Source<'a>,
    pub context: Context<'a>,
    /// Whether the runtime may reuse its layer cache.
    pub cache: bool,
    /// Whether to convert the built OCI image into a runnable ext4 root.
    pub convert: bool,
    /// Labels beyond the family labels: a managed build's base.
    pub labels: BTreeMap<String, String>,
}

/// The image one build made.
pub struct Built {
    /// The unique ref, `<repository>:<build>`.
    pub reference: String,
    /// The stable ref, `<repository>:latest`, now naming the same image.
    pub latest: String,
    /// The image's id in the runtime, what a box's `ready` and `list`
    /// report as `image.id`.
    pub id: String,
    /// Every label the build put on the image.
    pub labels: BTreeMap<String, String>,
}

/// Reuse a fresh managed profile or project stage without booting a builder
/// when its recipe hash, base id, verified OCI layout and (when `convert` is
/// requested) verified runnable root match `:latest`.
pub fn reuse(
    source: &Source,
    containerfile: &[u8],
    share: &[profile::ShareFile],
    base: Option<&str>,
    convert: bool,
) -> io::Result<Option<Built>> {
    crate::core::runtime::preflight()?;
    let (profile, repository) = match source {
        Source::Profile(name) => (true, format!("localhost/pinfold/profile-{name}")),
        Source::Project(id) => (false, format!("localhost/pinfold/project-{id}")),
        Source::Agents(_) | Source::Caller(_) => return Ok(None),
    };
    let expected_hash = recipe_hash(profile, containerfile, share);
    preparation::reuse_managed(&repository, &expected_hash, base.unwrap_or(""), convert)
}

/// Build one source's image, tag it uniquely and move the stable ref to it,
/// then run retention for the source's images. The inner `Err` is the
/// build's output when the build ran and failed.
pub fn build(build: Build) -> io::Result<Result<Built, String>> {
    // A new build's id, the `<build>` of its unique tag. It starts with the
    // build's nanoseconds since the epoch in hex, which retention orders
    // builds by. It is never a label, so a cached build of unchanged inputs
    // returns the existing image.
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    let id = format!("{nanos:x}-{}", std::process::id());
    let mut labels = build.labels;
    // The runtime copies the base image's labels onto the new image, so
    // every family label goes on every image: a profile's or project's own
    // with its source and the other empty, the agent image's both as the
    // image beneath has them, a caller's both empty. Retention groups by
    // repository; source-gone removal finds an agent image by its labels.
    for family in clean::FAMILY_LABELS {
        let value = match &build.source {
            Source::Profile(name) if family == clean::PROFILE_LABEL => name,
            Source::Project(id) if family == clean::PROJECT_LABEL => id,
            Source::Agents(beneath) => beneath.labels.get(family).map_or("", String::as_str),
            _ => "",
        };
        labels.insert(family.to_string(), value.to_string());
    }
    let mut build_args = BTreeMap::new();
    if let Source::Agents(beneath) = &build.source {
        build_args.insert(BASE_ARG.to_string(), beneath.reference.clone());
        build_args.insert(RESOLVE_ARG.to_string(), id.clone());
    }
    // Likewise the base: the caller set the resolved digest, or this makes
    // it empty, never an inherited copy.
    labels.entry(clean::BASE_LABEL.to_string()).or_default();
    let profile = matches!(build.source, Source::Profile(_));
    // Caller contexts have other inputs, so they have no source fingerprint.
    // Clear an inherited fingerprint rather than claiming it is their own.
    labels.insert(
        CONTAINERFILE_LABEL.to_string(),
        match &build.context {
            Context::Alone {
                containerfile,
                share,
            } => recipe_hash(profile, containerfile, share),
            Context::Dir { .. } => String::new(),
        },
    );
    let repository = match &build.source {
        Source::Profile(name) => format!("localhost/pinfold/profile-{name}"),
        Source::Project(id) => format!("localhost/pinfold/project-{id}"),
        Source::Agents(beneath) => agents_ref(&beneath.latest)
            .trim_end_matches(":latest")
            .to_string(),
        Source::Caller(name) => format!("localhost/pinfold/image-{name}"),
    };
    let latest = format!("{repository}:latest");
    let reference = format!("{repository}:{id}");
    let request = |context: &Path, containerfile: &Path| {
        preparation::build(BuildRequest {
            context: context.to_path_buf(),
            containerfile: containerfile.to_path_buf(),
            tags: vec![latest.clone(), reference.clone()],
            labels: labels.clone(),
            cache: build.cache,
            convert: build.convert,
            build_args: build_args.clone(),
        })
    };
    let result = match build.context {
        Context::Alone {
            containerfile: bytes,
            share,
        } => {
            let context = dirs::cache_dir()?.join("build").join(&id);
            fs::create_dir_all(&context)?;
            let containerfile = context.join("Containerfile");
            let recipe = generated(profile, bytes, share);
            let result = profile::write_share(share, &context.join("share"))
                .and_then(|()| fs::write(&containerfile, recipe))
                .and_then(|()| request(&context, &containerfile));
            let _ = fs::remove_dir_all(&context);
            result?
        }
        Context::Dir { dir, containerfile } => request(dir, containerfile)?,
    };
    let id = match result {
        Ok(id) => id,
        Err(output) => return Ok(Err(output)),
    };
    // A failure here is reported but never fails the build that succeeded.
    if let Err(error) = clean::keep_newest_images(Some(&repository)) {
        eprintln!("pinfold: maintenance: {error}");
    }
    Ok(Ok(Built {
        reference,
        latest,
        id,
        labels,
    }))
}

/// What a caller asks `pinfold image build` for.
pub struct ImageRequest {
    /// The image's name, validated like a profile name.
    pub name: String,
    pub containerfile: PathBuf,
    /// The context the caller vouches for, as it vouches for its mounts.
    pub context: PathBuf,
    /// The caller's labels; none may start with `dev.pinfold.`.
    pub labels: BTreeMap<String, String>,
    /// Whether the runtime may reuse its layer cache.
    pub cache: bool,
}

/// Why a caller build made no image.
pub enum ImageError {
    /// Refused before the build ran; nothing was made.
    Refused(RefusalReason, String),
    /// The build ran and failed, or the runtime failed around it: the
    /// build's output, or the error.
    Failed(String),
}

/// Build a caller's image `localhost/pinfold/image-<name>` from its own context.
pub fn build_image(request: ImageRequest) -> Result<Built, ImageError> {
    let spec = |detail: String| ImageError::Refused(RefusalReason::Spec, detail);
    profile::check_name("image", &request.name).map_err(|error| spec(error.to_string()))?;
    plan::check_reserved_labels(&request.labels).map_err(spec)?;
    if !request.context.is_dir() {
        return Err(spec(format!(
            "context {} is not a directory",
            request.context.display()
        )));
    }
    fs::read(&request.containerfile).map_err(|error| {
        spec(format!(
            "containerfile {}: {error}",
            request.containerfile.display()
        ))
    })?;
    // The outer error is admission; running job errors are inner results.
    let failed = |error: io::Error| ImageError::Refused(RefusalReason::Runtime, error.to_string());
    eprintln!("pinfold: building image {}", request.name);
    build(Build {
        source: Source::Caller(&request.name),
        context: Context::Dir {
            dir: &request.context,
            containerfile: &request.containerfile,
        },
        cache: request.cache,
        convert: true,
        labels: request.labels,
    })
    .map_err(failed)?
    .map_err(ImageError::Failed)
}

/// One image the runtime knows about.
#[derive(Debug, Clone)]
pub struct ImageInfo {
    /// The image's content digest; references to one image share it.
    pub id: String,
    /// A reference that names the image, for removal.
    pub reference: String,
    /// The labels recorded on the image.
    pub labels: BTreeMap<String, String>,
    /// Whether a converted ext4 root is recorded for launching boxes.
    pub runnable: bool,
}

/// One image build: a context, a Containerfile, the names to tag the result
/// with, and the labels to record on it.
pub struct BuildRequest {
    /// The build context.
    pub context: PathBuf,
    /// The Containerfile, inside the context or not.
    pub containerfile: PathBuf,
    /// The image names to tag the built image with.
    pub tags: Vec<String>,
    /// Labels to put on the image, for Maintenance to find it by.
    pub labels: BTreeMap<String, String>,
    /// Whether the runtime may reuse its layer cache. Without it every step
    /// reruns.
    pub cache: bool,
    /// Whether to convert the built OCI image into a runnable ext4 root.
    pub convert: bool,
    /// Build arguments; only the agent stage has any.
    pub build_args: BTreeMap<String, String>,
}
