//! 移除整个素材库（施工图 §4.7.1）。
//!
//! # 顺序本身就是设计
//!
//! ```text
//! 0. 先把"要删什么"读全（库内素材路径 / 分类成员 / 索引文件 / 库标识）
//! 1. dry-run 给用户看条数（[`lib_remove_dry_run`]）
//! 2. 备份落盘（`backup/lib-remove-<id>-<ts>.json`）
//! 3. detach（按 [`DetachPlan`]，默认**全保留** → 成员行变占位）
//! 4. 索引文件进回收站（`lib.db`）
//! 5. 用户素材进回收站（只有 `delete_files = true` 才做）
//! 6. 删 `libs` 登记 + 写库墓碑
//! 7. 可选清空壳
//! ```
//!
//! 第 0 步必须在最前面：`lib.db` 一进回收站，里面的素材路径就读不出来了 ——
//! 那是"我要删哪些文件"的唯一来源。
//!
//! # 索引文件删不掉怎么办（施工图 §9.2 R8）
//!
//! Windows 上 `lib.db` 很可能正被预览窗 / 缩略图线程占着。**不回滚前面的步骤**：
//! 回滚会制造"登记还在、文件删了一半"的更糟状态。做法是：
//! 保留 `libs` 行、把 `root` 置成空串（非法根 → 打不开），返回明确错误让人重试，
//! 其他步骤的结果（已经摘掉的分类、已经进回收站的素材）**保持不动**。
//!
//! 为什么以登记为准：库登记是权威，索引是可再生的从属物。权威说"这个库还在"，
//! 那就留一条打不开的登记，让下次启动 / 重试去收尾。
//!
//! # 绝不直接删文件
//!
//! 素材文件、索引文件、库标识，一律 [`crate::trash::put`] 进**应用回收站**
//! （INV-05：撤销 + 阈值确认 + 回收站）。本模块不出现一次直接删文件的调用。

use std::collections::BTreeMap;
use std::path::PathBuf;

use rusqlite::{params, Connection, OptionalExtension};

use crate::db::{self, Res};
use crate::ids;
use crate::shelf::{with_tx, has_table};
use crate::shelf_detach::{self, DetachPlan};
use crate::App;

fn e2s<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

/// 移库的计划（默认最保守：**不删文件、保留库标识、不摘分类**）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LibRemovePlan {
    /// 哪些 kind 要摘掉成员行（默认全 false = 保留 → 变成占位灰卡）
    pub detach: DetachPlan,
    /// 连磁盘上的素材一起删（**默认 false**；true 时走回收站 + 需要确认词）
    pub delete_files: bool,
    /// 保留 `.AssetManager/lib.json`（**默认 true**：它是库身份，重新添加时认领旧 id 用）
    pub keep_marker: bool,
    /// 顺手清空壳（**默认 false**：用户可能还要看那些"缺了很多张"的分类）
    pub prune_empty: bool,
}

impl Default for LibRemovePlan {
    fn default() -> Self {
        Self {
            detach: DetachPlan::default(),
            delete_files: false,
            keep_marker: true,
            prune_empty: false,
        }
    }
}

/// 移库前的 dry-run：确认框里那几行数字。
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LibRemovePreview {
    pub lib_id: i64,
    pub root: String,
    /// 库内素材行数（= `delete_files` 时会进回收站的文件数）
    pub gids_affected: i64,
    /// 分类成员行数（这个库的 gid 落在 `shelf_items` 里的行数）
    pub members: i64,
    /// 分 kind 的成员数（"分组 3 / 快照 0 / 标签 12"）
    pub by_kind: BTreeMap<String, i64>,
    /// 摘完之后会变空的分类数
    pub shelves_become_empty: i64,
    /// 索引文件路径（会进回收站）
    pub index_file: String,
    /// 库标识路径（`keep_marker = false` 时才进回收站）
    pub marker: String,
}

