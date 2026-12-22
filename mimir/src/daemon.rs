//! The Mimir daemon: wires the engine, runs the trigger worker and the
//! calendar scheduler, and serves the loopback API + Hindsight webhook
//! receiver.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use mimir_agency::outbox::MAX_OUTBOX_PER_TICK;
use mimir_agency::{
    AgencyEngine, Clock, Deliverer, Ledger, Notifier, RetentionPolicy, RuleSet, SystemClock,
    SystemNotifier, Trigger, TriggerPayload, due_email_triggers, due_event_triggers,
    due_reminder_triggers, due_timer_triggers,
};
use mimir_memory::{HindsightMemory, Memory};
use tokio::sync::{mpsc, watch};
use tracing::{info, warn};

use mimir_core::Config;

use crate::context_provider::SystemContextProvider;
use crate::delivery::SystemDeliverer;
use crate::harness_runner::HarnessRunner;
use crate::server::{AppState, router, warn_if_unsecured_webhook};

/// Run the daemon until shutdown is requested (HTTP `/shutdown`, Ctrl-C, or
/// SIGTERM).
pub async fn run_daemon(config: Config) -> anyhow::Result<()> {
    let data_dir = config.data_dir();
    std::fs::create_dir_all(&data_dir)
        .with_context(|| format!("creating data dir {}", data_dir.display()))?;

    let memory: Arc<dyn Memory> = Arc::new(
        HindsightMemory::new(config.hindsight_config())
            .context("building the Hindsight memory client")?,
    );
    let ledger = Ledger::open(&config.ledger_path())
        .await
        .with_context(|| format!("opening ledger {}", config.ledger_path().display()))?;
    let rules = RuleSet::from_dir(&config.rules_dir())
        .with_context(|| format!("loading rules from {}", config.rules_dir().display()))?;
    info!(
        rules = rules.len(),
        rules_dir = %config.rules_dir().display(),
        "rules loaded"
    );
    if rules.is_empty() {
        warn!(
            rules_dir = %config.rules_dir().display(),
            "no rules loaded; run `mimir init` for an example rule or add .toml files"
        );
    }

    let agent = Arc::new(
        HarnessRunner::from_config(&config, memory.clone(), ledger.clone())
            .map_err(|e| anyhow::anyhow!("building the agent runner: {e}"))?,
    );
    let context_provider = Arc::new(
        SystemContextProvider::new()
            .map_err(|e| anyhow::anyhow!("building the context provider: {e}"))?,
    );
    let notifier: Arc<dyn Notifier> = match config.daemon.notifications {
        mimir_core::config::NotificationMode::System => Arc::new(SystemNotifier),
        mimir_core::config::NotificationMode::Log => Arc::new(mimir_agency::LogNotifier),
    };
    let deliverer: Arc<dyn Deliverer> = Arc::new(SystemDeliverer::new(
        notifier,
        Arc::new(config.clone()),
        memory.clone(),
        ledger.clone(),
    ));
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let engine = Arc::new(
        AgencyEngine::new(
            memory.clone(),
            ledger,
            rules,
            agent,
            deliverer,
            clock.clone(),
        )
        .with_autonomous_side_effects(config.actions.allow_autonomous_side_effects)
        .with_autonomous_outcomes(config.actions.autonomous_outcomes.iter().cloned())
        .with_context_provider(context_provider),
    );

    let (trigger_tx, mut trigger_rx) = mpsc::unbounded_channel::<Trigger>();
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    // Recover any triggers that were inserted but never processed before the
    // last shutdown.
    match engine.ledger().pending_triggers().await {
        Ok(pending) => {
            for trigger in pending {
                info!(trigger_id = %trigger.id, dedupe_key = %trigger.dedupe_key, "recovering pending trigger");
                let _ = trigger_tx.send(trigger);
            }
        }
        Err(e) => warn!(error = %e, "failed to load pending triggers"),
    }

    let worker_concurrency = config.daemon.worker_concurrency.max(1);
    let engine_for_worker = Arc::clone(&engine);
    let worker_handle = tokio::spawn(async move {
        let permits = Arc::new(tokio::sync::Semaphore::new(worker_concurrency));
        let mut tasks = tokio::task::JoinSet::new();
        while let Some(trigger) = trigger_rx.recv().await {
            let Ok(permit) = Arc::clone(&permits).acquire_owned().await else {
                break;
            };
            let engine = Arc::clone(&engine_for_worker);
            tasks.spawn(async move {
                let _permit = permit;
                if let Err(e) = engine.process_trigger(&trigger).await {
                    warn!(error = %e, trigger_id = %trigger.id, "trigger processing failed");
                }
            });
            while let Some(joined) = tasks.try_join_next() {
                if let Err(e) = joined {
                    warn!(error = %e, "trigger worker task failed");
                }
            }
        }
        tasks.abort_all();
    });

    let scheduler_handle = tokio::spawn(run_scheduler(
        Arc::clone(&engine),
        Arc::new(config.clone()),
        trigger_tx.clone(),
        shutdown_rx.clone(),
        clock,
    ));

    // Reload rules on SIGHUP (Unix), mirroring the `POST /reload` route.
    #[cfg(unix)]
    {
        let engine = Arc::clone(&engine);
        let rules_dir = config.rules_dir();
        tokio::spawn(async move {
            use tokio::signal::unix::{SignalKind, signal};
            let mut hup = match signal(SignalKind::hangup()) {
                Ok(hup) => hup,
                Err(e) => {
                    warn!(error = %e, "could not install the SIGHUP handler");
                    return;
                }
            };
            while hup.recv().await.is_some() {
                match RuleSet::from_dir(&rules_dir) {
                    Ok(rules) => {
                        let count = rules.len();
                        engine.replace_rules(rules);
                        info!(rules = count, "rules reloaded on SIGHUP");
                    }
                    Err(e) => warn!(error = %e, "rule reload failed"),
                }
            }
        });
    }

    let state = Arc::new(AppState {
        engine: Arc::clone(&engine),
        config: Arc::new(config.clone()),
        memory,
        trigger_tx,
        shutdown_tx,
    });
    warn_if_unsecured_webhook(&config);

    let listener = tokio::net::TcpListener::bind(&config.daemon.listen)
        .await
        .with_context(|| format!("binding {}", config.daemon.listen))?;
    let local_addr = listener.local_addr().ok();
    let pid = std::process::id();
    let pid_path = config.pid_path();
    std::fs::write(&pid_path, pid.to_string())
        .with_context(|| format!("writing pid file {}", pid_path.display()))?;
    info!(
        pid,
        addr = %local_addr.map(|a| a.to_string()).unwrap_or_else(|| config.daemon.listen.clone()),
        bank = %config.memory.bank,
        "Mimir daemon listening"
    );

    let app = router(state);
    let serve_result = axum::serve(listener, app)
        .with_graceful_shutdown(wait_for_shutdown(shutdown_rx))
        .await;

    scheduler_handle.abort();
    worker_handle.abort();
    let _ = std::fs::remove_file(&pid_path);
    serve_result.context("serving the daemon API")?;
    info!("Mimir daemon stopped");
    Ok(())
}

