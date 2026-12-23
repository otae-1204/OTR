use tauri::{AppHandle, Emitter, Manager};
use base64::Engine;

use crate::model::{
    date_str, today_str, AgentStatus, DailyUsage, RangeSummary, SessionUsage, UsageSummary,
};
use crate::limits;
use crate::settings::{LimitAccount, Settings};
use crate::store::CostBasis;
use crate::themes;
use crate::{providers, request_scan, AppState};

fn err_str<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

/// 查询类命令的公共外壳:放到阻塞线程池里跑。
///
/// 同步命令内联在窗口线程上执行,查询慢一点或者要等锁,整个窗口就跟着卡住
/// (同 `refresh_limits` 的说明)。
async fn blocking<T: Send + 'static>(
    app: AppHandle,
    work: impl FnOnce(&AppState) -> std::result::Result<T, String> + Send + 'static,
) -> std::result::Result<T, String> {
    tauri::async_runtime::spawn_blocking(move || work(&app.state::<AppState>()))
        .await
        .map_err(|e| format!("查询任务失败: {e}"))?
}

/// Agent → 自带成本币种,由各 Provider 自己声明。
/// 通用查询代码以前写死 `agent != "dsh"` 猜币种,现在只认这份声明。
fn native_cost_currencies(
    state: &AppState,
    settings: &Settings,
) -> std::collections::HashMap<String, String> {
    let customs = providers::build_customs(settings);
    state
        .providers
        .iter()
        .map(|b| b.as_ref() as &dyn providers::AgentProvider)
        .chain(
            customs
                .iter()
                .map(|b| b.as_ref() as &dyn providers::AgentProvider),
        )
        .filter_map(|p| {
            p.native_cost_currency()
                .map(|c| (p.id().to_string(), c.to_string()))
        })
        .collect()
}

/// "YYYY-MM-DD" -> 当天 00:00 / 23:59:59.999 的本地时间戳(ms)
fn date_boundary_ms(date: &str, end_of_day: bool) -> Option<i64> {
    let d = chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d").ok()?;
    let t = if end_of_day {
        d.and_hms_opt(23, 59, 59)?
    } else {
        d.and_hms_opt(0, 0, 0)?
    };
    t.and_local_timezone(chrono::Local)
        .single()
        .map(|dt| dt.timestamp_millis() + if end_of_day { 999 } else { 0 })
}

/// 前端首屏就绪后调用一次
#[tauri::command]
pub fn show_main_when_ready(app: AppHandle) {
    crate::show_main_once(&app);
}

#[tauri::command]
pub async fn list_agents(app: AppHandle) -> std::result::Result<Vec<AgentStatus>, String> {
    blocking(app, move |state| {
        let settings = crate::lock(&state.settings).clone();
        // 以前这里多查一次 agent_today 填 todayTokens/todayCost,但前端从未渲染过它们
        // (AgentCard 只读 displayName / totalTokens / 外部传入的 rangeTokens),已删。
        let t_all = state.store.agent_all().unwrap_or_default();
        let customs = providers::build_customs(&settings);
        let all = state
            .providers
            .iter()
            .map(|b| b.as_ref() as &dyn providers::AgentProvider)
            .chain(
                customs
                    .iter()
                    .map(|b| b.as_ref() as &dyn providers::AgentProvider),
            );
        Ok(all
            .map(|p| AgentStatus {
                id: p.id().to_string(),
                display_name: p.display_name().to_string(),
                detected: p.detect(),
                enabled: settings.is_enabled(p.id()),
                total_tokens: t_all.get(p.id()).map(|t| t.total_tokens).unwrap_or(0),
                // Provider 的健康问题写在它自己的 state 里,这里读出来带给 UI
                notice: state
                    .store
                    .get_kv(&format!("state:{}", p.id()))
                    .and_then(|v| serde_json::from_str::<serde_json::Value>(&v).ok())
                    .and_then(|v| p.health(&v)),
            })
            .collect())
    })
    .await
}

#[tauri::command]
pub async fn get_summary(app: AppHandle) -> std::result::Result<UsageSummary, String> {
    blocking(app, |state| state.store.summary().map_err(err_str)).await
}

