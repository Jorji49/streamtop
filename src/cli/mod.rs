//! Command-line definition and subcommand dispatch for the `streamtop` binary.

mod check;
mod docs;
mod scte35;

use clap::parser::ValueSource;
use clap::{ArgMatches, Args, CommandFactory, FromArgMatches, Parser, Subcommand};
use color_eyre::eyre::Result;

use streamtop::engine::check::CheckFormat;
use streamtop::engine::summary::SummaryFormat;

pub use check::{load_input, run_check};
pub use docs::{run_completions, run_man};
pub use scte35::run_scte35;

#[derive(Debug, Clone, Copy, clap::ValueEnum, Default)]
pub enum SummaryFormatArg {
    #[default]
    Text,
    Json,
    Sarif,
}

impl From<SummaryFormatArg> for SummaryFormat {
    fn from(v: SummaryFormatArg) -> Self {
        match v {
            SummaryFormatArg::Text => Self::Text,
            SummaryFormatArg::Json => Self::Json,
            SummaryFormatArg::Sarif => Self::Sarif,
        }
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "streamtop",
    version,
    about = "HLS/DASH/IPTV stream diagnostics TUI",
    subcommand_negates_reqs = true,
    propagate_version = true,
    after_help = "More than one URL, or --grid, opens the multi-stream grid. --agent CONFIG --grid uses that file.\n--evidence-dir DIR saves a redacted bundle when a stall, continuity-counter error, or other alarm fires."
)]
#[allow(clippy::struct_excessive_bools)] // clap CLI flags
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Command>,

    /// Stream URL, local playlist/MPD, or channel lineup (M3U / JSON / YAML). Repeat for the grid.
    #[arg(
        required_unless_present_any = ["compare", "export", "vod", "agent", "multi_cdn", "grid"],
        value_name = "URL"
    )]
    pub url: Vec<String>,

    /// Multi-stream grid. Pass several URLs, or combine with --agent CONFIG.
    #[arg(long = "grid")]
    pub grid: bool,

    /// Directory for alarm evidence bundles. Off unless this or `evidence_dir` in config is set.
    #[arg(long = "evidence-dir", value_name = "DIR")]
    pub evidence_dir: Option<std::path::PathBuf>,

    /// Segment payloads kept in each evidence bundle (0 = request metadata only, max 8)
    #[arg(long = "evidence-segments", value_name = "N")]
    pub evidence_segments: Option<u32>,

    /// Stop writing evidence after this many bytes (default 32 MiB, max 1 GiB)
    #[arg(long = "evidence-max-bytes", value_name = "BYTES")]
    pub evidence_max_bytes: Option<u64>,

    /// Max bytes saved from each segment payload (default 256 KiB, max 4 MiB)
    #[arg(long = "evidence-segment-bytes", value_name = "BYTES")]
    pub evidence_segment_bytes: Option<u64>,

    /// Minimum seconds between evidence bundles of the same alarm kind (default 30)
    #[arg(long = "evidence-min-interval", value_name = "SECS")]
    pub evidence_min_interval: Option<u64>,

    /// Maximum evidence bundles in this process (default 32, max 500)
    #[arg(long = "evidence-max-dumps", value_name = "N")]
    pub evidence_max_dumps: Option<u32>,

    /// Export: `report-html[:PATH]`, `report-json`, `curl`, `har[:PATH]`, `incident[:PATH]`, `grafana`, `sarif[:PATH]`
    #[arg(long = "export", value_name = "FORMAT[:FILE]")]
    pub export: Vec<String>,

    /// Multi-stream headless agent (TOML config with [[streams]])
    #[arg(long = "agent", value_name = "CONFIG.toml")]
    pub agent: Option<std::path::PathBuf>,

    /// Compare two live streams side by side
    #[arg(long = "compare", num_args = 2, value_names = ["URL_1", "URL_2"])]
    pub compare: Option<Vec<String>>,

    /// Named profile from ~/.config/streamtop/config.toml
    #[arg(long = "profile", value_name = "NAME")]
    pub profile: Option<String>,

    /// Extra HTTP header (repeatable). Format: "Key: Value"
    #[arg(short = 'H', long = "header", value_name = "KEY: VALUE")]
    pub headers: Vec<String>,

    /// User-Agent string
    #[arg(short = 'A', long = "user-agent")]
    pub user_agent: Option<String>,

    /// Manifest poll interval in milliseconds
    #[arg(short = 'i', long = "interval", value_name = "MS")]
    pub interval_ms: Option<u64>,

    /// Range-request the start of each segment only (wire/header probe). Default on; use --full-segment to disable.
    #[arg(long = "probe-headers")]
    pub probe_headers: bool,

    /// Download full segments instead of 64 KB range probe (more bandwidth, bitrate timing)
    #[arg(long = "full-segment")]
    pub full_segment: bool,

    /// Staging `ClearKey`: `KID_HEX:KEY_HEX` for encrypted probe validation
    #[arg(long = "clearkey", value_name = "KID:KEY")]
    pub clearkey: Option<String>,

    /// Probe DRM license / EXT-X-KEY / DASH `LA_URL` `ClearKey` TTFB
    #[arg(long = "probe-drm")]
    pub probe_drm: bool,

    /// Range-probe every channel; write `audit_report.json` / `.csv`
    #[arg(long = "audit")]
    pub audit: bool,

    /// Headless PASS/FAIL summary (no TUI)
    #[arg(long = "summary")]
    pub summary: bool,

    /// VOD inspection: crawl playlist/MPD tree without live polling
    #[arg(long = "vod", value_name = "URL")]
    pub vod: Option<String>,

    /// OTLP trace export endpoint (e.g. <http://127.0.0.1:4318>)
    #[arg(long = "otel-endpoint", value_name = "URL")]
    pub otel_endpoint: Option<String>,

    /// Summary format: text, json, or sarif (streamtop.summary.v1 / SARIF 2.1.0)
    #[arg(long = "summary-format", value_enum, default_value_t = SummaryFormatArg::Text)]
    pub summary_format: SummaryFormatArg,

    /// Write GitHub Actions step summary markdown (SHI, ABR, budget table)
    #[arg(long = "github-step-summary", value_name = "FILE")]
    pub github_step_summary: Option<std::path::PathBuf>,

    /// Listen seconds for --summary / export modes (default: 8)
    #[arg(long = "timeout", value_name = "SECS", default_value_t = 8)]
    pub timeout_secs: u64,

    /// Serve Prometheus /metrics (default port 9184, bind 127.0.0.1)
    #[arg(
        long = "prometheus",
        alias = "metrics",
        value_name = "PORT",
        num_args = 0..=1,
        default_missing_value = "9184"
    )]
    pub prometheus: Option<u16>,

    /// Metrics listen address (default: 127.0.0.1)
    #[arg(
        long = "metrics-bind",
        value_name = "ADDR",
        default_value = "127.0.0.1"
    )]
    pub metrics_bind: String,

    /// Bearer token for /metrics (Authorization: Bearer ...)
    #[arg(long = "metrics-token", value_name = "TOKEN")]
    pub metrics_token: Option<String>,

    /// Webhook URL (Slack / Discord / HTTP)
    #[arg(long = "webhook", value_name = "URL")]
    pub webhook: Option<String>,

    /// Alert kinds: `stall,shi_below_70,http_5xx,mismatch,ad_start,ad_mismatch`
    #[arg(long = "alert-on", value_name = "EVENTS")]
    pub alert_on: Option<String>,

    /// Allow webhook targets on private/link-local/metadata hosts (tests only)
    #[arg(long = "allow-insecure-webhooks")]
    pub allow_insecure_webhooks: bool,

    /// Allow OTLP targets on private/link-local/metadata hosts (tests only)
    #[arg(long = "allow-insecure-otel")]
    pub allow_insecure_otel: bool,

    /// ETSI TR 101 290 P1/P2 MPEG-TS compliance probe
    #[arg(long = "tr101290")]
    pub tr101290: bool,

    /// SEI NAL probe: captions (CEA-608/708) and HDR metadata
    #[arg(long = "probe-sei")]
    pub probe_sei: bool,

    /// Stream budget: max download-to-duration ratio (CI assertion mode)
    #[arg(long = "budget-max-rtf", value_name = "RATIO")]
    pub budget_max_rtf: Option<f32>,

    /// Stream budget: max segment TTFB (e.g. 250ms, 2s)
    #[arg(long = "budget-max-ttfb", value_name = "DURATION")]
    pub budget_max_ttfb: Option<String>,

    /// Stream budget: max TR 101 290 continuity counter errors
    #[arg(long = "budget-max-cc-errors", value_name = "N")]
    pub budget_max_cc_errors: Option<u32>,

    /// Stream budget: max A/V or subtitle drift (e.g. 2000ms)
    #[arg(long = "budget-max-drift", value_name = "DURATION")]
    pub budget_max_drift: Option<String>,

    /// Stream budget probe window (default 30s when any budget flag is set)
    #[arg(long = "budget-duration", value_name = "SECS")]
    pub budget_duration: Option<u64>,

    /// DNS-over-HTTPS provider for resolution timing: cloudflare, google, or custom URL
    #[arg(long = "doh-provider", value_name = "PROVIDER")]
    pub doh_provider: Option<String>,

    /// Concurrent multi-CDN edge skew analysis (comma-separated URLs or label=URL pairs)
    #[arg(long = "multi-cdn", value_name = "URL1,URL2,...")]
    pub multi_cdn: Option<String>,

    /// Max live-edge skew across CDN edges before `ERR_CDN_SYNC_SKEW` (default 3000ms)
    #[arg(long = "max-cdn-skew-ms", value_name = "MS", default_value_t = 3000)]
    pub max_cdn_skew_ms: i64,
}

