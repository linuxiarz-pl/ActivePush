//! `active-push probe` - a small ActiveSync client used for smoke tests and diagnostics.

use anyhow::{bail, Context, Result};

use crate::wbxml::{self, Element};

pub struct Probe {
    http: reqwest::Client,
    url: String,
    user: String,
    pass: String,
    device: String,
    pub device_type: String,
    pub model: String,
    pub policy_key: String,
    pub version: String,
}

impl Probe {
    pub fn new(url: &str, user: &str, pass: &str, device: &str, insecure: bool) -> Result<Self> {
        let http = reqwest::Client::builder()
            .danger_accept_invalid_certs(insecure)
            .timeout(std::time::Duration::from_secs(120))
            .build()?;
        Ok(Probe {
            http,
            url: url.trim_end_matches('/').to_string(),
            user: user.into(),
            pass: pass.into(),
            device: device.into(),
            device_type: "ActivePushProbe".into(),
            model: "ActivePush probe".into(),
            policy_key: "0".into(),
            version: "14.1".into(),
        })
    }

    pub async fn options(&self) -> Result<(u16, String, String)> {
        let r = self
            .http
            .request(reqwest::Method::OPTIONS, &self.url)
            .basic_auth(&self.user, Some(&self.pass))
            .send()
            .await?;
        let h = |n: &str| {
            r.headers()
                .get(n)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string()
        };
        Ok((
            r.status().as_u16(),
            h("ms-asprotocolversions"),
            h("ms-asprotocolcommands"),
        ))
    }

    pub async fn cmd(&self, cmd: &str, body: Option<Element>) -> Result<(u16, Option<Element>)> {
        self.cmd_q(cmd, body, "").await
    }

    pub async fn cmd_q(
        &self,
        cmd: &str,
        body: Option<Element>,
        extra_q: &str,
    ) -> Result<(u16, Option<Element>)> {
        let url = format!(
            "{}?Cmd={cmd}&User={}&DeviceId={}&DeviceType={}{extra_q}",
            self.url,
            url::form_urlencoded::byte_serialize(self.user.as_bytes()).collect::<String>(),
            self.device,
            url::form_urlencoded::byte_serialize(self.device_type.as_bytes()).collect::<String>()
        );
        let mut rb = self
            .http
            .post(url)
            .basic_auth(&self.user, Some(&self.pass))
            .header("MS-ASProtocolVersion", &self.version)
            .header("X-MS-PolicyKey", &self.policy_key)
            .header("User-Agent", "ActivePush-Probe/1.0")
            .header("Content-Type", "application/vnd.ms-sync.wbxml");
        if let Some(b) = body {
            rb = rb.body(wbxml::encode(&b));
        }
        let r = rb.send().await.with_context(|| format!("{cmd} request"))?;
        let st = r.status().as_u16();
        let bytes = r.bytes().await?;
        if bytes.is_empty() || st != 200 {
            return Ok((st, None));
        }
        Ok((st, Some(wbxml::decode(&bytes).context("decode response")?)))
    }

    pub async fn provision(&mut self) -> Result<String> {
        let req = Element::new("Provision:Provision")
            .with(
                Element::new("Settings:DeviceInformation").with(
                    Element::new("Settings:Set")
                        .with_text("Settings:Model", self.model.clone())
                        .with_text("Settings:FriendlyName", self.model.clone())
                        .with_text("Settings:OS", "ActivePush probe")
                        .with_text("Settings:UserAgent", "ActivePush-Probe/1.0"),
                ),
            )
            .with(
                Element::new("Provision:Policies").with(
                    Element::new("Provision:Policy")
                        .with_text("Provision:PolicyType", "MS-EAS-Provisioning-WBXML"),
                ),
            );
        let (_, r) = self.cmd("Provision", Some(req)).await?;
        let r = r.context("empty provision response")?;
        let pol = r
            .path(&["Provision:Policies", "Provision:Policy"])
            .context("no policy")?;
        if pol.child_text("Provision:Status").as_deref() == Some("2") {
            return Ok("provisioning disabled on server".into());
        }
        let temp = pol
            .child_text("Provision:PolicyKey")
            .context("no temp key")?;
        self.policy_key = temp.clone();
        let ack = Element::new("Provision:Provision").with(
            Element::new("Provision:Policies").with(
                Element::new("Provision:Policy")
                    .with_text("Provision:PolicyType", "MS-EAS-Provisioning-WBXML")
                    .with_text("Provision:PolicyKey", temp)
                    .with_text("Provision:Status", "1"),
            ),
        );
        let (_, r) = self.cmd("Provision", Some(ack)).await?;
        let r = r.context("empty provision ack")?;
        let key = r
            .path(&["Provision:Policies", "Provision:Policy"])
            .and_then(|p| p.child_text("Provision:PolicyKey"))
            .context("no final key")?;
        self.policy_key = key.clone();
        Ok(key)
    }

