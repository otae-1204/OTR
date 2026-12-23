import {
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type CSSProperties,
  type KeyboardEvent as ReactKeyboardEvent,
  type ReactNode,
} from "react";
import { listen } from "@tauri-apps/api/event";
import {
  api,
  LIMIT_PROVIDER_LABELS,
  type Balance,
  type ProviderLimits,
  type QuotaWindow,
  type Settings,
  type Totals,
  type TrayAction,
  type TrayMode,
} from "../api/bindings";
import { fmtClock, fmtCost, fmtTokens } from "../lib/format";
import { readLayout, resolveRows } from "../lib/limitsView";
import { quotaMeterLayout, sortQuotaWindows } from "../lib/quotaGroups";
import { todayStr } from "../lib/range";
import { OTR_THEME } from "../theme/builtin";
import { resolveTheme } from "../theme/resolve";
import { useTheme } from "../theme/ThemeProvider";
import type { ThemeMode } from "../theme/types";
import { CompactQuotaBar } from "./CompactQuotaBar";
import { ActivityIcon, PowerIcon, RefreshIcon, UndoIcon, WindowIcon } from "./icons";
import { ProviderIcon } from "./ProviderIcon";
import { isMacPlatform } from "./WindowControls";

const POLL_INTERVAL_MS = 30_000;

interface Data {
  settings: Settings;
  today: Totals;
  limits: ProviderLimits[];
}

/** 上游没给百分比的窗口不画:空条会被看成用完了 */
function metersOf(windows: QuotaWindow[]): QuotaWindow[] {
  return sortQuotaWindows(windows.filter((w) => Number.isFinite(w.usedPercent)));
}

/** 只留有数字可看的账号,顺序和额度页一致(包括用户自己拖的) */
function visibleAccounts(limits: ProviderLimits[]): ProviderLimits[] {
  const byId = new Map(limits.map((it) => [it.accountId, it]));
  return resolveRows(limits, readLayout())
    .flat()
    .map((id) => byId.get(id))
    .filter((it): it is ProviderLimits => it !== undefined)
    .filter((it) => it.balance != null || metersOf(it.windows).length > 0);
}

function money(b: Balance): string {
  const symbol = b.currency === "CNY" ? "¥" : b.currency === "USD" ? "$" : `${b.currency} `;
  return `${symbol}${b.amount.toFixed(2)}`;
}

/** 两列并排。整个账号只有一条时才占满一行;多条里落单的保持半宽,长短才能互相比 */
function Meters({ windows, now, only }: { windows: QuotaWindow[]; now: number; only: boolean }) {
  return (
    <div className="grid grid-cols-2 gap-x-3 gap-y-1.5">
      {windows.map((w) => (
        <div key={w.key} className={`min-w-0 ${only ? "col-span-2" : ""}`}>
          <CompactQuotaBar w={w} now={now} />
        </div>
      ))}
    </div>
  );
}

function Account({ data, now, onOpen }: { data: ProviderLimits; now: number; onOpen: () => void }) {
  const layout = quotaMeterLayout(data.windows);
  const meters = metersOf(data.windows);
  return (
    <button
      type="button"
      onClick={onOpen}
      data-theme-part="card limit-card"
      className="block w-full space-y-1.5 rounded-md border border-border/60 bg-card px-2.5 py-2 text-left transition-colors hover:border-primary/60"
    >
      <div className="flex items-center gap-2">
        <span className="flex h-5 w-5 shrink-0 items-center justify-center">
          <ProviderIcon id={data.provider} className="h-[18px] w-[18px]" />
        </span>
        <span className="truncate text-xs font-semibold">
          {data.accountLabel || LIMIT_PROVIDER_LABELS[data.provider] || data.provider}
        </span>
        {data.planLabel ? (
          <span
            data-theme-part="badge"
            className="shrink-0 rounded-md bg-primary/10 px-1.5 py-0.5 text-10px font-medium leading-none text-primary"
          >
            {data.planLabel}
          </span>
        ) : null}
        <span className="ml-auto flex shrink-0 items-baseline gap-2">
          {data.error ? (
            <span className="text-10px text-warning-text" title={data.error}>
              {fmtClock(data.fetchedAt).slice(0, 5)} 的缓存
            </span>
          ) : null}
          {data.balance ? (
            <span className="flex items-baseline gap-1">
              <span className="text-10px text-muted-foreground">余额</span>
              <span className="font-mono text-xs font-semibold tabular-nums">
                {money(data.balance)}
              </span>
            </span>
          ) : null}
        </span>
      </div>
      {layout.kind === "groups" ? (
        layout.groups.map((g) => (
          <div key={g.id} className="space-y-0.5">
            {g.label ? <div className="truncate text-10px font-semibold">{g.label}</div> : null}
            <Meters windows={g.windows} now={now} only={meters.length === 1} />
          </div>
        ))
      ) : meters.length > 0 ? (
        <Meters windows={meters} now={now} only={meters.length === 1} />
      ) : null}
    </button>
  );
}