/// Subcommands. With none, `streamtop <URL>...` opens the monitor.
#[derive(Debug, Subcommand)]
pub enum Command {
    #[command(
        about = "Check every entry of an IPTV playlist (M3U, JSON, YAML) or a single HLS/DASH URL",
        after_help = "Verdicts: LIVE (manifest and first segment answer), STALL (slow or empty), ERROR (dead).\nExit code: 0, or 1 with --fail-on-dead when an entry is dead (or stalled with --strict)."
    )]
    Check(CheckArgs),
    #[command(
        about = "Decode a SCTE-35 splice_info_section from Base64, hex, or an HLS tag line",
        after_help = "Examples:\n  streamtop scte35 /DAvAAAAAAAA///wFAVIAACPf+/+c2nALv4AUsz1AAAAAAAKAAhDVUVJAAABNWLbowo=\n  streamtop scte35 0xFC302F...\n  echo '#EXT-OATCLS-SCTE35:/DAv...' | streamtop scte35 -\n\nExit code: 1 when the payload is not a splice_info_section, or when its CRC_32\ndoes not match or is cut off. --ignore-crc turns the CRC check into a warning."
    )]
    Scte35(Scte35Args),
    #[command(
        about = "Print a shell completion script to stdout",
        after_help = "Examples:\n  streamtop completions bash > ~/.local/share/bash-completion/completions/streamtop\n  streamtop completions zsh > \"${fpath[1]}/_streamtop\"\n  streamtop completions fish > ~/.config/fish/completions/streamtop.fish\n  streamtop completions powershell >> $PROFILE"
    )]
    Completions(CompletionsArgs),
    #[command(
        about = "Print the streamtop(1) man page, or a subcommand page, as roff to stdout",
        after_help = "Examples:\n  streamtop man > /usr/local/share/man/man1/streamtop.1\n  streamtop man check > /usr/local/share/man/man1/streamtop-check.1"
    )]
    Man(ManArgs),
}

