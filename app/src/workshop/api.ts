/**
 * 插件中心面板的数据通道（AM-0042 · M3）。
 *
 * 两条线：
 * - **清单**：面板自己 fetch registry 的**分片清单** `by-app/am.json`（webview 里没有 CORS 限制，
 *   raw.githubusercontent.com 也带 `Access-Control-Allow-Origin: *`）；
 * - **动作**（列已装 / 安装 / 卸载 / 开外链 / 记导览 / 读写清单缓存）：走主程序的
 *   **本机回环服务**（127.0.0.1 + 一次性会话 key，随每扇面板窗口轮换）。
 *   面板自己**不碰文件系统** —— 下载、sha256 校验、写入插件目录全在 Rust 侧做。
 *
 * 硬约束（design D-18）：本文件**只 import `./registry.ts`**，不引主包任何模块
 * （主包的 i18n / 数据出口 / 语言包 / 样式 / 类型 / 组件一个都不能有 —— 面板要是
 * import 了主包的 IPC 出口，`tools/ipc_allowlist.mjs --check` 会当场报「没有对应方法」，
 * 而且面板产物会带主包代码）。
 *
 * 错误分层（design §8 第 7 条）：服务端返回的 `error` 文本是**中文人话**，面板**不**把它
 * 直接当主文案显示 —— `401` → `PanelSessionExpired`（界面显示本地化的 `sessionExpired`）；
 * 其余 → `PanelError(status, 原文)`，原文只作 `detail` 附在本地化的失败标题后面。
 */
import { communityDirFor, type WorkshopEntry } from "./registry";

/**
 * registry 里**属于 AssetManager 的那一片**（客户端唯一请求）。
 *
 * 插件库是跨软件共用的，聚合脚本按 ID 前缀分桶：`index.json` 是全量，
 * `by-app/am.json` 只含 `AM-*`。拉分片而不是全量，别的软件的插件根本不会进内存。
 */
export const INDEX_URL =
  "https://raw.githubusercontent.com/706972745/Manager-Workshop/main/by-app/am.json";

/** 会话 key 的查询参数名（主程序开窗时拼在 URL 上：`?k=…&lang=…&theme=…`） */
const KEY_PARAM = "k";

/** 一次性会话 key：主程序开窗时放在查询参数里（每次开窗轮换、关窗即作废） */
export function sessionKey(): string {
  try {
    return new URLSearchParams(location.search).get(KEY_PARAM) ?? "";
  } catch {
    return "";
  }
}

/**
 * 清单里的目录字段不合法（`communityDirFor` 判非法）。
 *
 * 单独一类错误：界面好给它一句准话，而不是把 Rust 的原始报错或一串路径糊到界面上。
 */
export class BadRegistryDirError extends Error {
  constructor() {
    super("registry dir 字段不合法");
    this.name = "BadRegistryDirError";
  }
}

const INDEX_TIMEOUT_MS = 12_000;
const INDEX_RETRY_GAP_MS = 400;

function fetchWithTimeout(url: string, ms: number): Promise<Response> {
  const ctrl = new AbortController();
  const timer = window.setTimeout(() => ctrl.abort(), ms);
  return fetch(url, { signal: ctrl.signal, cache: "no-cache" }).finally(() =>
    window.clearTimeout(timer),
  );
}

/**
 * 拉清单原文（解析在前端，宽容解析在 `registry.ts`）。
 *
 * **必须带超时 + 重试**：raw.githubusercontent.com 在某些网络下会出现「TCP 连上了但不回包」，
 * 没有超时的话 `fetch` 会一直挂着，界面永远停在「正在读取社区插件清单…」。
 * 12 秒一刀 + 一次重试：真慢到 24 秒，界面给出错误和重试按钮（比无限转圈好）。
 *
 * `fresh`（用户点了「刷新」）要同时做两件事，缺一件都会表现成「刷新按钮根本没用」：
 * 1. **URL 加时间戳** —— raw 给的是 `cache-control: max-age=300`，WebView2 会照缓存 5 分钟；
 * 2. **`cache: "no-cache"`（协商，不是 `no-store`）** —— 给中间代理看的（改 hosts 的加速器
 *    只认请求头，忽略 URL 查询串）。
 */
