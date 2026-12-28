/**
 * 设置 → 插件 → 「插件中心」区块（AM-0042 · M3）。
 *
 * 管什么：插件中心面板的四态（未装 / 下载中 / 失败 / 已装）+ 下载进度 + 重试 + 打开 +
 * 卸载（二次确认）+ 自动更新开关（落 `ui-prefs.json` 的 `pluginCenterAutoUpdate`）。
 * 不管什么：面板只是「可选的一张卡」—— 设置页那页的 `PluginsCard`（M1）原样保留，
 * 不装面板也能用「从 ZIP 安装」。
 *
 * 四条纪律：
 * 1. **真相在后端**：`source.workshopPanelStatus()`（prefs `workshopInstalled` **且**
 *    `<data>/workshop/workshop.html` 真在）。前端不留第二份状态；每次动作完重问一次
 *    并发 `workshop-panel-changed` 让标题栏 Puzzle 跟着变。
 * 2. **进度只信事件**：`workshop:progress` 的载荷只有 `{phase, received, total}`，
 *    百分比由这里算并夹到 0–100；`total === 0` 表示未知 → 显示「正在下载…」不编百分比。
 * 3. **卸载要二次确认**：复用既有 `settings.confirmAgain`（再点一次确认），5 秒后自动复位
 *    （与「重建索引」同一手法）。不做原生确认框。
 * 4. **自动更新开关默认开**：初值取 `uiPrefsGet().pluginCenterAutoUpdate !== false`；
 *    回写只传这一个键（`am_ui_prefs_set` 是逐键补丁，见坑 #191）。
 */
import { useCallback, useEffect, useRef, useState } from "react";
import { onAppEvent, source } from "../data/source";
import { activeLocale, useT } from "../lib/i18n";
import { notifyWorkshopPanelChanged } from "../lib/useWorkshopPanel";
import { Icon } from "./ui";
import type { WorkshopPanelStatus, WorkshopProgress } from "../types";

/** 进度百分比：夹到 0–100 的整数；`total <= 0`（未知）返回 null，**不编数字**。
 *
 *  为什么在这里再写一份（不复用面板的 `percentOf`）：面板那份在 `src/workshop/registry.ts`，
 *  主包**不能**去 import 它 —— 那会把面板代码牵进主 bundle（AC-42-25 要求 index.html
 *  不引用 workshop 资源）。两边口径只差 20 行，各写一份比拆共享 chunk 干净。 */
function percentOf(received: number, total: number): number | null {
  if (!Number.isFinite(total) || total <= 0) return null;
  if (!Number.isFinite(received)) return 0;
  const pct = Math.round((received / total) * 100);
  return Math.min(100, Math.max(0, pct));
}

/** 卸载二次确认的自动复位时长（与设置页「重建索引」同一个 5 秒） */
const CONFIRM_RESET_MS = 5000;

type Phase = "idle" | "downloading" | "failed";

