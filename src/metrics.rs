//! In-memory metrics, live request registry and per-device ping tracking.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde::Serialize;
use tokio::sync::{broadcast, Notify};

use crate::db::Db;
use crate::util::now;

#[derive(Default)]
pub struct Counters {
    pub requests: AtomicU64,
    pub errors: AtomicU64,
    pub auth_failures: AtomicU64,
    pub bytes_in: AtomicU64,
    pub bytes_out: AtomicU64,
    pub items_out: AtomicU64,
    pub items_in: AtomicU64,
    pub mails_sent: AtomicU64,
    pub autodiscover: AtomicU64,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct CmdStat {
    pub count: u64,
    pub errors: u64,
    pub total_ms: u64,
    pub max_ms: u64,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Bucket {
    pub t: i64,
    pub requests: u64,
    pub errors: u64,
    pub auth_failures: u64,
    pub items_out: u64,
    pub items_in: u64,
    pub bytes_in: u64,
    pub bytes_out: u64,
    pub total_ms: u64,
    pub pings: u64,
    pub mails_sent: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ActiveRequest {
    pub id: u64,
    pub user: String,
    pub device_id: String,
    pub device_type: String,
    pub command: String,
    pub ip: String,
    pub started: i64,
    pub version: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Event {
    pub ts: i64,
    pub user: String,
    pub device_id: String,
    pub device_type: String,
    pub command: String,
    pub ip: String,
    pub http: u16,
    pub status: String,
    pub ms: u64,
    pub bytes_in: u64,
    pub bytes_out: u64,
    pub items_out: u64,
    pub items_in: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct PingInfo {
    pub user: String,
    pub device_id: String,
    pub device_type: String,
    pub started: i64,
    pub lifetime: u64,
    pub folders: usize,
    pub kind: &'static str,
}

struct PingSlot {
    info: PingInfo,
    cancel: Arc<Notify>,
    gen: u64,
}

pub struct Metrics {
    pub c: Counters,
    commands: Mutex<HashMap<String, CmdStat>>,
    minutes: Mutex<VecDeque<Bucket>>,
    hour_acc: Mutex<(i64, Bucket, HashMap<String, u64>)>,
    active: Mutex<HashMap<u64, ActiveRequest>>,
    next_id: AtomicU64,
    recent: Mutex<VecDeque<Event>>,
    pub events: broadcast::Sender<Event>,
    pings: Mutex<HashMap<String, PingSlot>>,
    ping_gen: AtomicU64,
    users_seen: Mutex<HashMap<String, i64>>,
}

impl Default for Metrics {
    fn default() -> Self {
        Self::new()
    }
}

impl Metrics {
    pub fn new() -> Self {
        let (tx, _) = broadcast::channel(512);
        Metrics {
            c: Counters::default(),
            commands: Mutex::new(HashMap::new()),
            minutes: Mutex::new(VecDeque::with_capacity(1441)),
            hour_acc: Mutex::new((now() / 3600 * 3600, Bucket::default(), HashMap::new())),
            active: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            recent: Mutex::new(VecDeque::with_capacity(501)),
            events: tx,
            pings: Mutex::new(HashMap::new()),
            ping_gen: AtomicU64::new(1),
            users_seen: Mutex::new(HashMap::new()),
        }
    }

    fn with_bucket(&self, f: impl FnOnce(&mut Bucket)) {
        let minute = now() / 60 * 60;
        let mut m = self.minutes.lock().unwrap();
        if m.back().map(|b| b.t) != Some(minute) {
            m.push_back(Bucket {
                t: minute,
                ..Default::default()
            });
            while m.len() > 1440 {
                m.pop_front();
            }
        }
        f(m.back_mut().unwrap());
    }

    pub fn begin(&self, r: ActiveRequest) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut r = r;
        r.id = id;
        if !r.user.is_empty() {
            self.users_seen
                .lock()
                .unwrap()
                .insert(r.user.clone(), now());
        }
        self.active.lock().unwrap().insert(id, r);
        id
    }

    pub fn end(&self, id: u64, ev: Event) {
        self.active.lock().unwrap().remove(&id);
        self.record(ev);
    }

    pub fn record(&self, ev: Event) {
        let failed = ev.http >= 500 || ev.status.starts_with("error");
        self.c.requests.fetch_add(1, Ordering::Relaxed);
        if failed {
            self.c.errors.fetch_add(1, Ordering::Relaxed);
        }
        self.c.bytes_in.fetch_add(ev.bytes_in, Ordering::Relaxed);
        self.c.bytes_out.fetch_add(ev.bytes_out, Ordering::Relaxed);
        self.c.items_out.fetch_add(ev.items_out, Ordering::Relaxed);
        self.c.items_in.fetch_add(ev.items_in, Ordering::Relaxed);
        {
            let mut cmds = self.commands.lock().unwrap();
            let s = cmds.entry(ev.command.clone()).or_default();
            s.count += 1;
            if failed {
                s.errors += 1;
            }
            // pings/hanging syncs would skew latency
            if ev.command != "Ping" {
                s.total_ms += ev.ms;
                s.max_ms = s.max_ms.max(ev.ms);
            }
        }
        let is_ping = ev.command == "Ping";
        self.with_bucket(|b| {
            b.requests += 1;
            if failed {
                b.errors += 1;
            }
            b.items_out += ev.items_out;
            b.items_in += ev.items_in;
            b.bytes_in += ev.bytes_in;
            b.bytes_out += ev.bytes_out;
            if is_ping {
                b.pings += 1;
            } else {
                b.total_ms += ev.ms;
            }
        });
        {
            let mut h = self.hour_acc.lock().unwrap();
            h.1.requests += 1;
            if failed {
                h.1.errors += 1;
            }
            h.1.bytes_in += ev.bytes_in;
            h.1.bytes_out += ev.bytes_out;
            h.1.items_out += ev.items_out;
            h.1.items_in += ev.items_in;
            if !is_ping {
                h.1.total_ms += ev.ms;
            }
            *h.2.entry(ev.command.clone()).or_default() += 1;
        }
        {
            let mut r = self.recent.lock().unwrap();
            r.push_back(ev.clone());
            while r.len() > 500 {
                r.pop_front();
            }
        }
        let _ = self.events.send(ev);
    }

    pub fn auth_failure(&self) {
        self.c.auth_failures.fetch_add(1, Ordering::Relaxed);
        self.with_bucket(|b| b.auth_failures += 1);
        self.hour_acc.lock().unwrap().1.auth_failures += 1;
    }

    pub fn mail_sent(&self) {
        self.c.mails_sent.fetch_add(1, Ordering::Relaxed);
        self.with_bucket(|b| b.mails_sent += 1);
        self.hour_acc.lock().unwrap().1.mails_sent += 1;
    }

    pub fn active(&self) -> Vec<ActiveRequest> {
        let mut v: Vec<_> = self.active.lock().unwrap().values().cloned().collect();
        v.sort_by_key(|a| a.started);
        v
    }

    pub fn recent(&self, n: usize) -> Vec<Event> {
        let r = self.recent.lock().unwrap();
        r.iter().rev().take(n).cloned().collect()
    }

    pub fn minutes(&self, n: usize) -> Vec<Bucket> {
        let m = self.minutes.lock().unwrap();
        let skip = m.len().saturating_sub(n);
        m.iter().skip(skip).cloned().collect()
    }

    pub fn commands(&self) -> HashMap<String, CmdStat> {
        self.commands.lock().unwrap().clone()
    }

    /// Drop per-user activity entries older than a day (bounded memory).
    pub fn prune(&self) {
        let cutoff = now() - 86400;
        self.users_seen.lock().unwrap().retain(|_, t| *t >= cutoff);
    }

    pub fn users_active(&self, window_secs: i64) -> usize {
        let cutoff = now() - window_secs;
        self.users_seen
            .lock()
            .unwrap()
            .values()
            .filter(|t| **t >= cutoff)
            .count()
    }

    // ---------------------------------------------------------------- pings

    /// Register a hanging request for a device. Any previous hanging request of the same
    /// device is cancelled (the device opened a new connection).
    pub fn ping_start(&self, key: &str, info: PingInfo) -> (Arc<Notify>, u64) {
        let gen = self.ping_gen.fetch_add(1, Ordering::Relaxed);
        let cancel = Arc::new(Notify::new());
        let mut p = self.pings.lock().unwrap();
        if let Some(old) = p.insert(
            key.to_string(),
            PingSlot {
                info,
                cancel: cancel.clone(),
                gen,
            },
        ) {
            old.cancel.notify_one();
        }
        (cancel, gen)
    }

    pub fn ping_end(&self, key: &str, gen: u64) {
        let mut p = self.pings.lock().unwrap();
        if p.get(key).map(|s| s.gen) == Some(gen) {
            p.remove(key);
        }
    }

    /// A new request from a device interrupts its hanging Ping/Sync.
    pub fn ping_interrupt(&self, key: &str) {
        if let Some(s) = self.pings.lock().unwrap().remove(key) {
            s.cancel.notify_one();
        }
    }

    pub fn pings(&self) -> Vec<PingInfo> {
        self.pings
            .lock()
            .unwrap()
            .values()
            .map(|s| s.info.clone())
            .collect()
    }

    pub fn ping_count(&self) -> usize {
        self.pings.lock().unwrap().len()
    }

    // ---------------------------------------------------------------- persistence

    /// Flush the current hour accumulator into SQLite (called periodically).
    pub async fn flush_hour(&self, db: &Db) {
        let (hour, b, cmds) = {
            let mut h = self.hour_acc.lock().unwrap();
            let cur_hour = now() / 3600 * 3600;
            let snapshot = (h.0, std::mem::take(&mut h.1), std::mem::take(&mut h.2));
            h.0 = cur_hour;
            snapshot
        };
        if b.requests == 0 && b.auth_failures == 0 && b.mails_sent == 0 {
            return;
        }
        // merge command json
        let existing: Option<String> =
            sqlx::query_scalar("SELECT commands FROM stats_hourly WHERE hour = ?")
                .bind(hour)
                .fetch_optional(db)
                .await
                .ok()
                .flatten();
        let mut merged: HashMap<String, u64> = existing
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        for (k, v) in cmds {
            *merged.entry(k).or_default() += v;
        }
        let _ = sqlx::query(
            "INSERT INTO stats_hourly (hour, requests, errors, auth_failures, bytes_in, bytes_out, items_out, items_in, mails_sent, total_ms, commands)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(hour) DO UPDATE SET requests = requests + excluded.requests, errors = errors + excluded.errors,
               auth_failures = auth_failures + excluded.auth_failures, bytes_in = bytes_in + excluded.bytes_in,
               bytes_out = bytes_out + excluded.bytes_out, items_out = items_out + excluded.items_out,
               items_in = items_in + excluded.items_in, mails_sent = mails_sent + excluded.mails_sent,
               total_ms = total_ms + excluded.total_ms, commands = excluded.commands",
        )
        .bind(hour)
        .bind(b.requests as i64)
        .bind(b.errors as i64)
        .bind(b.auth_failures as i64)
        .bind(b.bytes_in as i64)
        .bind(b.bytes_out as i64)
        .bind(b.items_out as i64)
        .bind(b.items_in as i64)
        .bind(b.mails_sent as i64)
        .bind(b.total_ms as i64)
        .bind(serde_json::to_string(&merged).unwrap_or_default())
        .execute(db)
        .await;
    }
}

/// Simple sliding-window failure counter + lockout (per IP and per user).
pub struct AuthGuard {
    fails: Mutex<HashMap<String, VecDeque<i64>>>,
    locked: Mutex<HashMap<String, i64>>,
    ok_cache: Mutex<HashMap<[u8; 32], i64>>,
}

impl Default for AuthGuard {
    fn default() -> Self {
        AuthGuard {
            fails: Mutex::new(HashMap::new()),
            locked: Mutex::new(HashMap::new()),
            ok_cache: Mutex::new(HashMap::new()),
        }
    }
}

impl AuthGuard {
    pub fn locked_until(&self, key: &str) -> Option<i64> {
        let mut l = self.locked.lock().unwrap();
        match l.get(key) {
            Some(t) if *t > now() => Some(*t),
            Some(_) => {
                l.remove(key);
                None
            }
            None => None,
        }
    }

    /// Record a failure; returns true if the key just became locked.
    pub fn fail(&self, key: &str, max: u32, window: u64, lockout: u64) -> bool {
        let t = now();
        let mut f = self.fails.lock().unwrap();
        let q = f.entry(key.to_string()).or_default();
        q.push_back(t);
        while q.front().map(|x| *x < t - window as i64).unwrap_or(false) {
            q.pop_front();
        }
        if max > 0 && q.len() as u32 >= max {
            q.clear();
            self.locked
                .lock()
                .unwrap()
                .insert(key.to_string(), t + lockout as i64);
            return true;
        }
        false
    }

    pub fn success(&self, key: &str) {
        self.fails.lock().unwrap().remove(key);
    }

    pub fn cache_ok(&self, k: [u8; 32], ttl: u64) {
        if ttl > 0 {
            self.ok_cache.lock().unwrap().insert(k, now() + ttl as i64);
        }
    }

    pub fn is_cached(&self, k: &[u8; 32]) -> bool {
        self.ok_cache
            .lock()
            .unwrap()
            .get(k)
            .map(|t| *t > now())
            .unwrap_or(false)
    }

    pub fn clear_cache(&self) {
        self.ok_cache.lock().unwrap().clear();
    }

    pub fn lockouts(&self) -> Vec<(String, i64)> {
        let t = now();
        self.locked
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, v)| **v > t)
            .map(|(k, v)| (k.clone(), *v))
            .collect()
    }

    pub fn unlock(&self, key: &str) {
        self.locked.lock().unwrap().remove(key);
        self.fails.lock().unwrap().remove(key);
    }

    pub fn housekeeping(&self) {
        let t = now();
        self.locked.lock().unwrap().retain(|_, v| *v > t);
        self.ok_cache.lock().unwrap().retain(|_, v| *v > t);
        self.fails
            .lock()
            .unwrap()
            .retain(|_, q| q.back().map(|x| *x > t - 86400).unwrap_or(false));
    }
}