export async function fetchIndexText(opts: { fresh?: boolean } = {}): Promise<string> {
  const url = opts.fresh ? `${INDEX_URL}?v=${Date.now()}` : INDEX_URL;
  let last: unknown = null;
  for (let attempt = 0; attempt < 2; attempt++) {
    if (attempt > 0) await new Promise((r) => window.setTimeout(r, INDEX_RETRY_GAP_MS));
    try {
      const res = await fetchWithTimeout(url, INDEX_TIMEOUT_MS);
      if (!res.ok) throw new Error(`清单 HTTP ${res.status}`);
      return await res.text();
    } catch (e) {
      last = e;
      // HTTP 状态码错误重试也没用（除了 5xx，但 raw 很少给），只对网络/超时重试一次
      if (e instanceof Error && /HTTP \d{3}/.test(e.message)) break;
    }
  }
  const msg = last instanceof Error ? last.message : String(last);
  throw new Error(msg === "The user aborted a request." ? "清单请求超时" : msg);
}

const RAW_BASE = "https://raw.githubusercontent.com/706972745/Manager-Workshop/main";

/**
 * 探一个插件目录是否**已经不在上游**（true = 真的删掉了）。
 *
 * 为什么不用清单判断：清单会经过浏览器缓存 / CDN，甚至用户自己装的 GitHub 加速器
 * （改 hosts 指到本地服务）。实测下架目录已经 404 了，清单还能旧好几分钟，而且
 * 查询串常被忽略。探「某个具体文件在不在」更准：目录没了就是 404，还在就是 200。
 * 它是下架后的**辅助判定**；宽限期兜底另走 GitHub API（`probePluginDirApi`，不吃这层缓存）。
 */
export async function probePluginDir(dir: string): Promise<boolean> {
  const url = `${RAW_BASE}/plugins/${dir}/plugin.json?probe=${Date.now()}`;
  const res = await fetch(url, { cache: "no-cache" });
  if (res.status === 404) return true;
  if (res.ok) return false;
  throw new Error(`probe HTTP ${res.status}`);
}

/** 本机解释器探活结果（主程序侧查，面板只用来决定要不要提示） */
export interface PanelRuntimes {
  python: boolean;
  node: boolean;
}

export interface InstalledPlugin {
  id: string;
  name: string;
  version: string;
}

/**
 * 面板会话失效（401）：会话 key 过期或主程序重启了。
 * 这条要单独认出来 —— 服务端的报错文案是中文，界面得给本地化的一句人话。
 */
export class PanelSessionExpired extends Error {
  constructor() {
    super("session expired");
    this.name = "PanelSessionExpired";
  }
}

/** 服务端返回的错误：带 HTTP 状态码，便于界面分类处理 */
export class PanelError extends Error {
  readonly status: number;

  constructor(status: number, message: string) {
    super(message);
    this.name = "PanelError";
    this.status = status;
  }
}

/**
 * 带 key 的 `/api/*` 请求。
 *
 * ⚠️ 必须 `await res.text()` 再 `JSON.parse`：401 时 body 也是 JSON，不能假定非 2xx 就没正文。
 * **401 先判**，再看别的状态码 —— 「会话失效」与「业务失败」在界面上是两句话。
 */
async function panelFetch<T>(path: string, init?: RequestInit): Promise<T> {
  const res = await fetch(path, {
    ...init,
    headers: {
      "x-workshop-key": sessionKey(),
      "content-type": "application/json",
      ...((init?.headers as Record<string, string>) ?? {}),
    },
  });
  const text = await res.text();
  let data: unknown = null;
  try {
    data = text ? JSON.parse(text) : null;
  } catch {
    // 非 JSON 错误体：下面按状态码报
  }
  if (res.status === 401) throw new PanelSessionExpired();
  if (!res.ok) {
    const message = (data as { error?: string } | null)?.error;
    throw new PanelError(res.status, message ?? `HTTP ${res.status}`);
  }
  return data as T;
}

/** 安装请求体：官方件给 zip 直链，社区件给逐文件清单 */
export interface InstallRequest {
  id: string;
  kind: "official" | "community";
  url?: string;
  dir?: string;
  files?: { path: string; sha256: string; url: string; size: number }[];
  /** 清单声称的权限：Rust 侧要和插件包内 plugin.json 实际申请的对上才装 */
  permissions?: string[];
}

export interface InstallOutcome {
  id: string;
  name: string;
  version: string;
  files: number;
  dir: string;
}

