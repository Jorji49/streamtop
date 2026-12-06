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

const MAIN_EXAMPLES: &str = "\
Examples:
  streamtop https://example.com/live.m3u8      Monitor one stream (HLS, DASH or local file)
  streamtop a.m3u8 b.m3u8 c.mpd                Several streams in a grid
  streamtop -s -t 20 URL                       Headless PASS/FAIL summary for CI (exit 1 on FAIL)
  streamtop -s -f json URL                     The same summary as JSON
  streamtop c channels.m3u                     Check every entry of an IPTV playlist
  streamtop s /DAvAAAAAAAA///wFAVIAACP...       Decode one SCTE-35 cue
  streamtop agent.toml                         Run the streams listed in an agent config
  streamtop -c URL_1 URL_2                     Compare two streams side by side

Options marked [global] also work after a subcommand: streamtop c list.m3u -t 5.
More than one URL, or -g, opens the grid. -E DIR saves a redacted evidence bundle
when a stall, continuity-counter error, or other alarm fires.";

const CHECK_HELP: &str = "\
Examples:
  streamtop check channels.m3u
  streamtop c channels.m3u -t 5 -j 16
  streamtop c channels.m3u -a working.m3u -d       Keep the working entries, exit 1 if any is dead
  streamtop c https://example.com/list.m3u -f json -o report.json

Verdicts: LIVE (manifest and first segment answer), STALL (slow or empty), ERROR (dead).
Exit code: 0, or 1 with --fail-on-dead when an entry is dead (or stalled with --strict).";

const SCTE35_HELP: &str = "\
Examples:
  streamtop scte35 /DAvAAAAAAAA///wFAVIAACPf+/+c2nALv4AUsz1AAAAAAAKAAhDVUVJAAABNWLbowo=
  streamtop s 0xFC302F...
  streamtop s cue.bin                                 A file with the cue (binary, Base64 or hex)
  echo '#EXT-OATCLS-SCTE35:/DAv...' | streamtop s -

Exit code: 1 when the payload is not a splice_info_section, or when its CRC_32
does not match or is cut off. --ignore-crc turns the CRC check into a warning.";

