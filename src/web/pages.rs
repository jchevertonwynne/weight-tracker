//! The pages and the fragments htmx swaps in, each a template compiled in
//! with the data it is given.
//!
//! A fragment the full page also contains (a row, the goals list) is one
//! template file reading one named variable, supplied by the fragment's own
//! struct here or by the page as it loops.

use askama::Template;
use axum::http::header;
use axum::response::IntoResponse;
use homelab::account::Caller;

// Used by the templates.
use crate::clients::Client;
#[allow(unused_imports)]
use crate::clock::Show as _;
use crate::goals;
use crate::history;
use crate::importer::Skipped;
use crate::markers;
use crate::model::{Grams, Marker, Period};
use crate::overnight::{Night, Stats};
#[allow(unused_imports)]
use crate::summary::{Eta, Outlook, Summary};
use crate::timerange::Picker;

use super::Server;
use super::auth::View;
use super::error::Result;

/// Who is signed in, whose page this is, and whose else they can open.
pub struct Account {
    pub name: String,
    /// Whose page it is, when it is not theirs.
    pub of: Option<String>,
    pub people: Vec<Person>,
    /// The accounts site; None when there is not one, in development.
    pub site: Option<String>,
}

pub struct Person {
    pub name: String,
    pub href: String,
    pub current: bool,
}

/// More than this many names is a wall of them, and there is a page for that.
const NAMES_SHOWN: usize = 4;

/// What the links at the top of a page are to: `here` is where that page is.
/// With nobody else to look at there is nothing to choose between.
fn people(caller: &Caller, here: &str) -> Vec<Person> {
    let person = |name: &str, href: String| Person {
        name: name.to_string(),
        current: href == here,
        href,
    };
    let mut clients: Vec<_> = caller
        .access
        .iter()
        .map(|a| person(&a.account.name, format!("/u/{}", a.account.id)))
        .collect();
    let count = clients.len();
    if count > NAMES_SHOWN {
        clients.retain(|p| p.current);
    }
    if count > 1 {
        clients.insert(0, person("Everyone", CLIENTS.into()));
    }
    if count > 0 {
        clients.insert(0, person("You", "/".into()));
    }
    clients
}

pub const CLIENTS: &str = "/clients";

impl Account {
    pub fn new(s: &Server, v: &View) -> Account {
        Account {
            name: v.caller.account.name.clone(),
            of: v.of.clone(),
            people: people(&v.caller, if v.base.is_empty() { "/" } else { &v.base }),
            site: s.who.site().map(str::to_string),
        }
    }

    pub fn of_everyone(s: &Server, caller: &Caller) -> Account {
        Account {
            name: caller.account.name.clone(),
            of: None,
            people: people(caller, CLIENTS),
            site: s.who.site().map(str::to_string),
        }
    }
}

#[derive(Template)]
#[template(path = "clients.html")]
pub struct Clients {
    pub account: Account,
    pub clients: Vec<Client>,
}

#[derive(Template)]
#[template(path = "welcome.html")]
pub struct Welcome;

#[derive(Template)]
#[template(path = "index.html")]
pub struct Index {
    pub account: Account,
    /// Whether it is the caller's own, to change as well as look at.
    pub edit: bool,
    /// What its addresses start with: "" or "/u/<account>".
    pub base: String,
    pub now_date: String,
    pub now_time: String,
    pub days: Vec<history::Day>,
    pub deleted: Vec<history::Deleted>,
    pub goals: Vec<goals::Row>,
    pub goal_now: Option<Grams>,
    pub markers: Vec<Marker>,
    pub marker_now: Option<markers::Now>,
    pub summary: Summary,
    pub chart_range: Picker,
    pub history_range: Picker,
    pub overnight_range: Picker,
    pub stats: Option<Stats>,
    pub nights: Vec<Night>,
}

// Used by the template.
#[allow(unused_imports)]
use crate::db::DELETED_KEPT_DAYS;

#[derive(Template)]
#[template(path = "entries_list.html")]
pub struct EntriesList {
    pub edit: bool,
    pub days: Vec<history::Day>,
    pub deleted: Vec<history::Deleted>,
}

#[derive(Template)]
#[template(path = "entry_edit.html")]
pub struct EntryEdit {
    pub row: history::Row,
}

#[derive(Template)]
#[template(path = "goals_changed.html")]
pub struct GoalsChanged {
    pub edit: bool,
    pub goals: Vec<goals::Row>,
    pub goal_now: Option<Grams>,
}

#[derive(Template)]
#[template(path = "goal_row.html")]
pub struct GoalRow {
    pub edit: bool,
    pub row: goals::Row,
}

#[derive(Template)]
#[template(path = "goal_row_edit.html")]
pub struct GoalRowEdit {
    pub row: goals::Row,
}

#[derive(Template)]
#[template(path = "markers_changed.html")]
pub struct MarkersChanged {
    pub edit: bool,
    pub markers: Vec<Marker>,
    pub marker_now: Option<markers::Now>,
}

#[derive(Template)]
#[template(path = "marker_row.html")]
pub struct MarkerRow {
    pub edit: bool,
    pub marker: Marker,
}

#[derive(Template)]
#[template(path = "marker_row_edit.html")]
pub struct MarkerRowEdit {
    pub marker: Marker,
}

#[derive(Template)]
#[template(path = "summary.html")]
pub struct SummaryCard {
    pub edit: bool,
    pub summary: Summary,
}

#[derive(Template)]
#[template(path = "overnight_content.html")]
pub struct OvernightContent {
    pub stats: Option<Stats>,
    pub nights: Vec<Night>,
}

#[derive(Template)]
#[template(path = "import.html")]
pub struct ImportForm;

#[derive(Template)]
#[template(path = "import_result.html")]
pub struct ImportResult {
    pub added: usize,
    pub duplicates: usize,
    pub unreadable: usize,
    pub shown: Vec<Skipped>,
    pub not_shown: usize,
}

/// Renders a page in full before sending any of it, so a template that fails
/// halfway is a clean 500 rather than a 200 with half a page.
pub fn html(page: &impl Template) -> Result {
    let body = page.render()?;
    Ok(([(header::CONTENT_TYPE, "text/html; charset=utf-8")], body).into_response())
}
