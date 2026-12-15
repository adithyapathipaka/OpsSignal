#![forbid(unsafe_code)]

mod chain;
#[cfg(feature = "object-store")]
mod cloud;
pub mod config;
pub mod delivery;
pub mod group;
mod inflight;
mod lifecycle;
pub mod providers;
mod reload;
pub mod replay;
pub mod routing;
pub mod secrets;
pub mod signal;
pub mod sink;
pub mod source;
pub mod template;
mod throttle;

const MAX_RETRY_ATTEMPTS: u32 = 3;
const INITIAL_BACKOFF_MS: u64 = 200;

/// How long dropping a [`SignalClient`] waits for fire-and-forget
/// deliveries still in flight.
pub const DEFAULT_FLUSH_TIMEOUT: Duration = Duration::from_secs(5);

use config::{Config, SinkKind};
use delivery::{DeliveryResult, DeliveryStatus, Provider, ProviderOutcome, SendReport};
use group::{Added, Closed, Groups, Member};
use inflight::InFlight;
use lifecycle::{AlertBook, OpenAlert};
use providers::{
    console::ConsoleProvider, email::EmailProvider, opsgenie::OpsgenieProvider,
    pagerduty::PagerDutyProvider, slack::SlackProvider, teams::TeamsProvider,
    webhook::WebhookProvider,
};
use replay::{Claimed, ReplayOptions, ReplayReport, ReplayStore};
use routing::{DeliveryPlan, RoutingConfig};
use signal::{Signal, SignalError, SignalInput};
use sink::{SignalSink, SqliteSink};
use source::{ConfigSource, LoadOptions};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use throttle::{Admission, Throttle};

/// What a digest send needs from its client, owned, so the send can
/// run on the client's runtime after the caller has moved on.
#[derive(Clone)]
struct GroupSender {
    sink: Arc<dyn SignalSink>,
    pipeline: SharedPipeline,
    throttle: Option<Arc<Throttle>>,
}

/// The part of a client that a config reload replaces: the routing
/// rules and the providers they name. Swapped as one unit, so a signal
/// never sees new routes with old providers.
pub struct Pipeline {
    pub routing: routing::RoutingConfig,
    pub providers: HashMap<String, Arc<dyn Provider>>,
}

impl Pipeline {
    /// Registers the configured providers. `console` is always present
    /// because routing falls back to it.
    pub fn from_config(config: &Config) -> Self {
        let mut providers: HashMap<String, Arc<dyn Provider>> = HashMap::new();
        let console_templates = config
            .providers
            .console
            .as_ref()
            .and_then(|c| template::Templates::load("console", &c.template));
        providers.insert(
            "console".to_string(),
            Arc::new(ConsoleProvider::new().with_templates(console_templates)),
        );
        if let Some(slack) = &config.providers.slack {
            providers.insert(
                "slack".to_string(),
                Arc::new(
                    match (&slack.webhook_url, &slack.bot_token, &slack.channel) {
                        (_, Some(token), Some(channel)) => SlackProvider::with_bot(
                            token.clone(),
                            channel.clone(),
                            slack.api_url.clone(),
                        ),
                        (url, _, _) => SlackProvider::new(url.clone().unwrap_or_default()),
                    }
                    .with_templates(template::Templates::load("slack", &slack.template)),
                ),
            );
        }
        if let Some(webhook) = &config.providers.webhook {
            providers.insert(
                "webhook".to_string(),
                Arc::new(
                    WebhookProvider::new(webhook.url.clone())
                        .with_templates(template::Templates::load("webhook", &webhook.template)),
                ),
            );
        }
        if let Some(pagerduty) = &config.providers.pagerduty {
            providers.insert(
                "pagerduty".to_string(),
                Arc::new(
                    PagerDutyProvider::new(pagerduty.routing_key.clone(), pagerduty.url.clone())
                        .with_templates(template::Templates::load(
                            "pagerduty",
                            &pagerduty.template,
                        )),
                ),
            );
        }
        if let Some(teams) = &config.providers.teams {
            providers.insert(
                "teams".to_string(),
                Arc::new(
                    TeamsProvider::new(teams.webhook_url.clone())
                        .with_templates(template::Templates::load("teams", &teams.template)),
                ),
            );
        }
        if let Some(opsgenie) = &config.providers.opsgenie {
            providers.insert(
                "opsgenie".to_string(),
                Arc::new(
                    OpsgenieProvider::new(
                        opsgenie.api_key.clone(),
                        opsgenie.url.clone(),
                        opsgenie.tags.clone(),
                    )
                    .with_templates(template::Templates::load("opsgenie", &opsgenie.template)),
                ),
            );
        }
        if let Some(email) = &config.providers.email {
            providers.insert(
                "email".to_string(),
                Arc::new(EmailProvider::new(email.clone())),
            );
        }
        Pipeline {
            routing: config.routing(),
            providers,
        }
    }

    /// What each provider `signal` routes to would be sent, in plan
    /// order, without sending anything or recording the signal; with
    /// `only`, just that provider whether or not a route picks it. A
    /// provider that can't show its payload has `None`.
    pub fn preview(
        &self,
        signal: &Signal,
        only: Option<&str>,
    ) -> Result<Vec<(String, Option<serde_json::Value>)>, SignalError> {
        let names: Vec<String> = match only {
            Some(name) => vec![name.to_string()],
            None => {
                // A grouped route's providers would get a digest later;
                // show them what this signal looks like on its own.
                let plan = self.routing.plan(signal);
                let mut names: Vec<String> = plan.providers().cloned().collect();
                for (index, _) in &plan.grouped {
                    for name in &self.routing.routes[*index].providers {
                        if !names.contains(name) {
                            names.push(name.clone());
                        }
                    }
                }
                names
            }
        };
        names
            .into_iter()
            .map(|name| match self.providers.get(&name) {
                Some(provider) => {
                    let payload = provider.preview(signal);
                    Ok((name, payload))
                }
                None => {
                    let mut known: Vec<&String> = self.providers.keys().collect();
                    known.sort();
                    let known: Vec<&str> = known.iter().map(|s| s.as_str()).collect();
                    Err(SignalError::Config(format!(
                        "provider '{name}' is not configured (configured: {})",
                        known.join(", ")
                    )))
                }
            })
            .collect()
    }
}

type SharedPipeline = Arc<RwLock<Arc<Pipeline>>>;

/// The assembled pipeline: validate -> record -> route -> deliver ->
/// complete. The signal is saved before delivery starts, so it survives
/// a process exit mid-delivery as `pending`, and each provider's
/// outcome is saved as soon as it is known. A sink failure is logged
/// and never stops delivery.
///
/// Dropping the client waits up to [`DEFAULT_FLUSH_TIMEOUT`] for
/// fire-and-forget deliveries; call [`SignalClient::flush`] to choose
/// the wait, or when the client lives in a static that is never dropped.
pub struct SignalClient {
    pub sink: Arc<dyn SignalSink>,
    pipeline: SharedPipeline,
    /// Route `dedup` and `rate_limit` history. `None` if its table
    /// could not be opened; routes then send without throttling.
    throttle: Option<Arc<Throttle>>,
    /// Which providers hold an open alert for each dedup key. `None` if
    /// its table could not be opened; an `acknowledge` or `resolve` then
    /// goes only to providers that resolve by key.
    alerts: Option<Arc<AlertBook>>,
    in_flight: Arc<InFlight>,
    /// Signals held by routes that set `group_by` or `group_wait`.
    groups: Arc<Groups>,
    /// Claims on signals being replayed. `None` if its table could not
    /// be opened; [`SignalClient::replay`] then fails.
    replays: Option<Arc<ReplayStore>>,
    pub runtime: tokio::runtime::Runtime,
}

/// The client's shared state, owned, for work that runs on its runtime
/// after the caller has moved on: a replay started with the client, and
/// the group timers it starts.
#[derive(Clone)]
struct Parts {
    sink: Arc<dyn SignalSink>,
    pipeline: SharedPipeline,
    throttle: Option<Arc<Throttle>>,
    alerts: Option<Arc<AlertBook>>,
    groups: Arc<Groups>,
    replays: Option<Arc<ReplayStore>>,
    handle: tokio::runtime::Handle,
}

impl SignalClient {
    /// Builds a client from a parsed `signal.yaml`: registers the
    /// configured providers (console always), opens the sink, and
    /// starts the runtime that delivery tasks run on. The config is
    /// fixed for the client's lifetime; see [`SignalClient::from_source`]
    /// for one that reloads.
    pub fn from_config(config: &Config) -> Result<Self, SignalError> {
        Self::with_runtime(config, build_runtime()?)
    }

    /// Loads the config from `source` and, if `opts.refresh` is set,
    /// keeps re-reading it in the background and applies changes
    /// without a restart. A reload that fails to fetch or parse keeps
    /// the current config, so a bad edit can't take alerting down.
    pub fn from_source(source: &ConfigSource, opts: &LoadOptions) -> Result<Self, SignalError> {
        Self::from_sources(std::slice::from_ref(source), opts)
    }

    /// [`SignalClient::from_source`] for a layered config: `sources`
    /// are merged lowest priority first, along with every file they
    /// `extends`, and any of them changing triggers a reload.
    pub fn from_sources(sources: &[ConfigSource], opts: &LoadOptions) -> Result<Self, SignalError> {
        let runtime = build_runtime()?;
        let loaded = runtime.block_on(source::load_initial(sources, opts))?;
        let client = Self::with_runtime(&loaded.config, runtime)?;
        if let Some(every) = opts.refresh {
            reload::spawn(
                &client.runtime,
                reload::Reloader {
                    roots: sources.to_vec(),
                    opts: opts.clone(),
                    every,
                    last_texts: loaded.texts,
                    storage: loaded.config.storage.clone(),
                    pipeline: Arc::clone(&client.pipeline),
                },
            );
        }
        Ok(client)
    }

    /// The discovered config (`$SIGNAL_CONFIG`, then `./signal.yaml`,
    /// then the zero-config default), reloaded on the interval in
    /// `$SIGNAL_CONFIG_REFRESH_SECS`.
    pub fn from_env() -> Result<Self, SignalError> {
        let opts = LoadOptions::from_env()?;
        match ConfigSource::discover()? {
            Some(sources) => Self::from_sources(&sources, &opts),
            None => Self::from_config(&Config::default()),
        }
    }

    fn with_runtime(
        config: &Config,
        runtime: tokio::runtime::Runtime,
    ) -> Result<Self, SignalError> {
        let sink: Arc<dyn SignalSink> = match config.storage.sink {
            SinkKind::Sqlite => Arc::new(SqliteSink::open(&config.storage.path)?),
        };
        let throttle = match Throttle::open(&config.storage.path) {
            Ok(t) => Some(Arc::new(t)),
            Err(e) => {
                tracing::error!("{e}; dedup and rate limits are off");
                None
            }
        };
        let alerts = match AlertBook::open(&config.storage.path) {
            Ok(book) => Some(Arc::new(book)),
            Err(e) => {
                tracing::error!(
                    "{e}; acknowledge and resolve go only to providers that resolve by key"
                );
                None
            }
        };
        let replays = match ReplayStore::open(&config.storage.path) {
            Ok(store) => Some(Arc::new(store)),
            Err(e) => {
                tracing::error!("{e}; replay is off");
                None
            }
        };
        let in_flight: Arc<InFlight> = Arc::default();
        let client = SignalClient {
            sink,
            pipeline: Arc::new(RwLock::new(Arc::new(Pipeline::from_config(config)))),
            throttle,
            alerts,
            groups: Arc::new(Groups::new(Arc::clone(&in_flight))),
            in_flight,
            replays,
            runtime,
        };
        if config.storage.replay.on_start {
            client.replay_in_background(config.storage.replay.options());
        }
        Ok(client)
    }

    fn parts(&self) -> Parts {
        Parts {
            sink: Arc::clone(&self.sink),
            pipeline: Arc::clone(&self.pipeline),
            throttle: self.throttle.clone(),
            alerts: self.alerts.clone(),
            groups: Arc::clone(&self.groups),
            replays: self.replays.clone(),
            handle: self.runtime.handle().clone(),
        }
    }

    /// Delivers the signals that a process sharing this client's SQLite
    /// file left unfinished when it crashed or was killed: stored as
    /// `pending`, or as `grouped` with a digest that never went out (and
    /// with `opts.include_failed`, `failed` or `partial` too). Waits up
    /// to `timeout`; signals not reached by then are left for the next
    /// replay.
    ///
    /// Each signal goes through the routes in effect now, minus the
    /// providers that already delivered it, so nobody gets it twice.
    /// Its first admission under `dedup` and `rate_limit` stands, but a
    /// signal whose incident was sent again later, or resolved later, is
    /// skipped. An `acknowledge` or `resolve` goes to the providers
    /// holding the alert, as when it was sent. Processes that share the
    /// file can replay at once: each signal is claimed by one of them.
    ///
    /// Added in v1.0.0-beta.4.
    pub fn replay(
        &self,
        opts: &ReplayOptions,
        timeout: Duration,
    ) -> Result<ReplayReport, SignalError> {
        self.runtime
            .block_on(replay_all(self.parts(), opts.clone(), Some(timeout)))
    }

