import { useEffect, useLayoutEffect, useRef, useState } from "react";
import { AnimatePresence, motion } from "motion/react";
import { scrimFade, springSnappy } from "../design/springs";
import { useT, type TKey } from "../lib/i18n";

/**
 * 快捷键一览（侧栏底部「快捷键」进入）。
 *
 * 为什么单独一个面板而不是 toast：以前点侧栏是把一长串快捷键塞进 toast，
 * 一屏读不完、还会挡住详情面板（owner 2026-11-17 截图指出）。
 * 现在照 FontManager 的快捷键面板做**双栏**：左栏浏览/选择，右栏文件/面板，
 * 每条都是**代码里真实注册过**的键（不写没实现的），键帽用同一套 `.kbd-set`。
 */

/** 键帽：字符串原样显示（Space / Ctrl / ←），`tk` 走翻译（"双击" 这类中文键名） */
type Cap = string | { tk: TKey };

interface Row {
  keys: Cap[];
  label: TKey;
  /** 补充说明（灰字，跟在标签后面） */
  hint?: TKey;
}

interface Group {
  title: TKey;
  rows: Row[];
}

/**
 * 全部组，**一个有顺序的**数组（左/右栏只是它的切分，见 `bestSplit()`）。
 *
 * 以前写成 `LEFT` / `RIGHT` 两个常量：左 17 行、右 52 行，左栏下面空一大块
 * （用户原话「左边的空白太多了」）。现在按**内容高度**在组边界上自动选切分点，
 * 语义顺序不动：浏览 → 选择 → 文件 → 截图 → 窗口 → 标注 → 板。
 *
 * 组的顺序也是**语义**（看与选在前，干活在后），不许为了配平把组乱序。
 */
