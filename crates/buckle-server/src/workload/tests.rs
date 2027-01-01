use super::*;
use base64::Engine as _;
use rstest::rstest;
use std::sync::LazyLock;

pub(crate) struct Key {
    der: Vec<u8>,
    jwk: serde_json::Value,
}

pub(crate) fn rsa_key(kid: &str) -> Key {
    use rsa::pkcs1::EncodeRsaPrivateKey as _;
    use rsa::traits::PublicKeyParts as _;
    let key = rsa::RsaPrivateKey::new(&mut rsa::rand_core::OsRng, 2048).unwrap();
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    Key {
        der: key.to_pkcs1_der().unwrap().as_bytes().to_vec(),
        jwk: serde_json::json!({
            "kty": "RSA", "use": "sig", "alg": "RS256", "kid": kid,
            "n": b64.encode(key.n().to_bytes_be()),
            "e": b64.encode(key.e().to_bytes_be()),
        }),
    }
}

pub(crate) static CLUSTER: LazyLock<Key> = LazyLock::new(|| rsa_key("k1"));
static ROTATED: LazyLock<Key> = LazyLock::new(|| rsa_key("k2"));
static FORGER: LazyLock<Key> = LazyLock::new(|| rsa_key("k1"));

pub(crate) fn jwks(keys: &[&Key]) -> String {
    serde_json::json!({ "keys": keys.iter().map(|k| k.jwk.clone()).collect::<Vec<_>>() })
        .to_string()
}

pub(crate) fn nomad_claims(job: &str) -> serde_json::Value {
    let now = chrono::Utc::now().timestamp();
    serde_json::json!({
        "aud": AUDIENCE,
        "iss": "https://nomad.home",
        "sub": format!("global:default:{job}:executor:agent:buckle"),
        "nomad_namespace": "default",
        "nomad_job_id": job,
        "iat": now,
        "exp": now + 3600,
    })
}

pub(crate) fn mint(key: &Key, kid: &str, claims: &serde_json::Value) -> String {
    let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256);
    header.kid = Some(kid.into());
    jsonwebtoken::encode(
        &header,
        claims,
        &jsonwebtoken::EncodingKey::from_rsa_der(&key.der),
    )
    .unwrap()
}

fn pinned(name: &str, keys: &[&Key]) -> Issuer {
    Issuer {
        name: name.into(),
        subjects: None,
        trust: ClusterTrust {
            keys: Some(jwks(keys)),
            ..Default::default()
        },
        learned: None,
    }
}

fn with(claims: serde_json::Value, edit: impl FnOnce(&mut serde_json::Value)) -> serde_json::Value {
    let mut claims = claims;
    edit(&mut claims);
    claims
}

#[tokio::test]
async fn a_token_says_who_the_plugin_is_and_until_when() {
    let token = mint(&CLUSTER, "k1", &nomad_claims("buckle-executor"));
    let verified = WorkloadTrust::default()
        .verify(&[pinned("nomad", &[&CLUSTER])], &token, None)
        .await
        .unwrap();
    assert_eq!(
        (verified.issuer.as_str(), verified.subject.as_str()),
        ("nomad", "default/buckle-executor")
    );
    let left = (verified.until - Utc::now()).num_seconds();
    assert!((3500..=3700).contains(&left), "{left}");
}

#[rstest]
#[case::another_audience(with(nomad_claims("buckle-executor"), |c| c["aud"] = "vault".into()), &*CLUSTER, "not meant for")]
#[case::expired(with(nomad_claims("buckle-executor"), |c| c["exp"] = (chrono::Utc::now().timestamp() - 600).into()), &*CLUSTER, "expired")]
#[case::forged(nomad_claims("buckle-executor"), &*FORGER, "do not verify")]
#[tokio::test]
async fn tokens_that_were_not_meant_for_buckle_are_refused(
    #[case] claims: serde_json::Value,
    #[case] signer: &Key,
    #[case] reason: &str,
) {
    let token = mint(signer, "k1", &claims);
    let err = WorkloadTrust::default()
        .verify(&[pinned("nomad", &[&CLUSTER])], &token, None)
        .await
        .unwrap_err();
    assert!(err.contains(reason), "{err}");
}

