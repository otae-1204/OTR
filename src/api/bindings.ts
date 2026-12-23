import { invoke } from "@tauri-apps/api/core";
import type { ThemeFile } from "../theme/types";

export interface Totals {
  inputTokens: number;
  outputTokens: number;
  cacheReadTokens: number;
  cacheWriteTokens: number;
  calls: number;
  totalTokens: number;
  cost: number;
  /** 真实吐字覆盖的输出 token。速度 = 它 ÷ genMs */
  genOutputTokens: number;
  /** 真实吐字耗时，毫秒。不含首字之前的等待 */
  genMs: number;
  /** 计入真实速度的请求次数 */
  genSamples: number;
  /** 估算速度（整段请求，可含首字等待）覆盖的输出 token */
  estOutputTokens: number;
  estMs: number;
  estSamples: number;
  /** 首字延迟合计，毫秒。平均 = ttftMs ÷ ttftSamples */
  ttftMs: number;
  ttftSamples: number;
}

export interface AgentSlice {
  agent: string;
  totals: Totals;
}

export interface ModelSlice {
  model: string;
  totals: Totals;
}

/** 轻量摘要:只有今日各 Agent 卡片 + 数据版本号(明细走 RangeSummary / DailyUsage / SessionUsage) */
export interface UsageSummary {
  /** 数据最后一次真正变化的时间,不是查询时间 */
  generatedAt: number;
  /** 只在真的写入用量时递增;前端用它当刷新键 */
  dataVersion: number;
  byAgentToday: AgentSlice[];
}

/** 任意日期范围(可按 Agent 过滤)的统计;日期格式 "YYYY-MM-DD"(本地) */
export interface RangeSummary {
  /** 数据最后一次真正变化的时间,不是查询时间 */
  generatedAt: number;
  from: string;
  to: string;
  agent: string | null;
  /** 本结果成本的币种(跟随全局设置,当前恒为归一化后的 "CNY") */
  currency: string;
  totals: Totals;
  byAgent: AgentSlice[];
  byModel: ModelSlice[];
}

export interface AgentStatus {
  id: string;
  displayName: string;
  detected: boolean;
  enabled: boolean;
  /** 全部时间累计 tokens(卡片右侧那个"累计") */
  totalTokens: number;
  /** 需要用户注意的健康提示(登录失效/分页截断…);null = 正常 */
  notice: string | null;
}

export interface DailyUsage {
  date: string;
  agent: string;
  /** 按模型拆分时才有值;按 Agent 汇总时为空 */
  model?: string;
  inputTokens: number;
  outputTokens: number;
  cacheReadTokens: number;
  cacheWriteTokens: number;
  calls: number;
  totalTokens: number;
  cost: number;
}

export interface SessionUsage {
  agent: string;
  sessionId: string | null;
  project: string | null;
  title: string | null;
  models: string | null;
  startedAt: number | null;
  lastActive: number | null;
  inputTokens: number;
  outputTokens: number;
  cacheReadTokens: number;
  cacheWriteTokens: number;
  calls: number;
  totalTokens: number;
  cost: number;
}

/** 自定义 Agent:复用内置解析器,指向用户指定的数据目录 */
export interface CustomAgentConfig {
  id: string;
  name: string;
  kind: "claude-code" | "codex" | "zcode";
  dir: string;
}

/** 高峰档定价($ / 百万 tokens);缺省 = 该模型无峰谷,按平价计 */
export interface PeakTier {
  input: number;
  output: number;
  cacheRead: number;
  cacheWrite: number;
}

/** 模型定价($ / 百万 tokens);用于给无自带成本的数据估算费用 */
export interface PriceEntry {
  input: number;
  output: number;
  cacheRead: number;
  cacheWrite: number;
  /** DeepSeek 等有峰谷分时计价的模型;缺省时行为与加峰谷之前完全一致 */
  peak?: PeakTier | null;
}

// ---- 额度页 ----

/** 一个额度窗口(5 小时 / 每周 / 每月 / 套餐…) */
export interface QuotaWindow {
  key: string;
  label: string;
  /** 已用百分比;null = 上游没给这个字段 → 显示 "--",**不是** 0 */
  usedPercent?: number | null;
  /** 重置时刻(unix ms) */
  resetAt?: number | null;
  windowSeconds?: number | null;
  /**
   * 模型池。同一池的 5 小时和每周排成一行。
   * 不填则仍按三列平铺。Antigravity 用 gemini / claude_gpt / argon。
   */
  group?: string | null;
  /** 池的显示名。缺省时按 group 用内置名字。 */
  groupLabel?: string | null;
}

export interface Balance {
  amount: number;
  currency: string;
  cash?: number | null;
  voucher?: number | null;
}

