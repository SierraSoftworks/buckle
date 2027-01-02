//! Revision validation: everything that can be checked without a host (names,
//! graph, kinds, handler references, secret declarations, template syntax) and,
//! given a facts fixture, everything up to planning (vars, selection, spec
//! rendering, resource keys).

use super::{Revision, graph::Graph};
use crate::facts::Facts;
use crate::model::{Driver, TaskDecl, UnitId};
use crate::selectors::{HostContext, HostIdentity, SelectorUse, selector_problems};
use crate::stacks::OutputRef;
use crate::template::Templater;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};
use std::sync::LazyLock;

/// One problem found while validating.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidationIssue {
    /// The module the issue belongs to, when it is module-scoped.
    #[serde(default)]
    pub module: Option<String>,
    /// Where in the configuration: `buckle.yaml vars[1]`, `host/nomad/unit.yaml spec.tasks[3]`, …
    pub location: String,
    pub message: String,
}

impl std::fmt::Display for ValidationIssue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.location, self.message)
    }
}

/// Everything found while validating a revision. Errors make the revision
/// unusable; warnings are worth showing.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidationReport {
    #[serde(default)]
    pub errors: Vec<ValidationIssue>,
    #[serde(default)]
    pub warnings: Vec<ValidationIssue>,
}

impl ValidationReport {
    pub fn is_ok(&self) -> bool {
        self.errors.is_empty()
    }

    pub fn error(
        &mut self,
        module: Option<&str>,
        location: impl Into<String>,
        message: impl Into<String>,
    ) {
        self.errors.push(ValidationIssue {
            module: module.map(str::to_owned),
            location: location.into(),
            message: message.into(),
        });
    }

    pub fn warning(
        &mut self,
        module: Option<&str>,
        location: impl Into<String>,
        message: impl Into<String>,
    ) {
        self.warnings.push(ValidationIssue {
            module: module.map(str::to_owned),
            location: location.into(),
            message: message.into(),
        });
    }

    pub fn merge(&mut self, other: ValidationReport) {
        self.errors.extend(other.errors);
        self.warnings.extend(other.warnings);
    }

    /// `Ok(self)` when there are no errors, else a user error listing them.
    pub fn into_result(self) -> crate::Result<ValidationReport> {
        if self.is_ok() {
            return Ok(self);
        }
        let list = self
            .errors
            .iter()
            .map(|e| format!("  - {e}"))
            .collect::<Vec<_>>()
            .join("\n");
        Err(crate::error::user(
            format!(
                "The configuration has {} validation error{}:\n{list}",
                self.errors.len(),
                if self.errors.len() == 1 { "" } else { "s" }
            ),
            &["Fix the listed problems and run `buckle validate` again."],
        ))
    }
}

impl std::fmt::Display for ValidationReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for e in &self.errors {
            writeln!(f, "error: {e}")?;
        }
        for w in &self.warnings {
            writeln!(f, "warning: {w}")?;
        }
        if self.errors.is_empty() && self.warnings.is_empty() {
            writeln!(f, "ok: no problems found")?;
        }
        Ok(())
    }
}

static SECRET_REF: LazyLock<regex::Regex> = LazyLock::new(|| {
    // `secrets` must start a word (not `mysecrets.x`, not `host.secrets.x`);
    // the regex crate has no look-behind, so the boundary is matched as a
    // non-capturing prefix.
    regex::Regex::new(
        r#"(?:^|[^A-Za-z0-9_.])secrets\s*(?:\.\s*([A-Za-z_][A-Za-z0-9_]*)|\[\s*(?:"([^"]+)"|'([^']+)')\s*\])"#,
    )
    .expect("static regex compiles")
});

/// The secret names referenced by a piece of text: `secrets.NAME` (with or
/// without `.present` / `.fingerprint`) and the subscript forms
/// `secrets["NAME"]` / `secrets['NAME']`. `secrets` must begin a word, so
/// `mysecrets.x` and `host.secrets.x` are not references.
pub fn secret_references(text: &str) -> BTreeSet<String> {
    SECRET_REF
        .captures_iter(text)
        .filter_map(|c| {
            c.get(1)
                .or_else(|| c.get(2))
                .or_else(|| c.get(3))
                .map(|m| m.as_str().to_owned())
        })
        .collect()
}

fn module_file(module: &str) -> String {
    UnitId::new(Driver::Host, module).file()
}

/// Checks the text of a revision: the secrets it references are declared,
/// its templates compile and read names that exist, and so do its selectors.
pub(super) struct Texts<'a> {
    secrets: BTreeSet<&'a str>,
    groups: BTreeSet<&'a str>,
    pub templater: Templater,
}

impl<'a> Texts<'a> {
    pub fn new(revision: &'a Revision) -> Self {
        Self {
            secrets: revision.fleet.secrets.keys().map(String::as_str).collect(),
            groups: revision
                .fleet
                .fleet
                .groups
                .keys()
                .map(String::as_str)
                .collect(),
            templater: Templater::new(),
        }
    }

    pub fn secrets(
        &self,
        report: &mut ValidationReport,
        owner: Option<&str>,
        at: &str,
        text: &str,
    ) {
        for name in secret_references(text) {
            if !self.secrets.contains(name.as_str()) {
                report.error(
                    owner,
                    at,
                    format!("references the secret '{name}', which buckle.yaml does not declare under `secrets`"),
                );
            }
        }
    }

    pub fn template(
        &self,
        report: &mut ValidationReport,
        owner: Option<&str>,
        at: &str,
        text: &str,
    ) {
        if !Templater::needs_render(text) {
            return;
        }
        if let Err(e) = self.templater.check(text) {
            report.error(
                owner,
                at,
                format!("template does not compile: {}", e.message()),
            );
        }
        for problem in self.templater.unknown_names(text) {
            report.error(owner, at, problem);
        }
    }