    /// [`SignalClient::replay`] on the client's runtime, without
    /// waiting. [`SignalClient::flush`] and dropping the client wait for
    /// it like any delivery. What `storage.replay.on_start` runs.
    pub fn replay_in_background(&self, opts: ReplayOptions) {
        let guard = self.in_flight.start();
        let parts = self.parts();
        self.runtime.spawn(async move {
            let _guard = guard;
            match replay_all(parts, opts, None).await {
                Ok(report) if !report.replayed.is_empty() => {
                    tracing::info!("replayed {} unfinished signal(s)", report.replayed.len())
                }
                Ok(_) => {}
                Err(e) => tracing::error!("replay failed: {e}"),
            }
        });
    }

    /// The routing rules and providers currently in effect.
    pub fn pipeline(&self) -> Arc<Pipeline> {
        current(&self.pipeline)
    }

    /// Fire-and-forget. Blocks the caller only for the local sink
    /// write, never on a provider. This is the default an Airflow
    /// on_failure_callback should use — a flaky Slack webhook must never
    /// add latency or failure risk to the DAG run itself.
    pub fn notify_async(&self, input: SignalInput) {
        if let Err(e) = signal::validate(&input) {
            tracing::warn!("signal validation failed, dropping: {e}");
            return;
        }
        let pipeline = self.pipeline();
        // Also on the caller's thread, so dedup sees signals in the
        // order they were sent.
        let Prepared {
            signal,
            plan,
            mut admission,
            prior_refs,
        } = self.prepare(input, &pipeline);
        // On the caller's thread, so the signal is on disk before this
        // returns even if the process exits right after.
        record(self.sink.as_ref(), &signal);
        let sink = Arc::clone(&self.sink);
        if plan.targets.is_empty() {
            self.settle_unsent(&pipeline, &plan, signal, &mut admission);
            return;
        }
        self.hold(&pipeline, &plan, &signal, &mut admission, false);
        let throttle = self.throttle.clone();
        let alerts = self.alerts.clone();
        let guard = self.in_flight.start();

        self.runtime.spawn(async move {
            let _guard = guard;
            let tracker = Tracker::new(&signal, sink.as_ref(), prior_refs);
            let result = deliver(&tracker, &plan, &pipeline.providers).await;
            settle(throttle.as_deref(), &admission, &result);
            if let Some(alerts) = &alerts {
                alerts.record(&signal, &result, &tracker.refs());
            }
            if let Err(e) = sink.complete(&signal, &result) {
                tracing::error!("sink write failed: {e}");
            }
        });
    }

    /// Sends every open group now, then waits up to `timeout` for every
    /// [`SignalClient::notify_async`] delivery and digest started so
    /// far to finish. Returns false if some were still running; those
    /// stay recorded as `pending` (or `grouped`). Call it before the
    /// process exits.
    pub fn flush(&self, timeout: Duration) -> bool {
        for closed in self.groups.take_all() {
            self.spawn_group(closed);
        }
        self.in_flight.wait(timeout) == 0
    }

    /// Sends every open group now and waits up to `timeout` for them,
    /// returning the outcome of each group that finished: the digest's,
    /// or the signal's own for a group of one. For a caller that needs
    /// to know, such as the CLI's exit code. Groups still sending when
    /// the wait runs out carry on, and [`SignalClient::flush`] waits
    /// for them.
    pub fn flush_groups(&self, timeout: Duration) -> Vec<DeliveryResult> {
        let handles: Vec<_> = self
            .groups
            .take_all()
            .into_iter()
            .map(|closed| self.spawn_group(closed))
            .collect();
        self.runtime.block_on(async {
            let deadline = tokio::time::Instant::now() + timeout;
            let mut results = Vec::new();
            for handle in handles {
                if let Ok(Ok(result)) = tokio::time::timeout_at(deadline, handle).await {
                    results.push(result);
                }
            }
            results
        })
    }

    /// Stores the outcome of a signal no provider gets now: every
    /// matching route held it back, or holds it for a digest. Grouping
    /// comes after the row is written, so a digest's outcome is always
    /// the last word on it.
    fn settle_unsent(
        &self,
        pipeline: &Pipeline,
        plan: &DeliveryPlan,
        signal: Signal,
        admission: &mut Admission,
    ) -> DeliveryResult {
        let result = summarize(plan, &[], None);
        if let Err(e) = self.sink.complete(&signal, &result) {
            tracing::error!("sink write failed: {e}");
        }
        self.hold(pipeline, plan, &signal, admission, true);
        result
    }

    /// Adds `signal` to a group of each grouped route in `plan`, and
    /// starts the timer of any group it opens.
    fn hold(
        &self,
        pipeline: &Pipeline,
        plan: &DeliveryPlan,
        signal: &Signal,
        admission: &mut Admission,
        owns_row: bool,
    ) {
        self.parts()
            .hold(pipeline, plan, signal, admission, owns_row);
    }

    fn spawn_group(&self, closed: Closed) -> tokio::task::JoinHandle<DeliveryResult> {
        self.parts().spawn_group(closed)
    }

    /// Blocking, bounded by timeout. Caller gets a definitive result.
    /// Same pipeline as notify_async — only the blocking behavior
    /// differs. On a timeout, providers that already delivered still
    /// count, so a fan-out cut short reports `Partial` rather than
    /// `Failed`.
    ///
    /// A signal that only grouped routes take returns `Grouped` at once:
    /// it goes out in a digest after the route's `group_wait`, or on
    /// [`SignalClient::flush_groups`] or [`SignalClient::flush`].
    #[must_use = "check whether the signal was delivered"]
    pub fn notify_sync(
        &self,
        input: SignalInput,
        timeout: Duration,
    ) -> Result<DeliveryResult, SignalError> {
        self.send(input, timeout).map(|report| report.result)
    }

    /// [`SignalClient::notify_sync`] that also returns the signal's id
    /// and dedup key, for callers that need to refer to it afterwards.
    /// The Python `send()` and C `signal_send` call this.
    #[must_use = "check whether the signal was delivered"]
    pub fn send(&self, input: SignalInput, timeout: Duration) -> Result<SendReport, SignalError> {
        signal::validate(&input)?;
        let pipeline = self.pipeline();
        let Prepared {
            signal,
            plan,
            mut admission,
            prior_refs,
        } = self.prepare(input, &pipeline);
        record(self.sink.as_ref(), &signal);
        if plan.targets.is_empty() {
            let (signal_id, dedup_key) = (signal.id, signal.dedup_key.clone());
            let result = self.settle_unsent(&pipeline, &plan, signal, &mut admission);
            return Ok(SendReport {
                signal_id,
                dedup_key,
                result,
            });
        }
        self.hold(&pipeline, &plan, &signal, &mut admission, false);
        let tracker = Tracker::new(&signal, self.sink.as_ref(), prior_refs);

        let result = self.runtime.block_on(async {
            match tokio::time::timeout(timeout, deliver(&tracker, &plan, &pipeline.providers)).await
            {
                Ok(result) => result,
                Err(_) => summarize(
                    &plan,
                    &tracker.outcomes(),
                    Some(&format!("timed out after {timeout:?}")),
                ),
            }
        });
        settle(self.throttle.as_deref(), &admission, &result);
        if let Some(alerts) = &self.alerts {
            alerts.record(&signal, &result, &tracker.refs());
        }

        self.sink.complete(&signal, &result)?;
        Ok(SendReport {
            signal_id: signal.id,
            dedup_key: signal.dedup_key.clone(),
            result,
        })
    }

    /// Stamps a validated input and plans its delivery. A trigger goes
    /// through the routes, held back by their `dedup` and `rate_limit`.
    /// An `acknowledge` or `resolve` goes to the providers holding its
    /// alert instead (see [`lifecycle_plan`]); routes don't throttle it,
    /// since holding back a resolve would leave the alert open.
    fn prepare(&self, mut input: SignalInput, pipeline: &Pipeline) -> Prepared {
        if !input.action.is_lifecycle() {
            let signal = Signal::from_input(input);
            let (plan, admission) =
                plan_signal(self.throttle.as_deref(), &pipeline.routing, &signal);
            return Prepared {
                signal,
                plan,
                admission,
                prior_refs: HashMap::new(),
            };
        }
        let open = match &self.alerts {
            Some(alerts) => alerts.open_alerts(&input.effective_dedup_key()),
            None => Vec::new(),
        };
        input.fill_lifecycle_defaults(open.first().map(|a| a.title.as_str()));
        let signal = Signal::from_input(input);
        let plan = lifecycle_plan(pipeline, &signal, &open);
        for line in &plan.suppressed {
            tracing::info!("signal {} skipped: {line}", signal.id);
        }
        let prior_refs = open
            .into_iter()
            .filter_map(|a| Some((a.provider, a.alert_ref?)))
            .collect();
        Prepared {
            signal,
            plan,
            admission: Admission::default(),
            prior_refs,
        }
    }
}

impl Parts {
    /// Adds `signal` to a group of each grouped route in `plan`, and
    /// starts the timer of any group it opens.
    fn hold(
        &self,
        pipeline: &Pipeline,
        plan: &DeliveryPlan,
        signal: &Signal,
        admission: &mut Admission,
        owns_row: bool,
    ) {
        for (index, _) in &plan.grouped {
            let Some(route) = pipeline.routing.routes.get(*index) else {
                continue;
            };
            let member = Member {
                signal: signal.clone(),
                admission: admission.split_off(route),
                owns_row,
            };
            match self.groups.add(route, member) {
                Added::Joined => {}
                Added::Full(closed) => {
                    self.spawn_group(closed);
                }
                Added::Opened { key, seq, wait } => {
                    let groups = Arc::clone(&self.groups);
                    let sender = self.group_sender();
                    self.handle.spawn(async move {
                        tokio::time::sleep(wait).await;
                        if let Some(closed) = groups.take(&key, seq) {
                            sender.send(closed).await;
                        }
                    });
                }
            }
        }
    }

    fn spawn_group(&self, closed: Closed) -> tokio::task::JoinHandle<DeliveryResult> {
        let sender = self.group_sender();
        self.handle.spawn(async move { sender.send(closed).await })
    }

    fn group_sender(&self) -> GroupSender {
        GroupSender {
            sink: Arc::clone(&self.sink),
            pipeline: Arc::clone(&self.pipeline),
            throttle: self.throttle.clone(),
        }
    }
}

/// A signal ready to deliver.
struct Prepared {
    signal: Signal,
    plan: DeliveryPlan,
    admission: Admission,
    /// Each provider's reference to the alert an `acknowledge` or
    /// `resolve` acts on.
    prior_refs: HashMap<String, String>,
}

/// Where an `acknowledge` or `resolve` goes: every provider holding its
/// alert, each on its own. With no record of the alert (another host
/// raised it, or it was resolved already), the providers that resolve
/// by key on routes matching the signal whatever its severity; those
/// ignore a key they have no open alert for. Message providers are left
/// out then, so a success callback that runs after every task doesn't
/// post "resolved" for alerts that never fired. With neither, nothing
/// is sent and the signal is `skipped`.
fn lifecycle_plan(pipeline: &Pipeline, signal: &Signal, open: &[OpenAlert]) -> DeliveryPlan {
    let mut targets: Vec<Vec<String>> = open
        .iter()
        .filter(|a| pipeline.providers.contains_key(&a.provider))
        .map(|a| vec![a.provider.clone()])
        .collect();
    if targets.is_empty() {
        targets = pipeline
            .routing
            .providers_any_severity(signal)
            .into_iter()
            .filter(|name| {
                pipeline
                    .providers
                    .get(name)
                    .is_some_and(|p| p.resolves_by_key())
            })
            .map(|name| vec![name])
            .collect();
    }
    let suppressed = if targets.is_empty() {
        vec![format!(
            "no open alert with dedup key {} to {}, and no route to a provider that resolves by key",
            signal.dedup_key.as_deref().unwrap_or_default(),
            signal.action
        )]
    } else {
        Vec::new()
    };
    DeliveryPlan {
        targets,
        suppressed,
        grouped: Vec::new(),
    }
}

impl Drop for SignalClient {
    fn drop(&mut self) {
        if !self.flush(DEFAULT_FLUSH_TIMEOUT) {
            tracing::warn!(
                "exiting with signals still being delivered; they stay recorded as pending"
            );
        }
    }
}

/// A sink that can't record must not stop the alert going out;
/// `complete` writes the whole row again afterwards.
fn record(sink: &dyn SignalSink, signal: &Signal) {
    if let Err(e) = sink.record(signal) {
        tracing::error!("sink write failed, delivering anyway: {e}");
    }
}

