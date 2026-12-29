/**
 * 插件上传（AM-0048 · M4，照 FontManager 插件中心 upload.ts 同口径移植）：校验 + GitHub 建 PR。
 *
 * 两条线分开：
 * - `validatePlugin()` **纯函数**：规则照抄 registry 的 `.github/scripts/validate_plugins.py`（AM 权限表 19 项 / 菜单 on asset|plugin）
 *   （id 正则 / 后缀白名单 / 体积 / 权限白名单 / entry 在 files 里 / 路径安全）。
 *   在本地先拦一遍，别让用户等 CI 红灯才知道少填了字段。
 * - `uploadPlugins()`：fork → blob → tree → commit → ref → PR。全走 api.github.com，
 *   面板是 webview，GitHub API 带 `Access-Control-Allow-Origin: *`，可以直接 fetch。
 *
 * 这里**不写 plugin.json 的 sha256**：清单要登记自己，写哈希就自指了。
 * registry 的聚合脚本（aggregate_index.py）会在合并后统一算，客户端只给 `path`。
 */

import { isPluginId, PLUGIN_ID_MAX } from "./registry.ts";

const OWNER = "706972745";
const REPO = "Manager-Workshop";
const UPSTREAM_API = `/repos/${OWNER}/${REPO}`;

/**
 * 与 registry 的 `validate_plugins.py` 同口径（改这里 = 改上传规则）。
 *
 * 2026-11-26 起统一成 `FM-XXX-XXX`：前缀大写 FM，后接两段字母数字（大小写随意）。
 * 定义在 `src/lib/workshop.ts` 的 `isPluginId()` —— 上传校验与清单过滤共用一条口径，
 * 不允许再各写一份正则。
 */
const SEMVER_RE = /^\d+\.\d+\.\d+(?:[-+][0-9A-Za-z.-]+)?$/;
const MAX_FILE_BYTES = 10 * 1024 * 1024;
const MAX_PLUGIN_BYTES = 20 * 1024 * 1024;
const MAX_BRIEF = 200;
const MAX_DETAIL = 1000;
/**
 * 插件名称上限（显示名，不是 id）。
 *
 * 卡片上名字太长会换行/省略，列表立刻变得参差不齐，所以在上传前就卡住：
 * **超过不允许提交**（而不是等到 CI 或合并后再退回来）。上限 2026-11-26 由 15 放宽到 25 ——
 * 15 位对「Adobe 套字器（批量）」这类中文名太紧，用户只能起半截名字。
 * 按「字符」数，不按 UTF-16 长度 —— 中文/emoji 一个字就是一个字。
 */
export const MAX_NAME = 25;

/**
 * 主程序 `api.rs` 的 `PERMS` —— 名单外的名字运行时会被静默丢弃（插件报 403 还找不到原因）。
 *
 * **这份清单必须与 `src-tauri/src/api.rs` 的 `PERMS` 一字不差、顺序也一并对齐**：
 * `tests/workshopPermsSync.test.ts` 会去解析 api.rs 原文直接比对，漂了就红。
 * 2026-12-01 之前它就是漂的：2.5 起 api.rs 加了字体库 / 回收站 / 在线库 / 设置 / 插件 /
 * 运行时 / 更新 / open:external 共 15 项，面板只认旧的 10 项，于是「明明能用的权限」
 * 在上传页被判成「权限名不认识」，插件传不上去。
 */
export const PERMS = [
  // ── AssetManager 插件权限定稿（19 项；与 `src-tauri/src/perms.rs` 一致）──
  "read:assets",
  "write:curation",
  "read:shelves",
  "write:shelves",
  "read:library",
  "write:library",
  "read:trash",
  "write:trash",
  "export",
  "import",
  "read:settings",
  "write:settings",
  "read:plugins",
  "write:plugins",
  "read:runtimes",
  "write:runtimes",
  "read:update",
  "write:update",
  "open:external",
] as const;

/**
 * 主程序 `api.rs` 的 `DANGEROUS_PERMS` —— 勾了这些权限，**装好之后还要用户在
 * 设置 → 本地 API →「允许谁做重大操作」里按插件单独勾选**，否则插件调用会拿到 403。
 *
 * 上传页必须把这件事写在明面上：用户装了插件发现「明明声明了 write:plugins 却 403」，
 * 会以为是插件坏了（2026-12-01 的真实报障就是这么来的）。同样由同步测试钉住。
 */
export const DANGEROUS_PERMS = [
  // 与 `src-tauri/src/api.rs::DANGEROUS_PERMS` 一致（AM 只把「启停插件」「改设置」列为危险操作）
  "write:plugins",
  "write:settings",
] as const;

/**
 * registry **拒绝**的随包文件后缀（2026-11-30 起由白名单改成拒绝名单）。
 *
 * 为什么反过来：主程序插件系统对插件目录里的文件类型没有任何限制 —— 只读 `plugin.json`，
 * 入口由清单决定（`interpreter_kind`：py→python、js/mjs/cjs→node、其余→exe），别的文件
 * 想放什么放什么。白名单却一路追着用户跑：Python 插件带 `.pyd`、带本地数据的带 `.db`、
 * 跑过一次就多出 `.pyc` —— 一样样都被挡在「类型不在白名单里」，**本机能跑的插件传不进来**。
 * `.exe` 早在 2026-11-25 就允许了，再拿「怕带可执行文件」拦数据文件只剩误伤。
 *
 * 现在任意后缀（含无后缀）都能传，只拒这六类：插件目录里没有正当用途，且双击即执行/改系统。
 * 兜底是「files 逐条登记」+ 维护者合并前的人工审核，不是后缀。
 * 口径与 registry 的 `validate_plugins.py` 的 `DENIED_EXT` 必须逐字一致。
 */
export const DENIED_EXTS: readonly string[] = [".lnk", ".pif", ".scr", ".com", ".msi", ".reg"];
const DENIED_EXT = new Set(DENIED_EXTS);
/** 入口后缀：.py 走 Python、.js/.mjs/.cjs 走 Node、.exe 是原生插件（与 Rust `interpreter_kind` 同口径） */
const ENTRY_EXT = new Set([".py", ".js", ".mjs", ".cjs", ".exe"]);

/** 一个待上传的文件（path 相对插件根，不含顶层目录名） */
export interface PickedFile {
  path: string;
  size: number;
  bytes: Uint8Array;
}

export interface PluginForm {
  id: string;
  name: string;
  entry: string;
  version: string;
  apiLevel: number;
  permissions: string[];
  brief: string;
  detail: string;
  runtime: "python" | "node" | null;
  lang: string;
  minAppVersion: string;
}

export interface Issue {
  level: "error" | "warn";
  /** i18n 键；`vars` 里的内容原样替换 */
  key: string;
  vars?: Record<string, string | number>;
}

function extOf(path: string): string {
  const i = path.lastIndexOf(".");
  return i <= 0 ? "" : path.slice(i).toLowerCase();
}

/** 与 Rust `safe_rel_path` / validate 的同一条：相对、无越界、无盘符、无反斜杠 */
export function safeRelPath(rel: string): boolean {
  if (!rel || rel.startsWith("/") || rel.startsWith("\\")) return false;
  if (rel.includes("\\") || rel.includes(":")) return false;
  return rel.split("/").every((p) => p !== "" && p !== "." && p !== "..");
}