#[derive(Debug, Parser)]
#[command(
    name = "streamtop",
    // Fixed, so help reads `streamtop` on Windows too, not `streamtop.exe`.
    bin_name = "streamtop",
    version,
    about = "HLS/DASH/IPTV stream diagnostics TUI",
    subcommand_negates_reqs = true,
    propagate_version = true,
    after_help = MAIN_EXAMPLES
)]
#[allow(clippy::struct_excessive_bools)] // clap CLI flags
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Command>,

    /// Stream URL, local playlist/MPD, or channel lineup (M3U / JSON / YAML). Repeat for the grid. An agent config (.toml) runs as --agent.
    #[arg(
        required_unless_present_any = ["compare", "export", "vod", "agent", "multi_cdn", "grid"],
        value_name = "URL"
    )]
    pub url: Vec<String>,

    /// Multi-stream grid. Pass several URLs, or combine with --agent CONFIG.
    #[arg(short = 'g', long = "grid")]
    pub grid: bool,

    /// Headless PASS/FAIL summary (no TUI)
    #[arg(short = 's', long = "summary")]
    pub summary: bool,

    /// Summary format: text, json, or sarif (streamtop.summary.v1 / SARIF 2.1.0)
    #[arg(
        short = 'f',
        long = "summary-format",
        visible_alias = "format",
        value_enum,
        default_value_t = SummaryFormatArg::Text
    )]
    pub summary_format: SummaryFormatArg,

    /// [global] Seconds to listen for --summary and exports (default 8), or the per-entry limit for check (default 10)
    #[arg(short = 't', long = "timeout", value_name = "SECS", global = true, value_parser = parse_secs)]
    pub timeout: Option<f64>,

    /// `--timeout` for the monitor modes, in whole seconds (filled in by
    /// [`parse_invocation`]).
    #[arg(skip = DEFAULT_MONITOR_TIMEOUT_SECS)]
    pub timeout_secs: u64,

    /// Manifest poll interval in milliseconds
    #[arg(short = 'i', long = "interval", value_name = "MS")]
    pub interval_ms: Option<u64>,

    /// [global] Extra HTTP header (repeatable). Format: "Key: Value"
    #[arg(short = 'H', long = "header", value_name = "KEY: VALUE", global = true)]
    pub headers: Vec<String>,

    /// [global] User-Agent string
    #[arg(
        short = 'A',
        long = "user-agent",
        visible_alias = "ua",
        value_name = "UA",
        global = true
    )]
    pub user_agent: Option<String>,

    /// Named profile from ~/.config/streamtop/config.toml
    #[arg(short = 'p', long = "profile", value_name = "NAME")]
    pub profile: Option<String>,

    /// Export: `report-html[:PATH]`, `report-json`, `curl`, `har[:PATH]`, `incident[:PATH]`, `grafana`, `sarif[:PATH]`
    #[arg(short = 'e', long = "export", value_name = "FORMAT[:FILE]")]
    pub export: Vec<String>,

    /// Multi-stream headless agent (TOML config with [[streams]])
    #[arg(short = 'a', long = "agent", value_name = "CONFIG.toml")]
    pub agent: Option<std::path::PathBuf>,

    /// Compare two live streams side by side
    #[arg(short = 'c', long = "compare", num_args = 2, value_names = ["URL_1", "URL_2"])]
    pub compare: Option<Vec<String>>,

    /// VOD inspection: crawl playlist/MPD tree without live polling. Without a value, uses the URL argument.
    #[arg(
        long = "vod",
        value_name = "URL",
        num_args = 0..=1,
        default_missing_value = ""
    )]
    pub vod: Option<String>,

    /// Range-probe every channel; write `audit_report.json` / `.csv`
    #[arg(long = "audit")]
    pub audit: bool,

    /// Range-request the start of each segment only (wire/header probe). Default on; use --full-segment to disable.
    #[arg(long = "probe-headers", help_heading = "Probes")]
    pub probe_headers: bool,

    /// Download full segments instead of 64 KB range probe (more bandwidth, bitrate timing)
    #[arg(
        short = 'F',
        long = "full-segment",
        visible_alias = "full",
        help_heading = "Probes"
    )]
    pub full_segment: bool,

    /// ETSI TR 101 290 P1/P2 MPEG-TS compliance probe
    #[arg(short = 'T', long = "tr101290", help_heading = "Probes")]
    pub tr101290: bool,

    /// SEI NAL probe: captions (CEA-608/708) and HDR metadata
    #[arg(long = "probe-sei", visible_alias = "sei", help_heading = "Probes")]
    pub probe_sei: bool,

    /// Probe DRM license / EXT-X-KEY / DASH `LA_URL` `ClearKey` TTFB
    #[arg(long = "probe-drm", visible_alias = "drm", help_heading = "Probes")]
    pub probe_drm: bool,

    /// Staging `ClearKey`: `KID_HEX:KEY_HEX` for encrypted probe validation
    #[arg(long = "clearkey", value_name = "KID:KEY", help_heading = "Probes")]
    pub clearkey: Option<String>,

    /// DNS-over-HTTPS provider for resolution timing: cloudflare, google, or custom URL
    #[arg(
        long = "doh-provider",
        visible_alias = "doh",
        value_name = "PROVIDER",
        help_heading = "Probes"
    )]
    pub doh_provider: Option<String>,

    /// Directory for alarm evidence bundles. Off unless this or `evidence_dir` in config is set.
    #[arg(
        short = 'E',
        long = "evidence-dir",
        visible_alias = "evidence",
        value_name = "DIR",
        help_heading = "Evidence"
    )]
    pub evidence_dir: Option<std::path::PathBuf>,

    /// Segment payloads kept in each evidence bundle (0 = request metadata only, max 8)
    #[arg(
        long = "evidence-segments",
        value_name = "N",
        help_heading = "Evidence"
    )]
    pub evidence_segments: Option<u32>,

    /// Stop writing evidence after this many bytes (default 32 MiB, max 1 GiB)
    #[arg(
        long = "evidence-max-bytes",
        value_name = "BYTES",
        help_heading = "Evidence"
    )]
    pub evidence_max_bytes: Option<u64>,

    /// Max bytes saved from each segment payload (default 256 KiB, max 4 MiB)
    #[arg(
        long = "evidence-segment-bytes",
        value_name = "BYTES",
        help_heading = "Evidence"
    )]
    pub evidence_segment_bytes: Option<u64>,

    /// Minimum seconds between evidence bundles of the same alarm kind (default 30)
    #[arg(
        long = "evidence-min-interval",
        value_name = "SECS",
        help_heading = "Evidence"
    )]
    pub evidence_min_interval: Option<u64>,

    /// Maximum evidence bundles in this process (default 32, max 500)
    #[arg(
        long = "evidence-max-dumps",
        value_name = "N",
        help_heading = "Evidence"
    )]
    pub evidence_max_dumps: Option<u32>,

    /// Serve Prometheus /metrics (default port 9184, bind 127.0.0.1)
    #[arg(
        long = "prometheus",
        visible_alias = "metrics",
        value_name = "PORT",
        num_args = 0..=1,
        default_missing_value = "9184",
        help_heading = "Metrics, traces and alerts"
    )]
    pub prometheus: Option<u16>,

    /// Metrics listen address (default: 127.0.0.1)
    #[arg(
        long = "metrics-bind",
        value_name = "ADDR",
        default_value = "127.0.0.1",
        help_heading = "Metrics, traces and alerts"
    )]
    pub metrics_bind: String,

    /// Bearer token for /metrics (Authorization: Bearer ...)
    #[arg(
        long = "metrics-token",
        value_name = "TOKEN",
        help_heading = "Metrics, traces and alerts"
    )]
    pub metrics_token: Option<String>,

    /// OTLP trace export endpoint (e.g. <http://127.0.0.1:4318>)
    #[arg(
        long = "otel-endpoint",
        visible_alias = "otel",
        value_name = "URL",
        help_heading = "Metrics, traces and alerts"
    )]
    pub otel_endpoint: Option<String>,

    /// Webhook URL (Slack / Discord / HTTP)
    #[arg(
        short = 'w',
        long = "webhook",
        value_name = "URL",
        help_heading = "Metrics, traces and alerts"
    )]
    pub webhook: Option<String>,

    /// Alert kinds: `stall,shi_below_70,http_5xx,mismatch,ad_start,ad_mismatch`
    #[arg(
        long = "alert-on",
        visible_alias = "alerts",
        value_name = "EVENTS",
        help_heading = "Metrics, traces and alerts"
    )]
    pub alert_on: Option<String>,

    /// Allow webhook targets on private/link-local/metadata hosts (tests only)
    #[arg(
        long = "allow-insecure-webhooks",
        help_heading = "Metrics, traces and alerts"
    )]
    pub allow_insecure_webhooks: bool,

    /// Allow OTLP targets on private/link-local/metadata hosts (tests only)
    #[arg(
        long = "allow-insecure-otel",
        help_heading = "Metrics, traces and alerts"
    )]
    pub allow_insecure_otel: bool,

    /// Write GitHub Actions step summary markdown (SHI, ABR, budget table)
    #[arg(
        long = "github-step-summary",
        visible_alias = "step-summary",
        value_name = "FILE",
        help_heading = "CI budget"
    )]
    pub github_step_summary: Option<std::path::PathBuf>,

    /// Stream budget: max download-to-duration ratio (CI assertion mode)
    #[arg(
        long = "budget-max-rtf",
        visible_alias = "max-rtf",
        value_name = "RATIO",
        help_heading = "CI budget"
    )]
    pub budget_max_rtf: Option<f32>,

    /// Stream budget: max segment TTFB (e.g. 250ms, 2s)
    #[arg(
        long = "budget-max-ttfb",
        visible_alias = "max-ttfb",
        value_name = "DURATION",
        help_heading = "CI budget"
    )]
    pub budget_max_ttfb: Option<String>,

    /// Stream budget: max TR 101 290 continuity counter errors
    #[arg(
        long = "budget-max-cc-errors",
        visible_alias = "max-cc",
        value_name = "N",
        help_heading = "CI budget"
    )]
    pub budget_max_cc_errors: Option<u32>,

    /// Stream budget: max A/V or subtitle drift (e.g. 2000ms)
    #[arg(
        long = "budget-max-drift",
        visible_alias = "max-drift",
        value_name = "DURATION",
        help_heading = "CI budget"
    )]
    pub budget_max_drift: Option<String>,

    /// Stream budget probe window (default 30s when any budget flag is set)
    #[arg(
        long = "budget-duration",
        value_name = "SECS",
        help_heading = "CI budget"
    )]
    pub budget_duration: Option<u64>,

    /// Concurrent multi-CDN edge skew analysis (comma-separated URLs or label=URL pairs)
    #[arg(
        long = "multi-cdn",
        visible_alias = "cdn",
        value_name = "URL1,URL2,...",
        help_heading = "Multi-CDN"
    )]
    pub multi_cdn: Option<String>,

    /// Max live-edge skew across CDN edges before `ERR_CDN_SYNC_SKEW` (default 3000ms)
    #[arg(
        long = "max-cdn-skew-ms",
        visible_alias = "max-skew",
        value_name = "MS",
        default_value_t = 3000,
        help_heading = "Multi-CDN"
    )]
    pub max_cdn_skew_ms: i64,
}

