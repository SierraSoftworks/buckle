//! Where state objects are kept: a bucket, or a directory of the server's.
//! An object is written once and never changed.

use crate::config::S3StoreConfig;
use async_trait::async_trait;
use buckle_core::Result;
use rusty_s3::actions::ListObjectsV2;
use rusty_s3::{Bucket, Credentials, S3Action, UrlStyle};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// How long a request to the bucket may take, and how long its signature
/// holds.
const TIMEOUT: Duration = Duration::from_secs(60);

/// How much of a refusal's body is shown.
const SHOWN: usize = 300;

/// One stored object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Object {
    pub key: String,
    pub size: u64,
}

/// A store of immutable objects, named by `/`-separated keys.
#[async_trait]
pub trait Objects: Send + Sync {
    /// Every object whose key starts with `prefix`, in key order.
    async fn list(&self, prefix: &str) -> Result<Vec<Object>>;
    async fn get(&self, key: &str) -> Result<Option<Vec<u8>>>;
    /// Returns once the object would survive a crash.
    async fn put(&self, key: &str, bytes: Vec<u8>) -> Result<()>;
    /// Where the objects are, for operators.
    fn describe(&self) -> String;
}

/// Objects as files under a directory.
#[derive(Debug, Clone)]
pub struct Disk {
    root: PathBuf,
}

impl Disk {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    /// Removes an object; one that is not there is fine.
    pub async fn remove(&self, key: &str) -> Result<()> {
        match tokio::fs::remove_file(self.root.join(key)).await {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(self.failed(e)),
            _ => Ok(()),
        }
    }

    fn failed(&self, e: std::io::Error) -> buckle_core::Error {
        buckle_core::error::wrap_system(
            e,
            format!(
                "Stack state could not be read or kept under {}.",
                self.root.display()
            ),
            &["Check the disk's free space and the server's permissions."],
        )
    }
}

/// Writes `bytes` to `path` so that a crash leaves all of them or none.
fn write_durably(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    let dir = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    // Not `.tfstate`, so a listing never takes a half-written file for one.
    let partial = path.with_extension("partial");
    let mut file = std::fs::File::create(&partial)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    std::fs::rename(&partial, path)?;
    // The rename itself is only durable once the directory is.
    #[cfg(unix)]
    std::fs::File::open(dir)?.sync_all()?;
    Ok(())
}

fn walk(dir: &Path, root: &Path, out: &mut Vec<Object>) -> std::io::Result<()> {
    let entries = match std::fs::read_dir(dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        other => other?,
    };
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            walk(&path, root, out)?;
        } else if path.extension().is_none_or(|e| e != "partial")
            && let Ok(relative) = path.strip_prefix(root)
        {
            out.push(Object {
                key: relative.to_string_lossy().replace('\\', "/"),
                size: entry.metadata()?.len(),
            });
        }
    }
    Ok(())
}

#[async_trait]
impl Objects for Disk {
    async fn list(&self, prefix: &str) -> Result<Vec<Object>> {
        // The directory part of the prefix bounds the walk.
        let dir = prefix.rsplit_once('/').map_or("", |(dir, _)| dir);
        let (dir, root) = (self.root.join(dir), self.root.clone());
        let mut found = tokio::task::spawn_blocking(move || {
            let mut found = Vec::new();
            walk(&dir, &root, &mut found).map(|()| found)
        })
        .await
        .map_err(std::io::Error::other)
        .flatten()
        .map_err(|e| self.failed(e))?;
        found.retain(|o| o.key.starts_with(prefix));
        found.sort_by(|a, b| a.key.cmp(&b.key));
        Ok(found)
    }

    async fn get(&self, key: &str) -> Result<Option<Vec<u8>>> {
        match tokio::fs::read(self.root.join(key)).await {
            Ok(bytes) => Ok(Some(bytes)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(self.failed(e)),
        }
    }

    async fn put(&self, key: &str, bytes: Vec<u8>) -> Result<()> {
        let path = self.root.join(key);
        tokio::task::spawn_blocking(move || write_durably(&path, &bytes))
            .await
            .map_err(std::io::Error::other)
            .flatten()
            .map_err(|e| self.failed(e))
    }

    fn describe(&self) -> String {
        self.root.display().to_string()
    }
}

/// Objects in an S3-compatible bucket.
pub struct S3 {
    /// The setting of server.yaml it comes from, for messages.
    setting: &'static str,
    bucket: Bucket,
    credentials: Credentials,
    prefix: String,
    http: reqwest::Client,
}

impl std::fmt::Debug for S3 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("S3").field(&self.describe()).finish()
    }
}

