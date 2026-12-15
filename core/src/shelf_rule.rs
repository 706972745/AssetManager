//! 自动标签（`kind = 'rule'`）的查询与计数。
//!
//! # 为什么规则**不物化**
//!
//! 施工图 §3.5 给了四条理由，其中最硬的两条：
//!
//! - **规模**：一条 `ext=["psd"]` 的规则在 10TB 库里可能命中 40 万张；物化后
//!   `shelf_items` 会从"用户挑过的几万条"变成"几十万到几百万条"，成为全库最大表。
//! - **语义**：占位的含义是"**我挑的**这张现在不在了"。规则的命中集不是用户挑的，
//!   少一张就冒出一张灰卡，纯属噪音。
//!
//! 所以规则是**配置**：改一个 `pxMin` 就该立刻看到结果，而不是等一次重算。
//!
//! # 纪律：条件只许由 `db::push_rule_conditions` 生成
//!
//! 手写 SQL 会丢掉三件极易忽略的事（施工图 §3.5 修正 I7）：
//!
//! 1. **LIKE 转义**：`d.path LIKE ? ESCAPE '\'` + `like_prefix()`（`db.rs:1255`）。
//!    丢了这个，目录名里的 `_`（`2024_客户稿` 极常见）会变成单字符通配 ——
//!    `素材_v2` 会命中 `素材xv2`，而**常规测试根本不会报**。
//! 2. **空值语义**：`MAX(COALESCE(a.width,0), COALESCE(a.height,0))`。
//!    写成 `MAX(a.width,a.height)` 时 `MAX(NULL,h)` 是 NULL → 那行被静默排除。
//! 3. **`needDims`**：`COALESCE(a.width,0) > 0 AND COALESCE(a.height,0) > 0`。
//!
//! 因此本模块**不拼任何条件 SQL**，只拼"外壳"（`SELECT … FROM … WHERE`、keyset、`LIMIT`）。
//!
//! # 计数（裁决 D1）
//!
//! 命中数写 `shelves.rule_cnt`，**不挤占** `item_cnt`（后者恒等于 `shelf_items` 行数，
//! 对规则恒 0）也不挤占 `live_cnt`（规则没有"活着"这个概念）。算法沿用
//! `db::count_rules` 的"一条 SQL 多列 `SUM(CASE WHEN …)`"：
//! 每个库一次扫表算出**全部**规则的命中数，而不是每条规则各扫一次。

use std::collections::HashMap;

use rusqlite::Connection;

use crate::db::{self, Res};
use crate::reg::AutoRule;

fn e2s<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

/// 规则最多 64 条（施工图 §3.5 的【设计值】）。
///
/// 理由：`SUM(CASE WHEN …)` 的列数就是 SQL 里的表达式数量，SQLite 对单条 SQL 的
/// 表达式数量有上限；而 64 条规则已经远超正常使用（owner 的场景是十来条）。
pub const MAX_RULES: usize = 64;

/// 规则命中的一条素材。
#[derive(Debug, Clone, PartialEq)]
pub struct RuleHit {
    /// 库内 id（调用方用 `ids::gid(lib_id, id)` 变成全局 id）
    pub id: i64,
    pub name: String,
    pub ext: String,
    pub size: i64,
    pub mtime: i64,
    pub w: Option<i32>,
    pub h: Option<i32>,
    /// 所在目录的完整路径
    pub dir_path: String,
}

/// 规则命中数的缓存有效期（秒）：超过这个时间 `refresh_stale` 会重算一遍。
///
/// 与施工图 §3.5 的 TTL 300s 一致（调用方：打开标签面板 / 拉侧栏标签树）。
pub const RULE_COUNT_TTL: i64 = 300;

/// 把跨库分页游标编码成不透明字符串（`mtime:lib_id:local_id`）。
///
/// 为什么不用 `i64` 打包：`(mtime, lib, id)` 三个值塞进一个 64 位会溢出，
/// 而 JS 的 Number 只精确到 2^53 —— 走字符串最稳，前端只当不透明 token 回传。
pub fn encode_cursor(mtime: i64, lib_id: i64, local_id: i64) -> String {
    format!("{mtime}:{lib_id}:{local_id}")
}