/// Default `--timeout` for `--summary` and the export modes.
pub const DEFAULT_MONITOR_TIMEOUT_SECS: u64 = 8;
/// Default `--timeout` for `streamtop check`.
pub const DEFAULT_CHECK_TIMEOUT_SECS: f64 = 10.0;

fn parse_secs(raw: &str) -> Result<f64, String> {
    let secs: f64 = raw
        .trim()
        .parse()
        .map_err(|_| format!("`{raw}` is not a number of seconds"))?;
    if secs.is_finite() && secs >= 0.0 {
        Ok(secs)
    } else {
        Err(format!("`{raw}` is not a number of seconds"))
    }
}

/// Subcommands. With none, `streamtop <URL>...` opens the monitor.
#[derive(Debug, Subcommand)]
pub enum Command {
    #[command(
        visible_alias = "c",
        about = "Check every entry of an IPTV playlist (M3U, JSON, YAML) or a single HLS/DASH URL",
        after_help = CHECK_HELP
    )]
    Check(CheckArgs),
    #[command(
        visible_alias = "s",
        about = "Decode a SCTE-35 splice_info_section from Base64, hex, a file, or an HLS tag line",
        after_help = SCTE35_HELP
    )]
    Scte35(Scte35Args),
    #[command(
        visible_alias = "completion",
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
    /// Number of entries probed at the same time
    #[arg(short = 'j', long = "concurrency", visible_alias = "jobs", default_value_t = streamtop::models::AUDIT_CONCURRENCY, value_name = "N")]
    pub concurrency: usize,
    /// Output format
    #[arg(short = 'f', long = "format", value_enum, default_value_t = CheckFormat::Table)]
    pub format: CheckFormat,
    /// Write the report to FILE. JSON or CSV replaces stdout; table format also writes JSON here.
    #[arg(short = 'o', long = "output", value_name = "FILE")]
    pub output: Option<std::path::PathBuf>,
    /// Write an M3U playlist with the entries that are not dead
    #[arg(
        short = 'a',
        long = "alive-out",
        visible_alias = "alive",
        value_name = "FILE"
    )]
    pub alive_out: Option<std::path::PathBuf>,
    /// Exit with code 1 when any entry is dead
    #[arg(short = 'd', long = "fail-on-dead")]
    pub fail_on_dead: bool,
    /// Treat STALL as dead for --fail-on-dead and --alive-out
    #[arg(short = 's', long = "strict")]
    pub strict: bool,
    /// Per-entry time limit in seconds (from the global -t/--timeout, default 10)
    #[arg(skip = DEFAULT_CHECK_TIMEOUT_SECS)]
    pub timeout_secs: f64,
    /// Extra HTTP headers (from the global -H/--header)
    #[arg(skip)]
    pub headers: Vec<String>,
    /// User-Agent override (from the global -A/--user-agent)
    #[arg(skip)]
    pub user_agent: Option<String>,
}

