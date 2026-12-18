//! The `opentofu` fact, by which the server knows which hosts can run a
//! stack.

use crate::Tofu;
use async_trait::async_trait;
use buckle_core::Result;
use buckle_core::facts::FactProvider;
use buckle_core::task::Cx;
use serde_json::{Value, json};

/// The OpenTofu that Terraform stacks run with on this host.
///
/// Keys: `version` and `path`. `null` when the host has none.
pub struct OpenTofuFacts;

#[async_trait]
impl FactProvider for OpenTofuFacts {
    const NAME: &'static str = "opentofu";
    const DESCRIPTION: &'static str =
        "The OpenTofu that Terraform stacks run with on this host (null when there is none).";

    #[tracing::instrument(name = "facts.opentofu", skip_all)]
    async fn collect(&self, _cx: &Cx) -> Result<Value> {
        let Some(path) = Tofu::path() else {
            return Ok(Value::Null);
        };
        let tofu = Tofu::at(&path).await?;
        Ok(json!({
            "version": tofu.version.to_string(),
            "path": tofu.path.to_string_lossy(),
        }))
    }
}

buckle_core::register_facts!(OpenTofuFacts);
