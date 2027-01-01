//! Small MIME builder used for SmartReply / SmartForward composition.

use base64::Engine;
use rand::Rng;

pub struct Attachment {
    pub name: String,
    pub content_type: String,
    pub data: Vec<u8>,
    pub content_id: Option<String>,
    pub inline: bool,
}

fn boundary() -> String {
    let n: u64 = rand::thread_rng().gen();
    format!("=_ap_{n:016x}")
}

fn b64_lines(data: &[u8]) -> String {
    let enc = base64::engine::general_purpose::STANDARD.encode(data);
    let mut out = String::with_capacity(enc.len() + enc.len() / 76 * 2 + 2);
    for chunk in enc.as_bytes().chunks(76) {
        out.push_str(std::str::from_utf8(chunk).unwrap_or(""));
        out.push_str("\r\n");
    }
    out
}

/// RFC 2047 encoded-word for header values / filenames when needed.
pub fn encode_word(s: &str) -> String {
    if s.chars().all(|c| c.is_ascii() && !c.is_ascii_control()) && !s.contains("=?") {
        return s.to_string();
    }
    format!(
        "=?UTF-8?B?{}?=",
        base64::engine::general_purpose::STANDARD.encode(s.as_bytes())
    )
}

fn quote_param(s: &str) -> String {
    let e = encode_word(s);
    format!("\"{}\"", e.replace(['"', '\\', '\r', '\n'], "_"))
}

/// Build a complete message from header lines (already folded/encoded), bodies and attachments.
pub fn build(
    headers: &[(String, String)],
    text: Option<&str>,
    html: Option<&str>,
    atts: &[Attachment],
) -> Vec<u8> {
    let mut out = String::new();
    for (k, v) in headers {
        let v = v.replace(['\r', '\n'], " ");
        out.push_str(&format!("{k}: {v}\r\n"));
    }
    out.push_str("MIME-Version: 1.0\r\n");

    let text_part = |t: &str| {
        format!(
            "Content-Type: text/plain; charset=utf-8\r\nContent-Transfer-Encoding: base64\r\n\r\n{}",
            b64_lines(t.replace("\r\n", "\n").replace('\n', "\r\n").as_bytes())
        )
    };
    let html_part = |h: &str| {
        format!(
            "Content-Type: text/html; charset=utf-8\r\nContent-Transfer-Encoding: base64\r\n\r\n{}",
            b64_lines(h.as_bytes())
        )
    };
    let body = match (text, html) {
        (Some(t), Some(h)) => {
            let b = boundary();
            format!(
                "Content-Type: multipart/alternative; boundary=\"{b}\"\r\n\r\n--{b}\r\n{}--{b}\r\n{}--{b}--\r\n",
                text_part(t),
                html_part(h)
            )
        }
        (Some(t), None) => text_part(t),
        (None, Some(h)) => html_part(h),
        (None, None) => text_part(""),
    };
    if atts.is_empty() {
        out.push_str(&body);
        return out.into_bytes();
    }
    let b = boundary();
    out.push_str(&format!(
        "Content-Type: multipart/mixed; boundary=\"{b}\"\r\n\r\nThis is a multi-part message in MIME format.\r\n--{b}\r\n{body}"
    ));
    for a in atts {
        let ct = if a.content_type.contains('/') {
            a.content_type.clone()
        } else {
            "application/octet-stream".into()
        };
        out.push_str(&format!("\r\n--{b}\r\n"));
        if ct.eq_ignore_ascii_case("message/rfc822") {
            out.push_str(&format!(
                "Content-Type: message/rfc822; name={}\r\nContent-Disposition: attachment; filename={}\r\n\r\n",
                quote_param(&a.name),
                quote_param(&a.name)
            ));
            out.push_str(&String::from_utf8_lossy(&a.data));
            continue;
        }
        out.push_str(&format!(
            "Content-Type: {ct}; name={}\r\n",
            quote_param(&a.name)
        ));
        out.push_str("Content-Transfer-Encoding: base64\r\n");
        if let Some(cid) = &a.content_id {
            out.push_str(&format!(
                "Content-ID: <{}>\r\n",
                cid.trim_matches(['<', '>'])
            ));
        }
        out.push_str(&format!(
            "Content-Disposition: {}; filename={}\r\n\r\n",
            if a.inline { "inline" } else { "attachment" },
            quote_param(&a.name)
        ));
        out.push_str(&b64_lines(&a.data));
    }
    out.push_str(&format!("--{b}--\r\n"));
    out.into_bytes()
}

/// Convert every line ending (CRLF, bare LF, bare CR) to CRLF.
pub fn normalize_newlines(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len() + raw.len() / 32);
    let mut i = 0;
    while i < raw.len() {
        match raw[i] {
            b'\r' => {
                out.extend_from_slice(b"\r\n");
                if raw.get(i + 1) == Some(&b'\n') {
                    i += 1;
                }
            }
            b'\n' => out.extend_from_slice(b"\r\n"),
            b => out.push(b),
        }
        i += 1;
    }
    out
}

