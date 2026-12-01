//! `stage watch`: EC2 posts `spot/instance-action` about two minutes before it takes a Spot
//! instance back; this polls for it through IMDSv2 and creates a flag file when it comes

use std::fs::OpenOptions;
use std::path::Path;
use std::time::{Duration, SystemTime};

use reqwest::redirect::Policy;
use reqwest::{Client, StatusCode};

use super::StageError;
use crate::output;

const POLL_INTERVAL: Duration = Duration::from_secs(5);
const TOKEN_TTL_SECONDS: &str = "21600";

/// Polls `imds` until a Spot interruption notice comes, then creates `flag` and returns
///
/// Each request gives up after 5 s, so a hung metadata service cannot eat the two minutes.
/// The metadata service is link-local, so no proxy in the environment is used, and a redirect
/// is never followed, so only the notice path itself can answer 200
pub(super) async fn watch(imds: &str, flag: &Path) -> Result<(), StageError> {
    let client = Client::builder()
        .connect_timeout(Duration::from_secs(2))
        .timeout(Duration::from_secs(5))
        .no_proxy()
        .redirect(Policy::none())
        .build()
        .map_err(StageError::HttpClient)?;
    let mut token = None;
    loop {
        if token.is_none() {
            token = fetch_token(&client, imds).await;
        }
        let notice = client
            .get(format!("{imds}/meta-data/spot/instance-action"))
            // sent even when no token came; a 401 drops the token so the next poll fetches one
            .header("X-aws-ec2-metadata-token", token.as_deref().unwrap_or(""))
            .send()
            .await
            .map(|response| response.status());
        match notice {
            Ok(StatusCode::OK) => {
                touch(flag).map_err(|error| StageError::Flag(flag.display().to_string(), error))?;
                output::line(&format!(
                    "Spot interruption notice: {} created",
                    flag.display()
                ))?;
                return Ok(());
            }
            Ok(StatusCode::UNAUTHORIZED) => token = None,
            // 404 until a notice is posted; no answer at all is retried the same way
            _ => {}
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

async fn fetch_token(client: &Client, imds: &str) -> Option<String> {
    let response = client
        .put(format!("{imds}/api/token"))
        .header("X-aws-ec2-metadata-token-ttl-seconds", TOKEN_TTL_SECONDS)
        .send()
        .await
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    response.text().await.ok()
}

// creates the flag, or updates its time without truncating it, as touch does
fn touch(flag: &Path) -> std::io::Result<()> {
    let file = OpenOptions::new().create(true).append(true).open(flag)?;
    file.set_modified(SystemTime::now())
}
