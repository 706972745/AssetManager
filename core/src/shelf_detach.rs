//! 破坏性动作之一：**从分类上摘成员**（detach）、**清无主占位**、**清空壳**。
//!
//! # 三档是同一个函数的不同参数（施工图 §2.2.3）
//!
//! owner 的原话是"这批图我要从库里删了，但它们还是「客户稿」，标签留着"。于是有三档：
//!
//! | 用户勾选 | [`DetachPlan`] | 结果 |
//! |---|---|---|
//! | 保留 tag | `tags = false`（默认全 false） | 只摘 group / snap 的成员行 |
//! | 保留 tag + group | `snaps = true` | 只摘快照 |
//! | 全摘 | 三个都 `true` | 三类的成员行都删 |
//!
//! **不许写三个流程**：三档同一条 SQL 路径，差别只在"哪些 kind 参与 `IN (...)`"。
//! 规则（`kind='rule'`）**一条成员行都没有**，所以天然不受影响 —— 这不是特例分支，
//! 是"规则不物化"（§3.5）白送的。
//!
//! # `item_cnt` 必须跟着走
//!
//! 摘成员 = 删 `shelf_items` 行 = `item_cnt` 要减（AC-D07：`COUNT(*) == item_cnt`）。
//! 所以这里一律走 [`ShelfStore::remove_items`]，不手写 `DELETE`。
//!
//! # 清无主占位为什么默认什么都不做
//!
//! 一个永久没插回来的移动硬盘，和一个真删掉的文件夹，在数据库里长得**一模一样**
//! （都是"行不在 / `missing = 1`"）。自动清理等于替用户决定"你的整理不重要了"。
//! 所以 [`prune_placeholders`] 的三道闸门（附录 A5）缺一不可：
//! ① 状态是 `LibGone` / `FileGone`（`RowGone` 默认不勾）；② 满 [`PruneOpts::recent_days`] 天；
//! ③ 所在分类的计数是**新鲜的**（避免拿一个过期判断去删数据）。

use std::collections::{BTreeMap, HashMap, HashSet};

use rusqlite::{params, Connection};

use crate::db::{self, Res};
use crate::ids;
use crate::paging::{self, IdQuery};
use crate::shelf::{with_tx, ShelfKind, ShelfStore, ID_CHUNK};
use crate::App;

fn e2s<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

/// 从给定 gid 集合上摘掉哪些 kind 的成员行。**默认一个都不摘**（= 全保留）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DetachPlan {
    /// 摘分组（`kind='group'`）
    pub groups: bool,
    /// 摘快照（`kind='snap'`）
    pub snaps: bool,
    /// 摘手动标签（`kind='tag'`）
    pub tags: bool,
    /// 摘完之后顺手清空壳（施工图 §4.8）。**默认关**：用户可能只是暂时搬空
    pub prune_empty: bool,
}

impl DetachPlan {
    /// 三档全摘（"这批图我不要了，分类一件不留"）。
    pub fn all() -> Self {
        Self {
            groups: true,
            snaps: true,
            tags: true,
            prune_empty: false,
        }
    }

    /// 只留标签（owner 字面场景）：分组与快照的成员摘掉、标签保留。
    pub fn keep_tags() -> Self {
        Self {
            groups: true,
            snaps: true,
            tags: false,
            prune_empty: false,
        }
    }

    /// 要参与摘除的 kind 列表（顺序固定，便于断言与日志）。
    pub fn kinds(&self) -> Vec<ShelfKind> {
        let mut out: Vec<ShelfKind> = Vec::new();
        if self.groups {
            out.push(ShelfKind::Group);
        }
        if self.snaps {
            out.push(ShelfKind::Snap);
        }
        if self.tags {
            out.push(ShelfKind::Tag);
        }
        out
    }

    /// 一个 kind 都不摘？
    pub fn is_none(&self) -> bool {
        self.kinds().is_empty()
    }
}

/// 摘除结果。
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DetachReport {
    /// 真正删掉的 `shelf_items` 行数
    pub rows: usize,
    /// 受影响的分类数（去重）
    pub shelves_touched: usize,
    /// 因为 `prune_empty` 清掉的空壳数
    pub pruned: usize,
}

/// 从给定的 gid 集合上摘掉分类归属（三档共用这一条路径）。
///
/// 全程一个事务：要么这批 gid 在所有受影响的分类里都摘干净，要么一行都不动。
/// "摘一半"对用户是不可解释的状态（有些分组里还在、有些不在）。
pub fn detach(c: &Connection, gids: &[i64], plan: &DetachPlan) -> Res<DetachReport> {
    let mut rep = DetachReport::default();
    let kinds = plan.kinds();
    let valid: Vec<i64> = gids
        .iter()
        .copied()
        .filter(|g| ids::is_valid_gid(*g))
        .collect();
    if !kinds.is_empty() && !valid.is_empty() {
        let mut touched: HashSet<i64> = HashSet::new();
        with_tx(c, |c| {
            // ① 先找出"这些 gid 落在哪些要摘的 shelf 里"（一个批次一条 SQL）
            for chunk in valid.chunks(ID_CHUNK) {
                for shelf_id in shelves_of(c, chunk, &kinds)? {
                    touched.insert(shelf_id);
                }
            }
            // ② 逐个 shelf 走唯一删除路径（`item_cnt` 由它同步递减）
            for shelf_id in &touched {
                rep.rows += ShelfStore::remove_items(c, *shelf_id, &valid)?;
            }
            Ok(())
        })?;
        rep.shelves_touched = touched.len();
    }
    if plan.prune_empty {
        rep.pruned = prune_empty(c, 0, false)?.deleted as usize;
    }
    Ok(rep)
}

