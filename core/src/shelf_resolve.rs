//! 打开一个 shelf：**成员表解析 + 三类缺失占位判定**（施工图 §4.1 / §4.2）。
//!
//! # 三步，全部 O(page)
//!
//! 分类在 `index.db`、素材在各自的 `lib.db`，跨文件 JOIN 做不到（`ATTACH` 被否掉了，
//! 理由见施工图 §5.5.3：一个坏库会带垮整个侧栏）。所以：
//!
//! 1. `index.db` 里取**一页**成员行（keyset，覆盖索引，不回表）；
//! 2. `ids::group_by_lib` 拆库，每库**一条**批量点查（`< 200` 参数化 `IN`，
//!    `>= 200` 临时表 push-down，见 [`crate::paging`]）；
//! 3. 按 `seq` 拼回顺序，逐条判四态。
//!
//! # 四态（施工图 §4.2.1，优先级不许模糊）
//!
//! | 序 | 条件 | 状态 | 自救动作 |
//! |---|---|---|---|
//! | 1 | gid 的高位库号不在 `app.libs()` 里 | `LibGone` | 重新添加这个库 |
//! | 2 | 库在，但 `assets` 里没有这个库内 id | `RowGone` | 重扫这个库 |
//! | 3 | 行在，但 `missing = 1` | `FileGone` | 把移动硬盘插上再重扫 |
//! | 4 | 行在且 `missing = 0` | `Live` | — |
//!
//! 三种缺失要分开，因为**给出的自救动作不同**；合成一种"缺失"，用户就不知道该干什么。
//!
//! # N10 红线：只信 `assets.missing`，绝不碰文件系统
//!
//! 判定"这张图还在不在"**只看索引里的 `missing` 位**。滚动路径上每页 200 条 ×
//! `stat()` = 滚动直接掉到个位数帧率，而且网络盘一旦掉线整页都会变灰。
//! 文件系统的真相由扫描（`scan.rs`）负责写回 `missing`，这里只读。
//!
//! # 为什么不用两个查询区分 `RowGone` / `FileGone`
//!
//! 施工图伪代码写的是"先查 `missing=0` 的，再单独查一次 `missing=1` 的"。这里合成
//! **一条**（不放 `missing` 过滤、把 `missing` 列取回来）：
//! 少一次点查、分类结论逐条相同，而且不会出现"两次查询之间那行被重扫删掉了"
//! 导致同一条既不在 A 集合也不在 B 集合的窗口。

use std::collections::HashMap;

use rusqlite::Connection;
use serde::Deserialize;

use crate::model::{Asset, AssetQuery};

use crate::db::Res;
use crate::ids;
use crate::paging::{self, IdQuery};
use crate::shelf::{ShelfItemRow, ShelfKind, ShelfStore};
use crate::App;

/// 一条成员在界面上的状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemState {
    /// 行在、`missing = 0`：正常卡
    Live,
    /// 库本身不在 `app.libs()` 里（被移除 / 盘没插）：灰卡 + "原属 X（已移除）"
    LibGone,
    /// 库在，但索引里没有这个库内 id（被改名 / 移走 / 重扫换了 id）：灰卡 + "已不在索引中"
    RowGone,
    /// 行在但 `missing = 1`（文件找不到）：灰卡 + "文件找不到"
    FileGone,
}

impl ItemState {
    /// 是否是一张灰卡（占位）。
    pub fn is_placeholder(self) -> bool {
        !matches!(self, ItemState::Live)
    }

    /// 界面文案的 key（前端按它选文案，三种占位各不相同）。
    pub fn as_str(self) -> &'static str {
        match self {
            ItemState::Live => "live",
            ItemState::LibGone => "libGone",
            ItemState::RowGone => "rowGone",
            ItemState::FileGone => "fileGone",
        }
    }
}

/// 一页里的一条。
#[derive(Debug, Clone, PartialEq)]
pub struct ShelfItem {
    /// 全局素材 id。占位时**也可能有**（gid 还在，只是解析不到素材）。
    pub gid: Option<i64>,
    /// shelf 内顺序（也是游标）
    pub seq: i64,
    pub added_at: i64,
    pub state: ItemState,
    /// 文件名（占位时用"最后已知"值）
    pub name: String,
    /// 后缀（小写、不带点；占位时用"最后已知"值，用来出后缀徽标）
    pub ext: String,
    /// 大小（字节；占位时用"最后已知"值）
    pub size: i64,
    /// 所在目录的完整路径（`LibGone` / `RowGone` 时是空串 —— 拿不到）
    pub dir_path: String,
    /// 相对库根的目录（界面上短一些）
    pub rel_dir: String,
    pub w: Option<i32>,
    pub h: Option<i32>,
    pub mtime: i64,
    pub hash: Option<String>,
}

/// 一页。
#[derive(Debug, Clone, PartialEq)]
pub struct ShelfPage {
    pub items: Vec<ShelfItem>,
    /// 下一页游标（= 本页最后一条的 `seq`；本页不满 = 没有下一页）
    pub next_cursor: Option<i64>,
    /// 规则型（`kind='rule'`）的下一页游标（不透明字符串，`mtime:lib:local`）。
    ///
    /// 规则命中跨库合并后按 `(mtime, lib, id)` 排序，单个 `i64` 装不下三列；
    /// 成员型（group / snap / tag）恒为 `None`，仍走 `next_cursor`（seq）。
    pub next_rule_cursor: Option<String>,
    /// `shelves.item_cnt`（物化值，含占位）
    pub total: i64,
    /// `shelves.live_cnt`（缓存值，`None` = 脏）
    pub live: Option<i64>,
    /// 筛选/排序查询（`resolve_query`）的下一页游标：与主列表同口径 `(排序键, 全局 id)`；
    /// `name_asc` 的第一维是"已取条数"。默认路径（seq / 规则默认）恒为 `None`。
    pub next_query_cursor: Option<(i64, i64)>,
}

/// 计数明细（施工图 §4.2.2 / `ShelfResolver` 的 `recount` 返回值）。
///
/// 与 [`ShelfPage`] 的区别：那个是"这一页长什么样"，这个是"整个分类现在有多少张、
/// 其中多少张是灰卡、灰卡各是哪种"。侧栏的 `12 项 · 其中 3 项缺失` 与设置页的
/// "诊断"都读它。
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ShelfStats {
    /// 成员行数（含占位；`rule` 恒 0）
    pub item_cnt: i64,
    /// 缓存的对账结果（`None` = 脏）
    pub live_cnt: Option<i64>,
    /// 库本身不在 `app.libs()` 里的行数
    pub lib_gone: i64,
    /// 库在、但 `assets` 里没有这个库内 id 的行数
    pub row_gone: i64,
    /// 行在但 `missing = 1` 的行数
    pub file_gone: i64,
    /// 计数采样时间（`shelves.cnt_at`）
    pub last_recount_at: i64,
}

/// 单次统计扫多少行（与 `shelf_recount::BATCH_LIMIT` 同量级：一批一批走，
/// 内存占用与分类大小无关）。
const STATS_BATCH: usize = 2000;