/** `/api/plugins` 的返回（**没有** `apiEnabled` —— design D-b / AC-42-12 明写） */
export interface PanelState {
  plugins: InstalledPlugin[];
  runtimes: PanelRuntimes;
  appVersion: string;
  /**
   * 首次导览看过了没有。存在主程序 prefs 里（`workshopTourDone`），**不是**面板的
   * localStorage —— 面板窗口每次打开的端口都不同，origin 一变 localStorage 就换一份。
   */
  tourDone: boolean;
}

/**
 * 清单缓存（跨面板窗口、跨重启）：主程序数据目录里的 `<data>/workshop/index-cache.json`。
 *
 * 面板每次打开都是新窗口，端口随机 → origin 变 → **localStorage 等于没有**，
 * 所以「打开不用等网络」这件事只能靠主程序那边存一份。**都是尽力而为**：
 * 老版本主程序没有这两个端点，面板照旧走网络（`catch` 掉即可）。
 */
export interface IndexCachePayload {
  /** 这份缓存是什么时候拉到的（ms） */
  fetchedAt: number;
  /** 清单原始 JSON（`by-app/am.json` 那份对象，交给 `parseWorkshopIndex` 解析） */
  index: unknown;
}

/** 主程序读回来的一个文件（路径相对插件根，内容是 base64） */
export interface RawPickedFile {
  path: string;
  size: number;
  /** 超过 10MB / 累计超 20MB 的文件留空串（前端据 size 报「太大」） */
  content: string;
}

/** `/api/pick-folders` 与 `/api/pick-packages` 的返回（同形：一个插件目录一个条目） */
export interface PickFoldersResult {
  cancelled: boolean;
  dirs: { dirName: string; files: RawPickedFile[] }[];
}

/** `/api/github/session`：`configured=false` = 软件还没配 OAuth App，不是用户没登录 */
export interface GithubSession {
  configured: boolean;
  login: string | null;
}

export interface GithubDeviceStart {
  userCode: string;
  verificationUri: string;
  /** 带 `?user_code=` 的完整地址（浏览器打开时 GitHub 自动填好码） */
  verificationUriComplete?: string;
  expiresIn: number;
  interval: number;
}

/**
 * 轮询结果。`status` 的每个取值都对应界面上一句确定的话：
 * - `none`：没有正在进行的登录（面板重开过）
 * - `pending` / `slow_down`：继续等，后者要把间隔调大
 * - `ok`：拿到令牌，`login` 可能为 null（读登录名失败，但令牌已落盘）
 * - `expired` / `denied` / `error`：这条登录结束，要说清是什么原因
 */
export interface GithubDevicePoll {
  status: "none" | "pending" | "slow_down" | "ok" | "expired" | "denied" | "error";
  login?: string | null;
  interval?: number;
  message?: string;
}

