//! Supervision of long-running tasks (one per source / feed): restart on error or panic with
//! exponential backoff, and report persistent failures.

use std::any::Any;
use std::future::Future;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::config::PlatformConfig;

/// Restart policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SupervisorConfig {
    /// Delay before the first restart.
    pub initial_backoff: Duration,
    /// Upper bound of the (doubling) delay.
    pub max_backoff: Duration,
    /// Consecutive failures at which alerts start.
    pub alert_after_failures: u32,
}

impl From<&PlatformConfig> for SupervisorConfig {
    fn from(c: &PlatformConfig) -> Self {
        SupervisorConfig {
            initial_backoff: Duration::from_secs(c.backoff_initial_secs),
            max_backoff: Duration::from_secs(c.backoff_max_secs),
            alert_after_failures: c.alert_after_failures,
        }
    }
}

/// Delay before restart number `consecutive_failures` (1-based): `initial * 2^(n-1)`, capped.
pub fn backoff_delay(cfg: &SupervisorConfig, consecutive_failures: u32) -> Duration {
    let exp = consecutive_failures.saturating_sub(1).min(32);
    let factor = 1u32.checked_shl(exp).unwrap_or(u32::MAX);
    cfg.initial_backoff
        .saturating_mul(factor)
        .min(cfg.max_backoff)
}

/// Receives supervisor events; implemented by the pipeline to emit metrics and alerts.
#[async_trait]
pub trait FailureSink: Send + Sync {
    /// A supervised task failed (error or panic) and will be restarted. `alert` is true once
    /// `consecutive` has reached the configured threshold.
    async fn task_failed(&self, task: &str, consecutive: u32, error: &str, alert: bool);
}

/// Handle given to the supervised task body.
#[derive(Clone, Debug)]
pub struct TaskContext {
    name: Arc<str>,
    failures: Arc<AtomicU32>,
}

impl TaskContext {
    /// Task name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Call after each successful unit of work: resets the consecutive-failure count and backoff.
    pub fn report_success(&self) {
        self.failures.store(0, Ordering::SeqCst);
    }
}

/// Extract a readable message from a panic payload.
pub(crate) fn panic_message(p: Box<dyn Any + Send>) -> String {
    if let Some(s) = p.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = p.downcast_ref::<String>() {
        s.clone()
    } else {
        "panic with non-string payload".to_string()
    }
}

/// Resolve when the shutdown flag is (or becomes) true, or the sender is gone.
pub(crate) async fn wait_shutdown(rx: &mut watch::Receiver<bool>) {
    loop {
        if *rx.borrow_and_update() {
            return;
        }
        if rx.changed().await.is_err() {
            return;
        }
    }
}

