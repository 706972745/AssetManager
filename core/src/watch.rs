//! 外部变更跟随（T06）：只挂「库根 + 当前展开的目录」，**绝不递归全库**。
//!
//! 为什么不能递归：百万级库一递归就把 Windows 的 watch 句柄和内存吃光，
//! 而且 99% 的事件都在用户根本没看的目录里 —— 白烧 CPU。
//! 口径（MVP 方案 §4.5）：界面看到哪，才盯到哪。
//!
//! 事件在这里只做「合并 + 交出去」：真正的去抖在 Tauri 壳的消费线程里做
//! （400ms 窗口内同一目录只报一次），因为缩略图落地、杀毒软件回写都会连发。

#![cfg(windows)]

use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver};

use notify::{Event, RecursiveMode, Watcher as _};

/// 一个「目录级」watcher。丢掉它 = 停止监听。
pub struct DirWatcher {
    // 必须保活：RecommendedWatcher 一 drop，系统那边就取消订阅了
    _inner: notify::RecommendedWatcher,
    rx: Receiver<PathBuf>,
}

impl DirWatcher {
    /// 拿变化目录的接收端（阻塞式，配合 `recv_timeout` 做去抖）。
    pub fn receiver(&self) -> &Receiver<PathBuf> {
        &self.rx
    }
}

/// 监听一批目录（每个都是非递归）。目录不存在就跳过，不报错。
pub fn watch_dirs(dirs: &[PathBuf]) -> Option<DirWatcher> {
    let (tx, rx) = channel();
    let mut inner = notify::recommended_watcher(move |res: notify::Result<Event>| {
        let Ok(ev) = res else { return };
        for p in ev.paths {
            /* 库自己的元数据目录（`.AssetManager`）里发生的事**一律不报**：
               我们自己写索引/缩略图就在那里，报上去会变成"自己触发自己重扫"的死循环。 */
            if crate::libhome::is_inside_home(&p) {
                continue;
            }
            // 事件给的是「被改的那个路径」，我们要的是它所在的目录
            /* AM-0025 F2：**同时上报它自己和它的父层** —— 删除目录时 notify 报的往往是
               被删目录里的子项（路径 `A\B\f`），而 `p.is_dir()` 是"回调这一刻"的事实：
               `B` 可能还在盘上（映射到 `B` → 只对账 B 的子目录，空转），也可能已不在
               （映射到 `A` → 正确）。两处都报 → 无论哪种时序，**父层一定进 pending、一定被对账**。
               多报一层不会误伤：`sync_fs_dirs` 对每一层只对账"它自己的子目录行 + 文件"，幂等。 */
            let dir = if p.is_dir() {
                p.clone()
            } else {
                p.parent().map(|x| x.to_path_buf()).unwrap_or_else(|| p.clone())
            };
            if let Some(par) = dir.parent() {
                if !crate::libhome::is_inside_home(par) {
                    let _ = tx.send(par.to_path_buf());
                }
            }
            let _ = tx.send(dir);
        }
    })
    .ok()?;

    for d in dirs {
        if d.is_dir() {
            let _ = inner.watch(d, RecursiveMode::NonRecursive);
        }
    }
    Some(DirWatcher { _inner: inner, rx })
}

/// 目录的 mtime（秒）。启动增量扫描靠它判断「这个目录有没有被动过」。
pub fn dir_mtime(p: &std::path::Path) -> i64 {
    std::fs::metadata(p)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}
