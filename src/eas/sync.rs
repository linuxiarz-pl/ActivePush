//! Sync, GetItemEstimate, MoveItems.

use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant};

use anyhow::Result;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::convert::{self, calendar, contact, email, task, Options};
use super::folders::resolve;
use super::state::{self, CollectionState, SyncKey};
use super::{Ctx, Reply};
use crate::backend::{BFolder, Kind, Listing, RawItem};
use crate::db;
use crate::wbxml::Element;

pub const DEFAULT_WINDOW: u32 = 100;
/// Item data held in memory for one collection of a Sync response.
const MAX_SYNC_BYTES: usize = 64 * 1024 * 1024;

// ------------------------------------------------------------------ server ids

pub async fn server_id(
    ctx: &Ctx,
    collection: &str,
    folder_bid: &str,
    item: &str,
) -> Result<String> {
    if item.len() > 40 || item.contains(':') || item.starts_with('~') {
        let n = db::item_short(&ctx.app.db, ctx.user(), folder_bid, item).await?;
        Ok(format!("{collection}:~{n}"))
    } else {
        Ok(format!("{collection}:{item}"))
    }
}

pub async fn parse_server_id(ctx: &Ctx, sid: &str, folder_bid: &str) -> Result<Option<String>> {
    let Some((_, item)) = sid.split_once(':') else {
        return Ok(None);
    };
    if let Some(n) = item.strip_prefix('~') {
        let Ok(n) = n.parse::<i64>() else {
            return Ok(None);
        };
        return db::item_long(&ctx.app.db, ctx.user(), folder_bid, n).await;
    }
    Ok(Some(item.to_string()))
}

pub fn collection_of(sid: &str) -> &str {
    sid.split(':').next().unwrap_or("")
}

// ------------------------------------------------------------------ filters

pub fn filter_since(filter: u8) -> Option<DateTime<Utc>> {
    let days = match filter {
        1 => 1,
        2 => 3,
        3 => 7,
        4 => 14,
        5 => 31,
        6 => 92,
        7 => 183,
        _ => return None,
    };
    Some(Utc::now() - chrono::Duration::days(days))
}

pub fn effective_filter(ctx: &Ctx, kind: Kind, requested: u8) -> u8 {
    let mut f = requested;
    let cap = |f: u8, max: u8| -> u8 {
        if max == 0 {
            f
        } else if f == 0 || f > max {
            max
        } else {
            f
        }
    };
    if matches!(kind, Kind::Mail | Kind::Calendar) {
        f = cap(f, ctx.s.sync.filter_time_max);
        let pol = ctx.s.policy_for(ctx.user());
        let pmax = if kind == Kind::Mail {
            pol.maxemailagefilter
        } else {
            pol.maxcalagefilter
        } as u8;
        if ctx.s.provisioning.enabled {
            f = cap(f, pmax);
        }
    }
    if kind == Kind::Contacts {
        0
    } else if kind == Kind::Tasks {
        if f == 8 {
            8
        } else {
            0
        }
    } else {
        f
    }
}

// ------------------------------------------------------------------ request model

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ColReq {
    pub id: String,
    pub key: String,
    pub class: Option<String>,
    pub get_changes: Option<bool>,
    pub deletes_as_moves: Option<bool>,
    pub window: Option<u32>,
    pub options: Option<Options>,
    #[serde(skip)]
    pub commands: Option<Element>,
}

fn parse_collection(c: &Element) -> ColReq {
    let flag = |n: &str| {
        c.child(n).map(|e| {
            let t = e.text_value();
            t.is_empty() || t == "1"
        })
    };
    ColReq {
        id: c.child_text("AirSync:CollectionId").unwrap_or_default(),
        key: c.child_text("AirSync:SyncKey").unwrap_or_default(),
        class: c.child_text("AirSync:Class"),
        get_changes: flag("AirSync:GetChanges"),
        deletes_as_moves: flag("AirSync:DeletesAsMoves"),
        window: c.child_u32("AirSync:WindowSize"),
        options: c
            .children_named("AirSync:Options")
            .find(|o| {
                o.child_text("AirSync:Class")
                    .map(|cl| cl != "SMS")
                    .unwrap_or(true)
            })
            .map(Options::parse),
        commands: c.child("AirSync:Commands").cloned(),
    }
}

struct ColResult {
    el: Element,
    changed: bool,
}

// ------------------------------------------------------------------ Sync

