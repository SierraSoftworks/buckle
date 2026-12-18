//! How a Terraform stack stands, in one state for its row and its page; its
//! resources by module; and its outputs written the way HCL would.

use std::collections::BTreeMap;

use buckle_api::{
    HealthSummary, HostRolloutState, LiveEvent, PlanGroup, StackOutputView, StackReader,
    StackReaderKind, StackSummary, TargetKind,
};
use serde_json::Value;

use super::format::count;
use super::tone::{Tone, host_state_label, host_state_tone};
use super::units;

/// The one thing to know about a stack. In sync has no tone: a list shows
/// only the unusual as a pill.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Standing {
    pub what: What,
    pub tone: Option<Tone>,
    pub label: String,
    /// What the label leaves out.
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum What {
    /// The run that holds its lock lost its host.
    Stranded,
    NeedsApproval,
    /// A rollout is on it, or stopped at it.
    InRollout,
    NoRunner,
    Failing,
    /// It left the repository, and no rollout has let go of it yet.
    Leaving,
    Drifted,
    NoState,
    InSync,
}

impl Standing {
    fn new(what: What, tone: Tone, label: &str, detail: Option<String>) -> Self {
        Self {
            what,
            tone: Some(tone),
            label: label.to_owned(),
            detail,
        }
    }

    pub fn attention(&self) -> bool {
        !matches!(self.what, What::InSync | What::NoState)
            && !matches!(self.tone, Some(Tone::Active | Tone::Neutral))
    }
}

/// `4 resources changed outside Buckle`.
pub fn drift_text(n: usize) -> String {
    format!(
        "{} changed outside Buckle",
        count(n, "resource", "resources")
    )
}

/// The worst of what there is to say about `s`.
pub fn standing(s: &StackSummary) -> Standing {
    use HostRolloutState as S;
    if let Some(lock) = &s.lock
        && !lock.online
        && !lock.finished
    {
        let doing = match lock.operation.as_str() {
            "import" => "importing its state",
            _ => "applying it",
        };
        let detail = format!("{} went offline while {doing}", lock.host);
        return Standing::new(What::Stranded, Tone::Danger, "locked", Some(detail));
    }
    let entry = s.rollout.as_ref().map(|r| &r.entry);
    if entry.is_some_and(|e| e.needs_approval) {
        return Standing::new(What::NeedsApproval, Tone::Info, "needs approval", None);
    }
    if let Some(e) = entry
        && !matches!(e.state, S::Pending | S::Planned | S::Healthy | S::Skipped)
    {
        return Standing::new(
            What::InRollout,
            host_state_tone(e.state),
            host_state_label(e.state),
            e.error.clone(),
        );
    }
    if let Some(why) = &s.waiting {
        return Standing::new(What::NoRunner, Tone::Warn, "no runner", Some(why.clone()));
    }
    if s.health == HealthSummary::Failing {
        return Standing::new(What::Failing, Tone::Danger, "failing", None);
    }
    if !s.declared {
        return Standing::new(
            What::Leaving,
            Tone::Neutral,
            "removed",
            Some("no longer in the repository".into()),
        );
    }
    if !s.drift.is_empty() {
        return Standing::new(
            What::Drifted,
            Tone::Warn,
            "drifted",
            Some(drift_text(s.drift.len())),
        );
    }
    if s.state.is_none() && s.applied_revision.is_none() {
        return Standing::new(What::NoState, Tone::Neutral, "no state", None);
    }
    Standing {
        what: What::InSync,
        tone: None,
        label: "in sync".into(),
        detail: None,
    }
}

/// What an operator can do to a stack.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StackAction {
    /// Opens the rollout, where the plan to approve is.
    Approve,
    Unlock,
    CheckDrift,
    /// The whole fleet's, since a stack has none of its own.
    Reapply,
    PushState,
}

