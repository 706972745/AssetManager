//! 分类的跨库护栏（0.8 重写版）。
//!
//! 这个文件**原来守的是 0.5.7 的三条口径**（分组按所属库查 / 同名标签跨库合并计数 /
//! 普通浏览只看当前库）。0.8 把旧分类模型整体换掉了（施工图 §3.2 / §3.3），所以
//! 那三条里有两条被**反转**了 —— 本文件随之改写成新语义的**同名场景**，
//! 每条都注明「0.8 反转了哪条语义」，免得以后有人拿旧结论来对账：
//!
//! 1. **分组 / 快照 / 标签 → 一个模型（`shelves`）+ 一种身份（`gid`）**。
//!    分类不再"每库一份"，也不再"按名字跨库合并" —— 全局只有一行，
//!    成员是 `(shelf_id, asset_gid)`，与"当前选中的库"完全无关。
//! 2. **移库不再让条目消失**：旧模型里"分组所属库被移除 → 点开是空的"；
//!    新模型**保留条目**并按 `LibGone` 出占位灰卡（施工图 §4.2.1 的优先级第 1 条）。
//! 3. **成员身份是 gid，不是内容哈希**：同内容的两份副本是两个成员；
//!    文件改名/移走 → 变的只是 gid，条目仍在（变成占位或指向新 gid）。
//! 4. **普通浏览仍然只看当前库**（0.4.5 的隔离没变，这条继续守住）。

use am_core::model::AssetQuery;
use am_core::shelf::{ShelfKind, ShelfOpts, ShelfStore};
use am_core::shelf_resolve::{resolve_page, ItemState};
use am_core::{lib_of, App};

/// 1×1 透明 PNG
const PNG: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4,
    0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00, 0x01, 0x00, 0x00,
    0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE,
    0x42, 0x60, 0x82,
];

struct Fixture {
    _base: std::path::PathBuf,
    a: std::path::PathBuf,
    b: std::path::PathBuf,
    app: App,
}