/// `streamtop scte35`: decode one SCTE-35 `splice_info_section`.
#[derive(Debug, Args)]
pub struct Scte35Args {
    /// Base64 or hex payload, an HLS tag line, a file holding one of those (or the binary section), or - to read from stdin
    pub payload: String,
    /// Print JSON instead of text
    #[arg(short = 'j', long = "json")]
    pub json: bool,
    /// Exit 0 when the `CRC_32` is wrong or missing (still prints a warning)
    #[arg(short = 'i', long = "ignore-crc")]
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

/// Global options: accepted before or after a subcommand name.
const GLOBAL_OPTIONS: [&str; 3] = ["timeout", "headers", "user_agent"];

/// Parse a command line (including the program name). Clap errors, `--help` and
/// `--version` come back as `clap::Error`; call `.exit()` on them.
pub fn parse_invocation<I, T>(command_line: I) -> Result<Invocation, InvocationError>
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString> + Clone,
{
    let command_line = default_metrics_port(command_line.into_iter().map(Into::into).collect());
    let matches = Cli::command()
        .try_get_matches_from(command_line)
        .map_err(InvocationError::Clap)?;
    let mut cli = Cli::from_arg_matches(&matches).map_err(InvocationError::Clap)?;
    let Some(command) = cli.command.take() else {
        resolve_monitor_shorthands(&mut cli)?;
        return Ok(Invocation::Monitor(Box::new(cli)));
    };
    let (name, _) = matches
        .subcommand()
        .ok_or_else(|| InvocationError::Usage("subcommand matches missing".into()))?;
    reject_top_level_options(&matches, name, &GLOBAL_OPTIONS)?;
    Ok(match command {
        Command::Check(mut args) => {
            args.timeout_secs = cli.timeout.unwrap_or(DEFAULT_CHECK_TIMEOUT_SECS);
            args.headers = cli.headers;
            args.user_agent = cli.user_agent;
            Invocation::Check(args)
        }
        Command::Scte35(args) => Invocation::Scte35(args),
        Command::Completions(args) => Invocation::Completions(args),
        Command::Man(args) => Invocation::Man(args),
    })
}

/// `--prometheus` takes an optional port, and clap would read a following URL as
/// that port. When the next argument is not a port number, spell the default
/// out: `streamtop --metrics URL` means `--metrics=9184 URL`.
fn default_metrics_port(args: Vec<std::ffi::OsString>) -> Vec<std::ffi::OsString> {
    let mut out = Vec::with_capacity(args.len());
    let mut args = args.into_iter().peekable();
    while let Some(arg) = args.next() {
        let bare = arg == "--prometheus" || arg == "--metrics";
        let next_is_port = args
            .peek()
            .and_then(|next| next.to_str())
            .is_some_and(|next| !next.is_empty() && next.bytes().all(|b| b.is_ascii_digit()));
        if bare && !next_is_port {
            let mut joined = arg;
            joined.push("=9184");
            out.push(joined);
        } else {
            out.push(arg);
        }
        if out.last().is_some_and(|last| last == "--") {
            out.extend(args.by_ref());
        }
    }
    out
}

/// Monitor-mode conveniences, applied after clap parsing:
/// `--timeout` in whole seconds, `--vod` without a value taking the URL
/// argument, and a lone `.toml` file argument running as `--agent`.
fn resolve_monitor_shorthands(cli: &mut Cli) -> Result<(), InvocationError> {
    cli.timeout_secs = cli
        .timeout
        .map_or(DEFAULT_MONITOR_TIMEOUT_SECS, whole_seconds);
    if cli.vod.as_deref() == Some("") {
        if cli.url.len() != 1 {
            return Err(InvocationError::Usage(
                "--vod needs one URL: `streamtop --vod URL` or `streamtop URL --vod`".into(),
            ));
        }
        cli.vod = Some(cli.url.remove(0));
    }
    if cli.agent.is_none() && cli.url.len() == 1 && is_agent_config(&cli.url[0]) {
        cli.agent = Some(std::path::PathBuf::from(cli.url.remove(0)));
    }
    Ok(())
}

/// Round a validated, non-negative `--timeout` up to whole seconds.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // parse_secs rejects negative and non-finite values; `as` saturates huge ones
fn whole_seconds(secs: f64) -> u64 {
    secs.ceil() as u64
}

/// A local `.toml` file: streams are never TOML, agent configs are.
fn is_agent_config(arg: &str) -> bool {
    let path = std::path::Path::new(arg);
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("toml"))
        && path.is_file()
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
            // `streamtop check --version` prints the program version, not
            // clap's "streamtop-check" subcommand name.
            Self::Clap(e) if e.kind() == clap::error::ErrorKind::DisplayVersion => {
                println!("streamtop {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            }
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
        match parse(&["streamtop", "-s", "c", "file.m3u"]) {
            Err(InvocationError::Usage(msg)) => assert!(msg.contains("--summary"), "{msg}"),
            other => panic!("expected usage error, got {other:?}"),
        }
    }

    #[test]
    fn global_options_work_before_and_after_any_subcommand() {
        match parse(&[
            "streamtop",
            "check",
            "list.m3u",
            "-t",
            "5",
            "-H",
            "K: V",
            "-A",
            "ua/1",
        ]) {
            Ok(Invocation::Check(args)) => {
                assert!((args.timeout_secs - 5.0).abs() < f64::EPSILON);
                assert_eq!(args.headers, ["K: V"]);
                assert_eq!(args.user_agent.as_deref(), Some("ua/1"));
            }
            other => panic!("expected check, got {other:?}"),
        }
        // Accepted (and unused) by subcommands that make no requests.
        assert!(matches!(
            parse(&["streamtop", "--timeout", "5", "scte35", "/DAv"]),
            Ok(Invocation::Scte35(_))
        ));
        assert!(matches!(
            parse(&["streamtop", "-H", "K: V", "man"]),
            Ok(Invocation::Man(_))
        ));
    }

    #[test]
    fn short_monitor_flags() {
        let Ok(Invocation::Monitor(cli)) = parse(&[
            "streamtop",
            "-g",
            "-s",
            "-f",
            "json",
            "-t",
            "2.5",
            "-i",
            "500",
            "-p",
            "prod",
            "-e",
            "curl",
            "-F",
            "-T",
            "-E",
            "ev",
            "-w",
            "https://hooks.example/x",
            "-A",
            "ua/1",
            "URL",
        ]) else {
            panic!("expected monitor");
        };
        assert!(cli.grid && cli.summary && cli.full_segment && cli.tr101290);
        assert!(matches!(cli.summary_format, super::SummaryFormatArg::Json));
        assert_eq!(cli.timeout, Some(2.5));
        assert_eq!(cli.timeout_secs, 3, "rounded up to whole seconds");
        assert_eq!(cli.interval_ms, Some(500));
        assert_eq!(cli.profile.as_deref(), Some("prod"));
        assert_eq!(cli.export, ["curl"]);
        assert_eq!(
            cli.evidence_dir.as_deref(),
            Some(std::path::Path::new("ev"))
        );
        assert_eq!(cli.webhook.as_deref(), Some("https://hooks.example/x"));
        assert_eq!(cli.user_agent.as_deref(), Some("ua/1"));

        let Ok(Invocation::Monitor(cli)) = parse(&["streamtop", "-a", "agent.toml"]) else {
            panic!("expected monitor");
        };
        assert!(cli.agent.is_some());
        let Ok(Invocation::Monitor(cli)) = parse(&["streamtop", "-c", "A", "B"]) else {
            panic!("expected monitor");
        };
        assert_eq!(
            cli.compare.as_deref(),
            Some(&["A".to_string(), "B".to_string()][..])
        );
    }

    #[test]
    fn long_aliases() {
        let Ok(Invocation::Monitor(cli)) = parse(&[
            "streamtop",
            "--format",
            "sarif",
            "--ua",
            "ua/2",
            "--metrics",
            "--evidence",
            "ev",
            "--sei",
            "--drm",
            "--doh",
            "google",
            "--otel",
            "http://127.0.0.1:4318",
            "--alerts",
            "stall",
            "--step-summary",
            "sum.md",
            "--max-rtf",
            "1.5",
            "--max-ttfb",
            "2s",
            "--max-cc",
            "3",
            "--max-drift",
            "500ms",
            "--cdn",
            "a=https://a.example/x.m3u8,b=https://b.example/x.m3u8",
            "--max-skew",
            "100",
            "--full",
            "URL",
        ]) else {
            panic!("expected monitor");
        };
        assert!(matches!(cli.summary_format, super::SummaryFormatArg::Sarif));
        assert_eq!(cli.user_agent.as_deref(), Some("ua/2"));
        assert_eq!(cli.prometheus, Some(9184));
        assert!(cli.evidence_dir.is_some() && cli.probe_sei && cli.probe_drm && cli.full_segment);
        assert_eq!(cli.doh_provider.as_deref(), Some("google"));
        assert!(cli.otel_endpoint.is_some() && cli.alert_on.is_some());
        assert!(cli.github_step_summary.is_some() && cli.budget_max_rtf.is_some());
        assert!(cli.budget_max_ttfb.is_some() && cli.budget_max_cc_errors == Some(3));
        assert!(cli.budget_max_drift.is_some() && cli.multi_cdn.is_some());
        assert_eq!(cli.max_cdn_skew_ms, 100);
    }

    #[test]
    #[allow(clippy::too_many_lines)] // one argument per line, on purpose: every old flag
    fn every_old_long_flag_still_parses() {
        let Ok(Invocation::Monitor(cli)) = parse(&[
            "streamtop",
            "--grid",
            "--summary",
            "--summary-format",
            "json",
            "--timeout",
            "9",
            "--interval",
            "700",
            "--header",
            "K: V",
            "--user-agent",
            "ua/3",
            "--profile",
            "p",
            "--export",
            "har",
            "--probe-headers",
            "--full-segment",
            "--tr101290",
            "--probe-sei",
            "--probe-drm",
            "--clearkey",
            "00:11",
            "--doh-provider",
            "cloudflare",
            "--evidence-dir",
            "ev",
            "--evidence-segments",
            "1",
            "--evidence-max-bytes",
            "1000",
            "--evidence-segment-bytes",
            "100",
            "--evidence-min-interval",
            "5",
            "--evidence-max-dumps",
            "2",
            "--prometheus",
            "9200",
            "--metrics-bind",
            "0.0.0.0",
            "--metrics-token",
            "tok",
            "--otel-endpoint",
            "http://127.0.0.1:4318",
            "--webhook",
            "https://hooks.example/x",
            "--alert-on",
            "stall",
            "--allow-insecure-webhooks",
            "--allow-insecure-otel",
            "--github-step-summary",
            "s.md",
            "--budget-max-rtf",
            "1.2",
            "--budget-max-ttfb",
            "250ms",
            "--budget-max-cc-errors",
            "0",
            "--budget-max-drift",
            "2000ms",
            "--budget-duration",
            "30",
            "--multi-cdn",
            "https://a.example/x.m3u8,https://b.example/x.m3u8",
            "--max-cdn-skew-ms",
            "2500",
            "URL",
        ]) else {
            panic!("expected monitor");
        };
        assert_eq!(cli.timeout_secs, 9);
        assert_eq!(cli.prometheus, Some(9200));
        assert_eq!(cli.max_cdn_skew_ms, 2500);
        assert_eq!(cli.url, ["URL"]);
        for argv in [
            &["streamtop", "--agent", "a.toml"][..],
            &["streamtop", "--compare", "A", "B"][..],
            &["streamtop", "--vod", "URL"][..],
            &["streamtop", "--audit", "list.m3u"][..],
            &["streamtop", "URL", "--metrics"][..],
            &["streamtop", "--metrics", "URL"][..],
            &["streamtop", "--prometheus", "URL", "--grid"][..],
        ] {
            assert!(
                matches!(parse(argv), Ok(Invocation::Monitor(_))),
                "{argv:?}"
            );
        }
        match parse(&[
            "streamtop",
            "check",
            "list.m3u",
            "--timeout",
            "4",
            "--concurrency",
            "3",
            "--format",
            "csv",
            "--output",
            "r.csv",
            "--alive-out",
            "ok.m3u",
            "--fail-on-dead",
            "--strict",
            "--header",
            "K: V",
            "--user-agent",
            "ua",
        ]) {
            Ok(Invocation::Check(a)) => {
                assert!(a.fail_on_dead && a.strict && a.concurrency == 3);
                assert!(a.output.is_some() && a.alive_out.is_some());
            }
            other => panic!("expected check, got {other:?}"),
        }
        assert!(matches!(
            parse(&["streamtop", "scte35", "--json", "--ignore-crc", "/DAv"]),
            Ok(Invocation::Scte35(a)) if a.json && a.ignore_crc
        ));
    }

    #[test]
    fn short_subcommands_and_their_flags() {
        match parse(&[
            "streamtop",
            "c",
            "list.m3u",
            "-j",
            "4",
            "-a",
            "ok.m3u",
            "-d",
            "-s",
            "-f",
            "json",
            "-o",
            "r.json",
        ]) {
            Ok(Invocation::Check(a)) => {
                assert_eq!(a.input, "list.m3u");
                assert_eq!(a.concurrency, 4);
                assert!(a.fail_on_dead && a.strict && a.alive_out.is_some());
                assert!((a.timeout_secs - 10.0).abs() < f64::EPSILON);
            }
            other => panic!("expected check, got {other:?}"),
        }
        assert!(matches!(
            parse(&["streamtop", "check", "l.m3u", "--jobs", "2", "--alive", "ok.m3u"]),
            Ok(Invocation::Check(a)) if a.concurrency == 2 && a.alive_out.is_some()
        ));
        assert!(matches!(
            parse(&["streamtop", "s", "-j", "-i", "/DAv"]),
            Ok(Invocation::Scte35(a)) if a.json && a.ignore_crc
        ));
        assert!(matches!(
            parse(&["streamtop", "completion", "zsh"]),
            Ok(Invocation::Completions(_))
        ));
    }

    #[test]
    fn vod_without_a_value_uses_the_url_argument() {
        for argv in [
            &["streamtop", "https://a.example/v.m3u8", "--vod"][..],
            &["streamtop", "--vod", "https://a.example/v.m3u8"][..],
        ] {
            let Ok(Invocation::Monitor(cli)) = parse(argv) else {
                panic!("expected monitor for {argv:?}");
            };
            assert_eq!(cli.vod.as_deref(), Some("https://a.example/v.m3u8"));
            assert_eq!(cli.url, Vec::<String>::new());
        }
        assert!(matches!(
            parse(&["streamtop", "--vod"]),
            Err(InvocationError::Usage(_))
        ));
    }

    #[test]
    fn a_toml_file_argument_runs_as_an_agent_config() {
        let dir = std::env::temp_dir().join(format!("streamtop-cli-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let config = dir.join("agent.toml");
        std::fs::write(
            &config,
            "[[streams]]\nid = \"a\"\nurl = \"https://a.example/x.m3u8\"\n",
        )
        .unwrap();
        let arg = config.to_str().unwrap();
        let Ok(Invocation::Monitor(cli)) = parse(&["streamtop", arg]) else {
            panic!("expected monitor");
        };
        assert_eq!(cli.agent.as_deref(), Some(config.as_path()));
        assert_eq!(cli.url, Vec::<String>::new());
        // A .toml name that is not a local file stays a URL.
        let Ok(Invocation::Monitor(cli)) = parse(&["streamtop", "https://a.example/x.toml"]) else {
            panic!("expected monitor");
        };
        assert!(cli.agent.is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn metrics_before_a_url_keeps_the_url() {
        for (argv, port) in [
            (&["streamtop", "--metrics", "URL"][..], 9184),
            (&["streamtop", "--prometheus", "URL"][..], 9184),
            (&["streamtop", "--metrics", "9200", "URL"][..], 9200),
            (&["streamtop", "--prometheus=9300", "URL"][..], 9300),
            (&["streamtop", "URL", "--metrics"][..], 9184),
        ] {
            let Ok(Invocation::Monitor(cli)) = parse(argv) else {
                panic!("expected monitor for {argv:?}");
            };
            assert_eq!(cli.prometheus, Some(port), "{argv:?}");
            assert_eq!(cli.url, ["URL"], "{argv:?}");
        }
    }

    #[test]
    fn usage_names_streamtop_even_when_run_as_streamtop_exe() {
        let Err(InvocationError::Clap(err)) =
            parse_invocation(["C:\\bin\\streamtop.exe", "help", "check"])
        else {
            panic!("help should come back as a clap error");
        };
        let text = err.render().to_string();
        assert!(text.contains("Usage: streamtop check"), "{text}");
    }

    #[test]
    fn subcommand_version_is_the_program_version() {
        for argv in [
            &["streamtop", "check", "--version"][..],
            &["streamtop", "c", "-V"][..],
        ] {
            match parse(argv) {
                Err(InvocationError::Clap(e)) => {
                    assert_eq!(e.kind(), clap::error::ErrorKind::DisplayVersion);
                }
                other => panic!("expected version output, got {other:?}"),
            }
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