impl StackAction {
    pub fn label(self) -> &'static str {
        match self {
            StackAction::Approve => "Approve…",
            StackAction::Unlock => "Unlock…",
            StackAction::CheckDrift => "Check drift",
            StackAction::Reapply => "Re-apply…",
            StackAction::PushState => "Give it a state…",
        }
    }
}

/// The actions that fit where `s` stands, the likeliest first.
pub fn actions(s: &StackSummary) -> Vec<StackAction> {
    use StackAction as A;
    let what = standing(s).what;
    let checkable = s.applied_revision.is_some() && s.host.is_some() && s.waiting.is_none();
    let mut out = Vec::new();
    match what {
        What::NeedsApproval => out.push(A::Approve),
        What::Stranded => out.push(A::Unlock),
        What::Drifted => out.push(A::Reapply),
        _ => {}
    }
    if s.state.is_none() && s.declared {
        out.push(A::PushState);
    }
    if checkable {
        out.push(A::CheckDrift);
    }
    if s.applied_revision.is_some() && s.rollout.is_none() && !out.contains(&A::Reapply) {
        out.push(A::Reapply);
    }
    // A lock is taken away only where nothing says its run is going on.
    if s.lock.as_ref().is_some_and(|l| l.finished) {
        out.push(A::Unlock);
    }
    out
}

/// Whether a stacks page has to fetch again for `event`.
pub fn changes_stacks(event: &LiveEvent) -> bool {
    match event {
        LiveEvent::StackChanged { .. } => true,
        LiveEvent::RolloutHostChanged { host, .. } => host.kind == TargetKind::Stack,
        LiveEvent::RolloutChanged { rollout } => super::tone::rollout_finished(rollout.state),
        _ => false,
    }
}

pub fn search_matches(s: &StackSummary, q: &str) -> bool {
    let q = q.trim().to_lowercase();
    [&s.name, &s.info.description, &s.info.runner]
        .into_iter()
        .chain(&s.info.tags)
        .any(|t| t.to_lowercase().contains(&q))
}

/// A resource, by its address inside its module.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resource {
    /// `cloudflare_dns_record.mx["a"]`.
    pub name: String,
    pub address: String,
}

/// A module's resources; those of the root module have an empty `module`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleResources {
    pub module: String,
    pub resources: Vec<Resource>,
}

impl ModuleResources {
    /// `14 cloudflare_dns_record, 1 cloudflare_zone`: the most first.
    pub fn kinds(&self) -> String {
        let mut kinds: BTreeMap<&str, usize> = BTreeMap::new();
        for r in &self.resources {
            let kind = r.name.split('.').next().unwrap_or(&r.name);
            *kinds.entry(kind).or_default() += 1;
        }
        let mut kinds: Vec<_> = kinds.into_iter().collect();
        kinds.sort_by_key(|(kind, n)| (std::cmp::Reverse(*n), *kind));
        let parts: Vec<String> = kinds.iter().map(|(k, n)| format!("{n} {k}")).collect();
        parts.join(", ")
    }
}

/// Where an address leaves its module: `module.a["x.y"].aws_s3.b` splits
/// after the instance key, whose dots are not separators.
fn split_module(address: &str) -> (&str, &str) {
    let mut at = 0;
    while address[at..].starts_with("module.") {
        let (mut quoted, mut escaped, mut end) = (false, false, None);
        for (i, c) in address[at + "module.".len()..].char_indices() {
            match c {
                _ if escaped => escaped = false,
                '\\' if quoted => escaped = true,
                '"' => quoted = !quoted,
                '.' if !quoted => {
                    end = Some(at + "module.".len() + i + 1);
                    break;
                }
                _ => {}
            }
        }
        match end {
            Some(e) => at = e,
            None => break,
        }
    }
    (address[..at].trim_end_matches('.'), &address[at..])
}

