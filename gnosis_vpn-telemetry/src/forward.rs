//! The loop: scrape, parse, push, on a timer, until told to stop.

use std::collections::BTreeMap;
use std::time::SystemTime;

use tokio::signal::unix::{SignalKind, signal};
use tokio::time::{self, MissedTickBehavior};

use crate::error::Error;
use crate::otlp::{Context, Exporter, request};
use crate::prometheus;
use crate::scrape::{self, scrape};
use crate::settings::{Settings, redacted};

/// How the pushes are going, for logging only the changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Outcome {
    /// Nothing pushed yet.
    Unknown,
    Working,
    Failing,
}

/// The pieces a push is made of.
fn prepare(settings: &Settings) -> Result<(Context, Exporter), Error> {
    scrape::check_runnable(&settings.ctl_path).map_err(|source| Error::CtlUnavailable {
        ctl: settings.ctl_path.clone(),
        source,
    })?;
    let exporter = Exporter::new(settings.endpoint.clone(), &settings.headers, settings.timeout)?;
    let mut resource: BTreeMap<String, String> = settings.labels.clone();
    resource.insert("service.name".into(), settings.service_name.clone());
    let ctx = Context {
        resource,
        start: SystemTime::now(),
    };
    Ok((ctx, exporter))
}

/// One scrape and one push; the error says what failed: the scrape, or the collector's answer.
async fn forward(settings: &Settings, ctx: &Context, exporter: &Exporter) -> Result<usize, String> {
    let text = scrape(&settings.ctl_path, settings.socket_path.as_deref(), settings.timeout)
        .await
        .map_err(|e| e.to_string())?;
    let families = prometheus::parse(&text);
    if families.is_empty() {
        return Err("the control binary's output holds no metrics".into());
    }
    exporter
        .push(&request(ctx, &families, SystemTime::now()))
        .await
        .map_err(|e| e.to_string())?;
    Ok(families.len())
}

/// Forwards metrics every interval until SIGTERM or SIGINT.
pub async fn run(settings: &Settings) -> Result<(), Error> {
    let (ctx, exporter) = prepare(settings)?;
    let mut terminate = signal(SignalKind::terminate()).map_err(Error::SignalHandlers)?;
    let mut interrupt = signal(SignalKind::interrupt()).map_err(Error::SignalHandlers)?;
    tracing::info!(
        endpoint = %redacted(&settings.endpoint),
        interval = ?settings.interval,
        service = %settings.service_name,
        "forwarding telemetry"
    );

    let mut tick = time::interval(settings.interval);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    // logs when the outcome changes, not every interval
    let mut outcome = Outcome::Unknown;
    loop {
        tokio::select! {
            _ = terminate.recv() => break,
            _ = interrupt.recv() => break,
            _ = tick.tick() => {}
        }
        match forward(settings, &ctx, &exporter).await {
            Ok(families) => {
                match outcome {
                    Outcome::Working => tracing::debug!(families, "metrics forwarded"),
                    Outcome::Failing => tracing::info!(families, "forwarding works again"),
                    Outcome::Unknown => {
                        tracing::info!(families, "metrics forwarded; failures are logged, successes are not");
                    }
                }
                outcome = Outcome::Working;
            }
            Err(reason) => {
                if outcome == Outcome::Failing {
                    tracing::debug!(%reason, "still unable to forward metrics");
                } else {
                    tracing::warn!(%reason, "unable to forward metrics; retrying every interval");
                }
                outcome = Outcome::Failing;
            }
        }
    }
    tracing::info!("stopping");
    Ok(())
}