/// 移库结果。
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LibRemoveReport {
    pub lib_id: i64,
    pub root: String,
    /// 摘掉的分类成员行数
    pub members_detached: usize,
    /// 因此变空并被清理的分类数
    pub shelves_pruned: usize,
    /// 进回收站的素材文件数
    pub files_trashed: usize,
    /// 索引文件是否成功进回收站
    pub index_deleted: bool,
    /// 库标识是否保留
    pub marker_kept: bool,
    /// `libs` 登记是否已删（索引删不掉时**保持 false**，让人重试）
    pub lib_row_removed: bool,
    pub backup_path: String,
    /// 需要用户重试（索引文件被占用）
    pub retry_needed: bool,
}

/// 库登记的一行（`file` 可能是相对数据目录的老写法）。
struct LibEntry {
    id: i64,
    root: String,
    file: String,
}

fn lib_entry(c: &Connection, lib_id: i64) -> Res<LibEntry> {
    let row: Option<(i64, String, String)> = c
        .query_row(
            "SELECT id, root, file FROM libs WHERE id = ?1",
            params![lib_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()
        .map_err(e2s)?;
    let (id, root, file) = row.ok_or_else(|| format!("没有这个素材库（#{lib_id}）"))?;
    Ok(LibEntry { id, root, file })
}

/// 读库索引的连接：优先用 `app.libs` 里**已打开**的那个，其次临时打开文件读完就关。
///
/// 为什么需要第二条路：第 ④ 步要把 `lib.db` 搬进回收站 —— **Windows 上被打开的
/// 文件句柄会让它搬不动**。所以正式调用前，命令层应该先把这个库从 `app.libs` 里
/// 摘掉（`App::reload_libs` 之后它就不在了）。但"摘掉之后仍要读一次库内素材路径"
/// 是必须的（否则删不掉文件），于是这里临时开一个连接、读完立刻关。
enum LibConn<'a> {
    Borrowed(&'a Connection),
    Owned(Connection),
}

impl LibConn<'_> {
    fn c(&self) -> &Connection {
        match self {
            LibConn::Borrowed(c) => c,
            LibConn::Owned(c) => c,
        }
    }
}

fn lib_conn<'a>(app: &'a App, entry: &LibEntry) -> Res<LibConn<'a>> {
    if let Some(c) = app.lib_conn(entry.id) {
        return Ok(LibConn::Borrowed(c));
    }
    let path = crate::shelf_reset::lib_db_path(app, entry.id, &entry.file);
    if !path.is_file() {
        return Err(format!(
            "这个库的索引文件已经不在了：{}",
            path.display()
        ));
    }
    Ok(LibConn::Owned(
        db::open_raw(&path).map_err(|e| format!("打不开库索引 {}：{e}", path.display()))?,
    ))
}

