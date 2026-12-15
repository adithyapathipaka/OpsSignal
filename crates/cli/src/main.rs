#![forbid(unsafe_code)]

use clap::{Args, Parser, Subcommand};
use opssignal_core::config::Config;
use opssignal_core::delivery::{DeliveryResult, DeliveryStatus};
use opssignal_core::replay::ReplayOptions;
use opssignal_core::routing::Window;
use opssignal_core::signal::{Action, Severity, Signal, SignalError, SignalInput};
use opssignal_core::source::{ConfigSource, LoadOptions};
use opssignal_core::{Pipeline, SignalClient};
use std::time::Duration;

const NOTIFY_TIMEOUT: Duration = Duration::from_secs(5);
/// How long `replay` keeps sending; signals not reached are left for
/// the next run.
const REPLAY_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Parser)]
#[command(name = "signal", version, about = "Operational signal SDK CLI")]
struct Cli {
    /// Path or URL (https://, s3://, gs://, az://) of signal.yaml, or several
    /// comma separated, lowest priority first. Defaults to $SIGNAL_CONFIG,
    /// then ./signal.yaml.
    #[arg(long, global = true)]
    config: Option<String>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Send a signal from the shell, CI, or a cron job.
    Notify(SignalArgs),
    /// Send many signals, one JSON object per line, from a file or
    /// stdin. Routes that set group_by or group_wait send one digest
    /// per group before the command exits.
    NotifyBatch {
        /// File of newline-delimited JSON signals; `-` (the default)
        /// reads stdin.
        #[arg(default_value = "-")]
        file: String,
    },
    /// Acknowledge the alert with a dedup key on the providers holding
    /// it (PagerDuty, Opsgenie, a Slack bot message, ...).
    Acknowledge(LifecycleArgs),
    /// Resolve the alert with a dedup key on the providers holding it.
    Resolve(LifecycleArgs),
    /// Deliver the signals a crashed or killed process left unfinished
    /// in the SQLite file (still pending, or held for a digest that
    /// never went out), skipping providers that already have them. Safe
    /// to run from cron next to other processes sharing the file.
    Replay {
        /// Only signals stored at least this long ago (30s, 10m, 2h, 1d).
        #[arg(long = "older-than", default_value = "5m")]
        older_than: Window,
        /// Leave signals stored longer ago than this.
        #[arg(long = "max-age", default_value = "1d")]
        max_age: Window,
        /// Also retry signals whose delivery failed or was partial.
        #[arg(long)]
        failed: bool,
        /// At most this many signals, oldest first.
        #[arg(long, default_value_t = opssignal_core::replay::DEFAULT_LIMIT)]
        limit: usize,
    },
    /// Print what each provider would be sent for a signal, as JSON,
    /// without sending or recording it. For checking message templates.
    Preview {
        #[command(flatten)]
        signal: SignalArgs,
        /// Show this provider's payload even if no route picks it.
        #[arg(long)]
        provider: Option<String>,
    },
}

#[derive(Args)]
struct SignalArgs {
    #[arg(long)]
    source: String,
    #[arg(long = "event-type")]
    event_type: String,
    #[arg(long, default_value = "info")]
    severity: String,
    #[arg(long)]
    title: String,
    #[arg(long)]
    message: Option<String>,
    #[arg(long)]
    environment: Option<String>,
    /// Extra fields for templates, as a JSON object.
    #[arg(long)]
    metadata: Option<String>,
}

/// Names the alert: by `--dedup-key`, or by the fields its key was
/// computed from when it was raised.
#[derive(Args)]
struct LifecycleArgs {
    #[arg(long = "dedup-key")]
    dedup_key: Option<String>,
    #[arg(long, default_value = "")]
    source: String,
    #[arg(long = "event-type", default_value = "")]
    event_type: String,
    #[arg(long, default_value = "")]
    title: String,
    #[arg(long)]
    environment: Option<String>,
    /// A note, such as why it was resolved.
    #[arg(long)]
    message: Option<String>,
}