/// 解析 [`encode_cursor`] 的字符串（非法返回 `None`，由调用方报错而不是静默回到首页）。
pub fn parse_cursor(s: &str) -> Option<(i64, i64, i64)> {
    let mut parts = s.trim().split(':');
    let mtime: i64 = parts.next()?.parse().ok()?;
    let lib_id: i64 = parts.next()?.parse().ok()?;
    let local_id: i64 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || lib_id < 0 || local_id <= 0 {
        return None;
    }
    Some((mtime, lib_id, local_id))
}

/// 规则查询。
pub struct RuleQuery;

impl RuleQuery {
    /// 取一页命中（keyset：`(mtime DESC, id DESC)`，与列表口径一致，INV-06 P4）。
    ///
    /// 排序键与索引：`ORDER BY a.mtime DESC, a.id DESC` 正好是
    /// `idx_assets_mtime2 (mtime DESC, id DESC)` 的顺序，所以深页也是索引定位。
    ///
    /// 游标写成显式的 `(mtime < ? OR (mtime = ? AND id < ?))` 而不是 SQLite 的行值比较
    /// `(a.mtime, a.id) < (?, ?)`：后者语义相同，但**用不上那条索引**（要建临时 B-tree），
    /// 而这里每一次翻页都是"顺着索引往下走 200 行"。
    pub fn page(
        c: &Connection,
        rule: &AutoRule,
        cursor: Option<(i64, i64)>,
        limit: usize,
    ) -> Res<Vec<RuleHit>> {
        if rule.is_empty() {
            // 空规则不是"匹配全库"：它与 `count_rule` 的口径一致，给 0 条。
            return Ok(Vec::new());
        }
        let limit = crate::paging::clamp_limit(limit);
        let mut sql = String::from(
            "SELECT a.id, a.name, a.ext, a.size, a.mtime, a.width, a.height, d.path \
               FROM assets a JOIN dirs d ON d.id = a.dir_id WHERE a.missing = 0",
        );
        let mut args: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
        // ← 条件**只**从这里来（LIKE 转义 / COALESCE / needDims 都在里面）
        db::push_rule_conditions(&mut sql, &mut args, rule);
        if let Some((mtime, id)) = cursor {
            sql.push_str(" AND (a.mtime < ? OR (a.mtime = ? AND a.id < ?)) ");
            args.push(Box::new(mtime));
            args.push(Box::new(mtime));
            args.push(Box::new(id));
        }
        sql.push_str(" ORDER BY a.mtime DESC, a.id DESC LIMIT ? ");
        args.push(Box::new(limit as i64));

        let refs: Vec<&dyn rusqlite::ToSql> = args.iter().map(|b| b.as_ref()).collect();
        let mut st = c.prepare(&sql).map_err(e2s)?;
        let mut rows = st.query(refs.as_slice()).map_err(e2s)?;
        let mut out: Vec<RuleHit> = Vec::new();
        while let Some(r) = rows.next().map_err(e2s)? {
            out.push(RuleHit {
                id: r.get(0).map_err(e2s)?,
                name: r.get(1).map_err(e2s)?,
                ext: r.get(2).map_err(e2s)?,
                size: r.get(3).map_err(e2s)?,
                mtime: r.get(4).map_err(e2s)?,
                w: r.get(5).map_err(e2s)?,
                h: r.get(6).map_err(e2s)?,
                dir_path: r.get(7).map_err(e2s)?,
            });
        }
        Ok(out)
    }

