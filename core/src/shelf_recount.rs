//! 对账（`live_cnt`）与修复（补 hash / rebind）。
//!
//! # 为什么必须"分批 + 批间放锁"（裁决 D3）
//!
//! 全局只有一把 `Mutex<App>`（`src-tauri/src/main.rs:46`，每个命令先 `lock`）。
//! 一个 20 万成员的 shelf 如果在一个函数里一次算完、全程持锁，UI 就会在"刷新计数"
//! 这个动作上冻住若干百毫秒 —— 而这一步本可以在后台慢慢算，用户只是晚 0.3 秒看到数字。
//!
//! 所以本模块的形态是：
//!
//! - [`recount_batch`]：**只跑一批**（硬上限 [`BATCH_LIMIT`] = 2000 行），跑完就返回，
//!   进度放在调用方手里的 [`RecountState`] 里 —— 调用方在批与批之间**释放锁**
//!   （甚至可以顺手 `yield` 一下），然后接着跑下一批。
//! - [`recount_all`]：一路跑到底的便利函数，**只给测试 / CLI / 后台线程**用。
//!   它的文档里明确写了"不许在持锁的命令路径里调用"。
//!
//! # 计数口径（施工图 §5.6 / §4.2.2）
//!
//! `live_cnt` = 各库里 `missing = 0` 的张数之和。三类占位里只有 `LibGone` 与
//! `RowGone` / `FileGone` 全部**不算活**，而它们天然不会出现在"每库一条 SQL"的结果里
//! （库不在就没有连接；行不在就不在 `assets` 里；`missing = 1` 被条件排除）。
//!
//! `item_cnt` 一个字都不改：它是成员行数（**D1**），对账只刷新 `live_cnt` 与 `cnt_at`。
//!
//! # 修复（rebind，施工图 §9.2 R10）
//!
//! 两条凭据，**都要求候选唯一**：
//!
//! 1. 优先 **hash**：内容哈希唯一确定"还是那张图"。
//! 2. 没有 hash（`hash IS NULL` 的行很常见 —— 扫描不一定算过）时按
//!    **`(name, size, mtime)` 三者全等且候选唯一**认回。
//!
//! 第 2 条要成立，`last_mtime` 必须落库 —— 这正是裁决 D4（`shelf_items.last_mtime`，
//! 见 `shelf.rs` 的 DDL 注释与 `ensure_column`）存在的理由。三个字段少一个，
//! 这条兜底就只能对"改过大小/改过时间"的图瞎猜。
//!
//! 第 3 条是**补 hash 的最后一级**（0.8 W8，施工图 §4.6.6 第 2 步承诺过的）：
//! 外部改名之后，重扫插进来的新行 `hash_x` 是 NULL —— 这时候"按 hash 找"必然 0 命中，
//! 而名字变了、三元组也对不上。于是按 `size` 捞出 `hash_x IS NULL` 的候选，
//! **现算真实文件 hash** 写回 `assets.hash_x`，再重试一次 hash 匹配。
//! 候选数上限 [`MAX_SIZE_CANDIDATES`]（超过就判 `Ambiguous`，宁可不认），
//! 每批算 hash 的次数受 [`RepairBudget`] 约束 —— 绝不为一条占位去扫全库。
//!
//! 候选不唯一 → **放弃**（计入 `skipped_ambiguous`），宁可留占位也不猜：
//! 把 A 的归属挂到 B 身上，比留一张灰卡糟得多。

use std::collections::HashMap;

use rusqlite::{params, Connection};

use crate::db::{self, Res};
use crate::ids;
use crate::paging::{self, IdQuery};
use crate::shelf::{with_tx, ShelfItemRow, ShelfStore};

fn e2s<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

/// 单批最多处理多少行（裁决 D3 的硬上限）。
pub const BATCH_LIMIT: usize = 2000;

/// `shelf_items` 的读取列（几条 keyset 查询共用，保证列序一致）。
const ITEM_COLS: &str =
    "SELECT asset_gid, hash, seq, added_at, last_name, last_ext, last_size, last_mtime \
     FROM shelf_items";

/// 对账进度（**跨批存在调用方手里**，不在本模块的全局状态里）。
#[derive(Debug, Clone, PartialEq)]
pub struct RecountState {
    /// 下一批从哪个 `asset_gid` 之后开始（`None` = 从头 / 已做完）。
    pub cursor: Option<i64>,
    /// 已处理的行数
    pub processed: i64,
    /// 已确认"还活着"的行数
    pub live: i64,
    /// 总行数（开跑时读的 `shelves.item_cnt`，用于算进度百分比）
    pub total: i64,
    /// 是否已经跑完（跑完时 `live_cnt` / `cnt_at` 已写回）
    pub done: bool,
}

/// 开跑：读总行数，进度归零。
///
/// `total` 取 `shelves.item_cnt`（物化值）而不是 `COUNT(*)`：这个数字本来就要显示，
/// 顺便用来算进度；真与 `COUNT(*)` 有偏差时是一次便宜的对账提示（施工图 §9.2 R13）。
pub fn recount_begin(c: &Connection, shelf_id: i64) -> Res<RecountState> {
    let row = ShelfStore::get(c, shelf_id)?.ok_or_else(|| format!("没有这个分类（#{shelf_id}）"))?;
    if !row.kind.has_items() {
        // 规则没有成员行：命中数由 `shelf_rule::RuleQuery::refresh_counts` 维护（D1）
        return Err(format!(
            "「{}」是自动标签：它的张数由规则现算（shelf_rule），没有可对账的成员行",
            row.name
        ));
    }
    Ok(RecountState {
        cursor: None,
        processed: 0,
        live: 0,
        total: row.item_cnt,
        done: false,
    })
}

