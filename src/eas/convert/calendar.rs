//! iCalendar VEVENT <-> EAS Calendar.

use chrono::{DateTime, Datelike, NaiveDate, TimeZone, Utc, Weekday};
use chrono_tz::Tz;

use super::{categories, categories_element, incoming_body, pim_body, Options};
use crate::backend::ical::{self, Component, Property};
use crate::backend::tz::{self, IcalTime};
use crate::wbxml::Element;

const DOW: [&str; 7] = ["SU", "MO", "TU", "WE", "TH", "FR", "SA"];

pub struct CalContext<'a> {
    pub ver: u32,
    pub opts: &'a Options,
    pub default_tz: Tz,
    pub user_email: &'a str,
}

fn mail_of(p: &Property) -> String {
    let v = p.value.trim();
    let v = v
        .strip_prefix("mailto:")
        .or_else(|| v.strip_prefix("MAILTO:"))
        .or_else(|| v.strip_prefix("Mailto:"))
        .unwrap_or(v);
    v.to_string()
}

fn duration_minutes(s: &str) -> Option<i64> {
    // -PT15M, PT1H, -P1D, -PT1H30M, P1W
    let neg = s.starts_with('-');
    let s = s.trim_start_matches(['-', '+']).strip_prefix('P')?;
    let mut total = 0i64;
    let mut num = String::new();
    let mut in_time = false;
    for c in s.chars() {
        let factor = match c {
            'T' => {
                in_time = true;
                continue;
            }
            '0'..='9' => {
                num.push(c);
                continue;
            }
            'W' => 7 * 1440,
            'D' => 1440,
            'H' if in_time => 60,
            'M' if in_time => 1,
            'S' if in_time => 0,
            _ => return None,
        };
        total = total.checked_add(num.parse::<i64>().ok()?.checked_mul(factor)?)?;
        num.clear();
    }
    // chrono panics on out-of-range durations; nothing sensible is longer than a century
    if total > MAX_DURATION_MINUTES {
        return None;
    }
    Some(if neg { -total } else { total })
}

const MAX_DURATION_MINUTES: i64 = 100 * 366 * 1440;

pub fn reminder_minutes(ev: &Component) -> Option<i64> {
    let alarm = ev.child("VALARM")?;
    let trig = alarm.prop("TRIGGER")?;
    if trig
        .param("VALUE")
        .map(|v| v.eq_ignore_ascii_case("DATE-TIME"))
        .unwrap_or(false)
    {
        return Some(15);
    }
    let m = duration_minutes(trig.value.trim())?;
    Some((-m).max(0))
}

fn busy_status(ev: &Component) -> u8 {
    if let Some(b) = ev.text("X-MICROSOFT-CDO-BUSYSTATUS") {
        return match b.to_ascii_uppercase().as_str() {
            "FREE" => 0,
            "TENTATIVE" => 1,
            "OOF" => 3,
            _ => 2,
        };
    }
    if ev
        .text("TRANSP")
        .map(|t| t.eq_ignore_ascii_case("TRANSPARENT"))
        .unwrap_or(false)
    {
        return 0;
    }
    if ev
        .text("STATUS")
        .map(|t| t.eq_ignore_ascii_case("TENTATIVE"))
        .unwrap_or(false)
    {
        return 1;
    }
    2
}

fn sensitivity(ev: &Component) -> &'static str {
    match ev
        .text("CLASS")
        .unwrap_or_default()
        .to_ascii_uppercase()
        .as_str()
    {
        "PRIVATE" => "2",
        "CONFIDENTIAL" => "3",
        _ => "0",
    }
}

fn partstat_to_eas(p: &str) -> &'static str {
    match p.to_ascii_uppercase().as_str() {
        "ACCEPTED" => "3",
        "TENTATIVE" => "2",
        "DECLINED" => "4",
        "NEEDS-ACTION" => "5",
        _ => "0",
    }
}

fn eas_to_partstat(s: &str) -> &'static str {
    match s {
        "3" => "ACCEPTED",
        "2" => "TENTATIVE",
        "4" => "DECLINED",
        _ => "NEEDS-ACTION",
    }
}

fn end_of(ev: &Component, start: &IcalTime, dtz: Tz) -> DateTime<Utc> {
    if let Some(e) = ev.prop("DTEND").and_then(|p| tz::parse_ical_time(p, dtz)) {
        return e.utc;
    }
    if let Some(d) = ev.text("DURATION").and_then(|d| duration_minutes(&d)) {
        return start.utc + chrono::Duration::minutes(d);
    }
    if start.all_day {
        start.utc + chrono::Duration::days(1)
    } else {
        start.utc
    }
}

pub fn masters_and_overrides(cal: &Component, comp: &str) -> (Option<Component>, Vec<Component>) {
    let mut master = None;
    let mut ovr = Vec::new();
    for c in cal.children_named(comp) {
        if c.prop("RECURRENCE-ID").is_some() {
            ovr.push(c.clone());
        } else if master.is_none() {
            master = Some(c.clone());
        }
    }
    if master.is_none() && !ovr.is_empty() {
        master = Some(ovr.remove(0));
    }
    (master, ovr)
}

// ------------------------------------------------------------------ RRULE -> EAS

