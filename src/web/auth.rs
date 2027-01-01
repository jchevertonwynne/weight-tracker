//! Who is asking, and whose weigh-ins they may see.
//!
//! The front page is public and everything else belongs to somebody. People
//! sign in through the accounts service (accounts.jchevertonwynne.uk), and
//! see and change what is theirs. Someone they have made a coach can look at
//! it, under /u/{account}, and change nothing.
//!
//! Which of the two a request is for is settled in this file and nowhere else.
//! A handler asks for a [`View`], which is whoever's page it is, or for
//! [`Mine`], which is only ever the caller's own; every one that changes
//! something asks for `Mine`. A coach's page about everyone asks for
//! [`Clients`]. None can be had without the check.
//!
//! Nothing here reads the Cloudflare Access header. With no Access in front of
//! the hostname it is whatever the visitor sent.

use std::sync::Arc;

use crate::clients::QUIET_DAYS;
use crate::quiet;
use axum::extract::{FromRequestParts, RawPathParams, Request, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Redirect, Response};
use homelab::account::{Accounts, Caller, Manifest, Notice, Person, Role};
use subtle::ConstantTimeEq as _;

use super::Server;
use super::error::Error;
use crate::db::Book;

/// What a coach may do. There is no permission for changing anything: that
/// takes being the account itself.
const READ: &str = "weight:read";

/// What this app tells the accounts service about itself.
pub fn manifest() -> Manifest {
    let notice = |who: &str, needs: Option<&str>| Notice {
        label: format!("{who} weighed in for {QUIET_DAYS} days"),
        needs: needs.map(str::to_string),
    };
    let coach = Role {
        label: "Coach (read only)".into(),
        can: [READ.to_string()].into(),
    };
    Manifest {
        label: "Weight tracker".into(),
        roles: [("coach".to_string(), coach)].into(),
        notices: [
            (
                quiet::CLIENT.to_string(),
                notice("A client hasn't", Some(READ)),
            ),
            (quiet::SELF.to_string(), notice("You haven't", None)),
        ]
        .into(),
        ..Default::default()
    }
}

#[derive(Clone)]
pub enum Who {
    Accounts {
        accounts: Accounts,
        /// The accounts site, for the page to link to.
        site: Arc<str>,
    },
    /// `--dev`, and the tests: whoever the x-test-user header names, or the
    /// first of these with no header.
    Fixed(Arc<Vec<Caller>>),
}

impl Who {
    async fn caller(&self, headers: &HeaderMap) -> anyhow::Result<Option<Caller>> {
        match self {
            Who::Accounts { accounts, .. } => accounts.caller(headers).await,
            Who::Fixed(callers) => match headers.get("x-test-user").map(HeaderValue::as_bytes) {
                None => Ok(callers.first().cloned()),
                Some(b"accounts-is-down") => anyhow::bail!("down"),
                Some(id) => Ok(callers
                    .iter()
                    .find(|c| c.account.id.as_bytes() == id)
                    .cloned()),
            },
        }
    }

    /// For a signed-out visitor to the front page who is signed in to
    /// accounts: signs them in here too.
    fn sign_in_quietly(&self, headers: &HeaderMap) -> Option<Response> {
        match self {
            Who::Accounts { accounts, .. } => accounts.sign_in_quietly(headers, "/"),
            Who::Fixed(_) => None,
        }
    }

    /// Where people manage their account and who they share with.
    pub fn site(&self) -> Option<&str> {
        match self {
            Who::Accounts { site, .. } => Some(site),
            Who::Fixed(_) => None,
        }
    }
}

