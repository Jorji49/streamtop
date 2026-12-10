//! Pre-built Ratatui widgets; rebuilt on `StreamEvent`, not on draw ticks.

// u64 millisecond, tick and byte counts are converted to f64 for display, ratios and averages; they stay far below 2^52.
#![allow(clippy::cast_precision_loss)]

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Paragraph, Wrap};

use crate::engine::redact::redact_url;
use crate::models::stream::NetworkTiming;
use crate::models::{
    format_dvr_window, format_url_mid_ellipsis, DlToDurState, LatencyState, StreamStatusKind,
};
use crate::ui::app::App;

fn rounded_block(title: impl Into<String>) -> Block<'static> {
    Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(Color::DarkGray))
        .title(title.into())
        .title_style(
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )
}

fn dl_dur_style(state: DlToDurState) -> Style {
    match state {
        DlToDurState::Normal => Style::default().fg(Color::LightGreen),
        DlToDurState::Elevated => Style::default().fg(Color::Yellow),
        DlToDurState::Draining => Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
    }
}

fn status_badge(app: &App) -> (&'static str, Color, Color) {
    match app.status.kind {
        StreamStatusKind::Live if app.active_ad.as_ref().is_some_and(|a| a.active) => {
            ("DAI", Color::White, Color::Magenta)
        }
        StreamStatusKind::Live if app.latency.is_estimated() || !app.uses_pdt() => {
            ("ESTIMATED", Color::Black, Color::Cyan)
        }
        StreamStatusKind::Live => ("LIVE", Color::Black, Color::LightGreen),
        StreamStatusKind::Error => ("ERROR", Color::White, Color::Red),
        StreamStatusKind::Degraded => ("DEGRADED", Color::Black, Color::Yellow),
        StreamStatusKind::Vod => ("VOD", Color::Black, Color::LightBlue),
    }
}

const fn health_colors(score: u8) -> (Color, Color) {
    if score >= 90 {
        (Color::Black, Color::LightGreen)
    } else if score >= 70 {
        (Color::Black, Color::LightYellow)
    } else {
        (Color::White, Color::Red)
    }
}

fn latency_display(state: LatencyState) -> (String, Color) {
    match state {
        LatencyState::Unknown => ("-".into(), Color::DarkGray),
        LatencyState::Estimated(ms) => {
            let secs = ms as f64 / 1000.0;
            (
                format!("estimated ~{secs:.2}s"),
                if ms < 8_000 {
                    Color::Cyan
                } else if ms < 18_000 {
                    Color::LightYellow
                } else {
                    Color::Red
                },
            )
        }
        LatencyState::Measured(ms) => {
            let secs = ms as f64 / 1000.0;
            (
                format!("{secs:.3}s"),
                if ms < 8_000 {
                    Color::LightGreen
                } else if ms < 18_000 {
                    Color::LightYellow
                } else {
                    Color::Red
                },
            )
        }
    }
}

#[derive(Debug)]
pub struct UiRenderCache {
    pub header: Paragraph<'static>,
    pub segment: Paragraph<'static>,
    pub footer_transport: String,
    dirty: bool,
}

