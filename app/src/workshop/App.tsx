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
  X,
} from "lucide-react";
import {
  applyWorkshopFilters,
  hasUpdate,
  humanBytes,
  parseWorkshopIndex,
  parseWorkshopIndexStrict,
  type WorkshopEntry,
  type WorkshopIndex,
  type WorkshopKindFilter,
  type WorkshopStatusFilter,
} from "./registry";
import {
  BadRegistryDirError,
  PanelSessionExpired,
  fetchIndexText,
  installRequestFor,
  panelApi,
  type InstalledPlugin,
  type PanelRuntimes,
} from "./api";
import { getPanelLocale, t } from "./i18n";

/** 本地时区的「更新于」时间（`updatedAt` 的 `{time}` 位） */
function fmtUpdatedAt(ms: number): string {
  try {
    return new Date(ms).toLocaleString(getPanelLocale(), {
      month: "2-digit",
      day: "2-digit",
      hour: "2-digit",
      minute: "2-digit",
    });
  } catch {
    return new Date(ms).toISOString().slice(5, 16).replace("T", " ");
  }
}

/** 主动提示条的存活时长 */
const TOAST_MS = 4200;
/** 引导横幅的「知道了」记忆键（面板每次打开 origin 都不同 —— 这只是同一次打开内的记忆，
 *  真正要跨窗口记住的是 `workshopTourDone`，那份在主程序 prefs 里） */
const BANNER_KEY = "am.workshop.bannerAck";

interface Toast {
  text: string;
  detail?: string;
  err: boolean;
}

export function WorkshopPanel() {
  /** 清单（缓存 / 网络） */
  const [index, setIndex] = useState<WorkshopIndex | null>(null);
  /** 这份清单是什么时候拉到的（ms；`updatedAt` 显示它） */
  const [fetchedAt, setFetchedAt] = useState<number | null>(null);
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
      if (alive.current) setError(e instanceof Error ? e.message : String(e));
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

  const visible = useMemo(() => {
    if (!index) return [];
    return applyWorkshopFilters(index.entries, {
      query,
      kind,
      status,
      runtimeOnly,
      installedIds,
      installedVersions,
    });
  }, [index, query, kind, status, runtimeOnly, installedIds, installedVersions]);

  const detail = useMemo(
    () => (detailId && index ? index.entries.find((e) => e.id === detailId) ?? null : null),
    [detailId, index],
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
      if (e instanceof BadRegistryDirError) {
        // 清单的目录字段不合法：本地化标题 + 原文当 detail（原文是面板自己的中文，可读）
        showToast(t("installFailed"), true, detailText);
      } else if (/sha256/.test(detailText)) {
        // 校验值对不上 = 清单刚更新过、面板手里还是旧清单
        showToast(t("staleRegistry"), true, detailText);
      } else {
        showToast(t("installFailed"), true, detailText);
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
      {/* 页头：面板是独立窗口，得自己说清「这是什么」。**没有上传按钮**（M4 才做） */}
      <header className="ws-head">
        <Puzzle size={13} strokeWidth={1.5} className="ws-head-icon" />
        <h1 className="ws-head-title">{t("title")}</h1>
        <span className="ws-spacer" />
        <button
          className="ws-head-help"
          onClick={() => setTourStep(0)}
          aria-label={t("tour1Title")}
          title={t("tour1Title")}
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
          <span>· {t("updatedAt", { time: fmtUpdatedAt(fetchedAt) })}</span>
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
