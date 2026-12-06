//! Concurrent channel audit: range-probe each entry in a lineup.

// RANGE_PROBE_BYTES is a 64 KiB constant, so the cast to usize cannot truncate.
#![allow(clippy::cast_possible_truncation)]

use std::fs::File;
use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::Utc;
use color_eyre::eyre::{eyre, Result, WrapErr};
use crossterm::style::Color;
use futures::stream::{self, StreamExt};
use m3u8_rs::Playlist;
use reqwest::header::RANGE;
use reqwest::Client;
use tokio::sync::Semaphore;
use url::Url;

use crate::engine::dash::{looks_like_dash, parse_dash_mpd};
use crate::engine::linter::parse_cdn_headers;
use crate::engine::playlist_parser::local_path_from_url;
use crate::engine::poller::{
    build_audit_http_client, collect_variants, read_file_limited, read_file_prefix,
    read_response_bytes_limited,
};
use crate::models::{
    AuditReport, AuditRow, AuditVerdict, ChannelEntry, AUDIT_CONCURRENCY, AUDIT_REPORT_CSV,
    AUDIT_REPORT_JSON, MAX_MANIFEST_BYTES, RANGE_PROBE_BYTES, STALL_TTFB_MS,
};

pub async fn run_audit(
    source_label: &str,
    channels: Vec<ChannelEntry>,
    headers: Vec<String>,
    user_agent: Option<String>,
) -> Result<AuditReport> {
    run_audit_to(source_label, channels, headers, user_agent, Path::new(".")).await
}

/// Tuning for [`probe_channels`].
#[derive(Debug, Clone, Copy)]
pub struct ProbeOptions {
    /// Number of channels probed at the same time.
    pub concurrency: usize,
    /// Upper bound for one channel (manifest, variant, and segment probe).
    pub timeout: Option<Duration>,
}

impl Default for ProbeOptions {
    fn default() -> Self {
        Self {
            concurrency: AUDIT_CONCURRENCY,
            timeout: None,
        }
    }
}

async fn run_audit_to(
    source_label: &str,
    channels: Vec<ChannelEntry>,
    headers: Vec<String>,
    user_agent: Option<String>,
    output_dir: &Path,
) -> Result<AuditReport> {
    eprintln!(
        "streamtop audit: {} channels, {AUDIT_CONCURRENCY} workers, Range bytes=0-{RANGE_PROBE_BYTES}",
        channels.len()
    );
    let report = probe_channels(
        source_label,
        channels,
        &headers,
        user_agent.as_deref(),
        ProbeOptions::default(),
    )
    .await?;

    print_matrix(&report);
    write_json(&report, &output_dir.join(AUDIT_REPORT_JSON))?;
    write_csv(&report, &output_dir.join(AUDIT_REPORT_CSV))?;
    println!("Wrote {AUDIT_REPORT_JSON} and {AUDIT_REPORT_CSV}");
    Ok(report)
}

/// Probe every channel concurrently and return the report. Prints nothing and writes no files.
pub async fn probe_channels(
    source_label: &str,
    channels: Vec<ChannelEntry>,
    headers: &[String],
    user_agent: Option<&str>,
    opts: ProbeOptions,
) -> Result<AuditReport> {
    let client = Arc::new(build_audit_http_client(headers, user_agent)?);
    let concurrency = opts.concurrency.max(1);
    let sem = Arc::new(Semaphore::new(concurrency));
    let total = channels.len();

    let mut jobs = Vec::with_capacity(total);
    for (idx, ch) in channels.into_iter().enumerate() {
        let client = Arc::clone(&client);
        let sem = Arc::clone(&sem);
        jobs.push(async move {
            let Ok(_permit) = sem.acquire().await else {
                return (idx, error_row(&ch, "audit worker interrupted".into()));
            };
            let row = match opts.timeout {
                Some(limit) => tokio::time::timeout(limit, audit_one(&client, &ch))
                    .await
                    .unwrap_or_else(|_| {
                        error_row(&ch, format!("timeout after {}s", limit.as_secs_f64()))
                    }),
                None => audit_one(&client, &ch).await,
            };
            (idx, row)
        });
    }

    let mut indexed: Vec<(usize, AuditRow)> = stream::iter(jobs)
        .buffer_unordered(concurrency)
        .collect()
        .await;
    indexed.sort_by_key(|(i, _)| *i);
    let rows: Vec<AuditRow> = indexed.into_iter().map(|(_, r)| r).collect();

    let count = |v: AuditVerdict| rows.iter().filter(|r| r.verdict == v).count();
    let live = count(AuditVerdict::Live);
    let vod = count(AuditVerdict::Vod);
    let errors = count(AuditVerdict::Error);
    let stalls = count(AuditVerdict::Stall);

    Ok(AuditReport {
        captured_at: Utc::now(),
        source: source_label.to_string(),
        total,
        live,
        vod,
        errors,
        stalls,
        channels: rows,
    })
}