#[tauri::command]
pub async fn get_range_summary(
    app: AppHandle,
    agent: Option<String>,
    from: String,
    to: String,
) -> std::result::Result<RangeSummary, String> {
    blocking(app, move |state| {
        let settings = crate::lock(&state.settings).clone();
        let currencies = native_cost_currencies(state, &settings);
        let basis = CostBasis::new(&settings.pricing, settings.exchange_rate, &currencies);
        // 峰谷:按小时表算出各桶的高峰占比。只有填了 peak 档的模型会受影响。
        let peaks = state
            .store
            .peak_shares(agent.as_deref(), &from, &to, &settings.pricing)
            .unwrap_or_default();
        let basis = basis.with_peaks(&peaks);
        let mut s = state
            .store
            .range_summary(
                agent.as_deref(),
                &from,
                &to,
                &basis,
                Some(&settings.enabled_agents),
                Some(&peaks),
            )
            .map_err(err_str)?;
        // cost 字段恒为 ¥;currency 只是"前端该按哪个币种展示"的提示
        s.currency = settings.currency.clone();
        Ok(s)
    })
    .await
}

#[tauri::command]
pub async fn get_daily(
    app: AppHandle,
    agent: Option<String>,
    from: Option<String>,
    to: Option<String>,
    granularity: Option<String>,
    model: Option<String>,
    by_model: Option<bool>,
) -> std::result::Result<Vec<DailyUsage>, String> {
    blocking(app, move |state| {
        let from = from.unwrap_or_else(|| date_str(chrono::Duration::days(29)));
        let to = to.unwrap_or_else(today_str);
        let g = granularity.unwrap_or_else(|| "day".into());
        let g = match g.as_str() {
            "hour" | "month" => g,
            _ => "day".into(),
        };
        let mut rows = state
            .store
            .daily(
                agent.as_deref(),
                &from,
                &to,
                &g,
                model.as_deref(),
                by_model.unwrap_or(false),
            )
            .map_err(err_str)?;
        if agent.is_none() {
            let enabled = crate::lock(&state.settings).enabled_agents.clone();
            rows.retain(|r| enabled.iter().any(|id| id == &r.agent));
        }
        Ok(rows)
    })
    .await
}

#[tauri::command]
pub async fn get_hour_profile(
    app: AppHandle,
    agent: Option<String>,
    from: Option<String>,
    to: Option<String>,
    model: Option<String>,
) -> std::result::Result<Vec<crate::model::HourProfile>, String> {
    blocking(app, move |state| {
        let from = from.unwrap_or_else(|| date_str(chrono::Duration::days(29)));
        let to = to.unwrap_or_else(today_str);
        let enabled = crate::lock(&state.settings).enabled_agents.clone();
        let enabled_filter = if agent.is_none() {
            Some(enabled.as_slice())
        } else {
            None
        };
        state
            .store
            .hour_profile(
                agent.as_deref(),
                &from,
                &to,
                model.as_deref(),
                enabled_filter,
            )
            .map_err(err_str)
    })
    .await
}

#[tauri::command]
pub async fn get_sessions(
    app: AppHandle,
    agent: Option<String>,
    from: Option<String>,
    to: Option<String>,
    limit: Option<u32>,
) -> std::result::Result<Vec<SessionUsage>, String> {
    blocking(app, move |state| {
        let from_ms = from.as_deref().and_then(|d| date_boundary_ms(d, false));
        let to_ms = to.as_deref().and_then(|d| date_boundary_ms(d, true));
        let settings = crate::lock(&state.settings).clone();
        let currencies = native_cost_currencies(state, &settings);
        let basis = CostBasis::new(&settings.pricing, settings.exchange_rate, &currencies);
        // 明细表与会话同区间取峰谷占比,保证两张表成本口径一致
        let (from_s, to_s) = session_peak_range(from, to);
        let peaks = state
            .store
            .peak_shares(agent.as_deref(), &from_s, &to_s, &settings.pricing)
            .unwrap_or_default();
        let basis = basis.with_peaks(&peaks);
        let mut rows = state
            .store
            .sessions(
                agent.as_deref(),
                from_ms,
                to_ms,
                limit.unwrap_or(100) as i64,
                &basis,
                Some(&settings.enabled_agents),
                Some(&peaks),
            )
            .map_err(err_str)?;
        attach_cursor_names(&mut rows);
        Ok(rows)
    })
    .await
}