    /// 跨库合并的一页规则命中（全局顺序：`mtime DESC, 库号 ASC, 库内 id DESC`）。
    ///
    /// 与 [`Self::page`] 的区别只在"跨库 + 全局有序"：每库各取 `limit + 1` 条，
    /// 在内存里做一次 k 路归并（规则最多命中几十万张，但一次只取 `limit` 条，内存 O(limit × 库数)）。
    /// 游标是 `(mtime, lib_id, local_id)`，keyset 条件按库号分三种情况：
    /// 库号 > 游标库 → 同 mtime 的还在后面；相等 → 同 mtime 还要 id 更小；小于 → 只取 mtime 更小。
    ///
    /// 返回 `(命中, 下一页游标)`；结果不满 `limit` 时游标为 `None`（没有下一页）。
    pub fn page_merged(
        libs: &[crate::Lib],
        rule: &AutoRule,
        cursor: Option<(i64, i64, i64)>,
        limit: usize,
    ) -> Res<(Vec<(i64, RuleHit)>, Option<(i64, i64, i64)>)> {
        if rule.is_empty() {
            // 空规则不是"匹配全库"（与 `page` / `count_rule` 同一口径）
            return Ok((Vec::new(), None));
        }
        let limit = crate::paging::clamp_limit(limit);
        let fetch = limit.saturating_add(1);
        let mut all: Vec<(i64, RuleHit)> = Vec::new();
        for lib in libs {
            let mut sql = String::from(
                "SELECT a.id, a.name, a.ext, a.size, a.mtime, a.width, a.height, d.path \
                   FROM assets a JOIN dirs d ON d.id = a.dir_id WHERE a.missing = 0",
            );
            let mut args: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
            db::push_rule_conditions(&mut sql, &mut args, rule);
            if let Some((cm, clib, clocal)) = cursor {
                if lib.id > clib {
                    // 同 mtime 的行：游标库已经取完，库号更大的还有
                    sql.push_str(" AND a.mtime <= ? ");
                    args.push(Box::new(cm));
                } else if lib.id == clib {
                    sql.push_str(" AND (a.mtime < ? OR (a.mtime = ? AND a.id < ?)) ");
                    args.push(Box::new(cm));
                    args.push(Box::new(cm));
                    args.push(Box::new(clocal));
                } else {
                    sql.push_str(" AND a.mtime < ? ");
                    args.push(Box::new(cm));
                }
            }
            sql.push_str(" ORDER BY a.mtime DESC, a.id DESC LIMIT ? ");
            args.push(Box::new(fetch as i64));

            let refs: Vec<&dyn rusqlite::ToSql> = args.iter().map(|b| b.as_ref()).collect();
            let mut st = lib.conn.prepare(&sql).map_err(e2s)?;
            let mut rows = st.query(refs.as_slice()).map_err(e2s)?;
            while let Some(r) = rows.next().map_err(e2s)? {
                all.push((
                    lib.id,
                    RuleHit {
                        id: r.get(0).map_err(e2s)?,
                        name: r.get(1).map_err(e2s)?,
                        ext: r.get(2).map_err(e2s)?,
                        size: r.get(3).map_err(e2s)?,
                        mtime: r.get(4).map_err(e2s)?,
                        w: r.get(5).map_err(e2s)?,
                        h: r.get(6).map_err(e2s)?,
                        dir_path: r.get(7).map_err(e2s)?,
                    },
                ));
            }
        }
        all.sort_by(|a, b| {
            b.1.mtime
                .cmp(&a.1.mtime)
                .then(a.0.cmp(&b.0))
                .then(b.1.id.cmp(&a.1.id))
        });
        let has_more = all.len() > limit;
        if has_more {
            all.truncate(limit);
        }
        let next = if has_more {
            all.last().map(|(lib_id, h)| (h.mtime, *lib_id, h.id))
        } else {
            None
        };
        Ok((all, next))
    }

    /// 这批规则各命中多少张（一条 SQL 算全部，**每个库调用一次**）。
    ///
    /// 纯计算，不写库；写库的是 [`Self::refresh_counts`]（D1 的落盘点）。
    /// 空规则按 0 返回，与 `db::count_rule` 口径一致。
    pub fn count_all(c: &Connection, rules: &[(i64, AutoRule)]) -> Res<HashMap<i64, i64>> {
        if rules.len() > MAX_RULES {
            return Err(format!(
                "规则太多了（{} 条），上限是 {MAX_RULES} 条",
                rules.len()
            ));
        }
        db::count_rules(c, rules)
    }

