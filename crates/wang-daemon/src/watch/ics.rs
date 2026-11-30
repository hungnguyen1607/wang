//! iCal (RFC 5545) event source: parse a `.ics` file into `Event` structs, with
//! recurrence expansion, timezone handling, and an HTTP source backed by an env variable.

use anyhow::{Result, bail};
use chrono::{DateTime, Local, NaiveDate, NaiveTime, TimeZone};
use rrule::{RRuleSet, Tz};
use std::collections::HashMap;
use std::str::FromStr;

// ------------------------------------------------------------------ types

#[derive(Debug, Clone)]
pub struct Event {
    pub id: String,
    pub start: DateTime<Local>,
    pub all_day: bool,
    pub title: String,
    pub place: String,
}

impl Event {
    pub fn text(&self) -> String {
        if self.all_day {
            format!("all day: {}", self.title)
        } else {
            let mut s = self.start.format("%H:%M").to_string();
            s.push(' ');
            s.push_str(&self.title);
            if !self.place.is_empty() {
                s.push_str(&format!(" ({})", self.place));
            }
            s
        }
    }
}

// ------------------------------------------------------------------ parsing

/// Unfold and unescape an ICS body, then split into VEVENT blocks and parse each.
pub fn parse(ics: &str, from: DateTime<Local>, to: DateTime<Local>) -> Vec<Event> {
    let unfolded = unfold(ics);
    let mut events: Vec<Event> = Vec::new();
    // base instances; overrides keyed by (uid, recurrence-id-string)
    let mut overrides: HashMap<(String, String), Event> = HashMap::new();

    for block in unfolded.split("BEGIN:VEVENT").skip(1) {
        let body = block.split("END:VEVENT").next().unwrap_or("");
        let props = parse_props(body);

        if props.get("STATUS").map(|s| s.as_str()) == Some("CANCELLED") {
            continue;
        }

        let uid = props.get("UID").cloned().unwrap_or_default();
        let summary = props.get("SUMMARY").map(|s| ics_unescape(s)).unwrap_or_default();
        let location = props.get("LOCATION").map(|s| ics_unescape(s)).unwrap_or_default();
        let dtstart_raw = props.get("DTSTART").cloned().unwrap_or_default();
        let dtstart_param = props.get("DTSTART_PARAM").cloned().unwrap_or_default();
        let rrule_raw = props.get("RRULE").cloned();
        let exdates_raw: Vec<String> = props.get("EXDATE").map(|s| s.split(',').map(str::to_string).collect()).unwrap_or_default();
        let recurrence_id = props.get("RECURRENCE-ID").cloned();

        let (start_dt, all_day) = match parse_dtstart(&dtstart_raw, &dtstart_param) {
            Some(v) => v,
            None => continue,
        };

        // Parse EXDATEs
        let _exdates: Vec<DateTime<Tz>> = exdates_raw.iter().filter_map(|s| parse_dt_to_tz(s.trim(), "")).collect();

        if let Some(rid) = recurrence_id {
            // This is an override for a specific occurrence.
            let ev = Event {
                id: format!("{}@{}", uid, start_dt.format("%Y-%m-%dT%H:%M")),
                start: start_dt,
                all_day,
                title: summary.clone(),
                place: location.clone(),
            };
            overrides.insert((uid, rid), ev);
        } else if let Some(rrule_str) = rrule_raw {
            // Build the rruleset string for the rrule crate.
            let dtstart_line = build_dtstart_line(&dtstart_raw, &dtstart_param);
            let full = format!("{dtstart_line}\n{rrule_str}");
            let exdate_lines: String = exdates_raw.iter().map(|e| format!("\nEXDATE:{e}")).collect();
            let full = format!("{full}{exdate_lines}");

            let set: RRuleSet = match full.parse() {
                Ok(s) => s,
                Err(_) => {
                    // Fall back: treat as a one-off event if rrule can't parse it.
                    if start_dt >= from && start_dt < to {
                        events.push(Event {
                            id: format!("{}@{}", uid, start_dt.format("%Y-%m-%dT%H:%M")),
                            start: start_dt,
                            all_day,
                            title: summary.clone(),
                            place: location.clone(),
                        });
                    }
                    continue;
                }
            };

            let tz_from = from.with_timezone(&Tz::LOCAL);
            let tz_to = to.with_timezone(&Tz::LOCAL);
            let result = set.after(tz_from).before(tz_to).all(200);
            for dt in result.dates {
                let local = dt.with_timezone(&Local);
                events.push(Event {
                    id: format!("{}@{}", uid, local.format("%Y-%m-%dT%H:%M")),
                    start: local,
                    all_day,
                    title: summary.clone(),
                    place: location.clone(),
                });
            }
        } else {
            // Single event.
            if start_dt >= from && start_dt < to {
                events.push(Event {
                    id: format!("{}@{}", uid, start_dt.format("%Y-%m-%dT%H:%M")),
                    start: start_dt,
                    all_day,
                    title: summary,
                    place: location,
                });
            }
        }
    }

    // Apply overrides: find the matching base event (by uid + start time) and replace it.
    for ((uid, rid), ov) in overrides {
        // The override replaces the occurrence whose original start matches rid.
        let orig_start = parse_dt_to_local(&rid, "");
        events.retain(|e| !(e.id.starts_with(&format!("{uid}@")) && orig_start.as_ref().map(|s| e.start == *s).unwrap_or(false)));
        if ov.start >= from && ov.start < to {
            events.push(ov);
        }
    }

    events.sort_by_key(|e| e.start);
    events.truncate(200);
    events
}

