//! Sync keys and persisted per-device state (folder hierarchy + item fingerprints).

use std::collections::BTreeMap;

use anyhow::Result;
use serde::{de::DeserializeOwned, Deserialize, Serialize};

use crate::db;

use super::convert::Options;
use super::Ctx;

pub const HIERARCHY: &str = "h";

#[derive(Debug, Clone, PartialEq)]
pub enum SyncKey {
    Initial,
    Key { uuid: String, counter: i64 },
}

impl SyncKey {
    pub fn parse(s: &str) -> Option<SyncKey> {
        let s = s.trim();
        if s == "0" {
            return Some(SyncKey::Initial);
        }
        let rest = s.strip_prefix('{')?;
        let (uuid, counter) = rest.split_once('}')?;
        if uuid.len() != 36 || !uuid.chars().all(|c| c.is_ascii_hexdigit() || c == '-') {
            return None;
        }
        Some(SyncKey::Key {
            uuid: uuid.to_string(),
            counter: counter.parse().ok()?,
        })
    }
}

pub fn make_key(uuid: &str, counter: i64) -> String {
    format!("{{{uuid}}}{counter}")
}

pub fn new_uuid() -> String {
    uuid::Uuid::new_v4().to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct HierarchyState {
    /// short id -> (parent short id, name, type)
    pub folders: BTreeMap<String, (String, String, u8)>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct CollectionState {
    pub backend_id: String,
    pub class: String,
    pub meta: String,
    pub filter: u8,
    /// item id -> fingerprint, as known by the device
    pub items: BTreeMap<String, String>,
    /// client id -> server id of the last processed Adds (idempotent retries)
    pub client_ids: Vec<(String, String)>,
    /// Options remembered for empty/partial Sync requests
    pub options: Option<Options>,
    /// last backend signature (Ping)
    pub signature: String,
    /// number of consecutive retries of the same key (loop detection)
    pub retries: u32,
    pub window: u32,
}

pub async fn load<T: DeserializeOwned>(
    ctx: &Ctx,
    collection: &str,
    key: &SyncKey,
) -> Result<Option<T>> {
    let SyncKey::Key { uuid, counter } = key else {
        return Ok(None);
    };
    let Some(data) = db::state_get(&ctx.app.db, ctx.dev.id, collection, uuid, *counter).await?
    else {
        return Ok(None);
    };
    Ok(serde_json::from_slice(&data).ok())
}

pub async fn load_latest<T: DeserializeOwned>(
    ctx: &Ctx,
    collection: &str,
) -> Result<Option<(String, i64, T)>> {
    let Some((uuid, counter, data)) = db::state_latest(&ctx.app.db, ctx.dev.id, collection).await?
    else {
        return Ok(None);
    };
    Ok(serde_json::from_slice(&data)
        .ok()
        .map(|t| (uuid, counter, t)))
}

pub async fn save<T: Serialize>(
    ctx: &Ctx,
    collection: &str,
    uuid: &str,
    counter: i64,
    v: &T,
) -> Result<()> {
    let data = serde_json::to_vec(v)?;
    db::state_put(&ctx.app.db, ctx.dev.id, collection, uuid, counter, &data).await
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn keys() {
        let u = new_uuid();
        let k = make_key(&u, 5);
        assert_eq!(
            SyncKey::parse(&k),
            Some(SyncKey::Key {
                uuid: u,
                counter: 5
            })
        );
        assert_eq!(SyncKey::parse("0"), Some(SyncKey::Initial));
        assert_eq!(SyncKey::parse("garbage"), None);
    }
}
