//! The task manager and scheduler (docs/development-plan.md §3.4, §4.5).
//!
//! Tasks live in memory (for the UI) and in the database (to survive a restart). Every change
//! goes: mutate under the state lock → write the task's current row → publish `Changed`. Queued
//! tasks start in priority, then list order while fewer than `max_concurrent` run. A running task
//! is an engine future; pausing, removing or quitting cancels it and the outcome decides the
//! status it lands in. A torrent that finished downloading keeps running while it seeds, without
//! taking a slot; pausing it ends seeding.

use std::{
    collections::{HashMap, VecDeque},
    path::PathBuf,
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use async_trait::async_trait;
use omnidl_storage::{Db, SegmentRecord};
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use tokio::sync::{Notify, broadcast};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{
    Checkpoint, ConnControl, ConnMode, DownloadEngine, EngineConfig, Error, ErrorCode, EventBus,
    Job, JobOptions, NoSecrets, Outcome, Priority, ProbeInfo, Progress, ProgressItem, RateLimiter,
    Result, ResumeState, Secrets, Segment, SegmentView, Stats, Task, TaskEvent, TaskId, TaskKind,
    TaskOptions, TaskStatus, TorrentDetail, filename, now_ms,
};

/// How often running tasks are sampled and progress is published.
const TICK: Duration = Duration::from_millis(250);
/// Speed is averaged over this window.
const SPEED_WINDOW: Duration = Duration::from_secs(3);
/// How long quitting waits for downloads to save their progress.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(10);

/// A download to add.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NewTask {
    pub source: String,
    pub save_dir: String,
    #[serde(default)]
    pub options: TaskOptions,
    /// `false` adds it paused.
    #[serde(default = "yes")]
    pub start: bool,
    /// What the new-task dialog already learned: name and size show at once.
    #[serde(default)]
    pub probe: Option<ProbeInfo>,
}

fn yes() -> bool {
    true
}

/// The task list as a file (`TaskManager::export`): JSON, to move the list to another computer
/// or keep a copy of it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskExport {
    /// `omni-download`: what tells this file from any other JSON.
    pub app: String,
    pub version: u32,
    pub exported_at: i64,
    pub tasks: Vec<ExportedTask>,
}

impl TaskExport {
    pub const APP: &str = "omni-download";
    /// The format this version writes, and the newest it reads.
    pub const VERSION: u32 = 1;
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportedTask {
    pub source: String,
    pub save_dir: String,
    pub file_name: String,
    /// Finished when exported: imported as finished, not downloaded again.
    #[serde(default)]
    pub completed: bool,
    #[serde(default)]
    pub total_bytes: Option<u64>,
    #[serde(default)]
    pub created_at: i64,
    #[serde(default)]
    pub completed_at: Option<i64>,
    #[serde(default)]
    pub options: TaskOptions,
}

/// What an import did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportSummary {
    pub added: u32,
    /// In the list already, or not a link any engine fetches.
    pub skipped: u32,
}

/// The magnet link of a torrent: its hash, name and trackers.
fn magnet(d: &TorrentDetail) -> String {
    let mut s = format!("magnet:?xt=urn:btih:{}", d.info_hash);
    if !d.name.is_empty() {
        s.push_str("&dn=");
        s.push_str(&filename::percent_encode(&d.name));
    }
    for t in &d.trackers {
        s.push_str("&tr=");
        s.push_str(&filename::percent_encode(t));
    }
    s
}

/// A task with its segments, for the details panel.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskDetail {
    pub task: Task,
    pub segments: Vec<SegmentView>,
    /// The finished file (a folder for a torrent of several files).
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub torrent: Option<TorrentDetail>,
}

/// What to do with a running task once its engine has stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stop {
    None,
    Pause,
    /// To the recycle bin, with `delete_files` its files deleted (the task stays there).
    Remove {
        delete_files: bool,
    },
    Purge {
        delete_files: bool,
    },
    Shutdown,
}

struct Running {
    cancel: CancellationToken,
    stop: Stop,
    progress: Arc<Progress>,
    limit: RateLimiter,
    /// The connections of this run, changed by the user or tuned.
    conns: Arc<ConnControl>,
    meter: SpeedMeter,
    up_meter: SpeedMeter,
    /// When this run started, until it finishes or begins to seed: its time goes to
    /// `Task::active_ms`.
    since: Option<Instant>,
}

#[derive(Default)]
struct State {
    tasks: HashMap<TaskId, Task>,
    running: HashMap<TaskId, Running>,
    next_order: i64,
}

struct Inner {
    db: Db,
    engines: Vec<Arc<dyn DownloadEngine>>,
    secrets: Arc<dyn Secrets>,
    bus: EventBus,
    config: RwLock<EngineConfig>,
    global_limit: RateLimiter,
    state: Mutex<State>,
    /// Orders row writes: each writes the task as it is when the write starts, so the last write
    /// is always the latest state.
    persist: tokio::sync::Mutex<()>,
    /// A running task finished.
    stopped: Notify,
    closing: AtomicBool,
}

/// The download manager. Cheap to clone.
#[derive(Clone)]
pub struct TaskManager {
    inner: Arc<Inner>,
}

impl TaskManager {
    /// Loads the tasks from `db` and starts what is queued. Downloads that were running when the
    /// app quit are queued again (or paused, without `resume_on_startup`; seeding torrents are
    /// then completed). Needs a Tokio runtime.
    pub async fn open(
        db: Db,
        engines: Vec<Arc<dyn DownloadEngine>>,
        config: EngineConfig,
    ) -> Result<Self> {
        Self::open_with_secrets(db, engines, config, Arc::new(NoSecrets)).await
    }

    /// [`open`](Self::open), sealing stored cookies and headers with `secrets`.
    pub async fn open_with_secrets(
        db: Db,
        engines: Vec<Arc<dyn DownloadEngine>>,
        config: EngineConfig,
        secrets: Arc<dyn Secrets>,
    ) -> Result<Self> {
        let config = config.normalized();
        let mut state = State::default();
        for record in db.list_tasks().await? {
            let id = record.id.clone();
            let Some(mut t) = Task::from_record(record, &*secrets) else {
                tracing::warn!("skipping unreadable task {id}");
                continue;
            };
            if t.status.is_running() {
                t.status = match t.status {
                    _ if config.resume_on_startup => TaskStatus::Queued,
                    TaskStatus::Seeding => {
                        t.options.keep_seeding = false;
                        TaskStatus::Completed
                    }
                    _ => TaskStatus::Paused,
                };
                db.update_task(&t.to_record(&*secrets)).await?;
            }
            state.next_order = state.next_order.max(t.sort_order + 1);
            state.tasks.insert(t.id, t);
        }
        let inner = Arc::new(Inner {
            db,
            engines,
            secrets,
            bus: EventBus::new(1024),
            global_limit: RateLimiter::new(config.speed_limit),
            config: RwLock::new(config),
            state: Mutex::new(state),
            persist: tokio::sync::Mutex::new(()),
            stopped: Notify::new(),
            closing: AtomicBool::new(false),
        });
        tokio::spawn(ticker(Arc::downgrade(&inner)));
        inner.schedule();
        Ok(Self { inner })
    }

