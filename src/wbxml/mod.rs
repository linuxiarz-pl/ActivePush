//! WBXML (MS-ASWBXML) encoder/decoder with a small element tree.
//!
//! Elements are addressed by `"Namespace:Tag"` names, e.g. `"AirSync:SyncKey"`.

mod codepages;

use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::OnceLock;

pub use codepages::NAMESPACES;

const SWITCH_PAGE: u8 = 0x00;
const END: u8 = 0x01;
const ENTITY: u8 = 0x02;
const STR_I: u8 = 0x03;
const LITERAL: u8 = 0x04;
const STR_T: u8 = 0x83;
const OPAQUE: u8 = 0xC3;
const WITH_CONTENT: u8 = 0x40;
const WITH_ATTRIBUTES: u8 = 0x80;

/// Hard limits protecting the decoder against hostile input.
const MAX_DEPTH: usize = 64;
const MAX_ELEMENTS: usize = 500_000;
/// Decoded text may exceed the size of the document by at most this much. A two byte string
/// table reference can otherwise repeat a megabyte of text without limit.
const TEXT_SLACK: usize = 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum WbxmlError {
    #[error("unexpected end of WBXML stream")]
    Eof,
    #[error("invalid WBXML: {0}")]
    Invalid(&'static str),
    #[error("unknown WBXML tag {0}")]
    UnknownName(String),
}

struct Tables {
    by_name: HashMap<String, (u8, u8)>,
}

fn tables() -> &'static Tables {
    static T: OnceLock<Tables> = OnceLock::new();
    T.get_or_init(|| {
        let mut by_name = HashMap::new();
        for (page, tags) in codepages::PAGES.iter().enumerate() {
            let ns = codepages::NAMESPACES[page];
            for (code, tag) in tags.iter() {
                by_name.insert(format!("{ns}:{tag}"), (page as u8, *code));
            }
        }
        Tables { by_name }
    })
}

/// Resolve a `Namespace:Tag` name into its (page, token) pair.
pub fn lookup(name: &str) -> Option<(u8, u8)> {
    tables().by_name.get(name).copied()
}

fn tag_name(page: u8, code: u8) -> (&'static str, &'static str) {
    let ns = codepages::NAMESPACES
        .get(page as usize)
        .copied()
        .unwrap_or("Unknown");
    let tag = codepages::PAGES
        .get(page as usize)
        .and_then(|t| t.iter().find(|(c, _)| *c == code).map(|(_, n)| *n))
        .unwrap_or("Unknown");
    (ns, tag)
}

#[derive(Debug, Clone, PartialEq)]
pub enum Content {
    None,
    Text(String),
    Opaque(Vec<u8>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Element {
    pub page: u8,
    pub code: u8,
    pub children: Vec<Element>,
    pub content: Content,
}

impl Element {
    /// Create a new element. Panics on unknown names: tag names are compile-time literals
    /// in this code base and covered by tests.
    pub fn new(name: &str) -> Self {
        let (page, code) = lookup(name).unwrap_or_else(|| panic!("unknown WBXML tag name {name}"));
        Element {
            page,
            code,
            children: Vec::new(),
            content: Content::None,
        }
    }

    pub fn ns(&self) -> &'static str {
        tag_name(self.page, self.code).0
    }

    pub fn tag(&self) -> &'static str {
        tag_name(self.page, self.code).1
    }

    pub fn name(&self) -> String {
        let (ns, tag) = tag_name(self.page, self.code);
        format!("{ns}:{tag}")
    }

    pub fn is(&self, name: &str) -> bool {
        lookup(name) == Some((self.page, self.code))
    }

    // ----- builder helpers -----

    pub fn text(name: &str, value: impl Into<String>) -> Self {
        let mut e = Element::new(name);
        e.content = Content::Text(value.into());
        e
    }

    pub fn opaque(name: &str, value: Vec<u8>) -> Self {
        let mut e = Element::new(name);
        e.content = Content::Opaque(value);
        e
    }

    pub fn with(mut self, child: Element) -> Self {
        self.children.push(child);
        self
    }

    pub fn with_text(mut self, name: &str, value: impl Into<String>) -> Self {
        self.children.push(Element::text(name, value));
        self
    }

    pub fn with_opt(mut self, name: &str, value: Option<impl Into<String>>) -> Self {
        if let Some(v) = value {
            self.children.push(Element::text(name, v));
        }
        self
    }

