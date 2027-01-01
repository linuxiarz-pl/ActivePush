//! Generic iCalendar (RFC 5545) / vCard (RFC 6350, 2.1/3.0 tolerant) content-line model.

#[derive(Debug, Clone, PartialEq)]
pub struct Property {
    pub name: String,
    pub params: Vec<(String, String)>,
    pub value: String,
}

impl Property {
    pub fn new(name: &str, value: impl Into<String>) -> Self {
        Property {
            name: name.to_ascii_uppercase(),
            params: vec![],
            value: value.into(),
        }
    }

    pub fn text(name: &str, value: &str) -> Self {
        Property::new(name, escape_text(value))
    }

    pub fn with_param(mut self, k: &str, v: &str) -> Self {
        self.params.push((k.to_ascii_uppercase(), v.to_string()));
        self
    }

    pub fn param(&self, k: &str) -> Option<&str> {
        self.params
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(k))
            .map(|(_, v)| v.as_str())
    }

    /// All TYPE values (handles `TYPE=a,b`, repeated TYPE and vCard 2.1 bare params).
    pub fn types(&self) -> Vec<String> {
        let mut out = Vec::new();
        for (k, v) in &self.params {
            if k.eq_ignore_ascii_case("TYPE") {
                out.extend(v.split(',').map(|s| s.trim().to_ascii_lowercase()));
            } else if v.is_empty() {
                out.push(k.to_ascii_lowercase());
            }
        }
        out
    }

    pub fn text_value(&self) -> String {
        unescape_text(&self.value)
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Component {
    pub name: String,
    pub props: Vec<Property>,
    pub children: Vec<Component>,
}

impl Component {
    pub fn new(name: &str) -> Self {
        Component {
            name: name.to_ascii_uppercase(),
            ..Default::default()
        }
    }

    pub fn prop(&self, name: &str) -> Option<&Property> {
        self.props
            .iter()
            .find(|p| p.name.eq_ignore_ascii_case(name))
    }

    pub fn props_named<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Property> + 'a {
        self.props
            .iter()
            .filter(move |p| p.name.eq_ignore_ascii_case(name))
    }

    pub fn text(&self, name: &str) -> Option<String> {
        self.prop(name)
            .map(|p| p.text_value())
            .filter(|s| !s.is_empty())
    }

    pub fn remove(&mut self, name: &str) {
        self.props.retain(|p| !p.name.eq_ignore_ascii_case(name));
    }

    pub fn set(&mut self, p: Property) {
        self.remove(&p.name.clone());
        self.props.push(p);
    }

    pub fn add(&mut self, p: Property) {
        self.props.push(p);
    }

    pub fn child(&self, name: &str) -> Option<&Component> {
        self.children
            .iter()
            .find(|c| c.name.eq_ignore_ascii_case(name))
    }

    pub fn children_named<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Component> + 'a {
        self.children
            .iter()
            .filter(move |c| c.name.eq_ignore_ascii_case(name))
    }

    pub fn serialize(&self) -> String {
        let mut out = String::new();
        self.write(&mut out);
        out
    }

    fn write(&self, out: &mut String) {
        fold_line(out, &format!("BEGIN:{}", self.name));
        for p in &self.props {
            let mut line = p.name.clone();
            for (k, v) in &p.params {
                line.push(';');
                line.push_str(k);
                line.push('=');
                if v.contains([':', ';', ',']) && !v.starts_with('"') {
                    line.push('"');
                    line.push_str(&v.replace('"', "'"));
                    line.push('"');
                } else {
                    line.push_str(v);
                }
            }
            line.push(':');
            line.push_str(&p.value);
            fold_line(out, &line);
        }
        for c in &self.children {
            c.write(out);
        }
        fold_line(out, &format!("END:{}", self.name));
    }
}