pub fn rrule_to_eas(
    rrule: &str,
    start: &DateTime<Utc>,
    tzone: &Tz,
    ns: &str,
    all_day: bool,
) -> Option<Element> {
    let mut parts = std::collections::HashMap::new();
    for kv in rrule.split(';') {
        if let Some((k, v)) = kv.split_once('=') {
            parts.insert(k.trim().to_ascii_uppercase(), v.trim().to_string());
        }
    }
    let freq = parts.get("FREQ")?.to_ascii_uppercase();
    let local = start.with_timezone(tzone);
    let interval: u32 = parts
        .get("INTERVAL")
        .and_then(|v| v.parse().ok())
        .unwrap_or(1);
    let mut rec = Element::new(&format!("{ns}:Recurrence"));
    let byday: Vec<(i32, u32)> = parts
        .get("BYDAY")
        .map(|v| {
            v.split(',')
                .filter_map(|d| {
                    let d = d.trim();
                    if d.len() < 2 || !d.is_ascii() {
                        return None;
                    }
                    let (n, wd) = d.split_at(d.len() - 2);
                    let idx = DOW.iter().position(|x| x.eq_ignore_ascii_case(wd))? as u32;
                    Some((n.parse::<i32>().unwrap_or(0), idx))
                })
                .collect()
        })
        .unwrap_or_default();
    let setpos: Option<i32> = parts
        .get("BYSETPOS")
        .and_then(|v| v.split(',').next()?.parse().ok());
    let mask = |days: &[(i32, u32)]| days.iter().fold(0u32, |m, (_, d)| m | (1 << d));
    let wom = |n: i32| if !(0..5).contains(&n) { 5 } else { n as u32 };
    let start_dow = local.weekday().num_days_from_sunday();
    let (typ, extra): (u32, Vec<(&str, String)>) = match freq.as_str() {
        "DAILY" => {
            if !byday.is_empty() {
                (1, vec![("DayOfWeek", mask(&byday).to_string())])
            } else {
                (0, vec![])
            }
        }
        "WEEKLY" => {
            let m = if byday.is_empty() {
                1 << start_dow
            } else {
                mask(&byday)
            };
            (1, vec![("DayOfWeek", m.to_string())])
        }
        "MONTHLY" => {
            let nth = byday
                .iter()
                .find(|(n, _)| *n != 0)
                .map(|(n, _)| *n)
                .or(setpos);
            if let (Some(n), false) = (nth, byday.is_empty()) {
                (
                    3,
                    vec![
                        ("DayOfWeek", mask(&byday).to_string()),
                        ("WeekOfMonth", wom(n).to_string()),
                    ],
                )
            } else {
                let d = parts
                    .get("BYMONTHDAY")
                    .and_then(|v| v.split(',').next()?.parse::<i32>().ok())
                    .map(|d| if d < 0 { 31 } else { d as u32 })
                    .unwrap_or(local.day());
                (2, vec![("DayOfMonth", d.to_string())])
            }
        }
        "YEARLY" => {
            let month = parts
                .get("BYMONTH")
                .and_then(|v| v.split(',').next()?.parse::<u32>().ok())
                .unwrap_or(local.month());
            let nth = byday
                .iter()
                .find(|(n, _)| *n != 0)
                .map(|(n, _)| *n)
                .or(setpos);
            if let (Some(n), false) = (nth, byday.is_empty()) {
                (
                    6,
                    vec![
                        ("DayOfWeek", mask(&byday).to_string()),
                        ("WeekOfMonth", wom(n).to_string()),
                        ("MonthOfYear", month.to_string()),
                    ],
                )
            } else {
                let d = parts
                    .get("BYMONTHDAY")
                    .and_then(|v| v.split(',').next()?.parse::<u32>().ok())
                    .unwrap_or(local.day());
                (
                    5,
                    vec![
                        ("DayOfMonth", d.to_string()),
                        ("MonthOfYear", month.to_string()),
                    ],
                )
            }
        }
        _ => return None,
    };
    rec.push_text(&format!("{ns}:Type"), typ.to_string());
    if let Some(u) = parts.get("UNTIL") {
        let until = if u.len() == 8 {
            NaiveDate::parse_from_str(u, "%Y%m%d").ok().and_then(|d| {
                let t = if all_day {
                    d.and_hms_opt(0, 0, 0)
                } else {
                    d.and_hms_opt(23, 59, 59)
                }?;
                tzone
                    .from_local_datetime(&t)
                    .earliest()
                    .map(|x| x.with_timezone(&Utc))
            })
        } else {
            tz::parse_eas_date(u).or_else(|| {
                chrono::NaiveDateTime::parse_from_str(u, "%Y%m%dT%H%M%S")
                    .ok()
                    .and_then(|n| {
                        tzone
                            .from_local_datetime(&n)
                            .earliest()
                            .map(|x| x.with_timezone(&Utc))
                    })
            })
        };
        if let Some(u) = until {
            rec.push_text(&format!("{ns}:Until"), tz::fmt_compact(&u));
        }
    }
    if let Some(c) = parts.get("COUNT") {
        rec.push_text(&format!("{ns}:Occurrences"), c.clone());
    }
    rec.push_text(&format!("{ns}:Interval"), interval.to_string());
    for (k, v) in extra {
        rec.push_text(&format!("{ns}:{k}"), v);
    }
    Some(rec)
}

// ------------------------------------------------------------------ EAS -> RRULE

