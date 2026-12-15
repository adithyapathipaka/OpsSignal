//! Route `dedup` and `rate_limit`.
//!
//! The state lives in a `throttle` table of the SQLite file the sink
//! writes to, not in memory, so it holds across every process on the
//! host that shares that file: a CLI run from cron, each Airflow task,
//! and a restarted service all see the same history. Coordinating hosts
//! with each other is out of scope for the embedded SDK.
//!
//! Each admitted send is one row: the route, the signal's dedup key and
//! the time. A route is keyed by a hash of its whole definition, so
//! editing a route starts its history afresh.
//!
//! Every storage error lets the signal through. Throttling exists to
//! cut noise; it must never be the reason an alert went missing.

use crate::routing::{RateLimit, Route, Window};
use crate::signal::{Signal, SignalError};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior};
use sha2::{Digest, Sha256};
use std::sync::Mutex;
use std::time::Duration;

/// How long a process waits on another one holding the file's write
/// lock before giving up (and letting the signal through).
const BUSY_TIMEOUT: Duration = Duration::from_secs(2);

/// How long after a signal is raised its admission is recorded at
/// most: the route checks run straight after the signal is stamped.
const ADMIT_GRACE: Duration = Duration::from_secs(2);

pub(crate) struct Throttle {
    conn: Mutex<Connection>,
}

/// What the table says about a replayed signal's first admission.
enum Prior {
    /// Admitted at `at`, and the incident not sent since.
    Admitted { at: i64 },
    /// The same incident was sent at `at`, after this signal was raised.
    SentAgain { at: i64 },
    /// Held back as a duplicate of an earlier send.
    Duplicate { window: Window },
}

/// The sends recorded for one signal, so they can be taken back if
/// delivery fails.
#[derive(Debug, Default)]
pub(crate) struct Admission {
    rows: Vec<(String, String, i64)>,
}

impl Admission {
    /// Moves out the sends recorded for `route`, so a route whose
    /// delivery happens later (a digest) can release its own.
    pub(crate) fn split_off(&mut self, route: &Route) -> Admission {
        let key = route_key(route);
        let (mine, rest) = std::mem::take(&mut self.rows)
            .into_iter()
            .partition(|(r, _, _)| *r == key);
        self.rows = rest;
        Admission { rows: mine }
    }
}

impl Throttle {
    pub(crate) fn open(path: &str) -> Result<Self, SignalError> {
        let err = |e: rusqlite::Error| SignalError::Sink(format!("throttle store: {e}"));
        let conn = Connection::open(path).map_err(err)?;
        conn.busy_timeout(BUSY_TIMEOUT).map_err(err)?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS throttle (
                route TEXT NOT NULL,
                dedup_key TEXT NOT NULL,
                sent_at INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_throttle_route ON throttle(route, sent_at);",
        )
        .map_err(err)?;
        Ok(Throttle {
            conn: Mutex::new(conn),
        })
    }

    /// Decides whether `route` may send `signal` at `now_ms` (Unix
    /// milliseconds) and, if so, records the send in `admission`. For a
    /// grouped route only `dedup` is checked here: its `rate_limit`
    /// counts digests, through [`Throttle::admit_digest`].
    pub(crate) fn admit(
        &self,
        route: &Route,
        signal: &Signal,
        now_ms: i64,
        admission: &mut Admission,
    ) -> Result<(), String> {
        let rate = if route.is_grouped() {
            None
        } else {
            route.rate_limit
        };
        self.check(
            &route_key(route),
            signal,
            now_ms,
            route.dedup,
            rate,
            admission,
        )
    }

    /// Decides whether a grouped `route` may send the digest `signal`
    /// under its `rate_limit`. Digests are counted apart from the
    /// signals they hold, so the limit caps messages, not members.
    pub(crate) fn admit_digest(
        &self,
        route: &Route,
        signal: &Signal,
        now_ms: i64,
        admission: &mut Admission,
    ) -> Result<(), String> {
        let key = format!("{}#digest", route_key(route));
        self.check(&key, signal, now_ms, None, route.rate_limit, admission)
    }

    fn check(
        &self,
        route_key: &str,
        signal: &Signal,
        now_ms: i64,
        dedup: Option<Window>,
        rate: Option<RateLimit>,
        admission: &mut Admission,
    ) -> Result<(), String> {
        if dedup.is_none() && rate.is_none() {
            return Ok(());
        }
        let key = signal.dedup_key.clone().unwrap_or_default();
        match self.try_admit(route_key, &key, now_ms, dedup, rate) {
            Ok(Ok(())) => {
                admission.rows.push((route_key.to_string(), key, now_ms));
                Ok(())
            }
            Ok(Err(reason)) => Err(reason),
            Err(e) => {
                tracing::error!("throttle check failed, sending anyway: {e}");
                Ok(())
            }
        }
    }

