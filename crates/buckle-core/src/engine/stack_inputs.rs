//! What a stack's run is given: its variables, as OpenTofu reads them from
//! `TF_VAR_NAME`, and the environment its providers read.

use super::stacks::{LoadedStack, VariableForm, stack_context, stack_strings};
use super::{Revision, layer_vars_over, render_vars};
use crate::secrets::sinks::Witness;
use crate::secrets::{Rendered, SecretStore, Sensitive};
use crate::selectors::{HostContext, Vars};
use crate::template::Templater;
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::Arc;

/// A stack's `vars` and `env`, rendered.
#[derive(Debug, Clone, Default)]
pub struct StackInputs {
    /// The root module's variables, each written the way its declared type
    /// has OpenTofu read it. One set to null is left out, so its default
    /// holds.
    pub vars: BTreeMap<String, Rendered>,
    /// The runner's environment with the stack's over it.
    pub env: BTreeMap<String, Rendered>,
}

impl LoadedStack {
    /// Renders the stack's `vars` and `env`, and its runner's `env`. They
    /// read `secrets`, the outputs of applied stacks, `stack.*` and the
    /// fleet's variables (`vars.*`), but not one another.
    pub fn inputs(
        &self,
        revision: &Revision,
        secrets: Arc<SecretStore>,
    ) -> crate::Result<StackInputs> {
        let templater = Templater::new();
        let ctx = self.context(revision, secrets)?;
        let runner = revision.fleet.fleet.runners.get(&self.config.runner);
        let env: BTreeMap<&String, &String> = runner
            .into_iter()
            .flat_map(|r| &r.env)
            .chain(&self.config.env)
            .collect();

        let mut out = StackInputs::default();
        for (name, value) in &self.config.vars {
            let form = self
                .declared
                .variables
                .get(name)
                .map(|v| v.form)
                .unwrap_or_default();
            let rendered = input(&super::context::yaml_to_json(value), form, &templater, &ctx)
                .map_err(|e| self.failed(e, &format!("variable '{name}'")))?;
            if let Some(rendered) = rendered {
                out.vars.insert(name.clone(), rendered);
            }
        }
        for (name, text) in env {
            let rendered = templater
                .render_sensitive(text, &ctx)
                .map_err(|e| self.failed(e, &format!("environment variable '{name}'")))?;
            out.env.insert(name.clone(), rendered);
        }
        Ok(out)
    }

    /// What the stack's templates read, its health checks' included.
    pub(super) fn context(
        &self,
        revision: &Revision,
        secrets: Arc<SecretStore>,
    ) -> crate::Result<HostContext> {
        let ctx = stack_context(revision, &self.config).with_secrets(secrets);
        let runner = revision.fleet.fleet.runners.get(&self.config.runner);
        let texts = stack_strings(&self.config)
            .into_iter()
            .map(|(_, s)| s)
            .chain(
                runner
                    .into_iter()
                    .flat_map(|r| r.env.values().map(String::as_str)),
            );
        let vars = self.fleet_vars(revision, &Templater::new(), &ctx, texts)?;
        Ok(ctx.with_vars(vars))
    }

    fn failed(&self, e: crate::Error, what: &str) -> crate::Error {
        crate::error::wrap_user(
            e,
            format!(
                "The {what} of the stack '{}' could not be rendered.",
                self.config.name
            ),
            &["Check the value in the stack's stack.yaml, or in its runner's `env`."],
        )
    }

    /// The fleet variables `texts` read, directly or through another. The
    /// rest are left alone: one may only make sense on a host.
    fn fleet_vars<'a>(
        &self,
        revision: &Revision,
        templater: &Templater,
        ctx: &HostContext,
        texts: impl Iterator<Item = &'a str>,
    ) -> crate::Result<Vars> {
        let all = layer_vars_over(revision, &Default::default(), &Default::default(), ctx)?;
        let mut queue: Vec<String> = Vec::new();
        for text in texts {
            queue.extend(templater.referenced_paths(text)?);
        }
        let mut read = Vars::new();
        while let Some(path) = queue.pop() {
            let names: Vec<&String> = match path.strip_prefix("vars.") {
                Some(rest) => {
                    let name = rest.split('.').next().unwrap_or(rest);
                    all.get_key_value(name)
                        .map(|(k, _)| k)
                        .into_iter()
                        .collect()
                }
                None if path == "vars" => all.keys().collect(),
                None => continue,
            };
            for name in names {
                if read.contains_key(name) {
                    continue;
                }
                let mut strings = Vec::new();
                super::context::template_strings(&all[name], &mut strings);
                for text in strings {
                    queue.extend(templater.referenced_paths(text)?);
                }
                read.insert(name.clone(), all[name].clone());
            }
        }
        render_vars(read, &self.config.name, templater, ctx)
    }
}

