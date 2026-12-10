#![forbid(unsafe_code)]

use std::io::{self, IsTerminal, Write};
use std::panic;
use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

use color_eyre::eyre::{eyre, Result, WrapErr};
use crossterm::cursor::Show;
use crossterm::execute;
use crossterm::terminal::{disable_raw_mode, LeaveAlternateScreen};

use streamtop::engine::agent::load_agent_config;
use streamtop::engine::audit::run_audit;
use streamtop::engine::budget::{run_budget, BudgetOpts};
use streamtop::engine::config::session_from_profile;
use streamtop::engine::evidence::{EvidenceHandle, EvidenceSettings};
use streamtop::engine::export::{build_curl, capture_for_export, write_har};
use streamtop::engine::export_cli::{parse_export_spec, ExportFormat, ExportPlan};
use streamtop::engine::grafana::{export_grafana_dashboard, GRAFANA_DASHBOARD_FILENAME};
use streamtop::engine::metrics::run_prometheus;
use streamtop::engine::playlist_parser::{detect_and_parse, ParsedInput};
use streamtop::engine::poller::build_http_client;
use streamtop::engine::summary::{print_input_failure_json, run_summary, SummaryFormat};
use streamtop::engine::vod::run_vod;
use streamtop::models::ChannelEntry;
use streamtop::ui::app::{restore_terminal_global, SessionOpts};
use streamtop::ui::grid_view::{targets_from_agent, targets_from_urls};
use streamtop::ui::{App, CompareApp, GridApp, MultiCdnApp};

mod cli;

use cli::{load_input, Cli, Invocation};

/// Plain `Error: ...` reports for CLI users: no source location or env hints,
/// and no ANSI when stderr is not a terminal or `NO_COLOR` is set.
fn install_error_report_hook() -> Result<()> {
    let color = std::io::stderr().is_terminal()
        && std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty());
    let theme = if color {
        color_eyre::config::Theme::dark()
    } else {
        color_eyre::config::Theme::new()
    };
    let verbose = std::env::var_os("RUST_BACKTRACE").is_some_and(|v| v != "0");
    color_eyre::config::HookBuilder::default()
        .theme(theme)
        .display_location_section(verbose)
        .display_env_section(verbose)
        .install()
}