    pub fn subscribe(&self) -> broadcast::Receiver<TaskEvent> {
        self.inner.bus.subscribe()
    }

    /// Every task, in list order.
    pub fn list(&self) -> Vec<Task> {
        let mut v: Vec<Task> = self.inner.state.lock().tasks.values().cloned().collect();
        v.sort_by_key(|t| (t.sort_order, t.created_at));
        v
    }

    pub fn get(&self, id: TaskId) -> Option<Task> {
        self.inner.state.lock().tasks.get(&id).cloned()
    }

    pub async fn detail(&self, id: TaskId) -> Result<TaskDetail> {
        let (task, live) = {
            let st = self.inner.state.lock();
            let task = st.tasks.get(&id).cloned().ok_or_else(|| missing(id))?;
            (task, st.running.get(&id).map(|r| r.progress.segments()))
        };
        let segments = match live {
            Some(v) if !v.is_empty() => v,
            _ => self
                .inner
                .db
                .segments(&id.to_string())
                .await?
                .into_iter()
                .map(|r| {
                    let s = segment(r);
                    SegmentView {
                        start: s.start,
                        end: s.end,
                        downloaded: s.downloaded,
                        active: false,
                    }
                })
                .collect(),
        };
        let torrent = match self.inner.engine(task.kind) {
            Some(e) if task.kind == TaskKind::Torrent => e.torrent_detail(&task).await,
            _ => None,
        };
        Ok(TaskDetail {
            path: task.path().to_string_lossy().into_owned(),
            task,
            segments,
            torrent,
        })
    }

    /// Chooses which files of a torrent task are downloaded (indices in the torrent's order).
    /// Finished and seeding torrents can only add files, never deselect already downloaded ones;
    /// adding files to a finished torrent queues it so the newly chosen files are downloaded.
    pub async fn set_torrent_files(&self, id: TaskId, mut files: Vec<usize>) -> Result<()> {
        files.sort_unstable();
        files.dedup();
        if files.is_empty() {
            return Err(Error::invalid("choose at least one file"));
        }
        let (kind, running, requeue, snapshot) = {
            let mut st = self.inner.state.lock();
            let running = st.running.contains_key(&id);
            let t = st.tasks.get_mut(&id).ok_or_else(|| missing(id))?;
            if t.kind != TaskKind::Torrent {
                return Err(Error::invalid("only a torrent has files to choose"));
            }
            if t.status == TaskStatus::Removed {
                return Err(Error::invalid("restore the task first"));
            }
            if matches!(t.status, TaskStatus::Completed | TaskStatus::Seeding) {
                let Some(old) = t.options.only_files.as_deref() else {
                    return Err(Error::invalid("downloaded files cannot be deselected"));
                };
                if old.iter().any(|i| !files.contains(i)) {
                    return Err(Error::invalid("downloaded files cannot be deselected"));
                }
                if !files.iter().any(|i| !old.contains(i)) {
                    return Ok(());
                }
            }
            t.options.only_files = Some(files.clone());
            let requeue = !running && t.status == TaskStatus::Completed;
            if requeue {
                t.options.keep_seeding = false;
                t.status = TaskStatus::Queued;
                t.completed_at = None;
                t.error = None;
            }
            (t.kind, running, requeue, (!running).then(|| t.clone()))
        };
        if running && let Some(engine) = self.inner.engine(kind) {
            engine.set_files(id, &files).await?;
        } else if let Some(task) = snapshot
            && let Some(engine) = self.inner.engine(kind)
            && let Some(detail) = engine.torrent_detail(&task).await
        {
            let total: u64 = detail
                .files
                .iter()
                .filter(|f| f.selected)
                .map(|f| f.size)
                .sum();
            let mut st = self.inner.state.lock();
            if !st.running.contains_key(&id)
                && let Some(t) = st.tasks.get_mut(&id)
                && t.options.only_files.as_deref() == Some(files.as_slice())
            {
                t.total_bytes = Some(total);
                if t.status == TaskStatus::Completed {
                    t.downloaded_bytes = total;
                } else {
                    t.downloaded_bytes = t.downloaded_bytes.min(total);
                }
            }
        }
        self.inner.changed(id).await;
        if requeue {
            self.inner.schedule();
        }
        Ok(())
    }

    pub fn config(&self) -> EngineConfig {
        self.inner.config.read().clone()
    }

    /// Applies new settings: the global limit at once, the rest to downloads that start later.
    pub fn set_config(&self, config: EngineConfig) {
        let config = config.normalized();
        if config.speed_limit != self.inner.global_limit.rate() {
            self.inner.global_limit.set_rate(config.speed_limit);
        }
        let conns = |c: &EngineConfig| {
            (
                c.auto_connections,
                c.auto_max_connections,
                c.connections,
                c.ftp_connections,
            )
        };
        let changed = conns(&self.inner.config.read()) != conns(&config);
        if changed {
            // Running downloads that follow the settings follow them at once.
            let st = self.inner.state.lock();
            for (id, r) in &st.running {
                let Some(t) = st.tasks.get(id) else { continue };
                if t.options.connections.is_some() || t.options.auto_connections.is_some() {
                    continue;
                }
                let o = JobOptions::resolve(&t.options, &config);
                r.conns.set_mode(match t.kind {
                    TaskKind::Ftp => o.ftp_conn_mode(),
                    _ => o.conn_mode(),
                });
            }
        }
        *self.inner.config.write() = config;
        self.inner.schedule();
    }

    /// The global download limit in bytes per second (`None`: unlimited).
    pub fn set_speed_limit(&self, limit: Option<u64>) {
        let limit = limit.filter(|&l| l > 0);
        self.inner.config.write().speed_limit = limit;
        self.inner.global_limit.set_rate(limit);
    }

    /// Asks the server about `source` without downloading it.
    pub async fn probe(&self, source: &str, options: &TaskOptions) -> Result<ProbeInfo> {
        let source = source.trim();
        let engine = self.inner.engine_for(source)?;
        let options = JobOptions::resolve(options, &self.inner.config.read());
        engine.probe(source, &options).await
    }