    /// The groups that the selector `raw` names and the fleet does not
    /// declare: nothing is in one.
    fn groups(&self, raw: &str) -> Vec<String> {
        GROUP_REF
            .captures_iter(raw)
            .filter_map(|c| c.get(1).or_else(|| c.get(2)))
            .map(|m| m.as_str())
            .filter(|g| {
                !self
                    .groups
                    .iter()
                    .any(|known| known.eq_ignore_ascii_case(g))
            })
            .map(|g| {
                format!(
                    "reads the group '{g}', which `fleet.groups` in buckle.yaml does not declare"
                )
            })
            .collect()
    }

    /// A selector that chooses what something applies to.
    pub fn selector(
        &self,
        report: &mut ValidationReport,
        owner: Option<&str>,
        at: &str,
        raw: &str,
    ) {
        self.secrets(report, owner, at, raw);
        for problem in selector_problems(raw, SelectorUse::Select) {
            report.error(owner, at, problem);
        }
        for problem in self.groups(raw) {
            report.error(owner, at, problem);
        }
    }
}

/// The literal of `target.groups contains "x"` and of `"x" in target.groups`.
static GROUP_REF: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(
        r#"(?i)target\.groups\s+contains(?:_cs)?\s+["']([^"']+)["']|["']([^"']+)["']\s+in(?:_cs)?\s+target\.groups"#,
    )
    .expect("static regex compiles")
});

/// What `spec` gets wrong by the kind's own `schema`: a key it does not
/// take, or one that it needs and is not there. A spec in a short form (a
/// text, a list) is read on the host alone.
fn spec_problems(schema: &schemars::Schema, spec: &serde_yaml::Value) -> Vec<String> {
    let (Some(fields), Some(map)) = (
        schema.get("properties").and_then(|p| p.as_object()),
        spec.as_mapping(),
    ) else {
        return Vec::new();
    };
    let given: Vec<&str> = map.keys().filter_map(|k| k.as_str()).collect();
    let mut out: Vec<String> = Vec::new();
    if schema.get("additionalProperties") == Some(&serde_json::Value::Bool(false))
        || schema.get("unevaluatedProperties") == Some(&serde_json::Value::Bool(false))
    {
        out.extend(given.iter().filter(|k| !fields.contains_key(**k)).map(|k| {
            let takes: Vec<&str> = fields.keys().map(String::as_str).collect();
            format!("does not take `{k}`; it takes {}", takes.join(", "))
        }));
    }
    let required = schema.get("required").and_then(|r| r.as_array());
    out.extend(
        required
            .into_iter()
            .flatten()
            .filter_map(|k| k.as_str())
            .filter(|k| !given.contains(k))
            .map(|k| format!("needs `{k}`")),
    );
    out
}

/// Why the file that the task `decl` names cannot be there, when its name
/// is known before the host is.
fn missing_file(module: &super::LoadedModule, decl: &TaskDecl) -> Option<String> {
    if !["file.copy", "file.template", "file.tree"].contains(&decl.kind.as_str()) {
        return None;
    }
    let src = decl.spec.get("src")?.as_str()?;
    if Templater::needs_render(src) || module.source.has(src.as_ref()) != Some(false) {
        return None;
    }
    let beside = format!("files/{src}");
    let hint = match module.source.has(beside.as_ref()) {
        Some(true) => format!("; `{beside}` is, so move it beside unit.yaml"),
        _ => String::new(),
    };
    Some(format!(
        "names the file '{src}', which is not in {}/{hint}",
        module.config.path()
    ))
}

/// Collects every string scalar in a YAML value.
pub(super) fn yaml_strings<'a>(value: &'a serde_yaml::Value, out: &mut Vec<&'a str>) {
    match value {
        serde_yaml::Value::String(s) => out.push(s),
        serde_yaml::Value::Sequence(items) => items.iter().for_each(|v| yaml_strings(v, out)),
        serde_yaml::Value::Mapping(map) => map.iter().for_each(|(k, v)| {
            yaml_strings(k, out);
            yaml_strings(v, out);
        }),
        serde_yaml::Value::Tagged(t) => yaml_strings(&t.value, out),
        _ => {}
    }
}

/// Collects every string in a JSON value, the keys left out.
pub(super) fn json_strings<'a>(value: &'a serde_json::Value, out: &mut Vec<&'a str>) {
    match value {
        serde_json::Value::String(s) => out.push(s),
        serde_json::Value::Array(items) => items.iter().for_each(|v| json_strings(v, out)),
        serde_json::Value::Object(map) => map.values().for_each(|v| json_strings(v, out)),
        _ => {}
    }
}

/// Every string in `value` as the templater reads it, one per line: what to
/// search for the names a template may mention. YAML would escape the quotes
/// in `units['terraform/dns']`.
pub fn template_text(value: &impl serde::Serialize) -> String {
    let value = serde_yaml::to_value(value).unwrap_or_default();
    let mut strings = Vec::new();
    yaml_strings(&value, &mut strings);
    strings.join("\n")
}

