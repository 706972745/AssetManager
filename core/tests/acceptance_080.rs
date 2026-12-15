//! AssetManager 0.8（AM-0009-shelves-0.8）**端到端验收**。
//!
//! 这个文件不重复 `core/src/**` 里的单元测试，它的任务是按施工图
//! `docs/plans/assetmanager-0.8-shelves-design.md` 的 **§10 验收清单**在
//! **真实文件 + 真 SQLite** 上逐条跑一遍：
//!
//! - A 组 = §10.2 数据模型正确性（ac01–ac08）
//! - B 组 = §10.3 关键流程（ac09–ac21），每条都造真文件
//! - C 组 = §10.5 破坏性动作安全（ac22–ac24）
//! - D 组 = 真实规模（ac25 / ac26，用 owner 授权的 36k 文件目录）
//!
//! # 三条纪律（写在这里，免得以后有人"优化"掉）
//!
//! 1. **破坏性动作只作用在临时副本上**：每个测试用
//!    `AM_QA_TMP`（默认 `_qa-tmp/<tag>-<pid>/`）这个一次性沙箱，跑之前先整目录删掉。
//!    真实规模素材目录由环境变量 `AM_BIG_DIR` 指定并**只读**，
//!    只有 ac25/ac26 会往上加库（那是它自己被授权的用法）。
//! 2. **数据目录绝不共用**：每个测试各自 `App::open(<沙箱>/data)`，绕开
//!    `AM_DATA_DIR`（它走 `OnceLock`，同进程只认一次）。
//! 3. **断言不许为了让测试过而放宽**：算不出来的写 `not_run` 并在 `note()`
//!    里留原因，不写成"看起来通过"。
//!
//! 证据（耗时、条数、原始数字）通过 [`note`] 追加到测试沙箱里的 `evidence.log`：
//! 测试默认不打印 stdout，只有落在文件里才能在不在 TTY 的构建日志里看见。

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use am_core::carry;
use am_core::fsops::{self, CopyPolicy, FsOps};
use am_core::ids;
use am_core::lib_remove::{self, LibRemovePlan};
use am_core::model::AssetQuery;
use am_core::reg::AutoRule;
use am_core::shelf::{ShelfKind, ShelfOpts, ShelfStore};
use am_core::shelf_detach::{self, DetachPlan, PruneOpts};
use am_core::shelf_groups::ShelfGroups;
use am_core::shelf_recount;
use am_core::shelf_reset::{self, BoardScope, ResetScope};
use am_core::shelf_resolve::{self, ItemState};
use am_core::trash;
use am_core::App;

/* ==================================================================== 台架 */

/// 验收台的根（可用 `AM_QA_TMP` 覆盖；默认系统临时目录，不写死本机盘符）。
fn qa_root() -> PathBuf {
    let p = std::env::var("AM_QA_TMP")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir().join("assetmanager-qa-tmp"));
    let _ = std::fs::create_dir_all(&p);
    p
}

fn note(msg: &str) {
    let p = qa_root().join("evidence.log");
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&p) {
        let _ = writeln!(f, "{msg}");
    }
}

/// 一个一次性沙箱：`<qa_root>/<tag>-<pid>/`。
struct Qa {
    base: PathBuf,
}

impl Qa {
    fn new(tag: &str) -> Qa {
        let base = qa_root().join(format!("{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).expect("建沙箱");
        Qa { base }
    }

    /// 建一个（可能是嵌套的）目录并返回它的路径。
    fn dir(&self, rel: &str) -> PathBuf {
        let p = self.base.join(rel);
        std::fs::create_dir_all(&p).expect("建目录");
        p
    }

    /// 这个沙箱专属的数据目录（**每个测试各不相同**，`AM_DATA_DIR` 不参与）。
    fn open(&self) -> App {
        App::open(self.base.join("data")).expect("App::open 失败")
    }
}

/// 路径 → 字符串，并且**统一分隔符**。
///
/// 必须统一：`dirs.path` 存的是"扫描时给的那个字符串"，而 `db::asset_id_by_path`
/// 只把 `/` 换成 `\` 再 rsplit。混着写（`.../_qa-tmp\ac06\lib/a`）就会出现
/// "文件明明扫进来了，按路径查却是空"的假失败。
fn s(p: &Path) -> String {
    p.to_string_lossy().replace('/', "\\")
}

/// 数据目录（`App::data_dir` 是 pub 字段）：回收站 / 备份都在它下面。
fn data_dir(app: &App) -> PathBuf {
    app.data_dir.clone()
}

/// 1×1 透明 PNG（真文件：`imageinfo::dimensions` 能读出 1×1，`hash_path` 能算真哈希）。
const PNG1: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4,
    0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00, 0x01, 0x00, 0x00,
    0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE,
    0x42, 0x60, 0x82,
];

/// 一份"真 PNG + 尾随标记"的文件内容。`salt` 相同 → **字节完全相同**（同 hash）。
fn png(salt: &str) -> Vec<u8> {
    let mut v = PNG1.to_vec();
    v.extend_from_slice(salt.as_bytes());
    v
}

fn put_png(dir: &Path, name: &str, salt: &str) -> PathBuf {
    let p = dir.join(name);
    std::fs::write(&p, png(salt)).expect("写文件");
    p
}

/// 把文件的 mtime 钉在某一秒（Windows 的 mtime 精度是 100ns，但索引只存到秒）。
fn set_mtime(p: &Path, unix_secs: u64) {
    let f = std::fs::OpenOptions::new()
        .write(true)
        .open(p)
        .expect("打开文件改时间");
    f.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(unix_secs))
        .expect("设置 mtime");
}

/* ------------------------------------------------ 不依赖 rusqlite 的查询小工具 */
/* 集成测试是**外部 crate**，只用 `am_core` 的公开 API（core 没把 rusqlite 放进
   dev-dependencies）。所以这里一律通过 `App::shelf_db()` / `App::lib_conn()`
   拿到连接、再用**内联 SQL** 读断言 —— 类型都不需要写出来。 */

fn index_i64(app: &App, sql: &str) -> i64 {
    app.shelf_db()
        .query_row(sql, [], |r| r.get(0))
        .unwrap_or_else(|e| panic!("SQL 失败（{sql}）：{e}"))
}

fn index_text(app: &App, sql: &str) -> String {
    app.shelf_db()
        .query_row(sql, [], |r| r.get(0))
        .unwrap_or_else(|e| panic!("SQL 失败（{sql}）：{e}"))
}

fn index_exec(app: &App, sql: &str) {
    app.shelf_db()
        .execute_batch(sql)
        .unwrap_or_else(|e| panic!("SQL 失败（{sql}）：{e}"));
}

fn lib_i64(app: &App, lib_id: i64, sql: &str) -> i64 {
    let c = app.lib_conn(lib_id).expect("库没打开");
    c.query_row(sql, [], |r| r.get(0))
        .unwrap_or_else(|e| panic!("SQL 失败（{sql}）：{e}"))
}

fn lib_text(app: &App, lib_id: i64, sql: &str) -> String {
    let c = app.lib_conn(lib_id).expect("库没打开");
    c.query_row(sql, [], |r| r.get(0))
        .unwrap_or_else(|e| panic!("SQL 失败（{sql}）：{e}"))
}

fn lib_exec(app: &App, lib_id: i64, sql: &str) {
    let c = app.lib_conn(lib_id).expect("库没打开");
    c.execute_batch(sql)
        .unwrap_or_else(|e| panic!("SQL 失败（{sql}）：{e}"))
}

/* -------------------------------------------------------------- 场景搭建 */

fn lib_id(app: &App, root: &Path) -> i64 {
    app.lib_for_path(&s(root))
        .unwrap_or_else(|| panic!("这个根目录没登记成库：{}", s(root)))
}

/// 扫一个库根（**只能是库根**：传子目录会被 `ensure_lib` 当成新库），返回素材行数。
fn scan(app: &mut App, root: &Path) -> usize {
    app.scan(&s(root), |_| {}).expect("扫描失败");
    count_assets(app, lib_id(app, root))
}

fn count_assets(app: &App, lib_id: i64) -> usize {
    lib_i64(app, lib_id, "SELECT COUNT(*) FROM assets") as usize
}

fn gids_of_lib(app: &App, lib_id: i64) -> Vec<i64> {
    app.list(&AssetQuery {
        libs: Some(vec![lib_id]),
        limit: Some(1000),
        ..Default::default()
    })
    .expect("列素材")
    .into_iter()
    .map(|a| a.id)
    .collect()
}

fn gid_of(app: &App, lib_id: i64, path: &Path) -> i64 {
    let conn = app.lib_conn(lib_id).expect("库没打开");
    let local = am_core::db::asset_id_by_path(conn, &s(path))
        .expect("查路径")
        .unwrap_or_else(|| panic!("索引里没有 {}（忘了扫描？）", s(path)));
    ids::gid(lib_id, local)
}

/// 给全库补 `hash_x`（`shelf_items.hash` 的来源；也是 `shelf_repair` 的第一凭据）。
fn hash_all(app: &mut App) {
    app.dupes_exact(500_000).expect("算 hash");
}

fn mk_shelf(app: &App, kind: ShelfKind, name: &str, gids: &[i64]) -> i64 {
    let id = ShelfStore::create(app.shelf_db(), kind, name, &ShelfOpts::default())
        .unwrap_or_else(|e| panic!("建 {name} 失败：{e}"));
    let rep = ShelfStore::add_filtered(app.shelf_db(), app, id, gids)
        .unwrap_or_else(|e| panic!("加成员失败：{e}"));
    assert_eq!(
        rep.inserted,
        gids.len(),
        "「{name}」成员必须一条不落地写进去（dropped = {}）",
        rep.dropped
    );
    id
}

fn mk_rule(app: &App, name: &str, ext: &str) -> i64 {
    ShelfStore::create(
        app.shelf_db(),
        ShelfKind::Rule,
        name,
        &ShelfOpts {
            rule: Some(AutoRule {
                ext: vec![ext.to_string()],
                ..Default::default()
            }),
            ..Default::default()
        },
    )
    .unwrap_or_else(|e| panic!("建规则标签 {name} 失败：{e}"))
}

fn item_cnt(app: &App, shelf_id: i64) -> i64 {
    index_i64(app, &format!("SELECT item_cnt FROM shelves WHERE id = {shelf_id}"))
}

fn live_cnt(app: &App, shelf_id: i64) -> Option<i64> {
    let c = am_core::shelf::ShelfStore::get(app.shelf_db(), shelf_id)
        .expect("取 shelves 行")
        .expect("分类不存在");
    c.live_cnt
}

/// 这张素材现在在哪些分类里（按名字，稳定排序）。
fn tags_of(app: &App, gid: i64) -> Vec<String> {
    let mut v: Vec<String> = ShelfStore::of_asset(app.shelf_db(), gid)
        .expect("反查归属")
        .into_iter()
        .map(|r| r.name)
        .collect();
    v.sort();
    v
}

/// §4.5 P3 的两组聚合数（入库前后必须逐字相同）。
fn shelf_snapshot(app: &App) -> (String, String) {
    (
        // 施工图 §10.3 写的是 `SELECT COUNT(*), MAX(seq), SUM(item_cnt) FROM shelf_items`
        // —— 但 `shelf_items` **没有** `item_cnt` 列（那是 `shelves` 的列）。
        // 这里按语义拆成两组：成员行用 COUNT/MAX(seq)，计数用 shelves 的 SUM。
        index_text(
            app,
            "SELECT COUNT(*) || ',' || COALESCE(MAX(seq),0) FROM shelf_items",
        ),
        index_text(
            app,
            "SELECT COALESCE(SUM(item_cnt),0) || ',' || COALESCE(SUM(live_cnt),0) FROM shelves",
        ),
    )
}