impl Default for UiRenderCache {
    fn default() -> Self {
        Self {
            header: Paragraph::new(Vec::<Line<'static>>::new()),
            segment: Paragraph::new(Vec::<Line<'static>>::new()),
            footer_transport: String::new(),
            dirty: true,
        }
    }
}

impl UiRenderCache {
    pub const fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    pub fn rebuild_if_dirty(&mut self, app: &App, url_width: usize) {
        if !self.dirty {
            return;
        }
        self.rebuild(app, url_width);
    }

    pub const fn is_dirty(&self) -> bool {
        self.dirty
    }

    pub fn take_and_rebuild(app: &mut App, url_width: usize) {
        if !app.render_cache.dirty {
            return;
        }
        let mut cache = std::mem::take(&mut app.render_cache);
        cache.rebuild(app, url_width);
        app.render_cache = cache;
    }

    #[allow(clippy::too_many_lines)] // rebuilds every cached line in one pass
    pub fn rebuild(&mut self, app: &App, url_width: usize) {
        self.dirty = false;
        let (latency_text, latency_color) = latency_display(app.latency);
        let (badge_text, badge_fg, badge_back) = status_badge(app);
        let (score_fg, score_back) = health_colors(app.health.score);

        let seq = app
            .last_segment
            .as_ref()
            .map(|s| s.media_sequence.to_string())
            .or_else(|| app.playlist.as_ref().map(|p| p.media_sequence.to_string()))
            .unwrap_or_else(|| "-".into());
        let target = app
            .playlist
            .as_ref()
            .map_or_else(|| "-".into(), |p| format!("{}s", p.target_duration));

        let cdn_badge = app.cdn.last.as_ref().map_or_else(
            || "UNKNOWN".into(),
            crate::models::stream::CdnEdgeInfo::badge,
        );
        let mut cdn_line = app.cdn.hit_ratio_pct().map_or_else(
            || format!("CDN: {cdn_badge}"),
            |pct| {
                format!(
                    "CDN: {cdn_badge}  hit {:.0}% ({}/{})",
                    pct,
                    app.cdn.hits,
                    app.cdn.hits + app.cdn.misses
                )
            },
        );
        if let Some(c) = &app.cdn.last {
            let d = c.edge_detail();
            if !d.is_empty() {
                cdn_line = format!("{cdn_line}  {d}");
            }
        }

        let url = format_url_mid_ellipsis(&redact_url(&app.active_url), url_width);
        let buf = app.buffer.display();
        let buf_color = if app.buffer.stall_risk_pct >= 50 {
            Color::Red
        } else if app.buffer.stall_risk_pct > 0 {
            Color::LightYellow
        } else {
            Color::LightGreen
        };

        let video_fps = app
            .variants
            .iter()
            .find(|v| v.selected)
            .or_else(|| app.variants.first())
            .and_then(|v| v.frame_rate);
        let fps_label = match video_fps {
            Some(f) if f > 0.0 => {
                let s = if (f - f.round()).abs() < 0.05 {
                    format!("{:.0}", f.round())
                } else {
                    format!("{f:.2}")
                };
                format!(" {s} FPS ")
            }
            _ => " - FPS ".into(),
        };
        let (fps_fg, fps_back) = if video_fps.is_some() {
            (Color::Black, Color::LightCyan)
        } else {
            (Color::DarkGray, Color::Black)
        };

        let wire = app.last_segment.as_ref().and_then(|s| s.wire.as_ref());
        let mut status_row2: Vec<Span<'static>> = vec![
            Span::raw(" "),
            Span::styled(
                format!(" {badge_text} "),
                Style::default()
                    .fg(badge_fg)
                    .bg(badge_back)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(" "),
            Span::styled(
                format!(" delivery {:>3} {} ", app.health.score, app.health.label),
                Style::default()
                    .fg(score_fg)
                    .bg(score_back)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(" "),
            Span::styled(
                fps_label,
                Style::default()
                    .fg(fps_fg)
                    .bg(fps_back)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw("  Seq "),
            Span::styled(
                seq,
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw("  Target "),
            Span::styled(
                target,
                Style::default()
                    .fg(Color::LightYellow)
                    .add_modifier(Modifier::BOLD),
            ),
        ];
        if app.dl_dur_hud.is_visible() {
            status_row2.push(Span::raw("  "));
            status_row2.push(Span::styled(
                app.dl_dur_hud.as_str().to_string(),
                dl_dur_style(app.dl_dur_hud.state).add_modifier(Modifier::BOLD),
            ));
        }
        if let Some(w) = wire {
            if let Some(gop) = w.gop_badge() {
                let (gop_fg, gop_back) = if gop == "IDR" {
                    (Color::Black, Color::LightGreen)
                } else {
                    (Color::Black, Color::Yellow)
                };
                status_row2.push(Span::raw(" "));
                status_row2.push(Span::styled(
                    format!(" {gop} "),
                    Style::default()
                        .fg(gop_fg)
                        .bg(gop_back)
                        .add_modifier(Modifier::BOLD),
                ));
            }
            if let Some(audio) = w.audio_badge() {
                status_row2.push(Span::raw(" "));
                status_row2.push(Span::styled(
                    format!(" {audio} "),
                    Style::default()
                        .fg(Color::Black)
                        .bg(Color::LightMagenta)
                        .add_modifier(Modifier::BOLD),
                ));
            }
        }

        let channel_prefix = app
            .channel_name
            .as_deref()
            .map(|n| format!("{n}  "))
            .unwrap_or_default();

        let mut lines = vec![
            Line::from(vec![
                Span::styled(
                    " streamtop ",
                    Style::default()
                        .fg(Color::Black)
                        .bg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw(" "),
                Span::styled(
                    channel_prefix,
                    Style::default()
                        .fg(Color::LightYellow)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(url, Style::default().fg(Color::White)),
            ]),
            Line::from(status_row2),
            Line::from(vec![
                Span::raw(" Latency "),
                Span::styled(
                    latency_text,
                    Style::default()
                        .fg(latency_color)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw("  │  "),
                Span::styled(cdn_line, Style::default().fg(Color::Magenta)),
                Span::raw("  "),
                Span::styled(
                    app.playlist
                        .as_ref()
                        .filter(|p| p.drm.present)
                        .map(|p| format!(" {} ", p.drm.badge))
                        .unwrap_or_default(),
                    Style::default()
                        .fg(Color::White)
                        .bg(Color::DarkGray)
                        .add_modifier(Modifier::BOLD),
                ),
            ]),
            Line::from(vec![
                Span::raw(" "),
                Span::styled(
                    buf,
                    Style::default().fg(buf_color).add_modifier(Modifier::BOLD),
                ),
                app.playlist.as_ref().map_or_else(
                    || Span::raw(String::new()),
                    |p| {
                        Span::styled(
                            format!("  {}", format_dvr_window(p.window_segments, p.window_secs)),
                            Style::default().fg(Color::DarkGray),
                        )
                    },
                ),
            ]),
        ];

        if !app.g2g.is_empty() {
            lines.push(Line::from(vec![
                Span::raw(" "),
                Span::styled(
                    app.g2g.display(),
                    Style::default()
                        .fg(Color::LightMagenta)
                        .add_modifier(Modifier::BOLD),
                ),
            ]));
        }
        if let Some(ad) = &app.active_ad {
            lines.push(Line::from(vec![
                Span::raw(" "),
                Span::styled(
                    format!(" AD {} ", ad.summary),
                    Style::default()
                        .fg(Color::White)
                        .bg(Color::Magenta)
                        .add_modifier(Modifier::BOLD),
                ),
            ]));
        }
        if let Some(pat) = &app.log_filter {
            lines.push(Line::from(vec![
                Span::raw(" "),
                Span::styled(
                    format!(" filter: /{pat}/ "),
                    Style::default()
                        .fg(Color::Black)
                        .bg(Color::LightGreen)
                        .add_modifier(Modifier::BOLD),
                ),
            ]));
        }
        if let Some(ll_badge) = app.playlist.as_ref().and_then(|p| p.ll_hls.header_badge()) {
            lines.push(Line::from(vec![
                Span::raw(" "),
                Span::styled(
                    format!(" {ll_badge} "),
                    Style::default()
                        .fg(Color::Black)
                        .bg(Color::LightCyan)
                        .add_modifier(Modifier::BOLD),
                ),
            ]));
        }
        if let Some(ver) = app.transport.http_version {
            lines.push(Line::from(vec![
                Span::raw(" "),
                Span::styled(
                    format!(" HTTP {} ", ver.as_str()),
                    Style::default()
                        .fg(Color::Black)
                        .bg(Color::LightBlue)
                        .add_modifier(Modifier::BOLD),
                ),
            ]));
        }

        self.footer_transport = app.transport.display_line();
        self.header = Paragraph::new(lines)
            .block(rounded_block(" Status "))
            .wrap(Wrap { trim: true });
        self.segment = build_segment_paragraph(app);
    }
}

fn build_segment_paragraph(app: &App) -> Paragraph<'static> {
    let lines = app.last_segment.as_ref().map_or_else(
        || vec![Line::from(" No segment sample yet…")],
        |seg| {
            let probe = if seg.probed { "range-probe" } else { "full" };
            let size_line = if seg.probed {
                format!(
                    " Declared size  : {:.1} KB (not fully downloaded)",
                    seg.size_bytes as f64 / 1024.0
                )
            } else {
                format!(
                    " Duration/Size  : {:.3}s · {:.1} KB",
                    seg.duration_secs,
                    seg.size_bytes as f64 / 1024.0
                )
            };
            let net = seg.network.as_ref().map_or_else(
                || format!("TTFB: {}ms", seg.ttfb_ms),
                NetworkTiming::display_line,
            );
            let mut lines = vec![
                Line::from(format!(" Media Sequence : {}", seg.media_sequence)),
                Line::from(size_line),
                Line::from(format!(
                    " TTFB / Transfer: {} ms / {} ms ({probe})",
                    seg.ttfb_ms, seg.download_ms
                )),
            ];
            if app.dl_dur_hud.is_visible() {
                lines.push(Line::from(vec![
                    Span::raw(" DL/Dur         : "),
                    Span::styled(
                        app.dl_dur_hud.as_str().to_string(),
                        dl_dur_style(app.dl_dur_hud.state),
                    ),
                ]));
            }
            lines.push(Line::from(Span::styled(
                format!(" {net}"),
                Style::default().fg(Color::Cyan),
            )));
            lines.push(Line::from(format!(
                " Rate / Type    : {} · {}",
                seg.rate_label(),
                seg.container.as_str()
            )));
            lines.push(Line::from(format!(" CDN            : {}", seg.cdn.badge())));
            if let Some(wire) = &seg.wire {
                if let Some(res) = wire.resolution_label() {
                    lines.push(Line::from(format!(
                        " Wire           : {res} · {} fps · {}",
                        wire.frame_rate
                            .map_or_else(|| "-".into(), |f| format!("{f:.2}")),
                        wire.codec.as_deref().unwrap_or("-")
                    )));
                } else if wire.codec.is_some() {
                    lines.push(Line::from(format!(
                        " Wire           : {}",
                        wire.codec.as_deref().unwrap_or("-")
                    )));
                }
                if let Some(gop) = wire.gop_label() {
                    lines.push(Line::from(format!(" GOP            : {gop}")));
                }
                if let Some(audio) = wire.audio_label() {
                    lines.push(Line::from(format!(" Audio          : {audio}")));
                }
            }
            let sei = &app.sei_probe;
            if sei.cea608_present || sei.cea708_present || sei.hdr10_present || sei.hlg_present {
                let mut badges = Vec::new();
                if sei.cea608_present {
                    badges.push("CEA-608");
                }
                if sei.cea708_present {
                    badges.push("CEA-708");
                }
                if sei.hdr10_present {
                    badges.push("HDR10");
                }
                if sei.hlg_present {
                    badges.push("HLG");
                }
                lines.push(Line::from(format!(
                    " SEI/Captions   : {}",
                    badges.join(" · ")
                )));
            }
            lines
        },
    );

    Paragraph::new(lines)
        .block(rounded_block(" Last Segment / Edge "))
        .wrap(Wrap { trim: true })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dirty_flag_cleared_on_rebuild() {
        let mut cache = UiRenderCache {
            dirty: false,
            ..Default::default()
        };
        cache.mark_dirty();
        assert!(cache.is_dirty());
    }

    #[test]
    fn steady_state_skips_rebuild_without_dirty() {
        let mut cache = UiRenderCache {
            dirty: false,
            ..Default::default()
        };
        let footer_before = cache.footer_transport.clone();
        cache.rebuild_if_dirty(&crate::ui::app::App::minimal_for_render_cache_test(), 80);
        assert_eq!(cache.footer_transport, footer_before);
        assert!(!cache.is_dirty());
    }
}
