//! `cloudlease deploy`: deploys the machines Worker from a deploy directory holding its
//! `wrangler.jsonc` and `build/`, and checks that the version Cloudflare now serves carries that
//! file's vars
//!
//! Wrangler looks for `wrangler.json` before `wrangler.jsonc`, and follows a redirect in
//! `.wrangler/deploy/config.json`, so a stray file silently replaces the config: on 2026-12-01
//! `npx json5 -c wrangler.jsonc` wrote a `wrangler.json` beside it and three deploys shipped a
//! stale config. Every Wrangler call here passes the config with `--config`, which Wrangler
//! reads as given, and a directory holding any file that could shadow it for a bare `wrangler`
//! command, such as `wrangler secret put` or `wrangler rollback`, is refused. So is a shell
//! that sets `CLOUDFLARE_ENV` or `WRANGLER_CI_OVERRIDE_NAME`, which redirect a deploy to
//! another Worker, or whose `.env` or `.env.local` sets one, since Wrangler loads both from its
//! working directory

pub mod compare;
pub mod config;
pub mod json;
pub mod wrangler;

use std::ffi::OsString;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};

use thiserror::Error;

use crate::deploy::compare::DeployedVersion;
use crate::deploy::config::{ConfigError, WranglerConfig, parse_config};
use crate::deploy::wrangler::{
    DeployArgError, DeployArgs, EmptyWrangler, VersionId, WranglerCommand, last_version_id,
};
use crate::env::Env;

/// Variables Wrangler 4 reads that would send a deploy or a read-back to another environment or
/// Worker than the config names: refused when set, here or in a [`DOTENVS`] file, and removed
/// from every Wrangler call, so an empty one never reaches it either
pub const REDIRECTING_ENV: [&str; 2] = ["CLOUDFLARE_ENV", "WRANGLER_CI_OVERRIDE_NAME"];

/// The dotenv files Wrangler 4 loads from its working directory into its own environment
pub const DOTENVS: [&str; 2] = [".env", ".env.local"];

/// Every file Wrangler 4 reads in place of, or before, `wrangler.jsonc`
pub const SHADOWS: [&str; 3] = [
    "wrangler.json",
    "wrangler.toml",
    ".wrangler/deploy/config.json",
];

/// A deploy directory, kept as given so messages and `--config` name it as the caller did
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeployDir(PathBuf);

impl DeployDir {
    /// Names a deploy directory
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self(dir.into())
    }

    /// `<dir>/<file>`, joined with a slash as the shell joined it, so `dir/` gives `dir//file`
    pub fn file(&self, file: &str) -> PathBuf {
        let mut path = OsString::from(self.0.as_os_str());
        path.push("/");
        path.push(file);
        PathBuf::from(path)
    }

    /// `<dir>/wrangler.jsonc`
    pub fn config_path(&self) -> PathBuf {
        self.file("wrangler.jsonc")
    }

    /// The directory as given
    pub fn as_path(&self) -> &Path {
        &self.0
    }
}

/// Why a deploy, check or verify failed
#[derive(Debug, Error)]
pub enum DeployError {
    /// The shell sets a variable that would redirect Wrangler
    #[error(
        "{name} is set, so wrangler would deploy another environment or Worker than {} names; unset it",
        .config.display()
    )]
    RedirectingEnv {
        /// The variable
        name: &'static str,
        /// The config it would override
        config: PathBuf,
    },
    /// A dotenv file Wrangler loads from the working directory sets a redirecting variable
    #[error(
        "{} sets {name}, which wrangler loads from there; remove it or run from another directory",
        .file.display()
    )]
    RedirectingDotenv {
        /// The variable
        name: &'static str,
        /// The dotenv file
        file: PathBuf,
    },
    /// The directory has no `wrangler.jsonc` file
    #[error("{} has no wrangler.jsonc", .0.display())]
    NoConfig(PathBuf),
    /// A file that would replace `wrangler.jsonc` sits beside it
    #[error(
        "{} would replace wrangler.jsonc for any wrangler command run there; move it out of {} (json5 -c writes a wrangler.json)",
        .path.display(),
        .dir.display()
    )]
    Shadowed {
        /// The deploy directory
        dir: PathBuf,
        /// The shadowing file
        path: PathBuf,
    },
    /// The config could not be read
    #[error("cannot read {}: {source}", .path.display())]
    Read {
        /// The config
        path: PathBuf,
        /// Why
        source: io::Error,
    },
    /// The config is not JSONC
    #[error("{} does not parse: {message}", .path.display())]
    Parse {
        /// The config
        path: PathBuf,
        /// The parser's message
        message: String,
    },
    /// The config has no Worker name or no vars
    #[error("{} names no Worker or no vars", .0.display())]
    NoWorkerOrVars(PathBuf),
    /// A deploy argument the guard refuses
    #[error("{0}")]
    Arg(DeployArgError),
    /// `WRANGLER` holds no command
    #[error("WRANGLER names no command")]
    EmptyWrangler,
    /// Wrangler could not be started or read
    #[error("cannot run {program}: {source}")]
    Spawn {
        /// The program
        program: String,
        /// Why
        source: io::Error,
    },
    /// `wrangler deploy` exited unsuccessfully
    #[error("wrangler deploy failed")]
    DeployFailed,
    /// `wrangler deploy` printed no version ID
    #[error(
        "wrangler deploy printed no version ID; check the deployed vars with 'cloudlease deploy verify {} <version>'",
        .0.display()
    )]
    NoVersion(PathBuf),
    /// `wrangler versions view` exited unsuccessfully
    #[error("wrangler versions view failed: {0}")]
    ViewFailed(ExitStatus),
    /// `wrangler versions view` printed something other than a version
    #[error("wrangler versions view printed no version: {0}")]
    NotAVersion(String),
    /// `wrangler versions view` printed another version than the one asked for
    #[error("wrangler versions view printed version {got}, not {asked}")]
    WrongVersion {
        /// The version asked for
        asked: String,
        /// The version printed
        got: String,
    },
    /// The deployed version does not carry the config
    #[error("version {id} does not match the config: {}", .problems.join("; "))]
    Mismatch {
        /// The deployed version's ID
        id: String,
        /// What differs, in order
        problems: Vec<String>,
    },
    /// The deploy went live but its verify failed
    #[error(
        "version {version} is live but does not carry {}; roll back with '{wrangler} rollback <previous version> --config {}'",
        .config.display(),
        .config.display()
    )]
    NotLive {
        /// The deployed version
        version: VersionId,
        /// The config it should carry
        config: PathBuf,
        /// The Wrangler command, for the rollback hint
        wrangler: WranglerCommand,
    },
}