    fn try_admit(
        &self,
        route_key: &str,
        key: &str,
        now_ms: i64,
        dedup: Option<Window>,
        rate: Option<RateLimit>,
    ) -> rusqlite::Result<Result<(), String>> {
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        // IMMEDIATE takes the write lock up front, so two processes
        // can't both see an empty window and both send.
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

        if let Some(window) = dedup {
            let last: Option<i64> = tx
                .query_row(
                    "SELECT MAX(sent_at) FROM throttle WHERE route = ?1 AND dedup_key = ?2",
                    rusqlite::params![route_key, key],
                    |r| r.get(0),
                )
                .optional()?
                .flatten();
            if let Some(last) = last.filter(|&t| now_ms - t < millis(window.0)) {
                return Ok(Err(format!(
                    "duplicate of a signal sent {} ago (dedup {window})",
                    ago(now_ms - last)
                )));
            }
        }
        if let Some(limit) = rate {
            let sent: i64 = tx.query_row(
                "SELECT COUNT(*) FROM throttle WHERE route = ?1 AND sent_at > ?2",
                rusqlite::params![route_key, now_ms - millis(limit.per.0)],
                |r| r.get(0),
            )?;
            if sent >= i64::from(limit.max) {
                return Ok(Err(format!(
                    "rate limit of {} per {} reached",
                    limit.max, limit.per
                )));
            }
        }

        tx.execute(
            "INSERT INTO throttle (route, dedup_key, sent_at) VALUES (?1, ?2, ?3)",
            rusqlite::params![route_key, key, now_ms],
        )?;
        // Rows older than both windows can no longer decide anything.
        let keep = [dedup.map(|w| w.0), rate.map(|l| l.per.0)]
            .into_iter()
            .flatten()
            .max()
            .unwrap_or_default();
        tx.execute(
            "DELETE FROM throttle WHERE route = ?1 AND sent_at <= ?2",
            rusqlite::params![route_key, now_ms - millis(keep)],
        )?;
        tx.commit()?;
        Ok(Ok(()))
    }

    /// [`Throttle::admit`] for a signal being replayed after a crash.
    /// Its first delivery was judged when it was raised, so it is not
    /// judged again as if new:
    ///
    /// - if that admission is still on record (and wasn't released), it
    ///   stands, and is not counted against `rate_limit` a second time.
    ///   With `dedup`, a later send of the same incident means the
    ///   replay would repeat what people already got, so it is held
    ///   back;
    /// - if the signal was a duplicate when it was raised, it stays
    ///   one;
    /// - otherwise (its admission was released after a failure, or has
    ///   aged out of the table) it is judged now like a new signal.
    ///
    /// `released` says the signal's delivery ended `failed`, which
    /// takes its admission back. Storage errors let it through.
    pub(crate) fn readmit(
        &self,
        route: &Route,
        signal: &Signal,
        released: bool,
        now_ms: i64,
        admission: &mut Admission,
    ) -> Result<(), String> {
        let rate = if route.is_grouped() {
            None
        } else {
            route.rate_limit
        };
        if route.dedup.is_none() && rate.is_none() {
            return Ok(());
        }
        let route_key = route_key(route);
        let key = signal.dedup_key.clone().unwrap_or_default();
        let raised = signal.timestamp.timestamp_millis();
        match self.prior_admission(&route_key, &key, raised, released, route.dedup) {
            Ok(Some(Prior::Admitted { at })) => {
                admission.rows.push((route_key, key, at));
                Ok(())
            }
            Ok(Some(Prior::SentAgain { at })) => Err(format!(
                "the same incident was sent again {} ago, after this signal was raised",
                ago(now_ms - at)
            )),
            Ok(Some(Prior::Duplicate { window })) => Err(format!(
                "it was a duplicate when it was raised (dedup {window})"
            )),
            Ok(None) => self.check(&route_key, signal, now_ms, route.dedup, rate, admission),
            Err(e) => {
                tracing::error!("throttle check failed, sending anyway: {e}");
                Ok(())
            }
        }
    }