pub fn eas_to_rrule(rec: &Element, ns: &str, all_day: bool, tzone: &Tz) -> Option<String> {
    let g = |n: &str| rec.child_u32(&format!("{ns}:{n}"));
    let typ = g("Type")?;
    let interval = g("Interval").unwrap_or(1).max(1);
    let dow_mask = g("DayOfWeek").unwrap_or(0);
    let days: Vec<&str> = (0..7)
        .filter(|i| dow_mask & (1 << i) != 0)
        .map(|i| DOW[i])
        .collect();
    let week = g("WeekOfMonth").unwrap_or(1);
    let n = if week >= 5 { -1 } else { week as i32 };
    let mut r = match typ {
        0 => {
            if days.is_empty() {
                "FREQ=DAILY".to_string()
            } else {
                format!("FREQ=WEEKLY;BYDAY={}", days.join(","))
            }
        }
        1 => {
            if days.is_empty() {
                "FREQ=WEEKLY".to_string()
            } else {
                format!("FREQ=WEEKLY;BYDAY={}", days.join(","))
            }
        }
        2 => format!("FREQ=MONTHLY;BYMONTHDAY={}", g("DayOfMonth").unwrap_or(1)),
        3 => {
            if days.len() == 1 {
                format!("FREQ=MONTHLY;BYDAY={n}{}", days[0])
            } else {
                format!("FREQ=MONTHLY;BYDAY={};BYSETPOS={n}", days.join(","))
            }
        }
        5 => format!(
            "FREQ=YEARLY;BYMONTH={};BYMONTHDAY={}",
            g("MonthOfYear").unwrap_or(1),
            g("DayOfMonth").unwrap_or(1)
        ),
        6 => {
            let m = g("MonthOfYear").unwrap_or(1);
            if days.len() == 1 {
                format!("FREQ=YEARLY;BYMONTH={m};BYDAY={n}{}", days[0])
            } else {
                format!(
                    "FREQ=YEARLY;BYMONTH={m};BYDAY={};BYSETPOS={n}",
                    days.join(",")
                )
            }
        }
        _ => return None,
    };
    if interval > 1 {
        r.push_str(&format!(";INTERVAL={interval}"));
    }
    if let Some(u) = rec
        .child_text(&format!("{ns}:Until"))
        .and_then(|u| tz::parse_eas_date(&u))
    {
        if all_day {
            r.push_str(&format!(
                ";UNTIL={}",
                u.with_timezone(tzone).format("%Y%m%d")
            ));
        } else {
            r.push_str(&format!(";UNTIL={}", tz::fmt_compact(&u)));
        }
    } else if let Some(c) = g("Occurrences") {
        r.push_str(&format!(";COUNT={c}"));
    }
    Some(r)
}

// ------------------------------------------------------------------ iCal -> EAS