fn fold_line(out: &mut String, line: &str) {
    // fold at 75 octets on char boundaries
    let line = line.replace(['\r', '\n'], "");
    let mut count = 0;
    for c in line.chars() {
        let l = c.len_utf8();
        if count + l > 75 {
            out.push_str("\r\n ");
            count = 1;
        }
        out.push(c);
        count += l;
    }
    out.push_str("\r\n");
}

/// Parse an iCalendar/vCard stream. Returns the top-level components.
pub fn parse(input: &str) -> Vec<Component> {
    // unfold
    let mut lines: Vec<String> = Vec::new();
    for raw in input.split('\n') {
        let raw = raw.strip_suffix('\r').unwrap_or(raw);
        if (raw.starts_with(' ') || raw.starts_with('\t')) && !lines.is_empty() {
            lines.last_mut().unwrap().push_str(&raw[1..]);
        } else if !raw.is_empty() {
            lines.push(raw.to_string());
        }
    }
    // vCard 2.1 quoted-printable soft line breaks. Whether a line is quoted-printable is
    // decided once, when it starts: re-checking the growing line for every continuation
    // makes the cost quadratic, and this parser sees invitations from unknown senders.
    let mut merged: Vec<String> = Vec::new();
    let mut last_is_qp = false;
    for l in lines {
        if last_is_qp {
            if let Some(last) = merged.last_mut().filter(|m| m.ends_with('=')) {
                last.pop();
                last.push_str(&l);
                continue;
            }
        }
        last_is_qp = declares_quoted_printable(&l);
        merged.push(l);
    }

    let mut stack: Vec<Component> = vec![Component::new("ROOT")];
    for line in merged {
        let Some(p) = parse_line(&line) else { continue };
        if p.name == "BEGIN" {
            if stack.len() > 32 {
                break;
            }
            stack.push(Component::new(&p.value));
        } else if p.name == "END" {
            if stack.len() > 1 {
                let c = stack.pop().unwrap();
                stack.last_mut().unwrap().children.push(c);
            }
        } else if let Some(top) = stack.last_mut() {
            if top.props.len() < 10_000 {
                top.props.push(p);
            }
        }
    }
    while stack.len() > 1 {
        let c = stack.pop().unwrap();
        stack.last_mut().unwrap().children.push(c);
    }
    stack.pop().map(|r| r.children).unwrap_or_default()
}

fn declares_quoted_printable(line: &str) -> bool {
    const NEEDLE: &[u8] = b"QUOTED-PRINTABLE";
    let head = line.split(':').next().unwrap_or("").as_bytes();
    head.windows(NEEDLE.len())
        .any(|w| w.eq_ignore_ascii_case(NEEDLE))
}

fn parse_line(line: &str) -> Option<Property> {
    // find the first ':' not inside quotes
    let mut in_q = false;
    let mut colon = None;
    for (i, c) in line.char_indices() {
        match c {
            '"' => in_q = !in_q,
            ':' if !in_q => {
                colon = Some(i);
                break;
            }
            _ => {}
        }
    }
    let colon = colon?;
    let head = &line[..colon];
    let mut value = line[colon + 1..].to_string();
    let mut parts = split_unquoted(head, ';').into_iter();
    let mut name = parts.next()?.trim().to_ascii_uppercase();
    // strip vCard group prefix (item1.EMAIL)
    if let Some((_, n)) = name.split_once('.') {
        name = n.to_string();
    }
    let mut params = Vec::new();
    for p in parts {
        match p.split_once('=') {
            Some((k, v)) => params.push((
                k.trim().to_ascii_uppercase(),
                v.trim().trim_matches('"').to_string(),
            )),
            None => params.push((p.trim().to_ascii_uppercase(), String::new())),
        }
    }
    let qp = params.iter().any(|(k, v)| {
        (k == "ENCODING" && v.eq_ignore_ascii_case("QUOTED-PRINTABLE")) || k == "QUOTED-PRINTABLE"
    });
    if qp {
        value = decode_qp(&value);
        params.retain(|(k, v)| {
            !(k == "ENCODING" && v.eq_ignore_ascii_case("QUOTED-PRINTABLE"))
                && k != "QUOTED-PRINTABLE"
        });
    }
    Some(Property {
        name,
        params,
        value,
    })
}

