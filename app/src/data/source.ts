import type {
  AssetShelves,
  Asset,
  AutoRule,
  AutoTag,
  BackupEntry,
  BoardAnnRow,
  BoardItemDto,
  BoardLink,
  BoardMounted,
  BoardNote,
  BoardPastedItem,
  DataRootInfo,
  DeliverTargets,
  DirDeleteOutcome,
  DirNode,
  DirProbe,
  DupGroup,
  ExifInfo,
  ImportFilesReport,
  ImportReport,
  ItemStat,
  LibRemovePlan,
  LibRemovePreview,
  LibraryZipOut,
  MoveOutcome,
  MovePlan,
  MovePolicy,
  PackageOut,
  PaletteData,
  ApiConfig,
  PanelUpdateOutcome,
  PluginBindingsMap,
  PluginInfo,
  RuntimeStatus,
  PruneOpts,
  PrunePreview,
  PruneStat,
  Query,
  RecountProgress,
  RefItem,
  RenameItem,
  RenameResult,
  RepairReport,
  ResetPlan,
  ResetScope,
  ResizeOut,
  RestoreReport,
  ScanProgress,
  ScanResult,
  ShelfAddReport,
  ShelfGroupRow,
  ShelfKind,
  ShelfPage,
  ShelfRow,
  ShelfStats,
  ShelfTagTree,
  SimilarPair,
  Source,
  TagCount,
  TrashEntry,
  UndoOutcome,
  UpdateInfo,
  WarmProgress,
  WorkshopPanelStatus,
} from "../types";
import { applyShadowColor } from "../types";
import { mockSource } from "./mock";

type Invoke = <T>(cmd: string, args?: Record<string, unknown>) => Promise<T>;

declare global {
  interface Window {
    __TAURI__?: { core?: { invoke: Invoke } };
    /** Tauri 2 默认注入的 IPC 桥，不依赖 withGlobalTauri */
    __TAURI_INTERNALS__?: { invoke: Invoke };
  }
}

const invoke: Invoke | null =
  window.__TAURI_INTERNALS__?.invoke ?? window.__TAURI__?.core?.invoke ?? null;

/**
 * 缩略图走自定义协议，字节永不经过 IPC（Tauri IPC 会把图片序列化成 JSON 数组）。
 *
 * `r` 是文件 mtime：它让 URL 随内容变化 ——
 * 文件改了 URL 就变，WebView 的磁盘缓存自动失效；文件没改就一直命中。
 * 踩过的坑：早期 URL 里没有 `r`，一次 404 被缓存成 immutable，之后这张图永远空白。
 *
 * `v` 是**出图口径版本**：URL 里只有 mtime 时，改了出图规则（比如 0.3.12 起极端比例改按短边）
 * 会因为 WebView 里那份 `immutable` 缓存继续吐老图 —— 用户看到的就是"改完还是糊"。
 * 每次动缩略图口径就把这个数 +1，等于一次性把全库的 HTTP 缓存作废（本地文件仍是命中）。
 */
const THUMB_VER = 2;

function thumbUrl(a: { id: number; mtime: number }, px: number): string {
  return `http://thumb.localhost/${a.id}?px=${px}&r=${a.mtime}&v=${THUMB_VER}`;
}