function FooterButton({
  icon,
  label,
  onClick,
}: {
  icon: ReactNode;
  label: string;
  onClick: () => void;
}) {
  return (
    <button
      type="button"
      onClick={onClick}
      data-theme-part="button"
      className="flex h-8 w-full min-w-0 items-center justify-center gap-1.5 whitespace-nowrap rounded-[8px] text-11px font-medium text-muted-foreground transition-colors hover:bg-overlay/5 hover:text-foreground"
    >
      {icon}
      {label}
    </button>
  );
}

function MenuRow({
  icon,
  label,
  extra,
  danger,
  onClick,
}: {
  icon: ReactNode;
  label: string;
  extra?: string;
  danger?: boolean;
  onClick: () => void;
}) {
  return (
    <button
      type="button"
      role="menuitem"
      onClick={onClick}
      className={`flex h-8 w-full items-center gap-2.5 whitespace-nowrap rounded-[8px] px-2.5 text-xs outline-none transition-colors ${
        danger
          ? "hover:bg-destructive/15 hover:text-danger-text focus-visible:bg-destructive/15 focus-visible:text-danger-text"
          : "hover:bg-overlay/10 focus-visible:bg-overlay/10"
      }`}
    >
      {icon}
      <span className="tabular-nums">{label}</span>
      {extra ? (
        <span className="ml-auto text-11px tabular-nums text-muted-foreground">{extra}</span>
      ) : null}
    </button>
  );
}

function onMenuKey(e: ReactKeyboardEvent<HTMLElement>) {
  if (e.key !== "ArrowDown" && e.key !== "ArrowUp") return;
  e.preventDefault();
  const rows = [...e.currentTarget.querySelectorAll<HTMLElement>("[role=menuitem]")];
  const at = rows.indexOf(document.activeElement as HTMLElement);
  const next = e.key === "ArrowDown" ? at + 1 : at < 0 ? rows.length - 1 : at - 1;
  rows[(next + rows.length) % rows.length]?.focus();
}

/**
 * 右键菜单固定用内置配色,也不挂 `data-theme-part`:
 * 自定义主题把界面弄得看不清时,要靠它「恢复默认主题」和「退出」。
 */
function builtinColors(mode: ThemeMode): CSSProperties {
  return resolveTheme(OTR_THEME, mode, "builtin").cssVars as CSSProperties;
}

/** macOS 用系统外框;别的系统是透明窗口,圆角和阴影自己画,四周的 `p-3` 是留给阴影的 */
const FLOATING = !isMacPlatform();
const FRAME = FLOATING
  ? "rounded-xl border border-border shadow-[0_2px_10px_rgb(0_0_0/0.3)]"
  : "";

