/** 实时汇率(前端直连,失败静默返回 null) */

/** 实时 USD→CNY 汇率;er-api 主源,frankfurter 回落 */
export async function fetchUsdCnyRate(): Promise<{ rate: number; source: string } | null> {
  try {
    const r = await fetch("https://open.er-api.com/v6/latest/USD");
    const j = await r.json();
    const v = Number(j?.rates?.CNY);
    if (v > 0) return { rate: v, source: "open.er-api.com" };
  } catch {
    /* 回落到下一源 */
  }
  try {
    const r = await fetch("https://api.frankfurter.app/latest?from=USD&to=CNY");
    const j = await r.json();
    const v = Number(j?.rates?.CNY);
    if (v > 0) return { rate: v, source: "frankfurter.app" };
  } catch {
    /* 两源都失败 */
  }
  return null;
}