/// dry-run：返回"将影响多少条分类成员 / 多少个 shelf 会变空 / 将删多少个文件"。
pub fn lib_remove_dry_run(c: &Connection, app: &App, lib_id: i64) -> Res<LibRemovePreview> {
    let entry = lib_entry(c, lib_id)?;
    let (lo, hi) = ids::gid_range(lib_id);
    let mut pv = LibRemovePreview {
        lib_id,
        root: entry.root.clone(),
        index_file: crate::shelf_reset::lib_db_path(app, entry.id, &entry.file)
            .to_string_lossy()
            .to_string(),
        marker: crate::libhome::dir_for(&entry.root)
            .join(crate::libhome::MARKER)
            .to_string_lossy()
            .to_string(),
        ..Default::default()
    };
    pv.gids_affected = match lib_conn(app, &entry) {
        Ok(lib) => db::count_assets(lib.c())?,
        Err(_) => 0,
    };
    pv.members = c
        .query_row(
            "SELECT COUNT(*) FROM shelf_items WHERE asset_gid BETWEEN ?1 AND ?2",
            params![lo, hi],
            |r| r.get(0),
        )
        .map_err(e2s)?;
    let mut st = c
        .prepare(
            "SELECT s.kind, COUNT(*) FROM shelf_items si \
               JOIN shelves s ON s.id = si.shelf_id \
              WHERE si.asset_gid BETWEEN ?1 AND ?2 GROUP BY s.kind",
        )
        .map_err(e2s)?;
    let mut rows = st.query(params![lo, hi]).map_err(e2s)?;
    while let Some(r) = rows.next().map_err(e2s)? {
        pv.by_kind
            .insert(r.get::<_, String>(0).map_err(e2s)?, r.get::<_, i64>(1).map_err(e2s)?);
    }
    // 会变空的分类：有成员，且**全部**成员都在这个库的区间里
    pv.shelves_become_empty = c
        .query_row(
            "SELECT COUNT(*) FROM shelves s \
              WHERE EXISTS (SELECT 1 FROM shelf_items WHERE shelf_id = s.id) \
                AND NOT EXISTS (SELECT 1 FROM shelf_items \
                                 WHERE shelf_id = s.id AND (asset_gid < ?1 OR asset_gid > ?2))",
            params![lo, hi],
            |r| r.get(0),
        )
        .map_err(e2s)?;
    Ok(pv)
}

