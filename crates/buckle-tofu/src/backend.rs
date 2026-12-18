//! OpenTofu's `http` backend, served on loopback for one run. Every state
//! OpenTofu saves goes to the run's [`StateStore`]; it is encrypted by then.

use async_trait::async_trait;
use base64::Engine as _;
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::{Bytes, Incoming};
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode, header};
use hyper_util::rt::TokioIo;
use std::sync::Arc;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

/// The largest state taken from OpenTofu.
const LIMIT: usize = 256 * 1024 * 1024;

/// Where a stack's encrypted state is kept.
#[async_trait]
pub trait StateStore: Send + Sync {
    /// The latest state; `None` for a stack that has none yet.
    async fn read(&self) -> buckle_core::Result<Option<Vec<u8>>>;

    /// Keeps a new state. Once this returns, OpenTofu forgets it, so it must
    /// survive a crash from here on.
    async fn write(&self, state: Vec<u8>) -> buckle_core::Result<()>;
}

/// The backend, until dropped.
pub(crate) struct Backend {
    address: String,
    password: String,
    server: JoinHandle<()>,
}

/// The file that has OpenTofu use the backend; its address is in the
/// environment.
pub(crate) const FILE: &str = "buckle_backend.tf.json";
pub(crate) const CONTENT: &str = r#"{"terraform": {"backend": {"http": {}}}}"#;

const USER: &str = "buckle";

impl Backend {
    pub async fn start(store: Arc<dyn StateStore>) -> buckle_core::Result<Backend> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.map_err(|e| {
            buckle_core::error::wrap_system(
                e,
                "The stack's state could not be served to OpenTofu.",
                &["Check that the host has a loopback interface."],
            )
        })?;
        let address = listener
            .local_addr()
            .map(|a| format!("http://{a}/state"))
            .unwrap_or_default();
        let password = format!("{:032x}", rand::random::<u128>());
        let expected = format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(format!("{USER}:{password}"))
        );
        let expected: Arc<str> = expected.into();
        let server = tokio::spawn(async move {
            // Connections end with the server.
            let mut connections = tokio::task::JoinSet::new();
            while let Ok((stream, _)) = listener.accept().await {
                let (store, expected) = (store.clone(), expected.clone());
                connections.spawn(async move {
                    let service = service_fn(move |request| {
                        let (store, expected) = (store.clone(), expected.clone());
                        async move {
                            Ok::<_, std::convert::Infallible>(
                                answer(&*store, &expected, request).await,
                            )
                        }
                    });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                });
                while connections.try_join_next().is_some() {}
            }
        });
        Ok(Backend {
            address,
            password,
            server,
        })
    }

    /// What OpenTofu reads the backend's configuration from. There is no
    /// lock address: the run holds the stack's lock already.
    pub fn env(&self) -> [(String, String); 3] {
        [
            ("TF_HTTP_ADDRESS".into(), self.address.clone()),
            ("TF_HTTP_USERNAME".into(), USER.into()),
            ("TF_HTTP_PASSWORD".into(), self.password.clone()),
        ]
    }
}

impl Drop for Backend {
    fn drop(&mut self) {
        self.server.abort();
    }
}

async fn answer(
    store: &dyn StateStore,
    expected: &str,
    request: Request<Incoming>,
) -> Response<Full<Bytes>> {
    let respond = |status: StatusCode, body: Vec<u8>| {
        let mut response = Response::new(Full::new(Bytes::from(body)));
        *response.status_mut() = status;
        response
    };
    let failed = |e: buckle_core::Error| {
        tracing::error!(error = %e, "a stack's state could not be read or kept");
        respond(
            StatusCode::INTERNAL_SERVER_ERROR,
            e.description().into_bytes(),
        )
    };
    let authorised = request
        .headers()
        .get(header::AUTHORIZATION)
        .is_some_and(|v| v.as_bytes() == expected.as_bytes());
    if !authorised {
        return respond(StatusCode::UNAUTHORIZED, Vec::new());
    }
    match *request.method() {
        Method::GET => match store.read().await {
            Ok(Some(state)) => respond(StatusCode::OK, state),
            Ok(None) => respond(StatusCode::NOT_FOUND, Vec::new()),
            Err(e) => failed(e),
        },
        Method::POST => match Limited::new(request.into_body(), LIMIT).collect().await {
            Ok(body) => match store.write(body.to_bytes().to_vec()).await {
                Ok(()) => respond(StatusCode::OK, Vec::new()),
                Err(e) => failed(e),
            },
            Err(_) => respond(StatusCode::BAD_REQUEST, Vec::new()),
        },
        // Buckle removes a state only once the stack has left the
        // repository, and never on OpenTofu's word.
        _ => respond(StatusCode::METHOD_NOT_ALLOWED, Vec::new()),
    }
}
