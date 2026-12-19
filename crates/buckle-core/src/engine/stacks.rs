//! The stack layer of a revision: `stacks/*` read as Terraform root modules,
//! their edges to the other layers, and what `buckle validate` checks about
//! them. The `.tf` files are parsed, never evaluated: enough to know what a
//! stack declares, not what it would do.

use super::loader::LOCK_FILE;
use super::validate::{ValidationReport, secret_references, yaml_strings};
use super::{LoadedModule, LoadedWorkload, Revision};
use crate::model::{Need, StackConfig};
use crate::secrets::SecretStore;
use crate::selectors::{HostContext, StackScope};
use crate::stacks::{
    IDENTITY_TOKEN, OutputRef, StackOutput, output_reference_problem, output_references,
};
use crate::task::{DirSource, Source};
use crate::template::Templater;
use sha2::{Digest as _, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

/// One stack of a revision: its `stack.yaml` and what its Terraform files
/// declare.
#[derive(Clone)]
pub struct LoadedStack {
    pub config: StackConfig,
    /// Reads the repository from its root, where the stack's own files and
    /// the shared modules it uses both lie.
    pub source: Arc<dyn Source>,
    /// The stack's files, relative to its directory.
    pub files: Vec<PathBuf>,
    /// Directories of the local child modules it uses, directly or through
    /// another, relative to the repository's root.
    pub modules: Vec<PathBuf>,
    /// Every file a run needs, the stack's and its modules', relative to the
    /// repository's root.
    pub tree: Vec<PathBuf>,
    pub declared: Declared,
    /// Changes when a file of the stack or of a module it uses does.
    pub digest: crate::Digest,
}

impl std::fmt::Debug for LoadedStack {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoadedStack")
            .field("stack", &self.config.name)
            .field("files", &self.files.len())
            .field("digest", &self.digest)
            .finish()
    }
}

/// What a root module's Terraform files declare.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Declared {
    pub variables: BTreeMap<String, Variable>,
    /// Outputs, and whether each is sensitive.
    pub outputs: BTreeMap<String, bool>,
    /// Whether a value may come from a `.tfvars` file.
    pub tfvars: bool,
    /// Files that hold a `backend` or `cloud` block, which Buckle supplies.
    pub backends: Vec<PathBuf>,
    /// What could not be read, as shown to operators.
    pub problems: Vec<String>,
}

/// An input variable.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Variable {
    pub has_default: bool,
    pub form: VariableForm,
}

/// How OpenTofu reads a variable's value from its environment.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum VariableForm {
    /// As it stands: the variable has no `type`, or is a string, number or
    /// bool.
    #[default]
    Text,
    /// As an HCL expression: any other `type`.
    Expression,
}

/// What one directory of Terraform files says.
#[derive(Default)]
struct Scan {
    declared: Declared,
    /// `source` of each `module` block that is a local path.
    sources: Vec<String>,
}

/// Reads the stack in `stacks/NAME` under `root`.
pub(super) fn load(root: &Path, config: StackConfig) -> LoadedStack {
    let dir = Path::new("stacks").join(&config.name);
    let files = files_in(&root.join(&dir));
    let scan = scan(&root.join(&dir), true);
    let mut declared = scan.declared;

    // Local child modules, transitively, each once.
    let mut modules: Vec<PathBuf> = Vec::new();
    let mut queue: Vec<(PathBuf, String)> =
        scan.sources.into_iter().map(|s| (dir.clone(), s)).collect();
    while let Some((from, source)) = queue.pop() {
        let Some(path) = resolve(&from, &source).filter(|p| root.join(p).is_dir()) else {
            declared.problems.push(format!(
                "{} uses the module '{source}', which is not a directory of this repository",
                from.to_string_lossy().replace('\\', "/")
            ));
            continue;
        };
        if path == dir || modules.contains(&path) {
            continue;
        }
        let child = self::scan(&root.join(&path), false);
        declared.problems.extend(child.declared.problems);
        queue.extend(child.sources.into_iter().map(|s| (path.clone(), s)));
        modules.push(path);
    }
    modules.sort();

    let mut hasher = Sha256::new();
    let mut tree = Vec::new();
    for base in std::iter::once(&dir).chain(&modules) {
        for file in files_in(&root.join(base)) {
            let path = base.join(&file);
            let shown = path.to_string_lossy().replace('\\', "/");
            let content = std::fs::read(root.join(&path)).unwrap_or_default();
            for part in [shown.as_bytes(), &content] {
                hasher.update((part.len() as u64).to_le_bytes());
                hasher.update(part);
            }
            tree.push(path);
        }
    }
    LoadedStack {
        config,
        source: Arc::new(DirSource::new(root)),
        files,
        modules,
        tree,
        declared,
        digest: crate::Digest::from_hex(hex::encode(hasher.finalize())),
    }
}

/// The files under `dir` a bundle carries, relative to it.
fn files_in(dir: &Path) -> Vec<PathBuf> {
    super::loader::walk(dir)
        .into_iter()
        .filter_map(|p| Some(p.strip_prefix(dir).ok()?.to_path_buf()))
        .filter(|p| {
            p.components()
                .all(|c| super::loader::bundled(&c.as_os_str().to_string_lossy()))
        })
        .collect()
}