fn real_rows(app: &App, shelf_id: i64) -> i64 {
    index_i64(
        app,
        &format!("SELECT COUNT(*) FROM shelf_items WHERE shelf_id = {shelf_id}"),
    )
}

/* ================================================================ A 组 §10.2 */

/// **ac01** §10.2：同 `(kind,name)` 建两次 → 第二次失败；不同 kind 同名 → 都成功。
#[test]
fn ac01_shelf_name_uniqueness() {
    let qa = Qa::new("ac01");
    let root = qa.dir("lib/a");
    put_png(&root, "a.png", "a");
    let mut app = qa.open();
    scan(&mut app, &root);

    ShelfStore::create(app.shelf_db(), ShelfKind::Group, "参考", &ShelfOpts::default())
        .expect("第一次建分组必须成功");
    let e = ShelfStore::create(app.shelf_db(), ShelfKind::Group, "参考", &ShelfOpts::default())
        .expect_err("同 kind 同名必须失败");
    assert!(e.contains("参考"), "错误文案要点出名字：{e}");
    note(&format!("ac01 重复建名错误文案 = {e}"));

    // 不同 kind 同名：分组「参考」与标签「参考」是两种东西
    ShelfStore::create(app.shelf_db(), ShelfKind::Tag, "参考", &ShelfOpts::default())
        .expect("分组与标签可以同名");
    ShelfStore::create(app.shelf_db(), ShelfKind::Snap, "参考", &ShelfOpts::default())
        .expect("分组与快照可以同名");
    assert_eq!(index_i64(&app, "SELECT COUNT(*) FROM shelves WHERE name = '参考'"), 3);
}

/// **ac02** §10.2：`kind='rule'` 且 `rule_json` 为空 → 建失败（CHECK 生效）。
#[test]
fn ac02_rule_requires_rule_json() {
    let qa = Qa::new("ac02");
    let app = qa.open();

    // 应用层：rule 不带规则 → 必须报错，不许建出"永不命中"的规则标签
    let e = ShelfStore::create(app.shelf_db(), ShelfKind::Rule, "空规则", &ShelfOpts::default())
        .expect_err("rule 没有 rule_json 必须失败");
    note(&format!("ac02 应用层错误 = {e}"));

    // 数据库层：绕开应用层直接 INSERT，CHECK 必须挡住
    let raw = app
        .shelf_db()
        .execute_batch(
            "INSERT INTO shelves (kind, name, created_at, updated_at) \
             VALUES ('rule', '裸插空规则', 0, 0)",
        )
        .expect_err("CHECK 必须挡住 rule_json IS NULL");
    let msg = raw.to_string();
    assert!(
        msg.to_lowercase().contains("check"),
        "必须是 CHECK 约束挡住（而不是别的原因）：{msg}"
    );
    note(&format!("ac02 数据库层错误 = {msg}"));

    // `{}` 也要挡住（AutoRule 带 serde(default)，{} 能过"非空"但永远不会命中）
    let raw2 = app
        .shelf_db()
        .execute_batch(
            "INSERT INTO shelves (kind, name, rule_json, created_at, updated_at) \
             VALUES ('rule', '空对象规则', '{}', 0, 0)",
        )
        .expect_err("CHECK 必须挡住 rule_json = '{}'");
    note(&format!("ac02 空对象错误 = {}", raw2));
    assert_eq!(index_i64(&app, "SELECT COUNT(*) FROM shelves"), 0);
}

/// **ac03** §10.2：`kind='group'` 且带 `rule_json` → 建失败。
#[test]
fn ac03_non_rule_rejects_rule_json() {
    let qa = Qa::new("ac03");
    let app = qa.open();

    let e = ShelfStore::create(
        app.shelf_db(),
        ShelfKind::Group,
        "带规则的分组",
        &ShelfOpts {
            rule: Some(AutoRule {
                ext: vec!["psd".into()],
                ..Default::default()
            }),
            ..Default::default()
        },
    )
    .expect_err("分组不许带 rule_json");
    note(&format!("ac03 应用层错误 = {e}"));

    let raw = app
        .shelf_db()
        .execute_batch(
            "INSERT INTO shelves (kind, name, rule_json, created_at, updated_at) \
             VALUES ('group', '裸插带规则的分组', '{\"ext\":[\"psd\"]}', 0, 0)",
        )
        .expect_err("CHECK 必须挡住 group + rule_json");
    assert!(raw.to_string().to_lowercase().contains("check"), "{raw}");
    assert_eq!(index_i64(&app, "SELECT COUNT(*) FROM shelves"), 0);
}

/// **ac04** §10.2：删 `shelf_groups` 行 → `shelves.grp` 变 NULL（不是被删）。
#[test]
fn ac04_delete_group_nulls_grp() {
    let qa = Qa::new("ac04");
    let root = qa.dir("lib/a");
    put_png(&root, "a.png", "a");
    let mut app = qa.open();
    scan(&mut app, &root);
    let gid = gid_of(&app, lib_id(&app, &root), &root.join("a.png"));

    let grp = ShelfGroups::create(app.shelf_db(), "客户", Some("teal")).expect("建标签分组");
    let tag = ShelfStore::create(
        app.shelf_db(),
        ShelfKind::Tag,
        "客户稿",
        &ShelfOpts {
            grp: Some(grp),
            ..Default::default()
        },
    )
    .expect("建带分组的标签");
    ShelfStore::add_filtered(app.shelf_db(), &app, tag, &[gid]).expect("加成员");
    assert_eq!(index_i64(&app, &format!("SELECT grp FROM shelves WHERE id = {tag}")), grp);

    ShelfGroups::delete(app.shelf_db(), grp).expect("删标签分组");

    let row = ShelfStore::get(app.shelf_db(), tag).expect("取行").expect("标签不该被删");
    assert_eq!(row.grp, None, "删分组后 grp 必须是 NULL（不是把标签一起删掉）");
    assert_eq!(
        index_i64(&app, "SELECT COUNT(*) FROM shelf_items"),
        1,
        "标签的成员行也不许被连带删掉"
    );
}

/// **ac05** §10.2：删 `shelves` 行 → 其 `shelf_items` 全消失（CASCADE）。
#[test]
fn ac05_delete_shelf_cascades_items() {
    let qa = Qa::new("ac05");
    let root = qa.dir("lib/a");
    for i in 0..3 {
        put_png(&root, &format!("p{i}.png"), &format!("p{i}"));
    }
    let mut app = qa.open();
    scan(&mut app, &root);
    let lid = lib_id(&app, &root);
    let gids = gids_of_lib(&app, lid);

    // 先确认 FK 真的开着（附录 C 事实 8：CASCADE 生效的前提）
    assert_eq!(index_i64(&app, "PRAGMA foreign_keys"), 1, "index.db 必须 foreign_keys=ON");

    let id = mk_shelf(&app, ShelfKind::Group, "三张", &gids);
    assert_eq!(real_rows(&app, id), 3);
    ShelfStore::delete(app.shelf_db(), id, None).expect("删分类");
    assert_eq!(
        index_i64(&app, &format!("SELECT COUNT(*) FROM shelf_items WHERE shelf_id = {id}")),
        0,
        "CASCADE 必须把成员行一起带走"
    );
    assert_eq!(index_i64(&app, "SELECT COUNT(*) FROM shelf_items"), 0);
}

/// **ac06** §10.2 / §3.2.1：两张**同 hash、不同 gid** 的素材加进同一 shelf → 两条。
///
/// 这是 0.8 相对旧模型（快照按 hash 认成员）的**关键反转**：身份是 `(shelf_id, asset_gid)`。
#[test]
fn ac06_same_hash_two_gids_both_kept() {
    let qa = Qa::new("ac06");
    let root = qa.dir("lib/a");
    // 同一份字节，两个文件名 → 两条 assets 行、两个 gid、**同一个 hash**
    put_png(&root, "a.png", "same");
    put_png(&root, "a-copy.png", "same");
    let mut app = qa.open();
    assert_eq!(scan(&mut app, &root), 2, "同内容两份副本 → 两条素材（扫描不按哈希去重）");
    let lid = lib_id(&app, &root);
    hash_all(&mut app);

    let g1 = gid_of(&app, lid, &root.join("a.png"));
    let g2 = gid_of(&app, lid, &root.join("a-copy.png"));
    assert_ne!(g1, g2, "两个副本必须是两个 gid");
    let h1 = lib_i64(&app, lid, &format!("SELECT LENGTH(hash_x) FROM assets WHERE id = {}", ids::ungid(g1).1));
    let h2 = lib_i64(&app, lid, &format!("SELECT LENGTH(hash_x) FROM assets WHERE id = {}", ids::ungid(g2).1));
    assert!(h1 > 0 && h2 > 0, "两个副本都要算过 hash（{h1} / {h2}）");
    let hex1 = lib_i64(
        &app,
        lid,
        &format!(
            "SELECT COUNT(*) FROM assets WHERE id = {} AND hash_x = (SELECT hash_x FROM assets WHERE id = {})",
            ids::ungid(g1).1,
            ids::ungid(g2).1
        ),
    );
    assert_eq!(hex1, 1, "两份副本的内容哈希必须相同（这是本条的成立前提）");

    let id = mk_shelf(&app, ShelfKind::Tag, "同图两份", &[g1, g2]);
    let page = shelf_resolve::resolve_page(app.shelf_db(), &app, id, None, 100).expect("解析一页");
    assert_eq!(page.items.len(), 2, "同 hash 不同 gid → 必须是两条成员");
    assert_eq!(page.total, 2, "item_cnt 也是 2");
    let stored = index_i64(
        &app,
        &format!("SELECT COUNT(DISTINCT hash) FROM shelf_items WHERE shelf_id = {id}"),
    );
    assert_eq!(stored, 1, "两行存的 hash 字符串是同一个（证明它真的是同内容）");
    note("ac06 同 hash 两份副本 → 2 条成员（0.8 反转成立）");
}

/// **ac07** §10.2 / §3.2.2：在 A 上取消标签 → B 仍在（同一 hash 两个 gid）。
#[test]
fn ac07_untag_a_keeps_b() {
    let qa = Qa::new("ac07");
    let root = qa.dir("lib/a");
    put_png(&root, "a.png", "same");
    put_png(&root, "b.png", "same");
    let mut app = qa.open();
    scan(&mut app, &root);
    let lid = lib_id(&app, &root);
    let g1 = gid_of(&app, lid, &root.join("a.png"));
    let g2 = gid_of(&app, lid, &root.join("b.png"));

    let id = mk_shelf(&app, ShelfKind::Tag, "客户稿", &[g1, g2]);
    assert_eq!(real_rows(&app, id), 2);

    let rep = ShelfStore::remove_items(app.shelf_db(), id, &[g1]).expect("取消 A 的标签");
    assert_eq!(rep, 1, "只该删掉 A 那一行");
    assert_eq!(real_rows(&app, id), 1, "B 必须还在（旧模型按 hash 删会误伤 B）");
    let left = index_i64(
        &app,
        &format!("SELECT COUNT(*) FROM shelf_items WHERE shelf_id = {id} AND asset_gid = {g2}"),
    );
    assert_eq!(left, 1, "留下的必须是 B 的 gid");
    assert_eq!(item_cnt(&app, id), 1, "item_cnt 要跟着减到 1");
}

