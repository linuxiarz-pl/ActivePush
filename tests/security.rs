//! Regression tests for the security audit of 0.1.13. Everything runs in process against small
//! fake IMAP/SMTP servers, no external services needed.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use active_push::app::{App, Boot};
use active_push::backend::imap::FetchedMessage;
use active_push::config::{ImapSettings, Settings, SmtpAuth, SmtpSettings, TlsMode};
use active_push::eas::convert::{email, Options};
use active_push::wbxml::{self, Element};
use active_push::{admin, db, logging, public_router, totp, util};
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode};
use base64::Engine;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tower::ServiceExt;

const EAS: &str = "/Microsoft-Server-ActiveSync";
const AD: &str = "/autodiscover/autodiscover.xml";

fn b64(s: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(s)
}

// ------------------------------------------------------------------ fake servers

#[derive(Clone, Default)]
struct Imap {
    port: u16,
    /// accept the password "good"
    refuse: Arc<AtomicBool>,
    unavailable: Arc<AtomicBool>,
    logins: Arc<AtomicUsize>,
    delay_ms: Arc<AtomicUsize>,
    /// sizes of the messages in the mailbox (UID = index + 1)
    mails: Arc<Mutex<Vec<usize>>>,
}

async fn imap() -> Imap {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let srv = Imap {
        port: l.local_addr().unwrap().port(),
        ..Default::default()
    };
    let s2 = srv.clone();
    tokio::spawn(async move {
        loop {
            let (s, _) = l.accept().await.unwrap();
            tokio::spawn(imap_conn(s, s2.clone()));
        }
    });
    srv
}

async fn imap_conn(s: tokio::net::TcpStream, srv: Imap) {
    let (r, mut w) = s.into_split();
    let mut r = BufReader::new(r);
    let _ = w.write_all(b"* OK ready\r\n").await;
    let mut line = String::new();
    loop {
        line.clear();
        if r.read_line(&mut line).await.unwrap_or(0) == 0 {
            return;
        }
        let tag = line.split_whitespace().next().unwrap_or("").to_string();
        let up = line.to_ascii_uppercase();
        let mut out: Vec<u8> = Vec::new();
        let mut done = "OK done";
        if up.contains(" CAPABILITY") {
            out.extend(b"* CAPABILITY IMAP4rev1 UNSELECT\r\n");
        } else if up.contains(" LOGIN ") {
            srv.logins.fetch_add(1, SeqCst);
            tokio::time::sleep(Duration::from_millis(srv.delay_ms.load(SeqCst) as u64)).await;
            if srv.unavailable.load(SeqCst) {
                done = "NO [UNAVAILABLE] Temporary authentication failure";
            } else if srv.refuse.load(SeqCst) || !line.contains("\"good\"") {
                done = "NO [AUTHENTICATIONFAILED] Authentication failed";
            }
        } else if up.contains(" LIST ") {
            out.extend(b"* LIST () \"/\" INBOX\r\n");
        } else if up.contains(" SELECT ") {
            out.extend(b"* OK [UIDVALIDITY 7] x\r\n");
        } else if up.contains(" STATUS ") {
            let n = srv.mails.lock().unwrap().len();
            out.extend(
                format!(
                    "* STATUS INBOX (MESSAGES {n} UIDNEXT {} UIDVALIDITY 7 UNSEEN 0)\r\n",
                    n + 1
                )
                .bytes(),
            );
        } else if up.contains("UID SEARCH") {
            out.extend(b"* SEARCH");
            for i in 1..=srv.mails.lock().unwrap().len() {
                out.extend(format!(" {i}").bytes());
            }
            out.extend(b"\r\n");
        } else if up.contains("UID FETCH") {
            let set = line.split_whitespace().nth(3).unwrap();
            for part in set.split(',') {
                let (a, b) = part.split_once(':').unwrap_or((part, part));
                for uid in a.parse::<usize>().unwrap()..=b.parse::<usize>().unwrap() {
                    let size = srv.mails.lock().unwrap()[uid - 1];
                    out.extend(
                        format!("* {uid} FETCH (UID {uid} FLAGS () RFC822.SIZE {size}").bytes(),
                    );
                    if up.contains("BODY.PEEK[") {
                        let mut m = format!("From: a@b.pl\r\nSubject: m{uid}\r\n\r\n").into_bytes();
                        if !up.contains("HEADER") {
                            m.resize(size, b'x');
                        }
                        out.extend(format!(" BODY[] {{{}}}\r\n", m.len()).bytes());
                        out.extend(m);
                    }
                    out.extend(b")\r\n");
                }
            }
        }
        out.extend(format!("{tag} {done}\r\n").bytes());
        if w.write_all(&out).await.is_err() {
            return;
        }
    }
}

