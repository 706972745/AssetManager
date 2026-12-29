/**
 * 应用根组件 —— 全局状态的**唯一**持有者 + 界面拼装。
 *
 * 只做三件事：持状态（prefs / 选中 / 筛选 / 弹层开关）、写副作用（IPC 调用、事件订阅、快捷键）、
 * 把 props 发给下面各组件。**具体界面不在这里写**：顶栏与详情在 `Chrome`，主视图在 `Views`。
 *
 * 坑：订阅类 effect 只挂载一次，闭包里拿到的是首次渲染的旧值，所以关键状态都另存一份 ref
 * （`prefsRef` / `toastRef`）。改状态前先看有没有对应 ref，别再直接用 state。
 */
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { onAppEvent, source } from "./data/source";
import { setActiveDock, useDockHover } from "./lib/dockHover";
import { revealSideDock } from "./lib/sideReveal";
import { isOwnDrag, setOwnDrag } from "./lib/ownDrag";
import { hotkeyBindings, loadHotkeys } from "./lib/hotkeys";
import { clearProgress, setProgress, useProgress } from "./lib/progressStore";
import { useEvent } from "./lib/useEvent";
import { useWindowMaxed } from "./lib/useWindowMaxed";
/* AM-0042：插件中心面板的自动更新常驻节拍（首次 60s / 之后 1h；闸门全在后端） */
import { useWorkshopPanelAutoUpdate } from "./lib/useWorkshopPanel";
import { UPDATE_RECHECK_TICK_MS, dueForUpdateCheck } from "./lib/updateGate";
/* AM-0055：插件宿主交互绑定（双击查看 / 缩略图 / 插件热键） */
import {
  getPluginBindings,
  isLoopbackPanelUrl,
  matchHotkey,
  setPluginBindings,
  viewerPluginFor,
} from "./lib/pluginBindings";
import { usePluginBindings } from "./lib/usePluginBindings";
import { openPluginPanel } from "./lib/pluginPanel";
import {
  applyMainBorder,
  applyShadowColor,
  clampUndoSteps,
  fmtCount,
  fmtNum,
  fmtSize,
  loadPrefs,
  savePrefs,
  type Asset,
  type DirNode,
  type AutoTag,
  type MovePolicy,
  type MoveProgress,
  type MoveResult,
  type Prefs,
  type TagCount,
  type TagGroup,
  type SnapshotRow,
  type SnapshotStats,
  type CollRow,
  type Query,
  type AutoRule,
  type ShelfItem,
  type ShelfKind,
  type ShelfPage,
  type ShelfRow,
  type ShelfTagTree,
  type ScanProgress,
  type ScanResult,
  type SortKey,
  type TrashEntry,
} from "./types";
import { AssetView, THUMB_PX, type ViewAsset, type ViewMode } from "./components/Views";
import { Detail, KINDS, TitleBar, TopBar } from "./components/Chrome";
import { TrashDetail, TrashMultiDetail, TrashView } from "./components/TrashView";
import { AboutView } from "./components/AboutView";
import { Settings, type SettingsKey } from "./components/Settings";
import { Shortcuts } from "./components/Shortcuts";
import { Tools, type ToolTab } from "./components/Tools";
import { CommandPalette, type Command } from "./components/CommandPalette";
import { Tree, loadActiveLib } from "./components/Tree";
import { Icon, Toaster, type ToastItem } from "./components/ui";
import { ContextMenu, type CtxItem, type CtxState } from "./components/ContextMenu";
import { TagPrompt } from "./components/TagPrompt";
import { TagDock } from "./components/TagDock";
import { CollDock } from "./components/CollDock";
import { SnapshotDock } from "./components/SnapshotDock";
import { SnapshotPrompt } from "./components/SnapshotPrompt";
/* AM-0003：截图「加到灵感板」的非模态回执条（只响应 board 这一条新去向） */
import { SnipReceipt } from "./components/SnipReceipt";
import { ShelfHead, loadHideMissing, saveHideMissing } from "./components/ShelfHead";
import { PruneDialog } from "./components/PruneDialog";
import { ResetDialog } from "./components/ResetDialog";
import { TagEdit } from "./components/TagEdit";
import { RuleCreate } from "./components/RuleCreate";
import { COLOR_LABEL, autoTagLabel, isAutoTag, loadDenied, saveDenied } from "./lib/tags";
import { activeLocale, t, useT } from "./lib/i18n";
import { useDialog } from "./components/Dialog";

/* ---------------- 0.8 分类：视图 DTO 适配（数据层是 shelves，视图层沿用旧形状） ----------------
   三块侧栏面板（TagDock / CollDock / SnapshotDock）的入参保持不变（TagCount / CollRow /
   SnapshotRow），把改动收在 App 这一层，等于"数据层换一套、视图层零风险"。 */

/** 「显示自动标签」（`prefs.autoTags`）**关掉**时传给视图的空内置清单（AM-0019）。
 *
 *  引用恒定很重要：`TagDock` 与 `TopBar` 都挂了 `memo`，每次给一个新的 `[]` 字面量
 *  会让浅比较失效（不会错，但整个侧栏/顶栏白重渲一遍）。
 *  注意**不能**拿它去顶 `TopBar` 的 `autoTags` —— 那份计数还供「类型 / 形状 / 格式」
 *  三个元数据筛选器用（见 `Chrome` 的 `showBuiltinAutoTags`）。 */
const NO_BUILTIN_AUTO: TagCount[] = [];

/** 侧栏一行显示的张数：rule 读 `rule_cnt`，其余读 `live_cnt`。
 *
 *  **返回 `number | null`：null = 未知**（没算出来 / 计数是脏的），绝不退回 `item_cnt` ——
 *  `item_cnt` 是**含占位卡**的行数，拿它顶上去等于把"找不到的"算成"在的"，侧栏数字就虚高
 *  （AM081-501：用户看到 48 张，进分类只有 31 张是活的）。
 *  显示的调用方一律走 `fmtCount()`（未知显示 `…`）。
 *
 *  TODO(AM081-508)：这里之后要不要在侧栏补 `· 缺 K` 后缀（快照/分组各自缺几张）属于
 *  侧栏信息密度与 SIDE-13 口径，待 owner 裁决，本轮不动。
 */
function shelfShownCount(r: ShelfRow): number | null {
  if (r.kind === "rule") return r.ruleCnt;
  return r.liveCnt;
}

function toCollRow(r: ShelfRow): CollRow {
  return { id: r.id, name: r.name, count: shelfShownCount(r), createdAt: r.createdAt };
}

function toSnapshotRow(r: ShelfRow): SnapshotRow {
  return {
    id: r.id,
    name: r.name,
    count: shelfShownCount(r),
    createdAt: r.createdAt,
    updatedAt: r.updatedAt,
  };
}

/** `ShelfItem` → 合成 `Asset`（分类视图的右键菜单 / 中键贴图用，AM081-529）。
 *
 *  分类筛选下主列表 `items` 是空的（`loadPage` 直接短路），全局右键 / 中键要认回
 *  0.8 分类视图现在也把活成员放进同一份 `items`（优先用 `assetsByIds` 补全成真 `Asset`）；
 *  这里只是补全失败时的兜底壳，填菜单/贴图真正会读的字段；`path` 的拼法跟后端
 *  `join_dir_name` 一致（`dir_path` + `\\` + `name`）。 */
function shelfItemAsAsset(it: ShelfItem): Asset {
  const dir = it.dirPath.replace(/[\\/]+$/, "");
  const path = dir ? `${dir}\\${it.name}` : it.name;
  return {
    id: it.gid ?? 0,
    dirId: 0,
    name: it.name,
    ext: it.ext,
    kind: 0,
    size: it.size,
    mtime: it.mtime,
    addedAt: it.addedAt,
    width: it.w,
    height: it.h,
    thumbState: 0,
    quality: 0,
    path,
    rating: 0,
    note: "",
    sourceUrl: "",
    palette: "",
    color: "",
  };
}

/** 缺失占位卡 → 合成 `Asset`（带 `ph` 标记）。
 *
 *  分类视图现在统一走主界面 `AssetView`：布局要按位置摆占位卡，所以占位卡也作为
 *  一条「卡」进同一份排版数组。`id` 取负值（`seq` 在分类内唯一、正常 gid 恒正），
 *  不会和真素材撞 key；`ph` 非空 = 占位卡（不可选 / 不可拖 / 不进灯箱 / 不查标签）。 */
function placeholderAsAsset(it: ShelfItem): ViewAsset {
  return {
    id: -Math.abs(it.seq) - 1,
    dirId: 0,
    name: it.name,
    ext: it.ext,
    kind: 0,
    size: it.size,
    mtime: it.mtime,
    addedAt: it.addedAt,
    width: it.w,
    height: it.h,
    thumbState: 0,
    quality: 0,
    path: "",
    rating: 0,
    note: "",
    sourceUrl: "",
    palette: "",
    color: "",
    ph: it,
  };
}

/** 从标签树派生三份视图 DTO（手工标签 / **用户规则 shelf** / 标签分组）。
 *
 *  ⚠️ AM-0015：这里的第二份是 `kind='rule'` 的**用户自建**规则 shelf（名字是用户起的），
 *  不是内置的 `fmt:/kind:/place:/orient:/size:` 五维度自动标签 —— 后者**不在 shelves 里**，
 *  由 `source.autoTags()`（后端 `db::auto_tag_counts` 按素材列实时聚合）单独取。
 *  两套语义必须分开：规则 shelf 能改名/改规则/删，内置的只能筛、只能否决。 */
function deriveSideFromTree(tree: ShelfTagTree): {
  tags: TagCount[];
  ruleTags: TagCount[];
  tagGroups: TagGroup[];
} {
  const tags: TagCount[] = [];
  const ruleTags: TagCount[] = [];
  /** `count` 允许 `null`（未知）—— 拿 `itemCnt` 回退会把占位卡算成"在的"，标签数字虚高 */
  const push = (leafName: string, kind: string, count: number | null, color: string | null, group: string | null) => {
    const tc: TagCount = { name: leafName, count, color, group };
    if (kind === "rule") ruleTags.push(tc);
    else tags.push(tc);
  };
  for (const g of tree.groups) {
    for (const l of g.shelves) {
      /* 后端 `TagLeaf` 序列化字段是 `shownCnt`（D1：rule→rule_cnt，其余→live_cnt）；
         以前这里读不存在的 `ruleCnt/liveCnt` → undefined → 侧栏标签计数恒为「…」(AM081-534) */
      push(l.name, l.kind, l.shownCnt, l.color, g.name);
    }
  }
  for (const l of tree.ungrouped) {
    push(l.name, l.kind, l.shownCnt, l.color, null);
  }
  const tagGroups: TagGroup[] = tree.groups.map((g) => ({
    name: g.name,
    color: g.color,
    count: g.shelves.reduce((n, l) => n + (l.shownCnt ?? l.itemCnt), 0),
    tags: g.shelves.length,
  }));
  return { tags, ruleTags, tagGroups };
}


/**
 * 类型筛选 → 后端 `kinds` 数组。**从 `Chrome.KINDS` 派生**，不再另存一份
 * （方案 §4.7：以前 `Chrome.tsx` 和这里各有一张 5 行的表，加一种类型要改两处）。
 */
const KINDS_OF: Record<string, number[] | null> = Object.fromEntries(
  KINDS.map((k) => [k.key, k.kinds])
);

/** 阈值确认的口径（规格 §3.8）：移动 > 100 个或 > 2GB、删除 > 20 个，都要再问一次 */
const CONFIRM_MOVE_COUNT = 100;
const CONFIRM_MOVE_BYTES = 2 * 1024 ** 3;
const CONFIRM_DELETE_COUNT = 20;
/** 最多几个素材库（与 FontManager 的「多库最多 3 个」同一口径） */
const MAX_LIBS = 3;
/** 全局 id 的库号位移（与 `core/src/ids.rs` 的 LIB_SHIFT 一致）。
 *  来源提示要从素材 id 反推"它属于哪个库"，用除法而不是位运算：
 *  JS 的位运算会截成 32 位有符号，过 2^31 就错了。 */
const LIB_SHIFT = 40;
const libIdOf = (g: number) => Math.floor(g / 2 ** LIB_SHIFT);
/** 批量操作的每片大小：一次丢几千个路径给 Shell，回收站 API 会卡住好几十秒 */
const CHUNK = 200;
/** `am://drag-move` push 通道的静默阈值：push 是 16ms 一拍，50ms 内来过就说明它活着，
 *  这一帧不必再走 `cursorPosition` 轮询；push 真丢了时 50ms 后轮询自动接管。 */
const DRAG_PUSH_QUIET_MS = 50;
/** 自有拖拽（OLE 交接）结束后，`ownDrag` 标记再留一小段宽限窗（AM081-525）：
 *  WebView2 自己的 drop 事件走 Chromium 渲染进程的异步通道，实测常比
 *  `am://drag-end` 晚到 —— 那一刻只能靠 `isOwnDrag` 认出「是自己拖回来的」。
 *  宽限要短：过了这一会儿，用户从资源管理器真的把同一个文件拖进来仍算外部导入。 */
const OWN_DRAG_LINGER_MS = 1500;

/** 路径比较用的归一（大小写 + 斜杠 + 末尾反斜杠）：与后端 `norm_path` 同口径。
 *  AM-0025：删完文件夹要判断"当前正在看的目录是不是被删的那个（或它的子目录）"。 */
const normP = (s: string) => s.replace(/\//g, "\\").replace(/\\+$/, "").toLowerCase();
/** `child` 等于 `parent` 或在它之下 */
const inPath = (child: string, parent: string) => {
  const c = normP(child);
  const q = normP(parent);
  return c === q || c.startsWith(`${q}\\`);
};

/**
 * 现在是不是「用户想复制文字」的语境。
 *
 * 有文字选区、或焦点在**文本**输入框里时，Ctrl+C 必须原样交给浏览器 ——
 * 否则会出现「我想复制一段文字，结果它把 10 张原图塞进了剪贴板」。
 * 这条闸先于「复制原文件」生效（0.4.25）。
 *
 * ⚠️ AM-0038：判据必须是 `isTextEntry`，**不是**「tagName 是 INPUT」。
 * 以前写成 `tag === "INPUT"`，于是顶栏那根 `<input type="range">`（缩略图尺寸滑杆）
 * 和 checkbox 也被算成文本框：点过滑杆之后焦点留在它身上，Ctrl+C 被这条闸判成
 * 「在复制文字」→ 静默 return，用户看到的就是「选中素材按 Ctrl+C 用不了」。
 */
function textCopyContext(): boolean {
  if (isTextEntry(document.activeElement as HTMLElement | null)) return true;
  const sel = window.getSelection();
  return !!sel && !sel.isCollapsed && sel.toString().trim().length > 0;
}

/** `<input>` 里「能敲字」的 type（不写 type 时浏览器默认就是 text）。 */
const TEXT_INPUT_TYPES = new Set([
  "",
  "text",
  "search",
  "url",
  "tel",
  "email",
  "password",
  "number",
  "date",
  "datetime-local",
  "month",
  "week",
  "time",
]);

/**
 * 焦点是不是在这个「能编辑文字」的控件里（文本 input / textarea / contenteditable）。
 *
 * 只认文本控件，**不认** range / checkbox / radio / file / color / button 这些
 * 「只是个控件、没有文字可复制」的 input —— 它们不该把全局快捷键（Ctrl+C / Ctrl+Z /
 * Ctrl+A…）一起按死（AM-0038）。
 */
function isTextEntry(el: HTMLElement | null): boolean {
  if (!el) return false;
  const tag = (el.tagName || "").toUpperCase();
  if (tag === "TEXTAREA") return true;
  if (el.isContentEditable) return true;
  if (tag !== "INPUT") return false;
  const ty = ((el as HTMLInputElement).type || "text").toLowerCase();
  return TEXT_INPUT_TYPES.has(ty);
}

let toastSeq = 1;

/**
 * 拖拽落点。窗口内拖动（拖素材）和从资源管理器拖文件**共用同一套判定**：
 * `dropTargetOf` 只答"指针下面是哪里"，内部拖拽照旧走 `dropHit` 的动作，
 * 外部文件则先导入再按同一个落点建关联 —— 否则两边各写一遍选择器，
 * 改了一个漏另一个（分组面板复用 `.tag-dock` 样式那次就这么错过一次）。
 */
type DropTarget =
  | { kind: "head"; which: string }
  | { kind: "tag"; tag: string }
  | { kind: "coll"; id: number }
  | { kind: "snap"; id: number }
  | { kind: "dir"; path: string }
  /* 侧栏「回收站」行：拖素材到这里 = 移到回收站（和右键「移到回收站」同一个确认框） */
  | { kind: "trash" }
  | { kind: "titlebar" }
  /* 明确「这里不能放」的落点：`reason` 是给用户看的那句话选哪一条用的
     （目前只有 `auto`：自动标签由规则推导，手工塞不进去）。 */
  | { kind: "deny"; reason: string }
  | null;

/** 「把图片加入快照」弹层的四种来源（见 `snapPromptProps`） */
type SnapPromptState =
  | { mode: "tag"; tag: string; count?: number }
  | { mode: "ids"; ids: number[] }
  | { mode: "merge"; srcId: number }
  | { mode: "diff"; srcId: number };

/**
 * 四种入口 → 同一张卡片的文案。
 *
 * 合并 / 差集**不给新建**（名字由两份快照的名字拼出来）：否则用户会以为还得自己起名，
 * 而自己起名这件事在这两个动作里没有语义。
 */
function snapPromptProps(p: SnapPromptState, snaps: SnapshotRow[]) {
  const nameOf = (id: number) =>
    snaps.find((s) => s.id === id)?.name ?? t("app.common.this_snapshot");
  if (p.mode === "ids") {
    return {
      title: t("app.dialog.snap_add_selected"),
      lead: (
        <>
          {t("app.dialog.snap_add_selected_a")} <b>{p.ids.length}</b>{" "}
          {t("app.dialog.snap_add_selected_b")}
        </>
      ),
      picksHint: t("app.dialog.snap_pick_existing"),
      excludeIds: undefined as number[] | undefined,
      canCreate: true,
    };
  }
  if (p.mode === "merge") {
    return {
      title: t("app.dialog.snap_merge_title"),
      lead: (
        <>
          {t("app.dialog.snap_merge_a", { name: nameOf(p.srcId) })}
          <b>{t("app.dialog.snap_merge_pick")}</b>
          {t("app.dialog.snap_merge_b")}
          <b>{t("app.dialog.snap_merge_new")}</b>
          {t("app.dialog.snap_merge_c")}
        </>
      ),
      picksHint: t("app.dialog.snap_merge_hint"),
      excludeIds: [p.srcId],
      canCreate: false,
    };
  }
  if (p.mode === "diff") {
    return {
      title: t("app.dialog.snap_diff_title"),
      lead: (
        <>
          {t("app.dialog.snap_diff_a", { name: nameOf(p.srcId) })}
          <b>{t("app.dialog.snap_diff_remove")}</b>
          {t("app.dialog.snap_diff_b")}
        </>
      ),
      picksHint: t("app.dialog.snap_diff_hint"),
      excludeIds: [p.srcId],
      canCreate: false,
    };
  }
  return {
    title: t("app.dialog.snap_add_images"),
    lead: (
      <>
        {t("app.dialog.snap_tag_a", { tag: p.tag })}
        {typeof p.count === "number"
          ? t("app.dialog.snap_tag_count", { count: fmtCount(p.count) })
          : t("app.dialog.snap_tag_some")}
        {t("app.dialog.snap_tag_b")}
      </>
    ),
    picksHint: t("app.dialog.snap_pick_existing"),
    excludeIds: undefined as number[] | undefined,
    canCreate: true,
  };
}

/** 素材右键「插件 ›」最多列这么多项（AM-0039）。
 *  二级面板（`.ctx-sub`）只贴边不滚动 —— 再多就会顶出窗口下缘；插件太多是
 *  插件中心（M3）要解决的问题，不是右键菜单。 */
const MAX_PLUGIN_MENUS = 12;

export default function App() {
  const t = useT();
  /* 当前解析出来的语言：`cmds` 是 useMemo 里**渲染期**算出来的文案，
     只靠 useT() 触发重渲染不会让它失效（依赖没变就返回缓存）——换语言后
     命令面板会一直显示旧语言。把它列进依赖，语言一变就重算。 */
  const locale = activeLocale();

  /* 偏好先读出来：默认档位/视图在首屏就要用上，不能等设置面板打开过一次 */
  const [prefs, setPrefs] = useState<Prefs>(() => loadPrefs());
  /* prefs 的最新值镜像：启动检查更新的 effect 只挂载一次，闭包里拿到的 prefs
     永远是首帧那份 —— 用户在设置里关掉「自动检查」之后，那个 6 小时一次的
     tick 还会按旧值继续打接口。走 ref 读最新的。 */
  const prefsRef = useRef(prefs);
  prefsRef.current = prefs;

  /* 把偏好推一份给后端（`ui-prefs.json`）。AM-0023 起**抽成函数**：除了启动那一次，
     用户每次改偏好（`applyPrefs`/`patchPrefs`）也要再推 —— 灵感板窗读不到主窗
     localStorage，它的「撤销步数」只能从这个文件里拿（`am_ui_prefs_get`）。 */
  const pushUiPrefs = useCallback((p: Prefs) => {
    void source
      .uiPrefsSet({
        closeToTray: p.closeToTray,
        startMinimized: p.startMinimized,
        uiScale: p.uiScale,
        trashRetentionDays: p.trashRetentionDays,
        shadowColor: p.shadowColor,
        peekSize: p.peekSize,
        undoSteps: clampUndoSteps(p.undoSteps),
      })
      .catch(() => {});
  }, []);

  /* 启动时把「界面缩放 / 关闭到托盘 / 启动时最小化」推给后端一次（0.3.30）。
     为什么需要这一推：后端在 setup 里读的是 `ui-prefs.json`，而用户偏好的
     真正来源是 localStorage —— 重装、换机器、或 json 被清掉时两边会不一致，
     以 localStorage 为准再推一次最省事（推完 json 也就补上了）。 */
  useEffect(() => {
    pushUiPrefs(prefs);
    void source.setUiScale(prefs.uiScale).catch(() => {});
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);
  /** 启动时静默查到的可更新版本号（null = 没有新版 / 没查）；只用于设置里的一个小圆点 */
  const [updateAvailable, setUpdateAvailable] = useState<string | null>(null);
  const [view, setView] = useState<ViewMode>(prefs.view);
  const [sizeIndex, setSizeIndex] = useState(prefs.size);
  /* `?settings=cache|appearance|…` 直接打开设置并定位到某一页。
     只给 QA / 截图用（真机启动 URL 没有 query，所以不影响用户）；
     有了它就不用模拟点击去截设置面板 —— 模拟输入在这台机器上会撞中文输入法。 */
  const bootSection = useMemo(() => {
    const s = new URLSearchParams(location.search).get("settings");
    return s ? (s as SettingsKey) : undefined;
  }, []);
  const [settingsOpen, setSettingsOpen] = useState(() => !!bootSection);
  /* 维护对话框（0.8）：清理无主占位 / 重置分类数据。入口在设置 →「维护」。 */
  const [showPrune, setShowPrune] = useState(false);
  const [showReset, setShowReset] = useState(false);
  const [shortcutsOpen, setShortcutsOpen] = useState(false);
  /** 命令面板（T27）：Ctrl/⌘ + K 唤起 */
  const [cmdkOpen, setCmdkOpen] = useState(false);
  const [sort, setSort] = useState<SortKey>("mtime_desc");
  /* 分类视图（分组 / 快照 / 标签）自己的排序：默认 `seq` = 成员顺序（沿用 0.8 shelf 设计）；
     与资源库的 `sort` 分开，退出分类视图互不污染（AM-0031）。 */
  const [shelfSort, setShelfSort] = useState<SortKey>("seq");
  const [kindKey, setKindKey] = useState("all");
  const [text, setText] = useState("");
  const [debounced, setDebounced] = useState("");
  const [dir, setDir] = useState<DirNode | null>(null);
  const [items, setItems] = useState<Asset[]>([]);
  const [cursor, setCursor] = useState<[number, number] | null>(null);
  const [done, setDone] = useState(false);
  const [loading, setLoading] = useState(false);
  const [selected, setSelected] = useState<Asset | null>(null);
  /** 正在改名的素材 id（owner 2026-11-17：改名**只**在详情顶栏就地做，不弹窗）。
   *  右键菜单 / 操作区的「重命名」都只是把它设上，然后聚焦到顶栏那个输入框。 */
  const [renameId, setRenameId] = useState<number | null>(null);
  /** 主内容区是哪个页面：素材列表 / 回收站 / 关于（侧栏底栏切换） */
  const [page, setPage] = useState<"assets" | "trash" | "about">("assets");
  const [trash, setTrash] = useState<TrashEntry[]>([]);
  /* 回收站：选中哪一条 / id→预览地址 / 按扩展名筛（0.3.29）
     `trashSel` 是详情面板盯的那条，`trashSelIds` 才是批量动作的集合 ——
     和网格一样分开存，Ctrl 取消勾选时详情不至于跟着闪空。 */
  const [trashSel, setTrashSel] = useState<string | null>(null);
  const [trashSelIds, setTrashSelIds] = useState<Set<string>>(new Set());
  /** Shift 连选的锚点（上一次单击的那条） */
  const trashAnchor = useRef<string | null>(null);
  const [trashThumbs, setTrashThumbs] = useState<Record<string, string>>({});
  const [trashFormat, setTrashFormat] = useState<string | null>(null);
  /** 多选集合（T11）：详情面板盯 `selected`，批量操作作用于这个集合 */
  const [selectedIds, setSelectedIds] = useState<Set<number>>(new Set());
  const [toasts, setToasts] = useState<ToastItem[]>([]);
  const [busy, setBusy] = useState(false);
  const [lightbox, setLightbox] = useState<number | null>(null);
  /* AM-0055：生效的插件绑定表（open/thumb/hotkeys）。plugins:changed 时重拉，见下面的 effect */
  const bindings = usePluginBindings();
  /** 灯箱的换图入口（由 Lightbox 注册，带逐帧闸门）。全局方向键都从这里走 */
  const lightNav = useRef<((dir: number) => void) | null>(null);
  const [refreshKey, setRefreshKey] = useState(0);
  /* ---------- 标签（2026-11-16）：手动落库、自动运行时推导 ---------- */
  /** 正在按哪个标签筛（null = 不筛）。0.5.7 起点标签 = **按名字跨所有库合并**
      （同名标签每个库各建一份，id 不同；后端按库逐个换算后合并分页）。
      普通浏览（目录/搜索/颜色/评分）仍然只查当前库。 */
  const [tagFilter, setTagFilter] = useState<string | null>(null);
  /** 正在筛的是不是**内置默认自动标签**（`fmt:` / `kind:` / `place:` / `orient:` / `size:`，AM-0015）。
   *
   *  它和"标签 / 规则 shelf"完全是两条路：
   *   · 内置自动标签**不是 shelf**（不建、不写库、不进 `shelves`）；
   *   · 筛选走 `AssetQuery.autoTag` → 后端 `autotag::parse_filter` 在 SQL 里翻成列条件，
   *     跨库、可叠加排序/搜索/颜色/评分；
   *   · 视图落回 `AssetView`（不是 `ShelfView`）。
   *  判定只看**命名空间**，不看它有没有出现在 `autoTagCounts` 里 —— 计数为 0 的桶侧栏不显示，
   *  但用户仍可能通过顶栏/详情点到一个 0 命中的内置标签（那该是空列表，不是"没筛")。 */
  const tagFilterIsAuto = tagFilter !== null && isAutoTag(tagFilter);
  /* 颜色筛选（T24）：色桶键；colorCounts 是侧栏口径的"每种颜色多少张" */
  const [colorFilter, setColorFilter] = useState<string | null>(null);
  const [colorCounts, setColorCounts] = useState<[string, number][]>([]);
  /** 评分下限（筛选菜单里的「评分」段；1–5 星，null = 不筛） */
  const [ratingFilter, setRatingFilter] = useState<number | null>(null);
  /* 工具面板（重复 / 丢失引用 / 批量重命名） */
  const [tools, setTools] = useState<{ tab: ToolTab } | null>(null);
  const [tags, setTags] = useState<TagCount[]>([]);
  const [tagGroups, setTagGroups] = useState<TagGroup[]>([]);
  /* 分组（0.2.x）：侧栏里紧贴标签面板上方那一段（位置/样式照 FontManager）。
     0.5.7 起点分组 = 查**分组所属的那个库**（与当前选中的库无关）；同名分组不合并。 */
  const [colls, setColls] = useState<CollRow[]>([]);
  const [collFilter, setCollFilter] = useState<number | null>(null);
  /* 快照（0.12.0）：侧栏一块，右上的 + / 右键头部可以新建、导入 */
  const [snaps, setSnaps] = useState<SnapshotRow[]>([]);
  /** 正按哪份快照筛（null = 不筛）。快照**仍跨库**：快照本身就是跨库收集的一批，
     这点和标签/分组不同，别顺手改成"当前库内" */
  const [snapFilter, setSnapFilter] = useState<number | null>(null);
  /* 分类视图的"重载信号"：重算完计数 / 成员在别处变了就 +1，让**已经开着的**
     分类视图重新拉第一页（AM081-514/529/530）。放在筛选 state 旁边：
     下面几个 effect 的依赖数组要用到它。 */
  const [shelfEpoch, setShelfEpoch] = useState(0);
  /** 分类视图的成员原始页（含缺失占位，顺序 = 成员 seq）。活素材进 `items`（真 `Asset`），
   *  占位卡只在渲染时按这份顺序穿插回原位（`viewItems`），不参与选择 / 批量 / 灯箱。 */
  const [shelfRaw, setShelfRaw] = useState<ShelfItem[]>([]);
  /** 分类视图头部计数三态：`loaded` 前不显示 0 项；`live === null` 显示「计数 …」。 */
  const [shelfMeta, setShelfMeta] = useState<{
    loaded: boolean;
    total: number;
    live: number | null;
    error: string | null;
  }>({ loaded: false, total: 0, live: null, error: null });
  /** 「隐藏缺失项」：只过滤渲染、不改数据（本地偏好，key 同 0.8 分类视图）。 */
  const [shelfHideMissing, setShelfHideMissing] = useState(loadHideMissing);
  /** 记了多少条 / 现在找得回几张（只在打开快照时拉一次，走 core 的哈希缓存） */
  const [snapStats, setSnapStats] = useState<SnapshotStats | null>(null);
  /** 库根清单：只用于两件事 —— 「来自哪个库」的来源提示、
   *  以及判断当前筛选的分组/快照所属库是不是已经被移除（否则会误显示成"空的"）。 */
  const [libRoots, setLibRoots] = useState<DirNode[]>([]);
  /** 库清单至少拉成功过一次 —— 没拉回来之前不能断言"这个库被移除了" */
  const [, setLibsReady] = useState(false);
  /* 新建 / 改名都是**侧栏就地输入**（照 FontManager，不弹窗）：状态放这里，
     因为「Ctrl+K → 新建快照」和快照右键「改名」都要能把它打开。 */
  const [snapCreating, setSnapCreating] = useState(false);
  /** p15：主界面右键「新建分组」递进 CollDock 的就地输入令牌（自增一次 = 开一次） */
  const [collStart, setCollStart] = useState(0);
  /* p15（owner 18:47）：新建分组 / 快照 / 标签 / 自动标签 → 侧栏与对应面板临时展开，
     新行可见（限时 3s；指针移进去后由常规 activeDock/focusHold 接管）。 */
  const startSnapCreate = useEvent(() => {
    revealSideDock("snapshots");
    if (!snapCreating) setSnapCreating(true);
  });
  const startCollCreate = useEvent(() => {
    revealSideDock("collections");
    setCollStart((n) => n + 1);
  });
  const [snapRenaming, setSnapRenaming] = useState<{ id: number; name: string } | null>(null);
  /**
   * 「把图片加入快照」那一层弹层的状态（要选目标快照，弹层比就地输入合适）。
   *
   * 四种来源共用同一张卡片（0.1.18 起）：
   * - `tag`   标签右键 → 把这个标签下的图加进去
   * - `ids`   选中素材 → 加入快照（批量条 / 右键菜单）
   * - `merge` 快照右键 → 并入另一份快照（并集）
   * - `diff`  快照右键 → 与另一份做差集（新建）
   */
  const [snapPrompt, setSnapPrompt] = useState<SnapPromptState | null>(null);
  /** 正在编辑的标签/分组（null = 没开编辑卡） */
  /** 右键菜单点了「重命名」时递给 CollDock 的 id（它自己进就地输入） */
  const [collRenameId, setCollRenameId] = useState<number | null>(null);
  const [tagEdit, setTagEdit] = useState<
    { kind: "tag" | "group" | "rule"; name: string; x: number; y: number } | null
  >(null);
  /** 新建自动标签（`kind='rule'`）的卡片位置（null = 没开，AM081-532） */
  const [ruleCreate, setRuleCreate] = useState<{ x: number; y: number } | null>(null);
  /** 正在编辑的标签的自动规则（T34）：null = 没有规则 */
  const [tagRule, setTagRuleState] = useState<AutoRule | null>(null);
  const [autoTagCounts, setAutoTagCounts] = useState<TagCount[]>([]);
  /** **用户自建**的规则 shelf（`kind='rule'`，AM081-532/533）：名字是用户起的，
   *  可改名 / 改规则 / 删，点开走 ShelfView 的 rule 分支。
   *  AM-0015 起与内置自动标签（`autoTagCounts`，5 维度、不写库）严格分开。 */
  const [ruleTags, setRuleTags] = useState<TagCount[]>([]);
  /** 规则 shelf 的名字集合：回调里同步区分"这条是规则还是手工标签"
   *  （与 `ruleTags` 同步在 `reloadSideLists` 里刷新；AM081-532） */
  const ruleNamesRef = useRef<Set<string>>(new Set());
  /* 名字 → shelf id 的反查（0.8：分类操作一律按 id，界面按名字/分组名拿到 id 再调）。
     用 ref 而不是 state：回调里要**同步**读当前映射，不必为它加一圈依赖。
     与 `tags`/`tagGroups` 一起在 `reloadSideLists` 里刷新（同一份 tree 派生）。 */
  const tagIdRef = useRef<Map<string, number>>(new Map());
  const groupIdRef = useRef<Map<string, number>>(new Map());
  /** 标签筛选 → shelf id 的异步解析结果（`tagIdRef` 里没有时由 effect 兜底建出）。
   *  渲染时优先读 `tagIdRef`（同步、无闪烁），没有再退回这个 state。 */
  const [tagShelfIdState, setTagShelfIdState] = useState<number | null>(null);
  /** 解析失败（建不出来）→ 落回 AssetView 并提示一次，绝不用 id=0 调后端。 */
  const [tagShelfMiss, setTagShelfMiss] = useState(false);
  /** 当前页素材的手工标签：id → 标签数组（一次 IPC 拿一页，不逐行查） */
  const [tagMap, setTagMap] = useState<Map<number, string[]>>(new Map());
  /** 批量打标签弹窗的目标（null = 关着） */
  const [tagPrompt, setTagPrompt] = useState<{ ids: number[] } | null>(null);
  /** 自动标签的否决名单（本地偏好） */
  const [denied, setDenied] = useState<Set<string>>(() => loadDenied());
  /** 选中素材的自动标签（后端推导 + 手工优先） */
  const [selectedAuto, setSelectedAuto] = useState<AutoTag[]>([]);
  const [ctx, setCtx] = useState<CtxState | null>(null);
  /* 0.4.24：主界面右键 = 在鼠标旁弹详情（不再让右侧详情栏常驻占位）。
     非空即浮层开启，坐标就是右键点；菜单挪到 Shift+右键。 */
  const [detailPop, setDetailPop] = useState<{ x: number; y: number } | null>(null);
  /** 有外部文件正被拖进窗口：只驱动那条居中提示，真正动作在 drop 时才做 */
  const [externalDrag, setExternalDrag] = useState(false);
  /* 扫描 / 批量进度**不在这里**：后端分别每 120ms / 100ms 推一次，放 App state 会把整棵树
     按 8–10Hz 重渲（而真正变的只有底部那条进度条）。它们住在 `lib/progressStore`，
     由底部的 `ProgressStrip` 自己订阅——取消按钮等要读的人也从那个 store 取。 */

  const reqRef = useRef(0);
  const dirRef = useRef<DirNode | null>(null);
  dirRef.current = dir;
  /* 库根清单的同步快照：外部文件落到标题栏时要换算"当前库根"，
     而拖放事件订阅是长期存活的闭包，读 state 会拿到挂载那一刻的旧值 */
  const libRootsRef = useRef<DirNode[]>([]);
  libRootsRef.current = libRoots;
  const dragPaths = useRef<string[] | null>(null);
  const dragPreview = useRef<number | null>(null);
  /** 拖动时"这一批是谁"（库内 id）。
   *  系统拖放（CF_HDROP）只带得走文件路径，松手回头看落点时拿不到 id，
   *  而"拖到标签 / 分组 / 快照"要的正是 id（只建关联，不碰文件）。 */
  const dragIds = useRef<number[] | null>(null);
  /** 拖拽跟手浮层的 DOM（命令式创建：起拖那一帧必须立刻可见，走 React state 会晚一帧） */
  const ghostEl = useRef<HTMLDivElement | null>(null);
  /** 当前高亮的那一行落点（同一时刻只能有一个） */
  const hotRef = useRef<HTMLElement | null>(null);
  /** 最后一次 markDropAt 的指针位置：面板展开动画期间重估落点用 */
  const lastPt = useRef<{ x: number; y: number } | null>(null);
  /* 订阅 activeDock：面板切换/展开时触发下面的 rAF 重估 */
  const activeDockNow = useDockHover();
  const dlg = useDialog();
  const askRef = useRef(dlg.ask);
  askRef.current = dlg.ask;
  /** 上一次点击的锚点（Shift 连滑要用）：id + 当时的完整列表快照 */
  const lastPick = useRef<number | null>(null);
  const shelfCursorRef = useRef<number | null>(null);
  const shelfRuleCursorRef = useRef<string | null>(null);
  /** 筛选/排序查询（`am_shelf_query`）的游标 `[排序键, gid]`（AM-0031） */
  const shelfQueryCursorRef = useRef<[number, number] | null>(null);
  const shelfSeqSeen = useRef<Set<number>>(new Set());
  const itemsRef = useRef<Asset[]>([]);
  itemsRef.current = items;
  /** 列表**怎么变的**：给下面的标签增量回填用。
   *  reset = 整份换掉（换库 / 换筛选 / 重新扫描）→ 全量对账；
   *  append = 末尾追加一页 → 只补新增的 id；
   *  patch = 只改字段（评分 / 注释 / 来源），id 集合不变 → 一个请求都不发。
   *  默认 reset：首屏第一份列表必须全量拿标签。 */
  const itemsMode = useRef<"reset" | "append" | "patch" | null>("reset");
  /** 上一次「复制原文件」的时刻（performance.now）：400ms 内的重复触发只算一次 */
  const lastCopyAt = useRef(0);

  /* 提示条：内容镜像一份在 ref 里 —— 合并判断必须**同步**拿到"最后一条是谁"，
     放进 setState 的 updater 里读不到（updater 是渲染阶段才跑的，StrictMode 还会跑两遍）。 */
  const toastsRef = useRef<ToastItem[]>([]);
  const toastTimers = useRef(new Map<number, number>());

  const toast = useCallback((title: string, err = false, detail?: string) => {
    const commit = (list: ToastItem[]) => {
      toastsRef.current = list;
      setToasts(list);
    };
    /* 到期自动收（合并时要先 clear 再重设，否则第 3 次点击那条会突然整块消失） */
    const arm = (id: number) => {
      window.clearTimeout(toastTimers.current.get(id));
      toastTimers.current.set(
        id,
        window.setTimeout(() => {
          toastTimers.current.delete(id);
          commit(toastsRef.current.filter((x) => x.id !== id));
        }, 3600)
      );
    };

    /* 连续同一条提示合并成一条 + `×N` 角标（FontManager 同一套）：
       连点三次「复制文件名」不该在屏幕右边堆三块，看的人只想知道"复制了三次"。
       只跟**最后一条**比，不全表扫描 —— A→B→A 应该是三条，合成一条会让人以为中间那次没发生。 */
    const list = toastsRef.current;
    const last = list[list.length - 1];
    if (
      last &&
      last.title === title &&
      (last.detail ?? "") === (detail ?? "") &&
      !!last.error === !!err
    ) {
      commit(list.map((x) => (x.id === last.id ? { ...x, count: x.count + 1 } : x)));
      arm(last.id);
      return;
    }

    const id = toastSeq++;
    const next = [...list, { id, title, detail, error: err, count: 1 }];
    /* 超过 4 条从最旧那条收，顺手清掉它的计时器（不清就是泄漏） */
    for (const gone of next.slice(0, Math.max(0, next.length - 4))) {
      window.clearTimeout(toastTimers.current.get(gone.id));
      toastTimers.current.delete(gone.id);
    }
    commit(next.slice(-4));
    arm(id);
  }, []);

  /* ---------------- 插件中心面板自动更新（AM-0042 · M3） ----------------
     后端**没有定时器**（design D-09）：进程不重启就再也不查 = 等于没有自动更新，
     所以这条常驻节拍挂在这里（首次 60 秒、之后每 1 小时）。三道闸（开关关 / 面板没装 /
     6 小时 TTL）与 in-flight 互斥全在后端，多调只会拿回 `checked:false`。
     只有 `updated === true` 才会走到回调 —— 那时候后端已经把旧面板窗口关了。 */
  useWorkshopPanelAutoUpdate((version) => {
    toast(t("app.toast.pluginCenterUpdated", { version }));
  });

  /* ---------------- 插件事件桥（AM-0039） ----------------
     `plugin:toast` → 主窗 toast（插件发来的是人话，不贴堆栈）；
     `plugin:progress` → 底部进度条（复用 `progressStore` 的 batch 槽，不另造一条）。
     结束（`running=false`）时文字要在条上停 5 秒再收 —— 定时器存 ref，新进度先清旧的，
     免得定时器到点把真实搬迁进度的 `batch` 擦掉。 */
  const pluginProgTimer = useRef<number | null>(null);
  useEffect(() => {
    const offToast = onAppEvent<{ pluginId: string; message: string }>("plugin:toast", (p) => {
      if (p?.message) toast(p.message);
    });
    const offProg = onAppEvent<{
      pluginId: string;
      text: string;
      percent: number | null;
      running: boolean;
    }>("plugin:progress", (p) => {
      if (pluginProgTimer.current !== null) {
        window.clearTimeout(pluginProgTimer.current);
        pluginProgTimer.current = null;
      }
      const label = p?.text ?? "";
      const done = Math.max(0, Math.min(100, Math.round(p?.percent ?? 0)));
      if (p?.running) {
        setProgress("batch", { done, total: 100, label });
      } else {
        setProgress("batch", { done: 100, total: 100, label });
        pluginProgTimer.current = window.setTimeout(() => {
          pluginProgTimer.current = null;
          clearProgress("batch");
        }, 5000);
      }
    });
    return () => {
      offToast();
      offProg();
      if (pluginProgTimer.current !== null) {
        window.clearTimeout(pluginProgTimer.current);
        pluginProgTimer.current = null;
      }
    };
  }, [toast]);

  /* AM-0055：插件宿主交互绑定表（双击查看 / 缩略图可预览 / 插件热键）。
     启动拉一次 + 每次 `plugins:changed`（装 / 启停 / 崩溃）重拉；写进模块快照，Views / Chrome
     的「可预览」判定与灯箱路由都读同一份。失败静默（没绑定时回落内置行为）。 */
  useEffect(() => {
    if (!source.desktop) return;
    let alive = true;
    const reload = () => {
      void source
        .pluginBindings()
        .then((b) => {
          if (alive) setPluginBindings(b);
        })
        .catch(() => {});
    };
    reload();
    const off = onAppEvent<null>("plugins:changed", reload);
    return () => {
      alive = false;
      off();
    };
  }, []);

  useEffect(() => {
    let alive = true;
    void source.roots().then((rs) => {
      /* 只有在「没有任何筛选」时才自动落到第一个库。
         0.4.24 起点标签/分组不再清目录，所以正常路径下 `dirRef.current` 一直有值，
         这段只在**真的没选库**（刚移除库、刚启动）时兜底。
         保留筛选判断是为了快照那条路（它仍跨库，目录本来就是空的）。 */
      if (!alive || dirRef.current || !rs[0]) return;
      if (tagFilter !== null || collFilter !== null || snapFilter !== null) return;
      setDir(rs[0]);
    });
    return () => {
      alive = false;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [refreshKey, tagFilter, collFilter, snapFilter]);

  /** 设置面板里的任何改动都走这里：落盘 + 立刻把默认档位与视图套到当前界面 */
  const applyPrefs = useCallback((p: Prefs) => {
    savePrefs(p);
    setPrefs(p);
    /* AM-0023：偏好变了要同步推后端（板窗的 `undoSteps` 从 `ui-prefs.json` 读） */
    pushUiPrefs(p);
    setSizeIndex(p.size);
    setView(p.view);
    /* 「跳过这一版」之后左侧那个小圆点必须跟着灭：否则更新页写着"这一版你选择了跳过"，
       导航却还亮着点，两处自相矛盾。用函数式 setState 是为了不给 applyPrefs 加依赖
       —— 它被设置面板、若干按钮调用，依赖一变动会引起一大片重渲染。 */
    setUpdateAvailable((prev) => (prev && p.updateSkipped === prev ? null : prev));
  }, [pushUiPrefs]);

  /**
   * 只做浅合并的偏好写回（0.1.35 修）：启动检查更新成功后要记 `updateLastCheck`，
   * 但那一刻手里的 prefs 是 tick 开始时的**快照** —— 用它整份覆盖写回，
   * 会把用户在这几百毫秒里改的（比如刚关掉预热、刚切了主题）一起吞掉。
   * 所以这里按字段合并，只动调用方点名的那几个键。
   *
   * 有意**不**跟着改 `sizeIndex` / `view`：那是"默认档位"，刷新一个时间戳不该顺带
   * 把当前视图拽回默认值（prefs.size/view 没变，套回去纯属副作用）。
   */
  const patchPrefs = useCallback((patch: Partial<Prefs>) => {
    setPrefs((prev) => {
      const next = { ...prev, ...patch };
      savePrefs(next);
      /* AM-0023：同上（`patchPrefs` 也会改 `undoSteps`） */
      pushUiPrefs(next);
      return next;
    });
  }, [pushUiPrefs]);

  /* 主题与动效落到 <html> 上（与 FontManager 同一套开关位置）：
     · data-theme="light" → 浅色；不设 / "dark" → 深色（tokens.css 的 :root 就是深色）
     · data-motion="reduced" → 全站时长令牌压到 1ms，惯性滚动也一起关（momentumScroll 读的就是这个属性）
     首次挂载不加过渡，否则启动瞬间能看到一次「从默认深色淡到浅色」。 */
  /* 系统深浅：prefers-color-scheme。只有 theme==="system" 时才用它，
     但监听一直挂着 —— 用户从"固定深色"切回"跟随系统"时能立刻对上，不用重启。 */
  const [sysDark, setSysDark] = useState(
    () => window.matchMedia?.("(prefers-color-scheme: dark)").matches ?? true
  );
  useEffect(() => {
    const mq = window.matchMedia?.("(prefers-color-scheme: dark)");
    if (!mq) return;
    const on = (e: MediaQueryListEvent) => setSysDark(e.matches);
    mq.addEventListener("change", on);
    return () => mq.removeEventListener("change", on);
  }, []);

  const themeMounted = useRef(false);
  useEffect(() => {
    const el = document.documentElement;
    if (themeMounted.current) {
      el.classList.add("theme-switching");
      window.setTimeout(() => el.classList.remove("theme-switching"), 300);
    }
    themeMounted.current = true;
    /* `?theme=light|dark` / `?motion=reduced` 是给 QA 与截图用的临时覆盖：
       不改偏好、不落盘，只影响本次页面。临时看另一个主题别再改 DEFAULT_PREFS
       （改完忘了改回来，出厂默认就错了）。 */
    const q = new URLSearchParams(location.search);
    const forcedTheme = q.get("theme");
    const forcedMotion = q.get("motion");
    /* theme 现在有三种：system / dark / light。data-theme 只认 light（tokens.css 的
       :root 就是深色），所以 system 必须先按系统偏好解析成具体值，不能直接塞进去。 */
    const resolved =
      prefs.theme === "system" ? (sysDark ? "dark" : "light") : prefs.theme;
    el.dataset.theme = forcedTheme === "light" || forcedTheme === "dark" ? forcedTheme : resolved;
    el.dataset.motion = forcedMotion === "reduced" ? "reduced" : prefs.motion;
    /* 贴图窗口是独立 webview，要用这个值决定它右键菜单的深浅 */
    void source.setUiTheme(resolved).catch(() => {});
  }, [prefs.theme, prefs.motion, sysDark]);

  /* 窗口外阴影色：空串 = 跟随主题（CSS 令牌 --shadow-color 指向 --accent-a）；
     非空则内联覆盖根变量，三扇窗立刻一起变。 */
  useEffect(() => {
    applyShadowColor(prefs.shadowColor);
  }, [prefs.shadowColor]);

  /* 主界面边框（本次）：主窗阴影换成 1px 边框后，颜色/宽度由这条偏好决定。
     只写根变量，`.app-frame` 是唯一消费方 —— 贴图窗 / 灵感板不受影响。 */
  useEffect(() => {
    applyMainBorder(prefs.mainBorder);
  }, [prefs.mainBorder]);

  /* 窗口是否已最大化：只为了一件事 —— 最大化时把 `.app-frame` 的圆角归零。
     圆角那四个角是**透明像素**（窗口本身 transparent），最大化后屏幕四角会露出桌面，
     owner 报的"四周没填补完全"就是这个。直角以后四条边直接贴到屏幕边缘。
     和板窗同一个 hook、同一个后端来源，别各写一份。 */
  const maxed = useWindowMaxed();

  /* 托盘自绘菜单的三个入口（2026-11-22，最小监听）：
     · open://settings —— 托盘「打开设置」；
     · theme://set —— 托盘切主题，落到 prefs（savePrefs 持久化）+ 上面的主题 effect；
     · lib://switch —— 托盘切素材库。主窗的当前目录是 React state，没有既有事件
       通道，只补这一条把目录换成新库根（库清单/标签由后端 am_set_current_lib 同步）。 */
  useEffect(() => {
    const offOpen = onAppEvent<null>("open://settings", () => setSettingsOpen(true));
    const offTheme = onAppEvent<{ mode?: string }>("theme://set", (p) => {
      const mode = p?.mode;
      if (mode === "light" || mode === "dark" || mode === "system") {
        patchPrefs({ theme: mode });
      }
    });
    const offLib = onAppEvent<{ path?: string }>("lib://switch", (p) => {
      if (!p?.path) return;
      void source.roots().then((rs) => {
        const hit = rs.find((r) => r.path === p.path);
        if (hit) setDir(hit);
      });
    });
    return () => {
      offOpen();
      offTheme();
      offLib();
    };
  }, [patchPrefs]);

  /* 后台预热全库缩略图：启动 6 秒后开始（避开首屏那一波请求）。
     为什么要它：预取只做「下一屏」，第一次打开很久没看的目录仍然要现做图；
     全库跑一遍之后，滑到任何位置都只是读文件。开关在「设置 → 缓存与索引」。 */
  const warmedRef = useRef(false);
  useEffect(() => {
    if (!source.desktop || !prefs.warmThumbs || warmedRef.current) return;
    warmedRef.current = true;
    const t = window.setTimeout(() => {
      void source.warmThumbs(THUMB_PX[prefs.size] ?? 384).catch(() => {});
    }, 6000);
    return () => window.clearTimeout(t);
  }, [prefs.warmThumbs, prefs.size]);

  /* 启动时静默问一次「有没有新版本」（0.1.35，照 FontManager）。
     三条纪律：
       · `updateCheck` 关着就**一次请求都不发**（不是"查了不提醒"）；
       · 24 小时闸门（dueForUpdateCheck）：GitHub 匿名接口 60 次/小时/IP，多开实例会被限流；
       · 常驻期间每 6 小时醒一次看"到点了没有"—— 只在启动查一次的话，开着软件好几天的
         用户就再也不会被提醒（「每天一次」变成了「每次启动一次」）。
     查到新版**只记下版本号 + 提示一次**，绝不自动下载、绝不自动安装。 */
  useEffect(() => {
    let alive = true;
    const tick = () => {
      const p = prefsRef.current;
      if (!source.desktop || !p.updateCheck) return;
      if (!dueForUpdateCheck(p.updateLastCheck)) return;
      void source
        .updateCheck(false)
        .then((info) => {
          if (!alive) return;
          /* 只在**成功**时记账，且只写这一个键（见 patchPrefs 的注释）。
             失败不写时间戳：断网时下一个 6 小时 tick 会重试；恢复联网后第一次
             成功才记，保证 24h 闸门算的是"上次真正查到结果"而不是"上次尝试"。 */
          patchPrefs({ updateLastCheck: Date.now() });
          if (info.hasUpdate && info.latest !== p.updateSkipped) {
            setUpdateAvailable(info.latest);
            toast(
              t("app.toast.update_available", { version: info.latest }),
              false,
              t("app.toast.update_available_detail"),
            );
          }
        })
        .catch(() => {
          /* 静默：启动时的网络失败不值得占一块红条（用户在离线/公司网里很常见） */
        });
    };
    tick();
    const timer = window.setInterval(tick, UPDATE_RECHECK_TICK_MS);
    return () => {
      alive = false;
      window.clearInterval(timer);
    };
  }, [patchPrefs, toast]);

  // 搜索防抖：打字时不打数据库
  useEffect(() => {
    const t = window.setTimeout(() => setDebounced(text.trim()), 160);
    return () => window.clearTimeout(t);
  }, [text]);

  /* ---- 分类视图（分组 / 快照 / 标签 / 规则）上下文 ----
     成员走 shelf 分页（`shelfItemsPage` / `shelfRulePage`），但渲染与操作复用主界面
     `AssetView`：同一套网格/瀑布流/档位/选择/框选/右键/拖拽/灯箱/详情/批量条。 */
  const shelfQueryActive =
    collFilter !== null || snapFilter !== null || (tagFilter !== null && !tagFilterIsAuto);
  /** 当前标签筛选是不是**用户规则 shelf**（kind='rule'）：成员按规则跨库现算 */
  const tagFilterIsRule = tagFilter !== null && ruleTags.some((t) => t.name === tagFilter);
  /** 标签筛选对应的 shelf id（渲染期同步优先读反查表，没有再退回异步 state）。
   *  AM-0015：内置自动标签**没有** shelf id —— 它走 `AssetQuery.autoTag`，不是分类视图。 */
  const tagShelfId =
    tagFilter === null || tagFilterIsAuto
      ? null
      : tagIdRef.current.get(tagFilter) ?? tagShelfIdState;
  const shelfId = collFilter ?? snapFilter ?? tagShelfId;
  const shelfKind: ShelfKind | null =
    collFilter !== null
      ? "group"
      : snapFilter !== null
        ? "snap"
        : tagFilter !== null && !tagFilterIsAuto
          ? tagFilterIsRule
            ? "rule"
            : "tag"
          : null;
  const shelfMode = shelfQueryActive && shelfId !== null && shelfKind !== null;
  /* AM-0031：分类视图内的筛选 / 排序状态。成员型默认 `seq`（成员顺序）；
     规则型没有 seq → 视作 `mtime_desc`。任一筛选或非默认排序生效时走 `am_shelf_query`
     （与主列表同一套筛选 / 排序 / 跨库分页，只列活素材），否则仍走原 seq / 规则默认路径
     （保留缺失占位原位显示与 0.8 默认行为）。 */
  const shelfRuleKind = shelfKind === "rule";
  const shelfSortEff: SortKey = shelfRuleKind && shelfSort === "seq" ? "mtime_desc" : shelfSort;
  const shelfFiltering =
    kindKey !== "all" ||
    colorFilter !== null ||
    ratingFilter !== null ||
    debounced !== "" ||
    (shelfRuleKind ? shelfSortEff !== "mtime_desc" : shelfSort !== "seq");
  const shelfQueryMode = shelfMode && shelfFiltering;

  const buildQuery = useCallback(
    (c: [number, number] | null): Query => ({
      /* AM-0015：内置自动标签是**跨库**的，目录条件必须让位（后端也会再清一次，
         两处都写是为了"看代码就知道这条查询不认目录"）。 */
      dirId: tagFilterIsAuto ? null : dir?.id ?? null,
      recursive: true,
      kinds: KINDS_OF[kindKey] ?? null,
      text: debounced,
      sort,
      cursor: c,
      limit: 200,
      color: colorFilter,
      minRating: ratingFilter,
      autoTag: tagFilterIsAuto ? tagFilter : null,
    }),
    [dir?.id, kindKey, debounced, sort, colorFilter, ratingFilter, tagFilter, tagFilterIsAuto]
  );

  const loadPage = useCallback(
    async (reset: boolean) => {
      /* ---- 分类视图（分组 / 快照 / 标签 / 规则）：成员走 shelf 分页 ----
         0.8 分组 / 快照 / 标签都是 shelf，`am_list` 不再有这三个过滤字段（AM-0015 的内置
         自动标签除外，它仍走 `AssetQuery.autoTag`）。这里把 shelf 成员拉进同一份 `items`
         （活素材 → 用 `assetsByIds` 补全成真正的 `Asset`，评分/注释/颜色板等字段齐了，
         右键/详情/灯箱/批量操作才和资源库完全一致）；缺失占位另存 `shelfRaw` 保持原位。 */
      if (shelfQueryActive) {
        const my = ++reqRef.current;
        if (reset) {
          shelfSeqSeen.current = new Set();
          shelfCursorRef.current = null;
          shelfRuleCursorRef.current = null;
          shelfQueryCursorRef.current = null;
          setShelfRaw([]);
          setShelfMeta({ loaded: false, total: 0, live: null, error: null });
        }
        if (!shelfMode || shelfId === null || shelfKind === null) {
          /* 标签 shelf id 还没解析出来（或建失败）：不发查询，等 tagShelfId 变化再触发本 effect */
          if (reset) {
            itemsMode.current = "reset";
            setItems([]);
            setDone(true);
            setLoading(false);
          }
          return;
        }
        setLoading(true);
        try {
          const PAGE = 200;
          const page: ShelfPage = shelfQueryMode
            ? await source.shelfQuery(
                shelfId,
                {
                  kinds: KINDS_OF[kindKey] ?? null,
                  text: debounced,
                  color: colorFilter,
                  minRating: ratingFilter,
                  sort: shelfSortEff,
                },
                reset ? null : shelfQueryCursorRef.current,
                PAGE
              )
            : shelfKind === "rule"
              ? await source.shelfRulePage(
                  shelfId,
                  reset ? null : shelfRuleCursorRef.current,
                  PAGE
                )
              : await source.shelfItemsPage(
                  shelfId,
                  reset ? null : shelfCursorRef.current,
                  PAGE
                );
          if (my !== reqRef.current) return; // 丢弃过期响应
          /* 追加时按 seq 去重（seq 是 keyset 游标，天然唯一）：同一页被重复投递也不重复卡 */
          const freshRaw = reset
            ? page.items
            : page.items.filter((it) => !shelfSeqSeen.current.has(it.seq));
          for (const it of freshRaw) shelfSeqSeen.current.add(it.seq);
          /* 活成员 → 真 Asset：`shelfItemsPage` 的 DTO 只带展示字段，缺 rating/note/palette…，
             走 `assetsByIds` 按 gid 批量补全（一页 1 次 IPC）；拿不到就退回合成壳。 */
          const liveRaw = freshRaw.filter((it) => it.state === "live" && it.gid != null);
          let byId = new Map<number, Asset>();
          if (liveRaw.length) {
            try {
              const rows = await source.assetsByIds(liveRaw.map((it) => it.gid as number));
              if (my !== reqRef.current) return;
              byId = new Map(rows.map((a) => [a.id, a]));
            } catch {
              /* 补全失败不挡展示：退回 `shelfItemAsAsset` 合成壳（仍能看 / 右键） */
            }
          }
          const assets = liveRaw.map(
            (it) => byId.get(it.gid as number) ?? shelfItemAsAsset(it)
          );
          itemsMode.current = reset || itemsMode.current === "reset" ? "reset" : "append";
          setItems((prev) => (reset ? assets : [...prev, ...assets]));
          setShelfRaw((prev) => (reset ? freshRaw : [...prev, ...freshRaw]));
          setShelfMeta({
            loaded: true,
            total: page.total,
            live: page.live,
            error: null,
          });
          const more = shelfQueryMode
            ? (page.nextQueryCursor ?? null)
            : shelfKind === "rule"
              ? (page.nextRuleCursor ?? null)
              : page.nextCursor;
          if (shelfQueryMode) {
            shelfQueryCursorRef.current = page.nextQueryCursor ?? null;
            shelfCursorRef.current = null;
            shelfRuleCursorRef.current = null;
          } else if (shelfKind === "rule") {
            shelfRuleCursorRef.current = more as string | null;
            shelfCursorRef.current = null;
            shelfQueryCursorRef.current = null;
          } else {
            shelfCursorRef.current = more as number | null;
            shelfRuleCursorRef.current = null;
            shelfQueryCursorRef.current = null;
          }
          setDone(more == null);
          /* 详情面板常驻：与主列表一致，第一页回来默认盯住第一张 */
          if (reset) {
            setSelected((cur) => {
              const keep = cur && assets.some((r) => r.id === cur.id) ? cur : assets[0] ?? null;
              setSelectedIds(keep ? new Set([keep.id]) : new Set());
              lastPick.current = keep?.id ?? null;
              return keep;
            });
          }
        } catch (e) {
          if (my === reqRef.current) {
            setShelfMeta((m) => ({ ...m, error: String((e as Error)?.message ?? e) }));
          }
        } finally {
          if (my === reqRef.current) setLoading(false);
        }
        return;
      }
      /* 「没有当前目录就不查」只对**浏览目录**成立。
         标签 / 分组 / 颜色 / 评分 / 快照 这些筛选在没有目录时也要照常查
         （快照永远跨库；目录刚被移除时也可能是空的）。
         判定"有没有筛选"要看这几个维度，不能只看 dir —— 否则就是 owner 报过的
         「标签明明有 400 张，点了以后网格空白」（2026-11-17，P0）。 */
      const scoped =
        tagFilter !== null ||
        collFilter !== null ||
        snapFilter !== null ||
        colorFilter !== null ||
        ratingFilter !== null ||
        !!debounced;
      if (reset && !dir && !scoped) {
        itemsMode.current = "reset";
        setItems([]);
        setDone(true);
        return;
      }
      const my = ++reqRef.current;
      setLoading(true);
      try {
        const rows = await source.list(buildQuery(reset ? null : cursor));
        /* 0.5.7：集合的跨库归属由**后端**算（分组查所属库、标签按名字查所有库、
           快照按哈希命中库），前端不再"先查当前库、空了再放宽" ——
           那条放宽路径在 0.4.24 之后其实仍然只查当前库，正是 owner 报的
           「截图库的分组在导入库里点开是空的」。 */
        if (my !== reqRef.current) return; // 丢弃过期响应
        /* 告诉标签回填 effect：这次是整份换掉还是末尾追加（决定全量 / 增量）。
           同一批渲染里既 reset 又 append 时按 reset 算（宁可多拉一页，不许漏补）。 */
        itemsMode.current = reset || itemsMode.current === "reset" ? "reset" : "append";
        setItems((prev) => (reset ? rows : [...prev, ...rows]));
        setDone(rows.length < 200);
        if (rows.length) {
          const last = rows[rows.length - 1];
          setCursor(
            sort === "name_asc"
              ? // [已取条数, 最后一行 id]：Rust 侧用 id 反查 name 做 (name,id) keyset，
                // 第一维只在极少数「那一行刚被删」的情况下当 OFFSET 兜底
                [(reset ? 0 : items.length) + rows.length, last.id]
              : sort === "size_desc"
                ? [last.size, last.id]
                : sort === "rating_desc"
                  ? [last.rating, last.id]
                  : [last.mtime, last.id]
          );
        }
        // 详情面板常驻：没选中任何东西时，默认盯住第一张，别让右半边空着
        if (reset) {
          setSelected((cur) => {
            const keep = cur && rows.some((r) => r.id === cur.id) ? cur : rows[0] ?? null;
            setSelectedIds(keep ? new Set([keep.id]) : new Set());
            lastPick.current = keep?.id ?? null;
            return keep;
          });
        }
      } catch (e) {
        toast(String(e), true);
      } finally {
        if (my === reqRef.current) setLoading(false);
      }
    },
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [buildQuery, cursor, dir, sort, toast, tagFilter, tagFilterIsAuto, collFilter, colorFilter, ratingFilter, snapFilter, debounced, shelfQueryActive, shelfMode, shelfId, shelfKind, kindKey, shelfSort, shelfSortEff, shelfQueryMode]
  );

  // 查询条件变化 → 重新拉第一页
  useEffect(() => {
    setCursor(null);
    setDone(false);
    void loadPage(true);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [dir?.id, kindKey, debounced, sort, refreshKey, tagFilter, colorFilter, ratingFilter, collFilter, snapFilter, shelfEpoch, tagShelfId, shelfSort, shelfQueryMode]);

  /* 库根清单（来源提示 / 判断分组所属库是否还在）。
     跟 refreshKey 走：加库、移除库、重扫之后都要重新认一遍。 */
  useEffect(() => {
    let alive = true;
    void source
      .roots()
      .then((rs) => {
        if (!alive) return;
        setLibRoots(rs);
        setLibsReady(true);
      })
      .catch(() => {});
    return () => {
      alive = false;
    };
  }, [refreshKey]);

  /* 外部删文件夹之后，**选中的那个目录可能已经不在了**（AM-0017）。
     不校验的话列表会对着一个已经删掉的 dir_id 发查询：标题还写着旧名字、图全空，
     用户会以为软件坏了。这里问一句后端：没了就回退到**父目录**；父也没了就清空
     （上面那条 effect 会自动落回第一个库根）。 */
  useEffect(() => {
    if (!dir) return;
    let alive = true;
    void (async () => {
      try {
        const still = await source.dirNode(dir.id);
        if (!alive || still) return;
        const up = dir.parentId != null ? await source.dirNode(dir.parentId).catch(() => null) : null;
        if (!alive) return;
        setDir(up ?? null);
      } catch {
        /* 查不动（后端忙 / 库刚被移除）就维持现状：宁可显示旧选中，也不要误清 */
      }
    })();
    return () => {
      alive = false;
    };
  }, [refreshKey, dir]);

  /* 快照计数对账：侧栏写的是"记下来的条数"，列表只能显示找得到的；
     差出来的那几张必须明说，否则用户会以为快照坏了。 */
  useEffect(() => {
    if (snapFilter === null) {
      setSnapStats(null);
      return;
    }
    let alive = true;
    void source
      .shelfStats(snapFilter)
      .then((s) => {
        if (!alive) return;
        /* 视图 DTO 与旧 `SnapshotStats({total,found,missing})` 同形：
           total = 成员行数（含占位），found = live_cnt，missing = 三类占位之和。 */
        setSnapStats({
          total: s.itemCnt,
          // 死字段：仅 missing 被显示；将来若显示 found 必须改 fmtCount（见 AM081-504）
          found: s.liveCnt ?? 0,
          missing: s.libGone + s.rowGone + s.fileGone,
        });
      })
      .catch(() => {
        if (alive) setSnapStats(null);
      });
    return () => {
      alive = false;
    };
  }, [snapFilter, refreshKey, shelfEpoch]);

  /* 颜色计数（顶栏色板菜单用）：只在"库里可能变了"的时候拉，不跟着滚动刷新 */
  useEffect(() => {
    let dead = false;
    void source
      .colorCounts()
      .then((rows) => {
        if (!dead) setColorCounts(rows);
      })
      .catch(() => {});
    return () => {
      dead = true;
    };
  }, [refreshKey, source]);

  const loadMore = useCallback(() => {
    if (loading || done) return;
    void loadPage(false);
  }, [loading, done, loadPage]);

  const thumbSrc = useCallback((a: Asset, px: number) => source.thumb(a, px), []);

  /* 预取：后台把「下一屏」先做掉。失败不影响显示，所以一律吞掉错误 ——
     真要查问题看缩略图本身（详情面板的「来源」会说明它为什么没出来）。 */
  const onPrefetchThumbs = useCallback((ids: number[], px: number) => {
    void source.prefetchThumbs(ids, px).catch(() => {});
  }, []);

  /* ---------------- 选择（T11）：单击 / Ctrl 加减 / Shift 连滑 / 框选 ---------------- */
  const pickOne = useCallback((a: Asset, mods: { ctrl: boolean; shift: boolean }) => {
    setSelected(a);
    if (mods.shift && lastPick.current !== null) {
      // Shift：从上一个锚点滑到这里（按当前列表顺序取区间，两端都含）
      const list = itemsRef.current;
      const from = list.findIndex((x) => x.id === lastPick.current);
      const to = list.findIndex((x) => x.id === a.id);
      if (from >= 0 && to >= 0) {
        const [s, e] = from <= to ? [from, to] : [to, from];
        setSelectedIds(new Set(list.slice(s, e + 1).map((x) => x.id)));
        return;
      }
    }
    if (mods.ctrl) {
      setSelectedIds((cur) => {
        const n = new Set(cur);
        if (n.has(a.id)) n.delete(a.id);
        else n.add(a.id);
        // 取消到空的时候详情不能跟着空 —— 保留这一张作为"主选中"
        return n.size ? n : new Set([a.id]);
      });
      lastPick.current = a.id;
      return;
    }
    setSelectedIds(new Set([a.id]));
    lastPick.current = a.id;
  }, []);

  const pickMany = useCallback((ids: number[], additive: boolean) => {
    if (!ids.length) {
      if (!additive) {
        setSelectedIds(new Set());
      }
      return;
    }
    setSelectedIds((cur) => (additive ? new Set([...cur, ...ids]) : new Set(ids)));
    const first = itemsRef.current.find((x) => x.id === ids[0]);
    if (first) setSelected(first);
    lastPick.current = ids[ids.length - 1] ?? null;
  }, []);

  const clearSel = useCallback(() => {
    setSelectedIds(selected ? new Set([selected.id]) : new Set());
  }, [selected]);

  const selPaths = useMemo(
    () => items.filter((a) => selectedIds.has(a.id)).map((a) => a.path),
    [items, selectedIds]
  );

  /** 瓦片 id → Asset：分类视图的活成员现在也在 `items` 里（真 `Asset`），直接查同一份。 */
  const resolveTileAsset = useCallback(
    (hitId: number): Asset | null => items.find((v) => v.id === hitId) ?? null,
    [items]
  );

  /* ---------------- 扫描（T03）：后台跑 + 进度 + 取消 ---------------- */
  const startScan = useCallback(
    async (path: string, label = t("app.toast.scan_started")) => {
      try {
        await source.scanStart(path);
        setProgress("scan", { active: true, dirs: 0, files: 0, current: path });
        toast(label, false, t("app.toast.scan_started_detail"));
      } catch (e) {
        toast(String(e), true);
      }
    },
    [toast]
  );

  const cancelScan = useCallback(async () => {
    await source.scanCancel().catch(() => false);
    toast(t("app.toast.scan_cancel_requested"), false, t("app.toast.scan_cancel_requested_detail"));
  }, [toast]);

  /* ---------------- 双击导入（0.4.2） ----------------

     用户在资源管理器双击 `.L/.S/.P/.F-AssetManager` 时，后端已经按**内容**判定过
     "这是我们的文件"，但那不等于"用户点的是他想导的那份"（可能是别人发来的、
     可能点错了）。所以先问一句再动手 —— 尤其 `.P` 包会真的往磁盘上铺文件。

     确认框里的类型提示**只看后缀**（认不出来就不猜）：真正的分派在后端按内容做，
     所以后缀被人改过也照样能导，只是这句提示会退化成通用说法。 */
  const openImportFile = useCallback(
    async (path: string) => {
      const name = path.split(/[\\/]/).pop() ?? path;
      const lower = name.toLowerCase();
      const hint = lower.endsWith(".l-assetmanager")
        ? t("app.dialog.import_hint_userdata")
        : lower.endsWith(".s-assetmanager")
          ? t("app.dialog.import_hint_snapshot")
          : lower.endsWith(".p-assetmanager")
            ? t("app.dialog.import_hint_pack")
            : t("app.dialog.import_hint_unknown");
      const ok = await askRef.current({
        title: t("app.dialog.import_file_title"),
        body: (
          <>
            <div style={{ wordBreak: "break-all" }}>{name}</div>
            <div style={{ marginTop: 8 }}>{hint}</div>
            <div style={{ marginTop: 8, opacity: 0.6, wordBreak: "break-all" }}>{path}</div>
          </>
        ),
        buttons: [
          { label: t("app.common.cancel"), value: "cancel" },
          { label: t("app.common.import"), value: "ok", tone: "accent" },
        ],
      });
      if (ok !== "ok") return;
      try {
        const r = await source.openImportFile(path);
        if (!r) {
          /* 只有 `.P` 包"选解压目录"这一步会走到这里 */
          toast(t("app.toast.import_canceled"), false, t("app.toast.import_canceled_detail"));
          return;
        }
        setRefreshKey((k) => k + 1);
        toast(
          r.message,
          r.assetsUnknown > 0 || r.skipped > 0,
          r.assetsUnknown > 0
            ? t("app.toast.import_unknown", { count: r.assetsUnknown })
            : r.skipped > 0
              ? t("app.toast.import_skipped", { count: r.skipped })
              : undefined
        );
      } catch (e) {
        toast(String(e), true);
      }
    },
    [toast]
  );

  /* ---------------- 界面导入（0.4.2）：任意格式复制进当前文件夹 ----------------

     三个入口（侧栏目录右键 / 空文件夹按钮 / 命令面板）最后都走这里。
     目标为空（回收站、关于页、还没选目录）时不猜 —— 直接让用户先选一个文件夹：
     悄悄导进"第一个库"会让他事后一张张挪回来，那个代价比多说一句话大得多。 */
  const importInto = useCallback(
    async (target: string | null) => {
      const dest = target ?? dir?.path ?? null;
      if (!dest) {
        toast(t("app.toast.import_need_folder"), true);
        return;
      }
      try {
        const r = await source.pickAndImport(dest);
        /* null = 用户在文件对话框里点了取消，不是错误 */
        if (!r) return;
        setRefreshKey((k) => k + 1);
        const head =
          t("app.toast.import_imported", { count: r.copied }) +
          (r.skipped ? t("app.toast.import_skipped_count", { skipped: r.skipped }) : "");
        if (r.failed.length) {
          toast(
            head,
            true,
            t("app.toast.import_failed", { count: r.failed.length, error: r.failed[0][1] })
          );
        } else {
          /* 自动标签不落库，文件一进索引就有了 —— 这句提示说明"你不用再去打标签" */
          toast(head, false, t("app.toast.import_added", { count: r.added }));
        }
      } catch (e) {
        toast(String(e), true);
      }
    },
    [dir?.path, toast]
  );

  /* 后端在「再点一次图标 / 双击了导出文件」时发这两个事件
     （名字在 `src-tauri/src/single_instance.rs` 里，改一处必须改两处） */
  useEffect(() => {
    const offAct = onAppEvent<null>("am://activate", () => {
      void (async () => {
        try {
          const { getCurrentWindow } = await import("@tauri-apps/api/window");
          const w = getCurrentWindow();
          /* 收进托盘时是 hide()、最小化时是 minimize()，两种都得拉回来 ——
             只 show() 的话"最小化后再点 exe"会看到一个任务栏图标闪一下但窗口不动。 */
          await w.unminimize();
          await w.show();
          await w.setFocus();
        } catch {
          /* 浏览器预览下没有 Tauri：忽略 */
        }
      })();
    });
    const offFile = onAppEvent<string>("am://open-file", (p) => {
      if (p) void openImportFile(p);
    });
    return () => {
      offAct();
      offFile();
    };
  }, [openImportFile]);

  /* 扫描进度：这里只负责把值写进 store（进度条自己订阅，App 不因进度重渲）；
     `done` 里的 toast / 刷新键是全局副作用，留在 App。 */
  useEffect(() => {
    const offP = onAppEvent<ScanProgress>("scan://progress", (p) => {
      if (p.done) return;
      setProgress("scan", { active: true, dirs: p.dirs, files: p.files, current: p.current });
    });
    const offD = onAppEvent<ScanResult>("scan://done", (r) => {
      clearProgress("scan");
      toast(r.ok ? t("app.toast.scan_done") : t("app.toast.scan_incomplete"), !r.ok, r.message);
      setRefreshKey((k) => k + 1);
    });
    return () => {
      offP();
      offD();
    };
  }, [toast]);

  /* ---------------- 外部变更跟随（T06 / AM-0017） ----------------
     监听范围 = **所有库根 + 当前展开的目录**（Tree 上报）+ **当前选中目录**。
     以前只挂 `[dir.path]`：用户在库根删掉一个文件夹、而当时选中的是某个子目录时，
     事件根本不会来 —— 这就是 owner 报"资源管理器里删了文件夹，软件里还在"的直接原因之一。
     仍然不递归全库（性能红线）：只挂根 + 展开的那几十个。 */
  /** Tree 上报的「库根 + 展开目录」。`am_watch` 是**整批替换**语义，清单必须在这里收口成一份 */
  const [watchPaths, setWatchPaths] = useState<string[]>([]);
  const onWatchDirs = useCallback((paths: string[]) => setWatchPaths(paths), []);
  useEffect(() => {
    /* 同一目录的不同写法（大小写 / 尾斜杠 / 斜杠方向）只挂一次 ——
       路径比较口径与后端的 `same_path` 一致。 */
    const key = (p: string) => p.replace(/\//g, "\\").replace(/\\+$/, "").toLowerCase();
    const seen = new Set<string>();
    const list: string[] = [];
    for (const p of [dir?.path ?? "", ...watchPaths]) {
      if (!p) continue;
      const k = key(p);
      if (seen.has(k)) continue;
      seen.add(k);
      list.push(p);
    }
    if (!list.length) return;
    void source.watch(list).catch(() => 0);
  }, [dir?.path, watchPaths]);

  /* 截图保存后刷新（截图目录可能已自动进库，列表要立刻看到这张新图） */
  useEffect(() => {
    const offSaved = onAppEvent<string | null>("shot://saved", (p) => {
      setRefreshKey((k) => k + 1);
      if (p)
        toast(
          t("app.toast.shot_saved", { name: p.split(/[\\/]/).pop() ?? p }),
          false,
          t("app.toast.shot_saved_detail")
        );
    });
    /* 复制这条要说一句：截图窗一关，用户看不到剪贴板里有没有东西 */
    const offCopied = onAppEvent<null>("shot://copied", () => {
      toast(t("app.toast.shot_copied"), false, t("app.toast.shot_copied_detail"));
    });
    return () => {
      offSaved();
      offCopied();
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  /* 系统级快捷键（F1 截图 / F3 贴剪贴板 / Alt+F3 贴图+灵感板一起开关 / Shift+F3 交替）。
     启动时按用户存的组合注册一次；设置里改完由设置面板自己再调一次。
     绑定列表统一走 `hotkeyBindings`，保证两处顺序一致（见 hotkeys.ts 的注释）。 */
  useEffect(() => {
    const saved = loadHotkeys();
    void source
      .hotkeysSet(hotkeyBindings(saved))
      .then((failed) => {
        if (failed.length)
          toast(
            t("app.toast.hotkeys_taken", { keys: failed.join(t("app.common.list_sep")) }),
            true
          );
      })
      .catch(() => {});
  }, []); // 只注册一次；改动走设置面板

  useEffect(() => {
    let timer: number | null = null;
    const off = onAppEvent<string[]>("fs://changed", () => {
      // 连发去抖：一次保存可能产生 3~5 个事件
      if (timer) window.clearTimeout(timer);
      timer = window.setTimeout(() => setRefreshKey((k) => k + 1), 400);
    });
    return () => {
      off();
      if (timer) window.clearTimeout(timer);
    };
  }, []);

  /* 后台移动的进度与收尾（缺陷 #7）：跨盘走「复制 → 删源」，几百 MB 要十几秒，
     以前同步执行时界面只能干等。现在 Rust 在独立线程里跑，这里只接事件：
     进度写进 store（进度条自己订阅），toast 与刷新键留在 App。 */
  useEffect(() => {
    const offP = onAppEvent<MoveProgress>("move://progress", (p) => {
      setProgress("batch", {
        done: p.done,
        total: p.total,
        label: t("app.toast.moving", { name: p.current }),
      });
    });
    const offD = onAppEvent<MoveResult>("move://done", (r) => {
      clearProgress("batch");
      toast(
        r.ok ? t("app.toast.moved") : t("app.toast.moved_none"),
        !r.ok,
        r.message
      );
      setRefreshKey((k) => k + 1);
    });
    return () => {
      offP();
      offD();
    };
  }, [toast]);

  /* ---------------- 标签：清单 / 当前页标签 / 单张自动标签 ---------------- */

  /* 侧栏清单（0.8）：一次 `shelfTagTree` 给整棵标签树，`shelfList` 给分组 / 快照。
     分类现在是**全局一份**（不在 lib.db 里），所以切库不再需要重拉；保留此函数是因为
     改标签 / 改分组 / 删分类 / 加成员之后仍要刷新这**一份**。 */
  /** 自动回收陈旧计数时"试过哪些 id"：同一条不重复触发，避免 recount→reload→recount 循环。 */
  const autoRecountTried = useRef<Set<number>>(new Set());
  const reloadSideListsRef = useRef<() => void>(() => {});

  const reloadSideLists = useCallback(() => {
    void source
      .shelfTagTree()
      .then((tree) => {
        const { tags: tg, ruleTags: rg, tagGroups: gg } = deriveSideFromTree(tree);
        setTags(tg);
        setRuleTags(rg);
        ruleNamesRef.current = new Set(rg.map((x) => x.name));
        setTagGroups(gg);
        // 同步 id 反查表（手工标签 + 规则都进 tagIdRef；分组名进 groupIdRef）
        const tmap = new Map<string, number>();
        for (const g of tree.groups) for (const l of g.shelves) tmap.set(l.name, l.id);
        for (const l of tree.ungrouped) tmap.set(l.name, l.id);
        tagIdRef.current = tmap;
        const gmap = new Map<string, number>();
        for (const g of tree.groups) gmap.set(g.name, g.id);
        groupIdRef.current = gmap;
      })
      .catch(() => {});
    void source
      .shelfList("group")
      .then((rows) => setColls(rows.map(toCollRow)))
      .catch(() => {});
    void source
      .shelfList("snap")
      .then((rows) => setSnaps(rows.map(toSnapshotRow)))
      .catch(() => {});
    /* AM-0015：**内置**默认自动标签（5 维度）—— 不写库、不进 shelves，
       由后端按素材列实时聚合、跨库相加。规则 shelf 在上面那条 `shelfTagTree` 里。 */
    void source
      .autoTags()
      .then(setAutoTagCounts)
      .catch(() => {});
  }, []);

  reloadSideListsRef.current = reloadSideLists;

  // 侧栏清单随刷新更新（改标签 / 改色 / 改分组 / 删分类 / 导入 / 扫描都走 setRefreshKey）。
  useEffect(() => {
    reloadSideLists();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [refreshKey]);

  /** 对一个分类把计数**跑到底**（一次 `shelfRecount` 处理一批，直到 `done`）。
   *
   *  为什么需要：加成员之后 `live_cnt` 可能仍是旧值/脏值 → 侧栏显示 `…`（诚实但让人
   *  以为坏了，AM081-510）。加完立刻重算一次就收敛成真数，用户不用自己去设置里点。
   *
   *  **失败静默**：数字继续停在 `…` 是诚实的；这里弹一个错只会让"加图"这件小事
   *  看起来像坏了。调用方负责 `reloadSideLists()`（成功路径）。
   *  `guard` 是死循环保险（服务端异常一直 done=false 时别把界面挂死）。
   */
  const recountShelf = useCallback(async (id: number): Promise<void> => {
    try {
      for (let guard = 0; guard < 2000; guard++) {
        const p = await source.shelfRecount(id);
        if (p.done) break;
      }
    } catch {
      /* 静默：数字停在 `…`，下次重算 / 下次打开会收敛 */
    }
  }, []);

  /** 「加完成员」的统一收尾：立刻重算 → 刷侧栏 → 让开着的分类视图也重载（AM081-510/514）。 */
  const afterShelfChange = useCallback(
    (id: number) => {
      void recountShelf(id).then(() => {
        reloadSideLists();
        setShelfEpoch((n) => n + 1);
      });
    },
    [recountShelf, reloadSideLists]
  );

  /* 分类成员变了（任何窗口的 `am_shelf_items_remove`，AM081-529/530）：
     立刻对账 + 刷侧栏计数 + 重载打开着的分类视图（AM081-514 同一通道）。
     板窗 Delete（AM081-530①）/ 分类视图右键移除（AM081-529）都会走到这里 ——
     移除后 `live_cnt` 被后端置脏，对账完侧栏才是真数（不是 `…`）。 */
  useEffect(() => {
    const off = onAppEvent<{ id: number; removed: number }>("shelf://changed", (p) => {
      afterShelfChange(p.id);
    });
    return () => off();
  }, [afterShelfChange]);

  /** 自动回收**陈旧计数**（AM081-510）：库里可能有"有成员但一次都没对账"的分类
   *  （`itemCnt > 0 && liveCnt == null`，后端已按同一判据把 `liveCnt` 掩成 null）。
   *  这类行侧栏只会显示 `…` —— 用户会以为坏了。每次最多挑 **5 个**静默重算一轮。
   *
   *  `autoRecountTried` 记住试过的 id：同一条不重复触发（否则 recount → reload → recount 会转圈）；
   *  失败静默（数字停在 `…` 是诚实的，弹错只会吓人）。
   */
  const autoRecountStale = useCallback(async () => {
    try {
      const rows = await source.shelfList(null);
      const stale = rows
        .filter((r) => r.itemCnt > 0 && r.liveCnt == null && !autoRecountTried.current.has(r.id))
        .slice(0, 5);
      if (!stale.length) return;
      for (const r of stale) autoRecountTried.current.add(r.id);
      for (const r of stale) await recountShelf(r.id);
      reloadSideListsRef.current();
      setShelfEpoch((n) => n + 1);
    } catch {
      /* 静默：下次刷新再试 */
    }
  }, [recountShelf]);

  useEffect(() => {
    void autoRecountStale();
  }, [refreshKey, autoRecountStale]);

  /* 按名字确保一个手工标签分类存在，返回它的 shelf id（旧 `ensure_tag` 的等价物）。
     后端 `am_shelf_items_add` 只认 id，前端在这个唯一的入口把名字换成 id。 */
  const ensureTagShelf = useCallback(async (tag: string): Promise<number> => {
    const known = tagIdRef.current.get(tag);
    if (known != null) return known;
    const id = await source.shelfCreate("tag", tag, null, null, null);
    tagIdRef.current.set(tag, id);
    return id;
  }, []);

  /* 标签筛选 → shelf id：`tagIdRef` 有就同步用；没有就兜底 `ensureTagShelf`（缺则建出并回填）。
     依赖 `tags`/`autoTagCounts`：标签树刷新后 `tagIdRef` 才填满，靠它们触发重试。
     解析不到（建也失败）→ `tagShelfMiss`，渲染落回 AssetView 并提示一次。

     ⚠️ AM-0015：**内置自动标签不解析 shelf，也绝不许建** ——
     它根本不是分类（`fmt:jpg` 不是谁起的标签名）。少了这条判断，
     点一下 `fmt:jpg` 就会在 `shelves` 里凭空多出一个叫 `fmt:jpg` 的手工标签，
     而且每次点都会再走一遍 `ensureTagShelf`。 */
  useEffect(() => {
    if (tagFilter === null || tagFilterIsAuto) {
      setTagShelfIdState(null);
      setTagShelfMiss(false);
      return;
    }
    const known = tagIdRef.current.get(tagFilter);
    if (known != null) {
      setTagShelfIdState(known);
      setTagShelfMiss(false);
      return;
    }
    let dead = false;
    void ensureTagShelf(tagFilter)
      .then((id) => {
        if (dead) return;
        setTagShelfIdState(id);
        setTagShelfMiss(false);
      })
      .catch(() => {
        if (dead) return;
        setTagShelfIdState(null);
        setTagShelfMiss(true);
      });
    return () => {
      dead = true;
    };
  }, [tagFilter, tagFilterIsAuto, tags, autoTagCounts, ensureTagShelf]);

  // 解析失败只提示一次（`tagShelfMiss` 从 false 翻到 true 时）
  useEffect(() => {
    if (tagShelfMiss && tagFilter !== null) toast(t("app.toast.tag_open_failed"), true);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [tagShelfMiss]);

  useEffect(() => {
    const p = loadActiveLib();
    if (!p) return;
    void source
      .setCurrentLib(p)
      .then((changed) => {
        if (changed) reloadSideLists();
      })
      .catch(() => {});
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  useEffect(() => {
    if (!dir) return;
    void source
      .setCurrentLib(dir.path)
      .then((changed) => {
        if (changed) {
          setTagFilter(null);
          setCollFilter(null);
          reloadSideLists();
        }
      })
      .catch(() => {});
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [dir?.id, dir?.path]);

  /** 已经拉过（或正在拉）标签的 id：增量回填的「游标」 */
  const knownTagIds = useRef<Set<number>>(new Set());
  /** 列表代数：reset 一次 +1，用过的在途回包直接丢弃，避免旧列表的标签覆盖新的 */
  const tagEpoch = useRef(0);

  /* 当前页的手工标签（详情面板 + 后面的批量操作都要用）。
     P1-5（2026-11-24）：**只为本次新增的 id 拉标签**。旧写法依赖整个 `items`，
     每翻一页都对「全部已加载」重拉一次，第 k 页发 ⌈200k/400⌉ 次 IPC，累计 O(n²)
     （2 万条约 2500 次，10 万条约 6 万次）。现在一次翻页固定 1 次。
     三种"列表变了但 id 空间/内容含义不同"的情况必须分开处理，漏一个就会「标签不显示」：
       ① 库切换：走 loadPage(true)，itemsMode = "reset" → 清空已处理集合，全量重拉。
          即便后端 id 是 (库号<<位 | 库内号) 的全局 id，也**不**赌 id 不复用；
       ② 筛选 / 排序 / 搜索切换：同样走 reset。这里不复用旧标签，因为列表整体换掉后
          残留条目的数量不可控（切来切去会越积越多），而全量只有一页（≤1 次 IPC）；
       ③ 删除后重排：删除 → refreshKey++ → 重新拉第一页（reset，全量）。
          若只是「删掉中间一条、其余不动」，那些补上来的 id 不在已处理集合里，
          差集自然抓得到 —— 不需要为删除单独做一次全量。
     `refreshKey` 变了但新列表还没回来时（此时 itemsMode = null）不要盲发请求：
     老 items 马上被替换，等那一趟 reset 一起拉。 */
  useEffect(() => {
    const mode = itemsMode.current;
    itemsMode.current = null; // 一次列表变化只消费一次（StrictMode 下 effect 会跑两遍）
    const ids = items.map((a) => a.id);

    if (!ids.length) {
      knownTagIds.current = new Set();
      tagEpoch.current++; // 让在途回包作废，别把上一份列表的标签塞回来
      setTagMap((prev) => (prev.size ? new Map() : prev));
      return;
    }

    if (mode === "reset") {
      tagEpoch.current++;
      knownTagIds.current = new Set();
      /* 只保留还在列表里的条目：删掉已不存在的 id，正在看的那张不会瞬间掉标签。
         没变化就返回原 map，避免无意义的重渲。 */
      const alive = new Set(ids);
      setTagMap((prev) => {
        let dropped = false;
        const next = new Map<number, string[]>();
        for (const [id, tags] of prev) {
          if (alive.has(id)) next.set(id, tags);
          else dropped = true;
        }
        return dropped ? next : prev;
      });
    }

    const fresh = mode === "reset" ? ids : ids.filter((id) => !knownTagIds.current.has(id));
    if (!fresh.length) return; // 纯追加 0 条 / 只改了评分 —— 一个 IPC 都不发

    /* 先记账再发请求：同一个 id 不重复拉。**失败的那一片把 id 从账上划掉**，
       下次列表变化时重试（这里不能靠"回包里没有这个 id"判断失败 ——
       没打过标签的素材后端本来就不返回，那样会把全部无标签素材当成失败重拉，又变回 O(n²)）。 */
    for (const id of fresh) knownTagIds.current.add(id);
    const epoch = tagEpoch.current;
    // 分片取：翻到几千项时一条 SQL 的占位符会顶到 SQLite 变量上限
    const chunks: number[][] = [];
    for (let i = 0; i < fresh.length; i += 400) chunks.push(fresh.slice(i, i + 400));
    void Promise.all(
      chunks.map((c) =>
        source.shelvesOfAssets(c).then(
          (rows) => ({ ok: true as const, rows: rows.map((r) => [r.gid, r.tags] as [number, string[]]) }),
          () => ({ ok: false as const, rows: [] as [number, string[]][] })
        )
      )
    )
      .then((parts) => {
        if (epoch !== tagEpoch.current) return; // 列表已经整份换过，这批回包作废
        /* 成功拿到回包的那些 id 是"权威结果"：**先删后填**。
           后端只返回「确实有标签」的素材，所以「以前有标签、现在一个都没有」的条目
           必须靠删除来处理，否则取消标签后详情面板还显示旧标签。 */
        const answered = new Set<number>();
        parts.forEach((p, i) => {
          if (p.ok) for (const id of chunks[i]) answered.add(id);
          else for (const id of chunks[i]) knownTagIds.current.delete(id); // 失败的下次再试
        });
        if (!answered.size) return;
        setTagMap((prev) => {
          const next = new Map(prev);
          for (const id of answered) next.delete(id);
          for (const [id, tags] of parts.flatMap((p) => p.rows)) next.set(id, tags);
          return next;
        });
      })
      .catch(() => {});
  }, [items, refreshKey]);

  // 选中素材的自动标签：推导在 Rust（唯一一份规则），这里只负责按否决名单隐藏
  useEffect(() => {
    const a = selected;
    if (!a) {
      setSelectedAuto([]);
      return;
    }
    const manual = tagMap.get(a.id) ?? [];
    let dead = false;
    /* AM-0015：详情里的自动标签 = **内置推导**（`am_auto_tags_for`：derive + 手工优先，
       带 reason）∪ **规则 shelf 命中**（`am_shelf_rules_for`，reason 空）。
       两套一起列：内置的是"软件按文件事实推的"，规则的是"用户自己写的规则命中的"，
       用户要的是这两类建议都在。合并顺序固定（内置在前），刷新不会乱跳。 */
    void Promise.all([
      source.autoTagsFor(a, manual).catch(() => [] as AutoTag[]),
      source.shelfRulesFor(a.id).catch(() => [] as string[]),
    ]).then(([builtin, rules]) => {
      if (dead) return;
      setSelectedAuto([
        ...builtin,
        ...rules.map((n) => ({ tag: n, reason: "" })),
      ]);
    });
    return () => {
      dead = true;
    };
  }, [selected, tagMap]);

  const applyTag = useCallback(
    async (tag: string, ids: number[]) => {
      if (!ids.length) return;
      try {
        const id = await ensureTagShelf(tag);
        const rep = await source.shelfItemsAdd(id, ids);
        /* 主行只说**真正新增**的张数：以前用 `ids.length`，重复拖 20 条也是
           「已给 20 项打上」，实际新增 0 —— 用户会以为打上了。 */
        const added = rep.inserted;
        const dropped = rep.dropped ?? 0;
        const notes: string[] = [];
        if (dropped) notes.push(t("app.toast.import_unknown", { count: fmtCount(dropped) }));
        const existing = ids.length - added - dropped;
        if (existing > 0) notes.push(t("app.toast.tag_already", { count: fmtCount(existing) }));
        toast(
          added > 0
            ? t("app.toast.tag_applied", { count: fmtCount(added), tag })
            : t("app.toast.tag_already_has", { tag }),
          false,
          notes.join(" · ") || undefined
        );
        setRefreshKey((k) => k + 1);
      } catch (e) {
        toast(String(e), true);
      }
    },
    [toast]
  );

  const removeTag = useCallback(
    async (tag: string, ids: number[]) => {
      if (!ids.length) return;
      try {
        const id = tagIdRef.current.get(tag);
        if (id != null) await source.shelfItemsRemove(id, ids);
        setRefreshKey((k) => k + 1);
      } catch (e) {
        toast(String(e), true);
      }
    },
    [toast]
  );

  const deleteTagEverywhere = useCallback(
    async (tag: string) => {
      const v = await askRef.current({
        title: t("app.dialog.delete_tag_title", { tag }),
        body: <p className="dlg-hint">{t("app.dialog.delete_tag_body")}</p>,
        buttons: [
          { label: t("app.common.remove_tag"), value: "go", tone: "danger" },
          { label: t("app.common.cancel"), value: "no" },
        ],
      });
      if (v !== "go") return;
      try {
        const id = tagIdRef.current.get(tag);
        const n = id != null ? (await source.shelfStats(id)).itemCnt : 0;
        if (id != null) await source.shelfDelete(id, false);
        if (tagFilter === tag) setTagFilter(null);
        toast(
          t("app.toast.tag_removed", { tag }),
          false,
          t("app.toast.tag_removed_detail", { count: n })
        );
        setRefreshKey((k) => k + 1);
      } catch (e) {
        toast(String(e), true);
      }
    },
    [tagFilter, toast]
  );

  const denyAutoTag = useCallback(
    (tag: string) => {
      const next = new Set(denied);
      next.add(tag);
      setDenied(next);
      saveDenied(next);
      toast(
        t("app.toast.auto_tag_denied", { tag: isAutoTag(tag) ? autoTagLabel(tag) : tag }),
        false,
        t("app.toast.auto_tag_denied_detail")
      );
    },
    [denied, toast]
  );

  /** 打开编辑卡。坐标优先用右键点（浮层就出现在那儿），否则退回鼠标当前位置。 */
  /* ⋯ 按钮 / 键盘 F2 打开卡片时没有右键坐标，用它兜底 */
  const lastMouse = useRef({ x: window.innerWidth / 2, y: 160 });
  useEffect(() => {
    const onMove = (e: MouseEvent) => {
      lastMouse.current = { x: e.clientX, y: e.clientY };
    };
    window.addEventListener("mousemove", onMove, { passive: true });
    return () => window.removeEventListener("mousemove", onMove);
  }, []);

  const openTagEdit = useCallback(
    (kind: "tag" | "group" | "rule", name: string, x?: number, y?: number) => {
      const px = x ?? lastMouse.current.x;
      const py = y ?? lastMouse.current.y;
      setRuleCreate(null);
      setTagEdit({ kind, name, x: px, y: py });
    },
    []
  );

  /** 按名字打开标签编辑卡：自动标签（`kind='rule'`）与手工标签（`tag`）自动分流（AM081-532）。 */
  const openShelfTagEdit = useCallback(
    (name: string, x?: number, y?: number) =>
      openTagEdit(ruleNamesRef.current.has(name) ? "rule" : "tag", name, x, y),
    [openTagEdit]
  );

  /* ---------------- 标签自己的右键菜单 ---------------- */

  /** 把**整个标签**加进某个分组（只建关联，原文件一个字节都不动）。
      与「加进快照」同一层语义：标签是筛选视图，分组/快照才是"收起来的一撮"。 */
  const addTagToColl = useCallback(
    async (collId: number, tag: string) => {
      try {
        const src = tagIdRef.current.get(tag);
        const rep = src != null ? await source.shelfItemsAddFromShelf(collId, src) : { inserted: 0 };
        const n = rep.inserted;
        const name = colls.find((c) => c.id === collId)?.name ?? t("app.common.group");
        reloadSideLists();
        /* 加完成员立刻回收计数：不重算的话这个分组会顶着旧数字/`…`（AM081-510） */
        if (n > 0) afterShelfChange(collId);
        toast(
          n > 0
            ? t("app.toast.tag_added_to_coll", { tag, count: fmtCount(n), name })
            : t("app.toast.tag_coll_already", { name }),
          false,
          t("app.toast.only_links")
        );
      } catch (e) {
        toast(String(e), true);
      }
    },
    [afterShelfChange, colls, toast]
  );

  /** 「把标签下的图片加入分组…」的第二级菜单（与素材右键的 collPickMenu 同形） */
  const tagCollMenu = useCallback(
    (tag: string, x: number, y: number) => {
      const label = isAutoTag(tag) ? autoTagLabel(tag) : tag;
      if (!colls.length) {
        setCtx({
          x,
          y,
          items: [
            { kind: "heading", label: t("app.empty.no_collections") },
            {
              label: t("app.empty.no_collections_hint"),
              icon: "plus",
              action: () => setCtx(null),
            },
          ],
        });
        return;
      }
      setCtx({
        x,
        y,
        items: [
          { kind: "heading", label: t("app.menu.tag_coll_title", { tag: label }) },
          ...colls.map((c) => ({
            label: c.name,
            icon: "folder-open",
            action: () => void addTagToColl(c.id, tag),
          })),
        ],
      });
    },
    [colls, addTagToColl]
  );

  const tagMenu = useCallback(
    (tag: string, x: number, y: number) => {
      const on = tagFilter === tag;
      const isRule = ruleNamesRef.current.has(tag);
      /* 内置自动标签（`fmt:`/`kind:`/…）：**不是 shelf**，所以"加入快照/加入分组"
         这两条没有成员可记（它们按标签名找 shelf，找不到就是静默失败 = 假动作）。
         置灰 + 保留「只筛这条」才是对的：用户确实可以按它筛，只是不能把它当标签用。 */
      const builtinAuto = isAutoTag(tag);
      const label = builtinAuto ? autoTagLabel(tag) : tag;
      setCtx({
        x,
        y,
        /* 标签菜单里**没有**「打开灵感板」（owner 2026-11-19 要求删掉）：
           灵感板是"收起来的一撮"的画布，而标签只是随时会变的筛选视图；
           要开板走分组 / 快照的右键。 */
        items: [
          {
            /* 快照：把这一整个标签下的图都记进快照（文件一个都不动） */
            label: t("app.menu.tag_add_snapshot"),
            icon: "copy",
            disabled: builtinAuto,
            action: () =>
              setSnapPrompt({
                mode: "tag",
                tag,
                count:
                  tags.find((t) => t.name === tag)?.count ??
                  ruleTags.find((t) => t.name === tag)?.count ??
                  autoTagCounts.find((t) => t.name === tag)?.count ??
                  undefined,
              }),
          },
          {
            /* 分组：同样只建关联。以前只有"素材右键 → 加入分组"，
               用户按标签筛完想整批收起来时没有入口（owner 2026-11-19）。 */
            label: t("app.menu.tag_add_coll"),
            icon: "folder-open",
            disabled: builtinAuto,
            action: () => tagCollMenu(tag, x, y),
          },
          { kind: "separator" },
          {
            label: on ? t("app.menu.clear_filter") : t("app.menu.only_tag", { tag: label }),
            icon: "funnel",
            action: () => {
              setTagFilter(on ? null : tag);
              if (!on) {
                /* 0.4.24：**不再清目录**。点标签 = 在当前库里看这个标签
                   （以前 `setDir(null)` 把当前库一起清掉，画面立刻变成"所有库"，
                   用户感受就是"点个标签把文件库切走了"，owner 2026-11-21 报的）。
                   当前库内确实没有这类素材时，`loadPage` 里有兜底会放宽到全部库。 */
                setSnapFilter(null);
              }
            },
          },
          { kind: "separator" },
          {
            label: isRule
              ? t("tag.edit_rule")
              : isAutoTag(tag)
                ? t("app.menu.auto_tag_readonly")
                : t("app.menu.edit_tag"),
            icon: "tag",
            disabled: isAutoTag(tag),
            action: () => openShelfTagEdit(tag, x, y),
          },
          {
            label: t("app.menu.remove_from_all"),
            icon: "trash",
            danger: true,
            disabled: isAutoTag(tag),
            action: () => void deleteTagEverywhere(tag),
          },
        ],
      });
    },
    [tagFilter, deleteTagEverywhere, openShelfTagEdit, tagCollMenu, tags, ruleTags, autoTagCounts]
  );

  /* ---------------- 快照（0.12.0） ----------------
     快照记的是图片的**内容指纹**，所以改名、换目录、换库之后导回来照样对得上。
     界面上只有三件事：打开灵感板、对账、导出（清单 / 原图 zip）。 */

  const openSnapshot = useCallback(
    (row: SnapshotRow) => {
      void source.shelfOpen(row.id).catch((e: unknown) => toast(String(e), true));
    },
    [toast]
  );

  const resolveSnapshot = useCallback(
    async (row: SnapshotRow) => {
      try {
        /* 0.8：不再有"按哈希全表对账"这条（它一次性扫全表）；改成读计数明细：
           found = live_cnt，missing = 三类占位之和。真正的"认回"由后台 `shelfRepair` 做。 */
        const st = await source.shelfStats(row.id);
        /* `found` 保持 `number | null`：`live_cnt` 为空 = 还没算出来（脏），
           以前 `?? 0` 会让"缺 0 张"配上"0 张全在"这种自相矛盾的说法（AM081-504）。 */
        const found = st.liveCnt;
        const missing = st.libGone + st.rowGone + st.fileGone;
        if (missing === 0) {
          toast(
            t("app.toast.snap_resolved_all", { name: row.name, count: fmtCount(found) }),
            false,
            t("app.toast.snap_resolved_detail")
          );
        } else {
          toast(
            t("app.toast.snap_resolved_partial", {
              name: row.name,
              found: fmtCount(found),
              missing: fmtCount(missing),
            }),
            true,
            t("app.toast.snap_resolved_partial_detail")
          );
        }
      } catch (e) {
        toast(String(e), true);
      }
    },
    [toast]
  );

  const exportSnapshot = useCallback(
    async (row: SnapshotRow) => {
      try {
        const p = await source.shelfExportManifest(row.id);
        if (p) toast(t("app.toast.snap_exported"), false, p);
      } catch (e) {
        toast(String(e), true);
      }
    },
    [toast]
  );

  /* 原图打包（zip）0.8 不提供：后端 `am_shelf_export_zip` 恒返回 null。
     保留入口但如实提示，不假装在打包 —— 理由见 `shelf_io` 头注释（zip32 上限 + 已压图片无收益）。 */
  const exportSnapshotZip = useCallback(
    async (row: SnapshotRow) => {
      void row;
      toast(t("app.toast.snap_zip_unavailable"), false);
    },
    [toast]
  );

  const importSnapshot = useCallback(async () => {
    try {
      const r = await source.shelfImportManifest();
      if (!r) return;
      setRefreshKey((k) => k + 1);
      const renamed =
        r.renamedTo && r.renamedTo !== r.name
          ? ` · ${t("app.toast.snap_import_renamed", { name: r.renamedTo })}`
          : "";
      toast(
        t("app.toast.snap_imported", { name: r.name, count: r.inserted }) + renamed,
        r.dropped > 0,
        r.dropped ? t("app.toast.import_skipped", { count: r.dropped }) : undefined
      );
    } catch (e) {
      toast(String(e), true);
    }
  }, [toast]);

  const deleteSnapshot = useCallback(
    async (row: SnapshotRow) => {
      const v = await dlg.ask({
        title: t("app.dialog.delete_snapshot_title", { name: row.name }),
        body: (
          <p className="dlg-hint">
            {t("app.dialog.delete_snapshot_body", { count: fmtCount(row.count) })}
          </p>
        ),
        buttons: [
          { label: t("app.common.delete_snapshot"), value: "go", tone: "danger" },
          { label: t("app.common.cancel"), value: "no" },
        ],
      });
      if (v !== "go") return;
      try {
        await source.shelfDelete(row.id, true);
        if (snapFilter === row.id) setSnapFilter(null);
        setRefreshKey((k) => k + 1);
        toast(t("app.toast.snap_deleted", { name: row.name }));
      } catch (e) {
        toast(String(e), true);
      }
    },
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [toast, snapFilter]
  );

  const addTagToSnapshot = useCallback(
    async (id: number, tag: string) => {
      try {
        const src = tagIdRef.current.get(tag);
        const rep =
          src != null ? await source.shelfItemsAddFromShelf(id, src) : { inserted: 0, existed: 0, dropped: 0 };
        const r = { added: rep.inserted, already: rep.existed, failed: Array.from({ length: rep.dropped }) };
        setSnapPrompt(null);
        setRefreshKey((k) => k + 1);
        /* 回执要说清"进了哪一份"：分组/标签的回执都带名字，快照的以前不带，
           用户看到「已加入 3 张」根本不知道是哪份快照（SIDE-31 / AM081-506）。 */
        const snapName = snaps.find((s) => s.id === id)?.name ?? t("app.common.snapshot");
        const notes: string[] = [];
        if (r.already) notes.push(t("app.toast.snap_already", { count: fmtCount(r.already) }));
        if (r.failed.length) notes.push(t("app.toast.snap_failed", { count: fmtCount(r.failed.length) }));
        toast(
          t("app.toast.snap_added", { name: snapName, count: fmtCount(r.added) }),
          r.failed.length > 0,
          notes.join(" · ") || undefined
        );
        /* 加完成员立刻回收计数（AM081-510）：否则这份快照顶着旧数字/`…` */
        if (r.added > 0) afterShelfChange(id);
      } catch (e) {
        toast(String(e), true);
      }
    },
    [afterShelfChange, snaps, toast]
  );

  /* ---------------- 快照的「加入 / 合并 / 差集」（0.1.18，P2.9） ----------------
     三个动作都只改**清单**：一件素材、一个文件都不搬。 */

  /** 把一批选中的素材加进某份快照（弹层里点已有快照，或写新名字新建） */
  const addIdsToSnapshot = useCallback(
    async (id: number, ids: number[]) => {
      try {
        const rep = await source.shelfItemsAdd(id, ids);
        const r = { added: rep.inserted, already: rep.existed, failed: Array.from({ length: rep.dropped }) };
        setSnapPrompt(null);
        setRefreshKey((k) => k + 1);
        /* 同 `addTagToSnapshot`：回执必须带上是哪一份快照（AM081-506） */
        const snapName = snaps.find((s) => s.id === id)?.name ?? t("app.common.snapshot");
        const notes: string[] = [];
        if (r.already) notes.push(t("app.toast.snap_already", { count: fmtCount(r.already) }));
        if (r.failed.length) notes.push(t("app.toast.snap_failed", { count: fmtCount(r.failed.length) }));
        toast(
          t("app.toast.snap_added", { name: snapName, count: fmtCount(r.added) }),
          r.failed.length > 0,
          notes.join(" · ") || undefined
        );
        if (r.added > 0) afterShelfChange(id);
      } catch (e) {
        toast(String(e), true);
      }
    },
    [afterShelfChange, snaps, toast]
  );

  /** 合并（并集）/ 差集（第一份减第二份）：结果是一份**新快照**，两份原件都不动 */
  const combineSnapshots = useCallback(
    async (srcId: number, otherId: number, mode: "union" | "diff") => {
      const a = snaps.find((s) => s.id === srcId);
      const b = snaps.find((s) => s.id === otherId);
      if (!a || !b) return;
      setSnapPrompt(null);
      const name = mode === "diff" ? `${a.name} − ${b.name}` : `${a.name} ∪ ${b.name}`;
      try {
        /* 0.8：`am_shelf_combine` 返回**新分类的 id**（不再返回三元组）；
           结果张数从刷新后的清单里查 —— 一次 `shelfList('snap')` 就够，不额外开命令。 */
        revealSideDock("snapshots");
        const newId = await source.shelfCombine([srcId, otherId], name, mode);
        const rows = await source.shelfList("snap");
        const total = rows.find((s) => s.id === newId)?.itemCnt ?? 0;
        setRefreshKey((k) => k + 1);
        toast(
          mode === "diff"
            ? t("app.toast.snap_combined_diff", { name, count: total })
            : t("app.toast.snap_combined_union", { name, count: total, added: total }),
          false,
          t("app.toast.snap_combined_detail")
        );
      } catch (e) {
        toast(String(e), true);
      }
    },
    [snaps, toast]
  );

  /* ---------------- 快照的新建 / 改名：都是侧栏里的一行输入（照 FontManager） ----------------
     空名字 = 用户什么都没写 → 只退出编辑态，不报错（与"添加素材库"一致）。 */

  const createSnapshotInline = useCallback(
    async (name: string) => {
      setSnapCreating(false);
      const n = name.trim();
      if (!n) return;
      try {
        revealSideDock("snapshots");
        await source.shelfCreate("snap", n, null, null, null);
        setRefreshKey((k) => k + 1);
        toast(
          t("app.toast.snap_created", { name: n }),
          false,
          t("app.toast.snap_created_detail")
        );
      } catch (e) {
        toast(String(e), true);
      }
    },
    [toast]
  );

  const renameSnapshotInline = useCallback(
    async (id: number, name: string) => {
      const n = name.trim();
      const cur = snaps.find((s) => s.id === id)?.name;
      setSnapRenaming(null);
      if (!n || n === cur) return;
      try {
        await source.shelfRename(id, n);
        setRefreshKey((k) => k + 1);
        toast(t("app.toast.renamed", { name: n }));
      } catch (e) {
        toast(String(e), true);
      }
    },
    [snaps, toast]
  );

  /* ---------------- 分组（0.2.x） ----------------
     位置与样式照 FontManager：侧栏底栏上方、标签面板之上；新建和改名都是**就地输入**。
     分组只记「哪几张」（id 名单），不搬文件、不改素材 —— 删分组只删名单。 */

  const createCollInline = useCallback(
    async (name: string) => {
      const n = name.trim();
      if (!n) return;
      try {
        revealSideDock("collections");
        const id = await source.shelfCreate("group", n, null, null, null);
        reloadSideLists();
        setCollFilter(id);
        setTagFilter(null);
        /* 新建分组不搬走当前库：分组是"收纳"，在哪个库里建的就在哪个库里看 */
        setPage("assets");
        toast(
          t("app.toast.coll_created", { name: n }),
          false,
          t("app.toast.coll_created_detail")
        );
      } catch (e) {
        toast(String(e), true);
      }
    },
    [toast]
  );

  const renameCollInline = useCallback(
    async (id: number, name: string) => {
      const n = name.trim();
      if (!n) return;
      try {
        await source.shelfRename(id, n);
        reloadSideLists();
        toast(t("app.toast.renamed", { name: n }));
      } catch (e) {
        toast(String(e), true);
      }
    },
    [toast]
  );

  const deleteColl = useCallback(
    async (row: CollRow) => {
      const v = await askRef.current({
        title: t("app.dialog.delete_coll_title", { name: row.name }),
        body: (
          <p className="dlg-hint">
            {t("app.dialog.delete_coll_body", { count: fmtCount(row.count) })}
          </p>
        ),
        buttons: [
          { label: t("app.common.delete_coll"), value: "go", tone: "danger" },
          { label: t("app.common.cancel"), value: "no" },
        ],
      });
      if (v !== "go") return;
      try {
        await source.shelfDelete(row.id, true);
        if (collFilter === row.id) setCollFilter(null);
        reloadSideLists();
        toast(t("app.toast.coll_deleted", { name: row.name }));
      } catch (e) {
        toast(String(e), true);
      }
    },
    [collFilter, toast]
  );

  /** 把整个分组导成一份快照（照 FontManager 的「从分组创建快照」）。
   *
   *  0.8：一次 `am_shelf_copy(src, 'snap', name)` 完成（旧写法是"取成员 → 建快照 →
   *  批量加"三步，中途失败会留半个快照）。
   */
  const snapshotFromColl = useCallback(
    async (row: CollRow) => {
      try {
        if (row.count === 0) {
          toast(t("app.toast.coll_empty", { name: row.name }), true);
          return;
        }
        // 0.8：一次 `am_shelf_copy`（旧写法三步：取成员 → 建快照 → 批量加，
        // 中途失败会留下半个快照）。
        revealSideDock("snapshots");
        const newRow = await source.shelfCopy(row.id, "snap", row.name);
        reloadSideLists();
        toast(t("app.toast.snap_from_coll", { name: row.name, count: newRow.itemCnt }));
      } catch (e) {
        toast(String(e), true);
      }
    },
    [toast, reloadSideLists]
  );

  const collMenu = useCallback(
    (row: CollRow, x: number, y: number) => {
      setCtx({
        x,
        y,
        /* 标记来源：只有它能让分组面板保持展开（见 CtxState.source） */
        source: "coll",
        items: [
          /* 顺序照 FontManager `collectionMenu`：改名 → 从分组建快照 → 筛选 → 删除。
             2026-11-19 owner：分组也要能开灵感板（快照能开，分组没理由不能）。 */
          { label: t("app.menu.rename"), action: () => setCollRenameId(row.id) },
          { kind: "separator" },
          {
            label: t("app.menu.open_board"),
            icon: "expand",
            action: () => void source.shelfOpen(row.id).catch((e: unknown) => toast(String(e), true)),
          },
          {
            label: t("app.menu.coll_create_snapshot", { name: row.name }),
            icon: "camera",
            action: () => void snapshotFromColl(row),
          },
          {
            label:
              collFilter === row.id
                ? t("app.menu.coll_unfilter", { name: row.name })
                : t("app.menu.only_tag", { tag: row.name }),
            icon: "funnel",
            action: () => {
              setCollFilter(collFilter === row.id ? null : row.id);
              /* 同标签：不再清目录，分组在当前库里看（0.4.24） */
              setTagFilter(null);
              setSnapFilter(null);
              setPage("assets");
            },
          },
          { kind: "separator" },
          {
            label: t("app.menu.coll_delete"),
            icon: "trash",
            danger: true,
            action: () => void deleteColl(row),
          },
        ],
      });
    },
    [collFilter, deleteColl, snapshotFromColl, toast]
  );

  /** 把一批素材加进某个分组（返回真正新增的条数，用于 toast） */
  const addToColl = useCallback(
    async (collId: number, ids: number[]) => {
      try {
        const rep = await source.shelfItemsAdd(collId, ids);
        const n = rep.inserted;
        const name = colls.find((c) => c.id === collId)?.name ?? t("app.common.group");
        reloadSideLists();
        /* 「没进来」的张数要写在 second line 里：只报「已加入 0 项」等于没解释。
           分成三态（AM081-507）：`inserted` 为 0 有两种完全不同的原因 ——
           ①`dropped > 0`：索引里找不到（图被移动/改名/删了），不是"已经在里面"；
           ②`dropped === 0`：确实都已经在分组里了。以前只看 `n > 0`，把①也说成"已经在里面"，
           用户以为分组里真有这些图（其实一张都没进去）。 */
        const notes: string[] = [];
        if (rep.dropped) notes.push(t("app.toast.import_unknown", { count: fmtCount(rep.dropped) }));
        toast(
          n > 0
            ? t("app.toast.coll_added", { name, count: fmtCount(n) })
            : rep.dropped > 0
              ? t("app.toast.import_unknown", { count: fmtCount(rep.dropped) })
              : t("app.toast.coll_already_has", { name }),
          false,
          /* second line 别把主文案再说一遍：dropped 已经写在主文案里时留空 */
          notes.join(" · ") || (n > 0 || rep.dropped > 0 ? undefined : t("app.toast.coll_already_has_detail"))
        );
        /* 加完成员立刻回收计数（AM081-510）：脏值/旧值不许留在侧栏上 */
        if (n > 0) afterShelfChange(collId);
      } catch (e) {
        toast(String(e), true);
      }
    },
    [afterShelfChange, colls, toast]
  );

  /** 从某个分类（分组 / 快照 / 标签）里移除一批素材（只断开关联，文件一个不动）。
   *
   *  入口：分类视图（ShelfView）里 Shift+右键的「从「{name}」移除」（AM081-529）。
   *  计数 / 侧栏 / 打开着的分类视图由 `am_shelf_items_remove` 广播的
   *  `shelf://changed` 事件驱动（主窗监听后 对账 + 刷侧栏 + 重载），这里只提示。 */
  const removeFromShelf = useCallback(
    async (shelfId: number, ids: number[], name: string) => {
      try {
        const n = await source.shelfItemsRemove(shelfId, ids);
        toast(
          n > 0
            ? t("app.toast.coll_removed", { name, count: fmtCount(n) })
            : t("app.toast.coll_not_in", { name }),
          false,
          t("app.toast.only_links_detail")
        );
      } catch (e) {
        toast(String(e), true);
      }
    },
    [toast]
  );

  /** 「加入分组…」的第二级菜单（右键 / 批量条共用） */
  const collPickMenu = useCallback(
    (ids: number[], x: number, y: number) => {
      if (!colls.length) {
        setCtx({
          x,
          y,
          items: [
            { kind: "heading", label: t("app.empty.no_collections") },
            {
              label: t("app.empty.no_collections_hint"),
              icon: "plus",
              action: () => setCtx(null),
            },
          ],
        });
        return;
      }
      setCtx({
        x,
        y,
        items: [
          { kind: "heading", label: t("app.menu.coll_pick_title", { count: ids.length }) },
          ...colls.map((c) => ({
            label: c.name,
            icon: "folder-open",
            action: () => void addToColl(c.id, ids),
          })),
        ],
      });
    },
    [colls, addToColl]
  );

  /** 快照那层弹窗里"写个新名字直接建好并加入"（四种入口共用） */
  const createAndTagSnapshot = useCallback(
    async (name: string) => {
      const p = snapPrompt;
      if (!p) return;
      try {
        if (p.mode === "merge" || p.mode === "diff") {
          /* 合并/差集不需要新名字 —— 「新建并加入」在这里没有意义，直接忽略 */
          setSnapPrompt(null);
          return;
        }
        revealSideDock("snapshots");
        const id = await source.shelfCreate("snap", name, null, null, null);
        setSnapPrompt(null);
        setRefreshKey((k) => k + 1);
        if (p.mode === "tag") await addTagToSnapshot(id, p.tag);
        else await addIdsToSnapshot(id, p.ids);
      } catch (e) {
        toast(String(e), true);
      }
    },
    [snapPrompt, toast, addTagToSnapshot, addIdsToSnapshot]
  );

  const snapshotMenu = useCallback(
    (id: number, x: number, y: number) => {
      const row = snaps.find((s) => s.id === id);
      if (!row) return;
      const on = snapFilter === id;
      const others = snaps.filter((s) => s.id !== id);
      const selCount = selectedIds.size;
      setCtx({
        x,
        y,
        items: [
          {
            label: on
              ? t("app.menu.snap_unfilter")
              : t("app.menu.snap_filter", { name: row.name }),
            icon: "funnel",
            action: () => {
              setSnapFilter(on ? null : id);
              if (!on) {
                /* 与标签/分组一致：跨目录看这一批，目录选择要清掉，
                   否则会变成"这个目录 AND 这份快照"，而快照里的图可能在别的目录 */
                setDir(null);
                setTagFilter(null);
                setCollFilter(null);
                setPage("assets");
              }
            },
          },
          {
            label: t("app.menu.snap_add_selected", { count: selCount }),
            icon: "plus",
            disabled: selCount === 0,
            action: () => void addIdsToSnapshot(id, [...selectedIds]),
          },
          { kind: "separator" },
          { label: t("app.menu.open_board"), icon: "expand", action: () => openSnapshot(row) },
          {
            label: t("app.menu.snap_reconcile"),
            icon: "search",
            action: () => void resolveSnapshot(row),
          },
          { kind: "separator" },
          { kind: "heading", label: t("app.menu.snap_with_other") },
          ...(others.length
            ? [
                {
                  label: t("app.menu.snap_merge"),
                  icon: "copy",
                  action: () => setSnapPrompt({ mode: "merge", srcId: id }),
                },
                {
                  label: t("app.menu.snap_diff"),
                  icon: "funnel",
                  action: () => setSnapPrompt({ mode: "diff", srcId: id }),
                },
              ]
            : [{ kind: "heading" as const, label: t("app.menu.snap_need_two") }]),
          { kind: "separator" },
          {
            label: t("app.menu.snap_export_manifest"),
            icon: "file",
            action: () => void exportSnapshot(row),
          },
          {
            label: t("app.menu.snap_export_zip"),
            icon: "file",
            action: () => void exportSnapshotZip(row),
          },
          { kind: "separator" },
          {
            label: t("app.menu.rename_short"),
            icon: "tag",
            action: () => setSnapRenaming({ id, name: row.name }),
          },
          {
            label: t("app.menu.snap_delete"),
            icon: "trash",
            danger: true,
            action: () => void deleteSnapshot(row),
          },
        ],
      });
    },
    [
      snaps,
      openSnapshot,
      resolveSnapshot,
      exportSnapshot,
      exportSnapshotZip,
      deleteSnapshot,
      snapFilter,
      selectedIds,
      addIdsToSnapshot,
    ]
  );


  const groupMenu = useCallback((name: string, x: number, y: number) => {
    setCtx({
      x,
      y,
      items: [
        {
          label: t("app.menu.group_edit"),
          icon: "tag",
          action: () => openTagEdit("group", name, x, y),
        },
      ],
    });
  }, []);

  /* ---------------- 标签组 / 颜色（0.5.0） ---------------- */

  /** 详情面板 chip 的颜色查表（按标签名） */
  const tagColorMap = useMemo(() => {
    const m: Record<string, string> = {};
    for (const t of tags) if (t.color) m[t.name] = t.color;
    return m;
  }, [tags]);

  const editColor = useCallback(
    async (color: string | null) => {
      const e = tagEdit;
      if (!e) return;
      try {
        if (e.kind !== "group") {
          /* 标签 / 自动标签（kind=rule）同走 shelf 改色 */
          const id = tagIdRef.current.get(e.name);
          if (id != null) await source.shelfSetColor(id, color);
        } else {
          const gid = groupIdRef.current.get(e.name);
          if (gid != null) await source.shelfGroupSetColor(gid, color);
        }
        setRefreshKey((k) => k + 1);
      } catch (err) {
        toast(String(err), true);
      }
    },
    [tagEdit, toast]
  );

  /** 改名：标签走「撞名即合并」，分组走唯一性校验。两边都把编辑卡切到新名字，否则下一次改色会打到旧名上 */
  const renameEntity = useCallback(
    async (next: string) => {
      const e = tagEdit;
      if (!e) return;
      try {
        if (e.kind !== "group") {
          const id = tagIdRef.current.get(e.name);
          if (id != null) await source.shelfRename(id, next);
          // 0.8 的 `shelfRename` 不再返回"合并了多少张"（撞名由 UNIQUE(kind,name) 拒绝）
          const merged = 0;
          const kind = e.kind;
          if (tagFilter === e.name) setTagFilter(next);
          /* 改完名立刻把反查表指向新名字，避免下一次改色/分组打到旧名上 */
          if (id != null) tagIdRef.current.set(next, id);
          toast(
            merged > 0
              ? t("app.toast.tag_merged", { name: next })
              : t("app.toast.renamed", { name: next }),
            false,
            merged > 0 ? t("app.toast.tag_merged_detail", { count: merged }) : undefined
          );
          setTagEdit((e) => ({ kind, name: next, x: e?.x ?? lastMouse.current.x, y: e?.y ?? lastMouse.current.y }));
        } else {
          const gid = groupIdRef.current.get(e.name);
          if (gid != null) await source.shelfGroupRename(gid, next);
          toast(t("app.toast.group_renamed", { name: next }));
          setTagEdit((e) => ({ kind: "group", name: next, x: e?.x ?? lastMouse.current.x, y: e?.y ?? lastMouse.current.y }));
        }
        setRefreshKey((k) => k + 1);
      } catch (err) {
        toast(String(err), true);
      }
    },
    [tagEdit, tagFilter, toast]
  );

  const moveTagToGroup = useCallback(
    async (group: string | null) => {
      const e = tagEdit;
      if (!e || e.kind === "group") return;
      try {
        const id = tagIdRef.current.get(e.name);
        const gid = group ? groupIdRef.current.get(group) ?? null : null;
        if (id != null) await source.shelfSetGroup(id, gid);
        toast(
          group
            ? t("app.toast.tag_moved_to_group", { tag: e.name, group })
            : t("app.toast.tag_removed_from_group", { tag: e.name })
        );
        setRefreshKey((k) => k + 1);
      } catch (err) {
        toast(String(err), true);
      }
    },
    [tagEdit, toast]
  );

  /** 删除自动标签（`kind='rule'`）：只删规则本身，素材与磁盘文件一个都不动。 */
  const deleteRuleShelf = useCallback(
    async (name: string) => {
      const v = await askRef.current({
        title: t("app.dialog.delete_rule_title", { name }),
        body: <p className="dlg-hint">{t("app.dialog.delete_rule_body")}</p>,
        buttons: [
          { label: t("app.common.delete"), value: "go", tone: "danger" },
          { label: t("app.common.cancel"), value: "no" },
        ],
      });
      if (v !== "go") return;
      try {
        const id = tagIdRef.current.get(name);
        if (id != null) await source.shelfDelete(id, true);
        if (tagFilter === name) setTagFilter(null);
        toast(t("app.toast.rule_deleted", { name }));
        setRefreshKey((k) => k + 1);
      } catch (err) {
        toast(String(err), true);
      }
    },
    [tagFilter, toast]
  );

  const deleteEntity = useCallback(async () => {
    const e = tagEdit;
    if (!e) return;
    setTagEdit(null);
    if (e.kind === "rule") {
      await deleteRuleShelf(e.name);
      return;
    }
    if (e.kind === "tag") {
      await deleteTagEverywhere(e.name);
      return;
    }
    const v = await askRef.current({
      title: t("app.dialog.disband_group_title", { name: e.name }),
      body: (
        <p className="dlg-hint">
          {t("app.dialog.disband_group_body_a")}
          <b>{t("app.dialog.disband_group_body_b")}</b>
          {t("app.dialog.disband_group_body_c")}
        </p>
      ),
      buttons: [
        { label: t("app.common.disband_group"), value: "go", tone: "danger" },
        { label: t("app.common.cancel"), value: "no" },
      ],
    });
    if (v !== "go") return;
    try {
      const gid = groupIdRef.current.get(e.name);
      if (gid != null) await source.shelfGroupDelete(gid);
      const n = 0;
      toast(
        t("app.toast.group_disbanded", { name: e.name }),
        false,
        t("app.toast.group_disbanded_detail", { count: n })
      );
      setRefreshKey((k) => k + 1);
    } catch (err) {
      toast(String(err), true);
    }
  }, [tagEdit, deleteTagEverywhere, deleteRuleShelf, toast]);

  /** 新建空标签（侧栏「+ 标签」）。已存在时后端静默成功，这里提示一句就够。 */
  const createTag = useCallback(
    async (name: string) => {
      try {
        revealSideDock("tags");
        await source.shelfCreate("tag", name, null, null, null);
        toast(
          t("app.toast.tag_created", { name }),
          false,
          t("app.toast.tag_created_detail")
        );
        setRefreshKey((k) => k + 1);
      } catch (err) {
        toast(String(err), true);
      }
    },
    [toast]
  );

  const createGroup = useCallback(
    async (name: string) => {
      try {
        revealSideDock("tags");
        await source.shelfGroupNew(name);
        toast(
          t("app.toast.group_created", { name }),
          false,
          t("app.toast.group_created_detail")
        );
        setRefreshKey((k) => k + 1);
      } catch (err) {
        toast(String(err), true);
      }
    },
    [toast]
  );

  /* ---------------- 移动（T01/T02/T11 共用）：体检 → 三选 → 阈值确认 → 落盘 ---------------- */
  const doMove = useCallback(
    async (paths: string[], target: string) => {
      if (!paths.length || !target) return;
      setBusy(true);
      try {
        const plan = await source.movePlan(paths, target);
        let policy: MovePolicy = "skip";
        if (plan.conflicts.length) {
          const v = await askRef.current({
            title: t("app.dialog.move_conflict_title", { count: plan.conflicts.length }),
            body: (
              <>
                <div className="dlg-list mono">
                  {plan.conflicts.slice(0, 6).map((n) => (
                    <div key={n}>{n}</div>
                  ))}
                  {plan.conflicts.length > 6 && (
                    <div>
                      {t("app.dialog.move_conflict_more", { count: plan.conflicts.length - 6 })}
                    </div>
                  )}
                </div>
                <p className="dlg-hint">{t("app.dialog.move_conflict_hint")}</p>
              </>
            ),
            buttons: [
              { label: t("app.dialog.keep_both"), value: "keep_both", tone: "accent" },
              { label: t("app.dialog.replace_old"), value: "replace", tone: "danger" },
              { label: t("app.dialog.skip_same"), value: "skip" },
            ],
          });
          if (!v) return;
          policy = v as MovePolicy;
        }

        if (plan.files > CONFIRM_MOVE_COUNT || plan.bytes > CONFIRM_MOVE_BYTES) {
          const v = await askRef.current({
            title: t("app.dialog.move_confirm_title", {
              files: fmtNum(plan.files),
              size: fmtSize(plan.bytes),
            }),
            body: (
              <p className="dlg-hint">
                {t("app.dialog.target_label")}
                <span className="mono">{target}</span>
                {plan.crossVolume && (
                  <>
                    <br />
                    {t("app.dialog.cross_volume_hint")}
                  </>
                )}
              </p>
            ),
            buttons: [
              { label: t("app.common.move_start"), value: "go", tone: "accent" },
              { label: t("app.common.cancel"), value: "no" },
            ],
          });
          if (v !== "go") return;
        } else if (plan.crossVolume) {
          toast(t("app.toast.cross_volume"), false, t("app.toast.cross_volume_detail"));
        }

        /* 交给后台线程执行（缺陷 #7）：这里只等「已经起跑」，
           逐项进度与收尾走 move://progress / move://done 两个事件。
           跨盘复制几百 MB 时界面仍然能滚动、能看缩略图。 */
        await source.moveStart(paths, target, policy);
        setProgress("batch", { done: 0, total: paths.length, label: t("app.toast.moving_now") });
      } catch (e) {
        toast(String(e), true);
      } finally {
        setBusy(false);
      }
    },
    [toast]
  );

  /* ---------------- 删除（单个 / 批量，T11 分片） ---------------- */
  const doDelete = useCallback(
    async (paths: string[], label: string) => {
      if (!paths.length) return;
      setBusy(true);
      try {
        const st = await source.statPaths(paths);
        const many = st.files > CONFIRM_DELETE_COUNT || paths.length > CONFIRM_DELETE_COUNT;
        const v = await askRef.current({
          title: t("app.dialog.delete_title", { label }),
          body: (
            <p className="dlg-hint">
              {paths.length > 1 ? t("app.dialog.delete_count", { count: paths.length }) : ""}
              {t("app.dialog.delete_files", {
                files: fmtNum(st.files),
                size: fmtSize(st.bytes),
              })}
              <br />
              {t("app.dialog.delete_hint")}
              {many && (
                <>
                  <br />
                  {t("app.dialog.delete_many_hint")}
                </>
              )}
            </p>
          ),
          buttons: [
            { label: t("app.common.move_to_trash"), value: "go", tone: "danger" },
            { label: t("app.common.cancel"), value: "no" },
          ],
        });
        if (v !== "go") return;

        let removed = 0;
        if (paths.length <= CHUNK) {
          removed = await source.remove(paths);
        } else {
          setProgress("batch", { done: 0, total: paths.length });
          for (let i = 0; i < paths.length; i += CHUNK) {
            const part = paths.slice(i, i + CHUNK);
            try {
              removed += await source.remove(part);
            } catch (e) {
              toast(
                t("app.toast.delete_chunk_failed", {
                  from: i + 1,
                  to: i + part.length,
                }),
                true,
                String(e)
              );
            }
            setProgress("batch", { done: Math.min(paths.length, i + part.length), total: paths.length });
          }
          clearProgress("batch");
        }
        toast(
          t("app.toast.deleted", { count: removed }),
          false,
          t("app.toast.deleted_detail")
        );
        setSelected(null);
        setSelectedIds(new Set());
        setRefreshKey((k) => k + 1);
      } catch (e) {
        clearProgress("batch");
        toast(String(e), true);
      } finally {
        setBusy(false);
      }
    },
    [toast]
  );

  /**
   * AM-0025：删除一个**子文件夹**（整夹 + 内容 → Windows 回收站，并从索引摘掉）。
   *
   * 为什么先弹确认框：这是**软件内不可撤销**的破坏性动作（还原只能去 Windows 回收站），
   * 所以正文要把完整路径摆出来 + 明说"进回收站、从索引移除、软件内不能撤销"。
   * 取消 = 什么都不做（磁盘/索引/侧栏零变化）。
   */
  const doDeleteDir = useCallback(
    async (p: string, name: string) => {
      const v = await askRef.current({
        title: t("app.dialog.delete_folder_title"),
        body: (
          <p className="dlg-hint">
            {t("app.dialog.delete_folder_body")}
            <br />
            <span className="dlg-path">{p}</span>
            <br />
            {t("app.dialog.delete_folder_note")}
          </p>
        ),
        buttons: [
          { label: t("app.common.cancel"), value: "no" },
          { label: t("app.menu.delete_folder"), value: "go", tone: "danger" },
        ],
      });
      if (v !== "go") return;
      try {
        const r = await source.deleteDir(p);
        toast(
          r.kind === "gone"
            ? t("app.toast.dir_gone", { name: r.name || name })
            : t("app.toast.dir_deleted", { name: r.name || name })
        );
        /* 正在看被删目录（或它的子目录）→ 回退到上级；否则只刷新列表与侧栏 */
        const cur = dir;
        if (cur && inPath(cur.path, p)) {
          const up =
            cur.parentId != null
              ? await source.dirNode(cur.parentId).catch(() => null)
              : null;
          setDir(up ?? null);
        }
        setRefreshKey((k) => k + 1);
      } catch (e) {
        toast(`${t("app.toast.dir_delete_failed")}：${String(e)}`, true);
      }
    },
    [dir, t, toast]
  );

  /* ---------------- 拖出窗口 / 拖到目录树（T01 / T02 / T11 批量） ---------------- */
  const dragMoveRef = useRef(doMove);
  dragMoveRef.current = doMove;

  /** 拖到快照行松手：只记内容指纹，文件一个都不动（与右键「加入快照…」同一件事） */
  const dropToSnapshot = useCallback(
    async (id: number, ids: number[]) => {
      try {
        const rep = await source.shelfItemsAdd(id, ids);
        const r = { added: rep.inserted, already: rep.existed, failed: Array.from({ length: rep.dropped }) };
        const name = snaps.find((s) => s.id === id)?.name ?? t("app.common.snapshot");
        setRefreshKey((k) => k + 1);
        const notes: string[] = [];
        if (r.already) notes.push(t("app.toast.snap_already", { count: fmtCount(r.already) }));
        if (r.failed.length) notes.push(t("app.toast.snap_failed", { count: fmtCount(r.failed.length) }));
        toast(
          t("app.toast.snap_recorded", { name, count: fmtCount(r.added) }),
          r.failed.length > 0,
          notes.join(" · ") || t("app.toast.snap_recorded_detail")
        );
        /* 拖进快照也是"加成员"，同一纪律：加完立刻回收计数（AM081-510） */
        if (r.added > 0) afterShelfChange(id);
      } catch (e) {
        toast(String(e), true);
      }
    },
    [afterShelfChange, snaps, toast]
  );

  /* 落点处理器：这批 id 该挂到哪个集合上。跟素材右键菜单里的三个动作是同一套语义，
     入口换成「拖过去松手」（owner 2026-11-19）。存 ref 是因为下面的拖拽监听
     是空依赖的常驻 effect —— 直接闭包会一直用第一次渲染时的那份函数。 */
  /** 拖到面板**头部**松手（owner 2026-11-20 复测仍报"拖到分组/标签没反应"）：
      用户瞄准的是「标签 / 分组 / 快照」那一条，展开后指针多半停在**头部**上
      （头部占最下面 32px，而且行列表在它上面），以前这里不是落点、松手什么都不会发生。
      现在头部也是落点：投到「当前筛选的那个，没有筛选就投第一个」，toast 会写
      实际进了哪个 —— 单行时零歧义，多行时名字就写在 toast 里，投错了再拖一次。 */
  const dropOnHead = useCallback(
    async (which: string, ids: number[]) => {
      if (which === "tags") {
        const name = tagFilter ?? tags[0]?.name;
        if (!name) {
          toast(t("app.empty.no_tags_lib"), true);
          return;
        }
        await applyTag(name, ids);
        return;
      }
      if (which === "collections") {
        const id = collFilter ?? colls[0]?.id;
        if (id == null) {
          toast(t("app.empty.no_colls_lib"), true);
          return;
        }
        await addToColl(id, ids);
        return;
      }
      if (which === "snapshots") {
        const id = snapFilter ?? snaps[0]?.id;
        if (id == null) {
          toast(t("app.empty.no_snaps_lib"), true);
          return;
        }
        await dropToSnapshot(id, ids);
      }
    },
    [tagFilter, tags, collFilter, colls, snapFilter, snaps, applyTag, addToColl, dropToSnapshot, toast]
  );

  /** 拖到侧栏「回收站」行松手（owner 2026-12-25）：走和右键「移到回收站」同一个 `doDelete`
      （确认框 → `source.remove` 进 Windows 回收站 + 摘索引 → toast → 刷新）。 */
  const dropOnTrash = useCallback(
    (paths: string[]) => {
      if (!paths.length) return;
      void doDelete(paths, t("app.common.n_assets", { count: paths.length }));
    },
    [doDelete, t]
  );

  const dragDropRef = useRef({ tag: applyTag, coll: addToColl, snap: dropToSnapshot, head: dropOnHead, trash: dropOnTrash });
  dragDropRef.current = { tag: applyTag, coll: addToColl, snap: dropToSnapshot, head: dropOnHead, trash: dropOnTrash };

  /* ---------------- 窗口内拖拽：自己画浮层、自己判落点 ----------------
     为什么不用系统拖放做窗口内的拖动（owner 2026-11-19 连着两次反馈的根因）：
     ① OLE 的拖影是 Windows 画的「小缩略图 + 文件名胶囊」，画在窗口**之上**，我们盖不住；
     ② `DoDragDrop` 是模态消息循环，鼠标整个被它接管，WebView 一个 mousemove 都收不到，
        hover 展开、实时高亮、跟手浮层全都做不了。

     现在分两段：指针在窗口内 → 全程自绘（浮层跟手、落点高亮、面板按需展开，松手就执行）；
     指针碰到窗口边缘 → 才把这趟交给系统（那时用户是在拖给 PS / 资源管理器），
     拖出去又拖回来还有 `am://drag-end` 兜底。 */
  type DragPayload = {
    paths: string[];
    ids: number[] | null;
    previewId: number | null;
    src: string | null;
    name: string;
    n: number;
  };
  const drag = useRef<DragPayload | null>(null);

  const hideGhost = useCallback(() => {
    ghostEl.current?.remove();
    ghostEl.current = null;
    document.body.classList.remove("am-dragging");
  }, []);

  const moveGhost = useCallback((x: number, y: number) => {
    const g = ghostEl.current;
    if (g) g.style.transform = `translate3d(${Math.round(x + 16)}px, ${Math.round(y + 16)}px, 0)`;
  }, []);

  /** 浮层：缩略图 + 文件名 + （多选时）张数。只改 transform，不动 React。 */
  const showGhost = useCallback(
    (p: DragPayload, x: number, y: number) => {
      hideGhost();
      const el = document.createElement("div");
      el.className = "drag-ghost";
      if (p.src) {
        const img = document.createElement("img");
        img.src = p.src;
        img.alt = "";
        img.draggable = false;
        el.appendChild(img);
      } else {
        const box = document.createElement("div");
        box.className = "drag-ghost-dir";
        box.innerHTML =
          '<svg width="22" height="22" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linejoin="round"><path d="M3 7a2 2 0 0 1 2-2h4l2 2h8a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2z"/></svg>';
        el.appendChild(box);
      }
      const nm = document.createElement("span");
      nm.className = "drag-ghost-name";
      nm.textContent = p.name;
      el.appendChild(nm);
      if (p.n > 1) {
        const c = document.createElement("span");
        c.className = "drag-ghost-n tabular";
        c.textContent = String(p.n);
        el.appendChild(c);
      }
      el.style.transform = `translate3d(${Math.round(x + 16)}px, ${Math.round(y + 16)}px, 0)`;
      document.body.appendChild(el);
      ghostEl.current = el;
      document.body.classList.add("am-dragging");
    },
    [hideGhost]
  );

  /** 指针压着谁：面板只在真的移过去时才展开；落点同一时刻只亮一行 */
  const markDropAt = useCallback((x: number, y: number) => {
    const el = document.elementFromPoint(x, y) as HTMLElement | null;
    /* 判定顺序**不能反**：分组面板复用了 `.tag-dock` 的样式，它的 class 里同时有
       `tag-dock` 和 `coll-dock`。先判 `.tag-dock` 会把分组当成标签 →
       展开的是上面那块标签面板、把分组顶走 → 指针落点来回切，
       表现就是"分组永远展不开、展开收起反复横跳"（owner 2026-11-20 报的）。
       快照段也要认：它默认是折叠的，不激活就渲染不出可投放的清单行。 */
    const dock = el?.closest<HTMLElement>(".coll-dock, .tag-dock, .snap-section");
    if (dock?.classList.contains("coll-dock")) setActiveDock("collections");
    else if (dock?.classList.contains("tag-dock")) setActiveDock("tags");
    else if (dock?.classList.contains("snap-section")) setActiveDock("snapshots");
    else setActiveDock(null);

    const hit =
      el?.closest<HTMLElement>(
        "[data-drop-tag],[data-drop-coll],[data-drop-snap],[data-drop-head],[data-dir-path],[data-drop-trash]"
      ) ?? null;
    if (hit !== hotRef.current) {
      hotRef.current?.removeAttribute("data-hot");
      hotRef.current = hit;
      hit?.setAttribute("data-hot", "");
    }
    /* 用 data-hot 而不是 class：React 重渲染（面板展开 / 行增删）会整体重写它管的
       className，手动加的 drop-hot 被抹掉之后就再也不亮 —— data-* 属性不在 JSX 里，
       React 不碰它，重渲染也保得住。 */
    /* 记住最后指针位置：面板的展开动画（height 110ms）会不断改变"指针下面是谁"，
       而鼠标停住不产生 mousemove —— 没有重估，高亮就可能停在 null，
       用户看着"亮都不亮"。重估由下面的 effect 驱动。 */
    lastPt.current = { x, y };
  }, []);

  /* 面板展开 / 收起是 110ms 的动画，动画期间"指针下面是谁"每一帧都在变。
     鼠标停住时没有 mousemove，markDropAt 不会再跑 —— 用 rAF 在动画期间
     反复按最后指针位置重估，动画稳定后高亮停在正确的落点上。 */
  useEffect(() => {
    if (!drag.current || !lastPt.current) return;
    let raf = 0;
    let n = 0;
    const tick = () => {
      if (!drag.current || n >= 12) return;
      if (lastPt.current) markDropAt(lastPt.current.x, lastPt.current.y);
      n++;
      raf = requestAnimationFrame(tick);
    };
    raf = requestAnimationFrame(tick);
    return () => cancelAnimationFrame(raf);
  }, [activeDockNow, markDropAt]);

  /* ---------------- 拖拽 click 闸门 ----------------
     拖完松手时 Chromium 会把**拖拽前的 mousedown** 和**松手时的 mouseup** 配成一对补发
     click，打在松手点上。落在「复制原文件」这类按钮上就是"拖个图松手 → 原文件进剪贴板"
     （owner 2026-11-21 两次截图：已复制原文件 / ×2 —— 正是 selPaths 的数量）。

     0.4.13 把拦截器装在**拖拽结束事件**里（`am://drag-end` / drag-drop），CDP 自测先 emit
     再 click 能过，真机照旧 —— 因为 OLE 一落地，渲染进程**先**补发 click，Rust 的
     `am://drag-end` 走 IPC 晚几毫秒才到，闸门永远晚一步。

     所以改成一个常驻的闸：**按下瓦片就压下去**（臂已抬起），松手后再保持一段才放行。
     闸门只是"关"，不放行任何 click，普通点击零开销。

     0.4.16（owner 2026-11-21 第三次复报仍会复制）：300ms 太短 —— 拖到资源管理器绕一圈
     再回来，OLE 归还后补发 click 的时间不稳定，实测能超过 300ms。两手一起上：
       ① 窗口拉到 800ms，且窗口内**第一次 click 吞掉后立即放行**（不误伤后续点击）
       ② 拖拽期间 + 放行窗口内给 body 挂 `data-dragging`，CSS 让 `.batch-bar`
          `pointer-events:none` —— 补发 click 打在松手点上时，按钮物理上就不接收。 */
  const dragGate = useRef({ on: false, until: 0 });
  const gateWatchdog = useRef<number | null>(null);
  /** 解除 `data-dragging` 的延时器：和放行窗口同寿，避免提前恢复 pointer-events */
  const ungateTimer = useRef<number | null>(null);

  /** 拖拽态标记：给 CSS 用（批量条在拖拽期间不接收指针事件） */
  const markDragging = useCallback((on: boolean) => {
    if (on) document.body.dataset.dragging = "1";
    else delete document.body.dataset.dragging;
  }, []);

  /** 压闸：拖拽开始（以及每次交接给系统拖放时）调用 */
  const armDragGate = useCallback(() => {
    dragGate.current = { on: true, until: 0 };
    markDragging(true);
    if (ungateTimer.current) {
      window.clearTimeout(ungateTimer.current);
      ungateTimer.current = null;
    }
    if (gateWatchdog.current) window.clearTimeout(gateWatchdog.current);
    /* 兜底：万一拖拽没起成、drag-end 也没来，闸门不能永远压着（那会让全界面点击失效）。
       慢拖超过 30 秒就续期，最多续 3 次（≈2 分钟），再长按"事件丢了"强行放闸。 */
    let left = 3;
    const tick = () => {
      if (dragGate.current.on && left-- > 0) {
        gateWatchdog.current = window.setTimeout(tick, 30000);
        return;
      }
      dragGate.current = { on: false, until: 0 };
      gateWatchdog.current = null;
      markDragging(false);
    };
    gateWatchdog.current = window.setTimeout(tick, 30000);
  }, [markDragging]);

  /** 放闸：拖拽结束调用，`ms` 内继续拦（吃掉补发的那个 click） */
  const releaseDragGate = useCallback(
    (ms = 800) => {
      if (gateWatchdog.current) {
        window.clearTimeout(gateWatchdog.current);
        gateWatchdog.current = null;
      }
      dragGate.current = { on: false, until: Date.now() + ms };
      /* data-dragging 跟放行窗口同寿：批量条这 ms 内都收不到指针事件，
         补发 click 打在松手点上也打不中按钮（闸门只拦 click，这层连 hit-test 都不给） */
      if (ungateTimer.current) window.clearTimeout(ungateTimer.current);
      ungateTimer.current = window.setTimeout(() => {
        ungateTimer.current = null;
        markDragging(false);
      }, ms);
    },
    [markDragging]
  );

  /** 常驻拦截器：capture 装在 window 上，React 的根容器收不到 → onClick 不触发 */
  useEffect(() => {
    const swallow = (ev: MouseEvent) => {
      const g = dragGate.current;
      if (g.on || Date.now() < g.until) {
        ev.stopPropagation();
        ev.preventDefault();
        /* 窗口内**第一次** click 吞掉后立刻放行：补发的那个只有一个，
           后面就是用户真实点击了，多吞会让"点一下没反应" */
        if (!g.on) g.until = 0;
      }
    };
    window.addEventListener("click", swallow, true);
    return () => window.removeEventListener("click", swallow, true);
  }, []);

  /** 收尾（松手 / Esc / 出窗 / 窗口失焦都走这里） */
  const clearDrag = useCallback(() => {
    drag.current = null;
    hideGhost();
    hotRef.current?.removeAttribute("data-hot");
    hotRef.current = null;
    setActiveDock(null);
    releaseDragGate();
  }, [hideGhost, releaseDragGate]);

  /**
   * 外部文件拖入的视觉收尾：提示条 + 落点高亮。
   * 特意**不走** `clearDrag`：那会放闸 800ms 并吞掉用户下一次点击 ——
   * 外部拖拽从没压过闸，松手后用户点哪儿都该立刻生效。
   */
  const clearExternalDrop = useCallback(() => {
    setExternalDrag(false);
    hotRef.current?.removeAttribute("data-hot");
    hotRef.current = null;
    setActiveDock(null);
  }, []);

  /** 保留旧调用点：闸门已经是常驻的，这里只把尾巴再延到放行窗口长度 */
  const blockNextClick = useCallback(() => {
    releaseDragGate(800);
  }, [releaseDragGate]);

  /**
   * 指针下面是什么落点。**只有这一处**读 data-* 选择器：
   * `dropHit`（窗口内拖拽）和外部文件拖入（`importDropped`）都靠它，
   * 以后加一种落点改这里一处就够。
   *
   * 顺序不能反：分组面板复用了 `.tag-dock` 样式，头部优先是因为指针停在
   * 展开后的头部时，行列表已经被顶到上面去了（见 `dropOnHead` 的注释）。
   */
  const dropTargetOf = useCallback((el: HTMLElement | null): DropTarget => {
    if (!el) return null;
    const headEl = el.closest<HTMLElement>("[data-drop-head]");
    if (headEl?.dataset.dropHead) return { kind: "head", which: headEl.dataset.dropHead };
    const tagEl = el.closest<HTMLElement>("[data-drop-tag]");
    if (tagEl?.dataset.dropTag) return { kind: "tag", tag: tagEl.dataset.dropTag };
    const collEl = el.closest<HTMLElement>("[data-drop-coll]");
    if (collEl?.dataset.dropColl) return { kind: "coll", id: Number(collEl.dataset.dropColl) };
    const snapEl = el.closest<HTMLElement>("[data-drop-snap]");
    if (snapEl?.dataset.dropSnap) return { kind: "snap", id: Number(snapEl.dataset.dropSnap) };
    /* 「这里不能放」要排在 `data-dir-path` 之前：拒绝标记是行级语义，
       比它外面可能套着的目录行更具体 */
    const denyEl = el.closest<HTMLElement>("[data-drop-deny]");
    if (denyEl?.dataset.dropDeny) return { kind: "deny", reason: denyEl.dataset.dropDeny };
    const row = el.closest<HTMLElement>("[data-dir-path]");
    if (row?.dataset.dirPath) return { kind: "dir", path: row.dataset.dirPath };
    /* 侧栏底栏「回收站」行（Tree.tsx `data-drop-trash`）：拖素材到这里 = 移到回收站 */
    if (el.closest<HTMLElement>("[data-drop-trash]")) return { kind: "trash" };
    /* 标题栏没有 data-* 标记（属于 Chrome 组件，不给拖拽开洞），
       只读 class 就够：它整条都是窗口拖动区，不会和别的落点重叠 */
    if (el.closest(".titlebar")) return { kind: "titlebar" };
    return null;
  }, []);

  /** 落点动作：标签 / 分组 / 快照只建关联；目录是**唯一**会动磁盘的落点 */
  const dropHit = useCallback(
    (el: HTMLElement | null, ids: number[] | null, paths: string[]) => {
      const hit = dropTargetOf(el);
      if (!hit) {
        /* 落在停靠面板里但没有可投放的行/头：必须给反馈。
           0.8.1 owner 原话「拖过去加不进去」＝ 这里曾经静默（面板空白处、
           折叠态列表、行与行之间的间隙都算）。 */
        if (el && el.closest(".tag-dock, .snap-section")) toast(t("app.toast.drop_deny_here"), true);
        return;
      }
      if (hit.kind === "deny") {
        toast(t("app.toast.drop_deny_auto"), true);
        return;
      }
      if (hit.kind === "head") {
        if (ids?.length) void dragDropRef.current.head(hit.which, ids);
        /* 拖的是文件夹：头部也只收素材条目，不然松手还是"什么都没发生" */
        else toast(t("app.toast.drop_folder_on_shelf"), true, t("app.toast.drop_folder_on_shelf_detail"));
        return;
      }
      if (hit.kind === "tag") {
        if (ids?.length) void dragDropRef.current.tag(hit.tag, ids);
        else {
          /* 拖的是文件夹：这些集合只装"素材条目"，装不了一个目录。
             不说清楚的话，用户只会看到"松手什么都没发生"。 */
          toast(t("app.toast.drop_folder_on_shelf"), true, t("app.toast.drop_folder_on_shelf_detail"));
        }
        return;
      }
      if (hit.kind === "coll") {
        if (ids?.length) void dragDropRef.current.coll(hit.id, ids);
        else {
          toast(t("app.toast.drop_folder_on_shelf"), true, t("app.toast.drop_folder_on_shelf_detail"));
        }
        return;
      }
      if (hit.kind === "snap") {
        if (ids?.length) void dragDropRef.current.snap(hit.id, ids);
        else {
          toast(t("app.toast.drop_folder_on_shelf"), true, t("app.toast.drop_folder_on_shelf_detail"));
        }
        return;
      }
      /* 回收站只收素材条目：拖的是目录树里的文件夹（ids === null）就明说删文件夹该走右键 */
      if (hit.kind === "trash") {
        if (!ids?.length) {
          toast(t("app.toast.drop_folder_on_trash"), true, t("app.toast.drop_folder_on_trash_detail"));
          return;
        }
        void dragDropRef.current.trash(paths);
        return;
      }
      /* 标题栏对窗口内拖拽没有语义（标题栏是"导入到库根"，只有外部文件才谈得上导入） */
      if (hit.kind === "titlebar") return;

      // 拖回自己所在的目录 = 无操作，别弹一堆提示
      const tl = hit.path.toLowerCase().replace(/[\\/]+$/, "");
      if (paths.every((x) => x.slice(0, x.lastIndexOf("\\") + 1).toLowerCase().replace(/[\\/]+$/, "") === tl)) {
        return;
      }
      void dragMoveRef.current(paths, hit.path);
    },
    [dropTargetOf, toast]
  );

  /** 当前"库根"的真实磁盘路径：外部文件落到标题栏时的目标 */
  const currentLibRootPath = useCallback((): string | null => {
    const cur = dirRef.current;
    if (cur) {
      const lid = libIdOf(cur.id);
      const root = libRootsRef.current.find((r) => libIdOf(r.id) === lid);
      if (root) return root.path;
    }
    /* 没选目录、但只登记了一个库：标题栏仍然是明确的入口。
       多个库时猜不出用户要哪个 —— 宁可让他先选，也别写进不相干的库。 */
    return libRootsRef.current.length === 1 ? libRootsRef.current[0].path : null;
  }, []);

  /**
   * 一个目录里现有的素材 id。`deep = true` 连子目录一起（拖进来的是一整个文件夹时，
   * 新图落在新建的子目录里，只扫当前层就找不到它们）。
   *
   * 外部文件导入后要"顺带进分组 / 打标签"，但后端 `am_import_files` 只回计数、
   * 不回新 id，又不能加命令（0.6.4 这条链路只改前端）。用导入前后两份清单做差集。
   * 扫不完（超大目录）返回 null：宁可这次不建关联，也绝不把老素材误挂进去。
   */
  const dirAssetIds = useCallback(
    async (dirId: number, deep: boolean): Promise<Set<number> | null> => {
      const ids = new Set<number>();
      let cursor: [number, number] | null = null;
      for (let page = 0; page < 100; page++) {
        const rows = await source.list({
          dirId,
          recursive: deep,
          kinds: null,
          text: "",
          sort: "mtime_desc",
          cursor,
          limit: 1000,
        });
        for (const a of rows) ids.add(a.id);
        if (rows.length < 1000) return ids;
        const last = rows[rows.length - 1];
        cursor = [last.mtime, last.id];
      }
      return null;
    },
    []
  );

  /**
   * 从资源管理器（或别的程序）拖进来的文件：**复制**进目标文件夹并入库。
   *
   * 与窗口内拖拽的区别只有一个字——内部拖到目录是"移动"，外部拖进来只能是"复制"
   * （源可能还在 U 盘/下载目录，移走等于替用户删了原文件，见 `fsops::copy_into`）。
   * 落点判断直接复用 `dropTargetOf`；标签/分组/快照这些集合装不了"还没入库的文件"，
   * 所以先导入、拿到新 id 再走内部拖拽同一套 handler。
   */
  const importDropped = useCallback(
    async (paths: string[], hit: DropTarget) => {
      if (!paths.length) return;
      try {
        const cur = dirRef.current;
        /* 标题栏 = 导入到当前库根；其余区域（含拖到某个目录行）= 当前打开的文件夹。
           外部文件的语义是"放进我正在看的这里"，不按目录行改写目标（那还会让人以为文件被移走了）。 */
        const dest = hit?.kind === "titlebar" ? currentLibRootPath() : cur?.path ?? null;
        if (hit?.kind === "trash") {
          /* 回收站只收「已经在库里的素材」：外部文件先入库，才能再拖进回收站 */
          toast(t("app.toast.drop_ext_on_trash"), true);
          return;
        }
        if (!dest) {
          /* 静默失败最气人：用户松手看不到任何反应，只会以为功能坏了 */
          toast(t("app.toast.import_need_folder"), true);
          return;
        }
        const assoc =
          hit?.kind === "tag" || hit?.kind === "coll" || hit?.kind === "snap" || hit?.kind === "head"
            ? hit
            : null;
        /* 拖进来的是文件夹时，新图会被放进新建的子目录 —— 差集必须连子目录一起扫。
           `statPaths` 会走一遍盘（导入本来也要走），文件数多于"拖进来的顶层条目数"
           就说明里面有文件夹。拿不准就按深的扫：宁可慢一点，也不能漏掉整批。 */
        let deep = true;
        if (assoc) {
          try {
            const st = await source.statPaths(paths);
            deep = st.files > paths.length;
          } catch {
            /* 读不到大小就按文件夹算（多加的只是扫描量，不会误关联） */
          }
        }
        const before = assoc && cur ? await dirAssetIds(cur.id, deep).catch(() => null) : null;

        const r = await source.importFiles(paths, dest);
        setRefreshKey((k) => k + 1);
        /* 一批只发一条 toast（拖几十个文件不该刷屏），口径与「选文件导入」一致 */
        const head =
          t("app.toast.import_imported", { count: r.copied }) +
          (r.skipped ? t("app.toast.import_skipped_count", { skipped: r.skipped }) : "");
        if (r.failed.length) {
          toast(head, true, t("app.toast.import_failed", { count: r.failed.length, error: r.failed[0][1] }));
        } else {
          toast(head, false, t("app.toast.import_added", { count: r.added }));
        }

        if (!assoc || !cur || !before) return;
        const after = await dirAssetIds(cur.id, deep).catch(() => null);
        if (!after) return;
        const ids = [...after].filter((id) => !before.has(id));
        if (!ids.length) return;
        if (assoc.kind === "tag") await dragDropRef.current.tag(assoc.tag, ids);
        else if (assoc.kind === "coll") await dragDropRef.current.coll(assoc.id, ids);
        else if (assoc.kind === "snap") await dragDropRef.current.snap(assoc.id, ids);
        else await dragDropRef.current.head(assoc.which, ids);
      } catch (e) {
        toast(String(e), true);
      }
    },
    [currentLibRootPath, dirAssetIds, t, toast]
  );
  /* 拖放订阅是长期存活的闭包：handler 走 ref，才拿得到最新的 dir/库根 */
  const importDroppedRef = useRef<(paths: string[], hit: DropTarget) => void>(() => {});
  importDroppedRef.current = (p, hit) => void importDropped(p, hit);

  const beginDrag = useCallback(
    (p: DragPayload, x: number, y: number) => {
      // 闸门在**按下瓦片**这一刻就压下去：拖出窗/拖回来松手时补发的那个 click 才拦得住
      armDragGate();
      drag.current = p;
      showGhost(p, x, y);
      markDropAt(x, y);
    },
    [armDragGate, showGhost, markDropAt]
  );

  /** 网格 / 详情面板里按住素材拖 */
  const onBeginDrag = useCallback(
    (a: Asset, x: number, y: number) => {
      // 拖的是「选中集合里的一员」就整批，否则只拖这一张
      const many = selectedIds.has(a.id) && selectedIds.size > 1;
      const list = many ? selPaths : [a.path];
      beginDrag(
        {
          paths: list,
          ids: many ? [...selectedIds] : [a.id],
          previewId: a.id,
          src: thumbSrc(a, 256),
          name: a.name,
          n: list.length,
        },
        x,
        y
      );
    },
    [beginDrag, selectedIds, selPaths, thumbSrc]
  );

  /** 目录树里按住文件夹拖（**源文件级**：拖到别的目录 = 移动整个文件夹） */
  const onDragDir = useCallback(
    (path: string, x: number, y: number) => {
      beginDrag(
        {
          paths: [path],
          ids: null,
          previewId: null,
          src: null,
          name: path.split(/[\\/]/).filter(Boolean).pop() ?? t("app.common.folder"),
          n: 0,
        },
        x,
        y
      );
    },
    [beginDrag]
  );

  /** 交给系统拖放的那一趟的完整载荷：拖回窗口时恢复自己的浮层用
      （`dragPaths/dragIds/dragPreview` 只够 `am://drag-end` 投放，不够画缩略图）。 */
  const handoffPayload = useRef<DragPayload | null>(null);
  /** 宽限窗到期后清 `ownDrag` 的计时器（见 `OWN_DRAG_LINGER_MS`）：一趟新交接开始要先取消它，
      免得旧交接的尾巴把新一趟的自有拖拽标记误清掉。 */
  const ownDragTimer = useRef<number | null>(null);
  /** 最后一条 `am://drag-move` 的时间戳：push 通道（Rust 16ms 一拍）刚喂过坐标，
      下面的 `cursorPosition` 轮询就在这 50ms 里让路，别再重复要一次位置。 */
  const lastDragPushAt = useRef(-Infinity);
  /** 启动 `cursorPosition` 轮询（实现在下面挂载一次的 effect 里）。
      轮询以前是整窗生命周期的常驻 rAF，每帧空跑；现在只在"有 handoff 载荷"期间跑：
      交接给系统拖放时踢一脚，载荷清空（drag-end / drop）后下一帧自己停。
      用 ref 而不是 state：它只是命令通道，变了也不该触发重渲。 */
  const startCursorPoll = useRef<() => void>(() => {});

  /** 这趟拖出窗口了 → 交给系统拖放（CF_HDROP，出口是磁盘原文件） */
  const handoffToSystem = useCallback(
    (d: DragPayload) => {
      clearDrag();
      /* clearDrag 会放闸，这里立刻重新压下去：系统拖放（OLE 模态循环）从交接到落地
         整段时间都算"拖拽中"，落地那一刻补发的 click 必须还在闸里 */
      armDragGate();
      handoffPayload.current = d;
      /* 载荷挂上了 → 踢一脚跟手轮询：它现在只在载荷期间排帧（以前是整窗常驻空跑） */
      startCursorPoll.current();
      /* 告诉各处的「文件拖入」监听：这一批是**自己拖出去的**，别当成新文件导入 */
      if (ownDragTimer.current !== null) {
        window.clearTimeout(ownDragTimer.current);
        ownDragTimer.current = null;
      }
      setOwnDrag(d.paths);
      dragPaths.current = d.paths;
      dragIds.current = d.ids;
      dragPreview.current = d.previewId;
      void source.dragOut(d.paths, d.previewId).catch((e) => {
        // 拖拽没起成 → 不会有 drag-end 事件来放闸，这里自己放；这笔交接没发生，标记也撤掉
        releaseDragGate();
        setOwnDrag(null);
        toast(String(e), true);
      });
    },
    [armDragGate, clearDrag, releaseDragGate, toast]
  );

  /* 窗口内拖拽的全局监听：移动 → 浮层跟手 + 判落点；松手 → 执行落点；Esc → 取消 */
  useEffect(() => {
    const onMove = (e: MouseEvent) => {
      const d = drag.current;
      if (!d) return;
      if (e.buttons !== 1) {
        clearDrag();
        return;
      }
      /* 真出窗了就交给系统。这里只看"超出视口"——窗口边缘 1px 不算：
         侧栏贴着左边，用户拖到侧栏最左一列是很正常的动作，不能当成拖出去。 */
      const W = window.innerWidth;
      const H = window.innerHeight;
      if (e.clientX < 0 || e.clientY < 0 || e.clientX > W || e.clientY > H) {
        handoffToSystem(d);
        return;
      }
      moveGhost(e.clientX, e.clientY);
      markDropAt(e.clientX, e.clientY);
    };
    /* 没设鼠标捕获时，指针移出视口就收不到 mousemove 了 —— 靠 mouseout 的
       `relatedTarget === null` 捕获"真的出窗"这一刻，把剩下的路交给系统拖放。 */
    const onOut = (e: MouseEvent) => {
      const d = drag.current;
      if (d && !e.relatedTarget) handoffToSystem(d);
    };
    const onUp = (e: MouseEvent) => {
      const d = drag.current;
      if (!d) return;
      /* 先取命中元素再收尾：收尾会摘掉高亮，但不影响 elementFromPoint。
         面板展开/收起有动画，松手那一刻行可能刚滑走几像素 —— 命中不到任何落点时，
         退回"最后一次高亮的那一行"（只在不远处才认，避免误投到隔壁行）。 */
      const hitEl = document.elementFromPoint(e.clientX, e.clientY) as HTMLElement | null;
      const within = "[data-drop-tag],[data-drop-coll],[data-drop-snap],[data-drop-head],[data-dir-path],[data-drop-trash]";
      let el = hitEl;
      const hot = hotRef.current;
      if (hot && !hitEl?.closest(within)) {
        const r = hot.getBoundingClientRect();
        const pad = 8;
        if (
          e.clientX >= r.left - pad &&
          e.clientX <= r.right + pad &&
          e.clientY >= r.top - pad &&
          e.clientY <= r.bottom + pad
        ) {
          el = hot;
        }
      }
      clearDrag();
      dropHit(el, d.ids, d.paths);
      /* 拖动结束后浏览器还会补一个 click：落在标签行上就会顺手切换筛选、
         落在分组行上就会切分组。一律吃掉（400ms 后自动失效，不影响下一次点击）。 */
      blockNextClick();
    };
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape" && drag.current) {
        e.preventDefault();
        e.stopPropagation();
        clearDrag();
      }
    };
    /* 拖出窗口**必然失焦**，这里如果照常放闸，OLE 模态循环那几秒里闸门就是开的，
       拖回来松手补发的 click 正好漏出去（0.4.15 之前漏了三次就是这个原因）。
       只要 handoffPayload 还挂着，说明这趟系统拖放没落地 —— 闸门和 data-dragging 都压着。 */
    const onBlur = () => {
      if (handoffPayload.current) return;
      clearDrag();
    };
    window.addEventListener("mousemove", onMove);
    window.addEventListener("mouseup", onUp);
    window.addEventListener("keydown", onKey, true);
    window.addEventListener("blur", onBlur);
    document.addEventListener("mouseout", onOut);
    return () => {
      window.removeEventListener("mousemove", onMove);
      window.removeEventListener("mouseup", onUp);
      window.removeEventListener("keydown", onKey, true);
      window.removeEventListener("blur", onBlur);
      document.removeEventListener("mouseout", onOut);
    };
  }, [blockNextClick, clearDrag, dropHit, handoffToSystem, markDropAt, moveGhost]);

  /* 系统拖放结束（只在"拖出窗口后又拖回来"时才走到这里）：
     窗口内的拖动已经在 `mouseup` 里就地处理了，这里只兜底命中测试。 */
  useEffect(() => {
    const off = onAppEvent<{ x: number; y: number; dropped: boolean }>("am://drag-end", (p) => {
      const paths = dragPaths.current;
      const ids = dragIds.current;
      dragPaths.current = null;
      dragIds.current = null;
      dragPreview.current = null;
      handoffPayload.current = null;
      /* 不在这里立刻清 `ownDrag`：WebView2 自己的 drop 事件常比这条事件晚到（AM081-525），
         那时 `handoffPayload` 已空，外部导入分支只能靠 `isOwnDrag` 认出「是自己拖回来的」，
         否则会把同一批库内路径再 `importFiles` 一遍，多弹一条「已导入 0 个（跳过 1）」。
         留一小段宽限窗（到期或外部分支认领后即清，见 `OWN_DRAG_LINGER_MS`）。 */
      if (ownDragTimer.current !== null) window.clearTimeout(ownDragTimer.current);
      ownDragTimer.current = window.setTimeout(() => {
        ownDragTimer.current = null;
        setOwnDrag(null);
      }, OWN_DRAG_LINGER_MS);
      clearDrag();
      /* OLE 路径同样要拦补发的 click：拖回来松手时 Chromium 会把丢了的
         mousedown 和这个 mouseup 配成一对 click（见 blockNextClick 注释）。
         放在早退之前：不管 dropped 与否、命中与否，拖拽一结束就拦。 */
      blockNextClick();
      if (!p.dropped || !paths?.length) return;
      // 松手点换算是 Rust 侧算好的 CSS 像素（已除过 DPR），这里直接命中测试
      dropHit(document.elementFromPoint(p.x, p.y) as HTMLElement | null, ids, paths);
    });
    /* Rust 轮询线程推的光标位置（16ms 一拍）：OLE 拖放期间 WebView 收不到
       mousemove、drag-over 又不持续，这是跟手的主力通道（坐标已是窗口内 CSS 像素）。
       与 cursorPosition 轮询、drag-over 事件互为备份，都是幂等操作。
       顺手记下时间戳：轮询发现 push 刚喂过坐标就跳过自己那趟 IPC（见下面的 poll）。 */
    const offMove = onAppEvent<{ x: number; y: number }>("am://drag-move", (p) => {
      const mine = handoffPayload.current;
      if (!mine) return;
      lastDragPushAt.current = performance.now();
      if (ghostEl.current) moveGhost(p.x, p.y);
      else showGhost(mine, p.x, p.y);
      markDropAt(p.x, p.y);
    });
    return () => {
      off();
      offMove();
    };
  }, [blockNextClick, clearDrag, dropHit, showGhost, moveGhost, markDropAt]);

  /* 拖出窗口后系统拖放接管（OLE 模态循环）。指针**回到窗口里**时，WebView2 自己的
     IDropTarget 接管拖拽视觉，系统的拖影被 Show(FALSE) 掉 —— 用户看到的就是
     「拖回来缩略图没了」（owner 2026-11-20）。恢复自己的浮层：
     enter/over → 按 handoff 时存的载荷重画 ghost + 重估落点；leave → 再收起来
     （窗口外由系统拖影接管）。drop 后的投放仍由上面的 am://drag-end 统一处理。 */
  useEffect(() => {
    if (!(window as unknown as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__) return;
    let dead = false;
    let un: (() => void) | null = null;
    void import("@tauri-apps/api/webview")
      .then(({ getCurrentWebview }) =>
        getCurrentWebview()
          .onDragDropEvent((e) => {
            const p = e.payload;
            const mine = handoffPayload.current;
            if (!mine) {
              /* 没有 handoff 载荷 = 从资源管理器 / 别的程序拖进来的**新文件**。
                 enter 只负责让界面明显"能接"，真正动作在 drop 时一次做完；
                 over 复用内部拖拽的高亮，分组 / 标签 / 快照面板照样会展开。
                 这条分支**不碰** drag / handoff / 闸门等内部拖拽状态。 */
              if (p.type === "leave") {
                clearExternalDrop();
                return;
              }
              const dpr = window.devicePixelRatio || 1;
              const x = p.position.x / dpr;
              const y = p.position.y / dpr;
              if (p.type === "enter") {
                setExternalDrag(true);
                markDropAt(x, y);
              } else if (p.type === "over") {
                markDropAt(x, y);
              } else {
                /* drop：**先取落点再收提示**。收起提示/面板会改变"指针下面是哪里"
                   （面板一收，行就从指针底下滑走），命中测试必须在收尾之前做。 */
                const el = document.elementFromPoint(x, y) as HTMLElement | null;
                const hit = dropTargetOf(el);
                clearExternalDrop();
                const paths = p.paths ?? [];
                /* 空路径以前直接 return —— 用户看到的就是"拖进去什么都没发生"。
                   拖的是文字/链接也会走到这里，给一句人话比静默强。 */
                if (!paths.length) toast(t("app.toast.drop_no_path"), true);
                else if (isOwnDrag(paths)) {
                  /* 自己拖出窗口又拖回来（AM081-525）：`am://drag-end` 已经先到并做完了
                     投放（dropHit → 正确分类 toast），这里只是因为 handoffPayload 已清
                     才落进外部导入分支 —— 素材本来就在库里，再 importFiles 只会「跳过 N」
                     并多弹一条误导 toast。标记就地认领销掉，别再导一遍。 */
                  if (ownDragTimer.current !== null) {
                    window.clearTimeout(ownDragTimer.current);
                    ownDragTimer.current = null;
                  }
                  setOwnDrag(null);
                } else importDroppedRef.current(paths, hit);
              }
              return;
            }
            /* leave 没有 paths：正有一趟自己的系统拖拽、指针又出了窗口 → 收起浮层，
               窗口外由系统拖影接管 */
            if (p.type === "leave") {
              hideGhost();
              return;
            }
            const came = p.type === "enter" || p.type === "drop" ? p.paths : [];
            const same =
              came.length === mine.paths.length &&
              [...came].sort((a, b) => a.localeCompare(b)).join("\n").toLowerCase() ===
                [...mine.paths].sort((a, b) => a.localeCompare(b)).join("\n").toLowerCase();
            if (!same) return; /* 别人拖进来的文件，交给上面的外部导入分支 */
            if (p.type === "enter") {
              /* 只在 enter 时画一次（浮层出现），跟手交给轮询 + over 双路 */
              const dpr = window.devicePixelRatio || 1;
              showGhost(mine, p.position.x / dpr, p.position.y / dpr);
            } else if (p.type === "over") {
              /* over 事件与下面的 cursorPosition 轮询互为备份：哪条通就走哪条，
                 两边都只做幂等的 moveGhost / markDropAt */
              const dpr = window.devicePixelRatio || 1;
              const x = p.position.x / dpr;
              const y = p.position.y / dpr;
              if (ghostEl.current) moveGhost(x, y);
              markDropAt(x, y);
            } else if (p.type === "drop") {
              /* am://drag-end 随后到，负责 clearDrag + 投放；这里只把载荷交出去。
                 click 拦截两条路都装（drop 事件比 drag-end 早到，谁先到谁拦） */
              blockNextClick();
              handoffPayload.current = null;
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
  }, [blockNextClick, clearExternalDrop, dropTargetOf, showGhost, hideGhost, moveGhost, markDropAt]);

  /* 拖回来之后的**跟手**：OLE 拖放期间 WebView 收不到 mousemove，drag-over 事件
     又不持续（实测浮层恢复了也不跟手），改用 `cursorPosition()` 轮询 ——
     它走 Win32 GetCursorPos，不依赖消息循环，系统拖放期间照样每帧都拿得到。
     窗口原点缓存一次：拖拽进行时鼠标被拖放占用，窗口不可能移动。
     「还在拖」的判定就是 `handoffPayload` 非空（drop / drag-end / 取消都会清）——
     所以排帧也只在载荷期间进行：交接给系统拖放时由 `startCursorPoll` 踢一脚，
     载荷一清（drag-end / webview drop）下一帧自己停。以前是无条件常驻 rAF，
     窗口整个生命周期每帧都要醒一次空跑。 */
  useEffect(() => {
    if (!(window as unknown as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__) return;
    let dead = false;
    let raf = 0;
    /** 是否已排帧：`start` 幂等，一帧只会排一次 */
    let running = false;
    let busy = false;
    let origin: { x: number; y: number; scale: number } | null = null;
    const poll = () => {
      /* 载荷没了就停排帧：接下来只剩收尾动作，没有跟手要做；下一次交接会再踢一脚 */
      if (dead || !handoffPayload.current) {
        running = false;
        return;
      }
      raf = requestAnimationFrame(poll);
      if (busy) return;
      /* push 通道刚喂过坐标（16ms 一拍），这一帧就不必再要一次 cursorPosition：
         两条通道做的是同一件事，系统拖放期间那是每帧 2 次 IPC + 2 次强制布局的重复劳动。
         50ms 没 push 就恢复轮询 —— 真机上 push 可能丢事件，兜底不能断。 */
      if (performance.now() - lastDragPushAt.current < DRAG_PUSH_QUIET_MS) return;
      busy = true;
      void (async () => {
        try {
          const { cursorPosition } = await import("@tauri-apps/api/window");
          const cur = await cursorPosition();
          const mine = handoffPayload.current;
          if (dead || !mine) return;
          if (!origin) {
            const { getCurrentWebviewWindow } = await import("@tauri-apps/api/webviewWindow");
            const w = getCurrentWebviewWindow();
            const ip = await w.innerPosition();
            const sf = await w.scaleFactor();
            origin = { x: ip.x, y: ip.y, scale: sf || 1 };
          }
          if (!handoffPayload.current) return;
          /* 屏幕物理坐标 → 窗口内 CSS 像素 */
          const x = (cur.x - origin.x) / origin.scale;
          const y = (cur.y - origin.y) / origin.scale;
          if (x < -40 || y < -40 || x > window.innerWidth + 40 || y > window.innerHeight + 40) {
            /* 光标在窗外：收起浮层（窗口外由系统拖影显示） */
            hideGhost();
            return;
          }
          if (ghostEl.current) moveGhost(x, y);
          else showGhost(mine, x, y);
          markDropAt(x, y);
        } catch {
          /* IPC 抖动：下一帧重试 */
        } finally {
          busy = false;
        }
      })();
    };
    /* 由 handoffToSystem 调用（挂载时不自动开始：没有载荷时它什么都没得跟） */
    const start = () => {
      if (dead || running) return;
      running = true;
      raf = requestAnimationFrame(poll);
    };
    startCursorPoll.current = start;
    return () => {
      dead = true;
      running = false;
      startCursorPoll.current = () => {};
      cancelAnimationFrame(raf);
    };
  }, [showGhost, hideGhost, moveGhost, markDropAt]);

  /* ---------------- 加库：原生文件夹选择器（T15） ---------------- */
  const onAddPath = async (path: string, label = t("app.toast.lib_added")) => {
    if (!path) return;
    await startScan(path, label);
  };

  const onAddFolder = async () => {
    try {
      /* 最多 3 个库（与 FontManager 的多库上限一致）。
         到顶了必须**明确告诉用户为什么**：只弹一条 toast 的话，用户点完"添加文件夹"
         看到选择框没出来（或者选完列表没变），结论是"这个功能坏了"。
         2026-11-16 用户就报过一次「选了资产文件夹，并没有在软件里显示出来」——
         真实原因就是库已经 3/3。 */
      const n = await source.libCount();
      if (n >= MAX_LIBS) {
        const roots = await source.roots().catch(() => []);
        /* 内置截图库也在 roots 里，但它不占名额 —— 不列出来，否则用户会数出 4 个 */
        const bi = await source.builtinRoots().catch(() => [] as string[]);
        const norm2 = (s: string) => s.replace(/[\\/]+$/, "").toLowerCase();
        const userRoots = roots.filter((r) => !bi.some((b) => norm2(b) === norm2(r.path)));
        await dlg.ask({
          title: t("app.dialog.lib_limit_title", { max: MAX_LIBS }),
          body: (
            <div className="grow">
              <p>{t("app.dialog.lib_limit_body", { max: MAX_LIBS })}</p>
              <p className="mono" style={{ marginTop: 6, opacity: 0.75, whiteSpace: "pre-line" }}>
                {userRoots.map((r) => r.path).join("\n")}
              </p>
              <p style={{ marginTop: 8 }}>
                {t("app.dialog.lib_limit_how_a")}
                <b>{t("app.dialog.lib_limit_how_b")}</b>
                {t("app.dialog.lib_limit_how_c")}
              </p>
            </div>
          ),
          buttons: [{ label: t("app.common.got_it"), value: "ok", tone: "accent" }],
        });
        return;
      }
      const p = await source.pickFolder(t("app.dialog.pick_lib_folder"));
      if (!p) return;
      /* 已经在库里就别再扫一遍（用户的库可能只有两三个，但重复点 + 很常见） */
      const existing = await source.roots().catch(() => []);
      const norm = (s: string) => s.replace(/[\\/]+$/, "").toLowerCase();
      if (existing.some((r) => norm(r.path) === norm(p))) {
        toast(t("app.toast.lib_exists"), true);
        return;
      }
      await onAddPath(p);
    } catch (e) {
      toast(String(e), true);
    }
  };

  /** 传给 `<Tree onAddLib>` 的「添加素材库」。
   *  为什么用 `useEvent` 而不是直接把 `onAddFolder` 传下去：`onAddFolder` 是普通函数，
   *  每次 App 渲染都是新引用 —— 而 `Tree` 是 `memo` 的（侧栏树跟着 App 每次重渲都重算
   *  是实打实的开销）。`useEvent` 给的引用永久稳定，调用时才读最新实现。 */
  const onAddLib = useEvent(() => void onAddFolder());

  /** 从素材库移除一个库根：只清索引。磁盘文件一个都不动（要删文件走回收站操作） */
  const onRemoveLib = async (path: string) => {
    const ok = await dlg.ask({
      title: t("app.dialog.remove_lib_title"),
      body: (
        <p>
          {t("app.dialog.remove_lib_body_a")}
          <b>{t("app.dialog.remove_lib_body_b")}</b>
          {t("app.dialog.remove_lib_body_c")}
        </p>
      ),
      buttons: [
        { label: t("app.common.cancel"), value: null as unknown as string },
        { label: t("app.common.remove"), value: "ok", tone: "danger" },
      ],
    });
    if (ok !== "ok") return;
    try {
      const n = await source.removeLib(path);
      /* 用户最容易误解的一步：以为"移除素材库"会删文件。提示里必须写清磁盘没动
         （0.1.35 起把这句话从确认框挪到结果提示里，两种时刻都看得见）。 */
      toast(
        t("app.toast.lib_removed"),
        false,
        t("app.toast.lib_removed_detail", { count: fmtNum(n) })
      );
      setDir(null);
      setSelected(null);
      setSelectedIds(new Set());
      setRefreshKey((k) => k + 1);
    } catch (e) {
      toast(String(e), true);
    }
  };

  /* ---------------- T23：评分 / 注释 / 来源 URL ----------------
     三样都是**人写的东西**（删了就找不回），所以：改完立刻回写列表与详情，
     不让界面显示旧值；写库失败就弹错误，绝不假装成功。 */
  const patchAsset = useCallback((ids: number[], patch: Partial<Asset>) => {
    const set = new Set(ids);
    // id 集合不变 → 标签不用重拉（让增量回填直接短路）；但别盖掉还没消费的 reset
    if (itemsMode.current !== "reset") itemsMode.current = "patch";
    setItems((prev) => prev.map((a) => (set.has(a.id) ? { ...a, ...patch } : a)));
    setSelected((cur) => (cur && set.has(cur.id) ? { ...cur, ...patch } : cur));
  }, []);

  const onSetRating = useCallback(
    async (ids: number[], rating: number) => {
      try {
        await source.setRating(ids, rating);
        patchAsset(ids, { rating });
      } catch (e) {
        toast(String(e), true);
      }
    },
    [patchAsset, toast]
  );

  const onSetNote = useCallback(
    async (id: number, note: string) => {
      try {
        await source.setNote(id, note);
        patchAsset([id], { note });
      } catch (e) {
        toast(String(e), true);
      }
    },
    [patchAsset, toast]
  );

  const onSetSource = useCallback(
    async (id: number, url: string) => {
      try {
        await source.setSource(id, url);
        patchAsset([id], { sourceUrl: url });
      } catch (e) {
        toast(String(e), true);
      }
    },
    [patchAsset, toast]
  );

  const onNewSubfolder = async (parent: string) => {
    const name = window.prompt(t("app.dialog.new_folder_prompt"), "");
    if (!name) return;
    try {
      await source.mkdir(parent, name);
      toast(t("tree.folder_created"));
      setRefreshKey((k) => k + 1);
    } catch (e) {
      toast(String(e), true);
    }
  };

  const onRescan = async () => {
    if (!dir) {
      toast(t("app.toast.pick_lib_first"), true);
      return;
    }
    await startScan(dir.path, t("app.common.rescan"));
  };

  const onReveal = async (a: Asset) => {
    try {
      await source.reveal(a.path);
    } catch (e) {
      toast(String(e), true);
    }
  };

  const onOpenDefault = async (a: Asset) => {
    try {
      await source.openDefault(a.path);
    } catch (e) {
      toast(String(e), true);
    }
  };

  /* 另存为：走系统保存对话框，原样复制字节（动图/RAW/PSD 都成立） */
  const onSaveAs = async (a: Asset) => {
    try {
      const dst = await source.saveAs(a.path, a.name);
      if (dst) toast(t("app.toast.saved_as"), false, dst);
    } catch (e) {
      toast(String(e), true);
    }
  };

  /* 调整尺寸（T38）：长边三档 → 选位置 → 重新编码另存。
     原图一个字节都不动（这是"另存一份"，不是编辑器）。 */
  const onResize = async (a: Asset) => {
    const pick = await dlg.ask({
      title: t("app.dialog.resize_title"),
      body: (
        <div className="dlg-note">
          {t("app.dialog.resize_body_a", {
            width: a.width || "?",
            height: a.height || "?",
          })}
          <br />
          {t("app.dialog.resize_body_b")}
        </div>
      ),
      buttons: [
        { label: t("app.dialog.resize_512"), value: "512" },
        { label: t("app.dialog.resize_1024"), value: "1024" },
        { label: t("app.dialog.resize_2048"), value: "2048", tone: "accent" },
      ],
    });
    if (!pick) return;
    try {
      const out = await source.resizeSave(a.path, Number(pick), "png");
      if (out) {
        toast(
          t("app.toast.saved_size", { width: out.width, height: out.height }),
          false,
          `${(out.bytes / 1024).toFixed(0)} KB · ${out.path}`
        );
      }
    } catch (e) {
      toast(String(e), true);
    }
  };

  const onCopyFile = async (paths: string[]) => {
    try {
      await source.copyFile(paths);
      toast(
        paths.length > 1
          ? t("app.toast.copied_files", { count: paths.length })
          : t("app.toast.copied_file"),
        false,
        t("app.toast.copied_file_detail")
      );
    } catch (e) {
      toast(String(e), true);
    }
  };

  /* 改名：入口只负责「把详情顶栏切到编辑态」，真正的落盘在 commitRename。
     以前这里弹 window.prompt（系统灰框，和整个界面不是一个东西），
     owner 2026-11-17 明确要求：所有改名都在顶栏文件名上就地改，不弹窗。 */
  const onRename = (a: Asset) => {
    setSelected(a);
    setSelectedIds(new Set([a.id]));
    setRenameId(a.id);
  };

  const commitRename = async (a: Asset, raw: string) => {
    setRenameId(null);
    const name = raw.trim();
    if (!name || name === a.name) return;
    try {
      await source.rename(a.path, name);
      toast(t("app.toast.renamed_file"));
      setRefreshKey((k) => k + 1);
    } catch (e) {
      toast(String(e), true);
    }
  };

  /* 回收站：进页面时拉一次；还原/彻底删除/清空后自己刷新一遍 */
  const loadTrash = useCallback(async () => {
    try {
      const list = await source.trashList();
      setTrash(list);
      /* 勾选里可能留着已经不存在的 id（清空、或别处删掉），不清掉批量条会显示
         一个点不动的数字 */
      setTrashSelIds((cur) => {
        if (!cur.size) return cur;
        const alive = new Set(list.map((x) => x.id));
        const next = new Set([...cur].filter((id) => alive.has(id)));
        return next.size === cur.size ? cur : next;
      });
      /* 预览地址按**账本 id**现开（`thumb://` 只认素材 id）。
         一次全拉：回收站通常几十条，令牌表后端自己会裁。 */
      const urls = await source.trashMedia(list.map((t) => t.id)).catch(() => []);
      const map: Record<string, string> = {};
      list.forEach((t, i) => {
        const u = urls[i];
        if (u) map[t.id] = u;
      });
      setTrashThumbs(map);
    } catch (e) {
      toast(String(e), true);
    }
  }, [toast]);

  useEffect(() => {
    if (page === "trash") void loadTrash();
  }, [page, refreshKey, loadTrash]);

  /* 还原/彻底删除成功后一律清空勾选：批次里的条目已经不在列表里了，
     留着勾选只会让批量条上的数字骗人。 */
  const restoreTrash = async (ids: string[], to?: string) => {
    try {
      const n = await source.trashRestore(ids, to);
      toast(
        to
          ? t("app.toast.restored_to", { count: n, path: to })
          : t("app.toast.restored", { count: n })
      );
      if (trashSel && ids.includes(trashSel)) setTrashSel(null);
      setTrashSelIds(new Set());
      await loadTrash();
      setRefreshKey((k) => k + 1);
    } catch (e) {
      toast(String(e), true);
    }
  };

  /* 彻底删除**没有撤销**（只先进系统回收站），所以无论一条还是一批都要先问一次。
     行尾按钮、详情面板、批量条三个入口都走这里 —— 确认框只在一个地方写。 */
  const purgeTrash = async (ids: string[]) => {
    if (!ids.length) return;
    const ok = await dlg.ask({
      title: t("app.dialog.purge_trash_title", { count: ids.length }),
      body: <p>{t("app.dialog.purge_trash_body")}</p>,
      buttons: [
        { label: t("app.common.cancel"), value: null as unknown as string },
        { label: t("app.common.delete"), value: "ok", tone: "danger" },
      ],
    });
    if (ok !== "ok") return;
    try {
      const n = await source.trashPurge(ids);
      toast(t("app.toast.purged", { count: n }));
      if (trashSel && ids.includes(trashSel)) setTrashSel(null);
      setTrashSelIds(new Set());
      await loadTrash();
    } catch (e) {
      toast(String(e), true);
    }
  };

  const emptyTrash = async () => {
    const ok = await dlg.ask({
      title: t("app.dialog.empty_trash_title", { count: trash.length }),
      body: <p>{t("app.dialog.empty_trash_body")}</p>,
      buttons: [
        { label: t("app.common.cancel"), value: null as unknown as string },
        { label: t("app.common.empty"), value: "ok", tone: "danger" },
      ],
    });
    if (ok !== "ok") return;
    try {
      const n = await source.trashEmpty();
      toast(t("app.toast.trash_emptied", { count: n }));
      await loadTrash();
    } catch (e) {
      toast(String(e), true);
    }
  };

  /* 回收站的筛选与排序（0.3.29，owner 2026-11-19）：
     顶栏那套控件在这里只认三件事 —— 搜名字/路径、按扩展名筛、按删除时间/名称/大小排。
     标签、评分、颜色、文件夹对它没有意义（文件已经不在库里了），所以菜单里也不列。 */
  const trashFormats = useMemo(() => {
    const m = new Map<string, number>();
    for (const t of trash) {
      const i = t.name.lastIndexOf(".");
      const ext = i > 0 ? t.name.slice(i + 1).toLowerCase() : "";
      if (!ext) continue;
      m.set(ext, (m.get(ext) ?? 0) + 1);
    }
    return [...m.entries()].sort((a, b) => b[1] - a[1]) as [string, number][];
  }, [trash]);

  const trashShown = useMemo(() => {
    const q = text.trim().toLowerCase();
    const list = trash.filter((t) => {
      if (trashFormat) {
        const i = t.name.lastIndexOf(".");
        const ext = i > 0 ? t.name.slice(i + 1).toLowerCase() : "";
        if (ext !== trashFormat) return false;
      }
      if (!q) return true;
      return (
        t.name.toLowerCase().includes(q) || t.originalPath.toLowerCase().includes(q)
      );
    });
    const cmp: Record<string, (a: TrashEntry, b: TrashEntry) => number> = {
      mtime_desc: (a, b) => b.deletedAt - a.deletedAt,
      name_asc: (a, b) => a.name.localeCompare(b.name, "zh"),
      size_desc: (a, b) => b.size - a.size,
    };
    return [...list].sort(cmp[sort] ?? cmp.mtime_desc);
  }, [trash, text, trashFormat, sort]);

  /* 回收站详情**常驻**（owner 2026-11-19）：有条目时右侧一直在，没选中就默认第一条。
     为什么要默认选：不选的话右侧是块空面板，用户得先点一下才知道里面有什么；
     而"回收站里有几张图"这件事本身就是进这个页面的目的。 */
  useEffect(() => {
    /* 只要离开回收站就丢掉勾选：下次进来还挂着上次的批量集合，是"我没选它却在里面"的坑 */
    if (page !== "trash") {
      setTrashSelIds((cur) => (cur.size ? new Set() : cur));
      return;
    }
    if (trashSel && trashShown.some((x) => x.id === trashSel)) return;
    setTrashSel(trashShown[0]?.id ?? null);
  }, [page, trashShown, trashSel]);

  /* 回收站的选择（Ctrl 加减 / Shift 连滑 / Ctrl+A 全选 / Esc 清空）。
     手感刻意和网格一致，但**不共用 selectedIds**：那边存的是素材数字 id，
     这边是账本字符串 id，混在一个 Set 里迟早出事。 */
  const pickTrash = (id: string, mods: { ctrl: boolean; shift: boolean }) => {
    setTrashSel(id);
    if (mods.shift && trashAnchor.current) {
      const from = trashShown.findIndex((x) => x.id === trashAnchor.current);
      const to = trashShown.findIndex((x) => x.id === id);
      if (from >= 0 && to >= 0) {
        const [s, e] = from <= to ? [from, to] : [to, from];
        setTrashSelIds(new Set(trashShown.slice(s, e + 1).map((x) => x.id)));
        return;
      }
    }
    if (mods.ctrl) {
      setTrashSelIds((cur) => {
        const n = new Set(cur);
        if (n.has(id)) n.delete(id);
        else n.add(id);
        return n;
      });
      trashAnchor.current = id;
      return;
    }
    setTrashSelIds(new Set([id]));
    trashAnchor.current = id;
  };

  /* 复选框只改这一条，不动锚点：勾一堆之后还想 Shift 连选时，锚点应该还是上次单击那条 */
  const toggleTrash = (id: string) => {
    setTrashSel(id);
    setTrashSelIds((cur) => {
      const n = new Set(cur);
      if (n.has(id)) n.delete(id);
      else n.add(id);
      return n;
    });
  };

  const selectAllTrash = () => {
    setTrashSelIds(new Set(trashShown.map((x) => x.id)));
  };

  /* 开大图：网格双击、详情里的「看图」都走这一处。
     双击和空格是**同一个开关**（owner 2026-11-22）：已经在看这张 → 关掉；
     灯箱开着但操作的是另一张 → 换过去。 */
  const openLightbox = (a: Asset) => {
    if (lightbox !== null && items[lightbox]?.id === a.id) {
      setLightbox(null);
      return;
    }
    const i = items.findIndex((x) => x.id === a.id);
    setLightbox(i >= 0 ? i : 0);
  };

  /**
   * 主窗撤销 / 重做（AM-0023）：栈在 Rust core（`App.journal`，**会话级**、只内存），
   * 这里只发命令 + 刷新界面。
   *  · 空栈 → `{applied:false, message:""}` → **静默**（无写入、不报红，AC-11/AC-18）；
   *  · 失败（例如原位置已有同名文件）→ `{applied:false, message:"…"}` → 红字（AC-19）；
   *  · 成功 → 刷新 `refreshKey`（侧栏计数 / 列表 / 回收站一起刷，与既有删除/还原同一条路）。
   * 步数上限每次现读 `prefsRef`（用户在设置里改完立刻生效，不用重启）。
   */
  const runUndo = useCallback(
    async (redo: boolean) => {
      try {
        const limit = clampUndoSteps(prefsRef.current.undoSteps);
        const r = redo ? await source.redo(limit) : await source.undo(limit);
        if (r.applied) {
          if (r.message) toast(r.message);
          setRefreshKey((k) => k + 1);
        } else if (r.message) {
          toast(r.message, true);
        }
      } catch (e) {
        toast(String(e), true);
      }
    },
    [toast]
  );
  const onUndo = useCallback(() => void runUndo(false), [runUndo]);
  const onRedo = useCallback(() => void runUndo(true), [runUndo]);

  const onOpenLibrary = async () => {
    const rs = await source.roots();
    const p = dir?.path ?? rs[0]?.path;
    if (!p) {
      toast(t("app.toast.no_library"), true);
      return;
    }
    try {
      await source.reveal(p);
    } catch (e) {
      toast(String(e), true);
    }
  };

  /* 贴图：开一扇"就是那张图"的独立窗口（照果核看图的无边框模式）。
     为什么不在主窗里做：截图时主窗的侧栏/顶栏/详情栏都会进画面。
     `items` 整个带过去，方向键在里面直接翻。 */
  const openPeek = useCallback(
    (a: Asset) => {
      /* 埋点：按下的时刻（只在 AM_PEEK_PERF 联调时记）。放在 invoke **之后**发，
         免得这条诊断 IPC 抢在贴图请求前面，把要测的数弄脏。 */
      const tPress = Date.now();
      const list = items.length ? items : [a];
      const i = Math.max(0, list.findIndex((v) => v.id === a.id));
      // 记住上次缩放到的长边（同一个 origin，localStorage 两个窗口共用）
      const last = Number(localStorage.getItem("am.peek.longEdge") ?? "") || undefined;
      void source
        .peekOpen(
          list.map((v) => v.id),
          i,
          last
        )
        .catch((e) => toast(String(e), true));
      if (localStorage.getItem("am.peek.perf") === "1") {
        const inv = (
          window as unknown as {
            __TAURI_INTERNALS__?: { invoke: (c: string, a?: unknown) => Promise<unknown> };
          }
        ).__TAURI_INTERNALS__?.invoke;
        if (inv) {
          void inv("am_peek_perf", { label: "main", stage: "press", at: tPress }).catch(() => {});
        }
      }
    },
    [items, toast]
  );

  /* 中键（滚轮按下去）= 立刻贴图。
     素材格上的左键有选择语义、右键有菜单，中键在浏览器里是"自动滚动"，在这里正好空着。 */
  useEffect(() => {
    const onDown = (e: MouseEvent) => {
      if (e.button !== 1) return;
      const t = e.target as HTMLElement | null;
      const tile = t?.closest<HTMLElement>("[data-asset-id]");
      if (!tile) return;
      e.preventDefault();
      const id = Number(tile.dataset.assetId);
      /* 分类视图的活成员现在也在 `items` 里，统一走 `resolveTileAsset` 认回素材 */
      const a = resolveTileAsset(id);
      if (a) openPeek(a);
    };
    document.addEventListener("mousedown", onDown, true);
    return () => document.removeEventListener("mousedown", onDown, true);
  }, [resolveTileAsset, openPeek]);

  /* 右键菜单「所属标签 / 所属分组」（owner 2026-11-23，只读）。
     截图库（内置库）的标签/分组元数据是跟当前库**合并显示**的（core/src/lib.rs:478），
     从界面上看不出某张图到底挂在哪些标签、哪些分组里，所以在这里补一份只读清单。
     约束：菜单先弹、数据后填；最多列 6 个，其余折成「还有 N 个」；失败就显示「无」。 */
  const fmtBelongs = (xs: string[], ids: number[]) => {
    if (!xs.length) return t("app.menu.belongs_none");
    const lead =
      ids.length > 1
        ? `${t("app.menu.belongs_summary", { count: ids.length, n: xs.length })} · `
        : "";
    const head = xs.slice(0, 6).join(" · ");
    const tail =
      xs.length > 6 ? ` · ${t("app.menu.belongs_more", { count: xs.length - 6 })}` : "";
    return `${lead}${head}${tail}`;
  };

  const loadTagsBelongs = async (ids: number[]) => {
    try {
      // 和 tagMap 一样分片：上千项时一条 SQL 会顶到 SQLite 的变量上限
      const chunks: number[][] = [];
      for (let i = 0; i < ids.length; i += 400) chunks.push(ids.slice(i, i + 400));
      const parts = await Promise.all(
        chunks.map((c) =>
          source.shelvesOfAssets(c).then(
            (rows) => rows.map((r) => [r.gid, r.tags] as [number, string[]]),
            () => [] as [number, string[]][],
          )
        )
      );
      const set = new Set<string>();
      for (const [, tags] of parts.flat()) for (const tg of tags) set.add(tg);
      return fmtBelongs([...set].sort((a, b) => a.localeCompare(b, "zh")), ids);
    } catch {
      return t("app.menu.belongs_none");
    }
  };

  const loadCollsBelongs = async (ids: number[]) => {
    try {
      const idSet = new Set(ids);
      /* **方向必须是"分组 → 成员"**（`shelfItemsPage`）。
         遍历分组而不是遍历素材：分组通常个位数、选中可能上千，
         前者的 IPC 次数小两个量级。单条失败当没命中，不能整段空掉。 */
      const hit = await Promise.all(
        colls.map(async (c) => {
          try {
            const page = await source.shelfItemsPage(c.id, null, 2000);
            return page.items.some((m) => m.gid != null && idSet.has(m.gid)) ? c.name : null;
          } catch {
            return null;
          }
        })
      );
      return fmtBelongs(hit.filter((x): x is string => !!x), ids);
    } catch {
      return t("app.menu.belongs_none");
    }
  };

  /* ---------------- 插件菜单（AM-0039 · M1） ----------------
     素材右键「插件 ›」只列**确实能接活**的插件项：开关开着 + 进程活着 + 没有 error
     （后端的 `running` 已经是「开关开着且进程活着」的合并真相，崩了会被摘掉）。
     总开关关掉 / 插件停用 / 没起来 → 这个二级菜单整个不出现（不给"点了没反应"的入口）。
     `plugins:changed` 是后端在装 / 启停 / 崩溃后广播的；这里只存菜单，不碰启停。
     最多 12 项（超出的截断）：二级面板只贴边不滚动，再多会顶出窗口。 */
  const [pluginMenus, setPluginMenus] = useState<{ id: string; title: string }[]>([]);
  useEffect(() => {
    if (!source.desktop) return;
    let alive = true;
    const reload = () => {
      void source
        .pluginsList()
        .then((list) => {
          if (!alive) return;
          const items: { id: string; title: string }[] = [];
          for (const p of list) {
            if (!p.enabled || !p.running || p.error) continue;
            for (const m of p.menus) {
              if (m.on !== "asset") continue;
              items.push({ id: p.id, title: m.title });
            }
          }
          setPluginMenus(items.slice(0, MAX_PLUGIN_MENUS));
        })
        .catch(() => {
          /* 拿不到清单就当没有插件菜单 —— 右键菜单不该因为插件系统报错而消失 */
          if (alive) setPluginMenus([]);
        });
    };
    reload();
    const off = onAppEvent<null>("plugins:changed", reload);
    return () => {
      alive = false;
      off();
    };
  }, []);

  /* ---------------- 右键菜单 ----------------
     一处接管全窗口：
     · 页面任意处右键都 preventDefault，WebView2 那套「返回/刷新/另存为/打印」不再出现；
     · 输入框除外（系统自带的剪切/复制/粘贴是刚需，别一起砍掉）；
     · 素材格 / 目录树行 / 空白区各给一份真菜单，所有条目都接到已有的命令上。
     多选时菜单作用于**整个选中集合**（T11）。 */
  useEffect(() => {
    const onCtx = (e: MouseEvent) => {
      const hitEl = e.target as HTMLElement | null;
      if (!hitEl) return;
      // 弹层上不许冒出浏览器菜单，也不额外叠一层菜单
      if (hitEl.closest(".set-scrim") || hitEl.closest(".lightbox") || hitEl.closest(".ctx-menu") || hitEl.closest(".dlg-scrim")) {
        e.preventDefault();
        return;
      }
      if (hitEl.closest('input, textarea, [contenteditable="true"]')) return;

      e.preventDefault();
      const x = e.clientX;
      const y = e.clientY;
      const show = (menu: CtxItem[]) => setCtx({ x, y, items: menu });

      const tile = hitEl.closest<HTMLElement>("[data-asset-id]");
      /* 主界面 / 分类视图的素材瓦片：**不按 Shift 的右键 = 就地看详情**（0.4.24）。
         分类视图的活成员现在也在同一份 `items` 里，`resolveTileAsset` / `inList` /
         多选集合全部与资源库同一套语义。 */
      if (tile && !e.shiftKey) {
        const hitId = Number(tile.dataset.assetId);
        const a = resolveTileAsset(hitId);
        if (a) {
          /* 已经在主列表的多选集合里就保留集合（原行为）；分类视图没有多选语义 → 切成单张 */
          const inList = items.some((v) => v.id === hitId);
          if (!inList || !selectedIds.has(hitId)) {
            setSelected(a);
            setSelectedIds(new Set([a.id]));
          }
          setCtx(null);
          setDetailPop({ x, y });
        }
        return;
      }
      if (tile) {
        const hitId = Number(tile.dataset.assetId);
        const a = resolveTileAsset(hitId);
        if (!a) return;
        /* 不在主列表里（分类视图的活瓦片）= 单张动作：`selectedIds` 可能还是上一个视图
           留下的旧集合，不能拿它当批量（AM081-529）。 */
        const inList = items.some((v) => v.id === hitId);
        // 右键没选中项上的一格 → 先把选择切到这一格；已经在选中的集合里 → 保留集合
        const inSel = inList && selectedIds.has(hitId);
        if (!inSel) {
          setSelected(a);
          setSelectedIds(new Set([a.id]));
        }
        const paths = inSel ? selPaths : [a.path];
        const n = paths.length;
        // 本次菜单作用的对象（多选就是整个选中集合），只读信息段也按这个集合汇总
        const idsAll = inSel ? [...selectedIds] : [a.id];
        /* 当前筛选所在的分类（分组 / 快照 / 标签）：有才给「从「name」移除」（AM081-529）。
           0.8 三种分类都是 shelf，标签也拼同一个移除入口。 */
        const activeShelf: { id: number; name: string } | null =
          collFilter != null && colls.some((c) => c.id === collFilter)
            ? {
                id: collFilter,
                name: colls.find((c) => c.id === collFilter)?.name ?? t("app.common.group"),
              }
            : snapFilter != null && snaps.some((s) => s.id === snapFilter)
              ? {
                  id: snapFilter,
                  name: snaps.find((s) => s.id === snapFilter)?.name ?? t("app.common.snapshot"),
                }
              : tagFilter != null &&
                  /* 内置自动标签不是 shelf（没有"从这块板上移除"可做）；规则 shelf 的成员
                     也不是靠 shelf_items 数的，同样排除（沿用 AM081-533 的口径）。 */
                  !isAutoTag(tagFilter) &&
                  !ruleNamesRef.current.has(tagFilter) &&
                  (tagIdRef.current.get(tagFilter) ?? tagShelfIdState) != null
                ? {
                    id: (tagIdRef.current.get(tagFilter) ?? tagShelfIdState) as number,
                    name: tagFilter,
                  }
                : null;
        show([
          {
            label:
              n > 1
                ? t("app.menu.open_default_n", { count: n })
                : t("app.menu.open_default"),
            icon: "image",
            action: () => void onOpenDefault(a),
          },
          {
            label: t("app.menu.peek"),
            icon: "expand",
            shortcut: "B",
            action: () => openPeek(a),
          },
          {
            label: t("app.menu.lightbox"),
            icon: "play",
            shortcut: t("app.menu.shortcut_space"),
            /* 灯箱翻的是主列表 `items`（分类视图下它是空的）——没在主列表里就禁用，别点了没反应 */
            disabled: !inList,
            action: () => {
              const i = items.findIndex((v) => v.id === a.id);
              setLightbox(i >= 0 ? i : 0);
            },
          },
          { kind: "separator" },
          {
            label:
              n > 1 ? t("app.menu.add_to_coll_n", { count: n }) : t("app.menu.add_to_coll"),
            icon: "folder-open",
            /* 悬停直接展开分组列表（2026-11-25 owner：不要"先点一下才弹二级菜单"） */
            sub: colls.length
              ? colls.map((c) => ({
                  label: c.name,
                  icon: "folder-open",
                  action: () => void addToColl(c.id, inSel ? [...selectedIds] : [a.id]),
                }))
              : [
                  { kind: "heading" as const, label: t("app.empty.no_collections") },
                  {
                    label: t("app.empty.no_collections_hint"),
                    icon: "plus",
                    action: () => {},
                  },
                ],
            /* 有子菜单时点击只负责展开，动作都在子项里 */
            action: () => {},
          },
          /* 正在按某个分类（分组 / 快照 / 标签）筛选时，才给「从「name」移除」——
             否则用户不知道往哪个分类移除。多选时作用于整个选中集合（AM081-529）。 */
          ...(activeShelf
            ? [
                {
                  label:
                    n > 1
                      ? t("app.menu.remove_from_coll_n", { name: activeShelf.name, count: n })
                      : t("app.menu.remove_from_coll", { name: activeShelf.name }),
                  icon: "close",
                  action: () => {
                    const ids2 = inSel ? [...selectedIds] : [a.id];
                    void removeFromShelf(activeShelf.id, ids2, activeShelf.name);
                  },
                } as CtxItem,
              ]
            : []),
          {
            /* 快照（0.1.18）：只记清单、不搬文件，所以放在「加入分组」旁边。
               2026-11-25 owner：悬停展开快照列表，末尾给一条「新建快照」走原来的弹层。 */
            label:
              n > 1 ? t("app.menu.add_to_snap_n", { count: n }) : t("app.menu.add_to_snap"),
            icon: "camera",
            sub: [
              ...snaps.map((s) => ({
                label: s.name,
                icon: "camera",
                action: () => void addIdsToSnapshot(s.id, inSel ? [...selectedIds] : [a.id]),
              })),
              ...(snaps.length ? [{ kind: "separator" as const }] : []),
              {
                label: t("app.cmd.snap_new"),
                icon: "plus",
                action: () => setSnapPrompt({ mode: "ids", ids: inSel ? [...selectedIds] : [a.id] }),
              },
            ],
            action: () => {},
          },
          /* 插件（AM-0039）：只在有「开关开着 + 进程活着 + 声明了 on:"asset" 菜单」的插件时
             才出现这一项（`pluginMenus` 的过滤见上方 effect）。payload 见 docs/plugins.md §6.2：
             `asset` 是右键点中的那一张，`selectedIds` 是当前多选（单张时也是 `[a.id]`）。 */
          ...(pluginMenus.length
            ? [
                {
                  label: t("ctx.plugins"),
                  icon: "puzzle",
                  /* 有子菜单时点击只负责展开，动作都在子项里（同「加入分组」） */
                  action: () => {},
                  sub: pluginMenus.map((pm) => ({
                    label: pm.title,
                    icon: "puzzle",
                    action: () =>
                      void source
                        .pluginInvoke(pm.id, "context-menu", {
                          menu: pm.title,
                          source: n > 1 ? "asset-multi" : "asset",
                          asset: {
                            id: a.id,
                            name: a.name,
                            path: a.path,
                            ext: a.ext,
                            kind: a.kind,
                            width: a.width ?? 0,
                            height: a.height ?? 0,
                            size: a.size,
                            rating: a.rating,
                            note: a.note,
                            sourceUrl: a.sourceUrl,
                          },
                          selectedIds: idsAll,
                        })
                        .catch((err) => toast(String(err), true)),
                  })),
                } as CtxItem,
              ]
            : []),
          {
            label: t("app.menu.reveal"),
            icon: "reveal",
            action: () => void onReveal(a),
          },
          /* 只读信息段：靠下、夹在分隔线之间，避开上面的常用动作。
             两行各自异步取数，菜单先出来，数据到了再填（失败显示「无」）。 */
          { kind: "separator" },
          {
            kind: "info",
            label: t("app.menu.belongs_tags"),
            empty: t("app.menu.belongs_none"),
            load: () => loadTagsBelongs(idsAll),
          },
          {
            kind: "info",
            label: t("app.menu.belongs_colls"),
            empty: t("app.menu.belongs_none"),
            load: () => loadCollsBelongs(idsAll),
          },
          { kind: "separator" },
          /* T38：单张才有"另存为 / 调整尺寸"（多选时"存到哪"没有意义） */
          {
            label: t("app.menu.save_as"),
            icon: "import",
            disabled: n > 1 || busy,
            action: () => void onSaveAs(a),
          },
          {
            label: t("app.menu.resize_save_as"),
            icon: "expand",
            disabled: n > 1 || busy || !a.width || !a.height,
            action: () => void onResize(a),
          },
          {
            label:
              n > 1 ? t("app.menu.copy_files_n", { count: n }) : t("app.menu.copy_file"),
            icon: "copy",
            disabled: busy,
            action: () => void onCopyFile(paths),
          },
          {
            label: t("app.menu.copy_path"),
            icon: "copy",
            action: () => {
              void navigator.clipboard
                .writeText(paths.join("\r\n"))
                .then(() =>
                  toast(
                    n > 1
                      ? t("app.toast.copied_paths", { count: n })
                      : t("app.toast.copied_path")
                  )
                )
                .catch(() => toast(t("app.toast.copy_failed_select"), true));
            },
          },
          /* 「复制更多」里的那几样（照果核看图）：文件名 / 分辨率。
             单张时才有分辨率可言，多选就只给文件名 */
          {
            label: n > 1 ? t("app.menu.copy_names_n", { count: n }) : t("app.menu.copy_name"),
            icon: "copy",
            action: () => {
              void navigator.clipboard
                .writeText(paths.map((pp) => pp.split(/[\\/]/).pop() ?? pp).join("\r\n"))
                .then(() =>
                  toast(
                    n > 1
                      ? t("app.toast.copied_names", { count: n })
                      : t("app.toast.copied_name")
                  )
                )
                .catch(() => toast(t("app.toast.copy_failed"), true));
            },
          },
          {
            label: t("app.menu.copy_resolution"),
            icon: "copy",
            disabled: n > 1 || !a.width || !a.height,
            action: () => {
              void navigator.clipboard
                .writeText(`${a.width}×${a.height}`)
                .then(() =>
                  toast(
                    t("app.toast.copied_resolution", { width: a.width ?? 0, height: a.height ?? 0 })
                  )
                )
                .catch(() => toast(t("app.toast.copy_failed"), true));
            },
          },
          { kind: "separator" },
          /* 详情现在是右键浮层：重命名的就地输入框在详情顶栏，得先把浮层叫出来再进编辑态
             （0.4.24，否则点了菜单只会看到"什么都没有发生"）。 */
          {
            label: t("app.common.rename"),
            icon: "more",
            disabled: n > 1,
            action: () => {
              setDetailPop({ x, y });
              void onRename(a);
            },
          },
          {
            label:
              n > 1
                ? t("app.menu.move_here_n", { count: n })
                : t("app.menu.move_here"),
            icon: "folder",
            disabled: !dir || busy,
            action: () => dir && void doMove(paths, dir.path),
          },
          {
            label:
              n > 1 ? t("app.menu.trash_n", { count: n }) : t("app.common.move_to_trash"),
            icon: "trash",
            danger: true,
            action: () =>
              void doDelete(
                paths,
                n > 1 ? t("app.common.this_n_items", { count: n }) : t("app.common.quoted_name", { name: a.name })
              ),
          },
        ]);
        return;
      }

      /* 标签面板与弹层有自己的右键菜单，别再弹「重新扫描 / 全选 / 瀑布流」那一套 ——
         那是"库级"操作，落在一条标签上完全不对题（实测：右键标签会同时弹编辑卡和这个菜单）。 */
      if (hitEl.closest(".tag-dock") || hitEl.closest(".dlg-scrim") || hitEl.closest(".dlg")) return;

      const dirRow = hitEl.closest<HTMLElement>("[data-dir-path]");
      if (dirRow) {
        const p = dirRow.dataset.dirPath ?? "";
        const name = dirRow.dataset.dirName ?? "";
        show([
          {
            label: t("app.menu.reveal_open"),
            icon: "reveal",
            action: () => void source.reveal(p).catch((err) => toast(String(err), true)),
          },
          {
            label: t("app.menu.rescan_dir"),
            icon: "scan",
            action: () => void startScan(p, t("app.toast.rescanning", { name })),
          },
          /* 导入到**这个节点**（不是"当前目录"）：右键哪一行就导进哪一行，
             用户点的是"这里"，就别把它导到别处去（0.4.2） */
          {
            label: t("app.menu.import_here"),
            icon: "plus",
            action: () => void importInto(p),
          },
          {
            label:
              selPaths.length > 1
                ? t("app.menu.move_selected_here_n", { count: selPaths.length })
                : t("app.menu.move_selected_here"),
            icon: "folder",
            disabled: !selected || busy,
            action: () => selected && void doMove(selPaths.length ? selPaths : [selected.path], p),
          },
          { kind: "separator" },
          {
            label: t("app.menu.new_subfolder"),
            icon: "plus",
            action: () => void onNewSubfolder(p),
          },
          /* AM-0025：只有子文件夹才有「删除文件夹」（整夹进系统回收站 + 摘索引）。
             库根不在这里 —— 用户库根是下面的「从素材库移除」，内置库根是禁用说明项。 */
          ...(dirRow.dataset.dirRoot === "1"
            ? []
            : [
                { kind: "separator" as const },
                {
                  label: t("app.menu.delete_folder"),
                  icon: "trash",
                  danger: true,
                  action: () => void doDeleteDir(p, name),
                },
              ]),
          /* 只有库根才有「移除」：子目录用「移到回收站」处理，不该有库级动作。
             内置库（软件自己的截图目录）不给移除 —— 截图/贴图/灵感板粘贴都往那儿存，
             删了索引用户就"截了图找不着"。给一条禁用项写明原因，比菜单里干脆没有更好懂。 */
          ...(dirRow.dataset.dirRoot === "1"
            ? dirRow.dataset.dirBuiltin === "1"
              ? [
                  { kind: "separator" as const },
                  {
                    label: t("app.menu.builtin_lib"),
                    icon: "database",
                    disabled: true,
                    action: () => {},
                  },
                ]
              : [
                  { kind: "separator" as const },
                  {
                    label: t("app.menu.remove_lib"),
                    icon: "database",
                    danger: true,
                    action: () => void onRemoveLib(p),
                  },
                ]
            : []),
        ]);
        return;
      }

      show([
        { label: t("app.menu.rescan_lib"), icon: "scan", action: () => void onRescan() },
        { label: t("app.menu.add_folder"), icon: "plus", action: () => void onAddFolder() },
        /* p15（owner 18:47）：主界面右键也能新建分组 / 快照 —— 点了就让侧栏滑出、
           对应面板展开并长出就地输入行（不是只弹 toast）。 */
        { label: t("dock.coll.new"), icon: "folder-open", action: () => startCollCreate() },
        { label: t("app.cmd.snap_new"), icon: "camera", action: () => startSnapCreate() },
        { kind: "separator" },
        { label: t("app.menu.select_all"), icon: "image", shortcut: "Ctrl+A", action: () => pickMany(items.map((v) => v.id), false) },
        { label: t("app.menu.undo"), icon: "undo", shortcut: "Ctrl+Z", action: () => void onUndo() },
        /* AM-0023（AC-20）：重做与撤销并排，等价 Ctrl+Shift+Z；空栈时后端回 applied:false
           且 message 为空 → `runUndo` 静默（不弹红字） */
        { label: t("app.menu.redo"), icon: "redo", shortcut: "Ctrl+Shift+Z", action: () => onRedo() },
        { kind: "separator" },
        /* 截图 / 剪贴板看图是系统级功能（默认 F1 / F3），这里再给一份鼠标入口：
           快捷键被别的软件占住时（本机 Snipaste 就占着 F1/F3），用户总得有地方点。 */
        {
          label: t("app.menu.snip"),
          icon: "image",
          shortcut: "F1",
          action: () => void source.snipStart().catch((e) => toast(String(e), true)),
        },
        {
          label: t("app.menu.clip_peek"),
          icon: "copy",
          shortcut: "F3",
          action: () => void source.clipPeek().catch((e) => toast(String(e), true)),
        },
        { kind: "separator" },
        { label: t("topbar.view_grid"), icon: "grid", disabled: view === "grid", action: () => setView("grid") },
        {
          label: t("topbar.view_waterfall"),
          icon: "waterfall",
          disabled: view === "waterfall",
          action: () => setView("waterfall"),
        },
        { kind: "separator" },
        { label: t("app.menu.settings"), icon: "settings", shortcut: "Ctrl+,", action: () => setSettingsOpen(true) },
        { label: t("app.menu.shortcuts_list"), icon: "keyboard", action: () => setShortcutsOpen(true) },
        { label: t("app.menu.dupes"), icon: "copy", action: () => setTools({ tab: "dupes" }) },
        { label: t("app.menu.refs"), icon: "funnel", action: () => setTools({ tab: "refs" }) },
        { label: t("app.menu.batch_rename"), icon: "tag", action: () => setTools({ tab: "rename" }) },
      ]);
    };
    document.addEventListener("contextmenu", onCtx, true);
    return () => document.removeEventListener("contextmenu", onCtx, true);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [
    items,
    view,
    settingsOpen,
    dir,
    selected,
    busy,
    selectedIds,
    selPaths,
    openPeek,
    resolveTileAsset,
    /* 「从分类移除」那一项要用到这四个（分类筛选态 + 三份清单 + 移除动作），
       漏了会点出旧闭包：筛选已经切了，移除却仍作用在上一个分类上 */
    collFilter,
    colls,
    snapFilter,
    snaps,
    tagFilter,
    tagShelfIdState,
    removeFromShelf,
    /* 「导入文件到此处」用到的动作（0.4.2） */
    importInto,
    /* p15：主界面右键「新建分组 / 新建快照」（useEvent 稳定引用） */
    startCollCreate,
    startSnapCreate,
    /* AM-0039：素材右键「插件 ›」的菜单项（插件启停 / 崩溃后变了要重建菜单） */
    pluginMenus,
  ]);

  // 键盘：空格预览、方向键切换、Esc、Ctrl+Z、Ctrl+,
  useEffect(() => {
    const h = (e: KeyboardEvent) => {
      // 设置面板 / 右键菜单开着时，全局快捷键让位给浮层
      if (settingsOpen || shortcutsOpen || tools || ctx) return;
      /* 输入法组合态的按键是「在选词」，不是快捷键（229 是老 WebView2 的同义信号） */
      if (e.isComposing || e.keyCode === 229) return;
      // 命令面板：连输入框里也响应（它就是"全局"入口，别让焦点位置决定能不能用）
      /* 0.7.0：**Ctrl+K 让给全局搜索面板**（Rust 注册的系统级热键，搜分组 / 快照）。
         这扇窗里的"动作面板"改绑 **Ctrl+Shift+K** —— 两个面板职责不同：
           · Ctrl+K        = 我的东西在哪（分组 / 快照 → 开灵感板），主窗不开也能用；
           · Ctrl+Shift+K  = 软件能做什么（设置 / 缓存 / 排序 / 视图…），只在主窗里。
         保留 Ctrl+K 这一支是**兜底**：系统级热键注册失败（被别的软件占了）时，
         至少主窗聚焦时还能打开动作面板，不至于整条路都断。 */
      if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "k") {
        e.preventDefault();
        setCmdkOpen(true);
        return;
      }
      /* Ctrl/⌘ + F = 聚焦顶栏搜索框（方案 §4.6）。
         必须排在「焦点在输入框就 return」之前 —— 否则焦点已经在别的输入框里时按 Ctrl+F
         就没反应；也必须 preventDefault，不然 WebView2 会弹自己的原生查找条。
         用类名而不是 ref：搜索框挂在 memo 过的 TopBar 里，把 ref 一路传下来会让
         TopBar 的 props 多一个永远在变的字段。
         浮层（命令面板 / 大图 / 两个输入弹层）开着时不抢焦点：它们本身就是模态的，
         把光标搬到背后的搜索框只会让人以为"刚才那个框失效了"。 */
      if (
        (e.ctrlKey || e.metaKey) &&
        e.key.toLowerCase() === "f" &&
        !cmdkOpen &&
        lightbox === null &&
        !tagPrompt &&
        !snapPrompt
      ) {
        const el = document.querySelector<HTMLInputElement>(".topbar-field");
        if (el && !el.disabled) {
          e.preventDefault();
          el.focus();
          el.select();
        }
        return;
      }
      const el = e.target as HTMLElement | null;
      const elTag = el?.tagName || "";
      if (el && (elTag === "INPUT" || elTag === "TEXTAREA" || el.isContentEditable)) {
        /* AM-0038：文本输入框 → 键盘整块让路（原生编辑 / 原生复制）。
           非文本控件（顶栏缩略图尺寸的 `<input type="range">`、各处 checkbox）：
           只有**不带 Ctrl/⌘ 的键**归它自己（空格 / 方向键 / 回车），Ctrl 组合照走全局。
           以前这里是「只要 tagName 是 INPUT 就 return」，点过滑杆之后整个 Ctrl+C 就哑了 ——
           而且 `e.target` 一直是那个 range，所以**永远**不会再走到下面那条分支。 */
        if (isTextEntry(el)) {
          if (e.key === "Escape") el.blur();
          return;
        }
        if (!(e.ctrlKey || e.metaKey)) return;
      }
      /* AM081-520：侧栏底栏那颗 `?` 键帽以前是**假**的（广告了键位但没有监听）。
         接在这里：已在输入框判定之后，所以输入框里打 `?` 不触发；也不带 ctrl/meta/alt，
         别把 Shift+/ 之外的组合抢走。 */
      if (e.key === "?" && !e.ctrlKey && !e.metaKey && !e.altKey) {
        e.preventDefault();
        setShortcutsOpen(true);
        return;
      }
      /* 回收站：Ctrl+A 全选条目、Esc 清空勾选并退出页面。
         必须排在素材列表的 Ctrl+A 前面 —— 否则回收站里按 Ctrl+A 会去全选素材。 */
      if (page === "trash") {
        if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "a") {
          e.preventDefault();
          setTrashSelIds(new Set(trashShown.map((x) => x.id)));
          return;
        }
        if (e.key === "Escape") {
          setTrashSelIds(new Set());
          setTrashSel(null);
          setPage("assets");
          return;
        }
      }
      if ((e.ctrlKey || e.metaKey) && e.key === ",") {
        e.preventDefault();
        setSettingsOpen(true);
        return;
      }
      if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "a") {
        e.preventDefault();
        pickMany(items.map((v) => v.id), false);
        return;
      }
      /* Delete / Backspace = 删除选中的素材（进回收站）。
         owner 2026-12-25 报「Delete 删不了素材」：主窗以前根本没绑这两个键（只有灵感板/截图
         标注面板里才有），右键菜单和命令面板里删除是通的。现在和右键「移到回收站」同一条路：
         `doDelete` → 确认框（写明文件数/大小、说清进回收站）→ `source.remove`（Windows 回收站 +
         摘索引）→ toast → 刷新。边界：
           · 只认素材页（`page === "assets"`）：回收站页里 Delete 不该删库里的素材；
           · 文本输入框 / 文本框里不触发（上面的 isTextEntry 早退，原生删除照旧）；
           · 长按不连发（`e.repeat`）：一次确认框只对应一次删除；
           · 没选中就什么都不做（不 preventDefault，让键照常冒泡）。 */
      if (
        (e.key === "Delete" || e.key === "Backspace") &&
        page === "assets" &&
        !e.ctrlKey &&
        !e.metaKey &&
        !e.altKey
      ) {
        const paths = selPaths.length ? selPaths : selected ? [selected.path] : [];
        if (paths.length) {
          e.preventDefault();
          if (e.repeat) return;
          void doDelete(paths, t("app.common.n_assets", { count: paths.length }));
          return;
        }
      }
      if (e.key === " " && (lightbox !== null || selected)) {
        /* 空格 = 大图开关（owner 2026-11-22）：已经开着就关，不再「重新打开 / 翻页」。
           长按的自动重复会变成疯狂开合，直接丢掉 repeat。 */
        if (e.repeat) return;
        e.preventDefault();
        if (lightbox !== null) {
          setLightbox(null);
        } else if (selected) {
          const i = items.findIndex((x) => x.id === selected.id);
          setLightbox(i >= 0 ? i : 0);
        }
      } else if (e.key === "Escape") {
        /* 0.4.24：Esc 先关右键浮层（它是"临时看一眼"的东西），再关大图，最后才取消多选。
           抽屉形态不归 Esc 管 —— 鼠标离开右边缘自己会收。 */
        if (detailPop) setDetailPop(null);
        else if (lightbox !== null) setLightbox(null);
        else if (selectedIds.size > 1) clearSel();
      } else if (e.key === "ArrowRight" || e.key === "ArrowLeft") {
        if (lightbox !== null) {
          e.preventDefault();
          /* 换图走灯箱里的**逐帧闸门**（T37）：按住不放时，慢图也会先出一帧再切，
             而不是被一长串按键整批跳过（那是"按了半天不知道最后停在哪张"）。 */
          lightNav.current?.(e.key === "ArrowRight" ? 1 : -1);
        } else if (selected) {
          // 没开大图时方向键在图之间移动选中，详情面板跟着换
          const i = items.findIndex((x) => x.id === selected.id);
          const next = e.key === "ArrowRight" ? i + 1 : i - 1;
          if (next >= 0 && next < items.length) {
            e.preventDefault();
            const a = items[next];
            setSelected(a);
            setSelectedIds(new Set([a.id]));
            lastPick.current = a.id;
          }
        }
      } else if (e.key.toLowerCase() === "b" && !e.ctrlKey && !e.metaKey && !e.altKey) {
        // B = 贴图（Borderless）。对着参考图改稿/截图时最顺手的入口
        if (selected) {
          e.preventDefault();
          openPeek(selected);
        }
      } else if (e.key.toLowerCase() === "t" && !e.ctrlKey && !e.metaKey && !e.altKey) {
        // T = 给当前选中（多选就整批）打标签，和 FontManager 同一个键
        const ids = selectedIds.size ? [...selectedIds] : selected ? [selected.id] : [];
        if (ids.length) {
          e.preventDefault();
          setTagPrompt({ ids });
        }
      } else if (e.key.toLowerCase() === "l" && !e.ctrlKey && !e.metaKey && !e.altKey) {
        /* L = 给**当前选中的分组 / 快照**开灵感板（owner 2026-12-11）。
           为什么绑 L：板子在英文界面里就是「Layers / Lightbox」那个 L，而且板窗里
           L 是"开合图层面板"，语义同源（都是"图层"）。
           没选集合时说一句人话，不静默 —— 用户按了没反应只会以为键坏了。 */
        if (snapFilter !== null) {
          e.preventDefault();
          void source.shelfOpen(snapFilter).catch((err: unknown) => toast(String(err), true));
        } else if (collFilter !== null) {
          e.preventDefault();
          void source.shelfOpen(collFilter).catch((err: unknown) => toast(String(err), true));
        } else if (tagFilter) {
          e.preventDefault();
          /* AM-0015：**内置自动标签不是 shelf**，`boardOpen` 会按名字开一张空标签板
             （而且会把它当成"标签分类"落进 shelves）。这里如实说一句，不静默。 */
          if (isAutoTag(tagFilter)) {
            toast(t("app.toast.board_need_sel"), true);
          } else {
            void source.boardOpen(tagFilter).catch((err) => toast(String(err), true));
          }
        } else {
          e.preventDefault();
          toast(t("app.toast.board_need_sel"), true);
        }
      } else if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "c") {
        /* Ctrl+C = 复制**原文件**（CF_HDROP）。粘到 PS/资源管理器得到的是文件，不是位图 ——
           和右键「复制原文件」完全同一条路，别让两处行为不一样。

           0.4.25 加三道闸。owner 连着三轮报「根本没按复制，它自己复制了」，
           真机排查（`qa-tmp/copy_probe2.py` 逐手势读 toast 角标 + 录屏事件流）：
             · **没有任何双击路径** —— 双击瓦片/库行/目录行，toast 一次都不涨；
             · 唯一来源是这里。而本机**有程序会向前台窗口持续注入 Ctrl+C**
               （80 秒内注入 26 次，多次间隔 0.5s、指针坐标一模一样 —— 不是人按的）。
           `isTrusted` 对系统级注入同样是 true，前端分辨不了，所以判据放在 Rust
           （`am_key_recent` → `keywatch::real_key_matches`，截图覆盖层早就靠它挡过同一件事）。
           三道闸依次是：
             ① `e.repeat`：长按自动重复不复制 —— 按住 1 秒连弹 10 次 toast 就是这么来的；
             ② 手上有文字选区 / 焦点在**文本**输入框：**不劫持**，让浏览器原生复制
                （AM-0038：判据是 `isTextEntry`，别把 `<input type="range">` 那种滑杆
                 也算成文本框 —— 那样点过滑杆之后 Ctrl+C 就被这条闸永久按死）；
             ③ 最近 1.2s 内真人按的确实是 C（注入的键不进 keywatch 的记录）。
           任何一道没过都**不弹提示、不写剪贴板、不 preventDefault 后的副作用**；
           AM-0038 起，「被前置闸挡下」会在 runtime.log 留一行 `ctrl+c skipped：…`
           （只留痕，不改变放行口径 —— 否则下次再报「用不了」，日志里与「没按」一样）。 */
        if (e.repeat) return;
        /* AM-0038：下面两处 return 以前是**纯静默**的 —— 事后连「按过 Ctrl+C」都查不出来。
           现在各留一行痕（只写 runtime.log，不影响放行），下次再出「用不了」能一眼定位。 */
        if (textCopyContext()) {
          const ae = document.activeElement as HTMLElement | null;
          void source
            .copyTrace(
              `text-context tag=${ae?.tagName || "-"} type=${(ae as HTMLInputElement | null)?.type || "-"} sel=${window.getSelection()?.toString().trim().length ?? 0}`
            )
            .catch(() => {});
          return;
        }
        const ids = selectedIds.size ? [...selectedIds] : selected ? [selected.id] : [];
        if (!ids.length) {
          void source.copyTrace("no-selection").catch(() => {});
          return;
        }
        const paths = ids
          .map((id) => items.find((x) => x.id === id)?.path)
          .filter((p): p is string => !!p);
        if (!paths.length) {
          void source.copyTrace(`no-path ids=${ids.length}`).catch(() => {});
          return;
        }
        e.preventDefault();
        void (async () => {
          try {
            if (!(await source.keyRecent(0x43, 1200))) return;
          } catch {
            /* 后端没有这条命令（旧版）：判不了就放行，和 keywatch 的 fail-open 同口径 */
          }
          const now = performance.now();
          /* 同一批素材 400ms 内只复制一次：注入/重复事件连发时，剪贴板只被写一次，
             toast 也只弹一条，不会攒出 `×11` 那种角标。 */
          if (now - lastCopyAt.current < 400) return;
          lastCopyAt.current = now;
          void onCopyFile(paths);
        })();
      } else if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "z") {
        e.preventDefault();
        /* AM-0023：Ctrl+Z = 撤销，Ctrl+Shift+Z = 重做（以前不看 shiftKey，两条都走撤销）；
           长按只走 1 步（`e.repeat` 直接吞掉，AC-18）。输入框内让路在上面的
           `closest("textarea, input")` 早退里（原生文本撤销保留）。 */
        if (e.repeat) return;
        if (e.shiftKey) onRedo();
        else onUndo();
      } else {
        /* AM-0055：插件热键 —— 只在内置按键都没命中时兜底匹配（不抢内置键、输入框已早退）；
           必须带 Ctrl/Alt/Meta（matchHotkey 内闸门），命中后 invoke("hotkey") 交给插件。 */
        const hk = matchHotkey(getPluginBindings().hotkeys, e);
        if (hk) {
          e.preventDefault();
          if (e.repeat) return;
          const ids = selectedIds.size ? [...selectedIds] : selected ? [selected.id] : [];
          void source
            .pluginInvoke(hk.pluginId, "hotkey", {
              action: hk.action,
              source: "hotkey",
              asset: selected ? pluginAssetPayload(selected) : null,
              selectedIds: ids,
            })
            .catch((err) => toast(t("app.toast.plugin_hotkey_err", { msg: String(err) }), true));
        }
      }
    };
    window.addEventListener("keydown", h);
    return () => window.removeEventListener("keydown", h);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [selected, items, lightbox, settingsOpen, shortcutsOpen, tools, ctx, selectedIds, openPeek, detailPop, page, trashShown, cmdkOpen, tagPrompt, snapPrompt, snapFilter, collFilter, tagFilter, toast, t, doDelete, selPaths]);

  /* Ctrl + 滚轮 = 缩略图大小（owner 2026-11-21）。
     顶栏那根滑杆（120 / 176 / 260）的另一种按法：手停在网格上就能调，不用去够滑杆。
     · 只认指针在 `.workspace`（网格区）上：侧栏、详情面板、灵感板不抢这条手势；
     · **必须 preventDefault**，否则 WebView2 把 Ctrl+滚轮当页面缩放，整个界面跟着变大变小；
     · React 的 onWheel 是 passive 的（preventDefault 无效），只能原生监听 + passive:false。 */
  useEffect(() => {
    const onWheel = (e: WheelEvent) => {
      if (!(e.ctrlKey || e.metaKey) || e.deltaY === 0) return;
      const t = e.target instanceof HTMLElement ? e.target : null;
      if (!t?.closest(".workspace")) return;
      e.preventDefault();
      setSizeIndex((i) => Math.min(2, Math.max(0, i + (e.deltaY > 0 ? -1 : 1))));
    };
    window.addEventListener("wheel", onWheel, { passive: false });
    return () => window.removeEventListener("wheel", onWheel);
  }, []);

  /* 打开标签编辑卡时把它的自动规则一起取回来（T34 / AM081-532：只有 kind=rule 才有规则） */
  useEffect(() => {
    if (!tagEdit || tagEdit.kind !== "rule") {
      setTagRuleState(null);
      return;
    }
    let dead = false;
    const id = tagIdRef.current.get(tagEdit.name);
    if (id == null) {
      setTagRuleState(null);
      return;
    }
    void source
      .shelfGetRule(id)
      .then((r) => !dead && setTagRuleState(r))
      .catch(() => {});
    return () => {
      dead = true;
    };
  }, [tagEdit, source]);

  /* ---------------- 命令面板的清单（T27）----------------
     每条都指向下面已有的 handler，**不新造功能** —— 面板只是把散落在顶栏/右键/设置里的
     动作汇总成一张可搜索的清单。只列"现在真能做"的：没选中素材就不出现"删除选中项"。 */
  const cmds = useMemo<Command[]>(() => {
    const sel = selectedIds.size ? [...selectedIds] : selected ? [selected.id] : [];
    const out: Command[] = [
      {
        id: "settings",
        label: t("app.cmd.settings"),
        hint: "Ctrl+,",
        icon: "settings",
        keywords: t("app.cmd.kw_settings"),
        run: () => setSettingsOpen(true),
      },
      {
        id: "add-lib",
        label: t("app.cmd.add_lib"),
        icon: "plus",
        keywords: t("app.cmd.kw_add_lib"),
        run: () => void onAddFolder(),
      },
      {
        id: "snap-new",
        label: t("app.cmd.snap_new"),
        icon: "expand",
        keywords: t("app.cmd.kw_snap_new"),
        run: () => startSnapCreate(),
      },
      {
        id: "snap-import",
        label: t("app.cmd.snap_import"),
        icon: "file",
        keywords: t("app.cmd.kw_snap_import"),
        run: () => void importSnapshot(),
      },
    ];

    if (dir) {
      out.push(
        {
          id: "reveal-dir",
          label: t("app.cmd.reveal_dir"),
          icon: "reveal",
          keywords: t("app.cmd.kw_reveal_dir"),
          run: () => void source.reveal(dir.path).catch((e) => toast(String(e), true)),
        },
        {
          id: "new-sub",
          label: t("app.cmd.new_sub"),
          icon: "folder",
          keywords: t("app.cmd.kw_new_sub"),
          run: () => void onNewSubfolder(dir.path),
        }
      );
    }

    out.push(
      {
        id: "view-grid",
        label: t("app.cmd.view_grid"),
        icon: "grid",
        keywords: t("app.cmd.kw_view_grid"),
        run: () => setView("grid"),
      },
      {
        id: "view-waterfall",
        label: t("app.cmd.view_waterfall"),
        icon: "waterfall",
        keywords: t("app.cmd.kw_view_waterfall"),
        run: () => setView("waterfall"),
      },
      {
        id: "size-s",
        label: t("app.cmd.size_s"),
        icon: "image",
        keywords: t("app.cmd.kw_size_s"),
        run: () => setSizeIndex(0),
      },
      {
        id: "size-m",
        label: t("app.cmd.size_m"),
        icon: "image",
        keywords: t("app.cmd.kw_size_m"),
        run: () => setSizeIndex(1),
      },
      {
        id: "size-l",
        label: t("app.cmd.size_l"),
        icon: "image",
        keywords: t("app.cmd.kw_size_l"),
        run: () => setSizeIndex(2),
      },
      {
        id: "sort-mtime",
        label: t("app.cmd.sort_mtime"),
        icon: "sort",
        keywords: t("app.cmd.kw_sort_mtime"),
        run: () => (shelfQueryActive ? setShelfSort("mtime_desc") : setSort("mtime_desc")),
      },
      {
        id: "sort-name",
        label: t("app.cmd.sort_name"),
        icon: "sort",
        keywords: t("app.cmd.kw_sort_name"),
        run: () => (shelfQueryActive ? setShelfSort("name_asc") : setSort("name_asc")),
      },
      {
        id: "sort-size",
        label: t("app.cmd.sort_size"),
        icon: "sort",
        keywords: t("app.cmd.kw_sort_size"),
        run: () => (shelfQueryActive ? setShelfSort("size_desc") : setSort("size_desc")),
      },
      {
        id: "sort-rating",
        label: t("app.cmd.sort_rating"),
        icon: "star",
        keywords: t("app.cmd.kw_sort_rating"),
        run: () => (shelfQueryActive ? setShelfSort("rating_desc") : setSort("rating_desc")),
      },
      {
        id: "kind-all",
        label: t("app.cmd.kind_all"),
        icon: "funnel",
        keywords: t("app.cmd.kw_kind_all"),
        run: () => setKindKey("all"),
      },
      {
        id: "kind-image",
        label: t("app.cmd.kind_image"),
        icon: "funnel",
        keywords: t("app.cmd.kw_kind_image"),
        run: () => setKindKey("image"),
      }
    );

    if (sel.length) {
      out.push(
        {
          id: "rate-1",
          label: t("app.cmd.rate_1", { count: sel.length }),
          icon: "star",
          keywords: t("app.cmd.kw_rate"),
          run: () => void onSetRating(sel, 1),
        },
        {
          id: "rate-5",
          label: t("app.cmd.rate_5", { count: sel.length }),
          icon: "star",
          keywords: t("app.cmd.kw_rate_fav"),
          run: () => void onSetRating(sel, 5),
        },
        {
          id: "rate-0",
          label: t("app.cmd.rate_clear", { count: sel.length }),
          icon: "star",
          keywords: t("app.cmd.kw_rate_clear"),
          run: () => void onSetRating(sel, 0),
        },
        {
          id: "tag",
          label: t("app.cmd.tag", { count: sel.length }),
          hint: "T",
          icon: "tag",
          keywords: t("app.cmd.kw_tag"),
          run: () => setTagPrompt({ ids: sel }),
        },
        {
          id: "delete",
          label: t("app.cmd.delete", { count: sel.length }),
          icon: "trash",
          keywords: t("app.cmd.kw_delete"),
          run: () => void doDelete(selPaths, t("app.common.n_assets", { count: sel.length })),
        }
      );
    }

    if (selected) {
      out.push({
        id: "peek",
        label: t("app.cmd.peek"),
        hint: "B",
        icon: "expand",
        keywords: t("app.cmd.kw_peek"),
        run: () => openPeek(selected),
      });
      out.push({
        id: "preview",
        label: t("app.cmd.preview"),
        hint: "Space",
        icon: "play",
        keywords: t("app.cmd.kw_preview"),
        run: () => {
          const i = items.findIndex((x) => x.id === selected.id);
          setLightbox(i >= 0 ? i : 0);
        },
      });
    }

    out.push(
      {
        id: "undo",
        label: t("app.cmd.undo"),
        hint: "Ctrl+Z",
        icon: "undo",
        keywords: t("app.cmd.kw_undo"),
        run: () => void onUndo(),
      },
      /* AM-0023（AC-20）：命令面板的重做（等价 Ctrl+Shift+Z） */
      {
        id: "redo",
        label: t("app.cmd.redo"),
        hint: "Ctrl+Shift+Z",
        icon: "redo",
        keywords: t("app.cmd.kw_redo"),
        run: () => onRedo(),
      },
      {
        id: "reindex",
        label: t("app.cmd.reindex"),
        icon: "scan",
        keywords: t("app.cmd.kw_reindex"),
        run: async () => {
          const ok = await dlg.ask({
            title: t("app.dialog.reindex_title"),
            body: <p>{t("app.dialog.reindex_body")}</p>,
            buttons: [
              { label: t("app.common.cancel"), value: null as unknown as string },
              { label: t("app.common.rebuild"), value: "ok", tone: "danger" },
            ],
          });
          if (ok !== "ok") return;
          try {
            await source.rebuildIndex();
            toast(
              t("app.toast.reindex_started"),
              false,
              t("app.toast.reindex_started_detail")
            );
          } catch (e) {
            toast(String(e), true);
          }
        },
      },
      {
        id: "gc",
        label: t("app.cmd.gc"),
        icon: "database",
        keywords: t("app.cmd.kw_gc"),
        run: async () => {
          try {
            const [before, freed] = await source.cacheGc(0, 0);
            toast(
              freed > 0 ? t("app.toast.cache_cleared") : t("app.toast.cache_empty"),
              false,
              freed > 0
                ? t("app.toast.cache_freed", {
                    freed: fmtSize(freed),
                    before: fmtSize(before),
                  })
                : undefined
            );
          } catch (e) {
            toast(String(e), true);
          }
        },
      },
      {
        id: "warm",
        label: t("app.cmd.warm"),
        icon: "image",
        keywords: t("app.cmd.kw_warm"),
        run: () => void source.warmThumbs(THUMB_PX[prefs.size] ?? 384).catch((e) => toast(String(e), true)),
      },
      {
        id: "import-files",
        label: t("app.cmd.import_files"),
        icon: "plus",
        keywords: t("app.cmd.kw_import"),
        run: () => void importInto(dir?.path ?? null),
      },
      {
        id: "export",
        label: t("app.cmd.export"),
        icon: "copy",
        keywords: t("app.cmd.kw_export"),
        run: async () => {
          try {
            /* 只导当前库：命令面板没有选库这一步，交给设置页做多库选择 */
            const p = await source.exportUserdata(dir?.path ?? null);
            if (!p) return; // 用户在保存对话框里点了取消
            toast(t("app.toast.exported_userdata"), false, p);
          } catch (e) {
            toast(String(e), true);
          }
        },
      },
      {
        id: "export-zip",
        label: t("app.cmd.export_zip"),
        icon: "download",
        keywords: t("app.cmd.kw_export_zip"),
        run: async () => {
          try {
            const r = await source.exportLibraryZip(dir?.path ?? null);
            if (!r) return; // 用户取消了选文件夹
            const names = r.parts.map((p) => p.name).join(t("app.common.list_sep"));
            const notes: string[] = [];
            if (r.parts.length > 1) notes.push(t("app.toast.zip_parts", { count: r.parts.length }));
            if (r.skipped > 0) notes.push(t("app.toast.zip_skipped", { count: r.skipped }));
            if (r.oversized > 0) notes.push(t("app.toast.zip_oversized", { count: r.oversized }));
            toast(
              t("app.toast.zip_exported", { count: r.files, names }),
              notes.length > 0,
              notes.join(" · ") || undefined
            );
          } catch (e) {
            toast(String(e), true);
          }
        },
      },
      {
        id: "recycle",
        label: t("app.cmd.recycle"),
        icon: "trash",
        keywords: t("app.cmd.kw_recycle"),
        run: () => void source.openRecycle().catch((e) => toast(String(e), true)),
      }
    );
    return out;
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [dir?.id, selected?.id, selectedIds, items, selPaths, view, sort, kindKey, prefs.size, locale, shelfQueryActive]);

  /* ---- 五个「重」子组件的回调：全部经 `useEvent` 固定引用 ----
     这五个（Tree / TagDock / CollDock / SnapshotDock / TopBar）都挂了 `memo`，
     而 `memo` 的浅对比只看引用。这些回调里有一半依赖当前筛选 / 选中 / 列表 ——
     写成内联箭头 = 每次渲染都是新函数 = memo 直接失效；写成 `useCallback` 就得逐条
     列依赖，**漏一项不会报错**，只会让处理器永远拿着旧闭包（点了没反应 / 用上一批数据）。
     `useEvent` 两头都占：引用不变，调用时才读最新实现（见 `lib/useEvent.ts`）。
     所以下面都写成组件级常量，JSX 里只传名字，不再出现 `onXxx={() => …}`。 */
  /* ---- 互斥筛选的清除规则（方案 §4.5）：**唯一实现**，侧栏与漏斗共用 ----
   * 五者互斥：标签/形状/格式（共用 `tagFilter`）、颜色、评分、分组、快照。
   * 选其中任意一项 → 清掉其余四项；类型、搜索词、目录不在这条规则里。
   * 为什么必须互斥：它们全是后端 SQL 里的 AND（`core/src/db.rs:996-1117`），
   * "红 + 客户稿"叠起来几乎必然是一个空列表，而用户无从知道是哪一项造成的。
   *
   * 「切目录 / 切标签 / 切分组 / 切快照 / 进回收站」各自清什么：
   *   · 点目录（侧栏与漏斗**同一套**）→ 清 tag / coll / snap（离开集合视图），
   *     **保留颜色与评分**（它们和目录是正常的 AND，换个目录继续筛同色是预期）；
   *   · 点标签（含形状 / 格式）→ 只设 tagFilter，清 color / rating / coll / snap；
   *   · 点颜色 → 只设 colorFilter，清 tag / rating / coll / snap；
   *   · 点评分 → 只设 ratingFilter，清 tag / color / coll / snap；
   *   · 点分组 → 只设 collFilter，清 tag / color / rating / snap；
   *   · 点快照 → 只设 snapFilter，清 tag / color / rating / coll，并清 dir
   *     （快照本身跨库，留着目录只会让侧栏高亮一个并不生效的位置）；
   *   · 进回收站 → 一项都不清（只切页；回收站自己的格式筛是独立的 `trashFormat`）。
   * `dir` 是"我在哪"、`kind/text` 是可与任意项 AND 的真条件，任何互斥分支都不动它们。 */
  const clearExclusive = useEvent((keep: "tag" | "color" | "rating" | "coll" | "snap") => {
    if (keep !== "tag") setTagFilter(null);
    if (keep !== "color") setColorFilter(null);
    if (keep !== "rating") setRatingFilter(null);
    if (keep !== "coll") setCollFilter(null);
    if (keep !== "snap") setSnapFilter(null);
  });

  /** 「清空全部筛选」（顶栏 chips / 空态共用）：只清**筛选**。
   *  不动目录（我在哪），也不动分组 / 快照（那是视图，侧栏有自己的胶囊）。 */
  const clearAllFilters = useEvent(() => {
    setKindKey("all");
    setTagFilter(null);
    setColorFilter(null);
    setRatingFilter(null);
    setText("");
  });
  /** 只清关键词（搜索框 ×、空态「清空搜索」） */
  const clearSearchText = useEvent(() => setText(""));
  /** 分类视图内「清空筛选」（AM-0031）：只清类型 / 颜色 / 评分 / 关键词，**保留当前分类** */
  const clearShelfFilters = useEvent(() => {
    setKindKey("all");
    setColorFilter(null);
    setRatingFilter(null);
    setText("");
  });
  /** 顶栏排序在分类视图里改的是 `shelfSort`（稳定引用，别让 TopBar 的 memo 失效） */
  const shelfPickSort = useEvent((sk: SortKey) => setShelfSort(sk));

  const pickDir = useEvent((n: DirNode) => {
    /* 点目录 = 切换视图：离开标签 / 分组 / 快照，否则两个筛选叠在一起会莫名其妙 0 结果。
       颜色 / 评分保留 —— 它们和目录是同一个 WHERE 里的 AND，换目录继续筛是预期行为。 */
    setDir(n);
    setTagFilter(null);
    setCollFilter(null);
    /* 0.2.2 补：**快照也要清**。之前只清了标签与分组，
       于是「点了截图表这一段没反应、列表还是空的」——快照筛选还挂着。 */
    setSnapFilter(null);
    setPage("assets");
  });

  const dropToDir = useEvent((n: DirNode) => {
    if (selPaths.length) void doMove(selPaths, n.path);
  });

  const gotoTrash = useEvent(() => {
    setSelectedIds(new Set());
    setPage("trash");
  });

  const gotoAbout = useEvent(() => {
    setSelectedIds(new Set());
    setPage("about");
  });

  const openShortcuts = useEvent(() => setShortcutsOpen(true));

  /* `onOpenLibrary` 仍是普通 async 函数（要读一串 state 才决定开哪个库），
     直接传会让 Tree 的 memo 每次渲染都判"props 变了"。包一层即可。 */
  const openLibraryStable = useEvent(onOpenLibrary);

  const snapPick = useEvent((row: SnapshotRow) => {
    /* 单击 = 和点分组一样：只看这一批（再点一次取消）。
       打开灵感板挪到双击 —— 单击就跳走太容易误触（owner 2026-11-18）。 */
    const on = snapFilter === row.id;
    setSnapFilter(on ? null : row.id);
    if (!on) {
      setDir(null);
      /* 统一规则（§4.5）：快照与标签/颜色/评分/分组互斥。以前只清 dir/tag/coll，
         颜色和评分留着 → "点快照后结果比预期少"（P1-8）。 */
      clearExclusive("snap");
      setPage("assets");
    }
  });

  const snapCreate = useEvent((name: string) => void createSnapshotInline(name));
  const snapCancelCreate = useEvent(() => setSnapCreating(false));
  const snapRename = useEvent((id: number, name: string) => void renameSnapshotInline(id, name));
  const snapCancelRename = useEvent(() => setSnapRenaming(null));
  /** AM-0021：双击快照行 = 就地改名；与右键「改名」写同一份状态（`snapshotMenu` 里那句） */
  const snapStartRename = useEvent((row: SnapshotRow) =>
    setSnapRenaming({ id: row.id, name: row.name })
  );
  const snapImport = useEvent(() => void importSnapshot());

  const collPick = useEvent((id: number | null) => {
    /* 点分组 = 在当前库里看这一撮素材；再点一次取消（0.4.24）。
       以前这里 `setDir(null)` 把当前库一起清掉 —— 画面立刻变成"所有库"，
       看着就像"点一下分组，文件库被切走了"（owner 2026-11-21 报的）。
       只有「当前库内 0 条」时 `loadPage` 才放宽到全部库并给一句提示。 */
    setCollFilter(id);
    /* 侧栏与漏斗同一个语义：分组与标签/颜色/评分/快照互斥（§4.5） */
    if (id !== null) {
      clearExclusive("coll");
      setPage("assets");
    }
  });
  const collCreate = useEvent((name: string) => void createCollInline(name));
  const collRename = useEvent((id: number, name: string) => {
    setCollRenameId(null);
    void renameCollInline(id, name);
  });

  const tagPick = useEvent((t: string | null) => {
    /* 点标签 = **在当前库里**看这个标签；再点一次取消（0.4.24）。
       以前清目录 → 结果跨全库，侧栏还停在原库，看着像库被切走。
       侧栏与漏斗**共用**这一套清除规则（§4.5）：以前侧栏点标签会留着颜色/评分，
       漏斗点同一个标签却把它们清掉 —— 同一个动作两个结果（P1-8）。 */
    setTagFilter(t);
    if (t) {
      clearExclusive("tag");
      setPage("assets");
    }
  });
  const tagEditTag = useEvent((name: string) => openShelfTagEdit(name));
  const tagEditGroup = useEvent((name: string) => openTagEdit("group", name));
  const tagNewGroup = useEvent((name: string) => void createGroup(name));
  const tagNewTag = useEvent((name: string) => void createTag(name));
  const tagNewRule = useEvent((x: number, y: number) => {
    setTagEdit(null);
    setRuleCreate({ x, y });
  });
  const openTagMenu = useEvent((tag: string, x: number, y: number) =>
    openShelfTagEdit(tag, x, y)
  );
  const tagGroupMenu = useEvent((name: string, x: number, y: number) =>
    openTagEdit("group", name, x, y)
  );

  const pickColor = useEvent((c: string | null) => {
    setColorFilter(c);
    /* 颜色与标签/评分/分组/快照互斥（§4.5）。以前还会和快照叠着，结果为空时看不出原因。
       AM-0031：分类视图内颜色是**叠加筛选** —— 不清分类，否则点个颜色就被踢出分组/快照。 */
    if (c && !shelfQueryActive) clearExclusive("color");
  });
  const pickTagTop = useEvent((n: string | null) => {
    setTagFilter(n);
    /* 颜色和标签都作用于同一批素材：选标签就把颜色放开，
       否则"筛了红 + 筛了客户稿"会得到一个莫名其妙的空列表。
       §4.5：侧栏与漏斗统一 —— 这里与 `tagPick` 是同一套清除规则。 */
    if (n) {
      clearExclusive("tag");
      /* 0.4.24：目录**保留**，和侧栏点标签同一个语义（当前库 AND 标签）。 */
      setPage("assets");
    }
  });
  const pickDirTop = useEvent((n: DirNode | null) => {
    setDir(n);
    setTagFilter(null);
    setCollFilter(null);
    /* 与侧栏点目录完全一致（§4.5）：快照也要清，否则"点目录没反应"。 */
    setSnapFilter(null);
    setPage("assets");
  });
  const pickRating = useEvent((n: number | null) => {
    setRatingFilter(n);
    /* AM-0031：分类视图内评分与颜色同理 —— 叠加在分类上，不清掉当前分类 */
    if (n !== null && !shelfQueryActive) clearExclusive("rating");
  });

  /* 三块侧栏面板是**作为 ReactNode 传进 Tree 的**：不包 `useMemo` 的话，
     每次渲染都是新元素，Tree 的 memo 一样会被击穿（props 里那个 slot 引用变了）。 */
  const snapshotDockNode = useMemo(
    () => (
      <SnapshotDock
        items={snaps}
        creating={snapCreating}
        renamingId={snapRenaming?.id ?? null}
        activeId={snapFilter}
        onOpen={openSnapshot}
        onStartRename={snapStartRename}
        onPick={snapPick}
        onMenu={snapshotMenu}
        onStartCreate={startSnapCreate}
        onCreate={snapCreate}
        onCancelCreate={snapCancelCreate}
        onRename={snapRename}
        onCancelRename={snapCancelRename}
        onImport={snapImport}
      />
    ),
    [
      snaps,
      snapCreating,
      snapRenaming,
      snapFilter,
      openSnapshot,
      snapStartRename,
      snapPick,
      snapshotMenu,
      startSnapCreate,
      snapCreate,
      snapCancelCreate,
      snapRename,
      snapCancelRename,
      snapImport,
    ]
  );

  const collDockNode = useMemo(
    () => (
      <CollDock
        items={colls}
        activeId={collFilter}
        onPick={collPick}
        renameId={collRenameId}
        onCreate={collCreate}
        onRename={collRename}
        onMenu={collMenu}
        /* 只有**分组自己的**右键菜单才保持展开。以前是 `!!ctx`，
           右键素材/空白也会把分组面板顶开（owner 报的 bug）。 */
        hold={ctx?.source === "coll"}
        /* p15：主界面右键「新建分组」/ 菜单触发 → 进就地输入 */
        startAdd={collStart}
        half={false}
      />
    ),
    [colls, collFilter, collPick, collRenameId, collCreate, collRename, collMenu, ctx?.source, collStart]
  );

  const tagDockNode = useMemo(
    () => (
      <TagDock
        tags={tags}
        groups={tagGroups}
        /* AM-0015：两套自动标签分两个 prop 传下去 ——
           `builtinAuto` = 内置 5 维度（`fmt:/kind:/place:/orient:/size:`，按维度分组、行名走
           `autoTagLabel`）；`autoTags` = 用户 `kind='rule'` 规则 shelf（原名、可右键编辑卡）。
           混在一个数组里就没法区分"这条能不能改名/删除"。 */
        /* AM-0019：「显示自动标签」关掉 → 侧栏这一段的内置 5 维度整块不给（传空清单）。
           规则 shelf（`autoTags`）照传 —— 那是用户自己的东西，不受这个开关管。
           `TagDock` 那边 `autoTotal = autoTags.length + builtinAuto.length`，传空后
           内置项也不再把它「自动展开」，搜索/空态都跟着算不到内置项（TagDock 无需改）。 */
        builtinAuto={prefs.autoTags ? autoTagCounts : NO_BUILTIN_AUTO}
        autoTags={ruleTags}
        activeTag={tagFilter}
        onPickTag={tagPick}
        onEditTag={tagEditTag}
        onEditGroup={tagEditGroup}
        onNewGroup={tagNewGroup}
        onNewTag={tagNewTag}
        onNewRule={tagNewRule}
        onTagMenu={openTagMenu}
        onGroupMenu={tagGroupMenu}
        /* 弹层开着时不收起：右键标签弹出编辑卡的瞬间，指针已经不在面板上了。
           快照的新建/改名**不能**算进来 —— 就地输入行在侧栏上半部分，
           把它算进来会让"点新建快照 → 下面的标签面板自己弹开"（owner 2026-11-17 报的 bug）。 */
        hold={!!tagEdit || !!tagPrompt || !!ruleCreate}
      />
    ),
    [
      tags,
      tagGroups,
      autoTagCounts,
      prefs.autoTags,
      ruleTags,
      tagFilter,
      tagPick,
      tagEditTag,
      tagEditGroup,
      tagNewGroup,
      tagNewTag,
      tagNewRule,
      openTagMenu,
      tagGroupMenu,
      tagEdit,
      tagPrompt,
      ruleCreate,
    ]
  );

  /* ---- 集合视图的来源（0.5.7） ----
     0.8：分类是**全局**的，不再隶属某个库。这里只用来给"来自哪些库"的来源提示
     反查库名（按**素材 gid** 的库号反解）；缺库只影响单张卡（灰卡），不再有整页空态。 */
  const libNameById = useMemo(() => {
    const m = new Map<number, string>();
    for (const r of libRoots) m.set(libIdOf(r.id), r.name);
    return m;
  }, [libRoots]);

  const shelfOpen = tagFilter !== null || collFilter !== null || snapFilter !== null;

  /** 这一页素材分别来自哪些库（例：`截图` / `截图、导入A`）。 */
  const shelfSource = useMemo(() => {
    if (!shelfOpen || items.length === 0) return "";
    const ids: number[] = [];
    for (const it of items) {
      const lid = libIdOf(it.id);
      if (!ids.includes(lid)) ids.push(lid);
    }
    const names = ids
      .map((id) => libNameById.get(id))
      .filter((n): n is string => !!n);
    return names.join(locale.startsWith("zh") ? "、" : ", ");
  }, [items, shelfOpen, libNameById, locale]);

  /** 分类视图标题（返回按钮 / 计数条用）。 */
  const shelfTitle =
    collFilter !== null
      ? colls.find((c) => c.id === collFilter)?.name ?? ""
      : snapFilter !== null
        ? snaps.find((s) => s.id === snapFilter)?.name ?? ""
        : tagFilter ?? "";
  /** 分类视图的空态文案（按 kind 不同；规则 shelf 复用标签口径）。 */
  const shelfEmptyTitle =
    shelfKind === "group"
      ? "shelf.view.empty.group"
      : shelfKind === "snap"
        ? "shelf.view.empty.snap"
        : "shelf.view.empty.tag";
  const shelfEmptyHint =
    shelfKind === "group"
      ? "shelf.view.empty_hint.group"
      : shelfKind === "snap"
        ? "shelf.view.empty_hint.snap"
        : "shelf.view.empty_hint.tag";
  /** 交给主界面 `AssetView` 的卡列表：资源库 = `items`；分类视图 = 活素材按 `shelfRaw` 顺序
   *  与原位缺失占位卡（`ph`）合并（「隐藏缺失项」只过滤渲染，不改数据 / 不重排）。 */
  const viewItems = useMemo<ViewAsset[]>(() => {
    if (!shelfQueryActive) return items;
    const byId = new Map<number, Asset>();
    for (const a of items) byId.set(a.id, a);
    const out: ViewAsset[] = [];
    for (const it of shelfRaw) {
      if (it.state === "live" && it.gid != null) {
        const a = byId.get(it.gid);
        if (a) out.push(a);
      } else if (!shelfHideMissing) {
        out.push(placeholderAsAsset(it));
      }
    }
    return out;
  }, [shelfQueryActive, shelfRaw, items, shelfHideMissing]);

  /** 占位卡「从这个分类移除」：只断开关联、不动文件；本地立刻摘卡，随后
   *  `shelf://changed` 事件会触发对账 + 侧栏计数刷新 + 第一页重载。 */
  const removeShelfPlaceholder = useCallback(
    async (item: ShelfItem) => {
      if (shelfId == null || shelfKind === "rule" || item.gid == null) return;
      try {
        const n = await source.shelfItemsRemove(shelfId, [item.gid]);
        if (n > 0) {
          setShelfRaw((prev) => prev.filter((x) => x.seq !== item.seq));
          setShelfMeta((m) => ({
            ...m,
            total: Math.max(0, m.total - 1),
            live:
              m.live == null || item.state !== "live" ? m.live : Math.max(0, m.live - 1),
          }));
        }
      } catch (e) {
        toast(String(e), true);
      }
    },
    [shelfId, shelfKind, toast]
  );

  const current = lightbox !== null ? items[lightbox] ?? null : null;

  /* ---- 顶栏「当前筛选」chips（方案 §4.2）----
     只列**真筛选**：类型 / 标签（含形状、格式）/ 颜色 / 评分 / 关键词。
     分组 / 快照是**视图**（侧栏胶囊 + shelf-source 已经说清"我在看哪一撮"），
     按 README 与 owner 2026-11-18 的决定不进筛选条；目录也不进 —— 它是"我在哪"，
     不是"我在筛什么"，「清空全部」也不该把人从当前目录里赶走。 */
  const ORIENT_CHIP: Record<string, string> = {
    landscape: t("topbar.orient_landscape"),
    portrait: t("topbar.orient_portrait"),
    square: t("topbar.orient_square"),
  };
  const activeChips: {
    key: string;
    dim: string;
    value: string;
    title?: string;
    onClear: () => void;
  }[] = [];
  const chipKind = KINDS.find((k) => k.key === kindKey);
  if (kindKey !== "all" && chipKind) {
    activeChips.push({
      key: "kind",
      dim: t("topbar.type"),
      value: t(chipKind.labelKey),
      onClear: () => setKindKey("all"),
    });
  }
  if (tagFilter) {
    /* 形状 / 格式 / 标签共用同一个 `tagFilter`，chip 的维度名按命名空间还原，
       否则用户看到一个"标签：orient:landscape"会完全不知道它从哪来（§4.4）。 */
    const isShape = tagFilter.startsWith("orient:");
    const isFmt = tagFilter.startsWith("fmt:");
    const value = isShape
      ? (ORIENT_CHIP[tagFilter.slice("orient:".length)] ?? tagFilter)
      : isFmt
        ? tagFilter.slice("fmt:".length).toUpperCase()
        : isAutoTag(tagFilter)
          ? autoTagLabel(tagFilter)
          : tagFilter;
    activeChips.push({
      key: "tag",
      dim: isShape ? t("topbar.shape") : isFmt ? t("topbar.format") : t("topbar.tags"),
      value,
      onClear: () => setTagFilter(null),
    });
  }
  if (colorFilter) {
    const name = COLOR_LABEL[colorFilter] ?? colorFilter;
    activeChips.push({
      key: "color",
      dim: t("app.filter.color"),
      value: name,
      title: t("app.filter.dominant_color", { color: name }),
      onClear: () => setColorFilter(null),
    });
  }
  if (ratingFilter !== null) {
    activeChips.push({
      key: "rating",
      dim: t("topbar.rating"),
      value: `${ratingFilter}★`,
      title: t("app.filter.rating", { n: ratingFilter }),
      onClear: () => setRatingFilter(null),
    });
  }
  if (debounced) {
    activeChips.push({
      key: "text",
      dim: t("app.filter.search"),
      value: debounced.length > 24 ? `${debounced.slice(0, 23)}…` : debounced,
      onClear: clearSearchText,
    });
  }

  /** 空态判据（§4.1）：类型 / 标签 / 颜色 / 评分 / 关键词。
   *  **不含目录** —— 空目录必须还能显示「导入文件…」（那是 0.4.2 的正确入口）。 */
  const hasFilter =
    kindKey !== "all" ||
    tagFilter !== null ||
    colorFilter !== null ||
    ratingFilter !== null ||
    !!debounced;
  /** 除关键词以外的筛选：决定空态要不要给「清空筛选」这颗按钮 */
  const hasStructuralFilter =
    kindKey !== "all" || tagFilter !== null || colorFilter !== null || ratingFilter !== null;

  /* 搜索建议的范围 = 主列表范围（§4.3）。memo 一个对象：TopBar 是 memo 的，
     每次渲染新建对象会让它的 props 永远"变了"（虽然 useSuggest 只比字段，
     但 memo 边界会整块重渲，没必要）。 */
  const suggestScope = useMemo(
    () => ({
      dirId: dir?.id ?? null,
      kinds: KINDS_OF[kindKey] ?? null,
      color: colorFilter,
      minRating: ratingFilter,
    }),
    [dir?.id, kindKey, colorFilter, ratingFilter]
  );

  return (
    <div className={`app-frame ${maxed ? "is-maxed" : ""}`}>
      <TitleBar
        onRescan={onRescan}
        onAddFolder={onAddFolder}
        onSettings={() => setSettingsOpen(true)}
        onUndo={onUndo}
        busy={busy}
        /* AM-0042：标题栏里的插件中心入口（未装面板时那个按钮自己不渲染） */
        onToast={toast}
      />

      {/* 布局骨架照 FontManager：标题栏通栏 → 侧栏通栏 → 右侧「顶栏 + 内容」两行。
          ⚠️ 顶栏必须在 `.workspace` 里（= 侧栏右侧），不能放在 `.main` 外面：
          放外面就变成通栏横跨侧栏宽度，搜索框会压在侧栏列上，整条工具栏左移 248px，
          侧栏也被顶下去 57px —— 2026-11-15 owner 截图指出的就是这一条。 */}
      <div className="main">
        <Tree
          source={source}
          selected={dir?.id ?? null}
          onSelect={pickDir}
          onDropTo={dropToDir}
          onDragDir={onDragDir}
          /* AM-0017：侧栏「素材库」标题行的 `+` = 添加素材库（原生选文件夹 → 建索引）。
             实现就是 `onAddFolder`（上限 3 个 / 重复库 toast / 取消无副作用 / 只建索引
             不搬文件这些语义全在它里面，别在这里再抄一份）；外面包了一层 `useEvent`
             保证引用稳定，别改成直接传 `onAddFolder`（那会让 Tree 的 memo 失效）。 */
          onAddLib={onAddLib}
          /* AM-0017：Tree 上报「库根 + 展开目录」，和当前选中目录一起并成一份 watch 清单 */
          onWatchDirs={onWatchDirs}
          onOpenLibrary={openLibraryStable}
          onTrash={gotoTrash}
          onAbout={gotoAbout}
          onShortcuts={openShortcuts}
          refreshKey={refreshKey}
          /* 侧栏里弹出的东西都 portal 到 body：指针一进菜单就不在 `.tree` 里，
             抽屉会在 240ms 后自动收起，菜单还悬着 —— 必须在这段时间里按住不放。
             `ctx` 涵盖分组 / 目录 / 素材等右键菜单，`tagEdit` 是标签编辑卡。 */
          holdOpen={!!ctx || !!tagEdit || !!tagPrompt || !!ruleCreate || !!snapPrompt}
          snapshotDock={snapshotDockNode}
          /* 分组面板：位置照 FontManager —— 底栏上方、**标签面板之上** */
          collDock={collDockNode}
          tagDock={tagDockNode}
        />

        <div className="workspace">
          <TopBar
            text={text}
            onText={setText}
            kindKey={kindKey}
            onKind={setKindKey}
            sort={shelfQueryActive ? shelfSortEff : sort}
            onSort={shelfQueryActive ? shelfPickSort : setSort}
            allowMemberOrder={shelfQueryActive && shelfKind !== "rule"}
            sizeIndex={sizeIndex}
            onSize={setSizeIndex}
            view={view}
            onView={setView}
            color={colorFilter}
            onColor={pickColor}
            colorCounts={colorCounts}
            tags={tags}
            activeTag={tagFilter}
            onTag={pickTagTop}
            source={source}
            dirNode={dir}
            onDir={pickDirTop}
            /* AM-0015：顶栏的「类型计数 / 形状 / 格式 / 标签」读的是**内置**自动标签
               （`kind:` / `orient:` / `fmt:` / `place:` / `size:`）；`ruleTags` 是用户规则
               shelf，只在「标签」子菜单里跟着列出来（两套语义不能混）。 */
            autoTags={autoTagCounts}
            /* AM-0019：「显示自动标签」关掉时，只把「标签」子菜单里那段**内置**自动标签藏起来。
               `autoTags` 本身照传全量 —— 同一份计数还供「类型 / 形状 / 格式」三个元数据
               筛选器（`kindCount` / `autoOf("orient")` / `autoOf("fmt")`），整包清空会把
               那三个筛选器一起打死（AC-6 红线）。 */
            showBuiltinAutoTags={prefs.autoTags}
            ruleTags={ruleTags}
            rating={ratingFilter}
            onRating={pickRating}
            trashMode={page === "trash"}
            trashFormats={trashFormats}
            trashFormat={trashFormat}
            onTrashFormat={setTrashFormat}
            suggestScope={suggestScope}
          />

          {/* 当前筛选 chips（方案 §4.2）：每一维一个胶囊，× 去掉单项，最右「清空全部」。
              以前只有颜色和评分各占一整条 `filter-strip`，类型 / 标签 / 形状 / 格式 /
              关键词全都没有可见标识 —— 筛出 0 条时用户无从知道是哪个条件造成的（P0-2）。
              分组 / 快照**不进这里**（owner 2026-11-18：点它们是切换视图，不是叠条件）；
              回收站页也不显示（那边的列表只按回收站格式筛，这些条件并不生效）。 */}
          {page === "assets" && activeChips.length > 0 && (
            <div className="filter-chips" role="toolbar" aria-label={t("app.filter.active")}>
              {activeChips.map((c) => (
                <span key={c.key} className="fchip" title={c.title}>
                  <span className="fchip-dim">{c.dim}</span>
                  <span className="fchip-val">{c.value}</span>
                  <button
                    className="fchip-x"
                    aria-label={t("app.filter.remove_one", { name: `${c.dim} ${c.value}` })}
                    onClick={c.onClear}
                  >
                    <Icon name="close" size={9} stroke={2} />
                  </button>
                </span>
              ))}
              <button className="fchips-clear" onClick={clearAllFilters}>
                {t("app.filter.clear_all")}
              </button>
            </div>
          )}

          {/* 集合的来源：点开分组/标签/快照时列表可能来自别的库，
              一条小字说清"这批图属于哪个库"，避免用户以为文件被搬走了。
              快照还要额外交代"有几张找不到"（侧栏写的是记录条数，不是能找到的张数）。 */}
          {shelfOpen && (shelfSource || (snapFilter !== null && (snapStats?.missing ?? 0) > 0)) && (
            <div className="shelf-source">
              <Icon
                name={snapFilter !== null ? "camera" : collFilter !== null ? "folder-open" : "tag"}
                size={12}
                stroke={1.5}
              />
              {shelfSource && (
                <span className="shelf-source-label">
                  {t("app.shelf.source", { libs: shelfSource })}
                </span>
              )}
              {snapFilter !== null && (snapStats?.missing ?? 0) > 0 && (
                <span className="shelf-source-warn">
                  {t("app.shelf.snap_missing", { n: snapStats?.missing ?? 0 })}
                </span>
              )}
            </div>
          )}

          <div className={`content ${prefs.showTileName ? "" : "no-tile-name"}`}>
            {/* 回收站 / 关于 是整页替换：铺在内容区上层，切回来时列表状态还在（不重挂载） */}
            {page !== "assets" && (
              <div className="page-view">
                {page === "trash" ? (
                  <TrashView
                    items={trashShown}
                    thumbs={trashThumbs}
                    checked={trashSelIds}
                    active={trashSel}
                    onPick={pickTrash}
                    onToggle={toggleTrash}
                    onSelectAll={selectAllTrash}
                    onClearSel={() => setTrashSelIds(new Set())}
                    onRestore={(ids, to) => void restoreTrash(ids, to)}
                    onPurge={(ids) => void purgeTrash(ids)}
                    onEmpty={() => void emptyTrash()}
                    onClose={() => {
                      setPage("assets");
                      setTrashSel(null);
                      setTrashSelIds(new Set());
                    }}
                  />
                ) : (
                  <AboutView
                    onOpenUrl={(u) =>
                      void source.openUrl(u).catch((e) => toast(String(e), true))
                    }
                  />
                )}
              </div>
            )}
            {/* 0.8：分类是**全局**的，不再隶属某个库 —— 缺库只影响单张卡（灰卡占位），
                不再有"整页空态"。分组 / 快照 / 标签 / 规则：头部单独一条（返回 / 名称 /
                计数 / 隐藏缺失项），内容与资源库共用同一个 `AssetView`（同一套网格 /
                瀑布流 / 档位 / 选择 / 框选 / 右键 / 拖拽 / 灯箱 / 详情 / 批量条）。 */}
            {shelfQueryActive && (
              <ShelfHead
                kind={shelfKind ?? "tag"}
                name={shelfTitle}
                loaded={shelfMeta.loaded}
                total={shelfMeta.total}
                live={shelfMeta.live}
                hideMissing={shelfHideMissing}
                showHideMissing={!shelfQueryMode}
                onToggleHideMissing={() => {
                  const next = !shelfHideMissing;
                  setShelfHideMissing(next);
                  saveHideMissing(next);
                }}
                onBack={() => {
                  setCollFilter(null);
                  setSnapFilter(null);
                  setTagFilter(null);
                }}
                error={shelfMeta.error}
              />
            )}
            <AssetView
              items={viewItems}
              view={view}
              sizeIndex={sizeIndex}
              selectedIds={selectedIds}
              resetKey={`${dir?.id ?? "none"}|${kindKey}|${debounced}|${sort}|${refreshKey}|${tagFilter ?? ""}|${colorFilter ?? ""}|${ratingFilter ?? ""}|${collFilter ?? ""}|${snapFilter ?? ""}|${shelfId ?? ""}|${shelfEpoch}|${shelfSort}`}
              onPick={pickOne}
              onPickMany={pickMany}
              onOpen={(a) => openLightbox(a)}
              onOpenDefault={onOpenDefault}
              onBeginDrag={onBeginDrag}
              onNearBottom={loadMore}
              thumbSrc={thumbSrc}
              onPrefetch={onPrefetchThumbs}
              onImport={shelfQueryActive ? undefined : () => void importInto(null)}
              /* 空态要分清"这里本来没有"和"筛不到"（§4.1）：
                 后者不递「导入文件…」，改成「清空筛选 / 清空搜索」。分类视图用按 kind 的空态。 */
              /* AM-0031：分类视图筛选态命中 0 条 → 与资源库同一套「按当前筛选没有结果」+
                 清空入口（清空筛选只清类型 / 颜色 / 评分 / 关键词，不清掉当前分类）。 */
              emptyFiltered={shelfQueryActive ? shelfQueryMode : hasFilter}
              onClearFilters={
                shelfQueryActive
                  ? shelfQueryMode && (kindKey !== "all" || colorFilter !== null || ratingFilter !== null)
                    ? clearShelfFilters
                    : undefined
                  : hasStructuralFilter
                    ? clearAllFilters
                    : undefined
              }
              onClearSearch={
                shelfQueryActive
                  ? shelfQueryMode && debounced
                    ? clearSearchText
                    : undefined
                  : debounced
                    ? clearSearchText
                    : undefined
              }
              emptyTitle={shelfQueryActive && !shelfQueryMode ? t(shelfEmptyTitle) : undefined}
              emptyHint={shelfQueryActive && !shelfQueryMode ? t(shelfEmptyHint) : undefined}
              onRemoveShelfItem={
                shelfQueryActive && shelfKind !== "rule"
                  ? (it) => void removeShelfPlaceholder(it)
                  : undefined
              }
              onReaddLib={
                shelfQueryActive
                  ? () => toast(t("app.toast.lib_readd_hint"), false)
                  : undefined
              }
              onToast={(m, e) => toast(m, e)}
            />

            {/* 批量操作条（T11）：只在多选时出现，压在内容区底部中间 */}
            {selectedIds.size > 1 && (
              <div className="batch-bar" role="toolbar" aria-label={t("app.batch.title")}>
                <span className="batch-count mono">
                  {t("app.batch.selected", { count: selectedIds.size })}
                </span>
                <button
                  className="btn btn-tiny"
                  disabled={busy}
                  onClick={() => setTagPrompt({ ids: [...selectedIds] })}
                  title={t("app.batch.tag_tip")}
                >
                  {t("app.batch.tag")}
                </button>
                <button
                  className="btn btn-tiny"
                  disabled={busy}
                  onClick={(e) => {
                    const r = (e.currentTarget as HTMLElement).getBoundingClientRect();
                    collPickMenu([...selectedIds], r.left, r.bottom + 6);
                  }}
                  title={t("app.batch.coll_tip")}
                >
                  {t("app.batch.coll")}
                </button>
                <button
                  className="btn btn-tiny"
                  disabled={busy}
                  onClick={() => setSnapPrompt({ mode: "ids", ids: [...selectedIds] })}
                  title={t("app.batch.snap_tip")}
                >
                  {t("app.batch.snap")}
                </button>
                {/* 批量重命名（0.3.30）：只开**工具面板的 rename 页**并把当前选中带过去 ——
                    重命名规则（前缀/序号/查找替换/大小写）和预览确认都在那边，
                    这里再复制一套表单必然两边逻辑走偏。 */}
                <button
                  className="btn btn-tiny"
                  disabled={busy}
                  onClick={() => setTools({ tab: "rename" })}
                  title={t("app.batch.rename_tip")}
                >
                  {t("app.menu.batch_rename")}
                </button>
                <button
                  className="btn btn-tiny"
                  disabled={busy || !dir}
                  onClick={() => dir && void doMove(selPaths, dir.path)}
                  title={t("app.batch.move_tip")}
                >
                  {t("app.batch.move")}
                </button>
                <button
                  className="btn btn-tiny"
                  disabled={busy}
                  onClick={() => void onCopyFile(selPaths)}
                >
                  {t("app.menu.copy_file")}
                </button>
                <button
                  className="btn btn-tiny btn-danger"
                  disabled={busy}
                  onClick={() =>
                    void doDelete(selPaths, t("app.common.this_n_items", { count: selectedIds.size }))
                  }
                >
                  {t("app.common.delete")}
                </button>
                <button className="btn btn-tiny" onClick={clearSel} title={t("app.batch.clear_tip")}>
                  {t("app.batch.clear")}
                </button>
              </div>
            )}

            {/* 底部进度（批量 > 扫描 > 载入中）：只订阅 `lib/progressStore`，
                App 不再因为进度事件（100–120ms 一拍）整树重渲。 */}
            <ProgressStrip loading={loading} loadedCount={items.length} onCancelScan={cancelScan} />
          </div>
        </div>

        {/* 详情面板常驻（owner 2026-11-16）：不做收起，也不再绑定 showDetail 状态。
            回收站里选中一条时换成回收站自己的详情（0.3.29）—— 复用 `Detail` 会造出
            一堆假 Asset 字段（id / rating / 标签），不如给它一块干净的骨架。 */}
        {page === "trash" ? (
          /* 多选时换成「已选 n 项」——继续摆其中一条的大图，会让人以为动作只作用于它。
             单条仍走 TrashDetail；一条都没有时整块不渲染（空面板白占 348px）。 */
          trashSelIds.size > 1 ? (
            <TrashMultiDetail count={trashSelIds.size} />
          ) : (
            (() => {
              const t = (trashSel ? trash.find((x) => x.id === trashSel) : null) ?? trashShown[0] ?? null;
              return t ? (
                <TrashDetail
                  entry={t}
                  src={trashThumbs[t.id]}
                  onRestore={(ids, to) => void restoreTrash(ids, to)}
                  onPurge={(ids) => void purgeTrash(ids)}
                />
              ) : null;
            })()
          )
        ) : page === "about" ? null : (
        <Detail
          asset={selected}
          source={source}
          thumbSrc={thumbSrc}
          thumbPx={THUMB_PX[sizeIndex] ?? 384}
          onReveal={onReveal}
          onRename={onRename}
          onPeek={openPeek}
          renaming={!!selected && renameId === selected.id}
          onStartRename={() => {
            if (selected) setRenameId(selected.id);
          }}
          onCommitRename={(name) => {
            if (selected) void commitRename(selected, name);
          }}
          onCancelRename={() => setRenameId(null)}
          onOpenDefault={onOpenDefault}
          onCopyFile={(a) => void onCopyFile([a.path])}
          onDelete={(a) => void doDelete([a.path], t("app.common.quoted_name", { name: a.name }))}
          onBeginDrag={onBeginDrag}
          onToast={(m, e) => toast(m, e)}
          tags={selected ? tagMap.get(selected.id) ?? [] : []}
          colors={tagColorMap}
          /* AM-0015：详情里的自动标签 = 内置推导 ∪ 规则命中（`selectedAuto` 已经是合并后的）。
             `prefs.autoTags` 开关与 `denied` 否决名单**只作用于内置那几条**
             （规则 shelf 是用户自己写的规则，不该被"内置自动标签开关"关掉）。 */
          autoTags={selectedAuto.filter((a) =>
            isAutoTag(a.tag) ? prefs.autoTags && !denied.has(a.tag) : true
          )}
          /* 「从已有标签选」的候选：全部内置自动标签（带计数）+ 全部规则 shelf。
             `prefs.autoTags` 关掉时不给内置的候选（和上面同一条口径）。 */
          allAutoTags={prefs.autoTags ? [...autoTagCounts, ...ruleTags] : ruleTags}
          allTags={tags.map((t) => t.name)}
          onAddTag={(t) => {
            if (selected) void applyTag(t, [selected.id]);
          }}
          onRemoveTag={(t) => {
            if (selected) void removeTag(t, [selected.id]);
          }}
          onPickTag={(t) => {
            /* 详情面板点标签也是同一个语义（§4.5）：走 `tagPick`，
               这样它和其它两个入口的清除规则完全一致（以前这里是裸的 setTagFilter，
               筛着颜色时点标签会叠成空列表 —— 第三个入口的特例）。 */
            tagPick(t);
          }}
          onDenyAutoTag={denyAutoTag}
          onEditTag={(name) => openShelfTagEdit(name)}
          onSetRating={onSetRating}
          onSetNote={onSetNote}
          onSetSource={onSetSource}
          pop={detailPop}
          onClosePop={() => setDetailPop(null)}
        />
        )}
      </div>

      {tagEdit && (
        <TagEdit
          kind={tagEdit.kind}
          name={tagEdit.name}
          x={tagEdit.x}
          y={tagEdit.y}
          color={
            tagEdit.kind === "group"
              ? tagGroups.find((g) => g.name === tagEdit.name)?.color ?? null
              /* AM-0015：手工标签在 `tags`、规则 shelf 在 `ruleTags`（内置自动标签没有颜色
                 也不可编辑 —— 它根本不会走到这张卡）。 */
              : (tags.find((t) => t.name === tagEdit.name) ??
                  ruleTags.find((t) => t.name === tagEdit.name))?.color ?? null
          }
          group={
            tagEdit.kind !== "group"
              ? (tags.find((t) => t.name === tagEdit.name) ??
                  ruleTags.find((t) => t.name === tagEdit.name))?.group ?? null
              : null
          }
          groups={tagGroups}
          onRename={(next) => void renameEntity(next)}
          onColor={(c) => void editColor(c)}
          onGroup={(g) => void moveTagToGroup(g)}
          onDelete={() => void deleteEntity()}
          onClose={() => setTagEdit(null)}
          readOnly={tagEdit.kind === "tag" && isAutoTag(tagEdit.name)}
          extra={
            tagEdit.kind === "rule" ? (
              <div className="tag-edit-extra">
                <button
                  onClick={() => {
                    setTagFilter(tagEdit.name);
                    setCollFilter(null);
                    setSnapFilter(null);
                    setTagEdit(null);
                  }}
                >
                  {t("app.tag_edit.only_this_tag")}
                </button>
                <button
                  onClick={() => {
                    const id = tagIdRef.current.get(tagEdit.name);
                    setTagEdit(null);
                    if (id != null) {
                      void source.shelfOpen(id).catch((e) => toast(String(e), true));
                    }
                  }}
                >
                  {t("app.tag_edit.board")}
                </button>
              </div>
            ) : tagEdit.kind === "tag" && !isAutoTag(tagEdit.name) ? (
              <div className="tag-edit-extra">
                <button
                  onClick={() => {
                    setTagFilter(tagEdit.name);
                    setSnapFilter(null);
                    setTagEdit(null);
                  }}
                >
                  {t("app.tag_edit.only_this_tag")}
                </button>
                <button
                  onClick={() => {
                    const n = tagEdit.name;
                    setTagEdit(null);
                    void source.boardOpen(n).catch((e) => toast(String(e)));
                  }}
                >
                  {t("app.tag_edit.board")}
                </button>
                <button
                  onClick={() => {
                    const n = tagEdit.name;
                    setTagEdit(null);
                    setSnapPrompt({
                      mode: "tag",
                      tag: n,
                      count: tags.find((x) => x.name === n)?.count ?? undefined,
                    });
                  }}
                >
                  {t("app.menu.add_to_snap")}
                </button>
                <button
                  className="danger"
                  onClick={() => {
                    const n = tagEdit.name;
                    setTagEdit(null);
                    void deleteTagEverywhere(n);
                  }}
                >
                  {t("app.tag_edit.remove_from_assets")}
                </button>
              </div>
            ) : null
          }
          rule={tagRule}
          onRule={(r) => {
            const name = tagEdit.name;
            const id = tagIdRef.current.get(name);
            if (id == null) return;
            /* 只有 kind=rule 的编辑卡会渲染「保存规则」；`am_shelf_set_rule` 只收非空规则
               （规则不能清空：`shelves` 的 CHECK 要求 rule 的 rule_json 非空）。 */
            void source
              .shelfSetRule(id, r)
              .then(async () => {
                setTagRuleState(r);
                setRefreshKey((k) => k + 1);
                /* 改完规则命中的素材变了：若正开着这个自动标签视图，也让第一页重拉 */
                setShelfEpoch((n) => n + 1);
                toast(t("app.toast.rule_saved"));
              })
              .catch((e) => toast(String(e), true));
          }}
        />
      )}

      {ruleCreate && (
        <RuleCreate
          x={ruleCreate.x}
          y={ruleCreate.y}
          onCreate={async (name, rule) => {
            /* p15：建自动标签期间/之后侧栏与标签面板保持展开（新行可见，AM081-533 配套） */
            revealSideDock("tags");
            const id = await source.shelfCreate("rule", name, null, null, rule);
            tagIdRef.current.set(name, id);
            setRuleCreate(null);
            toast(t("app.toast.rule_created", { name }));
            reloadSideLists();
            setRefreshKey((k) => k + 1);
          }}
          onClose={() => setRuleCreate(null)}
        />
      )}

      {tagPrompt && (
        <TagPrompt
          targets={tagPrompt.ids.length}
          existing={tags.map((t) => t.name)}
          onApply={(t) => {
            const ids = tagPrompt.ids;
            setTagPrompt(null);
            void applyTag(t, ids);
          }}
          onClose={() => setTagPrompt(null)}
        />
      )}

      {snapPrompt && (
        <SnapshotPrompt
          snapshots={snaps}
          {...snapPromptProps(snapPrompt, snaps)}
          onPick={(id) => {
            const p = snapPrompt;
            if (p.mode === "tag") void addTagToSnapshot(id, p.tag);
            else if (p.mode === "ids") void addIdsToSnapshot(id, p.ids);
            else void combineSnapshots(p.srcId, id, p.mode === "diff" ? "diff" : "union");
          }}
          onName={(name) => void createAndTagSnapshot(name)}
          onClose={() => setSnapPrompt(null)}
        />
      )}

      {current && (
        <Lightbox
          asset={current}
          index={lightbox ?? 0}
          total={items.length}
          thumbSrc={thumbSrc}
          viewerPluginId={viewerPluginFor(current.ext, bindings)}
          navRef={lightNav}
          onClose={() => setLightbox(null)}
          onPrev={() => setLightbox((i) => (i !== null && i > 0 ? i - 1 : i))}
          onNext={() => setLightbox((i) => (i !== null && i + 1 < items.length ? i + 1 : i))}
        />
      )}

      {ctx && <ContextMenu state={ctx} onClose={() => setCtx(null)} />}

      <CommandPalette open={cmdkOpen} onClose={() => setCmdkOpen(false)} commands={cmds} />

      <Shortcuts open={shortcutsOpen} onClose={() => setShortcutsOpen(false)} />

      <Tools
        open={!!tools}
        tab={tools?.tab ?? "dupes"}
        ids={[...selectedIds]}
        source={source}
        thumbSrc={source.thumb}
        onClose={() => setTools(null)}
        onToast={toast}
        onPick={(ids) => {
          setTools(null);
          pickMany(ids, false);
        }}
      />

      <Settings
        open={settingsOpen}
        initialSection={bootSection}
        prefs={prefs}
        source={source}
        onApply={applyPrefs}
        onClose={() => setSettingsOpen(false)}
        onToast={(m, e) => toast(m, e)}
        onResetDenied={() => {
          setDenied(new Set());
          saveDenied(new Set());
          toast(t("app.toast.auto_tags_restored"));
        }}
        onAddFolder={onAddFolder}
        onAddPath={(p) => onAddPath(p)}
        onRemoveLib={onRemoveLib}
        activePath={dir?.path ?? null}
        updateAvailable={updateAvailable}
        onOpenPrune={() => setShowPrune(true)}
        onOpenReset={() => setShowReset(true)}
        onRecountAll={async () => {
          /* 立即重算计数：对**每个**分类把计数跑到底（同一份实现在 `recountShelf`，
             别在这里再抄一份循环）。 */
          try {
            const shelves = await source.shelfList(null);
            for (const s of shelves) await recountShelf(s.id);
            reloadSideLists();
            /* 开着的分类视图也要跟着重载（AM081-514）：否则侧栏变真数、头部还停在旧的 */
            setShelfEpoch((n) => n + 1);
            setRefreshKey((k) => k + 1);
            toast(t("app.toast.recounted"));
          } catch (e) {
            toast(String(e), true);
          }
        }}
      />

      <PruneDialog
        open={showPrune}
        onClose={() => setShowPrune(false)}
        onDone={() => {
          reloadSideLists();
          setRefreshKey((k) => k + 1);
        }}
      />
      <ResetDialog
        open={showReset}
        onClose={() => setShowReset(false)}
        onDone={() => {
          reloadSideLists();
          setRefreshKey((k) => k + 1);
        }}
      />

      {dlg.node}
      {/* 外部文件拖进窗口时的居中提示：一眼看清"松手会导进哪"。
          必须 `pointer-events:none` —— 它盖在标题栏下方，drop 那一刻的命中测试
          会走 elementFromPoint，提示条挡住就会把"标题栏=导入到库根"变成"导入到当前文件夹"。 */}
      {externalDrag && (
        <div
          style={{
            position: "fixed",
            top: "calc(var(--titlebar-h) + 14px)",
            left: "50%",
            transform: "translateX(-50%)",
            zIndex: 70,
            pointerEvents: "none",
            display: "flex",
            alignItems: "center",
            gap: 8,
            padding: "8px 14px",
            borderRadius: 999,
            background: "var(--canvas)",
            border: "1px solid var(--accent)",
            boxShadow: "0 6px 24px rgba(var(--ink-rgb), 0.16)",
            color: "var(--text)",
            fontSize: 12,
            whiteSpace: "nowrap",
          }}
        >
          <Icon name="download" size={14} />
          <span>{dir ? t("app.cmd.import_files") : t("app.toast.import_need_folder")}</span>
          {dir && (
            <b style={{ maxWidth: 260, overflow: "hidden", textOverflow: "ellipsis" }}>{dir.name}</b>
          )}
        </div>
      )}
      {/* 截图「加到灵感板」的回执条（AM-0003）：非模态、不抢焦点、无操作自动淡出。
          它自己订阅 `snip://delivered` 并按 `target === "main"` 过滤，
          所以主窗这里**一行事件代码都不加** —— 老四条去向的 toast 链路完全不受影响。 */}
      <SnipReceipt />
      <Toaster items={toasts} />

    </div>
  );
}

/* -------------------------------------------------------------- 底部进度条 */

/**
 * 底部进度条 —— 批量 > 扫描 > 载入中，三条互斥（优先级 / 文案 / DOM 与拆出前逐字一致）。
 *
 * 为什么单独成组件：进度事件 100–120ms 一拍，挂在 App state 上会带着整棵树重渲；
 * 这里只订阅 `lib/progressStore`，App 不再为进度重渲（原因见该文件头）。
 * `loading` / `loadedCount` 是 App 自己的 state —— 它们变时 App 本来就重渲，直接传下来。
 */
function ProgressStrip({
  loading,
  loadedCount,
  onCancelScan,
}: {
  loading: boolean;
  loadedCount: number;
  onCancelScan: () => void;
}) {
  const { scan, batch } = useProgress();
  const t = useT();
  return batch ? (
    <div className="progress-bar" role="status" aria-live="polite">
      <div className="progress-track">
        <div
          className="progress-fill"
          style={{ width: `${Math.round((batch.done / Math.max(1, batch.total)) * 100)}%` }}
        />
      </div>
      <span className="progress-text">
        {batch.label ?? t("app.progress.batch")} · {fmtNum(batch.done)} / {fmtNum(batch.total)}
      </span>
    </div>
  ) : scan.active ? (
    <div className="progress-bar scan-strip" role="status" aria-live="polite">
      <div className="progress-track">
        <div className="progress-fill indet" />
      </div>
      <span className="progress-text">
        {t("app.progress.scanning", {
          dirs: fmtNum(scan.dirs),
          files: fmtNum(scan.files),
        })}
      </span>
      <button className="btn btn-tiny" onClick={() => void onCancelScan()}>
        {t("app.common.cancel")}
      </button>
    </div>
  ) : (
    loading && (
      <div className="progress-bar" role="status" aria-live="polite">
        <div className="progress-track">
          <div className="progress-fill indet" />
        </div>
        <span className="progress-text">
          {t("app.progress.loading", { count: loadedCount })}
        </span>
      </div>
    )
  );
}

/** 插件协议里的素材 payload（右键菜单 / 查看窗口 / 插件热键共用同一形状，docs/plugins.md §6.2） */
function pluginAssetPayload(a: Asset) {
  return {
    id: a.id,
    name: a.name,
    path: a.path,
    ext: a.ext,
    kind: a.kind,
    width: a.width ?? 0,
    height: a.height ?? 0,
    size: a.size,
    rating: a.rating,
    note: a.note,
    sourceUrl: a.sourceUrl,
  };
}

/* ---------------------------------------------------------------- 大图预览 */

/**
 * 灯箱（T16）：滚轮缩放 1×–8×、放大后拖动平移、双击复位。
 *
 * 两层图（T07）：底下先铺**已经缓存好的 512 档**（详情面板里那张，已在内存/磁盘缓存里），
 * 上面再加载 1600 档，`onLoad` 后淡入。这样打开大图不会先白一片再突然出现 ——
 * 1600 档对百兆 PNG 要 0.5 秒，等这 0.5 秒的时间用户看的是清晰的 512，不是空白。
 */
function Lightbox({
  asset,
  index,
  total,
  thumbSrc,
  viewerPluginId,
  navRef,
  onClose,
  onPrev,
  onNext,
}: {
  asset: Asset;
  index: number;
  total: number;
  thumbSrc: (a: Asset, px: number) => string;
  /** AM-0055：这个素材的 ext 命中了插件 `open` 绑定 → 内容区承载插件面板（iframe） */
  viewerPluginId?: string;
  /** 注册换图入口：App 的方向键走这里，带逐帧闸门（T37） */
  navRef?: React.MutableRefObject<((dir: number) => void) | null>;
  onClose: () => void;
  onPrev: () => void;
  onNext: () => void;
}) {
  const [zoom, setZoom] = useState(1);
  const [pan, setPan] = useState({ x: 0, y: 0 });
  const [loaded, setLoaded] = useState<string | null>(null);
  const drag = useRef<{ x: number; y: number; px: number; py: number } | null>(null);
  const stageRef = useRef<HTMLDivElement>(null);
  const imgRef = useRef<HTMLImageElement>(null);
  const t = useT();
  /* AM-0055：插件查看窗口 —— 双击/空格打开命中 `open` 绑定的素材时，内容区换成插件回环面板
     （与图片灯箱同一个 `.lightbox-panel` 窗口：标题栏/翻页/关闭都保留）。
     流程：requestId 发 `am_plugin_viewer_open` → 等 `plugin:panel` 事件（12 秒超时）→ iframe。 */
  const viewer = !!viewerPluginId;
  const [panel, setPanel] = useState<{ status: "loading" | "ok" | "error"; url?: string }>({
    status: "loading",
  });
  const [attempt, setAttempt] = useState(0);
  useEffect(() => {
    if (!viewer || !viewerPluginId) return;
    let alive = true;
    const reqId = `view-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 10)}`;
    setPanel({ status: "loading" });
    /* 事件桥先挂好再发请求（见 lib/pluginPanel.ts：插件秒回也不会丢事件）；超时 12 秒兜底 */
    void openPluginPanel(pluginAssetPayload(asset), reqId).then((ev) => {
      if (!alive) return;
      if (ev.error || !ev.url || !isLoopbackPanelUrl(ev.url)) {
        setPanel({ status: "error" });
        return;
      }
      setPanel({ status: "ok", url: ev.url });
      setFrameReady(true);
    });
    return () => {
      alive = false;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [viewer, viewerPluginId, asset.id, attempt]);

  /* AM-0055：插件面板内按 Esc 时焦点在 iframe 里，宿主主窗的 keydown 收不到；
     面板可 `parent.postMessage({type:"am-viewer-close"}, "*")` 请求关闭（只认回环来源）。 */
  useEffect(() => {
    if (!viewer) return;
    const onMsg = (e: MessageEvent) => {
      try {
        const u = new URL(e.origin);
        if (u.protocol !== "http:" || (u.hostname !== "127.0.0.1" && u.hostname !== "localhost")) return;
      } catch {
        return;
      }
      const d = e.data as { type?: string } | null;
      if (d && d.type === "am-viewer-close") onClose();
    };
    window.addEventListener("message", onMsg);
    return () => window.removeEventListener("message", onMsg);
  }, [viewer, onClose]);

  /* 超长图（长截图 / 详情页）：contain 缩完只剩一条几十像素宽的细线，等于看不见。
     这类图改「宽度锁成舞台宽 + 纵向滚动」——看清内容比一屏装下更重要（owner 2026-11-19）。
     阈值 3 = 高是宽的三倍以上，普通手机截图（约 2.2）仍走 contain。
     这类图的高清源直接要**原图**（`px=0`）：1600 档缩略图对 1:11 的长图只有一百多像素宽，
     铺满一屏跟没加载区别不大。 */
  const tall = !!asset.width && !!asset.height && asset.height / asset.width >= 3;
  const hi = thumbSrc(asset, tall ? 0 : 1600);
  const lo = thumbSrc(asset, 512);

  // 换图 → 缩放与位移复位（否则下一张会以 4 倍放大出现在角落里）
  useEffect(() => {
    setZoom(1);
    setPan({ x: 0, y: 0 });
  }, [asset.id]);

  const clampZoom = (z: number) => Math.min(8, Math.max(1, z));

  /* ---------------- T37 连续切图：逐帧闸门 ----------------
     按住 ←/→ 时浏览器会连发 keydown（每秒 20~30 次），旧实现是"每来一次就换一张"，
     于是慢图（大 PNG）一张都出不来，最后停在随机某张上 —— 用户看到的是"连按几下就没反应"。
     现在照果核的 `nav_frame_gate`：方向先攒进队列（最多领先 2 张），
     **当前这张真的出过一帧**才放下一张。缓存里已有的图直接放行，不会变慢。 */
  const painted = useRef<Set<number>>(new Set());
  const [frameReady, setFrameReady] = useState(false);
  const readyRef = useRef(false);
  readyRef.current = frameReady;
  const queue = useRef(0);
  const nextRef = useRef(onNext);
  nextRef.current = onNext;
  const prevRef = useRef(onPrev);
  prevRef.current = onPrev;

  const pump = useCallback(() => {
    if (!queue.current || !readyRef.current) return;
    const d = queue.current;
    queue.current = 0;
    if (d > 0) nextRef.current();
    else prevRef.current();
  }, []);

  useEffect(() => {
    if (!navRef) return;
    navRef.current = (dir: number) => {
      queue.current = Math.max(-2, Math.min(2, queue.current + dir));
      pump();
    };
    return () => {
      if (navRef) navRef.current = null;
    };
  }, [navRef, pump]);

  useEffect(() => {
    if (viewer) {
      /* 插件面板没有"图片出帧"可言：面板就绪即放行翻页 */
      setFrameReady(true);
      return;
    }
    const known = painted.current.has(asset.id);
    setFrameReady(known);
    if (known) return;
    /* 兜底：坏图 / 极慢的图 500ms 后也放行，否则闸门等于把键盘锁死 */
    const t = window.setTimeout(() => setFrameReady(true), 500);
    return () => window.clearTimeout(t);
  }, [asset.id, viewer]);

  useEffect(() => {
    pump();
  }, [frameReady, pump]);

  /* ---------------- T40 鸟瞰图（长图 / 放大后定位） ----------------
     用**实际布局矩形**算可见比例，不自己推 pan/zoom 的数学：
     缩放锚定、contain 适配、窗口 resize 全都自动对上。 */
  const [nav, setNav] = useState<{ x: number; y: number; w: number; h: number } | null>(null);
  const [overflow, setOverflow] = useState(false);

  /* 图片**内容**在屏幕上的矩形。
     注意不能直接用 `<img>` 的 getBoundingClientRect —— 它是 width/height 100% 铺满舞台、
     靠 `object-fit: contain` 缩内容，元素框永远等于舞台，量出来"永远不溢出"。
     这里按 naturalWidth/Height 自己算 contain 后的尺寸，再叠 zoom/pan。 */
  const contentBox = useCallback(() => {
    const stage = stageRef.current;
    const im = imgRef.current;
    if (!stage || !im) return null;
    const sr = stage.getBoundingClientRect();
    const nw = im.naturalWidth || asset.width || 0;
    const nh = im.naturalHeight || asset.height || 0;
    if (!nw || !nh || !sr.width || !sr.height) return null;
    const fit = Math.min(sr.width / nw, sr.height / nh);
    const cw = nw * fit * zoom;
    const ch = nh * fit * zoom;
    return {
      sr,
      cw,
      ch,
      left: sr.left + sr.width / 2 + pan.x - cw / 2,
      top: sr.top + sr.height / 2 + pan.y - ch / 2,
    };
  }, [zoom, pan.x, pan.y, asset.width, asset.height]);

  const measure = useCallback(() => {
    const b = contentBox();
    if (!b) return;
    const { sr, cw, ch, left, top } = b;
    setOverflow(cw > sr.width + 1 || ch > sr.height + 1);
    const fx = Math.max(0, Math.min(1, (sr.left - left) / cw));
    const fy = Math.max(0, Math.min(1, (sr.top - top) / ch));
    setNav({
      x: fx,
      y: fy,
      w: Math.min(1 - fx, sr.width / cw),
      h: Math.min(1 - fy, sr.height / ch),
    });
  }, [contentBox]);

  useEffect(() => {
    measure();
  }, [measure, zoom, pan, loaded, asset.id]);

  useEffect(() => {
    const el = stageRef.current;
    if (!el) return;
    const ro = new ResizeObserver(() => measure());
    ro.observe(el);
    return () => ro.disconnect();
  }, [measure]);

  /* 拖鸟瞰图 = 直接定位：把"想看的那个点"移到舞台正中 */
  const miniDrag = useRef(false);
  const jumpTo = (e: React.PointerEvent) => {
    const b = contentBox();
    const mini = miniRef.current;
    if (!b || !mini) return;
    const mr = mini.getBoundingClientRect();
    if (!mr.width || !mr.height) return;
    const fx = Math.max(0, Math.min(1, (e.clientX - mr.left) / mr.width));
    const fy = Math.max(0, Math.min(1, (e.clientY - mr.top) / mr.height));
    /* 目标：图像上的 (fx,fy) 这一点落在舞台中心 → 反推需要补的位移 */
    const dx = b.sr.left + b.sr.width / 2 - fx * b.cw - b.left;
    const dy = b.sr.top + b.sr.height / 2 - fy * b.ch - b.top;
    setPan((p) => ({ x: p.x + dx, y: p.y + dy }));
  };
  const miniRef = useRef<HTMLDivElement>(null);

  /* 滚轮缩放必须用**原生非 passive** 监听。
     React 的 onWheel 走的是根节点委托，Chrome 默认 passive:true，
     里面调 preventDefault 只会得到一句 "Unable to preventDefault inside passive event
     listener invocation" 然后整页跟着滚 —— 灯箱里滚一下，背后网格也滚走了。
     用 zoomRef 拿最新值，监听只装一次。 */
  const zoomRef = useRef(1);
  zoomRef.current = zoom;
  /* 超长图靠原生滚动条看，滚轮必须让给滚动 —— 拦下来做缩放等于把唯一的查看手段废掉 */
  const tallRef = useRef(false);
  tallRef.current = tall;
  useEffect(() => {
    const el = stageRef.current;
    if (!el) return;
    const h = (e: WheelEvent) => {
      if (tallRef.current) return;
      e.preventDefault();
      const z = zoomRef.current;
      const next = clampZoom(z * (e.deltaY < 0 ? 1.15 : 1 / 1.15));
      if (next === z) return;
      const host = el.getBoundingClientRect();
      if (next > 1) {
        // 以指针为中心缩放：不然放大后想看的地方会跑出视口
        const cx = e.clientX - host.left - host.width / 2;
        const cy = e.clientY - host.top - host.height / 2;
        const k = next / z;
        setPan((p) => ({ x: cx - (cx - p.x) * k, y: cy - (cy - p.y) * k }));
      } else {
        setPan({ x: 0, y: 0 });
      }
      setZoom(next);
    };
    el.addEventListener("wheel", h, { passive: false });
    return () => el.removeEventListener("wheel", h);
  }, []);

  const onDown = (e: React.MouseEvent) => {
    if (zoom <= 1) return;
    drag.current = { x: e.clientX, y: e.clientY, px: pan.x, py: pan.y };
  };
  const onMove = (e: React.MouseEvent) => {
    const d = drag.current;
    if (!d) return;
    setPan({ x: d.px + (e.clientX - d.x), y: d.py + (e.clientY - d.y) });
  };
  const endDrag = () => {
    drag.current = null;
  };

  const reset = () => {
    setZoom(1);
    setPan({ x: 0, y: 0 });
  };

  /* 鸟瞰图尺寸：按原图比例，长边最多 132 CSS px（够看清，又不挡图） */
  const miniW = asset.width && asset.height
    ? Math.round((asset.width >= asset.height ? 132 : (132 * asset.width) / asset.height))
    : 96;
  const miniH = asset.width && asset.height
    ? Math.round((asset.height >= asset.width ? 132 : (132 * asset.height) / asset.width))
    : 72;
  const showMini = overflow && !!nav && !tall;

  return (
    <div className="lightbox" onClick={onClose}>
      <div className="lightbox-panel" onClick={(e) => e.stopPropagation()}>
        <div className="lightbox-bar">
          <Icon name="image" size={13} />
          <span className="lightbox-name">{asset.name}</span>
          <span className="mono lightbox-meta">
            {!viewer && asset.width && asset.height ? `${asset.width} × ${asset.height}` : ""}
            {!viewer && zoom > 1 && <> · {zoom.toFixed(1)}×</>}
            {" · "}
            {index + 1}/{total}
          </span>
          <button
            className="tb-action"
            onClick={onPrev}
            title={t("app.lightbox.prev")}
            disabled={index <= 0}
          >
            <Icon name="chevron" size={13} className="rot180" />
          </button>
          <button
            className="tb-action"
            onClick={onNext}
            title={t("app.lightbox.next")}
            disabled={index >= total - 1}
          >
            <Icon name="chevron" size={13} />
          </button>
          <button className="tb-action" onClick={onClose} title={t("app.lightbox.close")}>
            <Icon name="close" size={13} />
          </button>
        </div>
        {viewer ? (
          <div className="lightbox-plugin">
            {panel.status === "loading" && (
              <div className="lb-plugin-msg">{t("app.lightbox.plugin_loading")}</div>
            )}
            {panel.status === "error" && (
              <div className="lb-plugin-msg">
                <span>{t("app.lightbox.plugin_error")}</span>
                <button className="lb-plugin-retry" onClick={() => setAttempt((n) => n + 1)}>
                  {t("app.lightbox.plugin_retry")}
                </button>
              </div>
            )}
            {panel.status === "ok" && panel.url && (
              <iframe
                key={panel.url}
                className="lightbox-plugin-frame"
                src={panel.url}
                title={asset.name}
                sandbox="allow-scripts allow-same-origin allow-forms allow-modals allow-downloads"
              />
            )}
          </div>
        ) : (
          <>
        <div
          className={`lightbox-stage ${zoom > 1 ? "zoomed" : ""} ${tall ? "tall" : ""}`}
          ref={stageRef}
          onMouseDown={onDown}
          onMouseMove={onMove}
          onMouseUp={endDrag}
          onMouseLeave={endDrag}
          onDoubleClick={reset}
          title={
            tall
              ? t("app.lightbox.tall_hint")
              : zoom > 1
                ? t("app.lightbox.zoom_hint")
                : t("app.lightbox.zoom_hint_plain")
          }
        >
          {!tall && loaded !== hi && (
            <img className="lightbox-img ghost" src={lo} alt="" draggable={false} aria-hidden />
          )}
          <img
            ref={imgRef}
            className={`lightbox-img ${loaded === hi ? "in" : "out"}`}
            src={hi}
            alt=""
            draggable={false}
            style={tall ? undefined : { transform: `translate(${pan.x}px, ${pan.y}px) scale(${zoom})` }}
            onLoad={() => {
              painted.current.add(asset.id);
              setLoaded(hi);
              setFrameReady(true);
              measure();
            }}
            onDoubleClick={reset}
          />
        </div>

        {/* T40 鸟瞰图：只在图片比舞台大的时候出现（否则没有"定位"可言） */}
        {showMini && (
          <div
            className="lb-mini"
            ref={miniRef}
            style={{ width: miniW, height: miniH }}
            onClick={(e) => e.stopPropagation()}
            onPointerDown={(e) => {
              e.stopPropagation();
              miniDrag.current = true;
              (e.target as HTMLElement).setPointerCapture?.(e.pointerId);
              jumpTo(e);
            }}
            onPointerMove={(e) => {
              if (!miniDrag.current) return;
              e.stopPropagation();
              jumpTo(e);
            }}
            onPointerUp={(e) => {
              miniDrag.current = false;
              (e.target as HTMLElement).releasePointerCapture?.(e.pointerId);
            }}
            title={t("app.lightbox.mini_hint")}
          >
            <img className="lb-mini-img" src={lo} alt="" draggable={false} />
            <div
              className="lb-mini-view"
              style={{
                left: `${nav!.x * 100}%`,
                top: `${nav!.y * 100}%`,
                width: `${Math.max(4, nav!.w * 100)}%`,
                height: `${Math.max(4, nav!.h * 100)}%`,
              }}
            />
          </div>
        )}
          </>
        )}
      </div>
    </div>
  );
}