/// One variable's value, written in `form`; `None` when it is null.
fn input(
    value: &Value,
    form: VariableForm,
    templater: &Templater,
    ctx: &HostContext,
) -> crate::Result<Option<Rendered>> {
    let (text, sensitive) = match (form, value) {
        (_, Value::Null) => return Ok(None),
        (VariableForm::Text, Value::String(s)) => {
            return templater.render_sensitive(s, ctx).map(Some);
        }
        (VariableForm::Text, value) => (value.to_string(), false),
        (VariableForm::Expression, value) => {
            let mut sensitive = false;
            let value = resolve(value, templater, ctx, &mut sensitive)?;
            (hcl_expression(&value), sensitive)
        }
    };
    Ok(Some(if sensitive {
        Rendered::Sensitive(Sensitive::new(text))
    } else {
        Rendered::Plain(text)
    }))
}

/// `value` with its templates rendered. A template that is one expression
/// keeps the expression's type, so `{{ stacks.dns.outputs.zones }}` passes a
/// list on as a list.
fn resolve(
    value: &Value,
    templater: &Templater,
    ctx: &HostContext,
    sensitive: &mut bool,
) -> crate::Result<Value> {
    Ok(match value {
        Value::String(s) if Templater::needs_render(s) => {
            let mut render = |source: &str| -> crate::Result<String> {
                let rendered = templater.render_sensitive(source, ctx)?;
                *sensitive |= rendered.is_sensitive();
                Ok(match &rendered {
                    Rendered::Plain(text) => text.clone(),
                    Rendered::Sensitive(text) => text.expose(Witness::new()).clone(),
                })
            };
            let text = render(s)?;
            let typed: Option<Value> =
                match as_json_template(s).filter(|t| templater.check(t).is_ok()) {
                    Some(template) => serde_json::from_str(&render(&template)?).ok(),
                    None => None,
                };
            match typed {
                Some(value) if !value.is_string() => value,
                // A sensitive output holds its list or mapping as JSON.
                _ => serde_json::from_str(&text)
                    .ok()
                    .filter(|v: &Value| v.is_array() || v.is_object())
                    .unwrap_or(Value::String(text)),
            }
        }
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|v| resolve(v, templater, ctx, sensitive))
                .collect::<crate::Result<_>>()?,
        ),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| Ok((k.clone(), resolve(v, templater, ctx, sensitive)?)))
                .collect::<crate::Result<_>>()?,
        ),
        other => other.clone(),
    })
}

/// `{{ expression }}` as a template that renders the expression to JSON;
/// `None` when `template` holds anything else.
fn as_json_template(template: &str) -> Option<String> {
    let inner = template.trim().strip_prefix("{{")?.strip_suffix("}}")?;
    let alone = !inner.contains("{{") && !inner.contains("}}") && !inner.contains("{%");
    alone.then(|| format!("{{{{ ({}) | to_json }}}}", inner.trim_matches('-')))
}

/// `value` as an HCL expression with no template in it.
fn hcl_expression(value: &Value) -> String {
    match value {
        Value::String(s) => hcl_string(s),
        Value::Array(items) => {
            let items: Vec<String> = items.iter().map(hcl_expression).collect();
            format!("[{}]", items.join(", "))
        }
        Value::Object(map) => {
            let items: Vec<String> = map
                .iter()
                .map(|(k, v)| format!("{} = {}", hcl_string(k), hcl_expression(v)))
                .collect();
            format!("{{{}}}", items.join(", "))
        }
        other => other.to_string(),
    }
}

