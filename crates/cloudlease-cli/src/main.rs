//! The `cloudlease` operator command line

use std::{
    io::{self, Write as _},
    process,
};

use cloudlease_cli::{ExitClass, run_from};

fn main() {
    let mut stdout = io::BufWriter::new(io::stdout().lock());
    let mut stderr = io::BufWriter::new(io::stderr().lock());
    let exit = run_from(std::env::args_os(), &mut stdout, &mut stderr);
    let _ = stdout.flush();
    let _ = stderr.flush();
    if exit != ExitClass::Success {
        process::exit(exit.code());
    }
}
