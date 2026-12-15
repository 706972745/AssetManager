//! 分类文件的**导出 / 导入 / 合并**（文件格式 `schema: 2`）。
//!
//! ## 为什么文件格式要换代（v1 → v2）
//!
//! 0.8 之前导出的"快照"清单（`schema` 不存在，靠 `app` + `kind: "snapshot"` 认）是以
//! **内容哈希**当身份的：条目里只有 `hash` / `name` / `size` / `path` / `lib`，
//! 一个 id 都不写。那套身份在 0.8 被推翻了（施工图 §3.2）：成员的身份是
//! `(shelf_id, asset_gid)`，哈希只作辅助索引 —— 因为**同内容的两份副本是两个成员**，
//! 按哈希认会把它们合并成一条（§3.2.1 的反例）。
//!
//! 所以 v2 的条目是 `{gid, hash, name, size}`：
//!
//! - `gid` 是**身份**（跨库直接写，0.8 没有 home lib 过滤）；
//! - `hash` / `name` / `size` 是"最后已知"，只用于占位卡显示与二次认回，**不作身份**。
//!
//! 文件里还有 `kind` 与 `name`（施工图 §7.2.2 那一行）：
//!
//! ```json
//! {"schema":2,"kind":"group","name":"参考","items":[{"gid":1,"hash":"ab…","name":"a.png","size":123}]}
//! ```
//!
//! `kind='rule'`（自动标签）没有成员行，导出前必须**先物化**（用
//! [`crate::shelf_rule::RuleQuery::page`] 取全量，上限 [`MATERIALIZE_CAP`]），
//! 并在文件里写 `"materialized": true` —— 导回去的是"导那一刻命中的那一批"，
//! 不是规则本身。这条要在界面上说清楚（规则是"活"的，清单是"定格"的）。
//!
//! ## 导入的合并策略（施工图 §3.3）
//!
//! - 按 `(kind, name)` **精确**匹配：命中就并入（成员取并集），颜色 / 规则 / 分组
//!   **以本地已有为准，不覆盖**（本地那份是用户现在正在用的配置）；
//! - 未命中 → 新建；
//! - 同 `kind` 同名但用户要"另存一份" → 自动改名 `参考 2`（冲突可见、可预期）；
//!   同名不同 `kind` 本来就是两个东西（收纳 vs 属性），不算冲突 —— 但 `tag` 与
//!   `rule` 共享名字空间（裁决 D2），所以那种情况也会走改名。
//! - 全程支持 **dry-run**：`ImportReport` 就是预览，不落库也能看清会新增多少 / 并入多少 / 改名成什么。
//!
//! ## zip 打包：0.8 不提供
//!
//! [`export_zip`] 直接返回 `None`：0.8 只做清单（JSON），不做"原图打成 zip"。
//! 前端据此隐藏该入口（`app/src/data/source.ts` 的 `shelfExportZip` 恒返回 null）。
//! 为什么不做：素材基本是已经压过的图片，deflate 几乎不省体积，却要把几百 MB
//! 重新过一遍 CPU；而且 zip32 的 4 GB / 6.5 万条上限会引出"分包"这套交互，
//! 本期不值得。需要原图时用户直接按 gid 在库里定位（`shelf_resolve` 给路径）。

use rusqlite::Connection;

use crate::shelf::{InsertOutcome, MemberInsert, ShelfKind, ShelfOpts, ShelfRow, ShelfStore};

/// 本模块认识的最高文件版本。**高版本一律拒绝**（宁可让人升级，也别把半个文件导进来）。
pub const FILE_SCHEMA: i64 = 2;

/// 规则型分类导出时最多物化多少条。
///
/// 为什么有上限：规则可以命中几十万张，`serde_json` 拼一个几百 MB 的字符串会先把
/// 内存吃光（施工图 §5.10 已经算过串行化成本）。20 万条 ≈ 十几 MB JSON，够用且可控。
pub const MATERIALIZE_CAP: usize = 200_000;

/// 物化时每批取多少条（keyset 分批，内存占用与命中数无关）。
const MATERIALIZE_BATCH: usize = 2_000;

/// 文件里的一条。字段名就是对外合同（前端 / 别版本软件都读它）。
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FileItem {
    /// 全局素材 id（身份）。0.8 没有"home lib 过滤"，跨库的 gid 直接写进来
    pub gid: i64,
    /// 内容哈希（32 位十六进制）。**只是辅助索引**，`None` 合法（规则物化的条目没有）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hash: Option<String>,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub size: i64,
}

