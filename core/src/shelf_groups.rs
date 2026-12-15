//! 标签分组（`shelf_groups`）：**只装标签的容器**，自己没有成员。
//!
//! # 为什么单独一张表
//!
//! `shelves` 的核心不变量是"每个 shelf 都能解析出自己的成员"。标签分组装的是
//! **别的 shelf**，不是素材：
//!
//! - 它没有成员行 → `item_cnt` / `live_cnt` 对它没有意义；
//! - 硬塞进 `shelves` 就得在解析函数里开一个特例分支，`kind` 枚举也被迫多一个值，
//!   而 owner 定的枚举是四种（group / snap / tag / rule）。
//!
//! 容器和成员集合是两种东西，分开存比"一张表 + 特例分支"更省事。
//!
//! # 一个分组一个 shelf
//!
//! 归属关系存在 `shelves.grp`（1:N，不是 M:N）—— 现状 `tag_groups` 也是 1:N。
//! 加关联表只多一次 JOIN 和一处可能不一致的冗余。
//! 删分组时 `shelves.grp` 由外键 `ON DELETE SET NULL` 变成 NULL：
//! **删容器不等于删标签**（标签是用户几年攒出来的东西，不能因为整理容器没了就消失）。

use rusqlite::{params, Connection, OptionalExtension};

use crate::db::{self, Res};

fn e2s<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

/// `shelf_groups` 的一行。
#[derive(Debug, Clone, PartialEq)]
pub struct ShelfGroupRow {
    pub id: i64,
    pub name: String,
    /// 语义色键（`red` / `teal` …），不存 `#RRGGBB`
    pub color: Option<String>,
    pub sort: i64,
    pub created_at: i64,
}

/// 标签分组的存储层（无状态，连接由调用方从 `App::reg` 借出）。
pub struct ShelfGroups;

impl ShelfGroups {
    /// 全部分组，按 `(sort, name NOCASE)` —— 侧栏顺序的唯一来源。
    pub fn list(c: &Connection) -> Res<Vec<ShelfGroupRow>> {
        let mut st = c
            .prepare(
                "SELECT id, name, color, sort, created_at FROM shelf_groups \
                  ORDER BY sort, name COLLATE NOCASE",
            )
            .map_err(e2s)?;
        let mut rows = st.query([]).map_err(e2s)?;
        let mut out: Vec<ShelfGroupRow> = Vec::new();
        while let Some(r) = rows.next().map_err(e2s)? {
            out.push(row_from(r).map_err(e2s)?);
        }
        Ok(out)
    }

    /// 取一个（不存在给 `None`）。
    pub fn get(c: &Connection, id: i64) -> Res<Option<ShelfGroupRow>> {
        c.query_row(
            "SELECT id, name, color, sort, created_at FROM shelf_groups WHERE id = ?1",
            params![id],
            row_from,
        )
        .optional()
        .map_err(e2s)
    }

    /// 新建。重名直接报错（`ux_shelf_groups_name` 是精确比较的唯一索引）。
    pub fn create(c: &Connection, name: &str, color: Option<&str>) -> Res<i64> {
        let name = name.trim();
        if name.is_empty() {
            return Err("分组名不能为空".to_string());
        }
        reject_duplicate(c, name, None)?;
        c.execute(
            "INSERT INTO shelf_groups (name, color, sort, created_at) VALUES (?1, ?2, 0, ?3)",
            params![name, color, db::now_ts()],
        )
        .map_err(e2s)?;
        Ok(c.last_insert_rowid())
    }

    /// 改名（同样查重，排除自己）。
    pub fn rename(c: &Connection, id: i64, name: &str) -> Res<()> {
        let name = name.trim();
        if name.is_empty() {
            return Err("分组名不能为空".to_string());
        }
        Self::get(c, id)?.ok_or_else(|| format!("没有这个标签分组（#{id}）"))?;
        reject_duplicate(c, name, Some(id))?;
        c.execute(
            "UPDATE shelf_groups SET name = ?1 WHERE id = ?2",
            params![name, id],
        )
        .map_err(e2s)?;
        Ok(())
    }

    /// 设色（`None` = 清掉）。
    pub fn set_color(c: &Connection, id: i64, color: Option<&str>) -> Res<()> {
        let n = c
            .execute(
                "UPDATE shelf_groups SET color = ?1 WHERE id = ?2",
                params![color, id],
            )
            .map_err(e2s)?;
        if n == 0 {
            return Err(format!("没有这个标签分组（#{id}）"));
        }
        Ok(())
    }

