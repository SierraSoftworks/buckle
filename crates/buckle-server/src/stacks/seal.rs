//! The server's own encryption of state, for drivers that do not encrypt it
//! themselves. The key comes from the secret that `fleet.state.key` names, so
//! a copy of the bucket and that secret are all it takes to read a state again.

use super::states::{Sealed, StateError, sha256};
use aws_lc_rs::aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use aws_lc_rs::pbkdf2;
use buckle_core::secrets::Secret;
use buckle_core::secrets::sinks::{Sink, TransportSink};
use std::num::NonZeroU32;

/// What every object that the server encrypted begins with.
const MAGIC: &[u8] = b"buckle state 1\n";
const SALT_LEN: usize = 16;
const ROUNDS: NonZeroU32 = NonZeroU32::new(600_000).unwrap();
/// The same that OpenTofu asks for.
const SHORTEST: usize = 16;

/// Encrypts and decrypts with the state key.
pub struct Seal {
    name: String,
    passphrase: String,
}

fn failed(_: aws_lc_rs::error::Unspecified) -> StateError {
    buckle_core::error::system("A state could not be encrypted.", &["Please report this."]).into()
}

impl Seal {
    pub fn new(key: &Secret) -> Result<Self, StateError> {
        let passphrase = key.reveal(TransportSink.witness()).to_owned();
        let name = key.name().to_owned();
        if passphrase.chars().count() < SHORTEST {
            return Err(StateError::blocked(
                format!("The secret '{name}', which state is encrypted with, is too short."),
                &["Use at least 16 characters, such as the output of `openssl rand -base64 32`."],
            ));
        }
        Ok(Self { name, passphrase })
    }

    /// Whether the server encrypted `object`.
    pub fn is_on(object: &[u8]) -> bool {
        object.starts_with(MAGIC)
    }

    fn key(&self, salt: &[u8]) -> Result<LessSafeKey, StateError> {
        let mut key = [0; 32];
        let passphrase = self.passphrase.as_bytes();
        pbkdf2::derive(
            pbkdf2::PBKDF2_HMAC_SHA256,
            ROUNDS,
            salt,
            passphrase,
            &mut key,
        );
        let key = UnboundKey::new(&AES_256_GCM, &key).map_err(failed)?;
        Ok(LessSafeKey::new(key))
    }

    /// Encrypts a state of the unit whose records go by `unit`, and opens as no
    /// other's. Takes a moment of computing.
    pub fn close(&self, unit: &str, mut state: Vec<u8>) -> Result<Sealed, StateError> {
        let content = Some(sha256(&state));
        let mut head = [0; SALT_LEN + NONCE_LEN];
        aws_lc_rs::rand::fill(&mut head).map_err(failed)?;
        let (salt, nonce) = head.split_at(SALT_LEN);
        let nonce = Nonce::try_assume_unique_for_key(nonce).map_err(failed)?;
        self.key(salt)?
            .seal_in_place_append_tag(nonce, Aad::from(unit.as_bytes()), &mut state)
            .map_err(failed)?;
        let object = [MAGIC, &head, &state].concat();
        Ok(Sealed { object, content })
    }

    /// What [`Seal::close`] was given.
    pub fn open(&self, unit: &str, object: &[u8]) -> Result<Vec<u8>, StateError> {
        let opened = || {
            let (salt, rest) = object.strip_prefix(MAGIC)?.split_at_checked(SALT_LEN)?;
            let (nonce, state) = rest.split_at_checked(NONCE_LEN)?;
            let nonce = Nonce::try_assume_unique_for_key(nonce).ok()?;
            let mut state = state.to_vec();
            let key = self.key(salt).ok()?;
            let length = key
                .open_in_place(nonce, Aad::from(unit.as_bytes()), &mut state)
                .ok()?
                .len();
            state.truncate(length);
            Some(state)
        };
        opened().ok_or_else(|| {
            StateError::blocked(
                format!(
                    "The state of {} cannot be decrypted with the secret '{}'.",
                    super::states::shown(unit),
                    self.name
                ),
                &["`fleet.state.key` has to name the secret that the state was written with, with its value of then."],
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use buckle_core::secrets::InstallKey;

    fn seal(passphrase: &str) -> Seal {
        let key = InstallKey::generate();
        let seal = Seal::new(&Secret::new("state_key", passphrase.into(), &key));
        seal.unwrap_or_else(|e| panic!("{e}"))
    }

    #[test]
    fn a_state_opens_with_its_key_and_as_its_units_alone() {
        let ours = seal("a passphrase that is long enough");
        let sealed = ours.close("dns", b"secret things".to_vec()).unwrap();
        assert!(Seal::is_on(&sealed.object));
        let clear = sealed.object.windows(6).any(|w| w == b"secret");
        assert!(!clear, "it is not encrypted");

        assert_eq!(ours.open("dns", &sealed.object).unwrap(), b"secret things");
        let theirs = seal("another one that is long enough");
        for refused in [
            theirs.open("dns", &sealed.object),
            ours.open("mail", &sealed.object),
            ours.open("dns", &sealed.object[..30]),
        ] {
            let e = refused.unwrap_err();
            assert!(e.to_string().contains("cannot be decrypted"), "{e}");
        }
    }
}