/// **ac08** §10.2：真库跑 `PRAGMA integrity_check` → `ok`（外加外键自检为空）。
#[test]
fn ac08_integrity_check() {
    let qa = Qa::new("ac08");
    let a = qa.dir("lib/a");
    let b = qa.dir("lib/b");
    for i in 0..8 {
        put_png(&a, &format!("a{i}.png"), &format!("a{i}"));
    }
    for i in 0..5 {
        put_png(&b, &format!("b{i}.png"), &format!("b{i}"));
    }
    let mut app = qa.open();
    scan(&mut app, &a);
    scan(&mut app, &b);
    let ga = gids_of_lib(&app, lib_id(&app, &a));
    let gb = gids_of_lib(&app, lib_id(&app, &b));

    let grp = ShelfGroups::create(app.shelf_db(), "归档", None).expect("建分组");
    let tag = mk_shelf(&app, ShelfKind::Tag, "跨库标签", &[ga.clone(), gb.clone()].concat());
    ShelfStore::set_group(app.shelf_db(), tag, Some(grp)).expect("放进分组");
    mk_shelf(&app, ShelfKind::Group, "A 的分组", &ga);
    mk_shelf(&app, ShelfKind::Snap, "A 的快照", &ga);
    mk_rule(&app, "png 规则", "png");
    // 制造一批"制造过又撤回"的写入，确认没有半截事务
    ShelfStore::remove_items(app.shelf_db(), tag, &ga[0..2]).expect("删两条");
    ShelfStore::add_items(app.shelf_db(), tag, &ga[0..2]).expect("再加回来");

    let ok = index_text(&app, "PRAGMA integrity_check");
    note(&format!("ac08 integrity_check = {ok}"));
    assert_eq!(ok, "ok", "integrity_check 必须是 ok，实际：{ok}");

    let fk = index_i64(&app, "SELECT COUNT(*) FROM pragma_foreign_key_check");
    assert_eq!(fk, 0, "foreign_key_check 必须为空（有 {fk} 条违规）");

    // 各库的 lib.db 也查一遍
    for lid in app.lib_ids() {
        let v = lib_text(&app, lid, "PRAGMA integrity_check");
        assert_eq!(v, "ok", "库 #{lid} 的 integrity_check 不是 ok：{v}");
    }
    // 计数与真实行数一致（AC-D07）
    let drift = index_i64(
        &app,
        "SELECT COUNT(*) FROM shelves s WHERE s.kind <> 'rule' \
           AND s.item_cnt <> (SELECT COUNT(*) FROM shelf_items i WHERE i.shelf_id = s.id)",
    );
    assert_eq!(drift, 0, "item_cnt 与真实行数漂移了 {drift} 个分类");
}

/* ================================================================ B 组 §10.3 */

/// **ac09** §10.3 / 4.6.1 同库重命名：在 3 个标签里的一张图改名 → gid 变了但 3 个标签里都还在，
/// **不是灰卡**。
#[test]
fn ac09_same_lib_rename_keeps_all_tags() {
    let qa = Qa::new("ac09");
    let root = qa.dir("lib/a");
    let old = put_png(&root, "old.png", "rename");
    let mut app = qa.open();
    scan(&mut app, &root);
    hash_all(&mut app);
    let lid = lib_id(&app, &root);
    let old_gid = gid_of(&app, lid, &old);

    let t1 = mk_shelf(&app, ShelfKind::Tag, "标签1", &[old_gid]);
    let t2 = mk_shelf(&app, ShelfKind::Tag, "标签2", &[old_gid]);
    let t3 = mk_shelf(&app, ShelfKind::Tag, "标签3", &[old_gid]);

    // 命令层顺序：抓归属 → 改名 → 重扫 → 搬归属（`main.rs::am_move` 同构）
    let carries = carry::capture(app.shelf_db(), &app, &[old_gid]).expect("抓归属");
    assert_eq!(carries.len(), 1, "这张图在 3 个标签里 → 必须有 1 条 carry");
    assert_eq!(carries[0].shelves.len(), 3);

    let new_path = {
        let ops = FsOps::new(app.lib_conn(lid).expect("库打开着"));
        ops.rename(&old, "new.png").expect("重命名")
    };
    let pairs = vec![(s(&old), s(&new_path))];
    scan(&mut app, &root); // 重扫：旧行 DELETE、新行 INSERT（gid 变了）
    let new_gid = gid_of(&app, lid, &new_path);
    assert_ne!(new_gid, old_gid, "同库改名后 gid 必须变（这是 carry 存在的理由）");

    let rep = carry::rebind_moved(app.shelf_db(), &app, &carries, &pairs).expect("搬归属");
    note(&format!(
        "ac09 rebind: rebound={} already={} skipped={} shelves={}",
        rep.rebound, rep.already, rep.skipped, rep.shelves
    ));
    assert_eq!(rep.rebound, 3, "3 个标签各搬一条");

    for (name, id) in [("标签1", t1), ("标签2", t2), ("标签3", t3)] {
        let page = shelf_resolve::resolve_page(app.shelf_db(), &app, id, None, 10).expect("解析");
        assert_eq!(page.items.len(), 1, "「{name}」里必须还有 1 条");
        assert_eq!(page.items[0].gid, Some(new_gid), "「{name}」里必须是新 gid");
        assert_eq!(
            page.items[0].state,
            ItemState::Live,
            "「{name}」里必须是正常卡（不是灰卡），实际 {:?}",
            page.items[0].state
        );
        assert_eq!(page.items[0].name, "new.png", "显示名要跟着新文件");
        assert_eq!(item_cnt(&app, id), 1);
    }
    // 旧 gid 一行都不许剩（否则会多出一张永久灰卡）
    assert!(
        ShelfStore::members_of_gid(app.shelf_db(), old_gid)
            .expect("反查")
            .is_empty(),
        "旧 gid 的归属必须搬干净"
    );
}

/// **ac10** §10.3 / 4.6.2 跨库移动：库 A 的素材（带标签）移到库 B → 库 A 的标签里看不到、
/// 库 B 的标签里看得到（"跟着走"）。
#[test]
fn ac10_cross_lib_move_follows() {
    let qa = Qa::new("ac10");
    let a = qa.dir("lib/a");
    let b = qa.dir("lib/b");
    let src = put_png(&a, "跨库.png", "cross");
    put_png(&b, "b.png", "b");
    let mut app = qa.open();
    scan(&mut app, &a);
    scan(&mut app, &b);
    hash_all(&mut app);
    let a_id = lib_id(&app, &a);
    let b_id = lib_id(&app, &b);
    let old_gid = gid_of(&app, a_id, &src);
    let tag = mk_shelf(&app, ShelfKind::Tag, "客户稿", &[old_gid]);

    let carries = carry::capture(app.shelf_db(), &app, &[old_gid]).expect("抓归属");
    let pairs: Vec<(String, String)> = {
        let ops = FsOps::new(app.lib_conn(a_id).expect("A 库打开着"));
        let out = ops.mv(&[src.clone()], &b).expect("移动");
        out.iter().map(|(f, t)| (s(f), s(t))).collect()
    };
    assert_eq!(pairs.len(), 1, "应该真的搬了一个文件：{pairs:?}");
    scan(&mut app, &a);
    scan(&mut app, &b);
    let new_gid = gid_of(&app, b_id, &PathBuf::from(&pairs[0].1));

    let rep = carry::rebind_moved(&app.shelf_db(), &app, &carries, &pairs).expect("搬归属");
    note(&format!("ac10 rebind: rebound={} skipped={}", rep.rebound, rep.skipped));

    let page = shelf_resolve::resolve_page(app.shelf_db(), &app, tag, None, 10).expect("解析");
    assert_eq!(page.items.len(), 1, "标签里必须还是一条（不是两条、也不是零条）");
    let gid = page.items[0].gid.expect("要有 gid");
    assert_eq!(gid, new_gid, "归属必须挂在库 B 的新 gid 上（跟着走）");
    assert_eq!(am_core::lib_of(gid), b_id, "新的归属必须属于库 B");
    assert_ne!(am_core::lib_of(gid), a_id, "库 A 那边不许留下归属");
    assert_eq!(page.items[0].state, ItemState::Live);
    assert_eq!(item_cnt(&app, tag), 1, "计数不变（一张图还是在一处）");
    /* AM081-531：重扫发现文件消失不再 DELETE 行，而是保留行并标 `missing = 1`。
       所以库 A 里还留着那张的索引行（missing=1），但活着的素材数必须是 0。 */
    assert_eq!(
        lib_i64(&app, a_id, "SELECT COUNT(*) FROM assets WHERE missing = 0"),
        0,
        "库 A 里不该还有活着的这张"
    );
    assert_eq!(
        lib_i64(&app, a_id, "SELECT COUNT(*) FROM assets WHERE name = '跨库.png' AND missing = 1"),
        1,
        "库 A 保留旧行并标 missing = 1（AM081-531）"
    );
    assert_eq!(count_assets(&app, b_id), 2, "库 B 里应该多出这张");
}

/// **ac11** §10.3 / 4.6.3 复制继承：带 3 个标签的图复制 → 副本带同样 3 个标签；
/// 把 `copy_inherits_classification` 设为 `0` 再复制 → 副本无标签。
#[test]
fn ac11_copy_inherits_classification() {
    let qa = Qa::new("ac11");
    let root = qa.dir("lib/a");
    let dst = qa.dir("lib/a/副本");
    let src = put_png(&root, "src.png", "copy");
    let mut app = qa.open();
    scan(&mut app, &root);
    hash_all(&mut app);
    let lid = lib_id(&app, &root);
    let gid = gid_of(&app, lid, &src);
    let t1 = mk_shelf(&app, ShelfKind::Tag, "T1", &[gid]);
    let t2 = mk_shelf(&app, ShelfKind::Tag, "T2", &[gid]);
    let t3 = mk_shelf(&app, ShelfKind::Tag, "T3", &[gid]);

    // ① 默认策略 = 继承
    assert!(
        fsops::copy_policy_from_meta(app.shelf_db()).inherits_classification,
        "默认必须是「继承」（§4.6.5 的裁决）"
    );
    let carries = carry::capture(app.shelf_db(), &app, &[gid]).expect("抓归属");
    let ext = fsops::copy_into_with_policy(&[src.clone()], &dst, CopyPolicy::default());
    assert_eq!(ext.outcome.copied, 1, "要真的复制出一条：{:?}", ext.outcome.failed);
    assert!(ext.should_inherit(), "策略说继承");
    scan(&mut app, &root);
    let copy_path = PathBuf::from(&ext.outcome.pairs[0].1);
    let copy_gid = gid_of(&app, lid, &copy_path);
    assert_ne!(copy_gid, gid);
    let rep = carry::rebind_copy(app.shelf_db(), &app, &carries, &ext.outcome.pairs).expect("继承");
    note(&format!("ac11 继承: rebound={} already={}", rep.rebound, rep.already));
    assert_eq!(rep.rebound, 3, "副本要继承 3 个标签");

    let got = tags_of(&app, copy_gid);
    assert_eq!(got.len(), 3, "副本必须带 3 个标签，实际 {got:?}");
    for want in ["T1", "T2", "T3"] {
        assert!(got.iter().any(|n| n == want), "副本缺标签 {want}：{got:?}");
    }

    // ② 关掉设置 → 副本是白纸
    index_exec(
        &app,
        &format!(
            "INSERT OR REPLACE INTO meta (k, v) VALUES ('{}', '0')",
            fsops::COPY_INHERITS_KEY
        ),
    );
    let pol = fsops::copy_policy_from_meta(app.shelf_db());
    assert!(!pol.inherits_classification, "设置成 0 之后策略必须是「不继承」");
    let ext2 = fsops::copy_into_with_policy(&[src.clone()], &dst, pol);
    assert_eq!(ext2.outcome.copied, 1);
    assert!(!ext2.should_inherit(), "命令层据此跳过继承");
    scan(&mut app, &root);
    let copy2 = gid_of(&app, lid, &PathBuf::from(&ext2.outcome.pairs[0].1));
    assert_ne!(copy2, copy_gid, "第二份副本是另一条素材");
    assert!(
        tags_of(&app, copy2).is_empty(),
        "关掉继承后副本不许带任何标签：{:?}",
        tags_of(&app, copy2)
    );
    // 源、第一份副本都不受影响
    assert_eq!(tags_of(&app, gid).len(), 3, "源不许被影响");
    assert_eq!(tags_of(&app, copy_gid).len(), 3, "第一份副本不许被影响");
    let _ = (t1, t2, t3);
}

