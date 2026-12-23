/** 额度页和托盘小卡片共用的配色、倒计时和账号顺序 */
import type { ProviderLimits } from "../api/bindings";
import { parseStoredLayout, reconcileLayout } from "./limitsLayout";
import { isExpiryWindow, quotaMeterLayout } from "./quotaGroups";

/** 这台机器上的行序,不是账号配置,所以不进 settings.json */
export const LAYOUT_KEY = "token-show-limits-layout";

/** 剩余百分比的配色:绿 ≥50、橙 ≥25、红 <25 */
export function remainingTone(usedPercent: number): string {
  const left = 100 - usedPercent;
  if (left >= 50) return "bg-success";
  if (left >= 25) return "bg-warning";
  return "bg-danger";
}

export function remainingText(usedPercent: number): string {
  const left = 100 - usedPercent;
  if (left >= 50) return "text-success-label";
  if (left >= 25) return "text-warning-label";
  return "text-danger-label";
}

/** 重置倒计时:只说到"天/小时/分钟"这一档,秒级跳动没有信息量 */
export function countdown(
  resetAt: number | null | undefined,
  now: number,
): string | null {
  if (!resetAt) return null;
  const ms = resetAt - now;
  if (ms <= 0) return "即将重置";
  const mins = Math.floor(ms / 60_000);
  if (mins < 60) return `${mins} 分钟后重置`;
  const hours = Math.floor(mins / 60);
  if (hours < 48) return `${hours} 小时后重置`;
  return `${Math.floor(hours / 24)} 天后重置`;
}

const PROVIDER_ORDER = [
  "cursor",
  "codex",
  "grok",
  "antigravity",
  "deepseek",
  "openrouter",
  "minimax",
  "zai",
  "kimi",
  "factory",
  "mistral",
  "qwen",
  "stepfun",
];

/**
 * 组内顺序:已配置在前,内置账号(id 与 provider 同名)在前,再按账号名。
 * 后端返回顺序不可靠;不先排内置,「备用」会按拼音排到「Codex CLI」前面。
 */
function sortCards(list: ProviderLimits[]): ProviderLimits[] {
  return [...list].sort((a, b) => {
    if (a.configured !== b.configured) return a.configured ? -1 : 1;
    const builtinA = a.accountId === a.provider;
    const builtinB = b.accountId === b.provider;
    if (builtinA !== builtinB) return builtinA ? -1 : 1;
    return (a.accountLabel || a.accountId).localeCompare(
      b.accountLabel || b.accountId,
      "zh-Hans-CN",
    );
  });
}

/** 行的排布顺序:先按 provider 固定档位,组内再按 sortCards */
export function orderedCards(items: ProviderLimits[]): ProviderLimits[] {
  const buckets = new Map<string, ProviderLimits[]>();
  for (const it of items) {
    const list = buckets.get(it.provider) ?? [];
    list.push(it);
    buckets.set(it.provider, list);
  }
  const keys = [
    ...PROVIDER_ORDER.filter((p) => buckets.has(p)),
    ...[...buckets.keys()].filter((p) => !PROVIDER_ORDER.includes(p)),
  ];
  return keys.flatMap((p) => sortCards(buckets.get(p) ?? []));
}

/**
 * 格子列数。到期日写在账号名下面,不占格子;余额占一列。
 * 只有一列时才允许跟另一条单列行并成一行,多列行要留出整行才能横向比较。
 */
function columnCount(data: ProviderLimits): number {
  let n = 0;
  for (const w of data.windows) if (!isExpiryWindow(w)) n += 1;
  if (data.balance != null) n += 1;
  return n;
}

export function isSingleColumn(data: ProviderLimits): boolean {
  // 带模型池的卡要占一整行。并进半行后,池名和两条周期对不齐。
  if (quotaMeterLayout(data.windows).kind !== "flat") return false;
  return columnCount(data) === 1;
}

export function readLayout(): string[][] | null {
  try {
    return parseStoredLayout(localStorage.getItem(LAYOUT_KEY));
  } catch {
    return null;
  }
}

/** 没拖过用默认顺序;拖过的按存储套上来,并丢掉已经不存在的账号 */
export function resolveRows(items: ProviderLimits[], saved: string[][] | null): string[][] {
  const order: string[] = [];
  const seen = new Set<string>();
  for (const it of orderedCards(items)) {
    if (seen.has(it.accountId)) continue;
    seen.add(it.accountId);
    order.push(it.accountId);
  }
  if (!saved) return order.map((id) => [id]);
  const single = new Set<string>();
  for (const it of items) {
    if (isSingleColumn(it)) single.add(it.accountId);
  }
  return reconcileLayout(order, saved, single);
}
