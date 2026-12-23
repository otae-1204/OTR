import {
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
  type CSSProperties,
  type PointerEvent as ReactPointerEvent,
  type ReactNode,
} from "react";
import {
  api,
  LIMIT_PROVIDER_LABELS,
  type Balance,
  type ProviderLimits,
  type QuotaWindow,
} from "../api/bindings";
import { fmtClock, fmtDate, fmtDateTime } from "../lib/format";
import {
  applyLayout,
  hitTestBands,
  parseRowKey,
  rowKey,
  sameLayout,
  type LayoutDrop,
  type RowBand,
} from "../lib/limitsLayout";
import {
  countdown,
  isSingleColumn,
  LAYOUT_KEY,
  readLayout,
  remainingText,
  remainingTone,
  resolveRows,
} from "../lib/limitsView";
import {
  isExpiryWindow,
  quotaMeterLayout,
  sortQuotaWindows,
  type QuotaGroup,
} from "../lib/quotaGroups";
import { CompactQuotaBar } from "./CompactQuotaBar";
import { GripVerticalIcon, RefreshIcon } from "./icons";
import { EmptyState, Skeleton } from "./Skeleton";

const POLL_INTERVAL_MS = 60_000;

/** 到期类窗口的剩余时间。到期不是"重置",不能复用 countdown 的措辞 */
function expiryLeft(expireAt: number, now: number): string {
  const ms = expireAt - now;
  if (ms <= 0) return "已到期";
  const days = Math.floor(ms / 86_400_000);
  return days < 1 ? "不足 1 天" : `剩 ${days} 天`;
}


/**
 * 一个用量窗口:名称 + 剩余百分比 / 进度条 / 重置倒计时。
 *
 * 所有格子(含余额格)都是同样的三段,空的那段也占位:同一行里的进度条
 * 和脚注才对得齐,只有余额的行也不会比有三个窗口的行矮一截。
 */
function QuotaCell({ w, now }: { w: QuotaWindow; now: number }) {
  // usedPercent 为 null 表示上游没给这个字段。
  // 这时**不渲染进度条**:空进度条会让人以为额度见底(或全满),是反向误导。
  const used = typeof w.usedPercent === "number" ? w.usedPercent : null;
  const left = used == null ? null : Math.max(0, 100 - used);
  const cd = countdown(w.resetAt, now);
  const tip = [
    used == null ? "上游未返回用量" : `已用 ${used.toFixed(1)}%`,
    w.resetAt ? `重置于 ${fmtDateTime(w.resetAt)}` : null,
  ]
    .filter(Boolean)
    .join("\n");
  return (
    <div className="min-w-0 space-y-1.5" title={tip}>
      <div className="flex h-5 items-baseline justify-between gap-2">
        <span className="truncate text-xs text-muted-foreground">{w.label}</span>
        {left == null || used == null ? (
          <span className="font-mono text-sm text-muted-foreground">--</span>
        ) : (
          <span className="flex shrink-0 items-baseline gap-1">
            <span
              className={`font-mono text-sm font-semibold tabular-nums ${remainingText(used)}`}
            >
              {left.toFixed(left < 10 ? 1 : 0)}%
            </span>
            <span className="text-10px text-muted-foreground">剩余</span>
          </span>
        )}
      </div>
      {left == null || used == null ? (
        <div className="h-1.5" />
      ) : (
        <div data-theme-part="progress" className="h-1.5 overflow-hidden rounded-full bg-foreground/25">
          <div
            data-theme-part="progress-fill"
            className={`h-full rounded-full transition-all duration-500 ${remainingTone(used)}`}
            style={{ width: `${Math.min(100, left)}%` }}
          />
        </div>
      )}
      <p className="h-4 text-10px leading-4 text-muted-foreground">{cd}</p>
    </div>
  );
}

function BalanceCell({ b }: { b: Balance }) {
  const parts = [
    b.cash != null ? `充值 ${b.cash.toFixed(2)}` : null,
    b.voucher != null ? `赠送 ${b.voucher.toFixed(2)}` : null,
  ].filter(Boolean);
  return (
    <div className="min-w-0 space-y-1.5">
      <div className="flex h-5 items-baseline justify-between gap-2">
        <span className="text-xs text-muted-foreground">余额</span>
        <span className="flex shrink-0 items-baseline gap-1">
          <span className="font-mono text-sm font-semibold tabular-nums">
            {b.amount.toFixed(2)}
          </span>
          <span className="text-10px text-muted-foreground">{b.currency}</span>
        </span>
      </div>
      <div className="h-1.5" />
      <p className="h-4 text-10px leading-4 text-muted-foreground">
        {parts.join(" · ")}
      </p>
    </div>
  );
}