    /// 设排序（侧栏拖动）。
    pub fn set_sort(c: &Connection, id: i64, sort: i64) -> Res<()> {
        let n = c
            .execute(
                "UPDATE shelf_groups SET sort = ?1 WHERE id = ?2",
                params![sort, id],
            )
            .map_err(e2s)?;
        if n == 0 {
            return Err(format!("没有这个标签分组（#{id}）"));
        }
        Ok(())
    }

    /// 删分组。`shelves.grp` 由外键 `ON DELETE SET NULL` 处理（**标签本身不删**）。
    ///
    /// 这里的正确性**完全依赖** `PRAGMA foreign_keys=ON`（由 `db::open_inner` 统一设置，
    /// 见施工图附录 C 事实 19）。如果哪天有人自己 `Connection::open` 一个连接来跑这句，
    /// 就会留下指向不存在分组的 `grp` —— 所以本模块坚持"连接必须来自 `App`"。
    pub fn delete(c: &Connection, id: i64) -> Res<()> {
        let n = c
            .execute("DELETE FROM shelf_groups WHERE id = ?1", params![id])
            .map_err(e2s)?;
        if n == 0 {
            return Err(format!("没有这个标签分组（#{id}）"));
        }
        Ok(())
    }

    /// 这个分组里装了多少个 shelf（侧栏显示用，一条 SQL 走 `idx_shelves_grp`）。
    pub fn shelf_count(c: &Connection, id: i64) -> Res<i64> {
        c.query_row(
            "SELECT COUNT(*) FROM shelves WHERE grp = ?1",
            params![id],
            |r| r.get(0),
        )
        .map_err(e2s)
    }
}

fn row_from(r: &rusqlite::Row<'_>) -> rusqlite::Result<ShelfGroupRow> {
    Ok(ShelfGroupRow {
        id: r.get(0)?,
        name: r.get(1)?,
        color: r.get(2)?,
        sort: r.get(3)?,
        created_at: r.get(4)?,
    })
}

/* ------------------------------------------------------------ 标签树（0.8） */

/// 标签树里的一片叶子：一个 `tag` 或 `rule` 型 shelf。
///
/// 为什么只带**侧栏要显示的那几列**（施工图 §6「`am_tags` → `am_shelf_tag_tree`」）：
/// 整棵树一次返回（≤500 个标签 ≈ 50 KB），所以叶子必须是"渲染一行就够"的形状；
/// 把 `ShelfRow` 全字段塞进来会让 IPC 载荷翻几倍，而 `rule_json` / 时间戳树里用不上
/// （要用的时候按 id 单独查）。
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TagLeaf {
    pub id: i64,
    /// `"tag"` / `"rule"`（前端据此决定"能不能往里拖图"）
    pub kind: String,
    pub name: String,
    pub color: Option<String>,
    pub sort: i64,
    /// `shelves.item_cnt`（成员行数，含占位；`rule` 恒 0）
    pub item_cnt: i64,
    /// 侧栏该显示的张数：`rule` 读 `rule_cnt`，其余读 `live_cnt`（**D1** 的唯一分支处）
    pub shown_cnt: Option<i64>,
    /// "其中 K 项缺失"（`rule` 恒 `None`）
    pub missing_cnt: Option<i64>,
    /// 计数采样时间（界面据此提示"数字可能过期"）
    pub cnt_at: i64,
}

impl From<&crate::shelf::ShelfRow> for TagLeaf {
    fn from(r: &crate::shelf::ShelfRow) -> Self {
        TagLeaf {
            id: r.id,
            kind: r.kind.as_str().to_string(),
            name: r.name.clone(),
            color: r.color.clone(),
            sort: r.sort,
            item_cnt: r.item_cnt,
            shown_cnt: r.shown_count(),
            missing_cnt: r.missing_count(),
            cnt_at: r.cnt_at,
        }
    }
}

/// 标签树的一个分组节点（`shelf_groups` 的一行 + 它装的标签）。
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TagGroupNode {
    pub id: i64,
    pub name: String,
    pub color: Option<String>,
    pub sort: i64,
    pub shelves: Vec<TagLeaf>,
}

/// 一棵完整的标签树：分组 + **未分组**（`grp IS NULL`）。
///
/// 未分组必须单独一格，不能"挂在最后一个组下面"：用户把标签移出分组后
/// 界面要能立刻看到它回到根上，而不是消失。
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ShelfTagTree {
    /// 分组节点，按 `(sort, name NOCASE)`
    pub groups: Vec<TagGroupNode>,
    /// 没有分组的标签（含全部 `rule`：规则也可以进分组，没进就在这里）
    pub ungrouped: Vec<TagLeaf>,
    /// 标签总数（含 `rule`）—— 前端显示"共 N 个标签"用它，不必自己数
    pub total: i64,
}

