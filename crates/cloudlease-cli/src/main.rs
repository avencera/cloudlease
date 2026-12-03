//! `cloudlease`: operates queues, workers, units, pools and profiles, stages and pulls runs
//! through the staging bucket and CloudFront, mounts scratch disks on machines and deploys the
//! machines Worker with its config guard

use std::{
    io::{self, Write as _},
    process,
};

use cloudlease_cli::{ExitClass, run_from};

fn main() {
    // unlocked, since an operations command writes stdout from its own threads and would
    // otherwise wait forever on a lock this thread holds
    let mut stdout = io::BufWriter::new(io::stdout());
    let mut stderr = io::BufWriter::new(io::stderr());
    let exit = run_from(std::env::args_os(), &mut stdout, &mut stderr);
    let _ = stdout.flush();
    let _ = stderr.flush();
    if exit != ExitClass::Success {
        process::exit(exit.code());
    }
}