/// Static validation of a revision (design §03, §04, §05, §06): `needs`
/// resolve and form a DAG, task and health kinds exist, handler
/// references resolve, every referenced secret is declared, templates compile.
pub fn validate(revision: &Revision) -> crate::Result<ValidationReport> {
    let mut report = ValidationReport::default();
    let texts = Texts::new(revision);

    super::trust::validate_trust(&mut report, &revision.fleet);

    // Fleet-level text.
    for (name, selector) in &revision.fleet.fleet.groups {
        let location = format!("buckle.yaml fleet.groups.{name}");
        texts.selector(&mut report, None, &location, selector.raw());
    }
    for (i, phase) in revision.fleet.rollout.phases.iter().enumerate() {
        let location = format!("buckle.yaml rollout.phases[{i}].select");
        texts.selector(&mut report, None, &location, phase.select.raw());
    }
    for (i, overlay) in revision.fleet.vars.iter().enumerate() {
        let location = format!("buckle.yaml vars[{i}]");
        if let Some(when) = &overlay.when {
            texts.selector(&mut report, None, &location, when.raw());
        }
        if overlay.file.is_none() && overlay.values.is_empty() {
            report.warning(
                None,
                &location,
                "overlay has neither `file` nor `values` and does nothing",
            );
        }
        for (k, v) in &overlay.values {
            let mut strings = Vec::new();
            yaml_strings(v, &mut strings);
            for s in strings {
                let loc = format!("{location}.values.{k}");
                texts.secrets(&mut report, None, &loc, s);
                texts.template(&mut report, None, &loc, s);
            }
        }
    }
    for (path, content) in &revision.var_files {
        let mut strings = Vec::new();
        yaml_strings(content, &mut strings);
        let location = path.display().to_string();
        for s in strings {
            texts.secrets(&mut report, None, &location, s);
            texts.template(&mut report, None, &location, s);
        }
    }

    // Schedules: the expression, and an action the revision declares.
    for (name, schedule) in &revision.schedules {
        let location = format!("schedules/{name}.yaml");
        for problem in schedule.problems() {
            report.error(None, &location, problem);
        }
        if let Some(select) = &schedule.select {
            texts.selector(&mut report, None, &location, select.raw());
        }
        let owner = &schedule.unit;
        let action = schedule.action.as_str();
        if crate::model::reserved_action(action) {
            report.error(
                None,
                &location,
                format!("runs '{action}', which only Suspend and Resume run"),
            );
            continue;
        }
        let workload = revision
            .workload(&owner.id)
            .filter(|w| w.config.path() == *owner);
        let confirm = if owner.driver.cluster().is_some() {
            workload.map(|w| {
                w.config
                    .implicit_actions()
                    .iter()
                    .find(|i| i.name == action)
                    .map(|i| Some(i.confirm))
                    .or_else(|| {
                        w.task_actions
                            .iter()
                            .any(|t| t.name == action)
                            .then_some(Some(false))
                    })
                    .or_else(|| w.config.actions.get(action).map(|d| Some(d.confirm)))
                    .flatten()
            })
        } else {
            revision
                .modules
                .iter()
                .find(|m| m.config.path() == *owner)
                .map(|m| m.config.actions.get(action).map(|d| d.confirm))
        };
        match confirm {
            None => report.error(
                None,
                &location,
                format!("runs an action of `{owner}`, which does not exist"),
            ),
            Some(None) => report.error(
                None,
                &location,
                format!("runs the action '{action}', which `{owner}` does not declare"),
            ),
            Some(Some(true)) if schedule.note.trim().is_empty() => report.error(
                None,
                &location,
                format!("the action '{action}' asks for confirmation: give the schedule a `note` for the audit log"),
            ),
            Some(Some(_)) => {}
        }
    }

    // Edges that leave the host are checked in `validate_targets`.
    let mut graph = Graph::new();
    for m in &revision.modules {
        graph.add(&m.config.name, &m.config.module_needs());
        for need in &m.config.needs {
            let Some(need) = need.on(Driver::Host) else {
                continue;
            };
            if revision.module(need).is_none() {
                report.error(
                    Some(&m.config.name),
                    module_file(&m.config.name),
                    format!("needs `host/{need}`, which does not exist"),
                );
            }
            if need == m.config.name {
                report.error(
                    Some(&m.config.name),
                    module_file(&m.config.name),
                    "a unit cannot need itself",
                );
            }
        }
    }
    if let Some(cycle) = graph.find_cycle() {
        report.error(
            None,
            "needs",
            format!(
                "the `needs` of host units form a cycle: {}",
                cycle
                    .iter()
                    .map(|id| format!("host/{id}"))
                    .collect::<Vec<_>>()
                    .join(" -> ")
            ),
        );
    }

    // Per module: kinds, handlers, secrets, templates.
    let handler_names: HashMap<&str, BTreeSet<&str>> = revision
        .modules
        .iter()
        .map(|m| {
            (
                m.config.name.as_str(),
                m.config.handlers.keys().map(String::as_str).collect(),
            )
        })
        .collect();
    for m in &revision.modules {
        let name = m.config.name.as_str();
        let file = module_file(name);
        if let Some(when) = &m.config.when {
            let location = format!("{file} when");
            texts.selector(&mut report, Some(name), &location, when.raw());
        }
        for (key, value) in &m.config.labels {
            if !(value.is_string() || value.is_bool() || value.is_number()) {
                report.error(
                    Some(name),
                    format!("{file} labels.{key}"),
                    "a label must be a string, number or boolean",
                );
            }
        }
        for (k, v) in &m.config.vars {
            let mut strings = Vec::new();
            yaml_strings(v, &mut strings);
            for s in strings {
                let loc = format!("{file} vars.{k}");
                texts.secrets(&mut report, Some(name), &loc, s);
                texts.template(&mut report, Some(name), &loc, s);
            }
        }
        for provider in &m.config.facts.provides {
            if !crate::facts::registry().contains_key(provider.as_str()) {
                report.warning(
                    Some(name),
                    format!("{file} spec.facts.provides"),
                    format!("the fact provider '{provider}' is not built into this Buckle"),
                );
            }
        }
        let check_decl = |report: &mut ValidationReport, decl: &TaskDecl, location: &str| {
            if let Some(problem) = after_unsupported(decl) {
                report.error(Some(name), location, problem);
            }
            match crate::task::registry().get(decl.kind.as_str()) {
                None => report.error(
                    Some(name),
                    location,
                    format!("'{}' is not a task kind this Buckle knows about", decl.kind),
                ),
                Some(kind) => {
                    for problem in spec_problems(&kind.schema(), &decl.spec) {
                        report.error(Some(name), location, problem);
                    }
                }
            }
            if let Some(problem) = missing_file(m, decl) {
                report.error(Some(name), location, problem);
            }
            let mut strings = Vec::new();
            yaml_strings(&decl.spec, &mut strings);
            for s in strings {
                texts.secrets(report, Some(name), location, s);
                texts.template(report, Some(name), location, s);
            }
            if let Some(problem) = cluster_node_problem(decl, &revision.fleet) {
                report.error(Some(name), location, problem);
            }
            if let Some(when) = &decl.when {
                texts.selector(report, Some(name), &format!("{location} when"), when.raw());
            }
            for notify in &decl.notify {
                let (target_module, handler) = match notify.split_once(':') {
                    Some((m, h)) => (m, h),
                    None => (name, notify.as_str()),
                };
                match handler_names.get(target_module) {
                    None => report.error(Some(name), location, format!("notifies 'host/{notify}', but there is no unit `host/{target_module}`")),
                    Some(handlers) if !handlers.contains(handler) => report.error(
                        Some(name),
                        location,
                        format!("notifies '{handler}', but `host/{target_module}` declares no such handler"),
                    ),
                    Some(_) => {}
                }
            }
        };
        for (i, decl) in m.config.tasks.iter().enumerate() {
            let location = format!("{file} spec.tasks[{i}] ({})", decl.kind);
            check_decl(&mut report, decl, &location);
            if let Some(problem) = command_run_without_id(decl) {
                report.error(Some(name), &location, problem);
            } else if let Some(problem) = command_run_templated_without_id(decl) {
                report.warning(Some(name), &location, problem);
            }
            if let Some(problem) = cluster_node_maintenance_problem(decl, &revision.fleet) {
                report.error(Some(name), &location, problem);
            }
        }
        for (hname, decl) in &m.config.handlers {
            let location = format!("{file} spec.handlers.{hname} ({})", decl.kind);
            check_decl(&mut report, decl, &location);
            if let Some(problem) = cluster_node_maintenance_problem(decl, &revision.fleet) {
                report.error(Some(name), &location, problem);
            }
        }
        for (aname, action) in &m.config.actions {
            let location = format!("{file} spec.actions.{aname} ({})", action.task.kind);
            check_decl(&mut report, &action.task, &location);
            if crate::model::reserved_action(aname)
                && ![crate::model::SUSPEND_ACTION, crate::model::RESUME_ACTION]
                    .contains(&aname.as_str())
            {
                report.error(
                    Some(name),
                    &location,
                    format!(
                        "'{aname}' is not an action Buckle runs: names that start with `@` are its own ({} and {})",
                        crate::model::SUSPEND_ACTION,
                        crate::model::RESUME_ACTION
                    ),
                );
            }
            for key in action.unsupported_keys() {
                report.error(
                    Some(name),
                    &location,
                    format!("an action does not take `{key}`: it owns no resource, so it has no id, removal or task order"),
                );
            }
        }
        for (i, h) in m.config.health.iter().enumerate() {
            let location = format!("{file} health[{i}] ({})", h.display_name());
            match crate::health::registry().get(h.check.kind.as_str()) {
                None => report.error(
                    Some(name),
                    &location,
                    format!(
                        "'{}' is not a health check kind this Buckle knows about",
                        h.check.kind
                    ),
                ),
                Some(kind) => {
                    for problem in spec_problems(&kind.schema(), &h.check.spec) {
                        report.error(Some(name), &location, problem);
                    }
                }
            }
            if h.check.kind == "filter"
                && let Some(expr) = h.check.spec.get("expr").and_then(|e| e.as_str())
                && !Templater::needs_render(expr)
            {
                let location = format!("{location} expr");
                match crate::Filter::new(expr) {
                    Ok(_) => texts.selector(&mut report, Some(name), &location, expr),
                    Err(e) => report.error(
                        Some(name),
                        &location,
                        format!(
                            "is not a valid selector: {}",
                            crate::model::brief(&e.to_string())
                        ),
                    ),
                }
            }
            let mut strings = Vec::new();
            yaml_strings(&h.check.spec, &mut strings);
            for s in strings {
                texts.secrets(&mut report, Some(name), &location, s);
                texts.template(&mut report, Some(name), &location, s);
            }
        }
        for (path, source) in &m.templates {
            let location = format!("host/{name}/{}", path.display());
            texts.secrets(&mut report, Some(name), &location, source);
            texts.template(&mut report, Some(name), &location, source);
        }
    }

    report.merge(super::targets::validate_targets(revision));

    Ok(report)
}

