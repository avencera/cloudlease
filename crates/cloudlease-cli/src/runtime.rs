//! The async runtime the network commands run on

use std::future::Future;
use std::io;

/// Runs `future` to completion on a fresh multi-threaded runtime
///
/// Signals keep their default disposition: no handler is installed, so SIGINT and SIGTERM end
/// the process at once, and a rerun picks up where it stopped
pub fn block_on<F: Future>(future: F) -> io::Result<F::Output> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    Ok(runtime.block_on(future))
}
