//! What this binary was built from, and whether a cloudlease checkout has moved past it

use std::{
    path::{Path, PathBuf},
    process::Command,
};

use serde::Serialize;

/// The `--version` text: the package version and the commit, such as `0.1.0 (0123456789ab)`
pub const VERSION: &str = env!("CLOUDLEASE_CLI_VERSION");

/// The commit this binary was built from
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub(crate) struct GitStamp {
    /// The full commit hash
    pub(crate) sha: String,
    /// Its first 12 hex digits
    pub(crate) short_sha: String,
    /// Whether tracked files differed from the commit
    pub(crate) dirty: bool,
}

/// The commit this binary was built from, or `None` when it was built outside git
pub(crate) fn stamp() -> Option<GitStamp> {
    let sha = env!("CLOUDLEASE_GIT_SHA_FULL");
    (!sha.is_empty()).then(|| GitStamp {
        sha: sha.to_owned(),
        short_sha: env!("CLOUDLEASE_GIT_SHA_SHORT").to_owned(),
        dirty: env!("CLOUDLEASE_GIT_DIRTY") == "true",
    })
}

/// Whether the working directory's cloudlease checkout matches this binary
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub(crate) enum Staleness {
    /// The checkout's HEAD is the commit this binary was built from
    Current {
        /// The checkout's HEAD
        head_sha: String,
        /// The checkout's top directory
        #[serde(serialize_with = "crate::report::lossy_path")]
        repo_root: PathBuf,
    },
    /// The checkout's HEAD is another commit: rebuild with
    /// `cargo install --locked --path crates/cloudlease-cli`
    Stale {
        /// The commit this binary was built from
        binary_sha: String,
        /// The checkout's HEAD
        head_sha: String,
        /// The checkout's top directory
        #[serde(serialize_with = "crate::report::lossy_path")]
        repo_root: PathBuf,
    },
    /// The working directory is not inside a cloudlease checkout
    NotInRepo,
    /// The check could not run: git is missing or failed, or the binary has no commit
    Unknown {
        /// Why
        reason: String,
    },
}

enum Git {
    Missing(String),
    Failed,
    Output(String),
}

fn git(dir: &Path, args: &[&str]) -> Git {
    match Command::new("git").args(args).current_dir(dir).output() {
        Err(error) => Git::Missing(error.to_string()),
        Ok(output) if output.status.success() => String::from_utf8(output.stdout)
            .map_or(Git::Failed, |text| Git::Output(text.trim().to_owned())),
        Ok(_) => Git::Failed,
    }
}

/// Compares this binary's commit with the HEAD of the cloudlease checkout holding `cwd`;
/// best effort, it never fails
pub(crate) fn staleness(cwd: &Path, binary: Option<&GitStamp>) -> Staleness {
    let root = match git(cwd, &["rev-parse", "--show-toplevel"]) {
        Git::Missing(error) => {
            return Staleness::Unknown {
                reason: format!("git could not run: {error}"),
            };
        }
        Git::Failed => return Staleness::NotInRepo,
        Git::Output(root) => PathBuf::from(root),
    };
    if !root.join("crates/cloudlease-cli/Cargo.toml").is_file() {
        return Staleness::NotInRepo;
    }
    let head_sha = match git(&root, &["rev-parse", "HEAD"]) {
        Git::Output(sha) => sha,
        Git::Missing(_) | Git::Failed => {
            return Staleness::Unknown {
                reason: format!("git rev-parse HEAD failed in {}", root.display()),
            };
        }
    };
    let Some(binary) = binary else {
        return Staleness::Unknown {
            reason: "this binary was built outside git, so it has no commit to compare".to_owned(),
        };
    };
    if binary.sha == head_sha {
        Staleness::Current {
            head_sha,
            repo_root: root,
        }
    } else {
        Staleness::Stale {
            binary_sha: binary.sha.clone(),
            head_sha,
            repo_root: root,
        }
    }
}
