mod activity;
mod codegraph;
mod config;
mod focus;
mod hook_cli;
mod hook_install;
mod ipc;
mod logging;
mod platform;
mod progress;
mod runtime;
mod scan;
mod scan_cache;
mod session;
mod watch;

use config::AppConfig;
use logging::lock_or_recover;
use runtime::{ActionRecord, AgentRuntime, TaskRuntimeView, TrellisAction};
use serde::Serialize;
use session::{HookEvent, SessionRegistry};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Manager, State};

pub struct AppState {
    config: Mutex<AppConfig>,
    runtime: Mutex<RuntimeStore>,
    /* runtime 快照 build/flush 协调器：全触发源共用，串行 + debounce */
    runtime_coord: RuntimeCoordinator,
    /* 项目发现缓存：list_projects / is_allowed_project 高频调用，避免每次重新扫 roots。
    watcher 每 60s 重新发现并写回；config 变更（roots/动态项目）时主动失效。 */
    projects_cache: Mutex<ProjectsCache>,
    /* AST + Co-Change codegraph cache：小容量 LRU（见 CODEGRAPH_CACHE_CAP）。
    Arc 共享，命中不复制整张图；roots/config 变更时清空并递增 epoch。 */
    codegraph_cache: Mutex<CodeGraphCache>,
    /* 缓存代际：config/roots 变更 +1；构建中的旧代际结果不得写回（防 stale 覆盖）。 */
    codegraph_epoch: AtomicU64,
}

/* 内存保护：同时只保留最近使用的 N 个项目 codegraph（图 + AST 可能很大）。 */
const CODEGRAPH_CACHE_CAP: usize = 2;

#[derive(Default)]
struct CodeGraphCache {
    entries: HashMap<PathBuf, Arc<codegraph::ProjectCodeGraphCache>>,
    /* 最近使用顺序：末尾最新；容量很小，Vec 足够。 */
    order: Vec<PathBuf>,
}

impl CodeGraphCache {
    fn get(&mut self, key: &Path) -> Option<Arc<codegraph::ProjectCodeGraphCache>> {
        let value = self.entries.get(key).cloned()?;
        self.touch(key);
        Some(value)
    }

    fn touch(&mut self, key: &Path) {
        if let Some(pos) = self.order.iter().position(|stored| stored == key) {
            let stored = self.order.remove(pos);
            self.order.push(stored);
        }
    }

    fn insert(&mut self, key: PathBuf, value: Arc<codegraph::ProjectCodeGraphCache>) {
        if self.entries.insert(key.clone(), value).is_some() {
            self.touch(&key);
        } else {
            self.order.push(key);
        }
        while self.order.len() > CODEGRAPH_CACHE_CAP {
            let oldest = self.order.remove(0);
            self.entries.remove(&oldest);
        }
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
    }
}

#[derive(Default)]
struct ProjectsCache {
    discovered: Vec<PathBuf>,
    generated_at: Option<Instant>,
    /* 每次失效 +1：发现期间 config 变更时，旧结果不得写回。 */
    epoch: u64,
}

/* 略大于 watcher 的重新发现周期（watch::REDISCOVER，60s）：正常由 watcher 续期，
命令路径只在首次、失效后或 watcher 不可用时才自己扫 roots。 */
const PROJECTS_CACHE_TTL: Duration = Duration::from_secs(90);

#[derive(Default)]
struct RuntimeStore {
    sessions: SessionRegistry,
    actions: HashMap<String, ActionRecord>,
    focus_key: Option<String>,
    /* 完成迁移生命周期：上次扫描到的真实 task status（key = '项目::任务id'），
    canonical 事实源，只记录任务真实状态，不伪造。 */
    task_statuses: HashMap<String, String>,
    /* 待 emit 的完成迁移事件（仅真实 unfinished -> completed/done 一次） */
    pending_completions: Vec<TaskCompletedEvent>,
    /* 上次已 emit 的快照指纹：无变化时不重复 emit agent-state-changed，
    避免 10s reconcile 等定时触发造成无谓的 IPC + 前端 render。 */
    last_emitted_fingerprint: Option<String>,
    /* 最近一次 coordinator flush 构建的快照缓存：get_runtime_snapshot 读它而非直接
    build，避免与 coordinator 并发扫描 / 旧快照覆盖新状态。首次（缓存空）由调用方直建。 */
    last_snapshot: Option<RuntimeSnapshot>,
}

impl RuntimeStore {
    /* 是否存在仅因时间流逝就会改变快照的状态：存活会话或未过期的 action。 */
    fn has_expiring_state(&self, now: i64) -> bool {
        !self.sessions.is_empty() || self.actions.values().any(|record| record.is_fresh(now))
    }
}

