//! Settings, Search (GAL + Mailbox), ResolveRecipients.

use std::time::{Duration, Instant};

use anyhow::Result;

use super::convert::{contact, Options};
use super::folders::resolve;
use super::provision::device_info_from;
use super::sync::server_id;
use super::{Ctx, Reply};
use crate::backend::{dav, imap, Kind};
use crate::config::expand_user_template;
use crate::db::{self, DeviceField};
use crate::wbxml::Element;

// ------------------------------------------------------------------ Settings

pub async fn settings(ctx: &mut Ctx, req: Option<Element>) -> Result<Reply> {
    let mut root = Element::new("Settings:Settings").with_text("Settings:Status", "1");
    let Some(req) = req else {
        return Ok(Reply::Wbxml(root));
    };
    for item in &req.children {
        match item.tag() {
            "Oof" => {
                let mut o = Element::new("Settings:Oof");
                if item.has("Settings:Get") {
                    o.push_text("Settings:Status", "1");
                    o.push(Element::new("Settings:Get").with_text("Settings:OofState", "0"));
                } else {
                    // out-of-office is managed by the mail server (e.g. Sieve vacation)
                    o.push_text("Settings:Status", "2");
                }
                root.push(o);
            }
            "DeviceInformation" => {
                if let Some(set) = item.child("Settings:Set") {
                    db::device_set_info(&ctx.app.db, ctx.dev.id, &device_info_from(set)).await?;
                }
                root.push(
                    Element::new("Settings:DeviceInformation").with_text("Settings:Status", "1"),
                );
            }
            "DevicePassword" => {
                if let Some(pw) = item.path(&["Settings:Set", "Settings:Password"]) {
                    let v = pw.text_value();
                    if v.len() <= 256 {
                        db::device_set_field(
                            &ctx.app.db,
                            ctx.dev.id,
                            DeviceField::RecoveryPassword,
                            None,
                            Some(&v),
                        )
                        .await?;
                        db::audit(
                            &ctx.app.db,
                            ctx.user(),
                            "recovery_password_set",
                            &ctx.req.device_id,
                            &ctx.ip,
                            "",
                        )
                        .await;
                    }
                }
                root.push(
                    Element::new("Settings:DevicePassword").with_text("Settings:Status", "1"),
                );
            }
            "UserInformation" => {
                let email = ctx.sess.email.clone();
                let mut get = Element::new("Settings:Get");
                if ctx.req.ver() >= 141 {
                    get.push(
                        Element::new("Settings:Accounts").with(
                            Element::new("Settings:Account")
                                .with_text("Settings:UserDisplayName", email.clone())
                                .with(
                                    Element::new("Settings:EmailAddresses")
                                        .with_text("Settings:PrimarySmtpAddress", email.clone()),
                                ),
                        ),
                    );
                } else {
                    get.push(
                        Element::new("Settings:EmailAddresses")
                            .with_text("Settings:SmtpAddress", email),
                    );
                }
                root.push(
                    Element::new("Settings:UserInformation")
                        .with_text("Settings:Status", "1")
                        .with(get),
                );
            }
            "RightsManagementInformation" => {
                root.push(
                    Element::new("Settings:RightsManagementInformation")
                        .with_text("Settings:Status", "1")
                        .with(
                            Element::new("Settings:Get")
                                .with(Element::new("RightsManagement:RightsManagementTemplates")),
                        ),
                );
            }
            _ => {}
        }
    }
    Ok(Reply::Wbxml(root))
}

// ------------------------------------------------------------------ GAL helpers

pub struct Person {
    pub summary: contact::CardSummary,
    pub from_gal: bool,
}

