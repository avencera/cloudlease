//! Sending alerts to the ntfy topic
//!
//! An alert that cannot be sent is logged and dropped: alerting never blocks a cap, a release
//! or a sweep.

use std::time::Duration;

use cloudlease_machines::alert::Alert;
use cloudlease_provider::http::{HttpMethod, HttpRequest, HttpTransport};
use cloudlease_worker::{http::call_json, runtime::WorkersFetchTransport};
use worker::{Env, Method};

use crate::{
    MONITOR, MONITOR_OBJECT, NTFY_TOKEN, NTFY_URL,
    app::{
        monitor::{
            COOLDOWN_CLEAR_PATH, COOLDOWN_PATH, CooldownClear, CooldownReply, CooldownRequest,
        },
        settings::secret,
    },
};

const TIMEOUT: Duration = Duration::from_secs(10);

enum Reservation {
    Send(Option<(String, i64)>),
    Suppressed,
}

async fn reserve(env: &Env, alert: &Alert) -> Reservation {
    let Some(cooldown) = &alert.cooldown else {
        return Reservation::Send(None);
    };
    let Ok(namespace) = env.durable_object(MONITOR) else {
        return Reservation::Send(None);
    };
    let Ok(stub) = namespace.get_by_name(MONITOR_OBJECT) else {
        return Reservation::Send(None);
    };
    let request = CooldownRequest {
        key: cooldown.key.clone(),
        cooldown_ms: u64::try_from(cooldown.duration.as_millis()).unwrap_or(u64::MAX),
    };
    match call_json::<_, CooldownReply>(
        &stub,
        MONITOR_OBJECT,
        Method::Post,
        &format!("https://monitor{COOLDOWN_PATH}"),
        Some(&request),
    )
    .await
    {
        Ok(reply) if reply.send => {
            Reservation::Send(reply.until_ms.map(|until| (cooldown.key.clone(), until)))
        }
        Ok(_) => Reservation::Suppressed,
        Err(error) => {
            worker::console_warn!("monitor cooldown check failed, sending alert: {error}");
            Reservation::Send(None)
        }
    }
}

async fn clear_reservation(env: &Env, key: String, until_ms: i64) {
    let Ok(namespace) = env.durable_object(MONITOR) else {
        return;
    };
    let Ok(stub) = namespace.get_by_name(MONITOR_OBJECT) else {
        return;
    };
    let request = CooldownClear { key, until_ms };
    if let Err(error) = call_json::<_, serde_json::Value>(
        &stub,
        MONITOR_OBJECT,
        Method::Post,
        &format!("https://monitor{COOLDOWN_CLEAR_PATH}"),
        Some(&request),
    )
    .await
    {
        worker::console_warn!("monitor cooldown clear failed: {error}");
    }
}

/// Posts an alert to `NTFY_URL`, and to the log either way
pub async fn notify(env: &Env, alert: &Alert) {
    let Some(topic) = secret(env, NTFY_URL) else {
        worker::console_warn!("cloudlease alert: {}: {}", alert.title, alert.message);
        worker::console_error!("{NTFY_URL} is not set, so the alert above was not sent");
        return;
    };
    let url = match worker::Url::parse(&topic) {
        Ok(url) => url,
        Err(error) => {
            worker::console_warn!("cloudlease alert: {}: {}", alert.title, alert.message);
            worker::console_error!("{NTFY_URL} is not a URL: {error}");
            return;
        }
    };

    let reserved = match reserve(env, alert).await {
        Reservation::Send(reserved) => reserved,
        Reservation::Suppressed => {
            worker::console_warn!(
                "cloudlease alert (suppressed): {}: {}",
                alert.title,
                alert.message
            );
            return;
        }
    };
    worker::console_warn!("cloudlease alert: {}: {}", alert.title, alert.message);

    let mut headers = vec![
        ("title".to_owned(), alert.title.clone()),
        ("priority".to_owned(), alert.priority.header().to_owned()),
        ("tags".to_owned(), "cloudlease".to_owned()),
    ];
    if let Some(token) = secret(env, NTFY_TOKEN) {
        headers.push(("authorization".to_owned(), format!("Bearer {token}")));
    }
    let request = HttpRequest {
        method: HttpMethod::Post,
        url,
        headers,
        body: Some(alert.message.clone().into_bytes()),
        timeout: TIMEOUT,
    };

    let delivered = match WorkersFetchTransport.send(request).await {
        Ok(response) if (200..300).contains(&response.status) => true,
        Ok(response) => {
            worker::console_error!("ntfy answered HTTP {}", response.status);
            false
        }
        Err(error) => {
            worker::console_error!("ntfy failed: {error}");
            false
        }
    };
    if !delivered && let Some((key, until_ms)) = reserved {
        clear_reservation(env, key, until_ms).await;
    }
}
