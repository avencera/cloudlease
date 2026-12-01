//! Settings the CLI reads from the environment
//!
//! Each setting has a `CLOUDLEASE_*` name and the `CLOUDECK_*` name CloudDeck used, so
//! existing shells and scripts keep working. The cloudlease name wins when both are set.

use std::{env, ffi::OsString};

/// One environment setting
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum EnvSetting {
    /// The TOML configuration file
    Config,
    /// The named configuration profile
    Profile,
    /// The control-plane origin
    ApiBaseUrl,
    /// The administrator bearer token, for queue creation
    AdminToken,
    /// The operator bearer token
    OperatorToken,
    /// The provider cleanup plan
    CleanupConfig,
}

impl EnvSetting {
    /// Returns the cloudlease name, which error messages point to
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Config => "CLOUDLEASE_CONFIG",
            Self::Profile => "CLOUDLEASE_PROFILE",
            Self::ApiBaseUrl => "CLOUDLEASE_API_BASE_URL",
            Self::AdminToken => "CLOUDLEASE_ADMIN_TOKEN",
            Self::OperatorToken => "CLOUDLEASE_OPERATOR_TOKEN",
            Self::CleanupConfig => "CLOUDLEASE_CLEANUP_CONFIG",
        }
    }

    /// Returns the CloudDeck name read when the cloudlease one is unset
    pub(crate) const fn legacy_name(self) -> &'static str {
        match self {
            Self::Config => "CLOUDECK_CONFIG",
            Self::Profile => "CLOUDECK_PROFILE",
            Self::ApiBaseUrl => "CLOUDECK_API_BASE_URL",
            Self::AdminToken => "CLOUDECK_ADMIN_TOKEN",
            Self::OperatorToken => "CLOUDECK_OPERATOR_TOKEN",
            Self::CleanupConfig => "CLOUDECK_CLEANUP_CONFIG",
        }
    }

    /// Reads the setting from the process environment
    pub(crate) fn read(self) -> Option<OsString> {
        self.read_from(|name| env::var_os(name))
    }

    /// Reads the setting as text; a value that is not UTF-8 counts as unset
    pub(crate) fn read_string(self) -> Option<String> {
        self.read().and_then(|value| value.into_string().ok())
    }

    /// Reads the setting through `lookup`, preferring the cloudlease name
    pub(crate) fn read_from(self, lookup: impl Fn(&str) -> Option<OsString>) -> Option<OsString> {
        lookup(self.name()).or_else(|| lookup(self.legacy_name()))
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
    fn the_cloudlease_name_wins_over_the_cloudeck_fallback() {
        let both = lookup(&[
            ("CLOUDLEASE_OPERATOR_TOKEN", "new"),
            ("CLOUDECK_OPERATOR_TOKEN", "old"),
        ]);
        assert_eq!(
            EnvSetting::OperatorToken.read_from(&both),
            Some(OsString::from("new"))
        );

        let legacy = lookup(&[("CLOUDECK_API_BASE_URL", "https://queue.example")]);
        assert_eq!(
            EnvSetting::ApiBaseUrl.read_from(&legacy),
            Some(OsString::from("https://queue.example"))
        );
        assert_eq!(EnvSetting::AdminToken.read_from(&legacy), None);
    }

    #[test]
    fn every_setting_pairs_a_cloudlease_name_with_its_cloudeck_name() {
        for setting in [
            EnvSetting::Config,
            EnvSetting::Profile,
            EnvSetting::ApiBaseUrl,
            EnvSetting::AdminToken,
            EnvSetting::OperatorToken,
            EnvSetting::CleanupConfig,
        ] {
            let suffix = setting.name().strip_prefix("CLOUDLEASE_").unwrap();
            assert_eq!(setting.legacy_name(), format!("CLOUDECK_{suffix}"));
        }
    }
}