pub async fn sync(ctx: &mut Ctx, req: Option<Element>) -> Result<Reply> {
    let cached: Vec<ColReq> = serde_json::from_str(&ctx.dev.last_sync_request).unwrap_or_default();
    let mut wait: Option<u64> = None;
    let mut global_window: Option<u32> = None;
    let mut cols: Vec<ColReq> = Vec::new();
    match &req {
        None => {
            // empty Sync: repeat the previous request with current keys
            if cached.is_empty() {
                return Ok(Reply::Wbxml(
                    Element::new("AirSync:Sync").with_text("AirSync:Status", "13"),
                ));
            }
            cols = cached.clone();
        }
        Some(r) => {
            wait = r
                .child_u32("AirSync:Wait")
                .map(|m| m as u64 * 60)
                .or_else(|| r.child_u32("AirSync:HeartbeatInterval").map(|s| s as u64));
            global_window = r.child_u32("AirSync:WindowSize");
            if let Some(c) = r.child("AirSync:Collections") {
                for col in c.children_named("AirSync:Collection") {
                    cols.push(parse_collection(col));
                }
            }
            let partial = r.has("AirSync:Partial");
            if partial || cols.is_empty() {
                for c in &cached {
                    if !cols.iter().any(|x| x.id == c.id) {
                        cols.push(ColReq {
                            key: String::new(),
                            ..c.clone()
                        });
                    }
                }
            }
            if cols.is_empty() {
                return Ok(Reply::Wbxml(
                    Element::new("AirSync:Sync").with_text("AirSync:Status", "13"),
                ));
            }
        }
    }
    if let Some(w) = wait {
        if w < ctx.s.sync.heartbeat_min || w > ctx.s.sync.heartbeat_max {
            let lim = if w < ctx.s.sync.heartbeat_min {
                ctx.s.sync.heartbeat_min
            } else {
                ctx.s.sync.heartbeat_max
            };
            let tag = if req.as_ref().map(|r| r.has("AirSync:Wait")).unwrap_or(false) {
                Element::text("AirSync:Wait", (lim / 60).to_string())
            } else {
                Element::text("AirSync:HeartbeatInterval", lim.to_string())
            };
            return Ok(Reply::Wbxml(
                Element::new("AirSync:Sync")
                    .with_text("AirSync:Status", "14")
                    .with(tag),
            ));
        }
    }
    // fill in missing keys / options from the latest state
    for c in cols.iter_mut() {
        if c.key.is_empty() {
            if let Some((u, n, st)) = state::load_latest::<CollectionState>(ctx, &c.id).await? {
                c.key = state::make_key(&u, n);
                if c.options.is_none() {
                    c.options = st.options.clone();
                }
            }
        }
        if c.options.is_none() {
            c.options = cached
                .iter()
                .find(|x| x.id == c.id)
                .and_then(|x| x.options.clone());
        }
    }
    // remember the request (without commands) for empty/partial syncs
    let to_cache: Vec<ColReq> = cols
        .iter()
        .map(|c| ColReq {
            commands: None,
            key: String::new(),
            ..c.clone()
        })
        .collect();
    if let Ok(j) = serde_json::to_string(&to_cache) {
        if j != ctx.dev.last_sync_request {
            db::device_set_field(
                &ctx.app.db,
                ctx.dev.id,
                db::DeviceField::LastSyncRequest,
                None,
                Some(&j),
            )
            .await?;
            ctx.dev.last_sync_request = j;
        }
    }

    let mut budget = global_window
        .unwrap_or(u32::MAX)
        .min(ctx.s.sync.max_items * 4);
    let mut results = Vec::new();
    let mut any_change = false;
    for c in cols.iter() {
        let r = sync_collection(ctx, c, &mut budget).await?;
        any_change |= r.changed;
        results.push(r.el);
    }

    // hanging sync: no changes -> wait for backend changes
    if let (false, Some(lifetime), true) = (any_change, wait, req.is_some()) {
        let changed = super::ping::wait_for_changes(
            ctx,
            &cols.iter().map(|c| c.id.clone()).collect::<Vec<_>>(),
            lifetime,
            "sync",
        )
        .await?;
        match changed {
            None => {
                ctx.status = "hanging sync: no changes".into();
                return Ok(Reply::Empty);
            }
            Some(_) => {
                // re-run with the current keys (the device keeps its keys until it gets a response)
                results.clear();
                let mut budget = global_window
                    .unwrap_or(u32::MAX)
                    .min(ctx.s.sync.max_items * 4);
                for c in cols.iter() {
                    let mut c2 = c.clone();
                    c2.commands = None;
                    let r = sync_collection(ctx, &c2, &mut budget).await?;
                    results.push(r.el);
                }
            }
        }
    }

    let mut colls = Element::new("AirSync:Collections");
    for r in results {
        colls.push(r);
    }
    Ok(Reply::Wbxml(Element::new("AirSync:Sync").with(colls)))
}

fn col_status(c: &ColReq, ver: u32, key: &str, status: u32) -> Element {
    let mut e = Element::new("AirSync:Collection");
    if ver <= 121 {
        if let Some(cl) = &c.class {
            e.push_text("AirSync:Class", cl.clone());
        }
    }
    e.push_text("AirSync:SyncKey", key);
    e.push_text("AirSync:CollectionId", c.id.clone());
    e.push_text("AirSync:Status", status.to_string());
    e
}