/// `source`, a path relative to the directory `from`, as a path from the
/// repository's root; `None` when it leaves the repository.
fn resolve(from: &Path, source: &str) -> Option<PathBuf> {
    let mut out: Vec<&std::ffi::OsStr> = from.iter().collect();
    for part in Path::new(source).components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop()?;
            }
            Component::Normal(p) => out.push(p),
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    (!out.is_empty()).then(|| out.into_iter().collect())
}

/// Reads the Terraform files directly in `dir`: `.tf` and `.tofu`, in HCL or
/// JSON. As in OpenTofu, `NAME.tofu` stands in for a `NAME.tf` beside it.
fn scan(dir: &Path, root_module: bool) -> Scan {
    let mut out = Scan::default();
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().is_file())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| !n.starts_with('.'))
        .collect();
    names.sort();
    out.declared.tfvars = names.iter().any(|n| {
        n == "terraform.tfvars"
            || n == "terraform.tfvars.json"
            || n.ends_with(".auto.tfvars")
            || n.ends_with(".auto.tfvars.json")
    });
    for name in &names {
        let replaced = [(".tf", ".tofu"), (".tf.json", ".tofu.json")]
            .iter()
            .any(|(tf, tofu)| {
                name.strip_suffix(tf)
                    .is_some_and(|stem| names.contains(&format!("{stem}{tofu}")))
            });
        let json = name.ends_with(".tf.json") || name.ends_with(".tofu.json");
        if replaced || !(json || name.ends_with(".tf") || name.ends_with(".tofu")) {
            continue;
        }
        let body = std::fs::read_to_string(dir.join(name))
            .map_err(|e| e.to_string())
            .and_then(|text| parse(&text, json));
        match body {
            Ok(blocks) => {
                for block in blocks {
                    out.read(name, block);
                }
            }
            // A child module's own syntax is reported when it is planned;
            // an unreadable root module would hide what it declares.
            Err(e) if root_module => out
                .declared
                .problems
                .push(format!("{name} does not parse: {e}")),
            Err(_) => {}
        }
    }
    out
}

/// A top-level block, whichever syntax it was written in.
struct Block {
    kind: String,
    label: Option<String>,
    /// Literal attributes, and the names of nested blocks.
    attributes: BTreeMap<String, Option<serde_json::Value>>,
    nested: Vec<String>,
    /// The `type` attribute, when it is a single word (`string`).
    type_name: Option<String>,
}

fn parse(text: &str, json: bool) -> Result<Vec<Block>, String> {
    if json {
        return parse_json(text);
    }
    let body = hcl::parse(text).map_err(|e| e.to_string())?;
    Ok(body
        .blocks()
        .map(|b| Block {
            kind: b.identifier().to_owned(),
            label: b.labels().first().map(|l| l.as_str().to_owned()),
            attributes: b
                .body()
                .attributes()
                .map(|a| {
                    let literal = match a.expr() {
                        hcl::Expression::String(s) => Some(serde_json::json!(s)),
                        hcl::Expression::Bool(b) => Some(serde_json::json!(b)),
                        _ => None,
                    };
                    (a.key().to_owned(), literal)
                })
                .collect(),
            type_name: b.body().attributes().find_map(|a| match a.expr() {
                hcl::Expression::Variable(v) if a.key() == "type" => Some(v.as_str().to_owned()),
                hcl::Expression::String(s) if a.key() == "type" => Some(s.clone()),
                _ => None,
            }),
            nested: b
                .body()
                .blocks()
                .map(|n| n.identifier().to_owned())
                .collect(),
        })
        .collect())
}

/// Terraform's JSON syntax: `{"variable": {"NAME": {…}}, "terraform": {…}}`.
/// Any object may be wrapped in an array.
fn parse_json(text: &str) -> Result<Vec<Block>, String> {
    use serde_json::Value;
    fn objects(v: &Value) -> Vec<&serde_json::Map<String, Value>> {
        match v {
            Value::Object(map) => vec![map],
            Value::Array(items) => items.iter().filter_map(Value::as_object).collect(),
            _ => Vec::new(),
        }
    }
    let root: Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
    let block = |kind: &str, label: Option<&String>, map: &serde_json::Map<String, Value>| Block {
        kind: kind.to_owned(),
        label: label.cloned(),
        attributes: map
            .iter()
            .map(|(k, v)| (k.clone(), Some(v.clone())))
            .collect(),
        nested: map.keys().cloned().collect(),
        type_name: map.get("type").and_then(Value::as_str).map(str::to_owned),
    };
    let mut out = Vec::new();
    for (kind, value) in objects(&root).into_iter().flatten() {
        for body in objects(value) {
            if kind == "terraform" {
                out.push(block(kind, None, body));
                continue;
            }
            for (label, value) in body {
                out.extend(
                    objects(value)
                        .into_iter()
                        .map(|map| block(kind, Some(label), map)),
                );
            }
        }
    }
    Ok(out)
}

impl Scan {
    fn read(&mut self, file: &str, block: Block) {
        let is_true =
            |key: &str| block.attributes.get(key) == Some(&Some(serde_json::Value::Bool(true)));
        match (block.kind.as_str(), block.label) {
            ("variable", Some(name)) => {
                let variable = self.declared.variables.entry(name).or_default();
                variable.has_default |= block.attributes.contains_key("default");
                if block.attributes.contains_key("type") {
                    variable.form = match block.type_name.as_deref() {
                        Some("string" | "number" | "bool") => VariableForm::Text,
                        _ => VariableForm::Expression,
                    };
                }
            }
            ("output", Some(name)) => {
                let sensitive = is_true("sensitive");
                *self.declared.outputs.entry(name).or_default() |= sensitive;
            }
            ("module", _) => {
                if let Some(Some(serde_json::Value::String(source))) =
                    block.attributes.get("source")
                    && (source.starts_with("./") || source.starts_with("../"))
                {
                    self.sources.push(source.clone());
                }
            }
            ("terraform", _) if block.nested.iter().any(|n| n == "backend" || n == "cloud") => {
                self.declared.backends.push(PathBuf::from(file));
            }
            _ => {}
        }
    }
}

