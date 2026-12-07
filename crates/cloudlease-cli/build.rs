//! Stamps the CLI's version and commit at compile time
//!
//! - `CLOUDLEASE_CLI_VERSION`: `<package> (<sha12>)`, with `-dirty` after the commit when
//!   tracked files differ from it, or the package version alone outside a git checkout; clap
//!   prints it for `--version`
//! - `CLOUDLEASE_GIT_SHA_SHORT` and `CLOUDLEASE_GIT_SHA_FULL`: the commit, empty outside git
//! - `CLOUDLEASE_GIT_DIRTY`: `true` or `false`, empty outside git
//!
//! The build reruns when the checkout moves to another commit or its index changes, and when
//! this crate's sources change, so the dirty mark follows local edits here. An unstaged edit
//! elsewhere, such as in a dependency crate, shows only once the build reruns for one of those
//! reasons; release builds come from a clean CI checkout, so their stamp is exact. Git paths
//! come from `git rev-parse --git-path`, so a linked worktree watches its own HEAD and index.

use std::{
    path::{Path, PathBuf},
    process::Command,
};

fn main() {
    let package = env("CARGO_PKG_VERSION");
    let manifest = PathBuf::from(env("CARGO_MANIFEST_DIR"));
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=src");

    let (version, short, full, dirty) = match commit(&manifest) {
        Some(full) => {
            watch_git(&manifest);
            let dirty = is_dirty(&manifest);
            let short = full.chars().take(12).collect::<String>();
            let mark = if dirty { "-dirty" } else { "" };
            (
                format!("{package} ({short}{mark})"),
                short,
                full,
                dirty.to_string(),
            )
        }
        None => (package, String::new(), String::new(), String::new()),
    };
    println!("cargo:rustc-env=CLOUDLEASE_CLI_VERSION={version}");
    println!("cargo:rustc-env=CLOUDLEASE_GIT_SHA_SHORT={short}");
    println!("cargo:rustc-env=CLOUDLEASE_GIT_SHA_FULL={full}");
    println!("cargo:rustc-env=CLOUDLEASE_GIT_DIRTY={dirty}");
}

fn env(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("cargo sets {name}"))
}

fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .ok()
        .filter(|output| output.status.success())?;

    String::from_utf8(output.stdout)
        .ok()
        .map(|text| text.trim().to_owned())
}

fn commit(dir: &Path) -> Option<String> {
    git(dir, &["rev-parse", "HEAD"])
        .filter(|commit| commit.len() >= 12 && commit.bytes().all(|byte| byte.is_ascii_hexdigit()))
}

fn is_dirty(dir: &Path) -> bool {
    git(dir, &["status", "--porcelain", "--untracked-files=no"])
        .is_some_and(|status| !status.is_empty())
}

// reruns when HEAD moves, the branch it names gets a commit, refs are packed, or files are
// staged
fn watch_git(dir: &Path) {
    let mut paths = vec![
        "HEAD".to_owned(),
        "index".to_owned(),
        "packed-refs".to_owned(),
    ];
    if let Some(branch) = git(dir, &["symbolic-ref", "-q", "HEAD"]) {
        paths.push(branch);
    }
    for path in paths {
        if let Some(found) = git(dir, &["rev-parse", "--git-path", &path]) {
            let found = dir.join(found);
            if found.exists() {
                println!("cargo:rerun-if-changed={}", found.display());
            }
        }
    }
}
