/**
 * 插件中心面板的纯逻辑层（AM-0042 · M3）：清单解析、筛选、版本比较、大小/百分比。
 *
 * 这一文件**不碰 React、不碰 DOM、不碰 IPC、也不 import 主包任何模块** ——
 * 面板是独立产物（`workshop.html` + `assets/`），可以被单独更新；放进 `src/lib/`
 * 会让 vite 把它切成主包与面板的共享 chunk（design D-14 的理由）。
 *
 * 数据来源：Manager-Workshop 仓库的 `by-app/am.json`（按软件切片，客户端唯一请求）。
 * registry 是**社区数据**：解析端崩了等于整个插件中心白屏，所以这里是**宽容解析**
 * （缺字段给默认值、类型不对就丢弃该条、永不抛）。
 *
 * 单测：`app/tests/workshop-registry.test.ts`（T05 维护）。
 */

/** 社区件的逐文件清单（官方件是整包 zip，没有这个） */
export interface WorkshopFile {
  /** 相对插件目录的路径（registry CI 保证无越界；安装端还会再验一遍） */
  path: string;
  sha256: string;
  url: string;
  /** 字节；0 = 未知（未知就跳过大小复核，只认 sha256） */
  size: number;
}

/** 插件声明需要的运行环境（`null` = 不需要） */
export type WorkshopRuntime = "python" | "node" | null;

/** 清单里的一条插件卡片（官方 / 社区同构，社区件多 dir + files） */
export interface WorkshopEntry {
  id: string;
  name: string;
  /** 短介绍（卡片截断显示） */
  brief: string;
  /** 详细说明（详情弹层全文） */
  detail: string;
  author: string;
  official: boolean;
  version: string;
  runtime: WorkshopRuntime;
  minAppVersion: string | null;
  lang: string | null;
  /** 官方件：release zip 直链（公开资产，免登录）；社区件为 null */
  download: string | null;
  /** 包总大小（字节）；0 = 未知 */
  size: number;
  /** 社区件：registry 里的目录字段 */
  dir: string | null;
  /** 社区件：逐文件清单（sha256 校验后写入插件目录） */
  files: WorkshopFile[] | null;
  /** 权限清单（缺省按空清单处理） */
  permissions: string[];
}

export interface WorkshopIndex {
  /** registry 清单格式版本；老仓库可能没有 */
  version: string | null;
  /** CI 聚合时间（ISO 串）；老仓库可能没有 */
  generatedAt: string | null;
  /** 官方 + 社区合并后的卡片列表（官方在前） */
  entries: WorkshopEntry[];
}

/**
 * 插件 ID 规范：`AM-<字母数字>-<字母数字>`（与 Rust 侧 `plugins::validate_plugin_id`
 * 同口径，design D-14）。
 *
 * - 前缀 `AM` **必须大写**（它就是软件的编号）；
 * - 两段各自是任意长度的字母或数字（大小写随意），如 `AM-MD-EDITOR`、`AM-001-abc`；
 * - 整串不超过 {@link PLUGIN_ID_MAX}（Windows 上目录名有 255 的硬限）。
 *
 * 插件库是**跨软件共用**的（FM / AM 各占自己的前缀），所以别的软件的条目
 * （例如 `FM-XXX-YYY`）在解析阶段就直接丢掉、一条都不显示。
 */
export const PLUGIN_ID_RE: RegExp = /^AM-[A-Za-z0-9]+-[A-Za-z0-9]+$/;
export const PLUGIN_ID_MAX = 40;

/** 是否按 `minAppVersion` 拦（`true` = 启用）。AM 本轮官方件不写 `minAppVersion`，
 *  写了一点也不影响：`meetsMinAppVersion` 在 `min === null` 时恒为 true。 */
export const MEETS_MIN_APP: boolean = true;

/** 这个字符串是不是合规的插件 ID（`AM-XXX-XXX`） */
export function isPluginId(id: string): boolean {
  const s = id.trim();
  return s.length <= PLUGIN_ID_MAX && PLUGIN_ID_RE.test(s);
}

