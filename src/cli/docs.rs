//! `streamtop completions` and `streamtop man`.

use std::io::{self, Write};
use std::process::ExitCode;

use clap::CommandFactory;
use color_eyre::eyre::{eyre, Result, WrapErr};

use super::{Cli, CompletionsArgs, ManArgs};

pub fn run_completions(args: &CompletionsArgs) -> Result<ExitCode> {
    let mut cmd = Cli::command();
    let mut buf = Vec::new();
    clap_complete::generate(args.shell, &mut cmd, "streamtop", &mut buf);
    write_stdout_quiet(&buf).wrap_err("write completion script")?;
    Ok(ExitCode::SUCCESS)
}

/// Write to stdout; a closed pipe (for example `| head`) is not an error.
pub fn write_stdout_quiet(buf: &[u8]) -> io::Result<()> {
    let mut out = io::stdout().lock();
    match out.write_all(buf).and_then(|()| out.flush()) {
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        other => other,
    }
}

pub fn run_man(args: &ManArgs) -> Result<ExitCode> {
    let cmd = Cli::command();
    let page = match args.subcommand.as_deref() {
        None => cmd,
        Some(name) => {
            let (page, bin) = match name {
                "check" => ("streamtop-check", "streamtop check"),
                "scte35" => ("streamtop-scte35", "streamtop scte35"),
                "completions" => ("streamtop-completions", "streamtop completions"),
                _ => ("streamtop-man", "streamtop man"),
            };
            cmd.find_subcommand(name)
                .cloned()
                .ok_or_else(|| eyre!("unknown subcommand {name}"))?
                .name(page)
                .bin_name(bin)
                .version(env!("CARGO_PKG_VERSION"))
        }
    };
    let mut buf = Vec::new();
    clap_mangen::Man::new(page)
        .render(&mut buf)
        .wrap_err("render man page")?;
    write_stdout_quiet(&buf).wrap_err("write man page")?;
    Ok(ExitCode::SUCCESS)
}
