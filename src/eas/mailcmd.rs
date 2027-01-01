//! SendMail, SmartReply, SmartForward, MeetingResponse.

use anyhow::{anyhow, Result};
use axum::http::StatusCode;
use mail_parser::{MessageParser, MimeHeaders};

use super::convert::{calendar, email};
use super::folders::resolve;
use super::sync::{parse_server_id, server_id};
use super::{Ctx, Reply};
use crate::backend::{mime, smtp, Kind, FT_CALENDAR, FT_SENT};
use crate::db;
use crate::util::{html_escape, html_to_text, log_safe};
use crate::wbxml::Element;

fn fail(ctx: &mut Ctx, status: u32, why: &str) -> Reply {
    ctx.status = format!("error: {why}");
    tracing::warn!(user = %ctx.user(), cmd = %ctx.req.cmd, "send failed: {}", log_safe(why, 500));
    if ctx.req.ver() >= 140 {
        Reply::Wbxml(
            Element::new(&format!("ComposeMail:{}", ctx.req.cmd))
                .with_text("ComposeMail:Status", status.to_string()),
        )
    } else {
        Reply::Status(StatusCode::INTERNAL_SERVER_ERROR)
    }
}

fn addrs(m: &mail_parser::Message, out: &mut Vec<String>) {
    for a in [m.to(), m.cc(), m.bcc()].into_iter().flatten() {
        for x in a.iter() {
            if let Some(ad) = x.address() {
                let ad = ad.trim().to_string();
                if ad.contains('@') && !out.iter().any(|o| o.eq_ignore_ascii_case(&ad)) {
                    out.push(ad);
                }
            }
        }
    }
}