/// Plans a signal's delivery, holding back the routes whose `dedup` or
/// `rate_limit` turn it down.
fn plan_signal(
    throttle: Option<&Throttle>,
    routing: &RoutingConfig,
    signal: &Signal,
) -> (DeliveryPlan, Admission) {
    let mut admission = Admission::default();
    let now = throttle::now_ms();
    let plan = routing.plan_with(signal, |route| match throttle {
        Some(t) => t.admit(route, signal, now, &mut admission),
        None => Ok(()),
    });
    for line in &plan.suppressed {
        tracing::info!("signal {} suppressed on {line}", signal.id);
    }
    (plan, admission)
}

/// A signal that reached no provider must not count as sent, or its
/// next occurrence would be suppressed as a duplicate of an alert
/// nobody got.
fn settle(throttle: Option<&Throttle>, admission: &Admission, result: &DeliveryResult) {
    if let (Some(t), DeliveryStatus::Failed) = (throttle, result.status) {
        t.release(admission);
    }
}

impl GroupSender {
    /// Sends a closed group through its route alone: as a digest, or
    /// as the signal itself when the group holds just one. The route's
    /// `rate_limit` is checked against digests here. Each member whose
    /// stored row is waiting on the digest takes its outcome.
    async fn send(self, closed: Closed) -> DeliveryResult {
        let sink = self.sink.as_ref();
        let route = &closed.route;
        let single = closed.members.len() == 1;
        let signal = if single {
            closed.members[0].signal.clone()
        } else {
            let digest = group::digest(&closed);
            record(sink, &digest);
            digest
        };

        let mut admission = Admission::default();
        let gate = match &self.throttle {
            Some(t) => t.admit_digest(route, &signal, throttle::now_ms(), &mut admission),
            None => Ok(()),
        };
        let plan = match gate {
            Ok(()) => DeliveryPlan {
                targets: route.targets(),
                suppressed: Vec::new(),
                grouped: Vec::new(),
            },
            Err(reason) => {
                let line = format!("route {}: {reason}", route.describe());
                tracing::info!("digest {} suppressed on {line}", signal.id);
                DeliveryPlan {
                    targets: Vec::new(),
                    suppressed: vec![line],
                    grouped: Vec::new(),
                }
            }
        };

        let pipeline = current(&self.pipeline);
        let tracker = Tracker::new(&signal, sink, HashMap::new());
        let result = deliver(&tracker, &plan, &pipeline.providers).await;
        settle(self.throttle.as_deref(), &admission, &result);
        for member in &closed.members {
            settle(self.throttle.as_deref(), &member.admission, &result);
        }

        if !single {
            if let Err(e) = sink.complete(&signal, &result) {
                tracing::error!("sink write failed: {e}");
            }
        }
        for member in closed.members.iter().filter(|m| m.owns_row) {
            if let Err(e) = sink.complete(&member.signal, &result) {
                tracing::error!("sink write failed: {e}");
            }
        }
        result
    }
}

/// Claims the unfinished signals [`SignalClient::replay`] describes and
/// replays them one at a time, oldest first, so an alert goes out
/// before the `resolve` that follows it. Claims left when `timeout`
/// runs out are handed back for the next replay.
async fn replay_all(
    parts: Parts,
    opts: ReplayOptions,
    timeout: Option<Duration>,
) -> Result<ReplayReport, SignalError> {
    let store = parts
        .replays
        .clone()
        .ok_or_else(|| SignalError::Sink("replay store is not available".to_string()))?;
    let pipeline = current(&parts.pipeline);
    let longest_wait = pipeline
        .routing
        .routes
        .iter()
        .filter_map(|r| r.group_window())
        .max()
        .unwrap_or_default();
    let (claimed, too_old) = store.claim(&opts, longest_wait, throttle::now_ms())?;
    let deadline = timeout.map(|t| tokio::time::Instant::now() + t);
    let mut report = ReplayReport {
        replayed: Vec::with_capacity(claimed.len()),
        too_old,
    };
    for item in claimed {
        let left = deadline.map(|d| d.saturating_duration_since(tokio::time::Instant::now()));
        if left == Some(Duration::ZERO) {
            store.release(&item.signal);
            continue;
        }
        report
            .replayed
            .push(replay_one(&parts, &store, &pipeline, item, left).await);
    }
    Ok(report)
}

/// Replays one claimed signal and stores its new outcome.
async fn replay_one(
    parts: &Parts,
    store: &ReplayStore,
    pipeline: &Pipeline,
    claimed: Claimed,
    left: Option<Duration>,
) -> SendReport {
    let Claimed { signal, status } = claimed;
    let sink = parts.sink.as_ref();
    let finish = |result: DeliveryResult| {
        if let Err(e) = sink.complete(&signal, &result) {
            tracing::error!("sink write failed: {e}");
        }
        SendReport {
            signal_id: signal.id,
            dedup_key: signal.dedup_key.clone(),
            result,
        }
    };
    let ended = |status, line: String| DeliveryResult {
        status,
        error: Some(line.clone()),
        suppressed: if status == DeliveryStatus::Skipped {
            vec![line]
        } else {
            Vec::new()
        },
        ..DeliveryResult::pending()
    };

    // A digest's route isn't stored, so it can't be planned again. Its
    // members are still `grouped` and are replayed into a new one.
    if replay::is_digest(&signal) {
        return finish(ended(
            DeliveryStatus::Failed,
            "digest interrupted before its outcome was saved; its members are replayed instead"
                .to_string(),
        ));
    }
    if !signal.action.is_lifecycle() {
        if let Some(at) = store.resolved_after(&signal) {
            return finish(ended(
                DeliveryStatus::Skipped,
                format!("not replayed: the incident was resolved at {at}"),
            ));
        }
    }

    let (mut plan, mut admission, prior_refs) = if signal.action.is_lifecycle() {
        let open = match &parts.alerts {
            Some(alerts) => alerts.open_alerts(signal.dedup_key.as_deref().unwrap_or_default()),
            None => Vec::new(),
        };
        let plan = lifecycle_plan(pipeline, &signal, &open);
        let refs: HashMap<String, String> = open
            .into_iter()
            .filter_map(|a| Some((a.provider, a.alert_ref?)))
            .collect();
        (plan, Admission::default(), refs)
    } else {
        let mut admission = Admission::default();
        let released = status == DeliveryStatus::Failed.to_string();
        let now = throttle::now_ms();
        let plan = pipeline
            .routing
            .plan_with(&signal, |route| match &parts.throttle {
                Some(t) => t.readmit(route, &signal, released, now, &mut admission),
                None => Ok(()),
            });
        (plan, admission, HashMap::new())
    };
    for line in &plan.suppressed {
        tracing::info!("replay of signal {} held back on {line}", signal.id);
    }

    // Nobody gets the signal twice: a target with a provider that
    // already delivered it is done.
    let already = store.delivered(&signal);
    let had_targets = !plan.targets.is_empty();
    plan.targets
        .retain(|chain| !chain.iter().any(|name| already.contains(name)));
    // Its digest never went out if the row was left pending or grouped,
    // or if a failure was the digest's own (no route sent it directly).
    // Otherwise the digest's outcome is unknown, so don't send it twice.
    let digest_lost = status == DeliveryStatus::Pending.to_string()
        || status == DeliveryStatus::Grouped.to_string()
        || !had_targets;
    if !digest_lost {
        plan.grouped.clear();
    }

    let mut already: Vec<String> = already.into_iter().collect();
    already.sort();
    if plan.targets.is_empty() {
        if plan.grouped.is_empty() && !already.is_empty() {
            return finish(DeliveryResult {
                status: DeliveryStatus::Delivered,
                provider: Some(already.join(",")),
                ..DeliveryResult::pending()
            });
        }
        let report = finish(summarize(&plan, &[], None));
        parts.hold(pipeline, &plan, &signal, &mut admission, true);
        return report;
    }
    parts.hold(pipeline, &plan, &signal, &mut admission, false);

    let tracker = Tracker::new(&signal, sink, prior_refs);
    let delivery = deliver(&tracker, &plan, &pipeline.providers);
    let mut result = match left {
        Some(left) => match tokio::time::timeout(left, delivery).await {
            Ok(result) => result,
            Err(_) => summarize(
                &plan,
                &tracker.outcomes(),
                Some(&format!("timed out after {left:?}")),
            ),
        },
        None => delivery.await,
    };
    settle(parts.throttle.as_deref(), &admission, &result);
    if let Some(alerts) = &parts.alerts {
        alerts.record(&signal, &result, &tracker.refs());
    }
    // The providers that had it before the crash count too.
    if !already.is_empty() {
        if result.status == DeliveryStatus::Failed {
            result.status = DeliveryStatus::Partial;
        }
        already.extend(result.provider.take());
        result.provider = Some(already.join(","));
    }
    finish(result)
}

fn build_runtime() -> Result<tokio::runtime::Runtime, SignalError> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("opssignal")
        .enable_all()
        .build()
        .map_err(|e| SignalError::Internal(format!("failed to start runtime: {e}")))
}

/// A poisoned lock only means a reload panicked mid-swap; the value
/// inside is still a complete pipeline, so keep using it.
fn current(pipeline: &SharedPipeline) -> Arc<Pipeline> {
    Arc::clone(&pipeline.read().unwrap_or_else(|e| e.into_inner()))
}

/// The per-provider outcomes of one delivery. Each is written to the
/// sink as soon as it changes, so a timeout or exit that cuts delivery
/// short leaves the providers that already have the signal on record.
struct Tracker<'a> {
    signal: &'a Signal,
    sink: &'a dyn SignalSink,
    outcomes: Mutex<Vec<ProviderOutcome>>,
    /// What each provider returned for the alert this signal acts on.
    prior_refs: HashMap<String, String>,
    /// What each provider returned for this delivery.
    refs: Mutex<HashMap<String, String>>,
}

impl<'a> Tracker<'a> {
    fn new(
        signal: &'a Signal,
        sink: &'a dyn SignalSink,
        prior_refs: HashMap<String, String>,
    ) -> Self {
        Tracker {
            signal,
            sink,
            outcomes: Mutex::default(),
            prior_refs,
            refs: Mutex::default(),
        }
    }

    fn keep_ref(&self, provider: &str, alert_ref: String) {
        self.refs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(provider.to_string(), alert_ref);
    }

