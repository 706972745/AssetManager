/**
 * 设置 → 插件与集成 · 本地 API 卡片（AM-0045 · M2，对齐 FontManager「本地 API」段）。
 *
 * 管什么：开关、监听地址 / 端口（0 = 自动）、访问令牌（打码 / 显示 / 复制 / 重置）、
 * 「允许危险操作」总开关 + 「允许谁做重大操作」逐客户端勾选（api / mcp / 各插件 / 具名客户端）。
 * 不管什么：回环 HTTP 服务、鉴权、路由、二道闸全在 Rust（`src-tauri/src/api.rs` + `api.json`）；
 * 本组件只调 `source.api*`，**不 invoke**（INV-04）。
 *
 * 纪律：
 * 1. 令牌默认打码；「显示 / 隐藏」只是本地状态，不写盘、不记日志；
 * 2. 端口非法（非 0 且 <1024 或 >65535）不提交，直接 toast 人话；
 * 3. 危险操作默认关；总开关开着也还要在名单里勾中客户端（「与」关系，后端同样校验）；
 * 4. 勾选「api / mcp」= 这一类全部允许（含带名字的客户端）；勾插件 = 只放行该插件。
 */
import { useCallback, useEffect, useRef, useState } from "react";
import { source } from "../data/source";
import { useT } from "../lib/i18n";
import type { ApiConfig, PluginInfo } from "../types";

/** 令牌打码：只露前 4 后 4，中间固定圆点（长度不泄露真实位数）。 */
function maskToken(tok: string): string {
  if (!tok) return "—";
  if (tok.length <= 10) return "•".repeat(tok.length);
  return `${tok.slice(0, 4)}${"•".repeat(16)}${tok.slice(-4)}`;
}

const CLIENT_RE = /^(api|mcp)(:[a-z0-9._-]+)?$|^am-[a-z0-9-]+$/i;

