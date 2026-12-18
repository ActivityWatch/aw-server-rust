aw-sync-rust
============

Synchronization for ActivityWatch.

Works by syncing local buckets with a special folder, which in turn should be synchronized by rsync/Syncthing/Dropbox/GDrive/etc.

Android is supported: the official app drives this same crate over JNI.

The latest beta versions of ActivityWatch ship with the `aw-sync` binary, but it's not enabled by default. You can start it from aw-qt or the command line, but due to the early state of development might not have the best UX. Please report issues and submit PRs!

Was originally prototyped as a PR to aw-server: https://github.com/ActivityWatch/aw-server/pull/50


## Usage

The command that actually pulls and pushes today is a one-shot pass. Share the sync directory first (see below), then:

```sh
# Pull every 3-level peer and push this device, then exit
aw-sync sync

# Doctor: why is pull empty / which peers exist in the folder?
# Also prints the last persisted pass (peers, events, skips).
aw-sync status

# One-off cleanup: collapse exact-duplicate events that accumulated in
# `-synced-from-` buckets from pull passes before #713. Never touches a
# host's own first-hand buckets.
aw-sync dedupe --dry-run   # report only, across every -synced-from- bucket
aw-sync dedupe --bucket aw-watcher-window-synced-from-host  # delete the extras in one bucket (lowest-id copy is kept)
# Deleting from every -synced-from- bucket at once (no --bucket) requires --dry-run
# review first: -synced-from- is an ID convention, not a reserved bucket type, so
# `--bucket` makes the buckets you're deleting from an explicit, reviewed list.
#
# Caveat: deduplication compares (timestamp, duration, data) for exact equality.
# Two genuinely distinct events that happen to share all three fields would be
# collapsed — one copy deleted. This is practically impossible for real activity
# data, but note it before running on a live instance.
```