/// 摘掉**某个库的全部**分类归属（`lib_remove` 用）。
///
/// 与 [`detach`] 是同一个语义，只是"集合"用 gid **区间**表示而不是 `IN (...)` 列表：
/// 一个库有 300 万张，把它们列成参数是不现实的（施工图 §2.2.2 的判定依据正是这条区间）。
pub fn detach_gid_range(
    c: &Connection,
    lib_id: i64,
    plan: &DetachPlan,
) -> Res<DetachReport> {
    let mut rep = DetachReport::default();
    let kinds = plan.kinds();
    let (lo, hi) = ids::gid_range(lib_id);
    if kinds.is_empty() || lo > hi {
        if plan.prune_empty {
            rep.pruned = prune_empty(c, 0, false)?.deleted as usize;
        }
        return Ok(rep);
    }
    let mut touched: HashSet<i64> = HashSet::new();
    with_tx(c, |c| {
        let kph = vec!["?"; kinds.len()].join(",");
        let sql = format!(
            "SELECT DISTINCT si.shelf_id FROM shelf_items si \
               JOIN shelves s ON s.id = si.shelf_id \
              WHERE si.asset_gid BETWEEN ?1 AND ?2 AND s.kind IN ({kph})"
        );
        let mut st = c.prepare(&sql).map_err(e2s)?;
        let kind_strs: Vec<String> = kinds.iter().map(|k| k.as_str().to_string()).collect();
        let mut bind: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(kinds.len() + 2);
        bind.push(&lo);
        bind.push(&hi);
        for k in &kind_strs {
            bind.push(k);
        }
        let rows = st
            .query_map(rusqlite::params_from_iter(bind), |r| r.get::<_, i64>(0))
            .map_err(e2s)?;
        for r in rows {
            touched.insert(r.map_err(e2s)?);
        }
        drop(st);
        for shelf_id in &touched {
            rep.rows += ShelfStore::remove_items_range(c, *shelf_id, lo, hi)?;
        }
        Ok(())
    })?;
    rep.shelves_touched = touched.len();
    if plan.prune_empty {
        rep.pruned = prune_empty(c, 0, false)?.deleted as usize;
    }
    Ok(rep)
}

/// 这些 gid 落在哪些 kind 命中的 shelf 里（走 `idx_shelf_items_gid` 的范围/点查）。
fn shelves_of(c: &Connection, gids: &[i64], kinds: &[ShelfKind]) -> Res<Vec<i64>> {
    if gids.is_empty() || kinds.is_empty() {
        return Ok(Vec::new());
    }
    let gph = vec!["?"; gids.len()].join(",");
    let kph = vec!["?"; kinds.len()].join(",");
    let sql = format!(
        "SELECT DISTINCT si.shelf_id FROM shelf_items si \
           JOIN shelves s ON s.id = si.shelf_id \
          WHERE si.asset_gid IN ({gph}) AND s.kind IN ({kph})"
    );
    let mut st = c.prepare(&sql).map_err(e2s)?;
    let kind_strs: Vec<String> = kinds.iter().map(|k| k.as_str().to_string()).collect();
    let mut bind: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(gids.len() + kinds.len());
    for g in gids {
        bind.push(g);
    }
    for k in &kind_strs {
        bind.push(k);
    }
    let rows = st
        .query_map(rusqlite::params_from_iter(bind), |r| r.get::<_, i64>(0))
        .map_err(e2s)?;
    let mut out: Vec<i64> = Vec::new();
    for r in rows {
        out.push(r.map_err(e2s)?);
    }
    out.sort_unstable();
    Ok(out)
}

/// 清无主占位的可选项（附录 A5 的 UI 三个勾 + 时间闸门）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PruneOpts {
    /// 「包含最近 N 天内的」（**默认关**）
    pub include_recent: bool,
    /// 「包含 `RowGone`」（**默认关**：那更有可能是"改名了还没认回来"）
    pub include_row_gone: bool,
    /// 「同时清理相关的库墓碑」（**默认关**）
    pub drop_tombstones: bool,
    /// 时间闸门的天数（附录 A5 的【设计值】30 天）
    pub recent_days: i64,
    /// 只预览（**默认 true**：没被明确要求就不许删）
    pub dry_run: bool,
}

impl Default for PruneOpts {
    fn default() -> Self {
        Self {
            include_recent: false,
            include_row_gone: false,
            drop_tombstones: false,
            recent_days: 30,
            dry_run: true,
        }
    }
}