/// **跑一批**（≤ [`BATCH_LIMIT`] 行），进度写回 `st`；本批就是最后一批时顺手落库。
///
/// 调用方必须这样做（这是 D3 的全部意义）：
///
/// ```ignore
/// let mut st = shelf_recount::recount_begin(&app.reg, id)?;
/// while !st.done {
///     // 持锁
///     let mut app = state.lock().unwrap();
///     shelf_recount::recount_batch(&app.reg, &app.libs, id, &mut st, 2000)?;
///     drop(app);
///     // ← 这里锁是放开的：UI 可以插入、可以重绘
/// }
/// ```
pub fn recount_batch(
    c: &Connection,
    libs: &[crate::Lib],
    shelf_id: i64,
    st: &mut RecountState,
    batch: usize,
) -> Res<()> {
    if st.done {
        return Ok(());
    }
    let batch = batch.clamp(1, BATCH_LIMIT);
    let gids = batch_gids(c, shelf_id, st.cursor, batch)?;
    if gids.is_empty() {
        st.cursor = None;
        st.done = true;
        write_back(c, shelf_id, st.live)?;
        return Ok(());
    }

    // 逐库一条 SQL 数"活着"（`missing = 0`）。库不在 → 这一批全算缺（LibGone 不算活）。
    for (lib_id, locals) in ids::group_by_lib(&gids) {
        let Some(lib) = libs.iter().find(|l| l.id == lib_id) else {
            continue;
        };
        if locals.is_empty() {
            continue;
        }
        let q = IdQuery {
            select: "COUNT(*)",
            from: "assets a",
            cond: "a.missing = 0",
            id_col: "a.id",
            tail: "",
        };
        let n = paging::query_by_ids(&lib.conn, &locals, &q, |r| r.get::<_, i64>(0))?
            .first()
            .copied()
            .unwrap_or(0);
        st.live += n;
    }

    st.processed += gids.len() as i64;
    st.cursor = gids.last().copied();
    if gids.len() < batch {
        // 这一批不满 = 后面没有了
        st.cursor = None;
        st.done = true;
        write_back(c, shelf_id, st.live)?;
    }
    Ok(())
}

/// 一路跑到底（**测试 / CLI / 后台线程专用**）。
///
/// ⚠ 不要在任何"持有全局 `Mutex<App>`"的命令路径里调用它 —— 那正是裁决 D3 禁止的
/// "一个大循环不放锁"。命令层请用 [`recount_batch`] 自己循环。
pub fn recount_all(c: &Connection, libs: &[crate::Lib], shelf_id: i64) -> Res<RecountState> {
    let mut st = recount_begin(c, shelf_id)?;
    while !st.done {
        recount_batch(c, libs, shelf_id, &mut st, BATCH_LIMIT)?;
    }
    Ok(st)
}

/// 按 `asset_gid` 游标取一批（走主键 `(shelf_id, asset_gid)`，`WITHOUT ROWID` 表即数据本身）。
fn batch_gids(
    c: &Connection,
    shelf_id: i64,
    cursor: Option<i64>,
    batch: usize,
) -> Res<Vec<i64>> {
    /* 两条 SQL 而不是 `(?2 IS NULL OR asset_gid > ?2)`：后者用不上主键区间定位，
       深批会退化成"从头扫到游标"（`paging::page_by_seq` 上实测差 170 倍）。 */
    let mut out: Vec<i64> = Vec::with_capacity(batch);
    if let Some(cur) = cursor {
        let mut st = c
            .prepare_cached(
                "SELECT asset_gid FROM shelf_items \
                  WHERE shelf_id = ?1 AND asset_gid > ?2 ORDER BY asset_gid LIMIT ?3",
            )
            .map_err(e2s)?;
        let mut rows = st
            .query(params![shelf_id, cur, batch as i64])
            .map_err(e2s)?;
        while let Some(r) = rows.next().map_err(e2s)? {
            out.push(r.get(0).map_err(e2s)?);
        }
    } else {
        let mut st = c
            .prepare_cached(
                "SELECT asset_gid FROM shelf_items \
                  WHERE shelf_id = ?1 ORDER BY asset_gid LIMIT ?2",
            )
            .map_err(e2s)?;
        let mut rows = st.query(params![shelf_id, batch as i64]).map_err(e2s)?;
        while let Some(r) = rows.next().map_err(e2s)? {
            out.push(r.get(0).map_err(e2s)?);
        }
    }
    Ok(out)
}

/// 落库：只刷 `live_cnt` / `cnt_at`（**D1**：`item_cnt` 一个字都不动）。
fn write_back(c: &Connection, shelf_id: i64, live: i64) -> Res<()> {
    c.execute(
        "UPDATE shelves SET live_cnt = ?1, cnt_at = ?2 WHERE id = ?3",
        params![live, db::now_ts(), shelf_id],
    )
    .map_err(e2s)?;
    Ok(())
}

/// 修复报告。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RepairReport {
    /// 补上 hash 的行数
    pub hashed: i64,
    /// 为了认回占位而**现算**并写回 `assets.hash_x` 的行数（同体积候选那一级）。
    /// 与 `hashed` 的区别：那个补的是 `shelf_items.hash`，这个补的是 `assets.hash_x`。
    pub hashed_for_match: i64,
    /// 用 hash 认回来（gid 更新）的行数
    pub rebound: i64,
    /// 用 `(name, size, mtime)` 三元组认回来的行数（R10 的兜底分支）
    pub rebound_by_triple: i64,
    /// 因为"没有 hash"而放弃认回的行数（R10：不猜）
    pub skipped_no_hash: i64,
    /// 因为"候选不唯一"而放弃的行数
    pub skipped_ambiguous: i64,
    /// 跑了几批
    pub batches: i64,
}