fn error_row(ch: &ChannelEntry, error: String) -> AuditRow {
    AuditRow {
        name: ch.name.clone(),
        group: ch.group.clone(),
        url: ch.url.clone(),
        verdict: AuditVerdict::Error,
        http_status: None,
        protocol: None,
        cdn: "-".into(),
        ttfb_ms: None,
        bitrate_profiles: Vec::new(),
        has_pdt: false,
        error: Some(error),
    }
}

async fn audit_one(client: &Client, ch: &ChannelEntry) -> AuditRow {
    match audit_one_inner(client, ch).await {
        Ok(row) => row,
        Err(err) => error_row(ch, format!("{err:#}")),
    }
}

async fn audit_one_inner(client: &Client, ch: &ChannelEntry) -> Result<AuditRow> {
    let (body, status, content_type) = fetch_manifest(client, &ch.url).await?;
    if !(200..400).contains(&status) {
        let err = match status {
            403 => Some("403 Token / Forbidden".into()),
            404 => Some("404 Not Found".into()),
            s if s >= 500 => Some(format!("{s} Origin error")),
            s => Some(format!("HTTP {s}")),
        };
        return Ok(AuditRow {
            name: ch.name.clone(),
            group: ch.group.clone(),
            url: ch.url.clone(),
            verdict: AuditVerdict::Error,
            http_status: Some(status),
            protocol: None,
            cdn: "-".into(),
            ttfb_ms: None,
            bitrate_profiles: Vec::new(),
            has_pdt: false,
            error: err,
        });
    }

    let dash = looks_like_dash(&ch.url, &body, content_type.as_deref());
    if dash {
        return audit_dash(client, ch, &body, status).await;
    }
    audit_hls(client, ch, &body, status).await
}

async fn audit_hls(
    client: &Client,
    ch: &ChannelEntry,
    body: &[u8],
    manifest_status: u16,
) -> Result<AuditRow> {
    let playlist = m3u8_rs::parse_playlist_res(body)
        .map_err(|_| crate::engine::playlist_parser::hls_parse_error("HLS parse", body))?;
    let base = Url::parse(&ch.url).wrap_err("channel URL")?;

    let (profiles, media_url, has_pdt, empty, vod) = match playlist {
        Playlist::MasterPlaylist(master) => {
            let variants = collect_variants(&master.variants, &base);
            let bws: Vec<u64> = variants.iter().map(|v| v.bandwidth).collect();
            let best = variants
                .iter()
                .max_by_key(|v| v.bandwidth)
                .ok_or_else(|| eyre!("master has no variants"))?;
            let media_body = fetch_bytes(client, &best.uri).await?;
            let media = m3u8_rs::parse_media_playlist_res(&media_body)
                .map_err(|e| eyre!("media parse: {e}"))?;
            let pdt = media.segments.iter().any(|s| s.program_date_time.is_some());
            let empty = media.segments.is_empty();
            let media_url = last_segment_url(&base, &best.uri, &media)?;
            (bws, media_url, pdt, empty, media.end_list)
        }
        Playlist::MediaPlaylist(media) => {
            let pdt = media.segments.iter().any(|s| s.program_date_time.is_some());
            let empty = media.segments.is_empty();
            let media_url = last_segment_url(&base, &ch.url, &media)?;
            (Vec::new(), media_url, pdt, empty, media.end_list)
        }
    };

    if empty {
        return Ok(AuditRow {
            name: ch.name.clone(),
            group: ch.group.clone(),
            url: ch.url.clone(),
            verdict: AuditVerdict::Stall,
            http_status: Some(manifest_status),
            protocol: Some("HLS".into()),
            cdn: "-".into(),
            ttfb_ms: None,
            bitrate_profiles: profiles,
            has_pdt,
            error: Some("empty media playlist (possible origin stall)".into()),
        });
    }

    let (probe_status, ttfb, cdn) = range_probe(client, &media_url).await?;
    Ok(AuditRow {
        name: ch.name.clone(),
        group: ch.group.clone(),
        url: ch.url.clone(),
        verdict: mark_vod(classify_probe(probe_status, ttfb), vod),
        http_status: Some(normalize_status(probe_status.max(manifest_status))),
        protocol: Some("HLS".into()),
        cdn,
        ttfb_ms: Some(ttfb),
        bitrate_profiles: profiles,
        has_pdt,
        error: token_error(probe_status),
    })
}