/**
 * registry 的 `dir` → 目录名（最后一段）。
 *
 * `index.json` 里的 `dir` 是**仓库相对路径**（`plugins/<id>__<作者>`），而下架拼的是
 * 「仓库根下的 blob 路径」与分支名 —— 只该用最后一段。直接把整条路径塞进
 * `plugins/${dir}/` 会拼成 `plugins/plugins/…`，一条 blob 都匹配不上。
 * 口径与 Rust 的 `dir_name_of` / 前端的 `communityDirFor` 保持一致。
 */
export function dirNameOf(dir: string): string | null {
  const raw = dir.trim();
  if (!raw || raw.includes("\\") || raw.includes(":")) return null;
  for (const seg of raw.split("/")) {
    if (seg === "." || seg.includes("..")) return null;
  }
  // 取最后一段（不过滤空段）：`plugins/` 的末段是空 → null，不回落
  const last = (raw.split("/").pop() ?? "").trim();
  if (!last || last.startsWith(".")) return null;
  return /^[A-Za-z0-9._-]+$/.test(last) ? last : null;
}

/** 从 `<input webkitdirectory>` 的 FileList 拆出相对路径 */
/**
 * 主程序读回来的文件（base64）→ 待上传文件。
 *
 * 超过上限的文件 Rust 侧故意不给内容（`content` 是空串），这里照原样保留 `bytes` 为空 ——
 * 本地校验会按 `size` 报「文件太大」，用户不会走到上传那步。
 */
export function pickedFromApp(raw: { path: string; size: number; content: string }[]): PickedFile[] {
  return raw.map((f) => ({ path: f.path, size: f.size, bytes: fromBase64(f.content) }));
}

function fromBase64(b64: string): Uint8Array {
  if (!b64) return new Uint8Array(0);
  const bin = atob(b64);
  const out = new Uint8Array(bin.length);
  for (let i = 0; i < bin.length; i++) out[i] = bin.charCodeAt(i);
  return out;
}

/** 目录里已有的 plugin.json（有就用来预填表单） */
export function readManifest(files: PickedFile[]): Partial<PluginForm> | null {
  const mf = files.find((f) => f.path === "plugin.json");
  if (!mf) return null;
  try {
    const text = new TextDecoder("utf-8").decode(mf.bytes);
    const raw = JSON.parse(text) as Record<string, unknown>;
    const out: Partial<PluginForm> = {};
    if (typeof raw.id === "string") out.id = raw.id;
    if (typeof raw.name === "string") out.name = raw.name;
    if (typeof raw.entry === "string") out.entry = raw.entry;
    if (typeof raw.version === "string") out.version = raw.version;
    if (typeof raw.apiLevel === "number") out.apiLevel = raw.apiLevel;
    if (Array.isArray(raw.permissions)) {
      out.permissions = raw.permissions.filter((p): p is string => typeof p === "string");
    }
    if (typeof raw.brief === "string") out.brief = raw.brief;
    if (typeof raw.detail === "string") out.detail = raw.detail;
    // 运行时清单里常见的 `summary` / `description` 拿来兜底市场字段：
    // 插件作者写运行时清单时不一定会再抄一份 brief/detail，拖进来直接能传，
    // 不用先对着「简介不能为空」手打一遍（截断按市场字段的上限来）。
    if (!out.brief) {
      const s = typeof raw.summary === "string" ? raw.summary
        : typeof raw.description === "string" ? raw.description : "";
      if (s.trim()) out.brief = s.trim().slice(0, MAX_BRIEF);
    }
    if (!out.detail && typeof raw.description === "string" && raw.description.trim()) {
      out.detail = raw.description.trim().slice(0, MAX_DETAIL);
    }
    // runtime 是 `"python" | "node" | null`：unknown 必须逐值收窄，不能直接赋值
    if (raw.runtime === "python" || raw.runtime === "node") out.runtime = raw.runtime;
    else if (raw.runtime === null || raw.runtime === undefined) {
      // AM 的 plugin.json 写的是 `interpreter`（python / node / 空）—— 映射到市场清单的 runtime
      out.runtime =
        raw.interpreter === "python" || raw.interpreter === "node" ? raw.interpreter : null;
    }
    if (typeof raw.lang === "string") out.lang = raw.lang;
    if (typeof raw.minAppVersion === "string") out.minAppVersion = raw.minAppVersion;
    return out;
  } catch {
    return null;
  }
}

/** 本地校验：返回所有问题（错误必须清零才允许上传） */
export function validatePlugin(form: PluginForm, files: PickedFile[]): Issue[] {
  const issues: Issue[] = [];
  const err = (key: string, vars?: Record<string, string | number>) =>
    issues.push({ level: "error", key, vars });
  const warn = (key: string, vars?: Record<string, string | number>) =>
    issues.push({ level: "warn", key, vars });

  if (!isPluginId(form.id)) err("uploadErrId", { max: PLUGIN_ID_MAX });
  // 名称：非空 + 不超过 MAX_NAME（按字符数，中文/emoji 一个字算一个）
  const nameLen = [...form.name.trim()].length;
  if (!nameLen) err("uploadErrName");
  else if (nameLen > MAX_NAME) err("uploadErrNameLong", { max: MAX_NAME });
  if (!SEMVER_RE.test(form.version.trim())) err("uploadErrVersion");
  if (!form.brief.trim() || form.brief.length > MAX_BRIEF) err("uploadErrBrief", { max: MAX_BRIEF });
  if (form.detail.length > MAX_DETAIL) err("uploadErrDetail", { max: MAX_DETAIL });
  if (!Number.isInteger(form.apiLevel) || form.apiLevel < 1) err("uploadErrApiLevel");
  else if (form.apiLevel > 1) warn("uploadErrApiLevelHigh", { level: form.apiLevel });

  if (files.length === 0) err("uploadErrNoFiles");

  const bad = form.permissions.filter((p) => !(PERMS as readonly string[]).includes(p));
  if (bad.length) err("uploadErrPerms", { names: bad.join(", ") });
  if (new Set(form.permissions).size !== form.permissions.length) warn("uploadErrPermsDup");

  const paths = new Set(files.map((f) => f.path));
  if (!safeRelPath(form.entry)) err("uploadErrEntryPath");
  else {
    if (!paths.has(form.entry)) err("uploadErrEntryMissing", { entry: form.entry });
    if (!ENTRY_EXT.has(extOf(form.entry))) err("uploadErrEntryExt", { entry: form.entry });
  }

  let total = 0;
  for (const f of files) {
    if (!safeRelPath(f.path)) err("uploadErrPathUnsafe", { path: f.path });
    const ext = extOf(f.path);
    if (DENIED_EXT.has(ext)) err("uploadErrExt", { path: f.path, ext });
    if (f.size > MAX_FILE_BYTES) err("uploadErrFileSize", { path: f.path, max: 10 });
    total += f.size;
  }
  if (total > MAX_PLUGIN_BYTES) err("uploadErrTotalSize", { mb: String(Math.round(total / 1048576)) });

  return issues;
}

// ───────────────────────── GitHub ─────────────────────────

export class GhError extends Error {
  readonly status: number;
  readonly apiMessage: string;

  constructor(status: number, apiMessage: string) {
    super(apiMessage || `HTTP ${status}`);
    this.name = "GhError";
    this.status = status;
    this.apiMessage = apiMessage;
  }
}

