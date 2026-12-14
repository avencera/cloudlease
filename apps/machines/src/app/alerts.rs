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
        monitor::{COOLDOWN_PATH, CooldownReply, CooldownRequest},
        settings::secret,
    },
};

const TIMEOUT: Duration = Duration::from_secs(10);

async fn allow(env: &Env, alert: &Alert) -> bool {
    let Some(cooldown) = &alert.cooldown else {
        return true;
    };
    let Ok(namespace) = env.durable_object(MONITOR) else {
        return true;
    };
    let Ok(stub) = namespace.get_by_name(MONITOR_OBJECT) else {
        return true;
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
        Ok(reply) => reply.send,
        Err(error) => {
            worker::console_warn!("monitor cooldown check failed, sending alert: {error}");
            true
        }
    }
}

/// Posts an alert to `NTFY_URL`, and to the log either way
pub async fn notify(env: &Env, alert: &Alert) {
    if !allow(env, alert).await {
        worker::console_warn!(
            "cloudlease alert (suppressed): {}: {}",
            alert.title,
            alert.message
        );
        return;
    }
    worker::console_warn!("cloudlease alert: {}: {}", alert.title, alert.message);

    let Some(topic) = secret(env, NTFY_URL) else {
        worker::console_error!("{NTFY_URL} is not set, so the alert above was not sent");
        return;
    };
    let url = match worker::Url::parse(&topic) {
        Ok(url) => url,
        Err(error) => {
            worker::console_error!("{NTFY_URL} is not a URL: {error}");
            return;
        }
    };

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

    match WorkersFetchTransport.send(request).await {
        Ok(response) if (200..300).contains(&response.status) => {}
        Ok(response) => worker::console_error!("ntfy answered HTTP {}", response.status),
        Err(error) => worker::console_error!("ntfy failed: {error}"),
    }
}