/// Finds out who is calling, and turns away anyone who is not signed in from
/// everything but the front page.
pub async fn authenticate(State(s): State<Server>, mut req: Request, next: Next) -> Response {
    let mut res = match s.who.caller(req.headers()).await {
        Ok(Some(caller)) => match prepare(&s, &caller).await {
            Ok(()) => {
                req.extensions_mut().insert(caller);
                next.run(req).await
            }
            Err(err) => Error::Internal(err).into_response(),
        },
        Ok(None) if req.uri().path() == "/" => match s.who.sign_in_quietly(req.headers()) {
            Some(res) => res,
            None => super::handlers::welcome().await.into_response(),
        },
        Ok(None) => signed_out(&req),
        // Not "signed out", which would have someone sign in again to no
        // effect.
        Err(err) => {
            tracing::error!(error = format!("{err:#}"), "who is calling");
            homelab::http::error(
                StatusCode::SERVICE_UNAVAILABLE,
                "Signing in isn't working just now. Try again in a minute.",
            )
        }
    };
    let headers = res.headers_mut();
    // Every page here is one person's weight history. None of it may be
    // served from a shared cache, Cloudflare's edge included.
    headers
        .entry(header::CACHE_CONTROL)
        .or_insert(HeaderValue::from_static("no-store"));
    // Nor framed by another page, which could have someone click through it.
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("frame-ancestors 'none'"),
    );
    res
}

/// What was saved before there were accounts is the owner's.
async fn prepare(s: &Server, caller: &Caller) -> anyhow::Result<()> {
    if caller.owner {
        s.db.claim(&caller.account.id).await?;
    }
    Ok(())
}

/// Someone opening a page, a coach's link included, is sent to sign in and
/// back. Anything the page itself asked for is a 401, which static/app.js
/// explains.
fn signed_out(req: &Request) -> Response {
    let navigating = req.method() == Method::GET
        && !req.headers().contains_key("hx-request")
        && req
            .headers()
            .get(header::ACCEPT)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.contains("text/html"));
    if navigating {
        let here = req.uri().path_and_query().map_or("/", |p| p.as_str());
        return Redirect::to(&Accounts::login_path(here)).into_response();
    }
    homelab::http::error(StatusCode::UNAUTHORIZED, "signed out")
}

fn caller(parts: &Parts) -> Result<&Caller, Error> {
    // Only a route outside `authenticate` could be without one.
    parts
        .extensions
        .get::<Caller>()
        .ok_or_else(|| Error::Internal(anyhow::anyhow!("a route with no caller")))
}

/// Somebody's data, to look at: that of the account in the path, if the caller
/// may, or the caller's own.
pub struct View {
    pub book: Book,
    pub caller: Caller,
    /// Whose it is, when it is not the caller's.
    pub of: Option<String>,
    /// What every address on the page starts with.
    pub base: String,
}

impl View {
    /// Whether the page should offer to change anything.
    pub fn edit(&self) -> bool {
        self.of.is_none()
    }
}

impl FromRequestParts<Server> for View {
    type Rejection = Error;

    async fn from_request_parts(parts: &mut Parts, s: &Server) -> Result<View, Error> {
        let params = RawPathParams::from_request_parts(parts, s)
            .await
            .map_err(|_| Error::NotFound)?;
        let caller = caller(parts)?.clone();
        let Some((_, owner)) = params.iter().find(|(name, _)| *name == "owner") else {
            return Ok(View {
                book: s.db.book(&caller.account.id),
                caller,
                of: None,
                base: String::new(),
            });
        };
        // The same answer as for an account that does not exist.
        let person = caller
            .access
            .iter()
            .map(|a| &a.account)
            .chain([&caller.account])
            .find(|p| p.id == owner && caller.can(READ, &p.id))
            .ok_or(Error::NotFound)?;
        Ok(View {
            book: s.db.book(&person.id),
            of: Some(person.name.clone()),
            base: format!("/u/{}", person.id),
            caller,
        })
    }
}

/// Everyone whose data the caller may look at, other than their own.
pub struct Clients {
    pub caller: Caller,
    pub books: Vec<(Person, Book)>,
}

impl FromRequestParts<Server> for Clients {
    type Rejection = Error;

    async fn from_request_parts(parts: &mut Parts, s: &Server) -> Result<Clients, Error> {
        let caller = caller(parts)?.clone();
        let may = |p: &&Person| caller.can(READ, &p.id);
        let people = caller.access.iter().map(|a| &a.account).filter(may);
        Ok(Clients {
            books: people.map(|p| (p.clone(), s.db.book(&p.id))).collect(),
            caller,
        })
    }
}