async fn sync_collection(ctx: &mut Ctx, c: &ColReq, budget: &mut u32) -> Result<ColResult> {
    let ver = ctx.req.ver();
    let Some(folder) = resolve(ctx, &c.id).await? else {
        ctx.status = format!("collection {} not found", c.id);
        ctx.app.stale_add(ctx.dev.id, &c.id);
        return Ok(ColResult {
            el: col_status(c, ver, &c.key, 12),
            changed: true,
        });
    };
    let kind = folder.kind();
    let Some(key) = SyncKey::parse(&c.key) else {
        return Ok(ColResult {
            el: col_status(c, ver, "0", 3),
            changed: true,
        });
    };
    let opts = c.options.clone().unwrap_or_default();
    let filter = effective_filter(ctx, kind, opts.filter_type);

    // ---- initial sync
    let (uuid, counter) = match &key {
        SyncKey::Initial => {
            let st = CollectionState {
                backend_id: folder.id.clone(),
                class: kind.class().to_string(),
                filter,
                options: c.options.clone(),
                window: c.window.unwrap_or(DEFAULT_WINDOW),
                ..Default::default()
            };
            let u = state::new_uuid();
            state::save(ctx, &c.id, &u, 1, &st).await?;
            db::folder_stat_update(
                &ctx.app.db,
                ctx.dev.id,
                &c.id,
                &folder.name,
                kind.class(),
                0,
                0,
                0,
                1,
                0,
                false,
            )
            .await?;
            return Ok(ColResult {
                el: col_status(c, ver, &state::make_key(&u, 1), 1),
                changed: true,
            });
        }
        SyncKey::Key { uuid, counter } => (uuid.clone(), *counter),
    };
    let Some(mut st): Option<CollectionState> = state::load(ctx, &c.id, &key).await? else {
        ctx.status = format!("invalid synckey for {}", c.id);
        return Ok(ColResult {
            el: col_status(c, ver, "0", 3),
            changed: true,
        });
    };
    if st.backend_id != folder.id {
        return Ok(ColResult {
            el: col_status(c, ver, "0", 3),
            changed: true,
        });
    }
    if c.options.is_some() {
        st.options = c.options.clone();
    }

    // ---- loop detection: same key requested again and again
    let mut loop_hit = false;
    let mut window = c
        .window
        .unwrap_or(DEFAULT_WINDOW)
        .clamp(1, ctx.s.sync.max_items);
    let retrying_old_key = match db::state_latest(&ctx.app.db, ctx.dev.id, &c.id).await? {
        Some((u, n, _)) => u == uuid && n > counter,
        None => false,
    };
    if ctx.s.sync.loop_detection && retrying_old_key {
        let lk = format!("{}\u{0}{}\u{0}{}", ctx.dev.id, c.id, c.key);
        let n = ctx.app.loop_hit(&lk);
        if n >= 3 && c.commands.is_none() {
            window = (window / (1 << (n - 2).min(6))).max(1);
            loop_hit = true;
            tracing::warn!(user = %ctx.user(), device = %ctx.req.device_id, collection = %c.id, retries = n, window, "sync loop detected, reducing window size");
        }
    }

    let mut responses = Element::new("AirSync:Responses");
    let mut items_in = 0u64;
    let mut dirty = false;

    // ---- client changes
    if let Some(cmds) = &c.commands {
        let deletes_as_moves = c.deletes_as_moves.unwrap_or(true);
        for cmd in &cmds.children {
            items_in += 1;
            let tag = cmd.tag();
            match tag {
                "Add" => {
                    let client_id = cmd.child_text("AirSync:ClientId").unwrap_or_default();
                    if client_id.trim().is_empty() {
                        responses.push(
                            Element::new("AirSync:Add")
                                .with_text("AirSync:ClientId", client_id)
                                .with_text("AirSync:Status", "6"),
                        );
                        continue;
                    }
                    if let Some((_, sid)) = st.client_ids.iter().find(|(cid, _)| *cid == client_id)
                    {
                        responses.push(
                            Element::new("AirSync:Add")
                                .with_text("AirSync:ClientId", client_id.clone())
                                .with_text("AirSync:ServerId", sid.clone())
                                .with_text("AirSync:Status", "1"),
                        );
                        continue;
                    }
                    let app = cmd.child("AirSync:ApplicationData");
                    let res = match (kind, app) {
                        (Kind::Mail, _) | (_, None) => Err(anyhow::anyhow!("unsupported add")),
                        (_, Some(app)) => client_add(ctx, &folder, app).await,
                    };
                    match res {
                        Ok((id, etag)) => {
                            let sid = server_id(ctx, &c.id, &folder.id, &id).await?;
                            st.items.insert(id, etag);
                            st.client_ids.push((client_id.clone(), sid.clone()));
                            dirty = true;
                            responses.push(
                                Element::new("AirSync:Add")
                                    .with_text("AirSync:ClientId", client_id)
                                    .with_text("AirSync:ServerId", sid)
                                    .with_text("AirSync:Status", "1"),
                            );
                        }
                        Err(e) => {
                            tracing::warn!(user = %ctx.user(), collection = %c.id, "client Add failed: {e:#}");
                            responses.push(
                                Element::new("AirSync:Add")
                                    .with_text("AirSync:ClientId", client_id)
                                    .with_text("AirSync:Status", "6"),
                            );
                        }
                    }
                }
                "Change" => {
                    let sid = cmd.child_text("AirSync:ServerId").unwrap_or_default();
                    let Some(id) = parse_server_id(ctx, &sid, &folder.id).await? else {
                        responses.push(
                            Element::new("AirSync:Change")
                                .with_text("AirSync:ServerId", sid)
                                .with_text("AirSync:Status", "8"),
                        );
                        continue;
                    };
                    let Some(app) = cmd.child("AirSync:ApplicationData") else {
                        responses.push(
                            Element::new("AirSync:Change")
                                .with_text("AirSync:ServerId", sid)
                                .with_text("AirSync:Status", "6"),
                        );
                        continue;
                    };
                    match client_change(ctx, &folder, &id, app, st.items.get(&id).cloned()).await {
                        Ok(Some(fp)) => {
                            st.items.insert(id, fp);
                            dirty = true;
                        }
                        Ok(None) => {
                            // conflict: server wins, the server version will be re-sent
                            st.items.insert(id, "__conflict__".into());
                            dirty = true;
                            responses.push(
                                Element::new("AirSync:Change")
                                    .with_text("AirSync:ServerId", sid)
                                    .with_text("AirSync:Status", "7"),
                            );
                        }
                        Err(e) => {
                            tracing::warn!(user = %ctx.user(), collection = %c.id, "client Change failed: {e:#}");
                            let status = if e.to_string().contains("not found") {
                                "8"
                            } else {
                                "6"
                            };
                            responses.push(
                                Element::new("AirSync:Change")
                                    .with_text("AirSync:ServerId", sid)
                                    .with_text("AirSync:Status", status),
                            );
                        }
                    }
                }
                "Delete" => {
                    let sid = cmd.child_text("AirSync:ServerId").unwrap_or_default();
                    let Some(id) = parse_server_id(ctx, &sid, &folder.id).await? else {
                        responses.push(
                            Element::new("AirSync:Delete")
                                .with_text("AirSync:ServerId", sid)
                                .with_text("AirSync:Status", "8"),
                        );
                        continue;
                    };
                    let r = match kind {
                        Kind::Mail => match id.parse::<u32>() {
                            Ok(uid) => ctx.sess.mail_delete(&folder, uid, deletes_as_moves).await,
                            Err(_) => {
                                responses.push(
                                    Element::new("AirSync:Delete")
                                        .with_text("AirSync:ServerId", sid)
                                        .with_text("AirSync:Status", "8"),
                                );
                                continue;
                            }
                        },
                        _ => ctx.sess.dav_delete(&folder, &id).await,
                    };
                    match r {
                        Ok(()) => {
                            st.items.remove(&id);
                            dirty = true;
                        }
                        Err(e) => {
                            tracing::warn!(user = %ctx.user(), collection = %c.id, "client Delete failed: {e:#}");
                            responses.push(
                                Element::new("AirSync:Delete")
                                    .with_text("AirSync:ServerId", sid)
                                    .with_text("AirSync:Status", "8"),
                            );
                        }
                    }
                }
                "Fetch" => {
                    let sid = cmd.child_text("AirSync:ServerId").unwrap_or_default();
                    let Some(id) = parse_server_id(ctx, &sid, &folder.id).await? else {
                        responses.push(
                            Element::new("AirSync:Fetch")
                                .with_text("AirSync:ServerId", sid)
                                .with_text("AirSync:Status", "8"),
                        );
                        continue;
                    };
                    let fetched = ctx.sess.fetch(&folder, std::slice::from_ref(&id)).await?;
                    let mut el =
                        Element::new("AirSync:Fetch").with_text("AirSync:ServerId", sid.clone());
                    match fetched
                        .into_iter()
                        .next()
                        .and_then(|raw| convert_raw(ctx, &c.id, kind, &raw, &opts))
                    {
                        Some(app) => {
                            el.push_text("AirSync:Status", "1");
                            el.push(app);
                            ctx.items_out += 1;
                        }
                        None => el.push_text("AirSync:Status", "8"),
                    }
                    responses.push(el);
                }
                _ => {}
            }
        }
        // keep only the latest batch of client ids
        let keep = st.client_ids.len().saturating_sub(200);
        st.client_ids.drain(..keep);
    }
    ctx.items_in += items_in;

    // ---- server changes
    let get_changes = c.get_changes.unwrap_or(true);
    let mut commands = Element::new("AirSync:Commands");
    let mut more = false;
    let mut sent = 0u64;
    let mut item_count = st.items.len() as i64;
    let mut sig_changed = false;
    if get_changes && *budget > 0 {
        match ctx.sess.signature(&folder).await {
            Ok(sig) if sig != st.signature => {
                st.signature = sig;
                sig_changed = true;
            }
            Ok(_) => {}
            Err(e) => {
                tracing::debug!(user = %ctx.user(), collection = %c.id, "signature unavailable: {e:#}");
            }
        }
        let listing = match kind {
            Kind::Tasks if filter == 8 => ctx.sess.list(&folder, None).await?,
            _ => ctx.sess.list(&folder, filter_since(filter)).await?,
        };
        if !st.meta.is_empty() && !listing.meta.is_empty() && st.meta != listing.meta {
            // UIDVALIDITY changed: the device must resync this folder
            tracing::info!(user = %ctx.user(), collection = %c.id, "UIDVALIDITY changed, forcing resync");
            db::state_delete_collection(&ctx.app.db, ctx.dev.id, &c.id).await?;
            return Ok(ColResult {
                el: col_status(c, ver, "0", 3),
                changed: true,
            });
        }
        st.meta = listing.meta.clone();
        item_count = listing.items.len() as i64;
        let soft = filter != 0 && filter != 8;
        let diff = diff(&st.items, &listing, kind);
        let limit = window.min(*budget) as usize;
        let total = diff.deletes.len() + diff.changes.len() + diff.adds.len();
        more = total > limit;
        let mut room = limit;
        // deletes
        for id in diff.deletes.iter().take(room) {
            let sid = server_id(ctx, &c.id, &folder.id, id).await?;
            commands.push(
                Element::new(if soft && kind == Kind::Mail {
                    "AirSync:SoftDelete"
                } else {
                    "AirSync:Delete"
                })
                .with_text("AirSync:ServerId", sid),
            );
            st.items.remove(id);
            room -= 1;
            sent += 1;
        }
        // changes + adds need data
        let mut todo: Vec<(String, String, bool)> = Vec::new();
        for (id, fp) in diff.changes.iter() {
            if todo.len() >= room {
                break;
            }
            todo.push((id.clone(), fp.clone(), false));
        }
        for (id, fp) in diff.adds.iter() {
            if todo.len() >= room {
                break;
            }
            todo.push((id.clone(), fp.clone(), true));
        }
        // flag-only mail changes don't need a fetch
        let mut fetch_ids = Vec::new();
        for (id, fp, add) in &todo {
            if kind == Kind::Mail
                && !add
                && st
                    .items
                    .get(id)
                    .map(|o| o != "__conflict__")
                    .unwrap_or(false)
            {
                let sid = server_id(ctx, &c.id, &folder.id, id).await?;
                commands.push(
                    Element::new("AirSync:Change")
                        .with_text("AirSync:ServerId", sid)
                        .with(email::flags_change(&email::flags_from_fingerprint(fp), ver)),
                );
                st.items.insert(id.clone(), fp.clone());
                sent += 1;
            } else {
                fetch_ids.push(id.clone());
            }
        }
        let fps: HashMap<String, (String, bool)> = todo
            .iter()
            .map(|(i, f, a)| (i.clone(), (f.clone(), *a)))
            .collect();
        let mut fetched: HashMap<String, RawItem> = HashMap::new();
        if !fetch_ids.is_empty() {
            let (raws, deferred) = ctx
                .sess
                .fetch_batch(&folder, &fetch_ids, MAX_SYNC_BYTES)
                .await?;
            if !deferred.is_empty() {
                // the rest follows with the next request
                more = true;
                fetch_ids.retain(|id| !deferred.contains(id));
            }
            for raw in raws {
                let id = match &raw {
                    RawItem::Mail(m) => m.uid.to_string(),
                    RawItem::Dav { id, .. } => id.clone(),
                };
                fetched.insert(id, raw);
            }
        }
        for id in fetch_ids {
            let (fp, is_add) = fps.get(&id).cloned().unwrap_or_default();
            let sid = server_id(ctx, &c.id, &folder.id, &id).await?;
            // taken out of the map: the raw message is freed as soon as it is converted
            let raw = fetched.remove(&id);
            match raw
                .as_ref()
                .and_then(|raw| convert_raw(ctx, &c.id, kind, raw, &opts))
            {
                Some(app) => {
                    let tag = if is_add && !st.items.contains_key(&id) {
                        "AirSync:Add"
                    } else {
                        "AirSync:Change"
                    };
                    commands.push(
                        Element::new(tag)
                            .with_text("AirSync:ServerId", sid)
                            .with(app),
                    );
                    let fp = match &raw {
                        Some(RawItem::Mail(m)) => crate::backend::mail_fingerprint(&m.flags),
                        Some(RawItem::Dav { etag, .. }) => etag.clone(),
                        None => fp,
                    };
                    st.items.insert(id, fp);
                    sent += 1;
                }
                None => {
                    if raw.is_some() {
                        // unconvertible item: remember it so we don't loop on it
                        tracing::warn!(user = %ctx.user(), collection = %c.id, item = %id, "item could not be converted, skipping");
                        st.items.insert(id, fp);
                    } else if st.items.contains_key(&id) {
                        // vanished between listing and fetch
                        commands.push(
                            Element::new("AirSync:Delete").with_text("AirSync:ServerId", sid),
                        );
                        st.items.remove(&id);
                        sent += 1;
                    }
                }
            }
        }
        if sent > 0 || !diff.deletes.is_empty() {
            dirty = true;
        }
        *budget = budget.saturating_sub(sent as u32);
    }
    ctx.items_out += sent;

    let new_key = if dirty || st.filter != filter {
        st.filter = filter;
        state::save(ctx, &c.id, &uuid, counter + 1, &st).await?;
        state::make_key(&uuid, counter + 1)
    } else {
        // nothing changed: keep the key, but persist remembered options
        if c.options.is_some() || sig_changed {
            state::save(ctx, &c.id, &uuid, counter, &st).await?;
        }
        state::make_key(&uuid, counter)
    };
    db::folder_stat_update(
        &ctx.app.db,
        ctx.dev.id,
        &c.id,
        &folder.name,
        kind.class(),
        sent as i64,
        items_in as i64,
        item_count,
        1,
        window as i64,
        loop_hit,
    )
    .await?;

    let mut el = col_status(c, ver, &new_key, 1);
    if !responses.children.is_empty() {
        el.push(responses);
    }
    if more {
        el.push(Element::new("AirSync:MoreAvailable"));
    }
    if !commands.children.is_empty() {
        el.push(commands);
    }
    Ok(ColResult {
        el,
        changed: dirty || more,
    })
}

