//! Administration panel: authentication, JSON API, live events (SSE), Prometheus metrics.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use argon2::password_hash::{
    rand_core::OsRng, PasswordHash, PasswordHasher, PasswordVerifier, SaltString,
};
use argon2::Argon2;
use axum::body::Body;
use axum::extract::{ConnectInfo, Path, Query, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::stream::Stream;
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::Row;

use crate::app::App;
use crate::backend::dav::DavKind;
use crate::db::{self, DeviceField};
use crate::metrics::{Limit, Reserve};
use crate::util::{self, now, sha256_hex};

const SESSION_COOKIE: &str = "ap_session";

// ------------------------------------------------------------------ static assets

const INDEX_HTML: &str = include_str!("../web/index.html");
const APP_JS: &str = include_str!("../web/app.js");
const STYLE_CSS: &str = include_str!("../web/style.css");
const FAVICON: &str = include_str!("../web/favicon.svg");

fn asset(ct: &'static str, body: &'static str) -> Response {
    let mut r = Response::new(Body::from(body));
    r.headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(ct));
    r.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    r
}

// ------------------------------------------------------------------ password helpers

pub fn hash_password(pw: &str) -> anyhow::Result<String> {
    let salt = SaltString::generate(&mut OsRng);
    Argon2::default()
        .hash_password(pw.as_bytes(), &salt)
        .map(|h| h.to_string())
        .map_err(|e| anyhow::anyhow!("hash: {e}"))
}

pub fn verify_password(pw: &str, hash: &str) -> bool {
    PasswordHash::new(hash)
        .map(|h| Argon2::default().verify_password(pw.as_bytes(), &h).is_ok())
        .unwrap_or(false)
}

/// argon2 takes tens of milliseconds of CPU; keep it off the async worker threads.
async fn verify_password_async(pw: &str, hash: &str) -> bool {
    let (pw, hash) = (pw.to_string(), hash.to_string());
    tokio::task::spawn_blocking(move || verify_password(&pw, &hash))
        .await
        .unwrap_or(false)
}

pub fn password_ok(pw: &str) -> Result<(), &'static str> {
    if pw.chars().count() < 12 {
        return Err("Password must have at least 12 characters");
    }
    if pw.len() > 256 {
        return Err("Password too long");
    }
    Ok(())
}

fn valid_admin_name(u: &str) -> bool {
    (3..=64).contains(&u.len())
        && u.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

// ------------------------------------------------------------------ sessions

#[derive(Clone)]
struct AdminSession {
    admin_id: i64,
    username: String,
    csrf: String,
}

fn cookie_token(h: &HeaderMap) -> Option<String> {
    let c = h.get(header::COOKIE)?.to_str().ok()?;
    c.split(';').find_map(|kv| {
        let (k, v) = kv.trim().split_once('=')?;
        (k == SESSION_COOKIE && v.len() == 64 && v.chars().all(|c| c.is_ascii_hexdigit()))
            .then(|| v.to_string())
    })
}

fn session_ttl_secs(app: &App) -> i64 {
    let s = app.settings();
    (s.panel.session_ttl_minutes.clamp(5, 525_600) as i64 * 60).min(session_max_secs(app))
}

fn session_max_secs(app: &App) -> i64 {
    app.settings().panel.session_max_hours.clamp(1, 720) as i64 * 3600
}

async fn load_session(app: &App, h: &HeaderMap) -> anyhow::Result<Option<AdminSession>> {
    let Some(tok) = cookie_token(h) else {
        return Ok(None);
    };
    let th = sha256_hex(tok.as_bytes());
    let Some(r) = sqlx::query(
        "SELECT s.admin_id, s.csrf, a.username FROM admin_sessions s JOIN admins a ON a.id = s.admin_id WHERE s.token_hash = ? AND s.expires_at > ? AND s.created_at > ?",
    )
    .bind(&th)
    .bind(now())
    .bind(now() - session_max_secs(app))
    .fetch_optional(&app.db)
    .await? else {
        return Ok(None);
    };
    let ttl = session_ttl_secs(app);
    let t = now();
    if let Err(e) =
        sqlx::query("UPDATE admin_sessions SET last_seen = ?, expires_at = ? WHERE token_hash = ?")
            .bind(t)
            .bind(t.saturating_add(ttl))
            .bind(&th)
            .execute(&app.db)
            .await
    {
        tracing::warn!("could not extend admin session: {e}");
    }
    Ok(Some(AdminSession {
        admin_id: r.get(0),
        csrf: r.get(1),
        username: r.get(2),
    }))
}

fn is_https(app: &App, peer: SocketAddr, h: &HeaderMap) -> bool {
    if app.boot.admin_tls.is_some() {
        return true;
    }
    let s = app.settings();
    let peer_ip = util::normalize(peer.ip());
    if !util::ip_in_any(&peer_ip, &s.security.trusted_proxies) {
        return false;
    }
    h.get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.eq_ignore_ascii_case("https"))
        .unwrap_or(false)
}

fn session_cookie(token: &str, secure: bool, max_age: i64) -> HeaderValue {
    let s = format!(
        "{SESSION_COOKIE}={token}; Path=/; HttpOnly; SameSite=Strict; Max-Age={max_age}{}",
        if secure { "; Secure" } else { "" }
    );
    HeaderValue::from_str(&s).unwrap()
}

fn peer_ip(app: &App, peer: SocketAddr, h: &HeaderMap) -> String {
    crate::eas::client_ip(peer, h, &app.settings()).to_string()
}

fn peer_net(app: &App, peer: SocketAddr, h: &HeaderMap) -> String {
    util::net_key(&crate::eas::client_ip(peer, h, &app.settings()))
}

/// One reserved panel login attempt (parallel guesses count towards the limit).
struct PanelAttempt {
    app: Arc<App>,
    limit: [Limit; 1],
}

impl PanelAttempt {
    #[allow(clippy::result_large_err)]
    fn start(app: &Arc<App>, key: String) -> Result<Self, Response> {
        let limit = [Limit {
            key,
            max: 5,
            window: 600,
        }];
        match app.auth.try_reserve(&limit) {
            Reserve::Granted => Ok(PanelAttempt {
                app: app.clone(),
                limit,
            }),
            _ => Err(err(
                StatusCode::TOO_MANY_REQUESTS,
                "Too many failed attempts, try again later",
            )),
        }
    }
    fn failed(&self, lockout: u64) {
        let l = &self.limit[0];
        self.app.auth.fail(&l.key, l.max, l.window, lockout);
    }
    fn succeeded(&self) {
        self.app.auth.success(&self.limit[0].key);
    }
}

impl Drop for PanelAttempt {
    fn drop(&mut self) {
        self.app.auth.release(&self.limit);
    }
}

fn err(status: StatusCode, msg: &str) -> Response {
    (status, Json(json!({ "error": msg }))).into_response()
}

// ------------------------------------------------------------------ middleware

