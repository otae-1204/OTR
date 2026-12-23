import type { QuotaWindow } from "../api/bindings";
import { fmtDateTime } from "../lib/format";
import { countdown, remainingText, remainingTone } from "../lib/limitsView";

function compactWindowLabel(label: string): string {
  return label === "5 小时" ? "5h" : label;
}

/**
 * 多池模式（如 Antigravity）和托盘小卡片用的紧凑进度条：
 * 将「周期 · 重置倒计时」合并在条上方同一行，省掉底部脚注行，
 * 既能直接看到重置时间，又保证左右列高度接近常规单行。
 */
export function CompactQuotaBar({ w, now }: { w: QuotaWindow; now: number }) {
  const used = typeof w.usedPercent === "number" ? w.usedPercent : null;
  const left = used == null ? null : Math.max(0, 100 - used);
  const cd = countdown(w.resetAt, now);
  const tip = [
    used == null ? "上游未返回用量" : `已用 ${used.toFixed(1)}%`,
    w.resetAt ? `重置于 ${fmtDateTime(w.resetAt)}` : null,
  ]
    .filter(Boolean)
    .join("\n");
  const label = compactWindowLabel(w.label);
  return (
    <div className="min-w-0 space-y-1" title={tip}>
      <div className="flex items-baseline justify-between gap-2">
        <span className="truncate text-11px text-muted-foreground">
          {cd ? `${label} · ${cd}` : label}
        </span>
        {left == null || used == null ? (
          <span className="font-mono text-xs text-muted-foreground">--</span>
        ) : (
          <span
            className={`shrink-0 font-mono text-xs font-semibold tabular-nums ${remainingText(used)}`}
          >
            {left.toFixed(left < 10 ? 1 : 0)}%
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
    </div>
  );
}