pub struct Diff {
    pub adds: Vec<(String, String)>,
    pub changes: Vec<(String, String)>,
    pub deletes: Vec<String>,
}

pub fn diff(known: &BTreeMap<String, String>, listing: &Listing, kind: Kind) -> Diff {
    let mut adds = Vec::new();
    let mut changes = Vec::new();
    let mut present = std::collections::HashSet::with_capacity(listing.items.len());
    for (id, fp) in &listing.items {
        present.insert(id.as_str());
        match known.get(id) {
            None => adds.push((id.clone(), fp.clone())),
            Some(old) if old != fp => changes.push((id.clone(), fp.clone())),
            _ => {}
        }
    }
    let deletes = known
        .keys()
        .filter(|k| !present.contains(k.as_str()))
        .cloned()
        .collect();
    if kind == Kind::Mail {
        // newest first
        adds.sort_by_key(|(id, _)| std::cmp::Reverse(id.parse::<u64>().unwrap_or(0)));
    }
    Diff {
        adds,
        changes,
        deletes,
    }
}

/// Convert one item. A panic in a converter is contained to the item (it is then skipped like
/// any other unconvertible item); otherwise one odd event would stop the folder for good.
pub fn convert_raw(
    ctx: &Ctx,
    collection: &str,
    kind: Kind,
    raw: &RawItem,
    opts: &Options,
) -> Option<Element> {
    let run = std::panic::AssertUnwindSafe(|| convert_item(ctx, collection, kind, raw, opts));
    std::panic::catch_unwind(run).unwrap_or_else(|_| {
        tracing::error!(user = %ctx.user(), collection, ?kind, "converter panicked on an item");
        None
    })
}

