//! Every route's handler.

use axum::extract::{Multipart, RawQuery, State};
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Serialize;

use super::Server;
use super::auth::{Clients, Mine, View};
use super::error::{Error, Id, Result, bad_request, found};
use super::form::Fields;
use super::pages::{self, html};
use crate::clock::Show as _;
use crate::importer::{self, Unit};
use crate::model::{Period, current_goal};
use crate::timeline::Timeline;
use crate::timerange::{Picker, Range};
use crate::{chart, clients, goals, history, markers, overnight, summary};

type S = State<Server>;

/// What someone who is not signed in sees.
pub async fn welcome() -> Result {
    html(&pages::Welcome)
}

pub async fn index(State(s): S, v: View, RawQuery(query): RawQuery) -> Result {
    let (entries, goal_list, markers) =
        tokio::try_join!(v.book.entries(), v.book.goals(), v.book.markers())?;
    let now = s.now();
    let timeline = Timeline::new(&entries);
    // Each picker's range is in the URL as `<param>`, `<param>_from` and
    // `<param>_until` — what static/app.js writes when a range is applied —
    // so a reload or a shared link shows the same view.
    let q = Fields::from_query(query.as_deref());
    let picker = |param: &'static str, default: &'static str| {
        let at = |suffix: &str| q.get(&format!("{param}{suffix}")).to_string();
        Picker::from_query(param, default, &at(""), &at("_from"), &at("_until"))
    };
    let (chart_range, history_range, overnight_range) = (
        picker("chart", "30"),
        picker("history", "all"),
        picker("overnight", "30"),
    );

    // Through each picker's own window, so the content is what the button
    // says. The chart is drawn by the browser from /chart, with the same
    // range.
    let nights = overnight::nights(&timeline, &overnight_range.window(&now));
    html(&pages::Index {
        account: pages::Account::new(&s, &v),
        edit: v.edit(),
        base: v.base.clone(),
        now_date: now.ymd(),
        now_time: now.hm(),
        days: history::days(
            history::rows(&timeline),
            None,
            &history_range.window(&now),
            &now,
            v.edit(),
        ),
        deleted: deleted(&v, &now).await?,
        goals: goals::rows(&goal_list, &now),
        goal_now: current_goal(&goal_list, &now).map(|g| g.weight),
        summary: summary::summary(&entries, &goal_list, &now),
        marker_now: markers::now(&markers, &now),
        markers,
        chart_range,
        history_range,
        overnight_range,
        stats: overnight::stats(&nights),
        nights,
    })
}

/// Every one of a coach's clients, by name.
pub async fn clients(State(s): S, all: Clients) -> Result {
    let now = s.now();
    let mut clients = Vec::new();
    for (person, book) in all.books {
        let (entries, goals) = tokio::try_join!(book.entries(), book.goals())?;
        let href = format!("/u/{}", person.id);
        clients.push(clients::client(person.name, href, &entries, &goals, &now));
    }
    clients.sort_by_key(|c| c.name.to_lowercase());
    html(&pages::Clients {
        account: pages::Account::of_everyone(&s, &all.caller),
        clients,
    })
}

pub async fn chart(State(s): S, v: View, RawQuery(query): RawQuery) -> Result {
    let q = Fields::from_query(query.as_deref());
    let (entries, goal_list, markers) =
        tokio::try_join!(v.book.entries(), v.book.goals(), v.book.markers())?;
    let range = Range::parse(or(q.get("range"), "30"), q.get("from"), q.get("until"));
    let data = chart::chart(
        &Timeline::new(&entries),
        &goal_list,
        &markers,
        chart::Series::parse(q.get("series")),
        &range,
        // The projection widens the axis, so unlike the raw and trend
        // toggles, which only hide datasets, it changes what is drawn.
        q.get("show-projection") == "on",
        &s.now(),
    );
    json(&data)
}

fn or<'a>(value: &'a str, default: &'a str) -> &'a str {
    if value.is_empty() { default } else { value }
}

