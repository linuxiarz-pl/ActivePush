//! Combined backend: IMAP (mail) + CalDAV (calendar, tasks) + CardDAV (contacts) + SMTP.
//! Equivalent of Z-Push `BackendCombined` with the imap/caldav/carddav backends.

pub mod dav;
pub mod ical;
pub mod imap;
pub mod mime;
pub mod smtp;
pub mod tz;

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use chrono::{DateTime, Utc};
use hmac::{Hmac, Mac};
use sha2::Sha256;
use zeroize::Zeroizing;

use crate::config::{expand_user_template, Settings};
use dav::{DavClient, DavKind};
use imap::ImapConn;

// ------------------------------------------------------------------ folder model

pub const FT_GENERIC: u8 = 1;
pub const FT_INBOX: u8 = 2;
pub const FT_DRAFTS: u8 = 3;
pub const FT_TRASH: u8 = 4;
pub const FT_SENT: u8 = 5;
pub const FT_OUTBOX: u8 = 6;
pub const FT_TASKS: u8 = 7;
pub const FT_CALENDAR: u8 = 8;
pub const FT_CONTACTS: u8 = 9;
pub const FT_USER_MAIL: u8 = 12;
pub const FT_USER_CALENDAR: u8 = 13;
pub const FT_USER_CONTACTS: u8 = 14;
pub const FT_USER_TASKS: u8 = 15;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Kind {
    Mail,
    Calendar,
    Tasks,
    Contacts,
}