pub fn to_eas(ics: &str, ctx: &CalContext) -> Option<Element> {
    let cals = ical::parse(ics);
    let cal = cals.iter().find(|c| c.name == "VCALENDAR")?;
    let (master, overrides) = masters_and_overrides(cal, "VEVENT");
    let ev = master?;
    let dtz = ctx.default_tz;
    let start = ev
        .prop("DTSTART")
        .and_then(|p| tz::parse_ical_time(p, dtz))?;
    let end = end_of(&ev, &start, dtz);
    let tzone = start.tz.unwrap_or(dtz);
    let mut app = Element::new("AirSync:ApplicationData");
    app.push_text("Calendar:TimeZone", tz::blob_for(&tzone, start.utc.year()));
    app.push_text(
        "Calendar:AllDayEvent",
        if start.all_day { "1" } else { "0" },
    );
    let desc = ev.text("DESCRIPTION").unwrap_or_default();
    if ctx.ver >= 120 {
        if let Some(b) = pim_body(&desc, ctx.opts, ctx.ver) {
            app.push(b);
        }
    } else if !desc.is_empty() {
        app.push_text("Calendar:Body", desc.clone());
    }
    app.push_text("Calendar:BusyStatus", busy_status(&ev).to_string());
    let organizer = ev.prop("ORGANIZER");
    let org_mail = organizer.map(mail_of).unwrap_or_default();
    if let Some(o) = organizer {
        app.push_opt(
            "Calendar:OrganizerName",
            o.param("CN").map(|s| s.to_string()),
        );
        app.push_text("Calendar:OrganizerEmail", org_mail.clone());
    }
    let stamp = ev
        .prop("DTSTAMP")
        .and_then(|p| tz::parse_ical_time(p, dtz))
        .map(|t| t.utc)
        .unwrap_or_else(Utc::now);
    app.push_text("Calendar:DtStamp", tz::fmt_compact(&stamp));
    app.push_text("Calendar:EndTime", tz::fmt_compact(&end));
    app.push_opt("Calendar:Location", ev.text("LOCATION"));
    if let Some(r) = reminder_minutes(&ev) {
        app.push_text("Calendar:Reminder", r.to_string());
    }
    app.push_text("Calendar:Sensitivity", sensitivity(&ev));
    app.push_text("Calendar:Subject", ev.text("SUMMARY").unwrap_or_default());
    app.push_text("Calendar:StartTime", tz::fmt_compact(&start.utc));
    if let Some(uid) = ev.text("UID") {
        if uid.len() <= 300 {
            app.push_text("Calendar:UID", uid);
        }
    }
    let attendees: Vec<&Property> = ev.props_named("ATTENDEE").collect();
    let is_org = org_mail.eq_ignore_ascii_case(ctx.user_email) || org_mail.is_empty();
    let meeting_status = if attendees.is_empty() {
        0
    } else if is_org {
        1
    } else {
        3
    };
    let cancelled = ev
        .text("STATUS")
        .map(|s| s.eq_ignore_ascii_case("CANCELLED"))
        .unwrap_or(false);
    let ms = if cancelled && meeting_status != 0 {
        meeting_status + 4
    } else {
        meeting_status
    };
    app.push_text("Calendar:MeetingStatus", ms.to_string());
    if !attendees.is_empty() {
        let mut list = Element::new("Calendar:Attendees");
        for a in &attendees {
            let mail = mail_of(a);
            if mail.is_empty() {
                continue;
            }
            let mut e = Element::new("Calendar:Attendee").with_text("Calendar:Email", mail.clone());
            e.push_text(
                "Calendar:Name",
                a.param("CN")
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| mail.clone()),
            );
            if ctx.ver >= 120 {
                e.push_text(
                    "Calendar:AttendeeStatus",
                    partstat_to_eas(a.param("PARTSTAT").unwrap_or("")),
                );
                let typ = match (
                    a.param("CUTYPE")
                        .unwrap_or("")
                        .to_ascii_uppercase()
                        .as_str(),
                    a.param("ROLE").unwrap_or("").to_ascii_uppercase().as_str(),
                ) {
                    ("RESOURCE", _) | ("ROOM", _) => "3",
                    (_, "OPT-PARTICIPANT") | (_, "NON-PARTICIPANT") => "2",
                    _ => "1",
                };
                e.push_text("Calendar:AttendeeType", typ);
            }
            list.push(e);
        }
        app.push(list);
    }
    let cats: Vec<String> = ev
        .props_named("CATEGORIES")
        .flat_map(|p| ical::split_list(&p.value))
        .collect();
    if let Some(c) = categories_element("Calendar", &cats) {
        app.push(c);
    }
    if let Some(rr) = ev.prop("RRULE") {
        if let Some(rec) = rrule_to_eas(&rr.value, &start.utc, &tzone, "Calendar", start.all_day) {
            app.push(rec);
        }
        // exceptions
        let mut exs = Element::new("Calendar:Exceptions");
        for ex in ev.props_named("EXDATE") {
            let mut p = ex.clone();
            for v in ex.value.split(',').take(10_000) {
                p.value = v.to_string();
                if let Some(t) = tz::parse_ical_time(&p, tzone) {
                    let t = if t.all_day {
                        start_on_date(&start, t.date.unwrap(), &tzone)
                    } else {
                        t.utc
                    };
                    exs.push(
                        Element::new("Calendar:Exception")
                            .with_text("Calendar:Deleted", "1")
                            .with_text("Calendar:ExceptionStartTime", tz::fmt_compact(&t)),
                    );
                }
            }
        }
        for o in &overrides {
            let Some(rid) = o
                .prop("RECURRENCE-ID")
                .and_then(|p| tz::parse_ical_time(p, tzone))
            else {
                continue;
            };
            let rid_t = if rid.all_day {
                start_on_date(&start, rid.date.unwrap(), &tzone)
            } else {
                rid.utc
            };
            let mut e = Element::new("Calendar:Exception");
            let ostart = o.prop("DTSTART").and_then(|p| tz::parse_ical_time(p, dtz));
            if o.text("STATUS")
                .map(|s| s.eq_ignore_ascii_case("CANCELLED"))
                .unwrap_or(false)
            {
                e.push_text("Calendar:Deleted", "1");
                e.push_text("Calendar:ExceptionStartTime", tz::fmt_compact(&rid_t));
                exs.push(e);
                continue;
            }
            e.push_text("Calendar:ExceptionStartTime", tz::fmt_compact(&rid_t));
            e.push_opt("Calendar:Subject", o.text("SUMMARY"));
            if let Some(os) = &ostart {
                e.push_text("Calendar:StartTime", tz::fmt_compact(&os.utc));
                e.push_text("Calendar:EndTime", tz::fmt_compact(&end_of(o, os, dtz)));
                e.push_text("Calendar:AllDayEvent", if os.all_day { "1" } else { "0" });
            }
            e.push_opt("Calendar:Location", o.text("LOCATION"));
            if ctx.ver >= 120 {
                if let Some(d) = o.text("DESCRIPTION") {
                    if let Some(b) = pim_body(&d, ctx.opts, ctx.ver) {
                        e.push(b);
                    }
                }
            }
            e.push_text("Calendar:BusyStatus", busy_status(o).to_string());
            if let Some(r) = reminder_minutes(o) {
                e.push_text("Calendar:Reminder", r.to_string());
            }
            exs.push(e);
        }
        if !exs.children.is_empty() {
            app.push(exs);
        }
    }
    if ctx.ver >= 140 {
        if meeting_status == 3 {
            app.push_text("Calendar:ResponseRequested", "1");
            let me = attendees
                .iter()
                .find(|a| mail_of(a).eq_ignore_ascii_case(ctx.user_email));
            let rt = me
                .and_then(|a| a.param("PARTSTAT"))
                .map(|p| match partstat_to_eas(p) {
                    "3" => "3",
                    "2" => "2",
                    "4" => "4",
                    _ => "5",
                })
                .unwrap_or("5");
            app.push_text("Calendar:ResponseType", rt);
        } else if meeting_status == 1 {
            app.push_text("Calendar:ResponseType", "1");
        }
    }
    if ctx.ver >= 120 {
        app.push_text("AirSyncBase:NativeBodyType", "1");
    }
    Some(app)
}