/// **ac12** §10.3 / 4.6.4 删除 + 还原：删一张带标签的图 → 标签里变灰卡（`RowGone`）；
/// 从回收站还原 → 灰卡变回正常（按 hash 认回）。
#[test]
fn ac12_delete_then_restore_by_hash() {
    let qa = Qa::new("ac12");
    let root = qa.dir("lib/a");
    let p = put_png(&root, "del.png", "del");
    put_png(&root, "keep.png", "keep");
    let mut app = qa.open();
    scan(&mut app, &root);
    hash_all(&mut app);
    let lid = lib_id(&app, &root);
    let gid = gid_of(&app, lid, &p);
    let tag = mk_shelf(&app, ShelfKind::Tag, "要删的", &[gid]);

    // 删除 = 进应用回收站（`main.rs::am_delete` 走的就是这条）+ 重扫
    let entries = trash::put(&data_dir(&app), &[p.clone()]).expect("进回收站");
    assert_eq!(entries.len(), 1);
    assert!(!p.exists(), "文件必须真的离开原位置");
    scan(&mut app, &root);

    let page = shelf_resolve::resolve_page(app.shelf_db(), &app, tag, None, 10).expect("解析");
    assert_eq!(page.items.len(), 1, "删掉之后成员行要留着（不许静默消失）");
    /* AM081-531：重扫发现文件消失 → 保留行并置 `missing = 1`，不再 DELETE 行；
       所以成员是 `FileGone`（文件找不到）而不是 `RowGone`（已不在索引中）。 */
    assert_eq!(
        page.items[0].state,
        ItemState::FileGone,
        "删掉之后必须是 FileGone 灰卡（文件找不到），实际 {:?}",
        page.items[0].state
    );
    assert_eq!(page.items[0].name, "del.png", "灰卡要显示最后已知的文件名");
    assert_eq!(item_cnt(&app, tag), 1, "item_cnt 不减（行还在）");

    // 还原 → 重扫：同名文件回来，重扫复用旧行并复位 `missing = 0`（AM081-531）
    let back = trash::restore_to(&data_dir(&app), &[entries[0].id.clone()], None)
        .expect("从回收站还原");
    assert_eq!(back.len(), 1, "要真还原一个文件");
    assert!(p.exists(), "文件必须回到原位置");
    scan(&mut app, &root);
    let new_gid = gid_of(&app, lid, &p);
    assert_eq!(
        new_gid, gid,
        "同名文件回来复用同一行（missing 复位），gid 不再变，也就不需要按 hash 认回"
    );

    let page = shelf_resolve::resolve_page(app.shelf_db(), &app, tag, None, 10).expect("解析");
    assert_eq!(page.items.len(), 1, "还原之后仍是一条（不许变成两条）");
    assert_eq!(page.items[0].gid, Some(gid), "还指向同一行");
    assert_eq!(
        page.items[0].state,
        ItemState::Live,
        "还原 + 重扫之后必须直接变回正常卡，实际 {:?}",
        page.items[0].state
    );

    /* 修复保持幂等：已经活着的成员不该被 rebind（repair 只处理失效归属）。 */
    let rep = shelf_recount::repair(app.shelf_db(), &app.libs, tag, 2000).expect("修复");
    note(&format!(
        "ac12 repair（还原后）：hashed={} rebound={} by_triple={} ambiguous={}",
        rep.hashed, rep.rebound, rep.rebound_by_triple, rep.skipped_ambiguous
    ));
    assert_eq!(rep.rebound, 0, "活着的成员不该被 rebind");
}

/// **ac13** §10.3 / 4.6.5 外部改名（没有 carry）：软件外改名 → `shelf_recount::repair` →
/// 归属自动恢复。
///
/// 这里刻意**不额外帮它算 hash** —— 施工图 §4.6.6 承诺的就是"等 `shelf_repair` 跑完
/// （≤ 60 s）→ 归属自动恢复"。第一趟 repair 之后先记录实际结果，再补 hash 跑第二趟，
/// 用两趟的差把"缺口卡在哪一步"钉出来。
#[test]
fn ac13_external_rename_repaired_by_hash() {
    let qa = Qa::new("ac13");
    let root = qa.dir("lib/a");
    let p = put_png(&root, "before.png", "ext");
    let mut app = qa.open();
    scan(&mut app, &root);
    hash_all(&mut app); // 改名**之前**算过 hash（现实里很常见）
    let lid = lib_id(&app, &root);
    let gid = gid_of(&app, lid, &p);
    let tag = mk_shelf(&app, ShelfKind::Tag, "外部改名", &[gid]);

    // 软件外改名（不经过 FsOps，所以没有任何 ops 记录 / carry）
    let renamed = root.join("after.png");
    std::fs::rename(&p, &renamed).expect("外部改名");
    scan(&mut app, &root);
    let page = shelf_resolve::resolve_page(app.shelf_db(), &app, tag, None, 10).expect("解析");
    assert_eq!(page.items.len(), 1);
    /* AM081-531：旧名那一行保留并标 `missing = 1` → 成员先变 `FileGone`（文件找不到），
       不再是旧口径的 `RowGone`（行被 DELETE）。repair 仍会把归属认回到改名后的新行。 */
    assert_eq!(page.items[0].state, ItemState::FileGone, "改名后先变灰卡（FileGone）");

    // ① 设计承诺的路径：repair 跑完就该认回来
    let rep = shelf_recount::repair(app.shelf_db(), &app.libs, tag, 2000).expect("修复");
    note(&format!(
        "ac13 repair#1: hashed={} rebound={} by_triple={} no_hash={} ambiguous={} batches={}",
        rep.hashed, rep.rebound, rep.rebound_by_triple, rep.skipped_no_hash, rep.skipped_ambiguous, rep.batches
    ));
    let st_after_design = shelf_resolve::resolve_page(app.shelf_db(), &app, tag, None, 10)
        .expect("解析")
        .items[0]
        .state;
    note(&format!("ac13 只跑 repair 之后的状态 = {st_after_design:?}"));

    // ② 补一遍 hash（`dupes_exact`）再跑 repair：机制本身是否成立？
    hash_all(&mut app);
    let rep2 = shelf_recount::repair(app.shelf_db(), &app.libs, tag, 2000).expect("修复#2");
    note(&format!(
        "ac13 repair#2（补过 hash）: hashed={} rebound={} by_triple={} no_hash={} ambiguous={}",
        rep2.hashed, rep2.rebound, rep2.rebound_by_triple, rep2.skipped_no_hash, rep2.skipped_ambiguous
    ));
    if rep2.rebound > 0 {
        let page = shelf_resolve::resolve_page(app.shelf_db(), &app, tag, None, 10).expect("解析");
        assert_eq!(
            page.items[0].state,
            ItemState::Live,
            "hash 齐全时 repair 必须能认回并变回正常卡"
        );
        assert_eq!(page.items[0].gid, Some(gid_of(&app, lid, &renamed)));
        assert_eq!(page.items[0].name, "after.png");
    }

    /* ③ 结论按 §4.6.6 的承诺断言：**只跑 repair**（不额外算 hash）就必须认回。
       实际不成立 → 这条 FAIL，原因见 note：重扫插入的新行 `hash_x` 是 NULL，
       而 `repair` 的「补 hash」只补 `shelf_items.hash`，不补 `assets.hash_x`。 */
    assert_eq!(
        rep.rebound, 1,
        "§4.6.6：外部改名后只跑 shelf_repair 就必须按 hash 认回 1 条（实际 {}；\
         补过 hash 的第二趟 rebound={} → 缺口在「谁给重扫插入的新行算 hash」）",
        rep.rebound, rep2.rebound
    );
}

/// **ac13b** §10.3 / R10 反例：**无 hash** 且 `(name,size,mtime)` 有多个候选 →
/// 放弃并计入 `skipped_ambiguous`（不许瞎猜挂到别人身上）。
#[test]
fn ac13b_ambiguous_without_hash_is_skipped() {
    let qa = Qa::new("ac13b");
    let root = qa.dir("lib/a");
    let d1 = qa.dir("lib/a/d1");
    let d2 = qa.dir("lib/a/d2");
    let d3 = qa.dir("lib/a/d3");
    // 三个同名同大小的文件；mtime 钉在同一秒 → 三元组完全一样
    let mtime = 1_700_000_000u64;
    let p1 = put_png(&d1, "x.png", "same");
    let p2 = put_png(&d2, "x.png", "same");
    let p3 = put_png(&d3, "x.png", "same");
    for p in [&p1, &p2, &p3] {
        set_mtime(p, mtime);
    }
    let mut app = qa.open();
    // **刻意不算 hash**（R10 的成立前提：hash_x 为 NULL 很常见）
    scan(&mut app, &root);
    let lid = lib_id(&app, &root);
    assert_eq!(
        lib_i64(&app, lid, "SELECT COUNT(*) FROM assets WHERE hash_x IS NOT NULL"),
        0,
        "这个场景必须没有任何 hash，否则测的就不是三元组兜底"
    );

    let gid = gid_of(&app, lid, &p1);
    let tag = mk_shelf(&app, ShelfKind::Tag, "歧义", &[gid]);
    // add_filtered 会把 last_name/size/mtime 一起带回来（裁决 D4）
    assert_eq!(
        index_text(&app, &format!("SELECT last_name FROM shelf_items WHERE shelf_id = {tag}")),
        "x.png"
    );
    assert_eq!(
        index_i64(&app, &format!("SELECT last_mtime FROM shelf_items WHERE shelf_id = {tag}")),
        mtime as i64
    );

    // 外部改名 d1 里的那张 → 旧 gid 失效，剩下 d2/d3 两个候选
    std::fs::rename(&p1, d1.join("y.png")).expect("改名");
    scan(&mut app, &root);

    let rep = shelf_recount::repair(app.shelf_db(), &app.libs, tag, 2000).expect("修复");
    note(&format!(
        "ac13b repair: rebound={} by_triple={} no_hash={} ambiguous={}",
        rep.rebound, rep.rebound_by_triple, rep.skipped_no_hash, rep.skipped_ambiguous
    ));
    assert_eq!(rep.rebound, 0, "候选不唯一时**必须放弃**，不许挂到 d2/d3 上");
    assert_eq!(rep.rebound_by_triple, 0);
    assert_eq!(rep.skipped_ambiguous, 1, "要如实计入 skipped_ambiguous");

    // 归属还留在旧 gid 上（灰卡），而不是被挪到别人身上
    let page = shelf_resolve::resolve_page(app.shelf_db(), &app, tag, None, 10).expect("解析");
    assert_eq!(page.items.len(), 1, "灰卡不许消失");
    /* AM081-531：旧行保留且 missing=1 → 保持 `FileGone` 灰卡（不是 RowGone） */
    assert_eq!(page.items[0].state, ItemState::FileGone, "必须保持灰卡");
    assert_eq!(page.items[0].gid, Some(gid), "不许偷偷换成别人的 gid");
}

