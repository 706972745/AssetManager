//! 一键清空分类数据（施工图 §4.9 / 附录 A4）：**先备份、再 dry-run、最后才动**。
//!
//! # 为什么这个模块的"条数"是合同
//!
//! 用户在确认框里看到的是「将删除 12 个分组 / 3 个快照 / 1482 条归属 / 6 张板的摆位」。
//! 如果按下确认后删的却是别的数量，那个数字就是**假承诺** —— 尤其"顺便帮我清干净点"
//! 这种动作，多删一类用户根本没勾选的东西是不可接受的。
//!
//! 所以 [`ResetPlan`] 的每一类条数都遵守同一条纪律：
//! **dry-run 与真删用的是同一组 `WHERE` 谓词**，[`reset`] 在真删时把每一类的
//! `execute(...) -> changes` **实测值写回同一个字段**。测试逐类断言（不是断言总数），
//! 这样"预览说 6、删了 8"这种偏差会被直接抓住。
//!
//! # 板 key 的分流（附录 A4，最容易搞错的一条）
//!
//! 灵感板的 `board` 列有两种形态：
//! - **id 型**：`shelf:7` / `snap:3` / `coll:5` —— 清空后 `shelves.id` 从 1 重新发号，
//!   旧 `shelf:7` 会指到一个**完全不同的新 shelf**（不是孤儿，是"串错板"，比孤儿严重）；
//! - **名字型**：`tag:客户稿` —— key 是名字，重建同名标签后**自动复活**，所以保留。
//!
//! [`BoardScope`] 就是这一个开关：`IdKeys`（默认）删 id 型、`All` 连名字型一起删、
//! `None` 都不动。
//!
//! # 为什么备份必须"先落盘再删"
//!
//! SQLite 事务能回滚行数据，但**删 `lib-*.db` 文件不是事务的一部分**。文件一没，
//! 回滚行也没意义（索引才是"我的整理"的载体）。所以顺序写死：
//! ① 数条数 → ② 写 JSON 并落盘 → ③ 一个事务里删行 → ④ 文件进**应用回收站**。
//!
//! 第 ④ 步走 [`crate::trash`] 而不是直接调 `std::fs` 删：索引文件与库标识
//! 都是"删错了还能捞回来"的东西，回收站是唯一让这句话成立的地方（INV-05）。

use std::path::{Path, PathBuf};

use rusqlite::{params, Connection};

use crate::db::{self, Res};
use crate::shelf::{with_tx, ShelfStore};
use crate::App;

fn e2s<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

/// 灵感板的清理范围（附录 A4）。
///
/// 序列化名是 `"none"` / `"idKeys"` / `"all"`（**裁决 W4-3**：camelCase，与其余 DTO 一致）。
/// 原来这里是 `snake_case`，会输出 `"id_keys"` —— 前端按 `"idKeys"` 传值时
/// `serde` 认不出来，整份 [`ResetScope`] 解析失败，清空就永远走默认档位。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum BoardScope {
    /// 一块板都不动（连摆位都不清：用户只是想把分类清掉、板留着）
    None,
    /// **默认**：只删 id 型 key（`shelf:` / `snap:` / `coll:`），保留 `tag:<名字>`
    IdKeys,
    /// 全删（含 `tag:<名字>` 型）
    All,
}

impl Default for BoardScope {
    fn default() -> Self {
        // 施工图 §4.9：默认 TagKeys —— 也就是"保留 tag: 型"，等价于这里删 id 型
        Self::IdKeys
    }
}

/// 清空范围。默认值就是施工图 §4.9 的那一套（缩略图缓存默认**不清**）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResetScope {
    /// 分类本体 + 成员行（`shelf_items` 先删，再删 `shelves`）
    pub shelves: bool,
    /// 标签分组（只装标签的容器）
    pub shelf_groups: bool,
    /// 灵感板摆位 / 标注 / 便签 / 连线
    pub board_layout: BoardScope,
    /// 库登记 + 索引文件（`lib.db`）
    pub libs: bool,
    /// `.AssetManager/lib.json` 库标识
    pub markers: bool,
    /// `lib_tombstones` 库墓碑（表存在才处理）
    pub tombstones: bool,
    /// 缩略图缓存。**默认关**：缓存是可再生的，但重建 10 万张要几分钟
    pub thumb_cache: bool,
}

impl Default for ResetScope {
    fn default() -> Self {
        Self {
            shelves: true,
            shelf_groups: true,
            board_layout: BoardScope::IdKeys,
            libs: true,
            markers: true,
            tombstones: true,
            thumb_cache: false,
        }
    }
}

/// 一类要删的**文件**（不放二进制内容进 JSON，只记"将删什么"）。
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FilePlan {
    pub paths: Vec<String>,
    /// 真执行时**没能移入回收站**的路径（`path：原因`）。
    ///
    /// 为什么要有这个字段：行数据在同一批操作里已经删掉了，文件删不掉**不该**让整件事
    /// 报错回滚（半回滚比"文件残留"难收拾得多）。但也不能一声不响 —— 用户在磁盘上
    /// 还留着几个 `lib.db`，得知道是哪几个、为什么（最常见是文件被占用：
    /// `os error 32`）。dry-run 时恒空。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failed: Vec<String>,
}

/// dry-run 与实际执行**共用**的结果结构（见模块头：条数是合同）。
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResetPlan {
    /// 本次是不是只预览
    pub dry_run: bool,
    /// `shelves` 行数
    pub shelves: i64,
    /// `shelf_items` 行数
    pub shelf_items: i64,
    /// `shelf_groups` 行数
    pub shelf_groups: i64,
    pub board_items: i64,
    pub board_notes: i64,
    pub board_ann: i64,
    pub board_links: i64,
    /// `libs` 行数
    pub libs: i64,
    /// `lib_tombstones` 行数（表不存在时为 0）
    pub tombstones: i64,
    /// 将进回收站的库标识文件数
    pub markers: i64,
    /// 将进回收站的缩略图目录数
    pub thumb_cache: i64,
    /// 备份文件路径（dry-run 时是"将会写到这里"）
    pub backup_path: String,
    pub lib_files: FilePlan,
    pub marker_files: FilePlan,
    pub thumb_dirs: FilePlan,
}

impl ResetPlan {
    /// 人话摘要（确认框里那一行）。**逐类列出来**，不含糊成"共 N 项"。
    pub fn summary(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if self.shelves > 0 {
            parts.push(format!("{} 个分类", self.shelves));
        }
        if self.shelf_items > 0 {
            parts.push(format!("{} 条归属", self.shelf_items));
        }
        if self.shelf_groups > 0 {
            parts.push(format!("{} 个标签分组", self.shelf_groups));
        }
        let board = self.board_items + self.board_notes + self.board_ann + self.board_links;
        if board > 0 {
            parts.push(format!("{board} 条灵感板内容"));
        }
        if self.libs > 0 {
            parts.push(format!("{} 个库的索引", self.libs));
        }
        if self.markers > 0 {
            parts.push(format!("{} 个库标识", self.markers));
        }
        if self.thumb_cache > 0 {
            parts.push(format!("{} 份缩略图缓存", self.thumb_cache));
        }
        if parts.is_empty() {
            "没有需要清空的数据".to_string()
        } else {
            format!("将删除 {}", parts.join("、"))
        }
    }
}