const GROUPS: Group[] = [  {
    title: "shortcuts.grpBrowse",
    rows: [
      { keys: ["Space"], label: "shortcuts.r.preview" },
      { keys: ["B"], label: "shortcuts.r.peek", hint: "shortcuts.h.peek" },
      { keys: ["←", "→"], label: "shortcuts.r.prevNext", hint: "shortcuts.h.prevNext" },
      { keys: [{ tk: "shortcuts.kbdWheel" }], label: "shortcuts.r.zoom" },
      { keys: [{ tk: "shortcuts.kbdDouble" }], label: "shortcuts.r.zoomReset" },
      { keys: ["Esc"], label: "shortcuts.r.close" },
      { keys: [{ tk: "shortcuts.kbdDouble" }], label: "shortcuts.r.rename", hint: "shortcuts.h.rename" },
      { keys: ["Shift", { tk: "shortcuts.kbdTitle" }], label: "shortcuts.r.copyName", hint: "shortcuts.h.copyName" },
      /* 0.7.0：默认程序打开 + 从分组/快照开板 + 搜索/命令面板（都是主界面上的手势） */
      { keys: ["Shift", { tk: "shortcuts.kbdDouble" }], label: "shortcuts.r.openDefault", hint: "shortcuts.h.openDefault" },
      { keys: ["L"], label: "shortcuts.r.boardFromSel", hint: "shortcuts.h.boardFromSel" },
      { keys: ["Ctrl", "F"], label: "shortcuts.r.search" },
      /* 默认 Ctrl+K（owner 指定），不是 Ctrl+Shift+K —— 面板与实现必须成对（坑 #46） */
      { keys: ["Ctrl", "K"], label: "shortcuts.r.commandPalette", hint: "shortcuts.h.commandPalette" },
      /* 主窗的「打开设置」：`Ctrl+,` 和板窗同一个键，两边都该在面板里 */
      { keys: ["Ctrl", ","], label: "shortcuts.r.settings" },
    ],
  },
  {
    title: "shortcuts.grpSelect",
    rows: [
      { keys: ["Ctrl", { tk: "shortcuts.kbdClick" }], label: "shortcuts.r.toggleSelect" },
      { keys: ["Shift", { tk: "shortcuts.kbdClick" }], label: "shortcuts.r.rangeSelect" },
      { keys: [{ tk: "shortcuts.kbdDragBlank" }], label: "shortcuts.r.marquee" },
      { keys: ["Ctrl", "A"], label: "shortcuts.r.selectAll" },
    ],
  },
  /* ---- 以下原属"右栏：干活"（文件动作一律落在磁盘上的原文件，不是缩略图） ---- */
  {
    title: "shortcuts.grpFiles",
    rows: [
      { keys: [{ tk: "shortcuts.kbdDragOut" }], label: "shortcuts.r.dragOut", hint: "shortcuts.h.dragOut" },
      { keys: [{ tk: "shortcuts.kbdDragTree" }], label: "shortcuts.r.dragTree" },
      { keys: ["Ctrl", "C"], label: "app.menu.copy_file", hint: "shortcuts.h.copyFile" },
      { keys: ["Ctrl", "Z"], label: "app.cmd.undo" },
      /* AM-0023：重做（和撤销同一套栈，板窗里也吃这两个键） */
      { keys: ["Ctrl", "Shift", "Z"], label: "app.cmd.redo" },
      /* owner 2026-12-25：主窗 Delete = 删除选中的素材（进回收站） */
      { keys: ["Delete"], label: "shortcuts.r.deleteAsset", hint: "shortcuts.h.deleteAsset" },
      { keys: ["T"], label: "shortcuts.r.tag", hint: "shortcuts.h.tag" },
      { keys: [{ tk: "shortcuts.kbdRightClick" }], label: "shortcuts.r.contextInfo", hint: "shortcuts.h.contextInfo" },
      { keys: ["Shift", { tk: "shortcuts.kbdRightClick" }], label: "shortcuts.r.contextMenu", hint: "shortcuts.h.contextMenu" },
    ],
  },
  {
    title: "shortcuts.grpCapture",
    rows: [
      { keys: ["F1"], label: "shortcuts.r.snip", hint: "shortcuts.h.snip" },
      { keys: ["F3"], label: "shortcuts.r.clipPeek" },
    ],
  },
  {
    /* F2 是**固定**的系统键（Rust 里和 F1/F3 走同一张热键表注册），
       设置面板不提供改键，所以这里只列出来 */
    title: "shortcuts.grpWindow",
    rows: [{ keys: ["F2"], label: "shortcuts.r.toggleMain", hint: "shortcuts.h.toggleMain" }],
  },
  {
    /* 键位以 `Snip.tsx` 的 keydown 为准（0.1.27）：Ctrl+C 复制、Ctrl+S 保存，
       两者只认真人按键（外部程序注入的会被静默丢弃）。 */
    title: "shortcuts.grpAnnotate",
    rows: [
      { keys: ["Ctrl", "C"], label: "shortcuts.r.annCopy", hint: "shortcuts.h.annCopy" },
      { keys: ["Ctrl", "S"], label: "shortcuts.r.annSave", hint: "shortcuts.h.annSave" },
      { keys: ["Ctrl", "Shift", "S"], label: "shortcuts.r.annSaveAs", hint: "shortcuts.h.annSaveAs" },
      { keys: [{ tk: "shortcuts.kbdMiddleClick" }], label: "shortcuts.r.annPeek", hint: "shortcuts.h.annPeek" },
      /* AM-0032：Shift+中键 = 贴图并加入 F1 面板已选分组 / 快照（留在截图文件夹，不进回收站） */
      { keys: ["Shift", { tk: "shortcuts.kbdMiddleClick" }], label: "shortcuts.r.annPinShelf", hint: "shortcuts.h.annPinShelf" },
      { keys: ["Enter"], label: "shortcuts.r.annStay", hint: "shortcuts.h.annStay" },
      { keys: ["V"], label: "shortcuts.r.annSelect" },
      { keys: ["R", "E", "L", "A"], label: "shortcuts.r.annShapes" },
      { keys: ["P", "H"], label: "shortcuts.r.annBrush" },
      { keys: ["T", "N", "K"], label: "shortcuts.r.annText", hint: "shortcuts.h.annText" },
      { keys: ["M", "B", "G"], label: "shortcuts.r.annMosaic" },
      { keys: ["X", "C"], label: "shortcuts.r.annStamp" },
      { keys: ["[", "]"], label: "shortcuts.r.annWidth", hint: "shortcuts.h.annWidth" },
      { keys: ["F"], label: "shortcuts.r.annFill" },
      { keys: ["Y"], label: "shortcuts.r.annEraser" },
      { keys: ["Delete"], label: "shortcuts.r.annDelete" },
      { keys: ["Ctrl", "Z"], label: "shortcuts.r.annUndo", hint: "shortcuts.h.annUndo" },
      { keys: ["Space", { tk: "shortcuts.kbdDrag" }], label: "shortcuts.r.annMove", hint: "shortcuts.h.annMove" },
      { keys: ["Ctrl", "A"], label: "shortcuts.r.annAll" },
      { keys: ["↑", "↓", "←", "→"], label: "shortcuts.r.annNudge", hint: "shortcuts.h.annNudge" },
      { keys: ["Shift"], label: "shortcuts.r.annColor", hint: "shortcuts.h.annColor" },
      { keys: ["Esc"], label: "shortcuts.r.annCancel", hint: "shortcuts.h.annCancel" },
      /* 0.7.0 新增：历史回溯 / 检测模式 / 指针微调 / 指针显示 / 复制色值 / 加到灵感板 */
      { keys: [",", "."], label: "shortcuts.r.snipHistory", hint: "shortcuts.h.snipHistory" },
      { keys: ["Tab"], label: "shortcuts.r.snipDetect" },
      { keys: ["W", "A", "S", "D"], label: "shortcuts.r.snipCursor", hint: "shortcuts.h.snipCursor" },
      { keys: ["O"], label: "shortcuts.r.snipPointer" },
      { keys: ["C"], label: "shortcuts.r.snipColor" },
      { keys: ["Ctrl", "B"], label: "shortcuts.r.snipToBoard" },
    ],
  },
  {
    title: "shortcuts.grpBoard",
    rows: [
      { keys: ["Ctrl", "V"], label: "shortcuts.r.boardPaste" },
      { keys: ["T"], label: "shortcuts.r.boardNote", hint: "shortcuts.h.boardNote" },
      { keys: ["Shift", { tk: "shortcuts.kbdClick" }], label: "shortcuts.r.boardMulti", hint: "shortcuts.h.boardMulti" },
      { keys: ["Ctrl", "G"], label: "shortcuts.r.boardGroup", hint: "shortcuts.h.boardGroup" },
      { keys: ["Ctrl", "Shift", "G"], label: "shortcuts.r.boardUngroup" },
      { keys: ["L"], label: "shortcuts.r.boardLayers", hint: "shortcuts.h.boardLayers" },
      { keys: ["F"], label: "shortcuts.r.boardFit", hint: "shortcuts.h.boardFit" },
      { keys: ["0"], label: "shortcuts.r.boardZoom100" },
      { keys: ["Delete"], label: "shortcuts.r.boardDelete" },
      { keys: ["Ctrl", "Z"], label: "shortcuts.r.boardUndo" },
      { keys: ["Ctrl", "Shift", "Z"], label: "shortcuts.r.boardRedo" },
      { keys: ["Ctrl", "C"], label: "app.menu.copy_file" },
      { keys: ["Esc"], label: "shortcuts.r.boardEsc" },
      /* 板窗是无边框窗：这两条 Shift 手势是它**唯一**能挪动窗口的方式，
         不写进面板用户根本发现不了（顶栏那条 drag-region 只有一条细边） */
      { keys: ["Shift", { tk: "shortcuts.kbdWheel" }], label: "shortcuts.r.boardShiftMove" },
      { keys: ["Shift", { tk: "shortcuts.kbdDrag" }], label: "shortcuts.r.boardShiftDrag" },
      { keys: ["Ctrl", ","], label: "shortcuts.r.settings" },
    ],
  },
];

