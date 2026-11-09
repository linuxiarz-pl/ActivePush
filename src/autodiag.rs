//! Autodiscover diagnostics for the panel: DNS (A/AAAA/SRV), endpoint probes and the ActiveSync URL.
//! Only domains saved in the settings can be checked.

use std::time::Duration;

use serde_json::{json, Value};

use crate::config::Settings;
use crate::dnscheck::{self, Answer};

fn mobilesync_req(domain: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?><Autodiscover xmlns="http://schemas.microsoft.com/exchange/autodiscover/mobilesync/requestschema/2006"><Request><EMailAddress>diagnostics@{domain}</EMailAddress><AcceptableResponseSchema>http://schemas.microsoft.com/exchange/autodiscover/mobilesync/responseschema/2006</AcceptableResponseSchema></Request></Autodiscover>"#
    )
}

/// Hostname syntax only (no IP literals, no ports, no paths).
pub fn valid_domain(d: &str) -> bool {
    let d = d.trim_end_matches('.');
    if d.is_empty() || d.len() > 253 || !d.contains('.') {
        return false;
    }
    if d.parse::<std::net::IpAddr>().is_ok() {
        return false;
    }
    d.split('.').all(|l| {
        !l.is_empty()
            && l.len() <= 63
            && !l.starts_with('-')
            && !l.ends_with('-')
            && l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
    })
}

pub fn normalize_domain(d: &str) -> String {
    d.trim().trim_end_matches('.').to_ascii_lowercase()
}

struct Check {
    level: &'static str,
    title: String,
    detail: String,
}

fn ck(level: &'static str, title: impl Into<String>, detail: impl Into<String>) -> Check {
    Check {
        level,
        title: title.into(),
        detail: detail.into(),
    }
}

fn host_of(url: &str) -> Option<String> {
    url::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
}

fn fmt_ips(a: &Answer) -> String {
    let mut v: Vec<String> = a
        .cnames()
        .into_iter()
        .map(|c| format!("CNAME {c}"))
        .collect();
    v.extend(a.ips().iter().map(|i| i.to_string()));
    v.join(", ")
}

async fn resolve(name: &str) -> Result<Answer, String> {
    let (a, aaaa) = tokio::join!(
        dnscheck::query(name, dnscheck::T_A),
        dnscheck::query(name, dnscheck::T_AAAA)
    );
    match (a, aaaa) {
        (Ok(mut a), Ok(b)) => {
            a.records.extend(b.records);
            Ok(a)
        }
        (Ok(a), Err(_)) => Ok(a),
        (Err(e), Ok(b)) => {
            let _ = e;
            Ok(b)
        }
        (Err(e), Err(_)) => Err(format!("{e:#}")),
    }
}

async fn dns_check(name: &str, role: &str, out: &mut Vec<Check>) -> bool {
    match resolve(name).await {
        Ok(a) if !a.ips().is_empty() => {
            out.push(ck("ok", format!("DNS {name}"), fmt_ips(&a)));
            true
        }
        Ok(a) if a.nxdomain() => {
            out.push(ck(
                if role == "ActiveSync host" {
                    "fail"
                } else {
                    "info"
                },
                format!("DNS {name}"),
                format!("no such name ({role})"),
            ));
            false
        }
        Ok(_) => {
            out.push(ck(
                if role == "ActiveSync host" {
                    "fail"
                } else {
                    "info"
                },
                format!("DNS {name}"),
                format!("no A/AAAA record ({role})"),
            ));
            false
        }
        Err(e) => {
            out.push(ck(
                "fail",
                format!("DNS {name}"),
                format!("lookup failed: {e}"),
            ));
            false
        }
    }
}

fn client(insecure: bool) -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(8))
        .user_agent(concat!(
            "ActivePush-Diagnostics/",
            env!("CARGO_PKG_VERSION")
        ))
        .danger_accept_invalid_certs(insecure)
        .build()
        .unwrap_or_default()
}

struct Probe {
    status: u16,
    location: String,
    www_auth: String,
    by_us: bool,
    eas: bool,
    ad_ok: bool,
    ad_error: String,
}

