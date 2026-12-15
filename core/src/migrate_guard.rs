//! 旧 schema 检查 + **改名归档**（0.8 起不迁移旧分类数据）。
//!
//! # 为什么是"归档"而不是"迁移"
//!
//! owner 已定论：**这是全新软件，没有历史用户**。0.7.x 及以前的分类模型
//! （`collections` / `snapshots` / `tags` / `asset_tags` …）与 0.8 的新模型
//! （`shelves` / `shelf_items`）**不是同一种东西**：
//!
//! - 成员身份从 hash 变成 gid（施工图 §3.2）；
//! - 名字唯一性从"每库唯一"变成"全局按命名空间唯一"（§3.3 / D2）；
//! - 归属从"每库一份"变成"全局一份"（§3.6）。
//!
//! 强行迁移会写一堆"转换器"，而转换结果用户未必认；对它做**改名归档**才是
//! 唯一一个"不丢东西、也不假装迁成功"的做法：原文件一个字节都不动，只是换个名字。
//!
//! # 三条纪律
//!
//! 1. **不删任何文件**：一律 `std::fs::rename`，改名成 `<原名>.bak-<unix_ts>`。
//!    用户想回退，把名字改回来就行 —— 这是"可解释的破坏"。
//! 2. **`-wal` / `-shm` 必须跟着走**：只挪主库文件、把 WAL 留下，新库会读到旧日志
//!    （`db::open_raw` 的坏库留证里也踩过同一件事，`db.rs:274-280`）。
//! 3. **在打开 `index.db` 之前做**：先开旧库看一眼 `sqlite_master`（只读判断），
//!    关掉连接再改名 —— Windows 上句柄没放手，`rename` 直接失败。

use std::path::{Path, PathBuf};

use rusqlite::Connection;

use crate::db::{self, Res};

fn e2s<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

/// 旧模型的表名清单（出现任意一张 = 这份库是 0.7.x 或更早的）。
///
/// 为什么按表名而不是按 `meta.schema_version`：老库的版本标记本身就可能缺
/// （0.7.x 之前的库没有 `meta`），而表名是"这份库里到底有什么"的直接证据。
pub const LEGACY_TABLES: [&str; 7] = [
    "collections",
    "snapshots",
    "snapshot_items",
    "tags",
    "tag_groups",
    "asset_tags",
    "collection_assets",
];

/// 归档报告（供上层记日志、给用户提示"旧数据已改名保留在哪"）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MigrateReport {
    /// 真正被改名的文件（按发现顺序）。
    pub archived: Vec<PathBuf>,
    /// 触发归档的旧表名（空 = 这份库是干净的，什么都没动）。
    pub legacy: Vec<String>,
}

impl MigrateReport {
    /// 是否做过归档。
    pub fn did_archive(&self) -> bool {
        !self.archived.is_empty()
    }
}

/// 查这个连接上的库里有哪些旧表（按 [`LEGACY_TABLES`] 的顺序，去重）。
pub fn legacy_tables(c: &Connection) -> Res<Vec<String>> {
    let mut st = c
        .prepare("SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name = ?1")
        .map_err(e2s)?;
    let mut out: Vec<String> = Vec::new();
    for name in LEGACY_TABLES {
        let n: i64 = st.query_row([name], |r| r.get(0)).map_err(e2s)?;
        if n > 0 {
            out.push(name.to_string());
        }
    }
    Ok(out)
}

/// `index.db` 是不是需要用归档（只判断，不动文件）。
///
/// 会**打开**这份库（并因此可能建出 `-wal` / `-shm`），但不会改它 ——
/// 判断只能靠 `sqlite_master`，绕不开"先打开"这一步。
pub fn needs_guard(index: &Path) -> Res<bool> {
    if !index.exists() {
        return Ok(false);
    }
    let c = db::open_raw(index)?;
    let legacy = legacy_tables(&c)?;
    drop(c); // Windows：句柄没放手，后面的 rename 会失败
    Ok(!legacy.is_empty())
}