async function gh<T>(token: string, path: string, init?: RequestInit): Promise<T> {
  const res = await fetch(`https://api.github.com${path}`, {
    ...init,
    headers: {
      Authorization: `Bearer ${token}`,
      Accept: "application/vnd.github+json",
      "X-GitHub-Api-Version": "2022-11-28",
      ...(init?.body ? { "Content-Type": "application/json" } : {}),
    },
  });
  const text = await res.text();
  let data: unknown = null;
  try {
    data = text ? JSON.parse(text) : null;
  } catch {
    // 非 JSON（代理拦了 / 网关页）
  }
  if (!res.ok) {
    const msg = (data as { message?: string } | null)?.message ?? text.slice(0, 160);
    throw new GhError(res.status, msg);
  }
  return data as T;
}

/** 404 当「没有」而不是错误（查 fork 用） */
async function ghOrNull<T>(token: string, path: string): Promise<T | null> {
  try {
    return await gh<T>(token, path);
  } catch (e) {
    if (e instanceof GhError && e.status === 404) return null;
    throw e;
  }
}

/**
 * 「这句话得由界面翻译」的错误。
 *
 * 上传流程里有些失败是软件自己造的（还没选插件、fork 没就绪），
 * 直接 `throw new Error("中文句子")` 的话，界面在英文/日文环境下
 * 会冒出一句中文 —— 用户看到的每一句都必须是**当时选的语言**。
 * 带 key 抛出去，由对话框用 `t(key)` 落地。
 */
export class UploadMessage extends Error {
  /** i18n 键；由对话框用 `t(key)` 翻成当时的界面语言 */
  readonly key: string;

  // 不写「构造函数参数属性」（`constructor(readonly key: string)`）：那是唯一一种
  // Node 的类型剥离跑不了的 TS 语法，写了这个模块就没法在 `node --test` 里直接 import。
  constructor(key: string) {
    super(key);
    this.name = "UploadMessage";
    this.key = key;
  }
}

/**
 * 上传闸门：同一时刻只允许**一次**上传在飞。
 *
 * 为什么不能只靠按钮的 `disabled`（那是 state，`phase !== null` 要等下一帧才生效）：
 * 同一帧里「用户从浏览器同步回来点了上传」与「fork 对齐后的自动续跑」都可能走到
 * `uploadPlugins`，于是**两个内容相同的 PR 同时被开出来** —— 合掉一个，另一个立刻
 * `mergeable_state: dirty`，正是缺陷 1 的复形（QA 2026-11-28 用并发实测复现：
 * `POST /pulls` 两次、`POST /git/refs` 两次）。
 *
 * 所以门必须由**同步**的布尔量关，而不是渲染状态。放进 `finally` 里开，
 * 抛异常也要开（否则一次失败就让上传永远被自己挡住）。
 */
export interface UploadGate {
  /** 抢门：`false` = 已经有一次在上传，本次应当直接放弃 */
  enter(): boolean;
  /** 放门：必须在 `finally` 里调用 */
  leave(): void;
}

export function createUploadGate(): UploadGate {
  let busy = false;
  return {
    enter: () => {
      if (busy) return false;
      busy = true;
      return true;
    },
    leave: () => {
      busy = false;
    },
  };
}

/**
 * 「你的 fork 落后，而本软件没有权限替你同步」。
 *
 * 这是**可恢复**的失败，不是故障：用户自己的浏览器里 GitHub 有原生的 Sync fork，
 * 走的是他的登录态，与我们令牌的能力无关。所以这里不假装成功（1.4.6 两次失败的
 * 共同点就是「同步失败 → 回落到旧树继续造 PR」），而是把这一步交回浏览器：
 * 界面拿 `syncUrl` 开一个按钮，并盯 fork 的 head 自动续跑上传。
 *
 * `message` 里只放 i18n 键：面板有九套语言，中文句子不能硬编码在异常里。
 */
export class ForkBehindError extends Error {
  /** 落后（fork 是上游的真子集）还是分叉（fork 上还有上游没有的提交） */
  readonly reason: "behind" | "diverged";
  /** 同步尝试**之后** fork main 的 sha：界面用它判断「用户点完 Sync fork 了没有」 */
  readonly forkSha: string;
  readonly upstreamSha: string;
  /** 用户 fork 的网页地址（那页有 GitHub 自己的 Sync fork / Discard commits） */
  readonly syncUrl: string;

  constructor(info: {
    reason: "behind" | "diverged";
    forkSha: string;
    upstreamSha: string;
    syncUrl: string;
  }) {
    super("uploadForkBehind");
    this.name = "ForkBehindError";
    this.reason = info.reason;
    this.forkSha = info.forkSha;
    this.upstreamSha = info.upstreamSha;
    this.syncUrl = info.syncUrl;
  }
}

/**
 * 「PR 已经开出来了，但 GitHub 判它和上游有冲突」。
 *
 * 与 `ForkBehindError` 的区别：那个是**没开 PR**（本次不上传），这个是**PR 已在**、
 * 只是合不了。PR 故意不自动关闭 —— 关掉就把证据和讨论一起丢了；界面的出口是
 * 「再传一次」（新 commit 会以最新 main 为基重建 tree）或「打开这个 PR」。
 */
export class UploadConflictError extends Error {
  readonly prUrl: string;
  readonly prNumber: number;
  readonly branch: string;

  constructor(prUrl: string, prNumber: number, branch: string) {
    super("uploadConflict");
    this.name = "UploadConflictError";
    this.prUrl = prUrl;
    this.prNumber = prNumber;
    this.branch = branch;
  }
}

export interface WhoAmI {
  login: string;
}

function toBase64(bytes: Uint8Array): string {
  let bin = "";
  const CHUNK = 0x8000;
  for (let i = 0; i < bytes.length; i += CHUNK) {
    bin += String.fromCharCode(...bytes.subarray(i, i + CHUNK));
  }
  return btoa(bin);
}

function sleep(ms: number): Promise<void> {
  return new Promise((r) => setTimeout(r, ms));
}

export type UploadPhase = "fork" | "upload" | "commit" | "pr";

export interface UploadResult {
  prUrl: string;
  prNumber: number;
  branch: string;
}

/** 一次上传里的一个插件 */
export interface UploadItem {
  /** 清单里署的名字：一般就是 login；匿名上传时是 `anonymous-xxxx` */
  author: string;
  form: PluginForm;
  files: PickedFile[];
}

export interface UploadArgs {
  token: string;
  login: string;
  /** 1 个或多个插件：**同一个 PR、同一个 commit**（用户要求可批量上传） */
  items: UploadItem[];
  onPhase: (phase: UploadPhase, done?: number, total?: number) => void;
}

/**
 * fork 与上游「对齐」的结果 —— **结构化返回，不再永远给一个能用的 base**。
 *
 * 为什么要这个类型：以前这里保证"总能拿到一个 base"，最坏情况是回落到 fork 的旧树，
 * 于是**注定冲突的 PR 照样被开出来**，用户看到的是"PR 开了、然后永远等"。
 * 现在同步不成就没有 base，调用方必须把它翻译成用户能执行的一步。
 */
export type ForkSync =
  | { ok: true; sha: string; tree: string; how: "current" | "merge-upstream" | "force" }
  | { ok: false; reason: "behind" | "diverged"; forkSha: string; upstreamSha: string; syncUrl: string };