pub async fn find_people(ctx: &mut Ctx, query: &str, limit: usize) -> Result<Vec<Person>> {
    let mut out: Vec<Person> = Vec::new();
    let q = query.trim();
    if q.chars().count() < ctx.s.carddav.gal_min_length.max(1) {
        return Ok(out);
    }
    let Some((client, home)) = ctx.sess.carddav()? else {
        return Ok(out);
    };
    let s = ctx.s.clone();
    let mut books: Vec<(String, bool)> = Vec::new();
    if !s.carddav.gal_path.is_empty() {
        books.push((
            dav::encode_path(&expand_user_template(
                &s.carddav.gal_path,
                ctx.user(),
                &s.general.default_domain,
            )),
            true,
        ));
    }
    let mut last_error = None;
    match client.collections(&home, dav::DavKind::AddressBook).await {
        Ok(cols) => {
            for c in cols {
                let p = dav::encode_path(&c.href);
                if !books.iter().any(|(b, _)| *b == p) {
                    books.push((p, false));
                }
            }
        }
        Err(e) if books.is_empty() => return Err(e),
        Err(e) => {
            tracing::debug!("address-book discovery failed, trying configured GAL path: {e:#}");
            last_error = Some(e);
        }
    }
    let mut searches = 0usize;
    let mut successful_searches = 0usize;
    for (b, gal) in books {
        searches += 1;
        let res = match client.search_cards(&b, q).await {
            Ok(r) => {
                successful_searches += 1;
                r
            }
            Err(e) => {
                tracing::debug!("GAL search in {b} failed: {e:#}");
                last_error = Some(e);
                continue;
            }
        };
        for r in res {
            if let Some(sm) = r.data.as_deref().and_then(contact::summary) {
                if sm.emails.is_empty() && sm.display_name.is_empty() {
                    continue;
                }
                let dup = out.iter().any(|p| {
                    !sm.emails.is_empty() && p.summary.emails.first() == sm.emails.first()
                });
                if !dup {
                    out.push(Person {
                        summary: sm,
                        from_gal: gal,
                    });
                }
                if out.len() >= limit {
                    return Ok(out);
                }
            }
        }
    }
    if searches > 0 && successful_searches == 0 {
        if let Some(e) = last_error {
            return Err(e);
        }
    }
    Ok(out)
}

fn parse_range(r: Option<String>, def: usize) -> (usize, usize) {
    r.and_then(|r| {
        let (a, b) = r.split_once('-')?;
        Some((a.trim().parse().ok()?, b.trim().parse().ok()?))
    })
    .filter(|(a, b)| a <= b)
    .unwrap_or((0, def.saturating_sub(1)))
}

// ------------------------------------------------------------------ Search

