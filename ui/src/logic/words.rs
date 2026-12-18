//! What a plan changes, in words short enough to scan: the version it moves
//! to, the secret it rotates, the file it writes. The diffs have the rest.

use buckle_api::{DiffKind, FleetModule, RemovalView, StepOutcome, StepView};

use super::diff::{LineKind, Segment, lines, rotated_secrets, segments};
use super::format::count;

/// Where, in the address of a stack's resource, its module ends and the
/// resource itself begins: an address names its kind
/// (`module.cdn.cloudflare_zone.a`), which no other key does.
pub fn address(kind: &str, key: &str) -> Option<usize> {
    let at = key.find(&format!("{kind}."))?;
    (at == 0 || key[..at].ends_with('.')).then_some(at)
}

/// The last part of a resource's key: `nomad.hcl` for
/// `/etc/nomad.d/nomad.hcl`, `sshd_config` for a line of it.
pub fn short_name(kind: &str, key: &str) -> String {
    if let Some(at) = address(kind, key) {
        return key[at..].to_owned();
    }
    let key = if kind == "file.line" || kind == "file.ini" {
        key.split_once(':').map_or(key, |(path, _)| path)
    } else {
        key
    };
    let name = key.trim_end_matches('/').rsplit('/').next().unwrap_or(key);
    if name.is_empty() { key } else { name }.to_owned()
}

/// What a kind of resource is called (`package`, `service`, `file`).
pub fn noun(kind: &str) -> &'static str {
    match kind {
        k if k.starts_with("file.") => "file",
        k if k.ends_with(".package") => "package",
        k if k.starts_with("systemd.") => "service",
        k if k.ends_with(".job") => "job",
        k if k.ends_with(".variable") => "variable",
        k if k.starts_with("command.") => "command",
        "github.release" => "release",
        _ => "resource",
    }
}

/// A step's name where its area is known: `package` for the package named
/// as the area is, else the resource's [`short_name`].
pub fn column(area: &str, kind: &str, key: &str) -> String {
    let name = short_name(kind, key);
    if name == area && noun(kind) != "resource" {
        noun(kind).to_owned()
    } else {
        name
    }
}

/// A version bump: of what, from, to.
type Bump = (String, String, String);

/// `5:27.3.1-1~debian.12` → `27.3.1`.
fn short_version(v: &str) -> &str {
    let v = v.split_once(':').map_or(v, |(_, v)| v);
    v.split(['~', '-', '+']).next().unwrap_or(v)
}

/// The version bumps a summary names: `1.9.2 → 1.9.3`,
/// `change nomad 1.9.2-1 -> 1.9.3-1`, `atuinsh/atuin: 18.3.0 → 18.4.0`.
fn bumps_said(kind: &str, key: &str, summary: &str) -> Vec<Bump> {
    let version = |s: &str| {
        let digits = s.strip_prefix('v').unwrap_or(s);
        digits.starts_with(|c: char| c.is_ascii_digit()) && s.contains('.')
    };
    if kind.starts_with("sysctl") {
        return Vec::new();
    }
    let words: Vec<&str> = summary.split_whitespace().collect();
    words
        .iter()
        .enumerate()
        .filter(|(_, w)| matches!(**w, "→" | "->"))
        .filter_map(|(i, _)| {
            let from = words.get(i.checked_sub(1)?)?;
            let to = words.get(i + 1)?.trim_end_matches([',', ';']);
            if !version(from) || !version(to) {
                return None;
            }
            let name = i
                .checked_sub(2)
                .map(|j| short_name("", words[j].trim_end_matches(':')))
                .unwrap_or_else(|| short_name(kind, key));
            let (a, b) = (short_version(from), short_version(to));
            let (a, b) = if a == b { (*from, to) } else { (a, b) };
            Some((name, a.to_owned(), b.to_owned()))
        })
        .collect()
}

