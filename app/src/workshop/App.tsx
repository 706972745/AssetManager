/**
 * 插件中心面板（AM-0042 · M3）。
 *
 * 面板是**独立产物**（`workshop.html` + `assets/`）：由主程序装到 `<data>/workshop/`，
 * 通过本机回环服务（`127.0.0.1` + 一次性会话 key）与主程序说话，**一条 IPC 都不调**
 * （面板窗口的 label 命中 `plugin-*`，`ipc_guard` 对它恒拒 —— 这是预期，不是 bug）。
 *
 * 三条口径：
 * 1. **自己的 i18n / 自己的 CSS**（本目录内，不 import 主包任何模块）；
 * 2. **不碰文件系统**：安装 / 卸载 / 开外链 / 读写清单缓存全走 `api.ts` 的回环请求；
 * 3. **错误分层**（design §8 第 7 条）：401 → 整页「会话已失效」（本地化，**不显示服务端原文**）；
 *    其它失败 → 本地化标题 + 服务端原文只当 `detail` 附在后面。
 *
 * 首屏顺序（design §6.4，别改）：先读 `/api/index-cache` → 有缓存立刻渲染 → 并行
 * `panelApi.plugins()` 与 `fetchIndexText()`（网络清单成功 → 回写缓存）。
 */
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import {
  AlertTriangle,
  ArrowUpCircle,
  Check,
  CircleHelp,
  Download,
  Puzzle,
  RefreshCw,
  Search,
  Trash2,
  Upload,
  X,
} from "lucide-react";
import {
  applyWorkshopFilters,
  communityDirFor,
  hasUpdate,
  humanBytes,
  meetsMinAppVersion,
  parseWorkshopIndex,
  parseWorkshopIndexStrict,
  type WorkshopEntry,
  type WorkshopIndex,
  type WorkshopKindFilter,
  type WorkshopStatusFilter,
} from "./registry";
import { shouldAutoRefresh } from "./refreshBackoff";
import {
  BadRegistryDirError,
  PanelSessionExpired,
  fetchIndexText,
  installRequestFor,
  panelApi,
  probePluginDir,
  type InstalledPlugin,
  type PanelRuntimes,
} from "./api";
import { getPanelLocale, t } from "./i18n";
import { UploadDialog } from "./UploadDialog";
import { probePluginDirApi } from "./upload";
import { dropTakedown, pendingCount, readStore } from "./submissions";

/** `generatedAt`（UTC 字符串）→ ms；解析不出来就当没有，回落本机拉取时间（老数据不白屏） */
function manifestTime(iso: string | null | undefined): number | null {
  if (!iso) return null;
  const ms = Date.parse(iso);
  return Number.isFinite(ms) ? ms : null;
}

/**
 * 「更新于」显示的是**清单自身的生成时间**（`generatedAt`），不是本机拉取时间（AM-0051 对齐 FontManager）。
 *
 * 为什么：清单的 `generatedAt` 由仓库里的聚合脚本写，聚合要等 `chore(index):` PR 落地；
 * 只拿本机拉取时间上屏，永远是「刚刚」，等于把「清单陈旧」藏起来 —— 用户看到「刚刚更新」却装到 404。
 * 拿不到 `generatedAt`（老缓存 / 坏数据）才回落 `fetchedAt`，且不许报错。
 * 1 分钟内说「刚刚更新」，否则刚点完刷新就显示「1 分钟前更新」会让人以为按钮没反应。
 */
function fmtAgo(iso: string | null | undefined, fetchedAt: number): string {
  const secs = Math.max(0, Math.floor((Date.now() - (manifestTime(iso) ?? fetchedAt)) / 1000));
  if (secs < 45) return t("updatedJustNow");
  if (secs < 3600) return t("updatedMinutes", { count: Math.max(1, Math.floor(secs / 60)) });
  if (secs < 86400) return t("updatedHours", { count: Math.floor(secs / 3600) });
  return t("updatedDays", { count: Math.floor(secs / 86400) });
}

/** 主动提示条的存活时长 */
const TOAST_MS = 4200;
/** 清单超过这个时长没被重算 → 在「更新于」后提示「上游还没重算清单」（30 分钟；对齐 FontManager） */
const STALE_HINT_MS = 30 * 60_000;
/** 面板一直开着时的兜底刷新间隔（5 分钟；与 FontManager 一致） */
const IDLE_REFRESH_MS = 5 * 60_000;
/** 引导横幅的「知道了」记忆键（面板每次打开 origin 都不同 —— 这只是同一次打开内的记忆，
 *  真正要跨窗口记住的是 `workshopTourDone`，那份在主程序 prefs 里） */
const BANNER_KEY = "am.workshop.bannerAck";

interface Toast {
  text: string;
  detail?: string;
  err: boolean;
}

/* ── 下架本地先藏（AM-0050）：清单重算前先把已提交下架的条目藏起来 ─────────── */

const REMOVED_KEY = "assetmanager.workshop.removed.v1";
/** 下架宽限期：超过它目录还在仓库里 = 这次没生效，把条目放回列表并提示 */
const REMOVED_TTL_MS = 30 * 60_000;

