// u64 millisecond, tick and byte counts are converted to f64 for display, ratios and averages; they stay far below 2^52.
// Rounded float milliseconds and seconds are converted back to integers; `as` saturates and the values are small and non-negative where unsigned.
// Playlist sizes and sequence offsets fit their target types; signed sequence deltas use i64.
#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss
)]

use std::collections::HashSet;
use std::time::{Duration, Instant};

use chrono::Utc;
use color_eyre::eyre::{eyre, Result, WrapErr};
use futures::StreamExt;
use m3u8_rs::{AlternativeMediaType, Playlist, VariantStream};
use reqwest::header::RANGE;
use tokio::time::sleep;
use url::Url;

use crate::engine::linter::{
    ad_log_key, analyze_abr_ladder, apply_abr_penalty, apply_hls_blocking_params,
    extract_ad_signals_near_live_edge, lint_variant_alignment, ll_hls_probe_range,
    next_blocking_targets, scan_drm_keys, scan_ll_hls, scan_media_renditions, SpecLinter,
};
use crate::engine::playlist_parser::{is_iptv_channel_list, local_path_from_url};
use crate::engine::redact::redact_url;
use crate::models::{
    AbrVariant, DiagCategory, DiagSeverity, DiagnosticFinding, DiagnosticReasonCode, LatencyState,
    LlDashInfo, LogLevel, PlaylistMeta, StreamEvent, StreamStatus, VirtualBuffer,
    AD_SCAN_LIVE_EDGE_SEGMENTS, HLS_LIVE_EDGE_SEGMENTS, MEDIA_SEQ_GAP_TOLERANCE,
};

use super::ManifestPoller;

use super::http::resolve_url;

#[derive(Debug, Default)]
pub(super) struct LlHlsBlockingState {
    pub(super) is_ll_hls: bool,
    pub(super) can_block_reload: bool,
    pub(super) blocking_msn: Option<u64>,
    pub(super) blocking_part: Option<u64>,
    pub(super) part_interval_ms: Option<u64>,
    /// Last media playlist carried `#EXT-X-ENDLIST` (VOD or ended event).
    pub(super) ended: bool,
}

#[derive(Debug, Clone, Copy, Default)]
pub(super) struct LlHlsProbeStats {
    pub(super) transfer_kbps: f64,
    pub(super) ttfb_ms: u64,
    pub(super) download_ms: u64,
    #[allow(dead_code)]
    pub(super) transferred_bytes: u64,
}

