import { t } from "./lib/i18n";

export type Kind = 0 | 1 | 2 | 3 | 4 | 5;

/**
 * 只有图片(0)和视频(1)能出缩略图。
 *
 * 其它类型（PDF/JSON/PSD 工程稿/音频/模型）**根本没有可显示的图**：
 * 以前每张这样的瓦片都会请求一次 `thumb://`、吃一个 404、再画一块「暂无预览」的灰方块。
 * 一个库里有三万条 json 时，就是三万次必然失败的请求 + 三万块看起来像"坏了"的方块。
 */
export const PREVIEWABLE_KINDS: ReadonlySet<number> = new Set([0, 1]);

/** kind → 磁贴上的"代替缩略图"图标名（与 components/ui.tsx 的图标表对应） */
export const KIND_ICON: Record<number, string> = {
  1: "video",
  2: "audio",
  3: "model",
  4: "file",
  5: "file",
};

export interface Asset {
  id: number;
  dirId: number;
  name: string;
  ext: string;
  kind: number;
  size: number;
  mtime: number;
  /** 首次入库时间（unix 秒）。**0 = 老数据没记过**，界面显示「未知」 */
  addedAt: number;
  width: number | null;
  height: number | null;
  thumbState: number;
  /** 缩略图质量：1 = 自己解码（清晰） / 2 = 内嵌预览或系统预览（不可控） */
  quality: number;
  path: string;
  /** 用户评分 0–5（0 = 未评分） */
  rating: number;
  /** 用户注释（空串 = 没写） */
  note: string;
  /** 来源 URL（空串 = 没填） */
  sourceUrl: string;
  /** 5 个主色（`rrggbb,rrggbb,…`；空串 = 还没算过）—— 出缩略图时顺带算出来的 */
  palette: string;
  /** 色桶（red / orange / …；空串 = 没算过或图是灰的没主色）—— 按颜色筛走它 */
  color: string;
}

export interface DirNode {
  id: number;
  path: string;
  name: string;
  parentId: number | null;
  childCnt: number;
  assetCnt: number;
  hasChildren: boolean;
}

/**
 * 删除子文件夹的结果（AM-0025，与后端 `core::DirDelete` 一一对应）。
 *
 * `"deleted"` = 已进 Windows 回收站且已摘索引；`"gone"` = 目录本来就不在盘上，只摘了索引。
 * 其它失败一律是抛错（不走这个类型）。
 */
export type DirDeleteOutcome = { kind: "deleted" | "gone"; name: string };

/** 排序键：`seq` = 分类视图的「成员顺序」（shelf_items.seq；主列表不产生该值） */
export type SortKey = "seq" | "mtime_desc" | "name_asc" | "size_desc" | "rating_desc";

export interface Query {
  dirId: number | null;
  recursive: boolean;
  kinds: number[] | null;
  text: string;
  sort: SortKey;
  cursor: [number, number] | null;
  limit: number;
  /** 颜色筛选（T24）：色桶名（red / orange / …），空 = 不筛 */
  color?: string | null;
  /** 评分下限（1–5）：只列 n 星及以上；空 = 不筛 */
  minRating?: number | null;
  /**
   * **内置自动标签**筛选（AM-0015）：`fmt:jpg` / `kind:image` / `place:4k` /
   * `orient:landscape` / `size:md`。空 = 不筛。
   *
   * 它**不是**分类（不进 `shelves`、不建手工标签）：后端拿 `autotag::parse_filter`
   * 翻成列条件直接在 SQL 里筛，所以跨库、能排序、能和搜索/颜色/评分叠加。
   * 认不出来的写法后端给空结果（不是"不筛"）。
   */
  autoTag?: string | null;
}


/** 精确重复组（同一份文件的多份拷贝） */
export interface DupGroup {
  hash: string;
  size: number;
  /** 全局 id */
  ids: number[];
}

/** 相似重复对（汉明距离越小越像） */
export interface SimilarPair {
  a: number;
  b: number;
  dist: number;
}

/** 引用行（T26） */
export interface RefItem {
  srcId: number;
  srcName: string;
  srcPath: string;
  dstPath: string;
  dstName: string;
  dstId: number | null;
  missing: boolean;
}

/** 批量重命名规则（T33） */
export interface RenameRule {
  find: string;
  replace: string;
  prefix: string;
  suffix: string;
  /** 0 = 不加序号 */
  numberFrom: number;
  numberPad: number;
  numberBeforeExt: boolean;
  lower: boolean;
  upper: boolean;
  keepExt: boolean;
}

export interface RenameItem {
  id: number;
  oldName: string;
  newName: string;
  /** 非空 = 这一条不能改 */
  error: string;
}

export interface RenameResult {
  ok: number;
  errors: string[];
  dirs: string[];
}

/** 自动标签规则（T34）：全部条件都满足才算命中，空字段 = 不限制 */
export interface AutoRule {
  dir: string;
  ext: string[];
  kind: number[];
  sizeMin: number;
  sizeMax: number;
  pxMin: number;
  pxMax: number;
  needDims: boolean;
}

/** 快照（侧栏一条）。
 *
 *  `count` 是**显示口径的张数**，`null` = 未知（没算出来 / 是脏的）。
 *  **null 不许当 0**：契约见 `ShelfRow.liveCnt`，显示一律走 `fmtCount()`。
 */
export interface SnapshotRow {
  id: number;
  name: string;
  count: number | null;
  createdAt: number;
  updatedAt: number;
}

/** 分组（用户自己攒的「一撮素材」）。`count` 是后端按"素材现在还在不在"算出来的真实数；
 *  `null` = 未知（没算出来 / 是脏的），不许当 0 —— 显示走 `fmtCount()`。 */
export interface CollRow {
  id: number;
  name: string;
  count: number | null;
  createdAt: number;
}

/** Ctrl+K 命令面板的候选：分组 + 快照（都只带名字和计数，点开才去查内容）。
 *  `count` 为 `null` = 未知（显示 `…`，别写 0）。 */
export interface PaletteData {
  groups: { id: number; name: string; count: number | null }[];
  snaps: { id: number; name: string; count: number | null }[];
}


/** 加入快照的结果：新加 / 本来就有 / 失败清单 */
export interface SnapshotAdd {
  added: number;
  total: number;
  already: number;
  failed: string[];
}

/** 对账后的一条：`gid` 为空 = 这次没找到（**条目不会被删**，可能只是硬盘没插） */
export interface SnapshotResolvedItem {
  hash: string;
  name: string;
  gid: number | null;
  path: string;
  lib: string;
  size: number;
  w: number | null;
  h: number | null;
  mtime: number;
}

export interface SnapshotResolve {
  items: SnapshotResolvedItem[];
  found: number;
  missing: number;
}

/** 快照计数概况：`total` = 记下来的条数，`found` = 现在按哈希找得回的张数 */
export interface SnapshotStats {
  total: number;
  found: number;
  missing: number;
}

export interface SnapshotZip {
  path: string;
  ok: number;
  bad: string[];
  missing: number;
}

/** 导入分类清单（schema 2）的结果。与后端 `shelf_io::ImportReport` 对齐（camelCase）。 */
export interface ImportReport {
  /** 真正新写进成员表的条数 */
  inserted: number;
  /** 本来就在这个分类里的条数（重复导入幂等，不算错） */
  existed: number;
  /** 写不进去的条数（脏 gid） */
  dropped: number;
  /** 与清单里的名字不同 = 发生了冲突改名（自动加 ` 2` / ` 3`…） */
  renamedTo?: string;
  /** 最终分类名 */
  name: string;
  /** 落到的分类 id（dry-run 预览时是"将会落到"，新建时是 0） */
  shelfId: number;
}

/**
 * 双击导入的结果（0.4.2）。
 *
 * 三种导出文件共用一个形状：`kind` 说明它是哪一类，`message` 是后端拼好的一句话
 * （已经带数量，前端直接 toast），其余计数按 `kind` 取——没用到的字段是 0。
 */
export interface ImportReport {
  kind: "userdata" | "snapshot" | "package";
  message: string;
  /** 用户数据：新登记了几个库根 */
  libsAdded: number;
  /** 用户数据：回填了几张素材（评分 / 备注 / 来源 / 标签） */
  assetsUpdated: number;
  /** 用户数据：有几条在索引里找不到 */
  assetsUnknown: number;
  /** 资源包：解出来几个文件 */
  files: number;
  /** 快照：新增几条 / 跳过几条坏数据 */
  added: number;
  skipped: number;
  /** 快照：落库后的 id 与最终名字（重名会自动加 (2)） */
  snapshotId: number;
  snapshotName: string;
  /** 资产包清单回填：还原了几张的评分 / 标签 */
  rated: number;
  tagged: number;
}

/** 界面里「导入文件到当前文件夹」的结果（0.4.2） */
export interface ImportFilesReport {
  /** 真正复制进来的文件数 */
  copied: number;
  /** 整条跳过的源（源就在目标里） */
  skipped: number;
  /** 这次新入库的素材数 */
  added: number;
  /** 失败条目：`[源路径, 人话原因]` */
  failed: [string, string][];
}

/** 导出资产包的结果（0.4.2）：路径 + 打包数 + 跳过数（文件不在原位） */
export interface PackageOut {
  path: string;
  ok: number;
  skipped: number;
}

/** 整库 zip 的一个分片（超过 4 GB / 6.5 万条会拆成 part1、part2…） */
export interface LibraryZipPart {
  path: string;
  name: string;
  files: number;
  bytes: number;
}

/** 整库 zip 的结果：原图 + `_AssetManager/` 里的库数据，落在用户选的文件夹 */
export interface LibraryZipOut {
  dir: string;
  parts: LibraryZipPart[];
  /** 真正进包的素材数 */
  files: number;
  /** 索引里有、磁盘上找不到的条数 */
  skipped: number;
  /** 单个文件就超过单包上限、装不进去的条数 */
  oversized: number;
}

/** 灵感板上一张图（板上看到的永远是缩略图，操作一律落到 path 的源文件） */
export interface BoardItemDto {
  id: number;
  src: string;
  w: number;
  h: number;
  name: string;
  path: string;
  /** 动图（gif / apng / webp）：默认静止，指针停上去才播 `raw` */
  anim: boolean;
  /** 原文件地址（`px=0`）：动图悬停时换成它 */
  raw: string;
}

/** 灵感板上的一张文字便签（位置/尺寸/文字/字体外观都在注册库里，跟着板走） */
export interface BoardNote {
  nid: number;
  x: number;
  y: number;
  w: number;
  h: number;
  text: string;
  /** 字体族名（空 = 系统默认） */
  font: string;
  /** 字号（画布单位；0 = 默认 12.5。拖角缩放时按比例跟着变） */
  fs: number;
  /** 文字颜色 `#rrggbb`（空 = 默认浅色） */
  color: string;
  bold: boolean;
  /** 竖排（0.5.2）：true = Photoshop 直排文字那种自上而下、回车往左开新列 */
  vert: boolean;
  /** 所属组（0 = 没打组；同一块板上相同的非零值 = 同一组） */
  grp: number;
  /** 旋转角（AM-0020）：绕便签盒子中心的度数（正 = 顺时针，CSS `rotate(deg)` 同义）；
   *  0 = 不旋转。老库补列后读出来就是 0。 */
  rot: number;
}

