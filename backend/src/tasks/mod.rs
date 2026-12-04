use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use tokio::sync::{broadcast, Notify};
use tokio_util::sync::CancellationToken;

use crate::config::Config;
use crate::db::{Database, SyncTask};
use crate::indexer::{self, is_cancelled};

pub fn library_local_path(repos_dir: &std::path::Path, library_id: &str) -> PathBuf {
    repos_dir.join(library_id)
}
/// How often a running job refreshes `sync_tasks.heartbeat_at`.
const HEARTBEAT_INTERVAL_SECS: u64 = 30;
/// A running task without a heartbeat for this long is considered dead.
const RUNNING_TASK_TIMEOUT_SECS: i64 = 180;
/// Pending tasks may legitimately wait behind long jobs; reclaim only after this.
const PENDING_TASK_TIMEOUT_SECS: i64 = 3600;
/// Startup recovery cannot know the previous process uptime, so any leftover
/// `running` row is treated as orphaned almost immediately.
const STARTUP_RUNNING_GRACE_SECS: i64 = 1;

/// Limits concurrent library jobs. A permit-based implementation avoids the
/// lost-wakeup race in notify_waiters and guarantees every queued task is
/// eventually polled when a slot is released.
#[derive(Clone)]
struct DynamicLimiter {
    inner: Arc<LimiterInner>,
}

struct LimiterInner {
    state: Mutex<LimiterState>,
    available: Notify,
}

#[derive(Default)]
struct LimiterState {
    active: usize,
    max: usize,
    notified: bool,
}

impl DynamicLimiter {
    fn new(max: usize) -> Self {
        Self {
            inner: Arc::new(LimiterInner {
                state: Mutex::new(LimiterState {
                    active: 0,
                    max: max.clamp(1, 64),
                    notified: false,
                }),
                available: Notify::new(),
            }),
        }
    }

    fn set_max(&self, max: usize) {
        let max = max.clamp(1, 64);
        let mut state = self.inner.state.lock().unwrap();
        if state.max == max {
            return;
        }
        state.max = max;
        state.notified = true;
        drop(state);
        self.inner.available.notify_one();
    }

    fn max(&self) -> usize {
        self.inner.state.lock().unwrap().max
    }

    fn active(&self) -> usize {
        self.inner.state.lock().unwrap().active
    }

    async fn acquire(&self, cancel: &CancellationToken) -> bool {
        loop {
            let permit = {
                let mut state = self.inner.state.lock().unwrap();
                if state.active < state.max {
                    state.active += 1;
                    state.notified = false;
                    true
                } else {
                    state.notified = true;
                    false
                }
            };
            if permit {
                return true;
            }
            tokio::select! {
                _ = self.inner.available.notified() => {}
                _ = cancel.cancelled() => return false,
            }
        }
    }

    fn release(&self) {
        let mut state = self.inner.state.lock().unwrap();
        state.active = state.active.saturating_sub(1);
        let should_notify = state.notified;
        state.notified = false;
        drop(state);
        if should_notify {
            self.inner.available.notify_one();
        }
    }
}

/// Shared task runtime. All fields are cheap handles, so cloning the manager is
/// how background jobs get an owned handle without rebuilding the struct.
#[derive(Clone)]
pub struct TaskManager {
    limiter: Arc<DynamicLimiter>,
    notify: Arc<Notify>,
    tokens: Arc<Mutex<HashMap<String, String>>>,
    task_tokens: Arc<Mutex<HashMap<String, CancellationToken>>>,
    publisher: broadcast::Sender<SyncTask>,
    db: Arc<Database>,
    config: Arc<Config>,
}