/// SMTP server that stores what it receives between DATA and CRLF.CRLF.
async fn smtp() -> (u16, Arc<Mutex<Vec<u8>>>) {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let got = Arc::new(Mutex::new(Vec::new()));
    let g2 = got.clone();
    tokio::spawn(async move {
        loop {
            let (s, _) = l.accept().await.unwrap();
            let g = g2.clone();
            tokio::spawn(async move {
                let (r, mut w) = s.into_split();
                let mut r = BufReader::new(r);
                let _ = w.write_all(b"220 x\r\n").await;
                let mut data = false;
                loop {
                    let mut b = Vec::new();
                    if r.read_until(b'\n', &mut b).await.unwrap_or(0) == 0 {
                        return;
                    }
                    if data {
                        let mut g = g.lock().unwrap();
                        g.extend(&b);
                        if !g.ends_with(b"\r\n.\r\n") {
                            continue;
                        }
                        data = false;
                    } else if b.starts_with(b"DATA") {
                        data = true;
                        g.lock().unwrap().clear();
                        let _ = w.write_all(b"354 go\r\n").await;
                        continue;
                    }
                    let _ = w.write_all(b"250 ok\r\n").await;
                }
            });
        }
    });
    (port, got)
}

// ------------------------------------------------------------------ helpers

async fn app_at(
    dir: &tempfile::TempDir,
    imap: &Imap,
    edit: impl FnOnce(&mut Settings),
) -> Arc<App> {
    let any: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let app = App::new(
        Boot {
            data_dir: dir.path().into(),
            eas_listen: any,
            admin_listen: any,
            allow_remote_admin: false,
            admin_tls: None,
            eas_tls: None,
        },
        logging::LogRing::new(100),
    )
    .await
    .unwrap();
    let mut s = (*app.settings()).clone();
    s.imap.port = imap.port;
    edit(&mut s);
    app.update_settings(s).await.unwrap();
    app
}

async fn app(imap: &Imap, edit: impl FnOnce(&mut Settings)) -> (Arc<App>, tempfile::TempDir) {
    let d = tempfile::tempdir().unwrap();
    (app_at(&d, imap, edit).await, d)
}

struct Dev<'a> {
    user: &'a str,
    pass: &'a str,
    ip: &'a str,
    key: u32,
    id: &'a str,
}

fn jan(pass: &str) -> Dev<'_> {
    Dev {
        user: "jan",
        pass,
        ip: "9.9.9.9",
        key: 0,
        id: "dev1",
    }
}

