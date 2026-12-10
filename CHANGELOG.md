# Changelog

## [1.10.0]

### Added

- Live HLS and DASH summaries track up to 32 distinct delivery outages, including detection time, elapsed duration, and recovery time when new media arrives. Grid tiles show waiting or stalled delivery and separate outage counts from alarms.

### Changed

- Summary JSON now uses schema version 8 and identifies the score as delivery health, not decoded playback quality. Consumers that validate against schema version 7 should update their schema before upgrading.

### Fixed

- Headless manifest failures still produce a JSON report. Segment fetch failures report the last known HTTP status and a redacted error.
- Finite VOD no longer reports a live buffer risk score.

## [1.9.0] - 2026-12-06

### Changed

- `check`, `scte35`, `completions`, and `man` are real subcommands instead of being matched on the first argument. `streamtop URL` still starts the monitor, and `streamtop help` and `streamtop help check` now print help. `--timeout`, `-H`, and `-A` are global: they work before or after a subcommand, so `streamtop -t 5 check list.m3u` and `streamtop check list.m3u -t 5` are the same, and `streamtop --timeout 5 scte35 CUE` no longer fails. Monitor-only options before a subcommand (for example `streamtop --grid check list.m3u`) are still a usage error with exit code 2, with a message that says the option does not apply. `streamtop check --version` prints `streamtop 1.9.0`.
- `streamtop scte35` checks the CRC-32 of the splice_info_section. A CRC mismatch or a section shorter than its `section_length` still prints the decode, then prints an error and exits 1. `--ignore-crc` prints a warning instead and exits 0. The payload can also be a file: a binary splice_info_section, or a text file with a cue or an HLS tag line.
- DASH manifests are parsed with `dash-mpd-core` instead of the full `dash-mpd` crate. streamtop only used its parser, and the change removes about 20 crates from the build.
- Clipboard support is a default `clipboard` feature. `cargo install streamtop --no-default-features` builds without the system clipboard dependency; copy shortcuts then report that the clipboard is unavailable.
- Release builds use fat LTO, one codegen unit, and stripped symbols. A Linux x86_64 build goes from 21.7 MB to 11.4 MB. Panics still unwind, so a panic in one polling task does not take down the process.

### Added

- Short flags and aliases for the common options. Every long option keeps working.
  - Monitor: `-g` (`--grid`), `-s` (`--summary`), `-f` (`--summary-format`, or `--format`), `-t` (`--timeout`), `-p` (`--profile`), `-e` (`--export`), `-a` (`--agent`), `-c` (`--compare`), `-F` (`--full-segment`, or `--full`), `-T` (`--tr101290`), `-E` (`--evidence-dir`, or `--evidence`), `-w` (`--webhook`).
  - Long aliases: `--sei`, `--drm`, `--doh`, `--metrics` (for `--prometheus`), `--otel`, `--alerts`, `--step-summary`, `--max-rtf`, `--max-ttfb`, `--max-cc`, `--max-drift`, `--cdn`, `--max-skew`, `--ua`.
  - Subcommands: `c` for `check`, `s` for `scte35`, `completion` for `completions`.
  - `check`: `-a` (`--alive-out`), `-d` (`--fail-on-dead`), `-s` (`--strict`), `--jobs` for `--concurrency`. `scte35`: `-j` (`--json`), `-i` (`--ignore-crc`).
- `streamtop agent.toml` runs an agent config, the same as `--agent agent.toml`. `--vod` without a value uses the URL argument: `streamtop URL --vod`.
- `--help` starts with common examples, and the options are grouped (probes, evidence, metrics and alerts, CI budget, multi-CDN).
- SCTE-35 CRC-32 is checked in live streams too: HLS `#EXT-OATCLS-SCTE35`, `#EXT-X-SCTE35`, and `EXT-X-DATERANGE` `SCTE35-*` attributes, DASH `EventStream` binary payloads, and in-band `emsg` boxes. A bad CRC logs a warning and adds a `SCTE35_CRC` finding with reason code `ERR_SCTE35_CRC_MISMATCH`, once per cue. The cue is still shown.

### Fixed