/// 一个分类的导出文件（`schema: 2`）。
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ShelfFile {
    /// 格式版本。0.8 写 2；读的时候 `> 2` 直接拒绝
    pub schema: i64,
    /// 分类类型（`group` / `snap` / `tag` / `rule`）
    pub kind: String,
    pub name: String,
    /// 语义色键（`red` / `teal` …）。`None` = 主题默认色
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    /// `true` = 这份清单是**物化**出来的（源分类是 `kind='rule'`），导回去是定格的一批
    #[serde(default)]
    pub materialized: bool,
    /// 导出时间（unix 秒）。只给人看，不参与任何判定
    #[serde(default)]
    pub exported_at: i64,
    pub items: Vec<FileItem>,
}

impl ShelfFile {
    /// 解析导入文件。**宁严勿松**：宽进来一个坏文件，用户会以为"分类坏了"。
    pub fn parse(text: &str) -> Result<Self, String> {
        let v: ShelfFile =
            serde_json::from_str(text).map_err(|e| format!("这不是分类文件（解析失败：{e}）"))?;
        if v.schema > FILE_SCHEMA {
            return Err(format!(
                "这份分类文件是更新版本的软件导出的（schema {}），请先升级后再导入",
                v.schema
            ));
        }
        if v.schema < 2 {
            return Err(format!(
                "这份分类文件是 0.8 之前的格式（schema {}），0.8 不再兼容 —— \
                 旧快照按内容哈希认身份，与现在的「按素材 id 认身份」是两个模型",
                v.schema
            ));
        }
        if ShelfKind::parse(&v.kind).is_none() {
            return Err(format!("这份分类文件的类型不认识（kind = {}）", v.kind));
        }
        if v.name.trim().is_empty() {
            return Err("这份分类文件没有名字".into());
        }
        Ok(v)
    }
}

/// 一次导入的结果 —— **同时是 dry-run 的预览**。
///
/// 四个数字对应界面上那句"新增 N / 并入 M / 跳过 K"，改名时再多说一句"已存为 X"。
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportReport {
    /// 真正新写进成员表的条数
    pub inserted: usize,
    /// 本来就在这个分类里的条数（重复导入是幂等，不算错）
    pub existed: usize,
    /// 写不进去的条数（脏 gid：0 / 负数 / 库内 id 为 0 的编码）
    pub dropped: usize,
    /// 实际用上的名字。与文件里的 `name` 不同 = 发生了改名（冲突自动加 ` 2` / ` 3`…）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub renamed_to: Option<String>,
    /// 最终分类名（== 文件里的名字，或 `renamed_to`）。给界面拼提示用
    pub name: String,
    /// 落到了哪个分类上（dry-run 时是"将会落到"，新建时是 0）
    pub shelf_id: i64,
}

/* ------------------------------------------------------------------ 导出 */

/// 导出一个分类为 JSON 文本（`schema: 2`）。
///
/// 需要 `app` 而不只是 `c`：`kind='rule'` 的成员散在各库里，物化必须逐库查
/// （施工图 §4.1：规则走 `shelf_rule::RuleQuery`，不查 `shelf_items`）。
pub fn export_json(c: &Connection, app: &crate::App, shelf_id: i64) -> Result<String, String> {
    let row = ShelfStore::get(c, shelf_id)?
        .ok_or_else(|| format!("没有这个分类（#{shelf_id}），可能已被删除"))?;
    let materialized = row.kind == ShelfKind::Rule;
    let items = if materialized {
        materialize_rule(app, &row)?
    } else {
        members(c, shelf_id, MATERIALIZE_CAP)?
    };
    let file = ShelfFile {
        schema: FILE_SCHEMA,
        kind: row.kind.as_str().to_string(),
        name: row.name.clone(),
        color: row.color.clone(),
        materialized,
        exported_at: crate::db::now_ts(),
        items,
    };
    serde_json::to_string_pretty(&file).map_err(|e| format!("这份分类文件拼不出来：{e}"))
}

