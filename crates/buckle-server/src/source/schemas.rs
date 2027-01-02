//! What outside drivers say of the `spec` of their units and targets: a JSON
//! Schema for each, kept from the last plugin that brought the driver, and held
//! against every commit, with what else only the server knows.

use buckle_core::engine::Revision;
use buckle_core::model::{ClusterKind, UnitId};
use jsonschema::Validator;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

const PREFIX: &str = "driver.schema/";
/// The most that a schema may take.
const LARGEST: usize = 512 * 1024;
/// So many problems of one `spec` are told.
const MOST: usize = 10;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Schemas {
    /// Empty: it says nothing of them.
    pub unit: String,
    pub target: String,
    /// The driver keeps state with the server.
    #[serde(default)]
    pub state: bool,
}

/// What the server holds a commit against.
#[derive(Debug, Clone, Default)]
pub struct Known {
    /// By the driver.
    pub schemas: BTreeMap<String, Schemas>,
    /// The drivers of the units that are on each target.
    pub placed: BTreeMap<String, BTreeSet<String>>,
}

fn compile(text: &str) -> Result<Option<Validator>, String> {
    if text.is_empty() {
        return Ok(None);
    }
    if text.len() > LARGEST {
        return Err(format!("is larger than {} KiB", LARGEST / 1024));
    }
    let schema: Value = serde_json::from_str(text).map_err(|e| format!("is not JSON: {e}"))?;
    jsonschema::validator_for(&schema)
        .map(Some)
        .map_err(|e| format!("is not a JSON Schema: {e}"))
}

impl Schemas {
    /// Why they can't be used, if they can't.
    pub fn check(&self) -> Result<(), String> {
        compile(&self.unit).map_err(|e| format!("The schema of its units {e}."))?;
        compile(&self.target).map_err(|e| format!("The schema of its targets {e}."))?;
        Ok(())
    }

    /// Keeps them as those of `driver`, and says whether that changed them.
    pub fn keep(&self, db: &crate::store::Db<'_>, driver: &str) -> buckle_core::Result<bool> {
        let key = format!("{PREFIX}{driver}");
        let before = db.kv().get(&key)?;
        let before: Option<Self> = before.and_then(|text| serde_json::from_str(&text).ok());
        if before.unwrap_or_default() == *self {
            return Ok(false);
        }
        match *self == Self::default() {
            true => db.kv().delete(&key)?,
            false => db.kv().set(&key, &crate::store::to_json(self)?)?,
        }
        Ok(true)
    }
}

impl Known {
    pub fn of(db: &crate::store::Db<'_>) -> buckle_core::Result<Self> {
        let kept = db.kv().with_prefix(PREFIX)?;
        let named = kept.into_iter().filter_map(|(key, text)| {
            let driver = key.strip_prefix(PREFIX)?.to_owned();
            Some((driver, serde_json::from_str(&text).ok()?))
        });
        Ok(Self {
            schemas: named.collect(),
            placed: db.placements().drivers_by_target()?,
        })
    }
}

fn templated(value: &Value) -> bool {
    match value {
        Value::String(text) => buckle_core::template::Templater::needs_render(text),
        Value::Array(items) => items.iter().any(templated),
        Value::Object(map) => map.values().any(templated),
        _ => false,
    }
}

/// The words of a schema that hold whatever a template turns out to be: they
/// are about which keys there are, or how many.
const OF_KEYS: [&str; 7] = [
    "required",
    "additionalProperties",
    "unevaluatedProperties",
    "minProperties",
    "maxProperties",
    "minItems",
    "maxItems",
];

fn problems(schema: &Validator, spec: &Value) -> Vec<String> {
    let all = schema.iter_errors(spec);
    let told = all.filter(|e| {
        let word = e.schema_path().to_string();
        let word = word.rsplit('/').next().unwrap_or_default();
        OF_KEYS.contains(&word) || !templated(e.instance())
    });
    let told = told.map(|e| {
        let at = e.instance_path().to_string().replace('/', ".");
        format!("spec{at}: {e}")
    });
    told.take(MOST).collect()
}

