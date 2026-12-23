//! 托盘图标弹出的窗口:左键是小卡片(今日用量 + 各账号剩余额度),Windows 右键是菜单。
//!
//! 页面和主窗口是同一个 `index.html`,由 `src/main.tsx` 按 `?window=tray` 分流。
//! 窗口建好后一直藏着复用,现建要等近一秒。每次打开都先让页面换好内容、报回高度,
//! 收到才显示,所以不会闪一下上次的内容;页面坏了没有回音,右键就退回系统菜单。

use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager, PhysicalPosition, PhysicalSize, Rect, WebviewWindow};

pub const LABEL: &str = "tray-popover";

const MAX_HEIGHT: f64 = 560.0;
/// 与托盘图标、屏幕边缘的间距
const GAP: f64 = if cfg!(target_os = "macos") { 6.0 } else { 12.0 };
/// 窗口四周留给阴影的透明边,与 `TrayPopover.tsx` 的 `p-3` 一致。
/// 不能比 GAP 大,否则会盖住一截托盘图标。macOS 用系统外框,不需要
const MARGIN: f64 = if cfg!(target_os = "macos") { 0.0 } else { 12.0 };

#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Mode {
    Card,
    Menu,
}

impl Mode {
    fn width(self) -> f64 {
        match self {
            Mode::Card => 336.0,
            Mode::Menu => 240.0,
        }
    }
}

/// 开着时点图标,按下那一刻它就因失焦收起了,松手时看到的已经是「没开」。
/// 刚收起的不再打开,否则永远关不掉
const JUST_NOW: Duration = Duration::from_millis(500);
/// 右键之后等页面这么久,没有回音就改弹系统菜单
const MENU_DEADLINE: Duration = Duration::from_millis(600);

struct State {
    mode: Mode,
    /// 托盘图标的位置和大小(物理像素)
    icon: Option<(PhysicalPosition<f64>, PhysicalSize<f64>)>,
    /// 页面量好的内容高度
    height: f64,
    /// 已经点了图标,在等页面画好
    wanted: bool,
    hidden_at: Option<Instant>,
}

static STATE: Mutex<State> = Mutex::new(State {
    mode: Mode::Card,
    icon: None,
    height: MAX_HEIGHT,
    wanted: false,
    hidden_at: None,
});

/// 提前把窗口建好。不能在主线程上调用:建 WebView 要等事件循环回消息
pub fn prewarm(app: &AppHandle) {
    // Linux 的托盘不上报点击,卡片永远打不开
    if cfg!(target_os = "linux") {
        return;
    }
    if let Err(e) = build(app) {
        eprintln!("[otr] 创建托盘卡片失败: {e}");
    }
}

fn build(app: &AppHandle) -> tauri::Result<()> {
    static BUILDING: Mutex<()> = Mutex::new(());
    let _one_at_a_time = crate::lock(&BUILDING);
    if app.get_webview_window(LABEL).is_some() {
        return Ok(());
    }
    let url = tauri::WebviewUrl::App("index.html?window=tray".into());
    let window = tauri::WebviewWindowBuilder::new(app, LABEL, url)
        .title("OTR")
        .inner_size(Mode::Card.width(), MAX_HEIGHT)
        .resizable(false)
        .always_on_top(true)
        .skip_taskbar(true)
        .focused(false)
        .accept_first_mouse(true)
        .visible_on_all_workspaces(true)
        .visible(false);
    // 圆角和阴影由页面在透明窗口里画。系统圆角只有 Windows 11 才有,Windows 10 只能是直角;
    // 系统阴影也是直角的,会在圆角外面露出来
    #[cfg(not(target_os = "macos"))]
    window
        .decorations(false)
        .transparent(true)
        .shadow(false)
        .build()?;
    // macOS 的无边框窗口是直角的。和主窗口一样留着系统外框,只把标题和按钮藏起来
    #[cfg(target_os = "macos")]
    {
        let window = window
            .title_bar_style(tauri::TitleBarStyle::Overlay)
            .hidden_title(true)
            .build()?;
        window
            .clone()
            .run_on_main_thread(move || crate::hide_traffic_lights(&window))?;
    }
    crate::match_window_background(app);
    Ok(())
}