impl ManifestPoller {
    #[allow(clippy::too_many_lines)] // the poll loop owns all per-stream state
    pub(super) async fn run_hls_loop(self) {
        let mut media_url = self.source_url.clone();
        let mut last_seen_seq: Option<u64> = None;
        let mut target_duration: u64 = 6;
        let mut has_master = false;
        let mut cached_variants: Vec<AbrVariant> = Vec::new();
        let mut consecutive_errors: u32 = 0;
        let mut announced_estimate = false;
        let mut announced_single = false;
        let mut announced_ll = false;
        let mut announced_blocking = false;
        let mut announced_drm = false;
        let mut ll_hls_state = LlHlsBlockingState::default();
        let mut linter = SpecLinter::new();
        let mut abr_health = crate::models::AbrHealth::default();
        let mut vbuf = VirtualBuffer::default();
        let mut buffer_clock = Instant::now();
        let mut audio_url: Option<Url> = None;
        let mut seen_ads: HashSet<String> = HashSet::new();
        let mut announced_endlist = false;

        loop {
            let now = Instant::now();
            let elapsed = now.duration_since(buffer_clock).as_secs_f64();
            buffer_clock = now;
            vbuf.drain_elapsed(elapsed);
            if !ll_hls_state.ended && last_seen_seq.is_some() {
                self.send_event(StreamEvent::Buffer(vbuf));
            }

            // A playlist with EXT-X-ENDLIST never grows, so "no new segment" is expected.
            match self
                .poll_once(
                    &mut media_url,
                    &mut last_seen_seq,
                    &mut has_master,
                    &mut cached_variants,
                    &mut announced_estimate,
                    &mut announced_single,
                    &mut announced_ll,
                    &mut announced_blocking,
                    &mut announced_drm,
                    &mut ll_hls_state,
                    &mut linter,
                    &mut abr_health,
                    &mut vbuf,
                    &mut buffer_clock,
                    &mut audio_url,
                    &mut seen_ads,
                )
                .await
            {
                Ok(td) => {
                    target_duration = td;
                    consecutive_errors = 0;
                    if ll_hls_state.ended {
                        if !announced_endlist {
                            announced_endlist = true;
                            self.emit_log(
                                LogLevel::Info,
                                DiagCategory::Info,
                                "Playlist has EXT-X-ENDLIST: VOD or ended event. \
                                 Stall checks are off; use --vod to check every variant.",
                            );
                        }
                        self.send_event(StreamEvent::Status(StreamStatus::vod("VOD")));
                    } else {
                        self.send_event(StreamEvent::Status(StreamStatus::live("Live")));
                    }
                }
                Err(err) => {
                    consecutive_errors = consecutive_errors.saturating_add(1);
                    let msg = format!("{err:#}");
                    self.send_event(StreamEvent::Error(msg.clone()));
                    self.emit_log(LogLevel::Error, DiagCategory::Info, msg.clone());
                    let status = if consecutive_errors >= 3 {
                        StreamStatus::error(msg)
                    } else {
                        StreamStatus::degraded(msg)
                    };
                    self.send_event(StreamEvent::Status(status));
                }
            }

            if !cached_variants.is_empty() {
                self.send_event(StreamEvent::Variants(cached_variants.clone()));
            }

            if !ll_hls_state.ended {
                linter.check_stalling(target_duration, Instant::now());
            }
            self.flush_findings(&mut linter);
            linter.clear_rfc_flag_if_clean();
            let health = apply_abr_penalty(linter.compute_health(), &abr_health);
            if !ll_hls_state.ended && last_seen_seq.is_some() {
                self.send_event(StreamEvent::Buffer(vbuf));
            }
            self.send_event(StreamEvent::Health(health));
            self.send_event(StreamEvent::CdnStats(linter.cdn_stats()));

            let wait = self.interval.unwrap_or_else(|| {
                ll_hls_state.part_interval_ms.map_or_else(
                    || {
                        let ms = if target_duration == 0 {
                            2_000
                        } else {
                            (target_duration * 500).max(500)
                        };
                        Duration::from_millis(ms)
                    },
                    Duration::from_millis,
                )
            });
            sleep(wait).await;
        }
    }
    #[allow(clippy::too_many_arguments, clippy::too_many_lines)] // one playlist refresh; the loop state it updates is passed in
    pub(super) async fn poll_once(
        &self,
        media_url: &mut Url,
        last_seen_seq: &mut Option<u64>,
        has_master: &mut bool,
        cached_variants: &mut Vec<AbrVariant>,
        announced_estimate: &mut bool,
        announced_single: &mut bool,
        announced_ll: &mut bool,
        announced_blocking: &mut bool,
        announced_drm: &mut bool,
        ll_hls_state: &mut LlHlsBlockingState,
        linter: &mut SpecLinter,
        abr_health: &mut crate::models::AbrHealth,
        vbuf: &mut VirtualBuffer,
        buffer_clock: &mut Instant,
        audio_url: &mut Option<Url>,
        seen_ads: &mut HashSet<String>,
    ) -> Result<u64> {
        let base_fetch = if *has_master {
            media_url.as_str()
        } else {
            self.source_url.as_str()
        };
        let fetch_url = if ll_hls_state.can_block_reload {
            if let Some(msn) = ll_hls_state.blocking_msn {
                apply_hls_blocking_params(base_fetch, msn, ll_hls_state.blocking_part)
            } else {
                base_fetch.to_string()
            }
        } else {
            base_fetch.to_string()
        };
        if ll_hls_state.can_block_reload && !*announced_blocking {
            *announced_blocking = true;
            self.emit_log(
                LogLevel::Info,
                DiagCategory::LlHls,
                format!(
                    "LL-HLS blocking reload enabled (_HLS_msn={:?}, _HLS_part={:?})",
                    ll_hls_state.blocking_msn, ll_hls_state.blocking_part
                ),
            );
        }
        let fetch_url = Url::parse(&fetch_url)
            .wrap_err_with(|| format!("invalid playlist URL: {}", redact_url(&fetch_url)))?;
        // Relative URIs resolve against the URL the playlist came from after
        // redirects, as players do.
        let (body, playlist_base) = self.fetch_playlist(&fetch_url, 0).await?;
        let text = String::from_utf8_lossy(&body);
        if is_iptv_channel_list(&text) {
            return Err(eyre!(
                "IPTV channel list detected - refused to parse as HLS MediaPlaylist. \
                 Use Channel Picker or --audit on this URL."
            ));
        }
        let playlist = m3u8_rs::parse_playlist_res(&body)
            .map_err(|_| crate::engine::playlist_parser::hls_parse_error("manifest", &body))?;

        match playlist {
            Playlist::MasterPlaylist(master) => {
                let variants = collect_variants(&master.variants, &playlist_base);
                if variants.is_empty() {
                    return Err(eyre!("master playlist has no variants"));
                }

                let best = variants
                    .iter()
                    .max_by_key(|v| v.bandwidth)
                    .cloned()
                    .ok_or_else(|| eyre!("could not select highest bitrate"))?;

                let mut marked = variants;
                for v in &mut marked {
                    v.selected = v.uri == best.uri && v.bandwidth == best.bandwidth;
                }

                *abr_health = analyze_abr_ladder(&marked);
                self.send_event(StreamEvent::AbrHealth(abr_health.clone()));
                for w in &abr_health.warnings {
                    self.emit_log(LogLevel::Warn, DiagCategory::Abr, w.clone());
                }
                for finding in lint_variant_alignment(
                    &marked,
                    master
                        .alternatives
                        .iter()
                        .any(|m| m.media_type == m3u8_rs::AlternativeMediaType::Audio),
                ) {
                    self.send_event(StreamEvent::Finding(finding));
                }

                cached_variants.clone_from(&marked);
                *has_master = true;
                self.send_event(StreamEvent::Variants(marked));
                self.emit_log(
                    LogLevel::Info,
                    DiagCategory::Info,
                    format!(
                        "Master playlist: selected highest bitrate ({} kbps)",
                        best.bandwidth / 1000
                    ),
                );

                for audio in master
                    .alternatives
                    .iter()
                    .filter(|a| a.media_type == AlternativeMediaType::Audio)
                {
                    let lang = audio.language.as_deref().unwrap_or("und");
                    self.emit_log(
                        LogLevel::Info,
                        DiagCategory::AvSync,
                        format!("Separate AUDIO rendition: {} ({})", audio.name, lang),
                    );
                    if let Some(uri) = &audio.uri {
                        if audio_url.is_none() {
                            if let Ok(u) = resolve_url(&playlist_base, uri) {
                                *audio_url = Some(u);
                            }
                        }
                    }
                }

                *media_url = resolve_url(&playlist_base, &best.uri)?;
                *last_seen_seq = None;
                *announced_estimate = false;

                let (media_body, media_base) = self.fetch_playlist(media_url, 1).await?;
                let media = m3u8_rs::parse_media_playlist_res(&media_body)
                    .map_err(|e| eyre!("media playlist parse error: {e}"))?;
                let master_text = String::from_utf8_lossy(&body);
                let _ = self
                    .announce_drm_and_renditions(&master_text, &playlist_base, announced_drm)
                    .await;
                self.handle_media(
                    &media,
                    &media_body,
                    &media_base,
                    last_seen_seq,
                    announced_estimate,
                    announced_ll,
                    announced_drm,
                    ll_hls_state,
                    true,
                    linter,
                    vbuf,
                    buffer_clock,
                    audio_url.as_ref(),
                    seen_ads,
                    cached_variants,
                )
                .await
            }
            Playlist::MediaPlaylist(media) => {
                if !*has_master && cached_variants.is_empty() && !*announced_single {
                    self.emit_log(
                        LogLevel::Info,
                        DiagCategory::Abr,
                        "Single media stream (no master playlist)",
                    );
                    *announced_single = true;
                    self.send_event(StreamEvent::Variants(Vec::new()));
                }
                self.handle_media(
                    &media,
                    &body,
                    &playlist_base,
                    last_seen_seq,
                    announced_estimate,
                    announced_ll,
                    announced_drm,
                    ll_hls_state,
                    *has_master,
                    linter,
                    vbuf,
                    buffer_clock,
                    audio_url.as_ref(),
                    seen_ads,
                    cached_variants,
                )
                .await
            }
        }
    }

