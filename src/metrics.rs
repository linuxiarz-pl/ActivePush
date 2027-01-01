//! In-memory metrics, live request registry and per-device ping tracking.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde::Serialize;
use tokio::sync::{broadcast, Mutex as AsyncMutex, Notify};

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
    /// How changes are detected right now: "notify", "idle", "poll" or a mix ("idle+poll").
    pub method: String,
}

struct PingSlot {
    info: PingInfo,
    cancel: Arc<Notify>,
    gen: u64,
}

/// Totals of one hour and request counts per command.
type HourAcc = (Bucket, HashMap<String, u64>);

pub struct Metrics {
    pub c: Counters,
    commands: Mutex<HashMap<String, CmdStat>>,
    minutes: Mutex<VecDeque<Bucket>>,
    hour_acc: Mutex<HashMap<i64, HourAcc>>,
    flush_lock: AsyncMutex<()>,
    active: Mutex<HashMap<u64, ActiveRequest>>,
    next_id: AtomicU64,
    recent: Mutex<VecDeque<Event>>,
    pub events: broadcast::Sender<Event>,
    pings: Mutex<HashMap<String, PingSlot>>,
    ping_gen: AtomicU64,
    users_seen: Mutex<HashMap<String, i64>>,
    /// Pings/hanging Syncs whose connection was closed before the server answered:
    /// (timestamp, seconds held, requested heartbeat).
    aborted_pings: Mutex<VecDeque<(i64, u64, u64)>>,
}