/// **ac14** §10.3 / 4.5 截图入库纯增量：入库前后两组聚合数**完全相同**。
#[test]
fn ac14_snip_is_pure_increment() {
    let qa = Qa::new("ac14");
    let root = qa.dir("lib/a");
    let shots = qa.dir("lib/a/2026-01-01");
    put_png(&root, "a.png", "a");
    put_png(&root, "b.png", "b");
    let mut app = qa.open();
    scan(&mut app, &root);
    let lid = lib_id(&app, &root);
    let gids = gids_of_lib(&app, lid);
    let tag = mk_shelf(&app, ShelfKind::Tag, "已存在", &gids[0..1]);
    mk_shelf(&app, ShelfKind::Group, "分组", &gids[1..2]);
    let _ = tag;

    let before = shelf_snapshot(&app);
    note(&format!("ac14 入库前 shelf_items = {}, shelves = {}", before.0, before.1));

    // 截图：写一张新 PNG 到截图目录 → 扫（`am_snip_finish` 落盘 + scan_dir_quick 同构）
    put_png(&shots, "snip-143012.png", "snip");
    let added = scan(&mut app, &root);
    assert_eq!(added, 3, "截图必须真的进索引");

    let after = shelf_snapshot(&app);
    note(&format!("ac14 入库后 shelf_items = {}, shelves = {}", after.0, after.1));
    assert_eq!(after.0, before.0, "shelf_items 的三个聚合数必须完全相同");
    assert_eq!(after.1, before.1, "shelves 的两个聚合数必须完全相同");

    // 代码级证明（§4.5 P2）：扫描模块里不许出现 shelf 字样
    let src = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("src/scan.rs"),
    )
    .expect("读 core/src/scan.rs");
    let hits = src
        .lines()
        .enumerate()
        .filter(|(_, l)| l.to_lowercase().contains("shelf"))
        .count();
    assert_eq!(hits, 0, "core/src/scan.rs 里不许出现 shelf（实际 {hits} 行）");
}

/// **ac15** §10.3 / 4.7.1 移库保留分类（默认全部保留）：`item_cnt` 不变、`live` 下降；
/// `.AssetManager/lib.json` 仍在；索引文件已走（回收站）。
#[test]
fn ac15_lib_remove_keeps_classification() {
    let qa = Qa::new("ac15");
    let root = qa.dir("lib/a");
    put_png(&root, "a.png", "a");
    put_png(&root, "b.png", "b");
    let mut app = qa.open();
    scan(&mut app, &root);
    hash_all(&mut app);
    let lid = lib_id(&app, &root);
    let gids = gids_of_lib(&app, lid);
    let tag = mk_shelf(&app, ShelfKind::Tag, "客户稿", &gids);
    // 让 live_cnt 是"新鲜的真值"，后面才好断言它下降
    let st = shelf_recount::recount_all(app.shelf_db(), &app.libs, tag).expect("对账");
    assert!(st.done);
    assert_eq!(live_cnt(&app, tag), Some(2), "移库前活着 2 张");
    assert_eq!(item_cnt(&app, tag), 2);

    let marker = root.join(".AssetManager").join("lib.json");
    assert!(marker.is_file(), "加库时必须写 lib.json");
    let index_file = app
        .shelf_db()
        .query_row(&format!("SELECT file FROM libs WHERE id = {lid}"), [], |r| {
            r.get::<_, String>(0)
        })
        .expect("读 libs.file");
    let index_path = PathBuf::from(&index_file);
    assert!(index_path.is_file(), "索引文件应该在 {}", index_file);

    // 命令层顺序：先把库从内存摘掉（Windows 句柄），再移库
    app.unload_lib(lid);
    let pv = lib_remove::lib_remove_dry_run(app.shelf_db(), &app, lid).expect("dry-run");
    let rep = lib_remove::lib_remove(app.shelf_db(), &app, lid, &LibRemovePlan::default())
        .expect("移库");
    note(&format!(
        "ac15 移库: members_detached={} index_deleted={} marker_kept={} backup={}",
        rep.members_detached, rep.index_deleted, rep.marker_kept, rep.backup_path
    ));
    assert_eq!(rep.members_detached, 0, "默认不摘分类");
    assert!(rep.index_deleted, "索引文件要进回收站");
    assert!(rep.marker_kept, ".AssetManager/lib.json 必须仍在");

    // 分类数据一行不少
    assert_eq!(real_rows(&app, tag), 2, "成员行必须一条不少地留着");
    assert_eq!(item_cnt(&app, tag), 2, "item_cnt 不变（行还在）");
    assert!(marker.is_file(), "lib.json 必须仍在磁盘上");
    assert!(!index_path.is_file(), "索引文件不许留在原地（应已进回收站）");

    // 占位：两张都应该是 LibGone
    let page = shelf_resolve::resolve_page(app.shelf_db(), &app, tag, None, 10).expect("解析");
    assert_eq!(page.items.len(), 2);
    assert!(page.items.iter().all(|i| i.state == ItemState::LibGone));
    let stats = shelf_resolve::stats(app.shelf_db(), &app, tag).expect("统计");
    assert_eq!(stats.lib_gone, 2, "统计口径也要是 LibGone");

    // live 必须"下降"：要么置脏（NULL），要么重算成 0；绝不能还停在 2
    let live_before = live_cnt(&app, tag);
    assert!(
        live_before != Some(2),
        "移库后 live_cnt 必须下降或置脏，实际仍是 {live_before:?}（§4.7.1 第 8 步：live_cnt 置脏）"
    );
    let _ = pv;
}

/// **ac16** §10.3 / 4.7.2 移库后复活：重新添加同一根目录 → 同一 lib_id → 灰卡自动变回正常。
#[test]
fn ac16_readd_lib_revives_placeholders() {
    let qa = Qa::new("ac16");
    let root = qa.dir("lib/a");
    put_png(&root, "a.png", "a");
    put_png(&root, "b.png", "b");
    let mut app = qa.open();
    scan(&mut app, &root);
    hash_all(&mut app);
    let lid = lib_id(&app, &root);
    let gids = gids_of_lib(&app, lid);
    let tag = mk_shelf(&app, ShelfKind::Tag, "复活", &gids);

    app.unload_lib(lid);
    lib_remove::lib_remove(app.shelf_db(), &app, lid, &LibRemovePlan::default()).expect("移库");
    let page = shelf_resolve::resolve_page(app.shelf_db(), &app, tag, None, 10).expect("解析");
    assert!(page.items.iter().all(|i| i.state == ItemState::LibGone), "先确认都是灰卡");

    // 重新添加同一个根目录（`am_lib_add` 同构：ensure_lib + 扫描）
    let again = scan(&mut app, &root);
    assert_eq!(again, 2, "重加后素材必须回到索引");
    let lid2 = lib_id(&app, &root);
    note(&format!("ac16 lib_id 移库前 = {lid}，重加后 = {lid2}"));
    assert_eq!(lid2, lid, "重加同一根目录必须拿回同一 lib_id（墓碑/lib.json 认领）");
    assert!(
        index_i64(&app, "SELECT COUNT(*) FROM libs") == 1,
        "libs 表里只能有一行"
    );

    let page = shelf_resolve::resolve_page(app.shelf_db(), &app, tag, None, 10).expect("解析");
    let states: Vec<ItemState> = page.items.iter().map(|i| i.state).collect();
    note(&format!("ac16 重加后各条状态 = {states:?}"));
    assert_eq!(page.items.len(), 2);
    assert!(
        states.iter().all(|st| *st == ItemState::Live),
        "重加同一根目录后灰卡必须**自动**变回正常（无需 recount / repair），实际 {states:?}"
    );
}

/// **ac17** §10.3 / 4.7.3 移库 + 摘成员：勾"摘分组/快照、保留标签" →
/// 分组里的没了，标签里仍是灰卡。
#[test]
fn ac17_detach_keep_tags() {
    let qa = Qa::new("ac17");
    let root = qa.dir("lib/a");
    put_png(&root, "a.png", "a");
    put_png(&root, "b.png", "b");
    let mut app = qa.open();
    scan(&mut app, &root);
    let lid = lib_id(&app, &root);
    let gids = gids_of_lib(&app, lid);
    let grp = mk_shelf(&app, ShelfKind::Group, "分组", &gids);
    let snap = mk_shelf(&app, ShelfKind::Snap, "快照", &gids);
    let tag = mk_shelf(&app, ShelfKind::Tag, "标签", &gids);

    app.unload_lib(lid);
    let plan = LibRemovePlan {
        detach: DetachPlan::keep_tags(),
        ..Default::default()
    };
    let rep = lib_remove::lib_remove(app.shelf_db(), &app, lid, &plan).expect("移库 + 摘成员");
    note(&format!("ac17 members_detached = {}", rep.members_detached));
    assert_eq!(rep.members_detached, 4, "分组 2 条 + 快照 2 条被摘");

    assert_eq!(real_rows(&app, grp), 0, "分组里的必须没了");
    assert_eq!(real_rows(&app, snap), 0, "快照里的必须没了");
    assert_eq!(real_rows(&app, tag), 2, "标签里的必须留着");
    let page = shelf_resolve::resolve_page(app.shelf_db(), &app, tag, None, 10).expect("解析");
    assert!(
        page.items.iter().all(|i| i.state == ItemState::LibGone),
        "标签里剩下的两条必须是灰卡"
    );
    // 摘干净了计数也要跟着对
    assert_eq!(item_cnt(&app, grp), 0);
    assert_eq!(item_cnt(&app, tag), 2);
}

/// **ac18** §10.3 / 4.8 空壳清理：新建空分组在宽限期内不消失；`kind='rule'` 命中 0 张永不消失。
#[test]
fn ac18_empty_shelf_grace_and_rule_never_pruned() {
    let qa = Qa::new("ac18");
    let app = qa.open();
    let empty =
        ShelfStore::create(app.shelf_db(), ShelfKind::Group, "刚建的空分组", &ShelfOpts::default())
            .expect("建空分组");
    let rule = mk_rule(&app, "psd 规则", "psd");

    // ① 宽限期内（300s）不许删（`created_at < cutoff` 是严格小于，刚建的一定在里面）
    let pv = shelf_detach::prune_empty(app.shelf_db(), 300, true).expect("dry-run");
    assert_eq!(pv.shelves, 0, "宽限期内的空分组不许被清（§4.8）");

    // ② 把创建时间挪到 10 分钟前 → 宽限期过了，空分组该被清；规则永不在清理范围内
    index_exec(&app, &format!("UPDATE shelves SET created_at = created_at - 600 WHERE id IN ({empty}, {rule})"));
    let pv1 = shelf_detach::prune_empty(app.shelf_db(), 300, true).expect("dry-run（过期）");
    assert_eq!(pv1.shelves, 1, "只剩那 1 个空分组命中（规则不算）");
    let gone = shelf_detach::prune_empty(app.shelf_db(), 300, false).expect("清空壳");
    assert_eq!(gone.deleted, 1);
    assert!(
        ShelfStore::get(app.shelf_db(), empty).expect("取行").is_none(),
        "过期空分组应该被删掉"
    );
    assert!(
        ShelfStore::get(app.shelf_db(), rule).expect("取行").is_some(),
        "规则标签命中 0 张是正常状态，永不删除（§4.8）"
    );

    // ③ 连 grace=0 都清不掉规则
    let pv2 = shelf_detach::prune_empty(app.shelf_db(), 0, false).expect("再清一次");
    assert_eq!(pv2.deleted, 0, "规则标签永不在清理范围内");
    assert!(ShelfStore::get(app.shelf_db(), rule).expect("取行").is_some());
    note("ac18 宽限期 300s 生效、规则永不删（两条边界都成立）");
}