/// 统计一个分类的三类占位分布（**只读，不写 `live_cnt`**）。
///
/// 为什么要单独一条路而不是复用 [`resolve_page_in`]：那个要的是"一页 + 顺序 +
/// 派生显示字段"，这里要的是"全量的三个数"。硬用分页拼就等于把 20 万成员分 1000 页
/// 走一遍还要丢掉每页的结果，得不偿失。
///
/// 成本：一次 `shelf_items` 的 keyset 扫描（走主键，`STATS_BATCH` 一批）+ 每批
/// 逐库一条 `IN (...)` 点查。20 万成员约几百毫秒 —— 所以它是**显式动作**
/// （侧栏"刷新计数" / 打开诊断页），不在滚动 / 翻页路径上跑。
///
/// 判据与 [`resolve_page_in`] **逐条一致**（同样是四态优先级：库 → 行 → `missing`）；
/// 两处若漂移，用户会看到"卡片是灰的，但统计说它活着"。
pub fn stats(c: &Connection, app: &App, shelf_id: i64) -> Res<ShelfStats> {
    let row = ShelfStore::get(c, shelf_id)?.ok_or_else(|| format!("没有这个分类（#{shelf_id}）"))?;
    let mut out = ShelfStats {
        item_cnt: row.item_cnt,
        /* 判据只有一份（`ShelfRow::shown_count()`，AM081-510）：成员型走它，
           陈旧/脏 → `None`（对账 toast 才会说 `… 张全在`，不是 `0 张全在`）。
           `rule` 没有成员计数概念，`live_cnt` 对它恒 NULL，原样带出。 */
        live_cnt: if row.kind.has_items() {
            row.shown_count()
        } else {
            row.live_cnt
        },
        last_recount_at: row.cnt_at,
        ..Default::default()
    };
    let mut cursor: Option<i64> = None;
    loop {
        let gids = stats_batch(c, shelf_id, cursor, STATS_BATCH)?;
        if gids.is_empty() {
            break;
        }
        cursor = gids.last().copied();

        // 每库一条批量点查：`missing` 一律取回来（与分页同理，不靠两次查询）
        let mut found: HashMap<i64, bool> = HashMap::with_capacity(gids.len());
        for (lib_id, locals) in ids::group_by_lib(&gids) {
            let Some(lib) = app.lib_conn(lib_id) else {
                continue; // 库不在 → 这一批全是 LibGone
            };
            if locals.is_empty() {
                continue;
            }
            let q = IdQuery {
                select: "a.id, a.missing",
                from: "assets a",
                cond: "",
                id_col: "a.id",
                tail: "",
            };
            let hits = paging::query_by_ids(&lib, &locals, &q, |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)? != 0))
            })?;
            for (local, missing) in hits {
                found.insert(ids::gid(lib_id, local), missing);
            }
        }
        for g in &gids {
            match (app.lib_conn(ids::lib_of(*g)).is_some(), found.get(g)) {
                (false, _) => out.lib_gone += 1,
                (true, None) => out.row_gone += 1,
                (true, Some(true)) => out.file_gone += 1,
                // Live：四个数都不加（`item_cnt - 三个占位 = 活着`，不必单独存）
                (true, Some(false)) => {}
            }
        }
    }
    Ok(out)
}

/// 按 `asset_gid` 游标取一批（走主键 `(shelf_id, asset_gid)`）。
fn stats_batch(
    c: &Connection,
    shelf_id: i64,
    cursor: Option<i64>,
    batch: usize,
) -> Res<Vec<i64>> {
    let mut out: Vec<i64> = Vec::with_capacity(batch);
    if let Some(cur) = cursor {
        let mut st = c
            .prepare_cached(
                "SELECT asset_gid FROM shelf_items \
                  WHERE shelf_id = ?1 AND asset_gid > ?2 ORDER BY asset_gid LIMIT ?3",
            )
            .map_err(|e| e.to_string())?;
        let mut rows = st
            .query(rusqlite::params![shelf_id, cur, batch as i64])
            .map_err(|e| e.to_string())?;
        while let Some(r) = rows.next().map_err(|e| e.to_string())? {
            out.push(r.get(0).map_err(|e| e.to_string())?);
        }
    } else {
        let mut st = c
            .prepare_cached(
                "SELECT asset_gid FROM shelf_items \
                  WHERE shelf_id = ?1 ORDER BY asset_gid LIMIT ?2",
            )
            .map_err(|e| e.to_string())?;
        let mut rows = st
            .query(rusqlite::params![shelf_id, batch as i64])
            .map_err(|e| e.to_string())?;
        while let Some(r) = rows.next().map_err(|e| e.to_string())? {
            out.push(r.get(0).map_err(|e| e.to_string())?);
        }
    }
    Ok(out)
}

/// 在 `app` 的已打开库上解析一页。
pub fn resolve_page(
    c: &Connection,
    app: &App,
    shelf_id: i64,
    cursor: Option<i64>,
    limit: usize,
) -> Res<ShelfPage> {
    resolve_page_in(c, &app.libs, shelf_id, cursor, limit)
}

/// 解析一页的实现（连接 + 库列表）。单独拆出来是为了让单测能直接给一组库，
/// 不必把整个 `App` 的启动流程跑一遍。
pub fn resolve_page_in(
    c: &Connection,
    libs: &[crate::Lib],
    shelf_id: i64,
    cursor: Option<i64>,
    limit: usize,
) -> Res<ShelfPage> {
    let row = ShelfStore::get(c, shelf_id)?.ok_or_else(|| format!("没有这个分类（#{shelf_id}）"))?;
    if row.kind == ShelfKind::Rule {
        // 规则没有成员行：分页在 assets 的 keyset 上做，走 `shelf_rule::RuleQuery::page`。
        // 这里明确报错，而不是"返回空页" —— 空页会被界面当成"这个自动标签一张都没命中"。
        return Err(format!(
            "「{}」是自动标签：它没有成员表，请在素材上按规则查询（shelf_rule::RuleQuery）",
            row.name
        ));
    }

    let members = paging::page_by_seq(c, shelf_id, cursor, limit)?;
    if members.is_empty() {
        return Ok(ShelfPage {
            items: Vec::new(),
            next_cursor: None,
            next_rule_cursor: None,
            total: row.item_cnt,
            /* 判据只有一份（`ShelfRow::shown_count()`，AM081-510）：有成员但从没对账
               （`cnt_at == 0`）时 `live_cnt` 是建库时的旧 0 → `None`（头部显示 `计数 …`）。 */
            live: row.shown_count(),
            next_query_cursor: None,
        });
    }

    // ① 按库拆开，逐库一条批量点查
    let gids: Vec<i64> = members.iter().map(|m| m.gid).collect();
    let mut found: HashMap<i64, LiveRow> = HashMap::with_capacity(gids.len());
    for (lib_id, locals) in ids::group_by_lib(&gids) {
        // 库不在 `app.libs()` 里 → 这一批全是 `LibGone`，连查都不用查（优先级第 1 条）
        let Some(lib) = libs.iter().find(|l| l.id == lib_id) else {
            continue;
        };
        if locals.is_empty() {
            continue;
        }
        let q = IdQuery {
            select: "a.id, a.name, a.ext, a.size, a.mtime, a.width, a.height, a.missing, d.path",
            from: "assets a JOIN dirs d ON d.id = a.dir_id",
            // 故意不加 `missing = 0`：`missing = 1` 的行也要取回来，才能区分 RowGone / FileGone
            cond: "",
            id_col: "a.id",
            tail: "",
        };
        let rows = paging::query_by_ids(&lib.conn, &locals, &q, |r| {
            Ok(LiveRow {
                local_id: r.get(0)?,
                name: r.get(1)?,
                ext: r.get(2)?,
                size: r.get(3)?,
                mtime: r.get(4)?,
                w: r.get(5)?,
                h: r.get(6)?,
                missing: r.get::<_, i64>(7)? != 0,
                dir_path: r.get(8)?,
            })
        })?;
        for v in rows {
            found.insert(ids::gid(lib_id, v.local_id), v);
        }
    }

    // ② 按 seq 顺序拼回（顺序唯一来源是成员行的 seq，绝不按 mtime 重排）
    let mut items: Vec<ShelfItem> = Vec::with_capacity(members.len());
    for m in &members {
        let lib_id = ids::lib_of(m.gid);
        let lib = libs.iter().find(|l| l.id == lib_id);
        let hit = found.get(&m.gid);
        let state = match (lib, hit) {
            (None, _) => ItemState::LibGone,
            (Some(_), None) => ItemState::RowGone,
            (Some(_), Some(v)) if v.missing => ItemState::FileGone,
            (Some(_), Some(_)) => ItemState::Live,
        };
        items.push(build_item(m, state, hit, lib.map(|l| l.root.as_str())));
    }

    let next_cursor = if members.len() == paging::clamp_limit(limit) {
        members.last().map(|m| m.seq)
    } else {
        None
    };
    Ok(ShelfPage {
        items,
        next_cursor,
        next_rule_cursor: None,
        total: row.item_cnt,
        // 同上面那条早返回：唯一判据在 `shown_count()` 里（AM081-510）
        live: row.shown_count(),
        next_query_cursor: None,
    })
}