/// Every string of a stack's configuration that may hold a template.
pub(super) fn stack_strings(config: &StackConfig) -> Vec<(String, &str)> {
    let mut out = Vec::new();
    let mut add = |location: String, value| {
        let mut strings = Vec::new();
        yaml_strings(value, &mut strings);
        out.extend(strings.into_iter().map(|s| (location.clone(), s)));
    };
    for (k, v) in &config.vars {
        add(format!("vars.{k}"), v);
    }
    for (i, h) in config.health.iter().enumerate() {
        add(format!("health[{i}] ({})", h.display_name()), &h.check.spec);
    }
    out.extend(
        config
            .env
            .iter()
            .map(|(k, v)| (format!("env.{k}"), v.as_str())),
    );
    out
}

/// The outputs `texts` read.
fn reads<'a>(texts: impl IntoIterator<Item = &'a str>) -> BTreeSet<OutputRef> {
    texts.into_iter().flat_map(output_references).collect()
}

/// `written` plus a `stack:` edge for each stack whose output is read.
fn with_reads(mut written: Vec<Need>, reads: &BTreeSet<OutputRef>) -> Vec<Need> {
    for r in reads {
        let need = Need::Stack(r.stack.clone());
        if !written.contains(&need) {
            written.push(need);
        }
    }
    written
}

impl LoadedStack {
    /// The outputs of other stacks this one reads.
    pub fn reads(&self) -> BTreeSet<OutputRef> {
        reads(stack_strings(&self.config).into_iter().map(|(_, s)| s))
    }

    /// Everything that must apply first: its `needs`, its runner's, and the
    /// stacks whose outputs it reads.
    pub fn needs(&self, revision: &Revision) -> Vec<Need> {
        let mut needs = self.config.needs();
        if let Some(runner) = revision.fleet.fleet.runners.get(&self.config.runner) {
            for need in runner.needs() {
                if !needs.contains(&need) {
                    needs.push(need);
                }
            }
        }
        with_reads(needs, &self.reads())
    }

    /// Changes with anything the repository or another stack gives this one:
    /// its files and shared modules, its runner's environment, the fleet's
    /// variables and the outputs it reads (in `known`). While it does not,
    /// there is nothing to plan. The value of a declared secret is not part
    /// of it, nor is the infrastructure: drift checks look at that.
    pub fn input_digest(&self, revision: &Revision, known: &SecretStore) -> crate::Digest {
        let runner = revision.fleet.fleet.runners.get(&self.config.runner);
        let outputs: Vec<(String, String)> = self
            .reads()
            .into_iter()
            .map(|r| {
                let output = known
                    .outputs()
                    .stack(&r.stack)
                    .and_then(|o| o.get(&r.output));
                let value = match output {
                    Some(StackOutput::Value(v)) => v.to_string(),
                    Some(StackOutput::Sensitive) => known
                        .get(&r.secret_name())
                        .map_or_else(String::new, crate::secrets::Secret::token),
                    None => String::new(),
                };
                (r.to_string(), value)
            })
            .collect();
        let vars: Vec<_> = revision.fleet.vars.iter().map(|o| &o.values).collect();
        let files: Vec<_> = revision
            .var_files
            .iter()
            .map(|(path, v)| (path.to_string_lossy(), v))
            .collect();
        let inputs = (
            self.digest.as_str(),
            runner.map(|r| &r.env),
            vars,
            files,
            outputs,
        );
        crate::Digest::of(
            serde_yaml::to_string(&inputs)
                .unwrap_or_default()
                .as_bytes(),
        )
    }

    /// The names of the declared secrets the stack's run needs: those its
    /// `vars`, `env` and `health` reference, its runner's `env`, and the key
    /// its state is encrypted with.
    pub fn secret_names(&self, revision: &Revision) -> BTreeSet<String> {
        let runner = revision.fleet.fleet.runners.get(&self.config.runner);
        stack_strings(&self.config)
            .into_iter()
            .map(|(_, s)| s)
            .chain(
                runner
                    .iter()
                    .flat_map(|r| r.env.values().map(String::as_str)),
            )
            .flat_map(secret_references)
            .chain(revision.state_key().map(str::to_owned))
            .filter(|n| revision.fleet.secrets.contains_key(n))
            .collect()
    }
}

impl LoadedModule {
    /// The stack outputs the module's tasks, checks and templates read.
    pub fn reads(&self) -> BTreeSet<OutputRef> {
        let config = serde_yaml::to_string(&self.config).unwrap_or_default();
        reads(
            std::iter::once(config.as_str()).chain(self.templates.iter().map(|(_, t)| t.as_str())),
        )
    }

    /// The module's `needs`, and the stacks whose outputs it reads.
    pub fn needs(&self) -> Vec<Need> {
        with_reads(self.config.needs(), &self.reads())
    }
}

