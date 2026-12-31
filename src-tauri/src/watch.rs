// 文件系统监听：项目 .trellis/tasks/**/task.json 变化时向前端 emit "tasks-changed"。
// 与 Agent 活动采集（全局 Hook）分工：本模块只负责任务文件变化。
use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use tauri::{Emitter, Manager};

const DEBOUNCE: Duration = Duration::from_millis(300);
const CODE_DEBOUNCE: Duration = Duration::from_millis(800);
const REDISCOVER: Duration = Duration::from_secs(60);
const EVENT: &str = "tasks-changed";
const RUNTIME_EVENT: &str = "runtime-reconciliation-needed";
const CODEGRAPH_EVENT: &str = "codegraph-changed";

pub fn is_relevant_task_event(path: &Path) -> bool {
    let comps: Vec<String> = path
        .components()
        .map(|component| component.as_os_str().to_string_lossy().into_owned())
        .collect();
    let Some(index) = comps
        .windows(3)
        .position(|parts| parts[0] == ".trellis" && (parts[1] == "tasks" || parts[1] == "research") && !parts[2].is_empty())
    else {
        return false;
    };
    let is_research_root = comps[index + 1] == "research";
    let after_category = &comps[index + 2..];
    if after_category.is_empty() {
        return false;
    }

    let rest = if after_category[0] == "archive" {
        if after_category.len() >= 4 && after_category[1].chars().all(|c| c.is_ascii_digit() || c == '-') {
            &after_category[3..]
        } else if after_category.len() >= 3 {
            &after_category[2..]
        } else {
            return false;
        }
    } else {
        &after_category[1..]
    };

    if rest.len() == 1 {
        let file = rest[0].as_str();
        return matches!(
            file,
            "task.json"
                | "prd.md"
                | "design.md"
                | "implement.md"
                | "implement.jsonl"
                | "check.jsonl"
        ) || (file.starts_with("acceptance-report-") && file.ends_with(".md"))
          || (is_research_root && file.ends_with(".md"));
    }
    rest.len() == 2 && rest[0] == "research" && rest[1].ends_with(".md")
}

// 当前所有 roots 下发现的项目的 .trellis 目录与主要源码目录集合
fn discover_watch_dirs(app: &tauri::AppHandle) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let code_subdirs = [
        "src",
        "src-tauri/src",
        "app",
        "lib",
        "server",
        "backend",
        "frontend",
        "scripts",
    ];
    for proj in crate::refresh_discovered_projects(&app.state::<crate::AppState>()) {
        let trellis = proj.join(".trellis");
        if trellis.is_dir() {
            dirs.push(trellis);
        }
        for sub in code_subdirs {
            let candidate = proj.join(sub);
            if candidate.is_dir() {
                dirs.push(candidate);
            }
        }
    }
    dirs
}

// 对齐监听集合与发现结果；返回集合是否有增删
fn sync_watches(
    app: &tauri::AppHandle,
    watcher: &mut RecommendedWatcher,
    watched: &mut Vec<PathBuf>,
) -> bool {
    let desired = discover_watch_dirs(app);
    let mut changed = false;
    // 摘除已消失的项目
    watched.retain(|p| {
        if desired.contains(p) {
            true
        } else {
            let _ = watcher.unwatch(p);
            changed = true;
            false
        }
    });
    // 监听新出现的项目
    for dir in desired {
        if !watched.contains(&dir) {
            match watcher.watch(&dir, RecursiveMode::Recursive) {
                Ok(()) => {
                    watched.push(dir);
                    changed = true;
                }
                Err(e) => eprintln!("[watch] Failed to watch {}: {}", dir.display(), e),
            }
        }
    }
    changed
}