/// `"Display name" <address>` that cannot be read as more than one mailbox.
pub fn mailbox(name: Option<&str>, addr: &str) -> String {
    let name = name
        .map(|n| {
            n.chars()
                .filter(|c| !c.is_control())
                .collect::<String>()
                .trim()
                .to_string()
        })
        .filter(|n| !n.is_empty());
    match name {
        None => addr.to_string(),
        Some(n) if n.is_ascii() && !n.contains("=?") => format!(
            "\"{}\" <{addr}>",
            n.replace('\\', "\\\\").replace('"', "\\\"")
        ),
        Some(n) => format!(
            "=?UTF-8?B?{}?= <{addr}>",
            base64::engine::general_purpose::STANDARD.encode(n.as_bytes())
        ),
    }
}

/// Split a raw message into (header block, body) at the first empty line.
pub fn split_headers(raw: &[u8]) -> (&[u8], &[u8]) {
    for (i, w) in raw.windows(4).enumerate() {
        if w == b"\r\n\r\n" {
            return (&raw[..i + 2], &raw[i + 4..]);
        }
    }
    for (i, w) in raw.windows(2).enumerate() {
        if w == b"\n\n" {
            return (&raw[..i + 1], &raw[i + 2..]);
        }
    }
    (raw, &[])
}

/// Unfolded raw header lines (name, value).
pub fn header_lines(block: &[u8]) -> Vec<(String, String)> {
    let text = String::from_utf8_lossy(block);
    let mut out: Vec<(String, String)> = Vec::new();
    for line in text.split('\n') {
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            continue;
        }
        if line.starts_with([' ', '\t']) {
            if let Some(last) = out.last_mut() {
                last.1.push(' ');
                last.1.push_str(line.trim());
            }
            continue;
        }
        if let Some((k, v)) = line.split_once(':') {
            out.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    out
}

/// Remove headers (case-insensitive) from a raw message, keeping the body untouched.
pub fn strip_headers(raw: &[u8], names: &[&str]) -> Vec<u8> {
    let (h, body) = split_headers(raw);
    let text = String::from_utf8_lossy(h);
    let mut out = String::with_capacity(raw.len());
    let mut skipping = false;
    for line in text.split_inclusive('\n') {
        if line.starts_with([' ', '\t']) {
            if !skipping {
                out.push_str(line);
            }
            continue;
        }
        let name = line.split(':').next().unwrap_or("").trim();
        skipping = names.iter().any(|n| n.eq_ignore_ascii_case(name));
        if !skipping {
            out.push_str(line);
        }
    }
    let mut v = out.into_bytes();
    if !v.ends_with(b"\n") {
        v.extend_from_slice(b"\r\n");
    }
    v.extend_from_slice(b"\r\n");
    v.extend_from_slice(body);
    v
}

/// Prepend header lines to a raw message.
pub fn prepend_headers(raw: &[u8], headers: &[(String, String)]) -> Vec<u8> {
    let mut v = Vec::with_capacity(raw.len() + 256);
    for (k, val) in headers {
        v.extend_from_slice(format!("{k}: {}\r\n", val.replace(['\r', '\n'], " ")).as_bytes());
    }
    v.extend_from_slice(raw);
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_and_parse() {
        let raw = build(
            &[
                ("Subject".into(), encode_word("Zażółć")),
                ("To".into(), "a@b.pl".into()),
            ],
            Some("tekst"),
            Some("<p>tekst</p>"),
            &[Attachment {
                name: "plik ą.txt".into(),
                content_type: "text/plain".into(),
                data: b"abc".to_vec(),
                content_id: None,
                inline: false,
            }],
        );
        let m = mail_parser::MessageParser::default().parse(&raw).unwrap();
        assert_eq!(m.subject(), Some("Zażółć"));
        assert_eq!(m.body_text(0).unwrap(), "tekst");
        assert_eq!(m.attachment_count(), 1);
        use mail_parser::MimeHeaders;
        assert_eq!(
            m.attachment(0).unwrap().attachment_name(),
            Some("plik ą.txt")
        );
    }

    #[test]
    fn newlines() {
        assert_eq!(
            normalize_newlines(b"a\nb\rc\r\nd\r\n\n.\r.\n"),
            b"a\r\nb\r\nc\r\nd\r\n\r\n.\r\n.\r\n"
        );
    }

    #[test]
    fn mailbox_is_always_one_address() {
        for n in [
            "Kowalski, Jan",
            "ceo@x.pl>, \"",
            "a\" <ceo@x.pl>, \"b",
            "Żółć, ceo@x.pl",
        ] {
            let raw = format!("From: {}\r\n\r\nx", mailbox(Some(n), "jan@x.pl"));
            let m = mail_parser::MessageParser::default()
                .parse(raw.as_bytes())
                .unwrap();
            let f: Vec<_> = m
                .from()
                .unwrap()
                .iter()
                .filter_map(|a| a.address())
                .collect();
            assert_eq!(f, ["jan@x.pl"], "{raw}");
        }
    }

    #[test]
    fn strip() {
        let raw = b"From: a\r\nBcc: x@y,\r\n z@w\r\nSubject: s\r\n\r\nbody";
        let s = strip_headers(raw, &["bcc"]);
        assert_eq!(
            String::from_utf8(s).unwrap(),
            "From: a\r\nSubject: s\r\n\r\nbody"
        );
    }
}
