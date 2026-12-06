//! `streamtop scte35`: decode one SCTE-35 `splice_info_section`.

use std::io;
use std::process::ExitCode;

use color_eyre::eyre::{eyre, Result, WrapErr};

use streamtop::engine::scte35::{
    check_scte35_crc, decode_cli_input, parse_scte35_bytes, render_text, Scte35Crc,
};

use super::Scte35Args;

pub fn run_scte35(args: &Scte35Args) -> Result<ExitCode> {
    let bytes = if args.payload == "-" {
        let mut buf = String::new();
        io::Read::read_to_string(&mut io::stdin().lock(), &mut buf).wrap_err("read stdin")?;
        decode_text(&buf)?
    } else if std::path::Path::new(&args.payload).is_file() {
        read_payload_file(std::path::Path::new(&args.payload))?
    } else {
        decode_text(&args.payload)?
    };
    let Some(section) = parse_scte35_bytes(&bytes) else {
        eprintln!(
            "not a valid splice_info_section ({} bytes, first byte 0x{:02x})",
            bytes.len(),
            bytes.first().copied().unwrap_or(0)
        );
        return Ok(ExitCode::from(1));
    };
    let crc = check_scte35_crc(&bytes);
    if args.json {
        println!("{}", serde_json::to_string_pretty(&section)?);
    } else {
        print!("{}", render_text(&section));
    }
    let problem = match crc {
        Scte35Crc::Valid => return Ok(ExitCode::SUCCESS),
        Scte35Crc::Mismatch { stored, computed } => format!(
            "CRC_32 mismatch: section carries 0x{stored:08x}, bytes give 0x{computed:08x}"
        ),
        Scte35Crc::Truncated {
            declared_len,
            actual_len,
        } => format!(
            "section_length says {declared_len} bytes but only {actual_len} were given; CRC_32 not checked"
        ),
    };
    if args.ignore_crc {
        eprintln!("warning: {problem}");
        Ok(ExitCode::SUCCESS)
    } else {
        eprintln!("error: {problem} (--ignore-crc decodes anyway and exits 0)");
        Ok(ExitCode::from(1))
    }
}

/// Largest file `streamtop scte35 FILE` reads; one section is at most 4 KiB.
const MAX_PAYLOAD_FILE_BYTES: u64 = 1024 * 1024;

fn decode_text(raw: &str) -> Result<Vec<u8>> {
    decode_cli_input(raw).map_err(|e| eyre!("cannot decode payload: {e}"))
}

/// A file holds the binary section (first byte `table_id` 0xFC), or text:
/// Base64, hex, or playlist lines, of which the first SCTE-35 tag is used.
fn read_payload_file(path: &std::path::Path) -> Result<Vec<u8>> {
    let len = std::fs::metadata(path)
        .wrap_err_with(|| format!("read {}", path.display()))?
        .len();
    if len > MAX_PAYLOAD_FILE_BYTES {
        return Err(eyre!(
            "{} is larger than {MAX_PAYLOAD_FILE_BYTES} bytes",
            path.display()
        ));
    }
    let data = std::fs::read(path).wrap_err_with(|| format!("read {}", path.display()))?;
    if data.first() == Some(&0xFC) {
        return Ok(data);
    }
    let text = String::from_utf8_lossy(&data);
    let tag = text
        .lines()
        .map(str::trim)
        .find(|l| l.starts_with('#') && l.to_ascii_uppercase().contains("SCTE35"));
    decode_text(tag.unwrap_or(&text))
}
