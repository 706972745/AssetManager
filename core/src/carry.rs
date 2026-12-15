//! 归属迁移（`Carry`）：**移动 / 复制之后把分类归属从旧 gid 搬到新 gid**。
//!
//! # 为什么需要它（施工图 §4.6.1）
//!
//! `db::sync_dir` 是**纯 name 对账**：旧名字消失标 `missing = 1`（AM081-531；保留行），新名字出现就 `INSERT`
//! （新 id）。于是"改名 / 移到另一个目录 / 跨库移动 / 从回收站还原"这四种**再正常
//! 不过**的操作，结果都是 `assets.id` 变了 → `gid` 变了 → `shelf_items.asset_gid`
//! 指向一个已经不存在的库内 id。
//!
//! 分类数据的身份是 gid（施工图 §3.2：同一张图的两份副本必须能分别打标签），所以
//! 不能"跟着 hash 走"。只能**在操作前后各做一次翻译**：
//!
//! 1. 动作**之前** [`capture`]：把"这张图当时在哪些 shelf 里"记下来（此时行还在）；
//! 2. 动作 + 重扫**之后** [`rebind`] / [`rebind_moved`] / [`rebind_copy`]：把旧行搬到新 gid。
//!
//! 抓与写必须分开，中间夹着"落盘 + 重扫" —— 先抓后写才不会抓到已被删掉的行
//! （这条纪律来自 0.4.5 的 `AssetCarry`，见 `lib.rs` 的大段注释）。
//!
//! # 与旧 `AssetCarry` 的关系（**本模块不改旧的那个**）
//!
//! 旧实现（`lib.rs::AssetCarry` / `capture_carry` / `apply_carry`）搬的是"名字"：
//! 标签名 + 分组名，然后**在目标库里重建**。分类全局一份之后这套做法有三个毛病
//! （施工图 §4.6.2 的 Q1–Q4）：跨库要逐库扫全表、同名会新建重复定义、snap/rule 盖不住。
//!
//! 新的 `Carry` **只搬 gid**：分类归属就是一行 `shelf_items`，把 `asset_gid` 换掉、
//! `seq` 与 `last_*` 原样带过去就完了 —— 一条 UPDATE 的语义，不碰 `shelves` 定义。
//! 旧实现保留到第 3 批（切断点）才删，所以两个 `Carry` 现在并存，互不调用。
//!
//! # 三条不变量
//!
//! - **幂等**：目标 shelf 早就有了新 gid 的行 → **不报错、不重复**，计入 `already`
//!   （用户既存了旧份又存了新份是合法状态，不是错误）；
//! - **保序**：新行的 `seq` 沿用旧行的号；那个号被占了才取 `MAX(seq)+1`
//!   （顺序是 `shelf_items` 的唯一顺序来源，§3.4）；
//! - **一个写入路径**：所有行都走 [`ShelfStore::remove_items`] /
//!   [`ShelfStore::insert_items`]，所以 `COUNT(*) == item_cnt`（AC-D07）不会因为
//!   这里多一条手写 INSERT 而失效。

use std::collections::HashSet;

use rusqlite::{params, Connection, OptionalExtension};

use crate::db::{self, Res};
use crate::ids;
use crate::shelf::{with_tx, MemberInsert, ShelfStore};
use crate::App;

fn e2s<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

/// 移动 / 复制**之前**拍下来的一张图（施工图 §4.6.3）。
///
/// 只装"能认回这张图"的最小信息：
/// - `old_gid` 是**关键新增**：分类归属靠它找（旧 `AssetCarry` 存名字，找不回来）；
/// - `hash` 是第一凭据，`(name, size, mtime)` 是兜底凭据（R10 的三元组）；
/// - 其余两个字段只给报告 / 日志用，不参与判定。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Carry {
    /// 源绝对路径（按 `pairs` 匹配用；查到不活着的行时是空串）
    pub from: String,
    /// 旧 gid（拍快照时那个 `assets.id` 编出来的）
    pub old_gid: i64,
    /// 内容哈希（hex，与 `hashes::hex` 一致）。**只是第一凭据**，NULL 合法
    pub hash: Option<String>,
    /// 最后已知的文件名（含后缀，与 `assets.name` 同口径）
    pub name: String,
    /// 最后已知的大小（字节）
    pub size: i64,
    /// 最后已知的 mtime（unix 秒）
    pub mtime: i64,
    /// 这张图当时在哪些 shelf 里（**日志 / 报告用**；真正的搬运动作按当时的行现读）
    pub shelves: Vec<i64>,
}