/// `streamtop check`: probe every entry of a playlist and report working and dead ones.
#[derive(Debug, Args)]
pub struct CheckArgs {
    /// Playlist file or URL (.m3u, .m3u8, .json, .yaml), or a single stream URL
    pub input: String,
    /// Per-entry time limit in seconds (manifest, variant and segment probe together)
    #[arg(
        short = 't',
        long = "timeout",
        default_value_t = 10.0,
        value_name = "SECS"
    )]
    pub timeout_secs: f64,
    /// Number of entries probed at the same time
    #[arg(short = 'j', long = "concurrency", default_value_t = streamtop::models::AUDIT_CONCURRENCY, value_name = "N")]
    pub concurrency: usize,
    /// Output format
    #[arg(short = 'f', long = "format", value_enum, default_value_t = CheckFormat::Table)]
    pub format: CheckFormat,
    /// Write the report to FILE. JSON or CSV replaces stdout; table format also writes JSON here.
    #[arg(short = 'o', long = "output", value_name = "FILE")]
    pub output: Option<std::path::PathBuf>,
    /// Write an M3U playlist with the entries that are not dead
    #[arg(long = "alive-out", value_name = "FILE")]
    pub alive_out: Option<std::path::PathBuf>,
    /// Exit with code 1 when any entry is dead
    #[arg(long = "fail-on-dead")]
    pub fail_on_dead: bool,
    /// Treat STALL as dead for --fail-on-dead and --alive-out
    #[arg(long = "strict")]
    pub strict: bool,
    /// Extra HTTP header (repeatable). Format: "Key: Value"
    #[arg(short = 'H', long = "header", value_name = "KEY: VALUE")]
    pub headers: Vec<String>,
    /// Override the User-Agent header
    #[arg(short = 'A', long = "user-agent", value_name = "UA")]
    pub user_agent: Option<String>,
}