/** `.kb-col` 的组间距（`app.css:4245-4251` 的 `gap: 18px`）—— 配平时必须算进去，
 *  否则"组多的一栏"会被低估刚好差一个 gap。 */
const COL_GAP = 18;

/** 首帧启发式：按**行数**（组标题 +1 行）累计到一半，估一个切分点。
 *  只是为了"第一帧不要明显歪"，量到真实高度后由 `bestSplit()` 立刻纠正。 */
function splitByRows(): number {
  const rows = GROUPS.map((g) => g.rows.length + 1);
  const total = rows.reduce((a, b) => a + b, 0);
  let acc = 0;
  for (let k = 1; k < rows.length; k++) {
    acc += rows[k - 1];
    if (acc >= total / 2) return k;
  }
  return rows.length - 1;
}

/** 按**实测内容高度**选切分点 `k`（1..n-1）：使 |左栏高 − 右栏高| 最小。
 *
 *  - **一个组不许被拆开**：`k` 只落在组边界上（组是语义单位，拆开就得给同一组起两个标题）。
 *  - 栏高 = 该栏各 `offsetHeight` 之和 + `COL_GAP × (组数 − 1)`。
 *  - 高度还没量到（全 0）→ 回落到按行数的启发式。
 */
function bestSplit(hs: number[]): number {
  const n = hs.length;
  if (n < 2) return n;
  const total = hs.reduce((a, b) => a + b, 0);
  if (total <= 0) return splitByRows();
  let best = 1;
  let bestDiff = Infinity;
  let left = 0;
  for (let k = 1; k < n; k++) {
    left += hs[k - 1];
    const leftH = left + COL_GAP * (k - 1);
    const rightH = total - left + COL_GAP * (n - k - 1);
    const diff = Math.abs(leftH - rightH);
    if (diff < bestDiff) {
      bestDiff = diff;
      best = k;
    }
  }
  return best;
}