/** 一个账号的额度快照 */
export interface ProviderLimits {
  accountId: string;
  accountLabel: string;
  provider: string;
  /** false = 还没配凭据,显示引导文案而不是红色报错 */
  configured: boolean;
  error?: string | null;
  planLabel?: string | null;
  windows: QuotaWindow[];
  balance?: Balance | null;
  /** 本次抓取时刻;0 = 从未成功 */
  fetchedAt: number;
}

export interface LimitAccount {
  id: string;
  provider: string;
  label: string;
  plan: string;
  /** home 模式:该账号的 profile 目录 */
  home?: string | null;
  /** key 模式:系统凭据库里的 API Key 条目名。界面不展示。 */
  secretRef?: string | null;
  /** StepFun 控制台 Cookie 的条目名。界面不展示。 */
  cookieRef?: string | null;
  /** API Key 是否已写入。列表接口才有,保存时不要带。 */
  keyPresent?: boolean;
  /** 控制台 Cookie 是否已写入。 */
  cookiePresent?: boolean;
  /** 内置账号不可删 */
  builtin: boolean;
}

export interface CredentialView {
  name: string;
  present: boolean;
}

/** 支持的额度来源及其 UI 文案 */
export const LIMIT_PROVIDER_LABELS: Record<string, string> = {
  cursor: "Cursor",
  codex: "Codex CLI",
  grok: "Grok",
  deepseek: "DeepSeek",
  openrouter: "OpenRouter",
  minimax: "MiniMax",
  zai: "智谱",
  kimi: "Kimi",
  factory: "Factory",
  mistral: "Mistral",
  qwen: "Qwen",
  stepfun: "StepFun",
  antigravity: "Antigravity",
};

/** home 模式(认证靠本地 CLI 会话)vs key 模式(额度 API 直接吃 key) */
export const LIMIT_PROVIDER_MODE: Record<string, "home" | "key"> = {
  cursor: "home",
  codex: "home",
  grok: "home",
  antigravity: "home",
  deepseek: "key",
  openrouter: "key",
  minimax: "key",
  zai: "key",
  kimi: "key",
  factory: "key",
  mistral: "key",
  qwen: "key",
  stepfun: "key",
};

/** 已实测可用的来源;StepFun 是逆向接口,默认关闭 */
export const DEFAULT_LIMIT_PROVIDERS = [
  "cursor",
  "codex",
  "grok",
  "deepseek",
  "qwen",
  "openrouter",
];

export interface Settings {
  enabledAgents: string[];
  startMinimized: boolean;
  /** 关闭主窗口时收进托盘;false = 退出程序 */
  closeToTray: boolean;
  /**
   * 生效的深浅模式:"dark" | "light"(历史字段名,含义是模式而不是主题)。
   * 选中单模式主题时它跟着变;用户的选择记在 preferredMode。
   */
  theme: string;
  /**
   * 用户偏好的深浅模式:"dark" | "light"。只由设置页的深浅按钮修改,单模式主题不会改它;
   * 换回支持该模式的主题时按它恢复。旧设置文件缺这个字段时由 theme 推导。
   */
  preferredMode?: string;
  /** 当前主题 id(内置 "otr" 或用户主题目录里的主题);缺省 = "otr" */
  themeId?: string;
  customAgents: CustomAgentConfig[];
  pricing: Record<string, PriceEntry>;
  /** 定价来源:model -> "manual" | "models.dev:<provider>";仅用于 UI 展示 */
  pricingSource: Record<string, string>;
  /** 美元 → 人民币汇率(估算换算) */
  exchangeRate: number;
  /** 全局成本显示币种:"CNY" | "USD" */
  currency: string;
  /** Agent id → 用户指定的图标文件路径。空则用内置图标。 */
  agentIcons?: Record<string, string>;
  /** 额度后台刷新间隔(秒) */
  refreshSecs?: number;
  /** 额度页的额外账号(内置账号由后端合成,不在这里) */
  limitAccounts?: LimitAccount[];
  /** 显式启用过的额度来源 */
  limitProviders?: string[];
}

export const AGENT_LABELS: Record<string, string> = {
  dsh: "DSH",
  "claude-code": "Claude Code",
  codex: "Codex CLI",
  antigravity: "Antigravity",
  zcode: "ZCode",
  opencode: "OpenCode",
  pi: "Pi",
  cursor: "Cursor",
  grok: "Grok Build",
};

/*
 * Agent 品牌色与图表调色板现在由主题提供(src/theme/),
 * 组件通过 useTheme().agentColor(id) 取色;默认值见 src/theme/builtin.ts。
 */

export interface UpdateInfo {
  latestVersion: string;
  hasUpdate: boolean;
  /** false 时只能去下载页:这个系统没有安装包,或者暂时拿不到包的校验信息 */
  canInstall: boolean;
  /** 上一次更新没装成的原因 */
  lastError: string | null;
  /** 新版本的更新说明(Markdown)。没有新版本,或者这次没拿到,都是 null */
  notes: string | null;
}

export type UpdateProgress =
  | { stage: "downloading"; downloaded: number; total: number }
  | { stage: "installing" };

