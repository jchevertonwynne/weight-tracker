//! The HTTP surface: the route table, who may call it, and the handlers.

mod auth;
mod error;
mod form;
mod handlers;
mod pages;
#[cfg(test)]
mod tests;

use std::sync::Arc;

use axum::Router;
use axum::extract::DefaultBodyLimit;
use axum::http::header;
use axum::middleware::{from_fn, from_fn_with_state};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use jiff::Zoned;

use crate::db::Db;
pub use auth::{Who, manifest};
use error::Error;

/// The clock, injected so tests can pin it; production passes
/// [`Zoned::now`].
pub type Clock = Arc<dyn Fn() -> Zoned + Send + Sync>;

/// What every handler needs.
#[derive(Clone)]
pub struct Server {
    db: Db,
    now: Clock,
    who: Who,
    /// What the in-cluster backup job presents for /backup.db. Empty means
    /// none is configured, and then nothing gets in that way at all.
    backup_token: Arc<str>,
}

/// The CSV upload, whole. A decade of twice-daily weigh-ins is a few hundred
/// KB, so this is generous; it is what the default 2 MB limit would have
/// refused a long export at.
const MAX_IMPORT_BYTES: usize = 32 << 20;

impl Server {
    pub fn new(db: Db, now: Clock, who: Who, backup_token: &str) -> Self {
        Server {
            db,
            now,
            who,
            backup_token: Arc::from(backup_token),
        }
    }

    fn now(&self) -> Zoned {
        (self.now)()
    }

    /// The route table, with every application route behind authenticate.
    ///
    /// The split is the point. Application routes are one router with one
    /// wrapper, its fallback included, so a route added later is
    /// authenticated without anyone remembering to make it so. The
    /// exceptions are named here, each for a reason:
    ///
    /// - /healthz is probed by the kubelet, which arrives as the node with no
    ///   session, and a probe that depended on accounts would restart this pod
    ///   whenever accounts broke rather than when the app did.
    /// - /metrics is scraped by Alloy, straight at the pod IP, likewise.
    /// - /static/ and /sw.js are the same bytes for everyone and carry nothing
    ///   about anybody.
    /// - /backup.db is fetched hourly by the in-cluster backup CronJob, which
    ///   presents a token instead. See [`auth::only_the_backup_job`].
    /// - /auth/ is how someone who is not signed in becomes so.
    ///
    /// Everything that only looks is in `views`, mounted twice: at the root
    /// for the caller's own data, and under /u/{owner} for somebody else's.
    /// Nothing that changes anything is in it.
    pub fn router(&self) -> Router {
        let statics = memory_serve::load!()
            .index_file(None)
            .cache_control(memory_serve::CacheControl::NoCache)
            .into_router()
            // /static/ is outside authenticate, so a miss is a plain 404
            // here rather than falling through to the app router, which
            // would ask who is calling.
            .fallback(|| async { Error::NotFound });
        let mut outer = Router::new()
            .route("/healthz", get(healthz))
            .route("/metrics", get(homelab::metrics::handler))
            .route("/sw.js", get(service_worker))
            .route(
                "/backup.db",
                get(handlers::backup)
                    .layer(from_fn_with_state(self.clone(), auth::only_the_backup_job)),
            )
            .nest("/static", statics)
            .with_state(self.clone());

        if let Who::Accounts { accounts, .. } = &self.who {
            outer = outer.merge(accounts.routes());
        }

        let views = Router::new()
            .route("/", get(handlers::index))
            .route("/chart", get(handlers::chart))
            .route("/summary", get(handlers::summary))
            .route("/overnight", get(handlers::overnight))
            .route("/overnight/windows", get(handlers::overnight_timescales))
            .route("/entries", get(handlers::entries));

        // refuse_cross_origin outermost: a cross-site request is refused
        // before anyone asks who sent it.
        let app = Router::new()
            .nest("/u/{owner}", views.clone())
            .merge(views)
            .route(pages::CLIENTS, get(handlers::clients))
            .route("/entries", post(handlers::add_entry))
            .route(
                "/entries/{id}",
                put(handlers::update_entry).delete(handlers::delete_entry),
            )
            .route("/entries/{id}/edit", get(handlers::edit_entry))
            .route("/entries/{id}/restore", post(handlers::restore_entry))
            .route("/goals", post(handlers::add_goal))
            .route(
                "/goals/{id}",
                get(handlers::show_goal)
                    .put(handlers::update_goal)
                    .delete(handlers::delete_goal),
            )
            .route("/goals/{id}/edit", get(handlers::edit_goal))
            .route("/markers", post(handlers::add_marker))
            .route(
                "/markers/{id}",
                get(handlers::show_marker)
                    .put(handlers::update_marker)
                    .delete(handlers::delete_marker),
            )
            .route("/markers/{id}/edit", get(handlers::edit_marker))
            .route("/export.csv", get(handlers::export))
            .route(
                "/import",
                get(handlers::import_form)
                    .post(handlers::import)
                    .layer(DefaultBodyLimit::max(MAX_IMPORT_BYTES)),
            )
            .route("/settings/delete-all", post(handlers::delete_everything))
            .fallback(|| async { Error::NotFound })
            .layer(from_fn_with_state(self.clone(), auth::authenticate))
            .layer(from_fn(auth::refuse_cross_origin))
            .with_state(self.clone());

        homelab::http::instrument_layered(outer, app, &[])
    }
}

/// For the Kubernetes probes, so they do not hit "/", which lists every
/// entry, goal and marker and rebuilds the summary — several times a minute,
/// forever, on a Raspberry Pi. It does not touch the database: this answers
/// "is the process serving?", and a broken database should be a 500 on a
/// real request, not a restart loop.
async fn healthz() -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        "ok",
    )
        .into_response()
}

static SERVICE_WORKER: &[u8] = include_bytes!("../../static/sw.js");

/// The service worker from a top-level path, so its default scope is the
/// whole app rather than /static/. Revalidated on every load: it is what
/// teaches an installed browser a new caching strategy, so a stale copy can
/// pin an old one indefinitely.
async fn service_worker() -> Response {
    (
        [
            (
                header::CONTENT_TYPE,
                "application/javascript; charset=utf-8",
            ),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        SERVICE_WORKER,
    )
        .into_response()
}
