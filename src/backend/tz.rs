//! Time zone helpers: EAS TIME_ZONE_INFORMATION blobs <-> IANA zones, date formats, iCal dates.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use base64::Engine;
use chrono::{DateTime, Datelike, NaiveDate, NaiveDateTime, Offset, TimeZone, Timelike, Utc};
use chrono_tz::Tz;

use super::ical::{Component, Property};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SysTime {
    pub year: u16,
    pub month: u16,
    pub dow: u16,
    pub day: u16,
    pub hour: u16,
    pub minute: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TzRule {
    pub bias: i32,
    pub std_date: SysTime,
    pub std_bias: i32,
    pub dst_date: SysTime,
    pub dst_bias: i32,
}

fn offset_min(tz: &Tz, t: DateTime<Utc>) -> i32 {
    t.with_timezone(tz).offset().fix().local_minus_utc() / 60
}

fn sys_from_local(local: NaiveDateTime) -> SysTime {
    let day = local.day();
    let dim = days_in_month(local.year(), local.month());
    let week = if day + 7 > dim { 5 } else { (day - 1) / 7 + 1 };
    SysTime {
        year: 0,
        month: local.month() as u16,
        dow: local.weekday().num_days_from_sunday() as u16,
        day: week as u16,
        hour: local.hour() as u16,
        minute: local.minute() as u16,
    }
}

pub fn days_in_month(y: i32, m: u32) -> u32 {
    let (ny, nm) = if m == 12 { (y + 1, 1) } else { (y, m + 1) };
    NaiveDate::from_ymd_opt(ny, nm, 1)
        .and_then(|d| d.pred_opt())
        .map(|d| d.day())
        .unwrap_or(30)
}

/// Compute the Windows-style rule for a zone in a given year.
pub fn rule_for(tz: &Tz, year: i32) -> TzRule {
    static CACHE: OnceLock<Mutex<HashMap<(String, i32), TzRule>>> = OnceLock::new();
    let key = (tz.name().to_string(), year);
    if let Some(r) = CACHE
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .get(&key)
    {
        return *r;
    }
    let start = Utc.with_ymd_and_hms(year, 1, 1, 0, 0, 0).unwrap();
    let mut transitions = Vec::new();
    let mut prev = offset_min(tz, start);
    let mut min_off = prev;
    let mut max_off = prev;
    let mut t = start;
    // hourly scan, then refine to the minute
    for _ in 0..(366 * 24) {
        let n = t + chrono::Duration::hours(1);
        let o = offset_min(tz, n);
        if o != prev {
            let mut lo = t;
            let mut hi = n;
            while (hi - lo).num_minutes() > 1 {
                let mid = lo + (hi - lo) / 2;
                if offset_min(tz, mid) == prev {
                    lo = mid;
                } else {
                    hi = mid;
                }
            }
            transitions.push((hi, prev, o));
            prev = o;
        }
        min_off = min_off.min(o);
        max_off = max_off.max(o);
        t = n;
        if t.year() > year {
            break;
        }
    }
    let mut rule = TzRule {
        bias: -min_off,
        ..Default::default()
    };
    if max_off != min_off && transitions.len() >= 2 {
        rule.dst_bias = -(max_off - min_off);
        for (instant, from, to) in transitions {
            if to > from {
                // into daylight: expressed in local standard time
                let local = (instant + chrono::Duration::minutes(from as i64)).naive_utc();
                rule.dst_date = sys_from_local(local);
            } else {
                // into standard: expressed in local daylight time
                let local = (instant + chrono::Duration::minutes(from as i64)).naive_utc();
                rule.std_date = sys_from_local(local);
            }
        }
    }
    CACHE
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .insert(key, rule);
    rule
}

fn write_sys(out: &mut Vec<u8>, s: &SysTime) {
    for v in [s.year, s.month, s.dow, s.day, s.hour, s.minute, 0, 0] {
        out.extend_from_slice(&v.to_le_bytes());
    }
}

fn write_name(out: &mut Vec<u8>, name: &str) {
    let mut units: Vec<u16> = name.encode_utf16().take(31).collect();
    units.resize(32, 0);
    for u in units {
        out.extend_from_slice(&u.to_le_bytes());
    }
}

pub fn blob_for(tz: &Tz, year: i32) -> String {
    let r = rule_for(tz, year);
    let mut out = Vec::with_capacity(172);
    out.extend_from_slice(&r.bias.to_le_bytes());
    write_name(&mut out, tz.name());
    write_sys(&mut out, &r.std_date);
    out.extend_from_slice(&r.std_bias.to_le_bytes());
    write_name(&mut out, tz.name());
    write_sys(&mut out, &r.dst_date);
    out.extend_from_slice(&r.dst_bias.to_le_bytes());
    base64::engine::general_purpose::STANDARD.encode(out)
}

pub fn parse_blob(b64: &str) -> Option<TzRule> {
    let b = base64::engine::general_purpose::STANDARD
        .decode(b64.trim())
        .ok()?;
    if b.len() < 172 {
        return None;
    }
    let i32_at = |o: usize| i32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]);
    let u16_at = |o: usize| u16::from_le_bytes([b[o], b[o + 1]]);
    let sys_at = |o: usize| SysTime {
        year: u16_at(o),
        month: u16_at(o + 2),
        dow: u16_at(o + 4),
        day: u16_at(o + 6),
        hour: u16_at(o + 8),
        minute: u16_at(o + 10),
    };
    Some(TzRule {
        bias: i32_at(0),
        std_date: sys_at(68),
        std_bias: i32_at(84),
        dst_date: sys_at(152),
        dst_bias: i32_at(168),
    })
}

