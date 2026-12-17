//! 分类统一模型（0.8）：`shelves` / `shelf_items` / `shelf_groups` 三张表 + 存储层。
//!
//! # 这一层只管什么
//!
//! - **全局一份**：三张表都住在注册库 `index.db`（`App::reg`），`lib.db` 里一行分类都不留。
//!   理由见施工图 §3.1：分类是"我在软件里怎么整理我的图"，软件的工作集横跨所有库，
//!   切库不该换一套标签。
//! - **身份是 gid 不是 hash**：同内容的两个副本（`D:\客户稿\logo.psd` 与
//!   `E:\备份\logo.psd`）必须能分别打标签。hash 只做**非唯一**辅助索引，用来在
//!   gid 失效（改名 / 搬库 / 重扫换 id）时把成员行认回来（施工图 §3.2）。
//! - **四种 kind 一个表**：`group` / `snap` / `tag` 三者成员落在 `shelf_items`；
//!   `rule`（自动标签）**一条成员行都没有**，查询时按规则现算（施工图 §3.5）。
//!
//! # 三条已裁决的口径（照做，不要各写一套）
//!
//! - **D1**：`item_cnt` 恒等于 `shelf_items` 的行数（可被单测断言 `COUNT(*) == item_cnt`），
//!   所以 `rule` 的 `item_cnt` 恒 0；规则的命中数写在 `rule_cnt`，由
//!   [`crate::shelf_rule::RuleQuery::refresh_counts`] 维护。`live_cnt` 只对
//!   `group` / `snap` / `tag` 有意义。
//! - **D2**：`tag` 与 `rule` 共享一个名字空间（生成列 `ns`，两者都是 `'tag'`），
//!   `UNIQUE(ns, name)` 拒绝同名；`group` / `snap` 各自独立命名空间，
//!   所以"参考"仍可同时是一个分组和一个标签。
//! - **D3**：不引入独立维护连接。本模块只提供**能分批跑**的原语，
//!   全局锁的持有者是调用方（见 [`crate::shelf_recount`]）。
//!
//! # 连接从哪来
//!
//! 本模块（以及所有 `shelf*` 新模块）**不自己开连接**：所有 pragma（WAL、
//! `foreign_keys=ON`、`busy_timeout`、`temp_store=MEMORY`）由 [`crate::db::open_raw`] /
//! [`crate::db::open`] 统一设好，注册库走 `reg::open` → `db::open_raw` 同一条入口。
//! 自己 `Connection::open` 出来的连接 `foreign_keys` 是**关**的，`ON DELETE CASCADE`
//! 会静默失效 —— 那是这套 schema 里最贵的一种错。

use std::path::Path;

use rusqlite::{params, Connection, OptionalExtension};

use crate::db::{self, Res};
use crate::reg::AutoRule;

fn e2s<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

/// 一条 `IN (...)` 最多绑多少条。
///
/// 取 500（施工图 §5.5.2 的分块口径）：既不是"每行一次 prepare"，也留足余量避开
/// 旧版 SQLite 的 `SQLITE_MAX_VARIABLE_NUMBER = 999`（3.32 起默认 32766，但不能硬依赖）。
pub const ID_CHUNK: usize = 500;

/// 这个 `seq` 在该 shelf 内是否已被占用（走 `idx_shelf_items_seq` 的唯一索引，O(log n)）。
fn seq_used(c: &Connection, shelf_id: i64, seq: i64) -> Res<bool> {
    let hit: Option<i64> = c
        .query_row(
            "SELECT 1 FROM shelf_items WHERE shelf_id = ?1 AND seq = ?2",
            params![shelf_id, seq],
            |r| r.get(0),
        )
        .optional()
        .map_err(e2s)?;
    Ok(hit.is_some())
}

/// 分类数据的三张表 + 全部索引（逐字照抄施工图 §3.1 的分类部分）。
///
/// 全部 `IF NOT EXISTS`：本模块只做**加法**，幂等执行，与注册库里的旧表
/// （`tags` / `tag_groups` / `snapshots` / `snapshot_items` / `collections` / `collection_assets`）
/// **并存**，不删不改。旧表的删除点是后续批次的唯一一处切断。
pub const SCHEMA: &str = r#"
/* ---------- 分类：标签分组（只装标签的容器） ---------- */
/* 为什么这张表**不**并进 shelves：
   shelves 的核心不变量是「每个 shelf 都能解析出自己的成员」。
   标签分组没有成员（它装的是别的 shelf），一旦塞进同一张表，
   解析函数就要为它开一个特例分支，且 "item_cnt / live_cnt" 对它无意义，
   kind 枚举也被迫多一个值（owner 定的枚举是四种）。容器和成员集合是两种东西。 */
CREATE TABLE IF NOT EXISTS shelf_groups (
  id         INTEGER PRIMARY KEY,
  name       TEXT NOT NULL,
  color      TEXT,                          -- 语义色键（red / teal …），不存 #RRGGBB
  sort       INTEGER NOT NULL DEFAULT 0,
  created_at INTEGER NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS ux_shelf_groups_name ON shelf_groups(name);

/* ---------- 分类：shelves 本体 ---------- */
CREATE TABLE IF NOT EXISTS shelves (
  id         INTEGER PRIMARY KEY,
  /* 四种 kind：
       group = 分组（用户挑出来的一批，收进侧栏）
       snap  = 快照（一批"书签"，语义上更接近"以后要回来找"）
       tag   = 手动标签（属性，一张图可以有很多个）
       rule  = 自动标签（属性，但成员**不物化**，查询时按规则现算）
     group / snap / tag 三者成员都落在 shelf_items；rule 一条成员行都没有。 */
  kind       TEXT NOT NULL CHECK (kind IN ('group','snap','tag','rule')),
  name       TEXT NOT NULL,
  color      TEXT,                          -- 语义色键；group/snap 也可用（侧栏着色）
  /* 所属"标签分组"。只对 tag / rule 有意义；group / snap 恒 NULL。
     为什么放在 shelves 而不是另开一张 (shelf_id, group_id) 关联表：
       一个 shelf 只能在一个组里（现状 tag_groups 也是 1:N 不是 M:N），
       加关联表只多一次 JOIN 和一处可能不一致的冗余。 */
  grp        INTEGER REFERENCES shelf_groups(id) ON DELETE SET NULL,
  /* 自动规则的 JSON（对齐 reg::AutoRule 字段，见 3.5）。kind='rule' 时非空，其余必须 NULL。 */
  rule_json  TEXT,
  sort       INTEGER NOT NULL DEFAULT 0,    -- 侧栏排序
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL,
  /* 物化计数：shelf_items 的行数（**含占位**）。写入时增量维护，从不用 COUNT(*) 现算。 */
  item_cnt   INTEGER NOT NULL DEFAULT 0,
  /* 缓存计数：上次对账时"还活着"的张数。值为 NULL 的语义是"脏，下次打开时重算"。
     **纪律：live_cnt 只对 group/snap/tag 有意义**（它们有 shelf_items 行）。 */
  live_cnt   INTEGER,
  /* 【裁决 D1，2026-12-13】规则的命中数单独一列，不挤占 item_cnt / live_cnt。
     item_cnt 的语义永远是"shelf_items 行数"（可被单测断言 COUNT(*)==item_cnt），
     rule 没有行 → item_cnt 恒 0；命中数写在这里，由 shelf_rule::refresh_counts 维护，
     cnt_at 记录它的采样时间。非 rule 行必须为 NULL（下面的 CHECK 保证）。 */
  rule_cnt   INTEGER,
  cnt_at     INTEGER NOT NULL DEFAULT 0,    -- live_cnt / rule_cnt 的采样时间（用于判断是否过期）
  /* 命名空间：tag 与 rule 在 UI 上同处一棵标签树，必须共享一个名字空间（见 3.3 与裁决 D2）。 */
  ns         TEXT GENERATED ALWAYS AS (CASE WHEN kind IN ('tag','rule') THEN 'tag' ELSE kind END) VIRTUAL,
  /* 只有 rule 有规则；只有 tag/rule 才可能落在标签分组里。 */
  CHECK ((kind = 'rule') = (rule_json IS NOT NULL AND TRIM(rule_json) <> '' AND TRIM(rule_json) <> '{}')),   -- 修正 G3：AutoRule 带 serde(default)，`{}` 能通过"非空"但 is_empty()==true，会建出永不命中的规则标签
  CHECK (grp IS NULL OR kind IN ('tag','rule')),
  CHECK (kind = 'rule' OR rule_cnt IS NULL)                                                                   -- 修正 D1：非 rule 不许有命中数
);
/* 名字唯一性口径（全表统一，见 3.3；修正 D2）：
   **按命名空间**唯一 —— tag 与 rule 同一个名字空间（否则标签树里会出现两行叫「客户稿」、
   一个手动一个规则，用户无法分辨，且 `tag:<名字>` 形的板读哪一个是二义的）。
   group / snap 各自独立命名空间，所以「参考」仍可同时是一个分组和一个标签（3.3 原意）。 */
CREATE UNIQUE INDEX IF NOT EXISTS ux_shelves_ns_name ON shelves(ns, name);
/* 侧栏列表：按 kind 分组、按 sort 排、名字 NOCASE 兜底。这两列都在索引里，
   侧栏一次取全部 shelf 是纯索引扫描，不碰 shelf_items。 */
CREATE INDEX IF NOT EXISTS idx_shelves_kind_sort ON shelves(kind, sort, name COLLATE NOCASE);
CREATE INDEX IF NOT EXISTS idx_shelves_grp ON shelves(grp) WHERE grp IS NOT NULL;

/* ---------- 分类：shelves 成员 ---------- */
CREATE TABLE IF NOT EXISTS shelf_items (
  shelf_id  INTEGER NOT NULL REFERENCES shelves(id) ON DELETE CASCADE,
  /* 身份 = 全局素材 id。**不是 hash**。理由见 3.2。 */
  asset_gid INTEGER NOT NULL,
  /* 内容哈希（32 位十六进制，与 hashes::hex 一致）。**只是辅助索引，永不作身份**。
     什么时候写：见 3.2.2。NULL 是合法状态。 */
  hash      TEXT,
  /* 顺序。见 3.4 与 added_at 的分工。 */
  seq       INTEGER NOT NULL,
  added_at  INTEGER NOT NULL,
  /* 占位显示用的"最后已知"值（**修正 B4**）。LibGone / RowGone 时 assets 行已不可读
     （库被删 / 行被删），全局库里必须有地方存过这张图的名字与大小，否则灰卡只剩
     "原属 D:\素材\2023（已移除）"而没有文件名/大小/后缀徽标，与 §4.2.1 的承诺冲突。
     现状的 snapshot_items 恰恰反范式存了 name/size/w/h/path/lib（db.rs:135-143）——
     本方案换主键时不能把它们一起丢掉。
     写入时机与 hash 完全相同（3.2.3 的存在性过滤顺手带回，零额外查询）。
     **纪律：这三列（+ 下面的 `last_mtime`）只是显示缓存，永不参与"这张图还在不在"的判定**；
     它们唯一的参与方式是 9.2 R10 的**兜底认回**：没有 hash 时按 `(name, size, mtime)`
     三者全等且候选唯一才 rebind（裁决 D4：所以 mtime 也必须落库，否则这条兜底是个空壳）。 */
  last_name TEXT    NOT NULL DEFAULT '',
  last_ext  TEXT    NOT NULL DEFAULT '',
  last_size INTEGER NOT NULL DEFAULT 0,
  /* 【裁决 D4，2026-12-14】`last_size` 的孪生列。R10 的三元组兜底要 `(name,size,mtime)`
     三者全等，少了 mtime 就只能对"改过大小"的图瞎猜 —— 而 `hash_x` 为 NULL 的行很常见
     （扫描不全算 hash），这条兜底不能是空的。老库靠 `ensure_schema` 里的
     `ensure_column` 补列（`CREATE TABLE IF NOT EXISTS` 不会给已存在的表加列）。 */
  last_mtime INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (shelf_id, asset_gid)
) WITHOUT ROWID;

/* 反查：这张素材在哪些 shelf 里（详情面板 / 右键"加入分组"回显）。
   也是 rebind 的入口（UPDATE ... WHERE asset_gid = ?）。 */
CREATE INDEX IF NOT EXISTS idx_shelf_items_gid  ON shelf_items(asset_gid);
/* 分页与顺序：keyset 走 (shelf_id, seq)。
   WITHOUT ROWID 表的二级索引会自动带上主键列，所以这条索引物理上是
   (shelf_id, seq, asset_gid) —— 分页查询是**覆盖索引**，不用回表。
   **修正 G2：必须是 UNIQUE。** keyset 分页的正确性前提就是 (shelf_id, seq) 无重复；
   建成普通索引等于把这个前提交给应用层自觉。同一棵 B-tree 零额外成本，却把
   "发号逻辑写错"从"分页偶发漏项"降级为"插入直接报错"。 */
CREATE UNIQUE INDEX IF NOT EXISTS idx_shelf_items_seq ON shelf_items(shelf_id, seq);
/* 认回来用：掉链时按内容找（只用一条 SQL，不扫全表）。 */
CREATE INDEX IF NOT EXISTS idx_shelf_items_hash ON shelf_items(hash) WHERE hash IS NOT NULL;
/* repair 任务找"还有多少行没 hash"：只索引 NULL 那部分行，体积接近 0。 */
CREATE INDEX IF NOT EXISTS idx_shelf_items_nohash ON shelf_items(shelf_id) WHERE hash IS NULL;
"#;

/// 建表（幂等）。**不自己开连接**：调用方给的是已经带好 pragma 的 `index.db` 连接。
///
/// `PRAGMA foreign_keys=ON` 由 [`crate::db::open_inner`] 统一设置（见施工图附录 C 事实 19），
/// 本函数不再重复开 —— 在事务里改 `foreign_keys` 是无效的，写了反而给人"已设好"的错觉。
pub fn ensure_schema(c: &Connection) -> Res<()> {
    c.execute_batch(SCHEMA).map_err(e2s)?;
    /* 0.8 的 `shelf_items` 是先于 `last_mtime` 落地的：手上那库的表已经建出来了，
       `CREATE TABLE IF NOT EXISTS` 对它一个字段都不会加。补列必须显式做，否则
       所有读 `last_mtime` 的语句会在启动后第一次翻分类时炸 `no such column`。 */
    ensure_column(c, "shelf_items", "last_mtime", "last_mtime INTEGER NOT NULL DEFAULT 0")
}

/// 给**已存在**的表补一列（幂等）。
///
/// 三条纪律（与 `reg::add_col` 同口径）：
/// - **只加不改**：不加约束、不重建表、不搬数据；
/// - **必带默认值**：老行落进去就是"没有这个值"，读路径不许因为一列新数据变成脏值；
/// - **表不存在就什么也不做**：建表是 `SCHEMA` 的事，这里不去猜表结构。
pub fn ensure_column(c: &Connection, table: &str, col: &str, ddl: &str) -> Res<()> {
    let mut st = c
        .prepare(&format!("PRAGMA table_info({table})"))
        .map_err(e2s)?;
    let cols: Vec<String> = st
        .query_map([], |r| r.get::<_, String>(1))
        .map_err(e2s)?
        .filter_map(|x| x.ok())
        .collect();
    drop(st);
    if cols.is_empty() {
        // 表还不存在：交给 `SCHEMA`（它一定会带这一列）
        return Ok(());
    }
    if cols.iter().any(|x| x == col) {
        return Ok(());
    }
    c.execute(&format!("ALTER TABLE {table} ADD COLUMN {ddl}"), [])
        .map_err(e2s)?;
    Ok(())
}

/// 这张表在库里存在吗。
///
/// 用途：0.8 的**可选表**（`lib_tombstones` 库墓碑表）要等到切断批次才建；在那之前
/// 清空/清理逻辑必须"有就一起处理、没有就当 0 行"，而不是让整条命令报
/// `no such table`。判定走 `sqlite_master` 主键点查，成本可忽略。
pub fn has_table(c: &Connection, name: &str) -> Res<bool> {
    let n: i64 = c
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
            params![name],
            |r| r.get(0),
        )
        .map_err(e2s)?;
    Ok(n > 0)
}

