//! `cloudlease`: stages and pulls runs through the staging bucket and CloudFront, mounts
//! scratch disks on machines and deploys the machines Worker with its config guard

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::error::ErrorKind;
use clap::{Args, Parser, Subcommand};
use cloudlease_cli::Failure;
use cloudlease_cli::deploy::{self, DeployDir};
use cloudlease_cli::env::Env;
use cloudlease_cli::output;
use cloudlease_cli::pull::{self, PullCommand};
use cloudlease_cli::scratch::{self, MountPoint};
use cloudlease_cli::stage::{self, StageCommand, StageOutcome};

/// Operations for cloudlease machines and Workers
#[derive(Debug, Parser)]
#[command(name = "cloudlease", version)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Stage a run's outputs in the staging bucket from an AWS machine.
    /// Environment: the lines `stage mint` writes (STAGE_BUCKET, STAGE_REGION, STAGE_PREFIX,
    /// STAGE_RUN and the run's AWS_* credentials); STAGE_CONCURRENCY (32) multipart uploads in
    /// flight per object
    Stage {
        #[command(subcommand)]
        action: StageAction,
    },
    /// Pull a sealed run through CloudFront, checking every file's BLAKE3 hash.
    /// Environment: STAGE_DOMAIN, STAGE_KEY_PAIR_ID and STAGE_PRIVATE_KEY; optional
    /// STAGE_SUMS_BLAKE3, STAGE_PREFIX (staging/), STAGE_URL_HOURS (6), STAGE_JOBS (8),
    /// STAGE_RANGE_JOBS (4) and STAGE_RANGE_BYTES (67108864)
    Pull(PullArgs),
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

#[derive(Debug, Subcommand)]
enum StageAction {
    /// Upload one finished output, skipped when it is already staged unchanged
    Put {
        /// The file; a symlink uploads its target's bytes
        file: PathBuf,
        /// The name to stage it as (default: the file's name)
        name: Option<String>,
    },
    /// Exit 0 when a name is staged in full, 1 when it is not
    Has {
        /// The staged name
        name: String,
    },
    /// Write the run's BLAKE3SUMS and print its BLAKE3 hash
    Seal,
    /// Wait for a Spot interruption notice, then create a flag file and exit
    Watch {
        /// The flag to create
        #[arg(default_value = stage::DEFAULT_FLAG)]
        flag: PathBuf,
    },
    /// Mint a run's staging credentials as an env file (mode 600); `-` writes to stdout.
    /// Environment: STAGE_BUCKET, STAGE_REGION, STAGE_PREFIX and STAGE_VPC_ENDPOINT; STAGE_HOURS
    /// (12), 1 to 36
    Mint {
        /// The run
        run: String,
        /// The env file to write, or `-`
        env_file: OsString,
    },
}

/// `pull <run> <out-dir>`, or `pull sign <run>`; a run named `sign`, or starting with `-`,
/// goes after `--`
#[derive(Debug, Args)]
#[command(args_conflicts_with_subcommands = true, subcommand_negates_reqs = true)]
struct PullArgs {
    #[command(subcommand)]
    action: Option<PullAction>,
    /// The run to pull
    #[arg(required = true)]
    run: Option<String>,
    /// The directory to pull it into; safe to rerun after a failure
    #[arg(required = true)]
    out: Option<OsString>,
}

#[derive(Debug, Subcommand)]
enum PullAction {
    /// Print the signed query string that opens every object of the run
    Sign {
        /// The run
        run: String,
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
        Ok(code) => code,
        Err(failure) => {
            if !failure.is_broken_pipe() {
                eprintln!("{failure}");
            }
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli, env: &Env) -> Result<ExitCode, Failure> {
    match cli.command {
        Command::Stage { action } => {
            let command = match action {
                StageAction::Put { file, name } => StageCommand::Put { file, name },
                StageAction::Has { name } => StageCommand::Has { name },
                StageAction::Seal => StageCommand::Seal,
                StageAction::Watch { flag } => StageCommand::Watch { flag: Some(flag) },
                StageAction::Mint { run, env_file } => {
                    let expiry = stage::mint::run(&run, &env_file, env)?;
                    eprintln!("cloudlease stage mint: {expiry}");
                    return Ok(ExitCode::SUCCESS);
                }
            };
            return Ok(match stage::run(command, env)? {
                StageOutcome::Done => ExitCode::SUCCESS,
                // `has` answers no with its exit code alone
                StageOutcome::NotStaged => ExitCode::FAILURE,
            });
        }
        Command::Pull(args) => {
            let command = match (args.action, args.run, args.out) {
                (Some(PullAction::Sign { run }), _, _) => PullCommand::Sign { run },
                (None, Some(run), Some(out)) => PullCommand::Pull { run, out },
                // clap requires both when there is no subcommand
                (None, _, _) => return Ok(ExitCode::FAILURE),
            };
            pull::run(command, env)?;
        }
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
    Ok(ExitCode::SUCCESS)
}
