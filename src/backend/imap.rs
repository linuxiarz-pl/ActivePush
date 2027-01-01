//! Minimal, strict async IMAP4rev1 client (RFC 3501 + UIDPLUS, MOVE, SPECIAL-USE, CONDSTORE).
//!
//! Only the subset needed by the ActiveSync gateway is implemented. Every command runs under
//! a timeout, response size is bounded and literals are length checked.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use base64::Engine;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream;

use crate::config::{ImapSettings, TlsMode};
use crate::tls::client_config;

/// Max size of one response (protects against hostile/broken servers). Messages larger than
/// this cannot be synchronised.
const MAX_RESPONSE: usize = 256 * 1024 * 1024;

enum Stream {
    Plain(TcpStream),
    Tls(Box<TlsStream<TcpStream>>),
}

impl AsyncRead for Stream {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.get_mut() {
            Stream::Plain(s) => std::pin::Pin::new(s).poll_read(cx, buf),
            Stream::Tls(s) => std::pin::Pin::new(s.as_mut()).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for Stream {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        match self.get_mut() {
            Stream::Plain(s) => std::pin::Pin::new(s).poll_write(cx, buf),
            Stream::Tls(s) => std::pin::Pin::new(s.as_mut()).poll_write(cx, buf),
        }
    }
    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.get_mut() {
            Stream::Plain(s) => std::pin::Pin::new(s).poll_flush(cx),
            Stream::Tls(s) => std::pin::Pin::new(s.as_mut()).poll_flush(cx),
        }
    }
    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.get_mut() {
            Stream::Plain(s) => std::pin::Pin::new(s).poll_shutdown(cx),
            Stream::Tls(s) => std::pin::Pin::new(s.as_mut()).poll_shutdown(cx),
        }
    }
}

// ------------------------------------------------------------------ values

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Atom(String),
    Str(Vec<u8>),
    List(Vec<Value>),
    Nil,
}

impl Value {
    pub fn as_str(&self) -> Option<String> {
        match self {
            Value::Atom(a) => Some(a.clone()),
            Value::Str(s) => Some(String::from_utf8_lossy(s).into_owned()),
            _ => None,
        }
    }
    pub fn as_u64(&self) -> Option<u64> {
        match self {
            Value::Atom(a) => a.parse().ok(),
            _ => None,
        }
    }
    pub fn as_list(&self) -> &[Value] {
        match self {
            Value::List(l) => l,
            _ => &[],
        }
    }
    pub fn into_bytes(self) -> Vec<u8> {
        match self {
            Value::Str(s) => s,
            Value::Atom(a) => a.into_bytes(),
            _ => Vec::new(),
        }
    }
}

struct Tokenizer<'a> {
    b: &'a [u8],
    p: usize,
}

impl<'a> Tokenizer<'a> {
    fn skip_ws(&mut self) {
        while self.p < self.b.len() && (self.b[self.p] == b' ') {
            self.p += 1;
        }
    }

    fn at_end(&mut self) -> bool {
        self.skip_ws();
        self.p >= self.b.len() || self.b[self.p] == b'\r' || self.b[self.p] == b'\n'
    }

    fn value(&mut self) -> Result<Value> {
        self.skip_ws();
        let c = *self
            .b
            .get(self.p)
            .ok_or_else(|| anyhow!("imap: unexpected end"))?;
        match c {
            b'(' => {
                self.p += 1;
                let mut items = Vec::new();
                loop {
                    self.skip_ws();
                    match self.b.get(self.p) {
                        Some(b')') => {
                            self.p += 1;
                            break;
                        }
                        None => bail!("imap: unterminated list"),
                        _ => items.push(self.value()?),
                    }
                }
                Ok(Value::List(items))
            }
            b'"' => {
                self.p += 1;
                let mut out = Vec::new();
                loop {
                    let c = *self
                        .b
                        .get(self.p)
                        .ok_or_else(|| anyhow!("imap: unterminated string"))?;
                    self.p += 1;
                    match c {
                        b'\\' => {
                            let n = *self
                                .b
                                .get(self.p)
                                .ok_or_else(|| anyhow!("imap: bad escape"))?;
                            self.p += 1;
                            out.push(n);
                        }
                        b'"' => break,
                        _ => out.push(c),
                    }
                }
                Ok(Value::Str(out))
            }
            b'{' => {
                let close = self.b[self.p..]
                    .iter()
                    .position(|c| *c == b'}')
                    .ok_or_else(|| anyhow!("imap: bad literal"))?;
                let num =
                    std::str::from_utf8(&self.b[self.p + 1..self.p + close])?.trim_end_matches('+');
                let n: usize = num.parse()?;
                self.p += close + 1;
                if self.b.get(self.p) == Some(&b'\r') {
                    self.p += 1;
                }
                if self.b.get(self.p) == Some(&b'\n') {
                    self.p += 1;
                }
                if self.p + n > self.b.len() {
                    bail!("imap: literal overflow");
                }
                let v = self.b[self.p..self.p + n].to_vec();
                self.p += n;
                Ok(Value::Str(v))
            }
            _ => {
                let start = self.p;
                let mut depth = 0i32;
                while self.p < self.b.len() {
                    let c = self.b[self.p];
                    if c == b'[' {
                        depth += 1;
                    } else if c == b']' {
                        depth -= 1;
                    } else if depth <= 0
                        && (c == b' ' || c == b'(' || c == b')' || c == b'\r' || c == b'\n')
                    {
                        break;
                    }
                    self.p += 1;
                }
                let atom = String::from_utf8_lossy(&self.b[start..self.p]).into_owned();
                if atom.eq_ignore_ascii_case("NIL") {
                    Ok(Value::Nil)
                } else {
                    Ok(Value::Atom(atom))
                }
            }
        }
    }