impl S3 {
    /// `setting` is where in server.yaml `config` stands.
    pub fn new(config: &S3StoreConfig, setting: &'static str) -> Result<Self> {
        let bad_endpoint = |e: String| {
            buckle_core::error::user(
                format!(
                    "`{setting}.endpoint` ('{}') is not usable: {e}.",
                    config.endpoint
                ),
                &["Set it to the S3 endpoint's http(s) URL, without the bucket."],
            )
        };
        let endpoint =
            url::Url::parse(&config.endpoint).map_err(|e| bad_endpoint(e.to_string()))?;
        let style = if config.path_style {
            UrlStyle::Path
        } else {
            UrlStyle::VirtualHost
        };
        let bucket = Bucket::new(
            endpoint,
            style,
            config.bucket.clone(),
            config.region.clone(),
        )
        .map_err(|e| bad_endpoint(e.to_string()))?;
        let http = reqwest::Client::builder()
            .timeout(TIMEOUT)
            .build()
            .map_err(|e| {
                buckle_core::error::wrap_system(
                    e,
                    "The S3 client could not be set up.",
                    &["Check the server's TLS configuration."],
                )
            })?;
        let prefix = config.prefix.trim_matches('/');
        Ok(Self {
            setting,
            bucket,
            credentials: Credentials::new(&config.access_key_id, &config.secret_access_key),
            prefix: if prefix.is_empty() {
                String::new()
            } else {
                format!("{prefix}/")
            },
            http,
        })
    }

    /// Stores an object that is served as `content_type`.
    pub async fn put_as(
        &self,
        key: &str,
        bytes: Vec<u8>,
        content_type: Option<&'static str>,
    ) -> Result<()> {
        let key = format!("{}{key}", self.prefix);
        let mut action = self.bucket.put_object(Some(&self.credentials), &key);
        if let Some(content_type) = content_type {
            action.headers_mut().insert("content-type", content_type);
        }
        let mut request = self.http.put(action.sign(TIMEOUT));
        if let Some(content_type) = content_type {
            request = request.header(reqwest::header::CONTENT_TYPE, content_type);
        }
        let what = "store an object";
        match self.send(what, request.body(bytes)).await? {
            Some(_) => Ok(()),
            None => Err(self.refused(what, reqwest::StatusCode::NOT_FOUND, "")),
        }
    }

    /// `None` for a 404 answer.
    async fn send(
        &self,
        what: &str,
        request: reqwest::RequestBuilder,
    ) -> Result<Option<reqwest::Response>> {
        // The URL carries the signature, so no error may show it.
        let response = request.send().await.map_err(|e| {
            buckle_core::error::wrap_system(
                e.without_url(),
                format!(
                    "The bucket {} could not be reached to {what}.",
                    self.describe()
                ),
                &["Check the bucket's service and the network between it and the Buckle server."],
            )
        })?;
        let status = response.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            // A missing bucket answers the same way as a missing object.
            let body = response.text().await.unwrap_or_default();
            if body.contains("NoSuchBucket") {
                return Err(self.refused(what, status, &body));
            }
            return Ok(None);
        }
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(self.refused(what, status, &body));
        }
        Ok(Some(response))
    }

    fn refused(&self, what: &str, status: reqwest::StatusCode, body: &str) -> buckle_core::Error {
        let shown: String = body.chars().take(SHOWN).collect();
        buckle_core::error::system(
            format!(
                "The bucket {} of `{}` refused to {what} ({status}): {shown}",
                self.describe(),
                self.setting
            ),
            &[
                "Check that setting in server.yaml: the bucket's name, region and access key, and what the key may do.",
            ],
        )
    }

    fn interrupted(&self, e: reqwest::Error) -> buckle_core::Error {
        buckle_core::error::wrap_system(
            e.without_url(),
            format!("The bucket {} stopped answering.", self.describe()),
            &["Check the network between it and the Buckle server."],
        )
    }
}

#[async_trait]
impl Objects for S3 {
    async fn list(&self, prefix: &str) -> Result<Vec<Object>> {
        let mut found = Vec::new();
        let mut next: Option<String> = None;
        loop {
            let mut action = self.bucket.list_objects_v2(Some(&self.credentials));
            action.with_prefix(format!("{}{prefix}", self.prefix));
            if let Some(token) = next.take() {
                action.with_continuation_token(token);
            }
            let Some(response) = self
                .send("list it", self.http.get(action.sign(TIMEOUT)))
                .await?
            else {
                return Ok(found);
            };
            let body = response.text().await.map_err(|e| self.interrupted(e))?;
            let page = ListObjectsV2::parse_response(&body).map_err(|e| {
                buckle_core::error::wrap_system(
                    e,
                    format!(
                        "The bucket {} listed its objects in a form Buckle cannot read.",
                        self.describe()
                    ),
                    &["Check that its `endpoint` in server.yaml is an S3 API endpoint."],
                )
            })?;
            found.extend(page.contents.into_iter().filter_map(|o| {
                Some(Object {
                    key: o.key.strip_prefix(&self.prefix)?.to_owned(),
                    size: o.size.unwrap_or_default(),
                })
            }));
            next = page.next_continuation_token;
            if next.is_none() {
                found.sort_by(|a, b| a.key.cmp(&b.key));
                return Ok(found);
            }
        }
    }