/// 一次归属迁移的结果。
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RebindReport {
    /// 处理了几条 `Carry`
    pub carries: usize,
    /// 真正搬过去的成员行数（新增行）
    pub rebound: i64,
    /// 目标 shelf 已有新 gid → **不重复、不报错**，只记数
    pub already: i64,
    /// 认不出新 gid / 旧行已经不在 → 跳过（留占位，交给 `shelf_repair`）
    pub skipped: i64,
    /// 受影响的 shelf 数（去重）
    pub shelves: usize,
}

/// 移动 / 复制**之前**拍快照：读"这些 gid 当前的分类归属 + 最后已知的识别信息"。
///
/// 三处口径，别改：
/// 1. **不在任何分类里的 gid 不产出 `Carry`** —— 没有可搬的归属，产出来只是噪音；
/// 2. 活着的行（库在、`assets` 里能查到）**优先取库里的现值**（name / size / mtime /
///    hash）；查不到才退回 `shelf_items` 的"最后已知"（`last_*`）。现值更准，而
///    `last_*` 是打标签那一刻的快照；
/// 3. **只读**：本函数一个字节都不写。它跑在"文件还没动"的时刻，写东西会把
///    "抓快照"变成一次事务，失败概率和复杂度都不值。
pub fn capture(c: &Connection, app: &App, gids: &[i64]) -> Res<Vec<Carry>> {
    let mut out: Vec<Carry> = Vec::new();
    for &gid in gids {
        if !ids::is_valid_gid(gid) {
            continue;
        }
        let members = ShelfStore::members_of_gid(c, gid)?;
        if members.is_empty() {
            continue; // 不在任何分类里：没有可搬的归属
        }
        let live = live_of(app, gid)?;
        let first = &members[0];
        let (from, name, size, mtime, hash) = match live {
            Some(v) => (
                v.path,
                v.name,
                v.size,
                v.mtime,
                // 库里有 hash 就用它；没有就用成员行记过的（多一个凭据总比少一个好）
                v.hash.or_else(|| first.hash.clone()),
            ),
            None => (
                /* 行已经不可读了（库没打开 / 被删）：连路径都给不出来。
                   这种 carry 只能靠 `hash` / 三元组认回，`from` 留空 —— 空串在
                   `rebind_moved` 里会明确计成 skipped，不会误匹配任何 pair。 */
                String::new(),
                first.last_name.clone(),
                first.last_size,
                first.last_mtime,
                first.hash.clone(),
            ),
        };
        out.push(Carry {
            from,
            old_gid: gid,
            hash,
            name,
            size,
            mtime,
            shelves: members.iter().map(|m| m.shelf_id).collect(),
        });
    }
    Ok(out)
}

/// 同位置认回：**按 `carry.from` 直接在新索引里查 gid**（文件没动过、只是索引换了 id）。
///
/// 适用场景：覆盖保存 / 重扫把行删了又插、或者用户在别处已经修好了索引。
/// 这时候 `from` 和一个全新的 gid 对上了，就搬；对不上（还是老 gid）就跳过。
///
/// 移动/复制请用 [`rebind_moved`] / [`rebind_copy`] —— 那两件事里文件**换了位置**，
/// 拿旧路径查新 gid 一定是查不到的。
pub fn rebind(c: &Connection, app: &App, carries: &[Carry]) -> Res<RebindReport> {
    let mut moves: Vec<(i64, i64)> = Vec::new();
    let mut extra_skipped = 0i64;
    for ca in carries {
        if ca.from.is_empty() {
            extra_skipped += 1;
            continue;
        }
        match gid_at_path(app, &ca.from)? {
            Some(ng) if ng != ca.old_gid => moves.push((ca.old_gid, ng)),
            _ => extra_skipped += 1,
        }
    }
    let mut rep = rebind_gids(c, app, &moves)?;
    rep.carries = carries.len();
    rep.skipped += extra_skipped;
    Ok(rep)
}

