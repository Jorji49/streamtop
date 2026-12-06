// u64 millisecond, tick and byte counts are converted to f64 for display, ratios and averages; they stay far below 2^52.
#![allow(clippy::cast_precision_loss)]

use std::time::{Duration, Instant};

use color_eyre::eyre::{eyre, Result, WrapErr};
use futures::StreamExt;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use reqwest::Client;
use url::Url;

use crate::engine::doh::resolve_doh;
use crate::engine::evidence::ExchangeKind;
use crate::engine::playlist_parser::local_path_from_url;
use crate::engine::redact::redact_url;
use crate::models::{
    DiagCategory, DiagSeverity, DiagnosticFinding, DiagnosticReasonCode, NetworkTiming,
    StreamEvent, MAX_MANIFEST_BYTES, MAX_PLAYLIST_DEPTH,
};

use super::ManifestPoller;

const DEFAULT_UA: &str = concat!("streamtop/", env!("CARGO_PKG_VERSION"));

impl ManifestPoller {
    pub(super) fn traceparent(&self) -> Option<String> {
        self.otel.as_ref().map(|o| o.traceparent())
    }

    pub(super) async fn apply_doh_timing(&self, url: &str, network: &mut NetworkTiming) {
        let Some(ref provider) = self.doh_provider else {
            return;
        };
        if let Ok(cache) = self.doh_cache.lock() {
            if let Some(ms) = *cache {
                network.doh_ms = Some(ms);
                return;
            }
        }
        let host = Url::parse(url)
            .ok()
            .and_then(|u| u.host_str().map(str::to_string));
        let Some(host) = host else {
            return;
        };
        match resolve_doh(&self.client, &host, provider).await {
            Ok(result) => {
                network.doh_ms = Some(result.doh_ms);
                if let Ok(mut cache) = self.doh_cache.lock() {
                    *cache = Some(result.doh_ms);
                }
                if let Some(m) = &self.metrics {
                    if let Ok(mut snap) = m.write() {
                        snap.dns_doh_duration_secs = result.doh_ms as f64 / 1000.0;
                    }
                }
            }
            Err(err) => {
                let already = self.doh_failed.lock().is_ok_and(|f| *f);
                if !already {
                    if let Ok(mut failed) = self.doh_failed.lock() {
                        *failed = true;
                    }
                    self.send_event(StreamEvent::Finding(DiagnosticFinding::with_reason_code(
                        DiagCategory::Info,
                        DiagSeverity::Warn,
                        "DOH_RESOLVE",
                        format!("DoH failed for {host}: {err}"),
                        DiagnosticReasonCode::ErrDohResolutionFailed,
                    )));
                }
            }
        }
    }
    /// Fetch a manifest. Returns the body, the Content-Type, and the URL the
    /// body came from after redirects (relative URIs resolve against it).
    pub(super) async fn fetch_manifest(
        &self,
        url: &str,
    ) -> Result<(Vec<u8>, Option<String>, Option<Url>)> {
        if let Some(path) = local_path_from_url(url) {
            let body = read_file_limited(&path, MAX_MANIFEST_BYTES).await?;
            self.note_exchange(
                ExchangeKind::Manifest,
                url,
                200,
                0,
                0,
                body.len() as u64,
                &[],
                &body,
            );
            return Ok((body, None, Url::parse(url).ok()));
        }
        let started = Instant::now();
        let response = with_probe_read_timeout(async {
            self.client
                .get(url)
                .send()
                .await
                .wrap_err_with(|| format!("GET failed: {}", redact_url(url)))
        })
        .await?;
        let ttfb_ms = crate::engine::num::millis(started.elapsed());
        let final_url = response.url().clone();
        let status = response.status();
        let headers = self.capture_headers(response.headers());
        let code = status.as_u16();
        if !status.is_success() {
            self.note_exchange(
                ExchangeKind::Manifest,
                url,
                code,
                ttfb_ms,
                ttfb_ms,
                0,
                &headers,
                &[],
            );
            return Err(eyre!("HTTP {status} - {}", redact_url(url)));
        }
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(std::string::ToString::to_string);
        let body = read_response_bytes_limited(response, MAX_MANIFEST_BYTES)
            .await
            .wrap_err("failed to read body")?;
        let download_ms = crate::engine::num::millis(started.elapsed());
        self.note_exchange(
            ExchangeKind::Manifest,
            url,
            code,
            ttfb_ms,
            download_ms,
            body.len() as u64,
            &headers,
            &body,
        );
        Ok((body, content_type, Some(final_url)))
    }

    pub(super) async fn fetch_bytes(&self, url: &str) -> Result<Vec<u8>> {
        Ok(self.fetch_manifest(url).await?.0)
    }

