//! RFC 5322 message -> EAS Email ApplicationData.

use base64::Engine;
use mail_parser::{MessageParser, MimeHeaders, PartType};

use super::{body_element, legacy_trunc_size, BodyPref, Options, BODY_HTML, BODY_MIME, BODY_TEXT};
use crate::backend::ical;
use crate::backend::imap::FetchedMessage;
use crate::backend::tz;
use crate::util::{html_to_text, text_to_html, truncate_bytes};
use crate::wbxml::Element;

pub struct MailContext<'a> {
    pub collection: &'a str,
    pub ver: u32,
    pub opts: &'a Options,
    pub default_tz: chrono_tz::Tz,
}

fn fmt_addr(name: Option<&str>, addr: Option<&str>) -> String {
    match (name.map(str::trim).filter(|n| !n.is_empty()), addr) {
        (Some(n), Some(a)) => format!("\"{}\" <{}>", n.replace('"', "'"), a),
        (None, Some(a)) => a.to_string(),
        (Some(n), None) => n.to_string(),
        _ => String::new(),
    }
}

fn addr_list(a: Option<&mail_parser::Address>) -> Option<String> {
    let a = a?;
    let v: Vec<String> = a
        .iter()
        .map(|x| fmt_addr(x.name(), x.address()))
        .filter(|s| !s.is_empty())
        .collect();
    (!v.is_empty()).then(|| v.join(", "))
}

fn display_names(a: Option<&mail_parser::Address>) -> Option<String> {
    let a = a?;
    let v: Vec<String> = a
        .iter()
        .map(|x| x.name().or(x.address()).unwrap_or("").to_string())
        .filter(|s| !s.is_empty())
        .collect();
    (!v.is_empty()).then(|| v.join("; "))
}

pub fn file_reference(collection: &str, uid: u32, idx: usize) -> String {
    format!("{collection}:{uid}:{idx}")
}

pub fn parse_file_reference(r: &str) -> Option<(String, u32, usize)> {
    let mut it = r.rsplitn(3, ':');
    let idx = it.next()?.parse().ok()?;
    let uid = it.next()?.parse().ok()?;
    let col = it.next()?.to_string();
    Some((col, uid, idx))
}

/// Outlook compatible GlobalObjId wrapping an iCalendar UID.
pub fn global_obj_id(uid: &str) -> String {
    let mut v =
        hex::decode("040000008200E00074C5B7101A82E0080000000000000000000000000000000000000000")
            .unwrap();
    if uid.len() <= 64 {
        v.extend_from_slice(&((13 + uid.len()) as u32).to_le_bytes());
        v.extend_from_slice(b"vCal-Uid");
        v.extend_from_slice(&1u32.to_le_bytes());
        v.extend_from_slice(uid.as_bytes());
        v.push(0);
    } else if let Ok(b) = hex::decode(uid) {
        v = b;
    }
    base64::engine::general_purpose::STANDARD.encode(v)
}

pub fn uid_from_global_obj_id(b64: &str) -> Option<String> {
    let b = base64::engine::general_purpose::STANDARD
        .decode(b64.trim())
        .ok()?;
    let pos = b
        .windows(8)
        .position(|w| w.eq_ignore_ascii_case(b"vCal-Uid"))?;
    if pos < 4 {
        return None;
    }
    let len = u32::from_le_bytes([b[pos - 4], b[pos - 3], b[pos - 2], b[pos - 1]]) as usize;
    let start = pos + 12;
    let end = (start + len.saturating_sub(13)).min(b.len());
    Some(String::from_utf8_lossy(&b[start..end]).into_owned())
}

fn conversation_id(subject: &str) -> Vec<u8> {
    const PREFIXES: [&str; 9] = [
        "re:", "fw:", "fwd:", "aw:", "odp:", "pd:", "wg:", "sv:", "tr:",
    ];
    let mut t = subject.trim();
    for _ in 0..50 {
        let Some(p) = PREFIXES
            .iter()
            .find(|p| t.get(..p.len()).is_some_and(|h| h.eq_ignore_ascii_case(p)))
        else {
            break;
        };
        t = t[p.len()..].trim_start();
    }
    use md5::{Digest, Md5};
    Md5::digest(t.to_lowercase().as_bytes()).to_vec()
}

pub struct Converted {
    pub app: Element,
    pub size: usize,
}