/// 打开一个数据目录时的**唯一**归档入口：有旧表就把整份旧数据改名留档，然后建空库。
///
/// 归档范围（施工图 §2.3.2 的口径）：
/// - `<数据目录>/index.db` 以及它的 `-wal` / `-shm`；
/// - `<数据目录>/libs/*.db` 以及各自的 `-wal` / `-shm`（0.8 之前的库文件位置）。
///
/// 每个库根下的 `.AssetManager/lib.db` **不动** —— 那是用户文件夹里的东西，
/// 归档它等于跑去改用户目录；而且它们的旧分类表在 0.8 里已经不被读取了。
///
/// 已经是 `<名字>.bak-<ts>` 的文件跳过（不套娃）。
pub fn guard_data_dir(data_dir: &Path) -> Res<MigrateReport> {
    let index = data_dir.join("index.db");
    if !index.exists() {
        return Ok(MigrateReport::default());
    }

    // ① 只看一眼：有没有旧表（连接在这一步就要关掉）
    let legacy = {
        let c = db::open_raw(&index)?;
        let l = legacy_tables(&c)?;
        drop(c);
        l
    };
    if legacy.is_empty() {
        return Ok(MigrateReport::default());
    }

    // ② 改名归档：先索引，再 `libs/*.db`
    let stamp = db::now_ts();
    let mut report = MigrateReport {
        archived: Vec::new(),
        legacy,
    };
    archive_one(&index, stamp, &mut report)?;
    let libs_dir = data_dir.join("libs");
    if libs_dir.is_dir() {
        let mut names: Vec<PathBuf> = std::fs::read_dir(&libs_dir)
            .map_err(e2s)?
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| {
                p.is_file()
                    && p.extension().and_then(|s| s.to_str()) == Some("db")
                    && !is_archived(p)
            })
            .collect();
        // 顺序稳定，日志可复现
        names.sort();
        for p in names {
            archive_one(&p, stamp, &mut report)?;
        }
    }

    // ③ 建一份空的新索引库（上层会紧接着 `reg::open` 建表）
    let c = db::open_raw(&index)?;
    drop(c);

    Ok(report)
}

/// 把一个文件（连同它的 `-wal` / `-shm`）改名成 `<名字>.bak-<ts>`。
fn archive_one(path: &Path, stamp: i64, report: &mut MigrateReport) -> Res<()> {
    if is_archived(path) {
        return Ok(());
    }
    let to = archived_path(path, stamp);
    std::fs::rename(path, &to).map_err(|e| format!("归档 {} 失败：{e}", path.display()))?;
    report.archived.push(to.clone());
    for ext in ["-wal", "-shm"] {
        let side = PathBuf::from(format!("{}{}", path.to_string_lossy(), ext));
        if side.exists() {
            let side_to = PathBuf::from(format!("{}{}", to.to_string_lossy(), ext));
            // 侧车文件挪不动（被占用）不算致命：主库已经安全改名，侧车下次自己会清
            if std::fs::rename(&side, &side_to).is_ok() {
                report.archived.push(side_to);
            }
        }
    }
    Ok(())
}

/// `a/index.db` → `a/index.db.bak-<ts>`（**同目录**，所以同盘、瞬时、不占额外空间）。
pub fn archived_path(path: &Path, stamp: i64) -> PathBuf {
    let name = path
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "index.db".to_string());
    path.with_file_name(format!("{name}.bak-{stamp}"))
}

