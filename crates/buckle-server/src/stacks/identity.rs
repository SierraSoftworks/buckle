//! What a stack's run signs in to a cloud with: a token that says which
//! stack it is, signed with a key of its own.
//!
//! It is apart from [`crate::identity`], whose tokens clusters take. Azure
//! accepts RS256 only, and reads the public keys over the internet, where the
//! server need not be reachable: they are published to a bucket, which is
//! what the issuer's address serves.
//!
//! * Keys: one RSA key of 4096 bits at `data_dir/identity/stacks.key`, made
//!   on first start; a `stacks.retired.key` beside it is still published.
//! * Tokens: `iss` the configured address, `sub` `stack:NAME:plan` or
//!   `stack:NAME:apply`, `aud` what the stack declares. A provider reads its
//!   token once, so one lives as long as the run may.

use super::{Objects as _, S3};
use crate::identity::Issued;
use aws_lc_rs::encoding::AsDer as _;
use aws_lc_rs::rsa::{KeyPair, KeySize};
use aws_lc_rs::signature::KeyPair as _;
use base64::Engine as _;
use buckle_core::Result;
use buckle_core::error::HumanizableResult as _;
use buckle_core::model::StackTimeouts;
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sha2::Digest as _;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// The smallest key taken, and the size of one made here.
const BITS: usize = 4096;
const KEY: &str = "stacks.key";
const RETIRED_KEY: &str = "stacks.retired.key";
const PEM_TAG: &str = "PRIVATE KEY";

const DISCOVERY: &str = ".well-known/openid-configuration";
const JWKS: &str = ".well-known/jwks.json";

/// What a run's preparation takes beside OpenTofu's own time.
const SLACK: Duration = Duration::from_secs(10 * 60);

/// How often the documents are published again, so that ones changed or
/// deleted in the bucket come back.
const REPUBLISH: Duration = Duration::from_secs(24 * 60 * 60);
const RETRY: Duration = Duration::from_secs(60);

/// What a token is for, already authorised.
#[derive(Debug, Clone)]
pub struct StackGrant<'a> {
    pub stack: &'a str,
    pub host: &'a str,
    pub revision: &'a str,
    pub audience: &'a str,
    /// Whether the run may change the infrastructure.
    pub apply: bool,
    pub timeouts: &'a StackTimeouts,
}

impl StackGrant<'_> {
    fn operation(&self) -> &'static str {
        if self.apply { "apply" } else { "plan" }
    }

    /// The token's `sub`, which a cloud matches whole.
    pub fn subject(&self) -> String {
        format!("stack:{}:{}", self.stack, self.operation())
    }

    /// The longest the run can take: preparing and planning have the plan's
    /// limit each.
    fn lifetime(&self) -> Duration {
        let apply = if self.apply {
            self.timeouts.apply
        } else {
            Duration::ZERO
        };
        self.timeouts
            .plan
            .saturating_mul(2)
            .saturating_add(apply)
            .saturating_add(SLACK)
    }
}

/// Signs the tokens of stacks' runs, and says how to verify them.
pub struct StackIssuer {
    issuer: String,
    key: KeyPair,
    kid: String,
    /// The keys to verify with, this one's first.
    published: Vec<Value>,
}

impl std::fmt::Debug for StackIssuer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StackIssuer")
            .field("issuer", &self.issuer)
            .field("kid", &self.kid)
            .finish_non_exhaustive()
    }
}

fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// A key's public half as a JWK.
fn jwk(key: &KeyPair) -> Value {
    let public = key.public_key();
    let n = b64(public.modulus().big_endian_without_leading_zero());
    let e = b64(public.exponent().big_endian_without_leading_zero());
    // RFC 7638 thumbprint: members in lexicographic order, no whitespace.
    let canonical = format!(r#"{{"e":"{e}","kty":"RSA","n":"{n}"}}"#);
    let kid = b64(&sha2::Sha256::digest(canonical.as_bytes()));
    json!({ "kty": "RSA", "n": n, "e": e, "kid": kid, "use": "sig", "alg": "RS256" })
}

fn unusable(path: &Path, why: String) -> buckle_core::Error {
    buckle_core::error::user(
        format!("The key of stacks' tokens at {} {why}.", path.display()),
        &[
            "Delete the file to have a new key made. Clouds take it once it is published, without a change to what they trust.",
        ],
    )
}

fn read_key(path: &Path) -> Result<KeyPair> {
    let text = std::fs::read_to_string(path).to_human_error()?;
    let key = pem::parse(&text)
        .ok()
        .and_then(|pem| KeyPair::from_pkcs8(pem.contents()).ok())
        .ok_or_else(|| unusable(path, "is not a PEM file of a PKCS#8 RSA key".into()))?;
    let bits = key.public_modulus_len() * 8;
    if bits < BITS {
        return Err(unusable(
            path,
            format!("has {bits} bits, and stacks' tokens need {BITS}"),
        ));
    }
    Ok(key)
}

fn create_key(path: &Path) -> Result<()> {
    use std::io::Write as _;
    let failed = |e: aws_lc_rs::error::Unspecified| {
        buckle_core::error::wrap_system(
            e,
            "Could not make the key that signs stacks' tokens.",
            &["Report this issue."],
        )
    };
    let key = KeyPair::generate(KeySize::Rsa4096).map_err(failed)?;
    let der = key.as_der().map_err(failed)?;
    let text = pem::encode(&pem::Pem::new(PEM_TAG, der.as_ref()));
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).to_human_error()?;
    }
    let partial = path.with_extension("partial");
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options.open(&partial).to_human_error()?;
    file.write_all(text.as_bytes()).to_human_error()?;
    file.sync_all().to_human_error()?;
    std::fs::rename(&partial, path).to_human_error()?;
    tracing::info!(path = %path.display(), "made the key that signs stacks' tokens");
    Ok(())
}

impl StackIssuer {
    /// Loads the keys under `dir`, making the one that signs on first start.
    pub fn load(dir: &Path, issuer: String) -> Result<Self> {
        let path = dir.join(KEY);
        if !path.is_file() {
            create_key(&path)?;
        }
        let key = read_key(&path)?;
        let mut published = vec![jwk(&key)];
        let retired = dir.join(RETIRED_KEY);
        if retired.is_file() {
            published.push(jwk(&read_key(&retired)?));
        }
        Ok(Self {
            issuer,
            kid: published[0]["kid"].as_str().unwrap_or_default().to_owned(),
            key,
            published,
        })
    }

    /// The `iss` of every token, and where its documents are read.
    pub fn issuer(&self) -> &str {
        &self.issuer
    }

    /// Signs the token of one run.
    pub fn issue(&self, grant: &StackGrant<'_>, now: DateTime<Utc>) -> Result<Issued> {
        let expires_at = chrono::Duration::from_std(grant.lifetime())
            .ok()
            .and_then(|lifetime| now.checked_add_signed(lifetime))
            .ok_or_else(|| {
                buckle_core::error::user(
                    format!("The `timeouts` of the stack '{}' are too long.", grant.stack),
                    &["Its run is given a token that lives as long: shorten them in its stack.yaml."],
                )
            })?;
        let id = uuid::Uuid::new_v4().to_string();
        let header = json!({ "alg": "RS256", "typ": "JWT", "kid": self.kid });
        let claims = json!({
            "iss": self.issuer,
            "sub": grant.subject(),
            "aud": grant.audience,
            "iat": now.timestamp(),
            "nbf": now.timestamp(),
            "exp": expires_at.timestamp(),
            "jti": id,
            "stack": grant.stack,
            "operation": grant.operation(),
            "host": grant.host,
            "revision": grant.revision,
        });
        let signed = format!(
            "{}.{}",
            b64(header.to_string().as_bytes()),
            b64(claims.to_string().as_bytes())
        );
        let mut signature = vec![0; self.key.public_modulus_len()];
        self.key
            .sign(
                &aws_lc_rs::signature::RSA_PKCS1_SHA256,
                &aws_lc_rs::rand::SystemRandom::new(),
                signed.as_bytes(),
                &mut signature,
            )
            .map_err(|e| {
                buckle_core::error::wrap_system(
                    e,
                    "Could not sign the token of a stack's run.",
                    &["Report this issue."],
                )
            })?;
        Ok(Issued {
            token: format!("{signed}.{}", b64(&signature)),
            id,
            issued_at: now,
            expires_at,
        })
    }

    /// The address one of the documents is read at.
    fn url(&self, document: &str) -> String {
        format!("{}/{document}", self.issuer.trim_end_matches('/'))
    }