/// The resources whose address contains `q`, by module, the root's first.
pub fn by_module(addresses: &[String], q: &str) -> Vec<ModuleResources> {
    let q = q.trim().to_lowercase();
    let mut modules: BTreeMap<&str, Vec<Resource>> = BTreeMap::new();
    for address in addresses {
        if !address.to_lowercase().contains(&q) {
            continue;
        }
        let (module, name) = split_module(address);
        modules.entry(module).or_default().push(Resource {
            name: name.to_owned(),
            address: address.clone(),
        });
    }
    modules
        .into_iter()
        .map(|(module, resources)| ModuleResources {
            module: module.to_owned(),
            resources,
        })
        .collect()
}

/// What the plan of `s` in the rollout in progress does to each address.
pub fn planned(s: &StackSummary, plans: &[PlanGroup]) -> BTreeMap<String, String> {
    use buckle_api::{DiffKind, StepOutcome};
    let Some(rollout) = &s.rollout else {
        return BTreeMap::new();
    };
    if matches!(
        rollout.entry.state,
        HostRolloutState::Healthy | HostRolloutState::Skipped
    ) {
        return BTreeMap::new();
    }
    plans
        .iter()
        .filter(|g| units::in_group(g, &rollout.entry))
        .filter_map(|g| g.plan.as_ref())
        .flat_map(|p| &p.modules)
        .flat_map(|m| &m.steps)
        .filter(|s| s.outcome == StepOutcome::Change && s.kind != OUTPUT)
        .map(|s| {
            let what = match s.diff {
                Some(DiffKind::Create) => "to be created",
                Some(DiffKind::Delete) => "to be deleted",
                Some(DiffKind::Replace) => "to be replaced",
                _ => "to be updated",
            };
            (s.key.clone(), what.to_owned())
        })
        .collect()
}

/// The kind of the step that publishes an output.
pub const OUTPUT: &str = "output";

/// `value` as HCL writes it, a mapping or a long list over several lines.
pub fn hcl(value: &Value) -> String {
    let mut out = String::new();
    write_hcl(&mut out, value, 0);
    out
}

/// The longest list that stays on one line.
const INLINE_LIST: usize = 60;

fn write_hcl(out: &mut String, value: &Value, depth: usize) {
    let pad = "  ".repeat(depth + 1);
    let end = "  ".repeat(depth);
    match value {
        Value::Object(map) if map.is_empty() => out.push_str("{}"),
        Value::Object(map) => {
            out.push_str("{\n");
            for (k, v) in map {
                out.push_str(&format!("{pad}{} = ", Value::from(k.as_str())));
                write_hcl(out, v, depth + 1);
                out.push('\n');
            }
            out.push_str(&format!("{end}}}"));
        }
        Value::Array(items) if items.iter().any(|i| i.is_object() || i.is_array()) => {
            write_list(out, items, depth)
        }
        Value::Array(items) => {
            let line: Vec<String> = items.iter().map(Value::to_string).collect();
            let line = format!("[{}]", line.join(", "));
            match line.len() <= INLINE_LIST {
                true => out.push_str(&line),
                false => write_list(out, items, depth),
            }
        }
        scalar => out.push_str(&scalar.to_string()),
    }
}

fn write_list(out: &mut String, items: &[Value], depth: usize) {
    let pad = "  ".repeat(depth + 1);
    out.push_str("[\n");
    for item in items {
        out.push_str(&pad);
        write_hcl(out, item, depth + 1);
        out.push_str(",\n");
    }
    out.push_str(&format!("{}]", "  ".repeat(depth)));
}

/// `stack git-tool-site, workload ghost`.
pub fn readers_text(readers: &[StackReader]) -> String {
    let parts: Vec<String> = readers
        .iter()
        .map(|r| format!("{} {}", reader_kind(r.kind), r.name))
        .collect();
    parts.join(", ")
}

pub fn reader_kind(kind: StackReaderKind) -> &'static str {
    match kind {
        StackReaderKind::Stack => "stack",
        StackReaderKind::Module => "module",
        StackReaderKind::Workload => "workload",
    }
}