fn start_on_date(start: &IcalTime, d: NaiveDate, tzone: &Tz) -> DateTime<Utc> {
    let local = start.utc.with_timezone(tzone);
    let t = d.and_time(local.time());
    tzone
        .from_local_datetime(&t)
        .earliest()
        .map(|x| x.with_timezone(&Utc))
        .unwrap_or(start.utc)
}

// ------------------------------------------------------------------ EAS -> iCal

const MANAGED: &[&str] = &[
    "DTSTART",
    "DTEND",
    "DURATION",
    "SUMMARY",
    "LOCATION",
    "DESCRIPTION",
    "CLASS",
    "TRANSP",
    "X-MICROSOFT-CDO-BUSYSTATUS",
    "ATTENDEE",
    "ORGANIZER",
    "CATEGORIES",
    "RRULE",
    "EXDATE",
    "RDATE",
    "DTSTAMP",
    "LAST-MODIFIED",
    "SEQUENCE",
    "UID",
];

fn ensure_vtimezone(cal: &mut Component, tzone: &Tz) {
    let exists = cal
        .children_named("VTIMEZONE")
        .any(|c| c.text("TZID").map(|t| t == tzone.name()).unwrap_or(false));
    if !exists {
        cal.children.insert(0, tz::vtimezone(tzone));
    }
}

fn time_props(
    cal: &mut Component,
    ev: &mut Component,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    all_day: bool,
    tzone: &Tz,
    use_tz: bool,
) {
    ev.remove("DTSTART");
    ev.remove("DTEND");
    ev.remove("DURATION");
    if all_day {
        let sd = start.with_timezone(tzone).date_naive();
        let mut ed = end.with_timezone(tzone).date_naive();
        if ed <= sd {
            ed = sd.succ_opt().unwrap_or(sd);
        }
        ev.add(tz::ical_date("DTSTART", sd));
        ev.add(tz::ical_date("DTEND", ed));
    } else if use_tz && tzone.name() != "UTC" {
        ensure_vtimezone(cal, tzone);
        ev.add(tz::ical_local("DTSTART", &start, tzone));
        ev.add(tz::ical_local("DTEND", &end, tzone));
    } else {
        ev.add(tz::ical_utc("DTSTART", &start));
        ev.add(tz::ical_utc("DTEND", &end));
    }
}

fn set_alarm(ev: &mut Component, minutes: Option<u32>, summary: &str) {
    ev.children.retain(|c| c.name != "VALARM");
    if let Some(m) = minutes {
        let mut a = Component::new("VALARM");
        a.add(Property::new("ACTION", "DISPLAY"));
        a.add(Property::text(
            "DESCRIPTION",
            if summary.is_empty() {
                "Reminder"
            } else {
                summary
            },
        ));
        a.add(Property::new("TRIGGER", format!("-PT{m}M")));
        ev.children.push(a);
    }
}

fn apply_common(ev: &mut Component, app: &Element, ns: &str) {
    let get = |n: &str| app.child_text(&format!("{ns}:{n}"));
    ev.remove("SUMMARY");
    if let Some(s) = get("Subject").filter(|s| !s.is_empty()) {
        ev.add(Property::text("SUMMARY", &s));
    }
    ev.remove("LOCATION");
    let loc = get("Location").or_else(|| {
        app.child("AirSyncBase:Location")
            .and_then(|l| l.child_text("AirSyncBase:DisplayName"))
    });
    if let Some(l) = loc.filter(|s| !s.is_empty()) {
        ev.add(Property::text("LOCATION", &l));
    }
    if app.has("AirSyncBase:Body") || app.has(&format!("{ns}:Body")) {
        ev.remove("DESCRIPTION");
        if let Some(b) = incoming_body(app, ns).filter(|s| !s.trim().is_empty()) {
            ev.add(Property::text("DESCRIPTION", &b));
        }
    }
    if let Some(s) = get("Sensitivity") {
        ev.remove("CLASS");
        ev.add(Property::new(
            "CLASS",
            match s.as_str() {
                "2" => "PRIVATE",
                "3" => "CONFIDENTIAL",
                _ => "PUBLIC",
            },
        ));
    }
    if let Some(b) = get("BusyStatus") {
        ev.remove("TRANSP");
        ev.remove("X-MICROSOFT-CDO-BUSYSTATUS");
        let (transp, cdo) = match b.as_str() {
            "0" => ("TRANSPARENT", "FREE"),
            "1" => ("OPAQUE", "TENTATIVE"),
            "3" => ("OPAQUE", "OOF"),
            "4" => ("OPAQUE", "WORKINGELSEWHERE"),
            _ => ("OPAQUE", "BUSY"),
        };
        ev.add(Property::new("TRANSP", transp));
        ev.add(Property::new("X-MICROSOFT-CDO-BUSYSTATUS", cdo));
    }
}