impl LifecycleArgs {
    fn into_input(self, action: Action) -> SignalInput {
        SignalInput {
            source: self.source,
            event_type: self.event_type,
            title: self.title,
            environment: self.environment,
            message: self.message,
            dedup_key: self.dedup_key,
            action,
            ..Default::default()
        }
    }
}

impl SignalArgs {
    fn into_input(self) -> Result<SignalInput, String> {
        let severity = self.severity.parse::<Severity>()?;
        let metadata = match self.metadata {
            Some(raw) => match serde_json::from_str::<serde_json::Value>(&raw) {
                Ok(value @ serde_json::Value::Object(_)) => Some(value),
                Ok(_) => return Err("--metadata must be a JSON object".into()),
                Err(e) => return Err(format!("--metadata is not valid JSON: {e}")),
            },
            None => None,
        };
        Ok(SignalInput {
            source: self.source,
            event_type: self.event_type,
            severity,
            title: self.title,
            message: self.message,
            environment: self.environment,
            metadata,
            ..Default::default()
        })
    }
}

fn main() {
    let cli = Cli::parse();

    match cli.command {
        Commands::Preview { signal, provider } => {
            let input = signal.into_input().unwrap_or_else(|e| fail(&e));
            let config = load_config(cli.config.as_deref()).unwrap_or_else(|e| fail(&e));
            let signal = Signal::from_input(input);
            let previews = Pipeline::from_config(&config)
                .preview(&signal, provider.as_deref())
                .unwrap_or_else(|e| fail(&e));
            let out: Vec<serde_json::Value> = previews
                .into_iter()
                .map(|(provider, payload)| serde_json::json!({ "provider": provider, "payload": payload }))
                .collect();
            println!(
                "{}",
                serde_json::to_string_pretty(&out).unwrap_or_else(|e| fail(&e))
            );
        }
        Commands::Notify(signal) => {
            let input = signal.into_input().unwrap_or_else(|e| fail(&e));

            let client = build_client(cli.config.as_deref()).unwrap_or_else(|e| fail(&e));

            // Exit codes: 0 delivered or suppressed by a route's dedup or
            // rate_limit, 1 delivery failed or only partly delivered, 2
            // bad input or config.
            let result = client
                .notify_sync(input, NOTIFY_TIMEOUT)
                .unwrap_or_else(|e| fail(&e));
            let mut results = vec![result];
            // A grouped route held the signal; this process is the
            // group's only sender, so send it now and report that.
            results.extend(client.flush_groups(NOTIFY_TIMEOUT));
            std::process::exit(report(&results));
        }
        Commands::Acknowledge(alert) => {
            lifecycle(cli.config.as_deref(), alert.into_input(Action::Acknowledge))
        }
        Commands::Resolve(alert) => {
            lifecycle(cli.config.as_deref(), alert.into_input(Action::Resolve))
        }
        Commands::Replay {
            older_than,
            max_age,
            failed,
            limit,
        } => {
            let client = build_client(cli.config.as_deref()).unwrap_or_else(|e| fail(&e));
            let opts = ReplayOptions {
                older_than: older_than.0,
                max_age: max_age.0,
                include_failed: failed,
                limit,
            };
            let replay = client
                .replay(&opts, REPLAY_TIMEOUT)
                .unwrap_or_else(|e| fail(&e));
            let mut results: Vec<DeliveryResult> =
                replay.replayed.into_iter().map(|r| r.result).collect();
            let replayed = results.len();
            results.extend(client.flush_groups(NOTIFY_TIMEOUT));
            eprintln!("replayed {replayed} signal(s)");
            if replay.too_old > 0 {
                eprintln!(
                    "left {} unfinished signal(s) older than {max_age}",
                    replay.too_old
                );
            }
            std::process::exit(report(&results));
        }
        Commands::NotifyBatch { file } => {
            let inputs = read_batch(&file).unwrap_or_else(|e| fail(&e));
            let client = build_client(cli.config.as_deref()).unwrap_or_else(|e| fail(&e));
            let mut results = Vec::new();
            for input in inputs {
                results.push(
                    client
                        .notify_sync(input, NOTIFY_TIMEOUT)
                        .unwrap_or_else(|e| fail(&e)),
                );
            }
            let sent = results.len();
            let digests = client.flush_groups(NOTIFY_TIMEOUT);
            let held = results
                .iter()
                .filter(|r| r.status == DeliveryStatus::Grouped)
                .count();
            eprintln!(
                "sent {sent} signal(s); {held} held for {} group send(s)",
                digests.len()
            );
            results.extend(digests);
            std::process::exit(report(&results));
        }
    }
}

