//! Replay: delivers the signals that a crashed or killed process left
//! unfinished in the SQLite file.
//!
//! Every signal is stored as `pending` before delivery starts (see
//! [`crate::sink::SignalSink`]), and a signal held for a digest is
//! stored as `grouped` until the digest goes out. A process that dies
//! in between leaves those rows behind. Replay finds them once they are
//! older than [`ReplayOptions::older_than`], claims them, and sends each
//! one again to the providers that don't have it yet.
//!
//! Several processes can share the file and replay at once: a claim is
//! taken inside an `IMMEDIATE` transaction, so each row goes to one of
//! them, and a claim whose replayer died expires after [`LEASE`].
//! Coordinating hosts that don't share the file is out of scope for the
//! embedded SDK.

use crate::routing::Window;
use crate::signal::{Signal, SignalError};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::sync::Mutex;
use std::time::Duration;

/// How long a process waits on another one holding the file's write
/// lock before giving up.
const BUSY_TIMEOUT: Duration = Duration::from_secs(2);

/// How long a claim keeps other processes off a row. A replayer that
/// dies mid-send loses its claim after this, and the row is tried
/// again.
pub const LEASE: Duration = Duration::from_secs(10 * 60);

/// How many times one signal is claimed before replay gives up on it,
/// so a signal that crashes the process every time can't do so forever.
pub const MAX_ATTEMPTS: u32 = 3;

/// Which stored signals a replay picks up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplayOptions {
    /// Only signals stored at least this long ago. It must be longer
    /// than any delivery still running in a live process takes, or a
    /// replay could send a signal that process is still sending.
    pub older_than: Duration,
    /// Signals stored longer ago than this are left alone: an alert
    /// from last week is noise, not news.
    pub max_age: Duration,
    /// Also retry signals whose delivery finished `failed` or
    /// `partial`, sending them only to the providers that failed.
    pub include_failed: bool,
    /// At most this many signals per call, oldest first.
    pub limit: usize,
}

pub const DEFAULT_OLDER_THAN: Duration = Duration::from_secs(5 * 60);
pub const DEFAULT_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);
pub const DEFAULT_LIMIT: usize = 100;

/// Read from JSON (the C library's `signal_replay`) with every field
/// optional: `{"older_than": "5m", "max_age": "1d", "include_failed":
/// false, "limit": 100}`. Durations take `30s`, `10m`, `2h`, `1d` or a
/// number of seconds.
impl<'de> Deserialize<'de> for ReplayOptions {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Raw {
            older_than: Option<Window>,
            max_age: Option<Window>,
            include_failed: Option<bool>,
            limit: Option<usize>,
        }
        let raw = Raw::deserialize(d)?;
        let default = ReplayOptions::default();
        Ok(ReplayOptions {
            older_than: raw.older_than.map_or(default.older_than, |w| w.0),
            max_age: raw.max_age.map_or(default.max_age, |w| w.0),
            include_failed: raw.include_failed.unwrap_or(default.include_failed),
            limit: raw.limit.unwrap_or(default.limit),
        })
    }
}

impl Default for ReplayOptions {
    fn default() -> Self {
        ReplayOptions {
            older_than: DEFAULT_OLDER_THAN,
            max_age: DEFAULT_MAX_AGE,
            include_failed: false,
            limit: DEFAULT_LIMIT,
        }
    }
}

/// What a replay did.
#[derive(Debug, Clone, Default, Serialize)]
pub struct ReplayReport {
    /// One entry per signal this call claimed, in the order they were
    /// replayed, with the new outcome stored for it.
    pub replayed: Vec<crate::delivery::SendReport>,
    /// Unfinished signals older than `max_age`, left as they are.
    pub too_old: usize,
}

/// A stored signal this process has claimed for replay.
#[derive(Debug, Clone)]
pub(crate) struct Claimed {
    pub signal: Signal,
    /// The `delivery_status` it was stored with: `pending`, `grouped`,
    /// `failed` or `partial`.
    pub status: String,
}

pub(crate) struct ReplayStore {
    conn: Mutex<Connection>,
    /// Names this process's claims.
    owner: String,
}

impl ReplayStore {
    pub(crate) fn open(path: &str) -> Result<Self, SignalError> {
        let err = |e: rusqlite::Error| SignalError::Sink(format!("replay store: {e}"));
        let conn = Connection::open(path).map_err(err)?;
        conn.busy_timeout(BUSY_TIMEOUT).map_err(err)?;
        // Added in beta.4; an older database gets the table and index
        // on its next open. The signals table exists already: the sink
        // is opened first.
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS replays (
                signal_id TEXT PRIMARY KEY,
                owner TEXT NOT NULL,
                claimed_at INTEGER NOT NULL,
                attempts INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_signals_status ON signals(delivery_status);",
        )
        .map_err(err)?;
        Ok(ReplayStore {
            conn: Mutex::new(conn),
            owner: uuid::Uuid::new_v4().to_string(),
        })
    }