async fn security_headers(
    State(app): State<Arc<App>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    req: Request,
    next: Next,
) -> Response {
    let s = app.settings();
    let nets = &s.panel.allowed_networks;
    if !nets.is_empty() {
        let ip = crate::eas::client_ip(peer, req.headers(), &s);
        if !util::ip_in_any(&ip, nets) {
            return StatusCode::FORBIDDEN.into_response();
        }
    }
    let mut r = next.run(req).await;
    let h = r.headers_mut();
    h.insert(
        "Content-Security-Policy",
        HeaderValue::from_static("default-src 'self'; img-src 'self' data:; style-src 'self'; script-src 'self'; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'"),
    );
    h.insert(
        "X-Content-Type-Options",
        HeaderValue::from_static("nosniff"),
    );
    h.insert("X-Frame-Options", HeaderValue::from_static("DENY"));
    h.insert("Referrer-Policy", HeaderValue::from_static("no-referrer"));
    h.insert(
        "Cross-Origin-Opener-Policy",
        HeaderValue::from_static("same-origin"),
    );
    h.insert(
        "Permissions-Policy",
        HeaderValue::from_static("camera=(), microphone=(), geolocation=()"),
    );
    r
}

/// Requires a valid session; non-GET requests also require the CSRF header.
async fn require_auth(State(app): State<Arc<App>>, mut req: Request, next: Next) -> Response {
    let sess = match load_session(&app, req.headers()).await {
        Ok(Some(sess)) => sess,
        Ok(None) => return err(StatusCode::UNAUTHORIZED, "not authenticated"),
        Err(e) => {
            tracing::error!("could not load admin session: {e}");
            return err(StatusCode::INTERNAL_SERVER_ERROR, "Database error");
        }
    };
    if req.method() != Method::GET && req.method() != Method::HEAD {
        let ok = req
            .headers()
            .get("x-csrf-token")
            .and_then(|v| v.to_str().ok())
            .map(|v| util::ct_eq(v.as_bytes(), sess.csrf.as_bytes()))
            .unwrap_or(false);
        if !ok {
            return err(StatusCode::FORBIDDEN, "CSRF token missing or invalid");
        }
    }
    req.extensions_mut().insert(sess);
    next.run(req).await
}

// ------------------------------------------------------------------ router

pub fn router(app: Arc<App>) -> Router {
    let small_body = axum::extract::DefaultBodyLimit::max(8 * 1024);
    let api = Router::new()
        .route("/api/overview", get(overview))
        .route("/api/timeseries", get(timeseries))
        .route("/api/stats/hourly", get(hourly))
        .route("/api/live", get(live))
        .route("/api/events", get(events))
        .route("/api/devices", get(devices))
        .route("/api/devices/{id}", get(device_detail))
        .route("/api/devices/{id}/{action}", post(device_action))
        .route("/api/users", get(users))
        .route("/api/users/logout", post(user_logout))
        .route("/api/settings", get(get_settings).put(put_settings))
        .route("/api/test/{what}", post(test_backend))
        .route("/api/autodiscover/check", post(autodiscover_check))
        .route("/api/autodiscover/trace", get(autodiscover_trace))
        .route("/api/logs", get(logs))
        .route("/api/audit", get(audit))
        .route("/api/lockouts", get(lockouts))
        .route("/api/lockouts/unlock", post(unlock))
        .route("/api/password", post(change_password))
        .route("/api/totp/begin", post(totp_begin))
        .route("/api/totp/enable", post(totp_enable))
        .route("/api/totp/disable", post(totp_disable))
        .route("/api/logout", post(logout))
        .route("/api/sessions/revoke-others", post(revoke_others))
        .route_layer(middleware::from_fn_with_state(app.clone(), require_auth));
    Router::new()
        .route(
            "/",
            get(|| async { asset("text/html; charset=utf-8", INDEX_HTML) }),
        )
        .route(
            "/app.js",
            get(|| async { asset("application/javascript; charset=utf-8", APP_JS) }),
        )
        .route(
            "/style.css",
            get(|| async { asset("text/css; charset=utf-8", STYLE_CSS) }),
        )
        .route(
            "/favicon.svg",
            get(|| async { asset("image/svg+xml", FAVICON) }),
        )
        .route("/api/session", get(session_info))
        .route("/api/login", post(login).layer(small_body))
        .route("/api/setup", post(setup).layer(small_body))
        .route("/metrics", get(prometheus))
        .route("/healthz", get(panel_healthz))
        .merge(api)
        .layer(middleware::from_fn_with_state(
            app.clone(),
            security_headers,
        ))
        .layer(axum::extract::DefaultBodyLimit::max(2 * 1024 * 1024))
        .with_state(app)
}

async fn panel_healthz(State(app): State<Arc<App>>) -> Response {
    match sqlx::query_scalar::<_, i64>("SELECT 1")
        .fetch_one(&app.db)
        .await
    {
        Ok(_) => "ok\n".into_response(),
        Err(_) => (StatusCode::SERVICE_UNAVAILABLE, "database unavailable\n").into_response(),
    }
}

// ------------------------------------------------------------------ auth endpoints

async fn admin_count(app: &App) -> anyhow::Result<i64> {
    Ok(sqlx::query_scalar("SELECT COUNT(*) FROM admins")
        .fetch_one(&app.db)
        .await?)
}

async fn session_info(State(app): State<Arc<App>>, headers: HeaderMap) -> Response {
    let setup = match admin_count(&app).await {
        Ok(n) => n == 0,
        Err(e) => {
            tracing::error!("could not count administrators: {e}");
            return err(StatusCode::INTERNAL_SERVER_ERROR, "Database error");
        }
    };
    match load_session(&app, &headers).await {
        Ok(Some(s)) => Json(json!({
            "totp": sqlx::query_scalar::<_, String>("SELECT totp_secret FROM admins WHERE id = ?")
                .bind(s.admin_id)
                .fetch_one(&app.db)
                .await
                .is_ok_and(|t| !t.is_empty()),
            "authenticated": true, "username": s.username, "csrf": s.csrf,
            "version": env!("CARGO_PKG_VERSION"), "setup_required": false,
            "server_name": app.settings().general.server_name,
        }))
        .into_response(),
        Ok(None) => Json(json!({
            "authenticated": false, "setup_required": setup, "version": env!("CARGO_PKG_VERSION"),
        }))
        .into_response(),
        Err(e) => {
            tracing::error!("could not load admin session: {e}");
            err(StatusCode::INTERNAL_SERVER_ERROR, "Database error")
        }
    }
}

#[derive(Deserialize)]
struct LoginReq {
    username: String,
    password: String,
    #[serde(default)]
    token: String,
    /// Two-factor code
    #[serde(default)]
    code: String,
}