    /// Adds downloads (all or, at the first invalid one, those before it).
    pub async fn add(&self, items: Vec<NewTask>) -> Result<Vec<Task>> {
        let mut added = Vec::with_capacity(items.len());
        for item in items {
            let mut source = item.source.trim().to_owned();
            let engine = self.inner.engine_for(&source)?;
            let mut options = item.options;
            if matches!(engine.kind(), TaskKind::Ftp | TaskKind::Http)
                && let Some((clean, user, password)) = filename::split_credentials(&source)
            {
                // The link stays visible (list, details, copy link): the password goes sealed
                // into the options.
                source = clean;
                options.username = Some(user);
                if password.is_some() {
                    options.password = password;
                }
            }
            let save_dir = item.save_dir.trim().to_owned();
            if save_dir.is_empty() {
                return Err(Error::invalid("no download folder"));
            }
            options.file_name = options
                .file_name
                .filter(|n| !n.trim().is_empty())
                .map(|n| filename::sanitize(&n));
            let probe = item.probe.as_ref();
            let kind = engine.kind();
            let file_name = options
                .file_name
                .clone()
                .or_else(|| probe.map(|p| filename::sanitize(&p.file_name)))
                .or_else(|| match kind {
                    TaskKind::Torrent => filename::for_torrent(&source),
                    _ => filename::from_url(&source),
                })
                .unwrap_or_else(|| "download".into());
            // The size of the chosen files of a torrent.
            let total = match (probe, &options.only_files) {
                (Some(p), Some(only)) if !p.files.is_empty() => Some(
                    only.iter()
                        .filter_map(|&i| p.files.get(i))
                        .map(|f| f.size)
                        .sum(),
                ),
                _ => probe.and_then(|p| p.total),
            };
            let task = {
                let mut st = self.inner.state.lock();
                let sort_order = st.next_order;
                st.next_order += 1;
                Task {
                    id: Uuid::new_v4(),
                    kind,
                    source,
                    final_url: probe.map(|p| p.final_url.clone()),
                    save_dir,
                    category: filename::category(&file_name),
                    file_name,
                    status: if item.start {
                        TaskStatus::Queued
                    } else {
                        TaskStatus::Paused
                    },
                    total_bytes: total,
                    downloaded_bytes: 0,
                    uploaded_bytes: 0,
                    speed_bps: 0,
                    upload_speed_bps: 0,
                    eta_secs: None,
                    connections: 0,
                    priority: Priority::Normal,
                    resumable: probe.is_some_and(|p| p.resumable),
                    options,
                    error: None,
                    created_at: now_ms(),
                    started_at: None,
                    completed_at: None,
                    active_ms: 0,
                    peak_bps: 0,
                    prev_status: None,
                    sort_order,
                    etag: None,
                    last_modified: None,
                }
            };
            self.inner
                .db
                .insert_task(&task.to_record(&*self.inner.secrets))
                .await?;
            self.inner.state.lock().tasks.insert(task.id, task.clone());
            self.inner.bus.emit(TaskEvent::Added { task: task.clone() });
            added.push(task);
        }
        self.inner.schedule();
        Ok(added)
    }

    /// Pauses running and queued tasks; others are left alone.
    pub async fn pause(&self, ids: &[TaskId]) -> Result<()> {
        let mut changed = Vec::new();
        {
            let mut st = self.inner.state.lock();
            let State { tasks, running, .. } = &mut *st;
            for id in ids {
                if let Some(r) = running.get_mut(id) {
                    if r.stop == Stop::None {
                        r.stop = Stop::Pause;
                    }
                    r.cancel.cancel();
                } else if let Some(t) = tasks.get_mut(id)
                    && t.status == TaskStatus::Queued
                {
                    t.status = TaskStatus::Paused;
                    changed.push(*id);
                }
            }
        }
        for id in changed {
            self.inner.changed(id).await;
        }
        Ok(())
    }

    /// Queues paused and failed tasks again.
    pub async fn resume(&self, ids: &[TaskId]) -> Result<()> {
        let mut changed = Vec::new();
        {
            let mut st = self.inner.state.lock();
            let State { tasks, running, .. } = &mut *st;
            for id in ids {
                if running.contains_key(id) {
                    continue;
                }
                if let Some(t) = tasks.get_mut(id)
                    && matches!(t.status, TaskStatus::Paused | TaskStatus::Failed)
                {
                    t.status = TaskStatus::Queued;
                    t.options.keep_seeding = false;
                    t.error = None;
                    changed.push(*id);
                }
            }
        }
        for id in changed {
            self.inner.changed(id).await;
        }
        self.inner.schedule();
        Ok(())
    }

    /// Starts seeding finished torrent tasks again. Tasks that were stopped manually before
    /// reaching the seeding policy still stop when that policy is met; tasks that already met the
    /// policy (or when global seeding is off) keep seeding until stopped. Does not take a download
    /// slot.
    pub async fn seed(&self, ids: &[TaskId]) -> Result<()> {
        if self.inner.closing.load(Ordering::SeqCst) {
            return Ok(());
        }
        let config = self.inner.config.read().clone();
        let mut started = Vec::new();
        {
            let mut st = self.inner.state.lock();
            let State { tasks, running, .. } = &mut *st;
            for id in ids {
                if running.contains_key(id) {
                    continue;
                }
                if let Some(t) = tasks.get_mut(id)
                    && t.kind == TaskKind::Torrent
                    && t.status == TaskStatus::Completed
                {
                    let policy = JobOptions::resolve(
                        &TaskOptions {
                            keep_seeding: false,
                            ..t.options.clone()
                        },
                        &config,
                    );
                    t.options.keep_seeding = policy.seed_done(
                        t.uploaded_bytes,
                        t.total_bytes.unwrap_or(0),
                        t.completed_at,
                    );
                    t.status = TaskStatus::Seeding;
                    t.error = None;
                    let progress = Arc::new(Progress::new(t.downloaded_bytes, t.total_bytes));
                    progress.set_uploaded(t.uploaded_bytes);
                    running.insert(
                        *id,
                        Running {
                            cancel: CancellationToken::new(),
                            stop: Stop::None,
                            progress,
                            limit: RateLimiter::new(t.options.speed_limit),
                            conns: Arc::new(ConnControl::default()),
                            meter: SpeedMeter::default(),
                            up_meter: SpeedMeter::default(),
                            // Seeding does not count as download time.
                            since: None,
                        },
                    );
                    started.push(*id);
                }
            }
        }
        for id in started {
            self.inner.changed(id).await;
            let me = self.inner.clone();
            tokio::spawn(async move {
                me.drive(id).await;
            });
        }
        Ok(())
    }

    /// Starts paused, failed or finished downloads over from the first byte (after the remote
    /// file changed, or the finished file was deleted), keeping their file name.
    pub async fn restart(&self, ids: &[TaskId]) -> Result<()> {
        let mut changed = Vec::new();
        {
            let mut st = self.inner.state.lock();
            let State { tasks, running, .. } = &mut *st;
            for id in ids {
                if running.contains_key(id) {
                    continue;
                }
                if let Some(t) = tasks.get_mut(id)
                    && matches!(
                        t.status,
                        TaskStatus::Paused | TaskStatus::Failed | TaskStatus::Completed
                    )
                {
                    // A finished file that failed its checksum makes way for the new download
                    // (which would otherwise be numbered beside it).
                    if t.status == TaskStatus::Completed
                        && t.error
                            .as_ref()
                            .is_some_and(|e| e.code == ErrorCode::ChecksumMismatch)
                    {
                        remove_file(&t.path());
                    }
                    t.status = TaskStatus::Queued;
                    t.options.keep_seeding = false;
                    t.error = None;
                    t.downloaded_bytes = 0;
                    t.etag = None;
                    t.last_modified = None;
                    t.completed_at = None;
                    t.active_ms = 0;
                    t.peak_bps = 0;
                    changed.push(*id);
                }
            }
        }
        for id in &changed {
            self.inner.db.clear_segments(&id.to_string()).await?;
            self.inner.changed(*id).await;
        }
        self.inner.schedule();
        Ok(())
    }