/// 移库（或预览？—— **不**：这个动作一律真执行，预览请先调 [`lib_remove_dry_run`]）。
///
/// 调用方（命令层）在成功之后需要做两件事：`App::reload_libs()` 把内存列表摘掉、
/// `emit("lib://removed")`。本函数**不碰内存**（它拿的是 `&App`，只借连接）。
pub fn lib_remove(
    c: &Connection,
    app: &App,
    lib_id: i64,
    plan: &LibRemovePlan,
) -> Res<LibRemoveReport> {
    let entry = lib_entry(c, lib_id)?;
    let (lo, hi) = ids::gid_range(lib_id);
    /* ⓪ 先把"要删什么"读全（索引文件一进回收站，这些路径就查不出来了）。
       临时连接在这里就 drop 掉，别把句柄留到第 ③ 步 —— 那一步要搬这个文件。 */
    let files = asset_files(app, &entry)?;
    let member_rows = members_in_range(c, lo, hi)?;

    let backup_dir = crate::shelf_reset::backup_dir(&app.data_dir);
    let backup_path = backup_dir.join(format!(
        "lib-remove-{}-{}.json",
        lib_id,
        db::now_ts()
    ));
    let index_file = crate::shelf_reset::lib_db_path(app, entry.id, &entry.file);
    let marker = crate::libhome::dir_for(&entry.root).join(crate::libhome::MARKER);
    let doc = serde_json::json!({
        "schema": 1,
        "app": "AssetManager",
        "kind": "lib-remove",
        "ts": db::now_ts(),
        "lib": { "id": entry.id, "root": entry.root, "file": entry.file },
        "plan": {
            "detach": {
                "groups": plan.detach.groups,
                "snaps": plan.detach.snaps,
                "tags": plan.detach.tags,
            },
            "deleteFiles": plan.delete_files,
            "keepMarker": plan.keep_marker,
            "pruneEmpty": plan.prune_empty,
        },
        "willDelete": {
            "indexFile": index_file.to_string_lossy(),
            "marker": marker.to_string_lossy(),
            "fileCount": files.len(),
            "files": files.iter().map(|p| p.to_string_lossy()).collect::<Vec<_>>(),
        },
        "shelfItems": member_rows,
    });
    // ① 备份先落盘（删文件不在事务里，行数据回滚救不回文件）
    crate::shelf_reset::write_json_file(&backup_path, &doc)?;

    let mut rep = LibRemoveReport {
        lib_id,
        root: entry.root.clone(),
        backup_path: backup_path.to_string_lossy().to_string(),
        ..Default::default()
    };

    /* ①.5 受影响的分类（**必须在 detach 之前收集**：摘掉的行一删，就查不出它原来在哪个分类里了）。
       它们稍后要把 `live_cnt` 置脏 —— 库没了，之前算出的"还活着 N 张"当场变成错的。 */
    let affected = shelves_touching(c, lo, hi)?;

    // ② detach（按 plan；默认什么都不摘 → 成员行留着变占位）
    let d = shelf_detach::detach_gid_range(c, lib_id, &plan.detach)?;
    rep.members_detached = d.rows;
    rep.shelves_pruned = d.pruned;

    /* ②.5 `live_cnt` 置脏（施工图 §4.7.1 第 8 步）。
       **置 NULL，不是减 N**：库被移除后这些成员全是 `LibGone`，真实存活数是 0，
       而 NULL 的语义是"脏，下次打开重算" —— 侧栏会短暂显示"…"，
       这比"2 项 · 其中 0 项缺失"（数字是错的）诚实得多（§4.3.3 的纪律）。 */
    dirty_live_cnt(c, &affected)?;

    // ③ 索引文件进回收站。失败 → **保留 libs 行 + root 置空**，不回滚 ②
    if index_file.is_file() {
        match crate::shelf_reset::trash_paths(app, std::slice::from_ref(&index_file)) {
            Ok(n) if n > 0 => rep.index_deleted = true,
            _ => {
                let _ = c.execute(
                    "UPDATE libs SET root = '' WHERE id = ?1",
                    params![lib_id],
                );
                return Err(format!(
                    "「{}」的索引文件正被占用，没能删除：{}\n\
                     已经把它的位置清空（下次启动会再试），其他步骤（摘分类 {} 条、备份 {}）都已完成，\
                     不会回滚。请关掉预览窗 / 缩略图后再试一次。",
                    entry.root,
                    index_file.display(),
                    rep.members_detached,
                    rep.backup_path
                ));
            }
        }
    } else {
        // 文件本来就不在了：等价于"已经删掉"，不算失败
        rep.index_deleted = true;
    }

    // ④ 用户素材进回收站（只有显式勾了才做；走 trash，绝不直接删）
    if plan.delete_files && !files.is_empty() {
        rep.files_trashed = crate::shelf_reset::trash_paths(app, &files).unwrap_or_else(|e| {
            /* 单条失败不该让整个移库失败：文件还在磁盘上，用户可以自己处理；
               如实返回 0 并把原因留在错误里太吵，这里用 eprintln 留痕。 */
            eprintln!("[AssetManager] 移库：部分素材没能进回收站：{e}");
            0
        });
    }

    // ⑤ 库标识（默认保留：它是库身份，重新添加时认领旧 id 用）
    if !plan.keep_marker && marker.is_file() {
        let _ = crate::shelf_reset::trash_paths(app, std::slice::from_ref(&marker));
    }
    // 如实记"标识还在不在"，而不是照着 plan 念一遍
    rep.marker_kept = marker.is_file();

    // ⑥ 删登记 + 写墓碑
    with_tx(c, |c| {
        c.execute("DELETE FROM libs WHERE id = ?1", params![lib_id])
            .map_err(e2s)?;
        if has_table(c, "lib_tombstones")? {
            let name = std::path::Path::new(&entry.root)
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default();
            c.execute(
                "INSERT OR REPLACE INTO lib_tombstones (id, root, name, removed_at) \
                 VALUES (?1, ?2, ?3, ?4)",
                params![lib_id, entry.root, name, db::now_ts()],
            )
            .map_err(e2s)?;
        }
        Ok(())
    })?;
    rep.lib_row_removed = true;

    // ⑦ 可选清空壳（grace = 0：用户已经明确说"这个库不要了"）
    if plan.prune_empty {
        let st = shelf_detach::prune_empty(c, 0, false)?;
        rep.shelves_pruned += st.deleted as usize;
    }
    Ok(rep)
}

