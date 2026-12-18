//! OpenTofu's own encryption of state and saved plans, with a key only the
//! runner holds: the server and the bucket store ciphertext.

use buckle_core::engine::hcl_string;
use buckle_core::secrets::sinks::{ProcessEnvSink, Sink};
use buckle_core::secrets::{InstallKey, Secret};
use sha2::{Digest, Sha256};

/// OpenTofu derives its key with PBKDF2 and refuses a shorter passphrase.
const SHORTEST: usize = 16;

/// `TF_ENCRYPTION` for `key`. `enforced` makes OpenTofu refuse to write
/// either in clear.
pub(crate) fn config(key: &Secret) -> buckle_core::Result<String> {
    let passphrase = key.reveal(ProcessEnvSink.witness());
    if passphrase.chars().count() < SHORTEST {
        return Err(buckle_core::error::user(
            format!(
                "The secret '{}', which stacks' state is encrypted with, is too short.",
                key.name()
            ),
            &["Use at least 16 characters, such as the output of `openssl rand -base64 32`."],
        ));
    }
    Ok(format!(
        r#"key_provider "pbkdf2" "buckle" {{
  passphrase = {}
}}
method "aes_gcm" "buckle" {{
  keys = key_provider.pbkdf2.buckle
}}
state {{
  method   = method.aes_gcm.buckle
  enforced = true
}}
plan {{
  method   = method.aes_gcm.buckle
  enforced = true
}}
"#,
        hcl_string(passphrase)
    ))
}

/// The key that sensitive attributes are fingerprinted with in a plan. It
/// comes from the state key, so every host of a runner shows (and so
/// approves) the same fingerprint for the same value.
pub(crate) fn fingerprint_key(key: &Secret) -> InstallKey {
    let mut hasher = Sha256::new();
    hasher.update(b"buckle stack fingerprints\0");
    hasher.update(key.reveal(ProcessEnvSink.witness()));
    InstallKey::from_bytes(hasher.finalize().into())
}
