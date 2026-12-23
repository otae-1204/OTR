pub mod commands;
pub mod cursor_session;
pub mod error;
pub mod limits;
pub mod lost_history;
pub mod model;
pub mod paths;
pub mod peak;
pub mod popover;
pub mod pricing;
pub mod providers;
pub mod settings;
pub mod store;
pub mod themes;
pub mod tray;
pub mod updater;
pub mod watcher;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard};

use tauri::{AppHandle, Emitter, Manager};

/// rescan 的合并调度:同一时刻只有一个扫描线程,连点托盘只会合并成一轮。
///
/// 协议简单但容易写错,所以单独抽出来 + 配单测:
/// - 请求方 fetch_add 登记 pending,prev == 0 且抢占到 worker 的那个线程负责开线程;
/// - worker 每轮 swap(0) 取走全部 pending(合并),跑完再看有没有新请求;
/// - 收尾处必须"先注销 worker 再确认 pending",否则会丢掉刚好卡在缝隙里的请求。
#[derive(Default)]
pub struct RescanGate {
    pending: AtomicUsize,
    worker: AtomicBool,
    full: AtomicBool,
}

pub enum RescanStep {
    Run { full: bool },
    Stop,
}

impl RescanGate {
    /// 登记一次请求;返回 true 表示调用方应当启动 worker 线程
    pub fn request(&self, full: bool) -> bool {
        if full {
            self.full.store(true, Ordering::SeqCst);
        }
        let prev = self.pending.fetch_add(1, Ordering::SeqCst);
        prev == 0 && !self.worker.swap(true, Ordering::SeqCst)
    }

    /// worker 取一轮任务;Stop 表示没有待跑请求了,线程可以退出
    pub fn next(&self) -> RescanStep {
        loop {
            if self.pending.swap(0, Ordering::SeqCst) > 0 {
                return RescanStep::Run {
                    full: self.full.swap(false, Ordering::SeqCst),
                };
            }
            self.worker.store(false, Ordering::SeqCst);
            if self.pending.load(Ordering::SeqCst) == 0 {
                return RescanStep::Stop;
            }
            if self.worker.swap(true, Ordering::SeqCst) {
                return RescanStep::Stop;
            }
        }
    }
}

use providers::{AgentProvider, FileCursor, ScanCtx};
use settings::Settings;
use store::Store;

pub struct AppState {
    pub store: Store,
    pub providers: Vec<Box<dyn AgentProvider>>,
    pub settings_path: PathBuf,
    pub settings: Mutex<Settings>,
    pub scan_meta: Mutex<ScanMeta>,
    /// 两条扫描通道各一把锁(见 `Lane`)
    pub scan_lock: Mutex<()>,
    pub network_scan_lock: Mutex<()>,
    /// 联网通道的合并调度:上一轮还没回来时,新请求只登记、不排队
    pub network_scan: RescanGate,
    pub watcher: Mutex<Option<watcher::WatcherHandle>>,
    /// rescan 去重:连点托盘不该排队一串全量扫描
    pub rescan: RescanGate,
    /// 额度页的内存缓存;后台线程按 refresh_secs 刷新
    pub limits: limits::LimitsCache,
    /// 同一时刻只允许一轮额度查询:后台轮询与手动刷新若并行,
    /// 会拿同一个刷新令牌各续期一次,后到的那次会因令牌已轮换而失败
    pub limits_round: Mutex<()>,
    /// 主窗口还没显示过,等首屏就绪(见 `show_main_once`)。启动最小化时一开始就是 false
    pub first_show: AtomicBool,
}

#[derive(Default)]
pub struct ScanMeta {
    pub cursors: HashMap<String, HashMap<String, FileCursor>>,
    pub states: HashMap<String, serde_json::Value>,
    /// 按天表已按小时表校正过、且之后没有新变化的 Agent(见 scan_and_store)
    pub reconciled: HashSet<String>,
}

/// 某个 Agent 在一次扫描之前的内存基线。扫描或落库失败时整份放回去。
#[derive(Clone)]
struct Baseline {
    cursors: HashMap<String, FileCursor>,
    state: serde_json::Value,
}

fn restore_baseline(scan_meta: &Mutex<ScanMeta>, id: &str, baseline: Baseline) {
    let mut meta = lock(scan_meta);
    meta.cursors.insert(id.to_string(), baseline.cursors);
    meta.states.insert(id.to_string(), baseline.state);
}

/// 取锁并容忍中毒。
///
/// 后台扫描线程一旦 panic,Mutex 会被 poison,之后每次 `.lock().unwrap()` 都继续 panic:
/// watcher 线程就是这样死掉的 —— 而它一死,托盘的"立即刷新"和自动刷新会**永久静默失效**,
/// 用户完全看不出来。这里这些共享数据(游标 / Provider state / 设置 / SQLite 连接)都是
/// 可以继续使用的普通值,拿回内部值远比连锁 panic 安全。
pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 从 panic payload 里取一句能打日志的话
fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic".to_string()
    }
}

