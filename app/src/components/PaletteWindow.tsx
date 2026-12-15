import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { CornerDownLeft, Folder, Layers, MonitorUp, Search } from "lucide-react";
import { onAppEvent, source } from "../data/source";
import type { PaletteData } from "../types";
import { fmtCount } from "../types";
import { useT } from "../lib/i18n";

/**
 * 全局命令面板（Ctrl+K，owner 2026-12-11）。
 *
 * 这是一扇**独立小窗**（Rust 侧 label `palette`），不是主窗里的浮层 ——
 * 需求原话是「不用打开主页面也可以显示出来」，所以它必须能在主窗收进托盘、
 * 甚至主窗已经关掉的时候单独弹出来。
 *
 * 三条纪律：
 * 1. **只搜分组和快照**。主窗里的「命令面板」（`CommandPalette.tsx`）搜的是动作，
 *    两者不是一回事：那个是"软件能做什么"，这个是"我的东西在哪"。
 * 2. **双击 = 打开灵感板**（Enter 同义）。单击只选中 —— 和资源管理器的肌肉记忆一致，
 *    也避免"想看一眼结果，手一抖就开了六块板"。
 * 3. **候选每次唤起都重拉**（`palette://wake`）：窗口常驻，缓存一份就会列出已经删掉的分组。
 */
interface Boot {
  theme?: string;
  hotkey?: string;
}

interface Row {
  kind: "group" | "snap" | "main";
  id: number;
  name: string;
  /** `null` = 未知（没算出来 / 脏）：显示 `…`，不许当 0 */
  count: number | null;
}