/// The caller's own data, to change.
pub struct Mine(pub View);

impl FromRequestParts<Server> for Mine {
    type Rejection = Error;

    async fn from_request_parts(parts: &mut Parts, s: &Server) -> Result<Mine, Error> {
        let caller = caller(parts)?.clone();
        Ok(Mine(View {
            book: s.db.book(&caller.account.id),
            caller,
            of: None,
            base: String::new(),
        }))
    }
}

/// Guards /backup.db, which is everybody's data in one file, so no person may
/// have it, however they are signed in. It is for the hourly CronJob, which
/// presents a token only it and this app hold. With no token configured,
/// nothing gets in at all.
pub async fn only_the_backup_job(State(s): State<Server>, req: Request, next: Next) -> Response {
    let mut res = if bearer_matches(req.headers(), &s.backup_token) {
        next.run(req).await
    } else {
        tracing::warn!("refusing a backup without the backup token");
        homelab::http::error(StatusCode::FORBIDDEN, "not the backup job")
    };
    res.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

/// Whether the request presents `token` as a bearer credential, compared in
/// constant time. An empty token matches nothing, so an unconfigured app
/// cannot be satisfied by an empty Authorization header.
fn bearer_matches(headers: &HeaderMap, token: &str) -> bool {
    if token.is_empty() {
        return false;
    }
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.as_bytes().strip_prefix(b"Bearer "))
        .is_some_and(|got| bool::from(got.ct_eq(token.as_bytes())))
}

/// Refuses any state-changing request that another site made the browser
/// send.
///
/// The browser attaches this app's session cookie to a request whoever asked
/// for it. The cookie is SameSite=Lax, which stops another site's form from
/// posting here, but not one on another subdomain of jchevertonwynne.uk: to a
/// browser those are the same site. Without this, a page there could
/// auto-submit a form to POST /settings/delete-all and wipe every entry, or to
/// POST /import and fill the chart with its own data.
///
/// Refused: a request other than GET, HEAD or OPTIONS whose Sec-Fetch-Site
/// says another site sent it, or, from a browser too old to send that
/// header, whose Origin names another host. The app's own htmx requests and
/// forms are same-origin and pass, and a request with neither header is not
/// a browser and so has no cookie to borrow. GET is never refused, which is
/// why no GET here may change anything.
pub async fn refuse_cross_origin(req: Request, next: Next) -> Response {
    if cross_origin(&req) {
        tracing::warn!(
            method = %req.method(),
            path = decoded_path(req.uri().path()),
            "refusing a cross-origin request"
        );
        return homelab::http::error(StatusCode::FORBIDDEN, "cross-origin request refused");
    }
    next.run(req).await
}

fn cross_origin(req: &Request) -> bool {
    if matches!(*req.method(), Method::GET | Method::HEAD | Method::OPTIONS) {
        return false;
    }
    let header = |name| {
        req.headers()
            .get(name)
            .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned())
            .unwrap_or_default()
    };
    match header("sec-fetch-site").as_str() {
        // An older browser: fall back to Origin.
        "" => {}
        "same-origin" | "none" => return false,
        // cross-site, and same-site too: another subdomain of
        // jchevertonwynne.uk is not this origin.
        _ => return true,
    }
    let origin = header("origin");
    if origin.is_empty() {
        return false;
    }
    let host = req
        .uri()
        .authority()
        .map(|a| a.to_string())
        .unwrap_or_else(|| header("host"));
    // url.Parse's Host: what follows the scheme, up to any path.
    let origin_host = origin
        .split_once("://")
        .map(|(_, rest)| rest.split(['/', '?', '#']).next().unwrap_or_default());
    origin_host != Some(host.as_str())
}

/// The path as a person would read it in a log line.
fn decoded_path(raw: &str) -> String {
    percent_encoding::percent_decode_str(raw)
        .decode_utf8_lossy()
        .into_owned()
}