// ── 宽容解析 ────────────────────────────────────────────────────────────

function asString(v: unknown, fallback = ""): string {
  return typeof v === "string" ? v : fallback;
}

function asNumber(v: unknown): number {
  if (typeof v === "number" && Number.isFinite(v) && v >= 0) return v;
  if (typeof v === "string" && v.trim() !== "" && Number.isFinite(Number(v))) {
    return Math.max(0, Number(v));
  }
  return 0;
}

function asRuntime(v: unknown): WorkshopRuntime {
  return v === "python" || v === "node" ? v : null;
}

function asStringArray(v: unknown): string[] {
  return Array.isArray(v) ? v.filter((x): x is string => typeof x === "string") : [];
}

function asFiles(v: unknown): WorkshopFile[] | null {
  if (!Array.isArray(v)) return null;
  const files: WorkshopFile[] = [];
  for (const raw of v) {
    if (typeof raw !== "object" || raw === null) continue;
    const o = raw as Record<string, unknown>;
    const path = asString(o.path);
    const url = asString(o.url);
    // path/url 缺一个就没法装：丢文件比丢整条卡片温和，丢条目会让 id 断档
    if (!path || !url) continue;
    files.push({
      path,
      url,
      sha256: asString(o.sha256),
      size: asNumber(o.size),
    });
  }
  return files;
}

function parseEntry(raw: unknown, forceOfficial: boolean): WorkshopEntry | null {
  if (typeof raw !== "object" || raw === null) return null;
  const o = raw as Record<string, unknown>;
  const id = asString(o.id).trim();
  // id 是安装目录名与「已安装」判定的锚点，没有它这条卡片就是死数据
  if (!id) return null;
  // 只认 `AM-XXX-XXX`：老仓库 / 别的软件的条目在这里直接不显示
  if (!isPluginId(id)) return null;
  return {
    id,
    name: asString(o.name, id),
    brief: asString(o.brief),
    detail: asString(o.detail),
    author: asString(o.author).trim(),
    // 官方区条目无条件盖 official 章（官方区的存在本身就是语义）
    official: forceOfficial || o.official === true,
    version: asString(o.version),
    runtime: asRuntime(o.runtime),
    minAppVersion: typeof o.minAppVersion === "string" && o.minAppVersion ? o.minAppVersion : null,
    lang: typeof o.lang === "string" && o.lang ? o.lang : null,
    download: typeof o.download === "string" && o.download ? o.download : null,
    size: asNumber(o.size),
    dir: typeof o.dir === "string" && o.dir ? o.dir : null,
    files: asFiles(o.files),
    permissions: asStringArray(o.permissions),
  };
}

/**
 * 解析 registry 清单对象（入参是**已经 JSON.parse 过的对象**）。**永不抛错**：
 * 结构不对就返回空清单，让页面走到「没有匹配的插件」而不是白屏。
 */
export function parseWorkshopIndex(raw: unknown): WorkshopIndex {
  if (typeof raw !== "object" || raw === null) {
    return { version: null, generatedAt: null, entries: [] };
  }
  const o = raw as Record<string, unknown>;
  const official = Array.isArray(o.official)
    ? o.official.map((e) => parseEntry(e, true)).filter((e): e is WorkshopEntry => e !== null)
    : [];
  const community = Array.isArray(o.plugins)
    ? o.plugins.map((e) => parseEntry(e, false)).filter((e): e is WorkshopEntry => e !== null)
    : [];
  return {
    // registry 可能用数字当清单格式版本：宽容收下
    version: typeof o.version === "string" || typeof o.version === "number" ? String(o.version) : null,
    generatedAt: typeof o.generatedAt === "string" ? o.generatedAt : null,
    entries: [...official, ...community],
  };
}

