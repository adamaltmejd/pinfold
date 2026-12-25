//! Pinned host helper and infrastructure, and this build's init.

use crate::core::process::CommandGuard;

use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::LazyLock;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use serde::Deserialize;

use crate::dirs;

const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(300);
const DOWNLOAD_LIMIT: u64 = 512 * 1024 * 1024;

/// The host helper pin, embedded in this build.
static CODEX_HELPER: LazyLock<Artifact> = LazyLock::new(|| {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct PinFile {
        host_helper: [Artifact; 1],
    }
    let [helper] = toml::from_str::<PinFile>(include_str!("../../host-helper.toml"))
        .expect("the embedded host-helper.toml parses")
        .host_helper;
    helper
});

/// The guest kernel.
static VMM: LazyLock<Artifact> = LazyLock::new(|| {
    toml::from_str(include_str!("../../vmm.toml")).expect("the embedded vmm.toml parses")
});

/// The image builder's root disk.
static BUILDER: LazyLock<Artifact> = LazyLock::new(|| {
    toml::from_str(include_str!("../../builder.toml")).expect("the embedded builder.toml parses")
});

pub fn builder_identity() -> &'static str {
    BUILDER.version()
}

pub fn kernel_identity() -> &'static str {
    VMM.version()
}

/// One pinned host helper or infrastructure release.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Artifact {
    name: String,
    /// The asset's digest when absent.
    version: Option<String>,
    asset: [Asset; 1],
}

/// One pinned release asset.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Asset {
    #[serde(rename = "os-arch")]
    os_arch: String,
    url: String,
    sha256: String,
    install: Install,
    /// Where it is installed, relative to the `<os-arch>/` directory.
    #[serde(rename = "as")]
    path: PathBuf,
}

#[derive(Deserialize)]
enum Install {
    /// The archive's one top-level entry is installed.
    #[serde(rename = "tar.gz")]
    TarGz,
    /// The download is the executable.
    #[serde(rename = "executable")]
    Executable,
}

/// Install the host Codex helper and return its executable. It never enters a box.
pub fn codex_helper(cancel: Option<&AtomicBool>) -> io::Result<PathBuf> {
    Ok(CODEX_HELPER.install(cancel)?.join("codex-app-server"))
}

impl Artifact {
    fn asset(&self) -> &Asset {
        &self.asset[0]
    }

    /// What names the install directory: every change to the asset changes it.
    fn version(&self) -> &str {
        self.version.as_deref().unwrap_or(&self.asset().sha256)
    }

    /// Download and install the pinned asset if the cache lacks it, and
    /// return its directory.
    fn install(&self, cancel: Option<&AtomicBool>) -> io::Result<PathBuf> {
        let dir = self.dir()?;
        dirs::install_dir(&dir, |staging| self.fetch(self.asset(), staging, cancel))?;
        Ok(dir)
    }

    /// The cache directory for this artifact, installed or not.
    fn dir(&self) -> io::Result<PathBuf> {
        Ok(dirs::artifacts_dir()?
            .join(&self.name)
            .join(self.version())
            .join(&self.asset().os_arch))
    }

    /// Download `asset` into `staging`, verify its sha256, and install it at
    /// its path there.
    fn fetch(&self, asset: &Asset, staging: &Path, cancel: Option<&AtomicBool>) -> io::Result<()> {
        let url = &asset.url;
        let download = staging.join(".download");
        let (_, actual) =
            super::download::file(url, &download, DOWNLOAD_TIMEOUT, DOWNLOAD_LIMIT, cancel)?;
        if actual != asset.sha256 {
            return Err(io::Error::other(format!(
                "{} {} {url}: checksum mismatch: expected {}, got {actual}",
                self.name,
                self.version(),
                asset.sha256
            )));
        }
        let target = staging.join(&asset.path);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        match asset.install {
            Install::Executable => {
                fs::set_permissions(&download, fs::Permissions::from_mode(0o755))?;
                fs::rename(&download, &target)
            }
            Install::TarGz => {
                let unpacked = staging.join(".unpack");
                fs::create_dir(&unpacked)?;
                let deadline = Instant::now() + DOWNLOAD_TIMEOUT;
                super::pipe::remaining(deadline, cancel, "artifact extraction")?;
                let child = Command::new("tar")
                    .arg("-xzf")
                    .arg(&download)
                    .arg("-C")
                    .arg(&unpacked)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn_guarded()?;
                let status =
                    super::process::wait_child(child, deadline, cancel, "artifact extraction")?;
                if !status.success() {
                    return Err(io::Error::other(format!("tar {url}: {status}")));
                }
                let entries = dirs::entries(&unpacked)?;
                let [entry] = entries.as_slice() else {
                    return Err(io::Error::other(format!(
                        "{url}: {} top-level entries, expected one",
                        entries.len()
                    )));
                };
                fs::rename(entry.path(), &target)?;
                fs::remove_dir(&unpacked)?;
                fs::remove_file(&download)
            }
        }
    }
}

