//! Markers on the chart.

use jiff::Zoned;
use serde::Serialize;

use crate::clock::Show as _;
use crate::model::Marker;

/// A marker as chart-app.js draws it. The id gives each marker a colour
/// that stays put as the range changes.
#[derive(Clone, Debug, Serialize)]
pub struct Point {
    pub id: i64,
    pub x: i64,
    pub date: String,
    pub note: String,
}

/// The markers on the days [from, until] touch. A marker is a date, so whole
/// days are compared: a marker on the first visible reading's day sits at
/// midnight, before the reading, and still belongs on the chart.
pub fn visible(markers: &[Marker], from: &Zoned, until: &Zoned) -> Vec<Point> {
    let (Ok(start), Ok(end)) = (from.start_of_day(), until.end_of_day()) else {
        return Vec::new();
    };
    markers
        .iter()
        .filter(|m| m.date >= start && m.date <= end)
        .map(|m| Point {
            id: m.id,
            x: m.date.ms(),
            date: m.date.date_label(),
            note: m.note.clone(),
        })
        .collect()
}

/// The one marker to show where there is room for one.
#[derive(Clone, Debug, PartialEq)]
pub struct Now {
    pub note: String,
    /// "today", "tomorrow", "in 12 days", or the date of one gone by.
    pub when: String,
}

/// The next one, or with nothing to come, the last.
pub fn now(markers: &[Marker], now: &Zoned) -> Option<Now> {
    let today = now.date();
    let day = |m: &Marker| m.date.date();
    let next = markers
        .iter()
        .filter(|m| day(m) >= today)
        .min_by_key(|m| day(m));
    let marker = next.or_else(|| markers.iter().max_by_key(|m| day(m)))?;
    let date = day(marker);
    let when = match (date - today).get_days() {
        0 => "today".into(),
        1 => "tomorrow".into(),
        days if days > 1 => format!("in {days} days"),
        _ if date.year() == today.year() => date.strftime("%-d %b").to_string(),
        _ => date.strftime("%-d %b %Y").to_string(),
    };
    Some(Now {
        note: marker.note.clone(),
        when,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testsupport::{at, marker};

    #[test]
    fn now_is_the_next_one_or_else_the_last() {
        let at_noon = at("2026-08-16 12:00");
        let all = [
            marker(1, "2027-01-20", "later"),
            marker(2, "2026-09-16", "next"),
            marker(3, "2026-08-02", "last"),
            marker(4, "2025-12-05", "first"),
        ];
        let show =
            |markers: &[Marker]| now(markers, &at_noon).map(|n| format!("{} {}", n.note, n.when));
        assert_eq!(show(&all).unwrap(), "next in 31 days");
        assert_eq!(show(&all[2..]).unwrap(), "last 2 Aug");
        assert_eq!(show(&all[3..]).unwrap(), "first 5 Dec 2025");
        assert_eq!(show(&[marker(1, "2026-08-16", "a")]).unwrap(), "a today");
        assert_eq!(show(&[marker(1, "2026-08-17", "a")]).unwrap(), "a tomorrow");
        assert_eq!(show(&[]), None);
    }

    #[test]
    fn visible_compares_whole_days() {
        let markers = [
            marker(1, "2026-08-01", "before"),
            marker(2, "2026-08-10", "inside"),
            marker(3, "2026-08-20", "after"),
        ];
        let notes = |from, until| -> Vec<String> {
            visible(&markers, &at(from), &at(until))
                .into_iter()
                .map(|p| p.note)
                .collect()
        };
        assert_eq!(notes("2026-08-05 07:00", "2026-08-15 21:00"), ["inside"]);
        // On the same day as the first or last reading.
        assert_eq!(notes("2026-08-10 07:30", "2026-08-15 21:00"), ["inside"]);
        assert_eq!(notes("2026-08-05 07:00", "2026-08-10 07:30"), ["inside"]);
        assert!(notes("2026-09-01 07:00", "2026-09-30 21:00").is_empty());
        let p = &visible(&markers, &at("2026-08-05 07:00"), &at("2026-08-15 21:00"))[0];
        assert_eq!((p.id, p.date.as_str()), (2, "Aug 10, 2026"));
    }
}
