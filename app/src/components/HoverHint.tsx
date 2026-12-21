/**
 * 悬停提示气泡 —— 样式与交互**以 FontManager 的 `HoverHintHost` / `.hover-hint` 为准**
 * （owner 2026-12-21：「所有的这些悬停提示文本样式和字体大小颜色等，参考 FontManager
 * 的悬停提示文本的样式和字体大小/颜色；包括截图和灵感板中的所有悬停文本样式都统一，
 * 以后也是如此」）。
 *
 * 同一套规格（与 FontManager 逐项对齐）：
 *   · 视觉：12px / line-height 1.45 / `--text-secondary` 灰字 / `--e3` 底 /
 *          1px `--glass-border` / 圆角 `--r-4`(4px) / padding 6px 10px / max-width 280px /
 *          ground+mass+ambient 三层阴影 / `pre-line` 换行（CSS 在 `.hover-hint`）
 *   · 等待：首次悬停 1 秒；「指针移走」关掉后 2 秒内挨个看下一条只等 120ms（skip delay）
 *   · 抑制：正在打字（输入框/文本域/contenteditable 聚焦）时不弹；右键菜单开着时不弹
 *
 * 接管两种来源（走事件委托，不逐个包组件）：
 *   ① `data-hint-text="已经拼好的文案"`（优先；可含 \n 多行）
 *   ② 元素自带的原生 `title` 属性 —— 悬停时暂存到 `data-hint-title-stash` 并移除 `title`
 *      （系统灰白气泡不再出现），指针离开 / 隐藏时原样还原。这样全项目 170+ 处 `title=`
 *      不用改 JSX 就能统一；未悬停时 `title` 仍在（无障碍 / 既有测试读属性不受影响）。
 *
 * 全窗口共用：在 `main.tsx` 统一挂一次（主窗 / 灵感板 / 贴图窗 / 命令面板 / 旧 Web 截图窗）。
 */
import { useEffect, useLayoutEffect, useRef, useState } from "react";
import { createPortal } from "react-dom";

/** 首次悬停等待（与 FontManager `HINT_DELAY` 同值） */
const HINT_DELAY = 1000;
/** 「挨个看」快速通道（FontManager `HINT_SKIP_DELAY`） */
const HINT_SKIP_DELAY = 120;
/** 上一条关闭后多久内算同一次浏览（FontManager `HINT_SKIP_WINDOW`） */
const HINT_SKIP_WINDOW = 2000;
/** 与锚点的间距 */
const GAP = 8;
/** 距窗口边缘的最小留白 */
const EDGE = 8;

/** `data-hint-text` 优先，其次原生 `title` */
const HINT_SELECTOR = "[data-hint-text],[title]";
/** 被我们临时摘下来的原始 title（含首尾空白原样保存，离开时还原） */
const STASH_ATTR = "data-hint-title-stash";

interface Shown {
  text: string;
  /** 触发那一刻的矩形：延迟 1 秒后按钮可能已经滚走了 */
  rect: { left: number; top: number; width: number; height: number };
}

/** 焦点是不是在「正在打字」的控件里（同 FontManager：滑条/勾选框不算） */
function isTypingTarget(el: Element | null): boolean {
  if (!el) return false;
  if (el instanceof HTMLTextAreaElement) return true;
  if (el instanceof HTMLElement && el.isContentEditable) return true;
  if (el instanceof HTMLInputElement) {
    return el.type !== "range" && el.type !== "checkbox" && el.type !== "radio";
  }
  return false;
}

/** 自绘右键菜单开着时不再弹（同 FontManager 的 `isContextMenuOpen()`） */
function suppressed(): boolean {
  return !!document.querySelector(".ctx-menu");
}

/** 取 `title` 的待显示文案并把它从 DOM 上摘下来（阻止系统原生气泡） */
function stashTitle(el: HTMLElement): void {
  const raw = el.getAttribute("title");
  if (raw == null) return;
  el.removeAttribute("title");
  el.setAttribute(STASH_ATTR, raw);
}

/** 还原被摘下的 `title`（元素已卸载 / 未被我们摘过则什么也不做） */
function restoreTitle(el: HTMLElement | null): void {
  if (!el || !el.isConnected) return;
  const raw = el.getAttribute(STASH_ATTR);
  if (raw == null) return;
  el.removeAttribute(STASH_ATTR);
  if (!el.hasAttribute("title")) el.setAttribute("title", raw);
}

/** 读文案：`data-hint-text` 优先，其次是此刻 DOM 上的 `title` */
function hintTextOf(el: HTMLElement): string | null {
  const literal = el.getAttribute("data-hint-text");
  if (literal != null) return literal.trim() ? literal : null;
  /* 悬停时 `title` 已被摘到 stash 里，这里两处都读（React 重渲写回新 title 时优先用新值） */
  const t = el.getAttribute("title") ?? el.getAttribute(STASH_ATTR);
  if (t == null) return null;
  return t.trim() ? t : null;
}

function Bubble({ shown }: { shown: Shown }) {
  const ref = useRef<HTMLDivElement>(null);
  const [pos, setPos] = useState<{ left: number; top: number } | null>(null);

  useLayoutEffect(() => {
    const el = ref.current;
    if (!el) return;
    const w = el.offsetWidth;
    const h = el.offsetHeight;
    const { rect } = shown;
    /* 优先放上方，但上方剩不下「气泡 + 呼吸」就翻到下方（顶栏按钮上方是标题栏，
       贴着放会压住标题栏）—— 与 FontManager 同一条定位规则 */
    const above = rect.top - GAP - h;
    const top =
      above >= EDGE + 24
        ? above
        : Math.min(rect.top + rect.height + GAP, window.innerHeight - h - EDGE);
    const left = Math.min(
      Math.max(EDGE, rect.left + rect.width / 2 - w / 2),
      Math.max(EDGE, window.innerWidth - w - EDGE),
    );
    setPos({ left, top });
  }, [shown]);

  return (
    <div
      ref={ref}
      /* 量到尺寸之前先放到屏幕外，避免第一帧闪在左上角 */
      className={`hover-hint${pos ? " on" : ""}`}
      style={pos ? { left: pos.left, top: pos.top } : { left: -9999, top: -9999 }}
      role="tooltip"
    >
      {shown.text}
    </div>
  );
}

