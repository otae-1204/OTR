use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use notify::event::{AccessKind, AccessMode, EventKind};
use notify::{RecursiveMode, Watcher};
use tauri::AppHandle;

use crate::error::Result;
use crate::{run_scan, AppState};

/// 只扫有动静的 Agent 时,隔这么久也要捎带全部扫一遍。
///
/// 有些变化没有对应的监听:启动之后才装的 Agent(目录当时还不存在)、别的机器上产生的
/// Cursor 用量。以前任何文件一变就全扫,它们是搭便车更新的,不能因为只扫对应 Agent
/// 就再也不更新。一分钟也正好是 Cursor 自己的联网节流间隔。
const FULL_SWEEP: Duration = Duration::from_secs(60);

/// 一个监听目标,以及它变动时该扫的 Agent
#[derive(Debug, Clone, PartialEq)]
pub struct Target {
    agent: String,
    path: PathBuf,
}

/// 句柄持有者可在运行时更换监听目标(设置里启停/增删自定义 Agent 后调用)
#[derive(Clone)]
pub struct WatcherHandle {
    tx: mpsc::Sender<Vec<Target>>,
}

impl WatcherHandle {
    pub fn rewatch(&self, targets: Vec<Target>) {
        let _ = self.tx.send(targets);
    }
}

/// 汇总当前应监听的目标:内置 + 自定义,只含已启用且检测到的
pub fn current_targets(state: &AppState, settings: &crate::settings::Settings) -> Vec<Target> {
    let customs = crate::providers::build_customs(settings);
    let mut out = Vec::new();
    for p in state
        .providers
        .iter()
        .map(|b| b.as_ref())
        .chain(customs.iter().map(|b| b.as_ref()))
    {
        if !settings.is_enabled(p.id()) || !p.detect() {
            continue;
        }
        out.extend(p.watch_paths().into_iter().map(|path| Target {
            agent: p.id().to_string(),
            path,
        }));
    }
    out
}

/// 一批事件里要扫的范围
#[derive(Debug, Default, PartialEq)]
struct Pending {
    everything: bool,
    agents: HashSet<String>,
}

impl Pending {
    fn is_empty(&self) -> bool {
        !self.everything && self.agents.is_empty()
    }
}

/// 事件路径 → 该扫哪个 Agent
#[derive(Default)]
struct Routes {
    /// 目录目标:其下任何变化都算
    dirs: Vec<(PathBuf, String)>,
    /// 文件目标:监听的是它所在的目录,要按完整路径认
    files: Vec<(PathBuf, String)>,
    /// 实际挂的监听:路径 → 是否递归
    watches: BTreeMap<PathBuf, bool>,
}

impl Routes {
    fn new(targets: &[Target]) -> Self {
        let mut routes = Self::default();
        for Target { agent, path } in targets {
            if path.is_dir() {
                routes.watches.insert(path.clone(), true);
                for p in spellings(path) {
                    routes.dirs.push((p, agent.clone()));
                }
                continue;
            }
            // SQLite 的 -wal 在对方启动前往往不存在,直接监听会挂不上,之后就一直收不到。
            // 所以监听所在目录(不递归),再按文件名挑。
            let (Some(name), Some(parent)) = (path.file_name(), path.parent()) else {
                continue;
            };
            if path.extension().is_none() || !parent.is_dir() {
                continue; // 还不存在的目录:等 FULL_SWEEP 或重新挂监听
            }
            routes.watches.entry(parent.to_path_buf()).or_insert(false);
            for dir in spellings(parent) {
                routes.files.push((dir.join(name), agent.clone()));
            }
        }
        routes
    }

    /// 认不出的一律全扫:多扫一轮只是慢一点,漏扫则是数字不更新
    fn note(&self, event: &notify::Result<notify::Event>, pending: &mut Pending) {
        let Ok(event) = event else {
            pending.everything = true;
            return;
        };
        // 只是打开或读过,没有写入。Linux 上我们自己扫描时打开日志也会触发这类事件,
        // 不滤掉就会自己叫醒自己,每 2 秒扫一遍停不下来
        if let EventKind::Access(kind) = event.kind {
            if kind != AccessKind::Close(AccessMode::Write) {
                return;
            }
        }
        if event.need_rescan() || event.paths.is_empty() {
            pending.everything = true;
            return;
        }
        for path in &event.paths {
            let hits: Vec<&String> = self
                .files
                .iter()
                .filter(|(file, _)| file == path)
                .chain(self.dirs.iter().filter(|(dir, _)| path.starts_with(dir)))
                .map(|(_, agent)| agent)
                .collect();
            let sibling = || {
                self.files
                    .iter()
                    .any(|(file, _)| file.parent() == path.parent() || file.parent() == Some(path))
            };
            if !hits.is_empty() {
                pending.agents.extend(hits.into_iter().cloned());
            } else if !sibling() {
                pending.everything = true;
            }
        }
    }
}

/// 事件里的路径可能是解析过符号链接的写法(macOS 的 /var → /private/var),两种都要认
fn spellings(path: &Path) -> Vec<PathBuf> {
    let mut out = vec![path.to_path_buf()];
    if let Ok(real) = path.canonicalize() {
        if real != path {
            out.push(real);
        }
    }
    out
}