/** 托盘弹窗。窗口一直藏着复用,所以只在打开时才拉数据、才轮询 */
export function TrayPopover() {
  const { resync, mode: themeMode } = useTheme();
  /** 后端每次要求打开都换一个新对象,内容没变也要再报一次高度 */
  const [request, setRequest] = useState<{ mode: TrayMode }>({ mode: "card" });
  /** 监听挂好之前不报高度,否则后端紧接着发来的打开通知会丢 */
  const [ready, setReady] = useState(false);
  const [data, setData] = useState<Data | null>(null);
  const [now, setNow] = useState(() => Date.now());
  const [refreshing, setRefreshing] = useState(false);
  const [open, setOpen] = useState(false);
  const loadSeq = useRef(0);

  const load = useCallback(async () => {
    const seq = ++loadSeq.current;
    const day = todayStr();
    try {
      const [settings, range, limits] = await Promise.all([
        api.getSettings(),
        api.getRangeSummary(null, day, day),
        api.getLimits(),
      ]);
      // 先发的查询可能更晚回来
      if (seq !== loadSeq.current) return;
      setData({ settings, today: range.totals, limits });
      setNow(Date.now());
    } catch (err) {
      console.error("[TrayPopover] 读取数据失败", err);
    }
  }, []);

  const act = useCallback((action: TrayAction) => {
    api.trayPopoverAct(action).catch((err) => console.error("[TrayPopover]", action, err));
  }, []);

  useEffect(() => {
    void load();
    let active = true;
    const stops: (() => void)[] = [];
    const on = <T,>(event: string, run: (payload: T) => void) =>
      listen<T>(event, (e) => run(e.payload))
        .then((stop) => {
          if (active) stops.push(stop);
          else stop();
        })
        .catch((err) => console.error(`[TrayPopover] 订阅 ${event} 失败`, err));
    void Promise.all([
      on<TrayMode>("tray://open", (mode) => setRequest({ mode })),
      on<boolean>("tray://visible", setOpen),
      on("settings://changed", () => {
        void resync();
        void load();
      }),
    ]).then(() => {
      if (active) setReady(true);
    });
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") act("hide");
    };
    window.addEventListener("keydown", onKey);
    return () => {
      active = false;
      for (const stop of stops) stop();
      window.removeEventListener("keydown", onKey);
    };
  }, [load, resync, act]);

  useEffect(() => {
    if (!open) return;
    void load();
    const timer = window.setInterval(() => void load(), POLL_INTERVAL_MS);
    let active = true;
    let unlisten: (() => void) | undefined;
    listen("usage://updated", () => void load())
      .then((stop) => {
        if (active) unlisten = stop;
        else stop();
      })
      .catch((err) => console.error("[TrayPopover] 订阅 usage://updated 失败", err));
    return () => {
      active = false;
      window.clearInterval(timer);
      unlisten?.();
    };
  }, [open, load]);

  const refresh = async () => {
    setRefreshing(true);
    try {
      await Promise.all([api.rescan(false), api.refreshLimits()]);
    } catch (err) {
      console.error("[TrayPopover] 刷新失败", err);
    }
    await load();
    setRefreshing(false);
  };

  // 窗口高度跟着内容走。量各块自己的高度,不能量会被窗口撑开的外层,否则只会变高不会变矮
  const frameRef = useRef<HTMLDivElement>(null);
  const headRef = useRef<HTMLElement>(null);
  const listRef = useRef<HTMLDivElement>(null);
  const footRef = useRef<HTMLElement>(null);
  const menuRef = useRef<HTMLDivElement>(null);
  const sent = useRef<{ request: object; height: number } | null>(null);
  useLayoutEffect(() => {
    const frame = frameRef.current;
    // 卡片等第一份数据到了再报:后端收到高度就会显示窗口。菜单要能救急,不等
    if (!ready || !frame || (request.mode === "card" && !data)) return;
    const height = [headRef, listRef, footRef, menuRef].reduce(
      (sum, ref) => sum + (ref.current?.offsetHeight ?? 0),
      frame.offsetHeight - frame.clientHeight,
    );
    if (sent.current?.request === request && sent.current.height === height) return;
    sent.current = { request, height };
    api
      .trayPopoverFit(request.mode, height)
      .catch((err) => console.error("[TrayPopover] 调整高度失败", err));
  });

  // 方向键的监听在菜单上,焦点得先进来;每次打开都重来,免得还停在上次那一行
  useEffect(() => {
    if (request.mode === "menu") menuRef.current?.focus();
  }, [request]);

  const menuColors = useMemo(() => builtinColors(themeMode), [themeMode]);
  const todayTokens = data ? fmtTokens(data.today.totalTokens) : "--";
  const todayCost =
    data && data.today.cost > 0
      ? fmtCost(data.today.cost, data.settings.currency, data.settings.exchangeRate)
      : null;
  const accounts = data ? visibleAccounts(data.limits) : [];
  const fetchedAt = accounts.reduce((m, it) => Math.max(m, it.fetchedAt), 0);

  const shell = (content: ReactNode, frame: { part?: string; style?: CSSProperties }) => (
    <div
      className={`h-screen select-none font-sans ${FLOATING ? "p-3" : ""}`}
      style={frame.style}
      onMouseDown={(e) => {
        // 点在四周的透明边上,看起来就是点在外面
        if (e.target === e.currentTarget) act("hide");
      }}
    >
      <div
        ref={frameRef}
        data-theme-part={frame.part}
        className={`flex h-full flex-col overflow-hidden bg-background text-foreground ${FRAME}`}
      >
        {content}
      </div>
    </div>
  );

  if (request.mode === "menu") {
    const line = <div className="mx-2.5 my-1 h-px bg-border" />;
    const icon = "h-3.5 w-3.5 shrink-0";
    return shell(
      <div ref={menuRef} role="menu" tabIndex={-1} className="p-1.5 outline-none" onKeyDown={onMenuKey}>
        <MenuRow
          icon={<ActivityIcon className={`${icon} text-primary`} />}
          label={`今日 · ${todayTokens} tokens`}
          extra={todayCost ?? undefined}
          onClick={() => act("dashboard")}
        />
        {line}
        <MenuRow
          icon={<WindowIcon className={icon} />}
          label="打开主窗口"
          onClick={() => act("showMain")}
        />
        <MenuRow
          icon={<RefreshIcon className={icon} />}
          label="立即刷新"
          onClick={() => {
            act("hide");
            void refresh();
          }}
        />
        <MenuRow
          icon={<UndoIcon className={icon} />}
          label="恢复默认主题"
          onClick={() => act("resetTheme")}
        />
        {line}
        <MenuRow
          icon={<PowerIcon className={icon} />}
          label="退出"
          danger
          onClick={() => act("quit")}
        />
      </div>,
      { style: menuColors },
    );
  }

  return shell(
    <>
      <header
        ref={headRef}
        data-theme-part="header"
        className="flex shrink-0 items-center gap-2 border-b border-border/50 px-3 py-2.5"
      >
        <button
          type="button"
          onClick={() => act("dashboard")}
          title="打开概览"
          className="flex min-w-0 flex-1 items-center gap-2.5 rounded-lg text-left"
        >
          <span className="flex h-8 w-8 shrink-0 items-center justify-center rounded-lg bg-primary/10">
            <ActivityIcon className="h-4 w-4 text-primary" />
          </span>
          <span className="min-w-0">
            <span className="block text-10px leading-4 text-muted-foreground">今日用量</span>
            <span className="flex items-baseline gap-2">
              <span className="text-base font-semibold leading-5 tabular-nums">
                {todayTokens}
              </span>
              {todayCost ? (
                <span className="truncate text-xs tabular-nums text-muted-foreground">
                  {todayCost}
                </span>
              ) : null}
            </span>
          </span>
        </button>
        <button
          type="button"
          title="刷新用量和额度"
          aria-label="刷新用量和额度"
          disabled={refreshing}
          onClick={() => void refresh()}
          data-theme-part="button"
          className="flex h-8 w-8 shrink-0 items-center justify-center rounded-lg border border-border/60 text-muted-foreground transition-colors hover:bg-overlay/5 hover:text-foreground"
        >
          <RefreshIcon className={`h-4 w-4 ${refreshing ? "animate-spin" : ""}`} />
        </button>
      </header>

      <main data-theme-part="main" className="scroll-thin min-h-0 flex-1 overflow-y-auto">
        <div ref={listRef} className="space-y-1.5 px-2 py-2">
          <div className="flex items-baseline justify-between px-1 text-10px text-muted-foreground">
            <span>剩余额度</span>
            {fetchedAt > 0 ? <span>更新于 {fmtClock(fetchedAt).slice(0, 5)}</span> : null}
          </div>
          {accounts.map((it) => (
            <Account key={it.accountId} data={it} now={now} onOpen={() => act("limits")} />
          ))}
          {accounts.length === 0 ? (
            <button
              type="button"
              onClick={() => act("limits")}
              className="block w-full rounded-lg px-2.5 py-6 text-center text-xs text-muted-foreground transition-colors hover:bg-overlay/5"
            >
              还没有额度数据,打开额度页查看
            </button>
          ) : null}
        </div>
      </main>

      <footer
        ref={footRef}
        className="grid shrink-0 grid-cols-3 items-center gap-1 border-t border-border/50 px-2 py-1.5"
      >
        <FooterButton
          icon={<WindowIcon className="h-3.5 w-3.5" />}
          label="打开主窗口"
          onClick={() => act("showMain")}
        />
        <FooterButton
          icon={<UndoIcon className="h-3.5 w-3.5" />}
          label="恢复默认主题"
          onClick={() => act("resetTheme")}
        />
        <FooterButton
          icon={<PowerIcon className="h-3.5 w-3.5" />}
          label="退出"
          onClick={() => act("quit")}
        />
      </footer>
    </>,
    { part: "app" },
  );
}