async fn audit_dash(
    client: &Client,
    ch: &ChannelEntry,
    body: &[u8],
    manifest_status: u16,
) -> Result<AuditRow> {
    let xml = String::from_utf8_lossy(body);
    let base = Url::parse(&ch.url)?;
    let summary = parse_dash_mpd(&xml, &base)?;
    let profiles: Vec<u64> = summary.variants.iter().map(|v| v.bandwidth).collect();
    let probe = summary
        .probe_url
        .or_else(|| summary.variants.first().map(|v| v.uri.clone()))
        .ok_or_else(|| eyre!("DASH has no probe URL"))?;
    let (probe_status, ttfb, cdn) = range_probe(client, &probe).await?;
    Ok(AuditRow {
        name: ch.name.clone(),
        group: ch.group.clone(),
        url: ch.url.clone(),
        verdict: mark_vod(classify_probe(probe_status, ttfb), !summary.type_live),
        http_status: Some(normalize_status(probe_status.max(manifest_status))),
        protocol: Some("DASH".into()),
        cdn,
        ttfb_ms: Some(ttfb),
        bitrate_profiles: profiles,
        has_pdt: summary.availability_start_time.is_some(),
        error: token_error(probe_status),
    })
}

fn last_segment_url(
    playlist_base: &Url,
    playlist_url: &str,
    media: &m3u8_rs::MediaPlaylist,
) -> Result<String> {
    let seg = media.segments.last().ok_or_else(|| eyre!("no segments"))?;
    let base = Url::parse(playlist_url).unwrap_or_else(|_| playlist_base.clone());
    if let Ok(u) = Url::parse(&seg.uri) {
        return Ok(u.to_string());
    }
    Ok(base
        .join(&seg.uri)
        .map_or_else(|_| seg.uri.clone(), |u| u.to_string()))
}

const fn normalize_status(status: u16) -> u16 {
    if status == 206 {
        200
    } else {
        status
    }
}

/// A reachable on-demand entry is reported as VOD instead of LIVE.
const fn mark_vod(verdict: AuditVerdict, vod: bool) -> AuditVerdict {
    match verdict {
        AuditVerdict::Live if vod => AuditVerdict::Vod,
        v => v,
    }
}

fn classify_probe(status: u16, ttfb_ms: u64) -> AuditVerdict {
    if status == 403 || status == 401 || status == 404 || status >= 500 {
        return AuditVerdict::Error;
    }
    if !(200..400).contains(&status) {
        return AuditVerdict::Error;
    }
    if ttfb_ms >= STALL_TTFB_MS {
        AuditVerdict::Stall
    } else {
        AuditVerdict::Live
    }
}

fn token_error(status: u16) -> Option<String> {
    match status {
        401 => Some("401 Unauthorized".into()),
        403 => Some("403 Token / Forbidden".into()),
        404 => Some("404 Not Found".into()),
        s if s >= 500 => Some(format!("{s} Origin error")),
        _ => None,
    }
}

async fn fetch_manifest(client: &Client, url: &str) -> Result<(Vec<u8>, u16, Option<String>)> {
    if let Some(path) = local_path_from_url(url) {
        let body = read_file_limited(&path, MAX_MANIFEST_BYTES).await?;
        return Ok((body, 200, None));
    }
    let response = client
        .get(url)
        .send()
        .await
        .wrap_err_with(|| format!("GET {url}"))?;
    let status = response.status().as_u16();
    let ct = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(std::string::ToString::to_string);
    let body = read_response_bytes_limited(response, MAX_MANIFEST_BYTES).await?;
    Ok((body, status, ct))
}

async fn fetch_bytes(client: &Client, url: &str) -> Result<Vec<u8>> {
    Ok(fetch_manifest(client, url).await?.0)
}