// ------------------------------------------------------------------ helpers

fn unfold(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_newline = false;
    for line in s.lines() {
        if prev_newline && (line.starts_with(' ') || line.starts_with('\t')) {
            // Continuation: append without separator.
            if let Some(stripped) = line.strip_prefix(' ').or_else(|| line.strip_prefix('\t')) {
                out.push_str(stripped);
            }
        } else {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(line);
        }
        prev_newline = true;
    }
    out
}

fn ics_unescape(s: &str) -> String {
    s.replace("\\n", "\n").replace("\\,", ",").replace("\\;", ";").replace("\\\\", "\\")
}

/// Parse all property lines in a VEVENT body into a map.
/// Multi-valued lines (EXDATE) are joined with ','. DTSTART param (TZID) is stored separately.
fn parse_props(body: &str) -> HashMap<String, String> {
    let mut m: HashMap<String, String> = HashMap::new();
    for line in body.lines() {
        let line = line.trim();
        if line.is_empty() { continue; }
        // Split key (with optional params) from value.
        let (key_params, value) = match line.split_once(':') {
            Some((k, v)) => (k, v),
            None => continue,
        };
        let (key, params) = match key_params.split_once(';') {
            Some((k, p)) => (k, p),
            None => (key_params, ""),
        };
        let key = key.trim().to_uppercase();
        match key.as_str() {
            "DTSTART" => {
                m.insert("DTSTART".into(), value.to_string());
                // Extract TZID from params if present.
                for part in params.split(';') {
                    if let Some(tz) = part.strip_prefix("TZID=") {
                        m.insert("DTSTART_PARAM".into(), tz.to_string());
                    }
                    if part == "VALUE=DATE" {
                        m.insert("DTSTART_PARAM".into(), "DATE".into());
                    }
                }
            }
            "EXDATE" => {
                let entry = m.entry("EXDATE".into()).or_default();
                if !entry.is_empty() { entry.push(','); }
                entry.push_str(value);
            }
            "RECURRENCE-ID" => {
                m.insert("RECURRENCE-ID".into(), value.to_string());
            }
            k => { m.insert(k.to_string(), value.to_string()); }
        }
    }
    m
}

/// Build a DTSTART line suitable for the rrule crate.
fn build_dtstart_line(value: &str, param: &str) -> String {
    if param == "DATE" {
        format!("DTSTART;VALUE=DATE:{value}")
    } else if !param.is_empty() {
        format!("DTSTART;TZID={param}:{value}")
    } else {
        format!("DTSTART:{value}")
    }
}

fn parse_dtstart(value: &str, param: &str) -> Option<(DateTime<Local>, bool)> {
    if param == "DATE" {
        // All-day: VALUE=DATE:YYYYMMDD
        let d = NaiveDate::parse_from_str(value.trim(), "%Y%m%d").ok()?;
        let dt = d.and_time(NaiveTime::MIN).and_local_timezone(Local).earliest()?;
        return Some((dt, true));
    }
    Some((parse_dt_to_local(value, param)?, false))
}

fn tz_from_name(tzid: &str) -> Tz {
    chrono_tz::Tz::from_str(tzid).map(Tz::from).unwrap_or(Tz::LOCAL)
}