/// 规则型（`kind='rule'`）分类的一页命中（AM081-532）。
///
/// 规则没有 `shelf_items` 成员行，命中集按规则跨库现算。返回的 [`ShelfItem`] 一律
/// `Live`（规则只匹配 `missing = 0` 的素材，不会有占位卡）；`seq` 用全局 id（唯一、
/// 跨页不重复，前端拿它当 key / 去重）。分页游标走 [`ShelfPage::next_rule_cursor`]。
///
/// `total` 优先读 `rule_cnt`（侧栏 / 标签树刷新时由 `refresh_stale` 落盘）；
/// 没算过（`NULL`）时现算一次（不写库 —— 写库归 `RuleQuery::refresh_counts`）。
pub fn resolve_rule_page(
    c: &Connection,
    libs: &[crate::Lib],
    shelf_id: i64,
    cursor: Option<&str>,
    limit: usize,
) -> Res<ShelfPage> {
    let row = ShelfStore::get(c, shelf_id)?.ok_or_else(|| format!("没有这个分类（#{shelf_id}）"))?;
    if row.kind != ShelfKind::Rule {
        return Err(format!(
            "「{}」不是自动标签，请走成员分页（am_shelf_items_page）",
            row.name
        ));
    }
    let rule = row
        .rule_json
        .as_deref()
        .and_then(crate::reg::parse_rule)
        .ok_or_else(|| format!("「{}」的规则读不出来", row.name))?;
    let cur = match cursor.map(str::trim).filter(|s| !s.is_empty()) {
        None => None,
        Some(s) => Some(
            crate::shelf_rule::parse_cursor(s)
                .ok_or_else(|| format!("规则分页游标无效：{s}"))?,
        ),
    };
    let limit = paging::clamp_limit(limit);
    let (hits, next) = crate::shelf_rule::RuleQuery::page_merged(libs, &rule, cur, limit)?;
    let total = match row.rule_cnt {
        Some(n) => n,
        None => {
            let pair = [(shelf_id, rule.clone())];
            let mut n = 0i64;
            for lib in libs {
                if let Some(x) = crate::shelf_rule::RuleQuery::count_all(&lib.conn, &pair)?
                    .get(&shelf_id)
                {
                    n += *x;
                }
            }
            n
        }
    };
    let mut items: Vec<ShelfItem> = Vec::with_capacity(hits.len());
    for (lib_id, h) in hits {
        let gid = ids::gid(lib_id, h.id);
        let root = libs
            .iter()
            .find(|l| l.id == lib_id)
            .map(|l| l.root.as_str())
            .unwrap_or("");
        items.push(ShelfItem {
            gid: Some(gid),
            seq: gid,
            added_at: 0,
            state: ItemState::Live,
            name: h.name,
            ext: h.ext,
            size: h.size,
            dir_path: h.dir_path.clone(),
            rel_dir: rel_dir(root, &h.dir_path),
            w: h.w,
            h: h.h,
            mtime: h.mtime,
            hash: None,
        });
    }
    Ok(ShelfPage {
        items,
        next_cursor: None,
        next_rule_cursor: next.map(|(m, l, i)| crate::shelf_rule::encode_cursor(m, l, i)),
        total,
        // 规则只命中 `missing = 0` 的素材：全部命中都是活的（没有缺卡）
        live: Some(total),
        next_query_cursor: None,
    })
}

/// 库里查到的一行素材（只有库内 id，全局 id 由调用方拼）。
struct LiveRow {
    local_id: i64,
    name: String,
    ext: String,
    size: i64,
    mtime: i64,
    w: Option<i32>,
    h: Option<i32>,
    /// `assets.missing != 0`：**唯一**的"文件还在不在"判据（N10）
    missing: bool,
    dir_path: String,
}

/// 拼一条展示数据：活着的用库里的现值，缺的用 `shelf_items` 的"最后已知"值。
fn build_item(
    m: &ShelfItemRow,
    state: ItemState,
    hit: Option<&LiveRow>,
    lib_root: Option<&str>,
) -> ShelfItem {
    match (state, hit) {
        (ItemState::Live, Some(v)) | (ItemState::FileGone, Some(v)) => ShelfItem {
            gid: Some(m.gid),
            seq: m.seq,
            added_at: m.added_at,
            state,
            name: v.name.clone(),
            ext: v.ext.clone(),
            size: v.size,
            dir_path: v.dir_path.clone(),
            rel_dir: lib_root.map(|root| rel_dir(root, &v.dir_path)).unwrap_or_default(),
            w: v.w,
            h: v.h,
            mtime: v.mtime,
            // 行在就用库里的 hash 刷新（rebind 靠它）；库里没有就退回成员行记的值
            hash: m.hash.clone(),
        },
        // LibGone / RowGone：assets 行已经不可读，只能给出"最后已知"
        _ => ShelfItem {
            gid: Some(m.gid),
            seq: m.seq,
            added_at: m.added_at,
            state,
            name: m.last_name.clone(),
            ext: m.last_ext.clone(),
            size: m.last_size,
            dir_path: String::new(),
            rel_dir: String::new(),
            w: None,
            h: None,
            /* 0.8 W4：`last_mtime` 现在真的有值了（打标签时顺手带回 / `shelf_repair` 补），
               所以占位卡不再恒返回 0 —— 那个 0 会让"按时间排序 / 显示日期"把占位全挤到 1970。
               D4 的口径没变：这个字段只用于显示与 R10 的三元组兜底，**不参与"还在不在"的判定**。 */
            mtime: m.last_mtime,
            hash: m.hash.clone(),
        },
    }
}

/// 把绝对目录路径削成相对库根的短路径（大小写不敏感；削不掉就原样返回）。
fn rel_dir(root: &str, dir_path: &str) -> String {
    let root = root.trim_end_matches(['/', '\\']);
    let d = dir_path.trim_end_matches(['/', '\\']);
    if root.is_empty() {
        return d.to_string();
    }
    let (lr, ld) = (root.to_lowercase(), d.to_lowercase());
    if ld == lr {
        return String::new();
    }
    if ld.starts_with(&lr) {
        /* 用 `str::get` 而不是 `&d[root.len()..]`：`to_lowercase()` 会改变字节长度
           （`İ` U+0130 是小写后变长、`ẞ` 变短），直接按 root 的字节数切可能切在
           半个 UTF-8 字符中间 → panic。切不了就原样返回，显示层能接受长路径。 */
        if let Some(rest) = d.get(root.len()..) {
            return rest.trim_start_matches(['/', '\\']).to_string();
        }
    }
    d.to_string()
}


/* ============================================================================
   AM-0031 · 分类视图内的筛选 / 排序（成员型：分组 / 快照 / 标签；规则型：自动标签）
   ============================================================================ */

/// 分类视图内的筛选 / 排序条件：与主列表 `AssetQuery` 的筛选子集**同口径**。
///
/// 为什么不直接复用 `AssetQuery`：分类视图没有目录（`dirId`）、没有内置自动标签
/// （`autoTag`），前端也不该给分类查询送 `ids` / `libs`。这里只留四个筛选项 + 排序，
/// 由 `to_query` 翻成 `AssetQuery` 再走 `App::list_gids` / `App::list_rule`。
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ShelfFilter {
    /// 类型筛选（`KINDS_OF` 映射后的 kind 整数）；空 = 不筛
    pub kinds: Option<Vec<i32>>,
    /// 搜索词（文件名 / 备注，与主列表同一个 FTS / instr 口径）
    pub text: Option<String>,
    /// 色桶名（red / orange / …）；空 = 不筛
    pub color: Option<String>,
    /// 评分下限（1–5）；None / 0 = 不筛
    pub min_rating: Option<i32>,
    /// `seq`（成员顺序，默认）| `mtime_desc` | `name_asc` | `size_desc` | `rating_desc`
    pub sort: Option<String>,
}

