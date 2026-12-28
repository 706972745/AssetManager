import { memo, useRef, useEffect, useState, type ReactNode } from "react";
import { motion } from "motion/react";
import type { DirNode, Source } from "../types";
import { fmtCount } from "../types";
import { Icon } from "./ui";
import { useT } from "../lib/i18n";
import { setActiveDock } from "../lib/dockHover";
import { clearSideReveal, useSideHeld, useSideReveal } from "../lib/sideReveal";

/** 侧栏行：图标 15 + 文字，与 FontManager .nav-row 同一套内距（行内 11 起、文字 35 起）。 */
const ROW_PAD = 11;
const DEPTH_STEP = 14;
/** 最多几个素材库（与 App 的 MAX_LIBS 同值；标题上的 x/3 用它）。
 *  **只算用户自己的库** —— 内置截图库不占名额（owner 2026-11-17）。 */
const MAX_LIBS = 3;

/**
 * 侧栏自己的浮层（都 portal 到 body）：指针落在里面时不算「点了侧栏外面」。
 * 和 `holdOpen`（App 传的 holdRef）同一个口径 —— 它们锚在侧栏上，
 * 收掉侧栏等于把用户正在做的事抽走。
 * （右键菜单 `.ctx-menu` **无条件**豁免，见下面的 pointerdown。）
 */
const SIDE_OVERLAYS = ".tag-edit, .tag-editor, .dlg-scrim";

/**
 * 指针离开侧栏后多久开始收起（owner 2026-11-23：「鼠标离开哪个面板就迅速消失」）。
 * 240ms 时是"先把菜单/弹层让出来"的余量，现在这个余量交给 `holdRef`，
 * 纯粹的"离开"没必要再等 —— 100ms 视觉上就等于跟着指针走（收起动画本身仍走 CSS 的 170ms）。
 */
const RAIL_LEAVE_MS = 100;

/** 切库时"选中的那个挪到最上面"的动效：略带回弹的弹簧，跟 FontManager 同一手感。 */
const LIB_SPRING = { type: "spring", stiffness: 460, damping: 36, mass: 0.7 } as const;

/* 切库三步的节拍：必须和 CSS / motion 的真实时长对齐，否则"等动画做完"是假的。
   `KIDS_MS` = `.tree-kids` 的 grid-template-rows 过渡（见 app.css）；
   `MOVE_MS` = 上面这个 spring 的落定时间（stiffness 460 / damping 36 实测约 280–320ms）。 */
const KIDS_MS = 140;
const MOVE_MS = 320;

const sleep = (ms: number) => new Promise<void>((res) => setTimeout(res, ms));

