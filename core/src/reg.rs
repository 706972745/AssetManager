//! 注册库（`index.db`）：**库清单 + 标签体系 + 自动标签规则**。
//!
//! T28 把素材库拆成「每个库一个 SQLite 文件」（`libs/lib-<id>.db`），
//! 于是必须回答一个问题：哪些东西是**跨库**的？
//!
//! - 「我挂了哪几个文件夹」→ 跨库，只有一份（这份清单本身就是拆库的分片依据）；
//! - 「标签叫什么、什么颜色、属于哪个分组」→ 跨库。同一套标签分类跨库共用才说得通：
//!   用户不会希望「客户稿」在 A 库是红色、在 B 库是灰色；
//! - 「素材上打了哪些标签」→ 落在各自库里（`asset_tags`，用库内 id），
//!   这样删素材时靠外键级联就干净了，不需要跨库对账；
//! - 「缓存用了多少」→ 落在各自库里（`thumb_lru`），淘汰时跨库汇总排序。
//!
//! 拆库的好处是真实存在的：单个库坏了只坏一个（坏库留证后其余库照常打开）、
//! 整库搬走/备份只要拷一个文件、单个库的体积与 VACUUM 时间都可控。

use std::path::{Path, PathBuf};

use rusqlite::{params, Connection, OptionalExtension};

use crate::db;
use crate::db::Res;

/// 错误 → 字符串（0.4.24 整理：全文件 80+ 处 `.map_err(e2s)` 收敛成一个名字）。
fn e2s<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

const REG_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS meta (k TEXT PRIMARY KEY, v TEXT NOT NULL);

/* 库清单：每一行就是磁盘上的一个 `.db` 文件。
   `file` 存相对路径（相对数据目录），换机/换盘时整个目录一起搬仍然成立。 */
CREATE TABLE IF NOT EXISTS libs (
  id INTEGER PRIMARY KEY,
  root TEXT NOT NULL UNIQUE,
  added_at INTEGER NOT NULL,
  file TEXT NOT NULL DEFAULT ''
);

/* 标签体系（全局）：颜色只存语义键（red / teal …），不存 #RRGGBB ——
   同一个键在浅色/深色主题下映射到不同色值，存十六进制就跟着主题糊掉。
   `auto_rule`（T34）：JSON 规则，命中即视为打了这个标签（**不物化**成关联行，
   否则库一动就得全量重算；规则是"活"的，查询时才翻译成 SQL 条件）。 */
CREATE TABLE IF NOT EXISTS tags (
  id INTEGER PRIMARY KEY,
  name TEXT NOT NULL UNIQUE,
  created_at INTEGER NOT NULL,
  color TEXT,
  group_id INTEGER,
  auto_rule TEXT
);

CREATE TABLE IF NOT EXISTS tag_groups (
  id INTEGER PRIMARY KEY,
  name TEXT NOT NULL UNIQUE,
  color TEXT,
  sort INTEGER NOT NULL DEFAULT 0,
  created_at INTEGER NOT NULL
);

/* 快照（0.12.0）：一批图片的书签，**跨库存在**（同一块板可能横跨几个库）。
   条目身份是**内容哈希**，不是 id 也不是路径 —— 改名 / 换目录 / 换库都还认得出来，
   原因和取舍写在 `core/src/snapshot.rs` 的头注释里。 */