/**
 * 同步 fork 时 GitHub 会明确拒绝的四种状态。
 *
 * 403/404 = 令牌没有写 fork 的权限（404 是 GitHub 对 OAuth App 改 workflow 文件的标准回法）；
 * 409 = fork 有独有提交（分叉）；422 = 缺 `workflow` scope 时上游与 fork 的
 * `.github/workflows` 有差异。**这四种都是"我们做不了"，不是"重试能好"** ——
 * 所以统一升级成 `{ok:false}` 交回界面，而不是吞掉继续。
 */
const FORK_SYNC_BLOCKED: readonly number[] = [403, 404, 409, 422];

/** fork 不存在就建（首次上传时 GitHub 是异步创建的，建完要等它真的出现） */
async function ensureFork(token: string, login: string): Promise<void> {
  let mine = await ghOrNull<{ name: string }>(token, `/repos/${login}/${REPO}`);
  if (mine) return;
  await gh(token, `${UPSTREAM_API}/forks`, { method: "POST", body: "{}" });
  for (let i = 0; i < 20; i++) {
    await sleep(1500);
    mine = await ghOrNull<{ name: string }>(token, `/repos/${login}/${REPO}`);
    if (mine) return;
  }
  throw new UploadMessage("uploadErrFork");
}

/**
 * 让 fork 的 main 对齐上游：三级台阶，每级都**复读确认**才敢说成功。
 *
 * 为什么非对齐不可：上传分支的 base 是 fork 的 main，PR 是三方合并、以 merge-base 为基准。
 * fork 一落后，上游改过的 `plugin.json` 与我们每次都重写的那份（`uploadedAt` 必然不同）
 * 就 both-modified → `mergeable_state: "dirty"`，PR 永远合不了。
 *
 * 顺序（每级都可能被 GitHub 的政策拒掉，所以不能"发一个请求就当成了"）：
 * ① 读 fork ref，已等于上游 → `current`（常态，一个请求就收工）
 * ② `merge-upstream`（官方同步）→ 复读，等于上游 → `merge-upstream`
 * ③ `PATCH ref {force:true}` → 成功 → `force`
 * ④ 全失败 → `{ok:false}`，带上 fork/上游两个 sha 与 syncUrl 回去
 *
 * **不允许**在第 ④ 步之后自己编一个 base：那正是 1.4.6 反复踩的坑 —— 同步失败后
 * 回落旧树继续造 commit，注释里自己都承认"这个 PR 大概是冲突的"，却照样开出来。
 * fork 只是用户账号下的镜像、用户从不在上面开发，
 * 所以 force 在这里语义是安全的 —— 前提是 GitHub 肯让我们动，它经常不肯。
 */
async function syncFork(
  token: string,
  login: string,
  upSha: string,
  upTree: string,
): Promise<ForkSync> {
  const forkApi = `/repos/${login}/${REPO}`;
  const syncUrl = `https://github.com/${login}/${REPO}`;
  const readRef = () =>
    ghOrNull<{ object: { sha: string } }>(token, `${forkApi}/git/ref/heads/main`);

  // ① 已对齐；或 fork 里还没有 main（首次上传）→ 按上游 sha 建一条，天然对齐
  let ref = await readRef();
  if (!ref) {
    await gh(token, `${forkApi}/git/refs`, {
      method: "POST",
      body: JSON.stringify({ ref: "refs/heads/main", sha: upSha }),
    });
    return { ok: true, sha: upSha, tree: upTree, how: "current" };
  }
  if (ref.object.sha === upSha) return { ok: true, sha: upSha, tree: upTree, how: "current" };

  // ② 官方同步。409 = fork 有自己的提交（分叉）；其余三种是权限/政策。
  //    这个状态只影响 `reason` 的措辞 —— 三条出路的按钮是同一个。
  let diverged = false;
  try {
    await gh(token, `${forkApi}/merge-upstream`, {
      method: "POST",
      body: JSON.stringify({ branch: "main" }),
    });
  } catch (e) {
    if (!(e instanceof GhError && FORK_SYNC_BLOCKED.includes(e.status))) throw e;
    diverged = e.status === 409;
  }
  ref = await readRef();
  if (ref && ref.object.sha === upSha) {
    return { ok: true, sha: upSha, tree: upTree, how: "merge-upstream" };
  }

  // ③ 强制对齐：fork 上的"独有提交"都是旧版面板留下的残渣，丢掉它们正是消除冲突的前提
  try {
    await gh(token, `${forkApi}/git/refs/heads/main`, {
      method: "PATCH",
      body: JSON.stringify({ sha: upSha, force: true }),
    });
    return { ok: true, sha: upSha, tree: upTree, how: "force" };
  } catch (e) {
    if (!(e instanceof GhError && FORK_SYNC_BLOCKED.includes(e.status))) throw e;
  }

  // ④ 同步不了：把决定权交回用户（浏览器走他自己的登录态，与我们的令牌能力无关）
  return {
    ok: false,
    reason: diverged ? "diverged" : "behind",
    forkSha: ref?.object.sha ?? "",
    upstreamSha: upSha,
    syncUrl,
  };
}

/**
 * fork main 当前的 sha（没有 fork / 没有 main → null）。
 *
 * 上传弹窗靠它判断"用户在浏览器里点完 Sync fork 了没有"：一旦等于 upstreamSha 就
 * 自动重跑上传，用户不需要回来再点一次"上传"。
 */
export async function forkHeadSha(token: string, login: string): Promise<string | null> {
  const ref = await ghOrNull<{ object: { sha: string } }>(
    token,
    `/repos/${login}/${REPO}/git/ref/heads/main`,
  );
  return ref?.object.sha ?? null;
}

/**
 * 「fork 准备好了吗」的**唯一**入口：建 fork（不存在时）+ 对齐上游（见 `syncFork`）。
 *
 * 为什么还要留这一层：上传路径只该有一个答案源。1.4.6 的两次事故都是从"这里没同步成，
 * 那就在别处再兜一层"长出来的 —— 所以组合关系写死在一处，调用方拿到 `ok:false`
 * 只能停手，没有第二个分支可以绕。
 */
async function forkBase(
  token: string,
  login: string,
  upSha: string,
  upTree: string,
): Promise<ForkSync> {
  await ensureFork(token, login);
  return syncFork(token, login, upSha, upTree);
}

/**
 * 走一遍完整上传：fork → 对齐 main → 逐文件 blob → tree → commit → ref → PR。
 *
 * 多个插件共用**一次**提交：tree 的 entries 按 `plugins/<id>__<author>/...` 铺开，
 * 一个 PR 里带上全部目录。为什么不一个插件一个 PR：GitHub 上连着开 5 个 PR
 * 你要点 5 次合并，而它们本来是同一批东西。
 *
 * 为什么用 Git Data API 而不是 GitHub 网页那套：面板里没有 git 命令行，
 * 一次提交多个文件只能自己拼 tree。
 */