- Segment, variant, and key URIs are resolved against the final playlist URL after redirects. A playlist served through a CDN redirect used to resolve relative segment paths against the original host.
- When the first manifest fetch fails (5xx, a redirect loop, DNS or TLS errors), the monitor retries with backoff (doubling from the poll interval up to 30 seconds) and shows the error and the next retry in the UI. It used to stop polling until a restart. Headless `--summary` and `--export` runs keep retrying until `--timeout`, then report FAIL.
- `EXT-X-DATERANGE` `SCTE35-OUT=0x...` hex payloads were read as Base64 and never decoded.
- `streamtop --metrics URL` and `--prometheus URL` no longer read the URL as the port number. The port is optional (default 9184), and `--metrics 9200 URL` still sets it.
- Help and usage errors name the program `streamtop` on Windows too, instead of `streamtop.exe`.

- A relative `#EXT-X-KEY` URI (for example `URI="key.bin"`) is resolved against the playlist URL before the AES-128 key is fetched. It used to fail with "relative URL without a base".
- `url` is updated to 2.5.9 for RUSTSEC-2026-0592, and a yanked `pin-project-lite` release is replaced.

### Internal

- Unit tests for the HLS poller, the DASH poller, and segment fetching, plus chaos tests that run the real pollers against a local server: slow and missing segments, a frozen playlist, a media sequence gap, missing, short, and wrong AES-128 keys, 5xx responses, redirect loops, a flaky manifest, a CDN redirect, and an outage at startup. The mock server self-tests run once, in their own test binary, instead of once per integration test binary.
- CI builds and tests on Rust 1.88, the declared `rust-version`, and checks the build without default features.
- Crate-wide clippy allows for casts and long functions are replaced by allows on the module or item that needs them, with the reason. `container_probe` is split into `emsg`, `fmp4`, `ts`, and `nal` modules, and the CLI moved out of `main.rs`.
- `deny.toml` explains why the chrono unmaintained notice (RUSTSEC-2026-0543) stays ignored: there is no fixed release, and both m3u8-rs and dash-mpd-core require chrono.

## [1.8.0] - 2026-11-09

### Added

- Multi-stream grid. `streamtop URL1 URL2`, `streamtop --grid URL...`, or `streamtop --agent CONFIG --grid` shows each stream as a tile with status, bitrate, segment latency, and alarm counts. Arrow keys or `hjkl` move, Enter opens the existing single-stream dashboard, and `q` or Esc there returns to the grid. An 80x24 terminal shows a small page and scrolls.
- Opt-in evidence bundles. `--evidence-dir DIR` (or `evidence_dir` in the profile or agent config) writes a timestamped directory when a stall, continuity-counter error, or other alarm fires. The bundle keeps the last few manifests and segment request metadata (status, timings, redacted headers). `--evidence-segments N` also saves the downloaded bytes, capped per segment and in total. A minimum interval, a dump count, and a byte ceiling (default 32 MiB, hard maximum 1 GiB) stop a burst of alarms from filling the disk.

### Fixed

- `--otel-endpoint` and the agent `otel_endpoint` now export on the dashboard, grid, agent, Prometheus, and budget pollers. Spans were buffered and never flushed on those long-running paths.
- Agent configs with a duplicate stream id or an empty URL are rejected.
- `--agent` no longer ignores `--summary`, `--audit`, `--vod`, `--compare`, `--multi-cdn`, `--export`, or `--prometheus`.
- Passing URLs together with `--agent` is an error. The config file is the stream list.
- Error text redacts query tokens and userinfo in manifest, segment, VOD, LL-HLS, DoH, and multi-CDN failures.
- Evidence bundles redact query tokens on relative playlist URIs (`seg.ts?token=...`), not only on absolute http URLs.
- `streamtop check --output` help matches the table format, which still prints the table and writes JSON.

### Changed

- The winget installer manifest depends on `Microsoft.VCRedist.2015+.x64`. The Windows build imports `VCRUNTIME140.dll`, so a portable winget install gets that runtime.

## [1.7.1] - 2026-11-02

### Changed

- `streamtop check` and `--audit` report a reachable on-demand entry as `VOD` instead of `LIVE`. The JSON report has a new `vod` count; VOD entries count as working for `--fail-on-dead` and `--alive-out`.
- The `check` table header prints the capture time in whole seconds (UTC).

### Fixed