/// Run `make(ctx)` as its own tokio task and restart it whenever it returns an error or panics.
/// A task that returns `Ok(())` is finished and not restarted. Ends promptly on shutdown.
pub fn spawn_supervised<F, Fut>(
    name: impl Into<String>,
    cfg: SupervisorConfig,
    mut shutdown: watch::Receiver<bool>,
    sink: Arc<dyn FailureSink>,
    make: F,
) -> JoinHandle<()>
where
    F: Fn(TaskContext) -> Fut + Send + 'static,
    Fut: Future<Output = anyhow::Result<()>> + Send + 'static,
{
    let name: String = name.into();
    tokio::spawn(async move {
        let ctx = TaskContext {
            name: name.as_str().into(),
            failures: Arc::new(AtomicU32::new(0)),
        };
        loop {
            if *shutdown.borrow() {
                return;
            }
            let mut handle = tokio::spawn(make(ctx.clone()));
            let joined = tokio::select! {
                _ = wait_shutdown(&mut shutdown) => {
                    handle.abort();
                    return;
                }
                r = &mut handle => r,
            };
            let error = match joined {
                Ok(Ok(())) => {
                    tracing::info!(task = %name, "supervised task finished");
                    return;
                }
                Ok(Err(e)) => format!("{e:#}"),
                Err(join) if join.is_panic() => {
                    format!("panic: {}", panic_message(join.into_panic()))
                }
                Err(join) => format!("task cancelled: {join}"),
            };
            let consecutive = ctx
                .failures
                .fetch_add(1, Ordering::SeqCst)
                .saturating_add(1);
            tracing::warn!(task = %name, consecutive, error = %error, "supervised task failed; restarting");
            sink.task_failed(
                &name,
                consecutive,
                &error,
                consecutive >= cfg.alert_after_failures,
            )
            .await;
            let delay = backoff_delay(&cfg, consecutive);
            tokio::select! {
                _ = wait_shutdown(&mut shutdown) => return,
                _ = tokio::time::sleep(delay) => {}
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Recorder(Mutex<Vec<(String, u32, bool, String)>>);

    #[async_trait]
    impl FailureSink for Recorder {
        async fn task_failed(&self, task: &str, consecutive: u32, error: &str, alert: bool) {
            self.0
                .lock()
                .unwrap()
                .push((task.into(), consecutive, alert, error.into()));
        }
    }

    fn cfg(threshold: u32) -> SupervisorConfig {
        SupervisorConfig {
            initial_backoff: Duration::from_secs(1),
            max_backoff: Duration::from_secs(5 * 60),
            alert_after_failures: threshold,
        }
    }

    #[test]
    fn backoff_doubles_and_caps() {
        let c = cfg(5);
        let secs: Vec<u64> = (1..=11).map(|n| backoff_delay(&c, n).as_secs()).collect();
        assert_eq!(secs, [1, 2, 4, 8, 16, 32, 64, 128, 256, 300, 300]);
        assert_eq!(backoff_delay(&c, 10_000).as_secs(), 300);
        assert_eq!(backoff_delay(&c, 0).as_secs(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn restarts_errors_and_panics_then_alerts_at_threshold() {
        let (tx, rx) = watch::channel(false);
        let sink = Arc::new(Recorder::default());
        let attempts = Arc::new(AtomicU32::new(0));
        let a = attempts.clone();
        let h = spawn_supervised("src:x", cfg(3), rx, sink.clone(), move |_ctx| {
            let a = a.clone();
            async move {
                let n = a.fetch_add(1, Ordering::SeqCst);
                if n.is_multiple_of(2) {
                    anyhow::bail!("boom {n}");
                }
                panic!("kaboom {n}");
            }
        });
        tokio::time::sleep(Duration::from_secs(40)).await; // 1+2+4+8+16 s of backoff
        tx.send(true).unwrap();
        h.await.unwrap();

        let ev = sink.0.lock().unwrap().clone();
        assert!(ev.len() >= 5, "{ev:?}");
        assert_eq!(ev[0], ("src:x".into(), 1, false, "boom 0".into()));
        assert!(ev[1].3.contains("panic: kaboom 1"), "{ev:?}");
        assert!(
            !ev[1].2 && ev[2].2,
            "alerts start at the 3rd consecutive failure: {ev:?}"
        );
        assert_eq!(attempts.load(Ordering::SeqCst) as usize, ev.len());
    }

    #[tokio::test(start_paused = true)]
    async fn success_resets_the_failure_count() {
        let (tx, rx) = watch::channel(false);
        let sink = Arc::new(Recorder::default());
        let attempts = Arc::new(AtomicU32::new(0));
        let a = attempts.clone();
        let h = spawn_supervised("t", cfg(2), rx, sink.clone(), move |ctx| {
            let a = a.clone();
            async move {
                let n = a.fetch_add(1, Ordering::SeqCst);
                if n >= 1 {
                    ctx.report_success();
                }
                anyhow::bail!("fail {n}")
            }
        });
        tokio::time::sleep(Duration::from_secs(10)).await;
        tx.send(true).unwrap();
        h.await.unwrap();
        let ev = sink.0.lock().unwrap().clone();
        // Attempt 0 fails without success (count 1); every later attempt reports success first.
        assert_eq!(ev[0].1, 1);
        assert!(ev[1..].iter().all(|e| e.1 == 1 && !e.2), "{ev:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn clean_exit_is_not_restarted_and_shutdown_stops_a_running_task() {
        let (tx, rx) = watch::channel(false);
        let sink = Arc::new(Recorder::default());
        let runs = Arc::new(AtomicU32::new(0));
        let r = runs.clone();
        spawn_supervised("once", cfg(1), rx.clone(), sink.clone(), move |_| {
            let r = r.clone();
            async move {
                r.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        })
        .await
        .unwrap();
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        assert!(sink.0.lock().unwrap().is_empty());

        let h = spawn_supervised("forever", cfg(1), rx, sink, |_| async {
            std::future::pending::<()>().await;
            Ok(())
        });
        tokio::time::sleep(Duration::from_secs(1)).await;
        tx.send(true).unwrap();
        h.await.unwrap();
    }
}