    fn rest_text(&mut self) -> String {
        self.skip_ws();
        let s = String::from_utf8_lossy(&self.b[self.p..])
            .trim_end()
            .to_string();
        self.p = self.b.len();
        s
    }
}

#[derive(Debug)]
pub struct Untagged {
    pub raw: Vec<u8>,
}

impl Untagged {
    /// Tokenize the untagged response (without the leading `* `).
    pub fn values(&self) -> Result<Vec<Value>> {
        let mut t = Tokenizer {
            b: &self.raw[2..],
            p: 0,
        };
        let mut out = Vec::new();
        // status responses carry free text; only tokenize the leading code
        let first = t.value()?;
        let is_status = matches!(&first, Value::Atom(a) if ["OK","NO","BAD","BYE","PREAUTH"].contains(&a.to_ascii_uppercase().as_str()));
        out.push(first);
        if is_status {
            t.skip_ws();
            if t.b.get(t.p) == Some(&b'[') {
                let v = t.value()?;
                out.push(v);
            }
            out.push(Value::Str(t.rest_text().into_bytes()));
            return Ok(out);
        }
        while !t.at_end() {
            out.push(t.value()?);
        }
        Ok(out)
    }

    pub fn kind(&self) -> String {
        // `* 12 FETCH` -> FETCH ; `* LIST` -> LIST
        let s = String::from_utf8_lossy(&self.raw[2..self.raw.len().min(64)]).to_string();
        let mut parts = s.split_whitespace();
        let a = parts.next().unwrap_or("").to_ascii_uppercase();
        if a.chars().all(|c| c.is_ascii_digit()) {
            parts.next().unwrap_or("").to_ascii_uppercase()
        } else {
            a
        }
    }
}

#[derive(Debug, Clone)]
pub struct Mailbox {
    pub name: String,
    pub delimiter: Option<char>,
    pub attributes: Vec<String>,
}

impl Mailbox {
    pub fn has_attr(&self, a: &str) -> bool {
        self.attributes.iter().any(|x| x.eq_ignore_ascii_case(a))
    }
}

#[derive(Debug, Clone, Default)]
pub struct MailboxStatus {
    pub messages: u32,
    pub uidnext: u32,
    pub uidvalidity: u32,
    pub unseen: u32,
    pub highestmodseq: u64,
}

#[derive(Debug, Clone)]
pub struct FlagInfo {
    pub uid: u32,
    pub flags: Vec<String>,
    pub size: u32,
}

#[derive(Debug, Clone)]
pub struct FetchedMessage {
    pub uid: u32,
    pub flags: Vec<String>,
    pub internal_date: Option<chrono::DateTime<chrono::Utc>>,
    pub body: Vec<u8>,
    pub size: u32,
}

pub struct ImapConn {
    io: BufReader<Stream>,
    tag: u32,
    pub caps: Vec<String>,
    pub selected: Option<String>,
    pub uidvalidity: u32,
    timeout: Duration,
    pub last_used: std::time::Instant,
    pub broken: bool,
    /// Bytes read while waiting in IDLE that do not yet form a full line.
    idle_buf: Vec<u8>,
    idle_tag: Option<String>,
}

/// One unsolicited line received while a connection waits in IDLE.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdleEvent {
    /// `* STATUS <mailbox> (...)` sent for a NOTIFY-watched mailbox (raw, still UTF-7 encoded).
    Status(String),
    /// `* n EXISTS` / `EXPUNGE` / `FETCH` / `VANISHED` for the selected mailbox.
    Selected,
    /// The server is closing the connection.
    Bye,
    /// Keep-alive (`* OK Still here`), continuation or anything else without meaning here.
    Other,
}

impl ImapConn {
    pub async fn connect(cfg: &ImapSettings) -> Result<Self> {
        let timeout = Duration::from_secs(cfg.timeout_secs.max(5));
        let addr = format!("{}:{}", cfg.host, cfg.port);
        let tcp = tokio::time::timeout(timeout, TcpStream::connect(&addr))
            .await
            .map_err(|_| anyhow!("IMAP connect timeout ({addr})"))?
            .with_context(|| format!("IMAP connect {addr}"))?;
        let _ = tcp.set_nodelay(true);
        let stream = if cfg.security == TlsMode::Tls {
            Stream::Tls(Box::new(tls_wrap(tcp, &cfg.host, cfg.verify_tls).await?))
        } else {
            Stream::Plain(tcp)
        };
        let mut conn = ImapConn {
            io: BufReader::with_capacity(64 * 1024, stream),
            tag: 0,
            caps: Vec::new(),
            selected: None,
            uidvalidity: 0,
            timeout,
            last_used: std::time::Instant::now(),
            broken: false,
            idle_buf: Vec::new(),
            idle_tag: None,
        };
        let greeting = conn.read_line_full().await?;
        if !greeting.starts_with(b"* OK") && !greeting.starts_with(b"* PREAUTH") {
            bail!(
                "IMAP greeting rejected: {}",
                String::from_utf8_lossy(&greeting).trim()
            );
        }
        conn.capability().await?;
        if cfg.security == TlsMode::StartTls {
            if !conn.has_cap("STARTTLS") {
                bail!("IMAP server does not offer STARTTLS");
            }
            conn.run("STARTTLS").await?;
            let inner = conn.io.into_inner();
            let tcp = match inner {
                Stream::Plain(t) => t,
                Stream::Tls(_) => bail!("already TLS"),
            };
            conn.io = BufReader::with_capacity(
                64 * 1024,
                Stream::Tls(Box::new(tls_wrap(tcp, &cfg.host, cfg.verify_tls).await?)),
            );
            conn.capability().await?;
        }
        Ok(conn)
    }