pub fn run() {
    if updater::run_helper() {
        return;
    }
    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            tray::show_main(app);
        }))
        .plugin(tauri_plugin_dialog::init())
        .on_window_event(|window, event| {
            let app = window.app_handle();
            match (window.label(), event) {
                ("main", tauri::WindowEvent::CloseRequested { api, .. }) => {
                    api.prevent_close();
                    close_main(app);
                }
                (popover::LABEL, tauri::WindowEvent::CloseRequested { api, .. }) => {
                    api.prevent_close();
                    popover::hide(app);
                }
                (popover::LABEL, tauri::WindowEvent::Focused(false)) => popover::hide(app),
                _ => {}
            }
        })
        .setup(|app| {
            let dir = app.path().app_data_dir()?;
            std::fs::create_dir_all(&dir)?;
            // 历次改名迁移:com.otae.app / com.token-show.app 的数据搬进当前目录(旧应用需已关闭)
            if !dir.join("radar.db").exists() {
                'migration: for legacy_name in ["com.otae.app", "com.token-show.app"] {
                    let Some(legacy) = dir.parent().map(|p| p.join(legacy_name)) else {
                        continue;
                    };
                    if !legacy.is_dir() {
                        continue;
                    }
                    for db_name in ["otae.db", "token-show.db"] {
                        let src = legacy.join(db_name);
                        if src.exists() {
                            for ext in ["", "-wal", "-shm"] {
                                let from = legacy.join(format!("{db_name}{ext}"));
                                if from.exists() {
                                    let _ =
                                        std::fs::copy(&from, dir.join(format!("radar.db{ext}")));
                                }
                            }
                            let _ = std::fs::copy(
                                legacy.join("settings.json"),
                                dir.join("settings.json"),
                            );
                            break 'migration;
                        }
                    }
                }
            }
            let store = Store::open(&dir.join("radar.db"))?;
            let settings_path = dir.join("settings.json");
            let settings = Settings::load(&settings_path);
            // 启动时最小化:设置里声明了很久,但以前 Rust 侧从来没有读过它
            let just_updated = updater::setup(app.handle());
            let start_minimized = settings.start_minimized && !just_updated;
            app.manage(AppState {
                store,
                providers: providers::all_providers(),
                settings_path,
                settings: Mutex::new(settings),
                scan_meta: Mutex::new(ScanMeta::default()),
                scan_lock: Mutex::new(()),
                network_scan_lock: Mutex::new(()),
                network_scan: RescanGate::default(),
                watcher: Mutex::new(None),
                rescan: RescanGate::default(),
                limits: limits::LimitsCache::default(),
                limits_round: Mutex::new(()),
                first_show: AtomicBool::new(!start_minimized),
            });
            match_window_background(app.handle());
            #[cfg(target_os = "macos")]
            if let Some(window) = app.get_webview_window("main") {
                hide_traffic_lights(&window);
            }
            tray::setup(app.handle())?;
            let handle = app.handle().clone();
            std::thread::spawn(move || {
                std::thread::sleep(FIRST_SHOW_DEADLINE);
                show_main_once(&handle);
                // 等主窗口出来了再建,不跟首屏抢
                popover::prewarm(&handle);
            });
            let handle = watcher::start(app.handle().clone())?;
            {
                let state = app.state::<AppState>();
                *lock(&state.watcher) = Some(handle.clone());
                let settings = lock(&state.settings).clone();
                handle.rewatch(watcher::current_targets(&state, &settings));
            }
            let handle = app.handle().clone();
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(400));
                run_scan(&handle, false, None);
            });
            // 额度轮询:**独立线程**,不挂在 watcher 的 2 秒 tick 上 ——
            // 网络 I/O 进热路径会让文件监听被拖慢,而且额度本来也不需要秒级新鲜度。
            let handle = app.handle().clone();
            std::thread::spawn(move || limits_loop(handle));
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::show_main_when_ready,
            commands::list_agents,
            commands::get_summary,
            commands::get_range_summary,
            commands::get_daily,
            commands::get_hour_profile,
            commands::get_sessions,
            commands::rescan,
            commands::get_settings,
            commands::list_models,
            commands::save_settings,
            commands::get_limits,
            commands::refresh_limits,
            commands::list_limit_accounts,
            commands::save_limit_account,
            commands::delete_limit_account,
            commands::set_limit_provider,
            commands::list_limit_credentials,
            commands::save_limit_credential,
            commands::delete_limit_credential,
            commands::open_cookie_guide,
            commands::capture_console_cookie,
            commands::list_themes,
            commands::get_themes_dir,
            commands::import_agent_icon,
            commands::clear_agent_icon,
            commands::agent_icon_data,
            commands::check_update,
            commands::install_update,
            commands::open_releases,
            popover::tray_popover_fit,
            popover::tray_popover_act,
        ])
        .build(tauri::generate_context!())
        .expect("error while running OTR")
        .run(|_app, _event| {
            // macOS 上从程序坞或访达再次打开时,系统不启动第二个进程,只发这个事件
            #[cfg(target_os = "macos")]
            if let tauri::RunEvent::Reopen { .. } = _event {
                tray::show_main(_app);
            }
        });
}

/// 前端自己最多等 1 秒就会要求显示,这里只防它根本没跑起来:窗口再空也得让用户看见
const FIRST_SHOW_DEADLINE: std::time::Duration = std::time::Duration::from_secs(3);

/// 主窗口创建时是隐藏的,首屏画好才显示,避免先闪一下白屏。
/// 只在第一次生效:之后窗口显不显示由用户决定,不能把刚收起来的窗口又弹出来。
fn show_main_once(app: &AppHandle) {
    if app.state::<AppState>().first_show.load(Ordering::SeqCst) {
        tray::show_main(app);
    }
}