export function PluginCenterCard({
  onToast,
}: {
  onToast: (msg: string, err?: boolean, detail?: string) => void;
}) {
  const t = useT();
  /** `null` = 还没问到后端（不渲染任何按钮，免得先闪一个错的态） */
  const [st, setSt] = useState<WorkshopPanelStatus | null>(null);
  const [phase, setPhase] = useState<Phase>("idle");
  /** 下载百分比（null = total 未知或还没收到帧）；只在 `phase === "downloading"` 时显示 */
  const [percent, setPercent] = useState<number | null>(null);
  /** 上一次失败的原因（服务端中文人话，只供主窗直接显示） */
  const [error, setError] = useState<string | null>(null);
  /** 自动更新开关（null = 还没读到，先不渲染开关，免得开关自己跳一下） */
  const [auto, setAuto] = useState<boolean | null>(null);
  const [confirmUninstall, setConfirmUninstall] = useState(false);
  const [opening, setOpening] = useState(false);
  const alive = useRef(true);
  const confirmTimer = useRef<number | null>(null);

  useEffect(() => {
    alive.current = true;
    return () => {
      alive.current = false;
      if (confirmTimer.current !== null) window.clearTimeout(confirmTimer.current);
    };
  }, []);

  /** 问一次后端（挂载时 / `workshop-panel-changed` 时 / 每个动作完成后） */
  const refresh = useCallback(async () => {
    try {
      const next = await source.workshopPanelStatus();
      if (alive.current) setSt(next);
    } catch {
      // 后端还没起来：当作没装（`installed:false`），不弹错 —— 设置页能开就行
      if (alive.current) setSt({ installed: false, version: null, dir: "" });
    }
  }, []);

  useEffect(() => {
    void refresh();
    window.addEventListener("workshop-panel-changed", refresh);
    return () => window.removeEventListener("workshop-panel-changed", refresh);
  }, [refresh]);

  /* 自动更新开关：初值来自后端 `ui-prefs.json`（字段缺省 = 默认开）。
     AM-0046：本地 API 用 `PUT /settings` 改了这个偏好 → 后端广播 `ui-prefs:changed`，
     这里跟着重读一次 —— 不监听的话，API 改了开关，设置页还停在旧值上，用户以为没改成。 */
  useEffect(() => {
    let live = true;
    const load = () => {
      void source
        .uiPrefsGet()
        .then((p) => {
          if (live) setAuto(p.pluginCenterAutoUpdate !== false);
        })
        .catch(() => {
          if (live) setAuto(true);
        });
    };
    load();
    const off = onAppEvent<null>("ui-prefs:changed", load);
    return () => {
      live = false;
      off();
    };
  }, []);

  /* 下载进度：`workshop:progress`（Tauri 事件；载荷只有 {phase,received,total}） */
  useEffect(() => {
    return onAppEvent<WorkshopProgress>("workshop:progress", (p) => {
      if (!alive.current || !p) return;
      if (p.phase === "done") {
        setPercent(100);
        return;
      }
      setPercent(percentOf(p.received, p.total));
    });
  }, []);

  const resetConfirm = () => {
    if (confirmTimer.current !== null) {
      window.clearTimeout(confirmTimer.current);
      confirmTimer.current = null;
    }
    setConfirmUninstall(false);
  };

  /** 下载并安装面板（失败保留在卡上：行内红字 + 「重试」按钮） */
  const onDownload = async () => {
    if (phase === "downloading") return;
    setPhase("downloading");
    setPercent(null);
    setError(null);
    resetConfirm();
    try {
      const next = await source.workshopPanelDownload();
      if (alive.current) {
        setSt(next);
        setPhase("idle");
        setPercent(null);
      }
      notifyWorkshopPanelChanged();
      onToast(t("app.toast.pluginCenterPanelInstalled", { version: next.version ?? "" }));
    } catch (e) {
      if (alive.current) {
        setPhase("failed");
        setPercent(null);
        setError(String(e));
      }
      onToast(t("app.toast.pluginCenterPanelFailed"), true, String(e));
    }
  };

  /** 打开面板（独立窗口；未装 / 起不来时后端给中文人话，直接摊开） */
  const onOpen = async () => {
    if (opening) return;
    setOpening(true);
    try {
      await source.workshopOpenPanel(activeLocale());
    } catch (e) {
      onToast(t("app.toast.pluginCenterOpenFailed"), true, String(e));
    } finally {
      if (alive.current) setOpening(false);
    }
  };

  /** 卸载（二次确认：第一次点只是把按钮切成「再点一次确认」，5 秒后自己复位） */
  const onUninstall = async () => {
    if (phase === "downloading") return;
    if (!confirmUninstall) {
      setConfirmUninstall(true);
      if (confirmTimer.current !== null) window.clearTimeout(confirmTimer.current);
      confirmTimer.current = window.setTimeout(() => {
        confirmTimer.current = null;
        setConfirmUninstall(false);
      }, CONFIRM_RESET_MS);
      return;
    }
    resetConfirm();
    try {
      const next = await source.workshopPanelUninstall();
      if (alive.current) {
        setSt(next);
        setError(null);
        setPhase("idle");
      }
      notifyWorkshopPanelChanged();
      onToast(t("app.toast.pluginCenterPanelUninstalled"));
    } catch (e) {
      if (alive.current) setError(String(e));
      onToast(String(e), true);
    }
  };

  /** 自动更新开关：只写 `pluginCenterAutoUpdate` 一个键（逐键补丁，别整包覆盖） */
  const onToggleAuto = async (next: boolean) => {
    const prev = auto;
    setAuto(next);
    try {
      await source.uiPrefsSet({ pluginCenterAutoUpdate: next });
    } catch (e) {
      if (alive.current) setAuto(prev ?? true);
      onToast(String(e), true);
    }
  };

  const installed = st?.installed === true;
  const downloading = phase === "downloading";
  const percentText =
    percent === null
      ? t("settings.pluginCenterDownloadingUnknown")
      : t("settings.pluginCenterDownloading", { percent });

  return (
    <div className="plugin-card">
      <div className="plugin-head">
        <div className="plugin-trust">
          <Icon name="info" size={13} stroke={1.5} />
          <span>{t("settings.pluginCenterHint")}</span>
        </div>
        <div className="plugin-actions">
          {st === null ? null : installed ? (
            <>
              <span className="plugin-count">
                {t("settings.pluginCenterVersion", { version: st.version ?? "—" })}
              </span>
              <button className="set-btn" disabled={opening} onClick={() => void onOpen()}>
                {t("settings.pluginCenterOpen")}
              </button>
              <span
                className="plugin-ctl-wrap"
                data-hint-text={t("settings.pluginCenterUninstallHint")}
              >
                <button
                  className={`set-btn${confirmUninstall ? " btn-danger" : ""}`}
                  disabled={downloading}
                  onClick={() => void onUninstall()}
                >
                  {confirmUninstall
                    ? t("settings.confirmAgain")
                    : t("settings.pluginCenterUninstall")}
                </button>
              </span>
            </>
          ) : (
            <button
              className="set-btn"
              disabled={downloading}
              aria-busy={downloading}
              onClick={() => void onDownload()}
            >
              {downloading ? percentText : t("settings.pluginCenterDownload")}
            </button>
          )}
        </div>
      </div>

      {/* 失败态：行内红字（--danger）+ 「重试」。错误是后端中文人话，主窗直接显示 */}
      {phase === "failed" && error && (
        <div className="set-row plugin-row">
          <div className="set-row-text">
            <div className="plugin-err" data-hint-text={error}>
              {t("settings.pluginCenterFailed", { error })}
            </div>
          </div>
          <div className="set-row-ctl">
            <button className="set-btn" disabled={downloading} onClick={() => void onDownload()}>
              {downloading ? percentText : t("settings.pluginCenterRetry")}
            </button>
          </div>
        </div>
      )}

      {/* 自动更新开关（AM081-545）：未装也显示 —— 「由用户决定」包含装之前就先决定要不要自动更新。
          后端读不到偏好（auto===null）时不渲染，避免默认态撒谎。 */}
      {st !== null && auto !== null && (
        <div className="set-row plugin-row">
          <button
            className={`switch ${auto ? "on" : ""}`}
            role="switch"
            aria-checked={auto}
            aria-label={t("settings.pluginCenterAutoUpdate")}
            data-hint-text={t("settings.pluginCenterAutoUpdateSub")}
            onClick={() => void onToggleAuto(!auto)}
          >
            <span className="switch-knob" />
          </button>
          <div className="set-row-text">
            <div className="set-row-label plugin-name">
              <span className="plugin-title">{t("settings.pluginCenterAutoUpdate")}</span>
            </div>
            <div className="set-row-hint">{t("settings.pluginCenterAutoUpdateSub")}</div>
          </div>
        </div>
      )}
    </div>
  );
}