- `cargo install streamtop` from crates.io failed to compile: the reqwest `http3` feature needs `--cfg reqwest_unstable`, which was only set in the repository's `.cargo/config.toml` and is not read for registry installs. The feature is removed. reqwest 0.12 only uses HTTP/3 with prior knowledge, which streamtop never enabled, so connections were HTTP/1.1 or HTTP/2 before and after this change.
- `SHA256SUMS` lists bare file names, so `sha256sum -c` works in the download directory (the v1.7.0 file was replaced with the corrected one).
- `streamtop completions` and `streamtop man` no longer panic or print an error when stdout is closed early (for example `| head`).

## [1.7.0] - 2026-11-01

### Added

- `streamtop completions <bash|zsh|fish|powershell|elvish>` prints a shell completion script
- `streamtop man [check|scte35|completions]` prints a roff man page
- SCTE-35: `archive_allowed` and `device_restrictions` are decoded from the segmentation descriptor
- Summary JSON `schema_version` 7: `last_error`, VOD status, and `schemas/summary.v1.json` updated to match

### Fixed

- TR 101 290: PSI parsing reads the table after the pointer field and all PAT programs. PAT/PMT repetition and PCR intervals are measured on the PCR clock inside each segment window, and continuity, PTS and PCR state restarts per window, so gaps between segments are no longer reported as errors. The discontinuity indicator, duplicate packets and the 33-bit PCR wrap are handled. Orphan PIDs and sync loss are reported once
- DASH: the poller probes the live-edge media segment, a static MPD is reported as VOD, and glass-to-glass latency uses segment availability. `ABR_AUDIO_MISSING` is no longer raised when audio is in its own AdaptationSet or `EXT-X-MEDIA` group
- SCTE-35 segmentation type names for 0x34 and 0x35 follow Table 23
- `--summary` reports VOD streams as VOD instead of a failure, shows `No data` health when nothing was measured, and does not count the same finding twice
- SARIF output reports each finding once
- HAR export records the manifest status
- A response that is not a playlist (for example an HTML page) gives a short error instead of a parser byte dump
- The dashboard, picker and compare views exit with a clear message when there is no terminal, instead of a raw-mode error
- `--prometheus` combined with `--summary`, `--audit`, `--export`, `--multi-cdn`, `--compare` or `--vod` is rejected; before, the other flags were silently ignored and the exporter ran until stopped
- No ANSI color codes when output is piped or `NO_COLOR` is set. Error reports are shorter

### Changed

- The TUI status badge for VOD uses its own color
- The MPD info log prints values instead of `Some(..)`

## [1.6.0] - 2026-11-01

### Added

- `streamtop check <playlist|url>`: probes every playlist entry concurrently with a per-entry timeout (`--timeout`, `--concurrency`) and prints a table, JSON, or CSV (`--format`, `--output`). `--alive-out FILE` writes an M3U with the entries that are not dead, `--fail-on-dead` exits 1 when any entry is dead, `--strict` counts stalls as dead
- `streamtop scte35 <payload>`: decodes one SCTE-35 `splice_info_section` from Base64, hex (with or without `0x`), an HLS tag line, or stdin, as text or `--json`
- Documentation site at https://jorji49.github.io/streamtop/ (install, usage, IPTV checking, SCTE-35, CI, comparison with other tools, limits, FAQ)

### Fixed

- SCTE-35 UPID type names follow SCTE-35 Table 21 (for example 0x08 is TI and 0x0A is EIDR; before, names from 0x06 on were shifted)
- SCTE-35 segmentation type names follow Table 23 (0x36 and 0x37 are Distributor Placement Opportunity, 0x22 and 0x23 are Break Start and End, 0x19 is Program Start In Progress, 0x40 is Unscheduled Event Start). Added the missing types

### Changed

- README shortened; details moved to the documentation site

## [1.5.5] - 2026-11-01

### Added

- Prebuilt Linux binaries for `aarch64-unknown-linux-gnu`, `x86_64-unknown-linux-musl` and `aarch64-unknown-linux-musl`. `cargo binstall streamtop` picks them up on those targets

### Changed

- README: Arch Linux steps build the local `PKGBUILD` from its own directory

## [1.5.4] - 2026-10-29

### Fixed

- ABR panel shows manifest vs wire mismatch rows even when the ladder has no warnings
- Cycling preset log filters with `f` clears an active regex filter, so the preset is the filter actually applied. The log title says `filter` or `regex` to match
- Event log and compare panes show a waiting or no-match line instead of an empty box
- Compare pane truncation stays within the column width (a single ellipsis character instead of three dots)
- Toast width counts characters instead of bytes
- Help overlay and README describe `F` as clearing any log filter

