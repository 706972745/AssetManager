//! 主窗口**会话级**撤销 / 重做命令簿（AM-0023）。
//!
//! # 三条硬口径
//!
//! 1. **只活在内存**（`Journal` 里两个 `Vec`）：进程结束即空 —— 「重启软件重新记录」
//!    由类型层面保证，不需要任何"清空"代码，也不会写进库污染下次会话（AC-12/AC-17）。
//! 2. **一步 = 一组可逆子操作**（[`Sub`]），每个 `Sub` 自带 before / after 两份
//!    "要写回去的值"：undo 执行 before，redo 执行 after。
//! 3. **`subs` 一律按「undo 时要执行的顺序」存**（即 **undo 正序**、**redo 倒序**）。
//!    为什么定这个而不是反过来：`shelf` 那条路上 `TableRow` 与 `Members` 有先后依赖
//!    （`shelf_items` 有 `ON DELETE CASCADE`）—— 记录方按"我脑子里 undo 该怎么做"
//!    的顺序写最不容易错。`App::undo_step` / `redo_step` 就是照这个口径遍历的。
//! 4. **深度上限** `limit`（默认 10，夹逼 1..=100）：超出的**从最旧的丢**（AC-7/AC-18）。
//!    新操作入栈 = 重做栈作废。
//!
//! 这个模块**只放纯数据结构**（不碰 SQLite / 不碰磁盘），写回逻辑在
//! `App::apply_sub`（`core/src/lib.rs`）—— 那样才能在这里把"栈语义"写成可单测的纯函数。

use std::collections::{BTreeMap, VecDeque};

/// 一行快照（列名 → 值）。`TableRow` 用它做「整行 before / after」。
pub type Row = BTreeMap<String, rusqlite::types::Value>;

/// 一个可逆子操作。**8 种**，覆盖主窗所有会改数据的命令族（见 design §1.4）。
#[derive(Debug, Clone)]
pub enum Sub {
    /// 某表某列（`assets.rating` / `assets.note` / `assets.source` / `shelves.grp` …）。
    /// `rows` = `(行 id, before, after)`；值为 `None` 表示 NULL。
    /// `assets` 的行 id 是 **gid**（跨库编码），其它表是 shelf 库里的自增 id。
    ColSet {
        table: &'static str,
        col: &'static str,
        rows: Vec<(i64, Option<String>, Option<String>)>,
    },
    /// 整行（`shelves` / `shelf_groups`）：`None` = 该行不存在（undo 时的"删掉它"）。
    TableRow {
        table: &'static str,
        pk: i64,
        before: Option<Row>,
        after: Option<Row>,
    },
    /// 成员关系（`shelf_items`）：`added` = 这次加进去的，`removed` = 这次摘掉的。
    Members {
        shelf: i64,
        added: Vec<i64>,
        removed: Vec<i64>,
    },
    /// 送进应用内回收站的条目（undo = 还原到原位置）。
    /// `paths` = 送进去之前的原路径 —— **redo 要靠它再送一次**（送完 id 会换新的，
    /// 所以 redo 之后要把新 id 回写进 `ids`）。
    TrashPut {
        ids: Vec<String>,
        paths: Vec<String>,
    },
    /// 从回收站还原出来的条目（undo = 再送进回收站；redo = 还原到 `paths`）。
    TrashRestore {
        ids: Vec<String>,
        paths: Vec<String>,
    },
    /// 文件：移动 / 改名。`pairs` = `(from, to)`，undo 走反方向。
    FsMove { pairs: Vec<(String, String)> },
    /// 文件：改名（单独一种，报错文案与"移动"分开说）。
    FsRename { from: String, to: String },
    /// 文件：新建文件夹（undo = 只有空目录才删，**不递归**）。
    FsMkdir { path: String },
    /// **板表**（`board_items` / `board_notes` / `board_links` / `board_ann`）的一批行：
    /// undo = 把 `rows` 整批 `INSERT OR REPLACE` 回去；redo = 按 `board` 再删一次。
    ///
    /// 为什么要它（DEF-22-2）：这些表是「视图记忆」，删分类 / 移出成员时会被
    /// `prune_board_orphans` 与 `remove_items` 顺手清掉 —— 只记 `TableRow + Members`
    /// 的话，撤销回来分类和成员都在、**板却是空的**（用户对这块板的排版没了）。
    /// `board` 是板 key（`shelf:<id>` / `tag:<name>` / `snap:<id>` / `coll:<id>`）。
    BoardRows {
        table: &'static str,
        board: String,
        rows: Vec<Row>,
    },
}

