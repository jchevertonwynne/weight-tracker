//! Everyone a coach looks after on one page: when each last weighed in, how
//! their week compares, and the month in a line.

use jiff::Zoned;

use crate::model::{Entry, Goal, Grams, Period, current_goal};
use crate::summary::summary;
use crate::timeline::logical_date;

/// Someone who weighs in every day and has not for this long is worth a word.
pub const QUIET_DAYS: i32 = 3;

/// What the line covers, and the size it is drawn at.
const LINE_DAYS: i32 = 30;
const LINE: (f64, f64) = (100.0, 28.0);

#[derive(Clone, Debug)]
pub struct Client {
    pub name: String,
    pub href: String,
    pub last: Option<Last>,
    pub week: Option<Week>,
    /// The points of a line through a month of mornings, when there are enough
    /// to make one.
    pub line: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Last {
    pub weight: Grams,
    /// "today", "yesterday" or "5 days ago".
    pub when: String,
    pub quiet: bool,
}

#[derive(Clone, Debug)]
pub struct Week {
    pub average: f64,
    /// Since the week before.
    pub change: Option<Change>,
    /// The goal, and how far off it they are.
    pub goal: Option<(Grams, f64)>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Change {
    pub kg: f64,
    /// Whether that is towards their goal. None without one, when nobody has
    /// said which way is good, and for a change too small to show.
    pub good: Option<bool>,
}

pub fn client(
    name: String,
    href: String,
    entries: &[Entry],
    goals: &[Goal],
    now: &Zoned,
) -> Client {
    let today = logical_date(now);
    // By the day it counts towards, as the history has it.
    let ago = |e: &Entry| {
        let day = logical_date(&e.recorded_at.with_time_zone(now.time_zone().clone()));
        (today - day).get_days()
    };
    let last = entries
        .iter()
        .filter(|e| e.recorded_at <= *now)
        .max_by_key(|e| e.recorded_at.timestamp())
        .map(|e| {
            let days = ago(e);
            Last {
                weight: e.weight,
                when: match days {
                    0 => "today".into(),
                    1 => "yesterday".into(),
                    n => format!("{n} days ago"),
                },
                quiet: days >= QUIET_DAYS,
            }
        });
    let week = summary(entries, goals, now).week.map(|w| {
        let goal = current_goal(goals, now).map(|g| g.weight);
        Week {
            average: w.average,
            change: w.last_week.map(|before| {
                let kg = w.average - before;
                let closer = |g: Grams| (w.average - g.kg()).abs() < (before - g.kg()).abs();
                Change {
                    kg,
                    good: goal.filter(|_| kg.abs() >= 0.05).map(closer),
                }
            }),
            goal: goal.map(|g| (g, (w.average - g.kg()).abs())),
        }
    });
    let mut month: Vec<(i32, f64)> = entries
        .iter()
        .filter(|e| e.period() == Period::Morning)
        .map(|e| (LINE_DAYS - ago(e), e.weight.kg()))
        .filter(|(x, _)| (0..=LINE_DAYS).contains(x))
        .collect();
    month.sort_by_key(|(x, _)| *x);
    Client {
        name,
        href,
        last,
        week,
        line: line(&month),
    }
}

fn line(points: &[(i32, f64)]) -> Option<String> {
    if points.len() < 3 {
        return None;
    }
    let weights = || points.iter().map(|(_, kg)| *kg);
    let low = weights().fold(f64::INFINITY, f64::min);
    let high = weights().fold(f64::NEG_INFINITY, f64::max);
    // At least a kilogram from top to bottom, or a steady week looks wild.
    let span = (high - low).max(1.0);
    let middle = (high + low) / 2.0;
    let (width, height) = LINE;
    let point = |(x, kg): &(i32, f64)| {
        let x = f64::from(*x) / f64::from(LINE_DAYS) * width;
        let y = height * (0.5 - (kg - middle) / span);
        format!("{x:.1},{y:.1}")
    };
    Some(points.iter().map(point).collect::<Vec<_>>().join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testsupport::{at, entry, goal, nearly_equal};

    fn see(entries: &[Entry], goals: &[Goal], now: &str) -> Client {
        client("Sam".into(), "/u/sam".into(), entries, goals, &at(now))
    }

    #[test]
    fn when_they_last_weighed_in() {
        let e = [
            entry(1, "2026-08-10 07:00", 82.0),
            entry(2, "2026-08-12 00:30", 83.0), // the night of the 11th
        ];
        let last = |now| see(&e, &[], now).last.unwrap();
        let is = |when: &str, quiet| Last {
            weight: Grams(83000),
            when: when.into(),
            quiet,
        };
        assert_eq!(last("2026-08-12 01:00"), is("today", false));
        assert_eq!(last("2026-08-12 09:00"), is("yesterday", false));
        assert_eq!(last("2026-08-13 09:00"), is("2 days ago", false));
        assert_eq!(last("2026-08-14 09:00"), is("3 days ago", true));
        assert!(see(&[], &[], "2026-08-12 01:00").last.is_none());
    }

    #[test]
    fn a_change_is_good_when_it_is_towards_the_goal() {
        let e = [
            entry(1, "2026-08-06 07:00", 80.0),
            entry(2, "2026-08-15 07:00", 81.0),
        ];
        let change = |goals: &[Goal]| {
            let week = see(&e, goals, "2026-08-16 12:00").week.unwrap();
            assert!(nearly_equal(week.change.as_ref().unwrap().kg, 1.0));
            week.change.unwrap().good
        };
        assert_eq!(change(&[]), None);
        assert_eq!(change(&[goal(1, 85.0, "2026-08-01")]), Some(true));
        assert_eq!(change(&[goal(1, 78.0, "2026-08-01")]), Some(false));
    }

    #[test]
    fn a_month_of_mornings_makes_a_line() {
        let e = [
            entry(1, "2026-07-01 07:00", 99.0), // before it
            entry(2, "2026-07-17 07:00", 84.0),
            entry(3, "2026-08-01 07:00", 83.0),
            entry(4, "2026-08-01 21:00", 90.0), // an evening
            entry(5, "2026-08-16 07:00", 82.0),
        ];
        let c = see(&e, &[], "2026-08-16 12:00");
        assert_eq!(c.line.as_deref(), Some("0.0,0.0 50.0,14.0 100.0,28.0"));
        assert_eq!(see(&e[3..], &[], "2026-08-16 12:00").line, None);
        // A steady one is drawn level, not stretched to the edges.
        let e = [1, 2, 3].map(|n| entry(n, &format!("2026-08-1{n} 07:00"), 82.0));
        let line = see(&e, &[], "2026-08-16 12:00").line.unwrap();
        assert!(line.split(' ').all(|p| p.ends_with(",14.0")), "{line}");
    }
}