/// 建一棵整树（**一次查完**：一条 `shelf_groups` + 一条 `shelves`，然后在内存里分组）。
///
/// 为什么不用 N+1 条查询（每个组一条）：标签面板每次打开都要这棵树，
/// 而 N+1 在 200 个分组时就是 201 次 prepare —— 树本身只有几十 KB，一次扫完最快。
/// 排序口径与侧栏一致（`kind, sort, name NOCASE`），不许在这里换一套。
pub fn tag_tree(c: &Connection) -> Res<ShelfTagTree> {
    let groups = ShelfGroups::list(c)?;
    let mut nodes: Vec<TagGroupNode> = groups
        .iter()
        .map(|g| TagGroupNode {
            id: g.id,
            name: g.name.clone(),
            color: g.color.clone(),
            sort: g.sort,
            shelves: Vec::new(),
        })
        .collect();
    let mut out = ShelfTagTree {
        groups: Vec::new(),
        ungrouped: Vec::new(),
        total: 0,
    };
    // 只取 tag / rule：`group` / `snap` 不在标签树里（它们是侧栏的另一栏）
    let rows = crate::shelf::ShelfStore::list(c, None)?;
    for r in rows {
        if !matches!(r.kind, crate::shelf::ShelfKind::Tag | crate::shelf::ShelfKind::Rule) {
            continue;
        }
        out.total += 1;
        let leaf = TagLeaf::from(&r);
        match r.grp.and_then(|g| nodes.iter().position(|n| n.id == g)) {
            Some(i) => nodes[i].shelves.push(leaf),
            None => out.ungrouped.push(leaf),
        }
    }
    /* 空分组**保留**（用户刚建完就往里拖标签，那时它一定是空的 —— 提前滤掉等于
       "新建分组没反应"）。`ShelfGroups::list` 已按 (sort, name) 排好，直接沿用。 */
    out.groups = nodes;
    Ok(out)
}

