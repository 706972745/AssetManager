/**
 * 插件中心面板（M3）产物元数据 `panel-am-meta.json` 的**唯一**生成口径。
 *
 * 为什么要有这个文件（参照 FontManager 2026-11-28 事故）：
 * `panel-*-meta.json` 一旦靠手工编辑，迟早与 zip 对不上 —— 客户端把
 * `sha256` / `size` 当硬门槛（对不上就不装）。所以这里只做三件事，且每件都
 * 做成**纯函数**（可被 `node --test` 直接 import，不需要起构建）：
 *
 *   1. `sha256` / `size` 一律由**写出的字节现算**，不接受外部传入 —— 签名里
 *      没有「传一个 sha 进来」的口子，签名的人没有机会写错一个数字；
 *   2. 版本号必须是 `X.Y.Z` 且**严格大于**有效下限 `max(--meta-in 基线,
 *      HIGHEST_PUBLISHED)`。等于也不行 —— 客户端的比较是「远端严格大于本机
 *      才装」（`workshop.rs` 的 `panel_is_newer`），用已发布过的版本号再发
 *      一次会让那批机器永远收不到更新；
 *   3. 产物里出现 GitHub 令牌前缀就拒绝（安全红线，见 {@link findToken}）。
 *
 * 与 FontManager 的差异（AM-0042 D-10）：
 * - `HIGHEST_PUBLISHED = "1.0.3"`：首个 AM 面板产物（version 1.0.0）于 2026-12-24 随
 *   `Manager-Workshop` release v1 发布；1.0.1（M4 上传）由 `b7b8a51`、1.0.2（AM-0050 下架）由
 *   `0b94850`、**1.0.3（AM-0051 体验对齐 FontManager）由 `e63dd16`** 经 `sync-panel-meta.yml`
 *   同步到 release v1（sha256 `8e968f2d…be5f`，119180 B）。发布后把常量抬到已发版本；
 *   下一版从 `1.0.4` 起（`1.0.3` 会被 not-increasing 拒）。
 * - `GITHUB_CLIENT_ID` 之类公开 client_id 不在黑名单里，绝不能加进来 ——
 *   那会让每次构建都假红。
 */
import { createHash } from "crypto";

/** 版本号只接受 `X.Y.Z`（面板版本不玩 prerelease：客户端按数字比大小） */
const VERSION_RE = /^\d+\.\d+\.\d+$/;

/**
 * 历史**已发布**的最高面板版本 —— 版本闸门的硬下限。
 *
 * ⚠️ **每发布一版把这里抬到刚发的版本**（AM 面板起手 `1.0.0`，现为 `1.0.3`）。
 * 忘了抬的后果不是「发错版本」，而是下一个版本号被旧基线挡住并当场报错
 * （`not-increasing`），不会静默发出死版本。
 */
export const HIGHEST_PUBLISHED = "1.0.3";

/**
 * GitHub 令牌的**特征前缀**（ghp_/gho_/ghu_/ghs_ = 各类 PAT/OAuth/App 令牌，
 * 细粒度 PAT 前缀 github_pat = 见下）。只认前缀不认完整形状：要拦的是「有人把令牌
 * 贴进了构建产物」，不是校验令牌格式。
 */
export const TOKEN_PREFIXES = Object.freeze(["ghp_", "github" + "_pat_", "gho_", "ghu_", "ghs_"]);

/** `X.Y.Z` → 可比较的三元组；格式不对返回 null（绝不抛，调用方要能给出人话） */
export function parseVersion(text) {
  const v = typeof text === "string" ? text.trim() : "";
  if (!VERSION_RE.test(v)) return null;
  const [major, minor, patch] = v.split(".").map((n) => Number.parseInt(n, 10));
  return { major, minor, patch };
}

/** a>b → 1 ｜ a<b → -1 ｜ 相等 → 0 ｜ 任一侧格式不对 → null */
export function compareVersions(a, b) {
  const left = parseVersion(a);
  const right = parseVersion(b);
  if (!left || !right) return null;
  for (const key of ["major", "minor", "patch"]) {
    if (left[key] > right[key]) return 1;
    if (left[key] < right[key]) return -1;
  }
  return 0;
}

/** 字节 → sha256 十六进制（与 `sha256sum panel-am.zip` 同一口径） */
export function sha256Hex(bytes) {
  return createHash("sha256").update(bytes).digest("hex");
}