    fn prior_admission(
        &self,
        route_key: &str,
        key: &str,
        raised: i64,
        released: bool,
        dedup: Option<Window>,
    ) -> rusqlite::Result<Option<Prior>> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let max = |sql: &str, from: i64, to: i64| -> rusqlite::Result<Option<i64>> {
            Ok(conn
                .query_row(sql, rusqlite::params![route_key, key, from, to], |r| {
                    r.get(0)
                })
                .optional()?
                .flatten())
        };
        let grace = raised + millis(ADMIT_GRACE);
        if let Some(window) = dedup {
            // Checked first: the incident's later send may have pruned
            // this signal's own row already.
            let later = max(
                "SELECT MAX(sent_at) FROM throttle
                 WHERE route = ?1 AND dedup_key = ?2 AND sent_at > ?3 AND sent_at <= ?4",
                grace,
                i64::MAX,
            )?;
            if let Some(at) = later {
                return Ok(Some(Prior::SentAgain { at }));
            }
            let earlier = max(
                "SELECT MAX(sent_at) FROM throttle
                 WHERE route = ?1 AND dedup_key = ?2 AND sent_at >= ?3 AND sent_at < ?4",
                raised - millis(window.0),
                raised,
            )?;
            if earlier.is_some() {
                return Ok(Some(Prior::Duplicate { window }));
            }
        }
        if released {
            return Ok(None);
        }
        let own = max(
            "SELECT MIN(sent_at) FROM throttle
             WHERE route = ?1 AND dedup_key = ?2 AND sent_at BETWEEN ?3 AND ?4",
            raised,
            grace,
        )?;
        Ok(own.map(|at| Prior::Admitted { at }))
    }

    /// Forgets the sends of a signal that no provider delivered, so
    /// the next occurrence of the incident is not suppressed as a
    /// duplicate of an alert nobody received.
    pub(crate) fn release(&self, admission: &Admission) {
        if admission.rows.is_empty() {
            return;
        }
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        for (route, key, at) in &admission.rows {
            if let Err(e) = conn.execute(
                "DELETE FROM throttle WHERE rowid IN (SELECT rowid FROM throttle \
                 WHERE route = ?1 AND dedup_key = ?2 AND sent_at = ?3 LIMIT 1)",
                rusqlite::params![route, key, at],
            ) {
                tracing::error!("throttle release failed: {e}");
            }
        }
    }
}

pub(crate) fn route_key(route: &Route) -> String {
    let json = serde_json::to_string(route).unwrap_or_default();
    format!("{:x}", Sha256::digest(json.as_bytes()))
}

fn millis(d: Duration) -> i64 {
    i64::try_from(d.as_millis()).unwrap_or(i64::MAX)
}

fn ago(ms: i64) -> String {
    let secs = ms.max(0) / 1000;
    match secs {
        0..=59 => format!("{secs}s"),
        60..=3599 => format!("{}m", secs / 60),
        _ => format!("{}h", secs / 3600),
    }
}