CREATE TABLE IF NOT EXISTS snapshots (
  id INTEGER PRIMARY KEY,
  name TEXT NOT NULL UNIQUE,
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS snapshot_items (
  snapshot_id INTEGER NOT NULL,
  hash TEXT NOT NULL,
  name TEXT NOT NULL DEFAULT '',
  size INTEGER NOT NULL DEFAULT 0,
  w INTEGER,
  h INTEGER,
  path TEXT NOT NULL DEFAULT '',
  lib TEXT NOT NULL DEFAULT '',
  added_at INTEGER NOT NULL,
  PRIMARY KEY (snapshot_id, hash)
);
CREATE INDEX IF NOT EXISTS idx_snapshot_items_hash ON snapshot_items(hash);

/* 分组（0.2.x）：用户自己攒的「一撮素材」，**跨库存在**（同一组可以横跨几个素材库）。
   存的是**全局 asset id**（`ids::gid` = 库号 + 库内 id），不是哈希也不是路径：
   分组是"我现在挑出来的这几张"，跟着素材走；素材被删/丢了，这一行自动查不到，计数时跳过。
   与「标签」的区别（照 FontManager）：标签是**属性**（一张图可以有多个），
   分组是**收纳**（用户在侧栏点名要看的那一批）；所以分组进侧栏、标签进标签面板。 */
CREATE TABLE IF NOT EXISTS collections (
  id INTEGER PRIMARY KEY,
  name TEXT NOT NULL UNIQUE,
  created_at INTEGER NOT NULL,
  sort INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS collection_assets (
  collection_id INTEGER NOT NULL,
  asset_gid INTEGER NOT NULL,
  added_at INTEGER NOT NULL,
  PRIMARY KEY (collection_id, asset_gid)
);
/* 这里的索引**不能写进上面这段批量脚本**：一个库里已经有一张同名但结构不同的
   `collection_assets`（0.4.4 起库 db 里那份用 `asset_id`）时，`CREATE TABLE IF NOT EXISTS`
   会静默跳过，紧接着按 `asset_gid` 建索引就报 `no such column`。见 `open()` 里的条件建索引。 */

/* 灵感板的摆位（0.1.18）：板上每张图的**位置与尺寸**，跨库存在（一块板可以横跨几个库）。
   `board` = `tag:<标签名>` / `snap:<快照 id>`；`gid` 是全局素材 id。
   这只是一份**视图记忆**：删掉不会丢任何素材（下一板按瀑布流重排一遍就是新的排布），
   所以它不进素材库的 DB，也不参与任何对账。 */
CREATE TABLE IF NOT EXISTS board_items (
  board TEXT NOT NULL,
  gid INTEGER NOT NULL,
  x REAL NOT NULL,
  y REAL NOT NULL,
  w REAL NOT NULL,
  h REAL NOT NULL,
  /* 所属组（0.4.17）：同一板内相同的非零值 = 同一个组。0 = 没打组。
     组只是"黏在一起"的标记，没有名字、没有独立包围盒 —— 包围盒永远是成员现算的。 */
  grp INTEGER NOT NULL DEFAULT 0,
  updated_at INTEGER NOT NULL,
  PRIMARY KEY (board, gid)
) WITHOUT ROWID;

/* 灵感板上的**标注图层**：一笔 = 一行 = 图层面板里的一个独立层。
   `payload` 是这一笔的向量 JSON，坐标**相对本层原点**（x / y）—— 所以拖位置只改
   x / y，payload 一辈子不用重写；`w / h` 是包围盒尺寸，给"视口居中 / 命中"用。
   `z` 小的在下、大的在上，只决定标注之间的先后（图片恒在标注下、便签恒在标注上，
   见 `Board.tsx` 里的分层说明）。和 board_items / board_notes 同性质：视图记忆，
   删掉不丢任何素材。aid 一板内唯一（后端发号 MAX+1）。 */
CREATE TABLE IF NOT EXISTS board_ann (
  board TEXT NOT NULL,
  aid INTEGER NOT NULL,
  z INTEGER NOT NULL DEFAULT 0,
  /* 工具名（rect / ellipse / line / arrow / pen / marker / text / badge / mosaic），
     只用来在图层面板里起名和选图标 — 真正的几何全在 payload 里 */
  kind TEXT NOT NULL,
  payload TEXT NOT NULL,
  x REAL NOT NULL DEFAULT 0,
  y REAL NOT NULL DEFAULT 0,
  w REAL NOT NULL DEFAULT 0,
  h REAL NOT NULL DEFAULT 0,
  updated_at INTEGER NOT NULL,
  PRIMARY KEY (board, aid)
) WITHOUT ROWID;

/* 灵感板上的**文字便签**（0.4.14）：板上随手写的注释，位置/尺寸/文字都在这里。
   和 board_items 一样只是视图记忆，删掉不丢任何素材；
   `nid` 在一板内唯一（后端按 MAX(nid)+1 发号），前端用负数当 key 与图片 gid 区分。 */
CREATE TABLE IF NOT EXISTS board_notes (
  board TEXT NOT NULL,
  nid INTEGER NOT NULL,
  x REAL NOT NULL,
  y REAL NOT NULL,
  w REAL NOT NULL,
  h REAL NOT NULL,
  text TEXT NOT NULL DEFAULT '',
  /* 文字外观（0.4.17）：`font` 是字体族名（空 = 系统默认），`fs` 是字号（0 = 默认 12.5），
     `color` 是 #rrggbb（空 = 默认浅色文字），`bold` 0/1。
     字号跟着**框一起缩放**，所以它必须落库 —— 否则重开板就缩回默认大小。 */
  font TEXT NOT NULL DEFAULT '',
  fs REAL NOT NULL DEFAULT 0,
  color TEXT NOT NULL DEFAULT '',
  bold INTEGER NOT NULL DEFAULT 0,
  /* 竖排（0.5.2）：1 = Photoshop「直排文字工具」那种自右向左换列；0/缺省 = 横排。 */
  vert INTEGER NOT NULL DEFAULT 0,
  grp INTEGER NOT NULL DEFAULT 0,
  updated_at INTEGER NOT NULL,
  PRIMARY KEY (board, nid)
) WITHOUT ROWID;

/* 灵感板上的**关联线**（AM-0008）：从图片 / 文字框拉出来的曲线，两端都绑在节点上。
   和 board_items / board_notes / board_ann 同性质：**视图记忆**，删掉不丢任何素材。
   端点用**有符号 key**（和 `board_group_set` 的 key 编码完全一致）：图片 = `gid`（恒正），
   文字框 = `-nid`（≤ -1）；两个 id 空间天然不相交，所以一列就够，不要再加 a_kind / b_kind。
   `a_side / b_side` 必须落库（l / r / t / b）：用户手拖过端点后，"挂在哪条边"是**意图**，
   重算不出来（自动模式会自己挑，见 `a_t / b_t`）。
   `a_t / b_t`（0.6.x）是**沿边的归一化位置**：0 = 该边起点端、1 = 终点端、0.5 = 中点。
   语义是"这一端是否被用户钉住"：
     · **NULL = 自动** —— 这一端的边与位置每帧按「两盒最近点对」现算（默认，最短连线）；
     · **非 NULL = 手动** —— 位置锁死在这个值上，`a_side` 同时锁定（两者必须一起看）。
   为什么不加 `a_auto INTEGER` 并列存：NULL 与"有值"本身就是正交二值，多一列就多一处
   可能与 `a_t` 打架的冗余状态（`a_auto=0` 但 `a_t IS NULL` 该信谁？）。
   **几何一律不落库** —— 曲线控制点由两端盒子 + 侧向 + `t` 现算；落了库就会在节点一动时过期。
   老库升级：建表靠 `execute_batch` 幂等补建，补列靠 `open()` 里的 `add_col`（无迁移脚本）。 */
CREATE TABLE IF NOT EXISTS board_links (
  board TEXT NOT NULL,
  lid INTEGER NOT NULL,
  a_key INTEGER NOT NULL,
  a_side TEXT NOT NULL DEFAULT 'r',
  a_t REAL,
  b_key INTEGER NOT NULL,
  b_side TEXT NOT NULL DEFAULT 'r',
  b_t REAL,
  updated_at INTEGER NOT NULL,
  PRIMARY KEY (board, lid)
) WITHOUT ROWID;

"#;

pub struct LibRow {
    pub id: i64,
    pub root: String,
    pub file: String,
}

pub fn open(path: &Path) -> Res<Connection> {
    let c = db::open_raw(path)?;
    c.execute_batch(REG_SCHEMA).map_err(e2s)?;
    // 索引**建在补列之后**：0.4.x 的 tags 没有 group_id，把这条 CREATE INDEX 放进
    // REG_SCHEMA 会让老库直接在启动阶段报 `no such column: group_id`（真踩过）。
    if let Some(cols) = columns(&c, "tags")? {
        if cols.iter().any(|c| c == "group_id") {
            c.execute("CREATE INDEX IF NOT EXISTS idx_tags_group ON tags(group_id)", [])
                .map_err(e2s)?;
        }
    }
    /* 同一个道理：`collection_assets` 可能已经是库 db 那一版（列叫 `asset_id`），
       只有确认列真的叫 `asset_gid` 才建索引 —— 否则打开就报 `no such column`。 */
    if let Some(cols) = columns(&c, "collection_assets")? {
        if cols.iter().any(|c| c == "asset_gid") {
            c.execute(
                "CREATE INDEX IF NOT EXISTS idx_collection_assets_gid ON collection_assets(asset_gid)",
                [],
            )
            .map_err(e2s)?;
        }
    }
    /* 灵感板的组与文字外观（0.4.17）：`CREATE TABLE IF NOT EXISTS` 不会给老表补列，
       老库必须在打开时补上，否则 `SELECT grp` 直接报 `no such column`。
       补列只加不改、全部带默认值 —— 老数据落进去就是"没打组 / 默认外观"。 */
    add_col(&c, "board_items", "grp", "grp INTEGER NOT NULL DEFAULT 0")?;
    add_col(&c, "board_notes", "grp", "grp INTEGER NOT NULL DEFAULT 0")?;
    add_col(&c, "board_notes", "font", "font TEXT NOT NULL DEFAULT ''")?;
    add_col(&c, "board_notes", "fs", "fs REAL NOT NULL DEFAULT 0")?;
    add_col(&c, "board_notes", "color", "color TEXT NOT NULL DEFAULT ''")?;
    add_col(&c, "board_notes", "bold", "bold INTEGER NOT NULL DEFAULT 0")?;
    /* 老库补列后一律 `vert = 0`：以前写下的便签本来就是横排，读出来语义不变。 */
    add_col(&c, "board_notes", "vert", "vert INTEGER NOT NULL DEFAULT 0")?;
    /* 关联线的锚点位置（0.6.x）：AM-0008 初版只有 `a_side / b_side`（边中点），
       这版加了 `a_t / b_t`（沿边归一化位置）。老库补出来是 **NULL = 自动**，
       正好等于"两端都走最短连线"的新默认行为 —— 老线升级后自动变聪明，不需要用户重连。 */
    add_col(&c, "board_links", "a_t", "a_t REAL")?;
    add_col(&c, "board_links", "b_t", "b_t REAL")?;
    db::migrate_versioned(&c)?;
    Ok(c)
}

/// 给老表补一列（幂等）。表不存在时什么也不做 —— 建表由 `REG_SCHEMA` 负责。
fn add_col(c: &Connection, table: &str, col: &str, ddl: &str) -> Res<()> {
    if let Some(cols) = columns(c, table)? {
        if !cols.iter().any(|x| x == col) {
            c.execute(&format!("ALTER TABLE {table} ADD COLUMN {ddl}"), [])
                .map_err(e2s)?;
        }
    }
    Ok(())
}

fn columns(c: &Connection, table: &str) -> Res<Option<Vec<String>>> {
    let mut st = match c.prepare(&format!("PRAGMA table_info({table})")) {
        Ok(s) => s,
        Err(_) => return Ok(None),
    };
    let rows = st.query_map([], |r| r.get::<_, String>(1)).map_err(e2s)?;
    Ok(Some(rows.flatten().collect()))
}

/* ------------------------------------------------------------------ 库清单 */

/// 登记一个库根。`file` 是相对数据目录的库文件名（`libs/lib-3.db`）。
pub fn add_lib(c: &Connection, root: &str, file: &str) -> Res<i64> {
    c.query_row(
        "INSERT INTO libs (root, added_at, file) VALUES (?1, ?2, ?3)
         ON CONFLICT(root) DO UPDATE SET file = excluded.file
         RETURNING id",
        params![root, db::now_ts(), file],
        |r| r.get(0),
    )
    .map_err(e2s)
}

/// 已经用掉的库 id（重新导入一个老库时，用来判断"旧 id 还能不能复用"）。
pub fn lib_ids(c: &Connection) -> Res<Vec<i64>> {
    let mut st = c.prepare("SELECT id FROM libs").map_err(e2s)?;
    let rows = st.query_map([], |r| r.get::<_, i64>(0)).map_err(e2s)?;
    Ok(rows.flatten().collect())
}

/// 用**指定 id** 登记库（旧 id 复用）。
///
/// 0.3.9 起库里带着 `lib.json`，里面记着当初的 id；换机器 / 移除后重新导入时
/// 优先复用它，否则快照里那些 `lib<<40 | local` 的全局 id 会全部对不上。
pub fn add_lib_at(c: &Connection, id: i64, root: &str, file: &str) -> Res<()> {
    c.execute(
        "INSERT INTO libs (id, root, added_at, file) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(root) DO UPDATE SET file = excluded.file",
        params![id, root, db::now_ts(), file],
    )
    .map(|_| ())
    .map_err(e2s)
}

pub fn libs(c: &Connection) -> Res<Vec<LibRow>> {
    let mut st = c
        .prepare("SELECT id, root, file FROM libs ORDER BY id")
        .map_err(e2s)?;
    let rows = st
        .query_map([], |r| {
            Ok(LibRow { id: r.get(0)?, root: r.get(1)?, file: r.get(2)? })
        })
        .map_err(e2s)?;
    Ok(rows.filter_map(|x| x.ok()).collect())
}

pub fn lib_count(c: &Connection) -> Res<i64> {
    c.query_row("SELECT COUNT(*) FROM libs", [], |r| r.get(0))
        .map_err(e2s)
}

pub fn lib_roots(c: &Connection) -> Res<Vec<String>> {
    let rows = libs(c)?;
    Ok(rows.into_iter().map(|l| l.root).collect())
}

/// 删掉库清单里的一行（**不删库文件** —— 文件由 `App::remove_lib` 负责挪走/删除）。
pub fn remove_lib_row(c: &Connection, root: &str) -> Res<()> {
    c.execute("DELETE FROM libs WHERE root = ?1", params![root])
        .map_err(e2s)?;
    Ok(())
}

/// 库文件的落点：`<数据目录>/libs/lib-<id>.db`。
///
/// 单独一个子目录而不是和 index.db 并列：用户打开数据目录时，一眼能分清
/// 「哪个是总账、哪些是我的库」，搬库/备份也不容易漏。
pub fn lib_file(data_dir: &Path, lib_id: i64) -> PathBuf {
    data_dir.join("libs").join(format!("lib-{}.db", lib_id))
}

/* ------------------------------------------------------------------ 标签 */

/// 颜色白名单。**只接受语义键，不接受色值**（见 SCHEMA 里的注释）。
/// 前端的 `TAG_COLORS`（`app/src/lib/tags.ts`）必须和这里逐字一致。
pub const TAG_COLORS: &[&str] = &[
    "gray", "red", "orange", "amber", "green", "teal", "blue", "indigo", "violet", "pink",
];

pub fn validate_color(color: Option<&str>) -> Res<Option<String>> {
    let c = color.map(str::trim).filter(|s| !s.is_empty()).map(|s| s.to_lowercase());
    match c {
        None => Ok(None),
        Some(c) if TAG_COLORS.contains(&c.as_str()) => Ok(Some(c)),
        Some(c) => Err(format!("不认识的标签颜色：{c}")),
    }
}

/// 标签名校验：空、超长、带自动标签命名空间的都拒（后者会和 `fmt:` 那套撞车）
pub fn validate_tag_name(name: &str) -> Res<String> {
    let n = name.trim();
    if n.is_empty() {
        return Err("标签名不能为空".into());
    }
    if n.chars().count() > 32 {
        return Err("标签名最多 32 个字".into());
    }
    if crate::autotag::is_reserved_name(n) {
        return Err("fmt:/kind:/place:/orient:/size: 是自动标签的专用前缀，换个名字".into());
    }
    Ok(n.to_string())
}

pub fn ensure_tag(c: &Connection, name: &str) -> Res<i64> {
    c.execute(
        "INSERT OR IGNORE INTO tags (name, created_at) VALUES (?1, ?2)",
        params![name, db::now_ts()],
    )
    .map_err(e2s)?;
    c.query_row("SELECT id FROM tags WHERE name = ?1", params![name], |r| r.get(0))
        .map_err(e2s)
}

pub fn tag_id_by_name(c: &Connection, name: &str) -> Res<Option<i64>> {
    c.query_row("SELECT id FROM tags WHERE name = ?1", params![name], |r| r.get::<_, i64>(0))
        .optional()
        .map_err(e2s)
}

/// 标签的元数据（跨库共用那一份）：id / 名字 / 颜色 / 分组 / 自动规则。
pub struct TagMeta {
    pub id: i64,
    pub name: String,
    pub color: Option<String>,
    pub group: Option<String>,
    pub rule: Option<String>,
}

pub fn tags_meta(c: &Connection) -> Res<Vec<TagMeta>> {
    let mut st = c
        .prepare(
            "SELECT t.id, t.name, t.color, g.name, t.auto_rule
             FROM tags t LEFT JOIN tag_groups g ON g.id = t.group_id",
        )
        .map_err(e2s)?;
    let rows = st
        .query_map([], |r| {
            Ok(TagMeta {
                id: r.get(0)?,
                name: r.get(1)?,
                color: r.get(2)?,
                group: r.get(3)?,
                rule: r.get(4)?,
            })
        })
        .map_err(e2s)?;
    Ok(rows.filter_map(|x| x.ok()).collect())
}

pub fn set_tag_color(c: &Connection, name: &str, color: Option<&str>) -> Res<()> {
    let color = validate_color(color)?;
    let n = c
        .execute("UPDATE tags SET color = ?1 WHERE name = ?2", params![color, name])
        .map_err(e2s)?;
    if n == 0 {
        return Err(format!("没有这个标签：{name}"));
    }
    Ok(())
}

/* ------------------------------------------------- 自动标签规则（T34） */

/// 规则里的一个"与"条件。全部条件都满足才算命中；空字段 = 不限制。
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AutoRule {
    /// 目录前缀（大小写不敏感，命中即包含子目录）
    pub dir: String,
    /// 扩展名白名单（小写、不带点）
    pub ext: Vec<String>,
    /// 类型白名单（0 图片 / 1 视频 …）
    pub kind: Vec<i32>,
    /// 体积区间（字节，0 = 不限）
    pub size_min: i64,
    pub size_max: i64,
    /// 长边像素区间（0 = 不限）
    pub px_min: i64,
    pub px_max: i64,
    /// 仅当"有尺寸信息"的素材才算（默认 false）
    pub need_dims: bool,
}

impl AutoRule {
    pub fn is_empty(&self) -> bool {
        self.dir.trim().is_empty()
            && self.ext.is_empty()
            && self.kind.is_empty()
            && self.size_min <= 0
            && self.size_max <= 0
            && self.px_min <= 0
            && self.px_max <= 0
    }
}

pub fn parse_rule(json: &str) -> Option<AutoRule> {
    let r: AutoRule = serde_json::from_str(json).ok()?;
    if r.is_empty() {
        None
    } else {
        Some(r)
    }
}

pub fn set_tag_rule(c: &Connection, name: &str, rule: Option<&AutoRule>) -> Res<()> {
    let json = match rule {
        Some(r) if !r.is_empty() => Some(serde_json::to_string(r).map_err(e2s)?),
        _ => None,
    };
    let n = c
        .execute("UPDATE tags SET auto_rule = ?1 WHERE name = ?2", params![json, name])
        .map_err(e2s)?;
    if n == 0 {
        return Err(format!("没有这个标签：{name}"));
    }
    Ok(())
}

/* ------------------------------------------------------------- 标签分组 */

pub fn validate_group_name(name: &str) -> Res<String> {
    let n = name.trim();
    if n.is_empty() {
        return Err("分组名不能为空".into());
    }
    if n.chars().count() > 24 {
        return Err("分组名最多 24 个字".into());
    }
    Ok(n.to_string())
}

fn ensure_group(c: &Connection, name: &str) -> Res<i64> {
    let n = validate_group_name(name)?;
    c.execute(
        "INSERT OR IGNORE INTO tag_groups (name, created_at, sort)
         VALUES (?1, ?2, (SELECT COALESCE(MAX(sort), 0) + 1 FROM tag_groups))",
        params![n, db::now_ts()],
    )
    .map_err(e2s)?;
    c.query_row("SELECT id FROM tag_groups WHERE name = ?1", params![n], |r| r.get(0))
        .map_err(e2s)
}

/// 把标签放进某个分组；`group=None` 表示移回「未分组」。分组不存在就顺手建出来。
pub fn set_tag_group(c: &Connection, name: &str, group: Option<&str>) -> Res<()> {
    let gid = match group.map(str::trim).filter(|s| !s.is_empty()) {
        Some(g) => Some(ensure_group(c, g)?),
        None => None,
    };
    let n = c
        .execute("UPDATE tags SET group_id = ?1 WHERE name = ?2", params![gid, name])
        .map_err(e2s)?;
    if n == 0 {
        return Err(format!("没有这个标签：{name}"));
    }
    Ok(())
}

pub fn group_new(c: &Connection, name: &str) -> Res<()> {
    let n = validate_group_name(name)?;
    let exists: i64 = c
        .query_row("SELECT COUNT(*) FROM tag_groups WHERE name = ?1", params![n], |r| r.get(0))
        .map_err(e2s)?;
    if exists > 0 {
        return Err(format!("已经有叫「{n}」的分组了"));
    }
    c.execute(
        "INSERT INTO tag_groups (name, created_at, sort)
         VALUES (?1, ?2, (SELECT COALESCE(MAX(sort), 0) + 1 FROM tag_groups))",
        params![n, db::now_ts()],
    )
    .map_err(e2s)?;
    Ok(())
}

pub fn group_rename(c: &Connection, old: &str, new: &str) -> Res<()> {
    let n = validate_group_name(new)?;
    if n == old {
        return Ok(());
    }
    let exists: i64 = c
        .query_row("SELECT COUNT(*) FROM tag_groups WHERE name = ?1", params![n], |r| r.get(0))
        .map_err(e2s)?;
    if exists > 0 {
        return Err(format!("已经有叫「{n}」的分组了"));
    }
    let m = c
        .execute("UPDATE tag_groups SET name = ?1 WHERE name = ?2", params![n, old])
        .map_err(e2s)?;
    if m == 0 {
        return Err(format!("没有这个分组：{old}"));
    }
    Ok(())
}

pub fn group_set_color(c: &Connection, name: &str, color: Option<&str>) -> Res<()> {
    let color = validate_color(color)?;
    let n = c
        .execute("UPDATE tag_groups SET color = ?1 WHERE name = ?2", params![color, name])
        .map_err(e2s)?;
    if n == 0 {
        return Err(format!("没有这个分组：{name}"));
    }
    Ok(())
}

/// 解散分组：**只解散，不删标签**（里面的标签回到「未分组」）。返回被解散的标签数。
pub fn group_delete(c: &Connection, name: &str) -> Res<i64> {
    let Some(gid) = c
        .query_row("SELECT id FROM tag_groups WHERE name = ?1", params![name], |r| r.get::<_, i64>(0))
        .optional()
        .map_err(e2s)?
    else {
        return Ok(0);
    };
    let n = c
        .execute("UPDATE tags SET group_id = NULL WHERE group_id = ?1", params![gid])
        .map_err(e2s)? as i64;
    c.execute("DELETE FROM tag_groups WHERE id = ?1", params![gid])
        .map_err(e2s)?;
    Ok(n)
}

/// 标签组 + 「组里的命中数 / 多少个标签」。
///
/// 空组也要返回：用户刚建完的组如果立刻消失，他会以为没建成。
/// 口径：`count` = **组内各标签的命中数之和**（同一素材被组内两个标签命中会算两次）。
/// 为什么不去重：去重要跨库对 (tag_id, asset_id) 做并集，代价和"看一眼侧栏"完全不成比例。
/// 侧栏这个数字只用来判断"这组东西多不多"，不是审计口径。
pub fn groups(
    c: &Connection,
    tags: &[TagMeta],
    counts: &std::collections::HashMap<i64, i64>,
) -> Res<Vec<TagGroupRow>> {
    let mut st = c
        .prepare(
            "SELECT g.name, g.color,
                    (SELECT COUNT(*) FROM tags t WHERE t.group_id = g.id)
             FROM tag_groups g
             ORDER BY g.sort ASC, g.name COLLATE NOCASE ASC",
        )
        .map_err(e2s)?;
    let rows = st
        .query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, i64>(2)?))
        })
        .map_err(e2s)?;
    let base: Vec<(String, Option<String>, i64)> = rows.filter_map(|x| x.ok()).collect();

    let mut out = Vec::new();
    for (name, color, tags_n) in base {
        let mut sum = 0i64;
        for t in tags {
            if t.group.as_deref() == Some(name.as_str()) {
                sum += counts.get(&t.id).copied().unwrap_or(0);
            }
        }
        out.push(TagGroupRow { name, color, count: sum, tags: tags_n });
    }
    Ok(out)
}