/// 已经是归档文件（名字里带 `.bak-`）。
pub fn is_archived(path: &Path) -> bool {
    path.file_name()
        .map(|s| s.to_string_lossy().contains(".bak-"))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("am-guard-{}-{}", std::process::id(), tag));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 造一个"0.7.x 样子"的索引库：里面有 collections / snapshots / tags。
    fn seed_legacy_index(path: &Path) {
        let c = db::open_raw(path).unwrap();
        c.execute_batch(
            "CREATE TABLE IF NOT EXISTS collections (id INTEGER PRIMARY KEY, name TEXT);
             CREATE TABLE IF NOT EXISTS collection_assets (cid INTEGER, asset_gid INTEGER);
             CREATE TABLE IF NOT EXISTS snapshots (id INTEGER PRIMARY KEY, name TEXT);
             CREATE TABLE IF NOT EXISTS snapshot_items (sid INTEGER, hash TEXT);",
        )
        .unwrap();
        c.execute("INSERT INTO collections (name) VALUES ('我的参考')", [])
            .unwrap();
        drop(c);
    }

    /// 旧库 → 归档成 `*.bak-<ts>`，**原文件仍在**（只是改名），新库是空的。
    #[test]
    fn guard_archives_legacy_and_keeps_originals() {
        let dir = tmp_dir("legacy");
        let index = dir.join("index.db");
        seed_legacy_index(&index);
        let libs = dir.join("libs");
        std::fs::create_dir_all(&libs).unwrap();
        let lib1 = libs.join("lib-1.db");
        seed_legacy_index(&lib1);

        // 归档前：确实是旧库
        assert!(needs_guard(&index).unwrap());
        assert_eq!(
            legacy_tables(&db::open_raw(&index).unwrap()).unwrap(),
            vec![
                "collections".to_string(),
                "snapshots".to_string(),
                "snapshot_items".to_string(),
                "collection_assets".to_string(),
            ],
            "按 LEGACY_TABLES 的声明顺序返回"
        );

        let report = guard_data_dir(&dir).unwrap();
        assert!(report.did_archive());
        assert!(report.legacy.contains(&"collections".to_string()));
        assert!(
            report.archived.len() >= 2,
            "index.db 与 libs/lib-1.db 都要归档：{:?}",
            report.archived
        );

        // ① 原文件仍在：名字带 `.bak-<ts>`，内容一个字节没变（旧表还查得出来）
        let archived_index: Vec<PathBuf> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .map(|n| n.to_string_lossy().starts_with("index.db.bak-"))
                    .unwrap_or(false)
            })
            .collect();
        assert_eq!(archived_index.len(), 1, "只该有一份归档：{archived_index:?}");
        let old = db::open_raw(&archived_index[0]).unwrap();
        assert!(!legacy_tables(&old).unwrap().is_empty(), "归档件里旧表还在");
        let name: String = old
            .query_row("SELECT name FROM collections LIMIT 1", [], |r| r.get(0))
            .expect("旧数据必须原样保留");
        assert_eq!(name, "我的参考");
        drop(old);

        let archived_lib: Vec<PathBuf> = std::fs::read_dir(&libs)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| is_archived(p))
            .collect();
        assert_eq!(archived_lib.len(), 1, "库文件也要归档：{archived_lib:?}");

        // ② 新库是空的：一份旧表都没有（上层接着 `reg::open` 建新表）
        let fresh = db::open_raw(&index).unwrap();
        assert!(legacy_tables(&fresh).unwrap().is_empty());
        let n: i64 = fresh
            .query_row("SELECT COUNT(*) FROM sqlite_master WHERE type='table'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 0, "新库必须是空的");
        drop(fresh);

        // ③ 幂等：再来一次什么也不做（新库干净了）
        let again = guard_data_dir(&dir).unwrap();
        assert!(!again.did_archive());

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 全新目录：什么都不动，也不凭空造文件。
    #[test]
    fn guard_leaves_fresh_dir_alone() {
        let dir = tmp_dir("fresh");
        let report = guard_data_dir(&dir).unwrap();
        assert_eq!(report, MigrateReport::default());
        assert!(!dir.join("index.db").exists(), "没库就不该建库");

        // 有库但没旧表：不归档
        let c = db::open_raw(&dir.join("index.db")).unwrap();
        c.execute_batch("CREATE TABLE IF NOT EXISTS libs (id INTEGER PRIMARY KEY, root TEXT)")
            .unwrap();
        drop(c);
        assert!(!needs_guard(&dir.join("index.db")).unwrap());
        let report = guard_data_dir(&dir).unwrap();
        assert!(!report.did_archive());
        assert!(dir.join("index.db").exists(), "干净库不许被改名");
        let n: i64 = {
            let c = db::open_raw(&dir.join("index.db")).unwrap();
            c.query_row("SELECT COUNT(*) FROM sqlite_master WHERE type='table'", [], |r| r.get(0))
                .unwrap()
        };
        assert_eq!(n, 1, "干净库的内容不许被碰");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn archived_path_keeps_name_in_same_dir() {
        let p = Path::new("E:/data/index.db");
        let a = archived_path(p, 1_700_000_000);
        assert_eq!(a, Path::new("E:/data/index.db.bak-1700000000"));
        assert_eq!(a.parent(), p.parent());
        assert!(is_archived(&a));
        assert!(!is_archived(p));
    }
}