/// 备份文件名里用的毫秒时间戳。
///
/// 为什么不用 `db::now_ts()`（秒）：同一秒里连点两次"清空"会写到同一个文件，
/// 第二份覆盖第一份 —— 而第一份正是用户最可能需要的那份。
fn stamp_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

/// 备份目录：`<data>/backup`。
pub fn backup_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("backup")
}

/// 清空（或预览清空）分类数据。
///
/// `dry_run = true` 时**一个字节都不写**（不写备份、不动行、不动文件），只把条数算准。
pub fn reset(c: &Connection, app: &App, scope: &ResetScope, dry_run: bool) -> Res<ResetPlan> {
    let backup_path = backup_dir(&app.data_dir).join(format!("shelf-reset-{}.json", stamp_ms()));
    let mut plan = plan_counts(c, app, scope, dry_run, &backup_path)?;

    if dry_run {
        return Ok(plan);
    }

    /* ① 备份必须先落盘：删索引文件不在事务里，行数据能回滚而文件不能。 */
    let doc = build_backup_doc(c, app, scope)?;
    write_json_file(&backup_path, &doc)?;

    /* ② 一个事务删行（子表 → 父表；board 按 key 前缀分流）。 */
    let board_where = match scope.board_layout {
        BoardScope::None => None,
        BoardScope::IdKeys => Some(ID_KEY_WHERE),
        BoardScope::All => Some("1 = 1"),
    };
    with_tx(c, |c| {
        if scope.shelves {
            // 先子表：`shelf_items.shelf_id` 有 FK CASCADE，但显式删一遍更好核对条数，
            // 而且不依赖 `foreign_keys=ON` 这个运行时开关（附录 C 事实 19 的纪律）。
            plan.shelf_items = c
                .execute("DELETE FROM shelf_items", [])
                .map_err(e2s)? as i64;
            plan.shelves = c.execute("DELETE FROM shelves", []).map_err(e2s)? as i64;
        }
        if scope.shelf_groups {
            plan.shelf_groups = c
                .execute("DELETE FROM shelf_groups", [])
                .map_err(e2s)? as i64;
        }
        if let Some(w) = board_where {
            plan.board_items = c
                .execute(&format!("DELETE FROM board_items WHERE {w}"), [])
                .map_err(e2s)? as i64;
            plan.board_notes = c
                .execute(&format!("DELETE FROM board_notes WHERE {w}"), [])
                .map_err(e2s)? as i64;
            plan.board_ann = c
                .execute(&format!("DELETE FROM board_ann WHERE {w}"), [])
                .map_err(e2s)? as i64;
            plan.board_links = c
                .execute(&format!("DELETE FROM board_links WHERE {w}"), [])
                .map_err(e2s)? as i64;
        }
        if scope.tombstones && crate::shelf::has_table(c, "lib_tombstones")? {
            plan.tombstones = c
                .execute("DELETE FROM lib_tombstones", [])
                .map_err(e2s)? as i64;
        }
        if scope.libs {
            plan.libs = c.execute("DELETE FROM libs", []).map_err(e2s)? as i64;
        }
        Ok(())
    })?;

    /* ③ 文件：索引 / 库标识 / 缩略图缓存全部走**应用回收站**（`trash.rs`，
       绝不直接删文件）。失败不回滚行数据 —— 行已经删了，回滚只会制造
       "登记没了、文件还在"这种更难收拾的中间态；如实把失败数留在计划里。 */
    /* 一组一组搬，**单条失败只记账不中止**：行已经删了，此时报错退出等于
       "分类没了、文件还在、界面显示失败"——用户最没法处理的那种状态。
       失败的路径连原因一起写进 `plan.*_files.failed`，命令层据此说清"哪些没搬走"。 */
    trash_group(app, &plan.lib_files.paths, &mut plan.lib_files.failed);
    trash_group(app, &plan.marker_files.paths, &mut plan.marker_files.failed);
    trash_group(app, &plan.thumb_dirs.paths, &mut plan.thumb_dirs.failed);

    plan.dry_run = false;
    Ok(plan)
}

/// 板 key 的"id 型"部分（附录 A4）。**保留 `tag:` 前缀**这件事就写在这一行的缺失上。
const ID_KEY_WHERE: &str =
    "(board LIKE 'shelf:%' OR board LIKE 'snap:%' OR board LIKE 'coll:%')";

/// 数条数（dry-run 与真删前都用它；谓词必须与 [`reset`] 里的 DELETE 逐字一致）。
fn plan_counts(
    c: &Connection,
    app: &App,
    scope: &ResetScope,
    dry_run: bool,
    backup_path: &Path,
) -> Res<ResetPlan> {
    let count = |sql: &str| -> Res<i64> { c.query_row(sql, [], |r| r.get(0)).map_err(e2s) };
    let mut plan = ResetPlan {
        dry_run,
        backup_path: backup_path.to_string_lossy().to_string(),
        ..Default::default()
    };
    if scope.shelves {
        plan.shelves = count("SELECT COUNT(*) FROM shelves")?;
        plan.shelf_items = count("SELECT COUNT(*) FROM shelf_items")?;
    }
    if scope.shelf_groups {
        plan.shelf_groups = count("SELECT COUNT(*) FROM shelf_groups")?;
    }
    match scope.board_layout {
        BoardScope::None => {}
        BoardScope::IdKeys => {
            plan.board_items = count(&format!(
                "SELECT COUNT(*) FROM board_items WHERE {ID_KEY_WHERE}"
            ))?;
            plan.board_notes = count(&format!(
                "SELECT COUNT(*) FROM board_notes WHERE {ID_KEY_WHERE}"
            ))?;
            plan.board_ann = count(&format!(
                "SELECT COUNT(*) FROM board_ann WHERE {ID_KEY_WHERE}"
            ))?;
            plan.board_links = count(&format!(
                "SELECT COUNT(*) FROM board_links WHERE {ID_KEY_WHERE}"
            ))?;
        }
        BoardScope::All => {
            plan.board_items = count("SELECT COUNT(*) FROM board_items")?;
            plan.board_notes = count("SELECT COUNT(*) FROM board_notes")?;
            plan.board_ann = count("SELECT COUNT(*) FROM board_ann")?;
            plan.board_links = count("SELECT COUNT(*) FROM board_links")?;
        }
    }
    if scope.tombstones && crate::shelf::has_table(c, "lib_tombstones")? {
        plan.tombstones = count("SELECT COUNT(*) FROM lib_tombstones")?;
    }
    if scope.libs || scope.markers || scope.thumb_cache {
        let rows = lib_rows(c)?;
        if scope.libs {
            plan.libs = rows.len() as i64;
        }
        for (id, root, file) in rows {
            if scope.libs {
                let p = lib_db_path(app, id, &file);
                if p.is_file() {
                    plan.lib_files.paths.push(p.to_string_lossy().to_string());
                }
            }
            if scope.markers {
                let m = crate::libhome::dir_for(&root).join(crate::libhome::MARKER);
                if m.is_file() {
                    plan.markers += 1;
                    plan.marker_files.paths.push(m.to_string_lossy().to_string());
                }
            }
            if scope.thumb_cache {
                let t = crate::libhome::thumbs_for(&root);
                if t.is_dir() {
                    plan.thumb_cache += 1;
                    plan.thumb_dirs.paths.push(t.to_string_lossy().to_string());
                }
            }
        }
    }
    Ok(plan)
}