/// 清理预览 / 结果（同一结构：`dry_run = false` 时 `deleted` 才有值）。
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PrunePreview {
    pub dry_run: bool,
    /// 按当前选项**将被删**的行数
    pub total: i64,
    /// **全部**占位的状态分布（`libGone` / `fileGone` / `rowGone`），给界面显示"一共有多少灰卡"
    pub by_state: BTreeMap<String, i64>,
    /// 将被删的行里**缺 hash** 的条数 —— 这些**无法自动认回**，删了就是真删
    pub no_hash: i64,
    /// 将被删的行里带 hash 的条数（`shelf_repair` 还有机会认回）
    pub recoverable: i64,
    /// 涉及的分类数
    pub shelves: usize,
    /// 实际删除的行数（`dry_run` 时为 0）
    pub deleted: i64,
    /// 顺带清掉的库墓碑数
    pub tombstones: i64,
    /// 因为"所在分类计数过期"而**先跳过**的行数（附录 A5 条件 ③）
    pub stale: i64,
    pub backup_path: String,
    /// 给人看的一句话（确认框直接显示）
    pub note: String,
}

/// 一条待判定的成员行（内部用）。
///
/// 带**全行字段**是为了备份：附录 A5 要求"清理可撤销"，而撤销走
/// [`crate::shelf_reset::restore_backup`] —— 那份 JSON 必须够一行完整重建
/// （`seq` 可以重发号，但 `last_*` / `hash` 没法事后补）。
#[derive(Clone)]
struct Candidate {
    shelf_id: i64,
    gid: i64,
    hash: Option<String>,
    seq: i64,
    added_at: i64,
    last_name: String,
    last_ext: String,
    last_size: i64,
    last_mtime: i64,
}

/// 清无主占位：**先预览，再按 `dry_run` 决定是否执行**（附录 A5）。
pub fn prune_placeholders(
    c: &Connection,
    app: &App,
    opts: &PruneOpts,
) -> Res<PrunePreview> {
    let now = db::now_ts();
    let cutoff_age = now - opts.recent_days.max(0) * 86_400;
    let fresh_window = 86_400; // ③ 计数新鲜 = 24 h 内对过账
    let shelves = shelf_meta(c)?;
    let tombstones = tombstone_ages(c)?;

    let mut preview = PrunePreview {
        dry_run: opts.dry_run,
        ..Default::default()
    };
    let mut hits: Vec<Candidate> = Vec::new();
    let mut touched: HashSet<i64> = HashSet::new();

    // 扫全表：keyset on (shelf_id, asset_gid)，每批 [BATCH] 条
    const BATCH: usize = 2000;
    let mut cursor: Option<(i64, i64)> = None;
    loop {
        let batch = scan_batch(c, cursor, BATCH)?;
        if batch.is_empty() {
            break;
        }
        cursor = batch.last().map(|r| (r.shelf_id, r.gid));

        // 逐库一条批量点查拿 (missing, 行在不在)
        let gids: Vec<i64> = batch.iter().map(|r| r.gid).collect();
        let mut found: HashMap<i64, bool> = HashMap::with_capacity(gids.len());
        for (lib_id, locals) in ids::group_by_lib(&gids) {
            let Some(lib) = app.lib_conn(lib_id) else {
                continue; // 库不在 → 这一批全是 LibGone
            };
            let q = IdQuery {
                select: "a.id, a.missing",
                from: "assets a",
                cond: "",
                id_col: "a.id",
                tail: "",
            };
            let rows = paging::query_by_ids(lib, &locals, &q, |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)? != 0))
            })?;
            for (local, missing) in rows {
                found.insert(ids::gid(lib_id, local), missing);
            }
        }

        for cand in &batch {
            let lib_id = ids::lib_of(cand.gid);
            let state = match (app.lib_conn(lib_id).is_some(), found.get(&cand.gid)) {
                (false, _) => "libGone",
                (true, None) => "rowGone",
                (true, Some(true)) => "fileGone",
                (true, Some(false)) => "live",
            };
            if state == "live" {
                continue;
            }
            *preview.by_state.entry(state.to_string()).or_insert(0) += 1;

            // ① 状态闸门
            let state_ok = match state {
                "libGone" | "fileGone" => true,
                "rowGone" => opts.include_row_gone,
                _ => false,
            };
            if !state_ok {
                continue;
            }
            // ③ 计数新鲜闸门：分类的 `cnt_at` 必须是 24 h 内对过账的
            let fresh = shelves
                .get(&cand.shelf_id)
                .map(|(_, cnt_at)| *cnt_at > 0 && now - *cnt_at <= fresh_window)
                .unwrap_or(false);
            if !fresh {
                preview.stale += 1;
                continue;
            }
            // ② 时间闸门：库墓碑的 `removed_at` 满 N 天（没有墓碑表 → 无法证明，除非用户勾了"含最近的"）
            let old_enough = opts.include_recent
                || match tombstones.get(&lib_id) {
                    Some(removed_at) => *removed_at <= cutoff_age,
                    None => false,
                };
            if !old_enough {
                continue;
            }
            if cand.hash.as_deref().map(|h| h.trim().is_empty()).unwrap_or(true) {
                preview.no_hash += 1;
            } else {
                preview.recoverable += 1;
            }
            touched.insert(cand.shelf_id);
            hits.push(Candidate {
                shelf_id: cand.shelf_id,
                gid: cand.gid,
                hash: cand.hash.clone(),
                seq: cand.seq,
                added_at: cand.added_at,
                last_name: cand.last_name.clone(),
                last_ext: cand.last_ext.clone(),
                last_size: cand.last_size,
                last_mtime: cand.last_mtime,
            });
        }

        if batch.len() < BATCH {
            break;
        }
    }

    preview.total = hits.len() as i64;
    preview.shelves = touched.len();
    let backup_path = crate::shelf_reset::backup_dir(&app.data_dir)
        .join(format!("shelf-prune-{}.json", now));
    preview.backup_path = backup_path.to_string_lossy().to_string();

    if !opts.dry_run && !hits.is_empty() {
        // 备份先落盘（与 reset 同一条纪律：删了还能捞回来）
        let doc = serde_json::json!({
            "schema": 1,
            "app": "AssetManager",
            "kind": "shelf-prune",
            "ts": now,
            "opts": {
                "includeRecent": opts.include_recent,
                "includeRowGone": opts.include_row_gone,
                "recentDays": opts.recent_days,
            },
            // 键名与 `shelf-reset` 备份**逐字一致**：`restore_backup` 用同一段代码恢复
            "shelfItems": hits
                .iter()
                .map(|h| serde_json::json!({
                    "shelfId": h.shelf_id,
                    "assetGid": h.gid,
                    "hash": h.hash,
                    "seq": h.seq,
                    "addedAt": h.added_at,
                    "lastName": h.last_name,
                    "lastExt": h.last_ext,
                    "lastSize": h.last_size,
                    "lastMtime": h.last_mtime,
                }))
                .collect::<Vec<_>>(),
        });
        crate::shelf_reset::write_json_file(&backup_path, &doc)?;

        let mut by_shelf: BTreeMap<i64, Vec<i64>> = BTreeMap::new();
        for h in &hits {
            by_shelf.entry(h.shelf_id).or_default().push(h.gid);
        }
        with_tx(c, |c| {
            for (shelf_id, gids) in &by_shelf {
                preview.deleted += ShelfStore::remove_items(c, *shelf_id, gids)? as i64;
            }
            Ok(())
        })?;
    }

    if opts.drop_tombstones {
        preview.tombstones = drop_orphan_tombstones(c)?;
    }

    preview.note = format!(
        "{} 条占位中，按当前选项将删除 {} 条（涉及 {} 个分类）；其中 {} 条缺 hash，无法自动认回{}",
        preview.by_state.values().sum::<i64>(),
        preview.total,
        preview.shelves,
        preview.no_hash,
        if preview.stale > 0 {
            format!("；另有 {} 条因为所在分类计数过期，先跳过（重新对账后再清）", preview.stale)
        } else {
            String::new()
        }
    );
    Ok(preview)
}

