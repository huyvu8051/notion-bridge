//! iCalendar <-> the five fields Notion holds.
//!
//! Pure functions on purpose: this is where a wrong answer is silent -- an
//! event an hour out, a date that lost its timezone -- so it has to be
//! testable without a network or a database anywhere near it.
//!
//! Reading goes through `caldav-rs`. The server already has an iCalendar
//! parser, it is the one that decided what the stored object means, and a
//! second one here would disagree with it eventually -- surfacing as "Notion
//! and the calendar differ" long after the cause. In particular `TZID` is
//! resolved there, against the object's own VTIMEZONEs and then against the
//! IANA table, so `Europe/Zurich 09:00` in January arrives here as 08:00Z
//! rather than as 09:00Z.
//!
//! Writing does **not** go back through it. `apply_fields_to_ics` edits the
//! original text: it finds the handful of lines it owns and replaces those,
//! and every other byte -- RRULE, VALARM, TRANSP, X- properties, the client's
//! own folding and ordering -- comes back out exactly as it went in. Printing
//! a parsed struct instead would quietly delete all of it, and `caldav-rs`
//! avoids the same thing the same way (see `ical::render`: it keeps the
//! object as lines and only ever drops or replaces a whole line).

use crate::types::EventFields;
use caldav_rs::ical;
use caldav_rs::timezone::Zones;
use chrono::{DateTime, NaiveDateTime, TimeZone, Utc};

/// Pulls the five fields Notion holds out of a calendar object.
///
/// `None` when the object has no event in it, no UID to key on, or no
/// DTSTART to place it by -- none of which Notion can hold a row for.
/// The smallest object `apply_fields_to_ics` can fill in.
///
/// There is no second writer here on purpose: creating an event is "make an
/// empty one, then apply the fields", which is the same code path an edit
/// takes. A separate builder would be a second place for the escaping and
/// the date forms to be got wrong, and the two would drift.
pub fn skeleton(uid: &str, dtstamp: &str) -> String {
    format!(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//notion-bridge//EN\r\n\
BEGIN:VEVENT\r\nUID:{uid}\r\nDTSTAMP:{dtstamp}\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n"
    )
}

/// The UID for an event that started life in Notion.
///
/// Derived from the page id rather than random, and that is the whole point:
/// a retry computes the same UID, which names the same resource, so creating
/// it twice is the same request twice rather than two events. The page id is
/// the only identifier that exists before the calendar object does.
pub fn uid_for_page(page_id: &str) -> String {
    format!("notion-{}@notion-bridge", page_id.replace('-', ""))
}

pub fn fields_from_ics(ics: &str) -> Option<EventFields> {
    let event = ical::parse(ics)?;
    if event.uid.is_empty() {
        return None;
    }
    let start = event.start?;
    Some(EventFields {
        uid: event.uid.clone(),
        summary: text(&event, "SUMMARY"),
        description: text(&event, "DESCRIPTION"),
        location: text(&event, "LOCATION"),
        start,
        end: event.end,
        all_day: event.all_day,
    })
}

/// Rewrites the fields Notion owns *into the original iCalendar*, rather than
/// building a new one from the fields. Building fresh would drop RRULE,
/// VALARM and every X- property the client put there.
///
/// `None` when the original is not a calendar object with an event in it, or
/// when the fields carry no UID -- an object without one is not addressable
/// and the server would refuse it at PUT anyway.
pub fn apply_fields_to_ics(original: &str, fields: &EventFields) -> Option<String> {
    if fields.uid.is_empty() {
        return None;
    }

    // What the object *means*, read by the server's own parser: the zone
    // table, and the end the object currently implies.
    let cal = ical::parse_calendar(original)?;
    let event = cal
        .children
        .iter()
        .find(|c| matches!(c.kind.as_str(), "VEVENT" | "VTODO" | "VJOURNAL"))?;
    let zones = Zones::from_calendar(&cal);

    // What the object *is*: its own bytes, split into physical lines and
    // never otherwise touched. Splitting on '\n' alone leaves any '\r' inside
    // the line, so joining back with '\n' restores the original line endings
    // byte for byte -- including an object that mixes them.
    let mut physical: Vec<&str> = original.split('\n').collect();
    let trailing_newline = physical.last() == Some(&"");
    if trailing_newline {
        physical.pop();
    }
    let lines = logical_lines(&physical);
    let heads: Vec<Option<Head>> = lines.iter().map(|l| head(&l.text)).collect();

    let (begin, close) = first_event(&lines, &heads)?;
    let (own, first_child) = own_properties(&heads, begin, close);
    let insert_at = first_child.unwrap_or(close);

    let crlf = original.contains("\r\n");
    let mut edit = Edit {
        lines: &lines,
        heads: &heads,
        own: &own,
        actions: vec![Action::Keep; lines.len()],
        inserts: Vec::new(),
    };

    // The UID is passed through unescaped, deliberately. RFC 5545 types it as
    // TEXT, but the server keys on the raw value and so does every client
    // that has ever generated one; unescaping it here would make the bridge
    // and the server disagree about which event is which.
    edit.put("UID", Some(New::Value(fields.uid.clone())));
    edit.put("SUMMARY", text_value(&fields.summary));
    edit.put("DESCRIPTION", text_value(&fields.description));
    edit.put("LOCATION", text_value(&fields.location));

    let start_line = edit.line_of("DTSTART").map(str::to_string);
    edit.put(
        "DTSTART",
        Some(date_prop(
            "DTSTART",
            start_line.as_deref(),
            fields.start,
            fields.all_day,
            &zones,
        )),
    );

    apply_end(&mut edit, event, fields, &zones);

    // Nothing moved. Return the object untouched -- and in particular do not
    // stamp it.
    //
    // This is load-bearing rather than tidy. The callers compare the rewrite
    // against what the calendar already holds and skip the write when they
    // are equal, which is what stops an edit from bouncing between the two
    // sides forever. Bumping DTSTAMP unconditionally made that comparison
    // always false, so the guard was dead code and every pass wrote. It also
    // made the stamp a lie: DTSTAMP says when this *version* was made, and
    // there is no new version.
    let unchanged = edit.render(insert_at, crlf, trailing_newline);
    if unchanged == original {
        return Some(unchanged);
    }

    // Both exist for other clients rather than for us: SEQUENCE is how they
    // tell a newer version from an older one, DTSTAMP is when this version
    // was made. Neither is added to an object that never had one.
    if let Some(current) = edit.value_of("SEQUENCE") {
        let n: i64 = current.trim().parse().unwrap_or(0);
        edit.put(
            "SEQUENCE",
            Some(New::Value(n.saturating_add(1).to_string())),
        );
    }
    if edit.value_of("DTSTAMP").is_some() {
        edit.put("DTSTAMP", Some(New::Value(utc(Utc::now()))));
    }

    Some(edit.render(insert_at, crlf, trailing_newline))
}