fn close_main(app: &AppHandle) {
    let to_tray = app
        .try_state::<AppState>()
        .is_some_and(|state| lock(&state.settings).close_to_tray);
    if to_tray {
        tray::hide_main(app);
    } else {
        // 只关主窗口不够:登录窗或教程窗还开着时,程序会留在后台,而主窗口已经没了、再也叫不出来
        app.exit(0);
    }
}

/// 窗口按钮三个平台都由页面自己画,macOS 上把系统那三个藏起来。
/// 不改成无边框窗口:那样会丢掉系统的圆角、阴影和边缘缩放
#[cfg(target_os = "macos")]
fn hide_traffic_lights(window: &tauri::WebviewWindow) {
    use objc2_app_kit::{NSWindow, NSWindowButton};
    let Ok(ptr) = window.ns_window() else {
        return;
    };
    // SAFETY: 指针来自还开着的窗口;两处调用都在主线程上,AppKit 要求如此
    let window: &NSWindow = unsafe { &*ptr.cast() };
    for kind in [
        NSWindowButton::CloseButton,
        NSWindowButton::MiniaturizeButton,
        NSWindowButton::ZoomButton,
    ] {
        if let Some(button) = window.standardWindowButton(kind) {
            button.setHidden(true);
        }
    }
}

/// 窗口的原生底色跟随深浅模式:页面画出第一帧之前,以及拉大窗口的瞬间,露出来的是它
fn match_window_background(app: &AppHandle) {
    let dark = lock(&app.state::<AppState>().settings).theme != "light";
    // 与 src/index.css 里两种模式的 --background 一致
    let color = if dark { (29, 29, 32) } else { (255, 255, 255) };
    // 托盘弹窗在 macOS 以外是透明的,涂了底色圆角外面就会露出方角
    let labels: &[&str] = if cfg!(target_os = "macos") {
        &["main", popover::LABEL]
    } else {
        &["main"]
    };
    for window in labels
        .iter()
        .filter_map(|label| app.get_webview_window(label))
    {
        if let Err(e) = window.set_background_color(Some(color.into())) {
            eprintln!("[otr] 设置窗口底色失败: {e}");
        }
    }
}

/// 额度刷新循环:每 `refresh_secs` 秒拉一轮。
///
/// 线程体整体包 `catch_unwind`:额度查询是最容易出意外的一段(逆向接口、网络、
/// 别人的凭据文件),它 panic 不该把整个后台刷新带停。
fn limits_loop(app: AppHandle) {
    // 先拉一轮再睡:否则启动后 60 秒内额度页是空的,用户会以为坏了
    let mut first = true;
    let mut day = model::today_str();
    loop {
        if !first {
            let secs = {
                let state = app.state::<AppState>();
                let s = lock(&state.settings).clone();
                s.refresh_secs.clamp(10, 3600)
            };
            std::thread::sleep(std::time::Duration::from_secs(secs));
        }
        first = false;
        // 过了零点但还没有新用量时没人更新托盘,「今日」会一直是昨天的数
        let today = model::today_str();
        if today != day {
            day = today;
            tray::update_today(&app);
        }
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            limits::refresh(&app.state::<AppState>(), None);
        }));
        if let Err(payload) = result {
            eprintln!("[otr] 额度刷新 panic 已隔离: {}", panic_message(&*payload));
        }
    }
}

/// 串行执行扫描(需要重建时走 replace_agent 原子替换),成功后刷新托盘并通知前端。
/// panic 一律在这里被隔离:调用方是 watcher / 后台线程,线程死掉就再也没有自动刷新了。
///
/// `only`:只扫这些 Agent;None = 全部。要联网的 Agent 交给另一条线程,本函数不等它。
pub fn run_scan(app: &AppHandle, full: bool, only: Option<&HashSet<String>>) {
    if wants_network_scan(&app.state::<AppState>().providers, only) {
        start_network_scan(app, full);
    }
    run_lane(app, full, only, Lane::Local);
}

/// 扫描分两条通道,各自串行、互不等待。
///
/// 联网的 Agent 一次请求最长 20 秒、最多翻几十页,和本地 Agent 串在一起时,
/// 网络一慢,所有本地用量都跟着停更。
#[derive(Clone, Copy, PartialEq)]
enum Lane {
    Local,
    Network,
}

fn wants_network_scan(providers: &[Box<dyn AgentProvider>], only: Option<&HashSet<String>>) -> bool {
    providers
        .iter()
        .any(|p| p.uses_network() && only.is_none_or(|ids| ids.contains(p.id())))
}

fn start_network_scan(app: &AppHandle, full: bool) {
    run_merged(app, full, |state| &state.network_scan, |app, full| {
        run_lane(app, full, None, Lane::Network)
    });
}

/// 用户触发的全部 Agent 扫描(界面刷新、托盘「立即刷新」、改了启用列表)都走这里。
/// 正在扫时只登记,收尾后补一轮;设置在每轮开头才读,所以刚改的配置一定会被扫到。
pub fn request_scan(app: &AppHandle, full: bool) {
    run_merged(app, full, |state| &state.rescan, |app, full| run_scan(app, full, None));
}

fn run_merged(
    app: &AppHandle,
    full: bool,
    gate: fn(&AppState) -> &RescanGate,
    run: fn(&AppHandle, bool),
) {
    if !gate(&app.state::<AppState>()).request(full) {
        return;
    }
    let app = app.clone();
    std::thread::spawn(move || loop {
        match gate(&app.state::<AppState>()).next() {
            RescanStep::Run { full } => run(&app, full),
            RescanStep::Stop => break,
        }
    });
}