/** 解析并抛错的变体（入参是**原始 JSON 字符串**）：面板拿到非法 JSON 时要给一句人话错误 */
export function parseWorkshopIndexStrict(text: string): WorkshopIndex {
  let raw: unknown;
  try {
    raw = JSON.parse(text);
  } catch {
    throw new Error("清单不是合法 JSON");
  }
  const parsed = parseWorkshopIndex(raw);
  if (parsed.entries.length === 0) {
    throw new Error("清单里没有任何插件条目");
  }
  return parsed;
}

// ── 筛选 ────────────────────────────────────────────────────────────────

export type WorkshopKindFilter = "all" | "official" | "community";
export type WorkshopStatusFilter = "all" | "installed" | "updatable";

/**
 * 面板筛选条件（`App.tsx` 的三个控件 + 已装集合直接映射过来）。
 *
 * - `kind`：来源（不限 / 官方 / 社区）；
 * - `status`：「已安装」（id 在已装集合里）/「有更新」（清单版本 > 本机版本）；
 * - `runtimeOnly`：只要 `runtime !== null` 的（「只看需要运行时的」）。
 */
export interface WorkshopFilters {
  query: string;
  kind: WorkshopKindFilter;
  status: WorkshopStatusFilter;
  runtimeOnly: boolean;
  /** 本机已安装插件的 id 集合（来自 `/api/plugins`） */
  installedIds: ReadonlySet<string>;
  /** 本机已装版本（`id → version`）；`status === "updatable"` 判「有更新」用它。
   *  没给 = 拿不到本机版本 → 「有更新」一律不命中（不猜）。 */
  installedVersions?: ReadonlyMap<string, string>;
}

/** 搜索框命中：名称 / 简介 / 作者（大小写不敏感的子串匹配） */
export function matchesWorkshopQuery(e: WorkshopEntry, query: string): boolean {
  const q = query.trim().toLowerCase();
  if (!q) return true;
  return (
    e.name.toLowerCase().includes(q) ||
    e.brief.toLowerCase().includes(q) ||
    e.author.toLowerCase().includes(q)
  );
}

/** 按一组条件筛条目（顺序不变 —— registry 里官方在前，别在这里重排） */
export function applyWorkshopFilters(entries: WorkshopEntry[], f: WorkshopFilters): WorkshopEntry[] {
  return entries.filter((e) => {
    if (!matchesWorkshopQuery(e, f.query)) return false;
    if (f.kind === "official" && !e.official) return false;
    if (f.kind === "community" && e.official) return false;
    if (f.runtimeOnly && e.runtime === null) return false;
    if (f.status === "installed" && !f.installedIds.has(e.id)) return false;
    if (f.status === "updatable" && !hasUpdate(e.version, f.installedVersions?.get(e.id))) return false;
    return true;
  });
}

// ── 展示辅助 ────────────────────────────────────────────────────────────

/**
 * 人类可读大小。`0` / 负数 / 非有限视为「未知」返回 `null` ——
 * registry 没写大小的时候前端无从区分，统一按未知处理、卡片上不显示。
 */
export function humanBytes(n: number): string | null {
  if (!Number.isFinite(n) || n <= 0) return null;
  if (n < 1024) return `${n} B`;
  const units = ["KB", "MB", "GB"];
  let value = n;
  let unit = -1;
  do {
    value /= 1024;
    unit += 1;
  } while (value >= 1024 && unit < units.length - 1);
  return `${value >= 100 ? Math.round(value) : value.toFixed(1)} ${units[unit]}`;
}

/** 作者徽标文案：官方条目由界面显示「官方」徽标（i18n），这里只管社区作者 */
export function workshopAuthorLabel(e: WorkshopEntry): string {
  if (e.official) return "";
  // 匿名上传：作者显示 anonymous（键 `authorAnonymous`）
  return e.author || "anonymous";
}

/** 目录名安全检查（与 Rust 侧 `safe_dir_name` 同口径）：
 *  只允许 ASCII 字母数字与 `-` `_` `.`，长度 ≤ 120，且不能以 `.` 开头。 */
export function isSafeDirName(dir: string): boolean {
  if (dir.length === 0 || dir.length > 120) return false;
  if (!/^[A-Za-z0-9._-]+$/.test(dir)) return false;
  return !dir.startsWith(".");
}