// --- reading ----------------------------------------------------------------

/// A TEXT property's value, unescaped, or the empty string when absent.
fn text(c: &ical::Component, name: &str) -> String {
    c.prop(name).map(|p| unescape(&p.value)).unwrap_or_default()
}

/// RFC 5545 3.3.11: inside a TEXT value, `\n` (or `\N`) is a newline and
/// `\\`, `\,`, `\;` are the literal characters. A SUMMARY with a comma in it
/// arrives escaped, and showing `Lunch\, then code` in Notion is the kind of
/// wrong that nobody reports and everybody sees.
///
/// An escape this does not know is read as the character itself, which is
/// what every other implementation does with one.
fn unescape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n' | 'N') => out.push('\n'),
            Some(other) => out.push(other),
            // A trailing backslash is not an escape of anything.
            None => out.push('\\'),
        }
    }
    out
}

/// The mirror of `unescape`. A lone CR is dropped rather than escaped: a
/// TEXT value has no way to say CR, and CRLF in the source means one newline.
fn escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => {}
            ',' => out.push_str("\\,"),
            ';' => out.push_str("\\;"),
            _ => out.push(c),
        }
    }
    out
}

// --- the object as lines ----------------------------------------------------

/// One content line, and the physical lines it was written as.
struct Logical {
    /// Exactly as they arrived, '\r' and all. A line this module does not
    /// touch goes back out as these bytes, so the client's own folding
    /// survives a round trip through here.
    raw: Vec<String>,
    /// Those lines unfolded: what the property actually says.
    text: String,
}

/// The upper-cased property name, and the index of the colon that ends the
/// header. Everything before the colon is the client's own
/// `NAME;PARAM=value` header and is reused rather than rebuilt.
type Head = (String, usize);

/// RFC 5545 3.1: a line break followed by a space or tab is a continuation,
/// not a new property. Skipping this truncates every long SUMMARY.
fn logical_lines(physical: &[&str]) -> Vec<Logical> {
    let mut out: Vec<Logical> = Vec::new();
    for p in physical {
        let body = p.strip_suffix('\r').unwrap_or(p);
        match out.last_mut() {
            Some(last) if body.starts_with(' ') || body.starts_with('\t') => {
                last.text.push_str(&body[1..]);
                last.raw.push((*p).to_string());
            }
            _ => out.push(Logical {
                raw: vec![(*p).to_string()],
                text: body.to_string(),
            }),
        }
    }
    out
}

/// The first colon that is not inside a quoted parameter value. A plain
/// `split_once(':')` breaks on `ATTENDEE;CN="Smith, J:r":mailto:…`, which is
/// legal and does occur. Same rule as `caldav-rs`, because the two have to
/// agree about where a line's value starts.
fn value_colon(line: &str) -> Option<usize> {
    let mut quoted = false;
    for (i, c) in line.char_indices() {
        match c {
            '"' => quoted = !quoted,
            ':' if !quoted => return Some(i),
            _ => {}
        }
    }
    None
}

fn head(line: &str) -> Option<Head> {
    let colon = value_colon(line)?;
    let name = line[..colon].split(';').next()?.trim().to_ascii_uppercase();
    Some((name, colon))
}

fn param(line: &str, name: &str) -> Option<String> {
    let colon = value_colon(line)?;
    line[..colon]
        .split(';')
        .skip(1)
        .filter_map(|p| p.split_once('='))
        .find(|(k, _)| k.trim().eq_ignore_ascii_case(name))
        .map(|(_, v)| v.trim().trim_matches('"').to_string())
}

fn line_value(line: &str) -> &str {
    match value_colon(line) {
        Some(c) => &line[c + 1..],
        None => "",
    }
}

/// `DTSTART;VALUE=DATE:20260105` -- a whole day rather than an instant.
fn is_date_valued(line: &str) -> bool {
    param(line, "VALUE").is_some_and(|v| v.eq_ignore_ascii_case("DATE"))
}