/// 扫一批成员行（keyset：`(shelf_id, asset_gid)` 复合游标，走主键）。
fn scan_batch(
    c: &Connection,
    cursor: Option<(i64, i64)>,
    batch: usize,
) -> Res<Vec<Candidate>> {
    let mut out: Vec<Candidate> = Vec::with_capacity(batch);
    let collect = |rows: &mut rusqlite::Rows<'_>, out: &mut Vec<Candidate>| -> Res<()> {
        while let Some(r) = rows.next().map_err(e2s)? {
            out.push(Candidate {
                shelf_id: r.get(0).map_err(e2s)?,
                gid: r.get(1).map_err(e2s)?,
                hash: r.get(2).map_err(e2s)?,
                seq: r.get(3).map_err(e2s)?,
                added_at: r.get(4).map_err(e2s)?,
                last_name: r.get(5).map_err(e2s)?,
                last_ext: r.get(6).map_err(e2s)?,
                last_size: r.get(7).map_err(e2s)?,
                last_mtime: r.get(8).map_err(e2s)?,
            });
        }
        Ok(())
    };
    if let Some((shelf, gid)) = cursor {
        let mut st = c
            .prepare_cached(
                "SELECT shelf_id, asset_gid, hash, seq, added_at, \
                        last_name, last_ext, last_size, last_mtime FROM shelf_items \
                  WHERE shelf_id > ?1 OR (shelf_id = ?1 AND asset_gid > ?2) \
                  ORDER BY shelf_id, asset_gid LIMIT ?3",
            )
            .map_err(e2s)?;
        let mut rows = st.query(params![shelf, gid, batch as i64]).map_err(e2s)?;
        collect(&mut rows, &mut out)?;
    } else {
        let mut st = c
            .prepare_cached(
                "SELECT shelf_id, asset_gid, hash, seq, added_at, \
                        last_name, last_ext, last_size, last_mtime FROM shelf_items \
                  ORDER BY shelf_id, asset_gid LIMIT ?1",
            )
            .map_err(e2s)?;
        let mut rows = st.query(params![batch as i64]).map_err(e2s)?;
        collect(&mut rows, &mut out)?;
    }
    Ok(out)
}