/// `streamtop scte35`: decode one SCTE-35 `splice_info_section`.
#[derive(Debug, Args)]
pub struct Scte35Args {
    /// Base64 or hex payload, an HLS tag line, or - to read from stdin
    pub payload: String,
    /// Print JSON instead of text
    #[arg(long = "json")]
    pub json: bool,
    /// Exit 0 when the `CRC_32` is wrong or missing (still prints a warning)
    #[arg(long = "ignore-crc")]
    pub ignore_crc: bool,
}

/// `streamtop completions`: print a shell completion script.
#[derive(Debug, Args)]
pub struct CompletionsArgs {
    /// Target shell
    #[arg(value_enum)]
    pub shell: clap_complete::Shell,
}

/// `streamtop man`: print a man page.
#[derive(Debug, Args)]
pub struct ManArgs {
    /// Subcommand page instead of the main page
    #[arg(value_parser = ["check", "scte35", "completions", "man"])]
    pub subcommand: Option<String>,
}

/// What one command line asks for, after top-level options given before a
/// subcommand name have been applied to it.
#[derive(Debug)]
pub enum Invocation {
    Monitor(Box<Cli>),
    Check(CheckArgs),
    Scte35(Scte35Args),
    Completions(CompletionsArgs),
    Man(ManArgs),
}

/// Top-level options `streamtop check` also accepts before its name, as in
/// `streamtop --timeout 5 check list.m3u`.
const CHECK_SHARED_OPTIONS: [&str; 3] = ["timeout_secs", "headers", "user_agent"];

