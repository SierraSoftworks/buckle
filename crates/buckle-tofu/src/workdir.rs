//! The private directory a run happens in, and the user it belongs to.
//!
//! The agent runs as root, and a provider is a third party's program, so
//! OpenTofu runs as a user that owns nothing on the host but this directory.
//! The user has no name: its id is taken from a small range, one per run in
//! progress, so that two runs cannot read each other's files or environment
//! and a firewall rule can still name them all.

use crate::exec::User;
use buckle_core::task::Source;
use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};
use std::sync::{LazyLock, Mutex};

const PREFIX: &str = "buckle-stack-";

/// The first id runs use, and how many there are.
const FIRST_ID: u32 = 60800;
const IDS: u32 = 64;

static TAKEN: LazyLock<Mutex<BTreeSet<u32>>> = LazyLock::new(Default::default);

/// A user id held for one run.
struct Lease(u32);

impl Lease {
    fn take() -> Option<Lease> {
        let mut taken = TAKEN.lock().unwrap_or_else(|e| e.into_inner());
        let id = (FIRST_ID..FIRST_ID + IDS).find(|id| !taken.contains(id))?;
        taken.insert(id);
        Some(Lease(id))
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        TAKEN
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.0);
    }
}

/// A run's directory, removed when dropped.
pub(crate) struct WorkDir {
    path: PathBuf,
    /// `None` when the agent is not root, and so runs OpenTofu as itself.
    lease: Option<Lease>,
}

impl WorkDir {
    /// Creates the directory under `base`, which every user must be able to
    /// enter.
    pub fn create(base: &Path) -> buckle_core::Result<WorkDir> {
        let lease = if is_root() {
            Some(Lease::take().ok_or_else(|| {
                buckle_core::error::system(
                    format!("{IDS} stacks are already running on this host."),
                    &["Lower `parallel` on the host's runners."],
                )
            })?)
        } else {
            None
        };
        let path = base.join(format!("{PREFIX}{:016x}", rand::random::<u64>()));
        make_dir(&path).map_err(|e| failed(e, &path))?;
        let dir = WorkDir { path, lease };
        make_dir(&dir.home()).map_err(|e| failed(e, &dir.path))?;
        Ok(dir)
    }

    /// OpenTofu's home and temporary directory.
    pub fn home(&self) -> PathBuf {
        self.path.join("home")
    }

    /// Where the repository's files lie, laid out as in the repository.
    pub fn repo(&self) -> PathBuf {
        self.path.join("repo")
    }

    pub fn user(&self) -> Option<User> {
        let id = self.lease.as_ref()?.0;
        Some(User { uid: id, gid: id })
    }

    /// Copies `files` from `source` into [`WorkDir::repo`].
    pub async fn copy(&self, source: &dyn Source, files: &[PathBuf]) -> buckle_core::Result<()> {
        for file in files {
            let content = source.read(file).await?.ok_or_else(|| {
                buckle_core::error::system(
                    format!("The revision's file {} is gone.", file.display()),
                    &["Run the stack again; the revision is fetched anew."],
                )
            })?;
            self.write(file, &content)?;
        }
        Ok(())
    }

    /// Writes one file of the repository. A script (`#!`) is executable, as
    /// a bundle keeps no modes.
    pub fn write(&self, file: &Path, content: &[u8]) -> buckle_core::Result<()> {
        let plain = file.components().all(|c| matches!(c, Component::Normal(_)));
        if !plain {
            return Err(buckle_core::error::system(
                format!("The path {} leaves the repository.", file.display()),
                &["Please report this."],
            ));
        }
        let path = self.repo().join(file);
        let mut dir = self.repo();
        let mut write = || -> std::io::Result<()> {
            make_dir(&dir)?;
            for part in file.parent().into_iter().flat_map(Path::components) {
                dir.push(part);
                make_dir(&dir)?;
            }
            std::fs::write(&path, content)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = if content.starts_with(b"#!") {
                    0o700
                } else {
                    0o600
                };
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode))?;
            }
            Ok(())
        };
        write().map_err(|e| failed(e, &path))
    }

    /// Gives the directory to the user OpenTofu runs as. The files are given
    /// first and the directory itself last, so that user never shares one
    /// with the agent while it still writes there.
    pub fn hand_over(&self) -> buckle_core::Result<()> {
        #[cfg(unix)]
        if let Some(user) = self.user() {
            own(&self.path, user).map_err(|e| failed(e, &self.path))?;
        }
        Ok(())
    }
}

impl Drop for WorkDir {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_dir_all(&self.path) {
            tracing::warn!(path = %self.path.display(), %error, "a stack's working directory was left behind");
        }
    }
}

/// Removes the directories that runs of an earlier agent left under `base`.
/// Called before the first run, since it cannot tell a live one.
pub fn sweep(base: &Path) {
    for entry in std::fs::read_dir(base).into_iter().flatten().flatten() {
        let ours = entry.file_name().to_string_lossy().starts_with(PREFIX)
            && entry.file_type().is_ok_and(|t| t.is_dir());
        #[cfg(unix)]
        let ours = ours && {
            use std::os::unix::fs::MetadataExt;
            let uid = entry.metadata().map(|m| m.uid()).unwrap_or(u32::MAX);
            uid == nix::unistd::geteuid().as_raw() || (FIRST_ID..FIRST_ID + IDS).contains(&uid)
        };
        if ours && let Err(error) = std::fs::remove_dir_all(entry.path()) {
            tracing::warn!(path = %entry.path().display(), %error, "an old stack directory could not be removed");
        }
    }
}

/// Creates a directory only its owner can enter; one that exists is fine
/// below the run's own.
fn make_dir(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    let made = {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new().mode(0o700).create(path)
    };
    #[cfg(not(unix))]
    let made = std::fs::create_dir(path);
    match made {
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && path.is_dir() => Ok(()),
        other => other,
    }
}

#[cfg(unix)]
fn own(path: &Path, user: User) -> std::io::Result<()> {
    if path.symlink_metadata()?.is_dir() {
        for entry in std::fs::read_dir(path)? {
            own(&entry?.path(), user)?;
        }
    }
    std::os::unix::fs::lchown(path, Some(user.uid), Some(user.gid))
}

fn is_root() -> bool {
    #[cfg(unix)]
    return nix::unistd::geteuid().is_root();
    #[cfg(not(unix))]
    return false;
}

fn failed(e: std::io::Error, path: &Path) -> buckle_core::Error {
    buckle_core::error::wrap_system(
        e,
        format!("{} could not be written for a stack's run.", path.display()),
        &["Check that the host's disk has room."],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_directory_goes_with_its_run() {
        let base = tempfile::tempdir().unwrap();
        let dir = WorkDir::create(base.path()).unwrap();
        dir.write(Path::new("terraform/dns/main.tf"), b"").unwrap();
        assert!(dir.repo().join("terraform/dns/main.tf").is_file());
        assert!(dir.write(Path::new("../x"), b"").is_err());
        let path = dir.path.clone();
        drop(dir);
        assert!(!path.exists());
    }

    #[test]
    fn a_sweep_takes_only_run_directories() {
        let base = tempfile::tempdir().unwrap();
        for name in ["buckle-stack-1", "other"] {
            std::fs::create_dir(base.path().join(name)).unwrap();
        }
        sweep(base.path());
        assert!(!base.path().join("buckle-stack-1").exists());
        assert!(base.path().join("other").exists());
    }

    #[test]
    fn two_runs_never_share_a_user() {
        let (a, b) = (Lease::take().unwrap(), Lease::take().unwrap());
        assert_ne!(a.0, b.0);
    }
}