impl ShelfFilter {
    pub fn sort_key(&self) -> &str {
        self.sort.as_deref().unwrap_or("seq")
    }

    fn has_conditions(&self) -> bool {
        self.kinds.as_ref().map(|v| !v.is_empty()).unwrap_or(false)
            || self
                .text
                .as_deref()
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false)
            || self
                .color
                .as_deref()
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false)
            || self.min_rating.map(|n| n > 0).unwrap_or(false)
    }

    /// 是否要求「成员顺序」（seq；默认）
    pub fn wants_member_seq(&self) -> bool {
        matches!(self.sort_key(), "seq" | "" | "default")
    }

    /// 成员型分类是否走"默认 seq 顺序 + 缺失占位原位"的老路（AM-0030 行为逐项不变）
    pub fn is_member_default(&self) -> bool {
        !self.has_conditions() && self.wants_member_seq()
    }

    fn to_query(&self, sort: &str, cursor: Option<(i64, i64)>, limit: usize) -> AssetQuery {
        AssetQuery {
            kinds: self.kinds.clone().filter(|v| !v.is_empty()),
            text: self.text.clone(),
            color: self.color.clone(),
            min_rating: self.min_rating,
            sort: Some(sort.to_string()),
            cursor,
            limit: Some(limit as i64),
            ..Default::default()
        }
    }
}

/// 未知 / `seq` / 空写法一律落回 `mtime_desc`（列表默认排序，与 `db::list_assets` 一致）
fn normalize_sort(s: &str) -> &'static str {
    match s {
        "name_asc" => "name_asc",
        "size_desc" => "size_desc",
        "rating_desc" => "rating_desc",
        _ => "mtime_desc",
    }
}

/// 某分类的全部成员 gid（按 `seq` 顺序；走 `idx_shelf_items_seq` 覆盖索引）。
///
/// 只在"带筛选或非默认排序"的查询路径上调用：成员集合要当 id 限制交给各库 SQL，
/// 跨文件 JOIN 做不到（施工图 §5.5.3）。默认 seq 分页不读它（`resolve_page` 按页取）。
fn all_member_gids(c: &Connection, shelf_id: i64) -> Res<Vec<i64>> {
    let mut st = c
        .prepare_cached(
            "SELECT asset_gid FROM shelf_items WHERE shelf_id = ?1 ORDER BY seq",
        )
        .map_err(|e| e.to_string())?;
    let mut rows = st.query([shelf_id]).map_err(|e| e.to_string())?;
    let mut out: Vec<i64> = Vec::new();
    while let Some(r) = rows.next().map_err(|e| e.to_string())? {
        out.push(r.get(0).map_err(|e| e.to_string())?);
    }
    Ok(out)
}

/// `Asset` → 分类页里的 `ShelfItem`（筛选路径恒为活素材；`seq = gid` 作跨页稳定去重键）。
fn asset_to_item(a: &Asset, root: &str) -> ShelfItem {
    let dir_path = a
        .path
        .strip_suffix(&a.name)
        .map(|s| s.trim_end_matches(['\\', '/']))
        .unwrap_or("")
        .to_string();
    ShelfItem {
        gid: Some(a.id),
        seq: a.id,
        added_at: a.added_at,
        state: ItemState::Live,
        name: a.name.clone(),
        ext: a.ext.clone(),
        size: a.size,
        rel_dir: rel_dir(root, &dir_path),
        dir_path,
        w: a.width.map(|v| v as i32),
        h: a.height.map(|v| v as i32),
        mtime: a.mtime,
        hash: None,
    }
}

/// 下一页游标（与前端主列表 `loadPage` 的游标构造同口径）：
/// - `name_asc`：`(已取条数, 最后一行 gid)`；
/// - `size_desc` / `rating_desc` / `mtime_desc`：`(排序键值, 最后一行 gid)`；
/// - 本页不满 `limit` → 没有下一页。
fn next_query_cursor(
    rows: &[Asset],
    sort: &str,
    cursor: Option<(i64, i64)>,
    limit: usize,
) -> Option<(i64, i64)> {
    if rows.len() < limit {
        return None;
    }
    let last = rows.last()?;
    Some(match sort {
        "name_asc" => (
            cursor.map(|c| c.0.max(0)).unwrap_or(0) + rows.len() as i64,
            last.id,
        ),
        "size_desc" => (last.size, last.id),
        "rating_desc" => (last.rating as i64, last.id),
        _ => (last.mtime, last.id),
    })
}

fn query_page_of(assets: Vec<Asset>, libs: &[crate::Lib], next: Option<(i64, i64)>, total: i64) -> ShelfPage {
    let items = assets
        .iter()
        .map(|a| {
            let root = libs
                .iter()
                .find(|l| l.id == crate::ids::lib_of(a.id))
                .map(|l| l.root.as_str())
                .unwrap_or("");
            asset_to_item(a, root)
        })
        .collect();
    ShelfPage {
        items,
        next_cursor: None,
        next_rule_cursor: None,
        total,
        // 筛选 / 排序路径只返回活素材（`missing = 0`）：没有缺失占位，`live = total`
        live: Some(total),
        next_query_cursor: next,
    }
}

/// 某分类的全部成员 `(seq, gid)`，按 `seq` 升序（走 `idx_shelf_items_seq` 覆盖索引）。
fn all_member_rows(c: &Connection, shelf_id: i64) -> Res<Vec<(i64, i64)>> {
    let mut st = c
        .prepare_cached("SELECT seq, asset_gid FROM shelf_items WHERE shelf_id = ?1 ORDER BY seq")
        .map_err(|e| e.to_string())?;
    let mut rows = st.query([shelf_id]).map_err(|e| e.to_string())?;
    let mut out: Vec<(i64, i64)> = Vec::new();
    while let Some(r) = rows.next().map_err(|e| e.to_string())? {
        out.push((
            r.get(0).map_err(|e| e.to_string())?,
            r.get(1).map_err(|e| e.to_string())?,
        ));
    }
    Ok(out)
}

/// 成员型分类「成员顺序 + 筛选」（排序仍是 `seq`，只叠筛选条件）：
/// 筛选只扫**成员集合**（每库把成员灌进 `am_ids` 临时表 → `db::filter_ids_temp`），
/// 命中集按 `shelf_items.seq` 排序 + keyset 分页（游标第一维是上一页最后一条的 seq）。
///
/// 为什么不能直接走 `list_gids(sort=mtime_desc)`：那样顶栏写着「成员顺序」、
/// 结果却按修改时间排 —— 口径不一致（AM-0031 自查）。这一路径只在有筛选条件时走，
/// 无筛选默认仍由 `resolve_page` 负责（带缺失占位）。
fn member_filtered_seq(
    c: &Connection,
    app: &App,
    shelf_id: i64,
    filter: &ShelfFilter,
    after_seq: Option<i64>,
    limit: usize,
) -> Res<ShelfPage> {
    let members = all_member_rows(c, shelf_id)?;
    let mut q = filter.to_query("mtime_desc", None, limit);
    q.sort = None; // 只筛不排（排由 seq 决定）
    let gids: Vec<i64> = members.iter().map(|(_, g)| *g).collect();
    let mut matched: std::collections::HashSet<i64> = std::collections::HashSet::new();
    for (lib_id, locals) in crate::ids::group_by_lib(&gids) {
        let Some(lib) = app.libs.iter().find(|l| l.id == lib_id) else {
            continue;
        };
        if locals.is_empty() {
            continue;
        }
        crate::paging::fill_temp_ids(&lib.conn, &locals)?;
        for local in crate::db::filter_ids_temp(&lib.conn, &q)? {
            matched.insert(crate::ids::gid(lib_id, local));
        }
    }
    let total = members
        .iter()
        .filter(|(_, g)| matched.contains(g))
        .count() as i64;
    let floor = after_seq.unwrap_or(i64::MIN);
    let picked: Vec<(i64, i64)> = members
        .iter()
        .copied()
        .filter(|(seq, g)| *seq > floor && matched.contains(g))
        .take(limit)
        .collect();
    let page_gids: Vec<i64> = picked.iter().map(|(_, g)| *g).collect();
    let assets = app.assets_by_ids(&page_gids)?;
    let by_id: HashMap<i64, &Asset> = assets.iter().map(|a| (a.id, a)).collect();
    let mut items: Vec<ShelfItem> = Vec::with_capacity(picked.len());
    for (seq, g) in &picked {
        if let Some(a) = by_id.get(g) {
            let root = app
                .libs
                .iter()
                .find(|l| l.id == crate::ids::lib_of(*g))
                .map(|l| l.root.as_str())
                .unwrap_or("");
            let mut it = asset_to_item(a, root);
            /* 渲染顺序与前端去重键都用成员 seq（不是 gid） */
            it.seq = *seq;
            items.push(it);
        }
    }
    let next = if picked.len() == limit {
        picked.last().map(|(seq, g)| (*seq, *g))
    } else {
        None
    };
    Ok(ShelfPage {
        items,
        next_cursor: None,
        next_rule_cursor: None,
        total,
        live: Some(total),
        next_query_cursor: next,
    })
}

