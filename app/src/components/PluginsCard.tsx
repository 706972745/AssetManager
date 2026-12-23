/**
 * 设置 → 插件 卡片（AM-0039 · 插件系统 M1）。
 *
 * 管什么：插件清单的显示与操作 —— 开关（起停进程）、运行环境徽标、错误行、日志入口、
 * 行右键（插件自己的 `on:"plugin"` 菜单 + 内置两项）、从 ZIP 安装、重新扫描、打开插件目录。
 * 不管什么：进程与协议全在 Rust（`src-tauri/src/plugins.rs`）；本组件只调
 * `source.plugin*`，**不 invoke**（INV-04：`source.ts` 是唯一出口）。
 *
 * 三种「不假装有按钮」的纪律（同 Settings.tsx 文件头）：
 * 1. 齿轮只在 manifest 声明了 `settings` 时出现；没在运行就禁用（插件进程不在，
 *    发 hook 也没人接）。
 * 2. 「查看日志」只在出错（有 `error`）时出现 —— 平时点开一个只有「已启动」的日志没意义。
 * 3. 缺运行时的开关是禁用的；悬停气泡直接给「缺什么、怎么办」。
 *
 * 数据刷新：后端每次装 / 启停 / 崩溃都会广播 `plugins:changed` → 这里重拉 `pluginsList()`，
 * 前端不留第二份状态（单一事实来源；两处各自维护必然先对不上再打架）。
 */
import { useCallback, useEffect, useRef, useState } from "react";
import { onAppEvent, source } from "../data/source";
import { useT } from "../lib/i18n";
import { ContextMenu, type CtxItem, type CtxState } from "./ContextMenu";
import { Icon } from "./ui";
import type { PluginInfo } from "../types";