fn rules_match(a: &TzRule, b: &TzRule) -> bool {
    let norm = |s: &SysTime| (s.month, s.dow, s.day, s.hour);
    a.bias == b.bias
        && (a.dst_date.month == 0) == (b.dst_date.month == 0)
        && (a.dst_date.month == 0
            || (norm(&a.std_date) == norm(&b.std_date)
                && norm(&a.dst_date) == norm(&b.dst_date)
                && a.dst_bias == b.dst_bias))
}

/// Map a device-supplied blob to an IANA zone (preferring `preferred`, then common zones).
pub fn tz_from_blob(b64: &str, preferred: Tz) -> Tz {
    static CACHE: OnceLock<Mutex<HashMap<(String, Tz), Tz>>> = OnceLock::new();
    let key = (b64.to_string(), preferred);
    if let Some(t) = CACHE
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .get(&key)
    {
        return *t;
    }
    let Some(rule) = parse_blob(b64) else {
        return preferred;
    };
    let year = Utc::now().year();
    const COMMON: &[&str] = &[
        "Europe/Warsaw",
        "Europe/Berlin",
        "Europe/London",
        "Europe/Kiev",
        "Europe/Moscow",
        "America/New_York",
        "America/Chicago",
        "America/Denver",
        "America/Los_Angeles",
        "Asia/Tokyo",
        "Asia/Shanghai",
        "Australia/Sydney",
    ];
    let found = if rules_match(&rule_for(&preferred, year), &rule) {
        preferred
    } else if rule.bias == 0 && rule.dst_date.month == 0 {
        chrono_tz::UTC
    } else {
        COMMON
            .iter()
            .filter_map(|n| n.parse::<Tz>().ok())
            .chain(
                chrono_tz::TZ_VARIANTS
                    .iter()
                    .copied()
                    .filter(|z| !z.name().starts_with("Etc/") || rule.dst_date.month == 0),
            )
            .find(|z| rules_match(&rule_for(z, year), &rule))
            .unwrap_or(preferred)
    };
    {
        let mut c = CACHE.get_or_init(Default::default).lock().unwrap();
        if c.len() > 2000 {
            c.clear();
        }
        c.insert(key, found);
    }
    found
}

// ------------------------------------------------------------------ EAS date formats

pub fn fmt_compact(d: &DateTime<Utc>) -> String {
    d.format("%Y%m%dT%H%M%SZ").to_string()
}

pub fn fmt_iso(d: &DateTime<Utc>) -> String {
    d.format("%Y-%m-%dT%H:%M:%S.000Z").to_string()
}

pub fn parse_eas_date(s: &str) -> Option<DateTime<Utc>> {
    let s = s.trim();
    for f in [
        "%Y%m%dT%H%M%SZ",
        "%Y-%m-%dT%H:%M:%S%.fZ",
        "%Y-%m-%dT%H:%M:%SZ",
        "%Y%m%dT%H%M%S",
    ] {
        if let Ok(n) = NaiveDateTime::parse_from_str(s, f) {
            return Some(Utc.from_utc_datetime(&n));
        }
    }
    DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|d| d.with_timezone(&Utc))
}

// ------------------------------------------------------------------ iCalendar dates