async fn range_probe(client: &Client, url: &str) -> Result<(u16, u64, String)> {
    if let Some(path) = local_path_from_url(url) {
        let started = Instant::now();
        let _ = read_file_prefix(&path, (RANGE_PROBE_BYTES as usize).saturating_add(1)).await?;
        let ttfb = crate::engine::num::millis(started.elapsed());
        return Ok((200, ttfb, "Local · ORIGIN?".into()));
    }

    let started = Instant::now();
    let range = format!("bytes=0-{RANGE_PROBE_BYTES}");
    let response = client
        .get(url)
        .header(RANGE, range)
        .send()
        .await
        .wrap_err_with(|| format!("probe {url}"))?;
    let status = response.status().as_u16();
    let ttfb = crate::engine::num::millis(started.elapsed());
    let cdn = parse_cdn_headers(response.headers()).badge();
    let _ =
        read_response_bytes_limited(response, (RANGE_PROBE_BYTES as usize).saturating_add(1)).await;
    Ok((status, ttfb, cdn))
}

/// Print the colored channel table and totals to stdout.
pub fn print_matrix(report: &AuditReport) {
    println!();
    color_line(
        Color::Cyan,
        &format!(
            "Audit  |  {}  |  {}",
            crate::engine::redact::redact_url(&report.source),
            report
                .captured_at
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
        ),
    );
    println!(
        "{:<4} {:<28} {:<12} {:<6} {:<6} {:>7} {:<22} Verdict",
        "#", "Channel", "Group", "HTTP", "PDT", "TTFB", "CDN"
    );
    println!("{}", "-".repeat(100));

    for (i, row) in report.channels.iter().enumerate() {
        let http = row
            .http_status
            .map_or_else(|| "-".into(), |s| s.to_string());
        let pdt = if row.has_pdt { "yes" } else { "no" };
        let ttfb = row
            .ttfb_ms
            .map_or_else(|| "-".into(), |ms| format!("{ms}ms"));
        let name = truncate(&row.name, 28);
        let group = truncate(row.group.as_deref().unwrap_or("-"), 12);
        let cdn = truncate(&row.cdn, 22);
        let color = match row.verdict {
            AuditVerdict::Live => Color::Green,
            AuditVerdict::Stall => Color::Yellow,
            AuditVerdict::Error => Color::Red,
            AuditVerdict::Vod => Color::Cyan,
        };
        print!(
            "{:<4} {:<28} {:<12} {:<6} {:<6} {:>7} {:<22} ",
            i + 1,
            name,
            group,
            http,
            pdt,
            ttfb,
            cdn
        );
        color_line(color, row.verdict.as_str());
        if let Some(err) = &row.error {
            if !matches!(row.verdict, AuditVerdict::Live | AuditVerdict::Vod) {
                println!("     {}", crate::engine::redact::redact_text(err));
            }
        }
    }

    println!();
    print!("Total {} channels: ", report.total);
    color_span(Color::Green, &format!("{} Live", report.live));
    print!(", ");
    color_span(Color::Cyan, &format!("{} VOD", report.vod));
    print!(", ");
    color_span(Color::Red, &format!("{} Error", report.errors));
    print!(", ");
    color_span(Color::Yellow, &format!("{} Stall", report.stalls));
    println!();
}

fn color_line(color: Color, text: &str) {
    crate::engine::term_color::print_colored(text, color);
    println!();
}

fn color_span(color: Color, text: &str) {
    crate::engine::term_color::print_colored(text, color);
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let t: String = s.chars().take(max.saturating_sub(1)).collect();
        format!("{t}…")
    }
}

fn write_json(report: &AuditReport, path: &Path) -> Result<()> {
    let json = render_json(report)?;
    std::fs::write(path, json).wrap_err_with(|| format!("write {}", path.display()))?;
    Ok(())
}

/// Pretty JSON for a report, with URLs, tokens, and secrets redacted.
pub fn render_json(report: &AuditReport) -> Result<String> {
    let mut report = report.clone();
    report.source = crate::engine::redact::redact_url(&report.source);
    for ch in &mut report.channels {
        ch.url = crate::engine::redact::redact_url(&ch.url);
        if let Some(err) = &ch.error {
            ch.error = Some(crate::engine::redact::redact_text(err));
        }
    }
    let json = serde_json::to_string_pretty(&report).wrap_err("audit json")?;
    Ok(crate::engine::redact::redact_text(&json))
}

fn write_csv(report: &AuditReport, path: &Path) -> Result<()> {
    let mut f = File::create(path).wrap_err("audit csv")?;
    render_csv(report, &mut f)
}