async fn create_session(
    app: &App,
    admin_id: i64,
    ip: &str,
    ua: &str,
    secure: bool,
) -> anyhow::Result<Response> {
    let token = util::random_token(32);
    let csrf = util::random_token(24);
    let ttl = session_ttl_secs(app);
    let mut tx = app.db.begin().await?;
    sqlx::query(
        "INSERT INTO admin_sessions (token_hash, admin_id, csrf, created_at, expires_at, last_seen, ip, user_agent) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(sha256_hex(token.as_bytes()))
    .bind(admin_id)
    .bind(&csrf)
    .bind(now())
    .bind(now().saturating_add(ttl))
    .bind(now())
    .bind(ip)
    .bind(util::truncate_bytes(ua, 200))
    .execute(&mut *tx)
    .await?;
    let updated = sqlx::query("UPDATE admins SET last_login = ? WHERE id = ?")
        .bind(now())
        .bind(admin_id)
        .execute(&mut *tx)
        .await?;
    if updated.rows_affected() != 1 {
        anyhow::bail!("administrator no longer exists");
    }
    tx.commit().await?;
    let mut r = Json(json!({ "ok": true, "csrf": csrf })).into_response();
    r.headers_mut()
        .insert(header::SET_COOKIE, session_cookie(&token, secure, ttl));
    Ok(r)
}

async fn login(
    State(app): State<Arc<App>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(req): Json<LoginReq>,
) -> Response {
    let ip = peer_ip(&app, peer, &headers);
    let attempt =
        match PanelAttempt::start(&app, format!("panel:{}", peer_net(&app, peer, &headers))) {
            Ok(a) => a,
            Err(r) => return r,
        };
    // never store or log what an unknown client sent as a name
    let name = if valid_admin_name(&req.username) {
        req.username.as_str()
    } else {
        "(invalid)"
    };
    let row =
        match sqlx::query("SELECT id, password_hash, totp_secret FROM admins WHERE username = ?")
            .bind(name)
            .fetch_optional(&app.db)
            .await
        {
            Ok(row) => row,
            Err(e) => {
                tracing::error!("could not read administrator during login: {e}");
                return err(StatusCode::INTERNAL_SERVER_ERROR, "Database error");
            }
        };
    // constant work even for unknown users
    static DUMMY: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    let dummy =
        DUMMY.get_or_init(|| hash_password("dummy-password-for-timing").unwrap_or_default());
    let (id, hash, totp) = row
        .map(|r| {
            (
                r.get::<i64, _>(0),
                r.get::<String, _>(1),
                r.get::<String, _>(2),
            )
        })
        .unwrap_or((0, dummy.clone(), String::new()));
    let mut ok = verify_password_async(&req.password, &hash).await && id > 0;
    if ok && !totp.is_empty() {
        if req.code.trim().is_empty() {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({ "error": "Two-factor code required", "totp_required": true })),
            )
                .into_response();
        }
        ok = match consume_totp(&app, id, &totp, &req.code).await {
            Ok(v) => v,
            Err(e) => {
                tracing::error!("could not verify two-factor code: {e}");
                return err(StatusCode::INTERNAL_SERVER_ERROR, "Database error");
            }
        };
    }
    if !ok {
        attempt.failed(900);
        tracing::warn!(target: "active_push::auth", "panel login failed user={name} ip={ip}");
        db::audit(&app.db, name, "panel_login_failed", "", &ip, "").await;
        tokio::time::sleep(Duration::from_millis(400)).await;
        return err(
            StatusCode::UNAUTHORIZED,
            "Invalid username, password or code",
        );
    }
    attempt.succeeded();
    db::audit(&app.db, &req.username, "panel_login", "", &ip, "").await;
    let ua = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    create_session(&app, id, &ip, ua, is_https(&app, peer, &headers))
        .await
        .unwrap_or_else(|e| err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))
}

async fn setup(
    State(app): State<Arc<App>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(req): Json<LoginReq>,
) -> Response {
    let ip = peer_ip(&app, peer, &headers);
    let attempt =
        match PanelAttempt::start(&app, format!("setup:{}", peer_net(&app, peer, &headers))) {
            Ok(a) => a,
            Err(r) => return r,
        };
    if !valid_admin_name(&req.username) {
        return err(
            StatusCode::BAD_REQUEST,
            "Username: 3-64 characters A-Z a-z 0-9 _ . -",
        );
    }
    if let Err(e) = password_ok(&req.password) {
        return err(StatusCode::BAD_REQUEST, e);
    }
    let Ok(hash) = hash_password(&req.password) else {
        return err(StatusCode::INTERNAL_SERVER_ERROR, "hash failed");
    };

    let mut tx = match app.db.begin().await {
        Ok(tx) => tx,
        Err(e) => {
            tracing::error!("could not start setup transaction: {e}");
            return err(StatusCode::INTERNAL_SERVER_ERROR, "Database error");
        }
    };
    let count: i64 = match sqlx::query_scalar("SELECT COUNT(*) FROM admins")
        .fetch_one(&mut *tx)
        .await
    {
        Ok(n) => n,
        Err(e) => {
            tracing::error!("could not count administrators during setup: {e}");
            return err(StatusCode::INTERNAL_SERVER_ERROR, "Database error");
        }
    };
    if count > 0 {
        return err(StatusCode::CONFLICT, "Administrator already exists");
    }
    let stored: Option<(String, i64)> =
        match sqlx::query("SELECT token_hash, expires_at FROM setup_token WHERE id = 1")
            .fetch_optional(&mut *tx)
            .await
        {
            Ok(row) => row.map(|r| (r.get(0), r.get(1))),
            Err(e) => {
                tracing::error!("could not read setup token: {e}");
                return err(StatusCode::INTERNAL_SERVER_ERROR, "Database error");
            }
        };
    let valid = stored
        .map(|(h, exp)| {
            exp > now()
                && util::ct_eq(
                    h.as_bytes(),
                    sha256_hex(req.token.trim().as_bytes()).as_bytes(),
                )
        })
        .unwrap_or(false);
    if !valid {
        attempt.failed(1800);
        return err(
            StatusCode::FORBIDDEN,
            "Invalid or expired setup token (run: active-push admin setup-token)",
        );
    }

    let row = match sqlx::query("INSERT INTO admins (username, password_hash, created_at, password_changed_at) VALUES (?, ?, ?, ?) RETURNING id")
        .bind(&req.username)
        .bind(hash)
        .bind(now())
        .bind(now())
        .fetch_one(&mut *tx)
        .await
    {
        Ok(row) => row,
        Err(e) => {
            tracing::error!("could not create administrator: {e}");
            return err(StatusCode::CONFLICT, "Could not create administrator");
        }
    };
    let deleted = match sqlx::query("DELETE FROM setup_token WHERE id = 1")
        .execute(&mut *tx)
        .await
    {
        Ok(r) => r,
        Err(e) => {
            tracing::error!("could not consume setup token: {e}");
            return err(StatusCode::INTERNAL_SERVER_ERROR, "Database error");
        }
    };
    if deleted.rows_affected() != 1 {
        return err(StatusCode::CONFLICT, "Setup token was already consumed");
    }
    if let Err(e) = tx.commit().await {
        tracing::error!("could not commit administrator setup: {e}");
        return err(StatusCode::INTERNAL_SERVER_ERROR, "Database error");
    }
    attempt.succeeded();
    db::audit(
        &app.db,
        &req.username,
        "admin_created",
        "",
        &ip,
        "setup token",
    )
    .await;
    let ua = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    create_session(&app, row.get(0), &ip, ua, is_https(&app, peer, &headers))
        .await
        .unwrap_or_else(|e| err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))
}

/// Accept a code once: its time step must be newer than the last accepted one.
async fn consume_totp(app: &App, id: i64, secret: &str, code: &str) -> anyhow::Result<bool> {
    let Some(step) = crate::totp::verify(secret, code, now()) else {
        return Ok(false);
    };
    let r = sqlx::query("UPDATE admins SET totp_last = ? WHERE id = ? AND totp_last < ?")
        .bind(step)
        .bind(id)
        .bind(step)
        .execute(&app.db)
        .await?;
    Ok(r.rows_affected() == 1)
}

#[derive(Deserialize)]
struct TotpReq {
    #[serde(default)]
    password: String,
    #[serde(default)]
    code: String,
}