/// The logical-line range of the first VEVENT/VTODO/VJOURNAL: its BEGIN and
/// its matching END. `caldav-rs` keys the store on the same one -- a
/// recurring event plus its overrides share a UID, and the first is the
/// master.
fn first_event(lines: &[Logical], heads: &[Option<Head>]) -> Option<(usize, usize)> {
    let begin = lines.iter().position(|l| {
        head(&l.text).is_some_and(|(n, c)| {
            n == "BEGIN"
                && matches!(
                    l.text[c + 1..].trim().to_ascii_uppercase().as_str(),
                    "VEVENT" | "VTODO" | "VJOURNAL"
                )
        })
    })?;
    let mut depth = 0usize;
    for (i, h) in heads.iter().enumerate().skip(begin) {
        match h.as_ref().map(|(n, _)| n.as_str()) {
            Some("BEGIN") => depth += 1,
            Some("END") => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some((begin, i));
                }
            }
            _ => {}
        }
    }
    None
}

/// The component's *own* property lines, and where its first sub-component
/// starts.
///
/// The nesting is the point: a VALARM has a DESCRIPTION of its own, and
/// rewriting that one with the event's notes replaces the reminder text with
/// the meeting agenda on every phone subscribed to the calendar.
fn own_properties(
    heads: &[Option<Head>],
    begin: usize,
    close: usize,
) -> (Vec<usize>, Option<usize>) {
    let mut own = Vec::new();
    let mut first_child = None;
    let mut depth = 0usize;
    for (i, h) in heads.iter().enumerate().take(close).skip(begin + 1) {
        match h.as_ref().map(|(n, _)| n.as_str()) {
            Some("BEGIN") => {
                if depth == 0 {
                    first_child.get_or_insert(i);
                }
                depth += 1;
            }
            Some("END") => depth = depth.saturating_sub(1),
            Some(_) if depth == 0 => own.push(i),
            _ => {}
        }
    }
    (own, first_child)
}

// --- the edit ---------------------------------------------------------------

#[derive(Clone)]
enum Action {
    Keep,
    Drop,
    Replace(String),
}

/// What a property should become.
enum New {
    /// Just the value: the client's own header, parameters and all, is kept.
    Value(String),
    /// The whole line, for the cases where the header itself has to change --
    /// a timed event becoming all-day has to lose its TZID and gain a
    /// `VALUE=DATE`.
    Line(String),
}

/// The edit being assembled: one decision per logical line, plus the
/// properties the object did not have and now needs.
struct Edit<'a> {
    lines: &'a [Logical],
    heads: &'a [Option<Head>],
    own: &'a [usize],
    actions: Vec<Action>,
    inserts: Vec<String>,
}

impl Edit<'_> {
    fn indices(&self, name: &str) -> impl Iterator<Item = usize> + '_ {
        let name = name.to_string();
        self.own
            .iter()
            .copied()
            .filter(move |&i| self.heads[i].as_ref().is_some_and(|(n, _)| *n == name))
    }

    fn line_of(&self, name: &str) -> Option<&str> {
        self.indices(name)
            .next()
            .map(|i| self.lines[i].text.as_str())
    }

    fn value_of(&self, name: &str) -> Option<&str> {
        self.line_of(name).map(line_value)
    }

    /// Puts `value` on `name`.
    ///
    /// The first line with that name is rewritten and any duplicate is
    /// dropped -- an object with two SUMMARYs is already invalid, and leaving
    /// the second one behind means the value Notion holds is not the one the
    /// next reader sees. `None` removes the property; a property the object
    /// does not have is added, unless the value is `None`.
    fn put(&mut self, name: &str, value: Option<New>) {
        let targets: Vec<usize> = self.indices(name).collect();
        let Some(&first) = targets.first() else {
            match value {
                Some(New::Value(v)) => self.inserts.push(format!("{name}:{v}")),
                Some(New::Line(l)) => self.inserts.push(l),
                None => {}
            }
            return;
        };
        for &i in &targets[1..] {
            self.actions[i] = Action::Drop;
        }
        self.actions[first] = match value {
            None => Action::Drop,
            Some(New::Line(l)) => Action::Replace(l),
            Some(New::Value(v)) => {
                let colon = self.heads[first].as_ref().map_or(0, |(_, c)| *c);
                Action::Replace(format!("{}:{}", &self.lines[first].text[..colon], v))
            }
        };
    }

    /// Back to text. Lines nobody touched are emitted as the physical lines
    /// they arrived as; only the ones this module wrote are (re)folded.
    fn render(&self, insert_at: usize, crlf: bool, trailing_newline: bool) -> String {
        let mut out: Vec<String> = Vec::new();
        for (i, line) in self.lines.iter().enumerate() {
            if i == insert_at {
                for added in &self.inserts {
                    out.extend(fold(added, crlf));
                }
            }
            match &self.actions[i] {
                Action::Keep => out.extend(line.raw.iter().cloned()),
                Action::Drop => {}
                Action::Replace(new) => out.extend(fold(new, crlf)),
            }
        }
        if insert_at >= self.lines.len() {
            for added in &self.inserts {
                out.extend(fold(added, crlf));
            }
        }
        let mut text = out.join("\n");
        if trailing_newline {
            text.push('\n');
        }
        text
    }
}

