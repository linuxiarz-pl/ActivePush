//! Ping (push) and the shared "wait for changes" loop used by hanging Sync.

use std::time::{Duration, Instant};

use anyhow::Result;
use serde::{Deserialize, Serialize};

use super::folders::resolve;
use super::state::{self, CollectionState};
use super::sync::{diff, effective_filter, filter_since};
use super::{Ctx, Reply};
use crate::backend::{BFolder, Kind};
use crate::db;
use crate::metrics::PingInfo;
use crate::util::now;
use crate::wbxml::Element;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PingFolder {
    id: String,
    class: String,
}

fn ping_status(status: u32) -> Element {
    Element::new("Ping:Ping").with_text("Ping:Status", status.to_string())
}

pub async fn ping(ctx: &mut Ctx, req: Option<Element>) -> Result<Reply> {
    let s = ctx.s.clone();
    let mut lifetime = ctx.dev.ping_lifetime.max(0) as u64;
    let mut folders: Vec<PingFolder> =
        serde_json::from_str(&ctx.dev.ping_folders).unwrap_or_default();
    if let Some(r) = &req {
        if let Some(h) = r.child_u32("Ping:HeartbeatInterval") {
            lifetime = h as u64;
        }
        if let Some(f) = r.child("Ping:Folders") {
            folders = f
                .children_named("Ping:Folder")
                .map(|x| PingFolder {
                    id: x.child_text("Ping:Id").unwrap_or_default(),
                    class: x.child_text("Ping:Class").unwrap_or_default(),
                })
                .filter(|f| !f.id.is_empty())
                .collect();
        }
    }
    if lifetime == 0 || folders.is_empty() {
        ctx.status = "ping: missing parameters".into();
        return Ok(Reply::Wbxml(ping_status(3)));
    }
    if lifetime < s.ping.lifetime_min || lifetime > s.ping.lifetime_max {
        let lim = if lifetime < s.ping.lifetime_min {
            s.ping.lifetime_min
        } else {
            s.ping.lifetime_max
        };
        return Ok(Reply::Wbxml(
            ping_status(5).with_text("Ping:HeartbeatInterval", lim.to_string()),
        ));
    }
    if folders.len() > s.ping.max_folders {
        return Ok(Reply::Wbxml(
            ping_status(6).with_text("Ping:MaxFolders", s.ping.max_folders.to_string()),
        ));
    }
    // persist for subsequent empty Pings
    let fj = serde_json::to_string(&folders)?;
    if fj != ctx.dev.ping_folders {
        db::device_set_field(
            &ctx.app.db,
            ctx.dev.id,
            db::DeviceField::PingFolders,
            None,
            Some(&fj),
        )
        .await?;
    }
    if lifetime as i64 != ctx.dev.ping_lifetime {
        db::device_set_field(
            &ctx.app.db,
            ctx.dev.id,
            db::DeviceField::PingLifetime,
            Some(lifetime as i64),
            None,
        )
        .await?;
    }
    let ids: Vec<String> = folders.iter().map(|f| f.id.clone()).collect();
    match wait_for_changes(ctx, &ids, lifetime, "ping").await {
        Err(e) if e.to_string() == "hierarchy" => {
            ctx.status = "ping: folder sync required".into();
            Ok(Reply::Wbxml(ping_status(7)))
        }
        Err(e) => Err(e),
        Ok(None) => {
            ctx.status = "ping: no changes".into();
            Ok(Reply::Wbxml(ping_status(1)))
        }
        Ok(Some(changed)) => {
            ctx.status = format!("ping: {} changed", changed.len());
            let mut f = Element::new("Ping:Folders");
            for c in changed {
                f.push_text("Ping:Folder", c);
            }
            Ok(Reply::Wbxml(ping_status(2).with(f)))
        }
    }
}

struct Watched {
    id: String,
    folder: BFolder,
    sig: String,
    /// Next time this folder is polled (hints wake it earlier).
    next_check: Instant,
    hinted: bool,
}

/// Safety poll for folders covered by an IMAP NOTIFY/IDLE connection.
const COVERED_CHECK: Duration = Duration::from_secs(120);
/// How often the folder hierarchy is re-validated while a Ping hangs.
const HIERARCHY_CHECK: Duration = Duration::from_secs(300);