/// 在**一个事务**里跑一段写逻辑；调用方已经在事务里时**就地执行**（不嵌套 BEGIN）。
///
/// 为什么需要它：`shelf` 的每个写原语（`insert_items` / `remove_items`）都必须自己保证
/// 「行与 `item_cnt` 同一个事务」；但它们又会被 `carry::rebind` / `shelf_recount::repair`
/// 这类"整批一个事务"的调用方复用。SQLite 不支持嵌套 `BEGIN`（会报
/// `cannot start a transaction within a transaction`），所以这里用
/// [`Connection::is_autocommit`] 判断：已经在事务里就顺着调用方的事务写。
pub fn with_tx<T>(c: &Connection, f: impl FnOnce(&Connection) -> Res<T>) -> Res<T> {
    if c.is_autocommit() {
        let tx = c.unchecked_transaction().map_err(e2s)?;
        let out = f(&tx)?;
        tx.commit().map_err(e2s)?;
        Ok(out)
    } else {
        f(c)
    }
}

/// 四种分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ShelfKind {
    /// 分组：用户挑出来的一批，收进侧栏
    Group,
    /// 快照：一批"书签"
    Snap,
    /// 手动标签：属性，一张图可以有很多个
    Tag,
    /// 自动标签：成员不物化，查询时按规则现算
    Rule,
}

impl ShelfKind {
    /// 落库的字面量（`CHECK (kind IN (...))` 的取值）。
    pub fn as_str(self) -> &'static str {
        match self {
            ShelfKind::Group => "group",
            ShelfKind::Snap => "snap",
            ShelfKind::Tag => "tag",
            ShelfKind::Rule => "rule",
        }
    }

    /// 字符串 → kind（脏值返回 `None`，不 panic：库是外部可编辑的）。
    pub fn parse(s: &str) -> Option<ShelfKind> {
        match s {
            "group" => Some(ShelfKind::Group),
            "snap" => Some(ShelfKind::Snap),
            "tag" => Some(ShelfKind::Tag),
            "rule" => Some(ShelfKind::Rule),
            _ => None,
        }
    }

    /// 名字空间（**D2**）：`tag` 与 `rule` 共享 `"tag"`，`group` / `snap` 各自一份。
    ///
    /// 必须与 DDL 里生成列 `ns` 的表达式**逐字一致**，否则查重（应用层）和唯一索引
    /// （数据库层）会给出两套结论 —— 那种不一致最难查。
    pub fn ns(self) -> &'static str {
        match self {
            ShelfKind::Group => "group",
            ShelfKind::Snap => "snap",
            ShelfKind::Tag | ShelfKind::Rule => "tag",
        }
    }

    /// 成员是否落在 `shelf_items`（`rule` 没有成员行）。
    pub fn has_items(self) -> bool {
        !matches!(self, ShelfKind::Rule)
    }

    /// 能否落在标签分组里（`grp` 只对 tag / rule 有意义）。
    pub fn in_group(self) -> bool {
        matches!(self, ShelfKind::Tag | ShelfKind::Rule)
    }

    /// 侧栏里"张数"该读哪一列（**D1**：rule 读 `rule_cnt`，其余读 `live_cnt`）。
    pub fn count_column(self) -> &'static str {
        if self.has_items() {
            "live_cnt"
        } else {
            "rule_cnt"
        }
    }
}

/// `shelves` 的一行（含三个计数列，侧栏一条 SQL 就能全取出来）。
///
/// `Serialize`（0.8 W4 加）：[`AddReport`] 要把"加完之后的那一行"直接交给前端，
/// 少一层手工搬运就少一处字段漂移；字段名按 camelCase（与其余 DTO 一致）。
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ShelfRow {
    pub id: i64,
    pub kind: ShelfKind,
    pub name: String,
    pub color: Option<String>,
    pub grp: Option<i64>,
    pub rule_json: Option<String>,
    pub sort: i64,
    pub created_at: i64,
    pub updated_at: i64,
    /// 成员行数（含占位）。`rule` 恒 0（D1）。
    pub item_cnt: i64,
    /// 上次对账时还活着的张数；`None` = 脏，下次打开重算。
    pub live_cnt: Option<i64>,
    /// 规则命中数；只有 `rule` 有值（D1）。
    pub rule_cnt: Option<i64>,
    /// `live_cnt` / `rule_cnt` 的采样时间。
    pub cnt_at: i64,
}

impl ShelfRow {
    /// `live_cnt` 是不是**当前状态**的答案（唯一判据，别处不许各写一遍）。
    ///
    /// 判据：`item_cnt > 0 && cnt_at == 0` ⇒ 这个分类**一次都没对过账**，那个 `live_cnt`
    /// 是 [`ShelfStore::create`] 建库那一刻写的精确 0（当时确实没有成员）。现在已经有成员了，
    /// 它不再是答案 —— 必须当未知（`None`），否则侧栏显示 0、头部反过来说"3 项缺失"，
    /// 而网格里躺着 3 张彩色缩略图（**AM081-510**，用户机器上就有一行
    /// `item_cnt=3, live_cnt=0, rule_cnt=NULL, cnt_at=0`）。
    ///
    /// `item_cnt == 0` 时那个 0 仍然精确（新建空分类必须继续显示 0，见 `ac_d07` 的断言）。
    fn live_is_answer(&self) -> bool {
        self.live_cnt.is_some() && !(self.item_cnt > 0 && self.cnt_at == 0)
    }

    /// 侧栏该显示的张数（**D1** 的唯一分支处）：`rule` 读 `rule_cnt`，其余读 `live_cnt`。
    ///
    /// 三种 kind 的显示分支必须写在同一个地方，不许三处各写一遍。
    pub fn shown_count(&self) -> Option<i64> {
        if self.kind.has_items() {
            if self.live_is_answer() {
                self.live_cnt
            } else {
                None
            }
        } else {
            self.rule_cnt
        }
    }

    /// "其中 K 项缺失"。规则没有占位概念，所以恒 `None`（**不许**算成负数）。
    ///
    /// 计数未知（`live_is_answer() == false`）时同样 `None`：拿 `item_cnt - live_cnt` 的
    /// 算术去猜缺失数，正是 AM081-510 里"3 项 · 其中 3 项缺失"的来源。
    pub fn missing_count(&self) -> Option<i64> {
        if !self.kind.has_items() {
            return None;
        }
        if !self.live_is_answer() {
            return None;
        }
        self.live_cnt.map(|live| (self.item_cnt - live).max(0))
    }
}

/// 新建分类时可选的字段（默认值全给好，调用方只写关心的那几个）。
#[derive(Debug, Clone, Default)]
pub struct ShelfOpts {
    /// 语义色键（`red` / `teal` …），不存 `#RRGGBB`
    pub color: Option<String>,
    /// 所属标签分组（只对 tag / rule 有效）
    pub grp: Option<i64>,
    /// 侧栏排序
    pub sort: i64,
    /// 自动规则（只对 rule 有效，且必须非空）
    pub rule: Option<AutoRule>,
}

/// 成员行（`shelf_items` 的一行，`shelf_resolve` 分页时用）。
#[derive(Debug, Clone, PartialEq)]
pub struct ShelfItemRow {
    pub gid: i64,
    pub hash: Option<String>,
    pub seq: i64,
    pub added_at: i64,
    pub last_name: String,
    pub last_ext: String,
    pub last_size: i64,
    /// 最后已知的 mtime（**裁决 D4**）。只给 R10 的 `(name,size,mtime)` 兜底认回用。
    pub last_mtime: i64,
}

/// 一行"完整成员"：多带一个 `shelf_id`（反查某张图在哪些分类里，见
/// [`ShelfStore::members_of_gid`]）。
///
/// 为什么不复用 [`ShelfItemRow`]：那个结构是**分页**用的，天生在"某一个 shelf"里，
/// 冗余存 `shelf_id` 会让 `page_by_seq` 的返回值和入参打架（改一个 shelf_id 就能
/// 造出一行"自称属于别处"的数据）。搬归属（`carry`）走这条独立结构，语义更干净。
#[derive(Debug, Clone, PartialEq)]
pub struct ShelfMember {
    pub shelf_id: i64,
    pub gid: i64,
    pub hash: Option<String>,
    pub seq: i64,
    pub added_at: i64,
    pub last_name: String,
    pub last_ext: String,
    pub last_size: i64,
    pub last_mtime: i64,
}

impl From<ShelfItemRow> for MemberInsert {
    fn from(r: ShelfItemRow) -> Self {
        Self {
            gid: r.gid,
            hash: r.hash,
            seq: Some(r.seq),
            added_at: r.added_at,
            last_name: r.last_name,
            last_ext: r.last_ext,
            last_size: r.last_size,
            last_mtime: r.last_mtime,
        }
    }
}

impl From<ShelfMember> for MemberInsert {
    fn from(m: ShelfMember) -> Self {
        Self {
            gid: m.gid,
            hash: m.hash,
            seq: Some(m.seq),
            added_at: m.added_at,
            last_name: m.last_name,
            last_ext: m.last_ext,
            last_size: m.last_size,
            last_mtime: m.last_mtime,
        }
    }
}

/// 一行准备写进 `shelf_items` 的成员（[`ShelfStore::insert_items`] 的入参）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MemberInsert {
    pub gid: i64,
    /// 内容哈希（hex）。**只是辅助索引**，NULL 合法
    pub hash: Option<String>,
    /// `Some(n)` = 沿用这个号（搬归属 / 恢复备份）；`None` = 自动发号（`MAX(seq)+1`）
    pub seq: Option<i64>,
    /// `0` = 用当前时间
    pub added_at: i64,
    pub last_name: String,
    pub last_ext: String,
    pub last_size: i64,
    pub last_mtime: i64,
}

/// 一次批量写入的结果。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct InsertOutcome {
    /// 真正新增的行数
    pub inserted: usize,
    /// 已经是成员的（主键冲突 → 静默跳过，**不覆盖**已有行的 `added_at`）
    pub already: usize,
}

/// 这个分类在 `board_items` 里可能落过的**板 key**（AM081-530）。
///
/// 0.8 的板一律用 `shelf:<id>`；更早的版本按旧模型 id / 名字建 key：
/// · `group` → `coll:<id>`；`snap` → `snap:<id>`；`tag` → `tag:<名字>`（旧标签板按名字建 key）。
///
/// 只返回**这个分类自己**能对应的 key，**不要**横扫全部 `tag:` / `snap:` / `coll:` ——
/// 那会误删别的板的摆位。`rule` 没有成员行，只有 `shelf:<id>` 这一项。
/// [`board_keys_of`] 的对外薄壳（AM-0023 / DEF-22-2）：`main.rs::am_shelf_delete`
/// 删前要把该分类对应板 key 的板表行快照进撤销步，需要拿同一套板 key 口径 ——
/// 对外只给这一个函数，`board_keys_of` 本体保持 crate 内。
pub fn board_keys(c: &Connection, shelf_id: i64) -> Res<Vec<String>> {
    board_keys_of(c, shelf_id)
}