pub struct TagGroupRow {
    pub name: String,
    pub color: Option<String>,
    pub count: i64,
    pub tags: i64,
}

/// 分组名，按与 [`groups`] **完全相同的排序**（`sort ASC, name COLLATE NOCASE`）。
///
/// 给 `App::tags()` 算排序位用：它只要「分组名 → 第几个」，不需要任何计数；
/// 而 `groups()` 内部要 `tags_meta` + `counts_by_tag`（关联表 GROUP BY），
/// 侧栏同一 tick 还会另调一次 `am_tag_groups` —— 不能为了排序把聚合跑三遍。
pub fn group_names(c: &Connection) -> Res<Vec<String>> {
    let mut st = c
        .prepare("SELECT name FROM tag_groups ORDER BY sort ASC, name COLLATE NOCASE ASC")
        .map_err(e2s)?;
    let rows = st
        .query_map([], |r| r.get::<_, String>(0))
        .map_err(e2s)?;
    Ok(rows.filter_map(|x| x.ok()).collect())
}

/* ------------------------------------------------------------------ 快照 */

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotRow {
    pub id: i64,
    pub name: String,
    /// 条目数：**记下来的条数**，不是"现在找得到的张数"。
    /// 移动硬盘没插时也还是这么多条 —— 条目永远不会因为找不到而消失。
    pub count: i64,
    pub created_at: i64,
    pub updated_at: i64,
}

fn row_to_snapshot(r: &rusqlite::Row<'_>) -> rusqlite::Result<SnapshotRow> {
    Ok(SnapshotRow {
        id: r.get(0)?,
        name: r.get(1)?,
        count: r.get(2)?,
        created_at: r.get(3)?,
        updated_at: r.get(4)?,
    })
}

const SNAP_SELECT: &str = "SELECT s.id, s.name,
        (SELECT COUNT(*) FROM snapshot_items i WHERE i.snapshot_id = s.id),
        s.created_at, s.updated_at
     FROM snapshots s ";

pub fn snapshots(c: &Connection) -> Res<Vec<SnapshotRow>> {
    let mut st = c
        .prepare(&format!("{SNAP_SELECT} ORDER BY s.created_at DESC, s.id DESC"))
        .map_err(e2s)?;
    let rows = st.query_map([], |r| row_to_snapshot(r)).map_err(e2s)?;
    Ok(rows.flatten().collect())
}

pub fn snapshot(c: &Connection, id: i64) -> Res<Option<SnapshotRow>> {
    let mut st = c
        .prepare(&format!("{SNAP_SELECT} WHERE s.id = ?1"))
        .map_err(e2s)?;
    st.query_row(params![id], |r| row_to_snapshot(r))
        .optional()
        .map_err(e2s)
}

