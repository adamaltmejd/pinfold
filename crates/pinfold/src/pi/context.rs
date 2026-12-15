//! The project: its root folder, and whether Git crosses it.

use crate::core::process::CommandGuard;

use std::io;
use std::path::{Path, PathBuf};

use crate::pi::state::canonical;

pub struct Context {
    pub root: PathBuf,
    pub repository: bool,
    pub(crate) worktree: Option<PathBuf>,
}

impl Context {
    /// Select a root without interpreting pointers or configuration. Admission
    /// checks the owner's roots before validating a candidate's worktree metadata.
    pub(crate) fn candidate(cwd: &Path) -> io::Result<Self> {
        let cwd = canonical(cwd)?;
        for ancestor in cwd.ancestors() {
            let directory = open_directory(ancestor, Path::new(""))?;
            if ancestor.file_name().is_some_and(|name| name == ".git")
                || (matches!(
                    marker(&directory, "HEAD")?,
                    Some(nix::libc::S_IFREG | nix::libc::S_IFLNK)
                ) && matches!(
                    marker(&directory, "objects")?,
                    Some(nix::libc::S_IFDIR | nix::libc::S_IFLNK)
                ) && matches!(
                    marker(&directory, "refs")?,
                    Some(nix::libc::S_IFDIR | nix::libc::S_IFLNK)
                ))
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "project-in-git: refusing to run inside a git directory",
                ));
            }
            match marker(&directory, ".git")? {
                Some(nix::libc::S_IFDIR) => {
                    return Ok(Self {
                        root: ancestor.to_path_buf(),
                        repository: true,
                        worktree: None,
                    });
                }
                Some(nix::libc::S_IFREG) => {
                    for parent in ancestor.ancestors().skip(1) {
                        let directory = open_directory(parent, Path::new(""))?;
                        if marker(&directory, ".git")? == Some(nix::libc::S_IFDIR) {
                            return Ok(Self {
                                root: parent.to_path_buf(),
                                repository: true,
                                worktree: Some(ancestor.to_path_buf()),
                            });
                        }
                    }
                    return Err(worktree_error());
                }
                Some(_) => return Err(worktree_error()),
                None => {}
            }
        }
        Ok(Self {
            root: cwd,
            repository: false,
            worktree: None,
        })
    }

    /// Discovery reads metadata only; linked worktrees are refused.
    pub fn discover(cwd: &Path) -> io::Result<Self> {
        let context = Self::candidate(cwd)?;
        context.check_worktree()?;
        Ok(context)
    }

    pub(crate) fn check_worktree(&self) -> io::Result<()> {
        if self.worktree.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "worktree: a project box has no copy of this worktree; run pinfold from the main checkout",
            ));
        }
        Ok(())
    }

    /// Launches must verify a discovered repository before creating state.
    pub fn verify(&self) -> io::Result<()> {
        self.check_worktree()?;
        if !self.repository {
            return Ok(());
        }
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(&self.root)
            .args(["rev-parse", "--show-toplevel"])
            .stdin(std::process::Stdio::null())
            .output_guarded()?;
        if output.status.success()
            && let Ok(top) = std::str::from_utf8(&output.stdout)
        {
            let top = Path::new(top.strip_suffix('\n').unwrap_or(top));
            if canonical(top)? == self.root {
                return Ok(());
            }
        }
        Err(io::Error::other(
            "git-discovery: Git could not verify the project root",
        ))
    }
}

fn marker(directory: &std::os::fd::OwnedFd, name: &str) -> io::Result<Option<nix::libc::mode_t>> {
    match nix::sys::stat::fstatat(directory, name, nix::fcntl::AtFlags::AT_SYMLINK_NOFOLLOW) {
        Ok(metadata) => Ok(Some(metadata.st_mode & nix::libc::S_IFMT)),
        Err(nix::errno::Errno::ENOENT) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn worktree_error() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "worktree: .git is not a directory; run pinfold from the main checkout",
    )
}

fn open_directory(root: &Path, relative: &Path) -> io::Result<std::os::fd::OwnedFd> {
    use nix::fcntl::{OFlag, open, openat};
    use nix::sys::stat::Mode;
    let flags = OFlag::O_SEARCH | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
    let mut directory = open(root, flags, Mode::empty()).map_err(|_| worktree_error())?;
    for component in relative.components() {
        let std::path::Component::Normal(name) = component else {
            return Err(worktree_error());
        };
        directory = openat(&directory, name, flags, Mode::empty()).map_err(|_| worktree_error())?;
    }
    Ok(directory)
}
