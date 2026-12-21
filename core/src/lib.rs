//! am-core —— AssetManager 底层核心。
//!
//! 这个 crate **不依赖 Tauri**，可以独立 `cargo test` / 跑 CLI 冒烟。
//! Tauri 壳只负责把这里的能力暴露成命令 + 自定义协议。
//!
//! # 多库（T28）
//!
//! 每个素材库一个 SQLite 文件，**放在库自己的 `.AssetManager/lib.db`**（0.3.9 起；
//! 见 `libhome`），外加一个注册库（`<数据目录>/index.db`）只记住「挂了哪几个库」。
//! 标签 / 分组 / 评分这些跟着库文件走：换机器、挪盘、移除后重新导入都不会丢。
//! 对界面暴露的 id 是 `lib << 40 | 库内 id`（见 `ids`），所以前端完全无感。
//!
//! 跨库的操作（列全部、标签计数、撤销选库）都在这里收口 —— 别让命令层自己拼。

pub mod autotag;
pub mod carry;
pub mod clipimg;
pub mod dataroot;
pub mod db;
pub mod dupes;
pub mod exif;
pub mod file_kind;
pub mod formats;
pub mod fsops;
pub mod hashes;
pub mod ids;
pub mod imageinfo;
pub mod imgops;
pub mod keywatch;
pub mod lib_remove;
pub mod libhome;
pub mod libicon;
pub mod libs_migrate;
pub mod migrate_guard;
pub mod model;
pub mod pack;
pub mod palette;
pub mod paging;
pub mod preview;
pub mod refs;
pub mod reg;
pub mod scan;
pub mod screen;
pub mod shelf;
pub mod shelf_detach;
pub mod shelf_groups;
pub mod shelf_io;
pub mod shelf_recount;
pub mod shelf_reset;
pub mod shelf_resolve;
pub mod shelf_rule;
pub mod shellthumb;
pub mod thumb;
pub mod trash;
pub mod undo;
pub mod watch;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

pub use ids::{gid, lib_of, ungid};
pub use model::*;

/// `App::sync_fs_dirs` 的结果（AM-0017）：外部变更对账动了多少东西。
///
/// 只给日志/测试看（壳层拿到它决定要不要通知前端），**不是**界面数据。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct FsSync {
    /// 对账过的目录数（还在磁盘上的那些）
    pub dirs: usize,
    /// 从索引里删掉的目录子树数（外部删了文件夹）
    pub removed_dirs: usize,
    /// 删掉的素材行数（跟着上面的子树一起走的）
    pub removed_assets: usize,
    /// 新补进索引的子目录行数（外部新建了文件夹）
    pub new_dirs: usize,
    /// 这一轮里新增/更新的文件行数
    pub files: usize,
}

/// `App::delete_dir` 的结果（AM-0025）。
///
/// **`Gone` 不是错误**：目录本来就不在盘上了 → 只摘索引（AC-25-5），前端给一句
/// 「目录已不存在，已从索引移除」。其它任何拒绝/失败一律走 `Err(String)`（前端出红 toast）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum DirDelete {
    /// 已送 Windows 回收站 + 已摘索引
    Deleted { name: String },
    /// 目录已不在盘上 → 只摘索引（不碰磁盘）
    Gone { name: String },
}

/// 程序所在目录（`assetmanager.exe` 旁边）。截图库、`cache\`、还有 0.5.7 起的
/// `data\` 都按它定位 —— 壳层（`src-tauri`）里也有一份同义的 `exe_dir()`。
pub fn exe_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|x| x.to_path_buf()))
        .unwrap_or_else(std::env::temp_dir)
}

/// 应用数据目录：**默认跟着程序走** —— `<exe 同级>\data`。
///
/// 0.5.7 改动（owner：「所有持久化数据放安装目录，C 盘只留必须项」）：
/// 索引 `index.db`、指针文件 `data-root.json`、`runtime.log`、`ui-prefs.json`、
/// `trash-libs\` 全部收进安装目录下的 `data\` —— 「删目录」和「换盘」这才是一件事。
///
/// 写不进去才回退老的 `%LOCALAPPDATA%\AssetManager`：装到 `Program Files`、
/// 只读介质、被 ACL 挡住时，宁可数据在别处，也不能让软件打不开。
/// 判定用 `writable()`（真的写一个探针再删）—— 只读目录上 `create_dir_all`
/// 常常"成功"而写文件失败，只看它就会误判。
pub fn default_data_dir() -> PathBuf {
    // 只算一次：`writable()` 要真的写探针，托盘菜单 / 设置面板每开一次都算一遍太浪费；
    // 而且运行中答案不该变（装到一半目录变只读时，前面打开的索引和后面的日志必须同一个地方）。
    static CACHED: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    CACHED
        .get_or_init(|| {
            /* 0.8 W4：优先级从"只看 exe 目录"扩成三档（owner：「非必须在 C 盘的数据都不放 C 盘」）：
               ① `AM_DATA_DIR`（绝对路径、存在且可写 → 用它；测试隔离 / 便携部署）；
               ② `<exe 所在目录>\data`（默认）；
               ③ `%LOCALAPPDATA%\AssetManager`（exe 目录不可写才回退，并说清原因）。
               仲裁那一段是纯函数（`dataroot::pick_default_dir`），便于单测钉死三条分支。 */
            let env = std::env::var_os(dataroot::ENV_DATA_DIR).map(PathBuf::from);
            let choice = dataroot::pick_default_dir(
                env.as_deref(),
                &exe_dir().join("data"),
                &legacy_default_data_dir(),
            );
            if let Some(note) = &choice.note {
                eprintln!("[AssetManager] {note}");
            }
            eprintln!(
                "[AssetManager] 数据目录 = {}（来源 {}）",
                choice.dir.display(),
                choice.source.as_str()
            );
            choice.dir
        })
        .clone()
}

/// 老版本（≤0.5.6）的默认数据目录：`%LOCALAPPDATA%\AssetManager`。
///
/// 现在只有两个用途：① `default_data_dir()` 的回退；② 一次性迁移的来源
/// （见 `migrate_legacy_data`）。
pub fn legacy_default_data_dir() -> PathBuf {
    #[cfg(windows)]
    {
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            return PathBuf::from(local).join("AssetManager");
        }
    }
    std::env::temp_dir().join("AssetManager")
}

/// 老版本可能写过数据的默认目录，按"更可能有真数据"排序（迁移来源）。
///
/// 第一个是 0.2–0.5.6 真正在用的那个：Tauri 的 `app_local_data_dir()` =
/// `%LOCALAPPDATA%\<identifier>`，identifier 见 `src-tauri/tauri.conf.json`
/// （`com.assetmanager.desktop`）——**改 identifier 必须同步这里**，否则老数据找不到。
/// 第二个是 core 自己的老默认值（CLI / 更早的版本）。
pub fn legacy_data_dirs() -> Vec<PathBuf> {
    let mut out = Vec::new();
    #[cfg(windows)]
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        let local = PathBuf::from(local);
        out.push(local.join("com.assetmanager.desktop"));
        out.push(local.join("AssetManager"));
    }
    out
}

/// 一次性迁移的结果（调用方拿它写 `runtime.log`：从哪搬的、搬了多少）。
pub struct Migration {
    pub from: PathBuf,
    pub files: u64,
    pub bytes: u64,
}

/// 新默认目录里**还没有数据**时，把老默认目录的数据**复制**过来。
///
/// 三条纪律：
/// 1. **幂等**：新目录里已有 `index.db` 或 `data-root.json` 就什么都不做；单个文件
///    已存在也不覆盖，所以中途失败下次启动会接着补齐（`index.db` 放最后搬）。
/// 2. **只复制、不删**：老目录原样留着。迁移出错时用户的原始数据必须还在。
/// 3. **失败不挡启动**：返回 `Err` 只用于写日志，调用方照常往下走 —— 数据搬不过去
///    顶多是"重新扫一遍"，软件打不开才是灾难。
pub fn migrate_legacy_data(new_dir: &Path) -> Result<Option<Migration>, String> {
    migrate_from(new_dir, &legacy_data_dirs())
}

/// 只搬**用户数据**这几样。为什么不是"整目录复制"：
/// · 老的 `%LOCALAPPDATA%\AssetManager` 同时是**安装目录**（里面有 exe / dll /
///   `screenshots\`），整份复制等于把程序和素材库搬进数据目录；
/// · `EBWebView\` / `webview\` 是 WebView2 用户数据目录（几百 MB），
///   `cache\` 是可以重建的缓存 —— 都不该跟着走。
/// 清单之外的文件不搬：宁可少搬一个没人认识的文件，也不要把几百 MB 的垃圾塞进安装目录。
const MIGRATE_FILES: &[&str] = &[
    "data-root.json",
    "ui-prefs.json",
    "peeks.json",
    "tray-prefs.json",
    "index.db",
    "index.db-wal",
    "index.db-shm",
];
/// 目录：老版本的库文件、回收站、被移除库的回收站。
const MIGRATE_DIRS: &[&str] = &["libs", "trash", "trash-libs"];

fn migrate_from(new_dir: &Path, legacy: &[PathBuf]) -> Result<Option<Migration>, String> {
    /* 迁移的"已完成"标记：索引或指针文件之一在新目录里，就说明搬过了 / 本来就是新的。
       为什么不能只看 `index.db`：**用了自定义数据文件夹**的用户，索引在 D 盘那份目录里，
       老默认目录下没有 `index.db`、只有 `data-root.json`。只看索引会漏掉指针文件，
       升级后软件在 `<exe>\data` 找不到指针 → 自定义目录"消失" → 用户看到空库。 */
    let done = |d: &Path| d.join("index.db").exists() || d.join("data-root.json").exists();
    if done(new_dir) {
        return Ok(None);
    }
    let Some(src) = legacy
        .iter()
        .find(|d| d.join("index.db").is_file() || d.join("data-root.json").is_file())
    else {
        return Ok(None);
    };
    // 新目录落在老目录里面（`%LOCALAPPDATA%\AssetManager\data` 就是这种）没问题：
    // 只搬白名单里的名字，永远不会把 `data` 自己复制进自己。
    // 反过来（老目录在新目录里面）必须拦：那才是真的自嵌套。
    let norm = |p: &Path| p.to_string_lossy().replace('/', "\\").trim_end_matches('\\').to_lowercase();
    let (n, s) = (norm(new_dir), norm(src));
    if n == s || s.starts_with(&format!("{n}\\")) {
        return Ok(None);
    }

    std::fs::create_dir_all(new_dir).map_err(|e| format!("建数据目录失败：{e}"))?;
    let mut m = Migration { from: src.clone(), files: 0, bytes: 0 };
    let mut err: Option<String> = None;

    for name in MIGRATE_FILES {
        // index.db 最后搬：它存在就等于"迁移完成"，先搬它会让失败后的重试短路
        if *name == "index.db" {
            continue;
        }
        let from = src.join(name);
        let to = new_dir.join(name);
        if from.is_file() && !to.exists() {
            match std::fs::copy(&from, &to) {
                Ok(n) => {
                    m.files += 1;
                    m.bytes += n;
                }
                Err(e) => err = Some(format!("复制 {} 失败：{e}", from.display())),
            }
        }
    }
    for name in MIGRATE_DIRS {
        let from = src.join(name);
        if from.is_dir() {
            if let Err(e) = copy_tree(&from, &new_dir.join(name), &mut m) {
                err = Some(format!("复制 {} 失败：{e}", from.display()));
            }
        }
    }
    if src.join("index.db").is_file() {
        let to = new_dir.join("index.db");
        if !to.exists() {
            match std::fs::copy(src.join("index.db"), &to) {
                Ok(n) => {
                    m.files += 1;
                    m.bytes += n;
                }
                Err(e) => err = Some(format!("复制 index.db 失败：{e}")),
            }
        }
    }

    if let Some(e) = err {
        return Err(format!("{}（已复制 {} 个文件，下次启动会补齐）", e, m.files));
    }
    Ok(Some(m))
}

/// 递归复制，**已存在的目标文件一律跳过**（幂等 + 不许覆盖用户后来改过的东西）。
/// 符号链接不跟（`file_type()` 不解析链接，既不是 dir 也不是 file，直接跳过）。
fn copy_tree(src: &Path, dst: &Path, m: &mut Migration) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for ent in std::fs::read_dir(src)? {
        let ent = ent?;
        let ft = ent.file_type()?;
        let to = dst.join(ent.file_name());
        if ft.is_dir() {
            copy_tree(&ent.path(), &to, m)?;
        } else if ft.is_file() && !to.exists() {
            let n = std::fs::copy(ent.path(), &to)?;
            m.files += 1;
            m.bytes += n;
        }
    }
    Ok(())
}

/// 把一个 SQLite 值转成"记账用的字符串"：`NULL` → `None`、数字 → 十进制串、文本原样。
/// 与 [`col_value`] 互为逆操作（那边按列名还原回整数列）。
fn sql_value_text(v: &rusqlite::types::Value) -> Option<String> {
    use rusqlite::types::Value;
    match v {
        Value::Null => None,
        Value::Integer(i) => Some(i.to_string()),
        Value::Real(f) => Some(f.to_string()),
        Value::Text(s) => Some(s.clone()),
        Value::Blob(_) => None,
    }
}

/// `apply_sub` 里 `ColSet` 用：把"字符串承载的 before/after"转回 SQLite 值。
///
/// 为什么值是字符串：`Sub::ColSet` 要把 `assets.rating`（**整数**）、`assets.note`（文本）、
/// `shelves.grp`（**可空整数**）装进同一个 `Vec<(i64, Option<String>, Option<String>)>`，
/// 只能统一成"可空的字符串"。写回时按**列名**还原成整数列 —— 否则 SQLite 的列亲和性
/// 虽然也会把 `"3"` 转成 3，但 `rating` 写进 `"3"` 这种脏值会让后续比较全乱。
fn col_value(col: &str, v: &Option<String>) -> rusqlite::types::Value {
    use rusqlite::types::Value;
    match v {
        None => Value::Null,
        Some(s) if col == "rating" || col == "grp" || col == "sort" || col == "rule_cnt"
            || col == "item_cnt" || col == "cnt_at" => {
            match s.parse::<i64>() {
                Ok(n) => Value::Integer(n),
                Err(_) => Value::Text(s.clone()),
            }
        }
        Some(s) => Value::Text(s.clone()),
    }
}

/// 一个已打开的素材库。
pub struct Lib {
    pub id: i64,
    pub root: String,
    pub conn: rusqlite::Connection,
    /// 这个库自己的缩略图缓存（`<库根>/.AssetManager/thumbs`）。
    /// 库目录不可写时退回数据目录 —— 那种情况下"缓存跟着走"这件事只能放弃，
    /// 但软件必须照常能用。
    pub thumbs: thumb::ThumbStore,
}

pub struct App {
    /// 注册库：库清单 + 标签体系 + 自动规则
    pub reg: rusqlite::Connection,
    pub libs: Vec<Lib>,
    pub data_dir: PathBuf,
    /// 可再生成缓存的根（正常在安装目录，写不进去时退回 `data_dir/cache`）。
    /// 缩略图**不在这里**：0.3.10 起每库自己一份，见 `Lib::thumbs`。
    pub cache_dir: PathBuf,
    pub thumbs: thumb::ThumbStore,
    /// 当前"打开着"的那个库：侧栏的标签体系按它取（每个库一套标签）。
    /// 切库时由 `set_current_lib` 改；`None` 时退回第一个库。
    pub current: Option<i64>,
    /// **内置库**（软件自己的截图目录）的根路径，由壳层在启动时注入。
    ///
    /// core 不该知道 exe 装在哪 —— 判定规则（同名 `screenshots` + 同级有 exe）
    /// 留在 `src-tauri`（`is_builtin_root`），这里只认结果。
    /// 用途只有一个：读标签 / 分组 / 快照时把内置库**合并**进当前库的视图
    /// （owner 2026-11-20：内置库的数据一直在，且与选择的库合并；素材不混）。
    pub builtin_roots: Vec<String>,
    /// **主窗会话级撤销 / 重做命令簿**（AM-0023）。
    ///
    /// 刻意**只活在内存**（`undo::Journal` 里就两个 `Vec`）：进程结束即空 ——
    /// 「只允许撤回这次打开软件之后的操作」这条产品口径由类型层面保证，
    /// 不需要任何"退出时清空"的代码，也不会写进库里污染下次会话。
    pub journal: undo::Journal,
}

