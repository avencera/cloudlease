//! The operations commands: staging and pulling runs through the staging bucket and
//! CloudFront, mounting scratch disks on machines and deploying the machines Worker with its
//! config guard
//!
//! They keep the contract of the scripts they replaced rather than the queue commands': every
//! failure, a usage error included, exits 1 with one line on stderr, and a reader that closes
//! stdout ends the command quietly

use std::ffi::OsString;
use std::num::NonZeroUsize;
use std::path::PathBuf;

use blob_beam::WriteMode;
use blob_beam::types::ByteSize;
use clap::{Args, Subcommand};
use thiserror::Error;

use crate::ExitClass;
use crate::deploy::{self, DeployDir, DeployError};
use crate::env::Env;
use crate::output::{self, StdoutError};
use crate::pull::{self, PullCommand, PullError, PullFlags};
use crate::scratch::{self, MountPoint, ScratchError};
use crate::stage::mint::MintError;
use crate::stage::{self, PutFlags, StageCommand, StageError, StageOutcome};

/// The operations subcommands of `cloudlease`
#[derive(Clone, Debug, Subcommand)]
pub enum OpsCommand {
    /// Stage a run's outputs in the staging bucket from an AWS machine.
    /// Environment: the lines `stage mint` writes (STAGE_BUCKET, STAGE_REGION, STAGE_PREFIX,
    /// STAGE_RUN and the run's AWS_* credentials); STAGE_CONCURRENCY (32) requests in flight,
    /// STAGE_CHUNK_BYTES (134217728) multipart part size, STAGE_UPLOAD_MEMORY (4294967296) part
    /// buffers, STAGE_STATE_DIR upload journals
    Stage {
        /// The staging operation
        #[command(subcommand)]
        action: StageAction,
    },
    /// Pull a sealed run through CloudFront, checking every file's BLAKE3 hash.
    /// Environment: STAGE_DOMAIN, and STAGE_KEY_PAIR_ID and STAGE_PRIVATE_KEY unless
    /// STAGE_SIGNED_QUERY is set; optional STAGE_SUMS_BLAKE3, STAGE_PREFIX (staging/),
    /// STAGE_URL_HOURS (6), STAGE_JOBS (8), STAGE_RANGE_JOBS (4), STAGE_RANGE_BYTES (67108864)
    /// and STAGE_CONNECTIONS (jobs × range jobs)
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
        /// The deploy operation
        #[command(subcommand)]
        action: DeployAction,
    },
}

impl OpsCommand {
    /// The subcommand's name, as typed
    pub const fn name(&self) -> &'static str {
        match self {
            Self::Stage { .. } => "stage",
            Self::Pull(_) => "pull",
            Self::Scratch { .. } => "scratch",
            Self::Deploy { .. } => "deploy",
        }
    }
}

