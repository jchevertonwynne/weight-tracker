//! The route table and handlers, exercised through the real router.

use std::sync::Arc;

use axum::body::Body;
use axum::extract::Request;
use axum::http::{HeaderMap, StatusCode};
use homelab::account::{Access, Caller, Person};
use http_body_util::BodyExt as _;
use tower::ServiceExt as _;

use super::{Server, Who, manifest};
use crate::db::{Book, Db};

/// Whose data nearly every test is about.
const SAM: &str = "sam";
/// Somebody Sam has made a coach.
const COACH: &str = "coach";
/// Somebody Sam and Kim have.
const BUSY: &str = "busy";
/// Signed in, and nothing to do with Sam.
const STRANGER: &str = "stranger";
const NOBODY: &str = "nobody";
const BACKUP_TOKEN: &str = "test-backup-token";

fn people() -> Who {
    let person = |id: &str| Person {
        id: id.into(),
        name: id.to_uppercase(),
    };
    let caller = |id: &str, access: Vec<Access>| Caller {
        account: person(id),
        owner: id == "owner",
        settings: Default::default(),
        people: vec![],
        access,
        expires_at: i64::MAX,
    };
    let coaching = |id: &str| Access {
        account: person(id),
        role: "coach".into(),
        can: manifest().roles["coach"].can.clone(),
    };
    // Shares something, but not this.
    let other = Access {
        can: Default::default(),
        ..coaching("other")
    };
    Who::Fixed(Arc::new(vec![
        caller(SAM, vec![]),
        caller(COACH, vec![coaching(SAM)]),
        caller(BUSY, vec![coaching(SAM), other, coaching("kim")]),
        caller(STRANGER, vec![]),
        caller("owner", vec![]),
    ]))
}

/// A server on a throwaway database, with the real clock.
struct T {
    _dir: tempfile::TempDir,
    /// Sam's.
    db: Book,
    server: Server,
}

fn server_with(token: &str) -> T {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(dir.path().join("test.db")).unwrap();
    let server = Server::new(db.clone(), Arc::new(jiff::Zoned::now), people(), token);
    T {
        _dir: dir,
        db: db.book(SAM),
        server,
    }
}

fn server() -> T {
    server_with(BACKUP_TOKEN)
}

struct Res {
    status: StatusCode,
    headers: HeaderMap,
    body: Vec<u8>,
}

impl Res {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

impl T {
    async fn send(&self, req: Request) -> Res {
        let res = self.server.router().oneshot(req).await.unwrap();
        let (parts, body) = res.into_parts();
        Res {
            status: parts.status,
            headers: parts.headers,
            body: body.collect().await.unwrap().to_bytes().to_vec(),
        }
    }

    async fn ask(&self, path: &str, user: &str) -> Res {
        let req = Request::get(path).header("x-test-user", user);
        self.send(req.body(Body::empty()).unwrap()).await
    }

    /// A form request from Sam.
    async fn form(&self, method: &str, path: &str, fields: &[(&str, &str)]) -> Res {
        self.form_as(SAM, method, path, fields).await
    }

    async fn form_as(&self, user: &str, method: &str, path: &str, fields: &[(&str, &str)]) -> Res {
        let body = form_urlencoded::Serializer::new(String::new())
            .extend_pairs(fields)
            .finish();
        let req = Request::builder()
            .method(method)
            .uri(path)
            .header("x-test-user", user)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body(Body::from(body))
            .unwrap();
        self.send(req).await
    }

    async fn create(&self, fields: &[(&str, &str)]) -> Res {
        self.form("POST", "/entries", fields).await
    }

