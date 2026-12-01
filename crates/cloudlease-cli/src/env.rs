//! The environment, read the way shell's `${VAR:-default}` and `${VAR:?msg}` read it: an
//! empty variable counts as unset, so `VAR= cloudlease …` falls back to the default

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fmt::{self, Display, Formatter};
use std::num::NonZeroU64;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use thiserror::Error;

/// A snapshot of environment variables, taken once so every subcommand parses the same values
#[derive(Debug, Clone, Default)]
pub struct Env {
    vars: HashMap<OsString, OsString>,
}

/// A set, non-empty environment value
///
/// A value that is not UTF-8 is held with replacement characters; every variable the CLI
/// parses is ASCII-only, so such a value fails that variable's own check with its own message
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NonEmptyEnv(String);

/// A required variable that is unset or empty
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{0} is required")]
pub struct MissingEnv(pub &'static str);

impl Env {
    /// Snapshots this process's environment
    pub fn from_process() -> Self {
        Self {
            vars: std::env::vars_os().collect(),
        }
    }

    /// Builds an environment from name and value pairs
    pub fn from_pairs<I, K, V>(pairs: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<OsString>,
        V: Into<OsString>,
    {
        Self {
            vars: pairs
                .into_iter()
                .map(|(name, value)| (name.into(), value.into()))
                .collect(),
        }
    }

    /// The value of `name`, or `None` when it is unset or empty
    pub fn get(&self, name: &str) -> Option<NonEmptyEnv> {
        let value = self.vars.get(OsStr::new(name))?;
        if value.is_empty() {
            return None;
        }
        Some(NonEmptyEnv(value.to_string_lossy().into_owned()))
    }

    /// The value of `name`, or an error naming it when it is unset or empty
    pub fn required(&self, name: &'static str) -> Result<NonEmptyEnv, MissingEnv> {
        self.get(name).ok_or(MissingEnv(name))
    }

    /// Parses `name` with `parse`, or gives `default` when it is unset or empty
    pub fn parse_or<T, E>(
        &self,
        name: &str,
        default: impl FnOnce() -> T,
        parse: impl FnOnce(&str) -> Result<T, E>,
    ) -> Result<T, E> {
        match self.get(name) {
            Some(value) => parse(value.as_str()),
            None => Ok(default()),
        }
    }

    /// Finds `program` as `command -v` does: the first executable file of that name in a
    /// `PATH` directory, where an empty entry is the current directory
    pub fn find_program(&self, program: &str) -> Option<PathBuf> {
        let path = self.vars.get(OsStr::new("PATH"))?;
        std::env::split_paths(path)
            .map(|dir| dir.join(program))
            .find(|candidate| {
                candidate
                    .metadata()
                    .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
            })
    }
}

/// Parses `^[1-9][0-9]*$` as a number, as the scripts checked counts: no sign, no leading
/// zero, nothing past `u64`
pub fn positive(raw: &str) -> Option<NonZeroU64> {
    let digits = raw.bytes().all(|b| b.is_ascii_digit()) && !raw.starts_with('0');
    digits.then(|| raw.parse().ok()).flatten()
}

impl NonEmptyEnv {
    /// The value as text
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The value as owned text
    pub fn into_string(self) -> String {
        self.0
    }
}

impl Display for NonEmptyEnv {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::fs;
    use std::os::unix::ffi::OsStringExt;
    use std::os::unix::fs::PermissionsExt;

    use super::{Env, MissingEnv, positive};
    use crate::types::StagePrefix;

    #[test]
    fn empty_counts_as_unset() {
        let env = Env::from_pairs([("STAGE_PREFIX", ""), ("STAGE_RUN", "run-1")]);
        assert_eq!(env.get("STAGE_PREFIX"), None);
        assert_eq!(env.get("MISSING"), None);
        assert_eq!(env.get("STAGE_RUN").unwrap().as_str(), "run-1");
        assert_eq!(
            env.required("STAGE_PREFIX").unwrap_err().to_string(),
            "STAGE_PREFIX is required"
        );
        assert_eq!(env.required("NOPE"), Err(MissingEnv("NOPE")));
        let prefix = env
            .parse_or("STAGE_PREFIX", StagePrefix::default, StagePrefix::parse)
            .unwrap();
        assert_eq!(prefix.as_str(), "staging/");
    }

    #[test]
    fn positive_numbers_are_plain_digits() {
        assert_eq!(positive("8").map(|n| n.get()), Some(8));
        assert_eq!(
            positive("18446744073709551615").map(|n| n.get()),
            Some(u64::MAX)
        );
        for bad in ["", "0", "08", "+8", "-1", "8 ", "x", "18446744073709551616"] {
            assert_eq!(positive(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn set_values_are_parsed_not_defaulted() {
        let env = Env::from_pairs([("STAGE_PREFIX", "Bad")]);
        let error = env
            .parse_or("STAGE_PREFIX", StagePrefix::default, StagePrefix::parse)
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "STAGE_PREFIX must be one path segment ending in a slash: Bad"
        );
    }

    #[test]
    fn non_utf8_values_fail_their_own_check() {
        let env = Env::from_pairs([("STAGE_PREFIX", OsString::from_vec(b"a\xff/".to_vec()))]);
        let error = env
            .parse_or("STAGE_PREFIX", StagePrefix::default, StagePrefix::parse)
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "STAGE_PREFIX must be one path segment ending in a slash: a\u{fffd}/"
        );
    }

    #[test]
    fn find_program_takes_the_first_executable_on_path() {
        let temp = tempfile::tempdir().unwrap();
        let first = temp.path().join("first");
        let second = temp.path().join("second");
        fs::create_dir_all(&first).unwrap();
        fs::create_dir_all(&second).unwrap();
        // a non-executable file earlier on PATH is skipped, as command -v skips it
        fs::write(first.join("mdadm"), "").unwrap();
        fs::write(second.join("mdadm"), "").unwrap();
        fs::set_permissions(second.join("mdadm"), fs::Permissions::from_mode(0o755)).unwrap();
        let path = std::env::join_paths([&first, &second]).unwrap();
        let env = Env::from_pairs([("PATH", path)]);
        assert_eq!(env.find_program("mdadm"), Some(second.join("mdadm")));
        assert_eq!(env.find_program("mkfs.ext4"), None);
        assert_eq!(Env::default().find_program("mdadm"), None);
    }
}