/// 造一份"什么都有"的分类数据（清空 / 备份 / 恢复用）。
fn build_rich_world(qa: &Qa) -> (App, Vec<i64>) {
    let a = qa.dir("lib/a");
    let b = qa.dir("lib/b");
    put_png(&a, "a1.png", "a1");
    put_png(&a, "a2.png", "a2");
    put_png(&b, "b1.png", "b1");
    let mut app = qa.open();
    scan(&mut app, &a);
    scan(&mut app, &b);
    let ga = gids_of_lib(&app, lib_id(&app, &a));
    let gb = gids_of_lib(&app, lib_id(&app, &b));

    let grp = ShelfGroups::create(app.shelf_db(), "客户", Some("teal")).expect("建标签分组");
    let t1 = mk_shelf(&app, ShelfKind::Tag, "客户稿", &ga);
    ShelfStore::set_group(app.shelf_db(), t1, Some(grp)).expect("放分组");
    let t2 = mk_shelf(&app, ShelfKind::Tag, "参考", &[ga[0], gb[0]]);
    let g = mk_shelf(&app, ShelfKind::Group, "整组", &ga);
    let sn = mk_shelf(&app, ShelfKind::Snap, "快照", &gb);
    let r = mk_rule(&app, "png 规则", "png");
    am_core::shelf_rule::RuleQuery::refresh_counts(app.shelf_db(), &app.libs, am_core::db::now_ts())
        .expect("算规则命中数");
    (app, vec![t1, t2, g, sn, r])
}

/// **ac19** §10.3 / 4.9 清空：dry-run 每类条数 == 真删实测条数；备份文件存在；
/// `restore_backup` 后完整恢复；恢复后再 reset 一次仍幂等。
#[test]
fn ac19_reset_dry_run_matches_and_restore() {
    let qa = Qa::new("ac19");
    let (mut app, shelves) = build_rich_world(&qa);
    let scope = ResetScope::default();

    let before = (
        index_i64(&app, "SELECT COUNT(*) FROM shelves"),
        index_i64(&app, "SELECT COUNT(*) FROM shelf_items"),
        index_i64(&app, "SELECT COUNT(*) FROM shelf_groups"),
        index_i64(&app, "SELECT COUNT(*) FROM libs"),
    );
    note(&format!(
        "ac19 清空前 shelves={} items={} groups={} libs={}",
        before.0, before.1, before.2, before.3
    ));
    assert!(before.0 >= 5 && before.1 > 0);

    /* ① 命令层**不 unload 库**时调 `reset`（QA 原始用例就是这么写的）。
       0.8 W8 之前：这一步在 Windows 上必然返回 Err（`lib.db` 被 `app.libs` 的连接占着，
       搬不进回收站），而**行已经删完了** —— 用户看到报错、分类却没了，是最糟的中间态。

       W8 改掉了这个契约：**行删掉是事实，文件搬不动只是残留**，所以
       `reset` 不再因此返回 Err，而是把搬不动的路径记进 `plan.lib_files.failed`。
       这条断言因此从"必须失败"改成"必须成功 + 失败文件如实入账"：
       既守住了 QA 发现的那个事实（文件确实搬不动），也守住了新的不变量（不许报错丢事实）。 */
    let as_app = shelf_reset::reset(app.shelf_db(), &app, &scope, false);
    assert!(
        as_app.is_ok(),
        "reset 不许因为文件搬不动就返回 Err（行已经删了，报错只会留下          「登记没了、文件还在、界面说失败」这种最难收拾的状态）：{:?}",
        as_app.err()
    );
    let as_app = as_app.unwrap();
    note(&format!(
        "ac19 ① 不 unload 直接 reset：shelves={} items={} libs={} 失败文件 {} 个",
        as_app.shelves,
        as_app.shelf_items,
        as_app.libs,
        as_app.lib_files.failed.len()
    ));
    assert_eq!(as_app.shelves, before.0, "行必须已经删掉（删了就是删了）");
    if cfg!(windows) {
        assert!(
            !as_app.lib_files.failed.is_empty(),
            "Windows 上被占用的 lib.db 必须记进 failed（这就是 QA 撞到的 os error 32）"
        );
    }
    // 失败时行已经删了（事务先提交、文件后搬）→ 用刚写下的那份备份还原回来。
    // 顺带证明"撤销"这条路是通的。
    let first = shelf_reset::list_backups(&data_dir(&app))
        .into_iter()
        .find(|b| b.kind == "shelf-reset")
        .expect("失败那一趟也必须留下备份（备份在事务之前写）");
    let rollback = shelf_reset::restore_backup(app.shelf_db(), Path::new(&first.path))
        .expect("用备份撤销");
    note(&format!(
        "ac19 ① 撤销: shelves={} items={} groups={} libs={}",
        rollback.shelves, rollback.shelf_items, rollback.shelf_groups, rollback.libs
    ));
    assert_eq!(
        (
            index_i64(&app, "SELECT COUNT(*) FROM shelves"),
            index_i64(&app, "SELECT COUNT(*) FROM shelf_items"),
            index_i64(&app, "SELECT COUNT(*) FROM shelf_groups"),
            index_i64(&app, "SELECT COUNT(*) FROM libs"),
        ),
        before,
        "「撤销上一次重置」必须把四类行数完整恢复"
    );

    /* ② 正确的顺序（施工图 §4.9 第 4 步「关连接 → 逐文件删」）：
       调用方先把库从内存里摘掉，reset 才搬得动 `lib.db`。 */
    for id in app.lib_ids() {
        app.unload_lib(id);
    }

    let dry = shelf_reset::reset(app.shelf_db(), &app, &scope, true).expect("dry-run");
    note(&format!("ac19 dry-run 摘要 = {}", dry.summary()));
    assert!(dry.dry_run);
    assert_eq!(dry.shelves, before.0, "dry-run 的 shelves 条数要准");
    assert_eq!(dry.shelf_items, before.1, "dry-run 的 shelf_items 条数要准");
    assert_eq!(dry.shelf_groups, before.2);
    assert_eq!(dry.libs, before.3);
    assert!(!Path::new(&dry.backup_path).exists(), "dry-run 不许写备份");

    // 真删之前把 dry-run 的数字记下来（每一类都要与"真删实测"逐类相等）
    let real = shelf_reset::reset(app.shelf_db(), &app, &scope, false).expect("清空");
    note(&format!(
        "ac19 实际删除 shelves={} items={} groups={} libs={} markers={}",
        real.shelves, real.shelf_items, real.shelf_groups, real.libs, real.markers
    ));
    assert_eq!(real.shelves, dry.shelves, "shelves 条数：dry-run vs 实际");
    assert_eq!(real.shelf_items, dry.shelf_items, "shelf_items 条数：dry-run vs 实际");
    assert_eq!(real.shelf_groups, dry.shelf_groups, "shelf_groups 条数：dry-run vs 实际");
    assert_eq!(real.board_items, dry.board_items, "board_items 条数：dry-run vs 实际");
    assert_eq!(real.libs, dry.libs, "libs 条数：dry-run vs 实际");
    assert_eq!(real.markers, dry.markers, "markers 条数：dry-run vs 实际");

    // 备份必须落盘
    let backup = PathBuf::from(&real.backup_path);
    assert!(backup.is_file(), "备份必须写在 {}", real.backup_path);
    assert!(backup
        .to_string_lossy()
        .replace('\\', "/")
        .contains("/backup/shelf-reset-"), "备份必须落在 <data>/backup/shelf-reset-*.json");
    let list = shelf_reset::list_backups(&data_dir(&app));
    assert!(list.iter().any(|b| b.path == real.backup_path), "list_backups 要能列出它");

    // 清空之后真的空了
    assert_eq!(index_i64(&app, "SELECT COUNT(*) FROM shelves"), 0);
    assert_eq!(index_i64(&app, "SELECT COUNT(*) FROM shelf_items"), 0);
    assert_eq!(index_i64(&app, "SELECT COUNT(*) FROM shelf_groups"), 0);

    // 恢复
    let rep = shelf_reset::restore_backup(app.shelf_db(), &backup).expect("恢复备份");
    note(&format!(
        "ac19 restore: groups={} shelves={} items={} libs={} skipped={} renumbered={}",
        rep.shelf_groups, rep.shelves, rep.shelf_items, rep.libs, rep.skipped, rep.renumbered
    ));
    let after = (
        index_i64(&app, "SELECT COUNT(*) FROM shelves"),
        index_i64(&app, "SELECT COUNT(*) FROM shelf_items"),
        index_i64(&app, "SELECT COUNT(*) FROM shelf_groups"),
        index_i64(&app, "SELECT COUNT(*) FROM libs"),
    );
    assert_eq!(after, before, "恢复后四类行数必须与清空前完全一致");
    for id in &shelves {
        assert!(
            ShelfStore::get(app.shelf_db(), *id).expect("取行").is_some(),
            "分类 #{id} 必须恢复回来"
        );
    }
    // 恢复幂等：再恢复一次不许翻倍
    let rep2 = shelf_reset::restore_backup(app.shelf_db(), &backup).expect("再恢复一次");
    assert_eq!(rep2.shelves, 0, "已存在的行必须 DO NOTHING（幂等）");
    assert_eq!(rep2.shelf_items, 0, "成员行也要幂等");
    assert_eq!(
        index_i64(&app, "SELECT COUNT(*) FROM shelf_items"),
        before.1,
        "两次恢复之后行数不许变"
    );

    // 恢复后再 reset 一次：条数仍与第一次 dry-run 相同（幂等）
    let dry2 = shelf_reset::reset(app.shelf_db(), &app, &scope, true).expect("第二次 dry-run");
    assert_eq!(dry2.shelves, dry.shelves, "恢复后再清空，shelves 条数必须相同");
    assert_eq!(dry2.shelf_items, dry.shelf_items, "恢复后再清空，shelf_items 条数必须相同");
    let real2 = shelf_reset::reset(app.shelf_db(), &app, &scope, false).expect("第二次清空");
    assert_eq!(real2.shelves, real.shelves);
    assert_eq!(real2.shelf_items, real.shelf_items);
}