/**
 * 整行、单列行、合并行共用这一套列,进度条才能左右缘都重合。
 *
 * 手柄 | 0.5rem | 账号名 | 1.5rem | 条 | 1.5rem | 条 | 1.5rem | 条
 * 合并行左边的条占第一列,右边的名字占第二列,右边的条占第三列。
 * 单列行只有一条时,它就是第一列,长度和三列行的每一条相同。
 */
const LIMIT_ROW_GRID =
  "group/row relative flex flex-col gap-3 rounded-xl border bg-card px-4 py-3.5 transition-[border-color,box-shadow,background-color] duration-300 md:grid md:min-h-[84px] md:items-center md:gap-x-0 md:gap-y-3 md:grid-cols-[1.25rem_0.5rem_12rem_1.5rem_minmax(0,1fr)_1.5rem_minmax(0,1fr)_1.5rem_minmax(0,1fr)]";

const METRIC_COL = ["md:col-start-5", "md:col-start-7", "md:col-start-9"] as const;
const METRIC_ROW = ["md:row-start-1", "md:row-start-2", "md:row-start-3"] as const;

function metricPlace(index: number): string {
  const col = METRIC_COL[index % 3];
  const row = METRIC_ROW[Math.min(METRIC_ROW.length - 1, Math.floor(index / 3))];
  return `${col} ${row}`;
}

function AccountTitle({ data, now }: { data: ProviderLimits; now: number }) {
  const providerLabel = LIMIT_PROVIDER_LABELS[data.provider] ?? data.provider;
  const name = data.accountLabel || providerLabel;
  const expiries = data.windows.filter(isExpiryWindow);
  const hasData = data.windows.length > 0 || data.balance != null;
  const meta: ReactNode[] = [];
  if (!name.toLowerCase().includes(providerLabel.toLowerCase())) {
    meta.push(providerLabel);
  }
  for (const w of expiries) {
    meta.push(
      <span title={w.label}>
        {fmtDate(w.resetAt)} 到期 · {expiryLeft(w.resetAt as number, now)}
      </span>,
    );
  }
  return (
    <div className="min-w-0">
      <h3 data-theme-part="card-title" className="flex items-center gap-1.5 text-sm font-semibold">
        <span className="truncate">{name}</span>
        {data.planLabel ? (
          <span data-theme-part="badge" className="shrink-0 rounded-md bg-primary/10 px-1.5 py-0.5 text-10px font-medium text-primary">
            {data.planLabel}
          </span>
        ) : null}
        {!data.configured ? (
          <span data-theme-part="badge" className="shrink-0 rounded-md bg-warning/15 px-1.5 py-0.5 text-10px font-medium text-warning-text">
            待配置
          </span>
        ) : null}
      </h3>
      {meta.length > 0 ? (
        <p className="mt-1 flex flex-wrap items-center gap-x-1.5 text-11px text-muted-foreground">
          {meta.map((m, i) => (
            <span key={i} className="flex items-center gap-x-1.5">
              {i > 0 ? <span aria-hidden>·</span> : null}
              {m}
            </span>
          ))}
        </p>
      ) : null}
      {hasData && data.error ? (
        <p
          className="mt-1 text-11px text-warning-text"
          title={data.error}
        >
          刷新失败,显示 {fmtClock(data.fetchedAt)} 的缓存
        </p>
      ) : null}
    </div>
  );
}

function accountCells(data: ProviderLimits, now: number): ReactNode[] {
  const quota = sortQuotaWindows(data.windows.filter((w) => !isExpiryWindow(w)));
  const cells: ReactNode[] = quota.map((w) => <QuotaCell key={w.key} w={w} now={now} />);
  if (data.balance) cells.push(<BalanceCell key="balance" b={data.balance} />);
  return cells;
}

/** 一列一个模型池，复用全局 3 列进度条纵线 */
function PoolCell({ group, now }: { group: QuotaGroup; now: number }) {
  if (group.label.length === 0) {
    return (
      <div className="min-w-0 space-y-2">
        {group.windows.map((w) => (
          <QuotaCell key={w.key} w={w} now={now} />
        ))}
      </div>
    );
  }
  return (
    <div className="min-w-0 space-y-2">
      <div className="truncate text-xs font-semibold text-foreground" title={group.label}>
        {group.label}
      </div>
      {group.windows.map((w) => (
        <CompactQuotaBar key={w.key} w={w} now={now} />
      ))}
    </div>
  );
}

