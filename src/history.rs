//! The History tab: every weigh-in, with its change from the reading it pairs
//! with, filtered by period and date range.

use std::collections::BTreeMap;

use jiff::civil::{Date, Time, time};
use jiff::{ToSpan as _, Zoned};

use crate::model::{Entry, Grams, Period};
use crate::timeline::{Timeline, logical_date};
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

/// One line of the History tab.
#[derive(Clone, Debug)]
pub struct Day {
    /// As a reading late that night counts: until 4am it is still the day
    /// before.
    pub date: Date,
    /// "Today", "Yesterday" or "Sun 2 Aug".
    pub label: String,
    /// A cell for each period shown, morning first.
    pub cells: Vec<Cell>,
}

#[derive(Clone, Debug)]
pub struct Cell {
    pub period: Period,
    /// Usually one, in the order they were taken.
    pub rows: Vec<Row>,
    /// "07:15", to offer when adding what is missing: when the last one of
    /// this period was taken. None when there is nothing to add.
    pub add_at: Option<String>,
}

/// The longest run of days with nothing logged that still gets lines, to add
/// to. Someone back after a month is not shown thirty empty ones.
const GAP_SHOWN: usize = 7;

/// `rows`, newest first, a day to a line: those with a reading in `window`,
/// whole, and just `period` if there is one. `edit` is for someone who can add
/// what is missing, who gets lines for the odd day missed too.
pub fn days(
    rows: Vec<Row>,
    period: Option<Period>,
    window: &Window,
    now: &Zoned,
    edit: bool,
) -> Vec<Day> {
    let today = logical_date(now);
    let mut by_date: BTreeMap<Date, Vec<Row>> = BTreeMap::new();
    let usual = |p: Period| {
        rows.iter()
            .find(|r| Period::at(&r.recorded_at) == p)
            .map(|r| r.recorded_at.time())
            .unwrap_or(match p {
                Period::Morning => time(8, 0, 0, 0),
                Period::Evening => time(22, 0, 0, 0),
            })
    };
    let usual = [Period::Morning, Period::Evening].map(|p| (p, usual(p)));
    for row in rows {
        let at = row.recorded_at.with_time_zone(now.time_zone().clone());
        by_date.entry(logical_date(&at)).or_default().push(row);
    }
    if edit && let Some((&newest, _)) = by_date.last_key_value() {
        let dates: Vec<Date> = by_date.keys().copied().chain([today.max(newest)]).collect();
        for pair in dates.windows(2) {
            let missed = pair[0].series(1.day()).skip(1);
            let missed: Vec<Date> = missed.take_while(|d| *d <= pair[1]).collect();
            if missed.len() <= GAP_SHOWN + 1 {
                for date in missed {
                    by_date.entry(date).or_default();
                }
            }
        }
    }
    let shown = |(date, rows): &(Date, Vec<Row>)| {
        // One with nothing in it is where its middle is.
        let noon = date.at(12, 0, 0, 0).to_zoned(now.time_zone().clone());
        rows.iter().any(|r| window.contains(&r.recorded_at))
            || rows.is_empty() && noon.is_ok_and(|n| window.contains(&n.min(now.clone())))
    };
    by_date
        .into_iter()
        .rev()
        .filter(shown)
        .map(|(date, rows)| {
            let cells = usual
                .iter()
                .filter(|(p, _)| period.is_none_or(|only| only == *p))
                .map(|&(p, usual)| {
                    // Newest first, as they came.
                    let rows: Vec<Row> = rows
                        .iter()
                        .rev()
                        .filter(|r| r.period == p)
                        .cloned()
                        .collect();
                    let add_at = (edit && rows.is_empty())
                        .then(|| time_to_offer(date, p, usual, now))
                        .flatten()
                        .map(|t| t.strftime("%H:%M").to_string());
                    Cell {
                        period: p,
                        rows,
                        add_at,
                    }
                })
                .collect();
            Day {
                date,
                label: label(date, today),
                cells,
            }
        })
        .collect()
}

/// A deleted weigh-in, to put back.
#[derive(Clone, Debug)]
pub struct Deleted {
    pub id: i64,
    pub weight: Grams,
    /// "Sun 2 Aug, evening", as the line it was on.
    pub when: String,
}

impl Deleted {
    pub fn new(e: Entry, now: &Zoned) -> Deleted {
        let at = e.recorded_at.with_time_zone(now.time_zone().clone());
        let day = label(logical_date(&at), logical_date(now));
        Deleted {
            id: e.id,
            weight: e.weight,
            when: format!("{day}, {}", e.period()),
        }
    }
}