pub fn validate_snapshot_name(name: &str) -> Res<String> {
    let n = name.trim();
    if n.is_empty() {
        return Err("快照名不能为空".into());
    }
    if n.chars().count() > 60 {
        return Err("快照名太长了（最多 60 个字）".into());
    }
    Ok(n.to_string())
}

/// 新建快照。**同名直接返回已有的 id，不报错**：用户点两次不该出现两个一样的。
pub fn snapshot_create(c: &Connection, name: &str) -> Res<i64> {
    let name = validate_snapshot_name(name)?;
    let now = db::now_ts();
    c.query_row(
        "INSERT INTO snapshots (name, created_at, updated_at) VALUES (?1, ?2, ?2)
         ON CONFLICT(name) DO UPDATE SET updated_at = snapshots.updated_at
         RETURNING id",
        params![name, now],
        |r| r.get(0),
    )
    .map_err(e2s)
}

pub fn snapshot_rename(c: &Connection, id: i64, name: &str) -> Res<()> {
    let name = validate_snapshot_name(name)?;
    // 重名要在界面上说清楚，不能静默改成"名字 (2)"
    let taken: Option<i64> = c
        .query_row(
            "SELECT id FROM snapshots WHERE name = ?1 AND id <> ?2",
            params![name, id],
            |r| r.get(0),
        )
        .optional()
        .map_err(e2s)?;
    if taken.is_some() {
        return Err(format!("已经有一个叫「{name}」的快照了"));
    }
    c.execute(
        "UPDATE snapshots SET name = ?2, updated_at = ?3 WHERE id = ?1",
        params![id, name, db::now_ts()],
    )
    .map_err(e2s)?;
    Ok(())
}

pub fn snapshot_delete(c: &Connection, id: i64) -> Res<()> {
    c.execute("DELETE FROM snapshot_items WHERE snapshot_id = ?1", params![id])
        .map_err(e2s)?;
    c.execute("DELETE FROM snapshots WHERE id = ?1", params![id])
        .map_err(e2s)?;
    Ok(())
}

pub fn snapshot_items(c: &Connection, id: i64) -> Res<Vec<crate::snapshot::SnapItem>> {
    let mut st = c
        .prepare(
            "SELECT hash, name, size, w, h, path, lib FROM snapshot_items
             WHERE snapshot_id = ?1 ORDER BY added_at ASC, name COLLATE NOCASE ASC",
        )
        .map_err(e2s)?;
    let rows = st
        .query_map(params![id], |r| {
            Ok(crate::snapshot::SnapItem {
                hash: r.get(0)?,
                name: r.get(1)?,
                size: r.get(2)?,
                w: r.get(3)?,
                h: r.get(4)?,
                path: r.get(5)?,
                lib: r.get(6)?,
            })
        })
        .map_err(e2s)?;
    Ok(rows.flatten().collect())
}

/// 批量塞条目。返回**真正新增**的条数（同一张图重复加入是幂等的）。
///
/// 整批一个事务：5000 张的快照原来是 5000 次 autocommit（一次加几千张时秒级且卡全局锁）。
pub fn snapshot_insert_items(
    c: &Connection,
    id: i64,
    items: &[crate::snapshot::SnapItem],
) -> Res<usize> {
    let now = db::now_ts();
    let tx = c.unchecked_transaction().map_err(e2s)?;
    let mut n = 0usize;
    {
        let mut st = tx
            .prepare(
                "INSERT OR IGNORE INTO snapshot_items
                   (snapshot_id, hash, name, size, w, h, path, lib, added_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            )
            .map_err(e2s)?;
        for it in items {
            n += st
                .execute(params![
                    id,
                    it.hash,
                    it.name,
                    it.size,
                    it.w,
                    it.h,
                    it.path,
                    it.lib,
                    now
                ])
                .map_err(e2s)?;
        }
    }
    snapshot_touch(&tx, id)?;
    tx.commit().map_err(e2s)?;
    Ok(n)
}

/// 刷新"最后一次见到的位置"（只影响显示：改名/换库后详情里显示的是新路径）
pub fn snapshot_touch_item(c: &Connection, id: i64, hash: &str, name: &str, path: &str, lib: &str) -> Res<()> {
    c.execute(
        "UPDATE snapshot_items SET name = ?3, path = ?4, lib = ?5
         WHERE snapshot_id = ?1 AND hash = ?2",
        params![id, hash, name, path, lib],
    )
    .map_err(e2s)?;
    Ok(())
}

/// 批量刷新"最后一次见到的位置"（对账时一个快照几千条，逐条 UPDATE 太贵）。
///
/// 一个事务写完；失败时整批回滚（这些字段只用于显示，回滚不会影响"找不找得到"）。
pub fn snapshot_touch_items(
    c: &Connection,
    id: i64,
    updates: &[(String, String, String, String)],
) -> Res<()> {
    if updates.is_empty() {
        return Ok(());
    }
    let tx = c.unchecked_transaction().map_err(e2s)?;
    {
        let mut st = tx
            .prepare(
                "UPDATE snapshot_items SET name = ?3, path = ?4, lib = ?5
                 WHERE snapshot_id = ?1 AND hash = ?2",
            )
            .map_err(e2s)?;
        for (hash, name, path, lib) in updates {
            st.execute(params![id, hash, name, path, lib]).map_err(e2s)?;
        }
    }
    snapshot_touch(&tx, id)?;
    tx.commit().map_err(e2s)?;
    Ok(())
}

pub fn snapshot_remove_items(c: &Connection, id: i64, hashes: &[String]) -> Res<usize> {
    let tx = c.unchecked_transaction().map_err(e2s)?;
    let mut n = 0usize;
    {
        let mut st = tx
            .prepare("DELETE FROM snapshot_items WHERE snapshot_id = ?1 AND hash = ?2")
            .map_err(e2s)?;
        for h in hashes {
            n += st.execute(params![id, h]).map_err(e2s)?;
        }
    }
    snapshot_touch(&tx, id)?;
    tx.commit().map_err(e2s)?;
    Ok(n)
}

pub fn snapshot_touch(c: &Connection, id: i64) -> Res<()> {
    c.execute(
        "UPDATE snapshots SET updated_at = ?2 WHERE id = ?1",
        params![id, db::now_ts()],
    )
    .map_err(e2s)?;
    Ok(())
}

/* ------------------------------------------------------------------ 分组 */

#[derive(Debug, Clone, serde::Serialize)]
pub struct CollRow {
    pub id: i64,
    pub name: String,
    /// **原始成员数**（含已经被删掉 / 丢失的素材）。界面上的数字由 `App::coll_list`
    /// 用真实存在的素材重算，不直接信这个 —— 见那里的注释。
    pub count: i64,
    pub created_at: i64,
}

pub fn collections(c: &Connection) -> Res<Vec<CollRow>> {
    let mut st = c
        .prepare(
            "SELECT c.id, c.name, c.created_at,
                    (SELECT COUNT(*) FROM collection_assets a WHERE a.collection_id = c.id)
             FROM collections c
             ORDER BY c.sort, c.created_at, c.id",
        )
        .map_err(e2s)?;
    let rows = st
        .query_map([], |r| {
            Ok(CollRow { id: r.get(0)?, name: r.get(1)?, created_at: r.get(2)?, count: r.get(3)? })
        })
        .map_err(e2s)?;
    Ok(rows.flatten().collect())
}

pub fn validate_coll_name(name: &str) -> Res<String> {
    let n = name.trim();
    if n.is_empty() {
        return Err("分组名不能为空".into());
    }
    if n.chars().count() > 60 {
        return Err("分组名太长了（最多 60 个字）".into());
    }
    Ok(n.to_string())
}

/// 新建分组。**同名直接返回已有的 id**（和快照同一个口径：点两次不该出两个一样的）。
pub fn coll_create(c: &Connection, name: &str) -> Res<i64> {
    let name = validate_coll_name(name)?;
    c.query_row(
        "INSERT INTO collections (name, created_at) VALUES (?1, ?2)
         ON CONFLICT(name) DO UPDATE SET name = collections.name
         RETURNING id",
        params![name, db::now_ts()],
        |r| r.get(0),
    )
    .map_err(e2s)
}

pub fn coll_rename(c: &Connection, id: i64, name: &str) -> Res<()> {
    let name = validate_coll_name(name)?;
    let taken: Option<i64> = c
        .query_row(
            "SELECT id FROM collections WHERE name = ?1 AND id <> ?2",
            params![name, id],
            |r| r.get(0),
        )
        .optional()
        .map_err(e2s)?;
    if taken.is_some() {
        return Err(format!("已经有一个叫「{name}」的分组了"));
    }
    c.execute("UPDATE collections SET name = ?2 WHERE id = ?1", params![id, name])
        .map_err(e2s)?;
    Ok(())
}

/// 删分组：**只删这个分组和它的成员行，素材本身一个都不动**。
pub fn coll_delete(c: &Connection, id: i64) -> Res<()> {
    c.execute("DELETE FROM collection_assets WHERE collection_id = ?1", params![id])
        .map_err(e2s)?;
    c.execute("DELETE FROM collections WHERE id = ?1", params![id])
        .map_err(e2s)?;
    Ok(())
}

pub fn coll_add(c: &Connection, id: i64, gids: &[i64]) -> Res<usize> {
    let mut n = 0usize;
    let now = db::now_ts();
    {
        let mut st = c
            .prepare(
                "INSERT INTO collection_assets (collection_id, asset_gid, added_at)
                 VALUES (?1, ?2, ?3) ON CONFLICT DO NOTHING",
            )
            .map_err(e2s)?;
        for g in gids {
            n += st.execute(params![id, g, now]).map_err(e2s)?;
        }
    }
    Ok(n)
}

pub fn coll_remove(c: &Connection, id: i64, gids: &[i64]) -> Res<usize> {
    let mut n = 0usize;
    {
        let mut st = c
            .prepare("DELETE FROM collection_assets WHERE collection_id = ?1 AND asset_gid = ?2")
            .map_err(e2s)?;
        for g in gids {
            n += st.execute(params![id, g]).map_err(e2s)?;
        }
    }
    Ok(n)
}

pub fn coll_gids(c: &Connection, id: i64) -> Res<Vec<i64>> {
    let mut st = c
        .prepare("SELECT asset_gid FROM collection_assets WHERE collection_id = ?1 ORDER BY added_at, asset_gid")
        .map_err(e2s)?;
    let rows = st.query_map(params![id], |r| r.get(0)).map_err(e2s)?;
    Ok(rows.flatten().collect())
}

/// 这张素材在哪些分组里（详情面板显示"[分组] 客户稿 ×"用）。
pub fn coll_of(c: &Connection, gid: i64) -> Res<Vec<i64>> {
    let mut st = c
        .prepare("SELECT collection_id FROM collection_assets WHERE asset_gid = ?1")
        .map_err(e2s)?;
    let rows = st.query_map(params![gid], |r| r.get(0)).map_err(e2s)?;
    Ok(rows.flatten().collect())
}

/* ------------------------------------------------------------------ 灵感板摆位 */

/// 一块板上记下来的摆位：`(gid, x, y, w, h, grp)`。
///
/// 只是"上次摆哪儿"的记忆 —— 板上的图被删了 / 换库了，这一行就自然对不上，
/// 调用方按 gid 过滤即可，**不要**因为对不上而删行（图可能只是暂时不在）。
pub fn board_layout(c: &Connection, board: &str) -> Res<Vec<(i64, f64, f64, f64, f64, i64)>> {
    let mut st = c
        .prepare("SELECT gid, x, y, w, h, grp FROM board_items WHERE board = ?1")
        .map_err(e2s)?;
    let rows = st
        .query_map(params![board], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?))
        })
        .map_err(e2s)?;
    Ok(rows.flatten().collect())
}

