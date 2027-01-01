//! Units of the `terraform` driver, and the targets they run on. A unit is
//! an ordinary root module with a `unit.yaml` beside its `.tf` files, which
//! says what it needs and what it is given.

use super::{ApprovalPolicy, DriftPolicy, HealthDecl, Need};
use crate::Filter;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// `terraform/ID/unit.yaml`.
#[derive(Debug, Clone, Serialize)]
pub struct StackConfig {
    /// The unit's id.
    pub name: String,
    pub description: String,
    pub labels: IndexMap<String, serde_yaml::Value>,
    /// Selects the one target the stack runs on. Absent: the fleet's only
    /// `terraform` target.
    pub when: Option<Filter>,
    /// The target `when` selects; empty when it does not select exactly one.
    pub runner: String,
    /// Units and groups that must apply before this one. The units whose
    /// outputs it reads are needed without being listed.
    pub needs: Vec<Need>,
    /// The root module's input variables, by name.
    pub vars: IndexMap<String, serde_yaml::Value>,
    /// Environment of the OpenTofu process (provider credentials), over the
    /// target's.
    pub env: IndexMap<String, String>,
    /// The token the server signs for each run, for a cloud that trusts it
    /// in place of a stored credential.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub identity: Option<StackIdentity>,
    /// When a plan waits for an operator; the stricter of this and the
    /// phase's `approval` holds.
    pub approval: StackApproval,
    /// Checks run by the plugin once the stack has applied.
    pub health: Vec<HealthDecl>,
    /// How long a rollout watches the stack after a run that changed it
    /// (else one health reading).
    #[serde(with = "humantime_serde")]
    pub bake: Option<Duration>,
    pub timeouts: StackTimeouts,
    pub watch: StackWatch,
    pub drift: Option<DriftPolicy>,
    pub removal: StackRemoval,
}

/// `identity`: a token that says which stack runs, read as
/// `{{ identity.token }}` in the stack's `env`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StackIdentity {
    /// Whom the token is for (its `aud`), as the cloud expects it.
    pub audience: String,
}

/// `fleet.state`: how the state drivers keep on the server is protected.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StateSection {
    /// The declared secret every unit's state and plans are encrypted with,
    /// by the plugin: the server and the bucket hold ciphertext only. State
    /// cannot be read again without it.
    pub key: String,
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

/// A `terraform` target: where stacks run.
#[derive(Debug, Clone)]
pub struct RunnerDecl {
    pub description: String,
    /// Read as `target.labels.*`.
    pub labels: IndexMap<String, serde_yaml::Value>,
    /// Which hosts may run the stacks, and so receive their credentials: a
    /// trust selector. `None`: none may.
    pub served_by: Option<Filter>,
    /// What every stack on the target waits for; a host unit (the one that
    /// installs OpenTofu, say) is waited for where the target's plugin runs.
    pub needs: Vec<Need>,
    /// How many stacks run at once.
    pub parallel: u32,
    /// Environment every stack on the target gets.
    pub env: IndexMap<String, String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Driver;
    use rstest::rstest;

    #[test]
    fn a_minimal_stack_is_cautious() {
        let stack = StackConfig::parse("s", "").unwrap();
        assert_eq!(stack.approval, StackApproval::IfDestructive);
        assert_eq!(stack.removal, StackRemoval::Keep);
        assert_eq!(stack.watch.drift, Duration::from_secs(86400));
    }

    #[test]
    fn a_full_stack_parses() {
        let stack = StackConfig::parse(
            "s",
            r#"labels: { tier: infra }
needs: [terraform/dns, 'nomad/grey', 'host/opentofu']
vars: { zone_id: "{{ units['terraform/dns'].outputs.zone_id }}", records: [a, b] }
approval: required
removal: purge
drift: { every: 6h }
health:
  - http: { url: 'https://example.com' }
spec:
  env: { ARM_OIDC_TOKEN: '{{ identity.token }}' }
  identity: { audience: 'api://AzureADTokenExchange' }
  timeouts: { apply: 2h }
"#,
        )
        .unwrap();
        assert_eq!(
            stack.needs,
            vec![
                Need::unit(Driver::Terraform, "dns"),
                Need::unit(Driver::Nomad, "grey"),
                Need::unit(Driver::Host, "opentofu")
            ]
        );
        assert_eq!(stack.timeouts.apply, Duration::from_secs(7200));
        assert_eq!(stack.timeouts.plan, StackTimeouts::default().plan);
        assert_eq!(stack.watch.drift, Duration::from_secs(6 * 3600));
    }

    #[rstest]
    #[case::a_runner("runner: home\n")]
    #[case::auto_approval("approval: auto\n")]
    #[case::no_audience("spec:\n  identity: {}\n")]
    #[case::unclear_removal("removal: remove\n")]
    #[case::several_targets("parallel: 2\n")]
    fn a_stack_is_rejected(#[case] yaml: &str) {
        assert!(StackConfig::parse("s", yaml).is_err());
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
