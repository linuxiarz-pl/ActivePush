//! Instant push for mail folders: one shared watcher per user that keeps IMAP NOTIFY
//! (RFC 5465) or IDLE (RFC 2177) connections open while at least one device of the user
//! has a hanging Ping/Sync, and wakes those requests as soon as the server reports a change.
//!
//! The watcher only produces *hints*. Every hint is verified by the Ping loop with the usual
//! STATUS signature check, so a chatty or broken server cannot cause false notifications,
//! and polling stays in place for folders that are not covered (or while a watcher
//! connection is reconnecting).

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use tokio::sync::{broadcast, Notify};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

use crate::app::App;
use crate::backend::imap::{IdleEvent, ImapConn};
use crate::backend::PoolKey;
use crate::config::PushMode;

/// How long a watcher stays connected after the last Ping of the user ended. Devices start
/// the next Ping within seconds, so short gaps must not tear connections down.
const LINGER: Duration = Duration::from_secs(90);
const BACKOFF_MIN: Duration = Duration::from_secs(2);
const BACKOFF_MAX: Duration = Duration::from_secs(300);

#[derive(Debug, Clone)]
pub enum Hint {
    /// This mailbox (raw IMAP name) probably changed.
    Mailbox(Arc<str>),
    /// Something may have changed anywhere (missed hints, reconnect).
    All,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Notify,
    Idle,
}

impl Method {
    pub fn as_str(self) -> &'static str {
        match self {
            Method::Notify => "notify",
            Method::Idle => "idle",
        }
    }
}

struct Creds {
    login: String,
    password: Zeroizing<String>,
}

struct UserWatch {
    key: PoolKey,
    creds: Mutex<Creds>,
    /// subscription id -> mailboxes the Ping watches (in device order)
    subs: Mutex<HashMap<u64, Vec<String>>>,
    next_sub: AtomicU64,
    tx: broadcast::Sender<Hint>,
    /// mailbox -> method, for mailboxes with a live NOTIFY/IDLE connection
    covered: Mutex<HashMap<String, Method>>,
    replan: Notify,
}

impl UserWatch {
    fn covered_set(&self, mailboxes: &[String], m: Method) {
        let mut c = self.covered.lock().unwrap();
        for mb in mailboxes {
            c.insert(mb.clone(), m);
        }
    }
    fn uncover(&self, mailboxes: &[String]) {
        let mut c = self.covered.lock().unwrap();
        for mb in mailboxes {
            c.remove(mb);
        }
    }
    fn hint(&self, h: Hint) {
        let _ = self.tx.send(h);
    }
    /// Union of all subscribed mailboxes: INBOX first, then by how many Pings watch them,
    /// then in the order devices listed them.
    fn wanted(&self) -> Vec<String> {
        let subs = self.subs.lock().unwrap();
        let mut count: HashMap<&str, (usize, usize)> = HashMap::new();
        let mut order = 0usize;
        for list in subs.values() {
            for mb in list {
                let e = count.entry(mb.as_str()).or_insert_with(|| {
                    order += 1;
                    (0, order)
                });
                e.0 += 1;
            }
        }
        let mut v: Vec<(&str, (usize, usize))> = count.into_iter().collect();
        v.sort_by(|a, b| {
            let ai = a.0.eq_ignore_ascii_case("INBOX");
            let bi = b.0.eq_ignore_ascii_case("INBOX");
            bi.cmp(&ai)
                .then(b.1 .0.cmp(&a.1 .0))
                .then(a.1 .1.cmp(&b.1 .1))
                .then(a.0.cmp(b.0))
        });
        v.into_iter().map(|(m, _)| m.to_string()).collect()
    }
}

/// A Ping's handle on the user's watcher. Dropping it unsubscribes.
pub struct Subscription {
    watch: Arc<UserWatch>,
    id: u64,
    rx: broadcast::Receiver<Hint>,
}

impl Subscription {
    /// Next hint. Never returns if the watcher is gone (polling continues).
    pub async fn recv(&mut self) -> Hint {
        loop {
            match self.rx.recv().await {
                Ok(h) => return h,
                Err(broadcast::error::RecvError::Lagged(_)) => return Hint::All,
                Err(broadcast::error::RecvError::Closed) => std::future::pending::<()>().await,
            }
        }
    }