/// 记住一批图的摆位（松手时逐张写，不整板重写）。
///
/// 整批一个事务（0.4.24）：拖 200 张松手原来要 200 次 autocommit，松手那一下会顿。
pub fn board_place(c: &Connection, board: &str, rows: &[(i64, f64, f64, f64, f64)]) -> Res<usize> {
    if rows.is_empty() {
        return Ok(0);
    }
    let now = db::now_ts();
    let tx = c.unchecked_transaction().map_err(e2s)?;
    let mut n = 0usize;
    {
        let mut st = tx
            .prepare(
                "INSERT INTO board_items (board, gid, x, y, w, h, updated_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7)
             ON CONFLICT(board, gid) DO UPDATE SET
               x=excluded.x, y=excluded.y, w=excluded.w, h=excluded.h, updated_at=excluded.updated_at",
            )
            .map_err(e2s)?;
        for &(g, x, y, w, h) in rows {
            n += st
                .execute(params![board, g, x, y, w, h, now])
                .map_err(e2s)?;
        }
    }
    tx.commit().map_err(e2s)?;
    Ok(n)
}

/* ------ 灵感板文字便签（0.4.14，0.4.17 起带字体外观与组） ------ */

/// 一行便签。字段多了以后不再用元组 —— 十个值的元组在命令层/前端都容易错位。
#[derive(Debug, Clone, serde::Serialize)]
pub struct BoardNoteRow {
    pub nid: i64,
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
    pub text: String,
    /// 字体族名（空 = 系统默认）
    pub font: String,
    /// 字号（画布单位，0 = 默认 12.5；缩放框时按比例跟着变）
    pub fs: f64,
    /// 文字颜色 `#rrggbb`（空 = 默认浅色）
    pub color: String,
    pub bold: bool,
    /// 竖排（true = 文字自上而下、回车往左开新列；false = 横排）
    pub vert: bool,
    /// 所属组（0 = 没打组）
    pub grp: i64,
}

/// 一块板上的全部便签，按创建顺序（nid 升序）。
pub fn board_notes(c: &Connection, board: &str) -> Res<Vec<BoardNoteRow>> {
    let mut st = c
        .prepare(
            "SELECT nid, x, y, w, h, text, font, fs, color, bold, vert, grp
             FROM board_notes WHERE board = ?1 ORDER BY nid",
        )
        .map_err(e2s)?;
    let rows = st
        .query_map(params![board], |r| {
            Ok(BoardNoteRow {
                nid: r.get(0)?,
                x: r.get(1)?,
                y: r.get(2)?,
                w: r.get(3)?,
                h: r.get(4)?,
                text: r.get(5)?,
                font: r.get(6)?,
                fs: r.get(7)?,
                color: r.get(8)?,
                bold: r.get::<_, i64>(9)? != 0,
                vert: r.get::<_, i64>(10)? != 0,
                grp: r.get(11)?,
            })
        })
        .map_err(e2s)?;
    Ok(rows.flatten().collect())
}

/// 新建或更新一张便签。`nid = None` 表示新建（发号 `MAX(nid)+1`），返回最终 nid。
///
/// `look` 是外观（字体/字号/颜色/加粗/竖排）；传 `None` 表示**保留库里原样** ——
/// 只挪位置时不该把外观冲成默认值（竖排标记也在外观里，不能顺手冲掉）。
#[allow(clippy::too_many_arguments)]
pub fn board_note_put(
    c: &Connection,
    board: &str,
    nid: Option<i64>,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    text: &str,
    look: Option<(&str, f64, &str, bool, bool)>,
) -> Res<i64> {
    let nid = match nid {
        Some(n) if n > 0 => n,
        _ => {
            let max: i64 = c
                .query_row(
                    "SELECT COALESCE(MAX(nid), 0) FROM board_notes WHERE board = ?1",
                    params![board],
                    |r| r.get(0),
                )
                .map_err(e2s)?;
            max + 1
        }
    };
    match look {
        Some((font, fs, color, bold, vert)) => c.execute(
            "INSERT INTO board_notes (board, nid, x, y, w, h, text, font, fs, color, bold, vert, updated_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)
             ON CONFLICT(board, nid) DO UPDATE SET
               x=excluded.x, y=excluded.y, w=excluded.w, h=excluded.h,
               text=excluded.text, font=excluded.font, fs=excluded.fs,
               color=excluded.color, bold=excluded.bold, vert=excluded.vert,
               updated_at=excluded.updated_at",
            params![
                board,
                nid,
                x,
                y,
                w,
                h,
                text,
                font,
                fs,
                color,
                bold as i64,
                vert as i64,
                db::now_ts()
            ],
        ),
        None => c.execute(
            "INSERT INTO board_notes (board, nid, x, y, w, h, text, updated_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8)
             ON CONFLICT(board, nid) DO UPDATE SET
               x=excluded.x, y=excluded.y, w=excluded.w, h=excluded.h,
               text=excluded.text, updated_at=excluded.updated_at",
            params![board, nid, x, y, w, h, text, db::now_ts()],
        ),
    }
    .map_err(e2s)?;
    Ok(nid)
}

/// 打组 / 解组：把 `keys` 里的成员设成同一个组。
///
/// **key 的编码**：`> 0` 是图片的全局 gid，`< 0` 是便签的 nid 取负 —— 和前端
/// `pos` 的 key 完全一致（图片 id 恒正，便签用负数当 key），两边不需要再翻译一次。
/// `grp <= 0` 表示**解组**；`grp == -1` 表示新建一组（发号：本板当前最大组号 + 1）。
/// 返回最终生效的组号（解组返回 0）。
pub fn board_group_set(c: &Connection, board: &str, keys: &[i64], grp: i64) -> Res<i64> {
    let g = if grp == -1 {
        let a: i64 = c
            .query_row(
                "SELECT COALESCE(MAX(grp), 0) FROM board_items WHERE board = ?1",
                params![board],
                |r| r.get(0),
            )
            .map_err(e2s)?;
        let b: i64 = c
            .query_row(
                "SELECT COALESCE(MAX(grp), 0) FROM board_notes WHERE board = ?1",
                params![board],
                |r| r.get(0),
            )
            .map_err(e2s)?;
        a.max(b) + 1
    } else {
        grp.max(0)
    };
    let now = db::now_ts();
    let mut st_img = c
        .prepare("UPDATE board_items SET grp = ?3, updated_at = ?4 WHERE board = ?1 AND gid = ?2")
        .map_err(e2s)?;
    let mut st_note = c
        .prepare("UPDATE board_notes SET grp = ?3, updated_at = ?4 WHERE board = ?1 AND nid = ?2")
        .map_err(e2s)?;
    for &k in keys {
        if k > 0 {
            st_img.execute(params![board, k, g, now]).map_err(e2s)?;
        } else if k < 0 {
            st_note.execute(params![board, -k, g, now]).map_err(e2s)?;
        }
    }
    Ok(g)
}

/// 删一张便签：**顺便把它两端的关联线一起删掉**（AM-0008）。
///
/// 便签走了，挂在它身上的线就成了"悬空线"（端点在界面上找不到落点），
/// 所以在同一个事务里按 `-nid` 把线与便签一起清掉。返回值仍是**删掉的便签行数**，
/// 不把线的行数混进去 —— 调用方（前端）按"删没删到"判断，语义不能变。
pub fn board_note_del(c: &Connection, board: &str, nid: i64) -> Res<usize> {
    let tx = c.unchecked_transaction().map_err(e2s)?;
    let n = tx
        .execute(
            "DELETE FROM board_notes WHERE board = ?1 AND nid = ?2",
            params![board, nid],
        )
        .map_err(e2s)?;
    /* nid <= 0 时没有合法端点可言（便签 nid 恒为正），别拿它去负数空间误删图片的线 */
    if nid > 0 {
        tx.execute(
            "DELETE FROM board_links WHERE board = ?1 AND (a_key = ?2 OR b_key = ?2)",
            params![board, -nid],
        )
        .map_err(e2s)?;
    }
    tx.commit().map_err(e2s)?;
    Ok(n)
}

/* ------ 灵感板标注图层 ------ */

/// 一层标注。`payload` 原样交给前端解析（后端不认识任何几何）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct BoardAnnRow {
    pub aid: i64,
    /// 层级：小的先画（在下），大的后画（在上）
    pub z: i64,
    pub kind: String,
    /// 向量 JSON，坐标**相对本层原点**
    pub payload: String,
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

/// 一块板上的全部标注，按绘制顺序（z 升序、同 z 按创建顺序）返回 ——
/// 前端拿到就是这个顺序，直接按数组顺序渲染，不用再排一遍。
pub fn board_ann(c: &Connection, board: &str) -> Res<Vec<BoardAnnRow>> {
    let mut st = c
        .prepare(
            "SELECT aid, z, kind, payload, x, y, w, h
             FROM board_ann WHERE board = ?1 ORDER BY z, aid",
        )
        .map_err(e2s)?;
    let rows = st
        .query_map(params![board], |r| {
            Ok(BoardAnnRow {
                aid: r.get(0)?,
                z: r.get(1)?,
                kind: r.get(2)?,
                payload: r.get(3)?,
                x: r.get(4)?,
                y: r.get(5)?,
                w: r.get(6)?,
                h: r.get(7)?,
            })
        })
        .map_err(e2s)?;
    Ok(rows.flatten().collect())
}