fn split_unquoted(s: &str, sep: char) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_q = false;
    for c in s.chars() {
        if c == '"' {
            in_q = !in_q;
        }
        if c == sep && !in_q {
            out.push(std::mem::take(&mut cur));
        } else {
            cur.push(c);
        }
    }
    out.push(cur);
    out
}

fn decode_qp(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'=' && i + 2 < b.len() + 1 {
            if let (Some(h), Some(l)) = (b.get(i + 1), b.get(i + 2)) {
                if let Ok(v) = u8::from_str_radix(&format!("{}{}", *h as char, *l as char), 16) {
                    out.push(v);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn escape_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            ';' => out.push_str("\\;"),
            ',' => out.push_str("\\,"),
            '\n' => out.push_str("\\n"),
            '\r' => {}
            _ => out.push(c),
        }
    }
    out
}

pub fn unescape_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars();
    while let Some(c) = it.next() {
        if c == '\\' {
            match it.next() {
                Some('n') | Some('N') => out.push('\n'),
                Some(o) => out.push(o),
                None => {}
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Split a structured value (N, ADR) on unescaped `;`.
pub fn split_structured(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut esc = false;
    for c in s.chars() {
        if esc {
            cur.push('\\');
            cur.push(c);
            esc = false;
        } else if c == '\\' {
            esc = true;
        } else if c == ';' {
            out.push(unescape_text(&std::mem::take(&mut cur)));
        } else {
            cur.push(c);
        }
    }
    out.push(unescape_text(&cur));
    out
}

/// Split a list value (CATEGORIES) on unescaped `,`.
pub fn split_list(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut esc = false;
    for c in s.chars() {
        if esc {
            cur.push('\\');
            cur.push(c);
            esc = false;
        } else if c == '\\' {
            esc = true;
        } else if c == ',' {
            out.push(unescape_text(&std::mem::take(&mut cur)));
        } else {
            cur.push(c);
        }
    }
    out.push(unescape_text(&cur));
    out.into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_and_roundtrip() {
        let src = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:abc\r\nSUMMARY:Spotkanie\\, ważne\r\nDESCRIPTION:Linia 1\\nLinia 2 bardzo długa linia, która musi zostać zawinięta bo przekracza 75 bajtów w UTF-8 ąęś\r\nDTSTART;TZID=Europe/Warsaw:20261105T100000\r\nATTENDEE;CN=\"Kowalski, Jan\";PARTSTAT=ACCEPTED:mailto:jan@x.pl\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let c = parse(src);
        assert_eq!(c.len(), 1);
        let ev = c[0].child("VEVENT").unwrap();
        assert_eq!(ev.text("SUMMARY").unwrap(), "Spotkanie, ważne");
        assert_eq!(
            ev.prop("DTSTART").unwrap().param("TZID"),
            Some("Europe/Warsaw")
        );
        assert_eq!(
            ev.prop("ATTENDEE").unwrap().param("CN"),
            Some("Kowalski, Jan")
        );
        let again = parse(&c[0].serialize());
        assert_eq!(again[0], c[0]);
    }

    #[test]
    fn vcard21() {
        let src = "BEGIN:VCARD\nVERSION:2.1\nitem1.TEL;CELL;PREF:+48 600\nN;ENCODING=QUOTED-PRINTABLE;CHARSET=UTF-8:Kowalsk=C4=85;Anna;;;\nEND:VCARD\n";
        let c = parse(src);
        let tel = c[0].prop("TEL").unwrap();
        assert!(tel.types().contains(&"cell".to_string()));
        assert_eq!(
            split_structured(&c[0].prop("N").unwrap().value)[0],
            "Kowalską"
        );
    }
}