/** 关联线的端点挂在节点的哪条边上（字面量与 core 的 `LinkSide` 一一对应） */
export type LinkSide = "l" | "r" | "t" | "b";

/**
 * 灵感板上的一条关联线（AM-0008）。两端都绑在节点上，**几何不落库**：
 * 控制点由两端盒子 + 侧向 + 锚点位置现算，所以节点一动线就跟着走。
 * `aKey` / `bKey` 是有符号 key：图片 = `gid`（恒正），文字框 = `-nid`（≤ -1）。
 *
 * `aT` / `bT` 是**沿边归一化位置**（0 = 该边起点端、1 = 终点端、0.5 = 中点）：
 *   · `null` = **自动** —— 这一端每帧按「两盒最近点对」现算（默认，最短连线，可能是角对角）；
 *   · `0..1` = **手动** —— 用户拖过端点，位置钉死，同时 `aSide` / `bSide` 生效。
 * 两个字段必须与 `aSide/bSide` 成对解读：自动端存的那个 side 只是占位（不参与几何）。
 */
export interface BoardLink {
  lid: number;
  aKey: number;
  aSide: LinkSide;
  aT: number | null;
  bKey: number;
  bSide: LinkSide;
  bT: number | null;
  /**
   * 线色（AM-0014）：`""` = 默认（`var(--accent)`）；`"#rrggbb"` = 用户自选。
   * 只影响描边与箭头；`--link-hot-*` 反向入边高亮仍然优先覆盖它（见 Board.tsx 渲染）。
   */
  color: string;
}

/** 灵感板上的一层标注（截图工具条画上去的那一笔）。
 *  几何在 `payload` 里（前端自己的 JSON，坐标相对本层原点），这里只有摆放与层级。 */
export interface BoardAnnRow {
  aid: number;
  /** 层级：小的先画（在下），大的后画（在上） */
  z: number;
  /** 工具名（rect / ellipse / line / arrow / pen / marker / text / badge / mosaic） */
  kind: string;
  payload: string;
  x: number;
  y: number;
  w: number;
  h: number;
}

/** 灵感板里粘贴进来的一张（后端已落盘 + 入库 + 打标签，这里只是它的显示信息） */
export interface BoardPastedItem {  id: number;
  /** `thumb://` 地址：板上看到的永远是缩略图，复制/打开一律走 path 的源文件 */
  src: string;
  w: number;
  h: number;
  name: string;
  path: string;
  anim: boolean;
  raw: string;
}

/* ---------------- 截图交付（AM-0003：唯一新去向 = 「加到灵感板」） ----------------

   口径（设计 §3.3.1 与 tasks §0.1）：**只剩一条新去向 `board`**。「存到素材库」整条砍掉，
   所以这里**没有**素材库去向相关的任何类型。改这里之前先确认：
   1. 那个被砍掉的去向名（`library`）在前端**别作为 action 取值出现**；
   2. `snipFinish` 的 action 联合只比改动前多 `board` 一个成员。 */

/** 「加到灵感板」二级列表的一项 = 一块**当前开着**的灵感板（设计 §3.4） */
export interface SnipTarget {
  /** 板 key：`tag:<标签>` / `coll:<id>` / `snap:<id>`（与后端 `board_tags()` 的值同源） */
  key: string;
  /** 给人看的名：标签名 / 分组名 / 快照名；查不到时是「分组 #N」「快照 #N」这种如实编号 */
  label: string;
}

/** 「保存到分组 / 快照」面板的一项（AM-0016）：只会是 `group` / `snap` */
export interface SnipShelf {
  /** `shelves.id` */
  id: number;
  /** `group` / `snap`（后端口径；tag / rule 不会出现在这里） */
  kind: string;
  name: string;
}

/** `am_deliver_targets` 的返回：板候选 + （AM-0016）保存面板要列的 group/snap 快照
 *  （库列表随 `library` 去向一起删除） */
export interface DeliverTargets {
  boards: SnipTarget[];
  /** AM-0016：原生覆盖层「保存到分组 / 快照」面板用的 shelf 快照（贴图窗用不到） */
  shelves: SnipShelf[];
}

/** `am_board_mount` 的返回（贴图窗 → 板） */
export interface BoardMounted {
  ok: boolean;
  /** 板 key */
  key: string;
  /** 板显示名（回执/提示里直接用） */
  label: string;
  /** 挂上去的那个文件（已在库里） */
  path: string;
  /** 全局素材 id */
  gid: number;
}

/**
 * `snip://delivered` 的载荷：**只有 `board` 这一条新去向会发**（四条老去向的反馈一字不改）。
 *
 * `target` 是"这条事件给谁"（D-6，防串窗）：主窗只认 `"main"`。Tauri 2 的 `emit` 是广播，
 * `emit_to` 也挡不住 JS 侧默认 `{kind:'Any'}` 的监听（坑 #91 实测），所以过滤必须在载荷里做。
 */
export interface SnipDelivered {
  /** 收件窗口 label —— 主窗只认 `"main"` */
  target: string;
  ok: boolean;
  action: "board";
  /** 落盘路径。**失败时也有**：文件已经在盘上了，文案里必须说清在哪 */
  path: string;
  /** 板显示名（如 `参考` / `分组 #12`） */
  where: string;
  /** 板 key（`tag:x` / `coll:N` / `snap:N`）：回执的「在板中查看」要用它把板重新亮出来 */
  board?: string;
  /** 全局素材 id（成功时才有；回执拿它取缩略图走 `thumb://`，INV-02） */
  gid?: number;
  /** 失败原因（ok=false 时一定有，且必须带路径/下一步 —— AC-15） */
  message?: string;
}

/** `board://added` 的载荷：板窗收到后把这张图摆进来（复用板里已有的 `addPaths`） */
export interface BoardAdded {
  /** 收件板的 label（`board-N`）；每块板只认自己那一个（D-6） */
  target: string;
  /** 新图文件的绝对路径（已经在库里） */
  path: string;
}

/** 标签 + 使用数（侧栏用）。
 *  `count` 为 `null` = 未知（规则没算出来 / 计数是脏的），不许当 0 —— 显示走 `fmtCount()`。 */
export interface TagCount {
  name: string;
  count: number | null;
  /** 颜色键（见 lib/tags.ts 的 TAG_COLORS）；缺省 = 灰 */
  color?: string | null;
  /** 所属分组名；缺省 = 未分组 */
  group?: string | null;
}

/** 标签组（只有一层）：组里放标签，组不能嵌套 */
export interface TagGroup {
  name: string;
  color?: string | null;
  /** 组内素材数（同一素材被组内多个标签命中只算一次） */
  count: number;
  /** 组里标签个数（空组也要显示出来） */
  tags: number;
}

/** 自动标签的推导结果（详情面板用）：凭什么给这条标签 */
export interface AutoTag {
  tag: string;
  reason: string;
}

/* ============================================================================
   0.8 分类（shelves）数据层类型 —— 与后端 `am_core::shelf*` 的 serde(camelCase)
   一一对应。**这一层是数据层**；下面的 `CollRow` / `SnapshotRow` / `TagCount`
   / `TagGroup` 是历史遗留的**视图 DTO**（三块侧栏面板组件的入参），由 `App.tsx`
   从 `ShelfRow` / `ShelfTagTree` 映射得到 —— 数据层只有 `shelves`/`shelf_items`
   两套，视图层保留旧形状是为了不把三块 dock 一起推倒重写（等价信息，零风险）。
   ============================================================================ */

/** 分类类型（四种）：分组 / 快照 / 手动标签 / 自动规则 */
export type ShelfKind = "group" | "snap" | "tag" | "rule";

/** 一条成员在界面上的状态（与后端 `ItemState::as_str` 一一对应） */
export type ItemState = "live" | "libGone" | "rowGone" | "fileGone";

/** `shelves` 的一行（后端 `ShelfRow`） */
export interface ShelfRow {
  id: number;
  kind: ShelfKind;
  name: string;
  color: string | null;
  grp: number | null;
  ruleJson: string | null;
  sort: number;
  createdAt: number;
  updatedAt: number;
  /** 成员行数（含占位）；rule 恒 0 */
  itemCnt: number;
  /** 上次对账时还活着的张数；null = 脏（界面显示 `…`） */
  liveCnt: number | null;
  /** 规则命中数；只有 rule 有值 */
  ruleCnt: number | null;
  cntAt: number;
}

/** 一页里的一条（后端 `ShelfItemOut`） */
export interface ShelfItem {
  gid: number | null;
  seq: number;
  addedAt: number;
  state: ItemState;
  name: string;
  ext: string;
  size: number;
  dirPath: string;
  relDir: string;
  w: number | null;
  h: number | null;
  mtime: number;
  hash: string | null;
}

/** 一页成员（后端 `ShelfPageOut`） */
export interface ShelfPage {
  items: ShelfItem[];
  /** 下一页游标（= 本页最后一条的 seq；null = 没有下一页） */
  nextCursor: number | null;
  /** 规则型（`kind='rule'`）的下一页游标（不透明字符串）；成员型不返回该字段 */
  nextRuleCursor?: string | null;
  /** `item_cnt`（含占位）；筛选/排序查询（`am_shelf_query`）时为筛选后命中总数 */
  total: number;
  /** `live_cnt`（null = 脏）；筛选/排序查询恒为 `total`（无缺失占位） */
  live: number | null;
  /** 筛选/排序查询的下一页游标：`[排序键, gid]`（`name_asc` 第一维为已取条数） */
  nextQueryCursor?: [number, number] | null;
}

/**
 * 分类视图内的筛选 / 排序条件（后端 `ShelfFilter`，AM-0031）。
 * 与主列表 `Query` 的筛选子集同口径；`sort === "seq"` = 成员顺序（默认）。
 */
export interface ShelfFilter {
  kinds: number[] | null;
  text: string;
  color: string | null;
  minRating: number | null;
  sort: SortKey;
}

/** 分类计数明细（后端 `ShelfStats`） */
export interface ShelfStats {
  itemCnt: number;
  liveCnt: number | null;
  libGone: number;
  rowGone: number;
  fileGone: number;
  lastRecountAt: number;
}

/** 加成员报告（后端 `AddReport`） */
export interface ShelfAddReport {
  inserted: number;
  existed: number;
  dropped: number;
  shelf: ShelfRow;
}

/** 标签分组的一行（`shelf_groups`，后端 `ShelfGroupOut`） */
export interface ShelfGroupRow {
  id: number;
  name: string;
  color: string | null;
  sort: number;
  createdAt: number;
}

/** 标签树的一个叶子（标签或规则） */
export interface ShelfTagLeaf {
  id: number;
  kind: ShelfKind;
  name: string;
  color: string | null;
  sort: number;
  itemCnt: number;
  /** 侧栏该显示的张数（后端 `TagLeaf.shown_cnt`：rule 读 rule_cnt，其余 live_cnt；null=未知） */
  shownCnt: number | null;
  /** 其中缺失项数（rule 恒 null）；界面目前未用，留给后续「缺 K」口径 */
  missingCnt: number | null;
  /** 计数采样时间 */
  cntAt: number;
}