/// 建两个库（各一张图），扫进来，当前库先落在 A。
fn fixture(tag: &str) -> Fixture {
    let base = std::env::temp_dir().join(format!("am-shelf-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let a = base.join("libA");
    let b = base.join("libB");
    std::fs::create_dir_all(&a).unwrap();
    std::fs::create_dir_all(&b).unwrap();
    std::fs::write(a.join("a.png"), PNG).unwrap();
    /* B 用不同内容：两个库的素材必须能分辨（gid 也不同库号） */
    std::fs::write(b.join("b.txt"), b"B").unwrap();

    let mut app = App::open(base.join("data")).unwrap();
    app.scan(&a.to_string_lossy(), |_| {}).unwrap();
    app.scan(&b.to_string_lossy(), |_| {}).unwrap();
    app.set_current_lib(&a.to_string_lossy()).unwrap();

    Fixture { _base: base, a, b, app }
}

fn all(app: &App) -> Vec<am_core::model::Asset> {
    app.list(&AssetQuery {
        limit: Some(100),
        ..Default::default()
    })
    .unwrap()
}

/// 建一个分类并直接放成员（`ShelfStore` 是**唯一写入路径**，测试也走它）。
fn shelf(app: &App, kind: ShelfKind, name: &str, gids: &[i64]) -> i64 {
    let id = ShelfStore::create(app.shelf_db(), kind, name, &ShelfOpts::default()).unwrap();
    let n = ShelfStore::add_items(app.shelf_db(), id, gids).unwrap();
    assert_eq!(n, gids.len(), "成员必须一条不落地写进去");
    id
}

#[test]
fn shelf_opened_from_another_library_returns_its_own_members() {
    let mut f = fixture("coll");

    // 在 B 库建分组：成员只能是 B 的素材
    f.app.set_current_lib(&f.b.to_string_lossy()).unwrap();
    let b_ids: Vec<i64> = all(&f.app).iter().map(|a| a.id).collect();
    assert_eq!(b_ids.len(), 1, "B 库应该刚好一张图");
    let g = shelf(&f.app, ShelfKind::Group, "B 的分组", &b_ids);

    /* **0.8 反转**：旧语义是"分组属于某库，切到别的库点开是空的/查所属库"；
       新语义是"分类全局一份 + 成员是 gid" —— 与当前选中的库毫无关系。 */
    f.app.set_current_lib(&f.a.to_string_lossy()).unwrap();
    let page = resolve_page(f.app.shelf_db(), &f.app, g, None, 100).unwrap();
    assert_eq!(page.items.len(), 1, "分组是全局的，切到 A 库也必须解析出 B 的那张");
    assert_eq!(page.items[0].gid, Some(b_ids[0]));
    assert_eq!(page.items[0].state, ItemState::Live);
    assert_eq!(lib_of(page.items[0].gid.unwrap()), lib_of(b_ids[0]));

    /* 计数与列表同口径：`item_cnt` 就是成员行数（AC-D07），点开写几张就该有几张 */
    assert_eq!(page.total, 1);
    assert_eq!(ShelfStore::item_count(f.app.shelf_db(), g).unwrap(), 1);
}

#[test]
fn same_tag_name_is_one_global_shelf_across_libraries() {
    let mut f = fixture("tag");

    let a_ids: Vec<i64> = all(&f.app).iter().map(|a| a.id).collect();
    f.app.set_current_lib(&f.b.to_string_lossy()).unwrap();
    let b_ids: Vec<i64> = all(&f.app).iter().map(|a| a.id).collect();

    /* **0.8 反转**：旧语义是"每库一份同名标签，显示时按名字合并计数"；
       新语义是 `UNIQUE(ns, name)` —— 同名标签**全局只有一行**，
       两个库的素材都是它的成员（施工图 §3.3）。 */
    let mut both = a_ids.clone();
    both.extend(b_ids.iter().copied());
    let t = shelf(&f.app, ShelfKind::Tag, "共享", &both);

    f.app.set_current_lib(&f.a.to_string_lossy()).unwrap();
    let page = resolve_page(f.app.shelf_db(), &f.app, t, None, 100).unwrap();
    assert_eq!(page.items.len(), 2, "同一个标签的成员要跨两库一起出现");
    let libs: std::collections::HashSet<i64> =
        page.items.iter().filter_map(|i| i.gid).map(lib_of).collect();
    assert_eq!(libs.len(), 2, "两库的素材都要出现");

    // 计数口径与解析一致（侧栏写几张，点开就该有几张）
    assert_eq!(page.total, 2);

    // 同名再建一次必须被拒：唯一索引在 (ns, name) 上
    let again = ShelfStore::create(
        f.app.shelf_db(),
        ShelfKind::Rule,
        "共享",
        &ShelfOpts {
            rule: Some(am_core::reg::AutoRule { ext: vec!["png".into()], ..Default::default() }),
            ..Default::default()
        },
    );
    assert!(again.is_err(), "tag 与 rule 共享名字空间，同名必须被拒（裁决 D2）");
}

#[test]
fn plain_browse_stays_in_current_library() {
    let f = fixture("plain");

    let rows = all(&f.app);
    assert_eq!(rows.len(), 1, "A 库只有一张，普通浏览不该把 B 库的带进来");
    let want = f.app.roots().unwrap();
    let a_lib = want
        .iter()
        .find(|r| r.name.eq_ignore_ascii_case("liba"))
        .map(|r| lib_of(r.id))
        .unwrap();
    assert!(rows.iter().all(|r| lib_of(r.id) == a_lib));
}

#[test]
fn shelf_of_removed_library_shows_placeholder_not_empty() {
    let mut f = fixture("gone");

    f.app.set_current_lib(&f.b.to_string_lossy()).unwrap();
    let b_ids: Vec<i64> = all(&f.app).iter().map(|a| a.id).collect();
    let g = shelf(&f.app, ShelfKind::Group, "B 的分组", &b_ids);

    // 移除 B 库（只摘注册，不删库文件）
    f.app.remove_lib(&f.b.to_string_lossy()).unwrap();
    f.app.set_current_lib(&f.a.to_string_lossy()).unwrap();

    /* **0.8 反转**：旧语义是"所属库没了 → 这个分组返回空"；
       新语义是"条目永远不消失，库不在就出 LibGone 占位灰卡"（施工图 §4.2.1）——
       用户可能只是拔了移动硬盘，把条目删掉就是真丢数据。 */
    let page = resolve_page(f.app.shelf_db(), &f.app, g, None, 100).unwrap();
    assert_eq!(page.items.len(), 1, "库被移除后条目必须留着（占位），不许变成空");
    assert_eq!(page.items[0].state, ItemState::LibGone);
    assert!(page.items[0].state.is_placeholder());
    // 条目的身份仍然是那个 gid（认得出它是 B 库的哪一张）
    assert_eq!(page.items[0].gid, Some(b_ids[0]));
    // 计数里它**还算一项**（item_cnt 含占位），活着的是 0
    assert_eq!(page.total, 1);
}

#[test]
fn shelf_member_identity_is_gid_not_hash() {
    let mut f = fixture("snap");

    /* **0.8 反转**：旧语义是"快照按内容哈希认成员，同内容多副本合并成一条"；
       新语义是"身份 = `(shelf_id, asset_gid)`"，所以同内容的两份副本是两条
       （施工图 §3.2.1 的反例：同一张图存两份、分别打标签是合法需求）。

       这里在 A 库再放一张**内容完全相同**的图，两份都要能进同一个分类。 */
    std::fs::write(f.a.join("a-copy.png"), PNG).unwrap();
    f.app.scan(&f.a.to_string_lossy(), |_| {}).unwrap();
    let a_ids: Vec<i64> = all(&f.app).iter().map(|a| a.id).collect();
    assert_eq!(a_ids.len(), 2, "同内容两份副本 → 两条素材（扫描不按哈希去重）");

    let s = shelf(&f.app, ShelfKind::Snap, "A 的快照", &a_ids);
    let page = resolve_page(f.app.shelf_db(), &f.app, s, None, 100).unwrap();
    assert_eq!(page.items.len(), 2, "同内容不同 gid → 两条成员，不许合并");

    // 切到 B 库再点开 A 的快照：仍然是那两条（分类全局一份，与当前库无关）
    f.app.set_current_lib(&f.b.to_string_lossy()).unwrap();
    let page = resolve_page(f.app.shelf_db(), &f.app, s, None, 100).unwrap();
    assert_eq!(page.items.len(), 2, "快照是全局的，切库不影响解析");
    let gids: Vec<i64> = page.items.iter().filter_map(|i| i.gid).collect();
    assert_eq!(gids, a_ids, "顺序按 seq（加入顺序），身份是 gid");
    assert!(gids.iter().all(|g| lib_of(*g) == lib_of(a_ids[0])), "都是 A 库的 gid");
}