/// Convert a fetched message to ApplicationData.
pub fn to_eas(m: &FetchedMessage, ctx: &MailContext) -> Converted {
    let parser = MessageParser::default();
    let msg = parser.parse(&m.body);
    let mut app = Element::new("AirSync:ApplicationData");
    let ver = ctx.ver;
    let Some(msg) = msg else {
        app.push_text("Email:Subject", "(unparseable message)");
        app.push_text("Email:Read", "0");
        app.push_text("Email:MessageClass", "IPM.Note");
        return Converted {
            app,
            size: m.body.len(),
        };
    };

    let subject = msg.subject().unwrap_or("").to_string();
    app.push_opt("Email:To", addr_list(msg.to()));
    app.push_opt("Email:Cc", addr_list(msg.cc()));
    app.push_opt("Email:From", addr_list(msg.from()));
    app.push_text("Email:Subject", subject.clone());
    app.push_opt("Email:ReplyTo", addr_list(msg.reply_to()));
    let date = m
        .internal_date
        .or_else(|| {
            msg.date()
                .and_then(|d| chrono::DateTime::from_timestamp(d.to_timestamp(), 0))
        })
        .unwrap_or_else(chrono::Utc::now);
    app.push_text("Email:DateReceived", tz::fmt_iso(&date));
    app.push_opt("Email:DisplayTo", display_names(msg.to()));
    app.push_text("Email:ThreadTopic", subject.clone());
    let importance = {
        let xp = msg
            .header_raw("X-Priority")
            .unwrap_or("")
            .trim()
            .to_string();
        let imp = msg
            .header_raw("Importance")
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if xp.starts_with('1') || xp.starts_with('2') || imp == "high" {
            2
        } else if xp.starts_with('4') || xp.starts_with('5') || imp == "low" {
            0
        } else {
            1
        }
    };
    app.push_text("Email:Importance", importance.to_string());
    let read = m.flags.iter().any(|f| f.eq_ignore_ascii_case("\\Seen"));
    app.push_text("Email:Read", if read { "1" } else { "0" });

    // ---- attachments
    let mut atts = Vec::new();
    for (idx, part) in msg.attachments().enumerate() {
        let name = part
            .attachment_name()
            .map(|s| s.to_string())
            .unwrap_or_else(|| {
                let ct = part.content_type();
                let ext = match ct.and_then(|c| c.subtype()).unwrap_or("bin") {
                    "calendar" => "ics",
                    "rfc822" => "eml",
                    s => s,
                };
                format!("attachment{}.{}", idx + 1, ext)
            });
        let size = part.contents().len();
        let cid = part
            .content_id()
            .map(|c| c.trim_matches(['<', '>']).to_string());
        let inline = part
            .content_disposition()
            .map(|d| d.ctype().eq_ignore_ascii_case("inline"))
            .unwrap_or(false)
            && cid.is_some();
        atts.push((idx, name, size, cid, inline, part.is_message()));
    }
    if !atts.is_empty() {
        if ver >= 120 {
            let mut a = Element::new("AirSyncBase:Attachments");
            for (idx, name, size, cid, inline, is_msg) in &atts {
                let mut e = Element::new("AirSyncBase:Attachment")
                    .with_text("AirSyncBase:DisplayName", name.clone())
                    .with_text(
                        "AirSyncBase:FileReference",
                        file_reference(ctx.collection, m.uid, *idx),
                    )
                    .with_text("AirSyncBase:Method", if *is_msg { "5" } else { "1" })
                    .with_text("AirSyncBase:EstimatedDataSize", size.to_string());
                if let Some(c) = cid {
                    e.push_text("AirSyncBase:ContentId", c.clone());
                }
                if *inline {
                    e.push_text("AirSyncBase:IsInline", "1");
                }
                a.push(e);
            }
            app.push(a);
        } else {
            let mut a = Element::new("Email:Attachments");
            for (idx, name, size, _, _, _) in &atts {
                a.push(
                    Element::new("Email:Attachment")
                        .with_text("Email:AttMethod", "1")
                        .with_text("Email:AttSize", size.to_string())
                        .with_text("Email:DisplayName", name.clone())
                        .with_text("Email:AttName", file_reference(ctx.collection, m.uid, *idx)),
                );
            }
            app.push(a);
        }
    }

    // ---- body
    let html = msg
        .body_html(0)
        .map(|s| s.into_owned())
        .filter(|_| msg.html_body_count() > 0 && has_real_html(&msg));
    let text = msg.body_text(0).map(|s| s.into_owned());
    let plain = text
        .clone()
        .unwrap_or_else(|| html.as_deref().map(html_to_text).unwrap_or_default());
    let ctype = msg
        .content_type()
        .map(|c| format!("{}/{}", c.ctype(), c.subtype().unwrap_or("")).to_ascii_lowercase())
        .unwrap_or_default();
    let is_smime = ctype.contains("signed") || ctype.contains("pkcs7");
    let native = if html.is_some() { BODY_HTML } else { BODY_TEXT };
    let opts = ctx.opts;
    if ver >= 120 {
        let want_mime = opts.wants(BODY_MIME).is_some()
            && (opts.mime_support == 2 || (opts.mime_support == 1 && is_smime));
        let (typ, data): (u8, String) = if want_mime {
            (BODY_MIME, String::from_utf8_lossy(&m.body).into_owned())
        } else if opts.wants(BODY_HTML).is_some()
            && (html.is_some() || opts.wants(BODY_TEXT).is_none())
        {
            (
                BODY_HTML,
                html.clone().unwrap_or_else(|| text_to_html(&plain)),
            )
        } else {
            (BODY_TEXT, plain.replace("\r\n", "\n").replace('\n', "\r\n"))
        };
        let pref = opts.wants(typ).cloned().unwrap_or(BodyPref {
            typ,
            ..Default::default()
        });
        app.push(body_element(typ, &data, &pref, Some(&plain)));
    } else {
        // AS 2.5
        if opts.mime_support == 2 || (opts.mime_support == 1 && is_smime) {
            let raw = String::from_utf8_lossy(&m.body).into_owned();
            let limit = opts.mime_trunc.and_then(legacy_trunc_size);
            let t = limit.map(|l| l < raw.len()).unwrap_or(false);
            app.push_text("Email:MIMETruncated", if t { "1" } else { "0" });
            app.push_text("Email:MIMESize", raw.len().to_string());
            app.push_text(
                "Email:MIMEData",
                truncate_bytes(&raw, limit.unwrap_or(usize::MAX)),
            );
        } else {
            let limit = opts.legacy_trunc.and_then(legacy_trunc_size);
            let t = limit.map(|l| l < plain.len()).unwrap_or(false);
            app.push_text("Email:BodyTruncated", if t { "1" } else { "0" });
            app.push_text(
                "Email:Body",
                truncate_bytes(&plain, limit.unwrap_or(usize::MAX)),
            );
        }
    }

    // ---- class / meeting
    let mut class = if is_smime {
        if ctype.contains("signed") {
            "IPM.Note.SMIME.MultipartSigned"
        } else {
            "IPM.Note.SMIME"
        }
        .to_string()
    } else {
        "IPM.Note".to_string()
    };
    let mut meeting: Option<Element> = None;
    if let Some(ics) = find_calendar_part(&msg) {
        if let Some((cls, mr)) = meeting_request(&ics, ctx.default_tz) {
            class = cls;
            meeting = mr;
        }
    }
    app.push_text("Email:MessageClass", class);
    if let Some(mr) = meeting {
        app.push(mr);
    }
    app.push_text("Email:InternetCPID", "65001");
    if ver >= 120 {
        let flagged = m.flags.iter().any(|f| f.eq_ignore_ascii_case("\\Flagged"));
        if flagged {
            app.push(
                Element::new("Email:Flag")
                    .with_text("Email:FlagStatus", "2")
                    .with_text("Email:FlagType", "Flag for follow up"),
            );
        } else {
            app.push(Element::new("Email:Flag"));
        }
        app.push_text("Email:ContentClass", "urn:content-classes:message");
        app.push_text("AirSyncBase:NativeBodyType", native.to_string());
    }
    if ver >= 140 {
        app.push(Element::opaque(
            "Email2:ConversationId",
            conversation_id(&subject),
        ));
        let mut idx = Vec::with_capacity(5);
        idx.push(0x01);
        idx.extend_from_slice(&(date.timestamp() as u32).to_be_bytes());
        app.push(Element::opaque("Email2:ConversationIndex", idx));
        let answered = m.flags.iter().any(|f| f.eq_ignore_ascii_case("\\Answered"));
        let forwarded = m
            .flags
            .iter()
            .any(|f| f.eq_ignore_ascii_case("$Forwarded") || f.eq_ignore_ascii_case("Forwarded"));
        if answered || forwarded {
            app.push_text("Email2:LastVerbExecuted", if forwarded { "3" } else { "1" });
            app.push_text("Email2:LastVerbExecutionTime", tz::fmt_iso(&date));
        }
    }
    Converted {
        app,
        size: m.body.len(),
    }
}