fn json(data: &impl Serialize) -> Result {
    Ok((
        [(header::CONTENT_TYPE, "application/json")],
        serde_json::to_string(data)?,
    )
        .into_response())
}

pub async fn summary(State(s): S, v: View) -> Result {
    let (entries, goal_list) = tokio::try_join!(v.book.entries(), v.book.goals())?;
    html(&pages::SummaryCard {
        edit: v.edit(),
        summary: summary::summary(&entries, &goal_list, &s.now()),
    })
}

/// The Overnight tab's figures and table, for its range filter. The
/// calculator above them compares fixed timescales and is left alone.
pub async fn overnight(State(s): S, v: View, RawQuery(query): RawQuery) -> Result {
    let q = Fields::from_query(query.as_deref());
    let range = Range::parse(or(q.get("range"), "30"), q.get("from"), q.get("until"));
    let nights = overnight::nights(
        &Timeline::new(&v.book.entries().await?),
        &range.window(&s.now()),
    );
    html(&pages::OvernightContent {
        stats: overnight::stats(&nights),
        nights,
    })
}

pub async fn overnight_timescales(State(s): S, v: View) -> Result {
    let (entries, goal_list) = tokio::try_join!(v.book.entries(), v.book.goals())?;
    json(&overnight::timescales(
        &Timeline::new(&entries),
        &goal_list,
        &s.now(),
    ))
}

/// What there is to restore, for whoever may.
async fn deleted(v: &View, now: &jiff::Zoned) -> Result<Vec<history::Deleted>> {
    if !v.edit() {
        return Ok(vec![]);
    }
    let entries = v.book.deleted_entries(now).await?;
    Ok(entries
        .into_iter()
        .map(|e| history::Deleted::new(e, now))
        .collect())
}

/// The history list, filtered as the request's period and range say — which
/// is what the history filter sends, and what a change made with the list
/// open includes, so the list comes back the way it was being viewed.
async fn history(s: &Server, v: &View, method: &Method, fields: &Fields) -> Result {
    let now = s.now();
    let range = Range::parse(
        or(fields.get("range"), "all"),
        fields.get("from"),
        fields.get("until"),
    );
    let period = fields.get("period").parse::<Period>().ok();
    let rows = history::rows(&Timeline::new(&v.book.entries().await?));
    let mut res = html(&pages::EntriesList {
        edit: v.edit(),
        days: history::days(rows, period, &range.window(&now), &now, v.edit()),
        deleted: deleted(v, &now).await?,
    })?;
    // Only a change to the data redraws the summary and the charts; a plain
    // GET — a filter change, or the refresh that keeps "Today" current —
    // changes nothing they show.
    if *method != Method::GET {
        res.headers_mut()
            .insert("HX-Trigger", HeaderValue::from_static("entries-changed"));
    }
    Ok(res)
}

pub async fn entries(State(s): S, v: View, method: Method, fields: Fields) -> Result {
    history(&s, &v, &method, &fields).await
}

pub async fn add_entry(State(s): S, Mine(v): Mine, method: Method, fields: Fields) -> Result {
    v.book.add_entry(fields.entry()?, &s.now()).await?;
    history(&s, &v, &method, &fields).await
}

pub async fn update_entry(
    State(s): S,
    Mine(v): Mine,
    Id(id): Id,
    method: Method,
    fields: Fields,
) -> Result {
    let entry = fields.entry()?;
    found(v.book.update_entry(id, entry).await?)?;
    history(&s, &v, &method, &fields).await
}

pub async fn delete_entry(
    State(s): S,
    Mine(v): Mine,
    Id(id): Id,
    method: Method,
    fields: Fields,
) -> Result {
    found(v.book.delete_entry(id, &s.now()).await?)?;
    let mut res = history(&s, &v, &method, &fields).await?;
    // For static/app.js to offer it back.
    res.headers_mut().insert("X-Deleted-Entry", id.into());
    Ok(res)
}

pub async fn restore_entry(
    State(s): S,
    Mine(v): Mine,
    Id(id): Id,
    method: Method,
    fields: Fields,
) -> Result {
    found(v.book.restore_entry(id).await?)?;
    history(&s, &v, &method, &fields).await
}

