/**
 * 同步定价 / 切换供应商时保留高峰倍率。
 * 用 esbuild 把 src/lib/peakPrice.ts 打成临时模块再断言,不引入测试框架。
 */
import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const require = createRequire(import.meta.url);
const esbuild = require("esbuild");
const root = join(dirname(fileURLToPath(import.meta.url)), "..");

const built = await esbuild.build({
  absWorkingDir: root,
  entryPoints: ["src/lib/peakPrice.ts"],
  bundle: true,
  format: "esm",
  platform: "node",
  write: false,
});
const { withKeptPeak } = await import(
  `data:text/javascript,${encodeURIComponent(built.outputFiles[0].text)}`
);

const flat = { input: 0.2, output: 1, cacheRead: 0.01, cacheWrite: 0 };
const old = {
  input: 0.15,
  output: 0.6,
  cacheRead: 0.003,
  cacheWrite: 0.15,
  peak: { input: 0.3, output: 1.2, cacheRead: 0.006, cacheWrite: 0.3 },
};

assert.deepEqual(
  withKeptPeak(flat, old),
  { ...flat, peak: { input: 0.4, output: 2, cacheRead: 0.02, cacheWrite: 0 } },
  "保留 2 倍,按新平价重算",
);
assert.deepEqual(withKeptPeak(flat, { ...old, peak: null }), flat, "原来没有高峰档就不加");
assert.deepEqual(withKeptPeak(flat, undefined), flat, "新模型");
assert.equal(withKeptPeak(flat, undefined, 3).peak.output, 3, "先填了倍率、还没有平价");

console.log("peak-price-selftest: ok");
