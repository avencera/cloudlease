//! The cloudlease operations CLI as a library: the domain types every subcommand parses its
//! input into, and the `stage`, `pull`, `scratch` and `deploy` subcommands
//!
//! The `cloudlease` binary is a thin clap front end over this crate

pub mod deploy;
pub mod env;
pub mod hash;
pub mod output;
pub mod pull;
pub mod runtime;
pub mod scratch;
pub mod stage;
pub mod types;

use thiserror::Error;

use crate::deploy::DeployError;
use crate::output::StdoutError;
use crate::pull::PullError;
use crate::scratch::ScratchError;
use crate::stage::StageError;
use crate::stage::mint::MintError;

/// A failed subcommand, displayed with that subcommand's prefix as the one stderr line it
/// prints
#[derive(Debug, Error)]
pub enum Failure {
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

impl Failure {
    /// Whether the failure is only the reader of stdout going away, which needs no message
    pub fn is_broken_pipe(&self) -> bool {
        match self {
            Self::Stage(error) => error.is_broken_pipe(),
            Self::Mint(error) => error.is_broken_pipe(),
            Self::Pull(error) => error.is_broken_pipe(),
            Self::Stdout(error) => error.is_broken_pipe(),
            Self::Scratch(_) | Self::Deploy(_) => false,
        }
    }
}