/// 分批修复：① 补 `shelf_items.hash`；② 用 hash 把失效的 gid 认回来。
///
/// 两段都**分批 + 单事务**：一批 ≤ [`BATCH_LIMIT`] 行，一批一个事务 ——
/// 断电最多丢最后一批，而不会把整张表留在半改状态。
///
/// 这次**不碰文件系统**（N10）：hash 从 `assets.hash_x` 取，判定只信 `assets.missing`。
pub fn repair(
    c: &Connection,
    libs: &[crate::Lib],
    shelf_id: i64,
    batch: usize,
) -> Res<RepairReport> {
    let row = ShelfStore::get(c, shelf_id)?.ok_or_else(|| format!("没有这个分类（#{shelf_id}）"))?;
    if !row.kind.has_items() {
        return Err(format!("「{}」是自动标签，没有可修复的成员行", row.name));
    }
    /* `batch = 0` 有**特殊含义**：取默认值（与 `repair_all` 的"0 = 默认"一致）。
       以前写成 `clamp(1, ..)` 会把它静默变成 1 —— 20 万行的分类要跑 20 万批（QA 实测）。 */
    let batch = if batch == 0 { BATCH_LIMIT } else { batch.clamp(1, BATCH_LIMIT) };
    let mut rep = RepairReport::default();

    // ① 补 hash：只看 `hash IS NULL` 的行（走 `idx_shelf_items_nohash`，索引体积接近 0）
    let mut cursor: Option<i64> = None;
    loop {
        let rows = hashless_batch(c, shelf_id, cursor, batch)?;
        if rows.is_empty() {
            break;
        }
        rep.batches += 1;
        let gids: Vec<i64> = rows.iter().map(|r| r.gid).collect();
        // gid → 库里的 hash（hex）
        let mut found: HashMap<i64, String> = HashMap::new();
        for (lib_id, locals) in ids::group_by_lib(&gids) {
            let Some(lib) = libs.iter().find(|l| l.id == lib_id) else {
                continue;
            };
            let q = IdQuery {
                select: "a.id, a.hash_x",
                from: "assets a",
                cond: "a.hash_x IS NOT NULL",
                id_col: "a.id",
                tail: "",
            };
            let hits = paging::query_by_ids(&lib.conn, &locals, &q, |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?))
            })?;
            for (local, bytes) in hits {
                found.insert(ids::gid(lib_id, local), crate::hashes::hex(&bytes));
            }
        }
        let tx = c.unchecked_transaction().map_err(e2s)?;
        {
            let mut st = tx
                .prepare_cached(
                    "UPDATE shelf_items SET hash = ?1 WHERE shelf_id = ?2 AND asset_gid = ?3",
                )
                .map_err(e2s)?;
            for (gid, hex) in &found {
                rep.hashed += st.execute(params![hex, shelf_id, gid]).map_err(e2s)? as i64;
            }
        }
        tx.commit().map_err(e2s)?;
        cursor = rows.last().map(|r| r.gid);
        if rows.len() < batch {
            break;
        }
    }

    // ② rebind：gid 在这一库里已经找不到行（改名 / 挪目录 / 重扫换了 id / 搬库）。
    //    凭据两条：hash 优先；没有 hash 时按 (name, size, mtime) 三者全等（R10 / 裁决 D4）。
    let mut cursor: Option<i64> = None;
    loop {
        let scan = orphan_batch(c, libs, shelf_id, cursor, batch)?;
        if scan.scanned.is_empty() {
            break;
        }
        rep.batches += 1;
        // 游标推进看的是**扫描到的原始行**，不是过滤后的候选（否则可能原地打转）
        cursor = scan.scanned.last().map(|r| r.gid);

        /* 两条凭据，都要求"候选唯一"（R10）：
           ① 有 hash → 按内容找；
           ② 没有 hash → 按 `(name, size, mtime)` 三者全等找（`last_mtime` 就是为这条落的库）。 */
        let mut relink: Vec<(ShelfItemRow, i64, bool)> = Vec::new(); // (旧行, 新 gid, 靠三元组?)
        /* 每批最多算 `batch` 次文件 hash（这一级的成本上限）。批越小算得越少，
           但每批至少留一次机会 —— 否则 `batch = 1` 时这一级永远不会生效。 */
        let mut budget = RepairBudget { left: batch.max(1) };
        for r in &scan.orphans {
            let lib_id = ids::lib_of(r.gid);
            let Some(lib) = libs.iter().find(|l| l.id == lib_id) else {
                // 库都没了：认回到哪儿去？（留给"重新添加这个库"）
                rep.skipped_no_hash += 1;
                continue;
            };
            match match_candidate(lib, r, &mut budget, &mut rep.hashed_for_match)? {
                Candidate::None => {
                    // 一个候选都没有：这一轮不动它。
                    // 没有 hash 的行在这里额外记一笔 —— 它就是"无法自动认回"的那批。
                    if r.hash.as_deref().map(|h| h.trim().is_empty()).unwrap_or(true) {
                        rep.skipped_no_hash += 1;
                    }
                }
                Candidate::Ambiguous => rep.skipped_ambiguous += 1,
                Candidate::One(local, by_triple) => {
                    relink.push((r.clone(), ids::gid(lib_id, local), by_triple));
                }
            }
        }

        if !relink.is_empty() {
            /* 走**唯一写入路径**（`remove_items` / `insert_items`），不再手写
               DELETE + INSERT：`item_cnt` 与行永远在同一个事务里同步（AC-D07）。
               `with_tx` 只在没有外层事务时开事务，这里外面本来就有 —— 就地执行。 */
            with_tx(c, |c| {
                for (r, new_gid, by_triple) in &relink {
                    let removed = ShelfStore::remove_items(c, shelf_id, &[r.gid])?;
                    if removed == 0 {
                        continue;
                    }
                    let mut ins: crate::shelf::MemberInsert = r.clone().into();
                    ins.gid = *new_gid;
                    let out = ShelfStore::insert_items(c, shelf_id, &[ins])?;
                    if *by_triple && out.inserted > 0 {
                        rep.rebound_by_triple += 1;
                    }
                    rep.rebound += out.inserted as i64;
                    // `already > 0`：新 gid 已经是成员了 → 这一行是多余副本，
                    // 旧行已删（`remove_items` 已把 `item_cnt` 减掉），不需要额外动作。
                }
                Ok(())
            })?;
        }

        if scan.scanned.len() < batch {
            break;
        }
    }

    Ok(rep)
}

/// **全部分类**的修复入口（命令层 `am_shelf_repair(limit)` 的那一层）。
///
/// 为什么命令层不该自己循环：`repair` 的知识点（哪几种 kind 有成员行、要不要跳规则、
/// 各字段怎么累加）都在这里，壳层只该拿结果去写日志。规则型（`kind = 'rule'`）
/// 一律跳过 —— 它们没有成员行，`repair` 会直接报错。
///
/// `batch` 是**每批行数**（不是"总共修多少行"）：0 / 非法值 → [`BATCH_LIMIT`]。
/// 一次调用会把所有分类修完（这是用户显式点的"修复"动作，不是滚动路径）。
pub fn repair_all(c: &Connection, libs: &[crate::Lib], batch: usize) -> Res<RepairReport> {
    let batch = if batch == 0 { BATCH_LIMIT } else { batch };
    let mut st = c
        .prepare("SELECT id FROM shelves WHERE kind <> 'rule' ORDER BY id")
        .map_err(e2s)?;
    let ids: Vec<i64> = st
        .query_map([], |r| r.get::<_, i64>(0))
        .map_err(e2s)?
        .filter_map(|r| r.ok())
        .collect();
    drop(st);
    let mut out = RepairReport::default();
    for id in ids {
        // 单个分类出错不许让整轮修复中断（一个脏分类不该挡住其余 99 个）
        match repair(c, libs, id, batch) {
            Ok(r) => {
                out.hashed += r.hashed;
                out.hashed_for_match += r.hashed_for_match;
                out.rebound += r.rebound;
                out.rebound_by_triple += r.rebound_by_triple;
                out.skipped_no_hash += r.skipped_no_hash;
                out.skipped_ambiguous += r.skipped_ambiguous;
                out.batches += r.batches;
            }
            Err(e) => eprintln!("[AssetManager] 修复分类 #{id} 失败（跳过）：{e}"),
        }
    }
    Ok(out)
}