/// Resolve a TZID parameter to an IANA zone.
pub fn resolve_tzid(tzid: &str, default: Tz) -> Tz {
    let t = tzid.trim().trim_matches('"');
    if t.len() > 200 {
        return default;
    }
    if let Ok(z) = t.parse::<Tz>() {
        return z;
    }
    // /mozilla.org/20050126_1/Europe/Warsaw, /freeassociation.sourceforge.net/Tzfile/Europe/Warsaw
    let segs: Vec<&str> = t.split('/').filter(|s| !s.is_empty()).collect();
    for n in [3usize, 2, 1] {
        if segs.len() >= n {
            if let Ok(z) = segs[segs.len() - n..].join("/").parse::<Tz>() {
                return z;
            }
        }
    }
    let windows = [
        ("Central European Standard Time", "Europe/Warsaw"),
        ("Central Europe Standard Time", "Europe/Budapest"),
        ("W. Europe Standard Time", "Europe/Berlin"),
        ("Romance Standard Time", "Europe/Paris"),
        ("GMT Standard Time", "Europe/London"),
        ("Greenwich Standard Time", "Atlantic/Reykjavik"),
        ("E. Europe Standard Time", "Europe/Chisinau"),
        ("FLE Standard Time", "Europe/Kiev"),
        ("GTB Standard Time", "Europe/Bucharest"),
        ("Russian Standard Time", "Europe/Moscow"),
        ("Eastern Standard Time", "America/New_York"),
        ("Central Standard Time", "America/Chicago"),
        ("Mountain Standard Time", "America/Denver"),
        ("Pacific Standard Time", "America/Los_Angeles"),
        ("UTC", "UTC"),
        ("Coordinated Universal Time", "UTC"),
        ("China Standard Time", "Asia/Shanghai"),
        ("Tokyo Standard Time", "Asia/Tokyo"),
        ("India Standard Time", "Asia/Kolkata"),
        ("AUS Eastern Standard Time", "Australia/Sydney"),
    ];
    for (w, i) in windows {
        if t.eq_ignore_ascii_case(w) {
            return i.parse().unwrap_or(default);
        }
    }
    default
}

#[derive(Debug, Clone, Copy)]
pub struct IcalTime {
    pub utc: DateTime<Utc>,
    pub all_day: bool,
    pub tz: Option<Tz>,
    pub date: Option<NaiveDate>,
}

pub fn parse_ical_time(p: &Property, default: Tz) -> Option<IcalTime> {
    let v = p.value.trim();
    let is_date = p
        .param("VALUE")
        .map(|x| x.eq_ignore_ascii_case("DATE"))
        .unwrap_or(false)
        || (v.len() == 8 && v.chars().all(|c| c.is_ascii_digit()));
    if is_date {
        if v.len() != 8 || !v.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let d = NaiveDate::parse_from_str(v, "%Y%m%d").ok()?;
        let local = d.and_hms_opt(0, 0, 0)?;
        let utc = default
            .from_local_datetime(&local)
            .earliest()
            .map(|x| x.with_timezone(&Utc))?;
        return Some(IcalTime {
            utc,
            all_day: true,
            tz: None,
            date: Some(d),
        });
    }
    if let Some(stripped) = v.strip_suffix('Z') {
        let n = NaiveDateTime::parse_from_str(stripped, "%Y%m%dT%H%M%S").ok()?;
        return Some(IcalTime {
            utc: Utc.from_utc_datetime(&n),
            all_day: false,
            tz: None,
            date: None,
        });
    }
    let n = NaiveDateTime::parse_from_str(v, "%Y%m%dT%H%M%S").ok()?;
    let tz = p
        .param("TZID")
        .map(|t| resolve_tzid(t, default))
        .unwrap_or(default);
    let utc = tz
        .from_local_datetime(&n)
        .earliest()
        .or_else(|| {
            tz.from_local_datetime(&(n + chrono::Duration::hours(1)))
                .earliest()
        })
        .map(|x| x.with_timezone(&Utc))?;
    Some(IcalTime {
        utc,
        all_day: false,
        tz: Some(tz),
        date: None,
    })
}

pub fn ical_utc(name: &str, d: &DateTime<Utc>) -> Property {
    Property::new(name, d.format("%Y%m%dT%H%M%SZ").to_string())
}