/// 读成员型分类的成员（按 `seq` 升序 = 用户看到的顺序）。
///
/// `hash` / `name` / `size` 一律取 `shelf_items` 上那份"最后已知"值：
/// 那正是占位卡要显示的东西，而且**不需要逐库点查**（20 万条也就是一次主键区间扫描）。
fn members(c: &Connection, shelf_id: i64, cap: usize) -> Result<Vec<FileItem>, String> {
    let mut st = c
        .prepare_cached(
            "SELECT asset_gid, hash, last_name, last_size FROM shelf_items \
              WHERE shelf_id = ?1 ORDER BY seq LIMIT ?2",
        )
        .map_err(|e| e.to_string())?;
    let rows = st
        .query_map(rusqlite::params![shelf_id, cap as i64], |r| {
            Ok(FileItem {
                gid: r.get(0)?,
                hash: r.get(1)?,
                name: r.get(2)?,
                size: r.get(3)?,
            })
        })
        .map_err(|e| e.to_string())?;
    let mut out: Vec<FileItem> = Vec::new();
    for r in rows {
        out.push(r.map_err(|e| e.to_string())?);
    }
    Ok(out)
}

/// 规则型分类 → 这一刻命中的那批素材（逐库 keyset 分页，总数封顶 [`MATERIALIZE_CAP`]）。
///
/// 顺序按各库的 `(mtime DESC, id DESC)` 拼起来（先库号小的库）：
/// 物化是"定格"，不承诺顺序与将来再打开时一致，但**同一份文件里的顺序必须稳定**
/// （否则 dry-run 预览与实际写入会对不上）。
fn materialize_rule(app: &crate::App, row: &ShelfRow) -> Result<Vec<FileItem>, String> {
    let Some(rule) = row.rule_json.as_deref().and_then(crate::reg::parse_rule) else {
        return Err(format!("「{}」没有可用的规则，导不出成员", row.name));
    };
    let mut out: Vec<FileItem> = Vec::new();
    if rule.is_empty() {
        return Ok(out);
    }
    for lib in &app.libs {
        let mut cursor: Option<(i64, i64)> = None;
        loop {
            let left = MATERIALIZE_CAP.saturating_sub(out.len());
            if left == 0 {
                break;
            }
            let want = left.min(MATERIALIZE_BATCH);
            let hits = crate::shelf_rule::RuleQuery::page(&lib.conn, &rule, cursor, want)?;
            if hits.is_empty() {
                break;
            }
            cursor = hits.last().map(|h| (h.mtime, h.id));
            let got = hits.len();
            for h in hits {
                out.push(FileItem {
                    // 规则命中集里没有 hash：算一遍要给每张图读一次字节（20 万次 IO），
                    // 而 hash 只是辅助索引 —— 留给 `shelf_recount` / `shelf_repair` 慢慢补。
                    gid: crate::ids::gid(lib.id, h.id),
                    hash: None,
                    name: h.name,
                    size: h.size,
                });
            }
            if got < want {
                break;
            }
        }
        if out.len() >= MATERIALIZE_CAP {
            break;
        }
    }
    Ok(out)
}

/// 0.8 **不提供** zip 打包（见模块头注释最后一段）。
///
/// 签名保留成 `Option<Vec<u8>>` 而不是删掉命令：前端已经有一处调用点
/// （`app/src/data/source.ts` 的 `shelfExportZip`），让它拿到 `None` 后把入口
/// 藏起来，比"命令不存在 → 运行时报错"干净。
pub fn export_zip(_c: &Connection, _shelf_id: i64) -> Option<Vec<u8>> {
    None
}

/* ------------------------------------------------------------------ 导入 */

