/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::ops::Range;

#[derive(Clone, Copy, JSTraceable, MallocSizeOf)]
pub(super) enum TemporalKind {
    Date,
    Time,
    DatetimeLocal,
}

#[derive(Debug, PartialEq)]
pub(super) enum TemporalReaction {
    /// Includes Tab at either boundary: let normal focus traversal run.
    Unhandled,
    Navigate,
    Edit,
}

const MONTH: usize = 0;
const DAY: usize = 1;
const YEAR: usize = 2;
const HOUR: usize = 3;
const MINUTE: usize = 4;
const PERIOD: usize = 5;
const PLACEHOLDERS: [&str; 6] = ["mm", "dd", "yyyy", "--", "--", "--"];

#[derive(JSTraceable, MallocSizeOf)]
pub(super) struct TemporalEditor {
    kind: TemporalKind,
    parts: [String; 6],
    // Preserve any seconds and fractional seconds supplied by script.
    seconds: String,
    active: usize,
    appending: bool,
}

impl TemporalKind {
    fn fields(self) -> Range<usize> {
        match self {
            Self::Date => MONTH..HOUR,
            Self::Time => HOUR..PERIOD + 1,
            Self::DatetimeLocal => MONTH..PERIOD + 1,
        }
    }
}

impl TemporalEditor {
    /// Start from the control's sanitized HTML value, not its rendered text.
    pub(super) fn new(kind: TemporalKind, value: &str) -> Self {
        let (date, time) = match kind {
            TemporalKind::Date => (value, ""),
            TemporalKind::Time => ("", value),
            TemporalKind::DatetimeLocal => value.split_once('T').unwrap_or_default(),
        };
        let mut parts: [String; 6] = Default::default();
        if let Some((year, rest)) = date.split_once('-')
            && let Some((month, day)) = rest.split_once('-')
        {
            parts[MONTH] = month.into();
            parts[DAY] = day.into();
            parts[YEAR] = year.into();
        }
        let mut seconds = String::new();
        if let Some((hour, rest)) = time.split_once(':')
            && let Ok(hour @ 0..=23) = hour.parse::<u8>()
            && let Some((minute, suffix)) = rest.split_at_checked(2)
        {
            parts[HOUR] = format!("{:02}", (hour + 11) % 12 + 1);
            parts[MINUTE] = minute.into();
            parts[PERIOD] = if hour < 12 { "AM" } else { "PM" }.into();
            seconds = suffix.into();
        }
        Self {
            kind,
            parts,
            seconds,
            active: kind.fields().start,
            appending: false,
        }
    }

    pub(super) fn has_input(&self) -> bool {
        self.parts.iter().any(|part| !part.is_empty())
    }

    pub(super) fn handle_key(&mut self, key: &str, shift: bool) -> TemporalReaction {
        let part = &mut self.parts[self.active];
        match key {
            "Tab" => {
                let next = self.active.wrapping_add_signed(if shift { -1 } else { 1 });
                if !self.kind.fields().contains(&next) {
                    return TemporalReaction::Unhandled;
                }
                self.active = next;
                self.appending = false;
                return TemporalReaction::Navigate;
            },
            "Backspace" | "Delete" => {
                if part.is_empty() {
                    return TemporalReaction::Unhandled;
                }
                part.clear();
                self.appending = false;
            },
            "a" | "A" | "p" | "P" if self.active == PERIOD => {
                *part = if matches!(key, "a" | "A") { "AM" } else { "PM" }.into();
            },
            _ if self.active != PERIOD && matches!(key.as_bytes(), [b'0'..=b'9']) => {
                if !self.appending {
                    part.clear();
                }
                part.push_str(key);
                self.appending = part.len() < PLACEHOLDERS[self.active].len();
            },
            _ => return TemporalReaction::Unhandled,
        }
        TemporalReaction::Edit
    }