/// 移动之后的迁移：按 `pairs`（`(源绝对路径, 目标绝对路径)`，来自 `FsOps::mv_*` 的
/// 真实结果）把每个 `Carry` 映射到新位置，再在**目标库**里查新 gid。
///
/// `pairs` 里的一项可能是**文件**也可能是**目录**：后者按前缀 + 相对路径展开
/// （拖整个文件夹时 `FsOps` 只记顶层目录，里面的图得自己映射）。
///
/// # 为什么这件事不能只靠 hash
///
/// 移动完成后，源库里那行已经没了、目标库里是新行。用 hash 认回要求目标库**算过**
/// hash —— 而扫描不一定算（`hash_x` 为 NULL 很常见）。所以主路径是"按路径点查"，
/// 查不到才退到 R10 的三元组兜底（唯一候选才认）。
pub fn rebind_moved(
    c: &Connection,
    app: &App,
    carries: &[Carry],
    pairs: &[(String, String)],
) -> Res<RebindReport> {
    let mut moves: Vec<(i64, i64)> = Vec::new();
    let mut extra_skipped = 0i64;
    for ca in carries {
        match resolve_after_move(app, ca, pairs)? {
            Some(ng) => moves.push((ca.old_gid, ng)),
            None => extra_skipped += 1,
        }
    }
    let mut rep = rebind_gids(c, app, &moves)?;
    rep.carries = carries.len();
    rep.skipped += extra_skipped;
    Ok(rep)
}

/// 复制之后的**继承**（施工图 §4.6.5：`copy_inherits_classification` 默认开）。
///
/// 与移动的区别只有语义，代码是同一套：源行**不删**（源文件还在），副本新增一份归属。
/// 所以这里不能走 [`rebind_gids`]（那条会删旧行）—— 用 [`inherit_rows`]：
/// 先把源行读出来，再往新 gid 写一份（`seq` 按目标 shelf 基址重发，因为源号已被源行占着）。
pub fn rebind_copy(
    c: &Connection,
    app: &App,
    carries: &[Carry],
    pairs: &[(String, String)],
) -> Res<RebindReport> {
    let mut rep = RebindReport {
        carries: carries.len(),
        ..Default::default()
    };
    let mut touched: HashSet<i64> = HashSet::new();
    with_tx(c, |c| {
        for ca in carries {
            let Some(dst_path) = map_to_dst(&ca.from, pairs) else {
                rep.skipped += 1;
                continue;
            };
            let Some(new_gid) = gid_at_path(app, &dst_path)?.or_else(|| {
                // 目标库还没扫到 → 退到三元组兜底（R10 的口径，候选唯一才认）
                triple_gid_at_path(app, &dst_path, ca).unwrap_or(None)
            }) else {
                rep.skipped += 1;
                continue;
            };
            if new_gid == ca.old_gid {
                rep.skipped += 1;
                continue;
            }
            let rows = inherit_rows(c, app, ca, new_gid)?;
            for shelf_id in rows.0 {
                touched.insert(shelf_id);
            }
            rep.rebound += rows.1;
            rep.already += rows.2;
        }
        Ok(())
    })?;
    rep.shelves = touched.len();
    Ok(rep)
}

/// 核心原语：**上游已经知道 `(旧 gid, 新 gid)` 时用这条**（移动、恢复、外部工具都能用）。
///
/// 全程一个事务（`with_tx`）：要么所有归属都搬完，要么一行都不动 —— 搬一半的状态
/// 比"没搬"更难修（有些图在新 gid 上、有些在旧 gid 上，用户看到的是随机丢标签）。
///
/// 每个成员行的处理顺序：**先删旧行、再写新行**。
/// 顺序不是随意的 —— 新行要用旧行的 `seq`，而唯一索引 `idx_shelf_items_seq` 不许
/// 两行同号；"先插后删"会逼新行改号（顺序就丢了），"先删后插"才留得住顺序。
pub fn rebind_gids(
    c: &Connection,
    app: &App,
    moves: &[(i64, i64)],
) -> Res<RebindReport> {
    let mut rep = RebindReport::default();
    let mut touched: HashSet<i64> = HashSet::new();
    if moves.is_empty() {
        return Ok(rep);
    }
    with_tx(c, |c| {
        for &(old_gid, new_gid) in moves {
            if !ids::is_valid_gid(old_gid) || !ids::is_valid_gid(new_gid) || old_gid == new_gid {
                rep.skipped += 1;
                continue;
            }
            let members = ShelfStore::members_of_gid(c, old_gid)?;
            if members.is_empty() {
                // 旧行已经不在了（上一次已经搬过 / 用户先删了标签）：不算失败
                rep.skipped += 1;
                continue;
            }
            // 新 gid 的现值（库开着才有）：用它把 `last_*` 刷到最新
            let fresh = live_of(app, new_gid)?;
            for m in members {
                touched.insert(m.shelf_id);
                let removed = ShelfStore::remove_items(c, m.shelf_id, &[old_gid])?;
                if removed == 0 {
                    // 理论上不会（刚读出来），但并发下就当它已经被别人搬走了
                    rep.skipped += 1;
                    continue;
                }
                let mut ins: MemberInsert = m.clone().into();
                ins.gid = new_gid;
                if let Some(v) = &fresh {
                    ins.hash = ins.hash.clone().or_else(|| v.hash.clone());
                    ins.last_name = v.name.clone();
                    ins.last_ext = ext_of(&v.name);
                    ins.last_size = v.size;
                    ins.last_mtime = v.mtime;
                }
                let out = ShelfStore::insert_items(c, m.shelf_id, &[ins])?;
                rep.rebound += out.inserted as i64;
                rep.already += out.already as i64;
            }
        }
        Ok(())
    })?;
    rep.shelves = touched.len();
    Ok(rep)
}

