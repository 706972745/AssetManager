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

/* 0.8：旧分类模型（`tags` / `tag_groups` / `snapshots` / `snapshot_items` /
   `collections` / `collection_assets`）已从注册库整批删除。分类只有一份，
   落在同一张 `index.db` 里的 `shelves` / `shelf_items` / `shelf_groups`
   （DDL 与全部索引在 `crate::shelf::SCHEMA`，由 `shelf::ensure_schema` 幂等建）。
   为什么不再"注册库一份 + 各库一份"：分类是**全局视图**（施工图 §3.3），
   按库拆开会让同名标签在侧栏出现 N 次。 */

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
  /* 旋转角度（AM-0014）：**绕盒子中心**的度数（屏幕坐标系：正 = 顺时针，CSS `rotate(deg)` 同一口径）。
     0 = 不旋转（默认）；只有图片这一层有旋转（便签 / 组 / 标注不转）。
     它不改 x/y/w/h —— x/y 仍是**未旋转**盒子的左上角，旋转只绕着它自己的中心转。 */
  rot REAL NOT NULL DEFAULT 0,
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
  /* 旋转角（AM-0020）：绕便签盒子中心的度数（屏幕坐标系：正 = 顺时针，CSS `rotate(deg)` 同一口径）。
     0 = 不旋转（默认）；只改角度，**不改 x/y/w/h / 文字 / 外观**。
     老库由 `open()` 的 `add_col` 补出来是 0 —— 老便签读出来与升级前逐像素一致。 */
  rot REAL NOT NULL DEFAULT 0,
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
  /* 线色（AM-0014）：`''` = 默认（前端用 `var(--accent)`），`#rrggbb` = 用户自选。
     只影响描边与箭头，不改任何几何；`--link-hot-*` 反向高亮仍然优先覆盖它（前端口径）。 */
  color TEXT NOT NULL DEFAULT '',
  updated_at INTEGER NOT NULL,
  PRIMARY KEY (board, lid)
) WITHOUT ROWID;

/* 库墓碑（0.8，施工图 §3.2）：记住"这个 lib_id 曾经是哪个根目录"。
   - 缺成员（占位）要能说清"这张图原属 D:\素材\2023（已移除）"，而不是"库 #3"；
   - 重新添加同一个根目录时优先复用这个 id → 同一批 gid 复活 → 分类零操作复活；
   - **`removed_at` 是「清无主占位」的时间闸门**（附录 A5 条件 ②：墓碑满 30 天才清
     `LibGone` 占位），所以它必须是"移除那一刻"的真实时间，不许用 `updated_at` 之类代替。
   为什么不只靠用户磁盘上的 `.AssetManager/lib.json`：那个文件在**用户的文件夹**里，
   用户完全可能把整个文件夹删了/搬了；墓碑在全局库里，是软件自己的记忆，更可靠。 */
CREATE TABLE IF NOT EXISTS lib_tombstones (
  /* 主键列名是 `id`（**不是** `lib_id`）：施工图 §3.2 的 DDL 就是 `id INTEGER PRIMARY KEY`，
     而 0.8 W2/W3 已经落地的两个写入/读取点都按 `id` 写
     （`lib_remove.rs:342` 的 `INSERT OR REPLACE`、`shelf_detach.rs:554/569/590`）。
     改名的收益是"更清楚"，代价是那三处要一起改 —— 本批纪律是只加不删，所以沿用地设计口径。 */
  id         INTEGER PRIMARY KEY,          -- 原 lib id
  root       TEXT NOT NULL,
  name       TEXT NOT NULL DEFAULT '',     -- 展示用（根目录名）
  removed_at INTEGER NOT NULL
);
/* 唯一索引（按 `root`）**不写进这段批量脚本**：老库里万一已经有两条同 root 的墓碑，
   `CREATE UNIQUE INDEX` 会失败 —— 而它在 `execute_batch` 里失败会让**整个 REG_SCHEMA
   回滚、软件直接打不开**。所以它放在 `open()` 里单独建、失败只留一行痕迹（见那里的注释）。 */

"#;

pub struct LibRow {
    pub id: i64,
    pub root: String,
    pub file: String,
}

