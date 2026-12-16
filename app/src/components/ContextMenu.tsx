import { useEffect, useLayoutEffect, useRef, useState, type ReactNode } from "react";
import { createPortal } from "react-dom";
import { motion } from "motion/react";
import { ChevronRight } from "lucide-react";
import { Icon } from "./ui";
import { springSnappy } from "../design/springs";

/**
 * 自绘右键菜单。
 *
 * 为什么要自己做：WebView2 在页面空白处右键会弹出「返回 / 刷新 / 另存为 / 打印 / 更多工具」
 * 这套浏览器菜单（owner 2026-11-16 截图），它跟桌面软件完全不是一回事。
 * 样式照 FontManager 的 `.ctx-menu`：208 宽、4 圆角、5 内距、30 高行、1px 分隔线。
 */

export type CtxItem =
  | {
      kind?: "item";
      label: string;
      icon?: string;
      shortcut?: string;
      danger?: boolean;
      disabled?: boolean;
      action: () => void;
      /**
       * 二级菜单（2026-11-25 owner：「加入分组 / 加入快照」要**悬停**展开，不是点开）。
       * 命中后主菜单左侧弹一块固定面板；子项点击执行自己的 action 并收掉整张菜单。
       */
      sub?: CtxItem[];
    }
  | { kind: "separator" }
  | { kind: "heading"; label: string }
  /**
   * 一排色块（AM-0014：灵感板关联线的自定义颜色）。
   *
   * 为什么做成菜单里的一行而不是二级菜单：改色是"点一下就完事"的动作，弹二级面板
   * 多一次悬停/点击、还会被贴图窗那种小窗口裁掉。
   * `value` = 当前值；`options[].value` = 落库值（`""` = 默认），`options[].css` = 色块预览色
   * （允许 CSS 变量 —— 「默认」那块得跟着主题/强调色走，不能写死一个色值）。
   */
  | {
      kind: "swatches";
      label: string;
      value: string;
      options: { value: string; css: string; title?: string }[];
      pick: (value: string) => void;
    }
  /**
   * 只读信息行（「所属标签 / 所属分组」）。
   *
   * 数据是异步来的：菜单必须先弹出来，不能等 SQL。所以 `load` 由菜单挂载后
   * 自己去跑，跑完只填文字；失败静默落成 `empty`，不弹错误框、也不关菜单。
   * 渲染成 div 而不是 button —— 点上去没有动作，也不会触发 onClose。
   */
  | {
      kind: "info";
      label: string;
      load: () => Promise<string>;
      empty?: string;
    };

export interface CtxState {
  x: number;
  y: number;
  items: CtxItem[];
  /**
   * 这个菜单是谁弹的（"coll" = 分组行 / "tag" = 标签行 / 其它不填）。
   *
   * 用途只有一个：侧栏那两个停靠面板的「保持展开」要**按来源**判断。
   * 以前写的是 `hold={!!ctx}` —— 于是右键**任何东西**（素材、空白、快照）
   * 都会把分组和标签两个面板同时展开（owner 2026-11-18 报的 bug）。
   */
  source?: string;
}

/**
 * 只读信息行。挂载后才取数，所以菜单不会被 SQL 卡住弹出。
 * 加载中显示 `…`，失败显示 `empty`（调用方传「无」）。
 */
function CtxInfoRow({ item }: { item: Extract<CtxItem, { kind: "info" }> }) {
  const [text, setText] = useState<string | null>(null);

  useEffect(() => {
    let alive = true;
    void item
      .load()
      .then((v) => {
        if (alive) setText(v);
      })
      .catch(() => {
        if (alive) setText(item.empty ?? "—");
      });
    return () => {
      alive = false;
    };
  }, [item]);

  return (
    <div className="ctx-info" role="note" title={text ?? undefined}>
      <span className="ctx-info-k">{item.label}</span>
      <span className={`ctx-info-v${text == null ? " pending" : ""}`}>{text ?? "…"}</span>
    </div>
  );
}