/// 导入一个分类文件。`dry_run = true` 只算不写（预览）。
///
/// 合并口径见模块头注释（施工图 §3.3）。`app` 只在"要不要过滤库里没有的 gid"这点上
/// 起作用 —— 0.8 **不过滤**：`shelf_items` 里允许出现 `LibGone` 的成员（那正是占位卡
/// 的来源，施工图 §4.2.1），所以跨库 / 跨机器的 gid 直接写。
pub fn import_json(
    c: &Connection,
    _app: &crate::App,
    json: &str,
    dry_run: bool,
) -> Result<ImportReport, String> {
    let file = ShelfFile::parse(json)?;
    let kind = ShelfKind::parse(&file.kind).ok_or_else(|| "分类类型不认识".to_string())?;
    if kind == ShelfKind::Rule {
        // 规则型没有成员行，落不了库；把物化出来的那批导进来才有意义
        return Err(
            "这份文件是自动标签（rule）的清单：自动标签没有成员表，导不进来。\
             请先在来源那边把它「转成快照」（物化）再导出。"
                .to_string(),
        );
    }

    let existing = find_same(c, kind, &file.name)?;
    let (name, renamed_to) = match &existing {
        Some(_) => (file.name.clone(), None),
        None => {
            let free = free_name(c, kind, &file.name)?;
            let renamed = if free != file.name { Some(free.clone()) } else { None };
            (free, renamed)
        }
    };

    // 成员先按 gid 去重（同一份文件里重复一条是脏数据，不该变成两次"已存在"）
    let mut seen: std::collections::HashSet<i64> = std::collections::HashSet::new();
    let uniq: Vec<&FileItem> = file.items.iter().filter(|it| seen.insert(it.gid)).collect();
    let dropped = uniq.iter().filter(|it| !crate::ids::is_valid_gid(it.gid)).count();

    if dry_run {
        // 预览：现有成员算"已存在"，其余算"会新增"
        let (existed, will_add) = match &existing {
            Some(id) => {
                let mut have: std::collections::HashSet<i64> = std::collections::HashSet::new();
                for it in members(c, *id, MATERIALIZE_CAP)? {
                    have.insert(it.gid);
                }
                let dup = uniq
                    .iter()
                    .filter(|it| crate::ids::is_valid_gid(it.gid) && have.contains(&it.gid))
                    .count();
                (dup, uniq.len() - dropped - dup)
            }
            None => (0, uniq.len() - dropped),
        };
        return Ok(ImportReport {
            inserted: will_add,
            existed,
            dropped,
            renamed_to,
            name,
            shelf_id: existing.unwrap_or(0),
        });
    }

    // 真执行：没有就建（颜色用文件里的；分组 / 规则不搬 —— 本地配置优先）
    let shelf_id = match existing {
        Some(id) => id,
        None => ShelfStore::create(
            c,
            kind,
            &name,
            &ShelfOpts { color: file.color.clone(), ..Default::default() },
        )?,
    };
    let mut rows: Vec<MemberInsert> = Vec::with_capacity(uniq.len());
    for it in &uniq {
        if !crate::ids::is_valid_gid(it.gid) {
            continue;
        }
        // `seq: None` → 按文件里的先后顺序自动接在末尾（顺序只由 seq 决定，§3.4）。
        // `last_*` 用文件里的值填：导进来的成员多半是占位状态，没有名字就没法显示灰卡。
        rows.push(MemberInsert {
            gid: it.gid,
            hash: it.hash.clone(),
            seq: None,
            added_at: 0,
            last_name: it.name.clone(),
            last_ext: ext_of(&it.name),
            last_size: it.size,
            last_mtime: 0,
        });
    }
    let InsertOutcome { inserted, already } = ShelfStore::insert_items(c, shelf_id, &rows)?;
    Ok(ImportReport {
        inserted,
        existed: already,
        dropped,
        renamed_to,
        name,
        shelf_id,
    })
}

/// 文件后缀 → `last_ext` 的落库口径（不带点、小写）。
///
/// 与 `shelf_items.last_ext` 的既有取值一致；认不出来就给空串
/// （`last_ext` 只用于占位卡的徽标，空串 = 不显示徽标，不是错误）。
fn ext_of(name: &str) -> String {
    name.rsplit_once('.')
        .map(|(_, e)| e.to_lowercase())
        .filter(|e| e.len() <= 8 && e.chars().all(|c| c.is_ascii_alphanumeric()))
        .unwrap_or_default()
}

/// 找"同 `(kind, name)`"的已有分类。
///
/// 口径与 `ShelfStore::create` 的查重**故意不同**：这里比的是 `kind`（不是 `ns`），
/// 因为导入要回答的问题是"这份文件是不是同一个分类"，而 `tag` 与 `rule` 虽然共享
/// 名字空间，语义上是两种东西 —— 同名时交给下面的 [`free_name`] 改名，不合并。
fn find_same(c: &Connection, kind: ShelfKind, name: &str) -> Result<Option<i64>, String> {
    let r = c
        .query_row(
            "SELECT id FROM shelves WHERE kind = ?1 AND name = ?2",
            rusqlite::params![kind.as_str(), name],
            |r| r.get::<_, i64>(0),
        )
        .ok();
    Ok(r)
}