function readRemoved(): Record<string, number> {
  try {
    const v = JSON.parse(localStorage.getItem(REMOVED_KEY) ?? "{}") as Record<string, number>;
    const now = Date.now();
    const out: Record<string, number> = {};
    for (const [id, ts] of Object.entries(v ?? {})) {
      if (typeof ts === "number" && now - ts < REMOVED_TTL_MS) out[id] = ts;
    }
    return out;
  } catch {
    return {};
  }
}

function saveRemoved(map: Record<string, number>) {
  try {
    localStorage.setItem(REMOVED_KEY, JSON.stringify(map));
  } catch {
    // 写不进去只影响「重开面板后还藏不藏」，不影响本次
  }
}

/**
 * 「宽限期到了、raw 探测还说目录在」→ 再问一次 GitHub API 才敢把它放回列表。
 *
 * raw 那条链路常被 hosts 指到本地加速器（忽略查询串照缓存回 200），据此放回列表
 * 就会出现「下架了，过一会儿又能点下架」。API 的 contents 端点不做缓存，404 才算没了；
 * 问不到（限流/断网）就维持隐藏。
 */
async function stillInRepo(
  ids: string[],
  dirOf: (id: string) => string | null,
): Promise<string[]> {
  const out: string[] = [];
  for (const id of ids) {
    const dir = dirOf(id);
    if (!dir) continue;
    try {
      if (!(await probePluginDirApi(dir))) out.push(id);
    } catch {
      // 限流 / 断网：宁可继续藏着，也别把用户已经下架的东西放回来
    }
  }
  return out;
}