/// Changes-only payload (flags) for Sync Change commands.
pub fn flags_change(flags: &[String], ver: u32) -> Element {
    let mut app = Element::new("AirSync:ApplicationData");
    let read = flags.iter().any(|f| f.eq_ignore_ascii_case("\\Seen"));
    app.push_text("Email:Read", if read { "1" } else { "0" });
    if ver >= 120 {
        if flags.iter().any(|f| f.eq_ignore_ascii_case("\\Flagged")) {
            app.push(
                Element::new("Email:Flag")
                    .with_text("Email:FlagStatus", "2")
                    .with_text("Email:FlagType", "Flag for follow up"),
            );
        } else {
            app.push(Element::new("Email:Flag"));
        }
    }
    app
}

pub fn flags_from_fingerprint(fp: &str) -> Vec<String> {
    let mut v = Vec::new();
    for c in fp.chars() {
        match c {
            'S' => v.push("\\Seen".to_string()),
            'F' => v.push("\\Flagged".to_string()),
            'A' => v.push("\\Answered".to_string()),
            'W' => v.push("$Forwarded".to_string()),
            _ => {}
        }
    }
    v
}

fn has_real_html(msg: &mail_parser::Message) -> bool {
    msg.html_bodies()
        .any(|p| matches!(p.body, PartType::Html(_)))
}