impl TaskManager {
    pub fn new(db: Database, config: Config) -> Self {
        let (publisher, _) = broadcast::channel(256);
        db.set_task_events(publisher.clone());
        let max_jobs = db
            .get_sync_settings(&config)
            .map(|s| s.max_jobs)
            .unwrap_or(config.max_jobs);
        tracing::info!("Task manager: max concurrent library jobs = {max_jobs} (adds unlimited)");
        Self {
            db: Arc::new(db),
            limiter: Arc::new(DynamicLimiter::new(max_jobs)),
            notify: Arc::new(Notify::new()),
            tokens: Arc::new(Mutex::new(HashMap::new())),
            task_tokens: Arc::new(Mutex::new(HashMap::new())),
            publisher,
            config: Arc::new(config),
        }
    }
    pub fn subscribe(&self) -> broadcast::Receiver<SyncTask> {
        self.publisher.subscribe()
    }

    /// Apply admin-configured sync concurrency (takes effect for newly waiting jobs).
    pub fn apply_sync_settings(&self, max_jobs: usize) {
        tracing::info!("Updating max concurrent library jobs -> {max_jobs}");
        self.limiter.set_max(max_jobs);
    }

    pub fn max_jobs(&self) -> usize {
        self.limiter.max()
    }

    pub fn active_jobs(&self) -> usize {
        self.limiter.active()
    }

    fn register_cancel(&self, library_id: &str, task_id: &str) -> CancellationToken {
        let token = CancellationToken::new();
        let mut libraries = self.tokens.lock().unwrap();
        if let Some(prev_task) = libraries.insert(library_id.to_string(), task_id.to_string()) {
            self.task_tokens
                .lock()
                .unwrap()
                .remove(&prev_task)
                .unwrap_or(CancellationToken::new())
                .cancel();
        }
        self.task_tokens
            .lock()
            .unwrap()
            .insert(task_id.to_string(), token.clone());
        token
    }

    /// Cancel pending/running jobs for a library. Already-indexed components are kept.
    pub fn cancel_library(&self, library_id: &str) -> anyhow::Result<serde_json::Value> {
        {
            let task_id = self.tokens.lock().unwrap().remove(library_id);
            if let Some(token) = task_id.and_then(|id| self.task_tokens.lock().unwrap().remove(&id))
            {
                token.cancel();
            }
        }
        let marked = self.db.cancel_library_tasks(library_id)?;
        let count = self.db.count_library_components(library_id).unwrap_or(0);
        // Keep partial index visible as ready (or leave syncing→ready)
        let _ = self
            .db
            .update_library_status(library_id, "ready", Some(count));
        let _ = self.db.log(
            "info",
            &format!("Library job cancelled by user (kept {count} components)"),
            Some(library_id),
        );
        Ok(serde_json::json!({
            "cancelled": true,
            "tasks_marked": marked,
            "component_count": count,
        }))
    }
    /// Queue snapshot for the UI. Counts are derived from persisted task records.
    pub fn queue_status(&self) -> anyhow::Result<serde_json::Value> {
        let tasks = self.db.list_sync_tasks(None, None, 500)?;
        let count = |status: &str| tasks.iter().filter(|task| task.status == status).count();
        Ok(serde_json::json!({
            "max_jobs": self.limiter.max(),
            "active_jobs": self.active_jobs(),
            "queued": count("pending"),
            "running": count("running"),
            "completed": count("completed"),
            "failed": count("failed"),
            "cancelled": count("cancelled"),
        }))
    }

    /// Signal a live running job by task id. Returns true when a live token was
    /// cancelled; persisted rows are cancelled separately through the database.
    pub fn cancel_by_task_id(&self, task_id: &str) -> anyhow::Result<bool> {
        let token = self.task_tokens.lock().unwrap().remove(task_id);
        let cancelled = token.is_some();
        if let Some(token) = token {
            token.cancel();
        }
        // Keep the library index consistent so a later queue can be registered.
        let mut libraries = self.tokens.lock().unwrap();
        libraries.retain(|_, id| id != task_id);
        self.notify.notify_waiters();
        Ok(cancelled)
    }