pub fn open(path: &Path) -> Res<Connection> {
    let c = db::open_raw(path)?;
    c.execute_batch(REG_SCHEMA).map_err(e2s)?;
    /* 0.8 删掉的两张旧表（`tags` / `collection_assets`）以前在这里条件建索引：
       老库的列可能不一样，直接建索引会让启动报 `no such column`。现在表本身没了，
       那两段也一起删 —— 启动路径上少两次失败机会。 */
    /* 灵感板的组与文字外观（0.4.17）：`CREATE TABLE IF NOT EXISTS` 不会给老表补列，
       老库必须在打开时补上，否则 `SELECT grp` 直接报 `no such column`。
       补列只加不改、全部带默认值 —— 老数据落进去就是"没打组 / 默认外观"。 */
    add_col(&c, "board_items", "grp", "grp INTEGER NOT NULL DEFAULT 0")?;
    /* AM-0014：图片旋转角（绕盒子中心）。老库补出来一律 **0 = 不旋转**，
       读出来与老版逐像素一致（不转的图 `transform` 根本不写）。 */
    add_col(&c, "board_items", "rot", "rot REAL NOT NULL DEFAULT 0")?;
    add_col(&c, "board_notes", "grp", "grp INTEGER NOT NULL DEFAULT 0")?;
    add_col(&c, "board_notes", "font", "font TEXT NOT NULL DEFAULT ''")?;
    add_col(&c, "board_notes", "fs", "fs REAL NOT NULL DEFAULT 0")?;
    add_col(&c, "board_notes", "color", "color TEXT NOT NULL DEFAULT ''")?;
    add_col(&c, "board_notes", "bold", "bold INTEGER NOT NULL DEFAULT 0")?;
    /* 老库补列后一律 `vert = 0`：以前写下的便签本来就是横排，读出来语义不变。 */
    add_col(&c, "board_notes", "vert", "vert INTEGER NOT NULL DEFAULT 0")?;
    /* AM-0020：便签旋转角（绕盒子中心）。老库补出来一律 **0 = 不旋转** ——
       老便签读出来与升级前逐像素一致（不转的便签 `transform` 根本不写）。 */
    add_col(&c, "board_notes", "rot", "rot REAL NOT NULL DEFAULT 0")?;
    /* 关联线的锚点位置（0.6.x）：AM-0008 初版只有 `a_side / b_side`（边中点），
       这版加了 `a_t / b_t`（沿边归一化位置）。老库补出来是 **NULL = 自动**，
       正好等于"两端都走最短连线"的新默认行为 —— 老线升级后自动变聪明，不需要用户重连。 */
    add_col(&c, "board_links", "a_t", "a_t REAL")?;
    add_col(&c, "board_links", "b_t", "b_t REAL")?;
    /* AM-0014：关联线自定义颜色。老库补出来一律 `''` = 默认强调色（`var(--accent)`），
       老线升级后观感一点不变。 */
    add_col(&c, "board_links", "color", "color TEXT NOT NULL DEFAULT ''")?;
    /* 库墓碑的唯一索引（0.8）：**单独建、失败不算致命**。
       为什么不能放进 `REG_SCHEMA`：`execute_batch` 里任何一句失败都会让整批回滚 →
       打开数据库这一步就报错，软件直接起不来。而"老库里已经有两条同 root 的墓碑"
       完全可能（0.8 早期的构建写过一个没有唯一约束的版本）。
       失败了也不影响正确性：`put_tombstone` 用 `INSERT OR REPLACE`，
       `tombstones()` 按 `removed_at` 排序，重复行最多让清单里多一条。 */
    if let Err(e) = c.execute(
        "CREATE UNIQUE INDEX IF NOT EXISTS ux_tomb_root ON lib_tombstones(root)",
        [],
    ) {
        eprintln!("[AssetManager] 建 lib_tombstones 唯一索引失败（不影响启动）：{e}");
    }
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

/* ------------------------------------------------------------------ 分组 */

#[derive(Debug, Clone, serde::Serialize)]
pub struct CollRow {
    pub id: i64,
    pub name: String,
    /// **原始成员数**（含已经被删掉 / 丢失的素材）。界面上的数字由 `shelf_resolve::stats`
    /// 用真实存在的素材重算，不直接信这个 —— 见那里的注释。
    pub count: i64,
    pub created_at: i64,
}

/* ------------------------------------------------------------------ 灵感板摆位 */

/// 一块板上记下来的摆位：`(gid, x, y, w, h, grp, rot)`。
///
/// 只是"上次摆哪儿"的记忆 —— 板上的图被删了 / 换库了，这一行就自然对不上，
/// 调用方按 gid 过滤即可，**不要**因为对不上而删行（图可能只是暂时不在）。
///
/// AM-0014：末尾多一列 `rot`（绕盒子中心的旋转角，度；0 = 不旋转）。
/// 老库由 `open()` 的 `add_col` 补出来是 0，所以存量数据读出来与原版完全一致。
pub fn board_layout(
    c: &Connection,
    board: &str,
) -> Res<Vec<(i64, f64, f64, f64, f64, i64, f64)>> {
    let mut st = c
        .prepare("SELECT gid, x, y, w, h, grp, rot FROM board_items WHERE board = ?1")
        .map_err(e2s)?;
    let rows = st
        .query_map(params![board], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, f64>(1)?,
                r.get::<_, f64>(2)?,
                r.get::<_, f64>(3)?,
                r.get::<_, f64>(4)?,
                r.get::<_, i64>(5)?,
                r.get::<_, f64>(6)?,
            ))
        })
        .map_err(e2s)?;
    let mut out = Vec::new();
    for row in rows {
        let Ok((gid, x, y, w, h, grp, rot)) = row else {
            continue;
        };
        /* 读侧容错：手改库留下 NaN / ∞ 时按 0（不旋转）处理，别让整块板读不出来 */
        let rot = if rot.is_finite() { rot } else { 0.0 };
        out.push((gid, x, y, w, h, grp, rot));
    }
    Ok(out)
}

/// **只**写旋转角（AM-0014）：`rows = [(gid, rot_deg), …]`，一个事务。
///
/// 为什么不复用 `board_place`：它是 UPSERT（会给不存在的 gid **建行**，缺的 w/h 没有意义），
/// 而旋转永远发生在"这一格已经摆好了"之后 —— 这里只 UPDATE，返回真正改到的行数
/// （前端据此判断"这一格还在不在板上"，不会凭旋转凭空造出 0 尺寸的行）。
///
/// 角度规整：**有限数**才收（NaN / Inf 一律 Err —— 落库后 `transform` 会变不可预测），
/// 然后归一化到 `(-180, 180]`（`-180` 折成 `+180`），并把 `-0` 收成 `0`。
/// 归一是**后端做的**：否则前端 `rotate(720deg)` 与 `rotate(0deg)` 存进去是两个数、
/// 读回来 `rot !== 0` 却又看不出转了 —— 判"要不要写 transform"那一处就会抖。
pub fn board_rot_put(c: &Connection, board: &str, rows: &[(i64, f64)]) -> Res<usize> {
    if rows.is_empty() {
        return Ok(0);
    }
    let now = db::now_ts();
    let tx = c.unchecked_transaction().map_err(e2s)?;
    let mut n = 0usize;
    {
        let mut st = tx
            .prepare("UPDATE board_items SET rot = ?3, updated_at = ?4 WHERE board = ?1 AND gid = ?2")
            .map_err(e2s)?;
        for &(gid, rot) in rows {
            let v = norm_rot(rot)?;
            n += st
                .execute(params![board, gid, v, now])
                .map_err(e2s)?;
        }
    }
    tx.commit().map_err(e2s)?;
    Ok(n)
}