impl Dev<'_> {
    fn request(&self, method: &str, uri: &str, body: Vec<u8>) -> Request<Body> {
        let mut r = Request::builder()
            .method(method)
            .uri(uri)
            .header(
                "authorization",
                format!(
                    "Basic {}",
                    b64(format!("{}:{}", self.user, self.pass).as_bytes())
                ),
            )
            .header("x-forwarded-for", self.ip)
            .header("ms-asprotocolversion", "14.1")
            .header("x-ms-policykey", self.key.to_string())
            .body(Body::from(body))
            .unwrap();
        let peer: SocketAddr = "127.0.0.1:5".parse().unwrap();
        r.extensions_mut().insert(ConnectInfo(peer));
        r
    }
    async fn login(&self, app: &Arc<App>) -> StatusCode {
        send(app, self.request("OPTIONS", EAS, vec![])).await.0
    }
    async fn cmd(
        &self,
        app: &Arc<App>,
        cmd: &str,
        body: &Element,
    ) -> (StatusCode, Option<Element>) {
        let uri = format!(
            "{EAS}?Cmd={cmd}&User={}&DeviceId={}&DeviceType=x",
            self.user, self.id
        );
        let (s, b) = send(app, self.request("POST", &uri, wbxml::encode(body))).await;
        (s, wbxml::decode(&b).ok())
    }
}

async fn send(app: &Arc<App>, r: Request<Body>) -> (StatusCode, Vec<u8>) {
    let r = public_router(app.clone()).oneshot(r).await.unwrap();
    let s = r.status();
    let b = axum::body::to_bytes(r.into_body(), usize::MAX)
        .await
        .unwrap();
    (s, b.to_vec())
}

fn user_info() -> Element {
    Element::new("Settings:Settings")
        .with(Element::new("Settings:UserInformation").with(Element::new("Settings:Get")))
}

// ------------------------------------------------------------------ hostile content

#[test]
fn hostile_invitation_is_linear() {
    let lines = 1_000_000;
    let mut ics = String::from("BEGIN:VCALENDAR\r\nX;ENCODING=QUOTED-PRINTABLE:");
    ics.push_str(&"A".repeat(lines));
    ics.push_str(&"=\n".repeat(lines));
    let t = Instant::now();
    active_push::backend::ical::parse(&ics);
    // the same content in a mail, as an unknown sender would deliver it
    let raw = format!(
        "From: a@x\r\nContent-Type: text/calendar; method=REQUEST\r\nContent-Transfer-Encoding: base64\r\n\r\n{}",
        b64(ics.as_bytes())
    );
    let m = FetchedMessage {
        uid: 1,
        flags: vec![],
        internal_date: None,
        size: raw.len() as u32,
        body: raw.into_bytes(),
    };
    email::to_eas(
        &m,
        &email::MailContext {
            collection: "1",
            ver: 141,
            opts: &Options::default(),
            default_tz: chrono_tz::UTC,
        },
    );
    assert!(t.elapsed() < Duration::from_secs(10), "{:?}", t.elapsed());
}

// ------------------------------------------------------------------ passwords

#[tokio::test(flavor = "multi_thread")]
async fn changed_password_ends_access() {
    let im = imap().await;
    let (app, _d) = app(&im, |s| s.security.auth_cache_secs = 1).await;
    assert_eq!(jan("good").login(&app).await, 200);
    im.refuse.store(true, SeqCst);
    tokio::time::sleep(Duration::from_millis(2100)).await;
    assert_eq!(jan("good").login(&app).await, 401);
}

#[tokio::test(flavor = "multi_thread")]
async fn panel_can_log_a_user_out() {
    let im = imap().await;
    let (app, _d) = app(&im, |_| {}).await;
    assert_eq!(jan("good").login(&app).await, 200);
    im.refuse.store(true, SeqCst);
    assert_eq!(jan("good").login(&app).await, 200, "cached");
    assert_eq!(app.logout_user("JAN"), 1);
    assert_eq!(jan("good").login(&app).await, 401);
}

#[tokio::test(flavor = "multi_thread")]
async fn parallel_guesses_obey_the_limit() {
    let im = imap().await;
    let (app, _d) = app(&im, |_| {}).await;
    im.delay_ms.store(50, SeqCst);
    let mut js = tokio::task::JoinSet::new();
    for i in 0..200 {
        let app = app.clone();
        js.spawn(async move { jan(&format!("p{i}")).login(&app).await });
    }
    while js.join_next().await.is_some() {}
    assert_eq!(im.logins.load(SeqCst), 8);
}

