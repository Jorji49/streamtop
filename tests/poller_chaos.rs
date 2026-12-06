//! Chaos tests: the real `ManifestPoller` against the hermetic mock server in
//! `tests/mock_server` (stalls, slow segments, frozen playlists, sequence
//! gaps, LL-HLS, AES-128 keys, redirects, 5xx and DASH).

mod mock_server;

use std::time::{Duration, Instant};

use mock_server::{MockScenario, MockStreamServer};
use streamtop::engine::poller::ManifestPoller;
use streamtop::models::{StreamEvent, StreamStatusKind};
use tokio::sync::mpsc;

/// Run a poller (150 ms interval, range probes on) for `for_ms` and return
/// every event it sent.
async fn run(server: &MockStreamServer, path: &str, for_ms: u64) -> Vec<StreamEvent> {
    let url = format!("{}{path}", server.base_url);
    let (tx, mut rx) = mpsc::channel(4096);
    let poller = ManifestPoller::new(&url, &[], None, Some(150), true, false, tx).expect("poller");
    let runner = tokio::spawn(poller.run());
    let mut events = Vec::new();
    let deadline = Instant::now() + Duration::from_millis(for_ms);
    while let Ok(Some(ev)) = tokio::time::timeout_at(deadline.into(), rx.recv()).await {
        events.push(ev);
    }
    runner.abort();
    events
}

fn rules(events: &[StreamEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|e| match e {
            StreamEvent::Finding(f) => Some(f.rule.clone()),
            _ => None,
        })
        .collect()
}

fn logs(events: &[StreamEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|e| match e {
            StreamEvent::Log { message, .. } => Some(message.clone()),
            _ => None,
        })
        .collect()
}

fn segments(events: &[StreamEvent]) -> Vec<u64> {
    events
        .iter()
        .filter_map(|e| match e {
            StreamEvent::Segment(s) => Some(s.media_sequence),
            _ => None,
        })
        .collect()
}

fn has_status(events: &[StreamEvent], kind: StreamStatusKind) -> bool {
    events
        .iter()
        .any(|e| matches!(e, StreamEvent::Status(s) if s.kind == kind))
}

#[tokio::test(flavor = "multi_thread")]
async fn normal_hls_goes_live() {
    let server = MockStreamServer::start_hls().await;
    let events = run(&server, "/live.m3u8", 1500).await;
    assert_eq!(segments(&events), [1]);
    assert!(has_status(&events, StreamStatusKind::Live));
    assert!(!events.iter().any(|e| matches!(e, StreamEvent::Error(_))));
}