/// 跨库合并分页的成员限制来源（`App::list_merged` 用，AM-0031）。
enum ListRestrict<'a> {
    /// 成员型分类（分组 / 快照 / 标签）：每库只取这些库内 id
    /// （`< 200` 内联 `IN`，`>= 200` 走连接内 `am_ids` 临时表）
    Gids(&'a HashMap<i64, Vec<i64>>),
    /// 规则型分类：每库 SQL 叠加 `push_rule_conditions`
    Rule(&'a crate::reg::AutoRule),
}

/// 0.8 分类数据的访问适配（**纯加法**：旧方法一个都没动）。
///
/// 为什么需要这几个方法：新的 `shelf*` 模块一律「连接由调用方借出」——
/// 它们不自己 `Connection::open`（那样 `foreign_keys` 是**关**的，`ON DELETE CASCADE`
/// 会静默失效）。所以由 `App` 统一把两处连接借出去：
///
/// - 分类本体在注册库 `index.db` → [`App::shelf_db`]（= `self.reg`）；
/// - 素材在各自的库文件里 → [`App::lib_conn`] / [`App::lib_ids`] / `pub libs`。
impl App {
    /// 全局分类库（`index.db`）连接：`shelves` / `shelf_items` / `shelf_groups` 都在这儿。
    pub fn shelf_db(&self) -> &rusqlite::Connection {
        &self.reg
    }

    /// 可变版本（要开事务的写入路径用）。
    pub fn shelf_db_mut(&mut self) -> &mut rusqlite::Connection {
        &mut self.reg
    }

    /// 按库号取已打开的库连接（库被移除 / 没打开 → `None`）。
    ///
    /// `None` 正是 `LibGone` 占位的判定依据（施工图 §4.2.1 优先级第 1 条）。
    pub fn lib_conn(&self, id: i64) -> Option<&rusqlite::Connection> {
        self.libs.iter().find(|l| l.id == id).map(|l| &l.conn)
    }

    /// 当前打开着的库号列表（`shelf_resolve` 判断 `LibGone` 用）。
    pub fn lib_ids(&self) -> Vec<i64> {
        self.libs.iter().map(|l| l.id).collect()
    }

    /// 建 0.8 的分类表（幂等）。`App::open_with_cache` 里已经调过一次；
    /// 单独暴露是为了让测试 / CLI 能在不重开库的前提下补建。
    pub fn ensure_shelf_schema(&self) -> Result<(), String> {
        crate::shelf::ensure_schema(&self.reg)
    }
}

/// 缓存目录是否真的可写：建得出来、也写得进去才算。
///
/// 只读目录（Program Files、只读介质）常常 `create_dir_all` 成功而写文件失败，
/// 所以写一个探针再删掉 —— 缓存搬不过去时宁可退回数据目录，也不能让软件起不来。
fn writable(dir: &Path) -> bool {
    if std::fs::create_dir_all(dir).is_err() {
        return false;
    }
    let probe = dir.join(".am-write-probe");
    match std::fs::write(&probe, b"1") {
        Ok(_) => {
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

impl App {
    /// 打开索引（缓存默认放数据目录 —— 测试与 CLI 走这条）。
    pub fn open(data_dir: impl AsRef<Path>) -> Result<Self, String> {
        Self::open_with_cache(data_dir, None)
    }

    /// 打开索引，并指定**可再生成缓存的根**（owner 2026-11-19：缓存放安装目录，别占 C 盘）。
    ///
    /// `cache` 只表示"想放这儿"：写不进去就退回 `<数据目录>/cache`，
    /// 并把老位置的 `cache/` 一次性改名过来（同盘瞬时；跨盘或被占着就留着不动）。
    pub fn open_with_cache(
        data_dir: impl AsRef<Path>,
        cache: Option<PathBuf>,
    ) -> Result<Self, String> {
        let data_dir = data_dir.as_ref().to_path_buf();
        std::fs::create_dir_all(&data_dir).map_err(|e| e.to_string())?;
        let reg_path = data_dir.join("index.db");
        let mut reg = reg::open(&reg_path)?;

        // 0.7.x 及以前是"单库多根"：`index.db` 里既有库清单也有 assets/dirs。
        // 手上这份如果是那种库，先原地拆成一堆库文件，再继续往下走。
        libs_migrate::maybe_migrate(&mut reg, &data_dir)?;

        /* 0.8 的分类数据（`shelves` / `shelf_items` / `shelf_groups`）也住在 `index.db`。
           这里只是**建表（幂等）**，与注册库里的旧表并存 —— 旧表的删除与切换是后续
           批次的唯一一处切断点，本批一行旧代码都不动。 */
        shelf::ensure_schema(&reg)?;

        let old_cache = data_dir.join("cache");
        let cache_dir = match cache {
            Some(c) if writable(&c) => c,
            _ => old_cache.clone(),
        };
        /* 缓存搬家：`writable` 已经把目标目录建出来了，所以"目标是空目录"也要认，
           否则这条搬家永远走不到（老缓存白留一份）。目标里已经有东西就不动，
           避免把两份缓存混在一起。 */
        let target_empty = !cache_dir.exists()
            || (cache_dir.is_dir()
                && std::fs::read_dir(&cache_dir)
                    .map(|mut it| it.next().is_none())
                    .unwrap_or(false));
        if cache_dir != old_cache && old_cache.is_dir() && target_empty {
            let _ = std::fs::remove_dir_all(&cache_dir);
            if let Err(e) = std::fs::rename(&old_cache, &cache_dir) {
                /* 搬不动（被占用/跨盘）就先留着老池子：缓存能重建，不能因此起不来。
                   但要留一句话，否则"C 盘怎么还有 300 MB"永远查不出来。 */
                eprintln!(
                    "[AssetManager] 缓存搬家失败，先继续用老目录 {}：{}",
                    old_cache.display(),
                    e
                );
                let _ = std::fs::create_dir_all(&cache_dir);
            }
        }

        let thumbs = thumb::ThumbStore::new(cache_dir.join("thumbs"));
        std::fs::create_dir_all(&thumbs.root).map_err(|e| e.to_string())?;

        let mut app = Self {
            reg,
            libs: Vec::new(),
            data_dir,
            cache_dir,
            thumbs,
            current: None,
            builtin_roots: Vec::new(),
            journal: undo::Journal::new(),
        };
        /* 老库文件还在数据目录里飘着 → 搬到各自库根的 `.AssetManager/lib.db`。
           必须在 reload 之前做：搬完注册行里记的路径才是新位置。 */
        app.migrate_libs_into_home();
        app.reload_libs();
        app.migrate_thumbs_into_libs();
        /* 0.8 删掉了三条"把注册库的分类拆进各库"的迁移（`seed_tags_into_existing_libs` /
           `migrate_snapshots_into_libs` / `migrate_collections_into_libs`）：
           分类不再按库拆，只有 `index.db` 的 `shelves` 一份 —— 没有东西要搬，
           而这三次迁移各自都要扫全表，启动路径上白花时间。 */
        app.current = app.libs.first().map(|l| l.id);

        /* 清掉历史遗留的空壳（0.4.7，owner 2026-11-20："空的分组/快照/标签就消失，
           当前这个库如果是 0 的，就应该删除"）。宽限 5 分钟：
           "新建分组 → 再拖图进去"是正常流程，建完就被清掉会让人以为没建成功。 */
        /* 0.8：启动时不再扫全库清空壳。清理是**显式动作**
           （`am_shelf_prune_empty`，默认 dry-run），启动路径上不做破坏性遍历。 */

        /* 库文件夹图标：每次启动给所有已登记的库对齐一遍。
           系统清理（比如磁盘清理删了 desktop.ini）、换机、库搬家之后靠这一遍自愈。
           失败只可能是"只读盘 / 没权限"——图标是装饰，不能因此阻断启动。 */
        for l in &app.libs {
            match crate::libicon::ensure(Path::new(&l.root)) {
                crate::libicon::IconState::Failed(e) => {
                    eprintln!("[AssetManager] 库图标没设上（{}）：{e}", l.root);
                }
                _ => {}
            }
        }
        Ok(app)
    }

    /// 注册行 → 库文件的真实位置。
    ///
    /// `file` 可能是绝对路径（0.3.9 起是 `<库根>/.AssetManager/lib.db`），
    /// 也可能是相对数据目录的老路径（0.8.x 的 `libs/lib-<id>.db`）。
    /// `Path::join` 遇到绝对路径会直接返回它，所以两种情况一句话就能收口。
    /// 这个库该用哪个缩略图目录：库内 `.AssetManager/thumbs` 能写就用它，
    /// 否则退回数据目录（只读盘 / 网络盘 / 权限不足）。
    fn thumb_root_for(&self, root: &str) -> PathBuf {
        let home = libhome::thumbs_for(root);
        if std::fs::create_dir_all(&home).is_ok() {
            home
        } else {
            self.cache_dir.join("thumbs")
        }
    }

    fn lib_path(&self, row: &reg::LibRow) -> PathBuf {
        let p = Path::new(&row.file);
        if p.is_absolute() {
            p.to_path_buf()
        } else if row.file.is_empty() {
            reg::lib_file(&self.data_dir, row.id)
        } else {
            self.data_dir.join(&row.file)
        }
    }

    /// 按注册库里的清单把每个库文件打开（坏库留证后跳过，不让一个库拖垮启动）。
    /// 把某个库**从内存里摘掉**（不删登记、不动磁盘）。
    ///
    /// 为什么需要它：`lib_remove` 第 ④ 步要把 `lib.db` 搬进回收站，而 Windows 上
    /// 被自己打开着的文件句柄会让它搬不动（`lib_remove.rs` 头注释里点明的调用前提）。
    /// 调用方顺序：`unload_lib` → `lib_remove` → `reload_libs`。
    pub fn unload_lib(&mut self, id: i64) {
        self.libs.retain(|l| l.id != id);
        if self.current == Some(id) {
            self.current = self.libs.first().map(|l| l.id);
        }
    }

    pub fn reload_libs(&mut self) {
        self.libs.clear();
        let rows = reg::libs(&self.reg).unwrap_or_default();
        for row in rows {
            let path = self.lib_path(&row);
            match db::open(&path) {
                Ok(conn) => {
                    let thumbs = thumb::ThumbStore::new(self.thumb_root_for(&row.root));
                    self.libs.push(Lib { id: row.id, root: row.root, conn, thumbs });
                }
                Err(e) => eprintln!("打开库 {} 失败（已跳过）：{}", path.display(), e),
            }
        }
        /* current 指着的库被移除了（或第一次启动）→ 退回第一个 */
        if !self.current.map(|id| self.libs.iter().any(|l| l.id == id)).unwrap_or(false) {
            self.current = self.libs.first().map(|l| l.id);
        }
    }

    /// 换「当前库」。传库根或它下面任意路径都行（内部按前缀归属）。
    ///
    /// 返回**是否真的换了**：前端只在换了的时候重拉标签清单 ——
    /// 同一个库里点开子目录不该把侧栏的标签重新拉一遍（会闪）。
    pub fn set_current_lib(&mut self, path: &str) -> Result<bool, String> {
        let id = self
            .lib_for_path(path)
            .ok_or_else(|| format!("这个路径不在任何素材库里：{path}"))?;
        let changed = self.current != Some(id);
        self.current = Some(id);
        Ok(changed)
    }

    fn lib(&self, id: i64) -> Result<&Lib, String> {
        self.libs
            .iter()
            .find(|l| l.id == id)
            .ok_or_else(|| "这个素材已经不属于任何库了（可能刚被移除）".to_string())
    }

    /// 壳层在启动时告诉 core「哪几个根是内置库（截图目录）」。见 `builtin_roots` 字段。
    pub fn set_builtin_roots(&mut self, roots: Vec<String>) {
        self.builtin_roots = roots;
    }


    /// 全局 id → 所在库的连接（写元数据 / 出缩略图都走这一句，
    /// 别让上层自己 `libs.iter().find(...)` —— 少一处就能少一处拿错库）
    pub fn conn_for(&self, g: i64) -> Result<&rusqlite::Connection, String> {
        let (lib_id, _) = ungid(g);
        Ok(&self.lib(lib_id)?.conn)
    }

    /// 路径 → 所在库的连接（文件操作写 `ops` 日志要用）
    pub fn conn_for_path(&self, path: &str) -> Result<&rusqlite::Connection, String> {
        let lib_id = self
            .lib_for_path(path)
            .ok_or_else(|| format!("这个路径不在任何素材库里：{path}"))?;
        Ok(&self.lib(lib_id)?.conn)
    }

    /// 出一张缩略图（**全局 id**）。字节不走 IPC，只走 `thumb://`。
    /// 这里顺手把 `thumb_key / 状态 / 尺寸回填` 写进它**自己那个库**。
    pub fn ensure_thumb(&mut self, g: i64, px: u32) -> Result<Option<thumb::ThumbOut>, String> {
        let (lib_id, local) = ungid(g);
        let l = self.lib_mut(lib_id)?;
        // 缓存是**这个库自己的**（0.3.10）：整库搬走时缩略图一起走
        let store = l.thumbs.clone();
        thumb::ensure_for_asset(&l.conn, &store, local, px)
    }

    fn lib_mut(&mut self, id: i64) -> Result<&mut Lib, String> {
        self.libs
            .iter_mut()
            .find(|l| l.id == id)
            .ok_or_else(|| "这个素材已经不属于任何库了（可能刚被移除）".to_string())
    }

    /// 路径 → 所属库（长前缀优先：嵌套库根时以更具体的那个为准）。
    pub fn lib_for_path(&self, path: &str) -> Option<i64> {
        /* 含 `..` 段的路径**一律不认**（0.4.24）：归属靠前缀比对，
           `..` 能把"看起来在库内"的字符串指到库外。norm_path 虽已折叠，
           但折叠不掉的（根之上）会保留 `..`，这里直接失败关闭最稳。 */
        if path.split(['/', '\\']).any(|s| s == "..") {
            return None;
        }
        let p = norm_path(path);
        let mut best: Option<(usize, i64)> = None;
        for l in &self.libs {
            let r = norm_path(&l.root);
            if p == r || p.starts_with(&format!("{r}\\")) || p.starts_with(&format!("{r}/")) {
                let len = r.len();
                if best.map(|(bl, _)| len > bl).unwrap_or(true) {
                    best = Some((len, l.id));
                }
            }
        }
        best.map(|(_, id)| id)
    }

    /// 当前选中的库（启动时对齐持久化的活动库；都没有就是 `None`）。
    pub fn current_lib_id(&self) -> Option<i64> {
        self.current
    }

    /// 某个库的根目录。
    ///
    /// 灵感板的 Ctrl+V 要落在**这块板所属的库**里（分组是库内资产、标签板按当前库查），
    /// 壳层需要拿到库根才能把剪贴板图片写对地方 —— 所以把这个只读入口暴露出来，
    /// 别让上层自己去 `libs.iter().find(...)`。
    pub fn lib_root(&self, id: i64) -> Result<String, String> {
        Ok(self.lib(id)?.root.clone())
    }

    /// 库的显示名 = 库根最后一段目录名。导出文件名要靠它区分不同库
    /// （`userdata-时间戳` 两个库导出来会同名，用户根本分不清哪份是哪份）。
    pub fn lib_label(&self, id: i64) -> Option<String> {
        self.libs
            .iter()
            .find(|l| l.id == id)
            .and_then(|l| Path::new(&l.root).file_name())
            .map(|n| n.to_string_lossy().to_string())
    }

    /* ------------------------------------------------------------ 库管理 */

    /// 登记一个库根（已有就返回原 id），并把连接打开。
    ///
    /// 0.3.9 起库的索引在 `<库根>/.AssetManager/lib.db`（见 `libhome`）：
    /// · 目录可写 → 用库内那份（跟着库走，换机器/重导都还在）；
    /// · 目录不可写（只读盘、网络盘、权限不足）→ 退回数据目录，**不让软件打不开**。
    pub fn ensure_lib(&mut self, root: &str) -> Result<i64, String> {
        let root = norm_keep_case(root);
        if let Some(l) = self.libs.iter().find(|l| norm_path(&l.root) == norm_path(&root)) {
            let id = l.id;
            /* 库已经开着也要对齐一次图标：用户可能刚把 desktop.ini 删了，
               或者这是"移除后又加回来"——这条早退路径以前什么都不做 */
            self.touch_lib_icon(&root);
            return Ok(id);
        }
        let existing = reg::libs(&self.reg)?
            .into_iter()
            .find(|r| norm_path(&r.root) == norm_path(&root));

        /* ① id：已登记就用它；没登记但库里留着 lib.json（以前导入过）
           就复用旧 id —— 快照里存的是"库 id + 库内 id"，换 id 等于全断。 */
        let id = match &existing {
            Some(row) => row.id,
            None => {
                let reusable = libhome::read_marker(&root)
                    .map(|m| m.id)
                    .filter(|id| *id > 0 && !reg::lib_ids(&self.reg).unwrap_or_default().contains(id));
                match reusable {
                    Some(old) => {
                        reg::add_lib_at(&self.reg, old, &root, "")?;
                        old
                    }
                    None => reg::add_lib(&self.reg, &root, "")?,
                }
            }
        };

        /* ② 文件位置 */
        let writable = libhome::probe_writable(&root);
        let path = if writable {
            libhome::db_for(&root)
        } else if let Some(row) = &existing {
            self.lib_path(row)
        } else {
            reg::lib_file(&self.data_dir, id)
        };

        /* ③ 库里还没有索引、但数据目录里有一份（老库没搬成功）→ 补搬一次 */
        if writable && !path.exists() {
            if let Some(row) = &existing {
                let legacy = self.lib_path(row);
                if legacy.exists() {
                    if let Err(e) = copy_db(&legacy, &path) {
                        eprintln!("把库文件搬进 .AssetManager 失败（继续用老位置）：{e}");
                    }
                }
            }
        }

        let conn = db::open(&path)?;
        let thumbs = thumb::ThumbStore::new(self.thumb_root_for(&root));
        self.libs.push(Lib { id, root: root.clone(), conn, thumbs });

        /* ④ 注册行写成绝对路径：相对路径一旦库搬家就指向不存在的文件 */
        reg::add_lib(&self.reg, &root, &path.to_string_lossy())?;
        if writable {
            let _ = libhome::write_marker(&root, id, db::now_ts(), env!("CARGO_PKG_VERSION"));
        }

        /* ⑤ 0.8：分类只有一份（`index.db` 的 `shelves`），库文件里不再有标签表，
              所以"把注册库的标签复制进这个库"这一步整段删掉了。 */
        /* 新库（或"移除后又加回来"的那个）：图标立刻生效 */
        self.touch_lib_icon(&root);
        Ok(id)
    }

    /// 给库根设文件夹图标（`desktop.ini` + `.AssetManager/folder.ico`）。
    ///
    /// **失败只记一行 stderr**：图标是装饰，只读盘 / 网络盘 / 权限不足时
    /// 绝不能因为这个让"加库"失败 —— 那才是真正会让用户丢数据的操作。
    fn touch_lib_icon(&self, root: &str) {
        if let crate::libicon::IconState::Failed(e) = crate::libicon::ensure(Path::new(root)) {
            eprintln!("[AssetManager] 库图标没设上（{root}）：{e}");
        }
    }

    pub fn lib_count(&self) -> Result<i64, String> {
        reg::lib_count(&self.reg)
    }

    pub fn lib_roots(&self) -> Result<Vec<String>, String> {
        reg::lib_roots(&self.reg)
    }

    /// 从素材库移除一个库根。
    ///
    /// **0.3.9 起只摘注册行，绝不动库里的 `.AssetManager`** ——
    /// 用户"移除后再导入回来"时数据必须还在（以前是把库文件挪进 `trash-libs/`，
    /// 重新导入等于建了个空库，标签评分全没，用户以为软件把数据弄丢了）。
    /// 仍然一个文件都不删：磁盘上的素材从来就不归我们管。
    pub fn remove_lib(&mut self, root: &str) -> Result<usize, String> {
        let Some(row) = reg::libs(&self.reg)?
            .into_iter()
            .find(|r| norm_path(&r.root) == norm_path(root))
        else {
            return Err("这个文件夹不在素材库里".into());
        };
        // 先数一下要清多少目录（界面要显示"清掉 N 个目录索引"）
        let n = self
            .libs
            .iter()
            .find(|l| l.id == row.id)
            .map(|l| db::dir_count(&l.conn).unwrap_or(0))
            .unwrap_or(0) as usize;

        // 先摘掉内存里的连接（文件被自己占着，后面就算要挪也挪不动）
        if let Some(pos) = self.libs.iter().position(|l| l.id == row.id) {
            self.libs.remove(pos);
        }
        if self.current == Some(row.id) {
            self.current = self.libs.first().map(|l| l.id);
        }

        let path = self.lib_path(&row);
        if !libhome::is_inside_home(&path) {
            /* 老库（元数据还在数据目录里）：按老规矩挪到 `trash-libs/` 留一手 */
            let keep = self.data_dir.join("trash-libs");
            let _ = std::fs::create_dir_all(&keep);
            for suffix in ["", "-wal", "-shm"] {
                let src = PathBuf::from(format!("{}{}", path.to_string_lossy(), suffix));
                if src.exists() {
                    let name = src
                        .file_name()
                        .map(|s| s.to_string_lossy().to_string())
                        .unwrap_or_default();
                    let dst = keep.join(format!("{}-{}", db::now_ts(), name));
                    let _ = std::fs::rename(&src, dst);
                }
            }
        }
        reg::remove_lib_row(&self.reg, &row.root)?;

        /* 顺手摘掉**我们设的**库文件夹图标（用户自己改过的 desktop.ini 一律不动）。
           失败只记一行：图标是装饰，不该让"移除库"失败。 */
        if let Err(e) = crate::libicon::remove(Path::new(&row.root)) {
            eprintln!("[AssetManager] 库图标没摘掉（{}）：{e}", row.root);
        }
        Ok(n)
    }

    /// 老版本的缩略图缓存统一放在 `<数据目录>/cache/thumbs`。
    /// 0.3.10 起每个库有自己的 `.AssetManager/thumbs`，这里按各库的 `thumb_lru`
    /// （"这个库用过哪些 key"）把文件分发过去。
    ///
    /// 同一个 key 可能被两个库同时引用（内容相同）—— 第一个库**搬**，后面的**复制**，
    /// 否则第二个库会找不到文件、白重建一次。
    fn migrate_thumbs_into_libs(&mut self) {
        /* 老池子的位置有两处可能：数据目录（≤0.3.10）和安装目录（缓存搬家之后）。 */
        let mut legacy_root = self.cache_dir.join("thumbs");
        if !legacy_root.is_dir() {
            legacy_root = self.data_dir.join("cache").join("thumbs");
        }
        if !legacy_root.is_dir() {
            return;
        }
        let legacy = thumb::ThumbStore::new(legacy_root.clone());
        /* 先快照出「每个库要哪些 key」，避免边遍历 self.libs 边借用 self */
        let plan: Vec<(i64, PathBuf, Vec<String>)> = self
            .libs
            .iter()
            .map(|l| {
                let keys: Vec<String> = db::thumb_lru_rows(&l.conn)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|(k, _, _)| k)
                    .collect();
                (l.id, l.thumbs.root.clone(), keys)
            })
            .collect();
        let homes: Vec<(i64, PathBuf)> = plan.iter().map(|(id, r, _)| (*id, r.clone())).collect();

        for (id, root, keys) in plan {
            if root == legacy_root || keys.is_empty() {
                continue; // 退回数据目录的库：本来就是同一个池子
            }
            let store = thumb::ThumbStore::new(root);
            for key in keys {
                let dst = store.file_for(&key);
                if dst.is_file() {
                    continue;
                }
                if let Some(p) = dst.parent() {
                    let _ = std::fs::create_dir_all(p);
                }
                /* 老池子里有就搬；已经被别的库搬走了，就从那个库复制一份 */
                let mut src = legacy.file_for(&key);
                if !src.is_file() {
                    let alt = src.with_extension("jpg");
                    if alt.is_file() {
                        src = alt;
                    } else if let Some((_, other)) = homes
                        .iter()
                        .find(|(oid, oroot)| *oid != id && *oroot != legacy_root && {
                            thumb::ThumbStore::new(oroot.clone()).file_for(&key).is_file()
                        })
                    {
                        src = thumb::ThumbStore::new(other.clone()).file_for(&key);
                    } else {
                        continue;
                    }
                }
                if std::fs::rename(&src, &dst).is_err() {
                    let _ = std::fs::copy(&src, &dst);
                }
            }
        }
    }


    /// 把所有还住在数据目录里的老库，搬进各自库根的 `.AssetManager/lib.db`。
    ///
    /// 每一步都可失败可跳过：盘没挂上、目录只读、复制出错 —— 都只记一行日志，
    /// **绝不因此让软件打不开**。搬成功后老文件挪进 `trash-libs/` 留证（不删）。
    fn migrate_libs_into_home(&mut self) {
        let rows = match reg::libs(&self.reg) {
            Ok(r) => r,
            Err(_) => return,
        };
        for row in rows {
            let src = self.lib_path(&row);
            if !src.exists() || libhome::is_inside_home(&src) {
                continue; // 已经在库里了 / 本来就没有文件
            }
            if !Path::new(&row.root).is_dir() || !libhome::probe_writable(&row.root) {
                continue; // 盘没挂上 / 只读：下次启动再试
            }
            let dst = libhome::db_for(&row.root);
            if !dst.exists() {
                if let Err(e) = copy_db(&src, &dst) {
                    eprintln!("库 {src:?} 搬进 .AssetManager 失败（先用老位置）：{e}");
                    continue;
                }
                /* 校验：新文件能打开、目录数一致。宁可多读一次，也不要搬出个半截库 */
                let ok = match (db::open(&dst), db::open_raw(&src)) {
                    (Ok(a), Ok(b)) => {
                        db::dir_count(&a).unwrap_or(-1) == db::dir_count(&b).unwrap_or(-2)
                    }
                    _ => false,
                };
                if !ok {
                    eprintln!("库 {src:?} 复制后校验不通过，保留老位置不动");
                    let _ = std::fs::remove_file(&dst);
                    continue;
                }
            }
            let _ = libhome::write_marker(&row.root, row.id, db::now_ts(), env!("CARGO_PKG_VERSION"));
            let _ = reg::add_lib(&self.reg, &row.root, &dst.to_string_lossy());
            /* 老文件留证：不删。用户装回旧版本时还能看到数据 */
            let keep = self.data_dir.join("trash-libs");
            let _ = std::fs::create_dir_all(&keep);
            for suffix in ["", "-wal", "-shm"] {
                let f = PathBuf::from(format!("{}{}", src.to_string_lossy(), suffix));
                if f.exists() {
                    let name = f
                        .file_name()
                        .map(|s| s.to_string_lossy().to_string())
                        .unwrap_or_default();
                    let _ = std::fs::rename(&f, keep.join(format!("moved-{}-{}", db::now_ts(), name)));
                }
            }
        }
    }

    /* ---------------------------------------------------------------- 扫描 */

    pub fn scan<F>(&mut self, root: &str, mut cb: F) -> Result<model::ScanStats, String>
    where
        F: FnMut(&model::ScanProgress),
    {
        let cancel = AtomicBool::new(false);
        self.scan_cancelable(root, &cancel, |p| cb(p))
    }

    /// 可取消的扫描（界面上的「取消」按钮走这条）。
    pub fn scan_cancelable<F>(
        &mut self,
        root: &str,
        cancel: &AtomicBool,
        mut cb: F,
    ) -> Result<model::ScanStats, String>
    where
        F: FnMut(&model::ScanProgress),
    {
        let id = self.ensure_lib(root)?;
        let opts = scan::ScanOptions::default();
        let lib = self.lib_mut(id)?;
        scan::scan_root(&mut lib.conn, root, &opts, cancel, |p| cb(p))
    }

    /// 启动增量扫描（T06）：只 stat 库内记过的目录，mtime 变了才重扫那一个目录，
    /// 目录没了就把行删掉。**不递归、不全量**，所以百万库也能在启动几秒内跑完一轮。
    pub fn incremental<F>(
        &mut self,
        cancel: &AtomicBool,
        limit: i64,
        mut cb: F,
    ) -> Result<model::ScanStats, String>
    where
        F: FnMut(&model::ScanProgress),
    {
        let t0 = std::time::Instant::now();
        let mut stats = model::ScanStats::default();
        // 每个库分一份配额：3 个库各 4000 目录，不要出现"A 库把预算吃光、B 库永远不检查"
        let per = (limit / self.libs.len().max(1) as i64).max(200);
        let ids: Vec<i64> = self.libs.iter().map(|l| l.id).collect();
        for id in ids {
            self.incremental_one_lib(id, cancel, per, &mut stats, false, &mut |_, _, p| cb(p))?;
        }
        stats.elapsed_ms = t0.elapsed().as_millis();
        cb(&model::ScanProgress {
            dirs: stats.dirs,
            files: stats.files,
            current: String::new(),
            done: true,
        });
        Ok(stats)
    }

    /// 单库增量扫描（启动编排用）：与 `incremental` 同一套逻辑，只扫指定的库。
    ///
    /// 与 `incremental` 的唯一区别是**回调带分母**：`cb(已检查目录数, 本轮待检查目录数, 进度)`。
    /// 启动页要拿这个分母画确定进度条（`incremental` 的对外回调节奏保持原样：
    /// 只在真的重扫了目录时回调，避免改变既有调用方的行为）。
    pub fn incremental_one<F>(
        &mut self,
        lib_id: i64,
        cancel: &AtomicBool,
        limit: i64,
        mut cb: F,
    ) -> Result<model::ScanStats, String>
    where
        F: FnMut(i64, i64, &model::ScanProgress),
    {
        let t0 = std::time::Instant::now();
        let mut stats = model::ScanStats::default();
        let (checked, planned) = self.incremental_one_lib(
            lib_id,
            cancel,
            limit.max(1),
            &mut stats,
            true,
            &mut cb,
        )?;
        stats.elapsed_ms = t0.elapsed().as_millis();
        cb(
            checked,
            planned,
            &model::ScanProgress {
                dirs: stats.dirs,
                files: stats.files,
                current: String::new(),
                done: true,
            },
        );
        Ok(stats)
    }

    /// `incremental` / `incremental_one` 共用的单库循环：按 lib_id 找库、`dirs_to_check`
    /// 拿候选目录、mtime 比对、只重扫变了的。返回 `(已检查目录数, 本轮候选目录数)`。
    ///
    /// `report_all = false` 时只在 `scan_one_dir` 成功后回调（旧 `incremental` 的节奏）；
    /// `true` 时每检查一个目录都回调一次（启动页的进度条需要连续分母）。
    fn incremental_one_lib<F>(
        &mut self,
        lib_id: i64,
        cancel: &AtomicBool,
        quota: i64,
        stats: &mut model::ScanStats,
        report_all: bool,
        cb: &mut F,
    ) -> Result<(i64, i64), String>
    where
        F: FnMut(i64, i64, &model::ScanProgress),
    {
        let lib = self
            .libs
            .iter_mut()
            .find(|l| l.id == lib_id)
            .ok_or_else(|| format!("库 {lib_id} 不在已打开的列表里"))?;
        let list = db::dirs_to_check(&lib.conn, quota)?;
        let planned = list.len() as i64;
        let mut checked = 0i64;
        for (id, path, old_mtime) in list {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            checked += 1;
            let p = Path::new(&path);
            if !p.is_dir() {
                if db::remove_dir_if_leaf(&lib.conn, id).unwrap_or(false) {
                    stats.removed_dirs += 1;
                }
                if report_all {
                    cb(
                        checked,
                        planned,
                        &model::ScanProgress {
                            dirs: stats.dirs,
                            files: stats.files,
                            current: path.clone(),
                            done: false,
                        },
                    );
                }
                continue;
            }
            let now = watch::dir_mtime(p);
            if now == old_mtime && old_mtime != 0 {
                if report_all {
                    cb(
                        checked,
                        planned,
                        &model::ScanProgress {
                            dirs: stats.dirs,
                            files: stats.files,
                            current: path.clone(),
                            done: false,
                        },
                    );
                }
                continue;
            }
            match scan::scan_one_dir(&mut lib.conn, &path) {
                Ok(st) => {
                    stats.dirs += 1;
                    stats.files += st.files;
                    cb(
                        checked,
                        planned,
                        &model::ScanProgress {
                            dirs: stats.dirs,
                            files: stats.files,
                            current: path.clone(),
                            done: false,
                        },
                    );
                }
                Err(_) => {
                    stats.errors += 1;
                    if report_all {
                        cb(
                            checked,
                            planned,
                            &model::ScanProgress {
                                dirs: stats.dirs,
                                files: stats.files,
                                current: path.clone(),
                                done: false,
                            },
                        );
                    }
                }
            }
        }
        Ok((checked, planned))
    }

    /// 重建索引（T13）：清掉 assets/dirs（**库根保留**），再把每个库根全量重扫一遍。
    ///
    /// 拆库之后可以只重建一个库（`only`），这在"某个库的索引跟磁盘对不上"时很有用：
    /// 3 个库全量重扫是 3 倍的等待，而用户往往只有一个库出问题。
    pub fn rebuild<F>(
        &mut self,
        cancel: &AtomicBool,
        only: Option<i64>,
        mut cb: F,
    ) -> Result<model::ScanStats, String>
    where
        F: FnMut(&model::ScanProgress),
    {
        let t0 = std::time::Instant::now();
        let mut total = model::ScanStats::default();
        let targets: Vec<(i64, String)> = self
            .libs
            .iter()
            .filter(|l| only.map(|o| o == l.id).unwrap_or(true))
            .map(|l| (l.id, l.root.clone()))
            .collect();
        let opts = scan::ScanOptions::default();
        for (id, root) in targets {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            let Ok(lib) = self.lib_mut(id) else { continue };
            db::reset_index(&lib.conn)?;
            match scan::scan_root(&mut lib.conn, &root, &opts, cancel, |p| cb(p)) {
                Ok(s) => {
                    total.dirs += s.dirs;
                    total.files += s.files;
                    total.images += s.images;
                    total.with_dims += s.with_dims;
                    total.errors += s.errors;
                    total.skipped += s.skipped;
                }
                Err(e) => {
                    total.errors += 1;
                    eprintln!("重建索引时扫 {} 失败：{}", root, e);
                }
            }
        }
        total.elapsed_ms = t0.elapsed().as_millis();
        cb(&model::ScanProgress {
            dirs: total.dirs,
            files: total.files,
            current: String::new(),
            done: true,
        });
        Ok(total)
    }

    /* ---------------------------------------------------------------- 列表 */

    pub fn list(&self, q: &model::AssetQuery) -> Result<Vec<model::Asset>, String> {
        let mut q = q.clone();
        /* 0.8：**这一层不再认识"标签 / 分组 / 快照"**。那三样现在都是 `index.db` 里的
           `shelves`（同一个模型、同一个解析函数），点开分类要么走
           `am_shelf_items_page`（分页 + 占位），要么先由 `shelf_resolve::resolve_query`
           把成员 gid 取出来再交到 `App::list_gids` —— 一条路，不是三条。所以这里不会再
           "按库把标签名换成 tag_id"，也不可能出现"同名标签跨库合并"那种分支。

           仍然保留两个"后端填的"字段：
           - `ids`：这一页只许出现这些库内 id（跨库成员集合按库拆出来的）；
           - `libs`：这次允许扫哪些库。空数组 = 一个都不查（不许退化成全库）。 */
        if q.ids.is_some() {
            // 指定了成员集合 = 换一个视图看东西，目录不再参与查询
            q.dir_id = None;
        }
        /* AM-0015：**内置自动标签是跨库的**（侧栏那个数字就是各库相加）。
           点它筛选时必须扫全部库 —— 只查当前库会出现"侧栏写 30 张、点进去 12 张"。
           目录条件同时作废（与 `ids` 同理：自动标签不是"某个文件夹里"的东西）。
           注意：前端**不**传 `libs`，这里的"全部库"由 `self.libs` 现算，
           所以不会把"空数组 = 一个库都不查"那条语义弄坏。 */
        let auto_tag = q
            .auto_tag
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        if auto_tag.is_some() {
            q.dir_id = None;
        }
        let allowed_libs: Option<Vec<i64>> = match q.libs.take() {
            Some(v) => Some(v),
            None if auto_tag.is_some() => Some(self.libs.iter().map(|l| l.id).collect()),
            None => None,
        };

        if let Some(g) = q.dir_id {
            let (lib_id, local) = ungid(g);
            let l = self.lib(lib_id)?;
            let mut q2 = q.clone();
            q2.dir_id = Some(local);
            if let Some((k, id)) = q2.cursor {
                q2.cursor = Some((k, ungid(id).1));
            }
            let mut rows = db::list_assets(&l.conn, &q2)?;
            for a in &mut rows {
                a.id = gid(lib_id, a.id);
                a.dir_id = gid(lib_id, a.dir_id);
            }
            return Ok(rows);
        }

        /* 合并分页的扫描范围：
           - 给了 `libs` → 严格按它过滤（跨库成员集合的归属库）；
           - 否则只查**当前库**（0.4.5 owner："普通浏览全部都要隔离"）；
           - 没有当前库（启动瞬间还没对齐）才退回全部库，避免列表空白。 */
        let targets: Vec<&Lib> = match &allowed_libs {
            Some(ids) => self.libs.iter().filter(|l| ids.contains(&l.id)).collect(),
            None => match self.current {
                Some(id) => self.libs.iter().filter(|l| l.id == id).collect(),
                None => self.libs.iter().collect(),
            },
        };
        self.list_merged(&q, &targets, None)
    }

    /// 跨库合并分页（N ≤ 3）：主列表 / 成员型分类 / 规则型分类共用的**唯一**一份实现。
    ///
    /// 做法：每个库各取一页（同一套排序、同一个游标），再在内存里归并取前 limit 条。
    /// 正确性靠一条性质：**整张表排好序的前 K 条，一定落在各库各自的前 K 条里**。
    /// 游标的处理是这里唯一需要动脑的地方 —— 见下面三段注释。
    ///
    /// `restrict` 决定成员限制来源（普通列表 = None）。三路的游标调整 / 排序比较逐字一致，
    /// 分类视图的筛选排序因此与主列表不可能分叉（AM-0031）。
    fn list_merged(
        &self,
        q: &model::AssetQuery,
        targets: &[&Lib],
        restrict: Option<ListRestrict<'_>>,
    ) -> Result<Vec<model::Asset>, String> {
        let limit = q.limit.unwrap_or(200).clamp(1, 1000);
        let sort = q.sort.clone().unwrap_or_else(|| "mtime_desc".into());
        let cursor = q.cursor;
        let (ck, cg) = match cursor {
            Some((k, g)) => (k, g),
            None => (0, 0),
        };
        let cursor_lib = lib_of(cg);
        // name_asc 的游标第一维是"上一页最后一行的名字"，得去它所在的库里查一次
        let name_cursor: Option<(String, i64)> = if sort == "name_asc" && cursor.is_some() {
            let (cl, local) = ungid(cg);
            match self.lib(cl) {
                Ok(l) => db::name_of(&l.conn, local)?.map(|n| (n, local)),
                Err(_) => None,
            }
        } else {
            None
        };

        let mut all: Vec<model::Asset> = Vec::new();
        for l in targets {
            let mut q2 = q.clone();
            q2.dir_id = None;
            q2.limit = Some(limit);
            q2.cursor = None;
            q2.name_cursor = None;
            if cursor.is_some() {
                if sort == "name_asc" {
                    if let Some((name, local)) = &name_cursor {
                        /* 升序 + (name, id) 游标。库号小的库，同名的行排在游标行**之前**，
                           要让它们"从名字之后开始"，把局部 id 顶到 i64::MAX；
                           库号大的库同名行排在游标行**之后**，用 -1 把同名的也带上。 */
                        let adj = if l.id < cursor_lib {
                            i64::MAX
                        } else if l.id > cursor_lib {
                            -1
                        } else {
                            *local
                        };
                        q2.name_cursor = Some((name.clone(), adj));
                    }
                } else {
                    // 降序：库号小的同值行排在后面 → 全带上（id 顶满）；
                    // 库号大的排在前面 → 同值行一条都不该取（id 取 0 即可，因为 id>0）
                    let adj = if l.id < cursor_lib {
                        i64::MAX
                    } else if l.id > cursor_lib {
                        0
                    } else {
                        ungid(cg).1
                    };
                    q2.cursor = Some((ck, adj));
                }
            }
            let rows = match &restrict {
                None => db::list_assets(&l.conn, &q2)?,
                Some(ListRestrict::Rule(rule)) => {
                    q2.ids = None;
                    db::list_assets_rule(&l.conn, &q2, rule)?
                }
                Some(ListRestrict::Gids(map)) => {
                    q2.ids = None;
                    let Some(locals) = map.get(&l.id) else {
                        continue;
                    };
                    if locals.is_empty() {
                        continue;
                    }
                    if locals.len() >= paging::INLINE_IN_LIMIT {
                        paging::fill_temp_ids(&l.conn, locals)?;
                        db::list_assets_temp(&l.conn, &q2, None)?
                    } else {
                        q2.ids = Some(locals.clone());
                        db::list_assets(&l.conn, &q2)?
                    }
                }
            };
            for mut a in rows {
                a.id = gid(l.id, a.id);
                a.dir_id = gid(l.id, a.dir_id);
                all.push(a);
            }
        }
        all.sort_by(|a, b| cmp_assets(a, b, &sort));
        all.truncate(limit as usize);
        Ok(all)
    }

    /// 成员型分类（分组 / 快照 / 标签）内按筛选与排序取一页（AM-0031）。
    ///
    /// 为什么不让命令层拼：成员集合在 `index.db`、素材在各 `lib.db`，跨文件 JOIN 做不到；
    /// 把 gid 拆库后每库一条 SQL 是 `shelf_resolve` 早就定下的路。这里只负责把成员 gid
    /// 当成 id 限制交给 `list_merged` —— 筛选 / 排序 / 跨库游标与主列表**同一套**。
    pub fn list_gids(
        &self,
        gids: &[i64],
        q: &model::AssetQuery,
    ) -> Result<Vec<model::Asset>, String> {
        let mut q = q.clone();
        q.dir_id = None;
        q.auto_tag = None;
        q.ids = None;
        q.libs = None;
        let mut map: HashMap<i64, Vec<i64>> = HashMap::new();
        for (lib_id, locals) in ids::group_by_lib(gids) {
            map.insert(lib_id, locals);
        }
        let targets: Vec<&Lib> = self.libs.iter().filter(|l| map.contains_key(&l.id)).collect();
        self.list_merged(&q, &targets, Some(ListRestrict::Gids(&map)))
    }

    /// 成员型分类筛选后的命中总数（与 `list_gids` 同一 WHERE 口径，不带游标/排序）。
    pub fn count_gids(&self, gids: &[i64], q: &model::AssetQuery) -> Result<i64, String> {
        let mut q = q.clone();
        q.dir_id = None;
        q.auto_tag = None;
        q.ids = None;
        q.libs = None;
        q.cursor = None;
        q.name_cursor = None;
        let mut n = 0i64;
        for (lib_id, locals) in ids::group_by_lib(gids) {
            let Some(l) = self.libs.iter().find(|l| l.id == lib_id) else {
                continue;
            };
            if locals.is_empty() {
                continue;
            }
            if locals.len() >= paging::INLINE_IN_LIMIT {
                paging::fill_temp_ids(&l.conn, &locals)?;
                n += db::count_assets_ex(&l.conn, &q, None, true)?;
            } else {
                q.ids = Some(locals);
                n += db::count_assets_ex(&l.conn, &q, None, false)?;
            }
        }
        Ok(n)
    }

    /// 规则型分类（kind='rule'）内按筛选与排序取一页（AM-0031）。
    /// 规则条件只由 `push_rule_conditions` 生成，叠加在 `list_merged` 的同一套筛选/排序上。
    pub fn list_rule(
        &self,
        rule: &crate::reg::AutoRule,
        q: &model::AssetQuery,
    ) -> Result<Vec<model::Asset>, String> {
        let mut q = q.clone();
        q.dir_id = None;
        q.auto_tag = None;
        q.ids = None;
        q.libs = None;
        let targets: Vec<&Lib> = self.libs.iter().collect();
        self.list_merged(&q, &targets, Some(ListRestrict::Rule(rule)))
    }

    /// 规则型分类筛选后的命中总数（与 `list_rule` 同一 WHERE 口径）。
    pub fn count_rule_q(
        &self,
        rule: &crate::reg::AutoRule,
        q: &model::AssetQuery,
    ) -> Result<i64, String> {
        let mut q = q.clone();
        q.dir_id = None;
        q.auto_tag = None;
        q.ids = None;
        q.libs = None;
        q.cursor = None;
        q.name_cursor = None;
        let mut n = 0i64;
        for l in &self.libs {
            n += db::count_assets_ex(&l.conn, &q, Some(rule), false)?;
        }
        Ok(n)
    }

    pub fn tree(&self, parent: Option<i64>) -> Result<Vec<model::DirNode>, String> {
        let mut out = Vec::new();
        match parent {
            None => {
                for l in &self.libs {
                    for mut n in db::dir_children(&l.conn, None)? {
                        n.id = gid(l.id, n.id);
                        n.parent_id = None;
                        out.push(n);
                    }
                }
                // 库本身按名字排（与目录树一致），库多时顺序稳定
                out.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
            }
            Some(g) => {
                let (lib_id, local) = ungid(g);
                let l = self.lib(lib_id)?;
                for mut n in db::dir_children(&l.conn, Some(local))? {
                    n.id = gid(lib_id, n.id);
                    n.parent_id = Some(g);
                    out.push(n);
                }
            }
        }
        Ok(out)
    }

    pub fn roots(&self) -> Result<Vec<model::DirNode>, String> {
        self.tree(None)
    }

    /// 内置自动标签 + 使用数（AM-0015）：**所有库按名字合并**（计数相加）。
    ///
    /// 为什么必须跨库：自动标签是从素材列实时聚合出来的，点开某个自动标签同样跨库查
    /// （见 `App::list` 里 `auto_tag` 那一段），计数不跟着合并就会出现
    /// 「侧栏写 12 张、点进去 3 张」。
    ///
    /// 为什么只做聚合、不逐素材 `derive`：百万级库逐行推导要几秒；`db::auto_tag_counts`
    /// 是一条 SQL 多列 `SUM(CASE)`，档位表与 `autotag::derive` 共用同一份。
    /// **不写库**：内置自动标签不是 `shelves` 行，也不写 `asset_tags`。
    pub fn auto_tags(&self) -> Result<Vec<model::TagCount>, String> {
        let mut out: Vec<model::TagCount> = Vec::new();
        let mut at: HashMap<String, usize> = HashMap::new();
        for l in &self.libs {
            for t in db::auto_tag_counts(&l.conn)? {
                match at.get(&t.name).copied() {
                    Some(i) => out[i].count += t.count,
                    None => {
                        at.insert(t.name.clone(), out.len());
                        out.push(t);
                    }
                }
            }
        }
        /* 合并之后计数变了 → 必须按**同一个口径**重排（各库内部排好的顺序不再成立） */
        db::sort_auto_tag_counts(&mut out);
        Ok(out)
    }

    /// 按**全局目录 id** 取一个目录节点（AM-0017）。行不在了 → `Ok(None)`。
    ///
    /// 前端在外部删除之后要问一句「我选中的那个目录还在不在」，不在了就回退到
    /// 父目录 / 库根。`id` 与 `parent_id` 都要换成全局 id —— 直接返回库内 id
    /// 会让前端拿着它去调 `children()`，那会查错库。
    pub fn dir_node(&self, g: i64) -> Result<Option<model::DirNode>, String> {
        let (lib_id, local) = ungid(g);
        let l = self.lib(lib_id)?;
        let mut n = match db::dir_node(&l.conn, local)? {
            Some(n) => n,
            None => return Ok(None),
        };
        n.id = gid(lib_id, n.id);
        n.parent_id = n.parent_id.map(|p| gid(lib_id, p));
        Ok(Some(n))
    }

    /// 外部文件系统变更之后的**目录级**索引对账（AM-0017）。只动传进来的这些目录，
    /// **不递归全库、不全量重扫** —— 事件里来的就是"变化所在的那一层"。
    ///
    /// 每个变化目录 `D` 按三件事处理：
    /// 1. `D` 自己没了（外部删了它）→ 把 `D` 的整棵子树从索引里删掉。
    ///    例外：**库根本身**没了（拔盘 / 用户把库文件夹改名）→ 只跳过，不清索引 ——
    ///    那是"暂时看不见"，和 `incremental` 对消失目录的口径一致（根不动）。
    /// 2. `D` 还在 → 先**对账它的子目录行**：DB 里有、磁盘上没了 → 删子树（这就是
    ///    "外部删文件夹"真正生效的那一步，事件到的是父目录，被删的那个已经不在磁盘上了）；
    ///    磁盘上有、DB 里没有 → 补一行（外部新建文件夹）。
    /// 3. 再 `scan_one_dir(D)` 对账**文件**（外部新建/删除文件，老 T06 的活）。
    ///
    /// 顺序不能反：先对账子目录再扫文件，`sync_dir` 里那次 `child_cnt` 重算 / `recalc_dir_chain`
    /// 才能把"子目录少了一个"的计数一并改对。
    pub fn sync_fs_dirs(&mut self, dirs: &[String]) -> Result<FsSync, String> {
        let mut out = FsSync::default();
        /* 去重 + **短的在前**：外部一次删/建一整棵子树时事件会连发好几个路径，
           先处理父目录再处理子目录 —— "新目录要挂在已经存在的父行下面"这条才不会翻车。 */
        let mut list: Vec<String> = Vec::new();
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        for d in dirs {
            if d.trim().is_empty() {
                continue;
            }
            let p = norm_keep_case(d);
            if p.is_empty() || !seen.insert(p.to_lowercase()) {
                continue;
            }
            list.push(p);
        }
        list.sort_by_key(|p| p.len());

        /* AM-0025 F1：把每个报上来的那一层的**父层**也纳入本次对账。
           为什么必须这样：`watch.rs` 报上来的是"事件路径所在的目录"——删非空目录时
           它可能是被删目录里的子项（路径 `…\A\B\f`）→ 映射成 `B`；等这一批 flush 时
           `B` 的行可能已经没了（`dir_id_by_path` / `find_dir_id_norm` 都查不到）→
           旧代码在这里 `continue`，于是**父层 `A` 的 `dir_children` 永远没人对账**，
           侧栏那条"磁盘上已经不在"的子目录行就一直留着（owner 2026-12-17 截图 2）。
           多对账一层不会误伤：本函数对每一层只做「它自己的子目录行 + 这一层的文件」，
           幂等；库根例外（`is_root`）对扩展出来的父层同样生效（AC-25-12）。 */
        let mut expanded: Vec<String> = list.clone();
        for p in &list {
            if let Some(parent) = Path::new(p).parent().and_then(|x| x.to_str()) {
                let q = norm_keep_case(parent);
                if !q.is_empty() && !expanded.iter().any(|x| x.eq_ignore_ascii_case(&q)) {
                    expanded.push(q);
                }
            }
        }
        expanded.sort_by_key(|p| p.len());

        for path in expanded {
            /* `FsSync.dirs/files` 只统计**报上来的那些层**（调用方/日志的口径）：
               扩展出来的父层只是安全对账，不该把"对账了几层"翻倍。 */
            let reported = list.iter().any(|x| x.eq_ignore_ascii_case(&path));
            let Some(lib_id) = self.lib_for_path(&path) else { continue };
            /* 库根没了：跳过（见方法注释第 1 条的例外） */
            let is_root = self
                .libs
                .iter()
                .any(|l| l.id == lib_id && norm_path(&l.root) == norm_path(&path));

            if !Path::new(&path).is_dir() {
                if is_root {
                    continue;
                }
                let Ok(l) = self.lib_mut(lib_id) else { continue };
                let id = match db::dir_id_by_path(&l.conn, &path)? {
                    Some(v) => Some(v),
                    None => db::find_dir_id_norm(&l.conn, &path)?,
                };
                let Some(id) = id else { continue };
                let parent: Option<i64> = l
                    .conn
                    .query_row("SELECT parent_id FROM dirs WHERE id=?1", [id], |r| r.get(0))
                    .ok()
                    .flatten();
                out.removed_assets += db::purge_subtree_by_id(&l.conn, id)?;
                out.removed_dirs += 1;
                if let Some(pid) = parent {
                    let _ = db::recalc_dir_chain(&l.conn, pid);
                }
                continue;
            }

            let Ok(l) = self.lib_mut(lib_id) else { continue };
            /* ① 这个目录自己有行吗？外部**新建**的目录还没有 —— 得由我们按父目录补一行：
                  `scan_one_dir` 自己 upsert 时 parent 传的是 `None`，新行会变成"库根"，
                  侧栏里凭空多出一个素材库（真会看见）。 */
            let did = match db::dir_id_by_path(&l.conn, &path)? {
                Some(v) => Some(v),
                None => db::find_dir_id_norm(&l.conn, &path)?,
            };
            let did = match did {
                Some(v) => v,
                None => {
                    let Some(pp) = Path::new(&path).parent().map(|x| x.to_string_lossy().to_string())
                    else {
                        continue;
                    };
                    let pid = match db::dir_id_by_path(&l.conn, &pp)? {
                        Some(v) => Some(v),
                        None => db::find_dir_id_norm(&l.conn, &pp)?,
                    };
                    /* 父行也没有 → 这次不猜（父目录自己那条事件会把它补上） */
                    let Some(pid) = pid else { continue };
                    db::upsert_dir(&l.conn, &path, Some(pid), watch::dir_mtime(Path::new(&path)))?
                }
            };

            /* ② 子目录行对账 */
            let kids = db::dir_children(&l.conn, Some(did))?;
            let mut known: std::collections::HashSet<String> = std::collections::HashSet::new();
            /* 这一层的子目录行动过没有（删了子树 / 补了新行）—— 动过就必须显式重算计数链，
               不能指望下面 `scan_one_dir → sync_dir` 那条触发条件（见下方注释，P17-DEF-1）。 */
            let mut dir_rows_changed = false;
            for k in &kids {
                known.insert(norm_path(&k.path));
                if !Path::new(&k.path).is_dir() {
                    out.removed_assets += db::purge_subtree_by_id(&l.conn, k.id)?;
                    out.removed_dirs += 1;
                    dir_rows_changed = true;
                }
            }
            if let Ok(rd) = std::fs::read_dir(Path::new(&path)) {
                for ent in rd.flatten() {
                    let Ok(meta) = ent.metadata() else { continue };
                    if !meta.is_dir() {
                        continue;
                    }
                    let cp = ent.path();
                    if scan::skip_subdir(&cp, &meta) {
                        continue;
                    }
                    let cs = cp.to_string_lossy().to_string();
                    if known.contains(&norm_path(&cs)) {
                        continue;
                    }
                    let dm = meta
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| d.as_secs() as i64)
                        .unwrap_or(0);
                    if db::upsert_dir(&l.conn, &cs, Some(did), dm).is_ok() {
                        out.new_dirs += 1;
                        dir_rows_changed = true;
                    }
                }
            }
            /* P17-DEF-1（QA 复验抓到）：子目录行被删/被补之后**必须在这里显式重算**。
               `purge_subtree_by_id` / `upsert_dir` 只动 `dirs` 行，不碰父目录的
               `cnt_all` / `child_cnt`；而 `sync_dir` 里那次 recalc 的触发条件是
               「本层文件有增删 或 `old_child_cnt != new_child_cnt`」——
               删掉最后一个子目录时旧 `child_cnt` 恰好就是 0（扫描时 sync_dir 先算数、
               后插子行，这一列本来就是旧的）→ 0 == 0 → 整条链再也不重算，
               侧栏就一直显示删之前那个偏大的数。
               这里不看任何触发条件，行动过就无条件顺着父链重算到根（`recalc_dir_chain`
               现在连 `child_cnt` 一起更新）。同一个目录删多个子目录：循环外只调这一次。 */
            if dir_rows_changed {
                let _ = db::recalc_dir_chain(&l.conn, did);
            }

            /* ③ 这一层的**文件**对账（外部新建/删除文件） */
            match scan::scan_one_dir(&mut l.conn, &path) {
                Ok(st) => {
                    if reported {
                        out.dirs += 1;
                        out.files += st.files as usize;
                    }
                }
                Err(_) => {
                    /* 读不动这一层（权限 / 刚被删）：计数链还是要跟上，别让侧栏数字卡在旧值 */
                    let _ = db::recalc_dir_chain(&l.conn, did);
                }
            }
        }
        Ok(out)
    }

    /// 删除一个**子文件夹**（AM-0025）：整个文件夹（含内容）→ Windows 回收站，**成功后**摘索引。
    ///
    /// 为什么不用应用内回收站（`trash::put`）：那条是"删除素材"用的、软件内可还原；
    /// owner 2026-12-17 的口径是「整夹进系统回收站 + 从索引摘掉」→ 软件内**不可撤销**
    /// （不写 `ops`、不进主窗撤销栈）。
    ///
    /// 顺序（硬约束）：① 校验（失败关闭，不触盘）→ ② `trash::delete` → ③ 成功之后才
    /// `purge_subtree_by_id` + `recalc_dir_chain(parent)`。② 失败 → 立即 `Err`，索引不动。
    /// 副作用：真实移动磁盘上的目录到系统回收站 + 删索引行；失败不改库。
    pub fn delete_dir(&mut self, path: &str) -> Result<DirDelete, String> {
        /* ① 越界一律拒绝（AC-25-7） */
        if path.split(['/', '\\']).any(|s| s == "..") {
            return Err("拒绝删除文件夹：路径非法".to_string());
        }
        let p = norm_keep_case(path);
        if p.is_empty() {
            return Err("拒绝删除文件夹：路径为空".to_string());
        }
        let Some(lib_id) = self.lib_for_path(&p) else {
            return Err(format!("拒绝删除文件夹：不属于任何素材库：{path}"));
        };
        /* 库根（含内置库根）永不删：先算 is_root 再借 lib_mut（借用冲突） */
        let np = norm_path(&p);
        let is_root = self
            .libs
            .iter()
            .any(|l| l.id == lib_id && norm_path(&l.root) == np)
            || self.builtin_roots.iter().any(|r| norm_path(r) == np);
        if is_root {
            return Err("拒绝删除文件夹：不能删除素材库根目录（请用「从素材库移除」）".to_string());
        }
        let l = self.lib_mut(lib_id)?;
        let id = match db::dir_id_by_path(&l.conn, &p)? {
            Some(v) => Some(v),
            None => db::find_dir_id_norm(&l.conn, &p)?,
        };
        let on_disk = Path::new(&p).is_dir();
        let name = Path::new(&p)
            .file_name()
            .map(|x| x.to_string_lossy().to_string())
            .unwrap_or_else(|| p.clone());

        if !on_disk {
            /* 已经不在盘上（陈旧行）→ 只摘索引，不算失败（AC-25-5）；
               索引里也没有 → 那它连目录都不是 → 拒绝 */
            let Some(id) = id else {
                return Err(format!("拒绝删除文件夹：不是目录：{path}"));
            };
            let parent = dir_parent(&l.conn, id);
            db::purge_subtree_by_id(&l.conn, id)?;
            if let Some(pid) = parent {
                let _ = db::recalc_dir_chain(&l.conn, pid);
            }
            return Ok(DirDelete::Gone { name });
        }

        /* ② 送 Windows 回收站（系统 API、普通权限；失败关闭）。
           注意写法：本文件自己有一个 `pub mod trash`（应用内回收站），
           裸写 `trash::delete` 会解析到那个模块 —— 必须 `::trash` 才是系统回收站的 crate。 */
        ::trash::delete(Path::new(&p)).map_err(|e| {
            let s = e.to_string();
            let low = s.to_lowercase();
            if low.contains("80070005") || low.contains("denied") || low.contains("拒绝") {
                "删除文件夹失败：权限不足（里面可能有文件被别的程序占用，或没有删除权限）".to_string()
            } else if low.contains("80070020") || low.contains("80070021") || low.contains("sharing") {
                "删除文件夹失败：里面正有文件被别的程序占用".to_string()
            } else {
                format!("删除文件夹失败：系统回收站拒绝了这次删除：{s}")
            }
        })?;

        /* ③ 成功之后才摘索引 + 重算父链（此刻目录已经不在盘上了） */
        if let Some(id) = id {
            let parent = dir_parent(&l.conn, id);
            db::purge_subtree_by_id(&l.conn, id)?;
            if let Some(pid) = parent {
                let _ = db::recalc_dir_chain(&l.conn, pid);
            }
        }
        Ok(DirDelete::Deleted { name })
    }

    /// 把**刚建出来的空目录**写进索引，返回它的目录 id。
    ///
    /// 为什么必须单独写一行：`scan_one_dir(parent)` 只索引**文件**，空目录在磁盘上
    /// 存在但 `dirs` 表里没有行 —— `children(parent)` 自然查不到，用户看到的就是
    /// "在软件里新建了文件夹，软件里却看不见"（owner 2026-11-19 报的）。
    ///
    /// 失败不影响磁盘上的目录（调用方已建好），只是这一层看不到 —— 所以调用点
    /// 可以只记日志，不必把整个动作判失败。
    pub fn index_new_dir(&mut self, path: &str, parent: &str) -> Result<i64, String> {
        let lib_id = self
            .lib_for_path(path)
            .ok_or_else(|| format!("这个目录不在任何素材库里：{path}"))?;
        let mtime = std::fs::metadata(path)
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let l = self.lib_mut(lib_id)?;
        let pid = match db::dir_id_by_path(&l.conn, parent)? {
            Some(id) => Some(id),
            /* 前端的路径字符串和索引里存的可能一个斜杠/大小写不同（老的扫描版本写过别的写法），
               对不上就按规范化路径再找一次 —— 挂错父节点的话，新文件夹会跑到树根上去。 */
            None => db::find_dir_id_norm(&l.conn, parent)?,
        };
        db::upsert_dir(&l.conn, path, pid, mtime)
    }

    pub fn total(&self) -> Result<i64, String> {
        let mut n = 0;
        for l in &self.libs {
            n += db::count_assets(&l.conn)?;
        }
        Ok(n)
    }

    /// 按一批全局 id 取素材（查重/引用面板要显示缩略图与文件名）。
    /// 查不到的直接跳过 —— 列表里少一行，比整块报错好。
    pub fn assets_by_ids(&self, ids: &[i64]) -> Result<Vec<model::Asset>, String> {
        let mut out = Vec::with_capacity(ids.len());
        for (lib_id, locals) in ids::group_by_lib(ids) {
            let Ok(l) = self.lib(lib_id) else { continue };
            for local in locals {
                if let Some(mut a) = db::asset_by_id(&l.conn, local)? {
                    a.id = gid(lib_id, a.id);
                    a.dir_id = gid(lib_id, a.dir_id);
                    out.push(a);
                }
            }
        }
        Ok(out)
    }

    pub fn asset(&self, g: i64) -> Result<Option<model::Asset>, String> {
        let (lib_id, local) = ungid(g);
        let Ok(l) = self.lib(lib_id) else { return Ok(None) };
        let mut a = db::asset_by_id(&l.conn, local)?;
        if let Some(a) = &mut a {
            a.id = g;
            a.dir_id = gid(lib_id, a.dir_id);
        }
        Ok(a)
    }

    /* ------------------------------------------------------------ 人写字段 */

    /// 读一批 gid 的某一列（文本形式）—— AM-0023 记账要"写之前的旧值"。
    ///
    /// 统一成 `Option<String>`：`Sub::ColSet` 的 before/after 就是这个形状（见 `undo.rs`）。
    /// 列名来自调用点（`rating` / `note` / `source`），都是仓内常量，不接受外部输入。
    pub fn asset_col(&self, gids: &[i64], col: &str) -> Vec<Option<String>> {
        let mut out = Vec::with_capacity(gids.len());
        for g in gids {
            let (lib_id, local) = ungid(*g);
            let v = match self.lib(lib_id) {
                Ok(l) => l
                    .conn
                    .query_row(
                        &format!("SELECT {col} FROM assets WHERE id = ?1"),
                        rusqlite::params![local],
                        |r| r.get::<_, rusqlite::types::Value>(0),
                    )
                    .ok(),
                Err(_) => None,
            };
            out.push(v.as_ref().and_then(sql_value_text));
        }
        out
    }

    pub fn set_rating(&mut self, ids: &[i64], rating: i32) -> Result<usize, String> {        let mut n = 0;
        for (lib_id, locals) in ids::group_by_lib(ids) {
            let l = self.lib_mut(lib_id)?;
            n += db::set_rating(&l.conn, &locals, rating)?;
        }
        Ok(n)
    }

    pub fn set_note(&mut self, g: i64, note: &str) -> Result<(), String> {
        let (lib_id, local) = ungid(g);
        db::set_note(&self.lib(lib_id)?.conn, local, note)
    }

    pub fn set_source_url(&mut self, g: i64, url: &str) -> Result<(), String> {
        let (lib_id, local) = ungid(g);
        db::set_source_url(&self.lib(lib_id)?.conn, local, url)
    }

    /// 写主色板（出缩略图时顺带算出来的）
    pub fn set_palette(&mut self, g: i64, palette: &str, color: &str) -> Result<(), String> {
        let (lib_id, local) = ungid(g);
        db::set_palette(&self.lib(lib_id)?.conn, local, palette, color)
    }

    /// 只写相似指纹（出缩略图时顺带算的那个）
    pub fn set_phash(&mut self, g: i64, phash: i64) -> Result<(), String> {
        let (lib_id, local) = ungid(g);
        db::set_phash(&self.lib(lib_id)?.conn, local, phash)
    }

    pub fn set_thumb(&mut self, g: i64, key: &str, state: i32, quality: i32, bytes: i64) -> Result<(), String> {
        let (lib_id, local) = ungid(g);
        db::set_thumb(&self.lib(lib_id)?.conn, local, key, state, quality, bytes)
    }

    /// 缩略图的全部事实一次落库（0.4.24）：thumb/尺寸/主色/指纹一个事务。
    #[allow(clippy::too_many_arguments)]
    pub fn set_thumb_bundle(
        &mut self,
        g: i64,
        key: &str,
        state: i32,
        quality: i32,
        bytes: i64,
        dims: Option<(u32, u32)>,
        palette: Option<(&str, &str)>,
        phash: Option<i64>,
    ) -> Result<(), String> {
        let (lib_id, local) = ungid(g);
        db::set_thumb_bundle(
            &self.lib(lib_id)?.conn,
            local,
            key,
            state,
            quality,
            bytes,
            dims,
            palette,
            phash,
        )
    }

    pub fn mark_thumb_state(&mut self, g: i64, state: i32) -> Result<(), String> {
        let (lib_id, local) = ungid(g);
        db::mark_thumb_state(&self.lib(lib_id)?.conn, local, state)
    }

    pub fn set_dims_if_missing(&mut self, g: i64, w: u32, h: u32) -> Result<(), String> {
        let (lib_id, local) = ungid(g);
        db::set_dims_if_missing(&self.lib(lib_id)?.conn, local, w, h)
    }

    /* ---------------------------------------------------------------- 标签 */


    /// 各色桶的素材数（跨库汇总）
    pub fn color_counts(&self) -> Result<Vec<(String, i64)>, String> {
        let mut m: HashMap<String, i64> = HashMap::new();
        for l in &self.libs {
            for (c, n) in db::color_counts(&l.conn)? {
                *m.entry(c).or_insert(0) += n;
            }
        }
        let mut v: Vec<(String, i64)> = m.into_iter().collect();
        // 展示顺序：暖 → 冷 → 中性（和色板图例一致）
        let order = [
            "red", "orange", "amber", "yellow", "green", "teal", "blue", "indigo", "violet",
            "pink", "brown", "black", "gray", "white",
        ];
        v.sort_by_key(|(c, _)| order.iter().position(|x| x == c).unwrap_or(99));
        Ok(v)
    }

    /* ------------------------------------------------ 撤销 / 重做（AM-0023） */

    /// 撤销上一次文件操作。**保留**只为老调用方（壳层现在走 [`App::undo_step`]）：
    /// 退化成"命令簿里还有什么就撤什么"，不再单独读 `ops` 表 —— 两套撤销并存会让
    /// 用户按一次 Ctrl+Z 撤出两件不同的事（AM-0023 的设计口径 1）。
    pub fn undo(&mut self) -> Result<String, String> {
        let (out, _dirty) = self.undo_step(None)?;
        if !out.applied {
            return Err(if out.message.is_empty() {
                "没有可撤销的操作".into()
            } else {
                out.message
            });
        }
        Ok(out.message)
    }

    /// 撤回一步（AC-13..AC-19）。`limit = Some(n)` 时先对齐深度上限
    /// （前端 `prefs.undoSteps` 是唯一真源）。返回 `(出参, 需要重扫的脏目录)`。
    pub fn undo_step(
        &mut self,
        limit: Option<u32>,
    ) -> Result<(undo::UndoOutcome, Vec<PathBuf>), String> {
        if let Some(n) = limit {
            self.journal.set_limit(n as usize);
        }
        let Some(mut step) = self.journal.pop_undo() else {
            /* 空栈 = **静默**：不写库、不报红（`applied:false` + 空 message） */
            return Ok((undo::UndoOutcome::silent(), Vec::new()));
        };
        let mut dirty: Vec<PathBuf> = Vec::new();
        let mut notes: Vec<String> = Vec::new();
        let mut failed: Option<String> = None;
        /* `subs` 存的就是 **undo 顺序** → 正序走（`redo` 才倒序） */
        for sub in step.subs.iter_mut() {
            match self.apply_sub(sub, false, &mut dirty) {
                Ok(Some(m)) => notes.push(m),
                Ok(None) => {}
                Err(e) => {
                    failed = Some(e);
                    break;
                }
            }
        }
        if let Some(e) = failed {
            /* 失败保护：这一步**退回**撤销栈（下次还能再撤），原因回给前端出红字 */
            self.journal.push_undo_back(step);
            return Ok((undo::UndoOutcome::bad(format!("撤销未完成：{e}")), dirty));
        }
        let msg = if notes.is_empty() {
            "已撤销".to_string()
        } else {
            notes.join("；")
        };
        self.journal.push_redo(step);
        Ok((undo::UndoOutcome::ok(msg), dirty))
    }

    /// 重做一步（与 [`App::undo_step`] 同一套栈、同一个深度上限）。
    pub fn redo_step(
        &mut self,
        limit: Option<u32>,
    ) -> Result<(undo::UndoOutcome, Vec<PathBuf>), String> {
        if let Some(n) = limit {
            self.journal.set_limit(n as usize);
        }
        let Some(mut step) = self.journal.pop_redo() else {
            return Ok((undo::UndoOutcome::silent(), Vec::new()));
        };
        let mut dirty: Vec<PathBuf> = Vec::new();
        let mut notes: Vec<String> = Vec::new();
        let mut failed: Option<String> = None;
        let n = step.subs.len();
        for i in 0..n {
            let sub = &mut step.subs[n - 1 - i];
            match self.apply_sub(sub, true, &mut dirty) {
                Ok(Some(m)) => notes.push(m),
                Ok(None) => {}
                Err(e) => {
                    failed = Some(e);
                    break;
                }
            }
        }
        if let Some(e) = failed {
            self.journal.push_redo_back(step);
            return Ok((undo::UndoOutcome::bad(format!("重做未完成：{e}")), dirty));
        }
        let msg = if notes.is_empty() {
            "已重做".to_string()
        } else {
            notes.join("；")
        };
        self.journal.push_undo_back(step);
        Ok((undo::UndoOutcome::ok(msg), dirty))
    }

    /// 把**一个**子操作写回去：`redo = false` 写 before、`true` 写 after。
    ///
    /// 返回 `Ok(Some(提醒))` 时那句提醒会拼进最终提示（"有 2 项因原位置同名被跳过"）。
    /// 条目里的 `ids` 会在重放后被**回写**（回收站条目的 id 会换）——所以收 `&mut Sub`。
    fn apply_sub(
        &mut self,
        sub: &mut undo::Sub,
        redo: bool,
        dirty: &mut Vec<PathBuf>,
    ) -> Result<Option<String>, String> {
        match sub {
            undo::Sub::ColSet { table, col, rows } => {
                let sql = format!("UPDATE {table} SET {col} = ?1 WHERE id = ?2");
                for (id, before, after) in rows.iter() {
                    let want = if redo { after } else { before };
                    let val = col_value(col, want);
                    if *table == "assets" {
                        /* `assets` 的行 id 是跨库 gid：先拆回 (库号, 库内 id) 再找那个库 */
                        let (lib_id, local) = ungid(*id);
                        let l = self.lib(lib_id)?;
                        l.conn
                            .execute(&sql, rusqlite::params![val, local])
                            .map_err(|e| e.to_string())?;
                    } else {
                        self.reg
                            .execute(&sql, rusqlite::params![val, *id])
                            .map_err(|e| e.to_string())?;
                    }
                }
                Ok(None)
            }
            undo::Sub::TableRow { table, pk, before, after } => {
                let row = if redo { after } else { before };
                match row {
                    None => {
                        self.reg
                            .execute(
                                &format!("DELETE FROM {table} WHERE id = ?1"),
                                rusqlite::params![*pk],
                            )
                            .map_err(|e| e.to_string())?;
                    }
                    Some(r) => {
                        let cols: Vec<&str> = r.keys().map(|k| k.as_str()).collect();
                        let marks = vec!["?"; cols.len()].join(",");
                        let sql = format!(
                            "INSERT OR REPLACE INTO {table} ({}) VALUES ({marks})",
                            cols.join(",")
                        );
                        let vals: Vec<rusqlite::types::Value> = r.values().cloned().collect();
                        self.reg
                            .execute(&sql, rusqlite::params_from_iter(vals.iter()))
                            .map_err(|e| e.to_string())?;
                    }
                }
                Ok(None)
            }
            undo::Sub::Members { shelf, added, removed } => {
                /* undo：删掉这次加的、加回这次摘的；redo 正相反 */
                let (del, add): (&Vec<i64>, &Vec<i64>) = if redo {
                    (removed, added)
                } else {
                    (added, removed)
                };
                if !del.is_empty() {
                    shelf::ShelfStore::remove_items(self.shelf_db(), *shelf, del)
                        .map_err(|e| e.to_string())?;
                }
                if !add.is_empty() {
                    shelf::ShelfStore::add_items(self.shelf_db(), *shelf, add)
                        .map_err(|e| e.to_string())?;
                }
                Ok(None)
            }
            undo::Sub::TrashPut { ids, paths } => {
                let ps: Vec<PathBuf> = paths.iter().map(PathBuf::from).collect();
                for p in &ps {
                    if let Some(d) = p.parent() {
                        dirty.push(d.to_path_buf());
                    }
                }
                if redo {
                    /* 再送一次回收站 —— **id 会换**，回写进条目才撤得回来 */
                    let entries = trash::put(&self.data_dir, &ps).map_err(|e| e.to_string())?;
                    *ids = entries.iter().map(|e| e.id.clone()).collect();
                } else if !ids.is_empty() {
                    trash::restore_to(&self.data_dir, ids, None).map_err(|e| e.to_string())?;
                }
                Ok(None)
            }
            undo::Sub::TrashRestore { ids, paths } => {
                let ps: Vec<PathBuf> = paths.iter().map(PathBuf::from).collect();
                for p in &ps {
                    if let Some(d) = p.parent() {
                        dirty.push(d.to_path_buf());
                    }
                }
                if redo {
                    trash::restore_to(&self.data_dir, ids, None).map_err(|e| e.to_string())?;
                } else {
                    let entries = trash::put(&self.data_dir, &ps).map_err(|e| e.to_string())?;
                    *ids = entries.iter().map(|e| e.id.clone()).collect();
                }
                Ok(None)
            }
            undo::Sub::FsMove { pairs } => {
                let list: Vec<(String, String)> = if redo {
                    pairs.clone()
                } else {
                    pairs.iter().map(|(f, t)| (t.clone(), f.clone())).collect()
                };
                Ok(Some(self.move_pairs_skip(&list, dirty)))
            }
            undo::Sub::FsRename { from, to } => {
                let (src, dst) = if redo {
                    (to.clone(), from.clone())
                } else {
                    (from.clone(), to.clone())
                };
                Ok(Some(self.move_pairs_skip(&[(src, dst)], dirty)))
            }
            undo::Sub::FsMkdir { path } => {
                let p = PathBuf::from(path.as_str());
                if let Some(d) = p.parent() {
                    dirty.push(d.to_path_buf());
                }
                if redo {
                    std::fs::create_dir_all(&p).map_err(|e| format!("建文件夹失败：{e}"))?;
                    Ok(None)
                } else {
                    /* 只删**空**目录：里面有东西就不动（宁可留给用户，也绝不递归删他的文件） */
                    match std::fs::remove_dir(&p) {
                        Ok(_) => Ok(None),
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                        Err(_) => Ok(Some("文件夹里还有东西，没有删（不递归删文件）".to_string())),
                    }
                }
            }
            undo::Sub::BoardRows { table, board, rows } => {
                /* DEF-22-2：删分类会连带把该板 key 的摆位/便签/连线/标注清掉
                   （重做侧 `Members` 的 `remove_items` 清 `board_items`）。undo = 整批
                   `INSERT OR REPLACE` 回去（行快照按可写列读，主键原样）；redo = 按板 key 再删一次。 */
                if redo {
                    self.reg
                        .execute(
                            &format!("DELETE FROM {table} WHERE board = ?1"),
                            rusqlite::params![board.as_str()],
                        )
                        .map_err(|e| e.to_string())?;
                } else {
                    for r in rows.iter() {
                        let cols: Vec<&str> = r.keys().map(|k| k.as_str()).collect();
                        let marks = vec!["?"; cols.len()].join(",");
                        let sql = format!(
                            "INSERT OR REPLACE INTO {table} ({}) VALUES ({marks})",
                            cols.join(",")
                        );
                        let vals: Vec<rusqlite::types::Value> = r.values().cloned().collect();
                        self.reg
                            .execute(&sql, rusqlite::params_from_iter(vals.iter()))
                            .map_err(|e| e.to_string())?;
                    }
                }
                Ok(None)
            }
        }
    }

    /// 按 `(from, to)` 搬一批文件，**绝不覆盖同名** —— 目标已存在就跳过并计数。
    /// 返回给用户看的一句话（跳过 / 失败都如实说，不静默）。
    fn move_pairs_skip(&self, list: &[(String, String)], dirty: &mut Vec<PathBuf>) -> String {
        let mut skipped = 0usize;
        let mut failed = 0usize;
        for (from, to) in list {
            let (src, dst) = (Path::new(from), Path::new(to));
            if let Some(d) = src.parent() {
                dirty.push(d.to_path_buf());
            }
            if let Some(d) = dst.parent() {
                dirty.push(d.to_path_buf());
            }
            if !src.exists() {
                failed += 1;
                continue;
            }
            if dst.exists() {
                /* 原位置已经有同名文件 → 跳过（Windows 的 rename 是"替换"，会静默冲掉） */
                skipped += 1;
                continue;
            }
            if let Some(d) = dst.parent() {
                let _ = std::fs::create_dir_all(d);
            }
            if std::fs::rename(src, dst).is_err() {
                failed += 1;
            }
        }
        match (failed, skipped) {
            (0, 0) => "已撤销上一次文件操作".to_string(),
            (f, 0) => format!("完成，但有 {f} 项失败（可能已被占用）"),
            (0, s) => format!("有 {s} 项因原位置已存在同名文件被跳过（没有覆盖）"),
            (f, s) => format!("{f} 项失败，{s} 项因原位置同名被跳过（没有覆盖）"),
        }
    }

    /// 缩略图缓存淘汰（跨库按 last_used 统一排序）。返回 (淘汰前总量, 释放字节)。
    pub fn gc_thumbs(&mut self, limit: i64, target: i64) -> Result<(i64, i64), String> {
        struct Entry {
            key: String,
            bytes: i64,
            last_used: i64,
            lib: i64,
        }
        let mut all: Vec<Entry> = Vec::new();
        for l in &self.libs {
            for (key, bytes, last_used) in db::thumb_lru_rows(&l.conn)? {
                all.push(Entry { key, bytes, last_used, lib: l.id });
            }
        }
        let total: i64 = all.iter().map(|e| e.bytes).sum();
        if total <= limit {
            return Ok((total, 0));
        }
        all.sort_by_key(|e| e.last_used);
        /* 挑淘汰项的同时**顺手删文件**（0.4.28）：
           删不掉的（被占用 / 杀软锁）**不写库、不计入"释放"**，否则会把"释放了 3 GB"
           报给用户、同时清掉 `thumb_lru` 行，文件留在盘上变成以后永远找不到的孤儿。
           文件本来就不在（NotFound）→ 记账行照样清，但不算释放（旧实现会虚报）。 */
        let mut pick: Vec<Entry> = Vec::new();
        let mut freed: i64 = 0;
        let mut cur = total;
        for e in all {
            if cur <= target {
                break;
            }
            let got = match self.lib(e.lib) {
                Ok(l) => {
                    let p = l.thumbs.file_for(&e.key);
                    let legacy = p.with_extension("jpg");
                    match std::fs::remove_file(&p) {
                        Ok(()) => {
                            let _ = std::fs::remove_file(&legacy);
                            Some(e.bytes)
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                            let _ = std::fs::remove_file(&legacy);
                            Some(0)
                        }
                        Err(_) => None,
                    }
                }
                Err(_) => None,
            };
            let Some(got) = got else { continue };
            cur -= got;
            freed += got;
            pick.push(e);
        }

        // 再按库分组、一个事务 + 分批 IN 写库
        use std::collections::HashMap as Map;
        let mut by_lib: Map<i64, Vec<String>> = Map::new();
        for e in pick {
            by_lib.entry(e.lib).or_default().push(e.key);
        }
        for (lib, keys) in by_lib {
            if let Ok(l) = self.lib_mut(lib) {
                let _ = db::clear_thumb_keys(&l.conn, &keys);
            }
        }
        Ok((total, freed))
    }

    /* ---------------------------------------------------------- 导出 / 复制 */

    /// 用户数据导出（T13）：库根 + 每个素材的"用户层"字段（评分 / 备注 / 来源）。
    ///
    /// **0.8 起不含标签**：分类数据（含标签归属）走 `am_shelf_export`（schema 2），
    /// 那是"一个分类一份清单"，与"整个库的批注"是两件事。
    ///
    /// `only`：**只导这一个库**（0.4.5，owner 2026-11-20："按库导"）。
    /// `None` 保留给命令行与测试（全部库合并一份，界面不再走这条路）。
    ///
    /// 只导一个库时，`libs` 数组也只有它 —— 导入端据此只会登记这一个根，
    /// 不会把别的库顺带挂进来（这正是"数据跟着库走"的一半）。
    pub fn export_userdata(&self, only: Option<i64>) -> Result<String, String> {
        let targets: Vec<&Lib> = match only {
            Some(id) => vec![self.lib(id)?],
            None => self.libs.iter().collect(),
        };
        let mut items: Vec<serde_json::Value> = Vec::new();
        for l in &targets {
            /* 0.8：用户数据导出**只覆盖"人写在素材上的"三样**（评分 / 备注 / 来源）。
               标签归属现在是全局 `shelves(kind='tag')` + `index.db` 的 `shelf_items`，
               与"某个库文件"不在同一个库里，导不出来（见 `export_json`：
               分类的导出是另一条命令 `am_shelf_export`）。 */
            for row in db::user_rows(&l.conn)? {
                let (_id, dir, name, ext, size, mtime, rating, note, source) = row;
                items.push(serde_json::json!({
                    "lib": l.root,
                    "dir": dir,
                    "name": name,
                    "ext": ext,
                    "size": size,
                    "mtime": mtime,
                    "rating": rating,
                    "note": note,
                    "sourceUrl": source,
                }));
            }
        }
        let roots: Vec<String> = targets.iter().map(|l| l.root.clone()).collect();
        let doc = serde_json::json!({
            "app": "AssetManager",
            "version": env!("CARGO_PKG_VERSION"),
            "exportedAt": db::now_ts(),
            "note": "索引可重建；这份文件只保留用户层数据（库根 / 评分 / 备注 / 来源）",
            "libs": roots,
            "assets": items,
        });
        serde_json::to_string_pretty(&doc).map_err(|e| e.to_string())
    }

    /// 导入用户数据（`.L-AssetManager`，双击 / 命令行传进来的那条路）。
    ///
    /// 语义是**只合并不删**（owner 的期待："换了机器、重扫过索引，把评分和备注找回来"）：
    /// - 库根：按规范化路径（斜杠统一、忽略大小写）比，已有的不动；**目录还在**才登记，
    ///   目录不在就跳过（不给库里塞一个永远打不开的死根）；
    /// - 素材：按「目录 + 文件名」在同一库里点查（`db::asset_id_by_path`，大小写不敏感）。
    ///   找到就回填**非空**字段：评分（>0）、备注、来源 URL；
    ///   找不到只计数，绝不新建行（索引归扫描管，导入不越权）；
    /// - 备注/来源用空串覆盖等于"擦掉用户现在写的东西"，所以空值一律不写。
    /// - **0.8 起不再还原标签**（文件里的 `tags` 字段能读、但不落库，见 §3.3 的模型变化）。
    ///
    /// 返回的计数给界面拼提示用：`libs_added` 新加了几个库、`assets_updated` 回填了几张、
    /// `assets_unknown` 有几条在索引里找不到（多半是重扫前的旧路径）。
    pub fn import_userdata(&mut self, text: &str) -> Result<ImportReport, String> {
        let v: serde_json::Value = serde_json::from_str(text)
            .map_err(|e| format!("这不是 AssetManager 的用户数据文件（解析失败：{e}）"))?;
        let libs = v
            .get("libs")
            .and_then(|x| x.as_array())
            .ok_or_else(|| "这不是 AssetManager 的用户数据文件（里面没有库清单）".to_string())?
            .clone();
        let assets = v
            .get("assets")
            .and_then(|x| x.as_array())
            .cloned()
            .unwrap_or_default();

        let mut report = ImportReport::default();

        /* ① 先登记库：素材要点查，得先有它的连接 */
        for l in &libs {
            let Some(root) = l.as_str().map(|s| s.trim()).filter(|s| !s.is_empty()) else {
                continue;
            };
            if !Path::new(root).is_dir() {
                /* 盘没挂 / 目录被改名：不登记，但也不能报错打断整份文件的导入 */
                continue;
            }
            let before = self.libs.len();
            match self.ensure_lib(root) {
                Ok(_) => {
                    if self.libs.len() > before {
                        report.libs_added += 1;
                    }
                }
                Err(e) => eprintln!("导入用户数据：库 {root} 打不开，跳过（{e}）"),
            }
        }

        /* ② 预扫 + 按库分组：库归属、标签 id、补丁都先算好，最后逐库一个事务写回。
           原来每张素材都要：点查 1 次 + 若干次写事务，标签还每条 ensure 一次
           （10 万条备份 = 几十万次 WAL 提交，恢复要好几分钟）。 */
        let norm_roots: HashMap<String, i64> = self
            .libs
            .iter()
            .map(|l| (norm_path(&l.root), l.id))
            .collect();
        /* lib_id → 待写补丁：(asset_id, rating, note, source)
           0.8 起这里**不再带标签**：标签是全局 `shelves(kind='tag')`，
           成员在 `index.db` 的 `shelf_items`，不属于"某个库文件"。
           备份文件里的 `tags` 字段仍然读得进来（不报错），但不再还原 ——
           这是 0.8 的已知缺口（`ready.md` 的 not_run：旧标签数据不迁移）。 */
        let mut patches: HashMap<i64, Vec<(i64, i32, String, String)>> = HashMap::new();

        for a in &assets {
            let dir = a.get("dir").and_then(|x| x.as_str()).unwrap_or("").trim();
            let name = a.get("name").and_then(|x| x.as_str()).unwrap_or("").trim();
            if dir.is_empty() || name.is_empty() {
                continue;
            }
            let full = join_path(dir, name);
            let lib_field = a.get("lib").and_then(|x| x.as_str()).unwrap_or("");
            let lib_id = norm_roots
                .get(&norm_path(lib_field))
                .copied()
                .or_else(|| self.lib_for_path(&full));
            let Some(lib_id) = lib_id else {
                report.assets_unknown += 1;
                continue;
            };

            let rating = a.get("rating").and_then(|x| x.as_i64()).unwrap_or(0).clamp(0, 5) as i32;
            let note = a.get("note").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
            let src = a.get("sourceUrl").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
            let aid = {
                let l = self.lib(lib_id)?;
                db::asset_id_by_path(&l.conn, &full)?
            };
            let Some(aid) = aid else {
                report.assets_unknown += 1;
                continue;
            };

            patches.entry(lib_id).or_default().push((aid, rating, note, src));
        }

        /* ③ 逐库一个事务写回：评分 / 备注 / 来源（只补非空，空值不擦现有数据） */
        for (lib_id, rows) in patches {
            let l = self.lib(lib_id)?;
            report.assets_updated += db::apply_userdata_batch(&l.conn, &rows)?;
        }

        Ok(report)
    }

    /* ------------------------------------------- 导入素材文件 / 资产包（0.4.2） */

    /// 拿**索引里那一行自己的路径写法**（斜杠风格 / 大小写可能和调用方给的不一样）。
    ///
    /// 为什么必须换算：`db::upsert_dir` 的 ON CONFLICT 是按 `path` 原样比的 ——
    /// 调用方给 `C:/x/y`、库里存的是 `C:\x\y`（早期扫描的写法），
    /// 直接拿调用方的字符串去扫就会**插入一行新的**（而且 parent_id = NULL，挂成树根），
    /// 侧栏上于是多出一个孤儿目录，两个目录行指向同一个文件夹。
    fn stored_dir_path(&self, lib_id: i64, path: &str) -> Result<String, String> {
        let l = self.lib(lib_id)?;
        if let Some(id) = db::find_dir_id_norm(&l.conn, path)? {
            if let Some((p, _)) = db::dir_by_id(&l.conn, id)? {
                return Ok(p);
            }
        }
        /* 索引里还没有它（刚建出来的空目录）：用调用方的写法，随后 index_new_dir 会照它写 */
        Ok(norm_keep_case(path))
    }

    /// 把一批**任意格式**的外部文件复制进 `dest_dir`（必须是某个库里的目录），然后入库。
    ///
    /// 三步：① 校验目标属于已注册的库（**不信任前端传的路径**）；
    /// ② `fsops::copy_into` 复制（同名自动 `(2)`，同名目录合并，单条失败不影响其它）；
    /// ③ 补索引：新建的子目录先 `index_new_dir` 挂上正确的父节点，再逐层 `scan_one_dir`。
    ///
    /// 为什么"新增数"用前后素材计数差、而不是扫描返回值：`scan_one_dir` 报的是
    /// 「写入行数（含更新）」，重导同一个文件会被算成新增，用户看到的数字就虚高。
    ///
    /// 自动标签（`fmt:` / `kind:` / `orient:` / `size:` / `place:`）**不落库**：
    /// `db::auto_tag_counts` 按素材列实时聚合，文件一进索引就自然有了，这里不用写一条标签。
    pub fn import_files(
        &mut self,
        sources: &[PathBuf],
        dest_dir: &Path,
    ) -> Result<ImportFilesReport, String> {
        let (lib_id, dest) = self.import_target(sources, dest_dir)?;
        let outcome = fsops::copy_into(sources, dest_dir);
        let added = self.index_imported(lib_id, &dest, &outcome)?;
        Ok(ImportFilesReport {
            copied: outcome.copied,
            skipped: outcome.skipped,
            added,
            failed: outcome.failed,
        })
    }

    /// 导入的**前置校验 + 目标定位**（两条导入路径共用，口径必须一模一样）。
    ///
    /// 返回 `(库号, 索引里那种写法的目标路径)`。
    fn import_target(
        &self,
        sources: &[PathBuf],
        dest_dir: &Path,
    ) -> Result<(i64, String), String> {
        if sources.is_empty() {
            return Err("没有选中要导入的文件".into());
        }
        let dest = norm_keep_case(&dest_dir.to_string_lossy());
        let lib_id = self
            .lib_for_path(&dest)
            .ok_or_else(|| "这个文件夹不在素材库里：先把它加进素材库，再导入文件".to_string())?;
        if !dest_dir.is_dir() {
            return Err(format!("目标文件夹不存在：{}", dest_dir.display()));
        }
        Ok((lib_id, dest))
    }

    /// 复制进来的东西**入库**（新建子目录 → 逐层扫描），返回新增素材数。
    ///
    /// 从 `import_files` 里原样拆出来（0.8 W4 要接"复制继承分类"，那条路需要同一套入库步骤）。
    /// 拆的时候一个顺序都没动：先补新目录的索引（父在前），再扫目标 + 所有被写过的目录。
    fn index_imported(
        &mut self,
        lib_id: i64,
        dest: &str,
        outcome: &fsops::CopyOutcome,
    ) -> Result<usize, String> {
        /* 新建的子目录先进索引（父在前：copy_into 自上而下推），
           否则里面的文件会因为父目录没有行而挂不到树上 */
        for d in &outcome.new_dirs {
            let parent = d
                .parent()
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_default();
            if let Err(e) = self.index_new_dir(&d.to_string_lossy(), &parent) {
                eprintln!("导入：目录 {} 没能进索引（{e}）", d.display());
            }
        }

        /* 扫描要用**索引里存的写法**（见 stored_dir_path）：
           调用方给的 `C:/x/y` 和库里的 `C:\x\y` 在 upsert_dir 眼里是两个路径，
           直接用调用方的字符串会多插一行、还挂成树根（侧栏上多一个孤儿目录）。 */
        let mut scan_dirs: Vec<String> = vec![self.stored_dir_path(lib_id, dest)?];
        for d in &outcome.touched {
            let p = d.to_string_lossy().to_string();
            scan_dirs.push(self.stored_dir_path(lib_id, &p)?);
        }

        let before = db::count_assets(&self.lib(lib_id)?.conn)?;
        {
            let l = self.lib_mut(lib_id)?;
            for p in &scan_dirs {
                if let Err(e) = scan::scan_one_dir(&mut l.conn, p) {
                    /* 文件已经落地了，索引晚一步补上也行（下次扫描会补） —— 不能因此判失败 */
                    eprintln!("导入：{p} 入库失败（{e}）");
                }
            }
        }
        let after = db::count_assets(&self.lib(lib_id)?.conn)?;

        // 为什么"新增数"用前后素材计数差、而不是扫描返回值：`scan_one_dir` 报的是
        // 「写入行数（含更新）」，重导同一个文件会被算成新增，用户看到的数字就虚高。
        Ok((after - before).max(0) as usize)
    }

    /// 导入一批文件，并**让副本继承源的分类归属**（施工图 §4.6.5，0.8 W4）。
    ///
    /// 与 [`Self::import_files`] 的差别只有两处：
    /// 1. 复制走 [`fsops::copy_into_with_policy`]，开关从 `index.db` 的 `meta` 读
    ///    （`ui.copy_inherits_classification`，**默认开**）；
    /// 2. 入库之后按 `pairs` 调 [`carry::rebind_copy`] —— 只**新增**副本的归属行，
    ///    源行一个字节都不动（复制不是移动）。
    ///
    /// 为什么不在 `import_files` 里直接改：那条路是 0.4.x 起就有的一号入口
    /// （拖拽 / 右键 / 命令面板三条 UI 路径都走它），改动它的返回结构会连带
    /// 动前端类型；而"复制继承"是本批新接的能力，接在新函数上、旧函数保持原样最稳。
    pub fn import_files_inherit(
        &mut self,
        sources: &[PathBuf],
        dest_dir: &Path,
    ) -> Result<ImportFilesInherit, String> {
        let (lib_id, dest) = self.import_target(sources, dest_dir)?;
        // 抓快照必须在复制**之前**：复制不改源行，但重扫会把"刚复制出来的新行"混进来，
        // 事后按旧 gid 再读一次纯属多跑一趟。
        let src_gids = self.gids_of_paths(sources);
        let carries = if src_gids.is_empty() {
            Vec::new()
        } else {
            carry::capture(&self.reg, self, &src_gids)?
        };
        let policy = fsops::copy_policy_from_meta(&self.reg);
        let ext = fsops::copy_into_with_policy(sources, dest_dir, policy);
        let added = self.index_imported(lib_id, &dest, &ext.outcome)?;
        let report = ImportFilesReport {
            copied: ext.outcome.copied,
            skipped: ext.outcome.skipped,
            added,
            failed: ext.outcome.failed.clone(),
        };
        /* 策略关掉 / 源里一张都没归属 → 跳过继承（副本是"白纸一张"，这是那个开关的本意）。 */
        let inherit = if ext.should_inherit() && !carries.is_empty() {
            carry::rebind_copy(&self.reg, self, &carries, &ext.outcome.pairs)?
        } else {
            carry::RebindReport {
                carries: carries.len(),
                ..Default::default()
            }
        };
        Ok(ImportFilesInherit { report, inherit })
    }

    /// 这些路径里**已经在索引中**的那些素材的全局 id（认不出就跳过）。
    ///
    /// 用途只有"复制继承"：库外的文件（绝大多数导入）没有源 gid，因此也没有归属可继承；
    /// 库内互拷（把一张图复制到另一个文件夹）才需要它。
    fn gids_of_paths(&self, paths: &[PathBuf]) -> Vec<i64> {
        let mut out: Vec<i64> = Vec::new();
        for p in paths {
            let s = p.to_string_lossy().to_string();
            let Some(lib_id) = self.lib_for_path(&s) else {
                continue;
            };
            let Some(lib) = self.libs.iter().find(|l| l.id == lib_id) else {
                continue;
            };
            if let Ok(Some(local)) = db::asset_id_by_path(&lib.conn, &s) {
                out.push(gid(lib_id, local));
            }
        }
        out
    }

    /// 打一个资产包（`.F-AssetManager`，0.4.24 起；旧后缀 `.P`）：`manifest.json` + 整个库的原图。
    ///
    /// 返回 `(写进包里的文件数, 跳过数)`；跳过 = 索引里有、磁盘上找不到（文件被移走/删了）。
    /// 空包直接报错：导出一个"什么都没有"的包，用户以为备份成功了，比报错更糟。
    pub fn export_package(
        &self,
        lib_root: &str,
        zip_path: &Path,
    ) -> Result<(usize, usize), String> {
        let lib_id = self
            .libs
            .iter()
            .find(|l| norm_path(&l.root) == norm_path(lib_root))
            .map(|l| l.id)
            .ok_or_else(|| format!("这个素材库没有登记：{lib_root}"))?;
        let l = self.lib(lib_id)?;
        let lib_name = Path::new(&l.root)
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| l.root.clone());

        /* 0.8：资产包**不再带标签**。标签是全局 `shelves(kind='tag')`，成员在
           `index.db` 的 `shelf_items`，与"这个库文件"不在同一个库里，导不出来。
           清单里的 `tags` 字段仍然存在（`PackItem.tags`，`serde(default)`），
           现在恒为空数组 —— 分类要带走请用 `am_shelf_export`（schema 2）。 */

        let root = norm_keep_case(&l.root);
        let mut items: Vec<pack::PackItem> = Vec::new();
        let mut files: Vec<(PathBuf, String)> = Vec::new();
        let mut skipped = 0usize;
        for (_id, dir, name, size, mtime, w, h, rating, note) in db::pack_rows(&l.conn)? {
            let full = join_path(&dir, &name);
            let p = PathBuf::from(&full);
            if !p.is_file() {
                skipped += 1;
                continue;
            }
            let Some(rel) = rel_to(&root, &full) else {
                skipped += 1;
                continue;
            };
            items.push(pack::PackItem {
                rel: rel.clone(),
                rating,
                note,
                tags: Vec::new(),
                size,
                mtime,
                w,
                h,
            });
            files.push((p, rel));
        }
        if files.is_empty() {
            return Err("这个素材库里没有能找到原图的素材（文件都不在原位）".into());
        }
        let manifest = pack::PackManifest::new(&lib_name, items);
        let text = serde_json::to_string_pretty(&manifest).map_err(|e| e.to_string())?;
        let mut z = pack::ZipWriter::create(zip_path)?;
        /* 清单必须是第一个条目：读端只认顶层 manifest.json */
        z.add_bytes(pack::PACK_MANIFEST, text.as_bytes())?;
        let n = files.len();
        for (p, rel) in &files {
            z.add_file(p, rel)?;
        }
        z.finish()?;
        Ok((n, skipped))
    }

    /// 整库导成**普通 zip**：原图按库内相对路径摆，库数据全塞进 `_AssetManager/`。
    ///
    /// 和 `export_package`（`.F-AssetManager`）**两个入口都留着，不要合并**，语义不同：
    /// - 那个是**给本软件双击导回**的（清单是我们自己的机器格式，后缀走文件关联）；
    /// - 这个是**给人用的**：换机备份、发给同事、扔进任何解压软件都能开。
    ///
    /// 因此软件数据不能撒在素材目录里 —— 全部放进 `_AssetManager/` 一个子目录：
    /// `manifest.json`（人可读的元数据）+ `index.db`（该库索引文件的忠实副本，完整权威）。
    /// 解压出来素材区是干净的，删掉 `_AssetManager/` 就是一堆干净的图片。
    ///
    /// **分包**：zip32 没有 ZIP64，单包 4 GB / 65535 条目是硬上限（`ZipWriter` 越界会报错）。
    /// 这里按 `max_bytes` / `max_entries` 贪心装填，装满就换下一个包；
    /// 单个文件本身就超过 `max_bytes` 的如实计数跳过 —— 不静默丢，也不让整次导出失败。
    ///
    /// 文件清单以**索引**为准（`missing = 0` 的行），逐个确认磁盘上还在；
    /// 不在的计入 `skipped`。没被扫描进索引的文件不在这里 —— 导前先扫一遍。
    pub fn export_library_zip(
        &self,
        lib_root: &str,
        out_dir: &Path,
        stem: &str,
        max_bytes: u64,
        max_entries: u64,
        index_db: Option<&Path>,
    ) -> Result<LibraryZip, String> {
        let lib_id = self
            .libs
            .iter()
            .find(|l| norm_path(&l.root) == norm_path(lib_root))
            .map(|l| l.id)
            .ok_or_else(|| format!("这个素材库没有登记：{lib_root}"))?;
        let l = self.lib(lib_id)?;
        let lib_name = Path::new(&l.root)
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "素材库".into());
        let root = norm_keep_case(&l.root);

        /* 不肯往库里写：包落在库里 = 库凭空变大几 GB，下次扫描还会把 zip 当成新文件，
           用户看到的就是"我什么都没干，图变多了"。宁可让他另选一个文件夹 */
        let out_n = norm_path(&out_dir.to_string_lossy());
        let root_n = norm_path(&l.root);
        if out_n == root_n || out_n.starts_with(&format!("{root_n}\\")) {
            return Err(
                "导出的包不能放在素材库自己里面（库会变大，下次扫描还会把包当成素材）。请换一个文件夹。"
                    .into(),
            );
        }

        /* ---------- ① 清单：先收集，再决定分包（zip 头里不能回填总数） ---------- */
        /* 0.8：整库 zip 的可读清单里也不再有标签（理由同 `export_package`）。 */

        struct Plan {
            path: PathBuf,
            rel: String,
            size: u64,
        }
        let mut plan: Vec<Plan> = Vec::new();
        let mut oversized = 0usize;
        /* 明细只在小库时进清单：百万级把 100 万行塞进一个 json，光序列化就几百 MB 内存，
           而完整数据本来就在 index.db 里 —— 有权威副本，就不做人可读的重复 */
        let mut detail: Vec<serde_json::Value> = Vec::new();
        let rows = db::pack_rows(&l.conn)?;
        let total_rows = rows.len();
        for (_id, dir, name, size, _mtime, w, h, rating, note) in rows {
            let full = join_path(&dir, &name);
            let p = PathBuf::from(&full);
            /* 索引里的 size 可能是旧的，分包要按**磁盘上真实**的大小算，否则分片会悄悄超限 */
            let Ok(meta) = std::fs::metadata(&p) else {
                continue; // 不在原位 → 计入 skipped
            };
            if !meta.is_file() {
                continue;
            }
            let Some(rel) = rel_to(&root, &full) else {
                continue;
            };
            if meta.len() > max_bytes {
                oversized += 1;
                continue;
            }
            if detail.len() < ASSET_LIST_LIMIT {
                detail.push(serde_json::json!({
                    "rel": rel,
                    "size": size,
                    "w": w,
                    "h": h,
                    "rating": rating,
                    "note": note,
                    "tags": Vec::<String>::new(),
                }));
            }
            plan.push(Plan { path: p, rel, size: meta.len() });
        }
        let skipped = total_rows.saturating_sub(plan.len() + oversized);

        /* ---------- ② manifest.json：人可读的库级数据 ---------- */
        /* null = 素材超过上限，明细不重复写（完整数据在 index.db） */
        let assets_json = if plan.len() <= ASSET_LIST_LIMIT {
            serde_json::Value::Array(detail)
        } else {
            serde_json::Value::Null
        };
        /* 0.8：清单里不再有 `tags` / `snapshots` 两段。
           它们原来读的是"库文件里的 tags / snapshots"（每库一份的旧模型）；
           分类现在全局一份、住在 `index.db` 的 `shelves`，所以这两段在这里拿不到，
           也不该伪造。整库备份的权威副本本来就是 `_AssetManager/index.db`
           （里面同时有 `shelves` 三张表），人可读清单只列素材与库级数字。 */
        let meta_dir = LIB_META_DIR;
        let has_db = index_db.map(|p| p.is_file()).unwrap_or(false);
        let manifest = serde_json::json!({
            "app": "AssetManager",
            "version": env!("CARGO_PKG_VERSION"),
            "format": "library-zip/1",
            "exportedAt": db::now_ts(),
            "lib": { "name": lib_name, "root": l.root },
            "note": "原图按库内相对路径摆放；本目录是软件数据，不属于素材，删掉不影响图片。\
                     完整元数据（评分 / 备注 / 分类）以 index.db 为准。",
            "counts": { "files": plan.len(), "skipped": skipped, "oversized": oversized },
            "metaDir": meta_dir,
            "indexDb": if has_db { serde_json::json!(format!("{meta_dir}/index.db")) } else { serde_json::Value::Null },
            /* null = 素材太多，明细不重复写一遍（index.db 里有全量） */
            "assets": assets_json,
        });
        let manifest_text = serde_json::to_string_pretty(&manifest).map_err(|e| e.to_string())?;
        /* 每个分片都带一份清单（几十 KB），part1 额外带 index.db：
           拿到任意一片都知道这包里是什么、还差几片 */
        let meta_entries = 1 + usize::from(has_db);

        /* ---------- ③ 贪心分包并落盘 ---------- */
        let manifest_name = format!("{meta_dir}/manifest.json");
        let db_name = format!("{meta_dir}/index.db");
        /* 一个都没有就别产出"只有清单"的空包：用户会以为备份成功了 */
        if plan.is_empty() {
            return Err(
                "这个素材库里没有能找到原图的素材（文件都不在原位）。先重扫一次再导出。".into(),
            );
        }
        /* 余量按上限的比例取，不能死用 32 MB：分片上限调小时它是负贡献（一张都装不下） */
        let headroom = PART_HEADROOM.min(max_bytes / 8);
        let mut parts: Vec<LibraryZipPart> = Vec::new();
        let mut written = 0usize;
        let mut i = 0usize;
        while i < plan.len() {
            let part_no = parts.len() + 1;
            let name = format!("{stem}-part{part_no}.zip");
            let path = out_dir.join(&name);
            let mut z = pack::ZipWriter::create(&path)?;
            z.add_bytes(&manifest_name, manifest_text.as_bytes())?;
            if part_no == 1 {
                if let Some(db) = index_db.filter(|p| p.is_file()) {
                    z.add_file(db, &db_name)?;
                }
            }
            let start_i = i;
            let mut entries = meta_entries;
            while i < plan.len() {
                let it = &plan[i];
                let full = z.offset() + it.size + headroom > max_bytes;
                let too_many = entries + 1 > max_entries as usize;
                /* **本片的第一张无论如何先装进去**：否则上限偏小时每片都装 0 张、
                   i 原地不动，这个 while 就转不出去了 */
                if i > start_i && (full || too_many) {
                    break;
                }
                z.add_file(&it.path, &it.rel)?;
                entries += 1;
                i += 1;
            }
            let bytes = z.finish()?;
            let n = i - start_i;
            written += n;
            parts.push(LibraryZipPart {
                path: path.to_string_lossy().to_string(),
                name,
                files: n,
                bytes,
            });
        }

        /* 只有一个包时不要 `-part1` 这种尾巴：用户要的是「库名-20261120.zip」 */
        if parts.len() == 1 {
            let only = &mut parts[0];
            let nice = format!("{stem}.zip");
            let nice_path = out_dir.join(&nice);
            if std::fs::rename(&only.path, &nice_path).is_ok() {
                only.path = nice_path.to_string_lossy().to_string();
                only.name = nice;
            }
        }
        Ok(LibraryZip {
            dir: out_dir.to_string_lossy().to_string(),
            parts,
            files: written,
            skipped,
            oversized,
        })
    }

    /// 按资产包清单回填「评分 / 备注 / 标签」——**只加不删**。
    ///
    /// - 评分：只在目标素材**还没有**评分时写（现有 3 分不会被包里的 5 分冲掉）；
    /// - 备注：只在目标为空时写；
    /// - 标签：**取并集**（包里有的加进来，已有的一个都不删）。
    pub fn import_package_manifest(
        &mut self,
        text: &str,
        dest_dir: &Path,
    ) -> Result<PackageRestore, String> {
        let manifest = pack::PackManifest::parse(text)?;
        let dest = norm_keep_case(&dest_dir.to_string_lossy());
        let mut out = PackageRestore::default();
        for it in &manifest.items {
            let rel = it.rel.trim().trim_start_matches('/').replace('/', "\\");
            if rel.is_empty() {
                continue;
            }
            let full = join_path(&dest, &rel);
            let Some(lib_id) = self.lib_for_path(&full) else {
                continue;
            };
            let aid = {
                let l = self.lib(lib_id)?;
                db::asset_id_by_path(&l.conn, &full)?
            };
            let Some(aid) = aid else { continue };
            let l = self.lib(lib_id)?;
            let Some(a) = db::asset_by_id(&l.conn, aid)? else {
                continue;
            };
            if it.rating > 0 && a.rating == 0 {
                db::set_rating(&l.conn, &[aid], it.rating.clamp(0, 5) as i32)?;
                out.rated += 1;
            }
            let note = it.note.trim();
            if !note.is_empty() && a.note.trim().is_empty() {
                db::set_note(&l.conn, aid, note)?;
            }
            /* 包里的 `tags`：0.8 不再还原。
               标签是全局 `shelves(kind='tag')`，成员在 `index.db` 的 `shelf_items`，
               不在库文件里 —— 拿库内 `aid` 去写"标签关联"这张表已经不存在了。
               字段保留在清单格式里（`PackItem.tags`，`serde(default)`），读到不报错。 */
        }
        Ok(out)
    }

    /// 把整套索引（注册库 + 每个库文件）复制到另一个数据目录（换「数据文件夹」时用）。
    ///
    /// 用 `VACUUM INTO` 而不是 `fs::copy`：拷文件会把 `-wal` 里还没落盘的事务丢掉，
    /// 而且 `VACUUM INTO` 顺手整理了空闲页、写出来的是单文件、无 WAL 的干净库。
    /// 目标已存在索引就拒绝 —— 覆盖别人的库比"多做一步"危险得多。
    ///
    /// **不复制缩略图缓存**（几 GB，重新生成更快）。
    pub fn copy_index_to(&self, dest_dir: &Path) -> Result<u64, String> {
        std::fs::create_dir_all(dest_dir).map_err(|e| format!("建目标目录失败：{e}"))?;
        let dest = db::db_path_for(dest_dir);
        if dest.exists() {
            return Err(format!("目标位置已经有索引了：{}", dest.display()));
        }
        let mut bytes = 0u64;
        self.reg
            .execute("VACUUM INTO ?1", [dest.to_string_lossy().to_string()])
            .map_err(|e| format!("复制索引失败：{e}"))?;
        bytes += std::fs::metadata(&dest).map(|m| m.len()).unwrap_or(0);

        let rows = reg::libs(&self.reg)?;
        for row in rows {
            // 目标侧的库文件名沿用注册库记录（file 相对数据目录）
            let rel = if row.file.is_empty() {
                format!("libs/lib-{}.db", row.id)
            } else {
                row.file.clone()
            };
            let out = dest_dir.join(&rel);
            if let Some(p) = out.parent() {
                std::fs::create_dir_all(p).map_err(|e| format!("建目录失败：{e}"))?;
            }
            if let Some(l) = self.libs.iter().find(|l| l.id == row.id) {
                l.conn
                    .execute("VACUUM INTO ?1", [out.to_string_lossy().to_string()])
                    .map_err(|e| format!("复制库 {} 失败：{e}", row.root))?;
                bytes += std::fs::metadata(&out).map(|m| m.len()).unwrap_or(0);
            }
        }
        Ok(bytes)
    }

    /* ------------------------------------------- 主色板补齐（T24 的存量数据） */

    /// 给"还没算过主色板"的素材补算（限 `limit` 张，一次调用别太久）。
    ///
    /// 数据来源优先用**已经缓存的缩略图**（256 档），命中就直接解那张小图：
    /// 几百 KB、1–3ms，比重新解原图（几十到几百 ms）快两个数量级。
    /// 没有缓存的跳过 —— 等它第一次被看见时 `ensure` 会顺带算好。
    pub fn fill_palette(&mut self, limit: i64) -> Result<(i64, i64), String> {
        let mut done = 0i64;
        let mut left = 0i64;
        for l in self.libs.iter_mut() {
            let store = l.thumbs.clone();
            let rows = db::assets_without_palette_paths(&l.conn, limit)?;
            left += rows.len() as i64;
            for (id, path) in rows {
                /* 缓存里到底是哪一档？用户在网格里看到的是 384/512，
                   256 档可能从来没生成过。四档挨个试，命中就用（从大到小：
                   大图算出来的色板更稳，但 256 也够用）。 */
                let p = Path::new(&path);
                let mut hit = None;
                for px in [512u32, 384, 256, 1600] {
                    let f = store.file_for(&thumb::ThumbStore::key_for(p, px));
                    if f.is_file() {
                        hit = Some(f);
                        break;
                    }
                }
                let Some(f) = hit else { continue };
                let Ok(img) = image::open(&f) else { continue };
                let rgb = img.to_rgba8();
                let pal = palette::compute(rgb.as_raw(), rgb.width(), rgb.height());
                if pal.hexes.is_empty() {
                    continue;
                }
                db::set_palette(&l.conn, id, &pal.joined(), &pal.bucket)?;
                let ph = dupes::ahash64(rgb.as_raw(), rgb.width(), rgb.height());
                if ph != 0 {
                    let _ = db::set_phash(&l.conn, id, ph);
                }
                done += 1;
            }
        }
        Ok((done, left - done))
    }

    /// 还缺多少元数据：`(缺主色板的张数, 缺全文件哈希的张数)`
    pub fn meta_missing(&self) -> Result<(i64, i64), String> {
        let mut no_pal = 0;
        let mut no_hash = 0;
        for l in &self.libs {
            let (p, h) = db::count_missing_meta(&l.conn)?;
            no_pal += p;
            no_hash += h;
        }
        Ok((no_pal, no_hash))
    }

    /* ------------------------------------------------ 重复检测（T25） */

    /// 精确重复：先给还没算过哈希的文件算一遍（限 `limit` 个），再返回重复组。
    ///
    /// 哈希只读字节、不解码（xxh3 走 256KB 缓冲），一个 100 MB 的文件约 0.1s。
    /// 所以这条命令是"按批推进"的：界面点一次算一批，返回值里的 `剩余` 告诉用户还有多少。
    pub fn dupes_exact(&mut self, limit: i64) -> Result<(Vec<model::DupGroup>, i64), String> {
        let mut hashed = 0i64;
        for l in self.libs.iter_mut() {
            for (id, path, _size, kind) in db::assets_without_hash_paths(&l.conn, limit)? {
                // 只对图片/视频/工程稿算：文本和缓存文件的重复没有整理价值
                if !(0..=4).contains(&kind) {
                    continue;
                }
                if let Ok(h) = dupes::hash_file(Path::new(&path)) {
                    db::set_hash_x(&l.conn, id, &h)?;
                    hashed += 1;
                }
            }
        }
        let mut out: Vec<model::DupGroup> = Vec::new();
        for l in &self.libs {
            for (h, size, ids) in db::exact_duplicate_groups(&l.conn, 200)? {
                let hex: String = h.iter().map(|b| format!("{:02x}", b)).collect();
                out.push(model::DupGroup {
                    hash: hex,
                    size,
                    ids: ids.into_iter().map(|i| gid(l.id, i)).collect(),
                });
            }
        }
        // 组越大越值得看
        out.sort_by(|a, b| b.ids.len().cmp(&a.ids.len()).then(b.size.cmp(&a.size)));
        let left = self.meta_missing()?.1;
        let _ = hashed;
        Ok((out, left))
    }

    /// 相似重复：用缩略图阶段算好的 aHash 两两比。
    /// `max_dist` 一般 4–8（0–4 基本是同一张图的不同版本）。
    pub fn dupes_similar(&self, max_dist: u32, limit: usize) -> Result<Vec<model::SimilarPair>, String> {
        let mut rows: Vec<(i64, i64)> = Vec::new();
        for l in &self.libs {
            for (id, ph, _size) in db::phash_rows(&l.conn)? {
                if ph != 0 {
                    rows.push((gid(l.id, id), ph));
                }
            }
        }
        Ok(dupes::similar_pairs(&rows, max_dist, limit)
            .into_iter()
            .map(|(a, b, dist)| model::SimilarPair { a, b, dist })
            .collect())
    }

    /* ------------------------------------------------ 引用关系（T26） */

    /// 扫一批工程文件的外部引用（限 `limit` 个文件），写 `refs`。
    /// 返回 `(扫了几个文件, 记下几条引用)`。
    pub fn refs_scan(&mut self, limit: i64) -> Result<(i64, i64), String> {
        let mut files = 0i64;
        let mut refs_n = 0i64;
        for l in self.libs.iter_mut() {
            for (id, path, _size, _kind) in db::assets_needing_refs(&l.conn, limit)? {
                let list = refs::scan_file(Path::new(&path)).unwrap_or_default();
                let mut rows: Vec<(String, Option<i64>, i32)> = Vec::new();
                for raw in list {
                    let mut hit = None;
                    for cand in refs::resolve(Path::new(&path), &raw) {
                        if let Ok(Some(x)) = db::asset_id_by_path(&l.conn, &cand) {
                            hit = Some(x);
                            break;
                        }
                    }
                    if hit.is_none() {
                        if let Some(name) = Path::new(&raw.replace('\\', "/"))
                            .file_name()
                            .and_then(|s| s.to_str())
                        {
                            hit = db::asset_id_by_name(&l.conn, name).unwrap_or(None);
                        }
                    }
                    rows.push((raw, hit, 0));
                }
                db::set_refs(&l.conn, id, &rows)?;
                db::mark_refs_scanned(&l.conn, id)?;
                files += 1;
                refs_n += rows.len() as i64;
            }
        }
        Ok((files, refs_n))
    }

    /// `(引用总数, 其中找不到文件的条数)`
    pub fn refs_summary(&self) -> Result<(i64, i64), String> {
        let mut total = 0;
        let mut missing = 0;
        for l in &self.libs {
            let (t, m) = db::refs_summary(&l.conn)?;
            total += t;
            missing += m;
        }
        Ok((total, missing))
    }

    fn ref_row(&self, lib_id: i64, r: &db::RefRow) -> model::RefItem {
        model::RefItem {
            src_id: gid(lib_id, r.src_id),
            src_name: r.src_name.clone(),
            src_path: r.src_path.clone(),
            dst_path: r.dst_path.clone(),
            dst_name: r.dst_name.clone(),
            dst_id: r.dst_id.map(|d| gid(lib_id, d)),
            missing: r.missing,
        }
    }

    /// 全库的"丢了素材"的引用（工程还在，但引用的文件找不到）
    pub fn broken_refs(&self, limit: i64) -> Result<Vec<model::RefItem>, String> {
        let mut out = Vec::new();
        for l in &self.libs {
            for r in db::broken_refs(&l.conn, limit)? {
                out.push(self.ref_row(l.id, &r));
            }
        }
        Ok(out)
    }

    /// 这个工程文件引用了哪些素材
    pub fn refs_of(&self, g: i64, limit: i64) -> Result<Vec<model::RefItem>, String> {
        let (lib_id, local) = ungid(g);
        let l = self.lib(lib_id)?;
        Ok(db::refs_of_project(&l.conn, local, limit)?
            .iter()
            .map(|r| self.ref_row(lib_id, r))
            .collect())
    }

    /// 这张图被哪些工程文件引用
    pub fn refs_using(&self, g: i64, limit: i64) -> Result<Vec<model::RefItem>, String> {
        let (lib_id, local) = ungid(g);
        let l = self.lib(lib_id)?;
        Ok(db::refs_pointing_to(&l.conn, local, limit)?
            .iter()
            .map(|r| self.ref_row(lib_id, r))
            .collect())
    }

    /* ------------------------------------------------ 批量重命名（T33） */

    /// 只算名字、**不碰磁盘**：界面拿这份预览给用户看，确认后才 apply。
    pub fn rename_plan(
        &self,
        ids: &[i64],
        rule: &model::RenameRule,
    ) -> Result<Vec<model::RenameItem>, String> {
        let mut out: Vec<model::RenameItem> = Vec::new();
        let mut seq = rule.number_from.max(1);
        let mut used: std::collections::HashSet<String> = Default::default();
        for g in ids {
            let Some(a) = self.asset(*g)? else { continue };
            let rule_keep = rule.keep_ext;
            let (stem, ext) = match a.name.rsplit_once('.') {
                Some((s, e)) if !s.is_empty() => (s.to_string(), e.to_string()),
                _ => (a.name.clone(), String::new()),
            };
            let mut base = stem.clone();
            if !rule.find.is_empty() {
                base = base.replace(&rule.find, &rule.replace);
            }
            if rule.lower {
                base = base.to_lowercase();
            }
            if rule.upper {
                base = base.to_uppercase();
            }
            let mut name = format!("{}{}{}", rule.prefix, base, rule.suffix);
            if rule.number_from > 0 {
                let n = if rule.number_pad > 0 {
                    format!("{:0width$}", seq, width = rule.number_pad)
                } else {
                    seq.to_string()
                };
                name = format!("{}{}", name, n);
                seq += 1;
            }
            let full = if !rule_keep {
                name
            } else if ext.is_empty() {
                name
            } else {
                format!("{}.{}", name, ext)
            };

            // 校验：非法字符、空名、本批重复、磁盘上已存在
            let mut err = String::new();
            let clean = full.trim();
            if clean.is_empty() {
                err = "名字为空".into();
            } else if clean.chars().any(|c| "<>:\"/\\|?*".contains(c)) {
                err = "含有不能用于文件名的字符 <>:\"/\\|?*".into();
            } else if clean != full {
                err = "首尾不能是空白".into();
            } else if !used.insert(clean.to_lowercase()) {
                err = "这一批里有重名".into();
            } else {
                let p = Path::new(&a.path);
                if let Some(parent) = p.parent() {
                    let target = parent.join(clean);
                    if target.exists() && target != p {
                        err = "目标位置已经有同名文件".into();
                    }
                }
            }
            out.push(model::RenameItem { id: *g, old_name: a.name.clone(), new_name: full, error: err });
        }
        Ok(out)
    }

    /// 真正改名字（逐条走 `FsOps::rename`，自带 ops 日志 → 可撤销）。
    /// `dirs` 里是受影响的目录，命令层拿它去刷新索引（改名不改目录内容，扫一层就够）。
    pub fn rename_apply(&mut self, items: &[(i64, String)]) -> Result<model::RenameResult, String> {
        let mut out = model::RenameResult::default();
        for (g, new_name) in items {
            let (lib_id, local) = ungid(*g);
            let Ok(l) = self.lib_mut(lib_id) else { continue };
            let Some(a) = db::asset_by_id(&l.conn, local)? else { continue };
            let p = PathBuf::from(&a.path);
            let ops = fsops::FsOps::new(&l.conn);
            match ops.rename(&p, new_name) {
                Ok(_) => {
                    out.ok += 1;
                    if let Some(parent) = p.parent() {
                        let s = parent.to_string_lossy().to_string();
                        if !out.dirs.contains(&s) {
                            out.dirs.push(s);
                        }
                    }
                }
                Err(e) => out.errors.push(format!("{}：{}", a.name, e)),
            }
        }
        Ok(out)
    }
}


