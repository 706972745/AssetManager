import type {
  Asset,
  DirNode,
  ItemState,
  Query,
  ShelfItem,
  ShelfRow,
  ShelfTagTree,
  Source,
} from "../types";
import { t } from "../lib/i18n";

/** 浏览器预览用的假数据源：形状与桌面端一致，方便 UI 单独开发。 */

/** 便签发号器（真机是 SQLite 自增，这里只需要"每次都不同且 > 0"） */
let mockNid = 0;

const FOLDERS = [
  "素材库",
  "素材库/石材贴图",
  "素材库/木材与织物",
  "素材库/金属与玻璃",
  "素材库/灯光与影棚",
  "素材库/旧项目",
  "素材库/旧项目/2024 归档",
  "素材库/待整理",
];

const EXT_POOL = [
  ["png", 0],
  ["jpg", 0],
  ["webp", 0],
  ["tga", 0],
  ["exr", 0],
  ["psd", 0],
  ["blend", 3],
  ["glb", 3],
  ["mp4", 1],
  ["pdf", 4],
] as const;

const ASPECTS: [number, number][] = [
  [16, 9],
  [4, 3],
  [1, 1],
  [3, 4],
  [9, 16],
  [2, 1],
  [5, 4],
];

const STEMS = [
  "石材贴图",
  "木纹板",
  "拉丝金属",
  "水泥墙",
  "布料",
  "皮革",
  "砖块",
  "玻璃幕墙",
  "沙地",
  "苔藓",
  "锈蚀",
  "瓷砖",
  "天空 HDRI",
  "影棚灯光",
  "展台",
  "海报草稿",
];

/** 确定性伪随机，保证刷新后布局一致。 */
function rnd(seed: number) {
  let s = seed >>> 0;
  return () => {
    s = (s * 1664525 + 1013904223) >>> 0;
    return s / 4294967296;
  };
}

function buildTree(): { nodes: DirNode[]; pathToId: Map<string, number> } {
  const pathToId = new Map<string, number>();
  const nodes: DirNode[] = [];
  FOLDERS.forEach((p, i) => {
    const id = i + 1;
    pathToId.set(p, id);
    const name = p.split("/").pop()!;
    const parentPath = p.includes("/") ? p.slice(0, p.lastIndexOf("/")) : null;
    nodes.push({
      id,
      path: p,
      name,
      parentId: parentPath ? pathToId.get(parentPath)! : null,
      childCnt: 0,
      assetCnt: 0,
      hasChildren: false,
    });
  });
  for (const n of nodes) {
    n.childCnt = nodes.filter((x) => x.parentId === n.id).length;
    n.hasChildren = n.childCnt > 0;
  }
  return { nodes, pathToId };
}

function buildAssets(nodes: DirNode[], pathToId: Map<string, number>): Asset[] {
  const r = rnd(20261115);
  const out: Asset[] = [];
  const now = Math.floor(Date.now() / 1000);
  for (let i = 0; i < 2600; i++) {
    const folder = FOLDERS[Math.floor(r() * FOLDERS.length)];
    const dirId = pathToId.get(folder)!;
    const [ext, kind] = EXT_POOL[Math.floor(r() * EXT_POOL.length)];
    const [aw, ah] = ASPECTS[Math.floor(r() * ASPECTS.length)];
    const scale = 200 + Math.floor(r() * 1800);
    const stem = STEMS[Math.floor(r() * STEMS.length)];
    const hasDim = ext !== "pdf";
    out.push({
      id: i + 1,
      dirId,
      name: `${stem}_${String(i + 1).padStart(4, "0")}.${ext}`,
      ext,
      kind,
      size: Math.floor(80 * 1024 + r() * 9 * 1024 * 1024),
      mtime: now - Math.floor(r() * 60 * 86400),
      // 假数据给一个"入库时间"：比 mtime 稍晚一点，界面上的「添加日期」才说得通
      addedAt: now - Math.floor(r() * 30 * 86400),
      width: hasDim ? Math.round(scale * (aw / Math.max(aw, ah))) : null,
      height: hasDim ? Math.round(scale * (ah / Math.max(aw, ah))) : null,
      thumbState: 0,
      quality: 1,
      path: `D:/${folder}/${stem}_${String(i + 1).padStart(4, "0")}.${ext}`,
      rating: i % 7 === 0 ? 4 : 0,
      note: "",
      sourceUrl: "",
      // 浏览器里调界面用的假数据：色板按图片 id 生成几个稳定的色值（真机由 Rust 算）
      palette: kind === 0 ? ["c8503c", "2f6f8f", "e0d6c2", "1b1b18"].join(",") : "",
      color: kind === 0 ? ["red", "blue", "amber", "gray"][i % 4] : "",
    });
  }
  for (const n of nodes) {
    n.assetCnt = out.filter((a) => a.dirId === n.id).length;
  }
  return out;
}

const tree = buildTree();
let assets = buildAssets(tree.nodes, tree.pathToId);

/* ============================================================================
   0.8 分类 mock：**三件事必须真做**，否则前端占位 / 游标逻辑在浏览器里永远测不到
   （施工图 §7.3.3）：
     ① 3 个假库（A / B / 内置）；② 成员 gid 高位不同（跨库）；③ `?mock=missing`
     把 5 条成员分别标成 libGone / rowGone / fileGone；
   另外 `shelfItemsPage` 必须**真按 cursor+limit 切片**（不许每次返回全量）。
   ============================================================================ */
const MOCK_LIBS = [
  { id: 1, root: "D:\\素材库A" },
  { id: 2, root: "E:\\素材库B" },
  { id: 3, root: "<内置>\\screenshots" },
];
const mockGid = (lib: number, local: number) => lib * 1099511627776 + local;
const mockLocal = (gid: number) => Math.floor(gid % 1099511627776);
const mockLibOf = (gid: number) => Math.floor(gid / 1099511627776);

