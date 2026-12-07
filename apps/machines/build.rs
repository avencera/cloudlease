//! Stamps the Worker's build version, `CLOUDLEASE_BUILD_VERSION`, at compile time
//!
//! The version is the package version plus the commit, such as `0.1.0+0123456789ab`, with
//! `-dirty` when tracked files differ from it, or the package version alone outside a git
//! checkout. The build reruns when the checkout moves to another commit or its index
//! changes, and when this crate's sources change, so the dirty mark follows local edits here.

use std::{
    path::{Path, PathBuf},
    process::Command,
};

fn main() {
    let package = env("CARGO_PKG_VERSION");
    let manifest = PathBuf::from(env("CARGO_MANIFEST_DIR"));
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=src");

    let version = match commit(&manifest) {
        Some(commit) => {
            watch_git(&manifest);
            let dirty = if is_dirty(&manifest) { "-dirty" } else { "" };
            format!("{package}+{commit}{dirty}")
        }
        None => package,
    };
    println!("cargo:rustc-env=CLOUDLEASE_BUILD_VERSION={version}");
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
    git(dir, &["rev-parse", "--short=12", "HEAD"]).filter(|commit| !commit.is_empty())
}

fn is_dirty(dir: &Path) -> bool {
    git(dir, &["status", "--porcelain", "--untracked-files=no"])
        .is_some_and(|status| !status.is_empty())
}

// reruns when HEAD moves, the branch it names gets a commit, refs are packed, or files are
// staged; paths come from git, so a linked worktree watches its own HEAD and index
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