/// Install [`VMM`] if the cache lacks it, returning the guest kernel path.
pub fn kernel(cancel: Option<&AtomicBool>) -> io::Result<PathBuf> {
    Ok(VMM.install(cancel)?.join("Image"))
}

/// Install [`BUILDER`] if the cache lacks it, returning the root disk's path.
pub fn builder(cancel: Option<&AtomicBool>) -> io::Result<PathBuf> {
    Ok(BUILDER.install(cancel)?.join("root.ext4"))
}

/// The `aarch64-unknown-linux-musl` init the CLI embeds (build.rs).
static INIT: &[u8] = include_bytes!(env!("PINFOLD_INIT"));

/// The directory of this build's initramfs, without writing it.
pub(crate) fn initramfs_dir() -> io::Result<PathBuf> {
    Ok(dirs::artifacts_dir()?
        .join("init")
        .join(super::sha256_hex(INIT))
        .join("initramfs"))
}

/// This build's init as `/init` in a newc cpio initramfs, written once per
/// content into the artifact cache. Every VM boots from it.
pub fn initramfs() -> io::Result<PathBuf> {
    let dir = initramfs_dir()?;
    dirs::install_dir(&dir, |staging| {
        let mut cpio = Vec::with_capacity(INIT.len() + 4096);
        super::runtime::vz::initramfs::write(&mut cpio, INIT)?;
        fs::write(staging.join("initramfs.cpio"), cpio)
    })?;
    Ok(dir.join("initramfs.cpio"))
}

/// One pin's cache state, as `doctor --artifacts` reports it. Nothing
/// here downloads.
pub struct Pin {
    pub name: &'static str,
    pub version: &'static str,
    /// The host helper executable or infrastructure install directory.
    pub path: PathBuf,
    /// Whether the cache holds this host's assets.
    pub cached: bool,
}

/// The host helper and infrastructure cache state. Never downloads.
pub fn pins() -> io::Result<Vec<Pin>> {
    let pin = |artifact: &'static Artifact| -> io::Result<Pin> {
        let dir = artifact.dir()?;
        Ok(Pin {
            name: &artifact.name,
            version: artifact.version(),
            path: dir.clone(),
            cached: dirs::installed(&dir)?,
        })
    };
    let mut helper = pin(&CODEX_HELPER)?;
    helper.path.push("codex-app-server");
    Ok(vec![helper, pin(&VMM)?, pin(&BUILDER)?])
}

/// Every `<name>/<version>` in the cache this binary neither pins nor embeds.
pub fn unpinned_versions() -> io::Result<Vec<PathBuf>> {
    let mut unpinned = Vec::new();
    let init = super::sha256_hex(INIT);
    for name in dirs::entries(&dirs::artifacts_dir()?)? {
        for version in dirs::entries(&name.path())? {
            let pinned = [&*CODEX_HELPER, &*VMM, &*BUILDER].iter().any(|artifact| {
                name.file_name() == artifact.name.as_str()
                    && version.file_name() == artifact.version()
            });
            let init = name.file_name() == "init" && version.file_name() == init.as_str();
            if !pinned && !init {
                unpinned.push(version.path());
            }
        }
    }
    Ok(unpinned)
}