/* 文件变化后重建 runtime 快照（完成迁移检测依赖它），经 coordinator 去抖串行。 */
pub(crate) fn request_runtime_flush(app: &AppHandle) {
    app.state::<AppState>().runtime_coord.request();
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct TaskCompletedEvent {
    project: String,
    task_id: String,
    completed_at: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeSnapshot {
    pub tasks: Vec<TaskRuntimeView>,
    pub project_activities: Vec<AgentRuntime>,
    pub errors: Vec<String>,
    pub focus_key: Option<String>,
    pub generated_at: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct HookTasksChangedEvent {
    dynamic_project_added: bool,
    action: Option<TrellisAction>,
    project: Option<String>,
}

// ---------- 输出结构 ----------

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ConfigOut {
    roots: Vec<String>,
    always_on_top: bool,
    configured: bool,
    /* WSL 观察仅 Windows。非 Windows 恒为 false / None，前端不渲染该段。 */
    wsl_supported: bool,
    wsl_distro: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RootsOut {
    roots: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TasksPayload {
    version: String,
    tasks: Vec<scan::Task>,
    errors: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ArchivedPayload {
    /* archive 独立 version（archive 内最大 mtime），不参与活跃任务的 version 比对 */
    version: String,
    tasks: Vec<scan::Task>,
    errors: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DocOut {
    name: String,  // 文件名（research 内为 research/xx.md）
    label: String, // 展示标签：PRD / DESIGN / IMPLEMENT / 报告 N / 调研·xx / 文件名
    content: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TaskDetail {
    #[serde(flatten)]
    task: scan::Task,
    docs: Vec<DocOut>,
}

// ---------- 任务关联视图 ----------

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TaskRelation {
    id: String,
    dir: String,
    title: String,
    status: String,
    phase: scan::Phase,
    priority: Option<String>,
    dev_type: Option<String>,
    scope: Option<String>,
    parent: Option<String>,
    children: Vec<String>,
    spec_refs: Vec<String>,
    file_refs: Vec<String>,
    prd_refs: Vec<String>,
    subtasks: Vec<scan::Subtask>,
    sessions: Vec<scan::SessionInfo>,
    progress: f64,
    kind: String,
    archived: bool,
    workflow: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SpecGroup {
    path: String,
    count: usize,
    task_ids: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PrdGroup {
    // 被引用的任务 id（官方 FAQ Q25 跨任务内容引用）
    ref_task_id: String,
    // 引用它的任务 id 列表
    task_ids: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RelationsPayload {
    tasks: Vec<TaskRelation>,
    spec_groups: Vec<SpecGroup>,
    prd_groups: Vec<PrdGroup>,
}

// 项目规范地图条目：规范路径、显示名、分类、填写状态、被引用次数、正文、约束路径规则
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SpecOut {
    pub path: String,
    pub name: String,
    pub category: String,
    pub filled: bool,
    pub line_count: usize,
    pub referenced_by: usize,
    pub content: String,
    pub paths: Vec<String>,
}

// ---------- 辅助 ----------

fn expand(p: &str) -> PathBuf {
    config::expand_home(p)
}

pub(crate) fn discover_all(cfg: &AppConfig) -> Vec<PathBuf> {
    let mut out = discover_all_roots(cfg);
    let mut seen: std::collections::HashSet<PathBuf> = out.iter().cloned().collect();
    for project in &cfg.dynamic_projects {
        let dir = expand(project);
        // 路径比较用大小写不敏感（Windows 文件系统）；去重用 os 原生 PathBuf
        let dup = seen.iter().any(|seen_path| {
            crate::platform::path_eq_ignore_case(
                &seen_path.to_string_lossy(),
                &dir.to_string_lossy(),
            )
        });
        if dir.join(".trellis").join("tasks").is_dir() && !dup {
            seen.insert(dir.clone());
            out.push(dir);
        }
    }
    out
}

/* 带 TTL 的项目发现缓存：发现要遍历 roots 下 3 层目录，单个大仓库就可能要几十毫秒，
而 refresh 会连续调用多个命令。命中时只确认项目目录仍存在，已删除的项目立即消失。 */
fn cached_discover_all(state: &AppState) -> Vec<PathBuf> {
    let cached = {
        let cache = lock_or_recover(&state.projects_cache);
        cache
            .generated_at
            .filter(|at| at.elapsed() < PROJECTS_CACHE_TTL)
            .map(|_| cache.discovered.clone())
    };
    match cached {
        Some(mut projects) => {
            projects.retain(|dir| scan::is_trellis_project(dir));
            projects
        }
        None => refresh_discovered_projects(state),
    }
}

/* 无条件重新发现项目并写回缓存（watcher 周期任务、用户手动刷新）。
扫盘期间不持有 config 锁，避免阻塞主线程上的同步命令。 */
pub(crate) fn refresh_discovered_projects(state: &AppState) -> Vec<PathBuf> {
    let epoch = lock_or_recover(&state.projects_cache).epoch;
    let cfg = lock_or_recover(&state.config).clone();
    let discovered = discover_all(&cfg);
    let mut cache = lock_or_recover(&state.projects_cache);
    if cache.epoch == epoch {
        cache.discovered = discovered.clone();
        cache.generated_at = Some(Instant::now());
    }
    discovered
}

fn invalidate_projects_cache(state: &AppState) {
    let mut cache = lock_or_recover(&state.projects_cache);
    cache.generated_at = None;
    cache.epoch += 1;
}

fn project_dir_for_path(path: &Path) -> Option<PathBuf> {
    let mut current = if path.is_dir() {
        path.to_path_buf()
    } else {
        path.parent()?.to_path_buf()
    };
    loop {
        if current.join(".trellis").join("tasks").is_dir() {
            return Some(platform::normalize_path(&current));
        }
        if !current.pop() {
            return None;
        }
    }
}

/* Hook 发现的项目不受 roots 限制，但仍必须是真正的 Trellis 项目目录。 */
fn register_dynamic_project(state: &AppState, path: &str) -> Option<(PathBuf, bool)> {
    let project = project_dir_for_path(Path::new(path))?;
    /* 高频路径（每个工具调用一次 hook）：已知项目不必重新扫 roots。 */
    if contains_project(&cached_discover_all(state), &project) {
        return Some((project, false));
    }
    let mut cfg = lock_or_recover(&state.config);
    /* A root can itself be a Trellis project. In that case the scanner
    intentionally stops descending, so a child project must still be
    registered when a hook proves that it is active. */
    if is_discovered_project(&cfg, &project) {
        return Some((project, false));
    }
    if cfg
        .dynamic_projects
        .iter()
        .map(|stored| expand(stored))
        .any(|stored| {
            crate::platform::path_eq_ignore_case(
                &stored.to_string_lossy(),
                &project.to_string_lossy(),
            )
        })
    {
        return Some((project, false));
    }
    let stored = platform::strip_device_prefix(&project.to_string_lossy());
    cfg.dynamic_projects.push(stored);
    let snapshot = cfg.clone();
    drop(cfg);
    if let Err(error) = config::save(&snapshot) {
        eprintln!("[projects] Failed to save dynamic projects: {error}");
    } else {
        invalidate_projects_cache(state);
    }
    Some((project, true))
}

fn discover_all_roots(cfg: &AppConfig) -> Vec<PathBuf> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for root in &cfg.roots {
        for dir in scan::discover_projects(&expand(root), 3) {
            if seen.insert(dir.clone()) {
                out.push(dir);
            }
        }
    }
    out
}

fn is_discovered_project(cfg: &AppConfig, project: &Path) -> bool {
    contains_project(&discover_all_roots(cfg), project)
}

fn contains_project(projects: &[PathBuf], project: &Path) -> bool {
    projects.iter().any(|found| {
        crate::platform::path_eq_ignore_case(&found.to_string_lossy(), &project.to_string_lossy())
    })
}

// 允许访问 roots 扫描到的项目，以及 Hook 已发现的动态项目。
fn is_allowed_project(state: &AppState, project: &str) -> bool {
    let target = expand(project);
    cached_discover_all(state).contains(&target)
}

fn save_state(state: &AppState) -> Result<(), String> {
    let cfg = lock_or_recover(&state.config).clone();
    /* Config mutations are already committed in memory; invalidate before disk I/O can fail. */
    invalidate_codegraph_cache(state);
    config::save(&cfg)?;
    invalidate_projects_cache(state);
    Ok(())
}

/* roots/config 变化：清空 codegraph 缓存并递增代际，让在途构建结果自动作废。 */
fn invalidate_codegraph_cache(state: &AppState) {
    state.codegraph_epoch.fetch_add(1, Ordering::SeqCst);
    lock_or_recover(&state.codegraph_cache).clear();
}

/* 仅当构建期间没有发生 invalidation 时才写回，避免旧图覆盖新配置下的缓存。 */
fn store_codegraph_cache(
    state: &AppState,
    epoch: u64,
    project_dir: PathBuf,
    value: Arc<codegraph::ProjectCodeGraphCache>,
) -> bool {
    if state.codegraph_epoch.load(Ordering::SeqCst) != epoch {
        return false;
    }
    let mut cache = lock_or_recover(&state.codegraph_cache);
    if state.codegraph_epoch.load(Ordering::SeqCst) != epoch {
        return false;
    }
    cache.insert(project_dir, value);
    true
}

fn now_seconds() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or_default()
}

// 按平台候选探测可用的 Python 命令（对齐上游 init.ts 的 PYTHON_CANDIDATES）。
// 返回可执行的命令；全部探测失败时退回第一个候选（由调用方拿到 Command 错误）。
fn resolve_python_command() -> &'static str {
    for candidate in platform::python_candidates() {
        if candidate == "py -3" {
            // py 启动器需带参数探测，这里仅检查命令存在
            if std::process::Command::new("py")
                .arg("-3")
                .arg("--version")
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false)
            {
                return candidate;
            }
            continue;
        }
        if std::process::Command::new(candidate)
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
        {
            return candidate;
        }
    }
    // 全部失败：退回平台默认，让 Command 的 spawn 错误自然暴露给调用方
    platform::python_candidates()[0]
}

fn task_key(project: &str, task_id: &str) -> String {
    format!("{project}::{task_id}")
}

fn is_done_status(status: &str) -> bool {
    matches!(status, "completed" | "done")
}

/* 完成迁移判定：仅「上次已知状态存在且非完成、本次为完成」的真实迁移返回 true。
初次扫描（prev=None）、无变化、completed->completed、blocked->blocked 均不迁移。 */
fn is_completion_transition(prev: Option<&str>, cur: &str) -> bool {
    match prev {
        Some(prev) => !is_done_status(prev) && is_done_status(cur),
        None => false,
    }
}

fn build_runtime_snapshot(state: &AppState) -> RuntimeSnapshot {
    let now = now_seconds();
    let projects = cached_discover_all(state);
    let mut runtime = lock_or_recover(&state.runtime);
    runtime.sessions.prune(now);
    let mut views = Vec::new();
    let mut activities = Vec::new();
    let mut errors = Vec::new();
    for project_dir in projects {
        let project = platform::strip_device_prefix(&project_dir.to_string_lossy());
        let (tasks, task_errors) = scan::scan_tasks(&project_dir);
        errors.extend(task_errors);
        for task in tasks {
            let key = task_key(&project, &task.id);
            /* 完成迁移 reducer：仅 unfinished -> completed/done 的真实迁移记入 pending。
            初次扫描（无上次记录）、无变化、重复 completed 均不生成。 */
            let prev_status = runtime.task_statuses.get(&key).cloned();
            if is_completion_transition(prev_status.as_deref(), &task.status) {
                runtime.pending_completions.push(TaskCompletedEvent {
                    project: project.clone(),
                    task_id: task.id.clone(),
                    completed_at: task
                        .completed_at
                        .as_deref()
                        .and_then(|s| s.parse::<i64>().ok())
                        .unwrap_or(now),
                });
            }
            runtime.task_statuses.insert(key, task.status.clone());
            let session = runtime
                .sessions
                .latest_for_task(&project, &task.id)
                .or_else(|| runtime.sessions.latest_for_task(&project, &task.dir));
            let action = runtime
                .actions
                .get(&task_key(&project, &task.id))
                .and_then(|r| r.is_fresh(now).then_some(r.action))
                .or_else(|| {
                    runtime
                        .actions
                        .get(&task_key(&project, &task.dir))
                        .and_then(|r| r.is_fresh(now).then_some(r.action))
                });
            let mut view = focus::fuse_task(&task, session, action);
            view.project = project.clone();
            views.push(view);
        }
    }
    activities.extend(runtime.sessions.all_activity());
    let previous = runtime.focus_key.as_deref();
    let next_focus = focus::choose_focus(&views, previous, now);
    runtime.focus_key = next_focus.clone();
    RuntimeSnapshot {
        tasks: views,
        project_activities: activities,
        errors,
        focus_key: next_focus,
        generated_at: now,
    }
}

/* 快照语义指纹：反映「前端可见状态」是否变化。覆盖所有实际展示字段——
任务级（phase/displayState/attention/confidence/action/activity/lastChangedAt/
agent 状态与工具）+ 项目级活动 + 焦点。任务集/项目变化会改变指纹（key 含 project）。
缺字段会导致该字段变化时前端不重渲染（活动/阶段展示卡住）。 */
fn snapshot_fingerprint(snapshot: &RuntimeSnapshot) -> String {
    let mut tasks: Vec<String> = snapshot
        .tasks
        .iter()
        .map(|v| {
            let agent = v.agent.as_ref();
            let tool_input = agent
                .and_then(|a| a.tool_input.as_ref())
                .and_then(|t| serde_json::to_string(t).ok())
                .unwrap_or_default();
            format!(
                "{}:{}:{:?}:{:?}:{:?}:{:?}:{:?}:{:?}:{:?}:{:?}:{}:{}:{}:{:?}:{:?}:{}",
                v.project,
                v.task_id.as_deref().unwrap_or(""),
                v.phase,
                v.display_state,
                v.attention,
                v.confidence,
                v.action,
                agent.map(|a| &a.state),
                v.activity.as_deref().unwrap_or(""),
                v.last_changed_at,
                agent.map(|a| a.agent_kind.as_str()).unwrap_or(""),
                agent
                    .map(|a| a.tool_name.as_deref().unwrap_or(""))
                    .unwrap_or(""),
                agent.map(|a| a.event_name.as_str()).unwrap_or(""),
                agent.map(|a| &a.waiting_reason),
                agent
                    .and_then(|a| a.tool_input.as_ref())
                    .map(|_| tool_input.as_str()),
                agent.map(|a| a.updated_at).unwrap_or(0)
            )
        })
        .collect();
    tasks.sort();
    let mut activities: Vec<String> = snapshot
        .project_activities
        .iter()
        .map(|a| {
            let tool_input = a
                .tool_input
                .as_ref()
                .and_then(|t| serde_json::to_string(t).ok())
                .unwrap_or_default();
            format!(
                "{}:{}:{:?}:{}:{}:{}:{}:{}:{:?}:{:?}",
                a.project,
                a.session_id,
                a.state,
                a.agent_kind.as_str(),
                a.tool_name.as_deref().unwrap_or(""),
                a.activity.as_deref().unwrap_or(""),
                a.event_name.as_str(),
                a.updated_at,
                a.waiting_reason,
                a.tool_input.as_ref().map(|_| tool_input.as_str())
            )
        })
        .collect();
    /* project_activities 来自 HashMap，顺序不稳定；排序保证指纹在无真实变化时稳定。 */
    activities.sort();
    format!(
        "{}|{:?}|{:?}",
        snapshot.focus_key.as_deref().unwrap_or(""),
        tasks,
        activities
    )
}

/* 单一 flush 路径：build(reduce) + 条件 emit snapshot/completions。
reducer 副作用（task_statuses / pending_completions 写入）在 build_runtime_snapshot 内完成；
此处只负责按序 emit。顺序不变量：focus-task-changed → agent-state-changed → task-completed。
所有 flush 必须经 RuntimeCoordinator 串行，避免并发 build 交错扫描 / 快照顺序反转。
「无变化不重渲染」：指纹未变且无 pending 时跳过 emit，避免 10s reconcile 等定时触发
造成无谓的 IPC + 前端 render。pending_completions 非空时必须 emit（completion 事件是
前端唯一一次性触发入口，不可因「快照未变」被跳过）。 */
fn flush_snapshot(app: &AppHandle) {
    let state = app.state::<AppState>();
    let previous = lock_or_recover(&state.runtime).focus_key.clone();
    let snapshot = build_runtime_snapshot(&state);
    /* 缓存最近构建的快照：get_runtime_snapshot 读缓存而非直接 build，避免并发扫描 */
    lock_or_recover(&state.runtime).last_snapshot = Some(snapshot.clone());
    let fp = snapshot_fingerprint(&snapshot);
    let (completions, unchanged) = {
        let mut runtime = lock_or_recover(&state.runtime);
        let unchanged = runtime.last_emitted_fingerprint.as_deref() == Some(fp.as_str())
            && runtime.pending_completions.is_empty();
        (std::mem::take(&mut runtime.pending_completions), unchanged)
    };
    if unchanged {
        return;
    }
    if previous != snapshot.focus_key {
        let _ = app.emit("focus-task-changed", &snapshot.focus_key);
    }
    let _ = app.emit("agent-state-changed", &snapshot);
    lock_or_recover(&state.runtime).last_emitted_fingerprint = Some(fp);
    for completed in completions {
        let _ = app.emit("task-completed", &completed);
    }
}

/* RuntimeCoordinator：runtime 快照 build/flush 的唯一入口，trailing debounce + 串行。
- 触发源（hook 事件、10s reconcile、get_runtime_snapshot）都调用 request()，经
  channel 信号唤醒调度线程；
- 调度线程对信号做 trailing debounce（窗口内新信号重置计时），窗口结束执行一次
  flush_snapshot；单线程串行保证并发触发不会交错扫描或颠倒快照顺序。 */
struct RuntimeCoordinator {
    tx: std::sync::mpsc::Sender<()>,
}

const RUNTIME_DEBOUNCE_MS: u64 = 250;

impl RuntimeCoordinator {
    /* 仅建 channel、不 spawn 线程：供测试无 AppHandle 时构造。 */
    #[cfg(test)]
    fn new() -> Self {
        let (tx, _rx) = std::sync::mpsc::channel::<()>();
        RuntimeCoordinator { tx }
    }

    /* 启动调度线程（生产路径）：trailing debounce + 单线程串行。 */
    fn spawn(app: AppHandle) -> Self {
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let coord = RuntimeCoordinator { tx };
        std::thread::spawn(move || {
            loop {
                /* 等待至少一个触发信号；上游全部断开则退出。 */
                if rx.recv().is_err() {
                    return;
                }
                /* trailing debounce：继续收，直到 debounce 窗口内无新信号。 */
                loop {
                    match rx.recv_timeout(std::time::Duration::from_millis(RUNTIME_DEBOUNCE_MS)) {
                        Ok(()) => continue,
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => break,
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
                flush_snapshot(&app);
            }
        });
        coord
    }

    fn request(&self) {
        /* 发送失败（线程已退出）时静默降级：flush 不可用比阻塞更安全。 */
        let _ = self.tx.send(());
    }
}

fn apply_hook_events<I>(app: &AppHandle, events: I)
where
    I: IntoIterator<Item = HookEvent>,
{
    let state = app.state::<AppState>();
    let mut dynamic_project_added = false;
    let mut refresh_action = None;
    let mut project_hint = None;
    let mut prepared_events = Vec::new();
    for mut event in events {
        /* 全局 Hook 会收到所有 Agent 项目的事件，只接收真正的 Trellis 项目。 */
        let Some((project, added)) = register_dynamic_project(&state, &event.project) else {
            continue;
        };
        event.project = platform::strip_device_prefix(&project.to_string_lossy());
        dynamic_project_added |= added;
        if event.action == Some(TrellisAction::Create) || project_hint.is_none() {
            project_hint = Some(event.project.clone());
        }
        if event.action == Some(TrellisAction::Create) || refresh_action.is_none() {
            refresh_action = event.action;
        }
        prepared_events.push(event);
    }
    if prepared_events.is_empty() {
        return;
    }
    {
        let mut runtime = lock_or_recover(&state.runtime);
        for event in prepared_events {
            let project = event.project.clone();
            let session_id = event.session_id.clone();
            let event_task_id = event.task_id.clone();
            let action = event.action;
            let timestamp = event.timestamp;
            if !runtime.sessions.apply(event) {
                continue;
            }
            let task_id = event_task_id.or_else(|| {
                runtime
                    .sessions
                    .task_id_for_session(&session_id)
                    .map(str::to_owned)
            });
            if let (Some(task_id), Some(action)) = (task_id.as_deref(), action) {
                let key = task_key(&project, task_id);
                let should_update = runtime
                    .actions
                    .get(&key)
                    .map(|record| timestamp >= record.updated_at)
                    .unwrap_or(true);
                if should_update {
                    runtime.actions.insert(
                        key,
                        ActionRecord {
                            action,
                            updated_at: timestamp,
                        },
                    );
                }
            }
        }
    }
    /* hook 事件经 coordinator 串行 flush：debounce 内多个事件只 build/flush 一次，
    避免每次 hook 立即全项目 scan。hook-tasks-changed 同步 emit（前端 refresh 走 coordinator）。 */
    state.runtime_coord.request();
    if dynamic_project_added || refresh_action.is_some() {
        let _ = app.emit(
            "hook-tasks-changed",
            HookTasksChangedEvent {
                dynamic_project_added,
                action: refresh_action,
                project: project_hint,
            },
        );
    }
}

fn apply_hook_event(app: &AppHandle, event: HookEvent) {
    apply_hook_events(app, std::iter::once(event));
}

fn drain_runtime_queue(app: &AppHandle) {
    let events = ipc::drain_queue(&config::inbox_dir());
    if !events.is_empty() {
        apply_hook_events(app, events);
    }
}

fn start_runtime_workers(app: &AppHandle) {
    let socket = config::socket_path();
    let app_for_socket = app.clone();
    ipc::start_server(&socket, move |event| {
        let app = app_for_socket.clone();
        tauri::async_runtime::spawn(async move {
            apply_hook_event(&app, event);
        });
    });

    let app_for_queue = app.clone();
    std::thread::spawn(move || loop {
        drain_runtime_queue(&app_for_queue);
        std::thread::sleep(std::time::Duration::from_millis(250));
    });

    /* 10s reconcile：覆盖 session 过期 → Stale/Idle 等无文件、无 hook 的状态迁移。
    经 coordinator 串行 flush（不与 hook 事件并发）。没有会随时间过期的状态时跳过：
    文件变化由 watcher、hook 事件由 apply_hook_events 各自触发 flush。 */
    let app_for_timer = app.clone();
    std::thread::spawn(move || {
        /* 首个周期必定 flush：记录各任务的初始状态，之后的完成迁移才能被识别。 */
        let mut was_live = true;
        loop {
            std::thread::sleep(std::time::Duration::from_secs(10));
            let state = app_for_timer.state::<AppState>();
            let live = lock_or_recover(&state.runtime).has_expiring_state(now_seconds());
            /* 过期后再 flush 一次，让「已消失」的状态也传达到快照。 */
            if live || was_live {
                state.runtime_coord.request();
            }
            was_live = live;
        }
    });
}

#[tauri::command]
async fn get_runtime_snapshot(app: AppHandle) -> Result<RuntimeSnapshot, String> {
    run_blocking(app, move |state| {
        /* 读 coordinator 最近 flush 的缓存快照，而非直接 build：
        - 有缓存：返回（可能旧 250ms，但由事件/10s reconcile 补齐），并触发一次 coordinator
          request 保持新鲜（异步，不阻塞本命令，避免与 flush 并发 build）；
        - 无缓存（首次启动）：直接 build 一次初始化（reducer 副作用幂等，仅初始化）。
        这保证所有「有事件活动」期间的 build 都经 coordinator 串行，消除重复扫描和
        旧快照覆盖新状态。 */
        let cached = lock_or_recover(&state.runtime).last_snapshot.clone();
        Ok(match cached {
            Some(snapshot) => {
                state.runtime_coord.request();
                snapshot
            }
            None => {
                let snapshot = build_runtime_snapshot(state);
                lock_or_recover(&state.runtime).last_snapshot = Some(snapshot.clone());
                snapshot
            }
        })
    })
    .await
}

#[tauri::command]
fn get_hook_statuses() -> Result<Vec<hook_install::HookStatus>, String> {
    hook_install::statuses()
}

#[tauri::command]
fn configure_hook(agent: String, enabled: bool) -> Result<hook_install::HookStatus, String> {
    let agent = agent.to_ascii_lowercase();
    hook_install::install_hooks(&agent, !enabled)?;
    hook_install::status(&agent)
}

// ---------- 命令 ----------

#[tauri::command]
fn get_config(state: State<AppState>) -> ConfigOut {
    let cfg = lock_or_recover(&state.config);
    ConfigOut {
        configured: cfg.initialized || !cfg.roots.is_empty() || !cfg.dynamic_projects.is_empty(),
        roots: cfg.roots.clone(),
        always_on_top: cfg.always_on_top,
        wsl_supported: cfg!(windows),
        wsl_distro: if cfg!(windows) {
            cfg.wsl_distro.clone()
        } else {
            None
        },
    }
}

/* WSL 观察模式配置：检测可用发行版 + 返回当前已配置的发行版（None = 未启用）。 */
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct WslInfo {
    supported: bool,
    distros: Vec<String>,
    current: Option<String>,
}

#[tauri::command]
fn get_wsl_info(state: State<AppState>) -> WslInfo {
    if !cfg!(windows) {
        return WslInfo {
            supported: false,
            distros: Vec::new(),
            current: None,
        };
    }
    let current = lock_or_recover(&state.config).wsl_distro.clone();
    WslInfo {
        supported: true,
        distros: crate::platform::detect_wsl_distros(),
        current,
    }
}

#[tauri::command]
fn set_wsl_distro(state: State<AppState>, distro: Option<String>) -> Result<(), String> {
    if !cfg!(windows) {
        return Err("WSL observation mode is only supported on Windows".into());
    }
    let distro = distro
        .filter(|d| !d.trim().is_empty())
        .map(|d| d.trim().to_string());
    lock_or_recover(&state.config).wsl_distro = distro;
    save_state(&state)
}

#[tauri::command]
fn complete_setup(state: State<AppState>) -> Result<(), String> {
    let mut cfg = lock_or_recover(&state.config);
    cfg.initialized = true;
    drop(cfg);
    save_state(&state)
}

// 必须 async：同步命令跑在主线程，blocking 弹窗会冻住整个应用
#[tauri::command]
async fn pick_folder(app: AppHandle) -> Option<String> {
    use tauri_plugin_dialog::DialogExt;
    let (tx, rx) = std::sync::mpsc::channel();
    app.dialog().file().pick_folder(move |p| {
        let _ = tx.send(p);
    });
    rx.recv().ok().flatten().map(|p| p.to_string())
}

#[tauri::command]
fn add_root(state: State<AppState>, path: String) -> Result<RootsOut, String> {
    add_root_to_state(&state, &path)
}

/* 可单测的 roots 变更核心：新增 root 后失效项目发现缓存与 codegraph 缓存。 */
fn add_root_to_state(state: &AppState, path: &str) -> Result<RootsOut, String> {
    let dir = expand(path);
    if !dir.is_dir() {
        return Err("Directory does not exist or is not readable".into());
    }
    let canonical = platform::strip_device_prefix(&dir.to_string_lossy());
    let mut cfg = lock_or_recover(&state.config);
    cfg.initialized = true;
    if !cfg.roots.contains(&canonical) {
        cfg.roots.push(canonical);
    }
    let roots = cfg.roots.clone();
    drop(cfg);
    save_state(state)?;
    Ok(RootsOut { roots })
}

#[tauri::command]
fn remove_root(state: State<AppState>, path: String) -> Result<RootsOut, String> {
    remove_root_from_state(&state, &path)
}

/* 移除 root：清空 codegraph（该 root 下的项目可能已不可访问），并作废在途构建。 */
fn remove_root_from_state(state: &AppState, path: &str) -> Result<RootsOut, String> {
    let mut cfg = lock_or_recover(&state.config);
    cfg.roots.retain(|r| r != path);
    let roots = cfg.roots.clone();
    drop(cfg);
    save_state(state)?;
    Ok(RootsOut { roots })
}

/* 当前应用版本（更新检查用）。来自 Cargo.toml version，编译时注入。 */
#[tauri::command]
fn get_version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}

/* 用系统默认浏览器打开 URL（跨平台：macOS open / Windows start / Linux xdg-open）。 */
#[tauri::command]
fn open_url(url: String) -> Result<(), String> {
    open::that(&url).map_err(|error| format!("Failed to open URL: {error}"))
}

/* 同步命令跑在主线程，扫盘会冻住窗口：所有扫描类命令都经此移到 blocking 线程池。
注意：命令因此可能乱序返回，前端必须丢弃过期响应（见 createRequestGuard）。 */
async fn run_blocking<T, F>(app: AppHandle, work: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce(&AppState) -> Result<T, String> + Send + 'static,
{
    tauri::async_runtime::spawn_blocking(move || work(&app.state::<AppState>()))
        .await
        .map_err(|e| format!("Scan worker failed: {e}"))?
}

/* rediscover=true（用户手动刷新）：绕过项目发现缓存，新建的项目立即可见。 */
#[tauri::command]
async fn list_projects(
    app: AppHandle,
    rediscover: Option<bool>,
) -> Result<Vec<scan::ProjectInfo>, String> {
    run_blocking(app, move |state| {
        let projects = if rediscover.unwrap_or(false) {
            refresh_discovered_projects(state)
        } else {
            cached_discover_all(state)
        };
        Ok(projects.iter().map(|dir| scan::project_info(dir)).collect())
    })
    .await
}

#[tauri::command]
async fn list_tasks(app: AppHandle, project: String) -> Result<TasksPayload, String> {
    run_blocking(app, move |state| {
        if !is_allowed_project(state, &project) {
            return Err("Project not found in scanned directories".into());
        }
        /* 默认只扫活跃任务：常规轮询不碰 archive/，避免全项目扫描被归档目录拖慢。
        已归档任务由 list_archived 懒加载（前端勾选「显示已归档」/聚焦归档任务时调用）。 */
        let (tasks, errors) = scan::scan_tasks(&expand(&project));
        Ok(TasksPayload {
            version: scan::tasks_version(&tasks),
            tasks,
            errors,
        })
    })
    .await
}

/* 归档任务懒加载：只扫 archive/，返回独立 archivedVersion。
前端合并回同一 project bucket 时，不得用 archivedVersion 覆盖活跃任务的 version。 */
#[tauri::command]
async fn list_archived(app: AppHandle, project: String) -> Result<ArchivedPayload, String> {
    run_blocking(app, move |state| {
        if !is_allowed_project(state, &project) {
            return Err("Project not found in scanned directories".into());
        }
        let (tasks, errors) = scan::scan_archived(&expand(&project));
        Ok(ArchivedPayload {
            version: scan::tasks_version(&tasks),
            tasks,
            errors,
        })
    })
    .await
}

/* 任务关联视图数据：每个任务的 spec 引用 + dev_type/scope + 父子，以及被 ≥2 个
活跃任务引用的共享 spec（共享地盘）。只统计活跃任务，归档不参与，避免过期 spec 污染。 */
#[tauri::command]
async fn list_relations(app: AppHandle, project: String) -> Result<RelationsPayload, String> {
    run_blocking(app, move |state| {
        if !is_allowed_project(state, &project) {
            return Err("Project not found in scanned directories".into());
        }
        /* 关联视图纳入归档任务（spec 共享 / 父子 / 内容树都覆盖归档），
        归档任务的 spec_refs 可能引用已归档的 spec，但正是历史「地盘」的真实痕迹。
        归档任务用 archived + dir 标记，前端 keyOf 用 dir 区分身份。 */
        let (tasks, _) = scan::scan_tasks_with_archived(&expand(&project));
        let task_relations: Vec<TaskRelation> = tasks
            .iter()
            .map(|t| TaskRelation {
                id: t.id.clone(),
                dir: t.dir.clone(),
                title: t.title.clone(),
                status: t.status.clone(),
                phase: t.phase.clone(),
                priority: Some(t.priority.clone()),
                dev_type: t.dev_type.clone(),
                scope: t.scope.clone(),
                parent: t.parent.clone(),
                children: t.children.clone(),
                spec_refs: t.spec_refs.clone(),
                file_refs: t.file_refs.clone(),
                prd_refs: t.prd_refs.clone(),
                subtasks: t.subtasks.clone(),
                sessions: t.sessions.clone(),
                progress: t.progress,
                kind: t.kind.clone(),
                archived: t.archived,
                workflow: t.workflow.clone(),
            })
            .collect();
        let spec_groups = compute_spec_groups(&task_relations);
        let prd_groups = compute_prd_groups(&task_relations);
        Ok(RelationsPayload {
            tasks: task_relations,
            spec_groups,
            prd_groups,
        })
    })
    .await
}

async fn get_or_build_codegraph(
    state: &State<'_, AppState>,
    project_dir: PathBuf,
    force_refresh: bool,
) -> Result<Arc<codegraph::ProjectCodeGraphCache>, String> {
    let epoch = state.codegraph_epoch.load(Ordering::SeqCst);
    let existing = if force_refresh {
        None
    } else {
        lock_or_recover(&state.codegraph_cache).get(&project_dir)
    };

    let build_dir = project_dir.clone();
    let refreshed = tauri::async_runtime::spawn_blocking(move || {
        codegraph::build_or_refresh_cache(&build_dir, existing.as_deref())
    })
    .await
    .map_err(|e| format!("CodeGraph worker failed: {e}"))?;

    let refreshed = Arc::new(refreshed);
    store_codegraph_cache(state, epoch, project_dir, refreshed.clone());
    Ok(refreshed)
}

#[tauri::command]
async fn get_code_graph(
    state: State<'_, AppState>,
    project: String,
    mode: Option<String>,
    focus_node: Option<String>,
    task_id: Option<String>,
    hops: Option<usize>,
    max_nodes: Option<usize>,
    include_co_change: Option<bool>,
    force_refresh: Option<bool>,
) -> Result<codegraph::ScopedCodeGraphPayload, String> {
    if !is_allowed_project(&state, &project) {
        return Err("Project not found in scanned directories".into());
    }
    let project_dir = expand(&project);
    let built = get_or_build_codegraph(&state, project_dir, force_refresh.unwrap_or(false)).await?;
    Ok(codegraph::slice_scoped_graph(
        &built,
        mode.as_deref().unwrap_or("architecture"),
        focus_node.as_deref(),
        task_id.as_deref(),
        hops.unwrap_or(1),
        max_nodes.unwrap_or(codegraph::DEFAULT_MAX_NODES),
        include_co_change.unwrap_or(true),
    ))
}

#[tauri::command]
async fn search_code_symbols(
    state: State<'_, AppState>,
    project: String,
    query: String,
    limit: Option<usize>,
) -> Result<Vec<codegraph::CodeSearchMatch>, String> {
    if !is_allowed_project(&state, &project) {
        return Err("Project not found in scanned directories".into());
    }
    let project_dir = expand(&project);
    let built = get_or_build_codegraph(&state, project_dir, false).await?;
    let mut matches = codegraph::search_symbols(&built, &query);
    if let Some(lim) = limit {
        matches.truncate(lim.clamp(1, 50));
    }
    Ok(matches)
}

/* 有效行数（非空、非注释、非模板占位）：填写状态阈值判断用。 */
fn count_spec_real_lines(content: &str) -> usize {
    content
        .lines()
        .filter(|l| {
            let t = l.trim();
            !t.is_empty()
                && !t.starts_with("<!--")
                && !t.contains("To be filled")
                && !t.contains("To fill")
        })
        .count()
}

/* 扫描 .trellis/spec/。include_content=false 时 content 置空（只返回元数据）；
query 非空时按 name/category/content 大小写不敏感过滤（对齐前端搜索）。
逐文件读取并在过滤后立即丢弃正文，避免 listing 时把全部规范内容常驻内存。 */
fn scan_specs_in_root_filtered(
    spec_root: &Path,
    include_content: bool,
    query: Option<&str>,
) -> Vec<SpecOut> {
    let needle = query
        .map(str::trim)
        .filter(|q| !q.is_empty())
        .map(|q| q.to_lowercase());
    let mut specs = Vec::new();
    {
        let mut push_spec = |rel_path: String, name: String, category: String, content: String| {
            let matches = needle.as_ref().is_none_or(|needle| {
                name.to_lowercase().contains(needle)
                    || category.to_lowercase().contains(needle)
                    || content.to_lowercase().contains(needle)
            });
            if !matches {
                return;
            }
            let real_lines = count_spec_real_lines(&content);
            let paths = crate::scan::extract_spec_paths(&content);
            specs.push(SpecOut {
                path: rel_path,
                name,
                category,
                filled: real_lines >= 40,
                line_count: real_lines,
                referenced_by: 0,
                content: if include_content {
                    content
                } else {
                    String::new()
                },
                paths,
            });
        };
        if let Ok(entries) = std::fs::read_dir(spec_root) {
            for e in entries.flatten() {
                let path = e.path();
                if path
                    .file_name()
                    .map(|n| n.to_string_lossy().starts_with('.'))
                    .unwrap_or(false)
                {
                    continue;
                }

                // 支持直接位于 .trellis/spec/ 根目录的规范（如 design-system.md, index.md, architecture.md）
                if path.is_file() && path.extension().map(|x| x == "md").unwrap_or(false) {
                    let name = path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    let content = std::fs::read_to_string(&path).unwrap_or_default();
                    push_spec(
                        name.clone(),
                        if name == "index.md" {
                            "Overview".into()
                        } else {
                            name.trim_end_matches(".md").to_string()
                        },
                        "spec".into(),
                        content,
                    );
                    continue;
                }

                if !path.is_dir() {
                    continue;
                }
                let dir = path;
                let category = dir
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                if let Ok(inner) = std::fs::read_dir(&dir) {
                    for f in inner.flatten() {
                        let p = f.path();
                        if p.extension().map(|x| x == "md").unwrap_or(false) {
                            let name = p
                                .file_name()
                                .map(|n| n.to_string_lossy().into_owned())
                                .unwrap_or_default();
                            let content = std::fs::read_to_string(&p).unwrap_or_default();
                            let rel_path = format!("{}/{}", category, name);
                            let display_name = if name == "index.md" {
                                category.clone()
                            } else {
                                name.trim_end_matches(".md").to_string()
                            };
                            push_spec(rel_path, display_name, category.clone(), content);
                        }
                    }
                }
            }
        }
    }
    specs.sort_by(|a, b| a.category.cmp(&b.category).then(a.path.cmp(&b.path)));
    specs
}

pub(crate) fn scan_specs_in_root(spec_root: &Path) -> Vec<SpecOut> {
    scan_specs_in_root_filtered(spec_root, true, None)
}

pub(crate) fn list_specs_for_project(project_dir: &Path) -> Vec<SpecOut> {
    list_specs_for_project_filtered(project_dir, true, None)
}

pub(crate) fn list_specs_for_project_filtered(
    project_dir: &Path,
    include_content: bool,
    query: Option<&str>,
) -> Vec<SpecOut> {
    let spec_root = project_dir.join(".trellis").join("spec");
    let mut specs = scan_specs_in_root_filtered(&spec_root, include_content, query);
    if specs.is_empty() {
        return specs;
    }
    let (tasks, _) = scan::scan_tasks_with_archived(project_dir);
    for spec in &mut specs {
        let cat_prefix = spec.path.strip_suffix("/index.md");
        let count = tasks
            .iter()
            .filter(|task| {
                task.spec_refs.iter().any(|raw| {
                    let norm = scan::normalize_spec_rel_path(raw);
                    norm == spec.path
                        || cat_prefix.is_some_and(|cat| norm.trim_end_matches('/') == cat)
                })
            })
            .count();
        spec.referenced_by = count;
    }
    specs
}

// 项目通用规范地图：扫描 .trellis/spec/ 返回每个规范的路径、填写状态、
// 被任务引用次数（trellis-update-spec 沉淀的团队知识资产）。
#[tauri::command]
async fn list_specs(app: AppHandle, project: String) -> Result<Vec<SpecOut>, String> {
    run_blocking(app, move |state| {
        if !is_allowed_project(state, &project) {
            return Err("Project not found in scanned directories".into());
        }
        Ok(list_specs_for_project(&expand(&project)))
    })
    .await
}

/* 规范列表元数据（content 恒为空）+ 后端全文搜索。
list_specs 保留全文语义给仍需要它的调用方；新前端列表/搜索走这里。 */
#[tauri::command]
async fn list_spec_summaries(
    app: AppHandle,
    project: String,
    query: Option<String>,
) -> Result<Vec<SpecOut>, String> {
    run_blocking(app, move |state| {
        if !is_allowed_project(state, &project) {
            return Err("Project not found in scanned directories".into());
        }
        let query = query.as_deref().filter(|q| !q.trim().is_empty());
        Ok(list_specs_for_project_filtered(
            &expand(&project),
            false,
            query,
        ))
    })
    .await
}

/* 读取单个规范正文：canonical confinement 到 .trellis/spec/，拒绝绝对路径、
`..` 穿越、隐藏文件与 symlink 逃逸。 */
fn read_spec_content(project_dir: &Path, rel_path: &str) -> Result<String, String> {
    let spec_root = project_dir.join(".trellis").join("spec");
    let canonical_root = spec_root
        .canonicalize()
        .map_err(|_| "Spec directory does not exist".to_string())?;
    let normalized = rel_path.trim().replace('\\', "/");
    if normalized.is_empty() {
        return Err("Spec path is required".into());
    }
    if Path::new(&normalized).is_absolute() {
        return Err("Spec path must be relative".into());
    }
    if normalized.split('/').any(|segment| {
        segment.is_empty() || segment == "." || segment == ".." || segment.starts_with('.')
    }) {
        return Err("Spec path is outside the spec directory".into());
    }
    if !normalized.ends_with(".md") {
        return Err("Spec must be a markdown file".into());
    }
    let canonical_file = spec_root
        .join(&normalized)
        .canonicalize()
        .map_err(|_| "Spec does not exist".to_string())?;
    if !canonical_file.starts_with(&canonical_root) {
        return Err("Spec path is outside the spec directory".into());
    }
    if !canonical_file.is_file() {
        return Err("Spec does not exist".into());
    }
    std::fs::read_to_string(&canonical_file).map_err(|e| format!("Failed to read spec: {e}"))
}

#[tauri::command]
async fn get_spec_content(
    app: AppHandle,
    project: String,
    path: String,
) -> Result<String, String> {
    run_blocking(app, move |state| {
        if !is_allowed_project(state, &project) {
            return Err("Project not found in scanned directories".into());
        }
        read_spec_content(&expand(&project), &path)
    })
    .await
}

// 扫描项目中所有 design.md 并返回负向决策/避坑档案（DeepSeek discipline）
#[tauri::command]
async fn list_pitfalls(
    app: AppHandle,
    project: String,
) -> Result<Vec<scan::PitfallEntry>, String> {
    run_blocking(app, move |state| {
        if !is_allowed_project(state, &project) {
            return Err("Project not found in scanned directories".into());
        }
        let project_dir = expand(&project);
        Ok(scan::scan_pitfalls(&project_dir))
    })
    .await
}

// prd 显式跨任务引用（官方 FAQ Q25）：被引用的任务 → 引用它的任务列表。
// 只统计指向「本项目存在任务」的引用，避免悬空路径。
fn compute_prd_groups(relations: &[TaskRelation]) -> Vec<PrdGroup> {
    let valid_ids: std::collections::HashSet<&str> =
        relations.iter().map(|t| t.id.as_str()).collect();
    let mut ref_map: std::collections::HashMap<String, Vec<String>> =
        std::collections::HashMap::new();
    for t in relations {
        for ref_id in &t.prd_refs {
            if valid_ids.contains(ref_id.as_str()) && ref_id != &t.id {
                ref_map
                    .entry(ref_id.clone())
                    .or_default()
                    .push(t.id.clone());
            }
        }
    }
    ref_map
        .into_iter()
        .map(|(ref_task_id, task_ids)| PrdGroup {
            ref_task_id,
            task_ids,
        })
        .collect()
}

// 共享地盘：被 ≥2 个任务引用的 spec（path → 引用任务 id 列表）。
fn compute_spec_groups(relations: &[TaskRelation]) -> Vec<SpecGroup> {
    let mut ref_count: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for t in relations {
        for s in &t.spec_refs {
            *ref_count.entry(s.clone()).or_insert(0) += 1;
        }
    }
    ref_count
        .into_iter()
        .filter(|(_, count)| *count >= 2)
        .map(|(path, count)| SpecGroup {
            path: path.clone(),
            count,
            task_ids: relations
                .iter()
                .filter(|t| t.spec_refs.contains(&path))
                .map(|t| t.id.clone())
                .collect(),
        })
        .collect()
}

// 收集任务目录下的所有 markdown：根目录 *.md（含 acceptance-report-*）+ research/*.md
fn discover_task_doc_names(task_dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(task_dir) {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if e.path().is_file() && name.ends_with(".md") {
                names.push(name);
            }
        }
    }
    if let Ok(entries) = std::fs::read_dir(task_dir.join("research")) {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if e.path().is_file() && name.ends_with(".md") {
                names.push(format!("research/{}", name));
            }
        }
    }
    names.sort_by(|a, b| task_doc_rank(a).cmp(&task_doc_rank(b)).then(a.cmp(b)));
    names.truncate(24);
    names
}

fn task_doc_rank(name: &str) -> u8 {
    match name {
        "prd.md" => 0,
        "design.md" => 1,
        "implement.md" => 2,
        _ if name.starts_with("acceptance-report") => 3,
        _ if name.starts_with("research/") => 4,
        _ => 5,
    }
}

fn task_doc_label(name: &str) -> String {
    match name {
        "prd.md" => "PRD".into(),
        "design.md" => "DESIGN".into(),
        "implement.md" => "IMPLEMENT".into(),
        _ if name.starts_with("acceptance-report") => {
            let stem = name.trim_end_matches(".md");
            let num = stem
                .trim_start_matches("acceptance-report")
                .trim_matches('-');
            if num.is_empty() {
                "Acceptance Report".into()
            } else {
                format!("Report {}", num)
            }
        }
        _ if name.starts_with("research/") => format!(
            "Research · {}",
            name.trim_start_matches("research/").trim_end_matches(".md")
        ),
        _ => name.trim_end_matches(".md").to_string(),
    }
}

const MAX_TASK_DOC_CHARS: usize = 120_000;

fn read_task_doc_body(path: &Path) -> Result<String, String> {
    let content =
        std::fs::read_to_string(path).map_err(|e| format!("Failed to read document: {e}"))?;
    if content.chars().count() > MAX_TASK_DOC_CHARS {
        let cut: String = content.chars().take(MAX_TASK_DOC_CHARS).collect();
        Ok(format!("{}\n\n...(Document truncated due to length)", cut))
    } else {
        Ok(content)
    }
}

fn collect_docs(task_dir: &Path) -> Vec<DocOut> {
    discover_task_doc_names(task_dir)
        .into_iter()
        .filter_map(|name| {
            let content = read_task_doc_body(&task_dir.join(&name)).ok()?;
            Some(DocOut {
                label: task_doc_label(&name),
                name,
                content,
            })
        })
        .collect()
}

fn collect_doc_metadata(task_dir: &Path) -> Vec<DocOut> {
    discover_task_doc_names(task_dir)
        .into_iter()
        .map(|name| DocOut {
            label: task_doc_label(&name),
            name,
            content: String::new(),
        })
        .collect()
}

fn resolve_task_directory(project_dir: &Path, task_dir: &str) -> Result<PathBuf, String> {
    let trellis = project_dir.join(".trellis");
    let canonical_trellis = trellis
        .canonicalize()
        .map_err(|_| "Trellis directory does not exist".to_string())?;
    let candidate = if task_dir.starts_with("research/") || task_dir.starts_with("research\\") {
        trellis.join(task_dir)
    } else {
        trellis.join("tasks").join(task_dir)
    };
    let canonical_task = candidate
        .canonicalize()
        .map_err(|_| "Task directory does not exist".to_string())?;
    if !canonical_task.starts_with(&canonical_trellis) || !canonical_task.is_dir() {
        return Err("Task directory is outside the Trellis directory".into());
    }
    Ok(canonical_task)
}

fn resolve_task_document_path(task_dir: &Path, name: &str) -> Result<PathBuf, String> {
    let relative = name.replace('\\', "/");
    let parts: Vec<_> = relative.split('/').collect();
    let valid = (parts.len() == 1 && parts[0].ends_with(".md") && !parts[0].starts_with('.'))
        || (parts.len() == 2
            && parts[0] == "research"
            && parts[1].ends_with(".md")
            && !parts[1].starts_with('.'));
    if !valid
        || relative.starts_with('/')
        || relative.contains(':')
        || relative
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return Err("Invalid task document path".into());
    }
    let canonical_task = task_dir
        .canonicalize()
        .map_err(|_| "Task directory does not exist".to_string())?;
    let canonical_file = task_dir
        .join(relative)
        .canonicalize()
        .map_err(|_| "Document does not exist".to_string())?;
    if !canonical_file.starts_with(&canonical_task) || !canonical_file.is_file() {
        return Err("Document path is outside the task directory".into());
    }
    Ok(canonical_file)
}

fn read_task_document(task_dir: &Path, name: &str) -> Result<String, String> {
    let path = resolve_task_document_path(task_dir, name)?;
    read_task_doc_body(&path)
}

#[tauri::command]
async fn get_task(app: AppHandle, project: String, id: String) -> Result<TaskDetail, String> {
    run_blocking(app, move |state| {
        if !is_allowed_project(state, &project) {
            return Err("Project not found in scanned directories".into());
        }
        let project_dir = expand(&project);
        let (tasks, _) = scan::scan_tasks_with_archived(&project_dir);
        let task = tasks
            .into_iter()
            .find(|t| t.id == id || t.dir == id)
            .ok_or_else(|| "Task does not exist".to_string())?;
        let task_full_dir = if task.dir.starts_with("research/") || task.dir.starts_with("research\\") {
            project_dir.join(".trellis").join(&task.dir)
        } else {
            project_dir.join(".trellis").join("tasks").join(&task.dir)
        };
        let docs = collect_docs(&task_full_dir);
        Ok(TaskDetail { task, docs })
    })
    .await
}

#[tauri::command]
async fn get_task_documents(
    app: AppHandle,
    project: String,
    id: String,
) -> Result<Vec<DocOut>, String> {
    run_blocking(app, move |state| {
        if !is_allowed_project(state, &project) {
            return Err("Project not found in scanned directories".into());
        }
        let project_dir = expand(&project);
        let (tasks, _) = scan::scan_tasks_with_archived(&project_dir);
        let task = tasks
            .into_iter()
            .find(|task| task.id == id || task.dir == id)
            .ok_or_else(|| "Task does not exist".to_string())?;
        let task_dir = resolve_task_directory(&project_dir, &task.dir)?;
        Ok(collect_doc_metadata(&task_dir))
    })
    .await
}

#[tauri::command]
async fn get_task_document(
    app: AppHandle,
    project: String,
    id: String,
    name: String,
) -> Result<String, String> {
    run_blocking(app, move |state| {
        if !is_allowed_project(state, &project) {
            return Err("Project not found in scanned directories".into());
        }
        let project_dir = expand(&project);
        let (tasks, _) = scan::scan_tasks_with_archived(&project_dir);
        let task = tasks
            .into_iter()
            .find(|task| task.id == id || task.dir == id)
            .ok_or_else(|| "Task does not exist".to_string())?;
        let task_dir = resolve_task_directory(&project_dir, &task.dir)?;
        read_task_document(&task_dir, &name)
    })
    .await
}

// 校验一个任务是否可归档：项目允许、任务是活跃任务（在 .trellis/tasks/ 下、非 archive/）、
// task.json 存在、项目带 task.py 脚本。返回 (project_dir, task_dir, script) 或错误原因。
fn resolve_archivable_task(
    state: &AppState,
    project: &str,
    task: &str,
) -> Result<(PathBuf, PathBuf), String> {
    if !is_allowed_project(state, project) {
        return Err("Project not found in scanned directories".into());
    }
    let project_dir = expand(project);
    let task_dir = project_dir.join(".trellis").join("tasks").join(task);
    if !task_dir.is_dir() {
        return Err(format!("Task does not exist: {task}"));
    }
    if !task_dir.join("task.json").is_file() {
        return Err(format!("Task is missing task.json: {task}"));
    }
    /* 只允许归档活跃任务：archive/ 下已是归档，避免重复移动。 */
    let script = project_dir.join(".trellis").join("scripts").join("task.py");
    if !script.is_file() {
        return Err(format!(
            "Project is missing Trellis script: {}",
            script.display()
        ));
    }
    Ok((project_dir, script))
}

// 把活跃任务归档到 .trellis/tasks/archive/<YYYY-MM>/：执行项目自带的 task.py archive。
// 成功后 emit tasks-changed / runtime-reconciliation-needed 触发前端刷新（目录移动
// 不一定落在 watch 的相关文件路径上，主动通知保证列表即时收敛）。
#[tauri::command]
/* WSL 观察模式下 archive 的 wsl.exe 命令参数（纯函数，可单测）：
`wsl.exe -d <distro> --cd <linux_project> python3 <linux_script> archive <task>`。
返回 (distro, linux_project, linux_script)；任一路径无法转回 Linux 时 Err。 */
fn wsl_archive_command(
    distro: &str,
    project_unc: &str,
    script_unc: &str,
) -> Result<(String, String, String), String> {
    let linux_project = crate::platform::linux_from_wsl_unc(project_unc)
        .ok_or_else(|| "Failed to convert project UNC path to WSL Linux path".to_string())?;
    let linux_script = crate::platform::linux_from_wsl_unc(script_unc)
        .ok_or_else(|| "Failed to convert task.py path to WSL Linux path".to_string())?;
    Ok((distro.to_string(), linux_project, linux_script))
}

#[tauri::command]
fn archive_task(
    app: AppHandle,
    state: State<AppState>,
    project: String,
    task: String,
) -> Result<bool, String> {
    let (project_dir, script) = resolve_archivable_task(&state, &project, &task)?;
    /* WSL 观察模式：项目在 \\wsl$\<distro>\... 下，task.py 只能由 WSL 内 Python
    执行（Windows Python 无法跨 9P 运行 shebang/相对路径）。经 wsl.exe 调用，
    路径转回 Linux 形式，cwd 用 --cd 设为 WSL 内项目目录。 */
    if let Some(distro) = crate::platform::wsl_distro() {
        let (distro, linux_project, linux_script) = wsl_archive_command(
            &distro,
            &project_dir.to_string_lossy(),
            &script.to_string_lossy(),
        )?;
        let output = std::process::Command::new("wsl.exe")
            .args(["-d", &distro])
            .arg("--cd")
            .arg(&linux_project)
            .args(["python3", &linux_script, "archive", &task])
            .output()
            .map_err(|e| format!("Failed to execute task.py archive: {e}"))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let stdout = String::from_utf8_lossy(&output.stdout);
            return Err(format!(
                "task.py archive failed: {}{}",
                if stdout.is_empty() { "" } else { &stdout },
                if stderr.is_empty() { "" } else { &stderr }
            ));
        }
        let _ = app.emit("tasks-changed", ());
        let _ = app.emit("runtime-reconciliation-needed", ());
        return Ok(true);
    }
    // 按平台候选探测可用的 Python 命令（win32: python/python3/py -3）
    let python = resolve_python_command();
    let output = std::process::Command::new(python)
        .arg(script)
        .args(["archive", &task])
        .current_dir(&project_dir)
        .output()
        .map_err(|e| format!("Failed to execute task.py archive: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        return Err(format!(
            "task.py archive failed: {}{}",
            if stdout.is_empty() { "" } else { &stdout },
            if stderr.is_empty() { "" } else { &stderr }
        ));
    }
    let _ = app.emit("tasks-changed", ());
    let _ = app.emit("runtime-reconciliation-needed", ());
    Ok(true)
}

fn resolve_task_json(state: &AppState, project: &str, task: &str) -> Result<PathBuf, String> {
    if !is_allowed_project(state, project) {
        return Err("Project not found in scanned directories".into());
    }
    let project_dir = expand(project);
    let task_dir = project_dir.join(".trellis").join("tasks").join(task);
    if !task_dir.is_dir() {
        return Err(format!("Task does not exist: {task}"));
    }
    let task_json = task_dir.join("task.json");
    if !task_json.is_file() {
        return Err(format!("Task is missing task.json: {task}"));
    }
    Ok(task_json)
}

#[tauri::command]
fn update_task_status(
    app: AppHandle,
    state: State<AppState>,
    project: String,
    task: String,
    status: String,
) -> Result<bool, String> {
    let task_json = resolve_task_json(&state, &project, &task)?;
    let content = std::fs::read_to_string(&task_json).map_err(|e| e.to_string())?;
    let mut val: serde_json::Value = serde_json::from_str(&content).map_err(|e| e.to_string())?;

    val["status"] = serde_json::Value::String(status.clone());

    if status == "completed" || status == "done" {
        if val.get("completedAt").is_none() || val["completedAt"].is_null() {
            let now = chrono::Utc::now().to_rfc3339();
            val["completedAt"] = serde_json::Value::String(now);
        }
    }

    let updated = serde_json::to_string_pretty(&val).map_err(|e| e.to_string())?;
    std::fs::write(&task_json, updated).map_err(|e| e.to_string())?;

    let _ = app.emit("tasks-changed", ());
    let _ = app.emit("runtime-reconciliation-needed", ());
    Ok(true)
}

#[tauri::command]
fn toggle_subtask(
    app: AppHandle,
    state: State<AppState>,
    project: String,
    task: String,
    index: usize,
    completed: bool,
) -> Result<bool, String> {
    let task_json = resolve_task_json(&state, &project, &task)?;
    let content = std::fs::read_to_string(&task_json).map_err(|e| e.to_string())?;
    let mut val: serde_json::Value = serde_json::from_str(&content).map_err(|e| e.to_string())?;

    let subtasks = val
        .get_mut("subtasks")
        .and_then(|s| s.as_array_mut())
        .ok_or_else(|| "Task has no subtasks".to_string())?;

    if index >= subtasks.len() {
        return Err(format!("Subtask index {index} out of bounds"));
    }

    let subtask = &mut subtasks[index];
    let new_status = if completed { "completed" } else { "pending" };
    subtask["status"] = serde_json::Value::String(new_status.to_string());

    let updated = serde_json::to_string_pretty(&val).map_err(|e| e.to_string())?;
    std::fs::write(&task_json, updated).map_err(|e| e.to_string())?;

    let _ = app.emit("tasks-changed", ());
    let _ = app.emit("runtime-reconciliation-needed", ());
    Ok(true)
}

#[tauri::command]
fn set_always_on_top(app: AppHandle, state: State<AppState>, flag: bool) -> Result<bool, String> {
    if let Some(window) = app.get_webview_window("main") {
        window.set_always_on_top(flag).map_err(|e| e.to_string())?;
    }
    lock_or_recover(&state.config).always_on_top = flag;
    save_state(&state)?;
    Ok(flag)
}

#[tauri::command]
fn set_window_mode(
    app: AppHandle,
    mode: String,
    width: Option<f64>,
    height: Option<f64>,
) -> Result<(), String> {
    let window = app
        .get_webview_window("main")
        .ok_or("Window does not exist")?;
    let position = window.outer_position().ok();
    if mode == "capsule" {
        /* 胶囊是紧凑交互态，保持固定尺寸（拉伸会破坏紧凑布局）。 */
        let _ = window.set_resizable(false);
        window
            .set_size(tauri::LogicalSize::new(360.0, 40.0))
            .map_err(|e| e.to_string())?;
    } else {
        /* card 模式：恢复可拉伸。宽高用前端缓存（手拉/关联往返），缺省 380×640。 */
        let _ = window.set_resizable(true);
        let w = width.unwrap_or(380.0).clamp(320.0, 2000.0);
        let h = fit_target_height(height.unwrap_or(640.0));
        window
            .set_size(tauri::LogicalSize::new(w, h))
            .map_err(|e| e.to_string())?;
    }
    if let Some(position) = position {
        window.set_position(position).map_err(|e| e.to_string())?;
    }
    Ok(())
}

// 临时调整窗口尺寸（关联画布大展开用）；macOS 无边框窗口需先置可调整。
#[tauri::command]
fn set_window_size(app: AppHandle, width: f64, height: f64) -> Result<(), String> {
    let window = app
        .get_webview_window("main")
        .ok_or("Window does not exist")?;
    let position = window.outer_position().ok();
    if !cfg!(windows) {
        let _ = window.set_resizable(true);
    }
    if let Err(e) = window.set_size(tauri::LogicalSize::new(width, height)) {
        return Err(e.to_string());
    }
    if let Some(position) = position {
        /* outer_position 返回物理像素，set_size 用逻辑尺寸：统一到逻辑坐标计算 */
        let scale = window.scale_factor().map_err(|e| e.to_string())?;
        let mut x_logical = position.x as f64 / scale;
        let y_logical = position.y as f64 / scale;
        /* 放大时保持窗口在屏幕内：若右边缘将超出当前 monitor 右边界，向左平移对齐 */
        if let Ok(Some(monitor)) = window.current_monitor() {
            let mpos = monitor.position();
            let msize = monitor.size();
            let screen_right = mpos.x as f64 / scale + msize.width as f64 / scale;
            let win_right = x_logical + width;
            if win_right > screen_right {
                x_logical = (screen_right - width).max(mpos.x as f64 / scale);
            }
        }
        window
            .set_position(tauri::LogicalPosition::new(x_logical, y_logical))
            .map_err(|e| e.to_string())?;
    }
    /* 卡片/关联画布保持可拉伸。胶囊走 set_window_mode / set_capsule_expanded，不经过这里。 */
    Ok(())
}

// 窗口尺寸模型（灵动岛）：胶囊紧凑/展开尺寸。
// main 合并后 set_window_mode 内联尺寸，此函数仅测试引用（保留断言）。
#[allow(dead_code)]
fn window_mode_size(mode: &str) -> (f64, f64) {
    if mode == "capsule" {
        capsule_window_size(false)
    } else {
        (380.0, 640.0)
    }
}

fn capsule_window_size(expanded: bool) -> (f64, f64) {
    (360.0, if expanded { 136.0 } else { 40.0 })
}

// 灵动岛展开/收起：原生窗口同步尺寸（消除透明点击死区）。
#[tauri::command]
fn set_capsule_expanded(app: AppHandle, expanded: bool) -> Result<(), String> {
    let window = app
        .get_webview_window("main")
        .ok_or("Window does not exist")?;
    let position = window.outer_position().ok();
    let (w, h) = capsule_window_size(expanded);
    window
        .set_size(tauri::LogicalSize::new(w, h))
        .map_err(|e| e.to_string())?;
    if let Some(position) = position {
        window.set_position(position).map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[tauri::command]
fn hide_window(app: AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.hide();
    }
}

// 顶部吸附：把窗口移动到当前屏幕顶部中央（紧凑/展开高度自适应当前尺寸）。
#[tauri::command]
fn snap_window_top(app: AppHandle) -> Result<(), String> {
    let window = app
        .get_webview_window("main")
        .ok_or("Window does not exist")?;
    let monitor = window
        .current_monitor()
        .map_err(|e| e.to_string())?
        .ok_or("No current monitor detected")?;
    /* monitor.position()/size() 与 outer_size() 均为物理像素，统一在物理坐标计算。
    set_position(PhysicalPosition) 原样应用，无需按 scale 换算。 */
    let mpos = monitor.position();
    let msize = monitor.size();
    let wsize = window.outer_size().map_err(|e| e.to_string())?;
    let w = wsize.width as f64;
    /* 顶部中央：x 居中，y 顶部留 8px 边距（贴合菜单栏下方） */
    let x = mpos.x as f64 + (msize.width as f64 - w) / 2.0;
    let y = mpos.y as f64 + 8.0 * window.scale_factor().map_err(|e| e.to_string())?;
    window
        .set_position(tauri::PhysicalPosition::new(x.round(), y.round()))
        .map_err(|e| e.to_string())?;
    Ok(())
}

// 内容自适应：只在渲染稳定后由前端一次性调用（防抖+阈值在前端），不做连续跟随。
// resizable 现在持久为 true（窗口可拉伸），fit 负责「内容高度对齐窗口」（双向：
// 内容更高放大、内容更矮缩小），保证卡片无下方空白。不再临时切 resizable 往返。
//
// 计算 fit 的目标高度：始终返回内容高度（双向），前端在用户手动拉伸时跳过缩小。
fn fit_target_height(content_h: f64) -> f64 {
    content_h.clamp(160.0, 2000.0)
}

#[tauri::command]
fn fit_window_height(app: AppHandle, height: f64) -> Result<(), String> {
    let window = app
        .get_webview_window("main")
        .ok_or("Window does not exist")?;
    let position = window.outer_position().ok();
    let scale = window.scale_factor().map_err(|e| e.to_string())?;
    let size = window.inner_size().map_err(|e| e.to_string())?;
    let w = size.width as f64 / scale;
    let mut h = fit_target_height(height);
    if let Ok(Some(monitor)) = window.current_monitor() {
        let max_h = monitor.size().height as f64 / scale - 40.0;
        h = h.min(max_h);
    }
    if let Err(error) = window.set_size(tauri::LogicalSize::new(w, h)) {
        return Err(error.to_string());
    }
    if let Some(position) = position {
        let _ = window.set_position(position);
    }
    Ok(())
}

// ---------- 启动 ----------

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // Install the crash logger before anything else can panic, including
    // worker threads spawned during setup.
    logging::init();

    let runtime_result = tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .setup(|app| {
            let cfg = config::load();
            let handle = app.handle().clone();
            app.manage(AppState {
                config: Mutex::new(cfg.clone()),
                runtime: Mutex::new(RuntimeStore::default()),
                runtime_coord: RuntimeCoordinator::spawn(handle.clone()),
                projects_cache: Mutex::new(ProjectsCache::default()),
                codegraph_cache: Mutex::new(CodeGraphCache::default()),
                codegraph_epoch: AtomicU64::new(0),
            });

            start_runtime_workers(app.handle());

            if let Some(window) = app.get_webview_window("main") {
                let _ = window.set_always_on_top(cfg.always_on_top);
                /* macOS 无边框透明窗口：去除系统阴影，避免胶囊态露出矩形窗口轮廓 */
                #[cfg(target_os = "macos")]
                let _ = window.set_shadow(false);

                // 关闭窗口 = 隐藏到托盘，不退出
                let w = window.clone();
                window.on_window_event(move |event| match event {
                    tauri::WindowEvent::CloseRequested { api, .. } => {
                        api.prevent_close();
                        let _ = w.hide();
                    }
                    tauri::WindowEvent::Destroyed => {
                        logging::log("EXIT", "main window destroyed (normal shutdown)");
                    }
                    _ => {}
                });
            } else {
                // Never panic silently: a missing main window must be
                // diagnosable via crash.log. Keep the tray alive so the user
                // can still quit cleanly.
                logging::log(
                    "ERROR",
                    "main webview window missing during setup; window init skipped",
                );
            }

            // 托盘：显示 / 退出
            use tauri::menu::{MenuBuilder, MenuItemBuilder};
            use tauri::tray::TrayIconBuilder;
            let show = MenuItemBuilder::with_id("show", "Show Trellis Card").build(app)?;
            let quit = MenuItemBuilder::with_id("quit", "Quit").build(app)?;
            let menu = MenuBuilder::new(app).items(&[&show, &quit]).build()?;
            let mut tray = TrayIconBuilder::with_id("main-tray")
                .menu(&menu)
                .tooltip("Trellis Card")
                .on_menu_event(|app, event| match event.id.as_ref() {
                    "show" => {
                        if let Some(w) = app.get_webview_window("main") {
                            let _ = w.show();
                            let _ = w.set_focus();
                        }
                    }
                    "quit" => {
                        logging::log("QUIT", "user chose Quit from tray menu");
                        app.exit(0);
                    }
                    _ => {}
                });
            if let Some(icon) = app.default_window_icon() {
                tray = tray.icon(icon.clone());
            }
            tray.build(app)?;

            watch::spawn_watcher(app.handle().clone());

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_version,
            open_url,
            get_config,
            complete_setup,
            pick_folder,
            add_root,
            remove_root,
            list_projects,
            list_tasks,
            list_archived,
            list_relations,
            get_code_graph,
            search_code_symbols,
            list_specs,
            list_spec_summaries,
            get_spec_content,
            list_pitfalls,
            get_task,
            get_task_documents,
            get_task_document,
            archive_task,
            update_task_status,
            toggle_subtask,
            set_always_on_top,
            set_window_mode,
            set_window_size,
            set_capsule_expanded,
            snap_window_top,
            fit_window_height,
            hide_window,
            get_runtime_snapshot,
            get_hook_statuses,
            configure_hook,
            get_wsl_info,
            set_wsl_distro,
        ])
        .run(tauri::generate_context!());

    if let Err(err) = &runtime_result {
        logging::log("ERROR", &format!("tauri event loop error: {err:?}"));
    }
    // The error is already recorded via crash.log — do not panic here, which
    // used to turn a setup/runtime failure into a silent process exit.
}

// CLI 入口由二进制入口转发，保持 GUI 与 Hook 命令共用同一 crate。
pub use hook_cli::run_hook_cli;
pub use hook_install::run_hook_install_cli;

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn collect_docs_orders_and_labels() {
        let dir = std::env::temp_dir().join(format!("trellis-card-docs-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("research")).unwrap();
        std::fs::write(dir.join("implement.md"), "impl").unwrap();
        std::fs::write(dir.join("prd.md"), "prd").unwrap();
        std::fs::write(dir.join("acceptance-report-2.md"), "r2").unwrap();
        std::fs::write(dir.join("PEER_BRIEF.md"), "peer").unwrap();
        std::fs::write(dir.join("research").join("竞品.md"), "res").unwrap();
        std::fs::write(dir.join("task.json"), "{}").unwrap(); // 非 md 不收

        let docs = collect_docs(&dir);
        let labels: Vec<&str> = docs.iter().map(|d| d.label.as_str()).collect();
        assert_eq!(
            labels,
            [
                "PRD",
                "IMPLEMENT",
                "Report 2",
                "Research · 竞品",
                "PEER_BRIEF"
            ]
        );
        assert_eq!(docs[0].content, "prd");
        assert_eq!(docs[3].name, "research/竞品.md");

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn collect_docs_for_lean_trellis_research_directory() {
        let dir =
            std::env::temp_dir().join(format!("trellis-card-lean-docs-{}", std::process::id()));
        let lean_task_dir = dir.join(".trellis").join("research").join("feature-x");
        std::fs::create_dir_all(&lean_task_dir).unwrap();
        std::fs::write(lean_task_dir.join("prd.md"), "# PRD: Feature X").unwrap();
        std::fs::write(lean_task_dir.join("design.md"), "# Design: Feature X").unwrap();
        std::fs::write(lean_task_dir.join("implement.md"), "- [ ] Step 1").unwrap();

        let docs = collect_docs(&lean_task_dir);
        let labels: Vec<&str> = docs.iter().map(|d| d.label.as_str()).collect();
        assert_eq!(labels, ["PRD", "DESIGN", "IMPLEMENT"]);
        assert_eq!(docs[0].content, "# PRD: Feature X");
        assert_eq!(docs[1].content, "# Design: Feature X");
        assert_eq!(docs[2].content, "- [ ] Step 1");

        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn fp_view(tool_input: Option<runtime::ToolActivityInput>) -> TaskRuntimeView {
        use runtime::{AgentRuntime, AgentState};
        TaskRuntimeView {
            project: "/repo/alpha".into(),
            task_id: Some("07-demo".into()),
            task_status: "in_progress".into(),
            phase: Some("implement".into()),
            display_state: runtime::DisplayState::Working,
            attention: runtime::AttentionLevel::Informative,
            confidence: runtime::Confidence::High,
            action: None,
            agent: Some(AgentRuntime {
                session_id: "s1".into(),
                agent_kind: "claude".into(),
                project: "/repo/alpha".into(),
                task_id: Some("07-demo".into()),
                event_name: "PreToolUse".into(),
                state: AgentState::Working,
                waiting_reason: None,
                tool_name: Some("Read".into()),
                tool_input,
                activity: Some("读取 task.json".into()),
                started_at: 100,
                updated_at: 100,
            }),
            activity: Some("读取 task.json".into()),
            focus_score: 5,
            last_changed_at: 100,
        }
    }

    #[test]
    fn snapshot_fingerprint_stable_for_unchanged() {
        let snapshot = RuntimeSnapshot {
            tasks: vec![fp_view(Some(runtime::ToolActivityInput {
                file_path: Some("task.json".into()),
                ..Default::default()
            }))],
            project_activities: vec![],
            errors: vec![],
            focus_key: Some("/repo/alpha::07-demo".into()),
            generated_at: 100,
        };
        assert_eq!(
            snapshot_fingerprint(&snapshot),
            snapshot_fingerprint(&snapshot)
        );
    }

    #[test]
    fn snapshot_fingerprint_changes_on_tool_input() {
        /* 同一秒内 tool_input 变化（updated_at 相同）：指纹必须变化，前端活动展示才能更新 */
        let a = RuntimeSnapshot {
            tasks: vec![fp_view(Some(runtime::ToolActivityInput {
                file_path: Some("task.json".into()),
                ..Default::default()
            }))],
            project_activities: vec![],
            errors: vec![],
            focus_key: Some("/repo/alpha::07-demo".into()),
            generated_at: 100,
        };
        let b = RuntimeSnapshot {
            tasks: vec![fp_view(Some(runtime::ToolActivityInput {
                command: Some("cargo test".into()),
                ..Default::default()
            }))],
            project_activities: vec![],
            errors: vec![],
            focus_key: Some("/repo/alpha::07-demo".into()),
            generated_at: 100,
        };
        assert_ne!(snapshot_fingerprint(&a), snapshot_fingerprint(&b));
        assert_eq!(snapshot_fingerprint(&a), snapshot_fingerprint(&a));
    }

    #[test]
    fn snapshot_fingerprint_changes_on_agent_kind_same_timestamp() {
        /* 同 updated_at 下 agent_kind 从 unknown -> claude：指纹必须变化（项目级标题/任务归属展示） */
        let mut a = fp_view(Some(runtime::ToolActivityInput {
            file_path: Some("task.json".into()),
            ..Default::default()
        }));
        if let Some(agent) = a.agent.as_mut() {
            agent.agent_kind = "unknown".into();
        }
        let mut b = a.clone();
        if let Some(agent) = b.agent.as_mut() {
            agent.agent_kind = "claude".into();
        }
        let snap_a = RuntimeSnapshot {
            tasks: vec![a],
            project_activities: vec![],
            errors: vec![],
            focus_key: Some("/repo/alpha::07-demo".into()),
            generated_at: 100,
        };
        let snap_b = RuntimeSnapshot {
            tasks: vec![b],
            project_activities: vec![],
            errors: vec![],
            focus_key: Some("/repo/alpha::07-demo".into()),
            generated_at: 100,
        };
        assert_ne!(snapshot_fingerprint(&snap_a), snapshot_fingerprint(&snap_b));
    }

    #[test]
    fn collect_docs_empty_dir() {
        assert!(collect_docs(Path::new("/nonexistent")).is_empty());
    }

    #[test]
    fn spec_groups_only_include_specs_shared_by_two_or_more() {
        let rel = |id: &str, refs: Vec<&str>| TaskRelation {
            id: id.into(),
            dir: id.into(),
            title: id.into(),
            status: "in_progress".into(),
            priority: Some("P2".into()),
            phase: scan::Phase {
                id: "implement".into(),
                label: "Implementing".into(),
                warn: false,
            },
            dev_type: None,
            scope: None,
            parent: None,
            children: Vec::new(),
            spec_refs: refs.into_iter().map(String::from).collect(),
            file_refs: Vec::new(),
            prd_refs: Vec::new(),
            subtasks: Vec::new(),
            sessions: Vec::new(),
            progress: 0.5,
            kind: "work".into(),
            archived: false,
            workflow: None,
        };
        let relations = vec![
            rel("a", vec![".trellis/spec/frontend/index.md"]),
            rel("b", vec![".trellis/spec/frontend/index.md"]),
            rel("c", vec!["research/x.md"]), // 私有引用不产生共享
        ];
        let groups = compute_spec_groups(&relations);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].path, ".trellis/spec/frontend/index.md");
        assert_eq!(groups[0].count, 2);
        assert_eq!(groups[0].task_ids, vec!["a", "b"]);
    }

    #[test]
    fn spec_groups_empty_when_no_shared_spec() {
        let rel = |id: &str, refs: Vec<&str>| TaskRelation {
            id: id.into(),
            dir: id.into(),
            title: id.into(),
            status: "in_progress".into(),
            priority: Some("P2".into()),
            phase: scan::Phase {
                id: "implement".into(),
                label: "Implementing".into(),
                warn: false,
            },
            dev_type: None,
            scope: None,
            parent: None,
            children: Vec::new(),
            spec_refs: refs.into_iter().map(String::from).collect(),
            file_refs: Vec::new(),
            prd_refs: Vec::new(),
            subtasks: Vec::new(),
            sessions: Vec::new(),
            progress: 0.5,
            kind: "work".into(),
            archived: false,
            workflow: None,
        };
        let relations = vec![
            rel("a", vec![".trellis/spec/frontend/index.md"]),
            rel("b", vec![".trellis/spec/backend/x.md"]), // 各引各的，无共享
        ];
        assert!(compute_spec_groups(&relations).is_empty());
    }

    #[test]
    fn prd_groups_only_include_existing_task_refs() {
        let rel = |id: &str, prd_refs: Vec<&str>| TaskRelation {
            id: id.into(),
            dir: id.into(),
            title: id.into(),
            status: "in_progress".into(),
            priority: Some("P2".into()),
            phase: scan::Phase {
                id: "implement".into(),
                label: "Implementing".into(),
                warn: false,
            },
            dev_type: None,
            scope: None,
            parent: None,
            children: Vec::new(),
            spec_refs: Vec::new(),
            file_refs: Vec::new(),
            prd_refs: prd_refs.into_iter().map(String::from).collect(),
            subtasks: Vec::new(),
            sessions: Vec::new(),
            progress: 0.5,
            kind: "work".into(),
            archived: false,
            workflow: None,
        };
        let relations = vec![
            rel("a", vec!["b", "ghost"]), // 引 b（存在）+ ghost（不存在，应过滤）
            rel("b", vec![]),
            rel("c", vec!["b"]), // 也引 b → b 被 2 个任务引用
        ];
        let groups = compute_prd_groups(&relations);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].ref_task_id, "b");
        assert_eq!(groups[0].task_ids, vec!["a", "c"]);
    }

    #[test]
    fn list_specs_populates_referenced_by_for_lean_tasks() {
        let root = std::env::temp_dir().join(format!(
            "trellis-card-spec-ref-count-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".trellis/spec/frontend")).unwrap();
        std::fs::write(
            root.join(".trellis/spec/design-system.md"),
            "# Design System\n",
        )
        .unwrap();
        std::fs::write(root.join(".trellis/spec/frontend/ui.md"), "# UI Spec\n").unwrap();

        let t1 = root.join(".trellis/research/task-one");
        let t2 = root.join(".trellis/research/task-two");
        std::fs::create_dir_all(&t1).unwrap();
        std::fs::create_dir_all(&t2).unwrap();
        std::fs::write(
            t1.join("prd.md"),
            "# One\nFollow `.trellis/spec/design-system.md` and `.trellis/spec/frontend/ui.md`.\n",
        )
        .unwrap();
        std::fs::write(
            t2.join("prd.md"),
            "# Two\nFollow `.trellis/spec/design-system.md`.\n",
        )
        .unwrap();

        let specs = list_specs_for_project(&root);
        let ds = specs.iter().find(|s| s.path == "design-system.md").unwrap();
        let ui = specs.iter().find(|s| s.path == "frontend/ui.md").unwrap();
        assert_eq!(ds.referenced_by, 2);
        assert_eq!(ui.referenced_by, 1);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn capsule_window_uses_compact_and_expanded_heights() {
        assert_eq!(window_mode_size("capsule"), (360.0, 40.0));
        assert_eq!(capsule_window_size(false), (360.0, 40.0));
        assert_eq!(capsule_window_size(true), (360.0, 136.0));
        assert_eq!(window_mode_size("card"), (380.0, 640.0));
    }

    #[test]
    fn discover_all_includes_hook_discovered_project_outside_roots() {
        let project = std::env::temp_dir().join(format!(
            "trellis-card-dynamic-project-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(project.join(".trellis/tasks")).unwrap();
        let cfg = AppConfig {
            roots: vec![],
            dynamic_projects: vec![project.to_string_lossy().into_owned()],
            initialized: false,
            always_on_top: false,
            wsl_distro: None,
        };

        assert_eq!(discover_all(&cfg), vec![project.clone()]);
        std::fs::remove_dir_all(project).unwrap();
    }

    #[test]
    fn project_dir_for_path_finds_trellis_ancestor() {
        let project = std::env::temp_dir().join(format!(
            "trellis-card-dynamic-ancestor-{}",
            std::process::id()
        ));
        let nested = project.join("src/deep");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::create_dir_all(project.join(".trellis/tasks")).unwrap();

        assert_eq!(
            project_dir_for_path(&nested),
            Some(platform::normalize_path(&project))
        );
        std::fs::remove_dir_all(project).unwrap();
    }

    #[test]
    fn project_dir_for_path_rejects_non_trellis_ancestor() {
        let root =
            std::env::temp_dir().join(format!("trellis-card-non-project-{}", std::process::id()));
        let nested = root.join("src/deep");
        std::fs::create_dir_all(&nested).unwrap();

        assert_eq!(project_dir_for_path(&nested), None);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn child_project_under_trellis_root_is_discovered_by_scan() {
        /* root 和其子目录 child 都是 Trellis 项目：扫描应同时发现两者（嵌套项目可见） */
        let root =
            std::env::temp_dir().join(format!("trellis-card-nested-root-{}", std::process::id()));
        let child = root.join("child");
        std::fs::create_dir_all(root.join(".trellis/tasks")).unwrap();
        std::fs::create_dir_all(child.join(".trellis/tasks")).unwrap();
        let cfg = AppConfig {
            roots: vec![root.to_string_lossy().into_owned()],
            dynamic_projects: vec![],
            initialized: false,
            always_on_top: false,
            wsl_distro: None,
        };

        assert!(is_discovered_project(&cfg, &child));
        assert!(discover_all(&cfg).contains(&child));
        std::fs::remove_dir_all(root).unwrap();
    }

    /* ---- 完成迁移 reducer（P0-1） ---- */

    #[test]
    fn completion_transition_unfinished_to_completed() {
        assert!(is_completion_transition(Some("in_progress"), "completed"));
        assert!(is_completion_transition(Some("planning"), "done"));
    }

    #[test]
    fn completion_transition_first_scan_does_not_emit() {
        /* 初次扫描：无上次记录，不生成完成事件 */
        assert!(!is_completion_transition(None, "completed"));
        assert!(!is_completion_transition(None, "in_progress"));
    }

    #[test]
    fn completion_transition_no_change_does_not_emit() {
        assert!(!is_completion_transition(
            Some("in_progress"),
            "in_progress"
        ));
        assert!(!is_completion_transition(Some("planning"), "planning"));
    }

    #[test]
    fn completion_transition_completed_to_completed_not_repeated() {
        /* 重复 completed：不重复生成（第二次 completed 不再迁移） */
        assert!(!is_completion_transition(Some("completed"), "completed"));
        assert!(!is_completion_transition(Some("done"), "done"));
    }

    #[test]
    fn completion_transition_blocked_to_blocked_not_emit() {
        assert!(!is_completion_transition(Some("blocked"), "blocked"));
        assert!(!is_completion_transition(Some("failed"), "failed"));
    }

    #[test]
    fn completion_transition_unfinished_to_unfinished_not_emit() {
        assert!(!is_completion_transition(Some("in_progress"), "blocked"));
        assert!(!is_completion_transition(Some("planning"), "review"));
    }

    /* ---- fit_target_height（窗口「只增不减」语义） ---- */

    #[test]
    fn fit_target_height_returns_content_height() {
        /* 双向：内容高度始终为目标（放大或缩小），前端负责「用户拉伸不缩小」 */
        assert_eq!(fit_target_height(500.0), 500.0);
        assert_eq!(fit_target_height(640.0), 640.0);
        assert_eq!(fit_target_height(400.0), 400.0);
        assert_eq!(fit_target_height(300.0), 300.0);
    }

    #[test]
    fn fit_target_height_clamps_to_min() {
        /* 低于最小高度 → clamp 到 160 */
        assert_eq!(fit_target_height(50.0), 160.0);
    }

    /* ---- WSL archive 命令 ---- */

    #[test]
    fn wsl_archive_command_builds_wsl_exe_args() {
        let (distro, project, script) = wsl_archive_command(
            "Ubuntu",
            r"\\wsl$\Ubuntu\home\alice\proj",
            r"\\wsl$\Ubuntu\home\alice\proj\.trellis\scripts\task.py",
        )
        .unwrap();
        assert_eq!(distro, "Ubuntu");
        assert_eq!(project, "/home/alice/proj");
        assert_eq!(script, "/home/alice/proj/.trellis/scripts/task.py");
    }

    #[test]
    fn wsl_archive_command_rejects_non_wsl_unc_paths() {
        assert!(wsl_archive_command(
            "Ubuntu",
            r"C:\Users\alice\proj",
            r"C:\Users\alice\proj\.trellis\scripts\task.py",
        )
        .is_err());
    }

    #[test]
    fn completion_pending_event_carries_project_task_completed_at() {
        /* 集成：模拟 reducer 写入 pending，验证 payload 字段 */
        let mut store = RuntimeStore::default();
        let key = task_key("/repo/alpha", "07-demo");
        store
            .task_statuses
            .insert(key.clone(), "in_progress".into());
        /* 构造最小 scan::Task 手动走 reducer 逻辑（不经 build_runtime_snapshot） */
        let now = now_seconds();
        if is_completion_transition(
            store.task_statuses.get(&key).map(String::as_str),
            "completed",
        ) {
            store.pending_completions.push(TaskCompletedEvent {
                project: "/repo/alpha".into(),
                task_id: "07-demo".into(),
                completed_at: now,
            });
        }
        store.task_statuses.insert(key.clone(), "completed".into());
        assert_eq!(store.pending_completions.len(), 1);
        let ev = &store.pending_completions[0];
        assert_eq!(ev.project, "/repo/alpha");
        assert_eq!(ev.task_id, "07-demo");
        assert_eq!(ev.completed_at, now);
        /* 第二次扫描（completed->completed）：不新增 pending */
        if is_completion_transition(
            store.task_statuses.get(&key).map(String::as_str),
            "completed",
        ) {
            store.pending_completions.push(TaskCompletedEvent {
                project: "/repo/alpha".into(),
                task_id: "07-demo".into(),
                completed_at: now,
            });
        }
        assert_eq!(store.pending_completions.len(), 1);
    }

    // 构造一个 roots 指向临时项目的 AppState，供归档校验测试使用
    fn state_with_project(project: &Path) -> AppState {
        AppState {
            config: Mutex::new(AppConfig {
                roots: vec![project.to_string_lossy().into_owned()],
                dynamic_projects: vec![],
                initialized: true,
                always_on_top: false,
                wsl_distro: None,
            }),
            runtime: Mutex::new(RuntimeStore::default()),
            runtime_coord: RuntimeCoordinator::new(),
            projects_cache: Mutex::new(ProjectsCache::default()),
            codegraph_cache: Mutex::new(CodeGraphCache::default()),
            codegraph_epoch: AtomicU64::new(0),
        }
    }

    #[test]
    fn project_cache_hides_deleted_projects_and_rediscovers_on_demand() {
        let root = std::env::temp_dir().join(format!(
            "trellis-card-projects-cache-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let (old, new) = (root.join("old"), root.join("new"));
        std::fs::create_dir_all(old.join(".trellis/tasks")).unwrap();
        let state = state_with_project(&root);
        assert_eq!(cached_discover_all(&state), vec![old.clone()]);

        /* 新项目等到重新发现才出现；已删除的项目命中缓存时也立即消失。 */
        std::fs::create_dir_all(new.join(".trellis/research")).unwrap();
        std::fs::remove_dir_all(&old).unwrap();
        assert!(cached_discover_all(&state).is_empty());
        assert_eq!(refresh_discovered_projects(&state), vec![new.clone()]);
        assert_eq!(cached_discover_all(&state), vec![new.clone()]);

        /* config 变更后失效：移除 root 的项目不再被允许访问。 */
        assert!(is_allowed_project(&state, &new.to_string_lossy()));
        lock_or_recover(&state.config).roots.clear();
        invalidate_projects_cache(&state);
        assert!(!is_allowed_project(&state, &new.to_string_lossy()));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn runtime_reconcile_is_needed_only_while_state_can_expire() {
        let mut runtime = RuntimeStore::default();
        assert!(!runtime.has_expiring_state(1_000));

        runtime.actions.insert(
            "p::t".into(),
            ActionRecord {
                action: TrellisAction::Implement,
                updated_at: 1_000,
            },
        );
        assert!(runtime.has_expiring_state(1_000));
        assert!(!runtime.has_expiring_state(1_000_000));

        runtime
            .sessions
            .apply(HookEvent::working("s", "p", Some("t"), 1_000));
        assert!(runtime.has_expiring_state(1_000_000));
    }

    fn archive_fixture(tag: &str) -> (std::path::PathBuf, AppState) {
        let root = std::env::temp_dir().join(format!(
            "trellis-card-archive-{}-{}",
            tag,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let project = root.join("alpha");
        std::fs::create_dir_all(project.join(".trellis/tasks/02-27-user-login")).unwrap();
        std::fs::create_dir_all(project.join(".trellis/scripts")).unwrap();
        std::fs::write(
            project.join(".trellis/scripts/task.py"),
            "#!/usr/bin/env python3\n",
        )
        .unwrap();
        (root, state_with_project(&project))
    }

    #[test]
    fn resolve_archivable_task_accepts_active_task() {
        let (root, state) = archive_fixture("accept");
        let project = root.join("alpha");
        std::fs::write(
            project.join(".trellis/tasks/02-27-user-login/task.json"),
            r#"{"id":"02-27-user-login","status":"completed"}"#,
        )
        .unwrap();

        let (proj, script) =
            resolve_archivable_task(&state, &project.to_string_lossy(), "02-27-user-login")
                .unwrap();
        assert_eq!(proj, project);
        assert_eq!(script, project.join(".trellis/scripts/task.py"));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn resolve_archivable_task_rejects_missing_task() {
        let (root, state) = archive_fixture("missing");
        let project = root.join("alpha");
        let err = resolve_archivable_task(&state, &project.to_string_lossy(), "no-such-task")
            .unwrap_err();
        assert!(err.contains("Task does not exist"));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn resolve_archivable_task_rejects_missing_script() {
        let (root, state) = archive_fixture("noscript");
        let project = root.join("alpha");
        std::fs::write(
            project.join(".trellis/tasks/02-27-user-login/task.json"),
            r#"{"id":"02-27-user-login","status":"completed"}"#,
        )
        .unwrap();
        std::fs::remove_file(project.join(".trellis/scripts/task.py")).unwrap();

        let err = resolve_archivable_task(&state, &project.to_string_lossy(), "02-27-user-login")
            .unwrap_err();
        assert!(err.contains("Project is missing Trellis script"));
        std::fs::remove_dir_all(&root).unwrap();
    }

    /* ---------- Hook 端到端集成测试 ----------
    打通完整链路：真实 payload → parse_hook_payload → IPC 编解码 → SessionRegistry 应用
    → build_runtime_snapshot 反映到前端可读的运行时快照。 */

    fn hook_fixture(tag: &str) -> (std::path::PathBuf, AppState) {
        let root = std::env::temp_dir().join(format!(
            "trellis-card-hook-e2e-{}-{}",
            tag,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let project = root.join("alpha");
        std::fs::create_dir_all(project.join(".trellis/tasks/02-27-user-login")).unwrap();
        std::fs::write(
            project.join(".trellis/tasks/02-27-user-login/task.json"),
            r#"{"id":"02-27-user-login","title":"User login","status":"in_progress"}"#,
        )
        .unwrap();
        /* normalize 对齐 parse_hook_payload 的路径输出（/var ↔ /private/var，去 Windows \\?\ 前缀） */
        let project = platform::normalize_path(&project);
        (root, state_with_project(&project))
    }

    #[test]
    fn hook_payload_reaches_runtime_snapshot_end_to_end() {
        let (root, state) = hook_fixture("flow");
        let project = platform::normalize_path(&root.join("alpha"));
        let project_str = project.to_string_lossy().into_owned();
        // Windows 路径含反斜杠，JSON 里要转义，否则 "invalid escape"
        let project_json = project_str.replace('\\', "\\\\");

        /* 1) 真实 Codex 风格 payload → 解析成 HookEvent */
        let payload = format!(
            r#"{{
              "hook_event_name": "PreToolUse",
              "session_id": "sess-1",
              "agent": "codex",
              "cwd": "{project_json}",
              "task_id": "02-27-user-login",
              "tool_name": "Bash",
              "command": "cargo test",
              "timestamp": 1000
            }}"#
        );
        let overrides = crate::hook_cli::HookOverrides {
            agent: None,
            event: None,
            session: None,
            project: None,
            task: None,
        };
        let event =
            crate::hook_cli::parse_hook_payload(&payload, &overrides).expect("payload 应解析成功");
        assert_eq!(event.session_id, "sess-1");
        assert_eq!(event.task_id.as_deref(), Some("02-27-user-login"));
        assert_eq!(event.event_name, "PreToolUse");

        /* 2) IPC 编解码往返：模拟 hook → socket/队列 → 后端 */
        let encoded = ipc::encode_event(&event).unwrap();
        let decoded = ipc::decode_event(encoded.trim()).unwrap();
        assert_eq!(decoded, event);

        /* 3) 应用事件到 SessionRegistry（apply_hook_events 的核心状态迁移；
        不调用 register_dynamic_project——那会写真实配置文件，测试必须隔离） */
        let mut runtime = lock_or_recover(&state.runtime);
        assert!(runtime.sessions.apply(decoded.clone()));
        drop(runtime);

        /* 4) 运行时快照应包含该会话活动（前端 agent-state-changed 的数据源）。
        state_with_project 已把临时项目设为 root，build_runtime_snapshot 会扫描到它。 */
        let snapshot = build_runtime_snapshot(&state);
        let expected_key = format!("{}::02-27-user-login", project_str);
        assert_eq!(snapshot.focus_key, Some(expected_key));
        let activity = snapshot
            .project_activities
            .iter()
            .find(|a| a.session_id == "sess-1");
        assert!(activity.is_some(), "快照应包含 hook 会话活动");
        assert_eq!(activity.unwrap().project, project_str);

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn scan_specs_in_root_discovers_both_root_and_subdirectories() {
        let root = std::env::temp_dir().join(format!("trellis-card-specs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let spec_root = root.join(".trellis/spec");
        std::fs::create_dir_all(spec_root.join("frontend")).unwrap();
        std::fs::create_dir_all(spec_root.join("guides")).unwrap();

        // 1. Root spec files (introduced in Lean Trellis v1.0.5 like design-system.md & index.md)
        std::fs::write(
            spec_root.join("design-system.md"),
            "# Design System Spec\n\nColor Palette:\n- primary: indigo\n",
        )
        .unwrap();
        std::fs::write(
            spec_root.join("index.md"),
            "# Project Guidelines Overview\n",
        )
        .unwrap();

        // 2. Subdirectory spec files
        std::fs::write(
            spec_root.join("frontend/components.md"),
            "# Component Guidelines\n",
        )
        .unwrap();
        std::fs::write(
            spec_root.join("guides/pre-implementation-checklist.md"),
            "# Checklist\n",
        )
        .unwrap();

        let specs = scan_specs_in_root(&spec_root);

        // Assert that root specs are discovered and categorized under "spec"
        let ds = specs.iter().find(|s| s.path == "design-system.md");
        assert!(
            ds.is_some(),
            "design-system.md should be discovered at root"
        );
        let ds_spec = ds.unwrap();
        assert_eq!(ds_spec.category, "spec");
        assert_eq!(ds_spec.name, "design-system");

        let idx = specs.iter().find(|s| s.path == "index.md");
        assert!(idx.is_some(), "index.md at root should be discovered");
        assert_eq!(idx.unwrap().name, "Overview");
        assert_eq!(idx.unwrap().category, "spec");

        // Assert that subdirectory specs are discovered under their respective category
        let comp = specs.iter().find(|s| s.path == "frontend/components.md");
        assert!(comp.is_some());
        assert_eq!(comp.unwrap().category, "frontend");

        let guide = specs
            .iter()
            .find(|s| s.path == "guides/pre-implementation-checklist.md");
        assert!(guide.is_some());
        assert_eq!(guide.unwrap().category, "guides");

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn codegraph_containment_rejects_unscanned_project() {
        let (root, state) = hook_fixture("codegraph-auth");
        let allowed = platform::normalize_path(&root.join("alpha"));
        assert!(is_allowed_project(&state, &allowed.to_string_lossy()));
        assert!(!is_allowed_project(&state, "/tmp/not-an-allowed-project"));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn codegraph_cache_evicts_lru_and_invalidation_rejects_stale_builds() {
        let base = std::env::temp_dir().join(format!("trellis-card-lru-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let mut cache = CodeGraphCache::default();
        let mut dirs = Vec::new();
        for name in ["one", "two", "three"] {
            let dir = base.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            dirs.push(dir);
        }
        let graph = Arc::new(codegraph::build_or_refresh_cache(&dirs[0], None));
        cache.insert(dirs[0].clone(), graph.clone());
        cache.insert(dirs[1].clone(), graph.clone());
        assert!(cache.get(&dirs[0]).is_some()); // make project one MRU
        cache.insert(dirs[2].clone(), graph.clone());
        assert!(!cache.entries.contains_key(&dirs[1]));
        assert!(cache.entries.contains_key(&dirs[0]));
        assert!(cache.entries.contains_key(&dirs[2]));
        assert_eq!(cache.entries.len(), CODEGRAPH_CACHE_CAP);

        let (_, state) = hook_fixture("cache-invalidation");
        state
            .codegraph_cache
            .lock()
            .unwrap()
            .insert(dirs[0].clone(), graph.clone());
        let old_epoch = state.codegraph_epoch.load(Ordering::SeqCst);
        invalidate_codegraph_cache(&state);
        assert_eq!(state.codegraph_epoch.load(Ordering::SeqCst), old_epoch + 1);
        assert!(!store_codegraph_cache(
            &state,
            old_epoch,
            dirs[1].clone(),
            graph
        ));
        assert!(state.codegraph_cache.lock().unwrap().entries.is_empty());
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn lazy_spec_listing_searches_content_and_rejects_escaping_paths() {
        let root =
            std::env::temp_dir().join(format!("trellis-card-lazy-spec-{}", std::process::id()));
        let spec_root = root.join(".trellis/spec/tauri");
        std::fs::create_dir_all(&spec_root).unwrap();
        std::fs::write(
            spec_root.join("ipc.md"),
            "# Durable boundary\nneedle-in-body\n",
        )
        .unwrap();

        let summaries = list_specs_for_project_filtered(&root, false, Some("needle-in-body"));
        assert_eq!(summaries.len(), 1);
        assert!(summaries[0].content.is_empty());
        assert_eq!(
            read_spec_content(&root, "tauri/ipc.md").unwrap(),
            "# Durable boundary\nneedle-in-body\n"
        );
        assert!(read_spec_content(&root, "../outside.md").is_err());
        assert!(read_spec_content(&root, "/etc/passwd").is_err());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn lazy_task_metadata_is_body_free_and_selected_documents_are_truncated() {
        let root =
            std::env::temp_dir().join(format!("trellis-card-lazy-task-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("research")).unwrap();
        // Invalid UTF-8 proves metadata enumeration does not read document bodies.
        std::fs::write(root.join("prd.md"), [0xff, 0xfe]).unwrap();
        std::fs::write(root.join("research/topic.md"), "# research body").unwrap();

        let metadata = collect_doc_metadata(&root);
        assert_eq!(metadata.len(), 2);
        assert_eq!(metadata[0].name, "prd.md");
        assert_eq!(metadata[0].label, "PRD");
        assert!(metadata.iter().all(|doc| doc.content.is_empty()));
        assert_eq!(
            read_task_document(&root, "research/topic.md").unwrap(),
            "# research body"
        );
        assert!(read_task_document(&root, "prd.md").is_err());

        let unicode = "界".repeat(MAX_TASK_DOC_CHARS + 7);
        std::fs::write(root.join("large.md"), &unicode).unwrap();
        let truncated = read_task_document(&root, "large.md").unwrap();
        assert!(truncated.starts_with(&"界".repeat(MAX_TASK_DOC_CHARS)));
        assert!(truncated.ends_with("...(Document truncated due to length)"));
        assert_eq!(
            truncated
                .trim_end_matches("\n\n...(Document truncated due to length)")
                .chars()
                .count(),
            MAX_TASK_DOC_CHARS
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn lazy_task_document_paths_reject_traversal_absolute_and_symlink_escape() {
        let root =
            std::env::temp_dir().join(format!("trellis-card-lazy-path-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let task_dir = root.join("task");
        let outside = root.join("outside.md");
        std::fs::create_dir_all(task_dir.join("research")).unwrap();
        std::fs::write(task_dir.join("prd.md"), "safe").unwrap();
        std::fs::write(&outside, "outside").unwrap();

        assert!(resolve_task_document_path(&task_dir, "../outside.md").is_err());
        assert!(resolve_task_document_path(&task_dir, "/etc/passwd").is_err());
        assert!(resolve_task_document_path(&task_dir, "research/../../outside.md").is_err());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, task_dir.join("research/escape.md")).unwrap();
            assert!(resolve_task_document_path(&task_dir, "research/escape.md").is_err());
        }
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn task_directory_resolution_handles_active_archived_and_research_tasks() {
        let root = std::env::temp_dir().join(format!(
            "trellis-card-task-locations-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        for rel in [
            ".trellis/tasks/active-task",
            ".trellis/tasks/archive/2026-03/archived-task",
            ".trellis/research/research-task",
        ] {
            std::fs::create_dir_all(root.join(rel)).unwrap();
        }
        assert_eq!(
            resolve_task_directory(&root, "active-task").unwrap(),
            root.join(".trellis/tasks/active-task")
                .canonicalize()
                .unwrap()
        );
        assert_eq!(
            resolve_task_directory(&root, "archive/2026-03/archived-task").unwrap(),
            root.join(".trellis/tasks/archive/2026-03/archived-task")
                .canonicalize()
                .unwrap()
        );
        assert_eq!(
            resolve_task_directory(&root, "research/research-task").unwrap(),
            root.join(".trellis/research/research-task")
                .canonicalize()
                .unwrap()
        );
        assert!(resolve_task_directory(&root, "../outside").is_err());
        std::fs::remove_dir_all(&root).unwrap();
    }
}