pub async fn search(ctx: &mut Ctx, req: Option<Element>) -> Result<Reply> {
    let status_only =
        |s: &str| Reply::Wbxml(Element::new("Search:Search").with_text("Search:Status", s));
    let Some(req) = req else {
        return Ok(status_only("2"));
    };
    let Some(store) = req.child("Search:Store") else {
        return Ok(status_only("2"));
    };
    let name = store.child_text("Search:Name").unwrap_or_default();
    let opts_el = store.child("Search:Options");
    let max = ctx.s.sync.search_max_results as usize;
    let (from, to) = parse_range(
        opts_el.and_then(|o| o.child_text("Search:Range")),
        max.min(100),
    );
    let to = to.min(from + max.max(1) - 1);
    let mut st = Element::new("Search:Store");
    let started = Instant::now();
    let deadline = Duration::from_secs(ctx.s.sync.search_wait_secs.max(3));

    match name.to_ascii_lowercase().as_str() {
        "gal" => {
            let q = store.child_text("Search:Query").unwrap_or_default();
            let people = find_people(ctx, &q, to + 1).await?;
            st.push_text("Search:Status", "1");
            let total = people.len();
            let mut emitted = 0u64;
            for p in people.into_iter().skip(from).take(to + 1 - from) {
                emitted = emitted.saturating_add(1);
                let s = p.summary;
                let mut props = Element::new("Search:Properties");
                props.push_text(
                    "GAL:DisplayName",
                    if s.display_name.is_empty() {
                        s.emails.first().cloned().unwrap_or_default()
                    } else {
                        s.display_name.clone()
                    },
                );
                props.push_opt("GAL:Phone", (!s.phone.is_empty()).then(|| s.phone.clone()));
                props.push_opt(
                    "GAL:Office",
                    (!s.office.is_empty()).then(|| s.office.clone()),
                );
                props.push_opt("GAL:Title", (!s.title.is_empty()).then(|| s.title.clone()));
                props.push_opt(
                    "GAL:Company",
                    (!s.company.is_empty()).then(|| s.company.clone()),
                );
                props.push_opt(
                    "GAL:FirstName",
                    (!s.first.is_empty()).then(|| s.first.clone()),
                );
                props.push_opt("GAL:LastName", (!s.last.is_empty()).then(|| s.last.clone()));
                props.push_opt(
                    "GAL:MobilePhone",
                    (!s.mobile.is_empty()).then(|| s.mobile.clone()),
                );
                if let Some(e) = s.emails.first() {
                    props.push_text("GAL:EmailAddress", e.clone());
                }
                st.push(Element::new("Search:Result").with(props));
            }
            if total > 0 {
                st.push_text(
                    "Search:Range",
                    format!(
                        "{from}-{}",
                        (from + total.min(to + 1 - from)).saturating_sub(1)
                    ),
                );
            }
            st.push_text("Search:Total", total.to_string());
            ctx.items_out = ctx.items_out.saturating_add(emitted);
        }
        "mailbox" => {
            let Some(query) = store.child("Search:Query") else {
                return Ok(status_only("2"));
            };
            let and = query.child("Search:And").unwrap_or(query);
            let text = and.child_text("Search:FreeText").unwrap_or_default();
            let col = and.child_text("AirSync:CollectionId");
            let since = and
                .child("Search:GreaterThan")
                .and_then(|g| g.child_text("Search:Value"))
                .and_then(|v| crate::backend::tz::parse_eas_date(&v));
            let deep = opts_el
                .map(|o| o.has("Search:DeepTraversal"))
                .unwrap_or(false);
            let mut opts = opts_el.map(Options::parse).unwrap_or_default();
            if opts.prefs.is_empty() {
                opts.prefs.push(super::convert::BodyPref {
                    typ: 1,
                    trunc: Some(5120),
                    preview: Some(255),
                    ..Default::default()
                });
            }
            // folders to search
            let all = ctx.sess.folders().await?;
            let mut folders = Vec::new();
            match &col {
                Some(c) => {
                    if let Some(f) = resolve(ctx, c).await? {
                        if deep {
                            let pref = f.id.clone();
                            for x in all.iter().filter(|x| {
                                x.kind() == Kind::Mail
                                    && (x.id == pref
                                        || x.id.starts_with(&format!("{pref}/"))
                                        || x.id.starts_with(&format!("{pref}.")))
                            }) {
                                folders.push(x.clone());
                            }
                        } else {
                            folders.push(f);
                        }
                    }
                }
                None => folders.extend(all.iter().filter(|x| x.kind() == Kind::Mail).cloned()),
            }
            let mut hits: Vec<(crate::backend::BFolder, u32)> = Vec::new();
            for f in folders {
                if started.elapsed() > deadline {
                    break;
                }
                match ctx.sess.mail_search(&f, &text, since).await {
                    Ok(uids) => hits.extend(uids.into_iter().rev().map(|u| (f.clone(), u))),
                    Err(e) => tracing::debug!("search in {} failed: {e:#}", f.name),
                }
            }
            let total = hits.len();
            st.push_text("Search:Status", "1");
            for (f, uid) in hits.into_iter().skip(from).take(to + 1 - from) {
                let Ok(m) = ctx.sess.fetch_mail(f.path(), uid).await else {
                    continue;
                };
                let cid = super::folders::short_id(ctx, &f.id).await?;
                let sid = server_id(ctx, &cid, &f.id, &uid.to_string()).await?;
                let conv = super::convert::email::to_eas(
                    &m,
                    &super::convert::email::MailContext {
                        collection: &cid,
                        ver: ctx.req.ver(),
                        opts: &opts,
                        default_tz: ctx.s.timezone(),
                    },
                );
                let mut props = Element::new("Search:Properties");
                props.children = conv.app.children;
                st.push(
                    Element::new("Search:Result")
                        .with_text("AirSync:Class", "Email")
                        .with_text("Search:LongId", sid)
                        .with_text("AirSync:CollectionId", cid)
                        .with(props),
                );
                ctx.items_out += 1;
            }
            if total > 0 {
                st.push_text(
                    "Search:Range",
                    format!(
                        "{from}-{}",
                        (from + total.min(to + 1 - from)).saturating_sub(1)
                    ),
                );
            }
            st.push_text("Search:Total", total.to_string());
        }
        _ => {
            st.push_text("Search:Status", "3");
        }
    }
    let _ = imap::quote; // keep module linked for docs
    Ok(Reply::Wbxml(
        Element::new("Search:Search")
            .with_text("Search:Status", "1")
            .with(Element::new("Search:Response").with(st)),
    ))
}