fn parse_dt_to_local(value: &str, tzid: &str) -> Option<DateTime<Local>> {
    let v = value.trim();
    if let Some(v_no_z) = v.strip_suffix('Z') {
        // UTC
        let naive = chrono::NaiveDateTime::parse_from_str(v_no_z, "%Y%m%dT%H%M%S").ok()?;
        Some(chrono::Utc.from_utc_datetime(&naive).with_timezone(&Local))
    } else if !tzid.is_empty() {
        let naive = chrono::NaiveDateTime::parse_from_str(v, "%Y%m%dT%H%M%S").ok()?;
        let tz = tz_from_name(tzid);
        Some(tz.from_local_datetime(&naive).earliest()?.with_timezone(&Local))
    } else {
        // Floating: treat as local.
        let naive = chrono::NaiveDateTime::parse_from_str(v, "%Y%m%dT%H%M%S").ok()?;
        Local.from_local_datetime(&naive).earliest()
    }
}

fn parse_dt_to_tz(value: &str, tzid: &str) -> Option<DateTime<Tz>> {
    let v = value.trim();
    if let Some(v_no_z) = v.strip_suffix('Z') {
        let naive = chrono::NaiveDateTime::parse_from_str(v_no_z, "%Y%m%dT%H%M%S").ok()?;
        Some(chrono::Utc.from_utc_datetime(&naive).with_timezone(&Tz::UTC))
    } else if !tzid.is_empty() {
        let naive = chrono::NaiveDateTime::parse_from_str(v, "%Y%m%dT%H%M%S").ok()?;
        let tz = tz_from_name(tzid);
        Some(tz.from_local_datetime(&naive).earliest()?.with_timezone(&Tz::UTC))
    } else {
        let naive = chrono::NaiveDateTime::parse_from_str(v, "%Y%m%dT%H%M%S").ok()?;
        Some(Tz::LOCAL.from_local_datetime(&naive).earliest()?.with_timezone(&Tz::UTC))
    }
}

// ------------------------------------------------------------------ HTTP source

pub struct Source {
    client: reqwest::Client,
    url: String,
}

impl Source {
    /// Read CALENDAR_ICS_URL from the environment. Returns None if not set.
    /// Converts `webcal://` → `https://`.
    pub fn from_env() -> Option<Self> {
        let raw = std::env::var("CALENDAR_ICS_URL").ok().filter(|s| !s.trim().is_empty())?;
        let url = if let Some(rest) = raw.strip_prefix("webcal://") {
            format!("https://{rest}")
        } else {
            raw
        };
        if !url.starts_with("https://") {
            return None;
        }
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(20))
            .user_agent("wang-agent/0.1")
            .build()
            .ok()?;
        Some(Self { client, url })
    }

    pub async fn events(&self, from: DateTime<Local>, to: DateTime<Local>) -> Result<Vec<Event>> {
        let resp = self.client.get(&self.url).send().await.map_err(|e| anyhow::anyhow!("calendar fetch failed: {e}"))?;
        if !resp.status().is_success() {
            bail!("the calendar link returned {} (CALENDAR_ICS_URL)", resp.status());
        }
        const MAX: usize = 5 * 1024 * 1024;
        let bytes = resp.bytes().await.map_err(|e| anyhow::anyhow!("calendar read failed: {e}"))?;
        if bytes.len() > MAX {
            bail!("calendar response too large (CALENDAR_ICS_URL)");
        }
        let text = std::str::from_utf8(&bytes).map_err(|_| anyhow::anyhow!("calendar response is not UTF-8 (CALENDAR_ICS_URL)"))?;
        if !text.contains("BEGIN:VCALENDAR") {
            bail!("the calendar link did not return an iCal file (CALENDAR_ICS_URL)");
        }
        Ok(parse(text, from, to))
    }
}

// ------------------------------------------------------------------ tests

