//! A tiny self-hosted weight tracker for morning and evening weigh-ins, run
//! on the k3s cluster described in jchevertonwynne/homelab and served at
//! weight.jchevertonwynne.uk. Anyone can open it; what is in it belongs to
//! whoever is signed in.

mod chart;
mod clients;
mod clock;
mod db;
mod goals;
mod history;
mod importer;
mod markers;
mod model;
mod overnight;
mod quiet;
mod summary;
#[cfg(test)]
mod testsupport;
mod timeline;
mod timerange;
mod web;

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context as _, Result, anyhow, bail, ensure};
use clap::Parser;
use homelab::account::{Accounts, Caller, Config, Person};
use url::Url;
use web::Who;

/// A self-hosted weight tracker.
#[derive(Parser)]
struct Args {
    /// Address to listen on.
    #[arg(long, default_value = "0.0.0.0:8080")]
    addr: SocketAddr,
    /// The SQLite database file.
    #[arg(long, default_value = "weight-tracker.db")]
    db: PathBuf,
    /// host:port of an OTLP/gRPC trace collector; tracing is off when empty.
    #[arg(long, default_value = "")]
    otel_endpoint: String,
    /// Address for the pprof endpoints. Never expose it outside the cluster.
    #[arg(long, default_value = "0.0.0.0:6060")]
    pprof_addr: SocketAddr,
    // The four settings for accounts are read from the environment too, and
    // are set that way in the cluster, so that the homelab repo can set them
    // before the image that knows them is running: an unknown flag stops the
    // pod, an unknown variable does not.
    /// Where this app is reached, https://weight.example.com.
    #[arg(long, env = "PUBLIC_URL")]
    public_url: Option<Url>,
    /// The accounts service's public site.
    #[arg(long, env = "ACCOUNTS_URL")]
    accounts_url: Option<Url>,
    /// Its internal API.
    #[arg(long, env = "ACCOUNTS_API_URL")]
    accounts_api_url: Option<Url>,
    /// File holding this app's token for that API.
    #[arg(long, env = "ACCOUNTS_TOKEN_FILE")]
    accounts_token_file: Option<PathBuf>,
    /// Treat every request as from one signed-in person. Local development
    /// only: refused unless --addr is a loopback address.
    #[arg(long)]
    dev: bool,
    /// File holding the bearer token the in-cluster backup job presents for
    /// /backup.db; without it, /backup.db refuses everyone.
    #[arg(long)]
    backup_token_file: Option<PathBuf>,
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    let tracing = homelab::init("weight-tracker", &args.otel_endpoint).context("init tracing")?;

    let who = who(&args).await?;

    let backup_token = read_backup_token(args.backup_token_file.as_deref())
        .await
        .context("backup token")?;
    if backup_token.is_empty() {
        // Not fatal: the failure is contained. /backup.db then refuses
        // everyone, so the hourly backup fails and says so (KubeJobFailed, then BackupStale), and nothing is exposed.
        tracing::warn!("no --backup-token-file; /backup.db will refuse the backup job");
    }

    homelab::profiling::spawn(args.pprof_addr);

    let served = serve(&args, who, &backup_token).await;
    // After the server has drained, so the last batch of spans — a rollout's
    // final requests — reaches Alloy.
    tracing.shutdown().await;
    served
}

async fn serve(args: &Args, who: Who, backup_token: &str) -> Result<()> {
    let path = args.db.clone();
    let db = tokio::task::spawn_blocking(move || db::Db::open(path))
        .await
        .context("open database")?
        .context("open database")?;

    let journal_mode = db.journal_mode().context("read journal mode")?;
    if journal_mode != "wal" {
        // Not fatal — the rollback journal is still correct — but worth
        // saying, since it usually means a filesystem that cannot do WAL.
        tracing::warn!(journal_mode, "journal mode is not WAL");
    }

    if let Who::Accounts { accounts, .. } = &who {
        let for_quiet = db.clone();
        let db = db.clone();
        accounts.on_deleted(move |ids| {
            let db = db.clone();
            async move { db.forget(ids).await }
        });
        quiet::spawn(for_quiet, accounts.clone());
    }

    let server = web::Server::new(db, Arc::new(jiff::Zoned::now), who, backup_token);
    homelab::serve::run_with(
        args.addr,
        server.router(),
        homelab::serve::Options {
            log_attrs: vec![
                ("db", args.db.display().to_string()),
                ("journal_mode", journal_mode),
            ],
            ..Default::default()
        },
    )
    .await
    .context("serve")
}

/// Incomplete settings are fatal: without accounts nobody could reach what
/// they have saved, and a pod that will not start says so.
async fn who(args: &Args) -> Result<Who> {
    if args.dev {
        ensure!(
            args.addr.ip().is_loopback(),
            "--dev signs everyone in: it needs a loopback --addr"
        );
        tracing::warn!("--dev is set; every request is from the same signed-in person");
        return Ok(Who::Fixed(Arc::new(vec![Caller {
            account: Person {
                id: "dev".into(),
                name: "Developer".into(),
            },
            // So a copy of the real database shows what is in it.
            owner: true,
            settings: Default::default(),
            people: vec![],
            access: vec![],
            expires_at: i64::MAX,
        }])));
    }
    let (Some(app_url), Some(accounts_url), Some(api_url), Some(token_file)) = (
        args.public_url.clone(),
        args.accounts_url.clone(),
        args.accounts_api_url.clone(),
        &args.accounts_token_file,
    ) else {
        bail!(
            "set PUBLIC_URL, ACCOUNTS_URL, ACCOUNTS_API_URL and ACCOUNTS_TOKEN_FILE, \
             or pass --dev for a local run"
        );
    };
    let token = tokio::fs::read_to_string(token_file)
        .await
        .with_context(|| format!("open {}", token_file.display()))?;
    let accounts = Accounts::new(Config {
        app: "weight-tracker".into(),
        app_url,
        accounts_url: accounts_url.clone(),
        api_url,
        token: token.trim().into(),
    })
    .context("accounts")?;
    accounts.declare(web::manifest());
    Ok(Who::Accounts {
        accounts,
        site: accounts_url.as_str().into(),
    })
}

/// The backup job's token from `path`, or "" with no path. A path given but
/// empty is an error rather than "no token": it means the Secret is mounted
/// and wrong, and a pod that crashloops says so where one quietly refusing
/// every backup takes an hour and an alert to notice.
async fn read_backup_token(path: Option<&Path>) -> Result<String> {
    let Some(path) = path else {
        return Ok(String::new());
    };
    let raw = tokio::fs::read_to_string(path)
        .await
        .with_context(|| format!("open {}", path.display()))?;
    let token = raw.trim();
    if token.is_empty() {
        return Err(anyhow!("{} is empty", path.display()));
    }
    Ok(token.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn reads_the_backup_token() {
        assert_eq!(read_backup_token(None).await.unwrap(), "");
        let dir = tempfile::tempdir().unwrap();
        let good = dir.path().join("token");
        std::fs::write(&good, "s3cret\n").unwrap();
        assert_eq!(read_backup_token(Some(&good)).await.unwrap(), "s3cret");
        let empty = dir.path().join("empty");
        std::fs::write(&empty, "\n").unwrap();
        assert!(read_backup_token(Some(&empty)).await.is_err());
        assert!(
            read_backup_token(Some(&dir.path().join("missing")))
                .await
                .is_err()
        );
    }
}