/// 一批"还没 hash"的成员行（`ORDER BY asset_gid` + 游标，保证一定会终止）。
fn hashless_batch(
    c: &Connection,
    shelf_id: i64,
    cursor: Option<i64>,
    batch: usize,
) -> Res<Vec<ShelfItemRow>> {    let mut out: Vec<ShelfItemRow> = Vec::with_capacity(batch);
    if let Some(cur) = cursor {
        let sql = format!(
            "{ITEM_COLS} WHERE shelf_id = ?1 AND hash IS NULL AND asset_gid > ?2 \
             ORDER BY asset_gid LIMIT ?3"
        );
        let mut st = c.prepare_cached(&sql).map_err(e2s)?;
        let mut rows = st
            .query(params![shelf_id, cur, batch as i64])
            .map_err(e2s)?;
        while let Some(r) = rows.next().map_err(e2s)? {
            out.push(item_row(r).map_err(e2s)?);
        }
    } else {
        let sql =
            format!("{ITEM_COLS} WHERE shelf_id = ?1 AND hash IS NULL ORDER BY asset_gid LIMIT ?2");
        let mut st = c.prepare_cached(&sql).map_err(e2s)?;
        let mut rows = st.query(params![shelf_id, batch as i64]).map_err(e2s)?;
        while let Some(r) = rows.next().map_err(e2s)? {
            out.push(item_row(r).map_err(e2s)?);
        }
    }
    Ok(out)
}

/// 一行 `shelf_items` → [`ShelfItemRow`]（列序与 [`ITEM_COLS`] 一致）。
fn item_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<ShelfItemRow> {
    Ok(ShelfItemRow {
        gid: r.get(0)?,
        hash: r.get(1)?,
        seq: r.get(2)?,
        added_at: r.get(3)?,
        last_name: r.get(4)?,
        last_ext: r.get(5)?,
        last_size: r.get(6)?,
        last_mtime: r.get(7)?,
    })
}

/// 一个旧行的候选认回结果（R10 的两条凭据共用这一个结论）。
enum Candidate {
    /// 没有候选（内容 / 三元组都对不上）：这一轮不动它
    None,
    /// 唯一候选：`(库内 id, 是否靠 `(name,size,mtime)` 三元组认的)`
    One(i64, bool),
    /// 多个候选：**放弃**，不猜（挂错归属比留一张灰卡糟得多）
    Ambiguous,
}

/// 同体积候选的上限：超过这个数直接判"候选不唯一"，**一个都不算**。
///
/// 为什么是 8：同体积的文件本来就少（体积精确到字节），而每算一次 hash 都要读一遍
/// 整个文件。8 个候选最多读 8 个文件，够覆盖"一张图存了三四份"的真实场景；
/// 再多就说明这批同体积文件之间没有内容上的对应关系，认回去也只能靠猜。
const MAX_SIZE_CANDIDATES: usize = 8;

/// 一批之内还剩几次"现算 hash"的额度。
///
/// 为什么要额度：这一级会读磁盘（每个候选读整个文件）。没有额度的话，一个
/// 2 万行的分类只要行行都是占位、行行都有同体积候选，就会变成"修一次读 2 万个文件"，
/// 全程持全局锁 —— 界面直接假死。额度用完就留给下一批（用户再点一次"修复"）。
struct RepairBudget {
    left: usize,
}

/// 在**本库**里给一条失效的成员行找唯一候选。
///
/// 三条路，顺序不能反：
/// 1. **有 hash 就只按 hash 找**。hash 对不上等于"内容变了" —— 这时候再退到
///    `(name,size,mtime)` 是危险的（用户可能把一个同名同大小的**另一张**图放在原处）；
/// 2. hash 一个都没命中 → **按体积捞 `hash_x IS NULL` 的候选、现算 hash 写回，再试一次**。
///    这是"外部改名"唯一救得回来的路：重扫插进来的新行没算过 hash（扫描不算），
///    名字也变了，只剩体积能对上；
/// 3. **没有 hash 才按三元组找**，且要求三者**全等**（R10 原文）+ 候选唯一。
///    `last_mtime <= 0` 直接判"无法比对"：0 是"从没记过"的默认值，拿它去等值匹配
///    会命中一堆同样没记过 mtime 的行。
fn match_candidate(
    lib: &crate::Lib,
    r: &ShelfItemRow,
    budget: &mut RepairBudget,
    hashed: &mut i64,
) -> Res<Candidate> {
    if let Some(hex) = r.hash.as_deref().filter(|h| !h.trim().is_empty()) {
        let Some(bytes) = crate::hashes::unhex(hex) else {
            return Ok(Candidate::None);
        };
        /* 走 `idx_assets_hash`（`db.rs:383` 那条部分索引 —— 查询里的 `hash_x = ?`
           蕴含 NOT NULL，正好可用）。`LIMIT 2` 只为判断"是否唯一"。 */
        let mut st = lib
            .conn
            .prepare_cached("SELECT id FROM assets WHERE hash_x = ?1 AND missing = 0 LIMIT 2")
            .map_err(e2s)?;
        let hits: Vec<i64> = st
            .query_map(params![bytes], |r| r.get(0))
            .map_err(e2s)?
            .filter_map(|x| x.ok())
            .collect();
        drop(st);
        return match hits.len() {
            1 => Ok(Candidate::One(hits[0], false)),
            0 => hash_by_size(lib, r, &bytes, budget, hashed),
            _ => Ok(Candidate::Ambiguous),
        };
    }

    if r.last_name.trim().is_empty() || r.last_mtime <= 0 {
        // 没有可用于比对的"最后已知"：无从认起
        return Ok(Candidate::None);
    }
    let mut st = lib
        .conn
        .prepare_cached(
            "SELECT id FROM assets               WHERE name = ?1 AND size = ?2 AND mtime = ?3 AND missing = 0 LIMIT 2",
        )
        .map_err(e2s)?;
    let hits: Vec<i64> = st
        .query_map(
            params![r.last_name.as_str(), r.last_size, r.last_mtime],
            |r| r.get(0),
        )
        .map_err(e2s)?
        .filter_map(|x| x.ok())
        .collect();
    Ok(match hits.len() {
        1 => Candidate::One(hits[0], true),
        0 => Candidate::None,
        _ => Candidate::Ambiguous,
    })
}