/** 标签树的一个分组节点 */
export interface ShelfTagGroup {
  id: number;
  name: string;
  color: string | null;
  sort: number;
  shelves: ShelfTagLeaf[];
}

/** 一棵完整的标签树（后端 `ShelfTagTree`）：分组 + 未分组，一次取完 */
export interface ShelfTagTree {
  groups: ShelfTagGroup[];
  ungrouped: ShelfTagLeaf[];
  total: number;
}

/** 一张素材分别在哪些分类里（后端 `AssetShelves`） */
export interface AssetShelves {
  gid: number;
  tags: string[];
  groups: string[];
}

/** 摘分类的计划（默认全 false = 全保留；true 才摘） */
export interface DetachPlan {
  groups: boolean;
  snaps: boolean;
  tags: boolean;
  pruneEmpty: boolean;
}

/** 移库计划（默认最保守） */
export interface LibRemovePlan {
  detach: DetachPlan;
  deleteFiles: boolean;
  keepMarker: boolean;
  pruneEmpty: boolean;
}

/** 移库预览（确认框里的几行数字） */
export interface LibRemovePreview {
  libId: number;
  root: string;
  gidsAffected: number;
  members: number;
  byKind: Record<string, number>;
  shelvesBecomeEmpty: number;
  indexFile: string;
  marker: string;
}

/** 清空时对灵感板 key 的分流：none = 不动板 / idKeys = 只删 id 型 key / all = 全删 */
export type BoardScope = "none" | "idKeys" | "all";

/** 清空范围（默认值由后端给，前端照抄一份默认用于首屏勾选态） */
export interface ResetScope {
  shelves: boolean;
  shelfGroups: boolean;
  boardLayout: BoardScope;
  libs: boolean;
  markers: boolean;
  tombstones: boolean;
  thumbCache: boolean;
}

/** 清空的预览/结果（后端 `ResetPlan`，dry_run 与执行共用结构） */
export interface ResetPlan {
  dryRun: boolean;
  shelves: number;
  shelfItems: number;
  shelfGroups: number;
  boardItems: number;
  boardNotes: number;
  boardAnn: number;
  boardLinks: number;
  libs: number;
  tombstones: number;
  markers: number;
  thumbCache: number;
  backupPath: string;
  libFiles: { paths: string[] };
  markerFiles: { paths: string[] };
  thumbDirs: { paths: string[] };
}

/** 从备份恢复的报告（后端 `RestoreReport`） */
export interface RestoreReport {
  shelfGroups: number;
  shelves: number;
  shelfItems: number;
  boardRows: number;
  libs: number;
  skipped: number;
  renumbered: number;
}

/** `<数据目录>/backup` 里的一份备份（后端 `BackupEntry`） */
export interface BackupEntry {
  path: string;
  name: string;
  kind: string;
  ts: number | null;
  size: number;
}

/** 清无主占位的选项（默认最保守：只预览、不碰最近、不碰 RowGone） */
export interface PruneOpts {
  includeRecent: boolean;
  includeRowGone: boolean;
  dropTombstones: boolean;
  recentDays: number;
  dryRun: boolean;
}

/** 清无主占位的预览/结果（后端 `PrunePreview`） */
export interface PrunePreview {
  dryRun: boolean;
  total: number;
  byState: Record<string, number>;
  noHash: number;
  recoverable: number;
  shelves: number;
  deleted: number;
  tombstones: number;
  stale: number;
  backupPath: string;
  note: string;
}

/** 清空壳的结果（后端 `PruneStat`） */
export interface PruneStat {
  shelves: number;
  deleted: number;
  dryRun: boolean;
}

/** 对账进度（**一次一批**，前端循环调直到 done） */
export interface RecountProgress {
  shelf: number;
  processed: number;
  live: number;
  total: number;
  done: boolean;
}

/** 修复报告（后端 `RepairOut`） */
export interface RepairReport {
  hashed: number;
  rebound: number;
  reboundByTriple: number;
  skippedNoHash: number;
  skippedAmbiguous: number;
  batches: number;
}

/** 落盘前体检：给「>100 个 / >2GB」与「同名三选」用 */
export interface MovePlan {
  files: number;
  bytes: number;
  /** 目标目录里已有同名的项（只列名字） */
  conflicts: string[];
  crossVolume: boolean;
  dirs: string[];
}

export interface ItemStat {
  files: number;
  bytes: number;
}

/** 同名冲突策略：跳过 / 保留两者 / 替换（替换会先把旧文件送回收站） */
export type MovePolicy = "skip" | "keep_both" | "replace";

export interface MoveOutcome {
  moved: number;
  skipped: string[];
  renamed: string[];
  replaced: string[];
}

/** 数据文件夹配置（设置面板「素材库文件夹」那一块）。
 *  `effectiveDir` 是**真正在用**的目录：自定义不可用时后端已回退成默认，
 *  界面显示它而不是 current —— 用户看到的必须是事实。 */
/**
 * 全库缩略图预热的进度。
 *
 * 预取只管「下一屏」，第一次打开很久没看的目录仍然要现做图。
 * 预热在后台把整个库按当前档位生成一遍，跑完之后**任何位置都是立刻出来**。
 * `running=false` 且 `done===total` 就是"全库已就绪"。
 */
export interface WarmProgress {
  running: boolean;
  done: number;
  total: number;
}

export interface DataRootInfo {
  defaultDir: string;
  effectiveDir: string;
  enabled: boolean;
  current: string | null;
  dirs: string[];
  max: number;
}

/**
 * 目录体检：用户选完「数据文件夹」后先看一眼里面有什么。
 *
 * 为什么需要：2026-11-16 用户把**素材库根**设成了数据文件夹，以为「设好了素材库」，
 * 回主界面只有 0/3 和空状态 —— 「设置了文件库但没有任何效果」。
 * 名字叫「数据文件夹」，用户理解成「我的素材放哪」；词改了还不够，得当场问一句。
 */
export interface DirProbe {
  /** 近层里的图片张数（数到上限就停） */
  images: number;
  videos: number;
  /** 顶层条目数 */
  entries: number;
  /** 里面已经有 index.db —— 这个目录以前被当过数据目录 */
  hasIndexDb: boolean;
}

/** 后台移动的逐项进度（`move://progress`） */
export interface MoveProgress {
  done: number;
  total: number;
  current: string;
}

/** 后台移动的收尾（`move://done`）：ok=false 时 message 就是给人看的原因 */
export interface MoveResult {
  ok: boolean;
  message: string;
  outcome: MoveOutcome | null;
}

export interface ScanProgress {
  dirs: number;
  files: number;
  current: string;
  done: boolean;
}

export interface ScanResult {
  ok: boolean;
  message: string;
  stats: { dirs: number; files: number; images: number; elapsedMs: number };
}

export interface Source {
  readonly desktop: boolean;
  roots(): Promise<DirNode[]>;
  /** 已加入的库根数量（最多 3 个库，与 FontManager 的多库上限一致） */
  libCount(): Promise<number>;
  /** 内置库路径（软件自己的截图目录）：不占 3 个名额、不能移除、永远显示 */
  builtinRoots(): Promise<string[]>;
  /** 从素材库移除一个库根：只摘注册，库里的 `.AssetManager` 一个字节都不动 */
  removeLib(path: string): Promise<number>;
  /**
   * 切库：把"当前库"切到这条路径所在的库。
   * 每个库自带一套标签/分组（存在库自己的 `.AssetManager` 里），
   * 切完必须重拉 tags / groups，否则会看到上一个库的标签。
   */
  setCurrentLib(path: string): Promise<boolean>;
  children(parent: number | null): Promise<DirNode[]>;
  /**
   * **内置默认自动标签** + 使用数（AM-0015）：`fmt:` / `kind:` / `place:` / `orient:` /
   * `size:` 五个维度，**跨库相加**（点开它也是跨库筛，数字必须对得上）。
   *
   * 与 `shelfTagTree` 里的 `kind='rule'` 用户规则 shelf 是**两套东西**：
   * 内置的不写库、不进 `shelves`，随时按素材列重算；计数为 0 的桶不返回。
   */
  autoTags(): Promise<TagCount[]>;
  /**
   * 某个素材的自动标签推导（AM-0015）：`autotag::derive` + 「手工优先」。
   *
   * `manual` = 这个素材已有的手工标签 —— 同一维度手打过任意值，该维度的自动值让位。
   * 带 `reason`（"凭什么"），详情面板悬停要看。
   */
  autoTagsFor(a: Asset, manual: string[]): Promise<AutoTag[]>;
  /**
   * 按目录 id 取一个节点（AM-0017）。行不在了（外部删了这个文件夹）→ `null`。
   *
   * 只用来回答一个问题：「我当前选中的那个目录还在不在？」——
   * 不在了就回退到父目录 / 库根，别让列表对着一个已经不存在的目录发查询。
   */
  dirNode(id: number): Promise<DirNode | null>;
  list(q: Query): Promise<Asset[]>;
  total(): Promise<number>;
  thumb(a: Asset, px: number): string;
  /** 启动后台扫描（立刻返回，进度走 scan://progress 事件） */
  scanStart(path: string): Promise<void>;
  /**
   * 预取一批缩略图（后台低优先，命中缓存直接跳过）。
   * 滑动时的等待感来自「滚到哪才开始生成」—— 提前一屏做好，滑过去就是缓存命中。
   */
  prefetchThumbs(ids: number[], px: number): Promise<void>;
  /** 后台把全库缩略图预生成一遍（低优先、可停、有进度） */
  warmThumbs(px: number): Promise<WarmProgress>;
  warmStop(): Promise<WarmProgress>;
  warmStatus(): Promise<WarmProgress>;
  /** 取消正在跑的扫描（已入库的部分保留） */
  scanCancel(): Promise<boolean>;
  /** 移动前体检：体量、同名冲突、是否跨盘 */
  movePlan(paths: string[], target: string): Promise<MovePlan>;
  statPaths(paths: string[]): Promise<ItemStat>;
  /** 批量的体量（删除前确认用） */
  /** 拖出窗口：出去的是磁盘原文件（CF_HDROP / OLE） */
  dragOut(paths: string[], previewId?: number | null): Promise<void>;
  /** 监听一批目录（非递归）。返回真正盯上的数量 */
  watch(dirs: string[]): Promise<number>;
  /**
   * 删除一个**子文件夹**（AM-0025）：整夹（含内容）→ Windows 回收站 + 摘索引。
   *
   * 后端失败关闭（库外 / 不是目录 / 等于库根一律拒绝并抛错）。
   * `kind: "gone"` 不是错：目录本来就不在盘上了 → 只摘了索引。
   */
  deleteDir(path: string): Promise<DirDeleteOutcome>;
  reveal(path: string): Promise<void>;
  /** 用系统默认程序打开**原文件**（不是缩略图） */
  openDefault(path: string): Promise<void>;
  /** 把**原文件**放进剪贴板（CF_HDROP，可粘到资源管理器 / PS） */
  copyFile(paths: string[]): Promise<void>;
  /** 最近 `ms` 内真人按下的键是不是 `vk`（注入的键不算；判不了时后端放行）。
   *  Ctrl+C →「复制原文件」的第一道闸，见 `core/src/keywatch.rs`。 */
  keyRecent(vk: number, ms?: number): Promise<boolean>;
  /** 主窗 Ctrl+C 被**前端前置闸**挡下时留一行痕（只写 runtime.log，不参与放行）。
   *  没有它，「按了没反应」在日志里与「根本没按」长得一样（AM-0038）。 */
  copyTrace(reason: string): Promise<void>;
  rename(path: string, name: string): Promise<string>;
  mkdir(parent: string, name: string): Promise<string>;
  move(paths: string[], target: string, policy?: MovePolicy): Promise<MoveOutcome>;
  /** 批量设评分（0–5，0 = 清掉）；返回真正改动的条数 */
  setRating(ids: number[], rating: number): Promise<number>;
  /** 写注释（空串 = 清空） */
  setNote(id: number, note: string): Promise<void>;
  /** 写来源 URL（空串 = 清空） */
  setSource(id: number, url: string): Promise<void>;
  /** 用系统浏览器打开链接（只放行 http/https） */
  openUrl(url: string): Promise<void>;
  /* ---------------- 分类（0.8：shelves 一套，取代 coll/snapshot/tag 三套） ----------------
     数据层只有这两张表：`shelves`（本体）+ `shelf_items`（成员）。四种 kind：
     group / snap / tag / rule。**成员只按页取**（INV-06 P5），不取全量数组。 */

