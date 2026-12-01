//! The output tree a pull writes into: every path in it is built from checked segments, and
//! no symlink inside it is ever followed

use std::ffi::{OsStr, OsString};
use std::fs::{self, OpenOptions};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use thiserror::Error;

use crate::types::{ManifestName, PULL_STATE_DIR};

/// The directory a run is pulled into
#[derive(Debug, Clone)]
pub struct OutDir {
    root: PathBuf,
}

/// A path that would leave the output tree through a symlink, or cannot become a directory
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum TreeError {
    /// A directory on the way, or the file itself, is a symlink
    #[error("{path} is a symlink; refusing to follow it out of {out}")]
    Symlink {
        /// The symlink
        path: String,
        /// The output directory
        out: String,
    },
    /// Something other than a directory stands where a directory must be
    #[error("{0} is not a directory")]
    NotADirectory(String),
}

/// A path inside the output tree: '/'-separated segments that were checked as manifest names,
/// or pull's own state under `.pull`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreePath(String);

impl TreePath {
    /// Where a manifest name lands
    pub fn name(name: &ManifestName) -> Self {
        Self(name.as_str().to_owned())
    }

    /// A file of pull's own state, `.pull/<file>`, where `file` is one plain segment
    pub fn state(file: &str) -> Self {
        Self(format!("{PULL_STATE_DIR}/{file}"))
    }
}

/// Options that refuse to open a symlink as the file itself, so a link planted after a path
/// was checked is never followed
pub fn no_follow() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.custom_flags(libc::O_NOFOLLOW);
    options
}

impl OutDir {
    /// The output directory from its argument with one trailing slash removed, refusing `/`
    pub fn parse(arg: &OsStr) -> Option<Self> {
        let bytes = arg.as_bytes();
        let stripped = bytes.strip_suffix(b"/").unwrap_or(bytes);
        (!stripped.is_empty()).then(|| Self {
            root: PathBuf::from(OsString::from_vec(stripped.to_vec())),
        })
    }

    /// The directory itself
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Where `path` is, without checking or creating anything
    pub fn path(&self, path: &TreePath) -> PathBuf {
        self.root.join(&path.0)
    }

    /// `.pull/<file>`, made and checked as [`Self::make_parent`] does
    pub fn state(&self, file: &str) -> Result<PathBuf, TreeError> {
        self.make_parent(&TreePath::state(file))
    }

    /// Makes `path`'s directories one level at a time and refuses a symlink on the way or as
    /// the file itself, before anything reads, writes or replaces it
    ///
    /// `out` itself may be a symlink; only what is inside it is checked
    pub fn make_parent(&self, path: &TreePath) -> Result<PathBuf, TreeError> {
        let mut dir = self.root.clone();
        let mut segments = path.0.split('/').peekable();
        while let Some(segment) = segments.next() {
            dir.push(segment);
            let is_symlink = fs::symlink_metadata(&dir).is_ok_and(|meta| meta.is_symlink());
            if is_symlink {
                return Err(TreeError::Symlink {
                    path: dir.display().to_string(),
                    out: self.root.display().to_string(),
                });
            }
            if segments.peek().is_none() {
                return Ok(dir);
            }
            // another download may make the same directory at the same moment
            let _ = fs::create_dir(&dir);
            if !dir.is_dir() {
                return Err(TreeError::NotADirectory(dir.display().to_string()));
            }
        }
        Ok(dir)
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::fs;
    use std::os::unix::fs::symlink;

    use super::{OutDir, TreeError, TreePath};
    use crate::types::ManifestName;

    #[test]
    fn one_trailing_slash_goes_and_root_is_refused() {
        assert_eq!(
            OutDir::parse(OsStr::new("out/")).unwrap().root().to_str(),
            Some("out")
        );
        assert_eq!(
            OutDir::parse(OsStr::new("out//")).unwrap().root().to_str(),
            Some("out/")
        );
        assert!(OutDir::parse(OsStr::new("/")).is_none());
        assert!(OutDir::parse(OsStr::new("")).is_none());
    }

    #[test]
    fn parents_are_made_and_symlinks_refused() {
        let temp = tempfile::tempdir().unwrap();
        let out = OutDir::parse(temp.path().join("out").as_os_str()).unwrap();
        fs::create_dir(out.root()).unwrap();
        let name = |raw: &str| TreePath::name(&ManifestName::parse(raw).unwrap());

        let path = out.make_parent(&name("a/b/c.bin")).unwrap();
        assert_eq!(path, out.root().join("a/b/c.bin"));
        assert!(out.root().join("a/b").is_dir());
        assert_eq!(
            out.make_parent(&TreePath::state("x")).unwrap(),
            out.root().join(".pull/x")
        );

        symlink(temp.path(), out.root().join("link")).unwrap();
        let shown = out.root().display().to_string();
        assert_eq!(
            out.make_parent(&name("link/x")).unwrap_err(),
            TreeError::Symlink {
                path: format!("{shown}/link"),
                out: shown.clone(),
            }
        );
        assert_eq!(
            out.make_parent(&name("link")).unwrap_err().to_string(),
            format!("{shown}/link is a symlink; refusing to follow it out of {shown}")
        );
        // a dangling link is refused as well
        symlink(temp.path().join("missing"), out.root().join("dangling")).unwrap();
        assert!(out.make_parent(&name("dangling")).is_err());

        fs::write(out.root().join("file"), b"").unwrap();
        assert_eq!(
            out.make_parent(&name("file/x")).unwrap_err().to_string(),
            format!("{shown}/file is not a directory")
        );
    }
}
