use crate::{
    backend::LogBuffer,
    model::{
        QueueMoveDirection, VodBatchEnqueueResult, VodDownloadRequest, VodJobStatus, VodQueueItem,
        VodQueueSnapshot,
    },
    store::Store,
    support::platform::{PlatformId, detect_vod_platform},
    vod::{VodManager, validate_download_request},
};
use anyhow::{Context, Result, bail};
use chrono::{DateTime, SecondsFormat, Utc};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use std::{
    collections::HashSet,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::{Mutex, Notify},
    task::JoinHandle,
};
use uuid::Uuid;

pub const QUEUE_LIMIT: usize = 100;
pub const MAX_AUTO_RETRIES: u32 = 3;
const WORKER_IDLE: Duration = Duration::from_secs(5);
const STATUS_POLL: Duration = Duration::from_millis(500);

#[derive(Debug)]
struct ClaimedItem {
    id: String,
    request_json: String,
}

#[derive(Clone)]
pub struct VodQueueManager {
    store: Store,
    vod: Arc<VodManager>,
    logs: LogBuffer,
    lifecycle_lock: Arc<Mutex<()>>,
    active_id: Arc<Mutex<Option<String>>>,
    worker_started: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    stopping: Arc<AtomicBool>,
    worker_task: Arc<Mutex<Option<JoinHandle<()>>>>,
    wake: Arc<Notify>,
}

impl VodQueueManager {
    pub fn new(
        store: Store,
        vod: Arc<VodManager>,
        logs: LogBuffer,
        lifecycle_lock: Arc<Mutex<()>>,
    ) -> Result<Self> {
        Self::new_with_recovery(store, vod, logs, lifecycle_lock, true)
    }

    pub fn new_observer(
        store: Store,
        vod: Arc<VodManager>,
        logs: LogBuffer,
        lifecycle_lock: Arc<Mutex<()>>,
    ) -> Result<Self> {
        Self::new_with_recovery(store, vod, logs, lifecycle_lock, false)
    }

    fn new_with_recovery(
        store: Store,
        vod: Arc<VodManager>,
        logs: LogBuffer,
        lifecycle_lock: Arc<Mutex<()>>,
        recover_interrupted: bool,
    ) -> Result<Self> {
        let manager = Self {
            store,
            vod,
            logs,
            lifecycle_lock,
            active_id: Arc::new(Mutex::new(None)),
            worker_started: Arc::new(AtomicBool::new(false)),
            paused: Arc::new(AtomicBool::new(false)),
            stopping: Arc::new(AtomicBool::new(false)),
            worker_task: Arc::new(Mutex::new(None)),
            wake: Arc::new(Notify::new()),
        };
        if recover_interrupted {
            manager.mark_interrupted()?;
        }
        Ok(manager)
    }

