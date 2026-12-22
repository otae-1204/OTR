import { useEffect, useMemo, useState } from "react";
import dayjs from "dayjs";
import {
  Area,
  Bar,
  CartesianGrid,
  ComposedChart,
  Line,
  ResponsiveContainer,
  Tooltip,
  XAxis,
  YAxis,
} from "recharts";
import { api, type DailyUsage } from "../api/bindings";
import { useTheme } from "../theme/ThemeProvider";
import { chartMotion, settle } from "../lib/firstShow";
import { fmtTokens } from "../lib/format";
import { alignPreviousBucket, type PreviousRange } from "../lib/range";
import { EmptyState, Skeleton } from "./Skeleton";
import { TrendingUpIcon } from "./icons";

const KNOWN_ORDER = ["dsh", "claude-code", "codex", "antigravity", "zcode", "opencode", "pi", "cursor", "grok"];
const MAX_DAYS = 366;
/** 和模型占比一样,只单独画前 8 个,其余合成「其他」 */
const TOP_MODELS = 8;
/** 选中模型时合成一条,避开和某个 Agent id 撞车 */
const MODEL_KEY = "__model";

const PREV_KEY = "__prev";

type PivotRow = Record<string, string | number | null>;

function formatPrevBucket(
  bucket: string,
  granularity: Granularity,
  axisYear: string,
): string {
  if (granularity === "hour") {
    const date = bucket.slice(0, 10);
    const hm = bucket.slice(11, 16);
    return date.slice(0, 4) !== axisYear ? `${date} ${hm}` : `${date.slice(5)} ${hm}`;
  }
  if (granularity === "month") return bucket;
  return bucket.slice(0, 4) !== axisYear ? bucket : bucket.slice(5);
}

function TrendTooltip({
  active,
  payload,
  label,
  granularity,
  crossYear,
  showPrev,
  axisYear,
  bars,
}: any) {
  if (!active || !payload || payload.length === 0) return null;
  const series = payload.filter(
    (p: any) => p.dataKey !== PREV_KEY && Number(p.value) > 0,
  );
  const total = series.reduce(
    (acc: number, p: any) => acc + (Number(p.value) || 0),
    0,
  );
  const labelText =
    granularity === "hour" || granularity === "month" || crossYear
      ? String(label)
      : String(label).slice(5);
  const row = payload[0]?.payload as PivotRow | undefined;
  const prevDate = row?.__prevDate;
  const prevValue = row?.[PREV_KEY];
  const prevRow =
    showPrev &&
    typeof prevDate === "string" &&
    typeof prevValue === "number" &&
    prevValue > 0;
  return (
    <div
      data-theme-part="tooltip"
      className="rounded-lg border border-border bg-card px-3 py-2 text-xs shadow-lg"
    >
      <div className="mb-1 flex items-center justify-between gap-4">
        <span className="font-medium text-foreground">{labelText}</span>
        <span className="font-semibold tabular-nums text-foreground">
          {fmtTokens(total)}
        </span>
      </div>
      <div className="space-y-0.5">
        {series.map((p: any) => (
          <div key={String(p.dataKey)} className="flex items-center gap-2">
            <span
              className="h-2 w-2 shrink-0 rounded-full"
              style={{ backgroundColor: p.stroke ?? p.color }}
            />
            <span className="text-muted-foreground">{p.name}</span>
            <span className="ml-auto pl-4 font-medium tabular-nums text-foreground">
              {fmtTokens(Number(p.value) || 0)}
            </span>
          </div>
        ))}
        {prevRow ? (
          <div className="flex items-center gap-2">
            {bars ? (
              <span className="h-2 w-2 shrink-0 rounded-sm bg-muted-foreground/45" />
            ) : (
              <span className="h-0 w-2 shrink-0 border-t border-dashed border-muted-foreground" />
            )}
            <span className="text-muted-foreground">
              上一周期 · {formatPrevBucket(prevDate, granularity, axisYear)}
            </span>
            <span className="ml-auto pl-4 font-medium tabular-nums text-foreground">
              {fmtTokens(prevValue)}
            </span>
          </div>
        ) : null}
      </div>
    </div>
  );
}

type Granularity = "hour" | "day" | "month";