/// 会话明细取峰谷占比的日期区间。没传日期 = 「全部时间」,会话本身不按日期过滤,
/// 占比也得看全部历史;以前这里退回近 30 天,更早的会话就按平价算、和大卡对不上。
fn session_peak_range(from: Option<String>, to: Option<String>) -> (String, String) {
    (
        from.unwrap_or_else(|| "0000-01-01".into()),
        to.unwrap_or_else(|| "9999-12-31".into()),
    )
}

/// Cursor 明细行的 title 原先是模型名。能对上本机 composer 时换成会话的 `name`。
fn attach_cursor_names(rows: &mut [SessionUsage]) {
    if !rows.iter().any(|row| row.agent == "cursor") {
        return;
    }
    let names = providers::cursor::conversation_names();
    if names.is_empty() {
        return;
    }
    for row in rows {
        if row.agent != "cursor" {
            continue;
        }
        let Some(session_id) = row.session_id.as_deref() else {
            continue;
        };
        let Some(conversation) = providers::cursor::conversation_id(session_id) else {
            continue;
        };
        if let Some(name) = names.get(conversation) {
            row.title = Some(name.clone());
        }
    }
}

/// 触发一次后台增量扫描;full=true 时清空该 Agent 本地数据重扫。
///
/// 以前每次调用都无条件 spawn 一个线程:连点托盘就会排队一串扫描,一个接一个地跑完,
/// 期间界面看起来像卡住。现在改成"登记 + 合并":已有 worker 时只把一个待跑标记置上,
/// 由它跑完当前轮后在收尾处再跑一次;非全量请求遇到全量请求会升级成全量,而不是各跑一遍。
#[tauri::command]
pub fn rescan(app: AppHandle, full: Option<bool>) {
    request_scan(&app, full.unwrap_or(false));
}

#[tauri::command]
pub fn get_settings(app: AppHandle) -> Settings {
    crate::lock(&app.state::<AppState>().settings).clone()
}

// ---- 额度页 ----

/// 读内存缓存,**不发网络** —— 前端切到额度页要秒开。
#[tauri::command]
pub fn get_limits(app: AppHandle) -> Vec<limits::ProviderLimits> {
    app.state::<AppState>().limits.snapshot()
}

/// 强制拉取。`account` 只给单个账号时只刷新那一个(失败也只影响它)。
///
/// **必须是 async 命令**。Tauri 对非 async 命令判为 `ExecutionContext::Blocking`,
/// 命令体是**内联在 IPC 调用里**执行的(见 tauri-macros 的 `body_blocking`),
/// 也就是跑在窗口/事件循环那条线程上。这里做的是阻塞式网络 I/O,于是:
///
/// - 某家登录态失效(如 Codex 没有 `auth.json` → 走网络请求拿到 401),
///   或者域名连不通要等连接超时,整条链路的耗时直接冻结 UI;
/// - 多账号是**串行**拉的,耗时相加;
/// - 而 http 层还会"环境变量代理 → 系统代理 → 直连"逐档重试,再乘一遍。
///
/// 改成 async 后命令体被 `respond_async` 派到 async 线程池,UI 线程不再等待。
/// 里面仍是阻塞调用,所以用 `spawn_blocking` 而不是直接在 async 上下文里跑 ——
/// 阻塞一个 tokio worker 会饿死其它任务。
#[tauri::command]
pub async fn refresh_limits(
    app: AppHandle,
    account: Option<String>,
) -> std::result::Result<Vec<limits::ProviderLimits>, String> {
    // 网络 I/O(以及等后台那一轮结束)放阻塞线程池:UI 线程和 tokio worker 都不该被它占住
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        limits::refresh(&state, account.as_deref());
        state.limits.snapshot()
    })
    .await
    .map_err(|e| format!("额度刷新任务失败: {e}"))
}