pub fn toggle(app: &AppHandle, icon: Rect, mode: Mode) {
    let window = app.get_webview_window(LABEL);
    let visible = window
        .as_ref()
        .is_some_and(|w| w.is_visible().unwrap_or(false));
    {
        let mut state = crate::lock(&STATE);
        // 开着卡片点右键、开着菜单点左键,是换成另一种,不是关掉
        if state.mode == mode {
            if visible {
                drop(state);
                hide(app);
                return;
            }
            if state.hidden_at.is_some_and(|at| at.elapsed() < JUST_NOW) {
                return;
            }
        }
        state.mode = mode;
        state.icon = Some((icon.position.to_physical(1.0), icon.size.to_physical(1.0)));
        state.wanted = true;
    }
    match window {
        Some(window) => ask_page(&window, mode),
        None => {
            let app = app.clone();
            std::thread::spawn(move || {
                if let Err(e) = build(&app) {
                    eprintln!("[otr] 创建托盘卡片失败: {e}");
                }
            });
        }
    }
    if mode == Mode::Menu {
        let app = app.clone();
        std::thread::spawn(move || {
            std::thread::sleep(MENU_DEADLINE);
            let silent = {
                let mut state = crate::lock(&STATE);
                state.mode == Mode::Menu && std::mem::take(&mut state.wanted)
            };
            if silent {
                crate::tray::show_native_menu(&app);
            }
        });
    }
}

/// 让页面换成这一种内容,它画好后会调 `tray_popover_fit`
fn ask_page(window: &WebviewWindow, mode: Mode) {
    let _ = window.emit_to(LABEL, "tray://open", mode);
}

fn show(window: &WebviewWindow) {
    arrange(window);
    let _ = window.show();
    let _ = window.set_focus();
    let _ = window.emit_to(LABEL, "tray://visible", true);
}

pub fn hide(app: &AppHandle) {
    let Some(window) = app.get_webview_window(LABEL) else {
        return;
    };
    if !window.is_visible().unwrap_or(false) {
        return;
    }
    crate::lock(&STATE).hidden_at = Some(Instant::now());
    let _ = window.hide();
    let _ = window.emit_to(LABEL, "tray://visible", false);
}