/// 复制：把旧 gid 的归属**复制一份**到新 gid。
///
/// 返回 `(受影响的 shelf 列表, 新增行数, 已存在行数)`。
fn inherit_rows(
    c: &Connection,
    app: &App,
    ca: &Carry,
    new_gid: i64,
) -> Res<(Vec<i64>, i64, i64)> {
    let members = ShelfStore::members_of_gid(c, ca.old_gid)?;
    let fresh = live_of(app, new_gid)?;
    let mut shelves: Vec<i64> = Vec::new();
    let mut inserted = 0i64;
    let mut already = 0i64;
    for m in members {
        let mut ins: MemberInsert = m.clone().into();
        ins.gid = new_gid;
        /* 副本的 `seq` **不能沿用**源号：源行还在，那个号被占着。
           `insert_items` 在号被占时会自动改发 `MAX(seq)+1` ——
           也就是"副本排在最后"，符合"复制出来的东西在末尾"的直觉。 */
        ins.seq = Some(m.seq);
        if let Some(v) = &fresh {
            ins.hash = ins.hash.clone().or_else(|| v.hash.clone());
            ins.last_name = v.name.clone();
            ins.last_ext = ext_of(&v.name);
            ins.last_size = v.size;
            ins.last_mtime = v.mtime;
        }
        let out = ShelfStore::insert_items(c, m.shelf_id, &[ins])?;
        inserted += out.inserted as i64;
        already += out.already as i64;
        shelves.push(m.shelf_id);
    }
    Ok((shelves, inserted, already))
}

/// 库里那一行的**现值**（活着的：库开着、`assets` 里查得到）。
struct LiveAsset {
    path: String,
    name: String,
    size: i64,
    mtime: i64,
    hash: Option<String>,
}

/// 读一个 gid 的现值：库没开 / 行不在 → `None`（**不是错误**，`LibGone`/`RowGone`
/// 都是正常状态，见 `shelf_resolve` 的四态）。
fn live_of(app: &App, gid: i64) -> Res<Option<LiveAsset>> {
    let (lib_id, local) = ids::ungid(gid);
    let Some(lib) = app.lib_conn(lib_id) else {
        return Ok(None);
    };
    let row: Option<(String, i64, i64, Option<Vec<u8>>, String)> = lib
        .query_row(
            "SELECT a.name, a.size, a.mtime, a.hash_x, d.path \
               FROM assets a JOIN dirs d ON d.id = a.dir_id WHERE a.id = ?1",
            params![local],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                ))
            },
        )
        .optional()
        .map_err(e2s)?;
    Ok(row.map(|(name, size, mtime, hash, dir)| LiveAsset {
        path: crate::join_path(&dir, &name),
        name,
        size,
        mtime,
        hash: hash.map(|b| crate::hashes::hex(&b)),
    }))
}

/// 绝对路径 → gid（先按路径定位库，再按「目录 + 名字」点查那一行）。
fn gid_at_path(app: &App, path: &str) -> Res<Option<i64>> {
    let Some(lib_id) = app.lib_for_path(path) else {
        return Ok(None);
    };
    let Some(lib) = app.lib_conn(lib_id) else {
        return Ok(None);
    };
    Ok(db::asset_id_by_path(lib, path)?.map(|local| ids::gid(lib_id, local)))
}