#[allow(clippy::too_many_lines)]
#[tokio::main]
async fn main() -> Result<ExitCode> {
    let _ = rustls::crypto::ring::default_provider().install_default();

    install_error_report_hook()?;
    install_panic_hook();

    let cli = match cli::parse_invocation(std::env::args_os()) {
        Ok(Invocation::Monitor(cli)) => *cli,
        Ok(Invocation::Check(args)) => return cli::run_check(args).await,
        Ok(Invocation::Scte35(args)) => return cli::run_scte35(&args),
        Ok(Invocation::Completions(args)) => return cli::run_completions(&args),
        Ok(Invocation::Man(args)) => return cli::run_man(&args),
        Err(e) => e.exit(),
    };
    reject_agent_combinations(&cli)?;
    reject_grid_combinations(&cli)?;

    if let Some(config) = &cli.agent {
        if !cli.url.is_empty() {
            return Err(eyre!(
                "--agent reads streams from its config; do not also pass URLs"
            ));
        }
        if !cli.grid {
            let path = config
                .to_str()
                .ok_or_else(|| eyre!("agent config path is not valid UTF-8"))?;
            return streamtop::engine::agent::run_agent(path, &cli_evidence_settings(&cli)).await;
        }
    }

    let mut session = session_from_profile(
        cli.profile.as_deref(),
        SessionOpts {
            headers: Vec::new(),
            user_agent: None,
            interval_ms: None,
            probe_headers: true,
            probe_drm: false,
            clearkey: None,
            export_incident: None,
            webhook_url: None,
            alert_on: "stall,shi_below_70,http_5xx".into(),
            allow_insecure_webhooks: false,
            allow_insecure_otel: false,
            otel_endpoint: None,
            tr101290: false,
            probe_sei: false,
            doh_provider: None,
            evidence_settings: EvidenceSettings::default(),
            evidence: None,
        },
    )?;
    session
        .evidence_settings
        .merge_override(&cli_evidence_settings(&cli));
    session.evidence = EvidenceHandle::from_settings(&session.evidence_settings)?;

    // CLI overrides profile / defaults.
    if !cli.headers.is_empty() {
        session.headers = cli.headers.clone();
    }
    if cli.user_agent.is_some() {
        session.user_agent = cli.user_agent.clone();
    }
    if cli.interval_ms.is_some() {
        session.interval_ms = cli.interval_ms;
    }
    if cli.full_segment {
        session.probe_headers = false;
    } else if cli.probe_headers {
        session.probe_headers = true;
    }
    if cli.probe_drm {
        session.probe_drm = true;
    }
    if let Some(ck) = &cli.clearkey {
        session.clearkey = Some(ck.clone());
    }
    if cli.webhook.is_some() {
        session.webhook_url = cli.webhook.clone();
    }
    if let Some(a) = &cli.alert_on {
        session.alert_on = a.clone();
    }
    if session.alert_on.is_empty() {
        session.alert_on = "stall,shi_below_70,http_5xx".into();
    }
    if cli.allow_insecure_webhooks {
        session.allow_insecure_webhooks = true;
        eprintln!(
            "warning: --allow-insecure-webhooks enables private/link-local/metadata webhook targets"
        );
    }
    if cli.allow_insecure_otel {
        session.allow_insecure_otel = true;
        eprintln!(
            "warning: --allow-insecure-otel enables private/link-local/metadata OTLP targets"
        );
    }
    if cli.otel_endpoint.is_some() {
        session.otel_endpoint = cli.otel_endpoint.clone();
    }
    if cli.tr101290 {
        session.tr101290 = true;
    }
    if cli.probe_sei {
        session.probe_sei = true;
    }
    if let Some(doh) = &cli.doh_provider {
        session.doh_provider = Some(doh.clone());
    }

    let mut export_plan = ExportPlan::default();
    for spec in &cli.export {
        export_plan.push(parse_export_spec(spec)?);
    }
    if export_plan
        .exports
        .iter()
        .any(|e| e.format == ExportFormat::Grafana)
    {
        export_grafana_dashboard(GRAFANA_DASHBOARD_FILENAME)?;
        eprintln!("Wrote {GRAFANA_DASHBOARD_FILENAME}");
        if cli.url.is_empty()
            && cli.compare.is_none()
            && cli.vod.is_none()
            && cli.agent.is_none()
            && !cli.grid
        {
            return Ok(ExitCode::SUCCESS);
        }
    }

    let budget = BudgetOpts {
        max_rtf: cli.budget_max_rtf,
        max_ttfb_ms: cli
            .budget_max_ttfb
            .as_deref()
            .map(parse_budget_duration_ms)
            .transpose()?,
        max_cc_errors: cli.budget_max_cc_errors,
        max_drift_ms: cli
            .budget_max_drift
            .as_deref()
            .map(parse_budget_duration_ms)
            .transpose()?
            .map(u64::cast_signed),
        duration_secs: cli.budget_duration.unwrap_or(30),
    };

    if let Some(vod_url) = &cli.vod {
        let exit = run_vod(vod_url.clone(), session, cli.summary_format.into()).await?;
        restore_terminal_global();
        return Ok(exit);
    }
    if let Some(hook) = &session.webhook_url {
        streamtop::engine::webhook::AlertKind::parse_list(&session.alert_on)
            .wrap_err("invalid --alert-on")?;
        streamtop::engine::webhook::validate_webhook_url(hook, session.allow_insecure_webhooks)
            .wrap_err("webhook SSRF check failed")?;
    }

    let client = build_http_client(&session.headers, session.user_agent.as_deref())?;
    let metrics_port = cli.prometheus;
    let metrics_bind: std::net::IpAddr = cli
        .metrics_bind
        .parse()
        .wrap_err("invalid --metrics-bind")?;
    let metrics_token = streamtop::engine::metrics::normalize_metrics_token(
        cli.metrics_token
            .clone()
            .or_else(|| std::env::var("STREAMTOP_METRICS_TOKEN").ok()),
    );
    if metrics_port.is_some() {
        streamtop::engine::metrics::require_metrics_token_for_bind(
            metrics_bind,
            metrics_token.as_deref(),
        )
        .wrap_err("metrics bind security check failed")?;
        if cli.summary
            || cli.audit
            || export_plan.wants_any()
            || cli.multi_cdn.is_some()
            || cli.compare.is_some()
            || cli.vod.is_some()
            || cli.grid
            || cli.url.len() > 1
        {
            return Err(eyre!(
                "--prometheus runs a long-lived exporter until Ctrl+C; it cannot be combined with \
                 --summary, --audit, --export, --multi-cdn, --compare, --grid, or --vod. Run them as separate commands"
            ));
        }
    }

    if let Some(raw) = &cli.multi_cdn {
        let targets = streamtop::engine::multi_cdn::parse_multi_cdn(raw)?;
        if cli.summary {
            let duration = Duration::from_secs(cli.timeout_secs.max(1));
            let (report, findings) = streamtop::engine::multi_cdn::analyze_multi_cdn(
                &targets,
                &session,
                duration,
                cli.max_cdn_skew_ms,
            )
            .await?;
            println!("{}", serde_json::to_string_pretty(&report)?);
            if !findings.is_empty() {
                eprintln!("findings: {}", findings.len());
            }
            restore_terminal_global();
            return Ok(if report.max_skew_ms > cli.max_cdn_skew_ms {
                ExitCode::from(1)
            } else {
                ExitCode::SUCCESS
            });
        }
        require_terminal()?;
        MultiCdnApp::new(targets, session, cli.max_cdn_skew_ms)
            .run()
            .await?;
        restore_terminal_global();
        return Ok(ExitCode::SUCCESS);
    }

    if let Some(urls) = &cli.compare {
        if urls.len() != 2 {
            return Err(eyre!("--compare requires exactly two URLs"));
        }
        require_terminal()?;
        CompareApp::run(urls[0].clone(), urls[1].clone(), session).await?;
        restore_terminal_global();
        return Ok(ExitCode::SUCCESS);
    }

    if cli.grid || cli.url.len() > 1 {
        for url in &cli.url {
            if url.starts_with("srt://") || url.starts_with("rtmp://") {
                return Err(eyre!(
                    "srt:// and rtmp:// are not supported; use WHEP HTTP endpoints (https://host/.../whep)"
                ));
            }
        }
        require_terminal()?;
        let targets = if let Some(config) = &cli.agent {
            let path = config
                .to_str()
                .ok_or_else(|| eyre!("agent config path is not valid UTF-8"))?;
            let cfg = load_agent_config(path)?;
            let mut settings = cfg.evidence_settings();
            settings.merge_override(&cli_evidence_settings(&cli));
            let evidence = EvidenceHandle::from_settings(&settings)?;
            targets_from_agent(&cfg, evidence)
        } else {
            targets_from_urls(&cli.url, &session)?
        };
        GridApp::run(targets).await?;
        restore_terminal_global();
        return Ok(ExitCode::SUCCESS);
    }

    let input_url = cli
        .url
        .first()
        .map(String::as_str)
        .ok_or_else(|| eyre!("missing stream URL (or use --compare / --grid)"))?;

    if input_url.starts_with("srt://") || input_url.starts_with("rtmp://") {
        restore_terminal_global();
        return Err(eyre!(
            "srt:// and rtmp:// are not supported; use WHEP HTTP endpoints (https://host/.../whep)"
        ));
    }

    if streamtop::engine::whep::is_whep_url(input_url) {
        let report = streamtop::engine::whep::probe_whep(
            &client,
            input_url,
            Duration::from_secs(cli.timeout_secs.max(1)),
        )
        .await?;
        println!("{}", serde_json::to_string_pretty(&report)?);
        restore_terminal_global();
        return Ok(if report.ready {
            ExitCode::SUCCESS
        } else {
            ExitCode::from(1)
        });
    }

    let summary_json = cli.summary
        && SummaryFormat::from(cli.summary_format) == SummaryFormat::Json
        && !export_plan.wants_any()
        && metrics_port.is_none()
        && !cli.audit
        && !budget.active();
    let (origin, body, content_type) = match load_input(&client, input_url).await {
        Ok(input) => input,
        Err(error) if summary_json => return print_input_failure_json(input_url, &error),
        Err(error) => return Err(error),
    };
    let parsed = match detect_and_parse(&origin, &body, content_type.as_deref())
        .wrap_err("failed to detect input type (HLS / DASH / IPTV / catalog)")
    {
        Ok(parsed) => parsed,
        Err(error) if summary_json => return print_input_failure_json(input_url, &error),
        Err(error) => return Err(error),
    };

    let want_export = export_plan.wants_curl_or_har();

    let exit = match parsed {
        ParsedInput::IptvChannels { origin, channels } => {
            if channels.is_empty() {
                return Err(eyre!("channel list is empty"));
            }
            if metrics_port.is_some() {
                return Err(eyre!(
                    "Prometheus mode requires a single HLS/DASH stream URL"
                ));
            }
            if want_export {
                return Err(eyre!(
                    "--export curl/har require a single HLS/DASH stream URL"
                ));
            }
            if cli.audit {
                let report = run_audit(
                    &origin,
                    channels,
                    session.headers.clone(),
                    session.user_agent.clone(),
                )
                .await?;
                Ok(if report.errors == 0 && report.stalls == 0 {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::from(1)
                })
            } else if cli.summary {
                Err(eyre!(
                    "--summary requires a single HLS/DASH stream URL; use --audit for channel lists"
                ))
            } else {
                require_terminal()?;
                App::run_picker(origin, channels, session).await?;
                Ok(ExitCode::SUCCESS)
            }
        }
        ParsedInput::SingleStream { origin, url } => {
            if export_plan.wants_any() {
                execute_export_plan(&export_plan, &url, &session, cli.timeout_secs, input_url).await
            } else if let Some(port) = metrics_port {
                run_prometheus(url, session, port, metrics_bind, metrics_token).await
            } else if cli.audit {
                let name = Path::new(input_url)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("stream")
                    .to_string();
                let channels = vec![ChannelEntry {
                    name,
                    url: url.clone(),
                    group: None,
                    logo: None,
                    tvg_id: None,
                }];
                let report = run_audit(
                    &origin,
                    channels,
                    session.headers.clone(),
                    session.user_agent.clone(),
                )
                .await?;
                Ok(if report.errors == 0 && report.stalls == 0 {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::from(1)
                })
            } else if budget.active() {
                run_budget(url, session, budget, cli.github_step_summary.as_deref()).await
            } else if cli.summary {
                run_summary(
                    url,
                    session,
                    cli.timeout_secs,
                    cli.summary_format.into(),
                    cli.github_step_summary.as_deref(),
                )
                .await
            } else {
                require_terminal()?;
                App::run_diagnostics(origin, url, session).await?;
                Ok(ExitCode::SUCCESS)
            }
        }
    };

    restore_terminal_global();
    exit.wrap_err("streamtop ended with an error")
}

