//! vCard <-> EAS Contacts (with lossless merge of unmapped vCard data).

use base64::Engine;
use chrono::{NaiveDate, TimeZone, Utc};
use chrono_tz::Tz;

use super::{categories, categories_element, incoming_body, pim_body, Options};
use crate::backend::ical::{self, Component, Property};
use crate::backend::tz;
use crate::wbxml::Element;

/// Phone slots: (EAS tag, required types, excluded types)
const PHONE_SLOTS: &[(&str, &[&str], &[&str])] = &[
    ("Contacts:MobilePhoneNumber", &["cell"], &[]),
    ("Contacts:BusinessFaxNumber", &["work", "fax"], &[]),
    ("Contacts:HomeFaxNumber", &["fax"], &["work"]),
    ("Contacts:PagerNumber", &["pager"], &[]),
    ("Contacts:CarPhoneNumber", &["car"], &[]),
    (
        "Contacts:BusinessPhoneNumber",
        &["work"],
        &["fax", "cell", "pager"],
    ),
    (
        "Contacts:Business2PhoneNumber",
        &["work"],
        &["fax", "cell", "pager"],
    ),
    ("Contacts:HomePhoneNumber", &["home"], &["fax", "cell"]),
    ("Contacts:Home2PhoneNumber", &["home"], &["fax", "cell"]),
    ("Contacts:RadioPhoneNumber", &["x-radio"], &[]),
    ("Contacts:AssistantPhoneNumber", &["x-assistant"], &[]),
    ("Contacts2:CompanyMainPhone", &["x-company"], &[]),
    ("Contacts2:MMS", &["x-mms"], &[]),
];

fn tel_types(slot: &str) -> &'static str {
    match slot {
        "Contacts:MobilePhoneNumber" => "CELL",
        "Contacts:BusinessFaxNumber" => "WORK,FAX",
        "Contacts:HomeFaxNumber" => "HOME,FAX",
        "Contacts:PagerNumber" => "PAGER",
        "Contacts:CarPhoneNumber" => "CAR",
        "Contacts:BusinessPhoneNumber" | "Contacts:Business2PhoneNumber" => "WORK,VOICE",
        "Contacts:HomePhoneNumber" | "Contacts:Home2PhoneNumber" => "HOME,VOICE",
        "Contacts:RadioPhoneNumber" => "X-RADIO",
        "Contacts:AssistantPhoneNumber" => "X-ASSISTANT",
        "Contacts2:CompanyMainPhone" => "X-COMPANY",
        "Contacts2:MMS" => "X-MMS",
        _ => "VOICE",
    }
}

