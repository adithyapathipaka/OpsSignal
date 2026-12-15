# Changelog

All notable changes to OpsSignal are listed here, newest first. The format
follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and versions
follow [Semantic Versioning](https://semver.org/). Pre-releases (`-beta.N`)
may still change config keys, the Python API and the SQLite schema.

The Python packages use PEP 440 spelling for the same version, so
`1.0.0-beta.1` is `1.0.0b1` on PyPI.

## [Unreleased]

Changes merged to `main` that are not in a release yet. They will ship in
the next tag.

### Added

- **Replay after a crash:** signals a crashed or killed process left
  `pending` (or `grouped` with a digest that never went out) are delivered
  again. A client replays in the background when it starts
  (`storage.replay.on_start`, on by default), and `opssignal replay`, Python
  `opssignal.replay()`, C `signal_replay` and Rust `SignalClient::replay`
  run it on demand. Only signals older than `older_than` (5m) and newer than
  `max_age` (1d) are picked up; `--failed` also retries failed and partial
  ones. Providers that already delivered a signal are skipped, its first
  dedup/rate-limit decision stands, and an incident resolved or sent again
  since is not resent. Processes sharing the SQLite file claim each signal
  once, in a new `replays` table. One-shot CLI commands other than `replay`
  don't replay on start. See the new "Replay after a crash" docs page.

### Upgrading

- **Startup replay is on.** The first client built after upgrading sends
  any signal its SQLite file holds as `pending` or `grouped` from the last
  day (and at least 5 minutes old), to the providers that didn't get it.
  To review them first, set `storage.replay.on_start: false`, look at
  `SELECT * FROM signals WHERE delivery_status IN ('pending', 'grouped')`,
  then run `opssignal replay` (or `--max-age` to narrow the window).

### Security

- **YAML parser replaced:** config files are now read with
  [`serde-saphyr`](https://crates.io/crates/serde-saphyr), a maintained
  pure-Rust parser, instead of the deprecated `serde_yaml` and its C-to-Rust
  `unsafe-libyaml` port (RUSTSEC-2024-0449, no longer ignored in
  `deny.toml`). Files mean the same thing as before: `yes`/`no`/`on`/`off`
  and `017` stay strings, `<<` is not a merge key, duplicate keys and unknown
  `!tags` are errors, and `${VAR}` and secret placeholders work as before.
  Parse errors give a line and column but never quote the file, which may
  hold an inline token.
- **Dependency security updates** for advisories published since
  `1.0.0-beta.3`: `rusqlite` 0.31 -> 0.41, which bundles SQLite 3.54
  (CVE-2026-119375, RUSTSEC-2026-0459), and `lettre` 0.11.26 (SMTP command
  and header injection, STARTTLS reply injection and DoS fixes). Also
  updated: `serde_json` 1.0.157, `url` 2.5.9, `quinn-udp` 0.5.16 and
  `tokio` 1.54. No API or config changes.

## [1.0.0-beta.3] - 2026-11-02

Third beta: close the loop on an alert, batch noisy runs into one message,
and find out whether a signal was delivered. Configs written for
`1.0.0-beta.2` keep working unchanged. The SQLite file gains an `alerts`
table, created on first use, and Rust code that matches on
`DeliveryStatus` strings should expect lowercase values.

### Added

- **Grouping and digests:** a route can set `group_by` (signal fields or
  `metadata.<key>`) and `group_wait` to hold matching signals and send one
  digest per group instead of one message each, so a dbt run with 40 failing
  tests posts once. The digest is a normal signal (title, member list,
  highest severity, `metadata.digest` for templates) sent to the route's
  providers in its `mode`; other routes still send at once. A grouped route's
  `dedup` drops repeats before they join, and its `rate_limit` counts
  digests. Members are stored as `grouped` and take the digest's outcome.
  Flushing (Python `atexit`, C `signal_flush`, Rust drop) sends open groups,
  and the new `opssignal notify-batch` sends newline-delimited JSON signals
  and their digests in one run. Groups are per process
  ([#36](https://github.com/adithyapathipaka/OpsSignal/pull/36)).
- **Acknowledge and resolve:** a signal's new `action` (`trigger` by default,
  `acknowledge`, `resolve`) acts on the alert its dedup key names. PagerDuty
  acknowledges or resolves the incident, Opsgenie acknowledges or closes the
  alert, Slack with the new `bot_token` and `channel` mode updates the
  alert's message in place, and other providers that got the alert are sent
  an "Acknowledged"/"Resolved" message. It goes to the providers that got the
  alert (tracked in a new `alerts` table in the SQLite file), is never held
  back by a route's `dedup` or `rate_limit`, and with no record of the alert
  goes only to PagerDuty and Opsgenie, which resolve by key. Python gets
  `acknowledge()`, `resolve()` and `notify(action=...)`, the CLI gets
  `opssignal acknowledge` and `opssignal resolve`, C takes `"action"` in the
  JSON, and the Airflow adapter gets `success_callback`, which resolves the
  task's failure alert. Signal JSON input may now leave out any field;
  validation reports the ones a signal needs
  ([#35](https://github.com/adithyapathipaka/OpsSignal/pull/35)).
- **Delivery results in Python and C:** `opssignal.send()` takes the same
  arguments as `notify()` plus `timeout`, waits for delivery and returns a
  `DeliveryResult` with the overall status (`delivered`, `partial`, `failed`,
  `skipped` or `grouped`), each provider's result, and the signal's id and dedup key.
  The C library gets `signal_send(json, timeout_ms, &result_json)`, which
  returns the same result as JSON. `notify()` and `signal_notify_async` are
  unchanged and stay fire-and-forget. `send()` takes `action` too, so an
  acknowledge or resolve can wait for its result. In Rust,
  `SignalClient::send` returns the same `SendReport`
  ([#34](https://github.com/adithyapathipaka/OpsSignal/pull/34)).

### Changed

- Rust API: `DeliveryStatus` now serializes in lowercase (`"delivered"`),
  matching the SQLite history and the CLI
  ([#34](https://github.com/adithyapathipaka/OpsSignal/pull/34)).

## [1.0.0-beta.2] - 2026-10-21

Second beta: send one signal to several places at once, shape each
provider's message, and keep noisy routes quiet. Configs written for
`1.0.0-beta.1` keep working unchanged, except that a misspelled key inside
a route's `match` is now reported instead of silently matching everything.

### Added

- **Fan-out delivery:** a route can set `mode: fanout` to deliver to every
  provider it lists at once, each retried on its own, so a provider that
  already got the signal is never sent it again because another failed.
  `failover` stays the default. A fan-out that reaches only some providers
  is reported as partial, with each provider's result, and the CLI exits 1
  ([#26](https://github.com/adithyapathipaka/OpsSignal/pull/26)).
- **Message templates per provider:** an optional `template` block under any
  provider replaces parts of its message with Jinja text, such as Slack's
  `text`, PagerDuty's `summary`, Teams' `title`/`text`, Opsgenie's
  `message`/`description`, email's `subject`/`body`, console's line, or the
  whole webhook JSON `body`. Templates see every signal field plus
  `metadata.*`. Syntax errors, unknown parts and unknown variables fail at
  load time; a template that fails at send time falls back to the built-in
  format, so the alert still goes out. Configs without templates send
  exactly what they did before. Python and the C library get this from the
  config, with no API change
  ([#32](https://github.com/adithyapathipaka/OpsSignal/pull/32)).
- `opssignal preview` prints what each provider would be sent for a signal,
  without sending or recording it, and `opssignal notify`/`preview` take
  `--metadata` as a JSON object
  ([#32](https://github.com/adithyapathipaka/OpsSignal/pull/32)).
- **Dedup and rate limits per route:** `dedup: 30m` sends each incident (dedup
  key) at most once per window, and `rate_limit: {max: 10, per: 1h}` caps how
  many signals a route sends. Held-back signals are stored with status
  `skipped`. The history lives in the SQLite file, so it holds across
  processes on one host (cron, Airflow tasks, the CLI) and across restarts.
  A failed send never suppresses the next one. The CLI exits 0 for a
  suppressed signal and prints the reason
  ([#31](https://github.com/adithyapathipaka/OpsSignal/pull/31)).

### Changed

- Rust API: `ConsoleProvider` is now a struct built with
  `ConsoleProvider::new()`, the `Provider` trait has a `preview` method
  with a default, so existing implementations still compile, and
  `DeliveryResult` gains a `Partial` status with per-provider results.
- The SQLite sink keeps one `deliveries` row per signal and provider, so a
  signal's history shows which providers already have it.
- PyPI pages for `opssignal`, `opssignal-aws`, `opssignal-gcp` and
  `opssignal-azure` get a project description, links, keywords and
  classifiers ([#25](https://github.com/adithyapathipaka/OpsSignal/pull/25)).
  PyPI fixes a version's metadata at its first upload, so this shows from
  the next release; the `1.0.0b1` pages stay without a description.

### Fixed

- An unknown key inside a route's `match` (such as `enviroment: prod`) is now
  a load-time error. It used to be ignored, so the route matched every signal
  ([#31](https://github.com/adithyapathipaka/OpsSignal/pull/31)).

## [1.0.0-beta.1] - 2026-10-20

First public build, published to PyPI (`pip install --pre opssignal`) and
crates.io (`opssignal-core`, `opssignal-cli`).

### Added

- **Providers:** Slack, Microsoft Teams, PagerDuty (Events API v2),
  Opsgenie, email (SMTP, or Amazon SES with `opssignal[aws]`), generic
  webhook and console. A route lists providers in order and delivery stops
  at the first one that succeeds, so later providers are fallbacks. Each
  provider gets up to 3 attempts with backoff.
- **Config sources:** local file, `https://`, `s3://`, `gs://`, `az://`,
  AWS AppConfig (`appconfig://`), Azure App Configuration
  (`azappconfig://`), and DynamoDB, Firestore and Cosmos DB items.
- **Live reload** every 60 seconds (`SIGNAL_CONFIG_REFRESH_SECS`); a broken
  edit is logged and skipped. Remote configs are cached locally and used
  when the source is unreachable.
- **Layered configs** with `extends:` or a comma-separated `SIGNAL_CONFIG`
  list: a platform default file plus per-team files.
- **Secrets:** `${VAR}`, `${aws-sm:...}`, `${gcp-sm:...}` and
  `${azure-kv:...}` references, cached in memory only.
- **Reliability:** every signal is stored in SQLite as `pending` before
  delivery, then marked `delivered` or `failed`. In-flight signals are
  flushed on exit (Rust drop, Python `atexit`, C `signal_flush`).
- **Python:** `notify()` with full signal context, an Airflow
  `failure_callback`, and a dbt adapter (`run_results.json` or a
  `dbtRunner` callback).
- **CLI:** `opssignal notify`, which exits non-zero when an alert was not
  delivered.
- **C ABI** in `crates/ffi` for C hosts and future bindings.
- **Packaging:** a cloud-free base package with `opssignal[aws]`, `[gcp]`,
  `[azure]` and `[all]` extras, and matching cargo features for the CLI
  and C library. abi3 wheels for Python 3.9+ on Linux (glibc and musl,
  x86_64 and aarch64), Windows x86_64 and macOS arm64 (the macOS wheel was
  added to `1.0.0b1` on 2026-10-21). The Rust crates need Rust 1.89+.

### Known limitations

- No fan-out: to send one signal to two places, use two routes.
- Signals left `pending` or `failed` are kept but not redelivered later.
- SQLite is the only sink; a team config file can add routes but not
  remove inherited ones.

[Unreleased]: https://github.com/adithyapathipaka/OpsSignal/compare/v1.0.0-beta.3...HEAD
[1.0.0-beta.3]: https://github.com/adithyapathipaka/OpsSignal/compare/v1.0.0-beta.2...v1.0.0-beta.3
[1.0.0-beta.2]: https://github.com/adithyapathipaka/OpsSignal/compare/v1.0.0-beta.1...v1.0.0-beta.2
[1.0.0-beta.1]: https://github.com/adithyapathipaka/OpsSignal/releases/tag/v1.0.0-beta.1
