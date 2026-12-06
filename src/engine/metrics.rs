//! Prometheus `/metrics` exporter (`OpenMetrics` text).

// u64 millisecond, tick and byte counts are converted to f64 for display, ratios and averages; they stay far below 2^52.
#![allow(clippy::cast_precision_loss)]

use std::collections::HashMap;
use std::fmt::Write as _;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::process::ExitCode;
use std::sync::{Arc, RwLock};

use axum::http::{header, HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::get;
use axum::Router;
use color_eyre::eyre::Result;
use subtle::ConstantTimeEq;
use tokio::sync::mpsc;

use crate::engine::channel_stats::channel_dropped_total;

use crate::engine::redact::redact_url;
use crate::engine::ManifestPoller;
use crate::models::{
    CdnStats, DiagCategory, LatencyState, StreamEvent, StreamStatusKind, EVENT_CHANNEL_CAPACITY,
};
use crate::ui::app::SessionOpts;

/// Default scrape port (`--prometheus` without value).
pub const DEFAULT_METRICS_PORT: u16 = 9184;

const TTFB_BUCKETS: &[f64] = &[
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
];
const PART_BUCKETS: &[f64] = &[0.05, 0.1, 0.2, 0.5, 1.0, 2.0, 4.0];
const DRM_BUCKETS: &[f64] = &[0.05, 0.1, 0.25, 0.5, 1.0, 2.0, 5.0];

#[derive(Debug, Clone, Default)]
pub struct Hist {
    /// Counts per finite bucket + one for +Inf.
    buckets: Vec<u64>,
    sum: f64,
    count: u64,
}

impl Hist {
    fn with_bucket_count(n: usize) -> Self {
        Self {
            buckets: vec![0; n + 1],
            sum: 0.0,
            count: 0,
        }
    }

    fn observe(&mut self, bounds: &[f64], value: f64) {
        if !value.is_finite() || value < 0.0 {
            return;
        }
        self.sum += value;
        self.count = self.count.saturating_add(1);
        let mut placed = false;
        for (i, le) in bounds.iter().enumerate() {
            if value <= *le {
                self.buckets[i] = self.buckets[i].saturating_add(1);
                placed = true;
                break;
            }
        }
        if !placed {
            let last = self.buckets.len() - 1;
            self.buckets[last] = self.buckets[last].saturating_add(1);
        }
    }

    fn render(&self, name: &str, help: &str, labels: &str, bounds: &[f64]) -> String {
        let mut out = format!("# HELP {name} {help}\n# TYPE {name} histogram\n");
        let mut cumulative = 0u64;
        for (i, le) in bounds.iter().enumerate() {
            cumulative = cumulative.saturating_add(self.buckets.get(i).copied().unwrap_or(0));
            let _ = writeln!(out, "{name}_bucket{{{labels},le=\"{le}\"}} {cumulative}");
        }
        cumulative = cumulative.saturating_add(self.buckets.last().copied().unwrap_or(0));
        let _ = writeln!(out, "{name}_bucket{{{labels},le=\"+Inf\"}} {cumulative}");
        let _ = writeln!(out, "{name}_sum{{{labels}}} {:.6}", self.sum);
        let _ = writeln!(out, "{name}_count{{{labels}}} {}", self.count);
        out
    }
}

/// Shared metric state updated by the poller and scraped by `/metrics`.
#[derive(Debug, Clone)]
pub struct MetricsSnapshot {
    pub url: String,
    pub health_score: u8,
    pub segment_ttfb_secs: f64,
    pub segment_dl_duration_ratio: f64,
    pub latency_secs: f64,
    pub bitstream_fps: f64,
    pub cdn_hits: u64,
    pub cdn_misses: u64,
    pub cdn_provider: String,
    pub virtual_buffer_secs: f64,
    pub rebuffer_probability_pct: f64,
    pub stall_risk_index: f64,
    pub g2g_total_ms: f64,
    pub ad_active: f64,
    pub origin_stalls_total: u64,
    pub http_errors: HashMap<String, u64>,
    pub ll_hls_enabled: f64,
    pub codec_mismatch_total: u64,
    pub tr101290_p1_total: u64,
    pub tr101290_p2_total: u64,
    pub ad_mismatch_total: u64,
    pub inband_emsg_total: u64,
    pub clearkey_decrypt_ok: f64,
    pub stream_errors: HashMap<String, u64>,
    pub part_dl_duration_ratio: f64,
    pub dns_doh_duration_secs: f64,
    pub http_version: String,
    pub quic_handshake_secs: f64,
    pub quic_stream_resets_total: u64,
    pub segment_ttfb_hist: Hist,
    pub llhls_part_hist: Hist,
    pub drm_license_hist: Hist,
    last_drm_ttfb_ms: Option<u64>,
}

impl Default for MetricsSnapshot {
    fn default() -> Self {
        Self {
            url: String::new(),
            health_score: 0,
            segment_ttfb_secs: 0.0,
            segment_dl_duration_ratio: 0.0,
            latency_secs: 0.0,
            bitstream_fps: 0.0,
            cdn_hits: 0,
            cdn_misses: 0,
            cdn_provider: String::new(),
            virtual_buffer_secs: 0.0,
            rebuffer_probability_pct: 0.0,
            stall_risk_index: 0.0,
            g2g_total_ms: 0.0,
            ad_active: 0.0,
            origin_stalls_total: 0,
            http_errors: HashMap::new(),
            ll_hls_enabled: 0.0,
            codec_mismatch_total: 0,
            tr101290_p1_total: 0,
            tr101290_p2_total: 0,
            ad_mismatch_total: 0,
            inband_emsg_total: 0,
            clearkey_decrypt_ok: 0.0,
            stream_errors: HashMap::new(),
            part_dl_duration_ratio: 0.0,
            dns_doh_duration_secs: 0.0,
            http_version: "h1.1".into(),
            quic_handshake_secs: 0.0,
            quic_stream_resets_total: 0,
            segment_ttfb_hist: Hist::with_bucket_count(TTFB_BUCKETS.len()),
            llhls_part_hist: Hist::with_bucket_count(PART_BUCKETS.len()),
            drm_license_hist: Hist::with_bucket_count(DRM_BUCKETS.len()),
            last_drm_ttfb_ms: None,
        }
    }
}

#[allow(clippy::too_many_lines)] // one match arm per StreamEvent variant
pub fn update_metrics(snap: &mut MetricsSnapshot, event: &StreamEvent) {
    match event {
        StreamEvent::Health(h) => snap.health_score = h.score,
        StreamEvent::Segment(s) => {
            snap.segment_ttfb_secs = s.ttfb_ms as f64 / 1000.0;
            snap.segment_ttfb_hist
                .observe(TTFB_BUCKETS, snap.segment_ttfb_secs);
            if let Some(ratio) = s.dl_to_dur_ratio {
                snap.segment_dl_duration_ratio = f64::from(ratio);
            }
            if let Some(net) = &s.network {
                if let Some(ms) = net.doh_ms {
                    snap.dns_doh_duration_secs = ms as f64 / 1000.0;
                }
                if let Some(ver) = net.http_version {
                    snap.http_version = ver.as_metric_label().to_string();
                }
                if let Some(quic) = &net.quic {
                    if let Some(ms) = quic.handshake_ms {
                        snap.quic_handshake_secs = ms as f64 / 1000.0;
                    }
                    if let Some(resets) = quic.stream_resets {
                        snap.quic_stream_resets_total = resets;
                    }
                }
            }
            if let Some(ms) = s.latency_ms {
                snap.latency_secs = ms as f64 / 1000.0;
            }
            if let Some(wire) = &s.wire {
                if let Some(fps) = wire.frame_rate {
                    if fps > 0.0 {
                        snap.bitstream_fps = fps;
                    }
                }
            }
        }
        StreamEvent::LlHlsPart(p) => {
            if let Some(ratio) = p.part_dl_duration_ratio {
                snap.part_dl_duration_ratio = f64::from(ratio);
            }
        }
        StreamEvent::Variants(variants) => {
            if let Some(fps) = variants
                .iter()
                .find(|v| v.selected)
                .or_else(|| variants.first())
                .and_then(|v| v.frame_rate)
            {
                if fps > 0.0 {
                    snap.bitstream_fps = fps;
                }
            }
            for v in variants {
                if v.mismatch.is_some() {
                    snap.codec_mismatch_total = snap.codec_mismatch_total.saturating_add(1);
                }
            }
        }
        StreamEvent::Latency(l) => match l {
            LatencyState::Measured(ms) | LatencyState::Estimated(ms) => {
                snap.latency_secs = *ms as f64 / 1000.0;
            }
            LatencyState::Unknown => {}
        },
        StreamEvent::CdnStats(c) => apply_cdn(snap, c),
        StreamEvent::Buffer(b) => {
            snap.virtual_buffer_secs = b.buffer_secs;
            snap.rebuffer_probability_pct = f64::from(b.rebuffer_probability_pct);
            snap.stall_risk_index = f64::from(b.stall_risk_index);
        }
        StreamEvent::G2g(g) => {
            if let Some(ms) = g.g2g_total_ms {
                snap.g2g_total_ms = ms as f64;
            }
        }
        StreamEvent::AdBreak(ad) => snap.ad_active = if ad.active { 1.0 } else { 0.0 },
        StreamEvent::AdMarkerMismatch(_) => {
            snap.ad_mismatch_total = snap.ad_mismatch_total.saturating_add(1);
        }
        StreamEvent::InbandAdEvent(_) => {
            snap.inband_emsg_total = snap.inband_emsg_total.saturating_add(1);
        }
        StreamEvent::PlaylistMeta(m) => {
            snap.ll_hls_enabled = if m.ll_hls.is_ll_hls { 1.0 } else { 0.0 };
            if let Some(part) = m.ll_hls.last_part_duration_secs {
                snap.llhls_part_hist.observe(PART_BUCKETS, part);
            }
            if let Some(ms) = m.drm.license_ttfb_ms {
                if snap.last_drm_ttfb_ms != Some(ms) {
                    snap.drm_license_hist
                        .observe(DRM_BUCKETS, ms as f64 / 1000.0);
                    snap.last_drm_ttfb_ms = Some(ms);
                }
            }
        }
        StreamEvent::Finding(f) => {
            if f.category == DiagCategory::Stalling {
                snap.origin_stalls_total = snap.origin_stalls_total.saturating_add(1);
            }
            if let Some(reason) = &f.reason {
                *snap.stream_errors.entry(reason.clone()).or_insert(0) = snap
                    .stream_errors
                    .get(reason)
                    .copied()
                    .unwrap_or(0)
                    .saturating_add(1);
            } else if let Some(code) =
                crate::models::DiagnosticReasonCode::from_tr101290_rule(&f.rule)
            {
                let key = code.as_str().to_string();
                *snap.stream_errors.entry(key.clone()).or_insert(0) = snap
                    .stream_errors
                    .get(&key)
                    .copied()
                    .unwrap_or(0)
                    .saturating_add(1);
            }
        }
        StreamEvent::Log { message, .. } if message.contains("[MISMATCH]") => {
            snap.codec_mismatch_total = snap.codec_mismatch_total.saturating_add(1);
        }
        StreamEvent::Tr101290(r) => {
            snap.tr101290_p1_total = u64::from(r.p1_violations);
            snap.tr101290_p2_total = u64::from(r.p2_violations);
        }
        StreamEvent::Transport(t) => {
            if let Some(ver) = t.http_version {
                snap.http_version = ver.as_metric_label().to_string();
            }
            if let Some(quic) = &t.quic {
                if let Some(ms) = quic.handshake_ms {
                    snap.quic_handshake_secs = ms as f64 / 1000.0;
                }
                if let Some(resets) = quic.stream_resets {
                    snap.quic_stream_resets_total = resets;
                }
            }
        }
        StreamEvent::Error(msg) => {
            if let Some(code) = parse_http_status(msg) {
                *snap.http_errors.entry(code.to_string()).or_insert(0) = snap
                    .http_errors
                    .get(&code.to_string())
                    .copied()
                    .unwrap_or(0)
                    .saturating_add(1);
            }
        }
        StreamEvent::Status(s) if matches!(s.kind, StreamStatusKind::Error) => {
            if let Some(code) = parse_http_status(&s.message) {
                let key = code.to_string();
                *snap.http_errors.entry(key.clone()).or_insert(0) = snap
                    .http_errors
                    .get(&key)
                    .copied()
                    .unwrap_or(0)
                    .saturating_add(1);
            }
        }
        _ => {}
    }
}

fn parse_http_status(msg: &str) -> Option<u16> {
    for token in msg.split(|c: char| !c.is_ascii_digit()) {
        if token.len() == 3 {
            if let Ok(code) = token.parse::<u16>() {
                if (400..600).contains(&code) {
                    return Some(code);
                }
            }
        }
    }
    if let Some(idx) = msg.find("HTTP ") {
        let rest = &msg[idx + 5..];
        let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
        if let Ok(code) = digits.parse::<u16>() {
            if (400..600).contains(&code) {
                return Some(code);
            }
        }
    }
    None
}

fn apply_cdn(snap: &mut MetricsSnapshot, cdn: &CdnStats) {
    snap.cdn_hits = cdn.hits;
    snap.cdn_misses = cdn.misses;
    if let Some(last) = &cdn.last {
        snap.cdn_provider = last.provider.clone().unwrap_or_else(|| "unknown".into());
    }
}

fn label_escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

pub fn sanitize_stream_id_label(id: &str) -> String {
    let mut out = String::with_capacity(id.len());
    for c in id.chars() {
        if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
            out.push(c);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        "stream".into()
    } else {
        out
    }
}

pub fn render_openmetrics(snap: &MetricsSnapshot) -> String {
    render_openmetrics_for_stream(snap, None)
}

#[allow(clippy::too_many_lines)] // one block per exported metric family
pub fn render_openmetrics_for_stream(snap: &MetricsSnapshot, stream_id: Option<&str>) -> String {
    let url = label_escape(&redact_url(&snap.url));
    let cdn = label_escape(&snap.cdn_provider);
    let labels = stream_id.map_or_else(
        || format!("url=\"{url}\""),
        |id| {
            format!(
                "url=\"{url}\",stream_id=\"{}\"",
                label_escape(&sanitize_stream_id_label(id))
            )
        },
    );
    let mut out = format!(
        r#"# HELP streamtop_stream_health_score Stream Health Index (SHI) 0-100
# TYPE streamtop_stream_health_score gauge
streamtop_stream_health_score{{{labels}}} {health}
# HELP streamtop_segment_dl_duration_ratio Download time divided by segment media duration (RTF)
# TYPE streamtop_segment_dl_duration_ratio gauge
streamtop_segment_dl_duration_ratio{{{labels}}} {dl_ratio:.4}
# HELP streamtop_part_dl_duration_ratio LL-HLS part transfer duration divided by part target duration
# TYPE streamtop_part_dl_duration_ratio gauge
streamtop_part_dl_duration_ratio{{{labels}}} {part_ratio:.4}
# HELP streamtop_dns_doh_duration_seconds DNS-over-HTTPS JSON lookup latency
# TYPE streamtop_dns_doh_duration_seconds gauge
streamtop_dns_doh_duration_seconds{{{labels}}} {doh_secs:.6}
# HELP streamtop_latency_seconds Live-edge latency (PDT or estimated)
# TYPE streamtop_latency_seconds gauge
streamtop_latency_seconds{{{labels}}} {latency:.6}
# HELP streamtop_bitstream_fps Declared or wire-probed video frame rate
# TYPE streamtop_bitstream_fps gauge
streamtop_bitstream_fps{{{labels}}} {fps:.3}
# HELP streamtop_cdn_cache_hits_total CDN edge cache hits
# TYPE streamtop_cdn_cache_hits_total counter
streamtop_cdn_cache_hits_total{{{labels},cdn="{cdn}"}} {hits}
# HELP streamtop_cdn_cache_misses_total CDN edge cache misses
# TYPE streamtop_cdn_cache_misses_total counter
streamtop_cdn_cache_misses_total{{{labels},cdn="{cdn}"}} {misses}
# HELP streamtop_virtual_buffer_seconds Simulated player buffer depth
# TYPE streamtop_virtual_buffer_seconds gauge
streamtop_virtual_buffer_seconds{{{labels}}} {vbuf:.3}
# HELP streamtop_rebuffer_probability_pct Virtual player rebuffer probability
# TYPE streamtop_rebuffer_probability_pct gauge
streamtop_rebuffer_probability_pct{{{labels}}} {rebuf:.0}
# HELP streamtop_stall_risk_index Composite stall + rebuffer risk index
# TYPE streamtop_stall_risk_index gauge
streamtop_stall_risk_index{{{labels}}} {stall_idx:.0}
# HELP streamtop_g2g_total_ms Glass-to-glass latency milliseconds
# TYPE streamtop_g2g_total_ms gauge
streamtop_g2g_total_ms{{{labels}}} {g2g:.0}
# HELP streamtop_ad_active DAI ad break active (1=yes, 0=no)
# TYPE streamtop_ad_active gauge
streamtop_ad_active{{{labels}}} {ad:.0}
# HELP streamtop_origin_stalls_total Origin stalling alarms
# TYPE streamtop_origin_stalls_total counter
streamtop_origin_stalls_total{{{labels}}} {stalls}
# HELP streamtop_ll_hls_enabled LL-HLS detected on playlist (1=yes, 0=no)
# TYPE streamtop_ll_hls_enabled gauge
streamtop_ll_hls_enabled{{{labels}}} {ll:.0}
# HELP streamtop_codec_mismatch_total Manifest vs wire codec/resolution/FPS mismatches
# TYPE streamtop_codec_mismatch_total counter
streamtop_codec_mismatch_total{{{labels}}} {mismatch}
# HELP streamtop_tr101290_p1_violations_total TR 101 290 Priority 1 violations
# TYPE streamtop_tr101290_p1_violations_total counter
streamtop_tr101290_p1_violations_total{{{labels}}} {tr101290_p1}
# HELP streamtop_tr101290_p2_violations_total TR 101 290 Priority 2 violations
# TYPE streamtop_tr101290_p2_violations_total counter
streamtop_tr101290_p2_violations_total{{{labels}}} {tr101290_p2}
# HELP streamtop_ad_mismatch_total Manifest vs wire ad marker mismatches
# TYPE streamtop_ad_mismatch_total counter
streamtop_ad_mismatch_total{{{labels}}} {ad_mismatch}
# HELP streamtop_inband_emsg_total Inband DASH emsg SCTE events
# TYPE streamtop_inband_emsg_total counter
streamtop_inband_emsg_total{{{labels}}} {inband_emsg}
# HELP streamtop_clearkey_decrypt_ok Staging ClearKey cenc subsample decrypt (1=ok)
# TYPE streamtop_clearkey_decrypt_ok gauge
streamtop_clearkey_decrypt_ok{{{labels}}} {clearkey_ok:.0}
# HELP streamtop_channel_dropped_total Events dropped from bounded poller channels
# TYPE streamtop_channel_dropped_total counter
streamtop_channel_dropped_total{{{labels}}} {drops}
# HELP streamtop_http_errors_total HTTP 4xx/5xx responses
# TYPE streamtop_http_errors_total counter
"#,
        health = snap.health_score,
        dl_ratio = snap.segment_dl_duration_ratio,
        part_ratio = snap.part_dl_duration_ratio,
        doh_secs = snap.dns_doh_duration_secs,
        latency = snap.latency_secs,
        fps = snap.bitstream_fps,
        hits = snap.cdn_hits,
        misses = snap.cdn_misses,
        vbuf = snap.virtual_buffer_secs,
        rebuf = snap.rebuffer_probability_pct,
        stall_idx = snap.stall_risk_index,
        g2g = snap.g2g_total_ms,
        ad = snap.ad_active,
        stalls = snap.origin_stalls_total,
        ll = snap.ll_hls_enabled,
        mismatch = snap.codec_mismatch_total,
        tr101290_p1 = snap.tr101290_p1_total,
        tr101290_p2 = snap.tr101290_p2_total,
        ad_mismatch = snap.ad_mismatch_total,
        inband_emsg = snap.inband_emsg_total,
        clearkey_ok = snap.clearkey_decrypt_ok,
        drops = channel_dropped_total(),
    );

    if snap.http_errors.is_empty() {
        let _ = writeln!(
            out,
            "streamtop_http_errors_total{{{labels},status=\"none\"}} 0"
        );
    } else {
        let mut keys: Vec<_> = snap.http_errors.keys().cloned().collect();
        keys.sort();
        for status in keys {
            let n = snap.http_errors[&status];
            let _ = writeln!(
                out,
                "streamtop_http_errors_total{{{labels},status=\"{status}\"}} {n}"
            );
        }
    }

    if snap.stream_errors.is_empty() {
        let _ = writeln!(
            out,
            "streamtop_stream_errors_total{{{labels},reason=\"none\"}} 0"
        );
    } else {
        let mut keys: Vec<_> = snap.stream_errors.keys().cloned().collect();
        keys.sort();
        for reason in keys {
            let n = snap.stream_errors[&reason];
            let reason = label_escape(&reason);
            let _ = writeln!(
                out,
                "streamtop_stream_errors_total{{{labels},reason=\"{reason}\"}} {n}"
            );
        }
    }

    out.push_str(&snap.segment_ttfb_hist.render(
        "streamtop_segment_ttfb_seconds",
        "Segment time-to-first-byte",
        &labels,
        TTFB_BUCKETS,
    ));
    out.push_str(&snap.llhls_part_hist.render(
        "streamtop_llhls_part_duration_seconds",
        "LL-HLS part duration",
        &labels,
        PART_BUCKETS,
    ));
    out.push_str(&snap.drm_license_hist.render(
        "streamtop_drm_license_ttfb_seconds",
        "DRM license / key URI TTFB",
        &labels,
        DRM_BUCKETS,
    ));
    let _ = writeln!(
        out,
        "# HELP streamtop_http_version Negotiated HTTP version (ALPN)\n# TYPE streamtop_http_version gauge"
    );
    for ver in ["h1.1", "h2", "h3"] {
        let active = if snap.http_version == ver { 1.0 } else { 0.0 };
        let _ = writeln!(
            out,
            "streamtop_http_version{{{labels},version=\"{ver}\"}} {active:.0}"
        );
    }
    let _ = writeln!(
        out,
        "# HELP streamtop_quic_handshake_seconds QUIC handshake duration\n# TYPE streamtop_quic_handshake_seconds gauge\nstreamtop_quic_handshake_seconds{{{labels}}} {:.6}",
        snap.quic_handshake_secs
    );
    let _ = writeln!(
        out,
        "# HELP streamtop_quic_stream_resets_total QUIC stream reset events\n# TYPE streamtop_quic_stream_resets_total counter\nstreamtop_quic_stream_resets_total{{{labels}}} {}",
        snap.quic_stream_resets_total
    );
    out
}

#[derive(Debug, Clone)]
pub struct MetricsAuth {
    pub token: Option<String>,
}

/// Validate `Authorization: Bearer <token>` using constant-time comparison.
/// Scheme matching is case-insensitive (`Bearer` / `bearer` / `BEARER`).
pub fn authorize_metrics_bearer(headers: &HeaderMap, expected: &str) -> bool {
    let Some(value) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    else {
        return false;
    };
    let value = value.trim();
    let Some((scheme, token)) = value.split_once(char::is_whitespace) else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("bearer") {
        return false;
    }
    let token = token.trim();
    if token.is_empty() || expected.is_empty() || token.len() != expected.len() {
        return false;
    }
    token.as_bytes().ct_eq(expected.as_bytes()).into()
}

/// Non-loopback binds must use a non-empty `--metrics-token` (or `STREAMTOP_METRICS_TOKEN`).
pub fn require_metrics_token_for_bind(bind: IpAddr, token: Option<&str>) -> Result<()> {
    if bind.is_loopback() {
        return Ok(());
    }
    if token.is_some_and(|t| !t.trim().is_empty()) {
        Ok(())
    } else {
        Err(color_eyre::eyre::eyre!(
            "--metrics-bind {bind} is not loopback; set a non-empty --metrics-token \
             (or STREAMTOP_METRICS_TOKEN) so /metrics is not publicly scrapable"
        ))
    }
}

/// Normalize metrics token: empty / whitespace-only → `None`.
pub fn normalize_metrics_token(token: Option<String>) -> Option<String> {
    token.and_then(|t| {
        let t = t.trim().to_string();
        if t.is_empty() {
            None
        } else {
            Some(t)
        }
    })
}

async fn metrics_handler(
    axum::extract::State(state): axum::extract::State<Arc<RwLock<MetricsSnapshot>>>,
    axum::Extension(auth): axum::Extension<MetricsAuth>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Some(expected) = &auth.token {
        if !authorize_metrics_bearer(&headers, expected) {
            return (
                StatusCode::UNAUTHORIZED,
                [("content-type", "text/plain; charset=utf-8")],
                "unauthorized\n".to_string(),
            );
        }
    }
    let snap = state
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    (
        StatusCode::OK,
        [("content-type", "text/plain; version=0.0.4; charset=utf-8")],
        render_openmetrics(&snap),
    )
}

/// Run headless mode with a Prometheus `/metrics` endpoint (no TUI).
pub async fn run_prometheus(
    url: String,
    session: SessionOpts,
    port: u16,
    bind: IpAddr,
    metrics_token: Option<String>,
) -> Result<ExitCode> {
    let metrics = Arc::new(RwLock::new(MetricsSnapshot {
        url: url.clone(),
        ..Default::default()
    }));

    let (tx, mut rx) = mpsc::channel(EVENT_CHANNEL_CAPACITY);
    tokio::spawn(async move { while rx.recv().await.is_some() {} });
    let mut poller = ManifestPoller::new(
        url.as_str(),
        &session.headers,
        session.user_agent.as_deref(),
        session.interval_ms,
        session.probe_headers,
        session.probe_drm,
        tx,
    )?
    .with_metrics(Arc::clone(&metrics))
    .with_diagnostics(&crate::engine::poller::DiagnosticOpts {
        tr101290: session.tr101290,
        probe_sei: session.probe_sei,
    });
    poller = crate::engine::session_poller::apply_session_doh(poller, &session)?;
    if let Some(hook_url) = session.webhook_url.clone() {
        let alerts = crate::engine::webhook::AlertKind::parse_list(&session.alert_on)?;
        let (hook_tx, hook_rx) = mpsc::channel(EVENT_CHANNEL_CAPACITY);
        poller = poller.with_webhook_tx(hook_tx);
        crate::engine::webhook::spawn_webhook_listener(
            crate::engine::webhook::WebhookConfig {
                url: hook_url,
                alerts,
                allow_insecure: session.allow_insecure_webhooks,
            },
            hook_rx,
            url,
        );
    }

    tokio::spawn(async move {
        poller.run().await;
    });

    let state = Arc::clone(&metrics);
    let app = Router::new()
        .route("/metrics", get(metrics_handler))
        .layer(axum::Extension(MetricsAuth {
            token: metrics_token,
        }))
        .with_state(state);

    let addr = SocketAddr::from((bind, port));
    let listener = tokio::net::TcpListener::bind(addr).await?;
    eprintln!("streamtop metrics listening on http://{addr}/metrics");

    axum::serve(listener, app).await?;
    Ok(ExitCode::SUCCESS)
}

/// Default bind for metrics: loopback only.
pub const fn default_metrics_bind() -> IpAddr {
    IpAddr::V4(Ipv4Addr::LOCALHOST)
}

#[cfg(test)]
mod tests {
    #[test]
    fn stall_finding_and_its_log_mirror_count_once() {
        use crate::models::{DiagCategory, DiagSeverity, DiagnosticFinding, LogLevel};
        let mut snap = MetricsSnapshot::default();
        let f = DiagnosticFinding {
            category: DiagCategory::Stalling,
            severity: DiagSeverity::Warn,
            rule: "ORIGIN_STALL".into(),
            message: "no new segment".into(),
            reason: None,
        };
        update_metrics(
            &mut snap,
            &StreamEvent::Log {
                level: LogLevel::Warn,
                category: DiagCategory::Stalling,
                message: "no new segment".into(),
            },
        );
        update_metrics(&mut snap, &StreamEvent::Finding(f));
        assert_eq!(snap.origin_stalls_total, 1);
    }

    use super::*;

    #[test]
    fn openmetrics_contains_required_series() {
        let mut http_errors = HashMap::new();
        http_errors.insert("403".into(), 2);
        let mut snap = MetricsSnapshot {
            url: "https://ex.com/live.m3u8?token=secret".into(),
            health_score: 92,
            segment_ttfb_secs: 0.045,
            latency_secs: 12.0,
            bitstream_fps: 25.0,
            cdn_hits: 10,
            cdn_misses: 2,
            cdn_provider: "Akamai".into(),
            virtual_buffer_secs: 8.5,
            ad_active: 0.0,
            origin_stalls_total: 1,
            http_errors,
            ll_hls_enabled: 1.0,
            codec_mismatch_total: 3,
            ..Default::default()
        };
        snap.segment_ttfb_hist.observe(TTFB_BUCKETS, 0.045);
        snap.llhls_part_hist.observe(PART_BUCKETS, 0.2);
        snap.drm_license_hist.observe(DRM_BUCKETS, 0.12);
        let out = render_openmetrics(&snap);
        assert!(out.contains("streamtop_stream_health_score"));
        assert!(out.contains("streamtop_bitstream_fps"));
        assert!(out.contains("streamtop_latency_seconds"));
        assert!(out.contains("streamtop_origin_stalls_total"));
        assert!(out.contains("streamtop_http_errors_total"));
        assert!(out.contains("streamtop_ll_hls_enabled"));
        assert!(out.contains("streamtop_segment_ttfb_seconds_bucket"));
        assert!(out.contains("streamtop_segment_dl_duration_ratio"));
        assert!(out.contains("streamtop_llhls_part_duration_seconds_bucket"));
        assert!(out.contains("streamtop_drm_license_ttfb_seconds_bucket"));
        assert!(out.contains("streamtop_codec_mismatch_total"));
        assert!(out.contains("streamtop_channel_dropped_total"));
        assert!(out.contains("streamtop_http_version"));
        assert!(out.contains("streamtop_quic_handshake_seconds"));
        assert!(out.contains("streamtop_quic_stream_resets_total"));
        assert!(out.contains("status=\"403\""));
        assert!(!out.contains("token=secret"));
        assert!(
            out.contains("[REDACTED]")
                || out.contains("token=%5BREDACTED%5D")
                || out.contains("token=[REDACTED]")
        );
    }

    #[test]
    fn segment_dl_duration_ratio_from_segment_event() {
        let mut snap = MetricsSnapshot::default();
        let seg = crate::models::SegmentMetrics {
            media_sequence: 1,
            duration_secs: 2.0,
            size_bytes: 1000,
            transferred_bytes: 1000,
            ttfb_ms: 40,
            download_ms: 360,
            dl_to_dur_ratio: Some(0.18),
            download_kbps: Some(500),
            latency_ms: None,
            uri: String::new(),
            cdn: crate::models::CdnEdgeInfo::default(),
            probed: false,
            container: crate::models::ContainerKind::Ts,
            http_status: 200,
            network: None,
            wire: None,
        };
        update_metrics(&mut snap, &StreamEvent::Segment(seg));
        assert!((snap.segment_dl_duration_ratio - 0.18).abs() < 0.001);
    }

    #[test]
    fn bearer_auth_accepts_valid_token() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            "Bearer secret-token".parse().unwrap(),
        );
        assert!(authorize_metrics_bearer(&headers, "secret-token"));
    }

    #[test]
    fn bearer_auth_rejects_missing_header() {
        let headers = HeaderMap::new();
        assert!(!authorize_metrics_bearer(&headers, "secret-token"));
    }

    #[test]
    fn bearer_auth_rejects_malformed_header() {
        let mut headers = HeaderMap::new();
        headers.insert(header::AUTHORIZATION, "secret-token".parse().unwrap());
        assert!(!authorize_metrics_bearer(&headers, "secret-token"));
    }

    #[test]
    fn bearer_auth_rejects_wrong_token() {
        let mut headers = HeaderMap::new();
        headers.insert(header::AUTHORIZATION, "Bearer other".parse().unwrap());
        assert!(!authorize_metrics_bearer(&headers, "secret-token"));
    }

    #[test]
    fn bearer_auth_accepts_case_insensitive_scheme() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            "bearer secret-token".parse().unwrap(),
        );
        assert!(authorize_metrics_bearer(&headers, "secret-token"));
    }

    #[test]
    fn non_loopback_bind_requires_token() {
        assert!(require_metrics_token_for_bind(IpAddr::V4(Ipv4Addr::UNSPECIFIED), None).is_err());
        assert!(
            require_metrics_token_for_bind(IpAddr::V4(Ipv4Addr::UNSPECIFIED), Some("  ")).is_err()
        );
        assert!(
            require_metrics_token_for_bind(IpAddr::V4(Ipv4Addr::UNSPECIFIED), Some("secret"))
                .is_ok()
        );
        assert!(require_metrics_token_for_bind(IpAddr::V4(Ipv4Addr::LOCALHOST), None).is_ok());
    }
}