pub(crate) fn board_keys_of(c: &Connection, shelf_id: i64) -> Res<Vec<String>> {
    let mut keys = vec![format!("shelf:{shelf_id}")];
    let row: Option<(String, String)> = c
        .query_row(
            "SELECT kind, name FROM shelves WHERE id = ?1",
            params![shelf_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(e2s)?;
    if let Some((kind, name)) = row {
        match ShelfKind::parse(&kind) {
            Some(ShelfKind::Group) => keys.push(format!("coll:{shelf_id}")),
            Some(ShelfKind::Snap) => keys.push(format!("snap:{shelf_id}")),
            Some(ShelfKind::Tag) => keys.push(format!("tag:{name}")),
            Some(ShelfKind::Rule) | None => {}
        }
    }
    Ok(keys)
}

/// `shelves` 的存储层（无状态：每个方法第一个参数就是连接）。
///
/// 为什么不是"持有连接的 struct"：0.8 沿用 `Mutex<App>` 单锁模型（裁决 D3），
/// 引入第二个长期持有的连接就要把 `foreign_keys` / temp table / `busy_timeout`
/// 那套初始化纪律复制一遍，代价远大于收益。连接由调用方从 `App` 里借出来。
pub struct ShelfStore;

impl ShelfStore {
    /// 侧栏列表：一条 SQL 取全部（纯索引扫描 `idx_shelves_kind_sort`，不碰 `shelf_items`）。
    ///
    /// `kind = None` 取全部四种；`Some(k)` 只取一种。**不做**按 `added_at` 排序 ——
    /// 顺序只认 `(sort, name NOCASE)`，见施工图 §3.4 的纪律。
    pub fn list(c: &Connection, kind: Option<ShelfKind>) -> Res<Vec<ShelfRow>> {
        let sql = match kind {
            Some(_) => {
                "SELECT id, kind, name, color, grp, rule_json, sort, created_at, updated_at, \
                        item_cnt, live_cnt, rule_cnt, cnt_at \
                   FROM shelves WHERE kind = ?1 ORDER BY kind, sort, name COLLATE NOCASE"
            }
            None => {
                "SELECT id, kind, name, color, grp, rule_json, sort, created_at, updated_at, \
                        item_cnt, live_cnt, rule_cnt, cnt_at \
                   FROM shelves ORDER BY kind, sort, name COLLATE NOCASE"
            }
        };
        let mut st = c.prepare(sql).map_err(e2s)?;
        let mut out: Vec<ShelfRow> = Vec::new();
        if let Some(k) = kind {
            let mut rows = st.query([k.as_str()]).map_err(e2s)?;
            while let Some(r) = rows.next().map_err(e2s)? {
                out.push(row_from(r).map_err(e2s)?);
            }
        } else {
            let mut rows = st.query([]).map_err(e2s)?;
            while let Some(r) = rows.next().map_err(e2s)? {
                out.push(row_from(r).map_err(e2s)?);
            }
        }
        Ok(out)
    }

    /// 取一行（不存在给 `None`，不是错误 —— "被别的窗口删掉了"是正常并发）。
    pub fn get(c: &Connection, id: i64) -> Res<Option<ShelfRow>> {
        let r = c
            .query_row(
                "SELECT id, kind, name, color, grp, rule_json, sort, created_at, updated_at, \
                        item_cnt, live_cnt, rule_cnt, cnt_at \
                   FROM shelves WHERE id = ?1",
                params![id],
                row_from,
            )
            .optional()
            .map_err(e2s)?;
        Ok(r)
    }

    /// 建一个新分类，返回新 id。
    ///
    /// 三条硬约束（都对应一条验收项）：
    /// 1. **查重不许静默合并**（施工图 §9.2 R5）：同 `(ns, name)` 已存在时返回明确错误，
    ///    文案里带"已有「X」（含 N 项）"，让用户选"用它"还是"另起一个名字"。
    ///    `ns` 口径与 DDL 的生成列一致 → tag 与 rule 同名**必然失败**（**D2**）。
    /// 2. `rule` 必须有非空规则（`{}` 也算空，见 `AutoRule::is_empty`）。
    /// 3. 非 `rule` 不许带规则；`grp` 只对 tag / rule 有效。
    pub fn create(c: &Connection, kind: ShelfKind, name: &str, opts: &ShelfOpts) -> Res<i64> {
        let name = name.trim();
        if name.is_empty() {
            return Err("分类名不能为空".to_string());
        }
        let rule_json = rule_json_for_create(kind, opts)?;
        if opts.grp.is_some() && !kind.in_group() {
            return Err(format!(
                "只有标签能放进标签分组，{} 不支持分组",
                kind.as_str()
            ));
        }
        if let Some(grp) = opts.grp {
            let exists: i64 = c
                .query_row(
                    "SELECT COUNT(*) FROM shelf_groups WHERE id = ?1",
                    params![grp],
                    |r| r.get(0),
                )
                .map_err(e2s)?;
            if exists == 0 {
                return Err(format!("这个标签分组已经不存在了（#{grp}）"));
            }
        }
        reject_duplicate(c, kind, name)?;

        let ts = db::now_ts();
        // live_cnt：新建的空分类"活着 0 张"是精确值，不是未知；rule 没有这个概念 → NULL。
        let live_cnt: Option<i64> = if kind.has_items() { Some(0) } else { None };
        c.execute(
            "INSERT INTO shelves
               (kind, name, color, grp, rule_json, sort, created_at, updated_at,
                item_cnt, live_cnt, rule_cnt, cnt_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7, 0, ?8, NULL, 0)",
            params![
                kind.as_str(),
                name,
                opts.color.as_deref(),
                opts.grp,
                rule_json,
                opts.sort,
                ts,
                live_cnt,
            ],
        )
        .map_err(e2s)?;
        Ok(c.last_insert_rowid())
    }

    /// 改名。查重口径与 [`Self::create`] 完全一致（同 `ns` 内不许重名，自己除外）。
    pub fn rename(c: &Connection, id: i64, name: &str) -> Res<()> {
        let name = name.trim();
        if name.is_empty() {
            return Err("分类名不能为空".to_string());
        }
        let row = Self::get(c, id)?.ok_or_else(|| format!("没有这个分类（#{id}）"))?;
        reject_duplicate_except(c, row.kind, name, Some(id))?;
        c.execute(
            "UPDATE shelves SET name = ?1, updated_at = ?2 WHERE id = ?3",
            params![name, db::now_ts(), id],
        )
        .map_err(e2s)?;
        Ok(())
    }

    /// 删一个分类。
    ///
    /// `backup = Some(path)` 时先把这一行（含成员）写成 JSON 存档，再删 —— 破坏性动作
    /// 一律"先留一份"（施工图 §9.2 R12 的撤销基础）。成员行由
    /// `shelf_items.shelf_id ... ON DELETE CASCADE` 带走（附录 C 事实 8：FK 前提已满足）。
    pub fn delete(c: &Connection, id: i64, backup: Option<&Path>) -> Res<()> {
        let row = Self::get(c, id)?.ok_or_else(|| format!("没有这个分类（#{id}）"))?;
        if let Some(path) = backup {
            write_backup(c, &row, path)?;
        }
        c.execute("DELETE FROM shelves WHERE id = ?1", params![id])
            .map_err(e2s)?;
        Ok(())
    }

    /// 复制一个分类（"从分组创建快照"的底座，施工图 §4.4）。
    ///
    /// 两条容易写错的地方：
    /// 1. **`seq` 必须重新发号**（`1..n`），不许原样写回 —— 备份/导入数据里可能出现
    ///    重复 `seq`，原样复制会把"分页漏项"一起复制过去（施工图 §5.4 防御性要求）。
    /// 2. 规则的分类**没有成员行**：源是 rule 而目标是成员型时，新分类是空的（反过来同理）。
    ///    这比"尽量搬点东西过去"更诚实 —— 规则命中集不是用户挑的那一批。
    pub fn copy(c: &Connection, src: i64, dst_kind: ShelfKind, name: &str) -> Res<i64> {
        let s = Self::get(c, src)?.ok_or_else(|| format!("没有这个分类（#{src}）"))?;
        let opts = ShelfOpts {
            color: s.color.clone(),
            // grp 只对 tag/rule 有意义，跨 kind 复制时不许把非法组合带过去
            grp: if dst_kind.in_group() { s.grp } else { None },
            sort: s.sort,
            rule: if dst_kind.has_items() {
                None
            } else {
                // 目标要规则：源必须是规则型，否则没有可复制的规则
                let r = s
                    .rule_json
                    .as_deref()
                    .and_then(crate::reg::parse_rule)
                    .ok_or_else(|| {
                        format!(
                            "「{}」不是自动标签（没有规则），不能复制成自动标签",
                            s.name
                        )
                    })?;
                Some(r)
            },
        };
        let new_id = Self::create(c, dst_kind, name, &opts)?;
        if !s.kind.has_items() || !dst_kind.has_items() {
            // rule ↔ 成员型：没有可搬的成员行（rule 本来就没有行）
            return Ok(new_id);
        }

        let tx = c.unchecked_transaction().map_err(e2s)?;
        let mut n: i64 = 0;
        {
            let mut st = tx
                .prepare(
                    "SELECT asset_gid, hash, added_at, last_name, last_ext, last_size, last_mtime \
                       FROM shelf_items WHERE shelf_id = ?1 ORDER BY seq",
                )
                .map_err(e2s)?;
            let mut rows = st.query(params![src]).map_err(e2s)?;
            let mut ins = tx
                .prepare_cached(
                    "INSERT OR IGNORE INTO shelf_items
                       (shelf_id, asset_gid, hash, seq, added_at,
                        last_name, last_ext, last_size, last_mtime)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                )
                .map_err(e2s)?;
            while let Some(r) = rows.next().map_err(e2s)? {
                let gid: i64 = r.get(0).map_err(e2s)?;
                let hash: Option<String> = r.get(1).map_err(e2s)?;
                let added_at: i64 = r.get(2).map_err(e2s)?;
                let last_name: String = r.get(3).map_err(e2s)?;
                let last_ext: String = r.get(4).map_err(e2s)?;
                let last_size: i64 = r.get(5).map_err(e2s)?;
                let last_mtime: i64 = r.get(6).map_err(e2s)?;
                // seq 重新发号：1, 2, 3 …（与源顺序一致，但不复用源的号）
                n += ins
                    .execute(params![
                        new_id,
                        gid,
                        hash,
                        n + 1,
                        added_at,
                        last_name,
                        last_ext,
                        last_size,
                        last_mtime
                    ])
                    .map_err(e2s)? as i64;
            }
        }
        tx.execute(
            "UPDATE shelves SET item_cnt = ?1, live_cnt = NULL, cnt_at = 0 WHERE id = ?2",
            params![n, new_id],
        )
        .map_err(e2s)?;
        tx.commit().map_err(e2s)?;
        Ok(new_id)
    }

    /// 设色（`None` = 清掉，回到主题默认色）。
    pub fn set_color(c: &Connection, id: i64, color: Option<&str>) -> Res<()> {
        let n = c
            .execute(
                "UPDATE shelves SET color = ?1, updated_at = ?2 WHERE id = ?3",
                params![color, db::now_ts(), id],
            )
            .map_err(e2s)?;
        if n == 0 {
            return Err(format!("没有这个分类（#{id}）"));
        }
        Ok(())
    }

    /// 挪进 / 移出标签分组。`grp = None` 是"移出"。只有 tag / rule 支持。
    pub fn set_group(c: &Connection, id: i64, grp: Option<i64>) -> Res<()> {
        let row = Self::get(c, id)?.ok_or_else(|| format!("没有这个分类（#{id}）"))?;
        if grp.is_some() && !row.kind.in_group() {
            return Err(format!(
                "只有标签能放进标签分组，{} 不支持分组",
                row.kind.as_str()
            ));
        }
        if let Some(g) = grp {
            let exists: i64 = c
                .query_row(
                    "SELECT COUNT(*) FROM shelf_groups WHERE id = ?1",
                    params![g],
                    |r| r.get(0),
                )
                .map_err(e2s)?;
            if exists == 0 {
                return Err(format!("这个标签分组已经不存在了（#{g}）"));
            }
        }
        c.execute(
            "UPDATE shelves SET grp = ?1, updated_at = ?2 WHERE id = ?3",
            params![grp, db::now_ts(), id],
        )
        .map_err(e2s)?;
        Ok(())
    }

    /// 读规则（非规则型 / 脏 JSON 都给 `None`）。
    pub fn get_rule(c: &Connection, id: i64) -> Res<Option<AutoRule>> {
        let row = Self::get(c, id)?.ok_or_else(|| format!("没有这个分类（#{id}）"))?;
        Ok(row
            .rule_json
            .as_deref()
            .and_then(crate::reg::parse_rule))
    }

    /// 写规则。**拒绝空规则** —— 否则 `{}` 会绕过 DDL 里 `<> '{}'` 的意图
    /// （`AutoRule` 带 `serde(default)`，`{}` 能反序列化成功但 `is_empty() == true`，
    /// 那就等于建了一个永远命中 0 张的自动标签，用户看不懂）。
    ///
    /// 写完把 `rule_cnt` 置 NULL（= 脏），由 `shelf_rule::refresh_counts` 重新采样。
    pub fn set_rule(c: &Connection, id: i64, rule: &AutoRule) -> Res<()> {
        let row = Self::get(c, id)?.ok_or_else(|| format!("没有这个分类（#{id}）"))?;
        if row.kind != ShelfKind::Rule {
            return Err("只有自动标签（rule）才能设规则；请在标签里改用「自动标签」".to_string());
        }
        if rule.is_empty() {
            return Err("自动标签的规则不能为空：至少要有一个条件（目录 / 后缀 / 类型 / 大小 / 像素）".to_string());
        }
        let json = serde_json::to_string(rule).map_err(e2s)?;
        c.execute(
            "UPDATE shelves SET rule_json = ?1, rule_cnt = NULL, cnt_at = 0, updated_at = ?2 \
              WHERE id = ?3",
            params![json, db::now_ts(), id],
        )
        .map_err(e2s)?;
        Ok(())
    }

    /// 加成员（**`shelf_items` 的唯一写入入口**，`seq` 发号 + `item_cnt` 增量维护都在这里）。
    ///
    /// 发号方式照施工图 §3.4：每批一次 `MAX(seq)`（走 `idx_shelf_items_seq`，O(log n)），
    /// 然后**内存自增**，不是每行查一次。重复 gid 由主键检查静默跳过，
    /// 被跳过的号就空着 —— keyset 分页允许空洞，但**不许**重号（唯一索引会把重号变成插入报错）。
    ///
    /// 返回真正新增的行数。`item_cnt` 只在事务内按实际新增数递增（施工图 §9.2 R13）。
    ///
    /// 实现只有一句"转成 [`MemberInsert`] 交给 [`Self::insert_items`]"：0.8 W3 起
    /// 搬归属（`carry`）、恢复备份（`shelf_reset`）、对账修复（`shelf_recount`）都走
    /// 同一条写入路径，`COUNT(*) == item_cnt`（AC-D07）才不会因为多一条手写 INSERT 而失效。
    pub fn add_items(c: &Connection, shelf_id: i64, gids: &[i64]) -> Res<usize> {
        let items: Vec<MemberInsert> = gids
            .iter()
            // 脏 gid（0 / 负数 / 库内 id 为 0 的编码）不许进库：它查不到任何行，
            // 只会变成一张"原因不明"的灰卡。过滤放在这里，`insert_items` 里还会再挡一次。
            .filter(|g| crate::ids::is_valid_gid(**g))
            .map(|g| MemberInsert {
                gid: *g,
                hash: None,
                seq: None,
                added_at: 0,
                last_name: String::new(),
                last_ext: String::new(),
                last_size: 0,
                last_mtime: 0,
            })
            .collect();
        Ok(Self::insert_items(c, shelf_id, &items)?.inserted)
    }

    /// 批量写成员（**唯一写入路径**：行与 `item_cnt` 永远在同一个事务里）。
    ///
    /// 与 [`Self::add_items`] 的差别只有一处：这里可以**带全每一列**（hash / seq /
    /// `last_*` / `last_mtime`），所以搬归属和恢复备份也能复用同一条路径。
    ///
    /// 三条不变量：
    /// 1. **`seq` 冲突不报错**：`Some(seq)` 且该号已被占 → 改发 `MAX(seq)+1`
    ///    （旧号可能是从别处搬来的，宁可换号也不许撞 `idx_shelf_items_seq`）；
    /// 2. **主键冲突不覆盖**：`(shelf_id, asset_gid)` 已存在 → 计入 `already`，
    ///    保留目标那行原来的 `added_at`（用户的"加入时间"比这次操作更重要）；
    /// 3. **`item_cnt` 一次只写一条 UPDATE**（按实际新增数），不是每行一次。
    pub fn insert_items(
        c: &Connection,
        shelf_id: i64,
        items: &[MemberInsert],
    ) -> Res<InsertOutcome> {
        let row = Self::get(c, shelf_id)?.ok_or_else(|| format!("没有这个分类（#{shelf_id}）"))?;
        if !row.kind.has_items() {
            return Err(format!(
                "「{}」是自动标签，不接受手工成员（它的成员由规则现算）",
                row.name
            ));
        }
        let mut out = InsertOutcome::default();
        if items.is_empty() {
            return Ok(out);
        }
        with_tx(c, |c| {
            let ts = db::now_ts();
            let mut next: i64 = c
                .query_row(
                    "SELECT COALESCE(MAX(seq), 0) FROM shelf_items WHERE shelf_id = ?1",
                    params![shelf_id],
                    |r| r.get(0),
                )
                .map_err(e2s)?;
            {
                let mut ins = c
                    .prepare_cached(
                        "INSERT INTO shelf_items
                           (shelf_id, asset_gid, hash, seq, added_at,
                            last_name, last_ext, last_size, last_mtime)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                    )
                    .map_err(e2s)?;
                for it in items {
                    if !crate::ids::is_valid_gid(it.gid) {
                        continue;
                    }
                    let present: Option<i64> = c
                        .query_row(
                            "SELECT 1 FROM shelf_items WHERE shelf_id = ?1 AND asset_gid = ?2",
                            params![shelf_id, it.gid],
                            |r| r.get(0),
                        )
                        .optional()
                        .map_err(e2s)?;
                    if present.is_some() {
                        out.already += 1;
                        continue;
                    }
                    let seq = match it.seq {
                        // 指定了号且这个号还空着 → 沿用（顺序不变是搬归属的核心承诺）
                        Some(s) if s > 0 && !seq_used(c, shelf_id, s)? => s,
                        _ => next + 1,
                    };
                    ins.execute(params![
                        shelf_id,
                        it.gid,
                        it.hash.as_deref(),
                        seq,
                        if it.added_at > 0 { it.added_at } else { ts },
                        it.last_name.as_str(),
                        it.last_ext.as_str(),
                        it.last_size,
                        it.last_mtime,
                    ])
                    .map_err(e2s)?;
                    if seq > next {
                        next = seq;
                    }
                    out.inserted += 1;
                }
            }
            if out.inserted > 0 {
                /* 这里**不改** `live_cnt` / `cnt_at`：已经有 4 条既有断言
                   （`ac_d07` / `shelf_groups.rs:416` / `shelf_resolve.rs:566` / `:679`）
                   明确要求"加成员后 `live_cnt` 仍是建库时的 Some(0)"。
                   加成员后的显示正确性由 `ShelfRow::live_is_answer()` 的
                   `item_cnt > 0 && cnt_at == 0` 判据兜住（读侧，见该方法的注释），
                   再由 App 的 `recountShelf()` 在加完后立即重算收敛成真数。
                   TODO(AM081-510b)：要把脏值也写进列（与 `remove_items` 完全同形），
                   必须先拿到"改这 4 条断言"的裁决 —— 那 4 条断言的正是本缺陷的旧行为。 */
                c.execute(
                    "UPDATE shelves SET item_cnt = item_cnt + ?1, updated_at = ?2 WHERE id = ?3",
                    params![out.inserted as i64, ts, shelf_id],
                )
                .map_err(e2s)?;
            }
            Ok(())
        })?;
        Ok(out)
    }

    /// 删成员（**删除的唯一入口**：行与 `item_cnt` 同步递减）。
    ///
    /// `gids` 分块走 `IN (...)`（每块 [`ID_CHUNK`] 条，见施工图 §5.5.2：几百条一次
    /// 比逐条 prepare 便宜，又不至于撞 SQLite 的变量上限）。返回真正删掉的行数。
    pub fn remove_items(c: &Connection, shelf_id: i64, gids: &[i64]) -> Res<usize> {
        if gids.is_empty() {
            return Ok(0);
        }
        let mut removed = 0usize;
        with_tx(c, |c| {
            /* 该分类自己对应的板 key（`shelf:<id>` + 旧形态）。表可能不存在
               （只有分类三表的极简库 / 老库），此时没有摆位可清。 */
            let board_keys = if has_table(c, "board_items")? {
                board_keys_of(c, shelf_id)?
            } else {
                Vec::new()
            };
            for chunk in gids.chunks(ID_CHUNK) {
                let ph = vec!["?"; chunk.len()].join(",");
                let sql = format!(
                    "DELETE FROM shelf_items WHERE shelf_id = ?1 AND asset_gid IN ({ph})"
                );
                let mut bind: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(chunk.len() + 1);
                bind.push(&shelf_id);
                for g in chunk {
                    bind.push(g);
                }
                let n = c
                    .execute(&sql, rusqlite::params_from_iter(bind))
                    .map_err(e2s)?;
                removed += n;
                /* AM081-530②：成员关系没了，它在这块板上的布局记忆也一起清掉 ——
                   留着就是一条既不在板上、也不在成员表里的孤儿行。只清本分类的板 key。 */
                if !board_keys.is_empty() {
                    let bsql = format!("DELETE FROM board_items WHERE board = ?1 AND gid IN ({ph})");
                    for key in &board_keys {
                        let mut bbind: Vec<&dyn rusqlite::ToSql> =
                            Vec::with_capacity(chunk.len() + 1);
                        bbind.push(key);
                        for g in chunk {
                            bbind.push(g);
                        }
                        c.execute(&bsql, rusqlite::params_from_iter(bbind))
                            .map_err(e2s)?;
                    }
                }
            }
            if removed > 0 {
                /* `live_cnt` 一并**置脏**（施工图 §4.3.3：去成员 → 重新对账）。
                   不是"减 N"：被删掉的那几条里可能本来就有占位（本来就活着），
                   拿 `removed` 去减会把数字越减越偏。NULL 的语义是"脏，下次重算"。 */
                c.execute(
                    "UPDATE shelves
                        SET item_cnt = MAX(item_cnt - ?1, 0), live_cnt = NULL, cnt_at = 0,
                            updated_at = ?2
                      WHERE id = ?3",
                    params![removed as i64, db::now_ts(), shelf_id],
                )
                .map_err(e2s)?;
            }
            Ok(())
        })?;
        Ok(removed)
    }

    /// 按 gid **闭区间**删成员（`lib_remove` 用：一个库可能有 300 万条，
    /// 不能把它们列成 `IN (...)`）。走 `idx_shelf_items_gid` 的范围扫描。
    ///
    /// 与 [`Self::remove_items`] 同一套纪律：行与 `item_cnt` 在同一个事务里同步递减。
    pub fn remove_items_range(c: &Connection, shelf_id: i64, lo: i64, hi: i64) -> Res<usize> {
        if lo > hi {
            // 非法库号给的是空区间（见 `ids::gid_range`）：什么都不做
            return Ok(0);
        }
        let removed = with_tx(c, |c| {
            let n = c
                .execute(
                    "DELETE FROM shelf_items \
                      WHERE shelf_id = ?1 AND asset_gid BETWEEN ?2 AND ?3",
                    params![shelf_id, lo, hi],
                )
                .map_err(e2s)?;
            if n > 0 {
                // `live_cnt` 置脏的口径与 `remove_items` 完全一致（见那边的注释）
                c.execute(
                    "UPDATE shelves
                        SET item_cnt = MAX(item_cnt - ?1, 0), live_cnt = NULL, cnt_at = 0,
                            updated_at = ?2
                      WHERE id = ?3",
                    params![n as i64, db::now_ts(), shelf_id],
                )
                .map_err(e2s)?;
            }
            Ok(n)
        })?;
        Ok(removed)
    }

    /// 清掉这个分类对应板上**已不属于成员**的孤儿摆位行（AM081-530②）。
    ///
    /// 只动**这个分类自己的板 key**（[`board_keys_of`]：`shelf:<id>` + 旧
    /// `snap:/coll:/tag:` 形态），别的分类的板、未知前缀的板一行都不碰。
    /// 规则型（`rule`）成员由规则现算、没有 `shelf_items` 行 —— 跳过，
    /// 否则会把整块板的正常摆位全删光。
    ///
    /// 返回删掉的孤儿行数。调用点：打开分类灵感板（`am_shelf_open` / 旧标签板
    /// `board_items_of_shelf`）时顺手跑一次；正常删除路径本身已由 `remove_items` 清干净。
    pub fn prune_board_orphans(c: &Connection, shelf_id: i64) -> Res<usize> {
        if !has_table(c, "board_items")? {
            return Ok(0);
        }
        let row = match Self::get(c, shelf_id)? {
            Some(r) => r,
            None => return Ok(0),
        };
        if !row.kind.has_items() {
            return Ok(0);
        }
        let keys = board_keys_of(c, shelf_id)?;
        with_tx(c, |c| {
            let mut n = 0usize;
            for key in &keys {
                n += c
                    .execute(
                        "DELETE FROM board_items
                          WHERE board = ?1
                            AND NOT EXISTS (
                                  SELECT 1 FROM shelf_items si
                                   WHERE si.shelf_id = ?2 AND si.asset_gid = board_items.gid
                                )",
                        params![key, shelf_id],
                    )
                    .map_err(e2s)?;
            }
            Ok(n)
        })
    }

    /// 这张素材在哪些分类里（**按 gid 反查**，走 `idx_shelf_items_gid`）。    ///
    /// 搬归属（`carry::capture`）与"这张图在几个标签里"的回显都用它。
    /// 顺序按 `shelf_id`（稳定、可断言），不要按 `seq` —— 跨 shelf 的号没有可比性。
    pub fn members_of_gid(c: &Connection, gid: i64) -> Res<Vec<ShelfMember>> {
        let mut st = c
            .prepare_cached(
                "SELECT shelf_id, asset_gid, hash, seq, added_at,
                        last_name, last_ext, last_size, last_mtime
                   FROM shelf_items WHERE asset_gid = ?1 ORDER BY shelf_id",
            )
            .map_err(e2s)?;
        let rows = st.query_map(params![gid], |r| {
            Ok(ShelfMember {
                shelf_id: r.get(0)?,
                gid: r.get(1)?,
                hash: r.get(2)?,
                seq: r.get(3)?,
                added_at: r.get(4)?,
                last_name: r.get(5)?,
                last_ext: r.get(6)?,
                last_size: r.get(7)?,
                last_mtime: r.get(8)?,
            })
        })
        .map_err(e2s)?;
        let mut out: Vec<ShelfMember> = Vec::new();
        for r in rows {
            out.push(r.map_err(e2s)?);
        }
        Ok(out)
    }

    /// 成员真实行数。**只给对账 / 单测用**：侧栏读 `item_cnt` 列，不许对每个 shelf 各跑一次
    /// `COUNT(*)`（施工图 §5.6 明令禁止）。
    pub fn item_count(c: &Connection, shelf_id: i64) -> Res<i64> {
        c.query_row(
            "SELECT COUNT(*) FROM shelf_items WHERE shelf_id = ?1",
            params![shelf_id],
            |r| r.get(0),
        )
        .map_err(e2s)
    }
}

/// 一次"加成员"的结果（施工图 §4.3.1）。
///
/// 四个数字缺一不可，因为**用户看到的失败原因不同**：
/// - `inserted` 真加进去了几张；
/// - `existed` 本来就在里面（重复加不算错，是幂等）；
/// - `dropped` 在索引里查不到（库没挂 / 行被删 / id 是脏的）—— 这几张**没进来**；
/// - `shelf` 加完之后的那一行（侧栏要立刻用新的 `item_cnt` 红点/计数）。
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AddReport {
    pub inserted: usize,
    pub existed: usize,
    pub dropped: usize,
    pub shelf: ShelfRow,
}

/// 一次"加成员"的批上限（`add_from_shelf` / `add_from_rule` 的 `cap` 默认值）。
///
/// 为什么要有上限：一个分组转快照时源可能有 20 万条，命令层是**持全局锁**跑的
/// （裁决 D3），无上限就等于"点一下界面卡十几秒"。默认 5 万，超出部分用户在
/// 界面上再点一次即可（`dropped` 会如实告诉他还差多少）。
pub const ADD_CAP_DEFAULT: usize = 50_000;

/// 加成员 / 反查归属（0.8 W4 的服务层：**只加方法，不改任何原语**）。
impl ShelfStore {
    /// 这张素材在哪些分类里（`Vec<ShelfRow>`，按 `shelf_id` 升序）。
    ///
    /// 与 [`Self::members_of_gid`] 的区别：那个给原始成员行（搬归属用），
    /// 这个给"侧栏那一行"（右键菜单打勾、详情面板列标签用）。
    pub fn of_asset(c: &Connection, gid: i64) -> Res<Vec<ShelfRow>> {
        let mut out: Vec<ShelfRow> = Vec::new();
        for m in Self::members_of_gid(c, gid)? {
            // 成员行存在但定义被删了？理论上 FK 会带走；真出现就当它不在（不是错误）
            if let Some(row) = Self::get(c, m.shelf_id)? {
                out.push(row);
            }
        }
        Ok(out)
    }

    /// 加成员（**带存在性过滤**，施工图 §4.3.2 的五步）。
    ///
    /// 与 [`Self::add_items`] 的差别就是"过滤"这一步：这里会去各库里点查
    /// `assets`（顺带把 `last_*` / `hash` 一起取回，零额外查询），查不到的计入
    /// `dropped`。**为什么必须过滤**：库里没有那张图时写进去的行只会变成一张
    /// "原因不明"的灰卡 —— 而用户点的是"加入分组"，不是"留个念想"。
    ///
    /// 规则型（`kind = 'rule'`）**显式报错**（施工图 §4.3.2 第 1 步）：
    /// 静默返回 0 会让界面以为加成功了。
    pub fn add_filtered(
        c: &Connection,
        app: &crate::App,
        shelf_id: i64,
        gids: &[i64],
    ) -> Res<AddReport> {
        let row = Self::get(c, shelf_id)?.ok_or_else(|| format!("没有这个分类（#{shelf_id}）"))?;
        if !row.kind.has_items() {
            return Err(format!(
                "「{}」是自动标签，不接受手工成员（它的成员由规则现算）",
                row.name
            ));
        }
        /* 先去重：同一张图在 `gids` 里出现两次是前端很容易犯的错（多选 + 拖拽叠加），
           不去重的话 `dropped` 会被算大（明明都在库里，却报"丢了 N 张"）。 */
        let mut seen: std::collections::HashSet<i64> = std::collections::HashSet::new();
        let uniq: Vec<i64> = gids
            .iter()
            .copied()
            .filter(|g| crate::ids::is_valid_gid(*g))
            .filter(|g| seen.insert(*g))
            .collect();
        let mut ok: Vec<MemberInsert> = Vec::with_capacity(uniq.len());
        for (lib_id, locals) in crate::ids::group_by_lib(&uniq) {
            let Some(lib) = app.lib_conn(lib_id) else {
                // 库不在 → 这一批全部丢掉（LibGone 的 id 不许写进成员表）
                continue;
            };
            if locals.is_empty() {
                continue;
            }
            let q = crate::paging::IdQuery {
                select: "a.id, a.name, a.ext, a.size, a.mtime, a.hash_x",
                from: "assets a",
                cond: "a.missing = 0",
                id_col: "a.id",
                tail: "",
            };
            let rows = crate::paging::query_by_ids(&lib, &locals, &q, |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, Option<Vec<u8>>>(5)?,
                ))
            })?;
            for (local, name, ext, size, mtime, hash) in rows {
                ok.push(MemberInsert {
                    gid: crate::ids::gid(lib_id, local),
                    // 顺手把 hash / 最后已知值带回来：零额外查询，且占位卡从此有名字可显示
                    hash: hash.map(|h| crate::hashes::hex(&h)),
                    seq: None, // 自动发号：加到末尾（顺序只由 seq 决定，§3.4）
                    added_at: 0,
                    last_name: name,
                    last_ext: ext,
                    last_size: size,
                    last_mtime: mtime,
                });
            }
        }
        let outcome = Self::insert_items(c, shelf_id, &ok)?;
        let shelf = Self::get(c, shelf_id)?.unwrap_or(row);
        Ok(AddReport {
            inserted: outcome.inserted,
            existed: outcome.already,
            // 查不到的（库不在 / 行被删 / `missing = 1` / 脏 id）= 没进来
            dropped: uniq.len().saturating_sub(ok.len()),
            shelf,
        })
    }

    /// 把**另一个分类的成员**整批加进来（"从分组创建快照"的底座，施工图 §4.4）。
    ///
    /// `cap = None` → [`ADD_CAP_DEFAULT`]。源是规则型（没有成员行）时返回一个
    /// 全 0 的报告 —— 这不是错误，界面照常显示"0 项"；反过来目标是规则型则由
    /// [`Self::add_filtered`] 明确报错。
    pub fn add_from_shelf(
        c: &Connection,
        app: &crate::App,
        dst: i64,
        src: i64,
        cap: Option<usize>,
    ) -> Res<AddReport> {
        let target = Self::get(c, dst)?.ok_or_else(|| format!("没有这个分类（#{dst}）"))?;
        if !target.kind.has_items() {
            return Err(format!(
                "「{}」是自动标签，不接受手工成员（它的成员由规则现算）",
                target.name
            ));
        }
        let cap = cap.unwrap_or(ADD_CAP_DEFAULT).max(1);
        let gids = member_gids(c, src, cap)?;
        Self::add_filtered(c, app, dst, &gids)
    }

    /// 把**某个自动标签当前命中的素材**整批加进来（施工图 §4.3.1）。
    ///
    /// 命中集是"活"的（规则随素材变），所以这里取的是**这一刻**的命中：
    /// 各库各一条规则查询（`RuleQuery::page`），每个库最多 `cap` 条。
    /// 这一步天然跨库，因此不需要"存在性过滤"—— 查出来的行本来就都在索引里。
    pub fn add_from_rule(
        c: &Connection,
        app: &crate::App,
        dst: i64,
        rule_shelf: i64,
        cap: Option<usize>,
    ) -> Res<AddReport> {
        let target = Self::get(c, dst)?.ok_or_else(|| format!("没有这个分类（#{dst}）"))?;
        if !target.kind.has_items() {
            return Err(format!(
                "「{}」是自动标签，不接受手工成员（它的成员由规则现算）",
                target.name
            ));
        }
        let src = Self::get(c, rule_shelf)?
            .ok_or_else(|| format!("没有这个自动标签（#{rule_shelf}）"))?;
        let rule = src
            .rule_json
            .as_deref()
            .and_then(crate::reg::parse_rule)
            .ok_or_else(|| format!("「{}」没有可用的规则", src.name))?;
        let cap = cap.unwrap_or(ADD_CAP_DEFAULT).max(1);
        let mut gids: Vec<i64> = Vec::new();
        for lib in &app.libs {
            if gids.len() >= cap {
                break;
            }
            let left = cap - gids.len();
            for hit in crate::shelf_rule::RuleQuery::page(&lib.conn, &rule, None, left)? {
                gids.push(crate::ids::gid(lib.id, hit.id));
            }
        }
        Self::add_filtered(c, app, dst, &gids)
    }
}