/// The image a job's or manifest's diff moves to another tag.
fn bump_of_image(unified: &str) -> Vec<Bump> {
    let image = |text: &str| {
        let (key, value) = text[1..].trim().split_once([':', '='])?;
        key.trim().trim_matches('"').ends_with("image").then(|| {
            value
                .trim()
                .trim_end_matches(',')
                .trim_matches('"')
                .to_owned()
        })
    };
    let of = |kind: LineKind| {
        lines(unified)
            .into_iter()
            .filter(move |l| l.kind == kind)
            .filter_map(|l| image(l.text))
            .collect::<Vec<String>>()
    };
    let added = of(LineKind::Add);
    let mut out: Vec<Bump> = Vec::new();
    for old in of(LineKind::Del) {
        let Some((repo, from)) = old.rsplit_once(':') else {
            continue;
        };
        for new in &added {
            if let Some((r, to)) = new.rsplit_once(':')
                && r == repo
                && to != from
            {
                let tag = |t: &str| t.split('@').next().unwrap_or(t).to_owned();
                let bump = (short_name("", repo), tag(from), tag(to));
                if bump.1 != bump.2 && !out.contains(&bump) {
                    out.push(bump);
                }
            }
        }
    }
    out
}

fn bumps(s: &StepView) -> Vec<Bump> {
    let mut out = bumps_said(&s.kind, &s.key, &s.summary);
    if let Some(u) = &s.unified {
        out.extend(bump_of_image(u));
    }
    out
}

/// The secrets a step takes a new value of.
fn rotated(s: &StepView) -> Vec<String> {
    let mut out = s
        .unified
        .as_deref()
        .map(rotated_secrets)
        .unwrap_or_default();
    // A variable without a diff names the items it changes.
    if s.diff == Some(DiffKind::Update)
        && s.unified.is_none()
        && let Some((_, items)) = s.summary.split_once("changed: ")
    {
        out.extend(segments(items).into_iter().filter_map(|x| match x {
            Segment::Secret { name, .. } => Some(name.to_owned()),
            _ => None,
        }));
    }
    out
}

/// What a change to a stack's resource is called.
pub fn verb(diff: DiffKind) -> &'static str {
    match diff {
        DiffKind::Create => "create",
        DiffKind::Update => "update",
        DiffKind::Delete => "delete",
        DiffKind::Replace => "replace",
        DiffKind::Opaque => "",
    }
}

/// What one step does, beside its resource: `rotates nomad_server, adds 1
/// line`, `1.9.2 → 1.9.3`, else what its plan says of it.
pub fn step_does(s: &StepView) -> String {
    if s.outcome == StepOutcome::Blocked {
        return format!("blocked: {}", s.summary);
    }
    if let [(_, from, to)] = bumps_said(&s.kind, &s.key, &s.summary).as_slice() {
        return format!("{from} → {to}");
    }
    if address(&s.kind, &s.key).is_some() {
        // Its line says the verb already.
        let rest = s
            .diff
            .and_then(|d| s.summary.strip_prefix(verb(d)))
            .unwrap_or(&s.summary);
        return rest.trim_start_matches([':', ',', ' ']).to_owned();
    }
    let mut parts: Vec<String> = Vec::new();
    let secrets = rotated(s);
    if !secrets.is_empty() {
        parts.push(format!("rotates {}", secrets.join(", ")));
    }
    let plain = |s: &StepView| {
        let said = s.summary.replacen(&format!(" {}", s.key), "", 1);
        said.trim().to_owned()
    };
    match &s.unified {
        Some(u) if s.kind.starts_with("file.") => {
            let of = |kind: LineKind| {
                lines(u)
                    .into_iter()
                    .filter(|l| l.kind == kind)
                    .filter(|l| {
                        // A line that only takes a secret's new value is told already.
                        !segments(l.text).iter().any(
                            |x| matches!(x, Segment::Secret { name, .. } if secrets.iter().any(|r| r == name)),
                        )
                    })
                    .count()
            };
            let (added, removed) = (of(LineKind::Add), of(LineKind::Del));
            let changed = added.min(removed);
            for (verb, n) in [
                ("changes", changed),
                ("adds", added - changed),
                ("removes", removed - changed),
            ] {
                if n > 0 {
                    parts.push(format!("{verb} {}", count(n, "line", "lines")));
                }
            }
            if parts.is_empty() {
                parts.push(plain(s));
            }
        }
        _ if secrets.is_empty() => parts.push(plain(s)),
        _ => {}
    }
    let mut text = parts.join(", ");
    let own = s
        .unified
        .as_deref()
        .or(s.preview.as_deref())
        .is_some_and(|u| u.contains(buckle_api::FACT_TOKEN_PREFIX));
    if own {
        text.push_str(", with each host's own values");
    }
    text
}