#[cfg(test)]
impl Event {
    fn uid_prefix(&self, prefix: &str) -> bool {
        self.id.starts_with(prefix)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    const ICS: &str = "BEGIN:VCALENDAR\r\n\
BEGIN:VEVENT\r\n\
UID:utc-event@test\r\n\
DTSTART:20261201T150000Z\r\n\
SUMMARY:UTC Meeting\r\n\
END:VEVENT\r\n\
BEGIN:VEVENT\r\n\
UID:tz-event@test\r\n\
DTSTART;TZID=America/Toronto:20261201T100000\r\n\
SUMMARY:Toronto Meeting\r\n\
END:VEVENT\r\n\
BEGIN:VEVENT\r\n\
UID:allday@test\r\n\
DTSTART;VALUE=DATE:20261201\r\n\
SUMMARY:Reading Week\r\n\
END:VEVENT\r\n\
BEGIN:VEVENT\r\n\
UID:weekly@test\r\n\
DTSTART;TZID=America/Toronto:20261130T090000\r\n\
RRULE:FREQ=WEEKLY;BYDAY=MO,WE;COUNT=10\r\n\
EXDATE;TZID=America/Toronto:20261207T090000\r\n\
SUMMARY:Standup\r\n\
END:VEVENT\r\n\
BEGIN:VEVENT\r\n\
UID:weekly@test\r\n\
RECURRENCE-ID;TZID=America/Toronto:20261209T090000\r\n\
DTSTART;TZID=America/Toronto:20261209T100000\r\n\
SUMMARY:Standup (moved)\r\n\
END:VEVENT\r\n\
BEGIN:VEVENT\r\n\
UID:cancelled@test\r\n\
DTSTART:20261201T160000Z\r\n\
STATUS:CANCELLED\r\n\
SUMMARY:Gone\r\n\
END:VEVENT\r\n\
BEGIN:VEVENT\r\n\
UID:folded@test\r\n\
DTSTART:20261201T170000Z\r\n\
SUMMARY:Dinner with comma\\, friend\r\n\
END:VEVENT\r\n\
END:VCALENDAR\r\n";

    fn window() -> (DateTime<Local>, DateTime<Local>) {
        let from = Local.with_ymd_and_hms(2026, 11, 29, 0, 0, 0).unwrap();
        let to = Local.with_ymd_and_hms(2026, 12, 14, 0, 0, 0).unwrap();
        (from, to)
    }

    #[test]
    fn parses_basic_events() {
        let (from, to) = window();
        let events = parse(ICS, from, to);
        // UTC, Toronto, all-day, and standup occurrences, override; no cancelled.
        assert!(events.iter().any(|e| e.title == "UTC Meeting"), "UTC event missing");
        assert!(events.iter().any(|e| e.title == "Reading Week" && e.all_day), "all-day missing");
        assert!(!events.iter().any(|e| e.title == "Gone"), "cancelled should be absent");
    }

    #[test]
    fn unescapes_title() {
        let (from, to) = window();
        let events = parse(ICS, from, to);
        assert!(events.iter().any(|e| e.title == "Dinner with comma, friend"), "unescape failed");
    }

    #[test]
    fn all_day_flag() {
        let (from, to) = window();
        let events = parse(ICS, from, to);
        let ad = events.iter().find(|e| e.uid_prefix("allday")).or_else(|| events.iter().find(|e| e.all_day));
        assert!(ad.is_some(), "all-day event not found");
        assert!(ad.unwrap().all_day);
    }

    #[test]
    fn rrule_exdate_removed() {
        let (from, to) = window();
        let events = parse(ICS, from, to);
        // The exdate is 2026-12-07 Monday. It should not appear.
        let standups: Vec<_> = events.iter().filter(|e| e.title.contains("Standup")).collect();
        for s in &standups {
            let d = s.start.format("%Y-%m-%d").to_string();
            assert_ne!(d, "2026-12-07", "exdate should be excluded");
        }
    }

    #[test]
    fn recurrence_id_override() {
        let (from, to) = window();
        let events = parse(ICS, from, to);
        // The override moved Wed Dec 9 standup from 09:00 to 10:00.
        let ov = events.iter().find(|e| e.title == "Standup (moved)");
        assert!(ov.is_some(), "override not found");
    }

    #[test]
    fn event_text_format() {
        let ev = Event {
            id: "x".into(),
            start: Local.with_ymd_and_hms(2026, 12, 1, 10, 30, 0).unwrap(),
            all_day: false,
            title: "Standup".into(),
            place: "Room 2".into(),
        };
        assert_eq!(ev.text(), "10:30 Standup (Room 2)");
        let ad = Event { id: "y".into(), start: ev.start, all_day: true, title: "Reading Week".into(), place: "".into() };
        assert_eq!(ad.text(), "all day: Reading Week");
    }
}