fn inspect_autodiscover_body(body: &str) -> (bool, String) {
    let Ok(x) = crate::xmltree::parse(body.as_bytes()) else {
        return (false, String::new());
    };
    let code = x.text_of("ErrorCode").unwrap_or_default();
    let message = x.text_of("Message").unwrap_or_default();
    let error = if code.is_empty() {
        String::new()
    } else if message.is_empty() {
        code
    } else {
        format!("{code} {message}")
    };
    let ok = x.text_of("Type").as_deref() == Some("MobileSync")
        && x.text_of("Url")
            .map(|u| !u.trim().is_empty())
            .unwrap_or(false);
    (ok, error)
}

async fn send(
    url: &str,
    options: bool,
    insecure: bool,
    domain: &str,
) -> Result<Probe, reqwest::Error> {
    let c = client(insecure);
    let rb = if options {
        c.request(reqwest::Method::OPTIONS, url)
    } else {
        c.post(url)
            .header("Content-Type", "text/xml")
            .body(mobilesync_req(domain))
    };
    let r = rb.send().await?;
    let (status, location, www_auth, by_us, eas) = {
        let h = |n: &str| {
            r.headers()
                .get(n)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .chars()
                .filter(|c| !c.is_control())
                .take(200)
                .collect::<String>()
        };
        (
            r.status().as_u16(),
            h("location"),
            h("www-authenticate"),
            r.headers().contains_key("x-activepush"),
            r.headers().contains_key("ms-server-activesync")
                || r.headers().contains_key("ms-asprotocolversions"),
        )
    };
    let (ad_ok, ad_error) = if options {
        (false, String::new())
    } else {
        let body = r.text().await?;
        inspect_autodiscover_body(&body)
    };
    Ok(Probe {
        status,
        location,
        www_auth,
        by_us,
        eas,
        ad_ok,
        ad_error,
    })
}

/// Probe one URL; `options` = ActiveSync endpoint (OPTIONS) instead of Autodiscover (POST).
async fn probe(url: &str, options: bool, domain: &str, out: &mut Vec<Check>) -> bool {
    let (p, tls_note) = match send(url, options, false, domain).await {
        Ok(p) => (p, None),
        Err(e) => match send(url, options, true, domain).await {
            Ok(p) => (p, Some(format!("{e}"))),
            Err(e2) => {
                out.push(ck("fail", url, format!("cannot connect: {e2}")));
                return false;
            }
        },
    };
    let mut good = false;
    let (mut level, msg): (&'static str, String) = if options {
        match p.status {
            200 | 401 if p.eas || p.by_us => {
                good = true;
                ("ok", format!("HTTP {} - ActiveSync endpoint answers (401 is expected without credentials)", p.status))
            }
            200 | 401 => (
                "warn",
                format!("HTTP {} but the answer is not recognised as ActivePush (another application, or ActivePush older than 0.1.3)", p.status),
            ),
            s => ("fail", format!("HTTP {s}")),
        }
    } else {
        match p.status {
            401 if p.www_auth.to_ascii_lowercase().starts_with("basic") => {
                if p.by_us {
                    good = true;
                    ("ok", "HTTP 401 Basic challenge, answered by ActivePush (this is what iOS expects)".into())
                } else {
                    ("warn", "HTTP 401 Basic challenge, but not recognised as ActivePush (another application, or ActivePush older than 0.1.3 - upgrade to see the marker)".into())
                }
            }
            401 => ("warn", format!("HTTP 401 with unexpected challenge \"{}\"", p.www_auth)),
            200 if !p.ad_error.is_empty() => (
                "fail",
                format!("HTTP 200 - Autodiscover error {}", p.ad_error),
            ),
            200 if p.ad_ok && p.by_us => {
                good = true;
                ("ok", "HTTP 200, valid MobileSync response from ActivePush".into())
            }
            200 if p.ad_ok => {
                good = true;
                (
                    "warn",
                    "HTTP 200 with a valid MobileSync response, but not recognised as ActivePush".into(),
                )
            }
            200 if p.by_us => (
                "fail",
                "HTTP 200 from ActivePush, but the body is not a valid MobileSync response".into(),
            ),
            200 => ("warn", "HTTP 200 but not recognised as a valid MobileSync response".into()),
            301 | 302 | 303 | 307 | 308 => (
                "fail",
                format!(
                    "HTTP {} redirect to {} - devices do not reliably follow redirects for Autodiscover; proxy the request to ActivePush instead",
                    p.status, p.location
                ),
            ),
            404 | 405 => ("fail", format!("HTTP {} - Autodiscover is not served here", p.status)),
            s => ("fail", format!("HTTP {s}")),
        }
    };
    let mut detail = msg;
    if let Some(e) = tls_note {
        level = "fail";
        good = false;
        detail = format!("TLS certificate not trusted for this host ({e}). Behind it: {detail}");
    }
    out.push(ck(level, url, detail));
    good
}