/// What `revision` says that its drivers' schemas do not allow. A string with a
/// template in it may become anything, so it is left to the plugin's plan.
pub fn validate(revision: &Revision, known: &Known) -> Vec<String> {
    let mut found = Vec::new();
    let schemas = &known.schemas;
    for (id, target) in &revision.fleet.fleet.clusters {
        let driver = target.kind.as_str();
        let mut placed = known.placed.get(id).into_iter().flatten();
        if let Some(other) = placed.find(|placed| *placed != driver) {
            found.push(format!(
                "The target {id} has units of the {other} driver on it, which {driver} could not remove. Take them out of the repository in a commit before this one, or give {driver} a target of its own."
            ));
        }
        let keeps = schemas.get(driver).is_some_and(|said| said.state);
        if keeps && revision.state_key().is_none() {
            found.push(format!(
                "The {driver} driver of the target {id} keeps state, and nothing says what to encrypt it with. Name a secret in `fleet.state.key` in buckle.yaml."
            ));
        }
    }
    let mut drivers: BTreeMap<&str, (Option<Validator>, Option<Validator>)> = BTreeMap::new();
    for (name, kept) in schemas {
        let (unit, target) = (compile(&kept.unit), compile(&kept.target));
        drivers.insert(name, (unit.ok().flatten(), target.ok().flatten()));
    }
    let outside = |kind: ClusterKind| match kind {
        ClusterKind::Outside(driver) => drivers.get(driver.as_str()),
        ClusterKind::Nomad | ClusterKind::Kubernetes => None,
    };
    for (id, target) in &revision.fleet.fleet.clusters {
        if let (Some((_, Some(schema))), Some(spec)) = (outside(target.kind), &target.spec) {
            let all = problems(schema, spec);
            found.extend(all.into_iter().map(|p| format!("The target {id}, {p}.")));
        }
    }
    for unit in &revision.workloads {
        let unit = &unit.config;
        if let (Some((Some(schema), _)), Some(spec)) = (outside(unit.kind), &unit.spec) {
            let path: UnitId = unit.path();
            let all = problems(schema, spec);
            found.extend(all.into_iter().map(|p| format!("{}, {p}.", path.file())));
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    const UNIT: &str = r#"{
        "type": "object", "required": ["name"], "additionalProperties": false,
        "properties": { "name": { "type": "string", "minLength": 3 }, "vlan": { "type": "integer" } }
    }"#;

    #[rstest]
    #[case::fine("{ name: lan, vlan: 4 }", None)]
    #[case::templates("{ name: '{{ x }}', vlan: '{{ vars.vlan }}' }", None)]
    #[case::wrong_type("{ name: lan, vlan: four }", Some("spec.vlan: \"four\""))]
    #[case::missing("{ vlan: '{{ vars.vlan }}' }", Some("\"name\" is a required"))]
    #[case::unknown("{ name: '{{ x }}', vlam: 4 }", Some("vlam"))]
    fn a_commit_is_held_against_the_schemas(#[case] spec: &str, #[case] problem: Option<&str>) {
        let dir = tempfile::tempdir().unwrap();
        let fleet =
            "version: 3\nfleet:\n  targets:\n    lan: { driver: notes, served_by: 'true' }\n";
        std::fs::create_dir_all(dir.path().join("notes/a")).unwrap();
        std::fs::write(dir.path().join("buckle.yaml"), fleet).unwrap();
        std::fs::write(
            dir.path().join("notes/a/unit.yaml"),
            format!("spec: {spec}\n"),
        )
        .unwrap();
        let id = buckle_core::plan::RevisionId::new("t");
        let revision = buckle_core::engine::loader::load_dir(dir.path(), id).unwrap();
        let schemas = Schemas {
            unit: UNIT.into(),
            ..Default::default()
        };
        assert_eq!(schemas.check(), Ok(()));
        let known = Known {
            schemas: [("notes".to_owned(), schemas)].into(),
            ..Default::default()
        };
        let found = validate(&revision, &known);
        match problem {
            None => assert!(found.is_empty(), "{found:?}"),
            Some(problem) => {
                assert!(found.len() == 1 && found[0].contains(problem), "{found:?}");
                assert!(found[0].starts_with("notes/a/unit.yaml"), "{found:?}");
            }
        }
    }

    #[rstest]
    #[case::json("{", "not JSON")]
    #[case::schema(r#"{ "type": 4 }"#, "not a JSON Schema")]
    #[case::elsewhere(
        r#"{ "$ref": "https://example.com/schema.json" }"#,
        "not a JSON Schema"
    )]
    fn a_schema_that_cannot_be_used_is_refused(#[case] unit: &str, #[case] why: &str) {
        let schemas = Schemas {
            unit: unit.into(),
            ..Default::default()
        };
        let found = schemas.check().unwrap_err();
        assert!(found.contains(why), "{found}");
    }
}