    /// Cancel every live job and every recorded `pending` row. Returns the total
    /// number of jobs affected (live tokens plus rows flipped by the database).
    pub fn cancel_all(&self) -> anyhow::Result<usize> {
        let tokens: Vec<CancellationToken> = {
            let mut libraries = self.tokens.lock().unwrap();
            let mut task_tokens = self.task_tokens.lock().unwrap();
            libraries
                .drain()
                .filter_map(|(_, task_id)| task_tokens.remove(&task_id))
                .collect()
        };
        let live = tokens.len();
        for token in tokens {
            token.cancel();
        }
        let pending = self.db.cancel_pending_tasks(None)?;
        self.notify.notify_waiters();
        Ok(live + pending)
    }

    /// Recover interrupted jobs at startup: mark stale records failed so the
    /// UI never reports an impossible "no running task, all queued" state.
    pub fn recover_orphaned_tasks(&self) -> anyhow::Result<usize> {
        // Any task left running by a previous process is already dead.
        let detached = self.db.reap_stale_sync_tasks(
            STARTUP_RUNNING_GRACE_SECS,
            PENDING_TASK_TIMEOUT_SECS * 24 * 365,
        )?;
        let mut stale_libraries = Vec::new();
        for library_id in self.db.list_library_ids()? {
            if matches!(
                self.db.get_library(&library_id)?,
                Some(lib) if lib.status == "syncing" || lib.status == "pending"
            ) {
                let _ = self
                    .db
                    .mark_library_failed(&library_id, "同步被中断，请重新同步");
                stale_libraries.push(library_id);
            }
        }
        tracing::warn!(
            "Recovered {} stale tasks and {} stale libraries at startup",
            detached.len(),
            stale_libraries.len()
        );
        Ok(detached.len())
    }

