//! SQLite persistence (WAL). All queries are parameterised.

use std::path::Path;
use std::str::FromStr;
use std::time::Duration;

use anyhow::{Context, Result};
use serde::Serialize;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use sqlx::{FromRow, Row, SqlitePool};

use crate::config::Settings;
use crate::util::now;

pub type Db = SqlitePool;

pub async fn open(data_dir: &Path) -> Result<Db> {
    std::fs::create_dir_all(data_dir).with_context(|| format!("create {}", data_dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(data_dir, std::fs::Permissions::from_mode(0o700));
    }
    let path = data_dir.join("active-push.db");
    let opts = SqliteConnectOptions::from_str(&format!("sqlite://{}", path.display()))?
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .synchronous(SqliteSynchronous::Normal)
        .foreign_keys(true)
        .busy_timeout(Duration::from_secs(15))
        // new databases release freed pages incrementally (see housekeeping)
        .auto_vacuum(sqlx::sqlite::SqliteAutoVacuum::Incremental);
    let pool = SqlitePoolOptions::new()
        .max_connections(8)
        .connect_with(opts)
        .await
        .with_context(|| format!("open database {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for f in ["active-push.db", "active-push.db-wal", "active-push.db-shm"] {
            let _ =
                std::fs::set_permissions(data_dir.join(f), std::fs::Permissions::from_mode(0o600));
        }
    }
    sqlx::migrate!("./migrations").run(&pool).await?;
    Ok(pool)
}

// ------------------------------------------------------------------ settings

pub async fn load_settings(db: &Db) -> Result<(Settings, i64)> {
    let row = sqlx::query("SELECT json, revision FROM settings WHERE id = 1")
        .fetch_optional(db)
        .await?;
    match row {
        Some(r) => {
            let json: String = r.get(0);
            let rev: i64 = r.get(1);
            let s: Settings = serde_json::from_str(&json).context("stored settings are invalid")?;
            Ok((s, rev))
        }
        None => {
            let s = Settings::default();
            save_settings(db, &s).await?;
            Ok((s, 1))
        }
    }
}

pub async fn save_settings(db: &Db, s: &Settings) -> Result<i64> {
    let json = serde_json::to_string(s)?;
    let r = sqlx::query(
        "INSERT INTO settings (id, json, revision, updated_at) VALUES (1, ?, 1, ?)
         ON CONFLICT(id) DO UPDATE SET json = excluded.json, revision = settings.revision + 1, updated_at = excluded.updated_at
         RETURNING revision",
    )
    .bind(json)
    .bind(now())
    .fetch_one(db)
    .await?;
    Ok(r.get(0))
}

/// Save settings only if the caller still has the expected revision.
/// This prevents two panel sessions from silently overwriting each other.
pub async fn save_settings_if_revision(
    db: &Db,
    s: &Settings,
    expected_revision: i64,
) -> Result<Option<i64>> {
    let json = serde_json::to_string(s)?;
    let r = sqlx::query(
        "UPDATE settings SET json = ?, revision = revision + 1, updated_at = ?
         WHERE id = 1 AND revision = ? RETURNING revision",
    )
    .bind(json)
    .bind(now())
    .bind(expected_revision)
    .fetch_optional(db)
    .await?;
    Ok(r.map(|row| row.get(0)))
}

// ------------------------------------------------------------------ devices

#[derive(Debug, Clone, FromRow, Serialize, Default)]
pub struct Device {
    pub id: i64,
    pub device_id: String,
    pub username: String,
    pub device_type: String,
    pub user_agent: String,
    pub model: String,
    pub imei: String,
    pub friendly_name: String,
    pub os: String,
    pub os_language: String,
    pub phone_number: String,
    pub mobile_operator: String,
    pub as_version: String,
    pub policy_key: i64,
    pub policy_temp_key: i64,
    pub policy_name: String,
    pub policy_hash: String,
    pub wipe_status: i64,
    pub wipe_requested_at: Option<i64>,
    pub wipe_requested_by: Option<String>,
    pub wipe_completed_at: Option<i64>,
    pub blocked: i64,
    pub approved: i64,
    pub first_seen: i64,
    pub last_seen: i64,
    pub last_ip: String,
    pub last_command: String,
    pub requests: i64,
    #[serde(skip)]
    pub recovery_password: String,
    #[serde(skip)]
    pub ping_folders: String,
    pub ping_lifetime: i64,
    #[serde(skip)]
    pub last_sync_request: String,
    pub notes: String,
}

/// Wipe status values (Z-Push SYNC_PROVISION_RWSTATUS_*).
pub const WIPE_NA: i64 = 0;
pub const WIPE_OK: i64 = 1;
pub const WIPE_PENDING: i64 = 2;
pub const WIPE_REQUESTED: i64 = 4;
pub const WIPE_WIPED: i64 = 8;
pub const WIPE_ACCOUNT_PENDING: i64 = 16;
pub const WIPE_ACCOUNT_REQUESTED: i64 = 32;
pub const WIPE_ACCOUNT_WIPED: i64 = 64;

pub fn wipe_pending(status: i64) -> bool {
    matches!(
        status,
        WIPE_PENDING | WIPE_REQUESTED | WIPE_ACCOUNT_PENDING | WIPE_ACCOUNT_REQUESTED
    )
}

pub async fn device_get_or_create(
    db: &Db,
    device_id: &str,
    username: &str,
    device_type: &str,
    user_agent: &str,
    approved_default: bool,
) -> Result<(Device, bool)> {
    if let Some(d) = device_get(db, device_id, username).await? {
        return Ok((d, false));
    }
    let ts = now();
    let inserted = sqlx::query(
        "INSERT OR IGNORE INTO devices (device_id, username, device_type, user_agent, first_seen, last_seen, approved)
         VALUES (?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(device_id)
    .bind(username)
    .bind(device_type)
    .bind(user_agent)
    .bind(ts)
    .bind(ts)
    .bind(approved_default as i64)
    .execute(db)
    .await?
    .rows_affected()
        == 1;
    let d = device_get(db, device_id, username)
        .await?
        .context("device insert failed")?;
    Ok((d, inserted))
}

pub async fn device_get(db: &Db, device_id: &str, username: &str) -> Result<Option<Device>> {
    Ok(
        sqlx::query_as::<_, Device>("SELECT * FROM devices WHERE device_id = ? AND username = ?")
            .bind(device_id)
            .bind(username)
            .fetch_optional(db)
            .await?,
    )
}

pub async fn device_by_id(db: &Db, id: i64) -> Result<Option<Device>> {
    Ok(
        sqlx::query_as::<_, Device>("SELECT * FROM devices WHERE id = ?")
            .bind(id)
            .fetch_optional(db)
            .await?,
    )
}

pub async fn device_list(db: &Db) -> Result<Vec<Device>> {
    Ok(
        sqlx::query_as::<_, Device>("SELECT * FROM devices ORDER BY last_seen DESC")
            .fetch_all(db)
            .await?,
    )
}

pub async fn device_touch(
    db: &Db,
    id: i64,
    ip: &str,
    command: &str,
    as_version: &str,
    user_agent: &str,
    device_type: &str,
) -> Result<()> {
    sqlx::query(
        "UPDATE devices SET last_seen = ?, last_ip = ?, last_command = ?, requests = requests + 1,
            as_version = CASE WHEN ? = '' THEN as_version ELSE ? END,
            user_agent = CASE WHEN ? = '' THEN user_agent ELSE ? END,
            device_type = CASE WHEN ? = '' THEN device_type ELSE ? END
         WHERE id = ?",
    )
    .bind(now())
    .bind(ip)
    .bind(command)
    .bind(as_version)
    .bind(as_version)
    .bind(user_agent)
    .bind(user_agent)
    .bind(device_type)
    .bind(device_type)
    .bind(id)
    .execute(db)
    .await?;
    Ok(())
}

#[derive(Debug, Default, Clone)]
pub struct DeviceInfo {
    pub model: Option<String>,
    pub imei: Option<String>,
    pub friendly_name: Option<String>,
    pub os: Option<String>,
    pub os_language: Option<String>,
    pub phone_number: Option<String>,
    pub mobile_operator: Option<String>,
    pub user_agent: Option<String>,
}

pub async fn device_set_info(db: &Db, id: i64, i: &DeviceInfo) -> Result<()> {
    sqlx::query(
        "UPDATE devices SET model = COALESCE(?, model), imei = COALESCE(?, imei), friendly_name = COALESCE(?, friendly_name),
         os = COALESCE(?, os), os_language = COALESCE(?, os_language), phone_number = COALESCE(?, phone_number),
         mobile_operator = COALESCE(?, mobile_operator), user_agent = COALESCE(?, user_agent) WHERE id = ?",
    )
    .bind(&i.model)
    .bind(&i.imei)
    .bind(&i.friendly_name)
    .bind(&i.os)
    .bind(&i.os_language)
    .bind(&i.phone_number)
    .bind(&i.mobile_operator)
    .bind(&i.user_agent)
    .bind(id)
    .execute(db)
    .await?;
    Ok(())
}

pub async fn device_set_field(
    db: &Db,
    id: i64,
    field: DeviceField,
    value: Option<i64>,
    text: Option<&str>,
) -> Result<()> {
    let col = match field {
        DeviceField::PolicyKey => "policy_key",
        DeviceField::PolicyTempKey => "policy_temp_key",
        DeviceField::WipeStatus => "wipe_status",
        DeviceField::Blocked => "blocked",
        DeviceField::Approved => "approved",
        DeviceField::PingLifetime => "ping_lifetime",
        DeviceField::PolicyName => "policy_name",
        DeviceField::PolicyHash => "policy_hash",
        DeviceField::RecoveryPassword => "recovery_password",
        DeviceField::PingFolders => "ping_folders",
        DeviceField::LastSyncRequest => "last_sync_request",
        DeviceField::Notes => "notes",
    };
    let sql = format!("UPDATE devices SET {col} = ? WHERE id = ?");
    // `col` comes from the match above, never from input
    let q = sqlx::query(sqlx::AssertSqlSafe(sql));
    let q = match (value, text) {
        (Some(v), _) => q.bind(v),
        (None, Some(t)) => q.bind(t.to_string()),
        (None, None) => q.bind(Option::<String>::None),
    };
    let r = q.bind(id).execute(db).await?;
    if r.rows_affected() == 0 {
        return Err(anyhow::anyhow!("device {id} not found"));
    }
    Ok(())
}

#[derive(Debug, Clone, Copy)]
pub enum DeviceField {
    PolicyKey,
    PolicyTempKey,
    WipeStatus,
    Blocked,
    Approved,
    PingLifetime,
    PolicyName,
    PolicyHash,
    RecoveryPassword,
    PingFolders,
    LastSyncRequest,
    Notes,
}

pub async fn device_request_wipe(db: &Db, id: i64, by: &str, account_only: bool) -> Result<()> {
    let st = if account_only {
        WIPE_ACCOUNT_PENDING
    } else {
        WIPE_PENDING
    };
    let r = sqlx::query("UPDATE devices SET wipe_status = ?, wipe_requested_at = ?, wipe_requested_by = ?, wipe_completed_at = NULL WHERE id = ?")
        .bind(st)
        .bind(now())
        .bind(by)
        .bind(id)
        .execute(db)
        .await?;
    if r.rows_affected() == 0 {
        return Err(anyhow::anyhow!("device {id} not found"));
    }
    Ok(())
}

pub async fn device_wipe_done(db: &Db, id: i64, status: i64) -> Result<()> {
    // a wiped device stays blocked until an administrator releases it
    let r = sqlx::query(
        "UPDATE devices SET wipe_status = ?, wipe_completed_at = ?, blocked = 1 WHERE id = ?",
    )
    .bind(status)
    .bind(now())
    .bind(id)
    .execute(db)
    .await?;
    if r.rows_affected() == 0 {
        return Err(anyhow::anyhow!("device {id} not found"));
    }
    Ok(())
}

pub async fn device_delete(db: &Db, id: i64) -> Result<()> {
    let r = sqlx::query("DELETE FROM devices WHERE id = ?")
        .bind(id)
        .execute(db)
        .await?;
    if r.rows_affected() == 0 {
        return Err(anyhow::anyhow!("device {id} not found"));
    }
    Ok(())
}

pub async fn device_reset_states(db: &Db, id: i64) -> Result<()> {
    let mut tx = db.begin().await?;
    sqlx::query("DELETE FROM sync_states WHERE device_rowid = ?")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM folder_stats WHERE device_rowid = ?")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    let r =
        sqlx::query("UPDATE devices SET ping_folders = '', last_sync_request = '' WHERE id = ?")
            .bind(id)
            .execute(&mut *tx)
            .await?;
    if r.rows_affected() == 0 {
        return Err(anyhow::anyhow!("device {id} not found"));
    }
    tx.commit().await?;
    Ok(())
}

pub async fn devices_cleanup_inactive(db: &Db, days: u32) -> Result<u64> {
    if days == 0 {
        return Ok(0);
    }
    let cutoff = now() - days as i64 * 86400;
    let r = sqlx::query(
        "DELETE FROM devices WHERE last_seen < ? AND wipe_status NOT IN (2, 4, 16, 32)",
    )
    .bind(cutoff)
    .execute(db)
    .await?;
    Ok(r.rows_affected())
}

// ------------------------------------------------------------------ states

pub async fn state_get(
    db: &Db,
    dev: i64,
    collection: &str,
    uuid: &str,
    counter: i64,
) -> Result<Option<Vec<u8>>> {
    let r = sqlx::query(
        "SELECT data FROM sync_states WHERE device_rowid = ? AND collection = ? AND uuid = ? AND counter = ?",
    )
    .bind(dev)
    .bind(collection)
    .bind(uuid)
    .bind(counter)
    .fetch_optional(db)
    .await?;
    Ok(r.map(|r| r.get(0)))
}

/// Store state `counter` and drop everything older than `counter - 1`
/// (the previous state is kept so a device may retry a lost response).
pub async fn state_put(
    db: &Db,
    dev: i64,
    collection: &str,
    uuid: &str,
    counter: i64,
    data: &[u8],
) -> Result<()> {
    let mut tx = db.begin().await?;
    sqlx::query(
        "INSERT OR REPLACE INTO sync_states (device_rowid, collection, uuid, counter, data, created_at) VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(dev)
    .bind(collection)
    .bind(uuid)
    .bind(counter)
    .bind(data)
    .bind(now())
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "DELETE FROM sync_states WHERE device_rowid = ? AND collection = ? AND (uuid != ? OR counter < ?)",
    )
    .bind(dev)
    .bind(collection)
    .bind(uuid)
    .bind(counter.saturating_sub(1))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

pub async fn state_delete_collection(db: &Db, dev: i64, collection: &str) -> Result<()> {
    let mut tx = db.begin().await?;
    sqlx::query("DELETE FROM sync_states WHERE device_rowid = ? AND collection = ?")
        .bind(dev)
        .bind(collection)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM folder_stats WHERE device_rowid = ? AND collection = ?")
        .bind(dev)
        .bind(collection)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

/// Latest state per collection for a device (used by Ping/GetItemEstimate when no key is given).
pub async fn state_latest(
    db: &Db,
    dev: i64,
    collection: &str,
) -> Result<Option<(String, i64, Vec<u8>)>> {
    let r = sqlx::query(
        "SELECT uuid, counter, data FROM sync_states WHERE device_rowid = ? AND collection = ? ORDER BY created_at DESC, counter DESC LIMIT 1",
    )
    .bind(dev)
    .bind(collection)
    .fetch_optional(db)
    .await?;
    Ok(r.map(|r| (r.get(0), r.get(1), r.get(2))))
}

pub async fn state_collections(db: &Db, dev: i64) -> Result<Vec<String>> {
    let rows = sqlx::query("SELECT DISTINCT collection FROM sync_states WHERE device_rowid = ?")
        .bind(dev)
        .fetch_all(db)
        .await?;
    Ok(rows.into_iter().map(|r| r.get(0)).collect())
}

// ------------------------------------------------------------------ folder / item maps

pub async fn folder_short_id(db: &Db, user: &str, backend_id: &str) -> Result<i64> {
    if let Some(r) =
        sqlx::query("SELECT short_id FROM folder_map WHERE username = ? AND backend_id = ?")
            .bind(user)
            .bind(backend_id)
            .fetch_optional(db)
            .await?
    {
        return Ok(r.get(0));
    }
    let r = sqlx::query(
        "INSERT INTO folder_map (username, backend_id, short_id)
         VALUES (?, ?, (SELECT COALESCE(MAX(short_id), 0) + 1 FROM folder_map WHERE username = ?))
         ON CONFLICT(username, backend_id) DO UPDATE SET short_id = folder_map.short_id
         RETURNING short_id",
    )
    .bind(user)
    .bind(backend_id)
    .bind(user)
    .fetch_one(db)
    .await?;
    Ok(r.get(0))
}

pub async fn folder_backend_id(db: &Db, user: &str, short_id: &str) -> Result<Option<String>> {
    let Ok(n) = short_id.parse::<i64>() else {
        return Ok(None);
    };
    let r = sqlx::query("SELECT backend_id FROM folder_map WHERE username = ? AND short_id = ?")
        .bind(user)
        .bind(n)
        .fetch_optional(db)
        .await?;
    Ok(r.map(|r| r.get(0)))
}

pub async fn folder_rename_backend(db: &Db, user: &str, old: &str, new: &str) -> Result<()> {
    // a stale mapping of a previously deleted folder with the new name must go
    sqlx::query("DELETE FROM folder_map WHERE username = ? AND backend_id = ?")
        .bind(user)
        .bind(new)
        .execute(db)
        .await?;
    sqlx::query("UPDATE folder_map SET backend_id = ? WHERE username = ? AND backend_id = ?")
        .bind(new)
        .bind(user)
        .bind(old)
        .execute(db)
        .await?;
    Ok(())
}

pub async fn item_short(db: &Db, user: &str, folder: &str, long_id: &str) -> Result<i64> {
    if let Some(r) = sqlx::query(
        "SELECT short_id FROM item_map WHERE username = ? AND folder = ? AND long_id = ?",
    )
    .bind(user)
    .bind(folder)
    .bind(long_id)
    .fetch_optional(db)
    .await?
    {
        return Ok(r.get(0));
    }
    let r = sqlx::query(
        "INSERT INTO item_map (username, folder, long_id, short_id)
         VALUES (?, ?, ?, (SELECT COALESCE(MAX(short_id), 0) + 1 FROM item_map WHERE username = ? AND folder = ?))
         ON CONFLICT(username, folder, long_id) DO UPDATE SET short_id = item_map.short_id
         RETURNING short_id",
    )
    .bind(user)
    .bind(folder)
    .bind(long_id)
    .bind(user)
    .bind(folder)
    .fetch_one(db)
    .await?;
    Ok(r.get(0))
}

pub async fn item_long(db: &Db, user: &str, folder: &str, short: i64) -> Result<Option<String>> {
    let r = sqlx::query(
        "SELECT long_id FROM item_map WHERE username = ? AND folder = ? AND short_id = ?",
    )
    .bind(user)
    .bind(folder)
    .bind(short)
    .fetch_optional(db)
    .await?;
    Ok(r.map(|r| r.get(0)))
}

// ------------------------------------------------------------------ folder stats

#[derive(Debug, Clone, FromRow, Serialize)]
pub struct FolderStat {
    pub collection: String,
    pub folder_name: String,
    pub folder_class: String,
    pub last_sync: i64,
    pub items_out: i64,
    pub items_in: i64,
    pub item_count: i64,
    pub last_status: i64,
    pub window_size: i64,
    pub loop_hits: i64,
}

#[allow(clippy::too_many_arguments)]
pub async fn folder_stat_update(
    db: &Db,
    dev: i64,
    collection: &str,
    name: &str,
    class: &str,
    out: i64,
    inn: i64,
    count: i64,
    status: i64,
    window: i64,
    loop_hit: bool,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO folder_stats (device_rowid, collection, folder_name, folder_class, last_sync, items_out, items_in, item_count, last_status, window_size, loop_hits)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT(device_rowid, collection) DO UPDATE SET
           folder_name = CASE WHEN excluded.folder_name = '' THEN folder_name ELSE excluded.folder_name END,
           folder_class = CASE WHEN excluded.folder_class = '' THEN folder_class ELSE excluded.folder_class END,
           last_sync = excluded.last_sync, items_out = items_out + excluded.items_out, items_in = items_in + excluded.items_in,
           item_count = excluded.item_count, last_status = excluded.last_status, window_size = excluded.window_size,
           loop_hits = loop_hits + excluded.loop_hits",
    )
    .bind(dev)
    .bind(collection)
    .bind(name)
    .bind(class)
    .bind(now())
    .bind(out)
    .bind(inn)
    .bind(count)
    .bind(status)
    .bind(window)
    .bind(loop_hit as i64)
    .execute(db)
    .await?;
    Ok(())
}

pub async fn folder_stats(db: &Db, dev: i64) -> Result<Vec<FolderStat>> {
    Ok(sqlx::query_as::<_, FolderStat>(
        "SELECT collection, folder_name, folder_class, last_sync, items_out, items_in, item_count, last_status, window_size, loop_hits
         FROM folder_stats WHERE device_rowid = ? ORDER BY folder_class, folder_name",
    )
    .bind(dev)
    .fetch_all(db)
    .await?)
}

// ------------------------------------------------------------------ audit

pub async fn audit(db: &Db, actor: &str, action: &str, target: &str, ip: &str, details: &str) {
    let clip = |s: &str| crate::util::truncate_bytes(s, 1000).to_string();
    let _ = sqlx::query(
        "INSERT INTO audit_log (ts, actor, action, target, ip, details) VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(now())
    .bind(clip(actor))
    .bind(action)
    .bind(clip(target))
    .bind(clip(ip))
    .bind(clip(details))
    .execute(db)
    .await;
}

#[derive(Debug, Clone, FromRow, Serialize)]
pub struct AuditEntry {
    pub id: i64,
    pub ts: i64,
    pub actor: String,
    pub action: String,
    pub target: String,
    pub ip: String,
    pub details: String,
}

pub async fn audit_list(db: &Db, limit: i64) -> Result<Vec<AuditEntry>> {
    Ok(
        sqlx::query_as::<_, AuditEntry>("SELECT * FROM audit_log ORDER BY id DESC LIMIT ?")
            .bind(limit)
            .fetch_all(db)
            .await?,
    )
}

pub async fn housekeeping(db: &Db, s: &Settings) -> Result<()> {
    let ts = now();
    sqlx::query("DELETE FROM admin_sessions WHERE expires_at < ?")
        .bind(ts)
        .execute(db)
        .await?;
    sqlx::query("DELETE FROM setup_token WHERE expires_at < ?")
        .bind(ts)
        .execute(db)
        .await?;
    sqlx::query("DELETE FROM stats_hourly WHERE hour < ?")
        .bind(ts - s.logging.stats_retention_days as i64 * 86400)
        .execute(db)
        .await?;
    sqlx::query("DELETE FROM audit_log WHERE ts < ?")
        .bind(ts - s.logging.audit_retention_days as i64 * 86400)
        .execute(db)
        .await?;
    let removed = devices_cleanup_inactive(db, s.panel.device_inactive_days).await?;
    if removed > 0 {
        tracing::info!(removed, "removed inactive devices");
    }
    // id maps of accounts that no longer have any device
    sqlx::query(
        "DELETE FROM item_map WHERE username NOT IN (SELECT DISTINCT username FROM devices)",
    )
    .execute(db)
    .await?;
    sqlx::query(
        "DELETE FROM folder_map WHERE username NOT IN (SELECT DISTINCT username FROM devices)",
    )
    .execute(db)
    .await?;
    // states of collections a device stopped syncing more than a year ago
    sqlx::query("DELETE FROM sync_states WHERE created_at < ?")
        .bind(ts - 400 * 86400)
        .execute(db)
        .await?;
    compact(db).await;
    Ok(())
}

/// Keep the database files small: checkpoint/truncate the WAL and give free pages back.
pub async fn compact(db: &Db) {
    let _ = sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
        .execute(db)
        .await;
    let mode: i64 = sqlx::query_scalar("PRAGMA auto_vacuum")
        .fetch_one(db)
        .await
        .unwrap_or(0);
    let free: i64 = sqlx::query_scalar("PRAGMA freelist_count")
        .fetch_one(db)
        .await
        .unwrap_or(0);
    let pages: i64 = sqlx::query_scalar("PRAGMA page_count")
        .fetch_one(db)
        .await
        .unwrap_or(1);
    if mode == 0 {
        // databases created by 0.1.0: switch to incremental vacuum once (one full VACUUM)
        tracing::info!("converting database to incremental auto-vacuum");
        if let Ok(mut c) = db.acquire().await {
            let _ = sqlx::query("PRAGMA auto_vacuum = INCREMENTAL")
                .execute(&mut *c)
                .await;
            let _ = sqlx::query("VACUUM").execute(&mut *c).await;
        }
    } else if free > 256 && free * 5 > pages {
        let _ = sqlx::query("PRAGMA incremental_vacuum").execute(db).await;
    }
    let _ = sqlx::query("PRAGMA optimize").execute(db).await;
    let _ = sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
        .execute(db)
        .await;
}