    pub fn has_cap(&self, c: &str) -> bool {
        self.caps.iter().any(|x| x.eq_ignore_ascii_case(c))
    }

    async fn capability(&mut self) -> Result<()> {
        let (untagged, _) = self.run("CAPABILITY").await?;
        for u in untagged {
            if u.kind() == "CAPABILITY" {
                self.caps = String::from_utf8_lossy(&u.raw[2..])
                    .split_whitespace()
                    .skip(1)
                    .map(|s| s.to_ascii_uppercase())
                    .collect();
            }
        }
        Ok(())
    }

    pub async fn login(&mut self, user: &str, pass: &str) -> Result<bool> {
        let res = if self.has_cap("AUTH=PLAIN") {
            let mut raw = Vec::with_capacity(user.len() + pass.len() + 2);
            raw.push(0);
            raw.extend_from_slice(user.as_bytes());
            raw.push(0);
            raw.extend_from_slice(pass.as_bytes());
            let b64 = base64::engine::general_purpose::STANDARD.encode(&raw);
            zeroize::Zeroize::zeroize(&mut raw);
            if self.has_cap("SASL-IR") {
                self.run_secret(&format!("AUTHENTICATE PLAIN {b64}")).await
            } else {
                self.run_with_continuation("AUTHENTICATE PLAIN", b64.as_bytes())
                    .await
            }
        } else {
            if self.has_cap("LOGINDISABLED") {
                bail!("IMAP LOGIN disabled and AUTH=PLAIN not offered (TLS required?)");
            }
            let cmd = format!("LOGIN {} {}", quote(user), quote(pass));
            self.run_secret(&cmd).await
        };
        match res {
            Ok(_) => {
                // capabilities may change after login
                let _ = self.capability().await;
                Ok(true)
            }
            Err(e) => {
                let msg = e.to_string();
                if msg.contains("IMAP NO") || msg.contains("IMAP BAD") {
                    Ok(false)
                } else {
                    Err(e)
                }
            }
        }
    }

    pub async fn logout(&mut self) {
        let _ = tokio::time::timeout(Duration::from_secs(2), self.run("LOGOUT")).await;
    }

    pub async fn noop(&mut self) -> Result<()> {
        self.run("NOOP").await.map(|_| ())
    }

    pub async fn list(&mut self) -> Result<Vec<Mailbox>> {
        let cmd = if self.has_cap("SPECIAL-USE") && self.has_cap("LIST-EXTENDED") {
            "LIST \"\" \"*\" RETURN (SPECIAL-USE)"
        } else {
            "LIST \"\" \"*\""
        };
        let (untagged, _) = self.run(cmd).await?;
        let mut out = Vec::new();
        for u in untagged {
            if u.kind() != "LIST" {
                continue;
            }
            let v = u.values()?;
            // LIST (attrs) "delim" name
            if v.len() < 4 {
                continue;
            }
            let attrs = v[1]
                .as_list()
                .iter()
                .filter_map(|a| a.as_str())
                .collect::<Vec<_>>();
            let delim = v[2].as_str().and_then(|s| s.chars().next());
            let name = match v[3].as_str() {
                Some(n) => n,
                None => continue,
            };
            out.push(Mailbox {
                name,
                delimiter: delim,
                attributes: attrs,
            });
        }
        Ok(out)
    }

    /// Leave the selected mailbox without expunging (UNSELECT, RFC 3691).
    pub async fn unselect(&mut self) -> Result<()> {
        if self.selected.is_some() {
            if self.has_cap("UNSELECT") {
                self.run("UNSELECT").await?;
            } else {
                // EXAMINE of a non-existent mailbox leaves the selected state without CLOSE's expunge
                let _ = self.run("EXAMINE \"\"").await;
            }
            self.selected = None;
        }
        Ok(())
    }

    pub async fn status(&mut self, mailbox: &str) -> Result<MailboxStatus> {
        // STATUS on the selected mailbox may report the (stale) session view
        if self.selected.as_deref() == Some(mailbox) {
            self.unselect().await?;
        }
        let items = if self.has_cap("CONDSTORE") {
            "(MESSAGES UIDNEXT UIDVALIDITY UNSEEN HIGHESTMODSEQ)"
        } else {
            "(MESSAGES UIDNEXT UIDVALIDITY UNSEEN)"
        };
        let (untagged, _) = self
            .run(&format!("STATUS {} {items}", quote(mailbox)))
            .await?;
        let mut st = MailboxStatus::default();
        for u in untagged {
            if u.kind() != "STATUS" {
                continue;
            }
            let v = u.values()?;
            if let Some(Value::List(l)) = v.get(2) {
                let mut it = l.iter();
                while let (Some(k), Some(val)) = (it.next(), it.next()) {
                    let n = val.as_u64().unwrap_or(0);
                    match k.as_str().unwrap_or_default().to_ascii_uppercase().as_str() {
                        "MESSAGES" => st.messages = n.min(u32::MAX as u64) as u32,
                        "UIDNEXT" => st.uidnext = u32::try_from(n).unwrap_or(0),
                        "UIDVALIDITY" => st.uidvalidity = u32::try_from(n).unwrap_or(0),
                        "UNSEEN" => st.unseen = n.min(u32::MAX as u64) as u32,
                        "HIGHESTMODSEQ" => st.highestmodseq = n,
                        _ => {}
                    }
                }
            }
        }
        Ok(st)
    }

