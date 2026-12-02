//! Deployment-wide immutable managed worker profile catalog
//!
//! The `durable_object` attribute macro generates JavaScript-facing items
//! without documentation, so this module relaxes the documentation lint for
//! those generated items only

#![allow(missing_docs)]

use cloudlease_queue::{
    ProfileDigest, StoredWorkerProfile, WorkerProfile, WorkerProfileId, WorkerProfilePage,
};
use serde::{Deserialize, Serialize};
use worker::{DurableObject, Env, Request, Response, Result, SqlStorage, State, durable_object};

use crate::{
    authority::{AUTHORITY_HEADER, GatewayAuthority},
    gateway::route_error,
    unix_seconds,
};

pub(crate) const PROFILE_NAMESPACE_BINDING: &str = "WORKER_PROFILES";
pub(crate) const PROFILE_OBJECT_NAME: &str = "deployment";
const DEFAULT_PAGE_LIMIT: u16 = 50;
const MAX_PAGE_LIMIT: u16 = 100;

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProfilePutRequest {
    pub profile: WorkerProfile,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProfileGetRequest {
    pub profile_id: WorkerProfileId,
}

#[durable_object(fetch)]
/// Owns immutable administrator-defined worker profiles for one deployment
pub struct WorkerProfileCatalogDurableObject {
    state: State,
}

impl DurableObject for WorkerProfileCatalogDurableObject {
    fn new(state: State, _env: Env) -> Self {
        Self { state }
    }

    async fn fetch(&self, request: Request) -> Result<Response> {
        let authority = gateway_authority(&request);
        let mut request = request;
        match (request.path().as_str(), authority) {
            ("/put", GatewayAuthority::Admin) => self.put(&mut request).await,
            ("/get", GatewayAuthority::Admin | GatewayAuthority::Operator) => {
                self.get(&mut request).await
            }
            ("/list", GatewayAuthority::Admin | GatewayAuthority::Operator) => self.list(&request),
            ("/put" | "/get" | "/list", _) => route_error(
                401,
                "unauthorized",
                "worker profiles need administrator or operator authority",
            ),
            _ => route_error(404, "not_found", "unknown worker profile route"),
        }
    }
}

impl WorkerProfileCatalogDurableObject {
    async fn put(&self, request: &mut Request) -> Result<Response> {
        let Some(request) = read_json::<ProfilePutRequest>(request).await else {
            return route_error(400, "invalid_request", "worker profile body is not valid");
        };
        let digest = match request.profile.validate() {
            Ok(digest) => digest,
            Err(_) => return route_error(400, "invalid_request", "worker profile is not valid"),
        };
        let sql = self.state.storage().sql();
        create_schema(&sql)?;
        if let Some(existing) = profile(&sql, &request.profile.profile_id)? {
            if existing.profile_digest != digest {
                return route_error(409, "profile_conflict", "worker profile ids are immutable");
            }
            return Response::from_json(&existing);
        }

        let stored = StoredWorkerProfile {
            profile: request.profile,
            profile_digest: digest,
            created_at_unix_seconds: unix_seconds(),
        };
        sql.exec(
            "INSERT INTO profiles (profile_id, profile_digest, profile, created_at) \
             VALUES (?, ?, ?, ?)",
            Some(vec![
                stored.profile.profile_id.as_str().into(),
                stored.profile_digest.digest().as_str().into(),
                serde_json::to_string(&stored.profile)
                    .map_err(|error| worker::Error::RustError(error.to_string()))?
                    .into(),
                stored.created_at_unix_seconds.into(),
            ]),
        )?;
        Response::from_json(&stored).map(|response| response.with_status(201))
    }

    async fn get(&self, request: &mut Request) -> Result<Response> {
        let Some(request) = read_json::<ProfileGetRequest>(request).await else {
            return route_error(
                400,
                "invalid_request",
                "worker profile request is not valid",
            );
        };
        let sql = self.state.storage().sql();
        create_schema(&sql)?;
        match profile(&sql, &request.profile_id)? {
            Some(profile) => Response::from_json(&profile),
            None => route_error(404, "profile_not_found", "worker profile does not exist"),
        }
    }

    fn list(&self, request: &Request) -> Result<Response> {
        let (after, limit) = match list_query(request) {
            Ok(value) => value,
            Err(message) => return route_error(400, "invalid_request", message),
        };
        let sql = self.state.storage().sql();
        create_schema(&sql)?;
        let mut bindings = Vec::new();
        let filter = if let Some(after) = &after {
            bindings.push(after.as_str().into());
            "WHERE profile_id > ?"
        } else {
            ""
        };
        bindings.push(i64::from(limit + 1).into());
        let rows = sql
            .exec(
                &format!(
                    "SELECT profile_id, profile_digest, profile, created_at FROM profiles \
                     {filter} ORDER BY profile_id ASC LIMIT ?"
                ),
                Some(bindings),
            )?
            .to_array::<ProfileDto>()?;
        let mut profiles = rows
            .into_iter()
            .map(ProfileDto::into_stored)
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let has_more = profiles.len() > usize::from(limit);
        if has_more {
            profiles.pop();
        }
        let next_after_profile_id = has_more
            .then(|| {
                profiles
                    .last()
                    .map(|stored| stored.profile.profile_id.clone())
            })
            .flatten();
        Response::from_json(&WorkerProfilePage {
            profiles,
            next_after_profile_id,
        })
    }
}

fn create_schema(sql: &SqlStorage) -> Result<()> {
    sql.exec(
        "CREATE TABLE IF NOT EXISTS profiles (\
         profile_id TEXT PRIMARY KEY, profile_digest TEXT NOT NULL, profile TEXT NOT NULL, \
         created_at INTEGER NOT NULL)",
        None,
    )?;
    Ok(())
}

fn profile(sql: &SqlStorage, profile_id: &WorkerProfileId) -> Result<Option<StoredWorkerProfile>> {
    sql.exec(
        "SELECT profile_id, profile_digest, profile, created_at FROM profiles \
         WHERE profile_id = ?",
        Some(vec![profile_id.as_str().into()]),
    )?
    .to_array::<ProfileDto>()?
    .into_iter()
    .next()
    .map(ProfileDto::into_stored)
    .transpose()
}

#[derive(Deserialize)]
struct ProfileDto {
    profile_id: String,
    profile_digest: String,
    profile: String,
    created_at: i64,
}

impl ProfileDto {
    fn into_stored(self) -> Result<StoredWorkerProfile> {
        let profile = serde_json::from_str::<WorkerProfile>(&self.profile)
            .map_err(|_| worker::Error::RustError("stored worker profile is invalid".to_owned()))?;
        if profile.profile_id.as_str() != self.profile_id {
            return Err(worker::Error::RustError(
                "stored worker profile identity differs from its key".to_owned(),
            ));
        }
        let profile_digest = ProfileDigest::for_profile(&profile)
            .map_err(|_| worker::Error::RustError("stored profile digest failed".to_owned()))?;
        if profile_digest.digest().as_str() != self.profile_digest {
            return Err(worker::Error::RustError(
                "stored worker profile digest differs from its content".to_owned(),
            ));
        }
        Ok(StoredWorkerProfile {
            profile,
            profile_digest,
            created_at_unix_seconds: self.created_at,
        })
    }
}

fn list_query(
    request: &Request,
) -> std::result::Result<(Option<WorkerProfileId>, u16), &'static str> {
    let url = request
        .url()
        .map_err(|_| "worker profile query is invalid")?;
    let mut after = None;
    let mut limit = DEFAULT_PAGE_LIMIT;
    for (key, value) in url.query_pairs() {
        match key.as_ref() {
            "after_profile_id" if after.is_none() => {
                after = Some(value.parse().map_err(|_| "after_profile_id is not valid")?);
            }
            "limit" => {
                limit = value.parse().map_err(|_| "limit is not valid")?;
                if limit == 0 || limit > MAX_PAGE_LIMIT {
                    return Err("limit is outside 1..=100");
                }
            }
            _ => return Err("worker profile query contains an unknown field"),
        }
    }
    Ok((after, limit))
}

async fn read_json<T: for<'de> Deserialize<'de>>(request: &mut Request) -> Option<T> {
    serde_json::from_str(&request.text().await.ok()?).ok()
}

fn gateway_authority(request: &Request) -> GatewayAuthority {
    request
        .headers()
        .get(AUTHORITY_HEADER)
        .ok()
        .flatten()
        .map_or(GatewayAuthority::Anonymous, |value| {
            GatewayAuthority::parse(&value)
        })
}
