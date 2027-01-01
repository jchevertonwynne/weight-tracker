# weight-tracker

A tiny self-hosted weight tracker for morning/evening weigh-ins, built to run on a Raspberry Pi. Anyone can open it; what is in it belongs to whoever is signed in.

- Rust and axum, on [homelab-rs](https://github.com/jchevertonwynne/homelab-rs)
  for its logs, traces, metrics, heap profile and sign-in, in the shape the
  homelab dashboards read
- htmx for interactivity, no JS build step
- Hand-rolled Material-inspired CSS
- SQLite, bundled through rusqlite; askama templates and the static assets
  are compiled into the binary
- Weights are stored as whole grams and displayed in kilograms; a REAL
  kilogram column could not represent a value like 82.4 exactly, which
  leaked into the CSV export as `82.400000000000006`

When you log a weight, the time-of-day field defaults to morning (before noon)
or evening (noon or later) based on the server's clock, but you can change it
before submitting or edit any entry afterwards. Each morning entry shows the
overnight delta versus the most recent evening entry.

## Run locally

```sh
make run
```

Then open http://localhost:8090. `make run` passes `--dev`, which treats every
request as from one signed-in person, and is refused unless the server listens
on a loopback address only. `make run-accounts` signs in properly, with
`make run` going in the
[accounts](https://github.com/jchevertonwynne/accounts) repo.

## How it is meant to feel

It is opened twice a day, on a phone, to do one thing. So:

- **Logging is a number and a button,** at the top, for now. The time is filled
  in as it is sent. A weight more than 5 kg from the last one of its kind is asked
  about first, since a slip bends the chart.
- **Then what it means:** the week in a sentence, and the chart, on the first
  screen. The chart's settings are under it, and goals and markers fold away.
- **History is a line to a day,** morning beside evening. Tapping a weight
  changes it, and tapping a gap fills it. A weigh-in before 4am is on the line
  of the night before.
- **Somebody going quiet is news.** After three days without a weigh-in, a coach,
  or the person, can be notified, if they choose to be at accounts.
- **Deleting is one tap, and so is undoing it.** Deleted weigh-ins are kept for
  30 days under the history, to put back.
- **A coach has a page of everyone,** once there are two: each one's week, how
  far off their goal they are, and who has gone quiet.

## Whose data is whose

People sign in through accounts. Every weigh-in, goal and marker belongs to one
account, and someone can share all of theirs, from Settings, with a coach they
are connected with at accounts. Either can ask, and the other has to agree. The
panel is `<account-sharing>`, from homelab-rs. The coach sees the same charts and history at `/u/{account}`, and can
change nothing.

- **The database cannot be asked for "the entries".** Every query is a method
  on `Book` in `src/db.rs`, which is one account's data, so there is no way to
  write one that forgets whose it is for.
- **A handler says which it wants.** `View` (`src/web/auth.rs`) is whoever's
  page this is, checked; `Mine` is only ever the caller's own. Everything that
  changes something, and the CSV export and import, takes `Mine`.
- **An account you may not see looks like one that does not exist.**
- **Removing a coach** takes effect within a minute, which is how long the app
  remembers what accounts told it.
- **Deleting an account** deletes everything of theirs here, within a few
  minutes.

Times are read in one zone, `TZ`, for everyone.

Rows from before there were accounts have no owner. Nobody can see them until
the owner of the accounts service first signs in here, and is given them all.

## Deployment

Runs on the k3s cluster described in
[homelab](https://github.com/jchevertonwynne/homelab), not as a systemd
service. Push to `main`: CI builds an arm64 image, Flux notices the new tag,
commits it to the homelab repo and rolls the pod. Nothing here touches the Pi
directly.

The database lives on a `local-path` PersistentVolumeClaim, so on the node it
is under `/var/lib/rancher/k3s/storage/pvc-*_apps_weight-tracker/`, owned
`1000:1000`. It used to be a `hostPath` at `/var/lib/weight-tracker`; nothing
reads that directory any more, which is worth knowing before restoring into it.

`TZ=Europe/London` is set in the manifest and is not cosmetic. This app splits
weigh-ins into morning and evening on local wall-clock time, and while the
binary carries the zone database (homelab-rs bundles it, so it resolves on a
scratch image), `TZ` is what chooses the zone. Without it the pod runs in UTC
and the split shifts by up to an hour, silently. Where a zone repeats an hour,
as at 01:30 when the clocks go back, a weigh-in is read as the later of the
two; `make check` runs the tests under four zones, as CI does.

`weight.jchevertonwynne.uk` is served through a Cloudflare tunnel. The app needs
`PUBLIC_URL`, `ACCOUNTS_URL`, `ACCOUNTS_API_URL` and `ACCOUNTS_TOKEN_FILE`, and
will not start without all four.

It does not read the `Cf-Access-Authenticated-User-Email` header. On a hostname
with no Cloudflare Access application that is whatever the visitor sent, and the
NetworkPolicy does not help, since the visitor's request comes through
cloudflared like any other.

Everything is behind the sign-in except the front page, `/healthz`, `/metrics`,
`/static/`, `/sw.js`, `/auth/` and `/backup.db`, each named in `Server::router`
in `src/web/mod.rs` with its reason. `/backup.db` is everybody's data in one
file, so no signed-in person can have it: it needs the bearer token in
`--backup-token-file`, which only the in-cluster backup job holds.

## Backups

`GET /backup.db`, with the backup job's token, returns a consistent snapshot of
the whole database, taken with SQLite's `VACUUM INTO` — no need to stop the
app, and unlike copying the file off disk it captures writes still sitting in
the write-ahead log. The result is a single self-contained file with no
companion `-wal`/`-shm`.

The cluster takes one every hour: a CronJob in the homelab repo
fetches it and commits it to the private `homelab-backups` repo, so
`data/weight-tracker.db` there is at most an hour old and its git history goes
back to any hour before that.

To restore one, scale the app to zero (it is the only writer, and the database
is WAL, so copying underneath a running pod gives you a file that is present but
wrong), put the snapshot into the volume, and remove the old log files with it:

```sh
kubectl -n apps scale deploy/weight-tracker --replicas=0
dir=$(sudo sh -c 'echo /var/lib/rancher/k3s/storage/pvc-*_apps_weight-tracker')
sudo install -o 1000 -g 1000 -m 0644 weight-tracker-backup-2026-08-16.db "$dir/weight-tracker.db"
sudo rm -f "$dir/weight-tracker.db-wal" "$dir/weight-tracker.db-shm"
kubectl -n apps scale deploy/weight-tracker --replicas=1
```

The `sudo sh -c` is there because `/var/lib/rancher/k3s/storage` is not
readable by an ordinary user, so the glob has to expand as root. Check `$dir`
names exactly one directory before going further.

Prefer this over `export.csv` for backups: the CSV holds weigh-ins only,
while the snapshot keeps goals, markers, period overrides and row ids too.

The database runs in WAL mode, so a reader never blocks the writer and a
crash mid-write replays the log rather than risking a torn database file.

## Upgrading

Schema changes are applied automatically on startup, so upgrading is just
deploying the new image. They are numbered steps, run by
[rusqlite_migration](https://crates.io/crates/rusqlite_migration), and
`PRAGMA user_version` records how many a database has had, so restarting is
safe and repeatable. A change to the schema is a new step at the end of
`migrations()` in `src/db.rs`; a step that has shipped is never edited.

Databases from before the steps were numbered are at version 0, with weights
in kilograms or grams. Startup brings any of them to version 1 first — the
kilogram-to-gram rewrite runs inside a transaction — so an old snapshot from
`homelab-backups` can still be restored.

A database at a newer version than the image knows is refused: the pod
crash-loops rather than running old code against a schema it does not know.
So rolling the image back past a schema change means restoring a snapshot
from before it, too.

They still rewrite the live copy of the data. The hourly snapshot in
`homelab-backups` is a backup already, but if a commit carries a migration,
take a fresh one just before it lands:
`kubectl -n apps create job --from=cronjob/backup backup-now`. It takes the
same `VACUUM INTO` snapshot, so it includes whatever is still in the WAL —
which copying `weight-tracker.db` off the volume would not, even with the app
stopped, since SQLite does not always checkpoint the log away on shutdown.

If a migration fails, the app refuses to start rather than serving against a
half-converted database; check `kubectl -n apps logs deploy/weight-tracker` and
restore the backup as described under Backups.
