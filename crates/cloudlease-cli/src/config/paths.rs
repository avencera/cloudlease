//! Where `cloudlease` looks for `config.toml` when neither `--config` nor `CLOUDLEASE_CONFIG`
//! names one
//!
//! The search is a pure function of the platform and the home directories, so the macOS order
//! is tested on every platform

use std::path::{Path, PathBuf};

/// The platform whose conventions the search follows
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Platform {
    /// macOS: `~/Library/Application Support` first, then the XDG locations
    MacOs,
    /// Linux and every other Unix: the XDG locations
    Xdg,
}

impl Platform {
    /// The platform this binary was built for
    pub(crate) const CURRENT: Self = if cfg!(target_os = "macos") {
        Self::MacOs
    } else {
        Self::Xdg
    };
}

/// The directories the search starts from
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct SearchDirs {
    /// `HOME`
    pub(crate) home: Option<PathBuf>,
    /// `XDG_CONFIG_HOME`, ignored unless absolute, as the XDG spec requires
    pub(crate) xdg_config_home: Option<PathBuf>,
}

impl SearchDirs {
    /// Reads `HOME` and `XDG_CONFIG_HOME` through `lookup`; empty values count as unset
    pub(crate) fn from_lookup(lookup: &dyn Fn(&str) -> Option<std::ffi::OsString>) -> Self {
        let path = |name: &str| {
            lookup(name)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        };
        Self {
            home: path("HOME"),
            xdg_config_home: path("XDG_CONFIG_HOME").filter(|path| path.is_absolute()),
        }
    }
}

/// Returns every path searched, in order: the first that exists is the config
///
/// - XDG: `$XDG_CONFIG_HOME/cloudlease/config.toml` (or `~/.config/cloudlease/config.toml`),
///   then CloudDeck's `cloudeck/config.toml` beside it
/// - macOS: `~/Library/Application Support/cloudlease/config.toml`, then
///   `$XDG_CONFIG_HOME/cloudlease/config.toml`, then `~/.config/cloudlease/config.toml`, then
///   CloudDeck's `~/Library/Application Support/cloudeck/config.toml`
pub(crate) fn search_paths(platform: Platform, dirs: &SearchDirs) -> Vec<PathBuf> {
    let home_config = dirs.home.as_ref().map(|home| home.join(".config"));
    let xdg = dirs.xdg_config_home.clone().or_else(|| home_config.clone());
    let file = |base: &Path, application: &str| base.join(application).join("config.toml");

    let mut paths = Vec::new();
    match platform {
        Platform::Xdg => {
            if let Some(xdg) = &xdg {
                paths.push(file(xdg, "cloudlease"));
                paths.push(file(xdg, "cloudeck"));
            }
        }
        Platform::MacOs => {
            let support = dirs
                .home
                .as_ref()
                .map(|home| home.join("Library").join("Application Support"));
            if let Some(support) = &support {
                paths.push(file(support, "cloudlease"));
            }
            for base in [&dirs.xdg_config_home, &home_config].into_iter().flatten() {
                paths.push(file(base, "cloudlease"));
            }
            if let Some(support) = &support {
                paths.push(file(support, "cloudeck"));
            }
        }
    }
    let mut seen = Vec::with_capacity(paths.len());
    paths.retain(|path| {
        let fresh = !seen.contains(path);
        if fresh {
            seen.push(path.clone());
        }
        fresh
    });
    paths
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::{Platform, SearchDirs, search_paths};

    fn dirs(home: &str, xdg: Option<&str>) -> SearchDirs {
        SearchDirs {
            home: Some(PathBuf::from(home)),
            xdg_config_home: xdg.map(PathBuf::from),
        }
    }

    fn strings(paths: Vec<PathBuf>) -> Vec<String> {
        paths
            .into_iter()
            .map(|path| path.display().to_string())
            .collect()
    }

    #[test]
    fn xdg_search_reads_the_config_home_then_cloudeck() {
        assert_eq!(
            strings(search_paths(Platform::Xdg, &dirs("/home/op", None))),
            [
                "/home/op/.config/cloudlease/config.toml",
                "/home/op/.config/cloudeck/config.toml",
            ]
        );
        assert_eq!(
            strings(search_paths(Platform::Xdg, &dirs("/home/op", Some("/xdg")))),
            ["/xdg/cloudlease/config.toml", "/xdg/cloudeck/config.toml"]
        );
    }

    #[test]
    fn macos_search_falls_back_to_dot_config() {
        assert_eq!(
            strings(search_paths(Platform::MacOs, &dirs("/Users/op", None))),
            [
                "/Users/op/Library/Application Support/cloudlease/config.toml",
                "/Users/op/.config/cloudlease/config.toml",
                "/Users/op/Library/Application Support/cloudeck/config.toml",
            ]
        );
        assert_eq!(
            strings(search_paths(
                Platform::MacOs,
                &dirs("/Users/op", Some("/Users/op/xdg"))
            )),
            [
                "/Users/op/Library/Application Support/cloudlease/config.toml",
                "/Users/op/xdg/cloudlease/config.toml",
                "/Users/op/.config/cloudlease/config.toml",
                "/Users/op/Library/Application Support/cloudeck/config.toml",
            ]
        );
        // an XDG_CONFIG_HOME that is ~/.config is searched once
        assert_eq!(
            search_paths(
                Platform::MacOs,
                &dirs("/Users/op", Some("/Users/op/.config"))
            )
            .len(),
            3
        );
    }

    #[test]
    fn relative_xdg_config_home_is_ignored() {
        let lookup = |name: &str| match name {
            "HOME" => Some("/home/op".into()),
            "XDG_CONFIG_HOME" => Some("relative/config".into()),
            _ => None,
        };
        let dirs = SearchDirs::from_lookup(&lookup);
        assert_eq!(dirs.xdg_config_home, None);
        assert_eq!(
            search_paths(Platform::Xdg, &dirs)[0],
            PathBuf::from("/home/op/.config/cloudlease/config.toml")
        );
    }

    #[test]
    fn no_home_searches_nothing() {
        assert!(search_paths(Platform::MacOs, &SearchDirs::default()).is_empty());
        assert!(search_paths(Platform::Xdg, &SearchDirs::default()).is_empty());
    }
}