/// Parse a command line (including the program name). Clap errors, `--help` and
/// `--version` come back as `clap::Error`; call `.exit()` on them.
pub fn parse_invocation<I, T>(command_line: I) -> Result<Invocation, InvocationError>
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString> + Clone,
{
    let matches = Cli::command()
        .try_get_matches_from(command_line)
        .map_err(InvocationError::Clap)?;
    let mut cli = Cli::from_arg_matches(&matches).map_err(InvocationError::Clap)?;
    let Some(command) = cli.command.take() else {
        return Ok(Invocation::Monitor(Box::new(cli)));
    };
    let (name, sub_matches) = matches
        .subcommand()
        .ok_or_else(|| InvocationError::Usage("subcommand matches missing".into()))?;
    let allowed: &[&str] = if name == "check" {
        &CHECK_SHARED_OPTIONS
    } else {
        &[]
    };
    reject_top_level_options(&matches, name, allowed)?;
    Ok(match command {
        Command::Check(mut args) => {
            apply_shared_check_options(&cli, &matches, sub_matches, &mut args);
            Invocation::Check(args)
        }
        Command::Scte35(args) => Invocation::Scte35(args),
        Command::Completions(args) => Invocation::Completions(args),
        Command::Man(args) => Invocation::Man(args),
    })
}

/// Why a command line could not become an [`Invocation`].
#[derive(Debug)]
pub enum InvocationError {
    /// Clap usage error, or a `--help` / `--version` request.
    Clap(clap::Error),
    /// A top-level option that does not apply to the chosen subcommand.
    Usage(String),
}

impl InvocationError {
    /// Print the message and exit the process with the matching status.
    pub fn exit(self) -> ! {
        match self {
            Self::Clap(e) => e.exit(),
            Self::Usage(msg) => {
                eprintln!("error: {msg}");
                std::process::exit(2);
            }
        }
    }
}

fn given_on_command_line(matches: &ArgMatches, id: &str) -> bool {
    matches!(matches.value_source(id), Some(ValueSource::CommandLine))
}

/// Top-level monitor options are not silently dropped when a subcommand
/// follows them: anything other than the shared options is an error.
fn reject_top_level_options(
    matches: &ArgMatches,
    subcommand: &str,
    allowed: &[&str],
) -> Result<(), InvocationError> {
    let cmd = Cli::command();
    for id in matches.ids() {
        let id = id.as_str();
        if allowed.contains(&id) || !given_on_command_line(matches, id) {
            continue;
        }
        // `ids()` also lists argument groups, such as the one derive adds
        // for the struct itself; only real arguments matter here.
        let Some(arg) = cmd.get_arguments().find(|a| a.get_id() == id) else {
            continue;
        };
        let shown = match (arg.get_long(), arg.get_value_names()) {
            (Some(long), _) => format!("--{long}"),
            (None, Some(names)) if !names.is_empty() => format!("<{}>", names[0]),
            _ => id.to_string(),
        };
        return Err(InvocationError::Usage(format!(
            "{shown} does not apply to `streamtop {subcommand}`; put subcommand options after its name (see `streamtop {subcommand} --help`)"
        )));
    }
    Ok(())
}

/// `streamtop --timeout 5 -H 'K: V' check list.m3u` behaves like
/// `streamtop check --timeout 5 -H 'K: V' list.m3u`. Values given after
/// `check` win.
fn apply_shared_check_options(cli: &Cli, top: &ArgMatches, sub: &ArgMatches, args: &mut CheckArgs) {
    if given_on_command_line(top, "timeout_secs") && !given_on_command_line(sub, "timeout_secs") {
        #[allow(clippy::cast_precision_loss)] // whole seconds from a u64 flag
        let secs = cli.timeout_secs as f64;
        args.timeout_secs = secs;
    }
    if args.headers.is_empty() {
        args.headers.clone_from(&cli.headers);
    }
    if args.user_agent.is_none() {
        args.user_agent.clone_from(&cli.user_agent);
    }
}

#[cfg(test)]
mod tests {
    use super::{parse_invocation, Invocation, InvocationError};

    fn parse(argv: &[&str]) -> Result<Invocation, InvocationError> {
        parse_invocation(argv.iter().copied())
    }