#[tokio::test]
async fn an_issuer_and_subjects_narrow_what_is_accepted() {
    let mut c = pinned("nomad", &[&CLUSTER]);
    c.trust.issuer = Some("https://other".into());
    c.subjects = Some(vec!["ops/runner".into()]);
    let token = mint(&CLUSTER, "k1", &nomad_claims("buckle-executor"));
    let err = WorkloadTrust::default()
        .verify(&[c.clone()], &token, None)
        .await
        .unwrap_err();
    assert!(err.contains("issuer"), "{err}");

    c.trust.issuer = Some("https://nomad.home".into());
    let err = WorkloadTrust::default()
        .verify(&[c.clone()], &token, None)
        .await
        .unwrap_err();
    assert!(err.contains("not one of its trusted subjects"), "{err}");

    let ok = mint(
        &CLUSTER,
        "k1",
        &with(nomad_claims("runner"), |v| {
            v["nomad_namespace"] = "ops".into()
        }),
    );
    let verified = WorkloadTrust::default()
        .verify(&[c], &ok, None)
        .await
        .unwrap();
    assert_eq!(verified.subject, "ops/runner");
}

#[rstest]
#[case::symmetric({
    let mut h = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::HS256);
    h.kid = Some("k1".into());
    jsonwebtoken::encode(&h, &nomad_claims("buckle-executor"), &jsonwebtoken::EncodingKey::from_secret(b"k")).unwrap()
}, "asymmetric")]
#[case::no_kid({
    jsonwebtoken::encode(&jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256), &nomad_claims("buckle-executor"), &jsonwebtoken::EncodingKey::from_rsa_der(&CLUSTER.der)).unwrap()
}, "`kid`")]
#[case::not_a_jwt("hello".to_owned(), "not a JWT")]
#[tokio::test]
async fn malformed_tokens_are_refused(#[case] token: String, #[case] reason: &str) {
    let err = WorkloadTrust::default()
        .verify(&[pinned("nomad", &[&CLUSTER])], &token, None)
        .await
        .unwrap_err();
    assert!(err.contains(reason), "{err}");
}

#[tokio::test]
async fn keys_are_fetched_from_the_clusters_jwks_url() {
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::path("/.well-known/jwks.json"))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .set_body_raw(jwks(&[&CLUSTER]), "application/json"),
        )
        .expect(1)
        .mount(&server)
        .await;
    let c = Issuer {
        name: "nomad".into(),
        subjects: None,
        trust: ClusterTrust {
            jwks_url: Some(format!("{}/.well-known/jwks.json", server.uri())),
            ..Default::default()
        },
        learned: None,
    };
    let trust = WorkloadTrust::default();
    let token = mint(&CLUSTER, "k1", &nomad_claims("buckle-executor"));
    for _ in 0..2 {
        trust
            .verify(std::slice::from_ref(&c), &token, None)
            .await
            .unwrap();
    }
}

/// A key that an issuer has here is asked of no address; else every address is
/// asked once, all at the same time, and one that fails is left alone for a
/// while.
#[rstest::rstest]
#[case::pinned(true, 0)]
#[case::to_be_fetched(false, 1)]
#[tokio::test]
async fn slow_issuers_hold_nobody_up(#[case] known: bool, #[case] asked: u64) {
    let server = wiremock::MockServer::start().await;
    let slow = std::time::Duration::from_millis(300);
    let wrong = wiremock::ResponseTemplate::new(503).set_delay(slow);
    for path in ["/a", "/b", "/c"] {
        wiremock::Mock::given(wiremock::matchers::path(path))
            .respond_with(wrong.clone())
            .expect(asked)
            .mount(&server)
            .await;
    }
    let mut issuers = ["a", "b", "c"].map(|name| {
        let mut issuer = pinned(name, &[]);
        issuer.trust.keys = None;
        issuer.trust.jwks_url = Some(format!("{}/{name}", server.uri()));
        issuer
    });
    if known {
        issuers[2].trust.keys = Some(jwks(&[&CLUSTER]));
    }
    let trust = WorkloadTrust::default();
    let token = mint(&CLUSTER, "k1", &nomad_claims("buckle"));
    let began = Instant::now();
    let both = tokio::join!(
        trust.verify(&issuers, &token, None),
        trust.verify(&issuers, &token, None)
    );
    assert!(began.elapsed() < slow * 2, "one after another");
    assert_eq!((both.0.is_ok(), both.1.is_ok()), (known, known));
}

/// Where the server reads the keys at an address, no plugin brings any.
#[tokio::test]
async fn nothing_is_learned_of_an_issuer_with_an_address() {
    let mut issuer = pinned("nomad", &[&CLUSTER]);
    issuer.trust.jwks_url = Some("http://127.0.0.1:9/jwks".into());
    let token = mint(&CLUSTER, "k1", &nomad_claims("buckle"));
    let brought = jwks(&[&CLUSTER, &ROTATED]);
    let trust = WorkloadTrust::default();
    let verified = trust.verify(&[issuer], &token, Some(&brought)).await;
    assert_eq!(verified.unwrap().learn, None);
}