/// 返回是否存过(包括存失败的,同一轮不再重试)。
///
/// 第一次扫到的 Agent 也会走重建,但它还没有数据可保,存了反而会把升级前那份挤掉。
/// 不能改看「有没有旧版本号」:v0.1.0 的库有用量却从没记过版本号,照样要保。
fn snapshot_before_rebuild(store: &Store, dir: &std::path::Path, agent: &str) -> bool {
    if !store.has_usage(agent) {
        return false;
    }
    let dest = dir.join(format!(
        // 带毫秒:两条通道可能在同一秒各留一份,重名会写失败
        "radar.db.bak-{}",
        chrono::Local::now().format("%Y%m%d%H%M%S%3f")
    ));
    match store.snapshot(&dest) {
        Ok(()) => {
            eprintln!("[otr] 重建前快照: {}", dest.display());
            prune_snapshots(dir);
        }
        Err(e) => eprintln!("[otr] 快照失败(继续重建): {}", e),
    }
    true
}

/// 重建前快照只留最近几份:每份都是整个库的大小,每次升级解析规则都会多一份
const KEEP_SNAPSHOTS: usize = 3;

/// 只认自己起的名字(`radar.db.bak-` 加一串数字),用户手动留的备份不碰
fn prune_snapshots(dir: &std::path::Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| {
            n.strip_prefix("radar.db.bak-")
                .is_some_and(|t| t.len() >= 14 && t.bytes().all(|b| b.is_ascii_digit()))
        })
        .collect();
    // 名字就是时间,字典序即先后
    names.sort_unstable_by(|a, b| b.cmp(a));
    for name in names.iter().skip(KEEP_SNAPSHOTS) {
        if let Err(e) = std::fs::remove_file(dir.join(name)) {
            eprintln!("[otr] 清理旧快照 {name}: {e}");
        }
    }
}

fn run_lane(app: &AppHandle, full: bool, only: Option<&HashSet<String>>, lane: Lane) {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        run_scan_inner(app, full, only, lane)
    }));
    if let Err(payload) = result {
        eprintln!("[otr] 扫描 panic 已隔离: {}", panic_message(&*payload));
    }
}

fn run_scan_inner(app: &AppHandle, full: bool, only: Option<&HashSet<String>>, lane: Lane) {
    let state = app.state::<AppState>();
    let _guard = lock(match lane {
        Lane::Local => &state.scan_lock,
        Lane::Network => &state.network_scan_lock,
    });
    let settings = lock(&state.settings).clone();
    let customs = providers::build_customs(&settings);
    let all: Vec<&dyn AgentProvider> = state
        .providers
        .iter()
        .map(|b| b.as_ref())
        .chain(customs.iter().map(|b| b.as_ref()))
        .collect();
    let mut changed = false;
    let mut did_full_scan = false;
    let mut snapshot_done = false;

    for p in all {
        if p.uses_network() != (lane == Lane::Network) {
            continue;
        }
        if only.is_some_and(|ids| !ids.contains(p.id())) {
            continue;
        }
        if !settings.enabled_agents.iter().any(|a| a == p.id()) {
            continue;
        }
        if !p.detect() {
            continue;
        }
        let pv = p.parser_version();
        let pv_key = format!("parser_version:{}", p.id());
        let provider_full =
            full || state.store.get_kv(&pv_key).as_deref() != Some(pv.to_string().as_str());
        did_full_scan |= provider_full;

        // 版本升级导致的重建:先落一份一致性快照,失败不阻断
        if provider_full && !full && !snapshot_done {
            if let Some(dir) = state.settings_path.parent() {
                snapshot_done = snapshot_before_rebuild(&state.store, dir, p.id());
            }
        }
        let (result, effective_full) =
            scan_and_store(&state.store, &state.scan_meta, p, provider_full);
        did_full_scan |= effective_full;
        match result {
            Ok(wrote) => {
                changed |= wrote;
                // 重建成功才记版本号:失败时留着旧值,下次启动会再重建一次
                if provider_full {
                    let _ = state.store.set_kv(&pv_key, &pv.to_string());
                }
            }
            // 用量表一行没动,内存基线也已回滚,下次从原位置重来
            Err(e) => eprintln!("[{}] scan: {}", p.id(), e),
        }
    }

    if changed || full || did_full_scan {
        tray::update_today(app);
        let _ = app.emit("usage://updated", ());
    }
}