/// Invitations are a few kilobytes; larger calendar parts stay ordinary attachments.
const MAX_INVITATION: usize = 1024 * 1024;

fn find_calendar_part(msg: &mail_parser::Message) -> Option<String> {
    for part in msg.parts.iter() {
        let ct = part.content_type();
        let is_cal = ct
            .map(|c| {
                c.ctype().eq_ignore_ascii_case("text")
                    && c.subtype()
                        .map(|s| s.eq_ignore_ascii_case("calendar"))
                        .unwrap_or(false)
            })
            .unwrap_or(false);
        if is_cal && part.contents().len() > MAX_INVITATION {
            return None;
        }
        if is_cal {
            if let Some(t) = part.text_contents() {
                return Some(t.to_string());
            }
            return Some(String::from_utf8_lossy(part.contents()).into_owned());
        }
    }
    None
}

/// Build Email:MeetingRequest from an iMIP calendar part.
fn meeting_request(ics: &str, default_tz: chrono_tz::Tz) -> Option<(String, Option<Element>)> {
    let cals = ical::parse(ics);
    let cal = cals.first()?;
    let method = cal.text("METHOD").unwrap_or_default().to_ascii_uppercase();
    let ev = cal.child("VEVENT")?;
    let class = match method.as_str() {
        "REQUEST" => "IPM.Schedule.Meeting.Request",
        "CANCEL" => "IPM.Schedule.Meeting.Canceled",
        "REPLY" => {
            let st = ev
                .prop("ATTENDEE")
                .and_then(|a| a.param("PARTSTAT"))
                .unwrap_or("")
                .to_ascii_uppercase();
            match st.as_str() {
                "ACCEPTED" => "IPM.Schedule.Meeting.Resp.Pos",
                "TENTATIVE" => "IPM.Schedule.Meeting.Resp.Tent",
                "DECLINED" => "IPM.Schedule.Meeting.Resp.Neg",
                _ => "IPM.Note",
            }
        }
        _ => return None,
    };
    if !(method == "REQUEST" || method == "CANCEL") {
        return Some((class.to_string(), None));
    }
    let start = ev
        .prop("DTSTART")
        .and_then(|p| tz::parse_ical_time(p, default_tz))?;
    let end = ev
        .prop("DTEND")
        .and_then(|p| tz::parse_ical_time(p, default_tz))
        .map(|t| t.utc)
        .unwrap_or(start.utc + chrono::Duration::hours(1));
    let mut mr = Element::new("Email:MeetingRequest");
    mr.push_text("Email:AllDayEvent", if start.all_day { "1" } else { "0" });
    mr.push_text("Email:StartTime", tz::fmt_iso(&start.utc));
    let stamp = ev
        .prop("DTSTAMP")
        .and_then(|p| tz::parse_ical_time(p, default_tz))
        .map(|t| t.utc)
        .unwrap_or_else(chrono::Utc::now);
    mr.push_text("Email:DtStamp", tz::fmt_iso(&stamp));
    mr.push_text("Email:EndTime", tz::fmt_iso(&end));
    mr.push_text(
        "Email:InstanceType",
        if ev.prop("RRULE").is_some() { "1" } else { "0" },
    );
    mr.push_opt("Email:Location", ev.text("LOCATION"));
    if let Some(o) = ev.prop("ORGANIZER") {
        let addr = o
            .value
            .trim_start_matches("mailto:")
            .trim_start_matches("MAILTO:")
            .to_string();
        mr.push_text("Email:Organizer", fmt_addr(o.param("CN"), Some(&addr)));
    }
    if ev.child("VALARM").is_some() {
        mr.push_text("Email:Reminder", "15");
    }
    mr.push_text("Email:ResponseRequested", "1");
    let sens = match ev
        .text("CLASS")
        .unwrap_or_default()
        .to_ascii_uppercase()
        .as_str()
    {
        "PRIVATE" => "2",
        "CONFIDENTIAL" => "3",
        _ => "0",
    };
    mr.push_text("Email:Sensitivity", sens);
    mr.push_text("Email:BusyStatus", "2");
    let tzone = start.tz.unwrap_or(default_tz);
    mr.push_text(
        "Email:TimeZone",
        tz::blob_for(&tzone, chrono::Datelike::year(&start.utc)),
    );
    if let Some(uid) = ev.text("UID") {
        mr.push_text("Email:GlobalObjId", global_obj_id(&uid));
    }
    mr.push_text("Email2:MeetingMessageType", "1");
    Some((class.to_string(), Some(mr)))
}

