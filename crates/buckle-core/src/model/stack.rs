//! `stacks/<name>/stack.yaml`: a Terraform root module Buckle plans and
//! applies as one unit, and `fleet.runners`: the hosts that may run them.
//! The `.tf` files beside `stack.yaml` stay an ordinary root module; the
//! file only says where the stack runs, what it needs and what it is given.
//! A stack's identity is read as `stack.*`, never `host.*` or `cluster.*`.

use super::{ApprovalPolicy, HealthDecl, Layer, Need};
use crate::Filter;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// `stack.yaml`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StackConfig {
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// The runner (`fleet.runners`) that plans and applies the stack.
    pub runner: String,
    /// Stacks (bare or `stack:NAME`), workloads, modules and groups that
    /// must apply before this one. The stacks whose outputs it reads are
    /// needed without being listed.
    #[serde(default)]
    pub needs: Vec<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    /// Read as `stack.labels.*` in phase selectors and groups: scalars, kept
    /// in the repository only.
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub labels: IndexMap<String, serde_yaml::Value>,
    /// The root module's input variables, by name.
    #[serde(default)]
    pub vars: IndexMap<String, serde_yaml::Value>,
    /// Environment of the OpenTofu process (provider credentials), over the
    /// runner's.
    #[serde(default)]
    pub env: IndexMap<String, String>,
    /// The token the server signs for each run, for a cloud that trusts it
    /// in place of a stored credential.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<StackIdentity>,
    /// When a plan waits for an operator; the stricter of this and the
    /// phase's `approval` holds.
    #[serde(default)]
    pub approval: StackApproval,
    /// Checks run by the runner once the stack has applied.
    #[serde(default)]
    pub health: Vec<HealthDecl>,
    /// How long a rollout watches the stack after a run that changed it
    /// (else one health reading).
    #[serde(default, with = "humantime_serde")]
    pub bake: Option<Duration>,
    #[serde(default)]
    pub timeouts: StackTimeouts,
    #[serde(default)]
    pub watch: StackWatch,
    #[serde(default)]
    pub removal: StackRemoval,
}

impl StackConfig {
    pub fn parse(yaml: &str) -> crate::Result<Self> {
        use crate::error::HumanizableResult;
        serde_yaml::from_str(yaml).to_human_error()
    }

    /// The `needs` edges as written, parsed.
    pub fn needs(&self) -> Vec<Need> {
        self.needs
            .iter()
            .map(|n| Need::parse(n, Layer::Stack))
            .collect()
    }

    /// The labels as selector values (`stack.labels.*`).
    pub fn selector_labels(&self) -> crate::selectors::Labels {
        self.labels
            .iter()
            .filter_map(|(k, v)| Some((k.clone(), serde_json::to_value(v).ok()?)))
            .collect()
    }
}

/// `identity`: a token that says which stack runs, read as
/// `{{ identity.token }}` in the stack's `env`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StackIdentity {
    /// Whom the token is for (its `aud`), as the cloud expects it.
    pub audience: String,
}

/// `fleet.stacks`: what holds for every stack.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StacksSection {
    /// The declared secret every stack's state and plans are encrypted with,
    /// by the runner: the server and the bucket hold ciphertext only. State
    /// cannot be read again without it.
    pub state_key: String,
}

/// When a stack's plan needs an operator. There is no `auto`: Terraform
/// cannot undo a delete, so one always asks, even in a phase that does not.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StackApproval {
    /// A plan that deletes or replaces something.
    #[default]
    IfDestructive,
    /// Every plan that changes something.
    Required,
}

impl StackApproval {
    /// The policy that holds in a phase whose own is `phase`: the stricter.
    pub fn in_phase(self, phase: ApprovalPolicy) -> ApprovalPolicy {
        match (self, phase) {
            (StackApproval::Required, _) | (_, ApprovalPolicy::Required) => {
                ApprovalPolicy::Required
            }
            _ => ApprovalPolicy::IfDestructive,
        }
    }
}

/// What happens to the stack's resources when it leaves the repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StackRemoval {
    /// They stay, and the state is archived.
    #[default]
    Keep,
    /// They are destroyed, once an operator approves.
    Destroy,
}