/// 一步 = 一次用户动作（`label` 只用于日志 / 报错定位，不上界面）。
#[derive(Debug, Clone)]
pub struct Step {
    pub label: &'static str,
    pub subs: Vec<Sub>,
}

/// IPC 出参：`applied = false` + `message = ""` = **空栈**（前端静默，不报红）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct UndoOutcome {
    pub applied: bool,
    pub message: String,
}

impl UndoOutcome {
    pub fn silent() -> Self {
        Self { applied: false, message: String::new() }
    }
    pub fn ok(message: impl Into<String>) -> Self {
        Self { applied: true, message: message.into() }
    }
    pub fn bad(message: impl Into<String>) -> Self {
        Self { applied: false, message: message.into() }
    }
}

/// 读一整行（列名 → 值）当 `TableRow` 的 before/after 快照。行不存在 → `None`。
///
/// **不写死列名、也不用 `SELECT *`**：`shelves` 里有一列 `ns` 是
/// `GENERATED ALWAYS AS (...) VIRTUAL`，而 SQLite **不许**往生成列里 INSERT ——
/// 快照里带着它，`INSERT OR REPLACE` 会当场报错。`PRAGMA table_info` 只列**可写**列
/// （生成列只出现在 `table_xinfo`），照它拼 SELECT 既躲开生成列，也自动跟上将来的加列。
pub fn read_row(
    conn: &rusqlite::Connection,
    table: &str,
    pk: i64,
) -> Result<Option<Row>, String> {
    let cols = writable_columns(conn, table)?;
    if cols.is_empty() {
        return Err(format!("表 {table} 不存在"));
    }
    let sql = format!("SELECT {} FROM {table} WHERE id = ?1", cols.join(", "));
    let mut stmt = conn.prepare(&sql).map_err(|e| e.to_string())?;
    let mut rows = stmt.query(rusqlite::params![pk]).map_err(|e| e.to_string())?;
    let Some(row) = rows.next().map_err(|e| e.to_string())? else {
        return Ok(None);
    };
    let mut out: Row = BTreeMap::new();
    for (i, name) in cols.iter().enumerate() {
        let v: rusqlite::types::Value = row.get(i).map_err(|e| e.to_string())?;
        out.insert(name.clone(), v);
    }
    Ok(Some(out))
}

/// 一张表里**可写**的列名（`PRAGMA table_info` 天然不含生成列）。
fn writable_columns(conn: &rusqlite::Connection, table: &str) -> Result<Vec<String>, String> {
    let mut stmt = conn
        .prepare(&format!("PRAGMA table_info({table})"))
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |r| r.get::<_, String>(1))
        .map_err(|e| e.to_string())?;
    let mut out: Vec<String> = Vec::new();
    for n in rows.flatten() {
        out.push(n);
    }
    Ok(out)
}

/// 读一个分类当前的成员 gid（`Sub::Members` 的 `removed` 要在删之前先读出来）。
///
/// **按 `seq` 排**：恢复时 `add_items` 是"顺序发号"，喂进来什么序就还原成什么序 ——
/// 不带 ORDER BY 的话 SQLite 给的是行序，撤销回来的成员顺序可能跟原来不同。
pub fn read_members(conn: &rusqlite::Connection, shelf: i64) -> Vec<i64> {
    let mut out: Vec<i64> = Vec::new();
    let Ok(mut stmt) =
        conn.prepare("SELECT asset_gid FROM shelf_items WHERE shelf_id = ?1 ORDER BY seq, asset_gid")
    else {
        return out;
    };
    let Ok(rows) = stmt.query_map(rusqlite::params![shelf], |r| r.get::<_, i64>(0)) else {
        return out;
    };
    for g in rows.flatten() {
        out.push(g);
    }
    out
}

