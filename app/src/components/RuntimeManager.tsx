/**
 * 设置 → 插件与集成 · 插件运行时管理（AM-0045 · M5，对齐 FontManager RuntimeManager）。
 *
 * 管什么：托管在 `<data>/runtimes/<kind>` 的 Python / Node.js 运行时「看得见（版本 / 体积 /
 * 系统里另有的解释器 / 被哪些插件用 / 几个在跑）、缺了一键下载补全、不用了删掉省空间」。
 * 不管什么：解释器解析优先级、插件启停、下载源与解压（全在 Rust `src-tauri/src/runtimes.rs`）。
 *
 * 纪律（同 PluginsCard）：
 * 1. 不 invoke —— 只走 `source.runtimes*` / `source.runtime*`；
 * 2. 有插件正在用（运行中）时删除按钮禁用，并在副文案里点名「N 个正在运行」；
 * 3. 删除是二次确认（第一次点变「再点一次确认」+ `btn-danger`，5 秒后自己复位）——
 *    与插件中心面板的卸载同一套确认语言，不弹原生 confirm；
 * 4. 远端版本只用来「提示有新版」，**不自动下载**（换解释器版本会牵动插件依赖，装不装由用户决定）。
 */
import { useCallback, useEffect, useRef, useState } from "react";
import { onAppEvent, source } from "../data/source";
import { useT } from "../lib/i18n";
import { Icon } from "./ui";
import type { RuntimeProgress, RuntimeStatus } from "../types";

interface DlState {
  phase: RuntimeProgress["phase"];
  percent: number;
  error?: string | null;
}

/** 版本比较：`"Python 3.13.14"` / `"v22.23.4"` / `"3.13"` 都取前三个数字段。 */
function verTuple(raw: string): [number, number, number] | null {
  const m = raw.match(/(\d+)\.(\d+)(?:\.(\d+))?/);
  if (!m) return null;
  return [Number(m[1]), Number(m[2]), Number(m[3] ?? 0)];
}

function verNewer(a: string, b: string): boolean {
  const x = verTuple(a);
  const y = verTuple(b);
  if (!x || !y) return false;
  for (let i = 0; i < 3; i++) {
    if (x[i] !== y[i]) return x[i] > y[i];
  }
  return false;
}

/** `Python 3.13.14` → `3.13.14`；`v22.23.4` → `22.23.4` */
function shortVer(raw: string): string {
  return raw.replace(/^Python\s+/i, "").replace(/^v/i, "");
}

const CONFIRM_MS = 5000;