/// 旋转角归一化：有限数 → `(-180, 180]`（`-180 → 180`），`-0.0 → 0.0`。
///
/// 生产者在 `board_rot_put` 里（写入前）。读侧的 NaN / ∞ 容错在 `board_layout` 里就地做
/// （按 0 处理）—— 那里不该为脏数据报错，一个坏数字不许让整块板读不出来。
pub fn norm_rot(rot: f64) -> Res<f64> {
    if !rot.is_finite() {
        return Err(format!("旋转角不是有限数：{rot}"));
    }
    /* `% 360` 保留符号（Rust 的 f64 取余与 C 同号），所以先移到 [0,360) 再挪到 (-180,180] */
    let mut a = rot % 360.0;
    if a <= -180.0 {
        a += 360.0;
    } else if a > 180.0 {
        a -= 360.0;
    }
    /* `-0.0 + 0.0 == 0.0`：把负零收成正零，免得 `rot != 0.0` 判假而 `is_sign_negative` 为真 */
    Ok(if a == 0.0 { 0.0 } else { a })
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
    /// 旋转角（AM-0020）：绕盒子中心的度数（正 = 顺时针，CSS `rotate(deg)` 同义）；
    /// 0 = 不旋转。读侧对脏数据（NaN / ∞）按 0 处理，见 `board_notes`。
    pub rot: f64,
}

/// 一块板上的全部便签，按创建顺序（nid 升序）。
pub fn board_notes(c: &Connection, board: &str) -> Res<Vec<BoardNoteRow>> {
    let mut st = c
        .prepare(
            "SELECT nid, x, y, w, h, text, font, fs, color, bold, vert, grp, rot
             FROM board_notes WHERE board = ?1 ORDER BY nid",
        )
        .map_err(e2s)?;
    let rows = st
        .query_map(params![board], |r| {
            /* AM-0020：`rot` 是第 13 列。读侧容错同 `board_layout`：
               手改库留下 NaN / ∞ 时按 0（不旋转）处理，别让整块板读不出来。 */
            let rot: f64 = r.get(12)?;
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
                rot: if rot.is_finite() { rot } else { 0.0 },
            })
        })
        .map_err(e2s)?;
    Ok(rows.flatten().collect())
}

/// 新建或更新一张便签。`nid = None` 表示新建（发号 `MAX(nid)+1`），返回最终 nid。
///
/// `look` 是外观（字体/字号/颜色/加粗/竖排）；传 `None` 表示**保留库里原样** ——
/// 只挪位置时不该把外观冲成默认值（竖排标记也在外观里，不能顺手冲掉）。
///
/// **签名保持 9 个参数不动**（AM-0020）：`App::board_note_put`（`core/src/lib.rs`）等
/// 既有调用点一行都不用改；要写旋转角走 [`board_note_put_ex`]。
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
    board_note_put_ex(c, board, nid, x, y, w, h, text, look, None)
}

