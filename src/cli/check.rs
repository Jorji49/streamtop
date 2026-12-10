//! `streamtop check`: probe every entry of a playlist and report working and dead ones.

use std::io::{self, Write};
use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

use color_eyre::eyre::{eyre, Result, WrapErr};
use reqwest::Client;

use streamtop::engine::audit::{print_matrix, probe_channels, render_json, ProbeOptions};
use streamtop::engine::check::{alive_m3u, render_report, should_fail, CheckFormat};
use streamtop::engine::playlist_parser::{
    detect_and_parse, looks_like_remote_url, path_to_file_url, ParsedInput,
};
use streamtop::engine::poller::{
    build_http_client, read_file_limited, read_response_bytes_limited,
};
use streamtop::models::{ChannelEntry, MAX_MANIFEST_BYTES};

use super::CheckArgs;

pub async fn run_check(args: CheckArgs) -> Result<ExitCode> {
    if !(args.timeout_secs.is_finite() && args.timeout_secs > 0.0) {
        return Err(eyre!("--timeout must be a positive number of seconds"));
    }
    if args.concurrency == 0 {
        return Err(eyre!("--concurrency must be at least 1"));
    }
    let client = build_http_client(&args.headers, args.user_agent.as_deref())?;
    let (origin, body, content_type) = load_input(&client, &args.input).await?;
    let parsed = detect_and_parse(&origin, &body, content_type.as_deref())
        .wrap_err("failed to detect input type (HLS / DASH / IPTV / catalog)")?;
    let (origin, channels) = match parsed {
        ParsedInput::IptvChannels { origin, channels } => (origin, channels),
        ParsedInput::SingleStream { origin, url } => {
            let name = url
                .rsplit('/')
                .next()
                .filter(|s| !s.is_empty())
                .unwrap_or("stream")
                .to_string();
            let entry = ChannelEntry {
                name,
                url,
                group: None,
                logo: None,
                tvg_id: None,
            };
            (origin, vec![entry])
        }
    };
    if channels.is_empty() {
        return Err(eyre!("playlist has no entries"));
    }

    eprintln!(
        "streamtop check: {} entries, {} workers, {}s timeout",
        channels.len(),
        args.concurrency,
        args.timeout_secs
    );
    let opts = ProbeOptions {
        concurrency: args.concurrency,
        timeout: Some(Duration::from_secs_f64(args.timeout_secs)),
    };
    let report = probe_channels(
        &origin,
        channels.clone(),
        &args.headers,
        args.user_agent.as_deref(),
        opts,
    )
    .await?;

    match render_report(&report, args.format)? {
        None => {
            print_matrix(&report);
            if let Some(path) = &args.output {
                std::fs::write(path, render_json(&report)?)
                    .wrap_err_with(|| format!("write {}", path.display()))?;
                eprintln!("Wrote {}", path.display());
            }
        }
        Some(text) => {
            if let Some(path) = &args.output {
                std::fs::write(path, text).wrap_err_with(|| format!("write {}", path.display()))?;
                eprintln!("Wrote {}", path.display());
            } else {
                let mut out = io::stdout().lock();
                out.write_all(text.as_bytes())?;
                if !text.ends_with('\n') {
                    writeln!(out)?;
                }
            }
        }
    }
    if args.format != CheckFormat::Table {
        eprintln!(
            "{} entries: {} live, {} vod, {} dead, {} stall",
            report.total, report.live, report.vod, report.errors, report.stalls
        );
    }
    if let Some(path) = &args.alive_out {
        std::fs::write(path, alive_m3u(&channels, &report, args.strict))
            .wrap_err_with(|| format!("write {}", path.display()))?;
        eprintln!("Wrote {}", path.display());
    }

    Ok(if args.fail_on_dead && should_fail(&report, args.strict) {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    })
}

/// Fetch a URL or read a local file. Returns the origin, the body and the
/// HTTP Content-Type when there is one.
pub async fn load_input(client: &Client, input: &str) -> Result<(String, Vec<u8>, Option<String>)> {
    if looks_like_remote_url(input) {
        let response = client
            .get(input)
            .timeout(Duration::from_secs(30))
            .send()
            .await
            .wrap_err_with(|| format!("failed to fetch {input}"))?;
        let status = response.status();
        if !status.is_success() {
            return Err(streamtop::engine::poller::ProbeHttpError(status.as_u16())).wrap_err_with(
                || {
                    format!(
                        "manifest HTTP {status} - {}",
                        streamtop::engine::redact::redact_url(input)
                    )
                },
            );
        }
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(std::string::ToString::to_string);
        let body = read_response_bytes_limited(response, MAX_MANIFEST_BYTES)
            .await
            .wrap_err("failed to read body")?;
        return Ok((input.to_string(), body, content_type));
    }

    let path = Path::new(input);
    if !path.exists() {
        return Err(eyre!("input is not a URL or an existing file: {input}"));
    }
    let origin = path_to_file_url(path)?;
    let body = read_file_limited(path, MAX_MANIFEST_BYTES).await?;
    Ok((origin, body, None))
}