/// Re-check the password before the second factor is changed (stolen session).
async fn own_password_ok(app: &App, s: &AdminSession, pw: &str) -> anyhow::Result<bool> {
    let h: String = sqlx::query_scalar("SELECT password_hash FROM admins WHERE id = ?")
        .bind(s.admin_id)
        .fetch_one(&app.db)
        .await?;
    Ok(verify_password_async(pw, &h).await)
}

fn db_err(e: anyhow::Error) -> Response {
    tracing::error!("two-factor settings: {e:#}");
    err(StatusCode::INTERNAL_SERVER_ERROR, "Database error")
}

async fn totp_begin(
    State(app): State<Arc<App>>,
    axum::Extension(s): axum::Extension<AdminSession>,
    Json(req): Json<TotpReq>,
) -> Response {
    let attempt = match PanelAttempt::start(&app, format!("panel-confirm:{}", s.admin_id)) {
        Ok(a) => a,
        Err(r) => return r,
    };
    match own_password_ok(&app, &s, &req.password).await {
        Ok(true) => attempt.succeeded(),
        Ok(false) => {
            attempt.failed(900);
            return err(StatusCode::FORBIDDEN, "Current password is wrong");
        }
        Err(e) => return db_err(e),
    }
    let secret = crate::totp::new_secret();
    if let Err(e) = sqlx::query("UPDATE admins SET totp_pending = ? WHERE id = ?")
        .bind(&secret)
        .bind(s.admin_id)
        .execute(&app.db)
        .await
    {
        return db_err(e.into());
    }
    let uri = crate::totp::uri(&secret, &s.username, "ActivePush");
    Json(json!({ "secret": secret, "uri": uri })).into_response()
}

async fn totp_enable(
    State(app): State<Arc<App>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    axum::Extension(s): axum::Extension<AdminSession>,
    Json(req): Json<TotpReq>,
) -> Response {
    let pending: String = match sqlx::query_scalar("SELECT totp_pending FROM admins WHERE id = ?")
        .bind(s.admin_id)
        .fetch_one(&app.db)
        .await
    {
        Ok(p) => p,
        Err(e) => return db_err(e.into()),
    };
    let Some(step) = crate::totp::verify(&pending, &req.code, now()) else {
        return err(
            StatusCode::BAD_REQUEST,
            "The code does not match - check the time of the phone",
        );
    };
    if let Err(e) = sqlx::query(
        "UPDATE admins SET totp_secret = totp_pending, totp_pending = '', totp_last = ? WHERE id = ? AND totp_pending = ?",
    )
    .bind(step)
    .bind(s.admin_id)
    .bind(&pending)
    .execute(&app.db)
    .await
    {
        return db_err(e.into());
    }
    let ip = peer_ip(&app, peer, &headers);
    db::audit(&app.db, &s.username, "totp_enabled", "", &ip, "").await;
    Json(json!({ "ok": true })).into_response()
}

async fn totp_disable(
    State(app): State<Arc<App>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    axum::Extension(s): axum::Extension<AdminSession>,
    Json(req): Json<TotpReq>,
) -> Response {
    let attempt = match PanelAttempt::start(&app, format!("panel-confirm:{}", s.admin_id)) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let res = async {
        let secret: String = sqlx::query_scalar("SELECT totp_secret FROM admins WHERE id = ?")
            .bind(s.admin_id)
            .fetch_one(&app.db)
            .await?;
        if !own_password_ok(&app, &s, &req.password).await?
            || !consume_totp(&app, s.admin_id, &secret, &req.code).await?
        {
            return Ok(false);
        }
        sqlx::query("UPDATE admins SET totp_secret = '', totp_pending = '' WHERE id = ?")
            .bind(s.admin_id)
            .execute(&app.db)
            .await?;
        Ok::<_, anyhow::Error>(true)
    }
    .await;
    match res {
        Ok(true) => {
            attempt.succeeded();
            let ip = peer_ip(&app, peer, &headers);
            db::audit(&app.db, &s.username, "totp_disabled", "", &ip, "").await;
            Json(json!({ "ok": true })).into_response()
        }
        Ok(false) => {
            attempt.failed(900);
            err(StatusCode::FORBIDDEN, "Password or code is wrong")
        }
        Err(e) => db_err(e),
    }
}

#[derive(Deserialize)]
struct UserReq {
    username: String,
}

/// Make all devices of a mailbox prove their password again (after a password change).
async fn user_logout(
    State(app): State<Arc<App>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    axum::Extension(s): axum::Extension<AdminSession>,
    Json(req): Json<UserReq>,
) -> Response {
    let n = app.logout_user(&req.username);
    let ip = peer_ip(&app, peer, &headers);
    db::audit(&app.db, &s.username, "user_logout", &req.username, &ip, "").await;
    Json(json!({ "ok": true, "credentials": n })).into_response()
}

async fn logout(
    State(app): State<Arc<App>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    let result = if let Some(t) = cookie_token(&headers) {
        sqlx::query("DELETE FROM admin_sessions WHERE token_hash = ?")
            .bind(sha256_hex(t.as_bytes()))
            .execute(&app.db)
            .await
            .map(|_| ())
    } else {
        Ok(())
    };
    let mut r = match result {
        Ok(()) => Json(json!({"ok": true})).into_response(),
        Err(e) => {
            tracing::error!("could not revoke admin session during logout: {e}");
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not revoke session",
            )
        }
    };
    r.headers_mut().insert(
        header::SET_COOKIE,
        session_cookie("", is_https(&app, peer, &headers), 0),
    );
    r
}

#[derive(Deserialize)]
struct PwChange {
    current: String,
    new: String,
}

async fn change_password(
    State(app): State<Arc<App>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    axum::Extension(s): axum::Extension<AdminSession>,
    Json(req): Json<PwChange>,
) -> Response {
    let hash: Option<String> =
        match sqlx::query_scalar("SELECT password_hash FROM admins WHERE id = ?")
            .bind(s.admin_id)
            .fetch_optional(&app.db)
            .await
        {
            Ok(v) => v,
            Err(e) => {
                tracing::error!("could not read administrator password hash: {e}");
                return err(StatusCode::INTERNAL_SERVER_ERROR, "Database error");
            }
        };
    let attempt = match PanelAttempt::start(&app, format!("panel-confirm:{}", s.admin_id)) {
        Ok(a) => a,
        Err(r) => return r,
    };
    if !verify_password_async(&req.current, &hash.unwrap_or_default()).await {
        attempt.failed(900);
        return err(StatusCode::FORBIDDEN, "Current password is wrong");
    }
    attempt.succeeded();
    if let Err(e) = password_ok(&req.new) {
        return err(StatusCode::BAD_REQUEST, e);
    }
    let Ok(h) = hash_password(&req.new) else {
        return err(StatusCode::INTERNAL_SERVER_ERROR, "hash failed");
    };
    let Some(t) = cookie_token(&headers) else {
        return err(StatusCode::UNAUTHORIZED, "not authenticated");
    };
    let mut tx = match app.db.begin().await {
        Ok(tx) => tx,
        Err(e) => {
            tracing::error!("could not start password-change transaction: {e}");
            return err(StatusCode::INTERNAL_SERVER_ERROR, "Database error");
        }
    };
    let updated =
        sqlx::query("UPDATE admins SET password_hash = ?, password_changed_at = ? WHERE id = ?")
            .bind(h)
            .bind(now())
            .bind(s.admin_id)
            .execute(&mut *tx)
            .await;
    match updated {
        Ok(r) if r.rows_affected() == 1 => {}
        Ok(_) => return err(StatusCode::NOT_FOUND, "Administrator not found"),
        Err(e) => {
            tracing::error!("could not update administrator password: {e}");
            return err(StatusCode::INTERNAL_SERVER_ERROR, "Database error");
        }
    }
    if let Err(e) = sqlx::query("DELETE FROM admin_sessions WHERE admin_id = ? AND token_hash != ?")
        .bind(s.admin_id)
        .bind(sha256_hex(t.as_bytes()))
        .execute(&mut *tx)
        .await
    {
        tracing::error!("could not revoke old administrator sessions: {e}");
        return err(StatusCode::INTERNAL_SERVER_ERROR, "Database error");
    }
    if let Err(e) = tx.commit().await {
        tracing::error!("could not commit password change: {e}");
        return err(StatusCode::INTERNAL_SERVER_ERROR, "Database error");
    }
    db::audit(
        &app.db,
        &s.username,
        "password_changed",
        "",
        &peer_ip(&app, peer, &headers),
        "",
    )
    .await;
    Json(json!({"ok": true})).into_response()
}

