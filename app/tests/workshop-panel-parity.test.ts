import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { dirname, resolve } from "node:path";
import { REFRESH_BACKOFF_MS, shouldAutoRefresh } from "../src/workshop/refreshBackoff.ts";

/**
 * 面板体验对齐 FontManager（AM-0051，AM-0050 全量实机 QA + 对标审计的产物）。
 *
 * 钉住的是 AM 面板 M3 移植时漏掉、而 FontManager 已有且用户能感知的几处：
 * ① 面板一直开着时的 5 分钟兜底刷新 + 15 分钟失败退避（一次断网不能把自动刷新永久打死）；
 * ② 「更新于」以清单 generatedAt 为准 + 相对时间 + 超过 30 分钟提示上游未重算；
 * ③ 导览有「上一步」+ 帮助按钮是「重看导览」；
 * ④ 详情里本机版本低于插件 minAppVersion 时的提示；
 * ⑤ 更新失败与安装失败文案分开；目录字段非法用本地化文案；
 * ⑥ 以上新文案 9 语齐全。
 */

const here = dirname(fileURLToPath(import.meta.url));
const root = resolve(here, "../..");
const read = (p: string) => readFileSync(resolve(root, p), "utf8");

test("shouldAutoRefresh：无错误每拍都拉；有错误按 15 分钟退避，超时可再试（自愈）", () => {
  assert.equal(REFRESH_BACKOFF_MS, 15 * 60_000);
  const now = 1_000_000_000;
  assert.equal(shouldAutoRefresh(now, 0, false), true, "没错误 → 正常节拍");
  assert.equal(shouldAutoRefresh(now, 0, true), false, "有错误但没记时间 → 保守跳过");
  assert.equal(shouldAutoRefresh(now, now - 1000, true), false, "退避期内跳过");
  assert.equal(shouldAutoRefresh(now, now - REFRESH_BACKOFF_MS + 1, true), false, "差 1ms 仍跳过");
  assert.equal(shouldAutoRefresh(now, now - REFRESH_BACKOFF_MS, true), true, "退避到点必须允许重试");
  assert.equal(shouldAutoRefresh(now, now - 5000, true, 1000), true, "可注入退避时长");
});

test("面板常开兜底刷新：5 分钟节拍 + 可见才拉 + 失败退避；pending 轮询时让位", () => {
  const app = read("app/src/workshop/App.tsx");
  assert.match(app, /const IDLE_REFRESH_MS = 5 \* 60_000;/);
  assert.match(app, /if \(uploadOpen && pendingSubs > 0\) return;/, "有更密的 pending 轮询时不叠加");
  assert.match(app, /document\.visibilityState !== "visible"/, "失焦隐藏不空转");
  assert.match(app, /shouldAutoRefresh\(Date\.now\(\), lastFailAt\.current, error !== null\)/);
  assert.match(app, /lastFailAt\.current = 0;/, "成功一拍清掉失败时间（自愈）");
  assert.match(app, /lastFailAt\.current = Date\.now\(\);/, "失败记时间而不是布尔");
});

test("「更新于」= 清单 generatedAt 相对时间 + 30 分钟陈旧提示；缺失回落 fetchedAt", () => {
  const app = read("app/src/workshop/App.tsx");
  assert.match(app, /const STALE_HINT_MS = 30 \* 60_000;/);
  assert.match(app, /function manifestTime\(iso: string \| null \| undefined\): number \| null/);
  assert.match(app, /function fmtAgo\(iso: string \| null \| undefined, fetchedAt: number\): string/);
  assert.match(app, /if \(secs < 45\) return t\("updatedJustNow"\)/, "45 秒内说「刚刚更新」");
  assert.match(app, /setGeneratedAt\(manifestTime\(parsed\.generatedAt\)\)/);
  assert.match(app, /fmtAgo\(index\?\.generatedAt \?\? null, fetchedAt\)/);
  assert.match(app, /generatedAt !== null && Date\.now\(\) - generatedAt > STALE_HINT_MS/);
  assert.match(app, /t\("updatedStaleHint"\)/);
  // 旧绝对时间格式化不应再出现
  assert.equal(/fmtUpdatedAt\(/.test(app), false, "旧绝对时间已移除");
});

test("导览有「上一步」；帮助按钮是「重看导览」；详情有最低版本提示；失败文案分开", () => {
  const app = read("app/src/workshop/App.tsx");
  assert.match(app, /tourStep > 0 &&/, "第 2 步起显示上一步");
  assert.match(app, /setTourStep\(tourStep - 1\)/);
  assert.match(app, /t\("tourPrev"\)/);
  assert.match(app, /aria-label=\{t\("tourReplay"\)\}/);
  assert.match(app, /meetsMinAppVersion\(appVersion, detail\.minAppVersion\)/);
  assert.match(app, /t\("minApp", \{ version: detail\.minAppVersion \?\? "" \}\)/);
  assert.match(app, /const failTitle = mode === "update" \? t\("updateFailed"\) : t\("installFailed"\)/);
  assert.match(app, /e instanceof BadRegistryDirError \? t\("badDir"\)/);
});

test("对齐新增文案 9 语齐全（值不许回退成 key）", () => {
  const i18n = read("app/src/workshop/i18n.ts");
  for (const key of [
    "tourPrev",
    "tourReplay",
    "updatedJustNow",
    "updatedMinutes",
    "updatedHours",
    "updatedDays",
    "updatedStaleHint",
    "minApp",
    "updateFailed",
    "badDir",
  ]) {
    const n = (i18n.match(new RegExp(`"${key}"\\s*:`, "g")) ?? []).length;
    assert.equal(n, 9, `九套语言各一条 ${key}（实际 ${n}）`);
  }
  // AM 文案不能把 FontManager 的名字带进来
  const m = i18n.match(/"minApp":\s*"[^"]*"/g) ?? [];
  assert.equal(m.length, 9);
  assert.ok(m.every((line) => !/FontManager/.test(line)), "minApp 文案不得写 FontManager");
});