    pub async fn select(&mut self, mailbox: &str) -> Result<u32> {
        if self.selected.as_deref() == Some(mailbox) {
            // refresh the view of the already selected mailbox (new EXISTS/EXPUNGE)
            self.run("NOOP").await?;
            return Ok(self.uidvalidity);
        }
        self.selected = None;
        let (untagged, _) = self.run(&format!("SELECT {}", quote(mailbox))).await?;
        let mut uv = 0;
        for u in untagged {
            let s = String::from_utf8_lossy(&u.raw);
            if let Some(i) = s.find("[UIDVALIDITY ") {
                uv = s[i + 13..]
                    .split(']')
                    .next()
                    .and_then(|x| x.trim().parse().ok())
                    .unwrap_or(0);
            }
        }
        self.selected = Some(mailbox.to_string());
        self.uidvalidity = uv;
        Ok(uv)
    }

    pub async fn uid_search(&mut self, criteria: &str) -> Result<Vec<u32>> {
        let (untagged, _) = self.run(&format!("UID SEARCH {criteria}")).await?;
        let mut out = Vec::new();
        for u in untagged {
            if u.kind() == "SEARCH" {
                for v in String::from_utf8_lossy(&u.raw[2..])
                    .split_whitespace()
                    .skip(1)
                {
                    if let Ok(n) = v.parse() {
                        out.push(n);
                    }
                }
            }
        }
        out.sort_unstable();
        Ok(out)
    }

    /// UID SEARCH with a UTF-8 charset and literal argument (for user supplied text).
    pub async fn uid_search_text(
        &mut self,
        key: &str,
        text: &str,
        extra: &str,
    ) -> Result<Vec<u32>> {
        let lit = text.as_bytes();
        let cmd = format!("UID SEARCH CHARSET UTF-8 {extra}{key} {{{}}}", lit.len());
        let (untagged, _) = self.run_with_continuation(&cmd, lit).await?;
        let mut out = Vec::new();
        for u in untagged {
            if u.kind() == "SEARCH" {
                for v in String::from_utf8_lossy(&u.raw[2..])
                    .split_whitespace()
                    .skip(1)
                {
                    if let Ok(n) = v.parse() {
                        out.push(n);
                    }
                }
            }
        }
        out.sort_unstable();
        Ok(out)
    }

    pub async fn uid_fetch_flags(&mut self, set: &str) -> Result<Vec<FlagInfo>> {
        let (untagged, _) = self
            .run(&format!("UID FETCH {set} (UID FLAGS RFC822.SIZE)"))
            .await?;
        let mut out = Vec::new();
        for u in untagged {
            if u.kind() != "FETCH" {
                continue;
            }
            let v = u.values()?;
            let Some(Value::List(items)) = v.get(2) else {
                continue;
            };
            let mut info = FlagInfo {
                uid: 0,
                flags: vec![],
                size: 0,
            };
            let mut it = items.iter();
            while let (Some(k), Some(val)) = (it.next(), it.next()) {
                match k.as_str().unwrap_or_default().to_ascii_uppercase().as_str() {
                    "UID" => {
                        info.uid = val
                            .as_u64()
                            .and_then(|n| u32::try_from(n).ok())
                            .unwrap_or(0)
                    }
                    "RFC822.SIZE" => {
                        info.size = val
                            .as_u64()
                            .map(|n| n.min(u32::MAX as u64) as u32)
                            .unwrap_or(0)
                    }
                    "FLAGS" => {
                        info.flags = val.as_list().iter().filter_map(|f| f.as_str()).collect()
                    }
                    _ => {}
                }
            }
            if info.uid > 0 {
                out.push(info);
            }
        }
        Ok(out)
    }

    /// Fetch full messages (BODY.PEEK[] does not set \Seen).
    pub async fn uid_fetch_full(&mut self, set: &str) -> Result<Vec<FetchedMessage>> {
        self.uid_fetch_section(set, "BODY.PEEK[]").await
    }

    /// Fetch only headers (cheap listing for search results).
    pub async fn uid_fetch_headers(&mut self, set: &str) -> Result<Vec<FetchedMessage>> {
        self.uid_fetch_section(set, "BODY.PEEK[HEADER]").await
    }