/* -------------------------------------------------------------- 工具函数 */

/// 某个目录行的 `parent_id`（没有父行 / 查不到 → `None`）。
///
/// `delete_dir` / `sync_fs_dirs` 摘子树之后都要顺着父链重算计数 —— 这是唯一读 `parent_id` 的地方。
fn dir_parent(c: &rusqlite::Connection, id: i64) -> Option<i64> {
    c.query_row("SELECT parent_id FROM dirs WHERE id=?1", [id], |r| r.get(0))
        .ok()
        .flatten()
}

fn norm_path(p: &str) -> String {
    /* 0.4.24：除了统一斜杠/小写，还要**逐段折叠 `.` 与 `..`**。
       归属判定靠字符串前缀比对，不折叠的话
       `E:\素材库\..\..\Users\x\a.txt` 仍以 `e:\素材库\` 开头，
       会被误判成"库内"—— 拿着这个假归属就能对库外文件做删除/改名。
       盘符根之上的 `..`（如 `C:\..`）折叠不掉就保留：结果匹配不到任何库根，
       即"失败关闭"。UNC 根（无盘符段）同理。 */
    let s = p.replace('/', "\\");
    let s = s.strip_prefix(r"\\?\").unwrap_or(&s);
    let mut out: Vec<String> = Vec::new();
    for seg in s.split('\\') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg.eq_ignore_ascii_case("..") {
            match out.last() {
                // 前一段是盘符根（`c:`）或本身就是 `..` → 折不动，保留
                Some(last) if !last.ends_with(':') && last != ".." => {
                    out.pop();
                }
                _ => out.push("..".to_string()),
            }
        } else {
            out.push(seg.to_lowercase());
        }
    }
    out.join("\\")
}