    /// Claims up to `opts.limit` unfinished signals, oldest first, and
    /// counts the ones too old to replay. `grouped_wait` is the longest
    /// `group_wait` of the routes in effect: a `grouped` row is only
    /// unfinished once its digest is overdue.
    pub(crate) fn claim(
        &self,
        opts: &ReplayOptions,
        grouped_wait: Duration,
        now_ms: i64,
    ) -> Result<(Vec<Claimed>, usize), SignalError> {
        self.try_claim(opts, grouped_wait, now_ms)
            .map_err(|e| SignalError::Sink(format!("replay store: {e}")))
    }

    fn try_claim(
        &self,
        opts: &ReplayOptions,
        grouped_wait: Duration,
        now_ms: i64,
    ) -> rusqlite::Result<(Vec<Claimed>, usize)> {
        let statuses = if opts.include_failed {
            "('pending', 'grouped', 'failed', 'partial')"
        } else {
            "('pending', 'grouped')"
        };
        let at = |ms: i64| ms_to_rfc3339(now_ms - ms);
        let newest = at(millis(opts.older_than));
        let newest_grouped = at(millis(opts.older_than) + millis(grouped_wait));
        let oldest = at(millis(opts.max_age));
        let lease_cutoff = now_ms - millis(LEASE);
        let limit = i64::try_from(opts.limit).unwrap_or(i64::MAX);

        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        // IMMEDIATE takes the write lock up front, so two processes
        // can't both claim the same row.
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let rows: Vec<(String, String, String)> = {
            let mut stmt = tx.prepare(&format!(
                "SELECT s.id, s.delivery_status, s.payload_json FROM signals s
                 LEFT JOIN replays r ON r.signal_id = s.id
                 WHERE s.delivery_status IN {statuses}
                   AND julianday(s.timestamp) >= julianday(?1)
                   AND julianday(s.timestamp) <= julianday(
                       CASE s.delivery_status WHEN 'grouped' THEN ?2 ELSE ?3 END)
                   AND (r.signal_id IS NULL
                        OR (r.claimed_at < ?4 AND r.attempts < ?5))
                 ORDER BY julianday(s.timestamp), s.rowid
                 LIMIT ?6"
            ))?;
            let rows = stmt.query_map(
                rusqlite::params![
                    oldest,
                    newest_grouped,
                    newest,
                    lease_cutoff,
                    MAX_ATTEMPTS,
                    limit
                ],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        let too_old: i64 = tx.query_row(
            &format!(
                "SELECT COUNT(*) FROM signals WHERE delivery_status IN {statuses}
                 AND julianday(timestamp) < julianday(?1)"
            ),
            [&oldest],
            |r| r.get(0),
        )?;

        let mut claimed = Vec::with_capacity(rows.len());
        for (id, status, payload) in rows {
            tx.execute(
                "INSERT INTO replays (signal_id, owner, claimed_at, attempts)
                 VALUES (?1, ?2, ?3, 1)
                 ON CONFLICT(signal_id) DO UPDATE SET owner = excluded.owner,
                 claimed_at = excluded.claimed_at, attempts = attempts + 1",
                rusqlite::params![id, self.owner, now_ms],
            )?;
            match serde_json::from_str::<Signal>(&payload) {
                Ok(signal) => claimed.push(Claimed { signal, status }),
                // Claimed all the same, so a row that can't be read is
                // given up on after MAX_ATTEMPTS instead of every time.
                Err(e) => tracing::error!("cannot replay signal {id}: stored payload: {e}"),
            }
        }
        // Claims on signals too old to replay can't keep anything off.
        tx.execute(
            "DELETE FROM replays WHERE claimed_at < ?1",
            [now_ms - millis(opts.max_age) - millis(LEASE)],
        )?;
        tx.commit()?;
        Ok((claimed, usize::try_from(too_old).unwrap_or_default()))
    }

    /// Lets other processes take the claims this one didn't get to,
    /// such as when a replay ran out of time, without counting it as
    /// an attempt.
    pub(crate) fn release(&self, signal: &Signal) {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        if let Err(e) = conn.execute(
            "UPDATE replays SET claimed_at = 0, attempts = MAX(attempts - 1, 0)
             WHERE signal_id = ?1 AND owner = ?2",
            rusqlite::params![signal.id.to_string(), self.owner],
        ) {
            tracing::error!("replay store: release failed: {e}");
        }
    }

    /// The providers that already delivered `signal`.
    pub(crate) fn delivered(&self, signal: &Signal) -> HashSet<String> {
        let query = || -> rusqlite::Result<HashSet<String>> {
            let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
            let mut stmt = conn.prepare(
                "SELECT provider FROM deliveries WHERE signal_id = ?1 AND status = 'delivered'",
            )?;
            let rows = stmt.query_map([signal.id.to_string()], |r| r.get(0))?;
            rows.collect()
        };
        query().unwrap_or_else(|e| {
            tracing::error!("replay store: reading deliveries failed: {e}");
            HashSet::new()
        })
    }

    /// When a `resolve` for `signal`'s incident was stored after it, so
    /// replaying the alert would reopen an incident that is over.
    pub(crate) fn resolved_after(&self, signal: &Signal) -> Option<String> {
        let key = signal.dedup_key.as_deref()?;
        let query = || -> rusqlite::Result<Option<String>> {
            let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
            conn.query_row(
                "SELECT timestamp FROM signals
                 WHERE dedup_key = ?1 AND id != ?2
                   AND json_extract(payload_json, '$.action') = 'resolve'
                   AND julianday(timestamp) > julianday(?3)
                 ORDER BY julianday(timestamp) LIMIT 1",
                rusqlite::params![key, signal.id.to_string(), signal.timestamp.to_rfc3339()],
                |r| r.get(0),
            )
            .optional()
        };
        query().unwrap_or_else(|e| {
            tracing::error!("replay store: reading later resolves failed: {e}");
            None
        })
    }
}

/// Whether `signal` is a digest: those are rebuilt from their members
/// rather than replayed, since the route that sent one isn't stored.
pub(crate) fn is_digest(signal: &Signal) -> bool {
    signal
        .dedup_key
        .as_deref()
        .is_some_and(|k| k.starts_with("digest:"))
        && signal.metadata.get("digest").is_some()
}

fn ms_to_rfc3339(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .unwrap_or_default()
        .to_rfc3339()
}

fn millis(d: Duration) -> i64 {
    i64::try_from(d.as_millis()).unwrap_or(i64::MAX / 4)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::delivery::{DeliveryResult, DeliveryStatus, ProviderOutcome};
    use crate::signal::{Action, SignalInput};
    use crate::sink::{SignalSink, SqliteSink};

    fn temp_db() -> String {
        std::env::temp_dir()
            .join(format!("opssignal-replay-{}.db", uuid::Uuid::new_v4()))
            .to_string_lossy()
            .into_owned()
    }

    fn signal_at(title: &str, minutes_ago: i64) -> Signal {
        let mut s = Signal::from_input(SignalInput {
            source: "airflow".into(),
            event_type: "task_failed".into(),
            title: title.into(),
            ..Default::default()
        });
        s.timestamp -= chrono::Duration::minutes(minutes_ago);
        s
    }

    fn store(db: &str) -> (SqliteSink, ReplayStore) {
        let sink = SqliteSink::open(db).expect("sink");
        let store = ReplayStore::open(db).expect("store");
        (sink, store)
    }

    fn titles(claimed: &[Claimed]) -> Vec<&str> {
        claimed.iter().map(|c| c.signal.title.as_str()).collect()
    }

    fn now() -> i64 {
        chrono::Utc::now().timestamp_millis()
    }

    #[test]
    fn claims_unfinished_signals_in_the_age_window_oldest_first() {
        let db = temp_db();
        let (sink, store) = store(&db);
        sink.record(&signal_at("recent", 1)).expect("record");
        sink.record(&signal_at("b", 10)).expect("record");
        sink.record(&signal_at("a", 30)).expect("record");
        sink.record(&signal_at("ancient", 3 * 24 * 60))
            .expect("record");
        let done = signal_at("done", 20);
        sink.complete(
            &done,
            &DeliveryResult {
                status: DeliveryStatus::Delivered,
                ..DeliveryResult::pending()
            },
        )
        .expect("complete");

        let (claimed, too_old) = store
            .claim(&ReplayOptions::default(), Duration::ZERO, now())
            .expect("claim");
        assert_eq!(titles(&claimed), ["a", "b"]);
        assert_eq!(too_old, 1);
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn a_claim_keeps_other_replayers_off_until_its_lease_ends() {
        let db = temp_db();
        let (sink, first) = store(&db);
        let second = ReplayStore::open(&db).expect("second process");
        sink.record(&signal_at("a", 10)).expect("record");

        let t = now();
        assert_eq!(
            first
                .claim(&ReplayOptions::default(), Duration::ZERO, t)
                .expect("claim")
                .0
                .len(),
            1
        );
        assert!(second
            .claim(&ReplayOptions::default(), Duration::ZERO, t)
            .expect("claim")
            .0
            .is_empty());

        let after_lease = t + millis(LEASE) + 1;
        let (claimed, _) = second
            .claim(&ReplayOptions::default(), Duration::ZERO, after_lease)
            .expect("claim");
        assert_eq!(titles(&claimed), ["a"]);
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn gives_up_on_a_signal_after_max_attempts() {
        let db = temp_db();
        let (sink, store) = store(&db);
        sink.record(&signal_at("crashes us", 10)).expect("record");
        let mut t = now();
        for _ in 0..MAX_ATTEMPTS {
            assert_eq!(
                store
                    .claim(&ReplayOptions::default(), Duration::ZERO, t)
                    .expect("claim")
                    .0
                    .len(),
                1
            );
            t += millis(LEASE) + 1;
        }
        assert!(store
            .claim(&ReplayOptions::default(), Duration::ZERO, t)
            .expect("claim")
            .0
            .is_empty());
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn released_claims_can_be_taken_again_at_once() {
        let db = temp_db();
        let (sink, store) = store(&db);
        sink.record(&signal_at("a", 10)).expect("record");
        let t = now();
        let (claimed, _) = store
            .claim(&ReplayOptions::default(), Duration::ZERO, t)
            .expect("claim");
        store.release(&claimed[0].signal);
        assert_eq!(
            store
                .claim(&ReplayOptions::default(), Duration::ZERO, t)
                .expect("claim")
                .0
                .len(),
            1
        );
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn grouped_rows_wait_for_their_digest_to_be_overdue() {
        let db = temp_db();
        let (sink, store) = store(&db);
        let held = signal_at("held", 10);
        sink.complete(
            &held,
            &DeliveryResult {
                status: DeliveryStatus::Grouped,
                ..DeliveryResult::pending()
            },
        )
        .expect("complete");
        let one_hour = Duration::from_secs(3600);
        assert!(store
            .claim(&ReplayOptions::default(), one_hour, now())
            .expect("claim")
            .0
            .is_empty());
        assert_eq!(
            store
                .claim(&ReplayOptions::default(), Duration::ZERO, now())
                .expect("claim")
                .0
                .len(),
            1
        );
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn failed_signals_only_with_include_failed() {
        let db = temp_db();
        let (sink, store) = store(&db);
        let failed = signal_at("failed", 10);
        sink.complete(
            &failed,
            &DeliveryResult {
                status: DeliveryStatus::Failed,
                ..DeliveryResult::pending()
            },
        )
        .expect("complete");
        assert!(store
            .claim(&ReplayOptions::default(), Duration::ZERO, now())
            .expect("claim")
            .0
            .is_empty());
        let opts = ReplayOptions {
            include_failed: true,
            ..ReplayOptions::default()
        };
        let (claimed, _) = store.claim(&opts, Duration::ZERO, now()).expect("claim");
        assert_eq!(claimed[0].status, "failed");
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn knows_which_providers_already_delivered() {
        let db = temp_db();
        let (sink, store) = store(&db);
        let s = signal_at("a", 10);
        for (p, status) in [
            ("slack", DeliveryStatus::Delivered),
            ("pagerduty", DeliveryStatus::Pending),
        ] {
            sink.provider_outcome(
                &s,
                &ProviderOutcome {
                    provider: p.into(),
                    status,
                    error: None,
                    attempts: 1,
                },
            )
            .expect("outcome");
        }
        assert_eq!(store.delivered(&s), HashSet::from(["slack".to_string()]));
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn finds_a_later_resolve_of_the_same_incident() {
        let db = temp_db();
        let (sink, store) = store(&db);
        let alert = signal_at("a", 30);
        sink.record(&alert).expect("record");
        assert_eq!(store.resolved_after(&alert), None);

        let mut resolve = Signal::from_input(SignalInput {
            dedup_key: alert.dedup_key.clone(),
            action: Action::Resolve,
            source: "airflow".into(),
            event_type: "resolve".into(),
            title: "a".into(),
            ..Default::default()
        });
        resolve.timestamp -= chrono::Duration::minutes(5);
        sink.record(&resolve).expect("record");
        assert!(store.resolved_after(&alert).is_some());
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn options_read_from_json_default_what_is_left_out() {
        let opts: ReplayOptions =
            serde_json::from_str(r#"{"older_than": "10m", "include_failed": true}"#).expect("json");
        assert_eq!(opts.older_than, Duration::from_secs(600));
        assert!(opts.include_failed);
        assert_eq!(opts.max_age, DEFAULT_MAX_AGE);
        assert!(serde_json::from_str::<ReplayOptions>(r#"{"olderthan": 1}"#).is_err());
    }
}