    /// Start exactly one queue worker for this manager.
    pub fn spawn(self: Arc<Self>) -> bool {
        if self
            .worker_started
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return false;
        }
        let task_slot = self.worker_task.clone();
        let manager = self.clone();
        let handle = tokio::spawn(async move { manager.worker_loop().await });
        if let Ok(mut guard) = task_slot.try_lock() {
            *guard = Some(handle);
        }
        true
    }

    /// Stop claiming new work, then cancel only the active VOD owned by this queue.
    /// Persisted QUEUED items intentionally remain QUEUED for the next launch.
    pub async fn shutdown(&self) {
        self.stopping.store(true, Ordering::Release);
        self.wake.notify_waiters();
        let active = self.active_id.lock().await.clone();
        if let Some(id) = active
            && let Err(error) = self.cancel(&id).await
        {
            self.logs
                .push(format!(
                    "[VOD_QUEUE:WARN] shutdown cancel failed id={id}: {error:#}"
                ))
                .await;
        }
        if let Some(handle) = self.worker_task.lock().await.take() {
            let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
        }
    }

    fn conn(&self) -> Result<Connection> {
        let conn = Connection::open(self.store.path()).with_context(|| {
            format!(
                "failed to open queue database {}",
                self.store.path().display()
            )
        })?;
        conn.busy_timeout(Duration::from_secs(5))?;
        Ok(conn)
    }

    fn mark_interrupted(&self) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        self.conn()?.execute(
            "UPDATE vod_queue SET state='INTERRUPTED', message='서버 재시작으로 중단됨 · 재시도 가능', next_retry_at=NULL, finished_at=COALESCE(finished_at, ?1), updated_at=?1 WHERE state IN ('STARTING','RUNNING','CANCELLING')",
            params![now],
        )?;
        Ok(())
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Acquire)
    }

    pub async fn set_paused(&self, paused: bool) -> Result<VodQueueSnapshot> {
        let prev = self.paused.swap(paused, Ordering::AcqRel);
        if !paused {
            self.wake.notify_one();
        }
        if prev != paused {
            self.logs
                .push(if paused {
                    "[VOD_QUEUE] paused".to_string()
                } else {
                    "[VOD_QUEUE] resumed".to_string()
                })
                .await;
        }
        self.snapshot().await
    }

    pub async fn enqueue(&self, req: VodDownloadRequest) -> Result<VodQueueItem> {
        if self.stopping.load(Ordering::Acquire) {
            bail!("VOD queue is shutting down");
        }
        validate_download_request(&req)?;
        let platform = detect_vod_platform(&req.vod_url)?;
        let id = Uuid::new_v4().to_string();
        let now = Utc::now().to_rfc3339();
        let request_json = serde_json::to_string(&req)?;
        {
            let mut conn = self.conn()?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let pending: i64 = tx.query_row(
                "SELECT COUNT(*) FROM vod_queue WHERE state IN ('QUEUED','STARTING','RUNNING','CANCELLING')",
                [],
                |row| row.get(0),
            )?;
            if pending >= QUEUE_LIMIT as i64 {
                bail!("VOD 다운로드 큐는 실행/대기 작업을 최대 {QUEUE_LIMIT}건까지 보관합니다.");
            }
            let sort_order = next_sort_order(&tx)?;
            tx.execute(
                r#"INSERT INTO vod_queue(id,platform,request_json,vod_url,output_directory,state,attempts,message,created_at,updated_at,sort_order,auto_retries,next_retry_at)
                   VALUES(?1,?2,?3,?4,?5,'QUEUED',0,'대기 중',?6,?6,?7,0,NULL)"#,
                params![
                    id,
                    platform.as_str(),
                    request_json,
                    req.vod_url,
                    req.output_directory,
                    now,
                    sort_order
                ],
            )?;
            tx.commit()?;
        }
        self.logs
            .push(format!(
                "[VOD_QUEUE] queued id={id} platform={platform} url={}",
                req.vod_url
            ))
            .await;
        self.wake.notify_one();
        self.item(&id)?.context("queued item disappeared")
    }

    pub async fn enqueue_batch(
        &self,
        raw_urls: &[String],
        template: VodDownloadRequest,
    ) -> Result<VodBatchEnqueueResult> {
        if self.stopping.load(Ordering::Acquire) {
            bail!("VOD queue is shutting down");
        }
        if template.output_directory.trim().is_empty() {
            bail!("VOD 저장 폴더를 선택해 주세요.");
        }
        let (urls, skipped_duplicates) = parse_batch_vod_urls(raw_urls);
        if urls.is_empty() {
            bail!("등록할 VOD URL을 한 줄에 하나씩 입력해 주세요.");
        }

        let mut enqueued = 0usize;
        let mut failures = Vec::new();
        for url in urls {
            let platform = match detect_vod_platform(&url) {
                Ok(platform) => platform,
                Err(err) => {
                    failures.push((url, format!("{err:#}")));
                    continue;
                }
            };
            let mut req = template.clone();
            req.vod_url = url.clone();
            req.parts = if platform == PlatformId::Soop {
                Vec::new()
            } else {
                vec![1]
            };
            req.quality = normalize_batch_quality(platform, &template.quality);
            match self.enqueue(req).await {
                Ok(_) => enqueued += 1,
                Err(err) => failures.push((url, format!("{err:#}"))),
            }
        }
        let snapshot = self.snapshot().await?;
        Ok(VodBatchEnqueueResult {
            enqueued,
            skipped_duplicates,
            failures,
            snapshot,
        })
    }

    pub async fn snapshot(&self) -> Result<VodQueueSnapshot> {
        let active_id = self.active_id.lock().await.clone();
        let current = self.vod.status().await;
        let conn = self.conn()?;
        let mut items = Self::list_items_from_conn(&conn)?;
        let queued_count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM vod_queue WHERE state='QUEUED'",
            [],
            |row| row.get(0),
        )?;
        drop(conn);

        if let Some(active) = active_id.as_deref()
            && let Some(item) = items.iter_mut().find(|item| item.id == active)
        {
            apply_runtime_status(item, &current);
        }
        Ok(VodQueueSnapshot {
            active_id,
            queued_count: queued_count.max(0) as usize,
            paused: self.paused.load(Ordering::Acquire),
            items,
        })
    }

    pub async fn has_pending_or_active(&self) -> Result<bool> {
        if self.active_id.lock().await.is_some() {
            return Ok(true);
        }
        let count: i64 = self.conn()?.query_row(
            "SELECT COUNT(*) FROM vod_queue WHERE state IN ('QUEUED','STARTING','RUNNING','CANCELLING')",
            [],
            |row| row.get(0),
        )?;
        Ok(count > 0)
    }

    pub async fn cancel(&self, id: &str) -> Result<()> {
        if self.active_id.lock().await.as_deref() == Some(id) {
            let now = Utc::now().to_rfc3339();
            self.conn()?.execute(
                "UPDATE vod_queue SET state='CANCELLING', message='취소 요청 중…', updated_at=?2 WHERE id=?1",
                params![id, now],
            )?;
            let status = self.vod.cancel().await?;
            self.finish_item(id, &status)?;
            self.logs
                .push(format!("[VOD_QUEUE] cancelled id={id}"))
                .await;
            return Ok(());
        }
        let now = Utc::now().to_rfc3339();
        let changed = self.conn()?.execute(
            "UPDATE vod_queue SET state='CANCELLED', message='대기열에서 취소됨', next_retry_at=NULL, finished_at=?2, updated_at=?2 WHERE id=?1 AND state='QUEUED'",
            params![id, now],
        )?;
        if changed == 0 {
            bail!("취소할 수 있는 대기 작업이 아닙니다.");
        }
        self.logs
            .push(format!("[VOD_QUEUE] cancelled queued id={id}"))
            .await;
        Ok(())
    }

    pub async fn retry(&self, id: &str) -> Result<()> {
        if self.stopping.load(Ordering::Acquire) {
            bail!("VOD queue is shutting down");
        }
        let now = Utc::now().to_rfc3339();
        let changed = {
            let mut conn = self.conn()?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let immediate_backoff = tx.execute(
                "UPDATE vod_queue SET next_retry_at=NULL, auto_retries=0, message='즉시 재시도 대기 중', updated_at=?2 WHERE id=?1 AND state='QUEUED' AND next_retry_at IS NOT NULL",
                params![id, now],
            )?;
            let changed = if immediate_backoff > 0 {
                immediate_backoff
            } else {
                let sort_order = next_sort_order(&tx)?;
                tx.execute(
                    "UPDATE vod_queue SET state='QUEUED', sort_order=?3, auto_retries=0, next_retry_at=NULL, message='재시도 대기 중', output_file=NULL, started_at=NULL, finished_at=NULL, updated_at=?2 WHERE id=?1 AND state IN ('FAILED','CANCELLED','INTERRUPTED')",
                    params![id, now, sort_order],
                )?
            };
            tx.commit()?;
            changed
        };
        if changed == 0 {
            bail!("재시도할 수 있는 작업이 아닙니다.");
        }
        self.logs
            .push(format!("[VOD_QUEUE] retry queued id={id}"))
            .await;
        self.wake.notify_one();
        Ok(())
    }

    pub async fn reorder(&self, id: &str, direction: QueueMoveDirection) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        {
            let mut conn = self.conn()?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let mut ids: Vec<String> = {
                let mut stmt = tx.prepare(
                    "SELECT id FROM vod_queue WHERE state='QUEUED' ORDER BY sort_order ASC, created_at ASC, id ASC",
                )?;
                stmt.query_map([], |row| row.get(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            };
            let Some(pos) = ids.iter().position(|entry| entry == id) else {
                bail!("대기 중인 항목만 순서를 변경할 수 있습니다.");
            };
            match direction {
                QueueMoveDirection::Top if pos > 0 => {
                    let moved = ids.remove(pos);
                    ids.insert(0, moved);
                }
                QueueMoveDirection::Up if pos > 0 => {
                    ids.swap(pos - 1, pos);
                }
                QueueMoveDirection::Down if pos + 1 < ids.len() => {
                    ids.swap(pos, pos + 1);
                }
                _ => {}
            }
            for (idx, item_id) in ids.iter().enumerate() {
                let order = (idx + 1) as i64;
                if item_id == id {
                    tx.execute(
                        "UPDATE vod_queue SET sort_order=?1, updated_at=?2 WHERE id=?3",
                        params![order, now, item_id],
                    )?;
                } else {
                    tx.execute(
                        "UPDATE vod_queue SET sort_order=?1 WHERE id=?2",
                        params![order, item_id],
                    )?;
                }
            }
            tx.commit()?;
        }
        self.logs
            .push(format!("[VOD_QUEUE] reordered id={id} dir={direction:?}"))
            .await;
        self.wake.notify_one();
        Ok(())
    }

    pub async fn remove(&self, id: &str) -> Result<()> {
        if self.active_id.lock().await.as_deref() == Some(id) {
            bail!("실행 중인 큐 작업은 삭제할 수 없습니다.");
        }
        let changed = self.conn()?.execute(
            "DELETE FROM vod_queue WHERE id=?1 AND state NOT IN ('QUEUED','STARTING','RUNNING','CANCELLING')",
            params![id],
        )?;
        if changed == 0 {
            bail!("대기/실행 중인 작업은 먼저 취소하세요.");
        }
        self.logs.push(format!("[VOD_QUEUE] removed id={id}")).await;
        Ok(())
    }

    pub async fn clear_completed(&self) -> Result<usize> {
        let active = self.active_id.lock().await.clone();
        let changed = match active.as_deref() {
            Some(active_id) => self.conn()?.execute(
                "DELETE FROM vod_queue WHERE state IN ('COMPLETED','CANCELLED') AND id != ?1",
                params![active_id],
            )?,
            None => self.conn()?.execute(
                "DELETE FROM vod_queue WHERE state IN ('COMPLETED','CANCELLED')",
                [],
            )?,
        };
        if changed > 0 {
            self.logs
                .push(format!(
                    "[VOD_QUEUE] cleared completed/cancelled count={changed}"
                ))
                .await;
        }
        Ok(changed)
    }

    pub async fn retry_failed(&self) -> Result<usize> {
        if self.stopping.load(Ordering::Acquire) {
            bail!("VOD queue is shutting down");
        }
        let now = Utc::now().to_rfc3339();
        let changed = {
            let mut conn = self.conn()?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let ids: Vec<String> = {
                let mut stmt = tx.prepare(
                    "SELECT id FROM vod_queue WHERE state IN ('FAILED','INTERRUPTED') ORDER BY created_at ASC, id ASC",
                )?;
                stmt.query_map([], |row| row.get(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            };
            let mut updated = 0usize;
            for (order, item_id) in (next_sort_order(&tx)?..).zip(ids) {
                updated += tx.execute(
                    "UPDATE vod_queue SET state='QUEUED', sort_order=?3, auto_retries=0, next_retry_at=NULL, message='재시도 대기 중', output_file=NULL, started_at=NULL, finished_at=NULL, updated_at=?2 WHERE id=?1 AND state IN ('FAILED','INTERRUPTED')",
                    params![item_id, now, order],
                )?;
            }
            tx.commit()?;
            updated
        };
        if changed > 0 {
            self.logs
                .push(format!("[VOD_QUEUE] retried failed count={changed}"))
                .await;
            self.wake.notify_one();
        }
        Ok(changed)
    }

    async fn wait_for_work(&self, delay: Duration) {
        tokio::select! {
            _ = self.wake.notified() => {}
            _ = tokio::time::sleep(delay) => {}
        }
    }

    async fn worker_loop(self: Arc<Self>) {
        self.wait_for_work(Duration::from_secs(1)).await;
        loop {
            if self.stopping.load(Ordering::Acquire) {
                break;
            }
            if self.paused.load(Ordering::Acquire) {
                self.wait_for_work(WORKER_IDLE).await;
                continue;
            }
            if self.active_id.lock().await.is_some() || self.vod.status().await.running {
                self.wait_for_work(Duration::from_millis(750)).await;
                continue;
            }

            let lifecycle_guard = self.lifecycle_lock.lock().await;
            if self.stopping.load(Ordering::Acquire) {
                drop(lifecycle_guard);
                break;
            }
            if self.paused.load(Ordering::Acquire) {
                drop(lifecycle_guard);
                self.wait_for_work(WORKER_IDLE).await;
                continue;
            }
            if self.vod.status().await.running {
                drop(lifecycle_guard);
                self.wait_for_work(Duration::from_millis(750)).await;
                continue;
            }
            let claimed = match self.claim_next() {
                Ok(Some(item)) => item,
                Ok(None) => {
                    drop(lifecycle_guard);
                    self.wait_for_work(self.next_retry_wait()).await;
                    continue;
                }
                Err(err) => {
                    drop(lifecycle_guard);
                    self.logs
                        .push(format!("[VOD_QUEUE:WARN] claim failed: {err:#}"))
                        .await;
                    self.wait_for_work(Duration::from_secs(2)).await;
                    continue;
                }
            };
            *self.active_id.lock().await = Some(claimed.id.clone());
            let req: VodDownloadRequest = match serde_json::from_str(&claimed.request_json) {
                Ok(req) => req,
                Err(err) => {
                    let _ = self.fail_start(&claimed.id, &format!("저장된 요청 해석 실패: {err}"));
                    *self.active_id.lock().await = None;
                    drop(lifecycle_guard);
                    continue;
                }
            };
            let started = self.vod.download(req).await;
            drop(lifecycle_guard);
            let started = match started {
                Ok(status) => status,
                Err(err) => {
                    let err_msg = format!("VOD 시작 실패: {err:#}");
                    if !self.stopping.load(Ordering::Acquire)
                        && let Ok(Some((attempt, backoff))) =
                            self.try_schedule_auto_retry(&claimed.id, &err_msg, None)
                    {
                        self.logs
                            .push(format!(
                                "[VOD_QUEUE:WARN] start transient failure id={} auto_retry={attempt}/{MAX_AUTO_RETRIES} backoff={backoff}s err={err:#}",
                                claimed.id
                            ))
                            .await;
                    } else {
                        let _ = self.fail_start(&claimed.id, &err_msg);
                        self.logs
                            .push(format!(
                                "[VOD_QUEUE:ERR] start failed id={} err={err:#}",
                                claimed.id
                            ))
                            .await;
                    }
                    *self.active_id.lock().await = None;
                    continue;
                }
            };
            let Some(job_id) = started.job_id.clone() else {
                let _ = self.fail_start(&claimed.id, "VOD job id가 생성되지 않았습니다.");
                *self.active_id.lock().await = None;
                continue;
            };
            let _ = self.mark_running(&claimed.id);
            self.logs
                .push(format!(
                    "[VOD_QUEUE] started id={} job={job_id} platform={}",
                    claimed.id, started.platform
                ))
                .await;

            loop {
                tokio::time::sleep(STATUS_POLL).await;
                if let Some(status) = self.vod.terminal_status(&job_id).await {
                    self.complete_worker_item(&claimed.id, &status).await;
                    break;
                }
                let status = self.vod.status().await;
                if status.job_id.as_deref() != Some(job_id.as_str()) {
                    if !status.running {
                        let _ = self.fail_item(&claimed.id, "VOD 상태 추적이 끊겼습니다.");
                        break;
                    }
                    continue;
                }
                if !status.running {
                    self.complete_worker_item(&claimed.id, &status).await;
                    break;
                }
            }
            *self.active_id.lock().await = None;
        }
        self.worker_started.store(false, Ordering::Release);
    }

    async fn complete_worker_item(&self, id: &str, status: &VodJobStatus) {
        if status.state == "FAILED" && !self.stopping.load(Ordering::Acquire) {
            if has_published_output(Some(status)) && is_transient_vod_error(&status.message) {
                self.logs
                    .push(format!(
                        "[VOD_QUEUE:WARN] skipping auto-retry id={id}: partial output already published (published_parts={})",
                        status.published_parts
                    ))
                    .await;
            } else if let Ok(Some((attempt, backoff))) =
                self.try_schedule_auto_retry(id, &status.message, Some(status))
            {
                self.logs
                    .push(format!(
                        "[VOD_QUEUE:WARN] transient failure id={id} auto_retry={attempt}/{MAX_AUTO_RETRIES} backoff={backoff}s message={}",
                        status.message
                    ))
                    .await;
                return;
            }
        }
        let _ = self.finish_item(id, status);
        let level = if status.state == "COMPLETED" {
            "VOD_QUEUE"
        } else {
            "VOD_QUEUE:WARN"
        };
        self.logs
            .push(format!(
                "[{level}] finished id={id} state={} message={}",
                status.state, status.message
            ))
            .await;
    }

    fn claim_next(&self) -> Result<Option<ClaimedItem>> {
        let mut conn = self.conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now_cmp = utc_now_secs();
        let row = tx
            .query_row(
                "SELECT id,request_json FROM vod_queue WHERE state='QUEUED' AND (next_retry_at IS NULL OR next_retry_at <= ?1) ORDER BY sort_order ASC, created_at ASC, id ASC LIMIT 1",
                params![now_cmp],
                |row| {
                    Ok(ClaimedItem {
                        id: row.get(0)?,
                        request_json: row.get(1)?,
                    })
                },
            )
            .optional()?;
        let Some(row) = row else {
            tx.commit()?;
            return Ok(None);
        };
        let now = Utc::now().to_rfc3339();
        let changed = tx.execute(
            "UPDATE vod_queue SET state='STARTING', attempts=attempts+1, next_retry_at=NULL, message='작업 시작 중…', started_at=?2, finished_at=NULL, updated_at=?2 WHERE id=?1 AND state='QUEUED' AND (next_retry_at IS NULL OR next_retry_at <= ?3)",
            params![row.id, now, now_cmp],
        )?;
        tx.commit()?;
        Ok((changed == 1).then_some(row))
    }

    fn next_retry_wait(&self) -> Duration {
        let Ok(conn) = self.conn() else {
            return WORKER_IDLE;
        };
        let next_ts: Option<String> = conn
            .query_row(
                "SELECT MIN(next_retry_at) FROM vod_queue WHERE state='QUEUED' AND next_retry_at IS NOT NULL",
                [],
                |row| row.get(0),
            )
            .optional()
            .ok()
            .flatten();
        let Some(secs) = seconds_until_retry(next_ts.as_deref()) else {
            return WORKER_IDLE;
        };
        if secs == 0 {
            Duration::from_millis(200)
        } else {
            Duration::from_secs(secs).min(WORKER_IDLE)
        }
    }

    fn try_schedule_auto_retry(
        &self,
        id: &str,
        reason: &str,
        status: Option<&VodJobStatus>,
    ) -> Result<Option<(u32, u64)>> {
        if has_published_output(status) || !is_transient_vod_error(reason) {
            return Ok(None);
        }
        let mut conn = self.conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current: Option<(String, i64)> = tx
            .query_row(
                "SELECT state, auto_retries FROM vod_queue WHERE id=?1",
                params![id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((state, retries)) = current else {
            tx.commit()?;
            return Ok(None);
        };
        let current_retries = retries.max(0) as u32;
        if !matches!(state.as_str(), "STARTING" | "RUNNING") || current_retries >= MAX_AUTO_RETRIES
        {
            tx.commit()?;
            return Ok(None);
        }
        let next_auto = current_retries + 1;
        let backoff = auto_retry_backoff_secs(next_auto);
        let retry_at = utc_after_secs(backoff);
        let now = Utc::now().to_rfc3339();
        let short_reason = truncate_chars(reason.trim(), 140);
        let message = format!(
            "일시적 오류로 자동 재시도 대기 ({next_auto}/{MAX_AUTO_RETRIES} · {backoff}초 후): {short_reason}"
        );
        let changed = if let Some(status) = status {
            let (title, streamer) = status
                .analysis
                .as_ref()
                .map(|a| (a.title.as_str(), a.streamer.as_str()))
                .unwrap_or(("", ""));
            tx.execute(
                "UPDATE vod_queue SET platform=?2, state='QUEUED', auto_retries=?3, next_retry_at=?4, message=?5, title=CASE WHEN ?6='' THEN title ELSE ?6 END, streamer=CASE WHEN ?7='' THEN streamer ELSE ?7 END, started_at=NULL, finished_at=NULL, updated_at=?8 WHERE id=?1 AND state IN ('STARTING','RUNNING')",
                params![
                    id,
                    status.platform.as_str(),
                    next_auto as i64,
                    retry_at,
                    message,
                    title,
                    streamer,
                    now
                ],
            )?
        } else {
            tx.execute(
                "UPDATE vod_queue SET state='QUEUED', auto_retries=?2, next_retry_at=?3, message=?4, started_at=NULL, finished_at=NULL, updated_at=?5 WHERE id=?1 AND state IN ('STARTING','RUNNING')",
                params![id, next_auto as i64, retry_at, message, now],
            )?
        };
        tx.commit()?;
        Ok((changed == 1).then_some((next_auto, backoff)))
    }

    fn mark_running(&self, id: &str) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        self.conn()?.execute(
            "UPDATE vod_queue SET state='RUNNING', message='다운로드 진행 중', updated_at=?2 WHERE id=?1",
            params![id, now],
        )?;
        Ok(())
    }

    fn fail_start(&self, id: &str, message: &str) -> Result<()> {
        let epoch = self.vod.download_event_epoch();
        self.fail_item(id, message)?;
        if let Some(item) = self.item(id)? {
            self.vod.report_start_failure(&item, epoch);
        }
        Ok(())
    }

    fn fail_item(&self, id: &str, message: &str) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        self.conn()?.execute(
            "UPDATE vod_queue SET state='FAILED', message=?2, next_retry_at=NULL, finished_at=?3, updated_at=?3 WHERE id=?1",
            params![id, message, now],
        )?;
        Ok(())
    }

    fn finish_item(&self, id: &str, status: &VodJobStatus) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        let (title, streamer) = status
            .analysis
            .as_ref()
            .map(|a| (a.title.as_str(), a.streamer.as_str()))
            .unwrap_or(("", ""));
        self.conn()?.execute(
            "UPDATE vod_queue SET platform=?2, state=?3, message=?4, title=CASE WHEN ?5='' THEN title ELSE ?5 END, streamer=CASE WHEN ?6='' THEN streamer ELSE ?6 END, output_file=COALESCE(?7,output_file), next_retry_at=NULL, finished_at=?8, updated_at=?8 WHERE id=?1",
            params![
                id,
                status.platform.as_str(),
                status.state,
                status.message,
                title,
                streamer,
                status.output_file,
                now
            ],
        )?;
        Ok(())
    }

    fn list_items_from_conn(conn: &Connection) -> Result<Vec<VodQueueItem>> {
        let mut stmt = conn.prepare(
            r#"SELECT platform,id,vod_url,output_directory,state,attempts,message,title,streamer,output_file,created_at,started_at,finished_at,updated_at,sort_order,auto_retries,next_retry_at
               FROM vod_queue ORDER BY
                 CASE state WHEN 'RUNNING' THEN 0 WHEN 'STARTING' THEN 0 WHEN 'CANCELLING' THEN 0 WHEN 'QUEUED' THEN 1 ELSE 2 END ASC,
                 CASE WHEN state='QUEUED' THEN sort_order ELSE 0 END ASC,
                 CASE WHEN state='QUEUED' THEN created_at ELSE '' END ASC,
                 CASE WHEN state='QUEUED' THEN id ELSE '' END ASC,
                 COALESCE(finished_at, updated_at, created_at) DESC
               LIMIT ?1"#,
        )?;
        stmt.query_map(params![QUEUE_LIMIT as i64], queue_item_from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    fn item(&self, id: &str) -> Result<Option<VodQueueItem>> {
        let conn = self.conn()?;
        conn.query_row(
            r#"SELECT platform,id,vod_url,output_directory,state,attempts,message,title,streamer,output_file,created_at,started_at,finished_at,updated_at,sort_order,auto_retries,next_retry_at
               FROM vod_queue WHERE id=?1"#,
            params![id],
            queue_item_from_row,
        )
        .optional()
        .map_err(Into::into)
    }
}

fn next_sort_order(tx: &Transaction<'_>) -> Result<i64> {
    let next: i64 = tx.query_row(
        "SELECT COALESCE(MAX(sort_order), 0) + 1 FROM vod_queue WHERE state='QUEUED'",
        [],
        |row| row.get(0),
    )?;
    Ok(next)
}

fn utc_now_secs() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn utc_after_secs(secs: u64) -> String {
    (Utc::now() + chrono::Duration::seconds(secs as i64)).to_rfc3339_opts(SecondsFormat::Secs, true)
}

pub fn auto_retry_backoff_secs(attempt: u32) -> u64 {
    15u64
        .saturating_mul(1u64 << attempt.saturating_sub(1).min(4))
        .min(300)
}

pub fn seconds_until_retry(next_retry_at: Option<&str>) -> Option<u64> {
    let dt = DateTime::parse_from_rfc3339(next_retry_at?.trim()).ok()?;
    let diff = (dt.with_timezone(&Utc) - Utc::now()).num_seconds();
    Some(diff.max(0) as u64)
}

fn contains_token(haystack: &str, token: &str) -> bool {
    let bytes = haystack.as_bytes();
    let token_len = token.len();
    let mut start = 0usize;
    while let Some(offset) = haystack[start..].find(token) {
        let idx = start + offset;
        let end = idx + token_len;
        let left_ok = idx == 0 || !bytes[idx - 1].is_ascii_alphanumeric();
        let right_ok = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if left_ok && right_ok {
            return true;
        }
        start = idx + 1;
    }
    false
}

fn has_published_output(status: Option<&VodJobStatus>) -> bool {
    status.is_some_and(|s| {
        s.published_parts > 0
            || s.output_file
                .as_deref()
                .is_some_and(|path| !path.trim().is_empty())
    })
}

fn truncate_chars(value: &str, max_chars: usize) -> String {
    let mut chars = value.chars();
    let truncated: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{truncated}…")
    } else {
        truncated
    }
}

pub fn is_transient_vod_error(message: &str) -> bool {
    let lower = message.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    const PERMANENT_SUBSTRINGS: &[&str] = &[
        "unauthorized",
        "forbidden",
        "login",
        "cookie",
        "password",
        "private",
        "subscriber",
        "adult",
        "not found",
        "deleted",
        "invalid url",
        "unsupported",
        "no space left",
        "disk full",
        "insufficient space",
        "permission denied",
        "access denied",
        "executable not found",
        "cancel",
        "비밀번호",
        "로그인",
        "인증",
        "쿠키",
        "비공개",
        "성인",
        "구독",
        "존재하지",
        "찾을 수 없",
        "삭제된",
        "지원하지 않",
        "올바르지 않",
        "저장 공간이 부족",
        "디스크 공간",
        "권한",
        "실행 파일",
        "취소",
    ];
    if PERMANENT_SUBSTRINGS.iter().any(|p| lower.contains(p))
        || ["401", "403", "404", "410"]
            .iter()
            .any(|code| contains_token(&lower, code))
    {
        return false;
    }
    const TRANSIENT_SUBSTRINGS: &[&str] = &[
        "timed out",
        "timeout",
        "connection reset",
        "connection refused",
        "connection closed",
        "connection aborted",
        "broken pipe",
        "unexpected eof",
        "incomplete message",
        "dns error",
        "failed to lookup",
        "temporary failure",
        "temporarily unavailable",
        "service unavailable",
        "bad gateway",
        "gateway timeout",
        "too many requests",
        "rate limit",
        "try again",
        "network unreachable",
        "host unreachable",
        "tls handshake",
        "시간 초과",
        "연결이 끊",
        "연결 실패",
        "일시적",
        "네트워크 오류",
        "서버 오류",
    ];
    TRANSIENT_SUBSTRINGS.iter().any(|t| lower.contains(t))
        || [
            "429", "500", "502", "503", "504", "520", "522", "524", "eof",
        ]
        .iter()
        .any(|code| contains_token(&lower, code))
}

fn stored_platform(value: String) -> PlatformId {
    value.parse().unwrap_or_default()
}

fn queue_item_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<VodQueueItem> {
    Ok(VodQueueItem {
        platform: stored_platform(row.get(0)?),
        id: row.get(1)?,
        vod_url: row.get(2)?,
        output_directory: row.get(3)?,
        state: row.get(4)?,
        attempts: row.get::<_, i64>(5)?.max(0) as u32,
        message: row.get(6)?,
        title: row.get(7)?,
        streamer: row.get(8)?,
        current_part: 0,
        part_count: 0,
        percent: 0.0,
        output_file: row.get(9)?,
        created_at: row.get(10)?,
        started_at: row.get(11)?,
        finished_at: row.get(12)?,
        updated_at: row.get(13)?,
        sort_order: row.get(14)?,
        auto_retries: row.get::<_, i64>(15)?.max(0) as u32,
        next_retry_at: row.get(16)?,
    })
}

fn apply_runtime_status(item: &mut VodQueueItem, status: &VodJobStatus) {
    item.platform = status.platform;
    item.state = if status.running {
        "RUNNING".into()
    } else {
        status.state.clone()
    };
    item.message = status.message.clone();
    item.current_part = status.current_part;
    item.part_count = status.part_count;
    item.percent = status.percent;
    if let Some(file) = &status.output_file {
        item.output_file = Some(file.clone());
    }
    if let Some(analysis) = &status.analysis {
        item.title = analysis.title.clone();
        item.streamer = analysis.streamer.clone();
    }
}

pub fn parse_batch_vod_urls(raw_lines: &[String]) -> (Vec<String>, usize) {
    let mut seen = HashSet::new();
    let mut urls = Vec::new();
    let mut skipped_duplicates = 0usize;
    for block in raw_lines {
        for raw_line in block.lines() {
            let trimmed = raw_line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            if seen.insert(trimmed.to_string()) {
                urls.push(trimmed.to_string());
            } else {
                skipped_duplicates += 1;
            }
        }
    }
    (urls, skipped_duplicates)
}

pub fn normalize_batch_quality(platform: PlatformId, quality: &str) -> String {
    let trimmed = quality.trim();
    if trimmed.is_empty() {
        return "best".into();
    }
    if platform == PlatformId::Kick && trimmed != "best" && trimmed != "worst" {
        return "best".into();
    }
    trimmed.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn request(out: &str) -> VodDownloadRequest {
        VodDownloadRequest {
            vod_url: "https://vod.sooplive.com/player/123456789".into(),
            output_directory: out.into(),
            parts: vec![],
            quality: "best".into(),
            merge: true,
            cookie_mode: "SOOP_LOGIN".into(),
            cookie_file: String::new(),
            browser_name: "firefox".into(),
            yt_dlp_path: String::new(),
            ffmpeg_path: String::new(),
            max_retries: 5,
        }
    }

    fn queue() -> (tempfile::TempDir, VodQueueManager) {
        let dir = tempdir().unwrap();
        let backend = dir.path().join("app").join("backend");
        std::fs::create_dir_all(&backend).unwrap();
        let store = Store::open(dir.path().join("app").join("data").join("soop.db")).unwrap();
        let logs = LogBuffer::new();
        let vod = Arc::new(VodManager::new(backend, logs.clone()));
        let queue = VodQueueManager::new(store, vod, logs, Arc::new(Mutex::new(()))).unwrap();
        (dir, queue)
    }

    #[tokio::test]
    async fn settings_change_excludes_queue_failure_published_after_terminal_commit() {
        let (_dir, queue) = queue();
        let mut receiver = queue.vod.subscribe_download_events();
        let item = queue.enqueue(request("out")).await.unwrap();
        queue.claim_next().unwrap().unwrap();
        // fail_start stamps before exposing FAILED; pause between commit and send.
        let epoch = queue.vod.download_event_epoch();
        queue
            .fail_item(&item.id, "failure before enabling")
            .unwrap();
        queue.vod.notification_settings_changed().await;
        let failed = queue.item(&item.id).unwrap().unwrap();
        queue.vod.report_start_failure(&failed, epoch);
        assert!(receiver.try_recv().is_err());
        queue.retry(&item.id).await.unwrap();
        queue.claim_next().unwrap().unwrap();
        queue
            .fail_start(&item.id, "new failure after enabling")
            .unwrap();
        assert!(receiver.try_recv().unwrap().job_id.ends_with(":2"));
    }

    #[tokio::test]
    async fn failed_queue_start_emits_one_event_and_retry_has_a_new_attempt() {
        let (_dir, queue) = queue();
        let mut receiver = queue.vod.subscribe_download_events();
        let item = queue.enqueue(request("out")).await.unwrap();
        queue.claim_next().unwrap().unwrap();
        queue
            .fail_start(&item.id, "private failure detail")
            .unwrap();
        let first = receiver.try_recv().unwrap();
        assert!(!first.completed);
        assert!(first.job_id.ends_with(":1"));
        assert!(receiver.try_recv().is_err());
        queue.retry(&item.id).await.unwrap();
        queue.claim_next().unwrap().unwrap();
        queue
            .fail_start(&item.id, "private failure detail")
            .unwrap();
        let second = receiver.try_recv().unwrap();
        assert!(second.job_id.ends_with(":2"));
        assert_ne!(first.job_id, second.job_id);
        assert!(receiver.try_recv().is_err());
    }

    #[tokio::test]
    async fn queued_item_can_be_cancelled_retried_and_removed() {
        let (_dir, queue) = queue();
        let item = queue.enqueue(request("C:\\SOOP_VOD")).await.unwrap();
        assert_eq!(item.platform, PlatformId::Soop);
        assert_eq!(queue.snapshot().await.unwrap().queued_count, 1);
        queue.cancel(&item.id).await.unwrap();
        assert_eq!(queue.item(&item.id).unwrap().unwrap().state, "CANCELLED");
        queue.retry(&item.id).await.unwrap();
        assert_eq!(queue.item(&item.id).unwrap().unwrap().state, "QUEUED");
        assert!(queue.retry(&item.id).await.is_err());
        queue.cancel(&item.id).await.unwrap();
        queue.remove(&item.id).await.unwrap();
        assert!(queue.item(&item.id).unwrap().is_none());
    }

    #[tokio::test]
    async fn restart_marks_active_rows_interrupted() {
        let (_dir, queue) = queue();
        let item = queue.enqueue(request("C:\\SOOP_VOD")).await.unwrap();
        queue
            .conn()
            .unwrap()
            .execute(
                "UPDATE vod_queue SET state='RUNNING' WHERE id=?1",
                params![item.id],
            )
            .unwrap();
        queue.mark_interrupted().unwrap();
        assert_eq!(queue.item(&item.id).unwrap().unwrap().state, "INTERRUPTED");
        queue.retry(&item.id).await.unwrap();
    }

    #[tokio::test]
    async fn queue_limit_keeps_pending_rows_visible_and_rejects_overflow() {
        let (_dir, queue) = queue();
        let request_json = serde_json::to_string(&request("C:\\SOOP_VOD")).unwrap();
        let conn = queue.conn().unwrap();
        for i in 0..QUEUE_LIMIT {
            let id = format!("queued-{i:03}");
            let now = format!("2026-09-09T00:{:02}:00Z", i % 60);
            conn.execute(
                r#"INSERT INTO vod_queue(id,platform,request_json,vod_url,output_directory,state,attempts,message,created_at,updated_at)
                   VALUES(?1,'SOOP',?2,'https://vod.sooplive.com/player/123456789','C:\SOOP_VOD','QUEUED',0,'대기 중',?3,?3)"#,
                params![id, request_json, now],
            )
            .unwrap();
        }
        drop(conn);
        assert_eq!(queue.snapshot().await.unwrap().queued_count, QUEUE_LIMIT);
        assert!(queue.enqueue(request("C:\\SOOP_VOD")).await.is_err());
    }

    #[test]
    fn runtime_status_merges_progress_without_losing_identity() {
        let mut item = VodQueueItem {
            platform: PlatformId::Soop,
            id: "q1".into(),
            vod_url: "url".into(),
            output_directory: "out".into(),
            state: "RUNNING".into(),
            attempts: 1,
            message: String::new(),
            title: String::new(),
            streamer: String::new(),
            current_part: 0,
            part_count: 0,
            percent: 0.0,
            output_file: None,
            created_at: String::new(),
            started_at: None,
            finished_at: None,
            updated_at: String::new(),
            sort_order: 0,
            auto_retries: 0,
            next_retry_at: None,
        };
        let status = VodJobStatus {
            running: true,
            current_part: 2,
            part_count: 3,
            percent: 66.5,
            ..Default::default()
        };
        apply_runtime_status(&mut item, &status);
        assert_eq!(item.id, "q1");
        assert_eq!(item.current_part, 2);
        assert_eq!(item.part_count, 3);
        assert_eq!(item.percent, 66.5);
    }

    #[tokio::test]
    async fn clear_completed_and_retry_failed_preserve_other_states() {
        let (_dir, queue) = queue();
        let completed = queue.enqueue(request("out")).await.unwrap();
        let cancelled = queue.enqueue(request("out")).await.unwrap();
        let failed = queue.enqueue(request("out")).await.unwrap();
        let interrupted = queue.enqueue(request("out")).await.unwrap();
        let queued = queue.enqueue(request("out")).await.unwrap();

        {
            let conn = queue.conn().unwrap();
            conn.execute(
                "UPDATE vod_queue SET state='COMPLETED' WHERE id=?1",
                params![completed.id],
            )
            .unwrap();
            conn.execute(
                "UPDATE vod_queue SET state='CANCELLED' WHERE id=?1",
                params![cancelled.id],
            )
            .unwrap();
            conn.execute(
                "UPDATE vod_queue SET state='FAILED' WHERE id=?1",
                params![failed.id],
            )
            .unwrap();
            conn.execute(
                "UPDATE vod_queue SET state='INTERRUPTED' WHERE id=?1",
                params![interrupted.id],
            )
            .unwrap();
        }

        let removed = queue.clear_completed().await.unwrap();
        assert_eq!(removed, 2);
        assert!(queue.item(&completed.id).unwrap().is_none());
        assert!(queue.item(&cancelled.id).unwrap().is_none());
        assert_eq!(queue.item(&failed.id).unwrap().unwrap().state, "FAILED");
        assert_eq!(
            queue.item(&interrupted.id).unwrap().unwrap().state,
            "INTERRUPTED"
        );
        assert_eq!(queue.item(&queued.id).unwrap().unwrap().state, "QUEUED");

        let retried = queue.retry_failed().await.unwrap();
        assert_eq!(retried, 2);
        assert_eq!(queue.item(&failed.id).unwrap().unwrap().state, "QUEUED");
        assert_eq!(
            queue.item(&interrupted.id).unwrap().unwrap().state,
            "QUEUED"
        );
        assert_eq!(queue.snapshot().await.unwrap().queued_count, 3);
        assert_eq!(queue.retry_failed().await.unwrap(), 0);
        assert_eq!(queue.clear_completed().await.unwrap(), 0);
    }

    #[tokio::test]
    async fn batch_enqueue_deduplicates_normalizes_platforms_and_isolates_invalid_urls() {
        let (_dir, queue) = queue();
        let kick_uuid = "123e4567-e89b-12d3-a456-426614174000";
        let input = vec![
            "# comment line".to_string(),
            "  https://vod.sooplive.com/player/100001  ".to_string(),
            "https://chzzk.naver.com/video/200002\nhttps://kick.com/tester/videos/123e4567-e89b-12d3-a456-426614174000".to_string(),
            "https://vod.sooplive.com/player/100001".to_string(),
            "https://invalid.example.com/watch/1".to_string(),
        ];
        let mut template = request("out");
        template.quality = "best[height<=1080]".into();

        let result = queue.enqueue_batch(&input, template).await.unwrap();
        assert_eq!(result.enqueued, 3);
        assert_eq!(result.skipped_duplicates, 1);
        assert_eq!(result.failures.len(), 1);
        assert_eq!(result.failures[0].0, "https://invalid.example.com/watch/1");
        assert_eq!(result.snapshot.queued_count, 3);

        let platforms: Vec<PlatformId> = result
            .snapshot
            .items
            .iter()
            .map(|item| item.platform)
            .collect();
        assert!(platforms.contains(&PlatformId::Soop));
        assert!(platforms.contains(&PlatformId::Chzzk));
        assert!(platforms.contains(&PlatformId::Kick));
        assert_eq!(
            normalize_batch_quality(PlatformId::Kick, "best[height<=1080]"),
            "best"
        );
        assert_eq!(
            normalize_batch_quality(PlatformId::Soop, "best[height<=1080]"),
            "best[height<=1080]"
        );
        assert!(
            result
                .snapshot
                .items
                .iter()
                .any(|item| item.vod_url.ends_with(kick_uuid))
        );
    }

    #[tokio::test]
    async fn reorder_pause_and_transient_auto_retry_backoff_work_end_to_end() {
        let (_dir, queue) = queue();
        let a = queue.enqueue(request("out")).await.unwrap();
        let b = queue.enqueue(request("out")).await.unwrap();
        let c = queue.enqueue(request("out")).await.unwrap();

        // Initial FIFO order matches execution order: a, b, c.
        let ids = |snap: &VodQueueSnapshot| -> Vec<String> {
            snap.items.iter().map(|i| i.id.clone()).collect()
        };
        assert_eq!(
            ids(&queue.snapshot().await.unwrap()),
            vec![a.id.clone(), b.id.clone(), c.id.clone()]
        );

        // Move c to top -> c, a, b.
        queue.reorder(&c.id, QueueMoveDirection::Top).await.unwrap();
        assert_eq!(
            ids(&queue.snapshot().await.unwrap()),
            vec![c.id.clone(), a.id.clone(), b.id.clone()]
        );

        // Move b up -> c, b, a.
        queue.reorder(&b.id, QueueMoveDirection::Up).await.unwrap();
        assert_eq!(
            ids(&queue.snapshot().await.unwrap()),
            vec![c.id.clone(), b.id.clone(), a.id.clone()]
        );

        // Move c down -> b, c, a.
        queue
            .reorder(&c.id, QueueMoveDirection::Down)
            .await
            .unwrap();
        assert_eq!(
            ids(&queue.snapshot().await.unwrap()),
            vec![b.id.clone(), c.id.clone(), a.id.clone()]
        );

        // Pause / resume toggles snapshot state cleanly.
        assert!(!queue.is_paused());
        let paused_snap = queue.set_paused(true).await.unwrap();
        assert!(paused_snap.paused);
        assert!(queue.is_paused());
        let resumed_snap = queue.set_paused(false).await.unwrap();
        assert!(!resumed_snap.paused);

        // Claim respects reordered sort_order: b is claimed first.
        let claimed = queue.claim_next().unwrap().unwrap();
        assert_eq!(claimed.id, b.id);
        // Reordering non-QUEUED item is rejected.
        assert!(queue.reorder(&b.id, QueueMoveDirection::Top).await.is_err());

        // Transient error classifier rejects permanent errors & ID substrings, accepts transient network errors.
        assert!(is_transient_vod_error(
            "HTTP Error 503: Service Unavailable"
        ));
        assert!(is_transient_vod_error(
            "yt-dlp failed: Connection timed out"
        ));
        assert!(is_transient_vod_error("네트워크 오류가 발생했습니다"));
        assert!(!is_transient_vod_error("HTTP Error 403: Forbidden"));
        assert!(!is_transient_vod_error(
            "로그인 쿠키가 필요합니다 (HTTP 500)"
        ));
        assert!(!is_transient_vod_error(
            "https://vod.sooplive.com/player/1500399 failed"
        ));
        assert_eq!(auto_retry_backoff_secs(1), 15);
        assert_eq!(auto_retry_backoff_secs(2), 30);
        assert_eq!(auto_retry_backoff_secs(3), 60);

        // Scheduling auto-retry returns b to QUEUED with future next_retry_at so claim_next skips b and picks c.
        let sched = queue
            .try_schedule_auto_retry(&b.id, "Connection reset by peer", None)
            .unwrap();
        assert_eq!(sched, Some((1, 15)));
        let b_row = queue.item(&b.id).unwrap().unwrap();
        assert_eq!(b_row.state, "QUEUED");
        assert_eq!(b_row.auto_retries, 1);
        assert!(b_row.next_retry_at.is_some());

        let next_claimed = queue.claim_next().unwrap().unwrap();
        assert_eq!(next_claimed.id, c.id);

        // Manual retry on backoff-waiting QUEUED item clears next_retry_at immediately.
        queue.retry(&b.id).await.unwrap();
        let b_ready = queue.item(&b.id).unwrap().unwrap();
        assert!(b_ready.next_retry_at.is_none());
        assert_eq!(b_ready.auto_retries, 0);
        // Now b is immediately claimable before a (preserved sort_order).
        let claimed_b_again = queue.claim_next().unwrap().unwrap();
        assert_eq!(claimed_b_again.id, b.id);

        // Cancelled/CANCELLING items are never resurrected by try_schedule_auto_retry.
        queue
            .conn()
            .unwrap()
            .execute(
                "UPDATE vod_queue SET state='CANCELLING' WHERE id=?1",
                params![b.id],
            )
            .unwrap();
        assert_eq!(
            queue
                .try_schedule_auto_retry(&b.id, "HTTP 503 Service Unavailable", None)
                .unwrap(),
            None
        );

        // Exhausting MAX_AUTO_RETRIES prevents further auto-rescheduling.
        queue
            .conn()
            .unwrap()
            .execute(
                "UPDATE vod_queue SET state='RUNNING', auto_retries=?2 WHERE id=?1",
                params![c.id, MAX_AUTO_RETRIES as i64],
            )
            .unwrap();
        assert_eq!(
            queue
                .try_schedule_auto_retry(&c.id, "Connection timed out", None)
                .unwrap(),
            None
        );

        // Multipart jobs that already published completed parts are not auto-replayed to avoid duplicate downloads.
        queue
            .conn()
            .unwrap()
            .execute(
                "UPDATE vod_queue SET state='RUNNING', auto_retries=0 WHERE id=?1",
                params![c.id],
            )
            .unwrap();
        let partial_status = VodJobStatus {
            platform: PlatformId::Soop,
            state: "FAILED".into(),
            current_part: 2,
            part_count: 3,
            published_parts: 1,
            message: "HTTP Error 503: Service Unavailable".into(),
            ..Default::default()
        };
        assert_eq!(
            queue
                .try_schedule_auto_retry(&c.id, &partial_status.message, Some(&partial_status))
                .unwrap(),
            None
        );
    }
}