pub async fn diagnose(s: &Settings, domain: &str) -> Value {
    let mut checks: Vec<Check> = Vec::new();
    let d = domain;
    let ad_host = format!("autodiscover.{d}");

    // public ActiveSync URL
    let server_url = s.autodiscover.url_for(domain);
    let mail_host = host_of(&server_url);
    if !s.autodiscover.enabled {
        checks.push(ck("fail", "Autodiscover", "disabled in settings"));
    }
    match (&mail_host, server_url.is_empty()) {
        (Some(h), _) if server_url.starts_with("https://") => checks.push(ck(
            "ok",
            "Public ActiveSync URL",
            format!("{server_url} (host {h})"),
        )),
        (Some(_), _) => checks.push(ck(
            "warn",
            "Public ActiveSync URL",
            "should start with https:// - iOS refuses plain HTTP servers",
        )),
        (None, true) => checks.push(ck(
            "warn",
            "Public ActiveSync URL",
            "not set - the URL is derived from the Host header of each request, which is the Autodiscover host (e.g. autodiscover.<domain>) and may not have a valid certificate for ActiveSync. Set it above.",
        )),
        (None, false) => checks.push(ck("fail", "Public ActiveSync URL", "not a valid URL")),
    }

    // DNS
    let apex_ok = dns_check(d, "mail domain", &mut checks).await;
    let ad_ok = dns_check(&ad_host, "iOS tries this name", &mut checks).await;
    if let Some(h) = &mail_host {
        dns_check(h, "ActiveSync host", &mut checks).await;
    }
    let srv_name = format!("_autodiscover._tcp.{d}");
    let mut srv_target: Option<(String, u16)> = None;
    match dnscheck::query(&srv_name, dnscheck::T_SRV).await {
        Ok(a) => {
            let list = a.srv();
            if list.is_empty() {
                checks.push(ck(
                    "info",
                    format!("SRV {srv_name}"),
                    "no record (optional; used by iOS when the names above do not work)",
                ));
            } else {
                let txt = list
                    .iter()
                    .map(|(p, w, port, t)| format!("{p} {w} {port} {t}"))
                    .collect::<Vec<_>>()
                    .join("; ");
                let (_, _, port, target) = list[0].clone();
                let target = target.trim_end_matches('.').to_ascii_lowercase();
                if port != 443 {
                    checks.push(ck(
                        "warn",
                        format!("SRV {srv_name}"),
                        format!("{txt} - port should be 443"),
                    ));
                } else {
                    checks.push(ck("ok", format!("SRV {srv_name}"), txt));
                }
                if valid_domain(&target) {
                    dns_check(&target, "SRV target", &mut checks).await;
                    srv_target = Some((target, port));
                }
            }
        }
        Err(e) => checks.push(ck(
            "fail",
            format!("SRV {srv_name}"),
            format!("lookup failed: {e:#}"),
        )),
    }

    // Autodiscover endpoints (the order iOS uses)
    let path = "/autodiscover/autodiscover.xml";
    let mut working: Vec<String> = Vec::new();
    let mut candidates: Vec<(String, bool)> = vec![];
    if apex_ok {
        candidates.push((format!("https://{d}{path}"), true));
    }
    if ad_ok {
        candidates.push((format!("https://{ad_host}{path}"), true));
    }
    if let Some((t, port)) = &srv_target {
        let u = if *port == 443 {
            format!("https://{t}{path}")
        } else {
            format!("https://{t}:{port}{path}")
        };
        if !candidates.iter().any(|(c, _)| *c == u) {
            candidates.push((u, true));
        }
    }
    if let Some(h) = &mail_host {
        let u = format!("https://{h}{path}");
        if !candidates.iter().any(|(c, _)| *c == u) {
            candidates.push((u, false));
        }
    }
    for (u, counts) in &candidates {
        let before = checks.len();
        let ok = probe(u, false, d, &mut checks).await;
        if !counts {
            // informational: not a name iOS derives from the e-mail domain
            if let Some(c) = checks.get_mut(before) {
                c.detail = format!(
                    "{} (not derived from the e-mail domain by devices; shown for reference)",
                    c.detail
                );
            }
        } else if ok {
            working.push(u.clone());
        }
    }

    // ActiveSync endpoint itself
    if let Some(h) = &mail_host {
        if server_url.starts_with("https://") {
            probe(&server_url, true, d, &mut checks).await;
            let _ = h;
        }
    }

    // verdict
    let verdict = if working.is_empty() {
        ck(
            "fail",
            "Verdict",
            format!("no working Autodiscover path for @{d}: iOS will ask for the server address. Apply the recommendations below."),
        )
    } else {
        ck(
            "ok",
            "Verdict",
            format!(
                "devices find Autodiscover for @{d} via {}",
                working.join(", ")
            ),
        )
    };
    checks.insert(0, verdict);

    let target = mail_host
        .clone()
        .unwrap_or_else(|| "mail.example.com".into());
    let dns_rec = vec![
        format!("_autodiscover._tcp.{d}.  IN SRV 0 0 443 {target}."),
        format!("{ad_host}.  IN CNAME {target}.   ; alternative to the SRV record"),
    ];
    let nginx = format!(
        "# server block for {ad_host} (certificate must cover this name)\n\
         server {{\n    listen 443 ssl;\n    http2 on;\n    server_name {ad_host};\n\n\
         \x20   location ~* ^/autodiscover/autodiscover\\.xml$ {{\n\
         \x20       proxy_pass http://127.0.0.1:8081;\n\
         \x20       proxy_set_header Host $host;\n\
         \x20       proxy_set_header X-Forwarded-For $remote_addr;\n\
         \x20       proxy_set_header X-Forwarded-Proto $scheme;\n\
         \x20       client_max_body_size 64k;\n    }}\n    location / {{ return 404; }}\n}}\n"
    );
    json!({
        "domain": d,
        "checks": checks.iter().map(|c| json!({"level": c.level, "title": c.title, "detail": c.detail})).collect::<Vec<_>>(),
        "dns_records": dns_rec,
        "nginx": nginx,
        "working": working,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diagnostic_request_uses_checked_domain() {
        let req = mobilesync_req("linuxiarz.pl");
        assert!(req.contains("<EMailAddress>diagnostics@linuxiarz.pl</EMailAddress>"));
        assert!(!req.contains("diagnostics@invalid"));
    }

    #[test]
    fn diagnostic_response_detection() {
        let ok = r#"<?xml version="1.0"?><Autodiscover xmlns="http://schemas.microsoft.com/exchange/autodiscover/responseschema/2006"><Response xmlns="http://schemas.microsoft.com/exchange/autodiscover/mobilesync/responseschema/2006"><Action><Settings><Server><Type>MobileSync</Type><Url>https://mail.example/Microsoft-Server-ActiveSync</Url></Server></Settings></Action></Response></Autodiscover>"#;
        let (valid, error) = inspect_autodiscover_body(ok);
        assert!(valid);
        assert!(error.is_empty());

        let err = r#"<?xml version="1.0"?><Autodiscover xmlns="http://schemas.microsoft.com/exchange/autodiscover/responseschema/2006"><Response><Error><ErrorCode>600</ErrorCode><Message>Invalid Request</Message></Error></Response></Autodiscover>"#;
        let (valid, error) = inspect_autodiscover_body(err);
        assert!(!valid);
        assert_eq!(error, "600 Invalid Request");
    }

    #[test]
    fn domain_validation() {
        assert!(valid_domain("linuxiarz.pl"));
        assert!(valid_domain("mail.example.co.uk"));
        assert!(!valid_domain("localhost"));
        assert!(!valid_domain("10.0.0.1"));
        assert!(!valid_domain("a b.pl"));
        assert!(!valid_domain("-a.pl"));
        assert!(!valid_domain("example.com/path"));
        assert!(!valid_domain("example.com:443"));
    }
}