/// **ac20** §10.3 / A4 清空后的板 key 分流：`shelf:` / `snap:` / `coll:` 前缀的行被删，
/// **`tag:<名字>` 前缀保留**；建同名标签后打开那块板摆位还在。
#[test]
fn ac20_reset_board_key_split() {
    let qa = Qa::new("ac20");
    let (app, _) = build_rich_world(&qa);
    // 四种 key 各来一条摆位（真 SQL：`board_items` 在 index.db）
    index_exec(
        &app,
        "INSERT INTO board_items (board, gid, x, y, w, h, grp, updated_at) VALUES \
           ('shelf:7', 101, 1.5, 2.5, 100, 120, 0, 0), \
           ('snap:3',  102, 3.5, 4.5, 100, 120, 0, 0), \
           ('coll:2',  103, 5.5, 6.5, 100, 120, 0, 0), \
           ('tag:客户稿', 104, 7.5, 8.5, 100, 120, 0, 0)",
    );
    index_exec(
        &app,
        "INSERT INTO board_notes (board, nid, x, y, w, h, text, updated_at) VALUES \
           ('shelf:7', 1, 0, 0, 10, 10, 'x', 0), \
           ('tag:客户稿', 2, 0, 0, 10, 10, 'y', 0)",
    );
    assert_eq!(index_i64(&app, "SELECT COUNT(*) FROM board_items"), 4);

    /* 先把库从内存里摘掉：`reset` 要搬 `lib.db`，Windows 上被自己打开着就搬不动
       （§4.9 第 4 步「关连接 → 逐文件删」；命令层没做，见 ac19 的 FAIL 记录）。 */
    let mut app = app;
    for id in app.lib_ids() {
        app.unload_lib(id);
    }
    let dry = shelf_reset::reset(app.shelf_db(), &app, &ResetScope::default(), true).expect("dry-run");
    assert_eq!(dry.board_items, 3, "dry-run 必须只数 id 型 key（tag: 那条不算）");
    assert_eq!(dry.board_notes, 1);
    assert_eq!(
        ResetScope::default().board_layout,
        BoardScope::IdKeys,
        "默认范围必须是 IdKeys（只删 id 型 key，保留 tag:<名字>）"
    );

    shelf_reset::reset(app.shelf_db(), &app, &ResetScope::default(), false).expect("清空");

    let left: String = index_text(
        &app,
        "SELECT GROUP_CONCAT(board, '|') FROM (SELECT board FROM board_items ORDER BY board)",
    );
    note(&format!("ac20 清空后剩下的板 = {left}"));
    assert_eq!(left, "tag:客户稿", "只许保留 tag: 前缀的板（id 型全删）");
    assert_eq!(
        index_i64(&app, "SELECT COUNT(*) FROM board_notes"),
        1,
        "便签也按同一口径分流"
    );
    // 摆位还在（建同名标签后能直接回来）
    assert_eq!(
        index_text(&app, "SELECT x || ',' || y FROM board_items WHERE board = 'tag:客户稿'"),
        "7.5,8.5"
    );
    // 重建同名标签 → 板上的 gid 仍指向同一张素材
    let gid = index_i64(&app, "SELECT gid FROM board_items WHERE board = 'tag:客户稿'");
    ShelfStore::create(app.shelf_db(), ShelfKind::Tag, "客户稿", &ShelfOpts::default())
        .expect("建同名标签");
    assert_eq!(
        index_i64(
            &app,
            &format!(
                "SELECT COUNT(*) FROM board_items WHERE board = 'tag:客户稿' AND gid = {gid}"
            )
        ),
        1,
        "重建同名标签后，板上的 gid 必须仍然指向那张素材"
    );
}

/// **ac21** §10.3 / A5 清理无主占位：预览里有"共 N 条 / 其中 M 条缺 hash，无法自动认回"，
/// 且 `RowGone` 默认不勾。
#[test]
fn ac21_prune_placeholders_preview() {
    let qa = Qa::new("ac21");
    let root = qa.dir("lib/a");
    put_png(&root, "live.png", "live");
    let gone = put_png(&root, "filegone.png", "fg");
    let rowgone = put_png(&root, "rowgone.png", "rg");
    let mut app = qa.open();
    scan(&mut app, &root);
    hash_all(&mut app);
    let lid = lib_id(&app, &root);
    let g_live = gid_of(&app, lid, &root.join("live.png"));
    let g_file = gid_of(&app, lid, &gone);
    let g_row = gid_of(&app, lid, &rowgone);
    let tag = mk_shelf(&app, ShelfKind::Tag, "混合", &[g_live, g_file, g_row]);

    // 让 RowGone 那条变成"打标签时还没算过 hash"的行（§3.2.3：hash_x 为 NULL → 写 NULL）。
    // 这是最现实的形态，也是「清理无主占位」要标出"缺 hash 无法自动认回"的那一类。
    index_exec(
        &app,
        &format!(
            "UPDATE shelf_items SET hash = NULL WHERE shelf_id = {tag} AND asset_gid = {g_row}"
        ),
    );

    // ① FileGone：行在但 missing = 1
    lib_exec(&app, lid, &format!("UPDATE assets SET missing = 1 WHERE id = {}", ids::ungid(g_file).1));
    // ② RowGone：行被删（模拟"改名了还没认回来"）
    lib_exec(&app, lid, &format!("DELETE FROM assets WHERE id = {}", ids::ungid(g_row).1));
    // ③ 只有两张能被清（第三张是 live，不算占位）
    let st = shelf_recount::recount_all(app.shelf_db(), &app.libs, tag).expect("对账（写 cnt_at）");
    assert!(st.done);

    /* 时间闸门 ②（附录 A5 条件②）：实现只认 `lib_tombstones.removed_at`。
       这个库从没被移除过 → 连 FileGone 都过不去。先把这一事实记录下来。 */
    let pv0 =
        shelf_detach::prune_placeholders(app.shelf_db(), &app, &PruneOpts::default()).expect("预览#0");
    note(&format!(
        "ac21 无墓碑时: total={} by_state={:?} stale={}（附录 A5 说「文件缺失 > 30 天」也算过闸，实现没有这一支）",
        pv0.total, pv0.by_state, pv0.stale
    ));
    assert_eq!(
        pv0.by_state.get("fileGone").copied(),
        Some(1),
        "状态判定本身必须对（能认出 1 条 FileGone）"
    );
    assert_eq!(pv0.total, 0, "实现只认墓碑时间闸门：没有墓碑就一条都清不掉");

    // 造一条"40 天前移除过"的墓碑 → 时间闸门打开（这正是 A5 条件②的口径）
    index_exec(
        &app,
        &format!(
            "INSERT INTO lib_tombstones (id, root, name, removed_at)              VALUES ({lid}, '{}', '旧库', {})",
            s(&root).replace('\'', "''"),
            am_core::db::now_ts() - 40 * 86_400
        ),
    );

    let pv = shelf_detach::prune_placeholders(app.shelf_db(), &app, &PruneOpts::default())
        .expect("预览");
    note(&format!(
        "ac21 预览: total={} by_state={:?} no_hash={} recoverable={} shelves={} stale={}",
        pv.total, pv.by_state, pv.no_hash, pv.recoverable, pv.shelves, pv.stale
    ));
    note(&format!("ac21 note = {}", pv.note));
    assert!(pv.dry_run, "默认必须是 dry-run");
    assert_eq!(pv.by_state.get("fileGone").copied(), Some(1), "要有 1 条 FileGone");
    assert_eq!(pv.by_state.get("rowGone").copied(), Some(1), "要有 1 条 RowGone");
    assert_eq!(pv.total, 1, "默认只勾 FileGone/LibGone → 只算 1 条");
    assert_eq!(pv.recoverable, 1, "被选中的那条带 hash（repair 还有机会认回）");
    assert_eq!(pv.deleted, 0, "dry-run 不许删");
    assert!(pv.note.contains("缺 hash"), "预览必须标出缺 hash 的条数：{}", pv.note);
    assert!(
        pv.note.contains("无法自动认回"),
        "预览必须说清「缺 hash 无法自动认回」：{}",
        pv.note
    );
    assert!(
        !pv.backup_path.is_empty(),
        "预览必须给出备份路径（可撤销的物质基础）"
    );

    // RowGone 默认不勾：勾上之后条数才增加
    let pv2 = shelf_detach::prune_placeholders(
        app.shelf_db(),
        &app,
        &PruneOpts {
            include_row_gone: true,
            ..Default::default()
        },
    )
    .expect("预览（含 RowGone）");
    assert_eq!(pv2.total, 2, "勾上 RowGone 之后应该是 2 条");
    assert_eq!(pv2.no_hash, 1, "其中 1 条缺 hash（RowGone 那条，无法自动认回）");
    assert_eq!(pv2.recoverable, 1, "另 1 条带 hash（还有机会被 repair 认回）");

    // 真删 → 备份落盘
    let done = shelf_detach::prune_placeholders(
        app.shelf_db(),
        &app,
        &PruneOpts {
            include_row_gone: true,
            dry_run: false,
            ..Default::default()
        },
    )
    .expect("真清");
    assert_eq!(done.deleted, 2, "要真的删掉 2 条");
    assert!(Path::new(&done.backup_path).is_file(), "清理必须先落备份");
    assert_eq!(real_rows(&app, tag), 1, "只剩 live 那条");
    let page = shelf_resolve::resolve_page(app.shelf_db(), &app, tag, None, 10).expect("解析");
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].state, ItemState::Live);
}

/* ================================================================ C 组 §10.5 */

/// **ac22** §10.5：移库 dry-run 条数 == 实际删的条数。
#[test]
fn ac22_lib_remove_dry_run_matches_actual() {
    let qa = Qa::new("ac22");
    let root = qa.dir("lib/a");
    for i in 0..4 {
        put_png(&root, &format!("p{i}.png"), &format!("p{i}"));
    }
    let mut app = qa.open();
    scan(&mut app, &root);
    let lid = lib_id(&app, &root);
    let gids = gids_of_lib(&app, lid);
    let g = mk_shelf(&app, ShelfKind::Group, "分组", &gids[0..3]);
    let s = mk_shelf(&app, ShelfKind::Snap, "快照", &gids[1..4]);
    let t = mk_shelf(&app, ShelfKind::Tag, "标签", &gids);

    app.unload_lib(lid);
    let pv = lib_remove::lib_remove_dry_run(app.shelf_db(), &app, lid).expect("dry-run");
    note(&format!(
        "ac22 dry-run: gids_affected={} members={} by_kind={:?} become_empty={}",
        pv.gids_affected, pv.members, pv.by_kind, pv.shelves_become_empty
    ));
    assert_eq!(pv.gids_affected, 4, "库里有 4 张");
    assert_eq!(pv.members, 3 + 3 + 4, "三个分类的成员行合计 10");
    assert_eq!(pv.by_kind.get("group").copied(), Some(3));
    assert_eq!(pv.by_kind.get("snap").copied(), Some(3));
    assert_eq!(pv.by_kind.get("tag").copied(), Some(4));

    // 默认（全部保留）→ 一条都不摘；这与 dry-run 的"members"不矛盾：
    // 那个数字是"确认框要说清有多少条会变灰卡"。
    let rep = lib_remove::lib_remove(app.shelf_db(), &app, lid, &LibRemovePlan::default())
        .expect("移库（保留）");
    assert_eq!(rep.members_detached, 0, "默认不摘，实际摘 0 条");
    assert_eq!(index_i64(&app, "SELECT COUNT(*) FROM shelf_items"), 10, "10 条全留着");
    let _ = (&g, &s, &t);

    // 显式勾"全摘" → 实际摘掉的条数必须 == dry-run 报的条数
    let root2 = qa.dir("lib/b");
    for i in 0..4 {
        put_png(&root2, &format!("q{i}.png"), &format!("q{i}"));
    }
    scan(&mut app, &root2);
    let lid2 = lib_id(&app, &root2);
    let g2 = gids_of_lib(&app, lid2);
    mk_shelf(&app, ShelfKind::Tag, "第二个标签", &g2);
    app.unload_lib(lid2);
    let pv2 = lib_remove::lib_remove_dry_run(app.shelf_db(), &app, lid2).expect("dry-run 2");
    let plan = LibRemovePlan {
        detach: DetachPlan::all(),
        ..Default::default()
    };
    let rep2 = lib_remove::lib_remove(app.shelf_db(), &app, lid2, &plan).expect("移库（全摘）");
    note(&format!(
        "ac22 dry-run 2 members={} → 实际 members_detached={}",
        pv2.members, rep2.members_detached
    ));
    assert_eq!(
        rep2.members_detached as i64, pv2.members,
        "确认框里的条数必须等于实际摘掉的条数"
    );
}