/** `?mock=missing`：把最后 5 条成员标成占位（三类原因各不同） */
const MOCK_MISSING =
  typeof location !== "undefined" &&
  new URLSearchParams(location.search).get("mock") === "missing";

/** 一条成员（内存版，字段与后端 `ShelfItem` 对齐） */
type MockItem = ShelfItem;

let mockShelfSeq = 20;
let mockShelfIdSeq = 20;
const mockShelves: ShelfRow[] = [];
const mockShelfItems = new Map<number, MockItem[]>();

function mkShelf(
  id: number,
  kind: ShelfRow["kind"],
  name: string,
  opts: Partial<ShelfRow> = {},
): ShelfRow {
  const now = Math.floor(Date.now() / 1000);
  const row: ShelfRow = {
    id,
    kind,
    name,
    color: null,
    grp: null,
    ruleJson: null,
    sort: id,
    createdAt: now - 86400,
    updatedAt: now,
    itemCnt: 0,
    liveCnt: 0,
    ruleCnt: null,
    cntAt: now,
    ...opts,
  };
  mockShelves.push(row);
  return row;
}

/** 从演示素材里挑一批，按库分散（跨库成员），带三种占位 */
function seedItems(shelfId: number, take: number, offset = 0): void {
  const rows: MockItem[] = [];
  for (let i = 0; i < take; i++) {
    const a = assets[(offset + i) % assets.length];
    // 让成员跨库：按序号轮换 1/2/3 三个库号，gid 高位因此不同
    const lib = MOCK_LIBS[i % MOCK_LIBS.length].id;
    rows.push({
      gid: mockGid(lib, a.id),
      seq: mockShelfSeq++,
      addedAt: Math.floor(Date.now() / 1000) - i,
      state: "live",
      name: a.name,
      ext: a.ext,
      size: a.size,
      dirPath: a.path.slice(0, a.path.lastIndexOf("/")),
      relDir: a.path.slice(0, a.path.lastIndexOf("/")),
      w: a.width,
      h: a.height,
      mtime: a.mtime,
      hash: "ab" + String(a.id).padStart(6, "0"),
    });
  }
  mockShelfItems.set(shelfId, rows);
  const sh = mockShelves.find((s) => s.id === shelfId);
  if (sh) {
    sh.itemCnt = rows.length;
    sh.liveCnt = rows.length;
  }
}

/* 四块分类（分类内分视觉三区：分组 / 快照 / 标签（含规则）） */
const sGroup = mkShelf(1, "group", "精选", { color: "teal" });
mkShelf(2, "group", "待处理", { color: "amber" });
const sSnap = mkShelf(3, "snap", "初选", { color: "violet" });
const sTagA = mkShelf(4, "tag", "风景", { grp: 1, color: "teal" });
mkShelf(5, "tag", "人物", { grp: 1, color: "amber" });
mkShelf(6, "tag", "未分组标签", { color: null });
const sRule = mkShelf(7, "rule", "psd 草稿", {
  grp: 1,
  ruleJson: JSON.stringify({ dir: "", ext: ["psd"], kind: [0], sizeMin: 0, sizeMax: 0, pxMin: 0, pxMax: 0, needDims: false }),
  ruleCnt: 42,
});
mkShelf(8, "snap", "旧项目归档", { color: null });

seedItems(sGroup.id, 120, 0);
seedItems(sSnap.id, 64, 30);
seedItems(sTagA.id, 240, 60);

/* `?mock=missing`：把「精选」最后 5 条改成占位（2 libGone / 2 rowGone / 1 fileGone） */
if (MOCK_MISSING) {
  const rows = mockShelfItems.get(sGroup.id) ?? [];
  const tail = rows.slice(-5);
  const kinds: ItemState[] = ["libGone", "libGone", "rowGone", "rowGone", "fileGone"];
  tail.forEach((it, i) => {
    it.state = kinds[i];
    if (it.state === "libGone") {
      // 库真的不在：把 gid 高位指到一个不存在的库号，并且拿不到 dirPath
      it.gid = mockGid(9, mockLocal(it.gid!));
      it.dirPath = "";
      it.relDir = "";
    } else if (it.state === "rowGone") {
      it.dirPath = "";
      it.relDir = "";
    }
  });
  if (sGroup.liveCnt !== null) sGroup.liveCnt = sGroup.itemCnt - 5;
}

/** 按 kind 组装标签树（分组 + 未分组，一次给全） */
function buildMockTagTree(): ShelfTagTree {
  const groups = [
    { id: 1, name: "常用", color: "teal" as string | null, sort: 0 },
  ];
  const leavesOf = (kind: ShelfRow["kind"]) =>
    mockShelves
      .filter((s) => s.kind === kind)
      .map((s) => ({
        id: s.id,
        kind: s.kind,
        name: s.name,
        color: s.color,
        itemCnt: s.itemCnt,
        sort: s.sort,
        /* 与后端 `TagLeaf.shown_cnt` 同口径（AM081-534：前端读 shownCnt） */
        shownCnt: s.kind === "rule" ? s.ruleCnt : s.liveCnt,
        missingCnt: null,
        cntAt: s.cntAt,
      }));
  const tagLeaves = [...leavesOf("tag"), ...leavesOf("rule")];
  const nodes = groups.map((g) => ({
    ...g,
    shelves: tagLeaves.filter((l) => mockShelves.find((s) => s.id === l.id)?.grp === g.id),
  }));
  const ungrouped = tagLeaves.filter((l) => mockShelves.find((s) => s.id === l.id)?.grp == null);
  return { groups: nodes, ungrouped, total: tagLeaves.length };
}

function shelfRowById(id: number): ShelfRow {
  const r = mockShelves.find((s) => s.id === id);
  if (!r) throw new Error("这个分类已经不在了");
  return r;
}

