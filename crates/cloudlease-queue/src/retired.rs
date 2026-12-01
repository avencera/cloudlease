//! Wire fields that outlived the feature behind them

use serde::{
    Deserialize, Deserializer, Serialize, Serializer,
    de::{Error as _, IgnoredAny},
};

/// The `service` and `service_endpoint` slots of retired Modal service workers
///
/// Command-only callers still send `"service": null`, and request digests cover that field,
/// so the slot serializes as `null` to keep every existing request byte for byte. It accepts
/// `null` or an omitted field and refuses any value, so a request for a service worker fails
/// loudly instead of launching a command worker that never serves
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct RetiredService;

impl Serialize for RetiredService {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_none()
    }
}

impl<'de> Deserialize<'de> for RetiredService {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        match Option::<IgnoredAny>::deserialize(deserializer)? {
            None => Ok(Self),
            Some(_) => Err(D::Error::custom(
                "managed service workers are not supported; send null or omit the field",
            )),
        }
    }
}