    /// Moves tasks to the recycle bin (running ones stop first). With `delete_files` their files
    /// go too (see `Inner::delete_files`); the tasks stay in the bin.
    pub async fn remove(&self, ids: &[TaskId], delete_files: bool) -> Result<()> {
        let mut changed = Vec::new();
        {
            let mut st = self.inner.state.lock();
            let State { tasks, running, .. } = &mut *st;
            for id in ids {
                if let Some(r) = running.get_mut(id) {
                    if !matches!(r.stop, Stop::Purge { .. }) {
                        r.stop = Stop::Remove { delete_files };
                    }
                    r.cancel.cancel();
                } else if let Some(t) = tasks.get_mut(id)
                    && t.status != TaskStatus::Removed
                {
                    t.prev_status = Some(t.status);
                    t.status = TaskStatus::Removed;
                    changed.push(*id);
                }
            }
        }
        if delete_files {
            self.inner.delete_files(&changed).await;
        }
        for id in changed {
            self.inner.changed(id).await;
        }
        Ok(())
    }

    /// Takes tasks out of the recycle bin: finished and failed ones as they were, the rest
    /// paused.
    pub async fn restore(&self, ids: &[TaskId]) -> Result<()> {
        let mut changed = Vec::new();
        {
            let mut st = self.inner.state.lock();
            for id in ids {
                if let Some(t) = st.tasks.get_mut(id)
                    && t.status == TaskStatus::Removed
                {
                    t.status = match t.prev_status.take() {
                        Some(s @ (TaskStatus::Completed | TaskStatus::Failed)) => s,
                        _ => TaskStatus::Paused,
                    };
                    changed.push(*id);
                }
            }
        }
        for id in changed {
            self.inner.changed(id).await;
        }
        Ok(())
    }

    /// Deletes tasks for good, with their partial files, and with `delete_files` their finished
    /// files too.
    pub async fn purge(&self, ids: &[TaskId], delete_files: bool) -> Result<()> {
        let mut now = Vec::new();
        {
            let mut st = self.inner.state.lock();
            for id in ids {
                if let Some(r) = st.running.get_mut(id) {
                    r.stop = Stop::Purge { delete_files };
                    r.cancel.cancel();
                } else if st.tasks.contains_key(id) {
                    now.push(*id);
                }
            }
        }
        self.inner.delete(&now, delete_files).await
    }

    /// The task's own download limit (`None`: only the global one applies).
    pub async fn set_task_speed_limit(&self, id: TaskId, limit: Option<u64>) -> Result<()> {
        let limit = limit.filter(|&l| l > 0);
        {
            let mut st = self.inner.state.lock();
            let t = st.tasks.get_mut(&id).ok_or_else(|| missing(id))?;
            t.options.speed_limit = limit;
            if let Some(r) = st.running.get(&id) {
                r.limit.set_rate(limit);
            }
        }
        self.inner.changed(id).await;
        Ok(())
    }

    /// The task's connections: a number, or `None` to tune them while it runs. A running
    /// download changes at once.
    pub async fn set_task_connections(&self, id: TaskId, connections: Option<u32>) -> Result<()> {
        let max = self.inner.config.read().auto_max_connections;
        {
            let mut st = self.inner.state.lock();
            let t = st.tasks.get_mut(&id).ok_or_else(|| missing(id))?;
            if t.kind == TaskKind::Torrent {
                return Err(Error::new(
                    ErrorCode::Unsupported,
                    "torrents find their own peers",
                ));
            }
            let mode = match connections {
                Some(n) => {
                    let n = n.clamp(1, crate::conns::MAX_CONNECTIONS);
                    t.options.connections = Some(n);
                    t.options.auto_connections = Some(false);
                    ConnMode::Fixed(n)
                }
                None => {
                    t.options.connections = None;
                    t.options.auto_connections = Some(true);
                    ConnMode::Auto { max }
                }
            };
            if let Some(r) = st.running.get(&id) {
                r.conns.set_mode(mode);
            }
        }
        self.inner.changed(id).await;
        Ok(())
    }

    /// Moves tasks in the list, and so in the queue: `ids`, in the order they have now, go next
    /// to `anchor`, after it or before it.
    pub async fn reorder(&self, ids: &[TaskId], anchor: TaskId, after: bool) -> Result<()> {
        let moving: std::collections::HashSet<TaskId> = ids.iter().copied().collect();
        if moving.contains(&anchor) {
            return Err(Error::invalid("a task cannot be moved next to itself"));
        }
        // Held over the change and its write: two moves land in the order they were made.
        let _order = self.inner.persist.lock().await;
        let order: Vec<TaskId> = {
            let mut st = self.inner.state.lock();
            if !st.tasks.contains_key(&anchor) {
                return Err(missing(anchor));
            }
            let mut all: Vec<&Task> = st.tasks.values().collect();
            all.sort_by_key(|t| (t.sort_order, t.created_at));
            let (moved, mut order): (Vec<TaskId>, Vec<TaskId>) =
                all.iter().map(|t| t.id).partition(|id| moving.contains(id));
            if moved.is_empty() {
                return Ok(());
            }
            let at = order.iter().position(|id| *id == anchor).unwrap_or(0) + usize::from(after);
            order.splice(at..at, moved);
            for (i, id) in order.iter().enumerate() {
                if let Some(t) = st.tasks.get_mut(id) {
                    t.sort_order = i as i64;
                }
            }
            st.next_order = order.len() as i64;
            order
        };
        let keys: Vec<String> = order.iter().map(|id| id.to_string()).collect();
        self.inner.db.reorder(&keys).await?;
        self.inner.bus.emit(TaskEvent::Reordered { ids: order });
        Ok(())
    }

    /// The account a download logs in with (HTTP: when the server asks for one; FTP). `None`
    /// or an empty name clears it. Takes effect when the task next starts.
    pub async fn set_credentials(
        &self,
        id: TaskId,
        username: Option<String>,
        password: Option<String>,
    ) -> Result<()> {
        let username = username
            .map(|u| u.trim().to_owned())
            .filter(|u| !u.is_empty());
        {
            let mut st = self.inner.state.lock();
            let t = st.tasks.get_mut(&id).ok_or_else(|| missing(id))?;
            if t.kind == TaskKind::Torrent {
                return Err(Error::invalid("a torrent has no account"));
            }
            t.options.password = password.filter(|p| username.is_some() && !p.is_empty());
            t.options.username = username;
        }
        self.inner.changed(id).await;
        Ok(())
    }

    /// The answer to "a file of this name exists" for one task (`ErrorCode::FileExists`):
    /// number the new file or replace the old one. The task then needs resuming.
    pub async fn set_conflict(&self, id: TaskId, policy: crate::ConflictPolicy) -> Result<()> {
        if policy == crate::ConflictPolicy::Ask {
            return Err(Error::invalid("the answer is to rename or to overwrite"));
        }
        {
            let mut st = self.inner.state.lock();
            let t = st.tasks.get_mut(&id).ok_or_else(|| missing(id))?;
            t.options.conflict = Some(policy);
        }
        self.inner.changed(id).await;
        Ok(())
    }