function GroupBlock({ g, innerRef }: { g: Group; innerRef?: (el: HTMLElement | null) => void }) {
  const t = useT();
  return (
    <section className="kb-group" ref={innerRef}>
      <div className="kb-group-title">{t(g.title)}</div>
      {g.rows.map((r) => (
        <div className="kb-row" key={`${g.title}-${r.label}`}>
          <span className="kb-label">
            {t(r.label)}
            {r.hint && <span className="kb-hint">{t(r.hint)}</span>}
          </span>
          <span className="kbd-set kb-keys">
            {r.keys.map((k, i) => (
              <kbd key={i}>{typeof k === "string" ? k : t(k.tk)}</kbd>
            ))}
          </span>
        </div>
      ))}
    </section>
  );
}

export function Shortcuts({ open, onClose }: { open: boolean; onClose: () => void }) {
  const t = useT();
  /** 切分点：首帧按行数估，量到真实高度后由 `bestSplit()` 纠正（幂等，不会来回跳）。 */
  const [split, setSplit] = useState<number>(splitByRows);
  /** 每个组元素的实测高度，按 `GROUPS` 的**全局下标**存（两组渲染在哪一栏都能量到）。 */
  const heights = useRef<number[]>([]);
  const [diff, setDiff] = useState(0);
  const bodyRef = useRef<HTMLDivElement>(null);
  // Esc 关面板：capture + stopImmediatePropagation，别让 App 的全局 Esc 顺手关掉别的东西
  useEffect(() => {
    if (!open) return;
    const h = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        e.preventDefault();
        e.stopImmediatePropagation();
        onClose();
      }
    };
    window.addEventListener("keydown", h, true);
    return () => window.removeEventListener("keydown", h, true);
  }, [open, onClose]);

  /* 量完再配平（`useLayoutEffect`：在浏览器绘制前算好，用户看不到中间态）。
     依赖 `open` / `split` / 语言：面板高度是 `vh` 的、切语言后行高与换行都会变；
     `split` 变了要再量一次（组会换栏，但两栏等宽 → 组高度不变，一次就收敛）。 */
  const locale = t("nav.shortcuts");
  useLayoutEffect(() => {
    if (!open) return;
    const hs = heights.current;
    if (hs.length !== GROUPS.length || hs.some((h) => !h)) return; // 还没全部挂上
    const next = bestSplit(hs);
    if (next !== split) {
      setSplit(next);
      return; // 换栏后下一轮 effect 再算 diff
    }
    const total = hs.reduce((a, b) => a + b, 0);
    const leftH = hs.slice(0, split).reduce((a, b) => a + b, 0) + COL_GAP * (split - 1);
    const rightH = total - hs.slice(0, split).reduce((a, b) => a + b, 0) + COL_GAP * (GROUPS.length - split - 1);
    setDiff(Math.abs(leftH - rightH));
  }, [open, split, locale]);

  /* 组元素 ref：按全局下标存高度（`heights.current[i]`）——
     组在哪一栏都一样量，`bestSplit()` 才能比较"所有可能的切分点"。 */
  const measure = (i: number) => (el: HTMLElement | null) => {
    if (el) heights.current[i] = el.offsetHeight;
  };

  return (
    <AnimatePresence>
      {open && (
        <motion.div
          key="kb-scrim"
          className="set-scrim"
          onMouseDown={onClose}
          initial={{ opacity: 0 }}
          animate={{ opacity: 1 }}
          exit={{ opacity: 0 }}
          transition={scrimFade}
        >
          <motion.div
            className="kb-panel"
            role="dialog"
            aria-modal="true"
            aria-label={t("nav.shortcuts")}
            onMouseDown={(e) => e.stopPropagation()}
            initial={{ opacity: 0, scale: 0.97, y: 10 }}
            animate={{ opacity: 1, scale: 1, y: 0 }}
            exit={{ opacity: 0, scale: 0.98, y: 6, transition: { duration: 0.13 } }}
            transition={springSnappy}
          >
            <header className="kb-head">
              <span className="kb-title">{t("nav.shortcuts")}</span>
              <button className="kb-close" onClick={onClose} title={t("shortcuts.closeEsc")}>
                Esc
              </button>
            </header>
            {/* `data-kb-split` / `data-kb-diff`：把"切在哪、两栏差多少像素"写进 DOM，
                验收时不用靠肉眼（也不占视觉）。 */}
            <div className="kb-body" ref={bodyRef} data-kb-split={split} data-kb-diff={diff}>
              <div className="kb-col">
                {GROUPS.slice(0, split).map((g, i) => (
                  <GroupBlock key={g.title} g={g} innerRef={measure(i)} />
                ))}
              </div>
              <div className="kb-col">
                {GROUPS.slice(split).map((g, i) => (
                  <GroupBlock key={g.title} g={g} innerRef={measure(split + i)} />
                ))}
              </div>
            </div>
            <footer className="kb-foot">{t("shortcuts.footer")}</footer>
          </motion.div>
        </motion.div>
      )}
    </AnimatePresence>
  );
}
