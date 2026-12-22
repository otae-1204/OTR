import { api } from "../api/bindings";

/**
 * 启动时主窗口先藏着,首屏的数据和主题都到齐、画好之后再显示,
 * 免得用户看着白屏、骨架、图表一样样冒出来。Rust 侧另有兜底(见 lib.rs `show_main_once`)。
 */
const PARTS = ["theme", "icons", "range", "previous", "trend", "hours", "sessions"] as const;
export type FirstPart = (typeof PARTS)[number];

/** 有一块迟迟不来也不再等。平时远用不到这么久 */
const GIVE_UP_MS = 1_000;
/** 最后一份数据到了之后,留给 React 提交和图表量尺寸的时间 */
const SETTLE_MS = 50;

const waiting = new Set<FirstPart>(PARTS);
let timer: number | undefined;
let shown = false;

function showIn(ms: number): void {
  // 用 setTimeout 而不是 requestAnimationFrame:窗口藏着时浏览器可能不出帧
  window.clearTimeout(timer);
  timer = window.setTimeout(() => {
    shown = true;
    waiting.clear();
    // 先让浏览器按最终数值算一遍样式,再恢复过渡,否则进度条仍会从 0 涨起
    void document.body.offsetWidth;
    delete document.documentElement.dataset.booting;
    api.showMainWhenReady().catch((err) => console.error("[firstShow] 显示窗口失败", err));
  }, ms);
}

/** 主界面挂载时调用一次,开始计兜底时间 */
export function awaitFirstShow(): void {
  if (shown) return;
  document.documentElement.dataset.booting = "";
  showIn(GIVE_UP_MS);
}

/** 首屏的一块已有结果(失败也算)。齐了就显示窗口 */
export function settle(part: FirstPart): void {
  if (waiting.delete(part) && waiting.size === 0) showIn(SETTLE_MS);
}

/** 首屏拿不到数据,直接显示错误提示 */
export function showNow(): void {
  if (!shown) showIn(SETTLE_MS);
}

export function hasShown(): boolean {
  return shown;
}

/** 图表动画时长。窗口显示之前一律不播,否则动画会拖到显示之后才开始 */
export function chartMotion(ms: number): number {
  return shown ? ms : 0;
}