    /// Method watching this mailbox right now, if any.
    pub fn covered(&self, mailbox: &str) -> Option<Method> {
        self.watch.covered.lock().unwrap().get(mailbox).copied()
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.watch.subs.lock().unwrap().remove(&self.id);
        self.watch.replan.notify_one();
    }
}

#[derive(Default)]
pub struct PushHub {
    users: Mutex<HashMap<PoolKey, Arc<UserWatch>>>,
    /// Does the IMAP server offer NOTIFY? (settings revision, answer)
    notify_cap: Mutex<Option<(i64, bool)>>,
    /// Number of open watcher connections (for the panel/metrics).
    pub connections: AtomicU64,
}

impl PushHub {
    pub fn watchers(&self) -> usize {
        self.users.lock().unwrap().len()
    }

    /// Subscribe a hanging Ping to change hints for `mailboxes` (raw IMAP names).
    /// Returns None when push is disabled in the settings.
    pub fn subscribe(
        app: &Arc<App>,
        key: PoolKey,
        login: &str,
        password: &str,
        mailboxes: Vec<String>,
    ) -> Option<Subscription> {
        let s = app.settings();
        if s.ping.push_mode == PushMode::Poll
            || s.ping.push_connections == 0
            || mailboxes.is_empty()
        {
            return None;
        }
        let hub = &app.push;
        let mut users = hub.users.lock().unwrap();
        let (watch, spawn) = match users.get(&key) {
            Some(w) => (w.clone(), false),
            None => {
                let (tx, _) = broadcast::channel(256);
                let w = Arc::new(UserWatch {
                    key,
                    creds: Mutex::new(Creds {
                        login: login.to_string(),
                        password: Zeroizing::new(password.to_string()),
                    }),
                    subs: Mutex::new(HashMap::new()),
                    next_sub: AtomicU64::new(1),
                    tx,
                    covered: Mutex::new(HashMap::new()),
                    replan: Notify::new(),
                });
                users.insert(key, w.clone());
                (w, true)
            }
        };
        let id = watch.next_sub.fetch_add(1, Ordering::Relaxed);
        let rx = watch.tx.subscribe();
        watch.subs.lock().unwrap().insert(id, mailboxes);
        drop(users);
        watch.replan.notify_one();
        if spawn {
            let app2 = Arc::downgrade(app);
            let w = watch.clone();
            tokio::spawn(async move { run_user(app2, w).await });
        }
        Some(Subscription { watch, id, rx })
    }