/// 分类的 `(kind, cnt_at)`（判"计数新鲜"用；一次读完 5000 行也只是索引扫描）。
fn shelf_meta(c: &Connection) -> Res<HashMap<i64, (String, i64)>> {
    let mut st = c
        .prepare("SELECT id, kind, cnt_at FROM shelves")
        .map_err(e2s)?;
    let mut rows = st.query([]).map_err(e2s)?;
    let mut out: HashMap<i64, (String, i64)> = HashMap::new();
    while let Some(r) = rows.next().map_err(e2s)? {
        out.insert(r.get(0).map_err(e2s)?, (r.get(1).map_err(e2s)?, r.get(2).map_err(e2s)?));
    }
    Ok(out)
}

/// 库墓碑的 `removed_at`（表不存在时是空 map —— 0.8 切断批次才建这张表）。
fn tombstone_ages(c: &Connection) -> Res<HashMap<i64, i64>> {
    let mut out: HashMap<i64, i64> = HashMap::new();
    if !crate::shelf::has_table(c, "lib_tombstones")? {
        return Ok(out);
    }
    let mut st = c
        .prepare("SELECT id, removed_at FROM lib_tombstones")
        .map_err(e2s)?;
    let mut rows = st.query([]).map_err(e2s)?;
    while let Some(r) = rows.next().map_err(e2s)? {
        out.insert(r.get(0).map_err(e2s)?, r.get(1).map_err(e2s)?);
    }
    Ok(out)
}

/// 清掉"已经没有任何分类成员指向它"的库墓碑（只勾了 `drop_tombstones` 才走到这儿）。
fn drop_orphan_tombstones(c: &Connection) -> Res<i64> {
    if !crate::shelf::has_table(c, "lib_tombstones")? {
        return Ok(0);
    }
    let mut st = c
        .prepare("SELECT id FROM lib_tombstones")
        .map_err(e2s)?;
    let mut rows = st.query([]).map_err(e2s)?;
    let mut ids: Vec<i64> = Vec::new();
    while let Some(r) = rows.next().map_err(e2s)? {
        ids.push(r.get(0).map_err(e2s)?);
    }
    drop(rows);
    drop(st);
    let mut n = 0i64;
    for id in ids {
        let (lo, hi) = ids::gid_range(id);
        let left: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM shelf_items WHERE asset_gid BETWEEN ?1 AND ?2",
                params![lo, hi],
                |r| r.get(0),
            )
            .map_err(e2s)?;
        if left == 0 {
            n += c
                .execute("DELETE FROM lib_tombstones WHERE id = ?1", params![id])
                .map_err(e2s)? as i64;
        }
    }
    Ok(n)
}

/// 清空壳的结果（**按 `shelves` 计数**）。
///
/// 注意与模块级 [`crate::PruneStat`] 的区别：那个是 0.7 及以前的"每库三张旧表"的
/// 空壳清理结果（`tags` / `colls` / `snaps`），属于旧分类体系；这个是 0.8 的统一
/// 分类表（`shelves`）。两者并存到切断批次。
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PruneStat {
    /// 命中（或将命中）几个空壳
    pub shelves: i64,
    /// 真正删掉的（`dry_run` 时为 0）
    pub deleted: i64,
    pub dry_run: bool,
}

/// 清空壳：删掉"没有任何成员行"的分类（施工图 §4.8）。
///
/// 三条边界一条都不能删：
/// - **`kind <> 'rule'`**：规则的命中 0 张是正常状态（"还没扫到这种图"），删规则=删配置；
/// - **`created_at < cutoff`**：新建分类 → 往里放东西是最正常的两步流程，中间被清掉
///   用户只会觉得"这功能坏了"；
/// - **只在显式动作 / 启动时跑**：不在滚动、翻页路径上跑。
pub fn prune_empty(c: &Connection, grace_secs: i64, dry_run: bool) -> Res<PruneStat> {
    let cutoff = db::now_ts() - grace_secs.max(0);
    let sql_where = "kind <> 'rule' AND created_at < ?1 \
                     AND NOT EXISTS (SELECT 1 FROM shelf_items WHERE shelf_id = shelves.id)";
    let shelves: i64 = c
        .query_row(
            &format!("SELECT COUNT(*) FROM shelves WHERE {sql_where}"),
            params![cutoff],
            |r| r.get(0),
        )
        .map_err(e2s)?;
    if dry_run {
        return Ok(PruneStat {
            shelves,
            deleted: 0,
            dry_run: true,
        });
    }
    let deleted = c
        .execute(
            &format!("DELETE FROM shelves WHERE {sql_where}"),
            params![cutoff],
        )
        .map_err(e2s)? as i64;
    Ok(PruneStat {
        shelves,
        deleted,
        dry_run: false,
    })
}