/// 落一层新标注，返回发号后的 aid。
#[allow(clippy::too_many_arguments)]
pub fn board_ann_add(
    c: &Connection,
    board: &str,
    z: i64,
    kind: &str,
    payload: &str,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
) -> Res<i64> {
    let aid: i64 = c
        .query_row(
            "SELECT COALESCE(MAX(aid), 0) FROM board_ann WHERE board = ?1",
            params![board],
            |r| r.get(0),
        )
        .map_err(e2s)?;
    let aid = aid + 1;
    c.execute(
        "INSERT INTO board_ann (board, aid, z, kind, payload, x, y, w, h, updated_at)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
        params![board, aid, z, kind, payload, x, y, w, h, db::now_ts()],
    )
    .map_err(e2s)?;
    Ok(aid)
}

/// 挪位置 / 换层级。**不碰 payload**：坐标是相对本层的，所以拖动只改 x / y。
pub fn board_ann_update(
    c: &Connection,
    board: &str,
    aid: i64,
    x: f64,
    y: f64,
    z: i64,
) -> Res<usize> {
    c.execute(
        "UPDATE board_ann SET x = ?3, y = ?4, z = ?5, updated_at = ?6
         WHERE board = ?1 AND aid = ?2",
        params![board, aid, x, y, z, db::now_ts()],
    )
    .map_err(e2s)
}

/// 删一层（橡皮擦 / 图层行删除）。
pub fn board_ann_del(c: &Connection, board: &str, aid: i64) -> Res<usize> {
    c.execute(
        "DELETE FROM board_ann WHERE board = ?1 AND aid = ?2",
        params![board, aid],
    )
    .map_err(e2s)
}

/// 清空**这一块板**的全部标注（别的板不受影响）。
pub fn board_ann_clear(c: &Connection, board: &str) -> Res<usize> {
    c.execute("DELETE FROM board_ann WHERE board = ?1", params![board])
        .map_err(e2s)
}

/* ------ 灵感板关联线（AM-0008） ------ */

/// 线的端点挂在节点的哪条边上。
///
/// 四个值都要落库：同一个节点对，从右边出和从上边出画出来是两条完全不同的曲线，
/// 而"用户当时从哪条边拉出来的"是**意图**，拿几何反推不回来。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum LinkSide {
    L,
    R,
    T,
    B,
}

impl LinkSide {
    /// 归一：大小写不敏感（`"L"` / `"l"` 都认）。**其它输入一律 `Err`**，不静默兜底成 `R`
    /// —— 兜底会把一个前端 bug 变成"线总是从右边出"，那种错最难查。
    pub fn parse(s: &str) -> Res<LinkSide> {
        match s.trim().to_ascii_lowercase().as_str() {
            "l" => Ok(LinkSide::L),
            "r" => Ok(LinkSide::R),
            "t" => Ok(LinkSide::T),
            "b" => Ok(LinkSide::B),
            other => Err(format!("关联线端点方向不合法：{other}（只认 l / r / t / b）")),
        }
    }

    /// 落库用的字面量。前端 `LinkSide` 与这里必须一一对应（`l/r/t/b`）。
    pub fn as_str(self) -> &'static str {
        match self {
            LinkSide::L => "l",
            LinkSide::R => "r",
            LinkSide::T => "t",
            LinkSide::B => "b",
        }
    }
}

/// 一行关联线。**没有几何**：两个端点各自的盒子 + 侧向 + 锚点位置由前端现算控制点。
///
/// `a_t / b_t` 为 `None` = 这一端**自动**（每帧按最短点对现算）；`Some(v)` = 用户钉死的
/// 沿边位置（`0..=1`）。两个字段与 `a_side / b_side` 成对解读：手动端必须同时有 `side`。
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BoardLinkRow {
    pub lid: i64,
    pub a_key: i64,
    pub a_side: LinkSide,
    pub a_t: Option<f64>,
    pub b_key: i64,
    pub b_side: LinkSide,
    pub b_t: Option<f64>,
}

/// 一块板上的全部关联线，按 lid 升序（= 画出来的先后，稳定不抖）。
pub fn board_links(c: &Connection, board: &str) -> Res<Vec<BoardLinkRow>> {
    let mut st = c
        .prepare(
            "SELECT lid, a_key, a_side, a_t, b_key, b_side, b_t
             FROM board_links WHERE board = ?1 ORDER BY lid",
        )
        .map_err(e2s)?;
    let rows = st
        .query_map(params![board], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<f64>>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, Option<f64>>(6)?,
            ))
        })
        .map_err(e2s)?;
    let mut out: Vec<BoardLinkRow> = Vec::new();
    for row in rows {
        let (lid, a_key, a_side, a_t, b_key, b_side, b_t) = row.map_err(e2s)?;
        out.push(BoardLinkRow {
            lid,
            a_key,
            a_side: LinkSide::parse(&a_side)?,
            a_t: check_t("a_t", a_t)?,
            b_key,
            b_side: LinkSide::parse(&b_side)?,
            b_t: check_t("b_t", b_t)?,
        });
    }
    Ok(out)
}

/// 锚点位置的范围守卫。库里理论上不该出现越界值（写入侧已经拦过），
/// 但老库 / 手改库 / 老版本残留都可能带进来 —— 读的时候夹掉而不是报错，
/// 一个坏数字不该让整块板的线全部读不出来。
fn check_t(name: &str, v: Option<f64>) -> Res<Option<f64>> {
    match v {
        None => Ok(None),
        Some(x) if !x.is_finite() => Err(format!("关联线锚点 {name} 不是有限数：{x}")),
        Some(x) => Ok(Some(x.clamp(0.0, 1.0))),
    }
}

/// 落一条线。`lid = None`（或非正数）表示新建 → 一板内发号 `MAX(lid)+1`，返回最终 lid；
/// `lid = Some(n > 0)` 表示**改挂**：同一行 UPSERT，**不新增行**（拖端点换接就是这么落库的）。
///
/// `a_t / b_t` 是锚点位置：`None` = 这一端自动（最短连线），`Some(0..=1)` = 手动钉死。
/// 同一对节点**可以有任意多条线**（各自不同 lid）—— 表上没有 `(a_key,b_key)` 唯一约束，
/// 这是有意的：一个元素能接出无限条线，两条线也可以指向同一个目标。
///
/// 校验放在这里而不是靠 DB 的 `CHECK`：`CREATE TABLE IF NOT EXISTS` 不会给老库补约束，
/// 于是"新库拦得住、老库拦不住"——约束必须由代码统一守。
#[allow(clippy::too_many_arguments)]
pub fn board_link_put(
    c: &Connection,
    board: &str,
    lid: Option<i64>,
    a_key: i64,
    a_side: LinkSide,
    a_t: Option<f64>,
    b_key: i64,
    b_side: LinkSide,
    b_t: Option<f64>,
) -> Res<i64> {
    if a_key == b_key {
        return Err("关联线两端不能是同一个节点".into());
    }
    if a_key == 0 || b_key == 0 {
        return Err("关联线的端点 key 不能是 0".into());
    }
    /* 越界**拒绝**（不静默夹断）：夹断会把"前端算出了负的 t"这种 bug 变成
       "线总是贴在第一端"，跟 `LinkSide::parse` 不兜底同一个理由。 */
    for (name, v) in [("a_t", a_t), ("b_t", b_t)] {
        if let Some(x) = v {
            if !x.is_finite() || !(0.0..=1.0).contains(&x) {
                return Err(format!("关联线锚点 {name} 超出 0..1：{x}"));
            }
        }
    }
    let lid = match lid {
        Some(n) if n > 0 => n,
        _ => {
            let max: i64 = c
                .query_row(
                    "SELECT COALESCE(MAX(lid), 0) FROM board_links WHERE board = ?1",
                    params![board],
                    |r| r.get(0),
                )
                .map_err(e2s)?;
            max + 1
        }
    };
    c.execute(
        "INSERT INTO board_links (board, lid, a_key, a_side, a_t, b_key, b_side, b_t, updated_at)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)
         ON CONFLICT(board, lid) DO UPDATE SET
           a_key=excluded.a_key, a_side=excluded.a_side, a_t=excluded.a_t,
           b_key=excluded.b_key, b_side=excluded.b_side, b_t=excluded.b_t,
           updated_at=excluded.updated_at",
        params![
            board,
            lid,
            a_key,
            a_side.as_str(),
            a_t,
            b_key,
            b_side.as_str(),
            b_t,
            db::now_ts()
        ],
    )
    .map_err(e2s)?;
    Ok(lid)
}