    /// Stop all watchers (settings changed: endpoints or credentials may differ).
    pub fn reset(&self) {
        *self.notify_cap.lock().unwrap() = None;
        for w in self.users.lock().unwrap().values() {
            w.replan.notify_one();
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Assignment {
    Notify(Vec<String>),
    Idle(String),
}

impl Assignment {
    fn mailboxes(&self) -> Vec<String> {
        match self {
            Assignment::Notify(v) => v.clone(),
            Assignment::Idle(m) => vec![m.clone()],
        }
    }
}

/// Per-user supervisor: plans which connections are needed and keeps them running.
async fn run_user(app: Weak<App>, watch: Arc<UserWatch>) {
    let mut running: HashMap<Assignment, CancellationToken> = HashMap::new();
    let mut idle_since: Option<tokio::time::Instant> = None;
    let mut rev = -1i64;
    loop {
        let Some(app_s) = app.upgrade() else { break };
        if app_s.shutdown.is_cancelled() {
            break;
        }
        let s = app_s.settings();
        let cur_rev = app_s.settings_rev.load(Ordering::SeqCst);
        if cur_rev != rev {
            // settings changed: restart every connection with the new endpoint/limits
            for (_, t) in running.drain() {
                t.cancel();
            }
            rev = cur_rev;
        }
        let wanted = watch.wanted();
        let mut lingering = false;
        if wanted.is_empty() {
            let since = *idle_since.get_or_insert_with(tokio::time::Instant::now);
            if since.elapsed() >= LINGER {
                // remove only if still unused, under the hub lock (no race with subscribe)
                let mut users = app_s.push.users.lock().unwrap();
                if watch.subs.lock().unwrap().is_empty() {
                    users.remove(&watch.key);
                    break;
                }
                continue;
            }
            // keep the current connections for the next Ping of this user
            lingering = true;
        } else {
            idle_since = None;
        }

        let mut plan: HashSet<Assignment> = HashSet::new();
        let disabled = s.ping.push_mode == PushMode::Poll || s.ping.push_connections == 0;
        if !disabled && !wanted.is_empty() {
            let use_notify = match s.ping.push_mode {
                PushMode::Idle | PushMode::Poll => false,
                PushMode::Auto | PushMode::Notify => {
                    server_has_notify(&app_s, &watch, cur_rev).await
                }
            };
            if use_notify {
                let mut mbs = wanted.clone();
                mbs.truncate(s.ping.max_folders.max(1));
                mbs.sort();
                plan.insert(Assignment::Notify(mbs));
            } else {
                for m in wanted.iter().take(s.ping.push_connections) {
                    plan.insert(Assignment::Idle(m.clone()));
                }
            }
        }
        if lingering {
            plan = running.keys().cloned().collect();
        }
        running.retain(|a, t| {
            if plan.contains(a) && !t.is_cancelled() {
                true
            } else {
                t.cancel();
                false
            }
        });
        for a in plan {
            if running.contains_key(&a) {
                continue;
            }
            let token = app_s.shutdown.child_token();
            running.insert(a.clone(), token.clone());
            let w = watch.clone();
            let app_w = Arc::downgrade(&app_s);
            tokio::spawn(async move { run_conn(app_w, w, a, token).await });
        }
        let shutdown = app_s.shutdown.clone();
        drop(app_s);
        tokio::select! {
            _ = watch.replan.notified() => {
                // let a burst of subscribe/unsubscribe settle
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            _ = tokio::time::sleep(if wanted.is_empty() { Duration::from_secs(5) } else { Duration::from_secs(30) }) => {}
            _ = shutdown.cancelled() => break,
        }
    }
    for (_, t) in running.drain() {
        t.cancel();
    }
    watch.covered.lock().unwrap().clear();
}

async fn login(app: &App, watch: &UserWatch) -> Result<ImapConn> {
    let s = app.settings();
    let mut c = ImapConn::connect(&s.imap).await?;
    let (user, pass) = {
        let cr = watch.creds.lock().unwrap();
        (cr.login.clone(), Zeroizing::new(cr.password.to_string()))
    };
    if !c.login(&user, &pass).await? {
        c.logout().await;
        bail!("IMAP authentication failed");
    }
    Ok(c)
}

async fn server_has_notify(app: &App, watch: &UserWatch, rev: i64) -> bool {
    if let Some((r, v)) = *app.push.notify_cap.lock().unwrap() {
        if r == rev {
            return v;
        }
    }
    match login(app, watch).await {
        Ok(mut c) => {
            let v = c.has_cap("NOTIFY");
            c.logout().await;
            tracing::info!(notify = v, "IMAP push: server NOTIFY support detected");
            *app.push.notify_cap.lock().unwrap() = Some((rev, v));
            v
        }
        Err(e) => {
            tracing::debug!("IMAP push: capability probe failed: {e:#}");
            false
        }
    }
}

/// Keep one NOTIFY or IDLE connection alive until cancelled, reconnecting with backoff.
async fn run_conn(app: Weak<App>, watch: Arc<UserWatch>, a: Assignment, cancel: CancellationToken) {
    let mut backoff = BACKOFF_MIN;
    let mut attempt = 0u32;
    let mailboxes = a.mailboxes();
    loop {
        if cancel.is_cancelled() {
            break;
        }
        let Some(app_s) = app.upgrade() else { break };
        let res = session(&app_s, &watch, &a, &cancel, attempt > 0).await;
        drop(app_s);
        watch.uncover(&mailboxes);
        match res {
            Ok(()) => break,
            Err(e) => {
                let msg = format!("{e:#}");
                let user = watch.creds.lock().unwrap().login.clone();
                if attempt == 0 {
                    tracing::info!(user = %user, "IMAP push connection failed, polling meanwhile: {msg}");
                } else {
                    tracing::debug!(user = %user, attempt, "IMAP push reconnect failed: {msg}");
                }
                if msg.contains("authentication failed") {
                    backoff = BACKOFF_MAX;
                }
                // changes during the gap are caught by polling; hint so Pings re-check now
                watch.hint(Hint::All);
                tokio::select! {
                    _ = tokio::time::sleep(backoff) => {}
                    _ = cancel.cancelled() => break,
                }
                backoff = (backoff * 2).min(BACKOFF_MAX);
                attempt += 1;
            }
        }
    }
    watch.uncover(&mailboxes);
}

async fn session(
    app: &Arc<App>,
    watch: &UserWatch,
    a: &Assignment,
    cancel: &CancellationToken,
    reconnect: bool,
) -> Result<()> {
    let mut c = login(app, watch).await?;
    let method = match a {
        Assignment::Notify(mbs) => {
            c.notify_set(mbs).await?;
            Method::Notify
        }
        Assignment::Idle(mb) => {
            if !c.has_cap("IDLE") {
                c.logout().await;
                bail!("IMAP server does not offer IDLE");
            }
            c.examine(mb).await?;
            Method::Idle
        }
    };
    let mailboxes = a.mailboxes();
    app.push.connections.fetch_add(1, Ordering::Relaxed);
    struct Count<'a>(&'a AtomicU64);
    impl Drop for Count<'_> {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::Relaxed);
        }
    }
    let _count = Count(&app.push.connections);
    watch.covered_set(&mailboxes, method);
    if reconnect {
        for m in &mailboxes {
            watch.hint(Hint::Mailbox(Arc::from(m.as_str())));
        }
    }
    let renew = Duration::from_secs(app.settings().ping.idle_renew_secs.clamp(60, 1740));
    let idle_mailbox = match a {
        Assignment::Idle(m) => Some(Arc::<str>::from(m.as_str())),
        Assignment::Notify(_) => None,
    };
    loop {
        for ev in c.idle_start().await? {
            dispatch(watch, &idle_mailbox, ev)?;
        }
        let until = tokio::time::sleep(renew);
        tokio::pin!(until);
        loop {
            tokio::select! {
                _ = cancel.cancelled() => {
                    let _ = c.idle_done().await;
                    c.logout().await;
                    return Ok(());
                }
                _ = &mut until => break,
                ev = c.idle_next() => dispatch(watch, &idle_mailbox, ev?)?,
            }
        }
        c.idle_done().await?;
    }
}

fn dispatch(watch: &UserWatch, idle_mailbox: &Option<Arc<str>>, ev: IdleEvent) -> Result<()> {
    match ev {
        IdleEvent::Status(m) => watch.hint(Hint::Mailbox(Arc::from(m.as_str()))),
        IdleEvent::Selected => match idle_mailbox {
            Some(m) => watch.hint(Hint::Mailbox(m.clone())),
            None => watch.hint(Hint::All),
        },
        IdleEvent::Bye => return Err(anyhow!("IMAP server closed the push connection (BYE)")),
        IdleEvent::Other => {}
    }
    Ok(())
}

/// Same mailbox? INBOX is case-insensitive (RFC 3501), other names are exact.
pub fn same_mailbox(a: &str, b: &str) -> bool {
    a == b || (a.eq_ignore_ascii_case("INBOX") && b.eq_ignore_ascii_case("INBOX"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inbox_case() {
        assert!(same_mailbox("INBOX", "inbox"));
        assert!(!same_mailbox("Sent", "sent"));
    }

    #[test]
    fn wanted_order() {
        let (tx, _) = broadcast::channel(4);
        let w = UserWatch {
            key: [0; 32],
            creds: Mutex::new(Creds {
                login: "u".into(),
                password: Zeroizing::new("p".into()),
            }),
            subs: Mutex::new(HashMap::new()),
            next_sub: AtomicU64::new(1),
            tx,
            covered: Mutex::new(HashMap::new()),
            replan: Notify::new(),
        };
        w.subs
            .lock()
            .unwrap()
            .insert(1, vec!["Sent".into(), "Work".into(), "INBOX".into()]);
        w.subs
            .lock()
            .unwrap()
            .insert(2, vec!["Work".into(), "Other".into()]);
        let v = w.wanted();
        assert_eq!(v[0], "INBOX");
        assert_eq!(v[1], "Work");
        assert_eq!(v.len(), 4);
    }
}