    /// Periodic heartbeat/watchdog. Running jobs refresh their heartbeat; tasks
    /// missing one for `RUNNING_TASK_TIMEOUT_SECS` are failed so their slot is
    /// released and the queue can never stall silently.
    pub fn start_watchdog(self: Arc<Self>) {
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(HEARTBEAT_INTERVAL_SECS)).await;
                if let Err(e) = self
                    .db
                    .reap_stale_sync_tasks(RUNNING_TASK_TIMEOUT_SECS, PENDING_TASK_TIMEOUT_SECS)
                {
                    tracing::error!("Task watchdog failed: {e}");
                }
            }
        });
    }

    async fn run_job<F, Fut>(
        &self,
        task_id: String,
        library_id: String,
        cancel: CancellationToken,
        work: F,
    ) where
        F: FnOnce(CancellationToken) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = anyhow::Result<()>> + Send,
    {
        let limiter = self.limiter.clone();
        let db = self.db.clone();
        let task_tokens = self.task_tokens.clone();
        let tokens = self.tokens.clone();
        let notify = self.notify.clone();

        let _ = db.update_sync_task(
            &task_id,
            0,
            &format!("Waiting for sync slot (max {})...", limiter.max()),
            Some("pending"),
        );

        if cancel.is_cancelled() {
            let _ = db.update_sync_task(&task_id, 0, "Cancelled before start", Some("cancelled"));
            Self::cleanup_token(&tokens, &task_tokens, &library_id, &task_id, &cancel);
            notify.notify_waiters();
            return;
        }

        if !limiter.acquire(&cancel).await {
            let _ = db.update_sync_task(&task_id, 0, "Cancelled while queued", Some("cancelled"));
            let count = db.count_library_components(&library_id).unwrap_or(0);
            let _ = db.update_library_status(&library_id, "ready", Some(count));
            Self::cleanup_token(&tokens, &task_tokens, &library_id, &task_id, &cancel);
            notify.notify_waiters();
            return;
        }

        if cancel.is_cancelled() {
            limiter.release();
            let _ = db.update_sync_task(&task_id, 0, "Cancelled while queued", Some("cancelled"));
            let count = db.count_library_components(&library_id).unwrap_or(0);
            let _ = db.update_library_status(&library_id, "ready", Some(count));
            Self::cleanup_token(&tokens, &task_tokens, &library_id, &task_id, &cancel);
            notify.notify_waiters();
            return;
        }

        let _ = db.update_sync_task(&task_id, 1, "Queued job started...", Some("running"));
        let heartbeat_db = db.clone();
        let heartbeat_task = task_id.clone();
        let heartbeat_cancel = cancel.clone();
        let heartbeat = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = tokio::time::sleep(std::time::Duration::from_secs(HEARTBEAT_INTERVAL_SECS)) => {
                        if let Err(e) = heartbeat_db.heartbeat_sync_task(&heartbeat_task) {
                            tracing::warn!("Failed to write task heartbeat: {e}");
                        }
                    }
                    _ = heartbeat_cancel.cancelled() => break,
                }
            }
        });

        let result = work(cancel.clone()).await;
        heartbeat.abort();
        limiter.release();
        Self::cleanup_token(&tokens, &task_tokens, &library_id, &task_id, &cancel);
        notify.notify_waiters();

        match result {
            Ok(()) => {}
            Err(e) if is_cancelled(&e) || cancel.is_cancelled() => {
                let count = db.count_library_components(&library_id).unwrap_or(0);
                let msg = format!("已中断，保留已入库 {count} 个组件");
                let _ = db.update_sync_task_full(
                    &task_id,
                    100,
                    &msg,
                    Some("cancelled"),
                    None,
                    None,
                    Some(count),
                    None,
                );
                let _ = db.update_library_status(&library_id, "ready", Some(count));
                let _ = db.log("info", &msg, Some(&library_id));
            }
            Err(e) => {
                let msg = format!("Job failed: {e}");
                let _ = db.update_sync_task(&task_id, 0, &msg, Some("failed"));
                let _ = db.set_library_error(&library_id, &msg);
                let _ = db.log("error", &msg, Some(&library_id));
            }
        }
    }

    fn cleanup_token(
        libraries: &Mutex<HashMap<String, String>>,
        task_tokens: &Mutex<HashMap<String, CancellationToken>>,
        library_id: &str,
        task_id: &str,
        token: &CancellationToken,
    ) {
        let mut libraries = libraries.lock().unwrap();
        if libraries.get(library_id).is_some_and(|id| id == task_id) {
            libraries.remove(library_id);
        }
        let mut task_tokens = task_tokens.lock().unwrap();
        if task_tokens.get(task_id).is_some_and(|t| t == token) {
            task_tokens.remove(task_id);
        }
    }

    pub fn spawn_sync(&self, library_id: String, force_full: bool) -> anyhow::Result<String> {
        let library = self
            .db
            .get_library(&library_id)?
            .ok_or_else(|| anyhow::anyhow!("Library not found"))?;

        let task = self.db.create_sync_task(&library_id)?;
        let task_id = task.id.clone();
        let return_task_id = task_id.clone();
        let cancel = self.register_cancel(&library_id, &task_id);

        let db = self.db.clone();
        let config = self.config.clone();
        let lib_id = library_id.clone();
        let repo_url = library.repo_url.clone();
        let branch = library.branch.clone();
        let local_path = PathBuf::from(&library.local_path);
        let name = library.name.clone();
        let source_type = library.source_type.clone();
        let this = Arc::new(self.clone());

        tokio::spawn(async move {
            this.run_job(
                task_id.clone(),
                lib_id.clone(),
                cancel,
                move |cancel| async move {
                    indexer::sync_or_reindex(
                        &db,
                        config.as_ref(),
                        &task_id,
                        &lib_id,
                        &source_type,
                        &repo_url,
                        &branch,
                        &local_path,
                        &name,
                        force_full,
                        &cancel,
                    )
                    .await
                    .map(|_| ())
                },
            )
            .await;
        });

        Ok(return_task_id)
    }

    pub fn spawn_ingest(
        &self,
        library_id: String,
        relative_paths: Vec<String>,
        auto_name: bool,
    ) -> anyhow::Result<String> {
        let library = self
            .db
            .get_library(&library_id)?
            .ok_or_else(|| anyhow::anyhow!("Library not found"))?;

        let task = self.db.create_sync_task(&library_id)?;
        let task_id = task.id.clone();
        let return_task_id = task_id.clone();
        let cancel = self.register_cancel(&library_id, &task_id);

        let db = self.db.clone();
        let config = self.config.clone();
        let lib_id = library_id.clone();
        let local_path = PathBuf::from(&library.local_path);
        let name = library.name.clone();
        let this = Arc::new(self.clone());

        tokio::spawn(async move {
            this.run_job(
                task_id.clone(),
                lib_id.clone(),
                cancel,
                move |cancel| async move {
                    indexer::ingest_files(
                        &db,
                        Some(config.as_ref()),
                        &task_id,
                        &lib_id,
                        &local_path,
                        &name,
                        &relative_paths,
                        auto_name,
                        &cancel,
                    )
                    .await
                    .map(|_| ())
                },
            )
            .await;
        });

        Ok(return_task_id)
    }

    pub fn spawn_fetch(
        &self,
        library_id: String,
        prompt: String,
        auto_name: bool,
    ) -> anyhow::Result<String> {
        let library = self
            .db
            .get_library(&library_id)?
            .ok_or_else(|| anyhow::anyhow!("Library not found"))?;

        if prompt.trim().is_empty() {
            anyhow::bail!("prompt is required");
        }
        let whole_repo = crate::ai::detect_repo_intent(&prompt)
            .map(|(_, _, whole)| whole)
            .unwrap_or(false);
        if !whole_repo && !self.db.get_llm_settings(self.config.as_ref())?.enabled() {
            anyhow::bail!("AI fetch requires LLM API key (configure in admin settings)");
        }

        let task = self.db.create_sync_task(&library_id)?;
        let task_id = task.id.clone();
        let return_task_id = task_id.clone();
        let cancel = self.register_cancel(&library_id, &task_id);

        let db = self.db.clone();
        let config = self.config.clone();
        let lib_id = library_id.clone();
        let local_path = PathBuf::from(&library.local_path);
        let name = library.name.clone();
        let this = Arc::new(self.clone());

        tokio::spawn(async move {
            this.run_job(
                task_id.clone(),
                lib_id.clone(),
                cancel,
                move |cancel| async move {
                    indexer::fetch_and_ingest(
                        &db,
                        config.as_ref(),
                        &task_id,
                        &lib_id,
                        &local_path,
                        &name,
                        &prompt,
                        auto_name,
                        &cancel,
                    )
                    .await
                    .map(|_| ())
                },
            )
            .await;
        });

        Ok(return_task_id)
    }
}