/// What a dry planning pass decided for one host (`buckle validate --facts`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostSummary {
    pub host: String,
    /// Fleet groups the host is a member of.
    pub groups: Vec<String>,
    /// Modules selected, in dependency order.
    pub selected: Vec<String>,
    pub skipped: Vec<String>,
    /// Modules whose `when` reads facts a selected module provides: decided
    /// on the host after that module applies.
    #[serde(default)]
    pub conditional: Vec<String>,
    /// Modules whose selection cannot be decided from these facts.
    #[serde(default)]
    pub indeterminate: Vec<crate::plan::Indeterminate>,
}

/// Static validation plus a dry planning pass for one host described by
/// `host` and `facts`: groups, vars, module selection, spec rendering, spec
/// parsing and resource keys (duplicates are errors). No task `plan` runs and
/// the host is never inspected, so this is safe on any machine.
pub async fn validate_with_facts(
    revision: &Revision,
    host: &HostIdentity,
    facts: &Facts,
) -> crate::Result<ValidationReport> {
    Ok(validate_host(revision, host, facts).await?.0)
}

/// [`validate_with_facts`], also returning what was decided for the host
/// (`None` when static validation already failed). Module-scoped problems are
/// reported per module; an indeterminate module is a warning.
pub async fn validate_host(
    revision: &Revision,
    host: &HostIdentity,
    facts: &Facts,
) -> crate::Result<(ValidationReport, Option<HostSummary>)> {
    let mut report = validate(revision)?;
    if !report.is_ok() {
        return Ok((report, None));
    }
    let location = format!("host {}", host.id);
    match super::planner::dry_run(revision, host, facts).await {
        Ok(dry) => {
            for (module, message, is_error) in &dry.problems {
                if *is_error {
                    report.error(Some(module), &location, format!("host/{module}: {message}"));
                } else {
                    report.warning(Some(module), &location, format!("host/{module}: {message}"));
                }
            }
            for i in &dry.summary.indeterminate {
                report.warning(
                    Some(&i.module),
                    &location,
                    format!("host/{} is indeterminate: {}", i.module, i.reason),
                );
            }
            Ok((report, Some(dry.summary)))
        }
        Err(err) => {
            report.error(None, location, err.message());
            Ok((report, None))
        }
    }
}