export function WorkshopPanel() {
  /** 清单（缓存 / 网络） */
  const [index, setIndex] = useState<WorkshopIndex | null>(null);
  /** 这份清单是什么时候拉到的（ms） */
  const [fetchedAt, setFetchedAt] = useState<number | null>(null);
  /** 清单自身的生成时间（ms，来自 `generatedAt`）；null = 没有/解析不出 → 回落 fetchedAt */
  const [generatedAt, setGeneratedAt] = useState<number | null>(null);
  /** 已装集合（`/api/plugins`；没拿到之前**不显示**「已安装」徽标 —— 不猜） */
  const [installed, setInstalled] = useState<InstalledPlugin[] | null>(null);
  const [runtimes, setRuntimes] = useState<PanelRuntimes>({ python: false, node: false });
  const [appVersion, setAppVersion] = useState("");
  /** 首屏加载中（还没拿到任何清单） */
  const [loading, setLoading] = useState(true);
  /** 刷新中（已有清单，用户点了刷新） */
  const [refreshing, setRefreshing] = useState(false);
  /** 首屏错误（只在「一份清单都没有」时整页显示；有缓存时只当行内提示） */
  const [error, setError] = useState<string | null>(null);
  /** 会话失效（401）：整页本地化提示，**不显示服务端中文原文** */
  const [sessionDead, setSessionDead] = useState(false);
  const [query, setQuery] = useState("");
  const [kind, setKind] = useState<WorkshopKindFilter>("all");
  const [status, setStatus] = useState<WorkshopStatusFilter>("all");
  const [runtimeOnly, setRuntimeOnly] = useState(false);
  const [detailId, setDetailId] = useState<string | null>(null);
  const [busy, setBusy] = useState<{ id: string; what: "install" | "uninstall" | "update" } | null>(null);
  /** 首次导览（-1 = 不显示）。状态在主程序 prefs 里（`tourDone`），不在面板的 localStorage */
  const [tourStep, setTourStep] = useState(-1);
  /** 上传弹窗（AM-0048 · M4 + AM-0050 下架）：面板里直接完成，不跳网页 */
  const [uploadOpen, setUploadOpen] = useState(false);
  /**
   * 本机已知「刚下架、清单还没重算」的插件（id → 提交时间）。
   *
   * 下架是作者点一下就生效的，但 `by-app/am.json` 要等仓库里的聚合脚本重算
   * （实测 10 秒到 2 分半），这中间中心里还挂着那个插件。既然面板**确定**这次提交
   * 成功了，就先在本地把它藏掉，等新清单确认它真的没了再把标记清掉。
   */
  const [removed, setRemoved] = useState<Record<string, number>>(() => {
    const base = readRemoved();
    // 持久的下架记录也参与「先藏起来」：同一窗口里重开弹窗、重渲染都必须还认得它，
    // 否则灰条会变回「可以下架」。
    for (const rec of readStore().takedowns) {
      if (base[rec.id] === undefined) base[rec.id] = rec.at;
    }
    return base;
  });
  /**
   * 「我提交了、但还没落地」的条数（上传等合并 + 下架等生效）—— 只影响一件事：
   * **要不要持续强拉清单**（有未落地动作时每 15 秒拉一次）。
   */
  const [subsVersion, setSubsVersion] = useState(0);
  const pendingSubs = useMemo(() => pendingCount(), [subsVersion]);
  const onSubsChanged = useCallback(() => setSubsVersion((n) => n + 1), []);
  const [toast, setToast] = useState<Toast | null>(null);
  const [bannerSeen, setBannerSeen] = useState(() => {
    try {
      return localStorage.getItem(BANNER_KEY) === "1";
    } catch {
      return false;
    }
  });

  const alive = useRef(true);
  const toastTimer = useRef<number | null>(null);
  const tourInit = useRef(false);
  /**
   * 上一次拉清单失败的时间（ms；0 = 没失败过或已恢复）。兜底刷新靠它退避：
   * 只记布尔（有 error 就跳过）会让一次断网把自动刷新永久打死；记时间则退避期一过就再试，成功自愈。
   */
  const lastFailAt = useRef(0);

  useEffect(() => {
    alive.current = true;
    return () => {
      alive.current = false;
      if (toastTimer.current !== null) window.clearTimeout(toastTimer.current);
    };
  }, []);

  const showToast = useCallback((text: string, err = false, detailText?: string) => {
    setToast({ text, err, detail: detailText });
    if (toastTimer.current !== null) window.clearTimeout(toastTimer.current);
    toastTimer.current = window.setTimeout(() => {
      toastTimer.current = null;
      if (alive.current) setToast(null);
    }, TOAST_MS);
  }, []);

  /** 已装清单 + 解释器探活 + 主程序版本 + 首次导览是否看过（主程序侧查） */
  const loadPlugins = useCallback(async () => {
    try {
      const res = await panelApi.plugins();
      if (!alive.current) return;
      setInstalled(res.plugins ?? []);
      setRuntimes(res.runtimes ?? { python: false, node: false });
      setAppVersion(res.appVersion ?? "");
      // 首次导览：只在第一次拿到状态时决定（之后手动「重看」不受影响）
      if (!tourInit.current) {
        tourInit.current = true;
        if (res.tourDone !== true) setTourStep(0);
      }
    } catch (e) {
      if (e instanceof PanelSessionExpired) {
        if (alive.current) setSessionDead(true);
        return;
      }
      // 已装集合拿不到不致命：清单照看，只是「已安装」徽标先不显示（不猜）
      if (alive.current) setInstalled(null);
    }
  }, []);

  /** 拉清单。`fresh` = 用户点了刷新（绕开 raw 的 5 分钟缓存） */
  const loadIndex = useCallback(async (fresh: boolean) => {
    if (fresh) setRefreshing(true);
    else setLoading(true);
    setError(null);
    try {
      const text = await fetchIndexText({ fresh });
      const parsed = parseWorkshopIndexStrict(text);
      if (!alive.current) return;
      const now = Date.now();
      setIndex(parsed);
      setFetchedAt(now);
      setGeneratedAt(manifestTime(parsed.generatedAt));
      // 这一拍成功：清掉失败时间，兜底刷新回到正常节拍（自愈）
      lastFailAt.current = 0;
      // 回写主程序的清单缓存（跨窗口 / 跨重启）：失败不影响本次显示
      let raw: unknown = null;
      try {
        raw = JSON.parse(text);
      } catch {
        raw = null;
      }
      if (raw !== null) void panelApi.setIndexCache({ fetchedAt: now, index: raw }).catch(() => {});
    } catch (e) {
      if (e instanceof PanelSessionExpired) {
        if (alive.current) setSessionDead(true);
        return;
      }
      lastFailAt.current = Date.now();
      if (alive.current) {
        setError(
          e instanceof BadRegistryDirError ? t("badDir") : e instanceof Error ? e.message : String(e),
        );
      }
    } finally {
      if (alive.current) {
        setLoading(false);
        setRefreshing(false);
      }
    }
  }, []);

  /* 首屏：缓存优先 → 立刻渲染 → 并行拉已装集合与网络清单 */
  useEffect(() => {
    let live = true;
    void (async () => {
      let hadCache = false;
      try {
        const r = await panelApi.getIndexCache();
        const c = r.cache;
        if (live && c && typeof c.fetchedAt === "number" && c.index != null) {
          const parsed = parseWorkshopIndex(c.index);
          if (parsed.entries.length > 0) {
            setIndex(parsed);
            setFetchedAt(c.fetchedAt);
            const g = (c.index as { generatedAt?: unknown } | null)?.generatedAt;
            setGeneratedAt(manifestTime(typeof g === "string" ? g : null));
            hadCache = true;
          }
        }
      } catch (e) {
        if (e instanceof PanelSessionExpired) {
          if (live) setSessionDead(true);
          return;
        }
        // 读不到缓存（老主程序没有这个端点 / 文件坏了）：照走网络
      }
      if (!live) return;
      if (hadCache) setLoading(false);
      void loadPlugins();
      void loadIndex(hadCache);
    })();
    return () => {
      live = false;
    };
  }, [loadIndex, loadPlugins]);

  /* Esc 关详情弹层（导览开着时先关导览） */
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== "Escape") return;
      if (tourStep >= 0) return; // 导览有自己的按钮（跳过），别被 Esc 顺手关掉
      if (detailId) setDetailId(null);
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [detailId, tourStep]);

  const installedIds = useMemo(() => new Set((installed ?? []).map((p) => p.id)), [installed]);
  const installedVersions = useMemo(
    () => new Map((installed ?? []).map((p) => [p.id, p.version])),
    [installed],
  );

  /**
   * 下架提交成功 → 立刻从中心里藏掉（不等聚合脚本重算）。
   * 详情层正开着这一条的话一并关掉，否则会看到「详情还在、列表没了」。
   */
  const markRemoved = useCallback((id: string) => {
    setRemoved((prev) => {
      if (prev[id] !== undefined) return prev;
      const next = { ...prev, [id]: Date.now() };
      saveRemoved(next);
      return next;
    });
    setDetailId((cur) => (cur === id ? null : cur));
  }, []);

  /** 只认「有哪些 id」，避免每次 tick 都把定时器重置一遍 */
  const removedKey = useMemo(() => Object.keys(removed).sort().join(","), [removed]);
  const entriesRef = useRef<WorkshopEntry[]>([]);
  entriesRef.current = index?.entries ?? [];
  const removedRef = useRef(removed);
  removedRef.current = removed;

  /**
   * 盯着「到底删掉了没有」，直到确认：
   * 1. **目录探测为准**（raw 404 = 真没了）—— 清单要等聚合脚本重算；
   * 2. 清单本身也继续定时强拉（聚合完这一行会自然消失）；
   * 3. 宽限期（30 分钟）到点目录还在仓库里 → 说明这次下架**没生效**，
   *    放回列表、撤掉持久记录并提示（`takedownFailed`）。
   */
  useEffect(() => {
    if (!removedKey) return;
    let alive = true;
    /** 已确认目录没了的 id：保持隐藏（清单迟早跟上），不用再探 */
    const confirmed = new Set<string>();

    const dirOf = (id: string): string | null => {
      const e = entriesRef.current.find((x) => x.id === id);
      return e ? communityDirFor(e) : null;
    };

    const probe = async () => {
      for (const id of Object.keys(removedRef.current)) {
        if (!alive || confirmed.has(id)) continue;
        const dir = dirOf(id);
        if (!dir) continue;
        try {
          if (await probePluginDir(dir)) {
            confirmed.add(id);
            // 一次探一个就够：探测是串行的，别把并行请求打满
            return;
          }
        } catch {
          // 网络抖动 / 加速器抽风：下一轮再试
        }
      }
    };

    const firstProbe = window.setTimeout(() => void probe(), 4_000);
    const probeTimer = window.setInterval(() => void probe(), 8_000);
    const firstLoad = window.setTimeout(() => {
      if (alive) void loadIndex(true);
    }, 12_000);
    const loadTimer = window.setInterval(() => {
      if (alive) void loadIndex(true);
    }, 20_000);

    const giveUp = window.setTimeout(() => {
      window.clearTimeout(firstProbe);
      window.clearInterval(probeTimer);
      window.clearTimeout(firstLoad);
      window.clearInterval(loadTimer);
      void (async () => {
        const stillThere: string[] = [];
        for (const id of Object.keys(removedRef.current)) {
          if (confirmed.has(id)) continue;
          const dir = dirOf(id);
          if (!dir) continue;
          try {
            if (!(await probePluginDir(dir))) stillThere.push(id);
          } catch {
            // 探不到就维持现状（宁可继续藏着）
          }
        }
        if (!alive || !stillThere.length) return;
        // 只有 GitHub API 能避开本地加速器的缓存（见 stillInRepo）
        const reallyThere = await stillInRepo(stillThere, dirOf);
        if (!alive || !reallyThere.length) return;
        const next = { ...removedRef.current };
        for (const id of reallyThere) delete next[id];
        saveRemoved(next);
        setRemoved(next);
        // 真没删掉：持久记录也要撤，否则弹窗里永远是灰条
        for (const id of reallyThere) {
          const dir = dirOf(id);
          if (dir) dropTakedown(dir);
        }
        showToast(t("takedownFailed"), true);
      })();
    }, 180_000);

    return () => {
      alive = false;
      window.clearTimeout(firstProbe);
      window.clearInterval(probeTimer);
      window.clearTimeout(firstLoad);
      window.clearInterval(loadTimer);
      window.clearTimeout(giveUp);
    };
  }, [removedKey, loadIndex, showToast]);

  /**
   * 有「已经提交、还没落地」的动作（等合并的 PR / 等生效的下架）时，每 15 秒强拉一次清单：
   * PR 合并 / 下架生效后中心里就能自己反映出来，不用用户手动点刷新。
   * 只在弹窗开着时轮询：关掉弹窗后，等清单一变，弹窗下次打开也会重新读盘。
   */
  useEffect(() => {
    if (!uploadOpen || pendingSubs === 0) return;
    const timer = window.setInterval(() => void loadIndex(true), 15_000);
    return () => window.clearInterval(timer);
  }, [uploadOpen, pendingSubs, loadIndex]);

  /**
   * 面板**一直开着**时的兜底刷新（5 分钟；对齐 FontManager「面板不会自动更新最新插件信息」的修复）：
   * ① 只在可见时拉（失焦隐藏时不空转）；② 有更密的 pending 15 秒轮询时不叠加；
   * ③ 失败后退避 15 分钟再试一次（`shouldAutoRefresh`）—— 一次断网不会把自动刷新永久打死。
   */
  useEffect(() => {
    if (uploadOpen && pendingSubs > 0) return;
    const timer = window.setInterval(() => {
      if (document.visibilityState !== "visible") return;
      if (!shouldAutoRefresh(Date.now(), lastFailAt.current, error !== null)) return;
      void loadIndex(true);
    }, IDLE_REFRESH_MS);
    return () => window.clearInterval(timer);
  }, [uploadOpen, pendingSubs, error, loadIndex]);

  /** 已经确认下架、只是清单还没重算的那些先藏掉 */
  const liveEntries = useMemo(() => {
    if (!index) return [];
    return Object.keys(removed).length
      ? index.entries.filter((e) => removed[e.id] === undefined)
      : index.entries;
  }, [index, removed]);

  const visible = useMemo(() => {
    if (!index) return [];
    return applyWorkshopFilters(liveEntries, {
      query,
      kind,
      status,
      runtimeOnly,
      installedIds,
      installedVersions,
    });
  }, [index, liveEntries, query, kind, status, runtimeOnly, installedIds, installedVersions]);

  const detail = useMemo(
    () =>
      detailId && index && removed[detailId] === undefined
        ? index.entries.find((e) => e.id === detailId) ?? null
        : null,
    [detailId, index, removed],
  );
  /** 这个条目能不能更新；能则返回清单版本，不能返回 null */
  const updateTarget = useCallback(
    (entry: WorkshopEntry): string | null =>
      hasUpdate(entry.version, installedVersions.get(entry.id)) ? entry.version : null,
    [installedVersions],
  );

  const runtimeReady = useCallback(
    (r: WorkshopEntry["runtime"]): boolean => {
      if (!r) return true;
      return r === "python" ? runtimes.python : runtimes.node;
    },
    [runtimes],
  );

  /** 权限名 → 人话；字典里没有这条（主程序将来新增了权限）就退回显示原始权限名
   *  —— 不显示 `perm.read:xxx` 这种鬼东西。键名与 `src-tauri/src/perms.rs` 19 项逐字相同。 */
  const permText = useCallback((p: string) => {
    const key = `perm.${p}`;
    const text = t(`perm.${p}`);
    return text === key ? p : text;
  }, []);

  /** 安装 / 更新走同一条路（后端都是「把包装进插件目录」），差别只在提示语 */
  const doInstall = async (entry: WorkshopEntry, mode: "install" | "update") => {
    if (busy) return;
    setBusy({ id: entry.id, what: mode });
    try {
      await panelApi.install(installRequestFor(entry));
      await loadPlugins();
      showToast(
        t("installedToast", { name: entry.name, version: entry.version }),
        false,
        mode === "install" ? t("installedHint") : undefined,
      );
    } catch (e) {
      if (e instanceof PanelSessionExpired) {
        setSessionDead(true);
        return;
      }
      const detailText = e instanceof Error ? e.message : String(e);
      const failTitle = mode === "update" ? t("updateFailed") : t("installFailed");
      if (e instanceof BadRegistryDirError) {
        // 清单的目录字段不合法：本地化标题 + 原文当 detail（原文是面板自己的中文，可读）
        showToast(t("badDir"), true, detailText);
      } else if (/sha256/.test(detailText)) {
        // 校验值对不上 = 清单刚更新过、面板手里还是旧清单
        showToast(t("staleRegistry"), true, detailText);
      } else {
        showToast(failTitle, true, detailText);
      }
    } finally {
      if (alive.current) setBusy(null);
    }
  };

  const doUninstall = async (entry: WorkshopEntry) => {
    if (busy) return;
    setBusy({ id: entry.id, what: "uninstall" });
    try {
      await panelApi.uninstall(entry.id);
      await loadPlugins();
      showToast(t("uninstalledToast", { name: entry.name }));
    } catch (e) {
      if (e instanceof PanelSessionExpired) {
        setSessionDead(true);
        return;
      }
      showToast(t("uninstallFailed"), true, e instanceof Error ? e.message : String(e));
    } finally {
      if (alive.current) setBusy(null);
    }
  };

  const endTour = () => {
    setTourStep(-1);
    // 写失败不影响本次关闭：下次打开顶多再讲一遍
    void panelApi.markTourDone().catch(() => {});
  };

  const dismissBanner = () => {
    try {
      localStorage.setItem(BANNER_KEY, "1");
    } catch {
      // 写不进去就本次会话有效（多看一眼没坏处）
    }
    setBannerSeen(true);
  };

  /* ── 整页三态：会话失效 → 错误 → 加载（都在还没有可看内容时） ────────── */

  if (sessionDead) {
    return (
      <div className="ws-view">
        <div className="ws-empty">
          <span className="ws-empty-tile">
            <AlertTriangle size={26} strokeWidth={1.5} />
          </span>
          <h2>{t("title")}</h2>
          <p className="ws-mono">{t("sessionExpired")}</p>
        </div>
      </div>
    );
  }

  if (error && !index) {
    return (
      <div className="ws-view">
        <div className="ws-empty">
          <span className="ws-empty-tile">
            <Puzzle size={26} strokeWidth={1.5} />
          </span>
          <h2>{t("errorTitle")}</h2>
          <p>{t("errorBody")}</p>
          <p className="ws-mono ws-notice">{error}</p>
          <button className="ws-cta" onClick={() => void loadIndex(true)}>
            <RefreshCw size={14} strokeWidth={1.5} /> {t("errorRetry")}
          </button>
        </div>
      </div>
    );
  }

  if (loading && !index) {
    return (
      <div className="ws-view">
        <div className="ws-empty">
          <span className="ws-empty-tile">
            <Puzzle size={26} strokeWidth={1.5} />
          </span>
          <h2>{t("loadingTitle")}</h2>
          <p>{t("loadingBody")}</p>
        </div>
      </div>
    );
  }

  return (
    <div className="ws-view">
      {/* 页头：面板是独立窗口，得自己说清「这是什么」。 */}
      <header className="ws-head">
        <Puzzle size={13} strokeWidth={1.5} className="ws-head-icon" />
        <h1 className="ws-head-title">{t("title")}</h1>
        <span className="ws-spacer" />
        {/* 上传插件（AM-0048 · M4）：全流程在面板内完成（弹窗），不跳网页。
            放在这里是因为它是**作用于整个中心**的动作，和刷新 / 帮助同级。 */}
        <button className="ws-upload-btn" onClick={() => setUploadOpen(true)}>
          <Upload size={13} strokeWidth={1.5} />
          {t("upload")}
        </button>
        <button
          className="ws-head-help"
          onClick={() => setTourStep(0)}
          aria-label={t("tourReplay")}
          title={t("tourReplay")}
        >
          <CircleHelp size={13} strokeWidth={1.5} />
        </button>
      </header>

      <div className="ws-bar">
        <div className="ws-search">
          <Search size={14} strokeWidth={1.5} className="ws-search-icon" />
          <input
            className="ws-search-input"
            type="text"
            value={query}
            placeholder={t("searchPlaceholder")}
            onChange={(e) => setQuery(e.target.value)}
            aria-label={t("searchPlaceholder")}
          />
          {query && (
            <button className="ws-clear" onClick={() => setQuery("")} aria-label={t("filter.all")}>
              <X size={12} strokeWidth={2} />
            </button>
          )}
        </div>

        {/* 状态筛选：全部 / 已安装 / 有更新 */}
        <div className="ws-chips" role="group" aria-label={t("filter.all")}>
          <button
            className={`ws-chip${status === "all" ? " ws-chip-on" : ""}`}
            aria-pressed={status === "all"}
            onClick={() => setStatus("all")}
          >
            {t("filter.all")}
          </button>
          <button
            className={`ws-chip${status === "installed" ? " ws-chip-on" : ""}`}
            aria-pressed={status === "installed"}
            onClick={() => setStatus("installed")}
          >
            {t("filter.installed")}
          </button>
          <button
            className={`ws-chip${status === "updatable" ? " ws-chip-on" : ""}`}
            aria-pressed={status === "updatable"}
            onClick={() => setStatus("updatable")}
          >
            {t("filter.updatable")}
          </button>
        </div>

        {/* 来源筛选：不限 / 官方 / 社区 */}
        <div className="ws-chips" role="group" aria-label={t("kind.all")}>
          <button
            className={`ws-chip${kind === "all" ? " ws-chip-on" : ""}`}
            aria-pressed={kind === "all"}
            onClick={() => setKind("all")}
          >
            {t("kind.all")}
          </button>
          <button
            className={`ws-chip${kind === "official" ? " ws-chip-on" : ""}`}
            aria-pressed={kind === "official"}
            onClick={() => setKind("official")}
          >
            {t("kind.official")}
          </button>
          <button
            className={`ws-chip${kind === "community" ? " ws-chip-on" : ""}`}
            aria-pressed={kind === "community"}
            onClick={() => setKind("community")}
          >
            {t("kind.community")}
          </button>
        </div>

        <label className="ws-toggle" title={t("runtimeOnlyHint")}>
          <input
            type="checkbox"
            checked={runtimeOnly}
            onChange={(e) => setRuntimeOnly(e.target.checked)}
          />
          <span>{t("runtimeOnly")}</span>
        </label>
      </div>

      <div className="ws-meta">
        <span className="ws-tabular">{t("count", { count: visible.length })}</span>
        {fetchedAt !== null && (
          <span>· {fmtAgo(index?.generatedAt ?? null, fetchedAt)}</span>
        )}
        {/* 清单陈旧要看得见：聚合卡在 chore(index) PR 上时界面不该装没事 */}
        {generatedAt !== null && Date.now() - generatedAt > STALE_HINT_MS && (
          <span className="ws-notice">{t("updatedStaleHint")}</span>
        )}
        <button className="ws-refresh" onClick={() => void loadIndex(true)} disabled={refreshing}>
          <RefreshCw size={13} strokeWidth={1.5} className={refreshing ? "ws-spin" : undefined} />
          {refreshing ? t("refreshing") : t("refresh")}
        </button>
        {/* 有缓存时刷新失败：不整页盖掉，只在信息行里说一句（内容还能看） */}
        {error && index && <span className="ws-notice">{error}</span>}
      </div>

      {!bannerSeen && (
        <div className="ws-banner" role="note">
          <span className="ws-banner-text">{t("banner")}</span>
          <button
            className="ws-banner-close"
            onClick={dismissBanner}
            aria-label={t("bannerDismiss")}
            title={t("bannerDismiss")}
          >
            <X size={13} strokeWidth={2} />
          </button>
        </div>
      )}

      {visible.length === 0 ? (
        <div className="ws-empty">
          <h2>{t("emptyTitle")}</h2>
          <p>{t("emptyBody")}</p>
        </div>
      ) : (
        <div className="ws-grid">
          {visible.map((entry) => (
            <WsCard
              key={entry.id}
              entry={entry}
              installed={installed !== null && installedIds.has(entry.id)}
              updateTo={updateTarget(entry)}
              busy={busy?.id === entry.id}
              onOpen={() => setDetailId(entry.id)}
              onUpdate={() => void doInstall(entry, "update")}
            />
          ))}
        </div>
      )}

      <p className="ws-footer">{t("footer")}</p>

      {/* 详情弹层：权限 / 文件清单 / 安装-更新-卸载 */}
      {detail && (
        <div
          className="ws-backdrop"
          onClick={() => {
            if (!busy) setDetailId(null);
          }}
        >
          <div
            className="ws-detail"
            role="dialog"
            aria-modal="true"
            aria-label={detail.name}
            onClick={(e) => e.stopPropagation()}
          >
            <div className="ws-detail-head">
              <div>
                <h2 className="ws-detail-name">{detail.name}</h2>
                <div className="ws-detail-sub">
                  <span>
                    {detail.official
                      ? t("officialBadge")
                      : detail.author || t("authorAnonymous")}
                  </span>
                  <span>· v{detail.version || "?"}</span>
                  <span>· {detail.runtime ? (detail.runtime === "python" ? "Python" : "Node") : t("runtimeNone")}</span>
                </div>
              </div>
              <button
                className="ws-clear ws-detail-close"
                onClick={() => setDetailId(null)}
                aria-label={t("detail.close")}
                title={t("detail.close")}
              >
                <X size={14} strokeWidth={2} />
              </button>
            </div>

            {/* 内容区单独滚动：头尾固定，长插件的按钮不会被裁掉 */}
            <div className="ws-detail-body">
              {detail.detail && <p className="ws-detail-desc">{detail.detail}</p>}

              {!runtimeReady(detail.runtime) && (
                <p className="ws-runtime-note">
                  {t("runtimeMissing", {
                    runtime: detail.runtime === "python" ? "Python" : "Node",
                  })}
                </p>
              )}
              {appVersion && !meetsMinAppVersion(appVersion, detail.minAppVersion) && (
                <p className="ws-runtime-note">
                  {t("minApp", { version: detail.minAppVersion ?? "" })}
                </p>
              )}

              {detail.permissions.length > 0 ? (
                <div className="ws-section">
                  <span className="ws-section-label">{t("detail.permissions")}</span>
                  <ul className="ws-perms">
                    {detail.permissions.map((p) => (
                      <li key={p} className="ws-perm-row">
                        <code className="ws-perm-name">{p}</code>
                        <span className="ws-perm-desc">{permText(p)}</span>
                      </li>
                    ))}
                  </ul>
                </div>
              ) : (
                <p className="ws-perm-none">{t("detail.noPermissions")}</p>
              )}

              {!detail.official && detail.files && detail.files.length > 0 && (
                <div className="ws-section">
                  <span className="ws-section-label">{t("detail.files")}</span>
                  <ul className="ws-files">
                    {detail.files.map((f) => (
                      <li key={f.path}>
                        <span className="ws-mono ws-file-name">{f.path}</span>
                        <span className="ws-file-size">{humanBytes(f.size) ?? ""}</span>
                      </li>
                    ))}
                  </ul>
                </div>
              )}
            </div>

            <div className="ws-detail-foot">
              <span className="ws-mono ws-source">
                {detail.official
                  ? t("sourceOfficial")
                  : t("sourceCommunity", { author: detail.author || t("authorAnonymous") })}
              </span>
              <div className="ws-actions">
                {installed !== null && installedIds.has(detail.id) && (
                  <button
                    className="ws-btn ws-btn-ghost"
                    onClick={() => void doUninstall(detail)}
                    disabled={!!busy}
                  >
                    {busy?.id === detail.id && busy.what === "uninstall" ? (
                      <RefreshCw size={14} strokeWidth={1.5} className="ws-spin" />
                    ) : (
                      <Trash2 size={14} strokeWidth={1.5} />
                    )}
                    {busy?.id === detail.id && busy.what === "uninstall"
                      ? t("uninstalling")
                      : t("uninstall")}
                  </button>
                )}
                {/* 没装 → 安装；装了但清单更新 → 更新；已是最新 → 只提示，不给按钮 */}
                {installed !== null && !installedIds.has(detail.id) && (
                  <button
                    className="ws-btn ws-btn-primary"
                    onClick={() => void doInstall(detail, "install")}
                    disabled={!!busy}
                  >
                    {busy?.id === detail.id && busy.what === "install" ? (
                      <>
                        <RefreshCw size={14} strokeWidth={1.5} className="ws-spin" />
                        {t("installing")}
                      </>
                    ) : (
                      <>
                        <Download size={14} strokeWidth={1.5} />
                        {t("install")}
                      </>
                    )}
                  </button>
                )}
                {installed !== null &&
                  installedIds.has(detail.id) &&
                  updateTarget(detail) && (
                    <button
                      className="ws-btn ws-btn-primary"
                      onClick={() => void doInstall(detail, "update")}
                      disabled={!!busy}
                      title={t("updateTo", { version: updateTarget(detail) ?? "" })}
                    >
                      {busy?.id === detail.id && busy.what === "update" ? (
                        <>
                          <RefreshCw size={14} strokeWidth={1.5} className="ws-spin" />
                          {t("installing")}
                        </>
                      ) : (
                        <>
                          <ArrowUpCircle size={14} strokeWidth={1.5} />
                          {t("update")}
                        </>
                      )}
                    </button>
                  )}
                {installed !== null &&
                  installedIds.has(detail.id) &&
                  !updateTarget(detail) && (
                    <span className="ws-uptodate">
                      <Check size={12} strokeWidth={2} /> {t("upToDate")}
                    </span>
                  )}
              </div>
            </div>
          </div>
        </div>
      )}

      {/* 上传弹窗（AM-0048 · M4）：连账号 → 选文件夹 / zip → 填清单 → 提交 PR，全在面板内 */}
      {uploadOpen && (
        <UploadDialog
          t={t}
          locale={getPanelLocale()}
          entries={index?.entries ?? []}
          removedIds={Object.keys(removed)}
          onRemoved={markRemoved}
          onRefresh={() => void loadIndex(true)}
          onChanged={onSubsChanged}
          onClose={() => setUploadOpen(false)}
        />
      )}

      {/* 首次导览（3 步）：讲清「这里能装 / 装完要自己开 / 有更新会亮」 */}
      {tourStep >= 0 && (
        <div className="ws-tour-mask">
          <div
            className="ws-tour"
            role="dialog"
            aria-modal="true"
            aria-label={tourStep === 0 ? t("tour1Title") : tourStep === 1 ? t("tour2Title") : t("tour3Title")}
            onClick={(e) => e.stopPropagation()}
          >
            <div className="ws-tour-head">
              <span className="ws-tour-count">
                {tourStep + 1} / 3
              </span>
              <button
                className="ws-clear ws-detail-close"
                onClick={endTour}
                aria-label={t("tourSkip")}
                title={t("tourSkip")}
              >
                <X size={13} strokeWidth={2} />
              </button>
            </div>
            <h3 className="ws-tour-title">
              {tourStep === 0 ? t("tour1Title") : tourStep === 1 ? t("tour2Title") : t("tour3Title")}
            </h3>
            <p className="ws-tour-body">
              {tourStep === 0 ? t("tour1Body") : tourStep === 1 ? t("tour2Body") : t("tour3Body")}
            </p>
            <div className="ws-tour-actions">
              <button className="ws-btn ws-btn-ghost" onClick={endTour}>
                {t("tourSkip")}
              </button>
              <span className="ws-spacer" />
              {tourStep > 0 && (
                <button className="ws-btn ws-btn-ghost" onClick={() => setTourStep(tourStep - 1)}>
                  {t("tourPrev")}
                </button>
              )}
              <button
                className="ws-btn ws-btn-primary"
                onClick={() => (tourStep < 2 ? setTourStep(tourStep + 1) : endTour())}
              >
                {tourStep < 2 ? t("tourNext") : t("tourDone")}
              </button>
            </div>
          </div>
        </div>
      )}

      {/* 动作结果提示条：本地化标题 + 可选 detail（服务端原文只在这里、只作次要行） */}
      {toast && (
        <div className={`ws-toast${toast.err ? " ws-toast-err" : ""}`} role="status">
          <div className="ws-toast-text">{toast.text}</div>
          {toast.detail && <div className="ws-toast-detail ws-mono">{toast.detail}</div>}
        </div>
      )}
    </div>
  );
}