async fn execute_export_plan(
    plan: &ExportPlan,
    url: &str,
    session: &SessionOpts,
    timeout_secs: u64,
    input_label: &str,
) -> Result<ExitCode> {
    use streamtop::engine::export_cli::ExportFormat;
    use streamtop::engine::report_export::run_report_export;
    use streamtop::engine::sarif::render_sarif_json;
    use streamtop::models::DIAGNOSTIC_DIR;

    let mut exit = ExitCode::SUCCESS;
    for item in &plan.exports {
        if item.format == ExportFormat::Grafana {
            continue;
        }
        match item.format {
            ExportFormat::Curl => {
                let cap =
                    capture_for_export(url.to_string(), session.clone(), timeout_secs).await?;
                println!("{}", build_curl(&cap));
            }
            ExportFormat::Har => {
                let cap =
                    capture_for_export(url.to_string(), session.clone(), timeout_secs).await?;
                let path = item
                    .path
                    .clone()
                    .unwrap_or_else(|| std::path::PathBuf::from("incident.har"));
                write_har(&path, &cap)?;
                eprintln!("Wrote HAR {}", path.display());
            }
            ExportFormat::ReportHtml | ExportFormat::ReportJson => {
                let path = item.path.clone().unwrap_or_else(|| {
                    if item.format == ExportFormat::ReportJson {
                        std::path::PathBuf::from("report.json")
                    } else {
                        std::path::PathBuf::from("report.html")
                    }
                });
                let code = run_report_export(url.to_string(), session.clone(), &path, timeout_secs)
                    .await?;
                if code != ExitCode::SUCCESS {
                    exit = code;
                }
            }
            ExportFormat::Incident => {
                let mut s = session.clone();
                s.export_incident = Some(
                    item.path
                        .as_ref()
                        .and_then(|p| p.to_str())
                        .unwrap_or("")
                        .to_string(),
                );
                require_terminal()?;
                App::run_diagnostics(input_label.to_string(), url.to_string(), s).await?;
            }
            ExportFormat::Sarif => {
                let cap =
                    capture_for_export(url.to_string(), session.clone(), timeout_secs).await?;
                let path = item
                    .path
                    .clone()
                    .unwrap_or_else(|| std::path::PathBuf::from("streamtop.sarif"));
                let json = render_sarif_json(&cap.findings, &cap.spec_violations)?;
                std::fs::write(&path, json)?;
                eprintln!(
                    "Wrote SARIF {} (findings={})",
                    path.display(),
                    cap.findings.len()
                );
                let _ = DIAGNOSTIC_DIR;
            }
            ExportFormat::Grafana => {}
        }
    }
    Ok(exit)
}