impl From<EmptyWrangler> for DeployError {
    fn from(_: EmptyWrangler) -> Self {
        Self::EmptyWrangler
    }
}

/// Refuses a variable or dotenv file that would redirect Wrangler, a directory Wrangler would
/// read another config from, and a config that does not parse, returning the parsed config
pub fn check(dir: &DeployDir, env: &Env) -> Result<WranglerConfig, DeployError> {
    let config_path = dir.config_path();
    let dotenvs = read_dotenvs()?;
    for name in REDIRECTING_ENV {
        if env.get(name).is_some() {
            return Err(DeployError::RedirectingEnv {
                name,
                config: config_path,
            });
        }
        if let Some((file, _)) = dotenvs.iter().find(|(_, text)| dotenv_sets(text, name)) {
            return Err(DeployError::RedirectingDotenv {
                name,
                file: file.clone(),
            });
        }
    }
    // a symlink to a file counts, as `[[ -f ]]` follows it
    if !config_path.metadata().is_ok_and(|meta| meta.is_file()) {
        return Err(DeployError::NoConfig(dir.as_path().to_owned()));
    }
    for shadow in SHADOWS {
        let path = dir.file(shadow);
        // symlink_metadata also sees a dangling symlink, which `[[ -e ]]` missed
        if fs::symlink_metadata(&path).is_ok() {
            return Err(DeployError::Shadowed {
                dir: dir.as_path().to_owned(),
                path,
            });
        }
    }
    read_config(dir)
}

// the dotenv files in the working directory, each named under it for messages; a file that is
// there but cannot be read is refused, since Wrangler may still read what it sets
fn read_dotenvs() -> Result<Vec<(PathBuf, String)>, DeployError> {
    let cwd = std::env::current_dir().unwrap_or_default();
    let mut dotenvs = Vec::new();
    for name in DOTENVS {
        let path = Path::new(name);
        // a symlink to a file counts, as `[[ -f ]]` follows it
        if !path.metadata().is_ok_and(|meta| meta.is_file()) {
            continue;
        }
        let shown = cwd.join(name);
        let bytes = fs::read(path).map_err(|source| DeployError::Read {
            path: shown.clone(),
            source,
        })?;
        dotenvs.push((shown, String::from_utf8_lossy(&bytes).into_owned()));
    }
    Ok(dotenvs)
}

/// Whether a dotenv file's text sets `name` on any line, with or without `export`, as
/// `grep -E '^[[:space:]]*(export[[:space:]]+)?NAME[[:space:]]*='` finds it
pub fn dotenv_sets(text: &str, name: &str) -> bool {
    let space = |c: char| c.is_ascii_whitespace() || c == '\x0b';
    text.lines().any(|line| {
        let line = line.trim_start_matches(space);
        let after_export = line
            .strip_prefix("export")
            .filter(|rest| rest.starts_with(space))
            .map(|rest| rest.trim_start_matches(space));
        [Some(line), after_export]
            .into_iter()
            .flatten()
            .any(|line| {
                line.strip_prefix(name)
                    .is_some_and(|rest| rest.trim_start_matches(space).starts_with('='))
            })
    })
}

/// The success line `check` prints
pub fn check_line(dir: &DeployDir) -> String {
    format!(
        "cloudlease deploy: {} is the only config there",
        dir.config_path().display()
    )
}