/// 扫描一个 Provider 并落库。返回 (是否真写了用量, 实际是否走了全量重建)。
///
/// 内存基线与数据库始终同进退:扫描失败、落库失败都把基线退回扫描之前。
/// 只退一边的话,游标在前 = 漏计,游标在后 = 下次重放、双计。
fn scan_and_store(
    store: &Store,
    scan_meta: &Mutex<ScanMeta>,
    p: &dyn AgentProvider,
    provider_full: bool,
) -> (crate::error::Result<bool>, bool) {
    let id = p.id();
    // 扫描一次;解析器若发现数据源被截断/重写,会要求升级为全量重建后重跑
    let (mut result, force_full, baseline) = scan_provider(store, scan_meta, p, provider_full);
    let mut full = provider_full;
    if force_full && !full {
        eprintln!("[{id}] 数据源被截断/重写,转为全量重建");
        full = true;
        // 作废的那次增量已经推进了基线。先退回去,重建失败时才能回到与库一致的位置
        restore_baseline(scan_meta, id, baseline.clone());
        (result, _, _) = scan_provider(store, scan_meta, p, true);
    }
    let records = match result {
        Ok(records) => records,
        Err(e) => return (Err(e), full),
    };
    let lost = if full {
        match find_lost_history(store, scan_meta, p, &baseline) {
            Ok(lost) => lost,
            Err(e) => {
                restore_baseline(scan_meta, id, baseline);
                return (Err(e), full);
            }
        }
    } else {
        None
    };

    let applied = {
        let meta = lock(scan_meta);
        let no_cursors = HashMap::new();
        let cursors = meta.cursors.get(id).unwrap_or(&no_cursors);
        let state = meta.states.get(id).unwrap_or(&serde_json::Value::Null);
        if full {
            // 原子替换:清空该 Agent 旧行 + 写入新结果 + 新基线,同一事务
            store
                .replace_agent(id, &records, cursors, state, lost.as_ref())
                .map(|n| (n > 0, true))
        } else {
            let dirty: Vec<(String, FileCursor)> = cursors
                .iter()
                .filter(|(path, cur)| baseline.cursors.get(*path) != Some(*cur))
                .map(|(path, cur)| (path.clone(), cur.clone()))
                .collect();
            let removed: Vec<String> = baseline
                .cursors
                .keys()
                .filter(|path| !cursors.contains_key(*path))
                .cloned()
                .collect();
            let new_state = (*state != baseline.state).then_some(state);
            let touched = !records.is_empty()
                || !dirty.is_empty()
                || !removed.is_empty()
                || new_state.is_some();
            store
                .apply_scan(id, &records, &dirty, &removed, new_state)
                .map(|n| (n > 0, touched))
        }
    };
    let (mut wrote, touched) = match applied {
        Ok(v) => v,
        Err(e) => {
            restore_baseline(scan_meta, id, baseline);
            return (Err(e), full);
        }
    };

    // 修历史:某些桶曾因"按天交给台账"或台账读不出来的那个窗口而只写进了
    // 按小时表(轴表有数据、当天卡片几乎为 0),而记录是增量语义、不会重放,
    // 只能在库里按小时表校正回来。逐桶只增不减,幂等,可安全每次重跑。
    // 但它要把两张表整个聚合一遍,所以只在启动后第一次、数据变过、或上次没成功时跑。
    let skip = {
        let mut meta = lock(scan_meta);
        if touched {
            meta.reconciled.remove(id);
        }
        if meta.reconciled.contains(id) {
            None
        } else {
            p.ledger_owned_buckets(meta.states.get(id).unwrap_or(&serde_json::Value::Null))
        }
    };
    if let Some(skip) = skip {
        match store.reconcile_daily_from_hourly(id, &skip) {
            Ok(n) => {
                if n > 0 {
                    eprintln!("[{id}] 按小时表校正按天表 {n} 行");
                    wrote = true;
                }
                lock(scan_meta).reconciled.insert(id.to_string());
            }
            Err(e) => eprintln!("[{id}] 校正按天表: {e}"),
        }
    }
    (Ok(wrote), full)
}

/// 重建扫描之后:找出计过用量、但日志已经不在的那部分历史。
/// 丢失日志的游标并回内存基线(随重建一起落盘),否则下一次重建就认不出它们了。
fn find_lost_history(
    store: &Store,
    scan_meta: &Mutex<ScanMeta>,
    p: &dyn AgentProvider,
    baseline: &Baseline,
) -> crate::error::Result<Option<lost_history::LostHistory>> {
    let Some(format) = p.log_format() else {
        return Ok(None);
    };
    let spans = store.session_spans(p.id())?;
    let mut meta = lock(scan_meta);
    let current = meta.cursors.entry(p.id().to_string()).or_default();
    let Some(plan) = lost_history::plan(format, &baseline.cursors, current, &spans) else {
        return Ok(None);
    };
    for path in plan.lost {
        if let Some(cursor) = baseline.cursors.get(&path) {
            current.insert(path, cursor.clone());
        }
    }
    drop(meta);

    let read = |upto: &HashMap<String, u64>| {
        scan_isolated(
            p,
            &mut ScanCtx {
                full: true,
                force_full: false,
                upto: Some(upto),
                cursors: &mut HashMap::new(),
                state: &mut serde_json::Value::Null,
            },
        )
    };
    let mut history = plan.history;
    // 有旧游标的读到游标为止,读出来的都是当时计过的,不能再按时间筛一遍
    history.present = read(&plan.upto)?;
    if !plan.unmarked.is_empty() {
        let replayed = read(&plan.unmarked)?;
        history.present.extend(
            replayed
                .into_iter()
                .filter(|r| lost_history::counted_before(r, &spans)),
        );
    }
    Ok(Some(history))
}

/// 单个 Provider 的 panic 不该带崩整轮扫描(别的 Agent 还等着扫)
fn scan_isolated(
    p: &dyn AgentProvider,
    ctx: &mut ScanCtx,
) -> crate::error::Result<Vec<crate::model::UsageRecord>> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| p.scan(ctx))).unwrap_or_else(
        |payload| {
            Err(crate::error::AppError::Msg(format!(
                "panic: {}",
                panic_message(&*payload)
            )))
        },
    )
}