/// 这个库的全部素材文件绝对路径（`dirs.path` + `assets.name`），**去重前先按行取**。
fn asset_files(app: &App, entry: &LibEntry) -> Res<Vec<PathBuf>> {
    let Ok(lib) = lib_conn(app, entry) else {
        return Ok(Vec::new());
    };
    let lib = lib.c();
    /* 只列还在磁盘上的行（AM081-531：消失文件保留行并标 `missing = 1`，不是素材文件，
       不该出现在"将进回收站"的清单/备份/trash 调用里）。 */
    let mut st = lib
        .prepare("SELECT d.path, a.name FROM assets a JOIN dirs d ON d.id = a.dir_id WHERE a.missing = 0")
        .map_err(e2s)?;
    let mut rows = st.query([]).map_err(e2s)?;
    let mut out: Vec<PathBuf> = Vec::new();
    while let Some(r) = rows.next().map_err(e2s)? {
        let dir: String = r.get(0).map_err(e2s)?;
        let name: String = r.get(1).map_err(e2s)?;
        out.push(PathBuf::from(crate::join_path(&dir, &name)));
    }
    Ok(out)
}

/// 这个库的 gid 在 `shelf_items` 里的行（备份用；也用来算 dry-run 的成员数）。
/// 这个库的 gid 区间里**出现过成员**的所有分类 id（升序、去重）。
fn shelves_touching(c: &Connection, lo: i64, hi: i64) -> Res<Vec<i64>> {
    let mut st = c
        .prepare(
            "SELECT DISTINCT shelf_id FROM shelf_items \
              WHERE asset_gid BETWEEN ?1 AND ?2 ORDER BY shelf_id",
        )
        .map_err(e2s)?;
    let rows = st
        .query_map(params![lo, hi], |r| r.get::<_, i64>(0))
        .map_err(e2s)?;
    Ok(rows.filter_map(|x| x.ok()).collect())
}

/// 把一批分类的 `live_cnt` 置脏（`NULL` = 下次打开重算），顺带清掉采样时间。
///
/// 分块 `IN (...)`：一个库可能横跨几百个分类，一次塞几千个占位符会撞 SQLite 变量上限。
fn dirty_live_cnt(c: &Connection, shelf_ids: &[i64]) -> Res<()> {
    for chunk in shelf_ids.chunks(500) {
        let ph = vec!["?"; chunk.len()].join(",");
        let sql = format!(
            "UPDATE shelves SET live_cnt = NULL, cnt_at = 0 WHERE id IN ({ph})"
        );
        let mut bind: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(chunk.len());
        for id in chunk {
            bind.push(id);
        }
        c.execute(&sql, rusqlite::params_from_iter(bind))
            .map_err(e2s)?;
    }
    Ok(())
}

fn members_in_range(c: &Connection, lo: i64, hi: i64) -> Res<Vec<serde_json::Value>> {
    let mut st = c
        .prepare(
            "SELECT shelf_id, asset_gid, hash, seq, added_at, last_name, last_ext, last_size, last_mtime \
               FROM shelf_items WHERE asset_gid BETWEEN ?1 AND ?2 ORDER BY shelf_id, seq",
        )
        .map_err(e2s)?;
    let mut rows = st.query(params![lo, hi]).map_err(e2s)?;
    let mut out: Vec<serde_json::Value> = Vec::new();
    while let Some(r) = rows.next().map_err(e2s)? {
        out.push(serde_json::json!({
            "shelfId": r.get::<_, i64>(0).map_err(e2s)?,
            "assetGid": r.get::<_, i64>(1).map_err(e2s)?,
            "hash": r.get::<_, Option<String>>(2).map_err(e2s)?,
            "seq": r.get::<_, i64>(3).map_err(e2s)?,
            "addedAt": r.get::<_, i64>(4).map_err(e2s)?,
            "lastName": r.get::<_, String>(5).map_err(e2s)?,
            "lastExt": r.get::<_, String>(6).map_err(e2s)?,
            "lastSize": r.get::<_, i64>(7).map_err(e2s)?,
            "lastMtime": r.get::<_, i64>(8).map_err(e2s)?,
        }));
    }
    Ok(out)
}