fn cli_evidence_settings(cli: &Cli) -> EvidenceSettings {
    EvidenceSettings {
        dir: cli.evidence_dir.clone(),
        segments: cli.evidence_segments,
        max_total_bytes: cli.evidence_max_bytes,
        max_segment_bytes: cli.evidence_segment_bytes,
        min_interval_secs: cli.evidence_min_interval,
        max_dumps: cli.evidence_max_dumps,
    }
}

fn reject_agent_combinations(cli: &Cli) -> Result<()> {
    if cli.agent.is_none() {
        return Ok(());
    }
    if cli.summary
        || cli.audit
        || cli.vod.is_some()
        || cli.compare.is_some()
        || cli.multi_cdn.is_some()
        || cli.prometheus.is_some()
        || !cli.export.is_empty()
    {
        return Err(eyre!(
            "--agent cannot be combined with --summary, --audit, --vod, --compare, --multi-cdn, \
             --export, or --prometheus. The config file sets metrics, alerts, and evidence"
        ));
    }
    Ok(())
}

fn reject_grid_combinations(cli: &Cli) -> Result<()> {
    let grid = cli.grid || cli.url.len() > 1;
    if !grid {
        return Ok(());
    }
    let budget = cli.budget_max_rtf.is_some()
        || cli.budget_max_ttfb.is_some()
        || cli.budget_max_cc_errors.is_some()
        || cli.budget_max_drift.is_some();
    if cli.compare.is_some()
        || cli.multi_cdn.is_some()
        || cli.vod.is_some()
        || cli.summary
        || cli.audit
        || cli.prometheus.is_some()
        || !cli.export.is_empty()
        || budget
    {
        return Err(eyre!(
            "--grid cannot be combined with --compare, --multi-cdn, --vod, --summary, --audit, \
             --export, --prometheus, or --budget-*. Run them as separate commands"
        ));
    }
    Ok(())
}