  /** 列分类（kind 省略 = 四种全要）。计数读物化列 `itemCnt/liveCnt/ruleCnt`，不扫表 */
  shelfList(kind?: ShelfKind | null): Promise<ShelfRow[]>;
  /** 新建分类。返回 id。`rule` 只有 kind='rule' 需要（且必须非空） */
  shelfCreate(
    kind: ShelfKind,
    name: string,
    color?: string | null,
    grp?: number | null,
    rule?: AutoRule | null,
  ): Promise<number>;
  shelfRename(id: number, name: string): Promise<void>;
  /** 删分类。`backup` 默认 true：先写 `<data>/backup/shelf-del-*.json` 再删 */
  shelfDelete(id: number, backup?: boolean): Promise<void>;
  shelfSetColor(id: number, color: string | null): Promise<void>;
  /** 把标签放进标签分组（null = 未分组） */
  shelfSetGroup(id: number, grp: number | null): Promise<void>;
  /** 读自动规则（kind='rule' 才有；其余 null） */
  shelfGetRule(id: number): Promise<AutoRule | null>;
  /** 写自动规则（写非空规则 = 这条分类变成 rule） */
  shelfSetRule(id: number, rule: AutoRule): Promise<void>;
  /** 从一个分类复制出另一个（规则可显式物化）。返回新行 */
  shelfCopy(src: number, dstKind: ShelfKind, name: string): Promise<ShelfRow>;
  /** 计数明细（含三类占位分别多少） */
  shelfStats(id: number): Promise<ShelfStats>;
  /** 一棵完整的标签树（分组 + 未分组，一次取完） */
  shelfTagTree(): Promise<ShelfTagTree>;
  /** 标签分组清单（只装标签的容器） */
  shelfGroupList(): Promise<ShelfGroupRow[]>;
  shelfGroupNew(name: string): Promise<number>;
  shelfGroupRename(id: number, name: string): Promise<void>;
  shelfGroupSetColor(id: number, color: string | null): Promise<void>;
  shelfGroupDelete(id: number): Promise<void>;

  /** 一页成员（含占位状态）。`limit` 后端会夹到 [1,2000]；不许传超大值取全量 */
  shelfItemsPage(id: number, cursor?: number | null, limit?: number | null): Promise<ShelfPage>;
  /** 规则型（`kind='rule'`）一页命中（跨库合并；游标是不透明字符串，只回传上次的 nextRuleCursor） */
  shelfRulePage(id: number, cursor?: string | null, limit?: number | null): Promise<ShelfPage>;
  /**
   * 分类视图内带筛选 / 排序的一页（AM-0031）：成员型与规则型都走这条。
   * 条件全空且 `sort === "seq"` 时后端仍走默认路径（seq + 占位）；否则与主列表同一套
   * 筛选 / 排序 / 跨库分页，只返回活素材，游标回传上次的 `nextQueryCursor`。
   */
  shelfQuery(
    id: number,
    filter: ShelfFilter,
    cursor?: [number, number] | null,
    limit?: number | null,
  ): Promise<ShelfPage>;
  /** 加成员（带存在性过滤，跨库不再静默丢弃） */
  shelfItemsAdd(id: number, gids: number[]): Promise<ShelfAddReport>;
  /** 把另一个分类的成员整批加进来（对应旧「按标签批量加」） */
  shelfItemsAddFromShelf(dst: number, src: number, cap?: number | null): Promise<ShelfAddReport>;
  /** 把一条规则的命中集物化加进来（唯一允许物化规则的路径） */
  shelfItemsAddFromRule(dst: number, ruleShelf: number, cap?: number | null): Promise<ShelfAddReport>;
  /** 去成员，返回真正移除的条数 */
  shelfItemsRemove(id: number, gids: number[]): Promise<number>;

  /** 这张素材在哪些分类里（侧栏那一行） */
  shelvesOfAsset(gid: number): Promise<ShelfRow[]>;
  /** 一批素材各自的归类（右键菜单一次查完） */
  shelvesOfAssets(gids: number[]): Promise<AssetShelves[]>;
  /** 这张素材命中了哪些自动标签（按规则现算） */
  shelfRulesFor(gid: number): Promise<string[]>;

  /** 开分类灵感板（board key = `shelf:<id>`），返回上板张数 */
  shelfOpen(id: number): Promise<number>;
  /** 分类板里 Ctrl+V：存盘入库后加进这个分类，返回刚入库的那张 */
  shelfPaste(id: number): Promise<BoardPastedItem>;

  /* ---- 维护 / 破坏性（只准主窗调） ---- */
  /** 对账：**一次跑一批**（前端循环调到 done） */
  shelfRecount(id: number, batch?: number | null): Promise<RecountProgress>;
  /** 修复：补 hash + 认回失效 gid */
  shelfRepair(limit?: number | null): Promise<RepairReport>;
  /** 清空壳（kind<>'rule' 且无成员）。`dryRun` 默认 true */
  shelfPruneEmpty(dryRun?: boolean): Promise<PruneStat>;
  /** 清无主占位。**默认只预览**（PruneOpts.dryRun = true） */
  shelfPrunePlaceholders(opts: PruneOpts): Promise<PrunePreview>;
  /** 一键清空分类数据。`dryRun` 默认 true 只算条数 */
  shelfReset(scope: ResetScope, dryRun?: boolean): Promise<ResetPlan>;
  /** 从备份恢复（省略 path = 用最新一份） */
  shelfRestoreBackup(path?: string | null): Promise<RestoreReport>;
  /** 列 `<data>/backup` 下的备份 */
  shelfListBackups(): Promise<BackupEntry[]>;

  /** 移库前 dry-run */
  libRemovePlan(libId: number): Promise<LibRemovePreview>;
  /** 移库（真执行，只准主窗） */
  libRemove(libId: number, plan: LibRemovePlan): Promise<{ libId: number; membersDetached: number; filesTrashed: number; retryNeeded: boolean; backupPath: string }>;

  /* ---- 分类文件导出导入：schema 2 清单，走 `am_shelf_*`。
     原图打包（zip）0.8 不提供：后端恒返回 null，调用方据此提示"暂不提供"。 ---- */
  shelfExportManifest(id: number): Promise<string | null>;
  shelfExportZip(id: number): Promise<number[] | null>;
  shelfImportManifest(): Promise<ImportReport | null>;
  /** 合并 / 差集 → 新分类 id（union/diff） */
  shelfCombine(ids: number[], name: string, mode: "union" | "diff"): Promise<number>;
  /** 后台移动（跨盘「复制→删源」不再卡住界面）：立刻返回，
   *  进度走 `move://progress`，结束走 `move://done` */
  moveStart(paths: string[], target: string, policy?: MovePolicy): Promise<void>;
  remove(paths: string[]): Promise<number>;
  /**
   * 主窗会话级撤销 / 重做（AM-0023）：栈在 Rust core（`App.journal`，只内存，重启即空）。
   * `limit` = 撤销步数上限（来自 prefs）；空栈 → `{applied:false, message:""}`（静默）。
   */
  undo(limit?: number): Promise<UndoOutcome>;
  redo(limit?: number): Promise<UndoOutcome>;
  /** 缩略图缓存占用：[字节, 文件数] */
  cacheStat(): Promise<[number, number]>;
  /** 按 LRU 淘汰缓存；清理全部传 (0, 0)。返回 [淘汰前总量, 释放字节] */
  cacheGc(limit: number, target: number): Promise<[number, number]>;
  /** 索引与缓存所在的数据目录（设置 → 关于 里显示，不让用户去猜） */
  dataDir(): Promise<string>;
  /** 重建索引：清索引 + 全量重扫所有库根（进度走 scan://progress） */
  rebuildIndex(): Promise<void>;
  /** 导出**这一个库**的用户数据：`<库名>-userdata-<时间戳>.D-AssetManager`，返回落盘路径
   *  （用户在系统保存对话框里点了取消则返回 null）。
   *  `path` 不传 = 当前库。 */
  exportUserdata(path?: string | null): Promise<string | null>;
  /** 原生文件夹选择器；取消返回 null */
  pickFolder(title?: string): Promise<string | null>;
  /** 数据文件夹（索引 + 缩略图缓存）放哪：默认目录 / 自定义目录清单 */
  dataRoot(): Promise<DataRootInfo>;
  /** 看一眼目录里有什么（判断用户是不是把素材目录当成数据文件夹了） */
  probeDir(dir: string): Promise<DirProbe>;