    pub(super) async fn announce_drm_and_renditions(
        &self,
        text: &str,
        playlist_url: &Url,
        announced: &mut bool,
    ) -> crate::models::DrmInfo {
        let mut drm = scan_drm_keys(text);
        if let Ok(mut slot) = self.last_drm.lock() {
            // The AES-128 segment probe fetches the key from this copy, so a
            // relative EXT-X-KEY URI must be resolved against the playlist.
            let mut stored = drm.clone();
            stored.key_uri = absolute_key_uri(playlist_url, drm.key_uri.as_deref());
            *slot = stored;
        }
        let rends = scan_media_renditions(text);
        if *announced {
            return drm;
        }
        if !drm.present && rends.audio.is_empty() && rends.subtitles.is_empty() {
            return drm;
        }
        *announced = true;
        if drm.present {
            self.emit_log(
                LogLevel::Warn,
                DiagCategory::Drm,
                format!(
                    "{} | method={} keyformat={}",
                    drm.badge,
                    drm.method.as_deref().unwrap_or("-"),
                    drm.key_format.as_deref().unwrap_or("-")
                ),
            );
            if self.probe_drm {
                self.probe_drm_license(&mut drm, playlist_url).await;
            }
        }
        for a in &rends.audio {
            self.emit_log(
                LogLevel::Info,
                DiagCategory::AvSync,
                format!("AUDIO rendition: {a}"),
            );
        }
        for s in &rends.subtitles {
            self.emit_log(
                LogLevel::Info,
                DiagCategory::Info,
                format!("SUBTITLES: {s}"),
            );
        }
        drm
    }
    #[allow(clippy::too_many_arguments, clippy::too_many_lines)] // one media playlist refresh; the loop state it updates is passed in
    pub(super) async fn handle_media(
        &self,
        media: &m3u8_rs::MediaPlaylist,
        raw_body: &[u8],
        media_url: &Url,
        last_seen_seq: &mut Option<u64>,
        announced_estimate: &mut bool,
        announced_ll: &mut bool,
        announced_drm: &mut bool,
        ll_hls_state: &mut LlHlsBlockingState,
        has_master: bool,
        linter: &mut SpecLinter,
        vbuf: &mut VirtualBuffer,
        buffer_clock: &mut Instant,
        audio_url: Option<&Url>,
        seen_ads: &mut HashSet<String>,
        variants: &mut Vec<AbrVariant>,
    ) -> Result<u64> {
        let now = Instant::now();
        ll_hls_state.ended = media.end_list;
        let window_segments = media.segments.len() as u32;
        let window_secs: f64 = media.segments.iter().map(|s| f64::from(s.duration)).sum();
        let has_pdt = media.segments.iter().any(|s| s.program_date_time.is_some());

        let estimated_ms = if media.target_duration > 0 {
            media
                .target_duration
                .saturating_mul(HLS_LIVE_EDGE_SEGMENTS)
                .saturating_mul(1000)
        } else if window_secs > 0.0 && window_segments > 0 {
            let avg = window_secs / f64::from(window_segments);
            (avg * HLS_LIVE_EDGE_SEGMENTS as f64 * 1000.0).round() as u64
        } else {
            0
        };

        let refresh_interval_ms = linter.on_playlist_refresh(
            media.media_sequence,
            media.target_duration,
            media.segments.len(),
            now,
        );

        let raw_text = String::from_utf8_lossy(raw_body);
        let ll = scan_ll_hls(&raw_text);
        linter.lint_ll_hls(&ll);
        ll_hls_state.is_ll_hls = ll.is_ll_hls;
        if ll.can_block_reload {
            ll_hls_state.can_block_reload = true;
        }
        if ll.is_ll_hls {
            ll_hls_state.part_interval_ms = Some(ll.poll_interval_ms());
        }
        if !media.segments.is_empty() || ll.is_ll_hls {
            let (next_msn, next_part) =
                next_blocking_targets(media.media_sequence, media.segments.len(), ll.part_count);
            ll_hls_state.blocking_msn = Some(next_msn);
            ll_hls_state.blocking_part = next_part;
        }

        let mut ll_meta = ll.clone();
        if let Some(hint_uri) = ll.preload_hint_uri.clone() {
            if let Ok(abs) = resolve_url(media_url, &hint_uri) {
                match self
                    .probe_ll_hls_hint(
                        abs.as_str(),
                        ll.preload_byterange_offset,
                        ll.preload_byterange_length,
                    )
                    .await
                {
                    Ok(probe) => {
                        ll_meta.preload_hint_fetched = true;
                        ll_meta.last_part_transfer_kbps = Some(probe.transfer_kbps);
                        let part_dur = ll
                            .last_part_duration_secs
                            .or(ll.part_target_secs)
                            .unwrap_or(0.33);
                        let part_metrics = crate::models::LlHlsPartMetrics {
                            part_sequence: ll_meta.last_part_sequence.unwrap_or(0),
                            ttfb_ms: probe.ttfb_ms,
                            download_ms: probe.download_ms,
                            part_duration_secs: part_dur,
                            part_dl_duration_ratio:
                                crate::models::LlHlsPartMetrics::compute_part_rtf(
                                    probe.download_ms,
                                    part_dur,
                                ),
                            transfer_kbps: Some(probe.transfer_kbps),
                        };
                        let rtf_line = part_metrics
                            .part_dl_duration_ratio
                            .map_or_else(|| "-".into(), |r| format!("{r:.2}"));
                        if let Some(ratio) = part_metrics.part_dl_duration_ratio {
                            if ratio > 1.0 {
                                self.send_event(StreamEvent::Finding(
                                    DiagnosticFinding::with_reason_code(
                                        DiagCategory::LlHls,
                                        DiagSeverity::Warn,
                                        "PART_RTF_STALL",
                                        format!(
                                            "LL-HLS part RTF {ratio:.2} > 1.0 (part seq={})",
                                            part_metrics.part_sequence
                                        ),
                                        DiagnosticReasonCode::ErrPartRtfStall,
                                    ),
                                ));
                            }
                        }
                        self.send_event(StreamEvent::LlHlsPart(part_metrics));
                        self.emit_log(
                            LogLevel::Info,
                            DiagCategory::LlHls,
                            format!(
                                "PART/HINT probe | seq={} | ttfb={}ms | dl={}ms | rtf={rtf_line} | {:.0} kbps | {}",
                                ll_meta.last_part_sequence.unwrap_or(0),
                                probe.ttfb_ms,
                                probe.download_ms,
                                probe.transfer_kbps,
                                ll_hls_probe_range(
                                    ll.preload_byterange_offset,
                                    ll.preload_byterange_length
                                )
                            ),
                        );
                    }
                    Err(err) => {
                        self.emit_log(
                            LogLevel::Warn,
                            DiagCategory::LlHls,
                            format!("PRELOAD-HINT probe failed: {err:#}"),
                        );
                    }
                }
            }
        }

        if ll.is_ll_hls && !*announced_ll {
            *announced_ll = true;
            let target = ll
                .part_target_secs
                .map_or_else(|| "n/a".into(), |s| format!("{s:.3}s"));
            self.emit_log(
                LogLevel::Info,
                DiagCategory::LlHls,
                format!(
                    "LL-HLS detected | PART-TARGET={target} | parts={} | preload-hint={} | next _HLS_msn={:?} _HLS_part={:?}",
                    ll.part_count,
                    ll.has_preload_hint,
                    ll_hls_state.blocking_msn,
                    ll_hls_state.blocking_part
                ),
            );
        } else if ll.is_ll_hls {
            self.emit_log(
                LogLevel::Info,
                DiagCategory::LlHls,
                format!(
                    "parts={} part-target={}s preload={} fetched={}",
                    ll.part_count,
                    ll.part_target_secs.unwrap_or(0.0),
                    ll.has_preload_hint,
                    ll_meta.preload_hint_fetched
                ),
            );
        }

        let renditions = scan_media_renditions(&raw_text);
        let drm = self
            .announce_drm_and_renditions(&raw_text, media_url, announced_drm)
            .await;

        self.send_event(StreamEvent::PlaylistMeta(PlaylistMeta {
            media_sequence: media.media_sequence,
            target_duration: media.target_duration,
            url: media_url.to_string(),
            window_segments,
            window_secs,
            has_pdt,
            has_master_playlist: has_master,
            refresh_interval_ms,
            ll_hls: ll_meta,
            ll_dash: LlDashInfo::default(),
            drm,
            renditions,
        }));

        for ad in
            extract_ad_signals_near_live_edge(&raw_text, AD_SCAN_LIVE_EDGE_SEGMENTS, Utc::now())
        {
            if ad.kind.starts_with("CUE-OUT") {
                seen_ads.remove("cue-in");
            }
            if ad.kind == "CUE-IN" {
                seen_ads.retain(|k| !k.starts_with("cont:") && !k.starts_with("out:"));
                if let Ok(mut slot) = self.last_active_ad.lock() {
                    *slot = None;
                }
            }
            let key = ad_log_key(&ad);
            if let Some(problem) = &ad.scte35_crc_error {
                self.report_scte35_crc("HLS", &key, problem);
            }
            if seen_ads.insert(key) {
                let line = ad
                    .scte35_binary
                    .clone()
                    .unwrap_or_else(|| ad.summary.clone());
                self.emit_log(LogLevel::Warn, DiagCategory::Ad, line);
            }
            if ad.active {
                if let Ok(mut slot) = self.last_active_ad.lock() {
                    *slot = Some(ad.clone());
                }
            }
            self.send_event(StreamEvent::AdBreak(ad));
        }

        if media.end_list {
            // No live edge, so live latency does not apply.
            self.send_event(StreamEvent::Latency(LatencyState::Unknown));
        } else if !has_pdt {
            self.send_event(StreamEvent::Latency(LatencyState::Estimated(estimated_ms)));
            if !*announced_estimate {
                let secs = estimated_ms as f64 / 1000.0;
                self.emit_log(
                    LogLevel::Info,
                    DiagCategory::Info,
                    format!(
                        "No PDT - estimated latency ~{secs:.2}s (target×{HLS_LIVE_EDGE_SEGMENTS})"
                    ),
                );
                *announced_estimate = true;
            }
        }

        if let Some(audio) = audio_url {
            self.check_av_drift(
                audio,
                media.media_sequence,
                window_secs,
                media.target_duration,
            )
            .await;
        }

        if media.segments.is_empty() {
            self.emit_log(
                LogLevel::Warn,
                DiagCategory::Segment,
                "Media playlist returned an empty segment list",
            );
            return Ok(media.target_duration);
        }

        let base_seq = media.media_sequence;
        let start_idx = match *last_seen_seq {
            None => media.segments.len().saturating_sub(1),
            Some(last) => {
                let next = last.saturating_add(1);
                if next < base_seq {
                    let jump = base_seq.saturating_sub(last);
                    if jump > MEDIA_SEQ_GAP_TOLERANCE {
                        self.emit_log(
                            LogLevel::Warn,
                            DiagCategory::Rfc,
                            format!(
                                "Media sequence slid forward ({last} → {base_seq}); realigning to live edge"
                            ),
                        );
                    }
                    media.segments.len().saturating_sub(1)
                } else {
                    let offset = (next - base_seq) as usize;
                    if offset >= media.segments.len() {
                        return Ok(media.target_duration);
                    }
                    offset
                }
            }
        };

        for (i, segment) in media.segments.iter().enumerate().skip(start_idx) {
            let seq = base_seq + i as u64;
            match self
                .process_segment(
                    media_url,
                    segment,
                    seq,
                    (!media.end_list).then_some(estimated_ms),
                    linter,
                    vbuf,
                    buffer_clock,
                    variants,
                )
                .await
            {
                Ok(()) => {
                    linter.on_new_segment(
                        seq,
                        segment.duration,
                        media.target_duration,
                        segment.discontinuity,
                        media.discontinuity_sequence,
                        Instant::now(),
                    );
                    *last_seen_seq = Some(seq);
                }
                Err(err) => {
                    let message = format!("Segment {seq} download failed: {err:#}");
                    self.send_event(StreamEvent::RequestFailure {
                        http_status: err
                            .downcast_ref::<super::ProbeHttpError>()
                            .map(|e| e.0)
                            .or_else(|| {
                                err.downcast_ref::<reqwest::Error>()
                                    .and_then(reqwest::Error::status)
                                    .map(|code| code.as_u16())
                            }),
                        message: message.clone(),
                    });
                    self.emit_log(LogLevel::Warn, DiagCategory::Segment, message);
                    // Do not advance last_seen_seq - retry this seq on the next cycle.
                }
            }
        }

        Ok(media.target_duration)
    }