function addMembers(id: number, gids: number[]): { inserted: number; existed: number; dropped: number; shelf: ShelfRow } {
  const sh = shelfRowById(id);
  if (sh.kind === "rule") throw new Error("自动标签不接受手工成员");
  const rows = mockShelfItems.get(id) ?? [];
  let inserted = 0;
  let existed = 0;
  let dropped = 0;
  for (const gid of gids) {
    if (mockLibOf(gid) !== 1 && mockLibOf(gid) !== 2 && mockLibOf(gid) !== 3) {
      dropped++;
      continue;
    }
    if (rows.some((r) => r.gid === gid)) {
      existed++;
      continue;
    }
    const a = assets.find((x) => x.id === mockLocal(gid));
    rows.push({
      gid,
      seq: mockShelfSeq++,
      addedAt: Math.floor(Date.now() / 1000),
      state: "live",
      name: a?.name ?? "素材不存在",
      ext: a?.ext ?? "",
      size: a?.size ?? 0,
      dirPath: a?.path.slice(0, a.path.lastIndexOf("/")) ?? "",
      relDir: a?.path.slice(0, a.path.lastIndexOf("/")) ?? "",
      w: a?.width ?? null,
      h: a?.height ?? null,
      mtime: a?.mtime ?? 0,
      hash: a ? "ab" + String(a.id).padStart(6, "0") : null,
    });
    inserted++;
  }
  mockShelfItems.set(id, rows);
  sh.itemCnt = rows.length;
  sh.liveCnt = (sh.liveCnt ?? 0) + inserted;
  sh.updatedAt = Math.floor(Date.now() / 1000);
  return { inserted, existed, dropped, shelf: sh };
}

let mockGroupSeq = 1;

function svgThumb(a: Asset, px: number): string {
  const w = a.width ?? 1200;
  const h = a.height ?? 900;
  const hue = (a.id * 37) % 360;
  const hue2 = (hue + 40) % 360;
  // 防御：调用方可能只传了 `{id, mtime}`（`ShelfView` 的 LiveTile 曾经这样），
  // 直接 `.replace` 会 TypeError 并带崩整棵树。缺名字就退化成占位文字。
  const label = String(a.name || "素材").replace(/\.[^.]+$/, "");
  const fs = Math.max(14, Math.round(px / 14));
  const svg =
    `<svg xmlns="http://www.w3.org/2000/svg" width="${w}" height="${h}" viewBox="0 0 ${w} ${h}">` +
    `<defs><linearGradient id="g" x1="0" y1="0" x2="1" y2="1">` +
    `<stop offset="0" stop-color="hsl(${hue} 34% 62%)"/>` +
    `<stop offset="1" stop-color="hsl(${hue2} 28% 34%)"/></linearGradient></defs>` +
    `<rect width="${w}" height="${h}" fill="url(#g)"/>` +
    `<circle cx="${w * 0.72}" cy="${h * 0.28}" r="${Math.min(w, h) * 0.18}" fill="hsl(${hue2} 40% 78%)" opacity="0.5"/>` +
    `<rect x="0" y="${h * 0.68}" width="${w}" height="${h * 0.32}" fill="hsl(${hue} 20% 20%)" opacity="0.35"/>` +
    `<text x="${w * 0.5}" y="${h * 0.55}" font-family="monospace" font-size="${fs * 1.6}" fill="rgba(255,255,255,.82)" text-anchor="middle">${label.slice(-12)}</text>` +
    `</svg>`;
  return `data:image/svg+xml;charset=utf-8,${encodeURIComponent(svg)}`;
}

function norm(a: Asset): Asset {
  return a;
}