/* ==================================================================== 测试 */

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shelf::fixture::*;
    use crate::shelf::{ShelfOpts, ShelfStore};

    /// detach 三档：**分别断言 `shelf_items` 行数与 `shelves` 行数**。
    #[test]
    fn detach_three_tiers_share_one_path() {
        let dir = tmp_dir("detach-tiers");
        let c = index_db(&dir);
        let lib1 = lib_db(&dir.join("lib-1.db"));
        seed_assets(&lib1, "D:\\素材", 1, 6, None);
        let libs = vec![make_lib(1, "D:\\素材", &dir, lib1)];
        let app = make_app(&dir, c, libs);

        let gids: Vec<i64> = (1..=6).map(|i| ids::gid(1, i)).collect();
        let mk = |kind: ShelfKind, name: &str| -> i64 {
            let id = ShelfStore::create(&app.reg, kind, name, &ShelfOpts::default()).unwrap();
            ShelfStore::add_items(&app.reg, id, &gids).unwrap();
            // 空壳清理的宽限：把建库时间挪到过去（否则同秒内 `created_at < cutoff` 不成立）
            app.reg
                .execute(
                    "UPDATE shelves SET created_at = ?1 WHERE id = ?2",
                    params![db::now_ts() - 600, id],
                )
                .unwrap();
            id
        };
        let g = mk(ShelfKind::Group, "参考");
        let sn = mk(ShelfKind::Snap, "整库快照");
        let t = mk(ShelfKind::Tag, "客户稿");
        let r = ShelfStore::create(
            &app.reg,
            ShelfKind::Rule,
            "psd",
            &ShelfOpts {
                rule: Some(crate::reg::AutoRule {
                    ext: vec!["psd".into()],
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .unwrap();

        let count_items = |c: &Connection| -> i64 {
            c.query_row("SELECT COUNT(*) FROM shelf_items", [], |r| r.get(0))
                .unwrap()
        };
        let count_shelves = |c: &Connection| -> i64 {
            c.query_row("SELECT COUNT(*) FROM shelves", [], |r| r.get(0))
                .unwrap()
        };
        assert_eq!(count_items(&app.reg), 18, "三个分类各 6 条");
        assert_eq!(count_shelves(&app.reg), 4);

        // ① 只留 tag：摘 group + snap（`keep_tags()` 的字段语义）
        let rep = detach(&app.reg, &gids, &DetachPlan::keep_tags()).unwrap();
        assert_eq!(rep.rows, 12, "6 + 6");
        assert_eq!(rep.shelves_touched, 2);
        assert_eq!(count_items(&app.reg), 6, "只剩标签的 6 条");
        assert_eq!(count_shelves(&app.reg), 4, "没开 prune_empty → 分类一个都不少");
        assert_eq!(ShelfStore::item_count(&app.reg, g).unwrap(), 0);
        assert_eq!(ShelfStore::item_count(&app.reg, sn).unwrap(), 0);
        assert_eq!(ShelfStore::item_count(&app.reg, t).unwrap(), 6, "标签必须留着");
        assert_eq!(
            ShelfStore::get(&app.reg, g).unwrap().unwrap().item_cnt,
            0,
            "item_cnt 要跟着行数走（AC-D07）"
        );
        // 规则标签一条成员行都没有，天然不受影响
        assert_eq!(ShelfStore::item_count(&app.reg, r).unwrap(), 0);

        // ② 留 tag + group：这次只摘 snap（已经空了 → 一行都删不掉）
        ShelfStore::add_items(&app.reg, sn, &gids).unwrap();
        let plan = DetachPlan {
            snaps: true,
            ..Default::default()
        };
        let rep = detach(&app.reg, &gids, &plan).unwrap();
        assert_eq!(rep.rows, 6, "只摘快照");
        assert_eq!(rep.shelves_touched, 1);
        assert_eq!(count_items(&app.reg), 6);
        assert_eq!(ShelfStore::item_count(&app.reg, t).unwrap(), 6);

        // ③ 全摘 + 清空壳：三类的行全没了，空壳被清掉，**规则标签留下**
        let plan = DetachPlan {
            prune_empty: true,
            ..DetachPlan::all()
        };
        let rep = detach(&app.reg, &gids, &plan).unwrap();
        assert_eq!(rep.rows, 6, "标签那 6 条");
        assert_eq!(count_items(&app.reg), 0);
        assert_eq!(rep.pruned, 3, "分组 / 快照 / 标签都空了 → 清掉");
        assert_eq!(count_shelves(&app.reg), 1, "只剩规则标签");
        assert_eq!(
            app.reg
                .query_row("SELECT id FROM shelves", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            r,
            "规则（`kind='rule'`）永远不删"
        );

        // 四档全不勾：一行都不许动（默认值就是"全保留"）
        // 注意上面那一步已经把「客户稿」清空并删掉了，所以这里另建一个标签
        let t2 = ShelfStore::create(&app.reg, ShelfKind::Tag, "新标签", &ShelfOpts::default())
            .unwrap();
        ShelfStore::add_items(&app.reg, t2, &gids).unwrap();
        let plan = DetachPlan::default();
        assert!(plan.is_none());
        let rep = detach(&app.reg, &gids, &plan).unwrap();
        assert_eq!(rep.rows, 0);
        assert_eq!(count_items(&app.reg), 6, "默认全保留 → 一行都不许动");

        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `prune_empty` 的 dry-run 只数不删，且**规则永远不删**。
    #[test]
    fn prune_empty_dry_run_and_rule_survival() {
        let dir = tmp_dir("prune-empty");
        let c = index_db(&dir);
        let app = make_app(&dir, c, Vec::new());
        let live = ShelfStore::create(&app.reg, ShelfKind::Tag, "有东西", &ShelfOpts::default())
            .unwrap();
        ShelfStore::add_items(&app.reg, live, &[ids::gid(1, 1)]).unwrap();
        let empty = ShelfStore::create(&app.reg, ShelfKind::Group, "空的", &ShelfOpts::default())
            .unwrap();
        let rule = ShelfStore::create(
            &app.reg,
            ShelfKind::Rule,
            "psd",
            &ShelfOpts {
                rule: Some(crate::reg::AutoRule {
                    ext: vec!["psd".into()],
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .unwrap();
        // 三行的 created_at 都挪到过去（宽限之外）
        app.reg
            .execute(
                "UPDATE shelves SET created_at = ?1",
                params![db::now_ts() - 600],
            )
            .unwrap();

        let dry = prune_empty(&app.reg, 0, true).unwrap();
        assert_eq!(dry.shelves, 1, "只有「空的」命中");
        assert_eq!(dry.deleted, 0);
        assert_eq!(
            app.reg
                .query_row("SELECT COUNT(*) FROM shelves", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            3,
            "dry-run 不许删"
        );

        let real = prune_empty(&app.reg, 0, false).unwrap();
        assert_eq!(real.deleted, 1);
        let left: Vec<i64> = {
            let mut st = app.reg.prepare("SELECT id FROM shelves ORDER BY id").unwrap();
            st.query_map([], |r| r.get(0))
                .unwrap()
                .filter_map(|x| x.ok())
                .collect()
        };
        assert_eq!(left, vec![live, rule], "空的被删，有东西的和规则的都在");
        assert!(!left.contains(&empty));

        // 宽限内的不删
        let fresh = ShelfStore::create(&app.reg, ShelfKind::Snap, "刚建的", &ShelfOpts::default())
            .unwrap();
        let rep = prune_empty(&app.reg, 300, false).unwrap();
        assert_eq!(rep.deleted, 0, "宽限内不许删");
        assert!(ShelfStore::get(&app.reg, fresh).unwrap().is_some());

        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// **AC：`prune_placeholders` 的 dry-run 预览包含"其中 N 条缺 hash，无法自动认回"**。
    #[test]
    fn prune_placeholders_preview_reports_no_hash() {
        let dir = tmp_dir("prune-ph");
        let c = index_db(&dir);
        let lib1 = lib_db(&dir.join("lib-1.db"));
        // 1..=3 活着，4..=6 missing（FileGone）
        seed_assets(&lib1, "D:\\素材", 1, 6, Some(4));
        let root = dir.join("素材");
        std::fs::create_dir_all(&root).unwrap();
        let libs = vec![make_lib(1, &root.to_string_lossy(), &dir, lib1)];
        let app = make_app(&dir, c, libs);
        // 库墓碑：一张"30 天前移除"的库 9（LibGone 的时间闸门靠它）
        app.reg
            .execute_batch(
                "CREATE TABLE IF NOT EXISTS lib_tombstones (
                   id INTEGER PRIMARY KEY, root TEXT NOT NULL,
                   name TEXT NOT NULL DEFAULT '', removed_at INTEGER NOT NULL);",
            )
            .unwrap();
        app.reg
            .execute(
                "INSERT INTO lib_tombstones (id, root, name, removed_at) VALUES (9, 'Z:\\旧盘', '旧盘', ?1)",
                params![db::now_ts() - 40 * 86_400],
            )
            .unwrap();

        let s = ShelfStore::create(&app.reg, ShelfKind::Tag, "客户稿", &ShelfOpts::default()).unwrap();
        // 3 条 FileGone（无 hash）+ 2 条 LibGone（1 条有 hash、1 条没有）+ 3 条活着
        let mut gids: Vec<i64> = (1..=3).map(|i| ids::gid(1, i)).collect();
        gids.extend((4..=6).map(|i| ids::gid(1, i)));
        gids.push(ids::gid(9, 1));
        gids.push(ids::gid(9, 2));
        ShelfStore::add_items(&app.reg, s, &gids).unwrap();
        app.reg
            .execute(
                "UPDATE shelf_items SET hash = 'ab12' WHERE asset_gid = ?1",
                params![ids::gid(9, 1)],
            )
            .unwrap();
        // 计数新鲜（条件 ③）：24 h 内对过账
        app.reg
            .execute(
                "UPDATE shelves SET live_cnt = 3, cnt_at = ?1 WHERE id = ?2",
                params![db::now_ts() - 60, s],
            )
            .unwrap();

        /* 注意 `include_recent: true`：`FileGone` 在 schema 里**没有"从什么时候开始缺"**
           这个字段（附录 A5 的条件 ② 是靠 `lib_tombstones.removed_at` 判的，而库 1 还活着）。
           所以默认档位下 FileGone 一律不放行 —— 这里显式勾上"包含最近 30 天内的"，
           模拟用户在确认框里主动放宽。 */
        let opts = PruneOpts {
            include_recent: true,
            ..PruneOpts::default()
        };
        let p = prune_placeholders(&app.reg, &app, &opts).unwrap();
        assert!(p.dry_run, "默认只预览");
        assert_eq!(p.by_state.get("fileGone").copied(), Some(3), "{:?}", p.by_state);
        assert_eq!(p.by_state.get("libGone").copied(), Some(2), "{:?}", p.by_state);
        assert_eq!(p.total, 5, "FileGone 3 + LibGone 2");
        assert_eq!(p.no_hash, 4, "3 条 FileGone + 1 条 LibGone 缺 hash");
        assert_eq!(p.recoverable, 1, "有 hash 的那条还有机会认回");
        assert_eq!(p.deleted, 0);
        assert!(
            p.note.contains("缺 hash，无法自动认回"),
            "预览必须点明这一点：{}",
            p.note
        );
        assert!(p.note.contains('4'), "N 要写出来：{}", p.note);
        // dry-run 一行都不许删
        assert_eq!(ShelfStore::item_count(&app.reg, s).unwrap(), 8);
        assert!(!std::path::Path::new(&p.backup_path).exists(), "dry-run 不落备份");

        // 真删：条数与预览一致；落备份；`item_cnt` 跟着减
        let real = prune_placeholders(
            &app.reg,
            &app,
            &PruneOpts {
                include_recent: true,
                dry_run: false,
                ..PruneOpts::default()
            },
        )
        .unwrap();
        assert_eq!(real.deleted, real.total);
        assert!(real.total > 0);
        assert!(std::path::Path::new(&real.backup_path).is_file(), "执行前必须落备份");
        assert_eq!(
            ShelfStore::item_count(&app.reg, s).unwrap(),
            8 - real.deleted,
            "行数与 item_cnt 必须同步"
        );
        assert_eq!(
            ShelfStore::get(&app.reg, s).unwrap().unwrap().item_cnt,
            ShelfStore::item_count(&app.reg, s).unwrap()
        );

        // 附录 A5 ④「可撤销」：清理备份必须能被 `restore_backup` 认（kind = shelf-prune）
        let back = crate::shelf_reset::restore_backup(
            &app.reg,
            std::path::Path::new(&real.backup_path),
        )
        .unwrap();
        assert_eq!(back.shelf_items, real.deleted as usize, "被删的行要能全部恢复");
        assert_eq!(
            ShelfStore::item_count(&app.reg, s).unwrap(),
            8,
            "恢复后 8 行都在"
        );

        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 三道闸门各自都要真的挡住：`RowGone` 默认不勾、计数过期不动、没有墓碑不动。
    #[test]
    fn prune_placeholders_respects_every_gate() {
        let dir = tmp_dir("prune-gates");
        let c = index_db(&dir);
        let lib1 = lib_db(&dir.join("lib-1.db"));
        seed_assets(&lib1, "D:\\素材", 1, 2, None);
        let root = dir.join("素材");
        std::fs::create_dir_all(&root).unwrap();
        let libs = vec![make_lib(1, &root.to_string_lossy(), &dir, lib1)];
        let app = make_app(&dir, c, libs);
        let s = ShelfStore::create(&app.reg, ShelfKind::Group, "参考", &ShelfOpts::default()).unwrap();
        // 2 条 RowGone（库内 id 100/101 没有行）
        ShelfStore::add_items(&app.reg, s, &[ids::gid(1, 100), ids::gid(1, 101)]).unwrap();

        // 计数过期（cnt_at = 0）→ 先跳过
        let p = prune_placeholders(
            &app.reg,
            &app,
            &PruneOpts {
                include_recent: true,
                include_row_gone: true,
                ..PruneOpts::default()
            },
        )
        .unwrap();
        assert_eq!(p.by_state.get("rowGone").copied(), Some(2));
        assert_eq!(p.total, 0, "计数不新鲜 → 一条都不许动");
        assert_eq!(p.stale, 2);

        // 计数新鲜，但 RowGone 默认不勾
        app.reg
            .execute(
                "UPDATE shelves SET cnt_at = ?1 WHERE id = ?2",
                params![db::now_ts(), s],
            )
            .unwrap();
        let p = prune_placeholders(&app.reg, &app, &PruneOpts::default()).unwrap();
        assert_eq!(p.total, 0, "RowGone 默认不勾");

        // 显式勾上才动
        let p = prune_placeholders(
            &app.reg,
            &app,
            &PruneOpts {
                include_row_gone: true,
                include_recent: true,
                ..PruneOpts::default()
            },
        )
        .unwrap();
        assert_eq!(p.total, 2);
        assert_eq!(p.no_hash, 2, "add_items 没带 hash");

        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