/**
 * registry 的 `dir` 字段 → 本机插件目录名（与 Rust 侧 `dir_name_of` 同口径同语义）。
 *
 * 非法就返回 `null`，**绝不静默纠正**：
 * - `dir` 缺省 → 按 `<id>__<author>` 兜底（Rust 侧还会再校验一次；AM 的落盘目录其实
 *   是 `<data>/plugins/<id>`，`dir` 字段只校验不采用 —— design D-11 / 差异 A5）；
 * - 含 `\` 或 `:` → null（Windows 分隔符 / 盘符 / NTFS 数据流）；
 * - 任一段含 `..` 或为 `.` → null（路径穿越）；
 * - 末段为空或不过 {@link isSafeDirName} → null。
 */
export function communityDirFor(e: {
  id: string;
  author?: string;
  dir?: string | null;
}): string | null {
  const raw = (e.dir ?? "").trim();
  if (raw.length === 0) {
    const fallback = `${e.id}__${e.author || "anonymous"}`;
    return isSafeDirName(fallback) ? fallback : null;
  }
  if (raw.includes("\\") || raw.includes(":")) return null;
  for (const seg of raw.split("/")) {
    if (seg.includes("..") || seg === ".") return null;
  }
  // 取最后一段（不过滤空段）：`plugins/` 的末段是空 → 走 null，不回落
  const last = (raw.split("/").pop() ?? "").trim();
  if (last.length === 0 || !isSafeDirName(last)) return null;
  return last;
}

/**
 * 语义化版本比较（只比较点分数字段；缺失段按 0）。
 * 返回负数 = a < b，0 = 相等，正数 = a > b。
 */
export function compareVersions(a: string, b: string): number {
  const pa = a.split(/[.\-+]/).map((s) => parseInt(s, 10));
  const pb = b.split(/[.\-+]/).map((s) => parseInt(s, 10));
  const len = Math.max(pa.length, pb.length);
  for (let i = 0; i < len; i += 1) {
    // 短的一边越界拿到 undefined：按「缺段 = 0」处理，否则 2.1 vs 2.1.0 会算出 NaN
    const va = Number.isFinite(pa[i]) ? pa[i] : 0;
    const vb = Number.isFinite(pb[i]) ? pb[i] : 0;
    if (va !== vb) return va - vb;
  }
  return 0;
}

/** 本机版本是否满足插件要求的最低版本（缺 minAppVersion = 不设限） */
export function meetsMinAppVersion(current: string, min: string | null): boolean {
  if (!min) return true;
  return compareVersions(current, min) >= 0;
}

/**
 * 清单里的版本是否**比本机装的更新** —— 「更新」按钮的唯一判据。
 *
 * 三种情况都返回 false（都不该出现「更新」按钮）：
 * - 本机没装（那是「安装」）；
 * - 清单没写版本（判不了，不能猜）；
 * - 两边一样或本机更新（开发中的本地版本不该被降级）。
 * 版本串带 `v` 前缀要能认（社区件的 plugin.json 有人这么写）。
 */
export function hasUpdate(
  remoteVersion: string | null | undefined,
  installedVersion: string | null | undefined,
): boolean {
  const norm = (s: string | null | undefined): string =>
    String(s ?? "").trim().replace(/^[vV]/, "");
  const remote = norm(remoteVersion);
  const local = norm(installedVersion);
  if (!remote || !local) return false;
  return compareVersions(remote, local) > 0;
}

/**
 * 百分比（0–100 的整数，夹逼）。`total <= 0` 或非有限 = **总量未知** → 返回 0，
 * 调用方据此显示「正在下载…」而**不编一个百分比**（AC-42-22 的「夹 0–100」）。
 */
export function percentOf(received: number, total: number): number {
  if (!Number.isFinite(total) || total <= 0) return 0;
  if (!Number.isFinite(received) || received <= 0) return 0;
  const pct = Math.round((received / total) * 100);
  return Math.min(100, Math.max(0, pct));
}