export const tauriSource: Source = {
  desktop: true,
  roots: () => invoke!<DirNode[]>("am_roots"),
  libCount: () => invoke!<number>("am_lib_count"),
  builtinRoots: () => invoke!<string[]>("am_builtin_roots"),
  removeLib: (path: string) => invoke!<number>("am_remove_lib", { path }),
  setCurrentLib: (path: string) => invoke!<boolean>("am_set_current_lib", { path }),
  children: (parent) => invoke!<DirNode[]>("am_children", { parent }),
  /* AM-0015：内置默认自动标签（跨库聚合的计数 / 单个素材的推导） */
  autoTags: () => invoke!<TagCount[]>("am_auto_tags"),
  autoTagsFor: (a, manual) => invoke!<AutoTag[]>("am_auto_tags_for", { asset: a, manual }),
  /* AM-0017：外部删文件夹后确认「选中的目录还在不在」（不在了 → 回退父目录 / 库根） */
  dirNode: (id) => invoke!<DirNode | null>("am_dir_node", { id }),
  list: (q: Query) => invoke!<Asset[]>("am_list", { q }),
  total: () => invoke!<number>("am_total"),
  thumb: (a: Asset, px: number) => thumbUrl(a, px),
  scanStart: (path: string) => invoke!<void>("am_scan_start", { path }),
  prefetchThumbs: (ids: number[], px: number) =>
    invoke!<void>("am_prefetch_thumbs", { ids, px }),
  warmThumbs: (px: number) => invoke!<WarmProgress>("am_warm_start", { px }),
  warmStop: () => invoke!<WarmProgress>("am_warm_stop"),
  warmStatus: () => invoke!<WarmProgress>("am_warm_status"),
  scanCancel: () => invoke!<boolean>("am_scan_cancel"),
  movePlan: (paths, target) => invoke!<MovePlan>("am_move_plan", { paths, target }),
  statPaths: (paths) => invoke!<ItemStat>("am_stat_paths", { paths }),
  dragOut: (paths, previewId) => invoke!<void>("am_drag_out", { paths, previewId }),
  watch: (dirs) => invoke!<number>("am_watch", { dirs }),
  /** AM-0025：删除子文件夹（整夹进 Windows 回收站 + 摘索引；软件内不可撤销） */
  deleteDir: (path) => invoke!<DirDeleteOutcome>("am_delete_dir", { path }),
  reveal: (path: string) => invoke!<void>("am_reveal", { path }),
  openDefault: (path: string) => invoke!<void>("am_open_path", { path }),
  copyFile: (paths: string[]) => invoke!<void>("am_copy_files", { paths }),
  /** 最近 `ms` 内**真人**按下的键是不是 `vk`（虚拟键码）。
   *  注入的按键不算 —— 本机有程序会向前台窗口注入 Ctrl+C（见 core/src/keywatch.rs），
   *  这是 Ctrl+C 复制原文件的第一道闸，判不了（钩子没装上）时后端放行。 */
  keyRecent: (vk: number, ms = 1200) => invoke!<boolean>("am_key_recent", { vk, ms }),
  /* AM-0038：主窗 Ctrl+C 被前端前置闸挡下时的留痕（只写 runtime.log） */
  copyTrace: (reason: string) => invoke!<void>("am_copy_trace", { reason }),
  rename: (path: string, name: string) => invoke!<string>("am_rename", { path, name }),
  mkdir: (parent: string, name: string) => invoke!<string>("am_mkdir", { parent, name }),
  move: (paths: string[], target: string, policy: MovePolicy = "skip") =>
    invoke!<MoveOutcome>("am_move", { paths, target, policy }),
  moveStart: (paths: string[], target: string, policy: MovePolicy = "skip") =>
    invoke!<void>("am_move_start", { paths, target, policy }),
  setRating: (ids: number[], rating: number) =>
    invoke!<number>("am_set_rating", { ids, rating }),
  setNote: (id: number, note: string) => invoke!<void>("am_set_note", { id, note }),
  setSource: (id: number, url: string) => invoke!<void>("am_set_source", { id, url }),
  openUrl: (url: string) => invoke!<void>("am_open_url", { url }),
  /* ---------------- 分类（0.8：shelves 一套） ----------------
     参数名一律照 `src-tauri/src/main.rs` 的 `am_shelf_*` 函数签名写；
     可空参数显式 `?? null`（undefined 在 IPC 序列化里会被整条丢掉）。 */
  shelfList: (kind) => invoke!<ShelfRow[]>("am_shelf_list", { kind: kind ?? null }),
  shelfCreate: (kind, name, color, grp, rule) =>
    invoke!<number>("am_shelf_create", {
      kind,
      name,
      color: color ?? null,
      grp: grp ?? null,
      rule: rule ?? null,
    }),
  shelfRename: (id, name) => invoke!<void>("am_shelf_rename", { id, name }),
  shelfDelete: (id, backup = true) => invoke!<void>("am_shelf_delete", { id, backup }),
  shelfSetColor: (id, color) => invoke!<void>("am_shelf_set_color", { id, color: color ?? null }),
  shelfSetGroup: (id, grp) => invoke!<void>("am_shelf_set_group", { id, grp: grp ?? null }),
  shelfGetRule: (id) => invoke!<AutoRule | null>("am_shelf_get_rule", { id }),
  shelfSetRule: (id, rule) => invoke!<void>("am_shelf_set_rule", { id, rule }),
  shelfCopy: (src, dstKind, name) =>
    invoke!<ShelfRow>("am_shelf_copy", { src, dstKind, name }),
  shelfStats: (id) => invoke!<ShelfStats>("am_shelf_stats", { id }),
  shelfTagTree: () => invoke!<ShelfTagTree>("am_shelf_tag_tree"),
  shelfGroupList: () => invoke!<ShelfGroupRow[]>("am_shelf_group_list"),
  shelfGroupNew: (name) => invoke!<number>("am_shelf_group_new", { name }),
  shelfGroupRename: (id, name) => invoke!<void>("am_shelf_group_rename", { id, name }),
  shelfGroupSetColor: (id, color) =>
    invoke!<void>("am_shelf_group_set_color", { id, color: color ?? null }),
  shelfGroupDelete: (id) => invoke!<void>("am_shelf_group_delete", { id }),
  shelfItemsPage: (id, cursor, limit) =>
    invoke!<ShelfPage>("am_shelf_items_page", {
      id,
      cursor: cursor ?? null,
      limit: limit ?? 200,
    }),
  shelfRulePage: (id, cursor, limit) =>
    invoke!<ShelfPage>("am_shelf_rule_page", {
      id,
      cursor: cursor ?? null,
      limit: limit ?? 200,
    }),
  shelfQuery: (id, filter, cursor, limit) =>
    invoke!<ShelfPage>("am_shelf_query", {
      id,
      filter,
      cursor: cursor ?? null,
      limit: limit ?? 200,
    }),
  shelfItemsAdd: (id, gids) => invoke!<ShelfAddReport>("am_shelf_items_add", { id, gids }),
  shelfItemsAddFromShelf: (dst, src, cap) =>
    invoke!<ShelfAddReport>("am_shelf_items_add_from_shelf", {
      dst,
      src,
      cap: cap ?? null,
    }),
  shelfItemsAddFromRule: (dst, ruleShelf, cap) =>
    invoke!<ShelfAddReport>("am_shelf_items_add_from_rule", {
      dst,
      ruleShelf,
      cap: cap ?? null,
    }),
  shelfItemsRemove: (id, gids) => invoke!<number>("am_shelf_items_remove", { id, gids }),
  shelvesOfAsset: (gid) => invoke!<ShelfRow[]>("am_shelves_of_asset", { gid }),
  shelvesOfAssets: (gids) => invoke!<AssetShelves[]>("am_shelves_of_assets", { gids }),
  shelfRulesFor: (gid) => invoke!<string[]>("am_shelf_rules_for", { gid }),
  shelfOpen: (id) => invoke!<number>("am_shelf_open", { id }),
  shelfPaste: (id) => invoke!<BoardPastedItem>("am_shelf_paste", { id }),
  shelfRecount: (id, batch) =>
    invoke!<RecountProgress>("am_shelf_recount", { id, batch: batch ?? null }),
  shelfRepair: (limit) => invoke!<RepairReport>("am_shelf_repair", { limit: limit ?? null }),
  shelfPruneEmpty: (dryRun = true) =>
    invoke!<PruneStat>("am_shelf_prune_empty", { dryRun }),
  shelfPrunePlaceholders: (opts) =>
    invoke!<PrunePreview>("am_shelf_prune_placeholders", { opts }),
  shelfReset: (scope, dryRun = true) =>
    invoke!<ResetPlan>("am_shelf_maintenance_reset", { scope, dryRun }),
  shelfRestoreBackup: (path) =>
    invoke!<RestoreReport>("am_shelf_restore_backup", { path: path ?? null }),
  shelfListBackups: () => invoke!<BackupEntry[]>("am_shelf_list_backups"),
  libRemovePlan: (libId) => invoke!<LibRemovePreview>("am_lib_remove_plan", { libId }),
  libRemove: (libId, plan) =>
    invoke!<{
      libId: number;
      membersDetached: number;
      filesTrashed: number;
      retryNeeded: boolean;
      backupPath: string;
    }>("am_lib_remove", { libId, plan }),
  /* 分类文件导出导入（schema 2 清单，`am_shelf_*`；原图打包 0.8 不提供，后端恒 null） */
  shelfExportManifest: (id) => invoke!<string | null>("am_shelf_export", { id }),
  shelfExportZip: (id) => invoke!<number[] | null>("am_shelf_export_zip", { id }),
  shelfImportManifest: () =>
    invoke!<ImportReport | null>("am_shelf_import", { json: null, dryRun: false }),
  shelfCombine: (ids, name, mode) =>
    invoke!<number>("am_shelf_combine", { ids, name, mode }),
  remove: (paths: string[]) => invoke!<number>("am_delete", { paths }),
  /* 主窗会话级撤销/重做（AM-0023）：空栈返回 {applied:false,message:""} → 前端静默 */
  undo: (limit) => invoke!<UndoOutcome>("am_undo", { limit: limit ?? null }),
  redo: (limit) => invoke!<UndoOutcome>("am_redo", { limit: limit ?? null }),
  cacheStat: () => invoke!<[number, number]>("am_cache_stat"),
  cacheGc: (limit: number, target: number) =>
    invoke!<[number, number]>("am_cache_gc", { limit, target }),
  dataDir: () => invoke!<string>("am_data_dir"),
  rebuildIndex: () => invoke!<void>("am_rebuild_index"),
  /** null = 用户在系统保存对话框里点了取消（2026-11-25：落点由用户选，不再写死在数据目录） */
  exportUserdata: (path) =>
    invoke!<string | null>("am_export_userdata", { path: path ?? null }),
  pickFolder: (title) => invoke!<string | null>("am_pick_folder", { title: title ?? null }),
  dataRoot: () => invoke!<DataRootInfo>("am_data_root"),
  probeDir: (dir) => invoke!<DirProbe>("am_probe_dir", { dir }),
  setDataRoot: (input) =>
    invoke!<string>("am_set_data_root", {
      enabled: input.enabled,
      current: input.current,
      dirs: input.dirs,
      copyIndex: input.copyIndex,
      force: input.force ?? false,
    }),
  relaunch: () => invoke!<void>("am_relaunch"),
  openRecycle: () => invoke!<void>("am_open_recycle"),
  /* 应用内回收站（0.1.6） */
  trashList: () => invoke!<TrashEntry[]>("am_trash_list"),
  trashMedia: (ids) => invoke!<(string | null)[]>("am_trash_media", { ids }),
  uiPrefsSet: (prefs) => invoke!<void>("am_ui_prefs_set", { prefs }),
  /* AM-0023：板窗读后端那份界面偏好（`undoSteps`；板窗 localStorage 不保证同分区）。
     AM-0042：多带 `pluginCenterAutoUpdate`（插件中心面板自动更新总闸）。 */
  uiPrefsGet: () =>
    invoke!<{ undoSteps?: number; shadowColor?: string | null; pluginCenterAutoUpdate?: boolean }>(
      "am_ui_prefs_get"
    ),
  /* 独立 webview（贴图 / 板）用：后端读一次 + 订阅主窗改色事件 */
  initShadowColor: () => {
    void invoke!<{ shadowColor?: string | null }>("am_ui_prefs_get")
      .then((p) => applyShadowColor(p.shadowColor ?? ""))
      .catch(() => {});
    return onAppEvent<string | null>("shadow-color://changed", (v) =>
      applyShadowColor(v ?? "")
    );
  },
  setUiScale: (scale) => invoke!<number>("am_set_ui_scale", { scale }),
  setAutostart: (enabled) => invoke!<void>("am_set_autostart", { enabled }),
  getAutostart: () => invoke!<boolean>("am_get_autostart"),
  trashRestore: (ids: string[], to?: string) =>
    invoke!<number>("am_trash_restore", { ids, to: to ?? null }),
  trashPurge: (ids: string[]) => invoke!<number>("am_trash_purge", { ids }),
  trashEmpty: () => invoke!<number>("am_trash_empty"),
  assetsByIds: (ids) => invoke!<Asset[]>("am_assets_by_ids", { ids }),
  peekOpen: (ids, index, longEdge) => invoke!<void>("am_peek_open", { ids, index, longEdge }),
  peekCopyFile: (paths) => invoke!<void>("am_peek_copy_file", { paths }),
  peekOpacity: (v) => invoke!<void>("am_peek_opacity", { v }),
  peekTrack: (path, gid) => invoke!<void>("am_peek_track", { path, gid }),
  peekSetFrame: (on: boolean) => invoke!<void>("am_peek_set_frame", { on }),
  clipText: (text) => invoke!<void>("am_clip_text", { text }),
  saveAs: (src, suggest) => invoke!<string | null>("am_save_as", { src, suggest }),
  peekSaveLib: (path) => invoke!<string>("am_peek_save_lib", { path }),
  setUiTheme: (theme) => invoke!<void>("am_ui_theme", { theme }),
  clipPeek: () => invoke!<void>("am_clip_peek"),
  clipHistory: () => invoke!<[string, number, number][]>("am_clip_history"),
  snipStart: () => invoke!<void>("am_snip_start"),
  snipCrop: (x, y, w, h, scale) =>
    invoke!<[string, number, number]>("am_snip_crop", { x, y, w, h, scale }),
  /**
   * `place` = 选区在虚拟桌面上的物理 `[x, y, w, h]`；贴图靠它"摆在截图那个位置"。
   * `target` = 只有 `board` 用（板 key）。**一律显式传 `null`**：后端那个参数是
   * `Option<String>`，不传也能反序列化成 None，但显式写出来才能让"老 WebView 路径
   * 也经过这里"这件事在代码上一眼可见（`Snip.tsx` 自己一个字符都不改，见 AC-14）。
   */
  snipFinish: (png, action, from, place, target) =>
    invoke!<string | null>("am_snip_finish", {
      png,
      action,
      from: from ?? "btn",
      place: place ?? null,
      target: target ?? null,
    }),
  snipCancel: () => invoke!<void>("am_snip_cancel"),
  snipReady: () => invoke!<void>("am_snip_ready"),
  snipFull: () => invoke!<string>("am_snip_full"),
  cursorStep: (dx, dy) => invoke!<void>("am_cursor_step", { dx, dy }),
  snipWindowAt: (x, y, scale) =>
    invoke!<{ x: number; y: number; w: number; h: number } | null>("am_snip_window_at", {
      x,
      y,
      scale,
    }),
  hotkeysSet: (list) => invoke!<string[]>("am_hotkeys_set", { list }),
  peekZoom: (step) => invoke!<void>("am_peek_zoom", { step }),
  peekRatio: (w, h) => invoke!<void>("am_peek_ratio", { w, h }),
  /* 贴图**自己拖**：系统拖动会在屏幕顶边被 Aero Snap 吸住，拖不出去（后端注释有实测）。 */
  peekPos: () => invoke!<[number, number] | null>("am_peek_pos"),
  peekMove: (x: number, y: number) => invoke!<void>("am_peek_move", { x, y }),
  peekClose: () => invoke!<void>("am_peek_close"),
  boardOpen: (tag, title) => invoke!<number>("am_board_open", { tag, title: title ?? null }),
  boardClose: () => invoke!<void>("am_board_close"),
  boardHide: () => invoke!<void>("am_board_hide"),
  boardTop: (on) => invoke!<boolean>("am_board_top", { on }),
  boardIsTop: () => invoke!<boolean>("am_board_is_top"),
  winToggleMax: () => invoke!<void>("am_toggle_max"),
  winMaxed: () => invoke!<boolean>("am_win_maxed"),
  boardPaste: (tag) => invoke!<BoardPastedItem>("am_board_paste", { tag }),
  /* 截图交付的「加到灵感板」：这两个 key **只有贴图窗用**（原生覆盖层直接读 Rust 里的
     `board_tags()`）。两条命令都已登记进 `ipc_guard.rs` 的 PEEK 白名单。 */
  deliverTargets: () => invoke!<DeliverTargets>("am_deliver_targets"),
  boardMount: (board, path) => invoke!<BoardMounted>("am_board_mount", { board, path }),

  /* ---------------- 全局命令面板（Ctrl+K，0.7.0） ---------------- */
  paletteData: () => invoke!<PaletteData>("am_palette_data"),
  paletteClose: () => invoke!<void>("am_palette_close"),
  paletteMain: () => invoke!<void>("am_palette_main"),

  /* ---------------- 双击导入 / 界面导入 / 资产包导出（与分类无关，走 assets 管线） ---------------- */
  /* 双击导入（0.4.2）：路径由后端经 `am://open-file` 递进来，这里只负责调一次。 */
  openImportFile: (path) => invoke!<ImportReport | null>("am_open_import_file", { path }),
  /* 界面导入（0.4.2）：任意格式的文件复制进当前文件夹 */
  importFiles: (paths, target) =>
    invoke!<ImportFilesReport>("am_import_files", { paths, target }),
  pickAndImport: (target) => invoke!<ImportFilesReport | null>("am_pick_and_import", { target }),
  exportPackage: (path) =>
    invoke!<PackageOut | null>("am_export_package", { path: path ?? null }),
  exportLibraryZip: (path) =>
    invoke!<LibraryZipOut | null>("am_export_library_zip", { path: path ?? null }),
  boardLayout: (board) =>
    invoke!<[number, number, number, number, number, number, number][]>("am_board_layout", {
      board,
    }),
  boardPlace: (board, rows) => invoke!<number>("am_board_place", { board, rows }),
  /* AM-0014：旋转角只写（`rows = [[gid, rot_deg], …]`，只改 `board_items.rot`） */
  boardRotPut: (board, rows) => invoke!<number>("am_board_rot_put", { board, rows }),
  boardNotes: (board) => invoke!<BoardNote[]>("am_board_notes", { board }),
  /** 便签落库。`look` 传 null = 只挪位置，保留库里原有字体外观 */
  boardNotePut: (board, nid, x, y, w, h, text, look, rot) =>
    invoke!<number>("am_board_note_put", {
      board,
      nid,
      x,
      y,
      w,
      h,
      text,
      font: look ? look.font : null,
      fs: look ? look.fs : null,
      color: look ? look.color : null,
      bold: look ? look.bold : null,
      vert: look ? look.vert : null,
      /* AM-0020：必须**显式给 null**（`rot ?? null`）—— `undefined` 在 IPC 序列化里
         会被整条丢掉，Rust 侧就成了"缺参数"而不是 `None`（同本文件 `boardLinkPut` 的坑）。
         `null` = 保留库里原值（新建的行吃 DEFAULT 0）。 */
      rot: rot ?? null,
    }),
  boardNoteDel: (board, nid) => invoke!<number>("am_board_note_del", { board, nid }),
  boardLinks: (board) => invoke!<BoardLink[]>("am_board_links", { board }),
  /* `lid` 是 `Option<i64>`：新建时必须**显式给 null**，不能给 undefined
     —— undefined 在 IPC 序列化里会被整条丢掉，Rust 侧拿到的是"缺参数"而不是 None
     （同 `updateInstall` 里那条注释的坑）。 */
  boardLinkPut: (board, lid, aKey, aSide, aT, bKey, bSide, bT) =>
    invoke!<number>("am_board_link_put", {
      board,
      lid: lid ?? null,
      aKey,
      aSide,
      /* `aT` 与 `lid` 同一个坑：`null` 必须显式给（= 这一端自动），不能靠 undefined 缺省。 */
      aT: aT ?? null,
      bKey,
      bSide,
      bT: bT ?? null,
    }),
  boardLinkDel: (board, lid) => invoke!<number>("am_board_link_del", { board, lid }),
  /* AM-0014：关联线改色。`color` 必须是 `""` 或 `#rrggbb`（后端拒绝非法值） */
  boardLinkColor: (board, lid, color) =>
    invoke!<number>("am_board_link_color", { board, lid, color }),
  /** 打组 / 解组：`grp = -1` 新建（后端发号并返回），`0` 解组 */
  boardGroup: (board, keys, grp) => invoke!<number>("am_board_group", { board, keys, grp }),
  systemFonts: () => invoke!<string[]>("am_system_fonts"),
  boardAddPaths: (paths) =>
    invoke!<[BoardItemDto[], string[]]>("am_board_add_paths", { paths }),
  peekTop: (on) => invoke!<boolean>("am_peek_top", { on }),
  peekReady: () => invoke!<void>("am_peek_ready"),
  colorCounts: () => invoke!<[string, number][]>("am_color_counts"),
  metaMissing: () => invoke!<[number, number]>("am_meta_missing"),
  fillPalette: (limit) => invoke!<[number, number]>("am_fill_palette", { limit }),
  dupesExact: (limit) => invoke!<[DupGroup[], number]>("am_dupes_exact", { limit }),
  dupesSimilar: (maxDist, limit) =>
    invoke!<SimilarPair[]>("am_dupes_similar", { maxDist, limit }),
  refsScan: (limit) => invoke!<[number, number]>("am_refs_scan", { limit }),
  refsSummary: () => invoke!<[number, number]>("am_refs_summary"),
  brokenRefs: (limit) => invoke!<RefItem[]>("am_broken_refs", { limit }),
  refsOf: (id) => invoke!<RefItem[]>("am_refs_of", { id }),
  refsUsing: (id) => invoke!<RefItem[]>("am_refs_using", { id }),
  renamePlan: (ids, rule) => invoke!<RenameItem[]>("am_rename_plan", { ids, rule }),
  renameApply: (items) => invoke!<RenameResult>("am_rename_apply", { items }),
  libFiles: () => invoke!<[string, string, number][]>("am_lib_files"),
  resizeSave: (path, maxEdge, format) =>
    invoke!<ResizeOut | null>("am_resize_save", { path, maxEdge, format }),
  exif: (path) => invoke!<ExifInfo | null>("am_exif", { path }),

  /* ---------------- 检查更新（0.1.35） ----------------
     参数名按 Rust 侧的 snake_case 写 camelCase：Tauri 2 会把 JS 的 `assetId`
     自动映射到 `asset_id`，写错成 `assetID` / `id` 只会在运行时**静默**报缺参数。 */
  updateCheck: (force = false) => invoke!<UpdateInfo>("am_update_check", { force }),
  updateDownload: (url, name, sha256, assetId) =>
    invoke!<string>("am_update_download", { url, name, sha256, assetId }),
  /* version 是 Option<String>：不传版本号时要显式给 null，不能给 undefined
     （undefined 在 IPC 序列化里会被整条丢掉，Rust 侧会拿到"缺参数"而不是 None） */
  updateInstall: (path, sha256, version) =>
    invoke!<void>("am_update_install", { path, sha256, version: version ?? null }),

  /* ---------------- 插件系统（AM-0039 · M1） ----------------
     全部只准主窗调（已登记 `ipc_guard.rs` 的 MAIN_ONLY）。`payload` 是插件协议里的
     `invoke.payload`，原样透传 —— 主机不替插件解释它（契约见 `docs/plugins.md` §6）。 */
  pluginsList: () => invoke!<PluginInfo[]>("am_plugins_list"),
  pluginSetEnabled: (id, on) => invoke!<PluginInfo>("am_plugin_set_enabled", { id, on }),
  pluginPickZip: () => invoke!<string | null>("am_plugin_pick_zip"),
  pluginInstallZip: (path) => invoke!<PluginInfo>("am_plugin_install_zip", { path }),
  pluginOpenDir: () => invoke!<void>("am_plugin_open_dir"),
  pluginOpenOneDir: (id) => invoke!<void>("am_plugin_open_one_dir", { id }),
  pluginInvoke: (id, hook, payload) =>
    invoke!<void>("am_plugin_invoke", { id, hook, payload }),
  pluginOpenLog: (id) => invoke!<void>("am_plugin_open_log", { id }),
  /* AM-0055：宿主交互绑定（全部只准主窗，已登记 ipc_guard MAIN_ONLY） */
  pluginBindings: () => invoke!<PluginBindingsMap>("am_plugin_bindings"),
  pluginViewerOpen: (asset, requestId) =>
    invoke!<string>("am_plugin_viewer_open", { asset, requestId }),

  /* ---------------- 本地 API（AM-0045 · M2） ----------------
     6 条命令都在 `ipc_guard.rs` 的 MAIN_ONLY（只准主窗）。方法名 ↔ 命令名一一对应，
     `tools/ipc_allowlist.mjs --check` 靠这张表核对。 */
  apiGet: () => invoke!<ApiConfig>("am_api_get"),
  apiSetEnabled: (enabled) => invoke!<ApiConfig>("am_api_set_enabled", { enabled }),
  apiSetPort: (port) => invoke!<ApiConfig>("am_api_set_port", { port }),
  apiResetToken: () => invoke!<ApiConfig>("am_api_reset_token"),
  apiSetDangerous: (on) => invoke!<ApiConfig>("am_api_set_dangerous", { on }),
  apiSetAllowedClients: (clients) => invoke!<ApiConfig>("am_api_set_allowed_clients", { clients }),

  /* ---------------- 插件运行时管理（AM-0045 · M5） ----------------
     4 条命令都在 `ipc_guard.rs` 的 MAIN_ONLY（只准主窗）。下载进度走
     `runtime:progress` 事件（不在这里）；方法名 ↔ 命令名一一对应。 */
  runtimesStatus: () => invoke!<RuntimeStatus[]>("am_runtimes_status"),
  runtimesRemoteVersions: () => invoke!<Record<string, string>>("am_runtimes_remote_versions"),
  runtimeDownload: (kind) => invoke!<void>("am_runtime_download", { kind }),
  runtimeDelete: (kind) => invoke!<void>("am_runtime_delete", { kind }),

  /* ---------------- 插件中心面板（AM-0042 · M3） ----------------
     5 条命令都在 `ipc_guard.rs` 的 MAIN_ONLY（只准主窗）。方法名 ↔ 命令名一一对应，
     `tools/ipc_allowlist.mjs --check` 靠这张表核对。参数名照 Rust 侧的形参写。 */
  workshopPanelStatus: () => invoke!<WorkshopPanelStatus>("am_workshop_panel_status"),
  workshopPanelDownload: () => invoke!<WorkshopPanelStatus>("am_workshop_panel_download"),
  workshopPanelUninstall: () => invoke!<WorkshopPanelStatus>("am_workshop_panel_uninstall"),
  workshopPanelAutoUpdate: () => invoke!<PanelUpdateOutcome>("am_workshop_panel_autoupdate"),
  workshopOpenPanel: (lang: string) => invoke!<void>("am_workshop_open_panel", { lang }),
};

