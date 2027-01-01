//! Exchange ActiveSync HTTP endpoint (`/Microsoft-Server-ActiveSync`).

pub mod convert;
pub mod folders;
pub mod itemops;
pub mod login;
pub mod mailcmd;
pub mod misc;
pub mod ping;
pub mod provision;
pub mod state;
pub mod sync;

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Instant;

use axum::body::Body;
use axum::extract::{ConnectInfo, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use base64::Engine;

use crate::app::App;
use crate::backend::Session;
use crate::config::{LoginFormat, Settings};
use crate::db::{self, Device};
use crate::metrics::{ActiveRequest, Event};
use crate::util::{self, now};
use crate::wbxml::{self, Element};

pub const SUPPORTED_VERSIONS: &[&str] = &["2.5", "12.0", "12.1", "14.0", "14.1"];
pub const COMMANDS: &str = "Sync,SendMail,SmartForward,SmartReply,GetAttachment,GetHierarchy,FolderSync,FolderCreate,FolderDelete,FolderUpdate,MoveItems,GetItemEstimate,MeetingResponse,Search,Settings,Ping,ItemOperations,Provision,ResolveRecipients,ValidateCert";

#[derive(Debug, Clone, Default)]
pub struct EasRequest {
    pub cmd: String,
    pub user: String,
    pub device_id: String,
    pub device_type: String,
    pub version: String,
    pub policy_key: Option<u32>,
    pub attachment_name: Option<String>,
    pub collection_id: Option<String>,
    pub item_id: Option<String>,
    pub long_id: Option<String>,
    pub parent_id: Option<String>,
    pub occurrence: Option<String>,
    pub save_in_sent: bool,
    pub accept_multipart: bool,
    pub user_agent: String,
    pub content_type: String,
}

impl EasRequest {
    /// Protocol version as integer: 25, 120, 121, 140, 141.
    pub fn ver(&self) -> u32 {
        match self.version.as_str() {
            "2.5" => 25,
            "12.0" => 120,
            "12.1" => 121,
            "14.0" => 140,
            "14.1" => 141,
            "16.0" => 160,
            "16.1" => 161,
            _ => 25,
        }
    }
}

const BASE64_COMMANDS: &[(u8, &str)] = &[
    (0, "Sync"),
    (1, "SendMail"),
    (2, "SmartForward"),
    (3, "SmartReply"),
    (4, "GetAttachment"),
    (9, "FolderSync"),
    (10, "FolderCreate"),
    (11, "FolderDelete"),
    (12, "FolderUpdate"),
    (13, "MoveItems"),
    (14, "GetItemEstimate"),
    (15, "MeetingResponse"),
    (16, "Search"),
    (17, "Settings"),
    (18, "Ping"),
    (19, "ItemOperations"),
    (20, "Provision"),
    (21, "ResolveRecipients"),
    (22, "ValidateCert"),
];

pub fn parse_request(uri: &Uri, headers: &HeaderMap) -> Result<EasRequest, &'static str> {
    let q = uri.query().unwrap_or("");
    let h = |n: &str| {
        headers
            .get(n)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .trim()
            .to_string()
    };
    let mut r = EasRequest {
        user_agent: util::truncate_bytes(&h("user-agent"), 300).to_string(),
        content_type: h("content-type"),
        ..Default::default()
    };
    if q.contains("Cmd=") || q.contains("DeviceId=") || q.is_empty() {
        for (k, v) in url::form_urlencoded::parse(q.as_bytes()) {
            let v = v.to_string();
            match k.as_ref() {
                "Cmd" => r.cmd = v,
                "User" => r.user = v,
                "DeviceId" => r.device_id = v,
                "DeviceType" => r.device_type = v,
                "AttachmentName" => r.attachment_name = Some(v),
                "CollectionId" => r.collection_id = Some(v),
                "ItemId" => r.item_id = Some(v),
                "LongId" => r.long_id = Some(v),
                "ParentId" => r.parent_id = Some(v),
                "Occurrence" => r.occurrence = Some(v),
                "SaveInSent" => r.save_in_sent = v.eq_ignore_ascii_case("T"),
                _ => {}
            }
        }
        r.version = h("ms-asprotocolversion");
        let pk = h("x-ms-policykey");
        if !pk.is_empty() {
            r.policy_key = pk.parse().ok();
        }
        r.accept_multipart = h("ms-asacceptmultipart").eq_ignore_ascii_case("T");
    } else {
        // base64 encoded query (MS-ASHTTP 2.2.1.1.1.1)
        let raw = percent_encoding::percent_decode_str(q)
            .decode_utf8_lossy()
            .into_owned();
        let b = base64::engine::general_purpose::STANDARD
            .decode(raw.trim())
            .map_err(|_| "invalid base64 query")?;
        struct Cur<'a> {
            b: &'a [u8],
            p: usize,
        }
        impl<'a> Cur<'a> {
            fn byte(&mut self) -> Result<u8, &'static str> {
                let v = *self.b.get(self.p).ok_or("truncated query")?;
                self.p += 1;
                Ok(v)
            }
            fn take(&mut self, n: usize) -> Result<&'a [u8], &'static str> {
                let s = self.b.get(self.p..self.p + n).ok_or("truncated query")?;
                self.p += n;
                Ok(s)
            }
        }
        let mut c = Cur { b: &b, p: 0 };
        let ver = c.byte()?;
        r.version = format!("{}.{}", ver / 10, ver % 10);
        let code = c.byte()?;
        r.cmd = BASE64_COMMANDS
            .iter()
            .find(|(cc, _)| *cc == code)
            .map(|(_, n)| n.to_string())
            .ok_or("unknown command code")?;
        let _locale = c.take(2)?;
        let dlen = c.byte()? as usize;
        let dev = c.take(dlen)?;
        r.device_id = if dev.iter().all(|x| x.is_ascii_graphic()) {
            String::from_utf8_lossy(dev).into_owned()
        } else {
            hex::encode(dev)
        };
        let pklen = c.byte()? as usize;
        let pk = c.take(pklen)?;
        if pklen == 4 {
            r.policy_key = Some(u32::from_le_bytes([pk[0], pk[1], pk[2], pk[3]]));
        }
        let tlen = c.byte()? as usize;
        r.device_type = String::from_utf8_lossy(c.take(tlen)?).into_owned();
        while c.p + 1 < c.b.len() {
            let tag = c.byte()?;
            let len = c.byte()? as usize;
            let val = c.take(len)?;
            let sv = String::from_utf8_lossy(val).into_owned();
            match tag {
                0 => r.attachment_name = Some(sv),
                1 => r.collection_id = Some(sv),
                3 => r.item_id = Some(sv),
                4 => r.long_id = Some(sv),
                5 => r.parent_id = Some(sv),
                6 => r.occurrence = Some(sv),
                7 => {
                    let o = val.first().copied().unwrap_or(0);
                    r.save_in_sent = o & 0x01 != 0;
                    r.accept_multipart = o & 0x02 != 0;
                }
                8 => r.user = sv,
                _ => {}
            }
        }
    }
    if r.version.is_empty() {
        r.version = "2.5".into();
    }
    Ok(r)
}