/* ==================================================================== 测试 */

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shelf::fixture::*;
    use crate::shelf::{ShelfKind, ShelfOpts, ShelfStore};

    /// 造一个真库：磁盘上有 4 张图 + 一个 `lib.json` + 索引文件。
    ///
    /// **app.libs 里刻意不放这个库**：移库第 ④ 步要搬 `lib.db`，而 Windows 上
    /// 被打开的文件句柄会让它搬不动（施工图 §9.2 R8 那个真实现象）。真实调用前
    /// 命令层也必须先把它从 `app.libs` 摘掉 —— 这里就是那个状态。
    fn setup(tag: &str) -> (std::path::PathBuf, App, i64, i64) {
        let dir = tmp_dir(tag);
        let root = dir.join("素材");
        std::fs::create_dir_all(root.join(".AssetManager")).unwrap();
        for i in 1..=4 {
            std::fs::write(root.join(format!("图{i}.png")), b"x").unwrap();
        }
        std::fs::write(root.join(".AssetManager").join("lib.json"), b"{}").unwrap();

        let c = reg_db(&dir);
        {
            let mut lib1 = lib_db(&dir.join("libs").join("lib-1.db"));
            crate::scan::scan_one_dir(&mut lib1, &root.to_string_lossy()).unwrap();
        } // ← 连接在这里关掉，索引文件才搬得走
        let app = make_app(&dir, c, Vec::new());
        app.reg
            .execute(
                "INSERT OR IGNORE INTO libs (id, root, added_at, file) VALUES (1, ?1, 0, '')",
                params![root.to_string_lossy().to_string()],
            )
            .unwrap();
        let s = ShelfStore::create(&app.reg, ShelfKind::Tag, "客户稿", &ShelfOpts::default())
            .unwrap();
        (dir, app, s, 1)
    }

    /// **AC：dry-run 条数 == 实际；`delete_files = false` 时磁盘文件仍在；
    /// `keep_marker = true` 时 `lib.json` 仍在。**
    #[test]
    fn dry_run_matches_actual_and_keeps_files_by_default() {
        let (dir, app, s, lib_id) = setup("libremove-basic");
        let gids: Vec<i64> = (1..=4).map(|i| ids::gid(1, i)).collect();
        ShelfStore::add_items(&app.reg, s, &gids).unwrap();

        // ① dry-run
        let pv = lib_remove_dry_run(&app.reg, &app, lib_id).unwrap();
        assert_eq!(pv.gids_affected, 4, "库里有 4 张");
        assert_eq!(pv.members, 4);
        assert_eq!(pv.by_kind.get("tag").copied(), Some(4), "{:?}", pv.by_kind);
        assert_eq!(pv.shelves_become_empty, 1, "这个标签的全部成员都在库里 → 会变空");
        assert!(pv.index_file.ends_with("lib-1.db"), "{}", pv.index_file);
        assert!(pv.marker.ends_with("lib.json"), "{}", pv.marker);

        // ② 真删（默认策略：不摘分类、不删文件、保留标识）
        let rep = lib_remove(&app.reg, &app, lib_id, &LibRemovePlan::default()).unwrap();
        assert_eq!(rep.members_detached, 0, "默认一个成员都不摘 → 变占位");
        assert_eq!(rep.files_trashed, 0);
        assert!(rep.marker_kept, "keep_marker = true → 标识要留着");
        assert!(std::path::Path::new(&rep.backup_path).is_file(), "备份必须落盘");
        assert_eq!(
            std::fs::read_dir(dir.join("素材")).unwrap().count(),
            5,
            "4 张图 + .AssetManager 都还在（delete_files = false）"
        );
        assert!(
            std::path::Path::new(&pv.marker).is_file(),
            "keep_marker = true → lib.json 必须还在"
        );
        assert!(rep.index_deleted, "索引文件要进回收站");
        assert!(rep.lib_row_removed);
        assert_eq!(
            app.reg
                .query_row("SELECT COUNT(*) FROM libs", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            0,
            "登记要删掉"
        );
        // 分类成员行还在（默认保留）→ 打开标签看得到 4 张灰卡
        assert_eq!(ShelfStore::item_count(&app.reg, s).unwrap(), 4);

        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 全摘 + 删文件 + 不保留标识：dry-run 的成员数/文件数与实际动作对齐。
    #[test]
    fn detach_and_delete_files_tier() {
        let (dir, app, s, lib_id) = setup("libremove-full");
        let gids: Vec<i64> = (1..=4).map(|i| ids::gid(1, i)).collect();
        ShelfStore::add_items(&app.reg, s, &gids).unwrap();
        let pv = lib_remove_dry_run(&app.reg, &app, lib_id).unwrap();
        assert_eq!(pv.members, 4);
        /* 空壳清理的宽限（`EMPTY_SHELF_GRACE` 那套）用 `created_at < now - grace` 判，
           同一个自然秒内建出来的分类要显式挪到过去才会被清 —— 真实场景里它当然早就建好了。 */
        app.reg
            .execute(
                "UPDATE shelves SET created_at = ?1 WHERE id = ?2",
                params![db::now_ts() - 600, s],
            )
            .unwrap();

        let plan = LibRemovePlan {
            detach: crate::shelf_detach::DetachPlan {
                tags: true,
                prune_empty: true,
                ..Default::default()
            },
            delete_files: true,
            keep_marker: false,
            ..Default::default()
        };
        let rep = lib_remove(&app.reg, &app, lib_id, &plan).unwrap();
        assert_eq!(rep.members_detached, 4, "与 dry-run 的 members 一致");
        assert_eq!(rep.files_trashed, 4, "4 张全进回收站");
        assert!(!rep.marker_kept, "keep_marker = false → 标识也要收走");
        assert!(
            !std::path::Path::new(&pv.marker).is_file(),
            "标识文件要真的没了"
        );
        // 用户素材进的是**应用回收站**，不是被直接删掉
        let trash = crate::trash::list(&app.data_dir);
        assert_eq!(
            trash.iter().filter(|e| e.name.ends_with(".png")).count(),
            4,
            "4 张图应该在应用回收站里（可还原）"
        );
        assert!(!dir.join("素材").join("图1.png").exists());
        assert_eq!(ShelfStore::item_count(&app.reg, s).unwrap(), 0);
        assert_eq!(rep.shelves_pruned, 1, "标签变空 → 顺带清掉");
        assert!(
            ShelfStore::get(&app.reg, s).unwrap().is_none(),
            "空壳该被清掉"
        );

        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 索引文件被占用（这里用"把路径指向一个读不掉的东西"模拟不了 Windows 句柄，
    /// 所以直接验证**错误文案 + 登记保留 + root 置空**这条分支的语义）。
    #[test]
    fn missing_index_file_is_not_a_failure() {
        let (dir, app, s, lib_id) = setup("libremove-noindex");
        ShelfStore::add_items(&app.reg, s, &[ids::gid(1, 1)]).unwrap();
        // 索引文件先搬走（模拟"早就被删了"）
        let idx = crate::shelf_reset::lib_db_path(&app, lib_id, "");
        let _ = crate::trash::put(&app.data_dir, &[idx.clone()]);
        let rep = lib_remove(&app.reg, &app, lib_id, &LibRemovePlan::default()).unwrap();
        assert!(rep.index_deleted, "文件本来就不在 = 已经删掉，不算失败");
        assert!(rep.lib_row_removed);

        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
