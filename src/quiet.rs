//! Noticing when somebody who weighs in has stopped, and telling whoever
//! looks after them, or them. Accounts knows who that is and whether they want
//! to hear it; this only says that it has happened, once each time it does.

use std::time::Duration;

use anyhow::Result;
use homelab::account::Accounts;
use jiff::Zoned;

use crate::clients::QUIET_DAYS;
use crate::db::{Db, Lapsed};
use crate::timeline::logical_date;

pub const CLIENT: &str = "client-quiet";
pub const SELF: &str = "self-quiet";

const LOOK_EVERY: Duration = Duration::from_secs(15 * 60);
/// Nobody wants to hear it at night.
const HOURS: std::ops::Range<i8> = 9..21;
/// Somebody who stopped longer ago than this has stopped, and it is not news.
const GONE_DAYS: i32 = 14;

/// Runs for the life of the process.
pub fn spawn(db: Db, accounts: Accounts) {
    tokio::spawn(async move {
        loop {
            let done = async {
                for (who, days) in newly_quiet(&db, &Zoned::now()).await? {
                    tell(&accounts, &who.owner, days).await?;
                    // Only now, so that whoever it failed for is tried again.
                    db.told_quiet(who).await?;
                }
                Ok::<_, anyhow::Error>(())
            };
            if let Err(err) = done.await {
                tracing::warn!(
                    error = format!("{err:#}"),
                    "telling people who has gone quiet"
                );
            }
            tokio::time::sleep(LOOK_EVERY).await;
        }
    });
}

async fn tell(accounts: &Accounts, owner: &str, days: i32) -> Result<()> {
    let body = "Tap to see their weigh-ins.";
    let title = format!("{{name}} hasn't weighed in for {days} days");
    let path = format!("/u/{owner}");
    accounts.notify(CLIENT, owner, &title, body, &path).await?;
    let title = format!("You haven't weighed in for {days} days");
    accounts
        .notify(SELF, owner, &title, "Tap to log one.", "/")
        .await
}

/// Everyone who has stopped and has not been told of, and for how many days.
async fn newly_quiet(db: &Db, now: &Zoned) -> Result<Vec<(Lapsed, i32)>> {
    if !HOURS.contains(&now.hour()) {
        return Ok(vec![]);
    }
    let days = |who: &Lapsed| {
        let last = logical_date(&who.last.with_time_zone(now.time_zone().clone()));
        (logical_date(now) - last).get_days()
    };
    let all = db.last_weigh_ins(now).await?.into_iter();
    Ok(all
        .map(|who| (days(&who), who))
        .filter(|(days, _)| (QUIET_DAYS..=GONE_DAYS).contains(days))
        .map(|(days, who)| (who, days))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::EntryFields;
    use crate::model::Grams;
    use crate::testsupport::at;

    #[tokio::test]
    async fn people_are_told_once_each_time_somebody_stops() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(dir.path().join("w.db")).unwrap();
        let weigh = async |who: &str, when: &str| {
            let fields = EntryFields {
                recorded_at: at(when),
                weight: Grams(80_000),
                period_override: None,
            };
            db.book(who).add_entry(fields, &at(when)).await.unwrap()
        };
        let told = async |now: &str| {
            let mut told = vec![];
            for (who, days) in newly_quiet(&db, &at(now)).await.unwrap() {
                told.push(format!("{} {days}", who.owner));
                db.told_quiet(who).await.unwrap();
            }
            told
        };
        weigh("sam", "2026-08-01 07:00").await;
        weigh("sam", "2026-08-10 07:00").await;
        weigh("alex", "2026-08-11 07:00").await;
        weigh("long gone", "2026-07-01 07:00").await;

        assert!(told("2026-08-12 12:00").await.is_empty());
        assert!(told("2026-08-13 08:59").await.is_empty(), "too early");
        // Until it is marked as told, as when accounts is down.
        let noon = at("2026-08-13 09:00");
        assert_eq!(newly_quiet(&db, &noon).await.unwrap().len(), 1);
        assert_eq!(told("2026-08-13 09:15").await, ["sam 3"]);
        assert!(told("2026-08-13 09:30").await.is_empty(), "told twice");
        assert_eq!(told("2026-08-14 09:00").await, ["alex 3"]);

        // Back, and off again.
        weigh("sam", "2026-08-15 07:00").await;
        assert!(told("2026-08-16 09:00").await.is_empty());
        assert_eq!(told("2026-08-18 09:00").await, ["sam 3"]);
        // Nothing is kept of somebody who has been deleted.
        db.forget(vec!["sam".into(), "alex".into()]).await.unwrap();
        assert!(told("2026-08-19 09:00").await.is_empty());
    }
}
