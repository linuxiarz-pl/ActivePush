//! Tiny namespace-aware XML DOM built on quick-xml (no DTD / entity expansion).

use anyhow::{bail, Result};
use quick_xml::events::Event;
use quick_xml::name::ResolveResult;
use quick_xml::NsReader;

#[derive(Debug, Clone, Default)]
pub struct XNode {
    pub ns: String,
    pub name: String,
    pub text: String,
    pub attrs: Vec<(String, String)>,
    pub children: Vec<XNode>,
}

impl XNode {
    pub fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
    pub fn child(&self, name: &str) -> Option<&XNode> {
        self.children
            .iter()
            .find(|c| c.name.eq_ignore_ascii_case(name))
    }
    pub fn children_named<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a XNode> + 'a {
        self.children
            .iter()
            .filter(move |c| c.name.eq_ignore_ascii_case(name))
    }
    /// Depth-first search for the first descendant with this local name.
    pub fn find(&self, name: &str) -> Option<&XNode> {
        for c in &self.children {
            if c.name.eq_ignore_ascii_case(name) {
                return Some(c);
            }
            if let Some(f) = c.find(name) {
                return Some(f);
            }
        }
        None
    }
    pub fn find_all<'a>(&'a self, name: &str, out: &mut Vec<&'a XNode>) {
        for c in &self.children {
            if c.name.eq_ignore_ascii_case(name) {
                out.push(c);
            }
            c.find_all(name, out);
        }
    }
    pub fn text_of(&self, name: &str) -> Option<String> {
        self.find(name).map(|n| n.text.trim().to_string())
    }
}

fn attrs_of(e: &quick_xml::events::BytesStart) -> Vec<(String, String)> {
    e.attributes()
        .flatten()
        .take(64)
        .map(|a| {
            (
                String::from_utf8_lossy(a.key.local_name().as_ref()).into_owned(),
                a.unescape_value()
                    .map(|v| v.into_owned())
                    .unwrap_or_default(),
            )
        })
        .collect()
}

pub fn parse(xml: &[u8]) -> Result<XNode> {
    if xml.len() > 64 * 1024 * 1024 {
        bail!("XML document too large");
    }
    let text = String::from_utf8_lossy(xml);
    // Refuse DTDs outright (XXE / billion laughs protection).
    if text.contains("<!DOCTYPE") || text.contains("<!ENTITY") {
        bail!("XML DTD not allowed");
    }
    let mut reader = NsReader::from_str(&text);
    reader.config_mut().trim_text(false);
    let mut stack: Vec<XNode> = vec![XNode::default()];
    let mut depth = 0usize;
    loop {
        match reader.read_resolved_event()? {
            (ns, Event::Start(e)) => {
                depth += 1;
                if depth > 128 {
                    bail!("XML nesting too deep");
                }
                let ns = match ns {
                    ResolveResult::Bound(n) => String::from_utf8_lossy(n.as_ref()).into_owned(),
                    _ => String::new(),
                };
                stack.push(XNode {
                    ns,
                    name: String::from_utf8_lossy(e.local_name().as_ref()).into_owned(),
                    attrs: attrs_of(&e),
                    ..Default::default()
                });
            }
            (ns, Event::Empty(e)) => {
                let ns = match ns {
                    ResolveResult::Bound(n) => String::from_utf8_lossy(n.as_ref()).into_owned(),
                    _ => String::new(),
                };
                let node = XNode {
                    ns,
                    name: String::from_utf8_lossy(e.local_name().as_ref()).into_owned(),
                    attrs: attrs_of(&e),
                    ..Default::default()
                };
                if let Some(top) = stack.last_mut() {
                    top.children.push(node);
                }
            }
            (_, Event::End(_)) => {
                depth = depth.saturating_sub(1);
                let node = stack.pop().unwrap_or_default();
                match stack.last_mut() {
                    Some(top) => top.children.push(node),
                    None => bail!("unbalanced XML"),
                }
            }
            (_, Event::Text(t)) => {
                if let Some(top) = stack.last_mut() {
                    let s = t.unescape().map(|c| c.into_owned()).unwrap_or_default();
                    top.text.push_str(&s);
                }
            }
            (_, Event::CData(t)) => {
                if let Some(top) = stack.last_mut() {
                    top.text.push_str(&String::from_utf8_lossy(&t));
                }
            }
            (_, Event::Eof) => break,
            (_, Event::DocType(_)) => bail!("XML DTD not allowed"),
            _ => {}
        }
    }
    let root = stack.pop().unwrap_or_default();
    root.children
        .into_iter()
        .next()
        .ok_or_else(|| anyhow::anyhow!("empty XML document"))
}

#[cfg(test)]
mod tests {
    #[test]
    fn parse_ns() {
        let x = br#"<?xml version="1.0"?><d:multistatus xmlns:d="DAV:"><d:response><d:href>/a/b.ics</d:href><d:propstat><d:prop><d:getetag>"x"</d:getetag></d:prop></d:propstat></d:response></d:multistatus>"#;
        let n = super::parse(x).unwrap();
        assert_eq!(n.name, "multistatus");
        assert_eq!(n.ns, "DAV:");
        assert_eq!(n.text_of("getetag").unwrap(), "\"x\"");
    }

    #[test]
    fn rejects_dtd() {
        assert!(super::parse(b"<!DOCTYPE x [<!ENTITY a \"b\">]><x>&a;</x>").is_err());
    }
}