impl Kind {
    pub fn from_backend_id(id: &str) -> Option<Kind> {
        match id.get(..2)? {
            "m:" => Some(Kind::Mail),
            "c:" => Some(Kind::Calendar),
            "t:" => Some(Kind::Tasks),
            "a:" => Some(Kind::Contacts),
            _ => None,
        }
    }
    pub fn class(&self) -> &'static str {
        match self {
            Kind::Mail => "Email",
            Kind::Calendar => "Calendar",
            Kind::Tasks => "Tasks",
            Kind::Contacts => "Contacts",
        }
    }
    pub fn from_type(t: u8) -> Kind {
        match t {
            FT_TASKS | FT_USER_TASKS => Kind::Tasks,
            FT_CALENDAR | FT_USER_CALENDAR => Kind::Calendar,
            FT_CONTACTS | FT_USER_CONTACTS => Kind::Contacts,
            _ => Kind::Mail,
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
pub struct BFolder {
    pub id: String,
    pub parent: Option<String>,
    pub name: String,
    pub ftype: u8,
}

impl BFolder {
    pub fn kind(&self) -> Kind {
        Kind::from_backend_id(&self.id).unwrap_or(Kind::Mail)
    }
    /// Backend specific path (IMAP mailbox or DAV collection path).
    pub fn path(&self) -> &str {
        &self.id[2..]
    }
}

#[derive(Debug, Clone, Default)]
pub struct Listing {
    /// Opaque validity marker (IMAP UIDVALIDITY). A change invalidates the state.
    pub meta: String,
    /// item id -> fingerprint
    pub items: Vec<(String, String)>,
}

pub enum RawItem {
    Mail(imap::FetchedMessage),
    Dav {
        id: String,
        etag: String,
        data: String,
    },
}

// ------------------------------------------------------------------ IMAP pool

/// Message data requested with one IMAP command.
const FETCH_BATCH: usize = 32 * 1024 * 1024;

pub type PoolKey = [u8; 32];

pub struct ImapPool {
    inner: Mutex<HashMap<PoolKey, Vec<ImapConn>>>,
    hmac_key: [u8; 32],
}

impl ImapPool {
    pub fn new(hmac_key: [u8; 32]) -> Self {
        ImapPool {
            inner: Mutex::new(HashMap::new()),
            hmac_key,
        }
    }

    pub fn key(&self, login: &str, pass: &str) -> PoolKey {
        let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(&self.hmac_key).expect("hmac");
        mac.update(login.as_bytes());
        mac.update(&[0]);
        mac.update(pass.as_bytes());
        mac.finalize().into_bytes().into()
    }

    pub fn take(&self, key: &PoolKey, idle: Duration) -> Option<ImapConn> {
        let mut g = self.inner.lock().unwrap();
        let v = g.get_mut(key)?;
        while let Some(c) = v.pop() {
            if !c.broken && c.last_used.elapsed() < idle {
                return Some(c);
            }
        }
        None
    }

    pub fn put(&self, key: PoolKey, conn: ImapConn, max: usize) {
        if conn.broken {
            return;
        }
        let mut g = self.inner.lock().unwrap();
        let v = g.entry(key).or_default();
        if v.len() < max {
            v.push(conn);
        }
    }

    /// Close the pooled connections of one set of credentials.
    pub fn remove(&self, key: &PoolKey) {
        self.inner.lock().unwrap().remove(key);
    }

    pub fn clear(&self) {
        self.inner.lock().unwrap().clear();
    }

    pub fn evict_idle(&self, idle: Duration) -> usize {
        let mut g = self.inner.lock().unwrap();
        let mut n = 0;
        g.retain(|_, v| {
            v.retain(|c| c.last_used.elapsed() < idle && !c.broken);
            n += v.len();
            !v.is_empty()
        });
        n
    }

    pub fn size(&self) -> usize {
        self.inner.lock().unwrap().values().map(|v| v.len()).sum()
    }
}

// ------------------------------------------------------------------ session

pub struct Session {
    pub settings: Arc<Settings>,
    pub login: String,
    password: Zeroizing<String>,
    pub email: String,
    pool: Arc<ImapPool>,
    pool_key: PoolKey,
    imap: Option<ImapConn>,
    http_cal: Option<reqwest::Client>,
    http_card: Option<reqwest::Client>,
    folder_cache: Option<Vec<BFolder>>,
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Some(c) = self.imap.take() {
            self.pool
                .put(self.pool_key, c, self.settings.imap.pool_max_per_user);
        }
    }
}

pub enum AuthResult {
    Ok,
    Denied,
}

impl Session {
    pub fn new(
        settings: Arc<Settings>,
        pool: Arc<ImapPool>,
        http_cal: Option<reqwest::Client>,
        http_card: Option<reqwest::Client>,
        login: &str,
        password: &str,
    ) -> Self {
        let email = primary_email(&settings, login);
        let pool_key = pool.key(login, password);
        Session {
            settings,
            login: login.to_string(),
            password: Zeroizing::new(password.to_string()),
            email,
            pool,
            pool_key,
            imap: None,
            http_cal,
            http_card,
            folder_cache: None,
        }
    }

    pub fn password(&self) -> &str {
        &self.password
    }

    /// Credential-bound key (HMAC of login + password) shared with the connection pool.
    pub fn pool_key(&self) -> PoolKey {
        self.pool_key
    }

    /// Verify the credentials with a new IMAP login. Pooled connections prove nothing here:
    /// they stay logged in after the password was changed or the account was disabled.
    pub async fn authenticate(&mut self) -> Result<AuthResult> {
        let mut c = ImapConn::connect(&self.settings.imap).await?;
        if c.login(&self.login, &self.password).await? {
            self.imap = Some(c);
            Ok(AuthResult::Ok)
        } else {
            self.pool.remove(&self.pool_key);
            c.logout().await;
            Ok(AuthResult::Denied)
        }
    }

    pub async fn imap(&mut self) -> Result<&mut ImapConn> {
        // validate an existing (possibly pooled, long idle) connection
        if let Some(c) = self.imap.as_mut() {
            if c.broken
                || (c.last_used.elapsed() > Duration::from_secs(30) && c.noop().await.is_err())
            {
                self.imap = None;
            }
        }
        if self.imap.is_none() {
            let idle = Duration::from_secs(self.settings.imap.pool_idle_secs);
            let mut pooled = self.pool.take(&self.pool_key, idle);
            if let Some(c) = pooled.as_mut() {
                if c.last_used.elapsed() > Duration::from_secs(30) && c.noop().await.is_err() {
                    pooled = None;
                }
            }
            let conn = match pooled {
                Some(c) => c,
                None => {
                    let mut c = ImapConn::connect(&self.settings.imap).await?;
                    if !c.login(&self.login, &self.password).await? {
                        bail!("IMAP authentication failed");
                    }
                    c
                }
            };
            self.imap = Some(conn);
        }
        Ok(self.imap.as_mut().expect("connection present"))
    }

    fn dav(&self, kind: DavKind) -> Result<Option<(DavClient, String)>> {
        let s = &self.settings;
        let (enabled, base, path, http) = match kind {
            DavKind::Calendar => (
                s.caldav.enabled,
                &s.caldav.base_url,
                &s.caldav.path,
                &self.http_cal,
            ),
            DavKind::AddressBook => (
                s.carddav.enabled,
                &s.carddav.base_url,
                &s.carddav.path,
                &self.http_card,
            ),
        };
        if !enabled {
            return Ok(None);
        }
        let http = http
            .clone()
            .ok_or_else(|| anyhow!("DAV client not configured"))?;
        let client = DavClient::new(http, base, &self.login, &self.password)?;
        let home = dav::encode_path(&expand_user_template(
            path,
            &self.login,
            &s.general.default_domain,
        ));
        Ok(Some((client, home)))
    }

    pub fn caldav(&self) -> Result<Option<(DavClient, String)>> {
        self.dav(DavKind::Calendar)
    }

    pub fn carddav(&self) -> Result<Option<(DavClient, String)>> {
        self.dav(DavKind::AddressBook)
    }

    fn dav_for(&self, kind: Kind) -> Result<DavClient> {
        let k = if kind == Kind::Contacts {
            DavKind::AddressBook
        } else {
            DavKind::Calendar
        };
        self.dav(k)?
            .map(|(c, _)| c)
            .ok_or_else(|| anyhow!("{kind:?} backend disabled"))
    }

    // -------------------------------------------------------------- hierarchy

    pub async fn folders(&mut self) -> Result<Vec<BFolder>> {
        if let Some(f) = &self.folder_cache {
            return Ok(f.clone());
        }
        let mut out = self.mail_folders().await?;
        let s = self.settings.clone();
        if let Some((c, home)) = self.caldav()? {
            match c.collections(&home, DavKind::Calendar).await {
                Ok(cols) => {
                    let cols = filter_cols(cols, &s.caldav.include_regex, &s.caldav.exclude_regex);
                    let def =
                        pick_default(&cols, &s.caldav.default_collection, |c| c.supports_events);
                    let def_t =
                        pick_default(&cols, &s.caldav.default_collection, |c| c.supports_todos);
                    for (i, col) in cols.iter().enumerate() {
                        if col.supports_events {
                            out.push(BFolder {
                                id: format!("c:{}", col.href),
                                parent: None,
                                name: col.display_name.clone(),
                                ftype: if Some(i) == def {
                                    FT_CALENDAR
                                } else {
                                    FT_USER_CALENDAR
                                },
                            });
                        }
                        if col.supports_todos {
                            let name = if col.supports_events {
                                format!("{} (tasks)", col.display_name)
                            } else {
                                col.display_name.clone()
                            };
                            out.push(BFolder {
                                id: format!("t:{}", col.href),
                                parent: None,
                                name,
                                ftype: if Some(i) == def_t {
                                    FT_TASKS
                                } else {
                                    FT_USER_TASKS
                                },
                            });
                        }
                    }
                }
                Err(e) => tracing::warn!(user = %self.login, "CalDAV discovery failed: {e:#}"),
            }
        }
        if let Some((c, home)) = self.carddav()? {
            match c.collections(&home, DavKind::AddressBook).await {
                Ok(cols) => {
                    let cols =
                        filter_cols(cols, &s.carddav.include_regex, &s.carddav.exclude_regex);
                    let gal = s.carddav.gal_path.trim_end_matches('/').to_string();
                    let cols: Vec<_> = cols
                        .into_iter()
                        .filter(|c| {
                            gal.is_empty()
                                || c.href.trim_end_matches('/')
                                    != expand_user_template(
                                        &gal,
                                        &self.login,
                                        &s.general.default_domain,
                                    )
                        })
                        .collect();
                    let def = pick_default(&cols, &s.carddav.default_collection, |_| true);
                    for (i, col) in cols.iter().enumerate() {
                        out.push(BFolder {
                            id: format!("a:{}", col.href),
                            parent: None,
                            name: col.display_name.clone(),
                            ftype: if Some(i) == def {
                                FT_CONTACTS
                            } else {
                                FT_USER_CONTACTS
                            },
                        });
                    }
                }
                Err(e) => tracing::warn!(user = %self.login, "CardDAV discovery failed: {e:#}"),
            }
        }
        self.folder_cache = Some(out.clone());
        Ok(out)
    }

    pub fn invalidate_folders(&mut self) {
        self.folder_cache = None;
    }

    async fn mail_folders(&mut self) -> Result<Vec<BFolder>> {
        let s = self.settings.clone();
        let cfg = &s.imap;
        let boxes = self.imap().await?.list().await?;
        let prefix = cfg.folder_prefix.clone();
        let names: std::collections::HashSet<String> =
            boxes.iter().map(|b| b.name.clone()).collect();
        let excluded = |decoded: &str| {
            cfg.excluded_folders.iter().any(|p| {
                let p = p.trim();
                if let Some(pre) = p.strip_suffix('*') {
                    decoded.starts_with(pre)
                } else {
                    !p.is_empty() && decoded.eq_ignore_ascii_case(p)
                }
            })
        };
        let mut used: HashMap<u8, bool> = HashMap::new();
        let mut out = Vec::new();
        // INBOX first so it gets type 2
        let mut boxes = boxes;
        boxes.sort_by_key(|b| {
            if b.name.eq_ignore_ascii_case("INBOX") {
                0
            } else {
                1
            }
        });
        for b in boxes.iter() {
            if b.has_attr("\\Noselect") || b.has_attr("\\NonExistent") {
                continue;
            }
            let decoded = imap::utf7_decode(&b.name);
            if excluded(&decoded) {
                continue;
            }
            let rel = decoded
                .strip_prefix(&imap::utf7_decode(&prefix))
                .unwrap_or(&decoded)
                .to_string();
            let mut ftype = FT_USER_MAIL;
            let is = |cfgname: &str| {
                !cfgname.is_empty()
                    && (rel.eq_ignore_ascii_case(cfgname)
                        || decoded.eq_ignore_ascii_case(cfgname)
                        || decoded.eq_ignore_ascii_case(&format!(
                            "{}{}",
                            imap::utf7_decode(&prefix),
                            cfgname
                        )))
            };
            if b.name.eq_ignore_ascii_case("INBOX") || is(&cfg.folder_inbox) {
                ftype = FT_INBOX;
            } else if cfg.use_special_use && b.has_attr("\\Sent") {
                ftype = FT_SENT;
            } else if cfg.use_special_use && b.has_attr("\\Drafts") {
                ftype = FT_DRAFTS;
            } else if cfg.use_special_use && b.has_attr("\\Trash") {
                ftype = FT_TRASH;
            } else if is(&cfg.folder_sent) {
                ftype = FT_SENT;
            } else if is(&cfg.folder_drafts) {
                ftype = FT_DRAFTS;
            } else if is(&cfg.folder_trash) {
                ftype = FT_TRASH;
            }
            if ftype != FT_USER_MAIL {
                if used.get(&ftype).copied().unwrap_or(false) {
                    ftype = FT_USER_MAIL;
                } else {
                    used.insert(ftype, true);
                }
            }
            // parent
            let mut parent = None;
            let mut display = rel.clone();
            if let Some(d) = b.delimiter {
                if let Some(pos) = b.name.rfind(d) {
                    let pname = &b.name[..pos];
                    if names.contains(pname) && pname != prefix.trim_end_matches(d) {
                        let pdec = imap::utf7_decode(pname);
                        if !excluded(&pdec) {
                            parent = Some(format!("m:{pname}"));
                        }
                    }
                    if parent.is_some() {
                        display = imap::utf7_decode(&b.name[pos + d.len_utf8()..]);
                    }
                }
            }
            out.push(BFolder {
                id: format!("m:{}", b.name),
                parent,
                name: display,
                ftype,
            });
        }
        Ok(out)
    }

    pub async fn folder(&mut self, backend_id: &str) -> Result<Option<BFolder>> {
        Ok(self
            .folders()
            .await?
            .into_iter()
            .find(|f| f.id == backend_id))
    }

    pub async fn special_folder(&mut self, ftype: u8) -> Result<Option<BFolder>> {
        Ok(self.folders().await?.into_iter().find(|f| f.ftype == ftype))
    }

    // -------------------------------------------------------------- listing

    pub async fn list(
        &mut self,
        folder: &BFolder,
        since: Option<DateTime<Utc>>,
    ) -> Result<Listing> {
        match folder.kind() {
            Kind::Mail => {
                let c = self.imap().await?;
                let uv = c.select(folder.path()).await?;
                let query = since
                    .map(|since| format!("UNDELETED SINCE {}", since.format("%d-%b-%Y")))
                    .unwrap_or_else(|| "UNDELETED".to_string());
                let uids = c.uid_search(&query).await?;
                let infos = if uids.is_empty() {
                    vec![]
                } else {
                    let mut all = Vec::new();
                    for chunk in uids.chunks(5000) {
                        all.extend(c.uid_fetch_flags(&uid_set(chunk)).await?);
                    }
                    all
                };
                let items = infos
                    .into_iter()
                    .filter(|i| !i.flags.iter().any(|f| f.eq_ignore_ascii_case("\\Deleted")))
                    .map(|i| (i.uid.to_string(), mail_fingerprint(&i.flags)))
                    .collect();
                Ok(Listing {
                    meta: uv.to_string(),
                    items,
                })
            }
            k => {
                let c = self.dav_for(k)?;
                let href = dav::encode_path(folder.path());
                let comp = match k {
                    Kind::Calendar => Some("VEVENT"),
                    Kind::Tasks => Some("VTODO"),
                    _ => None,
                };
                let since_s = if k == Kind::Calendar {
                    since.map(|d| tz::fmt_compact(&d))
                } else {
                    None
                };
                let res = c.list(&href, comp, since_s.as_deref()).await?;
                let items = res
                    .into_iter()
                    .map(|r| (dav::last_segment(&r.href), r.etag))
                    .collect();
                Ok(Listing {
                    meta: String::new(),
                    items,
                })
            }
        }
    }

    /// Cheap change marker used by Ping.
    pub async fn signature(&mut self, folder: &BFolder) -> Result<String> {
        match folder.kind() {
            Kind::Mail => {
                let st = self.imap().await?.status(folder.path()).await?;
                Ok(format!(
                    "{}/{}/{}/{}/{}",
                    st.uidvalidity, st.uidnext, st.messages, st.unseen, st.highestmodseq
                ))
            }
            k => {
                let c = self.dav_for(k)?;
                let href = dav::encode_path(folder.path());
                let tag = c.ctag(&href).await?;
                if tag.is_empty() {
                    // no ctag support: hash the etag listing
                    let l = self.list(folder, None).await?;
                    let mut s: Vec<String> = l
                        .items
                        .into_iter()
                        .map(|(a, b)| format!("{a}={b}"))
                        .collect();
                    s.sort();
                    Ok(crate::util::sha256_hex(s.join("\n").as_bytes()))
                } else {
                    Ok(tag)
                }
            }
        }
    }

    // -------------------------------------------------------------- fetch

    pub async fn fetch(&mut self, folder: &BFolder, ids: &[String]) -> Result<Vec<RawItem>> {
        Ok(self.fetch_batch(folder, ids, usize::MAX).await?.0)
    }

    /// Fetch items until `max_bytes` of data are in memory (always at least one). The second
    /// list names the items that were left out for the next request.
    pub async fn fetch_batch(
        &mut self,
        folder: &BFolder,
        ids: &[String],
        max_bytes: usize,
    ) -> Result<(Vec<RawItem>, Vec<String>)> {
        if ids.is_empty() {
            return Ok((vec![], vec![]));
        }
        let mut out = Vec::new();
        let mut deferred = Vec::new();
        let mut used = 0usize;
        match folder.kind() {
            Kind::Mail => {
                let max_mail = (self.settings.sync.max_mail_mb as usize).saturating_mul(1 << 20);
                let uids: Vec<u32> = ids.iter().filter_map(|i| i.parse().ok()).collect();
                let c = self.imap().await?;
                c.select(folder.path()).await?;
                // sizes first: message bodies come from strangers and are held in memory
                let mut sizes: HashMap<u32, usize> = HashMap::new();
                for chunk in uids.chunks(5000) {
                    for i in c.uid_fetch_flags(&uid_set(chunk)).await? {
                        sizes.insert(i.uid, i.size as usize);
                    }
                }
                let mut batches: Vec<Vec<u32>> = vec![vec![]];
                let mut batch_bytes = 0usize;
                let mut oversized = Vec::new();
                for uid in uids {
                    let Some(size) = sizes.get(&uid).copied() else {
                        continue; // vanished
                    };
                    if size > max_mail {
                        oversized.push(uid);
                        continue;
                    }
                    if !deferred.is_empty() || (used > 0 && used.saturating_add(size) > max_bytes) {
                        deferred.push(uid.to_string());
                        continue;
                    }
                    used = used.saturating_add(size);
                    let full = batches.last().is_some_and(|b| {
                        b.len() >= 25 || (!b.is_empty() && batch_bytes + size > FETCH_BATCH)
                    });
                    if full {
                        batches.push(vec![]);
                        batch_bytes = 0;
                    }
                    batch_bytes += size;
                    if let Some(b) = batches.last_mut() {
                        b.push(uid);
                    }
                }
                for b in batches.iter().filter(|b| !b.is_empty()) {
                    for m in c.uid_fetch_full(&uid_set(b)).await? {
                        out.push(RawItem::Mail(m));
                    }
                }
                for uid in oversized {
                    for mut m in c.uid_fetch_headers(&uid.to_string()).await? {
                        tracing::info!(
                            uid,
                            size = m.size,
                            "message above sync.max_mail_mb, sending headers only"
                        );
                        m.body = mime::strip_headers(
                            &m.body,
                            &["Content-Type", "Content-Transfer-Encoding", "MIME-Version"],
                        );
                        m.body.extend_from_slice(
                            format!(
                                "[This message ({} MB) is too large for mobile synchronisation. Open it in webmail or a desktop client.]\r\n",
                                m.size >> 20
                            )
                            .as_bytes(),
                        );
                        out.push(RawItem::Mail(m));
                    }
                }
            }
            k => {
                let c = self.dav_for(k)?;
                let base = dav::encode_path(folder.path());
                let dk = if k == Kind::Contacts {
                    DavKind::AddressBook
                } else {
                    DavKind::Calendar
                };
                for chunk in ids.chunks(50) {
                    if used > max_bytes {
                        deferred.extend(chunk.iter().cloned());
                        continue;
                    }
                    let hrefs = chunk
                        .iter()
                        .map(|id| dav::item_path(folder.path(), id))
                        .collect::<Result<Vec<_>>>()?;
                    for r in c.multiget(&base, &hrefs, dk).await? {
                        if let Some(d) = r.data {
                            used = used.saturating_add(d.len());
                            out.push(RawItem::Dav {
                                id: dav::last_segment(&r.href),
                                etag: r.etag,
                                data: d,
                            });
                        }
                    }
                }
            }
        }
        Ok((out, deferred))
    }

    pub async fn fetch_mail(&mut self, mailbox: &str, uid: u32) -> Result<imap::FetchedMessage> {
        let c = self.imap().await?;
        c.select(mailbox).await?;
        c.uid_fetch_full(&uid.to_string())
            .await?
            .into_iter()
            .next()
            .ok_or_else(|| anyhow!("message not found"))
    }

    pub async fn fetch_dav(&mut self, folder: &BFolder, id: &str) -> Result<dav::Resource> {
        let c = self.dav_for(folder.kind())?;
        let href = dav::item_path(folder.path(), id)?;
        c.get(&href).await
    }

    // -------------------------------------------------------------- mail changes

    pub async fn mail_set_flags(
        &mut self,
        folder: &BFolder,
        uid: u32,
        read: Option<bool>,
        flagged: Option<bool>,
    ) -> Result<String> {
        let c = self.imap().await?;
        c.select(folder.path()).await?;
        if let Some(r) = read {
            c.uid_store(uid, if r { "+" } else { "-" }, "\\Seen")
                .await?;
        }
        if let Some(f) = flagged {
            c.uid_store(uid, if f { "+" } else { "-" }, "\\Flagged")
                .await?;
        }
        let info = c.uid_fetch_flags(&uid.to_string()).await?;
        info.first()
            .map(|i| mail_fingerprint(&i.flags))
            .ok_or_else(|| anyhow!("message not found"))
    }

    pub async fn mail_add_flag(&mut self, mailbox: &str, uid: u32, flag: &str) -> Result<()> {
        let c = self.imap().await?;
        c.select(mailbox).await?;
        c.uid_store(uid, "+", flag).await
    }

    pub async fn mail_delete(&mut self, folder: &BFolder, uid: u32, to_trash: bool) -> Result<()> {
        let trash = if to_trash && folder.ftype != FT_TRASH {
            self.special_folder(FT_TRASH).await?
        } else {
            None
        };
        let autoseen = self.settings.imap.autoseen_on_delete;
        let c = self.imap().await?;
        c.select(folder.path()).await?;
        match trash {
            Some(t) => {
                if autoseen {
                    c.uid_store(uid, "+", "\\Seen").await?;
                }
                c.uid_move(uid, t.path()).await?;
            }
            None => {
                c.uid_store(uid, "+", "\\Deleted").await?;
                c.uid_expunge(uid).await?;
            }
        }
        Ok(())
    }

    pub async fn mail_move(
        &mut self,
        src: &BFolder,
        uid: u32,
        dst: &BFolder,
    ) -> Result<Option<u32>> {
        let c = self.imap().await?;
        c.select(src.path()).await?;

        // Without UIDPLUS the server normally cannot tell us the destination UID.
        // Capture enough information before the move to identify the copied message
        // without guessing that the newest UID belongs to us (concurrent delivery can
        // otherwise make MoveItems return the ID of an unrelated message).
        let need_fallback = !c.has_cap("UIDPLUS");
        let source_body = if need_fallback {
            Some(
                c.uid_fetch_full(&uid.to_string())
                    .await?
                    .into_iter()
                    .next()
                    .map(|m| m.body)
                    .ok_or_else(|| anyhow!("message not found"))?,
            )
        } else {
            None
        };
        let before: HashSet<u32> = if need_fallback {
            c.select(dst.path()).await?;
            let set = c.uid_search("ALL").await?.into_iter().collect();
            c.select(src.path()).await?;
            set
        } else {
            HashSet::new()
        };

        let new_uid = c.uid_move(uid, dst.path()).await?;
        if new_uid.is_some() {
            return Ok(new_uid);
        }
        if !need_fallback {
            tracing::warn!(
                uid,
                src = src.path(),
                dst = dst.path(),
                "IMAP server omitted COPYUID despite UIDPLUS"
            );
            return Ok(None);
        }

        c.select(dst.path()).await?;
        let candidates: Vec<u32> = c
            .uid_search("ALL")
            .await?
            .into_iter()
            .filter(|u| !before.contains(u))
            .collect();
        if candidates.len() == 1 {
            return Ok(candidates.first().copied());
        }
        if candidates.is_empty() {
            tracing::warn!(
                uid,
                src = src.path(),
                dst = dst.path(),
                "moved message destination UID not found"
            );
            return Ok(None);
        }

        let source_body = source_body.expect("captured for no-UIDPLUS fallback");
        let mut exact = Vec::new();
        for chunk in candidates.chunks(500) {
            for m in c.uid_fetch_full(&uid_set(chunk)).await? {
                if m.body == source_body {
                    exact.push(m.uid);
                }
            }
        }
        if exact.len() == 1 {
            Ok(exact.first().copied())
        } else {
            tracing::warn!(
                uid,
                src = src.path(),
                dst = dst.path(),
                candidates = candidates.len(),
                matches = exact.len(),
                "moved message destination UID is ambiguous"
            );
            Ok(None)
        }
    }

    pub async fn mail_append(
        &mut self,
        mailbox: &str,
        flags: &str,
        data: &[u8],
    ) -> Result<Option<u32>> {
        let c = self.imap().await?;
        c.append(mailbox, flags, data).await
    }

    pub async fn mail_empty(&mut self, folder: &BFolder) -> Result<()> {
        let c = self.imap().await?;
        c.select(folder.path()).await?;
        let uids = c.uid_search("UNDELETED").await?;
        if uids.is_empty() {
            return Ok(());
        }
        c.run(&format!(
            "UID STORE {} +FLAGS.SILENT (\\Deleted)",
            uid_set(&uids)
        ))
        .await?;
        c.run("EXPUNGE").await?;
        Ok(())
    }

    // -------------------------------------------------------------- DAV changes

    pub async fn dav_put(
        &mut self,
        folder: &BFolder,
        id: Option<&str>,
        body: String,
        if_match: Option<&str>,
    ) -> Result<(String, String)> {
        let c = self.dav_for(folder.kind())?;
        let (id, create) = match id {
            Some(i) => (i.to_string(), false),
            None => {
                let ext = if folder.kind() == Kind::Contacts {
                    "vcf"
                } else {
                    "ics"
                };
                (format!("{}.{ext}", uuid::Uuid::new_v4()), true)
            }
        };
        let href = dav::item_path(folder.path(), &id)?;
        let ct = if folder.kind() == Kind::Contacts {
            "text/vcard; charset=utf-8"
        } else {
            "text/calendar; charset=utf-8"
        };
        let etag = c
            .put(
                &href,
                body,
                ct,
                if create {
                    None
                } else {
                    Some(if_match.unwrap_or(""))
                },
            )
            .await?;
        Ok((id, etag))
    }

    pub async fn dav_delete(&mut self, folder: &BFolder, id: &str) -> Result<()> {
        let c = self.dav_for(folder.kind())?;
        let href = dav::item_path(folder.path(), id)?;
        c.delete(&href, None).await
    }

    /// Move a DAV resource by GET + PUT + DELETE (portable across servers).
    pub async fn dav_move(&mut self, src: &BFolder, id: &str, dst: &BFolder) -> Result<String> {
        let r = self.fetch_dav(src, id).await?;
        let (new_id, _) = self
            .dav_put(dst, None, r.data.unwrap_or_default(), None)
            .await?;
        self.dav_delete(src, id).await?;
        Ok(new_id)
    }

    // -------------------------------------------------------------- folder ops

    pub async fn create_folder(
        &mut self,
        parent: Option<&BFolder>,
        name: &str,
        ftype: u8,
    ) -> Result<BFolder> {
        let kind = Kind::from_type(ftype);
        self.invalidate_folders();
        match kind {
            Kind::Mail => {
                let c = self.imap().await?;
                let list = c.list().await?;
                let delim = list.iter().find_map(|b| b.delimiter).unwrap_or('/');
                let enc = imap::utf7_encode(name);
                let full = match parent.filter(|p| p.kind() == Kind::Mail) {
                    Some(p) => format!("{}{delim}{enc}", p.path()),
                    None => format!("{}{enc}", self.settings.imap.folder_prefix),
                };
                if enc.contains(delim) {
                    bail!("folder name contains the hierarchy delimiter");
                }
                let c = self.imap().await?;
                c.create(&full).await?;
                Ok(BFolder {
                    id: format!("m:{full}"),
                    parent: parent.map(|p| p.id.clone()),
                    name: name.to_string(),
                    ftype: FT_USER_MAIL,
                })
            }
            k => {
                let (c, home) = match k {
                    Kind::Contacts => self.carddav()?,
                    _ => self.caldav()?,
                }
                .ok_or_else(|| anyhow!("{k:?} backend disabled"))?;
                let seg = uuid::Uuid::new_v4().to_string();
                let href = format!("{}{}/", home.trim_end_matches('/').to_string() + "/", seg);
                let dk = if k == Kind::Contacts {
                    DavKind::AddressBook
                } else {
                    DavKind::Calendar
                };
                c.make_collection(&href, name, dk, k == Kind::Tasks).await?;
                let decoded = dav::normalize_dir(&href);
                let prefix = match k {
                    Kind::Calendar => "c",
                    Kind::Tasks => "t",
                    _ => "a",
                };
                Ok(BFolder {
                    id: format!("{prefix}:{decoded}"),
                    parent: None,
                    name: name.to_string(),
                    ftype,
                })
            }
        }
    }

    pub async fn rename_folder(
        &mut self,
        folder: &BFolder,
        new_parent: Option<&BFolder>,
        name: &str,
    ) -> Result<BFolder> {
        self.invalidate_folders();
        match folder.kind() {
            Kind::Mail => {
                if folder.ftype != FT_USER_MAIL {
                    bail!("system folders cannot be renamed");
                }
                let c = self.imap().await?;
                let list = c.list().await?;
                let delim = list.iter().find_map(|b| b.delimiter).unwrap_or('/');
                let enc = imap::utf7_encode(name);
                let full = match new_parent.filter(|p| p.kind() == Kind::Mail) {
                    Some(p) => format!("{}{delim}{enc}", p.path()),
                    None => format!("{}{enc}", self.settings.imap.folder_prefix),
                };
                let c = self.imap().await?;
                c.rename(folder.path(), &full).await?;
                Ok(BFolder {
                    id: format!("m:{full}"),
                    parent: new_parent.map(|p| p.id.clone()),
                    name: name.to_string(),
                    ftype: folder.ftype,
                })
            }
            k => {
                let c = self.dav_for(k)?;
                c.rename(&dav::encode_path(folder.path()), name).await?;
                let mut f = folder.clone();
                f.name = name.to_string();
                Ok(f)
            }
        }
    }

    pub async fn delete_folder(&mut self, folder: &BFolder) -> Result<()> {
        self.invalidate_folders();
        match folder.kind() {
            Kind::Mail => {
                if folder.ftype != FT_USER_MAIL {
                    bail!("system folders cannot be deleted");
                }
                self.imap().await?.delete(folder.path()).await
            }
            k => {
                if matches!(folder.ftype, FT_CALENDAR | FT_CONTACTS | FT_TASKS) {
                    bail!("default folders cannot be deleted");
                }
                let c = self.dav_for(k)?;
                c.delete(&dav::encode_path(folder.path()), None).await
            }
        }
    }

    // -------------------------------------------------------------- search helpers

    pub async fn mail_search(
        &mut self,
        folder: &BFolder,
        text: &str,
        since: Option<DateTime<Utc>>,
    ) -> Result<Vec<u32>> {
        let c = self.imap().await?;
        c.select(folder.path()).await?;
        let extra = since
            .map(|d| format!("SINCE {} ", d.format("%d-%b-%Y")))
            .unwrap_or_default();
        if text.trim().is_empty() {
            return c.uid_search(&format!("{extra}ALL")).await;
        }
        c.uid_search_text("TEXT", text, &extra).await
    }

    pub async fn close(mut self) {
        if let Some(c) = self.imap.take() {
            self.pool
                .put(self.pool_key, c, self.settings.imap.pool_max_per_user);
        }
    }

    pub fn smtp_settings(&self) -> &crate::config::SmtpSettings {
        &self.settings.smtp
    }
}

fn filter_cols(cols: Vec<dav::Collection>, inc: &str, exc: &str) -> Vec<dav::Collection> {
    let inc = (!inc.is_empty())
        .then(|| regex::Regex::new(inc).ok())
        .flatten();
    let exc = (!exc.is_empty())
        .then(|| regex::Regex::new(exc).ok())
        .flatten();
    cols.into_iter()
        .filter(|c| inc.as_ref().map(|r| r.is_match(&c.href)).unwrap_or(true))
        .filter(|c| !exc.as_ref().map(|r| r.is_match(&c.href)).unwrap_or(false))
        .collect()
}

fn pick_default(
    cols: &[dav::Collection],
    wanted: &str,
    ok: impl Fn(&dav::Collection) -> bool,
) -> Option<usize> {
    if !wanted.is_empty() {
        if let Some(i) = cols.iter().position(|c| {
            ok(c) && (dav::last_segment(&c.href) == wanted || c.display_name == wanted)
        }) {
            return Some(i);
        }
    }
    cols.iter().position(ok)
}

pub fn mail_fingerprint(flags: &[String]) -> String {
    let mut s = String::new();
    let has = |f: &str| flags.iter().any(|x| x.eq_ignore_ascii_case(f));
    if has("\\Seen") {
        s.push('S');
    }
    if has("\\Flagged") {
        s.push('F');
    }
    if has("\\Answered") {
        s.push('A');
    }
    if has("$Forwarded") || has("Forwarded") {
        s.push('W');
    }
    if s.is_empty() {
        s.push('-');
    }
    s
}

/// Compress a sorted uid list into an IMAP sequence set.
pub fn uid_set(uids: &[u32]) -> String {
    let mut out = String::new();
    let mut i = 0;
    while i < uids.len() {
        let start = uids[i];
        let mut end = start;
        while i + 1 < uids.len() && uids[i + 1] == end + 1 {
            i += 1;
            end = uids[i];
        }
        if !out.is_empty() {
            out.push(',');
        }
        if start == end {
            out.push_str(&start.to_string());
        } else {
            out.push_str(&format!("{start}:{end}"));
        }
        i += 1;
    }
    out
}

pub fn primary_email(s: &Settings, login: &str) -> String {
    let e = expand_user_template(&s.general.email_template, login, &s.general.default_domain);
    if e.contains('@') {
        e
    } else if !s.general.default_domain.is_empty() {
        format!("{e}@{}", s.general.default_domain)
    } else {
        e
    }
}

/// Validate backend connectivity for the panel (optionally with credentials).
pub async fn test_imap(s: &Settings, login: &str, pass: &str) -> Result<String> {
    let t = Instant::now();
    let mut c = ImapConn::connect(&s.imap).await.context("connect")?;
    let caps = c.caps.join(" ");
    if !login.is_empty() {
        if !c.login(login, pass).await? {
            bail!("connected, but login was rejected");
        }
        let n = c.list().await?.len();
        c.logout().await;
        return Ok(format!(
            "OK in {} ms, login OK, {n} folders. Capabilities: {caps}",
            t.elapsed().as_millis()
        ));
    }
    c.logout().await;
    Ok(format!(
        "OK in {} ms. Capabilities: {caps}",
        t.elapsed().as_millis()
    ))
}

pub async fn test_dav(s: &Settings, kind: DavKind, login: &str, pass: &str) -> Result<String> {
    let (base, path, verify, timeout) = match kind {
        DavKind::Calendar => (
            &s.caldav.base_url,
            &s.caldav.path,
            s.caldav.verify_tls,
            s.caldav.timeout_secs,
        ),
        DavKind::AddressBook => (
            &s.carddav.base_url,
            &s.carddav.path,
            s.carddav.verify_tls,
            s.carddav.timeout_secs,
        ),
    };
    let http = DavClient::build_http(verify, timeout)?;
    let c = DavClient::new(http, base, login, pass)?;
    let home = dav::encode_path(&expand_user_template(
        path,
        login,
        &s.general.default_domain,
    ));
    let cols = c.collections(&home, kind).await?;
    Ok(format!(
        "OK: {} collection(s): {}",
        cols.len(),
        cols.iter()
            .map(|c| c.display_name.clone())
            .collect::<Vec<_>>()
            .join(", ")
    ))
}

#[cfg(test)]
mod tests {
    #[test]
    fn uidset() {
        assert_eq!(super::uid_set(&[1, 2, 3, 5, 7, 8]), "1:3,5,7:8");
    }
}