/// Does the device's latest state for `cid` differ from the backend?
async fn has_changes(ctx: &mut Ctx, cid: &str, folder: &BFolder) -> Result<bool> {
    let Some((_, _, st)) = state::load_latest::<CollectionState>(ctx, cid).await? else {
        // never synced: nothing to report until the device primes the folder
        return Ok(false);
    };
    let filter = effective_filter(ctx, folder.kind(), st.filter);
    let listing = match folder.kind() {
        Kind::Tasks if filter == 8 => ctx.sess.list(folder, None).await?,
        _ => ctx.sess.list(folder, filter_since(filter)).await?,
    };
    if !st.meta.is_empty() && !listing.meta.is_empty() && st.meta != listing.meta {
        return Ok(true);
    }
    let d = diff(&st.items, &listing, folder.kind());
    Ok(!(d.adds.is_empty() && d.changes.is_empty() && d.deletes.is_empty()))
}

/// Mail signature is `uidvalidity/uidnext/messages/unseen/highestmodseq`. A higher UIDNEXT
/// with the same UIDVALIDITY means a message was delivered or moved in: report it at once
/// instead of listing the whole folder first.
fn new_mail_arrived(old: &str, new: &str) -> bool {
    let mut o = old.split('/');
    let mut n = new.split('/');
    let (Some(ov), Some(ou), Some(nv), Some(nu)) = (o.next(), o.next(), n.next(), n.next()) else {
        return false;
    };
    if ov != nv || ov.is_empty() {
        return false;
    }
    match (ou.parse::<u64>(), nu.parse::<u64>()) {
        (Ok(a), Ok(b)) => b > a,
        _ => false,
    }
}

/// Ends the Live "push" slot even when the request future is dropped (client/proxy gone).
struct PingSlotGuard {
    app: std::sync::Arc<crate::app::App>,
    key: String,
    gen: u64,
}

impl Drop for PingSlotGuard {
    fn drop(&mut self) {
        self.app.metrics.ping_end(&self.key, self.gen);
    }
}

