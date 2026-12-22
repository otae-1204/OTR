import type { PeakTier, PriceEntry } from "../api/bindings";

export type BasePriceField = "input" | "output" | "cacheRead" | "cacheWrite";

function roundPrice(n: number): number {
  return Math.round(n * 1e9) / 1e9;
}

export function buildPeakTier(
  base: Pick<PriceEntry, BasePriceField>,
  multiplier: number,
): PeakTier {
  return {
    input: roundPrice(base.input * multiplier),
    output: roundPrice(base.output * multiplier),
    cacheRead: roundPrice(base.cacheRead * multiplier),
    cacheWrite: roundPrice(base.cacheWrite * multiplier),
  };
}

export function inferPeakMultiplier(p: PriceEntry | undefined): number | null {
  if (!p?.peak) return null;
  const pairs: [number, number][] = [
    [p.input, p.peak.input],
    [p.output, p.peak.output],
    [p.cacheRead, p.peak.cacheRead],
    [p.cacheWrite, p.peak.cacheWrite],
  ];
  for (const [off, on] of pairs) {
    if (off > 0 && Number.isFinite(on) && on > 0) {
      return Math.round((on / off) * 1e4) / 1e4;
    }
  }
  return null;
}

/**
 * 换成新的平价,同时保留原来设的高峰倍率(按新平价重算高峰档)。
 * models.dev 只给平价;整条覆盖会把高峰档一起抹掉,之后高峰时段就悄悄按平价算。
 */
export function withKeptPeak(
  next: PriceEntry,
  prev: PriceEntry | undefined,
  pendingMultiplier?: number,
): PriceEntry {
  const multiplier = inferPeakMultiplier(prev) ?? pendingMultiplier ?? null;
  return multiplier ? { ...next, peak: buildPeakTier(next, multiplier) } : { ...next };
}
