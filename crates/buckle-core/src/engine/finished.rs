//! What a driver outside Buckle is given: its target's and a unit's `spec`,
//! and the unit's files, with every template in them rendered.

use super::{LoadedWorkload, Revision, layer_vars_over, render_vars};
use crate::secrets::{Rendered, sinks};
use crate::selectors::{HostContext, Vars};
use crate::template::Templater;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::Path;

/// A unit as its driver reads it. It holds the values of the secrets that it
/// uses.
#[derive(Clone, Default, PartialEq)]
pub struct Finished {
    /// The `spec` of the target.
    pub target: Value,
    pub spec: Value,
    /// By path from the unit's folder, a template without its `.j2`.
    pub files: BTreeMap<String, Vec<u8>>,
}

impl std::fmt::Debug for Finished {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Finished")
            .field("files", &self.files.keys())
            .finish_non_exhaustive()
    }
}

/// Whether `source` is one expression and nothing else, so that it can be
/// more than text.
fn lone(source: &str) -> Option<&str> {
    let inner = source.trim().strip_prefix("{{")?.strip_suffix("}}")?;
    (!inner.contains("{{") && !inner.contains("}}")).then(|| inner.trim_matches('-').trim())
}

fn text(rendered: Rendered) -> String {
    sinks::TransportSink.rendered(rendered)
}

/// `value` with the templates in its strings rendered. A string that is one
/// expression becomes what the expression is: a number stays one.
fn render(templater: &Templater, value: &Value, ctx: &HostContext) -> crate::Result<Value> {
    Ok(match value {
        Value::String(source) if Templater::needs_render(source) => {
            match templater.render_sensitive(source, ctx)? {
                Rendered::Plain(plain) => {
                    let typed = lone(source)
                        .map(|e| format!("{{{{ ({e}) | tojson }}}}"))
                        .and_then(|e| templater.render_plain(&e, ctx).ok())
                        .and_then(|json| serde_json::from_str(&json).ok())
                        .filter(|v: &Value| !v.is_string() && !v.is_null());
                    typed.unwrap_or(Value::String(plain))
                }
                secret => Value::String(text(secret)),
            }
        }
        Value::Array(items) => items
            .iter()
            .map(|v| render(templater, v, ctx))
            .collect::<crate::Result<_>>()?,
        Value::Object(map) => map
            .iter()
            .map(|(k, v)| Ok((k.clone(), render(templater, v, ctx)?)))
            .collect::<crate::Result<_>>()?,
        other => other.clone(),
    })
}

fn failed(what: String) -> impl FnOnce(crate::Error) -> crate::Error {
    move |e| {
        crate::error::wrap_user(
            e,
            format!("{what} could not be rendered."),
            &["Check its templates with `buckle validate`."],
        )
    }
}

impl LoadedWorkload {
    /// A templater over the unit's templates, its context on the target `ctx`
    /// with its variables rendered, and those variables.
    pub fn templating(
        &self,
        revision: &Revision,
        ctx: &HostContext,
    ) -> crate::Result<(Templater, HostContext, Vars)> {
        let ctx = ctx.in_unit(self.config.scope());
        let mut templater = Templater::new();
        for (path, source) in &self.templates {
            templater.add_template(path.to_string_lossy().into_owned(), source.clone())?;
        }
        let raw = layer_vars_over(revision, &self.config.vars, &Vars::new(), &ctx)?;
        let vars = render_vars(raw, &self.config.name, &templater, &ctx)?;
        let ctx = ctx.with_vars(vars.clone());
        Ok((templater, ctx, vars))
    }
}