/**
 * 有效下限 = `max(可解析的 current.version, HIGHEST_PUBLISHED)`。
 *
 * `current` 缺失（或无 `.version` / 版本号读不出来）时**只用**
 * `HIGHEST_PUBLISHED`，不 fail closed —— AM 第一次发布时上游还没有基线文件
 * （R1），用常量下限照样能保证「严格递增」。
 *
 * @returns {{version: string, side: "current"|"history"}} side 说明是哪一侧
 *   给出了下限（拒绝时一起报出来，用户才知道该改基线还是历史最高挡着）。
 */
export function effectiveFloor(current) {
  const curVersion =
    typeof current?.version === "string" ? current.version.trim() : "";
  if (parseVersion(curVersion)) {
    const vsHighest = compareVersions(curVersion, HIGHEST_PUBLISHED);
    if (vsHighest !== null && vsHighest >= 0) {
      return { version: curVersion, side: "current" };
    }
  }
  return { version: HIGHEST_PUBLISHED, side: "history" };
}

/**
 * 造一份 meta。**sha256 / size 只能从 `zipBytes` 现算**，函数签名里没有
 * 「传入 sha」的口子。
 *
 * @param {object} args
 * @param {string} args.version   要发布的版本号（`X.Y.Z`）
 * @param {Buffer|Uint8Array} args.zipBytes 已经写出的 zip 字节（调用方先
 *   writeFileSync 再传同一份 buffer）
 * @param {{version?: string}|null} [args.current] 线上现有 meta（registry 仓根
 *   那份 / release 资产）；缺失时只用 `HIGHEST_PUBLISHED` 当下限
 * @returns {{ok: true, meta: {version: string, sha256: string, size: number}}
 *          | {ok: false, reason: string, detail?: string}}
 *   reason: `version-format` 版本号不是 X.Y.Z
 *         ｜ `no-bytes`      没给字节（或给了空的）
 *         ｜ `not-increasing` 不大于有效下限
 */
export function buildMeta({ version, zipBytes, current = null } = {}) {
  const v = typeof version === "string" ? version.trim() : "";
  if (!VERSION_RE.test(v)) return { ok: false, reason: "version-format" };

  const size = zipBytes && typeof zipBytes.length === "number" ? zipBytes.length : 0;
  if (size <= 0) return { ok: false, reason: "no-bytes" };

  const floor = effectiveFloor(current);
  const order = compareVersions(v, floor.version);
  if (order === null || order <= 0) {
    const who =
      floor.side === "current" ? "拦截方：--meta-in 基线" : "拦截方：历史最高已发布版本";
    const baseVersion =
      typeof current?.version === "string" && current.version.trim()
        ? current.version.trim()
        : "（无基线）";
    return {
      ok: false,
      reason: "not-increasing",
      detail: `本次 ${v} 必须严格大于 ${floor.version}（${who}；基线 ${baseVersion}／历史最高 ${HIGHEST_PUBLISHED}）`,
    };
  }

  return { ok: true, meta: { version: v, sha256: sha256Hex(zipBytes), size } };
}

/**
 * 文本里是否出现令牌前缀。
 *
 * **绝不回显疑似令牌本身**（那是二次泄漏）：只回前缀与出现位置，够定位、
 * 不够复制。
 *
 * @returns {{prefix: string, at: number}|null}
 */
export function findToken(text) {
  if (typeof text !== "string" || text.length === 0) return null;
  for (const prefix of TOKEN_PREFIXES) {
    const at = text.indexOf(prefix);
    if (at >= 0) return { prefix, at };
  }
  return null;
}

/**
 * 扫一批产物（`{name, text}`），返回第一处命中。
 *
 * 只该喂**文本**产物（html/js/css）：字体、图片里出现 `ghp_` 这种字节序列
 * 纯属巧合，把二进制一起扫会变成随机假红。
 *
 * @returns {{name: string, prefix: string}|null}
 */
export function scanArtifacts(files) {
  if (!Array.isArray(files)) return null;
  for (const file of files) {
    const hit = findToken(file?.text);
    if (hit) return { name: String(file?.name ?? ""), prefix: hit.prefix };
  }
  return null;
}

/** 命令行/构建脚本用的人话（key 与 `buildMeta` 的 reason 一一对应） */
export const REASON_TEXT = Object.freeze({
  "version-format": "版本号必须是 X.Y.Z（三段数字）",
  "no-bytes": "没有拿到 zip 字节，无法现算 sha256",
  "not-increasing": "版本号必须严格大于有效下限（基线 与 历史最高已发布版本 取较大者）",
});