/** 跨度 → 粒度:≤2 天按小时,≤62 天按天,更长按月 */
function pickGranularity(from: string, to: string): Granularity {
  const days = dayjs(to).diff(dayjs(from.slice(0, 10)), "day") + 1;
  if (days <= 2) return "hour";
  if (days <= 62) return "day";
  return "month";
}

function minBucket(rows: DailyUsage[]): string | null {
  if (rows.length === 0) return null;
  let min = rows[0].date;
  for (const r of rows) if (r.date < min) min = r.date;
  return min;
}

function parseAxis(s: string): dayjs.Dayjs {
  if (s.length >= 16 && s[10] === " ") {
    return dayjs(`${s.slice(0, 10)}T${s.slice(11, 16)}:00`);
  }
  return dayjs(s);
}

function buildHourBuckets(from: string, to: string): string[] {
  const out: string[] = [];
  let cur = parseAxis(from).startOf("hour");
  // to 是日期字符串(当天 00:00),必须延伸到当天 23 时,否则只生成一个桶
  const end = dayjs(to).endOf("day").startOf("hour");
  while ((cur.isBefore(end) || cur.isSame(end, "hour")) && out.length < 240) {
    out.push(cur.format("YYYY-MM-DD HH:00"));
    cur = cur.add(1, "hour");
  }
  return out;
}

function buildMonthBuckets(from: string, to: string): string[] {
  const out: string[] = [];
  let cur = dayjs(from).startOf("month");
  const end = dayjs(to).startOf("month");
  while (cur.isBefore(end) || cur.isSame(end, "month")) {
    out.push(cur.format("YYYY-MM"));
    cur = cur.add(1, "month");
  }
  return out;
}

function buildDayBuckets(from: string, to: string): string[] {
  const out: string[] = [];
  let cur = dayjs(from).startOf("day");
  const end = dayjs(to).startOf("day");
  while ((cur.isBefore(end) || cur.isSame(end, "day")) && out.length < MAX_DAYS) {
    out.push(cur.format("YYYY-MM-DD"));
    cur = cur.add(1, "day");
  }
  return out;
}

/** 目标约 8 个刻度;interval=n 表示每隔 n 个桶显示一个 */
function pickTickInterval(count: number): number {
  if (count <= 8) return 0;
  return Math.max(0, Math.ceil(count / 8) - 1);
}

function formatRangeCaption(start: string, to: string, all: boolean): string {
  const fromDay = start.slice(0, 10);
  if (all && fromDay.startsWith("2000-")) return "全部历史";
  if (fromDay === to) return to;
  if (all || fromDay.slice(0, 4) !== to.slice(0, 4)) return `${fromDay} ~ ${to}`;
  return `${fromDay.slice(5)} ~ ${to.slice(5)}`;
}

function bucketsFor(g: Granularity, from: string, to: string): string[] {
  if (g === "hour") return buildHourBuckets(from, to);
  if (g === "month") return buildMonthBuckets(from, to);
  return buildDayBuckets(from, to);
}

interface TrendChartProps {
  agentId: string | null;
  /** Agent id → 显示名 */
  agentNames: Record<string, string>;
  from: string;
  to: string;
  /** 全部时间:轴从该筛选下最早记录起,刻度按「最早记录 → 现在」自适应 */
  all?: boolean;
  refreshKey: number | string;
  /** 上一周期;全部时间没有。虚线按完整窗口的桶序号对齐,不按裁剪后的横轴 */
  previous?: PreviousRange | null;
  /** 扇区点中的模型;null = 各 Agent。同一模型跨 Agent 加总成一条 */
  model?: string | null;
  /** 与扇区相同的颜色 */
  modelColor?: string | null;
}

/** 消耗趋势:面积各自独立;柱状在多个 Agent 时堆成一根,避免柱体被挤成细线。
 *  点中模型后只画这一条。上一周期跟随当前图形(面积时虚线,柱状时半透明柱)。
 *  刻度随范围自适应(≤2天按小时 / ≤62天按天 / 更长按月);
 *  选「全部」时 X 轴从该筛选最早记录拉到今天 */