export function ApiCard({
  onToast,
}: {
  onToast: (msg: string, err?: boolean, detail?: string) => void;
}) {
  const t = useT();
  const [cfg, setCfg] = useState<ApiConfig | null>(null);
  const [plugins, setPlugins] = useState<PluginInfo[]>([]);
  const [portDraft, setPortDraft] = useState("");
  const [showToken, setShowToken] = useState(false);
  const [allowDraft, setAllowDraft] = useState("");
  const [busy, setBusy] = useState(false);
  const alive = useRef(true);

  useEffect(() => {
    alive.current = true;
    return () => {
      alive.current = false;
    };
  }, []);

  const apply = useCallback((next: ApiConfig) => {
    if (!alive.current) return;
    setCfg(next);
    setPortDraft(next.requestedPort ? String(next.requestedPort) : "");
  }, []);

  const load = useCallback(() => {
    source
      .apiGet()
      .then(apply)
      .catch(() => {
        if (alive.current) setCfg(null);
      });
    source
      .pluginsList()
      .then((p) => {
        if (alive.current) setPlugins(p);
      })
      .catch(() => {});
  }, [apply]);

  useEffect(() => {
    load();
  }, [load]);

  const run = async (fn: () => Promise<ApiConfig>, after?: (next: ApiConfig) => void) => {
    if (busy) return;
    setBusy(true);
    try {
      const next = await fn();
      apply(next);
      after?.(next);
    } catch (e) {
      onToast(String(e), true);
    } finally {
      if (alive.current) setBusy(false);
    }
  };

  const commitPort = () => {
    if (!cfg || busy) return;
    const raw = portDraft.trim();
    const p = raw === "" ? 0 : Number(raw);
    if (!Number.isInteger(p) || p < 0 || p > 65535 || (p !== 0 && p < 1024)) {
      onToast(t("settings.toast.apiPortInvalid"), true);
      setPortDraft(cfg.requestedPort ? String(cfg.requestedPort) : "");
      return;
    }
    if (p === cfg.requestedPort) return;
    void run(
      () => source.apiSetPort(p),
      () => onToast(t("settings.toast.apiPortChanged")),
    );
  };

  const copyToken = () => {
    if (!cfg) return;
    const ok = () => onToast(t("settings.apiCopyDone"));
    try {
      void navigator.clipboard.writeText(cfg.token).then(ok, () => {});
    } catch {
      /* 剪贴板不可用：不假装成功 */
    }
  };

  const addClient = () => {
    if (!cfg || busy) return;
    const raw = allowDraft.trim().toLowerCase();
    if (!CLIENT_RE.test(raw) || raw === "api:*" || raw === "mcp:*") {
      onToast(t("settings.apiClientAddBad"), true);
      return;
    }
    if (cfg.dangerousAllow.includes(raw)) {
      setAllowDraft("");
      return;
    }
    void run(
      () => source.apiSetAllowedClients([...cfg.dangerousAllow, raw]),
      () => setAllowDraft(""),
    );
  };

  if (cfg === null) return null;

  const addressed = cfg.running && cfg.port > 0;
  const named = cfg.dangerousAllow.filter((id) => id.startsWith("api:") || id.startsWith("mcp:"));
  const candidates: { id: string; name: string }[] = [
    { id: "api", name: t("settings.apiClientApi") },
    { id: "mcp", name: t("settings.apiClientMcp") },
    ...plugins.map((p) => ({ id: p.id.toLowerCase(), name: p.name })),
    ...named.map((id) => ({ id, name: id })),
  ];
  const isAllowed = (id: string) =>
    cfg.dangerousAllow.some((x) => x.toLowerCase() === id.toLowerCase());

  const toggleClient = (id: string, on: boolean) => {
    const low = id.toLowerCase();
    const next = on
      ? Array.from(new Set([...cfg.dangerousAllow, low]))
      : cfg.dangerousAllow.filter((x) => x.toLowerCase() !== low);
    void run(() => source.apiSetAllowedClients(next));
  };

  return (
    <div className="plugin-card api-card">
      <div className="api-rows">
        {/* 行 1：开关 + 监听地址 */}
        <div className="set-row api-row">
          <div className="api-main">
            <div className="set-row-label">
              <span className="plugin-title">{t("settings.apiEnable")}</span>
              <span className="api-addr" data-hint-text={t("settings.apiSub")}>
                {addressed ? `127.0.0.1:${cfg.port}` : t("settings.apiOff")}
              </span>
            </div>
            <div className="set-row-hint">{t("settings.apiEnableHint")}</div>
            {addressed && (
              <div className="set-row-hint api-base" data-hint-text={t("settings.apiSub")}>
                http://127.0.0.1:{cfg.port}/api/v1
              </div>
            )}
            {cfg.portFallback && (
              <div className="set-row-hint api-warn">
                {t("settings.apiPortFallback", { port: String(cfg.requestedPort) })}
              </div>
            )}
          </div>
          <div className="set-row-ctl">
            <button
              className={`switch${cfg.enabled ? " on" : ""}`}
              role="switch"
              aria-checked={cfg.enabled}
              aria-label={t("settings.apiEnable")}
              disabled={busy}
              onClick={() =>
                void run(
                  () => source.apiSetEnabled(!cfg.enabled),
                  (next) =>
                    onToast(
                      next.running
                        ? t("settings.toast.apiOn", { port: String(next.port) })
                        : t("settings.toast.apiOff"),
                    ),
                )
              }
            >
              <span className="switch-knob" />
            </button>
          </div>
        </div>

        {/* 行 2：端口 */}
        <div className="set-row api-row">
          <div className="api-main">
            <div className="set-row-label">
              <span className="plugin-title">{t("settings.apiPort")}</span>
            </div>
            <div className="set-row-hint">{t("settings.apiPortHint")}</div>
          </div>
          <div className="set-row-ctl">
            <input
              className="api-input api-port"
              type="text"
              inputMode="numeric"
              aria-label={t("settings.apiPort")}
              value={portDraft}
              placeholder={t("settings.apiPortAuto")}
              disabled={busy}
              onChange={(e) => setPortDraft(e.target.value.replace(/[^0-9]/g, ""))}
              onBlur={commitPort}
              onKeyDown={(e) => {
                if (e.key === "Enter") {
                  e.preventDefault();
                  commitPort();
                }
                if (e.key === "Escape") setPortDraft(cfg.requestedPort ? String(cfg.requestedPort) : "");
              }}
            />
          </div>
        </div>

        {cfg.enabled && (
          <>
            {/* 行 3：访问令牌 */}
            <div className="set-row api-row">
              <div className="api-main">
                <div className="set-row-label">
                  <span className="plugin-title">{t("settings.apiToken")}</span>
                </div>
                <div className="api-token-line">
                  <code className="api-token">
                    {showToken ? cfg.token : maskToken(cfg.token)}
                  </code>
                </div>
              </div>
              <div className="set-row-ctl api-actions">
                <button className="set-btn" disabled={busy} onClick={() => setShowToken((v) => !v)}>
                  {showToken ? t("settings.apiHide") : t("settings.apiReveal")}
                </button>
                <button className="set-btn" onClick={copyToken}>
                  {t("settings.apiCopy")}
                </button>
                <button
                  className="set-btn"
                  disabled={busy}
                  onClick={() =>
                    void run(
                      () => source.apiResetToken(),
                      () => onToast(t("settings.toast.apiResetDone")),
                    )
                  }
                >
                  {t("settings.apiReset")}
                </button>
              </div>
            </div>

            {/* 行 4：危险操作总开关 */}
            <div className="set-row api-row">
              <div className="api-main">
                <div className="set-row-label">
                  <span className="plugin-title">{t("settings.apiDangerous")}</span>
                </div>
                <div className="set-row-hint">{t("settings.apiDangerousHint")}</div>
              </div>
              <div className="set-row-ctl">
                <button
                  className={`switch${cfg.dangerous ? " on" : ""}`}
                  role="switch"
                  aria-checked={cfg.dangerous}
                  aria-label={t("settings.apiDangerous")}
                  disabled={busy}
                  onClick={() => void run(() => source.apiSetDangerous(!cfg.dangerous))}
                >
                  <span className="switch-knob" />
                </button>
              </div>
            </div>

            {/* 行 5：允许谁做重大操作 */}
            {cfg.dangerous && (
              <div className="set-row api-row api-row-block">
                <div className="api-main">
                  <div className="set-row-label">
                    <span className="plugin-title">{t("settings.apiDangerousAllow")}</span>
                  </div>
                  <div className="api-clients">
                    {candidates.map((c) => (
                      <label key={c.id} className="api-client">
                        <input
                          type="checkbox"
                          checked={isAllowed(c.id)}
                          disabled={busy}
                          onChange={(e) => toggleClient(c.id, e.target.checked)}
                        />
                        <span className="api-client-name">{c.name}</span>
                        <code className="api-client-id">{c.id}</code>
                      </label>
                    ))}
                  </div>
                  <div className="api-add-line">
                    <input
                      className="api-input"
                      type="text"
                      aria-label={t("settings.apiClientAddHint")}
                      placeholder={t("settings.apiClientAddHint")}
                      value={allowDraft}
                      disabled={busy}
                      onChange={(e) => setAllowDraft(e.target.value)}
                      onKeyDown={(e) => {
                        if (e.key === "Enter") {
                          e.preventDefault();
                          addClient();
                        }
                      }}
                    />
                    <button className="set-btn" disabled={busy} onClick={addClient}>
                      {t("settings.apiClientAdd")}
                    </button>
                  </div>
                  <div className="set-row-hint">{t("settings.apiDangerousAllowHint")}</div>
                </div>
              </div>
            )}
          </>
        )}
      </div>
    </div>
  );
}
