//! Live loop: supervised per-source and per-feed tasks feed a central processing task.
//!
//! ```text
//! feed tasks   --poll--> InMemoryMarketData
//! source tasks --items-> bounded mpsc --> central task --> Pipeline::process_item
//!                                          ^ tick interval  --> housekeeping (executor tick, snapshot)
//!                                          ^ reconcile interval --> Pipeline::reconcile
//! ```
//!
//! Source and feed tasks run under [`spawn_supervised`]: an error or panic restarts the task with
//! exponential backoff and, after `alert_after_failures` consecutive failures, raises an alert.
//! The central task is a single sequential consumer, so orders from one item are fully handled
//! before the next item is looked at.

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{mpsc, watch};
use tokio::time::{interval, interval_at, Instant, MissedTickBehavior};

use at_core::{MarketFeed, RawItem, Severity, Source};

use crate::pipeline::Pipeline;
use crate::supervisor::{
    spawn_supervised, wait_shutdown, FailureSink, SupervisorConfig, TaskContext,
};

/// Floor for task poll intervals so a misconfigured zero interval cannot spin.
const MIN_POLL: Duration = Duration::from_millis(10);

impl Pipeline {
    /// Run until `shutdown` becomes true. Returns after every supervised task has stopped.
    ///
    /// Items still queued in the channel at shutdown are dropped (they were never journaled, so
    /// nothing was acted on); sources that dedupe by "returned before" will not re-emit them.
    pub async fn run(self: Arc<Self>, mut shutdown: watch::Receiver<bool>) -> anyhow::Result<()> {
        let sup_cfg = SupervisorConfig::from(&self.cfg);
        let sink: Arc<dyn FailureSink> = self.clone();
        let (tx, mut rx) = mpsc::channel::<RawItem>(self.cfg.channel_capacity);
        let mut handles = Vec::new();

        for feed in &self.feeds {
            let (feed, me) = (feed.clone(), self.clone());
            handles.push(spawn_supervised(
                format!("feed:{}", feed.id()),
                sup_cfg,
                shutdown.clone(),
                sink.clone(),
                move |ctx| feed_task(me.clone(), feed.clone(), ctx),
            ));
        }
        for source in &self.sources {
            let (source, me, tx) = (source.clone(), self.clone(), tx.clone());
            handles.push(spawn_supervised(
                format!("source:{}", source.id()),
                sup_cfg,
                shutdown.clone(),
                sink.clone(),
                move |ctx| source_task(me.clone(), source.clone(), tx.clone(), ctx),
            ));
        }

        self.refresh_kill_switch().await;
        self.raise(
            Severity::Info,
            "platform.lifecycle",
            format!(
                "pipeline started: {} source(s), {} feed(s)",
                self.sources.len(),
                self.feeds.len()
            ),
            vec![],
            None,
        )
        .await;

        let mut tick = interval(Duration::from_secs(self.cfg.tick_interval_secs));
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let reconcile_every = Duration::from_secs(self.cfg.reconcile_secs);
        let mut reconcile = interval_at(Instant::now() + reconcile_every, reconcile_every);
        reconcile.set_missed_tick_behavior(MissedTickBehavior::Delay);

        loop {
            tokio::select! {
                biased;
                _ = wait_shutdown(&mut shutdown) => break,
                // Housekeeping first: scheduled trades, snapshots and drawdown checks must not
                // wait behind a backlog of news items.
                _ = tick.tick() => {
                    self.housekeeping_cycle().await;
                }
                _ = reconcile.tick() => {
                    self.reconcile().await;
                }
                Some(item) = rx.recv() => {
                    self.set_backlog(rx.len());
                    self.process_item(item).await;
                    self.set_backlog(rx.len());
                }
            }
        }

        drop(rx);
        drop(tx);
        for h in handles {
            if let Err(e) = h.await {
                tracing::warn!(error = %e, "supervisor task ended abnormally");
            }
        }
        self.raise(
            Severity::Info,
            "platform.lifecycle",
            "pipeline stopped",
            vec![],
            None,
        )
        .await;
        Ok(())
    }
}

async fn feed_task(
    me: Arc<Pipeline>,
    feed: Arc<dyn MarketFeed>,
    ctx: TaskContext,
) -> anyhow::Result<()> {
    let mut iv = interval(feed.poll_interval().max(MIN_POLL));
    iv.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let limit = Duration::from_secs(me.cfg.stage_timeout_secs);
    loop {
        iv.tick().await;
        let n = tokio::time::timeout(limit, feed.poll(&me.market_data))
            .await
            .map_err(|_| anyhow::anyhow!("feed poll timed out after {}s", limit.as_secs()))??;
        ctx.report_success();
        me.metrics.add("at_feed_updates_total", &[], n as u64);
    }
}

async fn source_task(
    me: Arc<Pipeline>,
    source: Arc<dyn Source>,
    tx: mpsc::Sender<RawItem>,
    ctx: TaskContext,
) -> anyhow::Result<()> {
    let mut iv = interval(source.poll_interval().max(MIN_POLL));
    iv.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let limit = Duration::from_secs(me.cfg.stage_timeout_secs);
    loop {
        iv.tick().await;
        let items = tokio::time::timeout(limit, source.poll())
            .await
            .map_err(|_| anyhow::anyhow!("source poll timed out after {}s", limit.as_secs()))??;
        ctx.report_success();
        for item in items {
            if tx.send(item).await.is_err() {
                return Ok(()); // central task has shut down
            }
        }
    }
}