fn valid_device_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

fn valid_device_type(s: &str) -> bool {
    s.len() <= 64 && s.chars().all(|c| c.is_ascii_graphic())
}

/// Determine the real client IP honouring trusted proxies.
pub fn client_ip(peer: SocketAddr, headers: &HeaderMap, s: &Settings) -> IpAddr {
    let peer_ip = util::normalize(peer.ip());
    if !util::ip_in_any(&peer_ip, &s.security.trusted_proxies) {
        return peer_ip;
    }
    // A proxy may append a second header line instead of extending the first one; only the
    // last entries are trustworthy, so all lines have to be read in order.
    let all: Vec<&str> = headers
        .get_all(s.security.real_ip_header.as_str())
        .iter()
        .map(|v| v.to_str().unwrap_or("invalid"))
        .flat_map(|v| v.split(','))
        .collect();
    // walk right-to-left skipping trusted proxies
    for part in all.into_iter().rev() {
        let part = part.trim();
        let Some(ip) = part
            .parse::<IpAddr>()
            .ok()
            .or_else(|| part.parse::<SocketAddr>().ok().map(|a| a.ip()))
        else {
            // everything left of an unreadable entry was supplied by the client
            break;
        };
        let ip = util::normalize(ip);
        if !util::ip_in_any(&ip, &s.security.trusted_proxies) {
            return ip;
        }
    }
    peer_ip
}