fn convert_item(
    ctx: &Ctx,
    collection: &str,
    kind: Kind,
    raw: &RawItem,
    opts: &Options,
) -> Option<Element> {
    let ver = ctx.req.ver();
    let dtz = ctx.s.timezone();
    match raw {
        RawItem::Mail(m) => Some(
            email::to_eas(
                m,
                &email::MailContext {
                    collection,
                    ver,
                    opts,
                    default_tz: dtz,
                },
            )
            .app,
        ),
        RawItem::Dav { data, .. } => match kind {
            Kind::Calendar => calendar::to_eas(
                data,
                &calendar::CalContext {
                    ver,
                    opts,
                    default_tz: dtz,
                    user_email: &ctx.sess.email,
                },
            ),
            Kind::Tasks => task::to_eas(data, opts, ver, dtz),
            Kind::Contacts => {
                contact::to_eas(data, opts, ver, dtz, ctx.s.carddav.max_picture_kb * 1024)
            }
            Kind::Mail => None,
        },
    }
}

async fn client_add(ctx: &mut Ctx, folder: &BFolder, app: &Element) -> Result<(String, String)> {
    let dtz = ctx.s.timezone();
    let body = match folder.kind() {
        Kind::Calendar => calendar::from_eas(app, None, dtz, &ctx.sess.email.clone(), ""),
        Kind::Tasks => task::from_eas(app, None, dtz),
        Kind::Contacts => contact::from_eas(app, None, dtz),
        Kind::Mail => None,
    }
    .ok_or_else(|| anyhow::anyhow!("conversion failed"))?;
    ctx.sess.dav_put(folder, None, body, None).await
}

