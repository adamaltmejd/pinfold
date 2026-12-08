//! Profile lookup: the user's copy under the config dir, else the embedded
//! profiles. Every profile but `base` builds on `base`.

use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use crate::dirs;

/// A file under `profile/`, or with a directory, a `(path, bytes)` entry
/// whose path under that directory is also its path in `home/` or `share/`.
macro_rules! bundled {
    ($path:literal) => {
        include_bytes!(concat!("../../../../profile/", $path))
    };
    ($dir:literal, $path:literal) => {
        (
            $path,
            include_bytes!(concat!("../../../../profile/", $dir, "/", $path)),
        )
    };
}

// The order of every table below is part of `builtin_hash`.
const BASE: &[u8] = bundled!("base/Containerfile");
const DEFAULT: &[u8] = bundled!("default/Containerfile");
const CONFIG: &[u8] = bundled!("default/pinfold.toml");
const AGENTS: &[u8] = bundled!("default/agents/Containerfile");
// The two other instruction files link to APPEND_SYSTEM.md.
const HOME: &[(&str, &[u8])] = &[
    bundled!("default/home", ".pi/agent/APPEND_SYSTEM.md"),
    bundled!("default/home", ".claude/CLAUDE.md"),
    bundled!("default/home", ".codex/AGENTS.md"),
    bundled!("default/home", ".pi/agent/settings.json"),
    bundled!("default/home", ".claude/settings.json"),
    bundled!("default/home", ".claude.json"),
    bundled!("default/home", ".codex/config.toml"),
    bundled!("default/home", ".codex/app-server-daemon/settings.json"),
];
const SHARE: &[(&str, &[u8])] = &[
    bundled!("default/share", "pi/package.json"),
    bundled!("default/share", "pi/extensions/operating-context.ts"),
];

/// One `share/` file: its path under `share/`, its bytes and whether it
/// is executable.
pub type ShareFile = (String, Vec<u8>, bool);

/// Where a profile's image holds its `share/` files.
pub const SHARE_GUEST: &str = "/opt/pinfold/profile";

/// Every file under a user profile's `share/`, read whole.
fn read_share(root: &Path) -> io::Result<Vec<ShareFile>> {
    if !root.is_dir() {
        return Ok(Vec::new());
    }
    let mut found = Vec::new();
    files(root, root, &mut found)?;
    found.sort();
    found
        .into_iter()
        .map(|path| {
            let full = root.join(&path);
            let name = path.to_str().ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "path-not-utf8: share file {}",
                        crate::formatting::terminal_text(&full.to_string_lossy())
                    ),
                )
            })?;
            Ok((name.to_string(), fs::read(&full)?, executable(&full)?))
        })
        .collect()
}

fn executable(path: &Path) -> io::Result<bool> {
    Ok(fs::metadata(path)?.permissions().mode() & 0o111 != 0)
}

pub(crate) fn write_share(files: &[ShareFile], root: &Path) -> io::Result<()> {
    write_files(files.iter().map(|(path, bytes, _)| (path, bytes)), root)?;
    for (path, _, executable) in files {
        if *executable {
            fs::set_permissions(root.join(path), fs::Permissions::from_mode(0o755))?;
        }
    }
    Ok(())
}

/// Write each file under `root`, creating its parents.
fn write_files(
    files: impl IntoIterator<Item = (impl AsRef<Path>, impl AsRef<[u8]>)>,
    root: &Path,
) -> io::Result<()> {
    for (path, contents) in files {
        let target = root.join(path);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(target, contents)?;
    }
    Ok(())
}

/// One file in a profile's `home/`: a seed for `$HOME`, copied only when
/// missing.
#[derive(Clone)]
pub struct Seed {
    /// The path under `$HOME`.
    pub path: PathBuf,
    pub contents: Vec<u8>,
    /// Kept in the home step's copy; a seed itself is written 0644.
    pub executable: bool,
}

