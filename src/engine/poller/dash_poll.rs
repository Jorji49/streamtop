// Rounded float milliseconds and seconds are converted back to integers; `as` saturates and the values are small and non-negative where unsigned.
// Millisecond targets are converted to i64 to compare with signed drift.
#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss
)]

use std::time::{Duration, Instant};

use color_eyre::eyre::{eyre, Result};
use tokio::time::sleep;

use crate::engine::abr_model::simulate_segment_fetch;
use crate::engine::dash::{extract_dash_ad_events, ll_dash_production_drift, parse_dash_mpd};
use crate::engine::linter::{
    analyze_abr_ladder, apply_abr_penalty, lint_abr_player, lint_variant_alignment, SpecLinter,
};
use crate::models::{
    DiagCategory, LatencyState, LlHlsInfo, LogLevel, MediaRenditions, NetworkTiming, PlaylistMeta,
    SegmentMetrics, StreamEvent, StreamStatus, VirtualBuffer,
};

use super::ManifestPoller;

impl ManifestPoller {
    pub(super) async fn run_dash_loop(self) {
        let mut consecutive_errors: u32 = 0;
        let mut linter = SpecLinter::new();
        let mut abr_health = crate::models::AbrHealth::default();
        let mut vbuf = VirtualBuffer::default();
        let mut buffer_clock = Instant::now();
        let mut last_publish: Option<String> = None;
        let mut probe_seq: u64 = 0;
        let mut announced_audio = false;
        let mut announced_ast = false;
        let mut target_duration: u64 = 2;
        let mut last_mup: Option<f64> = None;
        let mut last_period_id: Option<String> = None;
        let mut last_edge_key: Option<u64> = None;
        let mut is_static = false;
        let mut announced_static = false;

        loop {
            let now = Instant::now();
            let elapsed = now.duration_since(buffer_clock).as_secs_f64();
            buffer_clock = now;
            vbuf.drain_elapsed(elapsed);
            if !is_static && probe_seq > 0 {
                self.send_event(StreamEvent::Buffer(vbuf));
            }

            match self
                .poll_dash_once(
                    &mut linter,
                    &mut abr_health,
                    &mut vbuf,
                    &mut buffer_clock,
                    &mut last_publish,
                    &mut probe_seq,
                    &mut announced_audio,
                    &mut announced_ast,
                    &mut last_period_id,
                    &mut last_edge_key,
                )
                .await
            {
                Ok((td, mup, live)) => {
                    target_duration = td;
                    if let Some(m) = mup {
                        last_mup = Some(m);
                    }
                    consecutive_errors = 0;
                    is_static = !live;
                    if live {
                        self.send_event(StreamEvent::Status(StreamStatus::live("Live")));
                    } else {
                        if !announced_static {
                            self.emit_log(
                                LogLevel::Info,
                                DiagCategory::Info,
                                "MPD type is static: VOD. Stall checks are off.".to_string(),
                            );
                            announced_static = true;
                        }
                        self.send_event(StreamEvent::Status(StreamStatus::vod("VOD")));
                    }
                }
                Err(err) => {
                    consecutive_errors = consecutive_errors.saturating_add(1);
                    let msg = format!("{err:#}");
                    if let Some(http) = err.downcast_ref::<super::ProbeHttpError>() {
                        self.send_event(StreamEvent::RequestFailure {
                            message: msg.clone(),
                            http_status: Some(http.0),
                        });
                    } else {
                        self.send_event(StreamEvent::Error(msg.clone()));
                    }
                    self.emit_log(LogLevel::Error, DiagCategory::Info, msg.clone());
                    let status = if consecutive_errors >= 3 {
                        StreamStatus::error(msg)
                    } else {
                        StreamStatus::degraded(msg)
                    };
                    self.send_event(StreamEvent::Status(status));
                }
            }

            if !abr_health.warnings.is_empty() {
                self.send_event(StreamEvent::AbrHealth(abr_health.clone()));
            }

            if !is_static {
                linter.check_stalling(target_duration, Instant::now());
            }
            self.flush_findings(&mut linter);
            linter.clear_rfc_flag_if_clean();
            let health = apply_abr_penalty(linter.compute_health(), &abr_health);
            if !is_static && probe_seq > 0 {
                self.send_event(StreamEvent::Buffer(vbuf));
            }
            self.send_event(StreamEvent::Health(health));
            self.send_event(StreamEvent::CdnStats(linter.cdn_stats()));

            let wait = self.interval.unwrap_or_else(|| {
                last_mup.map_or_else(
                    || {
                        let ms = if target_duration == 0 {
                            2_000
                        } else {
                            (target_duration * 500).max(500)
                        };
                        Duration::from_millis(ms)
                    },
                    |mup| Duration::from_millis((mup * 1000.0).max(500.0) as u64),
                )
            });
            sleep(wait).await;
        }
    }