/// **ac23** §10.5：`delete_files` 默认 **false**；显式 true 时文件进回收站（**可找回**），
/// 不是硬删。
#[test]
fn ac23_delete_files_defaults_off_and_is_recoverable() {
    // ① 默认值
    assert!(
        !LibRemovePlan::default().delete_files,
        "「同时删除磁盘文件」默认必须不勾"
    );
    assert!(LibRemovePlan::default().keep_marker, "库标识默认保留");
    assert!(!LibRemovePlan::default().prune_empty, "空壳清理默认关");

    let qa = Qa::new("ac23");
    let root = qa.dir("lib/a");
    let p0 = put_png(&root, "p0.png", "p0");
    put_png(&root, "p1.png", "p1");
    let mut app = qa.open();
    scan(&mut app, &root);
    let lid = lib_id(&app, &root);
    let gids = gids_of_lib(&app, lid);
    mk_shelf(&app, ShelfKind::Tag, "要移库的", &gids);
    app.unload_lib(lid);

    // ② 默认 false → 一个文件都不许动
    lib_remove::lib_remove(app.shelf_db(), &app, lid, &LibRemovePlan::default()).expect("移库");
    assert!(p0.is_file(), "delete_files=false 时磁盘文件必须原样留着");

    // ③ 显式 true → 进回收站且**能找回**
    let qa2 = Qa::new("ac23b");
    let root2 = qa2.dir("lib/a");
    let q0 = put_png(&root2, "q0.png", "q0");
    let q1 = put_png(&root2, "q1.png", "q1");
    let mut app2 = qa2.open();
    scan(&mut app2, &root2);
    let lid2 = lib_id(&app2, &root2);
    mk_shelf(&app2, ShelfKind::Tag, "T", &gids_of_lib(&app2, lid2));
    app2.unload_lib(lid2);
    let plan = LibRemovePlan {
        delete_files: true,
        ..Default::default()
    };
    let rep = lib_remove::lib_remove(app2.shelf_db(), &app2, lid2, &plan).expect("移库+删文件");
    note(&format!("ac23 files_trashed = {}", rep.files_trashed));
    assert_eq!(rep.files_trashed, 2, "两张图都要进回收站");
    assert!(!q0.exists() && !q1.exists(), "文件必须离开原位置");
    assert!(!q0.is_file() && !q1.is_file(), "不是留在原地");

    // 回收站里能找到，并且能还原（= 不是硬删）
    let list = trash::list(&data_dir(&app2));
    note(&format!("ac23 回收站条目 = {}", list.len()));
    assert!(list.len() >= 2, "回收站里至少要有这两张图");
    let ids: Vec<String> = list
        .iter()
        .filter(|t| t.name == "q0.png" || t.name == "q1.png")
        .map(|t| t.id.clone())
        .collect();
    assert_eq!(ids.len(), 2, "两张图都要在回收站账本里");
    let back = trash::restore_to(&data_dir(&app2), &ids, None).expect("还原");
    assert_eq!(back.len(), 2, "两张都要还原成功");
    assert!(q0.is_file() && q1.is_file(), "还原后文件必须回到原位置（可找回）");
}

/// **ac24** §10.5 / R8：索引文件被占用删不掉 → 保留 `libs` 行并把 `root` 置空、
/// 返回明确错误、**不回滚其他步骤**。
#[test]
fn ac24_locked_index_keeps_lib_row_and_nulls_root() {
    let qa = Qa::new("ac24");
    let root = qa.dir("lib/a");
    put_png(&root, "a.png", "a");
    put_png(&root, "b.png", "b");
    let mut app = qa.open();
    scan(&mut app, &root);
    let lid = lib_id(&app, &root);
    let gids = gids_of_lib(&app, lid);
    mk_shelf(&app, ShelfKind::Tag, "标签", &gids);

    let index_file = PathBuf::from(
        app.shelf_db()
            .query_row(&format!("SELECT file FROM libs WHERE id = {lid}"), [], |r| {
                r.get::<_, String>(0)
            })
            .expect("读 file"),
    );
    assert!(index_file.is_file());
    app.unload_lib(lid);

    /* 持有一个句柄（Windows 上 rename 会失败）—— 等价于"用户正在预览、缩略图线程占着"。
       这是本条的**唯一**做法：真机文件锁在自动化里只能这样造。 */
    let hold = am_core::db::open_raw(&index_file).expect("占住索引文件");
    let plan = LibRemovePlan {
        detach: DetachPlan::all(),
        ..Default::default()
    };
    let err = lib_remove::lib_remove(app.shelf_db(), &app, lid, &plan)
        .expect_err("索引文件被占用时必须报错");
    note(&format!("ac24 错误 = {}", err.replace('\n', " ")));
    assert!(err.contains("占用"), "错误文案要说清是占用：{err}");
    assert!(err.contains("不会回滚"), "错误文案要说清没回滚：{err}");

    // 库里那行还在，但 root 被置空
    let rows = index_i64(&app, &format!("SELECT COUNT(*) FROM libs WHERE id = {lid}"));
    assert_eq!(rows, 1, "删索引失败时必须保留 libs 行（下次启动再试）");
    assert_eq!(
        index_text(&app, &format!("SELECT root FROM libs WHERE id = {lid}")),
        "",
        "root 必须被置空（库登记还在，但打不开）"
    );
    // 其他步骤不回滚：分类已摘、备份已落盘
    assert_eq!(index_i64(&app, "SELECT COUNT(*) FROM shelf_items"), 0, "摘成员那一步不许回滚");
    let backups = shelf_reset::list_backups(&data_dir(&app));
    assert!(
        backups.iter().any(|b| b.kind == "lib-remove"),
        "备份必须已经落盘：{backups:?}"
    );
    drop(hold);
}

/* ================================================================ D 组 规模 */

/// 真实规模验收素材目录（**只读**，由环境变量 `AM_BIG_DIR` 指定；不在源码里写本机路径）。
fn big_dir() -> Option<PathBuf> {
    std::env::var_os("AM_BIG_DIR").map(PathBuf::from)
}

/// **ac25 + ac26** 真实规模：加一个 36k 文件的库；
/// 记录加库耗时 / `assets` 行数 / 加完后 `shelf_items` 是否为 0（加库不得产生分类行）；
/// 再在 3 万+ 行上跑 `shelf_recount::repair`，记录耗时并证明它是**分批**的。
///
/// 未设置 `AM_BIG_DIR` 或目录不存在 → `not_run`（不当成失败：素材不在本机上时这条本来就测不了）。
#[test]
fn ac25_ac26_big_scale_add_and_repair() {
    let big = match big_dir() {
        Some(p) => p,
        None => {
            note("ac25/ac26 not_run：未设置 AM_BIG_DIR");
            return;
        }
    };
    if !big.is_dir() {
        note("ac25/ac26 not_run：找不到素材目录");
        return;
    }
    let qa = Qa::new("ac25");
    let mut app = qa.open();

    // ---- ac25：加库（`am_lib_add` 同构：ensure_lib + scan）
    let t0 = Instant::now();
    let n = scan(&mut app, &big);
    let add_ms = t0.elapsed().as_millis();
    let lid = lib_id(&app, &big);
    let items_after_add = index_i64(&app, "SELECT COUNT(*) FROM shelf_items");
    let shelves_after_add = index_i64(&app, "SELECT COUNT(*) FROM shelves");
    note(&format!(
        "ac25 加库: 耗时={add_ms}ms assets={n} shelf_items={items_after_add} shelves={shelves_after_add}"
    ));
    assert!(n > 30_000, "36k 文件的目录扫进来应该 > 3 万行，实际 {n}");
    assert_eq!(items_after_add, 0, "**加库不得产生任何分类行**（§4.5 纯增量）");
    assert_eq!(shelves_after_add, 0, "加库也不许建出分类");

    // ---- ac26：3 万+ 行上的 repair（分批 + 耗时）
    let gids = gids_of_lib(&app, lid);
    note(&format!("ac26 取到 gid {} 条（`App::list` 单页上限 1000）", gids.len()));
    // `App::list` 单页最多 1000 条，所以直接按库内 id 全取（走 lib 连接）
    let all_gids: Vec<i64> = {
        let c = app.lib_conn(lid).expect("库打开着");
        let mut st = c.prepare("SELECT id FROM assets ORDER BY id").expect("准备查询");
        let rows = st.query_map([], |r| r.get::<_, i64>(0)).expect("查 id");
        rows.filter_map(|x| x.ok()).map(|id| ids::gid(lid, id)).collect()
    };
    note(&format!("ac26 库内素材共 {} 条", all_gids.len()));
    assert!(all_gids.len() > 30_000);

    let shelf = ShelfStore::create(app.shelf_db(), ShelfKind::Tag, "整库", &ShelfOpts::default())
        .expect("建分类");
    let t1 = Instant::now();
    let inserted = ShelfStore::add_items(app.shelf_db(), shelf, &all_gids).expect("整库加标签");
    note(&format!(
        "ac26 打标签 {} 条耗时 {}ms",
        inserted,
        t1.elapsed().as_millis()
    ));
    assert_eq!(inserted, all_gids.len(), "整库打标签一条都不许丢");
    assert_eq!(real_rows(&app, shelf), all_gids.len() as i64);

    let t2 = Instant::now();
    let rep = shelf_recount::repair(app.shelf_db(), &app.libs, shelf, shelf_recount::BATCH_LIMIT)
        .expect("修复");
    let repair_ms = t2.elapsed().as_millis();
    note(&format!(
        "ac26 repair 耗时={repair_ms}ms batches={} hashed={} rebound={} no_hash={} ambiguous={}",
        rep.batches, rep.hashed, rep.rebound, rep.skipped_no_hash, rep.skipped_ambiguous
    ));
    // 分批证明：第一次调用会把全表分批走一遍（补 hash 一遍 + 认回一遍）
    let rows = all_gids.len() as i64;
    let min_batches = rows / shelf_recount::BATCH_LIMIT as i64;
    assert!(
        rep.batches >= min_batches,
        "repair 必须是**分批**的：{rows} 行 / 每批 {} → 至少 {min_batches} 批，实际 {} 批",
        shelf_recount::BATCH_LIMIT,
        rep.batches
    );
    assert_eq!(shelf_recount::BATCH_LIMIT, 2000, "每批上限就是裁决 D3 的 2000 行");

    // 对账（P9 的口径）：也必须是分页循环，不是一次性进内存
    let t3 = Instant::now();
    let st = shelf_recount::recount_all(app.shelf_db(), &app.libs, shelf).expect("对账");
    let recount_ms = t3.elapsed().as_millis();
    note(&format!(
        "ac26 recount 耗时={recount_ms}ms processed={} live={} total={} done={}",
        st.processed, st.live, st.total, st.done
    ));
    assert!(st.done, "对账要跑完");
    assert_eq!(st.processed, rows, "每条都要处理到");
    assert_eq!(st.live, rows, "全库素材都活着");
    assert_eq!(live_cnt(&app, shelf), Some(rows), "live_cnt 要写回真值");
}