export const source: Source = invoke ? tauriSource : mockSource;

/* ---------------- 灵感板标注（一笔 = 一层） ----------------
   没有塞进 `Source` / `mockSource`：这两个是全站共用的大接口，标注只是灵感板
   自己的小接口，塞进去等于逼 mock 也实现一遍。这里直接走同一个 `invoke`，
   浏览器预览（没有 Tauri 运行时）用一个内存 Map 顶着 —— 预览本来就没有注册库，
   刷新即丢是预期行为。 */
const annMem = new Map<string, BoardAnnRow[]>();
let annMemId = 0;

export const boardAnnApi = {
  list: (board: string): Promise<BoardAnnRow[]> =>
    invoke
      ? invoke<BoardAnnRow[]>("am_board_ann", { board })
      : Promise.resolve([...(annMem.get(board) ?? [])]),

  add: (
    board: string,
    z: number,
    kind: string,
    payload: string,
    x: number,
    y: number,
    w: number,
    h: number,
  ): Promise<number> => {
    if (invoke) return invoke<number>("am_board_ann_add", { board, z, kind, payload, x, y, w, h });
    const aid = ++annMemId;
    annMem.set(board, [...(annMem.get(board) ?? []), { aid, z, kind, payload, x, y, w, h }]);
    return Promise.resolve(aid);
  },

  update: (board: string, aid: number, x: number, y: number, z: number): Promise<number> => {
    if (invoke) return invoke<number>("am_board_ann_update", { board, aid, x, y, z });
    const rows = annMem.get(board) ?? [];
    annMem.set(board, rows.map((r) => (r.aid === aid ? { ...r, x, y, z } : r)));
    return Promise.resolve(rows.some((r) => r.aid === aid) ? 1 : 0);
  },

  del: (board: string, aid: number): Promise<number> => {
    if (invoke) return invoke<number>("am_board_ann_del", { board, aid });
    const rows = annMem.get(board) ?? [];
    annMem.set(board, rows.filter((r) => r.aid !== aid));
    return Promise.resolve(rows.length - (annMem.get(board)?.length ?? 0));
  },

  clear: (board: string): Promise<number> => {
    if (invoke) return invoke<number>("am_board_ann_clear", { board });
    const n = annMem.get(board)?.length ?? 0;
    annMem.set(board, []);
    return Promise.resolve(n);
  },
};


/**
 * 订阅后端事件（扫描进度 / 目录变更 / 拖拽结束）。
 *
 * 走 `@tauri-apps/api/event` 而不是手写 IPC：事件通道有自己的一套握手协议，
 * 手搓很容易在 Tauri 升级后静默失联。浏览器预览下直接 no-op。
 */
export type Unlisten = () => void;

export function onAppEvent<T>(name: string, cb: (payload: T) => void): Unlisten {
  if (!invoke) return () => {};
  let stop: Unlisten = () => {};
  let dead = false;
  void import("@tauri-apps/api/event")
    .then(({ listen }) =>
      listen<T>(name, (e) => cb(e.payload)).then((un) => {
        if (dead) un();
        else stop = un;
      })
    )
    .catch(() => {});
  return () => {
    dead = true;
    stop();
  };
}

export type { ScanProgress, ScanResult } from "../types";
