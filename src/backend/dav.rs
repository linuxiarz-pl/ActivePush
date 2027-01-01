//! Minimal CalDAV / CardDAV client (RFC 4791 / RFC 6352).

use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use percent_encoding::{percent_decode_str, utf8_percent_encode, AsciiSet, CONTROLS};
use reqwest::{Client, Method, StatusCode};

use crate::util::xml_escape;
use crate::xmltree;

const PATH_SEG: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'<')
    .add(b'>')
    .add(b'?')
    .add(b'`')
    .add(b'{')
    .add(b'}')
    .add(b'/')
    .add(b'%')
    .add(b'\\');

/// Largest response read from a DAV server.
const MAX_RESPONSE: usize = 64 * 1024 * 1024;

fn same_origin(a: &url::Url, b: &url::Url) -> bool {
    a.scheme() == b.scheme()
        && a.host_str() == b.host_str()
        && a.port_or_known_default() == b.port_or_known_default()
}

/// URL path of one resource of a collection (decoded path + item name sent by a device).
pub fn item_path(collection: &str, item: &str) -> Result<String> {
    // `.` and `..` would address the collection itself or its parent
    if item.is_empty() || item == "." || item == ".." || item.contains(['/', '\\']) {
        bail!("item not found");
    }
    Ok(format!(
        "{}{}",
        encode_path(collection),
        encode_segment(item)
    ))
}

