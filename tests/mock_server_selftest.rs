//! Self-tests for the mock server in `tests/mock_server`. They live in their
//! own test binary so they run once, not once per test binary that uses the
//! server.

mod mock_server;

use std::time::Duration;

use mock_server::{MockScenario, MockStreamServer};

#[tokio::test]
async fn mock_hls_serves_manifest() {
    let server = MockStreamServer::start_hls().await;
    let url = format!("{}/live.m3u8", server.base_url);
    let client = reqwest::Client::new();
    let body = client
        .get(&url)
        .send()
        .await
        .expect("get")
        .text()
        .await
        .expect("text");
    assert!(body.contains("#EXTM3U"));
}

#[tokio::test]
async fn mock_stall_delays_response() {
    let server = MockStreamServer::start_with(MockScenario::Stall { delay_ms: 200 }).await;
    let url = format!("{}/live.m3u8", server.base_url);
    let started = std::time::Instant::now();
    let _ = reqwest::Client::new().get(&url).send().await;
    assert!(started.elapsed() >= Duration::from_millis(180));
}

#[tokio::test]
async fn mock_subtitle_drift_serves_vtt() {
    let server = MockStreamServer::start_with(MockScenario::SubtitleDrift).await;
    let url = format!("{}/sub.vtt", server.base_url);
    let body = reqwest::Client::new()
        .get(&url)
        .send()
        .await
        .expect("get")
        .text()
        .await
        .expect("text");
    assert!(body.contains("00:00:05.000"));
}

#[tokio::test]
async fn mock_corrupt_pssh_segment() {
    let server = MockStreamServer::start_with(MockScenario::CorruptPssh).await;
    let url = format!("{}/init.m4s", server.base_url);
    let bytes = reqwest::Client::new()
        .get(&url)
        .send()
        .await
        .expect("get")
        .bytes()
        .await
        .expect("bytes");
    assert!(bytes.windows(4).any(|w| w == b"pssh"));
}

#[tokio::test]
async fn mock_out_of_order_ll_hls_manifest() {
    let server = MockStreamServer::start_with(MockScenario::OutOfOrderLlHls).await;
    let url = format!("{}/ll.m3u8", server.base_url);
    let body = reqwest::Client::new()
        .get(&url)
        .send()
        .await
        .expect("get")
        .text()
        .await
        .expect("text");
    assert!(body.contains("#EXT-X-PART"));
}

#[tokio::test]
async fn mock_tr101290_serves_broken_ts() {
    let server = MockStreamServer::start_with(MockScenario::Tr101290).await;
    let url = format!("{}/live.m3u8", server.base_url);
    let _ = reqwest::Client::new().get(&url).send().await;
    let seg = format!("{}/seg.ts", server.base_url);
    let bytes = reqwest::Client::new()
        .get(&seg)
        .send()
        .await
        .expect("get")
        .bytes()
        .await
        .expect("bytes");
    assert!(bytes.len() >= 188);
}

#[tokio::test]
async fn mock_range_probe_returns_206() {
    let server = MockStreamServer::start_with(MockScenario::Tr101290).await;
    let url = format!("{}/seg.ts", server.base_url);
    let client = reqwest::Client::new();
    let resp = client
        .get(&url)
        .header("Range", "bytes=0-187")
        .send()
        .await
        .expect("get");
    assert_eq!(resp.status().as_u16(), 206);
}

#[tokio::test]
async fn mock_aes128_playlist_and_key() {
    let server = MockStreamServer::start_with(MockScenario::Aes128Hls).await;
    let client = reqwest::Client::new();
    let pl = client
        .get(format!("{}/live.m3u8", server.base_url))
        .send()
        .await
        .expect("get")
        .text()
        .await
        .expect("text");
    assert!(pl.contains("#EXT-X-KEY:METHOD=AES-128"));
    assert!(pl.contains("URI=\"key.bin\""));
    let key = client
        .get(format!("{}/key.bin", server.base_url))
        .send()
        .await
        .expect("key")
        .bytes()
        .await
        .expect("bytes");
    assert_eq!(key.len(), 16);
}

#[tokio::test]
async fn mock_cdn_redirect_hop() {
    let server = MockStreamServer::start_with(MockScenario::CdnRedirect).await;
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("client");
    let resp = client
        .get(format!("{}/edge.m3u8", server.base_url))
        .send()
        .await
        .expect("get");
    assert_eq!(resp.status().as_u16(), 302);
    let loc = resp
        .headers()
        .get("location")
        .expect("location")
        .to_str()
        .expect("str");
    assert!(loc.contains("origin/live.m3u8"));
}

#[tokio::test]
async fn mock_media_seq_gap_jumps() {
    let server = MockStreamServer::start_with(MockScenario::MediaSeqGap).await;
    let client = reqwest::Client::new();
    let url = format!("{}/live.m3u8", server.base_url);
    let first = client
        .get(&url)
        .send()
        .await
        .expect("get")
        .text()
        .await
        .expect("text");
    let second = client
        .get(&url)
        .send()
        .await
        .expect("get")
        .text()
        .await
        .expect("text");
    let third = client
        .get(&url)
        .send()
        .await
        .expect("get")
        .text()
        .await
        .expect("text");
    assert!(first.contains("#EXT-X-MEDIA-SEQUENCE:1\n"));
    assert!(second.contains("#EXT-X-MEDIA-SEQUENCE:1\n"));
    assert!(third.contains("#EXT-X-MEDIA-SEQUENCE:10"));
}

#[test]
fn tr101290_fixture_has_packets() {
    let b = mock_server::fixtures::tr101290_broken_ts();
    assert!(b.len() >= 188 * 3);
    assert_eq!(b[0], 0x00);
    assert!(b[188..].contains(&0x47));
}

#[test]
fn sei_fixture_has_annex_b() {
    let b = mock_server::fixtures::sei_caption_hdr_ts();
    assert!(b.windows(4).any(|w| w == [0, 0, 0, 1]));
}
