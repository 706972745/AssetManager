#!/usr/bin/env node
/**
 * 面板 i18n 自检（AM-0042 · M3，`app/src/workshop/i18n.ts`）。
 *
 * 三条断言（design D-13）：
 *   ① `i18n.ts` 里恰好 **9** 份字典（zh-CN / zh-TW / en / ja / de / es / fr / pt-BR / ru）；
 *   ② 9 份字典的**键集合完全一致**（缺失与多余都报，任何不一致 → exit 1）；
 *   ③ `app/src/workshop/*.tsx` 里 `t("…")` 用到的每个键在 9 份字典里都存在；
 *      `t(\`perm.${p}\`)` 这类模板拼出来的键，按 `.` 前的**前缀**放行
 *      （只要求字典里至少有该前缀下的键，**不**做「补 all/official/community」
 *      那种魔法 —— 那会把真正缺的键静默吞掉）。
 *
 * 用法：`node tools/check-panel-i18n.mjs`（exit 0 = 通过，exit 1 = 有缺键/不一致）
 */
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const workshopDir = path.join(root, "app", "src", "workshop");
const i18nPath = path.join(workshopDir, "i18n.ts");

if (!fs.existsSync(i18nPath)) {
  console.error(`FAIL：找不到面板字典文件 ${i18nPath}（面板前端尚未落盘？）`);
  process.exit(1);
}

const i18nSrc = fs.readFileSync(i18nPath, "utf8");

// 扫**整个 src/workshop 的 .tsx**：弹层/导览拆成独立文件后，只扫 App.tsx 会漏键
const tsxFiles = fs
  .readdirSync(workshopDir)
  .filter((f) => f.endsWith(".tsx"))
  .sort();
const appSrc = tsxFiles
  .map((f) => fs.readFileSync(path.join(workshopDir, f), "utf8"))
  .join("\n");

// ── 1. 收集用到的键 ───────────────────────────────────────────────────
const used = new Set();
for (const m of appSrc.matchAll(/\bt\(\s*["']([^"'\n]+)["']/g)) used.add(m[1]);
// 模板字面量拼出来的键（如 t(`perm.${p}`)）：只记前缀，稍后要求字典里存在该前缀
const templatePrefixes = new Set();
for (const m of appSrc.matchAll(/\bt\(\s*`([A-Za-z0-9_]+)\./g)) templatePrefixes.add(m[1]);

// ── 2. 按大括号配平切出每份字典（跳过字符串/注释里的括号）──────────────
/** 从 `{` 的位置开始，返回成对 `}` 之后的下标（跳过字符串与注释） */
function blockEnd(src, openIdx) {
  let depth = 0;
  let i = openIdx;
  while (i < src.length) {
    const c = src[i];
    const next = src[i + 1];
    if (c === "/" && next === "/") {
      i = src.indexOf("\n", i);
      if (i < 0) return src.length;
      continue;
    }
    if (c === "/" && next === "*") {
      i = src.indexOf("*/", i + 2);
      if (i < 0) return src.length;
      i += 2;
      continue;
    }
    if (c === '"' || c === "'" || c === "`") {
      i += 1;
      while (i < src.length) {
        if (src[i] === "\\") {
          i += 2;
          continue;
        }
        if (src[i] === c) break;
        i += 1;
      }
      i += 1;
      continue;
    }
    if (c === "{") depth += 1;
    else if (c === "}") {
      depth -= 1;
      if (depth === 0) return i;
    }
    i += 1;
  }
  return -1;
}

const dicts = new Map();
// 主口径：`const <name>: Dict = { … }`（与 FontManager 面板字典同写法）
let declRe = /\bconst\s+([A-Za-z_$][\w$]*)\s*:\s*Dict\s*=\s*\{/g;
for (const m of i18nSrc.matchAll(declRe)) {
  const name = m[1];
  if (dicts.has(name)) continue;
  const openIdx = i18nSrc.indexOf("{", m.index + m[0].length - 1);
  const end = blockEnd(i18nSrc, openIdx);
  if (end < 0) continue;
  const body = i18nSrc.slice(openIdx + 1, end);
  const keys = new Set();
  // 键 = 后面紧跟冒号的字符串字面量（值里的字符串后面是逗号/右括号，不会误中）
  for (const km of body.matchAll(/["']([^"'\n]+)["']\s*:/g)) keys.add(km[1]);
  dicts.set(name, keys);
}
// 兜底：若前端没用 `: Dict` 注解（如 `const xx = {…} satisfies Dict`），
// 退而求其次找带双引号键的对象字面量声明（只认 body 里至少 10 个 `"key":` 的）
if (dicts.size === 0) {
  const looseRe = /\bconst\s+([A-Za-z_$][\w$]*)\s*=\s*\{/g;
  for (const m of i18nSrc.matchAll(looseRe)) {
    const name = m[1];
    const openIdx = i18nSrc.indexOf("{", m.index + m[0].length - 1);
    const end = blockEnd(i18nSrc, openIdx);
    if (end < 0) continue;
    const body = i18nSrc.slice(openIdx + 1, end);
    const keys = new Set();
    for (const km of body.matchAll(/["']([^"'\n]+)["']\s*:/g)) keys.add(km[1]);
    if (keys.size >= 10) dicts.set(name, keys);
  }
}

const names = [...dicts.keys()];
console.log(`字典份数：${names.length}（${names.join(", ")}）`);

let failed = false;

// 断言 ①：恰好 9 份
if (names.length !== 9) {
  failed = true;
  console.error(`  ✗ 期望恰好 9 份字典，实际 ${names.length} 份`);
}

// 断言 ②：9 份键集合完全一致
const refName = dicts.has("en") ? "en" : names[0];
const ref = refName ? dicts.get(refName) : new Set();
for (const [name, keys] of dicts) {
  const missing = [...ref].filter((k) => !keys.has(k));
  const extra = [...keys].filter((k) => !ref.has(k));
  if (missing.length) {
    failed = true;
    console.error(`  ✗ ${name} 缺（相对 ${refName}）：${missing.join(", ")}`);
  }
  if (extra.length) {
    failed = true;
    console.error(`  ✗ ${name} 多（相对 ${refName}）：${extra.join(", ")}`);
  }
}

// 断言 ③：t("…") 用到的键在每一份字典里都有；模板键走前缀放行
for (const [name, keys] of dicts) {
  const missing = [...used].filter((k) => !keys.has(k));
  if (missing.length) {
    failed = true;
    console.error(`  ✗ ${name} 缺被 t() 用到的键：${missing.join(", ")}`);
  }
}
for (const prefix of templatePrefixes) {
  const hasAny = [...ref].some((k) => k.startsWith(`${prefix}.`));
  if (!hasAny) {
    failed = true;
    console.error(`  ✗ 模板键前缀 "${prefix}." 在字典里没有任何对应键`);
  }
}

if (failed) {
  console.error("FAIL：面板 i18n 自检未通过");
  process.exit(1);
}
console.log(
  `OK：${names.length} 份字典键集合一致（共 ${ref.size} 键）；${used.size} 个 t() 字面量键全部存在` +
    (templatePrefixes.size ? `；模板前缀 ${[...templatePrefixes].map((p) => `${p}.`).join(", ")} 已放行` : ""),
);