### Changed

- Semver-compatible lockfile updates (backtrace, brotli, pest, rustix, unicode-width, xattr). oxideav-core stays at 0.1.41 because 0.1.42 needs Rust 1.95
- GitHub Action pins refreshed (rust-cache v2.9.3, setup-python v7.1.0, docker/login-action v4.7.0, taiki-e/install-action v2.88.0)
- README: install and first run command under the demo, Terminal Trove badge links to the streamtop page
- AUR `PKGBUILD` declares `glibc` and `gcc-libs` runtime dependencies

## [1.5.3] - 2026-10-14

### Security

- Replace unmaintained `serde_yaml` / `unsafe-libyaml` with `serde_norway`
- Bump ratatui to 0.30 (drops unsound `lru` 0.12 and unmaintained `paste`)
- `cargo deny check` in CI
- Rust 1.99 toolchain; MSRV 1.88 (ratatui 0.30)
- Refresh GitHub Action pins (checkout v7, artifact upload v7 / download v8, Docker actions v4/v6/v7)
- Correct the `docker/setup-buildx-action` v4.4.1 pin. The previous SHA was not a commit, so Docker Publish failed while resolving actions
- Docker Publish builds on a main push and pushes an image only from a manual workflow dispatch

### Fixed

- Initial playlist and audit downloads honor `MAX_MANIFEST_BYTES` (10 MB). Local files are read with the same cap
- Local segment probe reads the wire window instead of the whole file. Full downloads stop at 32 MB
- WHEP detection matches a `whep` path segment on an HTTP(S) URL and ignores playlist extensions and query strings
- WHEP `m=` lines record payload types (the format field was read one token too far, so it was always dropped)
- `--timeout` applies to WHEP probes and multi-CDN summary (previously WHEP used the 4s client timeout, and multi-CDN forced at least 8s)
- Socket traces time out DNS lookup and the HTTP read, not only TCP connect and TLS handshake
- SCTE-35 break duration and short MPEG-TS packets return errors instead of panicking

### Changed

- Tokio features limited to the ones the binary uses
- Direct dependency bumps that stay source-compatible: axum 0.8, base64 0.23, webpki-roots 1, toml 1, directories 6, crossterm 0.29
- Docker image: Rust 1.99, Alpine 3.24, non-root `streamtop` user, build context is the compiler inputs only
- README: `--full-segment`, Arch `PKGBUILD`, Scoop. Drop the Awesome IPTV badge (the list does not include this project). Winget remains unpublished

### Not upgraded

- reqwest stays on 0.12. 0.13 renames the rustls feature and defaults to aws-lc-rs, which is a poor fit for the Alpine musl image that uses ring
- dash-mpd stays on 0.20. 0.21 removes the public MPD DOM (`parse`, `Period`, `AdaptationSet`) this crate uses

## [1.5.2] - 2026-09-23

### Security

- rustls 0.23.45 (RUSTSEC-2026-0285 / GHSA-2mjx-qc3c-rqvc)

### Changed

- README install: drop Winget claim until microsoft/winget-pkgs merge; keep cargo, Homebrew, Docker, GitHub binaries

## [1.5.1] - 2026-09-09

### Added

- CDN edge detection: JOCDN, Medianova (MNCDN), Edgio, Lumen (Level3), Gcore
- Hermetic fixtures: AES-128 `#EXT-X-KEY`, DASH `UTCTiming`, CDN 302 hop, media-sequence gap

### Changed

- `ManifestPoller` split into `src/engine/poller/` modules (behavior unchanged)
- TUI/docs: linter score wording (summary JSON SHI fields unchanged, schema v6)
- README Limits: no decode, G2G estimate, WHEP signaling-only, TR 101 290 probe window

## [1.5.0] - 2026-09-04

### Removed

- `--simulate-player`, `--throttle-kbps`, `--simulated-rtt-ms`, and `synthetic_qoe` summary/metrics/UI
- `--prefer-http2` noop flag
- Legacy `--export-*` shims; use `--export` only
- CLI aliases `--metrics-port`, `range-probe`, `matrix`, `headless`

### Changed

- Summary JSON schema version 6 (drops `synthetic_qoe`)
- Transport I/O drop reason code: `ERR_TCP_IO_RESET` (was `ERR_DPI_TCP_RESET`)
- Docker build copies `.cargo/config.toml` for `reqwest_unstable` / HTTP/3
- README and packaging docs trimmed of persona/SEO and stale CLI examples