/// Summary of Pings cut off before their heartbeat (usually a reverse proxy timeout).
#[derive(Debug, Clone, Default, Serialize)]
pub struct AbortedPings {
    pub last_hour: usize,
    /// Median time a cut-off Ping was held (seconds).
    pub typical_secs: u64,
    pub typical_heartbeat: u64,
    pub last_ts: i64,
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
            hour_acc: Mutex::new(HashMap::new()),
            flush_lock: AsyncMutex::new(()),
            active: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            recent: Mutex::new(VecDeque::with_capacity(501)),
            events: tx,
            pings: Mutex::new(HashMap::new()),
            ping_gen: AtomicU64::new(1),
            users_seen: Mutex::new(HashMap::new()),
            aborted_pings: Mutex::new(VecDeque::new()),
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
            let hour = now() / 3600 * 3600;
            let mut h = self.hour_acc.lock().unwrap();
            let (b, cmds) = h.entry(hour).or_default();
            b.requests += 1;
            if failed {
                b.errors += 1;
            }
            b.bytes_in += ev.bytes_in;
            b.bytes_out += ev.bytes_out;
            b.items_out += ev.items_out;
            b.items_in += ev.items_in;
            if !is_ping {
                b.total_ms += ev.ms;
            }
            *cmds.entry(ev.command.clone()).or_default() += 1;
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
        let hour = now() / 3600 * 3600;
        self.hour_acc
            .lock()
            .unwrap()
            .entry(hour)
            .or_default()
            .0
            .auth_failures += 1;
    }

    pub fn mail_sent(&self) {
        self.c.mails_sent.fetch_add(1, Ordering::Relaxed);
        self.with_bucket(|b| b.mails_sent += 1);
        let hour = now() / 3600 * 3600;
        self.hour_acc
            .lock()
            .unwrap()
            .entry(hour)
            .or_default()
            .0
            .mails_sent += 1;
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

    pub fn ping_aborted(&self, held_secs: u64, heartbeat: u64) {
        let mut a = self.aborted_pings.lock().unwrap();
        a.push_back((now(), held_secs, heartbeat));
        while a.len() > 200 {
            a.pop_front();
        }
    }

    pub fn aborted_pings(&self) -> AbortedPings {
        let cutoff = now() - 3600;
        let a = self.aborted_pings.lock().unwrap();
        let recent: Vec<_> = a.iter().filter(|x| x.0 >= cutoff).collect();
        if recent.is_empty() {
            return AbortedPings::default();
        }
        let mut held: Vec<u64> = recent.iter().map(|x| x.1).collect();
        held.sort_unstable();
        let mut hb: Vec<u64> = recent.iter().map(|x| x.2).collect();
        hb.sort_unstable();
        AbortedPings {
            last_hour: recent.len(),
            typical_secs: held[held.len() / 2],
            typical_heartbeat: hb[hb.len() / 2],
            last_ts: recent.iter().map(|x| x.0).max().unwrap_or(0),
        }
    }

    pub fn ping_set_method(&self, key: &str, gen: u64, method: &str) {
        if let Some(slot) = self.pings.lock().unwrap().get_mut(key) {
            if slot.gen == gen && slot.info.method != method {
                slot.info.method = method.to_string();
            }
        }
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

    /// End the hanging requests of every user the predicate selects.
    pub fn ping_interrupt_users(&self, pick: impl Fn(&str) -> bool) -> usize {
        let mut p = self.pings.lock().unwrap();
        let before = p.len();
        p.retain(|_, s| {
            let hit = pick(&s.info.user);
            if hit {
                s.cancel.notify_one();
            }
            !hit
        });
        before - p.len()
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

    /// Flush accumulated hourly metrics into SQLite. Failed writes are merged back
    /// into memory so a transient database error does not lose statistics.
    pub async fn flush_hour(&self, db: &Db) {
        let _flush = self.flush_lock.lock().await;
        let sql_i64 = |v: u64| v.min(i64::MAX as u64) as i64;
        let snapshots = {
            let mut h = self.hour_acc.lock().unwrap();
            std::mem::take(&mut *h)
        };
        for (hour, (b, cmds)) in snapshots {
            if b.requests == 0 && b.auth_failures == 0 && b.mails_sent == 0 {
                continue;
            }
            let result: std::result::Result<(), sqlx::Error> = async {
                let existing: Option<String> =
                    sqlx::query_scalar("SELECT commands FROM stats_hourly WHERE hour = ?")
                        .bind(hour)
                        .fetch_optional(db)
                        .await?;
                let mut merged: HashMap<String, u64> = existing
                    .and_then(|s| serde_json::from_str(&s).ok())
                    .unwrap_or_default();
                for (k, v) in &cmds {
                    let e = merged.entry(k.clone()).or_default();
                    *e = e.saturating_add(*v);
                }
                sqlx::query(
                    "INSERT INTO stats_hourly (hour, requests, errors, auth_failures, bytes_in, bytes_out, items_out, items_in, mails_sent, total_ms, commands)
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                     ON CONFLICT(hour) DO UPDATE SET requests = requests + excluded.requests, errors = errors + excluded.errors,
                       auth_failures = auth_failures + excluded.auth_failures, bytes_in = bytes_in + excluded.bytes_in,
                       bytes_out = bytes_out + excluded.bytes_out, items_out = items_out + excluded.items_out,
                       items_in = items_in + excluded.items_in, mails_sent = mails_sent + excluded.mails_sent,
                       total_ms = total_ms + excluded.total_ms, commands = excluded.commands",
                )
                .bind(hour)
                .bind(sql_i64(b.requests))
                .bind(sql_i64(b.errors))
                .bind(sql_i64(b.auth_failures))
                .bind(sql_i64(b.bytes_in))
                .bind(sql_i64(b.bytes_out))
                .bind(sql_i64(b.items_out))
                .bind(sql_i64(b.items_in))
                .bind(sql_i64(b.mails_sent))
                .bind(sql_i64(b.total_ms))
                .bind(serde_json::to_string(&merged).unwrap_or_default())
                .execute(db)
                .await?;
                Ok(())
            }
            .await;

            if let Err(e) = result {
                tracing::warn!(hour, "could not persist hourly metrics: {e}");
                let mut h = self.hour_acc.lock().unwrap();
                let (dst, dst_cmds) = h.entry(hour).or_default();
                dst.requests = dst.requests.saturating_add(b.requests);
                dst.errors = dst.errors.saturating_add(b.errors);
                dst.auth_failures = dst.auth_failures.saturating_add(b.auth_failures);
                dst.items_out = dst.items_out.saturating_add(b.items_out);
                dst.items_in = dst.items_in.saturating_add(b.items_in);
                dst.bytes_in = dst.bytes_in.saturating_add(b.bytes_in);
                dst.bytes_out = dst.bytes_out.saturating_add(b.bytes_out);
                dst.total_ms = dst.total_ms.saturating_add(b.total_ms);
                dst.pings = dst.pings.saturating_add(b.pings);
                dst.mails_sent = dst.mails_sent.saturating_add(b.mails_sent);
                for (k, v) in cmds {
                    let e = dst_cmds.entry(k).or_default();
                    *e = e.saturating_add(v);
                }
            }
        }
    }
}

/// A login failure counter a request is checked against: lockout after `max` failures within
/// `window` seconds.
#[derive(Debug, Clone)]
pub struct Limit {
    pub key: String,
    pub max: u32,
    pub window: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Reserve {
    Granted,
    /// Locked until this timestamp.
    Locked(i64),
    /// Enough attempts are being verified right now to use up the limit; try again shortly.
    Busy,
}

#[derive(Default)]
struct GuardState {
    fails: HashMap<String, VecDeque<i64>>,
    locked: HashMap<String, i64>,
    /// Attempts whose password is being verified. They count towards the limit, otherwise
    /// any number of parallel guesses passes before the first failure is recorded.
    inflight: HashMap<String, u32>,
}

/// Sliding-window failure counter + lockout, and the cache of verified credentials.
#[derive(Default)]
pub struct AuthGuard {
    state: Mutex<GuardState>,
    /// credential HMAC -> (valid until, login)
    ok_cache: Mutex<HashMap<[u8; 32], (i64, String)>>,
    /// `login|network` pairs that logged in successfully -> last time
    known: Mutex<HashMap<String, i64>>,
}

fn window_cutoff(t: i64, window: u64) -> i64 {
    t.saturating_sub(window.min(i64::MAX as u64) as i64)
}

impl AuthGuard {
    pub fn locked_until(&self, key: &str) -> Option<i64> {
        let g = self.state.lock().unwrap();
        g.locked.get(key).copied().filter(|t| *t > now())
    }

    /// Atomically check every limit and reserve one attempt in each. A granted reservation
    /// must be given back with [`AuthGuard::release`] once the outcome is recorded.
    pub fn try_reserve(&self, limits: &[Limit]) -> Reserve {
        let t = now();
        let mut g = self.state.lock().unwrap();
        if let Some(until) = limits
            .iter()
            .filter_map(|l| g.locked.get(&l.key).copied())
            .filter(|u| *u > t)
            .max()
        {
            return Reserve::Locked(until);
        }
        for l in limits.iter().filter(|l| l.max > 0) {
            let cutoff = window_cutoff(t, l.window);
            let failed = g
                .fails
                .get(&l.key)
                .map(|q| q.iter().filter(|x| **x >= cutoff).count())
                .unwrap_or(0);
            let running = g.inflight.get(&l.key).copied().unwrap_or(0) as usize;
            // at least one attempt may always run (the limit may have been lowered)
            if running > 0 && failed + running >= l.max as usize {
                return Reserve::Busy;
            }
        }
        for l in limits {
            *g.inflight.entry(l.key.clone()).or_default() += 1;
        }
        Reserve::Granted
    }

    pub fn release(&self, limits: &[Limit]) {
        let mut g = self.state.lock().unwrap();
        for l in limits {
            if let Some(n) = g.inflight.get_mut(&l.key) {
                *n = n.saturating_sub(1);
                if *n == 0 {
                    g.inflight.remove(&l.key);
                }
            }
        }
    }

    /// Record a failure; returns true if the key just became locked.
    pub fn fail(&self, key: &str, max: u32, window: u64, lockout: u64) -> bool {
        let t = now();
        let cutoff = window_cutoff(t, window);
        let mut g = self.state.lock().unwrap();
        let q = g.fails.entry(key.to_string()).or_default();
        q.push_back(t);
        while q.front().is_some_and(|x| *x < cutoff) {
            q.pop_front();
        }
        if max > 0 && q.len() >= max as usize {
            q.clear();
            let lockout = lockout.min(i64::MAX as u64) as i64;
            g.locked.insert(key.to_string(), t.saturating_add(lockout));
            return true;
        }
        false
    }

    pub fn success(&self, key: &str) {
        self.state.lock().unwrap().fails.remove(key);
    }

    pub fn cache_ok(&self, k: [u8; 32], login: &str, ttl: u64) {
        if ttl > 0 {
            let until = now().saturating_add(ttl.min(i64::MAX as u64) as i64);
            self.ok_cache
                .lock()
                .unwrap()
                .insert(k, (until, login.to_string()));
        }
    }

    pub fn is_cached(&self, k: &[u8; 32]) -> bool {
        self.ok_cache
            .lock()
            .unwrap()
            .get(k)
            .map(|(t, _)| *t > now())
            .unwrap_or(false)
    }

    /// Forget one verified credential (the backend refused it later).
    pub fn uncache(&self, k: &[u8; 32]) {
        self.ok_cache.lock().unwrap().remove(k);
    }

    /// Forget all verified credentials of a login; its devices have to log in to IMAP again.
    pub fn uncache_login(&self, login: &str) -> usize {
        let mut c = self.ok_cache.lock().unwrap();
        let before = c.len();
        c.retain(|_, (_, l)| !l.eq_ignore_ascii_case(login));
        before - c.len()
    }

    pub fn clear_cache(&self) {
        self.ok_cache.lock().unwrap().clear();
    }

    pub fn remember(&self, login: &str, net: &str) {
        self.known
            .lock()
            .unwrap()
            .insert(format!("{login}|{net}"), now());
    }

    pub fn is_known(&self, login: &str, net: &str) -> bool {
        self.known
            .lock()
            .unwrap()
            .contains_key(&format!("{login}|{net}"))
    }

    pub fn lockouts(&self) -> Vec<(String, i64)> {
        let t = now();
        let g = self.state.lock().unwrap();
        g.locked
            .iter()
            .filter(|(_, v)| **v > t)
            .map(|(k, v)| (k.clone(), *v))
            .collect()
    }

    pub fn unlock(&self, key: &str) {
        let mut g = self.state.lock().unwrap();
        g.locked.remove(key);
        g.fails.remove(key);
    }

    pub fn housekeeping(&self) {
        let t = now();
        {
            let mut g = self.state.lock().unwrap();
            g.locked.retain(|_, v| *v > t);
            g.fails
                .retain(|_, q| q.back().map(|x| *x > t - 86400).unwrap_or(false));
        }
        self.ok_cache.lock().unwrap().retain(|_, (v, _)| *v > t);
        self.known
            .lock()
            .unwrap()
            .retain(|_, v| *v > t - 30 * 86400);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limit(max: u32) -> Vec<Limit> {
        vec![Limit {
            key: "k".into(),
            max,
            window: 600,
        }]
    }

    #[test]
    fn parallel_attempts_count_towards_the_limit() {
        let g = AuthGuard::default();
        let l = limit(3);
        for _ in 0..3 {
            assert_eq!(g.try_reserve(&l), Reserve::Granted);
        }
        assert_eq!(g.try_reserve(&l), Reserve::Busy);
        // a successful attempt makes room, failed ones do not
        g.release(&l);
        assert_eq!(g.try_reserve(&l), Reserve::Granted);
        for _ in 0..2 {
            assert!(!g.fail("k", 3, 600, 900));
            g.release(&l);
        }
        assert_eq!(g.try_reserve(&l), Reserve::Busy);
        assert!(g.fail("k", 3, 600, 900));
        g.release(&l);
        assert!(matches!(g.try_reserve(&l), Reserve::Locked(_)));
        g.unlock("k");
        assert_eq!(g.try_reserve(&l), Reserve::Granted);
    }

    #[test]
    fn credentials_are_forgotten_per_login() {
        let g = AuthGuard::default();
        g.cache_ok([1; 32], "jan@x.pl", 300);
        g.cache_ok([2; 32], "ewa@x.pl", 300);
        assert_eq!(g.uncache_login("Jan@x.pl"), 1);
        assert!(!g.is_cached(&[1; 32]) && g.is_cached(&[2; 32]));
    }
}