/// `after:` is parsed but not implemented: tasks of a module run strictly in
/// order. Rather than silently ignoring it, it is rejected.
pub fn after_unsupported(decl: &TaskDecl) -> Option<String> {
    decl.after.as_ref().map(|_| {
        "sets `after:`, which this Buckle does not support: the tasks of a unit run one at a time in the order they are written; remove `after:` and order the tasks instead".to_owned()
    })
}

/// `command.run` is keyed by its rendered command line, so editing the
/// command (or a var inside it) turns the old resource into an orphan and runs
/// its `remove:`. A task with `remove:` must therefore carry an explicit `id`.
pub fn command_run_without_id(decl: &TaskDecl) -> Option<String> {
    let has_remove = decl
        .spec
        .as_mapping()
        .is_some_and(|m| m.contains_key(serde_yaml::Value::String("remove".into())));
    (decl.kind == "command.run" && has_remove && decl.id.is_none()).then(|| {
        "sets `remove:` but no `id`: a command.run is identified by its rendered command, so editing the command (or a var inside it) would run the old `remove:`; give the task a stable `id`".to_owned()
    })
}

/// A `cluster.node` names the cluster whose steward acts on the host's
/// node: one the fleet declares (unless its clusters are created through
/// the API alone), and never a scoped target, which has no nodes.
pub fn cluster_node_problem(decl: &TaskDecl, fleet: &crate::model::FleetConfig) -> Option<String> {
    if decl.kind != "cluster.node" {
        return None;
    }
    let cluster = decl
        .spec
        .as_mapping()?
        .get(serde_yaml::Value::String("cluster".into()))?
        .as_str()
        .filter(|c| !c.contains("{{"))?;
    match fleet.fleet.clusters.get(cluster) {
        Some(decl) => decl.cluster.as_ref().map(|parent| {
            format!(
                "names '{cluster}', a scoped target, which has no nodes of its own; name its cluster '{parent}'"
            )
        }),
        None if fleet.fleet.clusters.is_empty() => None,
        None => Some(format!(
            "names the cluster '{cluster}', which fleet.targets does not declare"
        )),
    }
}

/// A `cluster.node` task (or handler) that drains or undrains the node of
/// a cluster whose `maintenance` drains it: rollouts already take the node
/// out of scheduling and hand it back. The task would undo that in the
/// middle of a run (an undrain before the reboot), and would change the
/// host's plan between its approval and its apply. An action may still do
/// either on demand.
pub fn cluster_node_maintenance_problem(
    decl: &TaskDecl,
    fleet: &crate::model::FleetConfig,
) -> Option<String> {
    if decl.kind != "cluster.node" {
        return None;
    }
    let spec = decl.spec.as_mapping()?;
    let field = |key: &str| spec.get(serde_yaml::Value::String(key.into()))?.as_str();
    let op = field("op").filter(|op| matches!(*op, "drain" | "undrain"))?;
    let cluster = field("cluster")?;
    let maintenance = fleet.fleet.clusters.get(cluster)?.drains()?;
    Some(format!(
        "{op}s the node of '{cluster}', whose `maintenance.drain: {}` already has rollouts drain the node before a run that disrupts it and hand it back once the host is healthy; remove the task (an action may still {op} it on demand)",
        maintenance.drain
    ))
}

/// A `command.run` whose `run` is templated and has no `id` is re-keyed
/// whenever a var inside it changes: the plan shows the old command removed
/// and a new one added instead of a change to one resource. Harmless without
/// `remove:` (see [`command_run_without_id`]), but noisy, so it is a warning.
pub fn command_run_templated_without_id(decl: &TaskDecl) -> Option<String> {
    if decl.kind != "command.run" || decl.id.is_some() {
        return None;
    }
    let run = decl
        .spec
        .as_mapping()?
        .get(serde_yaml::Value::String("run".into()))?;
    let templated = serde_yaml::to_string(run).is_ok_and(|text| text.contains("{{"));
    templated.then(|| {
        "templates its `run:` but has no `id`: a command.run is identified by its rendered command, so changing a var inside it plans the old command as removed and a new one as added rather than a change; give the task a stable `id`".to_owned()
    })
}

/// Looks up the kind for `decl`, as a validation-friendly error.
pub(super) fn kind_of(decl: &TaskDecl) -> crate::Result<&'static dyn crate::task::DynTask> {
    crate::task::lookup(&decl.kind)
}

/// The selector context for `host` on `revision`: labels, `facts` (the
/// facts tree, `Null` when none are known) and the fleet's groups evaluated
/// in declaration order, so a group may refer to earlier ones. The server
/// builds this from a host record and the agent from its own state, so both
/// sides select the same modules for the same inputs.
pub fn host_context(
    revision: &Revision,
    host: HostIdentity,
    facts: &serde_json::Value,
) -> HostContext {
    with_groups(revision, HostContext::new(host).with_facts(facts.clone()))
}

/// The selector context for a cluster target: `target.*` and the fleet's
/// groups evaluated for it.
pub fn cluster_context(
    revision: &Revision,
    identity: HostIdentity,
    kind: crate::model::ClusterKind,
) -> HostContext {
    with_groups(revision, HostContext::for_cluster(identity, kind.into()))
}

