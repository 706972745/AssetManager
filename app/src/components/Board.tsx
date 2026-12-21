import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import {
  Bold as BoldIcon,
  ChevronDown,
  ChevronRight,
  ChevronUp,
  ClipboardPaste,
  LayoutGrid,
  Layers,
  Maximize2,
  Minus,
  Pin,
  PinOff,
  Plus,
  Trash2,
  Type,
  X,
} from "lucide-react";
import { boardAnnApi, source } from "../data/source";
import type { BoardAnnRow, BoardNote } from "../types";
/* AM-0008（关联线）：类型单起一行、纯几何库单起一行 —— 同上一条的理由，
   不改既有 import 行，`git diff` 里"改动行 vs 新增行"一眼可分。 */
import type { BoardLink, LinkSide } from "../types";
import { canvasPoint, fitAnchor, linkBBox, linkGeom } from "../lib/boardLinks";
import { useWindowMaxed } from "../lib/useWindowMaxed";
/* AM-0003：本板要收 `board://added`（截图/贴图交付到这块板 → 立刻摆进来）。
   为什么单起一行、而不是把 `onAppEvent` / `BoardAdded` 挤进上面那两条 import：
   T03 判据 ⑥ 要求 `Board.tsx` 的改动**只有新增行**（不改任何既有渲染/手势/层级代码）。
   扩写既有 import 会留下"被改过的既有行"，判据就没法用 `git diff` 一眼判了。
   同一模块具名 import 两次是合法的（TS/ESM 合并），零运行时成本。 */
import { onAppEvent } from "../data/source";
import type { BoardAdded } from "../types";
import { ContextMenu, type CtxItem } from "./ContextMenu";
import { createShiftWheelPan } from "../lib/windowShiftPan";
import { isOwnDrag } from "../lib/ownDrag";
import { useT, type TKey } from "../lib/i18n";
import {
  ANN_COLORS,
  ANN_FONT_MAX,
  ANN_FONT_MIN,
  ANN_ICONS,
  ANN_TOOLS,
  ANN_W_MAX,
  ANN_W_MIN,
  AnnWidthGlyph,
  annBmpScale,
  annBox,
  annDecode,
  annDraw,
  annEncode,
  annHit,
  annKindKey,
  annNewOp,
  annToolKey,
  annTooSmall,
  type AnnLayer,
  type AnnOp,
  type AnnPt,
  type AnnTool,
} from "../lib/boardAnn";

/**
 * 灵感板（照 PureRef）：把一个标签下的所有素材铺在一块**无边界画布**上。
 *
 * 三条手感约定（和 PureRef 一致）：
 * - 空白处左键拖 / 中键拖 = 平移画布；滚轮 = 缩放（锚定鼠标，指针下的那张图不动）
 * - 左键拖某张图 = 移动它；拖右下角手柄 = **改它的大小**（保持比例）；双击 = 贴图
 * - 画布没有边界，坐标可以是任意大/小（不夹紧，也不回弹）
 *
 * 0.4.14 起多三件事：
 * - **文字便签**：`T` 或顶栏「文字」在视口中心放一张，双击改、Esc 存、清空即删；
 *   位置和图片一样可拖，落在 `board_notes`（按板的键存，换机器就没了，和摆位同性质）。
 * - **一键整理**：按当前视觉顺序（从上到下、同一行从左到右）重新瀑布流排一遍并落库。
 * - **动图悬停才动**：板上永远是 1024 档静态缩略图（GIF 的首帧），
 *   指针停上去才把 **原文件**（`px=0`）叠上去播；离开立刻拆掉 —— 不悬停就不耗 CPU。
 *
 * 「什么能上板」：**不看格式，只看软件能不能把它变成图**。JPG/PNG/WebP/AVIF/HEIC 自不必说，
 * PSD/PSB/AI/EPS/SVG/WMF/EMF、全部 RAW、PDF 都走同一条 `thumb://` 出图管线
 * （内嵌预览或系统缩略图），能出图就上板。真出不了（.txt / .json / 损坏文件）
 * 也不丢：留一张占位卡写着文件名，位置和手感跟真图一模一样。
 *
 * 0.4.17 起多两件事：
 * - **打组**：Shift/⌘ 点选多个（或点已组里的一员，整组跟着选），`Ctrl+G` 打组、
 *   `Ctrl+Shift+G` 解组。组内任一成员被拖动 = 整组一起走；拖组框右下角 = 整组等比缩放。
 *   组号落在 `board_items.grp` / `board_notes.grp` 上（同一板内同值即同组），**不单开一张表**。
 * - **文本框**：文字便签不再是一块黄纸片 —— 只剩文字本身，可以换字体/字号/颜色/加粗，
 *   拖右下角整体缩放时**字号跟着框一起变**。
 *
 * 性能上只有一条铁律：**画布变换绝不走 React state**。
 * 2000 张图每帧 re-render 一次必卡；所以平移/缩放都是直接改 `transform`（ref + DOM），
 * 只有"哪几张在视口里"会 setState（rAF 节流），其余的连 `<img>` 都不挂 —— 不挂就不解码。
 * 拖动同理：只改被拖元素（和同组成员）的 style，松手才写回 `pos` 并落库。
 */
interface BoardItem {
  id: number;
  src: string;
  w: number;
  h: number;
  name: string;
  path: string;
  /** 动图：默认静止，悬停才播 `raw` */
  anim?: boolean;
  /** 原文件地址（`px=0`）：动图悬停时换成它 */
  raw?: string;
}

interface BoardBoot {
  label?: string;
  /** 摆位的键（`tag:<标签>` / `snap:<id>` / `coll:<id>`）：同一个集合下次开板还摆回原样 */
  board?: string;
  /** 标签板：这块板对应哪个标签（Ctrl+V 打的就是这个标签） */
  tag?: string;
  /** 快照板：这块板对应哪份快照（Ctrl+V 加进这个快照） */
  snapshot?: { id: number; name: string };
  /** 分组板：这块板对应哪个分组（Ctrl+V 加进这个分组；只建关联，文件不动） */
  coll?: { id: number; name: string };
  /** 0.8 分类板（新写入的唯一形态）：board key = `shelf:<id>`，kind 决定 UI 文案 */
  shelf?: { id: number; kind: string; name: string };
  title: string;
  items: BoardItem[];
  more?: boolean;
  total?: number;
  /** 快照板专用：快照里有、但这次没找到的条数（标题上要说出来） */
  missing?: number;
  /** 主窗当前主题（设计稿 v1.3：灵感板跟随软件主题，浅色白面板深字） */
  theme?: string;
}

function bootData(): BoardBoot | null {
  const b = (window as unknown as { __AM_BOARD__?: BoardBoot }).__AM_BOARD__;
  if (!b) return null;
  // 快照板可能**一张都没对上**（硬盘没插）：那也要开板并说明，不能当成"数据丢失"
  if (!b.tag && !b.snapshot && !b.coll && !b.shelf) return null;
  return b;
}

/* ---------------- 初始排布（瀑布流） ---------------- */

const CW = 240; // 列宽（画布单位）
const GAP = 18;
/** 视口外多留一圈：滚过去时图已经在解码了，不会"一块一块跳出来" */
const MARGIN = 600;
const MIN_W = 40;
const MAX_W = 2400;
/** 缩略图取不到时的重试次数与间隔：`thumb://` 是现场生成缩略图的（刚粘贴入库的素材
 *  第一次请求完全可能赶在后台扫描/解码配额还没腾出来），失败一次就永久画成占位卡
 *  等于"这张图永远没有缩略图了"。重试 3 次（300/600/900ms）仍失败才认。 */
const THUMB_RETRY = 3;
const THUMB_RETRY_MS = 300;
/** 新便签的初始落点尺寸（画布单位）。**渲染时不设宽高** —— 实框由文字撑开，
    这两个数只用来"放哪儿"，量一次就被真实尺寸覆盖 */
const NOTE_W = 240;
const NOTE_H = 120;
/** 新便签的默认字号；`fs = 0` 的老数据用 `NOTE_FS_DEF`，重开板不会突然变大 */
const NOTE_FS = 16;
const NOTE_FS_DEF = 12.5;

/** 字体下拉：系统里常见的几家，选不到的会自动回退到系统默认（CSS 就是这么工作的）。
 *  第二列是文案 key（拉丁字体名不用翻译，给 null 直接用字体名本身）。 */
const FONTS: [string, TKey | null][] = [
  ["", "board.font_default"],
  ["Microsoft YaHei", "board.font_yahei"],
  ["PingFang SC", "board.font_pingfang"],
  ["Source Han Sans SC", "board.font_src_han_sans"],
  ["Source Han Serif SC", "board.font_src_han_serif"],
  ["SimHei", "board.font_simhei"],
  ["SimSun", "board.font_simsun"],
  ["KaiTi", "board.font_kaiti"],
  ["FangSong", "board.font_fangsong"],
  ["DengXian", "board.font_dengxian"],
  ["Arial", null],
  ["Georgia", null],
  ["Times New Roman", null],
  ["Consolas", null],
  ["Impact", null],
];
/** 文字颜色的几个预设（空 = 默认浅色） */
const NOTE_COLORS: [string, TKey][] = [
  ["", "board.color_default"],
  ["#ffffff", "board.color_white"],
  ["#ffd45e", "board.color_yellow"],
  ["#ff7b72", "board.color_red"],
  ["#7ee787", "board.color_green"],
  ["#C4B5FD", "board.color_purple"],
  ["#9e9e9e", "board.color_gray"],
];
/** 常用字体（排在下拉最上面）；本机装了的字体另外从后端枚举，见 `am_system_fonts` */
const COMMON_FONT_VALS = new Set(FONTS.map(([v]) => v).filter(Boolean));

/** 字体族名 → 带引号的 CSS 值（中文名/带空格的都要引号，末尾一定留系统回退） */
function fontCss(font: string): string {
  return font
    ? `"${font}", "Microsoft YaHei", "PingFang SC", sans-serif`
    : `"Microsoft YaHei", "PingFang SC", system-ui, sans-serif`;
}

/* ---------------- 缩略图档位（0.7.0 高清层） ----------------
   板上的 `<img>` 是 `http://thumb.localhost/<id>?px=<档>&r=<mtime>`（见 main.rs `board_item`）。
   放大到"屏幕像素 > 缩略图像素"时，把同一张图按更大的 px 再要一份挂上去 —— 这就是
   "滚轮放大不再糊"的全部机制，不需要后端加任何命令。 */

/** URL 里的 px 档位；读不到按 1024 算（老 URL / 手写的都不至于炸） */
function pxOf(src: string): number {
  const m = /[?&]px=(\d+)/.exec(src);
  const n = m ? Number(m[1]) : 1024;
  return Number.isFinite(n) && n > 0 ? n : 1024;
}

/** 换掉 px 档位（保留 `r=` 等其它参数）。`px=0` = 原文件。 */
function srcWithPx(src: string, px: number): string {
  return /[?&]px=\d+/.test(src)
    ? src.replace(/([?&])px=\d+/, `$1px=${px}`)
    : `${src}${src.includes("?") ? "&" : "?"}px=${px}`;
}

/** 这一张在当前缩放下该要多大档：取"够用"的最小档，都还不够就要原图（0）。
 *  `2048` 是最后一档缩略图 —— 再大就直读原文件（48MB 以上后端会自己退回 1600）。 */
function hiPxFor(need: number, base: number): number {
  for (const p of [1024, 1600, 2048]) {
    if (p >= need && p > base) return p;
  }
  return 0;
}

/** 左侧图层面板宽度（画布单位 = CSS px）。**改这里要同步 `.board-layers` 的 width**：
 *  fit / 居中要靠它把"看得见的那块"往右偏，否则内容会被面板压住一截。 */
const LAYERS_W = 208;

interface Box {
  x: number;
  y: number;
  w: number;
  h: number;
}

/* ---------------- 关联线的两个小常量 / 小工具（AM-0008） ---------------- */

/** 四条边。渲染拉线点时按这个顺序出 4 个 span（顺序只影响 DOM 顺序，无几何含义） */
const SIDES: LinkSide[] = ["l", "r", "t", "b"];

/** 反向入边高亮的色板容量。超过这么多条入边就循环取色（同一个节点连 7 条线时第 1、7 条同色，
 *  用户还能靠位置分辨；做成"无限色板"反而会让颜色失去辨识度）。 */
const HOT_COLORS = 6;

/* ================================================================================
   AM-0023：板统一撤销 / 重做栈（单栈单游标 + 重做栈）

   口径（owner 2026-12-17）：`只允许撤回这次打开灵感板时的操作…默认只记录 10 步，
   可以允许用户在设置中修改撤回数量`。所以：

   · **一步 = 一次用户动作**：`BStep = { changes: BChange[] }`；undo **倒序**把每条写回
     `before`，redo **顺序**写回 `after`。写回**一律走既有写库接口**（不搞"内存里假装"）。
   · **栈住在组件里**（`useRef`）→ 关板 / 换板 / 重启自动清空（AC-6），不需要清理代码。
   · **深度 = `prefs.undoSteps`**（默认 10，范围 1–100）：板窗读不到主窗 localStorage，
     只能经 `am_ui_prefs_get` 读 `ui-prefs.json`（`undoLimit`），入栈时按它截断。
   · **新操作清空重做栈**（`pushStep`）；**空栈静默**（无写入、不报红）；**长按只走 1 步**。
   · **落库成功才入栈**（`recordAfter`）—— 不允许"栈说能撤、库里没有"。
   · **条目是可变的**：`applyChange` 执行完会把新的 `nid` / `lid` 回写进条目
     （撤销"删便签"是**重建**，nid 会变；AC-10 的线端点重指就靠这个）。
   ================================================================================ */

/** 撤销步数夹逼（1..100，缺省 10）。口径与 `types.ts` 的 `clampUndoSteps` 一致 ——
 *  这里**故意抄一份**而不是从 `types.ts` import：`Board.tsx` 是独立窗口的入口，
 *  值导入会把 `types.ts` 的运行时依赖整条拉进它的可达模块图，进而让板窗的 IPC 白名单
 *  凭空多出三条命令（`tools/ipc_allowlist.mjs --check` 会红）。 */
function clampSteps(v: unknown): number {
  const n = typeof v === "number" && Number.isFinite(v) ? Math.round(v) : 10;
  return Math.max(1, Math.min(100, n));
}

/** 便签快照（`note` / `noteDel` / `noteAdd` 三处共用）：撤销/重做时整份写回 */
interface NoteSnap {
  nid: number;
  x: number;
  y: number;
  w: number;
  h: number;
  text: string;
  font: string;
  fs: number;
  color: string;
  bold: boolean;
  vert: boolean;
  grp: number;
  rot: number;
}

/** 一步里的**一个可逆变更**：`before → after`。undo 写 before，redo 写 after。 */
type BChange =
  /** 位置/尺寸（图片正 key、便签负 key），移动 / 缩放 / 整组 / tidy 都用它 */
  | { k: "place"; items: { key: number; before: Box; after: Box }[] }
  /** 旋转角（度）：单张旋转 / 整组旋转 */
  | { k: "rot"; items: { key: number; before: number; after: number }[] }
  /** 便签文字 / 外观（字体、字号、颜色、加粗、竖排） */
  | { k: "note"; nid: number; before: NoteSnap; after: NoteSnap }
  /** 新建便签（undo = 删 / redo = 重建；nid 会变 → 回写）。
   *  `seeded` = 这次新建的**首次**文字提交已经并进来了（DEF-22-1）—— 并过一次就不再并，
   *  之后的每次改字各记一步（AC-4）。 */
  | { k: "noteAdd"; nid: number; note: NoteSnap; links: BoardLink[]; seeded?: boolean }
  /** 删除便签（undo = 重建 + 线重指 / redo = 再删） */
  | { k: "noteDel"; nid: number; note: NoteSnap; links: BoardLink[] }
  /** 图片移出板（undo = 加回 + 摆位 + 线重挂 / redo = 再移出） */
  | {
      k: "imgOut";
      shelf: number;
      tiles: BoardItem[];
      boxes: { id: number; box: Box }[];
      links: BoardLink[];
    }
  /** 图片加入板（粘贴 / 拖入 / 加素材）：`tiles` 留着整条 BoardItem ——
   *  重做要把它们放回 `items`（只给 id 的话界面上是空白格） */
  | {
      k: "imgIn";
      shelf: number;
      ids: number[];
      tiles: BoardItem[];
      boxes: { id: number; box: Box }[];
    }
  /** 关联线：新建 / 删除 / 改挂 / 改色（`before`/`after` 为 null = 那一边不存在）。
   *  `lid` = **当前**这条线在库里的 lid（新建/删后重建会变 → `applyChange` 回写它） */
  | { k: "link"; lid: number; before: BoardLink | null; after: BoardLink | null }
  /** 打组 / 解组：`[key, grpId]`（`0` = 未分组） */
  | { k: "grp"; before: [number, number][]; after: [number, number][] }
  /** 一键整理（图片 + 便签一起回位）：`key > 0` 图片、`key < 0` 便签（同 `place`） */
  | { k: "tidy"; items: { key: number; before: Box; after: Box }[] }
  /** 标注：整份图层数组快照（沿用既有 `annApplySnapshot` 的回放口径） */
  | { k: "ann"; before: AnnLayer[]; after: AnnLayer[] };

interface BStep {
  changes: BChange[];
}

/** 便签 → 快照（`grp` 取 state 里的 `notesRef`；`rot` 必须取 `rotRef` 的**当前值** ——
 *  那是画布上真正看到的角，`notesRef.rot` 只是开板那一刻的值） */
function noteSnapOf(n: BoardNote, rotNow: number): NoteSnap {
  return {
    nid: n.nid,
    x: n.x,
    y: n.y,
    w: n.w,
    h: n.h,
    text: n.text,
    font: n.font,
    fs: n.fs,
    color: n.color,
    bold: n.bold,
    vert: n.vert,
    grp: n.grp,
    rot: rotNow,
  };
}

/** 三个"这一步到底变没变"的比较器：没变的变更**不入栈**（否则撤销按一下什么都不动） */
function roundBox(b: Box): Box {
  return { x: Math.round(b.x), y: Math.round(b.y), w: Math.round(b.w), h: Math.round(b.h) };
}

function sameBox(a: Box, b: Box): boolean {
  return a.x === b.x && a.y === b.y && a.w === b.w && a.h === b.h;
}

function sameSnap(a: NoteSnap, b: NoteSnap): boolean {
  return (
    a.x === b.x &&
    a.y === b.y &&
    a.w === b.w &&
    a.h === b.h &&
    a.text === b.text &&
    a.font === b.font &&
    a.fs === b.fs &&
    a.color === b.color &&
    a.bold === b.bold &&
    a.vert === b.vert &&
    a.grp === b.grp &&
    a.rot === b.rot
  );
}

function sameLink(a: BoardLink, b: BoardLink): boolean {
  return (
    a.aKey === b.aKey &&
    a.aSide === b.aSide &&
    a.aT === b.aT &&
    a.bKey === b.bKey &&
    a.bSide === b.bSide &&
    a.bT === b.bT &&
    a.color === b.color
  );
}

/** 画布里的节点元素（图片正 key / 便签负 key）。**模块级** —— 撤销执行器不走组件里的
 *  `elOf`，免得为了它把 `canvasRef` 塞进依赖数组。 */
function elByKey(canvas: HTMLElement | null, key: number): HTMLElement | null {
  return (
    canvas?.querySelector<HTMLElement>(
      key > 0 ? `[data-img="${key}"]` : `[data-note="${-key}"]`
    ) ?? null
  );
}

/** 把一个盒子直接写到节点元素的 style 上（撤销/重做只改 DOM，不逐帧 setState）。
 *  便签只挪位置 —— 它的宽高是文字撑出来的，写死 width/height 就变成"大框套小字"了。 */
function paintBox(canvas: HTMLElement | null, key: number, b: Box): HTMLElement | null {
  const el = elByKey(canvas, key);
  if (!el) return null;
  el.style.left = `${b.x}px`;
  el.style.top = `${b.y}px`;
  if (key > 0) {
    el.style.width = `${b.w}px`;
    el.style.height = `${b.h}px`;
  }
  return el;
}

/** 对侧：拉线时远端是一个"退化盒（w=h=0）+ 对侧"。
 *  这样 `linkGeom` 那段的控制柄会从远端朝**源法线的反方向**再外推一次，
 *  橡皮筋从源边框径直垂出去，不会一出门就折出一个角。 */
const OPPOSITE: Record<LinkSide, LinkSide> = { l: "r", r: "l", t: "b", b: "t" };

/** 拉线点的位置（画布单位）。8px 圆的圆心**正好压在边框线上** —— 半个点露在框外，
 *  既不盖住图片内容，也不是"浮在框外一段距离"的飘点。
 *  用百分比 + calc 而不是量尺寸：盒子多大只有运行时才知道。 */
/**
 * 瀑布流排布。**入参是尺寸而不是 `BoardItem`**（0.6.19）：整理现在要连文字框一起排
 * （只排图片的话，文字框原地不动、连到它的线被拉到板子另一头，像"整理把线弄断了"），
 * 而文字框不是 `BoardItem`、尺寸也要保持原样（改宽度会重排它的文字）。
 *
 * 列宽固定 `CW`：文字框比 `CW` 宽时允许它压到右列的留白上 —— 宁可视觉上挤一点，
 * 也不能为了塞进格子而改它的宽高（那是"框就是文字尺寸"的承重语义）。
 */
function layout(sizes: { w: number; h: number }[]): { boxes: Box[]; width: number; height: number } {
  // 空板（新建的标签板）没有可摆的东西：包围盒给 0，交给 fit() 居中
  if (!sizes.length) return { boxes: [], width: 0, height: 0 };
  const cols = Math.max(3, Math.min(10, Math.ceil(Math.sqrt(sizes.length))));
  const heights = new Array(cols).fill(0);
  const boxes: Box[] = [];
  for (const sz of sizes) {
    // 塞进当前最矮的那一列 —— 标准瀑布流，视觉上最"随便摆"
    let c = 0;
    for (let i = 1; i < cols; i++) if (heights[i] < heights[c]) c = i;
    boxes.push({ x: c * (CW + GAP), y: heights[c], w: sz.w, h: sz.h });
    heights[c] += sz.h + GAP;
  }
  return {
    boxes,
    width: cols * (CW + GAP) - GAP,
    height: Math.max(...heights) - GAP,
  };
}

/* ================================================================================
   AM-0014：图片的四角等比缩放 + 旋转（纯函数；拖动中每帧都调，必须只吃普通对象）
   ================================================================================

   几何口径（**一条，全文件共用**）：
   · 盒子的 `x/y/w/h` 永远是**未旋转**的轴对齐盒（左上角 + 宽高）；`rot` 是**绕盒子中心**的角度
     （度；屏幕坐标：正 = 顺时针，与 CSS `rotate(deg)` 完全同义）。
   · 世界（画布）坐标：中心 `C = (x + w/2, y + h/2)`；
     相对中心的局部点 `(lx, ly)` 的世界位置 = `C + R(θ)·(lx, ly)`。
   · 四角手柄 `tl/tr/br/bl`：拖哪一角，**对角是锚点**（它的世界坐标不许动），
     位移投到**旋转后的局部轴**上取主导轴 → 等比系数 `k`（宽高比不变）。
   · 旋转不改 `x/y/w/h`：只改 `rot`（绕中心转，所以盒子在的地方没变）。 */

/** 四个角（同时也是 `data-handle` 的取值）。顺序固定：左上 / 右上 / 右下 / 左下 */
type Corner = "tl" | "tr" | "br" | "bl";
const CORNERS: Corner[] = ["tl", "tr", "br", "bl"];

/** `data-handle` 的值 → 角（**缺省/不认识一律 br**：老 DOM、便签那只单手柄都是右下角语义） */
function asCorner(v: string | undefined): Corner {
  return v === "tl" || v === "tr" || v === "bl" ? v : "br";
}

/** 世界向量 → 旋转后的局部向量：`R(-θ)·(dx, dy)`（θ 用度） */
function toLocal(dx: number, dy: number, deg: number): { x: number; y: number } {
  const r = (deg * Math.PI) / 180;
  const c = Math.cos(r);
  const s = Math.sin(r);
  return { x: dx * c + dy * s, y: -dx * s + dy * c };
}

/** 局部向量 → 世界向量：`R(θ)·(lx, ly)`（θ 用度） */
function toWorld(lx: number, ly: number, deg: number): { x: number; y: number } {
  const r = (deg * Math.PI) / 180;
  const c = Math.cos(r);
  const s = Math.sin(r);
  return { x: lx * c - ly * s, y: lx * s + ly * c };
}

/**
 * 拖某个角做**等比**缩放，返回新的未旋转盒（`x/y/w/h`）。`dx/dy` 是画布单位的拖拽位移。
 *
 * 推导（旋转局部系，θ = `rot` 度）：
 *   ① `sx = 角含 "l" ? -1 : +1`、`sy = 角含 "t" ? -1 : +1` —— 被拖角相对中心的局部方向。
 *   ② 锚点 A（**对角**，世界坐标固定）：`A = C0 + R(θ)·(-sx·w0/2, -sy·h0/2)`。
 *   ③ 位移 → 局部：`dLocal = R(-θ)·(dx, dy)`。
 *      `kx = (w0 + sx·dLocal.x) / w0`，`ky = (h0 + sy·dLocal.y) / h0`；
 *      取位移主导轴 `k = |dLocal.x| > |dLocal.y| ? kx : ky`（**等比**：另一轴按同一个 k 缩）。
 *   ④ `k` 夹到 `[MIN_W / w0, MAX_W / w0]`（沿用既有最小/最大宽，不放宽也不收紧）。
 *   ⑤ 新中心：`C' = A + R(θ)·(sx·w/2, sy·h/2)`（从锚点出发，沿被拖角方向走新半条对角线）。
 *   ⑥ `x = C'.x - w/2`、`y = C'.y - h/2`（`x/y` 是**未旋转盒**的左上角）。
 *
 * θ = 0 时逐项退化：A = 对角，k 由被拖方向决定，C' 就是"从锚点把新尺寸摊开" ——
 * 与 AM-0014 之前"只能拖右下角"的手感逐像素一致（`br` 时 `kx = (w0+dx)/w0`）。
 */
function scaleFromCorner(box: Box, rot: number, corner: Corner, dx: number, dy: number): Box {
  const w0 = Math.max(1e-6, box.w);
  const h0 = Math.max(1e-6, box.h);
  const sx = corner.includes("l") ? -1 : 1;
  const sy = corner.includes("t") ? -1 : 1;
  const c0 = { x: box.x + w0 / 2, y: box.y + h0 / 2 };
  const off = toWorld((-sx * w0) / 2, (-sy * h0) / 2, rot);
  const a = { x: c0.x + off.x, y: c0.y + off.y };
  const dl = toLocal(dx, dy, rot);
  const kx = (w0 + sx * dl.x) / w0;
  const ky = (h0 + sy * dl.y) / h0;
  const kRaw = Math.abs(dl.x) > Math.abs(dl.y) ? kx : ky;
  const k = Math.min(MAX_W / w0, Math.max(MIN_W / w0, kRaw));
  const w = w0 * k;
  const h = h0 * k;
  const back = toWorld((sx * w) / 2, (sy * h) / 2, rot);
  const c = { x: a.x + back.x, y: a.y + back.y };
  return { x: c.x - w / 2, y: c.y - h / 2, w, h };
}

/** 旋转区（"四角外侧的环形带"）的屏幕像素带宽。**屏幕像素**而不是画布单位：
 *  缩放画布时手感带宽必须一样（画布单位会跟着放大/缩小，缩到 20% 就变成点不中）。 */
const ROT_ZONE_IN = 12;
const ROT_ZONE_OUT = 30;

/**
 * 屏幕上 `(px, py)` 是不是落在某张（可旋转的）图片的**四角外侧旋转区**里。
 * 是 → 返回最近的那个角；不是 → `null`。
 *
 * 判据（全部在屏幕像素里量，见 `ROT_ZONE_IN`）：
 *  ① 点在**旋转后的矩形内**不算（图内是拖图 / 点选的手势地盘）；
 *  ② 到四个**旋转后的角点**的屏幕距离 ∈ `[ROT_ZONE_IN, ROT_ZONE_OUT]`，取最近的那个角。
 *
 * 为什么按角算而不是"沿法线外扩一圈"：旋转手势在角**外侧**（Adobe AI 的同款位置），
 * 四角各有一块环形带，用户从哪个角起手都行；贴边中点外侧留给"拉线点 / 侧边"。
 */
function rotZoneCorner(
  box: Box,
  rotDeg: number,
  rootRect: { left: number; top: number },
  v: { x: number; y: number; k: number },
  px: number,
  py: number,
): Corner | null {
  const k = v.k > 0 && Number.isFinite(v.k) ? v.k : 1;
  const hx = box.w / 2;
  const hy = box.h / 2;
  const c = { x: box.x + hx, y: box.y + hy };
  /* 指针 → 画布坐标 → 旋转局部系（相对中心） */
  const p = { x: (px - rootRect.left - v.x) / k, y: (py - rootRect.top - v.y) / k };
  const local = toLocal(p.x - c.x, p.y - c.y, rotDeg);
  /* ① 落在（旋转后的）框里 → 不是旋转区 */
  if (local.x >= -hx && local.x <= hx && local.y >= -hy && local.y <= hy) return null;
  /* ② 到四个角点的**屏幕**距离 */
  let best: Corner | null = null;
  let bestD = Infinity;
  for (const cn of CORNERS) {
    const w = toWorld(cn.includes("l") ? -hx : hx, cn.includes("t") ? -hy : hy, rotDeg);
    const qx = rootRect.left + v.x + (c.x + w.x) * k;
    const qy = rootRect.top + v.y + (c.y + w.y) * k;
    const d = Math.hypot(px - qx, py - qy);
    if (d >= ROT_ZONE_IN && d <= ROT_ZONE_OUT && d < bestD) {
      bestD = d;
      best = cn;
    }
  }
  return best;
}

/* ================================================================================
   AM-0020：便签也能旋转 + 多选/组选区绕中心刚性旋转（纯函数）+ 手柄光标随角度
   ================================================================================

   几何口径与 AM-0014 **同一套**（不新造第二套）：`x/y/w/h` 永远是未旋转轴对齐盒，
   `rot` 是绕盒子中心的度（正 = 顺时针）。多选旋转只是把"一个盒子绕自己中心转"换成
   "一堆盒子各自绕**选区包围盒中心**转"： */

/** 盒中心（画布坐标）。单张旋转的枢轴、多选旋转的枢轴、旋转后的落点都从它推。 */
function centerOf(b: Box): { x: number; y: number } {
  return { x: b.x + b.w / 2, y: b.y + b.h / 2 };
}

/**
 * 整组绕 `pivot` 刚性旋转 `dDeg` 度（AM-0020）。
 *
 * 每个成员：① 自己的中心 `c0` 绕 pivot 转 `dDeg`（`toWorld` 就是 `R(θ)`，不新造矩阵）；
 * ② 自身角度 `rot += dDeg`；③ `w/h` 不变 → `x' = c'.x - w/2`（盒子是"未旋转盒"，只换了位置）。
 * 于是成员之间的**相对位置与角度差都保持**（刚体），整组看起来就是绕选框中心转了一下。
 *
 * 返回的角度**不归一**（前端 `rotRef` 存累积值，和 AM-0014 一致）；归一是落库那一步
 * `norm_rot` 的事。`dDeg` 已由调用方按 Ctrl 吸附过（吸附的是**整组增量**，见 `onMove`）。
 */
function rotateMembers(
  members: { key: number; box: Box; rot0: number }[],
  pivot: { x: number; y: number },
  dDeg: number
): { key: number; box: Box; rot: number }[] {
  return members.map((m) => {
    const c0 = centerOf(m.box);
    const off = toWorld(c0.x - pivot.x, c0.y - pivot.y, dDeg);
    const cx = pivot.x + off.x;
    const cy = pivot.y + off.y;
    return {
      key: m.key,
      box: { x: cx - m.box.w / 2, y: cy - m.box.h / 2, w: m.box.w, h: m.box.h },
      rot: m.rot0 + dDeg,
    };
  });
}

/* ================================================================================
   AM-0022：选区框随选区旋转角倾斜（组基准角 B + 倾斜框几何）

   口径（owner 2026-12-17 09:57：`这个是要跟着之前旋转的角度走的，不然用户不知道
   之前旋转了多少度`）：多选/组选区的 `.board-selbox` 不再是轴对齐的，而是**跟成员
   的角度走** —— 成员同角就按那个角；混合角按「组基准角 B」。

   B 是**纯函数**（`groupBaseAngle` 只吃成员的 `rot`）：不写 state / 不写 ref / 不落库。
   为什么必须纯函数：① 重渲染/重开板要算出同一个 B；② 整组旋转 Δ 后 B 必须跟着 +Δ；
   ③ 不动 `rot` 的操作（移动/组缩放）B 天然不变；④ 全员同角时 B == 该角。
   ================================================================================ */

/** 角度归一到 `(-180,180]`（与后端 `norm_rot` 同口径）；`-0` 抹成 `0` */
function normDeg180(d: number): number {
  let x = ((d % 360) + 360) % 360; // [0, 360)
  if (x > 180) x -= 360; // (-180, 180]
  return x === 0 ? 0 : x;
}

/** 帧几何的成员条目：`box` 是**未旋转**轴对齐盒，`rot` 是自身角度（度；正 = 顺时针） */
type FrameMember = { key: number; box: Box; rot: number };

/** 选区帧：`box` 是未旋转轴对齐盒（渲染 = left/top/w/h），`rot` = 基准角 B（渲染 = rotate(B)） */
type Frame = { box: Box; rot: number };

/**
 * **组基准角 B**（AM-0022 W0 定稿）：选区/组选区的"当前姿态角"。
 *
 * 取值 = 成员角度的**面积加权圆周均值**：
 *   `aᵢ = max(1, wᵢ·hᵢ)`，`B = atan2(Σ aᵢ·sinθᵢ, Σ aᵢ·cosθᵢ)`（度）→ `normDeg180`。
 * 退化（`|Σ|/Σa < 1e-6`，如恰好 0° 与 180° 对顶）→ 取**面积最大成员**的角度（同面积取 key 最小）。
 *
 * 性质（= ready.md AC-3 的五条）：
 *  ① 确定性纯函数（只吃成员 `rot`）→ 重渲染 / 重新选中都是同一个 B；
 *  ② 等变：全员 `rot += Δ` ⇒ Σ 向量整体转 Δ ⇒ `B' = normDeg180(B + Δ)`；
 *  ③ 不动 `rot` 的操作（`gmove` / `gsize`）⇒ B 不变；
 *  ④ 落库 `rot` 由后端归一到 `(-180,180]`，而 B 是 360° 周期函数且对归一化不变
 *     ⇒ 关板重开、重选同批成员 → B 相同；
 *  ⑤ 全员同角 θ ⇒ 所有向量同向 ⇒ `B = normDeg180(θ)`（与视觉等价）。
 *
 * 为什么不用"组级持久角度"：选区不是持久实体（按成员集合存记录会随选区变化失效），
 * 而且要动 `core` 列 + 四层 + 迁移；纯函数零成本、零迁移。
 */
function groupBaseAngle(ms: FrameMember[]): number {
  if (!ms.length) return 0;
  let sx = 0;
  let sy = 0;
  let sum = 0;
  let best = ms[0];
  let bestA = -1;
  for (const m of ms) {
    const a = Math.max(1, m.box.w * m.box.h);
    const r = (m.rot * Math.PI) / 180;
    sx += Math.cos(r) * a;
    sy += Math.sin(r) * a;
    sum += a;
    if (a > bestA || (a === bestA && m.key < best.key)) {
      bestA = a;
      best = m;
    }
  }
  if (Math.hypot(sx, sy) / Math.max(1, sum) < 1e-6) return normDeg180(best.rot);
  return normDeg180((Math.atan2(sy, sx) * 180) / Math.PI);
}

/**
 * 选区框的倾斜几何：在基准角 B 的**局部坐标系**里，取"成员旋转后四角"的外接矩形。
 *
 * 为什么在局部系里取 AABB 而不是"世界 AABB 再转 B"：后者在混合角下会松垮（世界包围盒
 * 把斜着的成员包得很大），前者才是紧贴的（成员旋转后的四个角全部投进来取 min/max）。
 * 同角且 `base == θ` 时局部系里每个成员就是自身未旋转盒 ⇒ 结果 == `bboxOf` 绕其中心转 θ
 * （紧贴，AC-1），且**中心不变**（与 `grot` 枢轴保持自洽）。
 * `base = 0` 且成员 `rot = 0` 时逐值等于 `bboxOf`。
 */
function selFrameOf(ms: FrameMember[], base: number): Frame | null {
  if (!ms.length) return null;
  let x0 = Infinity;
  let y0 = Infinity;
  let x1 = -Infinity;
  let y1 = -Infinity;
  for (const m of ms) {
    const c = centerOf(m.box);
    for (const cn of CORNERS) {
      const dx = ((cn === "tl" || cn === "bl" ? -1 : 1) * m.box.w) / 2;
      const dy = ((cn === "tl" || cn === "tr" ? -1 : 1) * m.box.h) / 2;
      const w = toWorld(dx, dy, m.rot); // 成员旋转后的角点（相对自身中心）
      const l = toLocal(c.x + w.x, c.y + w.y, base); // 投到 B 局部系（R(-B)·p）
      x0 = Math.min(x0, l.x);
      x1 = Math.max(x1, l.x);
      y0 = Math.min(y0, l.y);
      y1 = Math.max(y1, l.y);
    }
  }
  const lw = Math.max(1, x1 - x0);
  const lh = Math.max(1, y1 - y0);
  const cw = toWorld(x0 + lw / 2, y0 + lh / 2, base); // 局部 AABB 中心 → 世界
  return { box: { x: cw.x - lw / 2, y: cw.y - lh / 2, w: lw, h: lh }, rot: base };
}

/* ---------------- 四角缩放手柄的光标随角度转（AM-0020，方案 A：内联 SVG data-URI） ----------------
   为什么不用"自绘光标层"（覆盖层跟着指针画一个箭头）：要 `cursor: none` + 处理失焦残留 +
   拖出窗口就丢，而且**截图/录屏里光标本体看不见**（用户截教程图时箭头会消失）。
   内联 `cursor: url(data:…) 12 12, <系统关键字>` 走的还是系统光标那条路，
   而且 `.rot-hot` 那枚环形箭头已经在 WebView2 上实机证明 SVG data-URI 可用。

   纪律（AC-6/AC-7）：
   · 只写 `.board-handle`（图片四角 + 便签那只单手柄）；组框 `.board-selbox-handle` **永不碰**
     （它是轴对齐的组框手柄，不跟着任何角度转）；
   · 角度按 5° 量化，量化到 0（`|rot| < 2.5°`）时**不写内联** → 回落 CSS 系统光标
     （`nwse-resize` / `nesw-resize`，0° 观感与 AM-0014 逐字相同）；
   · SVG 只用 `black` / `white` 具名色双描边（深色板底看白、浅色板底看黑），**零 `#RRGGBB`**；
   · `(base, q)` 缓存 ≤ 2×72 条（5° 一档），旋转拖动中每帧只刷被转元素自己的 ≤4 只手柄。 */

/** 量化步长（度）。5° 一档：手转 45° 与 45.0° 用同一张图，不至于每 0.1° 都换 cursor 串 */
const CURSOR_STEP = 5;

/** `"<base>:<q>" → cursor 串`。**只缓存字符串**（DOM 属性每帧还是要写的，写入前比一下值） */
const cursorCache = new Map<string, string>();

/**
 * 一枚 24×24 的**双向缩放箭头**，基准形状沿 `nwse` 对角线（↖↘），绕中心 (12,12) 转 `deg`。
 * 双描边：外黑粗、内白细 —— 板底深浅两套主题都看得清（和 `.rot-hot` 那枚环形箭头同一手法）。
 */
function cursorSvg(deg: number): string {
  const g = (stroke: string, w: number) =>
    `<g stroke='${stroke}' stroke-width='${w}'>` +
    `<path d='M8 8 L16 16'/>` +
    `<path d='M5.6 10.4 L5.6 5.6 L10.4 5.6'/>` +
    `<path d='M18.4 13.6 L18.4 18.4 L13.6 18.4'/></g>`;
  return (
    `<svg xmlns='http://www.w3.org/2000/svg' width='24' height='24' viewBox='0 0 24 24' ` +
    `fill='none' stroke-linecap='round' stroke-linejoin='round'>` +
    `<g transform='rotate(${deg} 12 12)'>${g("black", 3.4)}${g("white", 1.5)}</g></svg>`
  );
}

/**
 * 某个角手柄在元素角度 `rot` 下该用的 `cursor` 值；`undefined` = **不写内联**
 * （回落 CSS 里的系统光标 —— 0° 就是这样，与 AM-0014 逐字相同）。
 *
 * · `tl` / `br`（含便签那只单手柄：`data-handle` 缺省 → `asCorner` → `br`）基准 `nwse-resize`，
 *   SVG 转 `q`；`tr` / `bl` 基准 `nesw-resize`，SVG 转 `q + 90°`。
 * · 热点 `12 12` = 24×24 的正中心，视觉上就压在角点上。
 * · 尾部永远带一个**系统关键字**兜底：哪版 WebView2 不认 URL cursor，Chromium 会静默回落它
 *   （功能不受影响，只是不随角度转）。
 */
function handleCursor(cn: Corner, rot: number): string | undefined {
  if (!Number.isFinite(rot)) return undefined;
  const q = (((Math.round(rot / CURSOR_STEP) * CURSOR_STEP) % 360) + 360) % 360;
  if (q === 0) return undefined;
  const nwse = cn === "tl" || cn === "br";
  const base = nwse ? "nwse-resize" : "nesw-resize";
  const key = `${base}:${q}`;
  let c = cursorCache.get(key);
  if (!c) {
    const deg = (q + (nwse ? 0 : 90)) % 360;
    c = `url("data:image/svg+xml,${encodeURIComponent(cursorSvg(deg))}") 12 12, ${base}`;
    cursorCache.set(key, c);
  }
  return c;
}

/**
 * 旋转拖动中刷新**这一个元素**自己的手柄光标（图片 4 只 / 便签 1 只，**不遍历全板**）。
 * bucket 没变就不写（`h.style.cursor === next` 提前 return）；角度回到 0 时把内联清掉，
 * 回落成 CSS 里的系统光标。
 */
function paintHandleCursors(el: HTMLElement | null, rot: number): void {
  if (!el) return;
  el.querySelectorAll<HTMLElement>(".board-handle").forEach((h) => {
    const next = handleCursor(asCorner(h.dataset.handle), rot);
    if (next) {
      if (h.style.cursor !== next) h.style.cursor = next;
    } else if (h.style.cursor) {
      h.style.cursor = "";
    }
  });
}

/** 一键整理的**排序**（AM-0014：整理要考虑关联线）。纯函数，确定性。
 *
 * 入参 `keys` 是按**当前阅读序**（从上到下、从左到右）排好的节点 key（图 = gid 正 / 便签 = -nid），
 * `links` 是本板所有关联线（只看两端 key，不看颜色/锚点）。
 *
 * 算法：
 *   ① 以 `keys` 里的位置为下标建无向图；**两端都得在 `keys` 里**的边才算（悬空线忽略）；
 *   ② 求连通分量，分量按「成员里最小的 baseline 下标」升序排；
 *   ③ 分量内从 baseline 最小那个节点起 BFS，邻居按 baseline 下标升序入队 → 该分量的输出顺序；
 *   ④ 分量拼起来。
 *
 * 为什么这样：相连的节点在最终顺序里**连续**（不会被无关素材插到中间），交给瀑布流 `layout`
 * 之后它们就会落在相邻/同列的位置，线不会被拉成跨整块板的长线。
 * 没有连线时每个分量都是单点、按 baseline 下标排 → 输出与输入**逐项相同**（老整理行为不变）。
 */
function tidyOrder(keys: number[], links: BoardLink[]): number[] {
  const n = keys.length;
  if (n === 0) return [];
  const at = new Map<number, number>();
  keys.forEach((k, i) => at.set(k, i));
  const adj: number[][] = Array.from({ length: n }, () => []);
  for (const L of links) {
    const a = at.get(L.aKey);
    const b = at.get(L.bKey);
    if (a == null || b == null || a === b) continue;
    adj[a].push(b);
    adj[b].push(a);
  }
  for (const nb of adj) nb.sort((x, y) => x - y);

  /* 连通分量（普通 DFS；分量的成员顺序不参与排序，只用成员集合与最小下标） */
  const seen = new Array<boolean>(n).fill(false);
  const comps: number[][] = [];
  for (let s = 0; s < n; s++) {
    if (seen[s]) continue;
    const comp: number[] = [];
    const stack = [s];
    seen[s] = true;
    while (stack.length) {
      const vtx = stack.pop() as number;
      comp.push(vtx);
      for (const w of adj[vtx]) {
        if (!seen[w]) {
          seen[w] = true;
          stack.push(w);
        }
      }
    }
    comps.push(comp);
  }
  comps.sort((a, b) => Math.min(...a) - Math.min(...b));

  const out: number[] = [];
  for (const comp of comps) {
    const start = Math.min(...comp);
    const inComp = new Set(comp);
    const vis = new Set<number>([start]);
    const q: number[] = [start];
    for (let h = 0; h < q.length; h++) {
      const vtx = q[h];
      out.push(keys[vtx]);
      for (const w of adj[vtx]) {
        if (inComp.has(w) && !vis.has(w)) {
          vis.add(w);
          q.push(w);
        }
      }
    }
    /* 防御：BFS 本该覆盖整个连通分量。真漏了（数据异常）就按下标补在末尾 —— 绝不丢节点 */
    if (q.length !== comp.length) {
      for (const vtx of [...comp].sort((x, y) => x - y)) {
        if (!vis.has(vtx)) {
          vis.add(vtx);
          out.push(keys[vtx]);
        }
      }
    }
  }
  return out;
}

/** 关联线的预设色板（AM-0014）：第一项 `""` = 默认强调色（色块用 CSS 变量显示，不写死值）。
 *  其余为 `#rrggbb`（后端 `board_link_color` 只收这一种写法）。
 *  挑的是深色板底 + 浅色主题都能分辨、且与 `--link-hot-*` 那 6 个反向高亮色明显不同的颜色。 */
const LINK_PALETTE: { value: string; css: string }[] = [
  { value: "", css: "var(--accent)" },
  { value: "#A78BFA", css: "#A78BFA" },
  { value: "#5B8CFF", css: "#5B8CFF" },
  { value: "#2EC4B6", css: "#2EC4B6" },
  { value: "#5FD37A", css: "#5FD37A" },
  { value: "#FFC93C", css: "#FFC93C" },
  { value: "#FF8F5A", css: "#FF8F5A" },
  { value: "#FF6B6B", css: "#FF6B6B" },
  { value: "#E879F9", css: "#E879F9" },
  { value: "#9A9A94", css: "#9A9A94" },
];

/* ---------------- 标注工具条的三档版式（0.8.1 胶囊改版） ----------------
   owner 给的参考图：白底圆角胶囊 + 「图标在左、短标签在右」的按钮 + 组间细竖线
   + 最右一枚深色圆形「…」把低频工具收进弹层。**只改观感与排版，一个功能都不删**：
   11 个工具全在（主行高频 + 「…」弹层），颜色 / 粗细 / 撤销 / 重做 / 完成原地保留。

   板窗默认只有 450px 宽（`main.rs` 的 `inner_size(450, 325)`），所以工具条按板窗宽度
   分三档 —— 三档都**不横向滚动、不溢出、不被裁**（按 CSS 数值实算的总宽）：
   - ≥ 760px：按钮带文字标签，主行 5 个工具（最舒展，就是参考图那一版）→ 占 697px，
     选中矩形/椭圆多出「填充」按钮时 735px（所以阈值取 760，留 25px 余量）
   - 620–760px：文字标签收起（纯图标 30px），主行仍 5 个 → 占 457 / 490px
   - < 620px：标签收起 + 主行只留 3 个最常用，其余 8 个全进「…」弹层 → 占 358 / 391px
     （板窗默认 450px 就落在这一档：391 ≤ 450，两边还各留 12px 边距） */
const ANN_TB_W_WIDE = 760;
const ANN_TB_W_FEW = 620;

/** 主行高频工具（宽窗 5 个）：选择 / 矩形 / 画笔 / 文字 / 橡皮 */
const ANN_MAIN_TOOLS: AnnTool[] = ["select", "rect", "pen", "text", "eraser"];
/** 极窄窗主行只留 3 个 —— 再留 5 个在 450px 里就装不下了（实测估算见回报） */
const ANN_MAIN_TOOLS_FEW: AnnTool[] = ["select", "rect", "pen"];

/** 「…」的三点图标。`ANN_ICONS` 里没有，也不去动共享的 `boardAnn.tsx`
 *  （那份是截图工具条和灵感板共用的，这里只给板这一处用）。 */
const ANN_MORE_ICON = (
  <svg viewBox="0 0 24 24" width="18" height="18" fill="currentColor" aria-hidden>
    <circle cx="5.6" cy="12" r="1.85" />
    <circle cx="12" cy="12" r="1.85" />
    <circle cx="18.4" cy="12" r="1.85" />
  </svg>
);

export function Board() {
  const t = useT();
  const boot = useMemo(bootData, []);
  const [items, setItems] = useState<BoardItem[]>(() => boot?.items ?? []);
  /* 文字便签：坐标同样住在 `pos`（key = `-nid`），这里的 state 只负责文字与渲染 */
  const [notes, setNotes] = useState<BoardNote[]>([]);
  const notesRef = useRef<BoardNote[]>([]);
  /** 正在编辑的那张便签（nid）；null = 没有 */
  const [editId, setEditId] = useState<number | null>(null);
  /** 编辑中的 textarea：点便签外面时要拿它的当前值去提交 */
  const taRef = useRef<HTMLTextAreaElement | null>(null);
  /** 文字落点模式（owner：像 PS 文字工具那样「点工具 → 在画板任意位置点一下 → 就在那儿开始打字」）。
   *  true 时画布左键按下不再拖图/框选/画标注，而是**在点击点新建一张便签并立刻进入编辑**，
   *  落一张后自动退出（下次再放要重新点工具 / 按 T）。
   *  入口：顶栏「文字」按钮（toggle）/ `T` 键 / 右键菜单「添加文字便签」；退出：Esc / 右键 / 落点一次。 */
  const [noteTool, setNoteTool] = useState(false);
  /** 刚在画布上落下一张便签的时刻：用来吞掉紧跟着合成的 dblclick（连点两下不该顺便 fit 整块板） */
  const notePlaceAt = useRef(0);
  /* 选中集合（0.4.17）：key 和 `pos` 一致 —— 图片 id 正数、便签 `-nid` 负数。
     打组只是把这个集合"黏"下来：点组里任一员时，整组成员自动进选区。 */
  const [sel, setSel] = useState<Set<number>>(new Set());
  const selRef = useRef<Set<number>>(new Set());
  /** 成员 → 组号（0 / 不在表里 = 没打组）。只认后端，前端不自己发号 */
  const [grpMap, setGrpMap] = useState<Map<number, number>>(new Map());
  /** 本机已安装的字体族（后端枚举一次）；空数组 = 还没拿到，下拉只显示常用那几款 */
  const [sysFonts, setSysFonts] = useState<string[]>([]);
  /** 字体选择弹层（本机动辄上千款字体，原生 select 滚不动，改成带搜索的弹层） */
  const [fontPop, setFontPop] = useState(false);
  const [fontQ, setFontQ] = useState("");
  /* 左侧图层面板（0.4.15）：列出板上**所有**图片，点一行 = 置顶 + 视口居中。
     面板默认展开，但只在展开时才渲染列表（2000 张的板不打开就不付这份 DOM 成本）。 */
  const [layersOpen, setLayersOpen] = useState(true);
  /** 当前**最顶层**的那张。只记一张 —— 需求是"最近点哪张哪张在上面"，不是 PS 那种层叠序 */
  const [topId, setTopId] = useState<number | null>(null);
  /* 置顶开关（默认开）：板子是拖到一边对着主窗看参考的，被主窗盖住就失去意义。
     初值只是"新窗口的默认值"，真值问后端 —— 用户可能刚点过，本地值会撒谎。 */
  const [boardTop, setBoardTop] = useState(true);
  useEffect(() => {
    void source
      .boardIsTop()
      .then((v) => setBoardTop(v))
      .catch(() => {});
  }, []);
  /* 乐观更新：先把按钮翻过去，后端认下的值再校正一次；失败就翻回原值并静默
     （顶栏没有地方挂红字，置顶失败也不影响画布上的任何操作）。 */
  const toggleTop = useCallback(() => {
    const want = !boardTop;
    setBoardTop(want);
    void source
      .boardTop(want)
      .then((real) => setBoardTop(real))
      .catch(() => setBoardTop(!want));
  }, [boardTop]);
  const { boxes, width: cw, height: ch } = useMemo(() => layout(items), [items]);
  const boxById = useMemo(() => {
    const m = new Map<number, Box>();
    items.forEach((it, i) => m.set(it.id, boxes[i]));
    return m;
  }, [items, boxes]);

  const rootRef = useRef<HTMLDivElement>(null);
  const canvasRef = useRef<HTMLDivElement>(null);
  /** 每张图当前的位置与尺寸（画布坐标）。拖动时只改这张的 DOM，松手才写回这里 */
  const pos = useRef<Map<number, Box>>(new Map());
  /** 每张图的旋转角（度，绕盒子中心；AM-0014）。**不进 React state**：
   *  旋转手势每帧改它 + 直接改那一张的 `style.transform`，拖动中零 re-render。
   *  缺省（不在表里）= 0 = 不旋转；键是图片 gid（便签不旋转，没有条目）。 */
  const rotRef = useRef<Map<number, number>>(new Map());
  /** 已经**落库**的旋转角（`gid → rot`；AM-0014）。
   *  只在"角度真的变了"的时候才发 `am_board_rot_put`：每次拖图/缩放都白写一次 IPC 没必要。
   *  也正因为有它，"从 45° 转回 0°"才写得下去 —— 只看 `if (rot)` 会把 0 当成"不用写"漏掉。 */
  const rotSaved = useRef<Map<number, number>>(new Map());
  const vp = useRef({ x: 0, y: 0, k: 1 });
  const [zoom, setZoom] = useState(1);
  const [vis, setVis] = useState<Set<number>>(new Set());
  /** 当前挂了"高清层"的那些图（放大到超过缩略图像素时才挂，见 `hiPxFor`）。
   *  用 Set 而不是逐张判断：换档要带**迟滞**，否则缩放到临界点时每帧都在挂/拆 <img>。 */
  const [hi, setHi] = useState<Set<number>>(new Set());
  /** 拖角改过尺寸之后 +1：`pos` 是 ref、改它不触发渲染，高清层就不知道盒子变大了。
   *  这个计数器只用来把"尺寸变了"这件事推给那个 effect（每块板一次手势一次）。 */
  const [hiTick, setHiTick] = useState(0);
  const [broken, setBroken] = useState<Set<number>>(new Set());
  /** 缩略图已经重试过几次（`id → 次数`）：次数进 `src` 的查询串，让 WebView 重新发请求 */
  const [thumbTry, setThumbTry] = useState<Map<number, number>>(new Map());
  const thumbTries = useRef<Map<number, number>>(new Map());
  const thumbTimers = useRef<Map<number, number>>(new Map());
  const [menu, setMenu] = useState<{
    x: number;
    y: number;
    id: number | null;
    /** 右键落在便签上：nid */
    note?: number;
    /** 右键落在标注上：aid（画布上的那层 或 图层面板里那一行） */
    ann?: number;
    /** 右键落在关联线上：lid（命中带或改挂端点都算） */
    link?: number;
  } | null>(null);
  const [active, setActive] = useState<number | null>(null); // 悬停/拖动中的那张：显示缩放手柄
  /* 操作反馈（粘贴成功/失败）：画布上没有 toast，横幅也不该常驻，就一条两秒半的提示 */
  const [hint, setHint] = useState<{ text: string; bad: boolean } | null>(null);

  /* 这块板子的窗口是否已最大化。**两处消费，必须同源**：
     ① 标题栏按钮的图标（方框 ↔ 双框）；
     ② `.board-root` 的 `is-maxed` 类 —— 抹掉四周那 3px 阴影边距（否则最大化后
        四边各留一条透明缝，露出桌面，就是 owner 截图里"没填满"的那圈）。
     两者要是各算各的，就会出现"图标说已最大化、边距还留着"的错位。 */
  const maxed = useWindowMaxed();

  /* ---------------- 标注（截图工具条那一套，0.6.x） ----------------
     一笔 = 一层：`annLayers` 就是画布上的绘制顺序（z 小的在前）。
     几何存在 `op` 里（**相对本层原点**），所以拖动改的只是 x / y；
     落库的 `payload` 和 `op` 是同一个东西 —— 位置变了 payload 不用重写。
     工具的临时状态（颜色 / 粗细 / 填充）只是"下一笔的默认值"，不进库。 */
  const [annOpen, setAnnOpen] = useState(false);
  const [annTool, setAnnTool] = useState<AnnTool>("select");
  const [annColor, setAnnColor] = useState(ANN_COLORS[7]);
  /** 线宽（画布单位） */
  const [annWeight, setAnnWeight] = useState(2);
  /** 字号（文字 / 序号工具用）。和线宽分开：画线的 2px 当字号只有 8px，太离谱 */
  const [annFont, setAnnFont] = useState(18);
  const [annFill, setAnnFill] = useState(false);
  const [annPalette, setAnnPalette] = useState(false);
  /* 0.8.1 胶囊工具条的两个版式开关 —— 只影响观感，不改任何工具语义。
     `annMore`：最右「…」的弹层开着没有（低频工具都收在里面）。
     `annWinW`：板窗宽度，只给工具条挑档位用（ANN_TB_W_WIDE / ANN_TB_W_FEW）。 */
  const [annMore, setAnnMore] = useState(false);
  const [annWinW, setAnnWinW] = useState(() =>
    typeof window === "undefined" ? 1024 : window.innerWidth
  );
  /* 工具条关着时不挂监听（平时零开销）；顺手把弹层收起，免得下次开条时还开着 */
  useEffect(() => {
    if (!annOpen) {
      setAnnMore(false);
      return;
    }
    const onResize = () => setAnnWinW(window.innerWidth);
    onResize();
    window.addEventListener("resize", onResize);
    return () => window.removeEventListener("resize", onResize);
  }, [annOpen]);
  /* 点工具条外面 = 收起「…」弹层。用捕获阶段，但**只关弹层**：
     不 preventDefault、不 stopPropagation —— 那一下照旧落到画布上（拖图/落字都不受影响）。 */
  useEffect(() => {
    if (!annMore) return;
    const onDown = (e: MouseEvent) => {
      const tgt = e.target instanceof HTMLElement ? e.target : null;
      if (tgt?.closest(".board-anntools")) return;
      setAnnMore(false);
    };
    window.addEventListener("mousedown", onDown, true);
    return () => window.removeEventListener("mousedown", onDown, true);
  }, [annMore]);
  const [annLayers, setAnnLayers] = useState<AnnLayer[]>([]);
  const annLayersRef = useRef<AnnLayer[]>([]);
  /** 选中的标注层（aid）；null = 没选 */
  const [annSel, setAnnSel] = useState<number | null>(null);
  const annSelRef = useRef<number | null>(null);
  /** 序号工具的下一个号（同板递增，读回来时按已有最大号续上） */
  const annNextRef = useRef(1);
  /** 文字工具的落点（画布坐标）；null = 没在输入 */
  const [annTextAt, setAnnTextAt] = useState<AnnPt | null>(null);
  const annTextRef = useRef<HTMLInputElement>(null);
  /** 输入框提交一次就锁住：Enter 提交后节点被卸载，个别情况下还会补一个 blur，
   *  不加这道闸会同一段文字落两次层。 */
  const annTextLock = useRef(false);
  /** 撤销 / 重做（AM-0023）：标注的每一步也进**板统一栈**（原来这里是独立的
   *  `annUndo` / `annRedo` 两个快照栈，撤销键在"工具条开着/没开着"之间有两套语义 ——
   *  用户按一下 Ctrl+Z 到底撤了哪一样说不清，所以并成一套）。
   *  `annPreRef` = 这一步**动手之前**的整份图层数组（`annStepBegin()` 存、`annStepEnd()` 用）。 */
  const annPreRef = useRef<AnnLayer[] | null>(null);
  /** 拖拽过程中的预览画布（直接改 DOM，不走 React） */
  const annLiveRef = useRef<HTMLCanvasElement>(null);

  useEffect(() => {
    notesRef.current = notes;
  }, [notes]);

  useEffect(() => {
    annLayersRef.current = annLayers;
  }, [annLayers]);

  useEffect(() => {
    annSelRef.current = annSel;
  }, [annSel]);

  useEffect(() => {
    selRef.current = sel;
  }, [sel]);

  /* ---------------- 关联线：状态 / 盒子 / 落库（AM-0008） ----------------
     一条线**不缓存几何**：只存两端的 key 与挂在哪条边，端点每帧从节点盒子现算
     （`linkGeom` 是纯函数，见 lib/boardLinks.ts）。所以节点一动，线自动跟着走，
     不存在"节点动了线还在老位置"的中间态 —— 这正是它不能塞进 `board_ann` 的原因。

     这一整块**故意放在所有 effect 之前**：下面"量便签字框"那个 effect 要在尺寸变了
     之后立刻把线端拽回新边框（`syncLinksOf`），声明晚了会在渲染期撞上 TDZ。 */
  const [links, setLinks] = useState<BoardLink[]>([]);
  const linksRef = useRef<BoardLink[]>([]);
  /** AM-0023：板统一撤销 / 重做栈。**刻意不进 React state** —— 它变了不需要重渲染
   *  （什么时候重渲染由一个版本号 `undoVer` 决定，见下）。 */
  const undoStack = useRef<BStep[]>([]);
  const redoStack = useRef<BStep[]>([]);
  /** 入栈深度上限（= `prefs.undoSteps`，板窗经 `uiPrefsGet` 惰性重读；先按默认 10 起） */
  const undoLimit = useRef(10);
  /** 栈变过（入栈 / 撤销 / 重做）的版本号：只用来刷新按钮禁用态 */
  const [undoVer, setUndoVer] = useState(0);
  /** 撤销/重做正在执行（挡住连按重入；`e.repeat` 也挡了一层） */
  const undoBusy = useRef(false);
  /** 把一步压进撤销栈：**新操作清空重做栈**，并按 `undoLimit`（= `prefs.undoSteps`）截断。
   *  空步（一条变更都没有）不入栈 —— 免得按一下 Ctrl+Z 什么都不动还白占一格。 */
  const pushStep = useCallback((st: BStep) => {
    if (!st.changes.length) return;
    const s = undoStack.current;
    s.push(st);
    const lim = Math.max(1, undoLimit.current);
    if (s.length > lim) s.splice(0, s.length - lim);
    redoStack.current = [];
    setUndoVer((v) => v + 1);
  }, []);

  /** **落库成功才入栈**：`p` 是这次写入的 Promise（`remember` / `delNote` … 的返回值），
   *  失败就如实报红字且**不入栈** —— 不允许"栈说能撤、库里却没有"。 */
  const recordAfter = useCallback(
    async (p: Promise<unknown> | void, changes: BChange[]): Promise<void> => {
      if (!changes.length) return;
      try {
        await p;
      } catch (e) {
        setHint({ text: String(e), bad: true });
        return;
      }
      pushStep({ changes });
    },
    [pushStep]
  );
  /** 选中的那条线（lid）；null = 没选。和便签/图片的 `sel`、标注的 `annSel` 三选一 */
  const [linkSel, setLinkSel] = useState<number | null>(null);
  const linkSelRef = useRef<number | null>(null);
  /** 线的 SVG 根 / 拉线时那根橡皮筋（后者只改 `d`，不走 React） */
  const linksSvgRef = useRef<SVGSVGElement | null>(null);
  const bandRef = useRef<SVGPathElement | null>(null);
  /** 拉线手势。**不进 React state** —— 和 `drag` / `pan` / `marq` 同构：
   *  拖动中每帧 setState 会让整块板（上千张图）重渲染。 */
  const linking = useRef<{
    mode: "new" | "reroute";
    /** 改挂时那条线的 lid */
    lid?: number;
    /** 改挂时**被抓的那一头**（新建时没有这个字段，动的一律是 b 端） */
    end?: "a" | "b";
    /** 不动的那一端：橡皮筋从这里出发 */
    fromKey: number;
    fromSide: LinkSide;
    /** 不动那一端的锚点位置（`null` = 自动）。改挂时**原样保留**，不许被这次拖动重置 */
    fromT: number | null;
    /** 改挂时**被抓端点原本挂在哪个节点**上 —— 判断"这一下是在沿边滑，还是在往别的节点上改挂" */
    selfKey?: number;
    /** 按下的屏幕坐标（判断"有没有真的拖动过"） */
    sx: number;
    sy: number;
    moved: boolean;
    /** 当前被瞄准的节点 key（用来摘掉上一帧的高亮，避免满画布残留 `.link-hot`） */
    hot: number | null;
    /** 沿边滑动的实时结果（`null` = 指针已经离开源节点，不是滑动）。只在这一个手势里有效 */
    slide: { side: LinkSide; t: number } | null;
  } | null>(null);

  useEffect(() => {
    linksRef.current = links;
  }, [links]);

  useEffect(() => {
    linkSelRef.current = linkSel;
  }, [linkSel]);

  /** 取某个节点的盒子。**和渲染图片/便签用的是同一处兜底**（`pos` 为准、没有才回落到
   *  便签自身记录 / 瀑布流盒子），不新造一份 —— 否则线会贴着"另一个盒子"的边。
   *  故意不读 DOM：这个函数在手势里每帧被调几十次，读 `offsetWidth` 会每帧强制布局。 */
  const boxOf = (key: number): Box => {
    const b = pos.current.get(key);
    if (b) return b;
    if (key < 0) {
      const n = notesRef.current.find((x) => x.nid === -key);
      if (n) return { x: n.x, y: n.y, w: n.w, h: n.h };
    }
    return boxById.get(key) ?? { x: 0, y: 0, w: CW, h: CW };
  };
  /** `syncLinksOf` 是 `useCallback([])`（手势里要稳定引用），
   *  所以拿盒子必须经由 ref —— 否则它会永远用第一次渲染时那份 `boxById`。 */
  const boxOfRef = useRef(boxOf);
  boxOfRef.current = boxOf;

  /**
   * 所有线的包围盒（画布单位）：每个端点的锚点 + 可选额外点（拉线时的指针）+ 8px 余量。
   *
   * **这个盒子同时是 SVG 的视口**，不能省：`.board-links` 的 CSS 是 0×0，而 0×0 的 SVG
   * 在 Blink 里贴不住鼠标 —— 绘制可以靠 `overflow: visible` 溢出画，**命中测试要过视口边界检查**。
   * 线的命中带和改挂圆点都是交互内容，装不进视口就等于"点不中线"（AC-06 两条删路直接失效）。
   * 有了真实视口，橡皮筋也不需要靠溢出绘制了：拉线时把指针临时框进来（见 `drawBand`）。
   */
  const linkBoxOf = useCallback(
    (
      list: BoardLink[],
      extra: { x: number; y: number }[] = []
    ): { minX: number; minY: number; w: number; h: number } => {
      const box = boxOfRef.current;
      let x0 = Infinity;
      let y0 = Infinity;
      let x1 = -Infinity;
      let y1 = -Infinity;
      const add = (p: { x: number; y: number }) => {
        x0 = Math.min(x0, p.x);
        y0 = Math.min(y0, p.y);
        x1 = Math.max(x1, p.x);
        y1 = Math.max(y1, p.y);
      };
      for (const L of list) {
        /* 用 `linkBBox`（**含两个控制点**）而不是只取两个锚点：曲线会鼓出端点盒之外，
           只框锚点就会让鼓出去的那截"看得见但点不中"（QA Bug-2）。
           凸包性质保证：框住 4 个控制点 = 框住整条曲线。
           `L` 本身就是 `LinkSpec`（aSide/aT/bSide/bT），自动端在这里现解，别再单独算一遍。 */
        const bb = linkBBox(box(L.aKey), box(L.bKey), L);
        add({ x: bb.x, y: bb.y });
        add({ x: bb.x + bb.w, y: bb.y + bb.h });
      }
      for (const p of extra) add(p);
      if (!Number.isFinite(x0)) return { minX: 0, minY: 0, w: 0, h: 0 };
      /* `PAD` 是**描边余量**，不能退成 0：命中带 12 画布单位、向两侧各外扩 6，
         视口若刚好贴住曲线，命中带的外缘仍会被裁掉一半；端点圆点 r=5 同理。
         8 = max(6, 5) + 一点余量。曲线本身的鼓包由 `linkBBox` 负责，不靠这个数。 */
      const PAD = 8;
      return { minX: x0 - PAD, minY: y0 - PAD, w: x1 - x0 + PAD * 2, h: y1 - y0 + PAD * 2 };
    },
    []
  );

  /** 把 SVG 的视口摆到包围盒上。`viewBox` 与 CSS 尺寸**给同一组数** → 缩放比恒为 1，
   *  效果就是一次纯平移，子元素的坐标仍然是画布单位（不会出现"viewBox 把几何压扁"）。
   *  这里写 inline style 覆盖 `.board-links` 的 `width/height/left/top`：
   *  视口尺寸必须跟着内容走，否则命中测试会被裁在旧范围里。
   *  ⚠ 两个数必须成对更新：只改 viewBox 不改尺寸 = 缩放错；只改尺寸不改 viewBox = 错位。 */
  const applyLinkViewport = useCallback(
    (svg: SVGSVGElement, b: { minX: number; minY: number; w: number; h: number }) => {
      if (!(b.w > 0) || !(b.h > 0)) return;
      svg.setAttribute("viewBox", `${b.minX} ${b.minY} ${b.w} ${b.h}`);
      svg.style.left = `${b.minX}px`;
      svg.style.top = `${b.minY}px`;
      svg.style.width = `${b.w}px`;
      svg.style.height = `${b.h}px`;
    },
    []
  );

  /** 某个节点动了 → 把挂在它身上的线**只改 DOM** 重算一遍（不 setState）。
   *  代价是 O(该节点的度)，组拖动时每个成员各调一次。 */
  const syncLinksOf = useCallback((key: number) => {
    const svg = linksSvgRef.current;
    if (!svg) return;
    const box = boxOfRef.current;
    for (const L of linksRef.current) {
      if (L.aKey !== key && L.bKey !== key) continue;
      const g = svg.querySelector(`[data-link-g="${L.lid}"]`);
      if (!g) continue;
      /* 自动端每帧现算 → 节点一动，锚点可能从"边中点"挪到"角上"（线从曲线变直线），
         所以 path 的 `d` 和两个端点圆点必须**同一份** `linkGeom` 出，不能各算一次。 */
      const gm = linkGeom(box(L.aKey), box(L.bKey), L);
      g.querySelectorAll("path").forEach((p) => p.setAttribute("d", gm.d));
      /* 选中时那两个"改挂端点"的圆点也要跟着走，否则拖节点的瞬间它们会留在原地 */
      const da = g.querySelector('[data-link-end="a"]');
      const db = g.querySelector('[data-link-end="b"]');
      if (da) {
        da.setAttribute("cx", String(gm.a.pt.x));
        da.setAttribute("cy", String(gm.a.pt.y));
      }
      if (db) {
        db.setAttribute("cx", String(gm.b.pt.x));
        db.setAttribute("cy", String(gm.b.pt.y));
      }
    }
    /* 节点挪远了，视口得跟着包住整组线 —— 否则滚到新位置的那条线点不中 */
    applyLinkViewport(svg, linkBoxOf(linksRef.current));
  }, [applyLinkViewport, linkBoxOf]);

  /** 节点没了（文字框被删 / 清空即删）→ 前端也把线从 state 里摘掉。
   *  库那边 `board_note_del` 已经在**同一事务**里级联删了行，这里只是不让前端留幽灵数据
   *  （`liveLinks` 虽会过滤掉，但留着会污染后续的改挂/撤销判断）。 */
  const dropLinksOf = useCallback((key: number) => {
    const next = linksRef.current.filter((L) => L.aKey !== key && L.bKey !== key);
    if (next.length === linksRef.current.length) return;
    linksRef.current = next;
    setLinks(next);
    if (linkSelRef.current != null && !next.some((L) => L.lid === linkSelRef.current)) {
      linkSelRef.current = null;
      setLinkSel(null);
    }
  }, []);

  /** 一条线落库：`lid = null` 新建（后端发号），否则**原地改挂**（同一 lid，不新增行）。
   *  `movingEnd` 说明这一次动的是哪一头 —— 新建时动的是 `b`（源是 `a`），
   *  改挂时动的是用户抓住的那一头；`fixed*` 永远是**不动的那一端**。
   *
   *  `movingT / fixedT` 是**锚点位置**：`null` = 这一端自动（最短连线），`0..1` = 手动钉死。
   *  新建一律两端 `null`（用户从哪条边拉出来只是起手，落定后由几何挑最优的那一对）；
   *  改挂只重置"动的那一端"，不动的那一端**原样保留**（包括它是不是手动）。
   *
   *  为什么是 `await` 之后才进 state（而不是先乐观 push 再回滚）：
   *  `am_board_link_put` 是一次本地 SQLite 写（毫秒级），感知不到延迟；而乐观插一条
   *  临时 lid 的线要再配一套"发号回来换 lid / 失败删临时行"的收尾 —— 那正是本文件
   *  `annCommit` 里那类"幽灵层"问题的来源。这里少一个失败态。 */
  const commitLink = useCallback(
    async (
      lid: number | null,
      movingEnd: "a" | "b",
      movingKey: number,
      movingSide: LinkSide,
      movingT: number | null,
      fixedKey: number,
      fixedSide: LinkSide,
      fixedT: number | null
    ): Promise<boolean> => {
      const board = boot?.board;
      if (!board) return false;
      const aKey = movingEnd === "a" ? movingKey : fixedKey;
      const aSide = movingEnd === "a" ? movingSide : fixedSide;
      const aT = movingEnd === "a" ? movingT : fixedT;
      const bKey = movingEnd === "a" ? fixedKey : movingKey;
      const bSide = movingEnd === "a" ? fixedSide : movingSide;
      const bT = movingEnd === "a" ? fixedT : movingT;
      /** AM-0023：改挂前的样子（新建时为 `null` = "这一步之前没有这条线"） */
      const old = lid == null ? null : (linksRef.current.find((L) => L.lid === lid) ?? null);
      try {
        const realLid = await source.boardLinkPut(board, lid, aKey, aSide, aT, bKey, bSide, bT);
        const after: BoardLink = {
          lid: realLid,
          aKey,
          aSide,
          aT,
          bKey,
          bSide,
          bT,
          /* AM-0014：新线默认 `color: ""`（= 默认强调色），与库里那列的 `DEFAULT ''` 同口径 */
          color: old?.color ?? "",
        };
        const next =
          lid == null
            ? [...linksRef.current, after]
            : linksRef.current.map((L) =>
                L.lid === lid ? { ...L, aKey, aSide, aT, bKey, bSide, bT } : L
              );
        linksRef.current = next;
        setLinks(next);
        /* AM-0023：新建 / 改挂都进统一栈（`before = null` = 之前没有这条线）。
           改挂成同一个样子（点回原来的边）不算一步，别白清重做栈。 */
        if (!old || !sameLink(old, { ...old, aKey, aSide, aT, bKey, bSide, bT })) {
          pushStep({
            changes: [{ k: "link", lid: realLid, before: old ? { ...old } : null, after }],
          });
        }
        return true;
      } catch (e) {
        /* 自连 / 节点刚被删（后端同样会 Err）：如实报到横幅上，前端不留半条线 */
        setHint({ text: String(e), bad: true });
        return false;
      }
    },
    [boot?.board, pushStep]
  );

  /** 「恢复自动最短连接」：把两端的手动位置都清成 `null`，让几何重新按最短点对挑。
   *
   *  为什么两端一起清而不是只清一端：用户点这一项的意图是"这条线不要我管了"，
   *  只清一端会留下"一半手动一半自动"的中间态 —— 看上去还是弯的，用户会以为没生效。
   *  已经是全自动时不写库（避免无谓的 `updated_at` 抖动）。 */
  const resetLinkAuto = useCallback(
    (lid: number) => {
      const L = linksRef.current.find((x) => x.lid === lid);
      if (!L) return;
      if (L.aT == null && L.bT == null) return;
      /* movingEnd 传 "a" 且 fixed 是 b 端：`commitLink` 里按这个顺序重排后
         a 仍是 aKey、b 仍是 bKey，端点方向不会翻。 */
      void commitLink(lid, "a", L.aKey, L.aSide, null, L.bKey, L.bSide, null);
    },
    [commitLink]
  );

  /** 删一条线（三种删法里"点线选中 + Delete"和"右键删除"都走这里）。
   *
   *  `record = false` 是给**批量删除**用的：一次删 5 条线时如果每条都入栈，
   *  用户要按 5 次 Ctrl+Z 才回到原样，而且中间态是"线回来了一半" —— 那是更糟的体验。
   *  批量场景由调用方先压一条整组记录，再逐条静默删。 */
  const delLink = useCallback(
    (lid: number, record = true) => {
      const target = record ? linksRef.current.find((L) => L.lid === lid) : undefined;
      const next = linksRef.current.filter((L) => L.lid !== lid);
      linksRef.current = next;
      setLinks(next);
      if (linkSelRef.current === lid) {
        linkSelRef.current = null;
        setLinkSel(null);
      }
      const board = boot?.board;
      if (board) {
        const pLink = source.boardLinkDel(board, lid);
        if (target) void recordAfter(pLink, [{ k: "link", lid, before: { ...target }, after: null }]);
        else void pLink.catch((e) => setHint({ text: String(e), bad: true }));
      }
    },
    [boot?.board, recordAfter]
  );

  /** 给一条关联线改颜色（AM-0014）：`color = ""` 恢复默认（`var(--accent)`）。
   *
   *  乐观更新 + 失败回滚（和顶栏 `toggleTop` 同一套）：先改 `linksRef` / state →
   *  线**立刻**变色（颜色是纯视觉属性，没有几何依赖，不会牵动别的线）；
   *  后端 `am_board_link_color` 失败（非法色 / 板已关）就只把**这一条**写回旧色并报错。
   *  为什么乐观：点一下色块就期待马上看到颜色；等一次 IPC 往返才变色像卡了一下。
   *  回滚是"按 lid 写回 prev.color"而不是整表快照还原 —— 期间的其它改动不会被吃掉。 */
  const setLinkColor = useCallback(
    (lid: number, color: string) => {
      const prev = linksRef.current.find((L) => L.lid === lid);
      if (!prev || prev.color === color) return;
      const next = linksRef.current.map((L) => (L.lid === lid ? { ...L, color } : L));
      linksRef.current = next;
      setLinks(next);
      const board = boot?.board;
      if (!board) return;
      const pColor = source.boardLinkColor(board, lid, color);
      void pColor.catch(() => {
        const back = linksRef.current.map((L) =>
          L.lid === lid ? { ...L, color: prev.color } : L
        );
        linksRef.current = back;
        setLinks(back);
      });
      /* 改色也进统一栈（撤销把颜色写回 `before`）—— 报错由 `recordAfter` 统一出红字 */
      void recordAfter(pColor, [
        { k: "link", lid, before: { ...prev }, after: { ...prev, color } },
      ]);
    },
    [boot?.board, recordAfter]
  );

  /** 选中/取消选中一条线。
   *
   *  **双向互斥**：
   *   · 选线 → 清节点选区 + 清标注选中（本函数，`lid != null` 时）；
   *   · 选节点 / 起框选 / 选中或画出一层标注 → 清线的选中（各入口的 `selectLink(null)`）。
   *
   *  为什么必须靠互斥、而不是"记住最后一次选的是谁"：`Delete` 是**固定优先级**
   *  （标注 → 线），键盘处理里没有"当前归属哪个选中域"这一层。只要允许两个选中同时为真，
   *  按一下就可能删掉用户没在关注的那一个 —— QA Bug-1 实测：点线 → 点图片 → `Delete`
   *  删的是线，而用户以为选的是图。互斥让"当前选中"永远唯一，优先级只作兜底。 */
  const selectLink = useCallback((lid: number | null) => {
    linkSelRef.current = lid;
    setLinkSel(lid);
    if (lid == null) return;
    if (annSelRef.current != null) {
      annSelRef.current = null;
      setAnnSel(null);
    }
    if (selRef.current.size) {
      selRef.current = new Set();
      setSel(selRef.current);
    }
  }, []);


  /* 本机字体：只问一次，失败就让下拉停在"常用"那几款（不影响任何功能） */
  useEffect(() => {
    void source
      .systemFonts()
      .then((list) => setSysFonts(Array.isArray(list) ? list : []))
      .catch(() => {});
  }, []);

  /* 字体弹层：点面板外面就收起（点里面由面板自己 stopPropagation 挡住） */
  useEffect(() => {
    if (!fontPop) return;
    const h = (e: MouseEvent) => {
      const t = e.target as HTMLElement;
      if (!t.closest(".board-fontpop") && !t.closest(".board-notebar-fontbtn")) setFontPop(false);
    };
    window.addEventListener("mousedown", h);
    return () => window.removeEventListener("mousedown", h);
  }, [fontPop]);

  /* 点便签以外的**任何地方**（画布空白 / 图片 / 别的便签 / 图层面板 / 顶栏…）= 结束编辑。
     以前只有 textarea 自己失焦才提交，可画布 mousedown 对 textarea 直接 return、面板又
     stopPropagation，点哪儿都不失焦，编辑态只能靠 Esc 退。这里挂在**捕获阶段**：
     在 stopPropagation 之前就拿到事件，一次覆盖所有区域。
     例外：底部便签工具条 + 字体弹层 —— 它们就是编辑时用来改字号/字体/竖排的，
     点一下就退出编辑等于用不了。 */
  useEffect(() => {
    if (editId == null) return;
    const h = (e: MouseEvent) => {
      if (e.button !== 0) return;
      const t = e.target;
      if (!(t instanceof Element)) return;
      if (t.closest(`[data-note="${editId}"]`)) return;
      if (t.closest(".board-notebar, .board-fontpop")) return;
      /* AM081-542：便签是**圆角矩形** —— 圆角切掉的 4 个角像素在 DOM 上命中的是
         root / 父容器（`closest("[data-note]")` 拿不到），只认 DOM 命中就会把
         「点在编辑中便签的圆角边沿」（含落点模式同一像素快速双击的第二击）
         误判成"点外面"→ 立刻 blur → 空签被当成空文本删掉。
         这里补一层**几何命中**：点击坐标落在编辑中便签的直角包围盒内（±2px 容差，
         圆角只是视觉裁切，命中盒按直角算）就算点在便签上。
         · DOM 本来命中的就是 textarea / input（在框内正常打字/选字）→ 上面已 return，
           这里不 preventDefault，光标定位与拖选完全不受影响；
         · DOM 命中外部容器但几何在框内（= 圆角边沿）→ preventDefault + stopPropagation：
           别让这次按下把焦点从 textarea 挪走，也别让它冒泡成画布空白点击/清选区。 */
      const noteEl =
        taRef.current?.closest<HTMLElement>("[data-note]") ??
        canvasRef.current?.querySelector<HTMLElement>(`[data-note="${editId}"]`) ??
        null;
      if (noteEl && !t.closest("textarea, input")) {
        const r = noteEl.getBoundingClientRect();
        const slack = 2;
        if (
          e.clientX >= r.left - slack &&
          e.clientX <= r.right + slack &&
          e.clientY >= r.top - slack &&
          e.clientY <= r.bottom + slack
        ) {
          e.preventDefault();
          e.stopPropagation();
          return;
        }
      }
      /* blur 走的是 textarea 自己的 onBlur → commitNote：空文本照旧删便签，
         有字就存盘，不用在这里重写一遍提交逻辑。 */
      taRef.current?.blur();
    };
    window.addEventListener("mousedown", h, true);
    return () => window.removeEventListener("mousedown", h, true);
  }, [editId]);

  /* 便签的"框"就是文字本身的尺寸（CSS 不设宽高），渲染完量一次写进 `pos` ——
     组框、整组缩放、落库都要真实大小。`offsetWidth` 是布局尺寸，不吃画布 transform。 */
  useEffect(() => {
    const cv = canvasRef.current;
    if (!cv) return;
    for (const n of notes) {
      const el = cv.querySelector<HTMLElement>(`[data-note="${n.nid}"]`);
      if (!el) continue;
      const w = el.offsetWidth;
      const h = el.offsetHeight;
      const b = pos.current.get(-n.nid);
      if (!b || !w || !h) continue;
      if (Math.abs(b.w - w) > 0.5 || Math.abs(b.h - h) > 0.5) {
        pos.current.set(-n.nid, { ...b, w, h });
        /* 改字号 / 改竖排之后框会变宽变高：挂在它身上的线端得立刻跟到新边框上。
           这个 effect 只改 `pos`、不 setState（否则每敲一个字整块板重渲染），
           所以线也必须在这里**直接改 DOM**，等 React 下次渲染是等不到的。 */
        syncLinksOf(-n.nid);
      }
    }
  }, [notes, syncLinksOf]);

  /* Shift + 滚轮 = 挪**窗口**在屏幕上的位置（owner 2026-11-19）。
     它自己管 rAF 合帧与窗口几何缓存，所以整块板只建一次；挂载/卸载跟着组件走。 */
  const winPan = useMemo(
    () =>
      createShiftWheelPan({
        onUnavailable: () =>
          setHint({ text: t("board.shift_pan_unavailable"), bad: true }),
      }),
    []
  );
  /* StrictMode 会「挂载→清理→再挂载」：这里只取消挂起的一帧，控制器本身仍然可用
     （详见 windowShiftPan 里 `cancel` 的注释）。 */
  useEffect(() => () => winPan.cancel(), [winPan]);

  const at = (id: number): Box => pos.current.get(id) ?? boxById.get(id) ?? { x: 0, y: 0, w: CW, h: CW };

  /* ---------------- 画布变换（不走 React） ---------------- */

  const applyVp = useCallback(() => {
    const c = canvasRef.current;
    if (!c) return;
    const { x, y, k } = vp.current;
    c.style.transform = `translate3d(${x}px, ${y}px, 0) scale(${k})`;
    /* 拉线点的**反向缩放**三件套（`.board-linkdot` 读它们算大小 / 环宽 / 命中区）。
       必须写在这里、而不是跟着 `zoom` state 走：`applyVp` 是滚轮每帧直接调的，
       而 `zoom` 是 rAF 节流后的镜像 —— 差一帧就会出现"缩放已经变了、点还是旧尺寸"。
       为什么不用 `vector-effect` 那套：拉线点是 DOM 而不是 SVG，只能这样补偿。

       **数值在这里算好、带单位写进去**，CSS 只负责 var() 取用：
       `calc(10px / var(--vp-k))` 这种"除数是 var()"的写法在老 WebView 上可能整体失效，
       宽度一失效点就直接消失 —— 那比"尺寸不准"严重得多。
       `kk` 兜底 1：k 为 0 / NaN 时除法会给出 Infinity，样式照样废掉。 */
    const kk = Number.isFinite(k) && k > 0 ? k : 1;
    c.style.setProperty("--vp-dot", `${10 / kk}px`);
    c.style.setProperty("--vp-ring", `${1 / kk}px`);
    c.style.setProperty("--vp-hit", `${-6 / kk}px`);
  }, []);

  /** 视口可见集合：只让视口内的图挂 `<img>`（不挂就不解码） */
  const recompute = useCallback(() => {
    const root = rootRef.current;
    if (!root) return;
    const { x, y, k } = vp.current;
    const x0 = -x / k - MARGIN;
    const y0 = -y / k - MARGIN;
    const x1 = (root.clientWidth - x) / k + MARGIN;
    const y1 = (root.clientHeight - y) / k + MARGIN;
    const out = new Set<number>();
    for (const it of items) {
      const b = at(it.id);
      if (b.x + b.w >= x0 && b.x <= x1 && b.y + b.h >= y0 && b.y <= y1) out.add(it.id);
    }
    setVis((old) => (old.size === out.size && [...out].every((v) => old.has(v)) ? old : out));
  }, [items, boxById]);

  /* 高清层：算出"这一帧该给哪几张挂大图"。
     两个阈值（进入 1.02× / 退出 0.75×）是**迟滞**：只有一个阈值时，缩放停在临界点附近
     会每帧挂上又拆掉 <img>，比糊更糟（一直闪）。 */
  useEffect(() => {
    const dpr = window.devicePixelRatio || 1;
    const next = new Set<number>();
    for (const it of items) {
      if (!vis.has(it.id)) continue;
      const b = pos.current.get(it.id) ?? boxById.get(it.id);
      if (!b) continue;
      const base = pxOf(it.src);
      const need = b.w * zoom * dpr;
      const on = hi.has(it.id) ? need > base * 0.75 : need > base * 1.02;
      if (on) next.add(it.id);
    }
    if (next.size !== hi.size || [...next].some((id) => !hi.has(id))) setHi(next);
  }, [zoom, vis, items, boxById, hi, hiTick]);

  /** 按给定包围盒 fit 进窗口并居中（`fit` 和「一键整理」共用：整理时新包围盒还没进 state） */
  const fitTo = useCallback(    (w: number, h: number) => {
      const root = rootRef.current;
      if (!root) return;
      /* 图层面板占了左边一条：可见区从 `pad` 开始，否则 fit 之后内容被面板压住一截 */
      const pad = layersOpen ? LAYERS_W : 0;
      const W = (root.clientWidth || 1200) - pad;
      const H = root.clientHeight || 800;
      // 空板：包围盒是 0，直接让画布原点落在可见区中心（之后粘进来的图就落在视口正中）
      if (!(w > 0) || !(h > 0)) {
        vp.current = { k: 1, x: pad + W / 2, y: H / 2 };
        applyVp();
        setZoom(1);
        recompute();
        return;
      }
      const k = Math.min(1, (W * 0.92) / w, (H * 0.92) / h);
      vp.current = { k, x: pad + (W - w * k) / 2, y: (H - h * k) / 2 };
      applyVp();
      setZoom(k);
      recompute();
    },
    [applyVp, recompute, layersOpen]
  );

  /** 内容包围盒：图片瀑布流 + 便签 + 标注。
   *  便签不参与「一键整理」，但**必须算进 fit** —— 否则 F / 自动适应之后便签会飞到视野外；
   *  标注同理（有人会把注释画在图的边角外面）。 */
  const fitSize = useMemo(() => {
    let w = cw;
    let h = ch;
    for (const n of notes) {
      const b = pos.current.get(-n.nid) ?? { x: n.x, y: n.y, w: n.w, h: n.h };
      w = Math.max(w, b.x + b.w);
      h = Math.max(h, b.y + b.h);
    }
    for (const l of annLayers) {
      w = Math.max(w, l.x + l.w);
      h = Math.max(h, l.y + l.h);
    }
    return { w, h };
  }, [notes, annLayers, cw, ch]);

  /** 按内容包围盒 fit 进窗口并居中 */
  const fit = useCallback(() => fitTo(fitSize.w, fitSize.h), [fitTo, fitSize]);

  /** 保持当前缩放，只把内容包围盒挪到可见区正中。
   *  最大化 / 还原时用它 —— 窗口尺寸变了而画布 transform 没变，元素会留在原来的
   *  左上角坐标上（看起来"跑"到右上角去了，owner 2026-12-11 报的就是这个）。 */
  const centerView = useCallback(() => {
    const root = rootRef.current;
    if (!root) return;
    const pad = layersOpen ? LAYERS_W : 0;
    const W = (root.clientWidth || 1200) - pad;
    const H = root.clientHeight || 800;
    const v = vp.current;
    v.x = pad + (W - fitSize.w * v.k) / 2;
    v.y = (H - fitSize.h * v.k) / 2;
    applyVp();
    recompute();
  }, [applyVp, recompute, layersOpen, fitSize]);

  /* 最大化 ⇄ 还原：**窗口属性 + 内容位置**一起处理（owner 2026-12-11）。
     · 最大化 → 不置顶（铺满整屏还置顶，别的窗口就永远点不到了）；
     · 还原   → 回到置顶（板子本来就是"拖到一边对着主窗看参考"的工具窗）；
     · 两种切换都把内容重新居中：窗口变大/变小，画布 transform 不会自己跟着改。
     用户手动点过置顶开关的话，下一次最大化/还原会把它掰回这条规则 —— 这是有意的：
     这条规则说的是"最大化时**默认**不置顶"，而不是"记住用户上次的临时选择"。 */
  const wasMaxed = useRef(maxed);
  useEffect(() => {
    if (wasMaxed.current === maxed) return;
    wasMaxed.current = maxed;
    const want = !maxed;
    setBoardTop(want);
    void source
      .boardTop(want)
      .then((real) => setBoardTop(real))
      .catch(() => setBoardTop(!want));
    /* 等一帧：resize 事件先到、root 的新尺寸才生效。不延后的话居中按旧尺寸算，
       最大化之后内容还是偏的。 */
    const raf = requestAnimationFrame(() => centerView());
    return () => cancelAnimationFrame(raf);
  }, [maxed, centerView]);

  /** 把某个成员（图片 id 正 / 便签 `-nid` 负）挪到视口正中（装不下才缩）。
   *  图层面板点一行走这里 —— 图片和文字走同一条路。 */
  const focusAt = useCallback(
    (key: number) => {
      const root = rootRef.current;
      if (!root) return;
      const pad = layersOpen ? LAYERS_W : 0;
      const W = (root.clientWidth || 1200) - pad;
      const H = root.clientHeight || 800;
      let b =
        pos.current.get(key) ??
        (key > 0 ? boxById.get(key) : undefined) ?? { x: 0, y: 0, w: CW, h: CW };
      if (key < 0) {
        /* 便签的尺寸以 DOM 为准（改字号后 pos 里那份会过期） */
        const el = elOf(key);
        if (el?.offsetWidth) b = { ...b, w: el.offsetWidth, h: el.offsetHeight };
      }
      const v = vp.current;
      /* 只在"这个装不下"时才改 k：用户当前缩放手感不该被一次点击重置 */
      const need = Math.min(1, (W * 0.86) / Math.max(1, b.w), (H * 0.86) / Math.max(1, b.h));
      const k = need < v.k ? Math.max(0.04, need) : v.k;
      v.k = k;
      v.x = pad + W / 2 - (b.x + b.w / 2) * k;
      v.y = H / 2 - (b.y + b.h / 2) * k;
      applyVp();
      setZoom(k);
      /* 居中后这张可能刚进视口 —— 立刻重算可见集，它才会被挂成 `<img>` */
      recompute();
    },
    [applyVp, recompute, boxById, layersOpen]
  );

  const reset100 = useCallback(() => {
    vp.current = { x: 0, y: 0, k: 1 };
    applyVp();
    setZoom(1);
    recompute();
  }, [applyVp, recompute]);

  /** 以窗口中心为锚点缩一档（顶栏 +/- 用） */
  const zoomBy = useCallback(
    (factor: number) => {
      const v = vp.current;
      const k2 = Math.min(4, Math.max(0.04, v.k * factor));
      const r = rootRef.current;
      const mx = (r?.clientWidth ?? 800) / 2;
      const my = (r?.clientHeight ?? 600) / 2;
      v.x = mx - (mx - v.x) * (k2 / v.k);
      v.y = my - (my - v.y) * (k2 / v.k);
      v.k = k2;
      applyVp();
      setZoom(k2);
      recompute();
    },
    [applyVp, recompute]
  );

  /* ---------------- 标注：坐标 / 命中 / 落库 ----------------
     一切几何都存**画布坐标**（层的 op 是相对本层原点），所以缩放/平移时标注
     跟着图走，不需要任何补偿。屏幕坐标只在"按下/移动"这两个入口换算一次。 */

  /** 新文案的 key 还没进 locales（由主控统一补）：缺翻译时 `t()` 会原样返回 key，
   *  正好用来定位漏翻，所以这里只把 string 收窄成 TKey，不做别的。 */
  const tr = (k: string, vars?: Record<string, string | number>) => t(k as TKey, vars);

  /** 屏幕坐标 → 画布坐标。
   *  **全板唯一的换算入口**：标注、关联线拉线都走这里。算式本身收在
   *  `lib/boardLinks.ts` 的 `canvasPoint`（那份是能纸上验算的定稿版本，带 NaN / k≤0 兜底）；
   *  这里只负责"取一次根元素 rect"，全文件不再有第二处写 `(client - left - vp) / k`。 */
  const annPoint = useCallback((e: { clientX: number; clientY: number }): AnnPt => {
    const r = rootRef.current?.getBoundingClientRect();
    return canvasPoint(e.clientX, e.clientY, r ?? { left: 0, top: 0 }, vp.current);
  }, []);

  /** 位图倍率：跟着缩放走（放大后按新倍率重画一遍，标注不会糊成一片），
   *  但给总像素数封顶 —— 整块板涂满荧光笔的层不压一下会吃掉几十 MB 显存。 */
  const annScale = (w: number, h: number) => annBmpScale(w, h, vp.current.k);

  /** AM-0023：标注的一步 = **动手前存一份图层快照**（`annStepEnd` 落库成功后把它连同
   *  "做完之后的快照"一起压进板统一栈）。换成原来那套 `annCheckpoint` 的两个栈了。 */
  const annStepBegin = useCallback(() => {
    annPreRef.current = annLayersRef.current.map((l) => ({ ...l }));
  }, []);

  /** 收一步：等这次写库落定，然后把 before/after 两份快照压进**同一个**板撤销栈。
   *  没变（比如橡皮擦点空了）就不入栈。 */
  const annStepEnd = useCallback(
    async (p?: Promise<unknown> | void): Promise<void> => {
      const before = annPreRef.current;
      annPreRef.current = null;
      try {
        await p;
      } catch (e) {
        setHint({ text: String(e), bad: true });
        return;
      }
      if (!before) return;
      const after = annLayersRef.current.map((l) => ({ ...l }));
      if (JSON.stringify(before) === JSON.stringify(after)) return;
      pushStep({ changes: [{ k: "ann", before, after }] });
    },
    [pushStep]
  );

  /** 把图层数组整体换成快照里的样子：多的删、少的补、位置/层级变了的更新。
   *  补回来的层会拿到**新的 aid**（老 aid 已经被删了），前端自己认新的那个。 */
  const annApplySnapshot = useCallback(
    async (next: AnnLayer[]) => {
      const board = boot?.board;
      const cur = annLayersRef.current;
      const curById = new Map(cur.map((l) => [l.aid, l]));
      const ids = new Set(next.map((l) => l.aid));
      for (const l of cur) {
        if (!ids.has(l.aid) && board) void boardAnnApi.del(board, l.aid).catch(() => {});
      }
      const out: AnnLayer[] = [];
      for (const l of next) {
        const old = curById.get(l.aid);
        if (old) {
          out.push(l);
          if (board && (old.x !== l.x || old.y !== l.y || old.z !== l.z)) {
            void boardAnnApi.update(board, l.aid, l.x, l.y, l.z).catch(() => {});
          }
          continue;
        }
        let aid = l.aid;
        if (board && l.aid > 0) {
          aid = await boardAnnApi
            .add(board, l.z, l.kind, JSON.stringify(l.op), l.x, l.y, l.w, l.h)
            .catch(() => l.aid);
        }
        out.push({ ...l, aid });
      }
      annLayersRef.current = out;
      setAnnLayers(out);
      setAnnSel((s) => (s != null && out.some((l) => l.aid === s) ? s : null));
    },
    [boot?.board]
  );

  /** 提交一笔：先上屏（临时负数 aid，立刻能看见），后端发号回来再换成真 aid。
   *  这样画的时候不用等 IPC，慢一点也只是"图层面板里的 aid 变一下"。 */
  const annCommit = useCallback(
    async (op: AnnOp) => {
      const b = annBox(op);
      const x = Math.floor(b.x);
      const y = Math.floor(b.y);
      const w = Math.max(1, Math.ceil(b.w) + 1);
      const h = Math.max(1, Math.ceil(b.h) + 1);
      const payload = annEncode(op, b);
      const kind = op.t as AnnTool;
      const z = annLayersRef.current.reduce((m, l) => Math.max(m, l.z), 0) + 1;
      const local = JSON.parse(payload) as AnnOp;
      const temp = -Date.now();
      annLayersRef.current = [
        ...annLayersRef.current,
        { aid: temp, z, kind, x, y, w, h, op: local },
      ];
      setAnnLayers(annLayersRef.current);
      setAnnSel(temp);
      annSelRef.current = temp;
      /* 画完一笔 = 这层被选中：同样要把关联线的选中退掉（否则画标注时线还亮着，
         看起来像"两个东西同时被选中"，而 `Delete` 会先删标注）。 */
      selectLink(null);
      const board = boot?.board;
      if (!board) return;
      try {
        const aid = await boardAnnApi.add(board, z, kind, payload, x, y, w, h);
        /* 发号这段时间里这层可能已经被橡皮擦 / Delete 删掉了：那就在库里也删掉，
           否则下次开板会冒出一层"幽灵标注" */
        if (!annLayersRef.current.some((l) => l.aid === temp)) {
          void boardAnnApi.del(board, aid).catch(() => {});
          return;
        }
        annLayersRef.current = annLayersRef.current.map((l) =>
          l.aid === temp ? { ...l, aid } : l
        );
        setAnnLayers(annLayersRef.current);
        if (annSelRef.current === temp) {
          annSelRef.current = aid;
          setAnnSel(aid);
        }
      } catch (e) {
        setHint({ text: String(e), bad: true });
      }
    },
    [boot?.board, selectLink]
  );

  const annRemove = useCallback(
    (aid: number) => {
      const board = boot?.board;
      annStepBegin();
      annLayersRef.current = annLayersRef.current.filter((l) => l.aid !== aid);
      setAnnLayers(annLayersRef.current);
      if (annSelRef.current === aid) {
        annSelRef.current = null;
        setAnnSel(null);
      }
      void annStepEnd(board ? boardAnnApi.del(board, aid) : undefined);
    },
    [annStepBegin, annStepEnd, boot?.board]
  );

  /** 层级：`dir = +1` 上移一层（画得更晚）/ `-1` 下移一层。
   *  整摞重排 z（1..n），只有真的变了的层才写库。 */
  const annMoveZ = useCallback(
    (aid: number, dir: number) => {
      const sorted = [...annLayersRef.current].sort((a, b) => a.z - b.z || a.aid - b.aid);
      const i = sorted.findIndex((l) => l.aid === aid);
      const j = i + dir;
      if (i < 0 || j < 0 || j >= sorted.length) return;
      annStepBegin();
      const swap = sorted[i];
      sorted[i] = sorted[j];
      sorted[j] = swap;
      const board = boot?.board;
      const ps: Promise<unknown>[] = [];
      const next = sorted.map((l, idx) => {
        const z = idx + 1;
        if (z === l.z) return l;
        if (board) ps.push(boardAnnApi.update(board, l.aid, l.x, l.y, z));
        return { ...l, z };
      });
      annLayersRef.current = next;
      setAnnLayers(next);
      void annStepEnd(Promise.all(ps));
    },
    [annStepBegin, annStepEnd, boot?.board]
  );

  /** 拖拽中的预览：直接画到一块临时 canvas 上（每帧只改 DOM，不走 React）。
   *  马赛克本身是 DOM 层，预览只能画个虚线框说明范围。 */
  const annPaintLive = useCallback((op: AnnOp | null) => {
    const cv = annLiveRef.current;
    if (!cv) return;
    if (!op) {
      cv.style.display = "none";
      cv.getContext("2d")?.clearRect(0, 0, cv.width, cv.height);
      return;
    }
    const b = annBox(op);
    const w = Math.max(1, b.w);
    const h = Math.max(1, b.h);
    const s = annScale(w, h);
    cv.style.display = "block";
    cv.style.left = `${b.x}px`;
    cv.style.top = `${b.y}px`;
    cv.style.width = `${w}px`;
    cv.style.height = `${h}px`;
    const bw = Math.max(1, Math.round(w * s));
    const bh = Math.max(1, Math.round(h * s));
    if (cv.width !== bw) cv.width = bw;
    if (cv.height !== bh) cv.height = bh;
    const ctx = cv.getContext("2d");
    if (!ctx) return;
    ctx.setTransform(1, 0, 0, 1, 0, 0);
    ctx.clearRect(0, 0, cv.width, cv.height);
    ctx.scale(s, s);
    ctx.translate(-b.x, -b.y);
    if (op.t === "mosaic") {
      ctx.fillStyle = "rgba(167,139,250,0.14)";
      ctx.fillRect(b.x, b.y, w, h);
      const lw = (1.5 * (window.devicePixelRatio || 1)) / s;
      ctx.strokeStyle = "rgba(167,139,250,0.9)";
      ctx.lineWidth = lw;
      ctx.setLineDash([6 * lw, 4 * lw]);
      ctx.strokeRect(b.x, b.y, w, h);
      ctx.setLineDash([]);
    } else {
      annDraw(ctx, op);
    }
  }, []);

  /** 画布点 → 最上面那一层（局部坐标做精确命中：细长的箭头不会在空处被"擦掉"） */
  const annPick = (p: AnnPt): AnnLayer | null => {
    const arr = [...annLayersRef.current].sort((a, b) => b.z - a.z || b.aid - a.aid);
    for (const l of arr) if (annHit(l.op, p.x - l.x, p.y - l.y)) return l;
    return null;
  };

  /** 起一笔。监听挂在自己身上（而不是并进画布那个大 effect）：
   *  标注手势和拖图/框选/平移是互斥的，混在一起只会让 `settle` 越来越难读。 */
  const annBegin = useCallback(
    (e: React.MouseEvent) => {
      const p = annPoint(e);
      const tool = annTool;
      /** 文字 / 序号用字号，其余用线宽 */
      const texty = tool === "text" || tool === "badge";
      if (tool === "text") {
        annTextLock.current = false;
        setAnnTextAt(p);
        return;
      }
      const op = annNewOp(tool, p, {
        color: annColor,
        w: texty ? annFont : annWeight,
        fill: annFill,
        n: annNextRef.current,
      });
      if (!op) return;
      /* 单击类（序号）：按下就落，没有拖拽阶段 */
      if (op.t === "badge") {
        annStepBegin();
        annNextRef.current += 1;
        void annStepEnd(annCommit(op));
        return;
      }
      let cur: AnnOp = op;
      let moved = false;
      const down = { x: e.clientX, y: e.clientY };
      annPaintLive(cur);
      const onMove = (ev: MouseEvent) => {
        if (!moved && Math.abs(ev.clientX - down.x) + Math.abs(ev.clientY - down.y) > 3) {
          moved = true;
        }
        const q = annPoint(ev);
        /* 从 `cur` 复制一份再收窄：闭包里改的可变变量，TS 不会保留类型收窄 */
        const c = cur;
        if (c.t === "pen" || c.t === "marker") {
          /* 采样抽稀：同一两个像素内连发的点对观感没贡献，只是白占内存 */
          const last = c.pts[c.pts.length - 1];
          if (Math.hypot(q.x - last.x, q.y - last.y) * vp.current.k < 1.2) return;
          cur = { ...c, pts: [...c.pts, q] };
        } else if (
          c.t === "rect" ||
          c.t === "ellipse" ||
          c.t === "line" ||
          c.t === "arrow" ||
          c.t === "mosaic"
        ) {
          cur = { ...c, b: q };
        }
        annPaintLive(cur);
      };
      const onUp = () => {
        window.removeEventListener("mousemove", onMove);
        window.removeEventListener("mouseup", onUp);
        window.removeEventListener("blur", onBlur);
        annPaintLive(null);
        /* 手抖点一下（没拖出框）不落层：否则画布上凭空多一层看不见的空标注 */
        if (annTooSmall(cur)) return;
        annStepBegin();
        void annStepEnd(annCommit(cur));
      };
      /* 窗口失焦（Alt+Tab / 被系统抢走鼠标）：这一笔**丢掉**而不是硬提交 ——
         用户没松手就离开，多半是不想要了；预览也不能留在画布上 */
      const onBlur = () => {
        window.removeEventListener("mousemove", onMove);
        window.removeEventListener("mouseup", onUp);
        window.removeEventListener("blur", onBlur);
        annPaintLive(null);
      };
      window.addEventListener("mousemove", onMove);
      window.addEventListener("mouseup", onUp);
      window.addEventListener("blur", onBlur);
    },
    [annTool, annColor, annWeight, annFont, annFill, annPoint, annPaintLive, annStepBegin, annStepEnd, annCommit]
  );

  /** 文字工具：回车/失焦落一层。空文本直接丢掉 */
  const annCommitText = useCallback(
    (p: AnnPt, raw: string) => {
      if (annTextLock.current) return;
      annTextLock.current = true;
      setAnnTextAt(null);
      const s = raw.replace(/\s+$/, "");
      if (!s.trim()) return;
      const op = annNewOp("text", p, { color: annColor, w: annFont, fill: false });
      if (!op || op.t !== "text") return;
      annStepBegin();
      void annStepEnd(annCommit({ ...op, s }));
    },
    [annColor, annFont, annStepBegin, annStepEnd, annCommit]
  );

  /** 选择工具：按住一层拖位置。拖动期只改那一层的 style，松手才写 state + 落库 */
  const annBeginMove = useCallback(
    (e: React.MouseEvent, layer: AnnLayer) => {
      const s = annPoint(e);
      const el =
        e.target instanceof Element ? e.target.closest<HTMLElement>("[data-ann]") : null;
      let dx = 0;
      let dy = 0;
      let moved = false;
      const onMove = (ev: MouseEvent) => {
        const q = annPoint(ev);
        dx = q.x - s.x;
        dy = q.y - s.y;
        if (!moved && Math.hypot(dx, dy) * vp.current.k < 2) return;
        moved = true;
        if (el) {
          el.style.left = `${layer.x + dx}px`;
          el.style.top = `${layer.y + dy}px`;
        }
      };
      const onUp = () => {
        window.removeEventListener("mousemove", onMove);
        window.removeEventListener("mouseup", onUp);
        window.removeEventListener("blur", onUp);
        if (!moved) return;
        annStepBegin();
        const nx = Math.round(layer.x + dx);
        const ny = Math.round(layer.y + dy);
        const next = annLayersRef.current.map((l) =>
          l.aid === layer.aid ? { ...l, x: nx, y: ny } : l
        );
        annLayersRef.current = next;
        setAnnLayers(next);
        const board = boot?.board;
        void annStepEnd(board ? boardAnnApi.update(board, layer.aid, nx, ny, layer.z) : undefined);
      };
      window.addEventListener("mousemove", onMove);
      window.addEventListener("mouseup", onUp);
      /* 失焦也当作松手：位置已经改到 DOM 上了，不落库就会"看着在 A、库里还是 B" */
      window.addEventListener("blur", onUp);
    },
    [annPoint, annStepBegin, annStepEnd, boot?.board]
  );

  /** 图层行点一下：选中 + 视口居中（和图片/便签走同一种"点一行就跳过去"的手感） */
  const focusBox = useCallback(
    (b: Box) => {
      const root = rootRef.current;
      if (!root) return;
      const pad = layersOpen ? LAYERS_W : 0;
      const W = (root.clientWidth || 1200) - pad;
      const H = root.clientHeight || 800;
      const v = vp.current;
      const need = Math.min(1, (W * 0.86) / Math.max(1, b.w), (H * 0.86) / Math.max(1, b.h));
      const k = need < v.k ? Math.max(0.04, need) : v.k;
      v.k = k;
      v.x = pad + W / 2 - (b.x + b.w / 2) * k;
      v.y = H / 2 - (b.y + b.h / 2) * k;
      applyVp();
      setZoom(k);
      recompute();
    },
    [applyVp, recompute, layersOpen]
  );

  useEffect(() => {
    document.body.classList.add("board-body");
    document.documentElement.classList.add("board-body");
    /* 主题：灵感板是独立 webview，不自动继承主窗 data-theme（同 Peek 的做法：
       开窗时由 Rust 把当前主题塞进 boot，这里设到根上，tokens / 板面 CSS 跟着走） */
    document.documentElement.dataset.theme = boot?.theme === "light" ? "light" : "dark";
    /* 外阴影色同样要靠后端同步（板窗的 localStorage 不保证同分区） */
    const offShadow = source.initShadowColor();
    return () => {
      offShadow();
      document.body.classList.remove("board-body");
      document.documentElement.classList.remove("board-body");
    };
  }, []);

  /* 第一次摆：**先读上次的摆位**，没记过的才用瀑布流；然后 fit 一次。
     **之后再增删条目都不许 fit** —— 粘一张图就把整块画布重缩一遍，等于把用户手摆的位置全打乱。 */
  const fitted = useRef(false);
  /** 摆位读回来没有：没读回来之前不 fit，否则会先按瀑布流 fit 一次、再跳一下 */
  const layoutReady = useRef(false);
  useEffect(() => {
    const board = boot?.board;
    if (!board) {
      layoutReady.current = true;
      return;
    }
    let alive = true;
    void Promise.all([
      source.boardLayout(board).catch(
        () => [] as [number, number, number, number, number, number, number][],
      ),
      source.boardNotes(board).catch(() => [] as BoardNote[]),
      /* 标注读不回来（老注册库没有这张表 / JSON 坏了）就当这块板没有标注：
         一层坏数据不该让整块板打不开 */
      boardAnnApi.list(board).catch(() => [] as BoardAnnRow[]),
      /* 关联线同理：读不回来就是"这块板没有线"，不该连板都打不开 */
      source.boardLinks(board).catch(() => [] as BoardLink[]),
    ]).then(([rows, ns, anns, lns]) => {
      if (!alive) return;
      const groups = new Map<number, number>();
      /* AM-0014：第 7 位是 `rot`（绕盒子中心的旋转角，度；老库补出来的 0 = 不旋转）。
         读回来的角度**原样放进 `rotRef`**（不写 0 条目：`rotRef` 里没有 = 0）；
         下面那次 `setItems([...old])` 会触发一次重渲染，渲染里按 `rot` 才写 `transform`。 */
      for (const [g, x, y, w, h, grp, rot] of rows) {
        pos.current.set(g, { x, y, w, h });
        if (rot) rotRef.current.set(g, rot);
        /* 读回来的就是"库里当前的值"：记进 `rotSaved`，没转过的图之后拖一下也不必白写 rot */
        rotSaved.current.set(g, rot);
        if (grp) groups.set(g, grp);
      }
      /* 便签的坐标进同一个 `pos`，key 用 `-nid`：图片 id 是正数，两边永不相撞 */
      const list: BoardNote[] = ns.map((n) => ({
        ...n,
        font: n.font ?? "",
        fs: n.fs ?? 0,
        color: n.color ?? "",
        bold: !!n.bold,
        /* 老库/老数据没有 vert（迁移后是 0）：读成横排，不会突然变竖排 */
        vert: !!n.vert,
        grp: n.grp ?? 0,
        /* AM-0020：老库（补列后）读出来是 0 → 不写 `transform`，与升级前一致 */
        rot: n.rot ?? 0,
      }));
      for (const n of list) {
        pos.current.set(-n.nid, { x: n.x, y: n.y, w: n.w, h: n.h });
        /* 便签的角度与图片走**同一张表**（`rotRef` 是有符号 key：图片 = gid 正、便签 = -nid 负），
           所以旋转区判定 / 渲染 / 落库差量共用一套代码。 */
        if (n.rot) rotRef.current.set(-n.nid, n.rot);
        rotSaved.current.set(-n.nid, n.rot);
        if (n.grp) groups.set(-n.nid, n.grp);
      }
      /* 标注：坏行（解析不出几何）由 `annDecode` 丢掉，剩下的保持库里的 z 顺序 */
      const layers = anns
        .map((r) => annDecode(r))
        .filter((l): l is AnnLayer => l !== null)
        .sort((a, b) => a.z - b.z || a.aid - b.aid);
      annLayersRef.current = layers;
      setAnnLayers(layers);
      /* 序号接着已有最大号往下发：重开板不该又从 1 开始，否则一圈里两个 1 */
      const maxBadge = layers.reduce((m, l) => (l.op.t === "badge" ? Math.max(m, l.op.n) : m), 0);
      annNextRef.current = maxBadge + 1;
      /* 关联线：库里读回来的原样收下。**不在这里过滤**"两端还在不在板上" ——
         过滤放在渲染处（`liveLinks`），因为图片的可见集随视口变、便签也会增减，
         这里一旦裁掉就再也回不来了。 */
      linksRef.current = lns;
      setLinks(lns);
      setGrpMap(groups);
      notesRef.current = list;
      setNotes(list);
      layoutReady.current = true;
      /* 读完之后重排一次：这一帧 items 已经从 boot 来了，直接把 DOM 位置改对 */
      setItems((old) => [...old]);
    });
    return () => {
      alive = false;
    };
  }, [boot?.board]);

  /** 把一张图的位置/尺寸记回库（松手、缩放单张时调）。
   *  **返回 Promise**（AM-0023）：撤销栈要"落库成功才入栈"，所以调用方得能 await。 */
  const remember = useCallback(
    (id: number): Promise<void> => {
      const board = boot?.board;
      const b = pos.current.get(id);
      if (!board || !b) return Promise.resolve();
      const rot = rotRef.current.get(id) ?? 0;
      const savedRot = rotSaved.current.get(id) ?? 0;
      return source
        .boardPlace(board, [[id, Math.round(b.x), Math.round(b.y), Math.round(b.w), Math.round(b.h)]])
        /* AM-0014：旋转角**接在摆位之后**写（`board_rot_put` 只 UPDATE 已有行 —— 顺序反了，
           第一次上板的那张图会因为"行还没建"被更新掉 0 行，角度就丢了）。
           只在角度真变了的时候发这一次 IPC：拖图/缩放不白写；转回 0° 也能落库。
           `board_place` 的 UPSERT 本来就不碰 `rot`，所以两条命令互不干扰。 */
        .then(() => {
          if (rot === savedRot) return;
          return source.boardRotPut(board, [[id, rot]]).then(() => {
            rotSaved.current.set(id, rot);
          });
        });
    },
    [boot?.board]
  );

  /** 便签的位置/文字/外观记回库。文字与外观都从 `notesRef` 取 —— settle 里那个闭包不跟着 notes 重挂 */
  const noteRemember = useCallback(
    (nid: number): Promise<void> => {
      const board = boot?.board;
      const b = pos.current.get(-nid);
      const n = notesRef.current.find((x) => x.nid === nid);
      if (!board || !b || !n) return Promise.resolve();
      /* AM-0020：`rot` **只在真的变了**的时候才带（`null` = 保留库里原值）。
         判据必须是"两个数比大小"，不能写 `if (rot)` —— 那样"从 45° 转回 0°"永远写不进去
         （AM-0014 在 `board_items.rot` 上踩过一模一样的坑）。
         于是：改字/改外观/拖移/组移动/组缩放/整理 这些**不带角度**的写路径天然不冲 rot，
         只有旋转落手那一次（`rotRef` 已被 onMove 改过）才会带一个值过去。 */
      const rot = rotRef.current.get(-nid) ?? 0;
      const savedRot = rotSaved.current.get(-nid) ?? 0;
      const rotDirty = rot !== savedRot;
      return source
        .boardNotePut(
          board,
          nid,
          Math.round(b.x),
          Math.round(b.y),
          Math.round(b.w),
          Math.round(b.h),
          n.text,
          { font: n.font, fs: n.fs, color: n.color, bold: n.bold, vert: n.vert },
          rotDirty ? rot : null
        )
        .then(() => {
          if (rotDirty) rotSaved.current.set(-nid, rot);
        });
    },
    [boot?.board]
  );

  /** 一批 key（图片正 / 便签负）一次性落库：组拖动、组缩放收尾走这里。
   *  返回一个 Promise：整批（含便签与 `rot`）都写完了才 resolve（AM-0023 入栈要用）。 */
  const rememberMany = useCallback(
    async (keys: number[]): Promise<void> => {
      const board = boot?.board;
      if (!board) return;
      const rows: [number, number, number, number, number][] = [];
      const nids: number[] = [];
      /** AM-0014：这一批里**角度变了**的图（`rot ≠ 已落库的 rot`）单独再写一次 `board_items.rot` */
      const rots: [number, number][] = [];
      for (const k of keys) {
        const b = pos.current.get(k);
        if (!b) continue;
        if (k > 0) {
          rows.push([k, Math.round(b.x), Math.round(b.y), Math.round(b.w), Math.round(b.h)]);
          const rot = rotRef.current.get(k) ?? 0;
          if (rot !== (rotSaved.current.get(k) ?? 0)) rots.push([k, rot]);
        } else {
          nids.push(-k);
        }
      }
      if (rows.length) {
        await source.boardPlace(board, rows);
        /* 同 `remember`：rot 必须排在摆位之后（`board_rot_put` 只 UPDATE 已有行） */
        if (rots.length) {
          await source.boardRotPut(board, rots);
          for (const [k, r] of rots) rotSaved.current.set(k, r);
        }
      }
      await Promise.all(nids.map((nid) => noteRemember(nid)));
    },
    [boot?.board, noteRemember]
  );

  /* ---------------- 文字便签（0.4.14） ---------------- */

  /** 在画布坐标 (cx, cy) 处放一张空便签，并立刻进入编辑。返回 nid（失败 = null）。
   *  **`T` 新建与"拉线落空白"共用这一份** —— 初始宽高 / 字号 / 外观 / 落库全在体内，
   *  所以 A5 那句"和 T 新建的完全一致"是结构上成立的，不是两处各抄一遍凑出来的。 */
  const addNoteAt = useCallback(
    async (cx: number, cy: number): Promise<number | null> => {
      const board = boot?.board;
      if (!board) return null;
      const x = Math.round(cx - NOTE_W / 2);
      const y = Math.round(cy - NOTE_H / 2);
      const look = { font: "", fs: NOTE_FS, color: "", bold: false, vert: false };
      try {
        const nid = await source.boardNotePut(board, null, x, y, NOTE_W, NOTE_H, "", look);
        pos.current.set(-nid, { x, y, w: NOTE_W, h: NOTE_H });
        notesRef.current = [
          ...notesRef.current,
          { nid, x, y, w: NOTE_W, h: NOTE_H, text: "", ...look, grp: 0, rot: 0 },
        ];
        setNotes(notesRef.current);
        setEditId(nid);
        /* 新建的便签直接选中：底部那条字体工具条立刻可用，不用再点一下。
           选中节点 → 同样退掉线的选中（否则 T 新建之后线与新框会同时显示选中态）。 */
        selectLink(null);
        setSel(new Set([-nid]));
        /* AM-0023：新建便签入栈（`noteAdd`；新建这一下还没有线）。
           undo = 把这张删掉；redo = 重建（新 nid 会回写进条目，见 `applyChange`）。 */
        const fresh = notesRef.current.find((n) => n.nid === nid);
        if (fresh) pushStep({ changes: [{ k: "noteAdd", nid, note: noteSnapOf(fresh, 0), links: [] }] });
        return nid;
      } catch (e) {
        setHint({ text: String(e), bad: true });
        return null;
      }
    },
    [boot?.board, selectLink, pushStep]
  );

  /** 结束编辑：有字就存，**一个字都没有就删**（空便签留在板上没有意义） */
  const commitNote = useCallback(
    (nid: number, raw: string) => {
      setEditId((cur) => (cur === nid ? null : cur));
      const board = boot?.board;
      const b = pos.current.get(-nid) ?? { x: 0, y: 0, w: NOTE_W, h: NOTE_H };
      const text = raw.replace(/\s+$/, "");
      if (!text.trim()) {
        notesRef.current = notesRef.current.filter((n) => n.nid !== nid);
        setNotes(notesRef.current);
        pos.current.delete(-nid);
        /* AM-0020：角度账也要一起清 —— `nid` 由 `MAX(nid)+1` 发号，删掉最后一张再新建
           会**复用同一个 nid**，留着旧条目就等于让新便签继承上一张的角度（库里是 0、
           画布上却是转的）。 */
        rotRef.current.delete(-nid);
        rotSaved.current.delete(-nid);
        setSel((old) => {
          if (!old.has(-nid)) return old;
          const n = new Set(old);
          n.delete(-nid);
          return n;
        });
        if (board) void source.boardNoteDel(board, nid).catch(() => {});
        /* 后端在同一事务里级联删了行，前端把线也摘掉（否则 state 里留一堆悬空线） */
        dropLinksOf(-nid);
        /* AM-0023：这张便签根本没落成（新建时那一步 `noteAdd` 还没人按过撤销），
           把栈顶那条 `noteAdd` 一起摘掉 —— 否则撤销会"重建一张空便签"。 */
        const top = undoStack.current[undoStack.current.length - 1];
        if (top && top.changes.length === 1) {
          const c0 = top.changes[0];
          if (c0.k === "noteAdd" && c0.nid === nid) {
            undoStack.current.pop();
            setUndoVer((v) => v + 1);
          }
        }
        return;
      }
      const cur = notesRef.current.find((n) => n.nid === nid);
      /* AM-0023：改字也是一步（before/after 各一份整条便签快照） */
      const rotNow = rotRef.current.get(-nid) ?? 0;
      const before = cur ? noteSnapOf(cur, rotNow) : null;
      const after = before ? { ...before, text } : null;
      notesRef.current = notesRef.current.map((n) => (n.nid === nid ? { ...n, text } : n));
      setNotes(notesRef.current);
      if (board) {
        const pPut = source.boardNotePut(
          board,
          nid,
          Math.round(b.x),
          Math.round(b.y),
          Math.round(b.w),
          Math.round(b.h),
          text,
          cur
            ? { font: cur.font, fs: cur.fs, color: cur.color, bold: cur.bold, vert: cur.vert }
            : { font: "", fs: NOTE_FS_DEF, color: "", bold: false, vert: false }
        );
        if (before && after && !sameSnap(before, after)) {
          /* AM-0023（DEF-22-1）：**这张便签的第一次文字提交**并进栈顶那条 `noteAdd` ——
             否则「T 新建 → 打字」要按两次 Ctrl+Z（第一次只把字清掉、第二次才删行），
             和 AC-3「T 新建便签 → Ctrl+Z 消失」不符。
             只在"栈顶就是它、且还没并过（`!seeded`）"时并：之后的每次改字仍各记 1 步（AC-4）。
             改快照要等**落库成功**（`pPut` 的 then），并且那一刻这一步得还在栈顶
             （期间用户可能已经撤销过，那就不能再改它）。 */
          const top = undoStack.current[undoStack.current.length - 1];
          const c0 = top && top.changes.length === 1 ? top.changes[0] : null;
          if (c0 && c0.k === "noteAdd" && c0.nid === nid && !c0.seeded) {
            const seeded: NoteSnap = { ...after };
            void pPut
              .then(() => {
                if (undoStack.current[undoStack.current.length - 1] === top) {
                  c0.note = seeded;
                  c0.seeded = true;
                }
              })
              .catch((e: unknown) => setHint({ text: String(e), bad: true }));
          } else {
            void recordAfter(pPut, [{ k: "note", nid, before, after }]);
          }
        } else {
          void pPut.catch(() => {});
        }
      }
    },
    [boot?.board, dropLinksOf, recordAfter]
  );

  const delNote = useCallback(
    (nid: number, record = true, sink?: BChange[]): Promise<unknown> => {
      /* **先取快照再动 state**：撤销要恢复的是"删之前那一份"，
         晚一行读到的就是已经删掉之后的数组了。 */
      const victim = notesRef.current.find((n) => n.nid === nid);
      const attached = linksRef.current.filter((L) => L.aKey === -nid || L.bKey === -nid);
      /* AM-0020：快照里的角度取**画布上现在这个**（`notesRef` 里的 `rot` 是开板那一刻的值，
         旋转拖动只改 `rotRef`）—— 否则"转 30° → 删 → 撤销"会还原成没转的。 */
      const change: BChange | null = victim
        ? {
            k: "noteDel",
            nid,
            note: noteSnapOf(victim, rotRef.current.get(-nid) ?? victim.rot),
            links: attached.map((L) => ({ ...L })),
          }
        : null;
      notesRef.current = notesRef.current.filter((n) => n.nid !== nid);
      setNotes(notesRef.current);
      pos.current.delete(-nid);
      /* AM-0020：角度账一起清（nid 会按 MAX+1 复用，留着旧条目新便签就会继承旧角度） */
      rotRef.current.delete(-nid);
      rotSaved.current.delete(-nid);
      setEditId((cur) => (cur === nid ? null : cur));
      const board = boot?.board;
      const p: Promise<unknown> = board ? source.boardNoteDel(board, nid) : Promise.resolve();
      dropLinksOf(-nid);
      if (change) {
        if (sink) sink.push(change);
        else if (record) void recordAfter(p, [change]);
      }
      if (!sink && !(record && change)) void p.catch(() => {});
      return p;
    },
    [boot?.board, dropLinksOf, recordAfter]
  );

  /** 把图片**从这块板移除**（**绝不删文件**）。
   *
   *  "这块板"的成员关系有三种存法，但语义只有一条：**只摘成员关系**。素材还在库里、
   *  还在别的板上，随时能再拖回来 —— 这正是产品对外的承诺（库只记索引、不搬不删原文件）。
   *    · 标签板 = 摘标签（`untagAssets`）；
   *    · 分组板 = 删分组关联行（`collRemove`）；
   *    · 快照板 = 删快照条目（`snapshotRemoveAssets`，条目身份是内容哈希，
   *      前端手里只有 gid，换算放后端 —— 否则板窗为了删一张图要先 resolve 整份快照）。
   *
   *  **不能只认标签板**（0.6.9 的 bug）：用户不会区分板是从哪开出来的，从快照 / 分组
   *  开出来的板上按 Delete 只飘一句两秒半的提示，用户的原话就是"图片不能用快捷键删除"。
   *
   *  线必须**连库一起删**：图片并没有被删（只摘了成员关系），后端不会级联，
   *  留着就是"重开这块板时两端都不在板上"的悬空行。 */
  const removeImages = useCallback(
    (ids: number[], sink?: BChange[]): Promise<unknown> => {
      const board = boot?.board;
      const tag = boot?.tag;
      const coll = boot?.coll;
      const snap = boot?.snapshot;
      const shelf = boot?.shelf;
      /* 0.8：三种板的成员关系现在都落在 `shelf_items`，统一走 `shelfItemsRemove`。
         新写入的板带 `shelf`（`shelf:<id>`）；旧的 `tag:/coll:/snap:` 板按已知 id 兜底。 */
      const shelfId = shelf?.id ?? coll?.id ?? snap?.id;
      const want = new Set(ids);
      const tiles = items.filter((it) => want.has(it.id));
      /* 一张都对不上就直接走：这是"连按两下 Delete"的第二下，不该再提示。
         （`tiles` 为空却有选区 = 选区里全是已经不在板上的 id） */
      if (!tiles.length) return Promise.resolve();
      /* 板型不明（既没有标签也没有快照 / 分组）——正常构造不出来，但真发生了要说话，
         静默 return 是最难查的失效：用户只知道"按了没反应"。 */
      if (!board || (!tag && !coll && !snap && !shelf)) {
        setHint({ text: t("board.del_need_tag"), bad: true });
        return Promise.resolve();
      }
      const boxes = tiles.map((it) => ({
        id: it.id,
        box: { ...(pos.current.get(it.id) ?? boxById.get(it.id) ?? { x: 0, y: 0, w: CW, h: CW }) },
      }));
      const dead = linksRef.current.filter((L) => want.has(L.aKey) || want.has(L.bKey));
      /* 一整批只压**一条**撤销记录：删 8 张图应该一次 Ctrl+Z 全回来，
         而不是按 8 次、每次都看到一个"回来了一半"的中间态。 */
      const change: BChange = {
        k: "imgOut",
        shelf: shelfId ?? 0,
        tiles: tiles.map((it) => ({ ...it })),
        boxes,
        links: dead.map((L) => ({ ...L })),
      };
      setItems((cur) => cur.filter((it) => !want.has(it.id)));
      for (const id of ids) pos.current.delete(id);
      /* 选区里也得摘掉：否则删完按 Delete 会去删一批已经不在 items 里的 id（空转），
         更糟的是 `deleteSelected` 会以为还有东西被选中。 */
      if (selRef.current.size) {
        const next = new Set(selRef.current);
        for (const id of ids) next.delete(id);
        selRef.current = next;
        setSel(next);
      }
      for (const L of dead) delLink(L.lid, false);
      /* 撤销/重做要靠 `shelf` 的 id 把成员加回来（纯 `tag:` 的老板拿不到 id，
         入栈了也撤不动 —— 那种板就不记，别让用户按了 Ctrl+Z 毫无反应）。 */
      const p: Promise<unknown> = shelfId != null ? source.shelfItemsRemove(shelfId, ids) : Promise.resolve();
      if (sink) sink.push(change);
      else if (shelfId != null) void recordAfter(p, [change]);
      else void p.catch(() => {});
      return p;
    },
    [items, boxById, boot?.board, boot?.tag, boot?.coll, boot?.snapshot, recordAfter, delLink]
  );

  /** `Delete` 的总入口：选中里有什么删什么。
   *  图片走"移出板"、文字框走真删（后端级联删线）、线在键盘处理里先行一步。
   *  顺序上先删图再删文字框，撤销的反向顺序才是"先回文字框、再回图片" —— 和删除顺序相反。 */
  const deleteSelected = useCallback(() => {
    const keys = [...selRef.current];
    if (!keys.length) return;
    const imgIds = keys.filter((k) => k > 0);
    const nids = keys.filter((k) => k < 0).map((k) => -k);
    /* AM-0023：一次 Delete 删掉的图 + 文字框记成**一步**（undo 一次全回来，不会只回来一半） */
    const sink: BChange[] = [];
    const waits: Promise<unknown>[] = [];
    if (imgIds.length) waits.push(removeImages(imgIds, sink));
    for (const nid of nids) waits.push(delNote(nid, false, sink));
    selRef.current = new Set();
    setSel(selRef.current);
    setActive(null);
    void recordAfter(Promise.all(waits), sink);
  }, [removeImages, delNote, recordAfter]);

  /* AM-0023：原来这里的 `undoLast`（只撤删除：线 / 图片 / 便签）已并进统一栈，
     三个分支分别落到 `applyChange` 的 `link` / `imgOut` / `noteDel` 分支里。
     撤销 / 重做入口是 `undoStep` / `redoStep`（见下文「板统一撤销 / 重做」一节）。 */

  /* ---------------- 选中 / 打组（0.4.17） ---------------- */

  /** 把 key 扩展成「它所在组的全部成员」。没打组就它自己 */
  const withGroup = useCallback(
    (keys: Iterable<number>) => {
      const out = new Set<number>();
      const want = new Set<number>();
      for (const k of keys) {
        out.add(k);
        const g = grpMap.get(k) ?? 0;
        if (g) want.add(g);
      }
      if (want.size) for (const [k, g] of grpMap) if (want.has(g)) out.add(k);
      return out;
    },
    [grpMap]
  );

  /** 打组：选区里至少两个成员。组号由后端发（MAX+1），前端只记下来 */
  const doGroup = useCallback(async () => {
    const board = boot?.board;
    const keys = [...selRef.current];
    if (!board) return;
    if (keys.length < 2) {
      setHint({ text: t("board.group_need_two"), bad: true });
      return;
    }
    try {
      const g = await source.boardGroup(board, keys, -1);
      /* AM-0023：打组也是一步（`grp`：`[key, 组号]`，`0` = 未分组）。
         撤销时按组号把成员**重新打回**去 —— `boardGroup(keys, g)` 就是后端认的"塞进这组"。 */
      const before: [number, number][] = keys.map((k) => [k, grpMap.get(k) ?? 0]);
      const after: [number, number][] = keys.map((k) => [k, g]);
      setGrpMap((old) => {
        const n = new Map(old);
        for (const k of keys) n.set(k, g);
        return n;
      });
      if (before.some(([k, gg]) => gg !== g)) pushStep({ changes: [{ k: "grp", before, after }] });
      setHint({ text: t("board.group_done", { n: keys.length }), bad: false });
    } catch (e) {
      setHint({ text: String(e), bad: true });
    }
  }, [boot?.board, grpMap, pushStep]);

  /** 解组：选区碰到的每个组，**整组**都拆开（不是只把点中的那一个吐出来） */
  const doUngroup = useCallback(async () => {
    const board = boot?.board;
    if (!board) return;
    const gs = new Set<number>();
    for (const k of selRef.current) {
      const g = grpMap.get(k) ?? 0;
      if (g) gs.add(g);
    }
    if (!gs.size) {
      setHint({ text: t("board.group_none"), bad: true });
      return;
    }
    try {
      let n = 0;
      /* AM-0023：一次解组（可能碰到好几个组）= 一步 */
      const before: [number, number][] = [];
      const after: [number, number][] = [];
      for (const g of gs) {
        const members: number[] = [];
        for (const [k, gg] of grpMap) if (gg === g) members.push(k);
        await source.boardGroup(board, members, 0);
        n += members.length;
        for (const k of members) {
          before.push([k, g]);
          after.push([k, 0]);
        }
        setGrpMap((old) => {
          const m = new Map(old);
          for (const k of members) m.delete(k);
          return m;
        });
      }
      if (before.length) pushStep({ changes: [{ k: "grp", before, after }] });
      setHint({ text: t("board.ungroup_done", { groups: gs.size, n }), bad: false });
    } catch (e) {
      setHint({ text: String(e), bad: true });
    }
  }, [boot?.board, grpMap, pushStep]);

  /** 改便签外观：立刻作用到 DOM + state + 落库（工具条每次点击走一遍） */
  const setNoteLook = useCallback(
    (nid: number, patch: Partial<Pick<BoardNote, "font" | "fs" | "color" | "bold" | "vert">>) => {
      const old = notesRef.current.find((x) => x.nid === nid);
      if (!old) return;
      const rotNow = rotRef.current.get(-nid) ?? 0;
      const before = noteSnapOf(old, rotNow);
      notesRef.current = notesRef.current.map((n) => (n.nid === nid ? { ...n, ...patch } : n));
      setNotes(notesRef.current);
      const n = notesRef.current.find((x) => x.nid === nid);
      const el = canvasRef.current?.querySelector<HTMLElement>(`[data-note="${nid}"]`);
      if (n && el) {
        el.style.fontSize = `${n.fs > 0 ? n.fs : NOTE_FS_DEF}px`;
        el.style.fontFamily = fontCss(n.font);
        el.style.color = n.color;
        el.style.fontWeight = n.bold ? "700" : "400";
      }
      const after = n ? noteSnapOf(n, rotNow) : null;
      const p = noteRemember(nid);
      /* AM-0023：改字体/字号/颜色/加粗/竖排各记一步（撤销把整份外观写回 `before`） */
      if (after && !sameSnap(before, after)) void recordAfter(p, [{ k: "note", nid, before, after }]);
      else void p.catch(() => {});
    },
    [noteRemember, recordAfter]
  );

  /* ---------------- 一键整理 ---------------- */

  /** 按**当前视觉顺序**重排成瀑布流并落库。便签不参与 —— 它们通常是贴在某张图旁边的标注 */
  const tidy = useCallback(() => {
    if (!items.length && !notes.length) return;
    const box = (id: number): Box => pos.current.get(id) ?? boxById.get(id) ?? { x: 0, y: 0, w: CW, h: CW };
    /* AM-0023：整理前的每一格位置（撤销要把它们一格一格放回去） */
    const beforeBoxes = new Map<number, Box>();
    for (const it of items) beforeBoxes.set(it.id, { ...box(it.id) });
    for (const n of notes) beforeBoxes.set(-n.nid, { x: n.x, y: n.y, w: n.w, h: n.h });

    /* **图片和文字框一起排**（owner 2026-12-05："整理的时候要注意连线"）。
       以前只排图片，文字框留在原地 —— 整理完图全跑到左边几列、文字框还在板子另一头，
       连到它的线被拉成横跨全板的长线，看起来就像"整理把线弄断了"。
       文字框的尺寸**保持原样**（只挪位置）：它是"框就是文字尺寸"，改宽度会重排里面的字。 */
    type Unit =
      | { kind: "img"; id: number; w: number; h: number; x: number; y: number }
      | { kind: "note"; nid: number; w: number; h: number; x: number; y: number };
    const units: Unit[] = [];
    for (const it of items) {
      const b = box(it.id);
      const ratio = it.w > 0 && it.h > 0 ? it.w / it.h : 4 / 3;
      const h = Math.max(60, Math.min(CW * 4, Math.round(CW / ratio)));
      units.push({ kind: "img", id: it.id, w: CW, h, x: b.x, y: b.y });
    }
    for (const n of notes) {
      units.push({ kind: "note", nid: n.nid, w: n.w, h: n.h, x: n.x, y: n.y });
    }
    /* 先按行（80 画布单位一带），行内再按 x —— 近似"从上到下、从左到右"的阅读序。
       混排时图片和文字框用同一个 compare：它们本来就长在同一块画布上，
       各自单独排序会让"并排的图 + 旁边的注记"被打散到不同列。 */
    units.sort((a, b) => {
      const ra = Math.round(a.y / 80);
      const rb = Math.round(b.y / 80);
      return ra - rb || a.x - b.x;
    });
    /* AM-0014：**整理要考虑关联线** —— 把上面按阅读序排好的 units 再按"连通块连续"重排
       （算法与理由见 `tidyOrder`）。有关联的节点在最终顺序里相邻 → 瀑布流落位也相邻，
       线不会被无关素材插到中间拉成长线；**没有连线时它是恒等变换**（老整理行为逐项不变）。 */
    const unitKey = (u: Unit): number => (u.kind === "img" ? u.id : -u.nid);
    const unitByKey = new Map<number, Unit>();
    for (const u of units) unitByKey.set(unitKey(u), u);
    const linked: Unit[] = [];
    for (const k of tidyOrder(units.map(unitKey), linksRef.current)) {
      const u = unitByKey.get(k);
      if (u) linked.push(u);
    }
    /* 防御：`tidyOrder` 输出必是入参的一个排列。真漏了（不该发生）按原阅读序补到末尾 ——
       整理绝不能丢节点。 */
    if (linked.length !== units.length) {
      const have = new Set(linked.map(unitKey));
      for (const u of units) if (!have.has(unitKey(u))) linked.push(u);
    }
    const ordered = linked;
    const { boxes: bx, width, height } = layout(ordered.map((u) => ({ w: u.w, h: u.h })));

    const rows: [number, number, number, number, number][] = [];
    const noteNext = notes.map((n) => ({ ...n }));
    const imgOrder: BoardItem[] = [];
    ordered.forEach((u, i) => {
      const b = { ...bx[i] };
      if (u.kind === "img") {
        const it = items.find((x) => x.id === u.id);
        if (!it) return;
        pos.current.set(u.id, b);
        imgOrder.push(it);
        rows.push([u.id, Math.round(b.x), Math.round(b.y), Math.round(b.w), Math.round(b.h)]);
      } else {
        const n = noteNext.find((x) => x.nid === u.nid);
        if (!n) return;
        n.x = Math.round(b.x);
        n.y = Math.round(b.y);
        /* `pos` 里可能也有一份 `-nid` 的盒子（新建文字框时写过）。不同步的话
           `boxOf` 会先命中 `pos` 那个旧值，线的一端停在老位置 —— 只有文字框"没动"，
           看起来像线的锚点漂了。 */
        pos.current.set(-n.nid, { x: n.x, y: n.y, w: n.w, h: n.h });
      }
    });
    // 顺序写回 state：再点一次「整理」时起点就是这次的阅读序
    setItems(imgOrder);
    if (noteNext.length) {
      notesRef.current = noteNext;
      setNotes(noteNext);
    }
    const board = boot?.board;
    const ps: Promise<unknown>[] = [];
    if (board) {
      if (rows.length) ps.push(source.boardPlace(board, rows));
      /* 文字框逐个改位置（`boardNotePut` 是单条接口）。位置没变的跳过，少写几次库。 */
      for (const n of noteNext) {
        const before = notes.find((x) => x.nid === n.nid);
        if (before && before.x === n.x && before.y === n.y) continue;
        ps.push(
          source.boardNotePut(board, n.nid, n.x, n.y, n.w, n.h, n.text, {
            font: n.font,
            fs: n.fs,
            color: n.color,
            bold: n.bold,
            vert: n.vert,
          })
        );
      }
    }
    fitTo(width, height);
    setHint({ text: t("board.tidy_done", { n: ordered.length }), bad: false });
    /* AM-0023：整理也是一步（undo 把图片 + 文字框一起放回原位；redo 再排一次） */
    const tItems: { key: number; before: Box; after: Box }[] = [];
    for (const [k, b0] of beforeBoxes) {
      const b1 = pos.current.get(k);
      if (!b1) continue;
      const rb0 = roundBox(b0);
      const rb1 = roundBox(b1);
      if (!sameBox(rb0, rb1)) tItems.push({ key: k, before: rb0, after: rb1 });
    }
    void recordAfter(Promise.all(ps), tItems.length ? [{ k: "tidy", items: tItems }] : []);
  }, [items, notes, boxById, boot?.board, fitTo, recordAfter]);

  useEffect(() => {
    items.forEach((it, i) => {
      if (!pos.current.has(it.id)) pos.current.set(it.id, { ...boxes[i] });
    });
    if (!fitted.current && layoutReady.current) {
      fitted.current = true;
      fit();
    } else {
      recompute();
    }
  }, [items, boxes, fit, recompute]);

  useEffect(() => {
    const ro = new ResizeObserver(() => recompute());
    if (rootRef.current) ro.observe(rootRef.current);
    return () => ro.disconnect();
  }, [recompute]);

  useEffect(() => {
    if (!hint) return;
    const t = window.setTimeout(() => setHint(null), 2600);
    return () => window.clearTimeout(t);
  }, [hint]);

  /* 缩略图失败重试（见 `THUMB_RETRY`）：`<img onError>` 走这里。
     次数用 ref 记（`onError` 里读 state 会拿到挂载时那个旧闭包），次数进 `src` 的 `&rt=`
     并给 `<img>` 换 `key` —— 只改 src 不换 key 时 WebView 可能仍用那条失败记录。 */
  const retryThumb = useCallback((id: number) => {
    const n = thumbTries.current.get(id) ?? 0;
    if (n >= THUMB_RETRY) {
      setBroken((old) => (old.has(id) ? old : new Set(old).add(id)));
      return;
    }
    /* 同一张已经排着一次重试就别再排队（onError 可能连发） */
    if (thumbTimers.current.has(id)) return;
    const t = window.setTimeout(() => {
      thumbTimers.current.delete(id);
      thumbTries.current.set(id, n + 1);
      setThumbTry((m) => new Map(m).set(id, n + 1));
    }, THUMB_RETRY_MS * (n + 1));
    thumbTimers.current.set(id, t);
  }, []);

  /* 关窗时把排着的重试都撤掉（不然定时器还会往一个已卸载的组件里 setState） */
  useEffect(
    () => () => {
      for (const t of thumbTimers.current.values()) window.clearTimeout(t);
      thumbTimers.current.clear();
    },
    []
  );

  /* ---------------- 平移 / 拖图 / 缩放单张 ---------------- */

  /**
   * 平移画布的手势。`mask` 是**按下时那个键的 `MouseEvent.buttons` 位**（左键 1、中键 4）：
   * 中键拖也是平移（见文件头的三条手感约定），所以不能一律按"左键还在不在"判断。
   */
  const pan = useRef<{
    sx: number;
    sy: number;
    ox: number;
    oy: number;
    mask: number;
  } | null>(null);
  /** 拖动中的一个成员：起始盒子 + DOM。
   *  `el` 可能是 null —— 组里**视口外**的成员没挂 `<img>`/便签节点，它照样要跟着走，
   *  只是没有 DOM 可改（位置写进 `pos`，滚回视口时自然是对的）。 */
  interface DragMember {
    key: number;
    box: Box;
    el: HTMLElement | null;
    /** 便签的起始字号（缩放时按比例乘） */
    fs: number;
    /** 起手时这一员自己的旋转角（AM-0020：组旋转要按它累加 —— `rotRef` 每帧都变，
     *  所以每帧都以"起手角 + 增量"重算，不做累计，也就不会漂）。 */
    rot0: number;
  }
  /**
   * 框选（0.4.23）：**左键在空白处拖出的矩形**（中键才是平移）。
   * `active` = 已经拖过 3px，没到 3px 就松手当作"点空白清选区"。
   */
  const marq = useRef<{ sx: number; sy: number; add: boolean; active: boolean } | null>(null);
  const marqRef = useRef<HTMLDivElement | null>(null);
  const drag = useRef<{
    /** move/size = 单张；gmove/gsize = 整组（`members` 是所有成员）；rotate = 单张旋转（AM-0014）；
     *  grot = 整组绕选区包围盒中心旋转（AM-0020，`members` 是所有成员） */
    kind: "move" | "size" | "gmove" | "gsize" | "rotate" | "grot";
    id: number;
    sx: number;
    sy: number;
    box: Box;
    members: DragMember[];
    /** gsize：组包围盒（左上角固定，等比缩放） */
    gbox?: Box;
    /** AM-0022：起手时选区帧的基准角 B（度）。`gsize` 按它把位移投到局部轴；
     *  `grot` 拖动中用它 + Δ 实时改 `.board-selbox` 的 `transform`（框冻结、只旋形）。 */
    frameRot?: number;
    /** 拖的是便签（`id` 是 `-nid`）：收尾要写 board_notes，不写 board_items */
    note?: boolean;
    /** 拖图只认左键（下面的 `e.button === 0` 已限定），所以恒为 1 —— 见 onDown 里的说明 */
    mask: number;
    /** size（AM-0014）：拖的是哪一个角。缺省 = `br`（老行为 = 只拖右下角） */
    corner?: Corner;
    /** rotate（AM-0014）：旋转中心（画布坐标） */
    c?: { x: number; y: number };
    /** rotate：按下那一刻的「指针 → 中心」方位角（弧度） */
    a0?: number;
    /** rotate：按下那一刻的旋转角（度） */
    rot0?: number;
  } | null>(null);
  const tick = useRef(0);
  /** Alt+滚轮改大小的落库定时器（停止滚动 400ms 后写一次） */
  const sizeSave = useRef(0);

  /** 按 key 找画布里的元素（图片正 / 便签负） */
  const elOf = (key: number) =>
    canvasRef.current?.querySelector<HTMLElement>(
      key > 0 ? `[data-img="${key}"]` : `[data-note="${-key}"]`
    ) ?? null;

  /** AM-0023：一张便签在**指定盒子 / 字号 / 角度**下的快照（文字与外观取 `notesRef` 现值 ——
   *  拖动/缩放/旋转都不改文字和外观，所以两侧共用现值是对的）。
   *  拖动起手那一份（`DragMember.box` / `.fs` / `.rot0`）就是它自己，不用另存快照。 */
  const noteSnapAt = (nid: number, nb: Box, fs: number, rot: number): NoteSnap | null => {
    const n = notesRef.current.find((x) => x.nid === nid);
    if (!n) return null;
    const rb = roundBox(nb);
    return { ...noteSnapOf(n, rot), x: rb.x, y: rb.y, w: rb.w, h: rb.h, fs };
  };

  /** 一张图的 `transform` 值（AM-0014）：0° 返回 `undefined`（不写 = 老图逐像素不变）。
   *  渲染里读 `rotRef` 与读 `pos.current` 是同一套惯例（两个都是 ref，布局回灌后由
   *  `setItems([...old])` 那一次渲染带过来）；旋转拖动中 `rotRef` 每帧都在更新，
   *  所以中途若因别的原因（悬停换 `active`）重渲染，这一份也是最新的。 */
  const rotCss = (id: number): string | undefined => {
    const r = rotRef.current.get(id) ?? 0;
    return r ? `rotate(${r}deg)` : undefined;
  };

  /** AM-0020：旋转区/旋转起手用的"现货盒"。**便签的盒以 DOM 实测为准** ——
   *  `pos` 里的 `w/h` 可能是上一轮字号留下的旧值（文字变了框就变了），
   *  拿旧宽高算"四角外侧环带"会整体偏掉。图片没有这个问题，原样返回。 */
  const rotBoxOf = (key: number): Box | null => {
    const raw = pos.current.get(key);
    if (!raw) return null;
    if (key < 0) {
      const el = elOf(key);
      if (el?.offsetWidth) return { ...raw, w: el.offsetWidth, h: el.offsetHeight };
    }
    return raw;
  };

  /** 一组 key 的包围盒（不在 `pos` 里的忽略）。组框、整组缩放都靠它。
   *  便签的 `pos.w/h` 是上一次量的，可能刚改过字体还没更新 —— 直接从 DOM 取当前值。 */
  const bboxOf = (keys: Iterable<number>): Box | null => {
    let x0 = Infinity;
    let y0 = Infinity;
    let x1 = -Infinity;
    let y1 = -Infinity;
    let any = false;
    for (const k of keys) {
      const raw = pos.current.get(k);
      if (!raw) continue;
      let b = raw;
      if (k < 0) {
        const el = elOf(k);
        if (el?.offsetWidth) b = { ...raw, w: el.offsetWidth, h: el.offsetHeight };
      }
      any = true;
      x0 = Math.min(x0, b.x);
      y0 = Math.min(y0, b.y);
      x1 = Math.max(x1, b.x + b.w);
      y1 = Math.max(y1, b.y + b.h);
    }
    return any ? { x: x0, y: y0, w: Math.max(1, x1 - x0), h: Math.max(1, y1 - y0) } : null;
  };

  /** AM-0022：选区帧的成员表（图片 `pos` + 便签 DOM 实测；与 `buildMembers`/`bboxOf` 同一测量口径）。
   *  便签的 `pos.w/h` 是上一次量的、可能刚改过字号还没回写 —— 一律以 DOM 当前量为准。 */
  const memberBoxes = (keys: Iterable<number>): FrameMember[] => {
    const out: FrameMember[] = [];
    for (const k of keys) {
      const raw = pos.current.get(k);
      if (!raw) continue;
      let box = raw;
      if (k < 0) {
        const el = elOf(k);
        if (el?.offsetWidth) box = { ...raw, w: el.offsetWidth, h: el.offsetHeight };
      }
      out.push({ key: k, box, rot: rotRef.current.get(k) ?? 0 });
    }
    return out;
  };

  /** 当前选区的倾斜框（null = 选区空了 / 成员都没有盒子） */
  const selFrame = (): Frame | null => {
    const ms = memberBoxes(selRef.current);
    if (!ms.length) return null;
    return selFrameOf(ms, groupBaseAngle(ms));
  };

  /** 把一帧写到 `.board-selbox` 的 DOM 上（只写 DOM：拖动中零 setState） */
  const placeSelBoxDom = (el: HTMLElement, f: Frame) => {
    el.style.display = "";
    el.style.left = `${f.box.x}px`;
    el.style.top = `${f.box.y}px`;
    el.style.width = `${f.box.w}px`;
    el.style.height = `${f.box.h}px`;
    /* 0 角清内联（与 `rotCss` 同惯例）：0° 时与改造前逐像素相同 */
    el.style.transform = f.rot ? `rotate(${f.rot}deg)` : "";
  };

  /** 把「选中框」直接摆到当前选区的倾斜帧上：拖动中位置在变，不能等 React 重渲染 */
  const syncSelBox = () => {
    const el = canvasRef.current?.querySelector<HTMLElement>(".board-selbox");
    if (!el) return;
    const f = selFrame();
    if (!f) {
      el.style.display = "none";
      return;
    }
    placeSelBoxDom(el, f);
  };

  useEffect(() => {
    const root = rootRef.current;
    if (!root) return;

    const onWheel = (e: WheelEvent) => {
      /* 面板里的滚轮 = 滚那个列表，不是缩放画布。
         必须在 `preventDefault` **之前**放行，否则列表滚不动 ——
         字体弹层（0.4.24）踩过这个：一千多款字体，滚轮全被画布吃了。 */
      const tgt = e.target instanceof HTMLElement ? e.target : null;
      if (tgt?.closest(".board-layers") || tgt?.closest(".board-fontpop")) return;
      /* 标注工具条上的滚轮留给它自己（粗细将来要能滚，至少也别把画布缩掉） */
      if (tgt?.closest(".board-anntools")) return;
      e.preventDefault();
      /* Shift + 滚轮 = **把这个窗口挪到屏幕上别的位置**（owner 原话："按住 shift 滚轮
         不松，可以随意拖动窗口到任意位置"）。它既不是缩放画布、也不是平移画布内容，
         所以必须在最前面截住 —— 不按 Shift 的滚轮继续走下面的缩放，两个行为不许混。
         一次滚一格窗口移动约 60px，连续滚就连续移；边界由 `windowShiftPan` 夹在
         当前显示器工作区内（不会推到任务栏底下抓不回来）。 */
      if (e.shiftKey) {
        winPan.handle(e);
        return;
      }

      const rect = root.getBoundingClientRect();
      const mx = e.clientX - rect.left;
      const my = e.clientY - rect.top;
      const v = vp.current;

      /* Alt+滚轮 = 只缩放**指针下那张**（PureRef 的同款操作，改大小不用去抓手柄）。
         锚点是这张图自己的左上角，所以图不会"跑"。 */
      if (e.altKey) {
        const el = (e.target as HTMLElement).closest<HTMLElement>("[data-img]");
        if (el) {
          const id = Number(el.dataset.img);
          const b = at(id);
          const w = Math.min(MAX_W, Math.max(MIN_W, b.w * (e.deltaY < 0 ? 1.1 : 1 / 1.1)));
          const h = (w * b.h) / b.w;
          el.style.width = `${w}px`;
          el.style.height = `${h}px`;
          pos.current.set(id, { ...b, w, h });
          /* Alt+滚轮改大小不经过 `applyMember`：线端得自己同步一次 */
          syncLinksOf(id);
          setActive(id);
          recompute();
          /* 滚轮会连发：停 400ms 再落库，别每帧一次 IPC */
          window.clearTimeout(sizeSave.current);
          /* 滚轮会连发：停 400ms 再落库，别每帧一次 IPC。
             `remember` 现在返回 Promise（AM-0023），这里没人 await，失败就地吞掉——
             Alt+滚轮改大小没有一步一记的撤销（连续滚是几十次增减，记了反而没法用）。 */
          sizeSave.current = window.setTimeout(() => void remember(id).catch(() => {}), 400);
          return;
        }
      }

      // 指数步长：一格 ≈ ×1.12，和 PureRef 的手感接近
      const k2 = Math.min(4, Math.max(0.04, v.k * (e.deltaY < 0 ? 1.12 : 1 / 1.12)));
      v.x = mx - (mx - v.x) * (k2 / v.k);
      v.y = my - (my - v.y) * (k2 / v.k);
      v.k = k2;
      applyVp();
      if (tick.current) cancelAnimationFrame(tick.current);
      tick.current = requestAnimationFrame(() => {
        tick.current = 0;
        setZoom(vp.current.k);
        recompute();
      });
    };
    root.addEventListener("wheel", onWheel, { passive: false });
    return () => root.removeEventListener("wheel", onWheel);
  }, [applyVp, recompute, remember, winPan, syncLinksOf]);

  useEffect(() => {
    /* 一次指针交互的**收尾**（松手 / 事件丢了 / 窗口失焦都走这里）。
       拖图收尾要把最终位置写回 `pos` 并落库；平移收尾只要清状态重算可见集。 */
    /** 把一个成员的新盒子写进 `pos`；有 DOM 的顺手改 style（没有的就只是坐标跟着走）。
     *  **便签只改位置和字号** —— 它的宽高由文字决定，写死 width/height 就变成"大框套小字"了。 */
    const applyMember = (m: DragMember, nb: Box, fs?: number) => {
      pos.current.set(m.key, nb);
      const fsv = fs == null ? undefined : Math.max(4, fs);
      if (m.el) {
        m.el.style.left = `${nb.x}px`;
        m.el.style.top = `${nb.y}px`;
        if (m.key > 0) {
          m.el.style.width = `${nb.w}px`;
          m.el.style.height = `${nb.h}px`;
        }
        if (fsv != null) m.el.style.fontSize = `${fsv}px`;
      }
      if (fsv != null && m.key < 0) {
        /* 便签字号跟着缩放走：写进 notes（渲染用），收尾统一 setNotes 一次 */
        notesRef.current = notesRef.current.map((n) =>
          n.nid === -m.key ? { ...n, fs: Math.round(fsv * 100) / 100 } : n
        );
      }
      /* 这个成员动过 → 挂在它身上的关联线立刻重算。只改 DOM（`setAttribute`），
         不走 React —— 拖动中每帧 setState 会让整块板重渲染（文件头那条铁律）。 */
      syncLinksOf(m.key);
    };

    const settle = () => {
      if (pan.current) {
        pan.current = null;
        rootRef.current?.classList.remove("panning");
        recompute();
      }
      if (marq.current) {
        marq.current = null;
        rootRef.current?.classList.remove("marquee");
        if (marqRef.current) marqRef.current.style.display = "none";
      }
      const d = drag.current;
      if (!d) return;
      /* 旋转收尾（AM-0014）：角度在 `onMove` 里已经每帧写进 `rotRef` 并改了 `transform`，
         这里只落库 + 收尾（不改任何位置/尺寸）。`remember` 会把 `rot` 一起写回
         `board_items.rot`（见那里的说明）。 */
      if (d.kind === "rotate") {
        drag.current = null;
        rootRef.current?.classList.remove("dragging-img");
        rootRef.current?.classList.remove("rot-hot");
        /* AM-0023：这一步的 before = 按下那一刻的角度（`d.rot0`），after = `rotRef` 现值 */
        const r0 = d.rot0 ?? 0;
        const r1 = rotRef.current.get(d.id) ?? 0;
        if (d.id > 0) {
          const p = remember(d.id);
          if (r1 !== r0) {
            void recordAfter(p, [{ k: "rot", items: [{ key: d.id, before: r0, after: r1 }] }]);
          } else {
            void p.catch(() => {});
          }
        } else {
          /* AM-0020：便签旋转收尾 —— 落库前量一次 DOM（框是文字撑出来的，与主 settle 同口径），
             再交给 `noteRemember`（它按 rot 差量决定带不带角度）。 */
          const el = elOf(d.id);
          const b = pos.current.get(d.id);
          if (el && b) pos.current.set(d.id, { ...b, w: el.offsetWidth, h: el.offsetHeight });
          const p = noteRemember(-d.id);
          const nb = pos.current.get(d.id);
          const fsNow = notesRef.current.find((x) => x.nid === -d.id)?.fs ?? 0;
          const before = nb ? noteSnapAt(-d.id, nb, fsNow, r0) : null;
          const after = nb ? noteSnapAt(-d.id, nb, fsNow, r1) : null;
          if (before && after && !sameSnap(before, after)) {
            void recordAfter(p, [{ k: "note", nid: -d.id, before, after }]);
          } else {
            void p.catch(() => {});
          }
        }
        syncSelBox();
        recompute();
        return;
      }
      /* 整组绕选区中心旋转收尾（AM-0020）：角度与位置在 `onMove` 里已经每帧写进
         `pos`/`rotRef` 并改了 DOM，这里只做「便签实测尺寸 + 落库 + 收紧组框 + 让 React 追一次」。 */
      if (d.kind === "grot") {
        for (const m of d.members) {
          if (m.key < 0 && m.el) {
            const b = pos.current.get(m.key);
            if (b) {
              pos.current.set(m.key, { ...b, w: m.el.offsetWidth, h: m.el.offsetHeight });
              syncLinksOf(m.key);
            }
          }
        }
        const pGrot = rememberMany(d.members.map((m) => m.key));
        if (d.members.some((m) => m.key < 0)) setNotes(notesRef.current);
        setHiTick((n) => n + 1);
        drag.current = null;
        rootRef.current?.classList.remove("dragging-img");
        rootRef.current?.classList.remove("rot-hot");
        /* 组旋转拖动期间 `.board-selbox` **冻结在起手位置**（不逐帧 syncSelBox）：
           旋转中"未旋转盒的并集"会随轨道漂移、忽大忽小，逐帧更新只会让框抖。
           AM-0022：拖动中只由 `onMove` 改它的 `transform`（随 Δ 旋形），
           松手这一下才按新的角度/姿态收紧一次（`syncSelBox` = `selFrameOf` 重算 → AC-2）。 */
        syncSelBox();
        recompute();
        /* AM-0023：整组旋转 = 一步。刚体旋转同时改**位置**和**角度** ——
           图片记 `rot` + `place` 两条变更，便签记整份 `note` 快照（一份就够）。 */
        const gPlace: { key: number; before: Box; after: Box }[] = [];
        const gRot: { key: number; before: number; after: number }[] = [];
        const gChanges: BChange[] = [];
        for (const m of d.members) {
          const nb = pos.current.get(m.key) ?? m.box;
          const r1 = rotRef.current.get(m.key) ?? 0;
          if (m.key > 0) {
            const b0 = roundBox(m.box);
            const b1 = roundBox(nb);
            if (!sameBox(b0, b1)) gPlace.push({ key: m.key, before: b0, after: b1 });
            if (r1 !== m.rot0) gRot.push({ key: m.key, before: m.rot0, after: r1 });
          } else {
            const fsNow = notesRef.current.find((x) => x.nid === -m.key)?.fs ?? m.fs;
            const b0 = noteSnapAt(-m.key, m.box, m.fs, m.rot0);
            const b1 = noteSnapAt(-m.key, nb, fsNow, r1);
            if (b0 && b1 && !sameSnap(b0, b1)) {
              gChanges.push({ k: "note", nid: -m.key, before: b0, after: b1 });
            }
          }
        }
        /* `unshift` 的顺序：撤销是**倒序**走，所以 place / rot 排前面，倒着走时先撤便签再撤图 */
        if (gPlace.length) gChanges.unshift({ k: "place", items: gPlace });
        if (gRot.length) gChanges.unshift({ k: "rot", items: gRot });
        void recordAfter(pGrot, gChanges);
        return;
      }
      /* 位置在 `onMove` 里已经逐个写进 `pos` 了，这里只做两件事：落库 + 让 React 追一次 */
      for (const m of d.members) {
        /* 便签的尺寸是文字决定的：落库前量一次，别把上一轮字号留下的旧宽高写进去 */
        if (m.key < 0 && m.el) {
          const b = pos.current.get(m.key);
          if (b) {
            /* 这里保持改造前的**无条件写**（和下面 `[notes]` 那条 effect 的 0.5px 阈值
               不是一回事）：落库用的是 `pos`，差一点点也得是刚量到的那份。 */
            pos.current.set(m.key, { ...b, w: m.el.offsetWidth, h: m.el.offsetHeight });
            /* 框的最终尺寸定了，线端跟着落位（拖动中用的是估算盒，这里补最后一帧） */
            syncLinksOf(m.key);
          }
        }
      }
      const pDrag = rememberMany(d.members.map((m) => m.key));
      if (d.members.some((m) => m.key < 0)) setNotes(notesRef.current);
      /* 拖角改过尺寸：`pos` 是 ref，重渲染不会自己发生，高清层要重算一次该要多大档 */
      setHiTick((n) => n + 1);
      drag.current = null;
      rootRef.current?.classList.remove("dragging-img");
      syncSelBox();
      recompute();
      /* AM-0023：一次拖动 / 缩放 = 一步。图片记 `place`（b0 是起手盒、b1 是落手盒），
         便签记整份 `note` 快照 —— 拖角缩放会连**字号**一起改，`place` 里没有字号。 */
      const sPlace: { key: number; before: Box; after: Box }[] = [];
      const sChanges: BChange[] = [];
      for (const m of d.members) {
        const nb = pos.current.get(m.key) ?? m.box;
        if (m.key > 0) {
          const b0 = roundBox(m.box);
          const b1 = roundBox(nb);
          if (!sameBox(b0, b1)) sPlace.push({ key: m.key, before: b0, after: b1 });
        } else {
          const fsNow = notesRef.current.find((x) => x.nid === -m.key)?.fs ?? m.fs;
          const b0 = noteSnapAt(-m.key, m.box, m.fs, m.rot0);
          const b1 = noteSnapAt(-m.key, nb, fsNow, rotRef.current.get(m.key) ?? 0);
          if (b0 && b1 && !sameSnap(b0, b1)) {
            sChanges.push({ k: "note", nid: -m.key, before: b0, after: b1 });
          }
        }
      }
      if (sPlace.length) sChanges.unshift({ k: "place", items: sPlace });
      void recordAfter(pDrag, sChanges);
    };

    const onMove = (e: MouseEvent) => {
      /* **按下的那个键已经不在了 = 这次交互其实早结束了。**
         mouseup 不一定落到我们手里：拖标题栏移动窗口时，Tauri v2 内置的 drag-region 会把
         mousedown 交给系统走标题栏拖动（Windows 上是 caption 的模态循环，结尾的
         WM_LBUTTONUP 归标题栏，不进 WebView），WebView 收不到那个 mouseup；
         拖到窗口外松手同理。以前这里不看 `e.buttons`，于是 pan/drag 永远留着 ——
         松手后指针一动，画布就被"多出来的这段位移"推着继续跑。
         其余拖拽（Tree / Views / Chrome / App 的拖放）全都守了这一条，只有这里漏了。
         比的是**按下时那个键的位**（中键拖也在其中），不是硬写 `!== 1`。 */
      const pend = pan.current;
      const dend = drag.current;
      if ((pend && (e.buttons & pend.mask) === 0) || (dend && (e.buttons & dend.mask) === 0)) {
        settle();
        return;
      }
      const p = pan.current;
      if (p) {
        vp.current.x = p.ox + (e.clientX - p.sx);
        vp.current.y = p.oy + (e.clientY - p.sy);
        applyVp();
        return;
      }
      /* 框选：矩形只改 DOM（不走 React），命中集合变了才更新选区 */
      const mq = marq.current;
      if (mq) {
        const x = Math.min(mq.sx, e.clientX);
        const y = Math.min(mq.sy, e.clientY);
        const w = Math.abs(e.clientX - mq.sx);
        const h = Math.abs(e.clientY - mq.sy);
        const box = marqRef.current;
        if (box) {
          box.style.left = `${x}px`;
          box.style.top = `${y}px`;
          box.style.width = `${w}px`;
          box.style.height = `${h}px`;
        }
        if (!mq.active && w + h > 3) {
          mq.active = true;
          rootRef.current?.classList.add("marquee");
        }
        if (mq.active) {
          const root = rootRef.current;
          if (root) {
            const r = root.getBoundingClientRect();
            const v = vp.current;
            /* 屏幕矩形 → 画布矩形（框选永远按"碰到就算"，和 Adobe AI 一致） */
            const cx0 = (x - r.left - v.x) / v.k;
            const cy0 = (y - r.top - v.y) / v.k;
            const cx1 = (x + w - r.left - v.x) / v.k;
            const cy1 = (y + h - r.top - v.y) / v.k;
            const next = new Set<number>();
            if (mq.add) for (const k of selRef.current) next.add(k);
            for (const [k, b] of pos.current) {
              if (b.x + b.w >= cx0 && b.x <= cx1 && b.y + b.h >= cy0 && b.y <= cy1) next.add(k);
            }
            const same =
              next.size === selRef.current.size && [...next].every((k) => selRef.current.has(k));
            if (!same) {
              selRef.current = next;
              setSel(next);
            }
          }
        }
        return;
      }
      const d = drag.current;
      if (!d) return;
      const dx = (e.clientX - d.sx) / vp.current.k;
      const dy = (e.clientY - d.sy) / vp.current.k;

      if (d.kind === "rotate") {
        /* 绕中心自由旋转（AM-0014）：方位角差 = 角度增量（屏幕 → 画布 → 相对旋转中心）。
           按住 **Ctrl 吸附 15°**（判据就是这一帧的 `e.ctrlKey`，随时按下/松开都立刻生效）。
           每帧只改这一张的 `transform`（+ `rotRef` 记账）—— **不 setState、不落库**，
           松手才 `remember`（见 `settle` 的 rotate 分支）。 */
        const cc = d.c;
        const root = rootRef.current;
        const r = root?.getBoundingClientRect();
        if (!cc || !root || !r) return;
        const v = vp.current;
        const cx = (e.clientX - r.left - v.x) / v.k;
        const cy = (e.clientY - r.top - v.y) / v.k;
        let rot = (d.rot0 ?? 0) + ((Math.atan2(cy - cc.y, cx - cc.x) - (d.a0 ?? 0)) * 180) / Math.PI;
        if (e.ctrlKey) rot = Math.round(rot / 15) * 15;
        rotRef.current.set(d.id, rot);
        const el = elOf(d.id);
        if (el) {
          el.style.transform = `rotate(${rot}deg)`;
          /* AM-0020：四角（便签则是那只单手柄）的缩放光标跟着角度转。只刷**这一张**的
             ≤4 只，5° 量化后桶没变就一个属性都不写（拖动中每帧都调）。 */
          paintHandleCursors(el, rot);
        }
        return;
      }

      if (d.kind === "grot") {
        /* 整组绕选区包围盒中心刚性旋转（AM-0020）。口径见 `rotateMembers`：
           成员中心绕枢轴转 Δθ、自身角 `+= Δθ`、`w/h` 不变。
           每帧零 setState / 零落库：只写 `pos` / `rotRef` + 成员的 `style` + 关联线，
           松手才 `rememberMany`（见 settle 的 grot 分支）。 */
        const cc = d.c;
        const root = rootRef.current;
        const r = root?.getBoundingClientRect();
        if (!cc || !root || !r) return;
        const v = vp.current;
        const cx = (e.clientX - r.left - v.x) / v.k;
        const cy = (e.clientY - r.top - v.y) / v.k;
        let dDeg = ((Math.atan2(cy - cc.y, cx - cc.x) - (d.a0 ?? 0)) * 180) / Math.PI;
        /* ★ 吸附口径（与单张不同，别抄错）：单张吸附**绝对角**，整组吸附**增量 Δθ** ——
           成员之间的角度差必须保持，否则"整组刚体转一下"就散架了。 */
        if (e.ctrlKey) dDeg = Math.round(dDeg / 15) * 15;
        const moved = rotateMembers(
          d.members.map((m) => ({ key: m.key, box: m.box, rot0: m.rot0 })),
          cc,
          dDeg
        );
        for (let i = 0; i < moved.length; i++) {
          const mv = moved[i];
          const m = d.members[i];
          pos.current.set(mv.key, mv.box);
          rotRef.current.set(mv.key, mv.rot);
          if (!m.el) continue;
          m.el.style.left = `${mv.box.x}px`;
          m.el.style.top = `${mv.box.y}px`;
          m.el.style.transform = mv.rot ? `rotate(${mv.rot}deg)` : "";
          paintHandleCursors(m.el, mv.rot);
          /* 线端按新位置现算（只改 SVG DOM，不走 React） */
          syncLinksOf(mv.key);
        }
        /* AM-0022：框随 Δ **实时旋转** —— 只改 `transform`（**box 冻结不动**，松手才收紧）。
           为什么不是逐帧 `syncSelBox()`：旋转中"未旋转盒的并集"会沿轨道漂移、忽大忽小，
           逐帧重算只会让框抖（AM-0020 的老结论，不回退）。 */
        const sb = canvasRef.current?.querySelector<HTMLElement>(".board-selbox");
        if (sb && d.frameRot != null) sb.style.transform = `rotate(${d.frameRot + dDeg}deg)`;
        return;
      }

      if (d.kind === "gmove") {
        /* 整组移动：每个成员各加同一份位移（各自起点 + 位移，不做累计 —— 不会漂） */
        for (const m of d.members) {
          applyMember(m, { ...m.box, x: m.box.x + dx, y: m.box.y + dy });
        }
        syncSelBox();
        return;
      }
      if (d.kind === "gsize") {
        /* 整组等比缩放（AM-0022）：位移先投到**基准角 B 的局部轴**，锚点 = 框的局部左上角。
           `B = 0` 时逐值退化成 AM-0020 的既有公式（`toLocal`/`toWorld` 都是恒等）→ AC-8 不回退。
           `rot` 一个字节都不改 ⇒ 框角保持（AC-5）。 */
        const g = d.gbox;
        if (!g) return;
        const B = d.frameRot ?? 0;
        const dl = toLocal(dx, dy, B); // R(-B)·(dx,dy)
        const byW = (g.w + dl.x) / g.w;
        const byH = (g.h + dl.y) / g.h;
        const s = Math.min(20, Math.max(0.05, Math.abs(dl.x) > Math.abs(dl.y) ? byW : byH));
        /* 锚点 A = 框的局部左上角的世界坐标：C + R(B)·(-w/2, -h/2) */
        const cg = centerOf(g);
        const va = toWorld(-g.w / 2, -g.h / 2, B);
        const ax = cg.x + va.x;
        const ay = cg.y + va.y;
        for (const m of d.members) {
          if (m.key < 0) {
            /* 便签：沿用既有口径（左上角从锚点等比、w/h 不动、字号 × s）→ B=0 时逐值相同 */
            const q = toLocal(m.box.x - ax, m.box.y - ay, B);
            const nq = toWorld(q.x * s, q.y * s, B);
            applyMember(m, { ...m.box, x: ax + nq.x, y: ay + nq.y }, m.fs * s);
          } else {
            /* 图片：中心相对锚点等比 + 宽高等比（B=0 时与既有公式逐值相同） */
            const mc = centerOf(m.box);
            const u = toLocal(mc.x - ax, mc.y - ay, B);
            const nu = toWorld(u.x * s, u.y * s, B);
            const w = m.box.w * s;
            const h = m.box.h * s;
            applyMember(m, { x: ax + nu.x - w / 2, y: ay + nu.y - h / 2, w, h });
          }
        }
        syncSelBox(); // 帧（box+rot）按新姿态重算；rot 不在此处变 → 框角保持
        return;
      }

      const m = d.members[0];
      if (!m) return;
      if (d.kind === "move") {
        applyMember(m, { ...d.box, x: d.box.x + dx, y: d.box.y + dy });
        return;
      }
      /* 改大小：**保持比例**，取位移大的那个轴当主导，另一个按比例跟。
         这样拖角往哪边推都自然，也不会把图拉变形。 */
      if (d.note) {
        /* 便签没有"框"可拉：拖角 = 改字号，文字变大、框自己跟着长 */
        const s = Math.max(
          0.05,
          Math.min(
            40,
            1 +
              (Math.abs(dx) > Math.abs(dy)
                ? dx / Math.max(24, d.box.w)
                : dy / Math.max(24, d.box.h))
          )
        );
        applyMember(m, d.box, m.fs * s);
        return;
      }
      /* 改大小（AM-0014）：**拖任意一个角**都按原宽高比等比缩，**对角是锚点**（它不许动）。
         几何在 `scaleFromCorner` 里（旋转局部系）：θ = 0 时退化成原来的"右下角缩放"
         （`br` 的 k 就是 `(w+dx)/w`），所以老手感一点没变，只是另外三个角现在也能拖。 */
      const nb = scaleFromCorner(
        d.box,
        rotRef.current.get(d.id) ?? 0,
        d.corner ?? "br",
        dx,
        dy
      );
      applyMember(m, nb);
    };
    window.addEventListener("mousemove", onMove);
    window.addEventListener("mouseup", settle);
    /* 窗口失焦（Alt+Tab、点别的窗口、系统接管鼠标）也当作松手：
       否则回来之后那次"按下的状态"还挂着。 */
    window.addEventListener("blur", settle);
    return () => {
      window.removeEventListener("mousemove", onMove);
      window.removeEventListener("mouseup", settle);
      window.removeEventListener("blur", settle);
    };
  }, [applyVp, recompute, remember, rememberMany, noteRemember, syncLinksOf, recordAfter]);

  /* ---------------- 关联线：拉线 / 改挂的手势（AM-0008） ----------------
     结构和 `annBegin` 一致：状态住在 ref、监听挂在 window、**拖动期间零 setState**。
     橡皮筋只改一条 path 的 `d`，目标高亮只改 class —— 所以拉线时整块板一次都不重渲染。 */

  /** 落点算不算"画布空白"。
   *  顶栏（`data-tauri-drag-region`）/ 图层面板 / 底部各工具条 / 缩放条上**都不算** ——
   *  否则往顶栏上一松手，画布角落凭空冒出一个还落在视口外的文字框。 */
  const blankAt = (cx: number, cy: number): boolean => {
    const root = rootRef.current;
    const r = root?.getBoundingClientRect();
    if (!root || !r) return false;
    /* 窗口外（拖出板窗松手）→ 取消 */
    if (cx < r.left || cx > r.right || cy < r.top || cy > r.bottom) return false;
    const el = document.elementFromPoint(cx, cy) as HTMLElement | null;
    if (!el) return true;
    if (
      el.closest(
        "[data-tauri-drag-region], .board-layers, .board-anntools, .board-notebar, .board-fontpop, .board-zoombar"
      )
    ) {
      return false;
    }
    /* 压在节点或线上也不是空白（节点那条在 keyAt 已经先判过了，这里兜住"压在线上"） */
    return !el.closest("[data-img], [data-note], [data-link], [data-link-end]");
  };

  /** 起手拉线。`mode = "reroute"` 时 `fromKey/fromSide` 是**不动的那一端**，
   *  `re.end` 是被抓住要改挂的那一头。 */
  const beginLink = (
    e: React.MouseEvent,
    mode: "new" | "reroute",
    fromKey: number,
    fromSide: LinkSide,
    fromT: number | null,
    re?: { lid: number; end: "a" | "b"; selfKey?: number }
  ) => {
    if (!boot?.board) return;
    linking.current = {
      mode,
      lid: re?.lid,
      end: re?.end,
      fromKey,
      fromSide,
      fromT,
      selfKey: re?.selfKey,
      sx: e.clientX,
      sy: e.clientY,
      moved: false,
      hot: null,
      slide: null,
    };
    /* 拉线期间关掉所有旧线的命中带（`.picking`）—— 不关的话 `elementFromPoint`
       会先打到线自己，落点永远判成"空白"。**直接改 class**，不走 React：
       手势里不重渲染，靠渲染期的 className 表达式是改不掉的。 */
    linksSvgRef.current?.classList.add("picking");
    const from = boxOf(fromKey);

    /** 把橡皮筋画到当前指针：远端用一个退化盒 + 对侧，线从源边框径直垂出去。
     *  源端固定用**抓的那条边的中点**（起手手感，不跟着指针乱挑边）；
     *  `OPPOSITE` 让远端控制柄朝源法线反方向外推，带子才不会在指针处打结。 */
    const drawBand = (cx: number, cy: number) => {
      const p = annPoint({ clientX: cx, clientY: cy });
      const to: Box = { x: p.x, y: p.y, w: 0, h: 0 };
      const spec = { aSide: fromSide, aT: 0.5, bSide: OPPOSITE[fromSide], bT: 0.5 };
      const gm = linkGeom(from, to, spec);
      bandRef.current?.setAttribute("d", gm.d);
      /* 视口临时并上**橡皮筋自己的曲线盒**（含它的控制点）：带子整条都落在真实视口内，
         不依赖"溢出绘制"那一层 —— 这条在拖拽期间的每一帧都要成立。 */
      const svg = linksSvgRef.current;
      if (svg) {
        const bb = linkBBox(from, to, spec);
        applyLinkViewport(
          svg,
          linkBoxOf(linksRef.current, [
            p,
            { x: bb.x, y: bb.y },
            { x: bb.x + bb.w, y: bb.y + bb.h },
          ])
        );
      }
    };

    /** 指针下那个节点的 key（图片正 / 便签负）；不在节点上 = null */
    const keyAt = (cx: number, cy: number): number | null => {
      const el = document.elementFromPoint(cx, cy) as HTMLElement | null;
      const node = el?.closest<HTMLElement>("[data-img], [data-note]");
      if (!node) return null;
      return node.dataset.img != null ? Number(node.dataset.img) : -Number(node.dataset.note);
    };

    const onMove = (ev: MouseEvent) => {
      const g = linking.current;
      if (!g) return;
      /* 自愈：按下的左键已经没了 = 这次交互其实早结束了（mouseup 被系统吃掉，
         比如拖到窗口外松手）。照 `onMove` 里 pan/drag 的同一条教训，别让橡皮筋永久跟手。 */
      if ((ev.buttons & 1) === 0) {
        stop();
        return;
      }
      if (!g.moved && Math.abs(ev.clientX - g.sx) + Math.abs(ev.clientY - g.sy) > 4) {
        g.moved = true;
      }
      if (!g.moved) return;

      /* ⓪ **沿边滑动**（只在改挂时）：指针还在"被抓端点原来那个节点"上 →
         这一下是把锚点挪到另一条边 / 边上另一个位置，**不是换节点**。
         必须在 `drawBand` / `keyAt` 之前分流：否则会被判成"改挂到自己"，
         落定时把锚点重设成自动 —— 用户拖了半天反而回到最短位置。
         反向也成立：一旦指针离开这个节点，`slide` 立刻清空，后续就是普通改挂。 */
      if (g.mode === "reroute" && g.selfKey != null && g.lid != null) {
        const p = annPoint({ clientX: ev.clientX, clientY: ev.clientY });
        const boxSelf = boxOf(g.selfKey);
        const boxFixed = boxOf(g.fromKey);
        /* 16 画布单位余量：贴着边框外侧一点也算"在这个节点上"。
           没有余量的话，手一抖出框 1px 就跳成改挂模式，线会在两种行为之间闪。 */
        const near =
          p.x >= boxSelf.x - 16 &&
          p.x <= boxSelf.x + boxSelf.w + 16 &&
          p.y >= boxSelf.y - 16 &&
          p.y <= boxSelf.y + boxSelf.h + 16;
        if (near) {
          /* 角上两条边都命中时用"对方中心"决定朝哪边出：只影响角上那一下的手感，
             不需要精确锚点，所以用盒子中心而不是真去解另一端（那里可能自己也是自动的）。 */
          const fixedMid = { x: boxFixed.x + boxFixed.w / 2, y: boxFixed.y + boxFixed.h / 2 };
          const e = fitAnchor(boxSelf, p, fixedMid);
          g.slide = e;
          if (g.hot != null) {
            elOf(g.hot)?.classList.remove("link-hot");
            g.hot = null;
          }
          const aBox = g.end === "a" ? boxSelf : boxFixed;
          const bBox = g.end === "a" ? boxFixed : boxSelf;
          const spec =
            g.end === "a"
              ? { aSide: e.side, aT: e.t, bSide: g.fromSide, bT: g.fromT }
              : { aSide: g.fromSide, aT: g.fromT, bSide: e.side, bT: e.t };
          const gm = linkGeom(aBox, bBox, spec);
          const gEl = linksSvgRef.current?.querySelector(`[data-link-g="${g.lid}"]`);
          if (gEl) {
            gEl.querySelectorAll("path").forEach((q) => q.setAttribute("d", gm.d));
            const da = gEl.querySelector('[data-link-end="a"]');
            const db = gEl.querySelector('[data-link-end="b"]');
            if (da) {
              da.setAttribute("cx", String(gm.a.pt.x));
              da.setAttribute("cy", String(gm.a.pt.y));
            }
            if (db) {
              db.setAttribute("cx", String(gm.b.pt.x));
              db.setAttribute("cy", String(gm.b.pt.y));
            }
          }
          const svg = linksSvgRef.current;
          if (svg) applyLinkViewport(svg, linkBoxOf(linksRef.current, [gm.a.pt, gm.b.pt]));
          /* 滑动期间不画橡皮筋：线自己已经跟着手在动了 */
          bandRef.current?.setAttribute("d", "");
          return;
        }
        g.slide = null;
      }

      drawBand(ev.clientX, ev.clientY);
      const key = keyAt(ev.clientX, ev.clientY);
      const want = key != null && key !== g.fromKey ? key : null;
      if (want !== g.hot) {
        if (g.hot != null) elOf(g.hot)?.classList.remove("link-hot");
        if (want != null) elOf(want)?.classList.add("link-hot");
        g.hot = want;
      }
    };

    const onUp = (ev: MouseEvent) => {
      const g = linking.current;
      if (!g) return;
      const moved = g.moved;
      /* ⚠ **先取落点，再收尾**。`stop()` 会把 `.picking` 摘掉（旧线的命中带恢复吃鼠标），
         之后再 `elementFromPoint` 就可能打到一条**横穿目标节点**的线 —— 那时 `keyAt`
         返回 null、`blankAt` 也判成"不是空白"，一次正常的连线就变成"取消"了。
         线是压在图片上面的（band 3 > 图片），所以这个场景很常见，不是边角情况。 */
      const key = keyAt(ev.clientX, ev.clientY);
      const blank = blankAt(ev.clientX, ev.clientY);
      /* `slide` 必须在 `stop()` **之前**取走：`stop` 会把 `linking.current` 置空 */
      const slide = g.slide;
      stop();
      /* 按下没动就松手 = 取消。点一下拉线点不该凭空多出一条线 */
      if (!moved) return;
      /* ① 沿边滑动：这一下没离开原节点 → 只改锚点位置，节点不变、lid 不变 */
      if (slide != null && g.mode === "reroute" && g.lid != null && g.selfKey != null) {
        void commitLink(
          g.lid,
          g.end ?? "b",
          g.selfKey,
          slide.side,
          slide.t,
          g.fromKey,
          g.fromSide,
          g.fromT
        );
        return;
      }
      const target = key != null && key !== g.fromKey ? key : null;
      if (target != null) {
        /* ② 落到另一个节点：**两端全部交给几何算最短**（`null` = 自动）。
             用户从哪条边拉出来只是起手动作，落定后要自动收敛到最近的那一对锚点 ——
             就算它们是两个斜对角的角。不动的那一端保持原样（改挂时可能是手动钉过的）。
             这里的 `"r"` 是占位：`null` 的端不读 side。 */
        const movingEnd: "a" | "b" = g.mode === "reroute" ? (g.end ?? "a") : "b";
        void commitLink(
          g.mode === "reroute" ? (g.lid ?? null) : null,
          movingEnd,
          target,
          "r",
          null,
          g.fromKey,
          g.fromSide,
          g.fromT
        );
        return;
      }
      /* ③ 落自己身上：取消（R7 不许自连）。
            这里给一句提示而不是静默取消 —— 否则用户只会觉得"拖了半天没反应"；
            顺带让 `board.link_err_self` 这个键落到实处（原先三份语言包都加了却没人用，
            等于死键，QA 提过）。注意：**不建线也不建框**，AC-04 仍然成立。
            新建线时"落自己身上"必须是**取消**：用户想连的是另一个节点，不是自己。 */
      if (key != null) {
        setHint({ text: t("board.link_err_self"), bad: true });
        return;
      }
      /* ④ 落在节点以外、但也不是画布空白（面板 / 工具条 / 画布外）：取消 */
      if (!blank) return;
      /* ⑤ 改挂落空白 = **放弃这一次改挂**，线保持原样。
            两条路在这里分叉 —— 改挂绝不会走到下面"建框"那段去。 */
      if (g.mode === "reroute") return;
      /* ⑥ 新建落空白 → 原地建一个文字框并立刻进入输入态，线连到新框。
            锚点同样两端全自动：新框刚建出来还没量过字框，先让它自己收敛到最近点对，
            等 `addNoteAt` 量完尺寸、线会跟着盒子自己挪到正确位置（几何是每帧现算的）。 */
      const p = annPoint(ev);
      void (async () => {
        /* 落点 = 新框的**左上角**：`addNoteAt` 收的是中心点（和 `T` 新建同一份语义），
           所以把中心往右下偏半个初始尺寸。 */
        const nid = await addNoteAt(p.x + NOTE_W / 2, p.y + NOTE_H / 2);
        if (nid == null) return;
        void commitLink(null, "b", -nid, "r", null, g.fromKey, g.fromSide, g.fromT);
      })();
    };

    /** 收尾：摘高亮、清橡皮筋、恢复命中带、摘监听（幂等，重复调用无害）。
     *  返回类型**显式写死**：`stop` 与 `onMove` 互相引用，不标就会各自推成 any。 */
    const stop: () => void = () => {
      const g = linking.current;
      if (g?.hot != null) elOf(g.hot)?.classList.remove("link-hot");
      linking.current = null;
      linksSvgRef.current?.classList.remove("picking");
      bandRef.current?.setAttribute("d", "");
      /* 视口退回"只框住真实端点"：拉线期间它是被指针撑大的 */
      const svg = linksSvgRef.current;
      if (svg) applyLinkViewport(svg, linkBoxOf(linksRef.current));
      window.removeEventListener("mousemove", onMove);
      window.removeEventListener("mouseup", onUp);
      window.removeEventListener("blur", stop);
    };

    window.addEventListener("mousemove", onMove);
    window.addEventListener("mouseup", onUp);
    /* 窗口失焦也收尾（**取消**，不提交）：用户没松手就离开，多半是不想要了 */
    window.addEventListener("blur", stop);
  };

  /* ---------------- 旋转区（AM-0014 / AM-0020）：光标 + 起手 ----------------
     单张选中的**图片或便签**，以及**多选/组选区**（`sel.size > 1`）的包围盒，
     指针落在四角外侧的环形带里（`rotZoneCorner`，屏幕像素 12–30px、且不在框内）
     → 根元素加 `.rot-hot`（CSS 出旋转光标）。
     为什么用 `selRef`（选中集）而不是 `active`（悬停）：旋转区在框**外**，
     指针一离开节点就触发 `onMouseLeave` 把 `active` 清零 —— 靠 `active` 判的话
     光标永远亮不起来。
     这里只 toggle 一个 class（**不 setState**）：mousemove 每帧都跑。 */
  useEffect(() => {
    /* 刚打开标注工具条：上一帧留下的旋转光标立刻收掉（不等下一次 mousemove） */
    if (annOpen) rootRef.current?.classList.remove("rot-hot");
    const move = (ev: MouseEvent) => {
      const root = rootRef.current;
      if (!root) return;
      /* 正在旋转（单张 / 整组）：光标保持旋转态（此时 `buttons` 非 0，不能按"没按键"那条判） */
      if (drag.current?.kind === "rotate" || drag.current?.kind === "grot") {
        root.classList.add("rot-hot");
        return;
      }
      let hot = false;
      /* 标注工具开着的时候不亮旋转光标：那时按下是"画一笔 / 选标注"，光标该跟着工具走
         （`annOpen` 进依赖数组 —— 它一变就重挂监听，一次 toggle 一次，可以忽略） */
      if (
        !annOpen &&
        !ev.buttons &&
        !drag.current &&
        !pan.current &&
        !marq.current &&
        !linking.current &&
        /* AM-0020：标注/关联线为选中态时不出旋转区（互斥口径，AC-5）。
           选中线/标注时 `sel` 本是空的，这里是双保险。 */
        annSelRef.current == null &&
        linkSelRef.current == null
      ) {
        const rr = root.getBoundingClientRect();
        const tgt = ev.target instanceof HTMLElement ? ev.target : null;
        /* AM-0020 · DEF-1：**压在手柄（`[data-handle]`）上不算旋转区** ——
           短元素（默认单行便签只有 ~23px 高）的相邻角离得很近：手柄那几个点距 `br` 只有
           0–6px（被 [12,30] 排除），却距 **`tr` 23–28px（在环带里）** → 会被判成 `tr` 的环区。
           手柄本来长在框上（拖它是缩放），这一判就会让"拖手柄缩放"变成"旋转"（AM-0014 的
           便签缩放因此回退过）。和 `grot` 的 `!ghandle` 是同一条口径：手柄优先。 */
        const onHandle = !!tgt?.closest("[data-handle]");
        if (selRef.current.size === 1) {
          const key = selRef.current.values().next().value as number;
          /* AM-0020：便签（负 key）也能转；但**编辑态**不算旋转区（那一层的按下归 textarea） */
          const editing = key < 0 && !!elOf(key)?.classList.contains("editing");
          const b = editing || onHandle ? null : rotBoxOf(key);
          if (b) {
            hot =
              rotZoneCorner(
                b,
                rotRef.current.get(key) ?? 0,
                rr,
                vp.current,
                ev.clientX,
                ev.clientY
              ) != null;
          }
        } else if (selRef.current.size > 1) {
          /* AM-0022：多选/组选区的旋转区 = **倾斜后的选区帧**（`selFrame()`：box + 基准角 B）
             四角外侧的同一环带。只换调用参数（`bboxOf`→`frame.box`、`0`→`frame.rot`），
             `rotZoneCorner` 函数体一字不改（pitfalls #156：改共用判据会误伤短元素/图片）。
             指针压在节点/组框手柄上时不算 —— 旋转过的成员视觉上可能凸出到框外，
             压着它必须还是"拖这个节点"。 */
          const onNode = !!tgt?.closest("[data-img],[data-note],[data-group-handle]");
          const f = onNode ? null : selFrame();
          if (f) {
            hot =
              rotZoneCorner(f.box, f.rot, rr, vp.current, ev.clientX, ev.clientY) != null;
          }
        }
      }
      root.classList.toggle("rot-hot", hot);
    };
    const leave = () => rootRef.current?.classList.remove("rot-hot");
    window.addEventListener("mousemove", move);
    window.addEventListener("blur", leave);
    return () => {
      window.removeEventListener("mousemove", move);
      window.removeEventListener("blur", leave);
    };
  }, [annOpen]);

  /** 进入旋转手势：记下中心（画布坐标）/ 起始方位角 / 起始角度，之后由窗口 onMove 接管。
   *  只写 `drag` ref + 根元素 class，**不 setState**（拖动中零 re-render）。 */
  const beginRotate = (e: React.MouseEvent, id: number, box: Box) => {
    const root = rootRef.current;
    const r = root?.getBoundingClientRect();
    if (!root || !r) return;
    const v = vp.current;
    const cx = (e.clientX - r.left - v.x) / v.k;
    const cy = (e.clientY - r.top - v.y) / v.k;
    const c = { x: box.x + box.w / 2, y: box.y + box.h / 2 };
    const el = elOf(id);
    /* `transform-origin: center` 先写死在这张 DOM 上（旋转绕中心，不是绕左上角） */
    if (el) el.style.transformOrigin = "center";
    drag.current = {
      kind: "rotate",
      id,
      sx: e.clientX,
      sy: e.clientY,
      box,
      members: [],
      mask: 1,
      c,
      a0: Math.atan2(cy - c.y, cx - c.x),
      rot0: rotRef.current.get(id) ?? 0,
    };
    root.classList.add("dragging-img", "rot-hot");
  };

  /** 进入**整组旋转**手势（AM-0020）：枢轴 = 选区帧（`selFrame().box`）的中心；
   *  记下"起手方位角"，之后由窗口 onMove 接管（每帧只改 `pos`/`rotRef` + 成员 DOM）。
   *  `frameRot` = 起手时选区帧的基准角 B（AM-0022）：拖动中框**冻结**、只按 `frameRot + Δ`
   *  改它的 `transform`（只旋形不逐帧收紧 ⇒ 松手才收紧，见 `settle` 的 `grot` 分支）。
   *  和 `beginRotate` 一样：只写 ref + 根元素 class，**不 setState**。 */
  const beginGroupRotate = (
    e: React.MouseEvent,
    gbox: Box,
    members: DragMember[],
    frameRot: number
  ) => {
    const root = rootRef.current;
    const r = root?.getBoundingClientRect();
    if (!root || !r || !members.length) return;
    const v = vp.current;
    const cx = (e.clientX - r.left - v.x) / v.k;
    const cy = (e.clientY - r.top - v.y) / v.k;
    const c = centerOf(gbox);
    /* 成员都要绕**自己的中心**转：`.board-cell` 的 CSS 已经写了 center，便签这一版补上（app.css），
       这里再给每个成员的内联一把，保证"刚建出来还没进样式表"的那一帧也是对的。 */
    for (const m of members) if (m.el) m.el.style.transformOrigin = "center";
    drag.current = {
      kind: "grot",
      id: members[0].key,
      sx: e.clientX,
      sy: e.clientY,
      box: gbox,
      members,
      mask: 1,
      c,
      a0: Math.atan2(cy - c.y, cx - c.x),
      frameRot,
    };
    root.classList.add("dragging-img", "rot-hot");
  };

  const onDown = (e: React.MouseEvent) => {
    if (e.button === 2) {
      /* 右键：退出落点模式，菜单照常由 onContextMenu 弹出（这一次按下不落字） */
      if (noteTool) setNoteTool(false);
      return; // 右键交给菜单
    }
    const t = e.target as HTMLElement;
    /* **拖窗口的把手不参与画布平移**：顶栏是 `data-tauri-drag-region`，按下去由 Tauri
       内置的 drag-region 处理（`start_dragging`，Windows 上走标题栏 caption 循环）整个挪窗口。
       这里如果再起一个 pan，同一份位移会被用两次 —— 窗口在动、画布也在动
       （owner 看到的"图片跟着窗口一起滑"），而且松手时 mouseup 被系统吃掉
       （见下面 onMove 的注释），pan 清不掉，指针一动画面就继续跑。
       换句话说：两个 handler 都想要这次 mousedown，谁也别指望另一个"会拦下来"，
       各让一步最省事 —— 让窗口拖动拿到这次按下，画布不参与。 */
    if (t.closest("[data-tauri-drag-region]")) return;
    // 顶栏/缩放条上的按钮同理：按下按钮不该顺手把画布平移起来
    if (t.closest("button")) return;
    /* 左侧图层面板：点列表、拖滚动条都不该把画布拖走 */
    if (t.closest(".board-layers")) return;
    /* 正在编辑的便签：这次按下归 textarea（选字 / 摆光标），**不要**起拖动。
       否则往便签里点一下，整张条就被挪走了。 */
    if (t.closest("textarea")) return;
    /* ---------------- 文字落点模式（owner：PS 文字工具语义） ----------------
       必须在 Shift 拖窗 / 标注 / 关联线 / 旋转 / 拖图 / 框选**之前**截走：
       armed 时左键在画布任意位置（空白 / 图 / 便签 / 标注 / 手柄上都算）按下 = 就在这个点
       落一张空便签并进入编辑，同时自动退出 armed（一次落一张）。
       位置语义与"拉线落空白"完全一致：`addNoteAt` 收的是中心点，所以传 `点击点 + 半宽高`
       → 最终 `x = round(点击点.x)`、`y = round(点击点.y)`（便签左上角 ≈ 点击点）。
       浮动 UI（右键菜单 / 字体弹层 / 工具条 / 输入框）不属于画布：不拦、不落字，
       它们自己的点击（含 stopPropagation 的）保持原样；armed 继续开着。 */
    if (
      noteTool &&
      e.button === 0 &&
      !t.closest(
        ".ctx-menu, .board-notebar, .board-fontpop, .board-anntools, .board-ann-palette, input"
      )
    ) {
      e.preventDefault();
      const p = annPoint(e);
      notePlaceAt.current = Date.now();
      setNoteTool(false);
      void addNoteAt(p.x + NOTE_W / 2, p.y + NOTE_H / 2);
      return;
    }
    /* AM-0022：Ctrl/⌘ **或 Shift** + 单击 = 加选 / 减选（`withGroup` 口径：点组成员 = 整组进出）。
       不动节点、不写库、不起任何拖动手势。**必须声明在下面 Shift 分支之前**：Shift 的
       `onUp` 闭包在 pointerup 时才跑，而 Shift 分支自己会 `return` —— 把 `const` 放在
       return 之后会永远停在 TDZ（ReferenceError）。 */
    const toggleAddSelect = (key: number) => {
      selectLink(null);
      const hit = withGroup([key]);
      const next = new Set(selRef.current);
      const on = next.has(key);
      for (const k of hit) {
        if (on) next.delete(k);
        else next.add(k);
      }
      selRef.current = next;
      setSel(next);
    };

    /* **Shift + 左键拖 = 移动整个窗口**（owner 2026-11-21），**压在图上也算**。
       板子是无边框窗（decorations(false)），能拖窗口的只有顶栏那条 drag-region；
       用户的第一反应是抓画面里任意一处去挪窗 —— 抓空白会拉出框选蓝框，
       抓图则会开始拖那张图。Shift 这条手势把两种都接过来：
       窗口跟指针走、画布内容纹丝不动（和"Shift + 滚轮挪窗口"同一语义，只是换成拖）。
       必须放在图片/便签/手柄判定**之前**：晚一步 `drag.current` 已经起手，
       同一份位移会被用两次（图跟着窗口跑）。
       AM-0022：Shift+**点击**（位移 <4px）现在是加选/减选（见下面 `onUp`）——
       挪窗仍然只管"真的拖起来了"（≥4px）；Ctrl/⌘ 加选照旧。 */
    if (e.button === 0 && e.shiftKey) {
      e.preventDefault();
      /* ★ 0.7.0：**先等指针真的动了再拖窗**。
         为什么要等：owner 同时要了「Shift + 左键双击 = 用默认程序打开」（和主界面一致）。
         而 `startDragging()` 一调用，系统就进模态拖窗循环 —— 双击的第一下会被它吃掉，
         第二下落在"拖过窗"的位置上，dblclick 很可能根本不合成。
         加一道 4px 阈值：手不动就只是一次普通点击（双击照常），
         真拖起来才进系统循环。4px 是"手抖"和"想拖"的分界，肉眼完全感觉不到延迟。 */
      const sx = e.clientX;
      const sy = e.clientY;
      let fired = false;
      const detach = () => {
        window.removeEventListener("pointermove", onArm, true);
        window.removeEventListener("pointerup", onUp, true);
        window.removeEventListener("pointercancel", onUp, true);
      };
      const onArm = (ev: PointerEvent) => {
        if (fired) return;
        if (Math.hypot(ev.clientX - sx, ev.clientY - sy) < 4) return;
        fired = true;
        detach();
        void (async () => {
          try {
            const { getCurrentWindow } = await import("@tauri-apps/api/window");
            await getCurrentWindow().startDragging();
          } catch {
            /* 浏览器预览里没有 Tauri 运行时：这条手势当没有 */
          }
        })();
      };
      /* AM-0022：Shift 这条按下现在是**一份按下两件事**——
         位移 ≥ 4px → 挪窗（上面 `onArm` 的 `startDragging()`，一字不动）；
         抬起时位移 < 4px → **Shift+单击 = 加选/减选**（下面 `onUp` 的 `!fired` 分支）。 */
      const onUp = () => {
        if (!fired) {
          /* AM-0022：Shift+单击（位移 < 4px）= 加选 / 减选。
             · 标注工具开着（`annOpen`）→ 不抢：那一下归标注手势
             · 手柄 / 组框手柄 / 关联线 / 标注工具条 / 标注层 → 不抢
             · 命中用 **mousedown 那一刻的 target（`t`）**：抬起时指针可能已经在别处
             · Shift+双击 = 两次 toggle → 选区净不变（默认程序打开那条路径照旧） */
          const blocked = !!t.closest(
            "[data-handle],[data-group-handle],[data-link-dot],[data-link-end],[data-link],.board-anntools,[data-ann]"
          );
          if (!annOpen && !blocked) {
            const nd = t.closest<HTMLElement>("[data-note]");
            const cell = nd ? null : t.closest<HTMLElement>("[data-img]");
            if (nd) toggleAddSelect(-Number(nd.dataset.note));
            else if (cell) toggleAddSelect(Number(cell.dataset.img));
          }
        }
        fired = true;
        detach();
      };
      window.addEventListener("pointermove", onArm, true);
      window.addEventListener("pointerup", onUp, true);
      window.addEventListener("pointercancel", onUp, true);
      return;
    }
    const noteEl = t.closest<HTMLElement>("[data-note]");
    const handle = t.closest<HTMLElement>("[data-handle]");
    const ghandle = t.closest<HTMLElement>("[data-group-handle]");
    const cell = t.closest<HTMLElement>("[data-img]");

    /* ---------------- 标注模式 ----------------
       必须在图片/便签判定**之前**截走这一下：工具选着「矩形」时，压在图上拖
       也应该是画框，不是把那张图挪走。只有「选择」才落到原来的拖图/框选逻辑上。 */
    if (annOpen && e.button === 0 && !t.closest(".board-anntools")) {
      /* 文字输入框开着：这一下先把它提交掉（空文本自己会丢弃），别在新位置又开一个 */
      if (annTextAt) {
        annTextRef.current?.blur();
        e.preventDefault();
        return;
      }
      const p = annPoint(e);
      if (annTool === "eraser") {
        const hit = annPick(p);
        if (hit) annRemove(hit.aid);
        e.preventDefault();
        return;
      }
      if (annTool === "select") {
        const hit = annPick(p);
        if (hit) {
          annSelRef.current = hit.aid;
          setAnnSel(hit.aid);
          /* 反向互斥：标注被选中时把关联线的选中退掉，否则线仍显示加粗 + 两个端点圆点，
             用户会看到"两个东西同时被选中"，而 `Delete` 实际先删标注。 */
          selectLink(null);
          annBeginMove(e, hit);
          e.preventDefault();
          return;
        }
        /* 按在某一层的包围盒里、但没压到墨迹（例如空心矩形的中间）：
           这一下算"点在标注上"，不许落到框选 —— 否则在大框中间拖会拉起选框，
           看起来像"选中了框后面的图"。 */
        if (t.closest("[data-ann]")) {
          e.preventDefault();
          return;
        }
        /* 点空白：只清标注的选中，框选 / 拖图照旧 */
        if (annSelRef.current != null) {
          annSelRef.current = null;
          setAnnSel(null);
        }
      } else {
        e.preventDefault();
        annBegin(e);
        return;
      }
    }

    /* ---------------- 关联线（AM-0008） ----------------
       **必须排在 `(noteEl || cell)` 之前**：拉线点长在图片/便签**里面**，
       晚一步就被拖图分支吃掉了（按下变成"拖这张图"）。
       也必须排在"空白处左键拉蓝框"之前，否则点线 = 清选区 + 拉选框。 */
    if (e.button === 0) {
      /* ① 拉线点：从节点边框上按下 → 起一条新线 */
      const dot = t.closest<HTMLElement>("[data-link-dot]");
      if (dot) {
        e.preventDefault();
        /* 新建：源端位置传 `null` = 自动。抓的那条边只决定橡皮筋起手方向，
           落定后两端都交给几何挑最短（用户要的"自动收敛到角对角"）。 */
        beginLink(e, "new", Number(dot.dataset.linkKey), dot.dataset.linkSide as LinkSide, null);
        return;
      }
      /* ② 改挂端点：选中线之后才出现的两个圆点，抓住哪一头就改哪一头 */
      const end = t.closest<HTMLElement>("[data-link-end]");
      if (end) {
        const L = linksRef.current.find((x) => x.lid === Number(end.dataset.lid));
        if (L) {
          e.preventDefault();
          const moving: "a" | "b" = end.dataset.linkEnd === "a" ? "a" : "b";
          /* 橡皮筋从**不动的那一端**出发；`selfKey` 记下"被抓端点原本挂在哪个节点"，
             用来区分"沿边滑锚点"和"拖到别的节点改挂"这两件事。 */
          const fixedIsB = moving === "a";
          beginLink(
            e,
            "reroute",
            fixedIsB ? L.bKey : L.aKey,
            fixedIsB ? L.bSide : L.aSide,
            fixedIsB ? L.bT : L.aT,
            { lid: L.lid, end: moving, selfKey: fixedIsB ? L.aKey : L.bKey }
          );
          return;
        }
      }
      /* ③ 线本体：点一下 = 选中（之后 Delete 或右键都能删） */
      const line = t.closest<HTMLElement>("[data-link]");
      if (line) {
        e.preventDefault();
        selectLink(Number(line.dataset.link));
        return;
      }
    }

    /* ---------------- 旋转区（AM-0014）：按下起手 ----------------
       指针落在**单张选中**的图片四角外侧的环形带里（`rotZoneCorner`，屏幕像素 12–30px
       且不在旋转后的框内）→ 起旋转手势，**不是**框选/拖图。
       必须排在"空白处左键拉蓝框"之前：旋转区在图**外**，`t.closest("[data-img]")` 是 null，
       晚一步这一下就被框选吃掉了。
       只认单张（`selRef.current.size === 1`）—— 多选/组不旋转（硬约束 4）；
       组框手柄在 `data-group-handle` 上、命中的是包围盒角，那时 size > 1，走不到这里。 */
    if (e.button === 0 && selRef.current.size === 1) {
      const key = selRef.current.values().next().value as number;
      const root = rootRef.current;
      const rr = root?.getBoundingClientRect();
      /* AM-0020：**便签（负 key）也能转**（以前这里写死 `key > 0`，只有图片能转）；
         但便签在**编辑态**（textarea 开着）时不算 —— 那一层的按下归输入框，
         而且编辑态本来就把手柄摘掉了（`.board-note.editing`）。 */
      const editing = key < 0 && !!elOf(key)?.classList.contains("editing");
      /* AM-0020 · DEF-1（P0 回退）：**压在手柄上的这一下永远归缩放，不归旋转。**
         默认单行便签只有 ~23px 高，它的缩放手柄（9×9，偏移 −4px）伸出右下角外侧那几个点
         距 `br` 只有 0–6px（被 [12,30] 排除），却距 **`tr` 23–28px —— 正好落进环带** →
         于是"拖手柄改字号"会被判成 `tr` 角的环区、起手旋转（QA 实测 `fs 16→16` +
         `rotate(-2.6deg)`）。手柄本来就长在框上、拖它就该缩放；图片的手柄虽然因为大
         从没踩到这条，但同一条口径不差分毫 —— 和 `grot` 的 `!ghandle` 是一回事。 */
      /* AM081-536：**标注工具开着时也不出旋转区**（`annOpen`）。hover 那侧早就判了 `!annOpen`
         （不亮 `rot-hot`），这侧若不判，就是"光标不亮却能转" —— 指针移到选区角外环带上按下
         照样起旋转，光标与手势各说各话（QA 实测单图 `rot 31.03→36.56`）。
         标注工具开着时，这里的按下只该归标注：`annTool === 'select'` 已在本函数开头放行到
         "拖图 / 框选"，旋转不在那份放行名单里（AC-5 互斥口径）。 */
      const rb = editing || handle || annOpen ? null : rotBoxOf(key);
      if (
        rb &&
        root &&
        rr &&
        rotZoneCorner(
          rb,
          rotRef.current.get(key) ?? 0,
          rr,
          vp.current,
          e.clientX,
          e.clientY
        ) != null
      ) {
        e.preventDefault();
        beginRotate(e, key, rb);
        return;
      }
    }

    /** 按 key 收集要一起动的成员。DOM 可能还没有（视口外的成员），照样进列表 */
    const buildMembers = (keys: number[]): DragMember[] => {
      const out: DragMember[] = [];
      for (const k of keys) {
        const raw = pos.current.get(k);
        if (!raw) continue;
        const el = elOf(k);
        const fs = k < 0 ? (notesRef.current.find((n) => n.nid === -k)?.fs || NOTE_FS_DEF) : 0;
        /* 便签的宽高跟着文字走：以 DOM 当前量为准，`pos` 里的可能是上一轮字号留下的 */
        const box =
          k < 0 && el?.offsetWidth ? { ...raw, w: el.offsetWidth, h: el.offsetHeight } : raw;
        out.push({ key: k, box, el, fs, rot0: rotRef.current.get(k) ?? 0 });
      }
      return out;
    };

    /* 组框右下角 = 整组等比缩放。必须排在单张判定前面：手柄压在成员上面 */
    if (ghandle && e.button === 0 && selRef.current.size > 1) {
      const members = buildMembers([...selRef.current]);
      /* AM-0022：`gsize` 的基准盒 = **选区帧的 box**（倾斜框），并记下它的基准角 `frameRot`：
         缩放位移要投到这个角度的局部轴上（B=0 时与 AM-0020 逐值相同）。 */
      const f = selFrame();
      if (members.length && f) {
        drag.current = {
          kind: "gsize",
          id: members[0].key,
          sx: e.clientX,
          sy: e.clientY,
          box: f.box,
          members,
          gbox: f.box,
          frameRot: f.rot,
          mask: 1,
        };
        rootRef.current?.classList.add("dragging-img");
        e.preventDefault();
        return;
      }
    }

    /* ---------------- 组旋转区（AM-0020）：多选/组选区绕包围盒中心转动 ----------------
       顺序：**拉线 > gsize（上面那段）> grot（这一段）> gmove（下面成员体）> 空白**。
       · 必须在 gsize **之后**：组框手柄就在包围盒角上，先让"缩放"问一遍（几何上手柄离角
         6px < `ROT_ZONE_IN`=12 本来就进不了环带，这是顺序上的双保险）；
       · 必须在成员体**之前**：环带在框**外**，`!cell && !noteEl` 保证"压在任何节点上"
         都不算组旋转 —— 旋转过的成员视觉上会凸出到未旋转包围盒外，压着它必须是"拖这个节点"；
       · `!ghandle`：组框手柄那一下归 gsize；
       · 标注工具开着 / 标注或关联线选中态：不出（互斥口径 AC-5）。
       · `!annOpen`（AM081-536）：上面这句注释原就写着"标注工具开着不出"，但条件里**漏了**
         这一项 —— 与 hover 侧 `!annOpen` 不同口径时，环带不亮光标、按下却照转整组
         （QA 实测 `30.53→31.03 / 0.53→1.03`）。hover 与按下是两个独立守卫，互斥开关必须
         两处都加。 */
    if (
      e.button === 0 &&
      selRef.current.size > 1 &&
      !annOpen &&
      !cell &&
      !noteEl &&
      !ghandle &&
      annSelRef.current == null &&
      linkSelRef.current == null
    ) {
      /* AM-0022：环带与起手都用**倾斜后的选区帧**（只换调用参数：`bboxOf`→`frame.box`、
         `0`→`frame.rot`；`rotZoneCorner` 本体一字不改，pitfalls #156）。 */
      const f = selFrame();
      const root = rootRef.current;
      const rr = root?.getBoundingClientRect();
      if (
        f &&
        root &&
        rr &&
        rotZoneCorner(f.box, f.rot, rr, vp.current, e.clientX, e.clientY) != null
      ) {
        const members = buildMembers([...selRef.current]);
        if (members.length) {
          e.preventDefault();
          beginGroupRotate(e, f.box, members, f.rot);
          return;
        }
      }
    }

    if ((noteEl || cell) && e.button === 0) {
      const key = noteEl ? -Number(noteEl.dataset.note) : Number(cell!.dataset.img);
      /* 互斥的**另一半**（QA Bug-1）：按下任何一个节点（含下面的 Ctrl/⌘ 加减选）都表示
         "用户现在关注的是节点"，必须把关联线的选中退掉。
         少了这一句就是：点线 → 点图片 → 线还亮着、两个端点圆点还在，看着像两样同时选中；
         而 `Delete` 是**固定优先级**（标注 → 线），此时按一下会静默删掉那条线 ——
         用户以为在选图片，实际丢了一条只能重画的关系。`selectLink(null)` 传 null 时只做
         `linkSelRef = null` + 清线态就 return，**不动节点选区**，所以放在 Ctrl 分支之前是安全的。 */
      selectLink(null);
      /* Ctrl / ⌘ = 加选减选（AM-0022 起与 Shift+单击共用 `toggleAddSelect`）。**这一下不启动拖动** ——
         想多选却手一抖把它拖走，是这类画布最常见的怨气来源。 */
      if (e.ctrlKey || e.metaKey) {
        toggleAddSelect(key);
        e.preventDefault();
        return;
      }
      /* 点中的东西已经在多选里 → 保持选区一起拖；否则选区换成它（或它所在的整组） */
      const keep = selRef.current.has(key) && selRef.current.size > 1;
      const next = keep ? selRef.current : withGroup([key]);
      if (!keep) {
        selRef.current = next;
        setSel(next);
      }
      if (cell && !noteEl) {
        /* 最近点的那张放到最顶层（需求原话：不需要 PS 那种层叠序，点谁谁在上面） */
        setTopId(Number(cell.dataset.img));
      }
      const members = buildMembers([...next]);
      if (!members.length) return;
      const group = members.length > 1;
      drag.current = {
        kind: group ? "gmove" : handle ? "size" : "move",
        id: key,
        sx: e.clientX,
        sy: e.clientY,
        box: at(key),
        members,
        note: key < 0,
        /* AM-0014：拖的是**哪一个角**（`data-handle` 的取值）。便签那只单手柄没有值 →
           `asCorner` 一律回落 `br` = 老行为（右下角 + 改字号）。 */
        corner: handle ? asCorner(handle.dataset.handle) : undefined,
        /* 恒为 1：拖图只认左键（上面的 `e.button === 0` 已经限定），收尾判断只需问
           "左键还在不在"。这里**不能**照 pan 那样写 `e.buttons` —— 中键+左键和弦时
           会记成 5，之后只松开左键（buttons=4）时 `4 & 5 = 4 ≠ 0`，"还在按着"，
           拖图状态就结束不了。pan 那处要覆盖中键/侧键，所以必须用 `e.buttons`。 */
        mask: 1,
      };
      rootRef.current?.classList.add("dragging-img");
      e.preventDefault();
      return;
    }
    /* 空白处按下（0.4.23 改手感，照 Adobe AI）：
       **左键 = 框选**，**中键按住拖 = 平移画布**。
       左键不再平移 —— 那块空白是"拉一个框把东西圈起来"的地方。 */
    if (e.button === 1) {
      /* 中键按下去 WebView2 会在指针处插一个"自动滚动"锚点（那个四向箭头），
         画布跟着它滚会和我们的平移打架 —— 主流做法是直接吃掉默认行为
         （仓库里 `Snip.tsx:537` 就是同一条惯例）。 */
      e.preventDefault();
      pan.current = {
        sx: e.clientX,
        sy: e.clientY,
        ox: vp.current.x,
        oy: vp.current.y,
        /* 按下那一刻的位掩码原样记下来：左键=1、中键=4，鼠标侧键是 8/16。
           以前写死 `e.button === 1 ? 4 : 1`，侧键起手会拿到 1 → 下一帧
           `buttons & 1` 为 0 就被判成"已松手"，光标闪一下。 */
        mask: e.buttons || 4,
      };
      rootRef.current?.classList.add("panning");
      /* `.panning` 的清除统一交给上面那个 effect 的 `settle`（mouseup / 丢事件 / 失焦
         三种收尾都经它），这里不再另挂一个 once 监听 —— 两条路清同一个状态容易不同步。 */
      return;
    }
    if (e.button === 0) {
      /* 框选：起点记在屏幕坐标里，命中判定时再换算回画布坐标。
         **加选改成 Ctrl/⌘**：Shift 已经被"拖窗口"占走（同 Adobe 系里 Shift 是加选，
         但这里窗口没有别的手势能挪，取舍在 owner 那边定了）。 */
      /* 拉框 = 选节点（QA Bug-1 的第二个入口）：同样要退掉线的选中，
         否则框完一片图，那条线还保持着选中态，`Delete` 会先删线。 */
      selectLink(null);
      marq.current = { sx: e.clientX, sy: e.clientY, add: e.ctrlKey || e.metaKey, active: false };
      if (!marq.current.add && selRef.current.size) {
        selRef.current = new Set();
        setSel(selRef.current);
      }
      const box = marqRef.current;
      if (box) {
        box.style.display = "block";
        box.style.left = `${e.clientX}px`;
        box.style.top = `${e.clientY}px`;
        box.style.width = "0px";
        box.style.height = "0px";
      }
      e.preventDefault();
      return;
    }
  };

  /* ---------------- 粘贴（Ctrl+V）：落盘截图目录 + 入库 + 打上这块板的标签 ---------------- */

  const pasting = useRef(false);

  const paste = useCallback(async () => {
    if (!boot) return;
    const snap = boot.snapshot;
    const coll = boot.coll;
    const tag = boot.tag;
    const shelf = boot.shelf;
    /* 按住 Ctrl+V 会连发 keydown：粘贴要读剪贴板 + 可能扫一遍截图目录，
       不加这道闸，一次长按就能给你粘出二十张一模一样的图。 */
    if (pasting.current) return;
    pasting.current = true;
    try {
      /* 0.8：分类板的热键粘贴**直接调 `am_shelf_paste(id)`**（`board_sink_of_key`
         不认识 `shelf:<id>`，不能走 `am_board_paste(tag)`）。旧 coll:/snap: 板按 id 兜底。 */
      const shelfId = shelf?.id ?? coll?.id ?? snap?.id;
      const it = shelfId != null ? await source.shelfPaste(shelfId) : await source.boardPaste(tag!);
      const root = rootRef.current;
      const W = root?.clientWidth ?? 1200;
      const H = root?.clientHeight ?? 800;
      const v = vp.current;
      /* 落在视口正中、屏幕上约占视口宽度三分之一 —— 粘完不用满画布找它。
         不放大超过原图像素（it.w 是原图宽），缩略图再放就糊。 */
      const aspect = it.w > 0 && it.h > 0 ? it.w / it.h : 4 / 3;
      const want = (W * 0.34) / v.k;
      const cap = it.w > 0 ? it.w : MAX_W;
      const w = Math.round(Math.min(MAX_W, cap, Math.max(MIN_W, want)));
      const h = Math.max(24, Math.round(w / aspect));
      const cx = (W / 2 - v.x) / v.k;
      const cy = (H / 2 - v.y) / v.k;
      pos.current.set(it.id, { x: Math.round(cx - w / 2), y: Math.round(cy - h / 2), w, h });
      const pPlace = remember(it.id);
      setItems((old) => (old.some((x) => x.id === it.id) ? old : [...old, it]));
      /* AM-0023：粘贴也是一步（`imgIn`：undo = 摘掉这块板的成员关系、redo = 加回来 + 摆位） */
      if (shelfId != null) {
        void recordAfter(pPlace, [
          {
            k: "imgIn",
            shelf: shelfId,
            ids: [it.id],
            tiles: [{ ...it }],
            boxes: [{ id: it.id, box: { ...pos.current.get(it.id)! } }],
          },
        ]);
      } else {
        void pPlace.catch(() => {});
      }
      setHint({
        text: snap
          ? t("board.paste_snap", { name: snap.name })
          : coll
            ? t("board.paste_coll", { name: coll.name })
            : t("board.paste_tag", { tag: tag ?? "" }),
        bad: false,
      });
    } catch (e) {
      setHint({ text: String(e), bad: true });
    } finally {
      pasting.current = false;
    }
  }, [boot, remember, recordAfter]);

  /* ---------------- 从外面拖文件进来（P2.8） ----------------
     走 WebView 的原生拖放事件（HTML5 drop 在 Tauri 里拿不到真实路径）。
     只收**已经在素材库里**的文件；不在库里的如实报出来（不静默丢）。 */
  const addPaths = useCallback(
    async (paths: string[]) => {
      if (!paths.length) return;
      try {
        const [items, bad] = await source.boardAddPaths(paths);
        if (items.length) {
          const root = rootRef.current;
          const W = root?.clientWidth ?? 1200;
          const H = root?.clientHeight ?? 800;
          const v = vp.current;
          const cx = (W / 2 - v.x) / v.k;
          const cy = (H / 2 - v.y) / v.k;
          /* 落到视口中心，一列往下排（多张时不会叠成一坨） */
          items.forEach((it, i) => {
            const aspect = it.w > 0 && it.h > 0 ? it.w / it.h : 4 / 3;
            const w = Math.round(Math.min(MAX_W, Math.max(MIN_W, CW)));
            const h = Math.max(24, Math.round(w / aspect));
            pos.current.set(it.id, {
              x: Math.round(cx - w / 2),
              y: Math.round(cy - h / 2 + i * (h + GAP)),
              w,
              h,
            });
          });
          setItems((old) => {
            const have = new Set(old.map((x) => x.id));
            return [...old, ...items.filter((x) => !have.has(x.id))];
          });
          const ps = items.map((it) => remember(it.id));
          /* AM-0023：一次拖进来的 N 张 = 一步（`imgIn`：undo 整批摘掉、redo 整批加回 + 摆位） */
          const shelfId = boot?.shelf?.id ?? boot?.coll?.id ?? boot?.snapshot?.id;
          if (shelfId != null) {
            void recordAfter(Promise.all(ps), [
              {
                k: "imgIn",
                shelf: shelfId,
                ids: items.map((it) => it.id),
                tiles: items.map((it) => ({ ...it })),
                boxes: items.map((it) => ({
                  id: it.id,
                  box: { ...(pos.current.get(it.id) ?? { x: 0, y: 0, w: CW, h: CW }) },
                })),
              },
            ]);
          } else {
            void Promise.all(ps).catch(() => {});
          }
          setHint({ text: t("board.add_paths_done", { n: items.length }), bad: false });
        }
        if (bad.length) {
          setHint({
            text:
              bad.length === 1
                ? bad[0]
                : t("board.add_paths_bad", { n: bad.length, first: bad[0] }),
            bad: true,
          });
        }
      } catch (e) {
        setHint({ text: String(e), bad: true });
      }
    },
    [remember, recordAfter, boot]
  );

  useEffect(() => {
    /* 浏览器预览没有原生拖放：没有 Tauri 运行时就直接跳过 */
    if (!(window as unknown as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__) return;
    let dead = false;
    let un: (() => void) | null = null;
    void import("@tauri-apps/api/webview")
      .then(({ getCurrentWebview }) =>
        getCurrentWebview()
          .onDragDropEvent((e) => {
            const p = e.payload;
            if (p.type === "over") rootRef.current?.classList.add("drop-hot");
            else if (p.type === "leave") rootRef.current?.classList.remove("drop-hot");
            else if (p.type === "drop") {
              rootRef.current?.classList.remove("drop-hot");
              /* 自己刚拖出去又拖回来的那趟不算「导入」：拖回来可能只是想放到
                 标签/分组上（App 的 am://drag-end 负责投放），不拦的话素材库
                 会凭空多一份导入记录。 */
              if (isOwnDrag(p.paths)) return;
              void addPaths(p.paths);
            }
          })
          .then((u) => {
            if (dead) u();
            else un = u;
          })
          .catch(() => {})
      )
      .catch(() => {});
    return () => {
      dead = true;
      un?.();
    };
  }, [addPaths]);

  /* ---------------- 截图 / 贴图交付到本板（AM-0003） ----------------

     板窗以前**没有任何后端事件订阅**（条目来自 boot 的一次性注入），所以"交付到一块
     已经开着的板"原本会让用户看到一个不动的画面 —— 得关板重开才见到新图。

     这里**只新增一个 effect**，摆位完全复用 `addPaths`（拖文件进来那条路：视口中心
     落位 + `remember` 记位置 + 一句提示），不新写任何摆位/手势/层级代码。

     必须按 `boot.label` 过滤：Tauri 2 的 `emit` 是广播口径，JS 侧默认监听一律收到
     （坑 #91 实测）—— 不过滤的话"加到板 A"会让板 B 也长出一张图（AC-11）。 */
  useEffect(() => {
    const label = boot?.label;
    if (!label) return;
    return onAppEvent<BoardAdded>("board://added", (e) => {
      if (!e || e.target !== label || !e.path) return;
      void addPaths([e.path]);
    });
  }, [boot?.label, addPaths]);

  /* ================================================================================
     AM-0023：板统一撤销 / 重做 —— 执行器（undo / redo 都从这里落回库里）

     · undo **倒序**把每条变更的 `before` 写回去，redo **顺序**写 `after`；
     · 写回**一律走既有写库接口**（不搞"内存里假装"）—— 否则关板重开就没了；
     · 条目是**可变**的：`applyChange` 会把重建出来的新 `nid` / 新 `lid` 回写进条目，
       所以"撤销删便签 → 重做删它"删的还是刚重建的那一张（AC-10）。
     ================================================================================ */

  /** 撤销/重做里**直接**写一条线（**不入栈**）：`lid = null` 新建，返回真 lid。
   *  不能走 UI 的 `commitLink` —— 它会再记一步，撤销就变成"撤销的撤销"了。 */
  const rawLinkPut = useCallback(
    async (board: string, lid: number | null, L: Omit<BoardLink, "lid">): Promise<number> => {
      const realLid = await source.boardLinkPut(
        board,
        lid,
        L.aKey,
        L.aSide,
        L.aT,
        L.bKey,
        L.bSide,
        L.bT
      );
      if (L.color) await source.boardLinkColor(board, realLid, L.color);
      const next =
        lid == null
          ? [...linksRef.current, { ...L, lid: realLid }]
          : linksRef.current.map((x) => (x.lid === lid ? { ...x, ...L, lid } : x));
      linksRef.current = next;
      setLinks(next);
      return realLid;
    },
    []
  );

  /** 撤销/重做里直接删一条线（**不入栈**） */
  const rawLinkDel = useCallback(async (board: string, lid: number): Promise<void> => {
    await source.boardLinkDel(board, lid);
    const next = linksRef.current.filter((L) => L.lid !== lid);
    linksRef.current = next;
    setLinks(next);
    if (linkSelRef.current === lid) {
      linkSelRef.current = null;
      setLinkSel(null);
    }
  }, []);

  /** 把**一条**变更写回去：`dir = "undo"` 写 `before` / `"redo"` 写 `after` */
  const applyChange = useCallback(
    async (ch: BChange, dir: "undo" | "redo"): Promise<void> => {
      const board = boot?.board;
      if (!board) return;
      switch (ch.k) {
        /* 位置 / 尺寸（含整理）：图片正 key 走 `board_place`，便签负 key 走 `board_note_put` */
        case "place":
        case "tidy": {
          const imgs: [number, number, number, number, number][] = [];
          for (const it of ch.items) {
            const b = dir === "undo" ? it.before : it.after;
            pos.current.set(it.key, { ...b });
            paintBox(canvasRef.current, it.key, b);
            syncLinksOf(it.key);
            if (it.key > 0) {
              imgs.push([it.key, Math.round(b.x), Math.round(b.y), Math.round(b.w), Math.round(b.h)]);
              continue;
            }
            const n = notesRef.current.find((x) => x.nid === -it.key);
            if (!n) continue;
            notesRef.current = notesRef.current.map((x) =>
              x.nid === -it.key
                ? { ...x, x: Math.round(b.x), y: Math.round(b.y), w: Math.round(b.w), h: Math.round(b.h) }
                : x
            );
            setNotes(notesRef.current);
            await source.boardNotePut(
              board,
              -it.key,
              Math.round(b.x),
              Math.round(b.y),
              Math.round(b.w),
              Math.round(b.h),
              n.text,
              { font: n.font, fs: n.fs, color: n.color, bold: n.bold, vert: n.vert }
            );
          }
          if (imgs.length) await source.boardPlace(board, imgs);
          return;
        }
        /* 旋转角（度） */
        case "rot": {
          const imgs: [number, number][] = [];
          for (const it of ch.items) {
            const r = dir === "undo" ? it.before : it.after;
            rotRef.current.set(it.key, r);
            rotSaved.current.set(it.key, r);
            const el = elByKey(canvasRef.current, it.key);
            if (el) el.style.transform = r ? `rotate(${r}deg)` : "";
            syncLinksOf(it.key);
            if (it.key > 0) {
              imgs.push([it.key, r]);
              continue;
            }
            const n = notesRef.current.find((x) => x.nid === -it.key);
            const b = pos.current.get(it.key);
            if (!n || !b) continue;
            notesRef.current = notesRef.current.map((x) =>
              x.nid === -it.key ? { ...x, rot: r } : x
            );
            setNotes(notesRef.current);
            await source.boardNotePut(
              board,
              -it.key,
              Math.round(b.x),
              Math.round(b.y),
              Math.round(b.w),
              Math.round(b.h),
              n.text,
              { font: n.font, fs: n.fs, color: n.color, bold: n.bold, vert: n.vert },
              r
            );
          }
          if (imgs.length) await source.boardRotPut(board, imgs);
          return;
        }
        /* 便签：文字 / 外观 / 位置尺寸 / 角度，整份写回 */
        case "note": {
          const s = dir === "undo" ? ch.before : ch.after;
          const cur = notesRef.current.find((n) => n.nid === ch.nid);
          if (!cur) return;
          notesRef.current = notesRef.current.map((n) =>
            n.nid === ch.nid
              ? {
                  ...n,
                  x: s.x,
                  y: s.y,
                  w: s.w,
                  h: s.h,
                  text: s.text,
                  font: s.font,
                  fs: s.fs,
                  color: s.color,
                  bold: s.bold,
                  vert: s.vert,
                  rot: s.rot,
                }
              : n
          );
          setNotes(notesRef.current);
          pos.current.set(-ch.nid, { x: s.x, y: s.y, w: s.w, h: s.h });
          rotRef.current.set(-ch.nid, s.rot);
          rotSaved.current.set(-ch.nid, s.rot);
          const el = elByKey(canvasRef.current, -ch.nid);
          if (el) {
            el.style.left = `${s.x}px`;
            el.style.top = `${s.y}px`;
            el.style.fontSize = `${s.fs > 0 ? s.fs : NOTE_FS_DEF}px`;
            el.style.fontFamily = fontCss(s.font);
            el.style.color = s.color;
            el.style.fontWeight = s.bold ? "700" : "400";
            el.style.transform = s.rot ? `rotate(${s.rot}deg)` : "";
          }
          syncLinksOf(-ch.nid);
          await source.boardNotePut(
            board,
            ch.nid,
            s.x,
            s.y,
            s.w,
            s.h,
            s.text,
            { font: s.font, fs: s.fs, color: s.color, bold: s.bold, vert: s.vert },
            s.rot
          );
          return;
        }
        /* 新建便签：undo = 删掉它 / redo = 重建（nid 会变 → 回写条目） */
        case "noteAdd": {
          if (dir === "undo") {
            if (!notesRef.current.some((n) => n.nid === ch.nid)) return;
            await source.boardNoteDel(board, ch.nid);
            notesRef.current = notesRef.current.filter((n) => n.nid !== ch.nid);
            setNotes(notesRef.current);
            pos.current.delete(-ch.nid);
            rotRef.current.delete(-ch.nid);
            rotSaved.current.delete(-ch.nid);
            setEditId((c) => (c === ch.nid ? null : c));
            setSel((old) => {
              if (!old.has(-ch.nid)) return old;
              const n = new Set(old);
              n.delete(-ch.nid);
              return n;
            });
            for (const L of linksRef.current.filter(
              (L) => L.aKey === -ch.nid || L.bKey === -ch.nid
            )) {
              await rawLinkDel(board, L.lid);
            }
            return;
          }
          const s = ch.note;
          const nid = await source.boardNotePut(
            board,
            null,
            s.x,
            s.y,
            s.w,
            s.h,
            s.text,
            { font: s.font, fs: s.fs, color: s.color, bold: s.bold, vert: s.vert },
            s.rot
          );
          notesRef.current = [...notesRef.current, { ...s, nid }];
          setNotes(notesRef.current);
          pos.current.set(-nid, { x: s.x, y: s.y, w: s.w, h: s.h });
          if (s.rot) rotRef.current.set(-nid, s.rot);
          rotSaved.current.set(-nid, s.rot);
          /* 回写：这一步之后说的"这张便签"就是新 nid 那一张 */
          ch.nid = nid;
          ch.note = { ...s, nid };
          return;
        }
        /* 删除便签：undo = 重建 + 线按新 nid 重指 / redo = 再删一次 */
        case "noteDel": {
          if (dir === "redo") {
            if (!notesRef.current.some((n) => n.nid === ch.nid)) return;
            await source.boardNoteDel(board, ch.nid);
            notesRef.current = notesRef.current.filter((n) => n.nid !== ch.nid);
            setNotes(notesRef.current);
            pos.current.delete(-ch.nid);
            rotRef.current.delete(-ch.nid);
            rotSaved.current.delete(-ch.nid);
            for (const L of linksRef.current.filter(
              (L) => L.aKey === -ch.nid || L.bKey === -ch.nid
            )) {
              await rawLinkDel(board, L.lid);
            }
            return;
          }
          const s = ch.note;
          const oldNid = ch.nid;
          const nid = await source.boardNotePut(
            board,
            null,
            s.x,
            s.y,
            s.w,
            s.h,
            s.text,
            { font: s.font, fs: s.fs, color: s.color, bold: s.bold, vert: s.vert },
            s.rot
          );
          notesRef.current = [...notesRef.current, { ...s, nid }];
          setNotes(notesRef.current);
          pos.current.set(-nid, { x: s.x, y: s.y, w: s.w, h: s.h });
          if (s.rot) rotRef.current.set(-nid, s.rot);
          rotSaved.current.set(-nid, s.rot);
          /* 挂在它身上的线要按**新 nid** 重落一遍 —— 否则线会指回一个不存在的
             `-旧 nid`，开板时被 `liveLinks` 全过滤掉（这就是 AC-10） */
          for (const L of ch.links) {
            const aKey = L.aKey === -oldNid ? -nid : L.aKey;
            const bKey = L.bKey === -oldNid ? -nid : L.bKey;
            if (aKey === bKey) continue;
            await rawLinkPut(board, null, {
              aKey,
              aSide: L.aSide,
              aT: L.aT,
              bKey,
              bSide: L.bSide,
              bT: L.bT,
              color: L.color,
            });
          }
          ch.nid = nid;
          ch.note = { ...s, nid };
          return;
        }
        /* 图片移出板：undo = 加回成员关系 + 摆位 + 线重挂 / redo = 再摘一次 */
        case "imgOut": {
          if (!ch.shelf) return;
          const want = new Set(ch.tiles.map((it) => it.id));
          if (dir === "undo") {
            await source.shelfItemsAdd(ch.shelf, [...want]);
            if (ch.boxes.length) {
              await source.boardPlace(
                board,
                ch.boxes.map(({ id, box }) => [
                  id,
                  Math.round(box.x),
                  Math.round(box.y),
                  Math.round(box.w),
                  Math.round(box.h),
                ])
              );
            }
            for (const { id, box } of ch.boxes) pos.current.set(id, { ...box });
            setItems((cur) => {
              const have = new Set(cur.map((it) => it.id));
              return [...cur, ...ch.tiles.filter((it) => !have.has(it.id))];
            });
            for (const L of ch.links) {
              await rawLinkPut(board, null, {
                aKey: L.aKey,
                aSide: L.aSide,
                aT: L.aT,
                bKey: L.bKey,
                bSide: L.bSide,
                bT: L.bT,
                color: L.color,
              });
            }
            return;
          }
          await source.shelfItemsRemove(ch.shelf, [...want]);
          setItems((cur) => cur.filter((it) => !want.has(it.id)));
          for (const id of want) pos.current.delete(id);
          for (const L of linksRef.current.filter((x) => want.has(x.aKey) || want.has(x.bKey))) {
            await rawLinkDel(board, L.lid);
          }
          return;
        }
        /* 图片加入板（粘贴 / 拖入）：undo = 摘掉成员关系 / redo = 加回来 + 摆位 */
        case "imgIn": {
          if (!ch.shelf) return;
          const want = new Set(ch.ids);
          if (dir === "undo") {
            await source.shelfItemsRemove(ch.shelf, ch.ids);
            setItems((cur) => cur.filter((it) => !want.has(it.id)));
            for (const id of want) pos.current.delete(id);
            for (const L of linksRef.current.filter(
              (x) => want.has(x.aKey) || want.has(x.bKey)
            )) {
              await rawLinkDel(board, L.lid);
            }
            return;
          }
          await source.shelfItemsAdd(ch.shelf, ch.ids);
          if (ch.boxes.length) {
            await source.boardPlace(
              board,
              ch.boxes.map(({ id, box }) => [
                id,
                Math.round(box.x),
                Math.round(box.y),
                Math.round(box.w),
                Math.round(box.h),
              ])
            );
          }
          for (const { id, box } of ch.boxes) pos.current.set(id, { ...box });
          setItems((cur) => {
            const have = new Set(cur.map((it) => it.id));
            return [...cur, ...ch.tiles.filter((it) => !have.has(it.id))];
          });
          return;
        }
        /* 关联线：新建 / 删除 / 改挂 / 改色（`null` = 那一边没有这条线） */
        case "link": {
          const want = dir === "undo" ? ch.before : ch.after;
          const cur = linksRef.current.find((L) => L.lid === ch.lid) ?? null;
          if (!want) {
            if (cur) await rawLinkDel(board, cur.lid);
            return;
          }
          if (cur) {
            await rawLinkPut(board, cur.lid, {
              aKey: want.aKey,
              aSide: want.aSide,
              aT: want.aT,
              bKey: want.bKey,
              bSide: want.bSide,
              bT: want.bT,
              color: want.color,
            });
            return;
          }
          /* 线已经没了（之前被撤销/重做删掉了）：重建一条，**新 lid 回写进条目** */
          const realLid = await rawLinkPut(board, null, {
            aKey: want.aKey,
            aSide: want.aSide,
            aT: want.aT,
            bKey: want.bKey,
            bSide: want.bSide,
            bT: want.bT,
            color: want.color,
          });
          ch.lid = realLid;
          return;
        }
        /* 打组 / 解组：按**目标组号**归堆（`0` = 解组） */
        case "grp": {
          const list = dir === "undo" ? ch.before : ch.after;
          const byG = new Map<number, number[]>();
          for (const [k, g] of list) {
            const arr = byG.get(g);
            if (arr) arr.push(k);
            else byG.set(g, [k]);
          }
          for (const [g, keys] of byG) {
            if (!keys.length) continue;
            await source.boardGroup(board, keys, g);
            setGrpMap((old) => {
              const m = new Map(old);
              for (const k of keys) {
                if (g) m.set(k, g);
                else m.delete(k);
              }
              return m;
            });
          }
          return;
        }
        /* 标注：整份图层数组的回放（沿用既有 `annApplySnapshot` 的口径） */
        case "ann": {
          await annApplySnapshot(dir === "undo" ? ch.before : ch.after);
          /* 补回来的层拿的是**新 aid** —— 把回写后的现状记进条目，
             下一次反着走才不会指着一个已经不存在的 aid */
          const now = annLayersRef.current.map((l) => ({ ...l }));
          if (dir === "undo") ch.before = now;
          else ch.after = now;
          return;
        }
      }
    },
    [boot?.board, annApplySnapshot, rawLinkPut, rawLinkDel, syncLinksOf]
  );

  /** 走完一步：undo **倒序**写 `before`、redo **正序**写 `after`（不是随机顺序：
   *  后面那条变更可能依赖前面那条留下的行） */
  const applyStep = useCallback(
    async (st: BStep, dir: "undo" | "redo"): Promise<void> => {
      const list = dir === "undo" ? [...st.changes].reverse() : st.changes;
      for (const ch of list) await applyChange(ch, dir);
    },
    [applyChange]
  );

  /** `Ctrl+Z` / 工具条撤销：弹一步、**倒序**写回。空栈**静默**（不写库、不报红）。 */
  const undoStep = useCallback(async () => {
    if (undoBusy.current) return;
    const st = undoStack.current.pop();
    if (!st) return;
    undoBusy.current = true;
    try {
      await applyStep(st, "undo");
      redoStack.current.push(st);
      setHint({ text: t("board.undo_ok"), bad: false });
    } catch (e) {
      /* 写库失败：这一步还回撤销栈（下次还能再试），如实报红 */
      undoStack.current.push(st);
      setHint({ text: String(e), bad: true });
    } finally {
      undoBusy.current = false;
      setUndoVer((v) => v + 1);
    }
  }, [applyStep, t]);

  /** `Ctrl+Shift+Z` / 工具条重做：**正序**写回 `after`，再压回撤销栈（同样按上限截断） */
  const redoStep = useCallback(async () => {
    if (undoBusy.current) return;
    const st = redoStack.current.pop();
    if (!st) return;
    undoBusy.current = true;
    try {
      await applyStep(st, "redo");
      const s = undoStack.current;
      s.push(st);
      const lim = Math.max(1, undoLimit.current);
      if (s.length > lim) s.splice(0, s.length - lim);
      setHint({ text: t("board.redo_ok"), bad: false });
    } catch (e) {
      redoStack.current.push(st);
      setHint({ text: String(e), bad: true });
    } finally {
      undoBusy.current = false;
      setUndoVer((v) => v + 1);
    }
  }, [applyStep, t]);

  /* AM-0023：撤销深度跟着**主窗设置**走（`prefs.undoSteps` 存在 `ui-prefs.json`，
     板窗读不到主窗的 localStorage，只能经 `am_ui_prefs_get` 读）。
     挂载读一次 + 每 2 秒对一次 —— 用户改完设置不用重开板。 */
  useEffect(() => {
    let dead = false;
    const pull = () => {
      void source
        .uiPrefsGet()
        .then((p) => {
          if (!dead) undoLimit.current = clampSteps(p.undoSteps);
        })
        .catch(() => {});
    };
    pull();
    const timer = window.setInterval(pull, 2000);
    return () => {
      dead = true;
      window.clearInterval(timer);
    };
  }, []);

  /* ---------------- 键盘 ---------------- */

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      /* 正在便签里打字：全局快捷键一律让路。
         否则 Ctrl+V 会被当成"粘贴剪贴板图片"，一按就往板里塞一张截图。
         注意 target 不一定是元素（事件可能落在 window 上，比如程序化派发），
         所以先判类型再用 `closest` —— 直接 `e.target.closest` 会 TypeError。 */
      const tgt = e.target instanceof HTMLElement ? e.target : null;
      if (tgt && tgt.closest("textarea, input")) return;
      const mod = e.ctrlKey || e.metaKey;
      /* Ctrl+V = 把剪贴板里的图**变成这个标签下的一张素材**：
         存进 `程序目录\screenshots` → 入库 → 打上这块板的标签 → 贴到视口正中。
         复制走的是原文件（下面 Ctrl+C），所以粘进来的永远是源文件，不是缩略图。 */
      if (mod && e.key.toLowerCase() === "v") {
        e.preventDefault();
        if (!e.repeat) void paste();
        return;
      }
      /* Ctrl+C = 复制**指针下那张的原文件**（CF_HDROP）。
         板上看到的永远是缩略图，但所有"复制 / 打开 / 定位"一律落到源文件 ——
         缩略图只是用来看的，不许当成结果交出去。 */
      if (mod && e.key.toLowerCase() === "c") {
        const it = active != null ? items.find((x) => x.id === active) : null;
        if (it) {
          e.preventDefault();
          void source.peekCopyFile([it.path]).catch(() => {});
        }
        return;
      }
      /* Ctrl+G / Ctrl+Shift+G = 打组 / 解组（0.4.17）。组内成员一起移动、一起缩放 */
      if (mod && (e.key === "g" || e.key === "G")) {
        e.preventDefault();
        if (!e.repeat) void (e.shiftKey ? doUngroup() : doGroup());
        return;
      }
      /* Ctrl+Z / Ctrl+Shift+Z：**一套栈**（AM-0023）。
         以前工具条开着走标注自己的快照栈、关着走板的删除栈 —— 同一个键两套语义，
         用户按下去根本不知道撤了哪一样。现在标注的每一步也进这个统一栈，
         所以这里**不再有 `annOpen` 特例**了。长按（`e.repeat`）只走一步。 */
      if (mod && e.key.toLowerCase() === "z") {
        e.preventDefault();
        if (!e.repeat) void (e.shiftKey ? redoStep() : undoStep());
        return;
      }
      /* Delete / Backspace = 删掉选中的那层标注 */
      if (annSelRef.current != null && (e.key === "Delete" || e.key === "Backspace")) {
        e.preventDefault();
        if (!e.repeat) annRemove(annSelRef.current);
        return;
      }
      /* Delete / Backspace = 删掉选中的那条关联线（三种删法的第 ① 种）。
         放在标注之后：两套选中在 `selectLink` / 点击时互斥，谁也不会同时为真。 */
      if (linkSelRef.current != null && (e.key === "Delete" || e.key === "Backspace")) {
        e.preventDefault();
        if (!e.repeat) delLink(linkSelRef.current);
        return;
      }
      /* Delete / Backspace = 删掉选中的图片 / 文字框（owner 2026-12-05）。
         排在标注与线之后：那两套选中与节点选区互斥，不会同时为真。
         图片是"移出这块板"而不是删文件 —— 见 `removeImages`。 */
      if ((e.key === "Delete" || e.key === "Backspace") && selRef.current.size > 0) {
        e.preventDefault();
        if (!e.repeat) deleteSelected();
        return;
      }
      if (e.key === "Escape") {
        /* 落点模式最先退：它是最外层的一次性手势，退掉之后下面各层（菜单/标注/选区/关板）
           按原顺序继续接力。 */
        if (noteTool) {
          setNoteTool(false);
          return;
        }
        if (menu) {
          setMenu(null);
          return;
        }
        /* 标注的三层退让：先退文字输入，再退图层选中，最后才关工具条 */
        if (annTextAt) {
          setAnnTextAt(null);
          return;
        }
        if (annSelRef.current != null) {
          annSelRef.current = null;
          setAnnSel(null);
          return;
        }
        /* 关联线的选中紧跟着标注退：它比「选区」更临时 ——
           放在选区之后的话，用户按 Esc 会先看到整片选区消失，以为线根本没选上。 */
        if (linkSelRef.current != null) {
          linkSelRef.current = null;
          setLinkSel(null);
          return;
        }
        if (annOpen) {
          setAnnOpen(false);
          setAnnPalette(false);
          return;
        }
        /* 有选区先清选区：Esc 的第一层语义是"取消选择"，第二层才是关板 */
        if (selRef.current.size) {
          selRef.current = new Set();
          setSel(selRef.current);
          return;
        }
        void source.boardClose();
        return;
      }
      if (e.key === "f" || e.key === "F") fit();
      if (e.key === "0") reset100();
      /* L = 开合左侧图层面板 */
      if ((e.key === "l" || e.key === "L") && !mod && !e.altKey) {
        e.preventDefault();
        setLayersOpen((v) => !v);
      }
      /* T = 开合文字落点模式（和顶栏那枚「文字」按钮同一条路）：armed 之后再在画布点才落字；
         编辑态（editId 在）不抢 —— 那时 T 属于输入本身。 */
      if ((e.key === "t" || e.key === "T") && !mod && !e.altKey) {
        e.preventDefault();
        if (!e.repeat && editId == null) setNoteTool((v) => !v);
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [
    fit,
    menu,
    reset100,
    active,
    items,
    paste,
    noteTool,
    editId,
    doGroup,
    doUngroup,
    annOpen,
    annTextAt,
    annRemove,
    delLink,
    deleteSelected,
    undoStep,
    redoStep,
  ]);

  /* ---------------- 菜单 ---------------- */

  /** 选区相关的菜单项（打组 / 解组）：多选或选中的是组时才出现 */
  const groupMenu = (): CtxItem[] => {
    const out: CtxItem[] = [];
    if (sel.size > 1) {
      out.push({
        label: t("board.menu_group", { n: sel.size }),
        icon: "grid",
        shortcut: "Ctrl+G",
        action: () => void doGroup(),
      });
    }
    if ([...sel].some((k) => grpMap.get(k))) {
      out.push({
        label: t("board.menu_ungroup"),
        icon: "grid",
        shortcut: "Ctrl+Shift+G",
        action: () => void doUngroup(),
      });
    }
    return out.length ? [...out, { kind: "separator" }] : [];
  };

  const menuItems: CtxItem[] = useMemo(() => {
    /* 关联线的菜单（必须先判）：删线（三种删法里的第 ② 种）+ 恢复自动最短连接。
       标题用 `board.link_menu_title`，别跟标注/便签混在一起。 */
    if (menu?.link != null) {
      const lid = menu.link;
      const L = links.find((x) => x.lid === lid);
      /* 两端都已经是自动的，就没有"恢复"可做 —— 置灰而不是藏起来：
         藏起来会让用户以为这个能力不存在。 */
      const isAuto = L != null && L.aT == null && L.bT == null;
      return [
        { kind: "heading", label: t("board.link_menu_title") },
        /* AM-0014：线色色块行。第一块是「默认」（`""` → 走 `var(--accent)`，预览色也写 CSS 变量
           —— 色块跟着主题换，不写死值）。点一下立刻变色 + 落库（`setLinkColor` 里是乐观更新 +
           失败回滚）。标签复用既有的 `board.ann.color`（"颜色"），不为这一处新增 i18n key。 */
        {
          kind: "swatches",
          label: t("board.ann.color"),
          value: L?.color ?? "",
          options: LINK_PALETTE,
          pick: (color: string) => setLinkColor(lid, color),
        },
        { kind: "separator" },
        {
          label: t("board.link_menu_auto"),
          icon: "link",
          disabled: isAuto,
          action: () => resetLinkAuto(lid),
        },
        {
          label: t("board.link_menu_del"),
          icon: "trash",
          danger: true,
          action: () => delLink(lid),
        },
      ];
    }
    /* 标注层的菜单：调层级 / 删掉（右键画布上那一层，或图层面板里那一行） */
    if (menu?.ann != null) {
      const aid = menu.ann;
      const l = annLayers.find((x) => x.aid === aid);
      return [
        {
          kind: "heading",
          label: l ? tr(annKindKey(l.kind)) : tr("board.ann.section"),
        },
        { label: tr("board.ann.menu_up"), icon: "sort", action: () => annMoveZ(aid, 1) },
        { label: tr("board.ann.menu_down"), icon: "sort", action: () => annMoveZ(aid, -1) },
        { kind: "separator" },
        {
          label: tr("board.ann.menu_del"),
          icon: "trash",
          danger: true,
          action: () => annRemove(aid),
        },
      ];
    }
    /* 便签的菜单只有两件事：改字、删掉 */
    if (menu?.note != null) {
      const nid = menu.note;
      return [
        {
          label: t("board.menu_edit_note"),
          icon: "file",
          action: () => setEditId(nid),
        },
        { kind: "separator" },
        {
          label: t("board.menu_del_note"),
          icon: "trash",
          danger: true,
          action: () => delNote(nid),
        },
      ];
    }
    const id = menu?.id ?? null;
    const it = id != null ? items.find((x) => x.id === id) : null;
    if (!it) {
      return [
        ...groupMenu(),
        {
          label: t("board.menu_add_note"),
          icon: "file",
          shortcut: "T",
          /* 和顶栏「文字」同一语义：进入落点模式（不直接放视口中心），下一次画布点击才落字 */
          action: () => setNoteTool(true),
        },
        {
          label: t("board.menu_tidy"),
          icon: "grid",
          action: tidy,
        },
        /* 「标注工具」= owner 要的那条入口：右键打开截图那套工具条（再点一次收起） */
        {
          label: annOpen ? tr("board.ann.close") : tr("board.ann.open"),
          icon: "sliders",
          action: () => {
            setAnnOpen((v) => !v);
            setAnnPalette(false);
          },
        },
        { kind: "separator" },
        {
          label: t("board.menu_drag_hint"),
          icon: "import",
          action: () => setHint({ text: t("board.menu_drag_bubble"), bad: false }),
        },
        {
          label: t("board.menu_paste"),
          icon: "copy",
          shortcut: "Ctrl+V",
          action: () => void paste(),
        },
        { kind: "separator" },
        { label: t("board.menu_fit"), icon: "expand", shortcut: "F", action: fit },
        { label: t("board.menu_reset"), icon: "search", shortcut: "0", action: reset100 },
        { kind: "separator" },
        { label: t("board.menu_close"), icon: "close", shortcut: "Esc", danger: true, action: () => void source.boardClose() },
      ];
    }
    return [
      {
        label: t("board.menu_open_default"),
        icon: "file",
        action: () => void source.openDefault(it.path).catch(() => {}),
      },
      {
        label: t("board.menu_open_peek"),
        icon: "expand",
        action: () => void source.peekOpen([it.id], 0).catch(() => {}),
      },
      {
        label: t("board.menu_copy_file"),
        icon: "copy",
        shortcut: "Ctrl+C",
        action: () => void source.peekCopyFile([it.path]).catch(() => {}),
      },
      {
        label: t("board.menu_save_as"),
        icon: "file",
        action: () => void source.saveAs(it.path, it.name).catch((e) => setHint({ text: String(e), bad: true })),
      },
      {
        label: t("board.menu_reveal"),
        icon: "reveal",
        action: () => void source.reveal(it.path).catch(() => {}),
      },
      { kind: "separator" },
      /* 从这块板移除（= 摘标签，**文件不动**）。和 Delete 键同一个实现，
         右键这条只是给"不知道可以按 Delete"的人一个入口 —— 删除类操作
         在右键菜单里缺席会让人以为这软件不支持删。 */
      {
        label: t("board.menu_remove_asset"),
        icon: "trash",
        danger: true,
        action: () => removeImages([it.id]),
      },
      { kind: "separator" },
      /* 图上的右键也给这条入口：用户大多是先在图上点右键 */
      {
        label: annOpen ? tr("board.ann.close") : tr("board.ann.open"),
        icon: "sliders",
        action: () => {
          setAnnOpen((v) => !v);
          setAnnPalette(false);
        },
      },
      { kind: "separator" },
      { label: t("board.menu_fit"), icon: "expand", shortcut: "F", action: fit },
      { label: t("board.menu_reset"), icon: "search", shortcut: "0", action: reset100 },
      { kind: "separator" },
      { label: t("board.menu_close"), icon: "close", shortcut: "Esc", danger: true, action: () => void source.boardClose() },
    ];
  }, [
    menu,
    items,
    notes,
    fit,
    reset100,
    paste,
    tidy,
    delNote,
    sel,
    grpMap,
    doGroup,
    doUngroup,
    annOpen,
    annLayers,
    annMoveZ,
    annRemove,
    delLink,
    /* 菜单里"恢复自动最短连接"的置灰状态要跟着线走：拖过端点后必须立刻可点 */
    links,
    resetLinkAuto,
    removeImages,
    /* AM-0014：色块行要用它落库 */
    setLinkColor,
  ]);

  if (!boot) {
    return <div className="board-miss">{t("board.missing_all")}</div>;
  }

  const shown = items.filter((it) => vis.has(it.id));
  /* 关联线只画"两端都还在这块板上"的那些（AC-07：删掉节点后不许留悬空线）。
     **成员判定用 `items`，几何取盒才用 `pos` —— 这两件事必须分开**。三种集合各不是一回事：
       · `items`（boot 注入 + 粘贴/加入时追加）= **这块板的成员集** → 判成员只认它；
       · `shown = items.filter(vis.has)`（= 视口内的子集）→ **不能用**：图片滚出视口时
         整条线会跟着消失，平移画布时线一段段闪掉再闪回来（`MARGIN=600` 只是把闪的位置
         挪到看不见处，不是解决）；
       · `pos` = `boardLayout` 全量回灌，**含摘掉 tag 的历史 gid** → **更不能用来判成员**：
         两端都能在 `pos` 里查到盒子、而那张图根本不在板上，画出来就是"通向画布原点的
         鬼线"（`at()` 对未知 key 还会兜底成 {0,0,CW,CW}）。
     便签不做虚拟化，`notes` 就是全部便签。改动这一段前请先把上面三条读完。 */
  const nodeKeySet = new Set<number>([...items.map((i) => i.id), ...notes.map((n) => -n.nid)]);
  const liveLinks = links.filter((L) => nodeKeySet.has(L.aKey) && nodeKeySet.has(L.bKey));
  /* AM-0014：这块板上**实际出现的自选线色**（去重、按首次出现顺序）。
     箭头是 `<defs>` 里固定 `fill` 的 `<marker>`，没法跟着 `stroke` 走 —— 所以每种自选色
     各生成一个 marker。id 用**下标**而不是色值：色值带 `#`，塞进 id 会把 `url(#…)` 弄坏。 */
  const linkColors: string[] = [];
  for (const L of liveLinks) {
    if (L.color && !linkColors.includes(L.color)) linkColors.push(L.color);
  }
  /** 这条线的箭头 marker：`--link-hot-*` 高亮优先 → 自选色 → 默认强调色 */
  const linkArrow = (L: BoardLink, hot: number | undefined): string => {
    if (hot) return `url(#am-link-arrow-h${hot})`;
    const i = L.color ? linkColors.indexOf(L.color) : -1;
    return i >= 0 ? `url(#am-link-arrow-c${i})` : "url(#am-link-arrow)";
  };
  /* SVG 的视口 = 这些线的包围盒（详见 `linkBoxOf` 上的说明：交互内容必须落在真实视口里） */
  const lbox = linkBoxOf(liveLinks);
  /* **反向入边高亮**：只亮"指向当前选中节点"的线 —— `bKey` 是箭头那一端，所以命中 `bKey`
     恰好等于"另外的元素连过来的"。反向的（这个节点连出去的，`aKey` 命中）不亮，
     这就是用户要的"单方向"。
     多条入边用不同颜色区分（同一节点自己的入边按 lid 升序取色，重开板颜色不会乱跳）。
     不用 `useMemo`：只是一次 O(线数) 遍历，比多一个 hook 的依赖维护更划算。 */
  const hotIn = new Map<number, number>();
  if (sel.size > 0) {
    let n = 0;
    for (const L of liveLinks) {
      if (sel.has(L.bKey)) {
        hotIn.set(L.lid, (n % HOT_COLORS) + 1);
        n += 1;
      }
    }
  }
  /** 图层面板的行：**图片 + 文字**，按画布上的视觉顺序（先上后下、同一行从左到右）排。
   *  以前只列图片 —— 文字便签在板上却不在图层里，找起来只能靠眼睛扫画布。 */
  const layerRows = useMemo(() => {
    type Row = { key: number; y: number; x: number; img?: BoardItem; note?: BoardNote };
    const rows: Row[] = [];
    for (const it of items) {
      const b = pos.current.get(it.id) ?? boxById.get(it.id);
      rows.push({ key: it.id, y: b?.y ?? 0, x: b?.x ?? 0, img: it });
    }
    for (const n of notes) {
      const b = pos.current.get(-n.nid) ?? { x: n.x, y: n.y };
      rows.push({ key: -n.nid, y: b.y, x: b.x, note: n });
    }
    rows.sort((a, b) => Math.round(a.y / 80) - Math.round(b.y / 80) || a.x - b.x);
    return rows;
    /* `layersOpen` 进依赖：重新打开面板时按当前位置重排一次 */
  }, [items, notes, boxById, layersOpen]);

  /* ---------------- 图层组（0.7.0） ----------------

     owner 原话：「打组会在图层中加入一个组，并且将选中的东西放进这个组文件夹里，
     类似 PS 的图层组」。数据模型**没有改**：组号仍然是 `board_items.grp` / `board_notes.grp`
     上的一个整数（同值即同组），这里只是在**渲染层**把它折成"一个文件夹 + 缩进的成员"。

     为什么不做嵌套：组号是单层整数，嵌套要再加一张父子表 + 迁移 + 拖拽重排，
     而用户要的"像 PS 那样有个组文件夹"用单层就完全成立（PS 里绝大多数组也是单层的）。
     折起来的时候**整组消失**（成员不单独出现），展开才逐行列出 —— 和 PS 一致。 */
  type LayerRow = (typeof layerRows)[number];
  const layerNodes = useMemo(() => {
    type Node = { g: number; members: LayerRow[] } | { row: LayerRow };
    const out: Node[] = [];
    const done = new Set<number>();
    for (const r of layerRows) {
      const g = grpMap.get(r.key) ?? 0;
      if (!g) {
        out.push({ row: r });
        continue;
      }
      if (done.has(g)) continue;
      done.add(g);
      out.push({ g, members: layerRows.filter((x) => grpMap.get(x.key) === g) });
    }
    return out;
  }, [layerRows, grpMap]);
  /** 组号 → 显示序号（「图层组 1」「图层组 2」）。按组号升序编号，重开板不变 */
  const grpNo = useMemo(() => {
    const ids = [...new Set(grpMap.values())].filter((g) => g > 0).sort((a, b) => a - b);
    return new Map(ids.map((g, i) => [g, i + 1]));
  }, [grpMap]);
  /** 收起的组（默认全展开）。收起只是不画成员行，画布上的图一张不少 */
  const [grpFold, setGrpFold] = useState<Set<number>>(new Set());
  /* 标注行：最上层排最前（PS 惯例），和画布的绘制顺序正好相反 */
  const annRows = useMemo(
    () => [...annLayers].sort((a, b) => b.z - a.z || b.aid - a.aid),
    [annLayers]
  );
  /* 「矩形 1」「文字 2」：同类按**创建顺序**编号（只由 aid 决定，所以重开板编号不变） */
  const annName = useMemo(() => {
    const out = new Map<number, string>();
    const cnt = new Map<string, number>();
    for (const l of [...annLayers].sort((a, b) => a.aid - b.aid)) {
      const n = (cnt.get(l.kind) ?? 0) + 1;
      cnt.set(l.kind, n);
      out.set(l.aid, `${tr(annKindKey(l.kind))} ${n}`);
    }
    return out;
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [annLayers]);
  /* 选区帧（AM-0022）：多选/选中组时显示，**框跟选区旋转角倾斜**（box + 基准角 B）。
     拖动中由 `syncSelBox` 直接改 DOM；整组旋转拖动中框**冻结**在起手位置、只由 `onMove`
     改它的 `transform`（松手时 `settle` 里 `syncSelBox()` 一次收紧）。 */
  const selBox: Frame | null = (() => {
    if (sel.size <= 1) return null;
    const d = drag.current;
    if (d?.kind === "grot") return { box: d.box, rot: d.frameRot ?? 0 };
    const ms = memberBoxes(sel);
    return ms.length ? selFrameOf(ms, groupBaseAngle(ms)) : null;
  })();
  /* 底部字体工具条作用的那张便签：正在编辑的那张优先，否则选区里只有一张便签时 */
  const lookNote = (() => {
    if (editId != null) return notes.find((n) => n.nid === editId) ?? null;
    if (sel.size !== 1) return null;
    const k = [...sel][0];
    return k < 0 ? (notes.find((n) => n.nid === -k) ?? null) : null;
  })();
  /* 本机字体里剔掉"常用"那几款：下拉里不该出现两遍同一个字体 */
  const extraFonts = useMemo(() => sysFonts.filter((f) => !COMMON_FONT_VALS.has(f)), [sysFonts]);
  /* 便签上的字体名可能不在上面任何一组里（别的机器设的 / 字体后来卸了）——
     不补一条 option 的话，下拉会显示空白，看起来像"字体丢了" */
  const strayFont =
    lookNote?.font && !COMMON_FONT_VALS.has(lookNote.font) && !extraFonts.includes(lookNote.font)
      ? lookNote.font
      : "";
  /* 字体族名 → 显示名：内置的几家走译文，本机枚举出来的直接显示族名 */
  const fontLabel = (v: string) => {
    const key = FONTS.find(([f]) => f === v)?.[1];
    return key ? t(key) : v;
  };
  /* 字体搜索：常用排在前面，本机的全部字体跟在后面（每行用自己的字体渲染自己名字） */
  const fontHits = useMemo(() => {
    const q = fontQ.trim().toLowerCase();
    const common: { v: string; label: string }[] = [
      { v: "", label: t("board.font_default") },
      ...FONTS.filter(([v]) => v).map(([v, key]) => ({ v, label: key ? t(key) : v })),
    ];
    const hitC = q
      ? common.filter((o) => o.label.toLowerCase().includes(q) || o.v.toLowerCase().includes(q))
      : common;
    const all = extraFonts.map((f) => ({ v: f, label: f }));
    const hitA = q ? all.filter((o) => o.label.toLowerCase().includes(q)) : all;
    return { common: hitC, all: hitA };
  }, [fontQ, extraFonts]);

  /* 栈住在 ref 里，改它不会重渲染；`undoVer` 就是"栈变过"的信号，
     拿它当缓存键算一次可用态（按钮的禁用样式靠这个） */
  const canUndo = useMemo(() => undoStack.current.length > 0, [undoVer]);
  const canRedo = useMemo(() => redoStack.current.length > 0, [undoVer]);

  /** 粗细 / 字号步进。文字和序号工具下这个数就是字号（和截图工具条同一套语义） */
  const annStepW = (dir: number, big: boolean) => {
    if (annTool === "text" || annTool === "badge") {
      setAnnFont((v) =>
        Math.min(ANN_FONT_MAX, Math.max(ANN_FONT_MIN, Math.round(v + dir * (big ? 4 : 1))))
      );
    } else {
      setAnnWeight((v) =>
        Math.min(ANN_W_MAX, Math.max(ANN_W_MIN, Math.round((v + dir * (big ? 1 : 0.5)) * 10) / 10))
      );
    }
  };
  const annTexty = annTool === "text" || annTool === "badge";
  /** 工具条上那个读数：线宽还是字号，看当前工具 */
  const annValue = annTexty ? annFont : annWeight;

  /* 粗细/字号支持滚轮（owner 2026-11-23，和截图工具条同一手感）。
     必须原生非 passive 挂：React 的 onWheel 在 WebView2 上是 passive，`preventDefault`
     无效 —— 而且这里不只要吞掉滚动，还得 `stopPropagation`，否则板子的滚轮缩放会跟着动。
     触控板会连发很小的 delta，累计 ≥40 才走一档，和截图那边同一个阈值。 */
  const weightRef = useRef<HTMLDivElement | null>(null);
  const annStepRef = useRef(annStepW);
  annStepRef.current = annStepW;
  useEffect(() => {
    const el = weightRef.current;
    if (!el || !annOpen) return;
    let acc = 0;
    let timer = 0;
    const onWheel = (e: WheelEvent) => {
      e.preventDefault();
      e.stopPropagation();
      acc += e.deltaY;
      window.clearTimeout(timer);
      timer = window.setTimeout(() => {
        acc = 0;
      }, 220);
      if (Math.abs(acc) < 40) return;
      annStepRef.current(acc < 0 ? 1 : -1, e.shiftKey);
      acc = 0;
    };
    el.addEventListener("wheel", onWheel, { passive: false });
    return () => {
      el.removeEventListener("wheel", onWheel);
      window.clearTimeout(timer);
    };
  }, [annOpen]);

  /* 标注工具条的三档版式（只读上面那个 `annWinW`）：
     宽窗带文字标签 → 窄窗收标签 → 极窄窗再收主行工具。语义一个都不动。 */
  const annLabels = annWinW >= ANN_TB_W_WIDE;
  const annFew = annWinW < ANN_TB_W_FEW;
  const annMainTools = annFew ? ANN_MAIN_TOOLS_FEW : ANN_MAIN_TOOLS;

  return (
    <div
      ref={rootRef}
      className={`board-root ${noteTool ? "note-arm" : ""} ${annOpen && annTool !== "select" ? "annotating" : ""} ${
        maxed ? "is-maxed" : ""
      }`}
      onMouseDown={onDown}
      onDoubleClick={(e) => {
        const t = e.target as HTMLElement;
        /* 刚落下一张文字便签时紧跟着合成的双击（连点两下）：不是「双击空白 = fit」 */
        if (Date.now() - notePlaceAt.current < 600) {
          notePlaceAt.current = 0;
          return;
        }
        /* 双击顶栏是「最大化/还原窗口」（Tauri 内置的 drag-region 行为），
           不该顺带把画布 fit 一遍 —— 和 onMouseDown 用同一条排除规则。
           标注工具条也一样：连点两下工具按钮不该把整块板重缩一遍。 */
        if (t.closest("[data-tauri-drag-region]") || t.closest(".board-anntools")) return;
        /* 便签/输入框上的双击归它们自己（编辑 / 选字）；落点后第二下若正好点在便签上也不该 fit */
        if (t.closest("[data-note], textarea, input")) return;
        const cell = t.closest<HTMLElement>("[data-img]");
        if (cell) {
          const id = Number(cell.dataset.img);
          /* Shift + 双击 = 用**默认程序**打开原文件（owner 2026-12-11）。
             和主界面同一条手势（Views.tsx 的瓦片）。普通双击仍是"用贴图打开" ——
             板上的双击是"我要看图"，交给贴图窗才不会打断手上的摆位。 */
          if (e.shiftKey) {
            const it = items.find((x) => x.id === id);
            if (it) void source.openDefault(it.path).catch(() => {});
            return;
          }
          void source.peekOpen([id], 0).catch(() => {});
        } else {
          fit();
        }
      }}
      onContextMenu={(e) => {
        e.preventDefault();
        const t = e.target as HTMLElement;
        const cell = t.closest<HTMLElement>("[data-img]");
        const note = t.closest<HTMLElement>("[data-note]");
        /* 标注：画布上那一层（data-ann）或图层面板里那一行（data-ann-row） */
        const annEl = t.closest<HTMLElement>("[data-ann]");
        const annRow = t.closest<HTMLElement>("[data-ann-row]");
        /* 图层面板里的行也能右键：图片用"这张图"的菜单，文字行用便签菜单（改字/删掉） */
        const layer = t.closest<HTMLElement>("[data-layer]");
        const layerNote = t.closest<HTMLElement>("[data-layer-note]");
        /* 关联线：命中带（data-link）或改挂端点（data-link-end + data-lid） */
        const linkEl =
          t.closest<HTMLElement>("[data-link]") ?? t.closest<HTMLElement>("[data-link-end]");
        /* 右键一条线先把它选中：菜单里只有"删除这条关联线"一项，
           不选中的话几条线交叉时用户根本分不清删的是哪一条。 */
        if (linkEl) selectLink(Number(linkEl.dataset.link ?? linkEl.dataset.lid));
        if (!cell && !note && !annEl && !annRow && t.closest(".board-layers") && !layer && !layerNote) {
          // 面板空白处：没有可作用于的对象，直接不弹（否则会弹出"画布"菜单，语义是错的）
          setMenu(null);
          return;
        }
        setMenu({
          x: e.clientX,
          y: e.clientY,
          id: cell ? Number(cell.dataset.img) : layer ? Number(layer.dataset.layer) : null,
          note: note
            ? Number(note.dataset.note)
            : layerNote
              ? Number(layerNote.dataset.layerNote)
              : undefined,
          ann: annEl
            ? Number(annEl.dataset.ann)
            : annRow
              ? Number(annRow.dataset.annRow)
              : undefined,
          /* 关联线：命中带（`data-link`）或改挂端点（`data-link-end` + `data-lid`）都算 */
          link: linkEl ? Number(linkEl.dataset.link ?? linkEl.dataset.lid) : undefined,
        });
      }}
    >
      <div ref={canvasRef} className="board-canvas">
        {shown.map((it) => {
          const b = pos.current.get(it.id) ?? boxById.get(it.id)!;
          /* 第几次取这张缩略图：0 = 第一次。非 0 时给 URL 加个 `rt` 并把 `<img>` 换 key，
             逼 WebView 重新发一次请求（只改 src 时它可能直接给缓存里那条失败记录）。 */
          const tryNo = thumbTry.get(it.id) ?? 0;
          return (
            <div
              key={it.id}
              data-img={it.id}
              className={`board-cell ${active === it.id ? "on" : ""} ${topId === it.id ? "top" : ""} ${sel.has(it.id) ? "sel" : ""} ${grpMap.get(it.id) ? "in-group" : ""} ${broken.has(it.id) ? "broken" : ""}`}
              style={{
                left: b.x,
                top: b.y,
                width: b.w,
                height: b.h,
                /* AM-0014：绕**盒子中心**的旋转（`transform-origin` 在 CSS 里写死成 center，
                   见 `.board-cell`）。0° 时不写这一项 → 老图一点不变。 */
                transform: rotCss(it.id),
              }}
              title={it.name}
              onMouseEnter={() => setActive(it.id)}
              onMouseLeave={() => setActive((v) => (v === it.id ? null : v))}
            >
              {broken.has(it.id) ? (
                /* 出不了缩略图的（.txt / 损坏文件 / 未知格式）也留在板上：
                   位置、拖动、改大小和真图一样，只是内容换成"文件名 + 类型" */
                <div className="board-fallback">
                  <span className="board-fallback-ext mono">
                    {(it.name.split(".").pop() || "?").toUpperCase().slice(0, 5)}
                  </span>
                  <span className="board-fallback-name">{it.name}</span>
                </div>
              ) : (
                <>
                  {/* 静态层：永远是 1024 档缩略图（动图就是它的首帧）。板上不动 = 不解码整段动画 */}
                  <img
                    key={`t${tryNo}`}
                    src={tryNo ? `${it.src}&rt=${tryNo}` : it.src}
                    alt={it.name}
                    draggable={false}
                    decoding="async"
                    loading="lazy"
                    onError={() => retryThumb(it.id)}
                  />
                  {/* 高清层（0.7.0）：放大到超过缩略图像素时补一张更大的。
                      和动图那层同一个套路（透明 → onLoad 淡入），失败就藏掉这一层、
                      缩略图仍在底下，不会变成空白。**排在动图层之前**：动图悬停时要压住它，
                      否则一张会动的 GIF 会被上面这层静态大图盖掉。 */}
                  {hi.has(it.id) && (
                    <img
                      /* key 带上档位：同一张图换档时要**新建节点**。
                         以前固定 key="hi"，`onError` 里那句 `display:none` 会跟着节点复用 ——
                         一次失败（px=0 读到 48MB+ 的 PSD、原文件被移走）之后这个位置
                         就永久空着，只能等缩放到阈值以下再放大才"复活"。 */
                      key={`hi-${hiPxFor(b.w * zoom * (window.devicePixelRatio || 1), pxOf(it.src))}`}
                      className="board-hi"
                      src={srcWithPx(it.src, hiPxFor(b.w * zoom * (window.devicePixelRatio || 1), pxOf(it.src)))}
                      alt=""
                      draggable={false}
                      decoding="async"
                      onLoad={(e) => e.currentTarget.classList.add("ready")}
                      onError={(e) => {
                        e.currentTarget.style.display = "none";
                      }}
                    />
                  )}
                  {/* 动图：**只有指针停在这张上**才挂原文件那一层，离开立刻拆掉（卸载即停止解码）。
                      原图解码比缩略图慢，所以先透明、加载完再淡入，避免切换瞬间闪一下白。 */}
                  {it.anim && it.raw && active === it.id && (
                    <img
                      key="anim"
                      className="board-anim"
                      src={it.raw}
                      alt=""
                      draggable={false}
                      decoding="async"
                      onLoad={(e) => e.currentTarget.classList.add("ready")}
                      onError={(e) => {
                        /* 原图读不出来（超 48MB 退回缩略图 / 文件被移走）：只把这一层藏掉，
                           不删 DOM —— 从 React 手里抢节点删会让下一次渲染找不到它。 */
                        e.currentTarget.style.display = "none";
                      }}
                    />
                  )}
                </>
              )}
              {/* 四角缩放手柄（AM-0014）：四个角各一只，拖任意一角都等比缩放、**对角是锚点**
                  （几何在 `scaleFromCorner`，按旋转局部系算）。`data-handle` 的取值就是
                  `CORNERS` 那四个，`onDown` 用 `asCorner` 读回来。
                  显隐由 CSS `.board-cell.on .board-handle` 管；便签仍是右下角那一只
                  （见下面 `.board-note` 的渲染），组框手柄在 `.board-selbox` 上。 */}
              {CORNERS.map((cn) => (
                <span
                  key={cn}
                  className="board-handle"
                  data-handle={cn}
                  /* AM-0020：四角缩放光标随角度转（`handleCursor` 返回 `undefined` 时不写内联
                     → 回落 CSS 里的 `nwse-resize` / `nesw-resize`，0° 与 AM-0014 逐字相同） */
                  style={{ cursor: handleCursor(cn, rotRef.current.get(it.id) ?? 0) }}
                  title={t("board.handle_resize")}
                />
              ))}
              {/* 拉线点（AM-0008）：这张图被选中/悬停时贴着四条边框露出 4 个点。
                  显隐由 CSS `.board-cell.on .board-linkdot` 管，这里只管挂上去。 */}
              {active === it.id &&
                SIDES.map((s) => (
                  <span
                    key={s}
                    className="board-linkdot"
                    data-link-dot=""
                    data-link-key={it.id}
                    data-link-side={s}
                    title={t("board.link_dot")}
                  />
                ))}
            </div>
          );
        })}

        {/* 标注层：一笔一层，各自一块位图，画在**本层自己的局部坐标**里。
            插在图片和便签**之间**是有意的：图片 z≤3、标注 3、便签 4；同 z 时后者压前者，
            所以标注恒在图片之上、恒在便签之下（和"便签是贴在最上面的注记"的语义一致）。
            只有「选择 / 橡皮」开着时这些层才吃鼠标事件 —— 画图时指针必须能穿过它们。 */}
        {annLayers.map((l) => (
          <div
            key={`a${l.aid}`}
            data-ann={l.aid}
            className={`board-ann ${annSel === l.aid ? "on" : ""} ${
              annOpen && (annTool === "select" || annTool === "eraser") ? "hit" : ""
            }`}
            style={{ left: l.x, top: l.y, width: l.w, height: l.h }}
            onDoubleClick={(e) => e.stopPropagation()}
          >
            <AnnLayerView layer={l} zoom={zoom} />
          </div>
        ))}

        {/* 关联线（AM-0008）：band 3 的**新成员，排在标注之后** ——
            压住图片（z≤3 且更早进 DOM）与标注（同 z、更早进 DOM），仍被便签（z=4）压住。
            视口（viewBox + 尺寸）由 `lbox` 给出，两者**同值** → 缩放比恒为 1、纯平移，
            子元素坐标仍是画布单位，箭头/线宽/命中带宽度全都跟画布一起缩放（一个口径）。
            为什么不用 CSS 里那个 0×0 视口：0×0 的 SVG 绘制还能靠 `overflow: visible` 溢出，
            但**命中测试过不了视口边界检查** —— 线的命中带和改挂圆点就点不中（AC-06 失效）。 */}
        <svg
          ref={linksSvgRef}
          className="board-links"
          viewBox={lbox.w > 0 ? `${lbox.minX} ${lbox.minY} ${lbox.w} ${lbox.h}` : undefined}
          style={{ left: lbox.minX, top: lbox.minY, width: lbox.w, height: lbox.h }}
        >
          <defs>
            {/* 箭头：`markerUnits="userSpaceOnUse"` + 画布单位 → 跟着画布一起缩放，
                和线宽同一套口径（这正是 T02 拒绝 non-scaling-stroke 的原因）。
                `fill` 用 CSS 而不是 presentation attribute：`var()` 在属性里不生效。 */}
            <marker
              id="am-link-arrow"
              viewBox="0 0 10 10"
              refX="10"
              refY="5"
              markerWidth="10"
              markerHeight="10"
              markerUnits="userSpaceOnUse"
              orient="auto"
            >
              <path d="M 0 0 L 10 5 L 0 10 z" style={{ fill: "var(--accent)" }} />
            </marker>
            {/* 高亮箭头：一条入边一种颜色，箭头的 `fill` 必须跟着换 ——
                只给线改色、箭头还留着 accent 蓝，会像"两根线接在一起"。
                按色号预生成，避免每条高亮线各自塞一个 `<defs>`。 */}
            {Array.from({ length: HOT_COLORS }, (_, i) => (
              <marker
                key={i}
                id={`am-link-arrow-h${i + 1}`}
                viewBox="0 0 10 10"
                refX="10"
                refY="5"
                markerWidth="10"
                markerHeight="10"
                markerUnits="userSpaceOnUse"
                orient="auto"
              >
                <path d="M 0 0 L 10 5 L 0 10 z" style={{ fill: `var(--link-hot-${i + 1})` }} />
              </marker>
            ))}
            {/* AM-0014：自选线色的箭头。和上面高亮箭头同一个套路（按色预生成，一条线不塞一个 defs），
                只是颜色来自用户选的那个 `#rrggbb`。 */}
            {linkColors.map((col, i) => (
              <marker
                key={col}
                id={`am-link-arrow-c${i}`}
                viewBox="0 0 10 10"
                refX="10"
                refY="5"
                markerWidth="10"
                markerHeight="10"
                markerUnits="userSpaceOnUse"
                orient="auto"
              >
                <path d="M 0 0 L 10 5 L 0 10 z" style={{ fill: col }} />
              </marker>
            ))}
          </defs>
          {liveLinks.map((L) => {
            /* 两端锚点**由几何层解析**（自动端可能落在角上），渲染只消费结果：
               `A / B` 是端点圆点的位置，`c.d` 是路径。三个数必须同一份 `linkGeom` 出。 */
            const c = linkGeom(boxOf(L.aKey), boxOf(L.bKey), L);
            const A = c.a.pt;
            const B = c.b.pt;
            const on = linkSel === L.lid;
            const hot = hotIn.get(L.lid);
            return (
              <g
                key={L.lid}
                data-link-g={L.lid}
                /* 双击线不许落到外层的「打开贴图 / 整体 fit」上 */
                onDoubleClick={(e) => e.stopPropagation()}
              >
                <path
                  className={`board-link ${on ? "on" : ""} ${hot ? "in-hot" : ""}`}
                  d={c.d}
                  markerEnd={linkArrow(L, hot)}
                  /* 颜色写在 inline style 上（不是 class）：一条入边一种色，class 做不到按条区分。
                     AM-0014：优先级 **`--link-hot-*` 反向高亮 > 用户自选色 > 默认 `var(--accent)`**
                     —— 高亮是"这条线指向我选中的东西"的即时反馈，不能被用户配色盖掉；
                     没选色时**不写**这一项，让 `.board-link` 的 `stroke: var(--accent)` 照旧生效。 */
                  style={
                    hot
                      ? { stroke: `var(--link-hot-${hot})` }
                      : L.color
                        ? { stroke: L.color }
                        : undefined
                  }
                />
                {/* 透明命中带（12 画布单位）：线本身只有 1.6 宽，点不中 */}
                <path className="board-link-hit" data-link={L.lid} d={c.d} />
                {on && (
                  <>
                    {/* 改挂端点（R5 第 ③ 条路）：抓住哪一个就改哪一头。
                        `pointerEvents="all"`：SVG 根的 none 是继承的，这里要显式打开。
                        **颜色 = 这一端是不是被用户钉住的**：紫 = 自动（跟着最短连线走），
                        黄 = 手动（`aT/bT` 有值，拖过）。用户不用右键就能看出当前状态，
                        也才知道"再拖一下"和"恢复自动"分别会改变什么。 */}
                    <circle
                      data-link-end="a"
                      data-lid={L.lid}
                      cx={A.x}
                      cy={A.y}
                      r={5}
                      strokeWidth={1.5}
                      pointerEvents="all"
                      style={{
                        fill: L.aT == null ? "var(--accent)" : "var(--link-hot-3)",
                        stroke: "var(--canvas)",
                        cursor: "grab",
                      }}
                    />
                    <circle
                      data-link-end="b"
                      data-lid={L.lid}
                      cx={B.x}
                      cy={B.y}
                      r={5}
                      strokeWidth={1.5}
                      pointerEvents="all"
                      style={{
                        fill: L.bT == null ? "var(--accent)" : "var(--link-hot-3)",
                        stroke: "var(--canvas)",
                        cursor: "grab",
                      }}
                    />
                  </>
                )}
              </g>
            );
          })}
          {/* 拉线时的橡皮筋：每帧只 `setAttribute("d")`，不走 React；平时 d 为空 = 什么都不画 */}
          <path ref={bandRef} className="board-link band" d="" />
        </svg>

        {/* 正在拖的那一笔：一块临时画布，每帧只改它的 style（不走 React） */}
        <canvas ref={annLiveRef} className="board-ann board-ann-live" />

        {/* 文字工具的输入框：跟着画布变换走，所以字号/位置都是画布单位。
            **非受控**：每敲一个字就 setState 会让整块板（上千张图）重渲染。 */}
        {annTextAt && (
          <input
            ref={annTextRef}
            className="board-ann-input"
            autoFocus
            spellCheck={false}
            defaultValue=""
            placeholder={tr("board.ann.text_placeholder")}
            style={{
              left: annTextAt.x,
              top: annTextAt.y,
              fontSize: Math.max(ANN_FONT_MIN, Math.round(annFont)),
              color: annColor,
            }}
            onKeyDown={(e) => {
              e.stopPropagation();
              if (e.key === "Enter") {
                e.preventDefault();
                annCommitText(annTextAt, e.currentTarget.value);
              }
              if (e.key === "Escape") {
                e.preventDefault();
                setAnnTextAt(null);
              }
            }}
            onBlur={(e) => annCommitText(annTextAt, e.currentTarget.value)}
          />
        )}

        {/* 文字便签（0.4.17 起是"文本框"）：**框就是文字本身的尺寸** —— 不设 width/height，
            由内容撑开。所以没有"一个大框套着一行字"的观感，选中也只是文字底下淡淡一层。
            缩放 = 改字号（字变大 → 框自己变大），不做"拉框裁字"。 */}
        {notes.map((n) => {
          const b = pos.current.get(-n.nid) ?? { x: n.x, y: n.y, w: n.w, h: n.h };
          const editing = editId === n.nid;
          const fs = n.fs > 0 ? n.fs : NOTE_FS_DEF;
          return (
            <div
              key={`n${n.nid}`}
              data-note={n.nid}
              className={`board-note ${editing ? "editing" : ""} ${n.vert ? "vert" : ""} ${sel.has(-n.nid) ? "sel" : ""} ${grpMap.get(-n.nid) ? "in-group" : ""}`}
              style={{
                left: b.x,
                top: b.y,
                fontSize: fs,
                fontFamily: fontCss(n.font),
                color: n.color || undefined,
                fontWeight: n.bold ? 700 : 400,
                /* AM-0020：便签也绕自己的中心转（`rotCss` 0° 返回 `undefined` → 不写，
                   老便签逐像素不变）。`transform-origin: center` 见 app.css `.board-note`。 */
                transform: rotCss(-n.nid),
              }}
              title={editing ? undefined : t("board.note_tip")}
              onDoubleClick={(e) => {
                /* 必须拦住：外层双击是「打开贴图 / fit」，会把便签一起带走 */
                e.stopPropagation();
                setEditId(n.nid);
              }}
            >
              {editing ? (
                <textarea
                  ref={taRef}
                  className="board-note-input"
                  defaultValue={n.text}
                  autoFocus
                  spellCheck={false}
                  /* wrap=off：**只有回车才换行**。默认的 textarea 会按容器宽度软折行，
                     双击进编辑时一行字突然变两行，看起来像"文字被改了"。 */
                  wrap="off"
                  placeholder={t("board.note_placeholder")}
                  onBlur={(e) => commitNote(n.nid, e.currentTarget.value)}
                  onKeyDown={(e) => {
                    /* 打字期间不许触发全局快捷键（T 新便签 / Ctrl+V 粘图 / F 适应窗口） */
                    e.stopPropagation();
                    if (e.key === "Escape" || (e.key === "Enter" && (e.ctrlKey || e.metaKey))) {
                      e.preventDefault();
                      e.currentTarget.blur();
                    }
                  }}
                />
              ) : (
                <div className={`board-note-text ${n.text ? "" : "empty"}`}>
                  {n.text || t("board.note_empty")}
                </div>
              )}
              {/* 缩放手柄：编辑时藏起来（用户只要一根光标，不要任何框/角标） */}
              {!editing && (
                <>
                  <span
                    className="board-handle"
                    data-handle
                    /* AM-0020：便签这只单手柄 `data-handle` 无值 → `asCorner` 一律回落 `br`
                       （nwse 基准），光标同样随角度转；0° 不写内联 → 系统 `nwse-resize` */
                    style={{ cursor: handleCursor("br", rotRef.current.get(-n.nid) ?? 0) }}
                    title={t("board.note_handle")}
                  />
                  {/* 拉线点：编辑态一律不露（A4：编辑时只留光标）。
                      `!editing` 与 CSS 里那条 `.board-note.editing .board-linkdot` 是双保险。 */}
                  {SIDES.map((s) => (
                    <span
                      key={s}
                      className="board-linkdot"
                      data-link-dot=""
                      data-link-key={-n.nid}
                      data-link-side={s}
                      title={t("board.link_dot")}
                    />
                  ))}
                </>
              )}
            </div>
          );
        })}

        {/* 组框（0.4.17）：多选 / 选中组时出现的虚线框 + 右下角手柄。
            框本身不吃鼠标事件（只有手柄吃），否则整片画布都点不动了。 */}
        {selBox && (
          <div
            className="board-selbox"
            style={{
              left: selBox.box.x,
              top: selBox.box.y,
              width: selBox.box.w,
              height: selBox.box.h,
              /* AM-0022：随选区旋转角倾斜（0° 不写内联 = 与改造前逐像素相同） */
              transform: selBox.rot ? `rotate(${selBox.rot}deg)` : undefined,
            }}
          >
            <span className="board-selbox-handle" data-group-handle title={t("board.selbox_handle")} />
          </div>
        )}
      </div>

      {/* 框选矩形（0.4.23）：左键在空白处拖出来的那个框。
          用 ref 直接改 style（拖动中每帧 setState 会让整块画布重渲染）。 */}
      <div className="board-marquee" ref={marqRef} />

      {/* 左侧图层面板（0.4.15，0.4.24 起**图片与文字都在里面**）：
          列表按画布上的视觉顺序排（先上后下、同一行从左到右），点一行 = 选中并在视口居中，
          文字行双击直接改字。**不做 PS 那种"列表上方压下方"的层叠语义** ——
          层级只认"最近点了谁"。 */}
      {layersOpen && (
        <div className="board-layers" onMouseDown={(e) => e.stopPropagation()}>
          <div className="board-layers-head">
            <Layers size={13} strokeWidth={1.8} className="board-layers-icon" />
            <span className="board-layers-title">{t("board.layers")}</span>
            <span className="mono board-layers-count" title={t("board.layers_count_tip")}>
              {items.length}
              {notes.length ? `+${notes.length}` : ""}
              {annLayers.length ? `+${annLayers.length}` : ""}
            </span>
            <button title={t("board.layers_collapse")} onClick={() => setLayersOpen(false)}>
              <X size={12} strokeWidth={1.9} />
            </button>
          </div>
          <div className="board-layers-list">
            {/* 标注层单独一段、排在最上面（最上层在前，和画布上的压盖关系**顺序相反**：
                这是 PS 的惯例 —— 列表顶部 = 画布最上面）。上移/下移就是改 z。 */}
            {annRows.length > 0 && (
              <>
                <div className="board-layers-sep">{tr("board.ann.section")}</div>
                {annRows.map((l) => (
                  <div
                    key={`a${l.aid}`}
                    data-ann-row={l.aid}
                    className={`board-layer board-layer-ann ${annSel === l.aid ? "on" : ""}`}
                    title={`${annName.get(l.aid) ?? ""}\n${tr("board.ann.layer_tip")}`}
                    onClick={() => {
                      annSelRef.current = l.aid;
                      setAnnSel(l.aid);
                      /* 和画布上点标注同一条：选中标注就退掉线的选中（否则两条路表现不一致） */
                      selectLink(null);
                      focusBox({ x: l.x, y: l.y, w: l.w, h: l.h });
                    }}
                  >
                    <span className="board-layer-ph board-layer-annico">
                      {ANN_ICONS[l.kind] ?? ANN_ICONS.rect}
                    </span>
                    <span className="board-layer-name">{annName.get(l.aid)}</span>
                    <span className="board-layer-annops">
                      <button
                        title={tr("board.ann.menu_up")}
                        onClick={(e) => {
                          e.stopPropagation();
                          annMoveZ(l.aid, 1);
                        }}
                      >
                        <ChevronUp size={11} strokeWidth={2} />
                      </button>
                      <button
                        title={tr("board.ann.menu_down")}
                        onClick={(e) => {
                          e.stopPropagation();
                          annMoveZ(l.aid, -1);
                        }}
                      >
                        <ChevronDown size={11} strokeWidth={2} />
                      </button>
                      <button
                        title={tr("board.ann.menu_del")}
                        onClick={(e) => {
                          e.stopPropagation();
                          annRemove(l.aid);
                        }}
                      >
                        <Trash2 size={11} strokeWidth={1.9} />
                      </button>
                    </span>
                  </div>
                ))}
              </>
            )}
            {!layerRows.length && !annRows.length && (
              <div className="board-layers-empty">{t("board.layers_empty")}</div>
            )}
            {layerNodes.map((node) => {
              /* 组文件夹：一行"文件夹 + 图层组 N + 成员数"，点一下 = 整组选中并居中，
                 双击 / 点箭头 = 收起展开。**成员行缩进 12px**，一眼看出从属关系。 */
              if ("g" in node) {
                const g = node.g;
                const fold = grpFold.has(g);
                const on = node.members.every((m) => sel.has(m.key));
                return (
                  <div key={`g${g}`}>
                    <div
                      className={`board-layer board-layer-grp ${on ? "on" : ""}`}
                      data-layer-grp={g}
                      title={t("board.grp_tip")}
                      onClick={() => {
                        const keys = node.members.map((m) => m.key);
                        const s = new Set(keys);
                        selRef.current = s;
                        setSel(s);
                        selectLink(null);
                        const b = bboxOf(s);
                        if (b) {
                          const root = rootRef.current;
                          const pad = layersOpen ? LAYERS_W : 0;
                          const W = (root?.clientWidth || 1200) - pad;
                          const H = root?.clientHeight || 800;
                          const need = Math.min(1, (W * 0.86) / Math.max(1, b.w), (H * 0.86) / Math.max(1, b.h));
                          const k = need < vp.current.k ? Math.max(0.04, need) : vp.current.k;
                          vp.current.k = k;
                          vp.current.x = pad + W / 2 - (b.x + b.w / 2) * k;
                          vp.current.y = H / 2 - (b.y + b.h / 2) * k;
                          applyVp();
                          setZoom(k);
                          recompute();
                        }
                      }}
                      onDoubleClick={(e) => {
                        e.stopPropagation();
                        setGrpFold((old) => {
                          const n = new Set(old);
                          if (n.has(g)) n.delete(g);
                          else n.add(g);
                          return n;
                        });
                      }}
                    >
                      <button
                        className="board-layer-fold"
                        title={fold ? t("board.grp_expand") : t("board.grp_fold")}
                        onClick={(e) => {
                          e.stopPropagation();
                          setGrpFold((old) => {
                            const n = new Set(old);
                            if (n.has(g)) n.delete(g);
                            else n.add(g);
                            return n;
                          });
                        }}
                      >
                        {fold ? (
                          <ChevronRight size={11} strokeWidth={2} />
                        ) : (
                          <ChevronDown size={11} strokeWidth={2} />
                        )}
                      </button>
                      <span className="board-layer-ph board-layer-grpico">
                        <Layers size={12} strokeWidth={1.8} />
                      </span>
                      <span className="board-layer-name">
                        {t("board.grp_name", { n: grpNo.get(g) ?? 1 })}
                      </span>
                      <span className="board-layer-meta mono">{node.members.length}</span>
                    </div>
                    {!fold &&
                      node.members.map((m) => {
                        const r = m;
                        return r.img ? (
                          <div
                            key={r.img.id}
                            data-layer={r.img.id}
                            className={`board-layer board-layer-in-grp ${sel.has(r.img.id) ? "on" : ""}`}
                            title={`${r.img.name}\n${t("board.layer_focus_tip")}`}
                            onClick={() => {
                              setTopId(r.img!.id);
                              const n = new Set([r.img!.id]);
                              selRef.current = n;
                              setSel(n);
                              selectLink(null);
                              focusAt(r.img!.id);
                            }}
                          >
                            {broken.has(r.img.id) ? (
                              <span className="board-layer-ph mono">
                                {(r.img.name.split(".").pop() || "?").toUpperCase().slice(0, 4)}
                              </span>
                            ) : (
                              <img src={r.img.src} alt="" draggable={false} loading="lazy" decoding="async" />
                            )}
                            <span className="board-layer-name">{r.img.name}</span>
                          </div>
                        ) : (
                          <div
                            key={`n${r.note!.nid}`}
                            data-layer-note={r.note!.nid}
                            className={`board-layer board-layer-note board-layer-in-grp ${sel.has(-r.note!.nid) ? "on" : ""}`}
                            title={r.note!.text.replace(/\s+/g, " ").trim() || t("board.note_text_empty")}
                            onClick={() => {
                              const s = new Set([-r.note!.nid]);
                              selRef.current = s;
                              setSel(s);
                              selectLink(null);
                              focusAt(-r.note!.nid);
                            }}
                          >
                            <span className="board-layer-ph board-layer-t">T</span>
                            <span className="board-layer-name">
                              {r.note!.text.replace(/\s+/g, " ").trim() || t("board.note_text_empty")}
                            </span>
                          </div>
                        );
                      })}
                  </div>
                );
              }
              const r = node.row;
              if (r.img) {
                const it = r.img;
                return (
                  <div
                    key={it.id}
                    data-layer={it.id}
                    className={`board-layer ${sel.has(it.id) ? "on" : ""}`}
                    title={`${it.name}\n${t("board.layer_focus_tip")}`}
                    onClick={() => {
                      setTopId(it.id);
                      const n = new Set([it.id]);
                      selRef.current = n;
                      setSel(n);
                      /* 从图层面板选节点也是"选节点"：同样退掉线的选中（和画布上点图一个口径） */
                      selectLink(null);
                      focusAt(it.id);
                    }}
                  >
                    {broken.has(it.id) ? (
                      <span className="board-layer-ph mono">
                        {(it.name.split(".").pop() || "?").toUpperCase().slice(0, 4)}
                      </span>
                    ) : (
                      <img src={it.src} alt="" draggable={false} loading="lazy" decoding="async" />
                    )}
                    <span className="board-layer-name">{it.name}</span>
                    {topId === it.id && <span className="board-layer-top">{t("board.layer_top")}</span>}
                  </div>
                );
              }
              const n = r.note!;
              const preview = n.text.replace(/\s+/g, " ").trim();
              return (
                <div
                  key={`n${n.nid}`}
                  data-layer-note={n.nid}
                  className={`board-layer board-layer-note ${sel.has(-n.nid) ? "on" : ""}`}
                  title={`${preview || t("board.note_text_empty")}\n${t("board.layer_note_tip")}`}
                  onClick={() => {
                    const s = new Set([-n.nid]);
                    selRef.current = s;
                    setSel(s);
                    /* 同上：面板里选文字框也是选节点 */
                    selectLink(null);
                    focusAt(-n.nid);
                  }}
                  onDoubleClick={(e) => {
                    e.stopPropagation();
                    setEditId(n.nid);
                  }}
                >
                  <span className="board-layer-ph board-layer-t">T</span>
                  <span className="board-layer-name">{preview || t("board.note_text_empty")}</span>
                  <span className="board-layer-meta mono">
                    {Math.round(n.fs || NOTE_FS_DEF)}
                  </span>
                </div>
              );
            })}
          </div>
        </div>
      )}

      {/* 空板：唯一的正经动作就是「粘一张进来」，所以直接把这句话写在画布中央。
          画过标注就不算空板了 —— 不然这句提示会一直压在刚画的东西上面。 */}
      {!items.length && !notes.length && !annLayers.length && (
        <div className="board-empty">
          <span className="board-empty-title">
            {boot.snapshot ? t("board.empty_snapshot") : t("board.empty_board")}
          </span>
          <span className="board-empty-hint">
            {boot.snapshot ? (
              <>
                {t("board.empty_snapshot_hint")}
                <br />
              </>
            ) : null}
            <kbd className="mono">Ctrl+V</kbd> {t("board.empty_paste_lead")}{" "}
            <span className="mono">screenshots</span>
            {boot.snapshot
              ? t("board.empty_paste_snap", { name: boot.snapshot.name })
              : boot.coll
                ? t("board.empty_paste_coll", { name: boot.coll.name })
                : t("board.empty_paste_tag", { tag: boot.tag ?? "" })}
            <br />
            {t("board.empty_note_lead")} <kbd className="mono">T</kbd>{" "}
            {t("board.empty_note_tail")}
          </span>
        </div>
      )}

      {hint && <div className={`board-hint ${hint.bad ? "bad" : ""}`}>{hint.text}</div>}

      {/* 文本框的字体工具条（0.4.17）：只在"恰好选中一张便签"时出现，
          固定在底部中央 —— 不跟着画布平移缩放，所以永远点得到。 */}
      {/* 工具条自己不吃画布手势；`preventDefault` 是为了**别把焦点从 textarea 抢走** ——
          编辑时点字号/竖排，光标要留在便签里继续打字（原生 button 会抢焦点 → blur → 退出编辑）。 */}
      {lookNote && (
        <div
          className="board-notebar"
          onMouseDown={(e) => {
            e.stopPropagation();
            e.preventDefault();
          }}
        >
          {/* 字体按钮：点开带搜索的弹层。本机装了上千款字体，原生 select 拉不动 */}
          <button
            className="board-notebar-fontbtn"
            title={`${t("board.font_btn_tip")}${extraFonts.length ? t("board.font_btn_tip_n", { n: extraFonts.length }) : ""}`}
            onClick={() => {
              setFontQ("");
              setFontPop((v) => !v);
            }}
          >
            <span className="board-notebar-fontname">
              {lookNote.font
                ? fontLabel(lookNote.font)
                : t("board.font_default")}
            </span>
            <ChevronDown size={11} strokeWidth={2} />
          </button>
          <span className="board-notebar-sep" />
          <button
            title={t("board.font_size_down")}
            onClick={() =>
              setNoteLook(lookNote.nid, {
                fs: Math.max(6, Math.round(((lookNote.fs || NOTE_FS_DEF) / 1.15) * 10) / 10),
              })
            }
          >
            <Minus size={12} strokeWidth={1.9} />
          </button>
          <span className="mono board-notebar-size">{Math.round(lookNote.fs || NOTE_FS_DEF)}</span>
          <button
            title={t("board.font_size_up")}
            onClick={() =>
              setNoteLook(lookNote.nid, {
                fs: Math.min(400, Math.round((lookNote.fs || NOTE_FS_DEF) * 1.15 * 10) / 10),
              })
            }
          >
            <Plus size={12} strokeWidth={1.9} />
          </button>
          <span className="board-notebar-sep" />
          <button
            className={lookNote.bold ? "on" : ""}
            title={t("board.bold")}
            onClick={() => setNoteLook(lookNote.nid, { bold: !lookNote.bold })}
          >
            <BoldIcon size={12} strokeWidth={2.1} />
          </button>
          <span className="board-notebar-sep" />
          {/* 横排 / 竖排（0.5.2）：竖排 = Photoshop「直排文字工具」，
              文字自上而下、回车往**左**开新列（CSS writing-mode: vertical-rl 就是这个语义）。
              点一下立即重排 + 立即落库（setNoteLook 走 noteRemember）。 */}
          <button
            className={`board-notebar-vert ${lookNote.vert ? "on" : ""}`}
            title={
              lookNote.vert
                ? t("board.vert_on_tip")
                : t("board.vert_off_tip")
            }
            onClick={() => setNoteLook(lookNote.nid, { vert: !lookNote.vert })}
          >
            <span>{lookNote.vert ? t("board.vert") : t("board.horiz")}</span>
          </button>
          <span className="board-notebar-sep" />
          {NOTE_COLORS.map(([v, label]) => (
            <button
              key={v || "def"}
              className={`board-notebar-color ${v ? "" : "def"} ${lookNote.color === v ? "on" : ""}`}
              style={v ? { background: v } : undefined}
              title={t("board.note_color_tip", { color: t(label) })}
              onClick={() => setNoteLook(lookNote.nid, { color: v })}
            />
          ))}
        </div>
      )}

      {/* 字体选择弹层：搜索 + 每行用自己的字体渲染自己名字（选之前就能看到长什么样）。
          本机一千多款字体全列出来会卡，先渲染 200 条，剩下的靠继续输入缩小范围。 */}
      {lookNote && fontPop && (
        <div className="board-fontpop" onMouseDown={(e) => e.stopPropagation()}>
          <input
            className="board-fontpop-q"
            autoFocus
            spellCheck={false}
            placeholder={t("board.font_search", { n: extraFonts.length + FONTS.length - 1 })}
            value={fontQ}
            onChange={(e) => setFontQ(e.target.value)}
            onKeyDown={(e) => {
              e.stopPropagation();
              if (e.key === "Escape") {
                e.preventDefault();
                setFontPop(false);
              }
            }}
          />
          <div className="board-fontpop-list">
            {fontHits.common.map((o) => (
              <button
                key={o.v || "def"}
                className={`board-fontpop-row ${lookNote.font === o.v ? "on" : ""}`}
                style={{ fontFamily: fontCss(o.v) }}
                onClick={() => {
                  setNoteLook(lookNote.nid, { font: o.v });
                  setFontPop(false);
                }}
              >
                {o.label}
                {o.v && <span className="board-fontpop-tag mono">{o.v}</span>}
              </button>
            ))}
            {fontHits.all.length > 0 && <div className="board-fontpop-sep">{t("board.font_local")}</div>}
            {fontHits.all.slice(0, 200).map((o) => (
              <button
                key={o.v}
                className={`board-fontpop-row ${lookNote.font === o.v ? "on" : ""}`}
                style={{ fontFamily: fontCss(o.v) }}
                title={o.v}
                onClick={() => {
                  setNoteLook(lookNote.nid, { font: o.v });
                  setFontPop(false);
                }}
              >
                {o.label}
              </button>
            ))}
            {fontHits.all.length > 200 && (
              <div className="board-fontpop-more">
                {t("board.font_more", { n: fontHits.all.length - 200 })}
              </div>
            )}
            {!fontHits.common.length && !fontHits.all.length && (
              <div className="board-fontpop-more">{t("board.font_none")}</div>
            )}
            {strayFont && (
              <div className="board-fontpop-more">
                {t("board.font_stray", { font: strayFont })}
              </div>
            )}
          </div>
        </div>
      )}

      {/* ---------------- 标注工具条 ----------------
          截图那套工具，悬浮在板底居中（不跟画布平移缩放走，所以永远点得到）。
          0.8.1 胶囊改版（owner 参考图）：白底大圆角胶囊 + 「图标在左、短标签在右」的按钮
          + 组间细竖线 + 最右一枚深色圆形「…」把低频工具收进弹层。**只改观感与排版**：
          11 个工具一个不少（主行高频 ANN_MAIN_TOOLS + 弹层 ANN_TOOLS 的差集），
          颜色 / 粗细 / 撤销 / 重做 / 完成全部原地保留，快捷键与状态语义一行没动。
          分组顺序：主工具组 ｜ 颜色 + 粗细 ｜ 撤销 / 重做 ｜ 完成 ｜ 深色「…」。 */}
      {annOpen && (
        <div
          className={`board-anntools ${annLabels ? "" : "tight"} ${annFew ? "few" : ""}`}
          role="toolbar"
          aria-label={tr("board.ann.toolbar")}
          /* 便签的字体工具条也在底部中央：两条同时出现时往上让一格，别叠在一起 */
          style={{ bottom: lookNote ? 58 : 16 }}
          /* 工具条自己吃掉按下与滚轮：既不能把画布拖走，也不能把画布缩放掉 */
          onMouseDown={(e) => {
            e.stopPropagation();
            e.preventDefault();
          }}
        >
          {/* 主行：高频工具。图标在左、短标签在右（窄窗标签由 CSS `.tight` 收起）。
              `title` / `aria-pressed` 原样保留 —— 按 title 找按钮的脚本不受影响。 */}
          {annMainTools.map((tool) => (
            <button
              key={tool}
              className={`board-anntool ${annTool === tool ? "on" : ""}`}
              title={tr(annToolKey(tool))}
              aria-pressed={annTool === tool}
              onClick={() => {
                setAnnTool(tool);
                setAnnPalette(false);
                setAnnMore(false);
              }}
            >
              {ANN_ICONS[tool]}
              <span className="board-anntool-label">{tr(annToolKey(tool))}</span>
            </button>
          ))}

          {/* 填充只对矩形 / 椭圆有意义：和截图一样按当前工具出现，不占常驻位置。
              椭圆住在「…」弹层里，所以这两条都得留着 —— 从弹层选中椭圆时，
              填充按钮照样出现在主行（永远点得到）。 */}
          {(annTool === "rect" || annTool === "ellipse") && (
            <button
              className={`board-anntool board-anntool-icon ${annFill ? "on" : ""}`}
              title={tr("board.ann.fill")}
              aria-pressed={annFill}
              onClick={() => setAnnFill((v) => !v)}
            >
              {ANN_ICONS.fill}
            </button>
          )}

          <span className="board-anntools-sep" />

          <div className="board-ann-anchor">
            <button
              className={`board-anntool board-anntool-icon board-ann-colorbtn ${
                annPalette ? "on" : ""
              }`}
              title={tr("board.ann.color")}
              onClick={() => setAnnPalette((v) => !v)}
            >
              <i className="board-ann-swatch" style={{ background: annColor }} />
            </button>
            {annPalette && (
              <div className="board-ann-palette" onMouseDown={(e) => e.stopPropagation()}>
                <div className="board-ann-palette-title">{tr("board.ann.color")}</div>
                <div className="board-ann-swatches">
                  {ANN_COLORS.map((c) => (
                    <button
                      key={c}
                      className={`board-ann-sw ${
                        c.toUpperCase() === annColor.toUpperCase() ? "on" : ""
                      }`}
                      style={{ background: c }}
                      title={c}
                      onClick={() => {
                        setAnnColor(c);
                        setAnnPalette(false);
                      }}
                    />
                  ))}
                </div>
              </div>
            )}
          </div>

          {/* 粗细（文字 / 序号工具下是字号）*/}
          <div className="board-ann-weight" ref={weightRef} title={tr("board.ann.weight")}>
            <button className="board-ann-step" onClick={() => annStepW(-1, false)}>
              <Minus size={11} strokeWidth={2} />
            </button>
            <span className="mono board-ann-weightv">
              {annTexty ? Math.round(annValue) : annValue.toFixed(1)}
            </span>
            <button className="board-ann-step" onClick={() => annStepW(1, false)}>
              <Plus size={11} strokeWidth={2} />
            </button>
          </div>

          <span className="board-anntools-sep" />

          {/* AM-0023：两枚按钮改绑**板统一栈**（和 Ctrl+Z / Ctrl+Shift+Z 同一套） */}
          <button
            className="board-anntool board-anntool-icon"
            disabled={!canUndo}
            title={tr("board.ann.undo")}
            onClick={() => void undoStep()}
          >
            {ANN_ICONS.undo}
          </button>
          <button
            className="board-anntool board-anntool-icon"
            disabled={!canRedo}
            title={tr("board.ann.redo")}
            onClick={() => void redoStep()}
          >
            {ANN_ICONS.redo}
          </button>

          <span className="board-anntools-sep" />

          {/* 完成：图标 + 文字，accent 强调（别和最右那枚深色圆抢戏） */}
          <button
            className="board-anntool board-ann-done"
            title={tr("board.ann.done")}
            onClick={() => {
              setAnnOpen(false);
              setAnnPalette(false);
              setAnnMore(false);
            }}
          >
            {ANN_ICONS.done}
            <span className="board-ann-donetext">{tr("board.ann.done")}</span>
          </button>

          {/* 最右：深色实心圆形「…」—— 低频工具（椭圆 / 直线 / 箭头 / 荧光笔 / 序号 / 马赛克 …）
              全收在它的弹层里。`has` = 当前工具就住在弹层里（给个内圈提示），
              `open` = 弹层开着。title / aria-label 复用 `board.ann.toolbar`
              （「标注工具」，就是弹层里这一组工具的名字）—— 不新增 i18n key。 */}
          <button
            className={`board-anntool board-anntool-icon board-ann-more ${annMore ? "open" : ""} ${
              annMainTools.includes(annTool) ? "" : "has"
            }`}
            title={tr("board.ann.toolbar")}
            aria-label={tr("board.ann.toolbar")}
            aria-haspopup="true"
            aria-expanded={annMore}
            onClick={() => {
              setAnnMore((v) => !v);
              setAnnPalette(false);
            }}
          >
            {ANN_MORE_ICON}
          </button>

          {/* 「…」弹层：向上展开、右对齐工具条右端（不会跑出窗口）。
              常挂在 DOM 里、用 `.open` 控制显隐 —— 按 title 找按钮的脚本连弹层里的
              工具也能查到（title / aria-pressed 原样保留）。 */}
          <div
            className={`board-ann-more-pop ${annMore ? "open" : ""}`}
            role="menu"
            aria-label={tr("board.ann.toolbar")}
            onMouseDown={(e) => e.stopPropagation()}
          >
            <div className="board-ann-more-title">{tr("board.ann.toolbar")}</div>
            {ANN_TOOLS.filter((tool) => !annMainTools.includes(tool)).map((tool) => (
              <button
                key={tool}
                className={`board-ann-more-item ${annTool === tool ? "on" : ""}`}
                title={tr(annToolKey(tool))}
                aria-pressed={annTool === tool}
                onClick={() => {
                  setAnnTool(tool);
                  setAnnMore(false);
                  setAnnPalette(false);
                }}
              >
                {ANN_ICONS[tool]}
                <span className="board-ann-more-label">{tr(annToolKey(tool))}</span>
              </button>
            ))}
          </div>
        </div>
      )}

      {/* 左下角缩放条：固定在这一角（画布怎么平移缩放都不动它）。
          图层面板展开时往右让出它的宽度，否则会浮在列表上面。 */}
      <div
        className="board-zoombar"
        style={{ left: layersOpen ? LAYERS_W + 14 : 14 }}
        onMouseDown={(e) => e.stopPropagation()}
      >
        <button title={t("board.zoom_out")} onClick={() => zoomBy(1 / 1.2)}>
          <Minus size={12} strokeWidth={1.9} />
        </button>
        <span className="mono board-zoom" onClick={reset100} title={t("board.zoom_reset_tip")}>
          {Math.round(zoom * 100)}%
        </span>
        <button title={t("board.zoom_in")} onClick={() => zoomBy(1.2)}>
          <Plus size={12} strokeWidth={1.9} />
        </button>
        <button title={t("board.fit_tip")} onClick={fit}>
          <Maximize2 size={12} strokeWidth={1.9} />
        </button>
      </div>

      {/* 顶栏：整条是拖窗口的把手（画布本身也要能拖，所以只在顶部让出这一条） */}
      <div className="board-top" data-tauri-drag-region>
        <div className="board-title" data-tauri-drag-region>
          <span className="board-name">{boot.title}</span>
          <span className="board-count mono">
            {items.length}
            {boot.more ? `/${boot.total}` : ""}
            {t("board.unit_image")}
            {!!boot.missing && t("board.missing_count", { n: boot.missing })}
          </span>
        </div>
        <div className="board-actions">
          <button
            title={t("board.paste_tip")}
            onClick={() => void paste()}
          >
            <ClipboardPaste size={13} strokeWidth={1.8} />
          </button>
          <button
            title={t("board.add_note_tip")}
            className={noteTool ? "on" : ""}
            aria-pressed={noteTool}
            onClick={() => setNoteTool((v) => !v)}
          >
            <Type size={13} strokeWidth={1.8} />
          </button>
          <button title={t("board.tidy_tip")} onClick={tidy}>
            <LayoutGrid size={13} strokeWidth={1.8} />
          </button>
          <button
            title={t("board.layers_tip")}
            className={layersOpen ? "on" : ""}
            onClick={() => setLayersOpen((v) => !v)}
          >
            <Layers size={13} strokeWidth={1.8} />
          </button>
          <span className="board-sep" />
          <button title={t("board.zoom_out")} onClick={() => zoomBy(1 / 1.2)}>
            <Minus size={13} strokeWidth={1.8} />
          </button>
          <span className="mono board-zoom">{Math.round(zoom * 100)}%</span>
          <button title={t("board.zoom_in")} onClick={() => zoomBy(1.2)}>
            <Plus size={13} strokeWidth={1.8} />
          </button>
          <button title={t("board.fit_tip")} onClick={fit}>
            <Maximize2 size={13} strokeWidth={1.8} />
          </button>
          {/* 置顶放在"三连"**左边、分隔线之前**：主界面（`Chrome.tsx` 的 `.titlebar-controls`）
              的分组是「动作组 | 三连」，三连只有 − □ × 三颗。置顶是"窗口行为"而不是"窗口控制"，
              放进去会让三连变成四颗，和图 2 对不上；放到动作组末尾则正好。
              另一个原因是宽度：板窗默认只有 450px，多一条 `board-sep` 会把板名挤没。 */}
          <button
            /* 最大化时**强制不置顶**（owner 2026-12-11：铺满整块屏的板子再置顶，
               就再也点不到别的窗口了）。这时按钮置灰、说清楚为什么。 */
            title={
              maxed
                ? t("board.top_maxed_tip")
                : boardTop
                  ? t("board.top_on_tip")
                  : t("board.top_off_tip")
            }
            className={boardTop && !maxed ? "on" : ""}
            disabled={maxed}
            onClick={toggleTop}
          >
            {boardTop ? (
              <Pin size={13} strokeWidth={1.8} />
            ) : (
              <PinOff size={13} strokeWidth={1.8} />
            )}
          </button>
          {/* 窗口三连：**顺序和图标照主界面标题栏**（`Chrome.tsx` 的 `.titlebar-controls`）——
              最小化 `−` / 最大化 `□` / 关闭 `×`，三个挨着放最右。
              以前这里是「最大化 → 最小化 → 关闭」，而且最小化用 `Minimize2`（四角向内），
              和主界面那条横线不是一个图标语言，和所有 Windows 窗口的顺序也是反的。
              图标改用**内联 svg**（不引 lucide）：只有这样线宽 / 尺寸才能和主界面逐像素一致，
              lucide 的 13px 图标和这里 12×12 的 svg 混在一起，粗细对不上。
              注意 `Maximize2` 是"画布 fit"（把图缩到刚好装下），**不是**这个 —— 别混。 */}
          <span className="board-sep" />
          <button title={t("board.min_tip")} onClick={() => void source.boardHide()}>
            <svg width="12" height="12" viewBox="0 0 12 12" aria-hidden>
              <path d="M2.5 6h7" stroke="currentColor" strokeWidth="1.2" strokeLinecap="round" />
            </svg>
          </button>
          <button
            title={maxed ? t("board.restore_tip") : t("board.max_tip")}
            onClick={() => {
              void source
                .winToggleMax()
                .catch(() => {})
                .finally(() => {
                  /* AM081-518：状态变了就通知 `useWindowMaxed` 立刻重读。
                     `resize` 可能比 Windows 真正翻转状态更早到，只靠它会让「置顶」
                     一直灰到重开板（`disabled={maxed}`）。 */
                  window.dispatchEvent(new Event("am-win-state"));
                });
            }}
          >
            {maxed ? (
              /* 还原：后面一个方框的右上两笔画出来，前面压一个完整的 —— 就是 Windows 还原键 */
              <svg width="12" height="12" viewBox="0 0 12 12" aria-hidden>
                <path d="M4.2 3.2h4.6v4.6" fill="none" stroke="currentColor" strokeWidth="1.1" />
                <rect
                  x="3.2"
                  y="4.2"
                  width="4.6"
                  height="4.6"
                  fill="none"
                  stroke="currentColor"
                  strokeWidth="1.1"
                />
              </svg>
            ) : (
              <svg width="12" height="12" viewBox="0 0 12 12" aria-hidden>
                <rect
                  x="2.5"
                  y="2.5"
                  width="7"
                  height="7"
                  fill="none"
                  stroke="currentColor"
                  strokeWidth="1.1"
                />
              </svg>
            )}
          </button>
          <button title={t("board.close_tip")} onClick={() => void source.boardClose()}>
            <X size={13} strokeWidth={1.8} />
          </button>
        </div>
      </div>

      {menu && (
        <ContextMenu
          state={{ x: menu.x, y: menu.y, items: menuItems }}
          onClose={() => setMenu(null)}
        />
      )}
    </div>
  );
}

/**
 * 一层标注的显示体。
 *
 * 位图倍率**跟当前缩放走**：放大之后按新倍率重画一遍，线框和文字才保持锐利；
 * 不重画的话就是一张被 CSS 拉大的旧图，放大到 200% 就糊了。
 * 重画的触发点是 `zoom`（画布缩放状态，wheel 里已经 rAF 节流过），
 * 所以滚轮缩放时最多每帧重画一次，代价是"当前可见的标注层数"级别，不是整块板。
 *
 * 马赛克例外：它不是画出来的，是盖在底图上的一层 `backdrop-filter`。
 * 选它而不是"把底图抓成像素再打块"，理由见 `.board-ann-mosaic` 的样式注释。
 */
function AnnLayerView({ layer, zoom }: { layer: AnnLayer; zoom: number }) {
  const ref = useRef<HTMLCanvasElement>(null);
  const mosaic = layer.op.t === "mosaic";

  useEffect(() => {
    const cv = ref.current;
    if (!cv || layer.op.t === "mosaic") return;
    const s = annBmpScale(layer.w, layer.h, zoom);
    const bw = Math.max(1, Math.round(layer.w * s));
    const bh = Math.max(1, Math.round(layer.h * s));
    if (cv.width !== bw) cv.width = bw;
    if (cv.height !== bh) cv.height = bh;
    const ctx = cv.getContext("2d");
    if (!ctx) return;
    ctx.setTransform(1, 0, 0, 1, 0, 0);
    ctx.clearRect(0, 0, cv.width, cv.height);
    ctx.scale(s, s);
    annDraw(ctx, layer.op);
  }, [layer, zoom]);

  if (layer.op.t === "mosaic") {
    /* 像素块靠 CSS 的网格叠色暗示；不用真像素化的原因见 `.board-ann-mosaic` 的注释
       （底图是视口懒挂载的 DOM <img>，重合成一遍既不可靠也会随图移动而过期） */
    return (
      <div
        className="board-ann-mosaic"
        style={{
          backdropFilter: `blur(${layer.op.blur}px)`,
          WebkitBackdropFilter: `blur(${layer.op.blur}px)`,
        }}
      />
    );
  }
  return <canvas className="board-ann-cv" ref={ref} />;
}