    async fn uid_fetch_section(&mut self, set: &str, section: &str) -> Result<Vec<FetchedMessage>> {
        let (untagged, _) = self
            .run(&format!(
                "UID FETCH {set} (UID FLAGS INTERNALDATE RFC822.SIZE {section})"
            ))
            .await?;
        let mut out = Vec::new();
        for u in untagged {
            if u.kind() != "FETCH" {
                continue;
            }
            let v = u.values()?;
            let Some(Value::List(items)) = v.get(2) else {
                continue;
            };
            let mut m = FetchedMessage {
                uid: 0,
                flags: vec![],
                internal_date: None,
                body: vec![],
                size: 0,
            };
            let mut it = items.iter().cloned();
            while let (Some(k), Some(val)) = (it.next(), it.next()) {
                let key = k.as_str().unwrap_or_default().to_ascii_uppercase();
                match key.as_str() {
                    "UID" => {
                        m.uid = val
                            .as_u64()
                            .and_then(|n| u32::try_from(n).ok())
                            .unwrap_or(0)
                    }
                    "RFC822.SIZE" => {
                        m.size = val
                            .as_u64()
                            .map(|n| n.min(u32::MAX as u64) as u32)
                            .unwrap_or(0)
                    }
                    "FLAGS" => m.flags = val.as_list().iter().filter_map(|f| f.as_str()).collect(),
                    "INTERNALDATE" => {
                        m.internal_date = val.as_str().and_then(|s| {
                            chrono::DateTime::parse_from_str(&s, "%d-%b-%Y %H:%M:%S %z")
                                .ok()
                                .map(|d| d.with_timezone(&chrono::Utc))
                        })
                    }
                    k if k.starts_with("BODY[") => m.body = val.into_bytes(),
                    _ => {}
                }
            }
            if m.uid > 0 {
                out.push(m);
            }
        }
        Ok(out)
    }

    pub async fn uid_store(&mut self, uid: u32, op: &str, flags: &str) -> Result<()> {
        self.run(&format!("UID STORE {uid} {op}FLAGS.SILENT ({flags})"))
            .await
            .map(|_| ())
    }

    /// Move a message; returns the new UID when the server reports COPYUID.
    pub async fn uid_move(&mut self, uid: u32, dest: &str) -> Result<Option<u32>> {
        if self.has_cap("MOVE") {
            let (untagged, tagged) = self.run(&format!("UID MOVE {uid} {}", quote(dest))).await?;
            let mut all: Vec<String> = untagged
                .iter()
                .map(|u| String::from_utf8_lossy(&u.raw).into_owned())
                .collect();
            all.push(tagged);
            return Ok(all.iter().find_map(|s| parse_copyuid(s)));
        }
        let (_, tagged) = self.run(&format!("UID COPY {uid} {}", quote(dest))).await?;
        let new_uid = parse_copyuid(&tagged);
        self.uid_store(uid, "+", "\\Deleted").await?;
        self.uid_expunge(uid).await?;
        Ok(new_uid)
    }

    pub async fn uid_expunge(&mut self, uid: u32) -> Result<()> {
        if self.has_cap("UIDPLUS") {
            self.run(&format!("UID EXPUNGE {uid}")).await.map(|_| ())
        } else {
            // Plain EXPUNGE removes every message currently marked \Deleted in
            // the selected mailbox. Without UIDPLUS we cannot safely expunge
            // just this UID, so leave it marked deleted; ActiveSync listings
            // already exclude \Deleted messages.
            tracing::debug!(uid, "UIDPLUS unavailable; leaving message marked deleted");
            Ok(())
        }
    }

    pub async fn append(&mut self, mailbox: &str, flags: &str, data: &[u8]) -> Result<Option<u32>> {
        let cmd = format!("APPEND {} ({flags}) {{{}}}", quote(mailbox), data.len());
        let (_, tagged) = self.run_with_continuation(&cmd, data).await?;
        // [APPENDUID uidvalidity uid]
        Ok(tagged.find("[APPENDUID ").and_then(|i| {
            tagged[i + 11..]
                .split(']')
                .next()
                .and_then(|s| s.split_whitespace().nth(1))
                .and_then(|s| s.parse().ok())
        }))
    }

    pub async fn create(&mut self, mailbox: &str) -> Result<()> {
        self.run(&format!("CREATE {}", quote(mailbox))).await?;
        let _ = self.run(&format!("SUBSCRIBE {}", quote(mailbox))).await;
        Ok(())
    }

    pub async fn rename(&mut self, from: &str, to: &str) -> Result<()> {
        if self.selected.as_deref() == Some(from) {
            self.selected = None;
        }
        self.run(&format!("RENAME {} {}", quote(from), quote(to)))
            .await?;
        let _ = self.run(&format!("UNSUBSCRIBE {}", quote(from))).await;
        let _ = self.run(&format!("SUBSCRIBE {}", quote(to))).await;
        Ok(())
    }

    pub async fn delete(&mut self, mailbox: &str) -> Result<()> {
        if self.selected.as_deref() == Some(mailbox) {
            self.run("CLOSE").await.ok();
            self.selected = None;
        }
        let _ = self.run(&format!("UNSUBSCRIBE {}", quote(mailbox))).await;
        self.run(&format!("DELETE {}", quote(mailbox)))
            .await
            .map(|_| ())
    }

    // ------------------------------------------------------------- push (IDLE / NOTIFY)

    /// Open a mailbox read-only (no \Recent or \Seen side effects).
    pub async fn examine(&mut self, mailbox: &str) -> Result<()> {
        self.selected = None;
        self.run(&format!("EXAMINE {}", quote(mailbox))).await?;
        Ok(())
    }

    /// RFC 5465: ask for STATUS notifications about the given mailboxes.
    pub async fn notify_set(&mut self, mailboxes: &[String]) -> Result<()> {
        let list = mailboxes
            .iter()
            .map(|m| quote(m))
            .collect::<Vec<_>>()
            .join(" ");
        self.run(&format!(
            "NOTIFY SET (MAILBOXES ({list}) (MessageNew MessageExpunge FlagChange))"
        ))
        .await?;
        Ok(())
    }