pub async fn send_mail(ctx: &mut Ctx, req: Option<Element>, body: &[u8]) -> Result<Reply> {
    let cmd = ctx.req.cmd.clone();
    // ---- collect parameters (WBXML for AS 14+, query + raw MIME below)
    let (mime_raw, save_sent, src_folder, src_item, src_long, replace_mime) = match &req {
        Some(r) => {
            let mime = r
                .child("ComposeMail:MIME")
                .map(|m| m.bytes_value())
                .unwrap_or_default();
            let src = r.child("ComposeMail:Source");
            (
                mime,
                r.has("ComposeMail:SaveInSentItems"),
                src.and_then(|s| s.child_text("ComposeMail:FolderId")),
                src.and_then(|s| s.child_text("ComposeMail:ItemId")),
                src.and_then(|s| s.child_text("ComposeMail:LongId")),
                r.has("ComposeMail:ReplaceMime"),
            )
        }
        None => (
            body.to_vec(),
            ctx.req.save_in_sent,
            ctx.req.collection_id.clone(),
            ctx.req.item_id.clone(),
            ctx.req.long_id.clone(),
            false,
        ),
    };
    // one kind of line ending, so that every parser sees the same headers
    let mime_raw = mime::normalize_newlines(&mime_raw);
    if mime_raw.is_empty() {
        return Ok(fail(ctx, 107, "empty MIME"));
    }
    let Some(msg) = MessageParser::default().parse(&mime_raw) else {
        return Ok(fail(ctx, 107, "invalid MIME"));
    };
    let mut rcpts = Vec::new();
    addrs(&msg, &mut rcpts);
    if rcpts.is_empty() {
        return Ok(fail(ctx, 107, "no recipients"));
    }

    // ---- original message for smart reply / forward
    let mut original: Option<(crate::backend::BFolder, u32, Vec<u8>)> = None;
    if cmd != "SendMail" {
        let (fid, iid) = if let Some(l) = src_long.clone() {
            let mut p = l.splitn(2, ':');
            (p.next().map(|s| s.to_string()), Some(l))
        } else {
            (src_folder.clone(), src_item.clone())
        };
        if let (Some(fid), Some(iid)) = (fid, iid) {
            let iid = if iid.contains(':') {
                iid
            } else {
                format!("{fid}:{iid}")
            };
            if let Some(folder) = resolve(ctx, &fid).await? {
                if let Some(uid) = parse_server_id(ctx, &iid, &folder.id)
                    .await?
                    .and_then(|u| u.parse::<u32>().ok())
                {
                    match ctx.sess.fetch_mail(folder.path(), uid).await {
                        Ok(m) => original = Some((folder, uid, m.body)),
                        Err(e) => {
                            return Ok(fail(ctx, 110, &format!("source fetch failed: {e:#}")))
                        }
                    }
                }
            }
        }
        if original.is_none() {
            return Ok(fail(ctx, 110, "smart reply/forward source not found"));
        }
    }

    // ---- compose
    let from_addr = ctx.sess.email.clone();
    let mut out: Vec<u8> = match (&original, replace_mime) {
        (Some((_, _, orig)), false) => {
            compose_smart(ctx, &msg, &mime_raw, orig, cmd == "SmartForward")?
        }
        _ => mime_raw.clone(),
    };
    // sender handling
    let from_hdr = msg
        .from()
        .and_then(|f| f.first())
        .and_then(|a| a.address())
        .map(|s| s.to_string());
    match from_hdr {
        None => {
            out = mime::strip_headers(&out, &["From", "Sender"]);
            out = mime::prepend_headers(&out, &[("From".into(), from_addr.clone())]);
        }
        Some(f) if ctx.s.smtp.enforce_from => {
            let first = msg.from().and_then(|f| f.first());
            // Always replaced, even if the address looks right: a message may carry several
            // From headers or addresses, and recipients may show another one than we checked.
            out = mime::strip_headers(&out, &["From", "Sender"]);
            let v = mime::mailbox(first.and_then(|a| a.name()), &from_addr);
            out = mime::prepend_headers(&out, &[("From".into(), v)]);
            if !f.eq_ignore_ascii_case(&from_addr) {
                tracing::info!(user = %ctx.user(), "From header {} replaced with {from_addr}", log_safe(&f, 200));
            }
        }
        Some(_) => {}
    }
    if msg.date().is_none() {
        out = mime::prepend_headers(&out, &[("Date".into(), chrono::Utc::now().to_rfc2822())]);
    }
    if msg.message_id().is_none() {
        let dom = from_addr.split('@').nth(1).unwrap_or("activepush.local");
        out = mime::prepend_headers(
            &out,
            &[(
                "Message-ID".into(),
                format!("<{}@{}>", uuid::Uuid::new_v4(), dom),
            )],
        );
    }
    let wire = mime::strip_headers(&out, &["Bcc"]);

    let password = ctx.sess.password().to_string();
    if let Err(e) = smtp::send(
        &ctx.s.smtp,
        &ctx.sess.login,
        &password,
        &from_addr,
        &rcpts,
        &wire,
    )
    .await
    {
        return Ok(fail(ctx, 110, &format!("{e:#}")));
    }
    ctx.app.metrics.mail_sent();
    ctx.items_in += 1;
    tracing::info!(user = %ctx.user(), device = %ctx.req.device_id, recipients = rcpts.len(), bytes = wire.len(), "{cmd} delivered to SMTP");

    if save_sent && ctx.s.smtp.save_in_sent {
        match ctx.sess.special_folder(FT_SENT).await {
            Ok(Some(sent)) => {
                if let Err(e) = ctx.sess.mail_append(sent.path(), "\\Seen", &out).await {
                    tracing::warn!(user = %ctx.user(), "saving to Sent failed: {e:#}");
                }
            }
            Ok(None) => tracing::warn!(user = %ctx.user(), "no Sent folder found; copy not saved"),
            Err(e) => {
                tracing::warn!(user = %ctx.user(), "looking up Sent folder failed; copy not saved: {e:#}")
            }
        }
    }
    if let Some((folder, uid, _)) = &original {
        let flag = if cmd == "SmartForward" {
            "$Forwarded"
        } else {
            "\\Answered"
        };
        if let Err(e) = ctx.sess.mail_add_flag(folder.path(), *uid, flag).await {
            tracing::warn!(user = %ctx.user(), uid, "could not mark smart reply/forward source: {e:#}");
        }
    }
    Ok(Reply::Empty)
}