/// 监听所有已启用 Provider 的数据目录;防抖 2 秒后对有变动的 Agent 做一次增量扫描。
/// 收到 rewatch 消息时整体重建 watcher(旧监听随实例 drop 注销)
pub fn start(app: AppHandle) -> Result<WatcherHandle> {
    let (target_tx, target_rx) = mpsc::channel::<Vec<Target>>();
    let (evt_tx, evt_rx) = mpsc::channel::<notify::Result<notify::Event>>();

    std::thread::spawn(move || {
        let watch = |routes: &Routes| {
            let tx = evt_tx.clone();
            let mut watcher = notify::recommended_watcher(move |res| {
                let _ = tx.send(res);
            })
            .ok()?;
            for (path, recursive) in &routes.watches {
                let mode = if *recursive {
                    RecursiveMode::Recursive
                } else {
                    RecursiveMode::NonRecursive
                };
                if let Err(e) = watcher.watch(path, mode) {
                    eprintln!("[watch] {}: {}", path.display(), e);
                }
            }
            Some(watcher)
        };
        // 阻塞等待首组监听目标(setup 后立刻会收到),之后在循环里响应 rewatch
        let Ok(targets) = target_rx.recv() else {
            return;
        };
        let mut routes = Routes::new(&targets);
        let mut _watcher = watch(&routes);
        let mut pending = Pending::default();
        let mut last_scan = Instant::now() - Duration::from_secs(10);
        let mut last_sweep = Instant::now();

        loop {
            // 运行时更换监听目标
            if let Ok(targets) = target_rx.try_recv() {
                routes = Routes::new(&targets);
                _watcher = watch(&routes);
            }

            // 事件防抖;空闲时 1.5s 醒一次检查 rewatch 队列
            let wait = if pending.is_empty() { 1500 } else { 500 };
            match evt_rx.recv_timeout(Duration::from_millis(wait)) {
                Ok(event) => {
                    routes.note(&event, &mut pending);
                    while let Ok(event) = evt_rx.try_recv() {
                        routes.note(&event, &mut pending);
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(_) => break,
            }

            if !pending.is_empty() && last_scan.elapsed() >= Duration::from_secs(2) {
                let work = std::mem::take(&mut pending);
                last_scan = Instant::now();
                if work.everything || last_sweep.elapsed() >= FULL_SWEEP {
                    last_sweep = Instant::now();
                    run_scan(&app, false, None);
                } else {
                    run_scan(&app, false, Some(&work.agents));
                }
            }
        }
    });
    Ok(WatcherHandle { tx: target_tx })
}

#[cfg(test)]
mod tests {
    use super::*;
    use notify::event::{CreateKind, DataChange, ModifyKind};
    use notify::Event;

    struct Dir(PathBuf);
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// claude 监听目录;opencode 监听一个库文件和它还不存在的 -wal
    fn setup(name: &str) -> (Dir, Routes) {
        let root = std::env::temp_dir().join(format!("otr-watch-{}-{name}", std::process::id()));
        std::fs::create_dir_all(root.join("claude/p")).unwrap();
        std::fs::create_dir_all(root.join("oc")).unwrap();
        std::fs::write(root.join("oc/opencode.db"), b"x").unwrap();
        let target = |agent: &str, path: &str| Target {
            agent: agent.into(),
            path: root.join(path),
        };
        let routes = Routes::new(&[
            target("claude", "claude"),
            target("opencode", "oc/opencode.db"),
            target("opencode", "oc/opencode.db-wal"),
            target("codex", "not-installed"),
        ]);
        (Dir(root), routes)
    }

    fn event(kind: EventKind, path: &Path) -> notify::Result<Event> {
        Ok(Event::new(kind).add_path(path.to_path_buf()))
    }

    fn route(routes: &Routes, ev: notify::Result<Event>) -> Pending {
        let mut pending = Pending::default();
        routes.note(&ev, &mut pending);
        pending
    }

    const WRITE: EventKind = EventKind::Modify(ModifyKind::Data(DataChange::Any));

    fn only(agent: &str) -> Pending {
        Pending {
            everything: false,
            agents: HashSet::from([agent.to_string()]),
        }
    }

    #[test]
    fn a_change_only_scans_its_own_agent() {
        let (dir, routes) = setup("own");
        let log = dir.0.join("claude/p/s.jsonl");
        assert_eq!(route(&routes, event(WRITE, &log)), only("claude"));
        // 监听之后才出现的 -wal 也要认得
        let wal = dir.0.join("oc/opencode.db-wal");
        let created = EventKind::Create(CreateKind::File);
        assert_eq!(route(&routes, event(created, &wal)), only("opencode"));
        // 同目录的无关文件不触发
        let noise = dir.0.join("oc/other.log");
        assert!(route(&routes, event(WRITE, &noise)).is_empty());
    }

    #[test]
    fn unclear_events_scan_everything() {
        let (dir, routes) = setup("unclear");
        let stranger = dir.0.join("elsewhere/x");
        assert!(route(&routes, event(WRITE, &stranger)).everything);
        assert!(route(&routes, Ok(Event::new(WRITE))).everything);
        assert!(route(&routes, Err(notify::Error::generic("overflow"))).everything);
    }

    #[test]
    fn reading_a_log_does_not_trigger_a_scan() {
        let (dir, routes) = setup("read");
        let log = dir.0.join("claude/p/s.jsonl");
        let open = EventKind::Access(AccessKind::Open(AccessMode::Any));
        assert!(route(&routes, event(open, &log)).is_empty());
        let written = EventKind::Access(AccessKind::Close(AccessMode::Write));
        assert_eq!(route(&routes, event(written, &log)), only("claude"));
    }
}