export async function uploadPlugins(args: UploadArgs): Promise<UploadResult> {
  const { token, login, items, onPhase } = args;
  if (items.length === 0) throw new UploadMessage("uploadErrEmpty");
  const first = items[0];
  // 分支名用第一个插件 + 时间戳；批量时也只建一条分支
  const branch = `upload/${first.form.id}-${Date.now()}`;
  const dirs = items.map((it) => `${it.form.id}__${it.author.trim() || login}`);

  // ① 上游 main 的提交与树（我们的新 tree 以它为 base，只加自己这一层目录）
  const upRef = await gh<{ object: { sha: string } }>(
    token,
    `${UPSTREAM_API}/git/ref/heads/main`,
  );
  const upstreamSha = upRef.object.sha;
  const upCommit = await gh<{ tree: { sha: string } }>(
    token,
    `${UPSTREAM_API}/git/commits/${upstreamSha}`,
  );
  const upstreamTree = upCommit.tree.sha;

  // ② 我的 fork：没有就建，然后**必须**对齐上游才继续（见 syncFork 的注释）。
  //    对齐失败一律抛 ForkBehindError —— 不建 blob、不建分支、不开 PR：
  //    拿落后的 fork 当 base 造出来的 PR 必然 both-modified，开出来只会挂死。
  onPhase("fork");
  const synced = await forkBase(token, login, upstreamSha, upstreamTree);
  if (!synced.ok) {
    throw new ForkBehindError({
      reason: synced.reason,
      forkSha: synced.forkSha,
      upstreamSha: synced.upstreamSha,
      syncUrl: synced.syncUrl,
    });
  }
  const baseSha = synced.sha;
  const baseTreeSha = synced.tree;

  // ④ 逐文件建 blob（大目录会慢，进度回给界面）
  //    每个插件都要额外写一份 plugin.json，所以总步数 = 文件数 + 插件数
  //    （plugin.json 原件不算：它会被重新生成的那份顶掉）
  const totalSteps = items.reduce(
    (n, it) => n + it.files.filter((f) => f.path !== "plugin.json").length + 1,
    0,
  );
  let done = 0;
  const entries: { path: string; mode: string; type: string; sha: string }[] = [];

  for (let i = 0; i < items.length; i++) {
    const it = items[i];
    const dir = dirs[i];
    for (const f of it.files) {
      // plugin.json 一律由 buildManifest 重新生成（见 ⑤），原件不能再进 tree：
      // 同一个 path 出现两条 entry，GitHub 会判 422（面板从文件夹上传时本来就带着它）。
      // 重新生成的那份会**先把原件的运行字段抄过来**再盖市场字段，所以菜单 / 设置不会丢。
      if (f.path === "plugin.json") continue;
      const created = await gh<{ sha: string }>(token, `/repos/${login}/${REPO}/git/blobs`, {
        method: "POST",
        body: JSON.stringify({ content: toBase64(f.bytes), encoding: "base64" }),
      });
      entries.push({
        path: `plugins/${dir}/${f.path}`,
        mode: "100644",
        type: "blob",
        sha: created.sha,
      });
      done += 1;
      onPhase("upload", done, totalSteps);
    }

    // ⑤ 清单本身也要进包里：**装到机器上以后运行时读的就是它**
    //    所以它不是纯市场清单 —— buildManifest 会先把 zip 原件里的 hooks / menus /
    //    settings / requirements / interpreter 抄进来，再盖表单里的市场字段
    const manifest = buildManifest(it.form, it.author.trim() || login, it.files);
    const manifestBlob = await gh<{ sha: string }>(token, `/repos/${login}/${REPO}/git/blobs`, {
      method: "POST",
      body: JSON.stringify({
        content: toBase64(new TextEncoder().encode(JSON.stringify(manifest, null, 2) + "\n")),
        encoding: "base64",
      }),
    });
    entries.push({
      path: `plugins/${dir}/plugin.json`,
      mode: "100644",
      type: "blob",
      sha: manifestBlob.sha,
    });
    done += 1;
    onPhase("upload", done, totalSteps);
  }

  // ⑥ tree：一次铺开所有插件目录。base 用 **fork 的 main**（不是上游）：
  //    只有 fork 里真实存在的对象才能被新 commit 引用，拿上游 sha 造出来的 ref
  //    在 fork 里会被 GitHub 判 404。
  //    fork 已经对齐上游（②的硬前置），所以这份 base 也就是上游最新。
  onPhase("commit");

  /**
   * 覆盖更新：同名目录已存在时，先把这个子树整棵删掉，再铺新文件（2026-11-28）。
   *
   * `base_tree` 是**增量**语义 —— 它只把新 entries 并进去，不清理旧目录里多出来的文件。
   * 插件从 v1 到 v2 如果删掉了某个文件，直接上传的结果是「同名文件被盖掉 + 旧文件
   * 继续留在仓库里」，装到机器上就是新旧混合、清单与目录对不上。
   *
   * 探测用 **fork 的 head sha**：`base_tree` 就是 fork 的树，只有 fork 里存在的目录
   * 才需要在同一棵树上删。
   *
   * 分两次请求而不是塞进同一个 `tree` 数组：同一请求里「删目录 + 加同路径文件」的
   * 处理顺序 GitHub 没有承诺。
   */
  const existing: string[] = [];
  for (const d of dirs) {
    const found = await ghOrNull<unknown>(
      token,
      `/repos/${login}/${REPO}/contents/plugins/${encodeURIComponent(d)}?ref=${baseSha}`,
    );
    if (found) existing.push(d);
  }
  let baseTree = baseTreeSha;
  if (existing.length > 0) {
    const cleared = await gh<{ sha: string }>(token, `/repos/${login}/${REPO}/git/trees`, {
      method: "POST",
      body: JSON.stringify({
        base_tree: baseTreeSha,
        tree: existing.map((d) => ({
          path: `plugins/${d}`,
          mode: "040000",
          type: "tree",
          sha: null,
        })),
      }),
    });
    baseTree = cleared.sha;
  }

  const tree = await gh<{ sha: string }>(token, `/repos/${login}/${REPO}/git/trees`, {
    method: "POST",
    body: JSON.stringify({ base_tree: baseTree, tree: entries }),
  });

  /**
   * ⑥b 无变更预判 —— 必须在 `POST /git/refs` **之前**。
   *
   * fork 已对齐上游，于是新 tree 的 sha 就是"把这份内容放到当前 main 上"的完整结果：
   * 它与上游 main 的 tree sha 相同，说明线上已经是这份内容，逐字节一致。
   * 提前判掉有三个好处：① 用户得到的不是 422 "No commits between" 这种天书；
   * ② fork 里不留一个没有任何提交的 `upload/*` 孤儿分支（旧实现是先建分支、
   * 开 PR 被拒、分支留在那儿）；③ 少两次写请求。
   */
  if (tree.sha === upstreamTree) throw new UploadMessage("uploadErrNoChange");

  const title =
    items.length === 1
      ? `[upload] ${first.form.name} v${first.form.version} by ${login}`
      : `[upload] ${items.length} 个插件 by ${login}`;
  const commit = await gh<{ sha: string }>(token, `/repos/${login}/${REPO}/git/commits`, {
    method: "POST",
    body: JSON.stringify({
      message: title,
      tree: tree.sha,
      parents: [baseSha],
    }),
  });

  // ⑦ 分支（同名分支理论上不会撞：名字带毫秒时间戳；撞了就 PATCH 覆盖）
  try {
    await gh(token, `/repos/${login}/${REPO}/git/refs`, {
      method: "POST",
      body: JSON.stringify({ ref: `refs/heads/${branch}`, sha: commit.sha }),
    });
  } catch (e) {
    if (e instanceof GhError && e.status === 422) {
      await gh(token, `/repos/${login}/${REPO}/git/refs/heads/${branch}`, {
        method: "PATCH",
        body: JSON.stringify({ sha: commit.sha, force: true }),
      });
    } else throw e;
  }

  /**
   * 失败收尾：把刚建的分支删掉。只在"PR 没开出来"的路径上调用 ——
   * 分支留下就是个孤儿（fork 里越攒越多，用户也不知道那是什么），
   * 但 PR 已经开出来时**绝不能删**：删 head 分支等于把 PR 关掉。
   *
   * 清理本身失败不改变结论：真正要告诉用户的是"为什么没传上去"。
   */
  const dropBranch = async (): Promise<void> => {
    try {
      await gh(token, `/repos/${login}/${REPO}/git/refs/heads/${branch}`, { method: "DELETE" });
    } catch (e) {
      if (!(e instanceof GhError && [404, 422].includes(e.status))) throw e;
    }
  };

  // ⑧ 开 PR（对上游）：多个插件仍是**一个** PR，正文里逐个列清
  onPhase("pr");
  let pr: { html_url: string; number: number };
  try {
    pr = await gh<{ html_url: string; number: number }>(token, `${UPSTREAM_API}/pulls`, {
      method: "POST",
      body: JSON.stringify({
        title,
        head: `${login}:${branch}`,
        base: "main",
        body: buildPrBody(items, login),
      }),
    });
  } catch (e) {
    await dropBranch();
    // 兜底：⑥b 之后 tree 仍可能与线上一致（探测期间上游刚好合并了同一份内容），
    // 那时 GitHub 会回 422 "No commits between ..." —— 与故障无关，翻成人话。
    if (e instanceof GhError && e.status === 422 && /no commits/i.test(e.apiMessage)) {
      throw new UploadMessage("uploadErrNoChange");
    }
    throw e;
  }

  /**
   * ⑨ 后置·冲突自查。`mergeable_state: "dirty"` 是 GitHub 说的"有冲突，等人解决"，
   * 用户在这件事上完全无能为力 —— 所以不能让他对着"等待冲突解决"发呆。
   *
   * 判 `dirty` 才报冲突；`null`（异步还没算完）与 `unknown` 一律**不报**：
   * 宁可不提示，也不能把正常的 PR 误报成冲突（Task 卡 §8 第 4 条）。
   * PR 故意不自动关闭：关掉就把证据丢了，界面的出口是"再传一次"。
   */
  const mergeState = await pullMergeableState(token, pr.number);
  if (mergeState === "dirty") {
    throw new UploadConflictError(pr.html_url, pr.number, branch);
  }

  return { prUrl: pr.html_url, prNumber: pr.number, branch };
}