pub fn encode_segment(s: &str) -> String {
    utf8_percent_encode(s, PATH_SEG).to_string()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DavKind {
    Calendar,
    AddressBook,
}

#[derive(Debug, Clone)]
pub struct Collection {
    pub href: String,
    pub display_name: String,
    pub ctag: String,
    pub sync_token: String,
    pub supports_events: bool,
    pub supports_todos: bool,
}

#[derive(Debug, Clone)]
pub struct Resource {
    pub href: String,
    pub etag: String,
    pub data: Option<String>,
}

#[derive(Clone)]
pub struct DavClient {
    http: Client,
    base: url::Url,
    user: String,
    pass: zeroize::Zeroizing<String>,
}

impl DavClient {
    pub fn build_http(verify: bool, timeout_secs: u64) -> Result<Client> {
        let mut b = Client::builder()
            .timeout(Duration::from_secs(timeout_secs.max(5)))
            .connect_timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::custom(|a| {
                let same = a
                    .previous()
                    .first()
                    .is_some_and(|p| same_origin(p, a.url()));
                if !same {
                    a.error("DAV redirect to a different host refused")
                } else if a.previous().len() > 3 {
                    a.error("too many DAV redirects")
                } else {
                    a.follow()
                }
            }))
            .user_agent(concat!("ActivePush/", env!("CARGO_PKG_VERSION")))
            .pool_idle_timeout(Duration::from_secs(60));
        if !verify {
            b = b.danger_accept_invalid_certs(true);
        }
        Ok(b.build()?)
    }

    pub fn new(http: Client, base_url: &str, user: &str, pass: &str) -> Result<Self> {
        let base = url::Url::parse(base_url).context("invalid DAV base URL")?;
        Ok(DavClient {
            http,
            base,
            user: user.to_string(),
            pass: zeroize::Zeroizing::new(pass.to_string()),
        })
    }

    fn url(&self, href: &str) -> Result<url::Url> {
        let u = self.base.join(href)?;
        // never send credentials to another origin (SSRF, downgrade to plain HTTP)
        if !same_origin(&u, &self.base) {
            bail!("DAV href points to a different host");
        }
        Ok(u)
    }

    async fn request(
        &self,
        method: &str,
        href: &str,
        depth: Option<&str>,
        body: Option<String>,
        content_type: &str,
        extra: &[(&str, String)],
    ) -> Result<(StatusCode, reqwest::header::HeaderMap, String)> {
        let m = Method::from_bytes(method.as_bytes())?;
        let mut rb = self
            .http
            .request(m, self.url(href)?)
            .basic_auth(&self.user, Some(self.pass.as_str()));
        if let Some(d) = depth {
            rb = rb.header("Depth", d);
        }
        for (k, v) in extra {
            rb = rb.header(*k, v);
        }
        if let Some(b) = body {
            rb = rb.header("Content-Type", content_type).body(b);
        }
        let mut resp = rb
            .send()
            .await
            .with_context(|| format!("DAV {method} {href}"))?;
        let status = resp.status();
        let headers = resp.headers().clone();
        let mut data: Vec<u8> = Vec::new();
        while let Some(chunk) = resp
            .chunk()
            .await
            .with_context(|| format!("DAV {method} {href} response body"))?
        {
            if data.len() + chunk.len() > MAX_RESPONSE {
                bail!("DAV {method} {href}: response too large");
            }
            data.extend_from_slice(&chunk);
        }
        let text = String::from_utf8_lossy(&data).into_owned();
        if status == StatusCode::UNAUTHORIZED {
            bail!("DAV authentication failed");
        }
        Ok((status, headers, text))
    }

    pub async fn check(&self, home: &str) -> Result<()> {
        let body = r#"<?xml version="1.0" encoding="utf-8"?><d:propfind xmlns:d="DAV:"><d:prop><d:resourcetype/></d:prop></d:propfind>"#;
        let (st, _, _) = self
            .request(
                "PROPFIND",
                home,
                Some("0"),
                Some(body.into()),
                "application/xml; charset=utf-8",
                &[],
            )
            .await?;
        if !st.is_success() && st.as_u16() != 207 {
            bail!("DAV home {home} returned {st}");
        }
        Ok(())
    }

    /// Discover collections below a home path.
    pub async fn collections(&self, home: &str, kind: DavKind) -> Result<Vec<Collection>> {
        let body = r#"<?xml version="1.0" encoding="utf-8"?>
<d:propfind xmlns:d="DAV:" xmlns:cs="http://calendarserver.org/ns/" xmlns:c="urn:ietf:params:xml:ns:caldav">
 <d:prop><d:resourcetype/><d:displayname/><cs:getctag/><d:sync-token/><c:supported-calendar-component-set/></d:prop>
</d:propfind>"#;
        let (st, _, text) = self
            .request(
                "PROPFIND",
                home,
                Some("1"),
                Some(body.into()),
                "application/xml; charset=utf-8",
                &[],
            )
            .await?;
        if st.as_u16() != 207 {
            bail!("PROPFIND {home} returned {st}");
        }
        let doc = xmltree::parse(text.as_bytes())?;
        let mut out = Vec::new();
        for resp in doc.children_named("response") {
            let href = resp.text_of("href").unwrap_or_default();
            let Some(rt) = resp.find("resourcetype") else {
                continue;
            };
            let is_cal = rt.child("calendar").is_some();
            let is_book = rt.child("addressbook").is_some();
            if (kind == DavKind::Calendar && !is_cal) || (kind == DavKind::AddressBook && !is_book)
            {
                continue;
            }
            let (mut ev, mut todo) = (true, true);
            if let Some(set) = resp.find("supported-calendar-component-set") {
                let comps: Vec<String> = set
                    .children_named("comp")
                    .filter_map(|c| c.attr("name").map(|n| n.to_ascii_uppercase()))
                    .collect();
                if !comps.is_empty() {
                    ev = comps.iter().any(|c| c == "VEVENT");
                    todo = comps.iter().any(|c| c == "VTODO");
                }
            }
            let name = resp
                .text_of("displayname")
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| last_segment(&href));
            out.push(Collection {
                href: normalize_dir(&href),
                display_name: name,
                ctag: resp.text_of("getctag").unwrap_or_default(),
                sync_token: resp.text_of("sync-token").unwrap_or_default(),
                supports_events: ev,
                supports_todos: todo,
            });
        }
        Ok(out)
    }

    /// Cheap change marker for a collection (ctag / sync-token / etag list hash fallback).
    pub async fn ctag(&self, href: &str) -> Result<String> {
        let body = r#"<?xml version="1.0" encoding="utf-8"?><d:propfind xmlns:d="DAV:" xmlns:cs="http://calendarserver.org/ns/"><d:prop><cs:getctag/><d:sync-token/></d:prop></d:propfind>"#;
        let (st, _, text) = self
            .request(
                "PROPFIND",
                href,
                Some("0"),
                Some(body.into()),
                "application/xml; charset=utf-8",
                &[],
            )
            .await?;
        if st.as_u16() != 207 {
            bail!("PROPFIND {href} returned {st}");
        }
        let doc = xmltree::parse(text.as_bytes())?;
        let tag = doc.text_of("getctag").filter(|s| !s.is_empty());
        let tok = doc.text_of("sync-token").filter(|s| !s.is_empty());
        Ok(tag.or(tok).unwrap_or_default())
    }

    /// List resources (href + etag). For calendars a component filter and optional
    /// time-range start (UTC, compact format) are applied server side.
    pub async fn list(
        &self,
        href: &str,
        comp: Option<&str>,
        since: Option<&str>,
    ) -> Result<Vec<Resource>> {
        let text = if let Some(comp) = comp {
            let range = since
                .map(|s| format!("<c:time-range start=\"{}\"/>", xml_escape(s)))
                .unwrap_or_default();
            let body = format!(
                r#"<?xml version="1.0" encoding="utf-8"?>
<c:calendar-query xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav">
 <d:prop><d:getetag/></d:prop>
 <c:filter><c:comp-filter name="VCALENDAR"><c:comp-filter name="{comp}">{range}</c:comp-filter></c:comp-filter></c:filter>
</c:calendar-query>"#
            );
            let (st, _, text) = self
                .request(
                    "REPORT",
                    href,
                    Some("1"),
                    Some(body),
                    "application/xml; charset=utf-8",
                    &[],
                )
                .await?;
            if st.as_u16() != 207 {
                bail!("calendar-query {href} returned {st}");
            }
            text
        } else {
            let body = r#"<?xml version="1.0" encoding="utf-8"?><d:propfind xmlns:d="DAV:"><d:prop><d:getetag/><d:resourcetype/></d:prop></d:propfind>"#;
            let (st, _, text) = self
                .request(
                    "PROPFIND",
                    href,
                    Some("1"),
                    Some(body.into()),
                    "application/xml; charset=utf-8",
                    &[],
                )
                .await?;
            if st.as_u16() != 207 {
                bail!("PROPFIND {href} returned {st}");
            }
            text
        };
        let doc = xmltree::parse(text.as_bytes())?;
        let base = normalize_dir(href);
        let mut out = Vec::new();
        for resp in doc.children_named("response") {
            let h = resp.text_of("href").unwrap_or_default();
            if normalize_dir(&h) == base || h.ends_with('/') {
                continue;
            }
            if resp
                .find("resourcetype")
                .map(|r| !r.children.is_empty())
                .unwrap_or(false)
            {
                continue;
            }
            let ok = resp.children_named("propstat").any(|p| {
                p.text_of("status")
                    .map(|s| s.contains(" 200"))
                    .unwrap_or(true)
                    && p.find("getetag").is_some()
            });
            if !ok {
                continue;
            }
            out.push(Resource {
                href: h,
                etag: resp.text_of("getetag").unwrap_or_default(),
                data: None,
            });
        }
        Ok(out)
    }

    /// Fetch several resources at once (calendar-multiget / addressbook-multiget).
    pub async fn multiget(
        &self,
        collection: &str,
        hrefs: &[String],
        kind: DavKind,
    ) -> Result<Vec<Resource>> {
        if hrefs.is_empty() {
            return Ok(vec![]);
        }
        let mut hs = String::new();
        for h in hrefs {
            hs.push_str(&format!("<d:href>{}</d:href>", xml_escape(h)));
        }
        let body = match kind {
            DavKind::Calendar => format!(
                r#"<?xml version="1.0" encoding="utf-8"?><c:calendar-multiget xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav"><d:prop><d:getetag/><c:calendar-data/></d:prop>{hs}</c:calendar-multiget>"#
            ),
            DavKind::AddressBook => format!(
                r#"<?xml version="1.0" encoding="utf-8"?><c:addressbook-multiget xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:carddav"><d:prop><d:getetag/><c:address-data/></d:prop>{hs}</c:addressbook-multiget>"#
            ),
        };
        let (st, _, text) = self
            .request(
                "REPORT",
                collection,
                Some("1"),
                Some(body),
                "application/xml; charset=utf-8",
                &[],
            )
            .await?;
        if st.as_u16() != 207 {
            // fallback: individual GETs
            let mut out = Vec::new();
            for h in hrefs {
                if let Ok(r) = self.get(h).await {
                    out.push(r);
                }
            }
            return Ok(out);
        }
        let doc = xmltree::parse(text.as_bytes())?;
        let mut out = Vec::new();
        for resp in doc.children_named("response") {
            let data = resp
                .text_of("calendar-data")
                .or_else(|| resp.text_of("address-data"))
                .filter(|s| !s.is_empty());
            if data.is_none() {
                continue;
            }
            out.push(Resource {
                href: resp.text_of("href").unwrap_or_default(),
                etag: resp.text_of("getetag").unwrap_or_default(),
                data,
            });
        }
        Ok(out)
    }

    pub async fn get(&self, href: &str) -> Result<Resource> {
        let (st, headers, text) = self.request("GET", href, None, None, "", &[]).await?;
        if st == StatusCode::NOT_FOUND {
            bail!("not found");
        }
        if !st.is_success() {
            bail!("GET {href} returned {st}");
        }
        Ok(Resource {
            href: href.to_string(),
            etag: headers
                .get("etag")
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_string(),
            data: Some(text),
        })
    }

    /// PUT a resource. `if_match` = Some(etag) for updates, None for create (If-None-Match: *).
    pub async fn put(
        &self,
        href: &str,
        body: String,
        content_type: &str,
        if_match: Option<&str>,
    ) -> Result<String> {
        let extra = match if_match {
            Some(e) if !e.is_empty() => vec![("If-Match", e.to_string())],
            Some(_) => vec![],
            None => vec![("If-None-Match", "*".to_string())],
        };
        let (st, headers, text) = self
            .request("PUT", href, None, Some(body), content_type, &extra)
            .await?;
        if st == StatusCode::PRECONDITION_FAILED {
            bail!("conflict: resource changed on server");
        }
        if !st.is_success() {
            bail!(
                "PUT {href} returned {st}: {}",
                crate::util::truncate_bytes(&text, 200)
            );
        }
        let etag = headers
            .get("etag")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());
        match etag {
            Some(e) => Ok(e),
            None => Ok(self.get(href).await.map(|r| r.etag).unwrap_or_default()),
        }
    }

    pub async fn delete(&self, href: &str, if_match: Option<&str>) -> Result<()> {
        let extra = if_match
            .filter(|e| !e.is_empty())
            .map(|e| vec![("If-Match", e.to_string())])
            .unwrap_or_default();
        let (st, _, _) = self.request("DELETE", href, None, None, "", &extra).await?;
        if st.is_success() || st == StatusCode::NOT_FOUND {
            Ok(())
        } else {
            Err(anyhow!("DELETE {href} returned {st}"))
        }
    }

    pub async fn make_collection(
        &self,
        href: &str,
        name: &str,
        kind: DavKind,
        todo: bool,
    ) -> Result<()> {
        let n = xml_escape(name);
        let (method, body) = match kind {
            DavKind::Calendar => (
                "MKCALENDAR",
                format!(
                    r#"<?xml version="1.0" encoding="utf-8"?><c:mkcalendar xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav"><d:set><d:prop><d:displayname>{n}</d:displayname><c:supported-calendar-component-set><c:comp name="{}"/></c:supported-calendar-component-set></d:prop></d:set></c:mkcalendar>"#,
                    if todo { "VTODO" } else { "VEVENT" }
                ),
            ),
            DavKind::AddressBook => (
                "MKCOL",
                format!(
                    r#"<?xml version="1.0" encoding="utf-8"?><d:mkcol xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:carddav"><d:set><d:prop><d:resourcetype><d:collection/><c:addressbook/></d:resourcetype><d:displayname>{n}</d:displayname></d:prop></d:set></d:mkcol>"#
                ),
            ),
        };
        let (st, _, text) = self
            .request(
                method,
                href,
                None,
                Some(body),
                "application/xml; charset=utf-8",
                &[],
            )
            .await?;
        if !st.is_success() {
            bail!(
                "{method} {href} returned {st}: {}",
                crate::util::truncate_bytes(&text, 200)
            );
        }
        Ok(())
    }

    pub async fn rename(&self, href: &str, name: &str) -> Result<()> {
        let body = format!(
            r#"<?xml version="1.0" encoding="utf-8"?><d:propertyupdate xmlns:d="DAV:"><d:set><d:prop><d:displayname>{}</d:displayname></d:prop></d:set></d:propertyupdate>"#,
            xml_escape(name)
        );
        let (st, _, _) = self
            .request(
                "PROPPATCH",
                href,
                None,
                Some(body),
                "application/xml; charset=utf-8",
                &[],
            )
            .await?;
        if !(st.is_success() || st.as_u16() == 207) {
            bail!("PROPPATCH {href} returned {st}");
        }
        Ok(())
    }

    /// addressbook-query text match on FN / EMAIL (GAL search).
    pub async fn search_cards(&self, href: &str, text: &str) -> Result<Vec<Resource>> {
        let t = xml_escape(text);
        let body = format!(
            r#"<?xml version="1.0" encoding="utf-8"?>
<c:addressbook-query xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:carddav">
 <d:prop><d:getetag/><c:address-data/></d:prop>
 <c:filter test="anyof">
  <c:prop-filter name="FN"><c:text-match collation="i;unicode-casemap" match-type="contains">{t}</c:text-match></c:prop-filter>
  <c:prop-filter name="EMAIL"><c:text-match collation="i;unicode-casemap" match-type="contains">{t}</c:text-match></c:prop-filter>
  <c:prop-filter name="N"><c:text-match collation="i;unicode-casemap" match-type="contains">{t}</c:text-match></c:prop-filter>
 </c:filter>
</c:addressbook-query>"#
        );
        let (st, _, resp) = self
            .request(
                "REPORT",
                href,
                Some("1"),
                Some(body),
                "application/xml; charset=utf-8",
                &[],
            )
            .await?;
        if st.as_u16() != 207 {
            bail!("addressbook-query returned {st}");
        }
        let doc = xmltree::parse(resp.as_bytes())?;
        let mut out = Vec::new();
        for r in doc.children_named("response") {
            if let Some(d) = r.text_of("address-data").filter(|s| !s.is_empty()) {
                out.push(Resource {
                    href: r.text_of("href").unwrap_or_default(),
                    etag: r.text_of("getetag").unwrap_or_default(),
                    data: Some(d),
                });
            }
        }
        Ok(out)
    }
}

