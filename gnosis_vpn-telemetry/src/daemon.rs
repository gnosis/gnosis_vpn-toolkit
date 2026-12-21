//! The background process: scrape, parse, push, on a timer, until told to stop.

use std::collections::BTreeMap;
use std::time::SystemTime;

use chrono::Utc;
use tokio::signal::unix::{SignalKind, signal};
use tokio::time::{self, MissedTickBehavior};

use crate::error::Error;
use crate::otlp::{Context, Exporter, request};
use crate::prometheus;
use crate::scrape::scrape;
use crate::settings::{Settings, redacted};
use crate::state::{State, StateDir};

/// Takes the lock, publishes its state and forwards metrics until SIGTERM or SIGINT.
pub async fn run(dir: &StateDir, settings: &Settings) -> Result<(), Error> {
    let _lock = acquire(dir).await?;
    let exporter = Exporter::new(settings.endpoint.clone(), &settings.headers, settings.timeout)?;
    let mut resource: BTreeMap<String, String> = settings.labels.clone();
    resource.insert("service.name".into(), settings.service_name.clone());
    let ctx = Context {
        resource,
        start: SystemTime::now(),
    };

    let mut terminate = signal(SignalKind::terminate()).map_err(Error::Spawn)?;
    let mut interrupt = signal(SignalKind::interrupt()).map_err(Error::Spawn)?;
    // a closing terminal must not end a process that is meant to outlive it
    let mut hangup = signal(SignalKind::hangup()).map_err(Error::Spawn)?;
    tokio::spawn(async move { while hangup.recv().await.is_some() {} });

    dir.write_state(&State {
        pid: std::process::id(),
        started_at: Utc::now(),
        endpoint: redacted(&settings.endpoint),
        service_name: settings.service_name.clone(),
        interval_secs: settings.interval.as_secs().max(1),
    })?;
    tracing::info!(
        endpoint = %redacted(&settings.endpoint),
        interval = ?settings.interval,
        service = %settings.service_name,
        "forwarding telemetry"
    );

    let mut tick = time::interval(settings.interval);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    // logs a failure when it starts and the recovery, not every interval
    let mut failing = false;
    loop {
        tokio::select! {
            _ = terminate.recv() => break,
            _ = interrupt.recv() => break,
            _ = tick.tick() => {}
        }
        match forward(settings, &ctx, &exporter).await {
            Ok(families) => {
                if failing {
                    tracing::info!("forwarding works again");
                    failing = false;
                }
                tracing::debug!(families, "metrics forwarded");
            }
            Err(reason) => {
                if !failing {
                    tracing::warn!(%reason, "unable to forward metrics; retrying every interval");
                    failing = true;
                } else {
                    tracing::debug!(%reason, "still unable to forward metrics");
                }
            }
        }
    }
    tracing::info!("stopping");
    dir.clear_state();
    Ok(())
}

/// A starting process may overlap a status probe that holds the lock for an instant.
async fn acquire(dir: &StateDir) -> Result<crate::state::Lock, Error> {
    for _ in 0..20 {
        if let Some(lock) = dir.try_lock()? {
            return Ok(lock);
        }
        time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let pid = dir.read_state().map_or(0, |s| s.pid);
    Err(Error::AlreadyStarted { pid })
}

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