#[tokio::test(flavor = "multi_thread")]
async fn slow_manifest_breaks_the_refresh_rule() {
    // Every request waits 1.2 s, so reloads come further apart than the
    // 2 s target duration allows.
    let server = MockStreamServer::start_with(MockScenario::Stall { delay_ms: 1200 }).await;
    let events = run(&server, "/live.m3u8", 6000).await;
    assert!(
        rules(&events).iter().any(|r| r == "PLAYLIST_REFRESH"),
        "{:?}",
        rules(&events)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn slow_segments_flag_ttfb_and_drain_risk() {
    let server = MockStreamServer::start_with(MockScenario::SlowSegments { delay_ms: 2500 }).await;
    let events = run(&server, "/live.m3u8", 4500).await;
    let rules = rules(&events);
    assert!(rules.iter().any(|r| r == "TTFB_HIGH"), "{rules:?}");
    assert!(rules.iter().any(|r| r == "RTF_STALL"), "{rules:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn frozen_playlist_reports_an_origin_stall() {
    let server = MockStreamServer::start_with(MockScenario::FrozenPlaylist).await;
    let events = run(&server, "/live.m3u8", 3000).await;
    assert_eq!(segments(&events), [7]);
    assert!(
        rules(&events).iter().any(|r| r == "ORIGIN_STALL"),
        "{:?}",
        rules(&events)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn media_sequence_gap_is_reported() {
    let server = MockStreamServer::start_with(MockScenario::MediaSeqGap).await;
    let events = run(&server, "/live.m3u8", 2000).await;
    assert!(
        rules(&events).iter().any(|r| r == "MEDIA_SEQUENCE_GAP"),
        "{:?}",
        rules(&events)
    );
    let seqs = segments(&events);
    assert!(seqs.contains(&1) && seqs.contains(&10), "{seqs:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn ll_hls_master_uses_blocking_reloads() {
    let server = MockStreamServer::start_with(MockScenario::LlHlsFmp4).await;
    let events = run(&server, "/master.m3u8", 2000).await;
    assert!(events
        .iter()
        .any(|e| matches!(e, StreamEvent::LlHlsPart(_))));
    let requests = server.requests();
    assert!(
        requests.iter().any(|r| r == "/ll/720.m3u8"),
        "highest variant not chosen: {requests:?}"
    );
    assert!(
        requests.iter().any(|r| r.contains("_HLS_msn=")),
        "no blocking reload: {requests:?}"
    );
    assert!(!events.iter().any(|e| matches!(e, StreamEvent::Error(_))));
}

#[tokio::test(flavor = "multi_thread")]
async fn aes128_relative_key_is_fetched_and_decrypts() {
    let server = MockStreamServer::start_with(MockScenario::Aes128Hls).await;
    let events = run(&server, "/live.m3u8", 1500).await;
    assert!(server.requests().iter().any(|r| r == "/key.bin"));
    assert!(!rules(&events).iter().any(|r| r == "AES128_KEY_FETCH"));
    assert!(!logs(&events).iter().any(|m| m.contains("decrypt failed")));
    assert_eq!(segments(&events), [1]);
}

#[tokio::test(flavor = "multi_thread")]
async fn aes128_missing_key_is_a_finding() {
    let server = MockStreamServer::start_with(MockScenario::AesKeyMissing).await;
    let events = run(&server, "/live.m3u8", 1500).await;
    assert!(rules(&events).iter().any(|r| r == "AES128_KEY_FETCH"));
    // The segment is still measured.
    assert_eq!(segments(&events), [1]);
}

#[tokio::test(flavor = "multi_thread")]
async fn aes128_short_key_is_a_finding() {
    let server = MockStreamServer::start_with(MockScenario::AesKeyShort).await;
    let events = run(&server, "/live.m3u8", 1500).await;
    let finding = events.iter().find_map(|e| match e {
        StreamEvent::Finding(f) if f.rule == "AES128_KEY_FETCH" => Some(f.message.clone()),
        _ => None,
    });
    assert!(finding.expect("finding").contains("length 7"));
}

#[tokio::test(flavor = "multi_thread")]
async fn aes128_wrong_key_fails_to_decrypt() {
    let server = MockStreamServer::start_with(MockScenario::AesKeyWrong).await;
    let events = run(&server, "/live.m3u8", 1500).await;
    assert!(
        logs(&events).iter().any(|m| m.contains("decrypt failed")),
        "{:?}",
        logs(&events)
    );
    assert_eq!(segments(&events), [1]);
}

#[tokio::test(flavor = "multi_thread")]
async fn cdn_redirect_is_followed() {
    let server = MockStreamServer::start_with(MockScenario::CdnRedirect).await;
    let events = run(&server, "/edge.m3u8", 1500).await;
    let requests = server.requests();
    assert!(requests.iter().any(|r| r == "/origin/live.m3u8"));
    // The segment URI resolves against the playlist's final URL.
    assert!(
        requests.iter().any(|r| r == "/origin/seg.ts"),
        "{requests:?}"
    );
    assert!(!requests.iter().any(|r| r == "/seg.ts"), "{requests:?}");
    assert_eq!(segments(&events), [1]);
    assert!(has_status(&events, StreamStatusKind::Live));
}

#[tokio::test(flavor = "multi_thread")]
async fn redirect_loop_is_reported_and_retried() {
    let server = MockStreamServer::start_with(MockScenario::RedirectLoop).await;
    let started = Instant::now();
    let events = run(&server, "/loop.m3u8", 3000).await;
    let redirect_errors = events
        .iter()
        .filter(|e| matches!(e, StreamEvent::Error(m) if m.contains("redirect")))
        .count();
    // The poller keeps retrying with backoff instead of stopping.
    assert!(redirect_errors >= 2, "{redirect_errors} redirect errors");
    assert!(has_status(&events, StreamStatusKind::Degraded));
    assert!(has_status(&events, StreamStatusKind::Error));
    assert!(started.elapsed() < Duration::from_secs(10));
}

#[tokio::test(flavor = "multi_thread")]
async fn server_error_at_start_is_reported_and_retried() {
    let server = MockStreamServer::start_with(MockScenario::ServerError).await;
    let events = run(&server, "/live.m3u8", 1500).await;
    let errors = events
        .iter()
        .filter(|e| matches!(e, StreamEvent::Error(m) if m.contains("503")))
        .count();
    assert!(errors >= 3, "{errors} errors");
    // Degraded first, Error after three failures in a row.
    assert!(has_status(&events, StreamStatusKind::Degraded));
    assert!(has_status(&events, StreamStatusKind::Error));
    assert!(logs(&events).iter().any(|m| m.contains("retry in")));
}

#[tokio::test(flavor = "multi_thread")]
async fn startup_outage_recovers_without_a_restart() {
    let server = MockStreamServer::start_with(MockScenario::StartupOutage).await;
    let events = run(&server, "/live.m3u8", 4000).await;
    let first_live = events
        .iter()
        .position(|e| matches!(e, StreamEvent::Status(s) if s.kind == StreamStatusKind::Live && s.message == "Live"))
        .expect("the stream went live after the outage");
    assert!(events[..first_live]
        .iter()
        .any(|e| matches!(e, StreamEvent::Error(m) if m.contains("503"))));
    assert_eq!(segments(&events), [1]);
}

#[tokio::test(flavor = "multi_thread")]
async fn flaky_manifest_degrades_then_recovers() {
    let server = MockStreamServer::start_with(MockScenario::FlakyManifest).await;
    let events = run(&server, "/live.m3u8", 3000).await;
    let first_error = events
        .iter()
        .position(|e| matches!(e, StreamEvent::Error(m) if m.contains("503")))
        .expect("503 reported");
    assert!(has_status(
        &events[first_error..],
        StreamStatusKind::Degraded
    ));
    assert!(
        events[first_error..].iter().any(
            |e| matches!(e, StreamEvent::Status(s) if s.kind == StreamStatusKind::Live && s.message == "Live")
        ),
        "poller did not recover after the 503s"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn dash_live_probes_a_segment() {
    let server = MockStreamServer::start_with(MockScenario::DashLive).await;
    let events = run(&server, "/live.mpd", 1500).await;
    assert!(logs(&events).iter().any(|m| m == "Protocol: DASH"));
    assert_ne!(segments(&events), [] as [u64; 0]);
    assert!(has_status(&events, StreamStatusKind::Live));
}

#[tokio::test(flavor = "multi_thread")]
async fn dash_missing_segments_degrade() {
    let server = MockStreamServer::start_with(MockScenario::DashMissingSegments).await;
    let events = run(&server, "/live.mpd", 1500).await;
    assert!(events.iter().any(|e| matches!(
        e,
        StreamEvent::Status(s) if s.kind == StreamStatusKind::Degraded && s.message.contains("404")
    )));
}