pub fn spawn_watcher(app: tauri::AppHandle) {
    std::thread::spawn(move || {
        let (tx, rx) = mpsc::channel();
        let mut watcher = match RecommendedWatcher::new(
            move |res| {
                let _ = tx.send(res);
            },
            notify::Config::default(),
        ) {
            Ok(w) => w,
            Err(e) => {
                eprintln!("[watch] Failed to create watcher: {}", e);
                return;
            }
        };
        let mut watched: Vec<PathBuf> = Vec::new();
        sync_watches(&app, &mut watcher, &mut watched);
        println!("[watch] Started, watching {} .trellis directories", watched.len());

        let mut dirty_at: Option<Instant> = None;
        let mut code_dirty_at: Option<Instant> = None;
        let mut last_tick = Instant::now();
        loop {
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(Ok(event)) => {
                    if event.paths.iter().any(|p| is_relevant_task_event(p)) {
                        dirty_at = Some(Instant::now());
                    }
                    if event
                        .paths
                        .iter()
                        .any(|p| crate::codegraph::is_relevant_code_file(p))
                    {
                        code_dirty_at = Some(Instant::now());
                    }
                }
                Ok(Err(e)) => eprintln!("[watch] Event error: {}", e),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
            // 去抖：300ms 无新事件后合并 emit 一次
            if let Some(t) = dirty_at {
                if t.elapsed() >= DEBOUNCE {
                    dirty_at = None;
                    let _ = app.emit(EVENT, ());
                    let _ = app.emit(RUNTIME_EVENT, ());
                    crate::request_runtime_flush(&app);
                }
            }
            if let Some(t) = code_dirty_at {
                if t.elapsed() >= CODE_DEBOUNCE {
                    code_dirty_at = None;
                    let _ = app.emit(CODEGRAPH_EVENT, ());
                }
            }
            // 每 60s 重新发现项目：增删时更新监听并通知前端（roots 变化靠这里收敛）
            if last_tick.elapsed() >= REDISCOVER {
                last_tick = Instant::now();
                if sync_watches(&app, &mut watcher, &mut watched) {
                    println!(
                        "[watch] Project set changed ({} projects), emitting tasks-changed",
                        watched.len()
                    );
                    let _ = app.emit(EVENT, ());
                    let _ = app.emit(RUNTIME_EVENT, ());
                    crate::request_runtime_flush(&app);
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_relevant_task_artifacts_and_rejects_unrelated_files() {
        assert!(is_relevant_task_event(Path::new(
            "/x/proj/.trellis/tasks/01-a/task.json"
        )));
        assert!(is_relevant_task_event(Path::new(
            "/x/proj/.trellis/tasks/archive/01-a/task.json"
        )));
        assert!(is_relevant_task_event(Path::new(
            "/x/proj/.trellis/tasks/01-a/prd.md"
        )));
        assert!(is_relevant_task_event(Path::new(
            "/x/proj/.trellis/tasks/01-a/research/source.md"
        )));
        assert!(is_relevant_task_event(Path::new(
            "/x/proj/.trellis/tasks/01-a/acceptance-report-final.md"
        )));
        assert!(!is_relevant_task_event(Path::new(
            "/x/proj/.trellis/journal/prd.md"
        )));
        assert!(!is_relevant_task_event(Path::new(
            "/x/proj/.trellis/tasks/01-a/notes.txt"
        )));
        assert!(!is_relevant_task_event(Path::new(
            "/x/proj/.trellis/journal/task.json"
        )));
        assert!(!is_relevant_task_event(Path::new(
            "/x/proj/.trellis/tasks/01-a"
        )));
        assert!(!is_relevant_task_event(Path::new("/x/proj/task.json")));

        // Lean Trellis tasks (.trellis/research/<slug>/...)
        assert!(is_relevant_task_event(Path::new(
            "/x/proj/.trellis/research/support-lean/implement.md"
        )));
        assert!(is_relevant_task_event(Path::new(
            "/x/proj/.trellis/research/support-lean/prd.md"
        )));
        assert!(is_relevant_task_event(Path::new(
            "/x/proj/.trellis/research/support-lean/notes.md"
        )));
        assert!(is_relevant_task_event(Path::new(
            "/x/proj/.trellis/research/archive/2026-10/old-feature/prd.md"
        )));
        assert!(is_relevant_task_event(Path::new(
            "/x/proj/.trellis/tasks/archive/2026-08/01-a/task.json"
        )));
        assert!(!is_relevant_task_event(Path::new(
            "/x/proj/.trellis/research/README.md"
        )));
        assert!(!is_relevant_task_event(Path::new(
            "/x/proj/.trellis/research/support-lean"
        )));
    }
}