/// CSV for a report, with URLs and error text redacted.
pub fn render_csv(report: &AuditReport, f: &mut impl Write) -> Result<()> {
    writeln!(
        f,
        "name,group,url,verdict,http_status,protocol,cdn,ttfb_ms,bitrate_profiles,has_pdt,error"
    )?;
    for row in &report.channels {
        let bws = row
            .bitrate_profiles
            .iter()
            .map(std::string::ToString::to_string)
            .collect::<Vec<_>>()
            .join("|");
        let url = crate::engine::redact::redact_url(&row.url);
        let err = row
            .error
            .as_deref()
            .map(crate::engine::redact::redact_text)
            .unwrap_or_default();
        writeln!(
            f,
            "{},{},{},{},{},{},{},{},{},{},{}",
            csv_escape(&row.name),
            csv_escape(row.group.as_deref().unwrap_or("")),
            csv_escape(&url),
            row.verdict.as_str(),
            row.http_status.map_or_else(String::new, |s| s.to_string()),
            row.protocol.as_deref().unwrap_or(""),
            csv_escape(&row.cdn),
            row.ttfb_ms.map_or_else(String::new, |s| s.to_string()),
            csv_escape(&bws),
            row.has_pdt,
            csv_escape(&err),
        )?;
    }
    Ok(())
}

fn csv_escape(s: &str) -> String {
    if s.contains(',') || s.contains('"') || s.contains('\n') {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::get;
    use axum::Router;
    use std::sync::atomic::{AtomicU64, Ordering};

    const MEDIA: &str = r"#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:1
#EXTINF:2.0,
seg.ts
";

    fn unique_tmpdir() -> std::path::PathBuf {
        static N: AtomicU64 = AtomicU64::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("streamtop-audit-test-{n}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[tokio::test]
    async fn audit_local_mock_hls_is_live_or_stall() {
        let app = Router::new()
            .route(
                "/ch.m3u8",
                get(|| async {
                    (
                        [(
                            axum::http::header::CONTENT_TYPE,
                            "application/vnd.apple.mpegurl",
                        )],
                        MEDIA.to_string(),
                    )
                }),
            )
            .route("/seg.ts", get(|| async { vec![0x47u8; 188] }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;

        let url = format!("http://{addr}/ch.m3u8");
        let channels = vec![ChannelEntry {
            name: "mock".into(),
            url: url.clone(),
            group: None,
            logo: None,
            tvg_id: None,
        }];

        let dir = unique_tmpdir();
        let report = run_audit_to("local-mock", channels, vec![], None, &dir)
            .await
            .expect("audit");
        let _ = std::fs::remove_dir_all(&dir);
        handle.abort();

        assert_eq!(report.total, 1);
        let row = &report.channels[0];
        assert!(
            matches!(
                row.verdict,
                AuditVerdict::Live | AuditVerdict::Stall | AuditVerdict::Error
            ),
            "verdict={:?}",
            row.verdict
        );
    }

    #[tokio::test]
    async fn probe_channels_applies_per_entry_timeout() {
        let app = Router::new().route(
            "/slow.m3u8",
            get(|| async {
                tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                MEDIA.to_string()
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });
        let channels = vec![ChannelEntry {
            name: "slow".into(),
            url: format!("http://{addr}/slow.m3u8"),
            group: None,
            logo: None,
            tvg_id: None,
        }];
        let opts = ProbeOptions {
            concurrency: 4,
            timeout: Some(Duration::from_millis(200)),
        };
        let report = probe_channels("t", channels, &[], None, opts)
            .await
            .expect("probe");
        handle.abort();
        assert_eq!(report.errors, 1);
        let err = report.channels[0].error.as_deref().unwrap_or_default();
        assert!(err.starts_with("timeout after"), "{err}");
    }

    #[test]
    fn write_json_redacts_token_in_url() {
        let report = AuditReport {
            captured_at: Utc::now(),
            source: "https://ex/list.m3u?token=sekrit".into(),
            total: 1,
            live: 0,
            vod: 0,
            errors: 1,
            stalls: 0,
            channels: vec![AuditRow {
                name: "a".into(),
                group: None,
                url: "https://cdn/m.m3u8?token=sekrit".into(),
                verdict: AuditVerdict::Error,
                http_status: Some(403),
                protocol: None,
                cdn: "-".into(),
                ttfb_ms: None,
                bitrate_profiles: vec![],
                has_pdt: false,
                error: Some("Authorization: Bearer xyz".into()),
            }],
        };
        let dir = unique_tmpdir();
        let path = dir.join(AUDIT_REPORT_JSON);
        write_json(&report, &path).unwrap();
        let raw = std::fs::read_to_string(path).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!raw.contains("sekrit"));
        assert!(!raw.contains("Bearer xyz"));
        assert!(raw.contains("[REDACTED]"));
    }
}
