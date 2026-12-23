/**
 * 打包「插件中心面板」（M3）—— 产出 `panel-am.zip`（+ 可选 `panel-am-meta.json`）。
 *
 * 输入：vite 构建产出的 `app/dist/workshop.html` + 它真正引用到的 `assets/*` chunk。
 * 输出：`panel-am.zip`（zip 内**只有** `workshop.html` + `assets/*`），打印
 *       sha256 / 字节数 / 条目清单；传了 `--version X.Y.Z` 时再写
 *       `panel-am-meta.json`（sha256 / size 由刚写出的 zip 字节现算）。
 *
 * 为什么只打包「用到的」那几个 chunk：vite 多入口构建会把公共依赖拆成共享
 * chunk，主程序与面板都会引用它们。把整个 `app/dist/` 塞进 zip 会把主程序的
 * 产物也带进去 —— 面板就变成了半个主程序，独立更新的意义就没了。
 *
 * 用法（先在 `app/` 跑 `npm run build`）：
 *   node tools/build-workshop-panel.mjs --version 1.0.0
 *   node tools/build-workshop-panel.mjs --version 1.0.1 --meta-in <现有 panel-am-meta.json 路径>
 *   node tools/build-workshop-panel.mjs --out <输出目录>
 *
 * 参数/环境变量：
 * - `--version X.Y.Z`：要发布的版本；**缺省则只出 zip、不写 meta**；
 *   版本必须严格大于 `max(--meta-in 基线, HIGHEST_PUBLISHED)`，否则 exit 1
 *   且**不写任何产物**（负例不会覆盖已产出的 zip / meta）。
 * - `--meta-in <path>`：线上现有 `panel-am-meta.json`；缺省时只用
 *   `tools/panel-meta.mjs` 的 `HIGHEST_PUBLISHED` 当下限（AM 首次发布没有基线）。
 * - `--out <dir>`：输出目录；缺省取环境变量 `WORKSHOP_PANEL_OUT`，再缺省取
 *   `<repo>/_tmp/panel-out`（`_tmp/` 已在 `.gitignore`）。**不写死本机绝对路径**。
 *
 * 安全红线：产物（html/js/css 文本）里出现 GitHub 令牌前缀 → `exit 1`，
 * 判定逻辑在 `tools/panel-meta.mjs`（`scanArtifacts`）。
 */
import { readFileSync, statSync, writeFileSync, mkdirSync } from "node:fs";
import { deflateRawSync } from "node:zlib";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import {
  buildMeta,
  effectiveFloor,
  REASON_TEXT,
  scanArtifacts,
  sha256Hex,
} from "./panel-meta.mjs";

const root = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const dist = join(root, "app", "dist");

/** 读到的 LF 版 html（懒加载缓存，见 readWorkshopHtml） */
let cachedHtml = null;

/**
 * 读 `app/dist/workshop.html`，并把换行**归一成 LF**。
 *
 * 为什么必须归一：这个文件原样进 zip，而 zip 的 sha256 是
 * `panel-am-meta.json` / 面板自动更新的硬门槛。Windows 上
 * `core.autocrlf=true` 会让 checkout 出来的源码带 CRLF 一路进产物 ——
 * 同一份源码打出来的包 sha256 就变了。JS / CSS 由 vite 产出本来就是 LF。
 */
function readWorkshopHtml() {
  if (cachedHtml !== null) return cachedHtml;
  const raw = readFileSync(join(dist, "workshop.html"), "utf8");
  const lf = raw.replace(/\r\n?/g, "\n");
  if (lf !== raw) {
    console.warn("提示：app/dist/workshop.html 含 CRLF，已按 LF 归一");
  }
  cachedHtml = lf;
  return lf;
}