fn reject_duplicate(c: &Connection, name: &str, except: Option<i64>) -> Res<()> {
    let hit: Option<i64> = c
        .query_row(
            "SELECT id FROM shelf_groups WHERE name = ?1 LIMIT 1",
            params![name],
            |r| r.get(0),
        )
        .optional()
        .map_err(e2s)?;
    if let Some(id) = hit {
        if Some(id) != except {
            return Err(format!(
                "已有同名标签分组「{name}」—— 直接用它，或者换个名字"
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shelf::fixture::*;
    use crate::shelf::{ShelfKind, ShelfOpts, ShelfStore};

    /// AC-D03：删分组 → `shelves.grp` 变 NULL；标签与它的成员一个都不许丢。
    #[test]
    fn ac_d03_delete_group_only_detaches_shelves() {
        let dir = tmp_dir("groups-d03");
        let c = index_db(&dir);

        let g = ShelfGroups::create(&c, "客户", Some("red")).unwrap();
        assert_eq!(ShelfGroups::list(&c).unwrap().len(), 1);
        assert_eq!(ShelfGroups::get(&c, g).unwrap().unwrap().color.as_deref(), Some("red"));

        let t1 = ShelfStore::create(
            &c,
            ShelfKind::Tag,
            "客户稿",
            &ShelfOpts {
                grp: Some(g),
                ..Default::default()
            },
        )
        .unwrap();
        let t2 = ShelfStore::create(
            &c,
            ShelfKind::Tag,
            "客户反馈",
            &ShelfOpts {
                grp: Some(g),
                ..Default::default()
            },
        )
        .unwrap();
        // 标签成员也造两条：删分组绝不能碰到成员行
        ShelfStore::add_items(&c, t1, &[crate::ids::gid(1, 1), crate::ids::gid(1, 2)]).unwrap();
        assert_eq!(ShelfGroups::shelf_count(&c, g).unwrap(), 2);

        ShelfGroups::delete(&c, g).unwrap();
        assert!(ShelfGroups::get(&c, g).unwrap().is_none());
        for id in [t1, t2] {
            let row = ShelfStore::get(&c, id).unwrap().expect("标签不许被删");
            assert_eq!(row.grp, None, "删分组只是把标签挪出分组");
        }
        assert_eq!(ShelfStore::item_count(&c, t1).unwrap(), 2, "成员行不受影响");
        assert_eq!(ShelfGroups::shelf_count(&c, g).unwrap(), 0);

        // 重名与空名
        ShelfGroups::create(&c, "参考", None).unwrap();
        assert!(ShelfGroups::create(&c, "参考", None)
            .expect_err("重名必须失败")
            .contains("已有同名标签分组"));
        assert!(ShelfGroups::create(&c, "  ", None).is_err());
        let r = ShelfGroups::list(&c).unwrap()[0].id;
        ShelfGroups::rename(&c, r, "参考").expect("改成自己的名字不算撞名");
        ShelfGroups::create(&c, "其它", None).unwrap();
        assert!(ShelfGroups::rename(&c, r, "其它").is_err());
        assert!(ShelfGroups::set_sort(&c, r, 5).is_ok());
        assert_eq!(ShelfGroups::get(&c, r).unwrap().unwrap().sort, 5);
        assert!(ShelfGroups::delete(&c, 999).is_err());

        drop(c);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 标签树：分组节点 + **未分组**一格；`group` / `snap` 不进树；空分组要保留。
    #[test]
    fn tag_tree_groups_and_ungrouped() {
        let dir = tmp_dir("tag-tree");
        let c = index_db(&dir);

        let g = ShelfGroups::create(&c, "客户", Some("red")).unwrap();
        let empty = ShelfGroups::create(&c, "以后用", None).unwrap();
        let in_grp = ShelfStore::create(
            &c,
            ShelfKind::Tag,
            "客户稿",
            &ShelfOpts {
                grp: Some(g),
                ..Default::default()
            },
        )
        .unwrap();
        ShelfStore::add_items(&c, in_grp, &[crate::ids::gid(1, 1), crate::ids::gid(1, 2)]).unwrap();
        let loose = ShelfStore::create(&c, ShelfKind::Tag, "随手", &ShelfOpts::default()).unwrap();
        let rule = ShelfStore::create(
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
        // 侧栏的另一栏，**不该**出现在标签树里
        ShelfStore::create(&c, ShelfKind::Group, "参考", &ShelfOpts::default()).unwrap();
        ShelfStore::create(&c, ShelfKind::Snap, "快照", &ShelfOpts::default()).unwrap();

        let tree = tag_tree(&c).unwrap();
        assert_eq!(tree.groups.len(), 2, "两个分组都要在（含空的那个）");
        assert_eq!(tree.groups[0].name, "以后用", "按 (sort, name) 排");
        assert_eq!(tree.groups[0].id, empty);
        assert!(tree.groups[0].shelves.is_empty(), "空分组要保留，不许提前滤掉");
        let cust = tree
            .groups
            .iter()
            .find(|n| n.name == "客户")
            .expect("「客户」分组必须在");
        assert_eq!(cust.id, g);
        assert_eq!(cust.shelves.len(), 1);
        assert_eq!(cust.shelves[0].id, in_grp);
        assert_eq!(cust.shelves[0].kind, "tag");
        assert_eq!(cust.shelves[0].item_cnt, 2);
        /* AM081-510：`live_cnt` 还停在"新建时的 0"、而 `cnt_at == 0`（一次都没对账）
           ⇒ 计数是**未知**。以前这里断言 `shown = Some(0)` / `missing = Some(2)`，
           等于把"2 项全是好图却报缺 2 项"写成期望 —— 真机上那 3 张是彩色正常缩略图，
           `shelf_items.asset_gid` 也没有 NULL 行，所以"缺 2"是谎。
           **不许拿 `item_cnt - live_cnt` 反算过期计数**：那正是 510 的病根。 */
        assert_eq!(cust.shelves[0].shown_cnt, None);
        assert_eq!(cust.shelves[0].missing_cnt, None);

        assert_eq!(tree.ungrouped.len(), 2, "未分组的：一个手工标签 + 一个规则");
        let names: Vec<&str> = tree.ungrouped.iter().map(|l| l.name.as_str()).collect();
        assert!(names.contains(&"随手"), "{names:?}");
        assert!(names.contains(&"psd"), "规则也在这棵树里：{names:?}");
        let r = tree.ungrouped.iter().find(|l| l.id == rule).unwrap();
        assert_eq!(r.kind, "rule");
        assert_eq!(r.missing_cnt, None, "规则没有占位概念");
        assert_eq!(tree.total, 3, "只数标签（含规则）");
        assert!(
            !tree.ungrouped.iter().any(|l| l.id == loose && l.kind != "tag"),
            "「随手」是 tag"
        );

        drop(c);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
