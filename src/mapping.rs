//! iCalendar <-> the five fields Notion holds.
//!
//! Pure functions on purpose: this is where a wrong answer is silent -- an
//! event an hour out, a date that lost its timezone -- so it has to be
//! testable without a network or a database anywhere near it.

#![allow(unused)]

use crate::types::EventFields;

/// Not implemented yet.
pub fn fields_from_ics(_ics: &str) -> Option<EventFields> {
    todo!("stage G3")
}

/// Rewrites the fields Notion owns *into the original iCalendar*, rather than
/// building a new one from the fields. Building fresh would drop RRULE,
/// VALARM and every X- property the client put there.
pub fn apply_fields_to_ics(_original: &str, _fields: &EventFields) -> Option<String> {
    todo!("stage G5")
}
