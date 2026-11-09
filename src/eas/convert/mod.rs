//! Conversions between backend formats (RFC 5322, iCalendar, vCard) and EAS ApplicationData.

pub mod calendar;
pub mod contact;
pub mod email;
pub mod task;

use crate::util::{html_to_text, text_to_html, truncate_bytes};
use crate::wbxml::Element;

pub const BODY_TEXT: u8 = 1;
pub const BODY_HTML: u8 = 2;
pub const BODY_RTF: u8 = 3;
pub const BODY_MIME: u8 = 4;

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct BodyPref {
    pub typ: u8,
    pub trunc: Option<u32>,
    pub all_or_none: bool,
    pub preview: Option<u32>,
}

/// Options of a collection (or ItemOperations/Search fetch).
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct Options {
    pub prefs: Vec<BodyPref>,
    pub mime_support: u8,
    /// AS 2.5 Truncation code (0..9)
    pub legacy_trunc: Option<u8>,
    pub mime_trunc: Option<u8>,
    pub filter_type: u8,
    pub conflict: Option<u8>,
    pub max_items: Option<u32>,
}

impl Options {
    fn u8_value(v: Option<u32>) -> Option<u8> {
        v.and_then(|n| u8::try_from(n).ok())
    }

    pub fn parse(opts: &Element) -> Options {
        let mut o = Options::default();
        for bp in opts.children_named("AirSyncBase:BodyPreference") {
            o.prefs.push(BodyPref {
                typ: Self::u8_value(bp.child_u32("AirSyncBase:Type")).unwrap_or(1),
                trunc: bp.child_u32("AirSyncBase:TruncationSize"),
                all_or_none: bp.child_u32("AirSyncBase:AllOrNone").unwrap_or(0) == 1,
                preview: bp.child_u32("AirSyncBase:Preview"),
            });
        }
        o.mime_support = Self::u8_value(opts.child_u32("AirSync:MIMESupport")).unwrap_or(0);
        o.legacy_trunc = Self::u8_value(opts.child_u32("AirSync:Truncation"));
        o.mime_trunc = Self::u8_value(opts.child_u32("AirSync:MIMETruncation"));
        o.filter_type = Self::u8_value(opts.child_u32("AirSync:FilterType")).unwrap_or(0);
        o.conflict = Self::u8_value(opts.child_u32("AirSync:Conflict"));
        o.max_items = opts.child_u32("AirSync:MaxItems");
        o
    }

    pub fn wants(&self, t: u8) -> Option<&BodyPref> {
        self.prefs.iter().find(|p| p.typ == t)
    }
}

/// AS 2.5 truncation codes to byte sizes.
pub fn legacy_trunc_size(code: u8) -> Option<usize> {
    match code {
        0 => Some(0),
        1 => Some(4096),
        2 => Some(5120),
        3 => Some(7168),
        4 => Some(10240),
        5 => Some(20480),
        6 => Some(51200),
        7 => Some(102400),
        _ => None,
    }
}

/// Build an AirSyncBase:Body element for PIM items (calendar/contacts/tasks), which store
/// plain text natively.
pub fn pim_body(text: &str, opts: &Options, ver: u32) -> Option<Element> {
    if ver < 120 {
        return None;
    }
    let want_html = opts.wants(BODY_HTML).is_some() && opts.wants(BODY_TEXT).is_none();
    let pref = opts
        .wants(if want_html { BODY_HTML } else { BODY_TEXT })
        .cloned()
        .unwrap_or(BodyPref {
            typ: BODY_TEXT,
            ..Default::default()
        });
    let data = if pref.typ == BODY_HTML {
        text_to_html(text)
    } else {
        text.replace("\r\n", "\n").replace('\n', "\r\n")
    };
    Some(body_element(pref.typ, &data, &pref, Some(text)))
}

/// Create AirSyncBase:Body with truncation / preview handling.
pub fn body_element(
    typ: u8,
    data: &str,
    pref: &BodyPref,
    plain_for_preview: Option<&str>,
) -> Element {
    let full = data.len();
    let mut body = Element::new("AirSyncBase:Body").with_text("AirSyncBase:Type", typ.to_string());
    let truncated = pref.trunc.map(|t| (t as usize) < full).unwrap_or(false);
    body.push_text("AirSyncBase:EstimatedDataSize", full.to_string());
    if truncated {
        body.push_text("AirSyncBase:Truncated", "1");
        if !pref.all_or_none {
            let t = pref.trunc.unwrap_or(0) as usize;
            body.push_text("AirSyncBase:Data", truncate_bytes(data, t));
        }
    } else if full > 0 {
        body.push_text("AirSyncBase:Data", data);
    }
    if let Some(p) = pref.preview.filter(|p| *p > 0) {
        let src = plain_for_preview.map(|s| s.to_string()).unwrap_or_else(|| {
            if typ == BODY_HTML {
                html_to_text(data)
            } else {
                data.to_string()
            }
        });
        let flat: String = src.split_whitespace().collect::<Vec<_>>().join(" ");
        body.push_text(
            "AirSyncBase:Preview",
            truncate_bytes(&flat, p.min(255) as usize),
        );
    }
    body
}

/// Extract plain text from a client supplied body (AirSyncBase:Body or legacy fields).
pub fn incoming_body(app: &Element, legacy_ns: &str) -> Option<String> {
    if let Some(b) = app.child("AirSyncBase:Body") {
        let typ = b.child_u32("AirSyncBase:Type").unwrap_or(1);
        let data = b.child_text("AirSyncBase:Data")?;
        return Some(if typ == 2_u32 {
            html_to_text(&data)
        } else {
            data.replace("\r\n", "\n")
        });
    }
    app.child_text(&format!("{legacy_ns}:Body"))
        .map(|s| s.replace("\r\n", "\n"))
}

pub fn categories(app: &Element, ns: &str) -> Option<Vec<String>> {
    app.child(&format!("{ns}:Categories")).map(|c| {
        c.children_named(&format!("{ns}:Category"))
            .map(|x| x.text_value())
            .filter(|s| !s.is_empty())
            .collect()
    })
}

pub fn categories_element(ns: &str, cats: &[String]) -> Option<Element> {
    if cats.is_empty() {
        return None;
    }
    let mut c = Element::new(&format!("{ns}:Categories"));
    for x in cats {
        c.push_text(&format!("{ns}:Category"), x.clone());
    }
    Some(c)
}