    fn refs(&self) -> HashMap<String, String> {
        self.refs.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn report(&self, outcome: ProviderOutcome) {
        if let Err(e) = self.sink.provider_outcome(self.signal, &outcome) {
            tracing::error!("sink write failed: {e}");
        }
        let mut outcomes = self.outcomes.lock().unwrap_or_else(|e| e.into_inner());
        match outcomes.iter_mut().find(|o| o.provider == outcome.provider) {
            Some(existing) => *existing = outcome,
            None => outcomes.push(outcome),
        }
    }

    fn outcomes(&self) -> Vec<ProviderOutcome> {
        self.outcomes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

/// Delivers to every target of the plan at once. Targets never wait on
/// each other, and each retries only its own providers, so a provider
/// that delivered is never sent the signal again because another failed.
async fn deliver(
    tracker: &Tracker<'_>,
    plan: &DeliveryPlan,
    providers: &HashMap<String, Arc<dyn Provider>>,
) -> DeliveryResult {
    futures_util::future::join_all(
        plan.targets
            .iter()
            .map(|chain| deliver_chain(tracker, chain, providers)),
    )
    .await;
    summarize(plan, &tracker.outcomes(), None)
}

/// Tries a target's providers in order until one succeeds.
async fn deliver_chain(
    tracker: &Tracker<'_>,
    chain: &[String],
    providers: &HashMap<String, Arc<dyn Provider>>,
) {
    for name in chain {
        let Some(provider) = providers.get(name) else {
            tracing::warn!("route references unknown provider: {name}");
            continue;
        };
        let outcome = |status, error, attempts| ProviderOutcome {
            provider: name.clone(),
            status,
            error,
            attempts,
        };
        tracker.report(outcome(DeliveryStatus::Pending, None, 0));
        let mut last_error = None;
        // Basic retry: exponential backoff up to MAX_RETRY_ATTEMPTS.
        // v0.2 roadmap item: add jitter, make configurable per-route.
        for attempt in 1..=MAX_RETRY_ATTEMPTS {
            let prior = tracker.prior_refs.get(name).map(String::as_str);
            match provider.send_with_ref(tracker.signal, prior).await {
                Ok(alert_ref) => {
                    if let Some(alert_ref) = alert_ref {
                        tracker.keep_ref(name, alert_ref);
                    }
                    tracker.report(outcome(DeliveryStatus::Delivered, None, attempt));
                    return;
                }
                Err(e) => {
                    last_error = Some(e.to_string());
                    if attempt < MAX_RETRY_ATTEMPTS {
                        tokio::time::sleep(Duration::from_millis(
                            INITIAL_BACKOFF_MS * 2u64.pow(attempt),
                        ))
                        .await;
                    }
                }
            }
        }
        tracker.report(outcome(
            DeliveryStatus::Failed,
            last_error,
            MAX_RETRY_ATTEMPTS,
        ));
    }
}

/// Folds per-provider outcomes into one result. `cut_off` is set when
/// delivery was stopped early; providers still pending then count as
/// failed with that message.
fn summarize(
    plan: &DeliveryPlan,
    outcomes: &[ProviderOutcome],
    cut_off: Option<&str>,
) -> DeliveryResult {
    let mut deliveries = Vec::new();
    let mut delivered = Vec::new();
    let mut errors = Vec::new();
    let mut attempts = 0;
    for chain in &plan.targets {
        let mut tried: Vec<ProviderOutcome> = chain
            .iter()
            .filter_map(|name| outcomes.iter().find(|o| &o.provider == name).cloned())
            .collect();
        if let Some(msg) = cut_off {
            for o in tried
                .iter_mut()
                .filter(|o| o.status == DeliveryStatus::Pending)
            {
                o.status = DeliveryStatus::Failed;
                o.error = Some(msg.to_string());
            }
        }
        // A chain stops at its first success, so the provider tried
        // last decides how the target went.
        match tried.last() {
            Some(o) if o.status == DeliveryStatus::Delivered => {
                delivered.push(o.provider.clone());
                attempts = attempts.max(o.attempts);
            }
            Some(o) => {
                let error = o.error.clone().unwrap_or_else(|| o.status.to_string());
                errors.push(format!("{}: {error}", o.provider));
                if plan.targets.len() == 1 {
                    errors = vec![error];
                }
                attempts = attempts.max(o.attempts);
            }
            None => errors.push("no provider delivered successfully".to_string()),
        }
        deliveries.extend(tried);
    }

    let status = if plan.targets.is_empty() && !plan.grouped.is_empty() {
        // Held for a digest; the digest's outcome comes later.
        DeliveryStatus::Grouped
    } else if plan.targets.is_empty() {
        // Every matching route was suppressed; nothing was meant to go.
        errors = plan.suppressed.clone();
        DeliveryStatus::Skipped
    } else if delivered.len() == plan.targets.len() {
        DeliveryStatus::Delivered
    } else if delivered.is_empty() {
        DeliveryStatus::Failed
    } else {
        DeliveryStatus::Partial
    };
    DeliveryResult {
        status,
        provider: (!delivered.is_empty()).then(|| delivered.join(",")),
        error: (!errors.is_empty()).then(|| errors.join("; ")),
        attempts,
        deliveries,
        suppressed: plan.suppressed.clone(),
        grouped: plan.grouped.iter().map(|(_, line)| line.clone()).collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routing::RoutingConfig;
    use crate::signal::Severity;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn temp_db() -> String {
        std::env::temp_dir()
            .join(format!("opssignal-test-{}.db", uuid::Uuid::new_v4()))
            .to_string_lossy()
            .into_owned()
    }

    fn input(severity: Severity) -> SignalInput {
        SignalInput {
            source: "airflow".into(),
            event_type: "task_failed".into(),
            title: "dbt model failed".into(),
            severity,
            environment: Some("prod".into()),
            ..Default::default()
        }
    }

    fn stored_rows(db: &str) -> Vec<(String, Option<String>)> {
        let conn = rusqlite::Connection::open(db).expect("open db");
        let mut stmt = conn
            .prepare("SELECT delivery_status, provider FROM signals")
            .expect("prepare");
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .expect("query")
            .map(|r| r.expect("row"))
            .collect()
    }

    #[test]
    fn zero_config_client_delivers_to_console_and_records_it() {
        let db = temp_db();
        let yaml = format!("storage:\n  path: \"{db}\"\n");
        let client = SignalClient::from_config(&Config::from_yaml_str(&yaml).expect("config"))
            .expect("client");

        let result = client
            .notify_sync(input(Severity::Info), Duration::from_secs(5))
            .expect("notify_sync");

        assert_eq!(result.status, DeliveryStatus::Delivered);
        assert_eq!(result.provider.as_deref(), Some("console"));
        assert_eq!(
            stored_rows(&db),
            vec![("delivered".to_string(), Some("console".to_string()))]
        );
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn send_reports_the_stored_signal_id_and_serializes_flat() {
        let db = temp_db();
        let yaml = format!("storage:\n  path: \"{db}\"\n");
        let client = SignalClient::from_config(&Config::from_yaml_str(&yaml).expect("config"))
            .expect("client");

        let report = client
            .send(input(Severity::Info), Duration::from_secs(5))
            .expect("send");

        let conn = rusqlite::Connection::open(&db).expect("open db");
        let (id, key): (String, Option<String>) = conn
            .query_row("SELECT id, dedup_key FROM signals", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .expect("row");
        assert_eq!(report.signal_id.to_string(), id);
        assert_eq!(report.dedup_key, key);
        assert!(report.dedup_key.is_some(), "a dedup key is always computed");

        let json = serde_json::to_value(&report).expect("serialize");
        assert_eq!(json["signal_id"], id.as_str());
        assert_eq!(json["status"], "delivered");
        assert_eq!(json["provider"], "console");
        assert_eq!(json["deliveries"][0]["provider"], "console");
        assert_eq!(json["deliveries"][0]["status"], "delivered");
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn configured_route_delivers_to_webhook() {
        // The mock server lives on its own runtime; notify_sync blocks
        // on the client's runtime, so the two must not be nested.
        let server_rt = tokio::runtime::Runtime::new().expect("server runtime");
        let server = server_rt.block_on(async {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(200))
                .expect(1)
                .mount(&server)
                .await;
            server
        });

        let db = temp_db();
        let yaml = format!(
            "providers:\n  webhook:\n    url: \"{}/hook\"\nroutes:\n  - match:\n      severity: [error, critical]\n      environment: prod\n    providers: [webhook]\nstorage:\n  path: \"{db}\"\n",
            server.uri()
        );
        let client = SignalClient::from_config(&Config::from_yaml_str(&yaml).expect("config"))
            .expect("client");

        let result = client
            .notify_sync(input(Severity::Error), Duration::from_secs(5))
            .expect("notify_sync");

        assert_eq!(result.status, DeliveryStatus::Delivered);
        assert_eq!(result.provider.as_deref(), Some("webhook"));
        server_rt.block_on(server.verify());
        let _ = std::fs::remove_file(&db);
    }

    /// A provider that fails its first `fail_times` sends, then succeeds,
    /// counting every call so tests can assert on retry behaviour.
    struct FlakyProvider {
        name: &'static str,
        fail_times: u32,
        calls: std::sync::atomic::AtomicU32,
    }

    impl FlakyProvider {
        fn new(name: &'static str, fail_times: u32) -> Arc<Self> {
            Arc::new(FlakyProvider {
                name,
                fail_times,
                calls: std::sync::atomic::AtomicU32::new(0),
            })
        }

        fn calls(&self) -> u32 {
            self.calls.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    #[async_trait::async_trait]
    impl Provider for FlakyProvider {
        fn name(&self) -> &'static str {
            self.name
        }

        async fn send(&self, _signal: &Signal) -> Result<(), SignalError> {
            let call = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            if call <= self.fail_times {
                Err(SignalError::Delivery(format!(
                    "{} failure #{call}",
                    self.name
                )))
            } else {
                Ok(())
            }
        }
    }

    /// Never finishes within any reasonable timeout.
    struct HangingProvider;

    #[async_trait::async_trait]
    impl Provider for HangingProvider {
        fn name(&self) -> &'static str {
            "hanging"
        }

        async fn send(&self, _signal: &Signal) -> Result<(), SignalError> {
            tokio::time::sleep(Duration::from_secs(3600)).await;
            Ok(())
        }
    }

    fn route(providers: &[&str], mode: routing::DeliveryMode) -> RoutingConfig {
        routing::RoutingConfig {
            routes: vec![routing::Route {
                match_rule: routing::RouteMatch {
                    severity: vec![],
                    environment: None,
                    source: None,
                },
                providers: providers.iter().map(|p| p.to_string()).collect(),
                mode,
                dedup: None,
                rate_limit: None,
                group_by: None,
                group_wait: None,
            }],
        }
    }

    fn routing_to(providers: &[&str]) -> RoutingConfig {
        route(providers, routing::DeliveryMode::Failover)
    }

    fn fanout_to(providers: &[&str]) -> RoutingConfig {
        route(providers, routing::DeliveryMode::Fanout)
    }

    /// Ignores every write.
    struct NoSink;

    impl SignalSink for NoSink {
        fn record(&self, _: &Signal) -> Result<(), SignalError> {
            Ok(())
        }
        fn complete(&self, _: &Signal, _: &DeliveryResult) -> Result<(), SignalError> {
            Ok(())
        }
    }

    async fn deliver_to(
        routing: &RoutingConfig,
        providers: &HashMap<String, Arc<dyn Provider>>,
    ) -> DeliveryResult {
        let signal = signal();
        let tracker = Tracker::new(&signal, &NoSink, HashMap::new());
        deliver(&tracker, &routing.plan(&signal), providers).await
    }

    fn registry(providers: Vec<Arc<dyn Provider>>) -> HashMap<String, Arc<dyn Provider>> {
        providers
            .into_iter()
            .map(|p| (p.name().to_string(), p))
            .collect()
    }

    fn signal() -> Signal {
        Signal::from_input(input(Severity::Error))
    }

    #[tokio::test(start_paused = true)]
    async fn deliver_succeeds_first_try_without_backoff() {
        let ok = FlakyProvider::new("ok", 0);
        let start = tokio::time::Instant::now();

        let result = deliver_to(&routing_to(&["ok"]), &registry(vec![ok.clone()])).await;

        assert_eq!(result.status, DeliveryStatus::Delivered);
        assert_eq!(result.provider.as_deref(), Some("ok"));
        assert_eq!(result.attempts, 1);
        assert_eq!(ok.calls(), 1);
        assert_eq!(start.elapsed(), Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn deliver_retries_with_exponential_backoff_then_succeeds() {
        let flaky = FlakyProvider::new("flaky", 2);
        let start = tokio::time::Instant::now();

        let result = deliver_to(&routing_to(&["flaky"]), &registry(vec![flaky.clone()])).await;

        assert_eq!(result.status, DeliveryStatus::Delivered);
        assert_eq!(result.attempts, 3);
        assert_eq!(flaky.calls(), 3);
        // Backoff after attempt n is INITIAL_BACKOFF_MS * 2^n: 400ms + 800ms.
        assert_eq!(start.elapsed(), Duration::from_millis(1200));
    }

    #[tokio::test(start_paused = true)]
    async fn deliver_falls_back_to_next_provider_after_retries_are_exhausted() {
        let broken = FlakyProvider::new("broken", u32::MAX);
        let backup = FlakyProvider::new("backup", 0);

        let result = deliver_to(
            &routing_to(&["broken", "backup"]),
            &registry(vec![broken.clone(), backup.clone()]),
        )
        .await;

        assert_eq!(result.status, DeliveryStatus::Delivered);
        assert_eq!(result.provider.as_deref(), Some("backup"));
        assert_eq!(result.attempts, 1);
        assert_eq!(broken.calls(), MAX_RETRY_ATTEMPTS);
        assert_eq!(backup.calls(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn deliver_stops_at_first_successful_provider() {
        let first = FlakyProvider::new("first", 0);
        let second = FlakyProvider::new("second", 0);

        let result = deliver_to(
            &routing_to(&["first", "second"]),
            &registry(vec![first.clone(), second.clone()]),
        )
        .await;

        assert_eq!(result.provider.as_deref(), Some("first"));
        assert_eq!(second.calls(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn deliver_reports_last_error_when_every_provider_fails() {
        let a = FlakyProvider::new("a", u32::MAX);
        let b = FlakyProvider::new("b", u32::MAX);

        let result = deliver_to(
            &routing_to(&["a", "b"]),
            &registry(vec![a.clone(), b.clone()]),
        )
        .await;

        assert_eq!(result.status, DeliveryStatus::Failed);
        assert_eq!(result.provider, None);
        assert_eq!(result.attempts, MAX_RETRY_ATTEMPTS);
        assert_eq!(
            result.error.as_deref(),
            Some("delivery failed: b failure #3")
        );
        assert_eq!(a.calls(), MAX_RETRY_ATTEMPTS);
        assert_eq!(b.calls(), MAX_RETRY_ATTEMPTS);
    }

    #[tokio::test(start_paused = true)]
    async fn deliver_skips_unregistered_provider_and_uses_the_next() {
        let ok = FlakyProvider::new("ok", 0);

        let result = deliver_to(&routing_to(&["missing", "ok"]), &registry(vec![ok.clone()])).await;

        assert_eq!(result.status, DeliveryStatus::Delivered);
        assert_eq!(result.provider.as_deref(), Some("ok"));
    }

    #[tokio::test(start_paused = true)]
    async fn deliver_with_no_registered_provider_fails_with_a_message() {
        let result = deliver_to(&routing_to(&["missing"]), &HashMap::new()).await;

        assert_eq!(result.status, DeliveryStatus::Failed);
        assert_eq!(
            result.error.as_deref(),
            Some("no provider delivered successfully")
        );
    }

    #[tokio::test(start_paused = true)]
    async fn fanout_delivers_to_every_provider_concurrently() {
        let a = FlakyProvider::new("a", 2);
        let b = FlakyProvider::new("b", 2);
        let start = tokio::time::Instant::now();

        let result = deliver_to(
            &fanout_to(&["a", "b"]),
            &registry(vec![a.clone(), b.clone()]),
        )
        .await;

        assert_eq!(result.status, DeliveryStatus::Delivered);
        assert_eq!(result.provider.as_deref(), Some("a,b"));
        assert_eq!(result.error, None);
        assert_eq!(result.attempts, 3);
        assert_eq!((a.calls(), b.calls()), (3, 3));
        // Both back off at the same time: one provider's 400ms + 800ms,
        // not two of them back to back.
        assert_eq!(start.elapsed(), Duration::from_millis(1200));
    }

    #[tokio::test(start_paused = true)]
    async fn fanout_retries_never_resend_to_a_provider_that_delivered() {
        let ok = FlakyProvider::new("ok", 0);
        let flaky = FlakyProvider::new("flaky", 2);

        let result = deliver_to(
            &fanout_to(&["ok", "flaky"]),
            &registry(vec![ok.clone(), flaky.clone()]),
        )
        .await;

        assert_eq!(result.status, DeliveryStatus::Delivered);
        assert_eq!(ok.calls(), 1);
        assert_eq!(flaky.calls(), 3);
        assert_eq!(
            result.deliveries,
            vec![
                ProviderOutcome {
                    provider: "ok".into(),
                    status: DeliveryStatus::Delivered,
                    error: None,
                    attempts: 1,
                },
                ProviderOutcome {
                    provider: "flaky".into(),
                    status: DeliveryStatus::Delivered,
                    error: None,
                    attempts: 3,
                },
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn fanout_with_a_failing_provider_is_partial() {
        let ok = FlakyProvider::new("ok", 0);
        let broken = FlakyProvider::new("broken", u32::MAX);

        let result = deliver_to(
            &fanout_to(&["broken", "ok"]),
            &registry(vec![ok.clone(), broken.clone()]),
        )
        .await;

        assert_eq!(result.status, DeliveryStatus::Partial);
        assert_eq!(result.provider.as_deref(), Some("ok"));
        assert_eq!(
            result.error.as_deref(),
            Some("broken: delivery failed: broken failure #3")
        );
        assert_eq!(ok.calls(), 1);
        assert_eq!(broken.calls(), MAX_RETRY_ATTEMPTS);
    }

    #[tokio::test(start_paused = true)]
    async fn fanout_where_every_provider_fails_names_each_error() {
        let a = FlakyProvider::new("a", u32::MAX);
        let b = FlakyProvider::new("b", u32::MAX);

        let result = deliver_to(&fanout_to(&["a", "b"]), &registry(vec![a, b])).await;

        assert_eq!(result.status, DeliveryStatus::Failed);
        assert_eq!(result.provider, None);
        assert_eq!(
            result.error.as_deref(),
            Some("a: delivery failed: a failure #3; b: delivery failed: b failure #3")
        );
    }

    #[tokio::test(start_paused = true)]
    async fn failover_result_lists_every_provider_it_tried() {
        let broken = FlakyProvider::new("broken", u32::MAX);
        let backup = FlakyProvider::new("backup", 0);

        let result = deliver_to(
            &routing_to(&["broken", "backup"]),
            &registry(vec![broken, backup]),
        )
        .await;

        let tried: Vec<_> = result
            .deliveries
            .iter()
            .map(|o| (o.provider.as_str(), o.status))
            .collect();
        assert_eq!(
            tried,
            vec![
                ("broken", DeliveryStatus::Failed),
                ("backup", DeliveryStatus::Delivered)
            ]
        );
    }

    fn delivery_rows(db: &str) -> Vec<(String, String, Option<String>)> {
        let conn = rusqlite::Connection::open(db).expect("open db");
        let mut stmt = conn
            .prepare("SELECT provider, status, error FROM deliveries ORDER BY provider")
            .expect("prepare");
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .expect("query")
            .map(|r| r.expect("row"))
            .collect()
    }

    #[test]
    fn notify_sync_timeout_keeps_the_providers_that_already_delivered() {
        let db = temp_db();
        let ok = FlakyProvider::new("ok", 0);
        let client = client_with_routing(
            vec![ok.clone(), Arc::new(HangingProvider)],
            fanout_to(&["ok", "hanging"]),
            &db,
        );

        let result = client
            .notify_sync(input(Severity::Error), Duration::from_millis(100))
            .expect("notify_sync");

        assert_eq!(result.status, DeliveryStatus::Partial);
        assert_eq!(result.provider.as_deref(), Some("ok"));
        assert_eq!(
            result.error.as_deref(),
            Some("hanging: timed out after 100ms")
        );
        assert_eq!(
            stored_rows(&db),
            vec![("partial".to_string(), Some("ok".to_string()))]
        );
        assert_eq!(
            delivery_rows(&db),
            vec![
                (
                    "hanging".into(),
                    "failed".into(),
                    Some("timed out after 100ms".into())
                ),
                ("ok".into(), "delivered".into(), None),
            ]
        );
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn provider_is_saved_as_pending_before_its_send() {
        let db = temp_db();
        let observer = Arc::new(DeliveriesObserver {
            db: db.clone(),
            seen: Default::default(),
        });
        let client = client_with(vec![observer.clone()], &["observer"], &db);

        client
            .notify_sync(input(Severity::Error), Duration::from_secs(5))
            .expect("notify_sync");

        assert_eq!(
            *observer.seen.lock().expect("seen"),
            vec![("observer".to_string(), "pending".to_string(), None)]
        );
        assert_eq!(
            delivery_rows(&db),
            vec![("observer".into(), "delivered".into(), None)]
        );
        let _ = std::fs::remove_file(&db);
    }

    /// Captures the per-provider rows at the moment of delivery.
    struct DeliveriesObserver {
        db: String,
        seen: std::sync::Mutex<Vec<(String, String, Option<String>)>>,
    }

    #[async_trait::async_trait]
    impl Provider for DeliveriesObserver {
        fn name(&self) -> &'static str {
            "observer"
        }

        async fn send(&self, _signal: &Signal) -> Result<(), SignalError> {
            *self.seen.lock().expect("seen") = delivery_rows(&self.db);
            Ok(())
        }
    }

    #[test]
    fn notify_async_fanout_records_each_provider() {
        let db = temp_db();
        let a = FlakyProvider::new("a", 0);
        let b = FlakyProvider::new("b", 0);
        let client = client_with_routing(vec![a.clone(), b.clone()], fanout_to(&["a", "b"]), &db);

        client.notify_async(input(Severity::Error));

        assert!(client.flush(Duration::from_secs(5)));
        assert_eq!(
            stored_rows(&db),
            vec![("delivered".to_string(), Some("a,b".to_string()))]
        );
        assert_eq!(
            delivery_rows(&db),
            vec![
                ("a".into(), "delivered".into(), None),
                ("b".into(), "delivered".into(), None),
            ]
        );
        let _ = std::fs::remove_file(&db);
    }

    fn client_with(providers: Vec<Arc<dyn Provider>>, route: &[&str], db: &str) -> SignalClient {
        client_with_routing(providers, routing_to(route), db)
    }

    fn client_with_routing(
        providers: Vec<Arc<dyn Provider>>,
        routing: RoutingConfig,
        db: &str,
    ) -> SignalClient {
        let in_flight: Arc<InFlight> = Arc::default();
        SignalClient {
            sink: Arc::new(SqliteSink::open(db).expect("open sink")),
            pipeline: Arc::new(RwLock::new(Arc::new(Pipeline {
                routing,
                providers: registry(providers),
            }))),
            throttle: Some(Arc::new(Throttle::open(db).expect("open throttle"))),
            alerts: Some(Arc::new(AlertBook::open(db).expect("open alerts"))),
            groups: Arc::new(Groups::new(Arc::clone(&in_flight))),
            in_flight,
            replays: Some(Arc::new(ReplayStore::open(db).expect("open replays"))),
            runtime: tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .build()
                .expect("runtime"),
        }
    }

    /// Records each send's action and the alert reference it was given;
    /// returns `<name>-ref` for a trigger.
    struct LifecycleProvider {
        name: &'static str,
        keyed: bool,
        calls: Mutex<Vec<(signal::Action, Option<String>)>>,
    }

    impl LifecycleProvider {
        fn new(name: &'static str, keyed: bool) -> Arc<Self> {
            Arc::new(LifecycleProvider {
                name,
                keyed,
                calls: Mutex::default(),
            })
        }

        fn calls(&self) -> Vec<(signal::Action, Option<String>)> {
            self.calls.lock().unwrap().clone()
        }
    }

    #[async_trait::async_trait]
    impl Provider for LifecycleProvider {
        fn name(&self) -> &'static str {
            self.name
        }

        fn resolves_by_key(&self) -> bool {
            self.keyed
        }

        async fn send(&self, _signal: &Signal) -> Result<(), SignalError> {
            unreachable!("the core calls send_with_ref")
        }

        async fn send_with_ref(
            &self,
            signal: &Signal,
            alert_ref: Option<&str>,
        ) -> Result<Option<String>, SignalError> {
            self.calls
                .lock()
                .unwrap()
                .push((signal.action, alert_ref.map(str::to_string)));
            Ok((!signal.action.is_lifecycle()).then(|| format!("{}-ref", self.name)))
        }
    }

    fn lifecycle_input(action: signal::Action) -> SignalInput {
        SignalInput {
            dedup_key: Some("airflow:etl.load".into()),
            action,
            ..Default::default()
        }
    }

    #[test]
    fn resolve_goes_to_the_providers_holding_the_alert_with_their_refs() {
        use signal::Action;
        let db = temp_db();
        let chat = LifecycleProvider::new("chat", false);
        let pager = LifecycleProvider::new("pager", true);
        let other = LifecycleProvider::new("other", false);
        let client = client_with_routing(
            vec![chat.clone(), pager.clone(), other.clone()],
            fanout_to(&["chat", "pager"]),
            &db,
        );
        let mut trigger = input(Severity::Error);
        trigger.dedup_key = Some("airflow:etl.load".into());
        let raised = client
            .notify_sync(trigger, Duration::from_secs(5))
            .expect("trigger");
        assert_eq!(raised.status, DeliveryStatus::Delivered);

        let ack = client
            .notify_sync(lifecycle_input(Action::Acknowledge), Duration::from_secs(5))
            .expect("acknowledge");
        assert_eq!(ack.status, DeliveryStatus::Delivered);
        let resolved = client
            .notify_sync(lifecycle_input(Action::Resolve), Duration::from_secs(5))
            .expect("resolve");
        assert_eq!(resolved.status, DeliveryStatus::Delivered);
        assert_eq!(resolved.provider.as_deref(), Some("chat,pager"));

        assert_eq!(
            chat.calls(),
            vec![
                (Action::Trigger, None),
                (Action::Acknowledge, Some("chat-ref".into())),
                (Action::Resolve, Some("chat-ref".into())),
            ]
        );
        assert_eq!(pager.calls().len(), 3);
        assert!(other.calls().is_empty());

        // Resolved already: only the provider that resolves by key hears
        // of it again, and it ignores a key with nothing open.
        let again = client
            .notify_sync(lifecycle_input(Action::Resolve), Duration::from_secs(5))
            .expect("resolve again");
        assert_eq!(again.provider.as_deref(), Some("pager"));
        assert_eq!(chat.calls().len(), 3);

        // The resolve took the alert's title, since it gave none.
        let conn = rusqlite::Connection::open(&db).expect("open db");
        let title: String = conn
            .query_row(
                "SELECT title FROM signals WHERE payload_json LIKE '%\"action\":\"resolve\"%' LIMIT 1",
                [],
                |r| r.get(0),
            )
            .expect("resolve recorded");
        assert_eq!(title, "dbt model failed");
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn resolve_with_no_record_goes_only_to_providers_that_resolve_by_key() {
        use signal::Action;
        let db = temp_db();
        let chat = LifecycleProvider::new("chat", false);
        let pager = LifecycleProvider::new("pager", true);
        // The route matches errors only; the resolve is info, and still
        // reaches pager: the alert it closes may have had any severity.
        let mut routing = fanout_to(&["chat", "pager"]);
        routing.routes[0].match_rule.severity = vec![Severity::Error];
        let client = client_with_routing(vec![chat.clone(), pager.clone()], routing, &db);

        let result = client
            .notify_sync(lifecycle_input(Action::Resolve), Duration::from_secs(5))
            .expect("resolve");
        assert_eq!(result.status, DeliveryStatus::Delivered);
        assert_eq!(result.provider.as_deref(), Some("pager"));
        assert!(chat.calls().is_empty());
        assert_eq!(pager.calls(), vec![(Action::Resolve, None)]);
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn resolve_with_nowhere_to_go_is_skipped_not_sent_to_console() {
        let db = temp_db();
        let chat = LifecycleProvider::new("chat", false);
        let client = client_with(vec![chat.clone()], &["chat"], &db);

        let result = client
            .notify_sync(
                lifecycle_input(signal::Action::Resolve),
                Duration::from_secs(5),
            )
            .expect("resolve");
        assert_eq!(result.status, DeliveryStatus::Skipped);
        assert!(result.error.unwrap().contains("no open alert"));
        assert!(chat.calls().is_empty());
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn route_dedup_never_holds_back_a_resolve() {
        use signal::Action;
        let db = temp_db();
        let chat = LifecycleProvider::new("chat", false);
        let mut routing = routing_to(&["chat"]);
        routing.routes[0].dedup = Some(routing::Window(Duration::from_secs(3600)));
        let client = client_with_routing(vec![chat.clone()], routing, &db);

        let mut trigger = input(Severity::Error);
        trigger.dedup_key = Some("airflow:etl.load".into());
        for _ in 0..2 {
            let _ = client
                .notify_sync(trigger.clone(), Duration::from_secs(5))
                .expect("trigger");
        }
        let resolved = client
            .notify_sync(lifecycle_input(Action::Resolve), Duration::from_secs(5))
            .expect("resolve");
        assert_eq!(resolved.status, DeliveryStatus::Delivered);
        assert_eq!(
            chat.calls(),
            vec![
                (Action::Trigger, None),
                (Action::Resolve, Some("chat-ref".into()))
            ]
        );
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn notify_sync_times_out_and_records_the_failure() {
        let db = temp_db();
        let client = client_with(vec![Arc::new(HangingProvider)], &["hanging"], &db);

        let result = client
            .notify_sync(input(Severity::Error), Duration::from_millis(50))
            .expect("notify_sync returns a result, not an error, on timeout");

        assert_eq!(result.status, DeliveryStatus::Failed);
        assert_eq!(result.attempts, 0);
        assert!(result
            .error
            .as_deref()
            .is_some_and(|e| e.contains("timed out")));
        assert_eq!(stored_rows(&db), vec![("failed".to_string(), None)]);
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn notify_sync_rejects_invalid_input_without_recording_it() {
        let db = temp_db();
        let client = client_with(vec![FlakyProvider::new("ok", 0)], &["ok"], &db);
        let mut bad = input(Severity::Info);
        bad.title = "  ".into();

        let err = client
            .notify_sync(bad, Duration::from_secs(1))
            .expect_err("empty title must be rejected");

        assert!(matches!(err, SignalError::Validation(_)));
        assert!(stored_rows(&db).is_empty());
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn notify_async_delivers_in_the_background_and_records_it() {
        let db = temp_db();
        let ok = FlakyProvider::new("ok", 0);
        let client = client_with(vec![ok.clone()], &["ok"], &db);

        client.notify_async(input(Severity::Error));

        assert!(client.flush(Duration::from_secs(5)));
        assert_eq!(
            stored_rows(&db),
            vec![("delivered".to_string(), Some("ok".to_string()))]
        );
        assert_eq!(ok.calls(), 1);
        let _ = std::fs::remove_file(&db);
    }

    /// Sleeps for `delay` and then succeeds.
    struct SlowProvider(Duration);

    #[async_trait::async_trait]
    impl Provider for SlowProvider {
        fn name(&self) -> &'static str {
            "slow"
        }

        async fn send(&self, _signal: &Signal) -> Result<(), SignalError> {
            tokio::time::sleep(self.0).await;
            Ok(())
        }
    }

    /// Captures what the sink holds at the moment of delivery.
    struct SinkObserver {
        db: String,
        seen: std::sync::Mutex<Vec<(String, Option<String>)>>,
    }

    #[async_trait::async_trait]
    impl Provider for SinkObserver {
        fn name(&self) -> &'static str {
            "observer"
        }

        async fn send(&self, _signal: &Signal) -> Result<(), SignalError> {
            *self.seen.lock().expect("seen") = stored_rows(&self.db);
            Ok(())
        }
    }

    #[test]
    fn signal_is_saved_as_pending_before_delivery() {
        let db = temp_db();
        let observer = Arc::new(SinkObserver {
            db: db.clone(),
            seen: Default::default(),
        });
        let client = client_with(vec![observer.clone()], &["observer"], &db);

        let result = client
            .notify_sync(input(Severity::Error), Duration::from_secs(5))
            .expect("notify_sync");

        assert_eq!(result.status, DeliveryStatus::Delivered);
        assert_eq!(
            *observer.seen.lock().expect("seen"),
            vec![("pending".to_string(), None)]
        );
        assert_eq!(
            stored_rows(&db),
            vec![("delivered".to_string(), Some("observer".to_string()))]
        );
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn notify_async_saves_the_signal_before_returning() {
        let db = temp_db();
        let client = client_with(
            vec![Arc::new(SlowProvider(Duration::from_millis(200)))],
            &["slow"],
            &db,
        );

        client.notify_async(input(Severity::Error));

        assert_eq!(stored_rows(&db), vec![("pending".to_string(), None)]);
        drop(client);
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn flush_waits_for_background_deliveries() {
        let db = temp_db();
        let client = client_with(
            vec![Arc::new(SlowProvider(Duration::from_millis(100)))],
            &["slow"],
            &db,
        );

        client.notify_async(input(Severity::Error));
        client.notify_async(input(Severity::Error));

        assert!(client.flush(Duration::from_secs(5)));
        assert_eq!(
            stored_rows(&db),
            vec![("delivered".to_string(), Some("slow".to_string())); 2]
        );
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn flush_gives_up_after_the_timeout_and_leaves_the_signal_pending() {
        let db = temp_db();
        let client = client_with(
            vec![Arc::new(SlowProvider(Duration::from_millis(300)))],
            &["slow"],
            &db,
        );

        client.notify_async(input(Severity::Error));

        assert!(!client.flush(Duration::from_millis(20)));
        assert_eq!(stored_rows(&db), vec![("pending".to_string(), None)]);
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn dropping_the_client_finishes_background_deliveries() {
        let db = temp_db();
        let client = client_with(
            vec![Arc::new(SlowProvider(Duration::from_millis(100)))],
            &["slow"],
            &db,
        );

        client.notify_async(input(Severity::Error));
        drop(client);

        assert_eq!(
            stored_rows(&db),
            vec![("delivered".to_string(), Some("slow".to_string()))]
        );
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn a_sink_that_cannot_record_still_lets_the_signal_through() {
        struct BrokenRecord;
        impl SignalSink for BrokenRecord {
            fn record(&self, _: &Signal) -> Result<(), SignalError> {
                Err(SignalError::Sink("disk full".into()))
            }
            fn complete(&self, _: &Signal, _: &DeliveryResult) -> Result<(), SignalError> {
                Ok(())
            }
        }
        let ok = FlakyProvider::new("ok", 0);
        let mut client = client_with(vec![ok.clone()], &["ok"], &temp_db());
        client.sink = Arc::new(BrokenRecord);

        let result = client
            .notify_sync(input(Severity::Error), Duration::from_secs(5))
            .expect("notify_sync");

        assert_eq!(result.status, DeliveryStatus::Delivered);
        assert_eq!(ok.calls(), 1);
    }

    #[test]
    fn notify_async_drops_invalid_input_without_delivering() {
        let db = temp_db();
        let ok = FlakyProvider::new("ok", 0);
        let client = client_with(vec![ok.clone()], &["ok"], &db);
        let mut bad = input(Severity::Info);
        bad.source = String::new();

        client.notify_async(bad);
        std::thread::sleep(Duration::from_millis(100));

        assert_eq!(ok.calls(), 0);
        assert!(stored_rows(&db).is_empty());
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn from_config_registers_only_configured_providers() {
        let db = temp_db();
        let yaml = format!(
            "providers:\n  slack:\n    webhook_url: \"https://hooks.example.test/x\"\nstorage:\n  path: \"{db}\"\n"
        );
        let client = SignalClient::from_config(&Config::from_yaml_str(&yaml).expect("config"))
            .expect("client");

        let pipeline = client.pipeline();
        let mut names: Vec<&str> = pipeline.providers.keys().map(String::as_str).collect();
        names.sort_unstable();
        assert_eq!(names, vec!["console", "slack"]);
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn from_config_registers_pagerduty_and_teams() {
        let db = temp_db();
        let yaml = format!(
            "providers:\n  pagerduty:\n    routing_key: k\n  teams:\n    webhook_url: \"https://example.test/t\"\nstorage:\n  path: \"{db}\"\n"
        );
        let client = SignalClient::from_config(&Config::from_yaml_str(&yaml).expect("config"))
            .expect("client");

        let pipeline = client.pipeline();
        let mut names: Vec<&str> = pipeline.providers.keys().map(String::as_str).collect();
        names.sort_unstable();
        assert_eq!(names, vec!["console", "pagerduty", "teams"]);
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn failed_pagerduty_falls_back_to_teams() {
        let server_rt = tokio::runtime::Runtime::new().expect("server runtime");
        let server = server_rt.block_on(async {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/pd"))
                .respond_with(ResponseTemplate::new(400))
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .and(path("/teams"))
                .respond_with(ResponseTemplate::new(202))
                .expect(1)
                .mount(&server)
                .await;
            server
        });

        let db = temp_db();
        let uri = server.uri();
        let yaml = format!(
            "providers:\n  pagerduty:\n    routing_key: k\n    url: \"{uri}/pd\"\n  teams:\n    webhook_url: \"{uri}/teams\"\nroutes:\n  - match:\n      severity: [error]\n    providers: [pagerduty, teams]\nstorage:\n  path: \"{db}\"\n"
        );
        let client = SignalClient::from_config(&Config::from_yaml_str(&yaml).expect("config"))
            .expect("client");

        let result = client
            .notify_sync(input(Severity::Error), Duration::from_secs(30))
            .expect("notify_sync");

        assert_eq!(result.status, DeliveryStatus::Delivered);
        assert_eq!(result.provider.as_deref(), Some("teams"));
        server_rt.block_on(server.verify());
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn fanout_route_pages_pagerduty_and_posts_to_teams() {
        let server_rt = tokio::runtime::Runtime::new().expect("server runtime");
        let server = server_rt.block_on(async {
            let server = MockServer::start().await;
            for p in ["/pd", "/teams"] {
                Mock::given(method("POST"))
                    .and(path(p))
                    .respond_with(ResponseTemplate::new(202))
                    .expect(1)
                    .mount(&server)
                    .await;
            }
            server
        });

        let db = temp_db();
        let uri = server.uri();
        let yaml = format!(
            "providers:\n  pagerduty:\n    routing_key: k\n    url: \"{uri}/pd\"\n  teams:\n    webhook_url: \"{uri}/teams\"\nroutes:\n  - match:\n      severity: [error]\n    providers: [pagerduty, teams]\n    mode: fanout\nstorage:\n  path: \"{db}\"\n"
        );
        let client = SignalClient::from_config(&Config::from_yaml_str(&yaml).expect("config"))
            .expect("client");

        let result = client
            .notify_sync(input(Severity::Error), Duration::from_secs(30))
            .expect("notify_sync");

        assert_eq!(result.status, DeliveryStatus::Delivered);
        assert_eq!(result.provider.as_deref(), Some("pagerduty,teams"));
        server_rt.block_on(server.verify());
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn failed_opsgenie_falls_back_to_slack() {
        let server_rt = tokio::runtime::Runtime::new().expect("server runtime");
        let server = server_rt.block_on(async {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/og"))
                .respond_with(ResponseTemplate::new(422))
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .and(path("/slack"))
                .respond_with(ResponseTemplate::new(200))
                .expect(1)
                .mount(&server)
                .await;
            server
        });

        let db = temp_db();
        let uri = server.uri();
        let yaml = format!(
            "providers:\n  opsgenie:\n    api_key: k\n    url: \"{uri}/og\"\n  slack:\n    webhook_url: \"{uri}/slack\"\nroutes:\n  - match:\n      severity: [error]\n    providers: [opsgenie, slack]\nstorage:\n  path: \"{db}\"\n"
        );
        let client = SignalClient::from_config(&Config::from_yaml_str(&yaml).expect("config"))
            .expect("client");

        let result = client
            .notify_sync(input(Severity::Error), Duration::from_secs(30))
            .expect("notify_sync");

        assert_eq!(result.status, DeliveryStatus::Delivered);
        assert_eq!(result.provider.as_deref(), Some("slack"));
        server_rt.block_on(server.verify());
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn from_config_fails_when_the_sink_cannot_be_opened() {
        let yaml = "storage:\n  path: \"/nonexistent-opssignal-dir/sub/signals.db\"\n";
        let err = SignalClient::from_config(&Config::from_yaml_str(yaml).expect("config"))
            .err()
            .expect("unopenable sink must fail");
        assert!(matches!(err, SignalError::Sink(_)));
    }

    fn throttled(route: routing::Route, dedup: Option<&str>, rate: Option<&str>) -> routing::Route {
        routing::Route {
            dedup: dedup.map(|w| w.parse().expect("window")),
            rate_limit: rate.map(|r| crate::config::from_yaml(r).expect("rate_limit")),
            ..route
        }
    }

    fn deduped(providers: &[&str], mode: routing::DeliveryMode) -> RoutingConfig {
        let mut routing = route(providers, mode);
        routing.routes[0] = throttled(routing.routes[0].clone(), Some("10m"), None);
        routing
    }

    #[test]
    fn dedup_sends_an_incident_once_per_window() {
        let db = temp_db();
        let pd = FlakyProvider::new("pagerduty", 0);
        let client = client_with_routing(
            vec![pd.clone()],
            deduped(&["pagerduty"], routing::DeliveryMode::Failover),
            &db,
        );

        let first = client
            .notify_sync(input(Severity::Error), Duration::from_secs(5))
            .expect("first");
        assert_eq!(first.status, DeliveryStatus::Delivered);
        assert!(first.suppressed.is_empty());

        for _ in 0..5 {
            let repeat = client
                .notify_sync(input(Severity::Error), Duration::from_secs(5))
                .expect("repeat");
            assert_eq!(repeat.status, DeliveryStatus::Skipped);
            assert!(repeat.deliveries.is_empty());
            assert_eq!(repeat.suppressed.len(), 1);
            let error = repeat.error.expect("reason");
            assert!(
                error.starts_with("route [pagerduty]: duplicate of a signal sent"),
                "{error}"
            );
        }
        assert_eq!(pd.calls(), 1);

        // A different incident is not a duplicate.
        let mut other = input(Severity::Error);
        other.title = "another model failed".into();
        let other = client
            .notify_sync(other, Duration::from_secs(5))
            .expect("other");
        assert_eq!(other.status, DeliveryStatus::Delivered);
        assert_eq!(pd.calls(), 2);

        // Suppressed signals are still recorded.
        let rows = stored_rows(&db);
        assert_eq!(rows.len(), 7);
        assert_eq!(
            rows.iter()
                .filter(|(status, _)| status == "skipped")
                .count(),
            5
        );
        drop(client);
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn suppressed_route_leaves_other_matching_routes_sending() {
        let db = temp_db();
        let pd = FlakyProvider::new("pagerduty", 0);
        let slack = FlakyProvider::new("slack", 0);
        let mut routing = deduped(&["pagerduty"], routing::DeliveryMode::Fanout);
        routing.routes.push(
            route(&["slack"], routing::DeliveryMode::Failover)
                .routes
                .remove(0),
        );
        let client = client_with_routing(vec![pd.clone(), slack.clone()], routing, &db);

        for _ in 0..3 {
            let _ = client
                .notify_sync(input(Severity::Error), Duration::from_secs(5))
                .expect("notify");
        }
        let last = client
            .notify_sync(input(Severity::Error), Duration::from_secs(5))
            .expect("notify");

        assert_eq!(last.status, DeliveryStatus::Delivered);
        assert_eq!(last.provider.as_deref(), Some("slack"));
        assert_eq!(last.suppressed.len(), 1);
        assert_eq!(pd.calls(), 1);
        assert_eq!(slack.calls(), 4);
        drop(client);
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn rate_limit_caps_sends_across_incidents() {
        let db = temp_db();
        let pd = FlakyProvider::new("pagerduty", 0);
        let mut routing = route(&["pagerduty"], routing::DeliveryMode::Failover);
        routing.routes[0] = throttled(routing.routes[0].clone(), None, Some("{max: 3, per: 1h}"));
        let client = client_with_routing(vec![pd.clone()], routing, &db);

        let statuses: Vec<DeliveryStatus> = (0..10)
            .map(|i| {
                let mut signal = input(Severity::Error);
                signal.title = format!("model {i} failed");
                client
                    .notify_sync(signal, Duration::from_secs(5))
                    .expect("notify")
                    .status
            })
            .collect();

        assert_eq!(pd.calls(), 3);
        assert_eq!(
            statuses
                .iter()
                .filter(|s| **s == DeliveryStatus::Skipped)
                .count(),
            7
        );
        drop(client);
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn a_failed_send_does_not_start_the_dedup_window() {
        let db = temp_db();
        // Fails all 3 attempts of the first signal, then recovers.
        let pd = FlakyProvider::new("pagerduty", MAX_RETRY_ATTEMPTS);
        let client = client_with_routing(
            vec![pd.clone()],
            deduped(&["pagerduty"], routing::DeliveryMode::Failover),
            &db,
        );

        let first = client
            .notify_sync(input(Severity::Error), Duration::from_secs(5))
            .expect("first");
        assert_eq!(first.status, DeliveryStatus::Failed);
        let retry = client
            .notify_sync(input(Severity::Error), Duration::from_secs(5))
            .expect("retry");
        assert_eq!(retry.status, DeliveryStatus::Delivered);
        let repeat = client
            .notify_sync(input(Severity::Error), Duration::from_secs(5))
            .expect("repeat");
        assert_eq!(repeat.status, DeliveryStatus::Skipped);
        drop(client);
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn notify_async_applies_dedup_too() {
        let db = temp_db();
        let pd = FlakyProvider::new("pagerduty", 0);
        let client = client_with_routing(
            vec![pd.clone()],
            deduped(&["pagerduty"], routing::DeliveryMode::Failover),
            &db,
        );
        for _ in 0..20 {
            client.notify_async(input(Severity::Error));
        }
        assert!(client.flush(Duration::from_secs(5)));
        assert_eq!(pd.calls(), 1);
        drop(client);
        let _ = std::fs::remove_file(&db);
    }

    /// Keeps the title of every signal it is sent.
    #[derive(Default)]
    struct Capture {
        titles: Mutex<Vec<String>>,
    }

    impl Capture {
        fn titles(&self) -> Vec<String> {
            self.titles.lock().expect("titles").clone()
        }
    }

    #[async_trait::async_trait]
    impl Provider for Capture {
        fn name(&self) -> &'static str {
            "slack"
        }

        async fn send(&self, signal: &Signal) -> Result<(), SignalError> {
            self.titles
                .lock()
                .expect("titles")
                .push(signal.title.clone());
            Ok(())
        }
    }

    fn grouped(providers: &[&str], by: &[&str], wait: Duration) -> routing::Route {
        routing::Route {
            group_by: Some(by.iter().map(|f| f.to_string()).collect()),
            group_wait: Some(routing::Window(wait)),
            ..route(providers, routing::DeliveryMode::Failover)
                .routes
                .remove(0)
        }
    }

    fn run_input(run: &str, i: usize) -> SignalInput {
        SignalInput {
            source: "dbt".into(),
            event_type: "dbt_test_failed".into(),
            title: format!("test {i} failed"),
            severity: Severity::Error,
            run_id: Some(run.into()),
            ..Default::default()
        }
    }

    const LONG: Duration = Duration::from_secs(600);

    #[test]
    fn grouped_route_sends_one_digest_on_flush() {
        let db = temp_db();
        let slack = Arc::new(Capture::default());
        let routing = RoutingConfig {
            routes: vec![grouped(&["slack"], &["run_id"], LONG)],
        };
        let client = client_with_routing(vec![slack.clone()], routing, &db);

        for i in 0..40 {
            client.notify_async(run_input("r1", i));
        }
        assert!(slack.titles().is_empty(), "held until the group closes");
        assert!(client.flush(Duration::from_secs(5)));

        assert_eq!(slack.titles(), vec!["test 0 failed (+39 more)".to_string()]);
        // 40 members and the digest, all delivered.
        let rows = stored_rows(&db);
        assert_eq!(rows.len(), 41);
        assert!(
            rows.iter().all(|(status, _)| status == "delivered"),
            "{rows:?}"
        );
        drop(client);
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn group_wait_sends_the_digest_without_a_flush() {
        let db = temp_db();
        let slack = Arc::new(Capture::default());
        let routing = RoutingConfig {
            routes: vec![grouped(&["slack"], &[], Duration::from_secs(1))],
        };
        let client = client_with_routing(vec![slack.clone()], routing, &db);

        for i in 0..3 {
            let result = client
                .notify_sync(run_input("r1", i), Duration::from_secs(5))
                .expect("notify");
            assert_eq!(result.status, DeliveryStatus::Grouped);
            assert_eq!(
                result.grouped,
                vec!["route [slack]: held for a digest (group_wait 1s)".to_string()]
            );
            assert!(result.error.is_none());
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while slack.titles().is_empty() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(slack.titles(), vec!["test 0 failed (+2 more)".to_string()]);
        drop(client);
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn each_group_by_value_gets_its_own_digest_and_one_is_sent_as_is() {
        let db = temp_db();
        let slack = Arc::new(Capture::default());
        let routing = RoutingConfig {
            routes: vec![grouped(&["slack"], &["run_id"], LONG)],
        };
        let client = client_with_routing(vec![slack.clone()], routing, &db);

        client.notify_async(run_input("r1", 0));
        client.notify_async(run_input("r1", 1));
        client.notify_async(run_input("r2", 2));
        let results = client.flush_groups(Duration::from_secs(5));

        assert_eq!(results.len(), 2);
        assert!(results
            .iter()
            .all(|r| r.status == DeliveryStatus::Delivered));
        let mut titles = slack.titles();
        titles.sort();
        assert_eq!(titles, vec!["test 0 failed (+1 more)", "test 2 failed"]);
        drop(client);
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn a_signal_also_sent_now_keeps_its_own_outcome() {
        let db = temp_db();
        let slack = Arc::new(Capture::default());
        let pd = FlakyProvider::new("pagerduty", 0);
        let mut routing = route(&["pagerduty"], routing::DeliveryMode::Failover);
        routing.routes.push(grouped(&["slack"], &[], LONG));
        let client = client_with_routing(vec![slack.clone(), pd.clone()], routing, &db);

        let result = client
            .notify_sync(input(Severity::Error), Duration::from_secs(5))
            .expect("notify");
        assert_eq!(result.status, DeliveryStatus::Delivered);
        assert_eq!(result.provider.as_deref(), Some("pagerduty"));
        assert_eq!(result.grouped.len(), 1);
        assert_eq!(pd.calls(), 1);

        assert_eq!(client.flush_groups(Duration::from_secs(5)).len(), 1);
        assert_eq!(slack.titles(), vec!["dbt model failed".to_string()]);
        assert_eq!(
            stored_rows(&db),
            vec![("delivered".to_string(), Some("pagerduty".to_string()))]
        );
        drop(client);
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn rate_limit_on_a_grouped_route_counts_digests() {
        let db = temp_db();
        let slack = Arc::new(Capture::default());
        let mut route = grouped(&["slack"], &["run_id"], LONG);
        route.rate_limit = Some(crate::config::from_yaml("{max: 1, per: 1h}").expect("limit"));
        let client = client_with_routing(
            vec![slack.clone()],
            RoutingConfig {
                routes: vec![route],
            },
            &db,
        );

        // Ten members fit in one digest whatever the limit.
        for i in 0..10 {
            client.notify_async(run_input("r1", i));
        }
        let first = client.flush_groups(Duration::from_secs(5));
        assert_eq!(first[0].status, DeliveryStatus::Delivered);

        for i in 0..3 {
            client.notify_async(run_input("r2", i));
        }
        let second = client.flush_groups(Duration::from_secs(5));
        assert_eq!(second[0].status, DeliveryStatus::Skipped);
        assert!(second[0].suppressed[0].contains("rate limit of 1 per 1h"));

        assert_eq!(slack.titles().len(), 1);
        let skipped = stored_rows(&db)
            .into_iter()
            .filter(|(status, _)| status == "skipped")
            .count();
        // The second digest and its three members.
        assert_eq!(skipped, 4);
        drop(client);
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn dedup_on_a_grouped_route_keeps_repeats_out_of_the_digest() {
        let db = temp_db();
        let slack = Arc::new(Capture::default());
        let route = throttled(grouped(&["slack"], &[], LONG), Some("10m"), None);
        let client = client_with_routing(
            vec![slack.clone()],
            RoutingConfig {
                routes: vec![route],
            },
            &db,
        );

        for _ in 0..5 {
            client.notify_async(input(Severity::Error));
        }
        client.notify_async(run_input("r1", 1));
        assert!(client.flush(Duration::from_secs(5)));
        assert_eq!(
            slack.titles(),
            vec!["dbt model failed (+1 more)".to_string()]
        );
        drop(client);
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn dropping_the_client_sends_open_groups() {
        let db = temp_db();
        let slack = Arc::new(Capture::default());
        let client = client_with_routing(
            vec![slack.clone()],
            RoutingConfig {
                routes: vec![grouped(&["slack"], &[], LONG)],
            },
            &db,
        );
        client.notify_async(run_input("r1", 0));
        client.notify_async(run_input("r1", 1));
        drop(client);
        assert_eq!(slack.titles(), vec!["test 0 failed (+1 more)".to_string()]);
        let _ = std::fs::remove_file(&db);
    }

    // ---- replay ----

    /// A signal as a process that died mid-delivery left it: stored
    /// `pending`, `minutes` ago.
    fn left_pending(db: &str, input: SignalInput, minutes: i64) -> Signal {
        let mut signal = Signal::from_input(input);
        signal.timestamp -= chrono::Duration::minutes(minutes);
        SqliteSink::open(db)
            .expect("sink")
            .record(&signal)
            .expect("record");
        signal
    }

    fn stored_status(db: &str, id: uuid::Uuid) -> String {
        rusqlite::Connection::open(db)
            .expect("reopen")
            .query_row(
                "SELECT delivery_status FROM signals WHERE id = ?1",
                [id.to_string()],
                |r| r.get(0),
            )
            .expect("row")
    }

    fn replay_now(client: &SignalClient) -> replay::ReplayReport {
        client
            .replay(&ReplayOptions::default(), Duration::from_secs(10))
            .expect("replay")
    }

    #[test]
    fn replay_delivers_a_signal_a_crashed_process_left_pending() {
        let db = temp_db();
        let signal = left_pending(&db, input(Severity::Error), 10);
        let slack = FlakyProvider::new("slack", 0);
        let client = client_with(vec![slack.clone()], &["slack"], &db);

        let report = replay_now(&client);
        assert_eq!(report.replayed.len(), 1);
        assert_eq!(report.replayed[0].signal_id, signal.id);
        assert_eq!(report.replayed[0].result.status, DeliveryStatus::Delivered);
        assert_eq!(slack.calls(), 1);
        assert_eq!(stored_status(&db, signal.id), "delivered");

        assert!(replay_now(&client).replayed.is_empty(), "nothing left");
        assert_eq!(slack.calls(), 1);
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn replay_leaves_signals_a_live_process_may_still_be_sending() {
        let db = temp_db();
        let signal = left_pending(&db, input(Severity::Error), 1);
        let slack = FlakyProvider::new("slack", 0);
        let client = client_with(vec![slack.clone()], &["slack"], &db);

        assert!(replay_now(&client).replayed.is_empty());
        assert_eq!(slack.calls(), 0);
        assert_eq!(stored_status(&db, signal.id), "pending");
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn replay_skips_providers_that_already_delivered() {
        let db = temp_db();
        let signal = left_pending(&db, input(Severity::Error), 10);
        SqliteSink::open(&db)
            .expect("sink")
            .provider_outcome(
                &signal,
                &ProviderOutcome {
                    provider: "slack".into(),
                    status: DeliveryStatus::Delivered,
                    error: None,
                    attempts: 1,
                },
            )
            .expect("outcome");
        let slack = FlakyProvider::new("slack", 0);
        let pd = FlakyProvider::new("pagerduty", 0);
        let client = client_with_routing(
            vec![slack.clone(), pd.clone()],
            fanout_to(&["slack", "pagerduty"]),
            &db,
        );

        let report = replay_now(&client);
        let result = &report.replayed[0].result;
        assert_eq!(result.status, DeliveryStatus::Delivered);
        assert_eq!(result.provider.as_deref(), Some("slack,pagerduty"));
        assert_eq!((slack.calls(), pd.calls()), (0, 1));
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn replay_by_two_processes_sends_each_signal_once() {
        let db = temp_db();
        for _ in 0..5 {
            left_pending(&db, input(Severity::Error), 10);
        }
        let slack = FlakyProvider::new("slack", 0);
        let a = client_with(vec![slack.clone()], &["slack"], &db);
        let b = client_with(vec![slack.clone()], &["slack"], &db);

        let (ra, rb) = std::thread::scope(|s| {
            let ta = s.spawn(|| replay_now(&a));
            let tb = s.spawn(|| replay_now(&b));
            (ta.join().expect("a"), tb.join().expect("b"))
        });
        assert_eq!(ra.replayed.len() + rb.replayed.len(), 5);
        assert_eq!(slack.calls(), 5);
        let _ = std::fs::remove_file(&db);
    }

    /// Records the admission `signal` got when it was raised.
    fn admitted_when_raised(db: &str, route: &routing::Route, signal: &Signal) {
        Throttle::open(db)
            .expect("throttle")
            .admit(
                route,
                signal,
                signal.timestamp.timestamp_millis(),
                &mut Admission::default(),
            )
            .expect("admitted");
    }

    fn throttle_rows(db: &str) -> i64 {
        rusqlite::Connection::open(db)
            .expect("reopen")
            .query_row("SELECT COUNT(*) FROM throttle", [], |r| r.get(0))
            .expect("count")
    }

    #[test]
    fn replay_keeps_the_first_admission_without_counting_it_again() {
        let db = temp_db();
        let routing = deduped(&["pagerduty"], routing::DeliveryMode::Failover);
        let signal = left_pending(&db, input(Severity::Error), 6);
        admitted_when_raised(&db, &routing.routes[0], &signal);
        let pd = FlakyProvider::new("pagerduty", 0);
        let client = client_with_routing(vec![pd.clone()], routing, &db);

        let report = replay_now(&client);
        assert_eq!(report.replayed[0].result.status, DeliveryStatus::Delivered);
        assert_eq!(pd.calls(), 1);
        assert_eq!(throttle_rows(&db), 1, "not counted twice");
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn replay_holds_back_an_incident_that_was_sent_again_later() {
        let db = temp_db();
        let routing = deduped(&["pagerduty"], routing::DeliveryMode::Failover);
        let first = left_pending(&db, input(Severity::Error), 20);
        admitted_when_raised(&db, &routing.routes[0], &first);
        let pd = FlakyProvider::new("pagerduty", 0);
        let client = client_with_routing(vec![pd.clone()], routing, &db);
        // A retry of the same task, 14 minutes later, after the window.
        let mut again = Signal::from_input(input(Severity::Error));
        again.timestamp -= chrono::Duration::minutes(6);
        admitted_when_raised(&db, &client.pipeline().routing.routes[0], &again);

        let report = replay_now(&client);
        let result = &report.replayed[0].result;
        assert_eq!(result.status, DeliveryStatus::Skipped);
        assert!(result.suppressed[0].contains("sent again"), "{result:?}");
        assert_eq!(pd.calls(), 0);
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn replay_skips_an_alert_resolved_after_it_was_raised() {
        let db = temp_db();
        let alert = left_pending(&db, input(Severity::Error), 20);
        let mut resolve = Signal::from_input(SignalInput {
            dedup_key: alert.dedup_key.clone(),
            action: signal::Action::Resolve,
            ..input(Severity::Error)
        });
        resolve.timestamp -= chrono::Duration::minutes(15);
        let delivered = DeliveryResult {
            status: DeliveryStatus::Delivered,
            ..DeliveryResult::pending()
        };
        SqliteSink::open(&db)
            .expect("sink")
            .complete(&resolve, &delivered)
            .expect("store resolve");
        let slack = FlakyProvider::new("slack", 0);
        let client = client_with(vec![slack.clone()], &["slack"], &db);

        let report = replay_now(&client);
        assert_eq!(report.replayed[0].result.status, DeliveryStatus::Skipped);
        assert_eq!(slack.calls(), 0);
        assert_eq!(stored_status(&db, alert.id), "skipped");
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn replayed_resolve_goes_to_the_provider_holding_the_alert() {
        let db = temp_db();
        let slack = LifecycleProvider::new("slack", false);
        let client = client_with(vec![slack.clone()], &["slack"], &db);
        let raised = client
            .send(
                SignalInput {
                    dedup_key: Some("airflow:etl.load".into()),
                    ..input(Severity::Error)
                },
                Duration::from_secs(5),
            )
            .expect("raise");
        left_pending(
            &db,
            SignalInput {
                dedup_key: raised.dedup_key.clone(),
                ..lifecycle_input(signal::Action::Resolve)
            },
            10,
        );

        let report = replay_now(&client);
        assert_eq!(report.replayed[0].result.status, DeliveryStatus::Delivered);
        assert_eq!(
            slack.calls().last(),
            Some(&(signal::Action::Resolve, Some("slack-ref".to_string())))
        );
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn replay_regroups_members_whose_digest_never_went_out() {
        let db = temp_db();
        let sink = SqliteSink::open(&db).expect("sink");
        let held = DeliveryResult {
            status: DeliveryStatus::Grouped,
            ..DeliveryResult::pending()
        };
        let mut ids = Vec::new();
        for i in 0..2 {
            let mut member = Signal::from_input(run_input("42", i));
            member.timestamp -= chrono::Duration::minutes(10);
            sink.complete(&member, &held).expect("grouped");
            ids.push(member.id);
        }
        let slack = Arc::new(Capture::default());
        let client = client_with_routing(
            vec![slack.clone()],
            RoutingConfig {
                routes: vec![grouped(&["slack"], &["run_id"], Duration::from_secs(60))],
            },
            &db,
        );

        let report = replay_now(&client);
        assert_eq!(report.replayed.len(), 2);
        assert!(report
            .replayed
            .iter()
            .all(|r| r.result.status == DeliveryStatus::Grouped));
        let digests = client.flush_groups(Duration::from_secs(5));
        assert_eq!(digests.len(), 1);
        assert_eq!(slack.titles(), ["test 0 failed (+1 more)"]);
        for id in ids {
            assert_eq!(stored_status(&db, id), "delivered");
        }
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn an_interrupted_digest_is_closed_not_resent() {
        let db = temp_db();
        let mut digest = Signal::from_input(SignalInput {
            dedup_key: Some("digest:abc".into()),
            metadata: Some(serde_json::json!({"digest": {"count": 2}})),
            ..input(Severity::Error)
        });
        digest.timestamp -= chrono::Duration::minutes(10);
        SqliteSink::open(&db)
            .expect("sink")
            .record(&digest)
            .expect("record");
        let slack = FlakyProvider::new("slack", 0);
        let client = client_with(vec![slack.clone()], &["slack"], &db);

        let report = replay_now(&client);
        assert_eq!(report.replayed[0].result.status, DeliveryStatus::Failed);
        assert_eq!(slack.calls(), 0);
        assert_eq!(stored_status(&db, digest.id), "failed");
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn failed_signals_are_retried_only_when_asked() {
        let db = temp_db();
        let mut signal = Signal::from_input(input(Severity::Error));
        signal.timestamp -= chrono::Duration::minutes(10);
        let failed = DeliveryResult {
            status: DeliveryStatus::Failed,
            ..DeliveryResult::pending()
        };
        SqliteSink::open(&db)
            .expect("sink")
            .complete(&signal, &failed)
            .expect("failed");
        let slack = FlakyProvider::new("slack", 0);
        let client = client_with(vec![slack.clone()], &["slack"], &db);

        assert!(replay_now(&client).replayed.is_empty());
        let report = client
            .replay(
                &ReplayOptions {
                    include_failed: true,
                    ..ReplayOptions::default()
                },
                Duration::from_secs(10),
            )
            .expect("replay");
        assert_eq!(report.replayed[0].result.status, DeliveryStatus::Delivered);
        assert_eq!(slack.calls(), 1);
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn a_new_client_replays_in_the_background_by_default() {
        let db = temp_db();
        let signal = left_pending(&db, input(Severity::Error), 10);
        let config = Config::from_yaml_str(&format!("storage:\n  path: {db}\n")).expect("config");
        assert!(config.storage.replay.on_start);
        let client = SignalClient::from_config(&config).expect("client");
        assert!(client.flush(Duration::from_secs(10)));
        assert_eq!(stored_status(&db, signal.id), "delivered");
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn replay_on_start_can_be_turned_off() {
        let db = temp_db();
        let signal = left_pending(&db, input(Severity::Error), 10);
        let config = Config::from_yaml_str(&format!(
            "storage:\n  path: {db}\n  replay:\n    on_start: false\n"
        ))
        .expect("config");
        let client = SignalClient::from_config(&config).expect("client");
        assert!(client.flush(Duration::from_secs(10)));
        assert_eq!(stored_status(&db, signal.id), "pending");
        let _ = std::fs::remove_file(&db);
    }
}