fn norm_keep_case(p: &str) -> String {
    let s = p.replace('/', "\\");
    s.trim_end_matches('\\').to_string()
}

/// 目录 + 文件名 → 绝对路径（只在导入用户数据时用：导出文件里这两段是分开存的）。
fn join_path(dir: &str, name: &str) -> String {
    let d = norm_keep_case(dir);
    if d.is_empty() {
        name.to_string()
    } else {
        format!("{d}\\{name}")
    }
}

/// 绝对路径 → 相对 `root` 的路径（分隔符统一 `/`，zip 的口径）。
///
/// 先按原样 `strip_prefix`；大小写对不上（老索引 / 用户在资源管理器里改过名字）
/// 再按小写前缀试一次 —— 切点用**原串**的长度，并且先验 `is_char_boundary`，
/// 免得在中文路径上切进字符中间 panic。
fn rel_to(root: &str, full: &str) -> Option<String> {
    let r = norm_keep_case(root);
    let f = norm_keep_case(full);
    if let Ok(p) = Path::new(&f).strip_prefix(Path::new(&r)) {
        let s = p.to_string_lossy().replace('\\', "/");
        if !s.is_empty() {
            return Some(s);
        }
        return None;
    }
    let cut = r.len();
    if cut == 0 || cut >= f.len() || !f.is_char_boundary(cut) {
        return None;
    }
    if !f[..cut].eq_ignore_ascii_case(&r) {
        return None;
    }
    let rest = f[cut..].trim_start_matches('\\');
    if rest.is_empty() {
        None
    } else {
        Some(rest.replace('\\', "/"))
    }
}

