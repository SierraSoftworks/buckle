//! Finding the host's OpenTofu.

use buckle_core::stacks::MINIMUM_OPENTOFU;
use semver::Version;
use std::path::{Path, PathBuf};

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
    /// The host's OpenTofu, once it can run a stack. An error says what the
    /// stack waits for: it is missing, or too old.
    pub async fn find() -> buckle_core::Result<Tofu> {
        let Some(path) = Self::path() else {
            return Err(buckle_core::error::user(
                "OpenTofu is not installed on this host.",
                &[
                    "Install it with a module (a `github.release` task, say) and list that module in the runner's `needs`.",
                ],
            ));
        };
        let tofu = Self::at(&path).await?;
        if tofu.version < MINIMUM_OPENTOFU {
            return Err(buckle_core::error::user(
                format!(
                    "The OpenTofu at {} is version {}, and stacks need {MINIMUM_OPENTOFU} or later.",
                    path.display(),
                    tofu.version
                ),
                &["Raise the version in the module that installs it."],
            ));
        }
        Ok(tofu)
    }

    /// Where the host's OpenTofu is: what `BUCKLE_TOFU` names, else by
    /// `PATH` and then the usual places.
    pub(crate) fn path() -> Option<PathBuf> {
        if let Some(path) = std::env::var_os("BUCKLE_TOFU").filter(|p| !p.is_empty()) {
            return Some(path.into());
        }
        let name = if cfg!(windows) { "tofu.exe" } else { "tofu" };
        let path = std::env::var_os("PATH").unwrap_or_default();
        std::env::split_paths(&path)
            .chain(WELL_KNOWN.iter().map(PathBuf::from))
            .map(|dir| dir.join(name))
            .find(|p| p.is_file())
    }

    /// The OpenTofu at `path`, whatever its version.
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