async fn revoke_others(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    axum::Extension(s): axum::Extension<AdminSession>,
) -> Response {
    let Some(t) = cookie_token(&headers) else {
        return err(StatusCode::UNAUTHORIZED, "not authenticated");
    };
    match sqlx::query("DELETE FROM admin_sessions WHERE admin_id = ? AND token_hash != ?")
        .bind(s.admin_id)
        .bind(sha256_hex(t.as_bytes()))
        .execute(&app.db)
        .await
    {
        Ok(_) => Json(json!({"ok": true})).into_response(),
        Err(e) => {
            tracing::error!("could not revoke administrator sessions: {e}");
            err(StatusCode::INTERNAL_SERVER_ERROR, "Database error")
        }
    }
}

// ------------------------------------------------------------------ data endpoints

fn rss_bytes() -> u64 {
    std::fs::read_to_string("/proc/self/statm")
        .ok()
        .and_then(|s| {
            s.split_whitespace()
                .nth(1)
                .and_then(|v| v.parse::<u64>().ok())
        })
        .map(|pages| pages * 4096)
        .unwrap_or(0)
}

async fn overview(State(app): State<Arc<App>>) -> Response {
    let c = &app.metrics.c;
    let s = app.settings();
    let counts = sqlx::query(
        "SELECT COUNT(DISTINCT device_id),
                COUNT(DISTINCT CASE WHEN last_seen > ? THEN device_id END),
                COUNT(*), COUNT(DISTINCT username),
                COALESCE(SUM(CASE WHEN wipe_status IN (2, 4) THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN approved = 0 THEN 1 ELSE 0 END), 0)
         FROM devices",
    )
    .bind(now() - 86400)
    .fetch_one(&app.db)
    .await;
    let counts = match counts {
        Ok(r) => r,
        Err(e) => {
            tracing::error!("could not read overview counts: {e}");
            return err(StatusCode::INTERNAL_SERVER_ERROR, "Database error");
        }
    };
    let dev_total: i64 = counts.get(0);
    let dev_24h: i64 = counts.get(1);
    let partnerships: i64 = counts.get(2);
    let users_total: i64 = counts.get(3);
    let wipes: i64 = counts.get(4);
    let pending: i64 = counts.get(5);
    let rows = match sqlx::query(
        "SELECT device_type, COUNT(DISTINCT device_id) FROM devices GROUP BY device_type ORDER BY 2 DESC LIMIT 8",
    )
    .fetch_all(&app.db)
    .await
    {
        Ok(rows) => rows,
        Err(e) => {
            tracing::error!("could not read device types: {e}");
            return err(StatusCode::INTERNAL_SERVER_ERROR, "Database error");
        }
    };
    let mut types: Vec<(String, i64)> = rows.into_iter().map(|r| (r.get(0), r.get(1))).collect();
    types.retain(|(t, _)| !t.is_empty());
    let mut cmds: Vec<(String, crate::metrics::CmdStat)> =
        app.metrics.commands().into_iter().collect();
    cmds.sort_by_key(|c| std::cmp::Reverse(c.1.count));
    Json(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "server_name": s.general.server_name,
        "uptime": app.started.elapsed().as_secs(),
        "started": app.started_ts,
        "rss": rss_bytes(),
        "requests": c.requests.load(Ordering::Relaxed),
        "errors": c.errors.load(Ordering::Relaxed),
        "auth_failures": c.auth_failures.load(Ordering::Relaxed),
        "bytes_in": c.bytes_in.load(Ordering::Relaxed),
        "bytes_out": c.bytes_out.load(Ordering::Relaxed),
        "items_out": c.items_out.load(Ordering::Relaxed),
        "items_in": c.items_in.load(Ordering::Relaxed),
        "mails_sent": c.mails_sent.load(Ordering::Relaxed),
        "autodiscover": c.autodiscover.load(Ordering::Relaxed),
        "active_requests": app.metrics.active().len(),
        "pings": app.metrics.ping_count(),
        "aborted_pings": app.metrics.aborted_pings(),
        "devices_total": dev_total,
        "devices_24h": dev_24h,
        "devices_pending": pending,
        "wipes_pending": wipes,
        "users_total": users_total,
        "partnerships_total": partnerships,
        "db_bytes": db_size(&app.boot.data_dir, "active-push.db"),
        "wal_bytes": db_size(&app.boot.data_dir, "active-push.db-wal"),
        "users_active_15m": app.metrics.users_active(900),
        "imap_pool": app.pool.size(),
        "lockouts": app.auth.lockouts().len(),
        "device_types": types,
        "commands": cmds,
        "backends": {
            "imap": format!("{}:{}", s.imap.host, s.imap.port),
            "smtp": if s.smtp.method == crate::config::SendMethod::Sendmail { s.smtp.sendmail_path.clone() } else { format!("{}:{}", s.smtp.host, s.smtp.port) },
            "caldav": if s.caldav.enabled { s.caldav.base_url.clone() } else { String::new() },
            "carddav": if s.carddav.enabled { s.carddav.base_url.clone() } else { String::new() },
        },
        "provisioning": s.provisioning.enabled,
    }))
    .into_response()
}

#[derive(Deserialize)]
struct MinQ {
    minutes: Option<usize>,
    hours: Option<i64>,
}

async fn timeseries(State(app): State<Arc<App>>, Query(q): Query<MinQ>) -> Response {
    let n = q.minutes.unwrap_or(60).clamp(5, 1440);
    Json(app.metrics.minutes(n)).into_response()
}