/// 某个分类的前 `cap` 条成员的 gid（按 `seq` 升序 -> 顺序确定、可复现）。
///
/// 规则型没有成员行 → 空 `Vec`（调用方据此得到"0 项"而不是错误）。
fn member_gids(c: &Connection, shelf_id: i64, cap: usize) -> Res<Vec<i64>> {
    let mut st = c
        .prepare_cached(
            "SELECT asset_gid FROM shelf_items WHERE shelf_id = ?1 ORDER BY seq LIMIT ?2",
        )
        .map_err(e2s)?;
    let rows = st
        .query_map(params![shelf_id, cap as i64], |r| r.get::<_, i64>(0))
        .map_err(e2s)?;
    let mut out: Vec<i64> = Vec::new();
    for r in rows {
        out.push(r.map_err(e2s)?);
    }
    Ok(out)
}

/// `SELECT` 到 [`ShelfRow`] 的唯一映射（列序与两处 SQL 必须一致）。
fn row_from(r: &rusqlite::Row<'_>) -> rusqlite::Result<ShelfRow> {    let kind_s: String = r.get(1)?;
    Ok(ShelfRow {
        id: r.get(0)?,
        // 脏 kind 值按 tag 兜底而不是报错：读路径不该因为一行坏数据让整个侧栏打不开
        kind: ShelfKind::parse(&kind_s).unwrap_or(ShelfKind::Tag),
        name: r.get(2)?,
        color: r.get(3)?,
        grp: r.get(4)?,
        rule_json: r.get(5)?,
        sort: r.get(6)?,
        created_at: r.get(7)?,
        updated_at: r.get(8)?,
        item_cnt: r.get(9)?,
        live_cnt: r.get(10)?,
        rule_cnt: r.get(11)?,
        cnt_at: r.get(12)?,
    })
}

