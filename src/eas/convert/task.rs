//! iCalendar VTODO <-> EAS Tasks.

use chrono::{DateTime, NaiveDateTime, TimeZone, Utc};
use chrono_tz::Tz;

use super::calendar::{eas_to_rrule, masters_and_overrides, rrule_to_eas};
use super::{categories, categories_element, incoming_body, pim_body, Options};
use crate::backend::ical::{self, Component, Property};
use crate::backend::tz;
use crate::wbxml::Element;

/// "Local" EAS task dates are local wall-clock times written with a Z suffix.
fn local_as_utc(d: &DateTime<Utc>, tzone: &Tz) -> String {
    tz::fmt_iso(&Utc.from_utc_datetime(&d.with_timezone(tzone).naive_local()))
}

fn utc_from_local_field(s: &str, tzone: &Tz) -> Option<DateTime<Utc>> {
    let fake = tz::parse_eas_date(s)?;
    let n: NaiveDateTime = fake.naive_utc();
    tzone
        .from_local_datetime(&n)
        .earliest()
        .map(|x| x.with_timezone(&Utc))
}

pub fn to_eas(ics: &str, opts: &Options, ver: u32, dtz: Tz) -> Option<Element> {
    let cals = ical::parse(ics);
    let cal = cals.iter().find(|c| c.name == "VCALENDAR")?;
    let (master, _) = masters_and_overrides(cal, "VTODO");
    let t = master?;
    let mut app = Element::new("AirSync:ApplicationData");
    let desc = t.text("DESCRIPTION").unwrap_or_default();
    if let Some(b) = pim_body(&desc, opts, ver) {
        app.push(b);
    } else if ver < 120 && !desc.is_empty() {
        app.push_text("Tasks:Body", desc.clone());
    }
    let cats: Vec<String> = t
        .props_named("CATEGORIES")
        .flat_map(|p| ical::split_list(&p.value))
        .collect();
    if let Some(c) = categories_element("Tasks", &cats) {
        app.push(c);
    }
    let completed = t
        .text("STATUS")
        .map(|s| s.eq_ignore_ascii_case("COMPLETED"))
        .unwrap_or(false)
        || t.prop("COMPLETED").is_some();
    app.push_text("Tasks:Complete", if completed { "1" } else { "0" });
    if completed {
        let c = t
            .prop("COMPLETED")
            .and_then(|p| tz::parse_ical_time(p, dtz))
            .map(|x| x.utc)
            .unwrap_or_else(Utc::now);
        app.push_text("Tasks:DateCompleted", tz::fmt_iso(&c));
    }
    let due = t.prop("DUE").and_then(|p| tz::parse_ical_time(p, dtz));
    if let Some(d) = &due {
        app.push_text("Tasks:DueDate", local_as_utc(&d.utc, &d.tz.unwrap_or(dtz)));
        app.push_text("Tasks:UtcDueDate", tz::fmt_iso(&d.utc));
    }
    let prio: u32 = t.text("PRIORITY").and_then(|p| p.parse().ok()).unwrap_or(0);
    let imp = match prio {
        1..=4 => 2,
        6..=9 => 0,
        _ => 1,
    };
    app.push_text("Tasks:Importance", imp.to_string());
    let start = t.prop("DTSTART").and_then(|p| tz::parse_ical_time(p, dtz));
    if let (Some(rr), Some(s)) = (t.prop("RRULE"), &start) {
        if let Some(mut rec) =
            rrule_to_eas(&rr.value, &s.utc, &s.tz.unwrap_or(dtz), "Tasks", s.all_day)
        {
            rec.push_text("Tasks:Start", local_as_utc(&s.utc, &s.tz.unwrap_or(dtz)));
            app.push(rec);
        }
    }
    // reminder
    let mut reminder: Option<DateTime<Utc>> = None;
    if let Some(a) = t.child("VALARM") {
        if let Some(tr) = a.prop("TRIGGER") {
            if tr
                .param("VALUE")
                .map(|v| v.eq_ignore_ascii_case("DATE-TIME"))
                .unwrap_or(false)
                || tr.value.ends_with('Z')
            {
                reminder = tz::parse_eas_date(&tr.value);
            } else if let Some(m) = super::calendar::reminder_minutes(&t) {
                let base = if tr
                    .param("RELATED")
                    .map(|r| r.eq_ignore_ascii_case("END"))
                    .unwrap_or(false)
                {
                    due.as_ref().map(|d| d.utc)
                } else {
                    start
                        .as_ref()
                        .map(|s| s.utc)
                        .or(due.as_ref().map(|d| d.utc))
                };
                reminder = base.map(|b| b - chrono::Duration::minutes(m));
            }
        }
    }
    app.push_text(
        "Tasks:ReminderSet",
        if reminder.is_some() { "1" } else { "0" },
    );
    if let Some(r) = reminder {
        app.push_text("Tasks:ReminderTime", tz::fmt_iso(&r));
    }
    let sens = match t
        .text("CLASS")
        .unwrap_or_default()
        .to_ascii_uppercase()
        .as_str()
    {
        "PRIVATE" => "2",
        "CONFIDENTIAL" => "3",
        _ => "0",
    };
    app.push_text("Tasks:Sensitivity", sens);
    if let Some(s) = &start {
        app.push_text(
            "Tasks:StartDate",
            local_as_utc(&s.utc, &s.tz.unwrap_or(dtz)),
        );
        app.push_text("Tasks:UtcStartDate", tz::fmt_iso(&s.utc));
    }
    app.push_text("Tasks:Subject", t.text("SUMMARY").unwrap_or_default());
    Some(app)
}