async fn hourly(State(app): State<Arc<App>>, Query(q): Query<MinQ>) -> Response {
    // flush first so the current hour is visible
    app.metrics.flush_hour(&app.db).await;
    let hours = q.hours.unwrap_or(168).clamp(1, 24 * 90);
    let rows = match sqlx::query(
        "SELECT hour, requests, errors, auth_failures, bytes_in, bytes_out, items_out, items_in, mails_sent, total_ms, commands FROM stats_hourly WHERE hour >= ? ORDER BY hour",
    )
    .bind(now() - hours * 3600)
    .fetch_all(&app.db)
    .await
    {
        Ok(rows) => rows,
        Err(e) => {
            tracing::error!("could not read hourly metrics: {e}");
            return err(StatusCode::INTERNAL_SERVER_ERROR, "Database error");
        }
    };
    let v: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            json!({
                "t": r.get::<i64, _>(0), "requests": r.get::<i64, _>(1), "errors": r.get::<i64, _>(2),
                "auth_failures": r.get::<i64, _>(3), "bytes_in": r.get::<i64, _>(4), "bytes_out": r.get::<i64, _>(5),
                "items_out": r.get::<i64, _>(6), "items_in": r.get::<i64, _>(7), "mails_sent": r.get::<i64, _>(8),
                "total_ms": r.get::<i64, _>(9),
                "commands": serde_json::from_str::<Value>(&r.get::<String, _>(10)).unwrap_or(Value::Null),
            })
        })
        .collect();
    Json(v).into_response()
}

async fn live(State(app): State<Arc<App>>) -> Response {
    Json(json!({
        "active": app.metrics.active(),
        "pings": app.metrics.pings(),
        "aborted_pings": app.metrics.aborted_pings(),
        "push_watchers": app.push.watchers(),
        "push_connections": app.push.connections.load(std::sync::atomic::Ordering::Relaxed),
        "recent": app.metrics.recent(200),
        "now": now(),
    }))
    .into_response()
}

async fn events(
    State(app): State<Arc<App>>,
) -> Sse<impl Stream<Item = Result<SseEvent, Infallible>>> {
    let mut rx = app.metrics.events.subscribe();
    let shutdown = app.shutdown.clone();
    let stream = async_stream(move |tx| async move {
        loop {
            tokio::select! {
                ev = rx.recv() => match ev {
                    Ok(e) => {
                        let data = serde_json::to_string(&e).unwrap_or_default();
                        if tx.send(Ok(SseEvent::default().event("request").data(data))).await.is_err() { break; }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => break,
                },
                _ = shutdown.cancelled() => break,
            }
        }
    });
    Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
}

/// Minimal channel-backed stream helper (avoids an extra dependency).
fn async_stream<F, Fut>(f: F) -> impl Stream<Item = Result<SseEvent, Infallible>>
where
    F: FnOnce(tokio::sync::mpsc::Sender<Result<SseEvent, Infallible>>) -> Fut,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let (tx, rx) = tokio::sync::mpsc::channel(64);
    tokio::spawn(f(tx));
    futures_util::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|v| (v, rx)) })
}