pub fn normalize_dir(h: &str) -> String {
    let d = percent_decode_str(h).decode_utf8_lossy().into_owned();
    if d.ends_with('/') {
        d
    } else {
        format!("{d}/")
    }
}

pub fn last_segment(h: &str) -> String {
    let d = percent_decode_str(h.trim_end_matches('/'))
        .decode_utf8_lossy()
        .into_owned();
    d.rsplit('/').next().unwrap_or("").to_string()
}

/// Re-encode a decoded collection path for use in URLs.
pub fn encode_path(path: &str) -> String {
    path.split('/')
        .map(encode_segment)
        .collect::<Vec<_>>()
        .join("/")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_the_configured_origin() {
        let c = DavClient::new(Client::new(), "https://dav.x.pl", "u", "p").unwrap();
        assert!(c.url("/cal/a.ics").is_ok());
        assert!(c.url("https://dav.x.pl:443/cal/").is_ok());
        assert!(c.url("http://dav.x.pl:443/cal/").is_err());
        assert!(c.url("https://evil.pl/cal/").is_err());
        assert!(item_path("/cal/", "..").is_err() && item_path("/cal/", "").is_err());
        assert!(item_path("/cal/", "../x").is_err());
        assert_eq!(item_path("/c d/", "a b.ics").unwrap(), "/c%20d/a%20b.ics");
    }

    #[test]
    fn paths() {
        assert_eq!(normalize_dir("/a/b%20c"), "/a/b c/");
        assert_eq!(last_segment("/a/b/x%40y.ics"), "x@y.ics");
        assert_eq!(encode_path("/a b/c@d/"), "/a%20b/c@d/");
    }
}
