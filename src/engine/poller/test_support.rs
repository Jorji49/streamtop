//! Shared helpers for poller unit tests: a tiny HTTP server with fixed
//! answers and a poller wired to an event channel.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::{HeaderMap, Response, StatusCode, Uri};
use tokio::sync::mpsc::{self, Receiver};

use crate::models::StreamEvent;

use super::ManifestPoller;

/// One canned answer.
#[derive(Clone)]
pub(super) struct Canned {
    pub(super) status: u16,
    pub(super) body: Vec<u8>,
    pub(super) content_type: &'static str,
    pub(super) headers: Vec<(&'static str, &'static str)>,
}

impl Canned {
    pub(super) fn ok(body: impl Into<Vec<u8>>, content_type: &'static str) -> Self {
        Self {
            status: 200,
            body: body.into(),
            content_type,
            headers: Vec::new(),
        }
    }

    pub(super) fn status(status: u16) -> Self {
        Self {
            status,
            body: Vec::new(),
            content_type: "text/plain",
            headers: Vec::new(),
        }
    }
}

/// Requests seen by a [`spawn_server`] server, by path and query.
pub(super) type RequestLog = Arc<Mutex<Vec<(String, Option<String>)>>>;

/// Serve `routes` (path without query -> answer) on 127.0.0.1. A `"*"` key
/// answers every other path; without it unknown paths answer 404. A `Range: bytes=a-b` header on a 200 answer returns 206.
pub(super) async fn spawn_server(
    routes: HashMap<&'static str, Canned>,
) -> (SocketAddr, RequestLog, tokio::task::JoinHandle<()>) {
    let routes = Arc::new(routes);
    let log: RequestLog = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&log);
    let app = axum::Router::new().fallback(move |uri: Uri, headers: HeaderMap| {
        let routes = Arc::clone(&routes);
        let seen = Arc::clone(&seen);
        async move {
            if let Ok(mut l) = seen.lock() {
                l.push((uri.path().to_string(), uri.query().map(str::to_string)));
            }
            let Some(c) = routes.get(uri.path()).or_else(|| routes.get("*")).cloned() else {
                return Response::builder()
                    .status(StatusCode::NOT_FOUND)
                    .body(Body::empty())
                    .expect("404");
            };
            let range = headers
                .get("range")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.strip_prefix("bytes="))
                .and_then(|v| v.split_once('-'))
                .and_then(|(a, b)| Some((a.parse::<usize>().ok()?, b.parse::<usize>().ok()?)));
            let mut builder = Response::builder().header("content-type", c.content_type);
            for (k, v) in &c.headers {
                builder = builder.header(*k, *v);
            }
            match range {
                Some((start, end)) if c.status == 200 && start < c.body.len() => {
                    let end = end.min(c.body.len() - 1);
                    builder
                        .status(StatusCode::PARTIAL_CONTENT)
                        .header(
                            "content-range",
                            format!("bytes {start}-{end}/{}", c.body.len()),
                        )
                        .body(Body::from(c.body[start..=end].to_vec()))
                        .expect("206")
                }
                _ => builder
                    .status(StatusCode::from_u16(c.status).expect("status"))
                    .body(Body::from(c.body))
                    .expect("response"),
            }
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let handle = tokio::spawn(async move {
        axum::serve(listener, app).await.ok();
    });
    (addr, log, handle)
}

/// A poller for `url` (100 ms poll interval) and the receiving end of its
/// event channel.
pub(super) fn poller(url: &str, probe_headers: bool) -> (ManifestPoller, Receiver<StreamEvent>) {
    let (tx, rx) = mpsc::channel(4096);
    let p =
        ManifestPoller::new(url, &[], None, Some(100), probe_headers, false, tx).expect("poller");
    (p, rx)
}

/// Run a poller for `ms` milliseconds and return every event it sent.
pub(super) async fn run_for(
    poller: ManifestPoller,
    mut rx: Receiver<StreamEvent>,
    ms: u64,
) -> Vec<StreamEvent> {
    let task = tokio::spawn(poller.run());
    let deadline = tokio::time::Instant::now() + Duration::from_millis(ms);
    let mut out = Vec::new();
    while let Ok(Some(ev)) = tokio::time::timeout_at(deadline, rx.recv()).await {
        out.push(ev);
    }
    task.abort();
    out
}

/// Drain whatever is already queued on `rx`.
pub(super) fn drain(rx: &mut Receiver<StreamEvent>) -> Vec<StreamEvent> {
    let mut out = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        out.push(ev);
    }
    out
}

/// Log messages among `events`.
pub(super) fn logs(events: &[StreamEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|e| match e {
            StreamEvent::Log { message, .. } => Some(message.clone()),
            _ => None,
        })
        .collect()
}

/// Finding rule names among `events`.
pub(super) fn rules(events: &[StreamEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|e| match e {
            StreamEvent::Finding(f) => Some(f.rule.to_string()),
            _ => None,
        })
        .collect()
}

/// One 188-byte MPEG-TS packet with sync byte, PID 0x100 and payload only.
pub(super) fn ts_packet() -> Vec<u8> {
    let mut p = vec![0xffu8; 188];
    p[0] = 0x47;
    p[1] = 0x01;
    p[2] = 0x00;
    p[3] = 0x10;
    p
}
