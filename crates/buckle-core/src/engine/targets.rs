//! Validation of what reaches past one host: the `nomad` and `kubernetes`
//! targets, their units, and the `needs` edges that leave a host unit
//! (terraform has its own checks in [`super::stacks`]). Nothing here
//! consults a task, health or fact registry, so the server runs the same
//! checks as `buckle validate`.

use super::graph::Graph;
use super::validate::{Texts, ValidationReport, json_strings, secret_references, yaml_strings};
use super::{LoadedWorkload, Revision};
use crate::model::{
    AcrossPhases, ClusterDecl, Driver, Need, ResourceKind, UnitId, selector_labels,
};
use crate::selectors::HostContext;
use crate::template::Templater;
use std::collections::BTreeSet;
use std::path::Path;

fn cluster_location(name: &str) -> String {
    format!("buckle.yaml fleet.targets.{name}")
}

/// Static validation of clusters and their units, merged into
/// [`super::validate`]: target declarations (identities, scopes, hosts),
/// selectors, resources, files, templates, secrets, and the `needs` graph
/// across every driver.
pub fn validate_targets(revision: &Revision) -> ValidationReport {
    let mut report = ValidationReport::default();
    let texts = Texts::new(revision);

    super::stacks::validate_stacks(&mut report, revision);

    for (name, decl) in &revision.fleet.fleet.clusters {
        validate_cluster(&mut report, revision, name, decl, &texts);
    }

    // A host unit's edges to other drivers' units and to groups leave its
    // host.
    for m in &revision.modules {
        let file = m.config.path().file();
        for need in &m.config.needs {
            if need.on(Driver::Host).is_none() {
                check_need(&mut report, revision, Some(&m.config.name), &file, need);
            }
        }
    }

    for w in &revision.workloads {
        let cfg = &w.config;
        let name = cfg.name.as_str();
        let path = cfg.path();
        let file = path.file();

        if let Some(when) = &cfg.when {
            texts.selector(&mut report, Some(name), &format!("{file} when"), when.raw());
        }
        let mut others = revision.workloads.iter().map(|o| &o.config);
        if let Some(other) = others.find(|o| o.name == cfg.name && o.kind < cfg.kind) {
            report.error(
                Some(name),
                &file,
                format!(
                    "has the id of `{}`; until Buckle stores units by their path, units of two drivers on targets cannot share one",
                    other.path()
                ),
            );
        }
        for (key, value) in &cfg.labels {
            if !matches!(
                value,
                serde_yaml::Value::String(_)
                    | serde_yaml::Value::Bool(_)
                    | serde_yaml::Value::Number(_)
            ) {
                report.error(
                    Some(name),
                    format!("{file} labels.{key}"),
                    "a label must be a string, number or boolean",
                );
            }
        }

        for need in &cfg.needs {
            if *need == Need::Unit(path.clone()) {
                report.error(Some(name), &file, "a unit cannot need itself");
            } else {
                check_need(&mut report, revision, Some(name), &file, need);
            }
        }

        if let Some(spec) = &cfg.spec {
            let mut strings = Vec::new();
            json_strings(spec, &mut strings);
            let location = format!("{file} spec");
            for s in strings {
                texts.secrets(&mut report, Some(name), &location, s);
                texts.template(&mut report, Some(name), &location, s);
            }
        } else if cfg.resources.is_empty() {
            report.warning(
                Some(name),
                &file,
                "lists no `spec.resources` (jobs, volumes, secrets, manifests, …), so nothing is applied for it",
            );
        }
        let clusters = &revision.fleet.fleet.clusters;
        let mut runs = false;
        for (cluster, decl) in clusters {
            if selects(revision, w, cluster, decl) {
                runs = true;
                validate_bounds(&mut report, revision, w, cluster);
            }
        }
        if !runs {
            let known: Vec<&str> = clusters
                .iter()
                .filter(|(_, d)| d.kind == cfg.kind)
                .map(|(name, _)| name.as_str())
                .collect();
            report.warning(
                Some(name),
                &file,
                if known.is_empty() {
                    format!("runs nowhere: buckle.yaml declares no target with `driver: {}`", cfg.kind)
                } else {
                    format!("runs nowhere: its `when` selects none of the {} targets ({}), and where it runs now it is removed", cfg.kind, known.join(", "))
                },
            );
        }
        for duplicate in cfg.duplicates() {
            report.error(
                Some(name),
                format!("{file} spec.resources"),
                format!("lists {duplicate} twice; each object may appear once per unit"),
            );
        }
        for collision in cfg.item_collisions() {
            report.error(Some(name), format!("{file} spec.resources"), collision);
        }
        if let Some(problem) = cfg.ordering_problem() {
            report.warning(Some(name), format!("{file} spec.resources"), problem);
        }

        let present: BTreeSet<&Path> = w.files.iter().map(|p| p.as_path()).collect();
        for (kind, referenced) in cfg.referenced_files() {
            if !present.contains(Path::new(referenced)) {
                report.error(
                    Some(name),
                    format!("{file} spec.resources"),
                    format!(
                        "the {kind} entry names the file '{referenced}', which is not in {path}/"
                    ),
                );
            }
        }

        for entry in &cfg.resources {
            let location = format!("{file} spec.resources ({})", entry.describe());
            for path in &entry.ignore {
                if let Err(e) = crate::fieldpath::FieldPath::parse(path) {
                    report.error(Some(name), &location, format!("ignore: {}", e.message()));
                }
            }
        }

        let ids = cfg.resource_ids();
        for key in &cfg.restart_on {
            if !ids.contains(&key.as_str()) {
                report.error(
                    Some(name),
                    format!("{file} spec.restart_on"),
                    format!(
                        "names '{key}', which is not a resource of this unit (name an entry by its file or secret name)"
                    ),
                );
            }
        }

        for (aname, action) in &cfg.actions {
            let location = format!("{file} spec.actions.{aname} ({})", action.task.kind);
            let task = &action.task;
            if crate::model::reserved_action(aname) {
                report.error(
                    Some(name),
                    &location,
                    format!("'{aname}' is not declared: Suspend stops its jobs and Resume lets the next apply start them"),
                );
            }
            if cfg.implicit_actions().iter().any(|i| i.name == aname) {
                report.error(
                    Some(name),
                    &location,
                    format!("'{aname}' is an action of every unit with a job; give the extra another name"),
                );
            }
            if !crate::model::WORKLOAD_ACTION_KINDS.contains(&task.kind.as_str()) {
                report.error(
                    Some(name),
                    &location,
                    format!(
                        "'{}' is not an action kind here (use one of: {})",
                        task.kind,
                        crate::model::WORKLOAD_ACTION_KINDS.join(", ")
                    ),
                );
            } else if let Err(e) =
                serde_yaml::from_value::<crate::model::DispatchSpec>(task.spec.clone())
            {
                report.error(Some(name), &location, format!("invalid: {e}"));
            }
            let mut unsupported = action.unsupported_keys();
            if !task.notify.is_empty() {
                unsupported.push("notify");
            }
            if task.when.is_some() {
                unsupported.push("when");
            }
            for key in unsupported {
                report.error(
                    Some(name),
                    &location,
                    format!("an action here does not take `{key}`"),
                );
            }
            let mut strings = Vec::new();
            yaml_strings(&task.spec, &mut strings);
            for s in strings {
                texts.secrets(&mut report, Some(name), &location, s);
                texts.template(&mut report, Some(name), &location, s);
            }
        }

        for (k, v) in &cfg.vars {
            let mut strings = Vec::new();
            yaml_strings(v, &mut strings);
            for s in strings {
                let loc = format!("{file} vars.{k}");
                texts.secrets(&mut report, Some(name), &loc, s);
                texts.template(&mut report, Some(name), &loc, s);
            }
        }
        for entry in cfg.resources.iter().filter(|r| r.kind.is_items()) {
            let id = entry.id();
            for (k, v) in &entry.items {
                let loc = format!("{file} spec.resources.{id}.{k}");
                texts.secrets(&mut report, Some(name), &loc, v);
                texts.template(&mut report, Some(name), &loc, v);
            }
        }
        // A config is stored in clear (a plain variable, a ConfigMap), so its
        // items and files hold no secret values.
        for entry in cfg.of_kind(ResourceKind::Config) {
            let referenced: Vec<String> = entry
                .items
                .values()
                .map(String::as_str)
                .chain(entry.files.values().filter_map(|f| {
                    w.templates
                        .iter()
                        .find(|(p, _)| p.to_str() == Some(f.as_str()))
                        .map(|(_, s)| s.as_str())
                }))
                .flat_map(secret_references)
                .collect();
            if !referenced.is_empty() {
                report.error(
                    Some(name),
                    format!("{file} spec.resources ({})", entry.describe()),
                    format!(
                        "references the secret{} {}; a config is stored in clear, so put secret values in a `secret` entry instead",
                        if referenced.len() == 1 { "" } else { "s" },
                        referenced
                            .iter()
                            .collect::<BTreeSet<_>>()
                            .iter()
                            .map(|s| format!("'{s}'"))
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                );
            }
        }
        for (i, h) in cfg.health.iter().enumerate() {
            let location = format!("{file} health[{i}] ({})", h.display_name());
            let mut strings = Vec::new();
            yaml_strings(&h.check.spec, &mut strings);
            for s in strings {
                texts.secrets(&mut report, Some(name), &location, s);
                texts.template(&mut report, Some(name), &location, s);
            }
        }

        // Specs the scheduler stores in clear must not carry secret values;
        // those travel through `variables` (Nomad) and `secrets` (Kubernetes).
        let specs: BTreeSet<&str> = cfg.spec_files().into_iter().collect();
        for (rel, source) in &w.templates {
            let location = format!("{path}/{}", rel.display());
            texts.template(&mut report, Some(name), &location, source);
            let referenced = secret_references(source);
            let is_spec = rel.to_str().is_some_and(|p| specs.contains(p));
            if is_spec && !referenced.is_empty() {
                report.error(
                    Some(name),
                    &location,
                    format!(
                        "references the secret{} {}; a job spec or manifest is stored by the scheduler in clear, so pass secret values through a `secret` resource instead",
                        if referenced.len() == 1 { "" } else { "s" },
                        referenced
                            .iter()
                            .map(|s| format!("'{s}'"))
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                );
            } else {
                texts.secrets(&mut report, Some(name), &location, source);
            }
        }
    }

    // The `needs` graph across drivers, once the host units' own is known to
    // be acyclic (`validate` reports that). `DRIVER/ID@TARGET` counts as an
    // edge on the unit, except a unit's on itself (its placement on another
    // target first); `group:` edges depend on the fleet's facts and are
    // resolved when a rollout starts.
    let mut graph = Graph::new();
    for m in &revision.modules {
        graph.add(&m.config.name, &m.config.module_needs());
    }
    let hosts_are_acyclic = graph.find_cycle().is_none();
    let mut graph = Graph::new();
    let mut add = |node: UnitId, needs: Vec<Need>| {
        let edges: Vec<String> = needs
            .iter()
            .filter(|need| !matches!(need, Need::Placement { unit, .. } if *unit == node))
            .filter_map(Need::path)
            .filter(|unit| {
                hosts_are_acyclic || node.driver != Driver::Host || unit.driver != Driver::Host
            })
            .map(UnitId::to_string)
            .collect();
        graph.add(&node.to_string(), &edges);
    };
    for m in &revision.modules {
        add(m.config.path(), m.needs());
    }
    for w in &revision.workloads {
        let mut needs = w.needs();
        for (cluster, decl) in &revision.fleet.fleet.clusters {
            if !decl.needs.is_empty() && selects(revision, w, cluster, decl) {
                needs.extend(w.placement_needs(revision, cluster));
            }
        }
        add(w.config.path(), needs);
    }
    for s in &revision.stacks {
        add(s.config.path(), s.needs(revision));
    }
    if let Some(cycle) = graph.find_cycle() {
        report.error(
            None,
            "needs",
            format!(
                "the `needs` of units and their targets form a cycle: {}",
                cycle.join(" -> ")
            ),
        );
    }

    cross_phase_needs(&mut report, revision);

    report
}

/// Reports a `needs` entry of `owner` (declared in `file`) that names
/// something the revision does not have: an unknown unit or group is an
/// error; `DRIVER/ID@TARGET` on a target `buckle.yaml` does not declare is a
/// warning (clusters can be created through the API), the need being met
/// there only once the target runs the unit.
pub(super) fn check_need(
    report: &mut ValidationReport,
    revision: &Revision,
    owner: Option<&str>,
    file: &str,
    need: &Need,
) {
    let fleet = &revision.fleet.fleet;
    let unit = match need {
        Need::Group(name) => {
            if !fleet.groups.contains_key(name) {
                report.error(
                    owner,
                    file,
                    format!("needs the group '{name}', which `fleet.groups` in buckle.yaml does not declare"),
                );
            }
            return;
        }
        Need::Unit(unit) | Need::Placement { unit, .. } => unit,
    };
    if !revision.has(unit) {
        report.error(owner, file, format!("needs `{unit}`, which does not exist"));
        return;
    }
    let Need::Placement { target, .. } = need else {
        return;
    };
    match unit.driver {
        Driver::Host | Driver::Terraform => report.error(
            owner,
            file,
            format!("needs `{need}`, but a {} unit cannot be waited for on one target; write `{unit}`", unit.driver),
        ),
        _ if !fleet.clusters.contains_key(target) => report.warning(
            owner,
            file,
            format!(
                "needs `{need}`, but buckle.yaml does not declare the target '{target}'; the need holds until a cluster of that id runs the unit"
            ),
        ),
        _ => {}
    }
}

/// A workload placement that needs a workload the same cluster rolls out in
/// a later phase: it cannot be ordered by steps (those lie inside a phase),
/// so the rollout waits for the need to be running (`rollout.dependencies.
/// across_phases: warn`, the default) or the revision is refused (`refuse`).
/// Decided over the clusters `buckle.yaml` declares, with their declared
/// labels.
fn cross_phase_needs(report: &mut ValidationReport, revision: &Revision) {
    let phases = &revision.fleet.rollout.phases;
    if phases.is_empty() {
        return;
    }
    let refuse = revision.fleet.rollout.dependencies.across_phases == AcrossPhases::Refuse;
    for (cluster, decl) in &revision.fleet.fleet.clusters {
        let ctx = declared_cluster_context(revision, cluster, decl);
        let placed: Vec<(&LoadedWorkload, Option<usize>)> = revision
            .workloads
            .iter()
            .filter(|w| selects_in(&ctx, w))
            .map(|w| {
                let pc = super::validate::placement_context(revision, &ctx, &w.config);
                (w, phases.iter().position(|p| pc.matches(&p.select)))
            })
            .collect();
        for (w, phase) in &placed {
            let Some(phase) = phase else { continue };
            for need in w.placement_needs(revision, cluster) {
                let Some(needed) = need.on(w.config.kind.into()) else {
                    continue;
                };
                let Some((_, Some(needed_phase))) =
                    placed.iter().find(|(x, _)| x.config.name == needed)
                else {
                    continue;
                };
                if needed_phase <= phase {
                    continue;
                }
                let name = w.config.name.as_str();
                let message = format!(
                    "needs '{needed}', which the cluster '{cluster}' rolls out in the later phase '{}' (this unit is in '{}'); {}",
                    phases[*needed_phase].name,
                    phases[*phase].name,
                    if refuse {
                        "`rollout.dependencies.across_phases: refuse` does not allow a dependency on a later phase"
                    } else {
                        "it waits for that to be running (applied and healthy) before it applies, and otherwise finishes in the stragglers stage"
                    }
                );
                let location = w.config.path().file();
                if refuse {
                    report.error(Some(name), location, message);
                } else {
                    report.warning(Some(name), location, message);
                }
            }
        }
    }
}

fn validate_cluster(
    report: &mut ValidationReport,
    revision: &Revision,
    name: &str,
    decl: &ClusterDecl,
    texts: &Texts<'_>,
) {
    let location = cluster_location(name);
    if let Some(secret) = decl.identity.secret()
        && !revision.fleet.secrets.contains_key(secret)
    {
        report.error(
            None,
            format!("{location}.spec.identity"),
            format!(
                "names the secret '{secret}', which buckle.yaml does not declare under `secrets`"
            ),
        );
    }
    for need in &decl.needs {
        check_need(report, revision, None, &location, need);
    }
    if let Some(spec) = &decl.spec {
        let mut strings = Vec::new();
        json_strings(spec, &mut strings);
        let location = format!("{location}.spec");
        for s in strings {
            texts.secrets(report, None, &location, s);
            texts.template(report, None, &location, s);
        }
    }
    if let Some(hosts) = &decl.hosts {
        texts.selector(report, None, &format!("{location}.hosts"), hosts.raw());
    }
    for (key, value) in &decl.labels {
        if !matches!(
            value,
            serde_yaml::Value::String(_)
                | serde_yaml::Value::Bool(_)
                | serde_yaml::Value::Number(_)
        ) {
            report.error(
                None,
                format!("{location}.labels.{key}"),
                "a label must be a string, number or boolean",
            );
        }
    }
    if decl.cluster.is_some() && !decl.pools.is_empty() {
        report.error(
            None,
            format!("{location}.spec.pools"),
            "a scoped target has no nodes of its own; declare `pools` on its cluster instead",
        );
    }
    if decl.maintenance.is_some() {
        if decl.cluster.is_some() {
            report.error(
                None,
                format!("{location}.spec.maintenance"),
                "a scoped target has no nodes of its own; declare `maintenance` on its cluster instead",
            );
        } else if decl.hosts.is_none() {
            report.error(
                None,
                format!("{location}.spec.maintenance"),
                "`maintenance` drains the cluster's machines, but the target declares no `hosts`; add the selector choosing them",
            );
        }
    }
    match &decl.cluster {
        None => {
            if !decl.scope.is_empty() {
                report.error(
                    None,
                    format!("{location}.spec.namespaces"),
                    "sets `namespaces` without `cluster`; they narrow a cluster, so name the one it is a part of",
                );
            }
        }
        Some(parent) if parent == name => {
            report.error(None, &location, "cannot be scoped to itself");
        }
        Some(parent) => match revision.fleet.fleet.clusters.get(parent) {
            None => report.error(
                None,
                format!("{location}.spec.cluster"),
                format!("is scoped to the cluster '{parent}', which fleet.targets does not declare as one"),
            ),
            Some(p) if p.cluster.is_some() => report.error(
                None,
                format!("{location}.spec.cluster"),
                format!("is scoped to '{parent}', which is itself a scoped target; scope the cluster it belongs to instead"),
            ),
            Some(p) if p.kind != decl.kind => report.error(
                None,
                format!("{location}.driver"),
                format!(
                    "is a {} target scoped to '{parent}', which is a {} cluster",
                    decl.kind, p.kind
                ),
            ),
            Some(_) => {
                if decl.scope.is_empty() {
                    report.error(
                        None,
                        format!("{location}.spec.namespaces"),
                        format!("is scoped to '{parent}' but lists no `namespaces`; give it the ones it owns"),
                    );
                }
                // Reported once per pair, on the later of the two.
                for (other, sibling) in revision.fleet.fleet.clusters.iter() {
                    if other == name {
                        break;
                    }
                    if sibling.cluster.as_ref() != Some(parent) {
                        continue;
                    }
                    for ns in &decl.scope.namespaces {
                        if sibling.scope.namespaces.contains(ns) {
                            report.error(
                                None,
                                format!("{location}.spec.namespaces"),
                                format!("claims the namespace '{ns}', which the scoped target '{other}' already owns; a namespace belongs to one target"),
                            );
                        }
                    }
                }
            }
        },
    }
}

/// Reports a workload placed where its objects may not be: outside the
/// namespaces of a scoped target it selects, or, on a cluster, inside the
/// namespaces of one of its scoped targets. Only what `unit.yaml` says is
/// judged here (its `namespace` and the kinds it lists); the executor holds
/// every rendered object to the same bounds when it plans.
fn validate_bounds(
    report: &mut ValidationReport,
    revision: &Revision,
    w: &LoadedWorkload,
    cluster: &str,
) {
    let bounds = revision.fleet.bounds(cluster);
    if !bounds.scoped() && bounds.excluded.is_empty() {
        return;
    }
    let cfg = &w.config;
    let name = cfg.name.as_str();
    let file = cfg.path().file();
    let namespace = cfg
        .namespace
        .as_deref()
        .filter(|ns| !Templater::needs_render(ns));
    if !bounds.scoped() {
        if let Some(ns) = namespace
            && let Some(owner) = revision.fleet.fleet.clusters.iter().find_map(|(n, c)| {
                (c.cluster.as_deref() == Some(cluster)
                    && c.scope.namespaces.iter().any(|x| x == ns))
                .then_some(n)
            })
        {
            report.error(
                Some(name),
                format!("{file} spec.namespace"),
                format!(
                    "is placed on '{cluster}' in the namespace '{ns}', which belongs to the scoped target '{owner}'; place it there (`when: 'target.id == \"{owner}\"'`)"
                ),
            );
        }
        return;
    }
    let owned = bounds.namespaces.join(", ");
    match (&cfg.namespace, namespace) {
        (None, _) => report.error(
            Some(name),
            format!("{file} spec.namespace"),
            format!(
                "is placed on the scoped target '{cluster}' without a `namespace`; set it to one the target owns ({owned}), or narrow `when` to the cluster the unit belongs on"
            ),
        ),
        (Some(_), Some(ns)) if !bounds.holds(ns) => report.error(
            Some(name),
            format!("{file} spec.namespace"),
            format!(
                "is placed on the scoped target '{cluster}' in the namespace '{ns}', which is outside it (it owns: {owned})"
            ),
        ),
        _ => {}
    }
    for entry in &cfg.resources {
        if matches!(
            entry.kind,
            ResourceKind::Policy
                | ResourceKind::Namespace
                | ResourceKind::NodePool
                | ResourceKind::Quota
        ) {
            let parent = revision
                .fleet
                .fleet
                .clusters
                .get(cluster)
                .and_then(|c| c.cluster.as_deref())
                .unwrap_or_default();
            report.error(
                Some(name),
                format!("{file} spec.resources ({})", entry.describe()),
                format!(
                    "is cluster-wide, but '{cluster}' is a scoped target; manage it from a unit on '{parent}'"
                ),
            );
        }
    }
}

/// The selector context of the declared cluster `name`, with the labels
/// buckle.yaml gives it (labels added through the API are not known here).
fn declared_cluster_context(revision: &Revision, name: &str, decl: &ClusterDecl) -> HostContext {
    super::validate::cluster_context(
        revision,
        crate::selectors::HostIdentity {
            id: name.to_owned(),
            labels: selector_labels(&decl.labels),
        },
        decl.kind,
    )
}

/// Whether `w`'s `when` selects the declared cluster `name`.
fn selects(revision: &Revision, w: &LoadedWorkload, name: &str, decl: &ClusterDecl) -> bool {
    selects_in(&declared_cluster_context(revision, name, decl), w)
}

/// Whether the cluster `ctx` describes runs `w`: it is its driver's, and
/// its `when` selects it.
fn selects_in(ctx: &HostContext, w: &LoadedWorkload) -> bool {
    ctx.driver == w.config.kind.into()
        && w.config
            .when
            .as_ref()
            .is_none_or(|when| ctx.in_unit(w.config.scope()).matches(when))
}

/// The workloads that the cluster `ctx` describes runs.
pub fn selected_workloads<'a>(
    revision: &'a Revision,
    ctx: &HostContext,
) -> Vec<&'a LoadedWorkload> {
    revision
        .workloads
        .iter()
        .filter(|w| selects_in(ctx, w))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::RevisionId;
    use rstest::rstest;

    const FLEET: &str = "version: 3
fleet:
  groups: { nomad: 'true' }
  targets:
    home-nomad: { driver: nomad, served_by: 'plugin.host == \"pi\"', hosts: 'target.groups contains \"nomad\"' }
secrets:
  TOKEN: { env: TOKEN }
";

    const MIXED_FLEET: &str = "version: 3
fleet:
  targets:
    home-nomad: { driver: nomad, labels: { site: home }, served_by: 'true', hosts: 'true' }
    lab: { driver: kubernetes, labels: { site: lab }, served_by: 'true', hosts: 'true' }
";

    const SCOPED_FLEET: &str = "version: 3
fleet:
  groups: { nomad: 'true' }
  targets:
    nomad: { driver: nomad, served_by: 'plugin.host == \"z2\"', hosts: 'true', spec: { api: 'http://nomad:4646', identity: local } }
    public: { driver: nomad, spec: { cluster: nomad, namespaces: [edge, public] } }
";

    fn load(files: &[(&str, &str)]) -> Revision {
        let dir = tempfile::tempdir().unwrap();
        for (p, c) in files {
            let path = dir.path().join(p);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, c).unwrap();
        }
        super::super::loader::load_dir(dir.path(), RevisionId::new("t")).unwrap()
    }

    const OUTSIDE_FLEET: &str =
        "version: 3\nfleet:\n  targets:\n    lan: { driver: notes, served_by: 'true' }\n";

    fn errors(files: &[(&str, &str)]) -> Vec<String> {
        let rev = load(files);
        validate_targets(&rev)
            .errors
            .iter()
            .map(|e| e.to_string())
            .collect()
    }

    #[rstest]
    #[case::old_selector(
        &[("buckle.yaml", FLEET), ("nomad/a/unit.yaml", "when: 'cluster.kind == \"nomad\"'\nspec:\n  resources: [a.nomad.hcl]\n"), ("nomad/a/a.nomad.hcl", "job {}")],
        "now `target.driver`"
    )]
    #[case::old_name_in_a_template(
        &[("buckle.yaml", FLEET), ("nomad/a/unit.yaml", "spec:\n  resources: [a.nomad.hcl.j2]\n"), ("nomad/a/a.nomad.hcl.j2", "job \"{{ workload.name }}\" {}")],
        "nomad/a/a.nomad.hcl.j2: reads `workload.name`, which is now `unit.id`"
    )]
    #[case::label_not_scalar(
        &[("buckle.yaml", FLEET), ("nomad/a/unit.yaml", "labels: { tier: [canary] }\nspec:\n  resources: [a.nomad.hcl]\n"), ("nomad/a/a.nomad.hcl", "job {}")],
        "labels.tier"
    )]
    #[case::missing_module(
        &[("buckle.yaml", FLEET), ("nomad/a/unit.yaml", "needs: ['host/nope']\nspec:\n  resources: [a.nomad.hcl]\n"), ("nomad/a/a.nomad.hcl", "job {}")],
        "needs `host/nope`"
    )]
    #[case::missing_workload(
        &[("buckle.yaml", FLEET), ("nomad/a/unit.yaml", "needs: [nomad/b]\nspec:\n  resources: [a.nomad.hcl]\n"), ("nomad/a/a.nomad.hcl", "job {}")],
        "needs `nomad/b`"
    )]
    #[case::module_needs_missing_workload(
        &[("buckle.yaml", FLEET), ("host/m/unit.yaml", "needs: ['nomad/nope']\n")],
        "needs `nomad/nope`"
    )]
    #[case::module_needs_missing_group(
        &[("buckle.yaml", FLEET), ("host/m/unit.yaml", "needs: ['group:nope']\n")],
        "needs the group 'nope'"
    )]
    #[case::workload_needs_missing_group(
        &[("buckle.yaml", FLEET), ("nomad/a/unit.yaml", "needs: ['group:nope']\nspec:\n  resources: [a.nomad.hcl]\n"), ("nomad/a/a.nomad.hcl", "job {}")],
        "needs the group 'nope'"
    )]
    #[case::placement_of_a_host_unit(
        &[("buckle.yaml", FLEET), ("host/m/unit.yaml", "needs: ['host/n@home-nomad']\n"), ("host/n/unit.yaml", "")],
        "cannot be waited for on one target"
    )]
    #[case::target_needs_what_is_missing(
        &[("buckle.yaml", "version: 3\nfleet:\n  targets:\n    c: { driver: nomad, needs: [host/nomad] }\n")],
        "fleet.targets.c: needs `host/nomad`"
    )]
    #[case::cycle_through_a_target(
        &[("buckle.yaml", "version: 3\nfleet:\n  targets:\n    c: { driver: nomad, needs: [host/m] }\n"), ("host/m/unit.yaml", "needs: [nomad/a]\n"), ("nomad/a/unit.yaml", "")],
        "form a cycle"
    )]
    #[case::an_id_two_schedulers_share(
        &[("buckle.yaml", MIXED_FLEET), ("nomad/a/unit.yaml", ""), ("kubernetes/a/unit.yaml", "")],
        "cannot share one"
    )]
    #[case::module_needs_missing_placement(
        &[("buckle.yaml", FLEET), ("host/m/unit.yaml", "needs: ['nomad/nope@home-nomad']\n")],
        "needs `nomad/nope`"
    )]
    #[case::missing_file(
        &[("buckle.yaml", FLEET), ("nomad/a/unit.yaml", "spec:\n  resources: [data.volume.hcl, a.nomad.hcl]\n"), ("nomad/a/a.nomad.hcl", "")],
        "names the file 'data.volume.hcl'"
    )]
    #[case::duplicate_entry(
        &[("buckle.yaml", FLEET), ("nomad/a/unit.yaml", "spec:\n  resources: [a.nomad.hcl, a.nomad.hcl]\n"), ("nomad/a/a.nomad.hcl", "")],
        "lists job a.nomad.hcl twice"
    )]
    #[case::bad_ignore_path(
        &[("buckle.yaml", FLEET), ("nomad/a/unit.yaml", "spec:\n  resources: [{ file: a.nomad.hcl, ignore: ['Meta['] }]\n"), ("nomad/a/a.nomad.hcl", "")],
        "ignore: The field path"
    )]
    #[case::bad_template(
        &[("buckle.yaml", FLEET), ("nomad/a/unit.yaml", "spec:\n  resources: [a.nomad.hcl.j2]\n"), ("nomad/a/a.nomad.hcl.j2", "{% if %}")],
        "does not compile"
    )]
    #[case::secret_in_job_spec(
        &[("buckle.yaml", FLEET), ("nomad/a/unit.yaml", "spec:\n  resources: [a.nomad.hcl.j2]\n"), ("nomad/a/a.nomad.hcl.j2", "token = \"{{ secrets.TOKEN }}\"")],
        "stored by the scheduler in clear"
    )]
    #[case::undeclared_secret(
        &[("buckle.yaml", FLEET), ("nomad/a/unit.yaml", "spec:\n  resources:\n    - { secret: nomad/jobs/a, items: { token: '{{ secrets.NOPE }}' } }\n    - a.nomad.hcl\n"), ("nomad/a/a.nomad.hcl", "")],
        "does not declare under `secrets`"
    )]
    #[case::config_holding_a_secret(
        &[("buckle.yaml", FLEET), ("nomad/a/unit.yaml", "spec:\n  resources:\n    - { config: nomad/jobs/a, items: { token: '{{ secrets.TOKEN }}' } }\n    - a.nomad.hcl\n"), ("nomad/a/a.nomad.hcl", "")],
        "a config is stored in clear"
    )]
    #[case::config_file_holding_a_secret(
        &[("buckle.yaml", FLEET), ("nomad/a/unit.yaml", "spec:\n  resources:\n    - { config: nomad/jobs/a, files: [c.toml.j2] }\n    - a.nomad.hcl\n"), ("nomad/a/a.nomad.hcl", ""), ("nomad/a/c.toml.j2", "token = \"{{ secrets.TOKEN }}\"")],
        "a config is stored in clear"
    )]
    #[case::config_item_twice(
        &[("buckle.yaml", FLEET), ("nomad/a/unit.yaml", "spec:\n  resources:\n    - { config: c, files: [c.toml] }\n    - { config: c, items: { c.toml: x } }\n    - a.nomad.hcl\n"), ("nomad/a/a.nomad.hcl", ""), ("nomad/a/c.toml", "")],
        "sets the item 'c.toml' of config c twice"
    )]
    #[case::restart_on_unknown_resource(
        &[("buckle.yaml", FLEET), ("nomad/a/unit.yaml", "spec:\n  resources: [a.nomad.hcl]\n  restart_on: [variables]\n"), ("nomad/a/a.nomad.hcl", "")],
        "not a resource of this unit"
    )]
    #[case::workload_action_unknown_kind(
        &[("buckle.yaml", FLEET), ("nomad/a/unit.yaml", "spec:\n  resources: [a.nomad.hcl]\n  actions:\n    backfill: { systemd.restart: { name: x } }\n"), ("nomad/a/a.nomad.hcl", "")],
        "not an action kind here"
    )]
    #[case::workload_action_shadows_implicit(
        &[("buckle.yaml", FLEET), ("nomad/a/unit.yaml", "spec:\n  resources: [a.nomad.hcl]\n  actions:\n    restart: { dispatch: { job: a } }\n"), ("nomad/a/a.nomad.hcl", "")],
        "is an action of every unit with a job"
    )]
    #[case::workload_action_reserved_name(
        &[("buckle.yaml", FLEET), ("nomad/a/unit.yaml", "spec:\n  resources: [a.nomad.hcl]\n  actions:\n    '@suspend': { dispatch: { job: a } }\n"), ("nomad/a/a.nomad.hcl", "")],
        "is not declared"
    )]
    #[case::workload_action_bad_spec(
        &[("buckle.yaml", FLEET), ("nomad/a/unit.yaml", "spec:\n  resources: [a.nomad.hcl]\n  actions:\n    backfill: { dispatch: { meta: { a: b } } }\n"), ("nomad/a/a.nomad.hcl", "")],
        "invalid"
    )]
    #[case::cross_layer_cycle(
        &[("buckle.yaml", FLEET), ("host/m/unit.yaml", "needs: ['nomad/a']\n"), ("nomad/a/unit.yaml", "needs: ['host/m']\nspec:\n  resources: [a.nomad.hcl]\n"), ("nomad/a/a.nomad.hcl", "")],
        "form a cycle"
    )]
    #[case::identity_secret_undeclared(
        &[("buckle.yaml", "version: 3\nfleet:\n  targets:\n    c: { driver: nomad, served_by: 'true', hosts: 'true', spec: { identity: 'secret://NOPE' } }\n")],
        "names the secret 'NOPE'"
    )]
    #[case::scope_without_parent(
        &[("buckle.yaml", "version: 3\nfleet:\n  targets:\n    c: { driver: kubernetes, served_by: 'true', hosts: 'true', spec: { namespaces: [a] } }\n")],
        "sets `namespaces` without `cluster`"
    )]
    #[case::unknown_parent(
        &[("buckle.yaml", "version: 3\nfleet:\n  targets:\n    c: { driver: kubernetes, spec: { cluster: nope } }\n")],
        "which fleet.targets does not declare"
    )]
    #[case::parent_kind_mismatch(
        &[("buckle.yaml", "version: 3\nfleet:\n  targets:\n    p: { driver: nomad, served_by: 'true', hosts: 'true' }\n    c: { driver: kubernetes, spec: { cluster: p } }\n")],
        "which is a nomad cluster"
    )]
    #[case::pools_on_a_scoped_target(
        &[("buckle.yaml", "version: 3\nfleet:\n  targets:\n    p: { driver: nomad, served_by: 'true', hosts: 'true' }\n    c: { driver: nomad, spec: { cluster: p, pools: [edge], namespaces: [edge] } }\n")],
        "declare `pools` on its cluster"
    )]
    #[case::maintenance_on_a_scoped_target(
        &[("buckle.yaml", "version: 3\nfleet:\n  targets:\n    p: { driver: nomad, served_by: 'true', hosts: 'true' }\n    c: { driver: nomad, spec: { cluster: p, maintenance: { drain: disruptive }, namespaces: [edge] } }\n")],
        "declare `maintenance` on its cluster"
    )]
    #[case::maintenance_without_nodes(
        &[("buckle.yaml", "version: 3\nfleet:\n  targets:\n    c: { driver: kubernetes, served_by: 'true', spec: { maintenance: { drain: always } } }\n")],
        "declares no `hosts`"
    )]
    #[case::scoped_without_namespaces(
        &[("buckle.yaml", "version: 3\nfleet:\n  targets:\n    p: { driver: nomad, served_by: 'true', hosts: 'true' }\n    c: { driver: nomad, spec: { cluster: p } }\n")],
        "lists no `namespaces`"
    )]
    #[case::scopes_overlap(
        &[("buckle.yaml", "version: 3\nfleet:\n  targets:\n    p: { driver: nomad, served_by: 'true', hosts: 'true' }\n    a: { driver: nomad, spec: { cluster: p, namespaces: [edge, public] } }\n    b: { driver: nomad, spec: { cluster: p, namespaces: [public] } }\n")],
        "which the scoped target 'a' already owns"
    )]
    #[case::unplaced_workload_reaches_a_scoped_target(
        &[("buckle.yaml", SCOPED_FLEET), ("nomad/a/unit.yaml", "spec:\n  resources: [a.nomad.hcl]\n"), ("nomad/a/a.nomad.hcl", "job {}")],
        "on the scoped target 'public' without a `namespace`"
    )]
    #[case::namespace_outside_the_scope(
        &[("buckle.yaml", SCOPED_FLEET), ("nomad/a/unit.yaml", "when: 'target.id == \"public\"'\nspec:\n  namespace: internal\n  resources: [a.nomad.hcl]\n"), ("nomad/a/a.nomad.hcl", "job {}")],
        "which is outside it"
    )]
    #[case::cluster_wide_object_on_a_scoped_target(
        &[("buckle.yaml", SCOPED_FLEET), ("nomad/a/unit.yaml", "when: 'target.id == \"public\"'\nspec:\n  namespace: edge\n  resources: [edge.namespace.hcl]\n"), ("nomad/a/edge.namespace.hcl", "namespace {}")],
        "manage it from a unit on 'nomad'"
    )]
    #[case::cluster_workload_inside_a_scope(
        &[("buckle.yaml", SCOPED_FLEET), ("nomad/a/unit.yaml", "when: 'target.id == \"nomad\"'\nspec:\n  namespace: edge\n  resources: [a.nomad.hcl]\n"), ("nomad/a/a.nomad.hcl", "job {}")],
        "which belongs to the scoped target 'public'"
    )]
    #[case::secret_of_an_outside_target(
        &[("buckle.yaml", "version: 3\nfleet:\n  targets:\n    lan: { driver: notes, served_by: 'true', spec: { key: '{{ secrets.nope }}' } }\n")],
        "nope"
    )]
    #[case::template_of_an_outside_unit(
        &[("buckle.yaml", OUTSIDE_FLEET), ("notes/a/unit.yaml", "spec: { text: '{{ vars.x' }\n")],
        "notes/a/unit.yaml spec"
    )]
    #[case::one_id_for_two_drivers(
        &[("buckle.yaml", OUTSIDE_FLEET), ("notes/a/unit.yaml", ""), ("nomad/a/unit.yaml", "")],
        "cannot share one"
    )]
    #[case::a_group_nobody_declares(
        &[("buckle.yaml", FLEET), ("nomad/a/unit.yaml", "when: 'target.groups contains \"nomda\"'\n")],
        "reads the group 'nomda'"
    )]
    fn invalid_configurations_are_reported(#[case] files: &[(&str, &str)], #[case] needle: &str) {
        let errors = errors(files);
        assert!(
            errors.iter().any(|e| e.contains(needle)),
            "expected {needle:?} in {errors:#?}"
        );
    }

    #[test]
    fn a_scoped_target_takes_what_it_leaves_out_from_its_cluster() {
        let rev = load(&[
            ("buckle.yaml", SCOPED_FLEET),
            (
                "nomad/platform/unit.yaml",
                "when: 'target.id == \"nomad\"'\nspec:\n  resources: [edge.namespace.hcl]\n",
            ),
            ("nomad/platform/edge.namespace.hcl", "namespace {}"),
            (
                "nomad/site/unit.yaml",
                "when: 'target.id == \"public\"'\nneeds: ['nomad/platform@nomad']\nspec:\n  namespace: edge\n  resources: [site.nomad.hcl]\n",
            ),
            ("nomad/site/site.nomad.hcl", "job {}"),
        ]);
        let report = validate_targets(&rev);
        assert!(report.errors.is_empty(), "{:#?}", report.errors);

        let (parent, scoped) = (
            &rev.fleet.fleet.clusters["nomad"],
            &rev.fleet.fleet.clusters["public"],
        );
        assert_eq!(scoped.api, parent.api);
        assert_eq!(scoped.identity, parent.identity);
        assert_eq!(
            scoped.served_by.as_ref().map(|f| f.raw()),
            parent.served_by.as_ref().map(|f| f.raw())
        );
        assert_eq!(rev.fleet.bounds("public").namespaces, ["edge", "public"]);
        assert_eq!(rev.fleet.bounds("nomad").excluded, ["edge", "public"]);
    }

    #[test]
    fn a_valid_cluster_layer_has_no_errors() {
        let rev = load(&[
            (
                "buckle.yaml",
                "version: 3
fleet:
  groups:
    home-cluster: 'target.labels.site == \"home\"'
    nomad: 'true'
  targets:
    home-nomad: { driver: nomad, labels: { site: home }, served_by: 'plugin.labels.role == \"server\"', hosts: 'target.groups contains \"nomad\"', spec: { identity: 'secret://NOMAD_TOKEN' } }
    team-a: { driver: nomad, spec: { cluster: home-nomad, namespaces: [team-a] } }
secrets:
  NOMAD_TOKEN: { env: NOMAD_TOKEN }
  DB: { env: DB }
",
            ),
            ("host/docker/unit.yaml", ""),
            (
                "host/proxy/unit.yaml",
                "needs: ['nomad/paste']\n",
            ),
            (
                "nomad/paste/unit.yaml",
                "when: 'target.groups contains \"home-cluster\"'
needs: ['host/docker']
spec:
  resources:
    - paste.volume.hcl
    - { secret: nomad/jobs/paste, items: { db: '{{ secrets.DB }}' } }
    - { file: paste.nomad.hcl.j2, live_vars: [version], ignore: ['Meta[autoupdate.*]'] }
  restart_on: [nomad/jobs/paste]
  actions:
    backfill: { dispatch: { job: paste-maintenance, meta: { task: backfill } }, confirm: true }
",
            ),
            (
                "nomad/paste/paste.nomad.hcl.j2",
                "job \"paste\" {}",
            ),
            ("nomad/paste/paste.volume.hcl", "volume {}"),
        ]);
        let report = validate_targets(&rev);
        assert_eq!(report.errors, Vec::new(), "{report}");
        assert_eq!(report.warnings, Vec::new(), "{report}");
    }

    #[rstest]
    #[case::by_kind("when: 'target.driver == \"nomad\"'\nspec:\n  resources: [a.nomad.hcl]\n")]
    #[case::by_label("when: 'target.labels.site == \"home\"'\nspec:\n  resources: [a.nomad.hcl]\n")]
    #[case::secrets_alone("spec:\n  resources: [{ secret: s, items: { A: x } }]\n")]
    fn workloads_narrowed_to_their_scheduler_are_valid(#[case] workload: &str) {
        let errors = errors(&[
            ("buckle.yaml", MIXED_FLEET),
            ("nomad/a/unit.yaml", workload),
            ("nomad/a/a.nomad.hcl", "job {}"),
        ]);
        assert_eq!(errors, Vec::<String>::new());
    }

    #[test]
    fn a_unit_without_resources_and_a_job_before_its_volume_warn() {
        let rev = load(&[
            ("buckle.yaml", FLEET),
            ("nomad/a/unit.yaml", ""),
            (
                "nomad/b/unit.yaml",
                "spec:\n  resources: [b.nomad.hcl, b.volume.hcl]\n",
            ),
            ("nomad/b/b.nomad.hcl", ""),
            ("nomad/b/b.volume.hcl", ""),
            ("nomad/c/unit.yaml", "when: 'target.id == \"nas\"'\n"),
            ("kubernetes/d/unit.yaml", ""),
        ]);
        let report = validate_targets(&rev);
        assert!(report.is_ok(), "{report}");
        let warnings: Vec<String> = report.warnings.iter().map(|w| w.to_string()).collect();
        for needle in [
            "nothing is applied",
            "job b.nomad.hcl before volume b.volume.hcl",
            "nomad/c/unit.yaml: runs nowhere: its `when` selects none",
            "kubernetes/d/unit.yaml: runs nowhere: buckle.yaml declares no target",
        ] {
            assert!(
                warnings.iter().any(|w| w.contains(needle)),
                "{needle}: {warnings:?}"
            );
        }
    }

    #[test]
    fn workloads_select_clusters_by_their_context() {
        let rev = load(&[
            ("buckle.yaml", FLEET),
            ("nomad/all/unit.yaml", "spec:\n  resources: [a.nomad.hcl]\n"),
            ("kubernetes/k8s/unit.yaml", "spec:\n  resources: [a.yaml]\n"),
            ("nomad/all/a.nomad.hcl", ""),
            ("kubernetes/k8s/a.yaml", ""),
        ]);
        let ctx = crate::selectors::HostContext::for_cluster(
            crate::selectors::HostIdentity {
                id: "home-nomad".into(),
                labels: Default::default(),
            },
            Driver::Nomad,
        );
        let names: Vec<&str> = selected_workloads(&rev, &ctx)
            .iter()
            .map(|w| w.config.name.as_str())
            .collect();
        assert_eq!(names, vec!["all"]);
    }

    /// A placement needing a workload its cluster rolls out in a later phase
    /// is a warning (it waits for the need to be running) or, under
    /// `dependencies.across_phases: refuse`, an error.
    #[test]
    fn needs_reach_groups_and_single_placements() {
        let fleet = "version: 3
fleet:
  groups:
    servers: 'target.labels.role == \"server\"'
  targets:
    home-nomad: { driver: nomad, served_by: 'true', hosts: 'true' }
";
        let rev = load(&[
            ("buckle.yaml", fleet),
            (
                "host/agent/unit.yaml",
                "needs: ['group:servers', 'nomad/a@home-nomad', 'nomad/a@elsewhere']\nparallel: 50%\nmax_failures: 1\n",
            ),
            (
                "nomad/a/unit.yaml",
                "needs: ['group:servers']\nparallel: 1\nspec:\n  resources: [a.nomad.hcl]\n",
            ),
            ("nomad/a/a.nomad.hcl", "job {}"),
        ]);
        let report = validate_targets(&rev);
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        // The one cluster buckle.yaml does not declare is pointed out.
        let warnings: Vec<String> = report.warnings.iter().map(|w| w.to_string()).collect();
        assert!(
            warnings.iter().any(|w| w.contains("'elsewhere'")),
            "{warnings:?}"
        );
        assert!(
            !warnings.iter().any(|w| w.contains("'home-nomad'")),
            "{warnings:?}"
        );
        let agent = &rev.module("agent").unwrap().config;
        assert_eq!(agent.parallel, Some(crate::model::Parallelism::Percent(50)));
        assert_eq!(
            agent.max_failures,
            Some(crate::model::Parallelism::Count(1))
        );
        assert_eq!(
            rev.workload("a").unwrap().config.parallel,
            Some(crate::model::Parallelism::Count(1))
        );
    }

    #[rstest]
    #[case::warn("", false)]
    #[case::refuse("  dependencies: { across_phases: refuse }\n", true)]
    fn a_need_on_a_later_phase_warns_or_is_refused(#[case] policy: &str, #[case] refused: bool) {
        let fleet = format!(
            "version: 3\nfleet:\n  targets:\n    home-nomad: {{ driver: nomad }}\nrollout:\n  phases:\n    - {{ name: canary, select: 'unit.labels.tier == \"canary\"' }}\n    - {{ name: all, select: 'true' }}\n{policy}"
        );
        let rev = load(&[
            ("buckle.yaml", fleet.as_str()),
            (
                "nomad/app/unit.yaml",
                "labels: { tier: canary }\nneeds: [nomad/postgres]\nspec:\n  resources: [app.nomad.hcl]\n",
            ),
            ("nomad/app/app.nomad.hcl", "job {}"),
            (
                "nomad/postgres/unit.yaml",
                "spec:\n  resources: [postgres.nomad.hcl]\n",
            ),
            ("nomad/postgres/postgres.nomad.hcl", "job {}"),
        ]);
        let report = validate_targets(&rev);
        let (found, other) = if refused {
            (&report.errors, &report.warnings)
        } else {
            (&report.warnings, &report.errors)
        };
        assert!(
            found
                .iter()
                .any(|i| i.to_string().contains("later phase 'all'")),
            "{report}"
        );
        assert!(
            !other.iter().any(|i| i.to_string().contains("later phase")),
            "{report}"
        );
    }
}