/** 一张插件卡片 */
function WsCard({
  entry,
  installed,
  updateTo,
  busy,
  onOpen,
  onUpdate,
}: {
  entry: WorkshopEntry;
  installed: boolean;
  /** 可更新的目标版本；null = 不需要更新（没装 / 已是最新 / 判不了） */
  updateTo: string | null;
  busy: boolean;
  onOpen: () => void;
  onUpdate: () => void;
}) {
  const author = entry.author || t("authorAnonymous");
  const sizeText = humanBytes(entry.size);
  return (
    <article
      className="ws-card"
      tabIndex={0}
      role="button"
      aria-label={entry.name}
      onClick={onOpen}
      onKeyDown={(e) => {
        if (e.key === "Enter" || e.key === " ") {
          e.preventDefault();
          e.stopPropagation();
          onOpen();
        }
      }}
    >
      <div className="ws-card-head">
        <span className="ws-card-name">{entry.name}</span>
        <span className="ws-spacer" />
        {entry.official ? (
          <span className="ws-author ws-author-official">{t("officialBadge")}</span>
        ) : (
          <span className="ws-author">{author}</span>
        )}
        {installed && !updateTo && (
          <span className="ws-installed">
            <Check size={10} strokeWidth={2.5} /> {t("installedBadge")}
          </span>
        )}
        {updateTo && (
          <span
            className="ws-installed ws-installed-update"
            title={t("updateTo", { version: updateTo })}
          >
            <ArrowUpCircle size={10} strokeWidth={2.5} /> {t("updateBadge")}
          </span>
        )}
      </div>
      {entry.brief && <p className="ws-card-brief">{entry.brief}</p>}
      <div className="ws-card-foot">
        <span>{entry.version || "?"}</span>
        {sizeText && <span>· {sizeText}</span>}
        {entry.runtime && (
          <span className="ws-runtime-chip">
            {entry.runtime === "python" ? "Python" : "Node"}
          </span>
        )}
        {/* 更新按钮：卡片本身就是按钮（点开详情），这里的点击必须拦住冒泡 */}
        {updateTo && (
          <button
            type="button"
            className="ws-card-update"
            disabled={busy}
            title={t("updateTo", { version: updateTo })}
            onClick={(e) => {
              e.stopPropagation();
              onUpdate();
            }}
            onKeyDown={(e) => e.stopPropagation()}
          >
            {busy ? (
              <RefreshCw size={11} strokeWidth={2} className="ws-spin" />
            ) : (
              <ArrowUpCircle size={11} strokeWidth={2} />
            )}
            {t("update")}
          </button>
        )}
      </div>
    </article>
  );
}