/// Parse `Authorization: Basic` and normalise the login according to settings.
pub fn basic_auth(headers: &HeaderMap, s: &Settings) -> Option<(String, String)> {
    let v = headers.get("authorization")?.to_str().ok()?;
    let (scheme, data) = v.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("basic") {
        return None;
    }
    let dec = base64::engine::general_purpose::STANDARD
        .decode(data.trim())
        .ok()?;
    let dec = String::from_utf8(dec).ok()?;
    let (user, pass) = dec.split_once(':')?;
    let login = normalize_login(user, s)?;
    if pass.is_empty() || pass.len() > 1024 {
        return None;
    }
    Some((login, pass.to_string()))
}

pub fn normalize_login(user: &str, s: &Settings) -> Option<String> {
    let mut u = user.trim().to_string();
    if let Some((_, rest)) = u.split_once('\\') {
        u = rest.to_string();
    }
    let u = match s.general.login_format {
        LoginFormat::AsGiven => u,
        LoginFormat::LocalPart => u.split('@').next().unwrap_or("").to_string(),
        LoginFormat::FullEmail => {
            if u.contains('@') || s.general.default_domain.is_empty() {
                u
            } else {
                format!("{u}@{}", s.general.default_domain)
            }
        }
    };
    let u = u.to_lowercase();
    util::valid_login(&u).then_some(u)
}

/// Access policy checks shared by EAS and Autodiscover.
pub fn user_allowed(login: &str, s: &Settings) -> bool {
    let sec = &s.security;
    let login = s.canonical_login(login);
    let listed = |list: &[String]| {
        list.iter()
            .any(|b| s.canonical_login(b.trim()).eq_ignore_ascii_case(&login))
    };
    if listed(&sec.blocked_users) {
        return false;
    }
    if !sec.allowed_users.is_empty() && !listed(&sec.allowed_users) {
        return false;
    }
    if !s.general.allowed_domains.is_empty() {
        let dom = login
            .rsplit_once('@')
            .map(|(_, d)| d)
            .unwrap_or(&s.general.default_domain);
        if !s
            .general
            .allowed_domains
            .iter()
            .any(|d| d.eq_ignore_ascii_case(dom))
        {
            return false;
        }
    }
    true
}

/// 429 with Retry-After.
pub fn too_many(until: i64) -> Response {
    let mut r = (StatusCode::TOO_MANY_REQUESTS, "Too many failed logins").into_response();
    if let Ok(v) = HeaderValue::from_str(&(until - now()).max(1).to_string()) {
        r.headers_mut().insert("Retry-After", v);
    }
    r
}

pub enum Reply {
    Wbxml(Element),
    Raw(&'static str, Vec<u8>),
    Empty,
    Status(StatusCode),
}

pub struct Ctx {
    pub app: Arc<App>,
    pub s: Arc<Settings>,
    pub req: EasRequest,
    pub dev: Device,
    pub sess: Session,
    pub ip: String,
    pub items_out: u64,
    pub items_in: u64,
    pub status: String,
    pub debug: bool,
    /// Heartbeat of a hanging Ping/Sync (seconds), shared with the abort guard.
    pub heartbeat: Arc<std::sync::atomic::AtomicU64>,
}

impl Ctx {
    pub fn ping_key(&self) -> String {
        format!("{}\u{0}{}", self.req.device_id, self.sess.login)
    }

