//! A Durable Object's alarm as the core's [`Alarm`], and re-arming it for its earliest
//! deadline

use cloudlease_core::{
    alarm::{self, Alarm, Wake},
    time::UnixMillis,
};
use worker::{ScheduledTime, Storage, js_sys};

use crate::error::{CloudleaseError, CloudleaseResult};

/// The alarm of a Durable Object's storage
#[derive(Clone, Copy)]
pub struct ObjectAlarm<'a>(pub &'a Storage);

impl Alarm for ObjectAlarm<'_> {
    type Error = CloudleaseError;

    async fn get(&self) -> CloudleaseResult<Option<UnixMillis>> {
        // an alarm is never set before the epoch; one that reads so counts as already due
        Ok(self.0.get_alarm().await?.map(|at| {
            u64::try_from(at)
                .ok()
                .and_then(UnixMillis::new)
                .unwrap_or(UnixMillis::EPOCH)
        }))
    }

    async fn set(&self, at: UnixMillis) -> CloudleaseResult<()> {
        #[allow(clippy::cast_precision_loss)]
        // UnixMillis stays within the safe integer range, which f64 holds exactly
        let date = js_sys::Date::new(&js_sys::Number::from(at.as_millis() as f64));

        Ok(self.0.set_alarm(ScheduledTime::new(date)).await?)
    }

    async fn delete(&self) -> CloudleaseResult<()> {
        Ok(self.0.delete_alarm().await?)
    }
}

/// Sets the alarm for the earliest wake, or deletes it when nothing is pending
pub async fn rearm(
    storage: &Storage,
    wakes: impl IntoIterator<Item = Wake>,
    now: UnixMillis,
) -> CloudleaseResult<()> {
    alarm::rearm(&ObjectAlarm(storage), wakes, now).await
}

/// Moves the alarm earlier when a wake is due before it, and otherwise leaves it as it is
///
/// See [`cloudlease_core::alarm::pull_earlier`].
pub async fn pull_earlier(
    storage: &Storage,
    wakes: impl IntoIterator<Item = Wake>,
    now: UnixMillis,
) -> CloudleaseResult<()> {
    alarm::pull_earlier(&ObjectAlarm(storage), wakes, now).await
}

/// Sets the alarm a few seconds out after a handler failed
///
/// See [`cloudlease_core::alarm::rearm_after_failure`].
pub async fn rearm_after_failure(storage: &Storage, now: UnixMillis) -> CloudleaseResult<()> {
    alarm::rearm_after_failure(&ObjectAlarm(storage), now).await
}