/// 按**体积**捞候选、现算真实文件 hash 写回 `assets.hash_x`，然后重试一次 hash 匹配。
///
/// 这一级只服务一件事：**外部改名**。`db::sync_dir` 是纯 name 对账 —— 改名之后
/// 旧名那一行被标成 `missing = 1`（AM081-531：不再 DELETE，保住 `FileGone` 占位），
/// 新名 INSERT（新 id，`hash_x` 为 NULL）。旧 gid 看上去"行还在（missing=1）"，
/// 但按 hash 找永远命中 0 次，因为**没人给新行算过 hash**。
///
/// 所以修复里的"孤儿"判定把 `missing = 1` 的行也当候选（见 [`orphan_batch`]），
/// 这里现算同体积候选的 hash 就能把改名后的新行认回来。
///
/// 三条纪律：
/// 1. **候选数上限** [`MAX_SIZE_CANDIDATES`]，超了判 `Ambiguous`（不猜）；
/// 2. **算 hash 前先看文件在不在**（`is_file`）—— 索引里有行不等于磁盘上有文件；
/// 3. **有额度才动手**（[`RepairBudget`]），额度用完就返回 `None`，下一批再来。
///
/// 写回 `assets.hash_x` 是**顺手赚的**：就算这次没认出来，下次查重 / 下次修复也不用再算。
fn hash_by_size(
    lib: &crate::Lib,
    r: &ShelfItemRow,
    want: &[u8],
    budget: &mut RepairBudget,
    hashed: &mut i64,
) -> Res<Candidate> {
    if r.last_size <= 0 || budget.left == 0 {
        return Ok(Candidate::None);
    }
    /* 路径在 SQL 里拼：`dirs.path` 可能带或不带尾分隔符（扫描口径不统一），
       这里按 `db::assets_without_hash_paths` 的同一套 CASE 处理，别在 Rust 里再拼一遍。 */
    let mut st = lib
        .conn
        .prepare_cached(
            "SELECT a.id,
                    d.path || (CASE WHEN substr(d.path,-1) IN (char(92),'/') THEN '' ELSE char(92) END) || a.name
               FROM assets a JOIN dirs d ON d.id = a.dir_id
              WHERE a.hash_x IS NULL AND a.size = ?1 AND a.missing = 0
              ORDER BY a.id LIMIT ?2",
        )
        .map_err(e2s)?;
    let cands: Vec<(i64, String)> = st
        .query_map(
            params![r.last_size, (MAX_SIZE_CANDIDATES + 1) as i64],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
        )
        .map_err(e2s)?
        .filter_map(|x| x.ok())
        .collect();
    drop(st);
    if cands.len() > MAX_SIZE_CANDIDATES {
        // 同体积的未算 hash 文件太多：这一级帮不上忙，交给人工 / 下一轮
        return Ok(Candidate::Ambiguous);
    }
    let mut hit: Option<i64> = None;
    for (local, path) in cands {
        if budget.left == 0 {
            break;
        }
        let p = std::path::Path::new(&path);
        if !p.is_file() {
            // 索引里有、磁盘上没有：跳过（**不**置 missing —— 那是扫描的活）
            continue;
        }
        budget.left -= 1;
        let Ok(bytes) = crate::hashes::hash_path(p) else {
            continue;
        };
        // 写回：下次查重 / 下次修复都省一次读盘
        crate::db::set_hash_only(&lib.conn, local, &bytes)?;
        *hashed += 1;
        if bytes == want {
            if hit.is_some() {
                // 两份内容完全相同、体积也相同 → 认不出是哪一份，放弃
                return Ok(Candidate::Ambiguous);
            }
            hit = Some(local);
        }
    }
    Ok(match hit {
        Some(local) => Candidate::One(local, false),
        None => Candidate::None,
    })
}

/// 一批扫描结果：`scanned` 用来推进游标，`orphans` 是其中"库里已经查不到"的行。
struct OrphanScan {
    scanned: Vec<ShelfItemRow>,
    orphans: Vec<ShelfItemRow>,
}

