use std::sync::atomic::Ordering;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, Wry};

use crate::{popover, request_scan, themes, AppState};

/// 菜单第一行「今日 · …」,只读
struct TodayItem(MenuItem<Wry>);

pub fn setup(app: &AppHandle) -> tauri::Result<()> {
    let tokens = today_tokens(app).unwrap_or_else(|| crate::model::fmt_tokens(0));
    let today = MenuItem::with_id(app, "today", menu_text(&tokens), false, None::<&str>)?;
    let show = MenuItem::with_id(app, "show", "打开主窗口", true, None::<&str>)?;
    let rescan = MenuItem::with_id(app, "rescan", "立即刷新", true, None::<&str>)?;
    let reset_theme =
        MenuItem::with_id(app, "reset-theme", "恢复默认主题", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "退出", true, None::<&str>)?;
    let line = || PredefinedMenuItem::separator(app);
    let menu = Menu::with_items(
        app,
        &[&today, &line()?, &show, &rescan, &reset_theme, &line()?, &quit],
    )?;
    app.manage(TodayItem(today));
    // macOS 默认取到的是 32 像素那张,而菜单栏在 Retina 屏上要 36 像素,会发糊
    #[cfg(target_os = "macos")]
    let icon = tauri::include_image!("icons/64x64.png");
    #[cfg(not(target_os = "macos"))]
    let icon = app.default_window_icon().expect("no app icon").clone();
    let tray = TrayIconBuilder::with_id("main-tray")
        .icon(icon)
        .tooltip(tooltip_text(&tokens))
        .menu(&menu)
        // 左键开关小卡片
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id().as_ref() {
            "show" => show_main(app),
            "rescan" => request_scan(app, false),
            "reset-theme" => reset_theme_to_default(app),
            "quit" => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| on_icon_event(tray.app_handle(), &event))
        .build(app)?;
    // Windows 的系统菜单是直角白底、不跟深浅,右键改用自己画的(popover.rs)。
    // 系统菜单仍挂着,页面没反应时靠它恢复和退出
    if cfg!(windows) {
        tray.with_inner_tray_icon(|icon| icon.set_show_menu_on_right_click(false))?;
    }
    Ok(())
}

pub fn show_native_menu(app: &AppHandle) {
    if let Some(tray) = app.tray_by_id("main-tray") {
        let _ = tray.with_inner_tray_icon(|icon| icon.show_menu());
    }
}

/// 双击的事件顺序是 松手、双击、松手,第二次松手不能再开关一次
const DOUBLE_CLICK: Duration = Duration::from_millis(500);

fn on_icon_event(app: &AppHandle, event: &TrayIconEvent) {
    static DOUBLE_AT: Mutex<Option<Instant>> = Mutex::new(None);
    match event {
        TrayIconEvent::DoubleClick {
            button: MouseButton::Left,
            ..
        } => *crate::lock(&DOUBLE_AT) = Some(Instant::now()),
        TrayIconEvent::Click {
            button: MouseButton::Left,
            button_state: MouseButtonState::Up,
            rect,
            ..
        } => {
            let double = crate::lock(&DOUBLE_AT).take();
            if !double.is_some_and(|at| at.elapsed() < DOUBLE_CLICK) {
                popover::toggle(app, *rect, popover::Mode::Card);
            }
        }
        #[cfg(windows)]
        TrayIconEvent::Click {
            button: MouseButton::Right,
            button_state: MouseButtonState::Up,
            rect,
            ..
        } => popover::toggle(app, *rect, popover::Mode::Menu),
        _ => {}
    }
}

/// 托盘「恢复默认主题」:主题把界面弄坏(看不见字、设置页点不到)时的兜底入口。
///
/// Rust 直接改设置(不经过前端):`themeId` 回到内置 `otr`,生效模式回到偏好模式,其余设置不动。
/// 然后对每个窗口执行固定的复位脚本(前端脚本坏了也生效),再发 `theme://reset` 让前端按新设置
/// 重新应用,最后把主窗口叫出来让用户看到结果。
pub fn reset_theme_to_default(app: &AppHandle) {
    let state = app.state::<AppState>();
    {
        let mut settings = crate::lock(&state.settings);
        settings.reset_theme();
        if let Err(e) = settings.save(&state.settings_path) {
            // 写盘失败也保留内存里的新值:本次运行立即生效(前端读的就是它),下次保存设置时再落盘
            eprintln!("[otr] 恢复默认主题:保存设置失败: {e}");
        }
    }
    crate::match_window_background(app);
    for win in app.webview_windows().values() {
        if let Err(e) = win.eval(themes::RESET_SCRIPT) {
            eprintln!("[otr] 恢复默认主题:窗口 {} 执行复位脚本失败: {e}", win.label());
        }
    }
    let _ = app.emit(themes::RESET_EVENT, ());
    show_main(app);
}

pub fn show_main(app: &AppHandle) {
    // 用户可能抢在首屏就绪之前就点了托盘,之后不必再自动显示。
    // 启动中途再点一次图标也会走到这里,那时 AppState 可能还没注册,直接取会 panic
    if let Some(state) = app.try_state::<AppState>() {
        state.first_show.store(false, Ordering::SeqCst);
    }
    if let Some(win) = app.get_webview_window("main") {
        let _ = win.show();
        let _ = win.unminimize();
        let _ = win.set_focus();
    }
}

pub fn hide_main(app: &AppHandle) {
    // 启动后几秒内就关掉的,不能被「首屏就绪才显示」再弹出来
    if let Some(state) = app.try_state::<AppState>() {
        state.first_show.store(false, Ordering::SeqCst);
    }
    let Some(win) = app.get_webview_window("main") else {
        return;
    };
    // macOS 全屏时直接隐藏,会留下一整屏黑的桌面。先退出全屏,等系统的动画放完
    #[cfg(target_os = "macos")]
    if win.is_fullscreen().unwrap_or(false) {
        let _ = win.set_fullscreen(false);
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(1));
            let _ = win.hide();
        });
        return;
    }
    let _ = win.hide();
}

fn today_tokens(app: &AppHandle) -> Option<String> {
    let state = app.state::<AppState>();
    let settings = crate::lock(&state.settings).clone();
    // 和首页、小卡片同一口径:设置里停用的 Agent 不算
    let total = state
        .store
        .summary()
        .ok()?
        .by_agent_today
        .iter()
        .filter(|slice| settings.is_enabled(&slice.agent))
        .map(|slice| slice.totals.total_tokens)
        .sum();
    Some(crate::model::fmt_tokens(total))
}

fn menu_text(tokens: &str) -> String {
    format!("今日 · {tokens} tokens")
}

fn tooltip_text(tokens: &str) -> String {
    format!("OTR · 今日 {tokens} tokens")
}

/// 把今日用量同步到托盘的提示和菜单第一行
pub fn update_today(app: &AppHandle) {
    let Some(tokens) = today_tokens(app) else {
        return;
    };
    if let Some(tray) = app.tray_by_id("main-tray") {
        let _ = tray.set_tooltip(Some(tooltip_text(&tokens)));
    }
    if let Some(item) = app.try_state::<TodayItem>() {
        let _ = item.0.set_text(menu_text(&tokens));
    }
}