    /// What a cloud reads to verify a token, by path under the issuer. The
    /// keys come first, so that nothing ever points at ones not yet there.
    fn documents(&self) -> [(&'static str, Value); 2] {
        [
            (JWKS, json!({ "keys": self.published })),
            (
                DISCOVERY,
                json!({
                    "issuer": self.issuer,
                    "jwks_uri": self.url(JWKS),
                    "response_types_supported": ["id_token"],
                    "subject_types_supported": ["public"],
                    "id_token_signing_alg_values_supported": ["RS256"],
                    "claims_supported": [
                        "iss", "sub", "aud", "iat", "nbf", "exp", "jti",
                        "stack", "operation", "host", "revision",
                    ],
                }),
            ),
        ]
    }

    /// Writes the documents to `bucket`.
    pub async fn publish(&self, bucket: &S3) -> Result<()> {
        for (path, document) in self.documents() {
            let body = document.to_string().into_bytes();
            bucket.put_as(path, body, Some("application/json")).await?;
        }
        Ok(())
    }

    /// Why the issuer's address does not serve what was published, or `Ok`.
    async fn check(&self) -> std::result::Result<(), String> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|e| e.to_string())?;
        for (path, document) in self.documents() {
            let url = self.url(path);
            let read = async {
                let response = http.get(&url).send().await?.error_for_status()?;
                response.bytes().await
            };
            let body = read.await.map_err(|e| e.to_string())?;
            if serde_json::from_slice::<Value>(&body).ok().as_ref() != Some(&document) {
                return Err(format!("{url} answers with something else"));
            }
        }
        Ok(())
    }

    /// Keeps the documents published until `cancel` trips.
    pub async fn run(self: Arc<Self>, bucket: S3, cancel: CancellationToken) {
        loop {
            let next = match self.publish(&bucket).await {
                Ok(()) => {
                    tracing::info!(issuer = %self.issuer, kid = %self.kid, bucket = %bucket.describe(), "published the keys of stacks' tokens");
                    if let Err(reason) = self.check().await {
                        tracing::warn!(issuer = %self.issuer, %reason, "the address in `stacks.identity.issuer` does not serve the published keys (yet), so no cloud can verify a stack's token");
                    }
                    REPUBLISH
                }
                Err(e) => {
                    tracing::warn!(error = %e.description(), "the keys of stacks' tokens could not be published; trying again in a minute");
                    RETRY
                }
            };
            tokio::select! {
                _ = tokio::time::sleep(next) => {}
                _ = cancel.cancelled() => return,
            }
        }
    }
}

#[cfg(test)]
impl StackIssuer {
    /// One issuer for every test: a key takes a while to make.
    pub fn testing() -> Arc<Self> {
        static ISSUER: std::sync::LazyLock<Arc<StackIssuer>> = std::sync::LazyLock::new(|| {
            let dir = tempfile::tempdir().unwrap();
            Arc::new(StackIssuer::load(dir.path(), "https://id.example.com/stacks".into()).unwrap())
        });
        ISSUER.clone()
    }