/// One profile, as much of it as pinfold uses. Its files are its own.
pub struct Profile {
    pub name: String,
    pub(crate) built_in: bool,
    pub containerfile: Option<Vec<u8>>,
    /// The profile's `pinfold.toml`, which core does not read.
    pub config: Vec<u8>,
    pub home: Vec<Seed>,
    /// The `share/` files its image holds at [`SHARE_GUEST`].
    pub share: Vec<ShareFile>,
    /// Its `agents/Containerfile`, the agent stage's recipe.
    pub agents: Option<Vec<u8>>,
    /// Its `home.sh`, which `pinfold build`'s home step runs.
    pub home_script: Option<Vec<u8>>,
    /// `base`, which every other profile builds on.
    pub base: Option<Box<Profile>>,
}

impl Profile {
    /// The profile named `name`, with `base` beneath it unless it is
    /// `base`.
    pub fn load(name: &str) -> io::Result<Profile> {
        let mut profile = Self::link(name)?;
        // Only an image of its own carries share files or agents.
        if profile.containerfile.is_none()
            && (!profile.share.is_empty() || profile.agents.is_some())
        {
            let what = match profile.share.is_empty() {
                true => "agents/Containerfile",
                false => "share/ files",
            };
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("profile {name:?} has {what} but no Containerfile"),
            ));
        }
        if name == "base" {
            return Ok(profile);
        }
        let base = Self::load("base")
            .map_err(|error| io::Error::new(error.kind(), format!("profile {name:?}: {error}")))?;
        // A recipe FROMs `base`'s own image, which only a `base` with a
        // recipe has; a stale image under its name would go unrecorded.
        if profile.containerfile.is_some() && base.containerfile.is_none() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("profile {name:?} has a Containerfile, so base needs one too"),
            ));
        }
        profile.base = Some(Box::new(base));
        Ok(profile)
    }

    /// The profile named `name` alone, without `base`. A user directory
    /// under `~/.config/pinfold/profiles/<name>/` wins whole; only when no
    /// such directory exists does a built-in name fall back to its embedded
    /// copy.
    pub fn link(name: &str) -> io::Result<Profile> {
        check_name("profile", name)?;
        let root = user_dir()?.join(name);
        if root.is_dir() {
            return load_dir(name, &root);
        }
        Self::builtin(name).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "profile {name:?} has no directory {}",
                    crate::formatting::terminal_text(&root.to_string_lossy())
                ),
            )
        })
    }

    /// A user profile's directory; `None` for a built-in.
    pub fn dir(&self) -> io::Result<Option<PathBuf>> {
        (!self.built_in)
            .then(|| user_dir().map(|dir| dir.join(&self.name)))
            .transpose()
    }

    /// A named built-in alone, even when a user's profile overrides it.
    fn builtin(name: &str) -> Option<Profile> {
        let (containerfile, config, home, share, agents): (_, &[u8], &[(&str, &[u8])], _, _) =
            match name {
                "base" => (BASE, &[], &[], &[][..], None),
                "default" => (DEFAULT, CONFIG, HOME, SHARE, Some(AGENTS)),
                _ => return None,
            };
        Some(Profile {
            name: name.to_string(),
            built_in: true,
            containerfile: Some(containerfile.to_vec()),
            config: config.to_vec(),
            home: home
                .iter()
                .map(|(path, contents)| Seed {
                    path: PathBuf::from(path),
                    contents: contents.to_vec(),
                    executable: false,
                })
                .collect(),
            share: share
                .iter()
                .map(|(path, contents)| (path.to_string(), contents.to_vec(), false))
                .collect(),
            agents: agents.map(<[u8]>::to_vec),
            home_script: None,
            base: None,
        })
    }

    /// `base`, when this profile builds on it, then this profile.
    pub fn links(&self) -> Vec<&Profile> {
        self.base.as_deref().into_iter().chain([self]).collect()
    }

    /// The profile whose image this one uses: itself when it has a
    /// Containerfile, else `base` when that has one.
    pub fn recipe(&self) -> Option<&Profile> {
        self.links()
            .into_iter()
            .rev()
            .find(|profile| profile.containerfile.is_some())
    }

    /// The stable ref of this profile's own image.
    pub fn image_ref(&self) -> String {
        format!("localhost/pinfold/profile-{}:latest", self.name)
    }

    /// The stable ref a launch uses over the image `beneath`: its agent
    /// image when this profile has an agent recipe, else `beneath` itself.
    /// Only a profile with a Containerfile has one ([`Profile::load`]).
    pub fn launch_ref(&self, beneath: String) -> String {
        match self.agents {
            Some(_) => super::image::agents_ref(&beneath),
            None => beneath,
        }
    }
}