/// 导入用户数据的结果（界面拿它拼提示；字段名按前端习惯转 camelCase）。
#[derive(Clone, Debug, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportReport {
    /// 这次新登记了几个库根（已存在的库不算）
    pub libs_added: usize,
    /// 回填了几张素材的评分 / 备注 / 来源 / 标签
    pub assets_updated: usize,
    /// 有几条在索引里找不到（旧路径 / 素材已删 / 库没挂）
    pub assets_unknown: usize,
}

/// 界面里「导入文件到当前文件夹」的结果。
#[derive(Clone, Debug, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportFilesReport {    /// 真正复制进来的文件数
    pub copied: usize,
    /// 整条跳过的源（源就在目标里 / 源就是目标本身）
    pub skipped: usize,
    /// 这次新入库的素材数（扫描前后的素材计数差）
    pub added: usize,
    /// 失败条目：`(源路径, 人话原因)`
    pub failed: Vec<(String, String)>,
}

/// 「导入 + 复制继承分类」的结果（[`App::import_files_inherit`]）。
///
/// 为什么不直接把 `inherit` 塞进 [`ImportFilesReport`]：那个结构是**前端 IPC 的合同**
/// （`source.ts` 里按字段解构），加字段就要动前端类型；继承的报告只有后端日志要读，
/// 所以包一层，命令层取 `report` 原样返回。
#[derive(Clone, Debug, Default)]
pub struct ImportFilesInherit {
    pub report: ImportFilesReport,
    /// 副本继承了几条归属（`policy` 关掉 / 源没有归属时全 0）
    pub inherit: carry::RebindReport,
}