/// 设置里的账号清单(含内置那条)+ 该 Provider 是否启用
#[tauri::command]
pub fn list_limit_accounts(app: AppHandle) -> Vec<LimitAccountView> {
    let state = app.state::<AppState>();
    let settings = crate::lock(&state.settings).clone();
    limits::resolve_accounts(&settings)
        .into_iter()
        .map(|p| {
            let key_present = p
                .account
                .secret_ref
                .as_deref()
                .map(limits::credential::exists)
                .unwrap_or(false);
            let cookie_present = p
                .account
                .cookie_ref
                .as_deref()
                .map(limits::credential::exists)
                .unwrap_or(false);
            LimitAccountView {
                id: p.account.id,
                provider: p.account.provider,
                label: p.account.label,
                plan: p.account.plan,
                home: p.account.home,
                secret_ref: p.account.secret_ref,
                cookie_ref: p.account.cookie_ref,
                key_present,
                cookie_present,
                builtin: p.builtin,
            }
        })
        .collect()
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LimitAccountView {
    pub id: String,
    pub provider: String,
    pub label: String,
    pub plan: String,
    pub home: Option<String>,
    pub secret_ref: Option<String>,
    pub cookie_ref: Option<String>,
    /// 该账号的 API Key 条目是否已写入。只有布尔值,没有密钥。
    pub key_present: bool,
    /// StepFun 控制台 Cookie 是否已写入。
    pub cookie_present: bool,
    /// 内置账号不可删
    pub builtin: bool,
}

/// 新增/更新一个额外账号,并在同一次调用里写入密钥。
///
/// `api_key` / `console_cookie` 只在这次命令里出现:写进系统凭据库后就丢掉,
/// 不进设置 JSON,也不出现在任何返回值里。空字符串表示沿用已有条目。
/// 凭据写入失败时账号记录不落盘。
#[tauri::command]
pub fn save_limit_account(
    app: AppHandle,
    account: LimitAccount,
    api_key: Option<String>,
    console_cookie: Option<String>,
) -> std::result::Result<(), String> {
    let state = app.state::<AppState>();
    let mut settings = crate::lock(&state.settings);
    let (account, writes) = limits::prepare_account(
        &settings.limit_accounts,
        account,
        api_key,
        console_cookie,
    )?;
    let is_new = !settings.limit_accounts.iter().any(|a| a.id == account.id);
    let mut written: Vec<String> = Vec::new();
    for (name, secret) in &writes {
        if let Err(e) = limits::credential::set(name, secret) {
            // 新建失败就撤掉刚写的条目。更新失败不能删:同一个名字上还留着旧密钥。
            if is_new {
                for n in written.iter().rev() {
                    let _ = limits::credential::delete(n);
                }
            }
            return Err(e);
        }
        written.push(name.clone());
    }
    let mut next = settings.clone();
    let account_id = account.id.clone();
    match next.limit_accounts.iter_mut().find(|a| a.id == account_id) {
        Some(slot) => *slot = account,
        None => next.limit_accounts.push(account),
    }
    if let Err(e) = next.save(&state.settings_path) {
        if is_new {
            for n in written.iter().rev() {
                let _ = limits::credential::delete(n);
            }
        }
        return Err(err_str(e));
    }
    *settings = next;
    Ok(())
}

/// 删除一个额外账号。**内置账号删不掉**(它不是存在设置里的,是合成出来的)。
#[tauri::command]
pub fn delete_limit_account(app: AppHandle, id: String) -> std::result::Result<(), String> {
    let state = app.state::<AppState>();
    let mut settings = crate::lock(&state.settings);
    let Some(removed) = settings
        .limit_accounts
        .iter()
        .find(|a| a.id == id)
        .cloned()
    else {
        return Err("内置账号不能删除(可在设置里取消勾选该额度来源)".into());
    };
    let credential_names = limits::owned_credential_names(&removed);
    let mut next = settings.clone();
    next.limit_accounts.retain(|a| a.id != id);
    next.save(&state.settings_path).map_err(err_str)?;
    // 缓存里也要跟着消失,否则删除后卡片还挂着旧数字
    let keep: Vec<String> = limits::resolve_accounts(&next)
        .into_iter()
        .map(|p| p.account.id)
        .collect();
    *settings = next;
    state.limits.retain_accounts(&keep);
    for name in credential_names {
        if let Err(e) = limits::credential::delete(&name) {
            eprintln!("[otr] 删除账号凭据失败 {name}: {e}");
        }
    }
    Ok(())
}

/// 勾选/取消勾选一个额度来源(StepFun 默认关闭,靠这里打开)
#[tauri::command]
pub fn set_limit_provider(
    app: AppHandle,
    provider: String,
    enabled: bool,
) -> std::result::Result<(), String> {
    if !crate::settings::LIMIT_PROVIDERS.contains(&provider.as_str()) {
        return Err(format!("不支持的额度来源:{provider}"));
    }
    let state = app.state::<AppState>();
    let mut settings = crate::lock(&state.settings);
    let mut next = settings.clone();
    if enabled {
        if !next.limit_providers.iter().any(|p| p == &provider) {
            next.limit_providers.push(provider);
        }
    } else {
        next.limit_providers.retain(|p| p != &provider);
    }
    next.save(&state.settings_path).map_err(err_str)?;
    let keep: Vec<String> = limits::resolve_accounts(&next)
        .into_iter()
        .map(|p| p.account.id)
        .collect();
    *settings = next;
    state.limits.retain_accounts(&keep);
    Ok(())
}

/// 凭据存在性 —— **只有布尔值,永不返回密钥**。
#[tauri::command]
pub fn list_limit_credentials() -> Vec<CredentialView> {
    limits::credential::list()
        .into_iter()
        .map(|(name, present)| CredentialView { name, present })
        .collect()
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CredentialView {
    pub name: String,
    pub present: bool,
}

/// 写入凭据(进系统凭据库)。传空字符串等于删除。
#[tauri::command]
pub fn save_limit_credential(name: String, secret: String) -> std::result::Result<(), String> {
    if !limits::credential::is_allowed_name(&name) {
        return Err(format!("未知的凭据条目:{name}"));
    }
    limits::credential::set(&name, &secret)
}

#[tauri::command]
pub fn delete_limit_credential(name: String) -> std::result::Result<(), String> {
    if !limits::credential::is_allowed_name(&name) {
        return Err(format!("未知的凭据条目:{name}"));
    }
    limits::credential::delete(&name)
}

/// 出现过的全部模型名(设置页定价表用)
#[tauri::command]
pub async fn list_models(app: AppHandle) -> std::result::Result<Vec<String>, String> {
    blocking(app, |state| state.store.list_models().map_err(err_str)).await
}

#[tauri::command]
pub fn save_settings(app: AppHandle, mut settings: Settings) -> std::result::Result<(), String> {
    let state = app.state::<AppState>();
    // 前端总会带上 preferredMode;万一缺了(旧快照),按 theme 补齐,别存个空串
    settings.normalize_preferred_mode();
    let agents_changed = {
        let mut guard = crate::lock(&state.settings);
        settings.keep_limit_config_from(&guard);
        // 先落盘再改内存:反过来的话写盘失败时界面看着已生效,重启就变回去了
        settings.save(&state.settings_path).map_err(err_str)?;
        let changed = guard.agents_changed(&settings);
        *guard = settings;
        changed
    };
    crate::match_window_background(&app);
    // 小卡片一直开着、只是藏起来,主题和币种要主动告诉它
    let _ = app.emit_to(crate::popover::LABEL, "settings://changed", ());
    // 单价、币种、主题不影响用量数据,前端保存后会自己重新查询,不用陪跑一轮扫描
    if !agents_changed {
        return Ok(());
    }
    // 今日总量只算启用的 Agent;停用时扫描不会写入新数据,等不到它来更新
    crate::tray::update_today(&app);
    // 新启用的 Agent 立即补一次扫描,并按新配置重挂文件监听
    request_scan(&app, false);
    let current = crate::lock(&state.settings).clone();
    if let Some(w) = crate::lock(&state.watcher).as_ref() {
        w.rewatch(crate::watcher::current_targets(&state, &current));
    }
    Ok(())
}

// ---- 主题 ----

/// 用户主题目录:与 settings.json 同级的 `themes/`。不存在就建出来,方便用户找到。
fn themes_dir_of(state: &AppState) -> std::result::Result<std::path::PathBuf, String> {
    let base = state
        .settings_path
        .parent()
        .ok_or_else(|| "无法定位应用数据目录".to_string())?;
    let dir = themes::themes_dir(base);
    themes::ensure_dir(&dir).map_err(|e| format!("创建主题目录失败:{e}"))?;
    Ok(dir)
}

/// 枚举并读出用户主题目录里的主题文件。**没有参数**:前端不能指定路径,
/// 读取范围只在固定目录内(符号链接跳过、单文件限 256 KiB)。解析与校验在前端。
#[tauri::command]
pub fn list_themes(app: AppHandle) -> std::result::Result<Vec<themes::ThemeFile>, String> {
    let state = app.state::<AppState>();
    let dir = themes_dir_of(&state)?;
    Ok(themes::discover(&dir))
}

/// 主题目录的绝对路径(设置页展示,告诉用户往哪放文件)
#[tauri::command]
pub fn get_themes_dir(app: AppHandle) -> std::result::Result<String, String> {
    let state = app.state::<AppState>();
    Ok(themes_dir_of(&state)?.to_string_lossy().to_string())
}

/// 打开登录窗,登录完成后把合格的 Cookie 写进指定凭据条目。
///
/// 返回值只有一句状态。Cookie 和 JWT 不返回、不写日志。窗口关掉或超时都不会改已有凭据。
/// 必须是 async:建 WebView 不能堵在事件循环那条线程上,等登录也不能堵在上面。
#[tauri::command]
pub async fn capture_console_cookie(
    app: AppHandle,
    provider: String,
    credential_name: String,
) -> std::result::Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || {
        crate::limits::login::capture(&app, &provider, &credential_name)
    })
    .await
    .map_err(|e| format!("登录获取中断:{e}"))?
}