export function ContextMenu({ state, onClose }: { state: CtxState; onClose: () => void }) {
  const ref = useRef<HTMLDivElement>(null);
  const subRef = useRef<HTMLDivElement>(null);
  const triggerRef = useRef<HTMLElement | null>(null);
  const subTimer = useRef<number | null>(null);
  const [sub, setSub] = useState<{ items: CtxItem[]; left: number; top: number } | null>(null);
  const [pos, setPos] = useState({ x: state.x, y: state.y });
  /* 窗口很小时（贴图窗被缩到角落）用紧凑行高：菜单比窗口还高时只能滚，
     但每行矮 6px 就能少滚好几屏。

     **判据是"量出来的高度"，不是窗口尺寸猜的**（0.7.0 修）：以前写
     `innerWidth < 300 || innerHeight < 420`，而贴图窗最常用的 342px 固定尺寸
     两个条件都不满足 —— 紧凑样式一次都没生效，owner 报的「贴图右键菜单被遮挡」
     就等于没修。现在先按普通行高渲染，量完发现放不下才切紧凑（见下面的 place）。 */
  const [dense, setDense] = useState(
    typeof window !== "undefined" && window.innerHeight < 300
  );

  /* 贴边翻转：菜单不能被窗口右缘/下缘切掉。
     量尺寸用 offsetWidth/offsetHeight（布局尺寸），不用 getBoundingClientRect ——
     入场时菜单带着 scale(0.96)，getBoundingClientRect 会把缩放算进去，
     贴右下角时就会多留 4% 的缝。 */
  useLayoutEffect(() => {
    const el = ref.current;
    if (!el) return;
    const place = () => {
      const w = el.offsetWidth;
      const h = el.offsetHeight;
      setPos({
        x: Math.max(6, Math.min(state.x, window.innerWidth - w - 6)),
        y: Math.max(6, Math.min(state.y, window.innerHeight - h - 6)),
      });
    };
    /* 先判"放不放得下"：普通行高下量出来比视口还高，就切紧凑再量（dense 变化会
       重跑本 effect）。只切一次 —— dense 已经是 true 时不再往上加。 */
    if (!dense && el.offsetHeight > window.innerHeight - 8) {
      setDense(true);
      return;
    }
    place();
    /* 信息段（所属标签/分组）是异步填进来的，菜单会变高 —— 光在挂载时量一次，
       贴到窗口下缘的菜单长高后会有一截跑到屏幕外。尺寸一变就重新贴边。 */
    const ro = new ResizeObserver(place);
    ro.observe(el);
    return () => ro.disconnect();
  }, [state, dense]);

  /* 二级面板的**垂直**贴边（0.7.0）。主菜单有 `place()` 兜着，二级面板没有 ——
     它向上弹时 `top` 直接取触发行的 top，项一多就顶出窗口下缘。
     贴图窗只有 342px 高（`.ctx-sub` 的 max-height 还是 320px），
     「加到灵感板 ▸ 六块板」那种面板一贴边就被裁掉半截，正是 owner 报的"有些看不到内容"。
     `translate(-100%, -6px)` 里那 -6 也要算进来，否则视觉顶边会多出 6px 压到窗口外沿。 */
  useLayoutEffect(() => {
    const el = subRef.current;
    if (!el || !sub) return;
    const h = el.offsetHeight;
    /* 视觉顶边 = top - 6，底边 = top - 6 + h；两头各留 6px 边距 */
    const top = Math.max(12, Math.min(sub.top, window.innerHeight - h));
    if (top !== sub.top) setSub((s) => (s ? { ...s, top } : s));
  }, [sub]);

  useEffect(() => {
    const outside = (e: MouseEvent) => {
      const t = e.target as Node;
      if (!ref.current?.contains(t) && !subRef.current?.contains(t)) onClose();
    };
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        // 同 window 上的全局快捷键监听也要挡掉（见 WORKLOG §10.5 #16）
        e.preventDefault();
        e.stopImmediatePropagation();
        onClose();
      }
    };
    const close = () => onClose();
    /* 页面滚动就关菜单（菜单是 fixed 定位，页面一滚它就悬空了）。
       但**菜单自己内部的滚动不能关** —— 贴图窗口很小，菜单项多到超出窗口高度，
       用户只能靠滚轮往下翻；以前这里一律 close，表现就是"菜单显示不全又滚不动"
       （owner 2026-11-18 报的）。 */
    const onScroll = (e: Event) => {
      const t = e.target;
      if (t instanceof Node && ref.current?.contains(t)) return;
      close();
    };
    window.addEventListener("mousedown", outside, true);
    window.addEventListener("keydown", onKey, true);
    window.addEventListener("resize", close);
    window.addEventListener("blur", close);
    window.addEventListener("scroll", onScroll, true);
    return () => {
      window.removeEventListener("mousedown", outside, true);
      window.removeEventListener("keydown", onKey, true);
      window.removeEventListener("resize", close);
      window.removeEventListener("blur", close);
      window.removeEventListener("scroll", onScroll, true);
    };
  }, [onClose]);

  const pick = (it: Extract<CtxItem, { kind?: "item" }>) => {
    if (it.disabled) return;
    onClose();
    it.action();
  };

  /* 二级面板（「加入分组 / 加入快照」）：悬停即开，240ms 宽限后才收 —— 与顶栏筛选同一套手感 */
  const keepSub = () => {
    if (subTimer.current !== null) {
      window.clearTimeout(subTimer.current);
      subTimer.current = null;
    }
  };
  const openSub = (el: HTMLElement, items: CtxItem[]) => {
    keepSub();
    triggerRef.current = el;
    const r = el.getBoundingClientRect();
    /* 面板固定 208 宽、向左弹（-100% - 6px）；贴窗口左缘时留 220px 给它
       （208 + 2×6 间隙），否则面板左沿会压在窗口边上 */
    setSub({ items, left: Math.max(220, r.left), top: r.top });
  };
  const closeSubSoon = () => {
    keepSub();
    subTimer.current = window.setTimeout(() => {
      if (!triggerRef.current?.matches(":hover") && !subRef.current?.matches(":hover")) setSub(null);
      subTimer.current = null;
    }, 240);
  };

  const renderRow = (it: CtxItem, i: number, inSub = false): ReactNode => {
    if (it.kind === "separator") return <div className="ctx-sep" key={`s-${i}`} />;
    if (it.kind === "heading")
      return (
        <div className="ctx-heading" key={`h-${i}`}>
          {it.label}
        </div>
      );
    if (it.kind === "info") return <CtxInfoRow key={`f-${i}`} item={it} />;
    /* 色块行（AM-0014）：点色块 = 选这个值。菜单照例收掉（和点普通菜单项一样），
       动作交给调用方的 `pick`。色块的颜色是内联的（`--accent` 或 `#rrggbb`），
       CSS 只管形状与选中环。 */
    if (it.kind === "swatches")
      return (
        <div className="ctx-swatches" key={`w-${i}`} role="group" aria-label={it.label}>
          <div className="ctx-swatches-k">{it.label}</div>
          <div className="ctx-swatches-row">
            {it.options.map((o) => (
              <button
                key={o.value || "default"}
                type="button"
                className={`ctx-sw ${o.value === it.value ? "on" : ""}`}
                style={{ background: o.css }}
                title={o.title ?? (o.value || undefined)}
                aria-pressed={o.value === it.value}
                onClick={(e) => {
                  e.stopPropagation();
                  onClose();
                  it.pick(o.value);
                }}
              />
            ))}
          </div>
        </div>
      );
    const hasSub = !!(it.sub && it.sub.length);
    return (
      <button
        key={`i-${i}`}
        className={`ctx-item ${it.danger ? "danger" : ""} ${hasSub ? "has-sub" : ""}`}
        role="menuitem"
        aria-haspopup={hasSub || undefined}
        disabled={it.disabled}
        onClick={(e) => {
          e.stopPropagation();
          /* 有子菜单：点击只负责展开/收起，不执行动作（动作在子项里） */
          if (hasSub && !inSub) {
            if (sub) setSub(null);
            else openSub(e.currentTarget, it.sub!);
            return;
          }
          pick(it);
        }}
        onMouseEnter={(e) => {
          if (hasSub && !inSub) openSub(e.currentTarget, it.sub!);
        }}
        onMouseLeave={() => {
          if (hasSub && !inSub) closeSubSoon();
        }}
      >
        {it.icon ? (
          <span className="ctx-icon">
            <Icon name={it.icon} size={13} stroke={1.5} />
          </span>
        ) : (
          <span className="ctx-icon" />
        )}
        <span className="ctx-label">{it.label}</span>
        {it.shortcut && <span className="ctx-kbd mono">{it.shortcut}</span>}
        {hasSub && !inSub && (
          <ChevronRight size={12} strokeWidth={1.6} className="ctx-arrow" aria-hidden />
        )}
      </button>
    );
  };

  return createPortal(
    <>
      <motion.div
        className={`ctx-menu ${dense ? "ctx-dense" : ""}`}
        ref={ref}
        style={{ left: pos.x, top: pos.y }}
        role="menu"
        /* 入场与 FontManager .ctx-menu 逐值一致：从左上角 0.96 弹出 4px，
           弹簧收口（用户对两个软件的手感要求是同一种）。 */
        initial={{ opacity: 0, scale: 0.96, y: -4 }}
        animate={{ opacity: 1, scale: 1, y: 0 }}
        transition={springSnappy}
      >
        {state.items.map((it, i) => renderRow(it, i))}
      </motion.div>
      {sub && (
        /* **不能是 motion.div**（2026-11-26 实测）：motion 会把 transform 写成内联
           `translateX(0) scale(1)`，直接盖掉 CSS 里那条「向左弹 -100%」——二级面板
           于是压在主菜单上往右伸。入场动效交给 `.ctx-sub` 的 CSS keyframes。 */
        <div
          ref={subRef}
          className={`ctx-menu ctx-sub ${dense ? "ctx-dense" : ""}`}
          style={{ left: sub.left, top: sub.top }}
          role="menu"
          onMouseEnter={keepSub}
          onMouseLeave={closeSubSoon}
        >
          {sub.items.map((it, i) => renderRow(it, i, true))}
        </div>
      )}
    </>,
    document.body
  );
}
