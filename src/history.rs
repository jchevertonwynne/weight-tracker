//! The History tab: every weigh-in, with its change from the reading it pairs
//! with, filtered by period and date range.

use jiff::Zoned;

use crate::clock::Show as _;
use crate::model::{Grams, Period};
use crate::timeline::Timeline;
use crate::timerange::Window;

#[derive(Clone, Debug)]
pub struct Row {
    pub id: i64,
    pub recorded_at: Zoned,
    pub period: Period,
    pub period_override: Option<Period>,
    pub weight: Grams,
    /// On a morning: the change from the evening before.
    pub overnight: Option<Grams>,
    /// On an evening: the change from that day's morning.
    pub daily: Option<Grams>,
}

impl Row {
    /// The period select's value: "" for "follow the clock".
    pub fn override_value(&self) -> &'static str {
        self.period_override.map_or("", Period::as_str)
    }
}

/// Every entry as a row, newest first. Rows are built from the whole
/// timeline and only then filtered, so a row keeps its change even when the
/// reading it pairs with is filtered out.
pub fn rows(timeline: &Timeline) -> Vec<Row> {
    timeline
        .entries()
        .iter()
        .rev()
        .map(|e| Row {
            id: e.id,
            recorded_at: e.recorded_at.clone(),
            period: e.period(),
            period_override: e.period_override,
            weight: e.weight,
            overnight: timeline.overnight(e.id),
            daily: timeline.daily(e.id),
        })
        .collect()
}

pub fn filter(rows: Vec<Row>, period: Option<Period>, window: &Window) -> Vec<Row> {
    rows.into_iter()
        .filter(|r| period.is_none_or(|p| r.period == p))
        .filter(|r| window.contains(&r.recorded_at))
        .collect()
}

/// One line of the History tab.
#[derive(Clone, Debug)]
pub struct Day {
    /// "Today", "Yesterday" or "Sun 2 Aug".
    pub label: String,
    /// Usually one of each, in the order they were taken.
    pub mornings: Vec<Row>,
    pub evenings: Vec<Row>,
}

impl Day {
    pub fn columns(&self) -> [&[Row]; 2] {
        [&self.mornings, &self.evenings]
    }
}

/// `rows`, newest first, a day to a line.
pub fn days(rows: Vec<Row>, now: &Zoned) -> Vec<Day> {
    let date = |t: &Zoned| t.with_time_zone(now.time_zone().clone()).date();
    let mut days: Vec<(jiff::civil::Date, Day)> = Vec::new();
    for row in rows {
        let on = date(&row.recorded_at);
        if days.last().is_none_or(|(last, _)| *last != on) {
            let label = if on == now.date() {
                "Today".into()
            } else if now.date().yesterday().ok() == Some(on) {
                "Yesterday".into()
            } else {
                row.recorded_at
                    .with_time_zone(now.time_zone().clone())
                    .day_label(now)
            };
            let day = Day {
                label,
                mornings: vec![],
                evenings: vec![],
            };
            days.push((on, day));
        }
        let (_, day) = days.last_mut().expect("just pushed");
        match row.period {
            Period::Morning => day.mornings.insert(0, row),
            Period::Evening => day.evenings.insert(0, row),
        }
    }
    days.into_iter().map(|(_, day)| day).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testsupport::{at, entry};

    #[test]
    fn rows_carry_their_changes() {
        let t = Timeline::new(&[
            entry(1, "2026-08-15 21:00", 83.1),
            entry(2, "2026-08-16 07:15", 82.04),
            entry(3, "2026-08-16 21:00", 82.7),
        ]);
        let rows = rows(&t);
        assert_eq!(
            rows.iter().map(|r| r.id).collect::<Vec<_>>(),
            [3, 2, 1],
            "newest first"
        );
        let morning = &rows[1];
        assert_eq!(morning.period, Period::Morning);
        assert_eq!(morning.weight.to_string(), "82.0");
        assert_eq!(morning.weight.input(), "82.04");
        assert_eq!(
            morning.overnight.map(|g| g.delta().to_string()),
            Some("-1.1 kg".into())
        );
        assert_eq!(rows[0].daily, Some(Grams(660)));
        assert_eq!((rows[2].overnight, rows[2].daily), (None, None));
    }

    #[test]
    fn a_line_is_a_day() {
        let t = Timeline::new(&[
            entry(1, "2025-08-15 07:30", 83.1),
            entry(2, "2026-09-18 21:00", 82.0),
            entry(3, "2026-09-19 07:10", 81.9),
            entry(4, "2026-09-19 08:00", 81.8),
            entry(5, "2026-09-19 23:50", 81.4),
            entry(6, "2026-09-20 08:12", 81.0),
        ]);
        let ids = |rows: &[Row]| rows.iter().map(|r| r.id).collect::<Vec<_>>();
        let days: Vec<_> = days(rows(&t), &at("2026-09-20 21:30"))
            .into_iter()
            .map(|d| (d.label.clone(), ids(&d.mornings), ids(&d.evenings)))
            .collect();
        assert_eq!(
            days,
            [
                ("Today".to_string(), vec![6], vec![]),
                ("Yesterday".to_string(), vec![3, 4], vec![5]),
                ("Fri 18 Sep".to_string(), vec![], vec![2]),
                ("Fri 15 Aug 2025".to_string(), vec![1], vec![]),
            ]
        );
    }

    #[test]
    fn filtering_keeps_changes_whose_partner_is_filtered_out() {
        let t = Timeline::new(&[
            entry(1, "2026-08-15 21:00", 83.1),
            entry(2, "2026-08-16 07:15", 82.0),
        ]);
        let all = rows(&t);
        let mornings = filter(all.clone(), Some(Period::Morning), &Window::default());
        assert_eq!(mornings.len(), 1);
        assert_eq!(mornings[0].overnight, Some(Grams(-1100)));
        let window = Window {
            from: Some(at("2026-08-16 00:00")),
            until: None,
        };
        assert_eq!(filter(all, None, &window).len(), 1);
    }
}
