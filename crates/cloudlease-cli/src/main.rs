//! `cloudlease`: mounts scratch disks on machines and deploys the machines Worker with its
//! config guard

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::error::ErrorKind;
use clap::{Parser, Subcommand};
use cloudlease_cli::Failure;
use cloudlease_cli::deploy::{self, DeployDir};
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
    /// Deploy the machines Worker from a deploy directory and check what Cloudflare serves.
    /// Environment: WRANGLER, the Wrangler command (default `npx wrangler`)
    Deploy {
        #[command(subcommand)]
        action: DeployAction,
    },
}

#[derive(Debug, Subcommand)]
enum DeployAction {
    /// Refuse a directory Wrangler would read another config from
    Check {
        /// The deploy directory holding wrangler.jsonc
        dir: PathBuf,
    },
    /// Check, deploy with that wrangler.jsonc, then verify the new version
    Deploy {
        /// The deploy directory holding wrangler.jsonc
        dir: PathBuf,
        /// Only `--message <text>` and `--tag <tag>`, passed on to `wrangler deploy`
        #[arg(
            trailing_var_arg = true,
            allow_hyphen_values = true,
            value_name = "--message <text> | --tag <tag>"
        )]
        args: Vec<String>,
    },
    /// Compare a deployed version's vars with the wrangler.jsonc
    Verify {
        /// The deploy directory holding wrangler.jsonc
        dir: PathBuf,
        /// The deployed version ID
        version: String,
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
        Command::Deploy { action } => match action {
            DeployAction::Check { dir } => {
                let dir = DeployDir::new(dir);
                deploy::check(&dir)?;
                output::line(&deploy::check_line(&dir))?;
            }
            DeployAction::Deploy { dir, args } => {
                let line = deploy::deploy(&DeployDir::new(dir), &args, env)?;
                output::line(&line)?;
            }
            DeployAction::Verify { dir, version } => {
                let dir = DeployDir::new(dir);
                deploy::check(&dir)?;
                let line = deploy::verify(&dir, &version, env)?;
                output::line(&line)?;
            }
        },
    }
    Ok(())
}