    /// Enter IDLE (RFC 2177). Lines are then read with [`ImapConn::idle_next`] until
    /// [`ImapConn::idle_done`] is called.
    pub async fn idle_start(&mut self) -> Result<Vec<IdleEvent>> {
        if self.broken {
            bail!("IMAP connection is broken");
        }
        let tag = self.next_tag();
        let timeout = self.timeout;
        let res = tokio::time::timeout(timeout, async {
            self.send_line(format!("{tag} IDLE").as_bytes()).await?;
            let mut early = Vec::new();
            loop {
                let line = self.idle_line().await?;
                if line.starts_with(b"+") {
                    return Ok(early);
                }
                if line.starts_with(tag.as_bytes()) {
                    bail!(
                        "IMAP IDLE rejected: {}",
                        String::from_utf8_lossy(&line).trim()
                    );
                }
                early.push(classify_idle_line(&line));
            }
        })
        .await
        .unwrap_or_else(|_| Err(anyhow!("IMAP IDLE start timeout")));
        match res {
            Ok(early) => {
                self.idle_tag = Some(tag);
                Ok(early)
            }
            Err(e) => {
                self.broken = true;
                Err(e)
            }
        }
    }

    /// Wait for the next unsolicited line during IDLE. Cancel safe: it can be used in
    /// `tokio::select!` and no partially received line is lost.
    pub async fn idle_next(&mut self) -> Result<IdleEvent> {
        let line = self.idle_line().await?;
        let ev = classify_idle_line(&line);
        if ev == IdleEvent::Bye {
            self.broken = true;
        }
        Ok(ev)
    }

    /// Leave IDLE and wait for its tagged completion.
    pub async fn idle_done(&mut self) -> Result<()> {
        let Some(tag) = self.idle_tag.take() else {
            return Ok(());
        };
        let timeout = self.timeout;
        let res = tokio::time::timeout(timeout, async {
            self.send_line(b"DONE").await?;
            loop {
                let line = self.idle_line().await?;
                if line.starts_with(tag.as_bytes()) {
                    return Ok(());
                }
            }
        })
        .await
        .unwrap_or_else(|_| Err(anyhow!("IMAP IDLE end timeout")));
        self.last_used = std::time::Instant::now();
        if res.is_err() || !self.idle_buf.is_empty() {
            // anything left over would desynchronise the normal command path
            self.broken = true;
        }
        res
    }

    /// Cancel-safe line reader: data moves from the BufReader into `idle_buf` without an
    /// await point in between, so dropping the future never loses bytes.
    async fn idle_line(&mut self) -> Result<Vec<u8>> {
        loop {
            if let Some(pos) = self.idle_buf.iter().position(|b| *b == b'\n') {
                return Ok(self.idle_buf.drain(..=pos).collect());
            }
            let chunk = match self.io.fill_buf().await {
                Ok(c) => c,
                Err(e) => {
                    self.broken = true;
                    return Err(e.into());
                }
            };
            if chunk.is_empty() {
                self.broken = true;
                bail!("IMAP connection closed");
            }
            let n = chunk.len();
            self.idle_buf.extend_from_slice(chunk);
            self.io.consume(n);
            if self.idle_buf.len() > 1024 * 1024 {
                self.broken = true;
                bail!("IMAP IDLE line too long");
            }
        }
    }

    // ------------------------------------------------------------- plumbing

    async fn send_line(&mut self, line: &[u8]) -> Result<()> {
        let s = self.io.get_mut();
        s.write_all(line).await?;
        s.write_all(b"\r\n").await?;
        s.flush().await?;
        Ok(())
    }

    fn next_tag(&mut self) -> String {
        self.tag += 1;
        format!("A{:04}", self.tag)
    }

    pub async fn run(&mut self, cmd: &str) -> Result<(Vec<Untagged>, String)> {
        self.run_inner(cmd, None, false).await
    }

    async fn run_secret(&mut self, cmd: &str) -> Result<(Vec<Untagged>, String)> {
        self.run_inner(cmd, None, true).await
    }

    async fn run_with_continuation(
        &mut self,
        cmd: &str,
        payload: &[u8],
    ) -> Result<(Vec<Untagged>, String)> {
        self.run_inner(cmd, Some(payload), false).await
    }

    async fn run_inner(
        &mut self,
        cmd: &str,
        payload: Option<&[u8]>,
        secret: bool,
    ) -> Result<(Vec<Untagged>, String)> {
        if self.broken {
            bail!("IMAP connection is broken");
        }
        let timeout = self.timeout;
        let fut = self.run_raw(cmd, payload);
        let res = match tokio::time::timeout(timeout, fut).await {
            Ok(r) => r,
            Err(_) => {
                self.broken = true;
                Err(anyhow!("IMAP command timeout"))
            }
        };
        self.last_used = std::time::Instant::now();
        if let Err(e) = &res {
            let m = e.to_string();
            if !(m.contains("IMAP NO") || m.contains("IMAP BAD")) {
                self.broken = true;
            }
            if secret && is_temporary_refusal(&m) {
                return Err(anyhow!("IMAP login temporarily unavailable"));
            }
            if secret {
                return Err(anyhow!("{}", m.split(':').next().unwrap_or("IMAP error")));
            }
        }
        res
    }

