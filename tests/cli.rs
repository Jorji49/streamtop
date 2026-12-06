//! Runs the built `streamtop` binary to check argument handling end to end.

use std::io::Write;
use std::process::{Command, Output};

fn streamtop(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_streamtop"))
        .args(args)
        .env("NO_COLOR", "1")
        .output()
        .expect("run streamtop")
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

/// A one-entry playlist whose stream refuses connections, so `check` finishes
/// quickly without network access.
fn dead_playlist(dir: &std::path::Path) -> std::path::PathBuf {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    drop(listener);
    let path = dir.join(format!("dead-{port}.m3u"));
    let mut f = std::fs::File::create(&path).expect("create playlist");
    writeln!(
        f,
        "#EXTM3U\n#EXTINF:-1,dead\nhttp://127.0.0.1:{port}/live.m3u8"
    )
    .expect("write playlist");
    path
}

#[test]
fn help_subcommand_prints_help_and_exits_zero() {
    let out = streamtop(&["help"]);
    assert_eq!(out.status.code(), Some(0), "stderr: {}", stderr(&out));
    let text = stdout(&out);
    assert!(text.contains("Usage: streamtop"), "{text}");
    assert!(text.contains("check"), "{text}");
    assert!(!stderr(&out).contains("not a URL"));
}

#[test]
fn help_check_prints_check_help() {
    let out = streamtop(&["help", "check"]);
    assert_eq!(out.status.code(), Some(0));
    assert!(stdout(&out).contains("Usage: streamtop check"));
}

#[test]
fn timeout_before_check_runs_check_with_that_timeout() {
    let dir = std::env::temp_dir();
    let playlist = dead_playlist(&dir);
    let out = streamtop(&["--timeout", "5", "check", playlist.to_str().expect("utf8")]);
    let err = stderr(&out);
    assert!(err.contains("streamtop check: 1 entries"), "{err}");
    assert!(err.contains("5s timeout"), "{err}");
    assert_eq!(out.status.code(), Some(0), "{err}");
    assert!(stdout(&out).contains("ERROR"));
    let out = streamtop(&[
        "--timeout",
        "5",
        "check",
        "--fail-on-dead",
        playlist.to_str().expect("utf8"),
    ]);
    assert_eq!(out.status.code(), Some(1));
    let _ = std::fs::remove_file(playlist);
}

#[test]
fn monitor_flag_before_check_is_a_usage_error() {
    let out = streamtop(&["--grid", "check", "list.m3u"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(stderr(&out).contains("--grid does not apply"));
}

#[test]
fn unknown_input_is_still_treated_as_a_stream() {
    let out = streamtop(&["/definitely/not/here.m3u8"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("not a URL or an existing file"));
}

const GOOD_SCTE35: &str = "/DAvAAAAAAAA///wFAVIAACPf+/+c2nALv4AUsz1AAAAAAAKAAhDVUVJAAABNWLbowo=";
// Same section with the last CRC byte changed from 0x0a to 0x00.
const BAD_CRC_SCTE35: &str = "/DAvAAAAAAAA///wFAVIAACPf+/+c2nALv4AUsz1AAAAAAAKAAhDVUVJAAABNWLbowA=";

#[test]
fn scte35_good_crc_exits_zero() {
    let out = streamtop(&["scte35", GOOD_SCTE35]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert!(
        stdout(&out).contains("Splice Insert (0x05)"),
        "{}",
        stdout(&out)
    );
    assert!(stderr(&out).is_empty(), "{}", stderr(&out));
}

#[test]
fn scte35_bad_crc_warns_and_exits_one() {
    let out = streamtop(&["scte35", BAD_CRC_SCTE35]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("CRC_32 mismatch"), "{}", stderr(&out));
    // The decode is still printed so the section can be inspected.
    assert_ne!(stdout(&out), "");
}

#[test]
fn scte35_ignore_crc_exits_zero_with_a_warning() {
    let out = streamtop(&["scte35", "--ignore-crc", BAD_CRC_SCTE35]);
    assert_eq!(out.status.code(), Some(0));
    assert!(stderr(&out).contains("warning: CRC_32 mismatch"));
}

#[test]
fn scte35_truncated_section_is_reported() {
    // First 40 of the 50 bytes: header and command, CRC cut off.
    let out = streamtop(&[
        "scte35",
        "0xfc302f000000000000fffff01405480000008f7fefe7369c02efe0052ccf5000000000000a0008",
    ]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("CRC_32 not checked"),
        "{}",
        stderr(&out)
    );
}

#[test]
fn completions_and_man_still_work() {
    let out = streamtop(&["completions", "bash"]);
    assert_eq!(out.status.code(), Some(0));
    assert!(stdout(&out).contains("streamtop"));
    let out = streamtop(&["man", "check"]);
    assert_eq!(out.status.code(), Some(0));
    assert!(stdout(&out).contains(".TH streamtop-check 1"));
}

#[test]
fn subcommand_version_prints_the_program_version() {
    for args in [
        &["check", "--version"][..],
        &["c", "-V"][..],
        &["--version"][..],
    ] {
        let out = streamtop(args);
        assert_eq!(out.status.code(), Some(0));
        assert_eq!(
            stdout(&out).trim(),
            format!("streamtop {}", env!("CARGO_PKG_VERSION")),
            "{args:?}"
        );
    }
}

#[test]
fn short_check_alias_and_flags_after_the_subcommand() {
    let dir = std::env::temp_dir();
    let playlist = dead_playlist(&dir);
    let path = playlist.to_str().expect("utf8");
    let out = streamtop(&["c", path, "-t", "4", "-d"]);
    let err = stderr(&out);
    assert!(err.contains("4s timeout"), "{err}");
    assert_eq!(out.status.code(), Some(1), "{err}");
    // The old spelling still works.
    let out = streamtop(&["check", "--timeout", "4", "--fail-on-dead", path]);
    assert_eq!(out.status.code(), Some(1));
    let _ = std::fs::remove_file(playlist);
}

#[test]
fn short_scte35_alias_reads_a_file() {
    use base64::Engine as _;
    let dir = std::env::temp_dir().join(format!("streamtop-scte35-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("dir");
    let bin = dir.join("cue.bin");
    std::fs::write(
        &bin,
        base64::engine::general_purpose::STANDARD
            .decode(GOOD_SCTE35)
            .expect("b64"),
    )
    .expect("write");
    let out = streamtop(&["s", bin.to_str().expect("utf8")]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert!(stdout(&out).contains("Splice Insert"));

    let text = dir.join("playlist.m3u8");
    std::fs::write(
        &text,
        format!("#EXTM3U\n#EXT-OATCLS-SCTE35:{BAD_CRC_SCTE35}\n#EXTINF:2.0,\nseg.ts\n"),
    )
    .expect("write");
    let out = streamtop(&["s", "-j", text.to_str().expect("utf8")]);
    assert_eq!(out.status.code(), Some(1), "bad CRC still fails");
    let out = streamtop(&["s", "-j", "-i", text.to_str().expect("utf8")]);
    assert_eq!(out.status.code(), Some(0));
    assert!(stdout(&out).contains("\"splice_event_id\""));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn global_option_before_scte35_is_accepted() {
    let out = streamtop(&["--timeout", "5", "scte35", GOOD_SCTE35]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
}

#[test]
fn help_lists_examples_and_short_forms() {
    let out = streamtop(&["--help"]);
    let text = stdout(&out);
    assert!(text.contains("Examples:"), "{text}");
    assert!(text.contains("-s, --summary"), "{text}");
    assert!(text.contains("[alias: c]"), "{text}");
}