  /* ---------------- 贴图 / 截图 / 剪贴板（0.10.0） ---------------- */
  /** 复制原文件（CF_HDROP） */
  peekCopyFile(paths: string[]): Promise<void>;
  /** 贴图不透明度（Ctrl+滚轮），写进存档 */
  peekOpacity(v: number): Promise<void>;
  /** 贴图换图后把存档指向新文件 */
  peekTrack(path: string, gid: number): Promise<void>;
  /** 「阴影」全局开关：后端存状态并广播 `peek:frame` 给所有贴图窗口 */
  peekSetFrame(on: boolean): Promise<void>;
  /** 文本进剪贴板（复制显示尺寸这种） */
  clipText(text: string): Promise<void>;
  /** 另存为，返回最终路径（取消 = null） */
  saveAs(src: string, suggest?: string): Promise<string | null>;
  /** 贴图右键「以原始尺寸存到截图库」：原样复制进 screenshots，返回落地路径 */
  peekSaveLib(path: string): Promise<string>;
  /** 把当前主题告诉后端：贴图窗口建窗时要用它决定右键菜单的深浅 */
  setUiTheme(theme: "light" | "dark"): Promise<void>;
  /** F3：剪贴板图片贴到屏幕（进历史，最多 10 张） */
  clipPeek(): Promise<void>;
  /** 剪贴板历史：`[路径, 宽, 高]`，最新在前 */
  clipHistory(): Promise<[string, number, number][]>;
  /** F1：开始截图（永远进截图界面，不自动交付任何东西） */
  snipStart(): Promise<void>;
  /** 裁出选区（CSS 像素）→ `[dataURL, 物理宽, 物理高]`，给 canvas 当底图 */
  snipCrop(
    x: number,
    y: number,
    w: number,
    h: number,
    scale: number,
  ): Promise<[string, number, number]>;
  /** 交付合成好的整张图（含标注）。action: copy | save | saveas | peek | board */
  /** `from` 只进日志（哪个入口触发的交付），用来追"自动复制"这类问题 */
  snipFinish(
    png: string,
    action: "copy" | "save" | "saveas" | "peek" | "board",
    from?: string,
    /** 贴图落点：选区在虚拟桌面上的物理 `[x, y, w, h]`（同尺寸同位置） */
    place?: [number, number, number, number] | null,
    /**
     * 只有 `board` 用：目标板 key（`tag:x` / `coll:N` / `snap:N`）。
     * **必须可选**：老 WebView 路径（`Snip.tsx`）只传 4 个参数，且它一个字符都不改（AC-14）。
     * `source.ts` 统一把它写成 `target ?? null`，两条路径都满足。
     */
    target?: string | null,
  ): Promise<string | null>;
  snipCancel(): Promise<void>;
  /** 覆盖层底图上屏后调它，窗口这时才显示（先显示会黑闪一下） */
  snipReady(): Promise<void>;
  /** 整张截图的 data URL（同源，可 getImageData：放大镜 / 马赛克 / 导出都要用） */
  snipFull(): Promise<string>;
  /** 光标按像素微调（截图时 W/A/S/D 用） */
  cursorStep(dx: number, dy: number): Promise<void>;
  /** 光标底下的顶层窗口矩形（CSS 像素，相对覆盖层）；桌面/找不到 = null */
  snipWindowAt(
    x: number,
    y: number,
    scale: number,
  ): Promise<{ x: number; y: number; w: number; h: number } | null>;
  /** 注册系统级快捷键，返回注册失败的组合 */
  hotkeysSet(list: [string, string][]): Promise<string[]>;

  /* ---------------- 贴图窗口（0.9.0） ---------------- */
  /** 开一扇无边框窗口，`ids` 是整个浏览集合，`index` 是当前那张 */
  peekOpen(ids: number[], index: number, longEdge?: number): Promise<void>;
  /** 缩放窗口本身（连窗口一起缩放，锚定中心） */
  peekZoom(step: number): Promise<void>;
  /** 按新图比例改窗口尺寸（长边不变） */
  peekRatio(w: number, h: number): Promise<void>;
  /** 当前窗口位置（物理像素）—— 贴图自己拖动时要用它当基准 */
  peekPos(): Promise<[number, number] | null>;
  /** 把窗口挪到 (x, y)（物理像素）。系统拖动会被 Aero Snap 吸在屏幕边，所以自己拖 */
  peekMove(x: number, y: number): Promise<void>;
  peekClose(): Promise<void>;
  /** 开一块灵感板：该标签下所有素材铺到无限画布上。返回张数（0 = 已有那块被聚焦） */
  boardOpen(tag: string, title?: string): Promise<number>;
  boardClose(): Promise<void>;
  /** 收起这块板（`hide()`，不是关）：窗口和画布状态都留着，再从主窗开同一标签就回来 */
  boardHide(): Promise<void>;
  /** 置顶开关（只作用于当前这块板子的窗口会话，不落盘）。返回后端认下的值 */
  boardTop(on: boolean): Promise<boolean>;
  /** 问后端当前窗口的真实置顶状态（前端不用本地默认值猜） */
  boardIsTop(): Promise<boolean>;
  /** 最大化 / 还原**调用它的那个窗口**（主窗与板窗共用同一个命令，后端按调用窗口操作） */
  winToggleMax(): Promise<void>;
  /** 问**调用它的那个窗口**是不是已最大化。两个消费方：
   *  主窗（`.app-frame` 最大化时圆角归零）、板窗（按钮图标切换 + 抹掉四周 3px 边距）。
   *  为什么不用 `getCurrentWindow().isMaximized()`：附属窗**不下发**该 ACL 权限
   *  （`capabilities/aux-windows.json` 的设计前提：窗口操作一律走自定义命令）。 */
  winMaxed(): Promise<boolean>;
  /**
   * 灵感板里 Ctrl+V：剪贴板图片存进**程序目录\screenshots**、入库、打上这块板的标签，
   * 返回刚入库的那张（前端直接贴到视口中心）。
   */
  boardPaste(tag: string): Promise<BoardPastedItem>;
  /**
   * 「加到灵感板」的候选列表：**只列当前开着**的板（≤3，最近打开的那块在前）。
   *
   * 为什么单开一条命令：贴图窗和原生覆盖层都要这份列表。原生覆盖层直接在 Rust 里取
   * （`snip_begin` 采集一次塞进 `snip_native::SnipTargets`，不走 IPC）；贴图窗是 WebView，
   * 只能走这条命令 —— 所以它必须登记进 `ipc_guard.rs` 的 `PEEK` 白名单，否则进 ENFORCE
   * 模式就是"静默失效"（点了没反应、日志里只有一行拒绝）。
   */
  deliverTargets(): Promise<DeliverTargets>;
  /**
   * 贴图窗 → 板：把一个**已经在素材库里**的文件挂到某块板上（只建成员关系，不搬文件）。
   *
   * 失败语义（设计 §5.2）：文件不在任何库里 → 抛一句能照做的话
   * （"这张图还不在素材库里：先右键『存到素材库』再挂板"），**不许静默**。
   */
  boardMount(board: string, path: string): Promise<BoardMounted>;

  /* ---------------- 全局命令面板（Ctrl+K，0.7.0） ----------------
     面板是一扇独立小窗：它自己不能读库，候选（分组 / 快照）由后端现算现给。
     四条命令都在 `ipc_guard.rs` 的 PALETTE 白名单里。 */
  /** 面板要搜的两类东西。**每次唤起都重拉**（面板窗口常驻，缓存会列出已删的分组） */
  paletteData(): Promise<PaletteData>;
  /** 收起面板（Esc / 选中一条之后）。窗口留着复用 */
  paletteClose(): Promise<void>;
  /** 收起面板并把主窗拉到前台（"打开主页面"那一行） */
  paletteMain(): Promise<void>;

  /**
   * 双击 / 命令行传进来的导出文件：后端按**内容**判类型再导入。
   * `.P` 包会先让用户选解压目录 —— 那一步取消返回 null（不算错误）。
   */
  openImportFile(path: string): Promise<ImportReport | null>;
  /**
   * 把一批**任意格式**的文件复制进 `target`（必须是库里的目录）并入库。
   * `target` 后端会再校验一次，传库外路径会被拒绝。
   */
  importFiles(paths: string[], target: string): Promise<ImportFilesReport>;
  /** 选文件（不限格式）→ 复制进 `target`。取消 = null */
  pickAndImport(target: string): Promise<ImportFilesReport | null>;
  /** 导出资产包（**整个当前素材库**）。`path` 用来定位库，取消 = null */
  exportPackage(path?: string | null): Promise<PackageOut | null>;
  /**
   * 整库导成**普通 zip**（原图按库内相对路径 + `_AssetManager/` 里的软件数据），
   * 文件名带年月日；超过单包上限自动分片。`path` 用来定位库，取消 = null。
   */
  exportLibraryZip(path?: string | null): Promise<LibraryZipOut | null>;
  /** 灵感板摆位：读上次摆的位置/尺寸/组/**旋转角**（`[gid,x,y,w,h,grp,rot]`）。读不到就空 */
  boardLayout(board: string): Promise<[number, number, number, number, number, number, number][]>;
  /**
   * 往板上**拖文件进来**：只收已入库的（不在库里的如实报原因，不静默丢）。
   * 返回 `[能上板的条目, 不能上板的原因]`
   */
  boardAddPaths(paths: string[]): Promise<[BoardItemDto[], string[]]>;
  /** 灵感板摆位：记住这几张（松手时逐张写） */
  boardPlace(
    board: string,
    rows: [number, number, number, number, number][],
  ): Promise<number>;
  /**
   * 灵感板旋转角（AM-0014）：`rows = [[gid, rot_deg], …]`，只写 `board_items.rot`。
   * 只更新已摆位的行（返回受影响行数）—— **不改 x/y/w/h**（绕盒子中心转）。
   */
  boardRotPut(board: string, rows: [number, number][]): Promise<number>;
  /** 灵感板便签：读这块板上所有文字注释（含字体外观与组号） */
  boardNotes(board: string): Promise<BoardNote[]>;
  /**
   * 灵感板便签：新建（`nid = null`）或更新一张，返回 nid。
   * `look = null` 保留原字体外观（含横竖排）。
   * `rot`（AM-0020）：`undefined / null` = **保留库里原值**（新建的行吃 `DEFAULT 0`），
   * 只有"旋转落手"才传一个角度过来。
   */
  boardNotePut(
    board: string,
    nid: number | null,
    x: number,
    y: number,
    w: number,
    h: number,
    text: string,
    look: {
      font: string;
      fs: number;
      color: string;
      bold: boolean;
      /** 竖排（Photoshop 直排文字）：回车往左开新列 */
      vert: boolean;
    } | null,
    rot?: number | null,
  ): Promise<number>;
  /** 灵感板便签：删一张 */
  boardNoteDel(board: string, nid: number): Promise<number>;
  /** 灵感板关联线：读这块板上所有线（按 lid 升序） */
  boardLinks(board: string): Promise<BoardLink[]>;
  /**
   * 灵感板关联线：落一条。`lid = null` 新建（后端发号并返回），给 lid 则**改挂同一行**。
   * key 同一套编码：图片 = `gid`（正），文字框 = `-nid`（负）。
   * `aT / bT` 传 `null` = 该端自动（最短连线）；传 0..1 = 手动钉死位置。
   */
  boardLinkPut(
    board: string,
    lid: number | null,
    aKey: number,
    aSide: LinkSide,
    aT: number | null,
    bKey: number,
    bSide: LinkSide,
    bT: number | null,
  ): Promise<number>;
  /** 灵感板关联线：删一条 */
  boardLinkDel(board: string, lid: number): Promise<number>;
  /**
   * 灵感板关联线：改颜色（AM-0014）。`color = ""` 恢复默认（`var(--accent)`），
   * 否则必须 `#rrggbb`（非法值后端拒绝 → Promise reject，调用方要回滚）。
   */
  boardLinkColor(board: string, lid: number, color: string): Promise<number>;
  /** 灵感板打组 / 解组：`grp = -1` 新建（后端发号并返回），`0` 解组 */
  boardGroup(board: string, keys: number[], grp: number): Promise<number>;
  /** 本机已安装的字体族名（灵感板文本框的字体下拉） */
  systemFonts(): Promise<string[]>;
  peekTop(on: boolean): Promise<boolean>;
  /** 图已经画上去了 → 才让后端把窗口显示出来（否则建窗时会闪一下默认底色） */
  peekReady(): Promise<void>;