/// Apply a client change. Ok(Some(fp)) = applied, Ok(None) = conflict (server wins).
async fn client_change(
    ctx: &mut Ctx,
    folder: &BFolder,
    id: &str,
    app: &Element,
    known_fp: Option<String>,
) -> Result<Option<String>> {
    match folder.kind() {
        Kind::Mail => {
            let uid: u32 = id.parse().map_err(|_| anyhow::anyhow!("not found"))?;
            let read = app.child_u32("Email:Read").map(|v| v == 1);
            let flagged = app
                .child("Email:Flag")
                .map(|f| f.child_u32("Email:FlagStatus").unwrap_or(0) == 2);
            let fp = ctx.sess.mail_set_flags(folder, uid, read, flagged).await?;
            Ok(Some(fp))
        }
        k => {
            let cur = ctx.sess.fetch_dav(folder, id).await?;
            let server_changed = known_fp.as_deref().map(|k| k != cur.etag).unwrap_or(false);
            if server_changed && ctx.s.sync.server_wins {
                return Ok(None);
            }
            let dtz = ctx.s.timezone();
            let existing = cur.data.as_deref();
            let body = match k {
                Kind::Calendar => {
                    calendar::from_eas(app, existing, dtz, &ctx.sess.email.clone(), "")
                }
                Kind::Tasks => task::from_eas(app, existing, dtz),
                Kind::Contacts => contact::from_eas(app, existing, dtz),
                Kind::Mail => None,
            }
            .ok_or_else(|| anyhow::anyhow!("conversion failed"))?;
            let etag = if server_changed {
                None
            } else {
                Some(cur.etag.as_str())
            };
            match ctx
                .sess
                .dav_put(folder, Some(id), body, Some(etag.unwrap_or("")))
                .await
            {
                Ok((_, etag)) => Ok(Some(etag)),
                Err(e) if e.to_string().contains("conflict") && ctx.s.sync.server_wins => Ok(None),
                Err(e) => Err(e),
            }
        }
    }
}