    async fn run_raw(
        &mut self,
        cmd: &str,
        payload: Option<&[u8]>,
    ) -> Result<(Vec<Untagged>, String)> {
        let tag = self.next_tag();
        self.send_line(format!("{tag} {cmd}").as_bytes()).await?;
        let mut untagged = Vec::new();
        let mut payload_sent = payload.is_none();
        loop {
            let line = self.read_line_full().await?;
            if line.starts_with(b"+") {
                if let Some(p) = payload.filter(|_| !payload_sent) {
                    let s = self.io.get_mut();
                    s.write_all(p).await?;
                    s.write_all(b"\r\n").await?;
                    s.flush().await?;
                    payload_sent = true;
                    continue;
                }
                // unexpected continuation (e.g. SASL challenge): cancel
                self.send_line(b"*").await?;
                continue;
            }
            if line.starts_with(b"* ") {
                if line.len() > 6 && line[2..].starts_with(b"BYE") {
                    self.broken = true;
                }
                untagged.push(Untagged { raw: line });
                continue;
            }
            if line.starts_with(tag.as_bytes()) {
                let rest = String::from_utf8_lossy(&line[tag.len()..])
                    .trim()
                    .to_string();
                let upper = rest.to_ascii_uppercase();
                if upper.starts_with("OK") {
                    return Ok((untagged, rest));
                }
                let verb = cmd.split_whitespace().next().unwrap_or("");
                if upper.starts_with("NO") {
                    bail!("IMAP NO ({verb}): {}", truncate(&rest, 200));
                }
                bail!("IMAP BAD ({verb}): {}", truncate(&rest, 200));
            }
            // stray line, ignore
        }
    }

    /// Read one logical response line including any literal payloads.
    async fn read_line_full(&mut self) -> Result<Vec<u8>> {
        let mut buf: Vec<u8> = Vec::with_capacity(256);
        loop {
            let start = buf.len();
            let n = self.io.read_until(b'\n', &mut buf).await?;
            if n == 0 {
                self.broken = true;
                bail!("IMAP connection closed");
            }
            if buf.len() > MAX_RESPONSE {
                self.broken = true;
                bail!("IMAP response too large");
            }
            let chunk = &buf[start..];
            // literal at end of line: {123}\r\n
            let trimmed = chunk
                .strip_suffix(b"\r\n")
                .or_else(|| chunk.strip_suffix(b"\n"));
            if let Some(t) = trimmed {
                if t.ends_with(b"}") {
                    if let Some(open) = t.iter().rposition(|c| *c == b'{') {
                        let num = std::str::from_utf8(&t[open + 1..t.len() - 1])
                            .unwrap_or("")
                            .trim_end_matches('+');
                        if let Ok(len) = num.parse::<usize>() {
                            if buf.len() + len > MAX_RESPONSE {
                                self.broken = true;
                                bail!("IMAP literal too large");
                            }
                            let old = buf.len();
                            buf.resize(old + len, 0);
                            self.io.read_exact(&mut buf[old..]).await?;
                            continue;
                        }
                    }
                }
            }
            return Ok(buf);
        }
    }
}

/// RFC 5530 response codes that say nothing about the password (authentication backend down,
/// connection or quota limits). Counting them as wrong passwords would lock everybody out.
fn is_temporary_refusal(msg: &str) -> bool {
    let m = msg.to_ascii_uppercase();
    [
        "[UNAVAILABLE]",
        "[INUSE]",
        "[LIMIT]",
        "[SERVERBUG]",
        "[CONTACTADMIN]",
    ]
    .iter()
    .any(|c| m.contains(c))
}

/// Classify one line received during IDLE.
pub fn classify_idle_line(line: &[u8]) -> IdleEvent {
    if !line.starts_with(b"* ") {
        return IdleEvent::Other;
    }
    let text = String::from_utf8_lossy(&line[2..]);
    let mut parts = text.split_whitespace();
    let first = parts.next().unwrap_or("").to_ascii_uppercase();
    match first.as_str() {
        "BYE" => return IdleEvent::Bye,
        "STATUS" => {
            let u = Untagged { raw: line.to_vec() };
            if let Ok(v) = u.values() {
                if let Some(name) = v.get(1).and_then(|n| n.as_str()) {
                    return IdleEvent::Status(name);
                }
            }
            return IdleEvent::Other;
        }
        "VANISHED" => return IdleEvent::Selected,
        _ => {}
    }
    if first.chars().all(|c| c.is_ascii_digit()) && !first.is_empty() {
        let what = parts.next().unwrap_or("").to_ascii_uppercase();
        if matches!(what.as_str(), "EXISTS" | "EXPUNGE" | "FETCH") {
            return IdleEvent::Selected;
        }
    }
    IdleEvent::Other
}

fn truncate(s: &str, n: usize) -> String {
    if s.len() <= n {
        s.to_string()
    } else {
        let mut i = n;
        while !s.is_char_boundary(i) {
            i -= 1;
        }
        format!("{}…", &s[..i])
    }
}

fn parse_copyuid(s: &str) -> Option<u32> {
    let i = s.find("[COPYUID ")?;
    let inner = s[i + 9..].split(']').next()?;
    let dst = inner.split_whitespace().nth(2)?;
    // single uid expected
    dst.split(':').next()?.split(',').next()?.parse().ok()
}