/** 托盘弹窗的两种内容:左键的小卡片、右键的菜单 */
export type TrayMode = "card" | "menu";

/** 托盘弹窗上的动作。除了 hide,都会先收起弹窗 */
export type TrayAction = "hide" | "showMain" | "dashboard" | "limits" | "resetTheme" | "quit";

export const api = {
  /** 首屏就绪,显示主窗口。只有启动后第一次有效;设了启动最小化则什么都不做 */
  showMainWhenReady: () => invoke<void>("show_main_when_ready"),
  listAgents: () => invoke<AgentStatus[]>("list_agents"),
  getSummary: () => invoke<UsageSummary>("get_summary"),
  getRangeSummary: (agent: string | null, from: string, to: string) =>
    invoke<RangeSummary>("get_range_summary", { agent, from, to }),
  getDaily: (
    agent: string | null,
    from: string,
    to: string,
    granularity?: "day" | "hour" | "month",
    model?: string | null,
    byModel?: boolean,
  ) =>
    invoke<DailyUsage[]>("get_daily", {
      agent,
      from,
      to,
      granularity: granularity ?? "day",
      model: model ?? null,
      byModel: byModel ?? false,
    }),
  getHourProfile: (
    agent: string | null,
    from: string,
    to: string,
    model?: string | null,
  ) =>
    invoke<{ hour: number; totalTokens: number }[]>("get_hour_profile", {
      agent,
      from,
      to,
      model: model ?? null,
    }),
  getSessions: (
    agent: string | null,
    from: string | null,
    to: string | null,
    limit?: number,
  ) =>
    invoke<SessionUsage[]>("get_sessions", {
      agent,
      from,
      to,
      limit: limit ?? 100,
    }),
  listModels: () => invoke<string[]>("list_models"),
  rescan: (full?: boolean) => invoke<void>("rescan", { full: full ?? false }),
  getSettings: () => invoke<Settings>("get_settings"),
  saveSettings: (settings: Settings) =>
    invoke<void>("save_settings", { settings }),
  // 额度页:getLimits 读内存缓存(不发网络),refreshLimits 才真的拉
  getLimits: () => invoke<ProviderLimits[]>("get_limits"),
  refreshLimits: (account?: string | null) =>
    invoke<ProviderLimits[]>("refresh_limits", { account: account ?? null }),
  listLimitAccounts: () => invoke<LimitAccount[]>("list_limit_accounts"),
  saveLimitAccount: (
    account: Omit<LimitAccount, "builtin" | "keyPresent" | "cookiePresent">,
    secrets?: { apiKey?: string | null; consoleCookie?: string | null },
  ) =>
    invoke<void>("save_limit_account", {
      account,
      apiKey: secrets?.apiKey ?? null,
      consoleCookie: secrets?.consoleCookie ?? null,
    }),
  deleteLimitAccount: (id: string) =>
    invoke<void>("delete_limit_account", { id }),
  setLimitProvider: (provider: string, enabled: boolean) =>
    invoke<void>("set_limit_provider", { provider, enabled }),
  listLimitCredentials: () => invoke<CredentialView[]>("list_limit_credentials"),
  saveLimitCredential: (name: string, secret: string) =>
    invoke<void>("save_limit_credential", { name, secret }),
  deleteLimitCredential: (name: string) =>
    invoke<void>("delete_limit_credential", { name }),
  /** 打开 Cookie 教程窗口。只在用户点击时调用。 */
  openCookieGuide: (provider: string) =>
    invoke<void>("open_cookie_guide", { provider }),
  /** 打开登录窗并写入该凭据条目。返回值只有状态,没有 Cookie。 */
  captureConsoleCookie: (provider: string, credentialName: string) =>
    invoke<string>("capture_console_cookie", { provider, credentialName }),
  // 主题:Rust 只负责枚举并读出用户主题目录里的文件,解析与校验在前端 src/theme/
  listThemes: () => invoke<ThemeFile[]>("list_themes"),
  getThemesDir: () => invoke<string>("get_themes_dir"),
  importAgentIcon: (id: string, source: string) =>
    invoke<string>("import_agent_icon", { id, source }),
  clearAgentIcon: (id: string) => invoke<void>("clear_agent_icon", { id }),
  agentIconData: () => invoke<Record<string, string>>("agent_icon_data"),
  checkUpdate: () => invoke<UpdateInfo>("check_update"),
  /** 成功后程序会自己重启;进度走 `update://progress` */
  installUpdate: () => invoke<void>("install_update"),
  openReleases: () => invoke<void>("open_releases"),
  /** 告诉后端内容换好了、有多高 */
  trayPopoverFit: (mode: TrayMode, height: number) =>
    invoke<void>("tray_popover_fit", { mode, height }),
  trayPopoverAct: (action: TrayAction) => invoke<void>("tray_popover_act", { action }),
};