/// Whether the stack has published `o`.
pub fn published(o: &StackOutputView) -> bool {
    o.value.is_some() || o.fingerprint.is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use buckle_api::{DriftItem, StackInfo, StackLock, StackStateRef};
    use chrono::Utc;
    use serde_json::json;

    fn stack() -> StackSummary {
        StackSummary {
            name: "dns".into(),
            info: StackInfo {
                runner: "home".into(),
                ..Default::default()
            },
            declared: true,
            health: HealthSummary::Healthy,
            health_at: None,
            drift: vec![],
            drift_at: None,
            applied_revision: Some("abc".into()),
            applied_at: None,
            state: Some(StackStateRef {
                generation: 1,
                serial: 3,
            }),
            resources: Some(4),
            lock: None,
            host: Some("pi-1".into()),
            waiting: None,
            rollout: None,
            notes: String::new(),
        }
    }

    fn lock(online: bool, finished: bool) -> Option<StackLock> {
        Some(StackLock {
            host: "pi-1".into(),
            operation: "apply".into(),
            since: Utc::now(),
            finished,
            online,
        })
    }

    #[test]
    fn a_stack_shows_the_worst_first() {
        type Change = fn(&mut StackSummary);
        let drift = DriftItem {
            module: "dns".into(),
            kind: "x".into(),
            key: "x.y".into(),
            summary: "update a".into(),
            unified: None,
            detected_at: None,
        };
        let drifted = StackSummary {
            drift: vec![drift],
            ..stack()
        };
        let cases: [(StackSummary, Change, What, StackAction); 6] = [
            (stack(), |_| {}, What::InSync, StackAction::CheckDrift),
            (
                stack(),
                |s| s.lock = lock(true, false),
                What::InSync,
                StackAction::CheckDrift,
            ),
            (
                drifted.clone(),
                |s| s.lock = lock(false, false),
                What::Stranded,
                StackAction::Unlock,
            ),
            (drifted, |_| {}, What::Drifted, StackAction::Reapply),
            (
                stack(),
                |s| {
                    s.state = None;
                    s.applied_revision = None;
                },
                What::NoState,
                StackAction::PushState,
            ),
            (
                stack(),
                |s| s.waiting = Some("pi-1 is offline".into()),
                What::NoRunner,
                StackAction::Reapply,
            ),
        ];
        for (mut s, change, what, first) in cases {
            change(&mut s);
            assert_eq!(standing(&s).what, what);
            assert_eq!(actions(&s).first(), Some(&first), "{what:?}");
        }
    }

    #[test]
    fn an_address_splits_at_its_module() {
        for (address, module, name) in [
            ("cloudflare_zone.a", "", "cloudflare_zone.a"),
            ("module.cdn.x.y", "module.cdn", "x.y"),
            (
                "module.a[\"b.c\"].module.d.x.y[0]",
                "module.a[\"b.c\"].module.d",
                "x.y[0]",
            ),
        ] {
            assert_eq!(split_module(address), (module, name));
        }
    }

    #[test]
    fn resources_group_by_module_and_count_their_kinds() {
        let addresses = [
            "module.b.y.one",
            "module.b.x.one",
            "module.b.y.two",
            "z.root",
        ]
        .map(String::from);
        let got = by_module(&addresses, "");
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].module, "");
        assert_eq!(got[1].kinds(), "2 y, 1 x");
        assert_eq!(by_module(&addresses, "TWO")[0].resources.len(), 1);
    }

    #[test]
    fn an_output_reads_as_hcl() {
        for (value, text) in [
            (json!("a"), "\"a\""),
            (json!(["a", 1]), "[\"a\", 1]"),
            (
                json!({"a": {"b": true}}),
                "{\n  \"a\" = {\n    \"b\" = true\n  }\n}",
            ),
            (json!([{"a": 1}]), "[\n  {\n    \"a\" = 1\n  },\n]"),
        ] {
            assert_eq!(hcl(&value), text);
        }
    }
}