export function RuntimeManager({
  onToast,
}: {
  onToast: (msg: string, err?: boolean, detail?: string) => void;
}) {
  const t = useT();
  const [rows, setRows] = useState<RuntimeStatus[] | null>(null);
  const [dl, setDl] = useState<Record<string, DlState>>({});
  const [busy, setBusy] = useState<string | null>(null);
  const [confirmKind, setConfirmKind] = useState<string | null>(null);
  /** 最新 release 里的运行时版本（null = 还没问到；{} = 问过但拿不到） */
  const [remote, setRemote] = useState<Record<string, string> | null>(null);
  const confirmTimer = useRef<number | null>(null);
  const alive = useRef(true);

  useEffect(() => {
    alive.current = true;
    return () => {
      alive.current = false;
      if (confirmTimer.current !== null) window.clearTimeout(confirmTimer.current);
    };
  }, []);

  const refresh = useCallback(() => {
    source
      .runtimesStatus()
      .then((r) => {
        if (alive.current) setRows(r);
      })
      .catch(() => {
        if (alive.current) setRows([]);
      });
  }, []);

  const resetConfirm = () => {
    if (confirmTimer.current !== null) {
      window.clearTimeout(confirmTimer.current);
      confirmTimer.current = null;
    }
    setConfirmKind(null);
  };

  useEffect(() => {
    refresh();
    // 远端版本只用来「提示有新版」：断网 / 拿不到都返回 {}，界面什么都不显示。
    void source
      .runtimesRemoteVersions()
      .then((r) => {
        if (alive.current) setRemote(r ?? {});
      })
      .catch(() => {
        if (alive.current) setRemote({});
      });
    return onAppEvent<RuntimeProgress>("runtime:progress", (p) => {
      if (!p || !p.kind) return;
      if (p.phase === "done") {
        setDl((s) => ({ ...s, [p.kind]: { phase: "done", percent: 100 } }));
        refresh(); // 拿到安装后的版本 / 大小
        if (alive.current) setBusy(null);
        window.setTimeout(() => {
          if (!alive.current) return;
          setDl((s) => {
            const next = { ...s };
            delete next[p.kind];
            return next;
          });
        }, 2500);
        return;
      }
      setDl((s) => ({
        ...s,
        [p.kind]: { phase: p.phase, percent: p.percent ?? 0, error: p.error },
      }));
      if (p.phase === "error") {
        if (alive.current) setBusy(null);
        refresh();
      }
    });
  }, [refresh]);

  const doDownload = async (r: RuntimeStatus) => {
    if (busy) return;
    resetConfirm();
    setBusy(r.kind);
    setDl((s) => ({ ...s, [r.kind]: { phase: "download", percent: 0 } }));
    try {
      await source.runtimeDownload(r.kind);
    } catch (e) {
      if (alive.current) {
        setBusy(null);
        setDl((s) => {
          const next = { ...s };
          delete next[r.kind];
          return next;
        });
      }
      onToast(t("settings.rtDownload"), true, String(e));
      refresh();
    }
  };

  const reallyDelete = async (r: RuntimeStatus) => {
    resetConfirm();
    setBusy(r.kind);
    try {
      await source.runtimeDelete(r.kind);
      if (alive.current) refresh();
    } catch (e) {
      onToast(String(e), true);
      if (alive.current) refresh();
    } finally {
      if (alive.current) setBusy(null);
    }
  };

  const onDeleteClick = (r: RuntimeStatus) => {
    if (busy) return;
    if (confirmKind !== r.kind) {
      setConfirmKind(r.kind);
      if (confirmTimer.current !== null) window.clearTimeout(confirmTimer.current);
      confirmTimer.current = window.setTimeout(() => {
        confirmTimer.current = null;
        if (alive.current) setConfirmKind(null);
      }, CONFIRM_MS);
      return;
    }
    void reallyDelete(r);
  };

  if (rows === null) return null; // 状态还没到（或非 Tauri 环境），不占版面

  return (
    <div className="plugin-card rt-card">
      <div className="plugin-head">
        <div className="plugin-actions">
          <span className="plugin-count rt-sub">{t("settings.runtimesSub")}</span>
          <button className="set-btn" onClick={refresh}>
            {t("settings.pluginsRefresh")}
          </button>
        </div>
      </div>
      <div className="plugin-rows">
        {rows.map((r) => {
          const st = dl[r.kind];
          const downloading = st?.phase === "download" || st?.phase === "extract";
          const installed = !!r.dir;
          const remoteVer = remote?.[r.kind];
          const newer = !!remoteVer && !!r.version && verNewer(remoteVer, r.version);
          const using =
            r.pluginsUsing.length > 0
              ? t("settings.rtUsing", { plugins: r.pluginsUsing.join("、") })
              : t("settings.rtUsingNone");
          const sub =
            st?.phase === "error" ? (
              t("settings.rtDlFailed", { error: st.error ?? "" })
            ) : st?.phase === "download" ? (
              t("settings.rtDownloading", { percent: String(st.percent) })
            ) : st?.phase === "extract" ? (
              t("settings.rtExtracting")
            ) : installed ? (
              <>
                {t("settings.rtBundled", { size: String(Math.round(r.sizeMb ?? 0)) })}
                {r.systemVersion
                  ? ` · ${t("settings.rtSystemFound", { version: r.systemVersion })}`
                  : ""}
                {" · "}
                {using}
                {r.pluginsRunning > 0
                  ? ` · ${t("settings.rtRunning", { count: String(r.pluginsRunning) })}`
                  : ""}
              </>
            ) : (
              <>
                {t("settings.rtMissingHint")}
                {r.systemVersion
                  ? ` · ${t("settings.rtSystemFound", { version: r.systemVersion })}`
                  : ""}
                {" · "}
                {using}
              </>
            );
          return (
            <div key={r.kind} className="set-row plugin-row rt-row" data-runtime={r.kind}>
              <div className="rt-main">
                <div className="set-row-label plugin-name">
                  <span className="plugin-title">{r.label}</span>
                  {installed && r.version ? (
                    <span className="plugin-ver rt-ver" data-hint-text={r.version}>
                      {shortVer(r.version)}
                    </span>
                  ) : (
                    <span className="plugin-badge rt-badge-missing">
                      {t("settings.rtMissing")}
                    </span>
                  )}
                  {newer && (
                    <span className="plugin-badge rt-badge-update">
                      {t("settings.rtUpdateAvailable", { version: remoteVer ?? "" })}
                    </span>
                  )}
                </div>
                <div
                  className={`set-row-hint rt-sub${st?.phase === "error" ? " is-err" : ""}`}
                  data-hint-text={r.dir ?? undefined}
                >
                  {sub}
                </div>
                {newer && <div className="set-row-hint rt-sub">{t("settings.rtUpdateHint")}</div>}
                {st?.phase === "download" && (
                  <div className="rt-progress" aria-hidden>
                    <div className="rt-track">
                      <div className="rt-fill" style={{ width: `${st.percent}%` }} />
                    </div>
                  </div>
                )}
              </div>
              <div className="set-row-ctl rt-actions">
                {!installed && (
                  <button
                    className="set-btn rt-btn"
                    disabled={busy === r.kind || downloading}
                    title={t("settings.rtDownloadHint")}
                    onClick={() => void doDownload(r)}
                  >
                    <Icon name="download" size={13} stroke={1.5} />
                    {t("settings.rtDownload")}
                  </button>
                )}
                {installed && (
                  <button
                    className={`set-btn rt-btn${confirmKind === r.kind ? " btn-danger" : ""}`}
                    disabled={busy === r.kind || r.pluginsRunning > 0 || downloading}
                    title={
                      r.pluginsRunning > 0
                        ? t("settings.rtRunning", { count: String(r.pluginsRunning) })
                        : t("settings.rtDeleteHint")
                    }
                    onClick={() => onDeleteClick(r)}
                  >
                    {confirmKind === r.kind ? (
                      t("settings.confirmAgain")
                    ) : (
                      <>
                        <Icon name="trash" size={13} stroke={1.5} />
                        {t("settings.rtDelete")}
                      </>
                    )}
                  </button>
                )}
              </div>
            </div>
          );
        })}
      </div>
    </div>
  );
}