/// R10 的兜底认回：`(name, size, mtime)` **三者全等**且候选**唯一**才认。
///
/// 为什么必须有这条：目标库刚落地、扫描还没跑到，按路径点查是空的；而
/// `hash_x` 可能压根没算过。这时候三元组是唯一还能用的凭据。
/// **不唯一就放弃**（返回 `None`）—— 把归属挂到别人身上比留一张灰卡糟得多。
fn triple_gid_at_path(app: &App, path: &str, ca: &Carry) -> Res<Option<i64>> {
    let Some(lib_id) = app.lib_for_path(path) else {
        return Ok(None);
    };
    let Some(lib) = app.lib_conn(lib_id) else {
        return Ok(None);
    };
    let Some(dir) = crate::norm_keep_case(path).rsplit_once('\\').map(|(d, _)| d.to_string())
    else {
        return Ok(None);
    };
    let Some(dir_id) = db::find_dir_id_norm(lib, &dir)? else {
        return Ok(None);
    };
    let name = if ca.name.is_empty() {
        crate::norm_keep_case(path)
            .rsplit_once('\\')
            .map(|(_, n)| n.to_string())
            .unwrap_or_default()
    } else {
        ca.name.clone()
    };
    let mut st = lib
        .prepare_cached(
            "SELECT id FROM assets \
              WHERE dir_id = ?1 AND name = ?2 AND size = ?3 AND mtime = ?4 AND missing = 0 \
              LIMIT 2",
        )
        .map_err(e2s)?;
    let hits: Vec<i64> = st
        .query_map(params![dir_id, name, ca.size, ca.mtime], |r| r.get(0))
        .map_err(e2s)?
        .filter_map(|x| x.ok())
        .collect();
    Ok(match hits.len() {
        1 => Some(ids::gid(lib_id, hits[0])),
        _ => None,
    })
}

/// 移动：`Carry` 的源路径 → 目标路径 → 目标 gid。
fn resolve_after_move(
    app: &App,
    ca: &Carry,
    pairs: &[(String, String)],
) -> Res<Option<i64>> {
    let Some(dst) = map_to_dst(&ca.from, pairs) else {
        return Ok(None);
    };
    if let Some(g) = gid_at_path(app, &dst)? {
        return Ok(Some(g));
    }
    triple_gid_at_path(app, &dst, ca)
}

/// `pairs` 里找这个源路径对应的目标路径（文件直接相等；目录按前缀 + 相对路径展开）。
fn map_to_dst(from: &str, pairs: &[(String, String)]) -> Option<String> {
    if from.is_empty() {
        return None;
    }
    let f = crate::norm_path(from);
    for (src, dst) in pairs {
        let s = crate::norm_path(src);
        if f == s {
            return Some(crate::norm_keep_case(dst));
        }
        let prefix = format!("{s}\\");
        if f.starts_with(&prefix) {
            let rel = &from[src.trim_end_matches(['\\', '/']).len()..];
            return Some(format!("{}{}", dst.trim_end_matches(['\\', '/']), rel));
        }
    }
    None
}

/// 文件名里的后缀（小写、不带点）。与 `assets.ext` 同口径。
fn ext_of(name: &str) -> String {
    name.rsplit_once('.')
        .map(|(_, e)| e.to_lowercase())
        .filter(|e| !e.is_empty() && e.len() <= 16)
        .unwrap_or_default()
}