/** 轮询次数 / 间隔：3 × 1.5s 覆盖 GitHub 算 mergeable 的常见时延（异步计算） */
const MERGEABLE_TRIES = 3;
const MERGEABLE_WAIT_MS = 1500;

/**
 * 取 PR 的 `mergeable_state`，最多问 3 次（第一次常常还是 null —— GitHub 是异步算的）。
 *
 * 查不到就当"不知道"：限流、网络抖动、或一直算不出来，都不能变成一次假冲突。
 */
async function pullMergeableState(token: string, number: number): Promise<string | null> {
  for (let i = 0; i < MERGEABLE_TRIES; i++) {
    if (i > 0) await sleep(MERGEABLE_WAIT_MS);
    let data: { mergeable_state?: string | null } | null = null;
    try {
      data = await gh<{ mergeable_state?: string | null }>(
        token,
        `${UPSTREAM_API}/pulls/${number}`,
      );
    } catch (e) {
      if (e instanceof GhError) return null;
      throw e;
    }
    const state = data?.mergeable_state ?? null;
    if (state && state !== "unknown") return state;
  }
  return null;
}

/** PR 的结局：还在等合并 / 已合并（上架成功）/ 被关掉（没通过） */
export type PullState = "open" | "merged" | "closed";

/**
 * 查一次自己那份上传 PR 的状态。
 *
 * 上传弹窗靠它把「等待审批」变成一句确定的话：合并了 → 提醒面板重拉清单
 * （新插件这时才出现在中心里）；被关掉 → 直接说没通过，别让人一直等。
 * 传了 token 就用（5000 次/小时），没登录也能查公开仓库（60 次/小时，够 1 分钟一次）。
 */
export async function pullStatus(token: string | null, number: number): Promise<PullState> {
  const headers: Record<string, string> = {
    Accept: "application/vnd.github+json",
    "X-GitHub-Api-Version": "2022-11-28",
  };
  if (token) headers.Authorization = `Bearer ${token}`;
  const res = await fetch(`https://api.github.com${UPSTREAM_API}/pulls/${number}`, {
    headers,
    cache: "no-store",
  });
  if (!res.ok) throw new GhError(res.status, `pull HTTP ${res.status}`);
  const data = (await res.json()) as { merged?: boolean; state?: string };
  if (data.merged) return "merged";
  return data.state === "closed" ? "closed" : "open";
}

/**
 * 运行时清单里「装到本机才生效」的那部分字段，原样抄进 registry 的 plugin.json。
 *
 * 为什么必须抄：registry 那份 plugin.json 是**市场清单**（id / 名称 / 简介 / 文件 / 权限），
 * 但它同时也是装到机器上以后**插件进程、右键菜单、设置齿轮读的那份清单** ——
 * 两个角色压在同一份文件上。以前这里只写市场字段，于是从插件中心装的社区件永远没有
 * `menus` / `settings` / `hooks` / `requirements`（官方件走 release zip 安装，不受影响）：
 * 用户装完看到「没有右键菜单、没有齿轮」，只会以为是插件坏了。
 *
 * 口径：市场字段以弹窗表单为准（作者可以改简介、改名字），**运行字段以 zip 里的
 * plugin.json 为准** —— 没人该在弹窗里手抄一遍菜单。类型不对的字段直接丢掉，
 * 绝不因为原件里有脏数据就让整份清单生成失败。
 */