    /// 算一遍并把结果写进 `shelves.rule_cnt` / `cnt_at`（**D1**）。返回真正被更新的行数。
    ///
    /// 两跳：**每个库各一次** `SUM(CASE WHEN …)` 扫表（`count_all`，规则再多也只有一次扫表），
    /// 把各库结果相加，再回到 `index.db` 写 `shelves`。分类是全局一份、素材每库一份，
    /// 所以"一条规则命中多少张"天然是各库之和。
    ///
    /// 调用方负责"什么时候算"（打开标签面板 / `scan://done` / 删素材 / `cnt_at` 超 TTL 300s），
    /// 本函数只负责"算 + 落列"。`now` 由调用方给（便于测试注入固定时间）。
    pub fn refresh_counts(
        shelf_db: &Connection,
        libs: &[crate::Lib],
        now: i64,
    ) -> Res<usize> {
        let rules = Self::rules_of(shelf_db)?;
        if rules.is_empty() {
            return Ok(0);
        }
        let mut sums: HashMap<i64, i64> = rules.iter().map(|(id, _)| (*id, 0)).collect();
        for lib in libs {
            // 每个库一次扫表算出**全部**规则的命中数（不是每条规则各扫一次）
            for (id, n) in Self::count_all(&lib.conn, &rules)? {
                if let Some(slot) = sums.get_mut(&id) {
                    *slot += n;
                }
            }
        }
        let tx = shelf_db.unchecked_transaction().map_err(e2s)?;
        let mut n: usize = 0;
        {
            let mut st = tx
                .prepare_cached(
                    "UPDATE shelves SET rule_cnt = ?1, cnt_at = ?2 WHERE id = ?3 AND kind = 'rule'",
                )
                .map_err(e2s)?;
            for (id, cnt) in &sums {
                n += st.execute(rusqlite::params![cnt, now, id]).map_err(e2s)?;
            }
        }
        tx.commit().map_err(e2s)?;
        Ok(n)
    }

    /// 有规则的计数"脏了 / 过期了"就重算一次（侧栏拉标签树前调用）。
    ///
    /// 判据：`rule_cnt IS NULL`（新建 / 改规则后置脏）或 `cnt_at` 早于 `now - ttl`。
    /// 没有规则 / 全都新鲜 → **一次轻量 COUNT 查询完事**，不扫素材表。
    /// 返回 [`Self::refresh_counts`] 的更新行数（0 = 本轮没算）。
    pub fn refresh_stale(
        shelf_db: &Connection,
        libs: &[crate::Lib],
        now: i64,
        ttl: i64,
    ) -> Res<usize> {
        let cutoff = now.saturating_sub(ttl.max(0));
        let stale: i64 = shelf_db
            .query_row(
                "SELECT COUNT(*) FROM shelves \
                  WHERE kind = 'rule' AND (rule_cnt IS NULL OR cnt_at < ?1)",
                rusqlite::params![cutoff],
                |r| r.get(0),
            )
            .map_err(e2s)?;
        if stale == 0 {
            return Ok(0);
        }
        Self::refresh_counts(shelf_db, libs, now)
    }

    /// 侧栏需要的那批规则（`id + 规则`），顺序按 `sort, name`。
    ///
    /// 只取 `kind = 'rule'` 且 `rule_json` 能解析出来的行 —— 解析不出来的脏规则
    /// 直接跳过（`db::count_rules` 会把它们当 0，这里不给它添乱）。
    pub fn rules_of(c: &Connection) -> Res<Vec<(i64, AutoRule)>> {
        let mut st = c
            .prepare(
                "SELECT id, rule_json FROM shelves WHERE kind = 'rule' \
                  ORDER BY sort, name COLLATE NOCASE",
            )
            .map_err(e2s)?;
        let mut rows = st.query([]).map_err(e2s)?;
        let mut out: Vec<(i64, AutoRule)> = Vec::new();
        while let Some(r) = rows.next().map_err(e2s)? {
            let id: i64 = r.get(0).map_err(e2s)?;
            let json: Option<String> = r.get(1).map_err(e2s)?;
            if let Some(rule) = json.as_deref().and_then(crate::reg::parse_rule) {
                out.push((id, rule));
            }
        }
        Ok(out)
    }
}