/// The dashboard needs an interactive terminal on stdin and stdout.
fn require_terminal() -> Result<()> {
    if std::io::stdout().is_terminal() && std::io::stdin().is_terminal() {
        return Ok(());
    }
    Err(eyre!(
        "the dashboard needs an interactive terminal. For scripts and CI use --summary, \
         --audit, `streamtop check`, or a headless --export format (report-json, report-html, \
         har, sarif, curl, grafana)"
    ))
}

fn parse_budget_duration_ms(s: &str) -> Result<u64> {
    let s = s.trim();
    if let Some(raw) = s.strip_suffix("ms") {
        return raw
            .trim()
            .parse::<u64>()
            .wrap_err_with(|| format!("invalid duration: {s}"));
    }
    if let Some(raw) = s.strip_suffix('s') {
        let secs: u64 = raw
            .trim()
            .parse()
            .wrap_err_with(|| format!("invalid duration: {s}"))?;
        return Ok(secs.saturating_mul(1000));
    }
    s.parse::<u64>()
        .wrap_err_with(|| format!("invalid duration (use 250ms or 2s): {s}"))
}

fn install_panic_hook() {
    let original = panic::take_hook();
    panic::set_hook(Box::new(move |info| {
        let _ = disable_raw_mode();
        let mut out = io::stdout();
        let _ = execute!(out, LeaveAlternateScreen, Show);
        let mut stderr = io::stderr();
        let _ = writeln!(stderr);
        let _ = writeln!(
            stderr,
            "streamtop panicked; terminal restored from raw mode."
        );
        original(info);
    }));
}

#[cfg(test)]
mod cli_tests {
    use clap::Parser;

    use streamtop::engine::evidence::{EvidenceHandle, EvidenceSettings};

    use super::{reject_grid_combinations, Cli};

    #[test]
    fn several_urls_parse_as_a_grid_input() {
        let cli = Cli::try_parse_from([
            "streamtop",
            "https://a.example/a.m3u8",
            "https://b.example/b.m3u8",
        ])
        .unwrap();
        assert_eq!(cli.url.len(), 2);
        assert!(!cli.grid);
        assert!(reject_grid_combinations(&cli).is_ok());
    }

    #[test]
    fn grid_flag_allows_a_missing_url_until_runtime() {
        let cli = Cli::try_parse_from(["streamtop", "--grid"]).unwrap();
        assert!(cli.grid);
        assert_eq!(cli.url.len(), 0);
    }

    #[test]
    fn agent_rejects_prometheus() {
        let cli =
            Cli::try_parse_from(["streamtop", "--agent", "agent.toml", "--prometheus"]).unwrap();
        assert!(super::reject_agent_combinations(&cli).is_err());
    }

    #[test]
    fn grid_rejects_summary() {
        let cli = Cli::try_parse_from([
            "streamtop",
            "--grid",
            "--summary",
            "https://a.example/a.m3u8",
        ])
        .unwrap();
        assert!(reject_grid_combinations(&cli).is_err());
    }

    #[test]
    fn evidence_limits_need_a_directory() {
        let settings = EvidenceSettings {
            segments: Some(1),
            ..EvidenceSettings::default()
        };
        assert!(EvidenceHandle::from_settings(&settings).is_err());
    }
}
