//! Settings the CLI reads from the environment
//!
//! Each setting has one current `CLOUDLEASE_*` name, which messages point to, and the older
//! names read when it is unset, so existing shells and scripts keep working. An empty
//! variable counts as unset.

use std::{env, ffi::OsString};

/// One environment setting
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum EnvSetting {
    /// The TOML configuration file
    Config,
    /// The named configuration context
    Context,
    /// The provider cleanup plan
    CleanupConfig,
    /// The queue Worker origin
    QueueUrl,
    /// The queue Worker operator bearer token
    QueueOperatorToken,
    /// The queue Worker administrator bearer token, for queue creation
    QueueAdminToken,
    /// The machines Worker origin
    MachinesUrl,
    /// The machines Worker operator bearer token
    MachinesOperatorToken,
    /// A machines Worker client bearer token
    MachinesClientToken,
}

impl EnvSetting {
    /// Every setting, for tests and documentation
    #[cfg(test)]
    pub(crate) const ALL: [Self; 9] = [
        Self::Config,
        Self::Context,
        Self::CleanupConfig,
        Self::QueueUrl,
        Self::QueueOperatorToken,
        Self::QueueAdminToken,
        Self::MachinesUrl,
        Self::MachinesOperatorToken,
        Self::MachinesClientToken,
    ];

    /// Returns the names read, the current one first
    pub(crate) const fn names(self) -> &'static [&'static str] {
        match self {
            Self::Config => &["CLOUDLEASE_CONFIG", "CLOUDECK_CONFIG"],
            Self::Context => &["CLOUDLEASE_CONTEXT"],
            Self::CleanupConfig => &["CLOUDLEASE_CLEANUP_CONFIG", "CLOUDECK_CLEANUP_CONFIG"],
            Self::QueueUrl => &[
                "CLOUDLEASE_QUEUE_URL",
                "CLOUDLEASE_API_BASE_URL",
                "CLOUDECK_API_BASE_URL",
            ],
            Self::QueueOperatorToken => &[
                "CLOUDLEASE_QUEUE_OPERATOR_TOKEN",
                "CLOUDLEASE_OPERATOR_TOKEN",
                "CLOUDECK_OPERATOR_TOKEN",
            ],
            Self::QueueAdminToken => &[
                "CLOUDLEASE_QUEUE_ADMIN_TOKEN",
                "CLOUDLEASE_ADMIN_TOKEN",
                "CLOUDECK_ADMIN_TOKEN",
            ],
            Self::MachinesUrl => &["CLOUDLEASE_MACHINES_URL"],
            Self::MachinesOperatorToken => &["CLOUDLEASE_MACHINES_OPERATOR_TOKEN"],
            Self::MachinesClientToken => &["CLOUDLEASE_MACHINES_CLIENT_TOKEN"],
        }
    }

    /// Returns the current name, which messages point to
    pub(crate) const fn name(self) -> &'static str {
        self.names()[0]
    }

    /// Reads the setting from the process environment
    pub(crate) fn read(self) -> Option<OsString> {
        self.read_from(|name| env::var_os(name))
    }

    /// Reads the setting as text; a value that is not UTF-8 counts as unset
    pub(crate) fn read_string(self) -> Option<String> {
        self.read().and_then(|value| value.into_string().ok())
    }

    /// Reads the setting through `lookup`, taking the first name set to a non-empty value,
    /// along with that name
    pub(crate) fn read_named_from(
        self,
        lookup: impl Fn(&str) -> Option<OsString>,
    ) -> Option<(&'static str, OsString)> {
        self.names().iter().find_map(|name| {
            lookup(name)
                .filter(|value| !value.is_empty())
                .map(|value| (*name, value))
        })
    }

    /// Reads the setting through `lookup`
    pub(crate) fn read_from(self, lookup: impl Fn(&str) -> Option<OsString>) -> Option<OsString> {
        self.read_named_from(lookup).map(|(_, value)| value)
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, ffi::OsString};

    use super::EnvSetting;

    fn lookup(vars: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> {
        let vars: BTreeMap<String, OsString> = vars
            .iter()
            .map(|(name, value)| ((*name).to_owned(), OsString::from(value)))
            .collect();
        move |name| vars.get(name).cloned()
    }

    #[test]
    fn the_current_name_wins_and_older_names_fall_back_in_order() {
        let all = lookup(&[
            ("CLOUDLEASE_QUEUE_OPERATOR_TOKEN", "newest"),
            ("CLOUDLEASE_OPERATOR_TOKEN", "older"),
            ("CLOUDECK_OPERATOR_TOKEN", "oldest"),
        ]);
        assert_eq!(
            EnvSetting::QueueOperatorToken.read_from(&all),
            Some(OsString::from("newest"))
        );

        let older = lookup(&[
            ("CLOUDLEASE_OPERATOR_TOKEN", "older"),
            ("CLOUDECK_OPERATOR_TOKEN", "oldest"),
        ]);
        assert_eq!(
            EnvSetting::QueueOperatorToken.read_named_from(&older),
            Some(("CLOUDLEASE_OPERATOR_TOKEN", OsString::from("older")))
        );

        let legacy = lookup(&[("CLOUDECK_API_BASE_URL", "https://queue.example")]);
        assert_eq!(
            EnvSetting::QueueUrl.read_from(&legacy),
            Some(OsString::from("https://queue.example"))
        );
        assert_eq!(EnvSetting::QueueAdminToken.read_from(&legacy), None);
    }

    #[test]
    fn empty_values_count_as_unset() {
        let vars = lookup(&[
            ("CLOUDLEASE_QUEUE_URL", ""),
            ("CLOUDLEASE_API_BASE_URL", "https://queue.example"),
        ]);
        assert_eq!(
            EnvSetting::QueueUrl.read_from(&vars),
            Some(OsString::from("https://queue.example"))
        );
    }

    #[test]
    fn removed_profile_variables_are_not_read() {
        let vars = lookup(&[("CLOUDLEASE_PROFILE", "prod"), ("CLOUDECK_PROFILE", "prod")]);
        assert_eq!(EnvSetting::Context.read_from(&vars), None);
        for setting in EnvSetting::ALL {
            assert!(
                setting
                    .names()
                    .iter()
                    .all(|name| !name.ends_with("PROFILE")),
                "{setting:?}"
            );
            assert!(setting.name().starts_with("CLOUDLEASE_"), "{setting:?}");
        }
    }
}