#[tokio::test(flavor = "multi_thread")]
async fn parallel_requests_of_one_phone_work() {
    let im = imap().await;
    let (app, _d) = app(&im, |_| {}).await;
    im.delay_ms.store(50, SeqCst);
    let mut js = tokio::task::JoinSet::new();
    for _ in 0..40 {
        let app = app.clone();
        js.spawn(async move { jan("good").login(&app).await });
    }
    while let Some(r) = js.join_next().await {
        assert_eq!(r.unwrap(), 200);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn ipv6_rotation_is_one_network() {
    let im = imap().await;
    let (app, _d) = app(&im, |_| {}).await;
    for i in 1..=40 {
        let (ip, user) = (format!("2001:db8::{i:x}"), format!("u{i}"));
        let d = Dev {
            user: &user,
            pass: "x",
            ip: &ip,
            key: 0,
            id: "d",
        };
        d.login(&app).await;
    }
    assert_eq!(im.logins.load(SeqCst), 24);
}

#[tokio::test(flavor = "multi_thread")]
async fn strangers_cannot_lock_the_owner_out() {
    let im = imap().await;
    let (app, _d) = app(&im, |_| {}).await;
    assert_eq!(jan("good").login(&app).await, 200);
    // distributed guessing, more than enough for the account-wide limit
    for net in 0..12 {
        let ip = format!("6.6.{net}.1");
        for _ in 0..8 {
            Dev {
                ip: &ip,
                ..jan("bad")
            }
            .login(&app)
            .await;
        }
    }
    assert_eq!(
        Dev {
            ip: "6.6.0.1",
            ..jan("bad")
        }
        .login(&app)
        .await,
        429
    );
    assert_eq!(
        Dev {
            ip: "6.7.0.1",
            ..jan("bad")
        }
        .login(&app)
        .await,
        429,
        "account-wide"
    );
    assert_eq!(jan("good").login(&app).await, 200, "cached credentials");
    app.auth.clear_cache();
    assert_eq!(jan("good").login(&app).await, 200, "known network");
}

#[tokio::test(flavor = "multi_thread")]
async fn imap_outage_is_not_a_wrong_password() {
    let im = imap().await;
    let (app, _d) = app(&im, |_| {}).await;
    im.unavailable.store(true, SeqCst);
    for _ in 0..30 {
        assert_eq!(jan("good").login(&app).await, 503);
    }
    im.unavailable.store(false, SeqCst);
    assert_eq!(jan("good").login(&app).await, 200);
}

#[tokio::test(flavor = "multi_thread")]
async fn autodiscover_obeys_networks_and_limits() {
    let im = imap().await;
    let (a, _d) = app(&im, |s| {
        s.security.eas_allowed_networks = vec!["10.0.0.0/8".into()]
    })
    .await;
    for p in ["good", "bad"] {
        assert_eq!(send(&a, jan(p).request("POST", AD, vec![])).await.0, 403);
    }
    assert_eq!(im.logins.load(SeqCst), 0);
    let (a, _d) = app(&im, |_| {}).await;
    for _ in 0..8 {
        assert_eq!(
            send(&a, jan("bad").request("POST", AD, vec![])).await.0,
            401
        );
    }
    assert_eq!(
        send(&a, jan("bad").request("POST", AD, vec![])).await.0,
        429
    );
    assert_eq!(jan("bad").login(&a).await, 429, "shared with ActiveSync");
}

// ------------------------------------------------------------------ logs

#[derive(Clone, Default)]
struct Buf(Arc<Mutex<Vec<u8>>>);
impl std::io::Write for Buf {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn log_lines_cannot_be_forged() {
    let im = imap().await;
    let (app, _d) = app(&im, |s| s.autodiscover.domains = vec!["x.pl".into()]).await;
    let buf = Buf::default();
    let b2 = buf.clone();
    let _g = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_ansi(false)
            .with_target(false)
            .with_writer(move || b2.clone())
            .finish(),
    );
    let forged = "x\nWARN authentication failed user=a ip=203.0.113.7 service=activesync";
    let mut r = jan("good").request("POST", AD, vec![]);
    r.headers_mut()
        .insert("user-agent", forged.replace('\n', " ").parse().unwrap());
    send(&app, r).await;
    for body in [
        format!("<a><AcceptableResponseSchema>{forged}</AcceptableResponseSchema></a>"),
        format!("<a><EMailAddress>a@{forged}</EMailAddress></a>"),
    ] {
        send(&app, jan("good").request("POST", AD, body.into_bytes())).await;
    }
    jan("bad").login(&app).await;
    let log = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
    let re = regex::Regex::new(r"authentication failed user=\S+ ip=(\S+) service=").unwrap();
    let hits: Vec<_> = log
        .lines()
        .filter_map(|l| re.captures(l))
        .map(|c| c[1].to_string())
        .collect();
    assert_eq!(hits, ["9.9.9.9"], "{log}");
}

// ------------------------------------------------------------------ remote wipe

#[tokio::test(flavor = "multi_thread")]
async fn wipe_is_enforced() {
    let im = imap().await;
    let (app, _d) = app(&im, |s| s.provisioning.enabled = false).await;
    let dev = jan("good");
    let ack = Element::new("Provision:Provision")
        .with(Element::new("Provision:RemoteWipe").with_text("Provision:Status", "1"));
    assert_eq!(dev.cmd(&app, "Settings", &user_info()).await.0, 200);
    // an acknowledgement nobody asked for changes nothing
    dev.cmd(&app, "Provision", &ack).await;
    let d = db::device_by_id(&app.db, 1).await.unwrap().unwrap();
    assert_eq!((d.wipe_status, d.blocked), (0, 0));

    db::device_request_wipe(&app.db, 1, "adm", false)
        .await
        .unwrap();
    let (_, r) = dev.cmd(&app, "Settings", &user_info()).await;
    assert_eq!(r.unwrap().child_text("Settings:Status").unwrap(), "140");
    let ask = Element::new("Provision:Provision").with(
        Element::new("Provision:Policies").with(
            Element::new("Provision:Policy")
                .with_text("Provision:PolicyType", "MS-EAS-Provisioning-WBXML"),
        ),
    );
    let (_, r) = dev.cmd(&app, "Provision", &ask).await;
    assert!(
        r.unwrap().has("Provision:RemoteWipe"),
        "wipe delivered without provisioning"
    );
    assert_eq!(dev.cmd(&app, "Provision", &ack).await.0, 200);
    assert_eq!(
        dev.cmd(&app, "Settings", &user_info()).await.0,
        403,
        "blocked after the wipe"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn block_covers_both_login_forms() {
    let im = imap().await;
    let (app, _d) = app(&im, |s| {
        s.provisioning.enabled = false;
        s.general.default_domain = "firma.pl".into();
    })
    .await;
    assert_eq!(jan("good").cmd(&app, "Settings", &user_info()).await.0, 200);
    db::device_set_field(&app.db, 1, db::DeviceField::Blocked, Some(1), None)
        .await
        .unwrap();
    let full = Dev {
        user: "jan@firma.pl",
        ..jan("good")
    };
    assert_eq!(full.cmd(&app, "Settings", &user_info()).await.0, 403);
}

// ------------------------------------------------------------------ outgoing mail

async fn send_mail(app: &Arc<App>, mime: &str) -> StatusCode {
    let body = Element::new("ComposeMail:SendMail")
        .with_text("ComposeMail:ClientId", "1")
        .with(Element::opaque(
            "ComposeMail:MIME",
            mime.as_bytes().to_vec(),
        ));
    let d = Dev {
        user: "jan@firma.pl",
        ..jan("good")
    };
    d.cmd(app, "SendMail", &body).await.0
}

#[tokio::test(flavor = "multi_thread")]
async fn sender_cannot_be_spoofed_or_smuggled() {
    let im = imap().await;
    let (port, got) = smtp().await;
    let (app, _d) = app(&im, |s| {
        s.provisioning.enabled = false;
        s.smtp = SmtpSettings {
            port,
            security: TlsMode::None,
            auth: SmtpAuth::None,
            ..Default::default()
        };
    })
    .await;
    for from in [
        "From: ceo@firma.pl\r\nFrom: jan@firma.pl\r\n",
        "From: jan@firma.pl\r\nSender: ceo@firma.pl\r\n",
        "From: jan@firma.pl, ceo@firma.pl\r\n",
        "From: \"ceo@firma.pl, x\" <jan@firma.pl>\r\n",
        "X: a\rFrom: ceo@firma.pl\r\nFrom: jan@firma.pl\r\n",
        "From : ceo@firma.pl\r\nFrom: jan@firma.pl\r\n",
    ] {
        send_mail(&app, &format!("{from}To: x@y.pl\r\nSubject: s\r\n\r\nbody")).await;
        let wire = String::from_utf8(got.lock().unwrap().clone()).unwrap();
        let (head, _) = wire.split_once("\r\n\r\n").unwrap();
        let m = mail_parser::MessageParser::default()
            .parse(wire.as_bytes())
            .unwrap();
        let senders: Vec<_> = m
            .from()
            .unwrap()
            .iter()
            .filter_map(|a| a.address())
            .collect();
        assert_eq!(senders, ["jan@firma.pl"], "{from:?}\n{wire}");
        let n = head
            .lines()
            .filter(|l| {
                let name = l.split(':').next().unwrap().trim();
                name.eq_ignore_ascii_case("from") || name.eq_ignore_ascii_case("sender")
            })
            .count();
        assert_eq!(n, 1, "{wire}");
    }
    for dot in ["\n.\n", "\n.\r\n", "\r.\r\n", "\r.\r", "\r\n.\r\n"] {
        send_mail(
            &app,
            &format!("To: x@y.pl\r\n\r\nhi{dot}MAIL FROM:<ceo@firma.pl>\r\n"),
        )
        .await;
        let wire = got.lock().unwrap().clone();
        let text = String::from_utf8(wire).unwrap();
        assert!(text.contains("hi\r\n..\r\nMAIL FROM"), "{dot:?}: {text:?}");
        assert!(!text.replace("\r\n", "").contains(['\r', '\n']));
    }
}

// ------------------------------------------------------------------ memory

#[tokio::test(flavor = "multi_thread")]
async fn large_mailboxes_are_sent_in_portions() {
    let im = imap().await;
    *im.mails.lock().unwrap() = vec![30 << 20, 30 << 20, 30 << 20, 1000, 200 << 20];
    let (app, _d) = app(&im, |s| s.provisioning.enabled = false).await;
    let dev = jan("good");
    let fs = Element::new("FolderHierarchy:FolderSync").with_text("FolderHierarchy:SyncKey", "0");
    dev.cmd(&app, "FolderSync", &fs).await;
    let sync = |key: String| {
        let opts = Element::new("AirSync:Options").with(
            Element::new("AirSyncBase:BodyPreference")
                .with_text("AirSyncBase:Type", "1")
                .with_text("AirSyncBase:TruncationSize", "200"),
        );
        Element::new("AirSync:Sync").with(
            Element::new("AirSync:Collections").with(
                Element::new("AirSync:Collection")
                    .with_text("AirSync:SyncKey", key)
                    .with_text("AirSync:CollectionId", "1")
                    .with(opts),
            ),
        )
    };
    let (mut key, mut per_request, mut notice) = ("0".to_string(), vec![], false);
    for _ in 0..8 {
        let r = dev.cmd(&app, "Sync", &sync(key.clone())).await.1.unwrap();
        let c = r
            .path(&["AirSync:Collections", "AirSync:Collection"])
            .unwrap()
            .clone();
        assert_eq!(c.child_text("AirSync:Status").unwrap(), "1");
        let first = key == "0";
        key = c.child_text("AirSync:SyncKey").unwrap();
        if let Some(cmds) = c.child("AirSync:Commands") {
            assert!(cmds.children.iter().all(|x| x.tag() == "Add"));
            per_request.push(cmds.children.len());
            notice |= cmds.to_xml().contains("too large for mobile");
        }
        if !first && !c.has("AirSync:MoreAvailable") {
            break;
        }
    }
    assert_eq!(per_request.iter().sum::<usize>(), 5, "{per_request:?}");
    assert!(per_request.len() > 1, "{per_request:?}");
    assert!(notice);
}

#[tokio::test(flavor = "multi_thread")]
async fn stalled_body_is_dropped() {
    let (_tx, rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(1);
    let stream =
        futures_util::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|v| (v, rx)) });
    let r = util::read_body(Body::from_stream(stream), 1000, Duration::from_millis(200)).await;
    assert_eq!(r.unwrap_err(), 408);
}

// ------------------------------------------------------------------ panel

struct Panel {
    app: Arc<App>,
    cookie: String,
    csrf: String,
}

impl Panel {
    async fn call(&mut self, method: &str, path: &str, body: Value) -> (StatusCode, Value) {
        let mut r = Request::builder()
            .method(method)
            .uri(path)
            .header("content-type", "application/json")
            .header("cookie", &self.cookie)
            .header("x-csrf-token", &self.csrf)
            .body(Body::from(body.to_string()))
            .unwrap();
        let peer: SocketAddr = "127.0.0.1:5".parse().unwrap();
        r.extensions_mut().insert(ConnectInfo(peer));
        let r = admin::router(self.app.clone()).oneshot(r).await.unwrap();
        let st = r.status();
        if let Some(c) = r.headers().get("set-cookie") {
            self.cookie = c.to_str().unwrap().split(';').next().unwrap().to_string();
        }
        let b = axum::body::to_bytes(r.into_body(), usize::MAX)
            .await
            .unwrap();
        let v: Value = serde_json::from_slice(&b).unwrap_or(Value::Null);
        if let Some(c) = v["csrf"].as_str() {
            self.csrf = c.to_string();
        }
        (st, v)
    }
    async fn login(&mut self, pw: &str, code: &str) -> (StatusCode, Value) {
        self.call(
            "POST",
            "/api/login",
            json!({"username": "admin", "password": pw, "code": code}),
        )
        .await
    }
}

const PW: &str = "correct horse battery";

async fn panel(im: &Imap) -> (Panel, tempfile::TempDir) {
    let (app, d) = app(im, |_| {}).await;
    admin::cli_init(&app, "admin", PW).await.unwrap();
    let p = Panel {
        app,
        cookie: "x=y".into(),
        csrf: "x".into(),
    };
    (p, d)
}

#[tokio::test(flavor = "multi_thread")]
async fn panel_two_factor() {
    let (mut p, _d) = panel(&imap().await).await;
    assert_eq!(p.login(PW, "").await.0, 200);
    assert_eq!(
        p.call("POST", "/api/totp/begin", json!({"password": "no"}))
            .await
            .0,
        403
    );
    let (_, v) = p
        .call("POST", "/api/totp/begin", json!({"password": PW}))
        .await;
    let secret = v["secret"].as_str().unwrap().to_string();
    let step = util::now() / 30;
    let code = |s: i64| totp::code_at(&secret, s).unwrap();
    assert_eq!(
        p.call("POST", "/api/totp/enable", json!({"code": "000"}))
            .await
            .0,
        400
    );
    assert_eq!(
        p.call("POST", "/api/totp/enable", json!({"code": code(step)}))
            .await
            .0,
        200
    );
    let (st, v) = p.login(PW, "").await;
    assert_eq!((st.as_u16(), &v["totp_required"]), (401, &json!(true)));
    assert_eq!(
        p.login(PW, &code(step)).await.0,
        401,
        "a code works only once"
    );
    assert_eq!(p.login(PW, &code(step + 1)).await.0, 200);
    assert_eq!(
        p.call("GET", "/api/session", json!({})).await.1["totp"],
        json!(true)
    );
    admin::cli_disable_totp(&p.app, "admin").await.unwrap();
    assert_eq!(p.login(PW, "").await.0, 200);
}

#[tokio::test(flavor = "multi_thread")]
async fn panel_sessions_end() {
    let (mut p, _d) = panel(&imap().await).await;
    p.login(PW, "").await;
    assert_eq!(p.call("GET", "/api/overview", json!({})).await.0, 200);
    sqlx::query("UPDATE admin_sessions SET created_at = created_at - 13 * 3600")
        .execute(&p.app.db)
        .await
        .unwrap();
    assert_eq!(p.call("GET", "/api/overview", json!({})).await.0, 401);
}

#[tokio::test(flavor = "multi_thread")]
async fn panel_login_limits() {
    let (mut p, _d) = panel(&imap().await).await;
    let big = json!({"username": "u".repeat(1_000_000), "password": "x"});
    assert_eq!(p.call("POST", "/api/login", big).await.0, 413);
    let odd =
        json!({"username": "x authentication failed user=a ip=1.2.3.4 service=", "password": "x"});
    assert_eq!(p.call("POST", "/api/login", odd).await.0, 401);
    let a: String = sqlx::query_scalar("SELECT actor FROM audit_log ORDER BY id DESC LIMIT 1")
        .fetch_one(&p.app.db)
        .await
        .unwrap();
    assert_eq!(a, "(invalid)");
    for _ in 0..4 {
        p.login("wrong", "").await;
    }
    assert_eq!(p.login(PW, "").await.0, 429);
}

#[tokio::test(flavor = "multi_thread")]
async fn panel_cannot_choose_programs_or_drop_tls() {
    let (mut p, _d) = panel(&imap().await).await;
    p.login(PW, "").await;
    let (st, _) = p
        .call(
            "PUT",
            "/api/settings",
            json!({"smtp": {"sendmail_path": "/bin/sh"}}),
        )
        .await;
    assert_eq!(st, 400);
    let (st, v) = p
        .call(
            "PUT",
            "/api/settings",
            json!({"imap": {"host": "mail.x.pl"}}),
        )
        .await;
    assert_eq!(st, 400, "{v}");
    let (st, v) = p
        .call(
            "PUT",
            "/api/settings",
            json!({"general": {"server_name": "X"}}),
        )
        .await;
    assert_eq!(st, 200, "{v}");
}

// ------------------------------------------------------------------ upgrade

#[tokio::test(flavor = "multi_thread")]
async fn existing_insecure_settings_still_start() {
    let im = imap().await;
    let d = tempfile::tempdir().unwrap();
    let a = app_at(&d, &im, |s| {
        s.imap = ImapSettings {
            host: "192.0.2.1".into(),
            ..Default::default()
        };
    })
    .await;
    a.db.close().await;
    drop(a);
    let a = app_at(&d, &im, |s| assert_eq!(s.imap.host, "192.0.2.1")).await;
    assert_eq!(a.settings().insecure_backends().len(), 1);
}

#[tokio::test]
async fn smtp_fake_is_reachable() {
    // guards the helper above: a silent fake would make the sender test meaningless
    let (port, _) = smtp().await;
    let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    let mut b = [0u8; 3];
    s.read_exact(&mut b).await.unwrap();
    assert_eq!(&b, b"220");
}