export const mockSource: Source = {
  desktop: false,

  async roots() {
    return tree.nodes.filter((n) => n.parentId === null);
  },

  async libCount() {
    return tree.nodes.filter((n) => n.parentId === null).length;
  },

  /* 浏览器预览里没有"软件自己的截图目录"，内置库为空 */
  async builtinRoots() {
    return [];
  },

  async removeLib() {
    return 0;
  },

  async setCurrentLib() {
    /* 浏览器预览只有一个假库，切库是空操作 */
    return false;
  },

  async children(parent) {
    return tree.nodes.filter((n) => n.parentId === parent);
  },

  /** AM-0017：预览里的假树不会凭空少一行，查不到就如实给 null（和真后端同一个语义） */
  async dirNode(id) {
    return tree.nodes.find((n) => n.id === id) ?? null;
  },

  /* AM-0015：浏览器预览不做自动标签聚合（后端那条是 SQL 按列 SUM），给空数组：
     侧栏「自动标签」段自然不出现，详情也不会推出一条假标签。 */
  async autoTags() {
    return [];
  },
  async autoTagsFor() {
    return [];
  },

  async list(q) {
    let rows = assets;
    if (q.dirId != null) {
      if (q.recursive) {
        const base = tree.nodes.find((n) => n.id === q.dirId)?.path ?? "";
        const ids = new Set(tree.nodes.filter((n) => n.path.startsWith(base)).map((n) => n.id));
        rows = rows.filter((a) => ids.has(a.dirId));
      } else {
        rows = rows.filter((a) => a.dirId === q.dirId);
      }
    }
    if (q.kinds && q.kinds.length) rows = rows.filter((a) => q.kinds!.includes(a.kind));
    if (q.text.trim()) {
      const t = q.text.trim().toLowerCase();
      rows = rows.filter((a) => a.name.toLowerCase().includes(t) || a.path.toLowerCase().includes(t));
    }
    const sorted = [...rows].sort((a, b) => {
      if (q.sort === "name_asc") return a.name.localeCompare(b.name, "zh");
      if (q.sort === "size_desc") return b.size - a.size;
      return b.mtime - a.mtime;
    });
    let start = 0;
    if (q.cursor) {
      if (q.sort === "name_asc") start = q.cursor[0];
      else {
        const idx = sorted.findIndex((a) =>
          q.sort === "size_desc" ? a.size === q.cursor![0] && a.id === q.cursor![1] : a.mtime === q.cursor![0] && a.id === q.cursor![1]
        );
        start = idx >= 0 ? idx + 1 : 0;
      }
    }
    return sorted.slice(start, start + q.limit).map(norm);
  },

  async total() {
    return assets.length;
  },

  thumb(a, px) {
    return svgThumb(a, px);
  },

  async scanStart() {
    throw new Error(t("mock.scan"));
  },
  async scanCancel() {
    return true;
  },
  async movePlan(paths) {
    return { files: paths.length, bytes: 0, conflicts: [], crossVolume: false, dirs: [] };
  },
  async statPaths(paths) {
    return { files: paths.length, bytes: 0 };
  },
  async dragOut() {
    throw new Error(t("mock.drag_out"));
  },
  async watch() {
    return 0;
  },
  /* 浏览器预览没有真实磁盘：假装删掉了（空名 = 让前端用菜单里的那一行名字兜底） */
  async deleteDir() {
    return { kind: "deleted" as const, name: "" };
  },
  async rebuildIndex() {
    throw new Error(t("mock.rebuild_index"));
  },
  async exportUserdata() {
    throw new Error(t("mock.export_userdata"));
  },
  async openImportFile() {
    throw new Error(t("mock.import_exported"));
  },
  async importFiles() {
    throw new Error(t("mock.import_copy"));
  },
  async pickAndImport() {
    throw new Error(t("mock.import_plain"));
  },
  async exportPackage() {
    throw new Error(t("mock.export_package"));
  },
  async exportLibraryZip() {
    throw new Error(t("mock.export_zip"));
  },
  async pickFolder() {
    return null;
  },
  async prefetchThumbs() {
    /* 浏览器预览没有真缩略图管线，什么都不用做 */
  },
  async warmThumbs() {
    return { running: false, done: 0, total: 0 };
  },
  async warmStop() {
    return { running: false, done: 0, total: 0 };
  },
  async warmStatus() {
    return { running: false, done: 0, total: 0 };
  },
  async dataRoot() {
    // 浏览器预览里没有真实数据目录，给一组能展示布局的假值（0.5.7 起真实位置在
    // 安装目录下的 data 文件夹，这里只是占位，不参与任何逻辑）
    return {
      defaultDir: "<安装目录>\\data",
      effectiveDir: "<安装目录>\\data",
      enabled: false,
      current: null,
      dirs: [],
      max: 3,
    };
  },
  async probeDir() {
    // 浏览器里没有真实文件系统，返回「空目录」即可（不会触发误选提示）
    return { images: 0, videos: 0, entries: 0, hasIndexDb: false };
  },
  async setDataRoot() {
    throw new Error(t("mock.datadir_switch"));
  },
  async relaunch() {
    throw new Error(t("mock.relaunch"));
  },
  async openRecycle() {
    throw new Error(t("mock.recycle_open"));
  },
  async trashMedia() {
    return [];
  },
  async uiPrefsSet() {
    /* 浏览器预览没有后端：托盘/自启/缩放都只在前端记住，不报错 */
  },
  async uiPrefsGet() {
    /* 没有后端：给默认撤销步数（10），板窗预览照常能开；
       AM-0042：插件中心面板自动更新开关默认开（与后端 `plugin_center_auto_update: true` 同口径） */
    return { undoSteps: 10, shadowColor: null, pluginCenterAutoUpdate: true };
  },
  initShadowColor() {
    return () => {};
  },
  async setUiScale(scale: number | null) {
    return scale ?? 1;
  },
  async setAutostart() {},
  async getAutostart() {
    return false;
  },
  async trashList() {
    return [];
  },
  async trashRestore() {
    return 0;
  },
  async trashPurge() {
    return 0;
  },
  async trashEmpty() {
    return 0;
  },
  async reveal() {
    throw new Error(t("mock.reveal"));
  },
  async openDefault() {
    throw new Error(t("mock.open_default"));
  },
  async copyFile() {
    throw new Error(t("mock.copy_file"));
  },
  /* 浏览器预览没有 LL 键盘钩子：一律「判不了 → 放行」，和桌面端的 fail-open 同口径 */
  async keyRecent() {
    return true;
  },
  /* 预览没有 runtime.log，留痕直接丢掉 */
  async copyTrace() {},
  async rename(_p, name) {
    const a = assets.find((x) => x.path === _p);
    if (!a) throw new Error(t("mock.file_missing"));
    const dir = a.path.slice(0, a.path.lastIndexOf("/"));
    a.name = name;
    a.path = `${dir}/${name}`;
    assets = [...assets];
    return a.path;
  },
  async mkdir() {
    throw new Error(t("mock.mkdir"));
  },
  async move() {
    throw new Error(t("mock.move"));
  },
  async moveStart() {
    throw new Error(t("mock.move"));
  },
  async setRating(ids: number[], rating: number) {
    return ids.length && rating >= 0 ? ids.length : 0;
  },
  async setNote() {
    /* 浏览器预览里不落盘；真机走数据库 */
  },
  async setSource() {
    /* 同上 */
  },
  async openUrl(url: string) {
    window.open(url, "_blank");
  },
  /* ---------------- 0.8 分类（shelves）mock：真实现分页 / 跨库 / 三类占位 ---------------- */
  async shelfList(kind) {
    return kind ? mockShelves.filter((s) => s.kind === kind) : [...mockShelves];
  },
  async shelfCreate(kind, name, color, grp, rule) {
    const id = ++mockShelfIdSeq;
    mkShelf(id, kind, name, {
      color: color ?? null,
      grp: grp ?? null,
      ruleJson: rule ? JSON.stringify(rule) : null,
      ruleCnt: rule ? 0 : null,
    });
    return id;
  },
  async shelfRename(id, name) {
    shelfRowById(id).name = name;
  },
  async shelfDelete(id) {
    const i = mockShelves.findIndex((s) => s.id === id);
    if (i >= 0) mockShelves.splice(i, 1);
    mockShelfItems.delete(id);
  },
  async shelfSetColor(id, color) {
    shelfRowById(id).color = color;
  },
  async shelfSetGroup(id, grp) {
    shelfRowById(id).grp = grp;
  },
  async shelfGetRule(id) {
    const r = shelfRowById(id);
    return r.ruleJson ? (JSON.parse(r.ruleJson) as import("../types").AutoRule) : null;
  },
  async shelfSetRule(id, rule) {
    const r = shelfRowById(id);
    r.ruleJson = JSON.stringify(rule);
    r.kind = "rule";
  },
  async shelfCopy(src, dstKind, name) {
    const id = ++mockShelfIdSeq;
    const srcRow = shelfRowById(src);
    const row = mkShelf(id, dstKind, name, {
      color: srcRow.color,
      itemCnt: srcRow.itemCnt,
      liveCnt: srcRow.liveCnt,
    });
    // 复制成员（seq 原样复制 = 顺序不变）
    mockShelfItems.set(id, (mockShelfItems.get(src) ?? []).map((r) => ({ ...r })));
    return row;
  },
  async shelfStats(id) {
    const sh = shelfRowById(id);
    const rows = mockShelfItems.get(id) ?? [];
    const count = (s: ItemState) => rows.filter((r) => r.state === s).length;
    return {
      itemCnt: sh.itemCnt,
      liveCnt: sh.liveCnt,
      libGone: count("libGone"),
      rowGone: count("rowGone"),
      fileGone: count("fileGone"),
      lastRecountAt: sh.cntAt,
    };
  },
  async shelfTagTree() {
    return buildMockTagTree();
  },
  async shelfGroupList() {
    return [{ id: 1, name: "常用", color: "teal", sort: 0, createdAt: 1700000000 }];
  },
  async shelfGroupNew() {
    return ++mockGroupSeq;
  },
  async shelfGroupRename() {},
  async shelfGroupSetColor() {},
  async shelfGroupDelete() {},
  async shelfItemsPage(id, cursor, limit) {
    const rows = mockShelfItems.get(id) ?? [];
    const pageLimit = Math.max(1, Math.min(2000, limit ?? 200));
    // 真按 cursor+limit 切片（keyset：seq > cursor）
    const start = cursor == null ? 0 : rows.findIndex((r) => r.seq > cursor);
    const from = start < 0 ? rows.length : start;
    const slice = rows.slice(from, from + pageLimit);
    const last = slice[slice.length - 1];
    const sh = shelfRowById(id);
    return {
      items: slice.map((r) => ({ ...r })),
      nextCursor: slice.length === pageLimit && last ? last.seq : null,
      total: sh.itemCnt,
      live: sh.liveCnt,
    };
  },
  async shelfRulePage(id, cursor, limit) {
    /* 规则型没有成员行：mock 里按演示素材造一页（真机按规则跨库现算） */
    const sh = shelfRowById(id);
    const pageLimit = Math.max(1, Math.min(2000, limit ?? 200));
    const start = cursor == null ? 0 : Number(cursor) || 0;
    const slice = assets.slice(start, start + pageLimit);
    const last = slice[slice.length - 1];
    const total = assets.length;
    return {
      items: slice.map((a) => ({
        gid: mockGid(1, a.id),
        seq: mockGid(1, a.id),
        addedAt: a.addedAt ?? 0,
        state: "live" as const,
        name: a.name,
        ext: a.ext,
        size: a.size,
        dirPath: a.path.slice(0, Math.max(0, a.path.lastIndexOf("\\"))),
        relDir: "",
        w: a.width ?? null,
        h: a.height ?? null,
        mtime: a.mtime,
        hash: null,
      })),
      nextCursor: null,
      nextRuleCursor:
        slice.length === pageLimit && last ? String(start + slice.length) : null,
      total: sh.ruleCnt ?? total,
      live: sh.ruleCnt ?? total,
    };
  },
  async shelfQuery(id, filter, cursor, limit) {
    /* 浏览器假数据版（L-04）：按主列表同口径过滤 / 排序后按偏移切片（游标第一维当偏移）。
       真机走 `am_shelf_query`（跨库 + keyset），这里只保证点 UI 有东西看。 */
    const rows = mockShelfItems.get(id) ?? [];
    const pageLimit = Math.max(1, Math.min(2000, limit ?? 200));
    const byGid = new Map<number, Asset>();
    for (const a of assets) byGid.set(mockGid(1, a.id), a);
    const hit = rows
      .filter((r) => r.state === "live" && r.gid != null)
      .map((r) => ({ r, a: byGid.get(r.gid!) }))
      .filter((x) => !!x.a)
      .map((x) => x.a as Asset)
      .filter((a) => !filter.kinds || filter.kinds.includes(a.kind))
      .filter((a) => !filter.color || (a as unknown as { color?: string }).color === filter.color)
      .filter((a) => !filter.minRating || a.rating >= filter.minRating)
      .filter(
        (a) => !filter.text || a.name.toLowerCase().includes(filter.text.trim().toLowerCase()),
      );
    const sort = filter.sort;
    hit.sort((x, y) => {
      if (sort === "name_asc") return x.name.localeCompare(y.name) || x.id - y.id;
      if (sort === "size_desc") return y.size - x.size || y.id - x.id;
      if (sort === "rating_desc") return y.rating - x.rating || y.id - x.id;
      return y.mtime - x.mtime || y.id - x.id;
    });
    const total = hit.length;
    const from = cursor ? Math.max(0, cursor[0] || 0) : 0;
    const slice = hit.slice(from, from + pageLimit);
    const last = slice[slice.length - 1];
    return {
      items: slice.map((a) => ({
        gid: mockGid(1, a.id),
        seq: mockGid(1, a.id),
        addedAt: a.addedAt ?? 0,
        state: "live" as const,
        name: a.name,
        ext: a.ext,
        size: a.size,
        dirPath: a.path.slice(0, Math.max(0, a.path.lastIndexOf("\\"))),
        relDir: "",
        w: a.width ?? null,
        h: a.height ?? null,
        mtime: a.mtime,
        hash: null,
      })),
      nextCursor: null,
      nextRuleCursor: null,
      total,
      live: total,
      nextQueryCursor:
        slice.length === pageLimit && last
          ? ([from + slice.length, last.id] as [number, number])
          : null,
    };
  },
  async shelfItemsAdd(id, gids) {
    return addMembers(id, gids);
  },
  async shelfItemsAddFromShelf(dst, src, cap) {
    const srcRows = mockShelfItems.get(src) ?? [];
    const gids = srcRows.slice(0, cap ?? 50000).map((r) => r.gid!).filter((g) => g != null);
    return addMembers(dst, gids);
  },
  async shelfItemsAddFromRule(dst, ruleShelf) {
    // 物化：命中集用演示素材代替（真机按规则现算）
    const gids = assets.slice(0, 20).map((a) => mockGid(1, a.id));
    return addMembers(dst, gids);
  },
  async shelfItemsRemove(id, gids) {
    const rows = mockShelfItems.get(id) ?? [];
    const keep = rows.filter((r) => r.gid == null || !gids.includes(r.gid));
    const removed = rows.length - keep.length;
    mockShelfItems.set(id, keep);
    const sh = shelfRowById(id);
    sh.itemCnt = keep.length;
    sh.liveCnt = null; // 置脏（与后端同一策略：不猜减量）
    return removed;
  },
  async shelvesOfAsset(gid) {
    return mockShelves.filter((s) => (mockShelfItems.get(s.id) ?? []).some((r) => r.gid === gid));
  },
  async shelvesOfAssets(gids) {
    return gids.map((gid) => {
      const rows = mockShelves.filter((s) => (mockShelfItems.get(s.id) ?? []).some((r) => r.gid === gid));
      return {
        gid,
        tags: rows.filter((r) => r.kind === "tag" || r.kind === "rule").map((r) => r.name),
        groups: rows.filter((r) => r.kind === "group" || r.kind === "snap").map((r) => r.name),
      };
    });
  },
  async shelfRulesFor() {
    return [];
  },
  async shelfOpen() {
    throw new Error(t("mock.board"));
  },
  async shelfPaste() {
    throw new Error(t("mock.board"));
  },
  async shelfRecount(id) {
    const sh = shelfRowById(id);
    const rows = mockShelfItems.get(id) ?? [];
    const live = rows.filter((r) => r.state === "live").length;
    sh.liveCnt = live;
    sh.cntAt = Math.floor(Date.now() / 1000);
    return { shelf: id, processed: rows.length, live, total: rows.length, done: true };
  },
  async shelfRepair() {
    return {
      hashed: 0,
      rebound: 0,
      reboundByTriple: 0,
      skippedNoHash: 0,
      skippedAmbiguous: 0,
      batches: 0,
    };
  },
  async shelfPruneEmpty(dryRun = true) {
    const empty = mockShelves.filter(
      (s) => s.kind !== "rule" && (mockShelfItems.get(s.id) ?? []).length === 0,
    ).length;
    return { shelves: empty, deleted: dryRun ? 0 : empty, dryRun };
  },
  async shelfPrunePlaceholders(opts) {
    const rows = mockShelfItems.get(sGroup.id) ?? [];
    const ph = rows.filter((r) => r.state !== "live").length;
    return {
      dryRun: opts.dryRun,
      total: ph,
      byState: {
        libGone: rows.filter((r) => r.state === "libGone").length,
        rowGone: rows.filter((r) => r.state === "rowGone").length,
        fileGone: rows.filter((r) => r.state === "fileGone").length,
      },
      noHash: 0,
      recoverable: ph,
      shelves: 1,
      deleted: 0,
      tombstones: 0,
      stale: 0,
      backupPath: "(mock) backup/shelf-prune-0.json",
      note: "（mock）只预览，不会真删",
    };
  },
  async shelfReset(scope, dryRun = true) {
    return {
      dryRun,
      shelves: mockShelves.length,
      shelfItems: [...mockShelfItems.values()].reduce((n, r) => n + r.length, 0),
      shelfGroups: 1,
      boardItems: 0,
      boardNotes: 0,
      boardAnn: 0,
      boardLinks: 0,
      libs: MOCK_LIBS.length,
      tombstones: 0,
      markers: 0,
      thumbCache: 0,
      backupPath: "(mock) backup/shelf-reset-0.json",
      libFiles: { paths: MOCK_LIBS.map((l) => `libs/lib-${l.id}.db`) },
      markerFiles: { paths: [] },
      thumbDirs: { paths: [] },
    };
  },
  async shelfRestoreBackup() {
    return {
      shelfGroups: 0,
      shelves: 0,
      shelfItems: 0,
      boardRows: 0,
      libs: 0,
      skipped: 0,
      renumbered: 0,
    };
  },
  async shelfListBackups() {
    return [];
  },
  async libRemovePlan(libId) {
    return {
      libId,
      root: MOCK_LIBS.find((l) => l.id === libId)?.root ?? "",
      gidsAffected: 0,
      members: 0,
      byKind: {},
      shelvesBecomeEmpty: 0,
      indexFile: `libs/lib-${libId}.db`,
      marker: "",
    };
  },
  async libRemove(libId) {
    return { libId, membersDetached: 0, filesTrashed: 0, retryNeeded: false, backupPath: "(mock)" };
  },
  async shelfExportManifest() {
    return null;
  },
  async shelfExportZip() {
    return null;
  },
  async shelfImportManifest() {
    return null;
  },
  async shelfCombine() {
    throw new Error(t("mock.snapshot"));
  },
  async remove() {
    throw new Error(t("mock.delete"));
  },
  async undo() {
    /* 浏览器预览没有主窗会话栈：空栈 → 静默（AM-0023） */
    return { applied: false, message: "" };
  },
  async redo() {
    return { applied: false, message: "" };
  },
  /* 浏览器预览没有真实缓存：给一组假数字，让设置面板的排版能看全 */
  async cacheStat() {
    return [186 * 1024 * 1024, 1240] as [number, number];
  },
  async cacheGc() {
    return [186 * 1024 * 1024, 0] as [number, number];
  },
  async dataDir() {
    return t("mock.data_dir_fake");
  },
  /* ---- T24/T25/T26/T33：浏览器预览下给空数据，界面排版照常能看 ---- */
  async peekCopyFile() {},
  async peekOpacity() {},
  async peekTrack() {},
  async peekSetFrame() {},
  async clipText(text: string) {
    await navigator.clipboard?.writeText(text);
  },
  async saveAs() {
    return null;
  },
  async peekSaveLib() {
    throw new Error(t("mock.peek_save"));
  },
  async setUiTheme() {},
  async clipPeek() {
    throw new Error(t("mock.clip_peek"));
  },
  async clipHistory() {
    return [];
  },
  async snipStart() {
    throw new Error(t("mock.snip"));
  },
  async snipCrop() {
    throw new Error(t("mock.snip"));
  },
  async snipFinish() {
    return null;
  },
  async snipCancel() {},
  async snipReady() {},
  async snipFull() {
    throw new Error(t("mock.snip"));
  },
  async snipWindowAt() {
    return null;
  },
  async cursorStep() {},
  async hotkeysSet() {
    return [];
  },
  async peekOpen() {
    throw new Error(t("mock.peek_window"));
  },
  async peekZoom() {},
  async peekRatio() {},
  async peekPos() {
    return null;
  },
  async peekMove() {},
  async peekClose() {},
  async boardOpen() {
    throw new Error(t("mock.board"));
  },
  async boardClose() {},
  /* 浏览器预览没有真窗口：收起是空操作（顶栏按钮还能点，不会报错） */
  async boardHide() {},
  /* 浏览器预览没有真窗口：置顶永远"成功"，让顶栏按钮的按下手感能演示 */
  async boardTop(on: boolean) {
    return on;
  },
  async boardIsTop() {
    return true;
  },
  /* 预览（浏览器里）没有真实窗口：最大化是空操作，状态恒为 false（图标永远是"可最大化"） */
  async winToggleMax() {},
  async winMaxed() {
    return false;
  },
  async boardPaste() {
    throw new Error(t("mock.board"));
  },
  /* 浏览器预览没有原生覆盖层、也没有真板窗：给两块假板，让贴图右键的二级菜单
     能点开、能演示"选了一块板"。**不抛错** —— 抛错的话二级会整块置灰，
     预览里就看不出"有板时是什么样"（L-04：预览是唯一不装 Rust 也能看的反馈环）。
     名字故意不查语言包：这里只是假数据，用真实 key 才需要翻译（见 mock.board 那种"预览不支持"）。 */
  async deliverTargets() {
    return {
      boards: [
        { key: "tag:参考", label: "参考" },
        { key: "coll:1", label: "精选" },
      ],
      /* AM-0016：原生覆盖层的「保存到分组 / 快照」面板用的 shelf 快照。
         预览里是纯前端，走不到原生面板 —— 给空表即可（不编假数据）。 */
      shelves: [],
    };
  },
  /* 假成功：预览只演示交互，不落任何东西 */
  async boardMount(board: string, path: string) {
    return { ok: true, key: board, label: "参考", path, gid: 1 };
  },
  /* 命令面板（Ctrl+K）：浏览器预览里给两条假候选，双击开板仍然会抛（和上面一致） */
  async paletteData() {
    return {
      groups: [{ id: 1, name: "参考图", count: 3 }],
      snaps: [{ id: 1, name: "初选", count: 1 }],
    };
  },
  async paletteClose() {},
  async paletteMain() {},
  async boardLayout() {
    return [];
  },
  async boardPlace() {
    return 0;
  },
  /** AM-0014：预览没有注册库 —— 旋转角与摆位一样"刷新即丢"，这里什么都不写 */
  async boardRotPut() {
    return 0;
  },
  async boardNotes() {
    return [];
  },
  async boardNotePut() {
    /* 必须**发号**：便签在板上的 key 是 `-nid`，返回常量 0 会让每张便签的 key 都是
       `-0 === 0`（正数 → 被当成图片），预览里"选中文字框按 Delete"就永远删不掉。 */
    return ++mockNid;
  },
  async boardNoteDel() {
    return 0;
  },
  /* 关联线（AM-0008）：预览没有注册库，线与便签一样"刷新即丢"。
     放进 `Source` 而不是学 `boardAnnApi` 开独立出口：线和便签同性质（板存续数据、
     开板必读），`tsc` 能强制 mock 与真 IPC 同步。 */
  async boardLinks() {
    return [];
  },
  async boardLinkPut() {
    return 0;
  },
  async boardLinkDel() {
    return 0;
  },
  /** AM-0014：预览没有关联线（`boardLinks` 恒空），改颜色也只是空操作 */
  async boardLinkColor() {
    return 0;
  },
  async boardGroup() {
    return 0;
  },
  async systemFonts() {
    return [];
  },
  async boardAddPaths() {
    return [[], [t("mock.library")]];
  },
  async peekTop(on: boolean) {
    return on;
  },
  async peekReady() {},
  async assetsByIds(ids: number[]) {
    return assets.filter((a) => ids.includes(a.id));
  },
  async colorCounts() {
    const m = new Map<string, number>();
    for (const a of assets) if (a.color) m.set(a.color, (m.get(a.color) ?? 0) + 1);
    return [...m.entries()] as [string, number][];
  },
  async metaMissing() {
    return [0, 0] as [number, number];
  },
  async fillPalette() {
    return [0, 0] as [number, number];
  },
  async dupesExact() {
    return [[], 0] as [import("../types").DupGroup[], number];
  },
  async dupesSimilar() {
    return [];
  },
  async refsScan() {
    return [0, 0] as [number, number];
  },
  async refsSummary() {
    return [0, 0] as [number, number];
  },
  async brokenRefs() {
    return [];
  },
  async refsOf() {
    return [];
  },
  async refsUsing() {
    return [];
  },
  async renamePlan() {
    throw new Error(t("mock.rename_batch"));
  },
  async renameApply() {
    throw new Error(t("mock.rename_batch"));
  },
  async libFiles() {
    return [] as [string, string, number][];
  },
  async resizeSave() {
    throw new Error(t("mock.resize"));
  },
  async exif() {
    return null;
  },

  /* 浏览器预览里的「检查更新」：永远返回"已是最新"，不弹任何红字 ——
     预览页没有安装包可装，装成"有新版"只会让人去点一个必然失败的按钮。 */
  async updateCheck() {
    return {
      current: "0.1.35",
      latest: "0.1.35",
      hasUpdate: false,
      url: "https://github.com/706972745/AssetManager/releases",
      notes: "",
      publishedAt: "",
      source: "github",
      setupUrl: "",
      setupName: "",
      sha256: "",
      setupAssetId: 0,
      canAutoInstall: false,
      installKind: "portable",
      autoInstallBlocked: "portable",
    };
  },
  async updateDownload() {
    throw new Error(t("mock.update_download"));
  },
  async updateInstall() {
    throw new Error(t("mock.update_install"));
  },

  /* ---------------- 插件系统（AM-0039） ----------------
     浏览器预览里没有插件运行时：清单恒空（设置页显示空态），其余是空实现。 */
  async pluginsList() {
    return [];
  },
  async pluginSetEnabled() {
    throw new Error("浏览器预览里没有插件运行时");
  },
  async pluginPickZip() {
    return null;
  },
  async pluginInstallZip() {
    throw new Error("浏览器预览里没有插件运行时");
  },
  async pluginOpenDir() {},
  async pluginOpenOneDir() {},
  async pluginInvoke() {},
  async pluginOpenLog() {},
  async pluginBindings() {
    return { open: {}, thumb: {}, hotkeys: [] };
  },
  async pluginViewerOpen() {
    throw new Error("浏览器预览里没有插件运行时");
  },

  /* ---------------- 本地 API（AM-0045 · M2） ----------------
     浏览器预览里没有本地 API 后端：状态恒「未开启」，改配置抛一句人话。 */
  async apiGet() {
    return {
      enabled: false,
      requestedPort: 0,
      token: "",
      dangerous: false,
      dangerousAllow: [],
      port: 0,
      pid: 0,
      version: "0.0.0",
      running: false,
      portFallback: false,
    };
  },
  async apiSetEnabled() {
    throw new Error("浏览器预览里没有本地 API");
  },
  async apiSetPort() {
    throw new Error("浏览器预览里没有本地 API");
  },
  async apiResetToken() {
    throw new Error("浏览器预览里没有本地 API");
  },
  async apiSetDangerous() {
    throw new Error("浏览器预览里没有本地 API");
  },
  async apiSetAllowedClients() {
    throw new Error("浏览器预览里没有本地 API");
  },

  /* ---------------- 插件运行时管理（AM-0045 · M5） ----------------
     浏览器预览里没有运行时管理后端：状态给两个「未安装」占位行，
     下载/删除抛一句人话（预览里确实干不了），远端版本回空表。 */
  async runtimesStatus() {
    return [
      { kind: "python", label: "Python", dir: null, version: null, sizeMb: null, systemVersion: null, pluginsUsing: [], pluginsRunning: 0 },
      { kind: "node", label: "Node.js", dir: null, version: null, sizeMb: null, systemVersion: null, pluginsUsing: [], pluginsRunning: 0 },
    ];
  },
  async runtimesRemoteVersions() {
    return {};
  },
  async runtimeDownload() {
    throw new Error("浏览器预览里没有插件运行时");
  },
  async runtimeDelete() {
    throw new Error("浏览器预览里没有插件运行时");
  },

  /* ---------------- 插件中心面板（AM-0042 · M3） ----------------
     浏览器预览里没有 Tauri 后端、没有面板窗口：
     - 状态恒「未装」（设置页显示「下载插件中心面板」，标题栏 Puzzle 不渲染）；
     - 下载 / 卸载直接抛一句人话（预览里确实干不了这件事，不能假装成功）；
     - 自动更新节拍回「没查」（`checked:false`，不会弹任何 toast）；
     - 打开面板是空实现（预览里没有独立窗口）。 */
  async workshopPanelStatus() {
    return { installed: false, version: null, dir: "" };
  },
  async workshopPanelDownload() {
    throw new Error("浏览器预览里没有插件中心");
  },
  async workshopPanelUninstall() {
    throw new Error("浏览器预览里没有插件中心");
  },
  async workshopPanelAutoUpdate() {
    return { checked: false, updated: false, from: null, to: null, version: null, error: null };
  },
  async workshopOpenPanel() {},
};
