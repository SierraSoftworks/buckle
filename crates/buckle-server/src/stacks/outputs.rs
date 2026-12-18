//! What every stack published when it last applied, for the modules,
//! workloads and other stacks that read it.
//!
//! A runner hands a stack's outputs over with its lock. They are kept on the
//! server's own disk, readable by it alone, since some are secrets: one file
//! per stack, sealed with the server's install key.

use buckle_core::secrets::sinks::TransportSink;
use buckle_core::secrets::{InstallKey, SecretStore, cache::SecretCache};
use buckle_core::stacks::OutputRef;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};

/// The outputs of every stack that has applied.
#[derive(Clone)]
pub struct Published {
    /// `None` keeps them in memory only.
    dir: Option<PathBuf>,
    key: Arc<InstallKey>,
    stacks: Arc<RwLock<HashMap<String, Arc<SecretStore>>>>,
}

impl Published {
    pub fn in_memory(key: Arc<InstallKey>) -> Self {
        Self {
            dir: None,
            key,
            stacks: Default::default(),
        }
    }

    /// The outputs kept in `dir`. A file that cannot be read is as good as
    /// none: whatever needs that stack waits until it has applied again.
    pub fn open(dir: PathBuf, key: Arc<InstallKey>) -> Self {
        let mut stacks = HashMap::new();
        for file in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let Ok(stack) = file.file_name().into_string() else {
                continue;
            };
            match SecretCache::load(&file.path(), &key) {
                Ok(Some(outputs)) => {
                    stacks.insert(stack, Arc::new(outputs));
                }
                Ok(None) => {}
                Err(e) => {
                    tracing::error!(buckle.stack = %stack, error = %e.description(), "a stack's outputs cannot be read; they come back with its next apply")
                }
            }
        }
        Self {
            dir: Some(dir),
            key,
            stacks: Arc::new(RwLock::new(stacks)),
        }
    }

    /// Records what `stack` publishes from now on. Only its own outputs are
    /// taken: a runner speaks for no other stack.
    pub fn save(&self, stack: &str, from_runner: &SecretStore) -> buckle_core::Result<()> {
        let outputs = from_runner.outputs().stack(stack).cloned();
        let refs: Vec<OutputRef> = outputs
            .iter()
            .flat_map(|o| o.keys())
            .map(|output| OutputRef {
                stack: stack.to_owned(),
                output: output.clone(),
            })
            .collect();
        let mut kept = SecretStore::new();
        kept.outputs_mut()
            .insert(stack, outputs.unwrap_or_default());
        for secret in refs
            .iter()
            .filter_map(|r| from_runner.get(&r.secret_name()))
        {
            kept.insert(secret.clone());
        }
        if let Some(dir) = &self.dir {
            SecretCache::save(&dir.join(stack), &kept, &self.key, &TransportSink)?;
        }
        self.write().insert(stack.to_owned(), Arc::new(kept));
        Ok(())
    }

    /// Forgets the outputs of a stack that is gone.
    pub fn remove(&self, stack: &str) {
        self.write().remove(stack);
        let Some(dir) = &self.dir else { return };
        if let Err(error) = std::fs::remove_file(dir.join(stack))
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(buckle.stack = %stack, %error, "the outputs of a removed stack were left behind");
        }
    }

    /// What `stack` published; `None` when it has never applied.
    pub fn stack(&self, stack: &str) -> Option<Arc<SecretStore>> {
        let stacks = self.stacks.read().unwrap_or_else(|e| e.into_inner());
        stacks.get(stack).cloned()
    }

    /// Those of `outputs` that have been published, the sensitive ones with
    /// their values.
    pub fn pick<'a>(&self, outputs: impl IntoIterator<Item = &'a OutputRef>) -> SecretStore {
        let mut picked = SecretStore::new();
        for output in outputs {
            let Some(published) = self.stack(&output.stack) else {
                continue;
            };
            let value = published
                .outputs()
                .stack(&output.stack)
                .and_then(|o| o.get(&output.output));
            let Some(value) = value else { continue };
            let mut one = SecretStore::new();
            one.outputs_mut().insert(
                output.stack.clone(),
                [(output.output.clone(), value.clone())].into(),
            );
            if let Some(secret) = published.get(&output.secret_name()) {
                one.insert(secret.clone());
            }
            picked.extend(&one);
        }
        picked
    }

    fn write(&self) -> std::sync::RwLockWriteGuard<'_, HashMap<String, Arc<SecretStore>>> {
        self.stacks.write().unwrap_or_else(|e| e.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use buckle_core::secrets::Secret;
    use buckle_core::stacks::StackOutput;

    fn key() -> Arc<InstallKey> {
        Arc::new(InstallKey::from_bytes([1; 32]))
    }

    fn output(stack: &str, output: &str) -> OutputRef {
        OutputRef {
            stack: stack.into(),
            output: output.into(),
        }
    }

    /// `zone` and the sensitive `token` of each of `stacks`.
    fn published(stacks: &[&str]) -> SecretStore {
        let mut store = SecretStore::new();
        for stack in stacks {
            let outputs = [
                ("zone".to_owned(), StackOutput::Value("z-1".into())),
                ("token".to_owned(), StackOutput::Sensitive),
            ];
            store.outputs_mut().insert(*stack, outputs.into());
            let name = output(stack, "token").secret_name();
            store.insert(Secret::new(name, "hunter2".to_owned(), &key()));
        }
        store
    }

    #[test]
    fn outputs_are_kept_for_those_who_read_them() {
        let dir = tempfile::tempdir().unwrap();
        let outputs = Published::open(dir.path().join("outputs"), key());
        outputs.save("dns", &published(&["dns", "site"])).unwrap();

        // After a restart, too.
        let outputs = Published::open(dir.path().join("outputs"), key());
        let zone = outputs.pick([&output("dns", "zone"), &output("dns", "other")]);
        assert!(zone.outputs().contains(&output("dns", "zone")));
        assert!(!zone.outputs().contains(&output("dns", "token")));
        assert!(zone.is_empty(), "a secret nobody asked for was handed out");
        let token = outputs.pick([&output("dns", "token")]);
        assert!(token.contains("stacks.dns.outputs.token"));
        // The runner of one stack cannot speak for another.
        assert!(outputs.stack("site").is_none());

        outputs.remove("dns");
        assert!(outputs.stack("dns").is_none());
        let outputs = Published::open(dir.path().join("outputs"), key());
        assert!(outputs.stack("dns").is_none());
    }
}