impl LoadedWorkload {
    /// The stack outputs the workload's vars, items and templates read.
    pub fn reads(&self) -> BTreeSet<OutputRef> {
        let config = serde_yaml::to_string(&self.config).unwrap_or_default();
        reads(
            std::iter::once(config.as_str()).chain(self.templates.iter().map(|(_, t)| t.as_str())),
        )
    }

    /// The workload's `needs`, and the stacks whose outputs it reads.
    pub fn needs(&self) -> Vec<Need> {
        with_reads(self.config.needs(), &self.reads())
    }
}

/// The selector context of a stack: `stack.*`, with the fleet's groups
/// evaluated for it (only those over `stack.*`, or over no namespace, can
/// match).
pub fn stack_context(revision: &Revision, stack: &StackConfig) -> HostContext {
    super::validate::with_groups(
        revision,
        HostContext::for_stack(StackScope {
            name: stack.name.clone(),
            runner: stack.runner.clone(),
            labels: stack.selector_labels(),
            tags: stack.tags.clone(),
        }),
    )
}

/// Environment Buckle sets for OpenTofu itself, by name or prefix.
fn reserved_env(name: &str) -> Option<&'static str> {
    if name.starts_with("TF_VAR_") {
        return Some("set the variable under `vars` instead");
    }
    let reserved = [
        "TF_WORKSPACE",
        "TF_DATA_DIR",
        "TF_ENCRYPTION",
        "TF_STATE_PERSIST_INTERVAL",
    ]
    .contains(&name)
        || name.starts_with("TF_HTTP_")
        || name.starts_with("TF_CLI_");
    reserved.then_some("Buckle sets it to keep the stack's state")
}

