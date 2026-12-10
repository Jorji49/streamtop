//! Headless summary: poll briefly, print PASS/FAIL, set exit code.

use std::process::ExitCode;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use color_eyre::eyre::Result;
use crossterm::style::Color;
use serde::Serialize;
use tokio::sync::mpsc;
use tokio::time::{timeout, Instant};

use crate::engine::channel_stats::channel_dropped_total;
use crate::engine::metrics::MetricsSnapshot;
use crate::engine::outage::{OutageEpisode, OutageHistory};
use crate::engine::poller::DiagnosticOpts;
use crate::engine::redact::redact_url;
use crate::engine::ManifestPoller;
use crate::models::{
    CdnStats, DiagCategory, DiagSeverity, HealthReport, LatencyState, SeiProbeResult, StreamEvent,
    StreamStatus, StreamStatusKind, Tr101290Report, EVENT_CHANNEL_CAPACITY,
};
use crate::ui::app::SessionOpts;

/// Stable machine-readable schema id for `--summary --summary-format json`.
pub const SUMMARY_SCHEMA: &str = "streamtop.summary.v1";
pub const SUMMARY_SCHEMA_VERSION: u32 = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SummaryFormat {
    Text,
    Json,
    Sarif,
}

/// Documented stable JSON shape for CI gates (`schemas/summary.v1.json`).
#[derive(Debug, Serialize)]
pub struct SummaryJson {
    pub schema: &'static str,
    pub schema_version: u32,
    pub verdict: &'static str,
    pub ok: bool,
    pub health_score: u8,
    pub health_label: String,
    pub status: &'static str,
    pub latency: String,
    pub cdn: String,
    pub ttfb_ms: Option<u64>,
    pub last_http_status: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dl_to_dur_ratio: Option<f32>,
    pub origin_stalls: u32,
    /// Session-local episodes, oldest to newest. Active episodes have no recovery time.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub outages: Vec<OutageEpisode>,
    /// The health score measures delivery, not decoded audio or video.
    pub health_scope: &'static str,
    pub critical_rfc_errors: u32,
    pub url: String,
    pub errors: u32,
    pub saw_segment: bool,
    pub dropped_events: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub g2g_total_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub virtual_buffer_secs: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rebuffer_probability_pct: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subtitle_drift_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pssh_systems: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tr101290: Option<Tr101290Report>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sei_metadata: Option<SeiProbeResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spec_violations: Option<Vec<crate::models::SpecViolation>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doh_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub part_dl_duration_ratio: Option<f32>,
    /// Most recent fetch or parse error, with secrets redacted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

#[allow(clippy::too_many_arguments)] // each argument is one section of the summary JSON
pub fn build_summary_json(
    url: &str,
    ok: bool,
    health: &HealthReport,
    status_label: &'static str,
    latency: &LatencyState,
    cdn_badge: String,
    last_ttfb: Option<u64>,
    last_http_status: Option<u16>,
    dl_to_dur_ratio: Option<f32>,
    origin_stalls: u32,
    critical_rfc_errors: u32,
    errors: u32,
    saw_segment: bool,
    dropped_events: u64,
    g2g_total_ms: Option<i64>,
    virtual_buffer_secs: Option<f64>,
    rebuffer_probability_pct: Option<u8>,
    subtitle_drift_ms: Option<i64>,
    pssh_systems: Option<Vec<String>>,
    tr101290: Option<Tr101290Report>,
    sei_metadata: Option<SeiProbeResult>,
    spec_violations: Option<Vec<crate::models::SpecViolation>>,
    doh_ms: Option<u64>,
    part_dl_duration_ratio: Option<f32>,
    last_error: Option<String>,
) -> SummaryJson {
    SummaryJson {
        schema: SUMMARY_SCHEMA,
        schema_version: SUMMARY_SCHEMA_VERSION,
        verdict: if ok { "PASS" } else { "FAIL" },
        ok,
        health_score: health.score,
        health_label: health.label.clone(),
        status: status_label,
        latency: latency.display(),
        cdn: cdn_badge,
        ttfb_ms: last_ttfb,
        last_http_status,
        dl_to_dur_ratio,
        origin_stalls,
        outages: Vec::new(),
        health_scope: "delivery",
        critical_rfc_errors,
        url: redact_url(url),
        errors,
        saw_segment,
        dropped_events,
        g2g_total_ms,
        virtual_buffer_secs,
        rebuffer_probability_pct,
        subtitle_drift_ms,
        pssh_systems,
        tr101290,
        sei_metadata,
        spec_violations,
        doh_ms,
        part_dl_duration_ratio,
        last_error: last_error.map(|e| crate::engine::redact::redact_text(&e)),
    }
}

/// Emit the standard JSON envelope even when input discovery itself fails.
pub fn print_input_failure_json(url: &str, error: &color_eyre::eyre::Report) -> Result<ExitCode> {
    let status = error
        .downcast_ref::<crate::engine::poller::ProbeHttpError>()
        .map(|e| e.0)
        .or_else(|| {
            error
                .downcast_ref::<reqwest::Error>()
                .and_then(reqwest::Error::status)
                .map(|c| c.as_u16())
        });
    let health = HealthReport {
        score: 0,
        label: "No data".into(),
        deductions: Vec::new(),
    };
    let payload = build_summary_json(
        url,
        false,
        &health,
        "ERROR",
        &LatencyState::Unknown,
        "UNKNOWN".into(),
        None,
        status,
        None,
        0,
        0,
        1,
        false,
        0,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        Some(format!("{error:#}")),
    );
    println!("{}", serde_json::to_string(&payload)?);
    Ok(ExitCode::from(1))
}

#[allow(clippy::too_many_lines)] // one headless run and its report
pub async fn run_summary(
    url: String,
    session: SessionOpts,
    timeout_secs: u64,
    format: SummaryFormat,
    github_summary: Option<&std::path::Path>,
) -> Result<ExitCode> {
    let otel = if let Some(ep) = &session.otel_endpoint {
        Some(crate::engine::otel::OtelExporter::new(
            ep,
            session.allow_insecure_otel,
        )?)
    } else {
        None
    };
    let metrics = Arc::new(RwLock::new({
        let mut snap = MetricsSnapshot::default();
        snap.url.clone_from(&url);
        snap
    }));
    let (tx, mut rx) = mpsc::channel(EVENT_CHANNEL_CAPACITY);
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
    .with_diagnostics(&DiagnosticOpts {
        tr101290: session.tr101290,
        probe_sei: session.probe_sei,
    });
    if let Some(exporter) = otel.clone() {
        poller = poller.with_otel(exporter);
    }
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
            url.clone(),
        );
    }
    let handle = tokio::spawn(async move {
        poller.run().await;
    });

    let mut health = HealthReport::perfect();
    let mut status = StreamStatus::live("probing…");
    let mut latency = LatencyState::Unknown;
    let mut cdn = CdnStats::default();
    let mut last_ttfb: Option<u64> = None;
    let mut last_http_status: Option<u16> = None;
    let mut last_dl_to_dur_ratio: Option<f32> = None;
    let mut errors = 0u32;
    let mut outages = OutageHistory::default();
    let mut saw_stall_signal = false;
    let mut critical_rfc_errors = 0u32;
    let mut saw_segment = false;
    let mut g2g_total_ms: Option<i64> = None;
    let mut virtual_buffer_secs: Option<f64> = None;
    let mut rebuffer_probability_pct: Option<u8> = None;
    let mut subtitle_drift_ms: Option<i64> = None;
    let mut pssh_systems: Option<Vec<String>> = None;
    let mut tr101290: Option<Tr101290Report> = None;
    let mut sei_metadata: Option<SeiProbeResult> = None;
    let mut spec_findings: Vec<crate::models::DiagnosticFinding> = Vec::new();
    let mut abr_health = crate::models::AbrHealth::default();
    let mut last_doh_ms: Option<u64> = None;
    let mut last_part_rtf: Option<f32> = None;
    let mut last_error: Option<String> = None;

    let deadline = Instant::now() + Duration::from_secs(timeout_secs.max(1));
    while Instant::now() < deadline {
        let left = deadline.saturating_duration_since(Instant::now());
        match timeout(left, rx.recv()).await {
            Ok(Some(ev)) => match ev {
                StreamEvent::Health(h) => health = h,
                StreamEvent::Status(s) => status = s,
                StreamEvent::Latency(l) => latency = l,
                StreamEvent::CdnStats(c) => cdn = c,
                StreamEvent::G2g(g) => g2g_total_ms = g.g2g_total_ms,
                StreamEvent::Buffer(b) => {
                    virtual_buffer_secs = Some(b.buffer_secs);
                    rebuffer_probability_pct = Some(b.rebuffer_probability_pct);
                }
                StreamEvent::PlaylistMeta(m) => {
                    if let Some(pssh) = &m.drm.pssh {
                        let systems: Vec<String> =
                            pssh.entries.iter().map(|e| e.drm_system.clone()).collect();
                        if !systems.is_empty() {
                            pssh_systems = Some(systems);
                        }
                    }
                }
                StreamEvent::Segment(s) => {
                    if matches!(s.http_status, 200 | 206) {
                        outages.observe_progress(
                            std::time::Instant::now(),
                            chrono::Utc::now().timestamp_millis(),
                        );
                    }
                    saw_segment = true;
                    last_ttfb = Some(s.ttfb_ms);
                    last_dl_to_dur_ratio = s.dl_to_dur_ratio;
                    if let Some(net) = &s.network {
                        last_doh_ms = net.doh_ms.or(last_doh_ms);
                    }
                    if s.http_status > 0 {
                        last_http_status = Some(s.http_status);
                    }
                }
                StreamEvent::LlHlsPart(p) => {
                    last_part_rtf = p.part_dl_duration_ratio;
                }
                StreamEvent::AbrHealth(a) => abr_health = a,
                StreamEvent::Tr101290(r) => tr101290 = Some(r),
                StreamEvent::SeiProbe(s) => sei_metadata = Some(s),
                StreamEvent::Finding(f) => {
                    let duplicate = spec_findings
                        .iter()
                        .any(|seen| seen.rule == f.rule && seen.message == f.message);
                    if !duplicate {
                        spec_findings.push(f.clone());
                    }
                    saw_stall_signal |= f.category == DiagCategory::Stalling;
                    if f.rule == "ORIGIN_STALL" {
                        outages.observe_stall(
                            std::time::Instant::now(),
                            chrono::Utc::now().timestamp_millis(),
                        );
                    }
                    if f.category == DiagCategory::Rfc && f.severity == DiagSeverity::Error {
                        critical_rfc_errors = critical_rfc_errors.saturating_add(1);
                    }
                }
                StreamEvent::RequestFailure {
                    message,
                    http_status,
                } => {
                    errors = errors.saturating_add(1);
                    last_http_status = http_status.or(last_http_status);
                    last_error = Some(message);
                }
                StreamEvent::Error(msg) => {
                    errors = errors.saturating_add(1);
                    last_error = Some(msg);
                }
                // Findings are also mirrored as Log lines; count them once,
                // from the Finding / Error events above.
                StreamEvent::Log {
                    category: DiagCategory::AvSync,
                    message,
                    ..
                } => {
                    if let Some(drift) = parse_subtitle_drift_ms(&message) {
                        subtitle_drift_ms = Some(drift);
                    }
                }
                _ => {}
            },
            Ok(None) | Err(_) => break,
        }
    }

    handle.abort();

    if let Some(exporter) = otel {
        let _ = exporter.flush_all().await;
    }

    let cdn_badge = cdn.last.as_ref().map_or_else(
        || "UNKNOWN".into(),
        super::super::models::stream::CdnEdgeInfo::badge,
    );
    let ttfb = last_ttfb.map_or_else(|| "-".into(), |ms| format!("{ms}ms"));

    let http_ok = matches!(last_http_status, Some(200 | 206));
    if !saw_segment {
        // Nothing was downloaded, so there is nothing to score.
        health = HealthReport {
            score: 0,
            label: "No data".into(),
            deductions: vec!["no media segment was fetched".into()],
        };
    }
    let origin_stalls = outages.total();
    let ok = matches!(status.kind, StreamStatusKind::Live | StreamStatusKind::Vod)
        && health.score >= 85
        && critical_rfc_errors == 0
        && !saw_stall_signal
        && http_ok
        && saw_segment;

    let status_label = if status.kind == StreamStatusKind::Live
        && (outages.is_active() || (!saw_segment && last_error.is_some()))
    {
        "DEGRADED"
    } else {
        status.kind.label()
    };

    let spec_violations = if spec_findings.is_empty() {
        None
    } else {
        Some(
            spec_findings
                .iter()
                .map(crate::models::SpecViolation::from_finding)
                .collect(),
        )
    };

    match format {
        SummaryFormat::Json => {
            let mut payload = build_summary_json(
                &url,
                ok,
                &health,
                status_label,
                &latency,
                cdn_badge,
                last_ttfb,
                last_http_status,
                last_dl_to_dur_ratio,
                origin_stalls,
                critical_rfc_errors,
                errors,
                saw_segment,
                channel_dropped_total(),
                g2g_total_ms,
                virtual_buffer_secs,
                rebuffer_probability_pct,
                subtitle_drift_ms,
                pssh_systems,
                tr101290.clone(),
                sei_metadata,
                spec_violations,
                last_doh_ms,
                last_part_rtf,
                last_error.clone(),
            );
            payload.outages = outages.snapshot(std::time::Instant::now());
            println!("{}", serde_json::to_string(&payload)?);
        }
        SummaryFormat::Text => {
            let verdict = if ok { "PASS" } else { "FAIL" };
            let color = if ok { Color::Green } else { Color::Red };
            crate::engine::term_color::print_colored(verdict, color);
            println!(
                "  delivery={:>3} ({})  status={}  latency={}  CDN={}  TTFB={}  HTTP={}  stalls={}  rfc_err={}  url={}",
                health.score,
                health.label,
                status_label,
                latency.display(),
                cdn_badge,
                ttfb,
                last_http_status.map_or_else(|| "-".into(), |c| c.to_string()),
                origin_stalls,
                critical_rfc_errors,
                redact_url(&url)
            );
            if !ok {
                if let Some(err) = &last_error {
                    println!("  last_error: {}", crate::engine::redact::redact_text(err));
                }
            }
        }
        SummaryFormat::Sarif => {
            let violations = spec_violations.unwrap_or_default();
            let json = crate::engine::sarif::render_sarif_json(&spec_findings, &violations)?;
            println!("{json}");
        }
    }

    let gh_input = crate::engine::github_summary::GithubSummaryInput {
        url: &url,
        health: &health,
        abr: &abr_health,
        budget: None,
        rtf: last_dl_to_dur_ratio,
        part_rtf: last_part_rtf,
        tr101290: tr101290.as_ref(),
        doh_ms: last_doh_ms,
    };
    crate::engine::github_summary::maybe_write_github_summary(&gh_input, github_summary)?;

    Ok(if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    })
}