/// `usual` on any day gone by. Today it may not have come round yet: then it is
/// now, or nothing if that is not the period.
fn time_to_offer(date: Date, period: Period, usual: Time, now: &Zoned) -> Option<Time> {
    let on = match usual.hour() < 4 {
        true => date.tomorrow().ok()?,
        false => date,
    };
    let at = on
        .to_datetime(usual)
        .to_zoned(now.time_zone().clone())
        .ok()?;
    if at <= *now {
        Some(usual)
    } else {
        (logical_date(now) == date && Period::at(now) == period).then(|| now.time())
    }
}

fn label(date: Date, today: Date) -> String {
    if date == today {
        "Today".into()
    } else if today.yesterday().ok() == Some(date) {
        "Yesterday".into()
    } else if date.year() == today.year() {
        date.strftime("%a %-d %b").to_string()
    } else {
        date.strftime("%a %-d %b %Y").to_string()
    }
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

    /// Each line as "label: ids | ids", with "+07:15" where one can be added.
    fn lines(days: Vec<Day>) -> Vec<String> {
        days.iter()
            .map(|d| {
                let cells = d.cells.iter().map(|c| match &c.add_at {
                    Some(at) => format!("+{at}"),
                    None => {
                        let ids: Vec<_> = c.rows.iter().map(|r| r.id.to_string()).collect();
                        ids.join(" ")
                    }
                });
                format!("{}: {}", d.label, cells.collect::<Vec<_>>().join(" | "))
            })
            .collect()
    }

    #[test]
    fn a_line_is_a_day() {
        let t = Timeline::new(&[
            entry(1, "2025-08-15 07:30", 83.1),
            entry(2, "2026-09-19 00:30", 82.0), // still the night of the 18th
            entry(3, "2026-09-19 07:10", 81.9),
            entry(4, "2026-09-19 08:00", 81.8),
            entry(5, "2026-09-19 23:50", 81.4),
            entry(6, "2026-09-20 08:12", 81.0),
        ]);
        let any = Window::default();
        let see = |now, edit| lines(days(rows(&t), None, &any, &at(now), edit));
        assert_eq!(
            see("2026-09-20 21:30", false),
            [
                "Today: 6 | ",
                "Yesterday: 3 4 | 5",
                "Fri 18 Sep:  | 2",
                "Fri 15 Aug 2025: 1 | ",
            ]
        );
        // After midnight it is still that night.
        assert_eq!(see("2026-09-21 00:30", false)[0], "Today: 6 | ");
        assert_eq!(see("2026-09-21 04:00", false)[0], "Yesterday: 6 | ");
    }

    #[test]
    fn what_is_missing_can_be_added() {
        let t = Timeline::new(&[
            entry(1, "2026-08-01 07:30", 83.1),
            entry(2, "2026-09-16 09:15", 82.0),
            entry(3, "2026-09-19 00:16", 81.9),
        ]);
        let any = Window::default();
        let see = |now, period| lines(days(rows(&t), period, &any, &at(now), true));
        assert_eq!(
            see("2026-09-19 10:00", None),
            [
                // The evening has not come yet.
                "Today: +09:15 | ",
                "Yesterday: +09:15 | 3",
                "Thu 17 Sep: +09:15 | +00:16",
                "Wed 16 Sep: 2 | +00:16",
                // Not the six weeks between.
                "Sat 1 Aug: 1 | +00:16",
            ]
        );
        // Before the usual time, now.
        assert_eq!(see("2026-09-19 08:00", None)[0], "Today: +08:00 | ");
        assert_eq!(see("2026-09-19 22:00", None)[0], "Today: +09:15 | +22:00");
        // One period alone, with its own gaps.
        assert_eq!(
            see("2026-09-19 10:00", Some(Period::Morning))[..2],
            ["Today: +09:15", "Yesterday: +09:15"]
        );
        // Nothing to add to for someone who only looks, or with nothing yet.
        let look = lines(days(rows(&t), None, &any, &at("2026-09-19 10:00"), false));
        assert_eq!(look.len(), 3);
        assert!(look.iter().all(|l| !l.contains('+')));
        assert!(days(vec![], None, &any, &at("2026-09-19 10:00"), true).is_empty());
    }

    #[test]
    fn a_day_in_range_is_shown_whole() {
        let t = Timeline::new(&[
            entry(1, "2026-08-14 07:15", 83.0),
            entry(2, "2026-08-15 07:15", 82.4),
            entry(3, "2026-08-15 21:00", 83.1),
            entry(4, "2026-08-17 07:15", 82.0),
        ]);
        let window = Window {
            from: Some(at("2026-08-15 12:00")),
            until: Some(at("2026-08-17 12:00")),
        };
        let now = at("2026-08-20 12:00");
        // Else its morning would look missing.
        assert_eq!(
            lines(days(rows(&t), None, &window, &now, true)),
            [
                "Mon 17 Aug: 4 | +21:00",
                "Sun 16 Aug: +07:15 | +21:00",
                "Sat 15 Aug: 2 | 3"
            ]
        );
    }
}