/** 收集 workshop.html 引用到的所有 chunk（含它们 import 的共享 chunk） */
function collectAssets() {
  const html = readWorkshopHtml();
  const queue = [];
  const seen = new Set();
  const push = (rel) => {
    const clean = rel.replace(/^\//, "").replace(/^\.\//, "");
    if (!clean.startsWith("assets/")) return;
    if (seen.has(clean)) return;
    seen.add(clean);
    queue.push(clean);
  };
  for (const m of html.matchAll(/(?:src|href)="([^"]+)"/g)) push(m[1]);
  // 顺着 import 关系把共享 chunk 也带上（"./x-xxx.js" 与 "assets/x-xxx.js" 两种写法）
  while (queue.length > 0) {
    const cur = queue.shift();
    let text;
    try {
      text = readFileSync(join(dist, cur), "utf8");
    } catch {
      continue;
    }
    for (const m of text.matchAll(/["'](?:\.\/|assets\/)([^"']+\.(?:js|css))["']/g)) {
      push(`assets/${m[1]}`);
    }
  }
  return [...seen].sort();
}

// ── 极简 ZIP 写入器（store + deflate；不引第三方依赖）─────────────────
const CRC_TABLE = (() => {
  const table = new Uint32Array(256);
  for (let i = 0; i < 256; i += 1) {
    let c = i;
    for (let k = 0; k < 8; k += 1) c = c & 1 ? 0xedb88320 ^ (c >>> 1) : c >>> 1;
    table[i] = c >>> 0;
  }
  return table;
})();

function crc32(buf) {
  let c = 0xffffffff;
  for (let i = 0; i < buf.length; i += 1) c = CRC_TABLE[(c ^ buf[i]) & 0xff] ^ (c >>> 8);
  return (c ^ 0xffffffff) >>> 0;
}

function writeZip(entries) {
  const chunks = [];
  const central = [];
  let offset = 0;
  for (const { name, data } of entries) {
    const nameBuf = Buffer.from(name, "utf8");
    const crc = crc32(data);
    const deflated = deflateRawSync(data, { level: 9 });
    const useDeflate = deflated.length < data.length;
    const payload = useDeflate ? deflated : data;
    const method = useDeflate ? 8 : 0;
    const local = Buffer.alloc(30);
    local.writeUInt32LE(0x04034b50, 0);
    local.writeUInt16LE(20, 4); // version needed
    local.writeUInt16LE(0x0800, 6); // UTF-8 文件名
    local.writeUInt16LE(method, 8);
    local.writeUInt16LE(0, 10); // time
    local.writeUInt16LE(0x21, 12); // date（固定值：产物要可复现）
    local.writeUInt32LE(crc, 14);
    local.writeUInt32LE(payload.length, 18);
    local.writeUInt32LE(data.length, 22);
    local.writeUInt16LE(nameBuf.length, 26);
    local.writeUInt16LE(0, 28);
    chunks.push(local, nameBuf, payload);

    const cd = Buffer.alloc(46);
    cd.writeUInt32LE(0x02014b50, 0);
    cd.writeUInt16LE(20, 4);
    cd.writeUInt16LE(20, 6);
    cd.writeUInt16LE(0x0800, 8);
    cd.writeUInt16LE(method, 10);
    cd.writeUInt16LE(0, 12);
    cd.writeUInt16LE(0x21, 14);
    cd.writeUInt32LE(crc, 16);
    cd.writeUInt32LE(payload.length, 20);
    cd.writeUInt32LE(data.length, 24);
    cd.writeUInt16LE(nameBuf.length, 28);
    cd.writeUInt32LE(offset, 42);
    central.push(cd, nameBuf);
    offset += local.length + nameBuf.length + payload.length;
  }
  const centralBuf = Buffer.concat(central);
  const end = Buffer.alloc(22);
  end.writeUInt32LE(0x06054b50, 0);
  end.writeUInt16LE(entries.length, 8);
  end.writeUInt16LE(entries.length, 10);
  end.writeUInt32LE(centralBuf.length, 12);
  end.writeUInt32LE(offset, 16);
  return Buffer.concat([...chunks, centralBuf, end]);
}

// ── 参数 ──────────────────────────────────────────────────────────────
function flag(name) {
  const i = process.argv.indexOf(name);
  return i >= 0 && i + 1 < process.argv.length ? process.argv[i + 1] : "";
}
const versionArg = flag("--version").trim();
const metaInArg = flag("--meta-in").trim();
const outArg = flag("--out").trim();
const outDir = outArg
  ? resolve(outArg)
  : process.env.WORKSHOP_PANEL_OUT
    ? resolve(process.env.WORKSHOP_PANEL_OUT)
    : join(root, "_tmp", "panel-out");
const outZip = join(outDir, "panel-am.zip");

// ── 主流程 ────────────────────────────────────────────────────────────
if (!statSync(join(dist, "workshop.html"), { throwIfNoEntry: false })) {
  console.error("拒绝产出：app/dist/workshop.html 不存在 —— 先在 app/ 跑 `npm run build`");
  process.exit(1);
}

const assets = collectAssets();
const entries = [
  { name: "workshop.html", data: Buffer.from(readWorkshopHtml(), "utf8") },
  ...assets.map((rel) => ({ name: rel, data: readFileSync(join(dist, rel)) })),
];
const zip = writeZip(entries);

// 安全红线：只扫文本产物（html/js/css），二进制里出现 `ghp_` 字节纯属巧合
const leaked = scanArtifacts(
  entries
    .filter((e) => /\.(?:html|js|css)$/.test(e.name))
    .map((e) => ({ name: e.name, text: e.data.toString("utf8") })),
);
if (leaked) {
  console.error(`安全红线：${leaked.name} 里出现 ${leaked.prefix} 开头的字符串（疑似 GitHub 令牌）`);
  console.error("拒绝产出：面板是公开下载的 release 资产，令牌绝不能进产物。");
  process.exit(1);
}

// ── meta 版本闸门：**先校验、再落盘**（负例不覆盖已产出的 zip / meta）──
let built = null;
let current = null;
if (versionArg) {
  if (metaInArg) {
    try {
      current = JSON.parse(readFileSync(resolve(metaInArg), "utf8"));
    } catch (err) {
      console.error(`拒绝产出：读不了 --meta-in 指定的现有 meta（${metaInArg}）：${err.message}`);
      process.exit(1);
    }
  }
  built = buildMeta({ version: versionArg, zipBytes: zip, current });
  if (!built.ok) {
    console.error(`拒绝产出 v${versionArg}：${REASON_TEXT[built.reason] ?? built.reason}`);
    if (built.detail) console.error(`  ${built.detail}`);
    process.exit(1);
  }
}

mkdirSync(outDir, { recursive: true });
writeFileSync(outZip, zip);

const sha = sha256Hex(zip);
console.log(`输出：${outZip}`);
console.log(`体积：${zip.length} 字节`);
console.log(`sha256：${sha}`);
console.log(`条目数：${entries.length}`);
console.log("内部结构：");
for (const e of entries) console.log(`  ${e.name}（${e.data.length} 字节）`);

if (!built) {
  console.log("未传 --version：只出 zip，不写 panel-am-meta.json（正式发布请带上 --version）。");
} else {
  const metaPath = join(outDir, "panel-am-meta.json");
  writeFileSync(metaPath, JSON.stringify(built.meta, null, 2) + "\n");
  console.log(`meta：${metaPath}`);
  console.log(
    `  version=${built.meta.version}  size=${built.meta.size}  sha256=${built.meta.sha256}`,
  );
  const floor = effectiveFloor(current);
  console.log(
    `  版本闸门：> ${floor.version}（${floor.side === "current" ? "--meta-in 基线" : "历史最高已发布版本"}）`,
  );
}