/// What a weight opens to change it, in a dialog.
pub async fn edit_entry(Mine(v): Mine, Id(id): Id) -> Result {
    let row = history::rows(&Timeline::new(&v.book.entries().await?))
        .into_iter()
        .find(|r| r.id == id)
        .ok_or(Error::NotFound)?;
    html(&pages::EntryEdit { row })
}

/// The goals card. goals-changed redraws the chart, which draws the goal.
async fn goals_list(s: &Server, v: &View) -> Result {
    let (goals, now) = (v.book.goals().await?, s.now());
    let mut res = html(&pages::GoalsChanged {
        goals: goals::rows(&goals, &now),
        goal_now: current_goal(&goals, &now).map(|g| g.weight),
        edit: true,
    })?;
    res.headers_mut()
        .insert("HX-Trigger", HeaderValue::from_static("goals-changed"));
    Ok(res)
}

pub async fn add_goal(State(s): S, Mine(v): Mine, fields: Fields) -> Result {
    let (weight, from) = (fields.weight()?, fields.date("effective_from")?);
    v.book.add_goal(weight, from, &s.now()).await?;
    goals_list(&s, &v).await
}

pub async fn update_goal(State(s): S, Mine(v): Mine, Id(id): Id, fields: Fields) -> Result {
    let (weight, from) = (fields.weight()?, fields.date("effective_from")?);
    found(v.book.update_goal(id, weight, from).await?)?;
    goals_list(&s, &v).await
}

pub async fn delete_goal(State(s): S, Mine(v): Mine, Id(id): Id) -> Result {
    found(v.book.delete_goal(id).await?)?;
    goals_list(&s, &v).await
}

/// One goal row, marked current against the others.
async fn goal_row(s: &Server, v: &View, id: i64) -> Result<goals::Row> {
    goals::rows(&v.book.goals().await?, &s.now())
        .into_iter()
        .find(|r| r.goal.id == id)
        .ok_or(Error::NotFound)
}

pub async fn edit_goal(State(s): S, Mine(v): Mine, Id(id): Id) -> Result {
    html(&pages::GoalRowEdit {
        row: goal_row(&s, &v, id).await?,
    })
}

pub async fn show_goal(State(s): S, Mine(v): Mine, Id(id): Id) -> Result {
    html(&pages::GoalRow {
        edit: true,
        row: goal_row(&s, &v, id).await?,
    })
}

/// The markers card. markers-changed redraws the chart.
async fn markers_list(s: &Server, v: &View) -> Result {
    let markers = v.book.markers().await?;
    let mut res = html(&pages::MarkersChanged {
        marker_now: markers::now(&markers, &s.now()),
        markers,
        edit: true,
    })?;
    res.headers_mut()
        .insert("HX-Trigger", HeaderValue::from_static("markers-changed"));
    Ok(res)
}

fn marker_fields(fields: &Fields) -> Result<(jiff::Zoned, String)> {
    let date = fields.date("date")?;
    match fields.get("note").trim() {
        "" => Err(bad_request("note is required")),
        note => Ok((date, note.to_string())),
    }
}

pub async fn add_marker(State(s): S, Mine(v): Mine, fields: Fields) -> Result {
    let (date, note) = marker_fields(&fields)?;
    v.book.add_marker(date, note, &s.now()).await?;
    markers_list(&s, &v).await
}

pub async fn update_marker(State(s): S, Mine(v): Mine, Id(id): Id, fields: Fields) -> Result {
    let (date, note) = marker_fields(&fields)?;
    found(v.book.update_marker(id, date, note).await?)?;
    markers_list(&s, &v).await
}

pub async fn delete_marker(State(s): S, Mine(v): Mine, Id(id): Id) -> Result {
    found(v.book.delete_marker(id).await?)?;
    markers_list(&s, &v).await
}

pub async fn edit_marker(Mine(v): Mine, Id(id): Id) -> Result {
    let marker = v.book.marker(id).await?.ok_or(Error::NotFound)?;
    html(&pages::MarkerRowEdit { marker })
}