/// 分类内带筛选 / 排序的一页（`am_shelf_query`，AM-0031）。
///
/// 成员型（分组 / 快照 / 标签）：
/// - 条件为空且排序为 `seq` → 直接复用 `resolve_page`（seq 顺序 + 缺失占位原位）；
/// - 否则把全部成员 gid 交给 `App::list_gids`：与主列表**同一套**筛选 / 排序 /
///   跨库合并 keyset 分页（`list_merged`），只返回活素材（占位不参与筛选/排序），
///   `total` 是筛选后的命中总数。
///
/// 规则型（`kind='rule'`）：规则条件由 `push_rule_conditions` 生成，叠加在同一套
/// 筛选/排序上（`App::list_rule`）；`seq` 对规则无意义，按 `mtime_desc` 处理。
pub fn resolve_query(
    c: &Connection,
    app: &App,
    shelf_id: i64,
    filter: &ShelfFilter,
    cursor: Option<(i64, i64)>,
    limit: usize,
) -> Res<ShelfPage> {
    let row = ShelfStore::get(c, shelf_id)?.ok_or_else(|| format!("没有这个分类（#{shelf_id}）"))?;
    // 与 `list_merged` 的上限（1000）对齐：`rows.len() == limit` 才可能给出下一页游标
    let limit = paging::clamp_limit(limit).min(1000);
    if row.kind == ShelfKind::Rule {
        let rule = row
            .rule_json
            .as_deref()
            .and_then(crate::reg::parse_rule)
            .ok_or_else(|| format!("「{}」的规则读不出来", row.name))?;
        let sort = normalize_sort(filter.sort_key());
        let q = filter.to_query(sort, cursor, limit);
        let assets = app.list_rule(&rule, &q)?;
        let total = app.count_rule_q(&rule, &q)?;
        let next = next_query_cursor(&assets, sort, cursor, limit);
        return Ok(query_page_of(assets, &app.libs, next, total));
    }
    if filter.is_member_default() {
        return resolve_page(c, app, shelf_id, cursor.map(|(k, _)| k), limit);
    }
    if filter.wants_member_seq() {
        return member_filtered_seq(c, app, shelf_id, filter, cursor.map(|(k, _)| k), limit);
    }
    let gids = all_member_gids(c, shelf_id)?;
    let sort = normalize_sort(filter.sort_key());
    let q = filter.to_query(sort, cursor, limit);
    let assets = app.list_gids(&gids, &q)?;
    let total = app.count_gids(&gids, &q)?;
    let next = next_query_cursor(&assets, sort, cursor, limit);
    Ok(query_page_of(assets, &app.libs, next, total))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shelf::fixture::*;
    use crate::shelf::{ShelfOpts, ShelfStore};
    use std::time::Instant;

    /// 三类占位各 5 条 + 5 条活着：`state` 必须逐条符合预期（施工图 §4.2.1）。
    #[test]
    fn three_placeholder_kinds() {
        let dir = tmp_dir("resolve-state");
        let c = index_db(&dir);
        let lib1 = lib_db(&dir.join("lib-1.db"));
        // 库内 id 1..=10：1..=5 活着，6..=10 missing = 1（FileGone）
        seed_assets(&lib1, "D:\\素材\\2023", 1, 10, Some(6));
        let libs = vec![make_lib(1, "D:\\素材\\2023", &dir, lib1)];

        let s = ShelfStore::create(&c, ShelfKind::Tag, "客户稿", &ShelfOpts::default()).unwrap();
        let mut gids: Vec<i64> = Vec::new();
        // 5 条 Live（库 1 的 1..=5）
        for i in 1..=5 {
            gids.push(crate::ids::gid(1, i));
        }
        // 5 条 FileGone（库 1 的 6..=10，行在 but missing=1）
        for i in 6..=10 {
            gids.push(crate::ids::gid(1, i));
        }
        // 5 条 RowGone（库 1，但库内 id 1000..=1004 没有行）
        for i in 1000..=1004 {
            gids.push(crate::ids::gid(1, i));
        }
        // 5 条 LibGone（库 9 没打开 / 已移除）
        for i in 1..=5 {
            gids.push(crate::ids::gid(9, i));
        }
        ShelfStore::add_items(&c, s, &gids).unwrap();

        let page = resolve_page_in(&c, &libs, s, None, 100).unwrap();
        assert_eq!(page.items.len(), 20);
        assert_eq!(page.total, 20);
        // 顺序 = seq 顺序 = 加入顺序
        for (i, it) in page.items.iter().enumerate() {
            assert_eq!(it.seq, (i + 1) as i64);
            let want = match i {
                0..=4 => ItemState::Live,
                5..=9 => ItemState::FileGone,
                10..=14 => ItemState::RowGone,
                _ => ItemState::LibGone,
            };
            assert_eq!(it.state, want, "第 {i} 条状态不对：{:?}", it);
        }
        // 活着的能拿到现值
        assert_eq!(page.items[0].name, "p1.psd");
        assert_eq!(page.items[0].dir_path, "D:\\素材\\2023");
        assert_eq!(page.items[0].rel_dir, "");
        assert_eq!(page.items[0].w, Some(1920));
        // FileGone：行在 → 名字/大小/missing 都拿得到
        assert_eq!(page.items[5].state, ItemState::FileGone);
        assert_eq!(page.items[5].name, "p6.psd");
        // RowGone / LibGone：只能给"最后已知"（这里成员行里是空的，因为 add_items 没带）
        assert_eq!(page.items[10].state, ItemState::RowGone);
        assert_eq!(page.items[10].dir_path, "");
        assert_eq!(page.items[15].state, ItemState::LibGone);
        assert_eq!(page.items[15].gid, Some(crate::ids::gid(9, 1)), "占位也保留 gid");

        // 三类占位的文案 key 必须各不相同（前端按它选文案）
        let keys: std::collections::HashSet<&str> =
            page.items.iter().map(|i| i.state.as_str()).collect();
        assert_eq!(keys.len(), 4);
        assert_eq!(
            page.items.iter().filter(|i| i.state.is_placeholder()).count(),
            15
        );

        // 自动标签不该走这条路
        let r = ShelfStore::create(
            &c,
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
        assert!(resolve_page_in(&c, &libs, r, None, 10).is_err());

        drop(libs);
        drop(c);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 分页 + "最后已知"字段：`last_name / last_ext / last_size` 在占位卡上必须能显示
    /// （施工图修正 B4 —— 这正是 `snapshot_items` 反范式存过、换主键后不能丢的东西）。
    #[test]
    fn paging_and_last_known_fields() {
        let dir = tmp_dir("resolve-page");
        let c = index_db(&dir);
        let lib1 = lib_db(&dir.join("lib-1.db"));
        seed_assets(&lib1, "D:\\素材\\2024", 1, 5, None);
        let libs = vec![make_lib(1, "D:\\素材\\2024", &dir, lib1)];

        let s = ShelfStore::create(&c, ShelfKind::Group, "参考", &ShelfOpts::default()).unwrap();
        let mut gids: Vec<i64> = (1..=5).map(|i| crate::ids::gid(1, i)).collect();
        // 一条指向已移除的库
        gids.push(crate::ids::gid(7, 42));
        ShelfStore::add_items(&c, s, &gids).unwrap();
        // 手写"最后已知"（真实写入时机是打标签时的存在性过滤顺手带回；这里只验证读）
        c.execute(
            "UPDATE shelf_items SET last_name = '老合同.psd', last_ext = 'psd', last_size = 4096 \
              WHERE shelf_id = ?1 AND asset_gid = ?2",
            rusqlite::params![s, crate::ids::gid(7, 42)],
        )
        .unwrap();

        // 第一页 4 条 → 有下一页；游标是最后一条的 seq
        let p1 = resolve_page_in(&c, &libs, s, None, 4).unwrap();
        assert_eq!(p1.items.len(), 4);
        assert_eq!(p1.next_cursor, Some(4));
        // 第二页 2 条 → 没有下一页
        let p2 = resolve_page_in(&c, &libs, s, p1.next_cursor, 4).unwrap();
        assert_eq!(p2.items.len(), 2);
        assert_eq!(p2.next_cursor, None);
        let last = p2.items.last().unwrap();
        assert_eq!(last.state, ItemState::LibGone);
        assert_eq!(last.name, "老合同.psd", "LibGone 卡必须能显示最后已知名");
        assert_eq!(last.ext, "psd");
        assert_eq!(last.size, 4096);
        // 两页拼起来不重不漏
        let mut all: Vec<i64> = p1.items.iter().chain(p2.items.iter()).map(|i| i.seq).collect();
        all.sort();
        assert_eq!(all, vec![1, 2, 3, 4, 5, 6]);
        // total 是物化值（含占位）
        assert_eq!(p1.total, 6);
        /* AM081-510：这条夹具是"**有 6 条成员、但一次都没对账**"（`cnt_at == 0`），
           `live_cnt` 还停在建库时的 0 —— 那一态的正确答案是**未知**，`Some(0)` 会让
           头部把 6 项全说成缺失。空分类的精确 0 由 `shelf::tests::am510_a` 守着。 */
        assert_eq!(p1.live, None, "有成员但没对账 → 未知");

        drop(libs);
        drop(c);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 20 万成员 × 200 一页：**首页 < 100 ms**（施工图 §8 T02 判据 1，标 `measured`）。
    ///
    /// 数据生成方式：`index.db` 里造 20 万条 `shelf_items`（gid 指向库 1 的 1..=200000），
    /// 库 1 里只造 300 条 `assets` 行 —— **故意不成正比**：这条测试要证明的是
    /// "首页成本与 shelf 总成员数无关"（O(page) 而不是 O(n)），
    /// 所以缺行都判成 `RowGone` 反而是最好的反例：即使绝大多数成员都解析不到，
    /// 首页耗时也不许随 20 万这个数字涨。
    #[test]
    fn first_page_of_200k_members_under_100ms_measured() {
        let dir = tmp_dir("resolve-200k");
        let c = index_db(&dir);
        let lib1 = lib_db(&dir.join("lib-1.db"));
        seed_assets(&lib1, "D:\\素材\\大盘", 1, 300, None);
        let libs = vec![make_lib(1, "D:\\素材\\大盘", &dir, lib1)];

        let s = ShelfStore::create(&c, ShelfKind::Snap, "整库快照", &ShelfOpts::default()).unwrap();
        const N: i64 = 200_000;
        {
            let tx = c.unchecked_transaction().unwrap();
            {
                let mut ins = tx
                    .prepare_cached(
                        "INSERT OR IGNORE INTO shelf_items
                           (shelf_id, asset_gid, hash, seq, added_at, last_name, last_ext, last_size)
                         VALUES (?1, ?2, NULL, ?3, 0, '', '', 0)",
                    )
                    .unwrap();
                for i in 1..=N {
                    ins.execute(rusqlite::params![s, crate::ids::gid(1, i), i])
                        .unwrap();
                }
            }
            tx.execute(
                "UPDATE shelves SET item_cnt = ?1 WHERE id = ?2",
                rusqlite::params![N, s],
            )
            .unwrap();
            tx.commit().unwrap();
        }
        assert_eq!(ShelfStore::item_count(&c, s).unwrap(), N);

        // 预热一次（第一次调用要把语句 prepare 出来；不预热测的是 sqlite 的首次编译）
        let _ = resolve_page_in(&c, &libs, s, None, 200).unwrap();

        let t0 = Instant::now();
        let page = resolve_page_in(&c, &libs, s, None, 200).unwrap();
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        println!("measured: resolve_page 首屏 200 条 / 20 万成员 = {ms:.3} ms");
        assert_eq!(page.items.len(), 200);
        assert_eq!(page.total, N);
        assert_eq!(page.next_cursor, Some(200));
        // 首页 200 条全部落在库 1 的前 300 行里 → 全是 Live
        assert_eq!(page.items[0].state, ItemState::Live);
        assert_eq!(page.items[199].state, ItemState::Live);

        // 深页（第 1000 页）也必须一样快 —— 这才是 keyset 的意义
        let t1 = Instant::now();
        let deep = resolve_page_in(&c, &libs, s, Some(200_000 - 400), 200).unwrap();
        let deep_ms = t1.elapsed().as_secs_f64() * 1000.0;
        println!("measured: resolve_page 第 1000 页 = {deep_ms:.3} ms");
        assert_eq!(deep.items.len(), 200);

        assert!(
            ms < 100.0,
            "首屏必须 < 100 ms（实测 {ms:.3} ms）；若这台机器偏慢请记录实测值"
        );
        assert!(
            deep_ms < 100.0,
            "深页必须与首页同量级（实测 {deep_ms:.3} ms）"
        );

        drop(libs);
        drop(c);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 计数明细：三类占位分别多少（与分页口径逐条一致）+ 占位卡的 `mtime` 不再是 0。
    #[test]
    fn stats_counts_three_placeholders_and_placeholder_mtime() {
        let dir = tmp_dir("resolve-stats");
        let c = index_db(&dir);
        let lib1 = lib_db(&dir.join("lib-1.db"));
        seed_assets(&lib1, "D:\\素材\\2025", 1, 10, Some(6)); // 6..=10 missing = 1
        let libs = vec![make_lib(1, "D:\\素材\\2025", &dir, lib1)];
        let app = make_app(&dir, c, libs);

        let s = ShelfStore::create(&app.reg, ShelfKind::Tag, "统计", &ShelfOpts::default()).unwrap();
        let mut gids: Vec<i64> = (1..=5).map(|i| crate::ids::gid(1, i)).collect(); // Live
        gids.extend((6..=10).map(|i| crate::ids::gid(1, i))); // FileGone
        gids.extend((1000..=1002).map(|i| crate::ids::gid(1, i))); // RowGone
        gids.extend((1..=4).map(|i| crate::ids::gid(9, i))); // LibGone
        ShelfStore::add_items(&app.reg, s, &gids).unwrap();
        // 占位卡要能显示"最后已知"的 mtime（0.8 W4：`last_mtime` 有值了就不许恒返回 0）
        app.reg
            .execute(
                "UPDATE shelf_items SET last_mtime = 1700000000, last_name = '老.jpg' \
                  WHERE shelf_id = ?1 AND asset_gid = ?2",
                rusqlite::params![s, crate::ids::gid(9, 1)],
            )
            .unwrap();

        let st = stats(&app.reg, &app, s).unwrap();
        assert_eq!(st.item_cnt, 17, "5 活 + 5 文件缺 + 3 行缺 + 4 库缺");
        assert_eq!(st.file_gone, 5);
        assert_eq!(st.row_gone, 3);
        assert_eq!(st.lib_gone, 4);
        /* AM081-510：17 条成员、从没对账（`cnt_at == 0`）⇒ 缓存值是建库时的旧 0，
           必须当未知（`None`）。这里是 504 那条"对上了：0 张全在"的数据源头。 */
        assert_eq!(st.live_cnt, None, "有成员但没对账 → 未知");
        assert_eq!(st.last_recount_at, 0);

        // 与分页口径逐条一致：把同一批东西按页取回来数一遍
        let page = resolve_page_in(&app.reg, &app.libs, s, None, 100).unwrap();
        let count = |st: ItemState| page.items.iter().filter(|i| i.state == st).count() as i64;
        assert_eq!(count(ItemState::LibGone), st.lib_gone);
        assert_eq!(count(ItemState::RowGone), st.row_gone);
        assert_eq!(count(ItemState::FileGone), st.file_gone);
        assert_eq!(
            count(ItemState::Live),
            st.item_cnt - st.lib_gone - st.row_gone - st.file_gone
        );

        // 占位卡的 mtime：不再是 0
        let ph = page
            .items
            .iter()
            .find(|i| i.gid == Some(crate::ids::gid(9, 1)))
            .expect("LibGone 卡必须在");
        assert_eq!(ph.mtime, 1_700_000_000, "占位卡要用 last_mtime，不许恒 0");
        assert_eq!(ph.name, "老.jpg");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 规则型分页（AM081-532）：跨库合并、全局有序、游标可翻完；非规则 / 坏游标报错。
    #[test]
    fn resolve_rule_page_lists_hits_across_libs_and_paginates() {
        let dir = tmp_dir("resolve-rule");
        let c = index_db(&dir);
        let lib1 = lib_db(&dir.join("lib-1.db"));
        let lib2 = lib_db(&dir.join("lib-2.db"));
        seed_assets(&lib1, "D:\\素材", 1, 3, None);
        seed_assets(&lib2, "D:\\素材", 1, 2, None);
        let libs = vec![
            make_lib(1, "D:\\素材", &dir, lib1),
            make_lib(2, "D:\\素材", &dir, lib2),
        ];
        let r = ShelfStore::create(
            &c,
            ShelfKind::Rule,
            "psd 大图",
            &ShelfOpts {
                rule: Some(crate::reg::AutoRule {
                    ext: vec!["psd".into()],
                    px_min: 1000,
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .unwrap();
        // rule_cnt 还没算过（NULL）→ total 现算（2 库共 5 张命中）
        let p1 = resolve_rule_page(&c, &libs, r, None, 2).unwrap();
        assert_eq!(p1.total, 5);
        assert_eq!(p1.live, Some(5));
        assert!(p1.items.iter().all(|i| i.state == ItemState::Live));
        let g = |p: &ShelfPage| p.items.iter().map(|i| i.gid.unwrap()).collect::<Vec<_>>();
        // 同 mtime 时按库号 ASC、库内 id DESC：两库各一张同 id 的图，库 1 在前
        assert_eq!(g(&p1), vec![crate::ids::gid(1, 1), crate::ids::gid(2, 1)]);
        let p2 = resolve_rule_page(&c, &libs, r, p1.next_rule_cursor.as_deref(), 2).unwrap();
        assert_eq!(g(&p2), vec![crate::ids::gid(1, 2), crate::ids::gid(2, 2)]);
        let p3 = resolve_rule_page(&c, &libs, r, p2.next_rule_cursor.as_deref(), 2).unwrap();
        assert_eq!(g(&p3), vec![crate::ids::gid(1, 3)]);
        assert_eq!(p3.next_rule_cursor, None, "最后一页不满 → 没有下一页");

        // 非规则 / 坏游标都明确报错
        let t = ShelfStore::create(&c, ShelfKind::Tag, "普通", &ShelfOpts::default()).unwrap();
        assert!(resolve_rule_page(&c, &libs, t, None, 10).is_err());
        assert!(resolve_rule_page(&c, &libs, r, Some("bad-cursor"), 10).is_err());

        drop(libs);
        drop(c);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rel_dir_shortens_path() {        assert_eq!(rel_dir("D:\\素材", "D:\\素材\\2024\\客户"), "2024\\客户");
        assert_eq!(rel_dir("D:\\素材", "D:\\素材"), "");
        assert_eq!(rel_dir("D:\\素材\\", "D:\\素材\\2024"), "2024");
        assert_eq!(rel_dir("d:\\素材", "D:\\素材\\2024"), "2024", "大小写不敏感");
        assert_eq!(rel_dir("D:\\素材", "E:\\别的"), "E:\\别的", "跨盘原样返回");
        assert_eq!(rel_dir("", "D:\\素材"), "D:\\素材");
    }

    /* ============================================================================
       AM-0031 · 分类视图内的筛选 / 排序（resolve_query）
       ============================================================================ */

    fn app_with_files(tag: &str, files: &[(&str, usize)]) -> (std::path::PathBuf, crate::App) {
        let d = tmp_dir(tag);
        let lib = d.join("lib-a");
        std::fs::create_dir_all(&lib).unwrap();
        for (name, size) in files {
            std::fs::write(lib.join(name), vec![b'x'; *size]).unwrap();
        }
        let mut app = crate::App::open(&d).unwrap();
        app.scan(&lib.to_string_lossy(), |_| {}).unwrap();
        (d, app)
    }

    fn all_gids(app: &crate::App) -> Vec<i64> {
        let q = crate::model::AssetQuery {
            recursive: true,
            limit: Some(1000),
            ..Default::default()
        };
        app.list(&q).unwrap().into_iter().map(|a| a.id).collect()
    }

    fn names_of(page: &ShelfPage) -> Vec<String> {
        page.items.iter().map(|i| i.name.clone()).collect()
    }

    #[test]
    fn am0031_member_filter_sort_paging_and_default_seq() {
        let files = [
            ("img1.png", 100usize),
            ("img2.png", 300),
            ("vid1.mp4", 200),
            ("img3.jpg", 50),
        ];
        let (d, mut app) = app_with_files("sf-filter", &files);
        let gids = all_gids(&app);
        assert_eq!(gids.len(), 4);
        let sid =
            ShelfStore::create(app.shelf_db(), ShelfKind::Group, "G", &ShelfOpts::default())
                .unwrap();
        ShelfStore::add_items(app.shelf_db(), sid, &gids).unwrap();
        let all = app
            .list(&crate::model::AssetQuery {
                recursive: true,
                limit: Some(50),
                ..Default::default()
            })
            .unwrap();
        let by_name = |n: &str| all.iter().find(|a| a.name == n).unwrap().id;
        app.set_rating(&[by_name("img1.png")], 3).unwrap();
        app.set_rating(&[by_name("img3.jpg")], 5).unwrap();
        /* 评分写库后重读一份（`all` 是打分前的快照，rating 还是 0） */
        let rated = app
            .list(&crate::model::AssetQuery {
                recursive: true,
                limit: Some(50),
                ..Default::default()
            })
            .unwrap();

        let run = |filter: ShelfFilter, cursor: Option<(i64, i64)>, limit: usize| {
            resolve_query(app.shelf_db(), &app, sid, &filter, cursor, limit).unwrap()
        };

        /* ① 类型筛选 + 名称排序 */
        let p = run(
            ShelfFilter {
                kinds: Some(vec![crate::model::KIND_IMAGE]),
                sort: Some("name_asc".into()),
                ..Default::default()
            },
            None,
            50,
        );
        assert_eq!(names_of(&p), vec!["img1.png", "img2.png", "img3.jpg"]);
        assert_eq!(p.total, 3, "total 是筛选后命中总数");
        assert_eq!(p.live, Some(3), "筛选路径只列活素材");
        assert!(p.items.iter().all(|i| i.state == ItemState::Live));
        assert!(p.next_query_cursor.is_none());

        /* ② 搜索（短词 instr 口径）+ 非默认路径 */
        let p = run(
            ShelfFilter {
                text: Some("img2".into()),
                ..Default::default()
            },
            None,
            50,
        );
        assert_eq!(names_of(&p), vec!["img2.png"]);
        assert_eq!(p.total, 1);

        /* ③ 评分下限 + 评分排序 */
        let p = run(
            ShelfFilter {
                min_rating: Some(4),
                sort: Some("rating_desc".into()),
                ..Default::default()
            },
            None,
            50,
        );
        assert_eq!(names_of(&p), vec!["img3.jpg"]);

        /* ④ 大小降序 */
        let p = run(
            ShelfFilter {
                sort: Some("size_desc".into()),
                ..Default::default()
            },
            None,
            50,
        );
        assert_eq!(
            names_of(&p),
            vec!["img2.png", "vid1.mp4", "img1.png", "img3.jpg"]
        );

        /* ⑤ keyset 翻页（rating_desc，每页 2 条）：不重不漏、评分非增、有下一页游标 */
        let f = ShelfFilter {
            sort: Some("rating_desc".into()),
            ..Default::default()
        };
        let p1 = run(f.clone(), None, 2);
        assert_eq!(p1.items.len(), 2);
        let cur = p1.next_query_cursor.expect("第一页满 2 条必须给出下一页游标");
        let p2 = run(f.clone(), Some(cur), 2);
        assert_eq!(p2.items.len(), 2);
        /* 与主列表同一口径：整页取满（2 条）就先给游标；多翻一页拿空页才算到底 */
        let mut names: Vec<String> = names_of(&p1);
        names.extend(names_of(&p2));
        if let Some(c2) = p2.next_query_cursor {
            let p3 = run(f, Some(c2), 2);
            assert!(p3.items.is_empty(), "翻到底后多取一页必须是空页");
            assert!(p3.next_query_cursor.is_none());
        }
        let mut uniq = names.clone();
        uniq.sort();
        uniq.dedup();
        assert_eq!(uniq.len(), 4, "翻页不许重复 / 漏项：{names:?}");
        let ratings: Vec<i32> = p1
            .items
            .iter()
            .chain(p2.items.iter())
            .map(|it| {
                rated
                    .iter()
                    .find(|a| a.id == it.gid.unwrap())
                    .map(|a| a.rating)
                    .unwrap()
            })
            .collect();
        assert_eq!(ratings, vec![5, 3, 0, 0], "rating_desc：5 星 → 3 星 → 0 星");
        assert_eq!(p1.total, 4, "每页 total 都是筛选后总数");

        /* ⑥ 默认条件（无筛选 + seq）→ 仍走 resolve_page：seq 顺序 + 活素材 */
        let p = run(ShelfFilter::default(), None, 50);
        let expect: Vec<String> = gids
            .iter()
            .map(|g| all.iter().find(|a| a.id == *g).unwrap().name.clone())
            .collect();
        assert_eq!(names_of(&p), expect, "默认必须是成员 seq 顺序");
        assert_eq!(p.total, 4);
        assert!(p.next_query_cursor.is_none());

        /* ⑧ 成员顺序 + 筛选：结果仍按成员 seq 排（不能偷偷退回 mtime 顺序） */
        let p = run(
            ShelfFilter {
                kinds: Some(vec![crate::model::KIND_IMAGE]),
                ..Default::default()
            },
            None,
            50,
        );
        let expect_seq: Vec<String> = gids
            .iter()
            .filter_map(|g| {
                let a = all.iter().find(|a| a.id == *g).unwrap();
                if a.kind == crate::model::KIND_IMAGE {
                    Some(a.name.clone())
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(names_of(&p), expect_seq, "成员顺序 + 筛选必须保持 seq 顺序");
        assert_eq!(p.total, 3);
        /* 同条件分页（limit=2）：第一页取 seq 前两条，第二页续上，不重不漏 */
        let f_seq = ShelfFilter {
            kinds: Some(vec![crate::model::KIND_IMAGE]),
            ..Default::default()
        };
        let s1 = run(f_seq.clone(), None, 2);
        assert_eq!(names_of(&s1), expect_seq[..2].to_vec());
        let sc = s1.next_query_cursor.expect("seq 筛选第一页满 2 条要有下一页游标");
        let s2 = run(f_seq, Some(sc), 2);
        assert_eq!(names_of(&s2), expect_seq[2..].to_vec());
        assert!(s2.next_query_cursor.is_none(), "只剩 1 条 → 没有下一页");

        /* ⑦ 未知排序名落回 mtime_desc（不报错） */
        let p = run(
            ShelfFilter {
                sort: Some("no_such_sort".into()),
                ..Default::default()
            },
            None,
            50,
        );
        assert_eq!(p.items.len(), 4);

        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn am0031_member_over_200_uses_temp_table_pushdown() {
        /* 205 个成员 → `list_gids` 走 `am_ids` 临时表 push-down（paging 200 分界），
           名称升序翻页 5 次（50/页）必须 205 条、有序、无重复。 */
        let names: Vec<String> = (0..205).map(|i| format!("f{:03}.png", i)).collect();
        let files: Vec<(&str, usize)> = names.iter().map(|n| (n.as_str(), 8usize)).collect();
        let (d, app) = app_with_files("sf-large", &files);
        let gids = all_gids(&app);
        assert_eq!(gids.len(), 205);
        let sid =
            ShelfStore::create(app.shelf_db(), ShelfKind::Tag, "大标签", &ShelfOpts::default())
                .unwrap();
        ShelfStore::add_items(app.shelf_db(), sid, &gids).unwrap();
        let f = ShelfFilter {
            kinds: Some(vec![crate::model::KIND_IMAGE]),
            sort: Some("name_asc".into()),
            ..Default::default()
        };
        let mut got: Vec<String> = Vec::new();
        let mut cursor: Option<(i64, i64)> = None;
        let mut pages = 0;
        loop {
            let p = resolve_query(app.shelf_db(), &app, sid, &f, cursor, 50).unwrap();
            pages += 1;
            assert_eq!(p.total, 205);
            got.extend(names_of(&p));
            match p.next_query_cursor {
                Some(c) => cursor = Some(c),
                None => break,
            }
            assert!(pages < 10, "翻页停不下来");
        }
        assert_eq!(pages, 5, "205 / 50 → 5 页");
        assert_eq!(got.len(), 205, "大成员集 push-down 翻页不丢项");
        let expect: Vec<String> = names;
        assert_eq!(got, expect, "name_asc 全量有序");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn am0031_rule_shelf_filter_and_sort() {
        let files = [
            ("img1.png", 100usize),
            ("img2.png", 300),
            ("vid1.mp4", 200),
            ("img3.jpg", 50),
        ];
        let (d, app) = app_with_files("sf-rule", &files);
        let rule = crate::reg::AutoRule {
            ext: vec!["png".into()],
            ..Default::default()
        };
        let sid = ShelfStore::create(
            app.shelf_db(),
            ShelfKind::Rule,
            "PNG 规则",
            &ShelfOpts {
                rule: Some(rule),
                ..Default::default()
            },
        )
        .unwrap();
        /* 规则 ext=png 命中 img1 / img2；再叠加类型（图片）+ 搜索 img + 大小降序 */
        let p = resolve_query(
            app.shelf_db(),
            &app,
            sid,
            &ShelfFilter {
                kinds: Some(vec![crate::model::KIND_IMAGE]),
                text: Some("img".into()),
                sort: Some("size_desc".into()),
                ..Default::default()
            },
            None,
            50,
        )
        .unwrap();
        assert_eq!(names_of(&p), vec!["img2.png", "img1.png"]);
        assert_eq!(p.total, 2);
        assert_eq!(p.live, Some(2));

        /* 搜索过滤掉全部命中 → 空页 + total 0（不是把规则命中全倒出来） */
        let p = resolve_query(
            app.shelf_db(),
            &app,
            sid,
            &ShelfFilter {
                text: Some("vid1".into()),
                ..Default::default()
            },
            None,
            50,
        )
        .unwrap();
        assert!(p.items.is_empty());
        assert_eq!(p.total, 0);

        let _ = std::fs::remove_dir_all(&d);
    }
}