/// Build/merge an iCalendar object from EAS ApplicationData.
pub fn from_eas(
    app: &Element,
    existing: Option<&str>,
    default_tz: Tz,
    user_email: &str,
    user_name: &str,
) -> Option<String> {
    let mut cal = existing
        .and_then(|e| ical::parse(e).into_iter().find(|c| c.name == "VCALENDAR"))
        .unwrap_or_else(|| {
            let mut c = Component::new("VCALENDAR");
            c.add(Property::new("VERSION", "2.0"));
            c.add(Property::new("PRODID", "-//ActivePush//ActiveSync//EN"));
            c.add(Property::new("CALSCALE", "GREGORIAN"));
            c
        });
    let (old_master, _old_ovr) = masters_and_overrides(&cal, "VEVENT");
    let mut ev = old_master
        .clone()
        .unwrap_or_else(|| Component::new("VEVENT"));
    let tzone = app
        .child_text("Calendar:TimeZone")
        .map(|b| tz::tz_from_blob(&b, default_tz))
        .unwrap_or(default_tz);
    let all_day = app.child_u32("Calendar:AllDayEvent").unwrap_or(0) == 1;
    let start = app
        .child_text("Calendar:StartTime")
        .and_then(|s| tz::parse_eas_date(&s))
        .or_else(|| {
            old_master
                .as_ref()
                .and_then(|m| m.prop("DTSTART"))
                .and_then(|p| tz::parse_ical_time(p, default_tz))
                .map(|t| t.utc)
        })?;
    let end = app
        .child_text("Calendar:EndTime")
        .and_then(|s| tz::parse_eas_date(&s))
        .unwrap_or(start + chrono::Duration::hours(1));
    let recurring = app.has("Calendar:Recurrence");

    // keep unmanaged properties of the old master
    ev.props
        .retain(|p| !MANAGED.iter().any(|m| p.name.eq_ignore_ascii_case(m)));
    let uid = old_master
        .as_ref()
        .and_then(|m| m.text("UID"))
        .or_else(|| app.child_text("Calendar:UID").filter(|u| !u.is_empty()))
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let seq = old_master
        .as_ref()
        .map(|m| {
            m.text("SEQUENCE")
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or(0)
                + 1
        })
        .unwrap_or(0);
    ev.props.insert(0, Property::text("UID", &uid));
    ev.add(tz::ical_utc("DTSTAMP", &Utc::now()));
    ev.add(tz::ical_utc("LAST-MODIFIED", &Utc::now()));
    ev.add(Property::new("SEQUENCE", seq.to_string()));
    time_props(
        &mut cal,
        &mut ev,
        start,
        end,
        all_day,
        &tzone,
        recurring || existing.map(|e| e.contains("TZID")).unwrap_or(false),
    );
    apply_common(&mut ev, app, "Calendar");
    let summary = ev.text("SUMMARY").unwrap_or_default();
    set_alarm(&mut ev, app.child_u32("Calendar:Reminder"), &summary);
    if let Some(cats) = categories(app, "Calendar") {
        if !cats.is_empty() {
            ev.add(Property::new(
                "CATEGORIES",
                cats.iter()
                    .map(|c| ical::escape_text(c))
                    .collect::<Vec<_>>()
                    .join(","),
            ));
        }
    } else if let Some(m) = &old_master {
        for c in m.props_named("CATEGORIES") {
            ev.add(c.clone());
        }
    }

    // attendees / organizer
    let old_att: Vec<Property> = old_master
        .as_ref()
        .map(|m| m.props_named("ATTENDEE").cloned().collect())
        .unwrap_or_default();
    let old_org = old_master
        .as_ref()
        .and_then(|m| m.prop("ORGANIZER").cloned());
    if let Some(list) = app.child("Calendar:Attendees") {
        let mut any = false;
        for a in list.children_named("Calendar:Attendee") {
            let Some(mail) = a.child_text("Calendar:Email").filter(|m| m.contains('@')) else {
                continue;
            };
            any = true;
            let name = a.child_text("Calendar:Name").unwrap_or_default();
            let prev = old_att
                .iter()
                .find(|p| mail_of(p).eq_ignore_ascii_case(&mail));
            let partstat = a
                .child_text("Calendar:AttendeeStatus")
                .filter(|s| s != "0")
                .map(|s| eas_to_partstat(&s).to_string())
                .or_else(|| {
                    prev.and_then(|p| p.param("PARTSTAT"))
                        .map(|s| s.to_string())
                })
                .unwrap_or_else(|| "NEEDS-ACTION".into());
            let role = match a.child_text("Calendar:AttendeeType").as_deref() {
                Some("2") => "OPT-PARTICIPANT",
                _ => "REQ-PARTICIPANT",
            };
            let mut p = Property::new("ATTENDEE", format!("mailto:{mail}"));
            if !name.is_empty() && name != mail {
                p = p.with_param("CN", &name);
            }
            p = p.with_param("PARTSTAT", &partstat).with_param("ROLE", role);
            if a.child_text("Calendar:AttendeeType").as_deref() == Some("3") {
                p = p.with_param("CUTYPE", "RESOURCE");
            }
            if partstat == "NEEDS-ACTION" {
                p = p.with_param("RSVP", "TRUE");
            }
            ev.add(p);
        }
        if any {
            let org = old_org.clone().unwrap_or_else(|| {
                let mail = app
                    .child_text("Calendar:OrganizerEmail")
                    .unwrap_or_else(|| user_email.to_string());
                let name = app
                    .child_text("Calendar:OrganizerName")
                    .unwrap_or_else(|| user_name.to_string());
                let mut p = Property::new("ORGANIZER", format!("mailto:{mail}"));
                if !name.is_empty() {
                    p = p.with_param("CN", &name);
                }
                p
            });
            ev.add(org);
        }
    } else {
        for a in old_att {
            ev.add(a);
        }
        if let Some(o) = old_org {
            ev.add(o);
        }
    }

    // recurrence + exceptions
    let mut overrides: Vec<Component> = Vec::new();
    if let Some(rec) = app.child("Calendar:Recurrence") {
        if let Some(rr) = eas_to_rrule(rec, "Calendar", all_day, &tzone) {
            ev.add(Property::new("RRULE", rr));
        }
        if let Some(exs) = app.child("Calendar:Exceptions") {
            for ex in exs.children_named("Calendar:Exception") {
                let Some(orig) = ex
                    .child_text("Calendar:ExceptionStartTime")
                    .and_then(|s| tz::parse_eas_date(&s))
                else {
                    continue;
                };
                let rid = if all_day {
                    tz::ical_date("RECURRENCE-ID", orig.with_timezone(&tzone).date_naive())
                } else if tzone.name() != "UTC" {
                    tz::ical_local("RECURRENCE-ID", &orig, &tzone)
                } else {
                    tz::ical_utc("RECURRENCE-ID", &orig)
                };
                if ex.child_u32("Calendar:Deleted").unwrap_or(0) == 1 {
                    let mut p = rid.clone();
                    p.name = "EXDATE".into();
                    ev.add(p);
                    continue;
                }
                let mut o = Component::new("VEVENT");
                o.add(Property::text("UID", &uid));
                o.add(rid);
                o.add(tz::ical_utc("DTSTAMP", &Utc::now()));
                let os = ex
                    .child_text("Calendar:StartTime")
                    .and_then(|s| tz::parse_eas_date(&s))
                    .unwrap_or(orig);
                let oe = ex
                    .child_text("Calendar:EndTime")
                    .and_then(|s| tz::parse_eas_date(&s))
                    .unwrap_or(os + (end - start));
                let oad = ex
                    .child_u32("Calendar:AllDayEvent")
                    .map(|v| v == 1)
                    .unwrap_or(all_day);
                time_props(&mut cal, &mut o, os, oe, oad, &tzone, true);
                // inherit subject/location when not overridden
                let mut merged = ex.clone();
                if !merged.has("Calendar:Subject") {
                    if let Some(s) = app.child("Calendar:Subject") {
                        merged.push(s.clone());
                    }
                }
                if !merged.has("Calendar:Location") {
                    if let Some(s) = app.child("Calendar:Location") {
                        merged.push(s.clone());
                    }
                }
                apply_common(&mut o, &merged, "Calendar");
                let s = o.text("SUMMARY").unwrap_or_default();
                set_alarm(
                    &mut o,
                    ex.child_u32("Calendar:Reminder")
                        .or(app.child_u32("Calendar:Reminder")),
                    &s,
                );
                overrides.push(o);
            }
        }
    }

    cal.children.retain(|c| c.name != "VEVENT");
    cal.children.push(ev);
    cal.children.extend(overrides);
    Some(cal.serialize())
}

