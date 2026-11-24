//! Push latency test against a running ActivePush with the dev backends:
//!
//!   AP_E2E_URL=http://127.0.0.1:18081 cargo test --test push_e2e -- --nocapture --test-threads=1
//!
//! A Ping hangs on INBOX and Sent, a message is appended to each, and the Ping must answer
//! within a few seconds - far below the polling interval, so the change can only have been
//! reported by IMAP NOTIFY/IDLE. Skipped when AP_E2E_URL is not set. Set AP_E2E_MAX_MS to
//! change the accepted latency (default 3000 ms; use a high value with push_mode = poll).

use std::time::{Duration, Instant};

use active_push::backend::imap::ImapConn;
use active_push::config::{ImapSettings, TlsMode};
use active_push::probe::Probe;
use active_push::wbxml::Element;

const USER: &str = "jan@test.local";
const PASS: &str = "Test-Password-123";

fn url() -> Option<String> {
    std::env::var("AP_E2E_URL")
        .ok()
        .map(|u| format!("{}/Microsoft-Server-ActiveSync", u.trim_end_matches('/')))
}

async fn imap() -> ImapConn {
    let cfg = ImapSettings {
        host: "127.0.0.1".into(),
        port: 11143,
        security: TlsMode::None,
        ..Default::default()
    };
    let mut c = ImapConn::connect(&cfg).await.unwrap();
    assert!(c.login(USER, PASS).await.unwrap());
    c
}

async fn prime(p: &Probe, id: &str) {
    let r = p.sync(id, "0", 0, None).await.unwrap();
    let col = r
        .path(&["AirSync:Collections", "AirSync:Collection"])
        .unwrap();
    let mut key = col.child_text("AirSync:SyncKey").unwrap();
    for _ in 0..50 {
        let r = p.sync(id, &key, 200, None).await.unwrap();
        let c = r
            .path(&["AirSync:Collections", "AirSync:Collection"])
            .unwrap();
        key = c.child_text("AirSync:SyncKey").unwrap();
        if !c.has("AirSync:MoreAvailable") {
            break;
        }
    }
}

fn ping_req(folders: &[&str], heartbeat: u32) -> Element {
    let mut f = Element::new("Ping:Folders");
    for id in folders {
        f = f.with(
            Element::new("Ping:Folder")
                .with_text("Ping:Id", id.to_string())
                .with_text("Ping:Class", "Email"),
        );
    }
    Element::new("Ping:Ping")
        .with_text("Ping:HeartbeatInterval", heartbeat.to_string())
        .with(f)
}

#[tokio::test]
async fn push_latency() {
    let Some(url) = url() else {
        eprintln!("AP_E2E_URL not set - skipping push test");
        return;
    };
    let max_ms: u64 = std::env::var("AP_E2E_MAX_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(3000);
    let dev = format!("push{}", std::process::id());
    let mut p = Probe::new(&url, USER, PASS, &dev, true).unwrap();
    p.provision().await.unwrap();
    let fs = p.folder_sync("0").await.unwrap();
    let mut inbox = String::new();
    let mut sent = String::new();
    for a in fs
        .child("FolderHierarchy:Changes")
        .unwrap()
        .children_named("FolderHierarchy:Add")
    {
        let id = a.child_text("FolderHierarchy:ServerId").unwrap();
        match a.child_text("FolderHierarchy:Type").as_deref() {
            Some("2") => inbox = id,
            Some("5") => sent = id,
            _ => {}
        }
    }
    assert!(!inbox.is_empty() && !sent.is_empty());

    let mut im = imap().await;
    for (target, mailbox) in [(&inbox, "INBOX"), (&sent, "Sent")] {
        prime(&p, &inbox).await;
        prime(&p, &sent).await;
        let req = ping_req(&[&inbox, &sent], 300);
        let key = p.policy_key.clone();
        let p2_url = url.clone();
        let dev2 = dev.clone();
        let pinger = tokio::spawn(async move {
            let mut p2 = Probe::new(&p2_url, USER, PASS, &dev2, true).unwrap();
            p2.policy_key = key;
            p2.cmd("Ping", Some(req)).await
        });
        // let the Ping finish its initial check and the watcher connect
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert!(!pinger.is_finished(), "Ping returned before any change");
        let msg = format!(
            "From: x@y.pl\r\nTo: {USER}\r\nSubject: push {mailbox}\r\nMessage-ID: <{}.{dev}@t>\r\n\r\npush\r\n",
            Instant::now().elapsed().as_nanos()
        );
        let t0 = Instant::now();
        im.append(mailbox, "", msg.as_bytes()).await.unwrap();
        let (st, r) = tokio::time::timeout(Duration::from_secs(60), pinger)
            .await
            .expect("Ping did not answer within 60 s")
            .unwrap()
            .unwrap();
        let ms = t0.elapsed().as_millis() as u64;
        assert_eq!(st, 200);
        let r = r.unwrap();
        assert_eq!(
            r.child_text("Ping:Status").as_deref(),
            Some("2"),
            "{}",
            r.to_xml()
        );
        let folders: Vec<String> = r
            .child("Ping:Folders")
            .map(|f| {
                f.children_named("Ping:Folder")
                    .map(|x| x.text_value())
                    .collect()
            })
            .unwrap_or_default();
        assert!(
            folders.contains(target),
            "{folders:?} should contain {target}"
        );
        eprintln!("{mailbox}: Ping answered {ms} ms after delivery");
        assert!(
            ms <= max_ms,
            "{mailbox}: push latency {ms} ms > {max_ms} ms"
        );
    }
}
