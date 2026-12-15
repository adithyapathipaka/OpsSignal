# Replay after a crash

!!! info "Added in v1.0.0-beta.4"
    Deliver the signals a crashed or killed process left unfinished.

Every signal is saved to the SQLite file as `pending` before delivery starts,
and a signal held for a [digest](configuration.md#grouping-and-digests) is
saved as `grouped` until the digest goes out. If the process dies in between
(an OOM kill, a pod eviction, a `kill -9`, an Airflow worker restart), the row
stays behind and nobody gets the alert. Replay finds those rows and sends them.

## Running it

Pick whichever fits how your processes live:

=== "On start (default)"

    ```yaml
    storage:
      path: /var/lib/opssignal/signals.db
      replay:
        on_start: true   # the default
        older_than: 5m   # default
        max_age: 1d      # default
    ```

    Each client replays in the background when it is built, without delaying
    the caller: a Rust `SignalClient`, the Python package's client (built on
    the first `notify()`), and the C library's. Flushing waits for it like any
    delivery. Set `on_start: false` to replay only on demand.

    One-shot CLI commands (`notify`, `resolve`, ...) don't replay on start,
    since they exit as soon as their own signal is sent; use
    `opssignal replay` there.

=== "CLI / cron"

    ```bash
    # every 10 minutes, on each host that writes the file
    opssignal replay
    opssignal replay --failed --older-than 10m --max-age 6h
    ```

    Best when signals come from short-lived processes such as Airflow tasks
    or CI jobs. See [`opssignal replay`](cli.md#opssignal-replay).

=== "Python"

    ```python
    import opssignal

    for result in opssignal.replay(older_than=300, include_failed=True):
        print(result.signal_id, result.status)
    ```

=== "Rust"

    ```rust
    use opssignal_core::replay::ReplayOptions;

    let report = client.replay(&ReplayOptions::default(), Duration::from_secs(60))?;
    ```

=== "C"

    ```c
    char *report = NULL;
    CResult r = signal_replay("{\"older_than\": \"5m\"}", 60000, &report);
    /* ... */
    signal_free_string(report);
    ```

!!! warning "Upgrading to v1.0.0-beta.4"
    The first client built after the upgrade sends any `pending` or `grouped`
    signal from the last day that is at least 5 minutes old. To review those
    first, set `storage.replay.on_start: false`, query
    `SELECT * FROM signals WHERE delivery_status IN ('pending', 'grouped')`,
    then run `opssignal replay` (narrow it with `--max-age`).

## What gets replayed

| Stored status | Replayed? |
|---|---|
| `pending` | Yes, once it is older than `older_than`. |
| `grouped` | Yes, once it is older than `older_than` plus the longest `group_wait` of your routes: its digest is overdue. |
| `failed`, `partial` | Only with `--failed` (`include_failed`). |
| `delivered`, `skipped` | Never. |

Signals stored longer ago than `max_age` are left alone and counted as
`too_old` in the report: an alert from last week is noise, not news.

`older_than` must be longer than any delivery that is still running in a live
process can take, or a replay could send a signal that process is still
sending. Five minutes leaves room for three attempts with backoff against slow
providers.

## How each signal is sent

- **Through the routes in effect now.** A replay after a config fix sends to
  the fixed providers.
- **Never twice to the same provider.** Providers whose `deliveries` row is
  already `delivered` are skipped, and a failover chain that delivered is
  done. The stored `provider` lists both the earlier and the replayed ones.
- **Dedup and rate limits keep their first decision.** A signal admitted
  when it was raised stays admitted and does not count against `rate_limit`
  again. One that was a duplicate when it was raised stays a duplicate. If the
  same incident (dedup key) was sent again after it, the replay is held back
  as `skipped`, because people already have a newer copy.
- **A resolved incident stays resolved.** A trigger with a later `resolve`
  for its dedup key is stored as `skipped` instead of reopening the alert.
- **Acknowledge and resolve** go to the providers holding the alert, as when
  they were sent. Signals are replayed oldest first, so an alert goes out
  before the resolve that followed it.
- **Grouping:** `grouped` members join a new group in the replaying process
  and go out in a digest after `group_wait` (or on flush; the CLI flushes
  before it exits). A digest interrupted mid-send is stored as `failed`, and
  its members are replayed into a new digest instead, since the route that
  sent it isn't stored. A provider that got the interrupted digest may then
  see the new one too.

## Several processes, one file

Every process that shares the SQLite file can replay at the same time. A
signal is claimed inside a write transaction, so only one process sends it.
The claim lives in a `replays` table and expires after 10 minutes, so a
replayer that dies mid-send doesn't block the signal forever. After 3 claims
a signal is given up on, so a signal that crashes the process can't do so in
a loop.

Coordinating hosts that don't share the file (several Airflow workers, each
with its own disk) is not part of the embedded SDK: run replay on each host.