pub fn parse_subtitle_drift_ms(message: &str) -> Option<i64> {
    let rest = message
        .strip_prefix("Subtitle drift ")
        .or_else(|| message.strip_prefix("Subtitle PTS drift "))?;
    let num: String = rest
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '-')
        .collect();
    num.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summary_json_schema_fields() {
        let health = HealthReport::perfect();
        let payload = build_summary_json(
            "https://ex/m.m3u8?token=secret",
            true,
            &health,
            "LIVE",
            &LatencyState::Measured(1200),
            "Cloudflare · HIT".into(),
            Some(80),
            Some(206),
            Some(0.18),
            0,
            0,
            0,
            true,
            0,
            Some(3200),
            Some(6.5),
            Some(12),
            None,
            Some(vec!["Widevine".into()]),
            None,
            None,
            None,
            None,
            None,
            None,
        );
        let v = serde_json::to_value(&payload).unwrap();
        assert_eq!(v["schema"], SUMMARY_SCHEMA);
        assert_eq!(v["schema_version"], SUMMARY_SCHEMA_VERSION);
        assert_eq!(v["verdict"], "PASS");
        assert_eq!(v["ok"], true);
        assert_eq!(v["saw_segment"], true);
        assert_eq!(v["dropped_events"], 0);
        assert!(v.get("health_score").is_some());
        assert!(!v["url"].as_str().unwrap().contains("secret"));
        assert!(v["url"].as_str().unwrap().contains("[REDACTED]"));
    }

    #[test]
    fn summary_json_matches_checked_in_schema_contract() {
        let schema: serde_json::Value =
            serde_json::from_str(include_str!("../../schemas/summary.v1.json")).unwrap();
        assert_eq!(schema["title"], SUMMARY_SCHEMA);
        assert_eq!(
            schema["properties"]["schema_version"]["const"],
            SUMMARY_SCHEMA_VERSION
        );

        let health = HealthReport::perfect();
        let payload = build_summary_json(
            "https://example.test/live.m3u8",
            true,
            &health,
            "LIVE",
            &LatencyState::Measured(1200),
            "MISS".into(),
            Some(80),
            Some(206),
            None,
            0,
            0,
            0,
            true,
            0,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            Some("HTTP 404 Not Found - https://example.test/v.m3u8?token=abc".into()),
        );
        let value = serde_json::to_value(payload).unwrap();
        assert!(!value["last_error"].as_str().unwrap().contains("abc"));
        let required = schema["required"].as_array().unwrap();
        for key in required {
            let key = key.as_str().unwrap();
            assert!(
                value.get(key).is_some(),
                "schema-required field missing: {key}"
            );
        }
        for key in value.as_object().unwrap().keys() {
            assert!(
                schema["properties"].get(key).is_some(),
                "serialized field missing from schema: {key}"
            );
        }
    }

    #[test]
    fn parse_subtitle_drift_from_log_line() {
        assert_eq!(
            parse_subtitle_drift_ms("Subtitle drift 420ms exceeds ±200ms threshold"),
            Some(420)
        );
        assert_eq!(
            parse_subtitle_drift_ms("Subtitle PTS drift -150ms exceeds ±200ms"),
            Some(-150)
        );
    }

    #[test]
    fn summary_uses_redact_helpers() {
        use crate::engine::redact::redact_text;
        assert!(redact_text("Cookie: a=b").contains("[REDACTED]"));
    }
}