/** 路径比较口径（与后端 same_path 一致）：斜杠统一、去尾分隔符、小写。 */
function samePath(a: string, b: string) {
  const f = (p: string) => p.replace(/\//g, "\\").replace(/\\+$/, "").toLowerCase();
  return f(a) === f(b);
}

/** 展开状态持久化的 key（T14）。
 *  存**路径**而不是目录 id：重建索引后 id 会变，存 id 就会把不相干的目录
 *  张冠李戴地展开 —— 那种 bug 用户根本看不懂是怎么来的。 */
const OPEN_KEY = "am.tree.open.v1";

/** 返回 `null` = **从来没存过**（首次启动），空 Set = 用户手动全收起来了。
 *  两者必须分开：否则用户收好树，重启又被"贴心"地展开一次。 */
function loadOpenPaths(): Set<string> | null {
  try {
    const raw = localStorage.getItem(OPEN_KEY);
    if (!raw) return null;
    const arr = JSON.parse(raw);
    return Array.isArray(arr) ? new Set(arr.filter((x) => typeof x === "string")) : null;
  } catch {
    return null;
  }
}

function saveOpenPaths(paths: Set<string>) {
  try {
    localStorage.setItem(OPEN_KEY, JSON.stringify([...paths]));
  } catch {
    /* 存不进去就本次会话有效 */
  }
}

/** 当前"打开着的"那个素材库（存路径，重建索引后 id 会变）。
 *  FontManager 的字体库是同一个模型：**多个库只开一个**，其余在列表里等着切换。 */
const ACTIVE_LIB_KEY = "am.lib.active.v1";

export function loadActiveLib(): string | null {
  try {
    return localStorage.getItem(ACTIVE_LIB_KEY);
  } catch {
    return null;
  }
}

function saveActiveLib(path: string) {
  try {
    localStorage.setItem(ACTIVE_LIB_KEY, path);
  } catch {
    /* 存不进去就本次会话有效 */
  }
}

/**
 * 指针是不是落在标题栏左侧的品牌区（图标 + 应用名，右边再放宽 40px）。
 *
 * 为什么不直接 `closest(".titlebar-brand")`：那块是 `pointer-events: none`
 * （不能让品牌区抢走标题栏的拖动窗口手势），事件目标是背后的 `.titlebar`，
 * 结构上永远匹配不到。矩形每次现取：换语言、换字号、窗口宽度变化都会改它。
 */
function hitBrand(x: number, y: number): boolean {
  const el = document.querySelector(".titlebar-brand");
  if (!el) return false;
  const r = el.getBoundingClientRect();
  return y >= r.top - 4 && y <= r.bottom + 4 && x >= r.left && x <= r.right + 40;
}

/**
 * 指针是不是在「侧栏 + 它展开的面板」这块地方。
 * 滑出判定（pointermove）和「点外面就收」（pointerdown / 拖拽收尾）共用同一套口径，
 * 两条路径不能各写一份 —— 否则会出现"鼠标还在这块里，点一下却把侧栏收了"。
 *
 * 三处都算里面：
 * ① 视口左缘 10px（原始热区）；
 * ② `.tree` 子树 —— 分组 / 标签 / 快照面板都是 `.tree` 的子节点，一并算进来；
 * ③ **标题栏左边那块品牌区**（图标 + "AssetManager"）：鼠标往上飘到窗口左上角
 *    是很自然的动作，那里离素材库最近，扫过去就该把侧栏带出来。
 *    这里只能**按坐标判**：`.titlebar-brand` 是 `pointer-events: none`
 *    （不能让品牌区抢走标题栏的拖窗口手势），事件目标是它背后的 `.titlebar`，
 *    `closest('.titlebar-brand')` 永远匹配不到 —— 第一版就是这么白写的。
 */
function inRail(x: number, y: number, el: Element | null): boolean {
  if (x <= 10) return true;
  if (el && el.closest(".tree")) return true;
  return y < 60 && x < 360 && hitBrand(x, y);
}

interface Props {
  source: Source;
  selected: number | null;
  onSelect: (n: DirNode) => void;
  onDropTo: (target: DirNode) => void;
  /** 拖动一个文件夹行（源文件级）：由 App 接管为应用内拖拽，出窗才交系统 */
  onDragDir: (path: string, x: number, y: number) => void;
  onOpenLibrary: () => void;
  onTrash: () => void;
  onAbout: () => void;
  onShortcuts: () => void;
  /**
   * 「素材库」标题行的 `+` = **添加素材库**（AM-0017，owner 2026-12-16）。
   *
   * 以前这里是「在当前库里新建文件夹」（`am_mkdir`）：用户心智里标题行的 `+`
   * 是"再加一个库"，结果却在他正看的那个库里凭空多出一个空文件夹 ——
   * 两个语义都不是错的，但放在同一个按钮上必然互相误伤。现在 `+` 只做添加素材库，
   * 新建文件夹留给目录行的右键「新建文件夹」（`App.onNewSubfolder`）与命令面板。
   */
  onAddLib: () => void;
  /**
   * 把「该盯哪些目录」上报给 App（AM-0017）：**库根 + 当前展开的目录**。
   *
   * 为什么不在这里直接调 `source.watch`：`am_watch` 是**整批替换**语义，App 那边还要
   * 并上"当前选中的目录"（用户可能选中一个没展开的目录在看），两处各调一次就会互相把
   * 对方刚挂上的监听顶掉。所以清单在 App 收口成一份，只发一次。
   */
  onWatchDirs?: (paths: string[]) => void;
  refreshKey: number;
  /** 快照面板（0.12.0）：常驻在标签面板上方一行行列出快照 */
  snapshotDock?: ReactNode;
  /** 分组面板（0.2.x）：位置照 FontManager —— 底栏上方、**标签面板之上** */
  collDock?: ReactNode;
  /** 标签抽屉（默认收起、悬浮左缘展开）。侧栏只负责给它一块位置，内容与状态都在 App 里 */
  tagDock?: ReactNode;
  /**
   * 侧栏里有弹层开着（右键菜单 / 标签编辑卡 / 打标签弹窗）→ 抽屉**不许自动收起**。
   * 这些弹层都 portal 到 body，指针进菜单就不再属于 `.tree` 了。
   */
  holdOpen?: boolean;
}

function TreeImpl({
  source,
  selected,
  onSelect,
  onDropTo,
  onDragDir,
  onOpenLibrary,
  onTrash,
  onAbout,
  onShortcuts,
  onAddLib,
  onWatchDirs,
  refreshKey,
  snapshotDock,
  collDock,
  tagDock,
  holdOpen = false,
}: Props) {
  const t = useT();
  const [roots, setRoots] = useState<DirNode[]>([]);
  const [kids, setKids] = useState<Map<number, DirNode[]>>(new Map());
  /* 一次只开一个库：activePath 指的那个展开目录树，其余只留一行「切换」 */
  const [activePath, setActivePath] = useState<string | null>(loadActiveLib);
  const [open, setOpen] = useState<Set<number>>(new Set());
  /* AM-0025 F4：`restore()` 在 `refreshKey` effect 里被调用，而那个 effect 只依赖
     `[source, refreshKey]` —— 直接读 `open` 会读到第一次渲染那份旧集合。
     另存一份 ref：`open`（实际展开集）才是"哪些层要重拉"的依据。 */
  const openIdsRef = useRef<Set<number>>(new Set());
  openIdsRef.current = open;
  /* 展开的目录路径集合（持久化用）；id ↔ path 的映射靠 nodesRef 维护 */
  const openPaths = useRef<Set<string> | null>(loadOpenPaths());
  const openSet = () => {
    if (!openPaths.current) openPaths.current = new Set();
    return openPaths.current;
  };
  /** 已经拉过子列表的目录（`refreshKey` 变化时整体作废） */
  const loaded = useRef<Set<number>>(new Set());

  /* 0.4.24：侧栏默认收在视口左侧外，鼠标进左边缘 10px 才滑出来（覆盖网格，不挤压）。
     owner 2026-11-21：素材库不是每分钟都在点，但图要一直看得多。

     ⚠️ 用 document 级 pointermove 看坐标，**不能只挂 onPointerEnter/Leave**：
     侧栏滑出后会盖住那条热区，指针其实"从没进入侧栏"，离开时 leave 也不会来，
     结果就是滑出来之后再也收不回去（2026-11-21 实测踩过，自动化测试里 autoClose=false）。 */
  const [railOpen, setRailOpen] = useState(false);
  const railTimer = useRef<number | null>(null);
  /* p15：新建分类后限时强制展开（revealSideDock）与就地输入期间的按住（setSideHold）。
     reveal 让 `<aside>` 直接带 `.is-open`（不改 railOpen，到期自动回原状）；
     held 让编辑/打字时不被「指针离开左缘」自动收起。 */
  const revealDock = useSideReveal();
  const sideHeld = useSideHeld();
  const sideReveal = revealDock !== null || sideHeld;
  /* 菜单/弹层开着时**不许收**（owner 2026-11-21）：
     右键菜单是 portal 到 body 的，指针一进菜单就不在 `.tree` 里了 —— 以前 240ms 后
     整条侧栏滑走，菜单还悬在半空，"右击分组 → 去点菜单项"这个过程根本走不完。
     用 ref 而不是把监听重挂一遍：监听注册一次就够，事件里读当时的值。 */
  const holdRef = useRef(false);
  holdRef.current = holdOpen || sideReveal;
  /* 按下点：只有"按下 → 抬起之间几乎没动"才算**点击**（见 `onUp` 的 ②）。
     以前是 pointerdown 就收侧栏，于是"按住素材准备拖到分组"的那一下也被当成点击 ——
     侧栏当帧滑到屏外，而 `inRail` 的 `x > 10` 判据在侧栏出屏后**永远命中不到它**
     （`elementFromPoint` 那时命中的是网格），用户拖到左边侧栏也不会回来，
     松手就是"什么也没发生"（owner 2026-12-07 报的"素材拖不进分组/标签/快照"）。 */
  const downAt = useRef<{ x: number; y: number } | null>(null);
  useEffect(() => {
    const stopTimer = () => {
      if (railTimer.current !== null) {
        window.clearTimeout(railTimer.current);
        railTimer.current = null;
      }
    };
    /** 立刻收：侧栏滑走 + 面板清空。
     *  只动这两个 state —— 面板**自己的**展开条件里还有 pinned / 正在筛的选中项，
     *  那些是用户的决定，不在这里擅自改（见 CollDock / TagDock 的 `open`）。 */
    const closeNow = () => {
      stopTimer();
      /* p15：用户主动点侧栏外面 → 连「新建后临时展开」一起收掉，免得点了外面又弹回来 */
      clearSideReveal();
      setRailOpen(false);
      setActiveDock(null);
    };

    const onMove = (e: PointerEvent) => {
      /* 三处算"想开侧栏"的判定在 `inRail` 里（口径与 pointerdown 共用）。
         注意这里**不能只挂 onPointerEnter/Leave**：侧栏滑出后会盖住那条热区，
         指针其实"从没进入侧栏"，离开时 leave 也不会来，
         结果就是滑出来之后再也收不回去（2026-11-21 实测踩过）。 */
      if (inRail(e.clientX, e.clientY, e.target as Element | null)) {
        stopTimer();
        setRailOpen(true);
        return;
      }
      /* 菜单/弹层开着时**不许收**（owner 2026-11-21）：
         右键菜单是 portal 到 body 的，指针一进菜单就不在 `.tree` 里了，
         以前 240ms 后整条侧栏滑走、菜单还悬在半空，"右击分组 → 去点菜单项"根本走不完。 */
      if (holdRef.current) {
        stopTimer();
        return;
      }
      stopTimer();
      railTimer.current = window.setTimeout(() => {
        railTimer.current = null;
        /* 拖拽期间**不判**：面板展开/收起会让指针"离开"再"回来"，而拖着素材时鼠标是
           停住的，不产生 pointermove —— 这一刀下去会把刚展开的落点面板收走，
           表现就是"怎么也放不进去"（同 CollDock / TagDock 里那条注释）。
           拖完由下面的 pointerup 兜底，不会一直挂着。 */
        if (document.body.classList.contains("am-dragging")) return;
        setRailOpen(false);
      }, RAIL_LEAVE_MS);
    };

    /* **点侧栏外面 → 当帧就收**（owner 2026-11-23 原话：「鼠标点击其他非左边的面板的地方，
       就迅速消失」）。capture 阶段装、但 **不 preventDefault / 不 stopPropagation**：
       这里只改侧栏自己那两个 state，素材格的选中与双击、顶栏按钮、灯箱/对话框自己的开合
       都照原样走（`.tree` 是 absolute 覆盖层，它收起不会让网格重排，落点不会跑）。
       点在右键菜单上不能收：否则"右键分组 → 点菜单项"又走不完。 */
    /* 按下**只记坐标**，收不收留到抬起时判（见 `onUp` 的 ②）。
       为什么不能在这里收：拖素材到分组/标签/快照，起手那一下就是"按在侧栏外面"，
       收了之后侧栏滑到屏外，`inRail` 再也认不出它（`x > 10` 且命中的是网格），
       于是整趟拖拽期间侧栏都打不开 —— 落点根本不存在，松手自然没反应。 */
    const onDown = (e: PointerEvent) => {
      const el = e.target as Element | null;
      if (el?.closest(".ctx-menu")) return;
      if (holdRef.current && el?.closest(SIDE_OVERLAYS)) return;
      if (inRail(e.clientX, e.clientY, el)) return;
      downAt.current = { x: e.clientX, y: e.clientY };
    };

    /* 拖拽收尾：App 在 pointerup 里 clearDrag（清 `am-dragging`、清 activeDock），
       等一拍再按**落点**判一次 —— 投到面板上的不收（用户刚放下东西），
       扔到网格上的照常收（否则鼠标一停，侧栏就一直挂着）。 */
    const onUp = (e: PointerEvent) => {
      /* ① 拖拽收尾（原有逻辑）：等一拍再按**落点**判一次 —— 投到面板上的不收
         （用户刚放下东西），扔到网格上的照常收（否则鼠标一停，侧栏就一直挂着）。 */
      if (document.body.classList.contains("am-dragging")) {
        const { clientX: x, clientY: y } = e;
        downAt.current = null;
        window.setTimeout(() => {
          if (document.body.classList.contains("am-dragging")) return;
          if (inRail(x, y, document.elementFromPoint(x, y))) closeNow();
        }, 60);
        return;
      }
      /* ② 普通点击：按下 → 抬起**几乎没动**、且不在侧栏内 = 点外面，收。
         6px 阈值与 `Views.tsx` 里 `pressTile` 的起拖阈值同口径（那边超过 6px 才算拖），
         所以"拖素材"永远不会被这里误判成"点击外面"。 */
      const d = downAt.current;
      downAt.current = null;
      if (!d) return;
      if (Math.hypot(e.clientX - d.x, e.clientY - d.y) > 6) return;
      if (inRail(e.clientX, e.clientY, document.elementFromPoint(e.clientX, e.clientY))) return;
      closeNow();
    };

    document.addEventListener("pointermove", onMove, true);
    document.addEventListener("pointerdown", onDown, true);
    document.addEventListener("pointerup", onUp, true);
    return () => {
      document.removeEventListener("pointermove", onMove, true);
      document.removeEventListener("pointerdown", onDown, true);
      document.removeEventListener("pointerup", onUp, true);
      stopTimer();
    };
  }, []);

  const nodesRef = useRef<Map<number, DirNode>>(new Map());
  const [sectionOpen, setSectionOpen] = useState(true);
  const [hover, setHover] = useState<number | null>(null);
  /* 内置库（软件自己的截图目录）：不占名额、不能移除、永远在列表里 */
  const [builtin, setBuiltin] = useState<string[]>([]);

  useEffect(() => {
    void source
      .builtinRoots()
      .then(setBuiltin)
      .catch(() => setBuiltin([]));
  }, [source]);

  const isBuiltin = (p: string) => builtin.some((b) => samePath(b, p));

  /* 文件夹行也能拖（**源文件级**）：拖到别的目录 = 移动这个文件夹，
     拖到资源管理器 / PS = 把这个文件夹拷出去（系统拖放的 COPY 语义）。
     按下先记坐标，移动超过 6px 才起拖 —— 否则单击选目录会被当成拖动。 */
  const dirPress = useRef<{ path: string; x: number; y: number } | null>(null);
  const dirFired = useRef(false);
  const dirFiredTimer = useRef(0);

  const pressDir = (path: string, e: React.MouseEvent) => {
    if (e.button !== 0) return;
    dirPress.current = { path, x: e.clientX, y: e.clientY };
  };

  /** 拖动之后浏览器还会补一个 click（= 切到那个目录）：吃掉它，
      否则「把文件夹拖出去」会顺手把左侧选中的目录换掉。 */
  const eatClickAfterDrag = () => dirFired.current;

  useEffect(() => {
    const move = (e: MouseEvent) => {
      const p = dirPress.current;
      if (!p || e.buttons !== 1) return;
      if (Math.hypot(e.clientX - p.x, e.clientY - p.y) < 6) return;
      dirPress.current = null;
      dirFired.current = true;
      if (dirFiredTimer.current) window.clearTimeout(dirFiredTimer.current);
      dirFiredTimer.current = window.setTimeout(() => {
        dirFired.current = false;
      }, 400);
      onDragDir(p.path, e.clientX, e.clientY);
    };
    const up = () => {
      dirPress.current = null;
    };
    window.addEventListener("mousemove", move);
    window.addEventListener("mouseup", up);
    window.addEventListener("blur", up);
    return () => {
      window.removeEventListener("mousemove", move);
      window.removeEventListener("mouseup", up);
      window.removeEventListener("blur", up);
      if (dirFiredTimer.current) window.clearTimeout(dirFiredTimer.current);
    };
  }, [onDragDir]);

  const remember = (list: DirNode[]) => {
    for (const n of list) nodesRef.current.set(n.id, n);
  };

  /** 按持久化的路径把树恢复出来：逐层 load，最多 6 层（再深就让用户自己点）。
   *
   *  AM-0025 F4：**`refreshKey` 触发的刷新必须按 `open`（实际展开集）重拉 kids**。
   *  以前只沿 `openPaths` 命中的路径链拉，且 `openPaths === null` / `want.size === 0`
   *  两处早退不拉任何 kids —— 多库环境下 `openPaths` 起始就是空集，于是
   *  **DB 里已摘掉的行在界面上不动**（owner 2026-12-17 截图 2 那三条 0 项行）。
   *  `openPaths` 从此只负责"哪些层保持展开"，不再决定"拉不拉"。
   *  `setKids` 无条件覆盖：被外部删掉的行随之消失，新出现的行也随之出现（AC-25-11）。 */
  const restore = async (roots: DirNode[]) => {
    if (openPaths.current === null) {
      // 首次启动：只有一个库就顺手展开，别让用户对着一个折叠箭头猜
      if (roots.length === 1) {
        setOpen(new Set([roots[0].id]));
        openPaths.current = new Set([roots[0].path]);
        saveOpenPaths(openPaths.current);
      } else {
        openPaths.current = new Set();
      }
    }
    const want = openPaths.current ?? new Set<string>();
    const openIds = openIdsRef.current;
    const next = new Set<number>();
    /* 走到的路径才算数 —— 走不到的（被外部删了 / 移走了）从持久化里清掉 */
    let level: DirNode[] = roots.filter((r) => openIds.has(r.id) || want.has(r.path));
    for (const n of level) next.add(n.id);
    for (let depth = 0; depth < 6 && level.length; depth++) {
      const kidsList = await Promise.all(level.map((n) => source.children(n.id).catch(() => [])));
      const merged = new Map<number, DirNode[]>();
      level.forEach((n, i) => merged.set(n.id, kidsList[i]));
      setKids((m) => {
        const nm = new Map(m);
        /* ★ 无条件覆盖（不是 merge）：被删的目录行必须从 kids 里消失 */
        for (const [k, v] of merged) nm.set(k, v);
        return nm;
      });
      const flat = kidsList.flat();
      remember(flat);
      /* 恢复树时已经拉过这些层的子列表 → 记下来，免得用户点开时再拉一遍 */
      for (const n of level) loaded.current.add(n.id);
      /* 下一层 = 当前展开集里的子节点（`open` 里有 id 的就继续往下拉） */
      level = flat.filter((c) => openIds.has(c.id) || want.has(c.path));
      for (const n of level) next.add(n.id);
    }
    /* 可达的展开层写回持久化（走不到的路径自然被清掉，与原逻辑一致） */
    const found = new Set<string>();
    for (const n of nodesRef.current.values()) if (next.has(n.id)) found.add(n.path);
    if (found.size !== want.size) {
      openPaths.current = found;
      saveOpenPaths(found);
    }
    setOpen(next);
  };

  useEffect(() => {
    /* 每次外部刷新（新建/删除文件夹、扫描完、移动完）都把"这层拉过了"的记号清掉，
       否则 `load()` 看到 kids 里有缓存就直接返回 —— 新建的文件夹永远不出现
       （owner 2026-11-19：「软件里新建的文件夹，软件里看不到」）。 */
    loaded.current.clear();
    void source.roots().then((r) => {
      // 库根可能变了（重建索引 / 加删库），把已经不存在的路径丢掉，
      // 否则 localStorage 里会越攒越多死路径
      setRoots(r);
      remember(r);
      void restore(r);
    });
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [source, refreshKey]);

  /* 把「该盯哪些目录」上报给 App（AM-0017）：**所有库根 + 当前展开的目录**。
     为什么要把展开目录也算上：外部删文件夹时 notify 报的是**变化所在的那一层**，
     只盯当前选中目录的话，用户在库根删掉一个文件夹、而当时选中的是某个子目录 ——
     事件根本不会来（这是 owner 报"删了不刷新"的直接原因之一）。
     仍然**不递归全库**：只挂根 + 展开的那几十个，跟 T06 的口径一致。
     `open` / `roots` 都是 state，变了就重算；用拼接后的字符串当依赖（数组每次都是新引用）。 */
  const watchPaths: string[] = [...roots.map((r) => r.path)];
  for (const id of open) {
    const n = nodesRef.current.get(id);
    if (n) watchPaths.push(n.path);
  }
  const watchSig = watchPaths.join("\n");
  useEffect(() => {
    onWatchDirs?.(watchPaths);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [watchSig]);

  const load = async (id: number, force = false) => {
    if (!force && loaded.current.has(id)) return;
    loaded.current.add(id);
    const ch = await source.children(id);
    remember(ch);
    setKids((m) => new Map(m).set(id, ch));
  };

  const toggle = async (n: DirNode) => {
    const next = new Set(open);
    const paths = openSet();
    if (next.has(n.id)) {
      next.delete(n.id);
      paths.delete(n.path);
    } else {
      next.add(n.id);
      paths.add(n.path);
      await load(n.id);
    }
    setOpen(next);
    saveOpenPaths(paths);
  };

  /* 点了某个目录但它是折叠的？展开它（用户预期"我点了就该看到里面"）。
     注意不改 openPaths —— 这是被动展开，用户没做过"展开"的决定。 */
  const selectNode = (n: DirNode) => {
    onSelect(n);
  };

  /* 当前库：存的路径还在就认它；被移除/换盘了就退回第一个库 */
  /* **截图（内置）单独一段**（owner 2026-11-17：和快照一样，不是素材库的一行）：
     它不参与"一次只开一个"的切库，也不占名额，所以先把两类库拆开。 */
  const shotRoot = roots.find((r) => isBuiltin(r.path)) ?? null;
  const userRoots = roots.filter((r) => !isBuiltin(r.path));
  const [shotOpen, setShotOpen] = useState(true);

  const activeRoot = userRoots.find((r) => r.path === activePath) ?? userRoots[0] ?? null;

  /** 从某个节点往上找到它所属的库根（nodesRef 只存已加载的节点，够用） */
  const rootOf = (id: number): DirNode | null => {
    let cur: DirNode | undefined = nodesRef.current.get(id);
    const seen = new Set<number>();
    while (cur && cur.parentId !== null && !seen.has(cur.id)) {
      seen.add(cur.id);
      cur = nodesRef.current.get(cur.parentId);
    }
    return cur ?? null;
  };

  /* 选中项落在别的库里（右键移除库、外部跳转、快照激活）→ 那个库自动变成"开着的" */
  useEffect(() => {
    if (selected == null) return;
    const r = rootOf(selected);
    /* 内置截图库不是"打开着的素材库"，别把 activePath 改到它头上 */
    if (r && !isBuiltin(r.path) && r.path !== activeRoot?.path) {
      setActivePath(r.path);
      saveActiveLib(r.path);
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [selected, roots]);

  /** 切库 = 三步**排队**（owner 2026-11-19：以前"点击后的动画太乱"）。
   *
   *  ① 先把当下这个库收起来（子树 0fr，140ms）
   *  ② 再把点中的库挪到最上面（`layout="position"` 的 FLIP 位移动画）
   *  ③ 最后展开它（子树 1fr，140ms）
   *
   *  为什么必须串行：这三件事落在**同一个 `.lib-block`** 上 ——
   *  收起/展开是 `grid-template-rows` 过渡，挪位是 transform 的 FLIP，
   *  而且两行的内容同时要换（当前库行带箭头、普通行带「切换」）。
   *  三步一起发的话，高度、位移、内容三个动画互相拉扯，位移的起点还在变，
   *  看上去就是"一顿乱跳"。等前一步真做完（`sleep` 对齐 CSS 时长）再走下一步。
   */
  const switchToken = useRef(0);
  const switchLib = async (r: DirNode) => {
    const prev = activeRoot;
    /* 点的是已经开着的库：没有"收起 / 挪上去"可做，只保证它是展开的 */
    if (prev && samePath(prev.path, r.path)) {
      if (!open.has(r.id)) {
        await load(r.id);
        setOpen((c) => new Set(c).add(r.id));
      }
      onSelect(r);
      return;
    }

    /* 连点保护：每次切库领一个号，await 回来发现号变了就说明用户又点了别的库，
       本次链路就地放弃 —— 否则两条链会各收各的、各展各的。 */
    const my = ++switchToken.current;
    const alive = () => switchToken.current === my;

    /* ① 收起当下这个库（只关子树；`activePath` 不动，所以它还留在第一行） */
    if (prev && open.has(prev.id)) {
      setOpen((c) => {
        const n = new Set(c);
        n.delete(prev.id);
        return n;
      });
      const paths = openSet();
      paths.delete(prev.path);
      saveOpenPaths(paths);
      await sleep(KIDS_MS);
      if (!alive()) return;
    }

    /* ② 改 activePath：排序函数（`orderedRoots`）立刻把它排到第一，motion 做位移 */
    setActivePath(r.path);
    saveActiveLib(r.path);
    /* 列表内容这时候就换（用户点库的主目的），不必等位移动画跑完 */
    onSelect(r);
    await sleep(MOVE_MS);
    if (!alive()) return;

    /* ③ 展开目标库（`load` 内部按 `loaded` 去重，重复调用不会重复发请求） */
    await load(r.id);
    if (!alive()) return;
    setOpen((c) => new Set(c).add(r.id));
    const paths2 = openSet();
    paths2.add(r.path);
    saveOpenPaths(paths2);
  };

  /** 内置库小标：一眼看出"这行不是你加的" */
  const builtinChip = (bi: boolean, active: boolean) =>
    bi ? (
      <span
        className={`lib-builtin${active ? " on" : ""}`}
        title={t("tree.builtin_tip")}
      >
        {t("tree.builtin_chip")}
      </span>
    ) : null;

  /** 非当前库：一行「图标 + 名字 + 数量 + 切换」，点整行就切过去 */
  const libRow = (r: DirNode) => {
    const bi = isBuiltin(r.path);
    return (
      <div
        key={r.id}
        className="tree-row lib-row"
        data-dir-path={r.path}
        data-dir-name={r.name}
        data-dir-root="1"
        /* 内置库：右键菜单靠它不给「从素材库移除」 */
        data-dir-builtin={bi ? "1" : undefined}
        style={{ paddingLeft: ROW_PAD }}
        onMouseDown={(e) => pressDir(r.path, e)}
        onClick={() => {
          if (eatClickAfterDrag()) return;
          void switchLib(r);
        }}
        title={`${r.path}\n${t("tree.switch_to_lib")}${
          bi ? `\n${t("tree.builtin_note")}` : ""
        }`}
      >
        <span className="nav-icon lib-off">
          <Icon name="folder" size={15} stroke={1.5} />
        </span>
        {/* 内置库显示成「截图」：目录名 screenshots 是英文，用户看不出这是软件自己的 */}
        <span className="tree-name lib-off">{bi ? t("tree.screenshots") : r.name}</span>
        {builtinChip(bi, false)}
        <span className="tree-count">{fmtCount(r.assetCnt)}</span>
        <span className="lib-switch">{t("tree.switch")}</span>
      </div>
    );
  };

  /** 一行目录（**只画自己这一行**；子目录由 row / libBlock 铺） */
  const rowSelf = (n: DirNode, depth: number) => {
    const isOpen = open.has(n.id);
    const bi = n.parentId === null && isBuiltin(n.path);
    return (
      <div
        className={`tree-row ${selected === n.id ? "sel" : ""} ${hover === n.id ? "drop-hover" : ""}`}
        data-dir-path={n.path}
        data-dir-name={n.name}
        /* 库根标记：右键菜单靠它决定要不要给「从素材库移除」（子目录没有这一项） */
        data-dir-root={n.parentId === null ? "1" : undefined}
        data-dir-builtin={bi ? "1" : undefined}
        style={{ paddingLeft: ROW_PAD + depth * DEPTH_STEP }}
        onMouseDown={(e) => pressDir(n.path, e)}
        onClick={() => {
          if (eatClickAfterDrag()) return;
          selectNode(n);
        }}
        onDragOver={(e) => {
          e.preventDefault();
          setHover(n.id);
        }}
        onDragLeave={() => setHover(null)}
        onDrop={(e) => {
          e.preventDefault();
          setHover(null);
          // 只认「应用内拖动」这个自定义类型：从资源管理器拖进来的文件
          // 不该把当前选中的素材搬走（那是两个完全不同的意图）
          if (!e.dataTransfer.types.includes("application/x-am-assets")) return;
          onDropTo(n);
        }}
        title={n.path}
      >
        {/* 箭头压在左内距里（绝对定位），这样图标/文字与参照物同一列 */}
        <span
          className={`tree-caret ${isOpen ? "open" : ""}`}
          style={{
            left: depth * DEPTH_STEP,
            visibility: n.hasChildren ? "visible" : "hidden",
          }}
          onClick={(e) => {
            e.stopPropagation();
            if (n.hasChildren) void toggle(n);
          }}
        >
          <Icon name="chevron" size={10} stroke={2} />
        </span>
        <span className="nav-icon">
          <Icon name="folder" size={15} stroke={1.5} />
        </span>
        <span className="tree-name">{bi ? t("tree.screenshots") : n.name}</span>
        {builtinChip(bi, true)}
        <span className="tree-count">{fmtCount(n.assetCnt)}</span>
      </div>
    );
  };

  const row = (n: DirNode, depth: number) => {
    const isOpen = open.has(n.id);
    const list = kids.get(n.id);
    return (
      <div key={n.id}>
        {rowSelf(n, depth)}
        <div className={`tree-kids ${isOpen ? "open" : ""}`}>
          <div className="tree-kids-in">{list?.map((c) => row(c, depth + 1))}</div>
        </div>
      </div>
    );
  };

  /** 一个库 = 一块（行 + 它展开的子树）。
   *
   * 为什么要按「块」包一层 `motion.div layout`：owner 2026-11-17 要求
   * **切到哪个库，哪个库就挪到最上面，并且要有移动上去的动画**。
   * 用 motion 的 layout 动画，顺序一变浏览器就做 FLIP 位移 ——
   * 手写 transform 得自己测前后位置、还要跟着子树高度变化走，容易抖。 */
  const libBlock = (r: DirNode) => {
    const isActive = r.path === activeRoot?.path;
    return (
      <motion.div
        key={r.path}
        /* `layout="position"` 而不是 `layout`：切库时只做**位移**动画（需求就是"挪到最上面"），
           不参与尺寸动画 —— 展开/收起子树时高度变化不再触发 FLIP 测量与缩放，
           那正是"展开的时候一顿一顿"的来源（owner 2026-11-19）。 */
        layout="position"
        transition={LIB_SPRING}
        className="lib-block"
        style={{ position: "relative" }}
      >
        {isActive ? rowSelf(r, 0) : libRow(r)}
        <div className={`tree-kids ${isActive && open.has(r.id) ? "open" : ""}`}>
          <div className="tree-kids-in">{kids.get(r.id)?.map((c) => row(c, 1))}</div>
        </div>
      </motion.div>
    );
  };

  /* 顺序：**当前库永远第一**，其余按加入次序排队。切库时这一行会滑到顶上。 */
  const orderedRoots = (() => {
    const act = userRoots.find((r) => r.path === activeRoot?.path);
    if (!act) return userRoots;
    return [act, ...userRoots.filter((r) => r.id !== act.id)];
  })();

  /* 名额只数用户自己的库：内置截图库一直存在，算进去等于只剩 2 个位置 */
  const userLibCount = userRoots.length;

  return (
      <aside className={`tree ${railOpen || sideReveal ? "is-open" : ""}`}>
      <div className="tree-scroll">
        <div className="tree-section">
          <div className="tree-heading-row">
            <span
              className={`caret ${sectionOpen ? "" : "closed"}`}
              onClick={() => setSectionOpen((v) => !v)}
              style={{ cursor: "default" }}
            >
              <Icon name="chevron" size={10} stroke={2} className="rot90" />
            </span>
            <span className="grow">{t("tree.libraries")}</span>
            {/* 多库上限（最多 3 个）写在标题上：用户不用点开菜单就知道还能加几个。
                **内置截图库不计入** —— 否则三个自己的库只能挂两个。 */}
            <span
              className="lib-quota mono"
              title={t("tree.lib_quota_tip", { used: userLibCount, max: MAX_LIBS })}
            >
              {userLibCount}/{MAX_LIBS}
            </span>
            {/* AM-0017：标题行的 `+` = **添加素材库**（原生选文件夹 → 建索引登记）。
                以前它是"在当前库里新建文件夹"，和这个按钮的用户预期正好相反 ——
                点一下会在正看的库里凭空多出一个空文件夹。新建文件夹改由目录行右键
                「新建文件夹」（`App.onNewSubfolder`）与命令面板承担，能力一点没少。 */}
            <button
              className="side-add"
              title={t("lib.addTip")}
              aria-label={t("app.cmd.add_lib")}
              onClick={(e) => {
                e.stopPropagation();
                onAddLib();
              }}
            >
              <Icon name="plus" size={12} stroke={1.8} />
            </button>
          </div>
          {sectionOpen && orderedRoots.map(libBlock)}
        </div>

        {/* 截图（内置）：**单独一段**，和「快照」并列，不是素材库里的一行
            （owner 2026-11-17 原话：「截图哪个单独一个，和快照一样」）。
            它不占那 3 个名额、也不能移除 —— 混在素材库里就会被当成"用户第 3 个库"，
            用户再加自己的库时莫名其妙被顶掉。 */}
        {shotRoot && (
          <div className="tree-section">
            <div
              className={`tree-heading-row shot-head ${selected === shotRoot.id ? "sel" : ""}`}
              data-dir-path={shotRoot.path}
              data-dir-name={shotRoot.name}
              data-dir-root="1"
              data-dir-builtin="1"
              title={`${shotRoot.path}\n${t("tree.shot_dir_tip")}`}
              onMouseDown={(e) => pressDir(shotRoot.path, e)}
              onClick={() => {
                if (eatClickAfterDrag()) return;
                /* 点段头 = 打开这个库：展开子目录 + 列表切到它（和点一行目录同一个结果） */
                void (async () => {
                  if (!open.has(shotRoot.id)) {
                    await load(shotRoot.id);
                    setOpen(new Set(open).add(shotRoot.id));
                  }
                  onSelect(shotRoot);
                })();
              }}
            >
              {/* 前面的箭头**换成**图片图标（不是额外再加一个）：相机留给快照段，
                  这一段是软件截图落在磁盘上的目录。图标本身承担折叠开关。 */}
              <span
                className={`caret shot-caret ${shotOpen ? "" : "closed"}`}
                onClick={(e) => {
                  e.stopPropagation();
                  setShotOpen((v) => !v);
                }}
                title={shotOpen ? t("tree.collapse") : t("tree.expand")}
              >
                <Icon name="image" size={15} stroke={1.5} />
              </span>
              <span className="grow">{t("tree.screenshots")}</span>
              {/* AM081-512：这一段就是内置库（`screenshots`），必须和 `libRow()` 一样带
                  「内置」小标 —— 复用同一个 `builtinChip()`，不另写一份样式。 */}
              {builtinChip(isBuiltin(shotRoot.path), false)}
              <span className="tree-count">{fmtCount(shotRoot.assetCnt)}</span>
            </div>
            {shotOpen && kids.get(shotRoot.id)?.map((c) => row(c, 0))}
          </div>
        )}

        {/* 快照段 = 本滚动区里的第二个 section，紧跟「素材库」这一段（照 FontManager：
            `.sidebar-scroll` 里放 browse + snapshots 两段）。
            **不能**放到滚动区外面：`.tree-scroll` 是 flex:1，放到外面会被推到侧栏底部，
            看着就像「标签」上方多出来的一块底栏（owner 2026-11-17 指出过一次）。 */}
        {snapshotDock}
      </div>

      {collDock}
      {tagDock}

      {/* 底栏固定四行（照 FontManager：打开库 / 回收站 / 关于 / 快捷键） */}
      <div className="tree-foot">
        <div
          className="tree-row"
          onClick={onOpenLibrary}
          /* AM081-515：德语标签比栏宽长，`.tree-name` 会截断 —— `title` 里给全文（两行：
             标签本身 + 原说明），悬停就能读全。不改语言值、不改 CSS。 */
          title={`${t("tree.reveal_lib")}\n${t("tree.reveal_lib_tip")}`}
        >
          <span className="nav-icon">
            <Icon name="reveal" size={15} stroke={1.5} />
          </span>
          <span className="tree-name">{t("tree.reveal_lib")}</span>
        </div>
        <div className="tree-row" data-drop-trash="" onClick={onTrash} title={t("tree.trash_tip")}>
          <span className="nav-icon">
            <Icon name="trash" size={15} stroke={1.5} />
          </span>
          <span className="tree-name">{t("tree.trash")}</span>
        </div>
        <div className="tree-row" onClick={onAbout} title={t("tree.about")}>
          <span className="nav-icon">
            <Icon name="info" size={15} stroke={1.5} />
          </span>
          <span className="tree-name">{t("tree.about")}</span>
        </div>
        <div className="tree-row" onClick={onShortcuts} title={t("tree.shortcuts_tip")}>
          <span className="nav-icon">
            <Icon name="keyboard" size={15} stroke={1.5} />
          </span>
          <span className="tree-name">{t("tree.shortcuts")}</span>
          {/* 照 FontManager 的 `<kbd class="kbd nav-kbd">?</kbd>`：语义是键帽，不是按钮 */}
          <kbd className="side-kbd">?</kbd>
        </div>
      </div>
      </aside>
  );
}

/* memo 边界：选中 / 筛选 / 列表变化时侧栏不需要重渲（重渲的是网格）。
   props 的稳定化在 App 里（回调用 `useEvent`、三块面板用 `useMemo`）；
   这里只做浅比较。别改回 `export function`，那会悄悄把优化丢掉。 */
export const Tree = memo(TreeImpl);