  /* ---------------- T24 主色板 / T25 查重 / T26 引用 / T33 批量重命名 ---------------- */
  /** 按一批全局 id 取素材（查重/引用面板要显示缩略图） */
  assetsByIds(ids: number[]): Promise<Asset[]>;
  /** 各色桶的素材数（颜色筛选的口径） */
  colorCounts(): Promise<[string, number][]>;
  /** `[缺主色板, 缺全文件哈希]` */
  metaMissing(): Promise<[number, number]>;
  /** 补算主色板：返回 `[本次补了, 还剩]` */
  fillPalette(limit?: number): Promise<[number, number]>;
  /** 精确重复：`[重复组, 还剩多少文件没算哈希]` */
  dupesExact(limit?: number): Promise<[DupGroup[], number]>;
  dupesSimilar(maxDist?: number, limit?: number): Promise<SimilarPair[]>;
  /** 扫一批工程文件的引用：`[扫了几个, 记下几条]` */
  refsScan(limit?: number): Promise<[number, number]>;
  /** `[引用总数, 丢失条数]` */
  refsSummary(): Promise<[number, number]>;
  brokenRefs(limit?: number): Promise<RefItem[]>;
  refsOf(id: number): Promise<RefItem[]>;
  refsUsing(id: number): Promise<RefItem[]>;
  renamePlan(ids: number[], rule: RenameRule): Promise<RenameItem[]>;
  renameApply(items: [number, string][]): Promise<RenameResult>;
  /** 每个库的独立 DB 文件：`[库根, 文件路径, 字节]` */
  libFiles(): Promise<[string, string, number][]>;
  /** 缩放另存（T38）。maxEdge=0 表示只转格式。取消返回 null */
  resizeSave(path: string, maxEdge: number, format?: string): Promise<ResizeOut | null>;
  /** 读 EXIF 拍摄信息（T41）；读不到返回 null */
  exif(path: string): Promise<ExifInfo | null>;
  /** 写配置。**下次启动生效**；`copyIndex` 为真时顺带把索引复制过去。
   *  `force` 为真 = 用户已经看过「这看起来是素材目录」的提示，仍要用它当数据位置 */
  setDataRoot(input: {
    enabled: boolean;
    current: string | null;
    dirs: string[];
    copyIndex: boolean;
    force?: boolean;
  }): Promise<string>;
  /** 重启软件（换数据文件夹后立刻生效） */
  relaunch(): Promise<void>;
  /** 打开系统回收站 */
  openRecycle(): Promise<void>;
  /* 应用内回收站（0.1.6）：删除=搬进 <data>/trash，下面四个管列表与清账 */
  trashList(): Promise<TrashEntry[]>;
  /** 回收站条目的预览地址（顺序与入参一致；`null` = 文件已经不在了）。
   *  只认账本里的 id —— 回收站里的文件已经不是素材，`thumb://` 取不到。 */
  trashMedia(ids: string[]): Promise<(string | null)[]>;
  /* ---- 界面偏好 / 缩放 / 自启（0.3.30） ----
     缩放和托盘这几项必须让**后端也存一份**：启动时最小化、关闭拦截都发生在
     webview 起来之前，后端读不到 localStorage（见 main.rs 的 UiPrefs 注释）。 */
  /** 把「关闭到托盘 / 启动时最小化 / 缩放 / 回收站保留天数」同步给后端。
   *
   *  AM-0042 起这是**逐键补丁**语义（后端 `am_ui_prefs_set` 本来就是按 key 合并的）：
   *  字段全部可选，**只传要改的那几个键**，没传的保持后端原值。
   *  插件中心面板自动更新开关就只传 `pluginCenterAutoUpdate` 一个键 —— 整包覆盖写
   *  会把 `workshopInstalled` 这类只有后端会写的键带偏（坑 #191）。 */
  uiPrefsSet(p: {
    closeToTray?: boolean;
    startMinimized?: boolean;
    uiScale?: number | null;
    trashRetentionDays?: number;
    /** 窗口外阴影色，`""` = 跟随主题 */
    shadowColor?: string;
    /** 贴图默认尺寸：`original` = 按图像素 1:1（默认）；`fixed` = 旧默认长边 */
    peekSize?: "original" | "fixed";
    /** 撤销步数（AM-0023）：1–100，默认 10；灵感板与主窗口共用（板窗读不到主窗
     *  localStorage，只能从 `ui-prefs.json` 拿）。 */
    undoSteps?: number;
    /** AM-0042：插件中心面板自动更新总闸（默认 true） */
    pluginCenterAutoUpdate?: boolean;
  }): Promise<void>;
  /** 独立 webview 读后端那份界面偏好（AM-0023：板窗用它读 `undoSteps`；
   *  `initShadowColor` 也走同一条命令）；AM-0042 起多带 `pluginCenterAutoUpdate`。 */
  uiPrefsGet(): Promise<{
    undoSteps?: number;
    shadowColor?: string | null;
    pluginCenterAutoUpdate?: boolean;
  }>;
  /** 独立 webview 读阴影色 + 订阅主窗改色；返回取消监听 */
  initShadowColor(): () => void;
  /** 设缩放；传 null = 自动。返回**实际生效**的倍率（前端拿它显示"当前 100%"） */
  setUiScale(scale: number | null): Promise<number>;
  setAutostart(on: boolean): Promise<void>;
  getAutostart(): Promise<boolean>;
  /** 还原（`to` 给了就还原到那个目录，不给回原位置） */
  trashRestore(ids: string[], to?: string): Promise<number>;
  trashPurge(ids: string[]): Promise<number>;
  trashEmpty(): Promise<number>;

  /* ---------------- 检查更新（0.1.35） ----------------
     三条边界与后端 update.rs 顶部一致：检查只读、下载必须过哈希、安装只给
     「按用户安装」的 NSIS 版。前端只负责把用户点的那一下串起来。 */
  /** 查最新版本。`force` = 用户手点的，跳过后端 10 分钟进程内缓存 */
  updateCheck(force?: boolean): Promise<UpdateInfo>;
  /**
   * 下载安装包到本地缓存目录，返回落盘路径；sha256 对不上后端会删掉并抛错。
   * `assetId` 是 GitHub Asset 的数字 id（直链限流时的兜底通道）。
   */
  updateDownload(url: string, name: string, sha256: string, assetId: number): Promise<string>;
  /** 校验 + 静默安装并重启；`version` 只用于回显"正在装的是哪一版" */
  updateInstall(path: string, sha256: string, version?: string): Promise<void>;

  /* ---------------- 插件系统（AM-0039 · M1） ----------------
     契约见 `docs/plugins.md`：插件是进程外程序，主机只负责起停 / 菜单 / 一条 JSON 行协议。
     `M1` 没有本地 HTTP API、没有权限令牌，`permissions` 只是展示。 */
  /** 扫插件目录拿全量清单（坏 manifest 后端已跳过并记日志） */
  pluginsList(): Promise<PluginInfo[]>;
  /** 起停一个插件并落盘偏好（启不起来会 reject，前端 toast 里带人话原因） */
  pluginSetEnabled(id: string, on: boolean): Promise<PluginInfo>;
  /** 选一个插件 zip；取消 = null */
  pluginPickZip(): Promise<string | null>;
  /** 从 zip 装插件（同 id 原地覆盖、数据文件保留）；返回装完后的该插件信息 */
  pluginInstallZip(path: string): Promise<PluginInfo>;
  /** 打开 `<数据目录>/plugins` */
  pluginOpenDir(): Promise<void>;
  /** 在资源管理器里定位某个插件的目录 */
  pluginOpenOneDir(id: string): Promise<void>;
  /** 往插件 stdin 写一行 `invoke`（菜单点击 = 这一条） */
  pluginInvoke(id: string, hook: string, payload: Record<string, unknown>): Promise<void>;
  /** 用系统默认程序打开插件日志（还没有日志会 reject） */
  pluginOpenLog(id: string): Promise<void>;
  /** AM-0055：当前生效的宿主交互绑定表（open / thumb / hotkeys） */
  pluginBindings(): Promise<PluginBindingsMap>;
  /** AM-0055：双击查看 —— 让 `open` 绑定的插件准备面板；返回插件 id，面板就绪走 `plugin:panel` 事件 */
  pluginViewerOpen(asset: Record<string, unknown>, requestId: string): Promise<string>;

  /* ---- 本地 API（AM-0045 · M2）---- */
  apiGet(): Promise<ApiConfig>;
  apiSetEnabled(enabled: boolean): Promise<ApiConfig>;
  apiSetPort(port: number): Promise<ApiConfig>;
  apiResetToken(): Promise<ApiConfig>;
  apiSetDangerous(on: boolean): Promise<ApiConfig>;
  apiSetAllowedClients(clients: string[]): Promise<ApiConfig>;

  /* ---- 插件运行时管理（AM-0045 · M5）---- */
  runtimesStatus(): Promise<RuntimeStatus[]>;
  runtimesRemoteVersions(): Promise<Record<string, string>>;
  runtimeDownload(kind: string): Promise<void>;
  runtimeDelete(kind: string): Promise<void>;

  /* ---------------- 插件中心面板（AM-0042 · M3） ----------------
     5 条命令全部在主窗调用（`ipc_guard.rs` 的 MAIN_ONLY）；**面板（app/src/workshop/*）
     一条 IPC 都不调**，它只跟本机回环服务说话（见 design §8 第 2 条）。 */
  /** 面板装了没有（后端双信号：prefs 标记 **且** `<data>/workshop/workshop.html` 真在） */
  workshopPanelStatus(): Promise<WorkshopPanelStatus>;
  /** 下载并安装面板（失败 reject；进度走 `workshop:progress` Tauri 事件） */
  workshopPanelDownload(): Promise<WorkshopPanelStatus>;
  /** 卸载面板（只删面板本身，不动已装插件）；重装后清缓存、重置首次导览 */
  workshopPanelUninstall(): Promise<WorkshopPanelStatus>;
  /** 自动更新节拍（闸门全在后端：开关 / 未装 / 6h TTL / 互斥；失败也 resolve，`error` 带原因） */
  workshopPanelAutoUpdate(): Promise<PanelUpdateOutcome>;
  /** 打开（或唤起）面板独立窗口；`lang` = 主包当前语言（9 语） */
  workshopOpenPanel(lang: string): Promise<void>;
}

/* ---------------- 插件（AM-0039） ---------------- */

/** `menus[].on`：素材右键 →「插件 ›」/ 设置页里该插件那一行的右键 */
export interface PluginMenu {
  title: string;
  on: string;
}