    pub(super) async fn check_av_drift(
        &self,
        audio_url: &Url,
        video_seq: u64,
        video_window: f64,
        target_duration: u64,
    ) {
        match self.fetch_bytes(audio_url.as_str()).await {
            Ok(body) => match m3u8_rs::parse_media_playlist_res(&body) {
                Ok(audio) => {
                    let audio_window: f64 =
                        audio.segments.iter().map(|s| f64::from(s.duration)).sum();
                    let seq_delta = (audio.media_sequence as i64 - video_seq as i64).unsigned_abs();
                    let dur_delta = (audio_window - video_window).abs();
                    if seq_delta > 2 || dur_delta > target_duration as f64 {
                        self.emit_log(
                            LogLevel::Warn,
                            DiagCategory::AvSync,
                            format!(
                                "A/V drift: video seq={video_seq} window={video_window:.1}s | audio seq={} window={audio_window:.1}s | Δseq={seq_delta} Δdur={dur_delta:.1}s",
                                audio.media_sequence
                            ),
                        );
                    }
                }
                Err(e) => {
                    self.emit_log(
                        LogLevel::Warn,
                        DiagCategory::AvSync,
                        format!("Audio playlist parse error: {e}"),
                    );
                }
            },
            Err(e) => {
                self.emit_log(
                    LogLevel::Warn,
                    DiagCategory::AvSync,
                    format!("Audio playlist fetch failed: {e:#}"),
                );
            }
        }
    }
    pub(super) async fn probe_ll_hls_hint(
        &self,
        url: &str,
        offset: Option<u64>,
        length: Option<u64>,
    ) -> Result<LlHlsProbeStats> {
        if local_path_from_url(url).is_some() {
            return Ok(LlHlsProbeStats::default());
        }
        let range = ll_hls_probe_range(offset, length);
        let started = Instant::now();
        let response = self
            .client
            .get(url)
            .header(RANGE, range)
            .send()
            .await
            .wrap_err_with(|| format!("LL-HLS hint probe failed: {}", redact_url(url)))?;
        let status = response.status();
        let code = status.as_u16();
        if !(status.is_success() || code == 206) {
            return Err(eyre!("LL-HLS hint HTTP {status} - {}", redact_url(url)));
        }
        let max_read = length.map_or(65536, |l| l as usize).clamp(512, 65536);
        let mut stream = response.bytes_stream();
        let mut buf = Vec::new();
        let mut ttfb_ms = None::<u64>;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.wrap_err("LL-HLS part stream read error")?;
            if ttfb_ms.is_none() {
                ttfb_ms = Some(crate::engine::num::millis(started.elapsed()));
            }
            if buf.len().saturating_add(chunk.len()) > max_read {
                break;
            }
            buf.extend_from_slice(&chunk);
        }
        let download_ms = started.elapsed().as_millis().max(1) as u64;
        let bytes = buf.len() as u64;
        let transfer_kbps = (bytes as f64 * 8.0) / download_ms as f64;
        Ok(LlHlsProbeStats {
            transfer_kbps,
            ttfb_ms: ttfb_ms.unwrap_or(download_ms),
            download_ms,
            transferred_bytes: bytes,
        })
    }
}