    #[allow(clippy::too_many_arguments, clippy::too_many_lines)] // one MPD refresh: parse, diagnostics and segment probe
    pub(super) async fn poll_dash_once(
        &self,
        linter: &mut SpecLinter,
        abr_health: &mut crate::models::AbrHealth,
        vbuf: &mut VirtualBuffer,
        buffer_clock: &mut Instant,
        last_publish: &mut Option<String>,
        probe_seq: &mut u64,
        announced_audio: &mut bool,
        announced_ast: &mut bool,
        last_period_id: &mut Option<String>,
        last_edge_key: &mut Option<u64>,
    ) -> Result<(u64, Option<f64>, bool)> {
        let (body, _, final_url) = self.fetch_manifest(self.source_url.as_str()).await?;
        // Segment and BaseURL references resolve against the URL the MPD
        // came from after redirects.
        let mpd_url = final_url.unwrap_or_else(|| self.source_url.clone());
        let xml = String::from_utf8_lossy(&body);
        let summary = parse_dash_mpd(&xml, &mpd_url)?;

        for issue in crate::engine::dash::audit_multi_period_mpd(&xml, &summary) {
            self.emit_log(LogLevel::Warn, DiagCategory::Rfc, issue);
        }
        for finding in crate::engine::dash::audit_dash_iop(&xml, &summary) {
            linter.ingest_finding(finding);
        }

        if summary.period_count > 1 {
            self.emit_log(
                LogLevel::Info,
                DiagCategory::Info,
                format!(
                    "DASH multi-period MPD: {} periods | active={}",
                    summary.period_count,
                    summary.active_period_id.as_deref().unwrap_or("-")
                ),
            );
        }
        if let Some(id) = &summary.active_period_id {
            if let Some(prev) = last_period_id.as_ref() {
                if prev != id {
                    self.emit_log(
                        LogLevel::Warn,
                        DiagCategory::Rfc,
                        format!("DASH period transition: {prev} → {id}"),
                    );
                }
            }
            *last_period_id = Some(id.clone());
        }

        *abr_health = analyze_abr_ladder(&summary.variants);
        self.send_event(StreamEvent::AbrHealth(abr_health.clone()));
        for w in &abr_health.warnings {
            self.emit_log(LogLevel::Warn, DiagCategory::Abr, w.clone());
        }
        for finding in
            lint_variant_alignment(&summary.variants, !summary.audio_languages.is_empty())
        {
            self.send_event(StreamEvent::Finding(finding));
        }

        let mut variants = summary.variants.clone();
        self.send_event(StreamEvent::Variants(variants.clone()));

        if !*announced_audio {
            for lang in &summary.audio_languages {
                self.emit_log(
                    LogLevel::Info,
                    DiagCategory::AvSync,
                    format!("DASH demuxed AUDIO: {lang}"),
                );
            }
            *announced_audio = true;
        }

        if !*announced_ast {
            let secs = |v: Option<f64>| v.map_or_else(|| "-".to_string(), |s| format!("{s}s"));
            let ast = summary
                .availability_start_time
                .as_ref()
                .map_or_else(String::new, |a| format!("AST={a} | "));
            self.emit_log(
                LogLevel::Info,
                DiagCategory::Info,
                format!(
                    "MPD {ast}type={} | SPD={} | minBufferTime={}",
                    if summary.type_live {
                        "dynamic"
                    } else {
                        "static"
                    },
                    secs(summary.suggested_presentation_delay_secs),
                    secs(summary.min_buffer_time_secs),
                ),
            );
            *announced_ast = true;
        }

        let latency = if !summary.type_live {
            LatencyState::Unknown
        } else if let Some(spd) = summary.suggested_presentation_delay_secs {
            LatencyState::Estimated((spd * 1000.0).round() as u64)
        } else if let Some(mbt) = summary.min_buffer_time_secs {
            LatencyState::Estimated((mbt * 1000.0).round() as u64)
        } else {
            LatencyState::Estimated(
                (f64::from(summary.segment_duration_hint_secs) * 3.0 * 1000.0).round() as u64,
            )
        };
        self.send_event(StreamEvent::Latency(latency));

        let window_secs = summary
            .time_shift_buffer_depth_secs
            .or(summary.media_presentation_duration_secs)
            .unwrap_or(0.0);
        let seg_hint = summary.segment_duration_hint_secs.clamp(0.1, 60.0);
        let window_segments = if window_secs > 0.0 && seg_hint > 0.0 {
            (window_secs / f64::from(seg_hint))
                .round()
                .clamp(0.0, f64::from(u32::MAX)) as u32
        } else {
            0
        };

        let target = seg_hint.ceil() as u64;
        let publish_changed = match (&summary.publish_time, last_publish.as_ref()) {
            (Some(p), Some(prev)) => p != prev,
            _ => true,
        };
        if let Some(p) = &summary.publish_time {
            *last_publish = Some(p.clone());
        }

        for ad in extract_dash_ad_events(&xml) {
            if ad.active {
                if let Ok(mut slot) = self.last_active_ad.lock() {
                    *slot = Some(ad.clone());
                }
            }
            if let Some(problem) = &ad.scte35_crc_error {
                self.report_scte35_crc("DASH EventStream", &ad.summary, problem);
            }
            self.emit_log(LogLevel::Warn, DiagCategory::Ad, ad.summary.clone());
            self.send_event(StreamEvent::AdBreak(ad));
        }

        // Prefer the newest media segment: it changes every segment duration
        // on a healthy origin. Without a SegmentTemplate, fall back to
        // MPD@publishTime changes and the first Representation URL.
        let should_probe = summary
            .live_edge
            .as_ref()
            .map_or(publish_changed || *probe_seq == 0, |edge| {
                *last_edge_key != Some(edge.key)
            });
        if let Some(edge) = &summary.live_edge {
            *last_edge_key = Some(edge.key);
        }
        if should_probe {
            *probe_seq = probe_seq.saturating_add(1);
        }

        let mut dash_drm = summary.drm.clone();
        if dash_drm.present {
            self.emit_log(
                LogLevel::Warn,
                DiagCategory::Drm,
                format!(
                    "{} | scheme={}",
                    dash_drm.badge,
                    dash_drm.key_format.as_deref().unwrap_or("-")
                ),
            );
            if self.probe_drm {
                self.probe_drm_license(&mut dash_drm, &mpd_url).await;
            }
        }

        let mut ll_dash = summary.ll_dash.clone();
        if ll_dash.is_ll_dash && *probe_seq <= 1 {
            if let Some(badge) = ll_dash.header_badge() {
                self.emit_log(LogLevel::Info, DiagCategory::Info, badge);
            }
        }

        let probe_url = summary
            .live_edge
            .as_ref()
            .map(|e| e.url.clone())
            .or_else(|| summary.probe_url.clone())
            .or_else(|| variants.first().map(|v| v.uri.clone()))
            .ok_or_else(|| eyre!("DASH MPD has no probeable Representation URL"))?;

        if should_probe {
            let seq = *probe_seq;

            let fetch = if self.probe_headers {
                self.probe_segment(&probe_url).await?
            } else {
                self.download_segment(&probe_url).await?
            };

            linter.on_new_segment(seq, seg_hint, target.max(1), false, 0, Instant::now());
            linter.on_cdn_headers(&fetch.cdn, fetch.ttfb_ms, seq);

            let kbps = if fetch.probed {
                None
            } else if fetch.download_ms > 0 {
                Some((fetch.transferred_bytes.saturating_mul(8)).saturating_div(fetch.download_ms))
            } else {
                None
            };

            let wall = buffer_clock.elapsed().as_secs_f64();
            *buffer_clock = Instant::now();
            let declared_bw = variants
                .iter()
                .find(|v| v.selected)
                .or_else(|| variants.first())
                .map(|v| v.bandwidth);
            if let Ok(mut ladder) = self.abr_ladder.lock() {
                simulate_segment_fetch(
                    vbuf,
                    seg_hint,
                    fetch.download_ms,
                    wall,
                    kbps,
                    declared_bw,
                    &mut ladder,
                );
            } else {
                vbuf.on_new_segment(seg_hint, wall);
            }
            if summary.type_live {
                self.send_event(StreamEvent::Buffer(*vbuf));
            }
            for w in lint_abr_player(vbuf) {
                self.emit_log(LogLevel::Warn, DiagCategory::Abr, w);
            }

            self.apply_wire_to_variants(&mut variants, &fetch.wire);

            if fetch.chunked_transfer {
                ll_dash.chunked_transfer = true;
            }
            if let Some(target_ms) = ll_dash.latency_target_ms {
                let drift = ll_dash_production_drift(target_ms, fetch.ttfb_ms);
                ll_dash.production_drift_ms = Some(drift);
                if drift > target_ms as i64 {
                    self.emit_log(
                        LogLevel::Warn,
                        DiagCategory::Segment,
                        format!(
                            "LL-DASH production drift {drift}ms exceeds latency target {target_ms}ms"
                        ),
                    );
                }
            }

            self.record_segment_otel(&fetch);
            if let Some(otel) = &self.otel {
                otel.record_wire_parse(&fetch.segment_url, &fetch.wire);
            }
            let dash_avail_ms = summary
                .live_edge
                .as_ref()
                .and_then(|e| e.available_unix_ms)
                .or_else(|| {
                    summary
                        .publish_time
                        .as_ref()
                        .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
                        .map(|dt| dt.timestamp_millis())
                })
                .filter(|ms| plausible_wall_clock_ms(*ms));
            self.emit_g2g(&fetch.wire, None, dash_avail_ms, fetch.ttfb_ms);
            Self::merge_wire_pssh(&mut dash_drm, &fetch.wire);

            let mut wire = fetch.wire.clone();
            self.post_wire_extras(&fetch, &mut wire);

            self.post_segment_diagnostics(&fetch, seg_hint, &fetch.probe_bytes);

            let metrics = SegmentMetrics {
                media_sequence: seq,
                duration_secs: seg_hint,
                size_bytes: fetch.size_bytes,
                transferred_bytes: fetch.transferred_bytes,
                ttfb_ms: fetch.ttfb_ms,
                download_ms: fetch.download_ms,
                dl_to_dur_ratio: SegmentMetrics::compute_dl_to_dur_ratio(
                    fetch.download_ms,
                    seg_hint,
                ),
                download_kbps: kbps,
                latency_ms: match latency {
                    LatencyState::Measured(ms) | LatencyState::Estimated(ms) => Some(ms),
                    LatencyState::Unknown => None,
                },
                uri: probe_url,
                cdn: fetch.cdn,
                probed: fetch.probed,
                container: fetch.container,
                http_status: fetch.http_status,
                network: Some(fetch.network),
                wire: Some(wire.clone()),
            };

            self.emit_log(
                LogLevel::Info,
                DiagCategory::Segment,
                format!(
                    "DASH probe seq={seq} {} | {} | {} | {}{}",
                    metrics.rate_label(),
                    fetch.container.as_str(),
                    metrics.cdn.badge(),
                    metrics
                        .network
                        .as_ref()
                        .map(NetworkTiming::display_line)
                        .unwrap_or_default(),
                    metrics
                        .dl_to_dur_ratio
                        .map_or_else(String::new, |r| format!(" | dl_to_dur_ratio={r:.2}"))
                ),
            );
            if let Some(w) = &metrics.wire {
                self.send_event(StreamEvent::WireProbe(w.clone()));
            }
            self.send_event(StreamEvent::Segment(metrics));
        }

        if let Some(best) = variants.iter_mut().max_by_key(|v| v.bandwidth) {
            let best_uri = best.uri.clone();
            for v in &mut variants {
                v.selected = v.uri == best_uri;
            }
        }
        self.send_event(StreamEvent::Variants(variants.clone()));

        self.send_event(StreamEvent::PlaylistMeta(PlaylistMeta {
            media_sequence: *probe_seq,
            target_duration: target.max(1),
            url: self.source_url.to_string(),
            window_segments,
            window_secs,
            has_pdt: summary.availability_start_time.is_some(),
            has_master_playlist: variants.len() > 1,
            refresh_interval_ms: summary
                .minimum_update_period_secs
                .map(|s| (s * 1000.0).round() as u64),
            ll_hls: LlHlsInfo::default(),
            ll_dash: ll_dash.clone(),
            drm: dash_drm,
            renditions: MediaRenditions::default(),
        }));

        Ok((
            target.max(1),
            summary.minimum_update_period_secs,
            summary.type_live,
        ))
    }
}

