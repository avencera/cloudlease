//! Validated string wrappers for provider request fields

/// Declares a string newtype that only its `parse` function can build
macro_rules! validated {
    ($(#[$meta:meta])* $name:ident, $message:literal, $valid:expr) => {
        $(#[$meta])*
        #[derive(Clone, Debug, Eq, PartialEq)]
        pub struct $name(String);

        impl $name {
            /// Validates and wraps a value
            pub fn parse(value: impl Into<String>) -> $crate::error::ProviderResult<Self> {
                let value = value.into();
                let valid: fn(&str) -> bool = $valid;
                if !valid(&value) {
                    return Err($crate::error::ProviderError::validation($message));
                }

                Ok(Self(value))
            }

            /// Returns the value
            #[must_use]
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl serde::Serialize for $name {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_str(&self.0)
            }
        }

        // stored values are parsed again, so a record can never hold one `parse` refuses
        impl<'de> serde::Deserialize<'de> for $name {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let value = String::deserialize(deserializer)?;
                Self::parse(value).map_err(serde::de::Error::custom)
            }
        }
    };
}

pub(crate) use validated;