    async fn get(&self, key: &str) -> Result<Option<Vec<u8>>> {
        let key = format!("{}{key}", self.prefix);
        let url = self
            .bucket
            .get_object(Some(&self.credentials), &key)
            .sign(TIMEOUT);
        match self.send("read an object", self.http.get(url)).await? {
            None => Ok(None),
            Some(response) => response
                .bytes()
                .await
                .map(|b| Some(b.to_vec()))
                .map_err(|e| self.interrupted(e)),
        }
    }

    async fn put(&self, key: &str, bytes: Vec<u8>) -> Result<()> {
        self.put_as(key, bytes, None).await
    }

    fn describe(&self) -> String {
        format!(
            "{}{}",
            self.bucket.base_url().as_str().trim_end_matches('/'),
            if self.prefix.is_empty() {
                String::new()
            } else {
                format!("/{}", self.prefix.trim_end_matches('/'))
            }
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn s3(server: &MockServer) -> S3 {
        S3::new(
            &S3StoreConfig {
                endpoint: server.uri(),
                region: "eu-central-003".into(),
                bucket: "state".into(),
                prefix: "home/".into(),
                path_style: true,
                access_key_id: "key-id".into(),
                secret_access_key: "very-secret".into(),
            },
            "stacks.state",
        )
        .unwrap()
    }

    #[tokio::test]
    async fn a_directory_keeps_objects() {
        let dir = tempfile::tempdir().unwrap();
        let disk = Disk::new(dir.path().join("objects"));
        assert!(disk.list("dns/").await.unwrap().is_empty());
        for key in ["dns/2", "dns/1", "dns-other/1"] {
            disk.put(key, key.into()).await.unwrap();
        }
        // What a crash in the middle of a write leaves.
        std::fs::write(dir.path().join("objects/dns/3.partial"), "x").unwrap();
        let keys: Vec<String> = disk
            .list("dns/")
            .await
            .unwrap()
            .into_iter()
            .map(|o| o.key)
            .collect();
        assert_eq!(keys, ["dns/1", "dns/2"]);
        assert_eq!(disk.get("dns/1").await.unwrap().unwrap(), b"dns/1");
        assert_eq!(disk.get("dns/9").await.unwrap(), None);
    }

    fn page(keys: &[&str], next: Option<&str>) -> ResponseTemplate {
        let contents: String = keys
            .iter()
            .map(|k| format!("<Contents><Key>{k}</Key><Size>5</Size></Contents>"))
            .collect();
        let next = next.map_or(String::new(), |t| {
            format!("<NextContinuationToken>{t}</NextContinuationToken>")
        });
        ResponseTemplate::new(200).set_body_string(format!(
            r#"<?xml version="1.0"?><ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><IsTruncated>{}</IsTruncated>{contents}{next}</ListBucketResult>"#,
            !next.is_empty()
        ))
    }

    #[tokio::test]
    async fn a_bucket_keeps_objects_under_its_prefix() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/state/"))
            .and(query_param("prefix", "home/dns/"))
            .and(query_param("continuation-token", "more"))
            .respond_with(page(&["home/dns/2"], None))
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/state/"))
            .and(query_param("prefix", "home/dns/"))
            .respond_with(page(&["home/dns/1"], Some("more")))
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/state/home/dns/1"))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/state/home/dns/1"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"state"))
            .mount(&server)
            .await;
        let bucket = s3(&server);
        bucket.put("dns/1", b"state".to_vec()).await.unwrap();
        let keys: Vec<String> = bucket
            .list("dns/")
            .await
            .unwrap()
            .into_iter()
            .map(|o| o.key)
            .collect();
        assert_eq!(keys, ["dns/1", "dns/2"]);
        assert_eq!(bucket.get("dns/1").await.unwrap().unwrap(), b"state");
        assert_eq!(bucket.get("dns/9").await.unwrap(), None);
    }

    /// A signed URL is a credential, so a failure never shows one; nor may a
    /// bucket that is not there read as a stack without state.
    #[tokio::test]
    async fn a_failing_bucket_says_so_without_its_credentials() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/state/home/dns/1"))
            .respond_with(ResponseTemplate::new(404).set_body_string("<Code>NoSuchBucket</Code>"))
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .respond_with(ResponseTemplate::new(403).set_body_string("<Code>AccessDenied</Code>"))
            .mount(&server)
            .await;
        let bucket = s3(&server);
        let missing = bucket.get("dns/1").await.unwrap_err();
        let denied = bucket.put("dns/1", vec![1]).await.unwrap_err();
        drop(server);
        let mut away = s3(&MockServer::start().await);
        away.bucket = Bucket::new(
            "http://127.0.0.1:1".parse().unwrap(),
            UrlStyle::Path,
            "state",
            "r",
        )
        .unwrap();
        let unreachable = away.list("").await.unwrap_err();
        for (error, said) in [
            (missing, "NoSuchBucket"),
            (denied, "AccessDenied"),
            (unreachable, "could not be reached"),
        ] {
            let shown = format!("{error} {error:?}");
            assert!(shown.contains(said), "{shown}");
            assert!(
                !shown.contains("Signature") && !shown.contains("very-secret"),
                "{shown}"
            );
        }
    }
}