/// 这张素材**现在**命中了哪些自动标签（按名字返回，顺序按 `sort, name`）。
///
/// 用途：详情面板 / 右键菜单里"它为什么带着这个标签"的回显。自动标签的成员**不物化**
/// （D1 / §3.5），所以"它是不是成员"只能**现算** —— 不能去查 `shelf_items`。
///
/// 成本：每条规则一次**主键点查**（`a.id = ?` + 规则条件）。规则 ≤ [`MAX_RULES`]，
/// 一次只查目标 gid 所在的那**一个库**，所以最多 64 次点查，全部走
/// `assets` 主键 + `idx_assets_mtime2`，不扫表。给右键菜单用完全够；
/// **不要**拿它去遍历一屏素材（那是 N×64 次点查）。
///
/// gid 的库不在 `libs` 里（库被移除）→ 空列表：规则命中"哪张图"是**库内**问题，
/// 库都不在了，谈不上命中。
pub fn names_matching_gid(
    shelf_db: &Connection,
    libs: &[crate::Lib],
    gid: i64,
) -> Res<Vec<String>> {
    if !crate::ids::is_valid_gid(gid) {
        return Ok(Vec::new());
    }
    let lib_id = crate::ids::lib_of(gid);
    let Some(lib) = libs.iter().find(|l| l.id == lib_id) else {
        return Ok(Vec::new());
    };
    let local = crate::ids::ungid(gid).1;
    // id + 规则 + 名字：名字只有命中了才需要，一次取回来省一次查询
    let mut st = shelf_db
        .prepare(
            "SELECT name, rule_json FROM shelves WHERE kind = 'rule' \
              ORDER BY sort, name COLLATE NOCASE",
        )
        .map_err(e2s)?;
    let mut rows = st.query([]).map_err(e2s)?;
    let mut rules: Vec<(String, AutoRule)> = Vec::new();
    while let Some(r) = rows.next().map_err(e2s)? {
        let name: String = r.get(0).map_err(e2s)?;
        let json: Option<String> = r.get(1).map_err(e2s)?;
        if let Some(rule) = json.as_deref().and_then(crate::reg::parse_rule) {
            rules.push((name, rule));
        }
    }
    drop(rows);
    drop(st);
    if rules.is_empty() {
        return Ok(Vec::new());
    }

    let mut out: Vec<String> = Vec::new();
    for (name, rule) in rules {
        let mut sql =
            String::from("SELECT COUNT(*) FROM assets a WHERE a.missing = 0 AND a.id = ?");
        let mut args: Vec<Box<dyn rusqlite::ToSql>> = vec![Box::new(local)];
        crate::db::push_rule_conditions(&mut sql, &mut args, &rule);
        let refs: Vec<&dyn rusqlite::ToSql> = args.iter().map(|b| b.as_ref()).collect();
        let n: i64 = lib
            .conn
            .query_row(&sql, refs.as_slice(), |r| r.get(0))
            .map_err(e2s)?;
        if n > 0 {
            out.push(name);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shelf::fixture::*;
    use crate::shelf::{ShelfKind, ShelfOpts, ShelfStore};

    /// 造一个"能命中规则"的库：目录前缀 + 大小 + 尺寸各不相同的若干张。
    fn seed_rule_lib(c: &Connection) {
        c.execute(
            "INSERT INTO dirs (id, path, name) VALUES (1, 'D:\\素材\\2024_客户稿', '2024_客户稿')",
            [],
        )
        .unwrap();
        c.execute(
            "INSERT INTO dirs (id, path, name) VALUES (2, 'D:\\素材\\2024x客户稿', '2024x客户稿')",
            [],
        )
        .unwrap();
        // (id, dir, ext, size, w, h, missing)
        let rows: [(i64, i64, &str, i64, Option<i64>, Option<i64>, i64); 7] = [
            (1, 1, "psd", 5_000, Some(4000), Some(3000), 0), // 命中：目录+psd+大图
            (2, 1, "psd", 900, Some(800), Some(600), 0),     // 尺寸不够
            (3, 1, "jpg", 5_000, Some(4000), Some(3000), 0), // 后缀不符
            (4, 2, "psd", 5_000, Some(4000), Some(3000), 0), // 目录不符（只在带 `_` 转义时才能分开）
            (5, 1, "psd", 5_000, Some(4000), Some(3000), 1), // missing=1 → 不算命中
            (6, 2, "psd", 7_000, None, None, 0),             // 没有尺寸信息
            (7, 1, "psd", 6_000, Some(5000), Some(2000), 0), // 命中
        ];
        for (id, dir, ext, size, w, h, missing) in rows {
            c.execute(
                "INSERT INTO assets (id, dir_id, name, ext, kind, size, mtime, width, height, added_at, missing) \
                 VALUES (?1, ?2, ?3, ?4, 0, ?5, ?6, ?7, ?8, 0, ?9)",
                rusqlite::params![
                    id,
                    dir,
                    format!("f{id}.{ext}"),
                    ext,
                    size,
                    // mtime 递减，保证 (mtime DESC, id DESC) 的顺序是 7,6,5,4,3,2,1
                    1_000_000i64 - id,
                    w,
                    h,
                    missing
                ],
            )
            .unwrap();
        }
    }

    fn rule_psd_big() -> AutoRule {
        AutoRule {
            dir: "D:\\素材\\2024_客户稿".to_string(),
            ext: vec!["psd".to_string()],
            px_min: 2000,
            ..Default::default()
        }
    }

    /// 规则分页：条件只由 `push_rule_conditions` 生成，所以 `_` 的 LIKE 转义、
    /// `COALESCE` 的空值语义、`missing = 0` 的口径都要在这条测试里体现。
    #[test]
    fn rule_page_honours_push_rule_conditions() {
        let dir = tmp_dir("rule-page");
        let c = lib_db(&dir.join("lib.db"));
        seed_rule_lib(&c);

        // ① 目录里的 `_` 必须按字面匹配：`2024_客户稿` 不许命中 `2024x客户稿`
        let hits = RuleQuery::page(&c, &rule_psd_big(), None, 100).unwrap();
        let ids: Vec<i64> = hits.iter().map(|h| h.id).collect();
        assert_eq!(
            ids,
            vec![1, 7],
            "只该命中 1 与 7（mtime DESC → 1 在前；missing=1 的 5 被排除）"
        );
        assert_eq!(hits[0].dir_path, "D:\\素材\\2024_客户稿");

        // ② needDims + COALESCE：只写了宽、没写高的行不该被排除
        let mut wide_only = AutoRule::default();
        wide_only.need_dims = false;
        wide_only.px_min = 1;
        let all = RuleQuery::page(&c, &wide_only, None, 100).unwrap();
        assert_eq!(
            all.len(),
            5,
            "missing=1 的 5 与无尺寸的 6 都不算（pxMin=1 时 6 的长边是 0）：{:?}",
            all.iter().map(|h| h.id).collect::<Vec<_>>()
        );
        // 只有 needDims 的规则是 `is_empty()`（它不是"条件"）→ 必须带一个真条件
        let dims = AutoRule {
            need_dims: true,
            kind: vec![0],
            ..AutoRule::default()
        };
        let with_dims = RuleQuery::page(&c, &dims, None, 100).unwrap();
        assert_eq!(with_dims.len(), 5, "6 号没有尺寸 → 被 needDims 排除");

        // ③ keyset 分页：一页 1 条翻完，不重不漏，顺序与一次性取一致
        let one_shot = RuleQuery::page(&c, &wide_only, None, 100).unwrap();
        let mut paged: Vec<i64> = Vec::new();
        let mut cur: Option<(i64, i64)> = None;
        loop {
            let page = RuleQuery::page(&c, &wide_only, cur, 2).unwrap();
            if page.is_empty() {
                break;
            }
            cur = page.last().map(|h| (h.mtime, h.id));
            paged.extend(page.iter().map(|h| h.id));
        }
        assert_eq!(
            paged,
            one_shot.iter().map(|h| h.id).collect::<Vec<i64>>(),
            "keyset 翻页必须与一次性取完全一致"
        );
        assert_eq!(paged.len(), 5);

        // ④ 空规则 = 0 条（不是"匹配全库"）
        assert!(RuleQuery::page(&c, &AutoRule::default(), None, 10)
            .unwrap()
            .is_empty());

        // ⑤ 计数与分页口径一致
        let counts = RuleQuery::count_all(&c, &[(11, rule_psd_big()), (12, AutoRule::default())]).unwrap();
        assert_eq!(counts.get(&11), Some(&2));
        assert_eq!(counts.get(&12), Some(&0));

        drop(c);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// D1 的落盘：`refresh_counts` 把命中数写进 `shelves.rule_cnt`（不是 `item_cnt`）。
    #[test]
    fn refresh_counts_writes_rule_cnt() {
        let dir = tmp_dir("rule-counts");
        let c = index_db(&dir);
        let lib1 = lib_db(&dir.join("lib-1.db"));
        seed_rule_lib(&lib1);
        // 第二个库：同一个根目录下再放一张命中的素材，验"各库之和"
        let lib2 = lib_db(&dir.join("lib-2.db"));
        lib2.execute(
            "INSERT INTO dirs (id, path, name) VALUES (1, 'E:/备份/2024_客户稿', '2024_客户稿')",
            [],
        )
        .unwrap();
        lib2.execute(
            "INSERT INTO assets (id, dir_id, name, ext, kind, size, mtime, width, height, added_at, missing) \
             VALUES (1, 1, 'x.psd', 'psd', 0, 9999, 5, 3000, 2000, 0, 0)",
            [],
        )
        .unwrap();
        let libs = vec![
            make_lib(1, "E:/备份", &dir, lib1),
            make_lib(2, "E:/备份", &dir, lib2),
        ];
        // 只按"后缀 + 长边"筛，不绑目录：这条测试要验的是"跨库求和"，
        // 不是 LIKE 转义（那条在 rule_page_honours_push_rule_conditions 里）
        let rule_any_dir = AutoRule {
            ext: vec!["psd".to_string()],
            px_min: 2000,
            ..Default::default()
        };

        let r = ShelfStore::create(
            &c,
            ShelfKind::Rule,
            "客户稿大图",
            &ShelfOpts {
                rule: Some(rule_any_dir),
                ..Default::default()
            },
        )
        .unwrap();
        let row = ShelfStore::get(&c, r).unwrap().unwrap();
        assert_eq!(row.rule_cnt, None, "建库时是脏值");
        assert_eq!(row.item_cnt, 0, "规则没有成员行");
        assert_eq!(row.shown_count(), None, "侧栏显示 …");

        let rules = RuleQuery::rules_of(&c).unwrap();
        assert_eq!(rules.len(), 1);
        let n = RuleQuery::refresh_counts(&c, &libs, 1_700_000_000).unwrap();
        assert_eq!(n, 1);
        let row = ShelfStore::get(&c, r).unwrap().unwrap();
        assert_eq!(
            row.rule_cnt,
            Some(4),
            "库 1 命中 3（1/4/7）+ 库 2 命中 1（D1）"
        );
        assert_eq!(row.cnt_at, 1_700_000_000);
        assert_eq!(row.item_cnt, 0, "item_cnt 永远只表示成员行数");
        assert_eq!(row.shown_count(), Some(4));

        // 非 rule 的行不会被误伤（UPDATE 带 `kind = 'rule'`）
        let t = ShelfStore::create(&c, ShelfKind::Tag, "客户稿", &ShelfOpts::default()).unwrap();
        assert_eq!(RuleQuery::refresh_counts(&c, &libs, 1).unwrap(), 1, "只有那一条规则");
        assert_eq!(ShelfStore::get(&c, t).unwrap().unwrap().rule_cnt, None);

        // 规则条数上限
        let many: Vec<(i64, AutoRule)> = (0..(MAX_RULES as i64 + 1))
            .map(|i| (i, rule_psd_big()))
            .collect();
        assert!(RuleQuery::count_all(&libs[0].conn, &many)
            .expect_err("超过 64 条必须拒绝")
            .contains("太多了"));

        drop(libs);
        drop(c);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 跨库合并分页：全局顺序 `mtime DESC, 库号 ASC, id DESC`，keyset 游标翻完不重不漏；
    /// 规则型列表视图（`resolve_rule_page`）就是走这条（AM081-532）。
    #[test]
    fn page_merged_orders_and_paginates_across_libs() {
        let dir = tmp_dir("rule-merged");
        let lib1 = lib_db(&dir.join("lib-1.db"));
        let lib2 = lib_db(&dir.join("lib-2.db"));
        let seed = |c: &Connection, rows: &[(i64, i64)]| {
            c.execute("INSERT INTO dirs (id, path, name) VALUES (1, 'X', 'X')", []).unwrap();
            for (id, mt) in rows {
                c.execute(
                    "INSERT INTO assets (id, dir_id, name, ext, kind, size, mtime, width, height, added_at, missing) \
                     VALUES (?1, 1, ?2, 'jpg', 0, 10, ?3, 100, 100, 0, 0)",
                    rusqlite::params![id, format!("a{id}.jpg"), mt],
                )
                .unwrap();
            }
        };
        // lib1: id1@100, id2@90, id3@90；lib2: id1@100, id2@95, id3@90
        seed(&lib1, &[(1, 100), (2, 90), (3, 90)]);
        seed(&lib2, &[(1, 100), (2, 95), (3, 90)]);
        let libs = vec![
            make_lib(1, "X", &dir, lib1),
            make_lib(2, "X", &dir, lib2),
        ];
        let rule = AutoRule { ext: vec!["jpg".into()], ..Default::default() };
        let want: Vec<(i64, i64)> =
            vec![(1, 1), (2, 1), (2, 2), (1, 3), (1, 2), (2, 3)];

        // 一次性取
        let (all, next) = RuleQuery::page_merged(&libs, &rule, None, 100).unwrap();
        let got: Vec<(i64, i64)> = all.iter().map(|(l, h)| (*l, h.id)).collect();
        assert_eq!(got, want, "全局顺序：mtime DESC → 库号 ASC → 库内 id DESC");
        assert_eq!(next, None, "不满一页 → 没有下一页");

        // 每页 2 条翻完
        let mut paged: Vec<(i64, i64)> = Vec::new();
        let mut cur: Option<(i64, i64, i64)> = None;
        for _ in 0..10 {
            let (page, next) = RuleQuery::page_merged(&libs, &rule, cur, 2).unwrap();
            if page.is_empty() {
                break;
            }
            paged.extend(page.iter().map(|(l, h)| (*l, h.id)));
            cur = next;
            if cur.is_none() {
                break;
            }
        }
        assert_eq!(paged, want, "keyset 跨库翻页必须与一次性取完全一致");

        // 游标编码往返
        let enc = encode_cursor(100, 2, 1);
        assert_eq!(parse_cursor(&enc), Some((100, 2, 1)));
        assert_eq!(parse_cursor("bad"), None);
        assert_eq!(parse_cursor("1:2:0"), None, "库内 id 必须 > 0");

        // 空规则=0 条
        let (empty, n) = RuleQuery::page_merged(&libs, &AutoRule::default(), None, 10).unwrap();
        assert!(empty.is_empty());
        assert_eq!(n, None);

        drop(libs);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `refresh_stale`：新建（NULL）/ 改规则（cnt_at=0）后第一次拉标签树就补算，
    /// TTL 内不重复扫表，超过 TTL 再算（AM081-532 的计数刷新通道）。
    #[test]
    fn refresh_stale_recomputes_only_when_dirty_or_expired() {
        let dir = tmp_dir("rule-stale");
        let c = index_db(&dir);
        let lib1 = lib_db(&dir.join("lib-1.db"));
        seed_rule_lib(&lib1);
        let libs = vec![make_lib(1, "D:\\素材", &dir, lib1)];
        let rule = AutoRule { ext: vec!["psd".into()], px_min: 2000, ..Default::default() };
        let r = ShelfStore::create(
            &c,
            ShelfKind::Rule,
            "大图",
            &ShelfOpts { rule: Some(rule.clone()), ..Default::default() },
        )
        .unwrap();
        assert_eq!(ShelfStore::get(&c, r).unwrap().unwrap().rule_cnt, None);

        // 刚建：脏 → 算一次
        assert_eq!(RuleQuery::refresh_stale(&c, &libs, 1_000, RULE_COUNT_TTL).unwrap(), 1);
        let row = ShelfStore::get(&c, r).unwrap().unwrap();
        assert_eq!(row.rule_cnt, Some(3), "命中 1/4/7 三张");
        assert_eq!(row.cnt_at, 1_000);

        // TTL 内：不扫、不算
        assert_eq!(RuleQuery::refresh_stale(&c, &libs, 1_300, RULE_COUNT_TTL).unwrap(), 0);
        // 超过 TTL：重算（写回同一行）
        assert_eq!(RuleQuery::refresh_stale(&c, &libs, 1_301, RULE_COUNT_TTL).unwrap(), 1);
        assert_eq!(ShelfStore::get(&c, r).unwrap().unwrap().cnt_at, 1_301);

        // 改规则置脏（cnt_at=0）→ 立刻重算
        ShelfStore::set_rule(&c, r, &AutoRule { ext: vec!["jpg".into()], ..Default::default() })
            .unwrap();
        assert_eq!(ShelfStore::get(&c, r).unwrap().unwrap().rule_cnt, None);
        assert_eq!(RuleQuery::refresh_stale(&c, &libs, 1_302, RULE_COUNT_TTL).unwrap(), 1);
        assert_eq!(ShelfStore::get(&c, r).unwrap().unwrap().rule_cnt, Some(1), "jpg 只有 3 号命中");

        // 没有规则：0（一次 COUNT 就返回）
        let empty = tmp_dir("rule-stale-none");
        let c2 = index_db(&empty);
        assert_eq!(RuleQuery::refresh_stale(&c2, &[], 10, RULE_COUNT_TTL).unwrap(), 0);

        drop(libs);
        drop(c);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&empty);
    }
}