    /// The task list as a file can hold it: every task outside the recycle bin (or those in
    /// `ids`), in list order, without progress. Cookies, extra headers and passwords are left
    /// out unless `with_secrets`: the file is plain text.
    pub async fn export(&self, ids: Option<&[TaskId]>, with_secrets: bool) -> TaskExport {
        let mut tasks: Vec<Task> = {
            let st = self.inner.state.lock();
            match ids {
                Some(ids) => ids
                    .iter()
                    .filter_map(|id| st.tasks.get(id))
                    .cloned()
                    .collect(),
                None => st
                    .tasks
                    .values()
                    .filter(|t| t.status != TaskStatus::Removed)
                    .cloned()
                    .collect(),
            }
        };
        tasks.sort_by_key(|t| (t.sort_order, t.created_at));
        let mut out = Vec::with_capacity(tasks.len());
        for t in tasks {
            let mut source = t.source.clone();
            // A torrent added from a file: the file is this computer's. Its magnet link works
            // anywhere.
            if t.kind == TaskKind::Torrent
                && !source
                    .trim_start()
                    .to_ascii_lowercase()
                    .starts_with("magnet:")
                && let Some(engine) = self.inner.engine(t.kind)
                && let Some(d) = engine.torrent_detail(&t).await
                && !d.info_hash.is_empty()
            {
                source = magnet(&d);
            }
            let mut options = t.options.clone();
            options.keep_seeding = false;
            if !with_secrets {
                options.cookies = None;
                options.headers.clear();
                options.password = None;
                options.post = None;
                if let Some(crate::ProxyConfig::Custom { url }) = &mut options.proxy
                    && let Some((clean, ..)) = filename::split_credentials(url)
                {
                    *url = clean;
                }
            }
            let finished = matches!(t.status, TaskStatus::Completed | TaskStatus::Seeding)
                || t.prev_status == Some(TaskStatus::Completed);
            out.push(ExportedTask {
                source,
                save_dir: t.save_dir,
                file_name: t.file_name,
                completed: finished,
                total_bytes: t.total_bytes,
                created_at: t.created_at,
                completed_at: t.completed_at,
                options,
            });
        }
        TaskExport {
            app: TaskExport::APP.into(),
            version: TaskExport::VERSION,
            exported_at: now_ms(),
            tasks: out,
        }
    }

    /// Adds the tasks of an exported list: unfinished ones paused, from the first byte; finished
    /// ones as finished (their files are where they were, or shown as missing). One that is in
    /// the list already (same link, folder and name), or that no engine can fetch, is skipped.
    pub async fn import(&self, file: TaskExport) -> Result<ImportSummary> {
        if file.app != TaskExport::APP {
            return Err(Error::invalid("not a task list of Omni Download"));
        }
        if file.version > TaskExport::VERSION {
            return Err(Error::invalid(format!(
                "a task list of a newer version (format {})",
                file.version
            )));
        }
        let mut summary = ImportSummary::default();
        for item in file.tasks {
            let source = item.source.trim().to_owned();
            let save_dir = item.save_dir.trim().to_owned();
            let Ok(engine) = self.inner.engine_for(&source) else {
                summary.skipped += 1;
                continue;
            };
            let kind = engine.kind();
            let file_name = Some(filename::sanitize(&item.file_name))
                .filter(|n| !n.trim().is_empty())
                .or_else(|| match kind {
                    TaskKind::Torrent => filename::for_torrent(&source),
                    _ => filename::from_url(&source),
                })
                .unwrap_or_else(|| "download".into());
            let task = {
                let mut st = self.inner.state.lock();
                let known = st.tasks.values().any(|t| {
                    t.source == source && t.save_dir == save_dir && t.file_name == file_name
                });
                if known || save_dir.is_empty() {
                    summary.skipped += 1;
                    continue;
                }
                let sort_order = st.next_order;
                st.next_order += 1;
                let total = item.total_bytes.filter(|_| item.completed);
                let task = Task {
                    id: Uuid::new_v4(),
                    kind,
                    source,
                    final_url: None,
                    save_dir,
                    category: filename::category(&file_name),
                    file_name,
                    status: if item.completed {
                        TaskStatus::Completed
                    } else {
                        TaskStatus::Paused
                    },
                    total_bytes: item.total_bytes,
                    downloaded_bytes: total.unwrap_or(0),
                    uploaded_bytes: 0,
                    speed_bps: 0,
                    upload_speed_bps: 0,
                    eta_secs: None,
                    connections: 0,
                    priority: Priority::Normal,
                    resumable: false,
                    options: item.options,
                    error: None,
                    created_at: item.created_at,
                    started_at: None,
                    completed_at: item.completed_at.filter(|_| item.completed),
                    active_ms: 0,
                    peak_bps: 0,
                    prev_status: None,
                    sort_order,
                    etag: None,
                    last_modified: None,
                };
                st.tasks.insert(task.id, task.clone());
                task
            };
            if let Err(e) = self
                .inner
                .db
                .insert_task(&task.to_record(&*self.inner.secrets))
                .await
            {
                self.inner.state.lock().tasks.remove(&task.id);
                return Err(e.into());
            }
            self.inner.bus.emit(TaskEvent::Added { task });
            summary.added += 1;
        }
        Ok(summary)
    }

    /// Sets (or with `None` clears) the checksum a download should meet. A finished download is
    /// checked at once; the others when they finish.
    pub async fn set_checksum(&self, id: TaskId, sum: Option<crate::Checksum>) -> Result<Task> {
        let check = {
            let mut st = self.inner.state.lock();
            let t = st.tasks.get_mut(&id).ok_or_else(|| missing(id))?;
            if t.kind == TaskKind::Torrent {
                return Err(Error::invalid("a torrent checks its own pieces"));
            }
            t.options.checksum = sum.clone();
            let finished = t.status == TaskStatus::Completed;
            let mismatch = t
                .error
                .as_ref()
                .is_some_and(|e| e.code == ErrorCode::ChecksumMismatch);
            if mismatch {
                t.error = None;
            }
            sum.filter(|_| finished).map(|s| (s, t.path()))
        };
        if let Some((sum, path)) = check {
            let error = verify(sum, path).await;
            if let Some(t) = self.inner.state.lock().tasks.get_mut(&id)
                && t.status == TaskStatus::Completed
            {
                t.error = error;
            }
        }
        self.inner.changed(id).await;
        self.get(id).ok_or_else(|| missing(id))
    }

    /// The checksums of a finished download's file, in one pass over it.
    pub async fn digests(
        &self,
        id: TaskId,
        algos: Vec<crate::HashAlgo>,
    ) -> Result<Vec<(crate::HashAlgo, String)>> {
        let t = self.get(id).ok_or_else(|| missing(id))?;
        if t.status != TaskStatus::Completed || t.kind == TaskKind::Torrent {
            return Err(Error::invalid("not a finished file"));
        }
        let path = t.path();
        tokio::task::spawn_blocking(move || {
            crate::checksum::digests(&path, &algos).map_err(|e| Error::io(&e, path.display()))
        })
        .await
        .map_err(Error::internal)?
    }