/// Assign TEL properties to EAS slots. Returns (slot -> prop index) and leftover indices.
fn assign_tels(tels: &[&Property]) -> (Vec<(&'static str, usize)>, Vec<usize>) {
    let mut used = vec![false; tels.len()];
    let mut out = Vec::new();
    for (slot, req, exc) in PHONE_SLOTS {
        let pos = tels.iter().enumerate().position(|(i, p)| {
            if used[i] {
                return false;
            }
            let t = p.types();
            req.iter().all(|r| t.iter().any(|x| x == r))
                && !exc.iter().any(|e| t.iter().any(|x| x == e))
        });
        if let Some(i) = pos {
            used[i] = true;
            out.push((*slot, i));
        }
    }
    // untyped / voice-only numbers go to free home/business/mobile slots
    for fallback in [
        "Contacts:HomePhoneNumber",
        "Contacts:BusinessPhoneNumber",
        "Contacts:MobilePhoneNumber",
        "Contacts:Home2PhoneNumber",
        "Contacts:Business2PhoneNumber",
    ] {
        if out.iter().any(|(s, _)| *s == fallback) {
            continue;
        }
        if let Some(i) = (0..tels.len()).find(|i| {
            !used[*i] && {
                let t = tels[*i].types();
                t.is_empty()
                    || t.iter().all(|x| {
                        x == "voice" || x == "pref" || x == "other" || x.starts_with("pref")
                    })
            }
        }) {
            used[i] = true;
            out.push((fallback, i));
        }
    }
    let left = (0..tels.len()).filter(|i| !used[*i]).collect();
    (out, left)
}

const ADR_SLOTS: &[(&str, &str)] = &[("Business", "work"), ("Home", "home"), ("Other", "other")];

fn assign_adrs(adrs: &[&Property]) -> (Vec<(&'static str, usize)>, Vec<usize>) {
    let mut used = vec![false; adrs.len()];
    let mut out = Vec::new();
    for (slot, typ) in ADR_SLOTS {
        if let Some(i) =
            (0..adrs.len()).find(|i| !used[*i] && adrs[*i].types().iter().any(|t| t == typ))
        {
            used[i] = true;
            out.push((*slot, i));
        }
    }
    // untyped address -> Other / Home
    for (slot, _) in [("Other", ""), ("Home", "")] {
        if out.iter().any(|(s, _)| *s == slot) {
            continue;
        }
        if let Some(i) = (0..adrs.len()).find(|i| {
            !used[*i]
                && adrs[*i]
                    .types()
                    .iter()
                    .all(|t| t == "pref" || t == "postal" || t == "parcel")
        }) {
            used[i] = true;
            out.push((slot, i));
        }
    }
    let left = (0..adrs.len()).filter(|i| !used[*i]).collect();
    (out, left)
}

fn bday_to_eas(v: &str, dtz: &Tz) -> Option<String> {
    let v = v.trim();
    // Date syntaxes handled below are ASCII-only. Reject malformed Unicode
    // input before byte slicing so a broken vCard cannot panic the server.
    if !v.is_ascii() {
        return None;
    }
    let d = if v.len() >= 10 && v.as_bytes()[4] == b'-' {
        NaiveDate::parse_from_str(&v[..10], "%Y-%m-%d").ok()
    } else if v.starts_with("--") {
        // --MMDD (no year) -> use 1604 like Apple/Outlook
        NaiveDate::parse_from_str(&format!("1604{}", &v[2..6.min(v.len())]), "%Y%m%d").ok()
    } else {
        NaiveDate::parse_from_str(&v[..8.min(v.len())], "%Y%m%d").ok()
    }?;
    let local = dtz
        .from_local_datetime(&d.and_hms_opt(0, 0, 0)?)
        .earliest()?;
    Some(tz::fmt_iso(&local.with_timezone(&Utc)))
}

fn eas_to_date(s: &str, dtz: &Tz) -> Option<NaiveDate> {
    let t = tz::parse_eas_date(s)?;
    Some(
        (t + chrono::Duration::hours(12))
            .with_timezone(dtz)
            .date_naive(),
    )
}

pub fn to_eas(vcf: &str, opts: &Options, ver: u32, dtz: Tz, max_picture: usize) -> Option<Element> {
    let cards = ical::parse(vcf);
    let c = cards.iter().find(|c| c.name == "VCARD")?;
    let mut app = Element::new("AirSync:ApplicationData");
    let get = |n: &str| c.text(n);
    if let Some(b) = get("ANNIVERSARY")
        .or_else(|| get("X-ANNIVERSARY"))
        .and_then(|v| bday_to_eas(&v, &dtz))
    {
        app.push_text("Contacts:Anniversary", b);
    }
    app.push_opt(
        "Contacts:AssistantName",
        get("X-ASSISTANT").or_else(|| get("X-MS-ASSISTANT")),
    );
    if let Some(b) = get("BDAY").and_then(|v| bday_to_eas(&v, &dtz)) {
        app.push_text("Contacts:Birthday", b);
    }
    let note = get("NOTE").unwrap_or_default();
    if let Some(b) = pim_body(&note, opts, ver) {
        if !note.is_empty() {
            app.push(b);
        }
    } else if !note.is_empty() {
        app.push_text("Contacts:Body", note.clone());
    }
    // phones
    let tels: Vec<&Property> = c.props_named("TEL").collect();
    let (slots, _) = assign_tels(&tels);
    // addresses
    let adrs: Vec<&Property> = c.props_named("ADR").collect();
    let (aslots, _) = assign_adrs(&adrs);
    for (slot, i) in &aslots {
        let parts = ical::split_structured(&adrs[*i].value);
        let p = |n: usize| parts.get(n).cloned().unwrap_or_default();
        let street = [p(1), p(2)]
            .iter()
            .filter(|s| !s.is_empty())
            .cloned()
            .collect::<Vec<_>>()
            .join("\n");
        for (suffix, val) in [
            ("City", p(3)),
            ("Country", p(6)),
            ("PostalCode", p(5)),
            ("State", p(4)),
            ("Street", street),
        ] {
            if !val.is_empty() {
                app.push_text(&format!("Contacts:{slot}{suffix}"), val);
            }
        }
    }
    for (slot, i) in &slots {
        if !slot.starts_with("Contacts2") {
            app.push_text(slot, tels[*i].text_value());
        }
    }
    let cats: Vec<String> = c
        .props_named("CATEGORIES")
        .flat_map(|p| ical::split_list(&p.value))
        .collect();
    if let Some(e) = categories_element("Contacts", &cats) {
        app.push(e);
    }
    if let Some(org) = c.prop("ORG") {
        let parts = ical::split_structured(&org.value);
        if let Some(n) = parts.first().filter(|s| !s.is_empty()) {
            app.push_text("Contacts:CompanyName", n.clone());
        }
        if let Some(d) = parts.get(1).filter(|s| !s.is_empty()) {
            app.push_text("Contacts:Department", d.clone());
        }
    }
    for (i, e) in c.props_named("EMAIL").take(3).enumerate() {
        app.push_text(&format!("Contacts:Email{}Address", i + 1), e.text_value());
    }
    let n = c
        .prop("N")
        .map(|n| ical::split_structured(&n.value))
        .unwrap_or_default();
    let np = |i: usize| n.get(i).cloned().filter(|s| !s.is_empty());
    let fileas = get("X-EAS-FILEAS")
        .or_else(|| get("FN"))
        .or_else(|| match (np(0), np(1)) {
            (Some(l), Some(f)) => Some(format!("{l}, {f}")),
            (Some(l), None) => Some(l),
            (None, Some(f)) => Some(f),
            _ => None,
        });
    app.push_opt("Contacts:FileAs", fileas);
    app.push_opt("Contacts:FirstName", np(1));
    app.push_opt("Contacts:JobTitle", get("TITLE"));
    app.push_opt("Contacts:LastName", np(0));
    app.push_opt("Contacts:MiddleName", np(2));
    app.push_opt("Contacts:OfficeLocation", get("X-OFFICE-LOCATION"));
    app.push_opt("Contacts:Spouse", get("X-SPOUSE"));
    app.push_opt("Contacts:Suffix", np(4));
    app.push_opt("Contacts:Title", np(3));
    app.push_opt("Contacts:WebPage", get("URL"));
    app.push_opt("Contacts:YomiCompanyName", get("X-PHONETIC-ORG"));
    app.push_opt("Contacts:YomiFirstName", get("X-PHONETIC-FIRST-NAME"));
    app.push_opt("Contacts:YomiLastName", get("X-PHONETIC-LAST-NAME"));
    if let Some(ph) = c.prop("PHOTO") {
        let v = ph.value.trim();
        let data = if let Some(idx) = v.find("base64,") {
            v[idx + 7..].to_string()
        } else if ph
            .param("ENCODING")
            .map(|e| e.eq_ignore_ascii_case("b") || e.eq_ignore_ascii_case("BASE64"))
            .unwrap_or(false)
            || ph.params.iter().any(|(k, _)| k == "BASE64")
        {
            v.to_string()
        } else {
            String::new()
        };
        let data: String = data.chars().filter(|c| !c.is_whitespace()).collect();
        if !data.is_empty() && data.len() * 3 / 4 <= max_picture {
            app.push_text("Contacts:Picture", data);
        }
    }
    // Contacts2
    app.push_opt("Contacts2:CustomerId", get("X-CUSTOMER-ID"));
    app.push_opt("Contacts2:GovernmentId", get("X-GOVERNMENT-ID"));
    for (i, im) in c.props_named("IMPP").take(3).enumerate() {
        let tag = if i == 0 {
            "Contacts2:IMAddress".to_string()
        } else {
            format!("Contacts2:IMAddress{}", i + 1)
        };
        app.push_text(&tag, im.text_value());
    }
    app.push_opt("Contacts2:ManagerName", get("X-MANAGER"));
    for (slot, i) in &slots {
        if slot.starts_with("Contacts2") {
            app.push_text(slot, tels[*i].text_value());
        }
    }
    app.push_opt("Contacts2:AccountName", get("X-ACCOUNT-NAME"));
    app.push_opt("Contacts2:NickName", get("NICKNAME"));
    if ver >= 120 {
        app.push_text("AirSyncBase:NativeBodyType", "1");
    }
    Some(app)
}

const MANAGED: &[&str] = &[
    "FN",
    "N",
    "ORG",
    "TITLE",
    "BDAY",
    "ANNIVERSARY",
    "X-ANNIVERSARY",
    "URL",
    "NOTE",
    "CATEGORIES",
    "NICKNAME",
    "X-SPOUSE",
    "X-ASSISTANT",
    "X-MS-ASSISTANT",
    "X-MANAGER",
    "X-OFFICE-LOCATION",
    "X-PHONETIC-ORG",
    "X-PHONETIC-FIRST-NAME",
    "X-PHONETIC-LAST-NAME",
    "X-CUSTOMER-ID",
    "X-GOVERNMENT-ID",
    "X-ACCOUNT-NAME",
    "X-EAS-FILEAS",
    "REV",
];

pub fn from_eas(app: &Element, existing: Option<&str>, dtz: Tz) -> Option<String> {
    let mut card = existing
        .and_then(|e| ical::parse(e).into_iter().find(|c| c.name == "VCARD"))
        .unwrap_or_else(|| {
            let mut c = Component::new("VCARD");
            c.add(Property::new("VERSION", "3.0"));
            c.add(Property::new("PRODID", "-//ActivePush//ActiveSync//EN"));
            c.add(Property::text("UID", &uuid::Uuid::new_v4().to_string()));
            c
        });
    let v4 = card
        .text("VERSION")
        .map(|v| v.starts_with('4'))
        .unwrap_or(false);
    let g = |n: &str| app.child_text(n).filter(|s| !s.trim().is_empty());

    // keep overflow EMAIL/TEL/ADR/IMPP that EAS cannot represent
    let old_emails: Vec<Property> = card.props_named("EMAIL").skip(3).cloned().collect();
    let old_tels: Vec<Property> = card.props_named("TEL").cloned().collect();
    let tel_refs: Vec<&Property> = old_tels.iter().collect();
    let (_, tel_left) = assign_tels(&tel_refs);
    let keep_tels: Vec<Property> = tel_left.iter().map(|i| old_tels[*i].clone()).collect();
    let old_adrs: Vec<Property> = card.props_named("ADR").cloned().collect();
    let adr_refs: Vec<&Property> = old_adrs.iter().collect();
    let (_, adr_left) = assign_adrs(&adr_refs);
    let keep_adrs: Vec<Property> = adr_left.iter().map(|i| old_adrs[*i].clone()).collect();
    let old_impp: Vec<Property> = card.props_named("IMPP").skip(3).cloned().collect();
    let old_photo = card.prop("PHOTO").cloned();

    card.props.retain(|p| {
        !MANAGED.iter().any(|m| p.name.eq_ignore_ascii_case(m))
            && !["EMAIL", "TEL", "ADR", "IMPP", "PHOTO"].contains(&p.name.as_str())
    });

    let (first, last, middle, title, suffix) = (
        g("Contacts:FirstName").unwrap_or_default(),
        g("Contacts:LastName").unwrap_or_default(),
        g("Contacts:MiddleName").unwrap_or_default(),
        g("Contacts:Title").unwrap_or_default(),
        g("Contacts:Suffix").unwrap_or_default(),
    );
    let company = g("Contacts:CompanyName").unwrap_or_default();
    let fn_ = [
        title.as_str(),
        first.as_str(),
        middle.as_str(),
        last.as_str(),
        suffix.as_str(),
    ]
    .iter()
    .filter(|s| !s.is_empty())
    .cloned()
    .collect::<Vec<_>>()
    .join(" ");
    let fn_ = if fn_.is_empty() {
        g("Contacts:FileAs")
            .or_else(|| (!company.is_empty()).then(|| company.clone()))
            .or_else(|| g("Contacts:Email1Address"))
            .unwrap_or_else(|| "?".into())
    } else {
        fn_
    };
    card.add(Property::text("FN", &fn_));
    card.add(Property::new(
        "N",
        [&last, &first, &middle, &title, &suffix]
            .iter()
            .map(|s| ical::escape_text(s))
            .collect::<Vec<_>>()
            .join(";"),
    ));
    if let Some(fa) = g("Contacts:FileAs") {
        if fa != fn_ {
            card.add(Property::text("X-EAS-FILEAS", &fa));
        }
    }
    let dept = g("Contacts:Department").unwrap_or_default();
    if !company.is_empty() || !dept.is_empty() {
        card.add(Property::new(
            "ORG",
            format!(
                "{};{}",
                ical::escape_text(&company),
                ical::escape_text(&dept)
            ),
        ));
    }
    if let Some(t) = g("Contacts:JobTitle") {
        card.add(Property::text("TITLE", &t));
    }
    for i in 1..=3 {
        if let Some(e) = g(&format!("Contacts:Email{i}Address")) {
            // devices send `"Name" <addr>`
            let addr = e
                .rsplit_once('<')
                .map(|(_, a)| a.trim_end_matches('>').to_string())
                .unwrap_or(e)
                .trim()
                .to_string();
            let typ = match i {
                1 => "INTERNET,WORK",
                2 => "INTERNET,HOME",
                _ => "INTERNET,OTHER",
            };
            card.add(Property::text("EMAIL", &addr).with_param("TYPE", typ));
        }
    }
    card.props.extend(old_emails);
    for (slot, _, _) in PHONE_SLOTS {
        if let Some(n) = g(slot) {
            card.add(Property::text("TEL", &n).with_param("TYPE", tel_types(slot)));
        }
    }
    card.props.extend(keep_tels);
    for (slot, typ) in ADR_SLOTS {
        let f = |s: &str| g(&format!("Contacts:{slot}{s}")).unwrap_or_default();
        let (street, city, state, zip, country) = (
            f("Street"),
            f("City"),
            f("State"),
            f("PostalCode"),
            f("Country"),
        );
        if [&street, &city, &state, &zip, &country]
            .iter()
            .any(|s| !s.is_empty())
        {
            let v = ["", "", &street, &city, &state, &zip, &country]
                .iter()
                .map(|s| ical::escape_text(s))
                .collect::<Vec<_>>()
                .join(";");
            card.add(Property::new("ADR", v).with_param("TYPE", &typ.to_ascii_uppercase()));
        }
    }
    card.props.extend(keep_adrs);
    if let Some(b) = g("Contacts:Birthday").and_then(|s| eas_to_date(&s, &dtz)) {
        card.add(Property::new(
            "BDAY",
            b.format(if v4 { "%Y%m%d" } else { "%Y-%m-%d" }).to_string(),
        ));
    }
    if let Some(b) = g("Contacts:Anniversary").and_then(|s| eas_to_date(&s, &dtz)) {
        let name = if v4 { "ANNIVERSARY" } else { "X-ANNIVERSARY" };
        card.add(Property::new(
            name,
            b.format(if v4 { "%Y%m%d" } else { "%Y-%m-%d" }).to_string(),
        ));
    }
    if let Some(u) = g("Contacts:WebPage") {
        card.add(Property::new("URL", u));
    }
    if let Some(n) = incoming_body(app, "Contacts").filter(|s| !s.trim().is_empty()) {
        card.add(Property::text("NOTE", &n));
    }
    if let Some(c) = categories(app, "Contacts").filter(|c| !c.is_empty()) {
        card.add(Property::new(
            "CATEGORIES",
            c.iter()
                .map(|x| ical::escape_text(x))
                .collect::<Vec<_>>()
                .join(","),
        ));
    }
    for (tag, prop) in [
        ("Contacts:AssistantName", "X-ASSISTANT"),
        ("Contacts:Spouse", "X-SPOUSE"),
        ("Contacts:OfficeLocation", "X-OFFICE-LOCATION"),
        ("Contacts:YomiCompanyName", "X-PHONETIC-ORG"),
        ("Contacts:YomiFirstName", "X-PHONETIC-FIRST-NAME"),
        ("Contacts:YomiLastName", "X-PHONETIC-LAST-NAME"),
        ("Contacts2:CustomerId", "X-CUSTOMER-ID"),
        ("Contacts2:GovernmentId", "X-GOVERNMENT-ID"),
        ("Contacts2:ManagerName", "X-MANAGER"),
        ("Contacts2:AccountName", "X-ACCOUNT-NAME"),
        ("Contacts2:NickName", "NICKNAME"),
    ] {
        if let Some(v) = g(tag) {
            card.add(Property::text(prop, &v));
        }
    }
    for t in [
        "Contacts2:IMAddress",
        "Contacts2:IMAddress2",
        "Contacts2:IMAddress3",
    ] {
        if let Some(v) = g(t) {
            card.add(Property::text("IMPP", &v));
        }
    }
    card.props.extend(old_impp);
    match app.child("Contacts:Picture") {
        Some(p) => {
            let data = p.text_value();
            if !data.is_empty()
                && base64::engine::general_purpose::STANDARD
                    .decode(data.trim())
                    .is_ok()
            {
                if v4 {
                    card.add(Property::new(
                        "PHOTO",
                        format!("data:image/jpeg;base64,{}", data.trim()),
                    ));
                } else {
                    card.add(
                        Property::new("PHOTO", data.trim().to_string())
                            .with_param("ENCODING", "b")
                            .with_param("TYPE", "JPEG"),
                    );
                }
            }
        }
        None => {
            if let Some(p) = old_photo {
                card.add(p);
            }
        }
    }
    card.add(Property::new(
        "REV",
        Utc::now().format("%Y%m%dT%H%M%SZ").to_string(),
    ));
    // VERSION must come first
    if let Some(pos) = card.props.iter().position(|p| p.name == "VERSION") {
        let v = card.props.remove(pos);
        card.props.insert(0, v);
    }
    Some(card.serialize())
}

/// Short summary for GAL / ResolveRecipients.
pub struct CardSummary {
    pub display_name: String,
    pub first: String,
    pub last: String,
    pub emails: Vec<String>,
    pub phone: String,
    pub mobile: String,
    pub company: String,
    pub title: String,
    pub office: String,
}

pub fn summary(vcf: &str) -> Option<CardSummary> {
    let cards = ical::parse(vcf);
    let c = cards.iter().find(|c| c.name == "VCARD")?;
    let n = c
        .prop("N")
        .map(|n| ical::split_structured(&n.value))
        .unwrap_or_default();
    let tels: Vec<&Property> = c.props_named("TEL").collect();
    let (slots, _) = assign_tels(&tels);
    let slot = |s: &str| {
        slots
            .iter()
            .find(|(x, _)| *x == s)
            .map(|(_, i)| tels[*i].text_value())
            .unwrap_or_default()
    };
    Some(CardSummary {
        display_name: c.text("FN").unwrap_or_default(),
        first: n.get(1).cloned().unwrap_or_default(),
        last: n.first().cloned().unwrap_or_default(),
        emails: c.props_named("EMAIL").map(|e| e.text_value()).collect(),
        phone: slot("Contacts:BusinessPhoneNumber"),
        mobile: slot("Contacts:MobilePhoneNumber"),
        company: c
            .prop("ORG")
            .map(|o| {
                ical::split_structured(&o.value)
                    .first()
                    .cloned()
                    .unwrap_or_default()
            })
            .unwrap_or_default(),
        title: c.text("TITLE").unwrap_or_default(),
        office: c.text("X-OFFICE-LOCATION").unwrap_or_default(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_lossless() {
        let v = "BEGIN:VCARD\r\nVERSION:3.0\r\nUID:c1\r\nFN:Jan Kowalski\r\nN:Kowalski;Jan;;;\r\nEMAIL;TYPE=WORK:a@x.pl\r\nEMAIL:b@x.pl\r\nEMAIL:c@x.pl\r\nEMAIL:d@x.pl\r\nTEL;TYPE=CELL:+48600\r\nTEL;TYPE=WORK:+4822\r\nTEL;TYPE=X-WEIRD:999\r\nADR;TYPE=HOME:;;Polna 1;Warszawa;;00-001;PL\r\nBDAY:1985-05-12\r\nX-SOCIAL:keep\r\nEND:VCARD\r\n";
        let app = to_eas(
            v,
            &Options::default(),
            141,
            chrono_tz::Europe::Warsaw,
            100000,
        )
        .unwrap();
        assert_eq!(
            app.child_text("Contacts:MobilePhoneNumber").unwrap(),
            "+48600"
        );
        assert_eq!(
            app.child_text("Contacts:BusinessPhoneNumber").unwrap(),
            "+4822"
        );
        assert_eq!(app.child_text("Contacts:HomeCity").unwrap(), "Warszawa");
        assert_eq!(
            app.child_text("Contacts:Birthday").unwrap(),
            "1985-05-11T22:00:00.000Z"
        );
        assert_eq!(app.child_text("Contacts:Email3Address").unwrap(), "c@x.pl");
        let back = from_eas(&app, Some(v), chrono_tz::Europe::Warsaw).unwrap();
        assert!(back.contains("d@x.pl"), "4th email kept");
        assert!(back.contains("X-WEIRD"), "unmapped phone kept");
        assert!(back.contains("X-SOCIAL:keep"));
        assert!(back.contains("BDAY:1985-05-12"));
        assert!(back.contains("UID:c1"));
        assert!(back.starts_with("BEGIN:VCARD\r\nVERSION:3.0"));
    }
}