/// 删一条线（点选中 + `Delete` / 右键删除）。
pub fn board_link_del(c: &Connection, board: &str, lid: i64) -> Res<usize> {
    c.execute(
        "DELETE FROM board_links WHERE board = ?1 AND lid = ?2",
        params![board, lid],
    )
    .map_err(e2s)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("am-reg-{}-{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn libs_and_tags_roundtrip() {
        let d = tmp("tags");
        let c = open(&d.join("index.db")).unwrap();

        assert_eq!(lib_count(&c).unwrap(), 0);
        let a = add_lib(&c, "E:/lib-a", "libs/lib-1.db").unwrap();
        let b = add_lib(&c, "E:/lib-b", "libs/lib-2.db").unwrap();
        assert_ne!(a, b);
        // 重复登记：同一库根只留一行（不能因为用户点两次"添加"就多出一个库）
        let a2 = add_lib(&c, "E:/lib-a", "libs/lib-1.db").unwrap();
        assert_eq!(a, a2);
        assert_eq!(lib_count(&c).unwrap(), 2);
        assert_eq!(lib_roots(&c).unwrap(), vec!["E:/lib-a", "E:/lib-b"]);

        // 标签：颜色白名单 + 分组 + 自动规则
        let id = ensure_tag(&c, "客户稿").unwrap();
        assert!(validate_color(Some("neon")).is_err());
        set_tag_color(&c, "客户稿", Some(" Blue ")).unwrap();
        set_tag_group(&c, "客户稿", Some("客户")).unwrap();
        let rule = AutoRule { ext: vec!["psd".into()], ..Default::default() };
        set_tag_rule(&c, "客户稿", Some(&rule)).unwrap();

        let meta = tags_meta(&c).unwrap();
        assert_eq!(meta.len(), 1);
        assert_eq!(meta[0].id, id);
        assert_eq!(meta[0].color.as_deref(), Some("blue"));
        assert_eq!(meta[0].group.as_deref(), Some("客户"));
        assert!(parse_rule(meta[0].rule.as_deref().unwrap()).unwrap().ext == vec!["psd"]);

        // 空规则 = 清掉（否则筛这个标签会永远 0 结果）
        set_tag_rule(&c, "客户稿", Some(&AutoRule::default())).unwrap();
        assert!(tags_meta(&c).unwrap()[0].rule.is_none());

        assert!(validate_tag_name("fmt:jpg").is_err());
        assert!(validate_tag_name("  ").is_err());

        // 删库行不碰别的库
        remove_lib_row(&c, "E:/lib-a").unwrap();
        assert_eq!(lib_roots(&c).unwrap(), vec!["E:/lib-b"]);

        let _ = std::fs::remove_dir_all(&d);
    }

    /// 便签：发号、改写、删、**板之间互不串**
    #[test]
    fn board_notes_roundtrip() {
        let d = tmp("notes");
        let c = open(&d.join("index.db")).unwrap();

        let a = board_note_put(&c, "tag:参考", None, 10.0, 20.0, 240.0, 120.0, "第一张", None)
            .unwrap();
        let b = board_note_put(&c, "tag:参考", None, 30.0, 40.0, 240.0, 90.0, "第二张", None)
            .unwrap();
        assert!(b > a, "新便签要拿到更大的 nid");

        let rows = board_notes(&c, "tag:参考").unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].text, "第一张");
        assert_eq!(rows[1].x, 30.0);
        assert_eq!(rows[0].grp, 0, "新建便签默认没打组");
        assert!(!rows[0].vert, "新建/老库便签默认横排（vert = 0）");
        assert!(rows[0].font.is_empty() && rows[0].fs == 0.0, "默认外观为空");

        // 同一个 nid 再写一次 = 更新，不是多一行
        board_note_put(&c, "tag:参考", Some(a), 11.0, 21.0, 260.0, 140.0, "改过", None).unwrap();
        let rows = board_notes(&c, "tag:参考").unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].text, "改过");
        assert_eq!(rows[0].w, 260.0);

        // 外观单独写：字体 / 字号 / 颜色 / 加粗 / **竖排** 都要原样回来
        board_note_put(
            &c,
            "tag:参考",
            Some(a),
            11.0,
            21.0,
            260.0,
            140.0,
            "改过",
            Some(("Microsoft YaHei", 31.5, "#ffcc00", true, true)),
        )
        .unwrap();
        let rows = board_notes(&c, "tag:参考").unwrap();
        assert_eq!(rows[0].font, "Microsoft YaHei");
        assert_eq!(rows[0].fs, 31.5);
        assert_eq!(rows[0].color, "#ffcc00");
        assert!(rows[0].bold);
        assert!(rows[0].vert, "竖排标记要落盘并读回来");

        // 只挪位置（look = None）不许把外观冲掉
        board_note_put(&c, "tag:参考", Some(a), 12.0, 22.0, 260.0, 140.0, "改过", None).unwrap();
        let rows = board_notes(&c, "tag:参考").unwrap();
        assert_eq!(rows[0].font, "Microsoft YaHei", "只挪位置不该重置字体");
        assert_eq!(rows[0].fs, 31.5);
        assert!(rows[0].vert, "只挪位置不该把竖排改回横排");

        // 打组：图片 gid 为正、便签 nid 取负；解组写回 0
        let g = board_group_set(&c, "tag:参考", &[7, -a], -1).unwrap();
        assert!(g > 0);
        let rows = board_notes(&c, "tag:参考").unwrap();
        assert_eq!(rows[0].grp, g, "便签要进同一个组");
        assert_eq!(rows[1].grp, 0, "没点的便签不许跟着进组");
        board_group_set(&c, "tag:参考", &[7, -a], 0).unwrap();
        assert_eq!(board_notes(&c, "tag:参考").unwrap()[0].grp, 0, "解组后回到 0");

        // 别的板看不到这条
        assert!(board_notes(&c, "snap:7").unwrap().is_empty());
        // 别的板上发的号从 1 重新开始
        let o = board_note_put(&c, "snap:7", None, 0.0, 0.0, 240.0, 120.0, "别的板", None)
            .unwrap();
        assert_eq!(o, 1);

        assert_eq!(board_note_del(&c, "tag:参考", a).unwrap(), 1);
        assert_eq!(board_notes(&c, "tag:参考").unwrap().len(), 1);
        assert_eq!(board_note_del(&c, "tag:参考", a).unwrap(), 0);

        let _ = std::fs::remove_dir_all(&d);
    }

    /// 标注图层：发号、按 z 排序、挪位置、换层级、删、清空、**板之间互不串**
    #[test]
    fn board_ann_roundtrip() {
        let d = tmp("ann");
        let c = open(&d.join("index.db")).unwrap();

        let a = board_ann_add(&c, "tag:参考", 1, "rect", r#"{"t":"rect"}"#, 10.0, 20.0, 100.0, 50.0)
            .unwrap();
        let b = board_ann_add(&c, "tag:参考", 2, "text", r#"{"t":"text"}"#, 0.0, 0.0, 40.0, 20.0)
            .unwrap();
        assert!(b > a, "新标注要拿到更大的 aid");

        let rows = board_ann(&c, "tag:参考").unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].kind, "rect");
        assert_eq!(rows[0].payload, r#"{"t":"rect"}"#);
        assert_eq!(rows[0].x, 10.0);
        assert_eq!(rows[1].z, 2, "读回来按 z 升序（先画的在前）");

        // 挪位置 + 换层级：payload 保持原样，排序跟着 z 走
        assert_eq!(board_ann_update(&c, "tag:参考", a, 30.0, 40.0, 9).unwrap(), 1);
        let rows = board_ann(&c, "tag:参考").unwrap();
        assert_eq!(rows[1].aid, a, "z 变大就排到后面（画在上层）");
        assert_eq!(rows[1].x, 30.0);
        assert_eq!(rows[1].payload, r#"{"t":"rect"}"#, "换层级不许动几何");

        // 别的板看不到、发号各自从 1 开始
        assert!(board_ann(&c, "snap:1").unwrap().is_empty());
        let o = board_ann_add(&c, "snap:1", 1, "pen", "{}", 0.0, 0.0, 1.0, 1.0).unwrap();
        assert_eq!(o, 1);

        // 删一层；清空只清这块板
        assert_eq!(board_ann_del(&c, "tag:参考", a).unwrap(), 1);
        assert_eq!(board_ann_del(&c, "tag:参考", a).unwrap(), 0);
        assert_eq!(board_ann_clear(&c, "tag:参考").unwrap(), 1);
        assert!(board_ann(&c, "tag:参考").unwrap().is_empty());
        assert_eq!(board_ann(&c, "snap:1").unwrap().len(), 1, "清空不许碰到别的板");

        let _ = std::fs::remove_dir_all(&d);
    }

    /// 关联线：发号递增、按 lid 升序读回、**改挂不新增行**、板之间互不串、删
    #[test]
    fn board_links_roundtrip() {
        let d = tmp("links");
        let c = open(&d.join("index.db")).unwrap();

        // key 正 = 图片 gid，负 = 便签 nid 取负（两个 id 空间天然不相交）
        let a = board_link_put(&c, "tag:参考", None, 7, LinkSide::R, None, -3, LinkSide::L, None).unwrap();
        let b = board_link_put(&c, "tag:参考", None, 7, LinkSide::T, None, 9, LinkSide::B, None).unwrap();
        assert!(b > a, "新线要拿到更大的 lid");

        let rows = board_links(&c, "tag:参考").unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].lid, a);
        assert_eq!(rows[0].a_key, 7);
        assert_eq!(rows[0].a_side, LinkSide::R);
        assert_eq!(rows[0].b_key, -3);
        assert_eq!(rows[0].b_side, LinkSide::L);
        assert_eq!(rows[0].a_t, None, "新建默认两端自动（最短连线）");
        assert_eq!(rows[0].b_t, None);
        assert!(rows[0].lid < rows[1].lid, "读回来按 lid 升序");

        // 改挂（拖端点换接）：同一个 lid 只换端点，**行数不变**
        let same = board_link_put(&c, "tag:参考", Some(a), 7, LinkSide::R, None, 11, LinkSide::T, None).unwrap();
        assert_eq!(same, a, "改挂要返回同一个 lid");
        let rows = board_links(&c, "tag:参考").unwrap();
        assert_eq!(rows.len(), 2, "改挂不许新增行");
        assert_eq!(rows[0].b_key, 11, "改挂后两端要已换");
        assert_eq!(rows[0].b_side, LinkSide::T);

        // 手动钉住 b 端位置：t 落库、`a_t` 仍是自动
        board_link_put(&c, "tag:参考", Some(a), 7, LinkSide::R, None, 11, LinkSide::T, Some(0.25)).unwrap();
        let rows = board_links(&c, "tag:参考").unwrap();
        assert_eq!(rows[0].b_t, Some(0.25), "手动位置必须落库");
        assert_eq!(rows[0].a_t, None, "只钉一端时另一端仍自动");
        // 恢复自动 = 写回 NULL（同一行 UPSERT，不是新建一条）
        board_link_put(&c, "tag:参考", Some(a), 7, LinkSide::R, None, 11, LinkSide::T, None).unwrap();
        assert_eq!(board_links(&c, "tag:参考").unwrap()[0].b_t, None, "写 NULL 能清掉手动位置");

        // 分板隔离：另一块板看不见，发号也从 1 重新开始
        assert!(board_links(&c, "tag:别的").unwrap().is_empty());
        let o = board_link_put(&c, "tag:别的", None, 1, LinkSide::R, None, 2, LinkSide::R, None).unwrap();
        assert_eq!(o, 1);

        // 删一条；同一条再删返回 0；删线不许碰别的板
        assert_eq!(board_link_del(&c, "tag:参考", b).unwrap(), 1);
        assert_eq!(board_links(&c, "tag:参考").unwrap().len(), 1);
        assert_eq!(board_link_del(&c, "tag:参考", b).unwrap(), 0);
        assert_eq!(board_links(&c, "tag:别的").unwrap().len(), 1);

        let _ = std::fs::remove_dir_all(&d);
    }

    /// 自连 / 端点 0 必须被拒；侧向解析大小写归一，别的输入一律 Err（不静默兜底）
    #[test]
    fn board_link_rejects_self_and_bad_side() {
        let d = tmp("linkbad");
        let c = open(&d.join("index.db")).unwrap();

        assert!(
            board_link_put(&c, "tag:参考", None, 5, LinkSide::R, None, 5, LinkSide::L, None).is_err(),
            "不许自连"
        );
        assert!(board_link_put(&c, "tag:参考", None, 0, LinkSide::R, None, 5, LinkSide::L, None).is_err());
        assert!(board_link_put(&c, "tag:参考", None, 5, LinkSide::R, None, 0, LinkSide::L, None).is_err());
        assert!(board_links(&c, "tag:参考").unwrap().is_empty(), "被拒的线一条都不许留下");

        assert_eq!(LinkSide::parse("L").unwrap(), LinkSide::L, "大小写归一");
        assert_eq!(LinkSide::parse("r").unwrap(), LinkSide::R);
        assert_eq!(LinkSide::parse(" T ").unwrap(), LinkSide::T);
        assert_eq!(LinkSide::parse("b").unwrap(), LinkSide::B);
        assert!(LinkSide::parse("x").is_err());
        assert!(LinkSide::parse("").is_err());
        assert_eq!(LinkSide::L.as_str(), "l");
        assert_eq!(LinkSide::R.as_str(), "r");
        assert_eq!(LinkSide::T.as_str(), "t");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// 锚点位置越界必须**拒绝**（不静默夹断）；同一对节点可以挂任意多条线（无限连接）
    #[test]
    fn board_link_anchor_guard_and_unbounded() {
        let d = tmp("linkanchor");
        let c = open(&d.join("index.db")).unwrap();

        // 越界 / NaN / inf 一律 Err，且一条都不留下
        for bad in [-0.001_f64, 1.001, f64::NAN, f64::INFINITY] {
            assert!(
                board_link_put(&c, "tag:参考", None, 7, LinkSide::R, None, 9, LinkSide::L, Some(bad)).is_err(),
                "a_t 越界应被拒：{bad}"
            );
            assert!(
                board_link_put(&c, "tag:参考", None, 7, LinkSide::R, None, 9, LinkSide::L, Some(bad)).is_err(),
                "b_t 越界应被拒：{bad}"
            );
        }
        assert!(board_links(&c, "tag:参考").unwrap().is_empty(), "被拒的线一条都不许留下");

        // 边界值 0 / 1 是合法的（角点就是 t=0 与 t=1）
        board_link_put(&c, "tag:参考", None, 7, LinkSide::T, Some(1.0), 9, LinkSide::B, Some(0.0)).unwrap();

        // **同一对节点连 5 条**：表上不设 (a_key,b_key) 唯一约束，一个元素能接出无限条线
        for i in 0..5 {
            board_link_put(&c, "tag:参考", None, 7, LinkSide::R, None, 9, LinkSide::L, Some(i as f64 / 4.0)).unwrap();
        }
        let rows = board_links(&c, "tag:参考").unwrap();
        assert_eq!(rows.len(), 6, "同一对节点允许多条线，不许被 UPSERT 吃掉");
        assert_eq!(rows[0].a_t, Some(1.0), "角点 t=1 要原样读回");
        assert_eq!(rows[0].b_t, Some(0.0), "角点 t=0 要原样读回");
        // 多条线的 lid 必须各不相同（否则前端 `key={L.lid}` 会撞）
        let mut lids: Vec<i64> = rows.iter().map(|r| r.lid).collect();
        lids.sort_unstable();
        lids.dedup();
        assert_eq!(lids.len(), 6, "lid 必须唯一");

        let _ = std::fs::remove_dir_all(&d);
    }

    /// 删便签要级联删掉以它为端点的线，**但不许多删**（图↔图那条必须活着）
    #[test]
    fn board_note_del_cascades_links() {
        let d = tmp("linkcascade");
        let c = open(&d.join("index.db")).unwrap();

        let nid = board_note_put(&c, "tag:参考", None, 0.0, 0.0, 240.0, 120.0, "框", None).unwrap();
        assert_eq!(nid, 1);
        // 便签分别当 a 端、b 端各一条；外加一条"图↔图"的线当对照
        board_link_put(&c, "tag:参考", None, -nid, LinkSide::R, None, 7, LinkSide::L, None).unwrap();
        board_link_put(&c, "tag:参考", None, 9, LinkSide::T, None, -nid, LinkSide::B, None).unwrap();
        board_link_put(&c, "tag:参考", None, 7, LinkSide::R, None, 9, LinkSide::L, None).unwrap();
        assert_eq!(board_links(&c, "tag:参考").unwrap().len(), 3);

        assert_eq!(
            board_note_del(&c, "tag:参考", nid).unwrap(),
            1,
            "返回值仍是删掉的**便签**行数，不许把线的行数混进去"
        );
        assert!(board_notes(&c, "tag:参考").unwrap().is_empty());
        let rows = board_links(&c, "tag:参考").unwrap();
        assert_eq!(rows.len(), 1, "只该剩下图↔图那条");
        assert_eq!(rows[0].a_key, 7);
        assert_eq!(rows[0].b_key, 9, "不许顺手多删无关的线");

        // 再删一遍：便签已经没了，剩下的线也不许被误伤
        assert_eq!(board_note_del(&c, "tag:参考", nid).unwrap(), 0);
        assert_eq!(board_links(&c, "tag:参考").unwrap().len(), 1);

        let _ = std::fs::remove_dir_all(&d);
    }

    /// 老库升级：只有三张板表（连 grp / 字体那些列都没有）的老库，`open()` 之后
    /// `board_links` 必须已存在且为空，三张老表的行数一个不变
    #[test]
    fn old_reg_db_upgrades_link_table() {
        let d = tmp("linkupgrade");
        let path = d.join("index.db");
        {
            let old = db::open_raw(&path).unwrap();
            old.execute_batch(
                r#"
CREATE TABLE board_items (
  board TEXT NOT NULL, gid INTEGER NOT NULL,
  x REAL NOT NULL, y REAL NOT NULL, w REAL NOT NULL, h REAL NOT NULL,
  updated_at INTEGER NOT NULL, PRIMARY KEY (board, gid)
) WITHOUT ROWID;
CREATE TABLE board_notes (
  board TEXT NOT NULL, nid INTEGER NOT NULL,
  x REAL NOT NULL, y REAL NOT NULL, w REAL NOT NULL, h REAL NOT NULL,
  text TEXT NOT NULL DEFAULT '', updated_at INTEGER NOT NULL, PRIMARY KEY (board, nid)
) WITHOUT ROWID;
CREATE TABLE board_ann (
  board TEXT NOT NULL, aid INTEGER NOT NULL, z INTEGER NOT NULL DEFAULT 0,
  kind TEXT NOT NULL, payload TEXT NOT NULL,
  x REAL NOT NULL DEFAULT 0, y REAL NOT NULL DEFAULT 0,
  w REAL NOT NULL DEFAULT 0, h REAL NOT NULL DEFAULT 0,
  updated_at INTEGER NOT NULL, PRIMARY KEY (board, aid)
) WITHOUT ROWID;
"#,
            )
            .unwrap();
            old.execute(
                "INSERT INTO board_items (board, gid, x, y, w, h, updated_at)
                 VALUES ('tag:老', 7, 1.0, 2.0, 3.0, 4.0, 1)",
                [],
            )
            .unwrap();
            old.execute(
                "INSERT INTO board_notes (board, nid, x, y, w, h, text, updated_at)
                 VALUES ('tag:老', 1, 0.0, 0.0, 240.0, 120.0, '老便签', 1)",
                [],
            )
            .unwrap();
            old.execute(
                "INSERT INTO board_ann (board, aid, z, kind, payload, x, y, w, h, updated_at)
                 VALUES ('tag:老', 1, 1, 'pen', '{}', 0.0, 0.0, 1.0, 1.0, 1)",
                [],
            )
            .unwrap();
        }

        let c = open(&path).unwrap();
        let n: i64 = c
            .query_row("SELECT count(*) FROM board_links", [], |r| r.get(0))
            .expect("老库打开后必须能查 board_links");
        assert_eq!(n, 0, "补建出来的是空表");
        let count = |table: &str| -> i64 {
            c.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
                .unwrap()
        };
        assert_eq!(count("board_items"), 1, "老数据一行不许少");
        assert_eq!(count("board_notes"), 1);
        assert_eq!(count("board_ann"), 1);

        // 补建出来的表跟新库同构：能直接读、能直接写
        assert!(board_links(&c, "tag:老").unwrap().is_empty());
        let lid = board_link_put(&c, "tag:老", None, 7, LinkSide::R, None, -1, LinkSide::L, None).unwrap();
        assert_eq!(lid, 1);
        assert_eq!(board_links(&c, "tag:老").unwrap().len(), 1);

        let _ = std::fs::remove_dir_all(&d);
    }

    /// **最关键的迁移路径**：AM-0008 初版的库已经有 `board_links` 表，但没有 `a_t / b_t`。
    /// `CREATE TABLE IF NOT EXISTS` 对已存在的表**什么都不做**，所以只能靠 `add_col` 补。
    /// 补出来的列必须是 NULL = 自动 —— 老线升级后直接享受"最短连线"，用户不用重连。
    #[test]
    fn link_table_without_anchor_cols_upgrades() {
        let d = tmp("linkcols");
        let path = d.join("index.db");
        {
            let old = db::open_raw(&path).unwrap();
            // AM-0008 初版的原样结构（只有 side，没有 t）
            old.execute_batch(
                "CREATE TABLE board_links (
                   board TEXT NOT NULL, lid INTEGER NOT NULL,
                   a_key INTEGER NOT NULL, a_side TEXT NOT NULL DEFAULT 'r',
                   b_key INTEGER NOT NULL, b_side TEXT NOT NULL DEFAULT 'r',
                   updated_at INTEGER NOT NULL, PRIMARY KEY (board, lid)
                 ) WITHOUT ROWID;
                 INSERT INTO board_links (board, lid, a_key, a_side, b_key, b_side, updated_at)
                 VALUES ('tag:老', 1, 7, 't', -3, 'b', 1);",
            )
            .unwrap();
        }

        let c = open(&path).unwrap();
        let cols = columns(&c, "board_links").unwrap().expect("补列后表必须还在");
        assert!(cols.iter().any(|x| x == "a_t"), "a_t 必须被补上");
        assert!(cols.iter().any(|x| x == "b_t"), "b_t 必须被补上");

        let rows = board_links(&c, "tag:老").unwrap();
        assert_eq!(rows.len(), 1, "老线一行不许少");
        assert_eq!(rows[0].a_key, 7);
        assert_eq!(rows[0].a_side, LinkSide::T);
        assert_eq!(rows[0].a_t, None, "补出来的 t 是 NULL = 自动（最短连线）");
        assert_eq!(rows[0].b_t, None);

        // 补列之后能正常写手动位置（证明 ALTER 出来的列可读可写）
        board_link_put(&c, "tag:老", Some(1), 7, LinkSide::T, Some(0.75), -3, LinkSide::B, Some(0.1)).unwrap();
        let rows = board_links(&c, "tag:老").unwrap();
        assert_eq!(rows[0].a_t, Some(0.75));
        assert_eq!(rows[0].b_t, Some(0.1));
        assert_eq!(rows.len(), 1, "改挂不许新增行");

        let _ = std::fs::remove_dir_all(&d);
    }
}