    /// Stops every download, waits (a bounded time) for them to save their progress, and closes
    /// the database. Running downloads keep their status, so they resume on the next launch.
    pub async fn shutdown(&self) {
        self.inner.closing.store(true, Ordering::SeqCst);
        {
            let mut st = self.inner.state.lock();
            for r in st.running.values_mut() {
                if r.stop == Stop::None {
                    r.stop = Stop::Shutdown;
                }
                r.cancel.cancel();
            }
        }
        let deadline = tokio::time::Instant::now() + SHUTDOWN_GRACE;
        loop {
            let notified = self.inner.stopped.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.inner.state.lock().running.is_empty() {
                break;
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                tracing::warn!("downloads did not stop in time");
                break;
            }
        }
        self.inner.db.close().await;
    }
}

impl Inner {
    fn engine_for(&self, source: &str) -> Result<Arc<dyn DownloadEngine>> {
        let kind = TaskKind::detect(source).ok_or_else(|| {
            Error::new(
                ErrorCode::InvalidUrl,
                format!("not a link Omni Download can fetch: {source}"),
            )
        })?;
        self.engine(kind).ok_or_else(|| {
            Error::new(
                ErrorCode::Unsupported,
                format!("{} downloads are not supported yet", kind.as_str()),
            )
        })
    }

    fn engine(&self, kind: TaskKind) -> Option<Arc<dyn DownloadEngine>> {
        self.engines.iter().find(|e| e.kind() == kind).cloned()
    }

    /// Writes the task's current row and publishes it.
    async fn changed(&self, id: TaskId) {
        let task = {
            let _order = self.persist.lock().await;
            let Some(task) = self.state.lock().tasks.get(&id).cloned() else {
                return;
            };
            if let Err(e) = self.db.update_task(&task.to_record(&*self.secrets)).await {
                tracing::error!("saving task {id}: {e}");
            }
            task
        };
        self.bus.emit(TaskEvent::Changed { task });
    }

    async fn save_segments(&self, id: TaskId, s: &ResumeState) -> Result<()> {
        let records: Vec<SegmentRecord> = s
            .segments
            .iter()
            .map(|s| SegmentRecord {
                start: s.start as i64,
                end: s.end.map(|e| e as i64),
                downloaded: s.downloaded as i64,
            })
            .collect();
        self.db
            .save_progress(
                &id.to_string(),
                s.total.map(|n| n as i64),
                s.downloaded() as i64,
                &records,
            )
            .await?;
        Ok(())
    }

    /// Starts queued tasks while there are free slots.
    fn schedule(self: &Arc<Self>) {
        if self.closing.load(Ordering::SeqCst) {
            return;
        }
        let max = self.config.read().max_concurrent as usize;
        let mut started = Vec::new();
        {
            let mut st = self.state.lock();
            let State { tasks, running, .. } = &mut *st;
            let busy = running
                .keys()
                .filter(|id| {
                    tasks
                        .get(id)
                        .is_none_or(|t| t.status != TaskStatus::Seeding)
                })
                .count();
            let free = max.saturating_sub(busy);
            if free == 0 {
                return;
            }
            let mut queued: Vec<&Task> = tasks
                .values()
                .filter(|t| t.status == TaskStatus::Queued && !running.contains_key(&t.id))
                .collect();
            queued.sort_by_key(|t| (t.priority, t.sort_order, t.created_at));
            let ids: Vec<TaskId> = queued.iter().take(free).map(|t| t.id).collect();
            for id in ids {
                let Some(t) = tasks.get_mut(&id) else {
                    continue;
                };
                t.status = TaskStatus::Probing;
                t.error = None;
                let progress = Arc::new(Progress::new(t.downloaded_bytes, t.total_bytes));
                progress.set_uploaded(t.uploaded_bytes);
                running.insert(
                    id,
                    Running {
                        cancel: CancellationToken::new(),
                        stop: Stop::None,
                        progress,
                        limit: RateLimiter::new(t.options.speed_limit),
                        conns: Arc::new(ConnControl::default()),
                        meter: SpeedMeter::default(),
                        up_meter: SpeedMeter::default(),
                        since: Some(Instant::now()),
                    },
                );
                started.push(id);
            }
        }
        for id in started {
            let me = self.clone();
            tokio::spawn(async move {
                me.changed(id).await;
                me.drive(id).await;
            });
        }
    }

    async fn drive(self: Arc<Self>, id: TaskId) {
        let parts = {
            let st = self.state.lock();
            st.tasks.get(&id).cloned().zip(st.running.get(&id).map(|r| {
                (
                    r.cancel.clone(),
                    r.progress.clone(),
                    r.limit.clone(),
                    r.conns.clone(),
                )
            }))
        };
        let Some((task, (cancel, progress, limit, conns))) = parts else {
            return;
        };
        let Some(engine) = self.engine(task.kind) else {
            let e = Error::new(ErrorCode::Unsupported, "no engine for this task");
            self.finish(id, Outcome::Failed(e, None)).await;
            return;
        };
        let resume = if task.started_at.is_some() {
            let segments = match self.db.segments(&id.to_string()).await {
                Ok(v) => v.into_iter().map(segment).collect(),
                Err(e) => {
                    tracing::error!("loading segments of {id}: {e}");
                    Vec::new()
                }
            };
            Some(ResumeState {
                file_name: task.file_name.clone(),
                final_url: task.final_url.clone(),
                total: task.total_bytes,
                etag: task.etag.clone(),
                last_modified: task.last_modified.clone(),
                resumable: task.resumable,
                segments,
                completed_at: task.completed_at,
            })
        } else {
            None
        };
        let options = JobOptions::resolve(&task.options, &self.config.read());
        let job = Job {
            id,
            source: task.source.clone(),
            save_dir: PathBuf::from(&task.save_dir),
            file_name: task.options.file_name.clone(),
            resume,
            options,
            cancel,
            progress,
            task_limit: limit,
            global_limit: self.global_limit.clone(),
            checkpoint: Arc::new(Saver {
                inner: Arc::downgrade(&self),
                id,
            }),
            conns,
            start_seeding: task.status == TaskStatus::Seeding,
        };
        let outcome = engine.run(job).await;
        self.finish(id, outcome).await;
    }