/// The selector context of a placement: the cluster `cluster` describes
/// (`target.*`) holding `workload` (`unit.*`), with the fleet's groups
/// evaluated for the placement.
pub fn placement_context(
    revision: &Revision,
    cluster: &HostContext,
    workload: &crate::model::WorkloadConfig,
) -> HostContext {
    with_groups(revision, cluster.for_placement(workload.scope()))
}

/// `ctx` with the fleet's groups evaluated in declaration order, so a group
/// may refer to earlier ones.
pub fn with_groups(revision: &Revision, mut ctx: HostContext) -> HostContext {
    let mut groups = Vec::new();
    for (name, filter) in &revision.fleet.fleet.groups {
        if ctx.matches(filter) {
            groups.push(name.clone());
            ctx.groups = groups.clone();
        }
    }
    ctx.groups = groups;
    ctx
}

/// Whether a selector reads a fact that `facts` does not describe: there
/// are no facts at all, or the top-level fact the selector names has no
/// entry (a provider that has not reported yet). A provider that reported
/// `null` counts as known.
///
/// A `when` that reads unknown facts cannot be evaluated faithfully, so
/// [`secret_names_for_host`] treats its module as possibly selected rather
/// than definitely not: the server sees a host's facts only once the agent
/// has reported them, and withholding a secret on that account would make
/// the host's first plan fail.
pub fn reads_unknown_facts(raw: &str, facts: &serde_json::Value) -> bool {
    let refs = super::context::fact_references(raw);
    if refs.is_empty() {
        return false;
    }
    let Some(known) = facts.as_object() else {
        return true;
    };
    refs.iter().any(|path| {
        let top = path.split('.').next().unwrap_or(path);
        !known.contains_key(top)
    })
}

/// The declared secrets that the modules and vars overlays selected for the
/// host in `ctx` reference (design §06: a host receives exactly these). A
/// module or overlay whose `when` reads facts the context does not have
/// ([`reads_unknown_facts`]) is included, as it may well be selected once
/// they are known.
pub fn secret_names_for_host(revision: &Revision, ctx: &HostContext) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    for module in possible_modules(revision, ctx) {
        let cfg = &module.config;
        names.extend(secret_references(&template_text(cfg)));
        for (_, template) in &module.templates {
            names.extend(secret_references(template));
        }
    }
    for overlay in &revision.fleet.vars {
        if let Some(when) = &overlay.when
            && !ctx.matches(when)
            && !reads_unknown_facts(when.raw(), &ctx.facts)
        {
            continue;
        }
        names.extend(secret_references(&template_text(&overlay.values)));
        if let Some(file) = &overlay.file
            && let Some(value) = revision.var_files.get(file)
        {
            names.extend(secret_references(&template_text(value)));
        }
    }
    names.retain(|n| revision.fleet.secrets.contains_key(n));
    names
}

/// The modules `ctx` selects, and those whose `when` reads facts it lacks.
fn possible_modules<'a>(
    revision: &'a Revision,
    ctx: &'a HostContext,
) -> impl Iterator<Item = &'a super::LoadedModule> {
    revision.modules.iter().filter(|module| {
        let cfg = &module.config;
        cfg.when.as_ref().is_none_or(|when| {
            ctx.in_unit(cfg.scope()).matches(when) || reads_unknown_facts(when.raw(), &ctx.facts)
        })
    })
}

/// The stack outputs the modules selected on a host read, chosen as
/// [`secret_names_for_host`] chooses them.
pub fn outputs_for_host(revision: &Revision, ctx: &HostContext) -> BTreeSet<OutputRef> {
    if revision.stacks.is_empty() {
        return BTreeSet::new();
    }
    possible_modules(revision, ctx)
        .flat_map(super::LoadedModule::reads)
        .collect()
}

/// The stack outputs a cluster target's selected workloads read.
pub fn outputs_for_cluster(revision: &Revision, ctx: &HostContext) -> BTreeSet<OutputRef> {
    if revision.stacks.is_empty() {
        return BTreeSet::new();
    }
    super::targets::selected_workloads(revision, ctx)
        .into_iter()
        .flat_map(super::LoadedWorkload::reads)
        .collect()
}

/// The secrets a workload's definition and templates mention.
pub fn workload_secrets(workload: &super::LoadedWorkload) -> BTreeSet<String> {
    let mut names = secret_references(&template_text(&workload.config));
    for (_, template) in &workload.templates {
        names.extend(secret_references(template));
    }
    names
}

/// The declared secrets a cluster target's selected workloads and matching
/// vars overlays reference, plus those of its own `spec`:
/// what its executor receives with a targeted Assign. `of` is
/// [`workload_secrets`], or what it said before of the same revision.
pub fn secret_names_for_cluster(
    revision: &Revision,
    ctx: &HostContext,
    identity: Option<&str>,
    of: impl Fn(&super::LoadedWorkload) -> BTreeSet<String>,
) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    for workload in super::targets::selected_workloads(revision, ctx) {
        names.extend(of(workload));
    }
    for overlay in &revision.fleet.vars {
        if let Some(when) = &overlay.when
            && !ctx.matches(when)
        {
            continue;
        }
        names.extend(secret_references(&template_text(&overlay.values)));
        if let Some(file) = &overlay.file
            && let Some(value) = revision.var_files.get(file)
        {
            names.extend(secret_references(&template_text(value)));
        }
    }
    let declared = revision.fleet.fleet.clusters.get(&ctx.host.id);
    if let Some(spec) = declared.and_then(|target| target.spec.as_ref()) {
        names.extend(secret_references(&template_text(spec)));
    }
    names.extend(identity.map(str::to_owned));
    names.retain(|n| revision.fleet.secrets.contains_key(n));
    names
}