/// Update the PARTSTAT of `user_email` (MeetingResponse) and return the new iCalendar.
pub fn set_partstat(ics: &str, user_email: &str, partstat: &str) -> Option<String> {
    let mut cals = ical::parse(ics);
    let cal = cals.iter_mut().find(|c| c.name == "VCALENDAR")?;
    cal.remove("METHOD");
    for ev in cal.children.iter_mut().filter(|c| c.name == "VEVENT") {
        let mut found = false;
        for p in ev.props.iter_mut().filter(|p| p.name == "ATTENDEE") {
            if mail_of(p).eq_ignore_ascii_case(user_email) {
                p.params.retain(|(k, _)| k != "PARTSTAT" && k != "RSVP");
                p.params.push(("PARTSTAT".into(), partstat.into()));
                found = true;
            }
        }
        if !found {
            ev.add(
                Property::new("ATTENDEE", format!("mailto:{user_email}"))
                    .with_param("PARTSTAT", partstat),
            );
        }
    }
    Some(cal.serialize())
}

/// Build an iMIP REPLY for the organizer.
pub fn imip_reply(
    ics: &str,
    user_email: &str,
    user_name: &str,
    partstat: &str,
) -> Option<(String, String, String)> {
    let cals = ical::parse(ics);
    let cal = cals.iter().find(|c| c.name == "VCALENDAR")?;
    let (master, _) = masters_and_overrides(cal, "VEVENT");
    let ev = master?;
    let org = ev.prop("ORGANIZER").map(mail_of)?;
    let mut out = Component::new("VCALENDAR");
    out.add(Property::new("VERSION", "2.0"));
    out.add(Property::new("PRODID", "-//ActivePush//ActiveSync//EN"));
    out.add(Property::new("METHOD", "REPLY"));
    for t in cal.children_named("VTIMEZONE") {
        out.children.push(t.clone());
    }
    let mut r = Component::new("VEVENT");
    for n in [
        "UID",
        "DTSTART",
        "DTEND",
        "DURATION",
        "SEQUENCE",
        "SUMMARY",
        "ORGANIZER",
        "RECURRENCE-ID",
    ] {
        for p in ev.props_named(n) {
            r.add(p.clone());
        }
    }
    r.add(tz::ical_utc("DTSTAMP", &Utc::now()));
    let mut a =
        Property::new("ATTENDEE", format!("mailto:{user_email}")).with_param("PARTSTAT", partstat);
    if !user_name.is_empty() {
        a = a.with_param("CN", user_name);
    }
    r.add(a);
    out.children.push(r);
    let summary = ev.text("SUMMARY").unwrap_or_default();
    Some((org, summary, out.serialize()))
}