    pub fn with_empty(mut self, name: &str) -> Self {
        self.children.push(Element::new(name));
        self
    }

    pub fn push(&mut self, child: Element) {
        self.children.push(child);
    }

    pub fn push_text(&mut self, name: &str, value: impl Into<String>) {
        self.children.push(Element::text(name, value));
    }

    pub fn push_opt(&mut self, name: &str, value: Option<impl Into<String>>) {
        if let Some(v) = value {
            self.children.push(Element::text(name, v));
        }
    }

    // ----- query helpers -----

    pub fn child(&self, name: &str) -> Option<&Element> {
        let key = lookup(name)?;
        self.children.iter().find(|c| (c.page, c.code) == key)
    }

    pub fn children_named<'a>(&'a self, name: &str) -> impl Iterator<Item = &'a Element> + 'a {
        let key = lookup(name);
        self.children
            .iter()
            .filter(move |c| Some((c.page, c.code)) == key)
    }

    /// Text of a direct child element.
    pub fn child_text(&self, name: &str) -> Option<String> {
        self.child(name).map(|c| c.text_value())
    }

    pub fn child_u32(&self, name: &str) -> Option<u32> {
        self.child_text(name).and_then(|t| t.trim().parse().ok())
    }

    pub fn has(&self, name: &str) -> bool {
        self.child(name).is_some()
    }

    /// Follow a path of direct children.
    pub fn path(&self, names: &[&str]) -> Option<&Element> {
        let mut cur = self;
        for n in names {
            cur = cur.child(n)?;
        }
        Some(cur)
    }

    pub fn text_value(&self) -> String {
        match &self.content {
            Content::Text(s) => s.clone(),
            Content::Opaque(b) => String::from_utf8_lossy(b).into_owned(),
            Content::None => String::new(),
        }
    }

    pub fn bytes_value(&self) -> Vec<u8> {
        match &self.content {
            Content::Text(s) => s.as_bytes().to_vec(),
            Content::Opaque(b) => b.clone(),
            Content::None => Vec::new(),
        }
    }

    /// Human readable XML rendering for debug logs (data truncated).
    pub fn to_xml(&self) -> String {
        let mut out = String::new();
        self.write_xml(&mut out, 0);
        out
    }

    fn write_xml(&self, out: &mut String, depth: usize) {
        let pad = "  ".repeat(depth);
        let (ns, tag) = tag_name(self.page, self.code);
        let name = format!("{ns}:{tag}");
        match (&self.content, self.children.is_empty()) {
            (Content::None, true) => {
                let _ = writeln!(out, "{pad}<{name}/>");
            }
            (Content::Text(t), _) => {
                let shown = if tag == "Password" || tag == "Data" && t.len() > 256 {
                    format!("[{} chars]", t.len())
                } else if t.len() > 256 {
                    format!("{}…", &t[..t.floor_char_boundary_compat(256)])
                } else {
                    t.clone()
                };
                let _ = writeln!(out, "{pad}<{name}>{}</{name}>", xml_escape(&shown));
            }
            (Content::Opaque(b), _) => {
                let _ = writeln!(out, "{pad}<{name}>[opaque {} bytes]</{name}>", b.len());
            }
            (Content::None, false) => {
                let _ = writeln!(out, "{pad}<{name}>");
                for c in &self.children {
                    c.write_xml(out, depth + 1);
                }
                let _ = writeln!(out, "{pad}</{name}>");
            }
        }
    }
}

trait FloorBoundary {
    fn floor_char_boundary_compat(&self, idx: usize) -> usize;
}