/// 需要手填 Cookie 的套餐(Qwen / StepFun / Mistral)教程窗口。只在用户点「教程」时创建。
///
/// 必须是 async。同步命令跑在事件循环那条线程上,而建 WebView 又要等事件循环
/// 回消息,两边互相等:窗口标题出来了,页面停在白底,关闭消息也进不去。
#[tauri::command]
pub async fn open_cookie_guide(app: AppHandle, provider: String) -> std::result::Result<(), String> {
    let (label, title, id) = match provider.as_str() {
        "qwen" => ("guide-qwen", "Qwen · Cookie 教程", "qwen"),
        "stepfun" => ("guide-stepfun", "StepFun · Cookie 教程", "stepfun"),
        "mistral" => ("guide-mistral", "Mistral · Cookie 教程", "mistral"),
        _ => return Err("这个来源没有 Cookie 教程".into()),
    };
    if let Some(win) = app.get_webview_window(label) {
        // 白屏的那扇关不掉时,先拆掉再重建
        let _ = win.destroy();
    }
    let script = format!("window.__OTR_GUIDE__=\"{id}\";");
    tauri::WebviewWindowBuilder::new(&app, label, tauri::WebviewUrl::App("index.html".into()))
        .title(title)
        .inner_size(440.0, 640.0)
        .min_inner_size(360.0, 480.0)
        .resizable(true)
        .closable(true)
        .center()
        .focused(true)
        .initialization_script(script)
        .build()
        .map_err(err_str)?;
    Ok(())
}