    async fn finish(self: &Arc<Self>, id: TaskId, outcome: Outcome) {
        let (stop, uploaded, active) = self
            .state
            .lock()
            .running
            .remove(&id)
            .map_or((Stop::None, 0, None), |r| {
                (r.stop, r.progress.uploaded(), r.since.map(|s| s.elapsed()))
            });
        // A run stopped before it settled the file (while probing) has nothing on disk.
        let started = self
            .state
            .lock()
            .tasks
            .get(&id)
            .is_some_and(|t| t.started_at.is_some());
        let on_disk = match &outcome {
            Outcome::Stopped(s) if started => Some(s),
            Outcome::Failed(_, Some(s)) if started => Some(s),
            _ => None,
        };
        if let Some(s) = on_disk
            && let Err(e) = self.save_segments(id, s).await
        {
            tracing::error!("saving progress of {id}: {e}");
        }
        // A finished file with a checksum to meet: checked before it shows as finished.
        let mismatch = match (&outcome, &stop) {
            (Outcome::Completed { file_name, .. }, Stop::None) => {
                let wanted = self.state.lock().tasks.get(&id).and_then(|t| {
                    (t.kind != TaskKind::Torrent)
                        .then(|| t.options.checksum.clone())
                        .flatten()
                        .map(|c| (c, std::path::Path::new(&t.save_dir).join(file_name)))
                });
                match wanted {
                    Some((sum, path)) => verify(sum, path).await,
                    None => None,
                }
            }
            _ => None,
        };
        if let Stop::Purge { delete_files } = stop {
            if let Err(e) = self.delete(&[id], delete_files).await {
                tracing::error!("deleting {id}: {e}");
            }
        } else {
            let completed = matches!(outcome, Outcome::Completed { .. });
            {
                let mut st = self.state.lock();
                if let Some(t) = st.tasks.get_mut(&id) {
                    let seeding = t.status == TaskStatus::Seeding;
                    if let Some(d) = active {
                        t.active_ms = t.active_ms.saturating_add(millis(d));
                    }
                    t.uploaded_bytes = t.uploaded_bytes.max(uploaded);
                    t.speed_bps = 0;
                    t.upload_speed_bps = 0;
                    t.eta_secs = None;
                    t.connections = 0;
                    let natural = match outcome {
                        Outcome::Completed { file_name, total } => {
                            t.category = filename::category(&file_name);
                            t.file_name = file_name;
                            t.total_bytes = Some(total);
                            t.downloaded_bytes = total;
                            // A torrent finished when it began to seed.
                            if !seeding || t.completed_at.is_none() {
                                t.completed_at = Some(now_ms());
                            }
                            t.error = mismatch.clone();
                            TaskStatus::Completed
                        }
                        Outcome::Stopped(s) => {
                            if started {
                                t.downloaded_bytes = s.downloaded();
                                t.resumable = s.resumable;
                            }
                            TaskStatus::Paused
                        }
                        Outcome::Failed(e, s) => {
                            if let Some(s) = s.filter(|_| started) {
                                t.downloaded_bytes = s.downloaded();
                            }
                            tracing::warn!("task {id} failed: {e}");
                            t.error = Some(e);
                            TaskStatus::Failed
                        }
                    };
                    match stop {
                        Stop::Remove { .. } => {
                            t.options.keep_seeding = false;
                            t.prev_status = Some(natural);
                            t.status = TaskStatus::Removed;
                        }
                        // Left running in the database: it resumes (or seeds again) on the
                        // next launch.
                        Stop::Shutdown if natural == TaskStatus::Paused || seeding => {}
                        _ => {
                            t.options.keep_seeding = false;
                            t.status = natural;
                        }
                    }
                }
            }
            if completed && let Err(e) = self.db.clear_segments(&id.to_string()).await {
                tracing::error!("clearing segments of {id}: {e}");
            }
            if matches!(stop, Stop::Remove { delete_files: true }) {
                self.delete_files(&[id]).await;
            }
            self.changed(id).await;
        }
        self.stopped.notify_waiters();
        self.schedule();
    }

    /// Deletes the files of tasks in the recycle bin, keeping the tasks: a finished file, a
    /// torrent's data (the torrent leaves its engine, as a deleted one does), a partial file.
    /// What was unfinished starts over from the first byte if it is restored and resumed; a
    /// finished one comes back as finished, its file missing.
    async fn delete_files(&self, ids: &[TaskId]) {
        let tasks: Vec<Task> = {
            let mut st = self.state.lock();
            ids.iter()
                .filter_map(|id| {
                    let t = st.tasks.get_mut(id)?;
                    let before = t.clone();
                    if t.prev_status != Some(TaskStatus::Completed) {
                        t.downloaded_bytes = 0;
                        t.etag = None;
                        t.last_modified = None;
                    }
                    Some(before)
                })
                .collect()
        };
        for t in &tasks {
            let finished =
                t.status == TaskStatus::Completed || t.prev_status == Some(TaskStatus::Completed);
            if t.kind == TaskKind::Torrent {
                if let Some(engine) = self.engine(t.kind) {
                    engine.forget(t.id).await;
                }
                // A torrent writes in place: there is data only once it started.
                if t.started_at.is_some() {
                    remove_torrent_data(t);
                }
            } else {
                if t.started_at.is_some() {
                    remove_file(&t.partial_path());
                }
                if finished {
                    remove_file(&t.path());
                }
            }
            if !finished && let Err(e) = self.db.clear_segments(&t.id.to_string()).await {
                tracing::error!("clearing segments of {}: {e}", t.id);
            }
        }
    }

    async fn delete(&self, ids: &[TaskId], delete_files: bool) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let removed: Vec<Task> = {
            let mut st = self.state.lock();
            ids.iter().filter_map(|id| st.tasks.remove(id)).collect()
        };
        let keys: Vec<String> = removed.iter().map(|t| t.id.to_string()).collect();
        self.db.delete_tasks(&keys).await?;
        for t in &removed {
            if t.kind == TaskKind::Torrent {
                if let Some(engine) = self.engine(t.kind) {
                    engine.forget(t.id).await;
                }
                // A torrent writes in place, possibly over files that were already there: its
                // data goes only when asked, finished or not.
                if delete_files && t.started_at.is_some() {
                    remove_torrent_data(t);
                }
                continue;
            }
            // A task that never started has no partial file of its own (another task may use
            // the same name).
            if t.started_at.is_some() {
                remove_file(&t.partial_path());
            }
            let finished =
                t.status == TaskStatus::Completed || t.prev_status == Some(TaskStatus::Completed);
            if delete_files && finished {
                remove_file(&t.path());
            }
        }
        self.bus.emit(TaskEvent::Deleted {
            ids: removed.iter().map(|t| t.id).collect(),
        });
        Ok(())
    }
}

/// Checks a finished file against `sum` (off the async threads: a large file takes a while).
/// The error to keep on the task when it does not match; a file that cannot be read is logged
/// and passes (the download itself went fine).
async fn verify(sum: crate::Checksum, path: std::path::PathBuf) -> Option<Error> {
    let shown = path.display().to_string();
    let result = tokio::task::spawn_blocking(move || sum.matches(&path).map(|ok| (ok, sum))).await;
    match result {
        Ok(Ok((true, _))) => None,
        Ok(Ok((false, sum))) => Some(Error::new(
            ErrorCode::ChecksumMismatch,
            format!("{} of {shown} is not {}", sum.algo.name(), sum.hex),
        )),
        Ok(Err(e)) => {
            tracing::warn!("checking {shown}: {e}");
            None
        }
        Err(e) => {
            tracing::warn!("checking {shown}: {e}");
            None
        }
    }
}

fn remove_file(path: &std::path::Path) {
    if let Err(e) = std::fs::remove_file(path)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!("deleting {}: {e}", path.display());
    }
}