impl Revision {
    /// What the driver of the target `ctx` is given of it, and of `unit`
    /// there. `ctx` holds the secrets that both may use.
    pub async fn finished(
        &self,
        ctx: &HostContext,
        unit: Option<&LoadedWorkload>,
    ) -> crate::Result<Finished> {
        let target = ctx.host.id.as_str();
        let spec = self
            .fleet
            .fleet
            .clusters
            .get(target)
            .and_then(|c| c.spec.clone())
            .unwrap_or_else(|| Value::Object(Default::default()));
        let raw = layer_vars_over(self, &Default::default(), &Vars::new(), ctx)?;
        let plain = Templater::new();
        let of_target = match Templater::needs_render(&spec.to_string()) {
            true => {
                let vars = render_vars(raw, target, &plain, ctx)?;
                let ctx = ctx.clone().with_vars(vars);
                render(&plain, &spec, &ctx)
                    .map_err(failed(format!("The `spec` of the target {target}")))?
            }
            false => spec,
        };
        let mut finished = Finished {
            target: of_target,
            ..Default::default()
        };
        let Some(unit) = unit else {
            return Ok(finished);
        };
        let path = unit.config.path();
        let (templater, ctx, _) = unit.templating(self, ctx)?;
        let spec = unit.config.spec.clone().unwrap_or_default();
        finished.spec =
            render(&templater, &spec, &ctx).map_err(failed(format!("The `spec` of {path}")))?;
        for file in &unit.files {
            let name = file.to_string_lossy().replace('\\', "/");
            let template = unit.templates.iter().find(|(path, _)| path == file);
            let (name, content) = match template {
                Some((_, source)) => {
                    let rendered = templater
                        .render_sensitive(source, &ctx)
                        .map_err(failed(format!("{path}/{name}")))?;
                    let name = name.strip_suffix(".j2").unwrap_or(&name).to_owned();
                    (name, text(rendered).into_bytes())
                }
                None => {
                    let read = unit.source.read(Path::new(file)).await?;
                    (name, read.unwrap_or_default())
                }
            };
            finished.files.insert(name, content);
        }
        Ok(finished)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secrets::SecretStore;
    use serde_json::json;
    use std::sync::Arc;

    #[tokio::test]
    async fn a_driver_is_given_what_its_units_say_and_nothing_to_render() {
        let dir = tempfile::tempdir().unwrap();
        for (path, text) in [
            (
                "buckle.yaml",
                "version: 3\nfleet:\n  targets:\n    lan: { driver: notes, labels: { site: home }, served_by: 'true', spec: { url: 'https://{{ target.labels.site }}', key: '{{ secrets.key }}' } }\nsecrets: { key: { env: KEY } }\n",
            ),
            (
                "notes/a/unit.yaml",
                "vars: { lanes: 4 }\nspec: { lanes: '{{ vars.lanes }}', text: 'of {{ vars.lanes }}', on: true, list: ['{{ secrets.key }}'] }\n",
            ),
            (
                "notes/a/dir/note.txt.j2",
                "{{ vars.lanes }} for {{ target.id }}",
            ),
            ("notes/a/plain.txt", "{{ as it is }}"),
        ] {
            let path = dir.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        let revision =
            crate::engine::loader::load_dir(dir.path(), crate::plan::RevisionId("r".into()))
                .unwrap();
        let driver = "notes".parse().unwrap();
        let ctx = HostContext::default();
        let mut host = ctx.host.clone();
        host.id = "lan".into();
        host.labels.insert("site".into(), "home".into());
        let mut secrets = SecretStore::default();
        secrets.insert(crate::secrets::Secret::new(
            "key",
            "a value".into(),
            &crate::secrets::InstallKey::from_bytes([7; 32]),
        ));
        let ctx = HostContext {
            host,
            driver,
            ..ctx
        }
        .with_secrets(Arc::new(secrets));
        let found = revision
            .finished(&ctx, revision.workload("a"))
            .await
            .unwrap();
        assert_eq!(
            found.target,
            json!({ "url": "https://home", "key": "a value" })
        );
        let spec = json!({ "lanes": 4, "text": "of 4", "on": true, "list": ["a value"] });
        assert_eq!(found.spec, spec);
        let files = [
            ("dir/note.txt", "4 for lan"),
            ("plain.txt", "{{ as it is }}"),
        ];
        let files = files.map(|(path, text)| (path.to_owned(), text.as_bytes().to_vec()));
        assert_eq!(found.files, files.into());
        assert!(!format!("{found:?}").contains("a value"));
    }
}