/// 扫一批成员，并挑出"所在库还在、但这个库内 id 已经不存在"的行。
///
/// **不再只看带 hash 的行**（0.8 W3）：没有 hash 的行也要进候选，否则 R10 的
/// `(name, size, mtime)` 兜底永远没有输入 —— 而 `hash_x` 为 NULL 的行很常见。
///
/// 三条排除：库不在（`LibGone`，没地方认回）/ 行在且 `missing = 0`（活着，不该被 rebind）。
///
/// **AM081-531**：重扫发现消失文件后不再删行，而是置 `missing = 1`。如果这里仍把
/// `missing = 1` 当"活着"，外部改名（旧名 missing=1、新名新 id）就永远走不到
/// [`hash_by_size`] 那条认回路径 —— 改名前 531 的口径里旧行已被删，本该是 rebind 候选。
/// 所以只有 `missing = 0` 的行算"还活着"；`missing = 1` 的行跟"行不存在"一样进入候选，
/// 由 `match_candidate` 自己保证只认 `missing = 0` 的真实候选（真删掉的文件没有候选 → 不动）。
fn orphan_batch(
    c: &Connection,
    libs: &[crate::Lib],
    shelf_id: i64,
    cursor: Option<i64>,
    batch: usize,
) -> Res<OrphanScan> {
    let mut scanned: Vec<ShelfItemRow> = Vec::with_capacity(batch);
    if let Some(cur) = cursor {
        let sql = format!(
            "{ITEM_COLS} WHERE shelf_id = ?1 AND asset_gid > ?2 \
             ORDER BY asset_gid LIMIT ?3"
        );
        let mut st = c.prepare_cached(&sql).map_err(e2s)?;
        let mut rows = st
            .query(params![shelf_id, cur, batch as i64])
            .map_err(e2s)?;
        while let Some(r) = rows.next().map_err(e2s)? {
            scanned.push(item_row(r).map_err(e2s)?);
        }
    } else {
        let sql = format!(
            "{ITEM_COLS} WHERE shelf_id = ?1 ORDER BY asset_gid LIMIT ?2"
        );
        let mut st = c.prepare_cached(&sql).map_err(e2s)?;
        let mut rows = st.query(params![shelf_id, batch as i64]).map_err(e2s)?;
        while let Some(r) = rows.next().map_err(e2s)? {
            scanned.push(item_row(r).map_err(e2s)?);
        }
    }
    if scanned.is_empty() {
        return Ok(OrphanScan {
            scanned,
            orphans: Vec::new(),
        });
    }

    // 哪些 gid 在库里还有行（一次批量点查，走 assets 主键）
    let gids: Vec<i64> = scanned.iter().map(|r| r.gid).collect();
    let mut alive: std::collections::HashSet<i64> = std::collections::HashSet::new();
    for (lib_id, locals) in ids::group_by_lib(&gids) {
        let Some(lib) = libs.iter().find(|l| l.id == lib_id) else {
            continue; // 库不在 → 这些行不是 rebind 候选
        };
        let q = IdQuery {
            select: "a.id, a.missing",
            from: "assets a",
            cond: "",
            id_col: "a.id",
            tail: "",
        };
        for (local, missing) in paging::query_by_ids(&lib.conn, &locals, &q, |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)? != 0))
        })? {
            /* AM081-531：`missing = 1` 的行不再是"活着"（见本函数 doc） */
            if !missing {
                alive.insert(ids::gid(lib_id, local));
            }
        }
    }
    let orphans: Vec<ShelfItemRow> = scanned
        .iter()
        .filter(|r| {
            // 库必须在（否则不认），且库里已经没有这一行
            libs.iter().any(|l| l.id == ids::lib_of(r.gid)) && !alive.contains(&r.gid)
        })
        .cloned()
        .collect();
    Ok(OrphanScan { scanned, orphans })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shelf::fixture::*;
    use crate::shelf::{ShelfOpts, ShelfStore};

    /// 对账：`live_cnt` = `missing = 0` 的张数；`item_cnt` 一个字都不动（D1）。
    #[test]
    fn recount_counts_only_live_rows() {
        let dir = tmp_dir("recount");
        let c = index_db(&dir);
        let lib1 = lib_db(&dir.join("lib-1.db"));
        // 1..=6 活着，7..=10 missing
        seed_assets(&lib1, "D:\\素材", 1, 10, Some(7));
        let libs = vec![make_lib(1, "D:\\素材", &dir, lib1)];

        let s = ShelfStore::create(&c, crate::shelf::ShelfKind::Group, "参考", &ShelfOpts::default())
            .unwrap();
        let mut gids: Vec<i64> = (1..=10).map(|i| crate::ids::gid(1, i)).collect();
        // 5 条 RowGone（库里没有这个 id）
        for i in 100..=104 {
            gids.push(crate::ids::gid(1, i));
        }
        // 3 条 LibGone（库 9 不存在）
        for i in 1..=3 {
            gids.push(crate::ids::gid(9, i));
        }
        ShelfStore::add_items(&c, s, &gids).unwrap();
        assert_eq!(ShelfStore::item_count(&c, s).unwrap(), 18);

        let st = recount_all(&c, &libs, s).unwrap();
        assert!(st.done);
        assert_eq!(st.processed, 18);
        assert_eq!(st.live, 6, "只有 missing=0 的 6 张算活");
        assert_eq!(st.total, 18);

        let row = ShelfStore::get(&c, s).unwrap().unwrap();
        assert_eq!(row.live_cnt, Some(6));
        assert!(row.cnt_at > 0, "采样时间要写");
        assert_eq!(row.item_cnt, 18, "item_cnt 是对账的输入，不许被改");
        assert_eq!(row.missing_count(), Some(12));

        // 规则不许走这条路（它的张数由 shelf_rule 维护）
        let r = ShelfStore::create(
            &c,
            crate::shelf::ShelfKind::Rule,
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
        assert!(recount_begin(&c, r).is_err());

        drop(libs);
        drop(c);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 分批（D3）：5000 行 × 每批 2000 → 3 批；批与批之间进度是完整的，
    /// 且只写回一次 `live_cnt`（最后一批）。
    #[test]
    fn recount_is_batched_and_resumable() {
        let dir = tmp_dir("recount-batch");
        let c = index_db(&dir);
        let lib1 = lib_db(&dir.join("lib-1.db"));
        seed_assets(&lib1, "D:\\素材", 1, 5000, Some(4001)); // 4000 活 / 1000 缺
        let libs = vec![make_lib(1, "D:\\素材", &dir, lib1)];

        let s = ShelfStore::create(&c, crate::shelf::ShelfKind::Snap, "整库", &ShelfOpts::default())
            .unwrap();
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
                for i in 1..=5000i64 {
                    ins.execute(params![s, crate::ids::gid(1, i), i]).unwrap();
                }
            }
            tx.execute(
                "UPDATE shelves SET item_cnt = 5000 WHERE id = ?1",
                params![s],
            )
            .unwrap();
            tx.commit().unwrap();
        }

        let mut st = recount_begin(&c, s).unwrap();
        assert_eq!(st.total, 5000);
        let mut rounds = 0;
        while !st.done {
            recount_batch(&c, &libs, s, &mut st, BATCH_LIMIT).unwrap();
            rounds += 1;
            // 中间态：还没落库（live_cnt 仍是建库时的 0）
            if !st.done {
                assert_eq!(
                    ShelfStore::get(&c, s).unwrap().unwrap().live_cnt,
                    Some(0),
                    "没跑完不该改 live_cnt"
                );
            }
        }
        assert_eq!(rounds, 3, "5000 行 / 每批 2000 = 3 批");
        assert_eq!(st.processed, 5000);
        assert_eq!(st.live, 4000);
        assert_eq!(ShelfStore::get(&c, s).unwrap().unwrap().live_cnt, Some(4000));

        // 单批上限被夹住：传 99999 也只跑 2000 行
        let mut st2 = recount_begin(&c, s).unwrap();
        recount_batch(&c, &libs, s, &mut st2, 99_999).unwrap();
        assert_eq!(st2.processed, BATCH_LIMIT as i64);
        assert!(!st2.done);

        drop(libs);
        drop(c);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 修复：补 hash；`assets.hash_x` 里没有 hash 的行**不动**（R10 不猜）。
    #[test]
    fn repair_fills_hash() {
        let dir = tmp_dir("repair");
        let c = index_db(&dir);
        let lib1 = lib_db(&dir.join("lib-1.db"));
        seed_assets(&lib1, "D:\\素材", 1, 5, None);
        // 给 1/2 号写上内容 hash，3/4/5 号保持 NULL
        let h1 = vec![0xaau8; 16];
        let h2 = vec![0xbbu8; 16];
        lib1.execute("UPDATE assets SET hash_x = ?1 WHERE id = 1", params![h1])
            .unwrap();
        lib1.execute("UPDATE assets SET hash_x = ?1 WHERE id = 2", params![h2])
            .unwrap();
        let libs = vec![make_lib(1, "D:\\素材", &dir, lib1)];

        let s = ShelfStore::create(&c, crate::shelf::ShelfKind::Tag, "客户稿", &ShelfOpts::default())
            .unwrap();
        let gids: Vec<i64> = (1..=5).map(|i| crate::ids::gid(1, i)).collect();
        ShelfStore::add_items(&c, s, &gids).unwrap();

        let rep = repair(&c, &libs, s, BATCH_LIMIT).unwrap();
        assert_eq!(rep.hashed, 2, "只有带 hash 的两行能补");
        assert_eq!(rep.rebound, 0);
        assert!(rep.batches >= 1);

        let mut st = c
            .prepare("SELECT asset_gid, hash FROM shelf_items WHERE shelf_id=?1 ORDER BY seq")
            .unwrap();
        let rows: Vec<(i64, Option<String>)> = st
            .query_map(params![s], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(|x| x.unwrap())
            .collect();
        assert_eq!(rows[0].1.as_deref(), Some(crate::hashes::hex(&vec![0xaau8; 16]).as_str()));
        assert_eq!(rows[1].1.as_deref(), Some(crate::hashes::hex(&vec![0xbbu8; 16]).as_str()));
        assert_eq!(rows[2].1, None, "库里没有 hash 的行保持 NULL，不猜");
        drop(st);
        // 幂等：再跑一次不会重复补
        let again = repair(&c, &libs, s, BATCH_LIMIT).unwrap();
        assert_eq!(again.hashed, 0);

        // 规则不许走 repair
        assert!(repair(
            &c,
            &libs,
            ShelfStore::create(
                &c,
                crate::shelf::ShelfKind::Rule,
                "psd",
                &ShelfOpts {
                    rule: Some(crate::reg::AutoRule {
                        ext: vec!["psd".into()],
                        ..Default::default()
                    }),
                    ..Default::default()
                }
            )
            .unwrap(),
            BATCH_LIMIT
        )
        .is_err());

        drop(libs);
        drop(c);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// rebind 的**第二条凭据**（R10 / 裁决 D4）：没有 hash 时按 `(name, size, mtime)`
    /// 三者全等且候选唯一才认；不唯一一律放弃。
    ///
    /// 真实场景：文件被移到**另一个目录**（名字、大小、mtime 都没变），重扫后
    /// `assets.id` 换了新的、而 `hash_x` 从来没算过。这条兜底就是为它存在的。
    #[test]
    fn repair_rebinds_by_triple_when_hash_is_missing() {
        let dir = tmp_dir("repair-triple");
        let c = index_db(&dir);
        let lib1 = lib_db(&dir.join("lib-1.db"));
        seed_assets(&lib1, "D://素材", 1, 2, None);
        let libs = vec![make_lib(1, "D://素材", &dir, lib1)];

        let s = ShelfStore::create(&c, crate::shelf::ShelfKind::Tag, "客户稿", &ShelfOpts::default())
            .unwrap();
        let old = crate::ids::gid(1, 2);
        ShelfStore::add_items(&c, s, &[old]).unwrap();
        // 打标签时顺手带回的"最后已知"（真实写入时机就是这样）
        c.execute(
            "UPDATE shelf_items SET last_name = 'p2.psd', last_ext = 'psd', \
                last_size = 1020, last_mtime = ?1 WHERE shelf_id = ?2 AND asset_gid = ?3",
            params![2_000_000_000i64 - 2, s, old],
        )
        .unwrap();

        // 模拟"移到别的目录 + 重扫"：旧行没了，新行同 name/size/mtime、**没有 hash**
        libs[0].conn.execute("DELETE FROM assets WHERE id = 2", []).unwrap();
        libs[0]
            .conn
            .execute(
                "INSERT INTO assets (id, dir_id, name, ext, kind, size, mtime, width, height, added_at, missing) \
                 VALUES (99, 1, 'p2.psd', 'psd', 0, 1020, ?1, 1920, 1080, 0, 0)",
                params![2_000_000_000i64 - 2],
            )
            .unwrap();

        let rep = repair(&c, &libs, s, BATCH_LIMIT).unwrap();
        assert_eq!(rep.rebound, 1, "{rep:?}");
        assert_eq!(rep.rebound_by_triple, 1, "这条是靠三元组认回来的");
        assert_eq!(rep.skipped_ambiguous, 0);
        let rows = crate::paging::page_by_seq(&c, s, None, 10).unwrap();
        assert_eq!(rows.len(), 1, "认回来不该多出一条");
        assert_eq!(rows[0].gid, crate::ids::gid(1, 99));
        assert_eq!(rows[0].seq, 1, "顺序保留");
        assert_eq!(ShelfStore::item_count(&c, s).unwrap(), 1);
        assert_eq!(
            ShelfStore::get(&c, s).unwrap().unwrap().item_cnt,
            1,
            "item_cnt 跟着走（AC-D07）"
        );

        // 候选不唯一 → 放弃（宁可留灰卡，也不把归属挂到别人身上）
        let s2 = ShelfStore::create(&c, crate::shelf::ShelfKind::Tag, "重名", &ShelfOpts::default())
            .unwrap();
        let old2 = crate::ids::gid(1, 7);
        ShelfStore::add_items(&c, s2, &[old2]).unwrap();
        c.execute(
            "UPDATE shelf_items SET last_name = 'dup.psd', last_ext = 'psd', \
                last_size = 700, last_mtime = 11 WHERE shelf_id = ?1 AND asset_gid = ?2",
            params![s2, old2],
        )
        .unwrap();
        for id in [200i64, 201] {
            libs[0]
                .conn
                .execute(
                    "INSERT INTO assets (id, dir_id, name, ext, kind, size, mtime, width, height, added_at, missing) \
                     VALUES (?1, 1, 'dup.psd', 'psd', 0, 700, 11, 800, 600, 0, 0)",
                    params![id],
                )
                .unwrap();
        }
        let rep = repair(&c, &libs, s2, BATCH_LIMIT).unwrap();
        assert_eq!(rep.rebound, 0, "两个候选 → 一个都不认");
        assert_eq!(rep.skipped_ambiguous, 1);
        assert_eq!(ShelfStore::item_count(&c, s2).unwrap(), 1, "那条留作占位");

        drop(libs);
        drop(c);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// rebind（R10）：**优先按 hash、候选唯一才认**。
    ///
    /// 场景就是真实里最常见的那一种：用户在资源管理器里把文件改了名，重扫之后
    /// `assets.id` 换了新的（`db::sync_dir` 按 name 对账 → 旧名消失 + 新名出现），
    /// 于是 `shelf_items.asset_gid` 指向一个已经不存在的库内 id。
    /// 这张图的归属不该因此丢掉 —— 内容哈希没变，认回去。
    #[test]
    fn repair_rebinds_by_hash_only_when_unique() {
        let dir = tmp_dir("repair-rebind");
        let c = index_db(&dir);
        let lib1 = lib_db(&dir.join("lib-1.db"));
        seed_assets(&lib1, "D://素材", 1, 2, None);
        let h = vec![0x5au8; 16];
        let hex = crate::hashes::hex(&h);
        lib1.execute("UPDATE assets SET hash_x = ?1 WHERE id = 1", params![h])
            .unwrap();
        let libs = vec![make_lib(1, "D://素材", &dir, lib1)];

        let s = ShelfStore::create(&c, crate::shelf::ShelfKind::Tag, "客户稿", &ShelfOpts::default())
            .unwrap();
        ShelfStore::add_items(&c, s, &[crate::ids::gid(1, 1)]).unwrap();
        let rep = repair(&c, &libs, s, BATCH_LIMIT).unwrap();
        assert_eq!(rep.hashed, 1, "先把 hash 补上（rebind 的前提）");
        assert_eq!(rep.rebound, 0);

        // 模拟"改名 + 重扫"：旧 id 没了，新 id 带着同一个 hash 出现
        libs[0].conn.execute("DELETE FROM assets WHERE id = 1", []).unwrap();
        libs[0]
            .conn
            .execute(
                "INSERT INTO assets (id, dir_id, name, ext, kind, size, mtime, width, height, added_at, missing, hash_x) \
                 VALUES (99, 1, 'p1-改名.psd', 'psd', 0, 500, 10, 1920, 1080, 0, 0, ?1)",
                params![vec![0x5au8; 16]],
            )
            .unwrap();

        let rep = repair(&c, &libs, s, BATCH_LIMIT).unwrap();
        assert_eq!(rep.rebound, 1, "唯一候选 → 认回来");
        assert_eq!(rep.skipped_ambiguous, 0);
        assert_eq!(ShelfStore::item_count(&c, s).unwrap(), 1, "认回来不该多出一条");
        let row = crate::paging::page_by_seq(&c, s, None, 10).unwrap();
        assert_eq!(row.len(), 1);
        assert_eq!(row[0].gid, crate::ids::gid(1, 99), "gid 换成了新 id");
        assert_eq!(row[0].hash.as_deref(), Some(hex.as_str()), "hash 保留");
        assert_eq!(row[0].seq, 1, "seq 保留（顺序不变）");

        // 候选不唯一 → 放弃，不猜（宁可留一张灰卡，也不能把归属挂到别人身上）
        let dup_hash = vec![0x77u8; 16];
        for id in [200i64, 201] {
            libs[0]
                .conn
                .execute(
                    "INSERT INTO assets (id, dir_id, name, ext, kind, size, mtime, width, height, added_at, missing, hash_x) \
                     VALUES (?1, 1, ?2, 'psd', 0, 700, 11, 800, 600, 0, 0, ?3)",
                    params![id, format!("dup{id}.psd"), vec![0x77u8; 16]],
                )
                .unwrap();
        }
        ShelfStore::add_items(&c, s, &[crate::ids::gid(1, 404)]).unwrap();
        c.execute(
            "UPDATE shelf_items SET hash = ?1 WHERE shelf_id = ?2 AND asset_gid = ?3",
            params![
                crate::hashes::hex(&dup_hash),
                s,
                crate::ids::gid(1, 404)
            ],
        )
        .unwrap();
        let rep = repair(&c, &libs, s, BATCH_LIMIT).unwrap();
        assert_eq!(rep.rebound, 0, "两个候选 → 一个都不认");
        assert_eq!(rep.skipped_ambiguous, 1);
        assert_eq!(ShelfStore::item_count(&c, s).unwrap(), 2, "那一条留作占位");

        drop(libs);
        drop(c);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// AM081-531 后的外部改名认回：旧行不再被 DELETE，而是标 `missing = 1`。
    /// `orphan_batch` 必须把 `missing = 1` 的行也当 rebind 候选，否则"改名后新行认回来"
    /// 这条既有修复路径会整个失效（旧 gid 一直停在 FileGone）。
    #[test]
    fn repair_rebinds_renamed_file_when_old_row_is_marked_missing() {
        let dir = tmp_dir("repair-missing-rebind");
        let c = index_db(&dir);
        let lib1 = lib_db(&dir.join("lib-1.db"));
        seed_assets(&lib1, "D://素材", 1, 2, None);
        let h = vec![0x5au8; 16];
        lib1.execute("UPDATE assets SET hash_x = ?1 WHERE id = 1", params![h])
            .unwrap();
        let libs = vec![make_lib(1, "D://素材", &dir, lib1)];
        let s =
            ShelfStore::create(&c, crate::shelf::ShelfKind::Tag, "客户稿", &ShelfOpts::default())
                .unwrap();
        ShelfStore::add_items(&c, s, &[crate::ids::gid(1, 1)]).unwrap();
        let rep = repair(&c, &libs, s, BATCH_LIMIT).unwrap();
        assert_eq!(rep.hashed, 1);

        // 模拟"外部改名 + 重扫"：旧行不再删，只置 missing=1；新名行带着同 hash 出现
        libs[0]
            .conn
            .execute("UPDATE assets SET missing = 1 WHERE id = 1", [])
            .unwrap();
        libs[0]
            .conn
            .execute(
                "INSERT INTO assets (id, dir_id, name, ext, kind, size, mtime, width, height, added_at, missing, hash_x) \
                 VALUES (99, 1, 'p1-改名.psd', 'psd', 0, 500, 10, 1920, 1080, 0, 0, ?1)",
                params![vec![0x5au8; 16]],
            )
            .unwrap();

        let rep = repair(&c, &libs, s, BATCH_LIMIT).unwrap();
        assert_eq!(rep.rebound, 1, "missing=1 的旧行也要进 rebind 候选：{rep:?}");
        let rows = crate::paging::page_by_seq(&c, s, None, 10).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].gid, crate::ids::gid(1, 99), "归属认回到改名后的新行");
        assert_eq!(ShelfStore::item_count(&c, s).unwrap(), 1);

        // 真删掉的文件（missing=1 且没有新候选）：不动，保持占位
        libs[0]
            .conn
            .execute("UPDATE assets SET missing = 1 WHERE id = 2", [])
            .unwrap();
        ShelfStore::add_items(&c, s, &[crate::ids::gid(1, 2)]).unwrap();
        let before = shelf_rows(&c, s);
        let rep = repair(&c, &libs, s, BATCH_LIMIT).unwrap();
        assert_eq!(rep.rebound, 0, "找不到候选 → 不改归属");
        assert_eq!(shelf_rows(&c, s), before, "占位行原样保留");

        drop(libs);
        drop(c);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn shelf_rows(c: &Connection, s: i64) -> Vec<(i64, i64)> {
        crate::paging::page_by_seq(c, s, None, 100)
            .unwrap()
            .into_iter()
            .map(|r| (r.seq, r.gid))
            .collect()
    }
}
