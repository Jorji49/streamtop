# Quick start

```bash
# HLS live stream
streamtop "https://example.com/master.m3u8"

# MPEG-DASH
streamtop "https://example.com/manifest.mpd"

# IPTV channel list: opens a channel picker
streamtop ./channels.m3u

# MPEG-TS TR 101 290 checks and SEI metadata
streamtop "https://example.com/live.m3u8" -T --sei

# Headless PASS/FAIL for CI (long form: --summary --summary-format json --timeout 10)
streamtop "https://example.com/master.m3u8" -s -f json -t 10

# Several live streams in one grid
streamtop URL1 URL2 URL3

# Agent config with a list of streams (same as --agent agent.toml)
streamtop agent.toml
```

Segment fetches are range probes by default: streamtop requests only the first bytes of each segment, which is enough for header, container, and timing checks. Pass `--full-segment` to download whole segments (up to 32 MB) instead.

## Common options

| Option | Meaning |
|--------|---------|
| `-H "Key: Value"` | Extra HTTP header, repeatable |
| `-A <UA>`, `--ua <UA>` | User-Agent |
| `-t <SECS>` | Listen time for `-s` and exports, or the per-entry limit for `check` |
| `-s`, `-f json` | Headless summary, and its format (`text`, `json`, `sarif`) |
| `-g`, `-c A B`, `-a FILE` | Grid, compare two streams, agent config |
| `-E <DIR>`, `-w <URL>`, `--metrics` | Evidence bundles, webhook, Prometheus `/metrics` |
| `-i <MS>` | Manifest poll interval in milliseconds |
| `-p`, `--profile <NAME>` | Load a named profile from `~/.config/streamtop/config.toml` (see `config.example.toml`) |
| `-F`, `--full-segment` | Download full segments instead of range probes |
| `-T`, `--tr101290` | ETSI TR 101 290 P1/P2 checks on the MPEG-TS probe window |
| `--sei`, `--probe-sei` | H.264/H.265 SEI: captions (CEA-608/708) and HDR metadata |
| `--drm`, `--probe-drm` | License server / `EXT-X-KEY` / DASH `LA_URL` TTFB |
| `--clearkey KID:KEY` | Staging ClearKey for encrypted probe checks |
| `--doh`, `--doh-provider cloudflare\|google\|<URL>` | DNS-over-HTTPS timing |

`-t`, `-H`, and `-A` also work after a subcommand: `streamtop c list.m3u -t 5`. `streamtop c` and `streamtop s` are short for `streamtop check` and `streamtop scte35`. Every long option keeps working.

Run `streamtop --help` for the full list.