export const panelApi = {
  /** 已装插件清单 + 本机解释器探活 + 主程序版本 + 首次导览是否看过 */
  plugins: () => panelFetch<PanelState>("/api/plugins"),
  install: (body: InstallRequest) =>
    panelFetch<InstallOutcome>("/api/install", {
      method: "POST",
      body: JSON.stringify(body),
    }),
  uninstall: (id: string) =>
    panelFetch<{ ok: boolean }>("/api/uninstall", {
      method: "POST",
      body: JSON.stringify({ id }),
    }),
  /**
   * 外链交给系统浏览器打开（面板是 webview，自己开不了外部页面）。
   * 开浏览器会让面板失焦：先置守位（AM 面板是普通窗口不隐藏，守位是兼容面板沿用
   * FontManager 的 `holdBlurGuard` 口径；将来若加「失焦即藏」这里不用再改）。
   */
  openUrl: (url: string) => {
    void holdBlurGuard();
    return panelFetch<{ ok: boolean }>("/api/open-url", {
      method: "POST",
      body: JSON.stringify({ url }),
    });
  },
  /**
   * 失焦守卫：`true` = 接下来的失焦不要藏窗口（选文件夹 / 选 zip 的系统对话框、开浏览器都靠它）
   */
  setBlurGuard: (locked: boolean) =>
    panelFetch<{ ok: boolean; locked: boolean }>("/api/blur-guard", {
      method: "POST",
      body: JSON.stringify({ locked }),
    }),
  /**
   * 让主程序弹系统目录对话框（**可多选**）并**把文件内容读回来**（base64）。
   * 面板不碰文件系统：目录遍历、读文件、体积限制全在 Rust 侧做。
   */
  pickFolders: () =>
    panelFetch<PickFoldersResult>("/api/pick-folders", { method: "POST", body: "{}" }),
  /**
   * 选 zip 分发包。主程序在内存里解压、剥掉唯一的外层目录，
   * 返回结构与 `pickFolders` **完全一致** —— 前端不用分两套草稿逻辑。
   */
  pickPackages: () =>
    panelFetch<PickFoldersResult>("/api/pick-packages", { method: "POST", body: "{}" }),
  /**
   * 当前登录用户的 GitHub 令牌（M4）：主程序用 DPAPI 加密存在本机。
   * 令牌**只有一个来源**：用户在本机走完一次 GitHub 设备码登录；面板不收粘贴的令牌、不内置任何令牌。
   */
  getUploadToken: () => panelFetch<{ token: string | null }>("/api/upload-token"),
  /** 当前 GitHub 会话：`configured=false` = 软件还没配 OAuth App，不是用户没登录 */
  githubSession: () => panelFetch<GithubSession>("/api/github/session"),
  /** 发起一次设备码登录：返回 8 位码 + 浏览器地址 */
  githubDeviceStart: () =>
    panelFetch<GithubDeviceStart>("/api/github/device/start", { method: "POST", body: "{}" }),
  /** 轮询一次（节奏由面板控制，用户关窗就停） */
  githubDevicePoll: () =>
    panelFetch<GithubDevicePoll>("/api/github/device/poll", { method: "POST", body: "{}" }),
  /** 退出登录：删掉本机令牌 + 清会话缓存 */
  githubLogout: () =>
    panelFetch<{ ok: boolean }>("/api/github/logout", { method: "POST", body: "{}" }),
  /** 记下「导览看过了」（存主程序 prefs，跨面板窗口有效） */
  markTourDone: () => panelFetch<{ ok: boolean }>("/api/tour-done", { method: "POST", body: "{}" }),
  getIndexCache: () => panelFetch<{ cache: IndexCachePayload | null }>("/api/index-cache"),
  setIndexCache: (cache: IndexCachePayload) =>
    panelFetch<{ ok: boolean }>("/api/index-cache", {
      method: "POST",
      body: JSON.stringify(cache),
    }),
};

/** 官方件 / 社区件的安装请求怎么拼（两种口径不同，但出口一样） */
export function installRequestFor(entry: WorkshopEntry): InstallRequest {
  if (entry.official) {
    return { id: entry.id, kind: "official", url: entry.download ?? undefined };
  }
  // 目录名拿不到 = 清单的 dir 字段不合法（穿越 / 盘符 / 末段非法）。
  // 这里**明确失败**：不静默跳过，也不用 id 兜底造一个目录名 —— 兜底等于把上游的
  // 异常吞掉，用户看到的会是「装上了但名字不对」的怪状态。
  const dir = communityDirFor(entry);
  if (dir === null) throw new BadRegistryDirError();
  return {
    id: entry.id,
    kind: "community",
    dir,
    permissions: entry.permissions ?? [],
    files: (entry.files ?? []).map((f) => ({
      path: f.path,
      sha256: f.sha256,
      url: f.url,
      size: f.size,
    })),
  };
}

/**
 * 失焦守位（见 `panelApi.openUrl` 的说明）。
 *
 * 面板是「软件自己引发的失焦」不该被当成用户离开的时刻：置位并挂一个 60 秒兜底，
 * `releaseBlurGuard()` 在窗口重新拿到焦点时清掉。
 */
let blurGuardTimer: number | undefined;

export function holdBlurGuard(): Promise<void> {
  if (blurGuardTimer !== undefined) window.clearTimeout(blurGuardTimer);
  blurGuardTimer = window.setTimeout(() => {
    blurGuardTimer = undefined;
    void panelApi.setBlurGuard(false).catch(() => {});
  }, 60_000);
  return panelApi
    .setBlurGuard(true)
    .then(() => undefined)
    .catch(() => undefined);
}

export function releaseBlurGuard(): void {
  if (blurGuardTimer !== undefined) {
    window.clearTimeout(blurGuardTimer);
    blurGuardTimer = undefined;
  }
  void panelApi.setBlurGuard(false).catch(() => {});
}