pub fn ical_local(name: &str, d: &DateTime<Utc>, tz: &Tz) -> Property {
    Property::new(
        name,
        d.with_timezone(tz).format("%Y%m%dT%H%M%S").to_string(),
    )
    .with_param("TZID", tz.name())
}

pub fn ical_date(name: &str, d: NaiveDate) -> Property {
    Property::new(name, d.format("%Y%m%d").to_string()).with_param("VALUE", "DATE")
}

/// Build a VTIMEZONE for `tz` using the rules of the current year.
pub fn vtimezone(tz: &Tz) -> Component {
    let mut c = Component::new("VTIMEZONE");
    c.add(Property::new("TZID", tz.name()));
    let year = Utc::now().year();
    let r = rule_for(tz, year);
    let fmt_off = |m: i32| {
        let s = if m < 0 { '-' } else { '+' };
        format!("{s}{:02}{:02}", m.abs() / 60, m.abs() % 60)
    };
    let std_off = -r.bias;
    if r.dst_date.month == 0 {
        let mut s = Component::new("STANDARD");
        s.add(Property::new("DTSTART", "19700101T000000"));
        s.add(Property::new("TZOFFSETFROM", fmt_off(std_off)));
        s.add(Property::new("TZOFFSETTO", fmt_off(std_off)));
        c.children.push(s);
        return c;
    }
    let dst_off = std_off - r.dst_bias;
    let byday = |st: &SysTime| {
        let wd = ["SU", "MO", "TU", "WE", "TH", "FR", "SA"][st.dow as usize % 7];
        let n = if st.day >= 5 {
            "-1".to_string()
        } else {
            st.day.to_string()
        };
        format!("FREQ=YEARLY;BYMONTH={};BYDAY={n}{wd}", st.month)
    };
    let mut d = Component::new("DAYLIGHT");
    d.add(Property::new(
        "DTSTART",
        format!("19700101T{:02}{:02}00", r.dst_date.hour, r.dst_date.minute),
    ));
    d.add(Property::new("RRULE", byday(&r.dst_date)));
    d.add(Property::new("TZOFFSETFROM", fmt_off(std_off)));
    d.add(Property::new("TZOFFSETTO", fmt_off(dst_off)));
    let mut s = Component::new("STANDARD");
    s.add(Property::new(
        "DTSTART",
        format!("19700101T{:02}{:02}00", r.std_date.hour, r.std_date.minute),
    ));
    s.add(Property::new("RRULE", byday(&r.std_date)));
    s.add(Property::new("TZOFFSETFROM", fmt_off(dst_off)));
    s.add(Property::new("TZOFFSETTO", fmt_off(std_off)));
    c.children.push(d);
    c.children.push(s);
    c
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warsaw_rule() {
        let r = rule_for(&chrono_tz::Europe::Warsaw, 2026);
        assert_eq!(r.bias, -60);
        assert_eq!(r.dst_bias, -60);
        assert_eq!(
            (
                r.dst_date.month,
                r.dst_date.day,
                r.dst_date.dow,
                r.dst_date.hour
            ),
            (3, 5, 0, 2)
        );
        assert_eq!(
            (
                r.std_date.month,
                r.std_date.day,
                r.std_date.dow,
                r.std_date.hour
            ),
            (10, 5, 0, 3)
        );
    }

    #[test]
    fn blob_roundtrip() {
        let b = blob_for(&chrono_tz::America::New_York, 2026);
        let tz = tz_from_blob(&b, chrono_tz::Europe::Warsaw);
        let r1 = rule_for(&tz, 2026);
        assert_eq!(r1, rule_for(&chrono_tz::America::New_York, 2026));
        let w = blob_for(&chrono_tz::Europe::Warsaw, 2026);
        assert_eq!(
            tz_from_blob(&w, chrono_tz::Europe::Warsaw),
            chrono_tz::Europe::Warsaw
        );
    }

    #[test]
    fn ical_times() {
        let p = Property::new("DTSTART", "20260704T100000")
            .with_param("TZID", "/mozilla.org/x/Europe/Warsaw");
        let t = parse_ical_time(&p, chrono_tz::UTC).unwrap();
        assert_eq!(fmt_compact(&t.utc), "20260704T080000Z");
        let d = parse_ical_time(
            &Property::new("DTSTART", "20260704").with_param("VALUE", "DATE"),
            chrono_tz::Europe::Warsaw,
        )
        .unwrap();
        assert!(d.all_day);
        assert_eq!(fmt_compact(&d.utc), "20260703T220000Z");
    }
}