export function TrendChart({
  agentId,
  agentNames,
  from,
  to,
  all = false,
  refreshKey,
  previous = null,
  model = null,
  modelColor = null,
}: TrendChartProps) {
  const { agentColor, chartPalette } = useTheme();
  const [bars, setBars] = useState(false);
  /** 没点中具体模型时,可以改成按模型拆线 */
  const [byModel, setByModel] = useState(false);
  const modelSplit = byModel && !model;
  const [rows, setRows] = useState<DailyUsage[] | null>(null);
  const [prevRows, setPrevRows] = useState<DailyUsage[] | null>(null);
  const [granularity, setGranularity] = useState<Granularity>(() =>
    pickGranularity(from, to),
  );
  /** 轴起点:全部时间用最早记录,其余用筛选 from */
  const [axisFrom, setAxisFrom] = useState(from);

  useEffect(() => {
    let active = true;
    setPrevRows(null);

    const load = async () => {
      try {
        if (all) {
          const probe = await api.getDaily(agentId, from, to, "day", model, modelSplit);
          if (!active) return;
          const earliest = minBucket(probe);
          if (!earliest) {
            setGranularity("day");
            setAxisFrom(from);
            setRows([]);
            return;
          }
          const g = pickGranularity(earliest, to);
          setGranularity(g);
          setAxisFrom(earliest);
          if (g === "day") {
            setRows(probe);
            return;
          }
          const data = await api.getDaily(agentId, earliest, to, g, model, modelSplit);
          if (!active) return;
          if (g === "hour") {
            setAxisFrom(minBucket(data) ?? earliest);
          }
          setRows(data);
          return;
        }

        const g = pickGranularity(from, to);
        setGranularity(g);
        setAxisFrom(from);
        // 两个周期同时发出。不用 Promise.all:本周期先到就先画,上一周期失败也只是少一条虚线
        const prevRequest = previous
          ? api
              .getDaily(agentId, previous.from, previous.to, g, model, modelSplit)
              .catch((err) => {
                console.error("[TrendChart] 上一周期 getDaily 失败", err);
                return null;
              })
          : null;
        const data = await api.getDaily(agentId, from, to, g, model, modelSplit);
        if (!active) return;
        setRows(data);
        const prev = await prevRequest;
        if (active) setPrevRows(prev);
      } catch (err) {
        console.error("[TrendChart] getDaily 失败", err);
        if (active) setRows([]);
      }
    };

    void load().finally(() => settle("trend"));
    return () => {
      active = false;
    };
  }, [agentId, from, to, all, refreshKey, previous, model, modelSplit]);

  /** 按模型拆分时,用量从高到低,和占比图同一套前 8 名 */
  const modelRank = useMemo(() => {
    if (!modelSplit) return null;
    const totals = new Map<string, number>();
    for (const r of rows ?? []) {
      const name = r.model && r.model.length > 0 ? r.model : "(未知模型)";
      totals.set(name, (totals.get(name) ?? 0) + r.totalTokens);
    }
    return [...totals.entries()].sort(
      (a, b) => b[1] - a[1] || a[0].localeCompare(b[0]),
    );
  }, [rows, modelSplit]);

  /** 出现过数据的序列。模型模式按用量排序;Agent 模式按已知顺序 */
  const agentIds = useMemo(() => {
    if (model) return (rows?.length ?? 0) > 0 ? [MODEL_KEY] : [];
    if (modelRank) {
      const top = modelRank.slice(0, TOP_MODELS).map(([name]) => name);
      if (modelRank.length > TOP_MODELS) top.push("其他");
      return top;
    }
    const ids = new Set<string>();
    for (const r of rows ?? []) ids.add(r.agent);
    return [...ids].sort((a, b) => {
      const ia = KNOWN_ORDER.indexOf(a);
      const ib = KNOWN_ORDER.indexOf(b);
      if (ia !== -1 && ib !== -1) return ia - ib;
      if (ia !== -1) return -1;
      if (ib !== -1) return 1;
      return a.localeCompare(b);
    });
  }, [rows, model, modelRank]);

  /** 连续桶轴。全部时间:从最早记录铺到今天;其余小时/月用筛选范围,天用数据实际范围 */
  const buckets = useMemo<string[]>(() => {
    if (granularity === "hour") {
      return buildHourBuckets(all ? axisFrom : from, to);
    }
    if (granularity === "month") {
      return buildMonthBuckets(all ? axisFrom : from, to);
    }
    if (all) {
      if (!axisFrom || axisFrom.startsWith("2000-")) return [];
      return buildDayBuckets(axisFrom, to);
    }
    const set = new Set((rows ?? []).map((r) => r.date));
    if (set.size === 0) return [];
    const sorted = [...set].sort();
    return buildDayBuckets(sorted[0], sorted[sorted.length - 1]);
  }, [rows, from, to, axisFrom, granularity, all]);

  /** pivot 成 [{date: 桶键, [agentId]: totalTokens}],按桶轴补零。
   *  上一周期按完整窗口的桶序号对齐:横轴砍掉的首尾空日不会把虚线错位。 */
  const data = useMemo<PivotRow[]>(() => {
    const fullCurrent =
      previous && prevRows && !all
        ? bucketsFor(granularity, from, to)
        : null;
    const fullPrevious =
      previous && prevRows && fullCurrent
        ? bucketsFor(granularity, previous.from, previous.to)
        : null;
    const prevSums = new Map<string, number>();
    if (fullPrevious) {
      for (const r of prevRows ?? []) {
        prevSums.set(r.date, (prevSums.get(r.date) ?? 0) + r.totalTokens);
      }
    }
    const topModels = new Set(
      modelRank ? modelRank.slice(0, TOP_MODELS).map(([name]) => name) : [],
    );
    const map = new Map<string, PivotRow>();
    for (const r of rows ?? []) {
      const row = map.get(r.date) ?? { date: r.date };
      const modelName = r.model && r.model.length > 0 ? r.model : "(未知模型)";
      const key = model
        ? MODEL_KEY
        : modelSplit
          ? topModels.has(modelName)
            ? modelName
            : "其他"
          : r.agent;
      row[key] = ((row[key] as number) ?? 0) + r.totalTokens;
      map.set(r.date, row);
    }
    return buckets.map((bucket) => {
      const row = map.get(bucket) ?? { date: bucket };
      for (const id of agentIds) {
        if (row[id] == null) row[id] = 0;
      }
      if (fullCurrent && fullPrevious) {
        const aligned = alignPreviousBucket(bucket, fullCurrent, fullPrevious);
        if (aligned == null) {
          row[PREV_KEY] = null;
          row.__prevDate = null;
        } else {
          row[PREV_KEY] = prevSums.get(aligned) ?? 0;
          row.__prevDate = aligned;
        }
      }
      return row;
    });
  }, [rows, buckets, agentIds, previous, prevRows, granularity, from, to, all, model, modelSplit, modelRank]);

  /** 多个序列各自从 0 起画时,合计虚线会把纵轴撑高。按模型拆开后也不再叠一条总虚线 */
  const showPrev =
    previous != null &&
    prevRows != null &&
    !modelSplit &&
    (model != null || agentIds.length <= 1);

  const seriesColor = (id: string) => {
    if (id === MODEL_KEY) return modelColor ?? "hsl(var(--primary))";
    if (modelSplit) {
      const index = agentIds.indexOf(id);
      return chartPalette[index % Math.max(chartPalette.length, 1)] ?? "hsl(var(--primary))";
    }
    return agentColor(id);
  };
  const seriesName = (id: string) =>
    id === MODEL_KEY ? (model ?? "") : modelSplit ? id : (agentNames[id] ?? id);

  const axisStartDay = axisFrom.slice(0, 10);
  const crossYear = axisStartDay.slice(0, 4) !== to.slice(0, 4);
  const multiDayHours =
    granularity === "hour" &&
    dayjs(axisFrom.slice(0, 10)).format("YYYY-MM-DD") !== to;
  const fmtTick = (v: any) => {
    const s = String(v);
    if (granularity === "hour") {
      return multiDayHours ? `${s.slice(5, 10)} ${s.slice(11, 16)}` : s.slice(11, 16);
    }
    if (granularity === "month") return s;
    return crossYear ? s : s.slice(5);
  };
  const granularityLabel =
    granularity === "hour" ? "按小时" : granularity === "month" ? "按月" : "按天";
  const tickInterval = pickTickInterval(buckets.length);
  /** 按小时的刻度文字更长,固定间隔会叠在一起;交给 recharts 按文字宽度抽稀 */
  const hourAxis = granularity === "hour";
  /** 两个以上的 Agent 并排画柱时,每个时间桶会被均分,柱会细到看不清 */
  const stackBars = bars && agentIds.length > 1;

  return (
    <section
      data-theme-part="card chart-card"
      className="flex h-full flex-col rounded-xl border border-border bg-card p-4 transition-all duration-300 hover:border-primary/60 hover:shadow-sm"
    >
      <div className="flex items-center justify-between gap-2">
        <div
          data-theme-part="card-title"
          className="flex min-w-0 flex-1 items-center gap-1.5 text-sm font-semibold"
        >
          <TrendingUpIcon className="h-4 w-4 shrink-0 text-primary" />
          <span className="shrink-0">消耗趋势</span>
          <span
            className="ml-1 min-w-0 truncate text-xs font-normal text-muted-foreground"
            title={
              model
                ? `${formatRangeCaption(all ? axisFrom : from, to, all)} · ${granularityLabel} · ${model}`
                : `${formatRangeCaption(all ? axisFrom : from, to, all)} · ${granularityLabel} · ${
                    modelSplit ? "各模型 Token 总量" : "各 Agent Token 总量"
                  }`
            }
          >
            {formatRangeCaption(all ? axisFrom : from, to, all)} · {granularityLabel}
            {model ? ` · ${model}` : ""}
          </span>
        </div>
        <div className="flex shrink-0 items-center gap-2">
        {model ? null : (
          <div data-theme-part="segmented" className="flex items-center gap-1 rounded-xl bg-muted p-1">
            {(
              [
                { v: false, label: "Agent" },
                { v: true, label: "模型" },
              ] as const
            ).map(({ v, label }) => (
              <button
                key={label}
                type="button"
                onClick={() => setByModel(v)}
                title={v ? "按模型拆开" : "按 Agent 汇总"}
                data-theme-part="segmented-button"
                data-theme-state={byModel === v ? "selected" : undefined}
                className={`h-7 rounded-lg px-2.5 text-xs font-medium transition-[color,background-color,box-shadow] duration-200 ${
                  byModel === v
                    ? "bg-background shadow-sm text-foreground"
                    : "text-muted-foreground hover:bg-overlay/5"
                }`}
              >
                {label}
              </button>
            ))}
          </div>
        )}
        <div data-theme-part="segmented" className="flex items-center gap-1 rounded-xl bg-muted p-1">
          {(
            [
              { v: false, label: "面积" },
              { v: true, label: "柱状" },
            ] as const
          ).map(({ v, label }) => (
            <button
              key={label}
              type="button"
              onClick={() => setBars(v)}
              title={v ? "同一时间桶画成柱" : modelSplit ? "各模型独立画面积" : "各 Agent 独立画面积"}
              data-theme-part="segmented-button"
              data-theme-state={bars === v ? "selected" : undefined}
              className={`h-7 rounded-lg px-2.5 text-xs font-medium transition-[color,background-color,box-shadow] duration-200 ${
                bars === v
                  ? "bg-background shadow-sm text-foreground"
                  : "text-muted-foreground hover:bg-overlay/5"
              }`}
            >
              {label}
            </button>
          ))}
        </div>
        </div>
      </div>

      {rows === null ? (
        <Skeleton className="mt-3 min-h-64 flex-1" />
      ) : rows.length === 0 || buckets.length === 0 ? (
        <div className="mt-3 flex-1">
          <EmptyState message="所选范围内暂无消耗数据" />
        </div>
      ) : (
        <>
          <div
            data-theme-part="chart"
            className="relative mt-3 h-64 w-full lg:h-auto lg:min-h-64 lg:flex-1"
          >
            <div className="h-full w-full lg:absolute lg:inset-0">
              <ResponsiveContainer width="100%" height="100%">
              <ComposedChart
                data={data}
                margin={{ top: 10, right: 20, left: 0, bottom: hourAxis ? 4 : 0 }}
                barGap={2}
                barCategoryGap={stackBars ? "22%" : "16%"}
              >
                <defs>
                  {agentIds.map((id, index) => (
                    <linearGradient
                      key={id}
                      id={`trend-grad-${index}`}
                      x1="0"
                      y1="0"
                      x2="0"
                      y2="1"
                    >
                      <stop
                        offset="0%"
                      stopColor={seriesColor(id)}
                        stopOpacity={0.25}
                      />
                      <stop
                        offset="100%"
                      stopColor={seriesColor(id)}
                        stopOpacity={0}
                      />
                    </linearGradient>
                  ))}
                </defs>
                <CartesianGrid
                  strokeDasharray="3 3"
                  vertical={false}
                  stroke="hsl(var(--border))"
                  strokeOpacity={0.4}
                />
                <XAxis
                  dataKey="date"
                  axisLine={false}
                  tickLine={false}
                  dy={8}
                  padding={{ left: 8, right: 8 }}
                  interval={hourAxis ? "equidistantPreserveStart" : tickInterval}
                  minTickGap={hourAxis ? 8 : 16}
                  tick={{ fill: "hsl(var(--muted-foreground))", fontSize: 12 }}
                  tickFormatter={fmtTick}
                />
                <YAxis
                  axisLine={false}
                  tickLine={false}
                  width={44}
                  tick={{ fill: "hsl(var(--muted-foreground))", fontSize: 12 }}
                  tickFormatter={(v: any) => fmtTokens(Number(v))}
                />
                <Tooltip
                  content={
                    <TrendTooltip
                      granularity={granularity}
                      crossYear={crossYear}
                      showPrev={showPrev}
                      axisYear={to.slice(0, 4)}
                      bars={bars}
                    />
                  }
                  wrapperStyle={{ zIndex: 50, pointerEvents: "none" }}
                />
                {showPrev && bars ? (
                  <Bar
                    dataKey={PREV_KEY}
                    name="上一周期"
                    fill="hsl(var(--muted-foreground))"
                    fillOpacity={0.28}
                    stroke="hsl(var(--muted-foreground))"
                    strokeDasharray="3 2"
                    strokeWidth={1}
                    maxBarSize={22}
                    radius={[3, 3, 0, 0]}
                    legendType="none"
                  />
                ) : null}
                {agentIds.map((id, index) =>
                  bars ? (
                    <Bar
                      key={id}
                      dataKey={id}
                      name={seriesName(id)}
                      fill={seriesColor(id)}
                      stackId={stackBars ? "agents" : undefined}
                      maxBarSize={stackBars ? 36 : 28}
                      animationDuration={chartMotion(400)}
                      radius={
                        !stackBars || index === agentIds.length - 1
                          ? [3, 3, 0, 0]
                          : [0, 0, 0, 0]
                      }
                    />
                  ) : (
                    <Area
                      key={id}
                      type="monotone"
                      dataKey={id}
                      name={seriesName(id)}
                      stroke={seriesColor(id)}
                      strokeWidth={1.5}
                      fill={`url(#trend-grad-${index})`}
                      animationDuration={chartMotion(400)}
                    />
                  ),
                )}
                {showPrev && !bars ? (
                  <Line
                    type="monotone"
                    dataKey={PREV_KEY}
                    name="上一周期"
                    stroke="hsl(var(--muted-foreground))"
                    strokeWidth={1.5}
                    strokeDasharray="4 4"
                    dot={false}
                    activeDot={false}
                    connectNulls={false}
                    legendType="none"
                    animationDuration={chartMotion(400)}
                  />
                ) : null}
              </ComposedChart>
            </ResponsiveContainer>
            </div>
          </div>
          <div
            data-theme-part="legend"
            className="mt-3 flex flex-wrap content-start items-center gap-x-4 gap-y-1.5 lg:min-h-11"
          >
            {agentIds.map((id) => (
              <span
                key={id}
                className="flex items-center gap-1.5 text-xs text-muted-foreground"
              >
                <span
                  className="h-2 w-2 rounded-full"
                  style={{ backgroundColor: seriesColor(id) }}
                />
                <span className="max-w-[12rem] truncate" title={seriesName(id)}>
                  {seriesName(id)}
                </span>
              </span>
            ))}
            {showPrev ? (
              <span className="flex items-center gap-1.5 text-xs text-muted-foreground">
                {bars ? (
                  <span className="inline-block h-2 w-2.5 rounded-sm bg-muted-foreground/45" />
                ) : (
                  <span className="inline-block w-3.5 border-t border-dashed border-muted-foreground" />
                )}
                上一周期
              </span>
            ) : null}
          </div>
        </>
      )}
    </section>
  );
}