    async fn upload(&self, csv: &str, unit: &str) -> Res {
        let boundary = "XBOUNDARYX";
        let body = format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"weights.csv\"\r\nContent-Type: text/csv\r\n\r\n{csv}\r\n\
             --{boundary}\r\nContent-Disposition: form-data; name=\"unit\"\r\n\r\n{unit}\r\n--{boundary}--\r\n"
        );
        let req = Request::post("/import")
            .header("x-test-user", SAM)
            .header(
                "Content-Type",
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(Body::from(body))
            .unwrap();
        self.send(req).await
    }
}

/// Held by every test that downloads a backup: they stage in the shared
/// temp directory, and one of them counts what is left there.
static BACKUPS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// A valid weigh-in, for tests that vary one field.
fn entry_form(weight: &str) -> Vec<(&'static str, String)> {
    vec![
        ("weight_kg", weight.to_string()),
        ("recorded_at_date", "2026-08-16".into()),
        ("recorded_at_time", "07:30".into()),
        ("period_override", String::new()),
    ]
}

fn pairs<'a>(v: &'a [(&'static str, String)]) -> Vec<(&'static str, &'a str)> {
    v.iter().map(|(k, v)| (*k, v.as_str())).collect()
}

// --- Who may call what --------------------------------------------------

/// Everything that only looks, relative to whose it is.
const VIEWS: [&str; 6] = [
    "/",
    "/chart",
    "/summary",
    "/overnight",
    "/overnight/windows",
    "/entries",
];

#[tokio::test]
async fn a_coach_can_look_and_nobody_else_can() {
    let t = server();
    t.create(&pairs(&entry_form("82.4"))).await;
    for view in VIEWS {
        // The page itself is at /u/sam, with no slash on the end.
        let path = format!("/u/sam{}", view.trim_end_matches('/'));
        for (user, status) in [
            (COACH, 200),
            (SAM, 200),
            (STRANGER, 404),
            ("owner", 404),
            (NOBODY, 401),
            ("accounts-is-down", 503),
        ] {
            assert_eq!(t.ask(&path, user).await.status, status, "{path} as {user}");
        }
        // What is said of somebody else's account is what is said of none.
        let none = format!("/u/no-such{}", view.trim_end_matches('/'));
        let (theirs, none) = (t.ask(&path, STRANGER).await, t.ask(&none, STRANGER).await);
        assert_eq!((theirs.status, theirs.body), (none.status, none.body));
    }
    assert!(t.ask("/u/sam", COACH).await.text().contains("82.4"));
}

#[tokio::test]
async fn a_coach_sees_everyone_who_chose_them() {
    let t = server();
    t.create(&pairs(&entry_form("82.4"))).await;
    let page = t.ask("/clients", BUSY).await.text();
    assert!(page.contains(r#"href="/u/sam""#) && page.contains(", 82.4 kg"));
    assert!(page.contains(r#"href="/u/kim""#) && page.contains("Hasn't weighed in yet"));
    assert!(!page.contains(r#"class="card client" href="/u/other""#));
    assert!(t.ask("/", BUSY).await.text().contains(r#"href="/clients""#));
    // Nobody else's name or weight, whoever asks.
    for user in [SAM, STRANGER, "owner"] {
        let page = t.ask("/clients", user).await;
        assert_eq!(page.status, 200);
        assert!(page.text().contains("Nobody shares") && !page.text().contains("82.4"));
    }
    assert_eq!(t.ask("/clients", NOBODY).await.status, 401);
    // With one client there is only their own page to go to.
    assert!(!t.ask("/", COACH).await.text().contains("/clients"));
}

// By any route there is, with ids that are real.
#[tokio::test]
async fn nobody_can_change_somebody_elses_data() {
    let t = server();
    t.create(&pairs(&entry_form("82.4"))).await;
    let goal = [("weight_kg", "78"), ("effective_from", "2026-08-01")];
    let marker = [("date", "2026-08-10"), ("note", "started")];
    t.form("POST", "/goals", &goal).await;
    t.form("POST", "/markers", &marker).await;
    let entry = entry_form("60");
    let entry = pairs(&entry);
    let entry_id = t.db.entries().await.unwrap()[0].id;
    let goal_id = t.db.goals().await.unwrap()[0].id;
    let marker_id = t.db.markers().await.unwrap()[0].id;

    for user in [COACH, STRANGER, "owner", NOBODY] {
        for (path, fields) in [
            (format!("/entries/{entry_id}"), &entry[..]),
            (format!("/goals/{goal_id}"), &goal[..]),
            (format!("/markers/{marker_id}"), &marker[..]),
        ] {
            let want = if user == NOBODY { 401 } else { 404 };
            for method in ["PUT", "DELETE"] {
                let res = t.form_as(user, method, &path, fields).await;
                assert_eq!(res.status, want, "{method} {path} as {user}");
            }
            let edit = format!("{path}/edit");
            assert_eq!(t.ask(&edit, user).await.status, want, "{edit} as {user}");
            // And there is no such thing under a coach's view.
            for method in ["POST", "PUT", "DELETE"] {
                let under = format!("/u/sam{path}");
                let res = t.form_as(user, method, &under, fields).await;
                assert!(res.status.is_client_error(), "{method} {under} as {user}");
            }
        }
        for path in [
            "/u/sam/entries",
            "/u/sam/goals",
            "/u/sam/settings/delete-all",
        ] {
            let res = t.form_as(user, "POST", path, &entry).await;
            assert!(res.status.is_client_error(), "POST {path} as {user}");
        }
        // Deleting everything is only ever their own.
        t.form_as(user, "POST", "/settings/delete-all", &[]).await;
    }
    assert_eq!(t.db.entries().await.unwrap()[0].weight.0, 82400);
    assert_eq!(t.db.goals().await.unwrap().len(), 1);
    assert_eq!(t.db.markers().await.unwrap()[0].note, "started");
}

#[tokio::test]
async fn everyone_has_their_own() {
    let t = server();
    t.create(&pairs(&entry_form("82.4"))).await;
    let res = t
        .form_as(COACH, "POST", "/entries", &pairs(&entry_form("95.1")))
        .await;
    assert!(res.text().contains("95.1") && !res.text().contains("82.4"));
    for path in ["/", "/entries", "/export.csv"] {
        let (sam, coach) = (
            t.ask(path, SAM).await.text(),
            t.ask(path, COACH).await.text(),
        );
        assert!(sam.contains("82.4") && !sam.contains("95.1"), "{path}");
        assert!(coach.contains("95.1") && !coach.contains("82.4"), "{path}");
    }
    // Export and import are not among what a coach is shown.
    for path in ["/u/sam/export.csv", "/u/sam/import", "/u/sam/backup.db"] {
        assert_eq!(t.ask(path, COACH).await.status, 404, "{path}");
    }
}

// A coach's page offers no way to change anything, and every address on it
// is for the person it shows.
#[tokio::test]
async fn a_coachs_page_is_read_only() {
    let t = server();
    t.create(&pairs(&entry_form("82.4"))).await;
    t.form(
        "POST",
        "/goals",
        &[("weight_kg", "78"), ("effective_from", "2026-08-01")],
    )
    .await;
    t.form(
        "POST",
        "/markers",
        &[("date", "2026-08-10"), ("note", "started")],
    )
    .await;
    let own = t.ask("/", SAM).await.text();
    let page = t.ask("/u/sam", COACH).await.text();
    let list = t.ask("/u/sam/entries", COACH).await.text();
    for change in [
        "hx-post",
        "hx-delete",
        "/edit\"",
        "method=\"post\"",
        "log-dialog",
    ] {
        assert!(
            own.contains(change),
            "{change} is not what the page has now"
        );
        assert!(!page.contains(change), "{change}");
        assert!(!list.contains(change), "{change}");
    }
    assert!(page.contains("SAM's weigh-ins") || page.contains("SAM&#39;s weigh-ins"));
    assert!(page.contains(r#"data-base="/u/sam""#));
    assert!(own.contains(r#"data-base="""#));
    for get in page.split("hx-get=\"").skip(1) {
        assert!(get.starts_with("/u/sam/"), "{}", &get[..20]);
    }
    // The coach's own page links to it.
    assert!(t.ask("/", COACH).await.text().contains(r#"href="/u/sam""#));
    assert!(
        !own.contains(r#"class="people""#),
        "Sam has nobody else to see"
    );
}

#[tokio::test]
async fn signed_out_visitors_get_a_front_page_and_a_way_in() {
    let t = server();
    t.create(&pairs(&entry_form("82.4"))).await;
    let front = t.ask("/", NOBODY).await;
    assert_eq!(front.status, 200);
    assert!(front.text().contains("/auth/login") && !front.text().contains("82.4"));

    let open = |path: &str, accept: &str, htmx: bool| {
        let mut req = Request::get(path)
            .header("x-test-user", NOBODY)
            .header("Accept", accept);
        if htmx {
            req = req.header("HX-Request", "true");
        }
        req.body(Body::empty()).unwrap()
    };
    // Following a coach's link comes back to it.
    let res = t
        .send(open("/u/sam?chart=90", "text/html,*/*", false))
        .await;
    assert_eq!(res.status, 303);
    assert_eq!(
        res.headers["location"],
        "/auth/login?next=%2Fu%2Fsam%3Fchart%3D90"
    );
    // The page's own requests are not sent off to a sign-in page to swap in.
    assert_eq!(
        t.send(open("/entries", "text/html", true)).await.status,
        401
    );
    assert_eq!(t.send(open("/chart", "*/*", false)).await.status, 401);
}

// The first page the accounts service's owner opens has what was here before.
#[tokio::test]
async fn the_owner_finds_the_data_from_before_accounts() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.db");
    let db = Db::open(&path).unwrap();
    db.book("x")
        .add_entry(
            crate::db::EntryFields {
                recorded_at: jiff::Zoned::now(),
                weight: crate::model::Grams(82400),
                period_override: None,
            },
            &jiff::Zoned::now(),
        )
        .await
        .unwrap();
    drop(db);
    r2d2_sqlite::rusqlite::Connection::open(&path)
        .unwrap()
        .execute("UPDATE entries SET owner = NULL", [])
        .unwrap();
    let db = Db::open(&path).unwrap();
    let server = Server::new(db.clone(), Arc::new(jiff::Zoned::now), people(), "");
    let t = T {
        _dir: dir,
        db: db.book(SAM),
        server,
    };
    assert!(!t.ask("/", SAM).await.text().contains("82.4"));
    assert!(t.ask("/", "owner").await.text().contains("82.4"));
    assert!(!t.ask("/", SAM).await.text().contains("82.4"));
}

// With no Access in front, its header is only what a visitor says.
#[tokio::test]
async fn the_access_header_means_nothing() {
    let t = server();
    let req = Request::get("/entries")
        .header("x-test-user", NOBODY)
        .header(homelab::access::EMAIL_HEADER, "sam@example.com")
        .body(Body::empty())
        .unwrap();
    assert_eq!(t.send(req).await.status, 401);
}

// A route added later is behind the fallback, and so authenticated.
#[tokio::test]
async fn unknown_path_is_still_authenticated() {
    let t = server();
    assert_eq!(t.ask("/whatever-comes-next", NOBODY).await.status, 401);
    assert_eq!(t.ask("/whatever-comes-next", SAM).await.status, 404);
}

// The kubelet, Alloy and the browser's asset requests have no session.
#[tokio::test]
async fn unauthenticated_routes_stay_open() {
    let t = server();
    for path in ["/healthz", "/metrics", "/sw.js", "/static/style.css"] {
        assert_eq!(t.ask(path, NOBODY).await.status, 200, "GET {path}");
    }
    // And a missing asset is a plain 404, not a refusal.
    assert_eq!(t.ask("/static/nope.js", NOBODY).await.status, 404);
}

async fn backup(t: &T, token: &str, user: &str) -> Res {
    let req = Request::get("/backup.db")
        .header("Authorization", format!("Bearer {token}"))
        .header("x-test-user", user);
    t.send(req.body(Body::empty()).unwrap()).await
}

// It is everybody's data, so being signed in counts for nothing.
#[tokio::test]
async fn backup_is_only_for_the_job_with_the_token() {
    let _serial = BACKUPS.lock().await;
    let t = server();
    let res = backup(&t, BACKUP_TOKEN, NOBODY).await;
    assert_eq!(res.status, 200);
    assert_eq!(res.headers["cache-control"], "no-store");
    for user in [SAM, COACH, "owner", NOBODY] {
        assert_eq!(t.ask("/backup.db", user).await.status, 403, "{user}");
        assert_eq!(backup(&t, "wrong", user).await.status, 403, "{user}");
    }
    // With none configured, an empty token does not match it.
    let t = server_with("");
    for token in ["", BACKUP_TOKEN] {
        assert_eq!(backup(&t, token, SAM).await.status, 403, "{token:?}");
    }
}

// Refusals included, nothing authenticated reaches Cloudflare's cache.
#[tokio::test]
async fn authenticated_responses_are_not_cached() {
    let t = server();
    for (path, user) in [("/", SAM), ("/", NOBODY), ("/entries", NOBODY)] {
        let res = t.ask(path, user).await;
        assert_eq!(res.headers["cache-control"], "no-store", "{path} as {user}");
        assert_eq!(
            res.headers["content-security-policy"],
            "frame-ancestors 'none'"
        );
    }
}

// The attack refuse_cross_origin exists for: a form on another site posting
// to /settings/delete-all with the browser's session cookie.
#[tokio::test]
async fn cross_site_delete_all_is_refused() {
    let t = server();
    assert_eq!(t.create(&pairs(&entry_form("80.5"))).await.status, 200);
    for (h, v) in [
        ("Sec-Fetch-Site", "cross-site"),
        // Another subdomain is the same site but not the same origin.
        ("Sec-Fetch-Site", "same-site"),
        ("Origin", "https://evil.example"),
    ] {
        let req = Request::post("/settings/delete-all")
            .header("x-test-user", SAM)
            .header(h, v)
            .body(Body::empty())
            .unwrap();
        assert_eq!(t.send(req).await.status, 403, "{h}: {v}");
    }
    assert_eq!(t.db.entries().await.unwrap().len(), 1);

    // The app's own button is a same-origin form, and still works.
    let req = Request::post("/settings/delete-all")
        .header("x-test-user", SAM)
        .header("Sec-Fetch-Site", "same-origin")
        .body(Body::empty())
        .unwrap();
    let res = t.send(req).await;
    assert_eq!(res.status, 303);
    assert_eq!(res.headers["location"], "/");
    assert!(t.db.entries().await.unwrap().is_empty());
}

// --- Handlers -----------------------------------------------------------

// The form's min/step are client-side only, so a direct POST could store a
// negative or non-finite weight.
#[tokio::test]
async fn create_rejects_invalid_weights() {
    for w in ["-50", "0", "abc", "", "5000", "NaN", "Inf", "-Inf"] {
        let t = server();
        assert_eq!(t.create(&pairs(&entry_form(w))).await.status, 400, "{w:?}");
        assert!(t.db.entries().await.unwrap().is_empty(), "{w:?} was stored");
    }
}

#[tokio::test]
async fn create_accepts_valid_weights() {
    for w in ["82.4", "0.1", "1000"] {
        let t = server();
        let res = t.create(&pairs(&entry_form(w))).await;
        assert_eq!(res.status, 200, "{w}: {}", res.text());
        assert_eq!(t.db.entries().await.unwrap().len(), 1);
    }
}

// Only a write announces entries-changed; the summary and every chart redraw
// on it.
#[tokio::test]
async fn entries_list_only_triggers_entries_changed_on_writes() {
    let t = server();
    let res = t.create(&pairs(&entry_form("82.4"))).await;
    assert_eq!(res.headers["hx-trigger"], "entries-changed");
    let res = t.ask("/entries", SAM).await;
    assert_eq!(res.status, 200);
    assert!(!res.headers.contains_key("hx-trigger"));
}

#[tokio::test]
async fn create_rejects_invalid_period_override_and_timestamp() {
    let t = server();
    let mut f = entry_form("82.4");
    f[3].1 = "afternoon".into();
    assert_eq!(t.create(&pairs(&f)).await.status, 400);
    let mut f = entry_form("82.4");
    f[1].1 = "not-a-date".into();
    assert_eq!(t.create(&pairs(&f)).await.status, 400);
}

#[tokio::test]
async fn goal_create_rejects_invalid_weights() {
    for w in ["-10", "0", "abc", "NaN"] {
        let t = server();
        let res = t
            .form(
                "POST",
                "/goals",
                &[("weight_kg", w), ("effective_from", "2026-08-01")],
            )
            .await;
        assert_eq!(res.status, 400, "{w}");
        assert!(t.db.goals().await.unwrap().is_empty());
    }
}

#[tokio::test]
async fn marker_create_requires_a_note() {
    for note in ["", "   "] {
        let t = server();
        let res = t
            .form(
                "POST",
                "/markers",
                &[("date", "2026-08-10"), ("note", note)],
            )
            .await;
        assert_eq!(res.status, 400, "{note:?}");
    }
}

// Deleting an already-deleted id used to report success.
#[tokio::test]
async fn delete_missing_row_returns_404() {
    let t = server();
    for path in ["/entries/999", "/goals/999", "/markers/999"] {
        assert_eq!(t.form("DELETE", path, &[]).await.status, 404, "{path}");
    }
    assert_eq!(
        t.form("PUT", "/entries/999", &pairs(&entry_form("80")))
            .await
            .status,
        404
    );
    let goal = [("weight_kg", "78"), ("effective_from", "2026-08-01")];
    assert_eq!(t.form("PUT", "/goals/999", &goal).await.status, 404);
    assert_eq!(t.form("DELETE", "/entries/abc", &[]).await.status, 400);
}

#[tokio::test]
async fn a_week_like_the_last_one_is_neither_up_nor_down() {
    let t = server();
    let now = t.server.now();
    for (days, weight) in [(8, "82.4"), (1, "82.4")] {
        let day = now.checked_sub(jiff::Span::new().days(days)).unwrap();
        let day = day.strftime("%Y-%m-%d").to_string();
        let mut f = entry_form(weight);
        f[1].1 = day;
        assert_eq!(t.create(&pairs(&f)).await.status, 200);
    }
    let body = t.ask("/", SAM).await.text();
    assert!(body.contains("the same as last week"));
}

#[tokio::test]
async fn delete_existing_entry_returns_200_and_removes_it() {
    let t = server();
    assert_eq!(t.create(&pairs(&entry_form("82.4"))).await.status, 200);
    let id = t.db.entries().await.unwrap()[0].id;
    assert_eq!(
        t.form("DELETE", &format!("/entries/{id}"), &[])
            .await
            .status,
        200
    );
    assert!(t.db.entries().await.unwrap().is_empty());
    assert_eq!(
        t.form("DELETE", &format!("/entries/{id}"), &[])
            .await
            .status,
        404
    );
}

#[tokio::test]
async fn a_deleted_weigh_in_can_be_put_back() {
    let t = server();
    t.create(&pairs(&entry_form("82.4"))).await;
    let before = t.db.entries().await.unwrap().remove(0);
    let id = before.id;
    let gone = t.form("DELETE", &format!("/entries/{id}"), &[]).await;
    assert_eq!(gone.headers["x-deleted-entry"], id.to_string());
    let restore = format!("/entries/{id}/restore");
    // By nobody else, and nobody else is shown it.
    for (user, status) in [(COACH, 404), (STRANGER, 404), (NOBODY, 401)] {
        let res = t.form_as(user, "POST", &restore, &[]).await;
        assert_eq!(res.status, status, "{user}");
    }
    assert!(
        !t.ask("/u/sam", COACH)
            .await
            .text()
            .contains("Recently deleted")
    );
    assert!(
        t.ask("/", SAM)
            .await
            .text()
            .contains("Recently deleted (1)")
    );

    let back = t.form("POST", &restore, &[]).await;
    assert_eq!(back.headers["hx-trigger"], "entries-changed");
    assert!(back.text().contains("82.4") && !back.text().contains("Recently deleted"));
    let after = t.db.entries().await.unwrap().remove(0);
    assert_eq!(
        (after.id, after.recorded_at, after.weight),
        (id, before.recorded_at, before.weight)
    );
    assert_eq!(t.form("POST", &restore, &[]).await.status, 404);

    // Deleting everything deletes these too.
    t.form("DELETE", &format!("/entries/{id}"), &[]).await;
    t.form("POST", "/settings/delete-all", &[]).await;
    assert_eq!(t.form("POST", &restore, &[]).await.status, 404);
}

// A mutation's own response is filtered to the range the user is looking
// at, exactly as hx-include="#entries-filter" sends it.
#[tokio::test]
async fn mutations_preserve_the_selected_date_range() {
    let range = [
        ("range", "custom"),
        ("from", "2026-08-01"),
        ("until", "2026-08-31"),
    ];
    async fn seeded() -> (T, i64) {
        let t = server();
        for (date, weight) in [
            ("2026-01-01", "60.0"),
            ("2026-08-05", "70.0"),
            ("2026-08-10", "75.0"),
        ] {
            let mut f = entry_form(weight);
            f[1].1 = date.into();
            assert_eq!(t.create(&pairs(&f)).await.status, 200);
        }
        let id =
            t.db.entries()
                .await
                .unwrap()
                .iter()
                .find(|e| e.weight.0 == 70000)
                .unwrap()
                .id;
        (t, id)
    }

    // Delete: htmx sends the included fields in the query string.
    let (t, id) = seeded().await;
    let q = form_urlencoded::Serializer::new(String::new())
        .extend_pairs(range)
        .finish();
    let body = t
        .form("DELETE", &format!("/entries/{id}?{q}"), &[])
        .await
        .text();
    assert!(!body.contains("60.0"), "the range was not applied");
    let (list, deleted) = body.split_once("Recently deleted (1)").unwrap();
    assert!(!list.contains("70.0"), "the deleted entry is shown");
    assert!(deleted.contains("70.0 kg"));
    assert!(body.contains("75.0"));

    // Update: in the body.
    let (t, id) = seeded().await;
    let owned = entry_form("71.0");
    let mut f = pairs(&owned);
    f[1].1 = "2026-08-05";
    f.extend(range);
    let body = t.form("PUT", &format!("/entries/{id}"), &f).await.text();
    assert!(!body.contains("60.0") && body.contains("71.0"));

    // Create.
    let (t, _) = seeded().await;
    let owned = entry_form("80.0");
    let mut f = pairs(&owned);
    f[1].1 = "2026-08-15";
    f.extend(range);
    let body = t.create(&f).await.text();
    assert!(!body.contains("60.0") && body.contains("80.0"));
}

#[tokio::test]
async fn a_weigh_in_opens_to_be_changed() {
    let t = server();
    t.create(&pairs(&entry_form("82.4"))).await;
    let id = t.db.entries().await.unwrap()[0].id;
    let edit = t.ask(&format!("/entries/{id}/edit"), SAM).await.text();
    assert!(
        edit.contains(r#"value="82.4""#) && edit.contains(&format!(r#"hx-put="/entries/{id}""#))
    );
    assert_eq!(t.ask("/entries/999/edit", SAM).await.status, 404);
}

#[tokio::test]
async fn goal_and_marker_lists_announce_their_changes() {
    let t = server();
    let res = t
        .form(
            "POST",
            "/goals",
            &[("weight_kg", "78"), ("effective_from", "2026-08-01")],
        )
        .await;
    assert_eq!(
        (res.status.as_u16(), &res.headers["hx-trigger"]),
        (
            200,
            &"goals-changed".parse::<axum::http::HeaderValue>().unwrap()
        )
    );
    assert!(res.text().contains("78.0 kg"));
    let res = t
        .form(
            "POST",
            "/markers",
            &[("date", "2026-08-10"), ("note", "started")],
        )
        .await;
    assert_eq!(res.headers["hx-trigger"], "markers-changed");
    assert!(res.text().contains("started"));
}

// The form offered "grams" while the handler once accepted only kg and lb.
#[tokio::test]
async fn import_accepts_every_unit_the_form_offers() {
    for (unit, csv, want) in [
        (
            "kg",
            "recorded_at,weight\n2026-08-14T07:00:00Z,81.5\n",
            81500,
        ),
        (
            "lb",
            "recorded_at,weight\n2026-08-14T07:00:00Z,180\n",
            81647,
        ),
        (
            "g",
            "recorded_at,weight\n2026-08-14T07:00:00Z,81500\n",
            81500,
        ),
    ] {
        let t = server();
        let res = t.upload(csv, unit).await;
        assert_eq!(res.status, 200, "{unit}: {}", res.text());
        let entries = t.db.entries().await.unwrap();
        assert_eq!((entries.len(), entries[0].weight.0), (1, want), "{unit}");
    }
    let t = server();
    assert_eq!(
        t.upload("recorded_at,weight\n2026-08-14T07:00:00Z,81.5\n", "stone")
            .await
            .status,
        400
    );
}

#[tokio::test]
async fn import_is_idempotent() {
    let t = server();
    let csv = "recorded_at,weight_kg\n2026-08-14T07:00:00Z,81.5\n2026-08-15T07:00:00Z,81.2\n";
    for _ in 0..2 {
        assert_eq!(t.upload(csv, "kg").await.status, 200);
    }
    assert_eq!(t.db.entries().await.unwrap().len(), 2);
}

#[tokio::test]
async fn export_round_trips_through_import() {
    let t = server();
    for (w, time) in [("82.4", "07:30"), ("81.9", "21:15")] {
        let mut f = entry_form(w);
        f[2].1 = time.into();
        assert_eq!(t.create(&pairs(&f)).await.status, 200);
    }
    let res = t.ask("/export.csv", SAM).await;
    assert_eq!(res.status, 200);
    assert!(
        res.headers["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/csv")
    );
    assert!(
        res.headers["content-disposition"]
            .to_str()
            .unwrap()
            .contains("attachment")
    );
    let exported = res.text();
    assert!(
        exported.starts_with("recorded_at,weight_kg\n"),
        "{exported}"
    );

    let fresh = server();
    assert_eq!(fresh.upload(&exported, "kg").await.status, 200);
    let (a, b) = (
        t.db.entries().await.unwrap(),
        fresh.db.entries().await.unwrap(),
    );
    assert_eq!(a.len(), b.len());
    for (x, y) in a.iter().zip(&b) {
        assert_eq!(
            (x.weight, x.recorded_at.timestamp()),
            (y.weight, y.recorded_at.timestamp())
        );
    }
}

#[tokio::test]
async fn index_renders_a_whole_page() {
    let t = server();
    assert_eq!(t.create(&pairs(&entry_form("82.4"))).await.status, 200);
    let res = t.ask("/", SAM).await;
    assert_eq!(res.status, 200);
    assert_eq!(res.headers["content-type"], "text/html; charset=utf-8");
    let body = res.text();
    assert!(body.contains("82.4") && body.contains("Weight Tracker"));
    assert!(
        body.trim_end().ends_with("</html>"),
        "a partial page was sent"
    );
}

// Each picker reads its range off the URL, so a reload lands on the same
// view.
#[tokio::test]
async fn index_reads_each_pickers_range_from_the_url() {
    let t = server();
    let body = t
        .ask(
            "/?history=7&overnight=custom&overnight_from=now-5d&overnight_until=now",
            SAM,
        )
        .await
        .text();
    assert!(body.contains(r#"data-url-param="history" data-default-range="all""#));
    assert!(body.contains(r#"value="now-5d""#));
    assert!(body.contains("Last 7 days"));
}

#[tokio::test]
async fn chart_and_overnight_windows_return_json() {
    let t = server();
    t.create(&pairs(&entry_form("82.4"))).await;
    let res = t.ask("/chart?range=all&series=all", SAM).await;
    assert_eq!(res.status, 200);
    assert_eq!(res.headers["content-type"], "application/json");
    assert!(res.text().contains(r#""hasData":true"#));
    let res = t.ask("/overnight/windows", SAM).await;
    assert_eq!(res.headers["content-type"], "application/json");
    assert!(res.text().contains(r#""hasData":false"#));
    let res = t.ask("/overnight?range=all", SAM).await;
    assert!(res.text().contains(r#"id="overnight-content""#));
    let res = t.ask("/summary", SAM).await;
    assert!(res.text().contains("quick-log"));
}

#[tokio::test]
async fn delete_all_clears_everything() {
    let t = server();
    t.create(&pairs(&entry_form("82.4"))).await;
    t.form(
        "POST",
        "/goals",
        &[("weight_kg", "78"), ("effective_from", "2026-08-01")],
    )
    .await;
    t.form(
        "POST",
        "/markers",
        &[("date", "2026-08-10"), ("note", "started")],
    )
    .await;
    assert_eq!(
        t.form("POST", "/settings/delete-all", &[]).await.status,
        303
    );
    assert!(t.db.entries().await.unwrap().is_empty());
    assert!(t.db.goals().await.unwrap().is_empty());
    assert!(t.db.markers().await.unwrap().is_empty());
}

#[tokio::test]
async fn backup_serves_a_restorable_database() {
    let _serial = BACKUPS.lock().await;
    let t = server();
    t.create(&pairs(&entry_form("82.4"))).await;
    t.form(
        "POST",
        "/markers",
        &[("date", "2026-08-10"), ("note", "started cutting")],
    )
    .await;

    let res = backup(&t, BACKUP_TOKEN, NOBODY).await;
    assert_eq!(res.status, 200, "{}", res.text());
    assert_eq!(res.headers["content-type"], "application/vnd.sqlite3");
    let cd = res.headers["content-disposition"].to_str().unwrap();
    assert!(cd.contains("attachment") && cd.contains(".db"), "{cd}");
    assert_eq!(
        res.headers["content-length"],
        res.body.len().to_string().as_str()
    );
    assert!(res.body.starts_with(b"SQLite format 3\0"));

    // Open the downloaded bytes, as restoring from them would.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("restored.db");
    std::fs::write(&path, &res.body).unwrap();
    let restored = Db::open(&path).unwrap().book(SAM);
    let entries = restored.entries().await.unwrap();
    assert_eq!((entries.len(), entries[0].weight.0), (1, 82400));
    assert_eq!(restored.markers().await.unwrap()[0].note, "started cutting");

    // The live database is undisturbed.
    let mut f = entry_form("81.9");
    f[2].1 = "21:00".into();
    assert_eq!(t.create(&pairs(&f)).await.status, 200);
    assert_eq!(t.db.entries().await.unwrap().len(), 2);
}

#[tokio::test]
async fn backup_on_an_empty_database_and_leaves_nothing_behind() {
    let _serial = BACKUPS.lock().await;
    let staging = || {
        std::fs::read_dir(std::env::temp_dir())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("weight-tracker-backup")
            })
            .count()
    };
    let before = staging();
    let res = backup(&server(), BACKUP_TOKEN, NOBODY).await;
    assert_eq!(res.status, 200);
    assert!(res.body.starts_with(b"SQLite format 3\0"));
    assert_eq!(staging(), before, "left a staging directory behind");
}

// The worker must never come from a stale cache: it is what teaches an
// installed browser the new caching strategy.
#[tokio::test]
async fn service_worker() {
    let res = server().ask("/sw.js", NOBODY).await;
    assert_eq!(res.status, 200);
    assert!(
        res.headers["content-type"]
            .to_str()
            .unwrap()
            .starts_with("application/javascript")
    );
    assert_eq!(res.headers["cache-control"], "no-cache");
    let body = res.text();
    assert!(body.contains("addEventListener('fetch'") && body.contains("fetch(event.request)"));
}

#[tokio::test]
async fn healthz() {
    let res = server().ask("/healthz", NOBODY).await;
    assert_eq!((res.status.as_u16(), res.text().as_str()), (200, "ok"));
}

// Without a validator browsers applied heuristic freshness and kept the old
// JavaScript after a deploy while the HTML updated.
#[tokio::test]
async fn static_assets_are_revalidatable() {
    let t = server();
    let res = t.ask("/static/chart-app.js", NOBODY).await;
    assert_eq!(res.status, 200);
    let etag = res.headers["etag"].to_str().unwrap().to_string();
    assert_eq!(res.headers["cache-control"], "no-cache");
    assert!(!res.body.is_empty());

    let req = |tag: &str| {
        Request::get("/static/chart-app.js")
            .header("If-None-Match", tag)
            .body(Body::empty())
            .unwrap()
    };
    let res = t.send(req(&etag)).await;
    assert_eq!(res.status, 304);
    assert!(res.body.is_empty());
    let res = t.send(req("\"an-earlier-build\"")).await;
    assert_eq!(res.status, 200);
    assert!(!res.body.is_empty());

    // Two assets sharing an ETag would let one satisfy the other's cache.
    let mut seen = std::collections::HashSet::new();
    for path in [
        "/static/chart-app.js",
        "/static/app.js",
        "/static/style.css",
        "/static/sw.js",
    ] {
        let tag = t.ask(path, NOBODY).await.headers["etag"]
            .to_str()
            .unwrap()
            .to_string();
        assert!(seen.insert(tag), "{path} shares an ETag");
    }
}

// The metrics label each request by the method and the app route it was
// for, and a request no route matched as unmatched.
#[tokio::test]
async fn metrics_label_each_route() {
    let t = server();
    t.ask("/", SAM).await;
    t.ask("/entries/999/edit", SAM).await;
    t.ask("/nope", SAM).await;
    let body = t.ask("/metrics", NOBODY).await.text();
    for series in [
        r#"http_request_duration_seconds_count{method="GET",route="GET /",status="200"}"#,
        r#"http_request_duration_seconds_count{method="GET",route="GET /entries/{id}/edit",status="404"}"#,
        r#"http_request_duration_seconds_count{method="GET",route="unmatched",status="404"}"#,
    ] {
        assert!(body.contains(series), "missing {series}");
    }
}