/// RFC 5545 3.1: a content line SHOULD NOT exceed 75 octets, and is wrapped
/// by a line break and a single space. Only lines this module wrote are
/// folded; the client's own are passed through as they arrived.
fn fold(line: &str, crlf: bool) -> Vec<String> {
    let finish = |s: String| if crlf { s + "\r" } else { s };
    let mut out = Vec::new();
    let mut start = 0;
    while start < line.len() {
        // A continuation spends one of its 75 octets on the leading space.
        let budget = if out.is_empty() { 75 } else { 74 };
        let mut end = (start + budget).min(line.len());
        while end > start && !line.is_char_boundary(end) {
            end -= 1;
        }
        let piece = if out.is_empty() {
            line[start..end].to_string()
        } else {
            format!(" {}", &line[start..end])
        };
        out.push(finish(piece));
        start = end;
    }
    if out.is_empty() {
        out.push(finish(String::new()));
    }
    out
}

// --- the fields themselves --------------------------------------------------

/// An empty text field removes the property rather than writing an empty one.
/// A `SUMMARY:` with nothing after it is legal and means the same thing, but
/// clients render it as an event with a blank name rather than no name.
fn text_value(value: &str) -> Option<New> {
    if value.is_empty() {
        None
    } else {
        Some(New::Value(escape(value)))
    }
}

fn utc(when: DateTime<Utc>) -> String {
    when.format("%Y%m%dT%H%M%SZ").to_string()
}

fn floating(when: NaiveDateTime) -> String {
    when.format("%Y%m%dT%H%M%S").to_string()
}

fn wall_clock<Z: TimeZone>(when: DateTime<Utc>, zone: &Z) -> String {
    floating(zone.from_utc_datetime(&when.naive_utc()).naive_local())
}

/// How to write an instant onto a date-ish property, given the line that is
/// already there.
///
/// The existing line decides the form, not this function: an all-day event
/// stays `VALUE=DATE` rather than becoming midnight-with-a-time, and a
/// `TZID=Europe/Zurich` event is written back in Zurich wall-clock time with
/// its parameter intact. Normalising everything to UTC would be *correct*
/// about the instant and still wrong: the client set a zone because it meant
/// one, and a recurring event rewritten into UTC stops following DST.
fn date_prop(
    name: &str,
    existing: Option<&str>,
    when: DateTime<Utc>,
    all_day: bool,
    zones: &Zones,
) -> New {
    if all_day {
        let value = when.format("%Y%m%d").to_string();
        return match existing {
            Some(line) if is_date_valued(line) => New::Value(value),
            _ => New::Line(format!("{name};VALUE=DATE:{value}")),
        };
    }
    match existing {
        Some(line) if !is_date_valued(line) => match param(line, "TZID") {
            Some(tzid) => match zones.iana(&tzid) {
                Some(zone) => New::Value(wall_clock(when, &zone)),
                // A TZID only a VTIMEZONE defines -- Outlook's "W. Europe
                // Standard Time" and friends. The instant can be written, but
                // not back into a zone we can only read forwards, so it goes
                // out in UTC and the parameter goes with it.
                None => New::Line(format!("{name}:{}", utc(when))),
            },
            None if line_value(line).ends_with('Z') => New::Value(utc(when)),
            // Floating: no zone, by definition. `caldav-rs` reads one as UTC,
            // so writing the UTC wall clock back keeps it saying the same
            // thing without inventing a zone the client did not give.
            None => New::Value(floating(when.naive_utc())),
        },
        _ => New::Line(format!("{name}:{}", utc(when))),
    }
}