/// 资产包清单回填的结果（评分 / 标签各还原了几张）。
#[derive(Clone, Debug, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PackageRestore {
    pub rated: usize,
    pub tagged: usize,
}


/// 整库 zip 里放软件数据的那个目录名。
///
/// 用一个带下划线的固定名字，是为了在素材堆里一眼认出来"这不是我的图"；
/// 解压后删掉它，剩下的就是干净的素材树。
pub const LIB_META_DIR: &str = "_AssetManager";

/// 清单里最多写多少条素材明细。超过就只留库级数据 ——
/// 50 万条明细序列化要几百 MB 内存，而完整数据已经在 `index.db` 里了。
const ASSET_LIST_LIMIT: usize = 20_000;

/// 分包时给中心目录 + 最后一条文件头留的余量（32 MB）。
/// 不贴 4 GB 硬撞：`ZipWriter` 越界是**报错**，宁可早一点换包。
const PART_HEADROOM: u64 = 32 * 1024 * 1024;

/// 整库 zip 的一个分片。
#[derive(Clone, Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LibraryZipPart {
    pub path: String,
    /// 文件名（给界面拼提示用，不用再切路径）
    pub name: String,
    pub files: usize,
    pub bytes: u64,
}

/// 整库 zip 的结果：分了几片、装了多少张、跳过了多少。
#[derive(Clone, Debug, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LibraryZip {
    /// 落在哪个文件夹
    pub dir: String,
    pub parts: Vec<LibraryZipPart>,
    /// 真正进包的素材数（所有分片之和）
    pub files: usize,
    /// 索引里有、磁盘上找不到的条数
    pub skipped: usize,
    /// 单个文件就超过单包上限、装不进去的条数
    pub oversized: usize,
}

/// 归并排序的比较器：**必须和 SQL 的 ORDER BY 一致**（含 id 倒序），
/// 否则跨库合并出来的页会在边界处重复或漏条。
fn cmp_assets(a: &model::Asset, b: &model::Asset, sort: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    match sort {
        "name_asc" => a
            .name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then(a.id.cmp(&b.id)),
        "size_desc" => b.size.cmp(&a.size).then(b.id.cmp(&a.id)),
        "rating_desc" => b.rating.cmp(&a.rating).then(b.id.cmp(&a.id)),
        _ => {
            let o: Ordering = b.mtime.cmp(&a.mtime).then(b.id.cmp(&a.id));
            o
        }
    }
}

/* ------------------------------------------------------------------ 灵感板
   0.8 起板的 key 是 `shelf:<id>`（见施工图 §3.7）；这里只剩"摆位 / 便签 / 关联线"
   这些**视图记忆**，与分类数据无关（读不到就按瀑布流重排，不报错）。 */

impl App {
    /// 灵感板摆位（0.1.18）：`board` = `tag:<标签>` / `snap:<快照 id>`。
    /// 只是视图记忆 —— 读不到就按瀑布流重排，不报错。
    ///
    /// AM-0014：末尾多一列 `rot`（绕盒子中心的旋转角，度；0 = 不旋转）。
    pub fn board_layout(
        &self,
        board: &str,
    ) -> Result<Vec<(i64, f64, f64, f64, f64, i64, f64)>, String> {
        reg::board_layout(&self.reg, board)
    }

    pub fn board_place(
        &self,
        board: &str,
        rows: &[(i64, f64, f64, f64, f64)],
    ) -> Result<usize, String> {
        reg::board_place(&self.reg, board, rows)
    }

    /// 只写旋转角（AM-0014）：`rows = [(gid, rot_deg), …]`，一个事务。
    /// 只 UPDATE 已摆位的行（返回受影响行数）——旋转不会凭空造出没摆过的格子。
    pub fn board_rot_put(
        &self,
        board: &str,
        rows: &[(i64, f64)],
    ) -> Result<usize, String> {
        reg::board_rot_put(&self.reg, board, rows)
    }

    /* ------ 灵感板文字便签（0.4.14） ------ */

    pub fn board_notes(&self, board: &str) -> Result<Vec<reg::BoardNoteRow>, String> {
        reg::board_notes(&self.reg, board)
    }

    /// 便签的新建/更新。`look` 传 `None` = 只挪位置，保留库里原有外观（含竖排标记）。
    #[allow(clippy::too_many_arguments)]
    pub fn board_note_put(
        &self,
        board: &str,
        nid: Option<i64>,
        x: f64,
        y: f64,
        w: f64,
        h: f64,
        text: &str,
        look: Option<(&str, f64, &str, bool, bool)>,
    ) -> Result<i64, String> {
        reg::board_note_put(&self.reg, board, nid, x, y, w, h, text, look)
    }

    pub fn board_note_del(&self, board: &str, nid: i64) -> Result<usize, String> {
        reg::board_note_del(&self.reg, board, nid)
    }

    /// 打组 / 解组（`grp == -1` 新建并返号，`<= 0` 解组）。key 正=图片 gid、负=便签 nid。
    pub fn board_group_set(&self, board: &str, keys: &[i64], grp: i64) -> Result<i64, String> {
        reg::board_group_set(&self.reg, board, keys, grp)
    }

    /* ------ 灵感板标注图层 ------ */

    /// 一块板上的全部标注（按 z 升序 = 绘制顺序）。
    pub fn board_ann(&self, board: &str) -> Result<Vec<reg::BoardAnnRow>, String> {
        reg::board_ann(&self.reg, board)
    }

    /// 落一层新标注，返回 aid。`payload` 是前端自己的向量 JSON（坐标相对本层原点）。
    #[allow(clippy::too_many_arguments)]
    pub fn board_ann_add(
        &self,
        board: &str,
        z: i64,
        kind: &str,
        payload: &str,
        x: f64,
        y: f64,
        w: f64,
        h: f64,
    ) -> Result<i64, String> {
        reg::board_ann_add(&self.reg, board, z, kind, payload, x, y, w, h)
    }

    /// 挪位置 / 换层级。payload 不动（坐标是相对本层的）。
    pub fn board_ann_update(
        &self,
        board: &str,
        aid: i64,
        x: f64,
        y: f64,
        z: i64,
    ) -> Result<usize, String> {
        reg::board_ann_update(&self.reg, board, aid, x, y, z)
    }

    pub fn board_ann_del(&self, board: &str, aid: i64) -> Result<usize, String> {
        reg::board_ann_del(&self.reg, board, aid)
    }

    pub fn board_ann_clear(&self, board: &str) -> Result<usize, String> {
        reg::board_ann_clear(&self.reg, board)
    }

    /* ------ 灵感板关联线（AM-0008） ------ */

    /// 一块板上的全部关联线（按 lid 升序）。几何不落库：控制点由两端盒子 + 侧向现算。
    pub fn board_links(&self, board: &str) -> Result<Vec<reg::BoardLinkRow>, String> {
        reg::board_links(&self.reg, board)
    }

    /// 落一条线：`lid = None` 新建（后端发号），`lid = Some` 改挂（同一行 UPSERT）。
    ///
    /// `a_t / b_t` 是锚点沿边位置：`None` = 这一端自动（最短连线），`Some(0..=1)` = 手动钉死。
    /// 侧向解析放在这里（而不是命令层）：这样 `cargo test` 能直接测到 `LinkSide::parse`，
    /// 命令层只管转发、一个判断都不做。
    #[allow(clippy::too_many_arguments)]
    pub fn board_link_put(
        &self,
        board: &str,
        lid: Option<i64>,
        a_key: i64,
        a_side: &str,
        a_t: Option<f64>,
        b_key: i64,
        b_side: &str,
        b_t: Option<f64>,
    ) -> Result<i64, String> {
        let a_side = reg::LinkSide::parse(a_side)?;
        let b_side = reg::LinkSide::parse(b_side)?;
        reg::board_link_put(&self.reg, board, lid, a_key, a_side, a_t, b_key, b_side, b_t)
    }

    /// 删一条线。
    pub fn board_link_del(&self, board: &str, lid: i64) -> Result<usize, String> {
        reg::board_link_del(&self.reg, board, lid)
    }

    /// 改一条线的颜色（AM-0014）：`color == ""` = 默认（`var(--accent)`），否则必须 `#rrggbb`。
    /// 校验在 `reg::board_link_color` 里（拒绝而不是静默兜底）。
    pub fn board_link_color(&self, board: &str, lid: i64, color: &str) -> Result<usize, String> {
        reg::board_link_color(&self.reg, board, lid, color)
    }

    /* ---------------- 移动时的归属搬运（0.8） ----------------
       0.4.5 的 `AssetCarry`（搬"标签名 / 分组名"）已随旧分类模型删除：
       分类全局一份之后归属就是 `shelf_items` 的一行，搬的是 **gid**，不搬名字。
       实现在 `carry` 模块（`capture` / `rebind_moved` / `rebind_copy`），由命令层调用；
       本文件不再有自己的搬运逻辑。 */


}

/* ------------------------------------------------------------ 标签：按库解析 */


/* ---------------------------------------------------------------- 库文件搬运 */

/// 把 SQLite 库**完整**复制一份到 `dst`（含 WAL 里的最新提交）。
///
/// 为什么不用 `fs::copy`：库跑在 WAL 模式下，最近的写还在 `-wal` 里，
/// 单拷 `.db` 会丢最后一批改动（用户看到的就是"刚打的标签没了"）。
/// `VACUUM INTO` 走 SQLite 自己的读取路径，出来的是一个干净的单文件库。
fn copy_db(src: &Path, dst: &Path) -> Result<(), String> {
    if let Some(dir) = dst.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("建目录失败：{e}"))?;
    }
    let _ = std::fs::remove_file(dst); // VACUUM INTO 要求目标不存在
    let c = db::open_raw(src)?;
    c.execute("VACUUM INTO ?1", [dst.to_string_lossy().to_string()])
        .map_err(|e| format!("复制库失败：{e}"))?;
    Ok(())
}