/// A timestamp within one hour of now. Test packagers often set
/// `publishTime` or `availabilityStartTime` to 1970, which would turn into a
/// glass-to-glass figure of decades.
fn plausible_wall_clock_ms(ms: i64) -> bool {
    let now = chrono::Utc::now().timestamp_millis();
    (now - ms).abs() <= 3_600_000
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::super::test_support::{logs, poller, run_for, spawn_server, Canned};
    use super::plausible_wall_clock_ms;
    use crate::models::{StreamEvent, StreamStatusKind};

    const LIVE_MPD: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="dynamic" minimumUpdatePeriod="PT2S"
     minBufferTime="PT2S" availabilityStartTime="2026-01-01T00:00:00Z" timeShiftBufferDepth="PT1H">
  <Period id="p0" start="PT0S">
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <Representation id="v1" bandwidth="2000000" width="1280" height="720" codecs="avc1.4d401f">
        <SegmentTemplate timescale="90000" duration="180000" media="v_$Number$.m4s" initialization="init.mp4" startNumber="1"/>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;

    /// `ftyp` + empty `moof`, enough for the probe to call it fMP4.
    fn fmp4_bytes() -> Vec<u8> {
        let mut b = Vec::new();
        b.extend_from_slice(&[0, 0, 0, 16]);
        b.extend_from_slice(b"ftypiso6");
        b.extend_from_slice(&[0, 0, 0, 0]);
        b.extend_from_slice(&[0, 0, 0, 8]);
        b.extend_from_slice(b"moof");
        b
    }

    #[test]
    fn wall_clock_plausibility() {
        let now = chrono::Utc::now().timestamp_millis();
        assert!(plausible_wall_clock_ms(now));
        assert!(plausible_wall_clock_ms(now - 59 * 60 * 1000));
        assert!(!plausible_wall_clock_ms(now - 2 * 3_600_000));
        assert!(!plausible_wall_clock_ms(0));
    }

    #[tokio::test]
    async fn live_mpd_is_polled_and_a_segment_probed() {
        let routes = HashMap::from([
            ("/live.mpd", Canned::ok(LIVE_MPD, "application/dash+xml")),
            ("*", Canned::ok(fmp4_bytes(), "video/mp4")),
        ]);
        let (addr, log, srv) = spawn_server(routes).await;
        let (p, rx) = poller(&format!("http://{addr}/live.mpd"), true);
        let events = run_for(p, rx, 1500).await;
        srv.abort();
        assert!(logs(&events).iter().any(|m| m == "Protocol: DASH"));
        assert!(events.iter().any(|e| matches!(e, StreamEvent::Segment(_))));
        let paths: Vec<String> = log.lock().unwrap().iter().map(|(p, _)| p.clone()).collect();
        assert!(
            paths.iter().filter(|p| *p == "/live.mpd").count() >= 2,
            "{paths:?}"
        );
        assert!(paths.iter().any(|p| p.starts_with("/v_")
            && std::path::Path::new(p)
                .extension()
                .is_some_and(|e| e == "m4s")));
    }

    #[tokio::test]
    async fn missing_dash_segments_degrade_the_stream() {
        let routes = HashMap::from([("/live.mpd", Canned::ok(LIVE_MPD, "application/dash+xml"))]);
        let (addr, _log, srv) = spawn_server(routes).await;
        let (p, rx) = poller(&format!("http://{addr}/live.mpd"), true);
        let events = run_for(p, rx, 1500).await;
        srv.abort();
        assert!(events.iter().any(|e| matches!(
            e,
            StreamEvent::Status(s) if s.kind == StreamStatusKind::Degraded && s.message.contains("404")
        )));
    }

    #[tokio::test]
    async fn broken_mpd_is_reported_and_polling_continues() {
        let routes = HashMap::from([(
            "/live.mpd",
            Canned::ok("<MPD type=\"dynamic\"><Period>", "application/dash+xml"),
        )]);
        let (addr, log, srv) = spawn_server(routes).await;
        let (p, rx) = poller(&format!("http://{addr}/live.mpd"), true);
        let events = run_for(p, rx, 1500).await;
        srv.abort();
        assert!(events.iter().any(|e| matches!(e, StreamEvent::Error(_))));
        let polls = log
            .lock()
            .unwrap()
            .iter()
            .filter(|(p, _)| p == "/live.mpd")
            .count();
        assert!(
            polls >= 2,
            "poller stopped after a parse error ({polls} polls)"
        );
    }

    #[tokio::test]
    async fn segments_resolve_against_the_redirected_mpd() {
        let routes = HashMap::from([
            (
                "/edge/live.mpd",
                Canned {
                    status: 302,
                    body: Vec::new(),
                    content_type: "text/plain",
                    headers: vec![("location", "/origin/dash/live.mpd")],
                },
            ),
            (
                "/origin/dash/live.mpd",
                Canned::ok(LIVE_MPD, "application/dash+xml"),
            ),
            ("*", Canned::ok(fmp4_bytes(), "video/mp4")),
        ]);
        let (addr, log, srv) = spawn_server(routes).await;
        let (p, rx) = poller(&format!("http://{addr}/edge/live.mpd"), true);
        let events = run_for(p, rx, 1500).await;
        srv.abort();
        assert!(events.iter().any(|e| matches!(e, StreamEvent::Segment(_))));
        let paths: Vec<String> = log.lock().unwrap().iter().map(|(p, _)| p.clone()).collect();
        assert!(
            paths.iter().any(|p| p.starts_with("/origin/dash/v_")),
            "{paths:?}"
        );
        assert!(
            !paths.iter().any(|p| p.starts_with("/edge/v_")),
            "{paths:?}"
        );
    }

    #[tokio::test]
    async fn bad_scte35_crc_in_an_mpd_event_warns() {
        // Same section as the `streamtop scte35` example, last CRC byte changed.
        let mpd = LIVE_MPD.replace(
            "<Period id=\"p0\" start=\"PT0S\">",
            "<Period id=\"p0\" start=\"PT0S\">\n    <EventStream schemeIdUri=\"urn:scte:scte35:2014:xml+bin\" timescale=\"90000\">\n      <Event presentationTime=\"0\" duration=\"2700000\" id=\"7\"><Signal xmlns=\"http://www.scte.org/schemas/35/2016\"><Binary>/DAvAAAAAAAA///wFAVIAACPf+/+c2nALv4AUsz1AAAAAAAKAAhDVUVJAAABNWLbowA=</Binary></Signal></Event>\n    </EventStream>",
        );
        let routes = HashMap::from([
            ("/live.mpd", Canned::ok(mpd, "application/dash+xml")),
            ("*", Canned::ok(fmp4_bytes(), "video/mp4")),
        ]);
        let (addr, _log, srv) = spawn_server(routes).await;
        let (p, rx) = poller(&format!("http://{addr}/live.mpd"), false);
        let events = run_for(p, rx, 1500).await;
        srv.abort();
        let crc = events
            .iter()
            .filter(|e| matches!(e, StreamEvent::Finding(f) if f.rule == "SCTE35_CRC"))
            .count();
        assert_eq!(crc, 1, "one warning across several MPD refreshes");
    }
}