/// Writes the end, which is the one field the object may express three
/// different ways.
///
/// DTEND and DURATION are alternatives and RFC 5545 forbids both at once, so
/// an end that has not actually moved is left exactly as the client wrote it
/// -- a `DURATION:PT1H30M` stays a duration. Only an end that changed forces
/// the object onto an explicit DTEND, and then the DURATION has to go.
fn apply_end(edit: &mut Edit, event: &ical::Component, fields: &EventFields, zones: &Zones) {
    // VTODO says DUE where VEVENT says DTEND; whichever the object already
    // uses is the one rewritten, rather than growing a second end property.
    let explicit = ["DTEND", "DUE"]
        .into_iter()
        .find(|n| edit.line_of(n).is_some());

    if explicit.is_none() {
        // What the object already implies, moved along with the new start:
        // start + DURATION, or a whole day, or an instant.
        let shift = fields.start - event.start.unwrap_or(fields.start);
        if event.end.map(|e| e + shift) == fields.end {
            return;
        }
    }

    let name = explicit.unwrap_or("DTEND");
    let existing = edit.line_of(name).map(str::to_string);
    match fields.end {
        Some(end) => {
            if explicit.is_none() {
                edit.put("DURATION", None);
            }
            edit.put(
                name,
                Some(date_prop(
                    name,
                    existing.as_deref(),
                    end,
                    fields.all_day,
                    zones,
                )),
            );
        }
        None => {
            edit.put(name, None);
            edit.put("DURATION", None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    /// A plain timed event, with everything the bridge reads present.
    const PLAIN: &str = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//Test//EN\r\n\
BEGIN:VEVENT\r\nUID:abc-123\r\nDTSTAMP:20260101T000000Z\r\n\
DTSTART:20260105T090000Z\r\nDTEND:20260105T100000Z\r\nSUMMARY:Standup\r\n\
DESCRIPTION:Daily sync\r\nLOCATION:Room 1\r\nSEQUENCE:3\r\n\
END:VEVENT\r\nEND:VCALENDAR\r\n";

    fn at(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    #[test]
    fn reads_the_five_fields() {
        let f = fields_from_ics(PLAIN).unwrap();
        assert_eq!(f.uid, "abc-123");
        assert_eq!(f.summary, "Standup");
        assert_eq!(f.description, "Daily sync");
        assert_eq!(f.location, "Room 1");
        assert_eq!(f.start, at("2026-01-05T09:00:00Z"));
        assert_eq!(f.end, Some(at("2026-01-05T10:00:00Z")));
        assert!(!f.all_day);
    }

    #[test]
    fn round_trips_unchanged_fields() {
        let f = fields_from_ics(PLAIN).unwrap();
        let out = apply_fields_to_ics(PLAIN, &f).unwrap();
        assert_eq!(fields_from_ics(&out).unwrap(), f);
    }

    #[test]
    fn round_trips_changed_fields() {
        let mut f = fields_from_ics(PLAIN).unwrap();
        f.summary = "Standup, with the whole team".into();
        f.description = "line one\nline two; and a , comma".into();
        f.location = "Room 2\\Annexe".into();
        f.start = at("2026-01-06T13:30:00Z");
        f.end = Some(at("2026-01-06T14:00:00Z"));
        let out = apply_fields_to_ics(PLAIN, &f).unwrap();
        assert_eq!(fields_from_ics(&out).unwrap(), f);
    }

    #[test]
    fn text_with_a_comma_semicolon_and_newline_survives_both_directions() {
        // The value as it sits on the wire, escaped per RFC 5545 3.3.11.
        let ics = PLAIN.replace(
            "SUMMARY:Standup",
            "SUMMARY:Lunch\\, then code\\; later\\nand on",
        );
        let f = fields_from_ics(&ics).unwrap();
        assert_eq!(f.summary, "Lunch, then code; later\nand on");

        let out = apply_fields_to_ics(&ics, &f).unwrap();
        // Escaped again on the way back in, not written raw -- a bare comma
        // in a SUMMARY makes the rest of it a second value.
        assert!(
            out.contains("SUMMARY:Lunch\\, then code\\; later\\nand on"),
            "{out}"
        );
        assert_eq!(fields_from_ics(&out).unwrap(), f);
    }

    #[test]
    fn a_backslash_survives_both_directions() {
        let f = {
            let mut f = fields_from_ics(PLAIN).unwrap();
            f.summary = "back\\slash".into();
            f
        };
        let out = apply_fields_to_ics(PLAIN, &f).unwrap();
        assert!(out.contains("SUMMARY:back\\\\slash"), "{out}");
        assert_eq!(fields_from_ics(&out).unwrap().summary, "back\\slash");
    }

    #[test]
    fn everything_the_bridge_does_not_own_is_kept() {
        let ics = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//Rich//EN\r\n\
BEGIN:VEVENT\r\nUID:rich-1\r\nDTSTAMP:20260101T000000Z\r\n\
DTSTART:20260105T090000Z\r\nDTEND:20260105T093000Z\r\nSUMMARY:Standup\r\n\
RRULE:FREQ=WEEKLY;BYDAY=MO,TU,WE,TH,FR\r\nEXDATE:20260112T090000Z\r\n\
TRANSP:TRANSPARENT\r\nCLASS:PRIVATE\r\nX-MY-PROP:keep me, please\r\n\
ATTENDEE;CN=\"Smith, J:r\";ROLE=REQ-PARTICIPANT:mailto:j@example.com\r\n\
BEGIN:VALARM\r\nTRIGGER:-PT15M\r\nACTION:DISPLAY\r\nDESCRIPTION:Reminder text\r\n\
END:VALARM\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";

        let mut f = fields_from_ics(ics).unwrap();
        f.summary = "Standup (moved)".into();
        f.description = "agenda".into();
        let out = apply_fields_to_ics(ics, &f).unwrap();

        for kept in [
            "RRULE:FREQ=WEEKLY;BYDAY=MO,TU,WE,TH,FR\r\n",
            "EXDATE:20260112T090000Z\r\n",
            "TRANSP:TRANSPARENT\r\n",
            "CLASS:PRIVATE\r\n",
            "X-MY-PROP:keep me, please\r\n",
            "ATTENDEE;CN=\"Smith, J:r\";ROLE=REQ-PARTICIPANT:mailto:j@example.com\r\n",
            "BEGIN:VALARM\r\n",
            "TRIGGER:-PT15M\r\n",
            "ACTION:DISPLAY\r\n",
            "END:VALARM\r\n",
        ] {
            assert!(out.contains(kept), "lost {kept:?} from\n{out}");
        }
        // The VALARM's own DESCRIPTION is the reminder text, not the event's
        // notes. Rewriting it replaces the reminder on every subscribed phone.
        assert!(out.contains("DESCRIPTION:Reminder text\r\n"), "{out}");
        assert!(out.contains("DESCRIPTION:agenda\r\n"), "{out}");
        assert!(out.contains("SUMMARY:Standup (moved)\r\n"), "{out}");
    }

    #[test]
    fn an_all_day_event_stays_all_day() {
        let ics = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:hol\r\n\
DTSTART;VALUE=DATE:20260105\r\nDTEND;VALUE=DATE:20260106\r\nSUMMARY:Holiday\r\n\
END:VEVENT\r\nEND:VCALENDAR\r\n";
        let f = fields_from_ics(ics).unwrap();
        assert!(f.all_day);

        let out = apply_fields_to_ics(ics, &f).unwrap();
        assert!(out.contains("DTSTART;VALUE=DATE:20260105\r\n"), "{out}");
        assert!(out.contains("DTEND;VALUE=DATE:20260106\r\n"), "{out}");
        assert!(
            !out.contains("T000000"),
            "became midnight-with-a-time:\n{out}"
        );
        assert_eq!(fields_from_ics(&out).unwrap(), f);
    }

    #[test]
    fn an_all_day_event_with_no_dtend_does_not_grow_one() {
        // caldav-rs reads the end of a dateless all-day event as the next
        // day. Writing that back as a DTEND would be adding a line the client
        // never wrote, for no change in meaning.
        let ics = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:hol\r\n\
DTSTART;VALUE=DATE:20260105\r\nSUMMARY:Holiday\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let f = fields_from_ics(ics).unwrap();
        assert_eq!(f.end, Some(at("2026-01-06T00:00:00Z")));
        let out = apply_fields_to_ics(ics, &f).unwrap();
        assert!(!out.contains("DTEND"), "{out}");
        assert_eq!(fields_from_ics(&out).unwrap(), f);
    }

    #[test]
    fn a_timed_event_becoming_all_day_loses_its_time() {
        let mut f = fields_from_ics(PLAIN).unwrap();
        f.all_day = true;
        f.start = at("2026-01-05T00:00:00Z");
        f.end = Some(at("2026-01-06T00:00:00Z"));
        let out = apply_fields_to_ics(PLAIN, &f).unwrap();
        assert!(out.contains("DTSTART;VALUE=DATE:20260105\r\n"), "{out}");
        assert!(out.contains("DTEND;VALUE=DATE:20260106\r\n"), "{out}");
        assert_eq!(fields_from_ics(&out).unwrap(), f);
    }

    #[test]
    fn a_tzid_start_resolves_to_the_right_instant() {
        // Europe/Zurich is UTC+1 in January. Read as 09:00Z this event is an
        // hour early for everyone looking at it in Notion.
        let ics = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:zrh\r\n\
DTSTART;TZID=Europe/Zurich:20260105T090000\r\n\
DTEND;TZID=Europe/Zurich:20260105T100000\r\nSUMMARY:Zurich\r\n\
END:VEVENT\r\nEND:VCALENDAR\r\n";
        let f = fields_from_ics(ics).unwrap();
        assert_eq!(f.start, at("2026-01-05T08:00:00Z"));
        assert_eq!(f.end, Some(at("2026-01-05T09:00:00Z")));

        // ...and the zone is still there afterwards, holding the same instant.
        let out = apply_fields_to_ics(ics, &f).unwrap();
        assert!(
            out.contains("DTSTART;TZID=Europe/Zurich:20260105T090000\r\n"),
            "{out}"
        );
        assert_eq!(fields_from_ics(&out).unwrap(), f);
    }

    #[test]
    fn a_tzid_start_is_rewritten_in_its_own_zone() {
        let ics = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:zrh\r\n\
DTSTART;TZID=Europe/Zurich:20260105T090000\r\n\
DTEND;TZID=Europe/Zurich:20260105T100000\r\nSUMMARY:Zurich\r\n\
END:VEVENT\r\nEND:VCALENDAR\r\n";
        let mut f = fields_from_ics(ics).unwrap();
        f.start = at("2026-01-05T10:00:00Z"); // 11:00 in Zurich
        f.end = Some(at("2026-01-05T11:00:00Z"));
        let out = apply_fields_to_ics(ics, &f).unwrap();
        assert!(
            out.contains("DTSTART;TZID=Europe/Zurich:20260105T110000\r\n"),
            "{out}"
        );
        assert!(
            out.contains("DTEND;TZID=Europe/Zurich:20260105T120000\r\n"),
            "{out}"
        );
        assert_eq!(fields_from_ics(&out).unwrap(), f);
    }

    #[test]
    fn a_summer_tzid_start_uses_the_summer_offset() {
        // The same zone, the other side of a DST boundary: +02:00 in July.
        // A bridge that cached one offset puts this event an hour out.
        let ics = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:zrh\r\n\
DTSTART;TZID=Europe/Zurich:20260705T090000\r\nSUMMARY:Summer\r\n\
END:VEVENT\r\nEND:VCALENDAR\r\n";
        let f = fields_from_ics(ics).unwrap();
        assert_eq!(f.start, at("2026-07-05T07:00:00Z"));
        let out = apply_fields_to_ics(ics, &f).unwrap();
        assert!(
            out.contains("DTSTART;TZID=Europe/Zurich:20260705T090000\r\n"),
            "{out}"
        );
    }

    #[test]
    fn folded_lines_are_read_whole_and_untouched_ones_stay_folded() {
        let ics = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:fold-1\r\n\
DTSTART:20260105T090000Z\r\nDTEND:20260105T100000Z\r\n\
SUMMARY:A summary long enough that the client has already\r\n  wrapped it onto a second line itself\r\n\
X-LONG:this one is not ours and is folded\r\n\ttoo\r\n\
END:VEVENT\r\nEND:VCALENDAR\r\n";
        let f = fields_from_ics(ics).unwrap();
        assert_eq!(
            f.summary,
            "A summary long enough that the client has already wrapped it onto a second line itself"
        );

        let out = apply_fields_to_ics(ics, &f).unwrap();
        // Not ours: back out exactly as it arrived, folding and all.
        assert!(
            out.contains("X-LONG:this one is not ours and is folded\r\n\ttoo\r\n"),
            "{out}"
        );
        // Ours, and too long for one line: refolded rather than emitted long.
        assert!(out.contains("\r\n "), "expected a folded line in\n{out}");
        for line in out.split("\r\n") {
            assert!(line.len() <= 75, "line over 75 octets: {line:?}");
        }
        assert_eq!(fields_from_ics(&out).unwrap(), f);
    }

    #[test]
    fn a_folded_line_is_not_split_through_a_character() {
        let mut f = fields_from_ics(PLAIN).unwrap();
        f.summary = "é".repeat(80);
        let out = apply_fields_to_ics(PLAIN, &f).unwrap();
        // The only real assertion is that it is still valid UTF-8 saying the
        // same thing; a naive byte split would have produced neither.
        assert_eq!(fields_from_ics(&out).unwrap().summary, "é".repeat(80));
    }

    #[test]
    fn a_duration_is_left_alone_when_the_end_has_not_moved() {
        let ics = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:dur\r\n\
DTSTART:20260105T090000Z\r\nDURATION:PT1H30M\r\nSUMMARY:Workshop\r\n\
END:VEVENT\r\nEND:VCALENDAR\r\n";
        let f = fields_from_ics(ics).unwrap();
        assert_eq!(f.end, Some(at("2026-01-05T10:30:00Z")));

        let out = apply_fields_to_ics(ics, &f).unwrap();
        assert!(out.contains("DURATION:PT1H30M\r\n"), "{out}");
        assert!(!out.contains("DTEND"), "{out}");
        assert_eq!(fields_from_ics(&out).unwrap(), f);
    }

    #[test]
    fn a_moved_end_replaces_the_duration_rather_than_contradicting_it() {
        // RFC 5545 forbids DTEND and DURATION together, and a client that
        // reads the DURATION first would show the old end forever.
        let ics = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:dur\r\n\
DTSTART:20260105T090000Z\r\nDURATION:PT1H30M\r\nSUMMARY:Workshop\r\n\
END:VEVENT\r\nEND:VCALENDAR\r\n";
        let mut f = fields_from_ics(ics).unwrap();
        f.end = Some(at("2026-01-05T12:00:00Z"));
        let out = apply_fields_to_ics(ics, &f).unwrap();
        assert!(!out.contains("DURATION"), "{out}");
        assert!(out.contains("DTEND:20260105T120000Z\r\n"), "{out}");
        assert_eq!(fields_from_ics(&out).unwrap(), f);
    }

    #[test]
    fn a_duration_follows_a_moved_start() {
        let ics = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:dur\r\n\
DTSTART:20260105T090000Z\r\nDURATION:PT1H30M\r\nSUMMARY:Workshop\r\n\
END:VEVENT\r\nEND:VCALENDAR\r\n";
        let mut f = fields_from_ics(ics).unwrap();
        f.start = at("2026-01-05T14:00:00Z");
        f.end = Some(at("2026-01-05T15:30:00Z"));
        let out = apply_fields_to_ics(ics, &f).unwrap();
        assert!(out.contains("DURATION:PT1H30M\r\n"), "{out}");
        assert_eq!(fields_from_ics(&out).unwrap(), f);
    }

    #[test]
    fn missing_properties_are_added_before_any_sub_component() {
        let ics = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:bare\r\n\
DTSTART:20260105T090000Z\r\nDTEND:20260105T100000Z\r\n\
BEGIN:VALARM\r\nTRIGGER:-PT5M\r\nEND:VALARM\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let f = EventFields {
            uid: "bare".into(),
            summary: "Added".into(),
            description: "Notes".into(),
            location: "Here".into(),
            start: at("2026-01-05T09:00:00Z"),
            end: Some(at("2026-01-05T10:00:00Z")),
            all_day: false,
        };
        let out = apply_fields_to_ics(ics, &f).unwrap();
        let summary = out.find("SUMMARY:Added").unwrap();
        let alarm = out.find("BEGIN:VALARM").unwrap();
        assert!(
            summary < alarm,
            "properties landed after the VALARM:\n{out}"
        );
        assert_eq!(fields_from_ics(&out).unwrap(), f);
    }

    #[test]
    fn an_emptied_field_removes_its_property() {
        let mut f = fields_from_ics(PLAIN).unwrap();
        f.location = String::new();
        let out = apply_fields_to_ics(PLAIN, &f).unwrap();
        assert!(!out.contains("LOCATION"), "{out}");
        assert_eq!(fields_from_ics(&out).unwrap(), f);
    }

    #[test]
    fn sequence_is_bumped_and_dtstamp_refreshed_only_where_they_exist() {
        // Writing the same fields back is not a new version, so neither
        // stamp moves and the object comes back byte-identical. This used to
        // assert the opposite, which is how the no-op guard in the callers
        // became dead code: it compares the rewrite against what the
        // calendar holds, and an unconditional DTSTAMP made them never equal.
        let f = fields_from_ics(PLAIN).unwrap();
        let same = apply_fields_to_ics(PLAIN, &f).unwrap();
        assert_eq!(same, PLAIN, "an unchanged event must not be restamped");

        // A real change is a new version, and then both move.
        let mut changed = f.clone();
        changed.summary = "Something else".into();
        let out = apply_fields_to_ics(PLAIN, &changed).unwrap();
        assert!(out.contains("SEQUENCE:4\r\n"), "{out}");
        assert!(!out.contains("DTSTAMP:20260101T000000Z"), "{out}");
        assert!(out.contains("DTSTAMP:20"), "{out}");

        let bare = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:bare\r\n\
DTSTART:20260105T090000Z\r\nSUMMARY:Bare\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let mut f = fields_from_ics(bare).unwrap();
        f.summary = "Changed".into();
        let out = apply_fields_to_ics(bare, &f).unwrap();
        assert!(!out.contains("SEQUENCE"), "{out}");
        assert!(!out.contains("DTSTAMP"), "{out}");
    }

    #[test]
    fn a_duplicate_owned_property_is_not_left_behind() {
        let ics = PLAIN.replace("SUMMARY:Standup", "SUMMARY:Standup\r\nSUMMARY:Stale");
        let f = fields_from_ics(&ics).unwrap();
        let out = apply_fields_to_ics(&ics, &f).unwrap();
        assert!(!out.contains("Stale"), "{out}");
        assert_eq!(out.matches("\r\nSUMMARY:").count(), 1, "{out}");
    }

    #[test]
    fn line_endings_and_the_untouched_lines_come_back_byte_for_byte() {
        let f = fields_from_ics(PLAIN).unwrap();
        let out = apply_fields_to_ics(PLAIN, &f).unwrap();
        assert!(out.ends_with("END:VEVENT\r\nEND:VCALENDAR\r\n"), "{out}");
        assert!(out.starts_with("BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//Test//EN\r\n"));
        assert!(!out.contains("\n\n"), "a bare LF crept in:\n{out:?}");

        // An object written with bare LFs keeps them.
        let lf = PLAIN.replace("\r\n", "\n");
        let f = fields_from_ics(&lf).unwrap();
        let out = apply_fields_to_ics(&lf, &f).unwrap();
        assert!(!out.contains('\r'), "{out:?}");
        assert_eq!(fields_from_ics(&out).unwrap(), f);
    }

    #[test]
    fn a_recurring_event_keeps_following_its_rule_after_a_rename() {
        // The regression this guards: rebuilding the object from EventFields
        // drops the RRULE, and a weekly meeting silently becomes a one-off.
        let ics = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:weekly\r\n\
DTSTART;TZID=Europe/Zurich:20260105T090000\r\nDURATION:PT30M\r\n\
RRULE:FREQ=WEEKLY;BYDAY=MO\r\nSUMMARY:Weekly\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let mut f = fields_from_ics(ics).unwrap();
        f.summary = "Weekly, renamed".into();
        let out = apply_fields_to_ics(ics, &f).unwrap();
        assert!(out.contains("RRULE:FREQ=WEEKLY;BYDAY=MO\r\n"), "{out}");
        assert!(out.contains("DURATION:PT30M\r\n"), "{out}");
        assert!(
            out.contains("DTSTART;TZID=Europe/Zurich:20260105T090000\r\n"),
            "{out}"
        );
        assert_eq!(fields_from_ics(&out).unwrap(), f);
    }

    #[test]
    fn garbage_is_none_rather_than_a_panic() {
        for bad in [
            "",
            "\0\0\0",
            "hello, world",
            "BEGIN:VCALENDAR\r\n",
            "BEGIN:VCALENDAR\r\nEND:VCALENDAR\r\n",
            // An event with no UID is not addressable.
            "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nDTSTART:20260105T090000Z\r\n\
END:VEVENT\r\nEND:VCALENDAR\r\n",
            // ...and one with no DTSTART cannot be placed in time.
            "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:x\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n",
            "END:VEVENT\r\nBEGIN:VCALENDAR",
            ":::::",
            "BEGIN:VEVENT\r\nUID:x\r\nDTSTART:20260105T090000Z\r\nEND:VEVENT\r\n",
        ] {
            assert!(fields_from_ics(bad).is_none(), "read {bad:?}");
        }

        let f = fields_from_ics(PLAIN).unwrap();
        for bad in [
            "",
            "\0\0\0",
            "hello, world",
            "BEGIN:VCALENDAR\r\nEND:VCALENDAR\r\n",
        ] {
            assert!(apply_fields_to_ics(bad, &f).is_none(), "wrote {bad:?}");
        }

        // A UID-less set of fields is refused rather than written into an
        // object the server would then reject.
        let mut no_uid = f.clone();
        no_uid.uid = String::new();
        assert!(apply_fields_to_ics(PLAIN, &no_uid).is_none());
    }

    #[test]
    fn an_unbalanced_object_is_tolerated_the_way_the_server_tolerates_it() {
        // caldav-rs completes an unclosed BEGIN at EOF rather than refusing
        // the object; this has to agree about what it says.
        let ics = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:odd\r\n\
DTSTART:20260105T090000Z\r\nSUMMARY:Odd\r\n";
        let f = fields_from_ics(ics).unwrap();
        assert_eq!(f.uid, "odd");
        // There is no END:VEVENT to rewrite into, though, so writing refuses
        // rather than guessing where the component was meant to stop.
        assert!(apply_fields_to_ics(ics, &f).is_none());
    }

    #[test]
    fn escaping_is_the_exact_inverse_of_unescaping() {
        for original in [
            "plain",
            "a, b; c",
            "line\nbreak",
            "back\\slash",
            "all\\ of\nthem, at; once",
            "",
            "é—ü",
        ] {
            assert_eq!(unescape(&escape(original)), original, "{original:?}");
        }
    }

    #[test]
    fn an_all_day_span_is_a_whole_number_of_days() {
        let ics = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:week\r\n\
DTSTART;VALUE=DATE:20260105\r\nDTEND;VALUE=DATE:20260112\r\nSUMMARY:Away\r\n\
END:VEVENT\r\nEND:VCALENDAR\r\n";
        let f = fields_from_ics(ics).unwrap();
        assert_eq!(f.end.unwrap() - f.start, Duration::days(7));
        let out = apply_fields_to_ics(ics, &f).unwrap();
        assert_eq!(fields_from_ics(&out).unwrap(), f);
    }
}