#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("am-app-{}-{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// 0.5.7：数据从 `%LOCALAPPDATA%` 搬到 `<exe>\data`，老数据要**复制**过去。
    /// 四条硬要求：搬用户数据、不搬程序/缓存/素材库、幂等、老目录一个字节都不删。
    #[test]
    fn migrates_legacy_default_data_once() {
        let d = tmp("migrate");
        let old = d.join("old");
        let new = d.join("install").join("data");
        std::fs::create_dir_all(old.join("libs")).unwrap();
        std::fs::write(old.join("ui-prefs.json"), b"{}").unwrap();
        std::fs::write(old.join("index.db"), b"i").unwrap();
        std::fs::write(old.join("libs").join("lib-1.db"), b"x").unwrap();
        // 这些**不该**跟着走
        std::fs::create_dir_all(old.join("EBWebView")).unwrap();
        std::fs::write(old.join("EBWebView").join("big.bin"), b"x").unwrap();
        std::fs::create_dir_all(old.join("cache").join("thumbs")).unwrap();
        std::fs::create_dir_all(old.join("screenshots")).unwrap();
        std::fs::write(old.join("assetmanager.exe"), b"x").unwrap();

        let m = migrate_from(&new, std::slice::from_ref(&old)).unwrap().expect("有老索引就要迁");
        assert_eq!(m.from, old);
        assert!(new.join("index.db").is_file(), "索引要搬过来");
        assert!(new.join("ui-prefs.json").is_file(), "界面偏好要搬过来");
        assert!(new.join("libs").join("lib-1.db").is_file(), "老库文件要搬过来");
        for skip in ["EBWebView", "cache", "screenshots", "assetmanager.exe"] {
            assert!(!new.join(skip).exists(), "{skip} 不该被搬进数据目录");
        }

        // 幂等：新目录已有 index.db → 再也不搬
        assert!(migrate_from(&new, std::slice::from_ref(&old)).unwrap().is_none());
        // 复制不是移动：老目录必须原样留着
        assert!(old.join("index.db").is_file(), "老数据一律不删");
        assert!(old.join("libs").join("lib-1.db").is_file());

        // 默认安装位置就是"新目录在老目录里面"（`%LOCALAPPDATA%\AssetManager\data`）：
        // 这种也必须能搬，而且绝不能把 `data` 自己复制进自己
        let nested_new = old.join("data");
        migrate_from(&nested_new, std::slice::from_ref(&old)).unwrap().expect("嵌套布局也要能搬");
        assert!(nested_new.join("index.db").is_file());
        assert!(!nested_new.join("data").exists(), "不许自嵌套复制");

        // 老目录里根本没有索引（例：只装过程序、从没启动过）→ 不搬，也不凭空建目录
        let empty_old = d.join("empty-old");
        std::fs::create_dir_all(&empty_old).unwrap();
        let empty_new = d.join("empty-install").join("data");
        assert!(migrate_from(&empty_new, std::slice::from_ref(&empty_old)).unwrap().is_none());
        assert!(!empty_new.exists(), "没东西可搬时不该凭空建目录");

        /* 用了自定义数据文件夹的用户：索引在 D 盘，老默认目录里**只有指针文件**。
           这条最容易漏 —— 漏了就是"升级后我的自定义目录不见了、库空了"。 */
        let ptr_old = d.join("ptr-old");
        std::fs::create_dir_all(&ptr_old).unwrap();
        std::fs::write(
            ptr_old.join("data-root.json"),
            r#"{"enabled":true,"current":"D:\\素材库数据","dirs":["D:\\素材库数据"]}"#,
        )
        .unwrap();
        let ptr_new = d.join("ptr-install").join("data");
        migrate_from(&ptr_new, std::slice::from_ref(&ptr_old))
            .unwrap()
            .expect("只有指针文件也要搬");
        assert!(ptr_new.join("data-root.json").is_file(), "指针文件必须跟过去");
        let cfg = crate::dataroot::load(&ptr_new);
        assert!(cfg.enabled, "指针里的开关要保留");
        assert_eq!(cfg.current.as_deref(), Some("D:\\素材库数据"), "自定义目录不能丢");

        let _ = std::fs::remove_dir_all(&d);
    }

    /// 拆库之后**跨库合并分页**必须不重不漏 —— 这是整个 T28 里最容易出错的一块。
    #[test]
    fn merged_paging_across_libs_is_complete() {
        let d = tmp("merge");
        let a = d.join("lib-a");
        let b = d.join("lib-b");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        for i in 0..7 {
            std::fs::write(a.join(format!("a{}.png", i)), b"x").unwrap();
            std::fs::write(b.join(format!("b{}.png", i)), b"y").unwrap();
        }
        // 故意让两边 mtime 有交叉：同一秒里写，排序靠 id 兜底
        let mut app = App::open(&d).unwrap();
        app.scan(&a.to_string_lossy(), |_| {}).unwrap();
        app.scan(&b.to_string_lossy(), |_| {}).unwrap();
        assert_eq!(app.libs.len(), 2);
        assert_eq!(app.total().unwrap(), 14);

        for sort in ["mtime_desc", "name_asc", "size_desc"] {
            let mut got: Vec<i64> = Vec::new();
            let mut cursor: Option<(i64, i64)> = None;
            for _ in 0..20 {
                let q = model::AssetQuery {
                    dir_id: None,
                    recursive: true,
                    sort: Some(sort.into()),
                    cursor,
                    limit: Some(3),
                    ..Default::default()
                };
                let rows = app.list(&q).unwrap();
                if rows.is_empty() {
                    break;
                }
                let last = rows.last().unwrap();
                cursor = Some(match sort {
                    "name_asc" => (got.len() as i64 + rows.len() as i64, last.id),
                    "size_desc" => (last.size, last.id),
                    _ => (last.mtime, last.id),
                });
                got.extend(rows.into_iter().map(|r| r.id));
            }
            assert_eq!(got.len(), 14, "{sort}：翻完必须正好 14 条，实际 {}", got.len());
            let mut uniq = got.clone();
            uniq.sort();
            uniq.dedup();
            assert_eq!(uniq.len(), 14, "{sort}：不许有重复条目");
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    /// **多库 + 筛选 + 排序的一致性**（owner 2026-12-07「各个功能都测一遍」）。
    ///
    /// 盯的是三件容易各写一套的事：
    /// · 四种排序（含 `rating_desc` —— 上面那条跨库分页测试漏了它）在**两个库合并**后
    ///   翻页完整、不重不漏；
    /// · 评分下限 / 颜色这两个筛选在多库下不会"只筛到当前库"；
    /// · 分组 / 标签筛选跨库时只返回它自己那份成员。
    #[test]
    fn filters_and_sorts_hold_across_libs() {
        let d = tmp("multi-filter");
        let la = d.join("lib-a");
        let lb = d.join("lib-b");
        for i in 0..4u8 {
            img_at(&la.join(format!("a{i}.png")), 12, 12, [200, 10, 10]);
            img_at(&lb.join(format!("b{i}.png")), 12, 12, [10, 10, 200]);
        }
        let mut app = App::open(&d).unwrap();
        app.scan(&la.to_string_lossy(), |_| {}).unwrap();
        app.scan(&lb.to_string_lossy(), |_| {}).unwrap();
        let all = app
            .list(&model::AssetQuery { limit: Some(50), ..Default::default() })
            .unwrap();
        assert_eq!(all.len(), 8, "两个库各 4 张");
        let a_ids: Vec<i64> = all
            .iter()
            .filter(|x| x.path.contains("lib-a"))
            .map(|x| x.id)
            .collect();
        let b_ids: Vec<i64> = all
            .iter()
            .filter(|x| x.path.contains("lib-b"))
            .map(|x| x.id)
            .collect();
        assert_eq!((a_ids.len(), b_ids.len()), (4, 4), "两个库的归属不能串");

        /* 评分：a 库全 5 星、b 库全 1 星 */
        app.set_rating(&a_ids, 5).unwrap();
        app.set_rating(&b_ids, 1).unwrap();
        let a_set: std::collections::HashSet<i64> = a_ids.iter().copied().collect();

        /* ① rating_desc 跨库分页：8 条一条不少，且 5 星那批排在前面 */
        let mut got: Vec<i64> = Vec::new();
        let mut cursor: Option<(i64, i64)> = None;
        for _ in 0..10 {
            let rows = app
                .list(&model::AssetQuery {
                    sort: Some("rating_desc".into()),
                    cursor,
                    limit: Some(3),
                    ..Default::default()
                })
                .unwrap();
            if rows.is_empty() {
                break;
            }
            let last = rows.last().unwrap();
            cursor = Some((last.rating as i64, last.id));
            got.extend(rows.into_iter().map(|r| r.id));
        }
        assert_eq!(got.len(), 8, "rating_desc 翻页必须正好 8 条，实际 {}", got.len());
        let mut uniq = got.clone();
        uniq.sort();
        uniq.dedup();
        assert_eq!(uniq.len(), 8, "rating_desc 不许有重复条目");
        assert!(
            got[..4].iter().all(|id| a_set.contains(id)),
            "5 星的 4 张必须排在最前，实际前四条：{:?}",
            &got[..4]
        );

        /* ② 评分下限：只要 5 星 → 正好 a 库那 4 张 */
        let five = app
            .list(&model::AssetQuery {
                min_rating: Some(5),
                limit: Some(50),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(five.len(), 4, "5 星筛选必须正好 4 张");
        assert!(five.iter().all(|x| a_set.contains(&x.id)), "5 星筛选串库了");

        /* ③ 颜色筛选：a 库标 red、b 库标 blue */
        for id in &a_ids {
            app.set_palette(*id, "", "red").unwrap();
        }
        for id in &b_ids {
            app.set_palette(*id, "", "blue").unwrap();
        }
        let red = app
            .list(&model::AssetQuery {
                color: Some("red".into()),
                limit: Some(50),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(red.len(), 4, "红色筛选必须正好 4 张");
        assert!(red.iter().all(|x| a_set.contains(&x.id)), "颜色筛选串库了");

        /* ④ 成员集合筛选（0.8：分组 / 快照 / 标签都是 shelf，走同一条 `ids` 路）：
           在 a 库放 2 张进一个分类，只能出这 2 张，且不许串到 b 库。 */
        let sh = crate::shelf::ShelfStore::create(
            app.shelf_db(),
            crate::shelf::ShelfKind::Group,
            "详情页",
            &crate::shelf::ShelfOpts::default(),
        )
        .unwrap();
        crate::shelf::ShelfStore::add_items(app.shelf_db(), sh, &a_ids[..2]).unwrap();
        // 界面拿到的是"分类成员按库拆好的 ids + 只许扫这些库"
        let in_shelf = app
            .list(&model::AssetQuery {
                ids: Some(a_ids[..2].iter().map(|g| ungid(*g).1).collect()),
                libs: Some(vec![lib_of(a_ids[0])]),
                limit: Some(50),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(in_shelf.len(), 2, "成员集合筛选必须正好 2 张");
        assert!(
            in_shelf.iter().all(|x| a_set.contains(&x.id)),
            "成员集合筛选串到别的库了"
        );
        assert_eq!(
            crate::shelf::ShelfStore::item_count(app.shelf_db(), sh).unwrap(),
            2,
            "成员行数必须与 item_cnt 一致（AC-D07）"
        );

        let _ = std::fs::remove_dir_all(&d);
    }

    /// 新建的空文件夹必须立刻出现在目录树里（owner 2026-11-19：建完看不见）。
    #[test]
    fn new_empty_folder_shows_in_tree() {
        let d = tmp("mkdir");
        let lib = d.join("lib");
        std::fs::create_dir_all(&lib).unwrap();
        let mut app = App::open(&d).unwrap();
        app.scan(&lib.to_string_lossy(), |_| {}).unwrap();
        let root = app.roots().unwrap().into_iter().next().unwrap();

        let made = {
            let ops = crate::fsops::FsOps::new(app.conn_for_path(&root.path).unwrap());
            ops.mkdir(std::path::Path::new(&root.path), "相册").unwrap()
        };
        /* 走 am_mkdir 同一条路：建完把空目录写进索引 */
        app.index_new_dir(&made.to_string_lossy(), &root.path).unwrap();

        let kids = app.tree(Some(root.id)).unwrap();
        assert!(
            kids.iter().any(|k| k.name == "相册"),
            "新建的空目录必须出现在目录树里，实际：{:?}",
            kids.iter().map(|k| &k.name).collect::<Vec<_>>()
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    /// 每个库一个文件；移除一个库只影响它自己（另一个库的素材/文件都还在）。
    #[test]
    fn split_libs_are_independent() {
        let d = tmp("split");
        let a = d.join("lib-a");
        let b = d.join("lib-b");
        std::fs::create_dir_all(a.join("sub")).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        std::fs::write(a.join("x.png"), b"x").unwrap();
        std::fs::write(a.join("sub/y.png"), b"y").unwrap();
        std::fs::write(b.join("w.png"), b"w").unwrap();

        let mut app = App::open(&d).unwrap();
        app.scan(&a.to_string_lossy(), |_| {}).unwrap();
        app.scan(&b.to_string_lossy(), |_| {}).unwrap();

        /* 0.3.9：库文件在**各自的库根**下，数据目录里不再有 libs/ */
        for root in [&a, &b] {
            let home = crate::libhome::db_for(&root.to_string_lossy());
            assert!(home.is_file(), "{} 里应该有 lib.db", root.display());
            assert_eq!(
                home.parent().map(|p| p.file_name().unwrap().to_string_lossy().to_string()),
                Some(crate::libhome::DIR.to_string()),
                "库文件必须放在 .AssetManager 里"
            );
        }
        assert!(!d.join("libs").exists(), "数据目录里不该再有 libs/（库跟着库根走）");

        // 全局 id 必须落到正确的库
        let roots = app.roots().unwrap();
        assert_eq!(roots.len(), 2);
        for r in &roots {
            let q = model::AssetQuery {
                dir_id: Some(r.id),
                recursive: true,
                limit: Some(50),
                ..Default::default()
            };
            let rows = app.list(&q).unwrap();
            assert!(rows.iter().all(|a| lib_of(a.id) == lib_of(r.id)), "素材必须属于所在库");
        }

        let removed = app.remove_lib(&a.to_string_lossy()).unwrap();
        assert!(removed >= 2);
        assert_eq!(app.libs.len(), 1);
        assert_eq!(app.total().unwrap(), 1, "只剩 B 库那张 w.png");
        // 磁盘：A 库的文件一个没动（移除库 ≠ 删文件）
        assert!(a.join("x.png").exists() && a.join("sub/y.png").exists());
        assert!(b.join("w.png").exists());
        /* 0.3.9 的关键行为变化：**移除库只摘注册，库里的 .AssetManager 原样留着**。
           以前是把库文件挪进 trash-libs，用户重新导入时等于建了个空库，
           标签评分全没（owner 2026-11-19 要求修掉的正是不这件事）。 */
        let home_a = crate::libhome::dir_for(&a.to_string_lossy());
        assert!(home_a.join(crate::libhome::DB).is_file(), "移除后库内索引必须还在");
        assert!(home_a.join("lib.json").is_file(), "库标识也要留着，重新导入才能认回旧 id");
        assert!(
            !d.join("trash-libs")
                .read_dir()
                .map(|mut r| r.next().is_some())
                .unwrap_or(false),
            "库内索引不该被搬去 trash-libs"
        );
        let _ = std::fs::remove_dir_all(&d);
    }


    fn b_id_for(app: &App, root: &std::path::Path) -> i64 {
        let want = root.to_string_lossy().to_string();
        app.roots()
            .unwrap()
            .into_iter()
            .find(|r| r.path == want)
            .map(|r| lib_of(r.id))
            .expect("库根该在")
    }

    /// 缩略图缓存每库一份（0.3.10）：生成在 `<库根>/.AssetManager/thumbs`，
    /// 老版本散在数据目录里的缓存按 `thumb_lru` 自动搬回来。
    #[test]
    fn thumbs_follow_the_library() {
        let d = tmp("thumbhome");
        let lib = d.join("lib");
        img_at(&lib.join("a.png"), 40, 40, [10, 120, 200]);

        let mut app = App::open(d.join("data")).unwrap();
        app.scan(&lib.to_string_lossy(), |_| {}).unwrap();
        let g = app
            .list(&model::AssetQuery { limit: Some(10), ..Default::default() })
            .unwrap()[0]
            .id;
        let out = app.ensure_thumb(g, 256).unwrap().expect("应当生成缩略图");
        let in_lib = app.libs[0].thumbs.file_for(&out.key);
        assert!(in_lib.is_file(), "缩略图必须落在库自己的目录里：{}", in_lib.display());
        assert!(
            crate::libhome::is_inside_home(&in_lib),
            "缩略图必须在 .AssetManager 里，不能散在库的其他地方"
        );

        /* 手造"老版本状态"：文件搬回数据目录的公共缓存 */
        let legacy_root = d.join("data").join("cache").join("thumbs");
        let legacy = thumb::ThumbStore::new(legacy_root.clone());
        let old_path = legacy.file_for(&out.key);
        std::fs::create_dir_all(old_path.parent().unwrap()).unwrap();
        std::fs::rename(&in_lib, &old_path).unwrap();
        drop(app);

        /* 再打开：应当按 thumb_lru 搬回库内 */
        let app = App::open(d.join("data")).unwrap();
        let back = app.libs[0].thumbs.file_for(&out.key);
        assert!(back.is_file(), "老缓存要搬回库内：{}", back.display());
        assert!(!old_path.is_file(), "搬完老位置不该再留一份（白占空间）");

        let _ = std::fs::remove_dir_all(&d);
    }

    /// 缓存根跟着**壳层给的目录**走（owner 2026-11-19：缓存放安装目录，别占数据目录）。
    /// 两条要点：老缓存要跟过去（不然用户白等一次重建）；目录写不进去必须退回数据目录。
    #[test]
    fn cache_follows_the_install_dir() {
        let d = tmp("cacheroot");
        let data = d.join("data");
        let cache = d.join("install").join("cache");
        std::fs::create_dir_all(data.join("cache").join("thumbs")).unwrap();
        std::fs::write(data.join("cache").join("thumbs").join("x.webp"), b"1").unwrap();

        let app = App::open_with_cache(&data, Some(cache.clone())).unwrap();
        assert_eq!(app.cache_dir, cache, "给了可写的缓存目录就必须用它");
        assert!(
            cache.join("thumbs").join("x.webp").is_file(),
            "老缓存要跟着搬过来，不能让用户白重建一次"
        );
        assert!(!data.join("cache").exists(), "搬完老目录不该留着");
        drop(app);

        /* 路径被一个文件挡住 = 写不进去 → 必须退回数据目录，而不是打不开 */
        let blocked = d.join("blocked");
        std::fs::write(&blocked, b"x").unwrap();
        let app = App::open_with_cache(&data, Some(blocked.join("cache"))).unwrap();
        assert_eq!(app.cache_dir, data.join("cache"), "不可写就要退回数据目录");

        let _ = std::fs::remove_dir_all(&d);
    }

    /* ---------------- 库元数据跟着库走（0.3.9） ----------------
       这三条是 owner 2026-11-19 提的验收点，任何一条红了都说明「数据会丢」。 */

    /// 扫描完就把索引写进 `<库根>/.AssetManager/lib.db`，而且那个目录**不许进素材列表**。
    #[test]
    fn lib_metadata_lives_in_the_library() {
        let d = tmp("home");
        let root = d.join("lib");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("a.png"), b"x").unwrap();

        let mut app = App::open(&d).unwrap();
        app.scan(&root.to_string_lossy(), |_| {}).unwrap();

        let home = crate::libhome::dir_for(&root.to_string_lossy());
        assert!(home.join(crate::libhome::DB).is_file(), "索引必须在 库根/.AssetManager/lib.db");
        assert!(home.join("lib.json").is_file(), "库标识要写进去，重新导入才认得出旧 id");

        /* 元数据目录不能被当成素材/子目录扫进来 */
        let rows = app
            .list(&model::AssetQuery { recursive: true, limit: Some(50), ..Default::default() })
            .unwrap();
        assert_eq!(rows.len(), 1, "只有 a.png，.AssetManager 不该出现在库里");
        assert!(rows.iter().all(|r| !r.name.ends_with(".db")));

        /* 库根下只允许出现这一个自家目录 */
        let extra: Vec<String> = std::fs::read_dir(&root)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.starts_with('.') && n != crate::libhome::DIR)
            .collect();
        assert!(extra.is_empty(), "库根下多出了别的自家文件：{extra:?}");

        let _ = std::fs::remove_dir_all(&d);
    }


    /// 老版本把库文件放在 `<数据目录>/libs/lib-<id>.db`：
    /// 升级后要**自动搬进库目录**，而且一条素材都不许丢。
    #[test]
    fn legacy_lib_file_is_moved_into_the_library() {
        let d = tmp("legacyhome");
        let root = d.join("lib");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("a.png"), b"x").unwrap();

        let lib_id = {
            let mut app = App::open(&d).unwrap();
            app.scan(&root.to_string_lossy(), |_| {}).unwrap();
            let id = app.libs[0].id;
            /* 先关连接再动文件：SQLite 开着的时候 Windows 不让改名 */
            drop(app);
            /* 手造"老版本布局"：库文件搬回数据目录，注册行写相对路径 */
            let home_db = crate::libhome::db_for(&root.to_string_lossy());
            let legacy_dir = d.join("libs");
            std::fs::create_dir_all(&legacy_dir).unwrap();
            let legacy = legacy_dir.join(format!("lib-{id}.db"));
            std::fs::rename(&home_db, &legacy).unwrap();
            let _ = std::fs::remove_dir_all(crate::libhome::dir_for(&root.to_string_lossy()));
            let reg = crate::reg::open(&d.join("index.db")).unwrap();
            crate::reg::add_lib(&reg, &root.to_string_lossy(), &format!("libs/lib-{id}.db"))
                .unwrap();
            id
        };

        /* 再打开一次：应当自动搬到 .AssetManager 下，素材还在 */
        let app = App::open(&d).unwrap();
        let home_db = crate::libhome::db_for(&root.to_string_lossy());
        assert!(home_db.is_file(), "老库文件必须被搬进库目录");
        assert_eq!(app.libs.len(), 1);
        assert_eq!(app.libs[0].id, lib_id, "搬运不许换 id（快照按全局 id 记）");
        assert_eq!(app.total().unwrap(), 1, "搬运后素材数不能变");

        let _ = std::fs::remove_dir_all(&d);
    }


    /* ---------------- 快照（0.12.0） ----------------
       这几条守的是**用户唯一的硬要求**：改名 / 换库之后，快照里的图还必须认得出来。
       身份是内容哈希，所以下面每一步都不看文件名、不看 id、不看路径。 */



    fn img_at(path: &std::path::Path, w: u32, h: u32, rgb: [u8; 3]) {
        if let Some(d) = path.parent() {
            std::fs::create_dir_all(d).unwrap();
        }
        // .jpg 不支持 RGBA，统一写 RGB8（PNG 写 RGB8 也一样能读）
        image::RgbImage::from_pixel(w, h, image::Rgb(rgb)).save(path).unwrap();
    }

    fn png_at(path: &std::path::Path, r: u8, g: u8, b: u8) {
        img_at(path, 6, 4, [r, g, b]);
    }

    /* ---------------- AM-0015：内置默认自动标签（5 维度） ---------------- */

    /// 内置自动标签的计数必须**跨库相加**，并且合并之后按同一口径重排
    /// （各库内部排好的顺序，计数相加之后不再成立）。
    ///
    /// 三个库都造同一种「4k 横图」，是因为跨库合并最容易错的地方就是"只算了当前库"——
    /// 那正是「侧栏写 12 张、点进去 3 张」的成因。
    #[test]
    fn auto_tags_merge_across_libs() {
        let d = tmp("autotags");
        let a = d.join("lib-a");
        let b = d.join("lib-b");
        let c = d.join("lib-c");
        img_at(&a.join("a1.png"), 4000, 3000, [200, 10, 10]);
        img_at(&a.join("a2.png"), 4000, 3000, [200, 20, 10]);
        img_at(&b.join("b1.png"), 4000, 3000, [10, 10, 200]);
        img_at(&c.join("c1.jpg"), 800, 800, [10, 200, 10]);

        let mut app = App::open(&d).unwrap();
        app.scan(&a.to_string_lossy(), |_| {}).unwrap();
        app.scan(&b.to_string_lossy(), |_| {}).unwrap();
        app.scan(&c.to_string_lossy(), |_| {}).unwrap();
        assert_eq!(app.libs.len(), 3);

        let map: std::collections::HashMap<String, i64> = app
            .auto_tags()
            .unwrap()
            .into_iter()
            .map(|t| (t.name, t.count))
            .collect();
        assert_eq!(map.get("fmt:png"), Some(&3), "三个库的 png 要相加（a 两张 + b 一张）");
        assert_eq!(map.get("fmt:jpg"), Some(&1), "c 库那张 jpg 也要在");
        assert_eq!(map.get("kind:image"), Some(&4));
        assert_eq!(map.get("place:4k"), Some(&3), "4000 长边的三张（跨库相加）");
        assert_eq!(map.get("place:sd"), Some(&1));
        assert_eq!(map.get("orient:landscape"), Some(&3));
        assert_eq!(map.get("orient:square"), Some(&1));
        assert!(map.get("place:8k").is_none(), "0 的桶不出现");

        /* 排序：维度序（fmt → kind → place → orient → size），同维度计数降序 */
        let names: Vec<String> = app.auto_tags().unwrap().into_iter().map(|t| t.name).collect();
        let rank = |s: &str| {
            ["fmt:", "kind:", "place:", "orient:", "size:"]
                .iter()
                .position(|p| s.starts_with(p))
                .unwrap()
        };
        let ranks: Vec<usize> = names.iter().map(|n| rank(n)).collect();
        assert!(
            ranks.windows(2).all(|w| w[0] <= w[1]),
            "必须按维度成段排：{names:?}"
        );
        let png = names.iter().position(|n| n == "fmt:png").unwrap();
        let jpg = names.iter().position(|n| n == "fmt:jpg").unwrap();
        assert!(png < jpg, "同维度内计数大的在前（png 3 张 > jpg 1 张）：{names:?}");
    }

    /// 内置自动标签筛选**跨库**：点开一条自动标签必须扫全部库（不是只查当前库），
    /// 且与侧栏那个数字对得上；`dir_id` 同时作废（自动标签不是"某个文件夹里"的东西）。
    #[test]
    fn auto_tag_filter_spans_all_libs() {
        let d = tmp("autotaglist");
        let a = d.join("lib-a");
        let b = d.join("lib-b");
        img_at(&a.join("a1.png"), 4000, 3000, [200, 10, 10]);
        img_at(&b.join("b1.png"), 4000, 3000, [10, 10, 200]);

        let mut app = App::open(&d).unwrap();
        app.scan(&a.to_string_lossy(), |_| {}).unwrap();
        app.scan(&b.to_string_lossy(), |_| {}).unwrap();
        /* 当前库 = a：不设 auto_tag 时"普通浏览"只列当前库（0.4.5 的隔离不能被改掉） */
        app.set_current_lib(&a.to_string_lossy()).unwrap();
        let plain = app
            .list(&model::AssetQuery { limit: Some(50), ..Default::default() })
            .unwrap();
        assert_eq!(plain.len(), 1, "普通浏览仍然只看当前库");

        /* 按内置自动标签筛 → 两个库各一张，一共 2 张（与 `auto_tags()` 的计数一致） */
        let rows = app
            .list(&model::AssetQuery {
                auto_tag: Some("place:4k".into()),
                limit: Some(50),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(rows.len(), 2, "自动标签筛选必须跨库：{}", rows.len());
        let counted = app
            .auto_tags()
            .unwrap()
            .into_iter()
            .find(|t| t.name == "place:4k")
            .map(|t| t.count)
            .unwrap_or(0);
        assert_eq!(counted, 2, "侧栏那个数字要和筛出来的条数相等");

        /* 目录条件不该参与：带着 dir_id 也一样跨库（前端传 dirId，后端清掉） */
        let dir_a = app.tree(None).unwrap().into_iter().find(|n| n.name == "lib-a").unwrap();
        let rows = app
            .list(&model::AssetQuery {
                dir_id: Some(dir_a.id),
                recursive: true,
                auto_tag: Some("place:4k".into()),
                limit: Some(50),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(rows.len(), 2, "自动标签 + 目录：目录条件作废，仍按全库筛");

        /* 非法自动标签 → 空结果（不是"不筛"） */
        let rows = app
            .list(&model::AssetQuery {
                auto_tag: Some("nope:x".into()),
                limit: Some(50),
                ..Default::default()
            })
            .unwrap();
        assert!(rows.is_empty(), "非法自动标签必须是空结果");
    }





    /* ---------------- 快照筛选 / 合并（0.1.18，P2.9） ---------------- */





    /// 导入用户数据（双击 `.L-AssetManager`）：**只合并不删**。
    ///
    /// 断言三件事：① 已有素材一条都不少；② 评分按「目录+文件名」回填回来；
    /// ③ 库里没有的路径只计数、不新建行（索引归扫描管）。
    #[test]
    fn import_userdata_merges_without_deleting() {
        let d = tmp("import-userdata");
        let lib = d.join("lib");
        std::fs::create_dir_all(&lib).unwrap();
        std::fs::write(lib.join("a.png"), b"x").unwrap();
        std::fs::write(lib.join("b.png"), b"y").unwrap();
        let mut app = App::open(&d).unwrap();
        app.scan(&lib.to_string_lossy(), |_| {}).unwrap();

        let rows = app
            .list(&model::AssetQuery {
                recursive: true,
                limit: Some(10),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(rows.len(), 2);
        let a_id = rows.iter().find(|r| r.name == "a.png").unwrap().id;
        app.set_rating(&[a_id], 5).unwrap();
        let exported = app.export_userdata(None).unwrap();

        /* 模拟"重扫过索引 / 换了台机器"：评分先清掉，再导回来 */
        app.set_rating(&[a_id], 0).unwrap();
        assert_eq!(app.asset(a_id).unwrap().unwrap().rating, 0);

        let r = app.import_userdata(&exported).unwrap();
        assert_eq!(r.libs_added, 0, "库本来就在，不该重复登记");
        assert_eq!(r.assets_updated, 1, "只有 a.png 带用户数据");
        assert_eq!(app.total().unwrap(), 2, "导入绝不能删素材");
        assert_eq!(app.asset(a_id).unwrap().unwrap().rating, 5, "评分要回填");

        /* 塞一条索引里没有的路径：只算"找不到"，不能凭空建行 */
        let ghost = serde_json::json!({
            "app": "AssetManager",
            "libs": [lib.to_string_lossy()],
            "assets": [{ "dir": lib.to_string_lossy(), "name": "ghost.png", "rating": 3 }],
        });
        let r2 = app.import_userdata(&ghost.to_string()).unwrap();
        assert_eq!(r2.assets_unknown, 1);
        assert_eq!(app.total().unwrap(), 2, "找不到的条目不许新建");

        let _ = std::fs::remove_dir_all(&d);
    }

    /// 界面导入（任意格式）：复制进来、同名另起名字、目录合并、源文件不动。
    #[test]
    fn import_files_copies_and_renames_on_collision() {
        let d = tmp("import-files");
        let lib = d.join("lib");
        std::fs::create_dir_all(lib.join("kit")).unwrap();
        std::fs::write(lib.join("a.png"), b"old").unwrap();
        std::fs::write(lib.join("kit").join("keep.png"), b"keep").unwrap();
        let mut app = App::open(&d).unwrap();
        app.scan(&lib.to_string_lossy(), |_| {}).unwrap();

        let outside = d.join("downloads");
        std::fs::create_dir_all(outside.join("kit").join("nested")).unwrap();
        let src_a = outside.join("a.png");
        let src_b = outside.join("b.jpg");
        let src_c = outside.join("c.txt");
        std::fs::write(&src_a, b"new").unwrap();
        std::fs::write(&src_b, b"bbb").unwrap();
        std::fs::write(&src_c, b"ccc").unwrap();
        std::fs::write(outside.join("kit").join("p.png"), b"ppp").unwrap();
        std::fs::write(outside.join("kit").join("nested").join("q.png"), b"qqq").unwrap();

        let r = app
            .import_files(
                &[src_a.clone(), src_b.clone(), src_c.clone(), outside.join("kit")],
                &lib,
            )
            .unwrap();
        assert_eq!(r.copied, 5, "3 个散文件 + kit 里的 2 个");
        assert!(r.failed.is_empty(), "不该有失败：{:?}", r.failed);
        assert!(r.added >= 4, "子目录里的新文件也要入库，实际 {} 条", r.added);

        /* 同名不覆盖：老的那张还在，新来的变成 a (2).png */
        assert_eq!(std::fs::read(lib.join("a.png")).unwrap(), b"old");
        assert_eq!(std::fs::read(lib.join("a (2).png")).unwrap(), b"new");
        /* 同名目录合并：原有的 keep.png 没被动，新文件进了同一个 kit */
        assert_eq!(std::fs::read(lib.join("kit").join("keep.png")).unwrap(), b"keep");
        assert_eq!(std::fs::read(lib.join("kit").join("p.png")).unwrap(), b"ppp");
        assert_eq!(
            std::fs::read(lib.join("kit").join("nested").join("q.png")).unwrap(),
            b"qqq"
        );
        /* 复制不是移动：源文件还留在原地 */
        assert!(src_a.is_file());

        let _ = std::fs::remove_dir_all(&d);
    }

    /// 路径写法不一致（`C:/x/y` vs `C:\x\y`）时，导入**不能**多插一行目录、
    /// 更不能把它挂成树根 —— 实测过的 bug：侧栏多出一个孤儿目录，两个行指向同一个文件夹。
    #[test]
    fn import_files_reuses_the_indexed_dir_row() {
        let d = tmp("import-path-style");
        let lib = d.join("lib");
        let sub = lib.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("a.png"), b"old").unwrap();
        let mut app = App::open(&d).unwrap();
        app.scan(&lib.to_string_lossy(), |_| {}).unwrap();
        let lib_id = app.libs[0].id;
        let before = db::dir_count(&app.lib(lib_id).unwrap().conn).unwrap();

        let src = d.join("src");
        std::fs::create_dir_all(&src).unwrap();
        let new_png = src.join("b.png");
        std::fs::write(&new_png, b"new").unwrap();

        /* 故意用正斜杠写法（资源管理器 / CLI / 某些前端路径就是这样） */
        let dest_slash = sub.to_string_lossy().replace('\\', "/");
        let r = app
            .import_files(&[new_png], std::path::Path::new(&dest_slash))
            .unwrap();
        assert_eq!(r.copied, 1);
        assert!(r.added >= 1, "新文件要入库，实际 {} 条", r.added);

        let after = db::dir_count(&app.lib(lib_id).unwrap().conn).unwrap();
        assert_eq!(after, before, "同一个文件夹不能因为斜杠写法不同多出一行目录");
        assert!(sub.join("b.png").is_file());

        let _ = std::fs::remove_dir_all(&d);
    }

    /// 目标不在任何库里 → 直接拒绝（不信任前端传的路径）。
    #[test]
    fn import_files_rejects_outside_library() {
        let d = tmp("import-outside");
        let lib = d.join("lib");
        std::fs::create_dir_all(&lib).unwrap();
        let mut app = App::open(&d).unwrap();
        app.scan(&lib.to_string_lossy(), |_| {}).unwrap();

        let outside = d.join("elsewhere");
        std::fs::create_dir_all(&outside).unwrap();
        let src = outside.join("x.png");
        std::fs::write(&src, b"x").unwrap();

        let e = app
            .import_files(&[src.clone()], &outside)
            .unwrap_err();
        assert!(e.contains("不在素材库里"), "{e}");
        assert!(!outside.join("x (2).png").exists(), "拒绝了就一个字节都不该复制");
        assert_eq!(std::fs::read(&src).unwrap(), b"x");

        let _ = std::fs::remove_dir_all(&d);
    }


    /// 包里的 `manifest.json` 不能变成素材（否则用户库里会多一个 json 条目）。
    #[test]
    fn package_manifest_is_not_indexed() {
        let d = tmp("pkg-manifest");
        let lib = d.join("lib");
        std::fs::create_dir_all(&lib).unwrap();
        std::fs::write(lib.join("only.png"), b"x").unwrap();
        let mut app = App::open(&d).unwrap();
        app.scan(&lib.to_string_lossy(), |_| {}).unwrap();

        let zip = d.join("one.F-AssetManager");
        app.export_package(&lib.to_string_lossy(), &zip).unwrap();
        let dest = d.join("restored");
        let (files, _manifest) = pack::unzip_package(&zip, &dest).unwrap();
        assert_eq!(files, 1);
        assert!(!dest.join("manifest.json").exists());

        let mut app2 = App::open(d.join("data3")).unwrap();
        app2.scan(&dest.to_string_lossy(), |_| {}).unwrap();
        let rows = app2
            .list(&model::AssetQuery {
                recursive: true,
                limit: Some(10),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(rows.len(), 1, "素材数必须等于包内图片数");
        assert!(rows.iter().all(|r| r.name != "manifest.json"));

        let _ = std::fs::remove_dir_all(&d);
    }

    /// 整库 zip（人可读版）：超过单包上限要自动分片、每片都能独立解开，
    /// 软件数据只待在 `_AssetManager/` 里，绝不散到素材区。
    #[test]
    fn library_zip_splits_and_keeps_meta_apart_from_assets() {
        let d = tmp("lib-zip");
        let lib = d.join("我的库");
        std::fs::create_dir_all(lib.join("色彩")).unwrap();
        for i in 0..5 {
            std::fs::write(lib.join(format!("p{i}.png")), vec![i as u8; 9_000]).unwrap();
        }
        std::fs::write(lib.join("色彩").join("deep.png"), vec![7u8; 9_000]).unwrap();

        let mut app = App::open(&d).unwrap();
        app.scan(&lib.to_string_lossy(), |_| {}).unwrap();

        let out_dir = d.join("out");
        std::fs::create_dir_all(&out_dir).unwrap();
        let idx = d.join("lib-index.db");
        std::fs::write(&idx, b"fake-index").unwrap();

        /* 每片只给 20 KB：一张 9 KB，光清单 + 一张就快满了，必然分片 */
        let out = app
            .export_library_zip(
                &lib.to_string_lossy(),
                &out_dir,
                "我的库-20261120",
                20_000,
                100,
                Some(&idx),
            )
            .unwrap();
        assert_eq!(out.files, 6, "六张都要进包");
        assert!(out.parts.len() >= 2, "20 KB 装 6 张 9 KB 的图，必须分片");
        assert!(out.parts.iter().all(|p| p.files > 0), "不许出现空片");
        assert_eq!(
            out.parts.iter().map(|p| p.files).sum::<usize>(),
            6,
            "所有分片加起来正好六张，不重不漏"
        );
        assert!(
            out.parts[0].name.ends_with("-part1.zip"),
            "多片时带 part 序号：{}",
            out.parts[0].name
        );

        /* 每一片都得是**能独立解开**的合法 zip */
        let mut seen = 0usize;
        for (n, part) in out.parts.iter().enumerate() {
            let dest = d.join(format!("unzip-{n}"));
            let files = pack::unzip_stored(std::path::Path::new(&part.path), &dest).unwrap();
            assert!(
                dest.join(LIB_META_DIR).join("manifest.json").is_file(),
                "第 {} 片必须带清单",
                n + 1
            );
            assert!(!dest.join("manifest.json").exists(), "清单不许散在素材区");
            if n == 0 {
                assert!(
                    dest.join(LIB_META_DIR).join("index.db").is_file(),
                    "part1 要带库索引副本"
                );
            } else {
                assert!(
                    !dest.join(LIB_META_DIR).join("index.db").exists(),
                    "索引只放 part1，几十 MB 不重复装"
                );
            }
            seen += files;
        }
        /* 6 张图 + 每片一份清单 + part1 的 index.db */
        assert_eq!(seen, 6 + out.parts.len() + 1);

        /* 层级保留：子目录里的图解出来还在子目录里 */
        assert!(
            (0..out.parts.len()).any(|n| d
                .join(format!("unzip-{n}"))
                .join("色彩")
                .join("deep.png")
                .is_file()),
            "「色彩/deep.png」的层级要保留"
        );

        /* 把解出来的东西再当库扫一遍：`_AssetManager/` 必须整个跳过，
           否则用户"把包解压回库里"会凭空多出 manifest.json / index.db 两条素材 */
        let dest = d.join("unzip-0");
        let mut app2 = App::open(d.join("data-scan")).unwrap();
        app2.scan(&dest.to_string_lossy(), |_| {}).unwrap();
        let rows2 = app2
            .list(&model::AssetQuery {
                recursive: true,
                limit: Some(50),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            rows2.len(),
            out.parts[0].files,
            "只该索引素材，元数据目录一条都不能进"
        );
        assert!(
            rows2
                .iter()
                .all(|r| r.name != "manifest.json" && r.name != "index.db"),
            "元数据文件名不该出现在素材列表里"
        );

        let _ = std::fs::remove_dir_all(&d);
    }



    /// 0.4.24：**归属判定对 `..` 失败关闭**——含 `..` 段的路径一律不算库内，
    /// norm_path 也要把 `..` 折叠掉，防止 `E:\库\..\..\Users\x` 骗过前缀比对。
    #[test]
    fn lib_for_path_rejects_dotdot() {
        let d = tmp("libdotdot");
        let root = d.join("库A");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("a.png"), b"A").unwrap();

        let mut app = App::open(d.join("data")).unwrap();
        app.scan(&root.to_string_lossy(), |_| {}).unwrap();

        // 正常路径：在库内
        let inside = root.join("a.png").to_string_lossy().to_string();
        assert!(app.lib_for_path(&inside).is_some(), "库内路径应命中");

        // `..` 伪装：字符串上以库根开头，实际指到库外 → 必须拒绝
        let trick = format!("{}\\..\\..\\Windows\\Temp\\x.txt", root.to_string_lossy());
        assert!(
            app.lib_for_path(&trick).is_none(),
            "含 .. 的路径必须拒绝，实际命中了"
        );

        // norm_path 折叠语义：E:\库\子\..\图 与 E:\库\图 等价
        assert_eq!(
            norm_path(&format!("{}\\子\\..\\图", root.to_string_lossy())),
            norm_path(&format!("{}\\图", root.to_string_lossy()))
        );
        // 根之上的 .. 折叠不掉 → 保留（匹配不到任何库根 = 失败关闭）
        assert!(norm_path("C:\\..").contains(".."));

        let _ = std::fs::remove_dir_all(&d);
    }

    /// 0.4.5：用户数据按库导 —— `libs` 只含被导的那个根，别的库一行都不许出现。
    #[test]
    fn userdata_exports_only_the_chosen_library() {
        let d = tmp("ud-one");
        let a = d.join("库A");
        let b = d.join("库B");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        std::fs::write(a.join("a.png"), b"A").unwrap();
        std::fs::write(b.join("b.png"), b"B").unwrap();

        let mut app = App::open(d.join("data")).unwrap();
        app.scan(&a.to_string_lossy(), |_| {}).unwrap();
        app.scan(&b.to_string_lossy(), |_| {}).unwrap();
        let a_id = app.lib_for_path(&a.to_string_lossy()).unwrap();

        /* 导出只带"人写的东西"（评分/备注/来源/标签），所以 A 得先有一张打过分的 */
        app.set_current_lib(&a.to_string_lossy()).unwrap();
        let gid = app
            .list(&model::AssetQuery { limit: Some(10), ..Default::default() })
            .unwrap()
            .into_iter()
            .find(|r| r.name == "a.png")
            .expect("a.png 要扫进来")
            .id;
        app.set_rating(&[gid], 4).unwrap();

        let one: serde_json::Value =
            serde_json::from_str(&app.export_userdata(Some(a_id)).unwrap()).unwrap();
        assert_eq!(one["libs"].as_array().unwrap().len(), 1, "只能有被导库那一个根");
        assert_eq!(one["assets"].as_array().unwrap().len(), 1, "只能有它的素材");

        let all: serde_json::Value =
            serde_json::from_str(&app.export_userdata(None).unwrap()).unwrap();
        assert_eq!(all["libs"].as_array().unwrap().len(), 2, "None 仍是全库（命令行/测试用）");

        let _ = std::fs::remove_dir_all(&d);
    }

    /* ---------------- AM-0017：外部删/建文件夹后的目录级索引对账 ---------------- */

    /// 外部（资源管理器）删掉素材库里的文件夹之后，索引要跟着把那一棵子树删掉 ——
    /// 否则侧栏树读的是 `dirs` 表，被删的文件夹会一直显示着（owner 报的就是这条）。
    ///
    /// 三条路径都要成立：
    /// ① 事件给的是**父目录**（最常见：被删的路径已经不是目录了，`watch` 取的是它的 parent）；
    /// ② 事件直接给到被删目录自己（有些来源会这么报）；
    /// ③ 外部**新建**的文件夹要补进来，而且必须挂在父目录下面，**不许变成新的库根**。
    #[test]
    fn sync_fs_dirs_reconciles_external_deletes_and_new_dirs() {
        let d = tmp("fssync");
        let lib = d.join("lib");
        let keep = lib.join("keep");
        let gone = lib.join("gone");
        let deep = gone.join("deep");
        std::fs::create_dir_all(&keep).unwrap();
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::write(keep.join("a.png"), b"x").unwrap();
        std::fs::write(gone.join("b.png"), b"x").unwrap();
        std::fs::write(deep.join("c.png"), b"x").unwrap();

        let mut app = App::open(&d).unwrap();
        app.scan(&lib.to_string_lossy(), |_| {}).unwrap();
        assert_eq!(app.total().unwrap(), 3, "三张图都进了索引");
        let roots = app.tree(None).unwrap();
        assert_eq!(roots.len(), 1, "只有一个库根");
        let root_id = roots[0].id;
        assert_eq!(roots[0].asset_cnt, 3);

        /* ① 外部删掉整棵 `gone`（含 `deep`）→ 事件到的是父目录（= 库根） */
        std::fs::remove_dir_all(&gone).unwrap();
        let st = app.sync_fs_dirs(&[lib.to_string_lossy().to_string()]).unwrap();
        assert_eq!(st.removed_dirs, 1, "被删的那一个子目录要清掉");
        assert_eq!(st.removed_assets, 2, "gone 子树里两张图跟着删");
        assert_eq!(app.total().unwrap(), 1, "只剩 keep/a.png");
        let kids = app.tree(Some(root_id)).unwrap();
        assert_eq!(kids.len(), 1, "侧栏里那个文件夹必须消失");
        assert_eq!(kids[0].name, "keep");
        assert_eq!(app.tree(None).unwrap()[0].asset_cnt, 1, "库根计数要跟着减");

        /* ② 外部新建一个文件夹（里面有一张图）→ 事件给的是**新目录自己的路径** */
        let fresh = lib.join("fresh");
        std::fs::create_dir_all(&fresh).unwrap();
        std::fs::write(fresh.join("d.png"), b"x").unwrap();
        let st = app.sync_fs_dirs(&[fresh.to_string_lossy().to_string()]).unwrap();
        assert_eq!(st.dirs, 1, "新目录对账过一层");
        assert_eq!(app.tree(None).unwrap().len(), 1, "**不许**变成新的库根");
        let kids = app.tree(Some(root_id)).unwrap();
        assert!(
            kids.iter().any(|k| k.name == "fresh"),
            "外部新建的文件夹要出现在树里：{:?}",
            kids.iter().map(|k| k.name.clone()).collect::<Vec<_>>()
        );
        assert_eq!(app.total().unwrap(), 2, "新文件夹里的图也要进来");

        /* ③ 事件直接给到被删目录自己（路径已经不是目录了）→ 同样要删干净 */
        std::fs::remove_dir_all(&fresh).unwrap();
        let st = app.sync_fs_dirs(&[fresh.to_string_lossy().to_string()]).unwrap();
        assert_eq!(st.removed_dirs, 1);
        assert_eq!(st.removed_assets, 1);
        assert_eq!(app.total().unwrap(), 1);
        assert!(
            !app.tree(Some(root_id)).unwrap().iter().any(|k| k.name == "fresh"),
            "被删的目录不许留在树里"
        );

        /* 噪声输入：不在任何库里的路径 / 空串 / 重复路径 → 什么都不做，也不报错 */
        let noise = vec![
            String::new(),
            "   ".to_string(),
            d.join("nowhere").to_string_lossy().to_string(),
            lib.to_string_lossy().to_string(),
            lib.to_string_lossy().to_string(),
        ];
        let st = app.sync_fs_dirs(&noise).unwrap();
        assert_eq!(st.removed_dirs, 0, "库外的路径一律不认（更不许删东西）");
        assert_eq!(st.removed_assets, 0);
        assert_eq!(app.total().unwrap(), 1, "重复的库根只对账一次，也不许删东西");

        /* `dir_node`：还在的取得到（id / parent_id 都换成**全局** id），没有的给 None */
        let n = app.dir_node(root_id).unwrap().expect("库根还在");
        assert_eq!(n.name, "lib");
        let kid_id = app.tree(Some(root_id)).unwrap()[0].id;
        let k = app.dir_node(kid_id).unwrap().expect("子目录还在");
        assert_eq!(k.parent_id, Some(root_id), "parent_id 也要是全局 id");
        assert!(app.dir_node(root_id + 99999).unwrap().is_none(), "不存在的目录 → None");

        let _ = std::fs::remove_dir_all(&d);
    }

    /// P17-DEF-1（AM-0017 QA 复验）：外部删掉**某个目录下唯一/最后一个子目录**之后，
    /// 侧栏那个计数（`dirs.cnt_all`）必须跟着减 —— 行和素材都删对了，只有数字不动。
    ///
    /// 为什么单列一条：`db::sync_dir` 里那次 `recalc_dir_chain` 的触发条件是
    /// 「本层文件有增删 或 `old_child_cnt != new_child_cnt`」。`child_cnt` 是**缓存列**
    /// （由 `sync_dir` 一处维护，扫描时还是"先算数、后插子行"的顺序），完全可能是旧值；
    /// 一旦旧值是 0、删掉最后一个子目录后新值也是 0 → **0 == 0 → 永不重算**。
    /// 所以 `sync_fs_dirs` 必须自己无条件重算，不能指望 `sync_dir` 顺手救
    /// （本测试用下面那一句 SQL 把缓存列摆成 QA 实测到的那个状态：0）。
    #[test]
    fn sync_fs_dirs_refreshes_dir_counts_after_delete_and_create() {
        let d = tmp("fscount");
        let lib = d.join("lib");
        let beta = lib.join("beta");
        let inner = beta.join("inner");
        let alpha = lib.join("alpha");
        std::fs::create_dir_all(&inner).unwrap();
        std::fs::create_dir_all(&alpha).unwrap();
        /* beta 自己 1 张 + inner 1 张（= QA 复现里的 beta 2 张）；alpha 2 张 */
        img_at(&beta.join("b1.png"), 8, 8, [10, 10, 200]);
        img_at(&inner.join("i1.png"), 8, 8, [10, 200, 10]);
        img_at(&alpha.join("a1.png"), 8, 8, [200, 10, 10]);
        img_at(&alpha.join("a2.png"), 8, 8, [200, 20, 10]);

        let mut app = App::open(&d).unwrap();
        app.scan(&lib.to_string_lossy(), |_| {}).unwrap();
        let root = app.tree(None).unwrap().remove(0);
        assert_eq!(root.asset_cnt, 4, "初始：beta 2 + alpha 2");
        let kids = app.tree(Some(root.id)).unwrap();
        let beta_row = kids.iter().find(|k| k.name == "beta").unwrap();
        let alpha_row = kids.iter().find(|k| k.name == "alpha").unwrap();
        assert_eq!(beta_row.asset_cnt, 2, "beta 自己 1 张 + inner 1 张");
        assert_eq!(alpha_row.asset_cnt, 2);
        let beta_id = beta_row.id;
        /* 把缓存列摆成 QA 实测到的状态（beta.child_cnt = 0，尽管它有一个子目录 inner）：
           这样删掉 inner 之后 `old_child_cnt(0) == new_child_cnt(0)` →
           `sync_dir` 那条触发条件不成立，只有 `sync_fs_dirs` 自己无条件重算才救得回来。
           （不加这一句的话，`old 1 != new 0` 会让 `sync_dir` 顺手重算，掩盖缺陷。） */
        {
            let conn = &app.libs[0].conn;
            let local = app.tree(Some(root.id)).unwrap();
            assert!(local.iter().any(|k| k.id == beta_id));
            conn.execute(
                "UPDATE dirs SET child_cnt = 0 WHERE path = ?1",
                rusqlite::params![beta.to_string_lossy().to_string()],
            )
            .unwrap();
        }

        /* 外部删掉 `beta/inner`（事件落在父目录 `beta`）→ beta 2→1、根 4→3 */
        std::fs::remove_dir_all(&inner).unwrap();
        let st = app.sync_fs_dirs(&[beta.to_string_lossy().to_string()]).unwrap();
        assert_eq!(st.removed_dirs, 1, "inner 那一棵子树要清掉");
        assert_eq!(st.removed_assets, 1);
        assert_eq!(app.total().unwrap(), 3, "素材总数 4→3");

        let kids = app.tree(Some(root.id)).unwrap();
        let beta_row = kids.iter().find(|k| k.name == "beta").unwrap();
        let alpha_row = kids.iter().find(|k| k.name == "alpha").unwrap();
        assert_eq!(beta_row.asset_cnt, 1, "**beta 的计数必须跟着减到 1**（P17-DEF-1 的正题）");
        assert_eq!(alpha_row.asset_cnt, 2, "没动过的兄弟目录不许被带偏");
        assert_eq!(app.tree(None).unwrap()[0].asset_cnt, 3, "库根 4→3");
        assert!(!beta_row.has_children, "inner 删掉后 beta 不再有孩子");
        let beta_node = app.dir_node(beta_row.id).unwrap().unwrap();
        assert_eq!(beta_node.child_cnt, 0, "child_cnt 与真实子目录数一致");
        assert_eq!(beta_node.asset_cnt, 1);
        assert!(app.tree(Some(beta_row.id)).unwrap().is_empty(), "beta 展开后是空的");

        /* 再删同级 alpha（2 张）：根 3→1（不能沿用一个旧的 cnt_all） */
        std::fs::remove_dir_all(&alpha).unwrap();
        let st = app.sync_fs_dirs(&[lib.to_string_lossy().to_string()]).unwrap();
        assert_eq!(st.removed_dirs, 1);
        assert_eq!(st.removed_assets, 2);
        assert_eq!(app.total().unwrap(), 1);
        assert_eq!(app.tree(None).unwrap()[0].asset_cnt, 1, "库根 3→1");
        assert_eq!(
            app.tree(Some(root.id)).unwrap().iter().map(|k| k.asset_cnt).sum::<i64>(),
            1,
            "子目录行的计数之和 == 根自己的计数"
        );

        /* 外部**新建**一个带文件的目录 → 计数要加进来（补行也要让父计数对） */
        let fresh = beta.join("fresh");
        std::fs::create_dir_all(&fresh).unwrap();
        img_at(&fresh.join("f1.png"), 8, 8, [1, 2, 3]);
        img_at(&fresh.join("f2.png"), 8, 8, [4, 5, 6]);
        /* 事件落在**新目录自己**那条路径上（notify 就是这么报的） */
        let _ = app.sync_fs_dirs(&[fresh.to_string_lossy().to_string()]).unwrap();
        let kids = app.tree(Some(root.id)).unwrap();
        let beta_row = kids.iter().find(|k| k.name == "beta").unwrap();
        assert_eq!(beta_row.asset_cnt, 3, "beta = 自己的 1 张 + fresh 的 2 张");
        assert!(beta_row.has_children, "新目录补行后 beta 又有孩子了");
        assert_eq!(app.dir_node(beta_row.id).unwrap().unwrap().child_cnt, 1);
        assert_eq!(app.tree(None).unwrap()[0].asset_cnt, 3, "库根 1→3");

        let _ = std::fs::remove_dir_all(&d);
    }

    /* ---------------- AM-0025：删除子文件夹（整夹进系统回收站 + 摘索引） ---------------- */

    /// 钉住 AC-25-7：越界一律拒绝（失败关闭）—— 一律 `Err`，且**磁盘与索引一个字节都不动**。
    /// 覆盖：库外路径 / 含 `..` / 库根 / 内置库根 / 不是目录且无行。
    #[test]
    fn delete_dir_refuses_outside_root_and_non_dir() {
        let d = tmp("deldirneg");
        let lib = d.join("lib");
        let sub = lib.join("sub");
        let outside = d.join("outside");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(sub.join("a.png"), b"x").unwrap();

        let mut app = App::open(d.join("data")).unwrap();
        app.scan(&lib.to_string_lossy(), |_| {}).unwrap();
        /* 内置库根：壳层在启动时注入进来（core 只认结果，见 `builtin_roots`） */
        app.set_builtin_roots(vec![lib.to_string_lossy().to_string()]);

        /* ① 不在任何库里 */
        let e = app.delete_dir(&outside.to_string_lossy()).unwrap_err();
        assert!(e.contains("不属于任何素材库"), "库外路径必须被拒：{e}");
        assert!(outside.is_dir(), "被拒的路径不许被碰");

        /* ② 含 `..` 段（哪怕折叠后看着在库内） */
        let tricky = format!("{}\\sub\\..\\..\\outside", lib.to_string_lossy());
        let e = app.delete_dir(&tricky).unwrap_err();
        assert!(e.contains("路径非法"), "含 `..` 的路径必须被拒：{e}");

        /* ③ 库根（用户库根 + 内置库根都不许删） */
        let e = app.delete_dir(&lib.to_string_lossy()).unwrap_err();
        assert!(e.contains("素材库根目录"), "库根必须被拒：{e}");
        assert!(lib.is_dir() && sub.is_dir(), "库根与子目录都必须还在盘上");
        let e = app.delete_dir(&format!("{}\\", lib.to_string_lossy())).unwrap_err();
        assert!(e.contains("素材库根目录"), "末尾带反斜杠的库根同样被拒：{e}");

        /* ④ 不是目录、索引里也没有这一行 → 拒绝（不是 Gone） */
        let ghost = lib.join("nope");
        let e = app.delete_dir(&ghost.to_string_lossy()).unwrap_err();
        assert!(e.contains("不是目录"), "不存在的路径且无索引行必须被拒：{e}");

        /* 全程索引没动：sub 还在，素材还在 */
        assert_eq!(app.total().unwrap(), 1);
        let root = app.tree(None).unwrap().remove(0);
        assert!(app.tree(Some(root.id)).unwrap().iter().any(|k| k.name == "sub"));

        let _ = std::fs::remove_dir_all(&d);
    }

    /// 钉住 AC-25-3 / AC-25-4：成功路径走系统回收站（目录从盘上消失）→ 才摘索引 →
    /// 父链计数跟上。含**非空 + 嵌套**（一次进回收站的是整棵子树）。
    #[test]
    fn delete_dir_trashes_subfolder_then_purges_index() {
        let d = tmp("deldiroid");
        let lib = d.join("lib");
        let target = lib.join("target");
        let deep = target.join("deep");
        let keep = lib.join("keep");
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::create_dir_all(&keep).unwrap();
        std::fs::write(target.join("a.png"), b"x").unwrap();
        std::fs::write(deep.join("b.png"), b"x").unwrap();
        std::fs::write(keep.join("c.png"), b"x").unwrap();

        let mut app = App::open(d.join("data")).unwrap();
        app.scan(&lib.to_string_lossy(), |_| {}).unwrap();
        assert_eq!(app.total().unwrap(), 3);
        let root = app.tree(None).unwrap().remove(0);
        assert_eq!(root.asset_cnt, 3);

        let out = app.delete_dir(&target.to_string_lossy()).unwrap();
        assert_eq!(
            out,
            DirDelete::Deleted { name: "target".to_string() },
            "成功要回 Deleted + 名字（前端 toast 用它）"
        );
        /* 磁盘：整棵子树被回收站搬走（非空 + 嵌套）；同级目录不受影响 */
        assert!(!target.exists(), "被删目录必须已不在原路径");
        assert!(keep.join("c.png").is_file(), "同级目录的文件一个都不能动");
        /* 索引：该子树的行一起没了，父链计数重算 */
        assert_eq!(app.total().unwrap(), 1, "只剩 keep/c.png");
        let kids = app.tree(Some(root.id)).unwrap();
        assert_eq!(kids.len(), 1, "被删目录的行必须从树里消失");
        assert_eq!(kids[0].name, "keep");
        assert_eq!(app.tree(None).unwrap()[0].asset_cnt, 1, "库根计数要跟着减");

        let _ = std::fs::remove_dir_all(&d);
    }

    /// 钉住 AC-25-5：陈旧行（磁盘上已经没了，索引里还有行）→ **不是失败**，只摘索引。
    #[test]
    fn delete_dir_vanished_dir_only_purges_index() {
        let d = tmp("deldirgone");
        let lib = d.join("lib");
        let target = lib.join("stale");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("a.png"), b"x").unwrap();

        let mut app = App::open(d.join("data")).unwrap();
        app.scan(&lib.to_string_lossy(), |_| {}).unwrap();
        let root = app.tree(None).unwrap().remove(0);
        assert_eq!(root.asset_cnt, 1);

        /* 外部先把它删了（模拟 owner 截图 2 里那几条陈旧行） */
        std::fs::remove_dir_all(&target).unwrap();

        let out = app.delete_dir(&target.to_string_lossy()).unwrap();
        assert_eq!(out, DirDelete::Gone { name: "stale".to_string() });
        assert!(app.tree(Some(root.id)).unwrap().is_empty(), "陈旧行必须被摘掉");
        assert_eq!(app.total().unwrap(), 0, "对应素材行一起摘掉");
        assert_eq!(app.tree(None).unwrap()[0].asset_cnt, 0, "父链计数要重算");

        /* 幂等：再点一次 → 索引里已经没有这一行了 → Err（不是目录，AC-25-7） */
        let e = app.delete_dir(&target.to_string_lossy()).unwrap_err();
        assert!(e.contains("不是目录"), "第二次点同一个已摘行的路径必须是拒绝：{e}");

        let _ = std::fs::remove_dir_all(&d);
    }

    /// 钉住 AM-0025 F1（AC-25-9 / AC-25-15 的根因 R1）：事件只报到"被删的那一层"时，
    /// **父层也必须被对账** —— 否则同一批被删掉的兄弟子目录行会永远留在侧栏。
    ///
    /// 最小复现 = owner 截图 2：外部一次删掉两个子文件夹（`A\B` 与 `A\D`，A 还在），
    /// 事件只报了 `A\B`。旧代码把 B 自己摘了（`recalc_dir_chain` 只改计数），
    /// `A` 的 `dir_children` 这一批**根本没被对账** → D 那条 0 项行就一直挂着。
    #[test]
    fn sync_fs_dirs_reconciles_parent_when_reported_layer_is_deep_and_unknown() {
        let d = tmp("fsparent");
        let lib = d.join("lib");
        let a = lib.join("A");
        let b = a.join("B");
        let d2 = a.join("D");
        std::fs::create_dir_all(&b).unwrap();
        std::fs::create_dir_all(&d2).unwrap();
        std::fs::write(b.join("x.png"), b"x").unwrap();
        std::fs::write(d2.join("y.png"), b"y").unwrap();

        let mut app = App::open(&d).unwrap();
        app.scan(&lib.to_string_lossy(), |_| {}).unwrap();
        assert_eq!(app.total().unwrap(), 2);
        let root = app.tree(None).unwrap().remove(0);
        let a_id = app
            .tree(Some(root.id))
            .unwrap()
            .into_iter()
            .find(|k| k.name == "A")
            .expect("A 该在树里")
            .id;
        assert_eq!(app.tree(Some(a_id)).unwrap().len(), 2, "A 下面有 B 与 D");

        /* 外部一次删掉两个兄弟子目录（A 自己还在） */
        std::fs::remove_dir_all(&b).unwrap();
        std::fs::remove_dir_all(&d2).unwrap();

        /* 事件只报到被删的那一层 `A\B`（watch 的映射结果） */
        let st = app.sync_fs_dirs(&[b.to_string_lossy().to_string()]).unwrap();
        assert_eq!(st.removed_dirs, 2, "B 与 D 两棵子树都要被摘掉（D 靠父层对账）");
        assert_eq!(st.removed_assets, 2);
        assert_eq!(st.dirs, 0, "报上来的那一层已经不是目录了");
        assert!(app.tree(Some(a_id)).unwrap().is_empty(), "A 展开后必须是空的");
        assert_eq!(app.dir_node(a_id).unwrap().unwrap().asset_cnt, 0);
        assert_eq!(app.total().unwrap(), 0);

        let _ = std::fs::remove_dir_all(&d);
    }
}