/// Raw bytes of one attachment by index (as numbered in `to_eas`).
pub fn attachment(raw: &[u8], idx: usize) -> Option<(String, String, Vec<u8>)> {
    let msg = MessageParser::default().parse(raw)?;
    let part = msg.attachments().nth(idx)?;
    let ct = part
        .content_type()
        .map(|c| format!("{}/{}", c.ctype(), c.subtype().unwrap_or("octet-stream")))
        .unwrap_or_else(|| "application/octet-stream".into());
    let name = part.attachment_name().unwrap_or("attachment").to_string();
    let data = if part.is_message() {
        // keep the embedded message raw
        raw.get(part.raw_body_offset() as usize..part.raw_end_offset() as usize)
            .map(|s| s.to_vec())
            .unwrap_or_else(|| part.contents().to_vec())
    } else {
        part.contents().to_vec()
    };
    Some((name, ct, data))
}

/// Calendar part of a message (for MeetingResponse).
pub fn calendar_of(raw: &[u8]) -> Option<String> {
    let msg = MessageParser::default().parse(raw)?;
    find_calendar_part(&msg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn goid_roundtrip() {
        let g = global_obj_id("abc-123@example.com");
        assert_eq!(uid_from_global_obj_id(&g).unwrap(), "abc-123@example.com");
    }

    #[test]
    fn convert_simple() {
        let raw = "From: Jan <jan@x.pl>\r\nTo: Anna <anna@x.pl>\r\nSubject: =?utf-8?q?Za=C5=BC=C3=B3=C5=82=C4=87?=\r\nDate: Thu, 05 Nov 2026 10:00:00 +0100\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nTreść wiadomości\r\n".as_bytes().to_vec();
        let m = FetchedMessage {
            uid: 7,
            flags: vec!["\\Seen".into()],
            internal_date: None,
            body: raw,
            size: 0,
        };
        let opts = Options {
            prefs: vec![BodyPref {
                typ: 1,
                trunc: Some(5),
                ..Default::default()
            }],
            ..Default::default()
        };
        let c = to_eas(
            &m,
            &MailContext {
                collection: "3",
                ver: 141,
                opts: &opts,
                default_tz: chrono_tz::UTC,
            },
        );
        assert_eq!(c.app.child_text("Email:Subject").unwrap(), "Zażółć");
        assert_eq!(c.app.child_text("Email:Read").unwrap(), "1");
        let body = c.app.child("AirSyncBase:Body").unwrap();
        assert_eq!(body.child_text("AirSyncBase:Truncated").unwrap(), "1");
        assert_eq!(body.child_text("AirSyncBase:Data").unwrap(), "Treś");
        assert!(c.app.child_text("Email:From").unwrap().contains("jan@x.pl"));
    }

    #[test]
    fn fileref() {
        assert_eq!(
            parse_file_reference("12:345:2"),
            Some(("12".into(), 345, 2))
        );
    }
}