    pub fn user(&self) -> &str {
        &self.sess.login
    }
}

fn unauthorized() -> Response {
    let mut r = (StatusCode::UNAUTHORIZED, "Access denied").into_response();
    r.headers_mut().insert(
        "WWW-Authenticate",
        HeaderValue::from_static("Basic realm=\"ActiveSync\""),
    );
    r
}

fn server_headers(r: &mut Response, s: &Settings) {
    let h = r.headers_mut();
    h.insert("MS-Server-ActiveSync", HeaderValue::from_static("14.1"));
    h.insert("Cache-Control", HeaderValue::from_static("private"));
    let _ = s;
}

fn versions(s: &Settings) -> String {
    let max = s.general.max_protocol.as_str();
    let idx = SUPPORTED_VERSIONS
        .iter()
        .position(|v| *v == max)
        .unwrap_or(SUPPORTED_VERSIONS.len() - 1);
    SUPPORTED_VERSIONS[..=idx].join(",")
}

/// Axum handler for the ActiveSync endpoint.
pub async fn handler(
    State(app): State<Arc<App>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let s = app.settings();
    let ip = client_ip(peer, &headers, &s);
    let ip_s = ip.to_string();
    if !s.security.eas_allowed_networks.is_empty()
        && !util::ip_in_any(&ip, &s.security.eas_allowed_networks)
    {
        tracing::warn!(ip = %ip_s, "ActiveSync request from network that is not allowed");
        return (StatusCode::FORBIDDEN, "Forbidden").into_response();
    }
    if method == Method::GET {
        let mut r = (
            StatusCode::OK,
            [("Content-Type", "text/html; charset=utf-8")],
            "<!doctype html><title>ActiveSync</title><p>This is an Exchange ActiveSync endpoint and can only be accessed by ActiveSync-capable devices.</p>",
        )
            .into_response();
        server_headers(&mut r, &s);
        return r;
    }
    if method != Method::POST && method != Method::OPTIONS {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }

    // ---- authentication
    let Some((login, password)) = basic_auth(&headers, &s) else {
        return unauthorized();
    };
    if !user_allowed(&login, &s) {
        tracing::warn!(user = %login, ip = %ip_s, "ActiveSync access denied by policy");
        return (StatusCode::FORBIDDEN, "Forbidden").into_response();
    }
    let unavailable = |secs: u64| {
        let mut r = (StatusCode::SERVICE_UNAVAILABLE, "Backend unavailable").into_response();
        if let Ok(v) = HeaderValue::from_str(&secs.to_string()) {
            r.headers_mut().insert("Retry-After", v);
        }
        r
    };
    let logins = [login.clone()];
    let sess = match login::verify(&app, &s, &logins, &password, &ip, "activesync").await {
        login::Outcome::Accepted(_, sess) => *sess,
        login::Outcome::Denied => return unauthorized(),
        login::Outcome::Locked(until) => {
            app.metrics.auth_failure();
            return too_many(until);
        }
        login::Outcome::Busy => return unavailable(5),
        login::Outcome::Unavailable(e) => {
            tracing::error!(user = %login, "backend unavailable during authentication: {e:#}");
            return unavailable(s.sync.retry_after_secs);
        }
    };
    let pool_key = sess.pool_key();

    if method == Method::OPTIONS {
        let mut r = StatusCode::OK.into_response();
        server_headers(&mut r, &s);
        let h = r.headers_mut();
        h.insert(
            "MS-ASProtocolVersions",
            HeaderValue::from_str(&versions(&s)).unwrap(),
        );
        h.insert("MS-ASProtocolCommands", HeaderValue::from_static(COMMANDS));
        h.insert("Allow", HeaderValue::from_static("OPTIONS,POST"));
        h.insert("Public", HeaderValue::from_static("OPTIONS,POST"));
        sess.close().await;
        return r;
    }

    // ---- request
    let req = match parse_request(&uri, &headers) {
        Ok(r) => r,
        Err(e) => {
            tracing::info!(ip = %ip_s, "bad ActiveSync request: {e}");
            return (StatusCode::BAD_REQUEST, e).into_response();
        }
    };
    let mut req = req;
    if !COMMANDS.split(',').any(|c| c == req.cmd) {
        req.cmd = "Unknown".into();
    }
    if !valid_device_id(&req.device_id)
        || !valid_device_type(&req.device_type)
        || req.cmd.is_empty()
    {
        return (StatusCode::BAD_REQUEST, "Missing or invalid parameters").into_response();
    }
    let blocked_type = s.security.blocked_device_types.iter().any(|b| {
        let b = b.to_lowercase();
        !b.is_empty()
            && (req.device_type.to_lowercase().contains(&b)
                || req.user_agent.to_lowercase().contains(&b))
    });
    if blocked_type {
        tracing::warn!(user = %login, device = %req.device_id, "device type blocked by policy");
        return (StatusCode::FORBIDDEN, "Device type not allowed").into_response();
    }

    let max_body = s
        .sync
        .max_request_mb
        .saturating_mul(1024 * 1024)
        .min(usize::MAX as u64) as usize;
    let body = match util::read_body(body, max_body, std::time::Duration::from_secs(900)).await {
        Ok(b) => b,
        Err(code) => return code.into_response(),
    };

    let (dev, created) = match db::device_get_or_create(
        &app.db,
        &req.device_id,
        &login,
        &req.device_type,
        &req.user_agent,
        !s.security.require_device_approval,
    )
    .await
    {
        Ok(d) => d,
        Err(e) => {
            tracing::error!("database error: {e:#}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    if created {
        tracing::info!(user = %login, device = %req.device_id, kind = %req.device_type, "new device registered");
        db::audit(
            &app.db,
            &login,
            "device_new",
            &req.device_id,
            &ip_s,
            &req.user_agent,
        )
        .await;
    }
    if dev.blocked != 0 {
        return (StatusCode::FORBIDDEN, "Device blocked").into_response();
    }
    // `jan` and `jan@default-domain` are the same mailbox: a block or wipe of one counts for both
    if let Some(alias) = s.login_alias(&login) {
        match db::device_get(&app.db, &req.device_id, &alias).await {
            Ok(Some(a)) if a.blocked != 0 || db::wipe_pending(a.wipe_status) => {
                tracing::warn!(user = %login, device = %req.device_id, alias = %alias, "device is blocked or being wiped under the other form of this login");
                return (StatusCode::FORBIDDEN, "Device blocked").into_response();
            }
            Ok(_) => {}
            Err(e) => {
                tracing::error!("database error: {e:#}");
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            }
        }
    }
    if dev.approved == 0 {
        tracing::info!(user = %login, device = %req.device_id, "device awaiting approval");
        return (
            StatusCode::FORBIDDEN,
            "Device awaiting administrator approval",
        )
            .into_response();
    }
    let _ = db::device_touch(
        &app.db,
        dev.id,
        &ip_s,
        &req.cmd,
        &req.version,
        &req.user_agent,
        &req.device_type,
    )
    .await;

    let debug = s.logging.log_wbxml
        || s.logging
            .debug_users
            .iter()
            .any(|u| u.eq_ignore_ascii_case(&login));
    let started = Instant::now();
    let active_id = app.metrics.begin(ActiveRequest {
        id: 0,
        user: login.clone(),
        device_id: req.device_id.clone(),
        device_type: req.device_type.clone(),
        command: req.cmd.clone(),
        ip: ip_s.clone(),
        started: now(),
        version: req.version.clone(),
    });

    let mut guard = RequestGuard {
        app: app.clone(),
        active_id,
        started,
        heartbeat: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        template: Some(Event {
            ts: 0,
            user: login.clone(),
            device_id: req.device_id.clone(),
            device_type: req.device_type.clone(),
            command: req.cmd.clone(),
            ip: ip_s.clone(),
            http: 499,
            status: String::new(),
            ms: 0,
            bytes_in: body.len() as u64,
            bytes_out: 0,
            items_out: 0,
            items_in: 0,
        }),
    };

    let mut ctx = Ctx {
        app: app.clone(),
        s: s.clone(),
        req: req.clone(),
        dev,
        sess,
        ip: ip_s.clone(),
        items_out: 0,
        items_in: 0,
        status: String::new(),
        debug,
        heartbeat: guard.heartbeat.clone(),
    };
    // A new request from the device ends its hanging Ping/Sync.
    if ctx.req.cmd != "Ping" && ctx.req.cmd != "Sync" {
        app.metrics.ping_interrupt(&ctx.ping_key());
    }

    let reply = dispatch(&mut ctx, &body).await;
    let (mut resp, http, out_len) = match reply {
        Ok(Reply::Wbxml(el)) => {
            if ctx.debug {
                tracing::info!(user = %login, cmd = %req.cmd, "response:\n{}", el.to_xml());
            }
            let bytes = wbxml::encode(&el);
            let n = bytes.len();
            let mut r = Response::new(Body::from(bytes));
            r.headers_mut().insert(
                "Content-Type",
                HeaderValue::from_static("application/vnd.ms-sync.wbxml"),
            );
            (r, 200u16, n)
        }
        Ok(Reply::Raw(ct, bytes)) => {
            let n = bytes.len();
            let mut r = Response::new(Body::from(bytes));
            r.headers_mut()
                .insert("Content-Type", HeaderValue::from_static(ct));
            (r, 200, n)
        }
        Ok(Reply::Empty) => (StatusCode::OK.into_response(), 200, 0),
        Ok(Reply::Status(code)) => (code.into_response(), code.as_u16(), 0),
        Err(e) => {
            tracing::error!(user = %login, device = %req.device_id, cmd = %req.cmd, "request failed: {e:#}");
            ctx.status = format!("error: {e}");
            let mut r = StatusCode::INTERNAL_SERVER_ERROR.into_response();
            if e.to_string().contains("IMAP authentication failed") {
                // the password was changed or the account disabled since it was verified
                app.auth.uncache(&pool_key);
                app.pool.remove(&pool_key);
                r = unauthorized();
            } else if e.to_string().contains("IMAP") || e.to_string().contains("connect") {
                r = StatusCode::SERVICE_UNAVAILABLE.into_response();
                if let Ok(v) = HeaderValue::from_str(&s.sync.retry_after_secs.to_string()) {
                    r.headers_mut().insert("Retry-After", v);
                }
            }
            let code = r.status().as_u16();
            (r, code, 0)
        }
    };
    server_headers(&mut resp, &s);
    let ms = started.elapsed().as_millis() as u64;
    if ms > 5000 && req.cmd != "Ping" && req.cmd != "Sync" {
        tracing::info!(user = %login, cmd = %req.cmd, ms, "slow request");
    }
    guard.finish(Event {
        ts: now(),
        user: login.clone(),
        device_id: req.device_id.clone(),
        device_type: req.device_type.clone(),
        command: req.cmd.clone(),
        ip: ip_s,
        http,
        status: if ctx.status.is_empty() {
            "ok".into()
        } else {
            ctx.status.clone()
        },
        ms,
        bytes_in: body.len() as u64,
        bytes_out: out_len as u64,
        items_out: ctx.items_out,
        items_in: ctx.items_in,
    });
    ctx.sess.close().await;
    resp
}

/// Records a request even when its future is dropped before completion: the client or
/// a reverse proxy closed the connection (for Ping typically a proxy timeout shorter than
/// the heartbeat). Without it such requests would vanish from the panel.
struct RequestGuard {
    app: Arc<App>,
    active_id: u64,
    started: Instant,
    heartbeat: Arc<std::sync::atomic::AtomicU64>,
    template: Option<Event>,
}

impl RequestGuard {
    fn finish(&mut self, ev: Event) {
        self.template = None;
        self.app.metrics.end(self.active_id, ev);
    }
}

impl Drop for RequestGuard {
    fn drop(&mut self) {
        let Some(mut ev) = self.template.take() else {
            return;
        };
        let held = self.started.elapsed();
        ev.ts = now();
        ev.ms = held.as_millis() as u64;
        ev.status = format!(
            "aborted after {}s (connection closed by client or proxy)",
            held.as_secs()
        );
        let hanging = ev.command == "Ping" || ev.command == "Sync";
        let heartbeat = self.heartbeat.load(std::sync::atomic::Ordering::Relaxed);
        if hanging && heartbeat > 0 && held.as_secs() >= 5 {
            self.app.metrics.ping_aborted(held.as_secs(), heartbeat);
            tracing::warn!(
                user = %ev.user, device = %ev.device_id, cmd = %ev.command,
                held_secs = held.as_secs(), heartbeat,
                "request aborted before the server answered - check reverse proxy timeouts (>= heartbeat) and HTTP/3"
            );
        } else {
            tracing::info!(user = %ev.user, device = %ev.device_id, cmd = %ev.command,
                ms = ev.ms, "request aborted by client");
        }
        self.app.metrics.end(self.active_id, ev);
    }
}

fn needs_provisioning(cmd: &str) -> bool {
    !matches!(cmd, "Provision" | "Ping")
}

/// WBXML root/status for "device must provision" answers (AS 14+).
fn provision_status_reply(cmd: &str, status: u32) -> Option<Element> {
    let (root, st) = match cmd {
        "Sync" => ("AirSync:Sync", "AirSync:Status"),
        "FolderSync" => ("FolderHierarchy:FolderSync", "FolderHierarchy:Status"),
        "FolderCreate" => ("FolderHierarchy:FolderCreate", "FolderHierarchy:Status"),
        "FolderUpdate" => ("FolderHierarchy:FolderUpdate", "FolderHierarchy:Status"),
        "FolderDelete" => ("FolderHierarchy:FolderDelete", "FolderHierarchy:Status"),
        "GetItemEstimate" => ("GetItemEstimate:GetItemEstimate", "GetItemEstimate:Status"),
        "Ping" => ("Ping:Ping", "Ping:Status"),
        "ItemOperations" => ("ItemOperations:ItemOperations", "ItemOperations:Status"),
        "Settings" => ("Settings:Settings", "Settings:Status"),
        "Search" => ("Search:Search", "Search:Status"),
        "SendMail" => ("ComposeMail:SendMail", "ComposeMail:Status"),
        "SmartReply" => ("ComposeMail:SmartReply", "ComposeMail:Status"),
        "SmartForward" => ("ComposeMail:SmartForward", "ComposeMail:Status"),
        "MeetingResponse" => ("MeetingResponse:MeetingResponse", "MeetingResponse:Status"),
        "ResolveRecipients" => (
            "ResolveRecipients:ResolveRecipients",
            "ResolveRecipients:Status",
        ),
        "MoveItems" => ("Move:MoveItems", "Move:Status"),
        _ => return None,
    };
    Some(Element::new(root).with_text(st, status.to_string()))
}

async fn dispatch(ctx: &mut Ctx, body: &[u8]) -> anyhow::Result<Reply> {
    // ---- provisioning enforcement
    // A requested wipe is enforced even when provisioning is switched off.
    let wipe_pending = db::wipe_pending(ctx.dev.wipe_status);
    let enforce = ctx.s.provisioning.enabled && needs_provisioning(&ctx.req.cmd);
    if ctx.req.cmd != "Provision" && (wipe_pending || enforce) {
        let sent = ctx.req.policy_key;
        let current = ctx.dev.policy_key as u32;
        let policy_changed = !provision::policy_hash_matches(ctx);
        let ok = match sent {
            Some(k) => k != 0 && k == current && !policy_changed && !wipe_pending,
            None => ctx.s.provisioning.loose && !wipe_pending,
        };
        if !ok {
            ctx.status = "provisioning required".into();
            tracing::info!(user = %ctx.user(), device = %ctx.req.device_id, "provisioning required");
            if ctx.req.ver() >= 140 {
                let code = if wipe_pending {
                    140
                } else if sent.map(|k| k != 0).unwrap_or(false) {
                    144
                } else {
                    142
                };
                if let Some(e) = provision_status_reply(&ctx.req.cmd, code) {
                    return Ok(Reply::Wbxml(e));
                }
            }
            return Ok(Reply::Status(StatusCode::from_u16(449).unwrap()));
        }
    }

    // ---- plain-input commands (AS < 14 SendMail family uses raw MIME)
    let is_mime = ctx
        .req
        .content_type
        .to_ascii_lowercase()
        .starts_with("message/rfc822");
    let req_el = if body.is_empty() || is_mime || ctx.req.cmd == "GetAttachment" {
        None
    } else {
        match wbxml::decode(body) {
            Ok(e) => {
                if ctx.debug {
                    tracing::info!(user = %ctx.user(), cmd = %ctx.req.cmd, "request:\n{}", e.to_xml());
                }
                Some(e)
            }
            Err(err) => {
                tracing::info!(user = %ctx.user(), cmd = %ctx.req.cmd, "invalid WBXML: {err}");
                ctx.status = "invalid wbxml".into();
                return Ok(Reply::Status(StatusCode::BAD_REQUEST));
            }
        }
    };

    match ctx.req.cmd.as_str() {
        "Provision" => provision::provision(ctx, req_el).await,
        "FolderSync" => folders::folder_sync(ctx, req_el).await,
        "FolderCreate" | "FolderUpdate" | "FolderDelete" => {
            folders::folder_change(ctx, req_el).await
        }
        "GetHierarchy" => folders::get_hierarchy(ctx).await,
        "Sync" => sync::sync(ctx, req_el).await,
        "GetItemEstimate" => sync::get_item_estimate(ctx, req_el).await,
        "Ping" => ping::ping(ctx, req_el).await,
        "MoveItems" => sync::move_items(ctx, req_el).await,
        "SendMail" | "SmartReply" | "SmartForward" => mailcmd::send_mail(ctx, req_el, body).await,
        "GetAttachment" => itemops::get_attachment(ctx).await,
        "ItemOperations" => itemops::item_operations(ctx, req_el).await,
        "Settings" => misc::settings(ctx, req_el).await,
        "Search" => misc::search(ctx, req_el).await,
        "ResolveRecipients" => misc::resolve_recipients(ctx, req_el).await,
        "MeetingResponse" => mailcmd::meeting_response(ctx, req_el).await,
        "ValidateCert" => Ok(Reply::Wbxml(
            Element::new("ValidateCert:ValidateCert").with_text("ValidateCert:Status", "1"),
        )),
        other => {
            tracing::info!(cmd = other, "unsupported ActiveSync command");
            ctx.status = "not implemented".into();
            Ok(Reply::Status(StatusCode::NOT_IMPLEMENTED))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_query() {
        // version 14.1, Sync (0), locale 0x0409, devid "abc", pk 4 bytes, type "iPhone", User "jan"
        let mut b = vec![141u8, 0, 0x09, 0x04, 3];
        b.extend_from_slice(b"abc");
        b.push(4);
        b.extend_from_slice(&7u32.to_le_bytes());
        b.push(6);
        b.extend_from_slice(b"iPhone");
        b.extend_from_slice(&[8, 3]);
        b.extend_from_slice(b"jan");
        let q = base64::engine::general_purpose::STANDARD.encode(&b);
        let uri: Uri = format!("/Microsoft-Server-ActiveSync?{q}").parse().unwrap();
        let r = parse_request(&uri, &HeaderMap::new()).unwrap();
        assert_eq!(r.cmd, "Sync");
        assert_eq!(r.version, "14.1");
        assert_eq!(r.device_id, "abc");
        assert_eq!(r.policy_key, Some(7));
        assert_eq!(r.device_type, "iPhone");
        assert_eq!(r.user, "jan");
    }

    #[test]
    fn plain_query() {
        let uri: Uri = "/Microsoft-Server-ActiveSync?Cmd=FolderSync&User=jan&DeviceId=ABC123&DeviceType=Android"
            .parse()
            .unwrap();
        let mut h = HeaderMap::new();
        h.insert("MS-ASProtocolVersion", HeaderValue::from_static("14.0"));
        h.insert("X-MS-PolicyKey", HeaderValue::from_static("123"));
        let r = parse_request(&uri, &h).unwrap();
        assert_eq!(r.cmd, "FolderSync");
        assert_eq!(r.ver(), 140);
        assert_eq!(r.policy_key, Some(123));
    }

    #[test]
    fn real_ip_uses_the_last_untrusted_hop() {
        let s = Settings::default();
        let peer: SocketAddr = "127.0.0.1:1".parse().unwrap();
        let ip = |v: &[&str]| {
            let mut h = HeaderMap::new();
            for x in v {
                h.append("X-Forwarded-For", HeaderValue::from_str(x).unwrap());
            }
            client_ip(peer, &h, &s).to_string()
        };
        assert_eq!(ip(&["9.9.9.9"]), "9.9.9.9");
        assert_eq!(ip(&["1.1.1.1, 9.9.9.9"]), "9.9.9.9");
        // second header line added by the proxy
        assert_eq!(ip(&["1.1.1.1", "9.9.9.9"]), "9.9.9.9");
        assert_eq!(ip(&["9.9.9.9:4444"]), "9.9.9.9");
        // nothing left of garbage is trusted
        assert_eq!(ip(&["1.1.1.1, garbage"]), "127.0.0.1");
    }

    #[test]
    fn access_lists_know_both_login_forms() {
        let mut s = Settings::default();
        s.general.default_domain = "firma.pl".into();
        s.security.blocked_users = vec!["jan@firma.pl".into(), "ewa".into()];
        assert!(!user_allowed("jan", &s) && !user_allowed("jan@firma.pl", &s));
        assert!(!user_allowed("ewa@firma.pl", &s));
        assert!(user_allowed("jan@inna.pl", &s));
    }

    #[test]
    fn login_formats() {
        let mut s = Settings::default();
        s.general.default_domain = "firma.pl".into();
        s.general.login_format = LoginFormat::FullEmail;
        assert_eq!(normalize_login("DOM\\Jan", &s).unwrap(), "jan@firma.pl");
        s.general.login_format = LoginFormat::LocalPart;
        assert_eq!(normalize_login("jan@firma.pl", &s).unwrap(), "jan");
        assert!(normalize_login("a b", &s).is_none());
    }
}