/** 插件自述运行环境（技术名词，不翻译；界面拿它拼悬停提示） */
export interface PluginRequirements {
  runtime?: string | null;
  libraries: string[];
  system: string[];
  platforms: string[];
  note?: string | null;
}

/** 设置面板声明（M1 只做展示 + 发 hook，不替插件画界面） */
export interface PluginSettings {
  title?: string | null;
  hook: string;
}

/** AM-0055：插件热键声明（`key` 如 `Ctrl+Alt+E`；`action` 缺省 `default`） */
export interface PluginHotkey {
  key: string;
  action: string;
  label?: string | null;
}

/** AM-0055：插件清单里的宿主交互绑定（全部可选；老插件为空表） */
export interface PluginBindings {
  /** 双击素材时由本插件在查看窗口打开：扩展名（小写、无点） */
  open: string[];
  /** 缩略图兼容插件：每插件只保留 1 个扩展名（一个后缀一个插件） */
  thumb: string[];
  hotkeys: PluginHotkey[];
}

/** 生效绑定表（`am_plugin_bindings`）：扩展名 → 插件 id；只含 enabled ∧ running 的插件 */
export interface PluginBindingsMap {
  open: Record<string, string>;
  thumb: Record<string, string>;
  hotkeys: PluginHotkeyBinding[];
}

export interface PluginHotkeyBinding {
  pluginId: string;
  key: string;
  action: string;
  label?: string | null;
}

/** `plugin:panel` 事件：查看窗口里要内嵌的插件面板（或错误码） */
export interface PluginPanelEvent {
  pluginId: string;
  requestId: string;
  url?: string;
  title?: string | null;
  error?: string;
}

/** 与后端 `plugins::PluginInfo`（serde camelCase）一一对应 */
export interface PluginInfo {
  id: string;
  name: string;
  version: string;
  summary: string | null;
  description: string | null;
  /** 过完 `PERMS` 白名单之后的实际生效集合（M1 只是展示） */
  permissions: string[];
  hooks: string[];
  menus: PluginMenu[];
  settings: PluginSettings | null;
  /** AM-0055：归一化后的绑定声明 */
  bindings: PluginBindings;
  dir: string;
  enabled: boolean;
  running: boolean;
  /** 为什么起不来（不兼容 / 缺解释器 / 上次崩溃）—— 人话 */
  error: string | null;
  /** `python` / `node` / `exe` / `unknown` */
  interpreter: string;
  /** 插件自带解释器（`interpreterPath`） */
  bundled: boolean;
  /** 这台机器现在有没有能跑它的解释器（只探活，不启动） */
  runtimeReady: boolean;
  requirements: PluginRequirements | null;
  /** 崩溃 / 失败时日志里最后一条像错误的行 */
  lastLog: string | null;
}

/* ---------------- 本地 API（AM-0045 · M2） ---------------- */

/** 与 Rust `api::ApiConfig` 一一对应（camelCase）—— 也是 `<data>/api.json` 的形状 */
export interface ApiConfig {
  enabled: boolean;
  /** 期望端口：0 = 自动 */
  requestedPort: number;
  token: string;
  dangerous: boolean;
  /** 允许谁做重大操作（小写）：api / mcp / api:名字 / mcp:名字 / 插件 id */
  dangerousAllow: string[];
  /** 实际监听端口（0 = 没在跑） */
  port: number;
  pid: number;
  version: string;
  running: boolean;
  /** 指定端口被占用，已退回随机端口 */
  portFallback: boolean;
}

/* ---------------- 插件运行时管理（AM-0045 · M5） ---------------- */

/** 与 Rust `runtimes::RuntimeStatus` 一一对应（camelCase） */
export interface RuntimeStatus {
  /** `python` | `node` */
  kind: string;
  /** 界面显示名：`Python` / `Node.js` */
  label: string;
  /** 托管目录（`<data>/runtimes/<kind>`）；null = 没装 */
  dir: string | null;
  /** 托管运行时的真实版本（跑 `--version` 探活）；探不出为 null */
  version: string | null;
  /** 托管运行时占用（MB，一位小数） */
  sizeMb: number | null;
  /** 系统里另有的解释器版本（不含托管目录） */
  systemVersion: string | null;
  /** 用到这个运行时的插件名（不带自带解释器的） */
  pluginsUsing: string[];
  /** 其中正在运行的数量 */
  pluginsRunning: number;
}

/** `runtime:progress`（AM-0045）事件载荷 */
export interface RuntimeProgress {
  kind: string;
  phase: "download" | "extract" | "done" | "error";
  received: number;
  total: number;
  percent?: number;
  error?: string | null;
}

/* ---------------- 插件中心面板（AM-0042 · M3） ---------------- */

/** 与 Rust `workshop::PanelStatus` 一一对应（camelCase） */
export interface WorkshopPanelStatus {
  installed: boolean;
  version: string | null;
  /** 面板目录（`<data>/workshop`） */
  dir: string;
}

/** 与 Rust `workshop::PanelUpdateOutcome` 一一对应（camelCase） */
export interface PanelUpdateOutcome {
  /** 这次是否真的联网查了（开关关 / 没装 / 6h 内 / 有一次在跑 → false） */
  checked: boolean;
  updated: boolean;
  from: string | null;
  to: string | null;
  version: string | null;
  /** 失败原因（只写诊断，不弹窗） */
  error: string | null;
}

/** `workshop:progress`（AM-0042）Tauri 事件的载荷。
 *
 *  `phase = "download" | "extract" | "done"`；`total` 未知时为 0（最后一帧 `done` 恒有
 *  `received === total === 实际字节数`）。**没有** `percent` 字段 —— 百分比由前端自己算。 */
export interface WorkshopProgress {
  phase: "download" | "extract" | "done";
  received: number;
  total: number;
}

/** 主窗撤销/重做的出参（AM-0023，与 `core::undo::UndoOutcome` 一一对应）。
 *
 * `applied=true` = 这一步执行成功（`message` 是给人看的一句话，空 = 不提示）；
 * `applied=false` 且 `message=""` = **空栈**（前端静默，不报红）；
 * `applied=false` 且有 `message` = 失败/冲突（红字显示，条目已退回原栈）。 */
export interface UndoOutcome {
  applied: boolean;
  message: string;
}

/** 用户偏好：所有改动即时生效（与 FontManager 同一纪律，没有「保存」按钮），落在 localStorage */
export interface Prefs {
  /** 默认缩略图档位 0/1/2 = 小/中/大 */
  size: number;
  /** 默认视图 */
  view: "grid" | "waterfall";
  /** 悬停时是否显示文件名 */
  showTileName: boolean;
  /** 是否在详情里显示自动标签（按原始文件的格式/类型/像素/比例/体积推导） */
  autoTags: boolean;
  /** 主题：默认深色（与 FontManager 出厂一致），浅色可选 */
  /** "system" = 跟随系统（默认）；其余为强制深浅 */
  theme: "system" | "dark" | "light";
  /** 动效：system = 跟随系统；reduced = 减少动态效果（全站时长压到 1ms） */
  motion: "system" | "reduced";
  /**
   * 后台把全库缩略图预生成一遍（低优先、可停）。
   * 开了之后第一次浏览任何目录都不用等出图；代价是空闲时占一点 CPU 和磁盘。
   */
  warmThumbs: boolean;
  /**
   * 自动检查更新（0.1.35，照 FontManager）。
   *
   * 关掉之后**连版本号都不查**：不发任何网络请求。开着时只在启动后静默问一次，
   * 有新版本才在「关于」页与顶栏提示，绝不擅自下载。
   */
  updateCheck: boolean;
  /** 用户点过「跳过这个版本」的版本号（空串 = 没跳过任何版本） */
  updateSkipped: string;
  /**
   * 上次**检查**更新的时间戳（毫秒，0 = 从没查过）。
   * 24 小时闸门靠它判「到点了没有」：GitHub 匿名接口 60 次/小时/IP，
   * 多开几个实例 + 反复点「立即检查」很容易被限流。
   */
  updateLastCheck: number;
  /**
   * 界面缩放（0.3.30）：`null` = 自动（按显示器工作区挑档）。
   * 存的是真实倍率（0.8 / 0.9 / 1 / 1.1 / 1.25），不是档位索引 ——
   * 后端 `set_zoom` 直接吃这个值，中间少一层映射就少一处对不上。
   */
  uiScale: number | null;
  /** 关闭窗口 = 收进托盘（不退出） */
  closeToTray: boolean;
  /** 启动后直接收进托盘 */
  startMinimized: boolean;
  /**
   * 应用回收站自动清理天数（0.5.7）：默认 7，`0` = 永不自动清理。
   * 同时存一份到后端 `ui-prefs.json` —— 启动清理发生在 webview 起来之前，
   * 那时只能读后端那份（见 main.rs 的 UiPrefs）。
   */
  trashRetentionDays: number;
  /**
   * 界面语言：`system` = 跟随系统（默认）；其余是具体语言代码。
   * 类型放宽成 string 是为了**老数据/新语言**都不炸：真正的白名单校验在 i18n 里。
   */
  locale: string;
  /**
   * 窗口外阴影颜色（0.6.3）：`#RRGGBB` 自定义色；`""` = 跟随主题的 `--accent-a`。
   * 本次 起只作用于**贴图窗 / 灵感板** —— 主窗改成 1px 边框后不再有外阴影。
   */
  shadowColor: string;
  /**
   * 主界面那圈 1px 边框（本次）：`"accent"` = 跟随主题紫（默认）；
   * `#RRGGBB` = 固定色；`"none"` = 不要边框（宽度归零，内容直接铺到窗口边）。
   * 只作用于主窗 `.app-frame`，贴图窗 / 灵感板不读它。
   */
  mainBorder: string;
  /**
   * 贴图默认尺寸（owner 2026-12-11）：`"original"` = 按图像素 1:1（默认）；
   * `"fixed"` = 固定长边（0.7.0 及以前的 342）。
   *
   * 同时存一份到后端 `ui-prefs.json`：贴图窗是独立 webview，`spawn_peek` 建窗那一刻
   * 就要读它，前端 localStorage 那时不保证写好（见 main.rs 的 `UiPrefs::peek_size`）。
   * 只决定**新贴的**默认尺寸 —— 用户在某张图上滚轮缩过的大小以那张图自己的记录为准。
   */
  peekSize: "original" | "fixed";
  /**
   * 撤销步数（AM-0023）：灵感板与主窗口**共用**这一项，默认 10，范围 1–100。
   * 同时推一份到后端 `ui-prefs.json`（板窗的 localStorage 不保证与主窗同分区 →
   * 它只能从后端读，见 `Source.uiPrefsGet`）。改小后下次入栈即截断（即时生效）。
   */
  undoSteps: number;
}

