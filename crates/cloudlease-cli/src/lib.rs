//! The cloudlease operations CLI as a library: the domain types every subcommand parses its
//! input into, and the `scratch` and `deploy` subcommands
//!
//! The `cloudlease` binary is a thin clap front end over this crate

pub mod deploy;
pub mod env;
pub mod output;
pub mod scratch;
pub mod types;

use thiserror::Error;

use crate::deploy::DeployError;
use crate::output::StdoutError;
use crate::scratch::ScratchError;

/// A failed subcommand, displayed with that subcommand's prefix as the one stderr line it
/// prints
#[derive(Debug, Error)]
pub enum Failure {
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
        matches!(self, Self::Stdout(error) if error.is_broken_pipe())
    }
}