#[cfg(test)]
mod secret_scope_tests {
    use super::*;
    use crate::plan::RevisionId;

    fn write(root: &std::path::Path, rel: &str, content: &str) {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, content).unwrap();
    }

    fn revision() -> (tempfile::TempDir, Revision) {
        let repo = tempfile::tempdir().unwrap();
        write(
            repo.path(),
            "buckle.yaml",
            "version: 3\nfleet:\n  groups:\n    home: 'target.labels.site == \"home\"'\nvars:\n  - when: 'target.groups contains \"home\"'\n    values: { token: '{{ secrets.HOME_TOKEN }}' }\nsecrets:\n  ADMIN: { env: FLEET_ADMIN }\n  TS: { env: FLEET_TS }\n  CLOUD: { env: FLEET_CLOUD }\n  HOME_TOKEN: { env: FLEET_HOME }\n  BACKUP: { env: FLEET_BACKUP }\n",
        );
        write(
            repo.path(),
            "host/users/unit.yaml",
            "when: 'target.facts.os.family == \"debian\"'\nspec:\n  tasks:\n    - user.account: { name: a, password: '{{ secrets.ADMIN }}' }\n",
        );
        write(
            repo.path(),
            "host/tailscale/unit.yaml",
            "when: 'target.facts.os.family == \"debian\"'\nspec:\n  tasks:\n    - command.run: { run: [tailscale, up], env: { TS_AUTHKEY: '{{ secrets.TS }}' } }\n",
        );
        write(
            repo.path(),
            "host/cloud/unit.yaml",
            "when: 'target.facts.cloud.provider == \"oci\"'\nspec:\n  tasks:\n    - file.template: { src: c.j2, dest: /etc/c }\n",
        );
        write(repo.path(), "host/cloud/c.j2", "{{ secrets.CLOUD }}\n");
        write(
            repo.path(),
            "host/backup/unit.yaml",
            "when: 'target.labels.backup == true'\nspec:\n  tasks:\n    - command.run: { run: [rustic], env: { KEY: '{{ secrets.BACKUP }}' } }\n",
        );
        let rev = super::super::loader::load_dir(repo.path(), RevisionId::new("r")).unwrap();
        (repo, rev)
    }

    /// A name in quotes is found in a unit's own keys as in a template file,
    /// however YAML would quote the string around it.
    #[test]
    fn names_in_quotes_are_found_in_a_units_keys() {
        let config = crate::model::ModuleConfig::parse(
            "web",
            r#"spec:
  tasks:
    - command.run:
        run: [echo, "{{ units['terraform/dns'].outputs.zone }}"]
        env: { A: "{{ secrets['TOKEN'] }}" }
"#,
        )
        .unwrap();
        let text = template_text(&config);
        assert_eq!(
            secret_references(&text).into_iter().collect::<Vec<_>>(),
            ["TOKEN"]
        );
        let reads = crate::stacks::output_references(&text);
        assert!(
            reads
                .into_iter()
                .eq([crate::stacks::OutputRef::new("dns", "zone")])
        );
    }

    fn host(site: &str) -> HostIdentity {
        HostIdentity {
            id: "pi-1".into(),
            labels: [("site".to_string(), serde_json::Value::String(site.into()))]
                .into_iter()
                .collect(),
        }
    }

    fn names(rev: &Revision, facts: serde_json::Value) -> Vec<String> {
        let ctx = host_context(rev, host("home"), &facts);
        secret_names_for_host(rev, &ctx).into_iter().collect()
    }

    #[test]
    fn a_cluster_gets_the_secrets_of_its_selected_workloads_and_identity() {
        let repo = tempfile::tempdir().unwrap();
        write(
            repo.path(),
            "buckle.yaml",
            "version: 3\nfleet:\n  targets:\n    home-nomad: { driver: nomad, labels: { site: home } }\nvars:\n  - when: 'target.labels.site == \"home\"'\n    values: { region: '{{ secrets.REGION }}' }\n  - when: 'target.driver == \"host\"'\n    values: { token: '{{ secrets.HOST_ONLY }}' }\nsecrets:\n  DB: { env: A }\n  K8S: { env: B }\n  TOKEN: { env: C }\n  REGION: { env: D }\n  HOST_ONLY: { env: E }\n  ADMIN: { env: F }\n",
        );
        write(
            repo.path(),
            "nomad/atuin/unit.yaml",
            "when: 'target.driver == \"nomad\"'\nspec:\n  resources:\n    - { secret: nomad/jobs/atuin, items: { DB: '{{ secrets.DB }}' } }\n",
        );
        write(
            repo.path(),
            "kubernetes/grafana/unit.yaml",
            "spec:\n  resources: [{ secret: admin, items: { password: '{{ secrets.K8S }}' } }]\n",
        );
        write(
            repo.path(),
            "host/users/unit.yaml",
            "spec:\n  tasks:\n    - user.account: { name: a, password: '{{ secrets.ADMIN }}' }\n",
        );
        let rev = super::super::loader::load_dir(repo.path(), RevisionId::new("r")).unwrap();
        let ctx = cluster_context(
            &rev,
            HostIdentity {
                id: "home-nomad".into(),
                labels: [("site".to_string(), serde_json::json!("home"))]
                    .into_iter()
                    .collect(),
            },
            crate::model::ClusterKind::Nomad,
        );
        let names: Vec<String> =
            secret_names_for_cluster(&rev, &ctx, Some("TOKEN"), workload_secrets)
                .into_iter()
                .collect();
        assert_eq!(names, vec!["DB", "REGION", "TOKEN"]);
    }

    #[test]
    fn unknown_facts_keep_fact_gated_modules_in_scope() {
        let (_repo, rev) = revision();
        // Nothing reported yet: every fact-gated module may be selected;
        // the label-gated one is decided.
        assert_eq!(
            names(&rev, serde_json::Value::Null),
            vec!["ADMIN", "CLOUD", "HOME_TOKEN", "TS"]
        );
        // The os provider reported but cloud has not.
        assert_eq!(
            names(&rev, serde_json::json!({ "os": { "family": "ubuntu" } })),
            vec!["CLOUD", "HOME_TOKEN"]
        );
    }

    #[test]
    fn known_facts_decide_the_scope_exactly() {
        let (_repo, rev) = revision();
        assert_eq!(
            names(
                &rev,
                serde_json::json!({ "os": { "family": "debian" }, "cloud": null })
            ),
            vec!["ADMIN", "HOME_TOKEN", "TS"]
        );
        let ctx = host_context(
            &rev,
            host("oci"),
            &serde_json::json!({ "os": { "family": "debian" }, "cloud": { "provider": "oci" } }),
        );
        assert_eq!(
            secret_names_for_host(&rev, &ctx)
                .into_iter()
                .collect::<Vec<_>>(),
            vec!["ADMIN", "CLOUD", "TS"]
        );
    }

    #[test]
    fn unknown_facts_are_detected_per_top_level_fact() {
        let facts = serde_json::json!({ "os": { "family": "debian" }, "cloud": null });
        assert!(!reads_unknown_facts(
            "target.facts.os.family == \"debian\"",
            &facts
        ));
        assert!(!reads_unknown_facts(
            "target.facts.cloud.provider == \"oci\"",
            &facts
        ));
        assert!(reads_unknown_facts("target.facts.tailscale.online", &facts));
        assert!(reads_unknown_facts(
            "target.facts.os.id == \"x\"",
            &serde_json::Value::Null
        ));
        assert!(!reads_unknown_facts(
            "target.labels.role == \"x\"",
            &serde_json::Value::Null
        ));
    }
}