function DragGrip({
  label,
  className,
  style,
  onPointerDown,
}: {
  label: string;
  className?: string;
  style?: CSSProperties;
  onPointerDown: (event: ReactPointerEvent<HTMLButtonElement>) => void;
}) {
  return (
    <button
      type="button"
      draggable={false}
      aria-label={label}
      title={label}
      style={style}
      onPointerDown={onPointerDown}
      className={`flex h-8 w-5 shrink-0 cursor-grab touch-none items-center justify-center rounded-md text-muted-foreground/45 hover:bg-overlay/5 hover:text-foreground active:cursor-grabbing group-hover/row:text-muted-foreground/80 ${
        className ?? ""
      }`}
    >
      <GripVerticalIcon className="h-4 w-4" />
    </button>
  );
}

/** 合并行中间的分隔线。平时只是一条线,悬停才露出手柄,避免左边叠两个拖动条。 */
function SplitHandle({
  className,
  onPointerDown,
}: {
  className?: string;
  onPointerDown: (event: ReactPointerEvent<HTMLButtonElement>) => void;
}) {
  return (
    <button
      type="button"
      draggable={false}
      aria-label="拖动整行"
      title="拖动整行"
      onPointerDown={onPointerDown}
      className={`group/split relative flex h-6 w-full shrink-0 cursor-grab touch-none items-center justify-center self-center md:col-start-6 md:h-8 md:w-5 md:justify-self-center ${
        className ?? ""
      }`}
    >
      <span
        aria-hidden
        className="absolute left-0 right-0 top-1/2 h-px -translate-y-1/2 bg-border md:bottom-0 md:left-1/2 md:right-auto md:top-0 md:h-auto md:w-px md:-translate-x-1/2 md:translate-y-0"
      />
      <GripVerticalIcon className="relative z-10 h-4 w-4 text-transparent group-hover/split:text-muted-foreground/80" />
    </button>
  );
}

interface DragSession {
  ids: string[];
  rowKey: string;
  pointerId: number;
  startX: number;
  startY: number;
  /** 最近一次指针的视口 Y,松手时用它算落点 */
  endY: number;
  active: boolean;
  move: (event: PointerEvent) => void;
  up: (event: PointerEvent) => void;
  key: (event: KeyboardEvent) => void;
}

function stopSession(session: DragSession) {
  window.removeEventListener("pointermove", session.move);
  window.removeEventListener("pointerup", session.up);
  window.removeEventListener("pointercancel", session.up);
  window.removeEventListener("keydown", session.key);
}