const MANAGED: &[&str] = &[
    "SUMMARY",
    "DESCRIPTION",
    "STATUS",
    "COMPLETED",
    "PERCENT-COMPLETE",
    "DUE",
    "DTSTART",
    "PRIORITY",
    "CLASS",
    "CATEGORIES",
    "RRULE",
    "DTSTAMP",
    "LAST-MODIFIED",
    "UID",
];

pub fn from_eas(app: &Element, existing: Option<&str>, dtz: Tz) -> Option<String> {
    let mut cal = existing
        .and_then(|e| ical::parse(e).into_iter().find(|c| c.name == "VCALENDAR"))
        .unwrap_or_else(|| {
            let mut c = Component::new("VCALENDAR");
            c.add(Property::new("VERSION", "2.0"));
            c.add(Property::new("PRODID", "-//ActivePush//ActiveSync//EN"));
            c
        });
    let (old, _) = masters_and_overrides(&cal, "VTODO");
    let mut t = old.clone().unwrap_or_else(|| Component::new("VTODO"));
    let uid = old
        .as_ref()
        .and_then(|o| o.text("UID"))
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    t.props
        .retain(|p| !MANAGED.iter().any(|m| p.name.eq_ignore_ascii_case(m)));
    t.props.insert(0, Property::text("UID", &uid));
    t.add(tz::ical_utc("DTSTAMP", &Utc::now()));
    t.add(tz::ical_utc("LAST-MODIFIED", &Utc::now()));
    if let Some(s) = app.child_text("Tasks:Subject") {
        t.add(Property::text("SUMMARY", &s));
    }
    if let Some(b) = incoming_body(app, "Tasks").filter(|b| !b.trim().is_empty()) {
        t.add(Property::text("DESCRIPTION", &b));
    } else if !app.has("AirSyncBase:Body") {
        if let Some(d) = old.as_ref().and_then(|o| o.prop("DESCRIPTION")) {
            t.add(d.clone());
        }
    }
    let complete = app.child_u32("Tasks:Complete").unwrap_or(0) == 1;
    if complete {
        t.add(Property::new("STATUS", "COMPLETED"));
        t.add(Property::new("PERCENT-COMPLETE", "100"));
        let c = app
            .child_text("Tasks:DateCompleted")
            .and_then(|s| tz::parse_eas_date(&s))
            .unwrap_or_else(Utc::now);
        t.add(tz::ical_utc("COMPLETED", &c));
    } else {
        t.add(Property::new("STATUS", "NEEDS-ACTION"));
    }
    let due = app
        .child_text("Tasks:UtcDueDate")
        .and_then(|s| tz::parse_eas_date(&s))
        .or_else(|| {
            app.child_text("Tasks:DueDate")
                .and_then(|s| utc_from_local_field(&s, &dtz))
        });
    if let Some(d) = due {
        t.add(tz::ical_utc("DUE", &d));
    }
    let start = app
        .child_text("Tasks:UtcStartDate")
        .and_then(|s| tz::parse_eas_date(&s))
        .or_else(|| {
            app.child_text("Tasks:StartDate")
                .and_then(|s| utc_from_local_field(&s, &dtz))
        });
    if let Some(s) = start {
        t.add(tz::ical_utc("DTSTART", &s));
    }
    let prio = match app.child_u32("Tasks:Importance").unwrap_or(1) {
        2 => "1",
        0 => "9",
        _ => "5",
    };
    t.add(Property::new("PRIORITY", prio));
    if let Some(s) = app.child_text("Tasks:Sensitivity") {
        t.add(Property::new(
            "CLASS",
            match s.as_str() {
                "2" => "PRIVATE",
                "3" => "CONFIDENTIAL",
                _ => "PUBLIC",
            },
        ));
    }
    if let Some(cats) = categories(app, "Tasks").filter(|c| !c.is_empty()) {
        t.add(Property::new(
            "CATEGORIES",
            cats.iter()
                .map(|c| ical::escape_text(c))
                .collect::<Vec<_>>()
                .join(","),
        ));
    }
    if let Some(rec) = app.child("Tasks:Recurrence") {
        if let Some(rr) = eas_to_rrule(rec, "Tasks", false, &dtz) {
            t.add(Property::new("RRULE", rr));
            if start.is_none() {
                if let Some(s) = rec
                    .child_text("Tasks:Start")
                    .and_then(|s| utc_from_local_field(&s, &dtz))
                {
                    t.add(tz::ical_utc("DTSTART", &s));
                }
            }
        }
    }
    t.children.retain(|c| c.name != "VALARM");
    if app.child_u32("Tasks:ReminderSet").unwrap_or(0) == 1 {
        if let Some(r) = app
            .child_text("Tasks:ReminderTime")
            .and_then(|s| tz::parse_eas_date(&s))
        {
            let mut a = Component::new("VALARM");
            a.add(Property::new("ACTION", "DISPLAY"));
            a.add(Property::text(
                "DESCRIPTION",
                &t.text("SUMMARY").unwrap_or_else(|| "Reminder".into()),
            ));
            a.add(tz::ical_utc("TRIGGER", &r).with_param("VALUE", "DATE-TIME"));
            t.children.push(a);
        }
    }
    cal.children.retain(|c| c.name != "VTODO");
    cal.children.push(t);
    Some(cal.serialize())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let ics = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VTODO\r\nUID:t1\r\nSUMMARY:Kup mleko\r\nDUE:20261106T120000Z\r\nPRIORITY:1\r\nEND:VTODO\r\nEND:VCALENDAR\r\n";
        let app = to_eas(ics, &Options::default(), 141, chrono_tz::Europe::Warsaw).unwrap();
        assert_eq!(
            app.child_text("Tasks:UtcDueDate").unwrap(),
            "2026-11-06T12:00:00.000Z"
        );
        assert_eq!(
            app.child_text("Tasks:DueDate").unwrap(),
            "2026-11-06T13:00:00.000Z"
        );
        assert_eq!(app.child_text("Tasks:Importance").unwrap(), "2");
        let mut app2 = app.clone();
        app2.children.retain(|c| !c.is("Tasks:Complete"));
        app2.push_text("Tasks:Complete", "1");
        let back = from_eas(&app2, Some(ics), chrono_tz::Europe::Warsaw).unwrap();
        assert!(back.contains("STATUS:COMPLETED"));
        assert!(back.contains("UID:t1"));
    }
}