/// Sends an acknowledge or resolve and exits like `notify`. One with no
/// alert to act on is skipped (exit 0), and stderr says why.
fn lifecycle(config: Option<&str>, input: SignalInput) -> ! {
    let client = build_client(config).unwrap_or_else(|e| fail(&e));
    let mut result = client
        .notify_sync(input, NOTIFY_TIMEOUT)
        .unwrap_or_else(|e| fail(&e));
    for line in result.suppressed.drain(..) {
        eprintln!("skipped: {line}");
    }
    std::process::exit(report(&[result]));
}

/// Prints what went wrong in `results` and returns the exit code: 1 if
/// any delivery failed or was partial, else 0. A signal held for a
/// digest counts by the digest's outcome, which is among `results`.
fn report(results: &[DeliveryResult]) -> i32 {
    let mut code = 0;
    for result in results {
        for line in &result.suppressed {
            eprintln!("suppressed: {line}");
        }
        let what = match result.status {
            DeliveryStatus::Delivered | DeliveryStatus::Skipped | DeliveryStatus::Grouped => {
                continue
            }
            DeliveryStatus::Partial => "signal only partly delivered",
            _ => "signal not delivered",
        };
        eprintln!(
            "error: {what}: {}",
            result
                .error
                .clone()
                .unwrap_or_else(|| result.status.to_string())
        );
        for outcome in &result.deliveries {
            eprintln!("  {}: {}", outcome.provider, outcome.status);
        }
        code = 1;
    }
    // A group still sending when the wait ran out has no result here.
    code
}

/// Parses every line before anything is sent, so a typo on line 30
/// doesn't leave a batch half sent.
fn read_batch(file: &str) -> Result<Vec<SignalInput>, String> {
    let text = if file == "-" {
        std::io::read_to_string(std::io::stdin()).map_err(|e| format!("cannot read stdin: {e}"))?
    } else {
        std::fs::read_to_string(file).map_err(|e| format!("cannot read {file}: {e}"))?
    };
    let mut inputs = Vec::new();
    for (i, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let input: SignalInput = serde_json::from_str(line)
            .map_err(|e| format!("{file}:{}: not a valid signal: {e}", i + 1))?;
        opssignal_core::signal::validate(&input)
            .map_err(|e| format!("{file}:{}: not a valid signal: {e}", i + 1))?;
        inputs.push(input);
    }
    Ok(inputs)
}

/// Prints `error` and exits 2, for bad input or config.
fn fail(error: &dyn std::fmt::Display) -> ! {
    eprintln!("error: {error}");
    std::process::exit(2);
}

/// `--config` if given, else `$SIGNAL_CONFIG` or `./signal.yaml`.
fn config_sources(config: Option<&str>) -> Result<Option<Vec<ConfigSource>>, SignalError> {
    match config {
        Some(raw) => Ok(Some(ConfigSource::parse_list(raw)?)),
        None => ConfigSource::discover(),
    }
}

/// A one-shot command loads the config once; there is nothing to reload.
fn one_shot() -> Result<LoadOptions, SignalError> {
    Ok(LoadOptions {
        refresh: None,
        ..LoadOptions::from_env()?
    })
}

fn load_config(config: Option<&str>) -> Result<Config, SignalError> {
    match config_sources(config)? {
        Some(sources) => Config::load(&sources, &one_shot()?),
        None => Ok(Config::default()),
    }
}

/// A one-shot command doesn't replay on start: it exits as soon as its
/// own signal is sent, which would cut a background replay off and use
/// up the attempts of the signals it claimed. `opssignal replay` is the
/// CLI's way to replay.
fn build_client(config: Option<&str>) -> Result<SignalClient, SignalError> {
    let mut config = load_config(config)?;
    config.storage.replay.on_start = false;
    SignalClient::from_config(&config)
}