/// 跑一次扫描:加载/重置基线 → 执行 → 失败回滚内存基线。
/// 返回 (扫描结果, Provider 是否要求升级为全量重建, 扫描之前的基线)。
/// 只依赖 Store 与 ScanMeta(不碰用量数据表),便于单测。
fn scan_provider(
    store: &Store,
    scan_meta: &Mutex<ScanMeta>,
    p: &dyn AgentProvider,
    full: bool,
) -> (
    crate::error::Result<Vec<crate::model::UsageRecord>>,
    bool,
    Baseline,
) {
    let id = p.id().to_string();
    // 增量和全量都要存:两种扫描都可能半途失败,而 Provider 是边读边推进基线的。
    // 全量失败不回滚 → 下次拿空基线重放 → 双计;增量失败不回滚 → 已读过的那几个
    // 文件游标停在新位置、记录却丢了,或 state 被取走一半,下次漏计或双计。
    let baseline = {
        let mut meta = lock(scan_meta);
        let cursors = meta
            .cursors
            .entry(id.clone())
            .or_insert_with(|| store.load_cursors(&id))
            .clone();
        let state = meta
            .states
            .entry(id.clone())
            .or_insert_with(|| {
                store
                    .get_kv(&format!("state:{id}"))
                    .and_then(|value| serde_json::from_str(&value).ok())
                    .unwrap_or(serde_json::Value::Null)
            })
            .clone();
        Baseline { cursors, state }
    };

    // 扫描在副本上进行,期间不占 scan_meta:它是所有 Agent 共用的,联网的 Agent
    // 等响应时一直攥着,另一条通道就没法扫。失败时副本直接丢掉,内存基线原样不动。
    let (mut cursors, mut state) = if full {
        (HashMap::new(), serde_json::Value::Null)
    } else {
        (baseline.cursors.clone(), baseline.state.clone())
    };
    let mut ctx = ScanCtx {
        full,
        force_full: false,
        upto: None,
        cursors: &mut cursors,
        state: &mut state,
    };
    let res = scan_isolated(p, &mut ctx);
    let force_full = ctx.force_full;
    if res.is_ok() {
        let mut meta = lock(scan_meta);
        meta.cursors.insert(id.clone(), cursors);
        meta.states.insert(id, state);
    }
    (res, force_full, baseline)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::{AgentProvider, ScanCtx};
    use std::path::PathBuf;

    /// 联网的 Agent 等响应时,另一条通道要能拿到共用的扫描状态
    #[test]
    fn scanning_does_not_hold_the_shared_scan_state() {
        struct Slow(std::sync::Arc<Mutex<ScanMeta>>);
        impl AgentProvider for Slow {
            fn id(&self) -> &str {
                "slow"
            }
            fn display_name(&self) -> &str {
                "Slow"
            }
            fn detect(&self) -> bool {
                true
            }
            fn watch_paths(&self) -> Vec<PathBuf> {
                vec![]
            }
            fn uses_network(&self) -> bool {
                true
            }
            fn scan(
                &self,
                _ctx: &mut ScanCtx,
            ) -> crate::error::Result<Vec<crate::model::UsageRecord>> {
                assert!(self.0.try_lock().is_ok(), "扫描期间占住了 scan_meta");
                Ok(vec![])
            }
        }
        let path = std::env::temp_dir().join(format!("otr-lane-{}.db", std::process::id()));
        let store = Store::open(&path).unwrap();
        let meta = std::sync::Arc::new(Mutex::new(ScanMeta::default()));
        let slow = Slow(meta.clone());
        scan_and_store(&store, &meta, &slow, false).0.unwrap();
        let _ = std::fs::remove_file(path);

        let providers: Vec<Box<dyn AgentProvider>> = vec![Box::new(slow), Box::new(FailingProvider)];
        let only = |id: &str| HashSet::from([id.to_string()]);
        assert!(wants_network_scan(&providers, None));
        assert!(wants_network_scan(&providers, Some(&only("slow"))));
        assert!(!wants_network_scan(&providers, Some(&only("fake"))));
    }

    #[test]
    fn only_agents_with_usage_are_snapshotted() {
        let dir = std::env::temp_dir().join(format!("otr-snap-new-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(&dir.join("radar.db")).unwrap();
        // 库里从没记过版本号,和 v0.1.0 升上来的一样
        let used = crate::model::UsageRecord {
            agent: "old".into(),
            session_id: Some("s".into()),
            ts: 1_788_000_000_000,
            input_tokens: 1,
            ..Default::default()
        };
        store.apply_scan("old", &[used], &[], &[], None).unwrap();
        let count = || {
            std::fs::read_dir(&dir)
                .unwrap()
                .filter(|e| {
                    let name = e.as_ref().unwrap().file_name();
                    name.to_string_lossy().starts_with("radar.db.bak-")
                })
                .count()
        };
        assert!(!snapshot_before_rebuild(&store, &dir, "just-added"));
        assert_eq!(count(), 0, "新 Agent 首次扫描不该留快照");
        assert!(snapshot_before_rebuild(&store, &dir, "old"));
        assert_eq!(count(), 1);
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn only_the_latest_snapshots_are_kept() {
        let dir = std::env::temp_dir().join(format!("otr-snap-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // 旧版本的名字到秒,现在到毫秒,混在一起也要按时间排
        let old = ["20260101000000", "20260102000000", "20260103000000"];
        let new = ["20260103000000500", "20260104000000000"];
        let others = ["radar.db", "radar.db.bak-manual", "settings.json"];
        for name in old.iter().chain(&new).map(|t| format!("radar.db.bak-{t}")) {
            std::fs::write(dir.join(name), b"x").unwrap();
        }
        for name in others {
            std::fs::write(dir.join(name), b"x").unwrap();
        }
        prune_snapshots(&dir);
        let mut left: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(
            left,
            [
                "radar.db",
                "radar.db.bak-20260103000000",
                "radar.db.bak-20260103000000500",
                "radar.db.bak-20260104000000000",
                "radar.db.bak-manual",
                "settings.json",
            ]
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    struct FailingProvider;

    impl AgentProvider for FailingProvider {
        fn id(&self) -> &str {
            "fake"
        }
        fn display_name(&self) -> &str {
            "Fake"
        }
        fn detect(&self) -> bool {
            true
        }
        fn watch_paths(&self) -> Vec<PathBuf> {
            vec![]
        }
        fn scan(&self, _ctx: &mut ScanCtx) -> crate::error::Result<Vec<crate::model::UsageRecord>> {
            Err(crate::error::AppError::Msg("boom".into()))
        }
    }

    struct PanickingProvider;

    impl AgentProvider for PanickingProvider {
        fn id(&self) -> &str {
            "boom"
        }
        fn display_name(&self) -> &str {
            "Boom"
        }
        fn detect(&self) -> bool {
            true
        }
        fn watch_paths(&self) -> Vec<PathBuf> {
            vec![]
        }
        fn scan(&self, _ctx: &mut ScanCtx) -> crate::error::Result<Vec<crate::model::UsageRecord>> {
            panic!("provider exploded");
        }
    }

    /// Provider panic 必须被转成 Err,而不是顺着调用栈把 watcher 线程带崩
    /// (线程一死,托盘"立即刷新"和自动刷新会永久静默失效)。
    #[test]
    fn provider_panic_is_isolated_into_a_scan_error() {
        let suffix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("otr-panic-{suffix}"));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(&dir.join("t.db")).unwrap();
        let meta = Mutex::new(ScanMeta::default());

        let (res, force_full, _) = scan_provider(&store, &meta, &PanickingProvider, false);
        let err = res.expect_err("panic 必须转成 Err");
        assert!(
            err.to_string().contains("provider exploded"),
            "错误信息要带上 panic 原因: {err}"
        );
        assert!(!force_full);

        // panic 在 catch_unwind 里被就地接住,guard 还在 scan_provider 栈上正常 drop,
        // 所以连中毒都不会发生 —— 扫描状态完全可用
        assert!(!meta.is_poisoned());
        let m = lock(&meta);
        assert!(
            m.cursors.get("boom").is_some_and(|c| c.is_empty()),
            "panic 的 Provider 不该在内存基线里留下半个游标"
        );
        drop(m);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// 万一某次 panic 真的在持锁期间 unwind(guard 被 drop),Mutex 会中毒;
    /// crate::lock 必须能从中毒状态里拿回内部值,而不是继续 panic。
    #[test]
    fn poisoned_lock_is_recovered() {
        let m = Mutex::new(7u32);
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = m.lock().unwrap();
            panic!("poison it");
        }));
        assert!(caught.is_err());
        assert!(m.is_poisoned(), "guard 在 unwind 中 drop 应当让锁中毒");
        assert_eq!(*lock(&m), 7, "crate::lock 必须能拿回内部值");
    }

    /// rescan 合并协议:连点只跑一轮,非全量请求遇到全量请求要升级成全量,且不丢请求。
    #[test]
    fn rescan_gate_coalesces_and_never_drops_a_request() {
        let gate = RescanGate::default();
        assert!(gate.request(false), "第一个请求应当成为 worker");
        assert!(!gate.request(false), "已有 worker 时只登记");
        assert!(!gate.request(false));
        assert!(!gate.request(true), "全量请求也只登记");
        match gate.next() {
            RescanStep::Run { full } => assert!(full, "非全量请求遇到全量请求应当升级,而不是各跑一遍"),
            RescanStep::Stop => panic!("还有待跑请求,不该 Stop"),
        }
        assert!(matches!(gate.next(), RescanStep::Stop), "pending 已清空");

        // 注销之后新请求可以重新抢占
        assert!(gate.request(false));
        assert!(matches!(gate.next(), RescanStep::Run { full: false }));
        assert!(matches!(gate.next(), RescanStep::Stop));
    }

    #[test]
    fn failed_full_scan_restores_baseline() {
        let suffix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("otr-lib-{suffix}"));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(&dir.join("t.db")).unwrap();
        store.set_kv("state:fake", "{\"v\":1}").unwrap();
        let cursor = FileCursor {
            offset: 7,
            ..Default::default()
        };
        store
            .apply_scan("fake", &[], &[("p".into(), cursor)], &[], None)
            .unwrap();

        let meta = Mutex::new(ScanMeta::default());
        let (res, force_full, _) = scan_provider(&store, &meta, &FailingProvider, true);
        assert!(res.is_err());
        assert!(!force_full);

        let m = meta.lock().unwrap();
        assert_eq!(
            m.cursors.get("fake").unwrap().get("p").unwrap().offset,
            7,
            "失败必须回滚内存游标,否则下次扫描从 0 重放 → 双计"
        );
        assert_eq!(m.states.get("fake").unwrap(), &serde_json::json!({"v": 1}));
        drop(m);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// 每次扫描产出一条 100 token 的增量并推进游标;`fail` 时推进之后才报错
    #[derive(Default)]
    struct SteppingProvider {
        fail: AtomicBool,
        idle: AtomicBool,
        ask_full: AtomicBool,
    }

    impl AgentProvider for SteppingProvider {
        fn id(&self) -> &str {
            "step"
        }
        fn display_name(&self) -> &str {
            "Step"
        }
        fn detect(&self) -> bool {
            true
        }
        fn watch_paths(&self) -> Vec<PathBuf> {
            vec![]
        }
        fn scan(&self, ctx: &mut ScanCtx) -> crate::error::Result<Vec<crate::model::UsageRecord>> {
            if self.idle.load(Ordering::Relaxed) {
                return Ok(vec![]);
            }
            let taken = std::mem::take(ctx.state).as_u64().unwrap_or(0);
            ctx.cursors.entry("log".into()).or_default().offset += 1;
            if !ctx.full && self.ask_full.load(Ordering::Relaxed) {
                ctx.force_full = true;
                return Ok(vec![]);
            }
            if self.fail.load(Ordering::Relaxed) {
                return Err(crate::error::AppError::Msg("读到一半失败".into()));
            }
            *ctx.state = serde_json::json!(taken + 1);
            Ok(vec![crate::model::UsageRecord {
                agent: "step".into(),
                model: Some("m".into()),
                bucket_date: Some("2026-09-01".into()),
                bucket_hour: Some(1),
                input_tokens: 100,
                calls: 1,
                ..Default::default()
            }])
        }
    }

    fn temp_store(name: &str) -> (PathBuf, Store) {
        let suffix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("otr-{name}-{suffix}"));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(&dir.join("t.db")).unwrap();
        (dir, store)
    }

    fn stored(store: &Store) -> (u64, Option<u64>, Option<String>) {
        (
            store.agent_all().unwrap().get("step").map_or(0, |t| t.total_tokens),
            store.load_cursors("step").get("log").map(|c| c.offset),
            store.get_kv("state:step"),
        )
    }

    /// 增量扫描推进了游标、取走了 state 之后才失败:两者都要退回去
    #[test]
    fn failed_incremental_scan_restores_baseline() {
        let (dir, store) = temp_store("inc");
        let meta = Mutex::new(ScanMeta::default());
        let p = SteppingProvider::default();
        scan_and_store(&store, &meta, &p, false).0.unwrap();

        p.fail.store(true, Ordering::Relaxed);
        assert!(scan_and_store(&store, &meta, &p, false).0.is_err());
        // 先要求重建、重建又失败:也要回到最初的基线,而不是作废的那次增量之后
        p.ask_full.store(true, Ordering::Relaxed);
        let (res, full) = scan_and_store(&store, &meta, &p, false);
        assert!(res.is_err() && full);
        {
            let m = lock(&meta);
            assert_eq!(m.cursors["step"]["log"].offset, 1);
            assert_eq!(m.states["step"], serde_json::json!(1));
        }

        p.fail.store(false, Ordering::Relaxed);
        p.ask_full.store(false, Ordering::Relaxed);
        scan_and_store(&store, &meta, &p, false).0.unwrap();
        assert_eq!(stored(&store), (200, Some(2), Some("2".into())));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// 游标写不进去:用量也不能留下,内存基线一起退回;恢复后只补记一次
    #[test]
    fn failed_store_rolls_back_usage_cursor_and_memory_together() {
        let (dir, store) = temp_store("tx");
        let meta = Mutex::new(ScanMeta::default());
        let p = SteppingProvider::default();
        let side = rusqlite::Connection::open(dir.join("t.db")).unwrap();
        side.execute_batch(
            "CREATE TRIGGER deny BEFORE INSERT ON file_cursors
             BEGIN SELECT RAISE(ABORT, 'disk full'); END",
        )
        .unwrap();
        assert!(scan_and_store(&store, &meta, &p, false).0.is_err());
        assert_eq!(stored(&store), (0, None, None));
        assert!(lock(&meta).cursors["step"].is_empty());

        side.execute_batch("DROP TRIGGER deny").unwrap();
        scan_and_store(&store, &meta, &p, false).0.unwrap();
        assert_eq!(stored(&store), (100, Some(1), Some("1".into())));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// 没有新内容的扫描一次写盘都不该有
    #[test]
    fn idle_scan_writes_nothing() {
        let (dir, store) = temp_store("idle");
        let meta = Mutex::new(ScanMeta::default());
        let p = SteppingProvider::default();
        scan_and_store(&store, &meta, &p, false).0.unwrap();

        // 别的连接提交过任何东西,data_version 都会变
        let side = rusqlite::Connection::open(dir.join("t.db")).unwrap();
        let version = || -> i64 {
            side.query_row("PRAGMA data_version", [], |r| r.get(0)).unwrap()
        };
        let before = version();
        p.idle.store(true, Ordering::Relaxed);
        assert!(!scan_and_store(&store, &meta, &p, false).0.unwrap());
        assert_eq!(version(), before);
        p.idle.store(false, Ordering::Relaxed);
        scan_and_store(&store, &meta, &p, false).0.unwrap();
        assert_ne!(version(), before, "对照:有新内容时这个数会变");
        drop(side);
        let _ = std::fs::remove_dir_all(dir);
    }
}