## [1.4.0] - 2026-09-01

### Added

- DNS-over-HTTPS resolver (`--doh-provider cloudflare|google|<URL>`): pure-Rust JSON API lookup, `doh_ms` wire timing, Prometheus `streamtop_dns_doh_duration_seconds`, reason code `ERR_DOH_RESOLUTION_FAILED`
- WHEP signaling probe: HTTP POST SDP offer, parse 200/201 answer (TTFB, codecs, ICE candidates, `a=msid` stream IDs); no media decode
- SARIF v2.1.0 export: `--summary-format sarif` and `--export sarif[:FILE]` with `ruleId` mapped to `DiagnosticReasonCode`
- GitHub Actions step summary: `--github-step-summary FILE` or auto-write via `GITHUB_STEP_SUMMARY` on `--summary` and budget runs (SHI, RTF, Part RTF, TR 101 290 P1/P2, ABR ladder, budget verdict)
- LL-HLS part telemetry: `#EXT-X-PART` / `PRELOAD-HINT` part TTFB, download ms, Part RTF; Prometheus `streamtop_part_dl_duration_ratio`; `ERR_PART_RTF_STALL` on stall
- In-memory AES-128-CBC probe decryption for `#EXT-X-KEY` segments (TR 101 290 and SCTE-35 wire analysis without H.264/AAC decoders)
- Unified export CLI: `--export FORMAT[:FILE]` for `report-html`, `report-json`, `curl`, `har`, `incident`, `grafana`, `sarif` (repeatable)
- Stream budget mode: `--budget-max-rtf`, `--budget-max-ttfb`, `--budget-max-cc-errors`, `--budget-max-drift`, `--budget-duration`
- Summary JSON v5 optional fields: `http_version`, `transfer_ms`, `quic_handshake_ms`, `multi_cdn_skew`
- HTTP/3 (QUIC) ALPN via reqwest `http3` feature; handshake timing on negotiated h3 responses
- Prometheus: `streamtop_http_version{version}`, `streamtop_quic_handshake_seconds`, `streamtop_quic_stream_resets_total`
- Multi-CDN skew matrix: `--multi-cdn URL1,URL2,...`, `--max-cdn-skew-ms`, reason code `ERR_CDN_SYNC_SKEW`
- Zero-heap TUI draw path: `UiRenderCache` stores pre-built `Paragraph` widgets for header and segment panels
- Middlebox heuristics wired: `ERR_DPI_TCP_RESET`, redirect cycle/limit via `ERR_HTTP_REDIRECT_LOOP`

### Changed

- Export flags consolidated under `--export`; legacy `--export-*` aliases hidden and emit deprecation warnings
- Bounded stream reader hardening for infinite chunked MPEG-TS responses (`PROBE_READ_TIMEOUT_SECS`)
- HTTP redirect policy detects cycles and hop limits; auth headers preserved on valid hops
- ABR ladder alignment linter (`ERR_ABR_VARIANT_MISALIGNMENT`)
- Summary JSON schema version 5 (was v4 in pre-release notes)

### Removed

- Raw `srt://` and `rtmp://` ingest probes and `ingest_stats` summary field; use WHEP HTTP endpoints
- Experimental active `--anti-dpi` raw socket stub; `middlebox.rs` retained as passive heuristics only

### Deprecated

- Legacy export flags: `--export-curl`, `--export-har`, `--export-report`, `--export-grafana`, `--export-incident`

## [1.3.2] - 2026-08-30

- Real-Time Factor (RTF): download-to-duration ratio on each segment (`dl_to_dur_ratio`)
- Stall risk states: Normal (<0.70x), Elevated (0.70x-1.00x), Draining (>1.00x)
- TUI Status and Last Segment panels show color-coded RTF indicator
- Prometheus gauge `streamtop_segment_dl_duration_ratio`
- Headless summary JSON, agent logs, and diagnostic exports include `dl_to_dur_ratio`

## [1.3.1] - 2026-08-30

- Inband DASH `emsg` box parsing and DAI cross-layer validation
- Apple FairPlay `cbcs` 1:9 sub-sample staging decryption (ClearKey probe)
- Self-contained HTML incident and compliance export (`--export-report`)
- Interactive compiled regex modal overlay in TUI (`/`)
- Multi-stream headless agent daemon (`streamtop --agent config.toml`)
- Zero-panic refactor: `slice_util` bounds-safe indexing, pedantic clippy clean, ~40 clone sites removed