/// How long OpenTofu may take before it is interrupted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct StackTimeouts {
    #[serde(with = "humantime_serde")]
    pub plan: Duration,
    #[serde(with = "humantime_serde")]
    pub apply: Duration,
}

impl Default for StackTimeouts {
    fn default() -> Self {
        Self {
            plan: Duration::from_secs(15 * 60),
            apply: Duration::from_secs(60 * 60),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct StackWatch {
    /// How often the runner compares the stack with what exists. Drift is
    /// reported, never corrected.
    #[serde(with = "humantime_serde")]
    pub drift: Duration,
}

impl Default for StackWatch {
    fn default() -> Self {
        Self {
            drift: Duration::from_secs(24 * 60 * 60),
        }
    }
}

/// One entry of `fleet.runners`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunnerDecl {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// Which hosts may run the stacks, and so receive their credentials: a
    /// trust selector (it reads `host.id`, verified tags and reserved labels
    /// only).
    pub hosts: Filter,
    /// How many stacks run at once.
    #[serde(default = "RunnerDecl::default_parallel")]
    pub parallel: u32,
    /// What every stack on the runner waits for, written as a module writes
    /// its `needs`: the module that installs OpenTofu, say.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub needs: Vec<String>,
    /// Environment every stack on the runner gets.
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub env: IndexMap<String, String>,
}

impl RunnerDecl {
    fn default_parallel() -> u32 {
        1
    }

    pub fn needs(&self) -> Vec<Need> {
        self.needs
            .iter()
            .map(|n| Need::parse(n, Layer::Module))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    #[test]
    fn a_minimal_stack_is_cautious() {
        let stack = StackConfig::parse("name: dns\nrunner: home\n").unwrap();
        assert_eq!(stack.approval, StackApproval::IfDestructive);
        assert_eq!(stack.removal, StackRemoval::Keep);
        assert_eq!(stack.watch.drift, Duration::from_secs(86400));
    }

    #[test]
    fn a_full_stack_parses() {
        let stack = StackConfig::parse(
            r#"
name: site
runner: home
labels: { tier: infra }
needs: [dns, 'workload:grey', 'module:opentofu']
vars: { zone_id: '{{ stacks.dns.outputs.zone_id }}', records: [a, b] }
env: { ARM_OIDC_TOKEN: '{{ identity.token }}' }
identity: { audience: 'api://AzureADTokenExchange' }
approval: required
removal: destroy
timeouts: { apply: 2h }
watch: { drift: 6h }
health:
  - http: { url: 'https://example.com' }
"#,
        )
        .unwrap();
        assert_eq!(
            stack.needs(),
            vec![
                Need::Stack("dns".into()),
                Need::Workload("grey".into()),
                Need::Module("opentofu".into())
            ]
        );
        assert_eq!(stack.timeouts.apply, Duration::from_secs(7200));
        assert_eq!(stack.timeouts.plan, StackTimeouts::default().plan);
        assert_eq!(stack.selector_labels()["tier"], "infra");
    }

    #[rstest]
    #[case::no_runner("name: dns\n")]
    #[case::auto_approval("name: dns\nrunner: home\napproval: auto\n")]
    #[case::no_audience("name: dns\nrunner: home\nidentity: {}\n")]
    #[case::unknown_key("name: dns\nrunner: home\nwhen: 'true'\n")]
    fn a_stack_is_rejected(#[case] yaml: &str) {
        assert!(StackConfig::parse(yaml).is_err());
    }

    #[rstest]
    #[case(
        StackApproval::IfDestructive,
        ApprovalPolicy::Auto,
        ApprovalPolicy::IfDestructive
    )]
    #[case(
        StackApproval::IfDestructive,
        ApprovalPolicy::Required,
        ApprovalPolicy::Required
    )]
    #[case(
        StackApproval::Required,
        ApprovalPolicy::Auto,
        ApprovalPolicy::Required
    )]
    fn the_stricter_approval_holds(
        #[case] stack: StackApproval,
        #[case] phase: ApprovalPolicy,
        #[case] expected: ApprovalPolicy,
    ) {
        assert_eq!(stack.in_phase(phase), expected);
    }
}