/// 读一张**板表**（`board_items` / `board_notes` / `board_links` / `board_ann`）里
/// 某个板 key 的**全部行**，给 [`Sub::BoardRows`] 当撤销快照（DEF-22-2）。
///
/// 与 [`read_row`] 同一套口径：按 `PRAGMA table_info` 拼 SELECT（躲生成列、自动跟加列），
/// 表不存在（极简库 / 老库）→ 空表。行不存在主键以外的东西时不做过滤 —— 板表整表快照。
pub fn read_board_rows(conn: &rusqlite::Connection, table: &str, board: &str) -> Vec<Row> {
    let Ok(cols) = writable_columns(conn, table) else {
        return Vec::new();
    };
    if cols.is_empty() {
        return Vec::new();
    }
    let sql = format!("SELECT {} FROM {table} WHERE board = ?1", cols.join(", "));
    let Ok(mut stmt) = conn.prepare(&sql) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map(rusqlite::params![board], |r| {
        let mut out: Row = BTreeMap::new();
        for (i, name) in cols.iter().enumerate() {
            let v: rusqlite::types::Value = r.get(i).unwrap_or(rusqlite::types::Value::Null);
            out.insert(name.clone(), v);
        }
        Ok(out)
    }) else {
        return Vec::new();
    };
    rows.flatten().collect()
}

/// 把 `TableRow` 快照里某个「增量维护的计数」列清成 0。
///
/// 为什么需要：`shelves.item_cnt` 是「条数」，而 `Sub::Members` 的恢复走
/// `ShelfStore::add_items`，那是 `item_cnt = item_cnt + 新增数` 的**增量**写。
/// 删分类的 undo 是 [父行插回, 成员加回] —— 父行原样带着 N 进去、再加 N 次就成 2N。
/// 所以删之前把快照里的那一列留 0，让成员自己把它加回来（中间态也自洽：
/// 父行刚插回时确实 0 个成员）。
pub fn zero_counter(row: &mut Row, col: &str) {
    if let Some(v) = row.get_mut(col) {
        *v = rusqlite::types::Value::Integer(0);
    }
}

/// 从 [`read_row`] 的快照里取一列的文本值（`None` = 列不存在或值为 NULL）。
/// `ColSet` 的 before 就是从这里来的 —— 与 `apply_sub` 的写回共用同一套"文本承载"口径。
pub fn cell_text(row: &Row, col: &str) -> Option<String> {
    row.get(col).and_then(crate::sql_value_text)
}

/// 读「`grp = 这个分组`」的所有 shelf id —— 删标签分组会把它们的 `grp` 清成 NULL
/// （`ON DELETE SET NULL`），受影响的行要在删**之前**读出来才记得到 `ColSet` 里。
pub fn shelves_in_group(conn: &rusqlite::Connection, grp: i64) -> Vec<i64> {
    let mut out: Vec<i64> = Vec::new();
    let Ok(mut stmt) = conn.prepare("SELECT id FROM shelves WHERE grp = ?1 ORDER BY id") else {
        return out;
    };
    let Ok(rows) = stmt.query_map(rusqlite::params![grp], |r| r.get::<_, i64>(0)) else {
        return out;
    };
    for id in rows.flatten() {
        out.push(id);
    }
    out
}

/// 会话级命令簿：撤销栈 + 重做栈 + 深度上限。
pub struct Journal {    undo: VecDeque<Step>,
    redo: Vec<Step>,
    limit: usize,
}

impl Default for Journal {
    fn default() -> Self {
        Self::new()
    }
}

impl Journal {
    /// 默认深度 10（= `Prefs.undoSteps` 的默认值；前端每次 undo/redo 都会带 `limit` 过来对齐）
    pub fn new() -> Self {
        Self { undo: VecDeque::new(), redo: Vec::new(), limit: 10 }
    }

    /// 夹逼 1..=100；超出的旧条目**从最旧开始**丢。
    /// 前端 `prefs.undoSteps` 是唯一真源 —— 它改小了下次入栈/撤销就立刻生效。
    pub fn set_limit(&mut self, n: usize) {
        self.limit = n.clamp(1, 100);
        while self.undo.len() > self.limit {
            self.undo.pop_front();
        }
    }