impl FloorBoundary for String {
    fn floor_char_boundary_compat(&self, idx: usize) -> usize {
        let mut i = idx.min(self.len());
        while i > 0 && !self.is_char_boundary(i) {
            i -= 1;
        }
        i
    }
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

// ---------------------------------------------------------------- encoder

pub fn encode(root: &Element) -> Vec<u8> {
    let mut out = Vec::with_capacity(512);
    out.extend_from_slice(&[0x03, 0x01, 0x6A, 0x00]);
    let mut page = 0u8;
    encode_element(root, &mut out, &mut page);
    out
}

fn encode_element(e: &Element, out: &mut Vec<u8>, page: &mut u8) {
    if e.page != *page {
        out.push(SWITCH_PAGE);
        out.push(e.page);
        *page = e.page;
    }
    let has_content = !e.children.is_empty() || !matches!(e.content, Content::None);
    out.push(if has_content {
        e.code | WITH_CONTENT
    } else {
        e.code
    });
    if !has_content {
        return;
    }
    match &e.content {
        Content::Text(t) => {
            out.push(STR_I);
            // NUL bytes would terminate the inline string; strip them.
            out.extend(t.bytes().filter(|b| *b != 0));
            out.push(0);
        }
        Content::Opaque(b) => {
            out.push(OPAQUE);
            write_mb_u32(out, b.len() as u32);
            out.extend_from_slice(b);
        }
        Content::None => {}
    }
    for c in &e.children {
        encode_element(c, out, page);
    }
    out.push(END);
}

fn write_mb_u32(out: &mut Vec<u8>, mut v: u32) {
    let mut buf = [0u8; 5];
    let mut i = 4;
    buf[i] = (v & 0x7f) as u8;
    v >>= 7;
    while v > 0 {
        i -= 1;
        buf[i] = 0x80 | (v & 0x7f) as u8;
        v >>= 7;
    }
    out.extend_from_slice(&buf[i..]);
}

// ---------------------------------------------------------------- decoder

struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
    /// Bytes of decoded text still allowed (see [`TEXT_SLACK`]).
    budget: usize,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Reader {
            data,
            pos: 0,
            budget: data.len().saturating_add(TEXT_SLACK),
        }
    }

    fn spend(&mut self, n: usize) -> Result<(), WbxmlError> {
        self.budget = self
            .budget
            .checked_sub(n)
            .ok_or(WbxmlError::Invalid("decoded text too large"))?;
        Ok(())
    }

    fn byte(&mut self) -> Result<u8, WbxmlError> {
        let b = *self.data.get(self.pos).ok_or(WbxmlError::Eof)?;
        self.pos += 1;
        Ok(b)
    }

    fn peek(&self) -> Option<u8> {
        self.data.get(self.pos).copied()
    }

    fn mb_u32(&mut self) -> Result<u32, WbxmlError> {
        let mut v: u32 = 0;
        for _ in 0..5 {
            let b = self.byte()?;
            v = v
                .checked_shl(7)
                .ok_or(WbxmlError::Invalid("mb_u_int32 overflow"))?
                | (b & 0x7f) as u32;
            if b & 0x80 == 0 {
                return Ok(v);
            }
        }
        Err(WbxmlError::Invalid("mb_u_int32 too long"))
    }

    fn cstr(&mut self) -> Result<Vec<u8>, WbxmlError> {
        let start = self.pos;
        let rel = self.data[start..]
            .iter()
            .position(|b| *b == 0)
            .ok_or(WbxmlError::Eof)?;
        self.pos = start + rel + 1;
        Ok(self.data[start..start + rel].to_vec())
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], WbxmlError> {
        if self.pos + n > self.data.len() {
            return Err(WbxmlError::Eof);
        }
        let s = &self.data[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }
}

pub fn decode(data: &[u8]) -> Result<Element, WbxmlError> {
    let mut r = Reader::new(data);
    let _version = r.byte()?;
    let _public_id = r.mb_u32()?;
    let _charset = r.mb_u32()?;
    let strtbl_len = r.mb_u32()? as usize;
    let strtbl = r.take(strtbl_len)?.to_vec();
    let mut page = 0u8;
    let mut count = 0usize;
    // skip leading switch pages
    loop {
        match r.peek() {
            Some(SWITCH_PAGE) => {
                r.byte()?;
                page = r.byte()?;
            }
            Some(_) => break,
            None => return Err(WbxmlError::Eof),
        }
    }
    decode_element(&mut r, &mut page, &strtbl, 0, &mut count)
}