/// `text` as a quoted HCL string that stands for exactly `text`: a `${` or
/// `%{` in it begins no template.
pub fn hcl_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            // Written by number, because `$${` after another `$` would not
            // be read as an escape.
            '$' | '%' if chars.peek() == Some(&'{') => {
                out.push_str(&format!("\\u{:04x}", u32::from(c)));
            }
            c if c.is_control() => out.push_str(&format!("\\u{:04x}", u32::from(c))),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::loader::load_dir;
    use crate::plan::RevisionId;
    use crate::secrets::{InstallKey, Secret};
    use crate::stacks::{StackOutput, StackOutputs};
    use indexmap::IndexMap;
    use rstest::rstest;
    use serde_json::json;

    /// The stack `site`, whose `x` is declared as `declaration` and set to
    /// `value` in `stack.yaml`.
    fn inputs(declaration: &str, value: &str) -> crate::Result<StackInputs> {
        let repo = tempfile::tempdir().unwrap();
        let files = [
            (
                "buckle.yaml",
                "version: 3\nfleet:\n  targets:\n    home: { driver: terraform, served_by: 'plugin.host == \"pi\"', spec: { env: { REGION: eu, TOKEN: none } } }\nvars:\n  - values: { domain: 'example.{{ vars.tld }}', tld: com, host_only: '{{ target.facts.os.id }}' }\n".to_owned(),
            ),
            (
                "terraform/site/unit.yaml",
                format!("vars:\n  x: {value}\nspec:\n  identity: {{ audience: a }}\n  env: {{ TOKEN: '{{{{ secrets.CF }}}}', JWT: '{{{{ identity.token }}}}' }}\n"),
            ),
            ("terraform/site/main.tf", format!("variable \"x\" {{\n{declaration}\n}}\n")),
        ];
        for (path, content) in files {
            let path = repo.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        }
        let revision = load_dir(repo.path(), RevisionId::new("test")).unwrap();
        let key = InstallKey::from_bytes([7; 32]);
        let mut secrets = SecretStore::new();
        for (name, value) in [
            ("CF", "s3cret"),
            ("stacks.dns.outputs.keys", r#"["a","b"]"#),
            (crate::stacks::IDENTITY_TOKEN, "a.b.c"),
        ] {
            secrets.insert(Secret::new(name, value.into(), &key));
        }
        let mut outputs = StackOutputs::default();
        outputs.insert(
            "dns",
            IndexMap::from([
                (
                    "zones".to_owned(),
                    StackOutput::Value(json!({"a.com": "z1"})),
                ),
                ("count".to_owned(), StackOutput::Value(json!(3))),
                ("keys".to_owned(), StackOutput::Sensitive),
            ]),
        );
        revision
            .stack("site")
            .unwrap()
            .inputs(&revision, Arc::new(secrets.with_outputs(outputs)))
    }

    fn reveal(value: &Rendered) -> &str {
        match value {
            Rendered::Plain(s) => s,
            Rendered::Sensitive(s) => s.expose(Witness::new()),
        }
    }

    #[rstest]
    #[case::text("type = string", "'{{ vars.domain }}'", "example.com", false)]
    #[case::text_stays_as_written("", "'${x}'", "${x}", false)]
    #[case::number("type = number", "300", "300", false)]
    #[case::list(
        "type = list(string)",
        "[a, '{{ vars.tld }}']",
        r#"["a", "com"]"#,
        false
    )]
    #[case::any("type = any", "plain", r#""plain""#, false)]
    #[case::map_of_an_output(
        "type = map(string)",
        "\"{{ units['terraform/dns'].outputs.zones }}\"",
        r#"{"a.com" = "z1"}"#,
        false
    )]
    #[case::number_of_an_output(
        "type = object({ n = number })",
        "{ n: \"{{ units['terraform/dns'].outputs.count }}\" }",
        r#"{"n" = 3}"#,
        false
    )]
    #[case::sensitive_list(
        "type = list(string)",
        "\"{{ units['terraform/dns'].outputs.keys }}\"",
        r#"["a", "b"]"#,
        true
    )]
    #[case::secret_in_a_list("type = list(string)", "['{{ secrets.CF }}']", r#"["s3cret"]"#, true)]
    fn a_variable_is_written_for_its_type(
        #[case] declaration: &str,
        #[case] value: &str,
        #[case] expected: &str,
        #[case] sensitive: bool,
    ) {
        let inputs = inputs(declaration, value).unwrap();
        let x = &inputs.vars["x"];
        assert_eq!(reveal(x), expected);
        assert_eq!(x.is_sensitive(), sensitive);
    }

    #[test]
    fn the_stacks_environment_goes_over_its_runners() {
        let inputs = inputs("", "~").unwrap();
        assert_eq!(inputs.env["REGION"].as_plain(), Some("eu"));
        assert!(inputs.env["TOKEN"].is_sensitive());
        assert_eq!(reveal(&inputs.env["JWT"]), "a.b.c");
        assert!(inputs.env["JWT"].is_sensitive());
        assert!(inputs.vars.is_empty(), "a null variable keeps its default");
    }

    #[rstest]
    #[case::unpublished("\"{{ units['terraform/dns'].outputs.gone }}\"")]
    #[case::undefined("'{{ vars.gone }}'")]
    fn an_input_without_a_value_is_an_error(#[case] value: &str) {
        for declaration in ["", "type = any"] {
            let error = inputs(declaration, value).unwrap_err().to_string();
            assert!(error.contains("'x'"), "{error}");
        }
    }

    #[test]
    fn a_quoted_string_begins_no_template() {
        assert_eq!(
            hcl_string("a$${b} %{c} \"q\"\\\n"),
            r#""a$\u0024{b} \u0025{c} \"q\"\\\n""#
        );
    }
}