/// `create` 的规则口径（AC-D02 的应用层一半；数据库一半由 DDL 的 `CHECK` 兜底）。
fn rule_json_for_create(kind: ShelfKind, opts: &ShelfOpts) -> Res<Option<String>> {
    match (kind, opts.rule.as_ref()) {
        (ShelfKind::Rule, Some(r)) => {
            if r.is_empty() {
                // 与 `set_rule` 同一句话：`{}` 能过 serde，但它是"什么都不匹配"
                return Err(
                    "自动标签的规则不能为空：至少要有一个条件（目录 / 后缀 / 类型 / 大小 / 像素）"
                        .to_string(),
                );
            }
            Ok(Some(serde_json::to_string(r).map_err(e2s)?))
        }
        (ShelfKind::Rule, None) => Err("自动标签必须有规则（rule_json 不能为空）".to_string()),
        (k, Some(_)) => Err(format!(
            "只有自动标签（rule）才允许带规则；{} 不能有 rule_json",
            k.as_str()
        )),
        (_, None) => Ok(None),
    }
}

/// 查重（施工图 §9.2 R5：**不许静默合并**）。撞名时错误文案带已有那条的名字与张数。
fn reject_duplicate(c: &Connection, kind: ShelfKind, name: &str) -> Res<()> {
    reject_duplicate_except(c, kind, name, None)
}