/// `libs` 的 (id, root, file) 三列（`file` 可能是相对数据目录的老写法）。
fn lib_rows(c: &Connection) -> Res<Vec<(i64, String, String)>> {
    let mut st = c
        .prepare("SELECT id, root, file FROM libs ORDER BY id")
        .map_err(e2s)?;
    let rows = st
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .map_err(e2s)?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r.map_err(e2s)?);
    }
    Ok(out)
}

/// 一个库的索引文件落在哪（`file` 是绝对路径就用它，否则按老写法拼数据目录）。
pub fn lib_db_path(app: &App, lib_id: i64, file: &str) -> PathBuf {
    let p = Path::new(file);
    if p.is_absolute() {
        p.to_path_buf()
    } else if file.is_empty() {
        crate::reg::lib_file(&app.data_dir, lib_id)
    } else {
        app.data_dir.join(file)
    }
}

/// 备份 JSON（够恢复、不大）。
///
/// 纪律：`libs` / `markers` / `thumb_cache` 只记"将删什么"（路径），**不把二进制塞进
/// JSON** —— 一个库的 `lib.db` 可能是几百 MB，那种"备份"等于把磁盘塞满。
fn build_backup_doc(c: &Connection, app: &App, scope: &ResetScope) -> Res<serde_json::Value> {
    let mut shelf_groups: Vec<serde_json::Value> = Vec::new();
    let mut shelves: Vec<serde_json::Value> = Vec::new();
    let mut shelf_items: Vec<serde_json::Value> = Vec::new();
    if scope.shelf_groups {
        let mut st = c
            .prepare("SELECT id, name, color, sort, created_at FROM shelf_groups ORDER BY id")
            .map_err(e2s)?;
        let mut rows = st.query([]).map_err(e2s)?;
        while let Some(r) = rows.next().map_err(e2s)? {
            shelf_groups.push(serde_json::json!({
                "id": r.get::<_, i64>(0).map_err(e2s)?,
                "name": r.get::<_, String>(1).map_err(e2s)?,
                "color": r.get::<_, Option<String>>(2).map_err(e2s)?,
                "sort": r.get::<_, i64>(3).map_err(e2s)?,
                "createdAt": r.get::<_, i64>(4).map_err(e2s)?,
            }));
        }
    }
    if scope.shelves {
        let mut st = c
            .prepare(
                "SELECT id, kind, name, color, grp, rule_json, sort, created_at, updated_at, \
                        item_cnt, live_cnt, rule_cnt, cnt_at \
                   FROM shelves ORDER BY id",
            )
            .map_err(e2s)?;
        let mut rows = st.query([]).map_err(e2s)?;
        while let Some(r) = rows.next().map_err(e2s)? {
            shelves.push(serde_json::json!({
                "id": r.get::<_, i64>(0).map_err(e2s)?,
                "kind": r.get::<_, String>(1).map_err(e2s)?,
                "name": r.get::<_, String>(2).map_err(e2s)?,
                "color": r.get::<_, Option<String>>(3).map_err(e2s)?,
                "grp": r.get::<_, Option<i64>>(4).map_err(e2s)?,
                "ruleJson": r.get::<_, Option<String>>(5).map_err(e2s)?,
                "sort": r.get::<_, i64>(6).map_err(e2s)?,
                "createdAt": r.get::<_, i64>(7).map_err(e2s)?,
                "updatedAt": r.get::<_, i64>(8).map_err(e2s)?,
                "itemCnt": r.get::<_, i64>(9).map_err(e2s)?,
                "liveCnt": r.get::<_, Option<i64>>(10).map_err(e2s)?,
                "ruleCnt": r.get::<_, Option<i64>>(11).map_err(e2s)?,
                "cntAt": r.get::<_, i64>(12).map_err(e2s)?,
            }));
        }
        let mut st = c
            .prepare(
                "SELECT shelf_id, asset_gid, hash, seq, added_at, \
                        last_name, last_ext, last_size, last_mtime \
                   FROM shelf_items ORDER BY shelf_id, seq",
            )
            .map_err(e2s)?;
        let mut rows = st.query([]).map_err(e2s)?;
        while let Some(r) = rows.next().map_err(e2s)? {
            shelf_items.push(serde_json::json!({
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
    }

    // 板：按 scope 分流（被保留的那部分不写进备份，因为它不会被删）
    let board_where = match scope.board_layout {
        BoardScope::None => None,
        BoardScope::IdKeys => Some(ID_KEY_WHERE),
        BoardScope::All => Some("1 = 1"),
    };
    let mut board = serde_json::Map::new();
    if let Some(w) = board_where {
        board.insert(
            "boardItems".into(),
            rows_json(
                c,
                &format!("SELECT board, gid, x, y, w, h, grp, updated_at FROM board_items WHERE {w}"),
                &["board", "gid", "x", "y", "w", "h", "grp", "updatedAt"],
            )?,
        );
        board.insert(
            "boardNotes".into(),
            rows_json(
                c,
                &format!(
                    "SELECT board, nid, x, y, w, h, text, grp, font, fs, color, bold, vert, updated_at \
                       FROM board_notes WHERE {w}"
                ),
                &[
                    "board", "nid", "x", "y", "w", "h", "text", "grp", "font", "fs", "color",
                    "bold", "vert", "updatedAt",
                ],
            )?,
        );
        board.insert(
            "boardAnn".into(),
            rows_json(
                c,
                &format!(
                    "SELECT board, aid, z, kind, payload, x, y, w, h, updated_at \
                       FROM board_ann WHERE {w}"
                ),
                &["board", "aid", "z", "kind", "payload", "x", "y", "w", "h", "updatedAt"],
            )?,
        );
        board.insert(
            "boardLinks".into(),
            rows_json(
                c,
                &format!(
                    "SELECT board, lid, a_key, a_side, a_t, b_key, b_side, b_t, updated_at \
                       FROM board_links WHERE {w}"
                ),
                &[
                    "board", "lid", "aKey", "aSide", "aT", "bKey", "bSide", "bT", "updatedAt",
                ],
            )?,
        );
    }

    let libs: Vec<serde_json::Value> = lib_rows(c)?
        .into_iter()
        .map(|(id, root, file)| {
            serde_json::json!({
                "id": id, "root": root, "file": file,
                "db": lib_db_path(app, id, &file).to_string_lossy(),
            })
        })
        .collect();

    Ok(serde_json::json!({
        "schema": 1,
        "app": "AssetManager",
        "kind": "shelf-reset",
        "ts": db::now_ts(),
        "scope": {
            "shelves": scope.shelves,
            "shelfGroups": scope.shelf_groups,
            "boardLayout": format!("{:?}", scope.board_layout),
            "libs": scope.libs,
            "markers": scope.markers,
            "tombstones": scope.tombstones,
            "thumbCache": scope.thumb_cache,
        },
        "libs": libs,
        "shelfGroups": shelf_groups,
        "shelves": shelves,
        "shelfItems": shelf_items,
        "board": board,
    }))
}

/// 把一条 `SELECT` 的行变成 JSON 数组（列名由调用方给，**列序必须与 SQL 一致**）。
fn rows_json(c: &Connection, sql: &str, cols: &[&str]) -> Res<serde_json::Value> {
    let mut st = c.prepare(sql).map_err(e2s)?;
    let mut q = st.query([]).map_err(e2s)?;
    let mut out: Vec<serde_json::Value> = Vec::new();
    while let Some(r) = q.next().map_err(e2s)? {
        let mut obj = serde_json::Map::new();
        for (i, name) in cols.iter().enumerate() {
            obj.insert(
                (*name).to_string(),
                sql_value(r, i).map_err(e2s)?,
            );
        }
        out.push(serde_json::Value::Object(obj));
    }
    Ok(serde_json::Value::Array(out))
}

/// SQLite 标量 → JSON（只覆盖备份用到的四种类型）。
fn sql_value(r: &rusqlite::Row<'_>, i: usize) -> rusqlite::Result<serde_json::Value> {
    use rusqlite::types::ValueRef;
    Ok(match r.get_ref(i)? {
        ValueRef::Null => serde_json::Value::Null,
        ValueRef::Integer(v) => serde_json::json!(v),
        ValueRef::Real(v) => serde_json::json!(v),
        ValueRef::Text(t) => serde_json::json!(String::from_utf8_lossy(t)),
        ValueRef::Blob(_) => serde_json::Value::Null,
    })
}

/// 写一个 JSON 文件（父目录自动建，**先写 `.tmp` 再改名** —— 写一半断电不会留半份垃圾）。
pub fn write_json_file(path: &Path, doc: &serde_json::Value) -> Res<()> {
    if let Some(dir) = path.parent() {
        if !dir.as_os_str().is_empty() {
            std::fs::create_dir_all(dir).map_err(e2s)?;
        }
    }
    let text = serde_json::to_string_pretty(doc).map_err(e2s)?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, text).map_err(e2s)?;
    std::fs::rename(&tmp, path).map_err(e2s)?;
    Ok(())
}

/// 备份目录里的一行（设置页「从备份恢复」的列表）。
///
/// `kind` 取自文件名前缀，**只有三档**：
/// · `shelf-reset`  —— 清空分类数据前的全量备份；
/// · `shelf-prune`  —— 清无主占位前的部分备份（只含将被删的行）；
/// · `lib-remove`   —— 移库前的备份（含库行 + 成员行 + 将删文件清单）。
///
/// 名字里带时间戳（毫秒）：同一秒连点两次"清空"不会互相覆盖（见 [`stamp_ms`] 的注释），
/// 所以 `ts` 也从文件名里解析 —— 不用文件系统时间，那个会被复制/解压改掉。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupEntry {
    /// 完整路径（恢复时要原样传回来）
    pub path: String,
    /// 文件名（列表里显示这个，短）
    pub name: String,
    /// `shelf-reset` / `shelf-prune` / `lib-remove` / `unknown`
    pub kind: String,
    /// 文件名里的时间戳（`None` = 认不出来）
    pub ts: Option<i64>,
    /// 字节数（列表里显示"多大一份"）
    pub size: i64,
}

/// 列 `<数据目录>/backup` 里的备份，**最新的在前**。
///
/// 三条口径：
/// - 只认 `.json`（`.json.tmp` 是 [`write_json_file`] 写一半的中间态，跳过 —— 它可能不完整）；
/// - 目录不存在 → 空列表，不是错误（全新安装本来就没有备份）；
/// - 单个文件读不了大小 → 跳过它而不是整个列表失败（一份坏文件不该让设置页白屏）。
pub fn list_backups(data_dir: &Path) -> Vec<BackupEntry> {
    let dir = backup_dir(data_dir);
    let Ok(rd) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut out: Vec<BackupEntry> = Vec::new();
    for ent in rd.flatten() {
        let path = ent.path();
        if !path.is_file() {
            continue;
        }
        let name = path
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        if !name.to_lowercase().ends_with(".json") {
            continue;
        }
        let Ok(meta) = ent.metadata() else { continue };
        let (kind, ts) = parse_backup_name(&name);
        out.push(BackupEntry {
            path: path.to_string_lossy().to_string(),
            name,
            kind,
            ts,
            size: meta.len() as i64,
        });
    }
    // 最新的在前；认不出时间的排最后（按文件名兜底，保证顺序稳定可复现）
    out.sort_by(|a, b| {
        b.ts
            .unwrap_or(i64::MIN)
            .cmp(&a.ts.unwrap_or(i64::MIN))
            .then_with(|| a.name.cmp(&b.name))
    });
    out
}

/// 从备份文件名里认出 `(kind, ts)`。
///
/// 三种已知形状：
/// - `shelf-reset-<ms>.json`
/// - `shelf-prune-<ms>.json`
/// - `shelf-del-<id>-<ts>.json`（`am_shelf_delete` 的备份，`ts` 是秒）
/// - `lib-remove-<lib_id>-<ts>.json`（`ts` 是**秒**：`lib_remove.rs` 用的是 `db::now_ts()`）
///
/// 认不出来 → `("unknown", None)`，列表照样显示（用户可以自己看文件名决定）。
fn parse_backup_name(name: &str) -> (String, Option<i64>) {
    let stem = name.trim_end_matches(".json");
    for kind in ["shelf-reset", "shelf-prune", "shelf-del", "lib-remove"] {
        if let Some(rest) = stem.strip_prefix(&format!("{kind}-")) {
            // 取**最后一段**数字：`lib-remove-3-1700000000` 要的是 1700000000
            let ts = rest.rsplit('-').next().and_then(|s| s.parse::<i64>().ok());
            return (kind.to_string(), ts);
        }
    }
    ("unknown".to_string(), None)
}

/// 从备份恢复（反向 INSERT，全部 `DO NOTHING` → **幂等**）。
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoreReport {    pub shelf_groups: usize,
    pub shelves: usize,
    pub shelf_items: usize,
    pub board_rows: usize,
    pub libs: usize,
    /// 因为库/分类已经不存在而跳过的成员行（如实计数，不硬塞）
    pub skipped: usize,
    /// 重新发号的成员行数（`seq` 不复用备份里的号，见施工图 §5.4）
    pub renumbered: usize,
}

/// 恢复一份 [`reset`] 写出来的备份。**再 reset 一次仍然幂等**（这是验收项）。
///
/// 两个刻意的取舍：
/// 1. **`seq` 重新发号**：备份里的号可能与现存行撞车（用户在备份之后又往同一个分类
///    里加过东西）。原样写回会让 keyset 分页漏项（施工图 §5.4 的防御性要求），
///    所以一律走 [`ShelfStore::insert_items`] 让它按 `MAX(seq)+1` 重发。
/// 2. **`asset_gid` 原样写回**：本批不做 `id_map`（`old_lib_id → new_lib_id` 的重编码，
///    见施工图 §4.9 的 restore 说明）—— 恢复的库 id 与备份时一致时才认；不一致的
///    那条路要等"重新添加库"那批一起做，现在如实跳过不猜。
pub fn restore_backup(c: &Connection, path: &Path) -> Res<RestoreReport> {
    let raw = std::fs::read_to_string(path).map_err(|e| format!("读不了备份文件：{e}"))?;
    let doc: serde_json::Value =
        serde_json::from_str(&raw).map_err(|e| format!("备份文件不是合法 JSON：{e}"))?;
    /* 两种备份都能恢复（附录 A5："清理无主占位"也必须可撤销）：
       `shelf-reset` 是全量清空、`shelf-prune` 只删占位 —— 两者的 `shelfItems`
       结构逐字一致，所以恢复走同一段代码。 */
    match doc["kind"].as_str() {
        Some("shelf-reset") | Some("shelf-prune") => {}
        _ => return Err("这不是分类数据备份（kind 不是 shelf-reset / shelf-prune）".to_string()),
    }
    let mut rep = RestoreReport::default();
    with_tx(c, |c| {
        for g in arr(&doc, "shelfGroups") {
            let n = c
                .execute(
                    "INSERT OR IGNORE INTO shelf_groups (id, name, color, sort, created_at) \
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![
                        g["id"].as_i64().unwrap_or(0),
                        g["name"].as_str().unwrap_or(""),
                        g["color"].as_str(),
                        g["sort"].as_i64().unwrap_or(0),
                        g["createdAt"].as_i64().unwrap_or(0),
                    ],
                )
                .map_err(e2s)?;
            rep.shelf_groups += n;
        }
        for s in arr(&doc, "shelves") {
            let n = c
                .execute(
                    "INSERT OR IGNORE INTO shelves
                       (id, kind, name, color, grp, rule_json, sort, created_at, updated_at,
                        item_cnt, live_cnt, rule_cnt, cnt_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 0, ?10, ?11, ?12)",
                    params![
                        s["id"].as_i64().unwrap_or(0),
                        s["kind"].as_str().unwrap_or("tag"),
                        s["name"].as_str().unwrap_or(""),
                        s["color"].as_str(),
                        s["grp"].as_i64(),
                        s["ruleJson"].as_str(),
                        s["sort"].as_i64().unwrap_or(0),
                        s["createdAt"].as_i64().unwrap_or(0),
                        s["updatedAt"].as_i64().unwrap_or(0),
                        s["liveCnt"].as_i64(),
                        s["ruleCnt"].as_i64(),
                        s["cntAt"].as_i64().unwrap_or(0),
                    ],
                )
                .map_err(e2s)?;
            rep.shelves += n;
        }
        // 成员行：逐 shelf 分组后用**唯一写入路径**写（`item_cnt` 由它维护）
        let mut by_shelf: std::collections::BTreeMap<i64, Vec<crate::shelf::MemberInsert>> =
            std::collections::BTreeMap::new();
        for it in arr(&doc, "shelfItems") {
            let shelf_id = it["shelfId"].as_i64().unwrap_or(0);
            let gid = it["assetGid"].as_i64().unwrap_or(0);
            if shelf_id == 0 || !crate::ids::is_valid_gid(gid) {
                rep.skipped += 1;
                continue;
            }
            by_shelf
                .entry(shelf_id)
                .or_default()
                .push(crate::shelf::MemberInsert {
                    gid,
                    hash: it["hash"].as_str().map(|s| s.to_string()),
                    seq: None, // 重新发号
                    added_at: it["addedAt"].as_i64().unwrap_or(0),
                    last_name: it["lastName"].as_str().unwrap_or("").to_string(),
                    last_ext: it["lastExt"].as_str().unwrap_or("").to_string(),
                    last_size: it["lastSize"].as_i64().unwrap_or(0),
                    last_mtime: it["lastMtime"].as_i64().unwrap_or(0),
                });
        }
        for (shelf_id, items) in by_shelf {
            if ShelfStore::get(c, shelf_id)?.is_none() {
                rep.skipped += items.len();
                continue;
            }
            let n = items.len();
            let out = ShelfStore::insert_items(c, shelf_id, &items)?;
            rep.shelf_items += out.inserted;
            rep.renumbered += out.inserted;
            rep.skipped += n - out.inserted;
        }
        // 板：列很多，逐表按"列序 + 值序"写回
        rep.board_rows += restore_board(c, &doc)?;
        for l in arr(&doc, "libs") {
            let n = c
                .execute(
                    "INSERT OR IGNORE INTO libs (id, root, added_at, file) \
                     VALUES (?1, ?2, ?3, ?4)",
                    params![
                        l["id"].as_i64().unwrap_or(0),
                        l["root"].as_str().unwrap_or(""),
                        db::now_ts(),
                        l["file"].as_str().unwrap_or(""),
                    ],
                )
                .map_err(e2s)?;
            rep.libs += n;
        }
        Ok(())
    })?;
    Ok(rep)
}

fn arr<'a>(doc: &'a serde_json::Value, key: &str) -> &'a Vec<serde_json::Value> {
    static EMPTY: Vec<serde_json::Value> = Vec::new();
    doc[key].as_array().unwrap_or(&EMPTY)
}