#[cfg(test)]
mod cluster_node_tests {
    use super::*;
    use rstest::rstest;

    const FLEET: &str = "version: 3\nfleet:\n  targets:\n    nomad: { driver: nomad, served_by: 'true', hosts: 'true' }\n    public: { driver: nomad, spec: { cluster: nomad, namespaces: [edge] } }\n";

    #[rstest]
    #[case::the_cluster(FLEET, "cluster.node: { cluster: nomad, op: undrain }", None)]
    #[case::a_scoped_target(
        FLEET,
        "cluster.node: { cluster: public, op: undrain }",
        Some("scoped target")
    )]
    #[case::undeclared(
        FLEET,
        "cluster.node: { cluster: nomda, op: undrain }",
        Some("does not declare")
    )]
    #[case::templated(
        FLEET,
        "cluster.node: { cluster: '{{ vars.cluster }}', op: undrain }",
        None
    )]
    #[case::clusters_made_through_the_api(
        "version: 3\n",
        "cluster.node: { cluster: lab, op: undrain }",
        None
    )]
    #[case::another_kind(FLEET, "command.run: { run: 'true', cluster: nomda }", None)]
    fn a_node_task_names_a_cluster_with_nodes(
        #[case] fleet: &str,
        #[case] task: &str,
        #[case] problem: Option<&str>,
    ) {
        let fleet = crate::model::FleetConfig::parse(fleet).unwrap();
        let decl: TaskDecl = serde_yaml::from_str(task).unwrap();
        let found = cluster_node_problem(&decl, &fleet);
        match problem {
            Some(text) => assert!(
                found.as_deref().is_some_and(|p| p.contains(text)),
                "{found:?}"
            ),
            None => assert_eq!(found, None),
        }
    }

    const MAINTAINED: &str = "version: 3\nfleet:\n  targets:\n    k3s: { driver: kubernetes, served_by: 'true', hosts: 'true', spec: { maintenance: { drain: disruptive, deadline: 10m } } }\n    plain: { driver: nomad, served_by: 'true', hosts: 'true' }\n";

    fn revision_errors(module: &str) -> Vec<String> {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("buckle.yaml"), MAINTAINED).unwrap();
        let path = dir.path().join("host/k3s/unit.yaml");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, module).unwrap();
        let rev =
            super::super::loader::load_dir(dir.path(), crate::plan::RevisionId::new("r1")).unwrap();
        // The core knows no task kinds of its own: only the drain matters.
        validate(&rev)
            .unwrap()
            .errors
            .into_iter()
            .map(|e| e.to_string())
            .filter(|e| e.contains("maintenance"))
            .collect()
    }

    /// The rollout drains and undrains the node of a cluster with
    /// `maintenance`: a task (or handler) doing the same would undo it in
    /// the middle of the run. An action, run on demand, may.
    #[rstest]
    #[case::undrain_task(
        "spec:\n  disrupts: node\n  tasks:\n    - cluster.node: { cluster: k3s, op: undrain }\n",
        Some("tasks[0]")
    )]
    #[case::drain_handler(
        "spec:\n  handlers:\n    drain: { cluster.node: { cluster: k3s, op: drain } }\n",
        Some("handlers.drain")
    )]
    #[case::an_action(
        "spec:\n  actions:\n    undrain: { cluster.node: { cluster: k3s, op: undrain } }\n",
        None
    )]
    #[case::a_cluster_without_maintenance(
        "spec:\n  tasks:\n    - cluster.node: { cluster: plain, op: undrain }\n",
        None
    )]
    #[case::a_join(
        "spec:\n  tasks:\n    - cluster.node: { cluster: k3s, op: join, dest: /etc/k3s/token }\n",
        None
    )]
    fn a_node_task_does_not_fight_the_rollouts_drain(
        #[case] module: &str,
        #[case] problem: Option<&str>,
    ) {
        let errors = revision_errors(module);
        match problem {
            Some(location) => assert!(
                errors
                    .iter()
                    .any(|e| e.contains(location) && e.contains("maintenance.drain: disruptive")),
                "{errors:#?}"
            ),
            None => assert!(errors.is_empty(), "{errors:#?}"),
        }
    }
}