`aw-sync` / `aw-sync daemon` currently **does not pull** from the 3-level `{hostname}/{device_id}/` layout that Android and `aw-sync sync` write. The daemon stages `{device_id}/sync.db` at the sync-folder root and only walks two directory levels, so those peers are invisible ([#682](https://github.com/ActivityWatch/aw-server-rust/issues/682)). Until that switch lands, use `aw-sync sync` (or a systemd/cron timer around it) — not the daemon.

```sh
# Daemon — currently broken for mixed / Android layouts (see above)
aw-sync
aw-sync daemon
```

For more options, see `aw-sync --help`. Some notable options:
- `--config`: Read the local server port and API key from a custom aw-server config file. Pass the same path to both aw-server and aw-sync when using aw-server's `--config` override.
- `--buckets`: Specify which buckets to sync (comma-separated). By default, all buckets are synced.
  - Use `--buckets "bucket1,bucket2"` to sync specific buckets
  - Not specifying this option syncs all buckets by default
- `--start-date`: Only sync events after this date (YYYY-MM-DD)
- `--sync-db`: Specify a specific database file in the sync directory
- `--mode`: Choose sync mode: "push", "pull", or "both" (default: "both")
  - On `aw-sync sync`, `--mode` / `--buckets` / `--start-date` / `--sync-db` switch to `sync_run`, which uses the two-level `{device_id}/sync.db` layout (same as the daemon). Those flags will not see Android or bare-`aw-sync sync` peers. Bare `aw-sync sync` (no extra flags) is the 3-level path and always does both a pull and a push.

### Setting up sync

Share the sync directory with Syncthing, Dropbox, Drive, or rsync **before** running aw-sync. aw-sync only reads and writes files in that folder; it does not transport them between devices.

Default directory: `~/ActivityWatchSync` (`--sync-dir` or `AW_SYNC_DIR`).

Working paths (bare `aw-sync sync`, Android) write:

```txt
~/ActivityWatchSync/{hostname}/{device_id}/sync.db
```

The default daemon and advanced `sync_run` path write `~/ActivityWatchSync/{device_id}/sync.db` (two levels). Existing `test.db` staging databases and their SQLite sidecars are renamed to `sync.db` before opening — this applies to both the two-level layout (`{device_id}/test.db`) and the three-level layout (`{hostname}/{device_id}/test.db`) used by bare `aw-sync sync` and Android. If both names exist in the same folder, `sync.db` wins and `test.db` and its SQLite sidecars are left untouched for manual inspection.

#### Experimental v2 folder format (`sync-v2` feature)

Building with `--features sync-v2` compiles a writer for the immutable-segment format (`devices/{device_id}/manifest.json` plus `{slug}.{generation}.jsonl.zst` segments). It is not wired into any command yet.

The writer stages every file as `*.tmp` next to its final name and renames it into place, so a file syncer can ship a half-written temp file. Readers ignore unknown names, but tell your syncer to skip them too. For Syncthing, add this to the sync folder's `.stignore`:

```txt
(?d)*.tmp
```

### Running from source

If you want to run it from source, in the root of the repository run:

```sh
cargo run --bin aw-sync -- sync
```
For more options, see `cargo run --bin aw-sync -- --help`. Bare `cargo run --bin aw-sync` starts the daemon, which currently does not pull (see Usage).

## FAQ

### When is it ready?

It works today, but there is still testing and polishing to be done before it's "click and play".

### Why do it this way?

By essentially only offering a "sync with folder" feature, we give the user a lot of freedom to choose how to store and sync their data.

We also avoid having to implement complex features such as conflict resolution, by enforcing that each device only writes to files in the sync folder they "own", and other devices may not modify them.

### What are the limitations?

- The default `aw-sync` / `aw-sync daemon` command does not pull from the 3-level layout (see Usage). Bare `aw-sync sync` and the Android app do. `aw-sync sync --mode`/`--buckets`/`--start-date` use the two-level path.
- By default all buckets are synced. `--buckets` is opt-in filtering, not a window/afk-only default.
- It doesn't sync settings.
- Edit/deletion reconciliation requires matching, non-missing bucket creation timestamps, preserved on first import. Comparison uses microsecond precision, the precision preserved by Python aw-server. When provenance differs or is missing (a recreated source bucket, an older import), reconciliation is skipped with a warning and sync appends as before, so the bucket keeps syncing. A hostname-derived bucket can collide with another device using the same hostname and ID; with `--prune-deletions` set, sync into a nonempty destination with mismatched provenance is refused before any writes, because the original source could otherwise prune the other device's additions on its next pass. This is a conservative guard, not a unique device identity; it cannot detect histories already mixed by older sync versions or distinct sources with identical creation timestamps. Do not copy a creation timestamp onto an uncertain mixed history to bypass the refusal.
- It mirrors events to all devices,
  - If you have a lot of devices you'll get a lot of duplicates, taking up a lot of space and potentially impacting performance.
- Owner-originated edits (same timestamp, new data) are reconciled, and with `--prune-deletions` deletions too, within 7 days of the destination resume cursor; older ones are skipped to keep peak memory bounded. Deletion pruning is opt-in (`--prune-deletions`, off by default). It needs no tombstone record: inside that window the source is authoritative for its own bucket, so a destination row the source no longer backs is removed. Three consequences are worth knowing:
  - **A destination row the source does not back is pruned**, even one placed there by hand. Do not seed a destination bucket with data the source does not have.
  - **Deletions entirely before the window are not propagated.** The copy on the other devices stays; remove the destination bucket and re-sync to recover. Events overlapping the window participate even when their original start is older: datastore queries clip them to the window, but deletion removes the original row by ID.
  - A destination bucket whose source slice is empty is never pruned, so an emptied or reset source datastore is not mistaken for "the owner deleted everything".
  - **A nonempty backup restore is not detected (why pruning is opt-in).** With `--prune-deletions`, a source rolled back to an older snapshot retains its creation timestamp and can prune newer destination-only activity inside the window. Absence alone cannot distinguish rollback from deliberate deletion. Keep independent backups; this is an unresolved safety limitation, not protection provided by the empty-window or creation-provenance guards.
- A destination row is matched to its source by timestamp and duration. Rows whose queried end equals the resume cursor are fetched by ID before matching, including rows starting earlier, so range-end clipping cannot disguise distinct durations as the same identity. An unmatched source identity at the same timestamp preserves the destination row for incremental duration reconciliation; an already-matched sibling does not preserve a deleted identity. The clip-invariant end time and payload also preserve start-clipped copies of live events (the same fingerprint the resume-boundary dedup uses). This conservative fingerprint exemption can retain a deleted interval if another live interval shares its end time and payload. A destination start covered by an earlier source interval is also retained even when its payload or end changed: without clip provenance it is unsafe to delete that possible start-clipped live copy. Historical title and duration edits of such clipped copies may therefore remain stale until re-syncing a fresh destination. This overlap exemption can also retain a deleted interval covered by another live source interval; preservation is preferred to deleting potentially live activity.

---

### Recovery when sync observes an edit's delete/insert gap

The bounded reconciliation pass also recovers complete historical source rows
missing below the destination cursor. This lets a later pass recover an edit
whose temporary deletion was already mirrored, including through a staging hop.
Recovered rows retain their original timestamp, duration and payload but receive
new destination IDs. Repeated passes do not duplicate matching identities.

Repair stays inside the seven-day window and the configured `--start-date` floor.
It conservatively skips source rows that could already exist as start-clipped
copies (matching end/payload, a destination start strictly inside the source
interval, or a zero-duration destination row at its end),
as well as unmatched durations at an existing destination start. A destination
interval fully covering a source row also blocks repair regardless of payload:
heartbeat may have merged several rows before one was edited. Without split
provenance, that edit can remain stale rather than duplicating activity inside
the merged interval. Endpoint contact
with an adjacent positive-duration event does not block repair or deletion;
zero-duration endpoint copies remain protected. Those ambiguous
cases retain the clipped-copy/duration-update limitations above; this is not a
full historical backfill or a transaction across the owner's edit operations.

If reconciliation deletes the cursor row, incremental copying resumes from the
surviving destination tail so a replacement crossing the old cursor retains its
full prefix. When repair skips a source row because a destination interval
covers it, that exact backing interval is retained through the deletion pass,
even if its first source segment was deleted and every surviving segment has a
new payload. Deleting the backing interval would lose the live activity repair
relied on it to preserve. This conservative case can retain the deleted prefix
and stale titles until a fresh re-sync. A straddling interval shortened to end
before the lookback is replaced from a bounded source probe at its stored start;
when that start is the configured import floor, replacement keeps only the
live suffix at or after the floor.

## Advanced usage

### Syncing real data to a testing instance

If you want to try sync, you can do so by following these steps.

We will use a separate testing instance of aw-server(-rust) to store and view the synced data from the sync directory. This is to avoid testing against & potentially pollute production instances in write-scenarios. We will sync all devices with the sync folder, and then sync the sync folder into our testing instance to view.

To test syncing real events to a sync folder which can then be pulled from.
We will use some helper scripts to do the following:

1. `./test-sync-push.sh`
    - Creates a sync directory **for you to set up sync** with Syncthing/Dropbox/Gdrive/rclone/whatever
      - By default `~/ActivityWatchSync`
    - Creates a datastore for the current host in the sync folder
    - Sync all local buckets of interest (window & afk buckets, by default) to the sync dir

2. `./test-server.sh`
    - Starts a testing server **on port 5667** using a temporary directory as datastore (`/tmp/...`)

3. `./test-sync-pull.sh`
    - Imports all the events from sync folder into the testing server on port 5667

4. You should now have all events synced to a local testing instance!
    - You can browse [127.0.0.1:5667](http://127.0.0.1:5667) to view testing instance, where you'll see events from synced all hosts.
    - You can now set up syncing for `~/ActivityWatchSync` on more devices, and on each one use the script `./test-sync.sh` to push their events into the sync folder, then run `./test-import-sync.sh` on the device where you have the testing instance to update the data there.

5. To view data from all devices at once, go into [127.0.0.1:5667/#/settings](127.0.0.1:5667/#/settings) and check the "Use multidevice query" checkbox (near the bottom, under "developer settings").
    - You can now navigate back to the activity view for any device, where you should see data from multiple devices being included in (most of) the visualizations.

In the end, You should get something like this: https://twitter.com/ErikBjare/status/1519399784234246147

### Testing with fake data

#### Pushing to the sync directory

First start the sending aw-server instance. For example:

```sh
PORT=5667
cargo run --bin aw-server -- --testing --port $PORT --dbpath test-$PORT.sqlite --device-id $PORT --no-legacy-import
```

You can create some test data by opening `http://localhost:5667/#/stopwatch` and creating a few events.

Then run `cargo run --bin aw-sync-rust -- --port 5667` to sync your instance's buckets with the target directory.

#### Pulling from the sync directory

Now to sync things back from the sync directory into another instance.

First, lets start another instance:

```sh
PORT=5668
cargo run --bin aw-server -- --testing --port $PORT --dbpath test-$PORT.sqlite --device-id $PORT --no-legacy-import
```

Now run `cargo run --bin aw-sync -- --port 5668` to pull buckets from the sync dir (retrieving events from the 5667 instance) and push buckets from the 5668 instance to the sync dir.