export function HoverHintHost() {
  const [shown, setShown] = useState<Shown | null>(null);
  /* 回调里要立刻判断「已经显示了没」，state 读到的会是旧值 */
  const shownRef = useRef<Shown | null>(null);

  useEffect(() => {
    let timer: number | undefined;
    let pending: HTMLElement | null = null;
    let shownEl: HTMLElement | null = null;
    /** 上一条气泡是「指针移走」关掉的时刻（只有这种关法才给下一条走 120ms 快速通道） */
    let lastClosedAt: number | null = null;

    const cancelTimer = () => {
      if (timer !== undefined) {
        window.clearTimeout(timer);
        timer = undefined;
      }
      if (pending) {
        restoreTitle(pending);
        pending = null;
      }
    };

    /** warm=true：指针移走关掉的，记下时刻让下一条走快速通道 */
    const close = (warm: boolean) => {
      cancelTimer();
      if (shownEl) {
        restoreTitle(shownEl);
        shownEl = null;
      }
      if (!shownRef.current) return; // 没显示就不 setState，避免划过时狂重渲染
      shownRef.current = null;
      setShown(null);
      if (warm) lastClosedAt = Date.now();
    };
    /** 无参版：给 pointerdown / keydown / scroll / blur / pointerleave 当监听器 */
    const hide = () => close(false);

    const fire = () => {
      timer = undefined;
      const el = pending;
      if (!el || !el.isConnected) {
        pending = null;
        return;
      }
      if (suppressed()) {
        restoreTitle(el);
        pending = null;
        return;
      }
      // 悬停的正是用户正在输入的那个框：别弹，会挡住正在敲的字
      if (el === document.activeElement && isTypingTarget(el)) {
        restoreTitle(el);
        pending = null;
        return;
      }
      /* 悬停期间 React 重渲染若把 title 写回来了（props 变了），这里再摘一次并更新暂存 */
      if (el.getAttribute("title") != null) stashTitle(el);
      const text = hintTextOf(el);
      if (!text) {
        restoreTitle(el);
        pending = null;
        return;
      }
      const r = el.getBoundingClientRect();
      const next: Shown = {
        text,
        rect: { left: r.left, top: r.top, width: r.width, height: r.height },
      };
      pending = null;
      shownEl = el;
      shownRef.current = next;
      setShown(next);
    };

    const onOver = (e: PointerEvent) => {
      // 触屏 / 触控笔没有"悬停"概念，弹出来反而挡视线
      if (e.pointerType && e.pointerType !== "mouse") return;
      const el = (e.target as Element | null)?.closest?.(HINT_SELECTOR) as HTMLElement | null;
      // 在同一个按钮内部（图标 → 文字）移动：不算离开，也不重新计时
      const from = e.relatedTarget as Element | null;
      if (el && from && el.contains(from)) return;
      if (!el) {
        hide();
        return;
      }
      if (el === shownEl || el === pending) return;
      cancelTimer();
      if (shownRef.current) {
        // 从「正在显示的那个按钮」直接挪到另一个按钮：最典型的挨个看，走快速通道
        restoreTitle(shownEl);
        shownEl = null;
        shownRef.current = null;
        setShown(null);
        lastClosedAt = Date.now();
      }
      /* 一进来就把原生 title 摘掉，别等 1 秒后系统气泡先弹出来 */
      stashTitle(el);
      pending = el;
      const gap = lastClosedAt == null ? HINT_DELAY : Math.max(0, Date.now() - lastClosedAt);
      timer = window.setTimeout(
        fire,
        lastClosedAt == null || gap >= HINT_SKIP_WINDOW ? HINT_DELAY : HINT_SKIP_DELAY,
      );
    };

    const onOut = (e: PointerEvent) => {
      const to = e.relatedTarget as Element | null;
      const keep =
        to &&
        ((pending && to.closest?.(HINT_SELECTOR) === pending) ||
          (shownEl && to.closest?.(HINT_SELECTOR) === shownEl));
      if (keep) return;
      close(true);
    };

    document.addEventListener("pointerover", onOver, true);
    document.addEventListener("pointerout", onOut, true);
    /* 以下任意一种都说明"用户已经不是在看的这个按钮了"（同 FontManager） */
    window.addEventListener("pointerdown", hide, true);
    window.addEventListener("keydown", hide, true);
    window.addEventListener("scroll", hide, true);
    window.addEventListener("blur", hide);
    document.addEventListener("pointerleave", hide);

    return () => {
      cancelTimer();
      if (shownEl) restoreTitle(shownEl);
      document.removeEventListener("pointerover", onOver, true);
      document.removeEventListener("pointerout", onOut, true);
      window.removeEventListener("pointerdown", hide, true);
      window.removeEventListener("keydown", hide, true);
      window.removeEventListener("scroll", hide, true);
      window.removeEventListener("blur", hide);
      document.removeEventListener("pointerleave", hide);
    };
  }, []);

  return createPortal(shown ? <Bubble key="hover-hint" shown={shown} /> : null, document.body);
}