/* ==================================================================== 测试 */

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shelf::fixture::*;
    use crate::shelf::{ShelfItemRow, ShelfKind, ShelfOpts};

    /// 造一个"库 1 有 3 张图、库 2 空着"的场景，并把它们塞进同一个分组。
    fn setup(tag: &str) -> (std::path::PathBuf, App, i64) {
        let dir = tmp_dir(tag);
        let c = index_db(&dir);
        let lib1 = lib_db(&dir.join("lib-1.db"));
        // 1..=3：mtime = 2_000_000_000 - id，size = 1000 + id*10（由 fixture 决定）
        seed_assets(&lib1, "D:\\素材", 1, 3, None);
        let lib2 = lib_db(&dir.join("lib-2.db"));
        seed_assets(&lib2, "E:\\备份", 1, 1, None);
        let libs = vec![
            make_lib(1, "D:\\素材", &dir, lib1),
            make_lib(2, "E:\\备份", &dir, lib2),
        ];
        let app = make_app(&dir, c, libs);
        let s = ShelfStore::create(&app.reg, ShelfKind::Group, "参考", &ShelfOpts::default())
            .expect("建分组");
        let gids: Vec<i64> = (1..=3).map(|i| ids::gid(1, i)).collect();
        ShelfStore::add_items(&app.reg, s, &gids).expect("加成员");
        // 「最后已知」三列 + mtime（真实写入时机是打标签时顺手带回，这里手写）
        for i in 1..=3i64 {
            app.reg
                .execute(
                    "UPDATE shelf_items SET last_name = ?1, last_ext = 'psd', \
                        last_size = ?2, last_mtime = ?3 \
                      WHERE shelf_id = ?4 AND asset_gid = ?5",
                    params![
                        format!("p{i}.psd"),
                        1000 + i * 10,
                        2_000_000_000i64 - i,
                        s,
                        ids::gid(1, i)
                    ],
                )
                .expect("写最后已知");
        }
        (dir, app, s)
    }

    fn rows(c: &Connection, shelf_id: i64) -> Vec<ShelfItemRow> {
        crate::paging::page_by_seq(c, shelf_id, None, 100).expect("读成员")
    }

    /// `capture`：读出归属 + 最后已知的识别信息，且**只读**（不写库）。
    #[test]
    fn capture_reads_membership_and_identity() {
        let (dir, app, s) = setup("carry-capture");
        let carries = capture(&app.reg, &app, &[ids::gid(1, 2)]).unwrap();
        assert_eq!(carries.len(), 1);
        let ca = &carries[0];
        assert_eq!(ca.old_gid, ids::gid(1, 2));
        assert_eq!(ca.shelves, vec![s], "要能说出这张图当时在哪个 shelf 里");
        // 活着的行：取库里的现值（fixture 里 name = p2.psd / size = 1000+20）
        assert_eq!(ca.name, "p2.psd");
        assert_eq!(ca.size, 1020);
        assert_eq!(ca.mtime, 2_000_000_000 - 2);
        assert!(ca.from.ends_with("p2.psd"), "源路径要给出来：{}", ca.from);

        // 不在任何分类里的 gid 不产出 Carry（没有可搬的归属）
        assert!(capture(&app.reg, &app, &[ids::gid(2, 1)]).unwrap().is_empty());
        // 脏 gid 直接忽略
        assert!(capture(&app.reg, &app, &[0, -5]).unwrap().is_empty());

        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// **AC：rebind 在目标已有 new_gid 时不报错、不重复、`item_cnt` 正确。**
    #[test]
    fn rebind_is_idempotent_when_target_already_has_gid() {
        let (dir, app, s) = setup("carry-idem");
        let old = ids::gid(1, 1);
        let new = ids::gid(2, 1);
        // 目标 shelf 里**已经**有这条新 gid 了（用户既存了旧份又存了新份）
        ShelfStore::add_items(&app.reg, s, &[new]).unwrap();
        assert_eq!(ShelfStore::item_count(&app.reg, s).unwrap(), 4);
        let seq_of_new = rows(&app.reg, s)
            .into_iter()
            .find(|r| r.gid == new)
            .expect("新 gid 已在")
            .seq;

        let rep = rebind_gids(&app.reg, &app, &[(old, new)]).unwrap();
        assert_eq!(rep.rebound, 0);
        assert_eq!(rep.already, 1, "目标已有 → 计 already，不报错");
        assert_eq!(rep.shelves, 1);
        // 不重复：旧行被删 → 3 行（不是 4，也不是 5），且新 gid 只有一行
        assert_eq!(ShelfStore::item_count(&app.reg, s).unwrap(), 3);
        let now = rows(&app.reg, s);
        assert_eq!(now.iter().filter(|r| r.gid == new).count(), 1);
        assert!(now.iter().all(|r| r.gid != old), "旧行必须被删掉");
        assert_eq!(
            now.iter().find(|r| r.gid == new).unwrap().seq,
            seq_of_new,
            "目标已有那行的 seq 不许被改（先删后插的是**旧**行，不是它）"
        );
        // item_cnt 与行数一致（AC-D07）
        let row = ShelfStore::get(&app.reg, s).unwrap().unwrap();
        assert_eq!(row.item_cnt, ShelfStore::item_count(&app.reg, s).unwrap());

        // 再跑一次：旧行已经没了 → skipped，不是错误、也不许动任何行
        let again = rebind_gids(&app.reg, &app, &[(old, new)]).unwrap();
        assert_eq!(again.rebound, 0);
        assert_eq!(again.already, 0);
        assert_eq!(again.skipped, 1);
        assert_eq!(ShelfStore::item_count(&app.reg, s).unwrap(), 3);

        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// **AC：同一批 carries 里两个旧 gid 映到同一个新 gid 时不产生重复行。**
    #[test]
    fn two_old_gids_to_one_new_gid_makes_no_duplicate() {
        let (dir, app, s) = setup("carry-dup-target");
        let a = ids::gid(1, 1);
        let b = ids::gid(1, 2);
        let new = ids::gid(2, 1);
        let before_seq_a = rows(&app.reg, s).into_iter().find(|r| r.gid == a).unwrap().seq;

        let rep = rebind_gids(&app.reg, &app, &[(a, new), (b, new)]).unwrap();
        assert_eq!(rep.rebound, 1, "第一对搬成功");
        assert_eq!(rep.already, 1, "第二对撞上第一对刚写进去的那行");
        assert_eq!(rep.shelves, 1);

        let now = rows(&app.reg, s);
        assert_eq!(now.len(), 2, "3 行 - 2 个旧行 + 1 个新行 = 2 行");
        assert_eq!(
            now.iter().filter(|r| r.gid == new).count(),
            1,
            "同一个新 gid 不许出现两行"
        );
        // 保序：第一对沿用了 a 的号
        assert_eq!(now.iter().find(|r| r.gid == new).unwrap().seq, before_seq_a);
        assert_eq!(ShelfStore::get(&app.reg, s).unwrap().unwrap().item_cnt, 2);
        assert_eq!(ShelfStore::item_count(&app.reg, s).unwrap(), 2);

        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 移动的完整链路：`capture`（移动前）→ 真搬 + 重扫 → `rebind_moved`（移动后）。
    ///
    /// 顺带钉住施工图 §4.6.2 的验收口径：**旧库的标签里看不到它、新库的标签里看得到**
    /// —— 也就是"归属真的迁走了"，不是"旧的留一张灰卡、新的白纸一张"。
    #[test]
    fn move_then_rebind_migrates_membership_to_new_lib() {
        let dir = tmp_dir("carry-move");
        let a_root = dir.join("库A");
        let b_root = dir.join("库B");
        std::fs::create_dir_all(&a_root).unwrap();
        std::fs::create_dir_all(&b_root).unwrap();
        std::fs::write(a_root.join("图.png"), b"AAA").unwrap();

        let c = index_db(&dir);
        let mut lib1 = lib_db(&dir.join("lib-1.db"));
        let lib2 = lib_db(&dir.join("lib-2.db"));
        crate::scan::scan_one_dir(&mut lib1, &a_root.to_string_lossy()).unwrap();
        let libs = vec![
            make_lib(1, &a_root.to_string_lossy(), &dir, lib1),
            make_lib(2, &b_root.to_string_lossy(), &dir, lib2),
        ];
        let app = make_app(&dir, c, libs);
        let s = ShelfStore::create(&app.reg, ShelfKind::Tag, "客户稿", &ShelfOpts::default())
            .unwrap();
        let local = db::asset_id_by_path(
            app.lib_conn(1).unwrap(),
            &a_root.join("图.png").to_string_lossy(),
        )
        .unwrap()
        .expect("扫描后应该有这一行");
        let old = ids::gid(1, local);
        ShelfStore::add_items(&app.reg, s, &[old]).unwrap();

        // ① 移动前拍快照
        let carries = capture(&app.reg, &app, &[old]).unwrap();
        assert_eq!(carries.len(), 1);
        assert_eq!(carries[0].name, "图.png");

        // ② 真搬 + 重扫两个库（源库删行、目标库建新行 → gid 变了）
        let from = a_root.join("图.png");
        let to = b_root.join("图.png");
        drop(app);
        std::fs::rename(&from, &to).unwrap();
        let c = index_db(&dir);
        let mut lib1 = lib_db(&dir.join("lib-1.db"));
        let mut lib2 = lib_db(&dir.join("lib-2.db"));
        crate::scan::scan_one_dir(&mut lib1, &a_root.to_string_lossy()).unwrap();
        crate::scan::scan_one_dir(&mut lib2, &b_root.to_string_lossy()).unwrap();
        let new_local = db::asset_id_by_path(&lib2, &to.to_string_lossy())
            .unwrap()
            .expect("目标库要有这一行");
        let new = ids::gid(2, new_local);
        assert_ne!(old, new, "换库必然换 gid");
        let libs = vec![
            make_lib(1, &a_root.to_string_lossy(), &dir, lib1),
            make_lib(2, &b_root.to_string_lossy(), &dir, lib2),
        ];
        let app = make_app(&dir, c, libs);

        // ③ 迁移归属
        let pairs = vec![(
            from.to_string_lossy().to_string(),
            to.to_string_lossy().to_string(),
        )];
        let rep = rebind_moved(&app.reg, &app, &carries, &pairs).unwrap();
        assert_eq!(rep.rebound, 1, "{rep:?}");
        assert_eq!(rep.skipped, 0);
        assert_eq!(rep.shelves, 1);

        // 旧库看不到它（旧 gid 一行都不剩）、新库看得到（新 gid 有一行）
        let now = rows(&app.reg, s);
        assert_eq!(now.len(), 1, "归属是迁移不是复制：不许留占位");
        assert_eq!(now[0].gid, new);
        assert_eq!(ids::lib_of(now[0].gid), 2, "现在属于库 B");
        assert_eq!(now[0].seq, 1, "顺序保留");
        // 解析一遍：这张卡是 Live（新库里行在、missing = 0）
        let page = crate::shelf_resolve::resolve_page(&app.reg, &app, s, None, 10).unwrap();
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].state, crate::shelf_resolve::ItemState::Live);
        assert_eq!(ShelfStore::get(&app.reg, s).unwrap().unwrap().item_cnt, 1);

        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 复制：源行**不删**，副本新增一份归属（`copy_inherits_classification` 开）。
    /// 同一个源可以复制多次（第二次仍然各自新增一行，不许"因为同 gid 就跳过"）。
    #[test]
    fn copy_inherits_membership_without_removing_source() {
        let dir = tmp_dir("carry-copy");
        let a_root = dir.join("库A");
        std::fs::create_dir_all(&a_root).unwrap();
        std::fs::write(a_root.join("图.png"), b"AAA").unwrap();

        let c = index_db(&dir);
        let mut lib1 = lib_db(&dir.join("lib-1.db"));
        crate::scan::scan_one_dir(&mut lib1, &a_root.to_string_lossy()).unwrap();
        let libs = vec![make_lib(1, &a_root.to_string_lossy(), &dir, lib1)];
        let app = make_app(&dir, c, libs);
        let s = ShelfStore::create(&app.reg, ShelfKind::Tag, "客户稿", &ShelfOpts::default())
            .unwrap();
        let src = a_root.join("图.png");
        let local = db::asset_id_by_path(app.lib_conn(1).unwrap(), &src.to_string_lossy())
            .unwrap()
            .expect("扫描后应该有这一行");
        let old = ids::gid(1, local);
        ShelfStore::add_items(&app.reg, s, &[old]).unwrap();
        let carries = capture(&app.reg, &app, &[old]).unwrap();

        // 复制出第二份文件（同名加 (2)）→ 重扫 → 新 gid
        let copy = a_root.join("图 (2).png");
        std::fs::copy(&src, &copy).unwrap();
        let mut lib1 = lib_db(&dir.join("lib-1.db"));
        crate::scan::scan_one_dir(&mut lib1, &a_root.to_string_lossy()).unwrap();
        let new_local = db::asset_id_by_path(&lib1, &copy.to_string_lossy())
            .unwrap()
            .expect("副本要有自己的行");
        let new = ids::gid(1, new_local);
        drop(app);

        let c = index_db(&dir);
        let libs = vec![make_lib(1, &a_root.to_string_lossy(), &dir, lib1)];
        let app = make_app(&dir, c, libs);
        let pairs = vec![(
            src.to_string_lossy().to_string(),
            copy.to_string_lossy().to_string(),
        )];
        let rep = rebind_copy(&app.reg, &app, &carries, &pairs).unwrap();
        assert_eq!(rep.rebound, 1, "{rep:?}");

        let now = rows(&app.reg, s);
        assert_eq!(now.len(), 2, "源 + 副本各一行");
        assert_eq!(now.iter().filter(|r| r.gid == old).count(), 1, "源行不许删");
        assert_eq!(now.iter().filter(|r| r.gid == new).count(), 1);
        // 副本排在最后（seq 不许和源撞号）
        assert_eq!(now.last().unwrap().gid, new);
        assert_eq!(ShelfStore::get(&app.reg, s).unwrap().unwrap().item_cnt, 2);

        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `map_to_dst`：文件直配、目录按前缀展开、空源路径不许匹配任何东西。
    #[test]
    fn map_to_dst_handles_dirs_and_empty() {
        let pairs = vec![(
            "D:\\素材\\品牌".to_string(),
            "E:\\备份\\品牌".to_string(),
        )];
        assert_eq!(
            map_to_dst("D:\\素材\\品牌\\a.png", &pairs).as_deref(),
            Some("E:\\备份\\品牌\\a.png")
        );
        assert_eq!(map_to_dst("D:\\素材\\别处\\a.png", &pairs), None);
        assert_eq!(map_to_dst("", &pairs), None);
    }

    /// `ext_of`：有小写后缀、没后缀、多个点、超长（当没后缀）。
    #[test]
    fn ext_of_is_stable() {
        assert_eq!(ext_of("a.PSD"), "psd");
        assert_eq!(ext_of("noext"), "");
        assert_eq!(ext_of("a.b.c"), "c");
        assert_eq!(ext_of("a."), "");
        assert_eq!(ext_of(&format!("a.{}", "x".repeat(20))), "");
    }
}