fn read_config(dir: &DeployDir) -> Result<WranglerConfig, DeployError> {
    let path = dir.config_path();
    let text = fs::read_to_string(&path).map_err(|source| DeployError::Read {
        path: path.clone(),
        source,
    })?;
    parse_config(&text).map_err(|error| match error {
        ConfigError::Syntax(message) => DeployError::Parse { path, message },
        ConfigError::NoWorkerOrVars => DeployError::NoWorkerOrVars(path),
    })
}

/// Compares deployed `version` with the config in `dir`, returning the success line
pub fn verify(dir: &DeployDir, version: &str, env: &Env) -> Result<String, DeployError> {
    let config = read_config(dir)?;
    let wrangler = WranglerCommand::from_env(env)?;
    let output = command(&wrangler)
        .args([
            "versions",
            "view",
            version,
            "--name",
            &config.name,
            "--json",
            "--config",
        ])
        .arg(dir.config_path())
        .stderr(Stdio::inherit())
        .output()
        .map_err(|source| DeployError::Spawn {
            program: wrangler.program().to_owned(),
            source,
        })?;
    if !output.status.success() {
        return Err(DeployError::ViewFailed(output.status));
    }
    let deployed = DeployedVersion::parse(&String::from_utf8_lossy(&output.stdout))
        .map_err(|error| DeployError::NotAVersion(error.0))?;
    if deployed.id != version {
        return Err(DeployError::WrongVersion {
            asked: version.to_owned(),
            got: deployed.id,
        });
    }
    let problems = deployed.problems(&config);
    if !problems.is_empty() {
        return Err(DeployError::Mismatch {
            id: deployed.id,
            problems,
        });
    }
    Ok(format!(
        "cloudlease deploy: version {} carries the config's {} vars",
        deployed.id,
        config.vars.len()
    ))
}

/// Checks `dir`, deploys it with only `args`' message and tag, then verifies the new version,
/// returning verify's success line
///
/// Wrangler's output goes to stderr as it arrives. When the verify fails, its reason prints to
/// stderr and the error carries the rollback hint
pub fn deploy(dir: &DeployDir, args: &[String], env: &Env) -> Result<String, DeployError> {
    let args = DeployArgs::parse(args).map_err(DeployError::Arg)?;
    check(dir, env)?;
    let wrangler = WranglerCommand::from_env(env)?;
    let (status, output) = run_merged(
        &wrangler,
        [
            "deploy".into(),
            "--config".into(),
            dir.config_path().into_os_string(),
        ]
        .into_iter()
        .chain(args.to_args().into_iter().map(OsString::from)),
    )?;
    if !status.success() {
        return Err(DeployError::DeployFailed);
    }
    let version = last_version_id(&String::from_utf8_lossy(&output))
        .ok_or_else(|| DeployError::NoVersion(dir.as_path().to_owned()))?;
    verify(dir, version.as_str(), env).map_err(|error| {
        // the reason prints first, so the rollback hint is the last thing on screen
        eprintln!("cloudlease deploy: {error}");
        DeployError::NotLive {
            version,
            config: dir.config_path(),
            wrangler,
        }
    })
}

// Wrangler with its own leading words, and without any variable that would redirect it, even
// an empty one check let through
fn command(wrangler: &WranglerCommand) -> Command {
    let mut command = Command::new(wrangler.program());
    command.args(wrangler.args());
    for name in REDIRECTING_ENV {
        command.env_remove(name);
    }
    command
}

// runs Wrangler with stdout and stderr on one pipe, echoing it to stderr while keeping it,
// as `2>&1 | tee /dev/stderr` did
fn run_merged(
    wrangler: &WranglerCommand,
    args: impl IntoIterator<Item = OsString>,
) -> Result<(ExitStatus, Vec<u8>), DeployError> {
    let spawn_error = |source| DeployError::Spawn {
        program: wrangler.program().to_owned(),
        source,
    };
    let (mut reader, writer) = io::pipe().map_err(spawn_error)?;
    let mut child = spawn_merged(wrangler, args, writer).map_err(spawn_error)?;
    let mut output = Vec::new();
    let mut buffer = [0_u8; 8192];
    let mut stderr = io::stderr();
    loop {
        let read = match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(spawn_error(error));
            }
        };
        // a closed stderr must not stop the deploy, whose output is still kept
        let _ = stderr.write_all(&buffer[..read]);
        output.extend_from_slice(&buffer[..read]);
    }
    let status = child.wait().map_err(spawn_error)?;
    Ok((status, output))
}

// the Command holds the pipe's write ends until it drops, so it lives only here; otherwise
// the read loop would never see end of file
fn spawn_merged(
    wrangler: &WranglerCommand,
    args: impl IntoIterator<Item = OsString>,
    writer: io::PipeWriter,
) -> io::Result<Child> {
    command(wrangler)
        .args(args)
        .stdout(writer.try_clone()?)
        .stderr(writer)
        .spawn()
}