pub(crate) fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routing::{DeliveryMode, RateLimit, RouteMatch, Window};
    use crate::signal::SignalInput;

    const SEC: i64 = 1000;

    fn route(dedup: Option<u64>, rate: Option<(u32, u64)>) -> Route {
        Route {
            match_rule: RouteMatch {
                severity: vec![],
                environment: None,
                source: None,
            },
            providers: vec!["pagerduty".into()],
            mode: DeliveryMode::Failover,
            dedup: dedup.map(|s| Window(Duration::from_secs(s))),
            rate_limit: rate.map(|(max, per)| RateLimit {
                max,
                per: Window(Duration::from_secs(per)),
            }),
            group_by: None,
            group_wait: None,
        }
    }

    fn signal(title: &str) -> Signal {
        Signal::from_input(SignalInput {
            source: "airflow".into(),
            event_type: "task_failed".into(),
            title: title.into(),
            ..Default::default()
        })
    }

    fn memory() -> Throttle {
        Throttle::open(":memory:").expect("open")
    }

    fn admit(t: &Throttle, route: &Route, signal: &Signal, at: i64) -> Result<(), String> {
        t.admit(route, signal, at, &mut Admission::default())
    }

    #[test]
    fn dedup_suppresses_repeats_inside_the_window_only() {
        let t = memory();
        let r = route(Some(600), None);
        let s = signal("disk full");
        assert!(admit(&t, &r, &s, 0).is_ok());
        let err = admit(&t, &r, &s, 120 * SEC).expect_err("duplicate");
        assert_eq!(err, "duplicate of a signal sent 2m ago (dedup 10m)");
        assert!(admit(&t, &r, &s, 599 * SEC).is_err());
        // The window counts from the last send, not the last repeat, so
        // a long incident re-alerts once per window.
        assert!(admit(&t, &r, &s, 600 * SEC).is_ok());
    }

    #[test]
    fn dedup_keys_are_independent() {
        let t = memory();
        let r = route(Some(600), None);
        assert!(admit(&t, &r, &signal("a"), 0).is_ok());
        assert!(admit(&t, &r, &signal("b"), SEC).is_ok());
        assert!(admit(&t, &r, &signal("a"), 2 * SEC).is_err());
    }

    #[test]
    fn routes_keep_separate_histories() {
        let t = memory();
        let s = signal("a");
        let mut other = route(Some(600), None);
        other.providers = vec!["slack".into()];
        assert!(admit(&t, &route(Some(600), None), &s, 0).is_ok());
        assert!(admit(&t, &other, &s, SEC).is_ok());
    }

    #[test]
    fn rate_limit_is_a_sliding_window_across_keys() {
        let t = memory();
        let r = route(None, Some((2, 60)));
        assert!(admit(&t, &r, &signal("a"), 0).is_ok());
        assert!(admit(&t, &r, &signal("b"), 10 * SEC).is_ok());
        let err = admit(&t, &r, &signal("c"), 20 * SEC).expect_err("limited");
        assert_eq!(err, "rate limit of 2 per 1m reached");
        // The first send leaves the window after 60s.
        assert!(admit(&t, &r, &signal("c"), 61 * SEC).is_ok());
        assert!(admit(&t, &r, &signal("d"), 62 * SEC).is_err());
    }

    #[test]
    fn suppressed_signals_do_not_use_up_the_rate_limit() {
        let t = memory();
        let r = route(Some(600), Some((2, 60)));
        let s = signal("a");
        assert!(admit(&t, &r, &s, 0).is_ok());
        for i in 1..10 {
            assert!(admit(&t, &r, &s, i * SEC).is_err());
        }
        assert!(admit(&t, &r, &signal("b"), 11 * SEC).is_ok());
    }

    #[test]
    fn released_send_no_longer_counts() {
        let t = memory();
        let r = route(Some(600), None);
        let s = signal("a");
        let mut admission = Admission::default();
        assert!(t.admit(&r, &s, 0, &mut admission).is_ok());
        t.release(&admission);
        assert!(admit(&t, &r, &s, SEC).is_ok());
    }

    #[test]
    fn history_is_shared_through_the_file() {
        // Two stores on one file stand in for two processes.
        let db = std::env::temp_dir()
            .join(format!("opssignal-throttle-{}.db", uuid::Uuid::new_v4()))
            .to_string_lossy()
            .into_owned();
        let r = route(Some(600), None);
        let s = signal("a");
        assert!(admit(&Throttle::open(&db).expect("open"), &r, &s, 0).is_ok());
        assert!(admit(&Throttle::open(&db).expect("open"), &r, &s, SEC).is_err());
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn old_rows_are_pruned() {
        let t = memory();
        let r = route(Some(60), None);
        for i in 0..5 {
            assert!(admit(&t, &r, &signal(&i.to_string()), i * 100 * SEC).is_ok());
        }
        let rows: i64 = t
            .conn
            .lock()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM throttle", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 1);
    }

    fn raised_at(title: &str, at: i64) -> Signal {
        let mut s = signal(title);
        s.timestamp = chrono::DateTime::from_timestamp_millis(at).expect("time");
        s
    }

    fn readmit(t: &Throttle, route: &Route, signal: &Signal, now: i64) -> Result<(), String> {
        t.readmit(route, signal, false, now, &mut Admission::default())
    }

    #[test]
    fn readmit_keeps_the_first_admission_and_does_not_count_it_again() {
        let t = memory();
        let r = route(None, Some((1, 600)));
        let first = raised_at("a", 0);
        admit(&t, &r, &first, 0).expect("first");
        assert_eq!(readmit(&t, &r, &first, 60 * SEC), Ok(()));
        // A new signal is still limited: the replay took no second slot.
        assert!(admit(&t, &r, &signal("b"), 61 * SEC).is_err());
    }

    #[test]
    fn readmit_holds_back_an_incident_sent_again_after_it() {
        let t = memory();
        let r = route(Some(60), None);
        let first = raised_at("a", 0);
        admit(&t, &r, &first, 0).expect("first");
        admit(&t, &r, &raised_at("a", 70 * SEC), 70 * SEC).expect("after the window");
        let err = readmit(&t, &r, &first, 80 * SEC).expect_err("repeat");
        assert!(err.contains("sent again"), "{err}");
    }

    #[test]
    fn readmit_keeps_a_duplicate_a_duplicate() {
        let t = memory();
        let r = route(Some(600), None);
        admit(&t, &r, &raised_at("a", 0), 0).expect("first");
        let dup = raised_at("a", 30 * SEC);
        let err = readmit(&t, &r, &dup, 700 * SEC).expect_err("duplicate");
        assert!(err.contains("duplicate when it was raised"), "{err}");
    }

    #[test]
    fn readmit_judges_a_released_signal_as_new() {
        let t = memory();
        let r = route(Some(600), None);
        let failed = raised_at("a", 0);
        let mut admission = Admission::default();
        t.readmit(&r, &failed, true, 60 * SEC, &mut admission)
            .expect("nothing on record");
        assert_eq!(admission.rows.len(), 1, "counted now");
    }
}