#[cfg(test)]
mod tests {
    use super::DynamicLimiter;
    use std::time::Duration;
    use tokio_util::sync::CancellationToken;

    #[tokio::test]
    async fn limiter_hands_off_released_slot() {
        let limiter = DynamicLimiter::new(1);
        let cancel = CancellationToken::new();
        assert!(limiter.acquire(&cancel).await);

        let second = limiter.clone();
        let second_cancel = cancel.clone();
        let waiter = tokio::spawn(async move { second.acquire(&second_cancel).await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        limiter.release();

        let acquired = tokio::time::timeout(Duration::from_secs(2), waiter)
            .await
            .expect("queued task timed out")
            .expect("waiter task failed");
        assert!(acquired);
        assert_eq!(limiter.active(), 1);
    }

    #[tokio::test]
    async fn limiter_wait_is_cancellable() {
        let limiter = DynamicLimiter::new(1);
        let owner_cancel = CancellationToken::new();
        assert!(limiter.acquire(&owner_cancel).await);

        let waiting_cancel = CancellationToken::new();
        let waiting = waiting_cancel.clone();
        let task = tokio::spawn(async move { limiter.acquire(&waiting).await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        waiting_cancel.cancel();

        let acquired = tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("cancel wait timed out")
            .expect("waiter task failed");
        assert!(!acquired);
    }
}