fn compose_smart(
    ctx: &Ctx,
    msg: &mail_parser::Message,
    raw: &[u8],
    orig_raw: &[u8],
    forward: bool,
) -> Result<Vec<u8>> {
    let orig = MessageParser::default()
        .parse(orig_raw)
        .ok_or_else(|| anyhow!("original message unparseable"))?;
    // headers from the client message (minus MIME structure headers)
    let (hblock, _) = mime::split_headers(raw);
    let mut headers: Vec<(String, String)> = mime::header_lines(hblock)
        .into_iter()
        .filter(|(k, _)| {
            ![
                "content-type",
                "content-transfer-encoding",
                "mime-version",
                "content-disposition",
            ]
            .contains(&k.to_ascii_lowercase().as_str())
        })
        .collect();
    if !forward {
        if let Some(mid) = orig.message_id() {
            if !headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("In-Reply-To"))
            {
                headers.push(("In-Reply-To".into(), format!("<{mid}>")));
            }
            if !headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("References"))
            {
                let mut refs: Vec<String> = orig
                    .references()
                    .as_text_list()
                    .map(|l| l.iter().map(|r| format!("<{r}>")).collect())
                    .or_else(|| orig.references().as_text().map(|r| vec![format!("<{r}>")]))
                    .unwrap_or_default();
                refs.push(format!("<{mid}>"));
                headers.push(("References".into(), refs.join(" ")));
            }
        }
    }
    let new_text = msg.body_text(0).map(|s| s.into_owned()).unwrap_or_default();
    let new_html = if msg.html_body_count() > 0
        && msg
            .html_bodies()
            .any(|p| matches!(p.body, mail_parser::PartType::Html(_)))
    {
        msg.body_html(0).map(|s| s.into_owned())
    } else {
        None
    };
    let o_text = orig
        .body_text(0)
        .map(|s| s.into_owned())
        .unwrap_or_else(|| {
            orig.body_html(0)
                .map(|h| html_to_text(&h))
                .unwrap_or_default()
        });
    let o_html = if orig.html_body_count() > 0
        && orig
            .html_bodies()
            .any(|p| matches!(p.body, mail_parser::PartType::Html(_)))
    {
        orig.body_html(0).map(|s| s.into_owned())
    } else {
        None
    };
    let addr = |a: Option<&mail_parser::Address>| {
        a.map(|a| {
            a.iter()
                .map(|x| match (x.name(), x.address()) {
                    (Some(n), Some(ad)) => format!("{n} <{ad}>"),
                    (None, Some(ad)) => ad.to_string(),
                    _ => String::new(),
                })
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default()
    };
    let date = orig.date().map(|d| d.to_rfc822()).unwrap_or_default();
    let subj = orig.subject().unwrap_or("").to_string();
    let from = addr(orig.from());
    let to = addr(orig.to());
    let (text, html, mut atts) = if forward && !ctx.s.imap.inline_forward {
        (
            new_text.clone(),
            new_html.clone(),
            vec![mime::Attachment {
                name: format!("{}.eml", if subj.is_empty() { "message" } else { &subj }),
                content_type: "message/rfc822".into(),
                data: orig_raw.to_vec(),
                content_id: None,
                inline: false,
            }],
        )
    } else if forward {
        let head = format!("-------- Original Message --------\nSubject: {subj}\nDate: {date}\nFrom: {from}\nTo: {to}\n\n");
        let text = format!("{new_text}\n\n{head}{o_text}");
        let html = new_html.clone().map(|nh| {
            let oh = o_html.clone().unwrap_or_else(|| format!("<pre>{}</pre>", html_escape(&o_text)));
            format!(
                "{nh}<br><div>-------- Original Message --------<br>Subject: {}<br>Date: {}<br>From: {}<br>To: {}<br><br>{oh}</div>",
                html_escape(&subj),
                html_escape(&date),
                html_escape(&from),
                html_escape(&to)
            )
        });
        let mut a = Vec::new();
        for (i, part) in orig.attachments().enumerate() {
            if let Some((name, ct, data)) = email::attachment(orig_raw, i) {
                a.push(mime::Attachment {
                    name,
                    content_type: ct,
                    data,
                    content_id: part.content_id().map(|s| s.to_string()),
                    inline: false,
                });
            }
        }
        (text, html, a)
    } else {
        let quoted: String = o_text.lines().map(|l| format!("> {l}\n")).collect();
        let text = format!("{new_text}\n\nOn {date}, {from} wrote:\n{quoted}");
        let html = new_html.clone().map(|nh| {
            let oh = o_html.clone().unwrap_or_else(|| format!("<pre>{}</pre>", html_escape(&o_text)));
            format!(
                "{nh}<br><div>On {}, {} wrote:</div><blockquote style=\"margin:0 0 0 .8ex;border-left:1px #ccc solid;padding-left:1ex\">{oh}</blockquote>",
                html_escape(&date),
                html_escape(&from)
            )
        });
        (text, html, Vec::new())
    };
    // attachments the client added itself
    for (i, part) in msg.attachments().enumerate() {
        if let Some((name, ct, data)) = email::attachment(raw, i) {
            atts.push(mime::Attachment {
                name,
                content_type: ct,
                data,
                content_id: part.content_id().map(|s| s.to_string()),
                inline: false,
            });
        }
    }
    Ok(mime::build(&headers, Some(&text), html.as_deref(), &atts))
}

// ------------------------------------------------------------------ MeetingResponse

pub async fn meeting_response(ctx: &mut Ctx, req: Option<Element>) -> Result<Reply> {
    let mut root = Element::new("MeetingResponse:MeetingResponse");
    let Some(req) = req else {
        return Ok(Reply::Wbxml(root));
    };
    for r in req.children_named("MeetingResponse:Request") {
        let resp_code = r.child_u32("MeetingResponse:UserResponse").unwrap_or(0);
        let col = r
            .child_text("MeetingResponse:CollectionId")
            .unwrap_or_default();
        let rid = r
            .child_text("MeetingResponse:RequestId")
            .or_else(|| r.child_text("Search:LongId"))
            .unwrap_or_default();
        let mut res = Element::new("MeetingResponse:Result")
            .with_text("MeetingResponse:RequestId", rid.clone());
        let outcome: Result<Option<String>> = async {
            let col = if col.is_empty() {
                super::sync::collection_of(&rid).to_string()
            } else {
                col.clone()
            };
            let folder = resolve(ctx, &col)
                .await?
                .ok_or_else(|| anyhow!("collection not found"))?;
            let sid = if rid.contains(':') {
                rid.clone()
            } else {
                format!("{col}:{rid}")
            };
            match folder.kind() {
                Kind::Mail => {
                    let uid: u32 = parse_server_id(ctx, &sid, &folder.id)
                        .await?
                        .and_then(|u| u.parse().ok())
                        .ok_or_else(|| anyhow!("item not found"))?;
                    let m = ctx.sess.fetch_mail(folder.path(), uid).await?;
                    let ics =
                        email::calendar_of(&m.body).ok_or_else(|| anyhow!("no calendar part"))?;
                    let partstat = match resp_code {
                        1 => "ACCEPTED",
                        2 => "TENTATIVE",
                        _ => "DECLINED",
                    };
                    let mut cal_id = None;
                    if resp_code != 3 && ctx.s.caldav.enabled {
                        if let Some(cal) = ctx.sess.special_folder(FT_CALENDAR).await? {
                            let updated = calendar::set_partstat(&ics, &ctx.sess.email, partstat)
                                .ok_or_else(|| anyhow!("bad calendar data"))?;
                            let (id, _) = ctx.sess.dav_put(&cal, None, updated, None).await?;
                            let cal_sid = folder_short(ctx, &cal.id).await?;
                            cal_id = Some(server_id(ctx, &cal_sid, &cal.id, &id).await?);
                        }
                    }
                    // the device sends the reply e-mail itself; remove the invitation like Z-Push.
                    // The calendar response was already committed above, so a cleanup failure is
                    // non-fatal but must not disappear silently.
                    if let Err(e) = ctx.sess.mail_delete(&folder, uid, true).await {
                        tracing::warn!(user = %ctx.user(), uid, "meeting response saved but invitation cleanup failed: {e:#}");
                    }
                    Ok(cal_id)
                }
                Kind::Calendar => {
                    let id = parse_server_id(ctx, &sid, &folder.id)
                        .await?
                        .ok_or_else(|| anyhow!("item not found"))?;
                    let cur = ctx.sess.fetch_dav(&folder, &id).await?;
                    let partstat = match resp_code {
                        1 => "ACCEPTED",
                        2 => "TENTATIVE",
                        _ => "DECLINED",
                    };
                    let updated = calendar::set_partstat(
                        cur.data.as_deref().unwrap_or(""),
                        &ctx.sess.email,
                        partstat,
                    )
                    .ok_or_else(|| anyhow!("bad calendar data"))?;
                    ctx.sess
                        .dav_put(&folder, Some(&id), updated, Some(&cur.etag))
                        .await?;
                    Ok(Some(sid))
                }
                _ => Err(anyhow!("invalid collection")),
            }
        }
        .await;
        match outcome {
            Ok(cal) => {
                res.push_text("MeetingResponse:Status", "1");
                if let Some(c) = cal {
                    if resp_code != 3 {
                        res.push_text("MeetingResponse:CalendarId", c);
                    }
                }
                db::audit(
                    &ctx.app.db,
                    ctx.user(),
                    "meeting_response",
                    &rid,
                    &ctx.ip,
                    &resp_code.to_string(),
                )
                .await;
            }
            Err(e) => {
                tracing::warn!(user = %ctx.user(), "MeetingResponse failed: {e:#}");
                res.push_text(
                    "MeetingResponse:Status",
                    if e.to_string().contains("not found") {
                        "2"
                    } else {
                        "4"
                    },
                );
            }
        }
        root.push(res);
    }
    Ok(Reply::Wbxml(root))
}

async fn folder_short(ctx: &Ctx, bid: &str) -> Result<String> {
    Ok(db::folder_short_id(&ctx.app.db, ctx.user(), bid)
        .await?
        .to_string())
}