/// 查重的实现（`except` = 改名时把自己排除掉）。
fn reject_duplicate_except(
    c: &Connection,
    kind: ShelfKind,
    name: &str,
    except: Option<i64>,
) -> Res<()> {
    let hit: Option<(i64, String, String, i64, Option<i64>)> = c
        .query_row(
            "SELECT id, kind, name, item_cnt, rule_cnt \
               FROM shelves WHERE ns = ?1 AND name = ?2 LIMIT 1",
            params![kind.ns(), name],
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
    let Some((id, hit_kind_s, hit_name, item_cnt, rule_cnt)) = hit else {
        return Ok(());
    };
    if Some(id) == except {
        return Ok(());
    }
    let hit_kind = ShelfKind::parse(&hit_kind_s).unwrap_or(ShelfKind::Tag);
    /* 文案里的"含 N 项"= 这条分类**收了**多少项，所以取 `item_cnt`（物化行数）。
       `live_cnt` 是"其中还活着几张"，拿它当"含几项"会说出「含 0 项」这种
       让人以为分类是空的错话（D1 的两列分工正是为了不混这一件事）。 */
    let shown = if hit_kind.has_items() {
        item_cnt
    } else {
        rule_cnt.unwrap_or(0)
    };
    Err(format!(
        "已有「{hit_name}」（{}，含 {shown} 项）—— 分类是全局的，切库不影响它；\
         直接用它，或者换个名字另建一个",
        hit_kind.as_str()
    ))
}

/// 破坏性动作前的 JSON 存档（施工图 §9.2 R12 的基础）。
///
/// 只存分类数据本身（不含缩略图、不含素材文件）；素材一侧只记 gid + hash，
/// 因为真相在文件系统 —— 备份是"把整理结果记下来"，不是"把图存下来"。
fn write_backup(c: &Connection, row: &ShelfRow, path: &Path) -> Res<()> {
    let mut items: Vec<serde_json::Value> = Vec::new();
    if row.kind.has_items() {
        let mut st = c
            .prepare(
                "SELECT asset_gid, hash, seq, added_at, last_name, last_ext, last_size, last_mtime \
                   FROM shelf_items WHERE shelf_id = ?1 ORDER BY seq",
            )
            .map_err(e2s)?;
        let mut rows = st.query(params![row.id]).map_err(e2s)?;
        while let Some(r) = rows.next().map_err(e2s)? {
            items.push(serde_json::json!({
                "gid": r.get::<_, i64>(0).map_err(e2s)?,
                "hash": r.get::<_, Option<String>>(1).map_err(e2s)?,
                "seq": r.get::<_, i64>(2).map_err(e2s)?,
                "addedAt": r.get::<_, i64>(3).map_err(e2s)?,
                "name": r.get::<_, String>(4).map_err(e2s)?,
                "ext": r.get::<_, String>(5).map_err(e2s)?,
                "size": r.get::<_, i64>(6).map_err(e2s)?,
                "mtime": r.get::<_, i64>(7).map_err(e2s)?,
            }));
        }
    }
    let doc = serde_json::json!({
        "app": "AssetManager",
        "kind": "shelf",
        "version": 1,
        "savedAt": db::now_ts(),
        "shelf": {
            "id": row.id,
            "kind": row.kind.as_str(),
            "name": row.name,
            "color": row.color,
            "grp": row.grp,
            "rule": row.rule_json,
            "sort": row.sort,
            "createdAt": row.created_at,
            "updatedAt": row.updated_at,
        },
        "items": items,
    });
    if let Some(dir) = path.parent() {
        if !dir.as_os_str().is_empty() {
            std::fs::create_dir_all(dir).map_err(e2s)?;
        }
    }
    let text = serde_json::to_string_pretty(&doc).map_err(e2s)?;
    std::fs::write(path, text).map_err(e2s)
}

/* ==================================================================== 测试 */

#[cfg(test)]
pub(crate) mod fixture {
    //! 其它 `shelf*` 模块的测试共用的小工厂。
    //!
    //! **只做测试夹具**：临时目录 + 索引库 + 库文件。所有连接都走
    //! `db::open_raw` / `db::open`（与生产同一条 pragma 入口），所以
    //! `foreign_keys=ON`、WAL 这些前提在测试里也成立 —— 用 `Connection::open`
    //! 拼一个"更方便"的连接，测出来的 CASCADE 行为就是假的。

    use std::path::PathBuf;

    use rusqlite::Connection;

    /// 一个干净的临时目录（同名先删，避免上一次的残留让测试"有时绿有时红"）。
    pub(crate) fn tmp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("am-shelf-{}-{}", std::process::id(), tag));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        dir
    }

    /// `index.db`（分类库）+ 建好三张新表。
    pub(crate) fn index_db(dir: &std::path::Path) -> Connection {
        let c = crate::db::open_raw(&dir.join("index.db")).expect("开 index.db");
        super::ensure_schema(&c).expect("建 shelves schema");
        c
    }

    /// `index.db` 的**完整**版本（注册库 schema + 0.8 分类 schema）。
    ///
    /// 与 [`index_db`] 的差别：这里连 `libs` / `board_*` / `tags` 这些**注册库老表**也建出来。
    /// 移库（`lib_remove`）与清空（`shelf_reset`）要读写它们，只建分类三表是不够的。
    pub(crate) fn reg_db(dir: &std::path::Path) -> Connection {
        let c = crate::reg::open(&dir.join("index.db")).expect("开 index.db（注册库）");
        super::ensure_schema(&c).expect("建 shelves schema");
        c
    }

    /// 一个库文件（`lib.db`，含 assets / dirs 等全部旧表）。
    pub(crate) fn lib_db(path: &std::path::Path) -> Connection {
        crate::db::open(path).expect("开 lib.db")
    }

    /// 往库里插一个目录 + `n` 张素材（id 从 `first_id` 开始），返回这些 id。
    ///
    /// `missing_from` = 从第几张开始标 `missing = 1`（造 `FileGone` 占位用）。
    pub(crate) fn seed_assets(
        c: &Connection,
        dir_path: &str,
        first_id: i64,
        n: i64,
        missing_from: Option<i64>,
    ) -> Vec<i64> {
        c.execute(
            "INSERT OR IGNORE INTO dirs (id, path, name) VALUES (1, ?1, ?2)",
            rusqlite::params![dir_path, "素材"],
        )
        .expect("插 dirs");
        let mut out = Vec::new();
        for i in 0..n {
            let id = first_id + i;
            let missing = match missing_from {
                Some(m) if id >= m => 1,
                _ => 0,
            };
            c.execute(
                "INSERT INTO assets
                   (id, dir_id, name, ext, kind, size, mtime, width, height, added_at, missing)
                 VALUES (?1, 1, ?2, 'psd', 0, ?3, ?4, 1920, 1080, 0, ?5)",
                rusqlite::params![
                    id,
                    format!("p{id}.psd"),
                    1000 + id * 10,
                    // mtime 递减：让"mtime DESC, id DESC"的 keyset 有明确顺序
                    2_000_000_000i64 - id,
                    missing,
                ],
            )
            .expect("插 assets");
            out.push(id);
        }
        out
    }

    /// 造一个 `Lib`（`shelf_resolve` / `shelf_recount` 要的形态）。
    pub(crate) fn make_lib(id: i64, root: &str, dir: &std::path::Path, conn: Connection) -> crate::Lib {
        crate::Lib {
            id,
            root: root.to_string(),
            conn,
            thumbs: crate::thumb::ThumbStore::new(dir.join(format!("thumbs-{id}"))),
        }
    }

    /// 造一个"只有 `reg` + `libs`"的 [`crate::App`]（0.8 新模块的单测共用）。
    ///
    /// 为什么不走 `App::open`：那条路会跑完整启动流程（库迁移、文件夹图标、缓存搬家、
    /// 清历史空壳），副作用既慢、又和被测逻辑无关。`core` 里的子模块能看见 `App`
    /// 的私有字段，所以直接拼一个最小可用的就够。
    pub(crate) fn make_app(
        dir: &std::path::Path,
        reg: Connection,
        libs: Vec<crate::Lib>,
    ) -> crate::App {
        crate::App {
            reg,
            libs,
            data_dir: dir.to_path_buf(),
            cache_dir: dir.join("cache"),
            thumbs: crate::thumb::ThumbStore::new(dir.join("thumbs")),
            current: None,
            builtin_roots: Vec::new(),
            journal: crate::undo::Journal::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shelf::fixture::*;

    fn db_with_schema(tag: &str) -> (std::path::PathBuf, Connection) {
        let dir = tmp_dir(tag);
        let c = index_db(&dir);
        (dir, c)
    }

    fn rule_ext_psd() -> AutoRule {
        AutoRule {
            ext: vec!["psd".to_string()],
            ..Default::default()
        }
    }

    /// AC-D01：同 kind 同名失败；不同 kind 同名成功；**tag + rule 同名失败**（D2）。
    #[test]
    fn ac_d01_name_uniqueness_by_namespace() {
        let (dir, c) = db_with_schema("d01");

        // ① 同 kind 同名 → 失败，且错误里带已有那条的名字与张数（R5 文案）
        let a = ShelfStore::create(&c, ShelfKind::Group, "参考", &ShelfOpts::default()).unwrap();
        ShelfStore::add_items(&c, a, &[crate::ids::gid(1, 1), crate::ids::gid(1, 2)]).unwrap();
        let e = ShelfStore::create(&c, ShelfKind::Group, "参考", &ShelfOpts::default())
            .expect_err("同 kind 同名必须失败");
        assert!(e.contains("已有「参考」"), "文案要能直接给人看：{e}");
        assert!(e.contains("含 2 项"), "文案要带张数：{e}");

        // ② 不同 kind 同名 → 成功（分组「参考」与标签「参考」是两种东西）
        ShelfStore::create(&c, ShelfKind::Tag, "参考", &ShelfOpts::default())
            .expect("分组与标签可以同名");
        ShelfStore::create(&c, ShelfKind::Snap, "参考", &ShelfOpts::default())
            .expect("分组与快照可以同名");

        // ③ tag 与 rule 共享名字空间 → 同名**必须失败**（D2）
        let e = ShelfStore::create(
            &c,
            ShelfKind::Rule,
            "客户稿",
            &ShelfOpts {
                rule: Some(rule_ext_psd()),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(ShelfStore::get(&c, e).unwrap().is_some());
        let err = ShelfStore::create(
            &c,
            ShelfKind::Tag,
            "客户稿",
            &ShelfOpts::default(),
        )
        .expect_err("tag 与 rule 同名必须失败");
        assert!(err.contains("已有「客户稿」"), "文案：{err}");

        // ④ 反向：先建 tag，再建同名 rule，同样失败
        ShelfStore::create(&c, ShelfKind::Tag, "自动", &ShelfOpts::default()).unwrap();
        let err = ShelfStore::create(
            &c,
            ShelfKind::Rule,
            "自动",
            &ShelfOpts {
                rule: Some(rule_ext_psd()),
                ..Default::default()
            },
        )
        .expect_err("rule 与 tag 同名必须失败");
        assert!(err.contains("已有「自动」"));

        // ⑤ 改名也走同一套查重（不能从改名这条路绕过去）
        let tag_id = ShelfStore::list(&c, Some(ShelfKind::Tag)).unwrap()[0].id;
        let err = ShelfStore::rename(&c, tag_id, "客户稿").expect_err("改名撞名必须失败");
        assert!(err.contains("已有「客户稿」"));
        // 改回自己的名字不算撞名
        ShelfStore::rename(&c, tag_id, "参考").expect("改成自己的名字不该失败");

        // ⑥ 空名字拒绝
        assert!(ShelfStore::create(&c, ShelfKind::Tag, "   ", &ShelfOpts::default()).is_err());

        drop(c);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// AC-D02：rule 无规则或 `{}` 失败；非 rule 带规则失败。应用层 + DDL 两层都要挡住。
    #[test]
    fn ac_d02_rule_json_discipline() {
        let (dir, c) = db_with_schema("d02");

        // ① 应用层：rule 没有规则
        let e = ShelfStore::create(&c, ShelfKind::Rule, "空规则", &ShelfOpts::default())
            .expect_err("rule 必须带规则");
        assert!(e.contains("必须有规则"), "{e}");

        // ② 应用层：`{}` 也是空规则（AutoRule::is_empty）
        let e = ShelfStore::create(
            &c,
            ShelfKind::Rule,
            "空规则2",
            &ShelfOpts {
                rule: Some(AutoRule::default()),
                ..Default::default()
            },
        )
        .expect_err("{} 必须被拒");
        assert!(e.contains("不能为空"), "{e}");

        // ③ 应用层：非 rule 带规则
        let e = ShelfStore::create(
            &c,
            ShelfKind::Group,
            "带规则的分组",
            &ShelfOpts {
                rule: Some(rule_ext_psd()),
                ..Default::default()
            },
        )
        .expect_err("group 不许带规则");
        assert!(e.contains("只有自动标签"), "{e}");

        // ④ DDL：绕过应用层直接写库也必须被 CHECK 挡住（这条才是"schema 真的生效"的证据）
        let ts = db::now_ts();
        let raw_err = c
            .execute(
                "INSERT INTO shelves (kind,name,rule_json,sort,created_at,updated_at) \
                 VALUES ('rule','裸插入',NULL,0,?1,?1)",
                params![ts],
            )
            .expect_err("DDL 必须拒绝 rule 无规则");
        assert!(
            raw_err.to_string().to_lowercase().contains("constraint"),
            "应为 CHECK 失败：{raw_err}"
        );
        let raw_err = c
            .execute(
                "INSERT INTO shelves (kind,name,rule_json,sort,created_at,updated_at) \
                 VALUES ('rule','裸插入2','{}',0,?1,?1)",
                params![ts],
            )
            .expect_err("DDL 必须拒绝 {}");
        assert!(raw_err.to_string().to_lowercase().contains("constraint"));
        let raw_err = c
            .execute(
                "INSERT INTO shelves (kind,name,rule_json,sort,created_at,updated_at) \
                 VALUES ('group','裸插入3','{\"ext\":[\"psd\"]}',0,?1,?1)",
                params![ts],
            )
            .expect_err("DDL 必须拒绝 group 带规则");
        assert!(raw_err.to_string().to_lowercase().contains("constraint"));

        // ⑤ set_rule：目标不是 rule → 拒绝；rule 目标写空规则 → 拒绝
        let g = ShelfStore::create(&c, ShelfKind::Group, "分组", &ShelfOpts::default()).unwrap();
        assert!(ShelfStore::set_rule(&c, g, &rule_ext_psd()).is_err());
        let r = ShelfStore::create(
            &c,
            ShelfKind::Rule,
            "psd",
            &ShelfOpts {
                rule: Some(rule_ext_psd()),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(ShelfStore::set_rule(&c, r, &AutoRule::default())
            .expect_err("空规则必须被拒")
            .contains("不能为空"));
        let bigger = AutoRule {
            ext: vec!["psd".into()],
            size_min: 1024,
            ..Default::default()
        };
        ShelfStore::set_rule(&c, r, &bigger).expect("合法规则要能写");
        assert_eq!(ShelfStore::get_rule(&c, r).unwrap().unwrap().size_min, 1024);

        // ⑥ 非 rule 的 rule_cnt 必须为 NULL（D1 的 CHECK）
        let raw_err = c
            .execute("UPDATE shelves SET rule_cnt = 5 WHERE id = ?1", params![g])
            .expect_err("非 rule 不许有 rule_cnt");
        assert!(raw_err.to_string().to_lowercase().contains("constraint"));

        drop(c);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// AC-D03：删掉 `shelf_groups` 行 → `shelves.grp` 变 NULL（FK `ON DELETE SET NULL` 真的生效）。
    #[test]
    fn ac_d03_group_delete_nullifies_grp() {
        let (dir, c) = db_with_schema("d03");
        let g = crate::shelf_groups::ShelfGroups::create(&c, "客户", Some("red")).unwrap();
        let t = ShelfStore::create(
            &c,
            ShelfKind::Tag,
            "客户稿",
            &ShelfOpts {
                grp: Some(g),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(ShelfStore::get(&c, t).unwrap().unwrap().grp, Some(g));

        crate::shelf_groups::ShelfGroups::delete(&c, g).unwrap();
        let row = ShelfStore::get(&c, t).unwrap().expect("标签本身不许被删掉");
        assert_eq!(row.grp, None, "删分组只是把标签挪出分组，不是删标签");

        // 不存在的分组不许塞进去（FK + 应用层双保险）
        assert!(ShelfStore::create(
            &c,
            ShelfKind::Tag,
            "另一个",
            &ShelfOpts {
                grp: Some(9999),
                ..Default::default()
            }
        )
        .is_err());
        // group / snap 不许进标签分组
        assert!(ShelfStore::create(
            &c,
            ShelfKind::Group,
            "分组",
            &ShelfOpts {
                grp: Some(1),
                ..Default::default()
            }
        )
        .is_err());

        drop(c);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// AC-D04：删 shelf → 成员行 CASCADE 消失（`WITHOUT ROWID` + 复合主键也照样级联）。
    #[test]
    fn ac_d04_shelf_delete_cascades_items() {
        let (dir, c) = db_with_schema("d04");
        let s = ShelfStore::create(&c, ShelfKind::Snap, "整库快照", &ShelfOpts::default()).unwrap();
        let gids: Vec<i64> = (1..=50).map(|i| crate::ids::gid(1, i)).collect();
        assert_eq!(ShelfStore::add_items(&c, s, &gids).unwrap(), 50);
        assert_eq!(ShelfStore::item_count(&c, s).unwrap(), 50);

        ShelfStore::delete(&c, s, None).unwrap();
        assert_eq!(ShelfStore::item_count(&c, s).unwrap(), 0, "成员行必须被带走");
        let left: i64 = c
            .query_row("SELECT COUNT(*) FROM shelf_items", [], |r| r.get(0))
            .unwrap();
        assert_eq!(left, 0);

        // 备份路径：先写 JSON 再删，文件里必须能看到成员
        let s2 = ShelfStore::create(&c, ShelfKind::Tag, "客户稿", &ShelfOpts::default()).unwrap();
        ShelfStore::add_items(&c, s2, &[crate::ids::gid(1, 7)]).unwrap();
        let bak = dir.join("backup").join("shelf-1.json");
        ShelfStore::delete(&c, s2, Some(&bak)).unwrap();
        let text = std::fs::read_to_string(&bak).unwrap();
        assert!(text.contains("\"客户稿\""));
        assert!(text.contains(&crate::ids::gid(1, 7).to_string()));

        drop(c);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// AM081-510（a）：新建的空分类"活着 0 张"是**精确值**，不是未知。
    ///
    /// 守 `ac_d07` 里那句「新建时的 0 是精确值」的语义：空分类必须继续显示 0，
    /// 被置成 `…` 是另一种谎话。
    #[test]
    fn am510_a_empty_shelf_count_is_exact_zero() {
        let (dir, c) = db_with_schema("am510a");
        let s = ShelfStore::create(&c, ShelfKind::Group, "空分组", &ShelfOpts::default()).unwrap();
        let row = ShelfStore::get(&c, s).unwrap().unwrap();
        assert_eq!(row.item_cnt, 0);
        assert_eq!(row.live_cnt, Some(0), "建库时的 0 是精确值");
        assert_eq!(row.cnt_at, 0);
        assert_eq!(row.shown_count(), Some(0), "空分类的 0 不是未知");
        assert_eq!(row.missing_count(), Some(0), "没有成员就不可能缺");

        // 快照 / 标签同理（三种 kind 的 has_items 分支都要守住）
        let snap = ShelfStore::create(&c, ShelfKind::Snap, "空快照", &ShelfOpts::default()).unwrap();
        let row = ShelfStore::get(&c, snap).unwrap().unwrap();
        assert_eq!(row.shown_count(), Some(0));

        drop(c);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// AM081-510（b）：**加成员之后，显示层不许再给出旧的 0**（守的是可见行为，
    /// 不是某一种置脏写法）。"0 张"用在"已经有 3 条成员"的分类上就是谎话；
    /// 接着跑一次对账（App 加完成员就会调 `recountShelf()`）必须立刻收敛成真数。
    #[test]
    fn am510_b_add_items_never_shows_stale_zero() {
        let (dir, c) = db_with_schema("am510b");
        let lib1 = lib_db(&dir.join("lib-1.db"));
        seed_assets(&lib1, "D:\\素材", 1, 3, None);
        let libs = vec![make_lib(1, "D:\\素材", &dir, lib1)];

        let s = ShelfStore::create(&c, ShelfKind::Group, "三个", &ShelfOpts::default()).unwrap();
        let gids: Vec<i64> = (1..=3).map(|i| crate::ids::gid(1, i)).collect();
        let added = ShelfStore::add_items(&c, s, &gids).unwrap();
        assert_eq!(added, 3);

        let row = ShelfStore::get(&c, s).unwrap().unwrap();
        assert_eq!(row.item_cnt, 3);
        assert_eq!(row.shown_count(), None, "加完成员不许还说 0 张（要 …）");
        assert_eq!(row.missing_count(), None, "也不许反算出「缺 3 项」");

        // 对账一次 → 立刻是精确值（App 加完成员就会走这条）
        let st = crate::shelf_recount::recount_all(&c, &libs, s).unwrap();
        assert!(st.done);
        assert_eq!(st.live, 3);
        let row = ShelfStore::get(&c, s).unwrap().unwrap();
        assert_eq!(row.live_cnt, Some(3), "对账后 live_cnt = 真数");
        assert!(row.cnt_at > 0, "对账必须写采样时间");
        assert_eq!(row.shown_count(), Some(3));
        assert_eq!(row.missing_count(), Some(0));

        drop(libs);
        drop(c);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// AM081-510（c）**直接护栏**：用户机器上那行 `item_cnt=3, live_cnt=0, cnt_at=0`
    /// （QA 只读 DB 实测）必须读成**未知**，不是 0、也不是"缺 3 项"。
    ///
    /// 这行是旧版本写坏的：`live_cnt` 是建库时的精确 0，被沿用到"已经有 3 条成员"的状态。
    #[test]
    fn am510_c_stale_zero_reads_unknown() {
        let (dir, c) = db_with_schema("am510c");
        let s = ShelfStore::create(&c, ShelfKind::Group, "esfsefsf", &ShelfOpts::default()).unwrap();
        let gids: Vec<i64> = (1..=3).map(|i| crate::ids::gid(1, i)).collect();
        ShelfStore::add_items(&c, s, &gids).unwrap();
        // 手工钉回旧版本写坏的那一行（不依赖 add 是否置脏，测的是**读**的判据）
        c.execute(
            "UPDATE shelves SET item_cnt = 3, live_cnt = 0, cnt_at = 0 WHERE id = ?1",
            params![s],
        )
        .unwrap();

        let row = ShelfStore::get(&c, s).unwrap().unwrap();
        assert_eq!(
            (row.item_cnt, row.live_cnt, row.cnt_at),
            (3, Some(0), 0),
            "先确认坏行长相与 QA 实测一致"
        );
        assert_eq!(row.shown_count(), None, "侧栏显示 …（不是 0）");
        assert_eq!(row.missing_count(), None, "不许反算出「其中 3 项缺失」");

        // 对账一次之后就该收敛成真数（用户点「立即重算计数」或加成员后自动重算）
        c.execute(
            "UPDATE shelves SET live_cnt = 3, cnt_at = 11 WHERE id = ?1",
            params![s],
        )
        .unwrap();
        let row = ShelfStore::get(&c, s).unwrap().unwrap();
        assert_eq!(row.shown_count(), Some(3), "对过账就是精确值");
        assert_eq!(row.missing_count(), Some(0), "3 条都活着 → 缺 0 条");

        drop(c);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// AM081-510（d）**主路径硬证据**：出网的那份 DTO（`main.rs::shelf_row_out`）对成员型
    /// 只做一件事 —— 把 `live_cnt` 换成 `shown_count()`。这里断言"同一行、两个值"：
    /// 列里还是旧 0（不动数据），而出网值必须是 `None`（前端 `fmtCount` → `…`）；
    /// 重算一次后出网值变 `Some(3)`。
    #[test]
    fn am510_d_ipc_row_masks_stale_live() {
        let (dir, c) = db_with_schema("am510d");
        let s = ShelfStore::create(&c, ShelfKind::Group, "esfsefsf", &ShelfOpts::default()).unwrap();
        let gids: Vec<i64> = (1..=3).map(|i| crate::ids::gid(1, i)).collect();
        ShelfStore::add_items(&c, s, &gids).unwrap();
        // 复现用户机器上那行（QA 只读 DB 实测）—— 不依赖 add 是否置脏
        c.execute(
            "UPDATE shelves SET item_cnt = 3, live_cnt = 0, cnt_at = 0 WHERE id = ?1",
            params![s],
        )
        .unwrap();

        let row = ShelfStore::get(&c, s).unwrap().unwrap();
        /* ① 数据层一个字不动（对账是唯一写 `live_cnt` 的地方） */
        assert_eq!(row.live_cnt, Some(0), "列表返回的是列里的原值（不改数据）");
        /* ② 出网值 = `shown_count()`（`main.rs::shelf_row_out` 赋给 `live_cnt` 的就是它） */
        let ipc_live = row.shown_count();
        assert_eq!(ipc_live, None, "IPC 层出网值必须是 None（前端 → …），不是 0");
        /* ③ 前端 `shelfShownCount()` 读 `liveCnt`、`fmtCount(null) == \"…\"`：
              不是 0，也不会再反算出「缺 3 项」（`missing_count()` 同为 None） */
        assert_eq!(row.missing_count(), None);

        /* ④ 重算一次 → 同一行出网值变真数 */
        c.execute(
            "UPDATE shelves SET live_cnt = 3, cnt_at = 11 WHERE id = ?1",
            params![s],
        )
        .unwrap();
        let row = ShelfStore::get(&c, s).unwrap().unwrap();
        assert_eq!(row.shown_count(), Some(3), "重算后出网值 = 3");
        assert_eq!(row.missing_count(), Some(0));

        drop(c);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// AC-D07：`COUNT(*) == item_cnt`；rule 的 `item_cnt` 恒 0、张数读 `rule_cnt`。
    #[test]
    fn ac_d07_item_cnt_matches_rows() {
        let (dir, c) = db_with_schema("d07");
        let s = ShelfStore::create(&c, ShelfKind::Group, "参考", &ShelfOpts::default()).unwrap();
        // 一批里有重复 → 只算新插入的
        let mut gids: Vec<i64> = (1..=30).map(|i| crate::ids::gid(1, i)).collect();
        gids.push(crate::ids::gid(1, 1));
        gids.push(crate::ids::gid(1, 2));
        // 脏 gid（0 / 负数）不许进库
        gids.push(0);
        gids.push(-5);
        let added = ShelfStore::add_items(&c, s, &gids).unwrap();
        assert_eq!(added, 30);
        let row = ShelfStore::get(&c, s).unwrap().unwrap();
        assert_eq!(row.item_cnt, ShelfStore::item_count(&c, s).unwrap());
        assert_eq!(row.item_cnt, 30);
        assert_eq!(row.live_cnt, Some(0), "新建时的 0 是精确值");

        // 第二批：seq 必须接着发，不许重号（唯一索引会把重号变成插入报错）
        let more: Vec<i64> = (31..=40).map(|i| crate::ids::gid(1, i)).collect();
        ShelfStore::add_items(&c, s, &more).unwrap();
        let row = ShelfStore::get(&c, s).unwrap().unwrap();
        assert_eq!(row.item_cnt, ShelfStore::item_count(&c, s).unwrap());
        let dup_seq: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM (SELECT seq FROM shelf_items WHERE shelf_id=?1 \
                  GROUP BY seq HAVING COUNT(*) > 1)",
                params![s],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(dup_seq, 0, "seq 在 shelf 内必须唯一");

        // rule：没有成员行 → item_cnt 恒 0，张数读 rule_cnt（D1）
        let r = ShelfStore::create(
            &c,
            ShelfKind::Rule,
            "psd",
            &ShelfOpts {
                rule: Some(rule_ext_psd()),
                ..Default::default()
            },
        )
        .unwrap();
        let row = ShelfStore::get(&c, r).unwrap().unwrap();
        assert_eq!(row.item_cnt, 0);
        assert_eq!(row.item_cnt, ShelfStore::item_count(&c, r).unwrap());
        assert_eq!(row.rule_cnt, None, "还没采样 → NULL（侧栏显示 …）");
        assert_eq!(row.shown_count(), None);
        assert_eq!(row.missing_count(), None, "规则没有占位概念，不许算成负数");
        assert!(ShelfStore::add_items(&c, r, &[crate::ids::gid(1, 1)]).is_err());

        // 采样后侧栏读 rule_cnt
        c.execute(
            "UPDATE shelves SET rule_cnt = 42, cnt_at = 7 WHERE id = ?1",
            params![r],
        )
        .unwrap();
        let row = ShelfStore::get(&c, r).unwrap().unwrap();
        assert_eq!(row.shown_count(), Some(42));
        assert_eq!(row.shown_count(), row.rule_cnt);

        // 成员型：缺 K 项 = item_cnt - live_cnt（**对过账之后**才算 —— AM081-510：
        // `cnt_at == 0` 表示一次都没对账，那时 `live_cnt` 不是当前状态的答案）
        c.execute(
            "UPDATE shelves SET live_cnt = 25, cnt_at = 7 WHERE id = ?1",
            params![s],
        )
        .unwrap();
        let row = ShelfStore::get(&c, s).unwrap().unwrap();
        assert_eq!(row.item_cnt, 40);
        assert_eq!(row.missing_count(), Some(15));

        // 同一个 25，但**没写采样时间** → 脏，缺 K 项必须是未知（不许拿算术猜）
        c.execute("UPDATE shelves SET cnt_at = 0 WHERE id = ?1", params![s])
            .unwrap();
        let row = ShelfStore::get(&c, s).unwrap().unwrap();
        assert_eq!(row.shown_count(), None, "没对账过 → 未知（侧栏 …）");
        assert_eq!(row.missing_count(), None, "没对账过 → 不许算出「缺 15 项」");

        drop(c);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 侧栏列表与复制：一条 SQL 取全部、复制重新发号、跨 kind 复制不带非法组合。
    #[test]
    fn list_and_copy() {
        let (dir, c) = db_with_schema("listcopy");
        let g = ShelfStore::create(&c, ShelfKind::Group, "参考", &ShelfOpts::default()).unwrap();
        ShelfStore::create(&c, ShelfKind::Tag, "参考", &ShelfOpts::default()).unwrap();
        let grp = crate::shelf_groups::ShelfGroups::create(&c, "客户", None).unwrap();
        let tag = ShelfStore::create(
            &c,
            ShelfKind::Tag,
            "客户稿",
            &ShelfOpts {
                grp: Some(grp),
                color: Some("teal".into()),
                ..Default::default()
            },
        )
        .unwrap();

        let all = ShelfStore::list(&c, None).unwrap();
        assert_eq!(all.len(), 3);
        let only_tags = ShelfStore::list(&c, Some(ShelfKind::Tag)).unwrap();
        assert_eq!(only_tags.len(), 2);
        assert!(only_tags.iter().all(|r| r.kind == ShelfKind::Tag));
        assert_eq!(ShelfStore::list(&c, Some(ShelfKind::Rule)).unwrap().len(), 0);

        // 复制分组 → 快照（"从分组创建快照"）
        ShelfStore::add_items(
            &c,
            g,
            &[crate::ids::gid(1, 3), crate::ids::gid(1, 1), crate::ids::gid(1, 2)],
        )
        .unwrap();
        let snap = ShelfStore::copy(&c, g, ShelfKind::Snap, "参考快照").unwrap();
        let srow = ShelfStore::get(&c, snap).unwrap().unwrap();
        assert_eq!(srow.kind, ShelfKind::Snap);
        assert_eq!(srow.item_cnt, 3);
        assert_eq!(srow.live_cnt, None, "复制出来的 live_cnt 是脏，等对账");
        assert_eq!(srow.grp, None, "snap 不继承 grp");
        // 顺序保持源顺序，seq 重新从 1 开始
        let mut st = c
            .prepare("SELECT asset_gid, seq FROM shelf_items WHERE shelf_id = ?1 ORDER BY seq")
            .unwrap();
        let rows: Vec<(i64, i64)> = st
            .query_map(params![snap], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(|x| x.unwrap())
            .collect();
        assert_eq!(
            rows,
            vec![
                (crate::ids::gid(1, 3), 1),
                (crate::ids::gid(1, 1), 2),
                (crate::ids::gid(1, 2), 3)
            ]
        );
        drop(st);

        // 复制标签 → 分组：grp/color 的取舍（group 不继承 grp，color 继承）
        let g2 = ShelfStore::copy(&c, tag, ShelfKind::Group, "客户稿分组").unwrap();
        let r2 = ShelfStore::get(&c, g2).unwrap().unwrap();
        assert_eq!(r2.grp, None);
        assert_eq!(r2.color.as_deref(), Some("teal"));

        // 复制成 rule 但源不是 rule → 明确报错（不许凭空造一条规则）
        assert!(ShelfStore::copy(&c, tag, ShelfKind::Rule, "x").is_err());

        // 复制 rule → rule：规则搬过去，成员数为 0
        let r = ShelfStore::create(
            &c,
            ShelfKind::Rule,
            "psd",
            &ShelfOpts {
                rule: Some(rule_ext_psd()),
                ..Default::default()
            },
        )
        .unwrap();
        let r2 = ShelfStore::copy(&c, r, ShelfKind::Rule, "psd2").unwrap();
        assert_eq!(
            ShelfStore::get_rule(&c, r2).unwrap().unwrap().ext,
            vec!["psd".to_string()]
        );
        assert_eq!(ShelfStore::get(&c, r2).unwrap().unwrap().item_cnt, 0);
        // rule → tag：0 条成员（规则命中集不是用户挑的那一批）
        let t2 = ShelfStore::copy(&c, r, ShelfKind::Tag, "psd标签").unwrap();
        assert_eq!(ShelfStore::item_count(&c, t2).unwrap(), 0);

        // 删一个不存在的
        assert!(ShelfStore::delete(&c, 99999, None).is_err());

        drop(c);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 裁决 D4：`last_mtime` 的补列必须**幂等**。
    ///
    /// 造一张"0.8 W1 版本"的 `shelf_items`（没有 `last_mtime`），跑两遍 `ensure_schema`：
    /// 第一遍补列、第二遍什么都不做；已存在的行读出来是默认值 0，且 `last_mtime` 能被
    /// `insert_items` / `members_of_gid` 正常读写。
    #[test]
    fn ensure_column_adds_last_mtime_idempotently() {
        let dir = tmp_dir("mtime-col");
        let c = crate::db::open_raw(&dir.join("index.db")).expect("开 index.db");
        // 手工造"老表"：结构与 W1 完全一致，就是少 last_mtime
        c.execute_batch(
            "CREATE TABLE shelf_items (
               shelf_id  INTEGER NOT NULL,
               asset_gid INTEGER NOT NULL,
               hash      TEXT,
               seq       INTEGER NOT NULL,
               added_at  INTEGER NOT NULL,
               last_name TEXT    NOT NULL DEFAULT '',
               last_ext  TEXT    NOT NULL DEFAULT '',
               last_size INTEGER NOT NULL DEFAULT 0,
               PRIMARY KEY (shelf_id, asset_gid)
             ) WITHOUT ROWID;",
        )
        .expect("造老表");

        ensure_schema(&c).expect("第一次补列");
        ensure_schema(&c).expect("第二次必须幂等");

        let cols: Vec<String> = {
            let mut st = c.prepare("PRAGMA table_info(shelf_items)").unwrap();
            st.query_map([], |r| r.get::<_, String>(1))
                .unwrap()
                .filter_map(|x| x.ok())
                .collect()
        };
        assert!(cols.iter().any(|x| x == "last_mtime"), "列要补上：{cols:?}");
        assert_eq!(
            cols.iter().filter(|x| *x == "last_mtime").count(),
            1,
            "不许补两次"
        );

        // 老行读出来是 0（默认值），新写入能带上真值
        let s = ShelfStore::create(&c, ShelfKind::Tag, "客户稿", &ShelfOpts::default()).unwrap();
        c.execute(
            "INSERT INTO shelf_items (shelf_id, asset_gid, hash, seq, added_at) \
             VALUES (?1, ?2, NULL, 1, 0)",
            params![s, crate::ids::gid(1, 1)],
        )
        .unwrap();
        let old = ShelfStore::members_of_gid(&c, crate::ids::gid(1, 1)).unwrap();
        assert_eq!(old[0].last_mtime, 0, "老行落进去就是默认值 0");

        ShelfStore::insert_items(
            &c,
            s,
            &[MemberInsert {
                gid: crate::ids::gid(1, 2),
                last_mtime: 1_700_000_000,
                ..Default::default()
            }],
        )
        .unwrap();
        let new = ShelfStore::members_of_gid(&c, crate::ids::gid(1, 2)).unwrap();
        assert_eq!(new[0].last_mtime, 1_700_000_000);

        drop(c);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `insert_items` 的两条顺序承诺：`Some(seq)` 冲突时改号、`already` 不覆盖已有行。
    #[test]
    fn insert_items_respects_seq_and_never_overwrites() {
        let (dir, c) = db_with_schema("insert-seq");
        let s = ShelfStore::create(&c, ShelfKind::Group, "参考", &ShelfOpts::default()).unwrap();
        let first = ShelfStore::insert_items(
            &c,
            s,
            &[
                MemberInsert {
                    gid: crate::ids::gid(1, 1),
                    seq: Some(7),
                    added_at: 111,
                    ..Default::default()
                },
                MemberInsert {
                    gid: crate::ids::gid(1, 2),
                    seq: Some(7), // 撞号 → 必须改发 8，不许两行同号
                    added_at: 222,
                    ..Default::default()
                },
            ],
        )
        .unwrap();
        assert_eq!(first.inserted, 2);
        assert_eq!(first.already, 0);
        let seqs: Vec<i64> = crate::paging::page_by_seq(&c, s, None, 10)
            .unwrap()
            .into_iter()
            .map(|r| r.seq)
            .collect();
        assert_eq!(seqs, vec![7, 8], "第一个沿用 7，撞号的改发 8");
        assert_eq!(ShelfStore::item_count(&c, s).unwrap(), 2);

        // 已有的 gid 再来一次：计 already，`added_at` 保持第一次那个值
        let again = ShelfStore::insert_items(
            &c,
            s,
            &[MemberInsert {
                gid: crate::ids::gid(1, 1),
                added_at: 999,
                ..Default::default()
            }],
        )
        .unwrap();
        assert_eq!(again.inserted, 0);
        assert_eq!(again.already, 1);
        let rows = crate::paging::page_by_seq(&c, s, None, 10).unwrap();
        assert_eq!(
            rows.iter()
                .find(|r| r.gid == crate::ids::gid(1, 1))
                .unwrap()
                .added_at,
            111,
            "目标已有那行的加入时间更重要，不许覆盖"
        );
        assert_eq!(ShelfStore::get(&c, s).unwrap().unwrap().item_cnt, 2);

        drop(c);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `ensure_schema` 必须幂等（启动时每次都跑一遍）。
    #[test]
    fn ensure_schema_is_idempotent() {
        let dir = tmp_dir("idem");
        let c = index_db(&dir);
        ensure_schema(&c).unwrap();
        ensure_schema(&c).unwrap();
        let n: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' \
                  AND name IN ('shelves','shelf_items','shelf_groups')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 3);
        // 生成列 ns：tag 与 rule 都是 'tag'
        let ns: String = c
            .query_row(
                "SELECT ns FROM shelves WHERE id = ?1",
                params![ShelfStore::create(
                    &c,
                    ShelfKind::Rule,
                    "x",
                    &ShelfOpts {
                        rule: Some(rule_ext_psd()),
                        ..Default::default()
                    }
                )
                .unwrap()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(ns, "tag");
        drop(c);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 加成员要**过滤查不到的行**（库不在 / 行被删 / `missing=1`），并把 hash 与
    /// `last_*` 顺手带回来；反查（`of_asset`）要给出侧栏那一行。
    #[test]
    fn add_filtered_drops_unknown_and_keeps_last_known() {
        let dir = tmp_dir("add-filtered");
        let c = index_db(&dir);
        let lib1 = lib_db(&dir.join("lib-1.db"));
        // 1..=3 活着，4..=5 missing = 1，1000.. 不存在
        seed_assets(&lib1, "D:\\素材\\2026", 1, 5, Some(4));
        let libs = vec![make_lib(1, "D:\\素材\\2026", &dir, lib1)];
        let app = make_app(&dir, c, libs);

        let s = ShelfStore::create(&app.reg, ShelfKind::Group, "参考", &ShelfOpts::default()).unwrap();
        let mut gids: Vec<i64> = (1..=3).map(|i| crate::ids::gid(1, i)).collect(); // 活着
        gids.extend((4..=5).map(|i| crate::ids::gid(1, i))); // missing = 1 → 丢
        gids.push(crate::ids::gid(1, 1000)); // 行不存在 → 丢
        gids.push(crate::ids::gid(9, 1)); // 库 9 没打开 → 丢
        gids.push(crate::ids::gid(1, 1)); // 重复 → 先去重（不算 dropped）

        let rep = ShelfStore::add_filtered(&app.reg, &app, s, &gids).unwrap();
        assert_eq!(rep.inserted, 3, "只有活着的 3 张进得来");
        assert_eq!(rep.existed, 0);
        assert_eq!(rep.dropped, 4, "两条 missing + 一条不存在的行 + 一个没打开的库");
        assert_eq!(rep.shelf.item_cnt, 3, "报告里的那一行是加完之后的值");

        // `last_*` 从库里顺手带回：占位卡才有名字、才认得出 mtime
        let member = ShelfStore::members_of_gid(&app.reg, crate::ids::gid(1, 1))
            .unwrap()
            .remove(0);
        assert_eq!(member.last_name, "p1.psd");
        assert_eq!(member.last_ext, "psd");
        assert_eq!(member.last_mtime, 2_000_000_000 - 1, "mtime 是 seed 里的递减值");
        assert!(member.seq > 0, "自动发号");

        // 再加一次是幂等：全算 existed，一条都不新增
        let again = ShelfStore::add_filtered(&app.reg, &app, s, &gids).unwrap();
        assert_eq!(again.inserted, 0);
        assert_eq!(again.existed, 3);
        assert_eq!(again.shelf.item_cnt, 3);

        // 反查：这张图在「参考」里
        let of = ShelfStore::of_asset(&app.reg, crate::ids::gid(1, 2)).unwrap();
        assert_eq!(of.len(), 1);
        assert_eq!(of[0].name, "参考");
        assert!(ShelfStore::of_asset(&app.reg, crate::ids::gid(1, 4)).unwrap().is_empty());

        // 规则型不接受手工成员：显式报错（不许静默返回 0）
        let r = ShelfStore::create(
            &app.reg,
            ShelfKind::Rule,
            "psd",
            &ShelfOpts {
                rule: Some(AutoRule {
                    ext: vec!["psd".into()],
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .unwrap();
        let e = ShelfStore::add_filtered(&app.reg, &app, r, &gids).expect_err("规则型必须报错");
        assert!(e.contains("自动标签"), "{e}");

        // 从另一个分类整批加（cap 生效）
        let snap = ShelfStore::create(&app.reg, ShelfKind::Snap, "整组", &ShelfOpts::default()).unwrap();
        let rep2 = ShelfStore::add_from_shelf(&app.reg, &app, snap, s, Some(2)).unwrap();
        assert_eq!(rep2.inserted, 2, "cap = 2 只搬前两张");
        assert_eq!(rep2.shelf.item_cnt, 2);
        // 源是规则型（没有成员行）→ 0 项，不是错误
        let rep3 = ShelfStore::add_from_shelf(&app.reg, &app, snap, r, None).unwrap();
        assert_eq!(rep3.inserted, 0);
        assert_eq!(rep3.dropped, 0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// AM081-530②：`remove_items` 在同一个事务里清掉**这个分类对应板**上同 gid 的摆位，
    /// 别的分类的板 / 别的旧前缀 / 未知板型一行都不动（数据正确性）。
    #[test]
    fn remove_items_clears_matching_board_rows_only() {
        let dir = tmp_dir("rm-board");
        // 完整注册库（`board_items` 在注册库里）
        let c = reg_db(&dir);

        let g1 = crate::ids::gid(1, 1);
        let g2 = crate::ids::gid(1, 2);

        let grp = ShelfStore::create(&c, ShelfKind::Group, "分组甲", &ShelfOpts::default()).unwrap();
        let snap = ShelfStore::create(&c, ShelfKind::Snap, "快照甲", &ShelfOpts::default()).unwrap();
        let tag = ShelfStore::create(&c, ShelfKind::Tag, "标签甲", &ShelfOpts::default()).unwrap();

        ShelfStore::add_items(&c, grp, &[g1, g2]).unwrap();
        ShelfStore::add_items(&c, snap, &[g1, g2]).unwrap();
        ShelfStore::add_items(&c, tag, &[g1]).unwrap();

        let place = |board: &str, gids: &[i64]| {
            let rows: Vec<(i64, f64, f64, f64, f64)> = gids
                .iter()
                .map(|&g| (g, 0.0, 0.0, 100.0, 80.0))
                .collect();
            crate::reg::board_place(&c, board, &rows).unwrap();
        };
        place(&format!("shelf:{grp}"), &[g1, g2]);
        place(&format!("coll:{grp}"), &[g1]); // 旧分组板
        place(&format!("snap:{grp}"), &[g1]); // 分组不该碰 snap: 前缀
        place(&format!("shelf:{snap}"), &[g1, g2]);
        place(&format!("snap:{snap}"), &[g1]); // 旧快照板
        place(&format!("shelf:{tag}"), &[g1]);
        place("tag:标签甲", &[g1]); // 旧标签板（按名字）
        place("tag:别的标签", &[g1]);
        place("draft:草稿", &[g1]);
        place("shelf:99999", &[g1]);

        let rows_of = |board: &str| -> Vec<i64> {
            let mut st = c
                .prepare("SELECT gid FROM board_items WHERE board = ?1 ORDER BY gid")
                .unwrap();
            let out = st
                .query_map(params![board], |r| r.get::<_, i64>(0))
                .unwrap()
                .map(|r| r.unwrap())
                .collect();
            out
        };

        // ① group：清 shelf:<grp> 与 coll:<grp> 的 g1；snap:<grp> / 别人的板不动
        assert_eq!(ShelfStore::remove_items(&c, grp, &[g1]).unwrap(), 1);
        assert_eq!(rows_of(&format!("shelf:{grp}")), vec![g2]);
        assert!(rows_of(&format!("coll:{grp}")).is_empty(), "旧分组板同 gid 也要清");
        assert_eq!(rows_of(&format!("snap:{grp}")), vec![g1], "别的前缀的板不许误删");
        assert_eq!(rows_of(&format!("shelf:{snap}")), vec![g1, g2]);
        assert_eq!(rows_of("tag:标签甲"), vec![g1]);
        assert_eq!(rows_of("tag:别的标签"), vec![g1]);
        assert_eq!(rows_of("draft:草稿"), vec![g1]);
        assert_eq!(rows_of("shelf:99999"), vec![g1]);
        assert!(!ShelfStore::members_of_gid(&c, g1)
            .unwrap()
            .iter()
            .any(|m| m.shelf_id == grp), "分组里不该再有 g1");

        // ② snap：清 shelf:<snap> 与 snap:<snap> 的 g1（保留 g2 的摆位）
        assert_eq!(ShelfStore::remove_items(&c, snap, &[g1]).unwrap(), 1);
        assert_eq!(rows_of(&format!("shelf:{snap}")), vec![g2]);
        assert!(rows_of(&format!("snap:{snap}")).is_empty());
        assert_eq!(rows_of("tag:标签甲"), vec![g1]);

        // ③ tag：清 shelf:<tag> 与 tag:<name> 的同 gid；别的标签板不动
        assert_eq!(ShelfStore::remove_items(&c, tag, &[g1]).unwrap(), 1);
        assert!(rows_of(&format!("shelf:{tag}")).is_empty());
        assert!(rows_of("tag:标签甲").is_empty());
        assert_eq!(rows_of("tag:别的标签"), vec![g1], "别的标签板不许误删");
        assert_eq!(rows_of("draft:草稿"), vec![g1]);

        drop(c);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// AM081-530②：孤儿摆位清理只限「这个分类自己的板 key」；规则型跳过；
    /// 成员行仍在的摆位一行不删（不误伤）。
    #[test]
    fn prune_board_orphans_clears_only_this_shelves_orphans() {
        let dir = tmp_dir("prune-board");
        let c = reg_db(&dir);

        let g1 = crate::ids::gid(1, 1);
        let g2 = crate::ids::gid(1, 2);
        let orphan_a = crate::ids::gid(1, 90);
        let orphan_b = crate::ids::gid(1, 91);

        let snap = ShelfStore::create(&c, ShelfKind::Snap, "快照甲", &ShelfOpts::default()).unwrap();
        ShelfStore::add_items(&c, snap, &[g1, g2]).unwrap();

        let place = |board: &str, gids: &[i64]| {
            let rows: Vec<(i64, f64, f64, f64, f64)> = gids
                .iter()
                .map(|&g| (g, 0.0, 0.0, 100.0, 80.0))
                .collect();
            crate::reg::board_place(&c, board, &rows).unwrap();
        };
        let rows_of = |board: &str| -> Vec<i64> {
            let mut st = c
                .prepare("SELECT gid FROM board_items WHERE board = ?1 ORDER BY gid")
                .unwrap();
            st.query_map(params![board], |r| r.get::<_, i64>(0))
                .unwrap()
                .map(|r| r.unwrap())
                .collect()
        };

        place(&format!("shelf:{snap}"), &[g1, g2, orphan_a]);
        place(&format!("snap:{snap}"), &[g1, orphan_b]);
        place("shelf:99999", &[orphan_a]);
        place("tag:任意", &[orphan_a]);
        place("draft:草稿", &[orphan_a]);
        place("unknown-board", &[orphan_a]);

        // 只清 shelf:<snap> 的 orphan_a 与 snap:<snap> 的 orphan_b（共 2 行）
        let n = ShelfStore::prune_board_orphans(&c, snap).unwrap();
        assert_eq!(n, 2);
        assert_eq!(rows_of(&format!("shelf:{snap}")), vec![g1, g2], "成员摆位不许丢");
        assert_eq!(rows_of(&format!("snap:{snap}")), vec![g1]);
        assert_eq!(rows_of("shelf:99999"), vec![orphan_a], "别的分类的板不许碰");
        assert_eq!(rows_of("tag:任意"), vec![orphan_a]);
        assert_eq!(rows_of("draft:草稿"), vec![orphan_a]);
        assert_eq!(rows_of("unknown-board"), vec![orphan_a]);

        // 再跑一次是幂等（没有孤儿可删）
        assert_eq!(ShelfStore::prune_board_orphans(&c, snap).unwrap(), 0);

        // 标签型：只清 tag:<自己的名字>
        let tag = ShelfStore::create(&c, ShelfKind::Tag, "标签甲", &ShelfOpts::default()).unwrap();
        ShelfStore::add_items(&c, tag, &[g1]).unwrap();
        place(&format!("shelf:{tag}"), &[g1, orphan_a]);
        place("tag:标签甲", &[g1, orphan_a]);
        place("tag:别的标签", &[orphan_a]);
        assert_eq!(ShelfStore::prune_board_orphans(&c, tag).unwrap(), 2);
        assert_eq!(rows_of(&format!("shelf:{tag}")), vec![g1]);
        assert_eq!(rows_of("tag:标签甲"), vec![g1]);
        assert_eq!(rows_of("tag:别的标签"), vec![orphan_a], "别的标签板不许碰");

        // 规则型没有成员行 → 跳过，不能把正常摆位当年孤儿删光
        let rule = ShelfStore::create(
            &c,
            ShelfKind::Rule,
            "自动甲",
            &ShelfOpts {
                rule: Some(rule_ext_psd()),
                ..Default::default()
            },
        )
        .unwrap();
        place(&format!("shelf:{rule}"), &[orphan_a, orphan_b]);
        assert_eq!(
            ShelfStore::prune_board_orphans(&c, rule).unwrap(),
            0,
            "规则型跳过孤儿清理"
        );
        assert_eq!(rows_of(&format!("shelf:{rule}")), vec![orphan_a, orphan_b]);

        // 不存在的分类：不报错、0 行
        assert_eq!(ShelfStore::prune_board_orphans(&c, 123456).unwrap(), 0);

        drop(c);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// DEF-22-2：删快照/分类的撤销步必须把该板 key 的**板表行**一起快照/还原。
    ///
    /// 复现链：删 `shelves` 行（级联 `shelf_items`）→ 之后任何一次 `remove_items`
    /// （重做侧 `Members` 的写回就干这个）都会把成员在 `shelf:<id>` 上的
    /// `board_items` 摆位清掉 —— 只记 TableRow+Members 的话，撤销回来板是空的。
    /// 这条测试用与 `main.rs::am_shelf_delete` 相同的 sub 组成（TableRow + Members +
    /// `BoardRows`×表×板 key），撤/重做各走两轮，逐项数行数 + 抽列比对 + integrity。
    #[test]
    fn shelf_delete_undo_restores_board_rows_def22_2() {
        use crate::undo::{self, Sub, Step};

        let dir = tmp_dir("def22-2");
        let c = reg_db(&dir);
        let id = ShelfStore::create(&c, ShelfKind::Snap, "相册", &ShelfOpts::default()).unwrap();
        let g1 = crate::ids::gid(1, 1);
        let g2 = crate::ids::gid(1, 2);
        ShelfStore::add_items(&c, id, &[g1, g2]).unwrap();

        // 板内容（0.8 板 key = `shelf:<id>`）：摆位 2 行 + 便签 1 + 线 1
        let board = format!("shelf:{id}");
        c.execute(
            "INSERT INTO board_items(board,gid,x,y,w,h,rot,updated_at) VALUES(?1,?2,10,20,100,80,0,1)",
            rusqlite::params![board, g1],
        )
        .unwrap();
        c.execute(
            "INSERT INTO board_items(board,gid,x,y,w,h,rot,updated_at) VALUES(?1,?2,30,40,200,60,4.5,2)",
            rusqlite::params![board, g2],
        )
        .unwrap();
        c.execute(
            "INSERT INTO board_notes(board,nid,x,y,w,h,text,updated_at) VALUES(?1,7,1,2,3,4,'便签',3)",
            rusqlite::params![board],
        )
        .unwrap();
        c.execute(
            "INSERT INTO board_links(board,lid,a_key,b_key,updated_at) VALUES(?1,9,?2,?3,4)",
            rusqlite::params![board, g1, g2],
        )
        .unwrap();

        // 与 main.rs::am_shelf_delete 相同的快照组成
        let mut before = undo::read_row(&c, "shelves", id).unwrap().unwrap();
        undo::zero_counter(&mut before, "item_cnt");
        let members = undo::read_members(&c, id);
        let keys = board_keys_of(&c, id).unwrap();
        let mut subs = vec![
            Sub::TableRow { table: "shelves", pk: id, before: Some(before), after: None },
            Sub::Members { shelf: id, added: Vec::new(), removed: members },
        ];
        for key in &keys {
            for table in ["board_items", "board_notes", "board_links", "board_ann"] {
                let rows = undo::read_board_rows(&c, table, key);
                if !rows.is_empty() {
                    subs.push(Sub::BoardRows { table, board: key.clone(), rows });
                }
            }
        }

        // 删除（级联清 shelf_items；板表行这轮还在，但 redo 侧会被清）
        ShelfStore::delete(&c, id, None).unwrap();

        let mut app = make_app(&dir, c, Vec::new());
        app.journal.record(Step { label: "shelf_delete", subs });

        let count = |app: &crate::App, t: &str| -> i64 {
            app.reg
                .query_row(&format!("SELECT COUNT(*) FROM {t} WHERE board = '{board}'"), [], |r| r.get(0))
                .unwrap()
        };
        let integrity = |app: &crate::App| -> String {
            app.reg
                .query_row("PRAGMA integrity_check", [], |r| r.get(0))
                .unwrap()
        };

        // 第 1 轮撤销：分类 + 成员 + 板内容全回来
        let (out, _) = app.undo_step(None).unwrap();
        assert!(out.applied, "撤销要成功：{}", out.message);
        assert!(undo::read_row(&app.reg, "shelves", id).unwrap().is_some());
        assert_eq!(undo::read_members(&app.reg, id), vec![g1, g2]);
        assert_eq!(count(&app, "board_items"), 2);
        assert_eq!(count(&app, "board_notes"), 1);
        assert_eq!(count(&app, "board_links"), 1);
        let (x, rot): (f64, f64) = app
            .reg
            .query_row(
                &format!("SELECT x, rot FROM board_items WHERE board = '{board}' AND gid = {g2}"),
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((x, rot), (30.0, 4.5), "摆位与角度逐值还原");
        let txt: String = app
            .reg
            .query_row(
                &format!("SELECT text FROM board_notes WHERE board = '{board}'"),
                [],
                |r| Ok(r.get(0)?),
            )
            .unwrap();
        assert_eq!(txt, "便签");
        assert_eq!(integrity(&app), "ok");

        // 重做：板行先按板清掉，成员再摘，父行再删
        let (out, _) = app.redo_step(None).unwrap();
        assert!(out.applied, "重做要成功：{}", out.message);
        assert!(undo::read_row(&app.reg, "shelves", id).unwrap().is_none());
        assert!(undo::read_members(&app.reg, id).is_empty());
        assert_eq!(count(&app, "board_items"), 0, "重做侧板行被清");
        assert_eq!(count(&app, "board_notes"), 0);
        assert_eq!(integrity(&app), "ok");

        // 再撤销：内容仍逐值一致（DEF-22-2 的原始复现路径就是"删→撤→重做→再撤"）
        let (out, _) = app.undo_step(None).unwrap();
        assert!(out.applied, "第二次撤销要成功：{}", out.message);
        assert_eq!(count(&app, "board_items"), 2);
        assert_eq!(count(&app, "board_notes"), 1);
        assert_eq!(count(&app, "board_links"), 1);
        assert_eq!(undo::read_members(&app.reg, id), vec![g1, g2]);
        let item_cnt: i64 = app
            .reg
            .query_row(&format!("SELECT item_cnt FROM shelves WHERE id = {id}"), [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(item_cnt, 2, "撤销后计数 = 成员数（不会 2N）");
        assert_eq!(integrity(&app), "ok");

        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