/// Quote an IMAP string (UTF-8 safe for mailbox names already encoded in modified UTF-7).
pub fn quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        if c == '"' || c == '\\' {
            out.push('\\');
        }
        if c == '\r' || c == '\n' {
            continue;
        }
        out.push(c);
    }
    out.push('"');
    out
}

async fn tls_wrap(tcp: TcpStream, host: &str, verify: bool) -> Result<TlsStream<TcpStream>> {
    let cfg: Arc<rustls::ClientConfig> = client_config(verify);
    let connector = tokio_rustls::TlsConnector::from(cfg);
    let name = rustls::pki_types::ServerName::try_from(host.to_string())
        .map_err(|_| anyhow!("invalid TLS server name {host}"))?;
    connector.connect(name, tcp).await.context("TLS handshake")
}

// ------------------------------------------------------------- modified UTF-7

/// Decode an IMAP modified UTF-7 mailbox name (RFC 3501 5.1.3).
pub fn utf7_decode(s: &str) -> String {
    let mut out = String::new();
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '&' {
            out.push(c);
            continue;
        }
        let mut b64 = String::new();
        for d in chars.by_ref() {
            if d == '-' {
                break;
            }
            b64.push(if d == ',' { '/' } else { d });
        }
        if b64.is_empty() {
            out.push('&');
            continue;
        }
        let bytes = base64::engine::general_purpose::STANDARD_NO_PAD
            .decode(b64.trim_end_matches('='))
            .unwrap_or_default();
        let units: Vec<u16> = bytes
            .chunks(2)
            .filter(|c| c.len() == 2)
            .map(|c| u16::from_be_bytes([c[0], c[1]]))
            .collect();
        out.push_str(&String::from_utf16_lossy(&units));
    }
    out
}

pub fn utf7_encode(s: &str) -> String {
    let mut out = String::new();
    let mut pending: Vec<u16> = Vec::new();
    let flush = |pending: &mut Vec<u16>, out: &mut String| {
        if pending.is_empty() {
            return;
        }
        let bytes: Vec<u8> = pending.iter().flat_map(|u| u.to_be_bytes()).collect();
        let enc = base64::engine::general_purpose::STANDARD_NO_PAD
            .encode(bytes)
            .replace('/', ",");
        out.push('&');
        out.push_str(&enc);
        out.push('-');
        pending.clear();
    };
    for c in s.chars() {
        if (' '..='~').contains(&c) {
            flush(&mut pending, &mut out);
            if c == '&' {
                out.push_str("&-");
            } else {
                out.push(c);
            }
        } else {
            let mut buf = [0u16; 2];
            pending.extend_from_slice(c.encode_utf16(&mut buf));
        }
    }
    flush(&mut pending, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf7_roundtrip() {
        for s in ["INBOX", "Wysłane", "Kosz & śmieci", "日本語", "a&b"] {
            assert_eq!(utf7_decode(&utf7_encode(s)), s);
        }
        assert_eq!(utf7_decode("Wys&AUI-ane"), "Wysłane");
        assert_eq!(utf7_encode("Wysłane"), "Wys&AUI-ane");
    }

    #[test]
    fn tokenize_fetch() {
        let raw =
            b"* 12 FETCH (UID 55 FLAGS (\\Seen $Forwarded) RFC822.SIZE 10 BODY[] {5}\r\nhello)\r\n"
                .to_vec();
        let u = Untagged { raw };
        assert_eq!(u.kind(), "FETCH");
        let v = u.values().unwrap();
        let items = v[2].as_list();
        assert_eq!(items[1].as_u64(), Some(55));
        assert_eq!(items[7].clone().into_bytes(), b"hello");
    }

    #[test]
    fn tokenize_list() {
        let u = Untagged {
            raw: b"* LIST (\\HasNoChildren \\Sent) \"/\" \"Sent Items\"\r\n".to_vec(),
        };
        let v = u.values().unwrap();
        assert_eq!(v[3].as_str().unwrap(), "Sent Items");
        assert_eq!(v[2].as_str().unwrap(), "/");
    }

    #[test]
    fn idle_lines() {
        assert_eq!(
            classify_idle_line(b"* STATUS \"Sent Items\" (MESSAGES 1 UIDNEXT 2)\r\n"),
            IdleEvent::Status("Sent Items".into())
        );
        assert_eq!(
            classify_idle_line(b"* STATUS INBOX (UNSEEN 0)\r\n"),
            IdleEvent::Status("INBOX".into())
        );
        assert_eq!(classify_idle_line(b"* 12 EXISTS\r\n"), IdleEvent::Selected);
        assert_eq!(classify_idle_line(b"* 3 EXPUNGE\r\n"), IdleEvent::Selected);
        assert_eq!(
            classify_idle_line(b"* 3 FETCH (FLAGS (\\Seen))\r\n"),
            IdleEvent::Selected
        );
        assert_eq!(
            classify_idle_line(b"* VANISHED 4:5\r\n"),
            IdleEvent::Selected
        );
        assert_eq!(classify_idle_line(b"* OK Still here\r\n"), IdleEvent::Other);
        assert_eq!(
            classify_idle_line(b"* BYE shutting down\r\n"),
            IdleEvent::Bye
        );
        assert_eq!(classify_idle_line(b"+ idling\r\n"), IdleEvent::Other);
    }

    #[test]
    fn copyuid() {
        assert_eq!(parse_copyuid("* OK [COPYUID 123 4 99] Moved"), Some(99));
    }
}