    /// Fetch a playlist and return it with the URL to resolve its relative
    /// URIs against: the final URL after redirects, else `url` itself.
    pub(super) async fn fetch_playlist(&self, url: &Url, depth: u32) -> Result<(Vec<u8>, Url)> {
        if depth > MAX_PLAYLIST_DEPTH {
            return Err(eyre!(
                "playlist nesting exceeds MAX_PLAYLIST_DEPTH ({MAX_PLAYLIST_DEPTH})"
            ));
        }
        let (body, _, final_url) = self.fetch_manifest(url.as_str()).await?;
        Ok((body, final_url.unwrap_or_else(|| url.clone())))
    }
}

pub fn build_http_client(headers: &[String], user_agent: Option<&str>) -> Result<Client> {
    use crate::models::{PROBE_CONNECT_TIMEOUT_SECS, PROBE_READ_TIMEOUT_SECS};
    build_http_client_with_timeouts(
        headers,
        user_agent,
        PROBE_CONNECT_TIMEOUT_SECS,
        PROBE_READ_TIMEOUT_SECS,
    )
}

pub(super) async fn with_probe_read_timeout<F, T>(future: F) -> Result<T>
where
    F: std::future::Future<Output = Result<T>>,
{
    use crate::models::PROBE_READ_TIMEOUT_SECS;
    tokio::time::timeout(Duration::from_secs(PROBE_READ_TIMEOUT_SECS), future)
        .await
        .unwrap_or_else(|_| Err(eyre!("probe read timeout after {PROBE_READ_TIMEOUT_SECS}s")))
}

/// Read a response body, stopping with an error once `max` bytes are exceeded.
pub async fn read_response_bytes_limited(
    response: reqwest::Response,
    max: usize,
) -> Result<Vec<u8>> {
    let mut stream = response.bytes_stream();
    let mut buf = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.wrap_err("response stream read error")?;
        if buf.len().saturating_add(chunk.len()) > max {
            return Err(eyre!("response exceeds {max} byte limit"));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

/// Read a local file, returning an error if it is larger than `max`.
pub async fn read_file_limited(path: &std::path::Path, max: usize) -> Result<Vec<u8>> {
    let buf = read_file_prefix(path, max.saturating_add(1)).await?;
    if buf.len() > max {
        return Err(eyre!("file exceeds {max} byte limit: {}", path.display()));
    }
    Ok(buf)
}

/// Read at most `max` bytes from a local file.
pub async fn read_file_prefix(path: &std::path::Path, max: usize) -> Result<Vec<u8>> {
    use tokio::io::AsyncReadExt;
    let mut file = tokio::fs::File::open(path)
        .await
        .wrap_err_with(|| format!("failed to read {}", path.display()))?;
    let mut buf = Vec::new();
    let mut tmp = [0u8; 8192];
    while buf.len() < max {
        let want = (max - buf.len()).min(tmp.len());
        let n = file
            .read(&mut tmp[..want])
            .await
            .wrap_err_with(|| format!("failed to read {}", path.display()))?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    Ok(buf)
}

/// Audit HTTP client with short connect/total timeouts.
pub fn build_audit_http_client(headers: &[String], user_agent: Option<&str>) -> Result<Client> {
    use crate::models::{AUDIT_CONNECT_TIMEOUT_SECS, AUDIT_REQUEST_TIMEOUT_SECS};
    build_http_client_with_timeouts(
        headers,
        user_agent,
        AUDIT_CONNECT_TIMEOUT_SECS,
        AUDIT_REQUEST_TIMEOUT_SECS,
    )
}

fn build_http_client_with_timeouts(
    headers: &[String],
    user_agent: Option<&str>,
    connect_secs: u64,
    timeout_secs: u64,
) -> Result<Client> {
    let mut builder = Client::builder()
        .user_agent(user_agent.unwrap_or(DEFAULT_UA))
        .gzip(true)
        .brotli(true)
        .redirect(crate::engine::redirect::redirect_policy())
        .timeout(Duration::from_secs(timeout_secs))
        .connect_timeout(Duration::from_secs(connect_secs))
        .pool_idle_timeout(Duration::from_secs(90));

    let header_map = parse_headers(headers)?;
    if !header_map.is_empty() {
        builder = builder.default_headers(header_map);
    }

    builder.build().wrap_err("failed to build HTTP client")
}

fn parse_headers(raw: &[String]) -> Result<HeaderMap> {
    let mut map = HeaderMap::new();
    for entry in raw {
        let (name, value) = entry
            .split_once(':')
            .ok_or_else(|| eyre!("invalid header (expected KEY: VALUE): {entry}"))?;
        let name = HeaderName::from_bytes(name.trim().as_bytes())
            .wrap_err_with(|| format!("invalid header name: {name}"))?;
        let value = HeaderValue::from_str(value.trim())
            .wrap_err_with(|| format!("invalid header value: {value}"))?;
        map.insert(name, value);
    }
    Ok(map)
}

pub(super) fn resolve_url(base: &Url, href: &str) -> Result<Url> {
    if let Ok(absolute) = Url::parse(href) {
        return Ok(absolute);
    }
    base.join(href)
        .wrap_err_with(|| format!("failed to join URL: base={base} href={href}"))
}