/// The built-in profiles' names.
pub const BUILT_IN: [&str; 2] = ["base", "default"];

/// The directory holding the user's profiles.
pub fn user_dir() -> io::Result<PathBuf> {
    Ok(dirs::config_dir()?.join("profiles"))
}

/// Hash all bundled inputs with their path/content boundaries preserved.
/// User overrides and extracted files do not enter this fingerprint.
pub fn builtin_hash() -> io::Result<String> {
    Ok(super::sha256_hex(serde_json::to_vec(&(
        BASE, DEFAULT, CONFIG, AGENTS, HOME, SHARE,
    ))?))
}

/// Read a profile from a user's directory.
fn load_dir(name: &str, root: &Path) -> io::Result<Profile> {
    let read = |file: &str| {
        let path = root.join(file);
        match fs::read(&path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            read => read.map(Some).map_err(|error| {
                io::Error::new(
                    error.kind(),
                    format!(
                        "profile {name:?}: read {}: {error}",
                        crate::formatting::terminal_text(&path.to_string_lossy())
                    ),
                )
            }),
        }
    };
    let containerfile = read("Containerfile")?;
    let config = read("pinfold.toml")?.unwrap_or_default();
    let home_dir = root.join("home");
    let mut home = Vec::new();
    if home_dir.is_dir() {
        files(&home_dir, &home_dir, &mut home)?;
    }
    let home = home
        .into_iter()
        .map(|path| {
            let full = home_dir.join(&path);
            Ok(Seed {
                contents: fs::read(&full)?,
                executable: executable(&full)?,
                path,
            })
        })
        .collect::<io::Result<_>>()?;
    Ok(Profile {
        name: name.to_string(),
        built_in: false,
        containerfile,
        config,
        home,
        share: read_share(&root.join("share"))?,
        agents: read("agents/Containerfile")?,
        home_script: read("home.sh")?,
        base: None,
    })
}

/// Every regular file under `dir`, at its path relative to `root`.
fn files(root: &Path, dir: &Path, found: &mut Vec<PathBuf>) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let path = entry.path();
        if file_type.is_dir() {
            files(root, &path, found)?;
        } else if file_type.is_file() {
            let relative = path
                .strip_prefix(root)
                .expect("a walked path stays under its root");
            found.push(relative.to_path_buf());
        }
    }
    Ok(())
}

/// Refuse a name that is not safe as a directory name: one path component
/// with no traversal. `what` names the kind of name, a profile or an image.
pub fn check_name(what: &str, name: &str) -> io::Result<()> {
    let mut bytes = name.bytes();
    let valid = bytes
        .next()
        .is_some_and(|first| first.is_ascii_lowercase() || first.is_ascii_digit())
        && bytes.all(|byte| {
            byte.is_ascii_lowercase()
                || byte.is_ascii_digit()
                || byte == b'-'
                || byte == b'_'
                || byte == b'.'
        });
    if valid {
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("{what} name {name:?} must start alphanumeric and hold only [a-z0-9._-]"),
    ))
}

/// Write one profile's files, for `profile new`.
pub fn write_profile(source: &Profile, target: &Path) -> io::Result<()> {
    if let Some(bytes) = &source.containerfile {
        fs::write(target.join("Containerfile"), bytes)?;
    }
    fs::write(target.join("pinfold.toml"), &source.config)?;
    let home = target.join("home");
    write_files(
        source.home.iter().map(|seed| (&seed.path, &seed.contents)),
        &home,
    )?;
    for seed in source.home.iter().filter(|seed| seed.executable) {
        fs::set_permissions(home.join(&seed.path), fs::Permissions::from_mode(0o755))?;
    }
    write_share(&source.share, &target.join("share"))?;
    if let Some(bytes) = &source.agents {
        write_files([("Containerfile", bytes)], &target.join("agents"))?;
    }
    if let Some(bytes) = &source.home_script {
        fs::write(target.join("home.sh"), bytes)?;
    }
    Ok(())
}