    /// Empty for partial input. Pass a complete candidate through the input
    /// type's sanitize_value before publishing, including for calendar checks.
    pub(super) fn candidate(&self) -> String {
        let [month, day, year, hour, minute, period] = &self.parts;
        let fields = self.kind.fields();
        if self.parts[fields.clone()].iter().any(String::is_empty)
            || (fields.contains(&YEAR) && year.len() < 4)
        {
            return String::new();
        }
        let mut value = String::new();
        if fields.contains(&YEAR) {
            value = format!("{year}-{month:0>2}-{day:0>2}");
        }
        if fields.contains(&HOUR) {
            let Ok(hour @ 1..=12) = hour.parse::<u8>() else {
                return String::new();
            };
            let hour = hour % 12 + if period == "PM" { 12 } else { 0 };
            if !value.is_empty() {
                value.push('T');
            }
            value.push_str(&format!("{hour:02}:{minute:0>2}{}", self.seconds));
        }
        value
    }

    /// US display text and the selected segment's half-open byte range.
    pub(super) fn display(&self) -> (String, Range<usize>) {
        let mut text = String::new();
        let mut selection = 0..0;
        for field in self.kind.fields() {
            if !text.is_empty() {
                text.push_str(match field {
                    DAY | YEAR => "/",
                    MINUTE => ":",
                    _ => " ",
                });
            }
            let start = text.len();
            let part = &self.parts[field];
            if part.is_empty() {
                text.push_str(PLACEHOLDERS[field]);
            } else {
                let width = PLACEHOLDERS[field].len();
                text.push_str(&format!("{part:0>width$}"));
            }
            if field == self.active {
                selection = start..text.len();
            }
            if field == MINUTE {
                text.push_str(&self.seconds);
            }
        }
        (text, selection)
    }
}

#[cfg(test)]
mod tests {
    use super::TemporalKind::{Date, DatetimeLocal, Time};
    use super::TemporalReaction::{Edit, Navigate, Unhandled};
    use super::*;

    #[test]
    fn partial_date_and_navigation() {
        let mut editor = TemporalEditor::new(Date, "");
        assert_eq!(editor.handle_key("Tab", true), Unhandled);
        assert_eq!(editor.handle_key("9", false), Edit);
        assert_eq!(editor.handle_key("Tab", false), Navigate);
        assert_eq!(editor.display(), ("09/dd/yyyy".into(), 3..5));
        for key in ["2", "7", "Tab", "2", "0", "3"] {
            editor.handle_key(key, false);
            assert_eq!(editor.candidate(), "");
        }
        editor.handle_key("6", false);
        assert_eq!(editor.candidate(), "2036-09-27");
        assert_eq!(editor.handle_key("Tab", false), Unhandled);
        assert_eq!(editor.handle_key("Tab", true), Navigate);
        assert_eq!(editor.handle_key("Backspace", false), Edit);
        assert_eq!(editor.candidate(), "");
        assert_eq!(editor.display(), ("09/dd/2036".into(), 3..5));
    }

    #[test]
    fn midnight_and_noon() {
        let mut editor = TemporalEditor::new(Time, "");
        for key in ["1", "2", "Tab", "5", "Tab"] {
            editor.handle_key(key, false);
        }
        assert_eq!(editor.candidate(), "");
        editor.handle_key("a", false);
        assert_eq!(editor.candidate(), "00:05");
        editor.handle_key("P", true);
        assert_eq!(editor.candidate(), "12:05");
        assert_eq!(editor.handle_key("Delete", false), Edit);
        assert_eq!(editor.candidate(), "");
    }

    #[test]
    fn replacing_a_segment_preserves_time_precision() {
        let mut editor = TemporalEditor::new(DatetimeLocal, "2032-11-08T16:32:05.25");
        assert_eq!(editor.display(), ("11/08/2032 04:32:05.25 PM".into(), 0..2));
        editor.handle_key("3", false);
        assert_eq!(editor.candidate(), "2032-03-08T16:32:05.25");
    }
}