/// 板内容的恢复（四张表，逐表显式列名，`OR IGNORE` 保证幂等）。
fn restore_board(c: &Connection, doc: &serde_json::Value) -> Res<usize> {
    let mut n = 0usize;
    if let Some(items) = doc["board"]["boardItems"].as_array() {
        for it in items {
            n += c
                .execute(
                    "INSERT OR IGNORE INTO board_items (board, gid, x, y, w, h, grp, updated_at) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    params![
                        it["board"].as_str().unwrap_or(""),
                        it["gid"].as_i64().unwrap_or(0),
                        it["x"].as_f64().unwrap_or(0.0),
                        it["y"].as_f64().unwrap_or(0.0),
                        it["w"].as_f64().unwrap_or(0.0),
                        it["h"].as_f64().unwrap_or(0.0),
                        it["grp"].as_i64().unwrap_or(0),
                        it["updatedAt"].as_i64().unwrap_or(0),
                    ],
                )
                .map_err(e2s)?;
        }
    }
    if let Some(notes) = doc["board"]["boardNotes"].as_array() {
        for it in notes {
            n += c
                .execute(
                    "INSERT OR IGNORE INTO board_notes
                       (board, nid, x, y, w, h, text, grp, font, fs, color, bold, vert, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
                    params![
                        it["board"].as_str().unwrap_or(""),
                        it["nid"].as_i64().unwrap_or(0),
                        it["x"].as_f64().unwrap_or(0.0),
                        it["y"].as_f64().unwrap_or(0.0),
                        it["w"].as_f64().unwrap_or(0.0),
                        it["h"].as_f64().unwrap_or(0.0),
                        it["text"].as_str().unwrap_or(""),
                        it["grp"].as_i64().unwrap_or(0),
                        it["font"].as_str().unwrap_or(""),
                        it["fs"].as_f64().unwrap_or(0.0),
                        it["color"].as_str().unwrap_or(""),
                        it["bold"].as_i64().unwrap_or(0),
                        it["vert"].as_i64().unwrap_or(0),
                        it["updatedAt"].as_i64().unwrap_or(0),
                    ],
                )
                .map_err(e2s)?;
        }
    }
    if let Some(anns) = doc["board"]["boardAnn"].as_array() {
        for it in anns {
            n += c
                .execute(
                    "INSERT OR IGNORE INTO board_ann
                       (board, aid, z, kind, payload, x, y, w, h, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                    params![
                        it["board"].as_str().unwrap_or(""),
                        it["aid"].as_i64().unwrap_or(0),
                        it["z"].as_i64().unwrap_or(0),
                        it["kind"].as_str().unwrap_or(""),
                        it["payload"].as_str().unwrap_or("{}"),
                        it["x"].as_f64().unwrap_or(0.0),
                        it["y"].as_f64().unwrap_or(0.0),
                        it["w"].as_f64().unwrap_or(0.0),
                        it["h"].as_f64().unwrap_or(0.0),
                        it["updatedAt"].as_i64().unwrap_or(0),
                    ],
                )
                .map_err(e2s)?;
        }
    }
    if let Some(links) = doc["board"]["boardLinks"].as_array() {
        for it in links {
            n += c
                .execute(
                    "INSERT OR IGNORE INTO board_links
                       (board, lid, a_key, a_side, a_t, b_key, b_side, b_t, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                    params![
                        it["board"].as_str().unwrap_or(""),
                        it["lid"].as_i64().unwrap_or(0),
                        it["aKey"].as_i64().unwrap_or(0),
                        it["aSide"].as_str().unwrap_or("r"),
                        it["aT"].as_f64(),
                        it["bKey"].as_i64().unwrap_or(0),
                        it["bSide"].as_str().unwrap_or("r"),
                        it["bT"].as_f64(),
                        it["updatedAt"].as_i64().unwrap_or(0),
                    ],
                )
                .map_err(e2s)?;
        }
    }
    Ok(n)
}

/// 把一批文件/目录**搬进应用回收站**（不是直接删）。
///
/// 为什么连"我们自己的"索引文件和库标识也走回收站：它们的体积可能是几百 MB，
/// 但"清空 / 移除库"是不可逆按钮 —— 多占一份回收站空间，换"点错了还能捞回来"。
/// 这也是本批的硬约束：新增模块里**一次直接删文件都不许有**，删文件一律走 `trash`。
/// 把一组路径逐条移入回收站，**失败只记进 `failed`**（不返回错误）。
///
/// 与 [`trash_paths`] 的分工：那个给"必须成功否则整件事算失败"的调用方用；
/// 这个给"行已经删了、文件只是残留"的收尾用 —— 后者绝不能把整批结果变成 Err。
fn trash_group(app: &App, paths: &[String], failed: &mut Vec<String>) {
    for p in paths {
        let pb = PathBuf::from(p);
        if !pb.exists() {
            continue;
        }
        if let Err(e) = crate::trash::put(&app.data_dir, &[pb]) {
            failed.push(format!("{p}：{e}"));
        }
    }
}

pub fn trash_paths(app: &App, paths: &[PathBuf]) -> Res<usize> {
    if paths.is_empty() {
        return Ok(0);
    }
    let mut ok = 0usize;
    let mut errs: Vec<String> = Vec::new();
    for p in paths {
        if !p.exists() {
            continue;
        }
        match crate::trash::put(&app.data_dir, &[p.clone()]) {
            Ok(entries) => ok += entries.len(),
            Err(e) => errs.push(format!("{}：{e}", p.display())),
        }
    }
    if !errs.is_empty() {
        /* 文件删不掉不回滚行数据（施工图 §9.2 R8 的同一条道理）：
           登记已经清了，残留文件下次还能再清；半回滚只会让状态更难解释。 */
        return Err(format!(
            "{ok} 个文件已进回收站，{} 个失败：{}",
            errs.len(),
            errs.join("；")
        ));
    }
    Ok(ok)
}

/* ==================================================================== 测试 */

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shelf::fixture::*;
    use crate::shelf::{ShelfKind, ShelfOpts, ShelfStore};
    use crate::shelf_groups::ShelfGroups;

    /// 一个装了"分类 + 标签分组 + 板 + 库登记"的场景。
    fn setup(tag: &str) -> (std::path::PathBuf, App, i64, i64) {
        let dir = tmp_dir(tag);
        // 清空要读写 `libs` / `board_*` 这些注册库老表 → 用完整 schema 的库
        let c = reg_db(&dir);
        let lib1 = lib_db(&dir.join("lib-1.db"));
        seed_assets(&lib1, "D:\\素材", 1, 5, None);
        let root = dir.join("素材");
        std::fs::create_dir_all(root.join(".AssetManager")).unwrap();
        std::fs::write(root.join(".AssetManager").join("lib.json"), b"{}").unwrap();
        let libs = vec![make_lib(1, &root.to_string_lossy(), &dir, lib1)];
        let app = make_app(&dir, c, libs);

        // 库登记（`libs` 表在索引库里）
        app.reg
            .execute(
                "INSERT OR IGNORE INTO libs (id, root, added_at, file) VALUES (1, ?1, 0, ?2)",
                params![
                    root.to_string_lossy().to_string(),
                    crate::libhome::dir_for(&root.to_string_lossy())
                        .join("lib.db")
                        .to_string_lossy()
                        .to_string()
                ],
            )
            .unwrap();

        let grp = ShelfGroups::create(&app.reg, "客户", Some("teal")).unwrap();
        let tag_shelf = ShelfStore::create(
            &app.reg,
            ShelfKind::Tag,
            "客户稿",
            &ShelfOpts {
                grp: Some(grp),
                ..Default::default()
            },
        )
        .unwrap();
        let snap = ShelfStore::create(&app.reg, ShelfKind::Snap, "整库快照", &ShelfOpts::default())
            .unwrap();
        let gids: Vec<i64> = (1..=5).map(|i| crate::ids::gid(1, i)).collect();
        ShelfStore::add_items(&app.reg, tag_shelf, &gids).unwrap();
        ShelfStore::add_items(&app.reg, snap, &gids).unwrap();

        // 板：id 型 + 名字型各一条（分流用）
        for board in ["shelf:7", "tag:客户稿"] {
            app.reg
                .execute(
                    "INSERT OR IGNORE INTO board_items (board, gid, x, y, w, h, grp, updated_at) \
                     VALUES (?1, ?2, 1, 2, 3, 4, 0, 0)",
                    params![board, crate::ids::gid(1, 1)],
                )
                .unwrap();
        }
        (dir, app, tag_shelf, grp)
    }

    /// 一键清空的**文件收尾**：连接全关 → 库文件干净进回收站，`failed` 为空。
    ///
    /// 这条守的是"命令层必须先 `unload_lib` 再 reset"（`am_shelf_maintenance_reset`）：
    /// 连接没关时 Windows 上删 `lib.db` 必然 `os error 32`（下面第二条测试模拟那种情况）。
    #[test]
    fn reset_moves_index_file_to_trash_when_connections_are_closed() {
        let (dir, mut app, _s, _grp) = setup("reset-files-ok");
        let idx = materialize_index_file(&mut app);
        // 命令层的第一步：把所有库连接摘掉（这里模拟同一个动作）
        app.libs.clear();

        let plan = reset(&app.reg, &app, &ResetScope::default(), false).unwrap();
        assert!(!plan.dry_run);
        assert_eq!(plan.libs, 1, "库登记要清掉");
        assert_eq!(plan.shelves, 2, "分类要清掉");
        assert_eq!(plan.lib_files.paths.len(), 1, "登记里那个 lib.db 要进计划");
        assert!(
            plan.lib_files.failed.is_empty(),
            "连接都关了还搬不动就是真 bug：{:?}",
            plan.lib_files.failed
        );
        assert!(!idx.is_file(), "库文件应该已经被搬走：{}", idx.display());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 把 `setup` 登记的**索引文件真的造出来**，并让 `app.libs[0]` 打开的就是它。
    ///
    /// 为什么需要：`setup` 里的 `lib-1.db` 在临时目录根下，而注册行记的是
    /// `<库根>/.AssetManager/lib.db` —— 两个不同的路径。上面两条测试要断言
    /// "这个文件搬得动 / 搬不动"，就得让被测路径**真的存在**，并且（第二条测试）
    /// 由 `app.libs` 里的连接占着。
    fn materialize_index_file(app: &mut App) -> PathBuf {
        let file: String = app
            .reg
            .query_row("SELECT file FROM libs WHERE id = 1", [], |r| r.get(0))
            .unwrap();
        let path = lib_db_path(app, 1, &file);
        if let Some(p) = path.parent() {
            std::fs::create_dir_all(p).unwrap();
        }
        // 造一个内容合法的库文件（`db::open` 会建全表）
        let conn = crate::db::open(&path).unwrap();
        app.libs[0].conn = conn;
        path
    }

    /// 库文件被占着（连接没关）时：**行照样删掉、返回 Ok**，失败的文件记进 `failed`。
    ///
    /// 这是 QA 在真机上撞到的那个 bug：老代码在文件搬不动时 `?` 直接返回 Err，
    /// 而分类行在同一个函数里**已经删完了** —— 用户看到报错、分类却没了。
    /// 现在的口径：行已删是事实，文件残留是另一件事，如实记账但不算失败。
    #[test]
    fn reset_records_locked_index_file_instead_of_failing() {
        let (dir, mut app, _s, _grp) = setup("reset-files-locked");
        /* 故意**不**摘连接：`app.libs[0]` 的句柄正开着那个 `lib.db`。
           Windows 上 `trash::put` 会失败（os error 32），POSIX 上可能成功 ——
           所以断言只要求"不返回 Err + 行确实删了"，失败清单按平台断言。 */
        let idx = materialize_index_file(&mut app);
        let plan = reset(&app.reg, &app, &ResetScope::default(), false).unwrap();
        assert_eq!(plan.lib_files.paths.len(), 1);
        assert_eq!(plan.libs, 1, "库登记必须已经清掉（行删了就是删了）");
        assert_eq!(plan.shelves, 2, "分类行必须已经清掉");
        if cfg!(windows) {
            assert!(
                !plan.lib_files.failed.is_empty(),
                "Windows 上被占用的 lib.db 应该记进 failed（而不是让整个操作报错）"
            );
            assert!(
                plan.lib_files.failed.iter().any(|m| m.contains("lib.db")),
                "失败清单要能看出是哪个文件：{:?}",
                plan.lib_files.failed
            );
            assert!(idx.is_file(), "被占用时文件当然还在原位（不是静默丢了）");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// **AC：dry-run 的每类条数 == 实际删除条数（逐类断言，不是总数）**；
    /// 备份文件存在且能 `restore`；restore 后再 reset 仍然幂等；
    /// **`tag:` 形 board 在 reset 后仍在**。
    #[test]
    fn dry_run_equals_actual_and_restore_is_idempotent() {
        let (dir, app, s, _grp) = setup("reset-main");
        let scope = ResetScope::default();

        // ① dry-run：一个字节都不许写
        let dry = reset(&app.reg, &app, &scope, true).unwrap();
        assert!(dry.dry_run);
        assert_eq!(dry.shelves, 2, "两个分类");
        assert_eq!(dry.shelf_items, 10, "5 + 5 条归属");
        assert_eq!(dry.shelf_groups, 1);
        assert_eq!(dry.board_items, 1, "只算 id 型（tag: 型要留着）");
        assert_eq!(dry.libs, 1);
        assert_eq!(dry.markers, 1, "lib.json 要被收走");
        assert!(!std::path::Path::new(&dry.backup_path).exists(), "dry-run 不落备份");
        assert_eq!(
            app.reg
                .query_row("SELECT COUNT(*) FROM shelves", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            2,
            "dry-run 不许动行"
        );
        assert!(
            std::fs::read_to_string(
                crate::libhome::dir_for(&app.libs[0].root).join("lib.json")
            )
            .is_ok(),
            "dry-run 不许动文件"
        );

        // ② 真删：逐类必须与 dry-run 完全一致
        let real = reset(&app.reg, &app, &scope, false).unwrap();
        assert!(!real.dry_run);
        assert_eq!(real.shelves, dry.shelves, "分类");
        assert_eq!(real.shelf_items, dry.shelf_items, "归属");
        assert_eq!(real.shelf_groups, dry.shelf_groups, "标签分组");
        assert_eq!(real.board_items, dry.board_items, "板摆位");
        assert_eq!(real.board_notes, dry.board_notes);
        assert_eq!(real.board_ann, dry.board_ann);
        assert_eq!(real.board_links, dry.board_links);
        assert_eq!(real.libs, dry.libs, "库登记");
        assert_eq!(real.tombstones, dry.tombstones);
        assert_eq!(real.markers, dry.markers, "库标识");

        // ③ 板：id 型没了，**tag: 型还在**（附录 A4）
        let boards: Vec<String> = {
            let mut st = app.reg.prepare("SELECT board FROM board_items ORDER BY board").unwrap();
            st.query_map([], |r| r.get::<_, String>(0))
                .unwrap()
                .filter_map(|x| x.ok())
                .collect()
        };
        assert_eq!(boards, vec!["tag:客户稿".to_string()], "tag: 形必须留下");

        // ④ 备份：文件在、内容含被删的行
        assert!(std::path::Path::new(&real.backup_path).is_file(), "备份必须落盘");
        let text = std::fs::read_to_string(&real.backup_path).unwrap();
        assert!(text.contains("\"客户稿\""), "备份里要有分类名");
        assert!(text.contains("\"shelfItems\""), "备份里要有归属行");

        // ⑤ restore：恢复后行回来，`seq` 重新发号（连续、不撞号）
        let rep = restore_backup(&app.reg, Path::new(&real.backup_path)).unwrap();
        assert_eq!(rep.shelves, 2);
        assert_eq!(rep.shelf_items, 10);
        assert_eq!(rep.shelf_groups, 1);
        assert_eq!(rep.board_rows, 1, "只恢复了被删的那条 id 型");
        assert_eq!(ShelfStore::item_count(&app.reg, s).unwrap(), 5);
        let seqs: Vec<i64> = crate::paging::page_by_seq(&app.reg, s, None, 20)
            .unwrap()
            .into_iter()
            .map(|r| r.seq)
            .collect();
        assert_eq!(seqs, vec![1, 2, 3, 4, 5], "恢复后 seq 要重新发号");
        assert_eq!(
            ShelfStore::get(&app.reg, s).unwrap().unwrap().item_cnt,
            5,
            "item_cnt 要走唯一写入路径维护，不许是 0"
        );

        // ⑥ 再 restore 一次：幂等（一行都不新增）
        let again = restore_backup(&app.reg, Path::new(&real.backup_path)).unwrap();
        assert_eq!(again.shelves, 0, "已存在 → DO NOTHING");
        assert_eq!(again.shelf_items, 0);
        assert_eq!(again.board_rows, 0);
        assert_eq!(ShelfStore::item_count(&app.reg, s).unwrap(), 5);

        // ⑦ 恢复后再 reset，然后**再 reset 一次必须幂等**（第二次全 0）
        let r2 = reset(&app.reg, &app, &scope, false).unwrap();
        assert_eq!(r2.shelves, 2, "恢复出来的又被删了");
        assert_eq!(r2.shelf_items, 10);
        let r3 = reset(&app.reg, &app, &scope, false).unwrap();
        assert_eq!(r3.shelves, 0, "第二次清空必须什么都不剩");
        assert_eq!(r3.shelf_items, 0);
        assert_eq!(r3.shelf_groups, 0);
        assert_eq!(r3.board_items, 0);
        assert_eq!(r3.libs, 0);

        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `BoardScope::None` 不动板；`All` 连 `tag:` 型一起删。
    #[test]
    fn board_scope_three_ways() {
        let (dir, app, _s, _g) = setup("reset-board");

        let none = ResetScope {
            board_layout: BoardScope::None,
            ..Default::default()
        };
        let p = reset(&app.reg, &app, &none, true).unwrap();
        assert_eq!(p.board_items, 0, "None：一条板内容都不算");
        assert_eq!(
            app.reg
                .query_row("SELECT COUNT(*) FROM board_items", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            2
        );

        let all = ResetScope {
            board_layout: BoardScope::All,
            ..Default::default()
        };
        let dry = reset(&app.reg, &app, &all, true).unwrap();
        assert_eq!(dry.board_items, 2, "All：两条都算");
        let real = reset(&app.reg, &app, &all, false).unwrap();
        assert_eq!(real.board_items, dry.board_items);
        assert_eq!(
            app.reg
                .query_row("SELECT COUNT(*) FROM board_items", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            0
        );

        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 只清分类、不碰库与标识：文件一个都不许少（"清分类"不等于"删库"）。
    #[test]
    fn shelves_only_scope_keeps_libs_and_markers() {
        let (dir, app, _s, _g) = setup("reset-shelves-only");
        let scope = ResetScope {
            shelves: true,
            shelf_groups: true,
            board_layout: BoardScope::None,
            libs: false,
            markers: false,
            tombstones: false,
            thumb_cache: false,
        };
        let dry = reset(&app.reg, &app, &scope, true).unwrap();
        assert_eq!(dry.libs, 0);
        assert_eq!(dry.markers, 0);
        let real = reset(&app.reg, &app, &scope, false).unwrap();
        assert_eq!(real.shelves, dry.shelves);
        assert_eq!(
            app.reg
                .query_row("SELECT COUNT(*) FROM libs", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            1,
            "库登记必须还在"
        );
        assert!(
            crate::libhome::dir_for(&app.libs[0].root).join("lib.json").is_file(),
            "库标识必须还在"
        );
        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 清空范围里的 `BoardScope` 序列化名是 **camelCase**（裁决 W4-3）：
    /// 前端传 `"idKeys"`，写成 `"id_keys"` 就会整份 `ResetScope` 解析失败、静默走默认档。
    #[test]
    fn board_scope_serializes_as_camel_case() {
        assert_eq!(
            serde_json::to_string(&BoardScope::IdKeys).unwrap(),
            "\"idKeys\""
        );
        assert_eq!(serde_json::to_string(&BoardScope::All).unwrap(), "\"all\"");
        assert_eq!(serde_json::to_string(&BoardScope::None).unwrap(), "\"none\"");
        // 反序列化两个方向都要认（前端照 DTO 文档传值）
        let back: BoardScope = serde_json::from_str("\"idKeys\"").unwrap();
        assert_eq!(back, BoardScope::IdKeys);
        // 默认档位是"只删 id 型 key"（保留 `tag:<名字>`）
        assert_eq!(BoardScope::default(), BoardScope::IdKeys);
        // 整份 scope 的字段名也必须是 camelCase（`boardLayout` / `thumbCache`）
        let s = serde_json::to_string(&ResetScope::default()).unwrap();
        assert!(s.contains("\"boardLayout\""), "{s}");
        assert!(s.contains("\"thumbCache\""), "{s}");
    }

    /// 备份列表：三种已知 kind + 认不出的兜底 + 最新的在前 + `.json.tmp` 不许进列表。
    #[test]
    fn list_backups_reads_kind_and_sorts_newest_first() {
        let dir = tmp_dir("backups");
        let bdir = backup_dir(&dir);
        std::fs::create_dir_all(&bdir).unwrap();
        for name in [
            "shelf-reset-1700000000000.json",
            "shelf-prune-1600000000000.json",
            "lib-remove-3-1500000000.json",
            "shelf-del-9-1400000000.json",
            "手改的东西.json",
        ] {
            std::fs::write(bdir.join(name), b"{}").unwrap();
        }
        // 写一半的中间态：不许出现在列表里（可能不完整）
        std::fs::write(bdir.join("shelf-reset-9999.json.tmp"), b"{").unwrap();

        let list = list_backups(&dir);
        let names: Vec<&str> = list.iter().map(|e| e.name.as_str()).collect();
        assert!(!names.iter().any(|n| n.ends_with(".tmp")), "{names:?}");
        assert_eq!(list.len(), 5, "{names:?}");
        assert_eq!(list[0].name, "shelf-reset-1700000000000.json", "最新的在前");
        assert_eq!(list[0].kind, "shelf-reset");
        assert_eq!(list[0].ts, Some(1_700_000_000_000));
        let prune = list.iter().find(|e| e.kind == "shelf-prune").expect("要认出 shelf-prune");
        assert_eq!(prune.ts, Some(1_600_000_000_000));
        let librm = list.iter().find(|e| e.kind == "lib-remove").expect("要认出 lib-remove");
        assert_eq!(librm.ts, Some(1_500_000_000), "取最后一段数字（不是库号）");
        let del = list.iter().find(|e| e.kind == "shelf-del").expect("要认出 shelf-del");
        assert_eq!(del.ts, Some(1_400_000_000));
        let odd = list.iter().find(|e| e.kind == "unknown").expect("认不出的也要列出来");
        assert_eq!(odd.ts, None);
        assert!(list.iter().all(|e| e.size > 0));
        assert_eq!(list.last().unwrap().kind, "unknown", "认不出时间的排最后");

        // 目录不存在 → 空列表（不是错误）
        assert!(list_backups(&dir.join("没有这个目录")).is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