pub fn weekday_from(i: u32) -> Weekday {
    match i {
        0 => Weekday::Sun,
        1 => Weekday::Mon,
        2 => Weekday::Tue,
        3 => Weekday::Wed,
        4 => Weekday::Thu,
        5 => Weekday::Fri,
        _ => Weekday::Sat,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx<'a>(o: &'a Options) -> CalContext<'a> {
        CalContext {
            ver: 141,
            opts: o,
            default_tz: chrono_tz::Europe::Warsaw,
            user_email: "jan@x.pl",
        }
    }

    #[test]
    fn roundtrip_recurring() {
        let ics = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:u1\r\nDTSTART;TZID=Europe/Warsaw:20261102T090000\r\nDTEND;TZID=Europe/Warsaw:20261102T100000\r\nSUMMARY:Daily\r\nRRULE:FREQ=WEEKLY;BYDAY=MO,WE;COUNT=10\r\nEXDATE;TZID=Europe/Warsaw:20261104T090000\r\nX-CUSTOM:keep\r\nBEGIN:VALARM\r\nACTION:DISPLAY\r\nTRIGGER:-PT10M\r\nEND:VALARM\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let o = Options::default();
        let app = to_eas(ics, &ctx(&o)).unwrap();
        assert_eq!(
            app.child_text("Calendar:StartTime").unwrap(),
            "20261102T080000Z"
        );
        assert_eq!(app.child_text("Calendar:Reminder").unwrap(), "10");
        let rec = app.child("Calendar:Recurrence").unwrap();
        assert_eq!(rec.child_text("Calendar:Type").unwrap(), "1");
        assert_eq!(
            rec.child_text("Calendar:DayOfWeek").unwrap(),
            (2 | 8).to_string()
        );
        assert_eq!(rec.child_text("Calendar:Occurrences").unwrap(), "10");
        let ex = app
            .path(&["Calendar:Exceptions", "Calendar:Exception"])
            .unwrap();
        assert_eq!(
            ex.child_text("Calendar:ExceptionStartTime").unwrap(),
            "20261104T080000Z"
        );

        let back = from_eas(
            &app,
            Some(ics),
            chrono_tz::Europe::Warsaw,
            "jan@x.pl",
            "Jan",
        )
        .unwrap();
        assert!(back.contains("X-CUSTOM:keep"));
        assert!(back.contains("RRULE:FREQ=WEEKLY;BYDAY=MO,WE;COUNT=10"));
        assert!(back.contains("DTSTART;TZID=Europe/Warsaw:20261102T090000"));
        assert!(back.contains("EXDATE;TZID=Europe/Warsaw:20261104T090000"));
        assert!(back.contains("TRIGGER:-PT10M"));
        assert!(back.contains("SEQUENCE:1"));
    }

    #[test]
    fn allday() {
        let mut app = Element::new("AirSync:ApplicationData");
        app.push_text(
            "Calendar:TimeZone",
            tz::blob_for(&chrono_tz::Europe::Warsaw, 2026),
        );
        app.push_text("Calendar:AllDayEvent", "1");
        app.push_text("Calendar:StartTime", "20261224T230000Z");
        app.push_text("Calendar:EndTime", "20261225T230000Z");
        app.push_text("Calendar:Subject", "Święta");
        let ics = from_eas(&app, None, chrono_tz::UTC, "jan@x.pl", "Jan").unwrap();
        assert!(ics.contains("DTSTART;VALUE=DATE:20261225"));
        assert!(ics.contains("DTEND;VALUE=DATE:20261226"));
    }

    #[test]
    fn hostile_values_do_not_panic() {
        for bad in [
            "DURATION:PT9223372036854775807M",
            "DURATION:P99999999999999999W",
            "DURATION:P1W2W3W99999999999999999999D",
            "RRULE:FREQ=WEEKLY;BYDAY=€",
            "RRULE:FREQ=MONTHLY;BYDAY=1ż",
            "BEGIN:VALARM\r\nTRIGGER:-PT9223372036854775807M\r\nEND:VALARM",
        ] {
            let ics = format!("BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:1\r\nDTSTART:20270101T100000Z\r\n{bad}\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n");
            let o = Options::default();
            assert!(to_eas(&ics, &ctx(&o)).is_some(), "{bad}");
        }
        assert_eq!(duration_minutes("-PT1H30M"), Some(-90));
        assert_eq!(duration_minutes("P1W"), Some(7 * 1440));
        assert_eq!(duration_minutes("PT30S"), Some(0));
    }

    #[test]
    fn monthly_nth() {
        let start = Utc.with_ymd_and_hms(2026, 11, 10, 9, 0, 0).unwrap();
        let e = rrule_to_eas(
            "FREQ=MONTHLY;BYDAY=-1FR",
            &start,
            &chrono_tz::UTC,
            "Calendar",
            false,
        )
        .unwrap();
        assert_eq!(e.child_text("Calendar:Type").unwrap(), "3");
        assert_eq!(e.child_text("Calendar:WeekOfMonth").unwrap(), "5");
        let r = eas_to_rrule(&e, "Calendar", false, &chrono_tz::UTC).unwrap();
        assert_eq!(r, "FREQ=MONTHLY;BYDAY=-1FR");
    }
}