/// [`board_note_put`] + 旋转角（AM-0020）。
///
/// `rot`：**`None` = 保留原样**（新建的行吃 `DEFAULT 0`，UPDATE 不碰 `rot` 列）；
/// `Some(v)` 先过 `norm_rot`（非有限数一律 `Err` 且**不写库**，归一到 `(-180, 180]`）
/// 再写进 `rot` 列。
///
/// 为什么 `None` 必须走**原封不动**的旧 SQL、而不是一条 `COALESCE(?n, rot)` 通吃：
/// ① 旧调用（创建/改字/改外观/拖移/整理…）一个字节都不用改，也就不存在"顺手把角度冲成 0"
///    的回归面；② `COALESCE(?n, rot)` 在 INSERT 分支上引用不到"原行的 rot"，
///    而 UPSERT 里引用原列还要额外起别名 —— 换不来任何好处，反而更难审。
#[allow(clippy::too_many_arguments)]
pub fn board_note_put_ex(
    c: &Connection,
    board: &str,
    nid: Option<i64>,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    text: &str,
    look: Option<(&str, f64, &str, bool, bool)>,
    rot: Option<f64>,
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
    /* AM-0020：`Some(v)` 先归一（非有限数 → Err，且**这条语句在写库之前**，
       所以坏值不会留下半改的行）；`None` 保持"不碰 rot 列"。 */
    let rotv = match rot {
        Some(r) => Some(norm_rot(r)?),
        None => None,
    };
    match (look, rotv) {
        (Some((font, fs, color, bold, vert)), None) => c.execute(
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
        (None, None) => c.execute(
            "INSERT INTO board_notes (board, nid, x, y, w, h, text, updated_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8)
             ON CONFLICT(board, nid) DO UPDATE SET
               x=excluded.x, y=excluded.y, w=excluded.w, h=excluded.h,
               text=excluded.text, updated_at=excluded.updated_at",
            params![board, nid, x, y, w, h, text, db::now_ts()],
        ),
        /* 带 rot 的两支：`look` 与 `rot` 谁给谁写，另一个保持库里原样（互不干扰）。 */
        (Some((font, fs, color, bold, vert)), Some(rv)) => c.execute(
            "INSERT INTO board_notes (board, nid, x, y, w, h, text, font, fs, color, bold, vert, rot, updated_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14)
             ON CONFLICT(board, nid) DO UPDATE SET
               x=excluded.x, y=excluded.y, w=excluded.w, h=excluded.h,
               text=excluded.text, font=excluded.font, fs=excluded.fs,
               color=excluded.color, bold=excluded.bold, vert=excluded.vert,
               rot=excluded.rot, updated_at=excluded.updated_at",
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
                rv,
                db::now_ts()
            ],
        ),
        (None, Some(rv)) => c.execute(
            "INSERT INTO board_notes (board, nid, x, y, w, h, text, rot, updated_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)
             ON CONFLICT(board, nid) DO UPDATE SET
               x=excluded.x, y=excluded.y, w=excluded.w, h=excluded.h,
               text=excluded.text, rot=excluded.rot, updated_at=excluded.updated_at",
            params![board, nid, x, y, w, h, text, rv, db::now_ts()],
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
    /// 线色（AM-0014）：`""` = 默认强调色（前端 `var(--accent)`）；`"#rrggbb"` = 自选
    pub color: String,
}

/// 一块板上的全部关联线，按 lid 升序（= 画出来的先后，稳定不抖）。
pub fn board_links(c: &Connection, board: &str) -> Res<Vec<BoardLinkRow>> {
    let mut st = c
        .prepare(
            "SELECT lid, a_key, a_side, a_t, b_key, b_side, b_t, color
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
                r.get::<_, String>(7)?,
            ))
        })
        .map_err(e2s)?;
    let mut out: Vec<BoardLinkRow> = Vec::new();
    for row in rows {
        let (lid, a_key, a_side, a_t, b_key, b_side, b_t, color) = row.map_err(e2s)?;
        out.push(BoardLinkRow {
            lid,
            a_key,
            a_side: LinkSide::parse(&a_side)?,
            a_t: check_t("a_t", a_t)?,
            b_key,
            b_side: LinkSide::parse(&b_side)?,
            b_t: check_t("b_t", b_t)?,
            /* 读侧容错：烂颜色（手改库 / 老版本残留）按默认（空串）读出来，
               不能让一条线的脏颜色把整块板的线全部读失败 */
            color: if color.trim().is_empty() {
                String::new()
            } else {
                color.trim().to_string()
            },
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
///
/// AM-0014：**这条 UPSERT 不碰 `color`**。改挂 / 恢复自动 / 重拖端点都不该把用户选的颜色冲回默认
/// （新建行的 `color` 走表默认 `''`）。改颜色只走 `board_link_color` 那一条路。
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

/// 改一条线的**颜色**（AM-0014）：`color == ""` = 默认（`var(--accent)`），否则必须 `#rrggbb`。
///
/// 校验口径与其它写入口一致（拒绝、不静默兜底）：非法色直接 Err，库里不留脏值。
/// 大小写：**原样存**（前端 `<path style={{stroke}}>` 与 SVG `fill` 都吃 `#AABBCC` / `#aabbcc`），
/// 不在后端偷偷小写 —— 否则"我存的是这个值、读回来变了"又得解释一遍。
/// 返回真正改到的行数（lid 不在本板 → 0，不新建行：颜色永远依附于已有的线）。
pub fn board_link_color(c: &Connection, board: &str, lid: i64, color: &str) -> Res<usize> {
    let c2 = color.trim();
    if !c2.is_empty() && !is_hex6(c2) {
        return Err(format!("关联线颜色必须是空串或 #rrggbb：{color}"));
    }
    c.execute(
        "UPDATE board_links SET color = ?3, updated_at = ?4 WHERE board = ?1 AND lid = ?2",
        params![board, lid, c2, db::now_ts()],
    )
    .map_err(e2s)
}

/// `#` + 6 位十六进制（大小写都收）。线上颜色只走这一种写法 —— 与便签/标注的色值口径一致。
fn is_hex6(s: &str) -> bool {
    match s.strip_prefix('#') {
        Some(hex) => hex.len() == 6 && hex.chars().all(|ch| ch.is_ascii_hexdigit()),
        None => false,
    }
}

/// 删一条线（点选中 + `Delete` / 右键删除）。
pub fn board_link_del(c: &Connection, board: &str, lid: i64) -> Res<usize> {
    c.execute(
        "DELETE FROM board_links WHERE board = ?1 AND lid = ?2",
        params![board, lid],
    )
    .map_err(e2s)
}

/* ------------------------------------------------- 库墓碑（0.8，施工图 §3.2 / 附录 A5） */

/// `lib_tombstones` 的一行。
///
/// 字段名用 `lib_id`（而不是表里的 `id`）：这是给**上层**用的结构，
/// 叫"库号"比叫"id"更能说明它是 `libs.id` 的旧值，也和 `App` 里其他地方的叫法一致。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tombstone {
    pub lib_id: i64,
    pub root: String,
    pub name: String,
    pub removed_at: i64,
}

/// 写一条墓碑：**同一个 `lib_id` 二次移除要更新时间**，不许报主键冲突。
///
/// 为什么用 `INSERT OR REPLACE` 而不是 `UPSERT DO UPDATE`：
/// 前者在"主键冲突"和"`root` 唯一索引冲突"（`ux_tomb_root`）两种情况下都是
/// "先删旧行再插新行"，正好等于这里的语义 —— 同一个根目录换了个 id 重新登记时，
/// 旧的那条（已经指不到任何分类成员）本来就该消失，留着只会让占位卡说出错误的库号。
///
/// `name` 空串时按根目录名兜底（调用方偷懒只给 root 也能有一条能看的墓碑）。
pub fn put_tombstone(c: &Connection, lib_id: i64, root: &str, name: &str, ts: i64) -> Res<()> {
    let name = if name.trim().is_empty() {
        std::path::Path::new(root)
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default()
    } else {
        name.trim().to_string()
    };
    c.execute(
        "INSERT OR REPLACE INTO lib_tombstones (id, root, name, removed_at) \
         VALUES (?1, ?2, ?3, ?4)",
        params![lib_id, root, name, ts],
    )
    .map_err(e2s)?;
    Ok(())
}

/// 全部墓碑（按 `removed_at` 升序，最老的在前 —— 清理逻辑天然按这个顺序挑）。
pub fn tombstones(c: &Connection) -> Res<Vec<Tombstone>> {
    let mut st = c
        .prepare(
            "SELECT id, root, name, removed_at FROM lib_tombstones \
              ORDER BY removed_at, id",
        )
        .map_err(e2s)?;
    let rows = st
        .query_map([], |r| {
            Ok(Tombstone {
                lib_id: r.get(0)?,
                root: r.get(1)?,
                name: r.get(2)?,
                removed_at: r.get(3)?,
            })
        })
        .map_err(e2s)?;
    let mut out: Vec<Tombstone> = Vec::new();
    for r in rows {
        out.push(r.map_err(e2s)?);
    }
    Ok(out)
}

/// 某个库号"已经移除了多久"（秒）。
///
/// `None` = 没有墓碑（这个库没被移除过 / 是新库）—— **不能返回 0**：
/// 0 在闸门判断里等价于"刚刚移除"，会把"库还好好的"当成"昨天刚删"。
pub fn tombstone_age(c: &Connection, lib_id: i64, now: i64) -> Res<Option<i64>> {
    let removed_at: Option<i64> = c
        .query_row(
            "SELECT removed_at FROM lib_tombstones WHERE id = ?1",
            params![lib_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(e2s)?;
    Ok(removed_at.map(|ts| (now - ts).max(0)))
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

    /// 库清单的往返 + 颜色白名单。
    ///
    /// 0.8 删掉了 `tags` / `tag_groups` / `snapshots` / `coll*` 这一整套（注册库不再有
    /// 分类表），所以这条测试只剩"库清单"那一半；分类的往返由 `shelf.rs` /
    /// `shelf_groups.rs` / `shelf_io.rs` 各自的单测覆盖。
    #[test]
    fn libs_roundtrip_and_color_whitelist() {
        let d = tmp("libs");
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
        // `add_lib_at`（迁移路径）给的 id 要能原样落地
        add_lib_at(&c, 7, "E:/lib-g", "libs/lib-7.db").unwrap();
        assert!(libs(&c).unwrap().iter().any(|l| l.id == 7 && l.root == "E:/lib-g"));

        // 颜色：白名单之外一律拒（存任意字符串会让深浅主题都失控）
        assert!(validate_color(Some("neon")).is_err());
        assert_eq!(validate_color(Some(" Blue ")).unwrap().as_deref(), Some("blue"));
        assert_eq!(validate_color(None).unwrap(), None);

        // 删库行不碰别的库
        remove_lib_row(&c, "E:/lib-a").unwrap();
        assert_eq!(lib_roots(&c).unwrap(), vec!["E:/lib-b", "E:/lib-g"]);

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
        assert_eq!(rows[0].rot, 0.0, "AM-0020：新建便签默认不旋转（rot = 0）");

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

        // AM-0020：先写一个角度，之后「改外观」和「只挪位置」都不许把它冲回 0
        board_note_put_ex(&c, "tag:参考", Some(a), 12.0, 22.0, 260.0, 140.0, "改过", None, Some(30.0))
            .unwrap();
        assert_eq!(board_notes(&c, "tag:参考").unwrap()[0].rot, 30.0);
        board_note_put(
            &c,
            "tag:参考",
            Some(a),
            12.0,
            22.0,
            260.0,
            140.0,
            "改过",
            Some(("Microsoft YaHei", 33.0, "#ffcc00", true, true)),
        )
        .unwrap();
        assert_eq!(
            board_notes(&c, "tag:参考").unwrap()[0].rot,
            30.0,
            "只改外观（rot = None）不许把已有角度冲回 0"
        );
        board_note_put(&c, "tag:参考", Some(a), 13.0, 23.0, 260.0, 140.0, "改过", None).unwrap();
        assert_eq!(
            board_notes(&c, "tag:参考").unwrap()[0].rot,
            30.0,
            "只挪位置（rot = None）不许把已有角度冲回 0"
        );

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

    /// AM-0020：便签旋转角的**往返 / 四种参数组合的互不干扰 / 归一 / 非法值 / 跨板隔离**。
    ///
    /// 这一组用例守的是一条硬口径：`rot = None` 必须**保留库里原值**。
    /// 只要哪条 SQL 分支把 None 写成了 0，用户"转 30° 再改个字"就会掉回正的 ——
    /// 那种回归在实机上很难一眼看出来，所以在这里逐组合钉死。
    #[test]
    fn board_note_rot_roundtrip_and_preserve() {
        let d = tmp("noterot");
        let c = open(&d.join("index.db")).unwrap();
        let look = Some(("Inter", 18.0, "#ffffff", true, false));

        // 1. 新建（rot = None）→ 新行吃 DEFAULT 0
        let a = board_note_put_ex(&c, "tag:参考", None, 10.0, 20.0, 240.0, 120.0, "一", look, None)
            .unwrap();
        assert_eq!(board_notes(&c, "tag:参考").unwrap()[0].rot, 0.0, "新建默认 rot = 0");

        // 2. Some(45) → 写进 rot，位置/尺寸/文字/外观照常
        board_note_put_ex(&c, "tag:参考", Some(a), 11.0, 21.0, 250.0, 130.0, "二", look, Some(45.0))
            .unwrap();
        let r = board_notes(&c, "tag:参考").unwrap();
        assert_eq!(r[0].rot, 45.0);
        assert_eq!((r[0].x, r[0].y, r[0].w, r[0].h), (11.0, 21.0, 250.0, 130.0));
        assert_eq!(r[0].text, "二");
        assert_eq!(r[0].font, "Inter");

        // 3. 只改外观（look = Some、rot = None）→ 角度保持 45
        board_note_put_ex(
            &c,
            "tag:参考",
            Some(a),
            11.0,
            21.0,
            250.0,
            130.0,
            "二",
            Some(("Inter", 22.0, "#ffcc00", true, true)),
            None,
        )
        .unwrap();
        let r = board_notes(&c, "tag:参考").unwrap();
        assert_eq!(r[0].rot, 45.0, "只改外观不许把角度冲回 0");
        assert_eq!(r[0].fs, 22.0);
        assert!(r[0].vert, "外观该写还得写（rot = None 不影响 look 分支）");

        // 4. 只挪位置（look = None、rot = None）→ 角度与外观都不许被冲
        board_note_put_ex(&c, "tag:参考", Some(a), 30.0, 40.0, 250.0, 130.0, "三", None, None)
            .unwrap();
        let r = board_notes(&c, "tag:参考").unwrap();
        assert_eq!(r[0].rot, 45.0, "只挪位置不许把角度冲回 0");
        assert_eq!(r[0].font, "Inter", "只挪位置不许重置字体");
        assert_eq!(r[0].fs, 22.0);
        assert!(r[0].vert, "只挪位置不许把竖排改回横排");
        assert_eq!((r[0].x, r[0].y), (30.0, 40.0));

        // 5. 只写角度（look = None、rot = Some）→ 角度改、外观保持
        board_note_put_ex(&c, "tag:参考", Some(a), 30.0, 40.0, 250.0, 130.0, "三", None, Some(-45.5))
            .unwrap();
        let r = board_notes(&c, "tag:参考").unwrap();
        assert_eq!(r[0].rot, -45.5);
        assert_eq!(r[0].font, "Inter", "写角度不许把外观冲成默认");
        assert_eq!(r[0].text, "三");

        // 6. 归一（`norm_rot`）：落在 (-180, 180]，`-0` 收成 `0`
        for (raw, want) in [(370.0, 10.0), (-180.0, 180.0), (180.0, 180.0), (-0.0, 0.0), (0.0, 0.0)] {
            board_note_put_ex(&c, "tag:参考", Some(a), 30.0, 40.0, 250.0, 130.0, "三", None, Some(raw))
                .unwrap();
            let got = board_notes(&c, "tag:参考").unwrap()[0].rot;
            assert_eq!(got, want, "norm_rot({raw}) 应为 {want}");
            assert!(!got.is_sign_negative(), "归一后不许留负零：{raw}");
        }

        // 7. 非有限数：Err，且**一个字节都不许改**
        board_note_put_ex(&c, "tag:参考", Some(a), 30.0, 40.0, 250.0, 130.0, "三", None, Some(45.0))
            .unwrap();
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(
                board_note_put_ex(
                    &c,
                    "tag:参考",
                    Some(a),
                    99.0,
                    99.0,
                    9.0,
                    9.0,
                    "不该写进去",
                    look,
                    Some(bad)
                )
                .is_err(),
                "非有限数 {bad} 必须 Err"
            );
            let r = board_notes(&c, "tag:参考").unwrap();
            assert_eq!(r[0].rot, 45.0, "坏值不许动 rot");
            assert_eq!((r[0].x, r[0].y), (30.0, 40.0), "坏值不许动位置");
            assert_eq!(r[0].text, "三", "坏值不许动文字");
        }

        // 8. 跨板隔离：别的板上的便签角度互不影响；删掉行就没了
        let o = board_note_put_ex(&c, "snap:7", None, 0.0, 0.0, 240.0, 120.0, "别的板", None, Some(-30.0))
            .unwrap();
        assert_eq!(o, 1);
        assert_eq!(board_notes(&c, "snap:7").unwrap()[0].rot, -30.0);
        assert_eq!(board_notes(&c, "tag:参考").unwrap()[0].rot, 45.0, "别的板的角度不许串过来");
        assert_eq!(board_note_del(&c, "snap:7", o).unwrap(), 1);
        assert!(board_notes(&c, "snap:7").unwrap().is_empty());
        assert_eq!(board_notes(&c, "tag:参考").unwrap().len(), 1);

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

        /* AM-0014：老库补出来的 `rot` 必须是 0（不旋转）—— 老图读出来与旧版一模一样 */
        let cols = columns(&c, "board_items").unwrap().expect("board_items 必须还在");
        assert!(cols.iter().any(|x| x == "rot"), "board_items.rot 必须被补上");
        let laid = board_layout(&c, "tag:老").unwrap();
        assert_eq!(laid.len(), 1);
        assert_eq!(laid[0].6, 0.0, "老库补出来的 rot 必须是 0（不旋转）");
        assert_eq!((laid[0].0, laid[0].1, laid[0].2), (7, 1.0, 2.0), "老的摆位一个数不许变");

        // 补建出来的表跟新库同构：能直接读、能直接写
        assert!(board_links(&c, "tag:老").unwrap().is_empty());
        let lid = board_link_put(&c, "tag:老", None, 7, LinkSide::R, None, -1, LinkSide::L, None).unwrap();
        assert_eq!(lid, 1);
        let rows = board_links(&c, "tag:老").unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].color, "", "老库/新建线的颜色必须是空串（= 默认强调色）");

        // 补出来的 rot 列可写可读（证明 ALTER 出来的列不是摆设）
        assert_eq!(board_rot_put(&c, "tag:老", &[(7, 15.0)]).unwrap(), 1);
        assert_eq!(board_layout(&c, "tag:老").unwrap()[0].6, 15.0);

        /* AM-0020：便签的 `rot` 列同样必须被补上；老便签读出来是 0（不旋转，视觉不变），
           而且 ALTER 出来的列要能写能读（不是摆设）。 */
        let ncols = columns(&c, "board_notes").unwrap().expect("board_notes 必须还在");
        assert!(ncols.iter().any(|x| x == "rot"), "board_notes.rot 必须被补上");
        let old_notes = board_notes(&c, "tag:老").unwrap();
        assert_eq!(old_notes.len(), 1, "老便签一行不许少");
        assert_eq!(old_notes[0].rot, 0.0, "老库补出来的便签 rot 必须是 0（不旋转）");
        assert_eq!(
            (old_notes[0].x, old_notes[0].y, old_notes[0].w, old_notes[0].h),
            (0.0, 0.0, 240.0, 120.0),
            "老便签的位置/尺寸一个数不许变"
        );
        assert_eq!(old_notes[0].text, "老便签");
        assert_eq!(
            board_note_put_ex(
                &c,
                "tag:老",
                Some(old_notes[0].nid),
                0.0,
                0.0,
                240.0,
                120.0,
                "老便签",
                None,
                Some(15.0)
            )
            .unwrap(),
            old_notes[0].nid
        );
        assert_eq!(
            board_notes(&c, "tag:老").unwrap()[0].rot,
            15.0,
            "ALTER 出来的便签 rot 列要能写能读"
        );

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
        /* AM-0014：`color` 也必须在老库上补出来（否则 `SELECT ... color` 直接 no such column） */
        assert!(cols.iter().any(|x| x == "color"), "color 必须被补上");

        let rows = board_links(&c, "tag:老").unwrap();
        assert_eq!(rows.len(), 1, "老线一行不许少");
        assert_eq!(rows[0].a_key, 7);
        assert_eq!(rows[0].a_side, LinkSide::T);
        assert_eq!(rows[0].a_t, None, "补出来的 t 是 NULL = 自动（最短连线）");
        assert_eq!(rows[0].b_t, None);
        assert_eq!(rows[0].color, "", "老线的颜色补出来是空串 = 默认强调色");

        // 补列之后能正常写手动位置（证明 ALTER 出来的列可读可写）
        board_link_put(&c, "tag:老", Some(1), 7, LinkSide::T, Some(0.75), -3, LinkSide::B, Some(0.1)).unwrap();
        let rows = board_links(&c, "tag:老").unwrap();
        assert_eq!(rows[0].a_t, Some(0.75));
        assert_eq!(rows[0].b_t, Some(0.1));
        assert_eq!(rows.len(), 1, "改挂不许新增行");
        // 补出来的 color 列同样可写可读
        assert_eq!(board_link_color(&c, "tag:老", 1, "#ff8800").unwrap(), 1);
        assert_eq!(board_links(&c, "tag:老").unwrap()[0].color, "#ff8800");

        let _ = std::fs::remove_dir_all(&d);
    }

    /* ---------------- AM-0014：旋转角 / 关联线颜色 ---------------- */

    /// 旋转角：落库 → 读回；**不改 x/y/w/h**（绕中心转）；归一化到 (-180,180]；
    /// 非有限数拒绝；不认识的 gid 不许凭旋转建行；`board_place` 挪图不许冲掉 rot。
    #[test]
    fn board_rot_put_roundtrip_and_guard() {
        let d = tmp("rot");
        let c = open(&d.join("index.db")).unwrap();

        // 两张图先落位（没有 rot 参数：新行 rot = 0）
        board_place(
            &c,
            "tag:参考",
            &[(7, 1.0, 2.0, 100.0, 80.0), (9, 5.0, 6.0, 90.0, 60.0)],
        )
        .unwrap();
        let rows = board_layout(&c, "tag:参考").unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].6, 0.0, "新摆位默认不旋转");
        assert_eq!(rows[1].6, 0.0);

        // 写两个角度 → 原样读回，且 x/y/w/h 一个都不许动（旋转只绕中心转）
        assert_eq!(board_rot_put(&c, "tag:参考", &[(7, 30.0), (9, -45.5)]).unwrap(), 2);
        let rows = board_layout(&c, "tag:参考").unwrap();
        assert_eq!(rows[0].6, 30.0);
        assert_eq!(rows[1].6, -45.5);
        assert_eq!(
            (rows[0].1, rows[0].2, rows[0].3, rows[0].4),
            (1.0, 2.0, 100.0, 80.0),
            "旋转不许改动摆位（x/y/w/h 保持原样）"
        );

        // 归一化：360 的整数倍回到 0；-180 折成 +180；540 → 180；-0 收成 0
        for (inp, want) in [
            (360.0, 0.0),
            (540.0, 180.0),
            (-180.0, 180.0),
            (-360.0, 0.0),
            (-0.0, 0.0),
            (725.0, 5.0),
            (-725.0, -5.0),
        ] {
            assert_eq!(board_rot_put(&c, "tag:参考", &[(7, inp)]).unwrap(), 1);
            let got = board_layout(&c, "tag:参考").unwrap()[0].6;
            assert_eq!(got, want, "{inp} 应归一化成 {want}，实得 {got}");
            assert!(!(got == 0.0 && got.is_sign_negative()), "不许留 -0.0");
        }

        // 非有限数：拒绝，且不覆盖上一次的有效角度
        board_rot_put(&c, "tag:参考", &[(7, 12.0)]).unwrap();
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(
                board_rot_put(&c, "tag:参考", &[(7, bad)]).is_err(),
                "rot = {bad} 必须被拒"
            );
        }
        assert_eq!(
            board_layout(&c, "tag:参考").unwrap()[0].6,
            12.0,
            "被拒的写入不许动到已有的角度"
        );

        // 不认识的 gid：返回 0 行受影响，**不许凭空建行**（板上的图位置记忆不该被旋转造出来）
        assert_eq!(board_rot_put(&c, "tag:参考", &[(12345, 10.0)]).unwrap(), 0);
        assert_eq!(board_layout(&c, "tag:参考").unwrap().len(), 2, "旋转不许新增行");
        assert_eq!(board_rot_put(&c, "tag:参考", &[]).unwrap(), 0, "空批次什么都不做");

        // 分板隔离
        assert!(board_layout(&c, "tag:别的").unwrap().is_empty());
        board_place(&c, "tag:别的", &[(7, 0.0, 0.0, 50.0, 50.0)]).unwrap();
        assert_eq!(board_layout(&c, "tag:别的").unwrap()[0].6, 0.0);

        // 挪位置 / 改大小（`board_place` 的 UPSERT）**不许把 rot 冲回 0**
        board_place(&c, "tag:参考", &[(7, 40.0, 50.0, 200.0, 160.0)]).unwrap();
        let rows = board_layout(&c, "tag:参考").unwrap();
        assert_eq!(rows[0].6, 12.0, "移动/缩放之后旋转角必须保留");
        assert_eq!((rows[0].1, rows[0].2), (40.0, 50.0), "摆位照常更新");

        let _ = std::fs::remove_dir_all(&d);
    }

    /// 关联线颜色：空串 = 默认；合法 `#rrggbb` 落库读回（大小写原样）；
    /// 非法值拒绝且不改旧值；**改挂 / 恢复自动不冲掉颜色**；新线默认空；分板隔离。
    #[test]
    fn board_link_color_roundtrip_and_guard() {
        let d = tmp("linkcolor");
        let c = open(&d.join("index.db")).unwrap();

        let a = board_link_put(&c, "tag:参考", None, 7, LinkSide::R, None, 9, LinkSide::L, None).unwrap();
        let b = board_link_put(&c, "tag:参考", None, 7, LinkSide::T, None, -3, LinkSide::B, None).unwrap();
        let rows = board_links(&c, "tag:参考").unwrap();
        assert_eq!(rows[0].color, "", "新线默认空串 = 默认强调色");
        assert_eq!(rows[1].color, "");

        // 写一个自选色 → 读回原样（大小写不偷偷改）
        assert_eq!(board_link_color(&c, "tag:参考", a, "#A78BFA").unwrap(), 1);
        let rows = board_links(&c, "tag:参考").unwrap();
        assert_eq!(rows[0].color, "#A78BFA");
        assert_eq!(rows[1].color, "", "只改这一条，别的线不许被带上色");

        // 非法色：拒绝（不静默兜底），且旧值保持
        for bad in ["red", "#12", "#1234567", "#GGGGGG", "A78BFA", "rgb(1,2,3)"] {
            assert!(
                board_link_color(&c, "tag:参考", a, bad).is_err(),
                "非法色 {bad:?} 必须被拒"
            );
        }
        assert_eq!(
            board_links(&c, "tag:参考").unwrap()[0].color,
            "#A78BFA",
            "被拒的写入不许改掉已有的颜色"
        );
        // 前后空白会被 trim 掉再校验（" #a78bfa " = 合法输入，存的是去掉空白的值）
        assert_eq!(board_link_color(&c, "tag:参考", a, " #a78bfa ").unwrap(), 1);
        assert_eq!(board_links(&c, "tag:参考").unwrap()[0].color, "#a78bfa");

        // 空串 = 恢复默认
        assert_eq!(board_link_color(&c, "tag:参考", a, "").unwrap(), 1);
        assert_eq!(board_links(&c, "tag:参考").unwrap()[0].color, "");

        // 上色之后**改挂**（同一 lid，换端点）：颜色必须留着
        board_link_color(&c, "tag:参考", a, "#2ec4b6").unwrap();
        board_link_put(&c, "tag:参考", Some(a), 7, LinkSide::R, None, 11, LinkSide::T, None).unwrap();
        let rows = board_links(&c, "tag:参考").unwrap();
        assert_eq!(rows[0].b_key, 11, "改挂生效");
        assert_eq!(rows[0].color, "#2ec4b6", "改挂不许把用户选的颜色冲回默认");

        // 恢复自动（写回 NULL 的同一行 UPSERT）同样不许冲掉颜色
        board_link_put(&c, "tag:参考", Some(a), 7, LinkSide::R, None, 11, LinkSide::T, Some(0.4)).unwrap();
        board_link_put(&c, "tag:参考", Some(a), 7, LinkSide::R, None, 11, LinkSide::T, None).unwrap();
        assert_eq!(
            board_links(&c, "tag:参考").unwrap()[0].color,
            "#2ec4b6",
            "恢复自动不许冲掉颜色"
        );

        // 不认识的 lid → 0 行受影响（不建行）
        assert_eq!(board_link_color(&c, "tag:参考", 999, "#ffffff").unwrap(), 0);
        assert_eq!(board_links(&c, "tag:参考").unwrap().len(), 2, "改颜色不许新增行");

        // 分板隔离
        assert_eq!(board_link_color(&c, "tag:别的", a, "#ffffff").unwrap(), 0, "别的板没有这一行");
        let _ = b;
        assert_eq!(board_links(&c, "tag:参考").unwrap().len(), 2);

        let _ = std::fs::remove_dir_all(&d);
    }

    /// 库墓碑（附录 A5 的时间闸门靠它）：写入 → 读出 → **同一 lib_id 二次移除要更新时间**。
    #[test]
    fn tombstone_write_read_and_overwrite() {
        let d = tmp("tomb");
        let c = open(&d.join("index.db")).unwrap();

        assert!(tombstones(&c).unwrap().is_empty(), "新库没有墓碑");
        assert_eq!(
            tombstone_age(&c, 7, 1_000).unwrap(),
            None,
            "没有墓碑必须是 None（不是 0：0 会被当成'刚刚移除'）"
        );

        // ① 写一条：name 空串时按根目录名兜底
        put_tombstone(&c, 7, "D:\\素材\\2023", "", 1_000).unwrap();
        let all = tombstones(&c).unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].lib_id, 7);
        assert_eq!(all[0].root, "D:\\素材\\2023");
        assert_eq!(all[0].name, "2023", "空名字要兜底成根目录名");
        assert_eq!(all[0].removed_at, 1_000);
        assert_eq!(tombstone_age(&c, 7, 1_000 + 86_400).unwrap(), Some(86_400));

        // ② 同一个 lib_id 再移除一次（把库加回来又删掉）→ 更新 removed_at，不许主键冲突
        put_tombstone(&c, 7, "D:\\素材\\2023", "2023 客户稿", 5_000).unwrap();
        let all = tombstones(&c).unwrap();
        assert_eq!(all.len(), 1, "同一个库号只该有一条墓碑");
        assert_eq!(all[0].removed_at, 5_000, "二次移除必须刷新时间");
        assert_eq!(all[0].name, "2023 客户稿");
        assert_eq!(
            tombstone_age(&c, 7, 5_000 + 10).unwrap(),
            Some(10),
            "年龄按最新的 removed_at 算"
        );

        // ③ 另一个库号是独立一行，排序按 removed_at
        put_tombstone(&c, 3, "E:\\备份", "备份", 2_000).unwrap();
        let all = tombstones(&c).unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].lib_id, 3, "老的在前");
        assert_eq!(all[1].lib_id, 7);

        // ④ 同一个根目录换个库号 → 唯一索引保证只有一条（旧的那条已被替换掉）
        put_tombstone(&c, 9, "D:\\素材\\2023", "2023 客户稿", 6_000).unwrap();
        let all = tombstones(&c).unwrap();
        assert_eq!(all.len(), 2, "同一个 root 只留最新那条：{all:?}");
        assert!(
            all.iter().any(|t| t.lib_id == 9),
            "最新登记的那个库号必须在：{all:?}"
        );
        assert!(
            !all.iter().any(|t| t.lib_id == 7),
            "同 root 的旧库号要被替换掉：{all:?}"
        );

        let _ = std::fs::remove_dir_all(&d);
    }
}
