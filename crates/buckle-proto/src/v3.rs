//! The plugin protocol, generated from `proto/buckle/v3/plugin.proto`.

tonic::include_proto!("buckle.v3");

use std::fmt;

/// Implements Debug for a message from its fields, naming a secret one only
/// when it is set.
macro_rules! redacted {
    ($message:ident { $($field:ident),* $(,)? } hides { $($secret:ident),* $(,)? }) => {
        impl fmt::Debug for $message {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                let mut shown = f.debug_struct(stringify!($message));
                $(shown.field(stringify!($field), &self.$field);)*
                $(if !self.$secret.is_empty() {
                    shown.field(stringify!($secret), &"<redacted>");
                })*
                shown.finish()
            }
        }
    };
}

redacted!(Secret { name, fingerprint } hides { value });
redacted!(Target { spec, labels, paused } hides { fingerprint_key });
redacted!(Register {
    name,
    version,
    drivers,
    machine,
    unreported_revisions,
    unreported_runs,
} hides { token, identity });
redacted!(Welcome {
    session,
    server_version,
    standing,
    labels,
    stable,
    paused,
    local_apply_off,
} hides { token });
redacted!(Node {
    registered,
    eligible,
    draining,
    changed,
    summary,
    pool,
} hides { token });
redacted!(Token { expires_at, issuer, audience, id } hides { token });
redacted!(RenderedUnit {} hides { target, spec, files });