#[tokio::test]
async fn a_relayed_key_set_is_learned_only_when_it_holds_the_trusted_key() {
    let trust = WorkloadTrust::default();
    let c = pinned("nomad", &[&CLUSTER]);
    let token = mint(&CLUSTER, "k1", &nomad_claims("buckle-executor"));

    let forged = jwks(&[&FORGER, &ROTATED]);
    let refused = trust
        .verify(std::slice::from_ref(&c), &token, Some(&forged))
        .await
        .unwrap();
    assert_eq!(
        refused.learn, None,
        "a relay holding another key under the same kid"
    );

    let rotated = jwks(&[&CLUSTER, &ROTATED]);
    let (key, learned) = trust
        .verify(std::slice::from_ref(&c), &token, Some(&rotated))
        .await
        .unwrap()
        .learn
        .expect("the rotated set is learned");

    assert_eq!(key, learned_key(&c, "default/buckle-executor"));

    // After rotation the cluster signs with the new key the pinned set lacks.
    let after = mint(&ROTATED, "k2", &nomad_claims("buckle-executor"));
    assert!(
        trust
            .verify(std::slice::from_ref(&c), &after, None)
            .await
            .is_err()
    );
    let c = Issuer {
        learned: Some(learned.clone()),
        ..c
    };
    let again = trust.verify(&[c], &after, Some(&learned)).await.unwrap();
    assert_eq!(again.learn, None, "nothing new to learn");
}

/// What one plugin relays says nothing of another, nor once the issuer is
/// declared with other keys.
#[test]
fn learned_keys_are_for_one_subject_and_one_declaration() {
    let nomad = pinned("nomad", &[&CLUSTER]);
    let key = learned_key(&nomad, "default/a");
    assert_eq!(key, learned_key(&nomad, "default/a"));
    assert_ne!(key, learned_key(&nomad, "default/b"));
    let declared_anew = pinned("nomad", &[&ROTATED]);
    assert_ne!(key, learned_key(&declared_anew, "default/a"));
}

fn offering(drivers: &[&str]) -> Option<Vec<buckle_api::OfferedDriver>> {
    let drivers = drivers.iter().map(|name| buckle_api::OfferedDriver {
        name: (*name).into(),
        ..Default::default()
    });
    Some(drivers.collect())
}

/// Each target takes the plugins that its `served_by` names, of those that
/// offer its driver; a plugin is let go of once that is no longer so, without
/// waiting for it to come back.
#[rstest]
#[case::named(OURS, "nomad", offering(&["nomad"]), &["edge", "home"])]
#[case::it_did_not_say_what_it_offers(OURS, "nomad", None, &["edge", "home", "runs"])]
#[case::another_driver(OURS, "nomad", offering(&["terraform"]), &["runs"])]
#[case::another_job("plugin.issuer == \"nomad\" && plugin.subject == \"default/other\"", "nomad", None, &[])]
#[case::hosts_only("plugin.host == \"a\"", "nomad", None, &[])]
#[case::open_to_everyone("true", "nomad", None, &[])]
#[case::the_issuer_left(OURS, "k3s", None, &[])]
fn a_target_takes_the_plugins_that_it_names(
    #[case] served_by: &str,
    #[case] issuer: &str,
    #[case] drivers: Option<Vec<buckle_api::OfferedDriver>>,
    #[case] expected: &[&str],
) {
    let fleet = FleetConfig::parse(&format!(
        "version: 3\nfleet:\n  targets:\n    home: {{ driver: nomad, served_by: '{served_by}' }}\n    edge: {{ driver: nomad, spec: {{ cluster: home, namespaces: [edge] }} }}\n    runs: {{ driver: terraform, served_by: '{served_by}' }}\n  issuers: {{ {issuer}: {{ jwks: 'http://a' }} }}\n"
    ))
    .unwrap();
    let who = ("nomad", "default/buckle");
    let plugin = HostRecord::unknown("p", who, drivers, Utc::now());
    assert_eq!(served(&plugin, &fleet, &BTreeMap::new()), expected);
}

const OURS: &str = "plugin.issuer == \"nomad\" && plugin.subject == \"default/buckle\"";

#[tokio::test]
async fn a_token_of_two_issuers_is_refused() {
    let token = mint(&CLUSTER, "k1", &nomad_claims("buckle-executor"));
    let both = [pinned("a", &[&CLUSTER]), pinned("b", &[&CLUSTER])];
    let trust = WorkloadTrust::default();
    let err = trust.verify(&both, &token, None).await.unwrap_err();
    assert!(err.contains("several issuers"), "{err}");
}

#[test]
fn kubernetes_tokens_are_named_by_their_subject() {
    let claims = serde_json::json!({ "sub": "system:serviceaccount:buckle-system:buckle-executor", "kubernetes.io": {} });
    let claims = claims.as_object().unwrap();
    assert_eq!(
        subject(claims).as_deref(),
        Some("system:serviceaccount:buckle-system:buckle-executor")
    );
}