export function PluginsCard({
  onToast,
}: {
  onToast: (msg: string, err?: boolean, detail?: string) => void;
}) {
  const t = useT();
  const [plugins, setPlugins] = useState<PluginInfo[]>([]);
  const [loading, setLoading] = useState(false);
  /** 正在起停的那一个（按钮短锁，防连点） */
  const [busyId, setBusyId] = useState<string | null>(null);
  /** 安装 zip 期间锁住整张卡（装完要重启进程，别让同时点开关） */
  const [installing, setInstalling] = useState(false);
  const [rowCtx, setRowCtx] = useState<CtxState | null>(null);
  const alive = useRef(true);

  useEffect(() => {
    alive.current = true;
    return () => {
      alive.current = false;
    };
  }, []);

  const reload = useCallback(async () => {
    setLoading(true);
    try {
      const list = await source.pluginsList();
      if (alive.current) setPlugins(list);
    } catch (e) {
      if (alive.current) onToast(String(e), true);
    } finally {
      if (alive.current) setLoading(false);
    }
  }, [onToast]);

  /* 只有在「插件」页（或搜索命中）时本组件才被挂载 —— 所以挂载即 active：
     拉一次清单 + 订阅 `plugins:changed`；卸载即退订。 */
  useEffect(() => {
    void reload();
    return onAppEvent<null>("plugins:changed", () => void reload());
  }, [reload]);

  const onInstall = async () => {
    if (installing) return;
    setInstalling(true);
    try {
      const path = await source.pluginPickZip();
      if (!path) return; // 用户取消：不算错
      const info = await source.pluginInstallZip(path);
      onToast(t("settings.pluginsInstallOk", { name: info.name }));
    } catch (e) {
      onToast(t("settings.pluginsInstallFail"), true, String(e));
    } finally {
      if (alive.current) setInstalling(false);
      void reload();
    }
  };

  const onToggle = async (p: PluginInfo, on: boolean) => {
    if (busyId || installing) return;
    setBusyId(p.id);
    try {
      await source.pluginSetEnabled(p.id, on);
      onToast(
        on
          ? t("settings.pluginsEnabledToast", { name: p.name })
          : t("settings.pluginsDisabledToast", { name: p.name }),
      );
    } catch (e) {
      // 起不来（缺运行时 / 崩溃 / manifest 不兼容）→ 后端给的是人话，直接摊开
      onToast(String(e), true);
    } finally {
      if (alive.current) setBusyId(null);
      void reload();
    }
  };

  const onOpenLog = async (p: PluginInfo) => {
    try {
      await source.pluginOpenLog(p.id);
    } catch (e) {
      onToast(String(e), true);
    }
  };

  const onOpenOneDir = async (p: PluginInfo) => {
    try {
      await source.pluginOpenOneDir(p.id);
    } catch (e) {
      onToast(String(e), true);
    }
  };

  /** 插件行菜单（`on:"plugin"`）：payload 只有 menu + source（docs/plugins.md §6.3）。 */
  const invokeRowMenu = async (p: PluginInfo, menu: string) => {
    try {
      await source.pluginInvoke(p.id, "context-menu", { menu, source: "plugin-row" });
    } catch (e) {
      onToast(String(e), true);
    }
  };

  /** 齿轮：把 `settings.hook`（默认 `settings`）发过去，由插件自己开面板。 */
  const invokeSettings = async (p: PluginInfo) => {
    const s = p.settings;
    if (!s || !p.running) return;
    try {
      await source.pluginInvoke(p.id, s.hook || "settings", {
        menu: s.title || p.name,
        source: "plugin-row",
      });
    } catch (e) {
      onToast(String(e), true);
    }
  };

  /** 行右键菜单：插件自己的菜单 → 分隔线 → 打开插件设置（有才给）→ 打开插件目录 */
  const rowMenu = (p: PluginInfo): CtxItem[] => {
    const items: CtxItem[] = p.menus
      .filter((m) => m.on === "plugin")
      .map((m) => ({
        label: m.title,
        icon: "puzzle",
        action: () => void invokeRowMenu(p, m.title),
      }));
    if (items.length) items.push({ kind: "separator" });
    if (p.settings) {
      items.push({
        label: t("ctx.pluginSettings"),
        icon: "settings",
        disabled: !p.running,
        action: () => void invokeSettings(p),
      });
    }
    items.push({
      label: t("ctx.pluginDir"),
      icon: "folder-open",
      action: () => void onOpenOneDir(p),
    });
    return items;
  };

  /** 运行环境徽标（悬停气泡里给 requirements 全文；缺运行时用 --danger）。 */
  const badgeOf = (p: PluginInfo): { text: string; warn: boolean } => {
    const req = p.requirements?.runtime?.trim() ?? "";
    const rt =
      req ||
      (p.interpreter === "python" ? "Python" : p.interpreter === "node" ? "Node.js" : p.interpreter);
    if (p.bundled) {
      return p.runtimeReady
        ? { text: t("settings.plugRtBundled"), warn: false }
        : { text: t("settings.plugRtMissing", { rt }), warn: true };
    }
    if (p.interpreter === "python" || p.interpreter === "node") {
      return p.runtimeReady
        ? { text: t("settings.plugRtNeeds", { rt }), warn: false }
        : { text: t("settings.plugRtMissing", { rt }), warn: true };
    }
    if (p.interpreter === "exe") {
      return p.runtimeReady
        ? { text: t("settings.plugRtSelfContained"), warn: false }
        : { text: t("settings.plugRtMissing", { rt }), warn: true };
    }
    return { text: t("settings.plugRtMissing", { rt }), warn: true };
  };

  /** 徽标的悬停全文：requirements 的五行 + 插件自述 note。 */
  const reqHint = (p: PluginInfo): string => {
    const r = p.requirements;
    if (!r) return p.error ?? "";
    const lines: string[] = [t("settings.plugRtRequirements")];
    if (r.runtime) lines.push(`· ${r.runtime}`);
    if (r.libraries.length) lines.push(`· ${r.libraries.join(" / ")}`);
    if (r.system.length) lines.push(`· ${r.system.join(" / ")}`);
    if (r.note) lines.push(r.note);
    return lines.join("\n");
  };

  return (
    <div className="plugin-card">
      <div className="plugin-head">
        <div className="plugin-trust">
          <Icon name="info" size={13} stroke={1.5} />
          <span>{t("settings.pluginsTrust")}</span>
        </div>
        <div className="plugin-actions">
          <span className="plugin-count">
            {t("settings.pluginsCount", { n: plugins.length })}
          </span>
          <button
            className="set-btn"
            disabled={installing}
            onClick={() => void onInstall()}
          >
            {t("settings.pluginsInstallZip")}
          </button>
          <button
            className="set-btn"
            disabled={loading}
            onClick={() => void reload()}
          >
            {t("settings.pluginsRefresh")}
          </button>
          <button
            className="set-btn"
            onClick={() => {
              void source.pluginOpenDir().catch((e) => onToast(String(e), true));
            }}
          >
            {t("settings.pluginsOpenDir")}
          </button>
        </div>
      </div>

      {plugins.length === 0 ? (
        <div className="set-empty plugin-empty">{t("settings.pluginsEmpty")}</div>
      ) : (
        <div className="plugin-rows">
          {plugins.map((p) => {
            const b = badgeOf(p);
            const hint = reqHint(p);
            const canToggle = !busyId && !installing && (p.enabled || p.runtimeReady);
            return (
              <div
                className="set-row plugin-row"
                key={p.id}
                onContextMenu={(e) => {
                  e.preventDefault();
                  e.stopPropagation();
                  setRowCtx({ x: e.clientX, y: e.clientY, items: rowMenu(p), source: "plugin" });
                }}
              >
                <button
                  className={`switch ${p.enabled ? "on" : ""}`}
                  role="switch"
                  aria-checked={p.enabled}
                  aria-label={p.name}
                  disabled={!canToggle}
                  /* 缺运行时打不开：悬停直接说「缺什么、怎么办」（不另写 tooltip 样式） */
                  data-hint-text={!p.enabled && !p.runtimeReady ? (p.error ?? undefined) : undefined}
                  onClick={() => void onToggle(p, !p.enabled)}
                >
                  <span className="switch-knob" />
                </button>

                <div className="set-row-text">
                  <div className="set-row-label plugin-name">
                    <span className="plugin-title" title={p.description ?? p.name}>
                      {p.name}
                    </span>
                    {p.version && <span className="plugin-ver">{p.version}</span>}
                    <span
                      className={`plugin-badge${b.warn ? " warn" : ""}`}
                      data-hint-text={hint || undefined}
                    >
                      {b.text}
                    </span>
                    {p.running && (
                      <span
                        className="plugin-dot"
                        role="img"
                        aria-label={t("settings.plugRunning")}
                        data-hint-text={t("settings.plugRunning")}
                      />
                    )}
                  </div>
                  {p.summary && <div className="set-row-hint">{p.summary}</div>}
                  {!p.summary && p.description && (
                    <div className="set-row-hint">{p.description}</div>
                  )}
                  {p.error && (
                    <div className="plugin-err" data-hint-text={p.error}>
                      {p.error}
                    </div>
                  )}
                  {p.error && p.lastLog && (
                    <div className="plugin-err-sub" data-hint-text={p.lastLog}>
                      {t("settings.plugCrashCause")}：{p.lastLog}
                    </div>
                  )}
                </div>

                <div className="set-row-ctl">
                  {p.error && (
                    <button
                      className="set-btn plugin-icon-btn"
                      title={t("settings.pluginsOpenLog")}
                      onClick={() => void onOpenLog(p)}
                    >
                      <Icon name="file-text" size={13} stroke={1.5} />
                    </button>
                  )}
                  {p.settings && (
                    /* 外层 span 接悬停气泡：`disabled` 的按钮在 WebView2 里不派发鼠标事件，
                       气泡挂在按钮上会永远不出现（HoverHint 是事件委托） */
                    <span
                      className="plugin-ctl-wrap"
                      data-hint-text={!p.running ? t("settings.pluginsSettingsOff") : undefined}
                    >
                      <button
                        className="set-btn plugin-icon-btn"
                        disabled={!p.running}
                        title={p.running ? t("settings.pluginsSettings") : undefined}
                        onClick={() => void invokeSettings(p)}
                      >
                        <Icon name="settings" size={13} stroke={1.5} />
                      </button>
                    </span>
                  )}
                  <button
                    className="set-btn plugin-icon-btn"
                    title={t("settings.pluginsOpenOne")}
                    onClick={() => void onOpenOneDir(p)}
                  >
                    <Icon name="folder-open" size={13} stroke={1.5} />
                  </button>
                </div>
              </div>
            );
          })}
        </div>
      )}

      {rowCtx && <ContextMenu state={rowCtx} onClose={() => setRowCtx(null)} />}
    </div>
  );
}