## 1.3.0

- Inband DASH `emsg` SCTE-35 extraction and DAI cross-layer validation
- FairPlay `cbcs` 1:9 staging ClearKey pattern decrypt (pure Rust AES-CBC)
- Self-contained HTML/JSON compliance reports (`--export-report`)
- TUI regex log filter modal (`/` overlay with live syntax validation)
- Multi-stream headless agent (`--agent agent.toml`) with aggregated `/metrics`
- OTLP metric batches on `/v1/metrics`; Grafana dashboard v4 (DAI, ClearKey, agent)
- Summary schema v4; `streamtop_inband_emsg_total`, `streamtop_ad_mismatch_total` metrics
- Agent stream cap (64), bounded 512-event channels, streaming HTML report writer
- E2E harness covers export-report, agent fleet, schema v4, cbcs staging
- CI release gates: promote-release verifies check/e2e/audit/typos jobs; Docker tag push removed

## 1.1.2

- Webhook delivery is bounded and invalid `--alert-on` values fail fast
- Separate insecure destination flags for webhooks, OTLP, and ingest
- Audit terminal output redacts signed URLs and error text
- Summary schema v3 is fully validated in Linux and Windows E2E
- QoE and TR 101 290 panels added to the Grafana dashboard
- Deterministic release archives, SHA256SUMS, and package hash verification
- CI supply-chain hardening: locked builds, pinned actions, audit/fuzz gates, SBOM and provenance
- Expanded CLI E2E, profile options, security policy, CODEOWNERS, and dependency updates

## 1.1.1

- README: product overview, use cases, FAQ, 1.1.0 feature docs (TR 101 290, SEI, SRT/RTMP, QoE)
- README: SEO-friendly headings and alt text; Winget PR link -> #426121
- Cargo.toml: expanded crate description and keywords
- GitHub repo description and topics sync
- Packaging manifests bumped to 1.1.1
- E2E: mock `/health` wait loop (Windows CI race fix)
- CI: typos spellcheck job; release build gated on e2e + e2e-windows

## 1.1.0

- TR 101 290 P1/P2 MPEG-TS engine (`--tr101290`)
- Synthetic QoE player sim (`--simulate-player`, `--throttle-kbps`, `--simulated-rtt-ms`)
- SEI/HDR/CEA probe (`--probe-sei`)
- SRT/RTMP ingest routing and `ingest_stats` in summary JSON
- Summary schema v3: `tr101290`, `synthetic_qoe`, `sei_metadata`, `ingest_stats`
- Hermetic E2E harness: `tests/e2e_verify.sh`, native `tests/e2e_verify.ps1`, Python mock (HTTP/SRT/RTMP)
- SSRF: pinned OTLP/DRM GET, ingest target validation, fMP4 box size cap, OTEL span buffer bound
- Prometheus: `streamtop_qoe_rebuffer_risk`, `streamtop_tr101290_p1/p2_violations_total`
- TUI overlays: `t` TR101290, `s` SEI, `y` QoE

## 1.0.1

- CI: skip crates.io publish when the version is already on the index
- Summary JSON: fill `subtitle_drift_ms` from AvSync log lines
- README: `--vod` and `--otel-endpoint` usage

## 1.0.0

- Unified glass-to-glass latency engine: `prft` + HLS PDT + DASH publish time → `g2g_total_ms`, ingestion lag, edge propagation
- Virtual ABR buffer model: rebuffer probability, stall risk index, ladder switch / ping-pong detection
- Deep PSSH inspection from MPD and fMP4 wire probe (Widevine, PlayReady, FairPlay, ClearKey, KIDs)
- Subtitle PTS drift detector for WebVTT/TTML vs video timeline (±200ms linter threshold)
- Mock server scenarios: stall delay, out-of-order LL-HLS parts, subtitle drift, corrupt PSSH
- OpenTelemetry: W3C `traceparent` injection; spans for manifest, DNS, TCP, TLS, TTFB, wire parse, segment download, G2G
- Summary JSON schema v2 fields; Prometheus: `g2g_total_ms`, `rebuffer_probability_pct`, `stall_risk_index`
- Grafana dashboard v2: datasource variable, G2G / rebuffer / stall-risk panels, non-overlapping 24-column grid