pub async fn show_marker(Mine(v): Mine, Id(id): Id) -> Result {
    let marker = v.book.marker(id).await?.ok_or(Error::NotFound)?;
    html(&pages::MarkerRow { marker, edit: true })
}

/// Every one of the caller's weigh-ins as CSV, oldest first. The weight column stays in
/// kilograms — what the app shows and a spreadsheet expects — and three
/// decimals of a kilogram are whole grams, so a round trip through import
/// loses nothing.
pub async fn export(State(s): S, Mine(v): Mine) -> Result {
    let timeline = Timeline::new(&v.book.entries().await?);
    let mut csv = csv::WriterBuilder::new()
        .terminator(csv::Terminator::Any(b'\n'))
        .from_writer(Vec::new());
    csv.write_record(["recorded_at", "weight_kg"])?;
    for e in timeline.entries() {
        csv.write_record([e.recorded_at.rfc3339(), e.weight.input()])?;
    }
    let body = csv.into_inner().map_err(|e| e.into_error())?;
    Ok(download(
        "text/csv; charset=utf-8",
        &format!("weight-tracker-export-{}.csv", s.now().ymd()),
        body,
    ))
}

fn download(content_type: &'static str, filename: &str, body: Vec<u8>) -> Response {
    let disposition = format!("attachment; filename=\"{filename}\"");
    (
        [
            (header::CONTENT_TYPE, content_type.to_string()),
            (header::CONTENT_DISPOSITION, disposition),
        ],
        body,
    )
        .into_response()
}

pub async fn import_form() -> Result {
    html(&pages::ImportForm)
}

/// How many unreadable rows the result lists before saying how many more.
const SHOWN_SKIPS: usize = 20;

pub async fn import(State(s): S, Mine(v): Mine, mut form: Multipart) -> Result {
    let (mut file, mut unit) = (None, None);
    while let Some(field) = form
        .next_field()
        .await
        .map_err(|e| bad_request(e.body_text()))?
    {
        match field.name() {
            Some("file") => {
                file = Some(
                    field
                        .bytes()
                        .await
                        .map_err(|e| bad_request(e.body_text()))?,
                )
            }
            Some("unit") => {
                unit = Some(field.text().await.map_err(|e| bad_request(e.body_text()))?)
            }
            _ => {}
        }
    }
    let file = file.ok_or_else(|| bad_request("missing file"))?;
    let unit: Unit = unit
        .unwrap_or_default()
        .parse()
        .map_err(|_| bad_request("invalid unit"))?;
    let import = importer::parse(&file[..], unit)
        .map_err(|e| bad_request(format!("could not parse CSV: {e:#}")))?;

    let read = import.readings.len();
    let added = v.book.import(import.readings, &s.now()).await?;
    let unreadable = import.skipped.len();
    let mut shown = import.skipped;
    shown.truncate(SHOWN_SKIPS);
    html(&pages::ImportResult {
        added,
        duplicates: read - added,
        unreadable,
        not_shown: unreadable - shown.len(),
        shown,
    })
}

pub async fn delete_everything(Mine(v): Mine) -> Result {
    v.book.delete_everything().await?;
    Ok((StatusCode::SEE_OTHER, [(header::LOCATION, "/")]).into_response())
}

/// A snapshot of the whole database, everybody's, for the backup job. Copied
/// into place, the app carries on from it.
///
/// It is written to the temp directory (the Deployment mounts a writable
/// /tmp for it) and read back before the directory goes: the database is a
/// few MB, and the copy is then gone however the download ends.
pub async fn backup(State(s): S) -> Result {
    let dir = tempfile::Builder::new()
        .prefix("weight-tracker-backup")
        .tempdir()?;
    let path = dir.path().join("snapshot.db");
    s.db.backup_to(&path).await?;
    let body = tokio::fs::read(&path).await?;
    Ok(download(
        "application/vnd.sqlite3",
        &format!("weight-tracker-backup-{}.db", s.now().ymd()),
        body,
    ))
}