/// The torrent's file, or its folder (a torrent of several files), never the save folder itself.
fn remove_torrent_data(t: &Task) {
    let path = t.path();
    if t.file_name.trim().is_empty() || path == std::path::Path::new(&t.save_dir) {
        return;
    }
    let result = if path.is_dir() {
        std::fs::remove_dir_all(&path)
    } else {
        std::fs::remove_file(&path)
    };
    if let Err(e) = result
        && e.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!("deleting {}: {e}", path.display());
    }
}

fn missing(id: TaskId) -> Error {
    Error::invalid(format!("no task {id}"))
}

fn segment(r: SegmentRecord) -> Segment {
    Segment {
        start: r.start.max(0) as u64,
        end: r.end.map(|e| e.max(0) as u64),
        downloaded: r.downloaded.max(0) as u64,
    }
}

/// The engine's channel back into the manager.
struct Saver {
    inner: Weak<Inner>,
    id: TaskId,
}

#[async_trait]
impl Checkpoint for Saver {
    async fn started(&self, s: &ResumeState) -> Result<()> {
        let Some(inner) = self.inner.upgrade() else {
            return Ok(());
        };
        {
            let mut st = inner.state.lock();
            if let Some(t) = st.tasks.get_mut(&self.id) {
                if t.file_name != s.file_name {
                    t.file_name = s.file_name.clone();
                    t.category = filename::category(&t.file_name);
                }
                t.final_url = s.final_url.clone();
                t.total_bytes = s.total;
                t.etag = s.etag.clone();
                t.last_modified = s.last_modified.clone();
                t.resumable = s.resumable;
                t.downloaded_bytes = s.downloaded();
                t.started_at.get_or_insert_with(now_ms);
                if t.status == TaskStatus::Probing {
                    t.status = TaskStatus::Downloading;
                }
            }
        }
        inner.save_segments(self.id, s).await?;
        inner.changed(self.id).await;
        Ok(())
    }

    async fn save(&self, s: &ResumeState) -> Result<()> {
        let Some(inner) = self.inner.upgrade() else {
            return Ok(());
        };
        inner.save_segments(self.id, s).await?;
        let uploaded = inner
            .state
            .lock()
            .running
            .get(&self.id)
            .map_or(0, |r| r.progress.uploaded());
        if uploaded > 0 {
            inner
                .db
                .save_uploaded(&self.id.to_string(), uploaded as i64)
                .await?;
        }
        Ok(())
    }

    async fn seeding(&self, s: &ResumeState) -> Result<()> {
        let Some(inner) = self.inner.upgrade() else {
            return Ok(());
        };
        {
            let mut st = inner.state.lock();
            // Seeding is not downloading: the clock stops here.
            let active = st.running.get_mut(&self.id).and_then(|r| r.since.take());
            if let Some(t) = st.tasks.get_mut(&self.id) {
                if let Some(s) = active.filter(|_| t.completed_at.is_none()) {
                    t.active_ms = t.active_ms.saturating_add(millis(s.elapsed()));
                }
                t.status = TaskStatus::Seeding;
                t.total_bytes = s.total;
                t.downloaded_bytes = s.downloaded();
                t.eta_secs = None;
                t.completed_at.get_or_insert_with(now_ms);
                t.error = None;
            }
        }
        inner.save_segments(self.id, s).await?;
        inner.changed(self.id).await;
        // Its slot is free.
        inner.schedule();
        Ok(())
    }

    async fn downloading(&self, s: &ResumeState) -> Result<()> {
        let Some(inner) = self.inner.upgrade() else {
            return Ok(());
        };
        {
            let mut st = inner.state.lock();
            if let Some(r) = st.running.get_mut(&self.id) {
                r.since.get_or_insert_with(Instant::now);
            }
            if let Some(t) = st.tasks.get_mut(&self.id) {
                t.status = TaskStatus::Downloading;
                t.total_bytes = s.total;
                t.downloaded_bytes = s.downloaded();
                t.completed_at = None;
                t.error = None;
            }
        }
        inner.save_segments(self.id, s).await?;
        inner.changed(self.id).await;
        Ok(())
    }
}

fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

/// Samples running tasks: speed, ETA, connections; publishes one progress event per tick.
async fn ticker(inner: Weak<Inner>) {
    let mut interval = tokio::time::interval(TICK);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut was_running = false;
    loop {
        interval.tick().await;
        let Some(inner) = inner.upgrade() else {
            return;
        };
        let now = Instant::now();
        let (items, stats) = {
            let mut st = inner.state.lock();
            let State { tasks, running, .. } = &mut *st;
            let mut items = Vec::with_capacity(running.len());
            let mut stats = Stats::default();
            for (id, r) in running.iter_mut() {
                let Some(t) = tasks.get_mut(id) else {
                    continue;
                };
                let downloaded = r.progress.downloaded();
                let uploaded = r.progress.uploaded();
                let speed = r.meter.sample(now, downloaded);
                let upload_speed = r.up_meter.sample(now, uploaded);
                let total = r.progress.total().or(t.total_bytes);
                let eta = match total {
                    Some(total) if speed > 0 => {
                        Some(total.saturating_sub(downloaded).div_ceil(speed))
                    }
                    _ => None,
                };
                t.downloaded_bytes = downloaded;
                t.uploaded_bytes = uploaded;
                t.total_bytes = total;
                t.speed_bps = speed;
                t.peak_bps = t.peak_bps.max(speed);
                t.upload_speed_bps = upload_speed;
                t.eta_secs = eta;
                t.connections = r.progress.connections();
                stats.download_speed += speed;
                stats.upload_speed += upload_speed;
                if t.status == TaskStatus::Seeding {
                    stats.seeding += 1;
                } else {
                    stats.running += 1;
                }
                items.push(ProgressItem {
                    id: *id,
                    downloaded,
                    total,
                    speed,
                    eta,
                    connections: t.connections,
                    uploaded,
                    upload_speed,
                });
            }
            (items, stats)
        };
        // One last empty batch after the last task stops zeroes the totals in the UI.
        if !items.is_empty() || was_running {
            was_running = !items.is_empty();
            inner.bus.emit(TaskEvent::Progress { items, stats });
        }
    }
}

/// Bytes per second over the last [`SPEED_WINDOW`].
#[derive(Default)]
struct SpeedMeter {
    samples: VecDeque<(Instant, u64)>,
}

impl SpeedMeter {
    fn sample(&mut self, now: Instant, bytes: u64) -> u64 {
        if self.samples.back().is_some_and(|&(_, b)| bytes < b) {
            // The download started over.
            self.samples.clear();
        }
        self.samples.push_back((now, bytes));
        while self.samples.len() > 2 && now.duration_since(self.samples[0].0) > SPEED_WINDOW {
            self.samples.pop_front();
        }
        let (t0, b0) = self.samples[0];
        let dt = now.duration_since(t0).as_secs_f64();
        if dt < 0.2 {
            return 0;
        }
        ((bytes - b0) as f64 / dt) as u64
    }
}

#[cfg(test)]
mod tests;
