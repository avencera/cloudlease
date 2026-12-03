//! Writes to stdout that end the command cleanly when the reader has gone
//!
//! Rust ignores SIGPIPE, so a write to a closed pipe fails with `BrokenPipe` instead of
//! killing the process; `println!` would panic on it

use std::io::{self, Write};

use thiserror::Error;

/// A failed write to stdout
#[derive(Debug, Error)]
#[error("cannot write to stdout: {0}")]
pub struct StdoutError(#[from] pub io::Error);

impl StdoutError {
    /// Whether the reader closed the pipe, which ends the command without a message
    pub fn is_broken_pipe(&self) -> bool {
        self.0.kind() == io::ErrorKind::BrokenPipe
    }
}

/// Writes `text` and a newline to stdout and flushes, so the line is out before any later
/// subprocess or exit
pub fn line(text: &str) -> Result<(), StdoutError> {
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "{text}")?;
    stdout.flush()?;
    Ok(())
}
