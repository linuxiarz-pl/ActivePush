//! Password verification shared by ActiveSync and Autodiscover: lockouts, parallel attempt
//! limit, credential cache.

use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use crate::app::App;
use crate::backend::{AuthResult, Session};
use crate::config::Settings;
use crate::db;
use crate::metrics::{Limit, Reserve};
use crate::util;

/// How long a request waits for other attempts of the same login/network to finish.
const MAX_WAIT: Duration = Duration::from_secs(20);

pub enum Outcome {
    /// The credentials are valid (index into the candidate list).
    Accepted(usize, Box<Session>),
    Denied,
    Locked(i64),
    Busy,
    Unavailable(anyhow::Error),
}

struct Reservation {
    app: Arc<App>,
    limits: Vec<Limit>,
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.app.auth.release(&self.limits);
    }
}

fn limits(app: &App, s: &Settings, logins: &[String], net: &str) -> Vec<Limit> {
    let max = s.security.auth_fail_max;
    let window = s.security.auth_fail_window_secs;
    let mut v = vec![Limit {
        key: format!("ip:{net}"),
        max: max.saturating_mul(3),
        window,
    }];
    for l in logins {
        let l = s.canonical_login(l);
        v.push(Limit {
            key: format!("user:{l} net:{net}"),
            max,
            window,
        });
        // Distributed guessing: a much higher limit for the account as a whole. Networks the
        // user has already logged in from are exempt, so strangers cannot lock the owner out.
        if !app.auth.is_known(&l, net) {
            v.push(Limit {
                key: format!("user:{l}"),
                max: max.saturating_mul(10),
                window,
            });
        }
    }
    // `jan` and `jan@default-domain` lead to the same counters
    let mut seen = std::collections::HashSet::new();
    v.retain(|l| seen.insert(l.key.clone()));
    v
}

/// Verify `password` for the first matching login of `logins`.
pub async fn verify(
    app: &Arc<App>,
    s: &Arc<Settings>,
    logins: &[String],
    password: &str,
    ip: &IpAddr,
    service: &'static str,
) -> Outcome {
    let cached = |app: &Arc<App>| {
        logins
            .iter()
            .position(|l| app.auth.is_cached(&app.pool.key(l, password)))
            .map(|i| Outcome::Accepted(i, Box::new(app.session(&logins[i], password))))
    };
    // Credentials that are already proven are not subject to lockouts.
    if let Some(o) = cached(app) {
        return o;
    }
    let net = util::net_key(ip);
    let limits = limits(app, s, logins, &net);
    let started = std::time::Instant::now();
    let _reservation = loop {
        match app.auth.try_reserve(&limits) {
            Reserve::Granted => {
                break Reservation {
                    app: app.clone(),
                    limits: limits.clone(),
                }
            }
            Reserve::Locked(until) => return Outcome::Locked(until),
            Reserve::Busy if started.elapsed() > MAX_WAIT => return Outcome::Busy,
            Reserve::Busy => tokio::time::sleep(Duration::from_millis(50)).await,
        }
    };
    // another request of the same device may have verified the password meanwhile
    if let Some(o) = cached(app) {
        return o;
    }
    for (i, login) in logins.iter().enumerate() {
        let mut sess = app.session(login, password);
        match sess.authenticate().await {
            Ok(AuthResult::Ok) => {
                let canonical = s.canonical_login(login);
                app.auth.success(&format!("user:{canonical} net:{net}"));
                app.auth.remember(&canonical, &net);
                app.auth
                    .cache_ok(sess.pool_key(), login, s.security.auth_cache_secs);
                return Outcome::Accepted(i, Box::new(sess));
            }
            Ok(AuthResult::Denied) => {}
            Err(e) => return Outcome::Unavailable(e),
        }
    }
    app.metrics.auth_failure();
    let login = logins.last().map(String::as_str).unwrap_or("-");
    if s.security.log_auth_failures {
        tracing::warn!(target: "active_push::auth", "authentication failed user={login} ip={ip} service={service}");
    }
    let mut locked = Vec::new();
    for l in &limits {
        if app
            .auth
            .fail(&l.key, l.max, l.window, s.security.lockout_secs)
        {
            locked.push(l.key.clone());
        }
    }
    if !locked.is_empty() {
        tracing::warn!(user = %login, ip = %ip, keys = %locked.join(", "), "login locked out after repeated failures");
        db::audit(
            &app.db,
            "system",
            "lockout",
            login,
            &ip.to_string(),
            &format!("repeated {service} login failures: {}", locked.join(", ")),
        )
        .await;
    }
    Outcome::Denied
}