/// `cloudlease deploy` operations
#[derive(Clone, Debug, Subcommand)]
pub enum DeployAction {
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

/// `cloudlease stage` operations
#[derive(Clone, Debug, Subcommand)]
pub enum StageAction {
    /// Upload one finished output, or every file of a directory, each skipped when it is
    /// already staged unchanged
    Put(PutArgs),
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

/// `stage put <path> [<name>]`
#[derive(Clone, Debug, Args)]
pub struct PutArgs {
    /// The file (a symlink uploads its target's bytes), or a directory whose every file is
    /// staged as `<name>/<relative path>`
    pub path: PathBuf,
    /// The name to stage it as (default: the file's name; for a directory, no prefix)
    pub name: Option<String>,
    /// Upload even objects already staged unchanged
    #[arg(long)]
    pub force: bool,
    /// Requests in flight at once [env: STAGE_CONCURRENCY] [default: 32]
    #[arg(long, value_name = "N")]
    pub concurrency: Option<NonZeroUsize>,
    /// Multipart part size, 5MiB to 5GiB [env: STAGE_CHUNK_BYTES] [default: 128MiB]
    #[arg(long, value_name = "BYTES")]
    pub part_size: Option<ByteSize>,
    /// Memory for part buffers [env: STAGE_UPLOAD_MEMORY] [default: 4GiB]
    #[arg(long, value_name = "BYTES")]
    pub upload_memory: Option<ByteSize>,
    /// Multipart uploads open at once [default: 16]
    #[arg(long, value_name = "N")]
    pub max_open_uploads: Option<NonZeroUsize>,
    /// Single-request uploads at once beside them [default: 64]
    #[arg(long, value_name = "N")]
    pub small_streams: Option<NonZeroUsize>,
    /// Bytes hashed ahead of the upload queue [default: 4GiB]
    #[arg(long, value_name = "BYTES")]
    pub hash_ahead: Option<ByteSize>,
    /// Where multipart upload journals live, so a rerun resumes an interrupted upload
    /// [env: STAGE_STATE_DIR] [default: $XDG_STATE_HOME or ~/.local/state, then
    /// cloudlease/stage-uploads]
    #[arg(long, value_name = "DIR")]
    pub state_dir: Option<PathBuf>,
}

impl PutArgs {
    fn into_command(self) -> StageCommand {
        StageCommand::Put {
            path: self.path,
            name: self.name,
            flags: PutFlags {
                force: self.force,
                concurrency: self.concurrency,
                part_size: self.part_size.map(|size| size.0),
                upload_memory: self.upload_memory.map(|size| size.0),
                max_open_uploads: self.max_open_uploads,
                small_streams: self.small_streams,
                hash_ahead: self.hash_ahead.map(|size| size.0),
                state_dir: self.state_dir,
            },
        }
    }
}

/// `pull <run> <out-dir>`, or `pull sign <run>`; a run named `sign`, or starting with `-`,
/// goes after `--`
#[derive(Clone, Debug, Args)]
#[command(args_conflicts_with_subcommands = true, subcommand_negates_reqs = true)]
pub struct PullArgs {
    /// The pull operation other than a pull itself
    #[command(subcommand)]
    pub action: Option<PullAction>,
    /// The run to pull
    #[arg(required = true)]
    pub run: Option<String>,
    /// The directory to pull it into; safe to rerun after a failure
    #[arg(required = true)]
    pub out: Option<OsString>,
    /// Skip hashing each file, so a file already in place is kept when its size matches (a
    /// joined file whenever it exists); BLAKE3SUMS is still checked against
    /// STAGE_SUMS_BLAKE3, and ASSEMBLE against BLAKE3SUMS
    #[arg(long)]
    pub no_verify: bool,
    /// Keep the .part-NNNN files of each file this pull joins (a joined file already in
    /// place that checks out is not joined again, so its parts need --force)
    #[arg(long)]
    pub keep_parts: bool,
    /// Download every file again, even those already in place
    #[arg(long)]
    pub force: bool,
    /// Small files (4 MiB or less) downloaded at once beside the large ones [default: 64]
    #[arg(long, value_name = "N")]
    pub small_streams: Option<NonZeroUsize>,
    /// Requests in flight at once [env: STAGE_CONNECTIONS] [default: jobs × range jobs]
    #[arg(long, value_name = "N")]
    pub connections: Option<NonZeroUsize>,
    /// A file holding a signed query (as `pull sign` prints it) to use instead of a private
    /// key [env: STAGE_SIGNED_QUERY holds the query itself]
    #[arg(long, value_name = "FILE")]
    pub signed_query_file: Option<PathBuf>,
    /// How downloads write: `direct` (around the page cache where the file system allows)
    /// or `buffered` (through it) [default: direct]
    #[arg(long, value_name = "MODE", value_parser = write_mode)]
    pub write_mode: Option<WriteMode>,
}

impl PullArgs {
    fn flags(&self) -> PullFlags {
        PullFlags {
            no_verify: self.no_verify,
            keep_parts: self.keep_parts,
            force: self.force,
            small_streams: self.small_streams,
            connections: self.connections,
            signed_query_file: self.signed_query_file.clone(),
            write_mode: self.write_mode,
        }
    }
}

fn write_mode(raw: &str) -> Result<WriteMode, String> {
    raw.parse()
        .map_err(|error: eyre::Report| format!("{error:#}"))
}

/// `cloudlease pull` operations other than a pull itself
#[derive(Clone, Debug, Subcommand)]
pub enum PullAction {
    /// Print the signed query string that opens every object of the run
    Sign {
        /// The run
        run: String,
    },
}

/// A failed operations command, displayed with that command's prefix as the one stderr line
/// it prints
#[derive(Debug, Error)]
pub enum OpsError {
    /// A queue operator flag was given to an operations command, which reads no profile and
    /// prints no JSON
    #[error("cloudlease {command}: {flag} applies only to the queue operator commands")]
    OperatorFlag {
        /// The operations command
        command: &'static str,
        /// The flag, as typed
        flag: &'static str,
    },
    /// `cloudlease stage` failed
    #[error("cloudlease stage: {0}")]
    Stage(#[from] StageError),
    /// `cloudlease stage mint` failed
    #[error("cloudlease stage mint: {0}")]
    Mint(#[from] MintError),
    /// `cloudlease pull` failed
    #[error("cloudlease pull: {0}")]
    Pull(#[from] PullError),
    /// `cloudlease scratch` failed
    #[error("scratch: {0}")]
    Scratch(#[from] ScratchError),
    /// `cloudlease deploy` failed
    #[error("cloudlease deploy: {0}")]
    Deploy(#[from] DeployError),
    /// stdout could not be written
    #[error("cloudlease: {0}")]
    Stdout(#[from] StdoutError),
}

impl OpsError {
    /// Whether the failure is only the reader of stdout going away, which needs no message
    pub fn is_broken_pipe(&self) -> bool {
        match self {
            Self::Stage(error) => error.is_broken_pipe(),
            Self::Mint(error) => error.is_broken_pipe(),
            Self::Pull(error) => error.is_broken_pipe(),
            Self::Stdout(error) => error.is_broken_pipe(),
            Self::OperatorFlag { .. } | Self::Scratch(_) | Self::Deploy(_) => false,
        }
    }
}

/// Runs an operations command against `env`, printing its failure, if any, to stderr
///
/// `operator_flag` is the first queue operator flag given alongside it, which it refuses.
/// Every failure exits [`ExitClass::Failure`], as does `stage has` for a name not staged in
/// full
pub fn run(command: OpsCommand, operator_flag: Option<&'static str>, env: &Env) -> ExitClass {
    let name = command.name();
    let outcome = match operator_flag {
        Some(flag) => Err(OpsError::OperatorFlag {
            command: name,
            flag,
        }),
        None => dispatch(command, env),
    };
    match outcome {
        Ok(exit) => exit,
        Err(error) => {
            if !error.is_broken_pipe() {
                eprintln!("{error}");
            }
            ExitClass::Failure
        }
    }
}

fn dispatch(command: OpsCommand, env: &Env) -> Result<ExitClass, OpsError> {
    match command {
        OpsCommand::Stage { action } => {
            let command = match action {
                StageAction::Put(args) => args.into_command(),
                StageAction::Has { name } => StageCommand::Has { name },
                StageAction::Seal => StageCommand::Seal,
                StageAction::Watch { flag } => StageCommand::Watch { flag: Some(flag) },
                StageAction::Mint { run, env_file } => {
                    let expiry = stage::mint::run(&run, &env_file, env)?;
                    eprintln!("cloudlease stage mint: {expiry}");
                    return Ok(ExitClass::Success);
                }
            };
            return Ok(match stage::run(command, env)? {
                StageOutcome::Done => ExitClass::Success,
                // `has` answers no with its exit code alone
                StageOutcome::NotStaged => ExitClass::Failure,
            });
        }
        OpsCommand::Pull(args) => {
            let flags = args.flags();
            let command = match (args.action, args.run, args.out) {
                (Some(PullAction::Sign { run }), _, _) => PullCommand::Sign { run },
                (None, Some(run), Some(out)) => PullCommand::Pull { run, out, flags },
                // clap requires both when there is no subcommand
                (None, _, _) => return Ok(ExitClass::Failure),
            };
            pull::run(command, env)?;
        }
        OpsCommand::Scratch { mount } => {
            let report = scratch::run(MountPoint::from_arg(Some(mount)), env)?;
            if let Some(line) = report.line() {
                output::line(&line)?;
            }
        }
        OpsCommand::Deploy { action } => match action {
            DeployAction::Check { dir } => {
                let dir = DeployDir::new(dir);
                deploy::check(&dir, env)?;
                output::line(&deploy::check_line(&dir))?;
            }
            DeployAction::Deploy { dir, args } => {
                let line = deploy::deploy(&DeployDir::new(dir), &args, env)?;
                output::line(&line)?;
            }
            DeployAction::Verify { dir, version } => {
                let dir = DeployDir::new(dir);
                deploy::check(&dir, env)?;
                let line = deploy::verify(&dir, &version, env)?;
                output::line(&line)?;
            }
        },
    }
    Ok(ExitClass::Success)
}