async fn wait_for_shutdown(mut rx: watch::Receiver<bool>) {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate()).ok();
        let mut int = signal(SignalKind::interrupt()).ok();
        tokio::select! {
            _ = rx.changed() => {}
            _ = tokio::signal::ctrl_c() => {}
            _ = async {
                match term.as_mut() {
                    Some(s) => { s.recv().await; }
                    None => std::future::pending::<()>().await,
                }
            } => {}
            _ = async {
                match int.as_mut() {
                    Some(s) => { s.recv().await; }
                    None => std::future::pending::<()>().await,
                }
            } => {}
        }
    }
    #[cfg(not(unix))]
    {
        tokio::select! {
            _ = rx.changed() => {}
            _ = tokio::signal::ctrl_c() => {}
        }
    }
}

async fn run_scheduler(
    engine: Arc<AgencyEngine>,
    config: Arc<Config>,
    trigger_tx: mpsc::UnboundedSender<Trigger>,
    mut shutdown_rx: watch::Receiver<bool>,
    clock: Arc<dyn Clock>,
) {
    let lookahead =
        Duration::from_secs(u64::from(config.daemon.calendar_lookahead_hours.max(1)) * 3600);
    let interval = Duration::from_secs(config.daemon.scheduler_interval_secs.max(1));
    const PRUNE_EVERY: Duration = Duration::from_secs(3600);
    let mut last_prune: Option<tokio::time::Instant> = None;
    let mail_root = config.email.resolved_mail_root();
    let mail_auto_sync = mail_root.is_some() && config.email.sync_interval_secs > 0;
    let mail_sync_interval = Duration::from_secs(config.email.sync_interval_secs.max(1));
    let mail_trigger_window_hours = config.email.trigger_window_hours;
    let mut last_mail_sync: Option<tokio::time::Instant> = None;
    loop {
        let now = clock.now();
        if last_prune.is_none_or(|at| at.elapsed() >= PRUNE_EVERY) {
            match engine.ledger().prune(now, RetentionPolicy::default()).await {
                Ok(pruned)
                    if pruned.triggers
                        + pruned.webhook_events
                        + pruned.decisions
                        + pruned.reminders
                        + pruned.outbox
                        > 0 =>
                {
                    info!(
                        triggers = pruned.triggers,
                        webhook_events = pruned.webhook_events,
                        decisions = pruned.decisions,
                        reminders = pruned.reminders,
                        outbox = pruned.outbox,
                        "pruned old ledger history"
                    );
                }
                Ok(_) => {}
                Err(e) => warn!(error = %e, "ledger prune failed"),
            }
            last_prune = Some(tokio::time::Instant::now());
        }
        if let Some(root) = &mail_root
            && mail_auto_sync
            && last_mail_sync.is_none_or(|at| at.elapsed() >= mail_sync_interval)
        {
            match crate::mail_source::sync_mail_store(root, engine.ledger(), now).await {
                Ok(report) if report.new + report.updated > 0 => info!(
                    new = report.new,
                    updated = report.updated,
                    files = report.files,
                    errors = report.errors,
                    "email sync indexed mail"
                ),
                Ok(_) => {}
                Err(e) => warn!(error = %e, "email sync failed"),
            }
            last_mail_sync = Some(tokio::time::Instant::now());
        }
        match due_event_triggers(engine.ledger(), now, lookahead).await {
            Ok(triggers) => {
                for trigger in triggers {
                    let event_id = match &trigger.payload {
                        mimir_agency::TriggerPayload::EventUpcoming(p) => Some(p.event_id.clone()),
                        _ => None,
                    };
                    match engine.submit_trigger(&trigger).await {
                        Ok(inserted) => {
                            if let Some(event_id) = event_id {
                                if let Err(e) =
                                    engine.ledger().mark_event_triggered(&event_id, now).await
                                {
                                    warn!(error = %e, "failed to mark event triggered");
                                }
                            }
                            if inserted {
                                info!(dedupe_key = %trigger.dedupe_key, "scheduler emitted trigger");
                                let _ = trigger_tx.send(trigger);
                            }
                        }
                        Err(e) => warn!(error = %e, "failed to submit scheduled trigger"),
                    }
                }
            }
            Err(e) => warn!(error = %e, "scheduler tick failed"),
        }
        // Timer rules and reminder triggers are evaluated against the current
        // rule set, so a reload picks up new or edited rules on the next tick.
        let rules = engine.rules_snapshot();
        let timer_triggers = due_timer_triggers(&rules, now, clock.local_offset_secs());
        for trigger in timer_triggers {
            match engine.submit_trigger(&trigger).await {
                Ok(true) => {
                    info!(dedupe_key = %trigger.dedupe_key, "scheduler emitted timer trigger");
                    let _ = trigger_tx.send(trigger);
                }
                Ok(false) => {}
                Err(e) => warn!(error = %e, "failed to submit timer trigger"),
            }
        }
        match due_reminder_triggers(engine.ledger(), &rules, now).await {
            Ok(triggers) => {
                for trigger in triggers {
                    let (reminder_id, due_at) = match &trigger.payload {
                        TriggerPayload::ReminderDue(payload) => {
                            (payload.reminder_id.clone(), payload.due_at)
                        }
                        _ => continue,
                    };
                    match engine.submit_trigger(&trigger).await {
                        Ok(inserted) => {
                            if let Err(e) = engine
                                .ledger()
                                .mark_reminder_fired(&reminder_id, due_at, now)
                                .await
                            {
                                warn!(error = %e, reminder_id = %reminder_id, "failed to mark reminder fired");
                            }
                            if inserted {
                                info!(dedupe_key = %trigger.dedupe_key, "scheduler emitted reminder trigger");
                                let _ = trigger_tx.send(trigger);
                            }
                        }
                        Err(e) => warn!(error = %e, "failed to submit reminder trigger"),
                    }
                }
            }
            Err(e) => warn!(error = %e, "failed to load due reminders"),
        }
        match due_email_triggers(engine.ledger(), &rules, now, mail_trigger_window_hours).await {
            Ok(due) => {
                for id in due.stale_ids {
                    if let Err(e) = engine.ledger().mark_email_notified(&id, now).await {
                        warn!(error = %e, email_id = %id, "failed to mark old email suppressed");
                    }
                }
                for trigger in due.triggers {
                    let email_id = match &trigger.payload {
                        TriggerPayload::EmailReceived(payload) => Some(payload.email_id.clone()),
                        _ => None,
                    };
                    match engine.submit_trigger(&trigger).await {
                        Ok(inserted) => {
                            if let Some(email_id) = &email_id
                                && let Err(e) =
                                    engine.ledger().mark_email_notified(email_id, now).await
                            {
                                warn!(error = %e, email_id = %email_id, "failed to mark email notified");
                            }
                            if inserted {
                                info!(dedupe_key = %trigger.dedupe_key, "scheduler emitted email trigger");
                                let _ = trigger_tx.send(trigger);
                            }
                        }
                        Err(e) => warn!(error = %e, "failed to submit email trigger"),
                    }
                }
            }
            Err(e) => warn!(error = %e, "failed to load pending emails"),
        }
        match engine.retry_due_outbox(now, MAX_OUTBOX_PER_TICK).await {
            Ok(report) if report.attempted > 0 => info!(
                attempted = report.attempted,
                delivered = report.delivered,
                failed = report.failed,
                "outbox retry pass"
            ),
            Ok(_) => {}
            Err(e) => warn!(error = %e, "outbox retry pass failed"),
        }
        tokio::select! {
            _ = shutdown_rx.changed() => break,
            _ = tokio::time::sleep(interval) => {}
        }
    }
}