    #[test]
    fn a_bare_url_opens_the_monitor() {
        match parse(&["streamtop", "https://a.example/live.m3u8"]) {
            Ok(Invocation::Monitor(cli)) => {
                assert_eq!(cli.url, ["https://a.example/live.m3u8"]);
                assert!(cli.command.is_none());
            }
            other => panic!("expected monitor, got {other:?}"),
        }
    }

    #[test]
    fn help_is_a_subcommand_not_a_url() {
        match parse(&["streamtop", "help"]) {
            Err(InvocationError::Clap(e)) => {
                assert_eq!(e.kind(), clap::error::ErrorKind::DisplayHelp);
                assert_eq!(e.exit_code(), 0);
            }
            other => panic!("expected help output, got {other:?}"),
        }
        match parse(&["streamtop", "help", "check"]) {
            Err(InvocationError::Clap(e)) => {
                assert_eq!(e.kind(), clap::error::ErrorKind::DisplayHelp);
                assert!(e.to_string().contains("streamtop check"));
            }
            other => panic!("expected check help, got {other:?}"),
        }
    }

    #[test]
    fn timeout_before_check_applies_to_check() {
        match parse(&["streamtop", "--timeout", "5", "check", "file.m3u"]) {
            Ok(Invocation::Check(args)) => {
                assert_eq!(args.input, "file.m3u");
                assert!((args.timeout_secs - 5.0).abs() < f64::EPSILON);
            }
            other => panic!("expected check, got {other:?}"),
        }
    }

    #[test]
    fn check_keeps_its_own_default_and_flags() {
        match parse(&["streamtop", "check", "file.m3u"]) {
            Ok(Invocation::Check(args)) => {
                assert!((args.timeout_secs - 10.0).abs() < f64::EPSILON);
            }
            other => panic!("expected check, got {other:?}"),
        }
        match parse(&[
            "streamtop",
            "--timeout",
            "5",
            "check",
            "-t",
            "2.5",
            "file.m3u",
        ]) {
            Ok(Invocation::Check(args)) => {
                assert!((args.timeout_secs - 2.5).abs() < f64::EPSILON);
            }
            other => panic!("expected check, got {other:?}"),
        }
    }

    #[test]
    fn headers_and_user_agent_before_check_apply_to_check() {
        match parse(&[
            "streamtop",
            "-H",
            "Referer: https://a.example/",
            "-A",
            "probe/1",
            "check",
            "file.m3u",
        ]) {
            Ok(Invocation::Check(args)) => {
                assert_eq!(args.headers, ["Referer: https://a.example/"]);
                assert_eq!(args.user_agent.as_deref(), Some("probe/1"));
            }
            other => panic!("expected check, got {other:?}"),
        }
    }

    #[test]
    fn monitor_only_options_before_a_subcommand_are_rejected() {
        match parse(&["streamtop", "--grid", "check", "file.m3u"]) {
            Err(InvocationError::Usage(msg)) => assert!(msg.contains("--grid"), "{msg}"),
            other => panic!("expected usage error, got {other:?}"),
        }
        match parse(&["streamtop", "--timeout", "5", "scte35", "/DAv"]) {
            Err(InvocationError::Usage(msg)) => assert!(msg.contains("--timeout"), "{msg}"),
            other => panic!("expected usage error, got {other:?}"),
        }
    }

    #[test]
    fn other_subcommands_parse() {
        assert!(matches!(
            parse(&["streamtop", "scte35", "--json", "/DAv"]),
            Ok(Invocation::Scte35(a)) if a.json && a.payload == "/DAv"
        ));
        assert!(matches!(
            parse(&["streamtop", "completions", "bash"]),
            Ok(Invocation::Completions(_))
        ));
        assert!(matches!(
            parse(&["streamtop", "man", "check"]),
            Ok(Invocation::Man(a)) if a.subcommand.as_deref() == Some("check")
        ));
    }

    #[test]
    fn command_definition_is_consistent() {
        use clap::CommandFactory;
        super::Cli::command().debug_assert();
    }
}