export const DEFAULT_PREFS: Prefs = {
  size: 1,
  view: "grid",
  showTileName: true,
  autoTags: true,
  theme: "system",
  motion: "system",
  warmThumbs: true,
  updateCheck: true,
  updateSkipped: "",
  updateLastCheck: 0,
  uiScale: null,
  /* 「关闭到托盘」「启动时最小化」默认都**关**：托盘是新增能力，
     默认开启会让人以为"关不掉软件"（FontManager 也是默认关）。 */
  closeToTray: false,
  startMinimized: false,
  /* 应用回收站里的东西留 7 天，启动时后台清一次；0 = 永不自动清理 */
  trashRetentionDays: 7,
  locale: "system",
  shadowColor: "",
  mainBorder: "accent",
  /* 贴图默认**原尺寸**（owner 2026-12-11）：一贴上去就是图自己的像素，
     比屏幕大就超出屏幕，缩不缩由用户自己滚轮决定 */
  peekSize: "original",
  /* 撤销步数（AM-0023）：owner 定稿默认 10、上限 100、可改（1–100） */
  undoSteps: 10,
};

/** 撤销步数夹逼到 1..100（非数字 / NaN / Infinity / 非有限值 → 10）。
 *  界面输入、`loadPrefs`、板窗入栈截断、`uiPrefsSet` 推后端都用它 —— 五处口径只此一份。 */
export function clampUndoSteps(v: unknown): number {
  const n = typeof v === "number" && Number.isFinite(v) ? Math.round(v) : 10;
  return Math.min(100, Math.max(1, n));
}

/** 合法的阴影颜色：空串（跟随主题）或 `#RRGGBB`。别的值一律退回跟随主题。 */
export function normalizeShadowColor(v: unknown): string {
  return typeof v === "string" && /^#[0-9a-fA-F]{6}$/.test(v) ? v.toLowerCase() : "";
}

/** 把当前生效的阴影色写到根元素；空串 = 跟随主题（删掉内联覆盖，让 CSS 令牌生效）。 */
export function applyShadowColor(v: unknown): void {
  const hex = normalizeShadowColor(v);
  const el = document.documentElement;
  if (hex) el.style.setProperty("--shadow-color", hex);
  else el.style.removeProperty("--shadow-color");
}

/* ---------------- 主界面边框（本次） ---------------- */

/** 跟随主题紫（= CSS 令牌 --accent-a），与 FontManager 的 FRAME_GLOW_DEFAULT 同义 */
export const MAIN_BORDER_DEFAULT = "accent";
/** 不要边框：宽度归零（不是把颜色设透明，透明像素会被 DWM 填白） */
export const MAIN_BORDER_NONE = "none";

/** 合法值：accent / none / `#RRGGBB`；别的（脏数据、旧版本值）退回跟随主题。 */
export function normalizeMainBorder(v: unknown): string {
  if (typeof v !== "string") return MAIN_BORDER_DEFAULT;
  if (v === MAIN_BORDER_DEFAULT || v === MAIN_BORDER_NONE) return v;
  return /^#[0-9a-fA-F]{6}$/.test(v) ? v.toLowerCase() : MAIN_BORDER_DEFAULT;
}

/** 把主界面边框写到根元素：宽度与颜色两个变量一起管，避免"有颜色但宽度为 0"的半状态。 */
export function applyMainBorder(v: unknown): void {
  const val = normalizeMainBorder(v);
  const el = document.documentElement;
  if (val === MAIN_BORDER_NONE) {
    el.style.setProperty("--frame-border-w-main", "0px");
    el.style.removeProperty("--frame-border-main");
    return;
  }
  el.style.setProperty("--frame-border-w-main", "1px");
  if (val === MAIN_BORDER_DEFAULT) el.style.removeProperty("--frame-border-main");
  else el.style.setProperty("--frame-border-main", val);
}

/* ---------------- 检查更新（0.1.35） ---------------- */

/** 检查更新的结果（后端 `am_update_check`，字段名是 camelCase） */
export interface UpdateInfo {
  /** 当前运行的版本 */
  current: string;
  /** 远端最新版本 */
  latest: string;
  hasUpdate: boolean;
  /** 发布页地址 */
  url: string;
  /** 发布说明（已截断到 4000 字符） */
  notes: string;
  publishedAt: string;
  /** github = Releases API；raw / cdn = 只能读到版本号的兜底源 */
  source: string;
  setupUrl: string;
  setupName: string;
  sha256: string;
  setupAssetId: number;
  /** 能不能一键静默安装（直链 + 校验值齐全 + 当前是按用户安装） */
  canAutoInstall: boolean;
  /** user / system / portable */
  installKind: string;
  /** 装不了时是哪一条没过：system / portable / no-asset / no-digest（空 = 没阻塞） */
  autoInstallBlocked: string;
}

/** 安装包下载进度（`update:progress` 事件） */
export interface UpdateProgress {
  phase: "download" | "verify" | "ready" | "error";
  received: number;
  total: number;
  percent: number;
  error?: string | null;
}

const PREFS_KEY = "am.prefs.v1";

export function loadPrefs(): Prefs {
  try {
    const raw = localStorage.getItem(PREFS_KEY);
    if (!raw) return { ...DEFAULT_PREFS };
    const p = JSON.parse(raw) as Partial<Prefs>;
    return {
      size: typeof p.size === "number" && p.size >= 0 && p.size <= 2 ? p.size : DEFAULT_PREFS.size,
      view: p.view === "waterfall" ? "waterfall" : "grid",
      showTileName: p.showTileName !== false,
      autoTags: p.autoTags !== false,
      theme: p.theme === "light" || p.theme === "dark" ? p.theme : "system",
      motion: p.motion === "reduced" ? "reduced" : "system",
      warmThumbs: p.warmThumbs !== false,
      updateCheck: p.updateCheck !== false,
      updateSkipped: typeof p.updateSkipped === "string" ? p.updateSkipped : "",
      /* 脏值（字符串 / NaN / 负数 / undefined）一律当「没查过」：
         宁可多查一次，也不要因为一个坏值把提醒永久关掉（与 updateGate 同一口径） */
      updateLastCheck:
        typeof p.updateLastCheck === "number" && Number.isFinite(p.updateLastCheck) && p.updateLastCheck >= 0
          ? p.updateLastCheck
          : 0,
      /* 缩放只接受合理区间：存坏了（0 / 负数 / 字符串）就当自动，
         而不是把界面缩成看不见的一团 */
      uiScale:
        typeof p.uiScale === "number" && p.uiScale >= 0.5 && p.uiScale <= 2
          ? p.uiScale
          : null,
      closeToTray: p.closeToTray === true,
      startMinimized: p.startMinimized === true,
      /* 0 = 永不清理是合法值；负数 / NaN / 字符串都退回默认 7 天，
         不能让一个坏值把自动清理悄悄关掉或变成"删光" */
      trashRetentionDays:
        typeof p.trashRetentionDays === "number" &&
        Number.isFinite(p.trashRetentionDays) &&
        p.trashRetentionDays >= 0
          ? Math.round(p.trashRetentionDays)
          : DEFAULT_PREFS.trashRetentionDays,
      locale: typeof p.locale === "string" && p.locale ? p.locale : "system",
      shadowColor: normalizeShadowColor(p.shadowColor),
      mainBorder: normalizeMainBorder(p.mainBorder),
      /* 白名单只有 `fixed`：判错成 fixed 的代价是"贴图永远小图"（用户以为坏了），
         判错成 original 最多只是"图比预期大"。与后端 `normalize_peek_size` 同一口径。 */
      peekSize: p.peekSize === "fixed" ? "fixed" : "original",
      /* 撤销步数（AM-0023）：脏值/越界一律夹逼到 1..100（0 / 101 / NaN → 10 / 100 / 10） */
      undoSteps: clampUndoSteps(p.undoSteps),
    };
  } catch {
    return { ...DEFAULT_PREFS };
  }
}

export function savePrefs(p: Prefs): void {
  try {
    localStorage.setItem(PREFS_KEY, JSON.stringify(p));
  } catch {
    /* 隐私模式写不进去就当本次会话有效 */
  }
}

export const KIND_IMAGE = 0;
export const THUMB_FAILED = 2;
export const THUMB_UNSUPPORTED = 3;

/** 类型名。用 getter 延迟到取值时翻译，切换语言后重渲染即可跟上 */
export const KIND_LABEL: Record<number, string> = {
  get 0() {
    return t("types.kind_image");
  },
  get 1() {
    return t("types.kind_video");
  },
  get 2() {
    return t("types.kind_audio");
  },
  3: "3D",
  get 4() {
    return t("types.kind_document");
  },
  get 5() {
    return t("types.kind_other");
  },
};

export function badge(ext: string): string {
  if (!ext) return "FILE";
  let s = ext.toUpperCase();
  if (s.length > 4) s = s.slice(0, 4);
  if (s === "JPEG") s = "JPG";
  return s;
}

export function fmtSize(n: number): string {
  if (n < 1024) return `${n} B`;
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(0)} KB`;
  if (n < 1024 * 1024 * 1024) return `${(n / 1048576).toFixed(1)} MB`;
  return `${(n / 1073741824).toFixed(2)} GB`;
}

/** 万 / 亿 这类大数单位按语言给（中文「12.3 万」，英文用 10 的幂写法） */
export function fmtNum(n: number): string {
  if (n < 10000) return String(n);
  if (n < 100000000) return t("types.num_wan", { n: (n / 10000).toFixed(1) });
  return t("types.num_yi", { n: (n / 100000000).toFixed(2) });
}

/** 计数（张 / 项 / 条）的**唯一显示口径**：千分位；`null`/`undefined` = 未知 → `…`。
 *
 *  口径来源是契约（见 `ShelfRow.liveCnt: number | null  // null = 脏`）：语义上"未知"的
 *  计数**绝不能显示成 0** —— 那是把"没算出来"说成"是空的"，用户会以为东西丢了（AM081-501）。
 *
 *  两条口径分工（别扩散）：
 *  - 侧栏行 / 列表 / 分类视图头部 / 对话框计数 → **本函数**（千分位，如实显示）；
 *  - `fmtNum`（万 / 亿）只给"进度 / 流水"这类需要压短的场景（移动进度、清点流水），
 *    以及移动 / 删除确认里的文件数 —— 那些数字几千几万，压短才好读。
 */
export function fmtCount(n: number | null | undefined): string {
  return n == null ? "…" : n.toLocaleString();
}

export function fmtTime(ts: number): string {
  if (!ts) return "—";
  const d = new Date(ts * 1000);
  const p = (x: number) => String(x).padStart(2, "0");
  return `${d.getFullYear()}-${p(d.getMonth() + 1)}-${p(d.getDate())} ${p(d.getHours())}:${p(d.getMinutes())}`;
}

/** 回收站条目（后端 core::trash::TrashEntry，serde camelCase） */
export interface TrashEntry {
  id: string;
  originalPath: string;
  trashedPath: string;
  name: string;
  size: number;
  deletedAt: number;
}

/** 缩放另存的结果 */
export interface ResizeOut {
  path: string;
  width: number;
  height: number;
  bytes: number;
}

/** 拍摄信息（EXIF）。字段可能缺，缺了界面就不显示那一行 */
export interface ExifInfo {
  make: string;
  model: string;
  lens: string;
  fNumber: number | null;
  exposure: string | null;
  iso: number | null;
  focal: number | null;
  taken: string | null;
  software: string;
}
