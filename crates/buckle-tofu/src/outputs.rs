//! A stack's outputs, as other targets read them.

use buckle_core::secrets::redact::Redactor;
use buckle_core::secrets::{InstallKey, Secret, SecretStore};
use buckle_core::stacks::{OutputRef, StackOutput, StackOutputs};
use indexmap::IndexMap;
use serde::Deserialize;
use std::collections::BTreeMap;

#[derive(Deserialize)]
struct Output {
    #[serde(default)]
    sensitive: bool,
    #[serde(default)]
    value: serde_json::Value,
}

/// Reads `tofu output -json`: the stack's outputs, with the value of each
/// sensitive one as a secret named as its readers look it up. An output that holds a secret Buckle knows is
/// taken as sensitive even where the stack did not declare it so.
pub(crate) fn parse(
    stack: &str,
    json: &str,
    redactor: &Redactor,
    key: &InstallKey,
) -> Option<SecretStore> {
    let outputs: BTreeMap<String, Output> = serde_json::from_str(json).ok()?;
    let mut store = SecretStore::new();
    let mut values = IndexMap::new();
    for (name, output) in outputs {
        let text = match &output.value {
            serde_json::Value::String(s) => s.clone(),
            value => value.to_string(),
        };
        let value = if output.sensitive || *redactor.redact(&text).get() != text {
            let secret_name = OutputRef::new(stack, &name).secret_name();
            store.insert(Secret::new(secret_name, text, key));
            StackOutput::Sensitive
        } else {
            StackOutput::Value(output.value)
        };
        values.insert(name, value);
    }
    let mut published = StackOutputs::default();
    published.insert(stack, values);
    Some(store.with_outputs(published))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_sensitive_output_leaves_only_as_a_secret() {
        let key = InstallKey::from_bytes([1; 32]);
        let mut known = SecretStore::new();
        known.insert(Secret::new("CF", "tok3n-value".into(), &key));
        let json = json!({
            "zones": { "sensitive": false, "type": "x", "value": {"a.com": "z1"} },
            "password": { "sensitive": true, "type": "string", "value": "hunter22" },
            "url": { "sensitive": false, "type": "string", "value": "https://tok3n-value@x" },
        });
        let outputs = parse("dns", &json.to_string(), &Redactor::new(&known), &key).unwrap();
        let values = outputs.outputs().stack("dns").unwrap();
        assert_eq!(values["zones"], StackOutput::Value(json!({"a.com": "z1"})));
        assert_eq!(values["password"], StackOutput::Sensitive);
        assert_eq!(values["url"], StackOutput::Sensitive);
        let names: Vec<&str> = outputs.names().collect();
        assert_eq!(
            names,
            ["stacks.dns.outputs.password", "stacks.dns.outputs.url"]
        );
        assert!(!format!("{outputs:?}").contains("hunter22"));
    }
}