export function PaletteWindow() {
  const t = useT();
  const boot = (window as unknown as { __AM_PALETTE__?: Boot }).__AM_PALETTE__ ?? {};
  const [data, setData] = useState<PaletteData | null>(null);
  const [err, setErr] = useState<string | null>(null);
  const [q, setQ] = useState("");
  const [cursor, setCursor] = useState(0);
  const [busy, setBusy] = useState(false);
  const inputRef = useRef<HTMLInputElement | null>(null);
  const listRef = useRef<HTMLDivElement | null>(null);

  /* 主题：和板窗同一条口径（主窗当前主题由 Rust 塞进 boot） */
  useEffect(() => {
    document.documentElement.dataset.theme = boot.theme === "light" ? "light" : "dark";
    document.body.classList.add("pal-body");
    document.documentElement.classList.add("pal-body");
    return () => {
      document.body.classList.remove("pal-body");
      document.documentElement.classList.remove("pal-body");
    };
  }, [boot.theme]);

  const load = useCallback(() => {
    void source
      .paletteData()
      .then((d) => {
        setData(d);
        setErr(null);
      })
      .catch((e: unknown) => setErr(String((e as Error)?.message ?? e)));
  }, []);

  /* 首次 + 每次被唤起：清空输入、重拉候选、光标回到第一行 */
  useEffect(() => {
    load();
    const off = onAppEvent<null>("palette://wake", () => {
      setQ("");
      setCursor(0);
      setErr(null);
      load();
      requestAnimationFrame(() => inputRef.current?.focus());
    });
    requestAnimationFrame(() => inputRef.current?.focus());
    return off;
  }, [load]);

  const rows = useMemo<Row[]>(() => {
    const groups: Row[] = (data?.groups ?? []).map((g) => ({
      kind: "group" as const,
      id: g.id,
      name: g.name,
      count: g.count,
    }));
    const snaps: Row[] = (data?.snaps ?? []).map((s) => ({
      kind: "snap" as const,
      id: s.id,
      name: s.name,
      count: s.count,
    }));
    const needle = q.trim().toLowerCase();
    const hit = (r: Row) => !needle || r.name.toLowerCase().includes(needle);
    return [...groups.filter(hit), ...snaps.filter(hit)];
  }, [data, q]);

  /* "打开主页面"永远排在最后：它是退路，不该抢第一条的位置 */
  const all = useMemo<Row[]>(
    () => [...rows, { kind: "main", id: 0, name: t("palette.main"), count: 0 }],
    [rows, t]
  );

  useEffect(() => {
    setCursor((c) => Math.min(c, Math.max(0, all.length - 1)));
  }, [all.length]);

  useEffect(() => {
    listRef.current?.querySelector<HTMLElement>(".pal-row.on")?.scrollIntoView({ block: "nearest" });
  }, [cursor]);

  const close = useCallback(() => {
    void source.paletteClose().catch(() => {});
  }, []);

  const run = useCallback(
    (r: Row | undefined) => {
      if (!r || busy) return;
      if (r.kind === "main") {
        void source.paletteMain().catch(() => {});
        return;
      }
      setBusy(true);
      const p = source.shelfOpen(r.id);
      void p
        .then(() => close())
        .catch((e: unknown) => setErr(String((e as Error)?.message ?? e)))
        .finally(() => setBusy(false));
    },
    [busy, close]
  );

  const onKey = (e: React.KeyboardEvent) => {
    if (e.key === "ArrowDown") {
      e.preventDefault();
      setCursor((c) => (all.length ? (c + 1) % all.length : 0));
    } else if (e.key === "ArrowUp") {
      e.preventDefault();
      setCursor((c) => (all.length ? (c - 1 + all.length) % all.length : 0));
    } else if (e.key === "Enter") {
      e.preventDefault();
      run(all[cursor]);
    } else if (e.key === "Escape") {
      e.preventDefault();
      close();
    }
  };

  return (
    <div className="pal-root">
      <div className="pal-panel" role="dialog" aria-label={t("palette.title")}>
        <div className="pal-head" data-tauri-drag-region>
          <Search size={14} strokeWidth={1.7} className="pal-ico" />
          <input
            ref={inputRef}
            className="pal-input"
            value={q}
            placeholder={t("palette.placeholder")}
            onChange={(e) => {
              setQ(e.target.value);
              setCursor(0);
            }}
            onKeyDown={onKey}
            spellCheck={false}
            autoComplete="off"
          />
          <span className="pal-kbd mono">{boot.hotkey || "Ctrl+K"}</span>
        </div>

        <div className="pal-list" ref={listRef} role="listbox">
          {err && <div className="pal-empty bad">{t("palette.error", { msg: err })}</div>}
          {!err && !data && <div className="pal-empty">{t("palette.loading")}</div>}
          {!err && data && !rows.length && (
            <div className="pal-empty">{t("palette.empty")}</div>
          )}
          {all.map((r, i) => (
            <button
              key={`${r.kind}-${r.id}`}
              role="option"
              aria-selected={i === cursor}
              className={`pal-row ${i === cursor ? "on" : ""} ${r.kind === "main" ? "pal-row-main" : ""}`}
              onMouseEnter={() => setCursor(i)}
              onClick={() => setCursor(i)}
              onDoubleClick={() => run(r)}
            >
              <span className="pal-row-ico">
                {r.kind === "group" ? (
                  <Folder size={13} strokeWidth={1.6} />
                ) : r.kind === "snap" ? (
                  <Layers size={13} strokeWidth={1.6} />
                ) : (
                  <MonitorUp size={13} strokeWidth={1.6} />
                )}
              </span>
              <span className="pal-row-name">{r.name}</span>
              {r.kind !== "main" && (
                <span className="pal-row-meta mono">
                  {r.kind === "group" ? t("palette.kind_group") : t("palette.kind_snap")}
                  {r.count === 0 ? "" : ` · ${fmtCount(r.count)}`}
                </span>
              )}
              {i === cursor && <CornerDownLeft size={11} strokeWidth={1.8} className="pal-row-enter" />}
            </button>
          ))}
        </div>

        <div className="pal-foot">
          <span>
            <kbd>↑</kbd>
            <kbd>↓</kbd> {t("palette.foot_move")}
          </span>
          <span>
            <kbd>Enter</kbd> / {t("palette.foot_dbl")} {t("palette.foot_open")}
          </span>
          <span>
            <kbd>Esc</kbd> {t("palette.foot_close")}
          </span>
        </div>
      </div>
    </div>
  );
}
