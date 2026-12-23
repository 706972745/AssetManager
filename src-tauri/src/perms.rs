//! 插件权限表与白名单清洗（AM-0039 · 插件系统 M1）。
//!
//! 只负责「插件的 `permissions` 申报能不能信」这一件事，不签发令牌、不做鉴权。
//! M2 的本地 HTTP API（`api.rs`）会直接复用这里的 `PERMS` 与
//! `sanitize_plugin_perms` —— 表只此一份，两处各写一份迟早会漂。
//!
//! 硬约束：
//! - 表以交接文档 B1.7 的定稿为准（19 项，owner 2026-12-22 确认）。改表 = 改契约，
//!   要同时改 `docs/plugins.md` 与 `Manager-Workshop` 的 `validate_plugins.py`。
//! - `*` 不是权限名。宁可把申报整条丢掉并记日志，也不许「写个星号就给全权」。

/// AssetManager 插件可用权限（定稿；顺序即文档顺序，便于逐项对表）。
pub const PERMS: &[&str] = &[
    "read:assets",
    "write:curation",
    "read:shelves",
    "write:shelves",
    "read:library",
    "write:library",
    "read:trash",
    "write:trash",
    "export",
    "import",
    "read:settings",
    "write:settings",
    "read:plugins",
    "write:plugins",
    "read:runtimes",
    "write:runtimes",
    "read:update",
    "write:update",
    "open:external",
];

/// 这个权限名在不在定稿表里（大小写敏感；表里全是小写 + 冒号）。
pub fn is_known_perm(name: &str) -> bool {
    PERMS.contains(&name)
}

/// 清洗插件申报的权限：白名单过滤 + 去首尾空白 + 去重保序。
///
/// 返回 `(实际生效的权限, 被丢弃的原始申报)`。调用方负责把 `dropped` 写进日志
/// （本函数不碰 IO —— 它要在没有 AppHandle 的单测里跑）。
/// 纯空白的条目既不是权限也不是「错误申报」，直接跳过、不记 dropped。
pub fn sanitize_plugin_perms(raw: &[String]) -> (Vec<String>, Vec<String>) {
    let mut kept: Vec<String> = Vec::new();
    let mut dropped: Vec<String> = Vec::new();
    for item in raw {
        let name = item.trim();
        if name.is_empty() {
            continue;
        }
        if is_known_perm(name) {
            // 同一个权限申报两遍是噪声，不是一个权限；保留第一次出现的位置
            if !kept.iter().any(|k| k == name) {
                kept.push(name.to_string());
            }
        } else {
            dropped.push(item.clone());
        }
    }
    (kept, dropped)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|x| x.to_string()).collect()
    }

    /// 表本身：19 项、无重复、不含 `*`（表是契约，钉住条数防止手滑删行）。
    #[test]
    fn perms_table_is_the_agreed_19() {
        assert_eq!(PERMS.len(), 19, "B1.7 定稿是 19 项，多一项少一项都要改文档");
        let mut seen = std::collections::HashSet::new();
        for p in PERMS {
            assert!(seen.insert(*p), "PERMS 里有重复项：{p}");
            assert_ne!(*p, "*", "`*` 绝不能进白名单");
        }
        assert!(PERMS.contains(&"open:external"));
        assert!(!PERMS.contains(&"read:online"), "read:online 已定稿不要");
    }

    /// `*` 必须被丢掉并如实上报 —— 写一行星号不该拿到任何权限。
    #[test]
    fn star_is_dropped_and_reported() {
        let (kept, dropped) = sanitize_plugin_perms(&s(&["*"]));
        assert!(kept.is_empty());
        assert_eq!(dropped, vec!["*".to_string()]);
    }

    /// 未知 / 拼错的权限被丢掉（带原始字符串，日志里能看出用户写了什么）。
    #[test]
    fn unknown_perms_are_dropped_and_reported() {
        let (kept, dropped) =
            sanitize_plugin_perms(&s(&["read:assets", "read:fonts", "READ:ASSETS", "delete:all"]));
        assert_eq!(kept, vec!["read:assets".to_string()]);
        assert_eq!(
            dropped,
            vec![
                "read:fonts".to_string(),
                "READ:ASSETS".to_string(),
                "delete:all".to_string()
            ]
        );
    }

    /// 重复申报只留一份、保序；首尾空白裁掉后按表里的规范名存。
    #[test]
    fn duplicates_collapse_and_order_is_kept() {
        let (kept, dropped) = sanitize_plugin_perms(&s(&[
            " write:shelves ",
            "read:assets",
            "write:shelves",
            "read:assets",
        ]));
        assert_eq!(
            kept,
            vec!["write:shelves".to_string(), "read:assets".to_string()]
        );
        assert!(dropped.is_empty(), "重复不是错误申报，不该进 dropped");
    }

    /// 空白条目静默跳过：既不进 kept 也不进 dropped（避免日志里出现一串空引号）。
    #[test]
    fn blank_entries_are_ignored_silently() {
        let (kept, dropped) = sanitize_plugin_perms(&s(&["", "   ", "export"]));
        assert_eq!(kept, vec!["export".to_string()]);
        assert!(dropped.is_empty());
    }
}