/// `a`, `a and b`, `a, b and c`.
fn listed(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [a] => a.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

/// Up to two resources by name, else how many of what.
fn things(area: &str, of: &[(&str, &str)]) -> String {
    let mut names: Vec<String> = of.iter().map(|(k, key)| column(area, k, key)).collect();
    names.dedup();
    if names.len() <= 2 {
        return names.join(" and ");
    }
    let first = noun(of[0].0);
    let same = of.iter().all(|(k, _)| noun(k) == first);
    let what = if same { first } else { "resource" };
    count(names.len(), what, &format!("{what}s"))
}

/// What a stack's plan does: `replaces 1 resource, deletes 1, creates 2`,
/// or where it changes only outputs, `publishes cdn_url`; `None` for any
/// other module's.
fn stack_summary(steps: &[&StepView]) -> Option<String> {
    if !steps.iter().any(|s| address(&s.kind, &s.key).is_some())
        && !steps.iter().any(|s| s.kind == super::stacks::OUTPUT)
    {
        return None;
    }
    let changed = || steps.iter().filter(|s| s.outcome == StepOutcome::Change);
    let mut phrases: Vec<String> = Vec::new();
    for (verb, kind) in [
        ("replaces", DiffKind::Replace),
        ("deletes", DiffKind::Delete),
        ("creates", DiffKind::Create),
        ("updates", DiffKind::Update),
    ] {
        let n = changed()
            .filter(|s| s.kind != super::stacks::OUTPUT && s.diff == Some(kind))
            .count();
        match n {
            0 => {}
            n if phrases.is_empty() => {
                phrases.push(format!("{verb} {}", count(n, "resource", "resources")));
            }
            n => phrases.push(format!("{verb} {n}")),
        }
    }
    if !phrases.is_empty() {
        return Some(phrases.join(", "));
    }
    let outputs: Vec<String> = changed()
        .filter(|s| s.kind == super::stacks::OUTPUT)
        .map(|s| s.key.clone())
        .collect();
    match outputs.len() {
        0 => {}
        1 | 2 => phrases.push(format!("publishes {}", listed(&outputs))),
        n => phrases.push(format!("publishes {n} outputs")),
    }
    (!phrases.is_empty()).then(|| phrases.join(", "))
}

/// The most phrases a summary holds.
const MAX_PHRASES: usize = 4;

/// What an area changes, in one line: `1.9.2 → 1.9.3, rotates
/// nomad_server, client.hcl, restart`.
pub fn summary(
    name: &str,
    module: Option<&FleetModule>,
    removals: &[&RemovalView],
    job_removed: bool,
    rehomed: usize,
) -> String {
    let steps: Vec<&StepView> = module
        .into_iter()
        .flat_map(|m| &m.steps)
        .filter_map(|s| s.variants.first())
        .map(|v| &v.value)
        .collect();
    if let Some(said) = stack_summary(&steps) {
        return said;
    }
    let mut phrases: Vec<String> = Vec::new();

    let versions: Vec<Bump> = steps.iter().flat_map(|s| bumps(s)).collect();
    match versions.as_slice() {
        [(_, from, to)] => phrases.push(format!("{from} → {to}")),
        many if many.len() > 2 => phrases.push(format!("{} version bumps", many.len())),
        some => phrases.extend(some.iter().map(|(what, from, to)| {
            if what == name {
                format!("{from} → {to}")
            } else {
                format!("{what} {from} → {to}")
            }
        })),
    }
    let mut secrets: Vec<String> = steps.iter().flat_map(|s| rotated(s)).collect();
    secrets.sort();
    secrets.dedup();
    match secrets.len() {
        0 => {}
        1 | 2 => phrases.push(format!("rotates {}", secrets.join(" and "))),
        n => phrases.push(format!("rotates {n} secrets")),
    }
    let of = |pick: &dyn Fn(&StepView) -> bool| -> Vec<(&str, &str)> {
        steps
            .iter()
            .filter(|s| bumps(s).is_empty() && s.outcome == StepOutcome::Change && pick(s))
            .map(|s| (s.kind.as_str(), s.key.as_str()))
            .collect()
    };
    let changed = of(&|s| {
        !matches!(
            s.diff,
            Some(DiffKind::Create | DiffKind::Delete | DiffKind::Replace)
        ) && rotated(s).is_empty()
    });
    if !changed.is_empty() {
        phrases.push(things(name, &changed));
    }
    for (verb, kind) in [
        ("adds", DiffKind::Create),
        ("replaces", DiffKind::Replace),
        ("deletes", DiffKind::Delete),
    ] {
        let list = of(&|s| s.diff == Some(kind));
        if !list.is_empty() {
            phrases.push(format!("{verb} {}", things(name, &list)));
        }
    }
    let mut kinds: Vec<String> = Vec::new();
    for r in removals.iter().filter(|r| r.cleanup) {
        let n = noun(&r.kind).to_owned();
        if !kinds.contains(&n) {
            kinds.push(n);
        }
    }
    if job_removed && !kinds.contains(&"job".to_owned()) {
        kinds.push("job".to_owned());
    }
    if !kinds.is_empty() {
        phrases.push(format!("removes its {}", listed(&kinds)));
    } else if !removals.is_empty() {
        phrases.push(format!(
            "stops managing {}",
            count(removals.len(), "resource", "resources")
        ));
    }
    if rehomed > 0 {
        phrases.push(format!(
            "takes over {}",
            count(rehomed, "resource", "resources")
        ));
    }
    let blocked = steps
        .iter()
        .filter(|s| s.outcome == StepOutcome::Blocked)
        .count();
    if blocked > 0 {
        phrases.push(format!("{blocked} blocked"));
    }
    let mut handlers: Vec<&str> = module
        .into_iter()
        .flat_map(|m| &m.handlers)
        .map(|h| {
            ["restart", "reload", "reboot"]
                .into_iter()
                .find(|w| h.value.kind.contains(w))
                .unwrap_or(&h.value.handler)
        })
        .collect();
    handlers.dedup();
    if !handlers.is_empty() {
        phrases.push(handlers.join(" and "));
    }

    if phrases.len() > MAX_PHRASES {
        let more = phrases.len() - (MAX_PHRASES - 1);
        phrases.truncate(MAX_PHRASES - 1);
        phrases.push(format!("{more} more"));
    }
    phrases.join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use buckle_api::{FleetStep, HandlerView, Shared};

    fn step(
        kind: &str,
        key: &str,
        diff: DiffKind,
        summary: &str,
        unified: Option<&str>,
    ) -> StepView {
        StepView {
            kind: kind.into(),
            key: key.into(),
            outcome: StepOutcome::Change,
            summary: summary.into(),
            diff: Some(diff),
            unified: unified.map(Into::into),
            ..StepView::default()
        }
    }

    fn module(steps: Vec<StepView>, handlers: &[&str]) -> FleetModule {
        let on = vec!["a".to_owned()];
        FleetModule {
            module: "web".into(),
            steps: steps
                .into_iter()
                .map(|value| FleetStep {
                    kind: value.kind.clone(),
                    key: value.key.clone(),
                    variants: vec![Shared {
                        hosts: on.clone(),
                        value,
                    }],
                    ..FleetStep::default()
                })
                .collect(),
            handlers: handlers
                .iter()
                .map(|k| Shared {
                    hosts: on.clone(),
                    value: HandlerView {
                        handler: "h".into(),
                        kind: (*k).into(),
                        summary: String::new(),
                    },
                })
                .collect(),
            ..FleetModule::default()
        }
    }

    const ROTATE: &str = "@@ -1 +1 @@\n-key = \"«secret:web_key@3f9a»\"\n+key = \"«secret:web_key@b21c»\"\n+extra = 1\n";
    const IMAGE: &str = "  Job \"web\" {\n-   image: \"ghcr.io/acme/web:1.4.0\"\n+   image: \"ghcr.io/acme/web:1.5.0\"\n  }\n";

    #[test]
    fn a_summary_names_versions_secrets_and_a_few_resources() {
        use DiffKind::*;
        let file = |n: usize| {
            step(
                "file.copy",
                &format!("/etc/web/{n}.conf"),
                Update,
                "update",
                None,
            )
        };
        for (steps, handlers, want) in [
            (
                vec![step(
                    "apt.package",
                    "web",
                    Opaque,
                    "change web 1.9.2-1 -> 1.9.3-1",
                    None,
                )],
                &[][..],
                "1.9.2 → 1.9.3",
            ),
            (
                vec![step(
                    "github.release",
                    "/usr/bin/web",
                    Update,
                    "acme/web: 1.2.0 → 1.3.0",
                    None,
                )],
                &[],
                "1.2.0 → 1.3.0",
            ),
            (
                vec![step(
                    "nomad.job",
                    "default/web",
                    Update,
                    "update default/web",
                    Some(IMAGE),
                )],
                &[],
                "1.4.0 → 1.5.0",
            ),
            (
                vec![step(
                    "file.template",
                    "/etc/web.conf",
                    Update,
                    "update",
                    Some(ROTATE),
                )],
                &["systemd.restart"],
                "rotates web_key, restart",
            ),
            (vec![file(1), file(2)], &[], "1.conf and 2.conf"),
            (vec![file(1), file(2), file(3)], &[], "3 files"),
            (
                vec![step(
                    "file.absent",
                    "/etc/old",
                    Delete,
                    "delete /etc/old",
                    None,
                )],
                &[],
                "deletes old",
            ),
            (
                vec![step(
                    "sysctl.param",
                    "vm.swappiness",
                    Update,
                    "0.5 → 1.0",
                    None,
                )],
                &[],
                "vm.swappiness",
            ),
        ] {
            let m = module(steps, handlers);
            assert_eq!(summary("web", Some(&m), &[], false, 0), want);
        }
    }

    #[test]
    fn a_stacks_plan_is_told_by_how_many_resources_it_touches() {
        use DiffKind::*;
        let kind = "cloudflare_dns_record";
        let at = |name: &str, diff| step(kind, &format!("module.a.{kind}.{name}"), diff, "", None);
        let output = |name: &str| step("output", name, Create, "publish", None);
        for (steps, want) in [
            (
                vec![
                    at("a", Update),
                    at("b", Delete),
                    at("c", Replace),
                    output("url"),
                ],
                "replaces 1 resource, deletes 1, updates 1",
            ),
            (
                vec![at("a[\"x/y\"]", Create), at("b", Create)],
                "creates 2 resources",
            ),
            (vec![output("url")], "publishes url"),
        ] {
            let module = FleetModule {
                steps: steps
                    .into_iter()
                    .map(|s| FleetStep {
                        task: s.key.clone(),
                        kind: s.kind.clone(),
                        key: s.key.clone(),
                        variants: vec![Shared {
                            hosts: vec!["stack:dns".into()],
                            value: s,
                        }],
                        unchanged: vec![],
                    })
                    .collect(),
                ..FleetModule::default()
            };
            assert_eq!(summary("dns", Some(&module), &[], false, 0), want);
        }
    }

    #[test]
    fn a_removal_names_what_goes() {
        let r = |kind: &str| RemovalView {
            kind: kind.into(),
            cleanup: true,
            ..RemovalView::default()
        };
        let (unit, package) = (r("systemd.unit"), r("apt.package"));
        assert_eq!(
            summary("grey", None, &[&unit, &package], true, 0),
            "removes its service, package and job"
        );
    }

    #[test]
    fn a_step_says_what_its_diff_does() {
        use DiffKind::*;
        for (s, want) in [
            (
                step(
                    "aws_s3_bucket",
                    "module.a[\"b/c\"].aws_s3_bucket.d",
                    Replace,
                    "replace: bucket cannot be changed in place",
                    Some("-a\n+b\n"),
                ),
                "bucket cannot be changed in place",
            ),
            (
                step(
                    "file.template",
                    "/etc/web.conf",
                    Update,
                    "update /etc/web.conf",
                    Some(ROTATE),
                ),
                "rotates web_key, adds 1 line",
            ),
            (
                step(
                    "file.copy",
                    "/etc/a",
                    Update,
                    "update /etc/a",
                    Some("-a\n+b\n"),
                ),
                "changes 1 line",
            ),
            (
                step(
                    "apt.package",
                    "web",
                    Opaque,
                    "change web 1.9.2 -> 1.9.3",
                    None,
                ),
                "1.9.2 → 1.9.3",
            ),
            (
                step("command.run", "web", Opaque, "run nomad eligibility", None),
                "run nomad eligibility",
            ),
        ] {
            assert_eq!(step_does(&s), want);
        }
    }
}