/// 找一个**当前没被占用**的名字：`参考` 占了就试 `参考 2` / `参考 3` …
///
/// 判据用 `ns`（数据库唯一索引的口径），所以"已有自动标签「参考」"时，
/// 导入一个手动标签「参考」也会改名 —— 与创建时的行为一致（裁决 D2）。
fn free_name(c: &Connection, kind: ShelfKind, want: &str) -> Result<String, String> {
    let taken = |n: &str| -> Result<bool, String> {
        let cnt: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM shelves WHERE ns = ?1 AND name = ?2",
                rusqlite::params![kind.ns(), n],
                |r| r.get(0),
            )
            .map_err(|e| e.to_string())?;
        Ok(cnt > 0)
    };
    if !taken(want)? {
        return Ok(want.to_string());
    }
    for n in 2..=999 {
        let cand = format!("{want} {n}");
        if !taken(&cand)? {
            return Ok(cand);
        }
    }
    Err(format!("「{want}」的改名候选都占满了（试到 {want} 999），请先清理同名分类"))
}

/* ------------------------------------------------------------------ 合并 */

/// 合并 / 交集 / 差集：任意 kind 的多个分类 → 一份**新的** `kind='snap'` 分类。
///
/// - `union`：并集（按"第一个分类的顺序 + 后续新出现的"排列）；
/// - `intersect`：交集（顺序按第一个分类）；
/// - `diff`：第一个减去其余所有（顺序按第一个分类）。
///
/// 输入可以是任意 kind（组合分组和标签在 0.8 里是同构的，施工图 §7.2.2）；
/// 规则型会先物化（上限 [`MATERIALIZE_CAP`]，各分类各算一次）。
///
/// 返回新分类 id。名字冲突时自动改名（`参考 2`），不做静默合并 —— 静默合并会让
/// 用户"点一下合并，结果旧分类变了"。
pub fn combine(
    c: &Connection,
    app: &crate::App,
    ids: &[i64],
    name: &str,
    mode: &str,
) -> Result<i64, String> {
    if ids.is_empty() {
        return Err("没有选中任何分类".to_string());
    }
    let mode = mode.trim().to_lowercase();
    if !matches!(mode.as_str(), "union" | "intersect" | "diff") {
        return Err(format!("不认识的合并方式：{mode}（只支持 union / intersect / diff）"));
    }
    let name = name.trim();
    if name.is_empty() {
        return Err("新分类的名字不能为空".to_string());
    }

    // 逐个取成员（保持各自 seq 顺序 —— 合并结果的顺序靠这个"可复现"）
    let mut lists: Vec<Vec<i64>> = Vec::with_capacity(ids.len());
    for id in ids {
        let row = ShelfStore::get(c, *id)?
            .ok_or_else(|| format!("没有这个分类（#{id}），可能已被删除"))?;
        let items = if row.kind == ShelfKind::Rule {
            materialize_rule(app, &row)?
        } else {
            members(c, *id, MATERIALIZE_CAP)?
        };
        lists.push(items.into_iter().map(|it| it.gid).collect());
    }

    let out: Vec<i64> = match mode.as_str() {
        "intersect" => {
            let mut keep: std::collections::HashSet<i64> =
                lists[0].iter().copied().collect();
            for l in &lists[1..] {
                let s: std::collections::HashSet<i64> = l.iter().copied().collect();
                keep.retain(|g| s.contains(g));
            }
            lists[0].iter().copied().filter(|g| keep.contains(g)).collect()
        }
        "diff" => {
            let mut drop: std::collections::HashSet<i64> = std::collections::HashSet::new();
            for l in &lists[1..] {
                drop.extend(l.iter().copied());
            }
            lists[0].iter().copied().filter(|g| !drop.contains(g)).collect()
        }
        _ => {
            let mut seen: std::collections::HashSet<i64> = std::collections::HashSet::new();
            let mut all: Vec<i64> = Vec::new();
            for l in &lists {
                for g in l {
                    if seen.insert(*g) {
                        all.push(*g);
                    }
                }
            }
            all
        }
    };

    let final_name = free_name(c, ShelfKind::Snap, name)?;
    let new_id = ShelfStore::create(c, ShelfKind::Snap, &final_name, &ShelfOpts::default())?;
    let rows: Vec<MemberInsert> = out
        .iter()
        .filter(|g| crate::ids::is_valid_gid(**g))
        .map(|g| MemberInsert { gid: *g, ..Default::default() })
        .collect();
    ShelfStore::insert_items(c, new_id, &rows)?;
    Ok(new_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shelf::fixture::*;

    /// 造一个"两库"的应用：库 1 有 5 张、库 2 有 3 张。
    fn two_libs(tag: &str) -> (std::path::PathBuf, crate::App, i64, i64) {
        let dir = tmp_dir(tag);
        let reg = reg_db(&dir);
        let lib1 = lib_db(&dir.join("lib-1.db"));
        let a = seed_assets(&lib1, "D:\\素材\\A", 1, 5, None);
        let lib2 = lib_db(&dir.join("lib-2.db"));
        let b = seed_assets(&lib2, "D:\\素材\\B", 1, 3, None);
        let app = make_app(
            &dir,
            reg,
            vec![
                make_lib(1, "D:\\素材\\A", &dir, lib1),
                make_lib(2, "D:\\素材\\B", &dir, lib2),
            ],
        );
        let g1 = a.len() as i64;
        let g2 = b.len() as i64;
        (dir, app, g1, g2)
    }

    /// 导出 → 解析：schema / kind / name / items 必须一行不差（含占位用的 last_*）。
    #[test]
    fn export_roundtrips_through_parse() {
        let (dir, app, _, _) = two_libs("io-export");
        let c = app.shelf_db();
        let s = ShelfStore::create(c, ShelfKind::Group, "参考", &ShelfOpts::default()).unwrap();
        let gids = vec![crate::ids::gid(1, 1), crate::ids::gid(2, 2), crate::ids::gid(9, 7)];
        ShelfStore::add_items(c, s, &gids).unwrap();

        let text = export_json(c, &app, s).unwrap();
        let f = ShelfFile::parse(&text).unwrap();
        assert_eq!(f.schema, FILE_SCHEMA);
        assert_eq!(f.kind, "group");
        assert_eq!(f.name, "参考");
        assert!(!f.materialized);
        assert_eq!(f.items.len(), 3);
        // gid 跨库原样写（0.8 没有 home lib 过滤）
        assert_eq!(f.items[0].gid, crate::ids::gid(1, 1));
        assert_eq!(f.items[2].gid, crate::ids::gid(9, 7));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// **dry-run 不落库**：同一份文件预览两次，第二次的数字必须和第一次一模一样。
    #[test]
    fn dry_run_writes_nothing_and_is_stable() {
        let (dir, app, _, _) = two_libs("io-dry");
        let c = app.shelf_db();
        let s = ShelfStore::create(c, ShelfKind::Snap, "书签", &ShelfOpts::default()).unwrap();
        ShelfStore::add_items(c, s, &[crate::ids::gid(1, 1), crate::ids::gid(1, 2)]).unwrap();
        let text = export_json(c, &app, s).unwrap();

        // 删掉原分类，再预览导入：会新建，4 条里 2 条脏（gid 0）不算
        ShelfStore::delete(c, s, None).unwrap();
        let r1 = import_json(c, &app, &text, true).unwrap();
        assert_eq!((r1.inserted, r1.existed), (2, 0));
        let r2 = import_json(c, &app, &text, true).unwrap();
        assert_eq!(r1, r2, "预览必须幂等");
        assert_eq!(ShelfStore::list(c, Some(ShelfKind::Snap)).unwrap().len(), 0, "dry-run 不许建分类");

        // 真执行：建出来 + 2 条
        let r3 = import_json(c, &app, &text, false).unwrap();
        assert_eq!((r3.inserted, r3.existed), (2, 0));
        assert_eq!(ShelfStore::list(c, Some(ShelfKind::Snap)).unwrap().len(), 1);

        // 再来一次：全部"已存在"（幂等）
        let r4 = import_json(c, &app, &text, false).unwrap();
        assert_eq!((r4.inserted, r4.existed), (0, 2));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 同 `(kind, name)` **并入**（成员取并集）；名字被**别的 kind 占了同一个命名空间**时才改名。
    ///
    /// 两条口径都要盖住，因为它们回答的是不同的问题：
    /// - 同一份文件导两次 → 幂等（并进去，不新建第二个「参考」）；
    /// - 分组「参考」已经在、现在要导一个**标签**「参考」→ 本来允许（§3.3），
    ///   但如果标签命名空间里已经有一个「参考」（比如自动标签），就只能改名 `参考 2`。
    #[test]
    fn same_kind_merges_and_ns_conflict_renames() {
        let (dir, app, _, _) = two_libs("io-rename");
        let c = app.shelf_db();
        let s = ShelfStore::create(c, ShelfKind::Group, "参考", &ShelfOpts::default()).unwrap();
        ShelfStore::add_items(c, s, &[crate::ids::gid(1, 1)]).unwrap();
        let text = export_json(c, &app, s).unwrap();

        // ① 同一份文件再导一次：并入，不新建、不改名
        let r1 = import_json(c, &app, &text, false).unwrap();
        assert_eq!(r1.name, "参考");
        assert_eq!(r1.renamed_to, None);
        assert_eq!((r1.inserted, r1.existed), (0, 1), "重复导入必须幂等");
        assert_eq!(r1.shelf_id, s, "要落到已有那一行上");

        // ② 同名同 kind 但成员不同：还是并入（不新建副本）
        let mut f = ShelfFile::parse(&text).unwrap();
        f.items = vec![FileItem { gid: crate::ids::gid(2, 1), hash: None, name: "q.psd".into(), size: 7 }];
        let other = serde_json::to_string(&f).unwrap();
        let r2 = import_json(c, &app, &other, false).unwrap();
        assert_eq!((r2.name.as_str(), r2.inserted), ("参考", 1), "新成员要并进去");
        assert_eq!(ShelfStore::item_count(c, s).unwrap(), 2);

        // ③ 同名不同 kind（group vs tag）本来允许；但标签命名空间已被 rule 占着 → 改名
        ShelfStore::create(
            c,
            ShelfKind::Rule,
            "参考",
            &ShelfOpts {
                rule: Some(crate::reg::AutoRule { ext: vec!["psd".into()], ..Default::default() }),
                ..Default::default()
            },
        )
        .unwrap();
        let mut t = f.clone();
        t.kind = "tag".into();
        let r3 = import_json(c, &app, &serde_json::to_string(&t).unwrap(), false).unwrap();
        assert_eq!(r3.name, "参考 2", "命名空间冲突必须改名，不许静默合并");
        assert_eq!(r3.renamed_to.as_deref(), Some("参考 2"));

        // ④ 预览（dry-run）也要如实报改名，但一行都不写
        let mut t2 = f.clone();
        t2.kind = "tag".into();
        let before = ShelfStore::list(c, None).unwrap().len();
        let pv = import_json(c, &app, &serde_json::to_string(&t2).unwrap(), true).unwrap();
        // 上一份已经把「参考 2」占了 → 这次预览必须预告「参考 3」，且一行都不写
        assert_eq!(pv.name, "参考 3");
        assert_eq!(ShelfStore::list(c, None).unwrap().len(), before, "dry-run 不许建分类");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 同名不同 kind 是两个东西：分组「参考」与标签「参考」都要能存在。
    #[test]
    fn same_name_different_kind_coexists() {
        let (dir, app, _, _) = two_libs("io-kind");
        let c = app.shelf_db();
        let g = ShelfStore::create(c, ShelfKind::Group, "参考", &ShelfOpts::default()).unwrap();
        ShelfStore::add_items(c, g, &[crate::ids::gid(1, 1)]).unwrap();
        let mut f = ShelfFile::parse(&export_json(c, &app, g).unwrap()).unwrap();
        f.kind = "tag".into();
        let r = import_json(c, &app, &serde_json::to_string(&f).unwrap(), false).unwrap();
        assert_eq!(r.name, "参考", "不同 kind 不该被改名");
        assert_eq!(r.renamed_to, None);
        assert_eq!(ShelfStore::list(c, None).unwrap().len(), 2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 合并三态：并集去重、交集、差集（跨库 gid 也要对）。
    #[test]
    fn combine_union_intersect_diff() {
        let (dir, app, _, _) = two_libs("io-combine");
        let c = app.shelf_db();
        let a = ShelfStore::create(c, ShelfKind::Group, "A", &ShelfOpts::default()).unwrap();
        ShelfStore::add_items(
            c,
            a,
            &[crate::ids::gid(1, 1), crate::ids::gid(1, 2), crate::ids::gid(2, 1)],
        )
        .unwrap();
        let b = ShelfStore::create(c, ShelfKind::Tag, "B", &ShelfOpts::default()).unwrap();
        ShelfStore::add_items(c, b, &[crate::ids::gid(1, 2), crate::ids::gid(2, 1)]).unwrap();

        let u = combine(c, &app, &[a, b], "并", "union").unwrap();
        assert_eq!(ShelfStore::item_count(c, u).unwrap(), 3, "并集要按 gid 去重");
        let i = combine(c, &app, &[a, b], "交", "intersect").unwrap();
        assert_eq!(ShelfStore::item_count(c, i).unwrap(), 2);
        let d = combine(c, &app, &[a, b], "差", "diff").unwrap();
        assert_eq!(ShelfStore::item_count(c, d).unwrap(), 1);
        // 结果一律是 snap（输入可以是任意 kind，施工图 §7.2.2）
        for id in [u, i, d] {
            assert_eq!(ShelfStore::get(c, id).unwrap().unwrap().kind, ShelfKind::Snap);
        }
        // 看不到的方式 → 明确报错，不是返回 0
        assert!(combine(c, &app, &[a, b], "x", "minus").is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 规则型导出前必须物化，并在文件里写 `materialized: true`。
    #[test]
    fn rule_export_materializes_and_flags_it() {
        let (dir, app, _, _) = two_libs("io-rule");
        let c = app.shelf_db();
        let rule = crate::reg::AutoRule {
            ext: vec!["psd".into()],
            ..Default::default()
        };
        let r = ShelfStore::create(
            c,
            ShelfKind::Rule,
            "全部 psd",
            &ShelfOpts { rule: Some(rule), ..Default::default() },
        )
        .unwrap();

        let f = ShelfFile::parse(&export_json(c, &app, r).unwrap()).unwrap();
        assert!(f.materialized, "规则型导出必须标 materialized");
        assert_eq!(f.items.len(), 8, "两库共 8 张 psd");
        // 物化条目不带 hash（那要逐张读字节），gid 必须是跨库的
        assert!(f.items.iter().all(|it| it.hash.is_none()));
        assert!(f.items.iter().any(|it| crate::ids::lib_of(it.gid) == 2));

        // 把规则清单再导回去 → 明确拒绝（rule 没有成员表）
        let text = export_json(c, &app, r).unwrap();
        let e = import_json(c, &app, &text, true).unwrap_err();
        assert!(e.contains("自动标签"), "{e}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 高版本 / 0.8 之前的旧格式 → 人话拒绝（不许"半导"）。
    #[test]
    fn parse_rejects_old_and_future_schema() {
        let old = r#"{"schema":1,"kind":"snap","name":"x","items":[]}"#;
        assert!(ShelfFile::parse(old).is_err());
        let fut = r#"{"schema":99,"kind":"snap","name":"x","items":[]}"#;
        let e = ShelfFile::parse(fut).unwrap_err();
        assert!(e.contains("schema 99"), "{e}");
        let bad_kind = r#"{"schema":2,"kind":"folder","name":"x","items":[]}"#;
        assert!(ShelfFile::parse(bad_kind).is_err());
        // 0.8 之前的"快照文件"根本没有 schema 字段 → 反序列化就失败（缺字段）
        assert!(ShelfFile::parse(r#"{"kind":"snapshot","name":"x","items":[]}"#).is_err());
    }

    /// zip 在 0.8 明确不提供：恒 None（前端据此隐藏入口）。
    #[test]
    fn export_zip_is_unavailable() {
        let (dir, app, _, _) = two_libs("io-zip");
        let c = app.shelf_db();
        let s = ShelfStore::create(c, ShelfKind::Snap, "z", &ShelfOpts::default()).unwrap();
        assert!(export_zip(c, s).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 脏 gid（0 / 负数）要计入 `dropped`，不能写进成员表。
    #[test]
    fn invalid_gids_are_dropped_not_written() {
        let (dir, app, _, _) = two_libs("io-drop");
        let c = app.shelf_db();
        let f = ShelfFile {
            schema: FILE_SCHEMA,
            kind: "snap".into(),
            name: "脏".into(),
            color: None,
            materialized: false,
            exported_at: 0,
            items: vec![
                FileItem { gid: 0, hash: None, name: "a".into(), size: 0 },
                FileItem { gid: crate::ids::gid(1, 1), hash: None, name: "b.psd".into(), size: 3 },
            ],
        };
        let r = import_json(c, &app, &serde_json::to_string(&f).unwrap(), false).unwrap();
        assert_eq!((r.inserted, r.dropped), (1, 1));
        assert_eq!(ShelfStore::item_count(c, r.shelf_id).unwrap(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