// ------------------------------------------------------------------ ResolveRecipients

pub async fn resolve_recipients(ctx: &mut Ctx, req: Option<Element>) -> Result<Reply> {
    let mut root = Element::new("ResolveRecipients:ResolveRecipients");
    let Some(req) = req else {
        return Ok(Reply::Wbxml(
            root.with_text("ResolveRecipients:Status", "5"),
        ));
    };
    let opts = req.child("ResolveRecipients:Options");
    let max_amb = opts
        .and_then(|o| o.child_u32("ResolveRecipients:MaxAmbiguousRecipients"))
        .unwrap_or(19)
        .clamp(1, 100) as usize;
    let want_certs = opts
        .and_then(|o| o.child_u32("ResolveRecipients:CertificateRetrieval"))
        .unwrap_or(1)
        > 1;
    let want_avail = opts
        .map(|o| o.has("ResolveRecipients:Availability"))
        .unwrap_or(false);
    root.push_text("ResolveRecipients:Status", "1");
    for to in req.children_named("ResolveRecipients:To") {
        let q = to.text_value();
        let people = find_people(ctx, &q, max_amb).await?;
        let mut resp =
            Element::new("ResolveRecipients:Response").with_text("ResolveRecipients:To", q.clone());
        let mut recips: Vec<(u8, String, String)> = people
            .into_iter()
            .filter_map(|p| {
                let e = p.summary.emails.first()?.clone();
                let n = if p.summary.display_name.is_empty() {
                    e.clone()
                } else {
                    p.summary.display_name.clone()
                };
                Some((if p.from_gal { 1 } else { 2 }, n, e))
            })
            .collect();
        if recips.is_empty() && q.contains('@') && !q.contains(' ') {
            recips.push((1, q.clone(), q.clone()));
        }
        let status = match recips.len() {
            0 => "4",
            1 => "1",
            _ => "2",
        };
        resp.push_text("ResolveRecipients:Status", status);
        resp.push_text("ResolveRecipients:RecipientCount", recips.len().to_string());
        for (t, n, e) in recips {
            let mut r = Element::new("ResolveRecipients:Recipient")
                .with_text("ResolveRecipients:Type", t.to_string())
                .with_text("ResolveRecipients:DisplayName", n)
                .with_text("ResolveRecipients:EmailAddress", e);
            if want_avail {
                r.push(
                    Element::new("ResolveRecipients:Availability")
                        .with_text("ResolveRecipients:Status", "163"),
                );
            }
            if want_certs {
                r.push(
                    Element::new("ResolveRecipients:Certificates")
                        .with_text("ResolveRecipients:Status", "7")
                        .with_text("ResolveRecipients:CertificateCount", "0"),
                );
            }
            resp.push(r);
        }
        root.push(resp);
    }
    Ok(Reply::Wbxml(root))
}