// ------------------------------------------------------------------ GetItemEstimate

pub async fn get_item_estimate(ctx: &mut Ctx, req: Option<Element>) -> Result<Reply> {
    let Some(req) = req else {
        return Ok(Reply::Wbxml(
            Element::new("GetItemEstimate:GetItemEstimate")
                .with_text("GetItemEstimate:Status", "2"),
        ));
    };
    let mut root = Element::new("GetItemEstimate:GetItemEstimate");
    let Some(cols) = req.child("GetItemEstimate:Collections") else {
        return Ok(Reply::Wbxml(root.with_text("GetItemEstimate:Status", "2")));
    };
    for c in cols.children_named("GetItemEstimate:Collection") {
        let id = c
            .child_text("GetItemEstimate:CollectionId")
            .unwrap_or_default();
        let key_s = c.child_text("AirSync:SyncKey").unwrap_or_default();
        let filter_req = c
            .child("AirSync:Options")
            .map(|o| Options::parse(o).filter_type)
            .or_else(|| {
                c.child_u32("AirSync:FilterType")
                    .and_then(|f| u8::try_from(f).ok())
            })
            .unwrap_or(0);
        let resp = |status: &str, est: Option<usize>| {
            let mut col = Element::new("GetItemEstimate:Collection")
                .with_text("GetItemEstimate:CollectionId", id.clone());
            if let Some(e) = est {
                col.push_text("GetItemEstimate:Estimate", e.to_string());
            }
            Element::new("GetItemEstimate:Response")
                .with_text("GetItemEstimate:Status", status)
                .with(col)
        };
        let Some(folder) = resolve(ctx, &id).await? else {
            root.push(resp("2", None));
            continue;
        };
        let key = match SyncKey::parse(&key_s) {
            Some(SyncKey::Initial) => {
                root.push(resp("3", None));
                continue;
            }
            Some(k) => k,
            None => {
                root.push(resp("4", None));
                continue;
            }
        };
        let Some(st): Option<CollectionState> = state::load(ctx, &id, &key).await? else {
            root.push(resp("4", None));
            continue;
        };
        let f = effective_filter(ctx, folder.kind(), filter_req);
        let listing = ctx.sess.list(&folder, filter_since(f)).await?;
        let d = diff(&st.items, &listing, folder.kind());
        root.push(resp(
            "1",
            Some(d.adds.len() + d.changes.len() + d.deletes.len()),
        ));
    }
    Ok(Reply::Wbxml(root))
}