    /// The claims of `token`, verified as a cloud does: with the published
    /// documents alone.
    pub fn verified(&self, token: &str, audience: &str) -> Value {
        let [(_, jwks), (_, discovery)] = self.documents();
        let jwks: jsonwebtoken::jwk::JwkSet = serde_json::from_value(jwks).unwrap();
        let kid = jsonwebtoken::decode_header(token).unwrap().kid.unwrap();
        let mut validation = jsonwebtoken::Validation::new(jsonwebtoken::Algorithm::RS256);
        validation.set_audience(&[audience]);
        validation.set_issuer(&[discovery["issuer"].as_str().unwrap()]);
        let key = jsonwebtoken::DecodingKey::from_jwk(jwks.find(&kid).expect("published"));
        jsonwebtoken::decode::<Value>(token, &key.unwrap(), &validation)
            .unwrap()
            .claims
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::S3StoreConfig;
    use rstest::rstest;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// A provider reads its token once, so it has to outlast the whole run.
    #[rstest]
    #[case::plan(false, "stack:vault:plan", 2 * 5)]
    #[case::apply(true, "stack:vault:apply", 2 * 5 + 90)]
    fn a_token_names_the_run_and_outlasts_it(
        #[case] apply: bool,
        #[case] subject: &str,
        #[case] minutes: i64,
    ) {
        let issuer = StackIssuer::testing();
        let grant = StackGrant {
            stack: "vault",
            host: "pi-1",
            revision: "abc",
            audience: "api://AzureADTokenExchange",
            apply,
            timeouts: &StackTimeouts {
                plan: Duration::from_secs(5 * 60),
                apply: Duration::from_secs(90 * 60),
            },
        };
        let issued = issuer.issue(&grant, Utc::now()).unwrap();
        let claims = issuer.verified(&issued.token, grant.audience);
        assert_eq!(claims["sub"], subject);
        assert_eq!(claims["jti"], issued.id);
        let lives = claims["exp"].as_i64().unwrap() - claims["iat"].as_i64().unwrap();
        assert!(lives >= minutes * 60, "{lives} s");
    }

    fn key_file(dir: &Path, name: &str, size: KeySize) {
        let key = KeyPair::generate(size).unwrap();
        let der = key.as_der().unwrap();
        let text = pem::encode(&pem::Pem::new(PEM_TAG, der.as_ref()));
        std::fs::write(dir.join(name), text).unwrap();
    }

    #[test]
    fn a_key_survives_a_restart_and_a_retired_one_stays_published() {
        let dir = tempfile::tempdir().unwrap();
        let load = || StackIssuer::load(dir.path(), "https://id.example.com".into()).unwrap();
        let first = load();
        assert_eq!(load().kid, first.kid);

        std::fs::rename(dir.path().join(KEY), dir.path().join(RETIRED_KEY)).unwrap();
        let rotated = load();
        assert_ne!(rotated.kid, first.kid);
        let published: Vec<&Value> = rotated.published.iter().map(|k| &k["kid"]).collect();
        assert_eq!(published, [&json!(rotated.kid), &json!(first.kid)]);
    }

    #[rstest]
    #[case::small(Some(KeySize::Rsa2048), "2048 bits")]
    #[case::no_key(None, "not a PEM file")]
    fn a_weak_or_broken_key_is_refused(#[case] size: Option<KeySize>, #[case] expected: &str) {
        let dir = tempfile::tempdir().unwrap();
        match size {
            Some(size) => key_file(dir.path(), KEY, size),
            None => std::fs::write(dir.path().join(KEY), "not a key").unwrap(),
        }
        let error = StackIssuer::load(dir.path(), "https://id.example.com".into()).unwrap_err();
        assert!(error.to_string().contains(expected), "{error}");
    }

    #[tokio::test]
    async fn the_documents_are_published_under_the_buckets_prefix() {
        let server = MockServer::start().await;
        for document in [DISCOVERY, JWKS] {
            Mock::given(method("PUT"))
                .and(path(format!("/identity/stacks/{document}")))
                .and(header("content-type", "application/json"))
                .respond_with(ResponseTemplate::new(200))
                .expect(1)
                .mount(&server)
                .await;
        }
        let config = S3StoreConfig {
            endpoint: server.uri(),
            region: "r".into(),
            bucket: "identity".into(),
            prefix: "stacks".into(),
            path_style: true,
            access_key_id: "id".into(),
            secret_access_key: "secret".into(),
        };
        let bucket = S3::new(&config, "stacks.identity.publish").unwrap();
        let issuer = StackIssuer::testing();
        issuer.publish(&bucket).await.unwrap();
        for request in server.received_requests().await.unwrap() {
            let signed = request
                .url
                .query_pairs()
                .any(|(k, v)| k == "X-Amz-SignedHeaders" && v.contains("content-type"));
            assert!(signed, "a bucket checks the headers it is sent");
            assert!(!String::from_utf8_lossy(&request.body).contains("\"d\""));
        }
    }

    /// An address that serves other keys, or none, is worth a warning.
    #[rstest]
    #[case::as_published(None, true)]
    #[case::other_keys(Some(json!({ "keys": [] })), false)]
    #[tokio::test]
    async fn the_issuers_address_is_checked(#[case] served: Option<Value>, #[case] ok: bool) {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let issuer = StackIssuer::load(dir.path(), server.uri()).unwrap();
        for (document, content) in issuer.documents() {
            let answer = served.as_ref().unwrap_or(&content);
            Mock::given(method("GET"))
                .and(path(format!("/{document}")))
                .respond_with(ResponseTemplate::new(200).set_body_json(answer))
                .mount(&server)
                .await;
        }
        assert_eq!(issuer.check().await.is_ok(), ok);
    }
}