/// Wait until one of the collections changes. Returns Ok(None) on timeout/interruption,
/// Err("hierarchy") if a collection does not exist anymore.
pub async fn wait_for_changes(
    ctx: &mut Ctx,
    ids: &[String],
    lifetime: u64,
    kind: &'static str,
) -> Result<Option<Vec<String>>> {
    let mut watched = Vec::new();
    let start = Instant::now();
    for id in ids {
        match resolve(ctx, id).await? {
            Some(f) => watched.push(Watched {
                id: id.clone(),
                folder: f,
                sig: String::new(),
                next_check: start,
                hinted: false,
            }),
            None => {
                ctx.app.stale_add(ctx.dev.id, id);
                if kind == "ping" {
                    return Err(anyhow::anyhow!("hierarchy"));
                }
            }
        }
    }
    ctx.heartbeat
        .store(lifetime, std::sync::atomic::Ordering::Relaxed);
    let key = ctx.ping_key();
    let (cancel, gen) = ctx.app.metrics.ping_start(
        &key,
        PingInfo {
            user: ctx.user().to_string(),
            device_id: ctx.req.device_id.clone(),
            device_type: ctx.req.device_type.clone(),
            started: now(),
            lifetime,
            folders: watched.len(),
            kind,
            method: "poll".into(),
        },
    );
    let _slot = PingSlotGuard {
        app: ctx.app.clone(),
        key: key.clone(),
        gen,
    };
    let mail: Vec<String> = watched
        .iter()
        .filter(|w| w.folder.kind() == Kind::Mail)
        .map(|w| w.folder.path().to_string())
        .collect();
    let mut sub = crate::push::PushHub::subscribe(
        &ctx.app,
        ctx.sess.pool_key(),
        &ctx.sess.login,
        ctx.sess.password(),
        mail,
    );
    let result = async {
        // initial check: changes that happened while the device was not pinging
        let mut changed = Vec::new();
        for w in watched.iter_mut() {
            let st = state::load_latest::<CollectionState>(ctx, &w.id).await?;
            let stored = st.map(|(_, _, s)| s.signature).unwrap_or_default();
            w.sig = match ctx.sess.signature(&w.folder).await {
                Ok(sig) => sig,
                Err(e) => {
                    tracing::debug!("initial ping signature failed: {e:#}");
                    stored.clone()
                }
            };
            if (stored.is_empty() || stored != w.sig)
                && has_changes(ctx, &w.id.clone(), &w.folder.clone()).await?
            {
                changed.push(w.id.clone());
            }
        }
        if !changed.is_empty() {
            return Ok(Some(changed));
        }
        let wait_for = Duration::from_secs(lifetime.saturating_sub(5).max(5));
        let deadline = Instant::now()
            .checked_add(wait_for)
            .ok_or_else(|| anyhow::anyhow!("heartbeat interval too large"))?;
        let interval = Duration::from_secs(ctx.s.ping.check_interval_secs.max(5));
        let mut next_hierarchy = Instant::now() + HIERARCHY_CHECK;
        let mut method = String::new();
        loop {
            // schedule: covered folders are only safety-polled, the rest every interval
            let now_i = Instant::now();
            let mut labels: Vec<&'static str> = Vec::new();
            for w in watched.iter_mut() {
                let covered = sub.as_ref().and_then(|s| {
                    (w.folder.kind() == Kind::Mail)
                        .then(|| s.covered(w.folder.path()))
                        .flatten()
                });
                let label = covered.map(|m| m.as_str()).unwrap_or("poll");
                if !labels.contains(&label) {
                    labels.push(label);
                }
                let step = if covered.is_some() {
                    COVERED_CHECK
                } else {
                    interval
                };
                if w.next_check <= now_i {
                    w.next_check = now_i + step;
                } else if w.next_check > now_i + step {
                    // coverage was lost: fall back to the normal interval right away
                    w.next_check = now_i + step;
                }
            }
            labels.sort();
            let m = labels.join("+");
            if m != method {
                ctx.app.metrics.ping_set_method(&key, gen, &m);
                method = m;
            }
            if now_i >= deadline {
                return Ok(None);
            }
            let wake = watched
                .iter()
                .map(|w| w.next_check)
                .min()
                .unwrap_or(deadline)
                .min(deadline)
                .min(next_hierarchy);
            let hint = async {
                match sub.as_mut() {
                    Some(s) => s.recv().await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                _ = tokio::time::sleep_until(wake.into()) => {}
                h = hint => {
                    for w in watched.iter_mut() {
                        let hit = match &h {
                            crate::push::Hint::All => w.folder.kind() == Kind::Mail,
                            crate::push::Hint::Mailbox(m) => w.folder.kind() == Kind::Mail
                                && crate::push::same_mailbox(m, w.folder.path()),
                        };
                        w.hinted |= hit;
                    }
                }
                _ = cancel.notified() => return Ok(None),
                _ = ctx.app.shutdown.cancelled() => return Ok(None),
            }
            let now_i = Instant::now();
            let mut changed = Vec::new();
            for w in watched.iter_mut() {
                if !(w.hinted || w.next_check <= now_i) {
                    continue;
                }
                w.hinted = false;
                let sig = match ctx.sess.signature(&w.folder).await {
                    Ok(s) => s,
                    Err(e) => {
                        tracing::debug!("ping signature failed: {e:#}");
                        continue;
                    }
                };
                if sig != w.sig {
                    let fast = w.folder.kind() == Kind::Mail && new_mail_arrived(&w.sig, &sig);
                    w.sig = sig;
                    if fast || has_changes(ctx, &w.id.clone(), &w.folder.clone()).await? {
                        changed.push(w.id.clone());
                    }
                }
            }
            if !changed.is_empty() {
                return Ok(Some(changed));
            }
            // periodically verify the folders still exist
            if kind == "ping" && Instant::now() >= next_hierarchy {
                next_hierarchy = Instant::now() + HIERARCHY_CHECK;
                ctx.sess.invalidate_folders();
                let all = ctx.sess.folders().await?;
                if watched
                    .iter()
                    .any(|w| !all.iter().any(|f| f.id == w.folder.id))
                {
                    return Err(anyhow::anyhow!("hierarchy"));
                }
            }
        }
    }
    .await;
    drop(sub.take());
    result
}

#[cfg(test)]
mod tests {
    use super::new_mail_arrived;

    #[test]
    fn uidnext_fast_path() {
        assert!(new_mail_arrived("7/10/9/1/50", "7/11/10/2/51"));
        assert!(!new_mail_arrived("7/10/9/1/50", "7/10/9/0/51"));
        assert!(!new_mail_arrived("7/10/9/1/50", "8/11/1/1/1"));
        assert!(!new_mail_arrived("", "7/11/10/2/51"));
        assert!(!new_mail_arrived("abc", "def"));
    }
}