/// 页面每次排完版报一次内容高度
#[tauri::command]
pub fn tray_popover_fit(app: AppHandle, mode: Mode, height: f64) {
    let Some(window) = app.get_webview_window(LABEL) else {
        return;
    };
    let wanted = {
        let mut state = crate::lock(&STATE);
        if state.mode != mode {
            // 页面刚加载好,没赶上之前的通知
            if state.wanted {
                ask_page(&window, state.mode);
            }
            return;
        }
        state.height = height.clamp(1.0, MAX_HEIGHT);
        std::mem::take(&mut state.wanted)
    };
    if wanted {
        show(&window);
    } else if window.is_visible().unwrap_or(false) {
        arrange(&window);
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Action {
    Hide,
    ShowMain,
    /// 打开主窗口并切到对应的页
    Dashboard,
    Limits,
    ResetTheme,
    Quit,
}

#[tauri::command]
pub fn tray_popover_act(app: AppHandle, action: Action) {
    hide(&app);
    let open = |view: &str| {
        crate::tray::show_main(&app);
        let _ = app.emit_to("main", "nav://open", view);
    };
    match action {
        Action::Hide => {}
        Action::ShowMain => crate::tray::show_main(&app),
        Action::Dashboard => open("dashboard"),
        Action::Limits => open("limits"),
        Action::ResetTheme => crate::tray::reset_theme_to_default(&app),
        Action::Quit => app.exit(0),
    }
}

/// 按内容高度定大小,再贴着托盘图标摆好
fn arrange(window: &WebviewWindow) {
    let (icon, width, height) = {
        let state = crate::lock(&STATE);
        (state.icon, state.mode.width(), state.height)
    };
    let Some((at, size)) = icon else {
        return;
    };
    let icon = Area::new(at.x, at.y, size.width, size.height);
    let monitors = window.available_monitors().unwrap_or_default();
    // 不用 monitor_from_point:它在 macOS 上要的是逻辑坐标,而图标位置是物理坐标,
    // Retina 屏上会找错显示器
    let Some(monitor) = monitors
        .iter()
        .find(|m| {
            let (p, s) = (m.position(), m.size());
            Area::new(p.x.into(), p.y.into(), s.width.into(), s.height.into()).holds(&icon)
        })
        .or(monitors.first())
    else {
        return;
    };
    let scale = monitor.scale_factor();
    let work = monitor.work_area();
    let work = Area::new(
        work.position.x.into(),
        work.position.y.into(),
        work.size.width.into(),
        work.size.height.into(),
    );
    // 横屏笔记本放大显示后,工作区可能还没有卡片高。装不下的在列表里滚动
    let height = height.min(work.h / scale - 2.0 * GAP);
    let (x, y) = place(&icon, &work, width * scale, height * scale, GAP * scale);
    // 以上都按看得见的卡片算,窗口还要往外多出一圈透明边
    let (x, y) = (x - MARGIN * scale, y - MARGIN * scale);
    let (width, height) = (width + 2.0 * MARGIN, height + 2.0 * MARGIN);
    // 先挪过去再定大小:跨到缩放不同的显示器时,系统会按新缩放把窗口重算一遍
    if cfg!(target_os = "macos") {
        // macOS 按窗口当前所在屏幕的缩放换算物理坐标,给逻辑坐标才不受它影响
        let _ = window.set_position(tauri::LogicalPosition::new(x / scale, y / scale));
        let _ = window.set_size(tauri::LogicalSize::new(width, height));
    } else {
        let _ = window.set_position(PhysicalPosition::new(x.round(), y.round()));
        let _ = window.set_size(PhysicalSize::new((width * scale).round(), (height * scale).round()));
    }
}

struct Area {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
}

impl Area {
    fn new(x: f64, y: f64, w: f64, h: f64) -> Self {
        Self { x, y, w, h }
    }

    fn center(&self) -> (f64, f64) {
        (self.x + self.w / 2.0, self.y + self.h / 2.0)
    }

    fn holds(&self, other: &Area) -> bool {
        let (x, y) = other.center();
        x >= self.x && x < self.x + self.w && y >= self.y && y < self.y + self.h
    }
}

/// 图标在屏幕上半边就放在它下面,否则放上面;水平居中,整张卡片不出工作区
fn place(icon: &Area, work: &Area, w: f64, h: f64, gap: f64) -> (f64, f64) {
    let (cx, cy) = icon.center();
    let y = if cy < work.center().1 {
        icon.y + icon.h + gap
    } else {
        icon.y - gap - h
    };
    // 不用 clamp:卡片比工作区还大时上限小于下限,clamp 会 panic
    let fit = |v: f64, start: f64, room: f64, len: f64| {
        v.min(start + room - gap - len).max(start + gap)
    };
    (
        fit(cx - w / 2.0, work.x, work.w, w),
        fit(y, work.y, work.h, h),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const W: f64 = 336.0;
    const H: f64 = 400.0;
    const GAP: f64 = 6.0;

    #[test]
    fn the_card_sits_by_the_icon_and_inside_the_work_area() {
        // macOS:菜单栏在顶上,图标居中时卡片正对着它
        let mac = Area::new(0.0, 38.0, 1512.0, 944.0);
        let icon = Area::new(900.0, 0.0, 30.0, 38.0);
        assert_eq!(place(&icon, &mac, W, H, GAP), (747.0, 44.0));

        // Windows:任务栏在底下,图标靠右,卡片贴着右边缘、落在任务栏上方
        let win = Area::new(0.0, 0.0, 1920.0, 1032.0);
        let icon = Area::new(1800.0, 1040.0, 24.0, 32.0);
        assert_eq!(place(&icon, &win, W, H, GAP), (1578.0, 626.0));

        // 副屏在主屏左边,坐标是负的
        let left = Area::new(-1920.0, 0.0, 1920.0, 1032.0);
        let icon = Area::new(-60.0, 1040.0, 24.0, 32.0);
        assert_eq!(place(&icon, &left, W, H, GAP), (-342.0, 626.0));

        // 工作区比卡片还矮:至少露出顶部
        let tiny = Area::new(0.0, 0.0, 300.0, 200.0);
        let icon = Area::new(280.0, 190.0, 10.0, 10.0);
        assert_eq!(place(&icon, &tiny, W, H, GAP), (GAP, GAP));
    }
}