    pub fn limit(&self) -> usize {
        self.limit
    }

    /// 新操作入栈：**重做栈作废**（AC-18）；空步不入栈（免得按一下 Ctrl+Z 什么都不动）。
    pub fn record(&mut self, step: Step) {
        if step.subs.is_empty() {
            return;
        }
        self.undo.push_back(step);
        while self.undo.len() > self.limit {
            self.undo.pop_front();
        }
        self.redo.clear();
    }

    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    pub fn undo_len(&self) -> usize {
        self.undo.len()
    }

    pub fn redo_len(&self) -> usize {
        self.redo.len()
    }

    pub fn pop_undo(&mut self) -> Option<Step> {
        self.undo.pop_back()
    }

    /// 失败保护：这一步**退回**撤销栈（下次还能再撤），不能被"吃掉"。
    pub fn push_undo_back(&mut self, s: Step) {
        self.undo.push_back(s);
        while self.undo.len() > self.limit {
            self.undo.pop_front();
        }
    }

    pub fn pop_redo(&mut self) -> Option<Step> {
        self.redo.pop()
    }

    pub fn push_redo(&mut self, s: Step) {
        self.redo.push(s);
    }

    pub fn push_redo_back(&mut self, s: Step) {
        self.redo.push(s);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step(label: &'static str) -> Step {
        Step {
            label,
            subs: vec![Sub::FsMkdir { path: format!("/tmp/{label}") }],
        }
    }

    #[test]
    fn new_journal_is_empty_and_cannot_undo() {
        let j = Journal::new();
        assert!(!j.can_undo());
        assert!(!j.can_redo());
        assert_eq!(j.limit(), 10);
    }

    #[test]
    fn empty_step_is_not_recorded() {
        let mut j = Journal::new();
        j.record(Step { label: "noop", subs: vec![] });
        assert!(!j.can_undo());
    }

    #[test]
    fn limit_is_clamped_to_1_100() {
        let mut j = Journal::new();
        j.set_limit(0);
        assert_eq!(j.limit(), 1);
        j.set_limit(9999);
        assert_eq!(j.limit(), 100);
    }

    #[test]
    fn record_truncates_from_the_oldest() {
        let mut j = Journal::new();
        j.set_limit(2);
        j.record(step("a"));
        j.record(step("b"));
        j.record(step("c"));
        assert_eq!(j.undo_len(), 2);
        /* 最旧的被丢：先弹出来的是最新的 c，然后 b；a 已经没了 */
        assert_eq!(j.pop_undo().unwrap().label, "c");
        assert_eq!(j.pop_undo().unwrap().label, "b");
        assert!(j.pop_undo().is_none());
    }

    #[test]
    fn new_record_clears_redo() {
        let mut j = Journal::new();
        j.record(step("a"));
        let s = j.pop_undo().unwrap();
        j.push_redo(s);
        assert!(j.can_redo());
        j.record(step("b"));
        assert!(!j.can_redo(), "新操作入栈 = 重做栈作废");
    }

    #[test]
    fn set_limit_smaller_truncates_existing() {
        let mut j = Journal::new();
        j.record(step("a"));
        j.record(step("b"));
        j.record(step("c"));
        j.set_limit(1);
        assert_eq!(j.undo_len(), 1);
        assert_eq!(j.pop_undo().unwrap().label, "c");
    }

    #[test]
    fn push_undo_back_keeps_limit() {
        let mut j = Journal::new();
        j.set_limit(2);
        j.record(step("a"));
        j.record(step("b"));
        let s = j.pop_undo().unwrap();
        j.push_undo_back(s);
        assert_eq!(j.undo_len(), 2);
        j.push_undo_back(step("x"));
        assert_eq!(j.undo_len(), 2, "退回来的那一步也不许顶破上限");
    }

    #[test]
    fn outcome_helpers() {
        assert!(!UndoOutcome::silent().applied);
        assert_eq!(UndoOutcome::silent().message, "");
        assert!(UndoOutcome::ok("已撤销").applied);
        assert!(!UndoOutcome::bad("撤销未完成：x").applied);
    }
}
