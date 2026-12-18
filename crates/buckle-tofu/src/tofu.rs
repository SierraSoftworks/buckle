//! Finding the host's OpenTofu.

use semver::Version;
use std::path::{Path, PathBuf};

/// The oldest OpenTofu a stack runs with; what `tests/opentofu.rs` covers
/// has been checked against it.
pub const MINIMUM: Version = Version::new(1, 10, 0);

/// Where packages and `github.release` put it, for an agent whose service
/// has a short `PATH`.
const WELL_KNOWN: &[&str] = &["/usr/local/bin", "/usr/bin", "/opt/homebrew/bin"];

/// An OpenTofu installed on the host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tofu {
    pub path: PathBuf,
    pub version: Version,
}

impl Tofu {
    /// The host's OpenTofu, by `PATH` and then the usual places. An error
    /// says what a stack waits for: it is missing, or too old.
    pub async fn find() -> buckle_core::Result<Tofu> {
        let name = if cfg!(windows) { "tofu.exe" } else { "tofu" };
        let path = std::env::var_os("PATH").unwrap_or_default();
        let found = std::env::split_paths(&path)
            .chain(WELL_KNOWN.iter().map(PathBuf::from))
            .map(|dir| dir.join(name))
            .find(|p| p.is_file());
        match found {
            Some(path) => Self::at(&path).await,
            None => Err(buckle_core::error::user(
                "OpenTofu is not installed on this host.",
                &[
                    "Install it with a module (a `github.release` task, say) and list that module in the runner's `needs`.",
                ],
            )),
        }
    }

    /// The OpenTofu at `path`.
    pub async fn at(path: &Path) -> buckle_core::Result<Tofu> {
        let output = tokio::process::Command::new(path)
            .args(["version", "-json"])
            .env("CHECKPOINT_DISABLE", "1")
            .kill_on_drop(true)
            .output();
        let output = tokio::time::timeout(std::time::Duration::from_secs(30), output)
            .await
            .map_err(|_| unusable(path, "it did not answer within 30 seconds"))?
            .map_err(|e| unusable(path, &e.to_string()))?;
        let version = version(&output.stdout)
            .ok_or_else(|| unusable(path, "it did not say which version it is"))?;
        if version < MINIMUM {
            return Err(buckle_core::error::user(
                format!(
                    "The OpenTofu at {} is version {version}, and stacks need {MINIMUM} or later.",
                    path.display()
                ),
                &["Raise the version in the module that installs it."],
            ));
        }
        Ok(Tofu {
            path: path.to_owned(),
            version,
        })
    }
}

/// `terraform_version` of `tofu version -json`.
fn version(output: &[u8]) -> Option<Version> {
    let json: serde_json::Value = serde_json::from_slice(output).ok()?;
    Version::parse(json.get("terraform_version")?.as_str()?).ok()
}

fn unusable(path: &Path, why: &str) -> buckle_core::Error {
    buckle_core::error::user(
        format!("The OpenTofu at {} cannot be used: {why}.", path.display()),
        &["Run `tofu version` on the host to see what is wrong with it."],
    )
}