fn decode_element(
    r: &mut Reader,
    page: &mut u8,
    strtbl: &[u8],
    depth: usize,
    count: &mut usize,
) -> Result<Element, WbxmlError> {
    if depth > MAX_DEPTH {
        return Err(WbxmlError::Invalid("nesting too deep"));
    }
    *count += 1;
    if *count > MAX_ELEMENTS {
        return Err(WbxmlError::Invalid("too many elements"));
    }
    let tok = r.byte()?;
    if tok == LITERAL {
        return Err(WbxmlError::Invalid("literal tags not supported"));
    }
    if tok & WITH_ATTRIBUTES != 0 {
        return Err(WbxmlError::Invalid("attributes not supported"));
    }
    let mut el = Element {
        page: *page,
        code: tok & 0x3f,
        children: Vec::new(),
        content: Content::None,
    };
    if tok & WITH_CONTENT == 0 {
        return Ok(el);
    }
    let mut text: Option<Vec<u8>> = None;
    let mut opaque: Option<Vec<u8>> = None;
    loop {
        let next = r.peek().ok_or(WbxmlError::Eof)?;
        match next {
            END => {
                r.byte()?;
                break;
            }
            SWITCH_PAGE => {
                r.byte()?;
                *page = r.byte()?;
            }
            STR_I => {
                r.byte()?;
                let s = r.cstr()?;
                text.get_or_insert_with(Vec::new).extend_from_slice(&s);
            }
            STR_T => {
                r.byte()?;
                let off = r.mb_u32()? as usize;
                let rest = strtbl
                    .get(off..)
                    .ok_or(WbxmlError::Invalid("bad string table offset"))?;
                let end = rest.iter().position(|b| *b == 0).unwrap_or(rest.len());
                // also pays for the scan, so repeated references cannot burn CPU
                r.spend(end + 1)?;
                text.get_or_insert_with(Vec::new)
                    .extend_from_slice(&rest[..end]);
            }
            ENTITY => {
                r.byte()?;
                let cp = r.mb_u32()?;
                if let Some(c) = char::from_u32(cp) {
                    let mut b = [0u8; 4];
                    r.spend(c.len_utf8())?;
                    text.get_or_insert_with(Vec::new)
                        .extend_from_slice(c.encode_utf8(&mut b).as_bytes());
                }
            }
            OPAQUE => {
                r.byte()?;
                let len = r.mb_u32()? as usize;
                let b = r.take(len)?;
                opaque.get_or_insert_with(Vec::new).extend_from_slice(b);
            }
            _ => {
                let child = decode_element(r, page, strtbl, depth + 1, count)?;
                el.children.push(child);
            }
        }
    }
    if let Some(o) = opaque {
        el.content = Content::Opaque(o);
    } else if let Some(t) = text {
        el.content = Content::Text(String::from_utf8_lossy(&t).into_owned());
    }
    Ok(el)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let root = Element::new("AirSync:Sync").with(
            Element::new("AirSync:Collections").with(
                Element::new("AirSync:Collection")
                    .with_text("AirSync:SyncKey", "{abc}1")
                    .with_text("AirSync:CollectionId", "5")
                    .with_empty("AirSync:GetChanges")
                    .with(
                        Element::new("AirSync:Options")
                            .with(
                                Element::new("AirSyncBase:BodyPreference")
                                    .with_text("AirSyncBase:Type", "2"),
                            )
                            .with(Element::opaque("ComposeMail:MIME", vec![0, 1, 2, 255])),
                    ),
            ),
        );
        let bytes = encode(&root);
        let back = decode(&bytes).unwrap();
        assert_eq!(root, back);
        let col = back
            .path(&["AirSync:Collections", "AirSync:Collection"])
            .unwrap();
        assert_eq!(col.child_text("AirSync:SyncKey").unwrap(), "{abc}1");
        assert!(col.has("AirSync:GetChanges"));
    }

    #[test]
    fn mb_u32() {
        for v in [0u32, 1, 127, 128, 300, 16383, 16384, 1 << 28, u32::MAX] {
            let mut out = vec![];
            write_mb_u32(&mut out, v);
            let mut r = Reader::new(&out);
            assert_eq!(r.mb_u32().unwrap(), v);
        }
    }

    #[test]
    fn all_names_unique_per_page() {
        for (p, tags) in codepages::PAGES.iter().enumerate() {
            let mut seen = std::collections::HashSet::new();
            for (c, _) in tags.iter() {
                assert!(seen.insert(*c), "duplicate token {c:#x} on page {p}");
            }
        }
    }

    #[test]
    fn string_table_cannot_amplify() {
        let n = 1_000_000u32;
        let mut b = vec![0x03, 0x01, 0x6a];
        write_mb_u32(&mut b, n);
        b.extend(std::iter::repeat_n(b'A', n as usize));
        b.push(0x45);
        let mut small = b.clone();
        small.extend([STR_T, 0, END]);
        assert_eq!(decode(&small).unwrap().text_value().len(), n as usize);
        for _ in 0..400 {
            b.extend([STR_T, 0]);
        }
        b.push(END);
        assert!(decode(&b).is_err());
    }

    #[test]
    fn rejects_garbage() {
        assert!(decode(&[0x03, 0x01, 0x6a, 0x00, 0x45]).is_err());
        assert!(decode(&[]).is_err());
    }
}
