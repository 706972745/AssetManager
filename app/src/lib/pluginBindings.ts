/**
 * 插件宿主交互绑定的**纯逻辑 + 模块级快照**（AM-0055）。
 *
 * 职责：
 *  - 保存 `am_plugin_bindings` 的结果（`open` / `thumb` / `hotkeys` 生效表），给
 *    `thumbs.ts`、`Views`、`Chrome`、`App` 提供同一份真相；
 *  - 纯函数：回环面板 URL 校验、组合键归一/匹配、绑定查询 —— 单测直接 import 本文件
 *    （不引 React，node --test 能直接跑）。
 *
 * 为什么不放 React context：`canThumb()` 这类工具函数在组件树外也要用；模块级快照 +
 * `usePluginBindings()`（`useSyncExternalStore`）比逐层透传属性省心且不会漏。
 */

import type { PluginBindingsMap, PluginHotkeyBinding } from "../types";

export const EMPTY_BINDINGS: PluginBindingsMap = { open: {}, thumb: {}, hotkeys: [] };

let current: PluginBindingsMap = EMPTY_BINDINGS;
const listeners = new Set<() => void>();

/** 当前生效绑定表（只读） */
export function getPluginBindings(): PluginBindingsMap {
  return current;
}

/** 更新绑定表（后端 `am_plugin_bindings` 回来后、以及 `plugins:changed` 重拉后调用） */
export function setPluginBindings(next: PluginBindingsMap | null | undefined): void {
  const b = next ?? EMPTY_BINDINGS;
  current = {
    open: b.open && typeof b.open === "object" ? b.open : {},
    thumb: b.thumb && typeof b.thumb === "object" ? b.thumb : {},
    hotkeys: Array.isArray(b.hotkeys) ? b.hotkeys : [],
  };
  for (const fn of [...listeners]) {
    try {
      fn();
    } catch {
      /* 订阅者出错不影响其它订阅者 */
    }
  }
}

export function subscribePluginBindings(fn: () => void): () => void {
  listeners.add(fn);
  return () => {
    listeners.delete(fn);
  };
}

function extOf(nameOrExt: string): string {
  const s = String(nameOrExt || "").trim().toLowerCase();
  const i = s.lastIndexOf(".");
  return i >= 0 ? s.slice(i + 1) : s.replace(/^\.+/, "");
}

/** 这个素材的扩展名是否绑定了查看插件（`bindings.open`） */
export function viewerPluginFor(extOrName: string, b: PluginBindingsMap = current): string | undefined {
  const e = extOf(extOrName);
  return e ? b.open[e] : undefined;
}

/** 这个扩展名是否由插件提供缩略图（`bindings.thumb`） */
export function isPluginThumbExt(extOrName: string, b: PluginBindingsMap = current): boolean {
  const e = extOf(extOrName);
  return !!e && Object.prototype.hasOwnProperty.call(b.thumb, e);
}

/**
 * 插件 `panel` 消息里的 URL 必须是**回环 http**（与后端 `classify_open_url == App` 同口径）。
 * 前端再做一道：只允许 `http://127.0.0.1:<port>/…` 或 `http://localhost:<port>/…`。
 */
export function isLoopbackPanelUrl(raw: string): boolean {
  if (typeof raw !== "string" || !raw) return false;
  try {
    const u = new URL(raw);
    if (u.protocol !== "http:") return false;
    if (u.hostname !== "127.0.0.1" && u.hostname !== "localhost") return false;
    return !!u.port;
  } catch {
    return false;
  }
}

/* ---------------- 组合键归一 / 匹配 ---------------- */

const NAMED_KEYS = new Map<string, string>(
  [
    "ArrowLeft",
    "ArrowRight",
    "ArrowUp",
    "ArrowDown",
    "Escape",
    "Enter",
    "Space",
    "Tab",
    "Backspace",
    "Delete",
    "Home",
    "End",
    "PageUp",
    "PageDown",
    "Insert",
    ...Array.from({ length: 24 }, (_, i) => `F${i + 1}`),
  ].map((k) => [k.toLowerCase(), k])
);

function normKeyToken(tok: string): string | null {
  if (tok === " ") return "Space";
  const t = tok.trim();
  if (!t) return null;
  if (t.toLowerCase() === "space" || t.toLowerCase() === "spacebar") return "Space";
  const named = NAMED_KEYS.get(t.toLowerCase());
  if (named) return named;
  if (t.length === 1) return t.toUpperCase();
  return t;
}

/**
 * 清单里的组合键文本 → 规范形（`Ctrl+Alt+E`）：修饰键顺序固定 Ctrl→Alt→Shift→Meta，
 * 主键按 `NAMED_KEYS` 规范化。解析不出主键 → null（该热键无效，被丢弃）。
 */
export function normalizeCombo(spec: string): string | null {
  if (typeof spec !== "string" || !spec.trim()) return null;
  const parts = spec.split("+").map((s) => s.trim());
  let ctrl = false;
  let alt = false;
  let shift = false;
  let meta = false;
  let key: string | null = null;
  for (const p of parts) {
    const low = p.toLowerCase();
    if (low === "ctrl" || low === "control") ctrl = true;
    else if (low === "alt" || low === "option") alt = true;
    else if (low === "shift") shift = true;
    else if (low === "meta" || low === "win" || low === "cmd" || low === "command" || low === "super")
      meta = true;
    else {
      const k = normKeyToken(p);
      if (!k) return null;
      key = k;
    }
  }
  if (!key) return null;
  const mods: string[] = [];
  if (ctrl) mods.push("Ctrl");
  if (alt) mods.push("Alt");
  if (shift) mods.push("Shift");
  if (meta) mods.push("Meta");
  return [...mods, key].join("+");
}

/** 键盘事件 → 规范形（与 `normalizeCombo` 同一套顺序） */
export function comboOfEvent(e: {
  key: string;
  ctrlKey: boolean;
  metaKey: boolean;
  altKey: boolean;
  shiftKey: boolean;
}): string | null {
  const key = normKeyToken(e.key);
  if (!key) return null;
  const mods: string[] = [];
  if (e.ctrlKey) mods.push("Ctrl");
  if (e.altKey) mods.push("Alt");
  if (e.shiftKey) mods.push("Shift");
  if (e.metaKey) mods.push("Meta");
  return [...mods, key].join("+");
}

/**
 * 在主窗 keydown 里找一个匹配的插件热键。
 *
 * 安全闸：**必须带 Ctrl / Alt / Meta 至少一个修饰键**才触发 —— 不带修饰键的插件热键
 * 等于把普通打字/单键操作抢走；输入框/文本编辑场景由调用方提前放行。
 */
export function matchHotkey(
  hotkeys: PluginHotkeyBinding[],
  e: { key: string; ctrlKey: boolean; metaKey: boolean; altKey: boolean; shiftKey: boolean }
): PluginHotkeyBinding | undefined {
  if (!hotkeys || !hotkeys.length) return undefined;
  if (!e.ctrlKey && !e.metaKey && !e.altKey) return undefined;
  const evt = comboOfEvent(e);
  if (!evt) return undefined;
  for (const h of hotkeys) {
    if (!h || !h.key) continue;
    if (normalizeCombo(h.key) === evt) return h;
  }
  return undefined;
}