## 0.3.5

- fMP4/MPEG-TS wire timing: sidx, trun, PTS gaps, TS CC/PCR drift, cross-segment tracker
- LL-DASH: ServiceDescription latency, availabilityTimeOffset, UTCTiming, CTE detection, production drift
- SCTE-35: UPID types, auto-return, sub-segment alignment, full segmentation descriptors
- `--vod`: one-shot VOD playlist/MPD crawl with ladder validation and summary.v1 output
- `--otel-endpoint`: OTLP/HTTP JSON trace export for DNS/TLS/TTFB/segment spans
- Hermetic mock streaming server scenarios (stall, drift, 404, corrupt fMP4, SCTE-35)
- cargo-fuzz targets: HLS, MPD, container_probe, SCTE-35

## 0.3.4

- Require `--metrics-token` (or `STREAMTOP_METRICS_TOKEN`) when `--metrics-bind` is not loopback
- DRM probe (`--probe-drm`): same SSRF rules as webhooks; HTTP redirects disabled
- Metrics auth: case-insensitive `Bearer`; empty tokens ignored
- Redact URL userinfo, fragment params, and more CDN query keys; scrub URLs in the TUI status line
- Block additional webhook metadata / `.local` hostnames
- Docker metrics example documents the required token
- CI: `cargo audit` job

## 0.3.3

- Cross-segment GOP interval from keyframe PTS (`gop_duration_sec`, `is_fixed_cadence`)
- TUI: GOP / audio wire info (IDR/Delta badges; Last Segment lines)
- Metrics: Bearer-only auth; removed `?token=`; constant-time compare
- `streamtop_channel_dropped_total` and `dropped_events` in summary / diagnostic JSON
- Scoop / Winget / Homebrew / AUR manifests for 0.3.3
- Tag-triggered crates.io publish; Docker concurrency + path filters
- Tests for GOP cadence, Bearer auth, channel drops
- Grafana panel for channel drops

## 0.3.2

- Webhook SSRF blocking; `--allow-insecure-webhooks` override
- Redact secrets in diagnostic JSON, DRM logs, audit JSON/CSV
- Compare pause ring buffer (256) with replay on resume
- Grafana: DRM TTFB, LL-HLS part duration, codec mismatch panels
- `probe_drm` in `config.toml` profiles
- Live HLS smoke: retries + soft-fail (does not block main CI)
- Tests: mock poller, compare pause buffer, audit redaction
- Fix cargo-binstall `pkg-fmt` and release asset URLs
- Sync `Cargo.lock` package version for Docker `--locked` builds
- Slack/Discord webhooks, redact helpers, CDN/DRM/SCTE detail, Prometheus histograms, compare mode

## 0.3.1

- Windows release zip no longer embeds Scoop/AUR/Winget manifests
- Winget multi-file manifests (zip + portable nested exe)
- Scoop bucket at `bucket/streamtop.json`
- README install commands match current packaging

## 0.3.0

- Quick Play (`p`): `mpv` / `ffplay` with active URL and `-H`/`-A` headers
- LL-HLS part timing and status badge
- Readable SCTE-35 command names in the log
- `--export-grafana` → `streamtop-grafana.json`
- Prometheus `streamtop_bitstream_fps`
- Packaging: deb / binstall / Homebrew / Scoop / AUR / Winget / Docker / GHCR
- Published on [crates.io](https://crates.io/crates/streamtop)

## 0.2.1

- DASH duration when Representation omits `@timescale`
- DASH Seq / Target / DVR / buffer inflated by bad duration
- Wire FPS/resolution; DNS/TCP/TLS/TTFB; binary SCTE-35; `--compare`; `--webhook`
- rustls CryptoProvider install
- CI for Linux / macOS / Windows + release artifacts
- User-facing README

## 0.2.0

- ABR FPS from HLS `FRAME-RATE` / DASH `@frameRate`
- `Space` exports `diagnostics/<channel>_<timestamp>.json`
- LL-HLS `_HLS_msn` / `_HLS_part`, PRELOAD-HINT range probe
- DASH ContentProtection DRM badges; Prometheus metrics
- Stricter `--summary` PASS rules; fixture tests
- LICENSE, CI, `.gitignore`

## 0.1.0

- Initial HLS/DASH TUI, IPTV picker, audit, summary, CDN/SHI diagnostics