const ICON_EXTS: &[&str] = &["png", "jpg", "jpeg", "webp", "gif", "svg", "ico"];
const ICON_MAX_BYTES: u64 = 1_500_000;

fn agent_id_ok(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn agent_icons_dir(state: &AppState) -> std::path::PathBuf {
    state
        .settings_path
        .parent()
        .unwrap_or(std::path::Path::new("."))
        .join("agent-icons")
}

fn icon_ext(path: &std::path::Path) -> Option<String> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    ICON_EXTS.contains(&ext.as_str()).then_some(ext)
}

fn icon_mime(ext: &str) -> &'static str {
    match ext {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "svg" => "image/svg+xml",
        "ico" => "image/x-icon",
        _ => "application/octet-stream",
    }
}

fn remove_agent_icon_files(dir: &std::path::Path, id: &str) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let prefix = format!("{id}.");
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name == id || name.starts_with(&prefix) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// 把用户选的图片复制到数据目录,返回保存后的路径。设置里的映射由前端写入。
#[tauri::command]
pub fn import_agent_icon(
    app: AppHandle,
    id: String,
    source: String,
) -> std::result::Result<String, String> {
    if !agent_id_ok(&id) {
        return Err("不能用这个名字保存图标".into());
    }
    let source = std::path::PathBuf::from(source);
    let ext = icon_ext(&source).ok_or("只支持 png、jpg、webp、gif、svg、ico")?;
    let meta = std::fs::metadata(&source).map_err(|_| "读不到这个图片文件")?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > ICON_MAX_BYTES {
        return Err("图片需要小于 1.5 MB".into());
    }
    let bytes = std::fs::read(&source).map_err(|_| "读不到这个图片文件")?;
    let state = app.state::<AppState>();
    let dir = agent_icons_dir(&state);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    remove_agent_icon_files(&dir, &id);
    let dest = dir.join(format!("{id}.{ext}"));
    std::fs::write(&dest, bytes).map_err(|e| e.to_string())?;
    Ok(dest.to_string_lossy().to_string())
}