    pub async fn folder_sync(&self, key: &str) -> Result<Element> {
        let (st, r) = self
            .cmd(
                "FolderSync",
                Some(
                    Element::new("FolderHierarchy:FolderSync")
                        .with_text("FolderHierarchy:SyncKey", key),
                ),
            )
            .await?;
        r.with_context(|| format!("FolderSync returned HTTP {st}"))
    }

    pub async fn sync(
        &self,
        collection: &str,
        key: &str,
        window: u32,
        commands: Option<Element>,
    ) -> Result<Element> {
        let mut col = Element::new("AirSync:Collection")
            .with_text("AirSync:SyncKey", key)
            .with_text("AirSync:CollectionId", collection);
        if key != "0" {
            col.push(Element::new("AirSync:DeletesAsMoves"));
            col.push(Element::new("AirSync:GetChanges"));
            col.push_text("AirSync:WindowSize", window.to_string());
            col.push(
                Element::new("AirSync:Options").with(
                    Element::new("AirSyncBase:BodyPreference")
                        .with_text("AirSyncBase:Type", "1")
                        .with_text("AirSyncBase:TruncationSize", "2048"),
                ),
            );
        }
        if let Some(c) = commands {
            col.push(c);
        }
        let req = Element::new("AirSync:Sync").with(Element::new("AirSync:Collections").with(col));
        let (st, r) = self.cmd("Sync", Some(req)).await?;
        r.with_context(|| format!("Sync returned HTTP {st} without body"))
    }
}

/// Run a read-only smoke test and print a report.
pub async fn run(
    url: &str,
    user: &str,
    pass: &str,
    insecure: bool,
    device_id: &str,
    device_type: &str,
    model: &str,
) -> Result<()> {
    let mut p = Probe::new(url, user, pass, device_id, insecure)?;
    p.device_type = device_type.to_string();
    p.model = model.to_string();
    let (st, vers, _) = p.options().await?;
    println!("OPTIONS            HTTP {st}  versions: {vers}");
    if st == 401 {
        bail!("authentication failed");
    }
    match p.provision().await {
        Ok(k) => println!("Provision          policy key {k}"),
        Err(e) => println!("Provision          failed: {e:#}"),
    }
    let fs = p.folder_sync("0").await?;
    let status = fs.child_text("FolderHierarchy:Status").unwrap_or_default();
    let mut inbox = None;
    let mut n = 0;
    if let Some(ch) = fs.child("FolderHierarchy:Changes") {
        for a in ch.children_named("FolderHierarchy:Add") {
            n += 1;
            let t = a.child_text("FolderHierarchy:Type").unwrap_or_default();
            let name = a
                .child_text("FolderHierarchy:DisplayName")
                .unwrap_or_default();
            let id = a.child_text("FolderHierarchy:ServerId").unwrap_or_default();
            println!("  folder {id:>4}  type {t:>2}  {name}");
            if t == "2" {
                inbox = Some(id);
            }
        }
    }
    println!("FolderSync         status {status}, {n} folders");
    if let Some(ib) = inbox {
        let s0 = p.sync(&ib, "0", 0, None).await?;
        let key = s0
            .path(&["AirSync:Collections", "AirSync:Collection"])
            .and_then(|c| c.child_text("AirSync:SyncKey"))
            .context("no sync key")?;
        let s1 = p.sync(&ib, &key, 5, None).await?;
        let col = s1
            .path(&["AirSync:Collections", "AirSync:Collection"])
            .context("no collection")?;
        let adds = col
            .child("AirSync:Commands")
            .map(|c| c.children.len())
            .unwrap_or(0);
        println!(
            "Sync Inbox         status {}, {adds} item(s){}",
            col.child_text("AirSync:Status").unwrap_or_default(),
            if col.has("AirSync:MoreAvailable") {
                ", more available"
            } else {
                ""
            }
        );
        if let Some(first) = col
            .child("AirSync:Commands")
            .and_then(|c| c.children.first())
        {
            if let Some(app) = first.child("AirSync:ApplicationData") {
                println!(
                    "  newest: {}  from {}",
                    app.child_text("Email:Subject").unwrap_or_default(),
                    app.child_text("Email:From").unwrap_or_default()
                );
            }
        }
    }
    println!("OK");
    Ok(())
}