/// Resolve an `EXT-X-KEY` URI against the playlist URL. Absolute URIs and
/// URIs that do not resolve are returned unchanged.
fn absolute_key_uri(playlist_url: &Url, uri: Option<&str>) -> Option<String> {
    let uri = uri?;
    Some(resolve_url(playlist_url, uri).map_or_else(|_| uri.to_string(), |u| u.to_string()))
}

pub fn collect_variants(variants: &[VariantStream], base: &Url) -> Vec<AbrVariant> {
    let mut out = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    for v in variants {
        if v.is_i_frame || v.uri.is_empty() {
            continue;
        }

        let resolved = resolve_url(base, &v.uri).map_or_else(|_| v.uri.clone(), |u| u.to_string());

        if seen.contains(&resolved) {
            continue;
        }
        seen.insert(resolved.clone());

        let resolution = v.resolution.map(|r| format!("{}x{}", r.width, r.height));

        out.push(AbrVariant {
            bandwidth: v.bandwidth,
            resolution,
            codecs: v.codecs.clone(),
            frame_rate: v.frame_rate,
            uri: resolved,
            selected: false,
            from_wire: false,
            mismatch: None,
        });
    }

    out.sort_by_key(|a| std::cmp::Reverse(a.bandwidth));
    out
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use m3u8_rs::{Resolution, VariantStream};
    use url::Url;

    use super::super::test_support::{
        logs, poller, rules, run_for, spawn_server, ts_packet, Canned,
    };
    use super::{absolute_key_uri, collect_variants};
    use crate::models::{StreamEvent, StreamStatusKind};

    const HLS: &str = "application/vnd.apple.mpegurl";

    fn variant(uri: &str, bandwidth: u64, iframe: bool) -> VariantStream {
        VariantStream {
            is_i_frame: iframe,
            uri: uri.into(),
            bandwidth,
            resolution: Some(Resolution {
                width: 1280,
                height: 720,
            }),
            ..VariantStream::default()
        }
    }

    #[test]
    fn key_uri_resolves_against_the_playlist() {
        let base = Url::parse("https://cdn.example/live/720/index.m3u8").unwrap();
        assert_eq!(
            absolute_key_uri(&base, Some("key.bin")).as_deref(),
            Some("https://cdn.example/live/720/key.bin")
        );
        assert_eq!(
            absolute_key_uri(&base, Some("../keys/k1")).as_deref(),
            Some("https://cdn.example/live/keys/k1")
        );
        assert_eq!(
            absolute_key_uri(&base, Some("https://keys.example/k")).as_deref(),
            Some("https://keys.example/k")
        );
        assert_eq!(
            absolute_key_uri(&base, Some("skd://asset-1")).as_deref(),
            Some("skd://asset-1")
        );
        assert_eq!(absolute_key_uri(&base, None), None);
    }

    #[test]
    fn variants_resolve_dedupe_and_sort_by_bandwidth() {
        let base = Url::parse("https://cdn.example/live/master.m3u8").unwrap();
        let out = collect_variants(
            &[
                variant("low.m3u8", 800_000, false),
                variant("high.m3u8", 4_000_000, false),
                variant("iframe.m3u8", 100_000, true),
                variant("", 1_000, false),
                variant("low.m3u8", 800_000, false),
            ],
            &base,
        );
        let uris: Vec<_> = out.iter().map(|v| v.uri.as_str()).collect();
        assert_eq!(
            uris,
            [
                "https://cdn.example/live/high.m3u8",
                "https://cdn.example/live/low.m3u8"
            ]
        );
        assert_eq!(out[0].resolution.as_deref(), Some("1280x720"));
        assert!(out.iter().all(|v| !v.selected && !v.from_wire));
    }

    #[tokio::test]
    async fn drm_announcement_stores_an_absolute_key_uri() {
        let (p, mut rx) = poller("https://cdn.example/live/index.m3u8", true);
        let playlist = Url::parse("https://cdn.example/live/index.m3u8").unwrap();
        let text = "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"keys/k.bin\"\n#EXTINF:2,\ns.ts\n";
        let mut announced = false;
        let drm = p
            .announce_drm_and_renditions(text, &playlist, &mut announced)
            .await;
        assert!(drm.present);
        assert!(announced);
        let stored = p.last_drm.lock().unwrap().clone();
        assert_eq!(
            stored.key_uri.as_deref(),
            Some("https://cdn.example/live/keys/k.bin")
        );
        let events = super::super::test_support::drain(&mut rx);
        assert!(logs(&events).iter().any(|m| m.contains("AES-128")));
        // A second call does not announce again.
        let _ = p
            .announce_drm_and_renditions(text, &playlist, &mut announced)
            .await;
        assert!(super::super::test_support::drain(&mut rx).is_empty());
    }

    #[tokio::test]
    async fn media_playlist_segment_is_probed() {
        let routes = HashMap::from([
            (
                "/index.m3u8",
                Canned::ok(
                    "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:41\n#EXTINF:2.0,\nseg41.ts\n",
                    HLS,
                ),
            ),
            ("/seg41.ts", Canned::ok(ts_packet().repeat(4), "video/mp2t")),
        ]);
        let (addr, log, srv) = spawn_server(routes).await;
        let (p, rx) = poller(&format!("http://{addr}/index.m3u8"), true);
        let events = run_for(p, rx, 1200).await;
        srv.abort();
        let seg = events.iter().find_map(|e| match e {
            StreamEvent::Segment(s) => Some(s.clone()),
            _ => None,
        });
        let seg = seg.expect("a Segment event");
        assert_eq!(seg.media_sequence, 41);
        assert!((seg.duration_secs - 2.0).abs() < f32::EPSILON);
        assert!(events.iter().any(|e| matches!(
            e,
            StreamEvent::Status(s) if s.kind == StreamStatusKind::Live && s.message == "Live"
        )));
        // The segment is fetched once even though the playlist is polled again.
        let seg_hits = log
            .lock()
            .unwrap()
            .iter()
            .filter(|(p, _)| p == "/seg41.ts")
            .count();
        assert_eq!(seg_hits, 1);
    }

    #[tokio::test]
    async fn master_playlist_selects_the_highest_variant() {
        let routes = HashMap::from([
            (
                "/master.m3u8",
                Canned::ok(
                    "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=640x360\nlow/index.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=3000000,RESOLUTION=1280x720\nhigh/index.m3u8\n",
                    HLS,
                ),
            ),
            (
                "/high/index.m3u8",
                Canned::ok(
                    "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:1\n#EXTINF:2.0,\ns1.ts\n",
                    HLS,
                ),
            ),
            ("/high/s1.ts", Canned::ok(ts_packet(), "video/mp2t")),
        ]);
        let (addr, log, srv) = spawn_server(routes).await;
        let (p, rx) = poller(&format!("http://{addr}/master.m3u8"), true);
        let events = run_for(p, rx, 1200).await;
        srv.abort();
        let variants = events.iter().find_map(|e| match e {
            StreamEvent::Variants(v) if v.len() == 2 => Some(v.clone()),
            _ => None,
        });
        let variants = variants.expect("Variants event with both renditions");
        assert_eq!(variants[0].bandwidth, 3_000_000);
        let paths: Vec<String> = log.lock().unwrap().iter().map(|(p, _)| p.clone()).collect();
        assert!(paths.iter().any(|p| p == "/high/index.m3u8"), "{paths:?}");
        assert!(!paths.iter().any(|p| p == "/low/index.m3u8"), "{paths:?}");
        assert!(events.iter().any(|e| matches!(e, StreamEvent::Segment(_))));
    }

    #[tokio::test]
    async fn ll_hls_uses_blocking_reload_and_probes_parts() {
        let media = "#EXTM3U\n#EXT-X-VERSION:6\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:1\n#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK=0.5\n#EXT-X-PART-INF:PART-TARGET=0.5\n#EXT-X-PART:DURATION=0.5,URI=\"p0.m4s\"\n#EXT-X-PRELOAD-HINT:TYPE=PART,URI=\"p1.m4s\"\n#EXTINF:2.0,\ns1.m4s\n";
        let routes = HashMap::from([
            ("/ll.m3u8", Canned::ok(media, HLS)),
            ("*", Canned::ok(vec![0u8; 64], "video/mp4")),
        ]);
        let (addr, log, srv) = spawn_server(routes).await;
        let (p, rx) = poller(&format!("http://{addr}/ll.m3u8"), true);
        let events = run_for(p, rx, 1500).await;
        srv.abort();
        assert!(events
            .iter()
            .any(|e| matches!(e, StreamEvent::LlHlsPart(_))));
        let blocking =
            log.lock().unwrap().iter().any(|(p, q)| {
                p == "/ll.m3u8" && q.as_deref().is_some_and(|q| q.contains("_HLS_msn="))
            });
        assert!(blocking, "expected a blocking playlist reload");
    }

    #[tokio::test]
    async fn missing_media_playlist_reports_an_error() {
        let routes = HashMap::from([("/gone.m3u8", Canned::status(404))]);
        let (addr, _log, srv) = spawn_server(routes).await;
        let (p, rx) = poller(&format!("http://{addr}/gone.m3u8"), true);
        let events = run_for(p, rx, 800).await;
        srv.abort();
        assert!(events
            .iter()
            .any(|e| matches!(e, StreamEvent::Error(m) if m.contains("404"))));
        assert!(events.iter().any(|e| matches!(
            e,
            StreamEvent::Status(s) if s.kind == StreamStatusKind::Error
        )));
    }

    #[tokio::test]
    async fn ended_playlist_does_not_report_an_origin_stall() {
        let routes = HashMap::from([
            (
                "/vod.m3u8",
                Canned::ok(
                    "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:0\n#EXTINF:1.0,\ns0.ts\n#EXT-X-ENDLIST\n",
                    HLS,
                ),
            ),
            ("/s0.ts", Canned::ok(ts_packet(), "video/mp2t")),
        ]);
        let (addr, _log, srv) = spawn_server(routes).await;
        let (p, rx) = poller(&format!("http://{addr}/vod.m3u8"), true);
        let events = run_for(p, rx, 2500).await;
        srv.abort();
        assert!(
            !rules(&events).iter().any(|r| r == "ORIGIN_STALL"),
            "{:?}",
            rules(&events)
        );
    }

    fn redirect(to: &'static str) -> Canned {
        Canned {
            status: 302,
            body: Vec::new(),
            content_type: "text/plain",
            headers: vec![("location", to)],
        }
    }

    fn paths(log: &super::super::test_support::RequestLog) -> Vec<String> {
        log.lock().unwrap().iter().map(|(p, _)| p.clone()).collect()
    }

    #[tokio::test]
    async fn segments_resolve_against_the_redirected_media_playlist() {
        let routes = HashMap::from([
            ("/edge/live.m3u8", redirect("/origin/v1/live.m3u8")),
            (
                "/origin/v1/live.m3u8",
                Canned::ok(
                    "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:5\n#EXTINF:2.0,\nseg5.ts\n",
                    HLS,
                ),
            ),
            ("/origin/v1/seg5.ts", Canned::ok(ts_packet().repeat(4), "video/mp2t")),
        ]);
        let (addr, log, srv) = spawn_server(routes).await;
        let (p, rx) = poller(&format!("http://{addr}/edge/live.m3u8"), true);
        let events = run_for(p, rx, 1200).await;
        srv.abort();
        let seen = paths(&log);
        assert!(seen.iter().any(|p| p == "/origin/v1/seg5.ts"), "{seen:?}");
        assert!(!seen.iter().any(|p| p == "/edge/seg5.ts"), "{seen:?}");
        assert!(events.iter().any(
            |e| matches!(e, StreamEvent::Segment(s) if s.http_status == 206 || s.http_status == 200)
        ));
    }

    #[tokio::test]
    async fn variants_resolve_against_the_redirected_master_playlist() {
        let routes = HashMap::from([
            ("/edge/master.m3u8", redirect("/origin/master.m3u8")),
            (
                "/origin/master.m3u8",
                Canned::ok(
                    "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=800000\nlow/index.m3u8\n",
                    HLS,
                ),
            ),
            ("/origin/low/index.m3u8", redirect("/cache/low/index.m3u8")),
            (
                "/cache/low/index.m3u8",
                Canned::ok(
                    "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:1\n#EXTINF:2.0,\nseg1.ts\n",
                    HLS,
                ),
            ),
            ("/cache/low/seg1.ts", Canned::ok(ts_packet().repeat(4), "video/mp2t")),
        ]);
        let (addr, log, srv) = spawn_server(routes).await;
        let (p, rx) = poller(&format!("http://{addr}/edge/master.m3u8"), true);
        let events = run_for(p, rx, 1200).await;
        srv.abort();
        let seen = paths(&log);
        assert!(
            seen.iter().any(|p| p == "/origin/low/index.m3u8"),
            "{seen:?}"
        );
        assert!(seen.iter().any(|p| p == "/cache/low/seg1.ts"), "{seen:?}");
        assert!(events.iter().any(|e| matches!(e, StreamEvent::Segment(_))));
    }

    /// `streamtop scte35` example with its `CRC_32` intact, and with the last
    /// CRC byte changed.
    const GOOD_SCTE35: &str =
        "/DAvAAAAAAAA///wFAVIAACPf+/+c2nALv4AUsz1AAAAAAAKAAhDVUVJAAABNWLbowo=";
    const BAD_SCTE35: &str = "/DAvAAAAAAAA///wFAVIAACPf+/+c2nALv4AUsz1AAAAAAAKAAhDVUVJAAABNWLbowA=";

    async fn scte35_events(payload: &str) -> Vec<StreamEvent> {
        let playlist = format!(
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:1\n#EXT-OATCLS-SCTE35:{payload}\n#EXTINF:2.0,\nseg1.ts\n"
        );
        let routes = HashMap::from([
            ("/live.m3u8", Canned::ok(playlist, HLS)),
            ("*", Canned::ok(ts_packet().repeat(4), "video/mp2t")),
        ]);
        let (addr, _log, srv) = spawn_server(routes).await;
        let (p, rx) = poller(&format!("http://{addr}/live.m3u8"), false);
        let events = run_for(p, rx, 1500).await;
        srv.abort();
        events
    }

    #[tokio::test]
    async fn bad_scte35_crc_in_a_live_tag_warns_once() {
        let events = scte35_events(BAD_SCTE35).await;
        let crc_findings = rules(&events).iter().filter(|r| *r == "SCTE35_CRC").count();
        assert_eq!(crc_findings, 1, "{:?}", rules(&events));
        // The marker is still reported, and the stream stays live.
        assert!(events.iter().any(|e| matches!(
            e,
            StreamEvent::AdBreak(ad) if ad.scte35_crc_error.as_deref().is_some_and(|m| m.contains("mismatch"))
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            StreamEvent::Status(s) if s.kind == StreamStatusKind::Live
        )));
    }

    #[tokio::test]
    async fn good_scte35_crc_in_a_live_tag_is_quiet() {
        let events = scte35_events(GOOD_SCTE35).await;
        assert!(!rules(&events).iter().any(|r| r == "SCTE35_CRC"));
        assert!(events.iter().any(|e| matches!(
            e,
            StreamEvent::AdBreak(ad) if ad.scte35_binary.is_some() && ad.scte35_crc_error.is_none()
        )));
    }
}