// ------------------------------------------------------------------ MoveItems

/// Patch the latest state of a collection in place (used after moves).
async fn patch_latest(
    ctx: &Ctx,
    collection: &str,
    f: impl FnOnce(&mut CollectionState),
) -> Result<()> {
    if let Some((u, n, mut st)) = state::load_latest::<CollectionState>(ctx, collection).await? {
        f(&mut st);
        state::save(ctx, collection, &u, n, &st).await?;
    }
    Ok(())
}

pub async fn move_items(ctx: &mut Ctx, req: Option<Element>) -> Result<Reply> {
    let mut root = Element::new("Move:MoveItems");
    let Some(req) = req else {
        return Ok(Reply::Wbxml(root));
    };
    let started = Instant::now();
    for mv in req.children_named("Move:Move") {
        let src_msg = mv.child_text("Move:SrcMsgId").unwrap_or_default();
        let src_fld = mv.child_text("Move:SrcFldId").unwrap_or_default();
        let dst_fld = mv.child_text("Move:DstFldId").unwrap_or_default();
        let mut resp = Element::new("Move:Response").with_text("Move:SrcMsgId", src_msg.clone());
        if started.elapsed() > Duration::from_secs(120) {
            resp.push_text("Move:Status", "7");
            root.push(resp);
            continue;
        }
        let src = resolve(ctx, &src_fld).await?;
        let dst = resolve(ctx, &dst_fld).await?;
        let (Some(src), Some(dst)) = (src, dst) else {
            resp.push_text(
                "Move:Status",
                if ctx.sess.folders().await.is_ok() {
                    "2"
                } else {
                    "5"
                },
            );
            root.push(resp);
            continue;
        };
        if src.id == dst.id {
            resp.push_text("Move:Status", "4");
            root.push(resp);
            continue;
        }
        let Some(item) = parse_server_id(ctx, &src_msg, &src.id).await? else {
            resp.push_text("Move:Status", "1");
            root.push(resp);
            continue;
        };
        let res: Result<Option<(String, String)>> = async {
            match (src.kind(), dst.kind()) {
                (Kind::Mail, Kind::Mail) => {
                    let uid: u32 = item.parse()?;
                    let new = ctx.sess.mail_move(&src, uid, &dst).await?;
                    Ok(new.map(|u| (u.to_string(), String::new())))
                }
                (a, b) if a == b => {
                    let new = ctx.sess.dav_move(&src, &item, &dst).await?;
                    Ok(Some((new, String::new())))
                }
                _ => Ok(None),
            }
        }
        .await;
        match res {
            Ok(Some((new_id, _))) => {
                let new_sid = server_id(ctx, &dst_fld, &dst.id, &new_id).await?;
                // the device already moved the item: reflect it in its states
                let item_c = item.clone();
                patch_latest(ctx, &src_fld, |st| {
                    st.items.remove(&item_c);
                })
                .await?;
                let fp = if dst.kind() == Kind::Mail {
                    // fingerprint will be refreshed on next sync if different
                    ctx.sess
                        .list(&dst, None)
                        .await
                        .ok()
                        .and_then(|l| {
                            l.items
                                .into_iter()
                                .find(|(i, _)| *i == new_id)
                                .map(|(_, f)| f)
                        })
                        .unwrap_or_default()
                } else {
                    ctx.sess
                        .fetch_dav(&dst, &new_id)
                        .await
                        .map(|r| r.etag)
                        .unwrap_or_default()
                };
                let nid = new_id.clone();
                patch_latest(ctx, &dst_fld, |st| {
                    st.items.insert(nid, fp);
                })
                .await?;
                resp.push_text("Move:Status", "3");
                resp.push_text("Move:DstMsgId", new_sid);
                ctx.items_in += 1;
            }
            Ok(None) => resp.push_text("Move:Status", "5"),
            Err(e) => {
                tracing::warn!(user = %ctx.user(), "MoveItems failed: {e:#}");
                resp.push_text(
                    "Move:Status",
                    if e.to_string().contains("not found") {
                        "1"
                    } else {
                        "5"
                    },
                );
            }
        }
        root.push(resp);
    }
    Ok(Reply::Wbxml(root))
}

#[allow(dead_code)]
fn _unused(_: &convert::BodyPref) {}