/// Whether a name can stand in a path, a selector and an object key.
fn valid_name(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

const NAME_RULE: &str = "use lower-case letters, digits, '-' and '_'";

/// Validates `fleet.runners`, every stack, and every read of a stack's
/// output anywhere in the revision. `needs` edges are checked with the other
/// layers' ([`super::targets::validate_targets`]).
pub(super) fn validate_stacks(report: &mut ValidationReport, revision: &Revision) {
    let templater = Templater::new();
    let secrets = &revision.fleet.secrets;
    let check_text = |report: &mut ValidationReport, owner: Option<&str>, at: &str, text: &str| {
        for name in secret_references(text) {
            if !secrets.contains_key(&name) {
                report.error(
                    owner,
                    at,
                    format!("references the secret '{name}', which buckle.yaml does not declare under `secrets`"),
                );
            }
        }
        if Templater::needs_render(text)
            && let Err(e) = templater.check(text)
        {
            report.error(
                owner,
                at,
                format!("template does not compile: {}", e.message()),
            );
        }
        check_reads(report, revision, &templater, owner, at, text);
    };
    let check_env = |report: &mut ValidationReport, owner: Option<&str>, at: &str, name: &str| {
        if let Some(instead) = reserved_env(name) {
            report.error(
                owner,
                at,
                format!("sets '{name}', which is not the configuration's to set: {instead}"),
            );
        }
    };

    for (name, runner) in &revision.fleet.fleet.runners {
        let at = format!("buckle.yaml fleet.runners.{name}");
        if !valid_name(name) {
            report.error(
                None,
                &at,
                format!("'{name}' is not a runner name; {NAME_RULE}"),
            );
        }
        if runner.parallel == 0 {
            report.error(None, format!("{at}.parallel"), "must be at least 1");
        }
        for need in runner.needs() {
            super::targets::check_need(report, revision, None, &at, &need);
        }
        for (k, v) in &runner.env {
            let at = format!("{at}.env.{k}");
            check_env(report, None, &at, k);
            check_text(report, None, &at, v);
            if !identity_reads(&templater, v).is_empty() {
                report.error(None, &at, "reads the token of a stack's run; set it in the `env` of the stack that declares `identity`");
            }
            if !output_references(v).is_empty() {
                report.error(None, &at, "reads a stack's output, but every stack on the runner gets this environment; set it in the `env` of the stack that needs it");
            }
        }
    }

    for name in &revision.unloaded_stacks {
        report.warning(
            Some(name),
            format!("stacks/{name}"),
            "the directory has no stack.yaml: nothing is planned for it (shared Terraform modules belong in `terraform/`)",
        );
    }

    match revision.state_key() {
        Some(key) if !secrets.contains_key(key) => report.error(
            None,
            "buckle.yaml fleet.stacks.state_key",
            format!("names the secret '{key}', which buckle.yaml does not declare under `secrets`"),
        ),
        None if !revision.stacks.is_empty() => report.error(
            None,
            "buckle.yaml fleet.stacks",
            "is missing: name the secret that stacks' state and plans are encrypted with (`stacks: { state_key: NAME }`)",
        ),
        _ => {}
    }
    for stack in &revision.stacks {
        let config = &stack.config;
        let name = config.name.as_str();
        let file = format!("stacks/{name}/stack.yaml");
        if !valid_name(name) {
            report.error(
                Some(name),
                &file,
                format!("'{name}' is not a stack name; {NAME_RULE}"),
            );
        }
        if !revision.fleet.fleet.runners.contains_key(&config.runner) {
            report.error(
                Some(name),
                format!("{file} runner"),
                format!("names the runner '{}', which buckle.yaml does not declare under `fleet.runners`", config.runner),
            );
        }
        for (key, value) in &config.labels {
            if matches!(
                value,
                serde_yaml::Value::Null
                    | serde_yaml::Value::Sequence(_)
                    | serde_yaml::Value::Mapping(_)
                    | serde_yaml::Value::Tagged(_)
            ) {
                report.error(
                    Some(name),
                    format!("{file} labels.{key}"),
                    "a label must be a string, number or boolean",
                );
            }
        }
        for need in config.needs() {
            super::targets::check_need(report, revision, Some(name), &file, &need);
        }
        for (at, text) in stack_strings(config) {
            check_text(report, Some(name), &format!("{file} {at}"), text);
        }
        validate_identity(report, &templater, config, &file);
        for key in config.env.keys() {
            check_env(report, Some(name), &format!("{file} env.{key}"), key);
        }
        validate_terraform(report, stack, &file);
    }

    // Outputs read by the other layers.
    for m in &revision.modules {
        let name = m.config.name.as_str();
        let config = serde_yaml::to_string(&m.config).unwrap_or_default();
        let owner = Some(name);
        check_reads(
            report,
            revision,
            &templater,
            owner,
            &format!("modules/{name}/module.yaml"),
            &config,
        );
        for (path, text) in &m.templates {
            let at = format!("modules/{name}/files/{}", path.display());
            check_reads(report, revision, &templater, owner, &at, text);
        }
    }
    for w in &revision.workloads {
        let name = w.config.name.as_str();
        let config = serde_yaml::to_string(&w.config).unwrap_or_default();
        let owner = Some(name);
        check_reads(
            report,
            revision,
            &templater,
            owner,
            &format!("workloads/{name}/workload.yaml"),
            &config,
        );
        let specs = w.config.spec_files();
        for (path, text) in &w.templates {
            let at = format!("workloads/{name}/files/{}", path.display());
            check_reads(report, revision, &templater, owner, &at, text);
            if !path.to_str().is_some_and(|p| specs.contains(&p)) {
                continue;
            }
            for r in output_references(text) {
                if revision.output_is_sensitive(&r) {
                    report.error(owner, &at, format!("reads the sensitive output `{r}`, but the scheduler stores a job spec or manifest in clear; pass it through a `secret` resource instead"));
                }
            }
        }
    }
    // A fleet variable has no one reader, so nothing could wait for the
    // stack on its account.
    let overlays = revision.fleet.vars.iter().enumerate().flat_map(|(i, o)| {
        o.values
            .iter()
            .map(move |(k, v)| (format!("buckle.yaml vars[{i}].values.{k}"), v))
    });
    let files = revision
        .var_files
        .iter()
        .map(|(path, v)| (path.display().to_string(), v));
    for (at, value) in overlays.chain(files) {
        let mut strings = Vec::new();
        yaml_strings(value, &mut strings);
        if strings.iter().any(|s| !output_references(s).is_empty()) {
            report.error(None, at, "reads a stack's output, but fleet variables reach every target; read it in the module, workload or stack that uses it, so that Buckle knows what waits for the stack");
        }
    }
}

/// What `text` reads of `identity`, as dotted paths.
fn identity_reads(templater: &Templater, text: &str) -> Vec<String> {
    if !text.contains("identity") {
        return Vec::new();
    }
    let mut paths = templater.referenced_paths(text).unwrap_or_default();
    paths.retain(|p| p == "identity" || p.starts_with("identity."));
    paths
}

/// Checks a stack's `identity` and where its token goes. Only `env` is for
/// credentials: a variable is saved with the plan, and a token is another
/// one each time.
fn validate_identity(
    report: &mut ValidationReport,
    templater: &Templater,
    config: &StackConfig,
    file: &str,
) {
    let name = Some(config.name.as_str());
    let mut used = false;
    for (at, text) in stack_strings(config) {
        for path in identity_reads(templater, text) {
            let problem = if path != IDENTITY_TOKEN {
                format!("reads `{path}`, but there is only `{IDENTITY_TOKEN}`")
            } else if !at.starts_with("env.") {
                format!("reads `{IDENTITY_TOKEN}`, which only the stack's `env` may")
            } else if config.identity.is_none() {
                format!("reads `{IDENTITY_TOKEN}`, but the stack declares no `identity`")
            } else {
                used = true;
                continue;
            };
            report.error(name, format!("{file} {at}"), problem);
        }
    }
    let Some(identity) = &config.identity else {
        return;
    };
    let at = format!("{file} identity");
    if identity.audience.trim().is_empty() {
        report.error(
            name,
            format!("{at}.audience"),
            "is empty; name whom the token is for (Azure: `api://AzureADTokenExchange`)",
        );
    }
    if !used {
        report.warning(
            name,
            at,
            format!("is not used: read `{{{{ {IDENTITY_TOKEN} }}}}` in the stack's `env`"),
        );
    }
}

/// Checks each stack output `text` reads: named in full, of a stack that
/// exists and declares it.
fn check_reads(
    report: &mut ValidationReport,
    revision: &Revision,
    templater: &Templater,
    owner: Option<&str>,
    at: &str,
    text: &str,
) {
    if let Some(problem) = output_reference_problem(templater, text) {
        report.error(owner, at, problem);
    }
    for r in output_references(text) {
        match revision.stack(&r.stack) {
            None => report.error(
                owner,
                at,
                format!("reads `{r}`, but there is no stack '{}'", r.stack),
            ),
            Some(s) if s.declared.problems.is_empty() => {
                if !s.declared.outputs.contains_key(&r.output) {
                    report.error(
                        owner,
                        at,
                        format!(
                            "reads `{r}`, but the stack declares no output '{}'",
                            r.output
                        ),
                    );
                }
            }
            Some(_) => {}
        }
    }
}

/// Checks a stack's `.tf` files against its `stack.yaml`.
fn validate_terraform(report: &mut ValidationReport, stack: &LoadedStack, file: &str) {
    let name = stack.config.name.as_str();
    let dir = format!("stacks/{name}");
    let declared = &stack.declared;
    for problem in &declared.problems {
        report.error(Some(name), &dir, problem.clone());
    }
    for path in &declared.backends {
        report.error(
            Some(name),
            format!("{dir}/{}", path.display()),
            "declares where the state lives; Buckle keeps it, so remove the `backend` or `cloud` block",
        );
    }
    if !stack.files.iter().any(|f| f.to_str() == Some(LOCK_FILE)) {
        report.warning(
            Some(name),
            &dir,
            format!("has no {LOCK_FILE}, so its provider versions are not pinned; run `tofu init` there and commit the file"),
        );
    }
    for path in &stack.files {
        let text = path.to_string_lossy();
        if text.ends_with(".tfstate") || text.ends_with(".tfstate.backup") {
            report.error(
                Some(name),
                format!("{dir}/{text}"),
                "is Terraform state, which holds secret values and must not be in the repository; Buckle keeps the state, so remove the file",
            );
        }
    }
    // An unreadable file may declare any variable.
    if !declared.problems.is_empty() {
        return;
    }
    for (var, value) in &stack.config.vars {
        let at = format!("{file} vars.{var}");
        match declared.variables.get(var) {
            None => report.error(
                Some(name),
                at,
                format!("sets '{var}', but the stack's .tf files declare no such variable"),
            ),
            Some(v) if v.form == VariableForm::Text => {
                if matches!(
                    value,
                    serde_yaml::Value::Sequence(_) | serde_yaml::Value::Mapping(_)
                ) {
                    report.error(
                        Some(name),
                        at,
                        format!("gives '{var}' a list or a mapping, which OpenTofu would read as text; declare its `type` in the .tf files (`list(string)`, say)"),
                    );
                }
            }
            Some(_) => {}
        }
    }
    if declared.tfvars {
        return;
    }
    for (var, variable) in &declared.variables {
        if !variable.has_default && !stack.config.vars.contains_key(var) {
            report.error(
                Some(name),
                format!("{file} vars"),
                format!("does not set the variable '{var}', which has no default"),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{loader::load_dir, validate};
    use crate::plan::RevisionId;
    use rstest::rstest;

    /// A valid repository with two stacks, `dns` and `grey-site` (which
    /// reads an output of `dns`), and a shared module.
    const BASE: &[(&str, &str)] = &[
        (
            "buckle.yaml",
            "version: 2\nfleet:\n  runners:\n    home: { hosts: 'host.id == \"pi\"', needs: ['module:tofu'] }\n  stacks: { state_key: STATE }\nsecrets:\n  CF: { env: CF }\n  STATE: { env: STATE }\n",
        ),
        ("modules/tofu/module.yaml", "name: tofu\ntasks: []\n"),
        (
            "stacks/dns/stack.yaml",
            "name: dns\nrunner: home\nlabels: { tier: infra }\nenv: { CLOUDFLARE_API_TOKEN: '{{ secrets.CF }}' }\n",
        ),
        (
            "stacks/dns/main.tf",
            "output \"zone_id\" {\n  value = \"z\"\n}\noutput \"token\" {\n  value     = \"t\"\n  sensitive = true\n}\n",
        ),
        ("stacks/dns/.terraform.lock.hcl", ""),
        (
            "stacks/grey-site/stack.yaml",
            "name: grey-site\nrunner: home\nvars: { zone_id: '{{ stacks.dns.outputs.zone_id }}' }\n",
        ),
        (
            "stacks/grey-site/main.tf",
            "variable \"zone_id\" {}\nvariable \"ttl\" {\n  default = 300\n}\nmodule \"record\" {\n  source = \"../../terraform/record\"\n}\n",
        ),
        ("stacks/grey-site/.terraform.lock.hcl", ""),
        (
            "terraform/record/main.tf",
            "variable \"x\" { default = 1 }\n",
        ),
    ];

    /// [`BASE`] with files replaced or added (`None` removes one).
    fn load(changes: &[(&str, Option<&str>)]) -> Revision {
        let repo = tempfile::tempdir().unwrap();
        let mut files: BTreeMap<&str, &str> = BASE.iter().copied().collect();
        for (path, content) in changes {
            match content {
                Some(c) => files.insert(path, c),
                None => files.remove(path),
            };
        }
        for (path, content) in files {
            let path = repo.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        }
        load_dir(repo.path(), RevisionId::new("test")).unwrap()
    }

    /// Only what a stack is given may have it planned again.
    #[rstest]
    #[case::its_files("stacks/grey-site/main.tf", "variable \"zone_id\" {}\n", true)]
    #[case::a_shared_module("terraform/record/main.tf", "", true)]
    #[case::another_stack(
        "stacks/dns/stack.yaml",
        "name: dns\nrunner: home\ndescription: x\n",
        false
    )]
    #[case::a_module(
        "modules/tofu/module.yaml",
        "name: tofu\ntags: [x]\ntasks: []\n",
        false
    )]
    fn a_change_to_the_repository_changes_the_inputs_of_its_stacks(
        #[case] path: &str,
        #[case] content: &str,
        #[case] changes: bool,
    ) {
        let digest = |revision: Revision| {
            let stack = revision.stack("grey-site").unwrap();
            stack.input_digest(&revision, &SecretStore::new())
        };
        let changed = digest(load(&[(path, Some(content))]));
        assert_eq!(changed != digest(load(&[])), changes);
    }

    #[test]
    fn an_output_changes_the_inputs_of_the_stacks_that_read_it() {
        let revision = load(&[]);
        let known = |output: &str| {
            let mut outputs = crate::stacks::StackOutputs::default();
            let value = StackOutput::Value(serde_json::json!("z"));
            outputs.insert("dns", [(output.to_owned(), value)].into());
            SecretStore::new().with_outputs(outputs)
        };
        let digest = |stack: &str, known: &SecretStore| {
            let stack = revision.stack(stack).unwrap();
            stack.input_digest(&revision, known)
        };
        let nothing = SecretStore::new();
        assert_ne!(
            digest("grey-site", &known("zone_id")),
            digest("grey-site", &nothing)
        );
        for unread in ["grey-site", "dns"] {
            assert_eq!(digest(unread, &known("other")), digest(unread, &nothing));
        }
    }

    #[test]
    fn a_stack_is_read_with_what_it_declares_and_needs() {
        let revision = load(&[]);
        let report = validate(&revision).unwrap();
        assert!(report.is_ok(), "{report}");
        assert!(report.warnings.is_empty(), "{report}");

        let site = revision.stack("grey-site").unwrap();
        assert_eq!(site.modules, vec![PathBuf::from("terraform/record")]);
        assert!(
            site.tree
                .contains(&PathBuf::from("terraform/record/main.tf"))
        );
        assert_eq!(
            site.needs(&revision),
            vec![Need::Module("tofu".into()), Need::Stack("dns".into())]
        );
        let dns = revision.stack("dns").unwrap();
        assert_eq!(
            dns.secret_names(&revision),
            BTreeSet::from(["CF".into(), "STATE".into()])
        );
        assert!(revision.output_is_sensitive(&OutputRef::new("dns", "token")));
        assert!(!revision.output_is_sensitive(&OutputRef::new("dns", "zone_id")));
    }

    /// A stack whose inputs did not change is not planned again, so the
    /// digest covers what it uses and nothing else.
    #[rstest]
    #[case::own_file("stacks/grey-site/extra.tf", true)]
    #[case::shared_module("terraform/record/main.tf", true)]
    #[case::another_stack("stacks/dns/extra.tf", false)]
    #[case::unused_module("terraform/other/main.tf", false)]
    fn a_stacks_digest_follows_its_files(#[case] path: &str, #[case] changes: bool) {
        let digest = |r: &Revision| r.stack("grey-site").unwrap().digest.clone();
        let changed = load(&[(path, Some("locals {}\n"))]);
        assert_eq!(digest(&load(&[])) != digest(&changed), changes);
    }

    const DNS: &str = "stacks/dns/stack.yaml";
    const MAIN: &str = "stacks/dns/main.tf";

    #[rstest]
    #[case::unknown_runner(DNS, "name: dns\nrunner: away\n", "'away'")]
    #[case::unknown_need(
        DNS,
        "name: dns\nrunner: home\nneeds: ['workload:x']\n",
        "workload 'x'"
    )]
    #[case::cycle_through_an_output(DNS, "name: dns\nrunner: home\nneeds: [grey-site]\n", "cycle")]
    #[case::undeclared_secret(
        DNS,
        "name: dns\nrunner: home\nenv: { T: '{{ secrets.X }}' }\n",
        "secret 'X'"
    )]
    #[case::reserved_env(
        DNS,
        "name: dns\nrunner: home\nenv: { TF_WORKSPACE: x }\n",
        "TF_WORKSPACE"
    )]
    #[case::variable_as_env(DNS, "name: dns\nrunner: home\nenv: { TF_VAR_x: x }\n", "`vars`")]
    #[case::token_without_an_identity(
        DNS,
        "name: dns\nrunner: home\nenv: { T: '{{ identity.token }}' }\n",
        "declares no `identity`"
    )]
    #[case::token_in_a_variable(
        "stacks/grey-site/stack.yaml",
        "name: grey-site\nrunner: home\nidentity: { audience: a }\nvars: { zone_id: '{{ identity.token }}' }\n",
        "only the stack's `env`"
    )]
    #[case::other_identity_value(
        DNS,
        "name: dns\nrunner: home\nidentity: { audience: a }\nenv: { T: '{{ identity.jwt }}' }\n",
        "`identity.jwt`"
    )]
    #[case::empty_audience(
        DNS,
        "name: dns\nrunner: home\nidentity: { audience: '' }\nenv: { T: '{{ identity.token }}' }\n",
        "is empty"
    )]
    #[case::token_on_a_runner(
        "buckle.yaml",
        "version: 2\nfleet:\n  runners:\n    home: { hosts: 'host.id == \"pi\"', env: { T: '{{ identity.token }}' } }\n  stacks: { state_key: STATE }\nsecrets: { CF: { env: CF }, STATE: { env: STATE } }\n",
        "token of a stack's run"
    )]
    #[case::undeclared_variable(
        DNS,
        "name: dns\nrunner: home\nvars: { x: 1 }\n",
        "declare no such variable"
    )]
    #[case::unset_variable("stacks/dns/vars.tf", "variable \"x\" {}\n", "'x'")]
    #[case::own_backend(
        "stacks/dns/backend.tf",
        "terraform {\n  backend \"s3\" {}\n}\n",
        "backend"
    )]
    #[case::terraform_cloud("stacks/dns/cloud.tf.json", r#"{"terraform": {"cloud": {}}}"#, "cloud")]
    #[case::syntax_error("stacks/dns/bad.tf", "resource {{\n", "does not parse")]
    #[case::missing_module(
        "stacks/dns/m.tf",
        "module \"m\" {\n  source = \"../../../m\"\n}\n",
        "../../../m"
    )]
    #[case::state_file("stacks/dns/terraform.tfstate", "{}", "state")]
    #[case::renamed_output(MAIN, "output \"zone\" {\n  value = 1\n}\n", "no output 'zone_id'")]
    #[case::output_of_no_stack(
        "modules/tofu/files/x.j2",
        "{{ stacks.gone.outputs.x }}",
        "no stack 'gone'"
    )]
    #[case::reported_host_label(
        "buckle.yaml",
        "version: 2\nfleet:\n  runners:\n    home: { hosts: 'cluster.id == \"x\"', needs: ['module:tofu'] }\nsecrets: { CF: { env: CF } }\n",
        "host.*"
    )]
    #[case::list_for_text(
        "stacks/grey-site/stack.yaml",
        "name: grey-site\nrunner: home\nvars: { zone_id: [a] }\n",
        "a list or a mapping"
    )]
    #[case::no_state_key(
        "buckle.yaml",
        "version: 2\nfleet:\n  runners:\n    home: { hosts: 'host.id == \"pi\"' }\nsecrets: { CF: { env: CF } }\n",
        "state_key"
    )]
    #[case::undeclared_state_key(
        "buckle.yaml",
        "version: 2\nfleet:\n  runners:\n    home: { hosts: 'host.id == \"pi\"' }\n  stacks: { state_key: GONE }\nsecrets: { CF: { env: CF } }\n",
        "'GONE'"
    )]
    #[case::fleet_variable(
        "buckle.yaml",
        "version: 2\nfleet:\n  runners:\n    home: { hosts: 'host.id == \"pi\"' }\nsecrets: { CF: { env: CF } }\nvars:\n  - values: { z: '{{ stacks.dns.outputs.zone_id }}' }\n",
        "fleet variables"
    )]
    fn a_mistake_is_an_error(#[case] path: &str, #[case] content: &str, #[case] expected: &str) {
        let report = validate(&load(&[(path, Some(content))])).unwrap();
        assert!(
            report.errors.iter().any(|e| e.message.contains(expected)),
            "{report}"
        );
    }

    #[test]
    fn a_sensitive_output_stays_out_of_a_job_spec() {
        let workload = "name: web\nresources: [web.nomad.hcl.j2]\n";
        let spec = |output: &str| {
            let text = format!(
                "job \"web\" {{ meta {{ x = \"{{{{ stacks.dns.outputs.{output} }}}}\" }} }}\n"
            );
            let revision = load(&[
                ("workloads/web/workload.yaml", Some(workload)),
                ("workloads/web/files/web.nomad.hcl.j2", Some(&text)),
            ]);
            assert_eq!(
                revision.workload("web").unwrap().needs(),
                vec![Need::Stack("dns".into())]
            );
            validate(&revision).unwrap()
        };
        assert!(spec("zone_id").is_ok());
        assert!(!spec("token").is_ok());
    }

    #[test]
    fn values_from_a_tfvars_file_need_no_vars() {
        let report = validate(&load(&[
            ("stacks/dns/vars.tf", Some("variable \"x\" {}\n")),
            ("stacks/dns/terraform.tfvars", Some("x = 1\n")),
        ]))
        .unwrap();
        assert!(report.is_ok(), "{report}");
    }

    #[rstest]
    #[case::used("env: { T: '{{ identity.token }}' }\n", 0)]
    #[case::unused("", 1)]
    fn a_token_nothing_reads_is_a_warning(#[case] env: &str, #[case] warnings: usize) {
        let stack = format!("name: dns\nrunner: home\nidentity: {{ audience: a }}\n{env}");
        let report = validate(&load(&[(DNS, Some(&stack))])).unwrap();
        assert!(report.is_ok(), "{report}");
        assert_eq!(report.warnings.len(), warnings, "{report}");
    }

    #[test]
    fn an_unpinned_stack_is_a_warning() {
        let report = validate(&load(&[("stacks/dns/.terraform.lock.hcl", None)])).unwrap();
        assert!(report.is_ok());
        let unpinned = |w: &&crate::engine::ValidationIssue| w.message.contains("not pinned");
        assert_eq!(
            report.warnings.iter().filter(unpinned).count(),
            1,
            "{report}"
        );
    }

    #[test]
    fn a_stack_is_selected_by_its_own_namespace() {
        let revision = load(&[]);
        let ctx = stack_context(&revision, &revision.stack("dns").unwrap().config);
        for (selector, expected) in [
            (r#"stack.labels.tier == "infra""#, true),
            (r#"stack.runner == "home" && stack.name == "dns""#, true),
            (r#"host.id == "pi" || stack.name == "dns""#, true),
            ("true", true),
            (r#"stack.name == "other""#, false),
            (r#"!(host.labels.zone == "home")"#, false),
            (r#"!(workload.name == "x")"#, false),
        ] {
            let filter = crate::Filter::new(selector).unwrap();
            assert_eq!(ctx.matches(&filter), expected, "{selector}");
        }
    }
}