export function runtimeManifestFields(files: PickedFile[]): Record<string, unknown> {
  const mf = files.find((f) => f.path === "plugin.json");
  if (!mf || mf.bytes.length === 0) return {};
  let raw: Record<string, unknown>;
  try {
    const parsed = JSON.parse(new TextDecoder("utf-8").decode(mf.bytes)) as unknown;
    if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) return {};
    raw = parsed as Record<string, unknown>;
  } catch {
    return {}; // 清单坏了不阻塞上传：市场字段由表单兜底
  }

  const out: Record<string, unknown> = {};
  const str = (v: unknown): string => (typeof v === "string" ? v.trim() : "");

  // 解释器：exe 插件是空串（Rust 侧等于 None，行为一致）；python/node 插件靠它启动
  const interpreter = str(raw.interpreter);
  if (interpreter) out.interpreter = interpreter;
  const interpreterPath = str(raw.interpreterPath);
  if (interpreterPath) out.interpreterPath = interpreterPath;

  if (Array.isArray(raw.hooks)) {
    const hooks = raw.hooks.map(str).filter((h) => h !== "");
    if (hooks.length) out.hooks = hooks;
  }

  /* AM-0055：宿主交互绑定（open / thumb / hotkeys）连同运行时字段一起进市场清单。
     归一化规则与 Rust `plugins::normalize_bindings` 同口径：扩展名小写去点去重；
     `thumb` 每插件只留第 1 个（一个后缀一个插件）；热键 key 非空、action 缺省 default。 */
  if (raw.bindings && typeof raw.bindings === "object" && !Array.isArray(raw.bindings)) {
    const b = raw.bindings as Record<string, unknown>;
    const ext = (v: unknown): string => {
      const e = str(v).replace(/^\.+/, "").toLowerCase();
      return /^[a-z0-9]{1,16}$/.test(e) ? e : "";
    };
    const exts = (v: unknown): string[] => {
      const seen: string[] = [];
      if (Array.isArray(v)) {
        for (const x of v) {
          const e = ext(x);
          if (e && !seen.includes(e)) seen.push(e);
        }
      }
      return seen;
    };
    const open = exts(b.open);
    const thumb = exts(b.thumb).slice(0, 1);
    const hotkeys: { key: string; action: string; label?: string }[] = [];
    if (Array.isArray(b.hotkeys)) {
      for (const item of b.hotkeys) {
        if (!item || typeof item !== "object") continue;
        const h = item as Record<string, unknown>;
        const key = str(h.key);
        if (!key || key.length > 64) continue;
        const rawAction = str(h.action);
        const action =
          rawAction && /^[A-Za-z0-9_-]{1,32}$/.test(rawAction) ? rawAction : "default";
        const label = str(h.label).slice(0, 40);
        hotkeys.push(label ? { key, action, label } : { key, action });
      }
    }
    if (open.length || thumb.length || hotkeys.length) {
      const bindings: Record<string, unknown> = {};
      if (open.length) bindings.open = open;
      if (thumb.length) bindings.thumb = thumb;
      if (hotkeys.length) bindings.hotkeys = hotkeys;
      out.bindings = bindings;
    }
  }

  if (Array.isArray(raw.menus)) {
    const menus: { title: string; on: string }[] = [];
    for (const item of raw.menus) {
      if (!item || typeof item !== "object") continue;
      const { title, on } = item as Record<string, unknown>;
      const t = str(title);
      if (!t) continue;
      // AM 的菜单 `on` 只认 asset / plugin（缺省 = asset，与 `plugins.rs::default_menu_on` 一致）；写错就丢这一条
      const where = on === undefined || on === null || on === "" ? "asset" : str(on);
      if (where !== "asset" && where !== "plugin") continue;
      menus.push({ title: t, on: where });
    }
    if (menus.length) out.menus = menus;
  }

  if (raw.settings && typeof raw.settings === "object" && !Array.isArray(raw.settings)) {
    const s = raw.settings as Record<string, unknown>;
    const title = str(s.title);
    const hook = str(s.hook) || "settings";
    if (title || str(s.hook)) out.settings = { title: title || "设置", hook };
  }

  if (raw.requirements && typeof raw.requirements === "object" && !Array.isArray(raw.requirements)) {
    const r = raw.requirements as Record<string, unknown>;
    const req: Record<string, unknown> = {};
    const runtime = str(r.runtime);
    if (runtime) req.runtime = runtime;
    const list = (v: unknown): string[] =>
      Array.isArray(v) ? v.map(str).filter((x) => x !== "") : [];
    const libraries = list(r.libraries);
    const system = list(r.system);
    const platforms = list(r.platforms);
    if (libraries.length) req.libraries = libraries;
    if (system.length) req.system = system;
    if (platforms.length) req.platforms = platforms;
    const note = str(r.note);
    if (note) req.note = note;
    if (Object.keys(req).length) out.requirements = req;
  }

  // 卡片小字 / 详情面板读的是这两个；市场字段的 brief / detail 由表单负责，互不覆盖
  const summary = str(raw.summary);
  if (summary) out.summary = summary;
  const description = str(raw.description);
  if (description) out.description = description;

  return out;
}

/** registry 的 plugin.json = 市场字段（表单）+ 运行时字段（zip 里的原件，见上） */
export function buildManifest(form: PluginForm, login: string, files: PickedFile[]) {
  const paths = files.map((f) => f.path);
  const all = Array.from(new Set([...paths, "plugin.json"])).sort();
  return {
    ...runtimeManifestFields(files),
    id: form.id.trim(),
    name: form.name.trim(),
    brief: form.brief.trim(),
    detail: form.detail.trim(),
    author: login,
    version: form.version.trim(),
    entry: form.entry.trim(),
    apiLevel: form.apiLevel,
    permissions: form.permissions,
    runtime: form.runtime,
    minAppVersion: form.minAppVersion.trim() || undefined,
    lang: form.lang,
    official: false,
    uploadedAt: new Date().toISOString().replace(/\.\d{3}Z$/, "Z"),
    files: all.map((path) => ({ path })),
  };
}

/** PR 正文：一个插件一段，多个插件按顺序铺开 */
function buildPrBody(items: UploadItem[], login: string): string {
  const lines: string[] = [
    items.length === 1
      ? `**${items[0].form.name}** v${items[0].form.version} — 由 @${login} 通过 AssetManager 插件中心上传。`
      : `${items.length} 个插件，由 @${login} 通过 AssetManager 插件中心上传。`,
    "",
  ];
  for (const it of items) {
    const perms = it.form.permissions.length
      ? it.form.permissions.map((p) => "`" + p + "`").join("、")
      : "不申请任何权限";
    lines.push(
      `### ${it.form.name} v${it.form.version}`,
      "",
      it.form.brief,
      "",
      `- 目录：\`plugins/${it.form.id}__${it.author}\``,
      `- 文件：${it.files.length} 个（不含 plugin.json）`,
      `- 入口：\`${it.form.entry}\``,
      `- 运行时：${it.form.runtime ?? "无"}`,
      `- 权限：${perms}`,
      `- 署名 @${it.author}`,
      "",
    );
  }
  lines.push("> 这份 PR 由软件自动生成。维护者合并前请确认权限范围与简介描述一致。");
  return lines.join("\n");
}


/* ══════════════════════════════════════════════════════════════════════════
 * 下架（AM-0050 · M4 收尾，照 FontManager 插件中心 upload.ts 同口径移植）
 *
 * 两条通道，各走各的闸门：
 * - 作者自助：开一个 `[takedown]` issue，由 registry 的 takedown.yml 校验
 *   「发起人 == 目录署名者（忽略大小写）」后直接删，不需要 fork、不依赖 fork 是否落后；
 * - 维护者（admin / maintain）直推：Git Data API 造删除 commit 后 PATCH main。
 *
 * 归属预检（`removeTargets`）只为界面上「点下去那一刻就有清楚的话」：
 * 真正的闸门是「非维护者推不动 main + CI 校验目录署名」。
 * ══════════════════════════════════════════════════════════════════════════ */

/** 下架结果：直推（即时生效）或 issue（等 workflow 执行） */
export interface DeleteResult {
  mode: "direct" | "issue";
}

/** 下架请求入参 */
export interface DeleteArgs {
  token: string;
  login: string;
  /**
   * 要下架的目录：`<id>__<作者>` 或 registry 给的仓库相对路径 `plugins/<id>__<作者>` 都行
   * （内部统一归一化成目录名，见 `removeTargets`）。
   */
  dirs: string[];
  onPhase: (phase: UploadPhase) => void;
  /**
   * 允许删「别人的」插件 —— **只对维护者成立**。
   *
   * 安全边界不在这一行：非维护者推不动 main（没有 bypass 身份），直推会 403/422
   * 并退回 issue 通道，而 issue 那关由 CI 校验「发起人 == 目录署名者」。
   * 这里提前拦一次只是为了让「不是你的东西」在点下去的一瞬间就有清楚的话。
   */
  allowAny?: boolean;
}

