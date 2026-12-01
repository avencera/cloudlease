//! `cloudlease`: mounts scratch disks on machines

use std::ffi::OsString;
use std::process::ExitCode;

use clap::error::ErrorKind;
use clap::{Parser, Subcommand};
use cloudlease_cli::Failure;
use cloudlease_cli::env::Env;
use cloudlease_cli::output;
use cloudlease_cli::scratch::{self, MountPoint};

/// Operations for cloudlease machines and Workers
#[derive(Debug, Parser)]
#[command(name = "cloudlease", version)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Mount build scratch on an AWS machine: instance store striped and formatted ext4, or a
    /// directory on the root volume when there is none
    Scratch {
        /// Where to mount scratch
        #[arg(default_value = scratch::DEFAULT_MOUNT)]
        mount: OsString,
    },
}

fn main() -> ExitCode {
    if let Err(error) = color_eyre::install() {
        eprintln!("cloudlease: {error}");
    }
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(error) => {
            let _ = error.print();
            // every usage error exits 1, as the scripts' did, not clap's 2
            return match error.kind() {
                ErrorKind::DisplayHelp | ErrorKind::DisplayVersion => ExitCode::SUCCESS,
                _ => ExitCode::FAILURE,
            };
        }
    };
    match run(cli, &Env::from_process()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(failure) => {
            if !failure.is_broken_pipe() {
                eprintln!("{failure}");
            }
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli, env: &Env) -> Result<(), Failure> {
    match cli.command {
        Command::Scratch { mount } => {
            let report = scratch::run(MountPoint::from_arg(Some(mount)), env)?;
            if let Some(line) = report.line() {
                output::line(&line)?;
            }
        }
    }
    Ok(())
}