async fn devices(State(app): State<Arc<App>>) -> Response {
    let pings = app.metrics.pings();
    match db::device_list(&app.db).await {
        Ok(list) => {
            let v: Vec<Value> = list
                .into_iter()
                .map(|d| {
                    let pinging = pings
                        .iter()
                        .any(|p| p.device_id == d.device_id && p.user == d.username);
                    let mut j = serde_json::to_value(&d).unwrap_or_default();
                    j["pinging"] = json!(pinging);
                    j["has_recovery_password"] = json!(!d.recovery_password.is_empty());
                    j
                })
                .collect();
            Json(v).into_response()
        }
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

async fn device_detail(State(app): State<Arc<App>>, Path(id): Path<i64>) -> Response {
    let d = match db::device_by_id(&app.db, id).await {
        Ok(Some(d)) => d,
        Ok(None) => return err(StatusCode::NOT_FOUND, "device not found"),
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    };
    let folders = match db::folder_stats(&app.db, id).await {
        Ok(v) => v,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    };
    let recent: Vec<_> = app
        .metrics
        .recent(500)
        .into_iter()
        .filter(|e| e.device_id == d.device_id && e.user == d.username)
        .take(50)
        .collect();
    let mut j = serde_json::to_value(&d).unwrap_or_default();
    j["folders"] = json!(folders);
    j["recent"] = json!(recent);
    j["has_recovery_password"] = json!(!d.recovery_password.is_empty());
    j["pinging"] = json!(app
        .metrics
        .pings()
        .iter()
        .any(|p| p.device_id == d.device_id && p.user == d.username));
    Json(j).into_response()
}

#[derive(Deserialize, Default)]
struct ActionBody {
    #[serde(default)]
    notes: String,
}

async fn device_action(
    State(app): State<Arc<App>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    axum::Extension(s): axum::Extension<AdminSession>,
    Path((id, action)): Path<(i64, String)>,
    body: Option<Json<ActionBody>>,
) -> Response {
    let d = match db::device_by_id(&app.db, id).await {
        Ok(Some(d)) => d,
        Ok(None) => return err(StatusCode::NOT_FOUND, "device not found"),
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    };
    let ip = peer_ip(&app, peer, &headers);
    let key = format!("{}\u{0}{}", d.device_id, d.username);
    let res = match action.as_str() {
        "wipe" => {
            app.metrics.ping_interrupt(&key);
            db::device_request_wipe(&app.db, id, &s.username, false).await
        }
        "cancel-wipe" => {
            db::device_set_field(
                &app.db,
                id,
                DeviceField::WipeStatus,
                Some(db::WIPE_NA),
                None,
            )
            .await
        }
        "resync" => {
            app.metrics.ping_interrupt(&key);
            db::device_reset_states(&app.db, id).await
        }
        "reprovision" => {
            app.metrics.ping_interrupt(&key);
            db::device_set_field(&app.db, id, DeviceField::PolicyKey, Some(0), None).await
        }
        "block" => {
            app.metrics.ping_interrupt(&key);
            db::device_set_field(&app.db, id, DeviceField::Blocked, Some(1), None).await
        }
        "unblock" => db::device_set_field(&app.db, id, DeviceField::Blocked, Some(0), None).await,
        "approve" => db::device_set_field(&app.db, id, DeviceField::Approved, Some(1), None).await,
        "remove" => {
            app.metrics.ping_interrupt(&key);
            db::device_delete(&app.db, id).await
        }
        "notes" => {
            let n = body.map(|b| b.0.notes).unwrap_or_default();
            db::device_set_field(
                &app.db,
                id,
                DeviceField::Notes,
                None,
                Some(util::truncate_bytes(&n, 2000)),
            )
            .await
        }
        "recovery-password" => {
            db::audit(
                &app.db,
                &s.username,
                "device_recovery_password_viewed",
                &d.device_id,
                &ip,
                &d.username,
            )
            .await;
            return Json(json!({ "password": d.recovery_password })).into_response();
        }
        _ => return err(StatusCode::BAD_REQUEST, "unknown action"),
    };
    match res {
        Ok(()) => {
            db::audit(
                &app.db,
                &s.username,
                &format!("device_{action}"),
                &d.device_id,
                &ip,
                &d.username,
            )
            .await;
            tracing::info!(admin = %s.username, device = %d.device_id, user = %d.username, "device action: {action}");
            Json(json!({"ok": true})).into_response()
        }
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

fn db_size(dir: &std::path::Path, f: &str) -> u64 {
    std::fs::metadata(dir.join(f)).map(|m| m.len()).unwrap_or(0)
}

async fn users(State(app): State<Arc<App>>) -> Response {
    let rows = sqlx::query(
        "SELECT d.username, COUNT(*), MAX(d.last_seen), SUM(d.requests), SUM(CASE WHEN d.blocked = 1 THEN 1 ELSE 0 END),
                GROUP_CONCAT(DISTINCT COALESCE(NULLIF(d.friendly_name, ''), NULLIF(d.model, ''), d.device_type)),
                (SELECT GROUP_CONCAT(DISTINCT o.username) FROM devices o
                   WHERE o.device_id IN (SELECT device_id FROM devices WHERE username = d.username) AND o.username != d.username)
         FROM devices d GROUP BY d.username ORDER BY MAX(d.last_seen) DESC",
    )
    .fetch_all(&app.db)
    .await;
    let rows = match rows {
        Ok(rows) => rows,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    };
    let s = app.settings();
    let pings = app.metrics.pings();
    let v: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            let u: String = r.get(0);
            json!({
                "username": u, "devices": r.get::<i64, _>(1), "last_seen": r.get::<i64, _>(2),
                "requests": r.get::<i64, _>(3), "blocked_devices": r.get::<i64, _>(4),
                "blocked": s.security.blocked_users.iter().any(|b| b.eq_ignore_ascii_case(&u)),
                "pings": pings.iter().filter(|p| p.user == u).count(),
                "policy": s.policy_for(&u).name,
                "device_names": r.get::<Option<String>, _>(5).unwrap_or_default(),
                "same_device": r.get::<Option<String>, _>(6).unwrap_or_default(),
            })
        })
        .collect();
    Json(v).into_response()
}

async fn get_settings(State(app): State<Arc<App>>) -> Response {
    Json(json!({
        "settings": app.settings().redacted(),
        "revision": app.settings_rev.load(Ordering::SeqCst),
        "timezones": chrono_tz::TZ_VARIANTS.iter().map(|t| t.name()).collect::<Vec<_>>(),
    }))
    .into_response()
}

/// The path names a program to run, which would turn panel access into code execution.
const SENDMAIL_PATH_ERROR: &str =
    "smtp.sendmail_path can only be changed on the server (active-push config apply)";

async fn put_settings(
    State(app): State<Arc<App>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    axum::Extension(s): axum::Extension<AdminSession>,
    Json(mut v): Json<Value>,
) -> Response {
    let expected_revision = match v.as_object_mut().and_then(|o| o.remove("_revision")) {
        Some(r) => match r.as_i64() {
            Some(rev) if rev >= 0 => Some(rev),
            _ => {
                return err(
                    StatusCode::BAD_REQUEST,
                    "_revision must be a non-negative integer",
                )
            }
        },
        None => None,
    };
    let cur = app.settings();
    let new = match cur.merge_update(v) {
        Ok(n) => n,
        Err(e) => return err(StatusCode::BAD_REQUEST, &e),
    };
    if new.smtp.sendmail_path != cur.smtp.sendmail_path {
        return err(StatusCode::BAD_REQUEST, SENDMAIL_PATH_ERROR);
    }
    // diff summary for the audit log
    let old_v = cur.redacted();
    let new_v = new.redacted();
    let mut changed = Vec::new();
    if let (Some(o), Some(n)) = (old_v.as_object(), new_v.as_object()) {
        for (k, nv) in n {
            if o.get(k) != Some(nv) {
                changed.push(k.clone());
            }
        }
    }
    let saved = match expected_revision {
        Some(rev) => app.update_settings_if_revision(new, rev).await,
        None => app.update_settings(new).await.map(Some),
    };
    match saved {
        Ok(Some(rev)) => {
            db::audit(
                &app.db,
                &s.username,
                "settings_saved",
                &changed.join(","),
                &peer_ip(&app, peer, &headers),
                &format!("revision {rev}"),
            )
            .await;
            tracing::info!(admin = %s.username, sections = %changed.join(","), "settings updated (revision {rev})");
            Json(json!({"ok": true, "revision": rev})).into_response()
        }
        Ok(None) => err(
            StatusCode::CONFLICT,
            "Settings changed in another session. Reload the page and apply your changes again.",
        ),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

#[derive(Deserialize)]
struct TestReq {
    #[serde(default)]
    login: String,
    #[serde(default)]
    password: String,
    /// optional unsaved settings to test
    settings: Option<Value>,
}

async fn test_backend(
    State(app): State<Arc<App>>,
    Path(what): Path<String>,
    Json(req): Json<TestReq>,
) -> Response {
    let cur = app.settings();
    let s = match req.settings {
        Some(v) => match cur.merge_update(v) {
            Ok(s) if s.smtp.sendmail_path != cur.smtp.sendmail_path => {
                return err(StatusCode::BAD_REQUEST, SENDMAIL_PATH_ERROR)
            }
            Ok(s) => Arc::new(s),
            Err(e) => return err(StatusCode::BAD_REQUEST, &e),
        },
        None => cur,
    };
    let res = tokio::time::timeout(Duration::from_secs(30), async {
        match what.as_str() {
            "imap" => crate::backend::test_imap(&s, &req.login, &req.password).await,
            "smtp" => crate::backend::smtp::test(&s.smtp, &req.login, &req.password).await,
            "caldav" => {
                crate::backend::test_dav(&s, DavKind::Calendar, &req.login, &req.password).await
            }
            "carddav" => {
                crate::backend::test_dav(&s, DavKind::AddressBook, &req.login, &req.password).await
            }
            _ => Err(anyhow::anyhow!("unknown backend")),
        }
    })
    .await;
    match res {
        Ok(Ok(msg)) => Json(json!({"ok": true, "message": msg})).into_response(),
        Ok(Err(e)) => Json(json!({"ok": false, "message": format!("{e:#}")})).into_response(),
        Err(_) => Json(json!({"ok": false, "message": "timeout"})).into_response(),
    }
}

#[derive(Deserialize)]
struct AdCheckReq {
    domain: String,
}

/// Last Autodiscover requests as received (headers without credentials, bodies).
async fn autodiscover_trace(State(app): State<Arc<App>>) -> Response {
    Json(app.ad_trace_list()).into_response()
}

/// DNS + endpoint diagnostics for one of the configured Autodiscover domains.
async fn autodiscover_check(State(app): State<Arc<App>>, Json(req): Json<AdCheckReq>) -> Response {
    let s = app.settings();
    let d = crate::autodiag::normalize_domain(&req.domain);
    if !s.autodiscover.serves(&d) {
        return err(
            StatusCode::BAD_REQUEST,
            "domain is not in the saved Autodiscover domain list - save the settings first",
        );
    }
    match tokio::time::timeout(Duration::from_secs(60), crate::autodiag::diagnose(&s, &d)).await {
        Ok(v) => Json(v).into_response(),
        Err(_) => err(StatusCode::GATEWAY_TIMEOUT, "diagnostics timed out"),
    }
}

#[derive(Deserialize)]
struct LogQ {
    level: Option<String>,
    q: Option<String>,
    n: Option<usize>,
}

async fn logs(State(app): State<Arc<App>>, Query(q): Query<LogQ>) -> Response {
    Json(app.logs.tail(
        q.n.unwrap_or(500).min(5000),
        q.level.as_deref(),
        q.q.as_deref(),
    ))
    .into_response()
}

async fn audit(State(app): State<Arc<App>>) -> Response {
    match db::audit_list(&app.db, 500).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

async fn lockouts(State(app): State<Arc<App>>) -> Response {
    Json(
        app.auth
            .lockouts()
            .into_iter()
            .map(|(k, t)| json!({"key": k, "until": t}))
            .collect::<Vec<_>>(),
    )
    .into_response()
}

#[derive(Deserialize)]
struct UnlockReq {
    key: String,
}

async fn unlock(
    State(app): State<Arc<App>>,
    axum::Extension(s): axum::Extension<AdminSession>,
    Json(r): Json<UnlockReq>,
) -> Response {
    app.auth.unlock(&r.key);
    db::audit(&app.db, &s.username, "lockout_cleared", &r.key, "", "").await;
    Json(json!({"ok": true})).into_response()
}

// ------------------------------------------------------------------ Prometheus

async fn prometheus(State(app): State<Arc<App>>, headers: HeaderMap) -> Response {
    let token = app.settings().panel.prometheus_token.clone();
    if token.is_empty() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let ok = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(|t| util::ct_eq(t.trim().as_bytes(), token.as_bytes()))
        .unwrap_or(false);
    if !ok {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let c = &app.metrics.c;
    let mut out = String::new();
    let mut m = |name: &str, kind: &str, help: &str, v: u64| {
        out.push_str(&format!("# HELP activepush_{name} {help}\n# TYPE activepush_{name} {kind}\nactivepush_{name} {v}\n"));
    };
    m(
        "requests_total",
        "counter",
        "ActiveSync requests",
        c.requests.load(Ordering::Relaxed),
    );
    m(
        "errors_total",
        "counter",
        "Failed requests",
        c.errors.load(Ordering::Relaxed),
    );
    m(
        "auth_failures_total",
        "counter",
        "Failed logins",
        c.auth_failures.load(Ordering::Relaxed),
    );
    m(
        "bytes_in_total",
        "counter",
        "Request bytes",
        c.bytes_in.load(Ordering::Relaxed),
    );
    m(
        "bytes_out_total",
        "counter",
        "Response bytes",
        c.bytes_out.load(Ordering::Relaxed),
    );
    m(
        "items_out_total",
        "counter",
        "Items sent to devices",
        c.items_out.load(Ordering::Relaxed),
    );
    m(
        "items_in_total",
        "counter",
        "Items received from devices",
        c.items_in.load(Ordering::Relaxed),
    );
    m(
        "mails_sent_total",
        "counter",
        "Messages submitted",
        c.mails_sent.load(Ordering::Relaxed),
    );
    m(
        "pings_active",
        "gauge",
        "Hanging Ping/Sync requests",
        app.metrics.ping_count() as u64,
    );
    m(
        "imap_pool_connections",
        "gauge",
        "Pooled IMAP connections",
        app.pool.size() as u64,
    );
    m(
        "uptime_seconds",
        "gauge",
        "Uptime",
        app.started.elapsed().as_secs(),
    );
    m("resident_memory_bytes", "gauge", "RSS", rss_bytes());
    out.push_str("# HELP activepush_command_total Requests per command\n# TYPE activepush_command_total counter\n");
    for (k, v) in app.metrics.commands() {
        out.push_str(&format!(
            "activepush_command_total{{command=\"{}\"}} {}\n",
            k.replace('"', ""),
            v.count
        ));
    }
    let mut r = Response::new(Body::from(out));
    r.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; version=0.0.4"),
    );
    r
}

// ------------------------------------------------------------------ CLI helpers

pub async fn cli_setup_token(app: &App) -> anyhow::Result<String> {
    if admin_count(app).await? > 0 {
        anyhow::bail!("an administrator already exists; use `admin reset-password` instead");
    }
    let token = util::random_token(32);
    sqlx::query("INSERT OR REPLACE INTO setup_token (id, token_hash, expires_at) VALUES (1, ?, ?)")
        .bind(sha256_hex(token.as_bytes()))
        .bind(now() + 3600)
        .execute(&app.db)
        .await?;
    Ok(token)
}

pub async fn cli_init(app: &App, username: &str, password: &str) -> anyhow::Result<()> {
    if admin_count(app).await? > 0 {
        anyhow::bail!("an administrator already exists");
    }
    if !valid_admin_name(username) {
        anyhow::bail!("invalid username (3-64 chars: A-Z a-z 0-9 _ . -)");
    }
    password_ok(password).map_err(|e| anyhow::anyhow!(e))?;
    sqlx::query("INSERT INTO admins (username, password_hash, created_at, password_changed_at) VALUES (?, ?, ?, ?)")
        .bind(username)
        .bind(hash_password(password)?)
        .bind(now())
        .bind(now())
        .execute(&app.db)
        .await?;
    db::audit(&app.db, username, "admin_created", "", "cli", "").await;
    Ok(())
}

pub async fn cli_reset_password(
    app: &App,
    username: Option<&str>,
    password: &str,
) -> anyhow::Result<String> {
    password_ok(password).map_err(|e| anyhow::anyhow!(e))?;
    let user: String = match username {
        Some(u) => u.to_string(),
        None => sqlx::query_scalar("SELECT username FROM admins ORDER BY id LIMIT 1")
            .fetch_optional(&app.db)
            .await?
            .ok_or_else(|| anyhow::anyhow!("no administrator exists; use `admin init`"))?,
    };
    let r = sqlx::query(
        "UPDATE admins SET password_hash = ?, password_changed_at = ? WHERE username = ?",
    )
    .bind(hash_password(password)?)
    .bind(now())
    .bind(&user)
    .execute(&app.db)
    .await?;
    if r.rows_affected() == 0 {
        anyhow::bail!("administrator {user} not found");
    }
    sqlx::query("DELETE FROM admin_sessions")
        .execute(&app.db)
        .await?;
    db::audit(
        &app.db,
        &user,
        "password_reset",
        "",
        "cli",
        "all sessions revoked",
    )
    .await;
    Ok(user)
}

pub async fn cli_disable_totp(app: &App, username: &str) -> anyhow::Result<()> {
    let r = sqlx::query("UPDATE admins SET totp_secret = '', totp_pending = '' WHERE username = ?")
        .bind(username)
        .execute(&app.db)
        .await?;
    if r.rows_affected() == 0 {
        anyhow::bail!("administrator {username} not found");
    }
    cli_logout_all(app).await?;
    db::audit(&app.db, username, "totp_disabled", "", "cli", "").await;
    Ok(())
}

pub async fn cli_logout_all(app: &App) -> anyhow::Result<u64> {
    Ok(sqlx::query("DELETE FROM admin_sessions")
        .execute(&app.db)
        .await?
        .rows_affected())
}

pub async fn cli_status(app: &App) -> anyhow::Result<String> {
    let admins: Vec<(String, Option<i64>)> = sqlx::query("SELECT username, last_login FROM admins")
        .fetch_all(&app.db)
        .await?
        .into_iter()
        .map(|r| (r.get(0), r.get(1)))
        .collect();
    let sessions: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM admin_sessions WHERE expires_at > ?")
            .bind(now())
            .fetch_one(&app.db)
            .await?;
    if admins.is_empty() {
        return Ok("No administrator configured. Run `active-push admin setup-token` or `active-push admin init --username NAME`.".into());
    }
    let mut s = String::new();
    for (u, l) in admins {
        s.push_str(&format!(
            "admin {u}, last login {}\n",
            l.map(util::format_ts).unwrap_or_else(|| "never".into())
        ));
    }
    s.push_str(&format!("active sessions: {sessions}"));
    Ok(s)
}