/**
 * 下架入参归一化：`plugins/<id>__<作者>` 或裸目录名都收，统一成**目录名**。
 *
 * 登录名大小写不敏感（GitHub 登录名不区分大小写：清单写 `Alice`、token 回 `alice`
 * 是同一个人）；不按小写比会把正确署名的作者挡在自己插件门外。
 */
function removeTargets(args: DeleteArgs): string[] {
  const names = args.dirs.map((d) => {
    const name = dirNameOf(d);
    if (!name) throw new UploadMessage("uploadErrBadDir");
    return name;
  });
  for (const name of names) {
    const cut = name.lastIndexOf("__");
    const owner = cut >= 0 ? name.slice(cut + 2) : "";
    if (!args.allowAny && owner.toLowerCase() !== args.login.toLowerCase()) {
      throw new UploadMessage("uploadErrNotOwner");
    }
  }
  return names;
}

/**
 * 作者自助下架：开一个 `[takedown]` issue，由 registry 的 takedown.yml 校验归属后**直接删**。
 *
 * 为什么不再走「fork + 下架 PR」：作者每次下架都要先把 fork 同步到上游，而上游 main
 * 里有 `.github/workflows/*`；令牌缺 workflow 权限时 GitHub 回 404（不是 403），
 * fork 只要落后一次，下架就永远失败。issue 通道与 fork 状态无关，真正的闸门在 Actions 里：
 * issue 作者必须等于目录名后缀（忽略大小写），且只允许删这个目录。
 */
export async function requestTakedown(
  args: DeleteArgs,
): Promise<{ issueNumber: number; issueUrl: string }> {
  const { token, login } = args;
  if (args.dirs.length === 0) throw new UploadMessage("uploadErrEmpty");
  const names = removeTargets(args);

  const title = `[takedown] ${names.map((d) => `plugins/${d}`).join(", ")}`;
  const body = [
    `由 @${login} 通过 AssetManager 插件中心请求下架：`,
    "",
    ...names.map((d) => `- \`plugins/${d}/\``),
    "",
    "> 仓库的 takedown 工作流会校验：发起人必须是目录署名者本人，且只删除上面这些目录；",
    "> 通过后立即生效，不需要维护者手动合并。",
  ].join("\n");

  const issue = await gh<{ number: number; html_url: string }>(
    token,
    `${UPSTREAM_API}/issues`,
    { method: "POST", body: JSON.stringify({ title, body }) },
  );
  return { issueNumber: issue.number, issueUrl: issue.html_url };
}

/**
 * 直推下架：把目录从上游 main 上删掉，**不开 PR**。
 *
 * 走 Git Data API 造一个 commit，然后 PATCH `refs/heads/main` —— 这就是一次 push。
 * main 上有 required PR 规则，但 ruleset 的 bypass 名单里有 `Repository admin`
 * （`bypass_mode: always`），维护者本人的令牌推得动，所以这一步能直接落地。
 *
 * 失败一律抛 GhError，交给调用方决定要不要退回「issue」那条路：
 * - 403 / 404 / 409 / 422：令牌没有上游写权限、或不是可以绕过规则的身份、期间有人推了 main
 */
export async function deletePluginsDirect(args: DeleteArgs): Promise<DeleteResult> {
  const { token, login } = args;
  if (args.dirs.length === 0) throw new UploadMessage("uploadErrEmpty");
  const names = removeTargets(args);
  args.onPhase("commit");
  const head = await gh<{ object: { sha: string } }>(
    token,
    `${UPSTREAM_API}/git/ref/heads/main`,
  );
  const baseSha = head.object.sha;
  const baseCommit = await gh<{ tree: { sha: string } }>(
    token,
    `${UPSTREAM_API}/git/commits/${baseSha}`,
  );

  // 逐 blob 打 `sha: null` 删除，比「删整棵子树」稳（tree 类型条目的 null 语义文档含糊）
  const flat = await gh<{ tree: { path: string; type: string }[]; truncated: boolean }>(
    token,
    `${UPSTREAM_API}/git/trees/${baseCommit.tree.sha}?recursive=1`,
  );
  if (flat.truncated) throw new UploadMessage("uploadErrTreeTooBig");
  const entries = flat.tree
    .filter((e) => e.type === "blob" && names.some((d) => e.path.startsWith(`plugins/${d}/`)))
    .map((e) => ({ path: e.path, mode: "100644", type: "blob", sha: null }));
  if (entries.length === 0) throw new UploadMessage("uploadErrNotFound");

  const tree = await gh<{ sha: string }>(token, `${UPSTREAM_API}/git/trees`, {
    method: "POST",
    body: JSON.stringify({ base_tree: baseCommit.tree.sha, tree: entries }),
  });

  const title =
    names.length === 1
      ? `[remove] ${names[0]} by ${login}`
      : `[remove] ${names.length} 个插件 by ${login}`;
  const commit = await gh<{ sha: string }>(token, `${UPSTREAM_API}/git/commits`, {
    method: "POST",
    body: JSON.stringify({
      message: `${title}\n\n由作者在 AssetManager 插件中心自助下架（直推，不开 PR）。`,
      tree: tree.sha,
      parents: [baseSha],
    }),
  });

  // 不带 force：万一期间有人推过 main，会 422 而不是把别人的提交顶掉
  await gh(token, `${UPSTREAM_API}/git/refs/heads/main`, {
    method: "PATCH",
    body: JSON.stringify({ sha: commit.sha, force: false }),
  });

  return { mode: "direct" };
}

/**
 * 当前令牌的主人是不是这个仓库的维护者（能绕过 required PR）。
 *
 * 只影响界面：决定要不要把「别人的插件」也列出来给删除入口 —— 真正的门槛是
 * 非维护者推不动 main，只能走 `[takedown]` issue + CI 归属校验。
 */
export async function canMaintain(token: string): Promise<boolean> {
  try {
    const repo = await ghOrNull<{
      permissions?: { admin?: boolean; maintain?: boolean; push?: boolean };
    }>(token, UPSTREAM_API);
    const p = repo?.permissions ?? {};
    return Boolean(p.admin || p.maintain);
  } catch {
    return false;
  }
}

/**
 * 目录是否**真的**已经不在上游 —— 走 api.github.com，不看任何缓存。
 *
 * 为什么宽限期兜底需要这第二口径：`probePluginDir()`（raw.githubusercontent.com）
 * 在国内常被 hosts 指到本地加速器，加速器**忽略查询串**照缓存回 200，于是「已经删掉的目录」
 * 还会被探成「还在」。GitHub API 的 contents 端点不做这种缓存：404 = 真没了。
 * 公开仓库免登录也能查（IP 级限流 60 次/小时），只在宽限期兜底判定时用一次，不进轮询。
 */
export async function probePluginDirApi(dir: string): Promise<boolean> {
  const res = await fetch(`https://api.github.com${UPSTREAM_API}/contents/plugins/${dir}`, {
    headers: {
      Accept: "application/vnd.github+json",
      "X-GitHub-Api-Version": "2022-11-28",
    },
    cache: "no-store",
  });
  if (res.status === 404) return true;
  if (res.ok) return false;
  throw new GhError(res.status, `probe HTTP ${res.status}`);
}