/// 删掉某个 Agent 已保存的图标文件。设置里的映射由前端清掉。
#[tauri::command]
pub fn clear_agent_icon(app: AppHandle, id: String) -> std::result::Result<(), String> {
    if !agent_id_ok(&id) {
        return Err("不能用这个名字保存图标".into());
    }
    let state = app.state::<AppState>();
    remove_agent_icon_files(&agent_icons_dir(&state), &id);
    Ok(())
}

/// 把已保存的图标读成 data URL,只认数据目录里的 agent-icons。
#[tauri::command]
pub fn agent_icon_data(app: AppHandle) -> std::collections::HashMap<String, String> {
    let state = app.state::<AppState>();
    let dir = agent_icons_dir(&state);
    let settings = crate::lock(&state.settings);
    let mut out = std::collections::HashMap::new();
    for (id, path) in &settings.agent_icons {
        let path = std::path::Path::new(path);
        if !path.starts_with(&dir) {
            continue;
        }
        let Some(ext) = icon_ext(path) else {
            continue;
        };
        let Ok(bytes) = std::fs::read(path) else {
            continue;
        };
        if bytes.len() > ICON_MAX_BYTES as usize {
            continue;
        }
        let encoded = base64::engine::general_purpose::STANDARD.encode(&bytes);
        out.insert(id.clone(), format!("data:{};base64,{encoded}", icon_mime(&ext)));
    }
    out
}

/// 查 GitHub 上最新的 Release。联网最长几十秒,不能占着窗口线程。
#[tauri::command]
pub async fn check_update(
    app: AppHandle,
) -> std::result::Result<crate::updater::UpdateInfo, String> {
    tauri::async_runtime::spawn_blocking(move || crate::updater::check(&app))
        .await
        .map_err(|e| format!("检测更新中断:{e}"))?
}

/// 下载并换上新版,成功后程序自己重启。进度走 `update://progress` 事件。
#[tauri::command]
pub async fn install_update(app: AppHandle) -> std::result::Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || crate::updater::install(&app))
        .await
        .map_err(|e| format!("更新中断:{e}"))?
}

#[tauri::command]
pub async fn open_releases() -> std::result::Result<(), String> {
    crate::updater::open_releases()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 「全部时间」不传日期:峰谷占比必须覆盖全部历史,不能退回近 30 天
    #[test]
    fn all_time_sessions_read_peak_shares_from_the_whole_history() {
        let (from, to) = session_peak_range(None, None);
        assert!(from.as_str() < "2000-01-01" && to.as_str() > "2100-01-01");
        let picked = session_peak_range(Some("2026-09-01".into()), Some("2026-09-30".into()));
        assert_eq!(picked, ("2026-09-01".into(), "2026-09-30".into()));
    }
}
