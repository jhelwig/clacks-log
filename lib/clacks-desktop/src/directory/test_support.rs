//! Authored local HTTP fixture shared by actual adapter and lookup-runtime scenarios.

use axum::{
    body::Body,
    extract::{Request, State},
    response::Response,
};
use clacks_model::{directory::values::LookupKey, scalar::RecordedCallsign};
use clacks_sync::protocol::directory::DirectoryLogin;
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};
use tokio::sync::oneshot;

/// Recorded wire input excludes any production service or account.
#[derive(Clone)]
pub(super) struct Captured {
    /// Actual encoded request URI.
    pub(super) uri: String,
    /// Method chosen by the adapter.
    pub(super) method: String,
    /// Authorization supplied to the fixture.
    pub(super) authorization: Option<String>,
    /// Actual form or JSON bytes.
    pub(super) body: String,
}

/// Ordered authored responses and captured real HTTP requests.
pub(crate) struct Fixture {
    /// Local endpoint used by the ordinary adapter constructor.
    pub(crate) endpoint: url::Url,
    /// Captured inputs.
    pub(super) requests: Arc<Mutex<Vec<Captured>>>,
    /// Fixture listener owner.
    server: tokio::task::JoinHandle<()>,
}

/// Server fixture state has no provider behavior beyond its finite response sequence.
#[derive(Clone)]
struct FixtureState {
    /// Recorded actual inputs.
    pub(super) requests: Arc<Mutex<Vec<Captured>>>,
    /// Authored ordered outputs.
    responses: Arc<Mutex<VecDeque<Reply>>>,
}

/// A scripted fixture response, optionally gated before its headers are sent.
enum Reply {
    /// Send the scripted response as soon as its request is captured.
    Ready(Response),
    /// Keep the captured request pending until the test releases its response.
    Held {
        /// Status, headers, and body to send together after release.
        response: Response,
        /// Signal that permits this fixture to send its response.
        release: oneshot::Receiver<()>,
    },
}

impl Fixture {
    /// Return the captured POST authentication body.
    pub(crate) fn login_body(&self) -> anyhow::Result<String> {
        self.requests
            .lock()
            .expect("the fixture records input before serving a response")
            .iter()
            .find(|request| request.method == "POST")
            .map(|request| request.body.clone())
            .ok_or_else(|| anyhow::anyhow!("the fixture did not receive a login"))
    }

    /// Count actual QRZ lookup HTTP requests, excluding authentication.
    pub(crate) fn lookup_count(&self) -> usize {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|request| request.method == "GET")
            .count()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

/// Serve finite responses; an unexpected request fails rather than authenticating by fiction.
pub(crate) async fn fixture(responses: Vec<Response>) -> anyhow::Result<Fixture> {
    serve(responses.into_iter().map(Reply::Ready).collect()).await
}

/// Serve the last response only after the test releases its status and body.
pub(crate) async fn fixture_with_held_response(
    responses: Vec<Response>,
    held: Response,
) -> anyhow::Result<(Fixture, oneshot::Sender<()>)> {
    let (release, released) = oneshot::channel();
    let mut replies: VecDeque<_> = responses.into_iter().map(Reply::Ready).collect();
    replies.push_back(Reply::Held {
        response: held,
        release: released,
    });
    Ok((serve(replies).await?, release))
}

/// Serve authored response steps to the real provider client over loopback.
async fn serve(responses: VecDeque<Reply>) -> anyhow::Result<Fixture> {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let state = FixtureState {
        requests: requests.clone(),
        responses: Arc::new(Mutex::new(responses)),
    };
    let router = axum::Router::new()
        .fallback(
            async |State(state): State<FixtureState>, request: Request| {
                let uri = request.uri().to_string();
                let method = request.method().to_string();
                let authorization = request
                    .headers()
                    .get("authorization")
                    .map(|value| value.to_str().unwrap().to_owned());
                let bytes = axum::body::to_bytes(request.into_body(), 4096)
                    .await
                    .unwrap();
                state.requests.lock().unwrap().push(Captured {
                    uri,
                    method,
                    authorization,
                    body: String::from_utf8(bytes.to_vec()).unwrap(),
                });
                let reply = state
                    .responses
                    .lock()
                    .unwrap()
                    .pop_front()
                    .expect("unexpected provider request");
                match reply {
                    Reply::Ready(response) => response,
                    Reply::Held { response, release } => {
                        release
                            .await
                            .expect("the test releases the scripted response");
                        response
                    }
                }
            },
        )
        .with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}/", listener.local_addr()?).parse()?;
    let server = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    Ok(Fixture {
        endpoint,
        requests,
        server,
    })
}

/// Author a response without fixture-owned retry logic.
pub(crate) fn response(status: u16, body: &'static str) -> Response {
    Response::builder()
        .status(status)
        .body(Body::from(body))
        .unwrap()
}

/// Synthetic login whose exact bytes must be form/JSON encoded only in the POST body.
pub(crate) fn material() -> DirectoryLogin {
    DirectoryLogin {
        username: "fixture-user".into(),
        password: "secret&+ sentinel".into(),
    }
}

/// Normalize using the same recorded-call boundary as production.
pub(crate) fn key() -> LookupKey {
    LookupKey::from_recorded(&RecordedCallsign::new("EA8/W7TEST").unwrap())
}