export function Limits({ refreshEpoch }: { refreshEpoch: number }) {
  const [items, setItems] = useState<ProviderLimits[] | null>(null);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [now, setNow] = useState(() => Date.now());
  /** null = 用户还没拖过,走 provider 默认顺序 */
  const [layout, setLayout] = useState<string[][] | null>(readLayout);
  const [drag, setDrag] = useState<{ ids: string[]; rowKey: string } | null>(null);
  const [drop, setDrop] = useState<LayoutDrop | null>(null);
  const inFlightRef = useRef(false);
  const pendingRef = useRef<"none" | "cache" | "force">("none");
  const seenEpoch = useRef(refreshEpoch);
  const loadRef = useRef<(force: boolean) => Promise<void>>(async () => {});
  const listRef = useRef<HTMLDivElement>(null);
  const dragRef = useRef<DragSession | null>(null);
  const rowsRef = useRef<string[][]>([]);
  const itemsRef = useRef<ProviderLimits[] | null>(null);
  const singleRef = useRef<Set<string>>(new Set());

  const load = useCallback(async (force: boolean) => {
    if (inFlightRef.current) {
      pendingRef.current =
        force || pendingRef.current === "force" ? "force" : "cache";
      return;
    }
    inFlightRef.current = true;
    setLoading(true);
    try {
      // 先读缓存秒开,再按需真的拉一次
      const cached = await api.getLimits();
      setItems(cached);
      if (force || cached.length === 0) {
        const fresh = await api.refreshLimits();
        setItems(fresh);
      }
      setError(null);
    } catch (err) {
      console.error("[Limits] 拉取失败", err);
      setError(String(err));
    } finally {
      setLoading(false);
      inFlightRef.current = false;
      const pending = pendingRef.current;
      pendingRef.current = "none";
      if (pending !== "none") void loadRef.current(pending === "force");
    }
  }, []);
  loadRef.current = load;

  useEffect(() => {
    void load(false);
  }, [load]);

  // 顶栏刷新已经把额度写进缓存,这里只重读,不再发一遍网络
  useEffect(() => {
    if (seenEpoch.current === refreshEpoch) return;
    seenEpoch.current = refreshEpoch;
    void load(false);
  }, [refreshEpoch, load]);

  // 后端 60 秒刷一轮,前端跟着走;倒计时用本地时钟每秒重算
  useEffect(() => {
    const poll = window.setInterval(() => void load(false), POLL_INTERVAL_MS);
    const tick = window.setInterval(() => setNow(Date.now()), 30_000);
    return () => {
      window.clearInterval(poll);
      window.clearInterval(tick);
    };
  }, [load]);

  // 各行刷新时刻基本相同,统一放页头;刷新失败的行在自己那一行标出缓存时刻
  const lastFetched = items?.reduce((m, it) => Math.max(m, it.fetchedAt), 0) ?? 0;

  const rows = useMemo(
    () => (items ? resolveRows(items, layout) : null),
    [items, layout],
  );
  const byId = useMemo(() => {
    const map = new Map<string, ProviderLimits>();
    for (const it of items ?? []) map.set(it.accountId, it);
    return map;
  }, [items]);
  const singleIds = useMemo(() => {
    const single = new Set<string>();
    for (const it of items ?? []) {
      if (isSingleColumn(it)) single.add(it.accountId);
    }
    return single;
  }, [items]);

  itemsRef.current = items;
  rowsRef.current = rows ?? [];
  singleRef.current = singleIds;

  useEffect(() => {
    return () => {
      const session = dragRef.current;
      if (session) stopSession(session);
      dragRef.current = null;
    };
  }, []);

  useEffect(() => {
    if (!drag) return;
    const body = document.body;
    const prevCursor = body.style.cursor;
    const prevSelect = body.style.userSelect;
    const prevTouch = body.style.touchAction;
    body.style.cursor = "grabbing";
    body.style.userSelect = "none";
    body.style.touchAction = "none";
    return () => {
      body.style.cursor = prevCursor;
      body.style.userSelect = prevSelect;
      body.style.touchAction = prevTouch;
    };
  }, [drag]);

  const locate = (y: number, movingIds: readonly string[]): LayoutDrop | null => {
    const root = listRef.current;
    if (!root) return null;
    const bands: RowBand[] = [];
    for (const el of root.querySelectorAll<HTMLElement>("[data-limit-row]")) {
      const rect = el.getBoundingClientRect();
      const ids = parseRowKey(el.dataset.limitRow ?? "");
      if (ids.length === 0) continue;
      bands.push({ top: rect.top, bottom: rect.bottom, ids });
    }
    return hitTestBands(bands, y, movingIds, singleRef.current);
  };

  const persist = (next: string[][]) => {
    const itemsNow = itemsRef.current;
    const resolved = itemsNow ? resolveRows(itemsNow, next) : next;
    if (sameLayout(rowsRef.current, resolved)) return;
    setLayout(resolved);
    try {
      localStorage.setItem(LAYOUT_KEY, JSON.stringify(resolved));
    } catch (err) {
      console.error("[Limits] 无法保存行顺序", err);
    }
  };

  const begin = (
    event: ReactPointerEvent<HTMLButtonElement>,
    payload: { ids: string[]; rowKey: string },
  ) => {
    if (event.button !== 0) return;
    event.preventDefault();
    event.stopPropagation();
    const previous = dragRef.current;
    if (previous) stopSession(previous);

    const session: DragSession = {
      ids: payload.ids.slice(),
      rowKey: payload.rowKey,
      pointerId: event.pointerId,
      startX: event.clientX,
      startY: event.clientY,
      endY: event.clientY,
      active: false,
      move: () => {},
      up: () => {},
      key: () => {},
    };

    const finish = (commit: boolean) => {
      stopSession(session);
      if (dragRef.current !== session) return;
      dragRef.current = null;
      if (commit && session.active) {
        const target = locate(session.endY, session.ids);
        if (target) persist(applyLayout(rowsRef.current, session.ids, target));
      }
      setDrag(null);
      setDrop(null);
    };

    session.move = (ev: PointerEvent) => {
      if (ev.pointerId !== session.pointerId) return;
      session.endY = ev.clientY;
      if (!session.active) {
        if (Math.hypot(ev.clientX - session.startX, ev.clientY - session.startY) < 4) {
          return;
        }
        session.active = true;
        setDrag({ ids: session.ids, rowKey: session.rowKey });
      }
      ev.preventDefault();
      const target = locate(ev.clientY, session.ids);
      const next =
        target && !sameLayout(rowsRef.current, applyLayout(rowsRef.current, session.ids, target))
          ? target
          : null;
      setDrop((prev) => {
        if (next === null) return prev === null ? prev : null;
        if (
          prev &&
          prev.mode === next.mode &&
          rowKey(prev.rowIds) === rowKey(next.rowIds)
        ) {
          return prev;
        }
        return next;
      });
    };
    session.up = (ev: PointerEvent) => {
      if (ev.pointerId !== session.pointerId) return;
      session.endY = ev.clientY;
      finish(ev.type !== "pointercancel");
    };
    session.key = (ev: KeyboardEvent) => {
      if (ev.key !== "Escape") return;
      finish(false);
    };

    dragRef.current = session;
    window.addEventListener("pointermove", session.move);
    window.addEventListener("pointerup", session.up);
    window.addEventListener("pointercancel", session.up);
    window.addEventListener("keydown", session.key);
  };

  return (
    <div className="space-y-4">
      <div className="flex items-center justify-between gap-3">
        <h2 data-theme-part="page-title" className="text-lg font-semibold">额度</h2>
        <div className="flex items-center gap-3">
          {lastFetched > 0 ? (
            <span
              className="text-xs text-muted-foreground"
              title={fmtDateTime(lastFetched)}
            >
              更新于 {fmtClock(lastFetched)}
            </span>
          ) : null}
          <button
            type="button"
            disabled={loading}
            onClick={() => void load(true)}
            data-theme-part="button"
            className="flex h-8 items-center gap-1.5 rounded-lg border border-border px-3 text-xs font-medium transition-colors hover:bg-overlay/5 disabled:opacity-50"
          >
            <RefreshIcon className={`h-3.5 w-3.5 ${loading ? "animate-spin" : ""}`} />
            刷新
          </button>
        </div>
      </div>

      {items == null ? (
        <div className="space-y-2">
          <Skeleton className="h-20" />
          <Skeleton className="h-20" />
          <Skeleton className="h-20" />
        </div>
      ) : items.length === 0 ? (
        <EmptyState message="还没有启用任何额度来源。到设置 → 额度来源里勾选需要显示的 Provider。" />
      ) : (
        <div ref={listRef} className={`space-y-2 ${drag ? "select-none" : ""}`}>
          {rows?.map((ids) => {
            const key = rowKey(ids);
            const records: ProviderLimits[] = [];
            for (const id of ids) {
              const data = byId.get(id);
              if (data) records.push(data);
            }
            if (records.length !== ids.length) return null;
            const paired = records.length === 2;
            const wholeDragged =
              drag != null &&
              drag.rowKey === key &&
              drag.ids.length === ids.length &&
              drag.ids.every((id, index) => id === ids[index]);
            const gripLabel = singleIds.has(ids[0])
              ? "拖动排序，拖到另一条单列行中间可合并"
              : "拖动排序";
            const merging = drop?.mode === "merge" && rowKey(drop.rowIds) === key;
            const insertBefore = drop?.mode === "before" && rowKey(drop.rowIds) === key;
            const insertAfter = drop?.mode === "after" && rowKey(drop.rowIds) === key;
            const [left, right] = records;
            const primaryLayout = quotaMeterLayout(records[0].windows);
            const primaryCells = accountCells(records[0], now);
            const groupCells: ReactNode[] =
              primaryLayout.kind === "groups"
                ? [
                    ...primaryLayout.groups.map((g) => (
                      <PoolCell key={g.id} group={g} now={now} />
                    )),
                    ...(records[0].balance
                      ? [<BalanceCell key="balance" b={records[0].balance} />]
                      : []),
                  ]
                : [];
            const cellCount =
              primaryLayout.kind === "groups" ? groupCells.length : primaryCells.length;
            const spanRows = Math.max(1, Math.min(3, Math.ceil(cellCount / 3)));
            return (
              <div key={key} className="relative" data-limit-row={key}>
                {insertBefore ? (
                  <div className="pointer-events-none absolute -top-1 left-4 right-4 z-10 h-0.5 rounded-full bg-primary" />
                ) : null}
                {insertAfter ? (
                  <div className="pointer-events-none absolute -bottom-1 left-4 right-4 z-10 h-0.5 rounded-full bg-primary" />
                ) : null}
                <section
                  data-theme-part="card limit-card"
                  className={`${LIMIT_ROW_GRID} ${
                    merging
                      ? "border-primary bg-primary/5 shadow-sm"
                      : "border-border hover:border-primary/60 hover:shadow-sm"
                  } ${wholeDragged ? "border-dashed opacity-40" : ""}`}
                >
                  {paired && left && right ? (
                    <>
                      <DragGrip
                        label="拖出此账号"
                        className={`mt-0.5 md:col-start-1 md:mt-0 md:self-center ${
                          drag != null &&
                          drag.rowKey === key &&
                          drag.ids.length === 1 &&
                          drag.ids[0] === left.accountId
                            ? "opacity-40"
                            : ""
                        }`}
                        onPointerDown={(event) =>
                          begin(event, { ids: [left.accountId], rowKey: key })
                        }
                      />
                      <div
                        className={`min-w-0 md:col-start-3 ${
                          drag != null &&
                          drag.rowKey === key &&
                          drag.ids.length === 1 &&
                          drag.ids[0] === left.accountId
                            ? "opacity-40"
                            : ""
                        }`}
                      >
                        <AccountTitle data={left} now={now} />
                      </div>
                      <div
                        className={`min-w-0 md:col-start-5 ${
                          drag != null &&
                          drag.rowKey === key &&
                          drag.ids.length === 1 &&
                          drag.ids[0] === left.accountId
                            ? "opacity-40"
                            : ""
                        }`}
                      >
                        {accountCells(left, now)}
                      </div>
                      <SplitHandle
                        onPointerDown={(event) => begin(event, { ids, rowKey: key })}
                      />
                      <div
                        className={`flex min-w-0 items-center gap-2 md:col-start-7 ${
                          drag != null &&
                          drag.rowKey === key &&
                          drag.ids.length === 1 &&
                          drag.ids[0] === right.accountId
                            ? "opacity-40"
                            : ""
                        }`}
                      >
                        <DragGrip
                          label="拖出此账号"
                          className="mt-0.5 md:mt-0"
                          onPointerDown={(event) =>
                            begin(event, { ids: [right.accountId], rowKey: key })
                          }
                        />
                        <AccountTitle data={right} now={now} />
                      </div>
                      <div
                        className={`min-w-0 md:col-start-9 ${
                          drag != null &&
                          drag.rowKey === key &&
                          drag.ids.length === 1 &&
                          drag.ids[0] === right.accountId
                            ? "opacity-40"
                            : ""
                        }`}
                      >
                        {accountCells(right, now)}
                      </div>
                    </>
                  ) : (
                    <>
                      <DragGrip
                        label={gripLabel}
                        className="mt-0.5 md:col-start-1 md:mt-0 md:self-center"
                        style={spanRows > 1 ? { gridRow: `1 / span ${spanRows}` } : undefined}
                        onPointerDown={(event) => begin(event, { ids, rowKey: key })}
                      />
                      <div
                        className="min-w-0 md:col-start-3"
                        style={spanRows > 1 ? { gridRow: `1 / span ${spanRows}` } : undefined}
                      >
                        <AccountTitle data={records[0]} now={now} />
                      </div>
                      {primaryLayout.kind === "groups" && groupCells.length > 0 ? (
                        groupCells.map((cell, index) => (
                          <div key={index} className={`min-w-0 md:self-start ${metricPlace(index)}`}>
                            {cell}
                          </div>
                        ))
                      ) : primaryLayout.kind === "flat" && primaryCells.length > 0 ? (
                        primaryCells.map((cell, index) => (
                          <div key={index} className={`min-w-0 ${metricPlace(index)}`}>
                            {cell}
                          </div>
                        ))
                      ) : (
                        <p
                          className={`min-w-0 text-xs leading-relaxed md:col-span-5 md:col-start-5 ${
                            records[0].configured ? "text-danger-text" : "text-muted-foreground"
                          }`}
                        >
                          {records[0].error ?? "暂无数据"}
                        </p>
                      )}
                    </>
                  )}
                  {merging ? (
                    <span data-theme-part="badge" className="pointer-events-none absolute right-3 top-3.5 z-10 rounded-md bg-primary px-1.5 py-0.5 text-10px font-medium text-primary-foreground">
                      松开合并
                    </span>
                  ) : null}
                </section>
              </div>
            );
          })}
        </div>
      )}

      {error ? <p className="text-xs text-danger-text">{error}</p> : null}
    </div>
  );
}
