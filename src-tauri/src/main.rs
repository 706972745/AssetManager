//! Tauri 壳：只做三件事 —— 暴露命令、注册 thumb:// 协议、管窗口。
//! 所有业务逻辑都在 `am-core`，这里不写算法。

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

use am_core::fsops::MovePolicy;
use am_core::model::{Asset, AssetQuery, DirNode, ScanStats};
use am_core::{clipimg, db, fsops, keywatch, scan, screen, thumb, watch, App};
use serde::{Deserialize, Serialize};
use tauri::http::{header, Response};
use tauri::{AppHandle, Emitter, Manager, State, Window};

mod snip_native;
mod sysfont;

/// 检查更新 / 下载 / 校验 / 静默安装（照 FontManager 那一套搬过来，
/// 仓库名与安装形态判据换成本仓的）。
mod update;

/// 三种导出文件的双击关联（0.4.2）：只写 HKCU，免管理员，值没变就不写。
mod file_assoc;

/// 单实例守卫 + 唤起 + 「双击文件把路径递给已开着的实例」。
mod single_instance;

/// 路线 C：安装器 / 卸载器的界面由主程序自己画（`--installer-ui` / `--uninstall-ui`）。
///
/// 它只在带这两个参数时接管进程；没有参数时 `dispatch()` 扫一遍 argv 就返回 false，
/// 下面的正常启动路径一个字节都不受影响。
mod setup_ui;

/// 逐命令的窗口守卫（SEC-01）。
///
/// Tauri 的自定义命令**不走 capability ACL**，所以主窗、贴图窗、灵感板、截图层、
/// 托盘菜单、闪屏的任意一个 WebView 都能调全部命令。这里在 IPC 的唯一入口
/// `invoke_handler` 处按「窗口 label」收口，补上这一层。
mod ipc_guard;

/// 插件系统 M1（AM-0039）：插件目录 / zip 安装 / 解释器解析 / 进程与协议。
///
/// 日志写 `<data_dir>/plugin.log`（前缀 `[plugin:<id>]`），与 `runtime.log` 分开：
/// 插件自己的 stdout 噪声不该把启动日志冲掉。
mod plugins;

/// 插件权限表（AM-0039 定稿）；M2 的本地 HTTP API 会复用同一份，不两处拷贝。
mod perms;

/// AM-0042 插件中心面板（M3）：面板下载/校验/换装、回环 HTTP、装/卸插件、自动更新。
///
/// 面板窗 label 恒为 `plugin-workshop-panel`（命中 `ipc_guard` 的 `plugin-*` 规则 → 恒拒 IPC）；
/// 状态落 `ui-prefs.json` 的 5 个新键（`workshopInstalled` / `workshopPanelVersion` /
/// `panelUpdateCheckedAt` / `pluginCenterAutoUpdate` / `workshopTourDone`）。
mod workshop;

/// AM-0045 M5：插件运行时管理（托管 Python / Node.js 的状态、下载、删除 + 远端版本提示）。
mod runtimes;

/// AM-0045 M2：本地 HTTP API（回环 127.0.0.1 + 令牌 + 权限表 + 危险二道闸 + api.json）。
mod api;

struct AppState(Arc<Mutex<App>>);

/// 日志目录（默认数据目录）。setup 里设一次，panic hook 与退出回调都从这儿取。
static LOG_DIR: OnceLock<PathBuf> = OnceLock::new();

fn lock<'a>(state: &'a State<'_, AppState>) -> std::sync::MutexGuard<'a, App> {
    state.0.lock().unwrap_or_else(|e| e.into_inner())
}

/* ---------------- 解码闸门：内存峰值的唯一刹车 ----------------
   **按像素估重，不按张数**（2026-11-16 改）。

   以前是「同时 4 张」——小截图和大合成图一视同仁。结果：一屏 40 张 2MP 的图要排 10 轮，
   用户滑一下等好几秒；而真有 36MP 大图时 4 张又已经吃掉 550 MB。

   现在是**份额制**：1 份 ≈ 4 MP 的解码内存（16 MB 量级）。
   · 2MP 的小图 → 1 份，最多 10 张同时跑；
   · 24MP 的照片 → 6 份，同时 1 张（JPEG 走 DCT 降采样，实际只解 1/64 的像素，估重按降采样后算）；
   · 36MP 的合成大图 → 9 份，独占闸门 —— 宁可它自己慢，也不能把进程顶死。
   内存峰值大致封在 160–200 MB，和以前一样安全，但小图吞吐翻一倍多。 */
/// 一份对应的像素量（4 MP ≈ 解码后 12 MB RGB）
const DECODE_UNIT_PX: u64 = 4_000_000;

/// 闸门份额按**机器档位**给（P2.5 T42）。
///
/// 以前写死 10 份：4 核 8G 的老机器上 10 路同时解码会被拖到卡顿，
/// 32G 的新机器上又白白浪费一半余量。现在按 核数 + 物理内存 分四档
/// （照果核看图的 low/mid/high/ultra）：
/// * 低档 ≤4 核或 ≤8G → 5 份；
/// * 中档 → 7 份；
/// * 高档（本机：16 核 / 32G 级）→ 10 份；
/// * 极高档 → 14 份。
/// 内存峰值仍封在 200 MB 上下（5×4MP×3B ≈ 60MB ~ 14×12MB ≈ 170MB）。
fn decode_budget() -> usize {
    static B: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *B.get_or_init(|| {
        let cores = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4);
        let gb = total_ram_gb().unwrap_or(16);
        let b = if cores <= 4 || gb <= 8 {
            5
        } else if cores <= 8 || gb <= 16 {
            7
        } else if cores <= 16 || gb <= 32 {
            10
        } else {
            14
        };
        if let Some(d) = LOG_DIR.get() {
            log_runtime(d, &format!("解码闸门：{cores} 核 / {gb} GB → {b} 份"));
        }
        b
    })
}

/// 物理内存（GB，四舍五入）。拿不到就返回 None，按 16G 算。
#[cfg(windows)]
fn total_ram_gb() -> Option<u64> {
    #[repr(C)]
    struct MemStatus {
        len: u32,
        load: u32,
        total: u64,
        avail: u64,
        total_page: u64,
        avail_page: u64,
        total_virt: u64,
        avail_virt: u64,
        avail_ext: u64,
    }
    extern "system" {
        fn GlobalMemoryStatusEx(m: *mut MemStatus) -> i32;
    }
    unsafe {
        let mut m: MemStatus = std::mem::zeroed();
        m.len = std::mem::size_of::<MemStatus>() as u32;
        if GlobalMemoryStatusEx(&mut m) == 0 {
            return None;
        }
        Some((m.total as f64 / 1024.0 / 1024.0 / 1024.0).round() as u64)
    }
}

#[cfg(not(windows))]
fn total_ram_gb() -> Option<u64> {
    None
}

struct DecodeGate {
    free: Mutex<usize>,
    cv: Condvar,
}

fn gate() -> &'static DecodeGate {
    static G: OnceLock<DecodeGate> = OnceLock::new();
    G.get_or_init(|| DecodeGate { free: Mutex::new(decode_budget()), cv: Condvar::new() })
}

struct DecodeSlot {
    cost: usize,
}
impl Drop for DecodeSlot {
    fn drop(&mut self) {
        let g = gate();
        *g.free.lock().unwrap_or_else(|e| e.into_inner()) += self.cost;
        g.cv.notify_all();
    }
}

/// 估一张图解码时要占多少份。
///
/// JPEG 走 DCT 降采样（`thumb::decode_jpeg_scaled`），真正解出来的只有目标尺寸附近，
/// 所以按 `(px·2)²` 估，而不是原图像素 —— 否则 24MP 照片会被误判成"重活"，
/// 又回到「4 张一起卡」的老问题。
fn decode_cost(path: &PathBuf, px: u32, db_px: u64) -> usize {
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let jpeg = matches!(ext.as_str(), "jpg" | "jpeg" | "jpe" | "jfif");
    let src = if db_px > 0 { db_px } else { 4_000_000 };
    let est = if jpeg {
        src.min(((px as u64) * 2).pow(2))
    } else {
        src
    };
    ((est / DECODE_UNIT_PX) as usize + 1).clamp(1, decode_budget() - 1)
}

fn acquire_decode(cost: usize) -> DecodeSlot {
    let g = gate();
    let mut n = g.free.lock().unwrap_or_else(|e| e.into_inner());
    while *n < cost {
        n = g.cv.wait(n).unwrap_or_else(|e| e.into_inner());
    }
    *n -= cost;
    DecodeSlot { cost }
}

/* ---------------- 扫描控制（T03）：一次只跑一个，可取消 ---------------- */

struct ScanCtl {
    cancel: Arc<AtomicBool>,
    busy: AtomicBool,
}

fn scan_ctl() -> &'static ScanCtl {
    static S: OnceLock<ScanCtl> = OnceLock::new();
    S.get_or_init(|| ScanCtl {
        cancel: Arc::new(AtomicBool::new(false)),
        busy: AtomicBool::new(false),
    })
}

/* ---------------- 启动页（splash） ----------------
   照 FontManager 的状态机做：前端每 100ms 轮询 `splash_state`，`finished` 时淡出；
   Rust 侧按「当前库扫完 + 至少显示 1500ms」的节奏显示主窗，再关掉启动页。
   **不是"等扫描"**：增量扫描只要 1–6ms，这 1.5 秒是 owner 定的过场（见 `SPLASH_MIN_SHOW`）。
   所有数字都是计数/快照，没有需要维护的不变量，所以中毒也照用（见 splash_lock）。 */
struct SplashState {
    /// 正在扫的库名（`lib_label`）
    lib: String,
    /// 本轮已检查的目录数
    done: i64,
    /// 本轮待检查的目录数；0 = 分母还没出来（启动页走不确定态）
    total: i64,
    /// 本轮重扫到的文件数
    files: i64,
    /// 后面还有几个库要在主界面后台继续扫
    rest: i64,
    /// 主界面已经接手（启动页看到它就淡出）
    finished: bool,
    /// 启动页真正 show 出来的时刻：最短显示 1500ms **从这里算**（见 `wait_splash_min`）
    shown_at: Option<std::time::Instant>,
}

static SPLASH: Mutex<SplashState> = Mutex::new(SplashState {
    lib: String::new(),
    done: 0,
    total: 0,
    files: 0,
    rest: 0,
    finished: false,
    shown_at: None,
});

fn splash_lock() -> std::sync::MutexGuard<'static, SplashState> {
    SPLASH.lock().unwrap_or_else(|e| e.into_inner())
}

fn splash_update(f: impl FnOnce(&mut SplashState)) {
    f(&mut splash_lock());
}

/// 主窗口是否已经被「扫描完成 / 兜底闸门」显示过。
/// 只用来保证 `show + set_focus` 只做一次（重复 show 会把用户的窗口状态打乱）。
static MAIN_SHOWN: AtomicBool = AtomicBool::new(false);

/// `splash_state` 的返回体（与 `app/src/splash.ts` 的 `SplashProgress` 一一对应）。
#[derive(Clone, Serialize)]
struct SplashProgress {
    lib: String,
    done: i64,
    total: i64,
    files: i64,
    rest: i64,
    finished: bool,
}

/// 启动页前端第一次轮询时打一行证据。没有它，日志里无法区分
/// 「splash JS 没跑起来」和「跑起来了但扫得快」——两者排查方向完全相反。
static SPLASH_POLLED: AtomicBool = AtomicBool::new(false);

/// 启动页每 100ms 轮询一次这条。
#[tauri::command]
fn splash_state() -> SplashProgress {
    if !SPLASH_POLLED.swap(true, Ordering::Relaxed) {
        log_runtime_opt("splash frontend polling");
    }
    let st = splash_lock();
    SplashProgress {
        lib: st.lib.clone(),
        done: st.done,
        total: st.total,
        files: st.files,
        rest: st.rest,
        finished: st.finished,
    }
}

/* ---------------- 目录监听（T06） ---------------- */

struct WatchCtl {
    stop: Arc<AtomicBool>,
}

struct WatchState(Mutex<Option<WatchCtl>>);

/* ------------------------------------------------------------------ 命令 */

#[tauri::command]
fn am_roots(state: State<AppState>) -> Result<Vec<DirNode>, String> {
    lock(&state).roots()
}

/// 按目录 id 取一个节点（AM-0017）。行不在了 → `null`。
///
/// 前端在外部删除之后要问一句「我选中的那个目录还在不在」：不在了就回退到父目录 /
/// 库根。返回 `Option` 而不是报错 —— "这个目录没了"是正常答案，不是异常。
#[tauri::command]
fn am_dir_node(state: State<AppState>, id: i64) -> Result<Option<DirNode>, String> {
    lock(&state).dir_node(id)
}

#[tauri::command]
fn am_set_rating(state: State<AppState>, ids: Vec<i64>, rating: i32) -> Result<usize, String> {
    let mut app = lock(&state);
    /* AM-0023：写前先读旧值 —— 撤销要把它写回去 */
    let before = app.asset_col(&ids, "rating");
    let n = app.set_rating(&ids, rating)?;
    let rows: Vec<(i64, Option<String>, Option<String>)> = ids
        .iter()
        .enumerate()
        .map(|(i, g)| (*g, before.get(i).cloned().flatten(), Some(rating.to_string())))
        .collect();
    note_step(
        &mut app,
        "rating",
        vec![am_core::undo::Sub::ColSet { table: "assets", col: "rating", rows }],
    );
    Ok(n)
}

#[tauri::command]
fn am_set_note(state: State<AppState>, id: i64, note: String) -> Result<(), String> {
    let mut app = lock(&state);
    let before = app.asset_col(&[id], "note").pop().flatten();
    app.set_note(id, &note)?;
    note_step(
        &mut app,
        "note",
        vec![am_core::undo::Sub::ColSet {
            table: "assets",
            col: "note",
            rows: vec![(id, before, Some(note))],
        }],
    );
    Ok(())
}

#[tauri::command]
fn am_set_source(state: State<AppState>, id: i64, url: String) -> Result<(), String> {
    let mut app = lock(&state);
    let before = app.asset_col(&[id], "source").pop().flatten();
    app.set_source_url(id, &url)?;
    note_step(
        &mut app,
        "source",
        vec![am_core::undo::Sub::ColSet {
            table: "assets",
            col: "source",
            rows: vec![(id, before, Some(url))],
        }],
    );
    Ok(())
}

/// 用默认浏览器打开「来源 URL」。协议白名单在 fsops::open_url 里。
#[tauri::command]
fn am_open_url(url: String) -> Result<(), String> {
    fsops::open_url(&url)
}

/* ---------------- 检查更新（用户 2026-11-18：「自动更新的页面和功能也加上，
   和 fontmanager 一样」）----------------
   三个命令的边界写在 `update.rs` 顶部：检查只读、下载必须过哈希、安装只给
   按用户安装的 NSIS 版。这里只做「把阻塞活扔到线程池」这一件事 ——
   下载几 MB 跑在主线程上会把界面冻住。 */

#[tauri::command]
async fn am_update_check(force: bool) -> Result<update::UpdateInfo, String> {
    update::check(force).await
}

#[tauri::command]
async fn am_update_download(
    app: AppHandle,
    url: String,
    name: String,
    sha256: String,
    asset_id: u64,
) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || {
        update::download_setup(&app, &url, &name, &sha256, asset_id)
    })
    .await
    .map_err(|e| format!("下载任务异常：{e}"))?
}

/// 安装更新：整条流程（含结尾 1.2s「让前端画完」的等待 + `app.exit`）都丢到 blocking 线程。
///
/// 同步命令跑在主线程上，那 1.2 秒会让窗口进"未响应"；前端 `await updateInstall` 之后
/// 没有任何后继动作，所以提前返回不影响用户看到的东西（进程仍在原定时刻退出）。
#[tauri::command]
async fn am_update_install(
    app: AppHandle,
    path: String,
    sha256: String,
    version: Option<String>,
) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            update::install_setup(&app, &path, &sha256, version.as_deref().unwrap_or(""))
        }))
        .unwrap_or_else(|_| Err("安装出错（已拦下，软件继续运行）".into()))
    })
    .await
    .map_err(|e| format!("安装任务异常：{e}"))?
}

#[tauri::command]
fn am_children(parent: Option<i64>, state: State<AppState>) -> Result<Vec<DirNode>, String> {
    lock(&state).tree(parent)
}

/// 已加入的**用户**库根数量（前端加库前先问一次，最多 3 个）。
///
/// 内置截图库不算名额：它一直存在，算进去等于用户只有 2 个位置。
/// **所有** builtin 都扣（不只是当前 exe 那一个）—— 同一个软件有 debug / release /
/// 已安装三种 exe，各自都会把自己的截图目录登记成库根；只扣一个的话，
/// 用户明明只加了 2 个库，侧栏却写着 3/3（owner 2026-11-17 截图就是这情况）。
#[tauri::command]
fn am_lib_count(state: State<AppState>) -> Result<i64, String> {
    let app = lock(&state);
    let roots = app.lib_roots()?;
    /* 只数**真实存在**的用户库根：路径已经不在的（用户手输错、盘拔了）不该占名额 ——
       它们连一行素材都索引不到，占着位置只会让"再加一个库"被莫名其妙顶回来。 */
    let user = roots
        .iter()
        .filter(|r| !is_builtin_root(r) && std::path::Path::new(r).is_dir())
        .count() as i64;
    Ok(user)
}

/// 内置库的路径（前端据此：不计入 3 个名额、右键不给「移除」、永远显示成一行「截图」）。
///
/// 返回的是**所有** builtin 根：`Tree.tsx` 把它当"这行不是用户库"的判据，
/// 谁被漏掉谁就会以 `screenshots` 的英文名混进素材库列表、还占一个名额。
#[tauri::command]
fn am_builtin_roots(state: State<AppState>) -> Result<Vec<String>, String> {
    let mut app = lock(&state);
    let roots = builtin_roots_of(&app)?;
    /* 顺手刷新 core 那份（用户可能刚把某个 screenshots 目录加进来） */
    app.set_builtin_roots(roots.clone());
    Ok(roots)
}

/// 从素材库移除一个库根：只清索引，磁盘上的文件一个都不动。
#[tauri::command]
fn am_remove_lib(path: String, state: State<AppState>) -> Result<usize, String> {
    if is_builtin_root(&path) {
        return Err("这是软件自己的截图目录（内置库），不能移除 —— 截图、贴图、灵感板粘贴都往这里存。".into());
    }
    lock(&state).remove_lib(&path)
}

/// 切库：把"当前库"切到这条路径所在的库。
///
/// 每个库**自带一套标签体系**（存在库自己的 `.AssetManager/lib.db` 里），
/// 所以切库之后侧栏要重新拉 tags / groups —— 不切的话 A 库的标签会挂在 B 库上，
/// 正是 owner 要避免的"数据混在一起"。
#[tauri::command]
fn am_set_current_lib(path: String, state: State<AppState>) -> Result<bool, String> {
    lock(&state).set_current_lib(&path)
}

#[tauri::command]
fn am_list(q: AssetQuery, state: State<AppState>) -> Result<Vec<Asset>, String> {
    lock(&state).list(&q)
}

#[tauri::command]
fn am_total(state: State<AppState>) -> Result<i64, String> {
    lock(&state).total()
}

/* ---------------- 标签（手动落库 / 自动运行时推导） ---------------- */

/// 侧栏用：**内置默认自动标签** + 使用数（AM-0015）。
///
/// 五个维度（`fmt:` / `kind:` / `place:` / `orient:` / `size:`）全部在 SQL 里按列聚合，
/// 跨库按名字相加 —— 它和 `kind='rule'` 的用户规则 shelf 是**两套东西**：
/// 内置的**不写库**（不建 `shelves` 行、不写 `asset_tags`），随时可以按素材列重算。
#[tauri::command]
fn am_auto_tags(state: State<AppState>) -> Result<Vec<am_core::model::TagCount>, String> {
    lock(&state).auto_tags()
}

/// 详情面板用：按**原始文件事实**推导这个素材的自动标签，并套上「手工优先」。
///
/// 纯函数（不碰库、不占锁）：推导在 core 里只有一份实现（`autotag::derive`），
/// 界面不另写一套规则，否则"侧栏算的"和"详情显示的"迟早分叉。
/// `manual` = 这个素材已有的手工标签 —— 同一维度手打过任意值，该维度的自动值就全部让位。
#[tauri::command]
fn am_auto_tags_for(asset: Asset, manual: Vec<String>) -> Vec<am_core::autotag::AutoTag> {
    am_core::autotag::apply_manual_priority(am_core::autotag::derive(&asset), &manual)
}

/* ---------------- 标签组 / 颜色（0.5.0） ---------------- */











/// 同步扫描（CLI / 冒烟用）。界面走 `am_scan_start`（带进度与取消）。
#[tauri::command]
fn am_scan(path: String, state: State<AppState>) -> Result<String, String> {
    let mut app = lock(&state);
    let t = std::time::Instant::now();
    let s = app.scan(&path, |_p| {})?;
    let mut msg = format!(
        "{} 个目录 · {} 个文件 · {} 张图有尺寸 · {} ms",
        s.dirs, s.files, s.with_dims, t.elapsed().as_millis()
    );
    if s.skipped > 0 {
        msg.push_str(&format!(" · 跳过 {} 个外部素材库目录", s.skipped));
    }
    Ok(msg)
}

/// 启动后台扫描：**立刻返回**，进度走 `scan://progress`，结束走 `scan://done`。
///
/// 为什么要单开线程 + 单开连接：
/// 1. 扫描要几分钟，占着全局 `Mutex<App>` 会让列表、缩略图全部卡死；
/// 2. 自己的连接 = 自己的事务，扫到一半被取消也不会把主库锁住。
#[tauri::command]
fn am_scan_start(app: AppHandle, path: String, state: State<AppState>) -> Result<(), String> {
    let ctl = scan_ctl();
    if ctl.busy.swap(true, Ordering::SeqCst) {
        return Err("已经在扫描了，等这次跑完（或点取消）".into());
    }
    ctl.cancel.store(false, Ordering::SeqCst);
    let data_dir = lock(&state).data_dir.clone();
    let cancel = ctl.cancel.clone();

    std::thread::spawn(move || {
        let mut failed: Option<String> = None;
        let mut done: Option<ScanStats> = None;
        match open_app(&data_dir) {
            Ok(mut a) => {
                match a.scan_cancelable(&path, &cancel, |p| {
                    let _ = app.emit("scan://progress", p);
                }) {
                    Ok(s) => done = Some(s),
                    Err(e) => failed = Some(e),
                }
            }
            Err(e) => failed = Some(e),
        }

        /* 扫描用的是**自己的连接**（见上面注释），所以新库只写进了注册库 index.db；
           界面这个常驻实例的 `App.libs` 还是扫描前那份内存快照，`roots()` / `tree()`
           全从它读 —— 不同步，用户看到的就是「加了库，左侧面板 0/3、列表里没有它、
           这个库的图片一张都不出来」（2026-11-23 owner 报的正是这个）。
           必须在 `scan://done` **之前**同步：前端一收到 done 就会重拉侧栏。 */
        if let Some(st) = app.try_state::<AppState>() {
            let mut a = lock(&st);
            a.reload_libs();
            if let Ok(bs) = builtin_roots_of(&a) {
                a.set_builtin_roots(bs);
            }
        }

        match (done, failed) {
            (Some(s), _) => {
                let mut msg = format!(
                    "{} 个目录 · {} 个文件 · {} 张图有尺寸 · {:.1} 秒",
                    s.dirs, s.files, s.with_dims, s.elapsed_ms as f64 / 1000.0
                );
                if s.skipped > 0 {
                    msg.push_str(&format!(" · 跳过 {} 个外部素材库目录", s.skipped));
                }
                let _ = app.emit("scan://done", ScanDone { ok: true, message: msg, stats: s });
            }
            (None, Some(e)) => {
                let _ = app.emit(
                    "scan://done",
                    ScanDone { ok: false, message: e, stats: ScanStats::default() },
                );
            }
            (None, None) => {}
        }
        scan_ctl().busy.store(false, Ordering::SeqCst);
    });
    Ok(())
}

#[derive(Clone, Serialize)]
struct ScanDone {
    ok: bool,
    message: String,
    stats: ScanStats,
}

/* ---------------- 全库缩略图预热（2026-11-16）----------------
   预取解决"下一屏"，但第一次浏览某个很久没打开的目录，图还是要现做。
   这里在后台把**全库**的缩略图按当前档位生成一遍（低优先、可停、有进度）：
   等它跑完，滚动就只剩读文件，任何位置都是"立刻出来"。

   四条纪律：
   1. **永远低优先**：只有 2 条 lane，且最近 0.8 秒内有可见请求就先睡 250ms 让路；
   2. **可停**：epoch 一改，下一张之前就退出（换档位、用户点停、关软件）；
   3. **不写库**：生成的图落在缓存里，真请求到来时 `ensure_path` 命中、再补写 thumb_key；
   4. **幂等**：已经在盘上的直接跳过，重复启动不会重算。 */
struct WarmState {
    running: AtomicBool,
    done: AtomicU64,
    total: AtomicU64,
    epoch: AtomicU64,
}

fn warm() -> &'static WarmState {
    static W: OnceLock<WarmState> = OnceLock::new();
    W.get_or_init(|| WarmState {
        running: AtomicBool::new(false),
        done: AtomicU64::new(0),
        total: AtomicU64::new(0),
        epoch: AtomicU64::new(0),
    })
}

/// 最近一次「可见区请求缩略图」的时间（毫秒时间戳）。预热靠它避让。
static LAST_THUMB_REQ: AtomicU64 = AtomicU64::new(0);

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[derive(serde::Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct WarmProgress {
    running: bool,
    done: u64,
    total: u64,
}

fn warm_payload() -> WarmProgress {
    let w = warm();
    WarmProgress {
        running: w.running.load(Ordering::Relaxed),
        done: w.done.load(Ordering::Relaxed),
        total: w.total.load(Ordering::Relaxed),
    }
}

#[tauri::command]
fn am_warm_status() -> WarmProgress {
    warm_payload()
}

#[tauri::command]
fn am_warm_stop() -> WarmProgress {
    let w = warm();
    w.epoch.fetch_add(1, Ordering::SeqCst); // 让正在跑的循环下一张就退
    w.running.store(false, Ordering::SeqCst);
    warm_payload()
}

#[tauri::command]
fn am_warm_start(app: AppHandle, state: State<AppState>, px: u32) -> Result<WarmProgress, String> {
    let w = warm();
    if w.running.load(Ordering::SeqCst) {
        return Ok(warm_payload());
    }
    // 待办清单：只要图片（视频/文档走系统或根本没有图）
    struct Job {
        id: i64,
        path: PathBuf,
        src_px: u64,
    }
    let (store, jobs) = {
        let a = lock(&state);
        let store = thumb::ThumbStore::new(a.thumbs.root.clone());
        let mut jobs: Vec<Job> = Vec::new();
        for l in &a.libs {
            let mut st = l
                .conn
                .prepare(
                    "SELECT a.id, a.name, a.width, a.height, d.path AS dpath
                     FROM assets a JOIN dirs d ON d.id=a.dir_id
                     WHERE a.kind=0 AND a.missing=0 ORDER BY a.id",
                )
                .map_err(|e| e.to_string())?;
            let rows = st
                .query_map([], |r| {
                    let id: i64 = r.get(0)?;
                    let name: String = r.get(1)?;
                    let w: Option<i64> = r.get(2)?;
                    let h: Option<i64> = r.get(3)?;
                    let dpath: String = r.get(4)?;
                    Ok((id, name, w.unwrap_or(0), h.unwrap_or(0), dpath))
                })
                .map_err(|e| e.to_string())?;
            for row in rows.flatten() {
                let (id, name, wd, ht, dpath) = row;
                let path = if dpath.ends_with('\\') || dpath.ends_with('/') {
                    PathBuf::from(format!("{dpath}{name}"))
                } else {
                    PathBuf::from(format!("{dpath}\\{name}"))
                };
                jobs.push(Job { id, path, src_px: wd.max(0) as u64 * ht.max(0) as u64 });
            }
        }
        (store, jobs)
    };

    let epoch = w.epoch.fetch_add(1, Ordering::SeqCst) + 1;
    w.total.store(jobs.len() as u64, Ordering::SeqCst);
    w.done.store(0, Ordering::SeqCst);
    w.running.store(true, Ordering::SeqCst);
    let _ = app.emit("warm://progress", warm_payload());

    let app2 = app.clone();
    std::thread::spawn(move || {
        let mut last_emit = std::time::Instant::now();
        for (i, j) in jobs.iter().enumerate() {
            if w.epoch.load(Ordering::SeqCst) != epoch {
                break;
            }
            let key = thumb::ThumbStore::key_for(&j.path, px);
            if !store.exists(&key) {
                // 让路：最近有可见请求就先歇一会（用户正在滚动，别跟他抢 CPU）
                if now_ms().saturating_sub(LAST_THUMB_REQ.load(Ordering::Relaxed)) < 800 {
                    std::thread::sleep(std::time::Duration::from_millis(250));
                    if w.epoch.load(Ordering::SeqCst) != epoch {
                        break;
                    }
                }
                let cost = decode_cost(&j.path, px, j.src_px).min(2);
                let _slot = acquire_decode(cost);
                let _ = thumb::ensure_path(&j.path, &store, px)
                    .or_else(|e| ensure_plugin_thumb(&app2, j.id, &j.path, &store, px).map_err(|_| e));
            }
            w.done.store(i as u64 + 1, Ordering::Relaxed);
            if last_emit.elapsed().as_millis() >= 400 || i + 1 == jobs.len() {
                last_emit = std::time::Instant::now();
                let _ = app2.emit("warm://progress", warm_payload());
            }
        }
        w.running.store(false, Ordering::SeqCst);
        let _ = app2.emit("warm://progress", warm_payload());
    });
    Ok(warm_payload())
}

/* ---------------- 缩略图预取：把「下一屏」先做好 ----------------
   滑动的等待感来自「滚到哪才开始生成」。这里让界面在滚动停下后，提前把可视区
   上下各一屏的缩略图做掉 —— 用户滑过去时多半已经命中缓存，只剩读文件。

   三条纪律：
   1. **同时只有一个预取任务**：新调用把 epoch +1，老任务在下一张之前就退出，
      不会出现「滚到新目录了，后台还在给旧列表出图」；
   2. 用**同一道解码闸门**，所以预取永远抢不走全部能力，可见区照样优先；
   3. 命中缓存直接跳过，不写库（`ensure_path` 自己查盘，之后真请求会补写）。 */
static PREFETCH_EPOCH: AtomicU64 = AtomicU64::new(0);

#[tauri::command]
fn am_prefetch_thumbs(
    app: AppHandle,
    state: State<AppState>,
    ids: Vec<i64>,
    px: u32,
) -> Result<(), String> {
    let epoch = PREFETCH_EPOCH.fetch_add(1, Ordering::SeqCst) + 1;
    struct Job {
        id: i64,
        path: PathBuf,
        src_px: u64,
    }
    let (store, jobs) = {
        let app_st = lock(&state);
        let store = thumb::ThumbStore::new(app_st.thumbs.root.clone());
        let mut jobs = Vec::with_capacity(ids.len());
        for id in ids {
            if let Ok(Some(a)) = app_st.asset(id) {
                jobs.push(Job {
                    id: a.id,
                    path: PathBuf::from(&a.path),
                    src_px: a.width.unwrap_or(0) as u64 * a.height.unwrap_or(0) as u64,
                });
            }
        }
        (store, jobs)
    };
    std::thread::spawn(move || {
        for j in jobs {
            if PREFETCH_EPOCH.load(Ordering::SeqCst) != epoch {
                break;
            }
            if !j.path.is_file() {
                continue;
            }
            let key = thumb::ThumbStore::key_for(&j.path, px);
            if store.exists(&key) {
                continue;
            }
            let _slot = acquire_decode(decode_cost(&j.path, px, j.src_px));
            let _ = thumb::ensure_path(&j.path, &store, px)
                .or_else(|e| ensure_plugin_thumb(&app, j.id, &j.path, &store, px).map_err(|_| e));
        }
    });
    Ok(())
}

#[tauri::command]
fn am_scan_cancel() -> bool {
    scan_ctl().cancel.store(true, Ordering::SeqCst);
    true
}

#[tauri::command]
fn am_scan_busy() -> bool {
    scan_ctl().busy.load(Ordering::SeqCst)
}

/// 启动增量扫描（T06）：后台 stat 一遍索引里记过的目录，只重扫真变了的。
#[tauri::command]
fn am_incremental(app: AppHandle, limit: Option<i64>, state: State<AppState>) -> Result<(), String> {
    let data_dir = lock(&state).data_dir.clone();
    let limit = limit.unwrap_or(4000);
    let cancel = scan_ctl().cancel.clone();
    std::thread::spawn(move || {
        let Ok(mut a) = open_app(&data_dir) else { return };
        if let Ok(s) = a.incremental(&cancel, limit, |p| {
            let _ = app.emit("scan://progress", p);
        }) {
            let changed = s.dirs + s.removed_dirs;
            if changed > 0 {
                let _ = app.emit(
                    "scan://done",
                    ScanDone {
                        ok: true,
                        message: format!(
                            "增量扫描：{} 个目录有变化 · {} 个文件 · {} ms",
                            changed, s.files, s.elapsed_ms
                        ),
                        stats: s,
                    },
                );
            }
        }
    });
    Ok(())
}

/// 监听一批目录（非递归）。**替换**上一批：界面换了目录就只盯新的。
///
/// AM-0017：清单由前端算好 —— 库根 + 当前展开的目录 + 当前选中目录（不递归全库）。
/// 收到外部变更后**先对账索引再通知前端**（见下面线程里的 `sync_fs_dirs`）：
/// 前端拿到 `fs://changed` 只会重读 DB，而侧栏树读的就是 DB 的 `dirs` 表 ——
/// 不在后端把"被删/新建的文件夹"落成 DB 行的增删，刷新多少次都还是老样子。
#[tauri::command]
fn am_watch(
    app: AppHandle,
    dirs: Vec<String>,
    watch_state: State<WatchState>,
    state: State<AppState>,
) -> Result<usize, String> {
    /* 先把数据目录取出来再锁 watch_state：两个锁不叠着拿（别的地方只拿 AppState） */
    let data_dir = lock(&state).data_dir.clone();
    let mut guard = watch_state.0.lock().unwrap_or_else(|e| e.into_inner());

    // 先停旧的（线程里的 watcher 会被 drop，系统订阅随之取消）
    if let Some(old) = guard.take() {
        old.stop.store(true, Ordering::SeqCst);
    }

    /* AM-0025 F3①：不在盘上的路径**不再丢弃** —— 向上找最近存在的祖先（≤3 跳）。
       为什么：清单里某层当时不在盘（比如刚被外部删掉）时，旧代码 `filter(is_dir)`
       把它整条丢掉 → 那一层**永远不会被监听**，之后它的变化静默丢失。 */
    let mut paths: Vec<PathBuf> = Vec::new();
    for d in &dirs {
        let mut p = PathBuf::from(d);
        let mut hop = 0;
        while !p.is_dir() && hop < 3 {
            match p.parent() {
                Some(q) if !q.as_os_str().is_empty() => {
                    p = q.to_path_buf();
                    hop += 1;
                }
                _ => break,
            }
        }
        if p.is_dir() && !paths.iter().any(|x| x == &p) {
            paths.push(p);
        }
    }
    if paths.is_empty() {
        /* F3③：别静默 —— 旧监听已经在上一步停掉了，一个都没装上是"外部变更全部不刷新" */
        log_runtime_opt("watch: 清单里没有一个可用目录，未安装监听");
        return Ok(0);
    }
    log_runtime_opt(&format!("watch: 安装监听 {} 个目录", paths.len()));
    let n = paths.len();
    let stop = Arc::new(AtomicBool::new(false));
    let stop2 = stop.clone();

    std::thread::spawn(move || {
        let Some(w) = watch::watch_dirs(&paths) else {
            /* 监听装不上（目录被移走 / 权限 / 句柄耗尽）时命令仍返回 Ok(n)，
               按钮看着"成功"但外部改文件永远不会刷新 —— 至少留一行日志。 */
            log_runtime_opt("watch: 目录监听安装失败，外部变更不会自动刷新");
            return;
        };
        let mut pending: HashSet<String> = HashSet::new();
        /* AM-0025 F3④：把一批 pending 落地的动作抽成闭包 —— Timeout 与"退出前"共用。
           旧代码只在 Timeout 分支 drain，`stop → break` 在 flush 之前，
           于是前端任何一次 `am_watch` 重调（`watchSig` 变）都会把最后 <350ms 收到的
           pending **整批丢掉**。另外每批对账写一行统计日志（AC-25-15 的证据载体）。 */
        let flush = |pending: &mut HashSet<String>| {
            if pending.is_empty() {
                return;
            }
            let list: Vec<String> = pending.drain().collect();
            /* 只按**受影响目录**对账（`sync_fs_dirs`：删子树 / 补目录行 / 扫这一层文件），
               不递归全库、不全量重扫。用独立连接，不占主窗那把锁。 */
            match open_app(&data_dir) {
                Ok(mut a) => match a.sync_fs_dirs(&list) {
                    Ok(st) => log_runtime_opt(&format!(
                        "watch: 对账 {} 层（removed_dirs={} removed_assets={} new_dirs={}）",
                        list.len(),
                        st.removed_dirs,
                        st.removed_assets,
                        st.new_dirs
                    )),
                    Err(e) => log_runtime_opt(&format!("watch: 外部变更对账失败：{e}")),
                },
                Err(e) => log_runtime_opt(&format!("watch: 打开索引失败，跳过对账：{e}")),
            }
            let _ = app.emit("fs://changed", list);
        };
        loop {
            if stop2.load(Ordering::Relaxed) {
                /* F3②：退出前先 flush，别把最后那一批丢掉 */
                flush(&mut pending);
                break;
            }
            match w.receiver().recv_timeout(Duration::from_millis(350)) {
                Ok(dir) => {
                    pending.insert(dir.to_string_lossy().to_string());
                }
                Err(RecvTimeoutError::Timeout) => flush(&mut pending),
                Err(RecvTimeoutError::Disconnected) => {
                    flush(&mut pending);
                    break;
                }
            }
        }
    });

    *guard = Some(WatchCtl { stop });
    Ok(n)
}

/* ---------------- 拖出窗口（T01）：CF_HDROP，出的是原文件 ---------------- */

/// 光标位置 → 窗口内 CSS 像素。拆成两半：
///
/// - `client_origin_scale` 在主线程算一次（客户区屏幕原点 + DPI 缩放）——
///   拖拽期间窗口不会动，所以整个拖拽只取一次就够；
/// - `cursor_pos` 是拖拽期间工作线程每 30ms 调的，只有这一个 Win32 调用，
///   不去碰 tao / Tauri 的窗口对象（那些方法在工作线程上没有保证）。
///
/// 为什么用 `ClientToScreen` 而不是 `outer_position()`：后者是窗口外框（含标题栏），
/// 换算出来的 y 会比真实位置高一个标题栏，落点判定整体偏上。
#[cfg(windows)]
fn client_origin_scale(win: &tauri::WebviewWindow) -> Option<(i32, i32, f64)> {
    #[repr(C)]
    struct Point {
        x: i32,
        y: i32,
    }
    #[link(name = "user32")]
    extern "system" {
        fn ClientToScreen(hwnd: isize, p: *mut Point) -> i32;
        fn GetDpiForWindow(hwnd: isize) -> u32;
    }
    let hwnd = win.hwnd().ok()?.0 as isize;
    let mut p = Point { x: 0, y: 0 };
    if unsafe { ClientToScreen(hwnd, &mut p) } == 0 {
        return None;
    }
    let dpi = unsafe { GetDpiForWindow(hwnd) };
    let scale = if dpi == 0 { 1.0 } else { dpi as f64 / 96.0 };
    Some((p.x, p.y, scale))
}

#[cfg(windows)]
fn cursor_pos() -> Option<(i32, i32)> {
    #[repr(C)]
    struct Point {
        x: i32,
        y: i32,
    }
    #[link(name = "user32")]
    extern "system" {
        fn GetCursorPos(p: *mut Point) -> i32;
    }
    let mut p = Point { x: 0, y: 0 };
    if unsafe { GetCursorPos(&mut p) } == 0 {
        None
    } else {
        Some((p.x, p.y))
    }
}

#[cfg(not(windows))]
fn cursor_pos() -> Option<(i32, i32)> {
    None
}

#[cfg(not(windows))]
fn client_origin_scale(_win: &tauri::WebviewWindow) -> Option<(i32, i32, f64)> {
    None
}

/// 屏幕坐标 → 窗口内 CSS 像素
fn to_css(origin: (i32, i32, f64), p: (i32, i32)) -> (f64, f64) {
    (
        (p.0 - origin.0) as f64 / origin.2,
        (p.1 - origin.1) as f64 / origin.2,
    )
}

/// 把素材拖出窗口 —— 拖到 PS / 资源管理器 / 浏览器地址栏。
///
/// 三条纪律（规格 §2.4）：
/// 1. **必须 `run_on_main_thread` 后立刻返回**：`DoDragDrop` 会开一个模态消息循环，
///    在命令线程里调它，拖完之前整个 IPC 都被它占着；
/// 2. 出去的是**磁盘原文件**（`DragItem::Files` → CF_HDROP），不是缩略图；
/// 3. COPY|MOVE 同时允许（vendor 补丁，0.4.12）—— 落点自己选：
///    资源管理器/桌面**同盘=移动**（不再复制出副本，owner 2026-11-21）、
///    跨盘=复制；PS / 浏览器只认 COPY，拖过去照旧是复制。
#[tauri::command]
fn am_drag_out(
    app: AppHandle,
    window: tauri::WebviewWindow,
    paths: Vec<String>,
    preview_id: Option<i64>,
    state: State<AppState>,
) -> Result<(), String> {
    let files: Vec<PathBuf> = paths
        .into_iter()
        .map(PathBuf::from)
        .filter(|p| p.exists())
        .collect();
    if files.is_empty() {
        return Err("要拖的文件已经不在了（可能刚被移动或删除）".into());
    }
    // 一次最多 50 个：再多，很多目标程序会把拖拽当成误操作直接拒收
    let files: Vec<PathBuf> = files.into_iter().take(50).collect();

    // 拖拽时跟着鼠标的那张小图：拿缓存里的 WebP 缩成 96px 的 PNG（WIC 认 PNG，不认 WebP）
    let preview = preview_id.and_then(|id| {
        let a = lock(&state);
        let mut a = a;
        a.ensure_thumb(id, 128)
            .ok()
            .flatten()
            .and_then(|o| fsops::drag_preview_png(&o.path, 96))
    });

    let win = window.clone();
    window
        .run_on_main_thread(move || {
            let image = match preview {
                Some(png) => drag::Image::Raw(png),
                // 没有预览就用目标文件夹里那张图占位（drag crate 的兜底）
                None => drag::Image::File(files[0].clone()),
            };
            let app2 = app.clone();
            let win2 = win.clone();

            /* 拖放期间的**跟手浮层**靠这条线程推：OLE 模态循环占住主线程，
               WebView 收不到 mousemove、drag-over 事件也不持续（owner 2026-11-20
               实测拖回来浮层不跟手）。GetCursorPos 是纯 Win32 调用，任何线程都能调，
               16ms 一拍 push 给前端 —— 不依赖消息循环的活跃度。 */
            let origin = client_origin_scale(&win);
            let stop_poll = Arc::new(AtomicBool::new(false));
            let stop_poll2 = stop_poll.clone();
            let stop_poll3 = stop_poll.clone();
            let app_poll = app.clone();
            std::thread::spawn(move || {
                while !stop_poll2.load(Ordering::SeqCst) {
                    if let (Some(o), Some(p)) = (origin, cursor_pos()) {
                        let (lx, ly) = to_css(o, p);
                        let _ = app_poll.emit(
                            "am://drag-move",
                            serde_json::json!({ "x": lx, "y": ly }),
                        );
                    }
                    std::thread::sleep(std::time::Duration::from_millis(16));
                }
            });

            let r = drag::start_drag(
                &win,
                drag::DragItem::Files(files),
                image,
                move |result, pos| {
                    stop_poll3.store(true, Ordering::SeqCst);
                    // 松手位置换成本窗口的 CSS 像素，前端据此判断落在哪
                    let (lx, ly) = match (client_origin_scale(&win2), cursor_pos()) {
                        (Some(o), Some(p)) => to_css(o, p),
                        _ => {
                            let scale = win2.scale_factor().unwrap_or(1.0).max(0.5);
                            let origin = win2.inner_position().map(|p| (p.x, p.y)).unwrap_or((0, 0));
                            ((pos.x - origin.0) as f64 / scale, (pos.y - origin.1) as f64 / scale)
                        }
                    };
                    let payload = serde_json::json!({
                        "x": lx,
                        "y": ly,
                        "dropped": matches!(result, drag::DragResult::Dropped),
                    });
                    if let Err(e) = app2.emit("am://drag-end", payload) {
                        eprintln!("拖拽结束事件没发出去：{e}");
                    }
                },
                drag::Options { mode: drag::DragMode::Copy, ..Default::default() },
            );
            if let Err(e) = r {
                eprintln!("拖拽启动失败：{e}");
                stop_poll.store(true, Ordering::SeqCst);
            }
        })
        .map_err(|e| format!("启动拖拽失败：{e}"))?;
    Ok(())
}

/// 重建索引（T13）：清索引 + 全量重扫所有库根。后台跑，进度复用 `scan://progress`。
#[tauri::command]
fn am_rebuild_index(app: AppHandle, state: State<AppState>) -> Result<(), String> {
    let ctl = scan_ctl();
    if ctl.busy.swap(true, Ordering::SeqCst) {
        return Err("已经在扫描了，等这次跑完（或点取消）".into());
    }
    ctl.cancel.store(false, Ordering::SeqCst);
    let data_dir = lock(&state).data_dir.clone();
    let cancel = ctl.cancel.clone();

    std::thread::spawn(move || {
        let mut failed: Option<String> = None;
        match open_app(&data_dir) {
            Ok(mut a) => match a.rebuild(&cancel, None, |p| {
                let _ = app.emit("scan://progress", p);
            }) {
                Ok(s) => {
                    let msg = format!(
                        "重建完成：{} 个目录 · {} 个文件 · {:.1} 秒",
                        s.dirs,
                        s.files,
                        s.elapsed_ms as f64 / 1000.0
                    );
                    let _ = app.emit("scan://done", ScanDone { ok: true, message: msg, stats: s });
                }
                Err(e) => failed = Some(e),
            },
            Err(e) => failed = Some(e),
        }
        if let Some(e) = failed {
            let _ = app.emit(
                "scan://done",
                ScanDone { ok: false, message: e, stats: ScanStats::default() },
            );
        }
        scan_ctl().busy.store(false, Ordering::SeqCst);
    });
    Ok(())
}

/// 本地时间戳 `YYYYMMDD-HHMM`：导出文件默认名里的那一刻。
///
/// 为什么不直接用 `db::now_ts()`（unix 秒）：文件名是给人看的，
/// `我的库-userdata-20261120-2143.D-AssetManager` 一眼就知道是哪个库、哪天的备份。
/// 取**本地时间**而不是 UTC：用户在上海，文件名写着 8 小时前的那一刻只会让人困惑。
/// 拿不到系统时间（理论上不会）就退回 unix 秒，别让导出失败。
#[cfg(windows)]
fn local_parts() -> Option<(u16, u16, u16, u16, u16)> {
    #[repr(C)]
    #[derive(Default)]
    struct SystemTime {
        year: u16,
        month: u16,
        day_of_week: u16,
        day: u16,
        hour: u16,
        minute: u16,
        second: u16,
        millis: u16,
    }
    extern "system" {
        fn GetLocalTime(out: *mut SystemTime);
    }
    let mut t = SystemTime::default();
    unsafe { GetLocalTime(&mut t) };
    if t.year == 0 {
        return None;
    }
    Some((t.year, t.month, t.day, t.hour, t.minute))
}

#[cfg(not(windows))]
fn local_parts() -> Option<(u16, u16, u16, u16, u16)> {
    None
}

/// `YYYYMMDD` —— 整库 zip 的名字只要"哪一天"，不要时分（一天导几次不该有歧义，
/// 重名时由系统文件对话框自己加 `(2)`）。
fn local_ymd() -> String {
    match local_parts() {
        Some((y, m, d, _, _)) => format!("{y:04}{m:02}{d:02}"),
        None => db::now_ts().to_string(),
    }
}

fn local_stamp() -> String {
    match local_parts() {
        Some((y, m, d, hh, mm)) => format!("{y:04}{m:02}{d:02}-{hh:02}{mm:02}"),
        None => db::now_ts().to_string(),
    }
}

/// 导出用户层数据（T13）：**按库导**，文件名带库名，落在数据目录，返回完整路径。
///
/// `path` = 库根（或库内任意路径）；`None` = 当前库。0.4.5 起不再"一锅全导"：
/// 用户点的是"这个库的数据"，导出全库只会让人以为数据又混在一起了。
///
/// 后缀 0.4.2 从 `.json` → `.L-AssetManager`，0.4.5 再改成 `.D-AssetManager`（D = Data）。
/// **内容格式一个字都没改** —— 老的 `.L` 文件照样能导入（类型判定只看内容，不看扩展名）。
/// 导出库数据（评分 / 备注 / 标签关联）。大库要序列化几十 MB，别在主线程做。
///
/// 短锁只取「数据目录 + 目标库」，真正的读库 + 序列化 + 写盘放在 blocking 线程的
/// **独立 App 连接**里（和 `am_scan_start` / `am_move_start` 同一条路线，不抢全局锁）。
#[tauri::command]
async fn am_export_userdata(
    path: Option<String>,
    state: State<'_, AppState>,
) -> Result<Option<String>, String> {
    let (data_dir, lib_id, label) = {
        let app = lock(&state);
        let lib_id = match path.as_deref() {
            Some(p) => app
                .lib_for_path(p)
                .ok_or_else(|| format!("这个路径不在任何素材库里：{p}"))?,
            None => app
                .current_lib_id()
                .ok_or_else(|| "还没有选中素材库".to_string())?,
        };
        let label = app.lib_label(lib_id).unwrap_or_else(|| "素材库".into());
        (app.data_dir.clone(), lib_id, label)
    };
    let name = format!(
        "{}-userdata-{}.D-AssetManager",
        am_core::pack::safe_file_stem(&label),
        local_stamp()
    );
    /* 落点一律由用户选（2026-11-25 owner：导出的东西全部改自定义位置）。
       原来写死在 `data_dir`，用户根本不知道文件去哪了。取消 = 返回 None，不是错误。 */
    let picked = rfd::AsyncFileDialog::new()
        .set_title("导出用户数据（不含原图）")
        .set_file_name(name)
        .add_filter("AssetManager 用户数据", &["D-AssetManager"])
        .save_file()
        .await;
    let Some(h) = picked else { return Ok(None) };
    let target = h.path().to_path_buf();
    tauri::async_runtime::spawn_blocking(move || {
        let app = open_app(&data_dir)?;
        let json = app.export_userdata(Some(lib_id))?;
        std::fs::write(&target, json).map_err(|e| format!("写文件失败：{e}"))?;
        Ok::<String, String>(target.to_string_lossy().to_string())
    })
    .await
    .map_err(|e| format!("导出任务异常：{e}"))?
    .map(Some)
}

/// 原生文件夹选择器（T15）。`rfd` 走系统 IFileDialog，比让用户手打路径靠谱得多。
///
/// 返回 `None` = 用户点了取消（不是错误）。
#[tauri::command]
fn am_pick_folder(title: Option<String>) -> Option<String> {
    let mut d = rfd::FileDialog::new();
    if let Some(t) = title {
        d = d.set_title(&t);
    }
    d.pick_folder().map(|p| p.to_string_lossy().to_string())
}

/// 侧栏「回收站」：打开 Windows 回收站（不做自己的回收站面板 —— 系统那份已经够用，
/// 而且删除本来就是交给系统的，自己再维护一套只会两边不同步）
#[tauri::command]
fn am_open_recycle() -> Result<(), String> {
    fsops::open_recycle_bin()
}

#[tauri::command]
fn am_reveal(path: String) -> Result<(), String> {
    fsops::reveal_in_explorer(std::path::Path::new(&path))
}

/// 用系统默认程序打开**原文件**（缩略图只是显示层，这里绝不碰缓存里的 webp）
///
/// 0.5.14：**必须校验归属**。此前这里对前端传来的路径零校验，`ShellExecuteW("open")`
/// 拿到一个 `.exe/.lnk/.bat` 就是本地代码执行 —— 和 `am_delete` 用同一道库根闸门。
#[tauri::command]
fn am_open_path(path: String, state: State<AppState>) -> Result<(), String> {
    let app = lock(&state);
    ensure_path_trusted(&app, "打开", Path::new(&path))?;
    fsops::open_with_default(Path::new(&path))
}

/// 把**原文件**放进剪贴板（CF_HDROP）—— 粘贴出去的是真文件，不是缩略图
///
/// AM-0038：和 `am_peek_copy_file` 同一条路（主窗右键「复制原文件」与 Ctrl+C 都走这里），
/// 所以**留痕口径也必须一致** —— 否则同一个失败在主窗有 toast、在贴图窗什么都没有，
/// 下次排查还是只能猜。
#[tauri::command]
fn am_copy_files(paths: Vec<String>) -> Result<(), String> {
    let list: Vec<PathBuf> = paths.iter().map(PathBuf::from).collect();
    match fsops::copy_files_to_clipboard(&list) {
        Ok(()) => {
            log_runtime_opt(&format!(
                "copy files ok n={} {}",
                list.len(),
                brief_paths(&list)
            ));
            Ok(())
        }
        Err(e) => {
            log_runtime_opt(&format!(
                "copy files FAIL clipboard n={} {}：{e}",
                list.len(),
                brief_paths(&list)
            ));
            Err(e)
        }
    }
}

/// 最近 `ms` 毫秒内，**真人**按下的键是不是 `vk`（虚拟键码）。
///
/// 0.4.25 起 Ctrl+C →「复制原文件」的第一道闸。为什么要放到 Rust：
/// 本机有程序会向前台窗口持续注入 Ctrl+C（`core/src/keywatch.rs` 顶部记着来龙去脉），
/// 而 `isTrusted` 对系统级注入同样是 `true`，前端分辨不出一条键盘消息是人是机。
/// LL 键盘钩子的 `LLKHF_INJECTED` 是唯一可靠判据。
///
/// **判不了就放行**（钩子没装上 / 非 Windows）：宁可让快捷键可用，也不能让它变成哑键 ——
/// 这条口径和 `keywatch::real_key_matches` 完全一致。
#[tauri::command]
fn am_key_recent(vk: u32, ms: Option<u64>) -> bool {
    let pass = keywatch::real_key_matches(vk, ms.unwrap_or(1200));
    if let Some(d) = LOG_DIR.get() {
        let (inst, seen, last) = keywatch::state();
        log_runtime(
            d,
            &format!("copy gate vk={vk:#x} pass={pass} installed={inst} seen={seen} last={last:?}"),
        );
    }
    pass
}

/// 主窗 Ctrl+C 被**前端前置闸**挡下时留一行痕（AM-0038）。
///
/// 为什么需要它：主窗「Ctrl+C = 复制原文件」前面有三道前置闸（`e.repeat` /
/// 「在复制文字」语境 / 没有选中）。这三道以前全是**静默 return** ——
/// runtime.log 里连 `copy gate` 那行都不会出现，事后完全分不清
/// 「没按」「被前端挡了」「被 Rust 的注入闸挡了」。
/// AM-0038 定位就卡在这儿：3 天里 15 条 `copy gate` 全是注入键（`last` 停在几十秒前的
/// 别的键上），真人按的那次一条都没留下。
///
/// 只留痕，**不参与放行判断**（别在这儿写任何"放行"逻辑）。
#[tauri::command]
fn am_copy_trace(reason: String) {
    log_runtime_opt(&format!("ctrl+c skipped：{reason}"));
}

/* ---------------- 调整尺寸（P2.5 T38） ---------------- */
/* 「另存为」直接复用上面的 `am_save_as`（原样复制字节，任何格式都成立）。 */

/// 缩放另存：`max_edge` = 长边上限（0 = 只转格式不缩放）。
///
/// 目标扩展名由用户在对话框里选（.png / .jpg / .webp 过滤器），
/// 没写扩展名就按 `format` 补上。
#[tauri::command]
async fn am_resize_save(
    path: String,
    max_edge: u32,
    format: Option<String>,
) -> Result<Option<ResizeOut>, String> {
    let src = PathBuf::from(&path);
    if !am_core::imgops::resizable(&src) {
        return Err("这个格式没法重新编码（动图/RAW/PSD/PDF 只能「另存为」原样复制）".into());
    }
    let fmt = format.unwrap_or_else(|| "png".into()).to_lowercase();
    let stem = src
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "image".into());
    let suggest = if max_edge > 0 {
        format!("{stem}_{max_edge}.{fmt}")
    } else {
        format!("{stem}.{fmt}")
    };
    let mut dlg = rfd::AsyncFileDialog::new()
        .set_file_name(&suggest)
        .add_filter("PNG", &["png"])
        .add_filter("JPEG", &["jpg", "jpeg"])
        .add_filter("WebP", &["webp"]);
    if let Some(d) = src.parent() {
        dlg = dlg.set_directory(d);
    }
    let Some(picked) = dlg.save_file().await else {
        return Ok(None);
    };
    let mut dst = picked.path().to_path_buf();
    if dst.extension().is_none() {
        dst.set_extension(&fmt);
    }
    let (w, h, bytes) = am_core::imgops::resized_to(&src, &dst, max_edge)?;
    Ok(Some(ResizeOut {
        path: dst.to_string_lossy().to_string(),
        width: w,
        height: h,
        bytes,
    }))
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct ResizeOut {
    path: String,
    width: u32,
    height: u32,
    bytes: u64,
}

/// 读 EXIF 拍摄信息（T41）。读不到就是 `None`，界面那一段直接不显示。
#[tauri::command]
async fn am_exif(path: String) -> Result<Option<am_core::exif::Exif>, String> {
    let p = PathBuf::from(path);
    Ok(tauri::async_runtime::spawn_blocking(move || am_core::exif::read(&p))
        .await
        .unwrap_or(None))
}

#[tauri::command]
fn am_rename(path: String, name: String, state: State<AppState>) -> Result<String, String> {
    let mut app = lock(&state);
    let out = {
        let ops = fsops::FsOps::new(app.conn_for_path(&path)?);
        ops.rename(std::path::Path::new(&path), &name)?
    };
    let to = out.to_string_lossy().to_string();
    /* AM-0023：改名进命令簿（undo 改回原名、redo 再改一次；同名冲突一律跳过不覆盖） */
    note_step(
        &mut app,
        "rename",
        vec![am_core::undo::Sub::FsRename {
            from: path.clone(),
            to: to.clone(),
        }],
    );
    Ok(to)
}

#[tauri::command]
fn am_mkdir(parent: String, name: String, state: State<AppState>) -> Result<String, String> {
    let mut app = lock(&state);
    let out = {
        let ops = fsops::FsOps::new(app.conn_for_path(&parent)?);
        ops.mkdir(std::path::Path::new(&parent), &name)?
    };
    let made = out.to_string_lossy().to_string();
    /* AM-0023：新建文件夹进命令簿（undo 只在目录为空时才删，不递归删文件） */
    note_step(
        &mut app,
        "mkdir",
        vec![am_core::undo::Sub::FsMkdir {
            path: made.clone(),
        }],
    );
    /* **空目录自己也要有目录行**（owner 2026-11-19）：`scan_one_dir` 只索引文件，
       不写子目录行 —— 只刷父目录的话，新建的文件夹在树里依然看不见。 */
    if let Err(e) = app.index_new_dir(&made, &parent) {
        if let Some(d) = LOG_DIR.get() {
            log_runtime(d, &format!("mkdir index FAIL {made}：{e}"));
        }
    }
    /* 父目录再扫一遍：目录 mtime 变了，增量扫描的判据要对齐（顺手索引里面的文件，通常是空的）。 */
    let mut dirty: HashSet<PathBuf> = HashSet::new();
    dirty.insert(PathBuf::from(&parent));
    refresh_dirs(&mut app, &dirty);
    Ok(made)
}

/// 删除一个**子文件夹**（AM-0025）：整个文件夹（含内容）→ Windows 回收站，成功后摘索引。
///
/// 薄壳：越界校验 / 送回收站 / 摘索引全在 `App::delete_dir`（core，可单测）。
/// **不走应用内回收站、不写 `ops`**（软件内不可撤销 —— 见 core 里那段注释）。
#[tauri::command]
fn am_delete_dir(path: String, state: State<AppState>) -> Result<am_core::DirDelete, String> {
    let mut app = lock(&state);
    app.delete_dir(&path)
}

/// 落盘前的体检（T05）：给前端弹「>100 个 / >2GB」与「同名三选」用。
/// 「库外路径一律拒绝」的共用实现（0.4.24 整理：am_delete / am_move / am_move_plan
/// 三处原本各复制一份）。
///
/// `action` 只进错误文案（"删除"/"移动"），保证各命令的提示原文不变；
/// 有一条路径不在已登记素材库内就整批拒绝，报错最多列出前三条。
fn ensure_inside_libs(app: &App, action: &str, paths: &[&str]) -> Result<(), String> {
    let bad: Vec<&str> = paths
        .iter()
        .filter(|p| app.lib_for_path(p).is_none())
        .copied()
        .collect();
    if bad.is_empty() {
        return Ok(());
    }
    Err(format!(
        "拒绝{action}：以下 {} 条路径不属于任何素材库：{}",
        bad.len(),
        bad.iter().take(3).copied().collect::<Vec<_>>().join("、")
    ))
}

/// 「这条路径可以给软件自己动」的闸门（0.5.14）：库根内 **或** 软件自己落盘的地方。
///
/// 为什么不能只复用 `ensure_inside_libs`：截图 / 贴图 / 剪贴板图落在 `screenshots`
/// 与 `<数据目录>/trash`，它们不属于任何用户素材库 —— 只认库根的话，
/// 「截图后打开原文件」「贴图另存到截图库」会全部失效。
/// 库内判定走 `lib_for_path`（它自己已经拒绝含 `..` 的路径），两处额外目录再规范化后比前缀。
fn path_trusted(app: &App, p: &Path) -> bool {
    if app.lib_for_path(&p.to_string_lossy()).is_some() {
        return true;
    }
    let Ok(full) = p.canonicalize() else {
        return false;
    };
    /* 截图在「贴到桌面」之前先落一张 `%TEMP%\am-snip-<pid+ts>.png`（见 `snip_full`），
       贴图窗的「存到素材库 / 复制文件」拿到的就是这个路径 —— 不放到白名单里，
       截图后贴图再存库会直接报"不属于任何素材库"。只认我们自己命名的文件，
       不放开整个临时目录（否则等于把闸门拆了）。 */
    let in_temp = |f: &Path| {
        let Ok(dir) = std::env::temp_dir().canonicalize() else {
            return false;
        };
        if f.parent() != Some(dir.as_path()) {
            return false;
        }
        f.file_name()
            .and_then(|n| n.to_str())
            .map(|n| n.starts_with("am-snip-") && n.ends_with(".png"))
            .unwrap_or(false)
    };
    if in_temp(&full) {
        return true;
    }
    [shot_dir(), app.data_dir.join("trash")]
        .iter()
        .filter_map(|d| d.canonicalize().ok())
        .any(|d| full.starts_with(&d))
}

/// `path_trusted` 的报错版：文案跟 `ensure_inside_libs` 一个口吻，明确指出被拒的路径。
fn ensure_path_trusted(app: &App, action: &str, p: &Path) -> Result<(), String> {
    if path_trusted(app, p) {
        return Ok(());
    }
    Err(format!(
        "拒绝{action}：这个路径不属于任何素材库（也不在截图目录/回收站里）：{}",
        p.display()
    ))
}

#[tauri::command]
fn am_move_plan(
    paths: Vec<String>,
    target: String,
    state: State<AppState>,
) -> Result<am_core::fsops::MovePlan, String> {
    /* 预览也校验（0.4.24）：早失败比"预览完 apply 才报错"体验好，
       且和 am_move 的语义保持一致 —— 库外路径在预览阶段就明确拒绝。 */
    let app = lock(&state);
    let mut all: Vec<&str> = paths.iter().map(|s| s.as_str()).collect();
    all.push(target.as_str());
    ensure_inside_libs(&app, "移动", &all)?;
    let list: Vec<PathBuf> = paths.iter().map(PathBuf::from).collect();
    fsops::plan_move(&list, Path::new(&target))
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct MoveOutcome {
    moved: i64,
    skipped: Vec<String>,
    renamed: Vec<String>,
    replaced: Vec<String>,
    /// 跟着文件走过去的**分类归属**（0.8：分类只有一份，归属就是 `shelf_items` 的一行）。
    /// 0.4.5 起跨库移动不再是"搬完变白纸"——搬了多少条，这里如实报。
    carried: am_core::carry::RebindReport,
}

/// 路径 → 全局素材 id（认不出就跳过：库外文件没有归属可搬）。
///
/// 为什么不在 core 里做：那是"界面/命令层"的事 —— core 的 `carry::capture` 收的是 gid，
/// 由调用方负责把"用户拖的这些东西"翻译成"索引里的哪几行"（core 不知道拖拽语义）。
fn gids_of_paths(a: &App, paths: &[String]) -> Vec<i64> {
    let mut out: Vec<i64> = Vec::new();
    for p in paths {
        let Some(lib_id) = a.lib_for_path(p) else { continue };
        let Ok(conn) = a.conn_for_path(p) else { continue };
        if let Ok(Some(local)) = am_core::db::asset_id_by_path(conn, p) {
            out.push(am_core::gid(lib_id, local));
        }
    }
    out
}

/// 移动**之前**拍下分类归属（`carry::capture`）。
///
/// 失败不让移动失败 —— 文件该搬还是要搬，只是这次没有归属要带（报告里如实为 0）。
fn capture_shelf_carries(
    a: &App,
    paths: &[String],
) -> Result<Vec<am_core::carry::Carry>, String> {
    let gids = gids_of_paths(a, paths);
    if gids.is_empty() {
        return Ok(Vec::new());
    }
    am_core::carry::capture(a.shelf_db(), a, &gids)
}

/// 移动 + 重扫**之后**把归属搬到新 gid（`carry::rebind_moved`）。
///
/// 搬运失败**不当作移动失败** —— 文件已经动了，报错只会让用户以为要重来；
/// 认不回来的那些留占位（交给 `am_shelf_repair` 慢慢认）。
fn rebind_moved_shelves(
    a: &App,
    carries: &[am_core::carry::Carry],
    pairs: &[(String, String)],
) -> am_core::carry::RebindReport {
    match am_core::carry::rebind_moved(a.shelf_db(), a, carries, pairs) {
        Ok(rep) => rep,
        Err(e) => {
            eprintln!("[AssetManager] 移动后的归属搬运失败（文件已经搬好，分类归属留给 repair）：{e}");
            am_core::carry::RebindReport {
                carries: carries.len(),
                skipped: carries.len() as i64,
                ..Default::default()
            }
        }
    }
}

/// 真移动（T02）。`policy` 由「同名三选」决定；索引在同一个命令里刷新，
/// 所以网格不用等下次扫描就已经是对的。
#[tauri::command]
fn am_move(
    paths: Vec<String>,
    target: String,
    policy: Option<MovePolicy>,
    state: State<AppState>,
) -> Result<MoveOutcome, String> {
    let mut app = lock(&state);
    /* 0.4.24：**所有**源路径与目标目录都必须落在素材库内。
       原来只拿 paths[0] 判归属（拿它的库连接当 FsOps 的库），
       混进一条库内路径就能把任意库外文件一起搬走；`target` 也从不校验 ——
       `policy=Replace` 时会先把目标同名项送进系统回收站。
       这里的校验是全量的：任何一条不在库内就整批拒绝。 */
    let mut all: Vec<&str> = paths.iter().map(|s| s.as_str()).collect();
    all.push(target.as_str());
    ensure_inside_libs(&app, "移动", &all)?;
    let first = paths
        .first()
        .ok_or_else(|| "没有要移动的文件".to_string())?;
    /* 抓归属必须在 mv 之前：重扫会 DELETE 源行，`shelf_items.asset_gid` 随即指向空。
       0.8 搬的是 gid（`carry`），不再搬"标签名 / 分组名"（旧 `AssetCarry` 已删）。 */
    let carries = capture_shelf_carries(&app, &paths)?;
    /* 哪些是整目录移动，也得在 mv 之前记 —— 移动之后源路径就没了 */
    let dirs = dir_keys(&paths);
    let ops = fsops::FsOps::new(app.conn_for_path(first)?);
    let list: Vec<PathBuf> = paths.iter().map(PathBuf::from).collect();
    let ext = ops.mv_with(&list, Path::new(&target), policy.unwrap_or_default())?;

    // 索引跟着动：老目录与新目录各重扫一层（只读元数据，几十毫秒）
    let mut dirty: HashSet<PathBuf> = HashSet::new();
    for (from, to) in &ext.pairs {
        if let Some(p) = Path::new(from).parent() {
            dirty.insert(p.to_path_buf());
        }
        if let Some(p) = Path::new(to).parent() {
            dirty.insert(p.to_path_buf());
        }
    }
    refresh_dirs(&mut app, &dirty);
    /* 整目录移动：源子树清空、目标子树递归索引（否则子目录里的图两边都不对） */
    resync_moved_dirs(&mut app, &dir_moves_of(&ext.pairs, &dirs));

    /* 重扫完再写回：目标库的新行这时才存在。
       搬运失败**不当作移动失败** —— 文件已经动了，报错只会让用户以为要重来。 */
    let pairs: Vec<(String, String)> = ext.pairs.clone();
    let carried = rebind_moved_shelves(&app, &carries, &pairs);

    /* AM-0023：移动进命令簿（undo 反向搬回去、redo 再搬一次；同名一律跳过不覆盖） */
    note_step(&mut app, "move", vec![am_core::undo::Sub::FsMove { pairs }]);

    Ok(MoveOutcome {
        moved: ext.report.moved,
        skipped: ext.report.skipped,
        renamed: ext.report.renamed.iter().map(|(o, n)| format!("{} → {}", o, n)).collect(),
        replaced: ext.report.replaced,
        carried,
    })
}

/// 有移动在跑吗（后台线程正在复制的目录不允许并发再来一次，
/// 两条线程对着同一个目标目录会互相覆盖同名判定）。
fn move_busy() -> &'static AtomicBool {
    static B: AtomicBool = AtomicBool::new(false);
    &B
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct MoveDone {
    ok: bool,
    message: String,
    outcome: Option<MoveOutcome>,
}

/// 后台移动（缺陷 #7 收口）：跨盘走「复制 → 删源」，几百 MB 的单文件能跑十几秒。
/// 以前同步执行时整条命令一直不返回，进度条一格不动，用户只能猜是不是卡死了。
/// 现在照 `am_scan_start` 那套：**独立线程 + 独立连接**，
/// 逐项进度发 `move://progress`，结束发 `move://done`；主连接不占锁，列表与缩略图照常能用。
#[tauri::command]
fn am_move_start(
    app: AppHandle,
    paths: Vec<String>,
    target: String,
    policy: Option<MovePolicy>,
    state: State<AppState>,
) -> Result<(), String> {
    if move_busy().swap(true, Ordering::SeqCst) {
        return Err("上一次移动还没结束，等它跑完".into());
    }
    let data_dir = lock(&state).data_dir.clone();
    std::thread::spawn(move || {
        let mut err: Option<String> = None;
        let mut outcome: Option<MoveOutcome> = None;

        match open_app(&data_dir) {
            Ok(mut a) => {
                let list: Vec<PathBuf> = paths.iter().map(PathBuf::from).collect();
                    /* 抓数据必须在 mv 之前（重扫会删源行）；抓不到就继续搬，只是没有可带的东西。
                       放在 `res` 块外：块里只做搬运，搬完还要用这批快照写回目标库。 */
                    let carries = capture_shelf_carries(&a, &paths).unwrap_or_default();
                    let dirs = dir_keys(&paths);
                    let res = {
                    let Some(first) = list.first().cloned() else {
                        let _ = app.emit("move://done", MoveDone {
                            ok: false,
                            message: "没有要移动的文件".into(),
                            outcome: None,
                        });
                        move_busy().store(false, Ordering::SeqCst);
                        return;
                    };
                    let Ok(conn) = a.conn_for_path(&first.to_string_lossy()) else {
                        let _ = app.emit("move://done", MoveDone {
                            ok: false,
                            message: "这些文件不在任何素材库里".into(),
                            outcome: None,
                        });
                        move_busy().store(false, Ordering::SeqCst);
                        return;
                    };
                    let ops = fsops::FsOps::new(conn);
                    ops.mv_with_progress(
                        &list,
                        Path::new(&target),
                        policy.unwrap_or_default(),
                        |p| {
                            let _ = app.emit("move://progress", p);
                        },
                    )
                };
                match res {
                    Ok(ext) => {
                        // 索引跟着动：老目录与新目录各重扫一层（只读元数据，几十毫秒）
                        let mut dirty: HashSet<PathBuf> = HashSet::new();
                        for (from, to) in &ext.pairs {
                            if let Some(p) = Path::new(from).parent() {
                                dirty.insert(p.to_path_buf());
                            }
                            if let Some(p) = Path::new(to).parent() {
                                dirty.insert(p.to_path_buf());
                            }
                        }
                        refresh_dirs(&mut a, &dirty);
                        resync_moved_dirs(&mut a, &dir_moves_of(&ext.pairs, &dirs));
                        /* 重扫完再写回：目标库的新行这时才存在 */
                        let pairs: Vec<(String, String)> = ext.pairs.clone();
                        let carried = rebind_moved_shelves(&a, &carries, &pairs);
                        /* AM-0023：跨盘移动是后台线程跑的，**在这里**（线程收尾、拿到真实
                           moved 列表之后）记账 —— 记账口径与同步 am_move 完全一致。 */
                        note_step(&mut a, "move", vec![am_core::undo::Sub::FsMove { pairs: pairs.clone() }]);
                        outcome = Some(MoveOutcome {
                            moved: ext.report.moved,
                            skipped: ext.report.skipped,
                            renamed: ext.report.renamed.iter().map(|(o, n)| format!("{} → {}", o, n)).collect(),
                            replaced: ext.report.replaced,
                            carried,
                        });
                    }
                    Err(e) => err = Some(e),
                }
            }
            Err(e) => err = Some(e),
        }

        let message = match (&err, &outcome) {
            (Some(e), _) => e.clone(),
            (None, Some(o)) => {
                let mut bits: Vec<String> = Vec::new();
                if o.moved > 0 {
                    bits.push(format!("移动 {} 项", o.moved));
                }
                if !o.renamed.is_empty() {
                    bits.push(format!("改名 {} 项", o.renamed.len()));
                }
                if !o.replaced.is_empty() {
                    bits.push(format!("替换 {} 项（旧的在回收站）", o.replaced.len()));
                }
                if !o.skipped.is_empty() {
                    bits.push(format!("跳过 {} 项", o.skipped.len()));
                }
                /* 跨库/跨目录移动带走了什么，明说一句：
                   "归属 3 条（2 个分类）" 比一句"移动成功"让人放心得多 */
                let c = &o.carried;
                if c.rebound > 0 {
                    bits.push(format!("带走归属 {} 条（{} 个分类）", c.rebound, c.shelves));
                }
                if c.skipped > 0 {
                    bits.push(format!("{} 条归属没认回来（已留占位）", c.skipped));
                }
                if bits.is_empty() {
                    "没有移动任何文件".into()
                } else {
                    bits.join(" · ")
                }
            }
            _ => "移动结束（没有拿到结果）".into(),
        };
        let ok = err.is_none() && outcome.as_ref().map(|o| o.moved > 0).unwrap_or(false);
        let _ = app.emit("move://done", MoveDone { ok, message, outcome });
        move_busy().store(false, Ordering::SeqCst);
    });
    Ok(())
}

#[tauri::command]
fn am_delete(paths: Vec<String>, state: State<AppState>) -> Result<usize, String> {
    let mut app = lock(&state);
    /* **删除只能作用于已登记素材库内的路径**（0.4.24）。
       这是全软件破坏面最大的命令（路径会进应用回收站），此前对 IPC 传来的
       路径零校验 —— webview 里任何脚本注入（或前端 bug）都能删到库外。
       逐条校验、失败关闭：有一条不在库内就整批拒绝。 */
    let refs: Vec<&str> = paths.iter().map(|s| s.as_str()).collect();
    ensure_inside_libs(&app, "删除", &refs)?;
    let list: Vec<PathBuf> = paths.iter().map(PathBuf::from).collect();
    /* 删除 = **搬进应用内回收站**（owner 2026-11-17，照 FontManager）：
       文件挪到 <数据目录>/trash/ + `.amtrash` 账本，回收站页面能还原 / 彻底删除 / 清空。 */
    let entries = am_core::trash::put(&app.data_dir, &list)?;
    /* AM-0023：删除进命令簿（undo = 还原到原位置，redo = 再送一次回收站）。
       ids 会在重放后回写（回收站条目 id 会换），所以 paths 也要存一份。 */
    let del_ids: Vec<String> = entries.iter().map(|e| e.id.clone()).collect();
    note_step(
        &mut app,
        "delete",
        vec![am_core::undo::Sub::TrashPut {
            ids: del_ids,
            paths: paths.clone(),
        }],
    );
    let dirty: HashSet<PathBuf> = list
        .iter()
        .filter_map(|p| p.parent().map(|x| x.to_path_buf()))
        .collect();
    refresh_dirs(&mut app, &dirty);
    /* 删掉的图可能把某个分类腾空。0.8 **不在这里顺手清空壳**：
       清理是显式动作（`am_shelf_prune_empty`，默认 dry-run），
       删除路径上再叠一层破坏性遍历，出事时说不清是谁干的。
       空成员不会丢任何东西 —— 分类还在侧栏，用户自己决定留不留。 */
    Ok(entries.len())
}

/* ---------------- 应用内回收站（0.1.6） ---------------- */

#[tauri::command]
fn am_trash_list(state: State<AppState>) -> Vec<am_core::trash::TrashEntry> {
    let app = lock(&state);
    am_core::trash::list(&app.data_dir)
}

/// 回收站里那些文件的预览地址（**只认账本里的 id**，不接受任意路径）。
///
/// 回收站行左侧要缩略图、右侧详情要整张图，而 `thumb://` 只认素材 id ——
/// 进回收站的文件已经不是素材了。这里复用 `peekfile://` 的令牌表，按 id 现开一张，
/// 返回顺序与入参一致（`None` = 这条已经没了）。
#[tauri::command]
fn am_trash_media(ids: Vec<String>, state: State<AppState>) -> Vec<Option<String>> {
    let app = lock(&state);
    let list = am_core::trash::list(&app.data_dir);
    ids.iter()
        .map(|id| {
            list.iter()
                .find(|t| &t.id == id)
                .map(|t| PathBuf::from(&t.trashed_path))
                .filter(|p| p.is_file())
                .map(|p| media_url(&p))
        })
        .collect()
}

#[tauri::command]
fn am_trash_restore(
    ids: Vec<String>,
    /* 还原到哪儿：`None` = 回原位置（截图贴图就是回 screenshots）。
       传了目录就落到那里 —— 贴图默认进回收站，用户想留底时说一句"存到我的素材夹"就行。 */
    to: Option<String>,
    state: State<AppState>,
) -> Result<usize, String> {
    let mut app = lock(&state);
    let dest = to.map(PathBuf::from).filter(|p| !p.as_os_str().is_empty());
    let back = am_core::trash::restore_to(&app.data_dir, &ids, dest.as_deref())?;
    /* AM-0023：还原也进命令簿（undo = 再送进回收站，redo = 再还原） */
    note_step(
        &mut app,
        "trash_restore",
        vec![am_core::undo::Sub::TrashRestore {
            ids: ids.clone(),
            paths: back.clone(),
        }],
    );
    // 还原 = 磁盘上又出现了文件 → 把落点所在目录重新索引一遍
    let dirty: HashSet<PathBuf> = back
        .iter()
        .map(PathBuf::from)
        .filter_map(|p| p.parent().map(|x| x.to_path_buf()))
        .collect();
    refresh_dirs(&mut app, &dirty);
    Ok(back.len())
}

#[tauri::command]
fn am_trash_purge(ids: Vec<String>, state: State<AppState>) -> Result<usize, String> {
    let app = lock(&state);
    am_core::trash::purge(&app.data_dir, &ids)
}

#[tauri::command]
fn am_trash_empty(state: State<AppState>) -> Result<usize, String> {
    let app = lock(&state);
    am_core::trash::empty(&app.data_dir)
}

/* ---------------- AM-0023：主窗统一撤销 / 重做（命令簿） ---------------- */

/// 把命令簿刚写回的那批**脏目录**重扫一层（和 `am_undo` 以前"刷库根"同形，
/// 只是改成按脏目录刷、更准也更快）。
fn flush_dirty(app: &mut App, dirty: Vec<PathBuf>) {
    let mut set: HashSet<PathBuf> = HashSet::new();
    for d in dirty {
        set.insert(d);
    }
    if !set.is_empty() {
        refresh_dirs(app, &set);
    }
}

/// 读某张表某一列**现在**的文本值（ColSet 的 before / after 都从这儿取）。
/// 行不存在 / 列是 NULL → None（与 Sub::ColSet 的口径一致）。
fn shelf_cell(app: &App, table: &str, id: i64, col: &str) -> Option<String> {
    am_core::undo::read_row(app.shelf_db(), table, id)
        .ok()
        .flatten()
        .and_then(|r| am_core::undo::cell_text(&r, col))
}

/// 记一条 ColSet（**before 与 after 一样就不记** —— 空步不入栈）。
fn note_col(
    app: &mut App,
    label: &'static str,
    table: &'static str,
    col: &'static str,
    id: i64,
    before: Option<String>,
    after: Option<String>,
) {
    if before == after {
        return;
    }
    note_step(
        app,
        label,
        vec![am_core::undo::Sub::ColSet {
            table,
            col,
            rows: vec![(id, before, after)],
        }],
    );
}

/// 成员变更收口：拿「动手前那份成员表」（before），现在再读一份，**差集**进 Sub::Members。
/// 一次加 / 删 N 个成员 = **1 步**（整集合差集，不是 N 步）。
fn note_members(app: &mut App, shelf: i64, before: &[i64]) {
    let after = am_core::undo::read_members(app.shelf_db(), shelf);
    let b: HashSet<i64> = before.iter().copied().collect();
    let a: HashSet<i64> = after.iter().copied().collect();
    let added: Vec<i64> = after.iter().copied().filter(|g| !b.contains(g)).collect();
    let removed: Vec<i64> = before.iter().copied().filter(|g| !a.contains(g)).collect();
    if added.is_empty() && removed.is_empty() {
        return;
    }
    note_step(
        app,
        "shelf_members",
        vec![am_core::undo::Sub::Members {
            shelf,
            added,
            removed,
        }],
    );
}

/// 记一步（`label` 只进日志；空 `subs` 不入栈）。
///
/// **`subs` 的排列口径**：按「undo 时要执行的顺序」给（`undo_step` 正序走、`redo_step` 倒序走）。
/// 这条口径写在 `core/src/undo.rs` 头部 —— `shelf_items` 有 `ON DELETE CASCADE`，
/// `TableRow` 与 `Members` 的先后搞反了成员会被级联带走。
fn note_step(app: &mut App, label: &'static str, subs: Vec<am_core::undo::Sub>) {
    app.journal.record(am_core::undo::Step { label, subs });
}

#[tauri::command]
fn am_undo(
    limit: Option<u32>,
    state: State<AppState>,
) -> Result<am_core::undo::UndoOutcome, String> {
    let mut app = lock(&state);
    let (out, dirty) = app.undo_step(limit)?;
    flush_dirty(&mut app, dirty);
    Ok(out)
}

#[tauri::command]
fn am_redo(
    limit: Option<u32>,
    state: State<AppState>,
) -> Result<am_core::undo::UndoOutcome, String> {
    let mut app = lock(&state);
    let (out, dirty) = app.redo_step(limit)?;
    flush_dirty(&mut app, dirty);
    Ok(out)
}

/// 把一批目录的一层内容重新对账进索引（文件操作之后调）。
/// 路径比较用的键（小写 + 统一反斜杠）。只在"这条 pair 原来是目录吗"这一处用。
fn path_key(p: &str) -> String {
    p.replace('/', "\\").trim_end_matches('\\').to_lowercase()
}

/// 目录移动的索引收尾：源子树**整棵**清掉，目标子树**递归**建索引。
///
/// 只刷上一层（`refresh_dirs`）不够：拖走一个文件夹之后
/// · 源库里子目录的行没人删 → 变成指向空路径的幽灵（列表里还在、点了打不开）；
/// · 目标库里子目录中的图没人建 → `apply_carry` 按路径找不到行，批注只能记成跳过。
fn resync_moved_dirs(app: &mut App, moves: &[(String, String)]) {
    for (from, to) in moves {
        if let Some(lib_id) = app.lib_for_path(from) {
            if let Some(l) = app.libs.iter().find(|l| l.id == lib_id) {
                let _ = db::purge_subtree(&l.conn, from);
            }
        }
        let Some(lib_id) = app.lib_for_path(to) else { continue };
        let Some(l) = app.libs.iter_mut().find(|l| l.id == lib_id) else { continue };
        let cancel = AtomicBool::new(false);
        let opts = scan::ScanOptions::default();
        let _ = scan::scan_root(&mut l.conn, to, &opts, &cancel, |_p| {});
    }
}

/// 移动前记下哪些路径是**目录**：移动之后源路径就不存在了，再 `is_dir` 全是 false。
fn dir_keys(paths: &[String]) -> HashSet<String> {
    paths
        .iter()
        .filter(|p| Path::new(p).is_dir())
        .map(|p| path_key(p))
        .collect()
}

/// 从真实移动结果里挑出"整目录移动"的那几条。
fn dir_moves_of(pairs: &[(String, String)], dirs: &HashSet<String>) -> Vec<(String, String)> {
    pairs
        .iter()
        .filter(|(f, _)| dirs.contains(&path_key(f)))
        .cloned()
        .collect()
}

fn refresh_dirs(app: &mut App, dirs: &HashSet<PathBuf>) {
    for d in dirs {
        if !d.is_dir() {
            continue;
        }
        let p = d.to_string_lossy().to_string();
        // 目录在哪个库就只刷哪个库：刷错库不会报错，只会"这边少图、那边多图"
        let Some(lib_id) = app.lib_for_path(&p) else { continue };
        if let Some(l) = app.libs.iter_mut().find(|l| l.id == lib_id) {
            let _ = scan::scan_one_dir(&mut l.conn, &p);
        }
    }
}

/// 移动前的体量体检（T05 阈值确认用；单独一个命令，避免把 plan 塞进 list 的返回里）
#[tauri::command]
fn am_stat_paths(paths: Vec<String>) -> am_core::fsops::ItemStat {
    let list: Vec<PathBuf> = paths.iter().map(PathBuf::from).collect();
    fsops::stat_paths(&list)
}

/* ---------------- T24 主色板 / T25 查重 / T26 引用 / T33 批量重命名 ---------------- */

/// 按一批全局 id 取素材（查重/引用面板要显示缩略图）
#[tauri::command]
fn am_assets_by_ids(ids: Vec<i64>, state: State<AppState>) -> Result<Vec<Asset>, String> {
    lock(&state).assets_by_ids(&ids)
}

/// 还缺多少元数据：`(缺主色板, 缺全文件哈希)`
#[tauri::command]
fn am_meta_missing(state: State<AppState>) -> Result<(i64, i64), String> {
    lock(&state).meta_missing()
}

/// 补算主色板（读缓存里的缩略图，不重解原图）。返回 `(本次补了, 还剩)`。
///
/// 一次 1200 张 × 1–3ms ≈ 1–3.6 秒，跑在主线程上窗口会硬冻；这里放 blocking 线程 +
/// 独立 App 连接（写 palette / phash 两列，主连接靠 WAL 立刻可见，不抢全局锁）。
#[tauri::command]
async fn am_fill_palette(
    limit: Option<i64>,
    state: State<'_, AppState>,
) -> Result<(i64, i64), String> {
    let data_dir = lock(&state).data_dir.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let mut app = open_app(&data_dir)?;
        app.fill_palette(limit.unwrap_or(800))
    })
    .await
    .map_err(|e| format!("补算任务异常：{e}"))?
}

/// 各色桶的素材数（侧栏颜色筛选的口径）
#[tauri::command]
fn am_color_counts(state: State<AppState>) -> Result<Vec<(String, i64)>, String> {
    lock(&state).color_counts()
}

/// 精确重复：先按批算哈希，再返回重复组 + 还剩多少没算。
///
/// 2000 个文件读全文件算 xxh3 是秒级活（100 MB 文件约 0.1s），必须在 blocking 线程跑；
/// 独立 App 连接，不占全局锁（主窗口这时还能正常滚动/切目录）。
#[tauri::command]
async fn am_dupes_exact(
    limit: Option<i64>,
    state: State<'_, AppState>,
) -> Result<(Vec<am_core::model::DupGroup>, i64), String> {
    let data_dir = lock(&state).data_dir.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let mut app = open_app(&data_dir)?;
        app.dupes_exact(limit.unwrap_or(2000))
    })
    .await
    .map_err(|e| format!("查重任务异常：{e}"))?
}

#[tauri::command]
fn am_dupes_similar(
    max_dist: Option<u32>,
    limit: Option<usize>,
    state: State<AppState>,
) -> Result<Vec<am_core::model::SimilarPair>, String> {
    lock(&state).dupes_similar(max_dist.unwrap_or(6), limit.unwrap_or(200))
}

/// 扫一批工程文件的外部引用（最多 120 个 × 16MB 文件头解析）。
///
/// 读盘 + 解析 + 每条引用点查都在 blocking 线程的独立连接里做，不占全局锁。
#[tauri::command]
async fn am_refs_scan(
    limit: Option<i64>,
    state: State<'_, AppState>,
) -> Result<(i64, i64), String> {
    let data_dir = lock(&state).data_dir.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let mut app = open_app(&data_dir)?;
        app.refs_scan(limit.unwrap_or(120))
    })
    .await
    .map_err(|e| format!("引用扫描任务异常：{e}"))?
}

#[tauri::command]
fn am_refs_summary(state: State<AppState>) -> Result<(i64, i64), String> {
    lock(&state).refs_summary()
}

#[tauri::command]
fn am_broken_refs(limit: Option<i64>, state: State<AppState>) -> Result<Vec<am_core::model::RefItem>, String> {
    lock(&state).broken_refs(limit.unwrap_or(300))
}

#[tauri::command]
fn am_refs_of(id: i64, state: State<AppState>) -> Result<Vec<am_core::model::RefItem>, String> {
    lock(&state).refs_of(id, 200)
}

#[tauri::command]
fn am_refs_using(id: i64, state: State<AppState>) -> Result<Vec<am_core::model::RefItem>, String> {
    lock(&state).refs_using(id, 200)
}

/// 批量重命名：先出预览（不碰磁盘），用户确认后再 apply
#[tauri::command]
fn am_rename_plan(
    ids: Vec<i64>,
    rule: am_core::model::RenameRule,
    state: State<AppState>,
) -> Result<Vec<am_core::model::RenameItem>, String> {
    lock(&state).rename_plan(&ids, &rule)
}

#[tauri::command]
fn am_rename_apply(
    items: Vec<(i64, String)>,
    state: State<AppState>,
) -> Result<am_core::model::RenameResult, String> {
    let mut app = lock(&state);
    let out = app.rename_apply(&items)?;
    // 索引跟上：只重扫受影响的目录（改名不改目录内容，扫一层就够）
    let dirty: HashSet<PathBuf> = out.dirs.iter().map(PathBuf::from).collect();
    refresh_dirs(&mut app, &dirty);
    Ok(out)
}



/// 每个库的**独立 DB 文件**在哪、多大（T28：用户要能看见"一个库一个文件"）
#[tauri::command]
fn am_lib_files(state: State<AppState>) -> Result<Vec<(String, String, i64)>, String> {
    let app = lock(&state);
    let rows = am_core::reg::libs(&app.reg)?;
    let mut out = Vec::new();
    for r in rows {
        let rel = if r.file.is_empty() {
            format!("libs/lib-{}.db", r.id)
        } else {
            r.file.clone()
        };
        let p = app.data_dir.join(&rel);
        let bytes = std::fs::metadata(&p).map(|m| m.len() as i64).unwrap_or(0);
        out.push((r.root, p.to_string_lossy().to_string(), bytes));
    }
    Ok(out)
}

/* ---------------- 缓存（设置面板要用真实的数字，不能写死） ---------------- */

/// 缓存目录实际占用（遍历几万个缩略图文件）。打开设置页就会调一次，
/// 主线程上遍历机械盘可达数百 ms —— 短锁取根目录后丢给 blocking 线程。
#[tauri::command]
async fn am_cache_stat(state: State<'_, AppState>) -> Result<(i64, i64), String> {
    let root = lock(&state).thumbs.root.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let mut bytes = 0i64;
        let mut files = 0i64;
        let mut stack = vec![root];
        while let Some(dir) = stack.pop() {
            let Ok(rd) = std::fs::read_dir(&dir) else { continue };
            for ent in rd.flatten() {
                let p = ent.path();
                match ent.metadata() {
                    Ok(m) if m.is_dir() => stack.push(p),
                    Ok(m) => {
                        bytes += m.len() as i64;
                        files += 1;
                    }
                    Err(_) => {}
                }
            }
        }
        (bytes, files)
    })
    .await
    .map_err(|e| format!("统计缓存任务异常：{e}"))
}

/// `limit` = 当前上限；`target` = 要降到多少。清理缓存传 (0, 0) 就是全清。
///
/// 全清要读全部 LRU 行 + 删几万个文件 + 分批写库，属于秒级破坏性操作，
/// 放 blocking 线程 + 独立连接，窗口和滚动不受影响。
#[tauri::command]
async fn am_cache_gc(
    limit: i64,
    target: i64,
    state: State<'_, AppState>,
) -> Result<(i64, i64), String> {
    let data_dir = lock(&state).data_dir.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let mut app = open_app(&data_dir)?;
        app.gc_thumbs(limit, target)
    })
    .await
    .map_err(|e| format!("清理缓存任务异常：{e}"))?
}

/// 设置面板「关于」要显示数据目录与库根，避免用户去猜。
#[tauri::command]
fn am_data_dir(state: State<AppState>) -> Result<String, String> {
    let app = lock(&state);
    Ok(app.data_dir.to_string_lossy().to_string())
}

/* ------------------------------------------------------ 数据文件夹（可配置） */

/// 设置面板「素材库数据文件夹」要显示的全部信息。
///
/// `effective` 是**真正在用的**目录（自定义不可用时已经回退成默认），
/// 界面必须显示它而不是 `current` —— 用户看到的应该是事实，不是愿望。
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DataRootInfo {
    default_dir: String,
    effective_dir: String,
    enabled: bool,
    current: Option<String>,
    dirs: Vec<String>,
    max: usize,
}

/// 看一眼目录里有什么：用来在用户选完「数据文件夹」后判断他是不是选错了地方
/// （选成了自己的素材目录）。只往下看两层、数到上限就停，不会卡住大库。
#[tauri::command]
fn am_probe_dir(dir: String) -> am_core::dataroot::DirProbe {
    am_core::dataroot::probe(Path::new(&dir))
}

#[tauri::command]
fn am_data_root(_app: AppHandle, state: State<AppState>) -> Result<DataRootInfo, String> {
    // 0.5.7 起默认目录是 `<exe>\data`（写不进去才回退 %LOCALAPPDATA%），
    // 一律问 core，别在这里另算一份 —— 两份路径一旦不一致，界面显示的就是假地址。
    let default_dir = am_core::default_data_dir();
    let cfg = am_core::dataroot::load(&default_dir);
    let effective = lock(&state).data_dir.to_string_lossy().to_string();
    Ok(DataRootInfo {
        default_dir: default_dir.to_string_lossy().to_string(),
        effective_dir: effective,
        enabled: cfg.enabled,
        current: cfg.current,
        dirs: cfg.dirs,
        max: am_core::dataroot::MAX_DIRS,
    })
}

/// 写入数据文件夹配置。**不立即切换**（连接已经绑在旧文件上），下次启动生效。
///
/// `copy_index` 为真时先把索引整份复制到新目录（`VACUUM INTO`），
/// 这样重启后打开就是同一套库，不用重扫 3 万个文件。缩略图缓存不复制。
#[tauri::command]
async fn am_set_data_root(
    _app: AppHandle,
    state: State<'_, AppState>,
    enabled: bool,
    current: Option<String>,
    dirs: Vec<String>,
    copy_index: bool,
    // 用户已经看过「这看起来是素材目录」的提示、仍要用它当索引位置
    force: Option<bool>,
) -> Result<String, String> {
    // 指针文件永远落在**默认目录**（0.5.7 = `<exe>\data`），所以这里必须和启动时
    // 用的是同一个目录 —— 一律问 core。
    let default_dir = am_core::default_data_dir();

    let mut cfg = am_core::dataroot::DataRootConfig {
        enabled,
        current: current.clone(),
        dirs,
    };
    cfg.dirs.truncate(am_core::dataroot::MAX_DIRS);

    let mut copied: u64 = 0;
    if enabled {
        let Some(cur) = current.as_deref().filter(|s| !s.trim().is_empty()) else {
            return Err("启用自定义文件夹时必须指定一个目录".into());
        };
        let cur_path = PathBuf::from(cur);
        if !am_core::dataroot::is_usable(&cur_path) {
            return Err(format!("这个目录建不出来或不可写：{}", cur_path.display()));
        }
        /* 目录里已经有素材 → 用户多半是「想把素材库设成它」，不是「想把索引放进来」。
           2026-11-16 就出过这事：用户把素材库根设成数据文件夹，界面上只多了一条 toast，
           他以为设好了，回主界面看到 0/3 空状态 —— 「设置了文件库但没有任何效果」。
           前端会先探一次并弹三选一（加入素材库 / 仍用作数据位置 / 取消），这里是最后一道。 */
        if !force.unwrap_or(false) {
            let p = am_core::dataroot::probe(&cur_path);
            if p.images > 0 || p.videos > 0 {
                return Err(format!(
                    "这个文件夹里有 {} 张图片、{} 个视频，看起来是素材目录。数据文件夹只放索引和缩略图缓存，不会让素材出现在软件里 —— 要加素材库，请用「素材库」页的「添加文件夹…」。",
                    p.images, p.videos
                ));
            }
        }
        /* 不许把数据文件夹设进素材库（2026-11-16 真出过一次：库根里冒出 index.db + cache/）。
           数据目录里放的是 index.db 和 cache/thumbs，混进素材目录后用户既看不懂也删不得。 */
        let roots = {
            let a = lock(&state);
            a.lib_roots().unwrap_or_default()
        };
        if let Some(hit) = am_core::dataroot::conflicts_with_libs(&cur_path, &roots) {
            return Err(format!(
                "不能把数据文件夹设进素材库「{}」里 —— 索引和缩略图缓存会混进你的素材目录。请换一个不在素材库内的位置（比如 D:\\AssetManagerData）。",
                hit
            ));
        }
        // 目标就是当前在用的目录 → 没什么可复制的（也别去 VACUUM 到自己头上）
        let (same, data_dir) = {
            let a = lock(&state);
            (a.data_dir == cur_path, a.data_dir.clone())
        };
        if copy_index && !same && !db::db_path_for(&cur_path).exists() {
            /* `VACUUM INTO` 要读整份索引（GB 级 = 几十秒到几分钟），不能持全局锁跑（0.5.14）。
               丢给 blocking 线程 + 独立连接，其余命令照常响应。 */
            let dest = cur_path.clone();
            copied = tauri::async_runtime::spawn_blocking(move || -> Result<u64, String> {
                open_app(&data_dir)?.copy_index_to(&dest)
            })
            .await
            .map_err(|e| format!("复制索引的任务没能跑完（{e}）。请重试一次。"))??;
        }
    }

    am_core::dataroot::save(&default_dir, &cfg)?;
    Ok(if copied > 0 {
        format!(
            "已保存，并复制了 {:.1} MB 的索引。重启软件后生效（缩略图会按需重建）",
            copied as f64 / 1048576.0
        )
    } else {
        "已保存，重启软件后生效".to_string()
    })
}

/// 重启自己：换数据文件夹、或者用户点「立即重启」都走这里。
#[tauri::command]
fn am_relaunch(app: AppHandle) {
    app.restart();
}

#[tauri::command]
fn am_close(window: Window) {
    let _ = window.close();
}

#[tauri::command]
fn am_minimize(window: Window) {
    let _ = window.minimize();
}

#[tauri::command]
fn am_toggle_max(window: Window) {
    if window.is_maximized().unwrap_or(false) {
        let _ = window.unmaximize();
    } else {
        let _ = window.maximize();
    }
}

/// 当前窗口是否已最大化。给板窗的标题栏按钮用（图标要跟着 最大化 / 还原 切换）。
///
/// 为什么不做成前端直接 `getCurrentWindow().isMaximized()`：`capabilities/aux-windows.json`
/// 刻意**没有**下发 `core:window:allow-is-maximized`（附属窗的所有窗口操作都走自定义命令，
/// 不经过 ACL —— 那是这张表的设计前提，不能为了一个图标破例）。
/// 命令层用 Rust 侧的 `Window` 拿状态，同样不经过 ACL。
///
/// 读不到状态时返回 `false`：宁可把图标显示成"可最大化"，也不要让按钮在异常状态下变成灰的。
#[tauri::command]
fn am_win_maxed(window: Window) -> bool {
    window.is_maximized().unwrap_or(false)
}

fn parse_query(q: Option<&str>) -> u32 {
    let Some(q) = q else { return 256 };
    for part in q.split('&') {
        if let Some(v) = part.strip_prefix("px=") {
            if let Ok(n) = v.parse::<u32>() {
                /* `0` 是**哨兵值**：要原图（长图在灯箱里铺满一屏时用）。
                   这里必须先放行 —— 夹到 64 就会出 64px 宽的缩略图，铺到 1000px 就是一团糊
                   （0.3.12 上线当天踩到：灯箱比上一版还糊）。 */
                if n == 0 {
                    return 0;
                }
                // 上限 2048：灯箱要 1600 档（1360 CSS × DPR1.25 ≈ 1700 设备像素），
                // 原来卡在 1024 会把大图看糊 —— 而且钳位是**静默**的，排查时只看得到「档位没生成」
                return n.clamp(64, 2048);
            }
        }
    }
    256
}

fn not_found() -> Response<Vec<u8>> {
    // 失败绝不能被缓存：早期没加 no-store，一次 404 让那张图永久空白
    Response::builder()
        .status(404)
        .header(header::CONTENT_TYPE, "text/plain")
        .header(header::CACHE_CONTROL, "no-store")
        .body(Vec::new())
        .unwrap()
}

/// AM-0055：插件缩略图链路 —— 查 `thumb` 绑定 → 命中已有缓存直接返回（不再叫插件）→
/// 否则 `invoke("thumb")` 让兼容插件交回一张图 → `thumb::ensure_external` 编 WebP 落缓存。
/// 任何一步失败都返回 Err，调用方按既有口径回落（标 THUMB_FAILED）。
fn ensure_plugin_thumb(
    app: &AppHandle,
    asset_id: i64,
    path: &Path,
    store: &thumb::ThumbStore,
    px: u32,
) -> Result<thumb::ThumbOut, String> {
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let Some(bind) = plugins::thumb_binding_for(&ext) else {
        return Err("no-plugin-binding".into());
    };
    let tag = format!("plugin:{}@{}", bind.id, bind.version);
    // 缓存命中就别再叫插件干活（插件调用要起进程通信，贵）
    let key = thumb::ThumbStore::external_key(path, px, &tag);
    if store.exists(&key) {
        if let Ok(o) = store.ensure_external(path, px, &[], &tag) {
            return Ok(o);
        }
    }
    let asset_json = {
        let state = app.state::<AppState>();
        let a = lock(&state);
        match a.asset(asset_id) {
            Ok(Some(a)) => serde_json::json!({
                "id": a.id,
                "name": a.name,
                "path": a.path,
                "ext": a.ext,
                "kind": a.kind,
                "width": a.width.unwrap_or(0),
                "height": a.height.unwrap_or(0),
                "size": a.size,
            }),
            _ => serde_json::json!({
                "id": asset_id,
                "path": path.to_string_lossy(),
                "ext": ext,
            }),
        }
    };
    let bytes = plugins::thumb_request(&bind.id, &asset_json, &ext, px)?;
    store.ensure_external(path, px, &bytes, &tag)
}

/// 处理 `thumb://` 请求（异步协议的工作线程里跑，**绝不在 UI 线程**）。
///
/// 失败：id 非法 / 资产不存在 / 文件缺失 / 解码失败 → 404（带 `Cache-Control: no-store`）。
fn serve_thumb(app: &AppHandle, req: &tauri::http::Request<Vec<u8>>) -> Response<Vec<u8>> {
    let state = app.state::<AppState>();
    let id: i64 = req
        .uri()
        .path()
        .trim_start_matches('/')
        .trim_end_matches(".jpg")
        .parse()
        .unwrap_or(0);
    if id <= 0 {
        return not_found();
    }
    let px = parse_query(req.uri().query());
    // 给预热线程一个"有人在等我"的信号（见 am_warm_start 的让路逻辑）
    LAST_THUMB_REQ.store(now_ms(), Ordering::Relaxed);

    // ① 短锁
    let (path, store, need_dims, known_key, known_state, db_px) = {
        let app = lock(&state);
        let Ok(Some(a)) = app.asset(id) else {
            return not_found();
        };
        (
            PathBuf::from(&a.path),
            thumb::ThumbStore::new(app.thumbs.root.clone()),
            a.width.unwrap_or(0) == 0 || a.height.unwrap_or(0) == 0,
            a.thumb_key.clone(),
            a.thumb_state,
            a.width.unwrap_or(0) as u64 * a.height.unwrap_or(0) as u64,
        )
    };

    if !path.is_file() {
        // 只标一次：已经是 FAILED 的不再重复写库（缺文件时每滚一次写一次纯属浪费）
        if known_state != am_core::model::THUMB_FAILED {
            let mut app = lock(&state);
            let _ = app.mark_thumb_state(id, am_core::model::THUMB_FAILED);
        }
        return not_found();
    }

    /* `px=0` = 要**原图**（不是缩略图）。
       长截图 / 全景图铺满一屏时，1600 档的缩略图也才一百多像素宽，放大就是一坨；
       原文件本来就是 1080×11942，直接给原图更小更快。这条不占解码配额。
       超过 48 MB 的（巨型 PNG / PSD 导出）退回 1600 档 —— 一次读几十上百兆不值当。 */
    if px == 0 {
        let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        let big = size > 48 * 1024 * 1024;
        if !big {
            return match std::fs::read(&path) {
                Ok(bytes) => Response::builder()
                    .status(200)
                    .header(header::CONTENT_TYPE, mime_of(&path))
                    .header(header::CACHE_CONTROL, "no-store")
                    .body(bytes)
                    .unwrap(),
                Err(_) => not_found(),
            };
        }
        /* ★ P3：退回 1600 档这件事**必须留一行日志** —— 以前完全静默，用户报
           "贴图糊"时无从查起（前端只拿到一张 1600 的图，看不出后端缩过档）。
           这里在**协议处理线程**上：`log_runtime` 是追加写、不 fsync，直接调没问题；
           ⚠ 不要在这里加 `perf_tick` 一类的高频打点 —— 每读一次原图都会走这里。 */
        if let Some(d) = LOG_DIR.get() {
            log_runtime(
                d,
                &format!(
                    "thumb px=0 退回 1600：id={id} size={}MB (>48MB)",
                    size / (1024 * 1024)
                ),
            );
        }
    }
    let px = if px == 0 { 1600 } else { px };

    let _slot = acquire_decode(decode_cost(&path, px, db_px));

    // ② 不持锁：这里可能是几十到几百毫秒
    // AM-0055：内置/系统链路失败后再试插件缩略图（cdr / stp 这类兼容插件格式）
    match thumb::ensure_path(&path, &store, px)
        .or_else(|e| ensure_plugin_thumb(app, id, &path, &store, px).map_err(|_| e))
    {
        Ok(o) => {
            // ③ 短锁回写：命中缓存时 known_key 早就等于 o.key，一行都不写
            if known_key.as_deref() != Some(o.key.as_str()) || need_dims {
                let mut app = lock(&state);
                /* **一个事务写完**（0.4.24）：原来 thumb/尺寸/主色/指纹是
                   4 条独立写事务，滚一屏新图 = 40×4 = 160 次 autocommit、
                   次次抢全局锁，后面排着 `am_list`，表现是"边滚边掉帧"。
                   ⚠️ 主色板 / 指纹必须在这里写（教训见下面原注释的历史）：
                   "算出来了"和"存进去了"是两件事，两条写库路径都得写。 */
                let dims = need_dims.then_some((o.width, o.height));
                let palette = (!o.palette.is_empty())
                    .then(|| (o.palette.as_str(), o.color.as_str()));
                let phash = (o.phash != 0).then_some(o.phash);
                let _ = app.set_thumb_bundle(
                    id,
                    &o.key,
                    am_core::model::THUMB_OK,
                    o.quality,
                    o.bytes,
                    dims,
                    palette,
                    phash,
                );
            }
            match std::fs::read(&o.path) {
                Ok(bytes) => Response::builder()
                    .status(200)
                    .header(header::CONTENT_TYPE, "image/webp")
                    .header(header::CACHE_CONTROL, "public, max-age=31536000, immutable")
                    .body(bytes)
                    .unwrap(),
                Err(_) => not_found(),
            }
        }
        Err(_) => {
            // 「不支持」只在两条路都走不通时才成立：自己解不了 **且** 系统也没给缩略图
            let ext = path
                .extension()
                .map(|e| e.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            let unsupported = !am_core::formats::builtin_thumbable(&ext)
                && !am_core::formats::shell_thumbable(&ext)
                && plugins::thumb_binding_for(&ext).is_none();
            let mut app = lock(&state);
            let _ = app.mark_thumb_state(
                id,
                if unsupported {
                    am_core::model::THUMB_UNSUPPORTED
                } else {
                    am_core::model::THUMB_FAILED
                },
            );
            not_found()
        }
    }
}

/* ---------------- 无边框看图窗口（0.9.0 → 0.10.0） ----------------
   果核看图最值得抄的一点不是渲染，而是**窗口形态**：窗口变成"就是那张图"——
   没有标题栏、没有边框、没有工具条，长边 342 DIP，尺寸按图片比例算。

   0.10.0 起它是**贴图板**，不是"单张大图"：
   · 想贴几张就贴几张（Q 键位/右键/中键各开一扇，彼此独立）；
   · 默认置顶、Ctrl+滚轮调不透明度、双击撕掉；
   · **关掉软件 / 重启电脑后，上次没手动关的贴图会自己回来**（`peeks.json`）。

   三种来源（素材库 / 截图 / 剪贴板）在窗口看来完全一样：都是一条 `PeekItem`。 */

/// 贴图的**默认长边**。`0.0` 在这里是**哨兵**，不是"没有尺寸"。
///
/// 老口径 342 DIP（果核看图那种"随手看一眼"的大小）已被 owner 2026-12-11 推翻：
/// 「任何情况下的贴图，都是先按照原始尺寸先显示在屏幕上，缩小还是放大由用户自行设定」。
/// 所以默认值从 342 变成 0 = **按原图像素 1:1**。
///
/// ⚠️ 两种语义共存，别混：
/// · `<= 0`（哨兵）= 原尺寸（由 `peek_target_size` 解释成逻辑尺寸）；
/// · `> 0` = **逻辑长边**，来源只有两个：用户滚轮缩放（`am_peek_zoom` 回写）、
///   以及老存档里那个 342。`am_peek_zoom` 缩放一次就把哨兵换成真实的正数，
///   重启还原按用户设定走 —— 这是 owner 说"缩小还是放大由用户自行设定"的落点。
const PEEK_LONG_EDGE: f64 = 0.0;

/// 启动预热那扇**空壳**贴图窗的初始长边（逻辑 px）。
///
/// 它只是给 WebView2 一个能建窗的尺寸，换图时立刻被 `spawn_peek` 的 `set_size` 覆盖，
/// 所以必须是个**具体数值** —— 传上面的哨兵会建出一扇 0×0 的窗口。
const PEEK_SPARE_EDGE: f64 = 342.0;

/// **0.7.0 及以前**贴图窗的默认长边（逻辑 px）。只在**旧存档迁移**时用：
/// 老 `peeks.json` 里存的就是这个数，靠它把"从来没被用户调过的记录"认出来。
///
/// ⚠️ 它现在只是**历史值**，和 `PEEK_SPARE_EDGE` 数值相同纯属巧合 ——
/// 别把两者合并：热备窗那个可以随界面需要随便改，这个一旦改了，
/// 已经装到用户机器上的旧存档就再也认不出来了。
const PEEK_LEGACY_LONG_EDGE: f64 = 342.0;

/// 当前 UI 主题（0=主窗还没推过 1=浅 2=深）。主窗在主题变化时推上来，
/// 建贴图窗口时注入 boot —— 贴图是独立 webview，读不到主窗那侧的偏好。
///
/// **0 不再等于"深色"**：主窗首帧之前就建出来的窗口（贴图还原 / 灵感板 / 截图覆盖层）
/// 现在拿的是系统深浅（`ui_theme()`），不再是"先黑一下再变白"。
/// （托盘菜单与启动页自己走 CSS `prefers-color-scheme`，不经过这里。）
static UI_THEME: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// 系统深浅的惰性缓存：第一次有人问的时候才读注册表（之后不再读）。
static SYSTEM_THEME: OnceLock<u8> = OnceLock::new();

/// 系统「应用模式」的深浅（1=浅 2=深）。
///
/// 读 `HKCU\...\Themes\Personalize\AppsUseLightTheme`（DWORD，1=浅 0=深）——
/// 这正是前端 `prefers-color-scheme` 对应的那个开关；任务栏/开始菜单看的是
/// `SystemUsesLightTheme`，别拿错（用户完全可以应用浅色、任务栏深色）。
///
/// 读不到（老系统 / 值被删 / API 失败）按深色 —— 本软件 `:root` 就是深色，
/// 兜底成深色不会出现"浅底上白字看不见"的闪一下。
#[cfg(windows)]
fn system_theme_code() -> u8 {
    #[link(name = "advapi32")]
    extern "system" {
        fn RegOpenKeyExW(hkey: isize, sub: *const u16, opt: u32, sam: u32, out: *mut isize) -> i32;
        fn RegQueryValueExW(
            hkey: isize,
            name: *const u16,
            reserved: *mut u32,
            ty: *mut u32,
            data: *mut u8,
            len: *mut u32,
        ) -> i32;
        fn RegCloseKey(hkey: isize) -> i32;
    }
    // 见 `file_assoc.rs` 同一处注释：预定义 HKEY 要先按 32 位有符号取负再符号扩展，
    // 直接写 0x80000001 在 64 位下会是个非法句柄。
    const HKEY_CURRENT_USER: isize = 0x8000_0001u32 as i32 as isize;
    const KEY_READ: u32 = 0x0002_0019;
    const REG_DWORD: u32 = 4;
    const ERROR_SUCCESS: i32 = 0;

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    let sub = wide(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize");
    let name = wide("AppsUseLightTheme");
    let mut hkey: isize = 0;
    let rc = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, sub.as_ptr(), 0, KEY_READ, &mut hkey) };
    if rc != ERROR_SUCCESS {
        return 2;
    }
    let mut data: u32 = 0;
    let mut len: u32 = 4;
    let mut kind: u32 = 0;
    let rc = unsafe {
        RegQueryValueExW(
            hkey,
            name.as_ptr(),
            std::ptr::null_mut(),
            &mut kind,
            &mut data as *mut u32 as *mut u8,
            &mut len,
        )
    };
    unsafe { RegCloseKey(hkey) };
    if rc != ERROR_SUCCESS || kind != REG_DWORD || len < 4 {
        return 2;
    }
    if data != 0 {
        1
    } else {
        2
    }
}

#[cfg(not(windows))]
fn system_theme_code() -> u8 {
    2
}

/// 读当前该用的主题代码：主窗推过就用推的，没推过就用系统深浅（只解析一次）。
///
/// 惰性而不是在 `main()` 里预先读：只有真的建附属窗 / 开截图覆盖层时才需要它，
/// 也别让注册表调用挡在启动路径上。
fn ui_theme() -> u8 {
    let v = UI_THEME.load(Ordering::SeqCst);
    if v != 0 {
        return v;
    }
    *SYSTEM_THEME.get_or_init(system_theme_code)
}

/// 贴图「蓝色边框」的全局开关，**默认开**（owner 2026-11-19：白底网页/文档上贴图
/// 需要一圈轮廓才看得出边界）。右键菜单里随时可关，关掉后连那 10px 发光 padding
/// 一起没有视觉痕迹。
///
/// 为什么必须放后端而不是 localStorage：每个贴图是一个独立 webview，
/// 前端各自记状态的话，关掉当前这张不影响已经贴着的其他张，新贴的还会按默认值再开 ——
/// 用户看到的就是"明明关过了，还有蓝边"（owner 2026-11-18 连报两次）。放这里 + 事件广播，一次点击对所有贴图生效。
///
/// 注意：这是**进程内**的全局值，重启软件回到"开"。owner 要的是出厂默认，不是记忆上次选择；
/// 真要记住用户选择，得进 `prefs` 落盘，别在前端另存一份。
static PEEK_FRAME: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);
const PEEK_MIN_EDGE: f64 = 96.0;
const PEEK_MAX_EDGE: f64 = 4096.0;
/// 贴图窗口四周的透明边距（**CSS px**，逻辑单位；前端 `.peek-root` 的 `--peek-glow` 必须同值）。
///
/// 窗口外面没有像素可画，**向外**的阴影只能画在窗口里那圈透明边距上。
/// **现在是 3**：图外面留 3 CSS px 透明边，`.peek-root` 的 `inset` + `box-shadow: 0 0 3px`
/// 正好画在这圈边里 —— 视觉上是一圈 3px 紫色外阴影，又不会盖住图自己的像素。
/// **必须和前端 `.peek-root { --peek-glow }` 的值一致**，不然图会偏、会缩。
/// 20 → 10（0.2.2）→ 0（0.4.24，owner 2026-11-21「贴图有一圈透明的」）→ **3（0.6.x，紫色阴影）**。
///
/// ⚠️ 只要它不是 0，所有几何换算都得按「窗口 = 图 + 2×glow、窗口原点 = 图原点 − glow」来：
/// `place_peek_window` / `spawn_peek` 的尺寸 / `attach_peek_events` 里回写的 `place` /
/// `am_peek_zoom` / `am_peek_ratio`。少算一处，图就会一点点偏出去。
/// `PeekRecall::place` 里存的是**图**的 rect（不是窗口 rect），这样重启还原不会把边距一圈圈叠上去。
const PEEK_GLOW: f64 = 3.0;
const CLIP_HISTORY: usize = 10;

/* ---------------- 贴图耗时埋点（默认关，`AM_PEEK_PERF=1` 才写） ----------------

   贴图"从按下到出现"这条链跨了三个进程内阶段和一次跨窗口往返，肉眼只能看出"慢"，
   拆不开是哪一段。这里统一用 **epoch 毫秒**打点（前后端同一个时钟，不用对时），
   一行一条写进 `<数据目录>/peek-perf.log`（`AM_PEEK_PERF_LOG` 可改路径）。
   阶段名见 `spawn_peek` / `am_peek_open` / `am_peek_ready` 与前端 `Peek.tsx`。
   不开时只有一次静态读环境变量，热路径上没有文件 IO。 */
fn perf_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("AM_PEEK_PERF").as_deref() == Ok("1"))
}

fn perf_now_ms() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64() * 1000.0)
        .unwrap_or(0.0)
}

fn perf_mark(label: &str, stage: &str, at_ms: f64) {
    if !perf_on() {
        return;
    }
    let path = std::env::var("AM_PEEK_PERF_LOG")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            LOG_DIR
                .get()
                .cloned()
                .unwrap_or_else(exe_dir)
                .join("peek-perf.log")
        });
    if let Some(d) = path.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        use std::io::Write as _;
        let _ = f.write_all(format!("{at_ms:.1}\t{label}\t{stage}\n").as_bytes());
    }
}

fn perf_tick(label: &str, stage: &str) {
    perf_mark(label, stage, perf_now_ms());
}

/// 前端报上来的打点（贴图窗自己算不出 `show()` 的时刻，只能把 onLoad / ready 交给后端）
#[tauri::command]
fn am_peek_perf(label: String, stage: String, at: f64) {
    perf_mark(&label, &stage, at);
}

/// 一张"可以贴到屏幕上"的图
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct PeekItem {
    src: String,
    w: u32,
    h: u32,
    /// 磁盘上的真实文件（Ctrl+C 复制原图 / Ctrl+S 另存都靠它）
    path: String,
    name: String,
    /// 素材的全局 id（0 = 磁盘文件）。换图后要写回存档，靠它才能重启还原成"素材模式"
    gid: i64,
}

/// 一扇贴图的"存档"：重启后靠它原样恢复
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct PeekRecall {
    label: String,
    /// `asset` = 素材库里的（重开走 thumb://，快）；`file` = 磁盘文件（截图/剪贴板）
    kind: String,
    path: String,
    /// 素材的全局 id（0 = 文件模式）
    gid: i64,
    x: i32,
    y: i32,
    /// 逻辑长边（DIP）
    long_edge: f64,
    /// 精确几何 `[x, y, w, h]`（**物理像素**，说的是「图」那一块，**不含** `PEEK_GLOW` 边距）。
    ///
    /// 只有「截图 → 贴图」这条路会填：owner 要求**贴图和截图一样大、落在同一个位置**，
    /// 所以不能再按长边等比缩放、也不能居中到鼠标那里。填了它就以它为准
    /// （`spawn_peek` 里 `set_size(Physical)` + `set_position(Physical)`），
    /// 拖动 / 缩放窗口时同步更新，重启后也能原地原尺寸回来。
    ///
    /// **口径固定成「图」而不是「窗口」**：窗口比图大 2×`PEEK_GLOW`，如果这里存窗口 rect，
    /// 每次还原都会再加一圈边距（重启几次图就越来越小）。换算只发生在
    /// `place_peek_window` 一处：窗口 = `w + 2g`、原点 = `x - g`。
    place: Option<[f64; 4]>,
    top: bool,
    opacity: f64,
}

impl Default for PeekRecall {
    fn default() -> Self {
        Self {
            label: String::new(),
            kind: "file".into(),
            path: String::new(),
            gid: 0,
            x: 0,
            y: 0,
            long_edge: PEEK_LONG_EDGE,
            place: None,
            top: true,
            opacity: 1.0,
        }
    }
}

/* peekfile:// 的可信文件表。**只放我们自己刚写出来的文件**（剪贴板历史、截图临时文件），
   不接受任意路径：这个协议要是能读全盘，WebView 里一段脚本就能把用户文件发出去。 */

/// 一条令牌：路径 + 最近一次被读的序号（LRU 淘汰看它）
struct MediaEntry {
    path: PathBuf,
    used: u64,
}

#[derive(Default)]
struct MediaMap {
    tick: u64,
    map: HashMap<String, MediaEntry>,
}

/// 表上限（与原来 128 条同口径）。满表**只淘汰最久没被读的那一条**：
/// 原来整表 `clear()`，屏幕上的贴图会集体 404 变成白图。
const MEDIA_MAX: usize = 128;

static MEDIA: OnceLock<Mutex<MediaMap>> = OnceLock::new();

fn media_map() -> &'static Mutex<MediaMap> {
    MEDIA.get_or_init(|| Mutex::new(MediaMap::default()))
}

/// 128 位随机令牌（32 位 hex）。
///
/// 原来是 `AtomicU64` 自增（`/1`、`/2`… 可枚举）：webview 里一段脚本遍历
/// 1..128 就能把令牌表里最近写入的文件（剪贴板截图、回收站图）全部读走。
/// 不引新依赖（`rand`/`getrandom` 归依赖那条线）：`std` 的 `RandomState` 内部就是
/// OS 随机种子（Windows 走 RtlGenRandom），两次哈希拼出 16 字节，再掺时间与计数器。
fn media_token() -> String {
    use std::hash::{BuildHasher, Hasher};
    static CTR: AtomicU64 = AtomicU64::new(0);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut out = [0u8; 16];
    let base = out.as_ptr() as usize;
    for (i, chunk) in out.chunks_mut(8).enumerate() {
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u64(CTR.fetch_add(1, Ordering::Relaxed));
        h.write_u128(now);
        // 掺一个本进程的栈地址：同一纳秒内的并发调用也不会撞
        h.write_usize(base + i);
        chunk.copy_from_slice(&h.finish().to_le_bytes());
    }
    out.iter().map(|b| format!("{b:02x}")).collect()
}

fn media_url(path: &Path) -> String {
    let t = media_token();
    let mut g = media_map().lock().unwrap_or_else(|e| e.into_inner());
    g.tick += 1;
    let used = g.tick;
    if g.map.len() >= MEDIA_MAX {
        // 128 条线性扫码就能找到最旧的一条，不值得为它引一个 LRU crate
        if let Some(old) = g.map.iter().min_by_key(|(_, e)| e.used).map(|(k, _)| k.clone()) {
            g.map.remove(&old);
        }
    }
    g.map.insert(t.clone(), MediaEntry { path: path.to_path_buf(), used });
    format!("http://peekfile.localhost/{t}")
}

/// 程序所在目录（截图目录、剪贴板缓存都放它下面 —— owner 定的位置）
fn exe_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|x| x.to_path_buf()))
        .unwrap_or_else(std::env::temp_dir)
}

fn shot_dir() -> PathBuf {
    exe_dir().join("screenshots")
}

/// WebView2 的用户数据目录：`<exe 同级>\data\webview`（0.5.7）。
///
/// 为什么也要收进安装目录：WebView2 默认把 localStorage / IndexedDB / 几十 MB 缓存
/// 写在 `%LOCALAPPDATA%\<identifier>\EBWebView`，是"C 盘里最肥的一块"。
/// 写不进去（Program Files / 只读介质）就返回 `None`，让 WebView2 用默认位置 ——
/// 设了一个建不出来的目录会直接建窗失败，等于软件打不开。
fn webview_data_dir() -> Option<PathBuf> {
    // 每个 WebView 窗口建之前都会问一次（主窗 / 启动页 / 贴图 / 灵感板 / 托盘菜单），
    // 探针只写一次就够 —— 运行中这个答案也不该变（同一个 profile 才能共享 localStorage）。
    static CACHED: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    CACHED
        .get_or_init(|| {
            let d = exe_dir().join("data").join("webview");
            if std::fs::create_dir_all(&d).is_err() {
                return None;
            }
            // 只读目录上 `create_dir_all` 也会"成功"，必须真写一次才知道
            let probe = d.join(".am-write-probe");
            match std::fs::write(&probe, b"1") {
                Ok(_) => {
                    let _ = std::fs::remove_file(&probe);
                    Some(d)
                }
                Err(_) => None,
            }
        })
        .clone()
}

/// 路径比较口径（与 core 的 `norm_path` 一致）：反斜杠、去尾分隔符、小写。
fn same_path(a: &str, b: &str) -> bool {
    let f = |p: &str| p.replace('/', "\\").trim_end_matches('\\').to_lowercase();
    f(a) == f(b)
}

/// **内置素材库**：软件自己的截图目录（`screenshots`，与 `assetmanager.exe` 同级）。
///
/// 它不是用户指定的素材库 —— owner 2026-11-17 定：**不占那 3 个名额、不能移除、
/// 侧栏永远留着**。截图（F1）、灵感板粘贴、剪贴板贴图都往这里落，
/// 把它当成"用户第 N 个库"来算名额，用户加第三个自己的库时就会被莫名其妙顶掉。
///
/// 判定为什么按「同名 + 同级有 exe」而不是只和当前 `shot_dir()` 比：
/// 同一个软件会有 debug / release / 已安装三种 exe，各自的截图目录都是它自己生成的。
/// 只认当前那条的话，换个构建跑一次，旧的那种就又变回"用户库"了（实测：release
/// 目录那行一直占着名额，用户加第三个库时被顶掉）。
fn is_builtin_root(path: &str) -> bool {
    if same_path(path, &shot_dir().to_string_lossy()) {
        return true;
    }
    let p = Path::new(path);
    let named = p
        .file_name()
        .map(|n| n.eq_ignore_ascii_case("screenshots"))
        .unwrap_or(false);
    if !named {
        return false;
    }
    p.parent()
        .map(|d| d.join("assetmanager.exe").exists())
        .unwrap_or(false)
}

/* 0.3.28 起没有 `clipboard-cache` / `peek-cache` 了：
   剪贴板图与截图贴图统一落 `screenshots` 再进软件回收站（见 `trash_png`）。
   老用户安装目录里那两个旧文件夹不会被删（里面可能有他要的图），只是不再被读。 */

fn mime_of(p: &Path) -> &'static str {
    match p.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase().as_str() {
        "jpg" | "jpeg" | "jpe" | "jfif" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "bmp" => "image/bmp",
        "svg" => "image/svg+xml",
        /* avif 也要认：贴图对"小图 + 能直接画"会直接给**原文件**（`px=0`），
           Content-Type 报错的话浏览器不一定肯渲染 —— 报成 image/png 就是一张空图。 */
        "avif" => "image/avif",
        _ => "image/png",
    }
}

/// 贴图窗口里那块「图」的**逻辑**尺寸（不含 `PEEK_GLOW` 边，比例按 `w:h`）。
///
/// `long_edge` 两种语义（见 `PEEK_LONG_EDGE`）：
/// · **> 0** = 长边就是这个逻辑像素数；夹在 [96, 4096] 里；
/// · **<= 0** = 哨兵「原尺寸」：长边 = 图自己的长边，**不夹 `PEEK_MAX_EDGE`**。
///
/// 哨兵那条为什么不能夹上限：4096 那道钳制是给"用户滚轮放大"用的（`am_peek_zoom`
/// 自己也夹了一次）。原图放不下应该由 `peek_fit_box` 的"**只缩不放**"处理 ——
/// 屏幕装得下就一个像素都不动，装不下才等比缩。在这里先按 4096 裁一刀，
/// owner 要的"原始尺寸"就永远出不来（一张 6000px 的图贴出来只有 4096）。
///
/// ⚠️ **单位**：返回逻辑像素，而入参 `w/h` 是图的**物理像素**。哨兵那条把 `w/h`
/// 原样当逻辑返回，所以调用方必须先把 scale 折进去（唯一入口 `peek_target_size`）——
/// 直接拿 `item.w/h` 调这里，200% 缩放下贴图就是 2 倍大。
fn peek_size_for(w: u32, h: u32, long_edge: f64) -> (f64, f64) {
    let (w, h) = if w > 0 && h > 0 { (w as f64, h as f64) } else { (4.0, 3.0) };
    let long = if long_edge > 0.0 {
        long_edge.clamp(PEEK_MIN_EDGE, PEEK_MAX_EDGE)
    } else {
        /* 原尺寸：长边取图自己那条边，**只兜下限**（96）。
           一个 8×8 的小图标按 1:1 建出 8px 的窗口，用户既看不清也抓不住边；
           下限抬到 96 只是"别给一个不能操作的窗口"，比例关系仍然是 1:1。 */
        w.max(h).max(PEEK_MIN_EDGE)
    };
    if w >= h {
        (long, (long * h / w).max(24.0))
    } else {
        ((long * w / h).max(24.0), long)
    }
}

/// 贴图**目标逻辑尺寸**（图那一块，不含发光边）。`rec.long_edge` 的唯一解释点。
///
/// ## 单位（T3 最容易错的一条：这里错了就是"贴图整整 2 倍 / 一半大"）
/// `w/h` = 图的**物理像素**（解码出来的真实像素），而 `build_peek_window` 的
/// `inner_size(lw, lh)` 收的是**逻辑像素**，Windows 再乘 `scale` 才是物理像素。
/// 所以原尺寸那条要求"窗口物理像素 = 图像素"时，逻辑长边必须是 `图像素 / scale`：
///
/// ```text
///   (4000px 的图, scale = 2.0) → 2000 逻辑 px → ×2 = 4000 物理 px  ✅ 1:1
///   (4000px 的图, scale = 2.0) → 4000 逻辑 px → ×2 = 8000 物理 px  ❌ 2 倍
/// ```
///
/// 分母只出现在这一处。`am_peek_zoom`（用 `win.scale_factor()` 自己折过）和
/// `am_peek_ratio`（把当前窗口的物理尺寸折回逻辑）都在各自的口径里算完了，
/// **不要**再乘一遍。
fn peek_target_size(w: u32, h: u32, long_edge: f64, scale: f64) -> (f64, f64) {
    if long_edge > 0.0 {
        /* 用户（或老存档）给的值本来就是逻辑长边 */
        return peek_size_for(w, h, long_edge);
    }
    let s = if scale.is_finite() && scale > 0.1 { scale } else { 1.0 };
    let (pw, ph) = peek_size_for(w, h, 0.0);
    (pw / s, ph / s)
}

/// 把一个**物理像素**的「图」矩形夹进它所在显示器的可见区：**只缩不放**，位置也拉回屏内。
///
/// ## 为什么必须有这一条（2026-12-03 owner 报「拖动长图移开一点又弹回原位」）
///
/// 长截图贴图走的是 `place = [x, y, 宽, 长图高]` 这条 1:1 原位分支。长图能有几千像素高，
/// 于是我们**建了一张比屏幕还高的窗口**。这种窗口 Windows 是拖不动的：窗口绝大部分在
/// 屏幕外，鼠标按下的抓取点相对于窗口只有很浅的一段，每移动一点系统就按
/// "可见部分必须留在屏内"重新排一次 —— 用户看到的就是「拖开一点，松手又弹回去」。
/// 更别提那种窗口连标题栏都摸不到，除了撕掉没别的办法。
///
/// 规则：**放得下就一个像素都不动**（"截图贴图 1:1 摆回原位"这条卖点不能丢），
/// 放不下才等比缩到屏内，并留 12px 边 —— 贴满整屏的贴图，边缘阴影会被屏幕切掉，
/// 而且鼠标没有任何空位可以抓。
///
/// ⚠️ **生产代码里现在一个调用点都没有**（owner 2026-12-11「宁可超出屏幕也绝不缩」，
/// 见 `place_peek_window` / `spawn_peek` 里的 S1 注释）。留着的理由：算术是纯的、
/// 有单测（`peek_fit_keeps_window_on_screen`），以后真要"放不下就缩"只有它一份实现。
/// `#[allow(dead_code)]` 就是这个状态的白纸黑字 —— 谁把它接回生产路径，请先读 S1。
#[allow(dead_code)]
fn peek_fit_box(
    mons: &[tauri::Monitor],
    x: f64,
    y: f64,
    w: f64,
    h: f64,
) -> (f64, f64, f64, f64) {
    if w <= 2.0 || h <= 2.0 {
        return (x, y, w, h);
    }
    let Some(m) = peek_monitor_at(mons, x + w / 2.0, y + h / 2.0) else {
        return (x, y, w, h);
    };
    peek_fit_in((x, y, w, h), peek_monitor_rect(&m))
}

/// 把"图的**物理**目标尺寸"夹进**光标所在那块屏**的工作区：只缩不放。
///
/// ## 为什么必须有这一条（T3 把默认改成原尺寸之后）
/// `peek_fit_box` 原来只挂在 **`place` 那条路**上（截图贴图 1:1 原位）。默认长边从
/// 342 变成"原尺寸"之后，**素材贴图**也会冒出比屏幕大的窗：一张 6000×4000 的照片
/// 贴到 2560 的屏上，窗口就是 6000px 宽 —— 屏幕外的部分永远看不到，而且这种窗口
/// 拖动会"弹回原位"（推导见 `peek_fit_box` 的注释）。
/// owner 要的"先按原始尺寸显示"在**屏幕放得下**时是逐像素成立的；放不下只能缩，
/// 缩完用户还能用滚轮放回去（`am_peek_zoom`）。
///
/// 为什么按**光标那块屏**算：贴图窗口随后会 `peek_center_on_cursor` 居中到光标，
/// 按主屏算的话，双屏用户在副屏贴大图仍然会超出去。
///
/// 纯算术在 `peek_fit_in` 里（已单测）；这里只负责"挑显示器 + 取它的 scale"。
///
/// ## 为什么是**光标那块屏**，而不是主窗那块（P7，QA 实测）
/// 贴图窗随后 `peek_center_on_cursor` 居中到光标，落点就是光标那块屏。而
/// `app_scale` 取的是**主窗**的 `scale_factor()`：主窗 100% + 光标在 150% 屏时，
/// 3000px 的图会被算成 `3000 / 1.0` 逻辑 px → 建窗时再 ×1.5 = **4500 物理 px**。
/// 1:1 的分母必须是**落点那块屏**的 scale，所以这里把它一起带出来。
///
/// ## 兜底顺序（P4）
/// 光标屏 → `primary_monitor()` → `None`。最后那一档交给调用方按 `PEEK_MAX_EDGE`
/// 夹一次：**宁可小，不可大于屏幕** —— 比屏幕还大的窗口拖不动、一拖就弹回
/// （推导见 `peek_fit_box` 的注释），那是比"贴着原尺寸差几十像素"严重得多的故障。
fn peek_target_screen(app: &AppHandle) -> Option<(tauri::Monitor, f64)> {
    /* 光标位置只能从"任意一扇活窗口"上问（`cursor_position` 是全局的物理坐标）。
       一扇窗口都没有（启动还原的极早期）也不放弃：下面还有主屏兜底。 */
    let cur = app
        .get_webview_window("main")
        .or_else(|| app.webview_windows().into_values().next())
        .and_then(|w| w.cursor_position().ok());
    let m = match cur {
        Some(p) => app.monitor_from_point(p.x, p.y).ok().flatten(),
        None => None,
    }
    .or_else(|| app.primary_monitor().ok().flatten())?;
    let sc = m.scale_factor();
    Some((m, if sc.is_finite() && sc > 0.1 { sc } else { 1.0 }))
}

/// 只夹位置：保证 (x, y, w, h) 这扇窗整体落在它所在显示器里（放不下就贴左上角）。
fn peek_clamp_pos(mons: &[tauri::Monitor], x: f64, y: f64, w: f64, h: f64) -> (f64, f64) {
    let Some(m) = peek_monitor_at(mons, x + w / 2.0, y + h / 2.0) else {
        return (x.round(), y.round());
    };
    peek_clamp_in((x, y, w, h), peek_monitor_rect(&m))
}

/// 拖动时的位置约束：**允许出屏，但必须留 `keep` 像素在里面**。
///
/// 与 `peek_clamp_pos`（开局摆放，整窗必须在屏内）刻意不同：拖动是用户主动摆位置，
/// 贴图"跨在屏幕边上"是常态；但整块拖丢就等于图没了（连 Esc 都找不着窗口），
/// 所以留一条边可抓。
fn peek_keep_visible(
    mons: &[tauri::Monitor],
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    keep: f64,
) -> (f64, f64) {
    let keep = keep.max(24.0);
    let Some(m) = peek_monitor_at(mons, x + w / 2.0, y + h / 2.0) else {
        return (x.round(), y.round());
    };
    let (mx, my, mw, mh) = peek_monitor_rect(&m);
    let nx = x.min(mx + mw - keep).max(mx - w + keep);
    let ny = y.min(my + mh - keep).max(my - h + keep);
    (nx.round(), ny.round())
}

/// 点 (x, y) 落在哪块显示器上；都不在（虚拟桌面缝隙 / 空列表）就退到第一块。
fn peek_monitor_at(mons: &[tauri::Monitor], x: f64, y: f64) -> Option<tauri::Monitor> {
    mons.iter()
        .find(|m| {
            let p = m.position();
            let s = m.size();
            x >= p.x as f64
                && x < (p.x + s.width as i32) as f64
                && y >= p.y as f64
                && y < (p.y + s.height as i32) as f64
        })
        .or_else(|| mons.first())
        .cloned()
}

fn peek_monitor_rect(m: &tauri::Monitor) -> (f64, f64, f64, f64) {
    /* ★ **必须用工作区（扣掉任务栏），不能用整块屏幕**（0.6.18 真机定案）。
       owner 报「贴图往上拖有问题」：窗口高度按屏幕算，1440p 上得到 1584px，
       而工作区只有 ~1552 —— 窗口**比工作区还高**的那一刻，Windows 会限制它的
       位置（系统不允许"装不下"的窗口被随便摆），表现就是往上一拖就被顶回边界。
       换成工作区之后窗口永远装得下，四个方向都能拖着走。 */
    let wa = m.work_area();
    (
        wa.position.x as f64,
        wa.position.y as f64,
        wa.size.width as f64,
        wa.size.height as f64,
    )
}

/// `peek_fit_box` 的**纯几何核心**（不碰 Tauri 类型，所以能单测）。
///
/// `screen` = (x, y, w, h) 物理像素。返回的 (x, y, w, h) 保证：
/// ① 宽高**只缩不放**（放得下时逐值相同）；② 整块落在屏幕内（留 12px 边）。
///
/// ⚠️ 与 `peek_fit_box` 同一个状态：**零生产调用点**，只有单测在用（S1）。
#[allow(dead_code)]
fn peek_fit_in(
    (x, y, w, h): (f64, f64, f64, f64),
    screen: (f64, f64, f64, f64),
) -> (f64, f64, f64, f64) {
    let (_, _, mw, mh) = screen;
    if w <= 2.0 || h <= 2.0 || mw <= 0.0 || mh <= 0.0 {
        return (x, y, w, h);
    }
    let maxw = (mw - 24.0).max(64.0);
    let maxh = (mh - 24.0).max(64.0);
    let k = (maxw / w).min(maxh / h).min(1.0);
    let (nw, nh) = (w * k, h * k);
    let (nx, ny) = peek_clamp_in((x, y, nw, nh), screen);
    (nx, ny, nw.round(), nh.round())
}

/// `peek_clamp_pos` 的纯几何核心。
fn peek_clamp_in(
    (x, y, w, h): (f64, f64, f64, f64),
    (mx, my, mw, mh): (f64, f64, f64, f64),
) -> (f64, f64) {
    /* 上限 = 屏幕右下角减去窗口尺寸；下限 = 屏幕左上角。
       上限小于下限（窗口比屏幕还大）时 `min` 之后再 `max` 会退到下限 ——
       那种情况"左上角可见"比"对得齐"重要。 */
    let nx = x.min(mx + mw - w - 12.0).max(mx);
    let ny = y.min(my + mh - h - 12.0).max(my);
    (nx.round(), ny.round())
}

fn peek_center_on_cursor(win: &tauri::WebviewWindow) {
    let Ok(cur) = win.cursor_position() else { return };
    let Ok(size) = win.outer_size() else { return };
    let monitors = win.available_monitors().unwrap_or_default();
    let m = monitors.iter().find(|m| {
        let p = m.position();
        let s = m.size();
        cur.x >= p.x as f64
            && cur.x < (p.x + s.width as i32) as f64
            && cur.y >= p.y as f64
            && cur.y < (p.y + s.height as i32) as f64
    });
    let (mut cx, mut cy) = match m {
        Some(m) => {
            let p = m.position();
            let s = m.size();
            (
                p.x as f64 + (s.width as f64 - size.width as f64) / 2.0,
                p.y as f64 + (s.height as f64 - size.height as f64) / 2.0,
            )
        }
        None => (cur.x - size.width as f64 / 2.0, cur.y - size.height as f64 / 2.0),
    };
    /* 级联错位：不这样的话连开三张会**严丝合缝叠在一起**，
       用户以为只开了一张（实测就是这样）。每张往右下挪 28px，绕 6 个循环回来。 */
    let n = peeks().lock().map(|g| g.len().saturating_sub(1)).unwrap_or(0) % 6;
    let step = 28.0 * n as f64;
    cx += step;
    cy += step;
    let _ = win.set_position(tauri::PhysicalPosition::new(cx.round(), cy.round()));
}

fn item_of_file(p: &Path) -> Option<PeekItem> {
    let (w, h) = screen::dims(p);
    Some(PeekItem {
        src: media_url(p),
        w,
        h,
        path: p.to_string_lossy().to_string(),
        name: p.file_name()?.to_string_lossy().to_string(),
        gid: 0,
    })
}

/// 这个扩展名该向 `thumb://` 要**多大**的图：`0` = 原图，`1600` = 缩略图档。
///
/// owner 2026-12-11：「任何情况下的贴图，都是先按照原始尺寸先显示在屏幕上，
/// 缩小还是放大由用户自行设定」。
///
/// 以前是"小图（≤8MP 且 ≤8MB）才给原图，否则降 1600 档"：那等于"贴上去就已经不是
/// 原尺寸了"，用户滚轮放大只会更糊；更糟的是**同一张图贴两次可能不一样大**
/// （取决于它当时出没出过缩略图）。
///
/// **唯一的例外**：浏览器根本画不出来的格式（PSD / AI / RAW / HEIC …）仍然给 1600
/// 档缩略图 —— 把原文件喂给 WebView 只会得到一张破图，缩略图是它唯一能看见的形式。
/// 这条例外不是"偷懒降档"，是"原图根本没有可显示的形式"。
///
/// 代价照实说：24MP JPEG 全解约 300ms、内存也高。这是"先按原尺寸"这条要求换来的，
/// 缓解在下游 —— `peek_fit_box` 的"只缩不放"（屏幕装不下才缩），不在这里降档。
fn peek_src_px(ext: &str) -> u32 {
    let drawable = matches!(ext, "png" | "jpg" | "jpeg" | "webp" | "gif" | "bmp" | "avif");
    if drawable {
        0
    } else {
        1600
    }
}

/// 素材贴图该用哪张源图（判据只有一条：浏览器能不能直接画，见 `peek_src_px`）。
fn peek_src_of(a: &Asset) -> String {
    let ext = Path::new(&a.path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    format!(
        "http://thumb.localhost/{}?px={}&r={}",
        a.id,
        peek_src_px(&ext),
        a.mtime
    )
}

/// 一张素材 → 一条可贴的 `PeekItem`。
fn peek_item_of_asset(app: &App, id: i64) -> Option<PeekItem> {
    let a = app.asset(id).ok().flatten()?;
    let (w, h) = (
        a.width.unwrap_or(0).max(0) as u32,
        a.height.unwrap_or(0).max(0) as u32,
    );
    Some(PeekItem {
        src: peek_src_of(&a),
        w,
        h,
        path: a.path.clone(),
        name: a.name.clone(),
        gid: id,
    })
}

/* ---------------- 贴图存档（重启恢复） ---------------- */

static PEEKS: OnceLock<Mutex<Vec<PeekRecall>>> = OnceLock::new();
static PEEK_SEQ: AtomicU64 = AtomicU64::new(1);
static LAST_PERSIST: Mutex<Option<std::time::Instant>> = Mutex::new(None);
/// 正在退出：这时候贴图窗口被销毁**不删存档**（下次开机要还原）
static QUITTING: AtomicBool = AtomicBool::new(false);
/// 正在**重启**（换数据文件夹后 `am_relaunch`）：`RunEvent::Exit` 里不能再替 Tauri
/// 退出 —— 它还要在同一个回调之后 `process::restart`，抢在前面 exit 就是"关了不再起来"。
static RESTARTING: AtomicBool = AtomicBool::new(false);

fn peeks() -> &'static Mutex<Vec<PeekRecall>> {
    PEEKS.get_or_init(|| Mutex::new(Vec::new()))
}

fn peeks_file() -> PathBuf {
    LOG_DIR
        .get()
        .cloned()
        .unwrap_or_else(|| exe_dir())
        .join("peeks.json")
}

/// 贴图默认尺寸偏好是不是「固定尺寸」。
///
/// 每次 `spawn_peek` 读一次 `ui-prefs.json`（几百字节，~100µs），相对建窗几十毫秒
/// 可以忽略；**不做进程内缓存**是因为设置页随时能改它，缓存的失效点比这点开销更麻烦
/// （而且缓存漏刷新的症状是"设置改了没生效"，最难查）。
fn peek_size_is_fixed(app: &AppHandle) -> bool {
    normalize_peek_size(&read_ui_prefs(app).peek_size) == "fixed"
}

/// 这次贴图**用哪个长边值**：设置与存档记录合成出来的最终值（S2）。
///
/// 优先级：
/// 1. `long_edge > 0` —— 用户在这张图上滚轮缩过 → **以记录为准**，设置不许覆盖它
///    （owner 要的是"新贴的默认尺寸"由设置决定，不是"每次点开都把你刚调好的大小改回去"）；
/// 2. 否则看设置：`original` → 哨兵 `0`（原尺寸 1:1，默认）；`fixed` → 旧默认长边 342
///    （owner 原话「和之前没改的尺寸一样」）。
fn peek_effective_long_edge(long_edge: f64, pref_fixed: bool) -> f64 {
    if long_edge > 0.0 {
        return long_edge;
    }
    if pref_fixed {
        PEEK_LEGACY_LONG_EDGE
    } else {
        PEEK_LONG_EDGE
    }
}

/// 旧存档迁移：把"从没被用户调过"的 `long_edge = 342`（0.7.0 及以前的默认值）
/// 改成哨兵 `0`（= 原尺寸）。返回改了几条。
///
/// 为什么必须迁：owner 2026-12-11「旧贴图重启后仍是小图。用现在最新的贴最大图，源尺寸」。
/// 老的 `peeks.json` 里躺着 342，`restore_peeks` 照着它建窗 —— 于是升级上来的用户
/// 那些旧贴图**永远是小图**，而且他不会知道新贴的已经是原尺寸了。
///
/// ## 取舍（照实说）
/// **用户真的手动滚轮缩到 342 的记录也会被一起迁移** —— 服务端分不清"这是旧默认值"
/// 还是"用户恰好缩到这个刻度"。342 是一个任意刻度、命中概率极低，而
/// "变成原尺寸"比"永远小图"更符合 owner 现在的意图，所以按迁移处理。
///
/// 只迁移 `place.is_none()` 的：截图贴图那条走 `place` 的物理像素 1:1
/// （`place_peek_window` 的 `set_size(PhysicalSize)`），压根不吃 `long_edge`，
/// 改它没有意义，还会让存档看不出"这是截图贴图"。
///
/// **幂等**：迁完就是 0，再跑一次返回 0 —— 调用方靠这个决定"要不要落盘 / 要不要记日志"。
///
/// ## 与 S2 的设置项耦合（重要）
/// `pref_fixed == true` 时**一条都不迁**：342 正是用户选「固定尺寸」时要的尺寸，
/// 把它改成 0 等于把用户的设置当场推翻。所以只有设置在 `"original"`（默认）时才迁移。
fn peek_migrate_legacy_long_edge(list: &mut [PeekRecall], pref_fixed: bool) -> usize {
    if pref_fixed {
        return 0;
    }
    let mut n = 0;
    for rec in list.iter_mut() {
        if rec.place.is_none() && (rec.long_edge - PEEK_LEGACY_LONG_EDGE).abs() < 0.5 {
            rec.long_edge = PEEK_LONG_EDGE; // 0.0 = 哨兵「原尺寸」
            n += 1;
        }
    }
    n
}

fn load_peeks() -> Vec<PeekRecall> {
    std::fs::read_to_string(peeks_file())
        .ok()
        .and_then(|s| serde_json::from_str::<Vec<PeekRecall>>(&s).ok())
        .unwrap_or_default()
}

/// 原子写（先写 .tmp 再改名）：写到一半掉电也不会留一个坏 JSON，
/// 坏掉的后果是"上次贴的图全没了"，用户没有任何办法找回来。
///
/// **写锁是必须的**（`save_peeks_soon` 之后尤其）：两个线程各自"读快照 → 写文件"，
/// 交错时后写的可能是一份**更旧**的快照，表现就是"刚贴的那张重启后不见了"。
/// 锁的顺序只有一条（PERSIST → PEEKS），其它地方都是"先放 PEEKS 再调本函数"，不会死锁。
fn save_peeks() {
    static PERSIST: OnceLock<Mutex<()>> = OnceLock::new();
    let _serial = PERSIST
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let list = peeks().lock().unwrap_or_else(|e| e.into_inner()).clone();
    let path = peeks_file();
    let Ok(body) = serde_json::to_string_pretty(&list) else { return };
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, body).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

/// 拖动/缩放时高频触发，节流到 350ms 一次；关闭窗口或退出时走 `save_peeks` 立即落盘
fn save_peeks_throttled() {
    let mut last = LAST_PERSIST.lock().unwrap_or_else(|e| e.into_inner());
    let now = std::time::Instant::now();
    if let Some(t) = *last {
        if now.duration_since(t) < Duration::from_millis(350) {
            return;
        }
    }
    *last = Some(now);
    drop(last);
    save_peeks_soon();
}

/// 热路径版落盘：把写 JSON 丢给后台，别挡在"按下 → 看见图"这条路上。
///
/// 为什么：`save_peeks` 是 `write + rename`，平时 2ms，但磁盘忙的时候实测抖动到 48ms
/// （`qa-tmp/peek-perf.log` 里的 `ipc_rec`），而这段恰好卡在贴图窗 show 之前。
/// 并发用 `BUSY` 合并：最多一个线程在睡，醒来后取**当时最新**的整份列表写下去，
/// 所以后一次改动不会丢（每次都写全量快照 + 原子 rename）。
///
/// **只给"打开 / 拖动"用**：用户主动关窗（`peek_forget`）、退出、建窗失败回滚仍然走
/// 同步的 `save_peeks` —— 那些地方"确实写进去了"比"快"重要。
fn save_peeks_soon() {
    static BUSY: AtomicBool = AtomicBool::new(false);
    if BUSY.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(|| {
        /* 30ms 合并窗：同一瞬间连开 / 连拖只落一次盘 */
        std::thread::sleep(Duration::from_millis(30));
        BUSY.store(false, Ordering::SeqCst);
        save_peeks();
    });
}

fn peek_touch<F: FnOnce(&mut PeekRecall)>(label: &str, f: F) {
    {
        let mut g = peeks().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(r) = g.iter_mut().find(|r| r.label == label) {
            f(r);
        }
    }
    save_peeks_throttled();
}

fn next_label() -> String {
    let n = PEEK_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("peek-{n}")
}

/// 存档 → 可显示的条目。拿不到就返回 None（文件被删 / 换了盘），
/// 这条会被安静丢掉 —— 比留一扇空白窗口好。
fn recall_to_item(app: &AppHandle, rec: &PeekRecall) -> Option<PeekItem> {
    let p = Path::new(&rec.path);
    if !p.is_file() {
        return None;
    }
    if rec.kind == "asset" && rec.gid > 0 {
        let st = app.state::<AppState>();
        let a = lock(&st);
        if let Ok(Some(x)) = a.asset(rec.gid) {
            if x.path == rec.path {
                let (w, h) = (x.width.unwrap_or(0).max(0) as u32, x.height.unwrap_or(0).max(0) as u32);
                return Some(PeekItem {
                    src: peek_src_of(&x),
                    w,
                    h,
                    path: x.path.clone(),
                    name: x.name.clone(),
                    gid: rec.gid,
                });
            }
        }
    }
    // 文件模式：WebView 能直接画的格式才贴（PSD/RAW 贴出来是空白）
    let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    if !matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "webp" | "gif" | "bmp" | "avif") {
        return None;
    }
    item_of_file(p)
}

/// 贴图窗口要**直角 + 无系统描边**（owner 2026-11-19）。
///
/// 为什么不是 CSS 的事：Win11 会给每个顶层窗口自动加 8px 圆角和一圈系统描边，
/// 贴图窗 `decorations(false) + transparent(true) + shadow(false)` 也躲不掉 ——
/// 圆角把图的四个角切掉，描边在用户关掉「蓝色边框」之后仍然留着一条线，
/// 看着就像开关没生效。这两样只能在 DWM 层关。
/// 打开索引（所有入口共用一个）：**缓存放安装目录**（owner 2026-11-19：缓存别塞数据目录，
/// 这样装到哪个盘、删哪个目录都是自洽的）。写不进去时 core 自己退回 `<数据目录>/cache`。
///
/// 顺带把**内置库**（截图目录）的名单告诉 core：标签 / 分组 / 快照要把内置库合并进
/// 当前库的视图（owner 2026-11-20）。判定规则留在这里，core 不知道 exe 装在哪。
fn open_app(data: &Path) -> Result<App, String> {
    let mut app = App::open_with_cache(data, Some(exe_dir().join("cache")))?;
    app.set_builtin_roots(builtin_roots_of(&app)?);
    Ok(app)
}

/// 内置库根名单：当前截图目录 + 已登记里满足 `is_builtin_root` 的（换构建跑过会有好几个）。
fn builtin_roots_of(app: &App) -> Result<Vec<String>, String> {
    let mut out = vec![shot_dir().to_string_lossy().to_string()];
    for r in app.lib_roots()? {
        if is_builtin_root(&r) && !out.iter().any(|p| same_path(p, &r)) {
            out.push(r);
        }
    }
    Ok(out)
}

#[cfg(windows)]
fn peek_square_corners(win: &tauri::WebviewWindow) {
    if let Ok(h) = win.hwnd() {
        peek_square_corners_hwnd(h.0 as isize);
    }
}

/// 让窗口**永久**不进任务栏（也不进 Alt+Tab）。
///
/// 为什么不用 Tauri 的 `skip_taskbar(true)`：tao 那边它只是调一次
/// `ITaskbarList::DeleteTab(hwnd)`（一次性删除），**不动 ex-style** —— 窗口每次
/// show / 被激活，任务栏按钮就又冒出来了（实测板窗建好就在任务栏里，
/// 贴图窗 show 之后同样会回来）。真正常驻的做法是 ex-style 上钉 `WS_EX_TOOLWINDOW`
/// 并去掉 `WS_EX_APPWINDOW`：工具窗从来不会被加进任务栏。
#[cfg(windows)]
fn hide_from_taskbar(hwnd: isize) {
    const GWL_EXSTYLE: i32 = -20;
    const WS_EX_TOOLWINDOW: isize = 0x0000_0080;
    const WS_EX_APPWINDOW: isize = 0x0004_0000;
    const SWP_NOSIZE: u32 = 0x0001;
    const SWP_NOMOVE: u32 = 0x0002;
    const SWP_NOZORDER: u32 = 0x0004;
    const SWP_NOACTIVATE: u32 = 0x0010;
    const SWP_FRAMECHANGED: u32 = 0x0020;

    #[link(name = "user32")]
    extern "system" {
        fn GetWindowLongW(hwnd: isize, index: i32) -> isize;
        fn SetWindowLongW(hwnd: isize, index: i32, value: isize) -> isize;
        fn SetWindowPos(
            hwnd: isize,
            after: isize,
            x: i32,
            y: i32,
            cx: i32,
            cy: i32,
            flags: u32,
        ) -> i32;
    }
    unsafe {
        let ex = GetWindowLongW(hwnd, GWL_EXSTYLE);
        let want = (ex | WS_EX_TOOLWINDOW) & !WS_EX_APPWINDOW;
        if ex != want {
            SetWindowLongW(hwnd, GWL_EXSTYLE, want);
            /* 改 ex-style 必须让系统重算一次非客户区，否则任务栏那边不一定收到通知 */
            SetWindowPos(
                hwnd,
                0,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            );
        }
    }
}

/// 真正干活的那一半：只认 HWND，`WebviewWindow` / `Window` 都能喂进来。
///
/// 为什么要把 HWND 单独拆出来：**DWM 的属性会被窗口几何变化冲掉**。
/// 截图贴图那条路（`rec.place` 有值）在 `build()` 之后还要 `set_size` + `set_position`
/// 做"原位原尺寸"，系统在重排窗口时把 `BORDER_COLOR=NONE` 重置回默认描边 ——
/// 表现就是「右键菜单贴图没有蓝边，截图后中键贴图有蓝边」（owner 2026-11-19）。
/// 所以凡是会改几何 / show 的地方，都要再刷一次这个属性。
///
/// 顺带在这里把「不进任务栏」也钉一遍（`hide_from_taskbar`）：任务栏按钮会在每次
/// show / 激活时复活，和 DWM 描边是同一类"会被系统改回来"的东西，刷新时机完全重合。
#[cfg(windows)]
fn peek_square_corners_hwnd(hwnd: isize) {
    #[link(name = "dwmapi")]
    extern "system" {
        fn DwmSetWindowAttribute(
            hwnd: isize,
            attr: u32,
            value: *const core::ffi::c_void,
            size: u32,
        ) -> i32;
    }
    const DWMWA_WINDOW_CORNER_PREFERENCE: u32 = 33;
    const DWMWA_BORDER_COLOR: u32 = 34;
    const DWMWCP_DONOTROUND: i32 = 1;
    const DWMWA_COLOR_NONE: u32 = 0xFFFF_FFFE;
    unsafe {
        let round = DWMWCP_DONOTROUND;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &round as *const i32 as *const core::ffi::c_void,
            std::mem::size_of::<i32>() as u32,
        );
        let none = DWMWA_COLOR_NONE;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_BORDER_COLOR,
            &none as *const u32 as *const core::ffi::c_void,
            std::mem::size_of::<u32>() as u32,
        );
    }
    hide_from_taskbar(hwnd);
}

#[cfg(not(windows))]
fn hide_from_taskbar(_hwnd: isize) {}

#[cfg(not(windows))]
fn peek_square_corners(_win: &tauri::WebviewWindow) {}

#[cfg(not(windows))]
fn peek_square_corners_hwnd(_hwnd: isize) {}

/* ---------------- 贴图窗热备（0.5.13「贴图要瞬间」） ----------------

   为什么需要它：实测拆开一次"素材中键贴图"（`qa-tmp/peek-perf.log`）：
     IPC 处理 2ms → `build()` 145ms → 前端包求值 + 首帧 85ms → 出图 16~170ms → show 4ms。
   前两段加起来 230ms 全是"造一扇 WebView2 窗 + 加载前端包"，和用户要看的图毫无关系。

   所以窗口**造一次就留着**：
   · 用户撕掉一张（双击 / Esc / 右键关闭）→ 不销毁，藏着当热备（`PEEK_SPARE`）；
   · 启动后在后台预热一扇空白贴图窗 → 覆盖"开机第一张"；
   · 下一次贴图直接复用它的 label：换 boot、摆位置、show —— 不建窗、不加载前端包。

   为什么只留 **1 扇**：两扇以上说明用户正贴着多张，这时候他要的是"都在屏幕上"，
   留着关掉的窗只会白占内存。热备窗被复用后也不补新的 —— 下次撕掉自然又有一扇。

   标签口径不变：复用的是**它自己的 `peek-N`**，所以存档 / 拖动记录 / 关闭命令
   全都照旧按 label 找记录，`peeks.json` 里也不会出现奇怪的 label。 */
static PEEK_SPARE: OnceLock<Mutex<Option<String>>> = OnceLock::new();

fn spare_peek() -> &'static Mutex<Option<String>> {
    PEEK_SPARE.get_or_init(|| Mutex::new(None))
}

/* 复用窗的 boot 缓存。为什么既 emit 又存一份：预热窗如果刚好还没加载完前端
   （启动后头一两秒），`peek:swap` 事件会落空；前端监听器一装好就 `am_peek_boot`
   补拉一次，同样能拿到这份。两条路互为兜底，不会出现"按了没反应"。 */
static PEEK_BOOTS: OnceLock<Mutex<HashMap<String, serde_json::Value>>> = OnceLock::new();

fn peek_boots() -> &'static Mutex<HashMap<String, serde_json::Value>> {
    PEEK_BOOTS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn peek_boot_store(label: &str, boot: serde_json::Value) {
    let mut g = peek_boots().lock().unwrap_or_else(|e| e.into_inner());
    if g.len() > 16 {
        g.clear();
    }
    g.insert(label.to_string(), boot);
}

fn peek_boot_forget(label: &str) {
    peek_boots().lock().unwrap_or_else(|e| e.into_inner()).remove(label);
}

/// 这扇窗现在是"藏着等复用"的热备吗？（所有"对屏幕上的贴图批量做事"的地方都要跳过）
fn peek_is_spare(label: &str) -> bool {
    spare_peek()
        .lock()
        .map(|g| g.as_deref() == Some(label))
        .unwrap_or(false)
}

/// 这次贴图用哪个 label：有热备窗就用它（`reuse = true`），否则新编一个。
fn take_peek_label(app: &AppHandle) -> (String, bool) {
    let mut g = spare_peek().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(l) = g.take() {
        if app.get_webview_window(&l).is_some() {
            perf_tick(&l, "spare_take");
            return (l, true);
        }
        /* 热备记着的窗已经不在了（被系统回收 / 上次销毁时没清干净）→ 当没有 */
        perf_tick(&l, "spare_stale");
    }
    (next_label(), false)
}

/// 把一扇窗收进热备：清内容 → 藏起来。已经有热备了就直接销毁（只留一扇）。
fn peek_into_spare(app: &AppHandle, label: &str) {
    let mut g = spare_peek().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(cur) = g.as_deref() {
        if cur == label {
            /* 同一条记录被关了两次（重复调用）：别再关窗 —— 关了就把热备变成悬空 label */
            drop(g);
            perf_tick(label, "spare_keep");
            if let Some(w) = app.get_webview_window(label) {
                let _ = w.hide();
            }
            return;
        }
        drop(g);
        perf_tick(label, "spare_busy");
        /* 真关掉之前也要把 boot 缓存清掉：留着等于一张取不回来的图占着内存，
           而且下次这扇窗被复用时会先拿到旧 boot（`am_peek_boot` 补拉那条路）。 */
        peek_boot_forget(label);
        if let Some(w) = app.get_webview_window(label) {
            let _ = w.close();
        }
        return;
    }
    *g = Some(label.to_string());
    drop(g);
    perf_tick(label, "spare_set");
    peek_boot_forget(label);
    if let Some(w) = app.get_webview_window(label) {
        /* 先让前端把图放掉（`<img>` 卸载才会释放解码后的位图），再藏。
           顺序反了的话窗口里还留着上一张的解码结果，白占内存。

           ⚠️ 必须 `emit_to(指定窗口)`，**不能** `w.emit(...)`：Tauri 2 的
           `Emitter::emit` 是「发给**所有** target」（默认实现走 `manager().emit()`），
           哪怕你在某个 WebviewWindow 上调用也一样。用 `w.emit` 的后果是
           「关掉一张贴图 → 其余所有贴图一起被清空」——0.6.0 被用户撞到的就是这个。 */
        /* ⚠️ 只发给自己这个窗口的 label —— 见 `peek:idle` 的消费端（Peek.tsx）。
           Tauri 2 的 `Emitter::emit` 是发给**所有** target；`emit_to(指定窗口)` 也挡不住
           JS 侧用默认 `{kind:'Any'}` 注册的监听（`Any` 永远匹配）。所以载荷里带上 label、
           前端自己过滤，是唯一可靠的口径。 */
        let _ = app.emit_to(
            tauri::EventTarget::webview_window(label),
            "peek:idle",
            serde_json::json!({ "label": label }),
        );
        let _ = w.hide();
    }
}

fn peek_boot_json(rec: &PeekRecall, item: &PeekItem) -> serde_json::Value {
    /* `seq`：每换一次图 +1。前端用它丢掉重复的 boot（`peek:swap` 事件和 mount 时
       的 `am_peek_boot` 补拉可能各送来一份，重复应用会白解一次图）。 */
    static BOOT_SEQ: AtomicU64 = AtomicU64::new(1);
    let seq = BOOT_SEQ.fetch_add(1, Ordering::Relaxed);
    serde_json::json!({
        "id": rec.label,
        "seq": seq,
        "items": [item],
        "i": 0,
        "opacity": rec.opacity,
        "top": rec.top,
        "theme": match ui_theme() {
            1 => "light",
            _ => "dark",
        },
        "frame": PEEK_FRAME.load(std::sync::atomic::Ordering::SeqCst),
        "perf": perf_on(),
    })
}

/// 建一扇贴图窗（正常贴图与启动预热共用）。`boot` 走 initialization_script 注入。
fn build_peek_window(
    app: &AppHandle,
    label: &str,
    lw: f64,
    lh: f64,
    top: bool,
    boot: &serde_json::Value,
) -> Result<tauri::WebviewWindow, String> {
    let script = format!("window.__AM_PEEK__ = {boot};");
    let b = tauri::WebviewWindowBuilder::new(
        app,
        label,
        tauri::WebviewUrl::App("index.html".into()),
    )
    .title("看图")
    .inner_size(lw, lh)
    .decorations(false)
    // 透明：Ctrl+滚轮调不透明度才有意义（不透明窗只能调成"对着黑底变暗"）
    .transparent(true)
    .shadow(false)
    .resizable(true)
    .maximizable(false)
    .minimizable(false)
    .always_on_top(top)
    .skip_taskbar(true)
    /* **先不显示**：WebView2 建窗后到首帧之间会闪一下默认底色（黑）。
       中键把截图变无边框看图时这一下特别明显（owner 2026-11-17 反馈"黑屏一下"）。
       现在等前端把图画上去再 `am_peek_ready` 显示；下面还有兜底定时器，前端崩了也不会留个隐形窗口。 */
    .visible(false)
    .initialization_script(&script);
    /* 必须走 `cdp_win`：AM_CDP=1 时主窗带了调试参数，这里不带就建不出来
       （0x8007139F，见坑表 #42）。贴图是中键 / 工具栏 / 快捷键三条路唯一的出口，
       漏这一处等于三条入口一起失效。 */
    cdp_win(b).build().map_err(|e| e.to_string())
}

/// 拖动/缩放记进存档 + 每次几何变化补 DWM 属性。
///
/// 必须挂在**建窗**那一层（而不是只在新建那条路）：复用窗用的是同一个 WebView，
/// 事件监听是建窗时挂上的，复用/换图都不用重挂（label 没变，`peek_touch` 找得到新记录）。
fn attach_peek_events(win: &tauri::WebviewWindow, label: &str) {
    let lbl = label.to_string();
    let sc0 = win.scale_factor().unwrap_or(1.0);
    /* 物理像素的发光边。`place` 存的是「图」的 rect，窗口 rect 比它大 2g ——
       事件给的却是窗口几何，所以这里两头都要减/加 g，别搞反。 */
    let g0 = (PEEK_GLOW * sc0).round();
    /* HWND 先取出来（`isize` 是 Copy），下面的事件闭包里还要用。
       DWM 的"不要圆角 / 不要描边"会被**任何一次几何变化**重置 ——
       拖动、缩放、摆回选区原位都会，所以事件里每次都要补一刀；
       否则用户拖一下贴图，蓝边就又回来了。 */
    #[cfg(windows)]
    let hwnd0 = win.hwnd().ok().map(|h| h.0 as isize);
    #[cfg(not(windows))]
    let hwnd0: Option<isize> = None;
    win.on_window_event(move |event| match event {
        tauri::WindowEvent::Moved(p) => {
            if let Some(h) = hwnd0 {
                peek_square_corners_hwnd(h);
            }
            peek_touch(&lbl, |r| {
                r.x = p.x;
                r.y = p.y;
                /* 精确几何也要跟着走：`place` 是"这次贴图摆在哪"的唯一事实，
                   重启还原靠它，别只在建窗那一次算。
                   `place` 是**图** rect，窗口原点再往里让 g 才是图的左上角。 */
                if let Some(q) = r.place.as_mut() {
                    q[0] = p.x as f64 + g0;
                    q[1] = p.y as f64 + g0;
                }
            });
        }
        tauri::WindowEvent::Resized(s) => {
            if let Some(h) = hwnd0 {
                peek_square_corners_hwnd(h);
            }
            if s.width > 0 && s.height > 0 {
                /* `long_edge` 是**图**的逻辑长边（重启还原时 `peek_size_for` 拿它当图的尺寸），
                   而事件给的是窗口——先扣掉两侧发光边再折回逻辑像素，否则每次重启图会长 6px。 */
                let long = ((s.width.max(s.height) as f64 - 2.0 * g0) / sc0).round();
                peek_touch(&lbl, |r| {
                    r.long_edge = long;
                    /* 同上：扣掉两侧发光边才是图的尺寸。 */
                    if let Some(q) = r.place.as_mut() {
                        q[2] = (s.width as f64 - 2.0 * g0).max(1.0);
                        q[3] = (s.height as f64 - 2.0 * g0).max(1.0);
                    }
                });
            }
        }
        _ => {}
    });
}

/// 摆放这次贴图：1:1 原位 → 存档位置 → 光标居中。
///
/// 三条分支都会改几何，而 DWM 的系统描边会跟着重排重新出现 —— 所以结尾**必须**再刷一次。
/// 这一行就是「截图贴图有蓝边、素材贴图没有」的修复点（owner 2026-11-19）。
fn place_peek_window(win: &tauri::WebviewWindow, rec: &PeekRecall, restore: bool) {
    if let Some([px, py, pw, ph]) = rec.place {
        /* 原位原尺寸：先把窗口量准（图 + 两侧发光边），再挪到"选区左上角减去发光边"那个点 ——
           图就正好落在选区原来的位置、原来的大小。
           顺序不能反 —— 先定位后改尺寸的话某些 DPI 下 set_size 会顺带挪一次。 */
        let sc = win.scale_factor().unwrap_or(1.0);
        let g = (PEEK_GLOW * sc).round();
        /* ★ **S1（owner 2026-12-11：「宁可超出屏幕也绝不缩」）**：这里**不再**过
           `peek_fit_box` —— 原位贴图就是图自己的像素尺寸，一张几万像素高的长图
           会建出一扇比屏幕高好几倍的窗。
           **代价（owner 明确接受，别再"顺手加回来"）**：这种窗口 Windows 拖不动，
           拖开一点松手就弹回原位（0.6.18 修过的那条故障，成因见 `peek_fit_box` 的注释）。
           `peek_clamp_pos` 只夹**位置**（放不下就贴左上角），不影响尺寸，保留。 */
        let ww = (pw + 2.0 * g).round().max(1.0);
        let wh = (ph + 2.0 * g).round().max(1.0);
        let mons = win.available_monitors().unwrap_or_default();
        let (wx, wy) = peek_clamp_pos(&mons, px - g, py - g, ww, wh);
        let _ = win.set_size(tauri::PhysicalSize::new(ww as u32, wh as u32));
        let _ = win.set_position(tauri::PhysicalPosition::new(wx as i32, wy as i32));
        /* 存档里的 `place` 保持**图 rect**口径（窗口 rect 再内缩 g）——
           拖动/缩放事件回写的也是图 rect，两边一致，重启时不会一次次把边距叠上去。
           （0.6.x 起 `PEEK_GLOW` 非 0，这条口径是硬要求。） */
        peek_touch(&rec.label, |r| {
            r.place = Some([(wx as f64) + g, (wy as f64) + g, ww - 2.0 * g, wh - 2.0 * g])
        });
    } else if restore {
        /* 存档里记的是**物理像素**（`Moved` 事件给的也是物理），
           而 `WindowBuilder::position()` 收的是**逻辑像素** —— 直接喂过去在高 DPI 上
           会偏移 25%（实测 983 变成 1229）。所以恢复用 set_position(Physical…)。 */
        let _ = win.set_position(tauri::PhysicalPosition::new(rec.x, rec.y));
    } else {
        peek_center_on_cursor(win);
    }
    peek_square_corners(win);
}

/// 复用路径的兜底：1.2 秒还没露面 = 那扇窗的前端没接住换图事件（极少数：
/// 启动预热窗还没加载完就被用掉）。销毁重开一扇新的，绝不给用户"按了没反应"。
///
/// 两个"别复活"守卫：用户已经把它撕掉收进热备、或者存档里已经没有这条了 —— 都不重建。
fn peek_reuse_watchdog(
    app: &AppHandle,
    win: &tauri::WebviewWindow,
    item: &PeekItem,
    rec: &PeekRecall,
) {
    let app2 = app.clone();
    let w2 = win.clone();
    let item2 = item.clone();
    let rec2 = rec.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(1200));
        /* 用户在这 1.2 秒里按了 Alt+F3 把贴图整体收起来 → 别重建，不然"藏起来"
           的贴图会自己弹回来 */
        if PEEK_HIDDEN.load(Ordering::SeqCst) {
            return;
        }
        if w2.is_visible().unwrap_or(false) || peek_is_spare(&rec2.label) {
            return;
        }
        let alive = peeks()
            .lock()
            .map(|g| g.iter().any(|r| r.label == rec2.label))
            .unwrap_or(false);
        if !alive {
            return;
        }
        if let Some(d) = LOG_DIR.get() {
            log_runtime(d, &format!("peek reuse no-show → rebuild {}", rec2.label));
        }
        peek_boot_forget(&rec2.label);
        let _ = w2.close();
        std::thread::sleep(Duration::from_millis(80));
        tauri::async_runtime::spawn(async move {
            let _ = spawn_peek(&app2, item2, rec2, false, false).await;
        });
    });
}

/// 启动预热：先造一扇空白贴图窗藏着，让"开机第一张"也能瞬间出现。
/// 失败什么都不影响（下一次贴图照旧走新建）。
async fn warm_peek(app: &AppHandle) {
    if spare_peek().lock().map(|g| g.is_some()).unwrap_or(false) {
        return;
    }
    let label = next_label();
    let boot = serde_json::json!({
        "id": label,
        "items": [],
        "i": 0,
        "opacity": 1.0,
        "top": true,
        "theme": match ui_theme() {
            1 => "light",
            _ => "dark",
        },
        "frame": PEEK_FRAME.load(std::sync::atomic::Ordering::SeqCst),
        "perf": perf_on(),
    });
    perf_tick("warm", "begin");
    /* 热备窗是个**空壳**：尺寸随便给个具体值（`PEEK_SPARE_EDGE`），
       换图时 `spawn_peek` 会立刻 `set_size` 到真正的目标尺寸。 */
    match build_peek_window(app, &label, PEEK_SPARE_EDGE, PEEK_SPARE_EDGE, true, &boot) {
        Ok(w) => {
            attach_peek_events(&w, &label);
            peek_square_corners(&w);
            *spare_peek().lock().unwrap_or_else(|e| e.into_inner()) = Some(label.clone());
            perf_tick("warm", "ready");
        }
        Err(e) => {
            if let Some(d) = LOG_DIR.get() {
                log_runtime(d, &format!("peek warm FAIL {e}"));
            }
        }
    }
}

/// 开一扇贴图窗口（三种来源 + 重启恢复共用这一条路）
///
/// `reuse = true` 表示 `rec.label` 指向一扇**已经建好、只是被藏起来**的贴图窗
/// （用户撕掉的那张 / 启动预热的空白窗）。这条路完全不碰 WebView2 建窗和 bundle 加载，
/// 只做「换图 + 摆位置 + show」，是把贴图压到"瞬间"的关键。
/// 复用失败（窗口不见了 / 事件发不出去）会就地退回新建，不留幽灵窗。
async fn spawn_peek(
    app: &AppHandle,
    item: PeekItem,
    rec: PeekRecall,
    restore: bool,
    reuse: bool,
) -> Result<(), String> {
    perf_tick(&rec.label, "spawn_in");
    /* 新贴一张 = 回到"全部可见"：否则 Alt+F3 藏起来的那批会一直藏着，
       下一次按 Alt+F3 又走「隐藏」分支，用户唤不回来（见 release_peek_hide）。 */
    release_peek_hide(app);
    /* 「截图 → 贴图」要 1:1 摆在原位（`place` 有值），这时**不许**按长边等比缩放：
       先按目标物理尺寸 / 屏幕 scale 给个接近的逻辑初值，`build()` 之后再用
       `set_size(Physical)` 精确对齐（多显示器 DPI 不同也不会偏）。 */
    let app_scale = app
        .get_webview_window("main")
        .and_then(|w| w.scale_factor().ok())
        .filter(|s| *s > 0.1)
        .unwrap_or(1.0);
    /* 逻辑尺寸 = 图的尺寸 + 两侧发光边。`inner_size` 收的是逻辑像素，
       所以这里用的是 CSS px 的 PEEK_GLOW（不乘 scale）。 */
    let pad = PEEK_GLOW * 2.0;
    /* ★ **S1（owner 2026-12-11：「宁可超出屏幕也绝不缩」）**：原来这里会把
       `place` 过一遍 `peek_fit_box` 裁进屏幕（0.6.18 那套）。现在**整块删掉** ——
       `place` 是"截图原位贴图"，图多大窗口就多大，超屏也照摆。
       代价见 `place_peek_window` 里那段注释（拖不动 / 弹回），owner 已知并接受。 */
    let mut rec = rec;
    /* ★ P7：1:1 的分母是**贴图落点那块屏**的 scale，不是主窗的 `app_scale`。
       `app_scale` 只剩 `place` 那条老路径在用（它随后整块按物理像素重设，
       本来就不吃 scale，见 `place_peek_window`）。 */
    let target_screen = peek_target_screen(app);
    let peek_scale = target_screen.as_ref().map(|(_, s)| *s).unwrap_or(app_scale);
    /* ★ S2：设置决定"新贴的默认尺寸"（`peek_effective_long_edge` 里有优先级）。
       只对没有 `place` 的记录生效 —— 截图贴图按 `place` 的物理像素 1:1 摆，不吃这个值。 */
    if rec.place.is_none() {
        rec.long_edge = peek_effective_long_edge(rec.long_edge, peek_size_is_fixed(app));
    }
    /* 这条路径要不要"把物理像素钉死"：只有原尺寸那条需要（窗口物理像素 = 图像素）。
       `None` = 按老办法用逻辑尺寸建窗。 */
    let (lw, lh, phys) = {
        let (iw, ih) = match rec.place {
            Some([_, _, w, h]) if w > 2.0 && h > 2.0 => (w / app_scale, h / app_scale),
            /* ★ 一律走 `peek_target_size`：它是哨兵（原尺寸）与 scale 的唯一解释点。
               以前这里是 `peek_size_for(item.w, item.h, rec.long_edge)` —— 一旦
               `long_edge` 允许是"原尺寸"，那条路就会把物理像素当逻辑像素用。 */
            _ => peek_target_size(item.w, item.h, rec.long_edge, peek_scale),
        };
        let (lw, lh) = (iw + pad, ih + pad);
        let mut phys: Option<(f64, f64)> = None;
        if rec.place.is_none() && rec.long_edge <= 0.0 {
            /* ★ **S1：绝不缩。** 窗口物理尺寸 = 图像素 + 两边发光边，超屏也照建
               （owner 2026-12-11：「宁可超出屏幕也绝不缩」）。
               以前这里会 `peek_fit_in` 夹进工作区，那一步已经**删掉** —— 别再回来。 */
            let want = (lw * peek_scale, lh * peek_scale);
            if let (Some((m, _)), Some(d)) = (target_screen.as_ref(), LOG_DIR.get()) {
                let scr = peek_monitor_rect(m);
                if want.0 > scr.2 || want.1 > scr.3 {
                    /* 只记一行，不缩。以后有人报"这扇贴图拖不动"，日志里能直接看到
                       它本来就比屏幕大 —— 那不是拖拽逻辑坏了，是 S1 的取舍。 */
                    log_runtime(
                        d,
                        &format!(
                            "peek oversize {:.0}x{:.0} (screen {:.0}x{:.0})",
                            want.0, want.1, scr.2, scr.3
                        ),
                    );
                }
            }
            phys = Some((want.0.round(), want.1.round()));
        }
        (lw, lh, phys)
    };
    let boot = peek_boot_json(&rec, &item);
    /* ① 复用热备窗：**这条路径没有任何建窗 / 加载前端包的开销** ——
       只是把新图和新尺寸交给已经活着的那扇窗，然后等它回 `am_peek_ready`。 */
    if reuse {
        if let Some(win) = app.get_webview_window(&rec.label) {
            let _ = win.set_always_on_top(rec.top);
            /* 窗口还藏着，先把尺寸调到这次的目标（`peek_center_on_cursor` 要用它算居中）；
               有 `place` 的话随后会被下面的分支用物理像素覆盖。 */
            match phys {
                /* P7：原尺寸那条必须按**物理像素**设 —— `LogicalSize` 会被窗口**当前
                   所在屏**的 scale 换算，混合 DPI 下那个值和 `peek_scale` 不是一个，
                   1:1 就没了（`place_peek_window` 早就是这么干的）。 */
                Some((pw, ph)) => {
                    let _ = win.set_size(tauri::PhysicalSize::new(
                        pw.max(1.0) as u32,
                        ph.max(1.0) as u32,
                    ));
                }
                None => {
                    let _ = win.set_size(tauri::LogicalSize::new(lw, lh));
                }
            }
            place_peek_window(&win, &rec, false);
            peek_boot_store(&rec.label, boot.clone());
            perf_tick(&rec.label, "reuse_begin");
            /* ⚠️ `emit_to(指定窗口)`，不能 `win.emit(...)`：Tauri 2 的 `Emitter::emit`
               发给**所有**窗口。用 `win.emit` 时「复用一扇热备窗换图」会把新图
               广播给每一张贴图 —— 用户看到的就是「多贴几张之后，图全变成同一张」。
               复用是 0.5.13 起的主路径（占全部贴图的绝大多数），这条错了等于贴图全乱。 */
            if app
                .emit_to(
                    tauri::EventTarget::webview_window(&rec.label),
                    "peek:swap",
                    &boot,
                )
                .is_ok()
            {
                perf_tick(&rec.label, "reuse_emit");
                peek_reuse_watchdog(app, &win, &item, &rec);
                return Ok(());
            }
            /* 事件发不出去（webview 已经半死）→ 关掉，当新建处理 */
            if let Some(d) = LOG_DIR.get() {
                log_runtime(d, &format!("peek reuse emit FAIL {}", rec.label));
            }
            peek_boot_forget(&rec.label);
            let _ = win.close();
        }
    }
    /* ② 新建（首次贴图 / 热备被用光 / 复用失败） */
    if let Some(old) = app.get_webview_window(&rec.label) {
        let _ = old.close();
    }
    perf_tick(&rec.label, "build_begin");
    let win = build_peek_window(app, &rec.label, lw, lh, rec.top, &boot);
    // build() 失败**不能 `?` 提前返回**：窗口可能已经建了一半，错误又被前端 toast 吞掉
    let win = match win {
        Ok(w) => w,
        Err(e) => {
            if let Some(d) = LOG_DIR.get() {
                log_runtime(d, &format!("peek build FAIL {e}"));
            }
            /* 新建的贴图没建成 → 把刚记下的那条撤回去。
               不撤的话它会在下次开机的 `restore_peeks` 里重新冒出来：用户根本
               没贴过的图凭空摆在屏幕上（2026-11-21 建窗失败就是这么攒出 3 条鬼
               记录的）。`restore = true` 是「开机还原」，那种失败故意留着下次再试
               （理由见 `restore_peeks` 里的注释），这里不碰。 */
            if !restore {
                {
                    let mut g = peeks().lock().unwrap_or_else(|x| x.into_inner());
                    g.retain(|r| r.label != rec.label);
                }
                save_peeks();
            }
            return Err(format!("无边框窗口创建失败：{e}"));
        }
    };
    peek_square_corners(&win);
    /* ★ P7：原尺寸那条把**物理像素**钉死（理由同上面复用路径那一段）。
       必须放在 `place_peek_window` **之前**：非 `place` 的那一支会
       `peek_center_on_cursor` 按 `outer_size()` 算居中，尺寸没定就没法居中。 */
    if let Some((pw, ph)) = phys {
        let _ = win.set_size(tauri::PhysicalSize::new(
            pw.max(1.0) as u32,
            ph.max(1.0) as u32,
        ));
    }
    perf_tick(&rec.label, "build_ok");
    place_peek_window(&win, &rec, restore);
    attach_peek_events(&win, &rec.label);
    // 位置/尺寸变了就记下来（下次开机原地还原）
    if let Ok(pos) = win.outer_position() {
        peek_touch(&rec.label, |r| {
            r.x = pos.x;
            r.y = pos.y;
        });
    }
    perf_tick(&rec.label, "spawn_done");
    /* 兜底：前端如果没能报到 ready（脚本报错 / 图片解码失败），3.5 秒后自己显示出来 ——
       否则用户按了键却"什么都没发生"，比闪一下黑更糟。 */
    let w2 = win.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(3500));
        if !w2.is_visible().unwrap_or(false) {
            let _ = w2.show();
            let _ = w2.set_focus();
        }
    });
    Ok(())
}

/// 开一扇无边框看图窗口（素材）。`ids` 是这次浏览的整个集合。
///
/// **必须是 `async fn`**：同步命令跑在主线程上，而 `WebviewWindowBuilder::build()` /
/// `set_size()` 又要回主线程执行 —— 于是它们等自己，自死锁（见 WORKLOG §14.3）。
#[tauri::command]
async fn am_peek_open(
    app: AppHandle,
    state: State<'_, AppState>,
    ids: Vec<i64>,
    index: usize,
    long_edge: Option<f64>,
) -> Result<(), String> {
    let t_in = perf_now_ms();
    if ids.is_empty() {
        return Err("没有可看的素材".into());
    }
    /* 只取**这一张**。以前会把最多 600 个 id 全查一遍再拼 `PeekItem`，
       可建窗时只塞了 `items[i]` 一条（见 `peek_boot_json`）—— 那 599 条纯属白查。 */
    let want = ids[index.min(ids.len() - 1)];
    let item = {
        let a = lock(&state);
        peek_item_of_asset(&a, want)
    };
    let t_items = perf_now_ms();
    let Some(item) = item else {
        return Err("这张素材已经不在库里了".into());
    };
    let (label, reuse) = take_peek_label(&app);
    /* ★ T3：前端传上来的 `long_edge` **不参与**尺寸计算，一律用哨兵（= 原尺寸）。
       为什么不可信：它来自 `localStorage["am.peek.longEdge"]`（App.tsx 的 `openPeek`），
       而**前端已经没有任何地方写这个键了** —— 342 时代存下的值会跟着升级一直留着，
       服务端分不清它是"用户上次放大到的长边"还是"两年前的一条残留"。
       owner 2026-12-11 的规则是"**任何情况下**的贴图都先按原始尺寸"，所以这里按哨兵走。
       参数保留是为了不动 IPC 签名（`peekOpen` / 白名单都还认它），只留一行日志备查。 */
    if let (Some(d), Some(le)) = (LOG_DIR.get(), long_edge) {
        log_runtime(
            d,
            &format!("peek open 忽略 long_edge={le}（贴图一律先按原始尺寸）"),
        );
    }
    let rec = PeekRecall {
        label,
        kind: "asset".into(),
        path: item.path.clone(),
        gid: want,
        long_edge: PEEK_LONG_EDGE,
        ..Default::default()
    };
    peeks().lock().unwrap_or_else(|e| e.into_inner()).push(rec.clone());
    save_peeks_soon();
    perf_mark(&rec.label, "ipc_in", t_in);
    perf_mark(&rec.label, "ipc_items", t_items);
    perf_tick(&rec.label, "ipc_rec");
    spawn_peek(&app, item, rec, false, reuse).await
}

/// 前端把图画上去了 → 现在显示窗口（首帧已经就绪，不会闪黑）
#[tauri::command]
async fn am_peek_ready(win: Window) -> Result<(), String> {
    let label = win.label().to_string();
    perf_tick(&label, "ready_in");
    win.show().map_err(|e| e.to_string())?;
    let _ = win.set_focus();
    perf_tick(&label, "shown");
    /* show / 拿焦点同样会让系统把窗口描边再画一遍，这里补最后一刀。 */
    #[cfg(windows)]
    if let Ok(h) = win.hwnd() {
        peek_square_corners_hwnd(h.0 as isize);
    }
    Ok(())
}

/// 缩放窗口（连窗口一起缩放，锚定中心）
#[tauri::command]
async fn am_peek_zoom(win: tauri::Window, step: f64) -> Result<(), String> {
    if !(0.5..=2.0).contains(&step) {
        return Err("缩放步长不合法".into());
    }
    /* **客户区**而不是外框：`outer_size` 含系统描边，DWM 描边哪怕只 1px，
       每次缩放都把它算进"图"的尺寸里，几次之后内容盒就比图宽/高几像素，
       `object-fit` 于是留出四条透明缝 —— 表现就是"放大后四个角又有边框"。
       `set_size` 设的本来就是客户区，这里配套用 `inner_*` 口径才对得上。 */
    let size = win.inner_size().map_err(|e| e.to_string())?;
    let pos = win.inner_position().map_err(|e| e.to_string())?;
    let scale = win.scale_factor().map_err(|e| e.to_string())?;

    /* 缩放的是「图」，不是整扇窗：先把四周的发光边减掉，缩完再加回去，
       这样滚轮缩放时那一圈渐变不会跟着变胖变瘦。 */
    let g = (PEEK_GLOW * scale).round();
    let mut w = (size.width as f64 - 2.0 * g).max(8.0) * step;
    let mut h = (size.height as f64 - 2.0 * g).max(8.0) * step;
    let long = w.max(h);
    let min = PEEK_MIN_EDGE * scale;
    let max = PEEK_MAX_EDGE * scale;
    let k = if long < min {
        min / long
    } else if long > max {
        max / long
    } else {
        1.0
    };
    w = (w * k).round().max(24.0);
    h = (h * k).round().max(24.0);
    let (ww, wh) = (w + 2.0 * g, h + 2.0 * g);
    let nx = (pos.x as f64 + (size.width as f64 - ww) / 2.0).round();
    let ny = (pos.y as f64 + (size.height as f64 - wh) / 2.0).round();
    win.set_size(tauri::PhysicalSize::new(ww, wh)).map_err(|e| e.to_string())?;
    win.set_position(tauri::PhysicalPosition::new(nx, ny)).map_err(|e| e.to_string())?;
    /* 缩放改了几何 → 系统描边会回来，补一刀（和 spawn_peek 里同一个理由）。 */
    #[cfg(windows)]
    if let Ok(h) = win.hwnd() {
        peek_square_corners_hwnd(h.0 as isize);
    }
    peek_touch(win.label(), |r| {
        r.long_edge = (w.max(h) / scale).round();
        r.x = nx as i32;
        r.y = ny as i32;
    });
    Ok(())
}

/// 换图时按新图比例改窗口尺寸（长边保持当前大小，中心不动）
#[tauri::command]
async fn am_peek_ratio(win: tauri::Window, w: u32, h: u32) -> Result<(), String> {
    let size = win.outer_size().map_err(|e| e.to_string())?;
    let pos = win.outer_position().map_err(|e| e.to_string())?;
    let scale = win.scale_factor().map_err(|e| e.to_string())?;
    let g = (PEEK_GLOW * scale).round();
    /* `peek_size_for` 收的是**逻辑**长边，这里减掉发光边、再按 scale 折回逻辑 */
    let long = ((size.width.max(size.height) as f64 - 2.0 * g) / scale).max(24.0);
    let (nw, nh) = peek_size_for(w, h, long);
    let (nw, nh) = (nw * scale + 2.0 * g, nh * scale + 2.0 * g);
    let nx = (pos.x as f64 + (size.width as f64 - nw) / 2.0).round();
    let ny = (pos.y as f64 + (size.height as f64 - nh) / 2.0).round();
    /* ★ 比例校正也是"改几何"的一条路：**长图 onLoad 就会走到这里**。
       不夹位置的话，窗口按中心缩放之后可能有一半滑到屏幕外（长图本来就高），
       用户接着拖它就会遇到和超大窗口一样的"弹回"。 */
    let mons = win.available_monitors().unwrap_or_default();
    let (nx, ny) = peek_clamp_pos(&mons, nx, ny, nw, nh);
    win.set_size(tauri::PhysicalSize::new(nw.round(), nh.round())).map_err(|e| e.to_string())?;
    win.set_position(tauri::PhysicalPosition::new(nx as i32, ny as i32))
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// 贴图窗**自己拖**（位置由前端算，这里只负责设）。
///
/// 为什么弃用 `data-tauri-drag-region`：系统拖动走 `WM_NCLBUTTONDOWN(HTCAPTION)`，
/// Windows 会顺手做 Aero Snap —— 拖到屏幕顶边就吸附在 `y=0`，再往上一点都动不了。
/// 真机实测（`tools/_peek_move_probe.py`，同一扇窗两种姿势）：
/// `SetWindowPos` 能把它放到 `y=-300`，而用鼠标往上拖只能停在 `y=0` ——
/// 窗口本身没问题，是系统拖动按住了它。贴图是"随手一放"的东西，必须能拖出屏幕边缘。
///
/// 但**不允许整块拖丢**：至少留 `keep` 像素在屏内，否则用户连 Esc 都找不到它。
#[tauri::command]
async fn am_peek_move(win: tauri::Window, x: i32, y: i32) -> Result<(), String> {
    let mons = win.available_monitors().unwrap_or_default();
    let sc = win.scale_factor().unwrap_or(1.0);
    let (w, h) = win
        .outer_size()
        .map(|s| (s.width as f64, s.height as f64))
        .unwrap_or((0.0, 0.0));
    let (nx, ny) = peek_keep_visible(&mons, x as f64, y as f64, w, h, 80.0 * sc);
    win.set_position(tauri::PhysicalPosition::new(nx as i32, ny as i32))
        .map_err(|e| e.to_string())
}

/// 当前窗口位置（物理像素）—— 前端拖动要拿它当基准。
#[tauri::command]
fn am_peek_pos(win: tauri::Window) -> Option<(i32, i32)> {
    win.outer_position().ok().map(|p| (p.x, p.y))
}

/// 关掉这扇贴图（用户主动关 = 从存档里删掉，下次开机不再回来）
/// **销毁 ≠ 撕掉**：窗口留着藏起来当热备，下一次贴图直接复用（省掉建窗 + 加载前端的
/// 200ms+，见 `PEEK_SPARE` 的注释）。已经有热备 / 正在退出 / 窗口已经没了才真销毁。
#[tauri::command]
async fn am_peek_close(win: tauri::Window) -> Result<(), String> {
    let label = win.label().to_string();
    perf_tick(&label, "close_in");
    peek_forget(&label);
    let app = win.app_handle().clone();
    if !QUITTING.load(Ordering::SeqCst) && app.get_webview_window(&label).is_some() {
        peek_into_spare(&app, &label);
        return Ok(());
    }
    win.close().map_err(|e| e.to_string())
}

/// 复用窗 mount 时来拉一次 boot（`peek:swap` 事件如果比前端监听器早到就会落空）。
/// 不是复用窗就返回 `None`，前端原地不动。
#[tauri::command]
fn am_peek_boot(win: Window) -> Option<serde_json::Value> {
    peek_boots()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(win.label())
        .cloned()
}

fn peek_forget(label: &str) {
    {
        let mut g = peeks().lock().unwrap_or_else(|e| e.into_inner());
        g.retain(|r| r.label != label);
    }
    save_peeks();
}

#[tauri::command]
async fn am_peek_top(win: tauri::Window, on: bool) -> Result<bool, String> {
    win.set_always_on_top(on).map_err(|e| e.to_string())?;
    peek_touch(win.label(), |r| r.top = on);
    Ok(on)
}

/// 不透明度（Ctrl+滚轮）。窗口是真透明的，所以这里只是让前端把画布调淡，
/// 存档里记一份，下次恢复还是这个浓度。
#[tauri::command]
fn am_peek_opacity(win: tauri::Window, v: f64) -> Result<(), String> {
    let v = v.clamp(0.15, 1.0);
    peek_touch(win.label(), |r| r.opacity = v);
    Ok(())
}

/// 窗口里换了图（←/→）：把存档指向新文件，重启后还原的是最后看到的那张
#[tauri::command]
fn am_peek_track(win: tauri::Window, path: String, gid: i64) {
    peek_touch(win.label(), |r| {
        r.path = path;
        r.gid = gid;
        r.kind = if gid > 0 { "asset".into() } else { "file".into() };
    });
}

/// 开机/启动恢复上次没关的贴图
async fn restore_peeks(app: AppHandle) {
    let mut list = load_peeks();
    if list.is_empty() {
        return;
    }
    /* ★ R2：旧存档迁移（342 → 原尺寸）。放在这里而不是 `load_peeks` 里面，因为
       迁完要**落盘**，而落盘走 `save_peeks()`（读的是 `PEEKS` 全局）—— 此刻全局
       还是空的，在 `load_peeks` 里落盘会把存档写成一张空表。
       这个函数结尾本来就有一句 `save_peeks()`（把 alive 写回），迁移后的值跟着它
       一起落盘，不需要再存第二次。 */
    let migrated = peek_migrate_legacy_long_edge(&mut list, peek_size_is_fixed(&app));
    if migrated > 0 {
        if let Some(d) = LOG_DIR.get() {
            log_runtime(
                d,
                &format!("peek migrate legacy long_edge={PEEK_LEGACY_LONG_EDGE} -> original n={migrated}"),
            );
        }
    }
    {
        let mut g = peeks().lock().unwrap_or_else(|e| e.into_inner());
        g.clear();
    }
    // 标签序号要从已有存档之后接着走，否则新开的窗口会和恢复的撞 label
    let mut max_seq = 0u64;
    for rec in &list {
        if let Some(n) = rec.label.strip_prefix("peek-").and_then(|x| x.parse::<u64>().ok()) {
            max_seq = max_seq.max(n);
        }
    }
    PEEK_SEQ.store(max_seq + 1, Ordering::Relaxed);

    /* 还原失败的记录**留在 peeks.json 里**，不删除。
       为什么：原来这里只把成功建窗的记录写回去，失败的（缓存 png 被清理、盘没插、
       文件被移走）就永久消失了 —— 用户看到的是"昨天贴着的参考图今天开机就没了"，
       连解释都没有。留着它下次开机再试一次，代价只是 json 里多一行。
       真要丢掉，只能由用户在界面上关掉那扇窗（那是 window-destroyed 那条路）。 */
    let mut alive: Vec<PeekRecall> = Vec::new();
    let mut failed: Vec<(String, String)> = Vec::new();
    for rec in list {
        let Some(item) = recall_to_item(&app, &rec) else {
            let why = if !Path::new(&rec.path).is_file() {
                "找不到文件（被移动/删除，或盘没插）"
            } else {
                "格式不能直接贴（非位图）"
            };
            failed.push((rec.path.clone(), why.to_string()));
            alive.push(rec);
            continue;
        };
        match spawn_peek(&app, item, rec.clone(), true, false).await {
            Ok(_) => alive.push(rec),
            Err(e) => {
                failed.push((rec.path.clone(), format!("建窗失败：{e}")));
                alive.push(rec);
            }
        }
    }
    {
        let mut g = peeks().lock().unwrap_or_else(|e| e.into_inner());
        *g = alive;
    }
    save_peeks();
    if let Some(d) = LOG_DIR.get() {
        for (p, why) in &failed {
            log_runtime(d, &format!("peek restore failed: {p} —— {why}"));
        }
        log_runtime(
            d,
            &format!(
                "peeks restored: {} failed: {}",
                peeks().lock().map(|g| g.len()).unwrap_or(0) - failed.len(),
                failed.len()
            ),
        );
    }
}

/* ---------------- 灵感板（标签 → 无限画布，照 PureRef） ----------------

   一个标签 = 一块板。板是**无边界画布**：图可以随便摆，画布跟着拖，滚轮缩放，
   不存位置（这是临时视图，不是文档 —— 重启不开，和 PureRef 的 .pur 文件不是一回事）。
   要做成"存下来 + 重启还原"就得先有 board 表，等 owner 明确要再加。 */

/// 一块板最多放多少张。2000 张 1024 档缩略图在 WebView2 里还能拖动得动，
/// 再多就开始掉帧；超出的部分不是悄悄丢掉，窗口里会写明"只放了前 N 张"。
const BOARD_MAX: usize = 2000;
static BOARD_SEQ: AtomicU64 = AtomicU64::new(1);
/* CDP 调试参数（`AM_CDP=1` 时才挂）。**凡是多开的窗口都要带同一串**：
   WebView2 的 additional browser args 是 **environment 级**的，主窗带了、新窗不带，
   创建直接失败（实测灵感板报 `0x8007139F 组或资源的状态不是执行请求操作的正确状态`）。
   发布路径不设这个环境变量，行为不变。 */
const CDP_ARGS: &str = "--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection --remote-debugging-port=9222";

/// **所有** WebView 窗口统一从这里过一道，别在各自建窗处手抄 if。
///
/// 为什么要有这个函数：`additional_browser_args` 是 **WebView2 environment 级**的，
/// 主窗带了 `--remote-debugging-port`、新窗不带，建窗直接被拒 ——
/// `0x8007139F 组或资源的状态不是执行请求操作的正确状态`（坑表 #42）。
/// 2026-11-21 又栽了一次：灵感板记得带，**贴图窗（spawn_peek）漏了**，于是
/// CDP 会话里中键 / 工具栏 / 快捷键三条贴图入口全报「无边框窗口创建失败」，
/// 用户看到的就是"贴图整个坏了"。同一个坑不该踩第三遍，所以收成一个入口。
fn cdp_win<'a, R: tauri::Runtime, M: tauri::Manager<R>>(
    b: tauri::WebviewWindowBuilder<'a, R, M>,
) -> tauri::WebviewWindowBuilder<'a, R, M> {
    /* 0.5.7：WebView2 用户数据目录挂到 `data\webview`（和主窗同一个）。
       为什么**每个**窗口都要挂：profile 不同 = localStorage 不同分区 ——
       贴图窗就再也读不到主窗记的 `am.peek.longEdge`，贴图会从"上次的长边"退回默认值。
       主窗先建、这里跟着走，同一个目录在 WebView2 里就是同一个环境，不会多开浏览器进程。
       探针失败（目录被占 / 只读）时返回 None → 走 WebView2 默认位置，窗口照常建。 */
    let b = match webview_data_dir() {
        Some(d) => b.data_directory(d),
        None => b,
    };
    if std::env::var("AM_CDP").as_deref() == Ok("1") {
        b.additional_browser_args(CDP_ARGS)
    } else {
        b
    }
}

/// label → 标签名。同一个标签重复点「打开灵感板」不该开第二块，聚焦已有那块。
static BOARD_TAGS: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();

fn board_tags() -> &'static Mutex<HashMap<String, String>> {
    BOARD_TAGS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 同时最多留几块灵感板窗。
///
/// **为什么是 6**（owner 2026-12-11 定）：板窗「最小化」是 `hide()`，**不销毁
/// webview**（见 `am_board_hide`）—— 每一块板背后都是一个独立的 WebView2 渲染进程，
/// 实测 40–90 MB。没有上限时开 10 块就常驻 0.5–0.9 GB，而这是"随手拖几块对着看"
/// 的工具，不该按浏览器标签页的用法吃内存。6 块 ≈ 0.3–0.5 GB 是能接受的上限；
/// 再多一块就淘汰最久没用的那块（它下次点标签会重开，`boot` 会重新拉数据）。
const BOARD_MAX_WINDOWS: usize = 6;

/// label → **最后使用时间**（LRU 的账）。
///
/// 为什么另开一张表，不塞进 `BOARD_TAGS`：那张表是"label ↔ key"的映射，
/// 好几个只读调用方（`deliver_targets` / `board_label_of_key`）都靠它，
/// 往里加一个会变的时间戳等于让"我只要 key"的调用方也跟着锁到写操作。
///
/// 记账点必须覆盖三种"用过"：新建（`spawn_board`）、聚焦（`Focused(true)`）、
/// 收起（`am_board_hide`）—— **收起也算用过**，否则"刚收起来的板"会立刻变成
/// 最旧的一块，下次开新板就被关掉，用户再点标签发现画布摆位全没了。
static BOARD_LRU: OnceLock<Mutex<HashMap<String, std::time::Instant>>> = OnceLock::new();

fn board_lru() -> &'static Mutex<HashMap<String, std::time::Instant>> {
    BOARD_LRU.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 记一次"这块板刚被用过"。**只拿 `BOARD_LRU` 的锁，转瞬即放**。
///
/// ⚠ 它会被窗口事件回调（`Focused(true)`）调用，而那些回调可能在 `show()` /
/// `set_focus()` **同步**栈里跑 —— 所以任何"正握着 `BOARD_TAGS`"的地方都不许调它
/// 之后再去关窗（std Mutex 不可重入，见 `close_aux_windows` 的注释）。
fn board_touch(label: &str) {
    board_lru()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(label.to_string(), std::time::Instant::now());
}

/// 板窗没了就从 LRU 账上抹掉（与 `BOARD_TAGS` 的 `Destroyed` 处理成对）。
fn board_forget(label: &str) {
    board_lru()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(label);
}

/// 选一块要淘汰的板窗 —— **纯函数**，这一节唯一需要被钉死的东西。
///
/// `entries` = 要计数的全部板，**含正在新建的这一块**（它还没进系统，但马上要占一个
///            渲染进程，所以必须计入总数）；
/// `keep`    = 不许动的 label（正在新建的那块 + 当前聚焦的那块 + 同 key 的残留）。
///
/// 规则：
/// ① 总数 ≤ `max` → 不淘汰。6 块及以下正好在预算里，一块都不该被关；
/// ② 超过 `max` → 淘汰"最后使用时间最早"的一块；同分按 label 字典序，
///    同样的输入永远给同一个答案（可测、可复现，不靠 HashMap 的迭代顺序）；
/// ③ 候选被 `keep` 排除空了 → 不淘汰。宁可暂时多留一块，也不能关掉用户正看着的那块。
fn board_pick_evict(
    entries: &[(String, std::time::Instant)],
    max: usize,
    keep: &[&str],
) -> Option<String> {
    if entries.len() <= max {
        return None;
    }
    entries
        .iter()
        .filter(|(l, _)| !keep.iter().any(|k| k == l))
        .min_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)))
        .map(|(l, _)| l.clone())
}

/// 新建一块板之前算一次：要不要关掉旧的一块。返回**要 `close()` 的 label**。
///
/// 只在 `spawn_board` 的**新建**分支调用（复用不触发：复用不增加内存，只记账）。
///
/// 锁纪律（本文件的老坑，`close_aux_windows` 那一节写得很清楚）：
/// · 这里只把 `BOARD_LRU` 拍一张快照，**拍完立刻放锁**；
/// · 真正 `close()` 由调用方在锁外做 —— close 会触发那块板的 `Destroyed` 回调，
///   回调里要拿 `BOARD_TAGS` / `BOARD_LRU`，持锁 close 就是自己等自己。
fn board_evict_candidate(app: &AppHandle, new_label: &str, key: &str) -> Option<String> {
    let entries: Vec<(String, std::time::Instant)> = {
        let mut lru = board_lru().lock().unwrap_or_else(|e| e.into_inner());
        /* 新建的这块先记账（"刚开"= 最近使用）；它同时也要进 `keep`，见下 */
        lru.insert(new_label.to_string(), std::time::Instant::now());
        lru.iter().map(|(l, t)| (l.clone(), *t)).collect()
    };
    /* 当前聚焦的板：只从系统问（`is_focused()` 是 WM_ACTIVATE 的账），问不到就当没有。
       排除它的理由：用户正看着那块板，关掉它比"多留一块"更糟。 */
    let focused: Option<String> = app
        .webview_windows()
        .into_iter()
        .find(|(l, w)| l.starts_with("board") && w.is_focused().unwrap_or(false))
        .map(|(l, _)| l);
    /* 同一个 key 的残留（上一块正在销毁 / 极端并发开同一块板）：也不许挑它。
       正常情况下它是 None —— 这条是防"点一下标签，刚开的那块被自己顶掉"。 */
    let same_key: Option<String> = board_label_of_key(key).filter(|l| l != new_label);
    let keep: Vec<&str> = [Some(new_label), focused.as_deref(), same_key.as_deref()]
        .into_iter()
        .flatten()
        .collect();
    board_pick_evict(&entries, BOARD_MAX_WINDOWS, &keep)
}

/// 主程序退出时，把所有**附属窗口**一起关掉：灵感板（`board-N`）与贴图窗（`peek-N`）。
///
/// 为什么要有这个：Tauri 的退出条件是"最后一个窗口关闭"。主窗口点叉号（且没开
/// 「关闭到托盘」）时，只要还有一块板或一张贴图活着，进程就不退 —— 任务栏里留着
/// 几个没有主程序、也点不出功能的小窗，用户看到的就是"关掉了但没退"。
/// 板子更彻底：它的 key 来自主库的标签 / 分组 / 快照，没有主窗口既刷新不了也回不去。
///
/// 为什么直接遍历 `webview_windows()` 而不再查 `BOARD_TAGS`：贴图窗是 `PEEK_SEQ`
/// 现编号的，根本没有注册表；而且 `close()` 会触发各窗 `Destroyed` 回调再去拿
/// `BOARD_TAGS` 的锁，持锁遍历会死锁（std Mutex 不可重入）。所以先拷 label 再关。
///
/// 只关这两类：`snip` 是截图会话自己的覆盖层，由会话结束流程销毁，不在这里抢。
fn close_aux_windows(app: &AppHandle) {
    let labels: Vec<String> = app
        .webview_windows()
        .keys()
        .filter(|l| l.starts_with("board") || l.starts_with("peek"))
        .cloned()
        .collect();
    for l in labels {
        if let Some(w) = app.get_webview_window(&l) {
            let _ = w.close();
        }
    }
}

/* ---------------- 退出（0.5.7） ----------------

   以前的问题：主窗关掉以后托盘图标还在、`tray-menu` 这个隐藏窗口也活着，
   Tauri 的退出条件是"最后一个窗口关闭"，于是进程永远留着 —— 用户看到的是
   「关掉了但任务管理器里还有一个 assetmanager.exe」。

   现在三个入口（主窗叉号 / 托盘「退出软件」/ 更新重启）统一走 `exit_app()`。

   0.5.7 起**叉号不再弹「退出？」确认框**（owner 2026-11-23：「默认时直接退出程序，
   设置页面可以设置是否关闭到托盘」）：托盘「退出软件」= 直接退；叉号看偏好
   `close_to_tray` —— 开 = 收进托盘，关（默认）= 直接退。 */

/// **唯一**的真退出出口。
///
/// 为什么不能只 `app.exit(0)`：托盘图标、隐藏的 `tray-menu`、启动页、截图覆盖层
/// 只要还有一个活着，进程就可能被吊住（托盘图标尤其：通知区会残留一个点不动的空图标）。
/// 这里显式收干净，`RunEvent::Exit` 里再补一层 `process::exit` 兜底。
pub(crate) fn exit_app(app: &AppHandle) {
    // 先立旗：贴图窗被销毁时**不许**把存档删掉（下次启动要还原）
    QUITTING.store(true, Ordering::SeqCst);
    log_runtime_opt("quit: exit_app");
    /* 插件是子进程：不主动停掉就会变成孤儿（关掉软件后它还在后台跑、还占着端口）。
       放在最前面：先停子进程，再关窗口 —— 反了的话子进程继承的管道句柄会把退出拖住。 */
    plugins::stop_all();
    /* AM-0042：面板的本地回环服务也要收 —— 它没有子进程，但不收就会在退出过程中
       继续 accept（线程还活着），把「该退不退」那一类问题再拖出来。 */
    workshop::stop_panel_server();
    close_aux_windows(app);
    // 托盘图标不摘掉，通知区会留一个空壳图标，直到鼠标扫过才消失
    let _ = app.remove_tray_by_id("am-tray");
    // 其余窗口（启动页 / 托盘菜单 / 截图覆盖层）一起关：留着任何一个都够吊住进程
    for (label, w) in app.webview_windows() {
        if label != "main" {
            let _ = w.close();
        }
    }
    app.exit(0);
    /* 最后一道保险：极少数情况下（WebView2 子进程没收干净 / 某个窗口拒绝销毁）
       事件循环可能迟迟不吐 `RunEvent::Exit`，进程就一直挂着。3 秒后无条件退 ——
       用户已经点了叉号 / 托盘「退出软件」，没有任何理由让他在任务管理器里再手动结束一次。 */
    std::thread::spawn(|| {
        std::thread::sleep(std::time::Duration::from_secs(3));
        std::process::exit(0);
    });
}

#[derive(Clone, Serialize)]
struct BoardItem {
    id: i64,
    src: String,
    w: u32,
    h: u32,
    name: String,
    /// 复制原文件用（右键菜单）
    path: String,
    /// 动图（gif / apng / webp）：板上**默认静止**，指针停上去才换原图播
    anim: bool,
    /// 原文件地址（`px=0` 直吐原始字节，不进解码管线）：动图靠它才动得起来
    raw: String,
}

/// 动图候选：只看扩展名。真正的帧数要解码才知，这里只决定"值不值得挂原图" ——
/// 静态 webp 多请求一次原图也没什么代价（还是本地文件，不进缓存）。
fn anim_ext(path: &str) -> bool {
    let ext = Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    matches!(ext.as_str(), "gif" | "apng" | "webp")
}

/// 板窗的缩略图档位：按**这块板的总数**选档，不是按单张的显示尺寸选。
///
/// 为什么必须按张数选（2026-12-08）：板窗默认 `fitTo()` 把整块板缩进 450×325 的窗口里，
/// 也就是**所有 tile 都在视口内 → 每个 tile 都真的挂了 `<img>`**，而每个 tile 实际只占
/// 40–200 CSS px。一律给 1024 档 = 每张解码约 3.7 MB 位图去显示 100px：200 张的板
/// 就要 740 MB，`BOARD_MAX = 2000` 的板 7–8 GB，渲染进程直接被 OOM 杀掉。
/// 主库网格早就按 256/384/512 分档（`app/src/components/Views.tsx` 的档位表），
/// 只有板子没跟上。实测（headless Edge + 60 张 1024² PNG）：px=1024 → 1196 MB，
/// px=320 → 976 MB，差 220 MB ≈ 3.7 MB/张。
///
/// 分档口径：小板（≤24 张）窗里能看到 3–4 倍放大，保留 1024；中板用 512；
/// 再大的板每张本来就只有几十像素，384 已经过剩（384 档的图放大 2 倍仍清晰）。
fn board_px_for(n: usize) -> u32 {
    match n {
        0..=24 => 1024,
        25..=80 => 512,
        _ => 384,
    }
}

/// 上板条目统一在这里拼 URL：`src` 是缩略图（静止用，档位由 `board_px_for` 定），
/// `raw` 是原文件（动图悬停用）。以前四处各写一份，改档位就会漏一处。
fn board_item(
    id: i64,
    mtime: i64,
    w: u32,
    h: u32,
    name: String,
    path: String,
    px: u32,
) -> BoardItem {
    BoardItem {
        id,
        src: format!("http://thumb.localhost/{id}?px={px}&r={mtime}"),
        raw: format!("http://thumb.localhost/{id}?px=0&r={mtime}"),
        anim: anim_ext(&path),
        w,
        h,
        name,
        path,
    }
}

/* 0.8：原来这里还有 `board_items_q`（按 AssetQuery 循环分页）与 `board_items_coll`。
   分类统一成 shelf 之后，上板只走"取 gid → 点查素材"一条路（见下面的
   `board_items_of_shelf` / `board_items_gids`），那两套实现一起删了。 */

/// 按**分类**取全量素材（灵感板用它）。
///
/// 0.8 的入口只剩一条：分类成员都在 `shelf_items`（身份是 gid），
/// 先把 gid 取出来，再按 `ids` + `libs` 交给 `App::list` 拼出 AssetQuery ——
/// 旧实现靠 `AssetQuery.tag`（标签名 → 库内 tag_id）那条路已经随旧模型删掉了。
///
/// 规则型（`kind='rule'`）没有成员行：按规则**现算**（`RuleQuery::page`，逐库），
/// 与 `shelf_io::export_json` 的物化口径一致（只是这里不写文件）。
fn board_items_of_shelf(app: &App, shelf_id: i64) -> Result<(Vec<BoardItem>, usize), String> {
    /* AM081-530②：打开这块板时顺手清掉本分类对应的孤儿摆位（成员已不在 `shelf_items`
       的 board_items 行）。只动这个分类自己的板 key；规则型跳过。 */
    let pruned = ShelfStore::prune_board_orphans(app.shelf_db(), shelf_id)?;
    if pruned > 0 {
        log_runtime_opt(&format!("board open shelf #{shelf_id} prune board_items {pruned}"));
    }
    let page = am_core::shelf_resolve::resolve_page(app.shelf_db(), app, shelf_id, None, BOARD_MAX)?;
    let wanted: Vec<i64> = page.items.iter().filter_map(|i| i.gid).collect();
    board_items_gids(app, &wanted)
}

/// 按标签名开板（`tag:参考` 这种老 key）：先按名字找那个 `kind='tag'` 的分类。
///
/// 找不到就返回空 —— 空标签也允许开板（板的第二个用法是"往空画布上粘图"，
/// Ctrl+V 会把它存进截图目录并打上这个标签）。
fn board_items(app: &App, tag: &str) -> Result<(Vec<BoardItem>, usize), String> {
    let id: Option<i64> = app
        .shelf_db()
        .query_row(
            "SELECT id FROM shelves WHERE kind = 'tag' AND name = ?1",
            [tag],
            |r| r.get(0),
        )
        .ok();
    match id {
        Some(id) => board_items_of_shelf(app, id),
        None => Ok((Vec::new(), 0)),
    }
}

/// 一批 gid → 板上的条目（顺序按调用方给的顺序：分类的 `seq` 就是用户看到的顺序）。
fn board_items_gids(app: &App, gids: &[i64]) -> Result<(Vec<BoardItem>, usize), String> {
    let total = gids.len();
    let cap = gids.len().min(BOARD_MAX);
    let mut rows_all: Vec<(i64, i64, u32, u32, String, String)> = Vec::with_capacity(cap);
    /* 分成小块点查（每块 500）：一次查 10 万个 id 会撞 SQLite 的变量上限，
       也会让"先取回来再拼 URL"这件事白白多占内存。 */
    for chunk in gids[..cap].chunks(500) {
        let assets = app.assets_by_ids(chunk)?;
        // assets_by_ids 返回的顺序不保证与入参一致 → 按入参顺序对齐
        for g in chunk {
            if let Some(a) = assets.iter().find(|a| a.id == *g) {
                let (w, h) = (
                    a.width.unwrap_or(0).max(0) as u32,
                    a.height.unwrap_or(0).max(0) as u32,
                );
                rows_all.push((a.id, a.mtime, w, h, a.name.clone(), a.path.clone()));
            }
        }
    }
    let px = board_px_for(rows_all.len());
    let mut out: Vec<BoardItem> = Vec::with_capacity(rows_all.len());
    for (id, mtime, w, h, name, path) in rows_all {
        out.push(board_item(id, mtime, w, h, name, path, px));
    }
    Ok((out, total))
}

/// 开一块灵感板。同一个标签已经开着就直接聚焦，不重复开。
/// 开一块灵感板窗口（**标签板 / 快照板共用**）。
/// `key` 是去重键（`tag:参考` / `snap:12`）：同一个键已经开着就聚焦，不再开第二块。
/// `boot` 原样塞进新窗口的 `window.__AM_BOARD__`，前端 `Board.tsx` 只从那里读一切。
fn spawn_board(
    app: &AppHandle,
    key: &str,
    title: &str,
    boot: serde_json::Value,
) -> Result<(), String> {
    /* **先把 label 拷出来，放锁之后再动窗口。** `show` / `set_focus` 会同步派发
       窗口事件（`Focused(true)` 要记 LRU、`Destroyed` 还要拿 `BOARD_TAGS`），
       持着 `BOARD_TAGS` 调它们就是自己等自己 —— 这与 `close_aux_windows` 那条
       "先拷 label 再关"是同一条纪律（std Mutex 不可重入）。 */
    let reuse: Option<String> = {
        let map = board_tags().lock().unwrap_or_else(|e| e.into_inner());
        map.iter()
            .find(|(_, k)| k.as_str() == key)
            .map(|(label, _)| label.clone())
    };
    if let Some(label) = reuse {
        if let Some(w) = app.get_webview_window(&label) {
            let _ = w.unminimize();
            let _ = w.show();
            let _ = w.set_focus();
            /* 聚焦即最近使用：不记这一笔的话，"点标签把板拉回来"不算使用，
               下一块新板一开，它就会被当成最旧的那块淘汰掉。 */
            board_touch(&label);
            /* show / 聚焦之后系统会把 DWM 描边和任务栏按钮都"恢复"一遍 ——
               「收起」再从标签开回来走的正是这条路，所以这里必须补一刀。 */
            peek_square_corners(&w);
            return Ok(());
        }
    }
    let label = format!("board-{}", BOARD_SEQ.fetch_add(1, Ordering::Relaxed));
    /* 设计稿 v1.3：灵感板跟随软件主题 —— 主窗当前主题塞进 boot，前端 Board.tsx 设 data-theme */
    let mut boot = boot;
    if let Some(obj) = boot.as_object_mut() {
        obj.insert(
            "theme".into(),
            serde_json::json!(match ui_theme() {
                1 => "light",
                _ => "dark",
            }),
        );
        /* AM-0003：**这扇窗自己的 label**。板窗要按它过滤 `board://added`（D-6）：
           Tauri 2 的 emit 是广播口径，不按 label 过滤的话"加到板 A"会让板 B 也变。
           为什么放进 boot 而不是让前端去问：板窗是独立 webview，boot 是它唯一
           一定会先拿到的东西（`window.__AM_BOARD__`），问后端要多一次 IPC 且可能晚于事件。 */
        obj.insert("label".into(), serde_json::json!(label));
    }
    /* ★ 板窗上限：**只在新建时**算一次（复用不触发。复用不增加内存，只记账）。
       必须在 `build()` **之前**算：那时新窗还没进 `webview_windows()`，焦点也还停在
       用户原来那块板上 —— 换成建完再算，"当前聚焦的那块不许淘汰"这条就不成立了。 */
    let evict = board_evict_candidate(app, &label, key);
    let script = format!("window.__AM_BOARD__ = {boot};");
    let bb = tauri::WebviewWindowBuilder::new(
        app,
        &label,
        tauri::WebviewUrl::App("index.html".into()),
    )
    .title(title)
    /* 默认 450×325（owner 2026-11-21 20:20：原 900×650 缩一倍 —— 板子是"随手看一眼"的
       临时窗口，大开反而挡屏）；最小 100×100，仍可缩成角落小图。 */
    .inner_size(450.0, 325.0)
    .min_inner_size(100.0, 100.0)
    .decorations(false)
    /* 和贴图窗同一套：真透明窗 + 关系统投影，紫色 3px 外发光由前端
       （`html.board-body` 透明 + `.board-root { inset: 3px; box-shadow }`）画在那圈边距里。
       窗口自己不画底色 —— 不透明窗连"窗外的阴影"都没有地方落。 */
    .transparent(true)
    .shadow(false)
    .resizable(true)
    /* 板子是**随手看一眼**的工具窗：不进任务栏，也不能被 Win+↓ / 系统菜单缩进任务栏。
       收起来走顶栏的最小化按钮（`am_board_hide` → hide() 到托盘），
       再用同一个标签开板时 `spawn_board` 会 unminimize + show 把它拉回来。 */
    .skip_taskbar(true)
    .minimizable(false)
    /* 默认置顶：板子是"随手拖到一边对着主窗看参考"的工具，被主窗盖住就失去意义。
       用户可以在顶栏关掉（只作用于这次窗口会话，不落盘）。 */
    .always_on_top(true)
    .center()
    .initialization_script(&script);
    /* 见 `cdp_win`：主窗带了调试参数，这块板也必须带同一串，否则窗口建不出来 */
    let win = cdp_win(bb)
        .build()
    .map_err(|e| {
        if let Some(d) = LOG_DIR.get() {
            log_runtime(d, &format!("board build FAIL {e}"));
        }
        format!("灵感板窗口创建失败：{e}")
    })?;
    board_tags()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(label.clone(), key.to_string());
    /* 无边框板窗在 Win11 上会被 DWM 自动补一圈**强调色描边**（owner 看到的紫框）。
       贴图窗早就在用这招（`peek_square_corners*`），板窗以前漏了 —— 这里补上。
       属性会被**任何一次几何变化**冲掉，所以下面的事件里还要再刷。 */
    #[cfg(windows)]
    let board_hwnd = win.hwnd().ok().map(|h| h.0 as isize);
    #[cfg(not(windows))]
    let board_hwnd: Option<isize> = None;
    if let Some(h) = board_hwnd {
        peek_square_corners_hwnd(h);
    }
    // 窗口没了就把映射清掉，否则下次点同一个键会去聚焦一个不存在的窗口
    let lbl = label.clone();
    win.on_window_event(move |ev| {
        if matches!(ev, tauri::WindowEvent::Destroyed) {
            board_tags().lock().unwrap_or_else(|e| e.into_inner()).remove(&lbl);
            /* LRU 账一起清：留着的话"死板的旧时间戳"会一直被选成淘汰对象，
               而那些 label 已经关不掉了 —— 淘汰名额白费，实际块数照样超。 */
            board_forget(&lbl);
        }
        /* 聚焦 = 最近使用（LRU 的主记账点）。用户的真实使用就是"点一下某块板"，
           而点一下只会产生这一条事件，不会有任何 IPC。 */
        if matches!(ev, tauri::WindowEvent::Focused(true)) {
            board_touch(&lbl);
        }
        /* 缩放 / 拖动 / 重新获得焦点都可能让系统把描边加回来：每次几何事件后补一刀。
           `Moved` 也刷（贴图窗同一条惯例）—— 用户拖动板窗时描边不该冒出来。 */
        if matches!(
            ev,
            tauri::WindowEvent::Resized(_)
                | tauri::WindowEvent::Moved(_)
                | tauri::WindowEvent::Focused(true)
        ) {
            if let Some(h) = board_hwnd {
                peek_square_corners_hwnd(h);
            }
        }
    });
    let _ = win.set_focus();
    /* `set_focus` 也会触发一次 DWM 重排：聚焦完再确认一次，避免一开板就带紫边 */
    if let Some(h) = board_hwnd {
        peek_square_corners_hwnd(h);
    }
    if let Some(d) = LOG_DIR.get() {
        log_runtime(d, &format!("board {label} key={key}"));
    }
    /* 淘汰：**`close()` 才是真关**（`hide()` 只是藏起来，渲染进程一个字节都不还）。
       放在 `build()` 成功之后：建失败了就什么都不淘汰，不能"旧的关了、新的没建出来"。
       失败也**不影响**刚建好的这块板 —— 上限是内存卫生，不是功能前置条件。 */
    if let Some(old) = evict {
        let got = app.get_webview_window(&old);
        let ok = match &got {
            Some(w) => w.close().is_ok(),
            None => {
                /* 窗口已经不在（回调还没跑）：账先抹掉，免得下次又选中它 */
                board_forget(&old);
                true
            }
        };
        if let Some(d) = LOG_DIR.get() {
            log_runtime(
                d,
                &format!("board evict {old}（上限 {BOARD_MAX_WINDOWS}）ok={ok}"),
            );
        }
    }
    Ok(())
}

/// 开一块标签板。同一个标签已经开着就直接聚焦，不重复开。
#[tauri::command]
async fn am_board_open(
    app: AppHandle,
    state: State<'_, AppState>,
    tag: String,
    title: Option<String>,
) -> Result<usize, String> {
    let tag = tag.trim().to_string();
    if tag.is_empty() {
        return Err("没有指定标签".into());
    }
    let (items, total) = {
        let a = lock(&state);
        board_items(&a, &tag)?
    };
    /* 空标签也开板：板子的第二个用法就是"往空画布上粘图"（Ctrl+V 会存进截图目录
       并打上这个标签）。原来这里直接报「下面还没有素材」，等于把这条路堵死了。 */
    let shown = items.len();
    let title = title.unwrap_or_else(|| format!("灵感板 · {tag}"));
    let boot = serde_json::json!({
        "board": format!("tag:{tag}"),
        "tag": tag,
        "title": title,
        "items": items,
        "more": total > shown,
        "total": total,
    });
    spawn_board(&app, &format!("tag:{tag}"), &title, boot)?;
    Ok(shown)
}

#[tauri::command]
async fn am_board_close(win: Window) -> Result<(), String> {
    win.close().map_err(|e| e.to_string())
}

/// 灵感板顶栏的「最小化」：**藏起来**，不是关掉。
///
/// 为什么不用系统最小化：板窗 `skip_taskbar(true)`，一旦缩进任务栏就找不回来了
/// （任务栏没图标）。所以走 `hide()` —— 窗口还在、WebView 还在，画布状态一点不丢；
/// 再用同一个标签开板时 `spawn_board` 的 `unminimize + show + set_focus` 会把它原样拉回来。
///
/// 只允许板窗调（`ipc_guard.rs` 的 BOARD 白名单）；这里再做一道 label 检查，
/// 防止哪天白名单写宽了把主窗藏进虚空。
#[tauri::command]
fn am_board_hide(window: tauri::WebviewWindow) -> Result<(), String> {
    let label = window.label().to_string();
    if !label.starts_with("board") {
        return Err(format!("{label} 不是灵感板窗口，不能隐藏"));
    }
    /* 收起也算"用过"：窗口还活着（`hide()` 不销毁 webview），用户随时会再点标签
       把它拉回来。不记这一笔的话，一块刚收起来的板会被当成最旧的那块，下次开新板
       就被 `close()` 掉了 —— 用户再点标签时画布摆位（`am_board_place` 存在内存里的
       那一份）跟着没了。 */
    board_touch(&label);
    window.hide().map_err(|e| e.to_string())
}

/// 灵感板顶栏的置顶开关：把**这一块**板子钉在最前面 / 放开。
/// 只改当前窗口，不写存档；失败时把系统错误原样交给前端（前端据此回滚按钮状态）。
#[tauri::command]
fn am_board_top(win: Window, on: bool) -> Result<bool, String> {
    win.set_always_on_top(on).map_err(|e| e.to_string())?;
    Ok(on)
}

/// 与 `am_board_top` 配对：问后端这块板子现在是不是置顶。
/// 前端不能只信本地默认值：窗口是新建的、用户可能刚点过，系统那边才是事实。
#[tauri::command]
fn am_board_is_top(win: Window) -> Result<bool, String> {
    win.is_always_on_top().map_err(|e| e.to_string())
}

/* ---------------- 全局命令面板（Ctrl+K，owner 2026-12-11） ----------------

   需求原话：「系统级快捷键（不用打开主页面也可以显示出来…支持搜索到分组和快照，
   并且可以双击快速打开灵感板）」。

   为什么是**一扇独立小窗**而不是主窗里的浮层：
   · 主窗可能收在托盘里（`hide()`）—— 为了弹一个面板先把整个主界面拉出来，
     正好违背"不用打开主页面"；
   · 主窗的 WebView 在"关闭到托盘"之后仍然活着，但用户如果选了「退出到托盘」以外的
     关闭策略（真关窗），主窗就没了 —— 面板必须能独立存在。

   窗口口径照灵感板：无边框 + 透明 + 置顶 + 不进任务栏 + 居中。
   失焦自动收起（Spotlight 手感），`Esc` 由前端调 `am_palette_close`。
   数据（分组 / 快照）走 `am_palette_data`，**每次唤起都重拉** —— 面板是常驻窗口，
   缓存一份就会列出已经删掉的分组。 */

const PALETTE_LABEL: &str = "palette";

/// 建面板窗（已存在就直接显示 + 唤醒）。`toggle=true` 时"已经在前面"就收起。
fn palette_show(app: &AppHandle, toggle: bool) -> Result<(), String> {
    use tauri::Emitter;
    if let Some(w) = app.get_webview_window(PALETTE_LABEL) {
        let visible = w.is_visible().unwrap_or(false);
        let focused = visible && w.is_focused().unwrap_or(false);
        if toggle && focused {
            let _ = w.hide();
            return Ok(());
        }
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
        /* 窗口是常驻的：重新唤起时前端要把输入框清空、光标回到第一行 */
        let _ = app.emit_to(PALETTE_LABEL, "palette://wake", ());
        return Ok(());
    }
    let boot = serde_json::json!({
        "theme": match ui_theme() { 1 => "light", _ => "dark" },
        "hotkey": palette_accel(app),
    });
    let script = format!("window.__AM_PALETTE__ = {boot};");
    let bb = tauri::WebviewWindowBuilder::new(
        app,
        PALETTE_LABEL,
        tauri::WebviewUrl::App("index.html".into()),
    )
    .title("AssetManager 命令面板")
    .inner_size(620.0, 440.0)
    .min_inner_size(420.0, 300.0)
    .decorations(false)
    .transparent(true)
    .shadow(false)
    .resizable(false)
    .skip_taskbar(true)
    .always_on_top(true)
    .center()
    .initialization_script(&script);
    let win = cdp_win(bb).build().map_err(|e| {
        if let Some(d) = LOG_DIR.get() {
            log_runtime(d, &format!("palette build FAIL {e}"));
        }
        format!("命令面板窗口创建失败：{e}")
    })?;
    /* 失焦即收起。**带 250ms 宽限**：窗口刚建出来时系统会先给一次 Focused(false)
       （创建 → 显示 → 聚焦之间有一拍），不设宽限就会"按了 Ctrl+K 闪一下就没了"。 */
    let created = std::time::Instant::now();
    let handle = win.app_handle().clone();
    win.on_window_event(move |ev| {
        if let tauri::WindowEvent::Focused(false) = ev {
            if created.elapsed() < std::time::Duration::from_millis(250) {
                return;
            }
            if let Some(w) = handle.get_webview_window(PALETTE_LABEL) {
                let _ = w.hide();
            }
        }
    });
    let _ = win.set_focus();
    if let Some(d) = LOG_DIR.get() {
        log_runtime(d, "palette window created");
    }
    Ok(())
}

/// 面板标题栏/占位符上要写的键位（用户可能改过，不能写死 Ctrl+K）
fn palette_accel(_app: &AppHandle) -> String {
    hotkey_slot()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .find(|(_, b)| b == "palette")
        .map(|(a, _)| a.clone())
        .unwrap_or_else(|| "Ctrl+K".to_string())
}

/// 面板要搜的两类东西。**每次唤起重拉**，不做缓存（见上面的注释）。
#[tauri::command]
fn am_palette_data(state: State<'_, AppState>) -> Result<serde_json::Value, String> {
    /* 0.8：候选就是 `shelves` 的两类（分组 / 快照），一条 SQL 各取一次。
       `count` 用 `shown_count()`（D1 的唯一分支处：rule 读 rule_cnt，其余 live_cnt），
       脏了（`None`）就退回 `item_cnt` —— 面板里的数字只是给人看的量级，不必精确。 */
    let a = lock(&state);
    let pick = |kind: ShelfKind| -> Result<Vec<serde_json::Value>, String> {
        Ok(ShelfStore::list(a.shelf_db(), Some(kind))?
            .into_iter()
            .map(|s| {
                let count = s.shown_count().unwrap_or(s.item_cnt);
                serde_json::json!({ "id": s.id, "name": s.name, "count": count })
            })
            .collect())
    };
    Ok(serde_json::json!({
        "groups": pick(ShelfKind::Group)?,
        "snaps": pick(ShelfKind::Snap)?,
    }))
}

/// 显示（或切换）命令面板。热键、托盘、设置里的"试一下"都走这一条。
#[tauri::command]
async fn am_palette_open(app: AppHandle, toggle: Option<bool>) -> Result<(), String> {
    palette_show(&app, toggle.unwrap_or(true))
}

/// 收起面板（Esc / 选中一条之后）。窗口留着复用 —— 重开一次要重新建 WebView，
/// 那是 100ms 级的操作，而这个面板的用法是"一天按几十次"。
#[tauri::command]
fn am_palette_close(app: AppHandle) -> Result<(), String> {
    if let Some(w) = app.get_webview_window(PALETTE_LABEL) {
        w.hide().map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// 面板里选了"打开主页面"：收起面板 + 把主窗拉到前台。
#[tauri::command]
fn am_palette_main(app: AppHandle) -> Result<(), String> {
    if let Some(w) = app.get_webview_window(PALETTE_LABEL) {
        let _ = w.hide();
    }
    show_main_window(&app);
    if let Some(w) = app.get_webview_window("main") {
        bring_to_front(&w);
    }
    Ok(())
}


/// 灵感板摆位：读上次摆的位置/尺寸/组/**旋转角**（`[[gid,x,y,w,h,grp,rot], …]`）。
/// 读不到就空 —— 板按瀑布流重排。AM-0014 起第 7 位是 `rot`（绕中心的角度，0 = 不转）。
#[tauri::command]
fn am_board_layout(
    state: State<'_, AppState>,
    board: String,
) -> Result<Vec<(i64, f64, f64, f64, f64, i64, f64)>, String> {
    lock(&state).board_layout(&board)
}

/// 灵感板摆位：记住这几张的位置/尺寸（松手时逐张写，不整板重写）
#[tauri::command]
fn am_board_place(
    state: State<'_, AppState>,
    board: String,
    rows: Vec<(i64, f64, f64, f64, f64)>,
) -> Result<usize, String> {
    lock(&state).board_place(&board, &rows)
}

/// 灵感板摆位：只写旋转角（AM-0014）。`rows = [[gid, rot_deg], …]`。
/// 只 UPDATE 已摆位的行（返回受影响行数）——旋转不会凭空给没摆过的图造一行。
#[tauri::command]
fn am_board_rot_put(
    state: State<'_, AppState>,
    board: String,
    rows: Vec<(i64, f64)>,
) -> Result<usize, String> {
    lock(&state).board_rot_put(&board, &rows)
}

/// 灵感板便签：读这块板上所有文字注释（含字体外观与组号，按创建顺序）
#[tauri::command]
fn am_board_notes(
    state: State<'_, AppState>,
    board: String,
) -> Result<Vec<am_core::reg::BoardNoteRow>, String> {
    lock(&state).board_notes(&board)
}

/// 灵感板便签：新建（`nid = null`，后端发号）或更新一张，返回 nid。
///
/// 文字为空也算一次正常写入 —— **清空文字的便签由前端决定删不删**，
/// 后端不替它判断，否则"先清空再打字"会在中途被删掉。
///
/// `font / fs / color / bold / vert` 传 `null` 表示**保留原样**（只挪位置时用）：
/// 否则拖动一下就把用户设的字体（和横竖排）冲回默认值。
///
/// `rot`（AM-0020）**同样传 `null` = 保留原样**：新建的便签吃 `DEFAULT 0`，
/// 改字/改外观/拖移/整理都不带它 → 已经转好的角度不会被冲回 0；只有"旋转落手"
/// 才带一个值过来（角度按 5° 归一等都在 `core::reg::board_note_put` 里做）。
#[tauri::command]
#[allow(clippy::too_many_arguments)]
fn am_board_note_put(
    state: State<'_, AppState>,
    board: String,
    nid: Option<i64>,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    text: String,
    font: Option<String>,
    fs: Option<f64>,
    color: Option<String>,
    bold: Option<bool>,
    vert: Option<bool>,
    rot: Option<f64>,
) -> Result<i64, String> {
    /* 外观字段要么一起给、要么一起不给：拆开传会让"改了字号但字体被冲掉"
       这种半截状态有机会出现。任何一个缺了就当没给。
       `vert` 也在这组里（0.5.2）：它和字体/字号同属"这张便签长什么样"，
       只挪位置时前端传 null，库里原来的横竖排保持不动。 */
    let look = match (font, fs, color, bold, vert) {
        (Some(f), Some(s), Some(c), Some(b), Some(v)) => Some((f, s, c, b, v)),
        _ => None,
    };
    let g = lock(&state);
    /* 直接调 `reg::board_note_put_ex`（`App.reg` 是 pub 的）：`App::board_note_put` 是
       9 参薄封装，本轮 allowed_paths 不含 `core/src/lib.rs`，而这条命令只多做一件事
       —— 把 `rot` 原样透传下去。语义与走封装完全一致（同一条 SQL 分支）。 */
    match look {
        Some((f, s, c, b, v)) => am_core::reg::board_note_put_ex(
            &g.reg,
            &board,
            nid,
            x,
            y,
            w,
            h,
            &text,
            Some((&f, s, &c, b, v)),
            rot,
        ),
        None => am_core::reg::board_note_put_ex(&g.reg, &board, nid, x, y, w, h, &text, None, rot),
    }
}

/// 灵感板便签：删一张
#[tauri::command]
fn am_board_note_del(state: State<'_, AppState>, board: String, nid: i64) -> Result<usize, String> {
    lock(&state).board_note_del(&board, nid)
}

/// 灵感板打组 / 解组：`grp = -1` 新建一组（后端发号并返回），`grp = 0` 解组。
/// key 正数 = 图片 gid、负数 = 便签 nid 取负（和前端 `pos` 的 key 一致）。
#[tauri::command]
fn am_board_group(
    state: State<'_, AppState>,
    board: String,
    keys: Vec<i64>,
    grp: i64,
) -> Result<i64, String> {
    lock(&state).board_group_set(&board, &keys, grp)
}

/// 灵感板关联线：读这块板上的所有线（按 lid 升序）。
/// 只回端点 key 与侧向 —— 曲线控制点由前端按两端盒子现算，后端不存几何。
#[tauri::command]
fn am_board_links(
    state: State<'_, AppState>,
    board: String,
) -> Result<Vec<am_core::reg::BoardLinkRow>, String> {
    lock(&state).board_links(&board)
}

/// 灵感板关联线：落一条（`lid = null` 新建并返回新号，给 lid 则改挂同一行）。
/// 侧向（`l/r/t/b`）的解析在 core 里，命令层一个判断都不做。
/// `a_t / b_t` 是锚点沿边位置：`null` = 自动（前端每帧按最短点对现算），`0..1` = 手动钉死。
#[tauri::command]
#[allow(clippy::too_many_arguments)]
fn am_board_link_put(
    state: State<'_, AppState>,
    board: String,
    lid: Option<i64>,
    a_key: i64,
    a_side: String,
    a_t: Option<f64>,
    b_key: i64,
    b_side: String,
    b_t: Option<f64>,
) -> Result<i64, String> {
    lock(&state).board_link_put(&board, lid, a_key, &a_side, a_t, b_key, &b_side, b_t)
}

/// 灵感板关联线：删一条（点选中 + Delete / 右键删除）
#[tauri::command]
fn am_board_link_del(state: State<'_, AppState>, board: String, lid: i64) -> Result<usize, String> {
    lock(&state).board_link_del(&board, lid)
}

/// 灵感板关联线：改颜色（AM-0014）。`color == ""` = 恢复默认强调色，否则必须 `#rrggbb`。
/// 校验在 core（`board_link_color`）里做，命令层只转发 —— 与 `am_board_link_put` 同一分工。
#[tauri::command]
fn am_board_link_color(
    state: State<'_, AppState>,
    board: String,
    lid: i64,
    color: String,
) -> Result<usize, String> {
    lock(&state).board_link_color(&board, lid, &color)
}

/// 灵感板标注：读这块板上所有标注图层（按 z 升序 = 绘制顺序）
#[tauri::command]
fn am_board_ann(
    state: State<'_, AppState>,
    board: String,
) -> Result<Vec<am_core::reg::BoardAnnRow>, String> {
    lock(&state).board_ann(&board)
}

/// 灵感板标注：落一层新的，返回 aid。
/// `payload` 是前端自己的向量 JSON，坐标相对本层原点 —— 后端只存不解析。
#[tauri::command]
#[allow(clippy::too_many_arguments)]
fn am_board_ann_add(
    state: State<'_, AppState>,
    board: String,
    z: i64,
    kind: String,
    payload: String,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
) -> Result<i64, String> {
    lock(&state).board_ann_add(&board, z, &kind, &payload, x, y, w, h)
}

/// 灵感板标注：挪位置 / 换层级（payload 不动）
#[tauri::command]
fn am_board_ann_update(
    state: State<'_, AppState>,
    board: String,
    aid: i64,
    x: f64,
    y: f64,
    z: i64,
) -> Result<usize, String> {
    lock(&state).board_ann_update(&board, aid, x, y, z)
}

/// 灵感板标注：删一层
#[tauri::command]
fn am_board_ann_del(state: State<'_, AppState>, board: String, aid: i64) -> Result<usize, String> {
    lock(&state).board_ann_del(&board, aid)
}

/// 灵感板标注：清空这块板的全部标注
#[tauri::command]
fn am_board_ann_clear(state: State<'_, AppState>, board: String) -> Result<usize, String> {
    lock(&state).board_ann_clear(&board)
}

/// 本机已安装的字体族（灵感板文本框的字体下拉用）。枚举一次后缓存。
#[tauri::command]
fn am_system_fonts() -> Vec<String> {
    sysfont::system_fonts().to_vec()
}

/// 这个扩展名能不能上灵感板。
///
/// 判据只有一条（owner 2026-12-11）：**能不能出图**。板子上的东西只有一种形态 ——
/// 一张图（出不了图的老版本是占位卡，owner 现在明确不要了）。所以：
/// `builtin_thumbable`（内置解码 / 内嵌预览）或 `shell_thumbable`（系统缩略图提供者）
/// 二者有一即可。两者都不在的（.txt / .json / .ktx2 / .xcf / .cdr …）**不许上板**，
/// 由调用方把原因原样回给前端 —— 静默丢弃比拒绝更糟（用户会以为拖坏了）。
/// 后续插件适配了这些格式，只需要把扩展名加进 `formats.rs` 的两张表之一。
fn boardable_ext(ext: &str) -> bool {
    am_core::formats::builtin_thumbable(ext)
        || am_core::formats::shell_thumbable(ext)
        || plugins::thumb_binding_for(ext).is_some()
}

/// 往灵感板上**拖文件进来**（P2.8）：只收已经入库的那几张。
///
/// 为什么不顺便把文件复制/导入进来：板子是"看图的地方"，不是第二个入库入口。
/// 拖进来的文件不在素材库里时**如实告诉用户**（而不是静默丢掉），
/// 让他把那个目录加进素材库再拖 —— 这样索引、缩略图、标签全都一致。
///
/// 返回 `(能上板的条目, 不能上板的原因)`
#[tauri::command]
fn am_board_add_paths(
    state: State<'_, AppState>,
    paths: Vec<String>,
) -> Result<(Vec<BoardItem>, Vec<String>), String> {
    let app = lock(&state);
    /* **批量入口，按这批的条数定档**。以前这里写死 1024 —— 从资源管理器一次拖 200 张
       进板就是 200 × ~4MB ≈ 800MB 解码位图，正是 `board_px_for` 要挡的那种爆炸。
       用 `paths.len()` 而不是过滤后的条数：这里只决定桶位，差几个不影响分档。 */
    let px = board_px_for(paths.len());
    let mut items: Vec<BoardItem> = Vec::new();
    let mut bad: Vec<String> = Vec::new();
    for p in paths {
        let path = Path::new(&p);
        if !path.is_file() {
            bad.push(format!("{}（不是文件）", p));
            continue;
        }
        let Some(lib_id) = app.lib_for_path(&p) else {
            bad.push(format!("{}（不在任何素材库里）", p));
            continue;
        };
        let Ok(conn) = app.conn_for_path(&p) else {
            bad.push(format!("{}（打不开它所在的库）", p));
            continue;
        };
        let local = match db::asset_id_by_path(conn, &p) {
            Ok(Some(id)) => id,
            _ => {
                bad.push(format!(
                    "{}（还没入库：把它所在目录加进素材库后就会出现在这里）",
                    p
                ));
                continue;
            }
        };
        let Some(a) = db::asset_by_id(conn, local)? else {
            bad.push(format!("{p}（索引里没有这一行）"));
            continue;
        };
        /* 「软件生成不了缩略图的格式不许上板」（owner 2026-12-11）。
           原因要说到用户能听懂：不是"失败"，是"这个格式还画不出图"。 */
        let ext = am_core::formats::lower_ext(&a.name);
        if !boardable_ext(&ext) {
            bad.push(format!(
                "{}（这种格式还生成不了缩略图，暂时不能放进灵感板）",
                a.name
            ));
            continue;
        }
        let g = am_core::ids::gid(lib_id, local);
        items.push(board_item(
            g,
            a.mtime,
            a.width.unwrap_or(0).max(0) as u32,
            a.height.unwrap_or(0).max(0) as u32,
            a.name.clone(),
            a.path.clone(),
            px,
        ));
    }
    Ok((items, bad))
}

/// 同一秒里连粘两张会撞名（时间戳精确到秒）：`粘贴 2026-11-17 12-42-11.png`
/// → `… (2).png`。**绝不覆盖已有文件**（截图目录里都是用户的东西）。
fn free_path(dir: &Path, stem: &str) -> PathBuf {
    let first = dir.join(format!("{stem}.png"));
    if !first.exists() {
        return first;
    }
    for n in 2..1000 {
        let p = dir.join(format!("{stem} ({n}).png"));
        if !p.exists() {
            return p;
        }
    }
    dir.join(format!("{stem}-{}.png", std::process::id()))
}

/// 截图文件名：`截图 2026-11-21.png`（owner 2026-11-21：**只要年月日**，不要时分秒）。
/// 同一天第 2、3 张自动 `(2)(3)` —— 截图目录里都是用户的东西，绝不覆盖。
fn shot_target(dir: &Path, day: &str) -> PathBuf {
    let first = dir.join(format!("截图 {day}.png"));
    if !first.exists() {
        return first;
    }
    for n in 2..1000 {
        let p = dir.join(format!("截图 {day} ({n}).png"));
        if !p.exists() {
            return p;
        }
    }
    dir.join(format!("截图 {day} {}.png", std::process::id()))
}

/// 今天的日期串 `2026-11-21`（`local_stamp` 是"日期 时-分-秒"，这里只取前段）
fn today_day() -> String {
    let (stamp, _) = screen::local_stamp();
    stamp.split(' ').next().unwrap_or("").to_string()
}

/// 灵感板里 Ctrl+V：剪贴板图片 → **截图目录** → 入库 → 打上这块板的标签 → 上板。
///
/// 顺序不能换：先落盘、再入库、最后打标签。
/// - 落盘失败 = 什么都没发生（用户还能再按一次 Ctrl+V，不会留下半截文件）；
/// - 入库失败时文件**已经在盘上了**，必须把路径说出来，别装没发生；
/// - 标签是这块板的标签（一块板 = 一个标签），所以粘进来的图下次打开同一块板还在。
///
/// 返回的是**新入库那张素材**的信息，前端拿它直接贴到视口中心。
/// 剪贴板图片 → `dir\粘贴 <时间戳>.png`。
///
/// `dir` 是**这块板所属库的根目录**（见 `paste_dir`），不再一律写截图目录：
/// 分组只能装本库素材（`coll_add` 会把跨库 id 直接忽略）、标签板也按当前库查，
/// 写进截图库等于"看着粘成功了，其实没进分组/重开板就没了"。
fn save_clip_png(dir: &Path) -> Result<(PathBuf, u32, u32), String> {
    let (cw, ch, png) = clipimg::get_png()
        .map_err(|e| format!("{e}。Ctrl+V 只认剪贴板里的图片（复制文件请用右键菜单）"))?;
    std::fs::create_dir_all(dir).map_err(|e| format!("建不了目录 {}：{e}", dir.display()))?;
    let (stamp, _) = screen::local_stamp();
    let target = free_path(dir, &format!("粘贴 {stamp}"));
    std::fs::write(&target, &png).map_err(|e| format!("写图片失败 {}：{e}", target.display()))?;
    Ok((target, cw, ch))
}

/// 板上 Ctrl+V 的落点：剪贴板图片存盘入库之后，要**挂到哪个分类**上。
///
/// 0.8 只有一种板一种落点：`shelves` 的一行（标签 / 分组 / 快照 / 自动标签都是它）。
/// 旧版这里是三变体枚举（Tag / Snapshot / Coll）—— 模型统一之后三个分支做的是同一件事
/// （往 `shelf_items` 写一行 gid），留着只会让"哪种板能挂"再分叉。
///
/// 带上 `name` 只为了失败文案能说清"没进哪一块板"（`id` 对用户没有意义）。
#[derive(Clone)]
struct PasteSink {
    id: i64,
    name: String,
}

impl PasteSink {
    /// 失败文案里"这次没做成什么"那一句：必须说清落在哪里，只说"失败"用户没法查
    fn describe(&self) -> String {
        format!("没加到「{}」里", self.name)
    }

    fn log_key(&self) -> String {
        format!("shelf={}", self.id)
    }
}

/// 这块板的 Ctrl+V 该把图片落到哪个目录 = **板子所属的那个库根**。
///
/// 为什么不能一律落截图目录（旧行为）：分组是**库内资产**（`coll_add` 只收本库素材，
/// 跨库的 id 被静默忽略、返回 0），标签板也是按**当前库**的标签查的（`App::list`
/// 只遍历当前库）。图片写进"截图"内置库之后，两件事同时失效：
/// 分组里没有它、重开板也查不回来 —— 用户看到的就是"粘进去了，下次开板没了"。
///
/// 快照例外：快照按**内容哈希**对账，天生跨库（`snapshot_open` 走 `snapshot_resolve`），
/// 所以照旧落截图目录 —— 那儿本来就是"临时图"该待的地方。
fn paste_dir(a: &App, sink: &PasteSink) -> Option<PathBuf> {
    /* 落哪个库：**分类成员已经在哪个库，就落哪个库**（取第一条成员的库号）。
       为什么不用"当前库"：分类是全局的，用户可能在 A 库浏览、却在一块成员全在
       B 库的分类板上粘图 —— 落到 A 库就等于"粘进去了，下次开板没了"
       （0.8 之前的原话，同一个坑）。分类还没有成员时才退回当前库。 */
    let first: Option<i64> = a
        .shelf_db()
        .query_row(
            "SELECT asset_gid FROM shelf_items WHERE shelf_id = ?1 ORDER BY seq LIMIT 1",
            [sink.id],
            |r| r.get(0),
        )
        .ok();
    let lib_id = match first {
        Some(g) => Some(am_core::lib_of(g)),
        None => a.current_lib_id(),
    };
    lib_id.and_then(|id| a.lib_root(id).ok()).map(PathBuf::from)
}

/// 这块板收不收新成员：只有带成员表的 kind 收（`rule` 的成员由规则现算）。
///
/// 为什么要抢在**落盘之前**判断：图已经写进用户库里才失败，等于白留一个文件
/// （而且用户下次还会再粘一次，留第二个）。
fn reject_rule_sink(a: &App, sink: &PasteSink) -> Result<(), String> {
    let row = ShelfStore::get(a.shelf_db(), sink.id)?
        .ok_or_else(|| format!("「{}」已经不在了：重新打开一次那块板", sink.name))?;
    if !row.kind.has_items() {
        return Err(format!(
            "「{}」是自动标签（成员由规则现算）：不能往里粘新图",
            row.name
        ));
    }
    Ok(())
}

/// 把一个 gid 加进这块板的分类。返回**真正新增的条数**。
///
/// 走 `add_filtered`（唯一写入路径 + 存在性过滤）：库里查不到的 gid 计入 `dropped`，
/// 所以返回 0 就等于"一条都没挂上"，调用方据此报错而不是假装成功。
fn bind_gid_to_sink(
    state: &tauri::State<'_, AppState>,
    sink: &PasteSink,
    g: i64,
) -> Result<usize, String> {
    let a = lock(state);
    let app: &App = &a;
    let rep = ShelfStore::add_filtered(app.shelf_db(), app, sink.id, &[g])?;
    Ok(rep.inserted)
}

/// 板上 Ctrl+V 的共用实现：存进板子所属的库 → 入库 → 挂到 `sink` → 回传一条能上板的条目。/// 板上 Ctrl+V 的共用实现：存进板子所属的库 → 入库 → 挂到 `sink` → 回传一条能上板的条目。
async fn paste_into(
    app: &AppHandle,
    state: &State<'_, AppState>,
    sink: PasteSink,
) -> Result<BoardItem, String> {
    /* 自动标签（`kind='rule'`）没有成员表，往里挂东西最终会报错：
       先在这里拦住，**在落盘之前**报出去 —— 否则图已经写进用户库了才失败，白留一个文件。 */
    {
        let a = lock(state);
        reject_rule_sink(&a, &sink)?;
    }
    let dir = {
        let a = lock(state);
        paste_dir(&a, &sink)
    }
    .unwrap_or_else(shot_dir);
    let (target, cw, ch) = save_clip_png(&dir)?;
    let saved = target.to_string_lossy().to_string();

    /* 新文件进库。
       - 目录已经是某个库的根（分组 / 标签板）→ 只刷这一个目录，别重扫整个库；
       - 还不是库（第一次往截图目录粘）→ `remember_shot_dir` 登记内置库（不占用户 3 个名额）。 */
    {
        let mut a = lock(state);
        if a.lib_for_path(&dir.to_string_lossy()).is_some() {
            let mut set = std::collections::HashSet::new();
            set.insert(dir.clone());
            refresh_dirs(&mut a, &set);
        } else {
            drop(a);
            remember_shot_dir(app);
        }
    }

    let (lib_id, local) = {
        let a = lock(state);
        let lib_id = a.lib_for_path(&saved).ok_or_else(|| {
            format!(
                "图片已存到 {saved}，但它所在的目录没能加入素材库，所以这次{}",
                sink.describe()
            )
        })?;
        let local = db::asset_id_by_path(a.conn_for_path(&saved)?, &saved)?
            .ok_or_else(|| format!("图片已存到 {saved}，但索引里还没找到它 —— 稍等一下再按一次 Ctrl+V"))?;
        (lib_id, local)
    };
    let g = am_core::gid(lib_id, local);
    /* 挂载结果记一笔：`add_filtered` 会把"库里查不到的 gid"计入 `dropped`，
       日志里有这个数就能直接看出"粘成功但一条没挂上"。 */
    let bound = bind_gid_to_sink(state, &sink, g)?;
    /* 刚入库的素材**不可能"本来就在分类里"**：返回 0 只可能是没写进去
       （库没挂 / 行被删 / 脏 id）。这里必须报出来 ——
       否则前端照常出卡片 + 提示成功，用户下次开板才发现图没了。 */
    if bound == 0 {
        return Err(format!(
            "图片已存到 {saved}，但这次{} —— 它和这块板可能不在同一个素材库里",
            sink.describe()
        ));
    }
    let asset = {
        let a = lock(state);
        a.asset(g)?
    }
    .ok_or_else(|| "素材刚入库就又找不到了，请重试".to_string())?;

    // 主窗的列表要立刻能看到这张新图（走的是「外部变更」那条刷新链路，400ms 去抖）
    if let Some(parent) = target.parent() {
        let _ = app.emit("fs://changed", vec![parent.to_string_lossy().to_string()]);
    }
    log_runtime_opt(&format!(
        "board paste {} -> {saved}（新增关联 {bound} 条）",
        sink.log_key()
    ));

    Ok(board_item(
        g,
        asset.mtime,
        // 扫描没填上宽高时用剪贴板自己的尺寸，别让板上出现一张 0×0 的方块
        asset.width.unwrap_or(cw as i64).max(0) as u32,
        asset.height.unwrap_or(ch as i64).max(0) as u32,
        asset.name.clone(),
        asset.path.clone(),
        /* 单张新增（后端只回这一条，前端直接插进板里）→ 最高档 */
        1024,
    ))
}

/* ---------------- 截图交付到灵感板（AM-0003） ----------------

   ⚠️ **本分节是新写的一份，`paste_into` 一个字节都不许改。**
   为什么要新写而不复用：`paste_into` 的第一步写死"读剪贴板"（`save_clip_png`），
   而截图这条路手里已经有 PNG 字节了。改它就要动三条既有入口
   （`am_board_paste` / `am_coll_paste` / `am_snapshot_paste`），而它坏掉时**不报错**
   （症状是"粘进去了、重开板没了"），所以宁可让"入库 + 绑定"这两段存在第二份实现
   （差异清单见 `docs/architecture/design-snip-ux.md` §3.3），也不碰老路径。

   两份实现的漂移是本变更的第一号风险 → 下面每一段都标了「与 paste_into 的 ④/⑤ 段同源」，
   **改这里必须同时看 `paste_into`，并回答那份差异清单有没有变。**

   为什么切成"前台落盘" + "后台挂载"两半（设计 D-1 / §6.2）：
   `am_snip_finish` 是在 `snip_native_busy` 还占着的时候被等待的。把"索引一个库目录 +
   写集合成员"塞进去，就等于把"能不能再按 F1"绑在一次索引的耗时上 ——
   用户看到的就是"F1 坏了"（坑 #92 的翻版）。所以：
     · `snip_write_png` = ②③，毫秒级，**在忙窗口内**（两次前台落盘因此不重叠，
       `shot_target` 的"绝不覆盖"才成立）；
     · `paste_bytes_into` = ④⑤⑥，`spawn_blocking` 里跑，**不在忙窗口内**。 */

/// 板 key（`tag:x` / `coll:N` / `snap:N`）→ 既有的 `PasteSink`。
///
/// **不新增枚举**（设计 §3.3）：唯一的目标就是"一块板"，而"一块板"在既有代码里
/// 已经有准确的类型了。`PasteSink` 的三个分支正好就是三种板。
fn board_sink_of_key(a: &App, key: &str) -> Option<PasteSink> {
    let key = key.trim();
    /* 0.8 的正规 key：`shelf:<id>`（`am_shelf_open` 写的就是它） */
    if let Some(n) = key.strip_prefix("shelf:") {
        let id: i64 = n.trim().parse().ok()?;
        let row = ShelfStore::get(a.shelf_db(), id).ok()??;
        return Some(PasteSink { id, name: row.name });
    }
    /* 旧 key（`tag:<名字>`）仍可能来自还没更新的板窗 / 托盘：按名字找那个 tag 分类。
       `coll:` / `snap:` 在老模型里是各库自己的 id，0.8 已经没有意义，一律不认 ——
       认下来只会挂到一个碰巧同号的别的分类上。 */
    if let Some(t) = key.strip_prefix("tag:") {
        if t.is_empty() {
            return None;
        }
        let id: i64 = a
            .shelf_db()
            .query_row(
                "SELECT id FROM shelves WHERE kind = 'tag' AND name = ?1",
                [t],
                |r| r.get(0),
            )
            .ok()?;
        return Some(PasteSink { id, name: t.to_string() });
    }
    None
}

/// 截图交付的**前台**一半：定落点 + 落一次真盘。
///
/// 返回 `(落盘路径, 所在目录)`。失败 = 什么都没发生（调用方据此给失败回执）。
/// 与 `paste_into` 的差异清单（设计 §3.3）：取材来源改为入参字节、文件名用 `shot_target`
/// （截图命名口径 `截图 YYYY-MM-DD.png`，同日 `(2)(3)`）。落点目录仍然**只由 `paste_dir` 决定**
/// —— 那个函数一行没改，tag/分组板落库根、快照板落截图目录的老纪律原样延续。
fn snip_write_png(
    state: &State<'_, AppState>,
    sink: &PasteSink,
    png: &[u8],
) -> Result<(String, PathBuf), String> {
    /* 与 paste_into 的第一段同源：自动标签（`kind='rule'`）是只读的，
       而且必须**在落盘之前**拦住 —— 否则图已经写进用户库了才失败，白留一个文件。 */
    {
        let a = lock(state);
        reject_rule_sink(&a, sink)?;
    }
    let dir = {
        let a = lock(state);
        paste_dir(&a, sink)
    }
    .unwrap_or_else(shot_dir);
    std::fs::create_dir_all(&dir).map_err(|e| format!("建不了目录 {}：{e}", dir.display()))?;
    let target = shot_target(&dir, &today_day());
    std::fs::write(&target, png).map_err(|e| format!("写图片失败 {}：{e}", target.display()))?;
    Ok((target.to_string_lossy().to_string(), dir))
}

/// 截图交付的**后台**一半（④入库 + ⑤绑定 + ⑥返回条目）。
///
/// 必须在 `spawn_blocking` 里跑（D-1）。若改成直接调，这一整段就会落进
/// `snip_native_busy` 的持有窗口里（症状 = "F1 从此坏了"）。
///
/// 签名与设计 §3.3 的那份**有意不同**：设计写的是"入参 png 字节、函数内部自己落盘"，
/// 但设计 §5.1 / §6.2 又把落盘画在前台、只把"入库+绑定段"交给后台。
/// 两处冲突时取 D-1（承重墙）+ §5.1 的时序：所以落盘拆到 `snip_write_png`，
/// 这里只收"已经落盘的那个路径"。逐维度差异清单不受影响（那一列比较的是"入库/绑定/gid/
/// bound 判定/emit/日志"这几段，全部照抄）。
fn paste_bytes_into(
    app: &AppHandle,
    sink: &PasteSink,
    saved: &str,
    dir: &Path,
    w: u32,
    h: u32,
) -> Result<BoardItem, String> {
    let st = app.state::<AppState>();
    let state = &st;
    /* 与 paste_into 的 ④ 段同源：新文件进库。
       - 目录已经是某个库的根（分组 / 标签板）→ 只刷这一个目录，别重扫整个库；
       - 还不是库（快照板落的是截图目录，第一次）→ `remember_shot_dir` 登记内置库
         （内置库不占用户那 3 个名额）。 */
    {
        let mut a = lock(state);
        if a.lib_for_path(&dir.to_string_lossy()).is_some() {
            let mut set = std::collections::HashSet::new();
            set.insert(dir.to_path_buf());
            refresh_dirs(&mut a, &set);
        } else {
            drop(a);
            remember_shot_dir(app);
        }
    }

    let (lib_id, local) = {
        let a = lock(state);
        let lib_id = a.lib_for_path(saved).ok_or_else(|| {
            format!(
                "图片已存到 {saved}，但它所在的目录没能加入素材库，所以这次{}",
                sink.describe()
            )
        })?;
        let local = db::asset_id_by_path(a.conn_for_path(saved)?, saved)?.ok_or_else(|| {
            format!("图片已存到 {saved}，但索引里还没找到它 —— 稍等一下再试一次")
        })?;
        (lib_id, local)
    };
    let g = am_core::gid(lib_id, local);
    /* 与 paste_into 的 ⑤ 段同源。挂载结果记一笔（口径见那边的注释）。 */
    let bound = bind_gid_to_sink(state, sink, g)?;
    /* 同 paste_into：刚入库的素材**不可能"本来就在分类里"**，返回 0 只可能是没写进去。 */
    if bound == 0 {
        return Err(format!(
            "图片已存到 {saved}，但这次{} —— 它和这块板可能不在同一个素材库里",
            sink.describe()
        ));
    }
    let asset = {
        let a = lock(state);
        a.asset(g)?
    }
    .ok_or_else(|| format!("图片已存到 {saved}，但素材刚入库就又找不到了，请重试"))?;

    // 主窗的列表要立刻能看到这张新图（「外部变更」那条刷新链路，400ms 去抖）
    let _ = app.emit("fs://changed", vec![dir.to_string_lossy().to_string()]);
    /* 日志前缀与粘贴那条**故意不同**：`grep "snip deliver"` 能一次捞出截图这条来源，
       出问题时要分清"是粘的"还是"截的"（差异清单里"日志"那一行）。 */
    log_runtime_opt(&format!(
        "snip deliver {} -> {saved}（新增关联 {bound} 条）",
        sink.log_key()
    ));

    Ok(board_item(
        g,
        asset.mtime,
        // 扫描没填上宽高时用交付时那份 PNG 的尺寸，别让板上出现一张 0×0 的方块
        asset.width.unwrap_or(w as i64).max(0) as u32,
        asset.height.unwrap_or(h as i64).max(0) as u32,
        asset.name.clone(),
        asset.path.clone(),
        /* 单张新增（截图交付这一条）→ 最高档 */
        1024,
    ))
}

/// 板 key 的打开序号（`board-3` → 3）。`board_tags()` 的 key 就是 label，
/// 而 label 是自增发的 —— 序号大的就是**后开的那块**，二级菜单要按它倒序排。
fn board_label_seq(label: &str) -> u64 {
    label
        .strip_prefix("board-")
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0)
}

/// 一块板的**显示名**（设计 §3.4，owner 裁决 4：查不到名字就如实显示编号，**不编名字**）。
fn board_display_name(a: &mut App, key: &str) -> String {
    if let Some(t) = key.strip_prefix("tag:") {
        return t.to_string();
    }
    /* 0.8：`shelf:<id>` 是唯一的活动键形态，名字从全局 `shelves` 反查（一条主键点查）。
       `coll:` / `snap:` 是旧键 —— 旧表已删、id 反查不到名字，如实显示编号兜底
       （按 owner「全新软件」的前提，正常数据里不会出现这两种键）。 */
    if let Some(id) = key
        .strip_prefix("shelf:")
        .or_else(|| key.strip_prefix("coll:"))
        .or_else(|| key.strip_prefix("snap:"))
        .and_then(|n| n.trim().parse::<i64>().ok())
    {
        return match am_core::shelf::ShelfStore::get(a.shelf_db(), id) {
            Ok(Some(row)) => row.name,
            _ => format!("分类 #{id}"),
        };
    }
    key.to_string()
}

/// 「加到灵感板」的候选：**只列当前还开着的板窗**，按打开顺序倒序取最多 3 块。
///
/// 为什么只列活着的板：`board_tags()` 的映射在 `Destroyed` 时会被删掉，所以它就是
/// "当前有哪些板"的唯一事实来源。跨重启记住"最近用过的板"要新增一张运行数据表
/// （INV-03 / INV-07 需 owner 裁决），本轮明确不做（ready §3.0）。
fn deliver_targets(a: &mut App) -> snip_native::SnipTargets {
    let mut alive: Vec<(u64, String)> = board_tags()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .map(|(label, key)| (board_label_seq(label), key.clone()))
        .collect();
    /* 倒序 = 最近打开的那块排第一（用户刚开的板最可能是他要交付的那块） */
    alive.sort_by(|x, y| y.0.cmp(&x.0).then_with(|| y.1.cmp(&x.1)));
    alive.truncate(3);
    let boards = alive
        .into_iter()
        .map(|(_, key)| {
            let label = board_display_name(a, &key);
            snip_native::SnipTarget { key, label }
        })
        .collect();
    /* AM-0016：「保存到分组 / 快照」面板的候选 —— **只列 group / snap**。
       tag / rule 绝不进来：rule 不接受手工成员（`add_filtered` 会报错），tag 也不是"归档去处"。
       顺序 = `ShelfStore::list` 的口径（`kind, sort, name`）→ 面板两次打开完全一致（AC-2）。
       读失败**不当场报错**（一块空面板远好过"F1 按不动"）：记一行日志、给空表。 */
    let shelves = match am_core::shelf::ShelfStore::list(a.shelf_db(), None) {
        Ok(rows) => rows
            .into_iter()
            .filter(|r| matches!(r.kind, ShelfKind::Group | ShelfKind::Snap))
            .map(|r| snip_native::SnipShelf {
                id: r.id,
                kind: r.kind.as_str().to_string(),
                name: r.name,
            })
            .collect(),
        Err(e) => {
            if let Some(d) = LOG_DIR.get() {
                log_runtime(d, &format!("deliver_targets shelf list FAIL {e}"));
            }
            Vec::new()
        }
    };
    snip_native::SnipTargets { boards, shelves }
}

/// 板 key → 它那块窗的 label（`board-3`）。没开就 None。
fn board_label_of_key(key: &str) -> Option<String> {
    board_tags()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .find(|(_, k)| k.as_str() == key)
        .map(|(label, _)| label.clone())
}

/// `am_board_mount` 的回执（贴图窗 → 板）
#[derive(Serialize)]
struct BoardMounted {
    ok: bool,
    /// 板 key
    key: String,
    /// 板显示名
    label: String,
    path: String,
    gid: i64,
}

/// 「加到灵感板」的候选列表（贴图窗读；原生覆盖层直接在 Rust 里取，不走 IPC）。
///
/// 必须登记进 `ipc_guard.rs` 的 `PEEK` 白名单 —— 否则 ENFORCE 模式下贴图窗调它
/// 会被拦，且**只记一行日志**，用户看到的就是"右键里那个二级永远空着"。
#[tauri::command]
fn am_deliver_targets(state: State<'_, AppState>) -> Result<snip_native::SnipTargets, String> {
    let mut a = lock(&state);
    Ok(deliver_targets(&mut a))
}

/// 贴图窗 → 板：把一个**已经在素材库里**的文件挂到某块板上（只建成员关系，不搬文件，D-5）。
///
/// 三类失败都给出能照做的话（AC-12 / AC-15）：
/// 1. 板已经不在了 → 让用户先重新打开一块；
/// 2. 这个文件还不在任何素材库里（截图临时图常见）→ 让用户先右键「存到素材库」；
/// 3. 跨库（分组/标签只认本库素材，`coll_add` 会静默丢）→ 说清"它和这块板不在同一个素材库"。
#[tauri::command]
async fn am_board_mount(
    app: AppHandle,
    state: State<'_, AppState>,
    board: String,
    path: String,
) -> Result<BoardMounted, String> {
    let key = board.trim().to_string();
    let sink = {
        let a = lock(&state);
        board_sink_of_key(&a, &key)
    }
    .ok_or_else(|| {
        format!("没能认出这块板（{key}）：先在主窗右键一个分类，把板重新打开一次")
    })?;
    /* 这块板窗自己的 label（`board-N`）—— 事件要按它投递（D-6）。
       注意与"板显示名"是**两个不同的东西**：window label 是收件地址，
       显示名是给人看的标签名/分组名。混用会让板窗收不到自己的事件。 */
    let Some(win_label) = board_label_of_key(&key) else {
        return Err(format!(
            "「{}」这块板已经不在了：先在主窗右键标签 / 分组 / 快照重新打开它",
            board_display_name(&mut lock(&state), &key)
        ));
    };
    {
        let a = lock(&state);
        reject_rule_sink(&a, &sink)?;
    }
    let saved = path;
    /* 和 `am_board_add_paths` 同一条门禁：出不了缩略图的格式不许上板。
       贴图窗的「加到灵感板 ▸」在菜单层就按同一张表隐藏了，这里再挡一次是给
       未来别的入口（托盘 / 快捷键 / 插件）留的保险 —— 拒绝的话要能看懂。 */
    let ext = am_core::formats::lower_ext(&saved);
    if !boardable_ext(&ext) {
        return Err(format!(
            "{}（这种格式还生成不了缩略图，暂时不能放进灵感板）",
            saved
        ));
    }
    let (lib_id, local) = {
        let a = lock(&state);
        let lib_id = a.lib_for_path(&saved).ok_or_else(|| {
            format!("这张图还不在素材库里（{saved}）：先右键「存到素材库」，再加到板上")
        })?;
        let local = db::asset_id_by_path(a.conn_for_path(&saved)?, &saved)?.ok_or_else(|| {
            format!("这张图还不在素材库里（{saved}）：先右键「存到素材库」，再加到板上")
        })?;
        (lib_id, local)
    };
    let g = am_core::gid(lib_id, local);
    let bound = bind_gid_to_sink(&state, &sink, g)?;
    if bound == 0 {
        return Err(format!(
            "这张图这次{} —— 它和这块板可能不在同一个素材库里",
            sink.describe()
        ));
    }
    let label = board_display_name(&mut lock(&state), &key);
    log_runtime_opt(&format!(
        "peek mount {} -> {saved}（新增关联 {bound} 条）",
        sink.log_key()
    ));
    /* 板窗要立刻把这张图摆上来。载荷带**收件板的 window label**：Tauri 2 的 emit 是广播
       口径，JS 侧默认监听一律收到（坑 #91），所以过滤必须在载荷里做（D-6 / INV-12）。 */
    let _ = app.emit(
        "board://added",
        serde_json::json!({ "target": win_label, "path": saved }),
    );
    Ok(BoardMounted {
        ok: true,
        key,
        label,
        path: saved,
        gid: g,
    })
}

/// 板上的 Ctrl+V：存盘入库后**加进这块板的分类**，再贴到板上。
///
/// 参数沿用旧名 `tag`（前端 `boardPaste(tag)` 传的就是板 key，`tag:<名字>` 或 `shelf:<id>`）——
/// 改参数名会让老调用点静默失败，不值得。解析交给 `board_sink_of_key`。
#[tauri::command]
async fn am_board_paste(
    app: AppHandle,
    state: State<'_, AppState>,
    tag: String,
) -> Result<BoardItem, String> {
    let key = tag.trim().to_string();
    if key.is_empty() {
        return Err("这块灵感板没有对应的分类".into());
    }
    let sink = {
        let a = lock(&state);
        board_sink_of_key(&a, &key)
    }
    .ok_or_else(|| format!("没能认出这块板（{key}）：先在主窗右键一个分类重新打开它"))?;
    paste_into(&app, &state, sink).await
}

/* 0.8：这里原来有一个"导出快照原图 zip"的返回值结构体。
   那条命令在 0.8 降级为**不提供**（`am_shelf_export_zip` 恒返回 null，
   见 `shelf_io::export_zip`），结构体没有构造点，随命令一起删。 */

/* ---------------- 分组（0.2.x） ----------------
   分组的成员是**全局 asset id**，注册库里存一份；素材本身一张都不动。
   界面上的计数由 `App::coll_list` 按"素材现在还在不在"重算。 */























/* ---------------- 双击导入（0.4.2） ----------------

   三条导出（`.D` 用户数据 / `.S` 快照清单 / `.P` 资源包）都注册了文件关联（`.L` 旧格式仍兼容）：
   资源管理器双击 → `AssetManager.exe --open "<文件>"` → 若已有实例在跑，路径经
   `single_instance` 转给首实例 → 首实例 emit `am://open-file` → 前端弹确认框 →
   调 `am_open_import_file`。**类型由内容嗅探决定**（`am_core::file_kind`），
   所以用户把后缀改坏了也认得出来。

   为什么分成四个命令：前端只需要认识 `am_open_import_file` 一个入口，
   另外三个是它的分派目标（CLI 与自测也直接调，省得每次都要弹对话框）。 */

/// 导入结果（前端拿它拼提示）。字段名转 camelCase 给 TS。
#[derive(Clone, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct ImportReport {
    /// `userdata` / `snapshot` / `package` —— 前端据此决定要不要提示"会解压"
    kind: String,
    /// 一句话结论（已经带数量，前端直接 toast）
    message: String,
    libs_added: usize,
    assets_updated: usize,
    assets_unknown: usize,
    /// 资源包：解出来几个文件
    files: usize,
    /// 快照：新增几条 / 跳过几条坏数据
    added: usize,
    skipped: usize,
    /// 快照：落库后的 id 与最终名字（重名会自动加 (2)）
    snapshot_id: i64,
    snapshot_name: String,
    /// 资产包清单回填：还原了几张的评分 / 标签
    rated: usize,
    tagged: usize,
}

/// 读一个文本类导出文件。错误说人话（"为什么 + 怎么办"）。
fn read_import_text(path: &Path) -> Result<String, String> {
    std::fs::read_to_string(path).map_err(|e| {
        format!(
            "读不了「{}」（{e}）。它可能被移动、删除了，或者正被别的程序占用。",
            path.display()
        )
    })
}

/// 导入用户数据（`.D`，旧 `.L` 同样认）：只合并不删 —— 回填评分 / 备注 / 来源 / 标签。
#[tauri::command]
fn am_import_userdata(app: AppHandle, path: String) -> Result<ImportReport, String> {
    let text = read_import_text(Path::new(&path))?;
    let st = app.state::<AppState>();
    let mut a = lock(&st);
    let r = a.import_userdata(&text)?;
    let mut parts: Vec<String> = Vec::new();
    if r.libs_added > 0 {
        parts.push(format!("新增 {} 个库", r.libs_added));
    }
    parts.push(format!("回填 {} 张素材", r.assets_updated));
    if r.assets_unknown > 0 {
        parts.push(format!("{} 条在索引里找不到", r.assets_unknown));
    }
    Ok(ImportReport {
        kind: "userdata".into(),
        message: format!("已导入用户数据：{}", parts.join("，")),
        libs_added: r.libs_added,
        assets_updated: r.assets_updated,
        assets_unknown: r.assets_unknown,
        ..Default::default()
    })
}


/// 导入资产包（`.P`）：**先问用户解压到哪**，再解包 + 扫一遍那个目录入库 + 按清单还原。
///
/// 为什么一定要问：包里的文件名是导出时的名字，直接铺到库根会跟现有文件混在一起，
/// 用户事后根本分不清哪些是这次导进来的。让它落在一个空目录里，进不进库由用户决定。
///
/// 没有清单的包（比如用户把旧的"快照原始图片 .zip"改名过来）也能导：纯解压 + 扫描。
#[tauri::command]
async fn am_import_package(app: AppHandle, path: String) -> Result<Option<ImportReport>, String> {
    let picked = rfd::AsyncFileDialog::new()
        .set_title("把资产包解压到这个文件夹（建议新建一个空文件夹）")
        .pick_folder()
        .await;
    let Some(dir) = picked else { return Ok(None) };
    let dest = dir.path().to_path_buf();
    let src = PathBuf::from(&path);
    let want = dest.clone();
    /* 只取一个数据目录：整库扫描是分钟级 IO，不能持着全局锁跑（0.5.14）。
       和 `am_scan_start` 一样，blocking 线程开自己的连接，跑完再让主实例同步库清单。 */
    let (data_dir, dest_known) = {
        let st = app.state::<AppState>();
        let a = lock(&st);
        let win = dest.to_string_lossy().replace('/', "\\");
        (a.data_dir.clone(), a.lib_for_path(&win).is_some())
    };
    let r = tauri::async_runtime::spawn_blocking(move || -> Result<ImportReport, String> {
        /* 清单读进内存，**不落盘** —— 落下去会被当成一张素材入索引 */
        let (files, manifest) = am_core::pack::unzip_package(&src, &want)?;
        if files == 0 && manifest.is_none() {
            return Err("这个包里一个文件都没有，没什么可导入的。".into());
        }
        /* 解到哪儿就扫到哪儿：不自动设成"当前库"，用户想加库自己加。
           **路径先统一成 Windows 口径**：索引里的 `dirs.path` 是原样存的，
           这里要是写成 `C:/x/y`，待会儿按清单回填时用 `C:\x\y` 就一行也查不到。 */
        let dest_str = want.to_string_lossy().replace('/', "\\");
        let mut a = open_app(&data_dir)?;
        let stats = a.scan(&dest_str, |_| {})?;
        let restore = match manifest.as_deref() {
            Some(m) => a.import_package_manifest(m, &want)?,
            None => am_core::PackageRestore::default(),
        };
        let mut msg = format!(
            "已解压 {} 个文件到「{}」，{} 张图片已入库",
            files,
            want.display(),
            stats.images
        );
        if restore.rated > 0 || restore.tagged > 0 {
            msg.push_str(&format!(
                "；还原评分 {} 张、标签 {} 张",
                restore.rated, restore.tagged
            ));
        }
        Ok(ImportReport {
            kind: "package".into(),
            message: msg,
            files,
            added: stats.images.max(0) as usize,
            rated: restore.rated,
            tagged: restore.tagged,
            ..Default::default()
        })
    })
    .await
    .map_err(|e| format!("解包线程没能跑完（{e}）。请重试一次。"))??;
    /* 扫描用的是**自己的连接**：解压目录是第一次入库时，新库只写进了注册库，
       界面这份 `App.libs` 还是旧的 —— 不同步就是「导入完成，但侧栏里没有这个库」
       （和 `am_scan_start` 收尾同一套做法）。 */
    if !dest_known {
        let st = app.state::<AppState>();
        let mut a = lock(&st);
        a.reload_libs();
        if let Ok(bs) = builtin_roots_of(&a) {
            a.set_builtin_roots(bs);
        }
    }
    Ok(Some(r))
}

/// 双击导入一条分类清单（`schema: 2`）。
///
/// 前身是 `am_snapshot_import_path`（删于 0.8）：那条读的是"按内容哈希认身份"的
/// 旧快照文件，现在同一个入口交给 `shelf_io::import_json` —— 身份是 gid，
/// 合并 / 改名规则都写在那个模块的头注释里。
///
/// 双击导入**不做 dry-run 对话框**：用户已经在确认框里点过"导入"了
/// （`App.tsx` 的 `openImportFile` 会先弹一次），再预览一遍等于让他点三次。
#[tauri::command]
fn am_shelf_import_path(app: AppHandle, path: String) -> Result<ImportReport, String> {
    let text = read_import_text(Path::new(&path))?;
    let st = app.state::<AppState>();
    let a = lock(&st);
    let r = am_core::shelf_io::import_json(a.shelf_db(), &a, &text, false)?;
    /* 分类变了，侧栏的 `item_cnt` 是跟着写入维护的，不用整库重扫 —— 但前端要知道刷新 */
    let mut parts: Vec<String> = vec![format!("分类「{}」", r.name)];
    if r.inserted > 0 {
        parts.push(format!("新增 {} 项", r.inserted));
    }
    if r.existed > 0 {
        parts.push(format!("已有 {} 项", r.existed));
    }
    if r.dropped > 0 {
        parts.push(format!("跳过 {} 项", r.dropped));
    }
    if let Some(n) = &r.renamed_to {
        parts.push(format!("已存为「{n}」"));
    }
    Ok(ImportReport {
        kind: "shelf".into(),
        message: parts.join(" · "),
        added: r.inserted,
        skipped: r.dropped,
        snapshot_id: r.shelf_id,
        snapshot_name: r.name,
        ..Default::default()
    })
}

/// 双击导入的统一入口：**先嗅探内容**，再分派到上面三条之一。
#[tauri::command]
async fn am_open_import_file(app: AppHandle, path: String) -> Result<Option<ImportReport>, String> {
    let p = PathBuf::from(&path);
    let kind = am_core::file_kind::sniff(&p)?;
    match kind {
        am_core::file_kind::ImportKind::UserData => am_import_userdata(app, path).map(Some),
        am_core::file_kind::ImportKind::Snapshot => am_shelf_import_path(app, path).map(Some),
        am_core::file_kind::ImportKind::Package => am_import_package(app, path).await,
    }
}

/* ---------------- 界面里的「导入文件到此处」（0.4.2） ----------------

   与双击导入的区别：**不认导出文件**，认的是用户随手拿来的任意素材（png/jpg/psd/txt…），
   语义是"复制一份进当前这个文件夹"。所以它不嗅探、不弹确认框，只有一条路：选文件 → 复制 → 入库。

   三个入口（侧栏右键 / 空文件夹 / 命令面板）最后都落到 `am_pick_and_import`。 */

/// 把一批任意格式的文件**复制**进目标文件夹并入库。
///
/// `target` 由前端给（当前打开的文件夹），但**后端必须再校验一次**：
/// 界面可能拿着上一次的旧状态（刚删库、刚移库），复制到库外等于往用户磁盘上乱写。
#[tauri::command]
fn am_import_files(
    state: State<AppState>,
    paths: Vec<String>,
    target: String,
) -> Result<am_core::ImportFilesReport, String> {
    let list: Vec<PathBuf> = paths.iter().map(PathBuf::from).collect();
    let mut a = lock(&state);
    /* 0.8 W4：复制**继承分类**（施工图 §4.6.5，开关读 `meta` 里的
       `ui.copy_inherits_classification`，默认开）。返回值仍然是旧的前端合同
       （`ImportFilesReport`），继承结果只写日志 —— 前端不需要它。 */
    let out = a.import_files_inherit(&list, Path::new(&target))?;
    if out.inherit.rebound > 0 || out.inherit.already > 0 || out.inherit.skipped > 0 {
        log_runtime_opt(&format!(
            "import 继承分类：carries={} rebound={} already={} skipped={} shelves={}",
            out.inherit.carries,
            out.inherit.rebound,
            out.inherit.already,
            out.inherit.skipped,
            out.inherit.shelves
        ));
    }
    Ok(out.report)
}

/// 选文件（**不加扩展名过滤器**：任何格式都能导入）→ 走同一条 `import_files`。
#[tauri::command]
async fn am_pick_and_import(
    state: State<'_, AppState>,
    target: String,
) -> Result<Option<am_core::ImportFilesReport>, String> {
    /* 先校验目标再弹框：让用户挑完一堆文件才告诉他"这个文件夹不在库里"最气人 */
    {
        let a = lock(&state);
        let _ = a.conn_for_path(&target)?;
        if !Path::new(&target).is_dir() {
            return Err(format!("目标文件夹不存在：{target}"));
        }
    }
    let picked = rfd::AsyncFileDialog::new()
        .set_title("导入文件到当前文件夹（任意格式）")
        .pick_files()
        .await;
    let Some(handles) = picked else { return Ok(None) };
    let list: Vec<PathBuf> = handles.iter().map(|h| h.path().to_path_buf()).collect();
    if list.is_empty() {
        return Ok(None);
    }
    let mut a = lock(&state);
    // 与 `am_import_files` 同一条路（复制继承分类），只是入参来自文件对话框
    a.import_files_inherit(&list, Path::new(&target))
        .map(|out| Some(out.report))
}

/// 资产包导出的返回（前端拼 toast 用）
#[derive(Clone, Default, serde::Serialize)]
struct PackageOut {
    path: String,
    ok: usize,
    skipped: usize,
}

/// 导出资产包（`.F-AssetManager`，0.4.24 起；旧后缀 `.P` 仍能双击导回）：
/// **整个当前素材库**（不是当前文件夹、不是选中项）。
///
/// `path` = 前端给的"当前打开的目录"，用它定位是哪个库；传 None 就退到当前库 / 第一个库。
#[tauri::command]
async fn am_export_package(
    _app: AppHandle,
    state: State<'_, AppState>,
    path: Option<String>,
) -> Result<Option<PackageOut>, String> {
    /* ① 先把库根定下来（锁用完就放，绝不能带进 await） */
    let (root, data_dir) = {
        let a = lock(&state);
        let by_path = path
            .as_deref()
            .filter(|p| !p.trim().is_empty())
            .and_then(|p| a.lib_for_path(p))
            .and_then(|id| a.libs.iter().find(|l| l.id == id).map(|l| l.root.clone()));
        let cur = a
            .current
            .and_then(|id| a.libs.iter().find(|l| l.id == id))
            .map(|l| l.root.clone());
        let root = by_path
            .or(cur)
            .or_else(|| a.libs.first().map(|l| l.root.clone()))
            .ok_or_else(|| "还没有素材库：先在设置里加一个文件夹".to_string())?;
        (root, a.data_dir.clone())
    };
    let lib_name = Path::new(&root)
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "素材库".into());
    let picked = rfd::AsyncFileDialog::new()
        .set_title("导出资产包（整个素材库）")
        .set_file_name(format!(
            "{}.F-AssetManager",
            am_core::pack::safe_file_stem(&lib_name)
        ))
        .add_filter("AssetManager 资产包", &["F-AssetManager"])
        .save_file()
        .await;
    let Some(h) = picked else { return Ok(None) };
    let target = h.path().to_path_buf();
    let t2 = target.clone();
    let (ok, skipped) =
        tauri::async_runtime::spawn_blocking(move || -> Result<(usize, usize), String> {
            /* 分钟级打包**不能持全局锁**（0.5.14）：原来这里 `lock(&st)` 一直握到
               整个库写完，期间 `am_list` / `serve_thumb` 全在队列里。
               改成和 `am_export_userdata` 同一条路线：blocking 线程开自己的连接。 */
            let a = open_app(&data_dir)?;
            a.export_package(&root, &t2)
        })
        .await
        .map_err(|e| format!("打包线程没能跑完（{e}）。请重试一次。"))??;
    if let Some(d) = LOG_DIR.get() {
        log_runtime(
            d,
            &format!(
                "export package ok={ok} skipped={skipped} -> {}",
                target.display()
            ),
        );
    }
    Ok(Some(PackageOut {
        path: target.to_string_lossy().to_string(),
        ok,
        skipped,
    }))
}

/// 单包上限：**3.6 GB**，不是 4 GB。
///
/// zip32 的偏移量是 u32（4 GiB），贴着上限装的话，最后一条加上中心目录就顶出去了 ——
/// 而 `ZipWriter` 越界是**报错**（不会写坏包），所以宁可早一点换包。
/// 条目数同理：6.5 万是硬上限，留 5 千给"每片都带的那份清单"。
const LIB_ZIP_MAX_BYTES: u64 = 3_600_000_000;
const LIB_ZIP_MAX_ENTRIES: u64 = 60_000;

/// 整库导出成**普通 zip**：原图（保留文件夹层级）+ `_AssetManager/` 里的库数据。
///
/// 和 `am_export_package`（`.F-AssetManager`）的区别：那个是给本软件双击导回的，
/// 这个是**给人用的** —— 换机备份、发给同事，任何解压软件都能打开，文件名带年月日。
/// 超过 4 GB / 6.5 万条自动分片（`part1`、`part2`…），单片时不带 `-part1` 尾巴。
#[tauri::command]
async fn am_export_library_zip(
    _app: AppHandle,
    state: State<'_, AppState>,
    path: Option<String>,
) -> Result<Option<am_core::LibraryZip>, String> {
    /* ① 先定库根 + 这个库自己的索引文件（锁用完就放，绝不带进 await） */
    let (root, index_db, data_dir) = {
        let a = lock(&state);
        let by_path = path
            .as_deref()
            .filter(|p| !p.trim().is_empty())
            .and_then(|p| a.lib_for_path(p));
        let id = by_path
            .or(a.current)
            .or_else(|| a.libs.first().map(|l| l.id))
            .ok_or_else(|| "还没有素材库：先在设置里加一个文件夹".to_string())?;
        let l = a
            .libs
            .iter()
            .find(|l| l.id == id)
            .ok_or_else(|| "这个素材库已经不在了".to_string())?;
        (
            l.root.clone(),
            am_core::reg::lib_file(&a.data_dir, id),
            a.data_dir.clone(),
        )
    };
    let lib_name = Path::new(&root)
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "素材库".into());
    let stem = format!(
        "{}-{}",
        am_core::pack::safe_file_stem(&lib_name),
        local_ymd()
    );

    /* ② 选落地的文件夹。分片数量要到装填时才知道，所以让用户选目录而不是选文件名 */
    let picked = rfd::AsyncFileDialog::new()
        .set_title("导出整个库（ZIP）：选一个文件夹放导出的包")
        .pick_folder()
        .await;
    let Some(dir) = picked else { return Ok(None) };
    let out_dir = dir.path().to_path_buf();

    /* ③ 重活搬出 async：整库读盘几分钟，不能占着运行时和锁 */
    let out = tauri::async_runtime::spawn_blocking(move || -> Result<am_core::LibraryZip, String> {
        /* 同样改成独立连接（0.5.14）：原来持全局锁打包，期间所有命令排队 */
        let a = open_app(&data_dir)?;
        a.export_library_zip(
            &root,
            &out_dir,
            &stem,
            LIB_ZIP_MAX_BYTES,
            LIB_ZIP_MAX_ENTRIES,
            Some(&index_db),
        )
    })
    .await
    .map_err(|e| format!("打包线程没能跑完（{e}）。请重试一次。"))??;

    if let Some(d) = LOG_DIR.get() {
        let names: Vec<&str> = out.parts.iter().map(|p| p.name.as_str()).collect();
        log_runtime(
            d,
            &format!(
                "export library zip files={} parts={} skipped={} oversized={} -> {}",
                out.files,
                out.parts.len(),
                out.skipped,
                out.oversized,
                names.join(",")
            ),
        );
    }
    Ok(Some(out))
}



/* ---------------- 0.8 分类（shelves）命令层 ----------------

   **本批纪律：只加不删。** 上面那套 0.7.x 的分类命令（`am_coll_*` / `am_snapshot_*` /
   `am_tag_*` / `am_group_*`，共 40 条）一个字都不动，旧界面还在用它们；0.8 的新命令
   在这里**并列**加一份，命名一律 `am_shelf_*`。等前端切完（W5）再由下一批删旧的那 40 条。

   这一层的纪律（照 `am_coll_list` 那批抄的）：
   · **不写业务逻辑**：每个命令只做「解析入参 → 借锁 → 转调 core → （必要时）把 core 的
     结构翻成前端 DTO」；
   · 参数能空的必须显式 `Option<T>`：前端传 `undefined` 时 Tauri 会把整条命令的参数丢掉
     （`app/src/data/source.ts:309` 有这条注释，踩过一次）；
   · 所有 DTO 一律 `#[derive(Serialize)]` + `#[serde(rename_all = "camelCase")]`。 */

use am_core::shelf::{ShelfKind, ShelfOpts, ShelfStore};
use am_core::shelf_recount::RecountState;

/// 侧栏一行 → 前端（`shelf` / `shelf` 的对象名沿用旧版的 `CollRow` 口径：camelCase）。
type ShelfRowOut = am_core::shelf::ShelfRow;

/// 出网前套用"计数是否可信"的判据（**AM081-510**）。
///
/// **规则只有一份**：这里**不重写** `item_cnt > 0 && cnt_at == 0` 那个条件，只调用
/// [`am_core::shelf::ShelfRow::shown_count`] —— 否则同一行会出现"列表里 `…`、详情里
/// `0`"，等于把 510 换个地方复发。
///
/// 成员型：`live_cnt` 取 `shown_count()`（陈旧/脏 → `None`，前端 `fmtCount` 出 `…`）。
/// `rule` 型：不动（它的张数在 `rule_cnt`，前端 rule 行读的是 `ruleCnt`）。
fn shelf_row_out(mut row: am_core::shelf::ShelfRow) -> ShelfRowOut {
    if row.kind.has_items() {
        row.live_cnt = row.shown_count();
    }
    row
}

/// 同上，批量版（列表命令用；避免每个调用点各写一遍 `.map`）。
fn shelf_rows_out(rows: Vec<am_core::shelf::ShelfRow>) -> Vec<ShelfRowOut> {
    rows.into_iter().map(shelf_row_out).collect()
}

/// 一页成员（`shelf_resolve::ShelfPage` 的 DTO：core 的结构不实现 Serialize —— 它是
/// 内部结构，字段改动不该直接影响 IPC 合同）。
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ShelfItemOut {
    /// 占位时也可能有（gid 还在，只是解析不到素材）
    gid: Option<i64>,
    seq: i64,
    added_at: i64,
    /// `live` / `libGone` / `rowGone` / `fileGone`（文案 key，前端按它选提示）
    state: &'static str,
    name: String,
    ext: String,
    size: i64,
    dir_path: String,
    rel_dir: String,
    w: Option<i32>,
    h: Option<i32>,
    mtime: i64,
    hash: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ShelfPageOut {
    items: Vec<ShelfItemOut>,
    next_cursor: Option<i64>,
    /// 规则型（`kind='rule'`）的下一页游标（不透明字符串；成员型不输出该字段）
    #[serde(skip_serializing_if = "Option::is_none")]
    next_rule_cursor: Option<String>,
    total: i64,
    live: Option<i64>,
    /// 筛选 / 排序查询（`am_shelf_query`）的下一页游标：`[排序键, gid]`
    /// （`name_asc` 第一维为已取条数）。默认 seq / 规则默认分页不输出。
    #[serde(skip_serializing_if = "Option::is_none")]
    next_query_cursor: Option<(i64, i64)>,
}

impl From<am_core::shelf_resolve::ShelfPage> for ShelfPageOut {
    fn from(p: am_core::shelf_resolve::ShelfPage) -> Self {
        ShelfPageOut {
            items: p
                .items
                .into_iter()
                .map(|i| ShelfItemOut {
                    gid: i.gid,
                    seq: i.seq,
                    added_at: i.added_at,
                    state: i.state.as_str(),
                    name: i.name,
                    ext: i.ext,
                    size: i.size,
                    dir_path: i.dir_path,
                    rel_dir: i.rel_dir,
                    w: i.w,
                    h: i.h,
                    mtime: i.mtime,
                    hash: i.hash,
                })
                .collect(),
            next_cursor: p.next_cursor,
            next_rule_cursor: p.next_rule_cursor,
            total: p.total,
            live: p.live,
            next_query_cursor: p.next_query_cursor,
        }
    }
}

/// 标签分组的一行（`shelf_groups::ShelfGroupRow` 的 DTO）。
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ShelfGroupOut {
    id: i64,
    name: String,
    color: Option<String>,
    sort: i64,
    created_at: i64,
}

/// 一张素材分别在哪些分类里（右键菜单 / 详情面板的"归类"区块）。
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AssetShelves {
    gid: i64,
    /// 标签名（含自动标签）
    tags: Vec<String>,
    /// 分组 / 快照名
    groups: Vec<String>,
}

/// 对账进度（**一次只跑一批**，前端循环调，见 `shelf_recount` 的 D3 注释）。
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RecountProgress {
    shelf: i64,
    processed: i64,
    live: i64,
    total: i64,
    done: bool,
}

impl RecountProgress {
    fn of(shelf: i64, st: &RecountState) -> Self {
        RecountProgress {
            shelf,
            processed: st.processed,
            live: st.live,
            total: st.total,
            done: st.done,
        }
    }
}

/// 修复报告（`shelf_recount::RepairReport` 的 DTO）。
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RepairOut {
    hashed: i64,
    rebound: i64,
    rebound_by_triple: i64,
    skipped_no_hash: i64,
    skipped_ambiguous: i64,
    batches: i64,
}

impl From<am_core::shelf_recount::RepairReport> for RepairOut {
    fn from(r: am_core::shelf_recount::RepairReport) -> Self {
        RepairOut {
            hashed: r.hashed,
            rebound: r.rebound,
            rebound_by_triple: r.rebound_by_triple,
            skipped_no_hash: r.skipped_no_hash,
            skipped_ambiguous: r.skipped_ambiguous,
            batches: r.batches,
        }
    }
}

/// 启动时归档旧数据的报告（`migrate_guard::MigrateReport` 的 DTO）。
///
/// `didArchive == false` + 两个空数组 = "这份库本来就是干净的，什么都没动"。
/// 设置页拿它显示"旧数据被我挪到哪了"——**改名不是删除**，用户要能看见这一点。
#[derive(Serialize, Default)]
#[serde(rename_all = "camelCase")]
struct MigrateReportOut {
    /// 被改名归档的文件（完整路径）
    archived: Vec<String>,
    /// 触发归档的旧表名
    legacy: Vec<String>,
    did_archive: bool,
    /// 当前真正生效的数据目录（用户最想确认的就是这个）
    data_dir: String,
}

/// 启动时的归档报告（只写一次；`am_data_report` 读它）。
static MIGRATE_REPORT: OnceLock<am_core::migrate_guard::MigrateReport> = OnceLock::new();

/// 对账的跨批状态（`am_shelf_recount` 是"调一次跑一批"，游标必须活在两次调用之间）。
///
/// 为什么放在壳层而不是 core：`RecountState` 的语义就是"调用方手里的进度"
/// （见 `shelf_recount.rs` 的 D3），core 里没有也不该有全局状态。换分类 / 跑完就删。
static RECOUNT_STATE: OnceLock<Mutex<HashMap<i64, RecountState>>> = OnceLock::new();

fn recount_states() -> &'static Mutex<HashMap<i64, RecountState>> {
    RECOUNT_STATE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 分类类型参数：`None` / 空串 = 全部四种；认不出来的值**明确报错**（不静默当全部）。
fn parse_kind(kind: Option<&str>) -> Result<Option<ShelfKind>, String> {
    match kind.map(|s| s.trim()).filter(|s| !s.is_empty()) {
        None => Ok(None),
        Some(s) => ShelfKind::parse(s)
            .map(Some)
            .ok_or_else(|| format!("未知的分类类型：{s}（只有 group / snap / tag / rule）")),
    }
}

/* ---- 分类本体 ---- */

#[tauri::command]
fn am_shelf_list(
    kind: Option<String>,
    state: State<'_, AppState>,
) -> Result<Vec<ShelfRowOut>, String> {
    let k = parse_kind(kind.as_deref())?;
    let a = lock(&state);
    Ok(shelf_rows_out(ShelfStore::list(a.shelf_db(), k)?))
}

/// 新建分类。
///
/// `rule` 是**追加的可选参数**（不是改名）：`kind = 'rule'` 要求规则非空
/// （`shelves` 的 CHECK 就是这么写的），所以"建一个自动标签"必须能把规则一起递进来。
/// 前端不传它就等于"没有规则"，只有 `tag` / `group` / `snap` 能建成。
#[tauri::command]
fn am_shelf_create(
    kind: String,
    name: String,
    color: Option<String>,
    grp: Option<i64>,
    rule: Option<am_core::reg::AutoRule>,
    state: State<'_, AppState>,
) -> Result<i64, String> {
    let k = parse_kind(Some(&kind))?
        .ok_or_else(|| "新建分类必须指定 kind（group / snap / tag / rule）".to_string())?;
    let opts = ShelfOpts {
        color: color.map(|c| c.trim().to_string()).filter(|c| !c.is_empty()),
        grp,
        sort: 0,
        rule,
    };
    let mut app = lock(&state);
    let id = ShelfStore::create(app.shelf_db(), k, &name, &opts)?;
    /* AM-0023：新建分类进命令簿（undo = 删掉这一行 / redo = 整行插回） */
    let after = am_core::undo::read_row(app.shelf_db(), "shelves", id).ok().flatten();
    note_step(
        &mut app,
        "shelf_create",
        vec![am_core::undo::Sub::TableRow {
            table: "shelves",
            pk: id,
            before: None,
            after,
        }],
    );
    Ok(id)
}

#[tauri::command]
fn am_shelf_rename(id: i64, name: String, state: State<'_, AppState>) -> Result<(), String> {
    let mut app = lock(&state);
    let before = shelf_cell(&app, "shelves", id, "name");
    ShelfStore::rename(app.shelf_db(), id, &name)?;
    let after = shelf_cell(&app, "shelves", id, "name");
    note_col(&mut app, "shelf_rename", "shelves", "name", id, before, after);
    Ok(())
}

/// 删一个分类。`backup = true` 时先把这一行（含成员）写成 JSON 存档再删
/// （施工图 §9.2 R12 的撤销基础）。备份落在 `<数据目录>/backup/shelf-del-*.json`。
#[tauri::command]
fn am_shelf_delete(
    id: i64,
    backup: Option<bool>,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let mut app = lock(&state);
    let path = if backup.unwrap_or(true) {
        Some(
            am_core::shelf_reset::backup_dir(&app.data_dir)
                .join(format!("shelf-del-{}-{}.json", id, db::now_ts())),
        )
    } else {
        None
    };
    /* AM-0023：删分类 = **整行 + 成员集合**一起记。
       subs 按 undo 顺序存 → [TableRow(插回父行), Members(把成员加回来)]；
       shelf_items 有 ON DELETE CASCADE，顺序反了成员会被 INSERT OR REPLACE 扫掉。 */
    let mut before = am_core::undo::read_row(app.shelf_db(), "shelves", id).ok().flatten();
    let members = am_core::undo::read_members(app.shelf_db(), id);
    /* item_cnt 要清零进快照：`Members` 的 undo 是走 `ShelfStore::add_items`，那是
       「item_cnt = item_cnt + 新增数」的增量写。父行原样插回去（item_cnt 已经是 N）
       再被加 N 次就成了 2N —— 所以快照里把它留 0，让那些成员自己把它加回 N。 */
    if let Some(r) = before.as_mut() {
        am_core::undo::zero_counter(r, "item_cnt");
    }
    /* AM-0023（DEF-22-2）：删分类前把该分类对应板 key 的**板表行**也快照进 undo。
       为什么：重做侧 `Members` 的 `remove_items` 会把成员在这些板 key 上的
       `board_items` 摆位清掉（AM081-530②），只记 TableRow+Members 的话撤销回来
       板是空的。四张板表（items/notes/links/ann）× 该分类的所有板 key（含旧形态
       `snap:/coll:/tag:`），行快照按可写列读；空表不出 sub。subs 按 undo 顺序
       → BoardRows 放最后（undo 时成员已回来、行原样插回；redo 时最先按板清掉）。 */
    let mut board_subs: Vec<am_core::undo::Sub> = Vec::new();
    let c = app.shelf_db();
    if let Ok(keys) = am_core::shelf::board_keys(c, id) {
        for key in &keys {
            for table in ["board_items", "board_notes", "board_links", "board_ann"] {
                let rows = am_core::undo::read_board_rows(c, table, key);
                if !rows.is_empty() {
                    board_subs.push(am_core::undo::Sub::BoardRows {
                        table,
                        board: key.clone(),
                        rows,
                    });
                }
            }
        }
    }
    ShelfStore::delete(app.shelf_db(), id, path.as_deref())?;
    let mut subs = vec![
        am_core::undo::Sub::TableRow {
            table: "shelves",
            pk: id,
            before,
            after: None,
        },
        am_core::undo::Sub::Members {
            shelf: id,
            added: Vec::new(),
            removed: members,
        },
    ];
    subs.extend(board_subs);
    note_step(&mut app, "shelf_delete", subs);
    Ok(())
}

#[tauri::command]
fn am_shelf_set_color(
    id: i64,
    color: Option<String>,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let c = color.map(|c| c.trim().to_string()).filter(|c| !c.is_empty());
    let mut app = lock(&state);
    let before = shelf_cell(&app, "shelves", id, "color");
    ShelfStore::set_color(app.shelf_db(), id, c.as_deref())?;
    let after = shelf_cell(&app, "shelves", id, "color");
    note_col(&mut app, "shelf_color", "shelves", "color", id, before, after);
    Ok(())
}

#[tauri::command]
fn am_shelf_set_group(
    id: i64,
    grp: Option<i64>,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let mut app = lock(&state);
    let before = shelf_cell(&app, "shelves", id, "grp");
    ShelfStore::set_group(app.shelf_db(), id, grp)?;
    let after = shelf_cell(&app, "shelves", id, "grp");
    note_col(&mut app, "shelf_group_set", "shelves", "grp", id, before, after);
    Ok(())
}

#[tauri::command]
fn am_shelf_get_rule(
    id: i64,
    state: State<'_, AppState>,
) -> Result<Option<am_core::reg::AutoRule>, String> {
    let a = lock(&state);
    ShelfStore::get_rule(a.shelf_db(), id)
}

#[tauri::command]
fn am_shelf_set_rule(
    id: i64,
    rule: am_core::reg::AutoRule,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let mut app = lock(&state);
    let before_json = shelf_cell(&app, "shelves", id, "rule_json");
    let before_cnt = shelf_cell(&app, "shelves", id, "rule_cnt");
    ShelfStore::set_rule(app.shelf_db(), id, &rule)?;
    /* 现场代码里 set_rule 是**两条列一起写**的：rule_json 换掉、rule_cnt 清成 NULL
       （计数得重算）—— 所以这里记两条 ColSet，撤销时规则与计数缓存一起回去。
       （cnt_at 归零不影响判定：rule_cnt 为 NULL 时本来就要重算。） */
    let after_json = shelf_cell(&app, "shelves", id, "rule_json");
    let after_cnt = shelf_cell(&app, "shelves", id, "rule_cnt");
    let mut subs: Vec<am_core::undo::Sub> = Vec::new();
    if before_json != after_json {
        subs.push(am_core::undo::Sub::ColSet {
            table: "shelves",
            col: "rule_json",
            rows: vec![(id, before_json, after_json)],
        });
    }
    if before_cnt != after_cnt {
        subs.push(am_core::undo::Sub::ColSet {
            table: "shelves",
            col: "rule_cnt",
            rows: vec![(id, before_cnt, after_cnt)],
        });
    }
    note_step(&mut app, "shelf_rule", subs);
    Ok(())
}

#[tauri::command]
fn am_shelf_copy(
    src: i64,
    dst_kind: String,
    name: String,
    state: State<'_, AppState>,
) -> Result<ShelfRowOut, String> {
    let k = parse_kind(Some(&dst_kind))?
        .ok_or_else(|| "复制到哪种分类？请指定 kind".to_string())?;
    let a = lock(&state);
    let new_id = ShelfStore::copy(a.shelf_db(), src, k, &name)?;
    let row = ShelfStore::get(a.shelf_db(), new_id)?
        .ok_or_else(|| "刚复制出来的分类又找不到了（并发删除？）".to_string())?;
    Ok(shelf_row_out(row))
}

#[tauri::command]
fn am_shelf_stats(
    id: i64,
    state: State<'_, AppState>,
) -> Result<am_core::shelf_resolve::ShelfStats, String> {
    let a = lock(&state);
    let app: &App = &a;
    am_core::shelf_resolve::stats(app.shelf_db(), app, id)
}

#[tauri::command]
fn am_shelf_tag_tree(
    state: State<'_, AppState>,
) -> Result<am_core::shelf_groups::ShelfTagTree, String> {
    let a = lock(&state);
    /* 自动标签（`kind='rule'`）的命中数：新建 / 改规则后 `rule_cnt` 被置 NULL（脏），
       超过 TTL 也视为过期。侧栏拉标签树前顺手算一次，行上的数字才是真数（不是 `…`）；
       没有规则或全新鲜时只走一次轻量 COUNT，不扫素材表（AM081-532）。 */
    am_core::shelf_rule::RuleQuery::refresh_stale(
        a.shelf_db(),
        &a.libs,
        db::now_ts(),
        am_core::shelf_rule::RULE_COUNT_TTL,
    )?;
    am_core::shelf_groups::tag_tree(a.shelf_db())
}

/* ---- 成员 ---- */

#[tauri::command]
fn am_shelf_items_page(
    id: i64,
    cursor: Option<i64>,
    limit: Option<i64>,
    state: State<'_, AppState>,
) -> Result<ShelfPageOut, String> {
    // 上限交给 core 的 `paging::clamp_limit`（前端传 100 万也不许一次全取）
    let limit = limit.unwrap_or(200).clamp(1, 2000) as usize;
    let a = lock(&state);
    let app: &App = &a;
    am_core::shelf_resolve::resolve_page(app.shelf_db(), app, id, cursor, limit)
        .map(ShelfPageOut::from)
}

/// 规则型（`kind='rule'`）分类的一页命中（AM081-532）。
///
/// 规则没有成员表：按规则跨库现算，分页游标是不透明字符串（`rule_cursor`）。
/// 前端 `ShelfView` 在 `kind === "rule"` 时走这条，其余 kind 仍走 `am_shelf_items_page`。
#[tauri::command]
fn am_shelf_rule_page(
    id: i64,
    cursor: Option<String>,
    limit: Option<i64>,
    state: State<'_, AppState>,
) -> Result<ShelfPageOut, String> {
    let limit = limit.unwrap_or(200).clamp(1, 2000) as usize;
    let a = lock(&state);
    let app: &App = &a;
    am_core::shelf_resolve::resolve_rule_page(
        app.shelf_db(),
        &app.libs,
        id,
        cursor.as_deref(),
        limit,
    )
    .map(ShelfPageOut::from)
}

/// 分类视图内带筛选 / 排序的一页（AM-0031）。
///
/// 成员型（分组 / 快照 / 标签）与规则型（自动标签）都走 `shelf_resolve::resolve_query`：
/// 条件全空且成员顺序 → 复用老路（seq 顺序 + 缺失占位原位）；否则与主列表同一套
/// 筛选 / 排序 / 跨库合并分页（`App::list_gids` / `App::list_rule`）。
/// 游标 `[排序键, gid]` 由上一次响应的 `nextQueryCursor` 原样回传。
#[tauri::command]
fn am_shelf_query(
    id: i64,
    filter: am_core::shelf_resolve::ShelfFilter,
    cursor: Option<(i64, i64)>,
    limit: Option<i64>,
    state: State<'_, AppState>,
) -> Result<ShelfPageOut, String> {
    let limit = limit.unwrap_or(200).clamp(1, 2000) as usize;
    let a = lock(&state);
    let app: &App = &a;
    am_core::shelf_resolve::resolve_query(app.shelf_db(), app, id, &filter, cursor, limit)
        .map(ShelfPageOut::from)
}

#[tauri::command]
fn am_shelf_items_add(
    id: i64,
    gids: Vec<i64>,
    state: State<'_, AppState>,
) -> Result<am_core::shelf::AddReport, String> {
    let mut app = lock(&state);
    let before = am_core::undo::read_members(app.shelf_db(), id);
    let rep = {
        let a: &App = &app;
        ShelfStore::add_filtered(a.shelf_db(), a, id, &gids)?
    };
    /* AM-0023：一次加 N 个成员 = **1 步**（整集合差集） */
    note_members(&mut app, id, &before);
    Ok(rep)
}

#[tauri::command]
fn am_shelf_items_add_from_shelf(
    dst: i64,
    src: i64,
    cap: Option<i64>,
    state: State<'_, AppState>,
) -> Result<am_core::shelf::AddReport, String> {
    let mut app = lock(&state);
    let before = am_core::undo::read_members(app.shelf_db(), dst);
    let rep = {
        let a: &App = &app;
        ShelfStore::add_from_shelf(a.shelf_db(), a, dst, src, cap.map(|c| c.max(1) as usize))?
    };
    /* 从另一个分类搬一批进来 = **1 步**（搬了多少就记多少） */
    note_members(&mut app, dst, &before);
    Ok(rep)
}

#[tauri::command]
fn am_shelf_items_add_from_rule(
    dst: i64,
    rule_shelf: i64,
    cap: Option<i64>,
    state: State<'_, AppState>,
) -> Result<am_core::shelf::AddReport, String> {
    let mut app = lock(&state);
    let before = am_core::undo::read_members(app.shelf_db(), dst);
    let rep = {
        let a: &App = &app;
        ShelfStore::add_from_rule(a.shelf_db(), a, dst, rule_shelf, cap.map(|c| c.max(1) as usize))?
    };
    /* 按规则一次收进来的那批 = **1 步** */
    note_members(&mut app, dst, &before);
    Ok(rep)
}

#[tauri::command]
fn am_shelf_items_remove(
    app: AppHandle,
    id: i64,
    gids: Vec<i64>,
    state: State<'_, AppState>,
) -> Result<usize, String> {
    let n = {
        let mut a = lock(&state);
        let before = am_core::undo::read_members(a.shelf_db(), id);
        let n = ShelfStore::remove_items(a.shelf_db(), id, &gids)?;
        /* AM-0023：一次移出 N 个成员 = **1 步**（差集进 Sub::Members） */
        note_members(&mut a, id, &before);
        n
    };
    /* AM081-529/530①：成员被移除后，**别的窗口**（板窗 Delete / 主窗分类视图）打开的
       侧栏计数与分类视图都可能过期。`emit` 是广播口径（Tauri 2），主窗在
       `App.tsx` 里监听 `shelf://changed` → 对账 + 刷侧栏 + 重载分类视图。
       没有新增 IPC 命令，白名单不变。 */
    if n > 0 {
        let _ = app.emit(
            "shelf://changed",
            serde_json::json!({ "id": id, "removed": n }),
        );
    }
    Ok(n)
}

#[tauri::command]
fn am_shelves_of_asset(gid: i64, state: State<'_, AppState>) -> Result<Vec<ShelfRowOut>, String> {
    let a = lock(&state);
    Ok(shelf_rows_out(ShelfStore::of_asset(a.shelf_db(), gid)?))
}

/// 一批素材各自的归类（右键菜单一次查完；逐张查会变成 N 次 IPC + N 次 prepare）。
#[tauri::command]
fn am_shelves_of_assets(
    gids: Vec<i64>,
    state: State<'_, AppState>,
) -> Result<Vec<AssetShelves>, String> {
    let a = lock(&state);
    let mut out: Vec<AssetShelves> = Vec::with_capacity(gids.len());
    for gid in gids {
        let rows = ShelfStore::of_asset(a.shelf_db(), gid)?;
        let mut tags: Vec<String> = Vec::new();
        let mut groups: Vec<String> = Vec::new();
        for r in rows {
            match r.kind {
                ShelfKind::Tag | ShelfKind::Rule => tags.push(r.name),
                ShelfKind::Group | ShelfKind::Snap => groups.push(r.name),
            }
        }
        out.push(AssetShelves { gid, tags, groups });
    }
    Ok(out)
}

/// 这张素材命中了哪些自动标签（**按规则现算**，不是"它被手工加进了哪个"）。
#[tauri::command]
fn am_shelf_rules_for(gid: i64, state: State<'_, AppState>) -> Result<Vec<String>, String> {
    let a = lock(&state);
    let app: &App = &a;
    am_core::shelf_rule::names_matching_gid(app.shelf_db(), &app.libs, gid)
}

/* ---- 标签分组 ---- */

#[tauri::command]
fn am_shelf_group_list(state: State<'_, AppState>) -> Result<Vec<ShelfGroupOut>, String> {
    let a = lock(&state);
    let rows = am_core::shelf_groups::ShelfGroups::list(a.shelf_db())?;
    Ok(rows
        .into_iter()
        .map(|g| ShelfGroupOut {
            id: g.id,
            name: g.name,
            color: g.color,
            sort: g.sort,
            created_at: g.created_at,
        })
        .collect())
}

#[tauri::command]
fn am_shelf_group_new(name: String, state: State<'_, AppState>) -> Result<i64, String> {
    let mut app = lock(&state);
    let id = am_core::shelf_groups::ShelfGroups::create(app.shelf_db(), &name, None)?;
    let after = am_core::undo::read_row(app.shelf_db(), "shelf_groups", id)
        .ok()
        .flatten();
    note_step(
        &mut app,
        "shelf_group_new",
        vec![am_core::undo::Sub::TableRow {
            table: "shelf_groups",
            pk: id,
            before: None,
            after,
        }],
    );
    Ok(id)
}

#[tauri::command]
fn am_shelf_group_rename(id: i64, name: String, state: State<'_, AppState>) -> Result<(), String> {
    let mut app = lock(&state);
    let before = shelf_cell(&app, "shelf_groups", id, "name");
    am_core::shelf_groups::ShelfGroups::rename(app.shelf_db(), id, &name)?;
    let after = shelf_cell(&app, "shelf_groups", id, "name");
    note_col(&mut app, "shelf_group_rename", "shelf_groups", "name", id, before, after);
    Ok(())
}

#[tauri::command]
fn am_shelf_group_set_color(
    id: i64,
    color: Option<String>,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let c = color.map(|c| c.trim().to_string()).filter(|c| !c.is_empty());
    let mut app = lock(&state);
    let before = shelf_cell(&app, "shelf_groups", id, "color");
    am_core::shelf_groups::ShelfGroups::set_color(app.shelf_db(), id, c.as_deref())?;
    let after = shelf_cell(&app, "shelf_groups", id, "color");
    note_col(&mut app, "shelf_group_color", "shelf_groups", "color", id, before, after);
    Ok(())
}

#[tauri::command]
fn am_shelf_group_delete(id: i64, state: State<'_, AppState>) -> Result<(), String> {
    let mut app = lock(&state);
    let before = am_core::undo::read_row(app.shelf_db(), "shelf_groups", id)
        .ok()
        .flatten();
    /* 删分组会把成员标签的 shelves.grp 清成 NULL（ON DELETE SET NULL）——
       受影响的那些行要在删**之前**读出来，撤销时才知道要把谁写回来 */
    let affected = am_core::undo::shelves_in_group(app.shelf_db(), id);
    am_core::shelf_groups::ShelfGroups::delete(app.shelf_db(), id)?;
    let mut subs: Vec<am_core::undo::Sub> = vec![am_core::undo::Sub::TableRow {
        table: "shelf_groups",
        pk: id,
        before,
        after: None,
    }];
    if !affected.is_empty() {
        let rows: Vec<(i64, Option<String>, Option<String>)> = affected
            .into_iter()
            .map(|shelf| (shelf, Some(id.to_string()), None))
            .collect();
        subs.push(am_core::undo::Sub::ColSet {
            table: "shelves",
            col: "grp",
            rows,
        });
    }
    note_step(&mut app, "shelf_group_delete", subs);
    Ok(())
}

/* ---- 维护 / 破坏性 ---- */

/// 对账：**一次只跑一批**（前端循环调用，直到 `done`）。
///
/// 游标活在 [`recount_states`] 里 —— 命令是无状态的，进度必须由壳层记住；
/// 换一个分类不受影响，跑完（`done`）自动清掉。
#[tauri::command]
fn am_shelf_recount(
    id: i64,
    batch: Option<i64>,
    state: State<'_, AppState>,
) -> Result<RecountProgress, String> {
    let n = batch.unwrap_or(2000).clamp(1, am_core::shelf_recount::BATCH_LIMIT as i64) as usize;
    let a = lock(&state);
    let app: &App = &a;
    let mut st = {
        let mut map = recount_states().lock().unwrap_or_else(|e| e.into_inner());
        match map.remove(&id) {
            // 上一次已经跑完 / 从没跑过 → 从头开始
            None => am_core::shelf_recount::recount_begin(app.shelf_db(), id)?,
            Some(s) if s.done => am_core::shelf_recount::recount_begin(app.shelf_db(), id)?,
            Some(s) => s,
        }
    };
    am_core::shelf_recount::recount_batch(app.shelf_db(), &app.libs, id, &mut st, n)?;
    if !st.done {
        // 没跑完 → 把游标放回去，下次接着走
        let mut map = recount_states().lock().unwrap_or_else(|e| e.into_inner());
        map.insert(id, st.clone());
    }
    Ok(RecountProgress::of(id, &st))
}

/// 修复：补 hash + 用 hash / `(name,size,mtime)` 把失效的 gid 认回来（全部分类）。
#[tauri::command]
fn am_shelf_repair(
    limit: Option<i64>,
    state: State<'_, AppState>,
) -> Result<RepairOut, String> {
    let batch = limit.unwrap_or(am_core::shelf_recount::BATCH_LIMIT as i64).max(1) as usize;
    let a = lock(&state);
    let app: &App = &a;
    am_core::shelf_recount::repair_all(app.shelf_db(), &app.libs, batch).map(RepairOut::from)
}

/// 清空壳：删掉"一个成员都没有"的分类（`kind <> 'rule'`，宽限 0 秒 —— 用户显式点的）。
#[tauri::command]
fn am_shelf_prune_empty(
    dry_run: Option<bool>,
    state: State<'_, AppState>,
) -> Result<am_core::shelf_detach::PruneStat, String> {
    let a = lock(&state);
    am_core::shelf_detach::prune_empty(a.shelf_db(), 0, dry_run.unwrap_or(true))
}

/// 清无主占位（附录 A5）：默认**只预览**（`PruneOpts.dry_run` 的默认值就是 true）。
#[tauri::command]
fn am_shelf_prune_placeholders(
    opts: am_core::shelf_detach::PruneOpts,
    state: State<'_, AppState>,
) -> Result<am_core::shelf_detach::PrunePreview, String> {
    let a = lock(&state);
    let app: &App = &a;
    am_core::shelf_detach::prune_placeholders(app.shelf_db(), app, &opts)
}

/// 清空分类数据（power user 的"从头再来"）。`dry_run = true` 只算条数，一个字节都不写。
#[tauri::command]
fn am_shelf_maintenance_reset(
    scope: am_core::shelf_reset::ResetScope,
    dry_run: Option<bool>,
    state: State<'_, AppState>,
) -> Result<am_core::shelf_reset::ResetPlan, String> {
    let dry = dry_run.unwrap_or(true);
    /* 预览不动连接：dry-run 只读条数，卸载再重载纯属白折腾（而且界面会闪一下"没有库"）。 */
    if dry {
        let a = lock(&state);
        let app: &App = &a;
        return am_core::shelf_reset::reset(app.shelf_db(), app, &scope, true);
    }

    /* 真执行：**先把所有库连接摘掉**（照 `am_lib_remove` 的顺序）。
       为什么必须：`reset` 要把每个 `lib.db` 移进回收站，而 `app.libs` 里的句柄正占着它 ——
       Windows 上必然 `os error 32（另一个程序正在使用此文件）`。原来的代码没摘，
       于是"事务已经把分类删完了、紧接着删文件失败"，用户看到报错、分类却已经没了。 */
    let lib_ids: Vec<i64> = {
        let a = lock(&state);
        a.lib_ids()
    };
    {
        let mut a = lock(&state);
        for id in lib_ids {
            a.unload_lib(id);
        }
    }

    let out = {
        let a = lock(&state);
        let app: &App = &a;
        am_core::shelf_reset::reset(app.shelf_db(), app, &scope, false)
    };

    /* **无论成功失败都要重读库列表**：失败时若停在"零个库"的状态，界面会以为库全丢了，
       而用户真正该看到的是"操作失败、库还在"。 */
    {
        let mut a = lock(&state);
        a.reload_libs();
    }

    let plan = out?;
    /* 文件没能搬走的那些：**不当作失败**（行已经删了，回滚更难收拾），
       但必须说清楚 —— 一行日志 + 返回值里带 `failed` 列表。 */
    let mut stuck: Vec<String> = Vec::new();
    stuck.extend(plan.lib_files.failed.iter().cloned());
    stuck.extend(plan.marker_files.failed.iter().cloned());
    stuck.extend(plan.thumb_dirs.failed.iter().cloned());
    if !stuck.is_empty() {
        let msg = format!(
            "分类已清空，但 {} 个文件未能移入回收站（多半是被预览窗 / 缩略图占用）：{}",
            stuck.len(),
            stuck.join("；")
        );
        log_runtime_opt(&msg);
        eprintln!("[AssetManager] {msg}");
    }
    // 主窗列表要立刻反映"分类没了"（与其它破坏性命令同一条刷新链路）
    Ok(plan)
}

/// 从备份恢复（`path` 省略 = 用备份目录里**最新的一份**）。
#[tauri::command]
fn am_shelf_restore_backup(
    path: Option<String>,
    state: State<'_, AppState>,
) -> Result<am_core::shelf_reset::RestoreReport, String> {
    let a = lock(&state);
    let target = match path.filter(|p| !p.trim().is_empty()) {
        Some(p) => PathBuf::from(p),
        None => am_core::shelf_reset::list_backups(&a.data_dir)
            .into_iter()
            .next()
            .map(|e| PathBuf::from(e.path))
            .ok_or_else(|| "备份目录里没有任何备份".to_string())?,
    };
    am_core::shelf_reset::restore_backup(a.shelf_db(), &target)
}

#[tauri::command]
fn am_shelf_list_backups(
    state: State<'_, AppState>,
) -> Result<Vec<am_core::shelf_reset::BackupEntry>, String> {
    let a = lock(&state);
    Ok(am_core::shelf_reset::list_backups(&a.data_dir))
}

/* ---------------- 分类文件的导出 / 导入 / 合并（0.8，`core/src/shelf_io.rs`） ----------------

   前身是 `am_snapshot_export` / `_import` / `_export_zip` / `_combine`（删于 W6）。
   文件格式换成 `schema: 2`：条目是 `{gid, hash, name, size}` —— 身份是**素材 id**，
   哈希只作辅助（施工图 §3.2：同内容两份副本必须是两个成员）。 */

/// 导出一个分类为 JSON 清单。返回最终路径，取消 = None。
///
/// 前端 `source.shelfExportManifest(id)` 直接拿这个字符串去 toast（"已导出到 X"）。
#[tauri::command]
async fn am_shelf_export(
    state: State<'_, AppState>,
    id: i64,
) -> Result<Option<String>, String> {
    let (json, stem) = {
        let a = lock(&state);
        let app: &App = &a;
        let row = am_core::shelf::ShelfStore::get(app.shelf_db(), id)?
            .ok_or_else(|| format!("没有这个分类（#{id}），可能已被删除"))?;
        let json = am_core::shelf_io::export_json(app.shelf_db(), app, id)?;
        (json, am_core::pack::safe_file_stem(&row.name))
    };
    let picked = rfd::AsyncFileDialog::new()
        .set_title("导出分类清单（只含成员清单，不含原图）")
        .set_file_name(format!("{stem}.S-AssetManager"))
        .add_filter("AssetManager 分类清单", &["S-AssetManager", "json"])
        .save_file()
        .await;
    let Some(h) = picked else { return Ok(None) };
    let path = h.path().to_path_buf();
    std::fs::write(&path, json).map_err(|e| format!("写不了 {}：{e}", path.display()))?;
    log_runtime_opt(&format!("shelf export id={id} -> {}", path.display()));
    Ok(Some(path.to_string_lossy().to_string()))
}

/// 导出"原图打包"：**0.8 不提供**，恒返回 `null`。
///
/// 保留命令而不是删掉：前端已经有一处调用点（`source.shelfExportZip`），
/// 让它拿到 `null` 后把入口藏起来，比"命令不存在 → 运行时报错"干净。
/// 为什么不做：素材基本是已压过的图片，deflate 几乎不省体积却要重读几百 MB，
/// 而 zip32 的 4 GB / 6.5 万条上限会引出"分包"这套交互（理由详见 `shelf_io` 头注释）。
#[tauri::command]
fn am_shelf_export_zip(
    state: State<'_, AppState>,
    id: i64,
) -> Result<Option<Vec<u8>>, String> {
    let a = lock(&state);
    Ok(am_core::shelf_io::export_zip(a.shelf_db(), id))
}

/// 导入一份分类清单（或先 dry-run 预览）。
///
/// `json = None` → 弹文件选择框读一份（界面上"导入分类"就是这个路径）；
/// 给了 `json` → 直接用它（测试 / CLI / 预览后确认这两步复用同一个命令）。
/// `dry_run = true` 只算不写：返回的 `ImportReport` 就是预览
///（新增 N / 并入 M / 跳过 K / 会改名成什么）。
#[tauri::command]
async fn am_shelf_import(
    state: State<'_, AppState>,
    json: Option<String>,
    dry_run: bool,
) -> Result<Option<am_core::shelf_io::ImportReport>, String> {
    let text = match json {
        Some(t) => t,
        None => {
            let picked = rfd::AsyncFileDialog::new()
                .set_title("导入分类清单")
                /* 新后缀优先，老文件（.json）继续认：用户手里还留着一堆导出文件 */
                .add_filter("AssetManager 分类清单", &["S-AssetManager", "json"])
                .pick_file()
                .await;
            let Some(h) = picked else { return Ok(None) };
            read_import_text(h.path())?
        }
    };
    let a = lock(&state);
    let app: &App = &a;
    let r = am_core::shelf_io::import_json(app.shelf_db(), app, &text, dry_run)?;
    log_runtime_opt(&format!(
        "shelf import dry_run={dry_run} {}：新增 {} / 已有 {} / 跳过 {}",
        r.name, r.inserted, r.existed, r.dropped
    ));
    Ok(Some(r))
}

/// 合并 / 交集 / 差集：任意 kind 的多个分类 → 一份**新的** `kind='snap'` 分类。
///
/// 返回新分类 id（前端拿它去刷新侧栏 / 直接打开）。
#[tauri::command]
fn am_shelf_combine(
    ids: Vec<i64>,
    name: String,
    mode: String,
    state: State<'_, AppState>,
) -> Result<i64, String> {
    let a = lock(&state);
    let app: &App = &a;
    am_core::shelf_io::combine(app.shelf_db(), app, &ids, &name, &mode)
}

/// 移库前先看条数（确认框里那几行）。
#[tauri::command]
fn am_lib_remove_plan(
    lib_id: i64,
    state: State<'_, AppState>,
) -> Result<am_core::lib_remove::LibRemovePreview, String> {
    let a = lock(&state);
    let app: &App = &a;
    am_core::lib_remove::lib_remove_dry_run(app.shelf_db(), app, lib_id)
}

/// 移库（真执行）。**先把库从内存里摘掉**再动手：`lib.db` 被自己的句柄占着时搬不动
/// （Windows 的文件锁），这是 `lib_remove` 头注释里点明的调用前提。
#[tauri::command]
fn am_lib_remove(
    lib_id: i64,
    plan: am_core::lib_remove::LibRemovePlan,
    state: State<'_, AppState>,
) -> Result<am_core::lib_remove::LibRemoveReport, String> {
    let (rep, root) = {
        let mut a = lock(&state);
        let root = a
            .libs
            .iter()
            .find(|l| l.id == lib_id)
            .map(|l| l.root.clone())
            .unwrap_or_default();
        a.unload_lib(lib_id);
        let app: &App = &a;
        let rep = am_core::lib_remove::lib_remove(app.shelf_db(), app, lib_id, &plan)?;
        (rep, root)
    };
    {
        let mut a = lock(&state);
        a.reload_libs();
        if a.current == Some(lib_id) {
            a.current = a.libs.first().map(|l| l.id);
        }
    }
    log_runtime_opt(&format!(
        "lib_remove #{lib_id}（{root}）：摘分类 {} 条 / 素材进回收站 {} 个 / 索引删除={}",
        rep.members_detached, rep.files_trashed, rep.index_deleted
    ));
    Ok(rep)
}

/// 启动时的旧数据归档报告（设置页"旧数据被我挪到哪了"）。
#[tauri::command]
fn am_data_report(state: State<'_, AppState>) -> Result<MigrateReportOut, String> {
    let dir = {
        let a = lock(&state);
        a.data_dir.to_string_lossy().to_string()
    };
    let rep = MIGRATE_REPORT.get().cloned().unwrap_or_default();
    Ok(MigrateReportOut {
        archived: rep
            .archived
            .iter()
            .map(|p| p.to_string_lossy().to_string())
            .collect(),
        legacy: rep.legacy.clone(),
        did_archive: rep.did_archive(),
        data_dir: dir,
    })
}

/* ---- 板 ---- */

/// 开板时最多铺多少张（与 `am_coll_open` 的口径一致：先铺一屏的量，多的提示"还有更多"）。
const SHELF_OPEN_LIMIT: usize = 400;

/// 打开一个分类的灵感板（board key = `shelf:<id>`）。
///
/// 与 `am_coll_open` 的差别只有"成员从哪来"：这边走 0.8 的 `shelf_resolve`
/// （规则型走 `shelf_rule`），板**本身**的摆位 / 标注 / 便签 / 连线全是既有那一套，
/// 一行都没改。
#[tauri::command]
async fn am_shelf_open(
    app: AppHandle,
    state: State<'_, AppState>,
    id: i64,
) -> Result<usize, String> {
    /// 上板前的原始条目（`px` 要等总张数确定后才能选档，所以先攒着）
    struct Raw {
        gid: i64,
        mtime: i64,
        w: u32,
        h: u32,
        name: String,
        path: String,
    }
    let (row, items, total) = {
        let a = lock(&state);
        let app_ref: &App = &a;
        let row = ShelfStore::get(app_ref.shelf_db(), id)?
            .ok_or_else(|| "这个分类已经不在了".to_string())?;
        /* AM081-530②：打开这块板时清掉这个分类对应板上的孤儿摆位行
           （成员已不在 `shelf_items` 里）。只动 `shelf:<id>` 与旧 `snap:/coll:/tag:`
           形态的本分类 key；别的板一行不碰；规则型跳过。 */
        let pruned = ShelfStore::prune_board_orphans(app_ref.shelf_db(), id)?;
        if pruned > 0 {
            log_runtime_opt(&format!("shelf_open #{id} prune board_items {pruned}"));
        }
        let mut raw: Vec<Raw> = Vec::new();
        let total;
        if row.kind.has_items() {
            let page = am_core::shelf_resolve::resolve_page(
                app_ref.shelf_db(),
                app_ref,
                id,
                None,
                SHELF_OPEN_LIMIT,
            )?;
            total = page.total;
            for it in &page.items {
                // 占位（灰卡）不上板：板上没有文件可画，塞进去只会是一堆空白框
                let Some(g) = it.gid else { continue };
                if it.state.is_placeholder() {
                    continue;
                }
                raw.push(Raw {
                    gid: g,
                    mtime: it.mtime,
                    w: it.w.unwrap_or(0).max(0) as u32,
                    h: it.h.unwrap_or(0).max(0) as u32,
                    name: it.name.clone(),
                    path: join_dir_name(&it.dir_path, &it.name),
                });
            }
        } else {
            // 规则型：命中集不落库，逐库查一页拼起来（跨库天然支持）
            let rule = row
                .rule_json
                .as_deref()
                .and_then(am_core::reg::parse_rule)
                .ok_or_else(|| format!("「{}」的规则读不出来", row.name))?;
            for lib in &app_ref.libs {
                if raw.len() >= SHELF_OPEN_LIMIT {
                    break;
                }
                let left = SHELF_OPEN_LIMIT - raw.len();
                for hit in am_core::shelf_rule::RuleQuery::page(&lib.conn, &rule, None, left)? {
                    let path = join_dir_name(&hit.dir_path, &hit.name);
                    raw.push(Raw {
                        gid: am_core::gid(lib.id, hit.id),
                        mtime: hit.mtime,
                        w: hit.w.unwrap_or(0).max(0) as u32,
                        h: hit.h.unwrap_or(0).max(0) as u32,
                        name: hit.name,
                        path,
                    });
                }
            }
            // 规则的总数由 `refresh_counts` 维护（D1）；没算过就按这次查到的算
            total = row.rule_cnt.unwrap_or(raw.len() as i64);
        }
        let px = board_px_for(raw.len());
        let items: Vec<BoardItem> = raw
            .into_iter()
            .map(|r| board_item(r.gid, r.mtime, r.w, r.h, r.name, r.path, px))
            .collect();
        (row, items, total)
    };
    let shown = items.len();
    let title = format!("灵感板 · {}", row.name);
    let key = format!("shelf:{id}");
    let boot = serde_json::json!({
        "board": key,
        "shelf": { "id": id, "kind": row.kind.as_str(), "name": row.name },
        "title": title,
        "items": items,
        "more": total > shown as i64,
        "total": total,
    });
    spawn_board(&app, &key, &title, boot)?;
    Ok(shown)
}

/// 目录 + 文件名的绝对路径（`dir` 可能带或不带尾分隔符；空目录就原样返回名字）。
///
/// 为什么不用 `am_core::join_path`：那是 core 内部的私有函数（`lib.rs:3154`），
/// 壳层拿不到；这里只是拼一个给人看的路径，不值得把它 pub 出来。
fn join_dir_name(dir: &str, name: &str) -> String {
    let d = dir.trim_end_matches(['/', '\\']);
    if d.is_empty() {
        return name.to_string();
    }
    format!("{d}\\{name}")
}

/// 分类板里的 Ctrl+V：存盘入库 → 加进这个分类（只建关联，原文件不动）。
///
/// 为什么不复用 `paste_into`：那个函数的目标类型是 `PasteSink`（tag / snap / coll），
/// 给它加第四个分支就要改动三条既有入口的匹配与文案 —— 而这一批的纪律是"只加不删"。
/// 这里走同一批**既有辅助**（`save_clip_png` / `refresh_dirs` / `remember_shot_dir` /
/// `board_item`），只是最后一步换成 `ShelfStore::add_filtered`。
#[tauri::command]
async fn am_shelf_paste(
    app: AppHandle,
    state: State<'_, AppState>,
    id: i64,
) -> Result<BoardItem, String> {
    // 落点 = 当前库根（与标签板同口径：粘进来的图必须落在能查到的库里）
    let dir: PathBuf = {
        let a = lock(&state);
        a.current_lib_id()
            .and_then(|i| a.lib_root(i).ok())
            .map(PathBuf::from)
    }
    .unwrap_or_else(shot_dir);
    let (target, cw, ch) = save_clip_png(&dir)?;
    let saved = target.to_string_lossy().to_string();

    {
        let mut a = lock(&state);
        if a.lib_for_path(&saved).is_some() {
            let mut set: HashSet<PathBuf> = HashSet::new();
            set.insert(dir.clone());
            refresh_dirs(&mut a, &set);
        } else {
            drop(a);
            remember_shot_dir(&app);
        }
    }

    let (lib_id, local) = {
        let a = lock(&state);
        let lib_id = a.lib_for_path(&saved).ok_or_else(|| {
            format!("图片已存到 {saved}，但它所在的目录没能加入素材库，所以这次没进分类")
        })?;
        let local = db::asset_id_by_path(a.conn_for_path(&saved)?, &saved)?.ok_or_else(|| {
            format!("图片已存到 {saved}，但索引里还没找到它 —— 稍等一下再按一次 Ctrl+V")
        })?;
        (lib_id, local)
    };
    let g = am_core::gid(lib_id, local);

    let added = {
        let a = lock(&state);
        let app_ref: &App = &a;
        ShelfStore::add_filtered(app_ref.shelf_db(), app_ref, id, &[g])?
    };
    if added.inserted == 0 {
        return Err(format!(
            "图片已存到 {saved}，但这次没能加进「{}」",
            added.shelf.name
        ));
    }
    let asset = {
        let a = lock(&state);
        a.asset(g)?
    }
    .ok_or_else(|| "素材刚入库就又找不到了，请重试".to_string())?;
    if let Some(parent) = target.parent() {
        let _ = app.emit("fs://changed", vec![parent.to_string_lossy().to_string()]);
    }
    log_runtime_opt(&format!(
        "shelf paste shelf={id} -> {saved}（新增关联 1 条）"
    ));
    Ok(board_item(
        g,
        asset.mtime,
        asset.width.unwrap_or(cw as i64).max(0) as u32,
        asset.height.unwrap_or(ch as i64).max(0) as u32,
        asset.name.clone(),
        asset.path.clone(),
        1024,
    ))
}

/// 记一行运行时日志（没有日志目录时什么都不做）
fn log_runtime_opt(msg: &str) {
    if let Some(d) = LOG_DIR.get() {
        log_runtime(d, msg);
    }
}

/// 把一串路径压成一行短日志（最多列 3 条 —— 批量复制几百张时不能把日志刷爆）。
///
/// AM-0038：「复制原文件」原来**成功失败都不留痕**，出了事只能猜。
/// 现在贴图复制 / 主窗复制各写一行，QA 拿 runtime.log 就能对上「点了几次、成了几次」。
fn brief_paths(list: &[std::path::PathBuf]) -> String {
    let head: Vec<String> = list
        .iter()
        .take(3)
        .map(|p| p.display().to_string())
        .collect();
    if list.len() > head.len() {
        format!("{} …(+{})", head.join(" | "), list.len() - head.len())
    } else {
        head.join(" | ")
    }
}

/* ---------------- 复制 / 另存 ---------------- */

/// 复制**原文件**（CF_HDROP：粘到 PS / 资源管理器是文件，不是位图）
/// 贴图右键「以原始尺寸存到截图库」：把这张图**原样**复制进
/// `screenshots`（与 assetmanager.exe 同级，也就是软件自己的截图库），
/// **不缩放、不重编码**——owner 要的是原始尺寸的原件，重新编码会掉画质。
/// 重名就加 ` (2)`，和资源管理器一个习惯。
/// 主窗把「设置 → 外观 → 主题」**解析后**的值推过来（"跟随系统"时推的就是系统深浅，
/// 系统一切换前端会重推）。贴图窗口建窗时读它，
/// 这样浅色主题下贴图的右键菜单才是浅色的（owner 2026-11-18 第 6 条）。
///
/// 推过之后 `ui_theme()` 就不再去看系统值 —— 但如果前端一次都没推（比如主窗还没起来），
/// 附属窗拿到的仍是 `system_theme_code()` 的结论。
#[tauri::command]
fn am_ui_theme(theme: String) {
    let v = if theme == "light" { 1 } else { 2 };
    UI_THEME.store(v, std::sync::atomic::Ordering::SeqCst);
}

/// 贴图「蓝色边框」开关：写全局 + 广播给**所有**贴图窗口（包括发起调用的这一张）。
///
/// 为什么要广播而不是只改自己：每张贴图是独立 webview，各改各的话，
/// 用户关掉手上这张，屏幕上其他张还亮着蓝边 —— 看到的就是"开关坏了"。
#[tauri::command]
fn am_peek_set_frame(app: tauri::AppHandle, on: bool) {
    PEEK_FRAME.store(on, std::sync::atomic::Ordering::SeqCst);
    let _ = app.emit("peek:frame", on);
}

#[tauri::command]
fn am_peek_save_lib(path: String, state: State<AppState>) -> Result<String, String> {
    let from = PathBuf::from(&path);
    if !from.is_file() {
        return Err("原文件已经不在了".into());
    }
    /* 0.5.14：以前只判 `is_file()` 就能把**任意**文件复制进截图库（任意文件读取原语）。
       贴图窗自己会传素材路径 / 截图目录里的文件，两者都在 `path_trusted` 的白名单内。 */
    ensure_path_trusted(&lock(&state), "另存", &from)?;
    let dir = shot_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("建不了截图目录 {}：{e}", dir.display()))?;
    let stem = from
        .file_stem()
        .map(|v| v.to_string_lossy().to_string())
        .unwrap_or_else(|| "图片".into());
    let ext = from
        .extension()
        .map(|v| v.to_string_lossy().to_string())
        .unwrap_or_else(|| "png".into());
    let mut target = dir.join(format!("{stem}.{ext}"));
    let mut n = 2;
    while target.exists() {
        target = dir.join(format!("{stem} ({n}).{ext}"));
        n += 1;
    }
    std::fs::copy(&from, &target).map_err(|e| format!("写入截图库失败：{e}"))?;
    if let Some(d) = LOG_DIR.get() {
        log_runtime(d, &format!("peek save-lib {path} -> {}", target.display()));
    }
    Ok(target.to_string_lossy().to_string())
}

/// 贴图「复制原文件」：0.5.14 起只收可信路径（原来任意路径都能进系统剪贴板）。
///
/// AM-0038：**成功失败都要在 runtime.log 留一行**。前端原来把 reject 吞了，
/// 「路径闸门拒绝了」与「剪贴板被占用」在日志里长得一模一样 —— 都等于没写。
/// 现在照 `am_peek_save_lib` / `am_key_recent` 的口径，把结论落到日志里；
/// 锁只护住路径闸门那一段，剪贴板与日志都不持锁做（持锁不做 I/O）。
#[tauri::command]
fn am_peek_copy_file(paths: Vec<String>, state: State<AppState>) -> Result<(), String> {
    let list: Vec<PathBuf> = paths.iter().map(PathBuf::from).collect();
    let gate = {
        let app = lock(&state);
        list.iter()
            .try_for_each(|p| ensure_path_trusted(&app, "复制", p))
    };
    if let Err(e) = gate {
        log_runtime_opt(&format!(
            "peek copy FAIL gate n={} {}：{e}",
            list.len(),
            brief_paths(&list)
        ));
        return Err(e);
    }
    match fsops::copy_files_to_clipboard(&list) {
        Ok(()) => {
            log_runtime_opt(&format!(
                "peek copy ok n={} {}",
                list.len(),
                brief_paths(&list)
            ));
            Ok(())
        }
        Err(e) => {
            log_runtime_opt(&format!(
                "peek copy FAIL clipboard n={} {}：{e}",
                list.len(),
                brief_paths(&list)
            ));
            Err(e)
        }
    }
}

#[tauri::command]
fn am_clip_text(text: String) -> Result<(), String> {
    clipimg::set_text(&text)
}

/// 另存为：把 `src` 拷到用户选的位置。返回最终路径（取消 = None）
///
/// **弹框前必须先取消本窗置顶**：无边框看图默认置顶，文件对话框没有 owner，
/// 会被稳稳压在下面 —— 用户看到的就是"按了 Ctrl+S 什么都没发生"
/// （owner 2026-11-17 反馈）。存完再恢复置顶。
#[tauri::command]
async fn am_save_as(
    win: Window,
    src: String,
    suggest: Option<String>,
) -> Result<Option<String>, String> {
    let from = PathBuf::from(&src);
    if !from.is_file() {
        return Err("原文件已经不在了".into());
    }
    let name = suggest
        .filter(|s| !s.trim().is_empty())
        .or_else(|| from.file_name().map(|s| s.to_string_lossy().to_string()))
        .unwrap_or_else(|| "image.png".to_string());
    let was_top = win.is_always_on_top().unwrap_or(false);
    if was_top {
        let _ = win.set_always_on_top(false);
    }
    let picked = rfd::AsyncFileDialog::new()
        .set_file_name(&name)
        .set_directory(from.parent().unwrap_or(Path::new(".")))
        .save_file()
        .await;
    if was_top {
        let _ = win.set_always_on_top(true);
    }
    let Some(handle) = picked else { return Ok(None) };
    let to = handle.path().to_path_buf();
    if to != from {
        std::fs::copy(&from, &to).map_err(|e| format!("写入失败：{e}"))?;
    }
    Ok(Some(to.to_string_lossy().to_string()))
}

/* ---------------- 剪贴板图片（F3，带 10 张历史） ----------------

   历史**不再**是"剪贴板缓存里最近 10 个 PNG"，而是 `peek_history()`：
   截图目录 + 软件回收站里最新的 10 张图。理由见 `peek_history` 的注释。 */

/// 从 AppHandle 取数据目录（贴图落盘 / 回收站都要用）。**不持锁外传**：

/// 从 AppHandle 取数据目录（贴图落盘 / 回收站都要用）。**不持锁外传**：
/// 调用方拿到的是一个 PathBuf，锁在花括号里就释放了。
fn data_dir_of(app: &AppHandle) -> PathBuf {
    use tauri::Manager;
    let st = app.state::<AppState>();
    let g = lock(&st);
    g.data_dir.clone()
}

/* ---------------- 界面偏好：缩放 / 关闭到托盘 / 启动时最小化（0.3.30） ----------------
   这几个键为什么要在后端单独存一份：它们必须**在窗口显示之前**就被后端读到
   （「启动时最小化」要决定建不建可见窗口，「关闭到托盘」要在 CloseRequested 里拦），
   而前端 prefs 存在 webview 的 localStorage 里 —— 那时候 webview 还没跑起来。
   所以这里存一份"后端看得见的副本"，前端每次改动都同步过来（`am_ui_prefs_set`）。
   其余偏好仍只在前端，不重复存（一份数据一个地方，避免两边打架）。 */

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct UiPrefs {
    /// 关闭窗口 = 收进托盘（不退出程序）
    #[serde(default, rename = "closeToTray")]
    close_to_tray: bool,
    /// 启动后直接收进托盘（不弹主窗口）
    #[serde(default, rename = "startMinimized")]
    start_minimized: bool,
    /// 界面缩放：`None` = 自动（按工作区尺寸挑一档）
    #[serde(default, rename = "uiScale")]
    ui_scale: Option<f64>,
    /// 应用回收站自动清理天数：`0` = 永不自动清理（0.5.7，默认 7 天）
    ///
    /// 必须存在后端：启动清理发生在 webview 起来之前，localStorage 读不到。
    #[serde(default = "default_trash_days", rename = "trashRetentionDays")]
    trash_retention_days: u64,
    /// 窗口外阴影色（0.6.3）：`#rrggbb` 或 None（跟随主题）。
    /// 后端存一份，是为了让**独立 webview 贴图/板窗**建窗时能拿到当前值 ——
    /// 它们的 localStorage 不保证和主窗同分区（见 Peek.tsx 的 bootData 注释）。
    #[serde(default, rename = "shadowColor")]
    shadow_color: Option<String>,
    /// 贴图默认尺寸（owner 2026-12-11）：
    /// `"original"` = 按图像素 1:1（**默认**）；`"fixed"` = 固定长边（0.7.0 及以前的行为）。
    ///
    /// 为什么存后端而不是只存 localStorage：贴图窗是独立 webview，`spawn_peek` 建窗
    /// 那一刻就要读它，而那一刻前端的 localStorage 不保证已经写好。
    ///
    /// `deserialize_with` 而不是裸 `String`：手改的 json 里写个 `null` 会让**整份偏好**
    /// 解析失败（连"关闭到托盘"一起回默认），代价太大 —— 见 `de_peek_size`。
    #[serde(
        default = "default_peek_size",
        rename = "peekSize",
        deserialize_with = "de_peek_size"
    )]
    peek_size: String,
    /// 撤销步数（AM-0023）：1–100，默认 10；灵感板与主窗口共用。
    ///
    /// 板窗的 localStorage 不保证与主窗同分区 → 它只能从这里读（`am_ui_prefs_get`）。
    /// 用 `default` 而不是裸 `u32`：老 json 里没有这个键时 0 会被误读成"一步都不能撤"。
    #[serde(default = "default_undo_steps", rename = "undoSteps")]
    undo_steps: u32,
    /// 已启用的插件 id（AM-0039）。**只由 `am_plugin_set_enabled` / 插件安装流程写**；
    /// 前端的 `am_ui_prefs_set` 不带这个键，靠「部分合并」语义保住它（见 `am_ui_prefs_set`）。
    #[serde(default, deserialize_with = "de_plugin_ids", rename = "pluginsEnabled")]
    plugins_enabled: Vec<String>,
    /// 插件运行时的手动解释器路径（AM-0039）：`{ "python": "...", "node": "..." }`。
    /// 解释器解析第 3 顺位（在自带与 `<data>/runtimes/` 之后、系统探测之前）。
    #[serde(default, deserialize_with = "de_plugin_runtime", rename = "pluginRuntime")]
    plugin_runtime: PluginRuntimePrefs,
    /* ---- AM-0042 插件中心面板（M3）：5 个新键（坑 #191：struct / Default /
       apply_ui_prefs_patch / 宽容反序列化四处都得同步改，缺一处就掉状态） ---- */
    /// 面板已安装标记（**与 `<data>/workshop/workshop.html` 双信号**，见 AC-42-1）。
    /// 只由 `workshop.rs` 的安装 / 卸载写。
    #[serde(default, rename = "workshopInstalled")]
    workshop_installed: bool,
    /// 面板版本号（卸面板时置 `null`）。只由 `workshop.rs` 写。
    #[serde(default, deserialize_with = "de_opt_string", rename = "workshopPanelVersion")]
    workshop_panel_version: Option<String>,
    /// 上次检查面板更新的 unix 秒（0 = 没查过）。只有「查过且成功 / 无需更新」才写。
    #[serde(default, rename = "panelUpdateCheckedAt")]
    panel_update_checked_at: u64,
    /// 面板自动更新总闸（**默认开**）。只由前端开关经 `am_ui_prefs_set` 写。
    #[serde(default = "default_true", rename = "pluginCenterAutoUpdate")]
    plugin_center_auto_update: bool,
    /// 首次导览看过了没有（面板 origin 每次都变，localStorage 等于没有 → 只能存这儿）。
    #[serde(default, rename = "workshopTourDone")]
    workshop_tour_done: bool,
}

/// 插件运行时手动路径（`ui-prefs.json` 的 `pluginRuntime`）。
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
struct PluginRuntimePrefs {
    #[serde(default)]
    python: Option<String>,
    #[serde(default)]
    node: Option<String>,
}

/// 插件 id 列表的**宽容**反序列化：不是数组、夹了非字符串、前后空白、重复项——
/// 一律收敛掉，不因为手改坏一个键就让整份偏好回默认（那会把「关闭到托盘」也一起丢）。
fn de_plugin_ids<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    let v = Option::<serde_json::Value>::deserialize(d)?;
    let mut out: Vec<String> = Vec::new();
    if let Some(arr) = v.as_ref().and_then(|x| x.as_array()) {
        for item in arr {
            if let Some(s) = item.as_str() {
                out.push(s.to_string());
            }
        }
    }
    Ok(normalize_plugin_ids(out))
}

/// 清洗插件 id 列表：去首尾空白、去空串、去重保序。
fn normalize_plugin_ids(list: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for item in list {
        let id = item.trim().to_string();
        if id.is_empty() || out.iter().any(|x| x == &id) {
            continue;
        }
        out.push(id);
    }
    out
}

/// `pluginRuntime` 的宽容反序列化：只认 `{python?: string, node?: string}`，
/// 别的东西（`null` / 字符串 / 数组）当没写 —— 与 `de_plugin_ids` 同一条理由。
fn de_plugin_runtime<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<PluginRuntimePrefs, D::Error> {
    fn one(v: Option<&serde_json::Value>, key: &str) -> Option<String> {
        v.and_then(|x| x.get(key))
            .and_then(|x| x.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }
    let v = Option::<serde_json::Value>::deserialize(d)?;
    Ok(PluginRuntimePrefs {
        python: one(v.as_ref(), "python"),
        node: one(v.as_ref(), "node"),
    })
}

/// 贴图尺寸的**产品默认值**：原尺寸（owner 2026-12-11）。
fn default_peek_size() -> String {
    "original".to_string()
}

/// 布尔默认值 true（`pluginCenterAutoUpdate`：面板自动更新默认开）。
fn default_true() -> bool {
    true
}

/// `Option<String>` 的**宽容**反序列化（AM-0042）：`null` / 数字 / 带空白一律收敛成
/// `Option<String>`，绝不让一个手改坏的值把整份偏好拖回默认（见 `de_peek_size`）。
fn de_opt_string<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    let v = Option::<serde_json::Value>::deserialize(d)?;
    Ok(v.as_ref()
        .and_then(|x| x.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty()))
}

/// 落盘前的统一归一：去首尾空白、空串当 `None`（与 `de_opt_string` 同口径）。
fn normalize_opt_trimmed(v: Option<String>) -> Option<String> {
    v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

/// 撤销步数的产品默认值：10（owner 2026-12-17；可改 1–100）。
fn default_undo_steps() -> u32 {
    10
}

/// 把撤销步数夹逼到 1..=100（`0`/越界/脏值都拉回合法区；界面侧同口径在 `clampUndoSteps`）。
fn clamp_undo_steps(n: u32) -> u32 {
    n.clamp(1, 100)
}

/// 只认 `"fixed"`，其余一律 `"original"`。
///
/// 为什么这么保守：`"fixed"` 是"小图"，判错的代价是贴图变巨窗 / 拖不动；
/// 反过来判成 `"original"` 最坏只是"图比预期大"。所以白名单只放一个值。
fn normalize_peek_size(v: &str) -> &'static str {
    if v.trim().eq_ignore_ascii_case("fixed") {
        "fixed"
    } else {
        "original"
    }
}

/// 反序列化时就把脏值收敛掉：`null` / 数字 / 大小写混杂都能进，最终只会是
/// `"original"` 或 `"fixed"`（理由见 `normalize_peek_size`）。
fn de_peek_size<'de, D: serde::Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    let v = Option::<serde_json::Value>::deserialize(d)?;
    let s = v.as_ref().and_then(|x| x.as_str()).unwrap_or("");
    Ok(normalize_peek_size(s).to_string())
}

/// 只接受 `#RRGGBB`（大小写都行）或空 = 跟随主题，避免把脏字符串写进 CSS 变量。
fn normalize_shadow_hex(v: Option<&str>) -> Option<String> {
    let s = v?.trim();
    if s.is_empty() {
        return None;
    }
    let b = s.as_bytes();
    if b.len() == 7 && b[0] == b'#' && b[1..].iter().all(u8::is_ascii_hexdigit) {
        Some(s.to_ascii_lowercase())
    } else {
        None
    }
}

/// `UiPrefs` 不能 derive `Default`：`u64` 的默认 0 会被读成「永不清理」，
/// 而产品默认是 7 天。缺文件 / 老 json 没这个字段时都要落到 7。
fn default_trash_days() -> u64 {
    7
}

impl Default for UiPrefs {
    fn default() -> Self {
        Self {
            close_to_tray: false,
            start_minimized: false,
            ui_scale: None,
            trash_retention_days: default_trash_days(),
            shadow_color: None,
            peek_size: default_peek_size(),
            undo_steps: default_undo_steps(),
            plugins_enabled: Vec::new(),
            plugin_runtime: PluginRuntimePrefs::default(),
            /* AM-0042 插件中心面板：注意 `plugin_center_auto_update` 默认 **true** */
            workshop_installed: false,
            workshop_panel_version: None,
            panel_update_checked_at: 0,
            plugin_center_auto_update: true,
            workshop_tour_done: false,
        }
    }
}

/// 从已知数据目录直接读（启动页要在 `manage(AppState)` 之前决定建不建，
/// 那时 `data_dir_of` 还拿不到 AppState，只能按同一个路径自己读）。
fn read_ui_prefs_at(dir: &Path) -> UiPrefs {
    std::fs::read_to_string(dir.join("ui-prefs.json"))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn read_ui_prefs(app: &AppHandle) -> UiPrefs {
    read_ui_prefs_at(&data_dir_of(app))
}

#[tauri::command]
fn am_ui_prefs_get(app: AppHandle) -> UiPrefs {
    read_ui_prefs(&app)
}

/// `ui-prefs.json` 的**唯一**写入口（全仓只有这一把锁、这一个写函数）。
///
/// 为什么不是「每个调用方各自读再各自写」：`am_ui_prefs_set` 与插件的
/// `pluginsEnabled` 会互相读改写，两个并发写者各拿一份旧快照就会把对方刚写的键冲掉。
/// 闭包返回 `Err` 时**不落盘**（磁盘保持原样）—— 绝不把「读不懂 / 值不对」当「恢复默认」写回去。
fn update_ui_prefs(
    dir: &Path,
    f: impl FnOnce(&mut UiPrefs) -> Result<(), String>,
) -> Result<UiPrefs, String> {
    static PREFS_WRITE_LOCK: Mutex<()> = Mutex::new(());
    let _guard = PREFS_WRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut cur = read_ui_prefs_at(dir);
    f(&mut cur)?;
    // 无论谁改的，落盘前都过一遍白名单归一（脏值不进存档）
    cur.shadow_color = normalize_shadow_hex(cur.shadow_color.as_deref());
    cur.peek_size = normalize_peek_size(&cur.peek_size).to_string();
    cur.undo_steps = clamp_undo_steps(cur.undo_steps);
    cur.plugins_enabled = normalize_plugin_ids(std::mem::take(&mut cur.plugins_enabled));
    cur.workshop_panel_version = normalize_opt_trimmed(cur.workshop_panel_version);
    write_ui_prefs_at(dir, &cur)?;
    Ok(cur)
}

fn write_ui_prefs_at(dir: &Path, prefs: &UiPrefs) -> Result<(), String> {
    let _ = std::fs::create_dir_all(dir);
    let body = serde_json::to_string_pretty(prefs).map_err(|e| e.to_string())?;
    std::fs::write(dir.join("ui-prefs.json"), body).map_err(|e| format!("写界面偏好失败：{e}"))
}

/// 本地 API 的 `/settings` 只暴露白名单键（AM-0045 M2）：绝不返回令牌 / 数据根 / 库路径。
pub(crate) fn api_settings_view(p: &UiPrefs) -> serde_json::Value {
    serde_json::json!({
        "undoSteps": p.undo_steps,
        "pluginCenterAutoUpdate": p.plugin_center_auto_update,
        "closeToTray": p.close_to_tray,
        "startMinimized": p.start_minimized,
        "uiScale": p.ui_scale,
        "peekSize": p.peek_size,
        "trashRetentionDays": p.trash_retention_days,
    })
}

pub(crate) fn api_read_settings(dir: &Path) -> serde_json::Value {
    api_settings_view(&read_ui_prefs_at(dir))
}

/// `PUT /settings`：只收白名单键，写入仍走 `update_ui_prefs`（唯一写入口）；
/// 一个白名单键都没带 → 400（不把「全是未知键」当成成功）。
pub(crate) fn api_patch_settings(
    dir: &Path,
    patch: &serde_json::Map<String, serde_json::Value>,
) -> Result<serde_json::Value, String> {
    let mut allow = serde_json::Map::new();
    for k in ["undoSteps", "pluginCenterAutoUpdate", "closeToTray", "startMinimized"] {
        if let Some(v) = patch.get(k) {
            allow.insert(k.to_string(), v.clone());
        }
    }
    if allow.is_empty() {
        return Err(
            "没有可写的设置项（允许：undoSteps / pluginCenterAutoUpdate / closeToTray / startMinimized）"
                .into(),
        );
    }
    let out = update_ui_prefs(dir, |cur| apply_ui_prefs_patch(cur, &allow))?;
    Ok(api_settings_view(&out))
}

/// 把前端回写的「补丁」逐键套到当前偏好上：**只动请求里真的带了的键**。
///
/// 为什么不是整包覆盖：前端只回写它管的那几项，而 `ui-prefs.json` 里还住着
/// `undoSteps`、`pluginsEnabled`、`pluginRuntime` —— 整包反序列化会把「没带的键」
/// 当默认值写回去，等于开一次设置就把插件开关清空、把撤销步数重置成 10
/// （AM-0039 之前就是这个行为）。未知键直接忽略（前后端版本错开时不至于整个回写失败）。
fn apply_ui_prefs_patch(
    cur: &mut UiPrefs,
    patch: &serde_json::Map<String, serde_json::Value>,
) -> Result<(), String> {
    fn bad(key: &str, e: impl std::fmt::Display) -> String {
        format!("界面偏好里的 {key} 值不对（磁盘保持原样）：{e}")
    }
    for (k, v) in patch {
        match k.as_str() {
            "closeToTray" => {
                cur.close_to_tray = serde_json::from_value(v.clone()).map_err(|e| bad(k, e))?
            }
            "startMinimized" => {
                cur.start_minimized = serde_json::from_value(v.clone()).map_err(|e| bad(k, e))?
            }
            "uiScale" => {
                cur.ui_scale = serde_json::from_value(v.clone()).map_err(|e| bad(k, e))?
            }
            "trashRetentionDays" => {
                cur.trash_retention_days =
                    serde_json::from_value(v.clone()).map_err(|e| bad(k, e))?
            }
            "shadowColor" => {
                cur.shadow_color = serde_json::from_value(v.clone()).map_err(|e| bad(k, e))?
            }
            "peekSize" => {
                cur.peek_size = serde_json::from_value(v.clone()).map_err(|e| bad(k, e))?
            }
            "undoSteps" => {
                cur.undo_steps = serde_json::from_value(v.clone()).map_err(|e| bad(k, e))?
            }
            /* 插件开关：正常情况下只有 `am_plugin_set_enabled` 写它；前端带上了也照收 */
            "pluginsEnabled" => {
                cur.plugins_enabled = if v.is_null() {
                    Vec::new()
                } else {
                    serde_json::from_value(v.clone()).map_err(|e| bad(k, e))?
                };
            }
            /* 运行时手动路径：M1 设置页还没有输入框（M5 才做 UI），命令面先收着 */
            "pluginRuntime" => {
                cur.plugin_runtime = if v.is_null() {
                    PluginRuntimePrefs::default()
                } else {
                    serde_json::from_value(v.clone()).map_err(|e| bad(k, e))?
                };
            }
            /* ---- AM-0042 插件中心面板（M3）：5 个新键 ----
               前 4 个正常只由 `workshop.rs` 写，`pluginCenterAutoUpdate` 由前端开关写；
               前端带上了也照收（逐键补丁语义：没带的键一律保留）。 */
            "workshopInstalled" => {
                cur.workshop_installed = serde_json::from_value(v.clone()).map_err(|e| bad(k, e))?
            }
            "workshopPanelVersion" => {
                cur.workshop_panel_version = if v.is_null() {
                    None
                } else {
                    Some(serde_json::from_value::<String>(v.clone()).map_err(|e| bad(k, e))?)
                };
            }
            "panelUpdateCheckedAt" => {
                cur.panel_update_checked_at =
                    serde_json::from_value(v.clone()).map_err(|e| bad(k, e))?
            }
            "pluginCenterAutoUpdate" => {
                cur.plugin_center_auto_update =
                    serde_json::from_value(v.clone()).map_err(|e| bad(k, e))?
            }
            "workshopTourDone" => {
                cur.workshop_tour_done = serde_json::from_value(v.clone()).map_err(|e| bad(k, e))?
            }
            _ => {}
        }
    }
    Ok(())
}

#[tauri::command]
fn am_ui_prefs_set(app: AppHandle, prefs: serde_json::Value) -> Result<(), String> {
    let dir = data_dir_of(&app);
    let Some(patch) = prefs.as_object() else {
        return Err("界面偏好格式不对：应该是一个 JSON 对象".into());
    };
    let saved = update_ui_prefs(&dir, |cur| apply_ui_prefs_patch(cur, patch))?;
    /* 贴图 / 灵感板是独立 webview，主窗改完颜色它们要立刻跟着变。
       `emit` 本来就是广播（见 WORKLOG #91），这里正好要发给所有窗口。 */
    let _ = app.emit("shadow-color://changed", saved.shadow_color);
    Ok(())
}

/* ---------------- 插件系统（AM-0039 · M1） ----------------
   全是薄壳：校验/转换参数 → 调 `plugins::*` → 广播事件。算法一条都不在这里。
   命令只准主窗调（已登记 `ipc_guard.rs` 的 MAIN_ONLY）；插件自己跑在独立进程里，
   拿不到 IPC。 */

/// 插件清单（扫 `<data_dir>/plugins`；坏 manifest 跳过并记日志）。
#[tauri::command]
fn am_plugins_list() -> Vec<plugins::PluginInfo> {
    plugins::list()
}

/// 打开 / 关掉一个插件：起停进程 + 落盘 `pluginsEnabled` + 广播 `plugins:changed`。
#[tauri::command]
fn am_plugin_set_enabled(app: AppHandle, id: String, on: bool) -> Result<plugins::PluginInfo, String> {
    let info = plugins::set_enabled(&id, on)?;
    let _ = app.emit("plugins:changed", serde_json::Value::Null);
    Ok(info)
}

/// 选一个插件 zip（原生文件框）。`None` = 用户取消了（不是错误）。
#[tauri::command]
fn am_plugin_pick_zip() -> Option<String> {
    rfd::FileDialog::new()
        .set_title("选择插件包（.zip）")
        .add_filter("插件包", &["zip"])
        .pick_file()
        .map(|p| p.to_string_lossy().to_string())
}

/// 从 zip 装插件（同 id 原地覆盖、数据文件保留；装完若是运行中就重启它）。
#[tauri::command]
fn am_plugin_install_zip(app: AppHandle, path: String) -> Result<plugins::PluginInfo, String> {
    let info = plugins::install_zip(&PathBuf::from(path))?;
    let _ = app.emit("plugins:changed", serde_json::Value::Null);
    Ok(info)
}

/// 打开 `<data_dir>/plugins`（还没建就先建）。
#[tauri::command]
fn am_plugin_open_dir(app: AppHandle) -> Result<(), String> {
    plugins::open_dir(&app)
}

/// 在资源管理器里定位某个插件的目录。
#[tauri::command]
fn am_plugin_open_one_dir(app: AppHandle, id: String) -> Result<(), String> {
    plugins::open_one_dir(&app, &id)
}

/// 往插件 stdin 写一行 `invoke`（素材右键 / 插件行右键 / 设置齿轮都走这一条）。
#[tauri::command]
fn am_plugin_invoke(id: String, hook: String, payload: serde_json::Value) -> Result<(), String> {
    plugins::invoke(&id, &hook, payload)
}

/// 用系统默认程序打开 `<data_dir>/plugin.log`（还没有日志就如实报错）。
#[tauri::command]
fn am_plugin_open_log(app: AppHandle, id: String) -> Result<(), String> {
    plugins::open_log(&app, &id)
}

/// AM-0055：生效的宿主交互绑定表（open / thumb / hotkeys；仅 enabled ∧ running 的插件）。
/// 前端靠它决定「双击走插件查看窗口还是图片灯箱」「哪些扩展名算可预览」「插件热键」。
#[tauri::command]
fn am_plugin_bindings() -> plugins::PluginBindingsMap {
    plugins::bindings()
}

/// AM-0055：双击查看 —— 按素材扩展名找 `open` 绑定的插件并 `invoke("open")`。
/// 插件回 `panel` 后由后端广播 `plugin:panel`（前端按 requestId 收并加载面板）。
#[tauri::command]
fn am_plugin_viewer_open(asset: serde_json::Value, request_id: String) -> Result<String, String> {
    plugins::viewer_open(&asset, &request_id)
}

/* ---------------- 插件中心面板（AM-0042 · M3） ----------------
   薄壳：校验 / 转换参数 → 调 `workshop::*` → 回结果。算法一条都不在这里。
   命令只准主窗调（已登记 `ipc_guard.rs` 的 MAIN_ONLY）；面板页（`plugin-workshop-panel`）
   一条都调不到 —— 它跟主程序只通过「回环 HTTP + x-workshop-key」说话。
   `download` / `autoupdate` **必须 async**：同步命令跑在主线程，阻塞下载会把界面冻住。 */

/// 面板是否已安装（**双信号**：prefs 标记 且 `<data>/workshop/workshop.html` 真在）。
/// 同步、只读：不联网、不写盘。
#[tauri::command]
fn am_workshop_panel_status(app: AppHandle) -> workshop::PanelStatus {
    workshop::panel_status_for(&data_dir_of(&app))
}

/// 下载并安装插件中心面板（取 meta → 下载 → 校验 → 解包换装 → 写 prefs）。
#[tauri::command]
async fn am_workshop_panel_download(app: AppHandle) -> Result<workshop::PanelStatus, String> {
    let data = data_dir_of(&app);
    let handle = app.clone();
    let data_for_job = data.clone();
    tauri::async_runtime::spawn_blocking(move || workshop::download_panel(&handle, &data_for_job))
        .await
        .map_err(|e| format!("下载面板的后台任务失败：{e}"))??;
    Ok(workshop::panel_status_for(&data))
}

/// 卸载插件中心面板（关窗 → 作废会话 key → 删目录 → 清 prefs）。
#[tauri::command]
fn am_workshop_panel_uninstall(app: AppHandle) -> Result<workshop::PanelStatus, String> {
    let data = data_dir_of(&app);
    workshop::uninstall_panel(&app, &data)
}

/// 面板自动更新（4 道闸 + 互斥；**失败也走 `Ok`**，`error` 字段带原因，前端静默）。
#[tauri::command]
async fn am_workshop_panel_autoupdate(
    app: AppHandle,
) -> Result<workshop::PanelUpdateOutcome, String> {
    let data = data_dir_of(&app);
    let handle = app.clone();
    tauri::async_runtime::spawn_blocking(move || workshop::panel_autoupdate(&handle, &data))
        .await
        .map_err(|e| format!("自动更新面板的后台任务失败：{e}"))?
}

/// 打开插件中心面板窗口（单例）。未装→「还没安装」；已装→起会话 + 后台线程 post 建窗。
#[tauri::command]
fn am_workshop_open_panel(app: AppHandle, lang: String) -> Result<(), String> {
    workshop::open_panel(&app, &lang)
}

/* ───────────── AM-0045 · M5 插件运行时管理（对齐 FontManager RuntimeManager） ───────────── */

/// 运行时状态快照（Python / Node.js）。带 60 s 缓存，不联网、不写盘。
#[tauri::command]
fn am_runtimes_status(app: AppHandle) -> Vec<runtimes::RuntimeStatus> {
    runtimes::runtimes_status_in(&data_dir_of(&app))
}

/// 最新 release 里的运行时版本（只用于「提示有新版」；拿不到返回空表，不当错误）。
#[tauri::command]
async fn am_runtimes_remote_versions() -> HashMap<String, String> {
    tauri::async_runtime::spawn_blocking(runtimes::runtimes_remote_versions)
        .await
        .unwrap_or_default()
}

/// 下载托管运行时（后台线程 + `runtime:progress` 事件）。
#[tauri::command]
async fn am_runtime_download(app: AppHandle, kind: String) -> Result<(), String> {
    let data = data_dir_of(&app);
    let handle = app.clone();
    tauri::async_runtime::spawn_blocking(move || runtimes::runtime_download(&handle, &data, &kind))
        .await
        .map_err(|e| format!("运行时下载任务失败：{e}"))?
}

/// 删除托管运行时（有插件在运行使用它 → 拒绝并点名）。
#[tauri::command]
fn am_runtime_delete(app: AppHandle, kind: String) -> Result<(), String> {
    runtimes::runtime_delete_in(&data_dir_of(&app), &kind)
}

/* ───────────── AM-0045 · M2 本地 API 设置（设置 → 插件与集成 → 本地 API） ───────────── */

/// 当前本地 API 配置快照（含实际监听端口/是否在跑；不含任何秘密以外的隐藏字段）。
#[tauri::command]
fn am_api_get() -> Result<api::ApiConfig, String> {
    api::snapshot()
}

/// 开 / 关本地 API（开 → 起回环服务；关 → 停服务并写回 api.json）。
#[tauri::command]
fn am_api_set_enabled(enabled: bool) -> Result<api::ApiConfig, String> {
    api::set_enabled(enabled)
}

/// 改监听端口（0 = 自动；立即重启服务生效）。
#[tauri::command]
fn am_api_set_port(port: u16) -> Result<api::ApiConfig, String> {
    api::set_port(port)
}

/// 重置访问令牌（旧令牌立即失效）。
#[tauri::command]
fn am_api_reset_token() -> Result<api::ApiConfig, String> {
    api::reset_token()
}

/// 重大操作总开关。
#[tauri::command]
fn am_api_set_dangerous(on: bool) -> Result<api::ApiConfig, String> {
    api::set_dangerous(on)
}

/// 「允许谁做重大操作」名单（整包写；后端清洗归一）。
#[tauri::command]
fn am_api_set_allowed_clients(clients: Vec<String>) -> Result<api::ApiConfig, String> {
    api::set_allowed_clients(clients)
}

/* 界面缩放的自动档：工作区 / 设计尺寸，取不超过它的最大档。
   和 FontManager 同一套档位（0.8 / 0.9 / 1.0），再往上 1.1 / 1.25 由用户手选 ——
   自动只是"这台机器不挤"，不代表用户不想放大。 */
const DESIGN_W: f64 = 1440.0;
const DESIGN_H: f64 = 900.0;
const SCALE_STEPS: [f64; 3] = [0.8, 0.9, 1.0];

fn auto_ui_scale(avail_w: f64, avail_h: f64) -> f64 {
    let raw = (avail_w / DESIGN_W).min(avail_h / DESIGN_H);
    let mut chosen = SCALE_STEPS[0];
    for step in SCALE_STEPS {
        if step <= raw + 0.0001 {
            chosen = step;
        }
    }
    chosen
}

/// 设界面缩放。`scale = None` → 按当前显示器算自动档，并把**算出来的值**回给前端
/// （前端要显示"当前 100%"这种文案，不能自己再算一遍，否则和后端不一致）。
#[tauri::command]
fn am_set_ui_scale(window: tauri::WebviewWindow, scale: Option<f64>) -> Result<f64, String> {
    let resolved = match scale {
        Some(s) => s.clamp(0.5, 2.0),
        None => {
            /* 主窗现在可能还是 `visible(false)`（启动编排里等当前库扫完才 show）：
               隐藏窗口的 `current_monitor` 在个别环境下拿不到，退回主显示器，
               否则启动时的缩放会静默失效（用户看到 100% 一闪再跳）。 */
            let m = window
                .current_monitor()
                .ok()
                .flatten()
                .or_else(|| window.primary_monitor().ok().flatten())
                .ok_or("拿不到显示器信息")?;
            let dpi = m.scale_factor().max(0.1);
            let a = m.work_area();
            auto_ui_scale(a.size.width as f64 / dpi, a.size.height as f64 / dpi)
        }
    };
    window.set_zoom(resolved).map_err(|e| e.to_string())?;
    Ok(resolved)
}

/* ---------------- 托盘（0.3.30；自绘菜单 2026-11-22） ---------------- */

fn show_main_window(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
    }
}

/// 建托盘。失败只记日志、不影响启动 —— 托盘是个便利设施，
/// 它挂了也不该让软件打不开（「关闭到托盘」那边会检查 `tray_ok`）。
///
/// **不挂任何原生 Menu**：Windows 的托盘菜单是 Win32 弹出菜单，圆角 / 配色 /
/// 字体 / 深浅色全跟系统走，和自绘界面两个风格。右键改为弹一个透明无边框小窗
/// （tray.html + src/tray.ts，独立 vite 入口；绝不加载 index.html）。见
/// `open_tray_menu` / `build_tray_menu_window`。
fn build_tray(app: &AppHandle) -> tauri::Result<()> {
    use tauri::tray::TrayIconBuilder;

    let icon = app
        .default_window_icon()
        .cloned()
        .ok_or_else(|| tauri::Error::InvalidIcon(std::io::Error::other("没有内置窗口图标")))?;

    let builder = TrayIconBuilder::with_id("am-tray")
        .icon(icon)
        .tooltip("AssetManager");

    /* Windows 上左键直接开主窗口（菜单只走右键），符合资源管理器托盘图标的习惯；
       其他平台保留左键开主窗。 */
    let builder = if cfg!(target_os = "windows") {
        builder.show_menu_on_left_click(false)
    } else {
        builder
    };

    builder
        .on_tray_icon_event(|tray, event| {
            if let tauri::tray::TrayIconEvent::Click {
                button,
                button_state,
                position,
                rect,
                ..
            } = event
            {
                match (button, button_state) {
                    // 左键弹主界面：行为与改造前完全一致
                    (
                        tauri::tray::MouseButton::Left,
                        tauri::tray::MouseButtonState::Up,
                    ) => show_main_window(tray.app_handle()),
                    // 右键弹自绘菜单（position / rect 都是**物理像素**，
                    // 逻辑坐标的换算在 open_tray_menu 里按显示器 scale_factor 做）
                    (
                        tauri::tray::MouseButton::Right,
                        tauri::tray::MouseButtonState::Up,
                    ) => open_tray_menu(tray.app_handle(), position, rect),
                    _ => {}
                }
            }
        })
        .build(app)?;
    Ok(())
}

// ───────────────── 托盘自绘菜单（tray-menu） ─────────────────

/// 菜单窗口宽度（逻辑像素）。卡片比窗口窄：窗口内四周留 10px 透明圈（卡片 272）。
/// 两处各写一份是刻意的（独立页引不了 Rust 常量），**改哪边都要同步另一边**。
const TRAY_MENU_W: f64 = 292.0;
/// 托盘图标与菜单之间的间距（**物理像素**，不做 scale 换算）。
const TRAY_MENU_GAP: f64 = 8.0;
/// 窗口上下留的透明圈合计（逻辑像素，10px × 2；tray.html `.trm-card { top: 10px }`）。
const TRAY_MENU_PAD_V: f64 = 20.0;
/// 菜单行高（主菜单行 / 二级子面板行同高）。
const TRAY_MENU_ROW: f64 = 40.0;
/// 分隔线总高（1px 线 + 上下 5px 边距）。
const TRAY_MENU_SEP: f64 = 11.0;

/// 托盘菜单里的一项素材库（数据给 tray.html 渲染，也参与窗口高度计算）。
#[derive(serde::Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct TrayMenuLib {
    path: String,
    label: String,
    current: bool,
    /// 内置截图库：文案由前端按语言换成「截图 / Screenshots」
    builtin: bool,
}

/// 托盘菜单的库列表 = 注册库（用户库 + 内置截图库），与侧栏同一份来源。
/// `current` 跟 core 的 `cur_lib` 同判据：`current` 没设就退第一个。
///
/// 内置截图库**只留当前 exe 那一个**：换构建跑过之后注册表里会攒下好几个
/// `screenshots`（release / debug / 已安装各一份），全列出来就是四行同名的「截图」。
fn tray_menu_libs(app: &App) -> Vec<TrayMenuLib> {
    let rows = match am_core::reg::libs(&app.reg) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    let builtins = builtin_roots_of(app).unwrap_or_default();
    let cur = app.current.or_else(|| rows.first().map(|r| r.id));
    let now_shot = shot_dir().to_string_lossy().to_string();
    let mut out = Vec::new();
    for r in rows {
        let builtin = builtins.iter().any(|b| same_path(b, &r.root)) || is_builtin_root(&r.root);
        if builtin && !same_path(&r.root, &now_shot) && Some(r.id) != cur {
            continue;
        }
        let label = Path::new(&r.root)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(&r.root)
            .to_string();
        out.push(TrayMenuLib {
            path: r.root,
            label,
            current: Some(r.id) == cur,
            builtin,
        });
    }
    out
}

/// 菜单窗口高度（逻辑像素）。行数 = 6 + [素材库父项]：
/// 打开主界面 / 打开设置 / 切换素材库（多库才有）/ 切换主题 / 检查更新 / 退出软件，
/// 行间唯一一条分隔线（「退出软件」前）。行高常量与 tray.html 的 CSS 一一对应 ——
/// 窗口高度在显示前就定死，CSS 改了行高这边不改，菜单会被裁掉一截。
fn tray_menu_height(lib_count: usize) -> f64 {
    let rows = 6.0 + if lib_count > 1 { 1.0 } else { 0.0 };
    TRAY_MENU_PAD_V + rows * TRAY_MENU_ROW + TRAY_MENU_SEP
}

/// 二级子面板高度（逻辑像素）：行数 × 行高 + 上下透明圈。
fn tray_menu_sub_height(rows: usize) -> f64 {
    TRAY_MENU_PAD_V + rows as f64 * TRAY_MENU_ROW
}

/// 二级面板的展开侧：0 无 / 1 左（默认）/ 2 右（主菜单贴屏幕左缘时）。
/// 开合几何全由 `tray_menu_sub` 驱动，hide / 重新 show 都会归零。
static TRAY_MENU_SUB_SIDE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// 兜底轮询的代次：每次 show 自增，旧一拍见到代次不符即退。
static TRAY_MENU_WATCH_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// 右键托盘时弹出菜单窗口。
///
/// 定位口径（照 FontManager）：**默认向上** —— 菜单底边贴托盘图标**顶边**再往上
/// 留 `TRAY_MENU_GAP`（8 物理像素）；只有 `menu_y < work_area.top`（任务栏在屏幕
/// 顶部）才翻到图标下方，且向下不许出工作区底边。水平：菜单中心对齐图标中心，
/// clamp 进工作区左右边界。多显示器以 `monitor_from_point` 取图标所在的那个。
///
/// **全物理像素直设**（`Position::Physical` / `PhysicalSize`）：set_position 的逻辑
/// 坐标按窗口**当前所在**显示器的 scale 换算，托盘窗口复用时可能不是图标那块屏，
/// 换算就会用错 scale（菜单落点下移 / 高度被放大）。物理坐标从事件到落盘一路到底。
fn open_tray_menu(
    app: &AppHandle,
    position: tauri::PhysicalPosition<f64>,
    rect: tauri::Rect,
) {
    let lib_count = app
        .try_state::<AppState>()
        .and_then(|st| st.0.try_lock().ok().map(|a| tray_menu_libs(&a).len()))
        .unwrap_or(0);
    let w = TRAY_MENU_W;
    let h = tray_menu_height(lib_count);

    // 每次弹都从干净的主菜单几何出发
    TRAY_MENU_SUB_SIDE.store(0, std::sync::atomic::Ordering::SeqCst);

    // 第一次右键才建窗；之后 show + 重新定位复用（建 WebView 很慢，绝不销毁重建）
    let window = match app.get_webview_window("tray-menu") {
        Some(w) => w,
        None => match build_tray_menu_window(app) {
            Ok(w) => w,
            Err(e) => {
                log_runtime_opt(&format!("[tray-menu] 菜单窗口创建失败：{e}"));
                return;
            }
        },
    };

    let (cx, cy) = (position.x, position.y);
    let monitor = match app.monitor_from_point(cx, cy) {
        Ok(Some(m)) => Some(m),
        _ => app.primary_monitor().ok().flatten(),
    };
    let scale = monitor
        .as_ref()
        .map(|m| m.scale_factor())
        .unwrap_or_else(|| window.scale_factor().unwrap_or(1.0));
    let work = monitor.as_ref().map(|m| m.work_area());

    let w_phys = w * scale;
    let h_phys = h * scale;
    // 图标矩形（物理像素）。tauri 的 Rect 里 position/size 是带单位的枚举：
    // 托盘事件恒为物理像素，逻辑分支按当前 scale 兜底；全无效退回光标位置。
    let (rect_x, rect_y, rect_w, rect_h) = match (rect.position, rect.size) {
        (tauri::Position::Physical(p), tauri::Size::Physical(s)) => {
            (p.x as f64, p.y as f64, s.width as f64, s.height as f64)
        }
        (tauri::Position::Logical(p), tauri::Size::Logical(s)) => {
            (p.x * scale, p.y * scale, s.width * scale, s.height * scale)
        }
        _ => (0.0, 0.0, 0.0, 0.0),
    };
    let (icon_x, icon_y, icon_w, icon_h) = if rect_h > 0.0 && rect_w > 0.0 {
        (rect_x, rect_y, rect_w, rect_h)
    } else {
        (cx, cy, 0.0, 0.0)
    };

    // 默认向上：底边贴图标顶边上方 TRAY_MENU_GAP（物理像素）
    let gap_phys = TRAY_MENU_GAP;
    let mut menu_y = icon_y - h_phys - gap_phys;
    if let Some(area) = &work {
        let work_top = area.position.y as f64;
        if menu_y < work_top {
            // 任务栏在屏幕顶部（或图标贴顶）：翻到图标下方，底部不许出工作区
            menu_y = icon_y + icon_h + gap_phys;
            let work_bottom = work_top + area.size.height as f64;
            if menu_y + h_phys > work_bottom {
                menu_y = work_bottom - h_phys;
            }
        }
    }
    // 水平：菜单中心对齐图标中心，clamp 进工作区左右边界
    let mut menu_x = icon_x + icon_w / 2.0 - w_phys / 2.0;
    if let Some(area) = &work {
        let work_left = area.position.x as f64;
        let work_right = work_left + area.size.width as f64;
        if menu_x < work_left {
            menu_x = work_left;
        }
        if menu_x + w_phys > work_right {
            menu_x = work_right - w_phys;
        }
    }

    let _ = window.set_size(tauri::PhysicalSize::new(w_phys, h_phys));
    let _ = window.set_position(tauri::PhysicalPosition::new(menu_x, menu_y));
    let _ = window.show();
    let _ = window.set_focus();
    // 每次显示前让 tray.html 重置 + 重拉数据；页面不接 event 权限，
    // 显示信号用 eval 直呼页面里的入口（自定义代码不受 ACL 限制）。
    let _ = window.eval("window.__trayShow && window.__trayShow()");
    start_tray_menu_focus_watch(app);
}

/// 菜单窗口只有一份，第一次右键时创建。
///
/// `cdp_win` 必须过一道：AM_CDP=1 时 WebView2 的 additional browser args 是
/// environment 级的，新窗不带就 0x8007139F 建不出来（坑表 #42）。
fn build_tray_menu_window(app: &AppHandle) -> tauri::Result<tauri::WebviewWindow> {
    let builder = tauri::WebviewWindowBuilder::new(
        app,
        "tray-menu",
        tauri::WebviewUrl::App("tray.html".into()),
    )
    .title("AssetManager")
    .inner_size(TRAY_MENU_W, tray_menu_height(0))
    .resizable(false)
    .maximizable(false)
    .minimizable(false)
    .decorations(false)
    .transparent(true)
    .shadow(false)
    .always_on_top(true)
    .skip_taskbar(true)
    .visible(false);
    let window = cdp_win(builder).build()?;
    // 失焦即藏（hide 不 close：建 WebView 很慢，窗口留着复用）
    let handle = window.clone();
    window.on_window_event(move |event| {
        if let tauri::WindowEvent::Focused(false) = event {
            // 二级面板几何状态一并复位（下次 show 必是干净的主菜单态）
            TRAY_MENU_SUB_SIDE.store(0, std::sync::atomic::Ordering::SeqCst);
            TRAY_MENU_WATCH_GEN.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let _ = handle.hide();
        }
    });
    Ok(window)
}

/// 藏起菜单窗口（点完动作后由各命令调用；失焦兜底之外的一条确定路径）。
fn hide_tray_menu(app: &AppHandle) {
    TRAY_MENU_SUB_SIDE.store(0, std::sync::atomic::Ordering::SeqCst);
    TRAY_MENU_WATCH_GEN.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    if let Some(w) = app.get_webview_window("tray-menu") {
        let _ = w.hide();
    }
}

/// 菜单可见期间的轻量轮询（~300ms 一拍）：前台窗口不是 tray-menu（含其子窗口
/// —— 焦点常落在 WebView2 的子 HWND 上，用 GA_ROOT 归一后再比）→ 立即藏起并停拍。
///
/// 两条防误藏（照 FontManager）：
/// ① 首拍给 500ms 宽限 —— 刚 show 时焦点还没落稳；
/// ② 记住本拍里菜单**是否拿到过焦点**：拿到过 → 前台一变就藏；一直没拿到
///    （set_focus 被系统吃掉）→ 只有前台窗口变成跟 show 那一刻不同的别的窗口才藏。
#[cfg(target_os = "windows")]
fn start_tray_menu_focus_watch(app: &AppHandle) {
    use std::sync::atomic::Ordering;
    let gen = TRAY_MENU_WATCH_GEN.fetch_add(1, Ordering::SeqCst) + 1;
    let handle = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(500));
        let mut had_focus = false;
        let initial_fg = tray_fg_hwnd();
        loop {
            if TRAY_MENU_WATCH_GEN.load(Ordering::SeqCst) != gen {
                return; // 下一次 show 把代次顶掉了：本拍退出
            }
            let Some(window) = handle.get_webview_window("tray-menu") else {
                return;
            };
            if !window.is_visible().unwrap_or(false) {
                return; // 已被藏起：停拍
            }
            let fg = tray_fg_hwnd();
            if !had_focus && tray_hwnd_matches(&window, fg) {
                had_focus = true;
            }
            let click_outside = !tray_hwnd_matches(&window, fg)
                && (had_focus || (initial_fg != 0 && fg != initial_fg));
            if click_outside {
                let _ = window.hide();
                return;
            }
            std::thread::sleep(Duration::from_millis(300));
        }
    });
}

#[cfg(not(target_os = "windows"))]
fn start_tray_menu_focus_watch(_app: &AppHandle) {}

/// 当前前台窗口的 HWND（0 = 取不到）。
#[cfg(target_os = "windows")]
fn tray_fg_hwnd() -> isize {
    extern "system" {
        fn GetForegroundWindow() -> isize;
    }
    unsafe { GetForegroundWindow() }
}

/// 前台窗口是否属于 tray-menu：是它本身，或它的根窗口（焦点在 WebView2 子 HWND 时）。
/// 拿不到本窗口 hwnd 按「有焦点」处理：宁可晚藏一拍，不误藏。
#[cfg(target_os = "windows")]
fn tray_hwnd_matches(window: &tauri::WebviewWindow, fg: isize) -> bool {
    extern "system" {
        fn GetAncestor(hwnd: isize, flags: u32) -> isize;
    }
    let Ok(hwnd) = window.hwnd() else {
        return true;
    };
    let hwnd = hwnd.0 as isize;
    if fg == 0 {
        return false;
    }
    if fg == hwnd {
        return true;
    }
    const GA_ROOT: u32 = 2;
    unsafe { GetAncestor(fg, GA_ROOT) == hwnd }
}

/// 托盘菜单的数据源：库列表（含当前库标记）、主题镜像、版本号。
#[tauri::command]
fn tray_menu_data(app: AppHandle, state: State<AppState>) -> serde_json::Value {
    // try_lock：启动扫描可能正握着 AppState（几万个文件要扫）。菜单不能为此卡住 ——
    // 拿不到就先给空库列表，下次 show 会再拉一次。
    let libs = state
        .0
        .try_lock()
        .ok()
        .map(|a| tray_menu_libs(&a))
        .unwrap_or_default();
    serde_json::json!({
        "libs": libs,
        "theme": read_tray_theme(&app),
        "version": env!("CARGO_PKG_VERSION"),
    })
}

/// 托盘「切换素材库」的数据（单列一条，调试 / 外部调用都方便）。
///
/// async + spawn_blocking：启动扫描可能长时间握着 AppState 的锁，同步命令会卡住
/// 主线程；把这个可能等待的读操作丢到 blocking 线程池。
#[tauri::command]
async fn tray_list_libs(app: AppHandle) -> Vec<TrayMenuLib> {
    tauri::async_runtime::spawn_blocking(move || {
        let st = app.state::<AppState>();
        let a = lock(&st);
        tray_menu_libs(&a)
    })
    .await
    .unwrap_or_default()
}

/// 托盘切库：走与设置页相同的 `am_set_current_lib` 链路。
/// 目录必须在注册库里 —— 托盘不是设置任意路径的入口。
#[tauri::command]
async fn tray_switch_lib(app: AppHandle, path: String) -> Result<(), String> {
    let handle = app.clone();
    let target = path.clone();
    let changed = tauri::async_runtime::spawn_blocking(move || -> Result<bool, String> {
        let st = handle.state::<AppState>();
        let mut a = lock(&st);
        let rows = am_core::reg::libs(&a.reg).map_err(|e| e.to_string())?;
        if !rows.iter().any(|r| same_path(&r.root, &target)) {
            return Err("该目录不在素材库清单里".into());
        }
        a.set_current_lib(&target)
    })
    .await
    .map_err(|e| format!("切库任务异常：{e}"))??;
    hide_tray_menu(&app);
    show_main_window(&app);
    // 主窗的当前目录是 React state：`lib://switch` 由 App.tsx 里那一小段监听换成
    // 新库根；`fs://changed` 让侧栏清单跟着刷新。
    let _ = app.emit_to(
        "main",
        "lib://switch",
        serde_json::json!({ "path": path, "changed": changed }),
    );
    let _ = app.emit_to("main", "fs://changed", Vec::<String>::new());
    Ok(())
}

/// 打开主界面（托盘菜单第一项）。
#[tauri::command]
fn tray_show_main(app: AppHandle) {
    hide_tray_menu(&app);
    show_main_window(&app);
}

/// 打开设置：先把主窗捞回来，再发事件让前端把设置面板打开。
#[tauri::command]
fn tray_open_settings(app: AppHandle) {
    hide_tray_menu(&app);
    show_main_window(&app);
    let _ = app.emit_to("main", "open://settings", ());
}

/// 托盘侧的主题镜像（`tray-prefs.json`）。
///
/// **权威来源仍是 localStorage 的 `am.prefs.v1`**（主窗和托盘同源共享）；
/// 这份文件只给 `tray_get_theme` 一个后端可读的兜底值，避免两个窗口的
/// 存储读取时序不一致时托盘拿不到任何偏好。
fn tray_prefs_path(_app: &AppHandle) -> PathBuf {
    // 不走 data_dir_of：那个要拿 AppState 的锁，启动扫描期间会把菜单数据请求卡住。
    // 数据目录的解析规则在 core 里（默认目录 + data-root.json），这里按同一份规则算。
    // 0.5.7 起默认目录是 `<exe>\data`，仍然从 core 取 —— 别在这里另抄一份路径。
    let default_dir = am_core::default_data_dir();
    am_core::dataroot::resolve(&default_dir).join("tray-prefs.json")
}

/// 合法的主题偏好只有三种。
fn valid_theme(mode: &str) -> bool {
    matches!(mode, "system" | "light" | "dark")
}

fn read_tray_theme(app: &AppHandle) -> String {
    std::fs::read_to_string(tray_prefs_path(app))
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| v.get("theme").and_then(|t| t.as_str()).map(str::to_string))
        .filter(|t| valid_theme(t))
        .unwrap_or_else(|| "system".into())
}

#[tauri::command]
fn tray_get_theme(app: AppHandle) -> String {
    read_tray_theme(&app)
}

/// 托盘切主题：写镜像 + 通知主窗立刻应用（主窗自己负责落 localStorage）。
#[tauri::command]
fn tray_set_theme(app: AppHandle, mode: String) -> Result<(), String> {
    if !valid_theme(&mode) {
        return Err(format!("未知主题：{mode}"));
    }
    let p = tray_prefs_path(&app);
    if let Some(dir) = p.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(&p, serde_json::json!({ "theme": mode }).to_string());
    hide_tray_menu(&app);
    let _ = app.emit_to("main", "theme://set", serde_json::json!({ "mode": mode }));
    Ok(())
}

/// 检查更新：只读版本号（`update::check` 内部 force=true 会绕过 24h 闸门），
/// **绝不触发下载 / 安装**。三态文案由 tray.ts 写在这一项的标签上。
#[tauri::command]
async fn tray_check_update(force: bool) -> Result<update::UpdateInfo, String> {
    update::check(force).await
}

/// 托盘「退出软件」：**直接退出**，不弹确认框（owner 2026-11-23：用户点了菜单里的
/// 「退出软件」，意思已经很明确，再问一遍只会挡路）。
#[tauri::command]
fn tray_quit(app: AppHandle) {
    hide_tray_menu(&app);
    exit_app(&app);
}

/// Esc 收起菜单（tray.html 的键盘兜底；点别处由失焦 hide 兜）。
#[tauri::command]
fn tray_menu_hide(app: AppHandle) {
    hide_tray_menu(&app);
}

/// 二级面板（切换素材库 / 切换主题）的开合几何。
///
/// 窗口由两个「半区」组成，每半区宽 = `TRAY_MENU_W`（卡片 = 半区 - 10px 透明圈）。
/// - **open = true**：窗口加宽一个半区；主卡片锚在原地（开左侧 = 窗口 x 左移
///   一个半区宽）；高度取 max(主菜单, 子面板)。方向判定：主卡片右缘外剩余空间
///   放不下一个半区、且左侧放得下 → 开左（默认）；反之开右。
/// - **open = false**：按记住的侧复原 x 与宽高（side=1 时 x 右移一个半区宽）。
/// - 已开着又调 open=true（悬停换另一组）：宽与 x 不动，只把高度调到新 max。
///
/// 全物理像素直设（同 open_tray_menu 的理由）。返回展开侧（"left" / "right"）。
#[tauri::command]
fn tray_menu_sub(app: AppHandle, panel: String, open: bool) -> Result<String, String> {
    use std::sync::atomic::Ordering;
    let window = app
        .get_webview_window("tray-menu")
        .ok_or_else(|| "tray-menu 窗口不存在".to_string())?;
    let scale = window.scale_factor().map_err(|e| e.to_string())?;
    let half_w = (TRAY_MENU_W * scale).round();
    let lib_count = app
        .try_state::<AppState>()
        .and_then(|st| st.0.try_lock().ok().map(|a| tray_menu_libs(&a).len()))
        .unwrap_or(0);
    let main_w = (TRAY_MENU_W * scale).round();
    let main_h = (tray_menu_height(lib_count) * scale).round();
    let pos = window.outer_position().map_err(|e| e.to_string())?;
    let size = window.outer_size().map_err(|e| e.to_string())?;
    let side = TRAY_MENU_SUB_SIDE.load(Ordering::SeqCst);

    // 收起：按记住的侧把 x 复原（开在左 = 窗口当时左移过），宽高回主菜单
    if !open {
        if side == 1 {
            let _ = window.set_position(tauri::PhysicalPosition::new(
                pos.x + half_w as i32,
                pos.y,
            ));
        }
        let _ = window.set_size(tauri::PhysicalSize::new(
            main_w as u32,
            main_h as u32,
        ));
        TRAY_MENU_SUB_SIDE.store(0, Ordering::SeqCst);
        return Ok(String::new());
    }

    let sub_rows = match panel.as_str() {
        "libs" => lib_count.max(1),
        "theme" => 3,
        _ => return Err(format!("未知二级面板：{panel}")),
    };
    let sub_h = (tray_menu_sub_height(sub_rows) * scale).round();
    let new_h = main_h.max(sub_h);
    // 窗口中心所在的显示器（窗口可能因展开左移过，中心仍落在同屏）
    let work = {
        let cx = pos.x as f64 + size.width as f64 / 2.0;
        let cy = pos.y as f64 + size.height as f64 / 2.0;
        app.monitor_from_point(cx, cy)
            .ok()
            .flatten()
            .map(|m| m.work_area().clone())
    };
    // 纵向 clamp：窗口加高后不许越出工作区上下界
    let mut new_y = pos.y;
    if let Some(area) = &work {
        let wt = area.position.y;
        let wb = wt + area.size.height as i32;
        if new_y + new_h as i32 > wb {
            new_y = wb - new_h as i32;
        }
        if new_y < wt {
            new_y = wt;
        }
    }
    if side == 0 {
        // 首次展开：默认开左侧（菜单贴屏幕右缘）；左放不下且右放得下才开右
        let mut chosen = 1u8;
        if let Some(area) = &work {
            let wl = area.position.x as f64;
            let wr = wl + area.size.width as f64;
            let room_left = pos.x as f64 - wl;
            let room_right = wr - (pos.x as f64 + size.width as f64);
            if room_left < half_w && room_right >= half_w {
                chosen = 2;
            }
        }
        let new_x = if chosen == 1 {
            pos.x - half_w as i32
        } else {
            pos.x
        };
        let _ = window.set_size(tauri::PhysicalSize::new(
            (size.width as f64 + half_w) as u32,
            new_h as u32,
        ));
        let _ = window.set_position(tauri::PhysicalPosition::new(new_x, new_y));
        TRAY_MENU_SUB_SIDE.store(chosen, Ordering::SeqCst);
        Ok(if chosen == 1 { "left" } else { "right" }.to_string())
    } else {
        // 已开着（悬停换另一组）：宽与 x 不动，只把高度调到新 max
        let _ = window.set_size(tauri::PhysicalSize::new(
            size.width,
            new_h as u32,
        ));
        let _ = window.set_position(tauri::PhysicalPosition::new(pos.x, new_y));
        Ok(if side == 1 { "left" } else { "right" }.to_string())
    }
}

/// **调试 / 验收入口**：按逻辑坐标模拟右键托盘（内部走同一个 `open_tray_menu`）。
///
/// 坐标按**主显示器**的 scale_factor 换算成物理像素；菜单定位仍走真实的那套
/// 算法（向上弹、clamp 进工作区）。给 CDP 验收脚本一个不依赖系统托盘点击的
/// 稳定入口（`AM_CDP=1` 时通过 `window.__TAURI__.core.invoke` 调）。
#[tauri::command]
async fn am_tray_menu_show(app: AppHandle, x: f64, y: f64) {
    let scale = app
        .primary_monitor()
        .ok()
        .flatten()
        .map(|m| m.scale_factor())
        .unwrap_or(1.0);
    let px = x * scale;
    let py = y * scale;
    let rect = tauri::Rect {
        position: tauri::Position::Physical(tauri::PhysicalPosition::new(
            px.round() as i32,
            py.round() as i32,
        )),
        size: tauri::Size::Physical(tauri::PhysicalSize::new(0u32, 0u32)),
    };
    open_tray_menu(&app, tauri::PhysicalPosition::new(px, py), rect);
}

/* ---------------- 开机自动启动（0.3.30，官方插件写 HKCU Run） ---------------- */

#[tauri::command]
fn am_set_autostart(app: AppHandle, enabled: bool) -> Result<(), String> {
    use tauri_plugin_autostart::ManagerExt;
    let mgr = app.autolaunch();
    if enabled {
        mgr.enable().map_err(|e| e.to_string())
    } else {
        mgr.disable().map_err(|e| e.to_string())
    }
}

#[tauri::command]
fn am_get_autostart(app: AppHandle) -> Result<bool, String> {
    use tauri_plugin_autostart::ManagerExt;
    app.autolaunch().is_enabled().map_err(|e| e.to_string())
}

/// 把一个刚写出来的 PNG 收进**软件回收站**，返回它现在的位置。
///
/// 为什么默认进回收站（owner 2026-11-19）：贴图是"临时摆到屏幕上"的动作，
/// 用户并不一定想留底；但完全不存又没法"再贴一次"。放回收站正好——
/// 不占截图目录、回收站里看得见、想留就还原（还能还原到指定目录）。
/// 收不进去（磁盘/权限问题）就留在原处：**图不能丢**。
fn trash_png(app: &AppHandle, path: &Path) -> PathBuf {
    let data = data_dir_of(app);
    match am_core::trash::put(&data, &[path.to_path_buf()]) {
        Ok(v) if !v.is_empty() => PathBuf::from(&v[0].trashed_path),
        Ok(_) => path.to_path_buf(),
        Err(e) => {
            if let Some(d) = LOG_DIR.get() {
                log_runtime(d, &format!("trash put FAIL {}：{e}", path.display()));
            }
            path.to_path_buf()
        }
    }
}

/// 能拿来"再贴一次"的历史：**截图目录 + 软件回收站**里的图片，最新在前，最多 10 张。
///
/// owner 2026-11-19 明确范围：只认这两个地方。以前是 `clipboard-cache` 里按 10 张
/// 轮转，和用户的"我截的那张图"完全脱节 —— 他在回收站里看得见，F3 却翻不到。
///
/// **按（文件名 + 字节数）去重**：贴图窗口右键「以原始尺寸存到截图库」是**复制**，
/// 同一张图会同时存在于 screenshots 和回收站里，不去重的话连按 F3 会看到同一张图两次。
fn peek_history(app: &AppHandle) -> Vec<PathBuf> {
    const IMG: [&str; 8] = ["png", "jpg", "jpeg", "webp", "bmp", "gif", "jfif", "jpe"];
    let is_img = |p: &Path| {
        p.extension()
            .and_then(|e| e.to_str())
            .map(|e| IMG.contains(&e.to_ascii_lowercase().as_str()))
            .unwrap_or(false)
    };
    /* (时间, 路径, 文件名, 字节数) —— 后两项只用来去重 */
    let mut out: Vec<(std::time::SystemTime, PathBuf, String, u64)> = Vec::new();
    let name_of = |p: &Path| p.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    // ① 安装目录下的 screenshots
    if let Ok(rd) = std::fs::read_dir(shot_dir()) {
        for e in rd.flatten() {
            let p = e.path();
            if !is_img(&p) {
                continue;
            }
            if let Ok(m) = e.metadata() {
                if let Ok(t) = m.modified() {
                    out.push((t, p.clone(), name_of(&p), m.len()));
                }
            }
        }
    }
    // ② 软件回收站（贴图默认就落这儿）
    let data = data_dir_of(app);
    for t in am_core::trash::list(&data) {
        let p = PathBuf::from(&t.trashed_path);
        if !is_img(&p) {
            continue;
        }
        let when = std::time::UNIX_EPOCH + std::time::Duration::from_secs(t.deleted_at);
        out.push((when, p.clone(), t.name.clone(), t.size));
    }
    out.sort_by(|a, b| b.0.cmp(&a.0));
    let mut seen: HashSet<(String, u64)> = HashSet::new();
    out.into_iter()
        .filter(|(_, _, n, sz)| seen.insert((n.clone(), *sz)))
        .map(|(_, p, _, _)| p)
        .take(CLIP_HISTORY)
        .collect()
}

/// 把一张磁盘上的图贴到屏幕上（历史一起带过去，窗内 ←/→ 能翻）。
async fn peek_from_file(app: &AppHandle, path: PathBuf) -> Result<(), String> {
    let t_pf_in = perf_now_ms();
    let mut items: Vec<PeekItem> = Vec::new();
    let mut idx = 0usize;
    let want = path.to_string_lossy().to_string();
    for p in peek_history(app) {
        if let Some(it) = item_of_file(&p) {
            if it.path == want {
                idx = items.len();
            }
            items.push(it);
        }
    }
    let t_items = perf_now_ms();
    if items.is_empty() {
        return Err("这张图已经不在了".into());
    }
    let (label, reuse) = take_peek_label(app);
    let rec = PeekRecall {
        label,
        kind: "file".into(),
        path: items[idx].path.clone(),
        long_edge: PEEK_LONG_EDGE,
        ..Default::default()
    };
    peeks().lock().unwrap_or_else(|e| e.into_inner()).push(rec.clone());
    save_peeks_soon();
    perf_mark(&rec.label, "file_in", t_pf_in);
    perf_mark(&rec.label, "file_items", t_items);
    spawn_peek(app, items[idx].clone(), rec, false, reuse).await
}

/* 剪贴板连按翻历史：`CLIP_SIG` 记住上一次贴的剪贴板内容指纹，`CLIP_CURSOR` 是翻到第几张。
   指纹一样 = 用户没换剪贴板、只是想再贴一张 → 往后翻；不一样 = 新图，存下来贴它。 */
static CLIP_SIG: AtomicU64 = AtomicU64::new(0);
static CLIP_CURSOR: AtomicUsize = AtomicUsize::new(0);

fn sig_of(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// 连着按 F3 时"往后翻一张"。
///
/// `skip_newest`：刚从剪贴板贴出来那一张就是历史里的第 0 条（它现在在屏幕上），
/// 再翻就不该把它又贴一遍 —— 那是"没反应"。剪贴板里没有图时没有这张，从最新开始翻。
async fn paste_from_history(app: &AppHandle, skip_newest: bool) -> Result<(), String> {
    let hist = peek_history(app);
    if hist.is_empty() {
        return Err("还没有可以再贴的图片（截图目录与回收站都是空的）".into());
    }
    let step = CLIP_CURSOR.fetch_add(1, Ordering::SeqCst);
    let mut i = step % hist.len();
    if skip_newest {
        i = (i + 1) % hist.len();
    }
    log_runtime_opt(&format!(
        "clip peek history {}/{} {}",
        i + 1,
        hist.len(),
        hist[i].display()
    ));
    peek_from_file(app, hist[i].clone()).await
}

async fn clip_peek_begin(app: AppHandle) -> Result<(), String> {
    let t_clip_in = perf_now_ms();
    let png = match clipimg::get_png() {
        Ok((_w, _h, png)) => png,
        Err(e) => {
            /* 剪贴板里不是图（文字 / 文件 / 空）：**仍然翻历史**。
               owner 要的是"连按 F3 依次把历史贴出来"，不该因为剪贴板恰好是文字就整条路死掉。 */
            log_runtime_opt(&format!("clip peek：剪贴板无图（{e}），改为翻历史"));
            return paste_from_history(&app, false).await;
        }
    };
    let sig = sig_of(&png);
    let prev = CLIP_SIG.swap(sig, Ordering::SeqCst);

    /* 连按：剪贴板内容没变 = 用户想再看一张 → 沿历史往后翻。
       owner 2026-11-19 要的"多次点击可以把历史图片贴出来"
       （以前每按一次都是把**同一张**剪贴板图再贴一遍，等于没反应）。 */
    if prev == sig && sig != 0 {
        return paste_from_history(&app, true).await;
    }

    /* 新图：落盘到截图目录 → 收进软件回收站 → 贴。
       回收站是"临时区"：不占截图目录、看得见、想留就还原（可还原到指定目录）。 */
    CLIP_CURSOR.store(0, Ordering::SeqCst);
    let dir = shot_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("建不了截图目录：{e}"))?;
    let (stamp, _) = screen::local_stamp();
    let path = dir.join(format!("剪贴板 {}.png", stamp.replace(':', "-")));
    std::fs::write(&path, &png).map_err(|e| format!("写剪贴板图片失败：{e}"))?;
    let t_cwrite = perf_now_ms();
    let trashed = trash_png(&app, &path);
    perf_mark("clip", "clip_in", t_clip_in);
    perf_mark("clip", "clip_write", t_cwrite);
    let r = peek_from_file(&app, trashed).await;
    perf_tick("clip", "clip_handoff");
    r
}

/// F3：把剪贴板里的图片贴到屏幕上（并进历史）
#[tauri::command]
async fn am_clip_peek(app: AppHandle) -> Result<(), String> {
    clip_peek_begin(app).await
}

/// 剪贴板历史：`(路径, 宽, 高)`，最新在前
#[tauri::command]
fn am_clip_history(app: AppHandle) -> Result<Vec<(String, u32, u32)>, String> {
    Ok(peek_history(&app)
        .into_iter()
        .map(|p| {
            let (w, h) = screen::dims(&p);
            (p.to_string_lossy().to_string(), w, h)
        })
        .collect())
}

/* ---------------- 截图（F1 / Alt+F1） ----------------

   两段式：`am_snip_crop` 把选区从冻住的整屏里裁出来（base64 回前端），
   前端在 canvas 上画标注，再把**合成好的整张**交给 `am_snip_finish` 保存 / 复制 / 贴图。

   为什么裁剪和落盘要拆开：标注（箭头 / 文字 / 马赛克）在 canvas 上做最省事也最准，
   但 canvas 只能用同源图片当底 —— 所以底图走 base64（`data:` URL 不污染画布），
   而不是 `peekfile://`。拆开之后前端也不必为了"先画一笔"就跑一次落盘。 */

struct SnipState {
    shot: screen::Shot,
    /// 截图临时文件（裁剪完就没人要了，取消/完成时删掉）
    tmp: PathBuf,
}

static SNIP: OnceLock<Mutex<Option<SnipState>>> = OnceLock::new();

fn snip_slot() -> &'static Mutex<Option<SnipState>> {
    SNIP.get_or_init(|| Mutex::new(None))
}

/* 截图**不再隐藏贴图**（owner 2026-11-19：「截图的时候原本贴图的不该消失」）。
   0.10.x ~ 0.3.27 的做法是 hide → 截冻结图 → 截完 show：用户在按下 F1 的瞬间看到
   贴图闪一下不见、画面塌一块。现在贴图全程不透明度 100% 留在屏幕上，
   覆盖层显示的就是**含贴图**的那一帧 —— 代价是框选范围里有贴图时会被截进去，
   这是 owner 明确要的取舍（他要"看到什么截什么"）。
   所以这里不再有 hide_peeks / show_peeks，也没有 `SnipState.hidden` 要恢复。 */

/* ---------------- 原生底图层（splash） ----------------

   **为什么需要这一层**：WebView2 只在窗口被真正合成到屏幕时才开始出帧，窗口显示到
   第一帧之间有 200~400ms 是 WebView 的深色默认底 —— 用户看到就是"截图开始黑一下"。
   Snipaste / ShareX / 微信截图没有这个问题，因为它们整块底图是 **GDI 直接画**的，
   第一帧就是截图本身。

   所以这里照它们做：截屏后立刻用一层 `WS_EX_LAYERED` 的原生窗口把整张图
   `UpdateLayeredWindow` 上去 —— 零延迟、不抢焦点、不要消息循环。WebView 覆盖层随后
   叠上来画压暗 / 选区 / 工具栏，工具栏就绪后把这层销毁。
   用户看到的是"按下 F1 屏幕立刻冻住"，没有任何黑屏。 */

#[cfg(windows)]
mod splash {
    use std::ffi::c_void;
    use std::sync::OnceLock;

    type Hwnd = isize;
    type Hdc = isize;
    type Hgdiobj = isize;

    const WS_POPUP: u32 = 0x8000_0000;
    const WS_EX_LAYERED: u32 = 0x0008_0000;
    const WS_EX_TOPMOST: u32 = 0x0000_0008;
    const WS_EX_TOOLWINDOW: u32 = 0x0000_0080;
    const ULW_ALPHA: u32 = 0x0000_0002;
    const SW_SHOW: i32 = 5;
    const AC_SRC_OVER: u8 = 0x00;
    const AC_SRC_ALPHA: u8 = 0x01;

    /* ---------------- 交互层（0.2.4「C 方案」） ----------------

       背景：WebView2 新建窗口要 ~600ms 才交出第一帧，这段时间谁都没法让它出图
       （alpha 隐身、disable-gpu、关遮挡计算全试过，无效）。所以**选区这一步不再等网页**：
       冻结图铺上去之后，鼠标拖框、压暗、边框、角点全部由这块原生 GDI 窗口画完，
       用户按下 F1 的下一帧就能框选。等网页真的画好了，再把当前选区交给它接手
       （标注、放大镜、工具栏那些仍然是网页那套，一个功能都没少）。 */

    const WM_MOUSEMOVE: u32 = 0x0200;
    const WM_LBUTTONDOWN: u32 = 0x0201;
    const WM_LBUTTONUP: u32 = 0x0202;
    const WM_RBUTTONDOWN: u32 = 0x0204;
    const WM_KEYDOWN: u32 = 0x0100;

    struct Sel {
        /// 冻结后的整屏，**BGRA**（和 DIB 同格式，重绘时直接 memcpy）
        base: Vec<u8>,
        /// 整屏压暗 55% 之后的版本（开机算一次，拖框时只做 memcpy）
        dim: Vec<u8>,
        w: i32,
        h: i32,
        mem: Hdc,
        bmp: Hgdiobj,
        bits: *mut u8,
        /// 选区（物理像素，窗口客户区坐标）
        rect: Option<[i32; 4]>,
        start: (i32, i32),
        dragging: bool,
        /// 用户按了 Esc / 右键
        cancel: bool,
        /// 用户松手了（选区已定）
        done: bool,
    }
    unsafe impl Send for Sel {}

    static SEL: std::sync::Mutex<Option<Sel>> = std::sync::Mutex::new(None);

    fn lo(v: isize) -> i32 {
        (v & 0xFFFF) as i16 as i32
    }
    fn hi(v: isize) -> i32 {
        ((v >> 16) & 0xFFFF) as i16 as i32
    }

    /// 把"起点 + 当前点"整理成 x,y,w,h（支持反向拖）
    fn norm(a: (i32, i32), b: (i32, i32)) -> [i32; 4] {
        let x = a.0.min(b.0);
        let y = a.1.min(b.1);
        let w = (a.0 - b.0).abs();
        let h = (a.1 - b.1).abs();
        [x, y, w, h]
    }

    impl Sel {
        /// 重绘：整屏 memcpy（~4ms），选区内的行从原图取、其余从压暗版取。
        /// 这样拖框时每帧只是搬内存，不会因为"逐像素压暗"掉帧。
        fn redraw(&mut self) {
            let n = (self.w as usize) * (self.h as usize) * 4;
            if n == 0 || self.bits.is_null() {
                return;
            }
            let r = self.rect;
            match r {
                Some([rx, ry, rw, rh]) if rw > 0 && rh > 0 => {
                    let row = self.w as usize * 4;
                    for y in 0..self.h {
                        let inside = y >= ry && y < ry + rh;
                        let src = if inside { &self.base } else { &self.dim };
                        let off = y as usize * row;
                        unsafe {
                            std::ptr::copy_nonoverlapping(
                                src.as_ptr().add(off),
                                self.bits.add(off),
                                row,
                            );
                        }
                        if inside {
                            let l = rx.max(0) as usize * 4;
                            let rr = ((rx + rw).min(self.w) as usize) * 4;
                            unsafe {
                                std::ptr::copy_nonoverlapping(
                                    self.dim.as_ptr().add(off),
                                    self.bits.add(off),
                                    l,
                                );
                                if rr < row {
                                    std::ptr::copy_nonoverlapping(
                                        self.dim.as_ptr().add(off + rr),
                                        self.bits.add(off + rr),
                                        row - rr,
                                    );
                                }
                            }
                        }
                    }
                    self.stroke_rect(rx, ry, rw, rh);
                    self.handles(rx, ry, rw, rh);
                }
                _ => unsafe {
                    std::ptr::copy_nonoverlapping(self.dim.as_ptr(), self.bits, n);
                },
            }
            self.present();
        }

        /// 整屏压暗 55%（只在建窗时算一次）
        fn make_dim(base: &[u8]) -> Vec<u8> {
            let mut v = base.to_vec();
            for p in v.chunks_exact_mut(4) {
                p[0] = ((p[0] as u32 * 45) / 100) as u8;
                p[1] = ((p[1] as u32 * 45) / 100) as u8;
                p[2] = ((p[2] as u32 * 45) / 100) as u8;
            }
            v
        }

        fn px(&mut self, x: i32, y: i32) -> Option<*mut u8> {
            if x < 0 || y < 0 || x >= self.w || y >= self.h {
                return None;
            }
            let o = ((y as usize) * (self.w as usize) + x as usize) * 4;
            Some(unsafe { self.bits.add(o) })
        }

        /// 1px 紫色边框（#6C3FD1）
        fn stroke_rect(&mut self, rx: i32, ry: i32, rw: i32, rh: i32) {
            let (b, g, r) = (0xD1u8, 0x3Fu8, 0x6Cu8);
            let put = |s: &mut Self, x: i32, y: i32| {
                if let Some(p) = s.px(x, y) {
                    unsafe {
                        *p = b;
                        *p.add(1) = g;
                        *p.add(2) = r;
                    }
                }
            };
            for x in rx..=rx + rw {
                put(self, x, ry);
                put(self, x, ry + rh);
            }
            for y in ry..=ry + rh {
                put(self, rx, y);
                put(self, rx + rw, y);
            }
        }

        /// 四个角的抓取点：白底 + 蓝边（8×8）
        fn handles(&mut self, rx: i32, ry: i32, rw: i32, rh: i32) {
            for (cx, cy) in [
                (rx, ry),
                (rx + rw, ry),
                (rx, ry + rh),
                (rx + rw, ry + rh),
            ] {
                for dy in -4..4 {
                    for dx in -4..4 {
                        let edge = dx == -4 || dx == 3 || dy == -4 || dy == 3;
                        let (b, g, r) = if edge { (0xE0, 0x4F, 0x1B) } else { (0xFF, 0xFF, 0xFF) };
                        if let Some(p) = self.px(cx + dx, cy + dy) {
                            unsafe {
                                *p = b as u8;
                                *p.add(1) = g as u8;
                                *p.add(2) = r as u8;
                            }
                        }
                    }
                }
            }
        }

        fn present(&mut self) {
            unsafe {
                let size = Size { cx: self.w, cy: self.h };
                let src = Point { x: 0, y: 0 };
                let blend = BlendFunction {
                    blend_op: AC_SRC_OVER,
                    blend_flags: 0,
                    source_constant_alpha: 255,
                    alpha_format: AC_SRC_ALPHA,
                };
                /* 位置用 UpdateLayeredWindow 的 dst_pos 保持原样：这里传当前窗口位置，
                   避免每次重绘把窗口挪到 (0,0)。 */
                let mut r = RectPos::default();
                GetWindowRect(self_hwnd(), &mut r);
                let dst = Point { x: r.left, y: r.top };
                let screen_dc = GetDC(0);
                UpdateLayeredWindow(
                    self_hwnd(),
                    screen_dc,
                    &dst,
                    &size,
                    self.mem,
                    &src,
                    0,
                    &blend,
                    ULW_ALPHA,
                );
                ReleaseDC(0, screen_dc);
            }
        }
    }

    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    struct RectPos {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }

    extern "system" {
        fn GetWindowRect(h: Hwnd, r: *mut RectPos) -> i32;
        fn SetCapture(h: Hwnd) -> Hwnd;
        fn ReleaseCapture() -> i32;
        fn SetForegroundWindow(h: Hwnd) -> i32;
    }

    static CUR_HWND: std::sync::atomic::AtomicIsize =
        std::sync::atomic::AtomicIsize::new(0);

    fn self_hwnd() -> isize {
        CUR_HWND.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// 重绘一次（自己拿锁，别在持锁时调用会发消息的 API）
    fn repaint() {
        let mut g = SEL.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(s) = g.as_mut() {
            s.redraw();
        }
    }

    /// 注意：**持锁期间绝不能调用 SetCapture / ReleaseCapture**。
    /// 它们会同步给窗口发 WM_CAPTURECHANGED，又回到这个 wnd_proc 里再拿一次锁 ——
    /// std 的 Mutex 不可重入，直接死锁（0.2.4 第一次实测就卡在这里：
    /// 松手后协调线程再也拿不到锁，选区永远交不出去）。
    unsafe extern "system" fn wnd_proc(h: Hwnd, msg: u32, w: usize, l: isize) -> isize {
        match msg {
            WM_LBUTTONDOWN => {
                {
                    let mut g = SEL.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(s) = g.as_mut() {
                        s.start = (lo(l), hi(l));
                        s.rect = Some([s.start.0, s.start.1, 0, 0]);
                        s.dragging = true;
                        s.done = false;
                    }
                }
                SetCapture(h);
                repaint();
                0
            }
            WM_MOUSEMOVE => {
                let dragging = {
                    let mut g = SEL.lock().unwrap_or_else(|e| e.into_inner());
                    match g.as_mut() {
                        Some(s) if s.dragging => {
                            s.rect = Some(norm(s.start, (lo(l), hi(l))));
                            true
                        }
                        _ => false,
                    }
                };
                if dragging {
                    repaint();
                    0
                } else {
                    DefWindowProcW(h, msg, w, l)
                }
            }
            WM_LBUTTONUP => {
                let was = {
                    let mut g = SEL.lock().unwrap_or_else(|e| e.into_inner());
                    match g.as_mut() {
                        Some(s) if s.dragging => {
                            s.dragging = false;
                            s.done = true;
                            true
                        }
                        _ => false,
                    }
                };
                if was {
                    ReleaseCapture();
                    repaint();
                    0
                } else {
                    DefWindowProcW(h, msg, w, l)
                }
            }
            WM_RBUTTONDOWN => {
                if let Ok(mut g) = SEL.lock() {
                    if let Some(s) = g.as_mut() {
                        s.cancel = true;
                    }
                }
                0
            }
            WM_KEYDOWN => {
                if w == 0x1B {
                    if let Ok(mut g) = SEL.lock() {
                        if let Some(s) = g.as_mut() {
                            s.cancel = true;
                        }
                    }
                    return 0;
                }
                DefWindowProcW(h, msg, w, l)
            }
            _ => DefWindowProcW(h, msg, w, l),
        }
    }

    #[repr(C)]
    #[derive(Default)]
    struct BitmapInfoHeader {
        bi_size: u32,
        bi_width: i32,
        bi_height: i32,
        bi_planes: u16,
        bi_bit_count: u16,
        bi_compression: u32,
        bi_size_image: u32,
        bi_xppm: i32,
        bi_yppm: i32,
        bi_clr_used: u32,
        bi_clr_important: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct BitmapInfo {
        header: BitmapInfoHeader,
        colors: [u32; 3],
    }

    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    struct BlendFunction {
        blend_op: u8,
        blend_flags: u8,
        source_constant_alpha: u8,
        alpha_format: u8,
    }

    #[repr(C)]
    struct Point {
        x: i32,
        y: i32,
    }

    #[repr(C)]
    struct Size {
        cx: i32,
        cy: i32,
    }

    type WndProc = unsafe extern "system" fn(Hwnd, u32, usize, isize) -> isize;

    #[repr(C)]
    struct WndClassW {
        style: u32,
        wnd_proc: Option<WndProc>,
        cls_extra: i32,
        wnd_extra: i32,
        hinstance: isize,
        hicon: isize,
        hcursor: isize,
        hbr_background: isize,
        menu_name: *const u16,
        class_name: *const u16,
    }

    extern "system" {
        fn RegisterClassW(c: *const WndClassW) -> u16;
        fn CreateWindowExW(
            ex: u32,
            class: *const u16,
            name: *const u16,
            style: u32,
            x: i32,
            y: i32,
            w: i32,
            h: i32,
            parent: isize,
            menu: isize,
            inst: isize,
            param: *mut c_void,
        ) -> Hwnd;
        fn DefWindowProcW(h: Hwnd, m: u32, w: usize, l: isize) -> isize;
        fn ShowWindow(h: Hwnd, cmd: i32) -> i32;
        fn DestroyWindow(h: Hwnd) -> i32;
        fn GetDC(h: Hwnd) -> Hdc;
        fn ReleaseDC(h: Hwnd, dc: Hdc) -> i32;
        fn GetModuleHandleW(name: *const u16) -> isize;
        fn UpdateLayeredWindow(
            h: Hwnd,
            dst: Hdc,
            dst_pos: *const Point,
            size: *const Size,
            src: Hdc,
            src_pos: *const Point,
            color_key: u32,
            blend: *const BlendFunction,
            flags: u32,
        ) -> i32;
    }

    extern "system" {
        fn CreateCompatibleDC(dc: Hdc) -> Hdc;
        fn CreateDIBSection(
            dc: Hdc,
            bi: *const BitmapInfo,
            usage: u32,
            bits: *mut *mut c_void,
            section: isize,
            offset: u32,
        ) -> isize;
        fn SelectObject(dc: Hdc, obj: Hgdiobj) -> Hgdiobj;
        fn DeleteObject(obj: Hgdiobj) -> i32;
        fn DeleteDC(dc: Hdc) -> i32;
    }

    fn class_name() -> &'static [u16] {
        static N: OnceLock<Vec<u16>> = OnceLock::new();
        N.get_or_init(|| "AMSnipSplash\0".encode_utf16().collect())
    }

    fn register_class() {
        static ONCE: OnceLock<()> = OnceLock::new();
        ONCE.get_or_init(|| unsafe {
            let wc = WndClassW {
                style: 0,
                wnd_proc: Some(wnd_proc),
                cls_extra: 0,
                wnd_extra: 0,
                hinstance: GetModuleHandleW(std::ptr::null()),
                hicon: 0,
                hcursor: 0,
                hbr_background: 0,
                menu_name: std::ptr::null(),
                class_name: class_name().as_ptr(),
            };
            RegisterClassW(&wc);
        });
    }

    /// 把整张截图铺到屏幕上（返回窗口句柄；失败返回 Err，调用方降级即可）
    pub fn show(x: i32, y: i32, w: u32, h: u32, rgba: &[u8]) -> Result<isize, String> {
        let n = w as usize * h as usize;
        if w == 0 || h == 0 || rgba.len() < n * 4 {
            return Err("位图尺寸对不上".into());
        }
        unsafe {
            register_class();
            /* 可激活（去掉 WS_EX_NOACTIVATE）：这块窗口现在要接鼠标拖框和 Esc，
               不激活就拿不到键盘。 */
            let hwnd = CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
                class_name().as_ptr(),
                std::ptr::null(),
                WS_POPUP,
                x,
                y,
                w as i32,
                h as i32,
                0,
                0,
                GetModuleHandleW(std::ptr::null()),
                std::ptr::null_mut(),
            );
            if hwnd == 0 {
                return Err("建原生底图窗口失败".into());
            }
            CUR_HWND.store(hwnd, std::sync::atomic::Ordering::SeqCst);

            let mut bi = BitmapInfo::default();
            bi.header.bi_size = std::mem::size_of::<BitmapInfoHeader>() as u32;
            bi.header.bi_width = w as i32;
            bi.header.bi_height = -(h as i32); // top-down
            bi.header.bi_planes = 1;
            bi.header.bi_bit_count = 32;
            bi.header.bi_compression = 0; // BI_RGB

            let screen_dc = GetDC(0);
            let mem_dc = CreateCompatibleDC(screen_dc);
            let mut bits: *mut c_void = std::ptr::null_mut();
            let bmp = CreateDIBSection(mem_dc, &bi, 0, &mut bits, 0, 0);
            if bmp == 0 || bits.is_null() {
                ReleaseDC(0, screen_dc);
                DeleteDC(mem_dc);
                DestroyWindow(hwnd);
                return Err("建 DIB 失败".into());
            }
            SelectObject(mem_dc, bmp);

            /* RGBA → BGRA（UpdateLayeredWindow 要的是 0xAARRGGBB，内存序 B,G,R,A）。
               顺便把"整屏压暗版"也备好，拖框时每帧只要 memcpy。 */
            let mut base = vec![0u8; n * 4];
            for i in 0..n {
                let o = i * 4;
                base[o] = *rgba.as_ptr().add(o + 2);
                base[o + 1] = *rgba.as_ptr().add(o + 1);
                base[o + 2] = *rgba.as_ptr().add(o);
                base[o + 3] = 255;
            }
            let dim = Sel::make_dim(&base);
            {
                let mut g = SEL.lock().unwrap_or_else(|e| e.into_inner());
                *g = Some(Sel {
                    base,
                    dim,
                    w: w as i32,
                    h: h as i32,
                    mem: mem_dc,
                    bmp,
                    bits: bits as *mut u8,
                    rect: None,
                    start: (0, 0),
                    dragging: false,
                    cancel: false,
                    done: false,
                });
                if let Some(s) = g.as_mut() {
                    s.redraw();
                }
            }
            ReleaseDC(0, screen_dc);
            /* 激活 + 显示：要接键盘（Esc），所以用 SW_SHOW 而不是 SW_SHOWNOACTIVATE */
            ShowWindow(hwnd, SW_SHOW);
            SetForegroundWindow(hwnd);
            Ok(hwnd)
        }
    }

    /// 用户按了 Esc / 右键
    pub fn take_cancel() -> bool {
        let mut g = SEL.lock().unwrap_or_else(|e| e.into_inner());
        match g.as_mut() {
            Some(s) if s.cancel => {
                s.cancel = false;
                true
            }
            _ => false,
        }
    }

    /// 当前选区（物理像素，客户区坐标）
    pub fn current_rect() -> Option<[i32; 4]> {
        let g = SEL.lock().unwrap_or_else(|e| e.into_inner());
        g.as_ref().and_then(|s| s.rect)
    }

    pub fn dragging() -> bool {
        let g = SEL.lock().unwrap_or_else(|e| e.into_inner());
        g.as_ref().map(|s| s.dragging).unwrap_or(false)
    }

    /// 把选区交给网页接手之后，原生层停止画选区（网页那套更完整）
    pub fn freeze() {
        let mut g = SEL.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(s) = g.as_mut() {
            s.dragging = false;
            s.done = true;
        }
    }

    pub fn close(hwnd: isize) {
        if hwnd == 0 {
            return;
        }
        unsafe {
            DestroyWindow(hwnd);
            let mut g = SEL.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(mut s) = g.take() {
                SelectObject(s.mem, 0);
                DeleteObject(s.bmp);
                DeleteDC(s.mem);
                s.bits = std::ptr::null_mut();
            }
            CUR_HWND.store(0, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// 抽干本线程的消息队列。窗口是在这个线程里建的，就必须有人给它派消息，
    /// 否则 `DestroyWindow` 之后那些 `WM_DESTROY` 永远排在队列里没人处理。
    pub fn pump() {
        #[repr(C)]
        struct Pt {
            x: i32,
            y: i32,
        }
        #[repr(C)]
        struct Msg {
            hwnd: isize,
            message: u32,
            w: usize,
            l: isize,
            time: u32,
            pt: Pt,
        }
        extern "system" {
            fn PeekMessageW(m: *mut Msg, hwnd: isize, min: u32, max: u32, remove: u32) -> i32;
            fn TranslateMessage(m: *const Msg) -> i32;
            fn DispatchMessageW(m: *const Msg) -> isize;
        }
        const PM_REMOVE: u32 = 1;
        unsafe {
            let mut m: Msg = std::mem::zeroed();
            while PeekMessageW(&mut m, 0, 0, 0, PM_REMOVE) != 0 {
                TranslateMessage(&m);
                DispatchMessageW(&m);
            }
        }
    }
}

#[cfg(not(windows))]
mod splash {
    pub fn show(_x: i32, _y: i32, _w: u32, _h: u32, _rgba: &[u8]) -> Result<isize, String> {
        Err("unsupported".into())
    }
    pub fn close(_hwnd: isize) {}
    pub fn pump() {}
    pub fn take_cancel() -> bool {
        false
    }
    pub fn current_rect() -> Option<[i32; 4]> {
        None
    }
    pub fn dragging() -> bool {
        false
    }
    pub fn freeze() {}
}

/* 0.2.3 起**不再**做「截一张窗口画面来判断它画没画好」的探针。
   原因记在这里，免得以后有人又想加：`PrintWindow` 会逼 WebView2 的合成窗口重绘一次，
   实测连续调用几次之后渲染进程直接退出（tools/gui.py 里记着这条，
   FontManager 的 WORKLOG 也有同样记录）。截图这种高频路径上拿它当探针
   等于每次按 F1 都在赌渲染进程会不会死。 */

/// 原生底图窗口的命令。
enum SplashCmd {
    Show {
        x: i32,
        y: i32,
        w: u32,
        h: u32,
        rgba: Vec<u8>,
        ack: std::sync::mpsc::Sender<bool>,
    },
    Close {
        ack: std::sync::mpsc::Sender<()>,
    },
}

static SPLASH_TX: OnceLock<std::sync::mpsc::Sender<SplashCmd>> = OnceLock::new();

/// 底图窗口句柄的**只读镜像**（真句柄归 `am-splash` 线程所有）。
/// 只给窗口枚举用：识别窗口时要跳过自己这块全屏底图，不然选中的永远是它。
static SPLASH_HWND_VIEW: AtomicIsize = AtomicIsize::new(0);

/// 原生底图窗口的**专属线程**（建窗 / 贴图 / 销毁全在这里做）。
///
/// 为什么要单开一个线程：`snip_begin` 跑在 tokio 的工作线程上（异步命令），
/// 而 **Win32 窗口只能由创建它的线程销毁**。跨线程 `DestroyWindow` 直接失败，
/// 于是那块全屏 topmost 的底图窗口永远留在桌面上 —— 用户看到的就是
/// 「每次截图后取消会卡死」：屏幕冻在截图上、点什么都没反应（2026-11-17 owner 报）。
///
/// 现在这个线程独占窗口句柄，带消息泵，任何线程调用 `splash_close()` 都能可靠撤掉。
fn splash_tx() -> &'static std::sync::mpsc::Sender<SplashCmd> {
    SPLASH_TX.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<SplashCmd>();
        let spawned = std::thread::Builder::new()
            .name("am-splash".into())
            .spawn(move || {
                let mut hwnd: isize = 0;
                loop {
                    match rx.recv_timeout(Duration::from_millis(8)) {
                        Ok(SplashCmd::Show { x, y, w, h, rgba, ack }) => {
                            if hwnd != 0 {
                                splash::close(hwnd);
                                hwnd = 0;
                                SPLASH_HWND_VIEW.store(0, Ordering::SeqCst);
                            }
                            match splash::show(x, y, w, h, &rgba) {
                                Ok(h) => {
                                    hwnd = h;
                                    SPLASH_HWND_VIEW.store(h, Ordering::SeqCst);
                                    let _ = ack.send(true);
                                }
                                Err(e) => {
                                    if let Some(d) = LOG_DIR.get() {
                                        log_runtime(d, &format!("snip splash FAIL {e}"));
                                    }
                                    let _ = ack.send(false);
                                }
                            }
                        }
                        Ok(SplashCmd::Close { ack }) => {
                            if hwnd != 0 {
                                splash::close(hwnd);
                                hwnd = 0;
                                SPLASH_HWND_VIEW.store(0, Ordering::SeqCst);
                            }
                            let _ = ack.send(());
                        }
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                        /* 发送端被丢了（进程收尾）：把窗口收干净再退 */
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                            if hwnd != 0 {
                                splash::close(hwnd);
                                SPLASH_HWND_VIEW.store(0, Ordering::SeqCst);
                            }
                            break;
                        }
                    }
                    splash::pump();
                }
            });
        if spawned.is_err() {
            if let Some(d) = LOG_DIR.get() {
                log_runtime(d, "snip splash 线程起不来（降级：没有底图层）");
            }
        }
        tx
    })
}

/// 把截图立刻铺到屏幕上（零延迟）。失败只是没有这一层，不影响截图本身。
/// **会等底图上屏再返回**（最多 600ms）：紧跟着建 WebView 覆盖层，
/// 底图没上就已经是"黑一下"了。
fn splash_show(x: i32, y: i32, w: u32, h: u32, rgba: &[u8]) {
    let (ack_tx, ack_rx) = std::sync::mpsc::channel();
    let cmd = SplashCmd::Show {
        x,
        y,
        w,
        h,
        rgba: rgba.to_vec(),
        ack: ack_tx,
    };
    if splash_tx().send(cmd).is_ok() {
        let _ = ack_rx.recv_timeout(Duration::from_millis(600));
    }
}

/// 撤掉原生底图（WebView 覆盖层已经画好了，或者截图被取消）。
/// 阻塞到真的撤掉为止 —— 不然取消之后底图还挂在最上面，等于把桌面锁死。
fn splash_close() {
    let (ack_tx, ack_rx) = std::sync::mpsc::channel();
    if splash_tx().send(SplashCmd::Close { ack: ack_tx }).is_ok() {
        let _ = ack_rx.recv_timeout(Duration::from_millis(800));
    }
}

/// 整扇窗的全局 alpha（Win32 layered，0–255）。
///
/// 覆盖层的出场靠它：建完窗先设成 **1**（肉眼看不见，但窗口是**可见且在 z 序最前**的），
/// 这样 WebView2 既不会因为"被底图盖住"而判定自己被遮挡（Chromium 的遮挡检测会给
/// 被遮窗口降频/停帧 —— 这正是"一直黑到有人把它提到最前才画"的真因），
/// 又不会让用户看到还没画好的窗口。首帧探针确认画好了再淡到 255。
#[allow(dead_code)] // 0.2.3 起不再用它（WebView2 合成内容不吃 layered alpha），留作排查工具
#[cfg(windows)]
fn set_window_alpha(win: &tauri::WebviewWindow, alpha: u8) -> Result<(), String> {
    type Hwnd = isize;
    extern "system" {
        fn GetWindowLongPtrW(h: Hwnd, idx: i32) -> isize;
        fn SetWindowLongPtrW(h: Hwnd, idx: i32, v: isize) -> isize;
        fn SetLayeredWindowAttributes(h: Hwnd, key: u32, alpha: u8, flags: u32) -> i32;
    }
    const GWL_EXSTYLE: i32 = -20;
    const WS_EX_LAYERED: isize = 0x0008_0000;
    const LWA_ALPHA: u32 = 0x0000_0002;
    let raw = win.hwnd().map_err(|e| format!("拿不到窗口句柄：{e}"))?.0 as Hwnd;
    if raw == 0 || raw == -1 {
        return Err("窗口句柄无效".into());
    }
    unsafe {
        let ex = GetWindowLongPtrW(raw, GWL_EXSTYLE);
        SetWindowLongPtrW(raw, GWL_EXSTYLE, ex | WS_EX_LAYERED);
        if SetLayeredWindowAttributes(raw, 0, alpha, LWA_ALPHA) == 0 {
            return Err("设置窗口透明度失败".into());
        }
    }
    Ok(())
}

#[allow(dead_code)]
#[cfg(not(windows))]
fn set_window_alpha(_win: &tauri::WebviewWindow, _alpha: u8) -> Result<(), String> {
    Ok(())
}

async fn snip_begin(app: AppHandle) -> Result<(), String> {
    /* 新会话：让上一次迟到的收尾线程（`am_snip_ready` 里那条）失效 */
    SNIP_GEN.fetch_add(1, Ordering::SeqCst);
    /* 0.1.27：`Ctrl+C` / `Ctrl+S` 恢复（owner 要的），所以又要判「这颗键是真人按的还是
       外部程序注入的」—— 见 core/src/keywatch.rs。钩子必须装在有消息泵的**主线程**上，
       走 run_on_main_thread；装不上/没收到任何事件时判据自动放行，不会让快捷键失效。 */
    keywatch::reset();
    /* 钩子**不占关键路径**：它要等系统调度、还要建消息泵，慢的时候几十毫秒；
       而用户至少要几百毫秒之后才会按 Ctrl+C/S。扔后台装，F1 → 可框选这段更快。 */
    std::thread::spawn(|| {
        let ok = keywatch::install();
        if let Some(d) = LOG_DIR.get() {
            log_runtime(
                d,
                &format!(
                    "keywatch install ok={ok} tid={} err={}",
                    keywatch::hook_tid(),
                    keywatch::last_error()
                ),
            );
        }
    });
    /* 残留状态清理。**这个不能省**：覆盖层被外部关掉（Alt+F4 / 崩溃 / 用户点了别处）时
       `am_snip_cancel` 不会执行，slot 一直占着 → 之后每次按 F1 都回"上一次截图还没结束"，
       永久失效，用户只会说"F1 坏了"。有窗口才算真在进行中。 */
    {
        let mut g = snip_slot().lock().unwrap_or_else(|e| e.into_inner());
        if g.is_some() {
            if app.get_webview_window("snip").is_some() {
                return Err("上一次截图还没结束".into());
            }
            if let Some(s) = g.take() {
                let _ = std::fs::remove_file(&s.tmp);
            }
        }
    }
    /* 上次的底图先撤掉（正常会随 cancel/finish 撤，这里兜残留） */
    splash_close();
    /* 残留窗口（状态空了但窗口还没销毁完）：**必须等它真的消失**。
       `close()` 是排进消息队列的，紧接着 `build()` 同一个 label 会撞
       "a webview with label `snip` already exists"（2026-11-17 实测日志）。 */
    if let Some(old) = app.get_webview_window("snip") {
        let _ = old.close();
        for _ in 0..60 {
            if app.get_webview_window("snip").is_none() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    /* 计时（0.1.29 提速用）：从进 `snip_begin` 到窗口建好，各阶段各占多少毫秒。
       只在 rust 端口径里量，不含前端 thumb 解码 —— 那部分看 `snip ready`。 */
    let t_all = std::time::Instant::now();
    *SNIP_T0.lock().unwrap_or_else(|e| e.into_inner()) = Some(t_all);
    /* 不再有"藏贴图 → 等 DWM 交一帧"那 50ms：贴图本来就要留在画面里
       （见上方 3640 那段说明），没有窗口要从屏幕上撤下来，也就没有残影要等。
       顺带把 F1 → 能框选的路径又省掉 50ms。 */

    // 截屏要在开覆盖窗**之前**：覆盖窗一开，截到的就是它自己
    let shot = match screen::capture_virtual() {
        Ok(s) => s,
        Err(e) => return Err(e),
    };
    /* 0.3.0「A 方案」：默认不再走 WebView，整块覆盖层由 `snip_native` 用 GDI 画
       （冻结图 / 拖框 / 工具栏 / 标注 / 撤销全在里面），交付仍复用 `am_snip_finish`。
       老路径留在后面，`AM_SNIP_WEBVIEW=1` 可以切回去对照。 */
    if std::env::var("AM_SNIP_WEBVIEW").map(|v| v == "1").unwrap_or(false) == false {
        /* AM-0003：覆盖层要拿到「加到灵感板」的候选列表。**在抢互斥之前采集**（与设计 §5.1
           的时序一致：deliver_targets → 然后才 busy=true）：
           ① 覆盖层是纯 Win32 消息循环，中途没法再问后端，所以必须开窗前拿到；
           ② 放在忙窗口**之外**：读板注册表 + 两次小表查询虽快，但它不属于"这次截图"的
              必要步骤，不该算进"F1 → 能框选"那段延迟里（D-1 / INV-06）。
           一次 F1 期间板子不会变（开板也得等这次会话结束才能操作），采集一次就够。 */
        let targets = {
            let st = app.state::<AppState>();
            let mut a = lock(&st);
            deliver_targets(&mut a)
        };
        /* **原生会话互斥**（0.4.24）：上一个原生会话没结束就不许再开新的。
           见 `snip_native_busy` 的注释 —— 并发会话是"取消后遮罩残留"的根因。

           0.6.1 起加**自愈**：这个标志只有会话线程正常收尾才会置回 false，
           线程卡死 / 窗口被外部销毁时它会永远停在 true，之后每次 F1 都被自己挡回去
           （表现就是"再也截不了图"）。所以拒绝之前先问一句"覆盖层还在吗" ——
           不在就把标志复位、照常开新的。 */
        if snip_native_busy().load(std::sync::atomic::Ordering::SeqCst) && !snip_native::alive() {
            if let Some(d) = LOG_DIR.get() {
                log_runtime(d, "snip busy flag stale (no overlay) -> reset");
            }
            snip_native_busy().store(false, std::sync::atomic::Ordering::SeqCst);
        }
        if snip_native_busy().swap(true, std::sync::atomic::Ordering::SeqCst) {
            if let Some(d) = LOG_DIR.get() {
                log_runtime(d, "snip start REJECT busy (overlay alive)");
            }
            return Err("上一次截图还没结束".into());
        }
        /* 屏幕上的贴图窗口：原生层压暗时要**把它们跳过去**，保持 100% 亮度
           （owner 2026-11-19：「截图时贴图不该慢慢消失」）。
           矩形用物理像素、换算到虚拟桌面左上角 —— 和 `shot` 的坐标系一致。 */
        let keep: Vec<[i32; 4]> = {
            use tauri::Manager;
            let mut v = Vec::new();
            for (l, w) in app.webview_windows() {
                /* 热备窗是隐形的，跳过：否则它那块矩形会在压暗层上留一个"亮洞" */
                if !l.starts_with("peek") || peek_is_spare(&l) {
                    continue;
                }
                let (Ok(p), Ok(s)) = (w.outer_position(), w.outer_size()) else {
                    continue;
                };
                v.push([p.x - shot.x, p.y - shot.y, s.width as i32, s.height as i32]);
            }
            v
        };
        let app2 = app.clone();
        std::thread::spawn(move || {
            /* 放在线程第一行：这个线程怎么结束都要放开互斥（panic 也放） */
            let _busy = SnipBusyGuard;
            let t0 = std::time::Instant::now();
            let theme = ui_theme();
            let out = snip_native::run(&shot, theme, &keep, &targets);
            match out {
                Some(d) => {
                    use base64::{engine::general_purpose::STANDARD, Engine as _};
                    let b64 = STANDARD.encode(&d.png);
                    let place = vec![d.place[0], d.place[1], d.place[2], d.place[3]];
                    let r = tauri::async_runtime::block_on(am_snip_finish(
                        app2.clone(),
                        b64,
                        d.action.clone(),
                        Some(d.from.unwrap_or_else(|| "native".to_string())),
                        Some(place),
                        d.target.clone(),
                    ));
                    if let Err(e) = r {
                        if let Some(dir) = LOG_DIR.get() {
                            log_runtime(dir, &format!("snip native deliver FAIL {e}"));
                        }
                    }
                }
                None => {
                    if let Some(dir) = LOG_DIR.get() {
                        log_runtime(dir, "snip native cancel");
                    }
                }
            }
            std::thread::spawn(keywatch::uninstall);
            /* 会话结束（无论交付还是取消）→ 放行下一次 F1（0.4.24 互斥） */
            snip_native_busy().store(false, std::sync::atomic::Ordering::SeqCst);
            if let Some(dir) = LOG_DIR.get() {
                log_runtime(
                    dir,
                    &format!("snip native total={}ms", t0.elapsed().as_millis()),
                );
            }
        });
        return Ok(());
    }

    /* **先铺原生底图**（GDI 直接 blit，零延迟）：用户按下 F1 的下一帧就能看到
       冻住的桌面。WebView 覆盖层随后叠上来画压暗 / 选区 / 工具栏，
       工具栏就绪后（`am_snip_ready`）再把这一层撤掉。
       PNG 编码 + WebView2 起来要几百毫秒，这段时间屏幕上就是这张图 —— 不会黑。 */
    splash_show(shot.x, shot.y, shot.w, shot.h, &shot.rgba);

    if let Some(d) = LOG_DIR.get() {
        log_runtime(d, &format!("snip t capture+hide={}ms", t_all.elapsed().as_millis()));
    }
    let png = match shot.png() {
        Ok(p) => p,
        Err(e) => return Err(e),
    };
    let tmp = std::env::temp_dir().join(format!(
        "am-snip-{}.png",
        std::process::id() as u64 * 1000 + (db::now_ts() as u64 % 1000)
    ));
    if let Err(e) = std::fs::write(&tmp, &png) {
        return Err(format!("写截图临时文件失败：{e}"));
    }

    if let Some(d) = LOG_DIR.get() {
        log_runtime(
            d,
            &format!("snip t png+write={}ms (png {}KB)", t_all.elapsed().as_millis(), png.len() / 1024),
        );
    }
    let scale = app
        .get_webview_window("main")
        .and_then(|w| w.scale_factor().ok())
        .unwrap_or(1.0);
    let (vx, vy, vw, vh) = (shot.x, shot.y, shot.w, shot.h);
    /* 低清底图（480 宽）：窗口一显示就有内容，治"截图开始黑一下"。
       详见 `screen::Shot::thumb_png` —— 高清图上传纹理要 300~400ms，
       这段时间里窗口只能显示自己的背景色。 */
    let thumb = {
        use base64::{engine::general_purpose::STANDARD, Engine as _};
        shot.thumb_png(480)
            .ok()
            .map(|b| format!("data:image/png;base64,{}", STANDARD.encode(&b)))
    };
    /* 平均色：覆盖层根节点先铺它。WebView 在隐藏窗口里不预合成，
       窗口显示到第一帧之间那 200~400ms 只能看到 WebView 背景（近黑）——
       铺成截图的平均色之后，那一段看起来就是"屏幕压暗了一下"。 */
    let avg = shot.avg_rgb();
    *snip_slot().lock().unwrap_or_else(|e| e.into_inner()) =
        Some(SnipState { shot, tmp: tmp.clone() });

    if let Some(old) = app.get_webview_window("snip") {
        let _ = old.close();
    }
    let boot = serde_json::json!({
        "src": media_url(&tmp),
        "thumb": thumb,
        "avg": avg,
        "scale": scale,
        "x": vx, "y": vy, "w": vw, "h": vh,
        /* 设计稿 v1.3：截图界面跟随软件主题（工具栏 / 提示条配色） */
        "theme": match ui_theme() { 1 => "light", _ => "dark" },
    });
    if let Some(d) = LOG_DIR.get() {
        log_runtime(d, &format!("snip t thumb={}ms", t_all.elapsed().as_millis()));
    }
    let script = format!("window.__AM_SNIP__ = {boot};");
    /* 同贴图窗：AM_CDP=1 时这里也必须带同一串调试参数，否则建不出来（坑表 #42）。
       默认走原生覆盖层，这条路只有 `AM_SNIP_WEBVIEW=1` 才会走，但同样是 WebView2 窗。 */
    let win = cdp_win(tauri::WebviewWindowBuilder::new(&app, "snip", tauri::WebviewUrl::App("index.html".into()))
        .title("截图")
        .inner_size(vw as f64 / scale, vh as f64 / scale)
        .position(vx as f64 / scale, vy as f64 / scale)
        .decorations(false)
        /* **不透明 + 先隐形**（实测：透明窗口里 WebView2 只画得出文字，位图完全不渲染，
           所以不能靠"透出桌面"来躲黑屏）。
           现在的顺序：建不可见窗 → 设 layered alpha=1 → show（窗口可见，WebView2 才开始
           出帧，但人眼看不见）→ 低清底图解码完 → `am_snip_ready` 打回不透明。
           配合 120ms 淡入，用户看到的是覆盖层柔和浮现，不是"闪一下黑"。 */
        .transparent(false)
        /* 窗口底色 = 这张截图的平均色（不是全局深色底）：新开的 WebView2 窗口在
           交出第一帧之前露出来的就是它。哪怕淡入比内容快，露出来的也是图像主色调，
           而不是一块纯黑（`body.snip-body` 是 transparent，所以看得到窗口底色）。 */
        .background_color(tauri::window::Color(avg[0], avg[1], avg[2], 255))
        .shadow(false)
        .resizable(false)
        /* **不置顶**：原生底图（splash）在上面盖着，它才能"先悄悄渲染、后揭幕"。
           0.2.3 实测：WebView2 的合成内容**不吃 layered alpha**（设了 alpha=1
           窗口照样是不透明的黑），所以"半透明隐身"这条路走不通，只能靠底图盖。 */
        .always_on_top(false)
        .skip_taskbar(true)
        /* **先不显示**（owner 2026-11-17 报「截图开始先黑屏一下」）：
           以前这里一建窗就是可见的，而整屏底图要等 WebView2 起来、React 挂上、
           `<img>` 解码完才画得出来 —— 中间那 100~300ms 用户看到的是窗口自己的
           背景色（深色主题下就是一片黑），所以每次截图都"黑一下"。
           现在的顺序：建不可见窗 → 前端底图 onLoad 且画完第一帧 → `am_snip_ready`
           把它显示出来。人眼看到的第一帧就是冻结的桌面，不再是黑屏。 */
        /* 排查开关：AM_SNIP_VISIBLE=1 时建出来就 visible（用来验证"先 show 再画"
           和"建窗即 visible" 对首帧时间有没有区别）。默认仍是先隐形、随后 show。 */
        .visible(std::env::var("AM_SNIP_VISIBLE").map(|v| v == "1").unwrap_or(false))
        .initialization_script(&script))
        .build()
        .map_err(|e| {
            if let Some(d) = LOG_DIR.get() {
                log_runtime(d, &format!("snip build FAIL {e}"));
            }
            let mut g = snip_slot().lock().unwrap_or_else(|x| x.into_inner());
            if let Some(s) = g.take() {
                let _ = std::fs::remove_file(&s.tmp);
            }
            format!("截图窗口创建失败：{e}")
        })?;
    /* 先隐形再 show：窗口必须是"可见 + 置顶"的（WebView2 才肯出帧、Chromium 才不判遮挡），
       但此刻它还是一块没画好的底色 —— alpha=1 让用户看到的是下面那块冻结的桌面。
       首帧探针确认内容真的画出来之后，`am_snip_ready` 把它淡到 255 并撤底图。 */
    let vis_now = std::env::var("AM_SNIP_VISIBLE").map(|v| v == "1").unwrap_or(false);
    if !vis_now {
        let _ = win.show();
    }
    /* **不要抢焦点**：这一刻前台是那块原生层（它要接鼠标拖框和 Esc）。
       焦点在原生层 → 用户立刻能框选；网页画好了由协调线程再交还焦点。 */
    if let Some(d) = LOG_DIR.get() {
        log_runtime(
            d,
            &format!("snip t window-shown={}ms", t_all.elapsed().as_millis()),
        );
    }

    /* 协调线程（0.2.4「C 方案」）：
       此刻屏幕上/前台都是那块原生层，用户已经能拖框了。这里只做两件事：
         ① 用户按 Esc / 右键 → 整场取消（不用等网页）；
         ② 网页该画好了（实测 F1+1050ms）且手没在拖 → 把当前选区推给网页，
            再把网页提到最前、撤掉原生层。之后标注、工具栏、放大镜全归网页，
            功能和以前一模一样。 */
    {
        let app2 = app.clone();
        let win2 = win.clone();
        let gen = SNIP_GEN.load(Ordering::SeqCst);
        std::thread::spawn(move || {
            let t0 = SNIP_T0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .map(|t| t)
                .unwrap_or_else(std::time::Instant::now);
            let reveal = std::env::var("AM_SNIP_REVEAL_MS")
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(1050);
            if let Some(d) = LOG_DIR.get() {
                log_runtime(d, &format!("snip coord start gen={gen} reveal={reveal}"));
            }
            let mut ticks = 0u32;
            loop {
                ticks += 1;
                if ticks % 20 == 0 {
                    if let Some(d) = LOG_DIR.get() {
                        log_runtime(
                            d,
                            &format!(
                                "snip coord tick {}ms dragging={} rect={:?}",
                                t0.elapsed().as_millis(),
                                splash::dragging(),
                                splash::current_rect()
                            ),
                        );
                    }
                }
                if SNIP_GEN.load(Ordering::SeqCst) != gen {
                    return;
                }
                if splash::take_cancel() {
                    if let Some(d) = LOG_DIR.get() {
                        log_runtime(d, "snip native cancel（原生层 Esc/右键）");
                    }
                    snip_abort(&app2);
                    return;
                }
                /* 兜底：如果因为丢鼠标捕获等原因一直显示"还在拖"，最多再等 3 秒就强行交接，
                   否则整场会卡死（0.2.4 实测过一次）。 */
                let overdue = t0.elapsed() >= Duration::from_millis(reveal + 3000);
                if t0.elapsed() >= Duration::from_millis(reveal)
                    && (!splash::dragging() || overdue)
                {
                    if let Some(r) = splash::current_rect() {
                        if r[2] >= 6 && r[3] >= 6 {
                            let payload = serde_json::json!({
                                "x": r[0], "y": r[1], "w": r[2], "h": r[3]
                            });
                            let _ = app2.emit_to("snip", "snip:sel", payload);
                            /* 给网页一帧把选区画上去，再接手 */
                            std::thread::sleep(Duration::from_millis(45));
                        }
                    }
                    if SNIP_GEN.load(Ordering::SeqCst) != gen {
                        return;
                    }
                    let _ = win2.set_always_on_top(true);
                    let _ = win2.set_focus();
                    splash::freeze();
                    splash_close();
                    if let Some(d) = LOG_DIR.get() {
                        log_runtime(
                            d,
                            &format!("snip t handoff={}ms", t0.elapsed().as_millis()),
                        );
                    }
                    return;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
        });
    }
    Ok(())
}

/// 清掉**历史内置库**：换过安装目录（或换过 debug / release 构建）之后，库表里会
/// 攒下好几个 `screenshots` —— 旧安装目录一个、当前 exe 一个。侧栏和设置页会把它们
/// 都列成「截图（内置）」，用户看到两行，还会以为以后导入会跑到旧的那行去
/// （实际导入一直走 `shot_dir()` = 当前 exe 同级）。
///
/// 只留当前 exe 那一个：摘掉的是**索引登记**，磁盘上的图片一张不动
/// （`remove_lib` 不删素材文件），想找回直接去旧目录翻。
fn prune_stale_builtin_libs(app: &mut App) -> Vec<String> {
    let now = shot_dir().to_string_lossy().to_string();
    let stale: Vec<String> = app
        .lib_roots()
        .unwrap_or_default()
        .into_iter()
        .filter(|r| is_builtin_root(r) && !same_path(r, &now))
        .collect();
    for r in &stale {
        if let Err(e) = app.remove_lib(r) {
            if let Some(d) = LOG_DIR.get() {
                log_runtime(d, &format!("清历史内置库失败 {r}：{e}"));
            }
        }
    }
    stale
}

fn remember_shot_dir(app: &AppHandle) {
    let dir = shot_dir().to_string_lossy().to_string();
    let st = app.state::<AppState>();
    let mut a = lock(&st);

    /* 先清历史内置库（0.5.7）：必须在登记当前截图目录**之前** —— 否则旧那行会被
       refresh 再刷一遍，界面上要等下一次 fs://changed 才消失。 */
    let stale = prune_stale_builtin_libs(&mut a);
    if !stale.is_empty() {
        if let Some(d) = LOG_DIR.get() {
            log_runtime(d, &format!("清掉历史内置库 {} 个：{stale:?}", stale.len()));
        }
    }

    if a.lib_for_path(&dir).is_some() {
        let mut set = HashSet::new();
        set.insert(PathBuf::from(&dir));
        refresh_dirs(&mut a, &set);
        return;
    }
    /* 内置库**不占用户那 3 个名额**（owner 2026-11-17）：以前这里判 `lib_count >= 3`
       就 return，于是用户挂满 3 个自己的库之后，截图目录就再也进不来了 ——
       剪了图、贴了图，软件里找不到（"截图去哪了"）。现在永远登记。 */
    if let Err(e) = a.scan(&dir, |_p| {}) {
        if let Some(d) = LOG_DIR.get() {
            log_runtime(d, &format!("截图目录加入素材库失败：{e}"));
        }
    }
}

/// 从 PNG 头里读 `IHDR` 的宽高（签名 8B + 长度 4B + `IHDR` 4B + 宽 4B + 高 4B，大端）。
///
/// 为什么要它：`board` 这条交付拿到的只有 PNG 字节，没有"剪贴板给的宽高"。
/// 这两个数**只用于兜底**（索引里已经有宽高时以索引为准），所以读不出来就返回 `(0, 0)`，
/// 绝不让"读不到尺寸"变成一次交付失败。
fn png_size(bytes: &[u8]) -> (u32, u32) {
    if bytes.len() >= 24 && &bytes[12..16] == b"IHDR" {
        let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
        return (w, h);
    }
    (0, 0)
}

/// 解 base64 并确认它真是 PNG（前端 canvas 的 `toDataURL` 一定给 PNG）。
fn png_from_b64(data: &str) -> Result<Vec<u8>, String> {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    let body = data.split_once(',').map(|(_, b)| b).unwrap_or(data);
    let bytes = STANDARD.decode(body.trim()).map_err(|e| format!("图片数据坏了：{e}"))?;
    if bytes.len() < 8 || &bytes[..8] != b"\x89PNG\r\n\x1a\n" {
        return Err("拿到的不是 PNG".into());
    }
    Ok(bytes)
}

/// 裁出选区（**只裁不存**）。`x/y/w/h` 是截图窗口里的 CSS 像素，
/// `scale` 是覆盖窗的缩放比（前端从 boot 里带过来，比事后查窗口稳）。
///
/// 返回 `data:image/png;base64,…` + 物理像素宽高：前端拿它当 canvas 底图。
/// 用 data URL 而不是 `peekfile://`，是因为**跨域图片会把 canvas 污染掉**，
/// 一污染 `toDataURL` 就抛错，标注就导不出来了。
#[tauri::command]
fn am_snip_crop(
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    scale: f64,
) -> Result<(String, u32, u32), String> {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    let g = snip_slot().lock().unwrap_or_else(|e| e.into_inner());
    let Some(s) = g.as_ref() else {
        return Err("截图数据已经过期，请重新按一次快捷键".into());
    };
    let sc = if scale > 0.0 { scale } else { 1.0 };
    let img = s
        .shot
        .crop(
            (x * sc).round() as i32,
            (y * sc).round() as i32,
            (w * sc).round() as i32,
            (h * sc).round() as i32,
        )
        .ok_or_else(|| "选区太小了".to_string())?;
    let png = screen::png_of(&img)?;
    Ok((
        format!("data:image/png;base64,{}", STANDARD.encode(&png)),
        img.width(),
        img.height(),
    ))
}

/// 整张截图（**data URL**）。前端拿它建一张离屏 canvas 当"像素源"：
/// 放大镜要看像素、马赛克要采样、导出要合成 —— 都需要能 `getImageData`，
/// 而 `boot.src` 是 `http://peekfile.localhost/…`（跨源），画进 canvas 会污染，
/// `toDataURL` 直接抛错。所以这里给一份同源的 data URL。
#[tauri::command]
fn am_snip_full() -> Result<String, String> {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    let t = std::time::Instant::now();
    let g = snip_slot().lock().unwrap_or_else(|e| e.into_inner());
    let Some(s) = g.as_ref() else {
        return Err("截图数据已经过期，请重新按一次快捷键".into());
    };
    let png = s.shot.png()?;
    let out = format!("data:image/png;base64,{}", STANDARD.encode(&png));
    if let Some(d) = LOG_DIR.get() {
        let total = SNIP_T0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .map(|s| s.elapsed().as_millis())
            .unwrap_or(0);
        log_runtime(
            d,
            &format!(
                "snip t full={}ms ({}KB, from F1 {total}ms)",
                t.elapsed().as_millis(),
                out.len() / 1024
            ),
        );
    }
    Ok(out)
}

/// 光标底下那一扇顶层窗口的矩形（**照 Snipaste 的"自动识别窗口"**）。
///
/// 入参 `x/y` 是覆盖层里的 CSS 像素；返回值也用 CSS 像素（相对覆盖层左上角）。
/// 找不到（桌面 / 全透明窗 / 只剩自己）就返回 `None`，前端就只显示十字线。
///
/// 为什么不用 `WindowFromPoint`：那个函数返回的一定是**最上面**那扇 —— 也就是我们自己的
/// 截图覆盖窗。所以这里按 z-order 从上往下走，跳过自己（覆盖层 + 原生底图），
/// 取第一扇"可见 + 没被 DWM 隐藏 + 矩形包含该点"的顶层窗口。
#[derive(serde::Serialize)]
struct WinBox {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
}

#[cfg(windows)]
fn window_rect_at(px: i32, py: i32, skip: &[isize]) -> Option<(i32, i32, i32, i32)> {
    type Hwnd = isize;
    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    struct Rc {
        l: i32,
        t: i32,
        r: i32,
        b: i32,
    }
    extern "system" {
        fn GetTopWindow(parent: Hwnd) -> Hwnd;
        fn GetWindow(h: Hwnd, cmd: u32) -> Hwnd;
        fn GetWindowRect(h: Hwnd, r: *mut Rc) -> i32;
        fn IsWindowVisible(h: Hwnd) -> i32;
        fn IsIconic(h: Hwnd) -> i32;
        fn GetWindowLongPtrW(h: Hwnd, idx: i32) -> isize;
        fn DwmGetWindowAttribute(h: Hwnd, attr: u32, pv: *mut core::ffi::c_void, cb: u32) -> i32;
        fn GetWindowThreadProcessId(h: Hwnd, pid: *mut u32) -> u32;
    }
    const GW_HWNDNEXT: u32 = 2;
    const GWL_EXSTYLE: i32 = -20;
    const WS_EX_TRANSPARENT: isize = 0x0000_0020;
    const WS_EX_TOOLWINDOW: isize = 0x0000_0080;
    const DWMWA_EXTENDED_FRAME_BOUNDS: u32 = 9;
    const DWMWA_CLOAKED: u32 = 14;

    let me = std::process::id();
    unsafe {
        let mut h = GetTopWindow(0);
        let mut guard = 0;
        while h != 0 && guard < 4000 {
            guard += 1;
            /* 本进程的窗口一律不算"底下的窗口"：覆盖层、原生底图、贴图窗都是我们自己的。
               只按句柄排除不够 —— 底图窗口销毁是异步的，句柄早清空了窗口还在。 */
            let mut pid: u32 = 0;
            GetWindowThreadProcessId(h, &mut pid);
            if !skip.contains(&h) && pid != me && IsWindowVisible(h) != 0 && IsIconic(h) == 0 {
                let ex = GetWindowLongPtrW(h, GWL_EXSTYLE);
                /* 全透明穿透窗（输入法候选、覆盖层之类）不算"窗口" */
                if ex & WS_EX_TRANSPARENT == 0 {
                    let mut cloaked: u32 = 0;
                    let _ = DwmGetWindowAttribute(
                        h,
                        DWMWA_CLOAKED,
                        &mut cloaked as *mut u32 as *mut core::ffi::c_void,
                        4,
                    );
                    if cloaked == 0 {
                        /* 优先用 DWM 的"可见边框"：GetWindowRect 含一圈看不见的阴影边，
                           自动识别出来的框会比眼睛看到的窗口大 7~8px */
                        let mut rc = Rc::default();
                        let ok = DwmGetWindowAttribute(
                            h,
                            DWMWA_EXTENDED_FRAME_BOUNDS,
                            &mut rc as *mut Rc as *mut core::ffi::c_void,
                            std::mem::size_of::<Rc>() as u32,
                        ) == 0
                            || GetWindowRect(h, &mut rc) != 0;
                        if ok
                            && rc.r > rc.l
                            && rc.b > rc.t
                            && px >= rc.l
                            && px < rc.r
                            && py >= rc.t
                            && py < rc.b
                        {
                            /* 工具窗口（浮动面板）也让用户能选中，只是别把它当成桌面的替代 */
                            let _ = WS_EX_TOOLWINDOW;
                            return Some((rc.l, rc.t, rc.r - rc.l, rc.b - rc.t));
                        }
                    }
                }
            }
            h = GetWindow(h, GW_HWNDNEXT);
        }
    }
    None
}

#[cfg(not(windows))]
fn window_rect_at(_px: i32, _py: i32, _skip: &[isize]) -> Option<(i32, i32, i32, i32)> {
    None
}

/// 光标按像素微调（Snipaste 的 W/A/S/D）。
#[tauri::command]
fn am_cursor_step(dx: i32, dy: i32) -> Result<(), String> {
    #[cfg(windows)]
    {
        #[repr(C)]
        struct Pt {
            x: i32,
            y: i32,
        }
        extern "system" {
            fn GetCursorPos(p: *mut Pt) -> i32;
            fn SetCursorPos(x: i32, y: i32) -> i32;
        }
        let mut p = Pt { x: 0, y: 0 };
        unsafe {
            GetCursorPos(&mut p);
            SetCursorPos(p.x + dx, p.y + dy);
        }
    }
    let _ = (dx, dy);
    Ok(())
}

#[tauri::command]
async fn am_snip_window_at(
    app: AppHandle,
    x: f64,
    y: f64,
    scale: f64,
) -> Result<Option<WinBox>, String> {
    let (sx, sy, sw, sh) = {
        let g = snip_slot().lock().unwrap_or_else(|e| e.into_inner());
        match g.as_ref() {
            Some(s) => (s.shot.x, s.shot.y, s.shot.w as i32, s.shot.h as i32),
            None => return Ok(None),
        }
    };
    let sc = if scale > 0.0 { scale } else { 1.0 };
    let px = sx + (x * sc).round() as i32;
    let py = sy + (y * sc).round() as i32;
    let mut skip: Vec<isize> = Vec::new();
    if let Some(w) = app.get_webview_window("snip") {
        if let Ok(h) = w.hwnd() {
            skip.push(h.0 as isize);
        }
    }
    let splash = SPLASH_HWND_VIEW.load(Ordering::SeqCst);
    if splash != 0 {
        skip.push(splash);
    }
    let Some((rx, ry, rw, rh)) = window_rect_at(px, py, &skip) else {
        return Ok(None);
    };
    /* 夹到截图范围内（窗口可能有一半在屏幕外） */
    let l = rx.max(sx);
    let t = ry.max(sy);
    let r = (rx + rw).min(sx + sw);
    let b = (ry + rh).min(sy + sh);
    if r <= l || b <= t {
        return Ok(None);
    }
    Ok(Some(WinBox {
        x: (l - sx) as f64 / sc,
        y: (t - sy) as f64 / sc,
        w: (r - l) as f64 / sc,
        h: (b - t) as f64 / sc,
    }))
}

/// 收下前端合成好的整张图（含标注），按 `action` 处理：
/// `copy` 进剪贴板 / `save` 存到截图目录 / `saveas` 让用户选位置 / `peek` 直接贴到屏幕上 /
/// `board` 落一次盘再后台挂到一块灵感板上（AM-0003，唯一的新去向）。
///
/// 顺序很重要：**先落盘/进剪贴板，成功了才关窗**。反过来的话任何一步失败都表现为
/// "窗口一闪就没了、什么都没留下"，用户完全无从判断（0.9.x 就是这么被坑的）。
#[tauri::command]
async fn am_snip_finish(
    app: AppHandle,
    png: String,
    action: String,
    from: Option<String>,
    place: Option<Vec<f64>>,
    /* 只表示板 key（`tag:x` / `coll:N` / `snap:N`），只有 `board` 用。
       必须是可选：老 WebView 路径（`Snip.tsx`）只传 4 个参数（AC-14）。 */
    target: Option<String>,
) -> Result<Option<String>, String> {
    let t_snip_in = perf_now_ms();
    /* 闸门（只拦 `ctrl+c` / `ctrl+s` 这两条快捷键）：
       本机有程序会向前台窗口注入 Ctrl+C（`core/src/keywatch.rs` 抓到同毫秒的
       `0xa2` + `C`，两条都带 INJECTED）。判据是「最近 1.2s 内真人按的是不是这颗键」。

       **挡下来必须静默**：不关窗、不写剪贴板、不落盘，也**不往界面弹任何东西**
       （0.1.25 那次弹了个红条、整块覆盖层变红，owner 明确说"这种是什么情况，从源头解决"）。
       用户看到的应该是"这次 Ctrl+C 没有任何反应"，而不是一个报错。
       按钮 / 中键是鼠标动作，不经过这里，不受影响。 */
    let shortcut_vk = match from.as_deref() {
        Some("ctrl+c") => Some(0x43u32), // 'C'
        Some("ctrl+s") => Some(0x53u32),           // 'S'
        Some("ctrl+shift+s") => Some(0x53u32),     // 'S'（另存为）
        _ => None,
    };
    if let Some(vk) = shortcut_vk {
        let (inst, seen, last) = keywatch::state();
        let pass = keywatch::real_key_matches(vk, 1200);
        if let Some(d) = LOG_DIR.get() {
            log_runtime(
                d,
                &format!(
                    "snip gate vk={vk:#x} pass={pass} installed={inst} seen={seen} tid={} last={last:?}",
                    keywatch::hook_tid()
                ),
            );
        }
        if !pass {
            if let Some(d) = LOG_DIR.get() {
                log_runtime(
                    d,
                    &format!(
                        "snip ignore injected action={action} from={}（不是真人按键，静默丢弃）",
                        from.as_deref().unwrap_or("?")
                    ),
                );
            }
            return Ok(None);
        }
    }
    /* 一行审计：谁触发的交付。这个软件出过两次「截完自动复制」，两次都是靠回看
       某一个入口才定位到的 —— 所以每个交付都记，别只在 copy 记。
       0.1.27 起 `from` 可能是 `ctrl+c` / `ctrl+s` / `btn` / `middle-click`。 */
    if let Some(d) = LOG_DIR.get() {
        log_runtime(
            d,
            &format!(
                "snip finish action={action} from={}",
                from.as_deref().unwrap_or("?")
            ),
        );
    }
    /* 贴图要"摆回原处"：`[x, y, w, h]` 全是**物理像素**（虚拟桌面坐标）。
       前端从 boot 的窗口原点 + 选区 CSS 坐标 × scale 算出来，形状不对就当没有。 */
    let place_rect = place.and_then(|p| {
        if p.len() == 4 && p[2] > 2.0 && p[3] > 2.0 {
            Some([p[0], p[1], p[2], p[3]])
        } else {
            None
        }
    });
    let bytes = png_from_b64(&png)?;
    let t_bytes = perf_now_ms();
    /* 这条会话到此结束：正在淡入的收尾线程不许再动窗口 */
    SNIP_GEN.fetch_add(1, Ordering::SeqCst);

    let win = app.get_webview_window("snip");
    let close_snip = || {
        /* 卸掉「真人按键」监视钩子。卸载动作由钩子线程自己做（它收到 STOP 就
           Unhook 并退出），这里只是叫它停 —— 扔后台，别让收尾命令等它。 */
        std::thread::spawn(keywatch::uninstall);
        /* 底图必须一起撤：它是全屏 topmost 的原生窗口，忘了会一直挡着桌面 */
        splash_close();
        if let Some(w) = app.get_webview_window("snip") {
            let _ = w.close();
        }
        let tmp = {
            let mut g = snip_slot().lock().unwrap_or_else(|e| e.into_inner());
            g.take().map(|s| s.tmp).unwrap_or_default()
        };
        if !tmp.as_os_str().is_empty() {
            let _ = std::fs::remove_file(&tmp);
        }
    };

    match action.as_str() {
        "copy" => {
            clipimg::set_png(&bytes).map_err(|e| {
                if let Some(d) = LOG_DIR.get() {
                    log_runtime(d, &format!("snip copy FAIL {e}"));
                }
                e
            })?;
            /* AM-0028（owner 2026-12-17）：Ctrl+C 除复制到剪贴板外，也把这张截图存进
               **软件回收站**（同「贴图」落点：先落截图目录 → `trash_png` 收进回收站），
               不再只是复制完就什么都不留；想找回 / 另存就从回收站还原。
               剪贴板写成功之后才做；存回收站失败**不反悔**（复制已经成功，照样关窗），
               只记日志、文件留在截图目录不丢（`trash_png` 同口径）。 */
            {
                let dir = shot_dir();
                match std::fs::create_dir_all(&dir) {
                    Ok(_) => {
                        let raw = shot_target(&dir, &today_day());
                        match std::fs::write(&raw, &bytes) {
                            Ok(_) => {
                                let _ = trash_png(&app, &raw);
                            }
                            Err(e) => {
                                if let Some(d) = LOG_DIR.get() {
                                    log_runtime(
                                        d,
                                        &format!(
                                            "snip copy->trash FAIL 写截图失败 {}：{e}",
                                            raw.display()
                                        ),
                                    );
                                }
                            }
                        }
                    }
                    Err(e) => {
                        if let Some(d) = LOG_DIR.get() {
                            log_runtime(d, &format!("snip copy->trash FAIL 建不了截图目录：{e}"));
                        }
                    }
                }
            }
            close_snip();
            /* 复制后窗一关、剪贴板里有什么用户看不见，容易以为"什么都没发生"；
               给主窗一个事件，让它弹一句「已复制」。 */
            let _ = app.emit("shot://copied", ());
            Ok(None)
        }
        "peek" => {
            /* 截图贴图：先落到**截图目录**，再收进软件回收站（owner 2026-11-19）。
               "贴图"是临时摆上屏幕的动作，不该在截图目录里堆一堆；
               想留底就从回收站还原（默认回 screenshots，也可以还到指定目录）。 */
            let dir = shot_dir();
            std::fs::create_dir_all(&dir).map_err(|e| format!("建不了截图目录：{e}"))?;
            let raw = shot_target(&dir, &today_day());
            std::fs::write(&raw, &bytes).map_err(|e| format!("写贴图失败：{e}"))?;
            let t_write = perf_now_ms();
            let path = trash_png(&app, &raw);
            let t_trash = perf_now_ms();
            let Some(item) = item_of_file(&path) else {
                return Err("贴图生成失败".into());
            };
            let t_dims = perf_now_ms();
            let (label, reuse) = take_peek_label(&app);
            let rec = PeekRecall {
                label,
                kind: "file".into(),
                path: path.to_string_lossy().to_string(),
                long_edge: PEEK_LONG_EDGE,
                /* 截图贴图：**与选区同尺寸、同位置**（owner 2026-11-18）。
                   有它就绕开"按长边等比缩放 + 居中到鼠标"那套（那是给素材浏览用的）。 */
                place: place_rect,
                ..Default::default()
            };
            peeks().lock().unwrap_or_else(|e| e.into_inner()).push(rec.clone());
            save_peeks_soon();
            perf_mark(&rec.label, "snip_in", t_snip_in);
            perf_mark(&rec.label, "snip_bytes", t_bytes);
            perf_mark(&rec.label, "snip_write", t_write);
            perf_mark(&rec.label, "snip_trash", t_trash);
            perf_mark(&rec.label, "snip_dims", t_dims);
            perf_tick(&rec.label, "snip_rec");
            // 先关覆盖层再开贴图：两个都是置顶窗，顺序反了贴图会被压在截图底下
            close_snip();
            /* 这里**也不碰剪贴板**：贴图是"把它放到屏幕上"，不是"把它复制下来"。
               想复制有明确的「复制」按钮 / Enter / C。 */
            spawn_peek(&app, item, rec, false, reuse).await?;
            Ok(None)
        }
        /* AM-0003：唯一的新去向 —— 落一次真盘 → 后台挂到板上 → 回执（D-1 / D-2 / §3.6）。

           这个臂**必须排在 `_ =>` 之前**，且 action 用共享常量（`snip_native::ACTION_TO_BOARD`）：
           排到后面、或者字符串与覆盖层那边不一致，用户选了「加到灵感板」就会静默走下面那条
           "保存到截图库" —— 图确实存下来了、也不报错，但**没进板**。
           这是整个变更里唯一一种"改错也像成功"的失败。

           时序（D-1）：前台只做 ①校验 ②定落点 ③写一次 PNG，然后立刻 return；入库 + 绑定
           交给 `spawn_blocking`。挂载再慢也按不住 `snip_native_busy`（按住了 = "F1 从此坏了"）。 */
        snip_native::ACTION_TO_BOARD => {
            let key = target.as_deref().unwrap_or("").trim().to_string();
            let st = app.state::<AppState>();
            /* ① 校验。解析不出一块板也要**关覆盖层**（§6.2 硬规则 4）：绝不能让用户卡在
               一块点不动的覆盖层里，错误走回执。 */
            let sink = if key.is_empty() {
                None
            } else {
                let a = lock(&st);
                board_sink_of_key(&a, &key)
            };
            let Some(sink) = sink else {
                let msg = if key.is_empty() {
                    "没指定要加到哪块板：先在主窗右键标签 / 分组 / 快照打开一块灵感板，再试一次"
                        .to_string()
                } else {
                    format!("没能认出这块板（{key}）：先在主窗右键标签 / 分组 / 快照重新打开它")
                };
                if let Some(d) = LOG_DIR.get() {
                    log_runtime(d, &format!("snip deliver FAIL target={key} {msg}"));
                }
                close_snip();
                let _ = app.emit(
                    "snip://delivered",
                    serde_json::json!({
                        "target": "main",
                        "ok": false,
                        "action": snip_native::ACTION_TO_BOARD,
                        "path": "",
                        "where": "",
                        "board": key,
                        "message": msg,
                    }),
                );
                return Ok(None);
            };
            let where_label = board_display_name(&mut lock(&st), &key);
            /* ②③ 前台：定落点 + 写一次真盘。**全程唯一一次落盘**（INV-01 / D-4）：
               板上/库里那一项引用的就是这个文件，不产生第二份副本。 */
            let written = snip_write_png(&st, &sink, &bytes);
            /* 覆盖层无论成败都要关：失败靠回执说清楚，不靠"窗还开着"表达 */
            close_snip();
            let (saved, dir) = match written {
                Ok(v) => v,
                Err(msg) => {
                    if let Some(d) = LOG_DIR.get() {
                        log_runtime(d, &format!("snip deliver FAIL write {msg}"));
                    }
                    let _ = app.emit(
                        "snip://delivered",
                        serde_json::json!({
                            "target": "main",
                            "ok": false,
                            "action": snip_native::ACTION_TO_BOARD,
                            "path": "",
                            "where": where_label,
                            "board": key,
                            "message": msg,
                        }),
                    );
                    return Ok(None);
                }
            };
            /* ④⑤ 后台：入库 + 绑定（**不持有忙标志**）。成功/失败都发一条回执。 */
            let board_label = board_label_of_key(&key);
            let (pw, ph) = png_size(&bytes);
            let app2 = app.clone();
            let key2 = key.clone();
            let saved2 = saved.clone();
            let where2 = where_label.clone();
            tauri::async_runtime::spawn_blocking(move || {
                match paste_bytes_into(&app2, &sink, &saved2, &dir, pw, ph) {
                    Ok(item) => {
                        let _ = app2.emit(
                            "snip://delivered",
                            serde_json::json!({
                                "target": "main",
                                "ok": true,
                                "action": snip_native::ACTION_TO_BOARD,
                                "path": saved2.clone(),
                                "where": where2,
                                "board": key2,
                                "gid": item.id,
                            }),
                        );
                        /* 板窗自己按 label 过滤（D-6）。板窗已经关了就没有收件人，不发。 */
                        if let Some(l) = board_label {
                            let _ = app2.emit(
                                "board://added",
                                serde_json::json!({ "target": l, "path": saved2 }),
                            );
                        }
                    }
                    Err(msg) => {
                        /* 只记日志 + 一条失败回执，**绝不重试**：文件已经在盘上，
                           重试会把"一次失败"放大成一串写盘（§6.2 硬规则 2）。 */
                        if let Some(d) = LOG_DIR.get() {
                            log_runtime(d, &format!("snip deliver mount FAIL {saved2}：{msg}"));
                        }
                        let _ = app2.emit(
                            "snip://delivered",
                            serde_json::json!({
                                "target": "main",
                                "ok": false,
                                "action": snip_native::ACTION_TO_BOARD,
                                "path": saved2,
                                "where": where2,
                                "board": key2,
                                "message": msg,
                            }),
                        );
                    }
                }
            });
            Ok(None)
        }
        /* AM-0032（owner 2026-12-21）：Shift+中键 = 贴图 + 加入 F1 面板勾选的分组 / 快照，
           文件**留在截图文件夹**（不调 `trash_png`，不进软件回收站）。
           与 `peek` 的差异只在两处：① 不把图从 screenshots 挪进回收站；② 入库后走
           `snip_auto_add_to_picked_shelves`（与 Ctrl+S 保存同一条挂载路径：只增成员、
           不动文件；勾选是 F1 面板的会话勾选，没勾就只是"留在截图文件夹的贴图"）。
           顺序照 Save 臂：写盘 → 关覆盖层 → 入库 → `shot://saved`（主窗刷新 + 回执）→
           挂分类 → 贴图窗（用留在截图文件夹的原路径，不复制第二份）。 */
        snip_native::ACTION_PEEK_SHELF => {
            let dir = shot_dir();
            std::fs::create_dir_all(&dir).map_err(|e| format!("建不了截图目录：{e}"))?;
            let raw = shot_target(&dir, &today_day());
            std::fs::write(&raw, &bytes).map_err(|e| format!("写贴图失败：{e}"))?;
            let t_write = perf_now_ms();
            let saved = raw.to_string_lossy().to_string();
            let t_dims = perf_now_ms();
            /* 先关覆盖层再开贴图（两个都是置顶窗，顺序反了贴图会被压在截图底下） */
            close_snip();
            if let Some(d) = LOG_DIR.get() {
                log_runtime(d, &format!("snip peek_shelf -> {saved}（留在截图文件夹，不进回收站）"));
            }
            remember_shot_dir(&app);
            let _ = app.emit("shot://saved", saved.clone());
            snip_auto_add_to_picked_shelves(&app, &saved, "peek_shelf");
            let Some(item) = item_of_file(&raw) else {
                return Err("贴图生成失败".into());
            };
            let (label, reuse) = take_peek_label(&app);
            let rec = PeekRecall {
                label,
                kind: "file".into(),
                path: saved.clone(),
                long_edge: PEEK_LONG_EDGE,
                /* 与选区同尺寸、同位置（与 `peek` 臂同一口径） */
                place: place_rect,
                ..Default::default()
            };
            peeks().lock().unwrap_or_else(|e| e.into_inner()).push(rec.clone());
            save_peeks_soon();
            perf_mark(&rec.label, "snip_in", t_snip_in);
            perf_mark(&rec.label, "snip_bytes", t_bytes);
            perf_mark(&rec.label, "snip_write", t_write);
            perf_mark(&rec.label, "snip_dims", t_dims);
            perf_tick(&rec.label, "snip_rec");
            spawn_peek(&app, item, rec, false, reuse).await?;
            Ok(None)
        }
        _ => {
            let dir = shot_dir();
            std::fs::create_dir_all(&dir).map_err(|e| {
                if let Some(d) = LOG_DIR.get() {
                    log_runtime(d, &format!("snip mkdir FAIL {dir:?} {e}"));
                }
                format!("建不了截图目录 {}：{e}", dir.display())
            })?;
            let day = today_day();
            let default_name = format!("截图 {day}.png");
            let target = if action == "saveas" {
                /* 覆盖层是置顶窗：弹对话框前必须**先取消置顶**，
                   否则文件对话框被压在它下面 —— 用户看到的就是"点了保存什么都没发生"
                   （owner 2026-11-17 反馈）。 */
                if let Some(w) = &win {
                    let _ = w.set_always_on_top(false);
                }
                let picked = rfd::AsyncFileDialog::new()
                    .set_directory(&dir)
                    .set_file_name(&default_name)
                    .save_file()
                    .await;
                if let Some(w) = &win {
                    let _ = w.set_always_on_top(true);
                }
                match picked {
                    Some(h) => h.path().to_path_buf(),
                    None => return Ok(None), // 用户取消：留在覆盖层上继续编辑
                }
            } else {
                /* 同一天多张不覆盖：`截图 2026-11-21 (2).png` */
                shot_target(&dir, &day)
            };
            std::fs::write(&target, &bytes).map_err(|e| {
                if let Some(d) = LOG_DIR.get() {
                    log_runtime(d, &format!("snip write FAIL {target:?} {e}"));
                }
                format!("写截图失败 {}：{e}", target.display())
            })?;
            let saved = target.to_string_lossy().to_string();
            close_snip();
            /* 保存**不动**剪贴板（owner 2026-11-18 报的 bug：「截图完成后老是会直接自动复制」）。
               0.10.0 曾经照 Snipaste 顺手塞一份 PNG —— 后果是用户保存一张截图，
               剪贴板里原来的东西就被静默换掉了，等他要粘别的内容才发现。
               「复制」是一个有明确后果的动作，只能由用户按 C / Enter / 点复制按钮显式触发。 */
            remember_shot_dir(&app);
            let _ = app.emit("shot://saved", saved.clone());
            /* AM-0016：`save` 顺手把这张图加进「覆盖层里勾好的分组 / 快照」
               （AC-9 / AC-10 / AC-11）。顺序是硬的：
               `remember_shot_dir` 先跑（要入库才拿得到 gid）→ `shot://saved` 照发（**不因为
               加成员失败而少发**）→ 最后才是加成员。
               `action == "saveas"` 走的是同一个 `_` 臂，所以这里**必须**显式判 `save`
               （AC-10：只有 save 自动加入）。 */
            if action == "save" {
                snip_auto_add_to_picked_shelves(&app, &saved, "save");
            }
            Ok(Some(saved))
        }
    }
}

/// 「保存后自动加成员」的**纯筛选**（AC-9 / AC-11）：只留 `kind ∈ {group, snap}` 且
/// id 在会话勾选里的那些；顺序按 `rows`（= `ShelfStore::list` 的 `kind, sort, name`）。
///
/// 抽成纯函数是为了能被单测钉住：**勾选里被删掉 / 改成 tag·rule 的那条必须被丢掉**，
/// 不能靠"调用方小心"。
fn snip_save_targets(rows: &[(i64, ShelfKind)], picks: &[i64]) -> Vec<i64> {
    rows.iter()
        .filter(|(_, k)| matches!(k, ShelfKind::Group | ShelfKind::Snap))
        .filter(|(id, _)| picks.contains(id))
        .map(|(id, _)| *id)
        .collect()
}

/// AM-0016：`action == "save"` 之后，把刚存下的这张图挂进**覆盖层里勾好的**分组 / 快照。
/// AM-0032：`Shift + 中键`（`ACTION_PEEK_SHELF`）也复用这一段（`src = "peek_shelf"`），
/// 于是"留在截图文件夹 + 加入 F1 已选分组/快照"与 Ctrl+S 的挂载语义**同一份实现**。
///
/// 语义全在这一段里（ready.md AC-9 / AC-10 / AC-11 / 硬约束 6）：
/// · `src` 只进日志前缀（`snip {src} shelf` / `snip peek_shelf shelf`），语义逐字相同；
/// · 只**增成员**：不搬文件、**不进回收站**（`trash_png` 只属于 `pin` 那条老路）；
/// · 会话勾选是**进程内存**里的状态（`snip_native::session_save_picks`）—— 没勾过就是
///   空表，于是"未选时的行为与现状逐项一致"；
/// · **任何一步失败只记日志**：取不到 gid / shelf 被删 / kind 不再是 group·snap /
///   `add_filtered` 报错 —— 一律不许把"保存成功"说成失败（文件已经在盘上、
///   `shot://saved` 也早就发出去了）；
/// · 写成员走**唯一**那条路 `ShelfStore::add_filtered`（存在性过滤 + rule 拒绝），
///   不改 DDL、不新增表列。
///
/// 锁的纪律：持 `AppState` 锁只做内存与 SQLite，**日志与 emit 全在放锁之后**
/// （与 `am_shelf_items_remove` / `remember_shot_dir` 同一条规矩）。
fn snip_auto_add_to_picked_shelves(app: &AppHandle, saved: &str, src: &str) {
    let picks = snip_native::session_save_picks();
    if picks.is_empty() {
        return; /* 默认态（一个分组/快照都没勾）：与改动前逐项一致 */
    }
    let mut logs: Vec<String> = Vec::new();
    let mut changed: Vec<i64> = Vec::new();
    {
        let st = app.state::<AppState>();
        let a = lock(&st);
        let app_ref: &App = &a;
        /* gid 的取法与 `paste_bytes_into` **逐句同源**：目录已入库 → `lib_for_path`；
           再用 `asset_id_by_path` 在索引里找那一行 → `am_core::gid`。拿不到就**只记日志**
           （索引偶尔还没刷到；重试等于把一次保存放大成一串写盘）。 */
        let gid = match app_ref.lib_for_path(saved) {
            None => {
                logs.push(format!(
                    "snip {src} shelf：目录还没进素材库，跳过加成员 {saved}"
                ));
                None
            }
            Some(lib_id) => match app_ref.conn_for_path(saved) {
                Err(e) => {
                    logs.push(format!("snip {src} shelf：拿不到库连接（{e}），跳过加成员"));
                    None
                }
                Ok(c) => match db::asset_id_by_path(c, saved) {
                    Ok(Some(local)) => Some(am_core::gid(lib_id, local)),
                    Ok(None) => {
                        logs.push(format!(
                            "snip {src} shelf：索引里还没有这张图，跳过加成员 {saved}"
                        ));
                        None
                    }
                    Err(e) => {
                        logs.push(format!("snip {src} shelf：查 asset id 失败（{e}）"));
                        None
                    }
                },
            },
        };
        if let Some(g) = gid {
            let conn = app_ref.shelf_db();
            let rows = match ShelfStore::list(conn, None) {
                Ok(v) => v,
                Err(e) => {
                    logs.push(format!(
                        "snip {src} shelf：读 shelves 失败（{e}），本次不加成员"
                    ));
                    Vec::new()
                }
            };
            let pairs: Vec<(i64, ShelfKind)> = rows.iter().map(|r| (r.id, r.kind)).collect();
            for id in snip_save_targets(&pairs, &picks) {
                let name = rows
                    .iter()
                    .find(|r| r.id == id)
                    .map(|r| r.name.clone())
                    .unwrap_or_default();
                match ShelfStore::add_filtered(conn, app_ref, id, &[g]) {
                    Ok(rep) => {
                        logs.push(format!(
                            "snip {src} shelf add id={id} name={name} inserted={} existed={} dropped={}",
                            rep.inserted, rep.existed, rep.dropped
                        ));
                        /* 只有**真插进去了**才值得叫醒界面；本来就有的成员不必刷 */
                        if rep.inserted > 0 {
                            changed.push(id);
                        }
                    }
                    /* AC-11：某一条失败**不许影响**其它条（已经写进去的成功项留在库里） */
                    Err(e) => logs.push(format!(
                        "snip {src} shelf add SKIP id={id} name={name}：{e}"
                    )),
                }
            }
            /* 勾过、但库里已经没有（被删 / 改了 kind）的：记一行 —— QA 核 AC-11 靠它 */
            for id in &picks {
                if !pairs
                    .iter()
                    .any(|(i, k)| i == id && matches!(k, ShelfKind::Group | ShelfKind::Snap))
                {
                    logs.push(format!("snip {src} shelf skip stale pick id={id}"));
                }
            }
        }
    }
    if let Some(d) = LOG_DIR.get() {
        for line in &logs {
            log_runtime(d, line);
        }
    }
    /* 成员变了 → 复用既有通道让侧栏计数与已开着的分类视图刷新（AC-9；**不新增事件**）。
       形状与 `am_shelf_items_remove` 那条一致（`{ id, removed }`），这里 removed = 0 ——
       主窗 `App.tsx` 收到后走 `afterShelfChange(id)`（对账 + 刷侧栏 + 重载分类视图）。 */
    for id in changed {
        let _ = app.emit("shelf://changed", serde_json::json!({ "id": id, "removed": 0 }));
    }
}

/// 前端把底图解码完、画好第一帧之后调这个 —— 覆盖窗这时才真正显示。
///
/// 为什么要这一来一回：`snip` 窗建的时候是 `visible(false)`（见 `snip_begin`），
/// 早显示 200ms 就是一片黑（用户报的「先黑屏一下」）。窗口一直不显示更糟：
/// 用户按了 F1 像没反应。所以显示时机交给前端：图上屏了才 show。
/// 截图会话代次。每开始 / 取消一次就 +1。
///
/// 用来让"迟到的异步收尾"失效：`am_snip_ready` 里那条线程会睡 200ms 再淡入、
/// 再撤底图。如果这期间用户已经取消了（甚至又按了一次 F1 开了新的），
/// 旧的收尾线程会把**新**的那块底图撤掉 / 把新窗口设成半透明 —— 表现就是
/// "刚按 F1 画面一闪就没了"。所有跨线程收尾都先比一次代次。
static SNIP_GEN: AtomicU64 = AtomicU64::new(0);

/// 本次截图按 F1 的时刻（只给日志计时用，不参与任何判断）。
static SNIP_T0: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);

#[tauri::command]
async fn am_snip_ready(app: AppHandle) -> Result<(), String> {
    /* 0.2.4 起这里**不再负责揭幕**：揭幕由 `snip_begin` 里那条协调线程统一管
       （它还要兼顾"用户正在拖框就别揭"、"Esc 要能取消"）。这条命令留着是因为
       前端首帧就绪时仍会调一次，用来在日志里对时间。 */
    let _ = app;
    if let Some(d) = LOG_DIR.get() {
        log_runtime(d, "snip ready（前端首帧就绪，等协调线程交接）");
    }
    Ok(())
}

#[tauri::command]
async fn am_snip_cancel(app: AppHandle) -> Result<(), String> {
    snip_abort(&app);
    Ok(())
}

/// 整场取消（命令和原生层的 Esc/右键共用一份逻辑）。
fn snip_abort(app: &AppHandle) {
    /* 取消也算一次会话结束：协调线程必须立刻停手 */
    SNIP_GEN.fetch_add(1, Ordering::SeqCst);
    /* 会话结束：卸掉「真人按键」监视钩子（扔后台，不挡取消） */
    std::thread::spawn(keywatch::uninstall);
    let tmp = {
        let mut g = snip_slot().lock().unwrap_or_else(|e| e.into_inner());
        g.take().map(|s| s.tmp).unwrap_or_default()
    };
    /* 顺序：先撤原生底图 → 再把覆盖层藏起来（用户这一刻就回到桌面了）→
       最后才真关窗。关窗放到独立线程里：这条命令本身还在这个 webview 的 IPC 里跑，
       就地 close 会让 webview 在等响应的时候被拆掉（偶发卡死）。 */
    splash_close();
    if let Some(win) = app.get_webview_window("snip") {
        let _ = win.hide();
    }
    let app2 = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(80));
        if let Some(w) = app2.get_webview_window("snip") {
            let _ = w.close();
        }
        if !tmp.as_os_str().is_empty() {
            let _ = std::fs::remove_file(&tmp);
        }
        /* 焦点还给主窗：取消完还停在别处的话，用户得先点一下窗口才能继续用 */
        if let Some(m) = app2.get_webview_window("main") {
            let _ = m.set_focus();
        }
    });
}

/// 开一次截图。**没有 mode**：截图界面永远是同一个，交付（复制 / 保存 / 贴图）
/// 只能由用户在界面里显式触发 —— 见 `am_snip_finish` 的注释。
#[tauri::command]
async fn am_snip_start(app: AppHandle) -> Result<(), String> {
    snip_begin(app).await
}

/* ---------------- 系统级快捷键（F1 截图 / F3 贴图 / Alt+F3 组合 / Shift+F3 交替 / F2 主窗） ---------------- */

static HOTKEYS: OnceLock<Mutex<Vec<(String, String)>>> = OnceLock::new();

fn hotkey_slot() -> &'static Mutex<Vec<(String, String)>> {
    HOTKEYS.get_or_init(|| Mutex::new(Vec::new()))
}

/// 贴图是否被"一键隐起来"了（Alt+F3 的开关状态）
static PEEK_HIDDEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Alt+F3：把屏幕上所有贴图**整体**隐起来 / 放出来。
///
/// 为什么是"全局一键"而不是逐张：贴图常常是临时挡在文档上的，需要对一下底下的东西时
/// 一下全收走、看完再一下全放回 —— 逐张点太慢，而且中途忘了哪张没收。
fn toggle_peeks(app: &AppHandle) {
    let hide = !PEEK_HIDDEN.load(Ordering::SeqCst);
    let mut n = 0usize;
    for (l, w) in app.webview_windows() {
        /* 热备窗（藏着等复用的那扇）不参与"整体显示/隐藏"：
           它没有存档、也不该被用户看见，跟着 show 出来就是一张幽灵贴图。 */
        if !l.starts_with("peek") || peek_is_spare(&l) {
            continue;
        }
        let ok = if hide { w.hide().is_ok() } else { w.show().is_ok() };
        if ok {
            n += 1;
        }
    }
    PEEK_HIDDEN.store(hide, Ordering::SeqCst);
    if let Some(d) = LOG_DIR.get() {
        log_runtime(d, &format!("peek toggle hide={hide} n={n}"));
    }
}

/* ---------------- 贴图 + 灵感板：组合键（0.5.7） ----------------

   为什么单开两个动作而不是给 `peek_toggle` 加参数：系统热键表是
   `(accelerator, action)` 的扁平结构，一个键一个动作最省事；两套语义
   （一起开关 / 互斥交替）也没法用同一个状态位表达。

   两类窗口的 label 前缀：贴图 `peek-N`，灵感板 `board-N`（与 `close_aux_windows`
   同一口径）。这里刻意不复用 `close_aux_windows` 那个过滤器 —— 它只关心"退出时要关
   谁"，和开关语义无关，将来加第三类附属窗不该被顺手带进来。 */

/// 组合键（Alt+F3）记住的"整体是否被收起来了"。
///
/// 判据本身用窗口真实可见性（任一可见 = 想收起来），这个位只用来和
/// `toggle_peeks` 的 `PEEK_HIDDEN` 对齐 —— 两套键都只动贴图时，状态位必须是同一个值，
/// 否则先按 Alt+F3 收起、再按旧的 toggle 会走反方向（用户看到"按了没反应"）。
static PEEK_BOARD_HIDDEN: AtomicBool = AtomicBool::new(false);

/// 交替键（Shift+F3）的轮次。初值 false = 第一次按「贴图隐藏、灵感板显示」。
static PEEK_BOARD_SWAP: AtomicBool = AtomicBool::new(false);

/// 收集所有附属窗口，分成贴图 / 灵感板两组。
fn split_aux_windows(app: &AppHandle) -> (Vec<tauri::WebviewWindow>, Vec<tauri::WebviewWindow>) {
    let mut peeks = Vec::new();
    let mut boards = Vec::new();
    for (label, w) in app.webview_windows() {
        if label.starts_with("peek") {
            /* 热备窗不算"屏幕上的贴图"：组合键只该动真正贴着的那些 */
            if !peek_is_spare(&label) {
                peeks.push(w);
            }
        } else if label.starts_with("board") {
            boards.push(w);
        }
    }
    (peeks, boards)
}

fn any_visible(ws: &[tauri::WebviewWindow]) -> bool {
    ws.iter().any(|w| w.is_visible().unwrap_or(false))
}

fn set_visible(ws: &[tauri::WebviewWindow], show: bool) -> usize {
    let mut n = 0usize;
    for w in ws {
        let ok = if show { w.show().is_ok() } else { w.hide().is_ok() };
        if ok {
            n += 1;
        }
    }
    n
}

/// Alt+F3（默认）：贴图与灵感板**一起**显示 / 隐藏。
///
/// 判据"任一可见 → 全部隐藏；全部不可见 → 全部显示"而不是记状态位：
/// 用户可能单独关掉某块板、或刚按 F3 贴了新图，按真实可见性判断永远符合直觉。
fn toggle_peeks_with_boards(app: &AppHandle) {
    let (peeks, boards) = split_aux_windows(app);
    if peeks.is_empty() && boards.is_empty() {
        if let Some(d) = LOG_DIR.get() {
            log_runtime(d, "peek+board toggle: 没有贴图/灵感板窗口，忽略");
        }
        return;
    }
    let hide = any_visible(&peeks) || any_visible(&boards);
    let n = set_visible(&peeks, !hide) + set_visible(&boards, !hide);
    PEEK_BOARD_HIDDEN.store(hide, Ordering::SeqCst);
    /* 只有真动过贴图才改 PEEK_HIDDEN：纯灵感板的场景不该影响 F3 的旧语义 */
    if !peeks.is_empty() {
        PEEK_HIDDEN.store(hide, Ordering::SeqCst);
    }
    if let Some(d) = LOG_DIR.get() {
        log_runtime(
            d,
            &format!(
                "peek+board together hide={hide} peeks={} boards={} n={n}",
                peeks.len(),
                boards.len()
            ),
        );
    }
}

/// Shift+F3（默认）：贴图 ⇄ 灵感板**互斥**切换。
///
/// 轮次：第一次按「贴图隐藏、灵感板显示」，再按「灵感板隐藏、贴图显示」，循环。
/// 只有一类窗口时按可见性来回切（保证每次都真的有变化），两类都没有只写日志 ——
/// 让用户按了键却什么都没发生时，runtime.log 里至少能看见原因。
fn swap_peeks_boards(app: &AppHandle) {
    let (peeks, boards) = split_aux_windows(app);
    if peeks.is_empty() && boards.is_empty() {
        if let Some(d) = LOG_DIR.get() {
            log_runtime(d, "peek/board swap: 没有贴图/灵感板窗口，忽略");
        }
        return;
    }
    // 先翻轮次：旧值 false 的那一次 = 第一次按 = 灵感板显示
    let round = PEEK_BOARD_SWAP.fetch_xor(true, Ordering::SeqCst);
    let show_boards = !round;

    if !peeks.is_empty() && !boards.is_empty() {
        let n_peek = set_visible(&peeks, !show_boards);
        let n_board = set_visible(&boards, show_boards);
        PEEK_HIDDEN.store(show_boards, Ordering::SeqCst); // 贴图隐藏 == 灵感板显示
        if let Some(d) = LOG_DIR.get() {
            log_runtime(
                d,
                &format!(
                    "peek/board swap showBoards={show_boards} peeks={n_peek} boards={n_board}"
                ),
            );
        }
        return;
    }

    /* 只剩一类：对它整体 show/hide 交替。可见 → 收，不可见 → 放，
       不用轮次位判断，否则用户手动关过一块就又要多按一次才"有反应"。 */
    let (ws, is_peek) = if !peeks.is_empty() { (&peeks, true) } else { (&boards, false) };
    let hide = any_visible(ws);
    let n = set_visible(ws, !hide);
    if is_peek {
        PEEK_HIDDEN.store(hide, Ordering::SeqCst);
    }
    if let Some(d) = LOG_DIR.get() {
        log_runtime(
            d,
            &format!(
                "peek/board swap single {} hide={hide} n={n}",
                if is_peek { "peek" } else { "board" }
            ),
        );
    }
}

/* ---------------- F2：主界面开关 ----------------

   为什么是"开关"而不是"唤出"：主窗经常用完就收起来（托盘 / 最小化 / 被别的窗口
   压住），最顺手的是一个键把它收发自如 —— 正在前台用着就收，收着就叫回来。 */

/// 主窗是否真的在前台。`is_focused()` 在 Windows 上靠 WM_ACTIVATE 记账，
/// 被别的程序盖住时可能还没收到失焦消息，所以这里直接比 `GetForegroundWindow`。
#[cfg(target_os = "windows")]
fn main_in_foreground(win: &tauri::WebviewWindow) -> bool {
    extern "system" {
        fn GetForegroundWindow() -> isize;
        fn GetAncestor(hwnd: isize, flags: u32) -> isize;
    }
    const GA_ROOT: u32 = 2;
    let Ok(h) = win.hwnd() else {
        return win.is_focused().unwrap_or(false);
    };
    let hwnd = h.0 as isize;
    if hwnd == 0 {
        return win.is_focused().unwrap_or(false);
    }
    let fg = unsafe { GetForegroundWindow() };
    if fg == 0 {
        return false;
    }
    /* 焦点可能落在 WebView2 的子 HWND 上，取根窗口再比 */
    fg == hwnd || unsafe { GetAncestor(fg, GA_ROOT) == hwnd }
}

#[cfg(not(target_os = "windows"))]
fn main_in_foreground(win: &tauri::WebviewWindow) -> bool {
    win.is_focused().unwrap_or(false)
}

/// 把主窗拉到前台并**真的拿到焦点**。
///
/// Windows 的限制：不在前台的进程调 `SetForegroundWindow` 会被拒绝，只闪一下任务栏。
/// `show_main_window` 里的 `set_focus` 走的也是这条路，所以从隐藏状态叫回来时经常
/// "窗口上来了，焦点还在别的程序"。这里补两手：
///   ① `AttachThreadInput` 临时挂到当前前台线程的输入队列上，借它的前台权限；
///   ② 还不行就短暂置顶再取消 —— 置顶那一瞬不受前台限制，取消时窗口回到最上。
#[cfg(target_os = "windows")]
fn bring_to_front(win: &tauri::WebviewWindow) {
    extern "system" {
        fn GetForegroundWindow() -> isize;
        fn SetForegroundWindow(hwnd: isize) -> i32;
        fn SetWindowPos(hwnd: isize, after: isize, x: i32, y: i32, cx: i32, cy: i32, flags: u32)
            -> i32;
        fn GetWindowThreadProcessId(hwnd: isize, pid: *mut u32) -> u32;
        fn GetCurrentThreadId() -> u32;
        fn AttachThreadInput(attach: u32, to: u32, on: i32) -> i32;
    }
    const HWND_TOPMOST: isize = -1;
    const HWND_NOTOPMOST: isize = -2;
    const SWP_NOSIZE: u32 = 0x0001;
    const SWP_NOMOVE: u32 = 0x0002;
    const SWP_NOACTIVATE: u32 = 0x0010;
    let Ok(h) = win.hwnd() else { return };
    let hwnd = h.0 as isize;
    if hwnd == 0 {
        return;
    }
    unsafe {
        if GetForegroundWindow() == hwnd {
            return;
        }
        SetForegroundWindow(hwnd);
        if GetForegroundWindow() == hwnd {
            return;
        }
        let fg = GetForegroundWindow();
        if fg != 0 {
            let fg_thread = GetWindowThreadProcessId(fg, std::ptr::null_mut());
            let me = GetCurrentThreadId();
            if fg_thread != 0 && fg_thread != me && AttachThreadInput(me, fg_thread, 1) != 0 {
                SetForegroundWindow(hwnd);
                AttachThreadInput(me, fg_thread, 0);
            }
        }
        if GetForegroundWindow() == hwnd {
            return;
        }
        SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
        /* 这一发**不带** SWP_NOACTIVATE：取消置顶的同时把窗口激活到最上 */
        SetWindowPos(hwnd, HWND_NOTOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE);
        SetForegroundWindow(hwnd);
    }
}

#[cfg(not(target_os = "windows"))]
fn bring_to_front(win: &tauri::WebviewWindow) {
    let _ = win.set_focus();
}

/// F2：主界面开关。
/// 正在前台用着 → hide（和「关闭到托盘」同一条路，托盘图标能再点回来）；
/// 已隐藏 / 最小化 / 被别的窗口压住 → show + unminimize + 真前台。
fn toggle_main_window(app: &AppHandle) {
    let Some(win) = app.get_webview_window("main") else {
        return;
    };
    let visible = win.is_visible().unwrap_or(false);
    let minimized = win.is_minimized().unwrap_or(false);
    let focused = !minimized && main_in_foreground(&win);
    let hide = visible && focused;
    if hide {
        let _ = win.hide();
    } else {
        show_main_window(app);
        bring_to_front(&win);
    }
    if let Some(d) = LOG_DIR.get() {
        log_runtime(
            d,
            &format!(
                "main toggle visible={visible} minimized={minimized} focused={focused} -> {}",
                if hide { "hide" } else { "show" }
            ),
        );
    }
}

/// 新贴一张之前，先解除"整批隐藏"状态。
/// 场景（owner 2026-11-19）：用 Alt+F3 把贴图全收走了，接着按 F3 又贴一张新的。
/// 新窗照常出现（用户刚要求看到的），但旧的那批还藏着 —— 此时 `PEEK_HIDDEN` 仍是 true，
/// 下一次 Alt+F3 会走「隐藏」分支，用户按半天也唤不回旧的（看着就是"键坏了"）。
/// 所以贴新图 = 回到"全部可见"，把状态清掉；调用点拿到的是**创建新窗之前**的窗口集合。
fn release_peek_hide(app: &AppHandle) {
    if !PEEK_HIDDEN.swap(false, Ordering::SeqCst) {
        return;
    }
    for (l, w) in app.webview_windows() {
        if l.starts_with("peek") && !peek_is_spare(&l) {
            let _ = w.show();
        }
    }
}

/// 原生截图会话互斥（0.4.24）。
///
/// `snip_native::run` 的遮罩/选区/工具栏都是它自己建的原生窗口，结束才销毁。
/// 之前 native 会话**不进 `snip_slot`**，F1 快速连按就会并发起两个会话：
/// 取消其中一个只销毁它自己的窗口，**另一个的遮罩就留在屏幕上**；更糟的是
/// 先结束的会话会 `keywatch::uninstall`，把还活着的那个的键盘钩子一起卸掉 ——
/// 剩下的会话永远收不到 Esc，遮罩永远挂屏（runtime.log 里"有 fired 无
/// cancel/total"的孤儿会话就是这么来的，owner 2026-11-21 实测踩过）。
fn snip_native_busy() -> &'static AtomicBool {
    static B: AtomicBool = AtomicBool::new(false);
    &B
}

/// 会话线程结束时**无论如何**都要放开 `snip_native_busy`。
///
/// 为什么要有这个：原来是在线程末尾手动 `store(false)`，只要中途 panic、
/// 或者有一条 `?`/`return` 提前溜走，标志就永远停在 true —— 之后每次 F1 都回
/// 「上一次截图还没结束」，用户只能说"F1 坏了"。`Drop` 在 unwind 时也会执行，
/// 这样"忘记放开"这件事在类型层面就不成立了。
struct SnipBusyGuard;
impl Drop for SnipBusyGuard {
    fn drop(&mut self) {
        snip_native_busy().store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

/// 从注册表里挑出"这次按下的键"对应的动作。**纯函数，可单测。**
///
/// ★ 0.7.0 修的核心：**必须按 accelerator 语义比，不能按字符串比。**
/// 表里存的是前端写的原样字符串（`Ctrl+K`），而运行时分发拿到的是插件规范化之后的
/// `control+KeyK` —— `eq_ignore_ascii_case` 永远不相等，于是**所有带修饰键的热键
/// 全部失效**（Ctrl+K / Alt+F3 / Shift+F3），只有 `F1/F2/F3` 这种裸键能匹配。
/// 2026-12-12 真机日志：`hotkey control+KeyK -> 没有对应动作（表里没有）`。
///
/// 先走字符串快路径（裸键、用户写法恰好一致的常见情形），再退一步把两边都 parse
/// 成 `Shortcut` 比 —— 这样 `Ctrl+K` / `ctrl+k` / `Control+K` 都能对上同一个动作。
fn pick_hotkey_action(slot: &[(String, String)], accel: &str) -> Option<String> {
    let want = accel
        .parse::<tauri_plugin_global_shortcut::Shortcut>()
        .ok();
    slot.iter()
        .find(|(a, _)| {
            a.eq_ignore_ascii_case(accel)
                || match &want {
                    Some(w) => a
                        .parse::<tauri_plugin_global_shortcut::Shortcut>()
                        .map(|s| s == *w)
                        .unwrap_or(false),
                    None => false,
                }
        })
        .map(|(_, b)| b.clone())
}

/// F1 这一记热键该往哪走（AM-0016 · DEF-1）。**纯函数，可单测。**
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum SnipHotkeyRoute {
    /// 覆盖层会话还在跑 → 把 F1 **转发**给覆盖层（这一记属于"覆盖层内的 F1"）
    ForwardToOverlay,
    /// 没有覆盖层 → 这一记 F1 是"开始截图"
    BeginSession,
}

/// 判据只有一条：**覆盖层在不在**（`snip_native::alive()`）。
///
/// 为什么不能所有时候都转发 / 都起会话（DEF-1 的根因）：
/// `F1` 是 `RegisterHotKey` 注册的**全局热键**，Windows 会把按键从焦点窗口吞掉 ——
/// 覆盖层的 `wnd_proc` 永远收不到 `WM_KEYDOWN 0x70`（QA 自建窗口 oracle 证明：
/// register 模式 `WM_HOTKEY=1, WM_KEYDOWN=0`）。所以"覆盖层内再按 F1"这一记只能由
/// **热键这一侧**补投回覆盖层（`snip_native::forward_f1`），否则那条 `0x70` 分支真机不可达。
/// 覆盖层不在 = 非截图态 → 照旧 `snip_begin`（全局热键语义一字未改）。
///
/// 抽成纯函数是为了能单测：`dispatch_hotkey` 自己依赖 AppHandle 与真热键回调，跑不起来。
fn snip_hotkey_route(overlay_alive: bool) -> SnipHotkeyRoute {
    if overlay_alive {
        SnipHotkeyRoute::ForwardToOverlay
    } else {
        SnipHotkeyRoute::BeginSession
    }
}

fn dispatch_hotkey(app: &AppHandle, accel: &str) {
    if let Some(d) = LOG_DIR.get() {
        log_runtime(d, &format!("hotkey fired {accel}"));
    }
    let action = {
        let slot = hotkey_slot().lock().unwrap_or_else(|e| e.into_inner());
        pick_hotkey_action(&slot, accel)
    };
    let Some(action) = action else {
        if let Some(d) = LOG_DIR.get() {
            log_runtime(d, &format!("hotkey {accel} -> 没有对应动作（表里没有）"));
        }
        return;
    };
    let app = app.clone();
    // **必须 spawn**：快捷键回调在主线程上，而开窗口 / 弹对话框都要回主线程，直接做就是自死锁
    tauri::async_runtime::spawn(async move {
        let r = match action.as_str() {
            /* AM-0016 · DEF-1：覆盖层活着时**转发**这一记 F1（见 `snip_hotkey_route`）——
               不再去 `snip_begin` 撞 busy：那样做既拿不到面板，还每按一次 F1 往
               `runtime.log` 写一组 `snip start REJECT busy` + `hotkey snip FAIL` 噪声。 */
            "snip" => match snip_hotkey_route(snip_native::alive()) {
                SnipHotkeyRoute::ForwardToOverlay => {
                    let ok = snip_native::forward_f1();
                    if let Some(d) = LOG_DIR.get() {
                        log_runtime(d, &format!("hotkey snip -> overlay alive, forward F1 ok={ok}"));
                    }
                    Ok(())
                }
                SnipHotkeyRoute::BeginSession => snip_begin(app).await,
            },
            "clip_peek" => clip_peek_begin(app).await,
            "peek_toggle" => {
                toggle_peeks(&app);
                Ok(())
            }
            /* 0.5.7：Alt+F3 默认改成"贴图 + 灵感板一起开关"，
               Shift+F3 是两者的互斥交替（见上面的两个函数）。 */
            "peek_board_together" => {
                toggle_peeks_with_boards(&app);
                Ok(())
            }
            "peek_board_swap" => {
                swap_peeks_boards(&app);
                Ok(())
            }
            "window_toggle" => {
                toggle_main_window(&app);
                Ok(())
            }
            /* Ctrl+K（默认）：全局命令面板。**不需要主窗在前台** —— 这正是它存在的理由。 */
            "palette" => palette_show(&app, true),
            _ => Ok(()),
        };
        if let Err(e) = r {
            if let Some(d) = LOG_DIR.get() {
                log_runtime(d, &format!("hotkey {action} FAIL {e}"));
            }
        }
    });
}

/// 注册串行化。前端一次启动会调两遍（StrictMode 双跑），两个命令交错执行时
/// 会出现「A unregister → B unregister → A register ok → B register 被自己占掉」，
/// 于是表被清空、按 F1 变成 `没有对应动作`（2026-11-17 实测日志里就是这个）。
/// 用原子标志而不是 Mutex：**不能持 std 锁跨 await**，而这条命令必须留在 async 里跑
/// （同步命令会占住 IPC 线程，热键注册就收不到消息了 —— 实测过，见 WORKLOG）。
static REG_BUSY: AtomicBool = AtomicBool::new(false);

/// 设置面板改键后调这个：先全注销再按新表注册。返回注册失败的 accelerators。
#[tauri::command]
async fn am_hotkeys_set(app: AppHandle, list: Vec<(String, String)>) -> Result<Vec<String>, String> {
    while REG_BUSY.swap(true, Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(4));
    }
    let out = register_hotkeys(&app, list);
    REG_BUSY.store(false, Ordering::SeqCst);
    out
}

fn register_hotkeys(app: &AppHandle, list: Vec<(String, String)>) -> Result<Vec<String>, String> {
    use tauri_plugin_global_shortcut::GlobalShortcutExt;
    // 幂等：表没变就别折腾。反复 unregister/register 在 Windows 上会偶发
    // "刚注销的键还被认为占用"，直接把 F1 弄成永久失效。
    let mut want: Vec<(String, String)> = list
        .iter()
        .map(|(a, b)| (a.trim().to_string(), b.clone()))
        .filter(|(a, _)| !a.is_empty())
        .collect();
    /* F2 = 主界面开关，**固定键**：设置面板只改截图 / 贴图 / 组合 / 交替 / 命令面板
       这几个（0.7.0 加了 palette），所以在这里补进表。
       它和 F1/F3 共用同一套注册 / 分发（`dispatch_hotkey`），注销也一起走。
       用户如果已经把某个动作手动指到 F2，则以用户的为准，不抢。 */
    if !want.iter().any(|(a, _)| a.eq_ignore_ascii_case("F2")) {
        want.push(("F2".to_string(), "window_toggle".to_string()));
    }
    {
        let cur = hotkey_slot().lock().unwrap_or_else(|e| e.into_inner());
        if !cur.is_empty() && *cur == want {
            return Ok(Vec::new());
        }
    }
    let gs = app.global_shortcut();
    let _ = gs.unregister_all();

    let mut ok_list: Vec<(String, String)> = Vec::new();
    let mut failed: Vec<String> = Vec::new();
    for (a, action) in want {
        match a.parse::<tauri_plugin_global_shortcut::Shortcut>() {
            Ok(sc) => match gs.register(sc) {
                Ok(_) => ok_list.push((a, action)),
                Err(_) => failed.push(a),
            },
            Err(_) => failed.push(a),
        }
    }
    if let Some(d) = LOG_DIR.get() {
        let ok: Vec<String> = ok_list.iter().map(|(a, act)| format!("{a}={act}")).collect();
        log_runtime(d, &format!("hotkeys ok=[{}] failed=[{}]", ok.join(", "), failed.join(", ")));
    }
    *hotkey_slot().lock().unwrap_or_else(|e| e.into_inner()) = ok_list;
    Ok(failed)
}

/* ---------------- peekfile:// 协议 ---------------- */

fn serve_media(req_path: &str) -> Response<Vec<u8>> {
    let token = req_path.trim_start_matches('/');
    let path = {
        let mut g = media_map().lock().unwrap_or_else(|e| e.into_inner());
        g.tick += 1;
        let now = g.tick;
        /* 读一次就刷新 LRU 时间：正在屏幕上显示的贴图不能被后来的请求挤掉 */
        g.map.get_mut(token).map(|e| {
            e.used = now;
            e.path.clone()
        })
    };
    let Some(path) = path else { return not_found() };
    match std::fs::read(&path) {
        Ok(bytes) => Response::builder()
            .status(200)
            .header(header::CONTENT_TYPE, mime_of(&path))
            .header(header::CACHE_CONTROL, "no-store")
            .body(bytes)
            .unwrap(),
        Err(_) => not_found(),
    }
}

/* ---------------- 单实例守卫 ----------------

   **为什么必须有**：0.1.21 及以前没有这道闸。二次启动会起第二个进程，两个进程各自
   `App::open` 同一个 `index.db` / `libs\lib-*.db`。SQLite 的 WAL + `busy_timeout` 能扛住
   单点写竞争，但**两边同时跑扫描 / 重算 `dirs.cnt_all`** 时会互相覆盖 —— 表现是"扫完
   侧栏计数忽多忽少"，查起来像索引坏了。用户场景很普通：双击两次图标、或点完没反应再点一次。

   做法：命名互斥体（`Local\` = 每个登录会话一把，不跨用户串味）。已存在 → 把那个主窗
   拉到前台，本进程直接退出；找不到窗（崩在启动早期）→ 弹一句人话。

   0.4.2 起同一套机制**多担一件事**：双击 `.L/.S/.P/.F-AssetManager` 时 Windows 会按文件
   关联再起一个进程并传 `--open "<文件>"`。这个进程把路径写进请求文件 + `SetEvent`，
   首实例收到后 emit `am://open-file` 交给前端（细节见 `single_instance.rs`）。

   为什么不用 `tauri-plugin-single-instance`：它要多引一个 crate（本地 registry 没有缓存，
   得联网拉），而这里要的只是「别起第二个」+「递个路径」。十几个 syscall，零依赖。 */

/// 把已经在跑的那个主窗拉到前台。返回 false 表示没找到窗。
///
/// **0.7.0 起不再弹「已经在运行」的对话框**（owner 2026-12-11：再点一次 exe 就该
/// 直接看到主界面）。原来的实现有两处硬伤，叠在一起就是那张弹窗：
/// ① 只认 `IsWindowVisible` —— 用户把主窗收进托盘（`hide()`）后，窗口还在、标题还在，
///    但不可见 → 枚举不到 → 走"找不到窗"分支；
/// ② 只找一次。首实例刚启动、窗口还没建出来时，第二个进程正好在这一瞬间枚举，
///    也是空手而归。
/// 现在：**不看可见性**（隐藏/最小化都算找到），并且**重试 ~2.5 秒**（50ms × 50）。
/// 首实例那边同时收到了 `SetEvent`（`claim` 里发的），会自己 `show + focus`；
/// 这里只是"保险丝"，两条路谁先到都不冲突。真的等满 2.5 秒还没有窗，就静默退出并记日志 ——
/// 弹一个只有"确定"的框对用户没有任何帮助。
#[cfg(windows)]
fn focus_running_window() -> bool {
    type Hwnd = isize;
    extern "system" {
        fn EnumWindows(cb: extern "system" fn(Hwnd, isize) -> i32, l: isize) -> i32;
        fn GetWindowTextW(h: Hwnd, buf: *mut u16, max: i32) -> i32;
        /* 和 `snip_native.rs` 那条保持同一签名（isize）—— 两处声明不一致会报
           `redeclared with a different signature`。 */
        fn GetWindowLongW(h: Hwnd, idx: i32) -> isize;
        fn ShowWindow(h: Hwnd, cmd: i32) -> i32;
        fn SetForegroundWindow(h: Hwnd) -> i32;
    }
    /// 一次枚举的落点：`(hwnd, 是否是工具窗)`。工具窗（启动页 / 板窗）排后面。
    type Hit = (Hwnd, bool);
    extern "system" fn pick(hwnd: Hwnd, lparam: isize) -> i32 {
        unsafe {
            let mut buf = [0u16; 256];
            let n = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
            if n <= 0 {
                return 1;
            }
            // 主窗标题是「AssetManager — <当前目录>」；贴图窗没有标题，板窗是「灵感板…」，
            // 所以按前缀认主窗是安全的
            let title = String::from_utf16_lossy(&buf[..n as usize]);
            if !title.starts_with("AssetManager") {
                return 1;
            }
            const GWL_EXSTYLE: i32 = -20;
            const WS_EX_TOOLWINDOW: isize = 0x0000_0080;
            let tool = GetWindowLongW(hwnd, GWL_EXSTYLE) & WS_EX_TOOLWINDOW != 0;
            let out = lparam as *mut Hit;
            /* 非工具窗（真主窗）优先：先到的工具窗不覆盖它，真主窗到了才覆盖工具窗 */
            if (*out).0 == 0 || ((*out).1 && !tool) {
                *out = (hwnd, tool);
            }
            if !tool {
                return 0; // 真主窗：找到即停止枚举
            }
            1
        }
    }
    const SW_SHOW: i32 = 5;
    const SW_RESTORE: i32 = 9;
    for attempt in 0..50 {
        let mut hit: Hit = (0, true);
        unsafe {
            EnumWindows(pick, &mut hit as *mut Hit as isize);
        }
        if hit.0 != 0 {
            unsafe {
                /* 先 SW_SHOW：收进托盘的窗口是 `hide()` 掉的，`SW_RESTORE` 对"隐藏"的
                   窗口虽然也会显示，但先显式 SHOW 一次在真机上更稳（有些 shell 扩展
                   会把隐藏窗的 restore 吞掉）。再 SW_RESTORE 处理最小化。 */
                ShowWindow(hit.0, SW_SHOW);
                ShowWindow(hit.0, SW_RESTORE);
                SetForegroundWindow(hit.0);
            }
            if let Some(d) = LOG_DIR.get() {
                log_runtime(d, &format!("second instance -> focus hwnd={} attempt={attempt}", hit.0));
            }
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    if let Some(d) = LOG_DIR.get() {
        log_runtime(d, "second instance -> 2.5s 内没找到主窗（首实例可能还在启动），静默退出");
    }
    false
}

#[cfg(not(windows))]
fn focus_running_window() -> bool {
    false
}

/* ---------------- 启动编排：启动页 + 两段增量扫描 ----------------
   用户要求（2026-11-22）：先显示启动页 → **当前库**的启动增量扫描完成 → 开主界面
   → 启动页关闭 → 其余库继续在后台扫，进度走既有的 `scan://progress`。
   没有库 / 首次启动不扫，直接进主界面；「启动时最小化」下不建也不显示启动页。 */

/// 启动页最短显示时长（从窗口真正 show 出来算）。
///
/// **1500ms**：owner 2026-12-11 定案（「启动页 1.5 秒最短显示还是一样保持不变」）。
/// 中途试过 600ms + "等到前端首帧或 1200ms 上限"那一套，被 owner 推翻 —— 现在就是
/// 一条简单的下限，没有第二个条件。
///
/// **这 1.5 秒不是"等扫描"**：增量扫描只要 1–6ms（`splash done … 1ms`），
/// 这段纯粹是给用户看的一段过场。
const SPLASH_MIN_SHOW: Duration = Duration::from_millis(1500);
/// 启动已经慢到把 `SPLASH_MIN_SHOW` 盖过去多少，才值得往日志里记一行。
///
/// 只在"启动本来就慢"（下限根本不是决定因素）时记：正常启动睡满就走，一行都不写 ——
/// 否则每次开机都往 `runtime.log` 里加一条噪音。
const SPLASH_SLOW_MARGIN: Duration = Duration::from_millis(300);
/// 前端 `finished` 后淡出 120ms，这里留余量再关窗
const SPLASH_CLOSE_DELAY: Duration = Duration::from_millis(400);
/// 每个库每轮增量扫描的目录配额（与原启动增量扫描一致）
const STARTUP_SCAN_LIMIT: i64 = 4000;
/// 主界面出来后最多再补扫几个库（用户要求「其余素材库最多 2 个」）：
/// 启动不该变成一次全库巡检，剩下的库留给后续启动或用户手动扫描。
const STARTUP_REST_MAX: usize = 2;

/// 建启动页窗口并立刻 show。尺寸/样式照 FontManager 2.1.7（1120×760）。
///
/// 建不出来**不能**让启动失败：启动页只是体验增强，主界面由编排线程/兜底闸门亮出来。
fn build_splash(app: &AppHandle, cdp: bool) -> Result<(), String> {
    let mut b = tauri::WebviewWindowBuilder::new(
        app,
        "splash",
        tauri::WebviewUrl::App("splash.html".into()),
    )
    .title("AssetManager")
    .inner_size(1120.0, 760.0)
    .resizable(false)
    .maximizable(false)
    .minimizable(false)
    .decorations(false)
    .transparent(true)
    .shadow(false)
    .center()
    .always_on_top(true)
    .skip_taskbar(true)
    .disable_drag_drop_handler()
    .visible(false);
    // 与主窗完全一致：CDP 调试是自动化验收的入口，启动页也必须能被检查
    if cdp {
        b = b.additional_browser_args(CDP_ARGS);
    }
    // 0.5.7：和主窗用同一个 WebView2 用户数据目录（否则会分裂出第二个 profile）
    if let Some(d) = webview_data_dir() {
        b = b.data_directory(d);
    }
    log_runtime_opt("splash build begin");
    let w = b.build().map_err(|e| e.to_string())?;
    log_runtime_opt("splash build ok");
    w.show().map_err(|e| e.to_string())?;
    let _ = w.set_focus();
    splash_update(|s| s.shown_at = Some(std::time::Instant::now()));
    Ok(())
}

/// 显示主窗（只做一次）。`tag` 会原样写进 runtime.log，
/// 验收脚本靠 `splash main shown` 这个标记判断交接完成。
fn show_main_once(app: &AppHandle, log_dir: &Path, tag: &str) {
    let Some(w) = app.get_webview_window("main") else {
        log_runtime(log_dir, &format!("{tag} (main window missing)"));
        return;
    };
    if MAIN_SHOWN.swap(true, Ordering::SeqCst) {
        log_runtime(log_dir, &format!("{tag} (already)"));
        return;
    }
    let _ = w.show();
    let _ = w.set_focus();
    log_runtime(log_dir, tag);
}

/// 补足启动页最短显示（从窗口 show 那一刻算；窗口没建出来就直接返回）。
///
/// 就是一条下限：不足 `SPLASH_MIN_SHOW` 就睡差额，够了立刻走。**没有第二个条件** ——
/// owner 2026-12-11 明确要 1.5 秒保持不变，所以"等前端首帧 / 1200ms 上限"那套已撤掉。
fn wait_splash_min() {
    let Some(t) = splash_lock().shown_at else { return };
    let elapsed = t.elapsed();
    if elapsed < SPLASH_MIN_SHOW {
        std::thread::sleep(SPLASH_MIN_SHOW - elapsed);
    } else if elapsed >= SPLASH_MIN_SHOW + SPLASH_SLOW_MARGIN {
        /* 走到这里说明"启动本来就慢"（扫描+建窗已经超过 1.5s），下限根本没起作用。
           这一行是留给"启动慢在哪"的现场：正常启动不会打印，不会变成每次开机的噪音。 */
        log_runtime_opt(&format!(
            "splash slow: elapsed={elapsed:?}（已超过 {SPLASH_MIN_SHOW:?} 下限）"
        ));
    }
}

/// 启动编排线程的主体：见上方块注释。
fn startup_scan_and_splash(app: AppHandle, data: PathBuf, start_hidden: bool, log_dir: PathBuf) {
    let t0 = std::time::Instant::now();
    /* 启动页没建出来（WebView2 失败 / 启动时最小化）时，不能把主界面压到扫描之后：
       用户要的是「看到进度」，不是「多等一屏」。 */
    if !start_hidden && app.get_webview_window("splash").is_none() {
        show_main_once(&app, &log_dir, "startup: no splash, main shown early");
    }

    let mut a = match open_app(&data) {
        Ok(a) => a,
        Err(e) => {
            log_runtime(&log_dir, &format!("splash done lib=(none) open_app failed: {e}"));
            splash_update(|s| s.finished = true);
            if !start_hidden {
                show_main_once(&app, &log_dir, "splash main shown");
            }
            return;
        }
    };
    let cancel = AtomicBool::new(false);
    let cur = a.current_lib_id();
    /* 当前库在 splash 阶段已经扫过，这里必须排除，否则同一个库扫两遍。
       按 **id + 根路径** 双口径排：只比 id 不够 —— 同一个根被登记成两行
       （移除后又加回来、旧构建同目录另一份注册）时 id 不同但根相同，
       扫它等于把刚扫完的当前库原样再走一遍。顺带把 rest 之间同根的也去重。 */
    let cur_root = cur
        .and_then(|id| a.libs.iter().find(|l| l.id == id))
        .map(|l| l.root.clone());
    let mut seen_roots: Vec<String> = cur_root.into_iter().collect();
    let mut rest_ids: Vec<i64> = Vec::new();
    for l in &a.libs {
        if Some(l.id) == cur || seen_roots.iter().any(|r| same_path(r, &l.root)) {
            continue;
        }
        seen_roots.push(l.root.clone());
        rest_ids.push(l.id);
    }
    // 最多补扫 2 个：启动只做「当前库 + 少量其余库」，不是全库巡检
    rest_ids.truncate(STARTUP_REST_MAX);
    splash_update(|s| s.rest = rest_ids.len() as i64);

    if let Some(id) = cur {
        let label = a.lib_label(id).unwrap_or_else(|| format!("#{id}"));
        let root = a
            .libs
            .iter()
            .find(|l| l.id == id)
            .map(|l| l.root.clone())
            .unwrap_or_default();
        log_runtime(&log_dir, &format!("splash scan lib={label} root={root}"));
        splash_update(|s| {
            s.lib = label.clone();
            s.done = 0;
            s.total = 0;
            s.files = 0;
        });
        let h = app.clone();
        let lib_for_cb = label.clone();
        match a.incremental_one(id, &cancel, STARTUP_SCAN_LIMIT, |checked, planned, p| {
            splash_update(|s| {
                s.lib = lib_for_cb.clone();
                s.done = checked;
                s.total = planned;
                s.files = p.files;
            });
            let _ = h.emit("scan://progress", p);
        }) {
            Ok(s) => {
                log_runtime(
                    &log_dir,
                    &format!(
                        "splash done lib={label} dirs={} files={} removed={} {}ms",
                        s.dirs, s.files, s.removed_dirs, s.elapsed_ms
                    ),
                );
                if s.dirs + s.removed_dirs > 0 {
                    let _ = app.emit("fs://changed", Vec::<String>::new());
                }
            }
            Err(e) => log_runtime(&log_dir, &format!("splash done lib={label} error={e}")),
        }
    } else {
        log_runtime(&log_dir, "splash done lib=(none)");
    }

    /* 交接：当前库扫完 + 启动页显示满 1500ms → 主界面。
       启动页先置 finished 让前端开始淡出，主窗随后 show（两者重叠 120ms，
       不会出现「中间一帧两个都黑」）。 */
    if !start_hidden {
        wait_splash_min();
        splash_update(|s| s.finished = true);
        show_main_once(&app, &log_dir, "splash main shown");
        std::thread::sleep(SPLASH_CLOSE_DELAY);
        if let Some(w) = app.get_webview_window("splash") {
            /* 先 hide 再 close：close 万一被系统拒绝，一个 always_on_top 的启动页
               会一直盖在主界面上（比"没关掉"严重得多）。 */
            let _ = w.hide();
            let _ = w.close();
        }
    } else {
        splash_update(|s| s.finished = true);
    }
    log_runtime(
        &log_dir,
        &format!("startup: main gate done {}ms", t0.elapsed().as_millis()),
    );

    /* 其余库照扫：一波 `scan://progress` 驱动主界面底部进度条，
       全部结束发一次 `scan://done`（前端会清进度条并刷新）。 */
    if !rest_ids.is_empty() {
        let t_rest = std::time::Instant::now();
        let mut total = ScanStats::default();
        let mut n = 0usize;
        for rid in rest_ids {
            if cancel.load(Ordering::SeqCst) {
                break;
            }
            let label = a.lib_label(rid).unwrap_or_else(|| format!("#{rid}"));
            log_runtime(&log_dir, &format!("startup rest scan lib={label}"));
            let h = app.clone();
            let lib_for_cb = label.clone();
            match a.incremental_one(rid, &cancel, STARTUP_SCAN_LIMIT, |checked, planned, p| {
                splash_update(|s| {
                    s.lib = lib_for_cb.clone();
                    s.done = checked;
                    s.total = planned;
                    s.files = p.files;
                });
                let _ = h.emit("scan://progress", p);
            }) {
                Ok(s) => {
                    total.dirs += s.dirs;
                    total.files += s.files;
                    total.removed_dirs += s.removed_dirs;
                    total.errors += s.errors;
                    n += 1;
                }
                Err(e) => {
                    log_runtime(&log_dir, &format!("startup rest scan lib={label} error={e}"));
                }
            }
        }
        total.elapsed_ms = t_rest.elapsed().as_millis();
        let changed = total.dirs + total.removed_dirs;
        log_runtime(&log_dir, &format!("startup rest done libs={n}"));
        let _ = app.emit(
            "scan://done",
            ScanDone {
                ok: true,
                message: format!(
                    "其余库已完成：{} 个库 · {} 个目录有变化 · {} 个文件",
                    n, changed, total.files
                ),
                stats: total,
            },
        );
        if changed > 0 {
            let _ = app.emit("fs://changed", Vec::<String>::new());
        }
    }

    /* 顺手补一批主色板（原启动线程的逻辑，保留）：0.8.0 的色板只写进了预览那条
       路径，老库里 65k 张图的 palette 全是 NULL。每次启动补 1500 张
       （读已缓存的 256 档缩略图，1–3ms/张），几十次启动就补齐，也不占用户时间。 */
    if let Ok((done, _left)) = a.fill_palette(1500) {
        if done > 0 {
            let _ = app.emit("fs://changed", Vec::<String>::new());
        }
    }

    /* 兜底闸门由 setup 里的 `spawn_splash_watchdog` 单独开线程：
       它可能比这里先醒（扫描大库），也可能永远不醒（正常路径）。 */
}

/// 兜底：20 秒后主界面还没亮（前端挂了 / 扫描卡住）就强制显示并关掉启动页。
fn spawn_splash_watchdog(app: AppHandle, log_dir: PathBuf, start_hidden: bool) {
    if start_hidden {
        return;
    }
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(20));
        if MAIN_SHOWN.load(Ordering::SeqCst) {
            return;
        }
        splash_update(|s| s.finished = true);
        show_main_once(&app, &log_dir, "startup watchdog: splash main shown");
        std::thread::sleep(SPLASH_CLOSE_DELAY);
        if let Some(w) = app.get_webview_window("splash") {
            let _ = w.hide();
            let _ = w.close();
        }
    });
}

/* ---------------- 别让 Windows 把我们当后台任务降频 ----------------

   用户原话（2026-12-08）：「有时候一段时间没有使用，他会启动速度变慢，贴图等都不是
   实时的，会等一下子」。这条和下面这三件 Windows 行为叠在一起：

   · **EcoQoS / 电源节流**（`PROCESS_POWER_THROTTLING`，Win10 1809+）：进程被判定为
     "后台"时，CPU 只跑在能效核 / 被降频调度。我们是常驻托盘的程序 —— 用户不碰它的
     那两个小时里，它 100% 是"后台"，于是等他回来点第一下时，扫描、读图、解码全在
     降频状态下跑，肉眼就是"迟钝一下"。
   · **计时器分辨率被忽略**（同一 API 的 `IGNORE_TIMER_RESOLUTION`）：被节流的进程
     `sleep`/`WaitForSingleObject` 会被时间片对齐到 ~15.6ms。启动编排里那些
     `sleep(600/900/1600ms)`、贴图复用的 `80ms` 兜底，都会平白多出十几毫秒。
   · **Task Manager 的「效率模式」**也是走这个接口，同一刀下去一并挡住。

   做法：显式声明「这两项我自己管，状态 = 关」。**这是官方支持且推荐的写法**
   （Chrome / OBS 这类常驻程序都这么干），不是 hack。两个注意点：
   1. 调用**可能失败**（老系统没有这个 API / 被策略禁止）—— 失败必须静默，
      绝不能因为"想快点"而让软件起不来；
   2. 只关"节流"，不碰 `SetPriorityClass`、不调 `timeBeginPeriod`：
      抢 CPU 优先级和抬高全系统计时器频率是**害别人**的做法，收益也远不如这条。 */
#[cfg(windows)]
fn disable_power_throttling() {
    #[repr(C)]
    struct PowerThrottlingState {
        version: u32,
        control_mask: u32,
        state_mask: u32,
    }
    const PROCESS_POWER_THROTTLING_CURRENT_VERSION: u32 = 1;
    /// 降频调度
    const PROCESS_POWER_THROTTLING_EXECUTION_SPEED: u32 = 0x1;
    /// 忽略计时器分辨率
    const PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION: u32 = 0x4;
    const PROCESS_INFORMATION_CLASS_POWER_THROTTLING: i32 = 4;

    extern "system" {
        fn GetCurrentProcess() -> *mut std::ffi::c_void;
        fn SetProcessInformation(
            process: *mut std::ffi::c_void,
            class: i32,
            info: *mut std::ffi::c_void,
            size: u32,
        ) -> i32;
    }
    let mut st = PowerThrottlingState {
        version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        // 这两项由我们接管 …
        control_mask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED
            | PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
        // … 状态都是「关」（= 不要降频、不要忽略计时器分辨率）
        state_mask: 0,
    };
    let ok = unsafe {
        SetProcessInformation(
            GetCurrentProcess(),
            PROCESS_INFORMATION_CLASS_POWER_THROTTLING,
            &mut st as *mut _ as *mut std::ffi::c_void,
            std::mem::size_of::<PowerThrottlingState>() as u32,
        )
    } != 0;
    if ok {
        return;
    }
    /* **回退：只关降频**。`IGNORE_TIMER_RESOLUTION`(0x4) 是 Win11 才有的位；Win10
       1809–21H2 把它放进 `ControlMask` 会让整条调用返回 `ERROR_INVALID_PARAMETER`(87) ——
       如果就此 `let _ =` 吞掉，连"关降频"那半个收益也一起没了，而且现场看不出任何异常
       （用户只会继续觉得"闲置回来第一下很迟钝"）。所以失败后去掉这一位再试一次：
       能关多少关多少，比全废强。 */
    let mut only_speed = PowerThrottlingState {
        version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        control_mask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
        state_mask: 0,
    };
    unsafe {
        let _ = SetProcessInformation(
            GetCurrentProcess(),
            PROCESS_INFORMATION_CLASS_POWER_THROTTLING,
            &mut only_speed as *mut _ as *mut std::ffi::c_void,
            std::mem::size_of::<PowerThrottlingState>() as u32,
        );
    }
}

#[cfg(not(windows))]
fn disable_power_throttling() {}

fn main() {
    /* 路线 C（安装器 / 卸载器界面，0.5.4）：**必须在单实例 claim 之前**。
       setup 模式是 NSIS 拉起的**另一个进程**，它不该抢主程序的互斥体，也不该被
       "已经有一个实例在跑"挡回去（安装时那个实例恰恰要被关掉）。
       `generate_context!()` 只在这里取一次：它把所有前端资源 include 进二进制，
       写两次会让 dist 被 include 两遍。 */
    let context = tauri::generate_context!();
    if setup_ui::dispatch() {
        setup_ui::run_window(context);
        return;
    }

    /* 单实例：必须在 `tauri::Builder` 之前 —— Builder 一跑就会 open 索引。
       命令行里可能带着要打开的导出文件（双击文件 = Windows 给个 `--open "<路径>"`）。 */
    let initial_file = single_instance::argv_file();
    if !single_instance::claim(initial_file.as_deref()) {
        #[cfg(windows)]
        {
            focus_running_window();
        }
        return;
    }
    /* 越早越好：必须在下面所有建窗 / 扫描 / 线程起来之前就摘掉节流，
       否则第一次冷启动照样吃亏。放在单实例 claim 之后是为了不干扰
       "第二个实例直接退出"那条路径（它什么都不干）。 */
    disable_power_throttling();
    tauri::Builder::default()
        .manage(WatchState(Mutex::new(None)))
        .plugin(
            tauri_plugin_global_shortcut::Builder::new()
                .with_handler(|app, shortcut, event| {
                    if event.state() == tauri_plugin_global_shortcut::ShortcutState::Pressed {
                        dispatch_hotkey(app, &shortcut.to_string());
                    }
                })
                .build(),
        )
        /* 开机自启（写 HKCU\...\Run）。参数为空：不需要额外的启动参数，
           正常启动就是正常启动 —— 要不要最小化由 `ui-prefs.json` 决定，不靠命令行。 */
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            None::<Vec<&str>>,
        ))
        .setup(move |app| {
            /* 数据目录（0.5.7）：默认跟着程序走 —— `<exe 同级>\data`；写不进去才回退
               `%LOCALAPPDATA%\AssetManager`（见 `am_core::default_data_dir`）。
               仍然可配置：`data\data-root.json` 记着自定义位置；自定义目录不可用
               （盘拔了）时 resolve 会回退默认目录，不让软件打不开。 */
            let default_dir = am_core::default_data_dir();
            /* 运行日志：这个 exe 没有 stdout，出问题只能靠它（见 log_runtime 的注释）。
               panic hook 只记「哪一行 panic 了」，不吞掉 panic —— 该崩还是崩，
               但我们事后能知道崩在哪。**必须早于迁移**：迁移本身也要留痕。 */
            let _ = LOG_DIR.set(default_dir.clone());

            /* 一次性迁移（0.5.7）：老版本的数据在 `%LOCALAPPDATA%\com.assetmanager.desktop`
               （Tauri 的 app_local_data_dir）和更早的 `%LOCALAPPDATA%\AssetManager`。
               新目录里没有数据就**复制**过来（不删旧数据、幂等、失败不挡启动）。
               判据和 core 内部一致：`index.db` 或 `data-root.json` 任一存在就算"有了"。 */
            let has_data = default_dir.join("index.db").exists()
                || default_dir.join("data-root.json").exists();
            if !has_data {
                log_runtime(
                    &default_dir,
                    &format!("migrate start: new={} 老位置={:?}", default_dir.display(), am_core::legacy_data_dirs()),
                );
            }
            match am_core::migrate_legacy_data(&default_dir) {
                Ok(Some(m)) => log_runtime(
                    &default_dir,
                    &format!(
                        "migrate done: from={} files={} bytes={}（旧数据仍在原处，未删除）",
                        m.from.display(),
                        m.files,
                        m.bytes
                    ),
                ),
                Ok(None) => {}
                Err(e) => log_runtime(&default_dir, &format!("migrate FAIL（不影响启动）：{e}")),
            }

            let data = am_core::dataroot::resolve(&default_dir);
            /* AM-0024：框选历史的持久化目录（`<data>/snip_mask_history.json`）。
               截图原生层拿不到 `AppState`，只能这样把路径交进去；幂等，设一次即可。 */
            snip_native::set_data_dir(data.clone());
            log_runtime(&default_dir, &format!("start v{} data={}", env!("CARGO_PKG_VERSION"), data.display()));

            /* 常驻键盘钩子（0.4.25）：主窗的 `Ctrl+C → 复制原文件` 要靠它分辨
               「真人按的」还是「外部程序注入的」—— 本机有程序会持续向前台窗口注入
               Ctrl+C（`core/src/keywatch.rs` 顶部有来龙去脉），owner 三轮报
               「我没按复制，它自己复制了」全是这个来源。
               后台装：建消息泵 + 等系统调度几十毫秒，不能挡开窗；装不上就走放行分支。 */
            {
                let dir = default_dir.clone();
                std::thread::spawn(move || {
                    let ok = keywatch::install_persistent();
                    log_runtime(
                        &dir,
                        &format!(
                            "keywatch persistent ok={ok} tid={} err={}",
                            keywatch::hook_tid(),
                            keywatch::last_error()
                        ),
                    );
                });
            }

            /* ---- 启动页（2026-11-22）----
               必须先于主窗建、并且在主窗可见之前就把首帧推上去：用户先看到的是
               启动页，不是主界面的空白骨架。窗口尺寸/样式照 FontManager 2.1.7。
               「启动时最小化」下**不建**（开机自启那一秒不该有窗口闪一下），
               两段扫描照跑。偏好直接按数据目录读（此时 AppState 还没 manage）。 */
            let cdp = std::env::var("AM_CDP").as_deref() == Ok("1");
            let boot_ui = read_ui_prefs_at(&data);
            if !boot_ui.start_minimized {
                match build_splash(app.handle(), cdp) {
                    Ok(()) => log_runtime(&default_dir, "splash show size=1120x760"),
                    Err(e) => log_runtime(&default_dir, &format!("splash build FAIL: {e}")),
                }
            } else {
                log_runtime(&default_dir, "splash skipped: start_minimized");
            }

            /* ---- 主窗口（0.4.13 起从 tauri.conf.json 搬到 Rust）----
               唯一目的是给 AM_CDP=1 一个开关：设了就给 WebView2 挂
               --remote-debugging-port=9222，供 CDP 真鼠标注入复现拖拽问题。
               不设则完全等同原来的配置窗口，发布行为不变。
               0.5.3 起**不可见**启动：等启动编排线程把当前库扫完再 show
               （「启动时最小化」则保持隐藏，由托盘唤起）。
               0.5.7 起 WebView2 的用户数据目录也收进安装目录（`data\webview`）：
               默认那个 `%LOCALAPPDATA%\<identifier>\EBWebView` 是 C 盘里最大的一块。
               带这个参数建窗失败就**不带重试一次** —— 目录被上次的 msedgewebview2
               占着时 first try 会失败，宁可退默认也不能白屏。 */
            let build_main = |webview_dir: Option<PathBuf>| {
                let mut b = tauri::WebviewWindowBuilder::new(
                    app,
                    "main",
                    tauri::WebviewUrl::App("index.html".into()),
                )
                .title("AssetManager")
                .inner_size(1280.0, 820.0)
                .min_inner_size(900.0, 600.0)
                .decorations(false)
                .transparent(true)
                .shadow(false)
                .center()
                .resizable(true)
                .visible(false);
                if cdp {
                    b = b.additional_browser_args(CDP_ARGS);
                }
                if let Some(d) = webview_dir {
                    b = b.data_directory(d);
                }
                b.build()
            };
            let mut webview_dir_used: Option<String> = None;
            log_runtime(&default_dir, "main build begin");
            let main_win = match webview_data_dir() {
                Some(d) => {
                    webview_dir_used = Some(d.display().to_string());
                    match build_main(Some(d.clone())) {
                        Ok(w) => Ok(w),
                        Err(e) => {
                            log_runtime(
                                &default_dir,
                                &format!("main window data_directory={} FAIL ({e})，回退默认", d.display()),
                            );
                            webview_dir_used = None;
                            build_main(None)
                        }
                    }
                }
                None => build_main(None),
            };
            if let Err(e) = main_win {
                log_runtime(&default_dir, &format!("main window build FAIL (cdp={cdp}): {e}"));
                return Err(Box::new(e));
            }
            log_runtime(
                &default_dir,
                &format!(
                    "main window webview={}",
                    webview_dir_used.as_deref().unwrap_or("默认(%LOCALAPPDATA%\\EBWebView)")
                ),
            );

            std::panic::set_hook(Box::new(|info| {
                let dir = LOG_DIR.get().cloned().unwrap_or_else(|| PathBuf::from("."));
                let loc = info
                    .location()
                    .map(|l| format!("{}:{}", l.file(), l.line()))
                    .unwrap_or_else(|| "?".into());
                let msg = info.payload().downcast_ref::<&str>().map(|s| s.to_string()).or_else(|| {
                    info.payload().downcast_ref::<String>().cloned()
                });
                log_runtime(&dir, &format!("PANIC at {loc}: {}", msg.unwrap_or_default()));
            }));
            /* ---- 旧数据归档（0.8）：**必须在打开 index.db 之前** ----
               owner 已定论这版是"全新软件、没有历史用户"，所以不做 0.7.x 的分类迁移：
               手上有旧表（`collections` / `snapshots` / `tags` …）就把整份旧数据
               **改名**成 `*.bak-<ts>`（一个字节都不删），然后建一份空的新库。
               幂等：跑过一次之后库里再没有旧表，第二次什么也不做。
               报告存进 `MIGRATE_REPORT`，设置页通过 `am_data_report` 读 ——
               用户最该看到的两件事是"旧数据被我挪到哪了"和"没删"。 */
            match am_core::migrate_guard::guard_data_dir(&data) {
                Ok(rep) if rep.did_archive() => {
                    log_runtime(
                        &default_dir,
                        &format!(
                            "旧数据已改名归档（未删除）：旧表={:?} 归档文件={:?}",
                            rep.legacy,
                            rep.archived
                                .iter()
                                .map(|p| p.display().to_string())
                                .collect::<Vec<_>>()
                        ),
                    );
                    let _ = MIGRATE_REPORT.set(rep);
                }
                Ok(_) => {
                    let _ = MIGRATE_REPORT.set(am_core::migrate_guard::MigrateReport::default());
                }
                Err(e) => {
                    /* 归档失败**不挡启动**：用户宁可看到"库是空的"，也不想软件打不开。
                       但必须留痕 —— 下次启动会再试一遍（幂等）。 */
                    log_runtime(&default_dir, &format!("旧数据归档 FAIL（不影响启动）：{e}"));
                    let _ = MIGRATE_REPORT.set(am_core::migrate_guard::MigrateReport::default());
                }
            }
            let st = open_app(&data).map_err(|e| format!("打开索引失败：{}", e))?;
            // 旧版 JPEG 缩略图清一遍（后台跑，别卡首屏；删不掉的留到下次）
            let store = thumb::ThumbStore::new(st.thumbs.root.clone());
            std::thread::spawn(move || {
                let (files, bytes) = thumb::purge_legacy(&store);
                if files > 0 {
                    eprintln!("清理旧 JPEG 缩略图：{} 个 / {:.1} MB", files, bytes as f64 / 1048576.0);
                }
            });
            let app_arc = Arc::new(Mutex::new(st));
            app.manage(AppState(app_arc.clone()));

            /* ---- 插件运行时（AM-0039）----
               ① 记下 AppHandle：插件的 stdout 读线程要靠它 emit / 建面板窗；
               ② 后台恢复上次启用的插件 —— 起 Python 进程 / 探解释器都要时间，
                  放主线程会把首屏拖慢（和下面「记住截图库」同一个理由）。 */
            plugins::set_app(app.handle().clone());
            /* AM-0045 M2：本地 API（读过 api.json；开着就起回环服务，关着不联网不监听） */
            api::init(app.handle().clone(), default_dir.clone(), app_arc.clone());
            {
                /* 恢复上次启用的插件：等 800ms 让主窗先画出来（起 Python 进程要几十到几百毫秒，
                   解释器探测还可能扫 PATH）；失败只进 plugin.log，不拦启动。 */
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(800));
                    plugins::start_enabled();
                });
            }

            /* ---- 双击导入的三块地基（0.4.2） ----
               ① 文件关联：每次都对齐（覆盖安装后 exe 路径变了，靠它自动修好）；
               ② 单实例转发：首实例起线程等「再点一次图标 / 双击文件」的信号；
               ③ 启动参数：软件关着时双击文件，Windows 把路径当 argv 给了我们。
               三件都不该阻断启动：写不进注册表也只是"双击不好使"，软件照样能用。 */
            {
                #[cfg(windows)]
                match file_assoc::ensure_associations() {
                    Ok(true) => log_runtime(&default_dir, "文件关联：已更新"),
                    Ok(false) => {}
                    Err(e) => log_runtime(&default_dir, &format!("文件关联失败（不影响使用）：{e}")),
                }
                single_instance::watch(app.handle().clone());
                if let Some(f) = initial_file.clone() {
                    single_instance::open_initial_file(app.handle().clone(), f);
                }
            }

            /* ---- 托盘 / 关闭到托盘 / 启动时最小化 / 界面缩放（0.3.30） ----
               这一块必须紧跟 `manage(AppState)`：`read_ui_prefs` 要靠 AppState 里的 data_dir。 */
            /* 「启动时最小化到托盘」是否真的成立：托盘没建成就不能把窗口藏起来 ——
               用户既看不到窗口也找不到托盘图标，只能去任务管理器杀进程。 */
            let start_hidden;
            {
                let h = app.handle().clone();
                let ui = read_ui_prefs(&h);
                let tray_ok = match build_tray(&h) {
                    Ok(()) => true,
                    Err(e) => {
                        log_runtime(&default_dir, &format!("tray build FAIL: {e}"));
                        false
                    }
                };
                /* 启动时缩放：`uiScale = None` 走自动档。放在窗口显示之前，
                   否则用户会看到"先是 100%，随后跳成 80%"那一下。 */
                if let Some(w) = app.get_webview_window("main") {
                    let _ = am_set_ui_scale(w.clone(), ui.ui_scale);
                }
                /* 启动时最小化：直接不显示主窗口（托盘里点一下再出来）。
                   窗口现在是 `visible(false)` 建的，这里 hide 只是兜底语义。 */
                start_hidden = ui.start_minimized && tray_ok;
                if start_hidden {
                    if let Some(w) = app.get_webview_window("main") {
                        let _ = w.hide();
                    }
                }
                /* 关闭窗口（0.5.7）—— **不弹任何对话框**：
                   · 开了「关闭到托盘」且托盘可用 → 直接收进托盘，不打扰；
                   · 否则（默认）→ 直接退出。
                   托盘没建成就不能把窗口藏起来（用户既看不到窗口也找不到托盘图标，
                   只能去任务管理器杀进程），所以那种情况一律退出。 */
                if let Some(w) = app.get_webview_window("main") {
                    let h2 = h.clone();
                    w.on_window_event(move |event| {
                        if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                            // 已经在退出（exit_app 决定的）：放行，别再做第二遍
                            if QUITTING.load(Ordering::SeqCst) {
                                return;
                            }
                            if tray_ok && read_ui_prefs(&h2).close_to_tray {
                                api.prevent_close();
                                if let Some(w) = h2.get_webview_window("main") {
                                    let _ = w.hide();
                                }
                                return;
                            }
                            // 先拦住这一下：exit_app 自己会把所有窗口收干净，
                            // 半路放行会让"最后一个窗口关闭"和显式退出抢时序。
                            api.prevent_close();
                            exit_app(&h2);
                        }
                    });
                }
            }

            /* 内置截图库：**启动就登记**。owner 2026-11-17 的原话是「要随时可以显示的」——
               它不能等用户截过一张图才出现在侧栏。放后台线程：目录里截图攒到几千张时
               扫描要几百毫秒，别去拖首屏。登记完发一次 fs://changed，侧栏自己会重读库列表。 */
            {
                let h = app.handle().clone();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(600));
                    remember_shot_dir(&h);
                    let _ = h.emit("fs://changed", Vec::<String>::new());

                    /* 应用回收站自动清理（0.5.7）：放在登记截图库**之后** ——
                       侧栏要立刻看到「截图」，清理几百个过期条目走系统回收站可能要几秒，
                       不能让它挡在首屏前面。只清 <数据目录>/trash 里的账本条目，
                       绝不碰素材库和 screenshots；days=0 时函数自己短路。
                       失败只写 runtime.log（清理失败不影响用软件）。 */
                    let days = read_ui_prefs(&h).trash_retention_days;
                    match am_core::trash::purge_older_than(&data_dir_of(&h), days) {
                        Ok(0) => {}
                        Ok(n) => {
                            if let Some(d) = LOG_DIR.get() {
                                log_runtime(
                                    d,
                                    &format!("trash retention: 清理 {n} 项（超过 {days} 天）"),
                                );
                            }
                        }
                        Err(e) => {
                            if let Some(d) = LOG_DIR.get() {
                                log_runtime(d, &format!("trash retention FAIL：{e}"));
                            }
                        }
                    }
                });
            }

            /* 启动编排（2026-11-22）：启动页 → 当前库增量扫描 → 主界面 → 其余库后台扫。
               替换原来的「sleep 2.5s 后全库增量」：用户明确要求当前库扫完就进主界面，
               不能等所有库。扫描细节、日志与交接全部在 `startup_scan_and_splash` 里。 */
            {
                let h = app.handle().clone();
                let d = data.clone();
                let logs = default_dir.clone();
                let hidden = start_hidden;
                std::thread::spawn(move || startup_scan_and_splash(h, d, hidden, logs));
            }
            spawn_splash_watchdog(app.handle().clone(), default_dir.clone(), start_hidden);

            /* 恢复上次没关的贴图（F3 贴的参考图、截图……）。
               等主窗先画出来再开：一上来糊十几扇窗，用户会以为软件出问题了。
               必须走 async runtime（建窗口不能在主线程上等自己）。 */
            let h = app.handle().clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(900));
                tauri::async_runtime::spawn(async move { restore_peeks(h).await });
            });
            /* 预热一扇空白贴图窗（0.5.13）：让"开机第一次贴图"也能瞬间出现。
               放在恢复贴图之后、再延后一点 —— 别和首屏抢主线程。 */
            {
                let h = app.handle().clone();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(1600));
                    tauri::async_runtime::spawn(async move { warm_peek(&h).await });
                });
            }
            /* 自测入口（只 debug）：`AM_AUTO_SNIP=1` 启动 4 秒后自动开一次截图。
               为什么要这个：F1 是系统级热键，被 Snipaste 之类用低级钩子的软件抢走后
               自动化脚本按不动（RegisterHotKey 成功但收不到 WM_HOTKEY），
               截图覆盖层就永远没法自动验证。**release 包里没有这段**。 */
            #[cfg(debug_assertions)]
            if std::env::var("AM_AUTO_SNIP").is_ok() {
                let h = app.handle().clone();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(4000));
                    tauri::async_runtime::spawn(async move {
                        let _ = snip_begin(h).await;
                    });
                });
            }
            /* 自测入口（只 debug）：`AM_AUTO_BOARD=<标签名>` 启动 4 秒后自动开一块灵感板。
               标签面板的右键菜单在自动化里很难点准（要先展开侧栏再找准行），
               所以给板窗口留一个直接入口。 */
            #[cfg(debug_assertions)]
            if let Ok(tag) = std::env::var("AM_AUTO_BOARD") {
                let h = app.handle().clone();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(4000));
                    tauri::async_runtime::spawn(async move {
                        // 走和菜单完全一样的那条命令（不另写一份逻辑）
                        let st = h.state::<AppState>();
                        let _ = am_board_open(h.clone(), st, tag, None).await;
                    });
                });
            }
            Ok(())
        })
        // 缩略图走自定义协议：字节永不经过 IPC（IPC 会序列化成 JSON 数组）。
        //
        // ⚠️ 必须用**异步**协议：WebView2 的 WebResourceRequested 回调跑在宿主 UI 线程
        // （Microsoft「Threading model for WebView2 apps」：All callbacks occur on that thread；
        //  wry 也是在该回调里同步调 handler）。同步注册 = 在 UI 线程上解码几十到几百毫秒，
        // 「不持锁」只解决了锁竞争，没解决线程。这里只把请求丢给 blocking 线程池，
        // 算完 `responder` 回包；锁仍是 0.3.2 的三段式（短锁取路径 → 不持锁解码 → 短锁回写）。
        // 贴图的原图（`peekfile://`，见 `media_url`）**同样必须异步**（2026-12-08）。
        //
        // 以前这里是同步注册：`serve_media` 里那句 `std::fs::read` 跑在 WebView2 的宿主
        // UI 线程上，而它读的是**整张原图**（贴图故意不走缩略图：要 1:1 的清晰度，
        // 长截图能到几十 MB）。三条可感知的后果叠在一起：
        //  ① 贴图窗要等图片 `onLoad` 才 `am_peek_ready` → **一次贴图 = 一次同步全量读盘**；
        //     闲置一段时间后文件缓存被系统回收，这一下就是冷盘读，几百毫秒起步，
        //     用户看到的就是「按了粘一下，图等一下子才出来」。
        //  ② 读盘期间整个事件循环被占着 —— 与此同时热键派发、窗口重绘、其他贴图的
        //     IPC 全排在后面，所以"等一下"往往不止影响这一张图。
        //  ③ 多张贴图同时还原（`restore_peeks`）时它们**串行**读，第 N 张要等前 N-1 张。
        // 异步化之后读取落在 blocking 线程池里，UI 线程只负责回包（和缩略图那条完全同构）。
        .register_asynchronous_uri_scheme_protocol("peekfile", |_ctx, req, responder| {
            let path = req.uri().path().to_string();
            tauri::async_runtime::spawn_blocking(move || {
                responder.respond(serve_media(&path));
            });
        })
        .register_asynchronous_uri_scheme_protocol("thumb", |ctx, req, responder| {
            let app = ctx.app_handle().clone();
            tauri::async_runtime::spawn_blocking(move || {
                responder.respond(serve_thumb(&app, &req));
            });
        })
        .invoke_handler(ipc_guard::wrap(tauri::generate_handler![
            splash_state,
            am_roots,
            /* AM-0017：外部删文件夹后，前端用它确认"选中的目录还在不在" */
            am_dir_node,
            am_set_rating,
            am_set_note,
            am_set_source,
            am_open_url,
            am_update_check,
            am_update_download,
            am_update_install,
            am_lib_count,
            am_builtin_roots,
            am_remove_lib,
            am_set_current_lib,
            am_children,
            am_list,
            am_total,
            /* AM-0015：内置默认自动标签（侧栏计数 + 详情推导） */
            am_auto_tags,
            am_auto_tags_for,
            am_scan,
            am_scan_start,
            am_scan_cancel,
            am_scan_busy,
            am_incremental,
            am_watch,
            am_drag_out,
            am_rebuild_index,
            am_export_userdata,
            am_pick_folder,
            am_open_recycle,
            am_trash_list,
            am_trash_media,
            /* 插件系统 M1（AM-0039）。全部只准主窗调 —— 见 ipc_guard.rs 的 MAIN_ONLY */
            am_plugins_list,
            am_plugin_set_enabled,
            am_plugin_pick_zip,
            am_plugin_install_zip,
            am_plugin_open_dir,
            am_plugin_open_one_dir,
            am_plugin_invoke,
            am_plugin_open_log,
            /* AM-0055：宿主交互绑定（双击查看 / 缩略图 / 热键），只准主窗调 */
            am_plugin_bindings,
            am_plugin_viewer_open,
            /* 插件中心面板 M3（AM-0042）。全部只准主窗调 —— 见 ipc_guard.rs 的 MAIN_ONLY */
            am_workshop_panel_status,
            am_workshop_panel_download,
            am_workshop_panel_uninstall,
            am_workshop_panel_autoupdate,
            am_workshop_open_panel,
            /* AM-0045 M5：运行时管理（只准主窗，见 ipc_guard MAIN_ONLY） */
            am_runtimes_status,
            am_runtimes_remote_versions,
            am_runtime_download,
            am_runtime_delete,
            /* AM-0045 M2：本地 API 设置（只准主窗，见 ipc_guard MAIN_ONLY） */
            am_api_get,
            am_api_set_enabled,
            am_api_set_port,
            am_api_reset_token,
            am_api_set_dangerous,
            am_api_set_allowed_clients,
            /* 界面偏好 / 托盘 / 自启 / 缩放（0.3.30） */
            am_ui_prefs_get,
            am_ui_prefs_set,
            am_set_ui_scale,
            am_set_autostart,
            am_get_autostart,
            /* 托盘自绘菜单（2026-11-22）：同一批命令也供 tray.html 直接 invoke */
            tray_menu_data,
            tray_menu_sub,
            tray_menu_hide,
            tray_show_main,
            tray_open_settings,
            tray_list_libs,
            tray_switch_lib,
            tray_get_theme,
            tray_set_theme,
            tray_check_update,
            tray_quit,
            am_tray_menu_show,
            am_trash_restore,
            am_trash_purge,
            am_trash_empty,
            am_reveal,
            am_open_path,
            am_copy_files,
            am_key_recent,
            /* AM-0038：主窗 Ctrl+C 被前端前置闸挡下时的留痕（只写 runtime.log） */
            am_copy_trace,
            am_resize_save,
            am_exif,
            am_rename,
            am_mkdir,
            /* AM-0025：子文件夹右键「删除文件夹」（整夹进系统回收站 + 摘索引） */
            am_delete_dir,
            am_move,
            am_move_start,
            am_move_plan,
            am_stat_paths,
            am_delete,
            am_undo,
            /* AM-0023：重做（和 am_undo 同一套会话级命令簿） */
            am_redo,
            am_cache_stat,
            am_cache_gc,
            am_assets_by_ids,
            am_peek_open,
            am_peek_zoom,
            am_peek_ratio,
            am_peek_close,
            am_peek_top,
            am_peek_opacity,
            am_peek_set_frame,
            am_peek_track,
            am_peek_move,
            am_peek_pos,
            am_peek_copy_file,
            am_peek_save_lib,
            am_ui_theme,
            am_clip_text,
            am_clip_peek,
            am_clip_history,
            am_snip_start,
            am_snip_crop,
            am_snip_full,
            am_snip_window_at,
            am_cursor_step,
            am_snip_finish,
            am_snip_cancel,
            am_snip_ready,
            am_peek_ready,
            am_peek_perf,
            am_peek_boot,
            am_board_open,
            am_board_close,
            am_board_hide,
            am_board_top,
            am_board_is_top,
            /* 全局命令面板（Ctrl+K）：数据 / 显隐 / 回主窗 */
            am_palette_data,
            am_palette_open,
            am_palette_close,
            am_palette_main,
            am_board_layout,
            am_board_place,
            /* AM-0014：旋转角只写（board_items.rot） */
            am_board_rot_put,
            am_board_notes,
            am_board_note_put,
            am_board_note_del,
            am_board_group,
            /* AM-0008：灵感板节点关联线（读 / 落 / 删） */
            am_board_links,
            am_board_link_put,
            am_board_link_del,
            /* AM-0014：关联线自定义颜色（board_links.color） */
            am_board_link_color,
            am_board_ann,
            am_board_ann_add,
            am_board_ann_update,
            am_board_ann_del,
            am_board_ann_clear,
            am_system_fonts,
            am_board_add_paths,
            am_board_paste,
            /* AM-0003：截图「加到灵感板」的两条命令（只有贴图窗走 IPC，原生覆盖层在 Rust 里直接取） */
            am_deliver_targets,
            am_board_mount,
            /* 双击导入（0.4.2）：前端只认识第一个，其余几个是它的分派目标 */
            am_open_import_file,
            am_import_userdata,
            am_import_package,
            /* 界面导入任意格式 + 导出资产包（0.4.2） */
            am_import_files,
            am_pick_and_import,
            am_export_package,
            am_export_library_zip,
            am_save_as,
            /* ---- 0.8 分类（shelves）：**唯一**的一套分类命令 ----
               旧的那 46 条（am_coll_* / am_snapshot_* / am_tag_* / am_group_*）
               已在 W6 整批删除（前端 W5 已切到下面这批，`app/src` 里 0 个旧调用点）。
               导出 / 导入 / 合并四条是本批新增的（`core/src/shelf_io.rs`）。 */
            am_shelf_list,
            am_shelf_create,
            am_shelf_rename,
            am_shelf_delete,
            am_shelf_set_color,
            am_shelf_set_group,
            am_shelf_get_rule,
            am_shelf_set_rule,
            am_shelf_copy,
            am_shelf_stats,
            am_shelf_tag_tree,
            am_shelf_items_page,
            am_shelf_rule_page,
            am_shelf_query,
            am_shelf_items_add,
            am_shelf_items_add_from_shelf,
            am_shelf_items_add_from_rule,
            am_shelf_items_remove,
            am_shelves_of_asset,
            am_shelves_of_assets,
            am_shelf_rules_for,
            am_shelf_group_list,
            am_shelf_group_new,
            am_shelf_group_rename,
            am_shelf_group_set_color,
            am_shelf_group_delete,
            am_shelf_recount,
            am_shelf_repair,
            am_shelf_prune_empty,
            am_shelf_prune_placeholders,
            am_shelf_maintenance_reset,
            am_shelf_restore_backup,
            am_shelf_list_backups,
            am_shelf_export,
            am_shelf_export_zip,
            am_shelf_import,
            am_shelf_combine,
            am_shelf_import_path,
            am_lib_remove_plan,
            am_lib_remove,
            am_data_report,
            am_shelf_open,
            am_shelf_paste,
            am_hotkeys_set,
            am_meta_missing,
            am_fill_palette,
            am_color_counts,
            am_dupes_exact,
            am_dupes_similar,
            am_refs_scan,
            am_refs_summary,
            am_broken_refs,
            am_refs_of,
            am_refs_using,
            am_rename_plan,
            am_rename_apply,
            am_lib_files,
            am_data_dir,
            am_data_root,
            am_probe_dir,
            am_prefetch_thumbs,
            am_warm_start,
            am_warm_stop,
            am_warm_status,
            am_set_data_root,
            am_relaunch,
            am_close,
            am_minimize,
            am_toggle_max,
            am_win_maxed
        ]))
        .build(context)
        .expect("AssetManager 启动失败")
        .run(|_app, event| {
            // 退出时记一笔原因：区分「用户关的」「窗口被销毁」「正常退出」
            let dir = LOG_DIR.get().cloned();
            if let Some(dir) = dir {
                match &event {
                    tauri::RunEvent::ExitRequested { code, .. } => {
                        // 先立旗：接下来贴图窗口被销毁是"关机/关软件"，**不能**从存档里删掉，
                        // 否则重启后一扇都不会回来
                        QUITTING.store(true, Ordering::SeqCst);
                        // RESTART_EXIT_CODE = 重启（换数据文件夹）：Exit 里不许自己退
                        if *code == Some(tauri::RESTART_EXIT_CODE) {
                            RESTARTING.store(true, Ordering::SeqCst);
                        }
                        log_runtime(&dir, "exit-requested")
                    }
                    tauri::RunEvent::Exit => {
                        log_runtime(&dir, "exit");
                        /* AM-0039：插件子进程在这里兜最后一道。`exit_app` 已经停过一遍
                           （map 已空 → 这里是空转）；但 `am_relaunch`（app.restart）与
                           其它直接走到 Exit 的路径**没经过** exit_app —— 不在这里停，
                           插件会变成孤儿进程活过重启。`stop_all` 幂等。 */
                        plugins::stop_all();
                        // AM-0042：面板回环服务同样兜一道（`exit_app` 已停过则这里是空转）
                        workshop::stop_panel_server();
                        /* 兜底（0.5.7）：走到这里说明事件循环已经认定该退了，
                           但 Tauri 的收尾（cleanup_before_exit + 退出）还会再做几件事。
                           实测有一条路会卡住 —— WebView2 的 msedgewebview2.exe 子进程
                           和还活着的隐藏窗口能让进程"该退不退"。这里显式退，
                           保证任务管理器里不留 assetmanager.exe。
                           重启那条**不能抢**：Tauri 在这个回调之后才 process::restart。 */
                        if !RESTARTING.load(Ordering::SeqCst) {
                            std::process::exit(0);
                        }
                    }
                    tauri::RunEvent::WindowEvent { event, .. } => {
                        if matches!(event, tauri::WindowEvent::Destroyed) {
                            log_runtime(&dir, "window-destroyed");
                        }
                    }
                    _ => {}
                }
            }
        });
}

/// `runtime.log` 的上限：超过就滚动成 `runtime.log.1`（**只留一份**，更老的直接丢）。
///
/// 为什么必须封顶（2026-12-08）：这个文件**只追加、从来不轮转**，而写它的地方不只是
/// 启动那几行 —— 每次热键（`keywatch install ok` 一行）、每次截图、每次贴图存档都写。
/// 按一台真实机器上的日志（15 天 / 6513 行 / 384 KB）推：正常用一年约 9 MB；
/// 而「F1 按着不放」「截图覆盖层卡住」这类故障态是**每次按键一行**，一晚上就能刷出
/// 几十万行（现成例子：日志里 `snip native total=164315ms` 那段就是故障态）。
/// 只追加不封顶的后果不是"读得慢"（没人读它），而是：① 无界占盘；
/// ② 每次启动都要在被杀软实时扫描的大文件上追加 —— 文件越大，追加前的扫描越贵。
/// 所以滚到 2 MB 就换一份，够定位最近一次故障了。
const LOG_MAX_BYTES: u64 = 2 * 1024 * 1024;

/// 超过上限就把 `runtime.log` 滚成 `runtime.log.1`。
///
/// 代价控制：`metadata()` 一次也是 syscall，**不必每条都做** —— 2 MB ≈ 2 万行，
/// 每 64 行看一次，最坏情况下多写 64 行才轮转，无所谓。
fn rotate_runtime_log(path: &Path) {
    static N: AtomicU32 = AtomicU32::new(0);
    if N.fetch_add(1, Ordering::Relaxed) % 64 != 0 {
        return;
    }
    let Ok(m) = std::fs::metadata(path) else { return };
    if m.len() <= LOG_MAX_BYTES {
        return;
    }
    let bak = path.with_file_name("runtime.log.1");
    // Windows 的 rename **不覆盖**已存在的目标，所以先删掉上一份
    let _ = std::fs::remove_file(&bak);
    let _ = std::fs::rename(path, &bak);
}

/// 把「出了什么事」写到数据目录下的 `runtime.log`。
///
/// 为什么需要：这个软件是 `windows_subsystem = "windows"`，**没有 stdout**；
/// 一旦在没有调试器的机器上出问题（比如「点一下设置窗口就没了」），
/// 用户能提供的只有一句「它自己关了」，我们这边什么都拿不到。
/// 有了这份日志，至少能区分「Rust panic」「WebView 崩溃」「被要求退出」这三种完全不同的原因。
pub fn log_runtime(data_dir: &Path, line: &str) {
    let _ = std::fs::create_dir_all(data_dir);
    let path = data_dir.join("runtime.log");
    rotate_runtime_log(&path);
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let _ = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .and_then(|mut f| {
            use std::io::Write;
            writeln!(f, "[{stamp}] {line}")
        });
}

#[cfg(test)]
mod tests {
    /// AM-0016 · DEF-1：F1 热键**覆盖层活着时转发**、不在时起会话。
    ///
    /// ⚠ 覆盖边界（诚实写清）：这里能测的是**分派判据**（那个纯函数）。真正那一记
    /// `PostMessageW(hwnd, WM_KEYDOWN, 0x70, 0)` 要有覆盖层窗口存在（真跑一场截图）才验得了，
    /// 单测跑不起来 —— 由 QA 实机核。测试里**故意不去调** `forward_f1()`
    /// （`FindWindowW` 不分进程：本机真有别的实例在截图时会被我们投一记 F1，那是对用户现场的副作用）。
    #[test]
    fn snip_hotkey_f1_forwards_to_the_overlay_only_when_it_is_alive() {
        assert_eq!(
            super::snip_hotkey_route(true),
            super::SnipHotkeyRoute::ForwardToOverlay,
            "覆盖层活着 → F1 必须转发（否则覆盖层永远收不到 0x70，AC-1「再按 F1」不成立）"
        );
        assert_eq!(
            super::snip_hotkey_route(false),
            super::SnipHotkeyRoute::BeginSession,
            "没有覆盖层 → F1 照旧起截图（非截图态 F1 的语义不变）"
        );
    }

    /* ---------------- AM-0016：save 自动加入所选分组 / 快照 ---------------- */

    /// AC-9 / AC-11：**只加 group·snap**，且只加"会话里真勾了"的那些；
    /// 勾选里被删掉 / 改成 tag·rule 的 id 必须被丢掉（不能靠调用方小心）。
    #[test]
    fn snip_save_targets_only_keeps_picked_group_and_snap() {
        use am_core::shelf::ShelfKind::{Group, Rule, Snap, Tag};
        let rows = [(1i64, Group), (2, Tag), (3, Snap), (4, Rule), (5, Group)];
        assert_eq!(
            super::snip_save_targets(&rows, &[1, 3]),
            vec![1, 3],
            "多选要全加（顺序跟 shelves 表走）"
        );
        assert_eq!(
            super::snip_save_targets(&rows, &[2, 4]),
            Vec::<i64>::new(),
            "tag / rule 绝不许被加（rule 会被 add_filtered 拒）"
        );
        assert_eq!(
            super::snip_save_targets(&rows, &[5, 99]),
            vec![5],
            "勾过但已被删掉的 shelf 直接忽略，其余照加（AC-11）"
        );
        assert_eq!(
            super::snip_save_targets(&rows, &[]),
            Vec::<i64>::new(),
            "未勾选（默认态）= 什么都不加，与现状逐项一致"
        );
    }

    /* ---------------- AM-0032：Shift+中键 peek_shelf 接线锁 ---------------- */

    /// 分派层（`am_snip_finish` 的 `match action`）跑不起真 AppHandle，只能读源码钉住：
    /// 1. `ACTION_PEEK_SHELF` 臂必须排在兜底 `_ =>`（= 保存到截图库）**之前** ——
    ///    排到后面用户 Shift+中键会静默变成"保存但不贴图、也不归档"；
    /// 2. 臂里**不许出现 `trash_png`**（本需求的核心：不放进回收站，留在截图文件夹）；
    /// 3. 臂里必须调用 `snip_auto_add_to_picked_shelves`（加入 F1 面板已选分组/快照）。
    #[test]
    fn snip_peek_shelf_arm_keeps_file_and_adds_to_picked_shelves() {
        let src = include_str!("main.rs");
        let fin = src.find("async fn am_snip_finish(").expect("找不到 am_snip_finish");
        let start = src[fin..]
            .find("snip_native::ACTION_PEEK_SHELF => {")
            .map(|i| fin + i)
            .expect("am_snip_finish 里没有 ACTION_PEEK_SHELF 分支");
        let rest = &src[start..];
        let arm_end = rest
            .find("        _ => {")
            .map(|i| start + i)
            .expect("ACTION_PEEK_SHELF 后面找不到兜底 `_ =>` 臂");
        let arm = &src[start..arm_end];
        assert!(
            !arm.contains("trash_png"),
            "Shift+中键（peek_shelf）不许把图收进回收站：{arm}"
        );
        assert!(
            arm.contains("snip_auto_add_to_picked_shelves"),
            "Shift+中键必须加入 F1 已选分组 / 快照：{arm}"
        );
        assert!(
            arm.contains("shot_target") && arm.contains("std::fs::write"),
            "Shift+中键必须落一张真图到截图文件夹：{arm}"
        );
        assert!(
            arm.contains("spawn_peek"),
            "Shift+中键要贴图（spawn_peek）：{arm}"
        );
        /* 普通 `peek` 臂仍保留 `trash_png`（AM-0028 老行为不许被顺手改掉） */
        let pk = src[fin..]
            .find("        \"peek\" => {")
            .map(|i| fin + i)
            .expect("找不到 peek 分支");
        let pk_end = src[pk..]
            .find("        /* AM-0003")
            .map(|i| pk + i)
            .expect("peek 分支后面找不到 ACTION_TO_BOARD 注释锚点");
        assert!(
            src[pk..pk_end].contains("trash_png"),
            "普通中键 peek 仍应收进回收站（老行为不回归）"
        );
    }

    #[test]
    fn log_runtime_creates_file() {
        let d = std::env::temp_dir().join(format!("am-log-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        super::log_runtime(&d, "hello");
        let body = std::fs::read_to_string(d.join("runtime.log")).unwrap();
        assert!(body.contains("hello"));
        let _ = std::fs::remove_dir_all(&d);
    }

    /// 日志封顶（2026-12-08）：`runtime.log` 超过 2 MB 必须滚成 `.1`，否则故障态下
    /// （每次按键写一行）几天就能刷成几十 MB，而它只追加不轮转。
    #[test]
    fn log_runtime_rotates_when_oversized() {
        let d = std::env::temp_dir().join(format!("am-logrot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join("runtime.log");
        std::fs::write(&p, vec![b'x'; (super::LOG_MAX_BYTES + 1) as usize]).unwrap();
        /* 轮转只在每 64 次调用时 stat 一次，所以写满一轮计数器，确保一定被检查到 */
        for i in 0..64 {
            super::log_runtime(&d, &format!("line {i}"));
        }
        assert!(d.join("runtime.log.1").exists(), "超过 2MB 没有滚成 .1");
        let body = std::fs::read_to_string(&p).unwrap();
        assert!(body.contains("line 63"), "轮转后新日志要能继续写：{body:?}");
        assert!(
            std::fs::metadata(&p).unwrap().len() < super::LOG_MAX_BYTES,
            "轮转后当前文件必须变小"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    /* ---------------- AM-0038：贴图 / 主窗「复制原文件」的失败不许静默 ----------------

       app 里没有前端测试运行时（只有 tsc + vite，没有 vitest），而这两条根因都在
       前端与后端命令的**契约**上，所以按本文件既有口径（`include_str!` + 源码断言）
       钉住判据。root cause 与证据见 `qa-081-out/am0038-report.md`。 */

    /// 贴图窗「复制原图文件」只有**一个**入口（右键与 Ctrl+C 共用），成功失败都要有可见反馈。
    ///
    /// 钉三件事：① `peekCopyFile` 只许一个调用点（两处 = 右键与 Ctrl+C 各自漂移，
    /// 0.8.3 之前正是两处各写一遍 `.catch(() => {})`）；② 成功要 flash；
    /// ③ 失败要把后端原话 flash 出来，**绝不吞掉**。
    #[test]
    fn peek_copy_file_has_one_entry_and_never_swallows_errors() {
        let src = include_str!("../../app/src/components/Peek.tsx");
        assert_eq!(
            src.matches("peekCopyFile").count(),
            1,
            "「复制原图文件」只许有一个调用点（右键菜单与 Ctrl+C 必须共用它）"
        );
        assert!(
            !src.contains("source.peekCopyFile([cur.path]).catch(() => {})"),
            "不许再把 reject 吞掉 —— 失败必须让用户看见"
        );
        let at = src
            .find("const copyFile = useCallback(")
            .expect("找不到 copyFile 入口（右键 / Ctrl+C 共用的那个）");
        let tail = &src[at..];
        let body = match tail.find("\n  }, [") {
            Some(i) => &tail[..i],
            None => tail,
        };
        assert!(
            body.contains("flash(t(\"app.toast.copied_file\"))"),
            "复制成功要有可见反馈：{body}"
        );
        assert!(body.contains(".catch("), "必须接住后端的错误：{body}");
        assert!(
            body.matches("flash(").count() >= 2,
            "成功与失败各要一次 flash：{body}"
        );
        assert!(
            src.contains("action: copyFile,"),
            "右键菜单要指向同一个入口（别各写一遍）"
        );
        assert!(
            src.contains("copyFile();"),
            "Ctrl+C 要指向同一个入口（别各写一遍）"
        );
    }

    /// 主窗 Ctrl+C 不许被「焦点落在一个**非文本** input 上」按死（AM-0038）。
    ///
    /// 真机取证（`E:/AssetManager/data/runtime.log`）：3 天里 15 条 `copy gate` 全是
    /// 注入键（`last` 停在几十秒前的 Esc / Backspace / 空格 / V 上），真人那一次
    /// `am_key_recent` **根本没被调到** —— 说明是前端前置闸挡死的，不是 keywatch 闸。
    /// 代码里能指到的就是这一处：keydown 的输入框分支与 `textCopyContext()` 都只按
    /// `tagName === "INPUT"` 判「这是文本框」，而顶栏缩略图尺寸是
    /// `<input type="range">`（`Chrome.tsx`）：点过滑杆之后焦点留在它身上，
    /// Ctrl+C 两条路都被判成「用户在复制文字」→ 静默 return。
    #[test]
    fn main_window_ctrl_c_is_not_killed_by_a_focused_slider() {
        let src = include_str!("../../app/src/App.tsx");
        assert!(
            !src.contains("(tag === \"INPUT\" || tag === \"TEXTAREA\" || el.isContentEditable)"),
            "textCopyContext 不许再按 tagName 一刀切（range / checkbox 也算文本框）"
        );
        assert!(
            src.contains("if (isTextEntry(el)) {"),
            "keydown 的输入框分支必须走 isTextEntry（只有文本控件才吃掉快捷键）"
        );
        assert!(
            src.contains("if (!(e.ctrlKey || e.metaKey)) return;"),
            "非文本控件只保留无修饰键（空格/方向键/回车），Ctrl 组合要放给全局"
        );
        let at = src
            .find("const TEXT_INPUT_TYPES = new Set([")
            .expect("找不到 TEXT_INPUT_TYPES");
        let tail = &src[at..];
        let block = &tail[..tail.find("]);").expect("TEXT_INPUT_TYPES 没收尾")];
        assert!(block.contains("\"text\""), "text 必须是文本型：{block}");
        for no in ["\"range\"", "\"checkbox\"", "\"radio\""] {
            assert!(
                !block.contains(no),
                "{no} 不是文本框，不许进 TEXT_INPUT_TYPES"
            );
        }
        assert!(
            src.contains("source.copyTrace"),
            "前端前置闸挡下 Ctrl+C 时必须留痕（否则日志里与「没按」长得一样）"
        );
    }

    /// 两条「复制原文件」命令（主窗 `am_copy_files` / 贴图 `am_peek_copy_file`）
    /// 成功与失败都要在 runtime.log 留一行（0.8.3 之前**什么都不写**）。
    #[test]
    fn copy_commands_log_their_outcome() {
        let src = include_str!("main.rs");
        for (name, ok, bad) in [
            ("fn am_peek_copy_file(", "peek copy ok", "peek copy FAIL"),
            (
                "fn am_copy_files(",
                "copy files ok",
                "copy files FAIL clipboard",
            ),
        ] {
            let at = src.find(name).unwrap_or_else(|| panic!("找不到 {name}"));
            let tail = &src[at..];
            let body = match tail.find("\n}") {
                Some(i) => &tail[..i + 2],
                None => tail,
            };
            assert!(body.contains("log_runtime_opt"), "{name} 必须留痕：{body}");
            assert!(body.contains(ok), "{name} 成功也要留痕：{body}");
            assert!(body.contains(bad), "{name} 失败要留痕：{body}");
        }
    }

    /* ---------------- 板窗 LRU 上限（`BOARD_MAX_WINDOWS = 6`） ----------------
       纯函数 `board_pick_evict` 的三条判据。上限定几、什么时候算，都在调用侧；
       这里只钉"怎么挑"。 */

    /// 造一组 `(label, 最后使用时间)`：`base + secs` 秒，秒数大的更新。
    fn lru_fixture(n: usize) -> Vec<(String, std::time::Instant)> {
        let base = std::time::Instant::now();
        (0..n)
            .map(|i| {
                (
                    format!("board-{i}"),
                    base + std::time::Duration::from_secs(i as u64),
                )
            })
            .collect()
    }

    /// 7 块 → 正好淘汰最旧的那块（`board-0`，最早用过的那块）。
    #[test]
    fn board_lru_evicts_exactly_the_oldest_at_seven() {
        let entries = lru_fixture(7);
        let got = super::board_pick_evict(&entries, super::BOARD_MAX_WINDOWS, &[]);
        assert_eq!(got.as_deref(), Some("board-0"), "7 块必须淘汰最久没用的那块");

        /* 6 块 → 一块都不淘汰（上限之内） */
        let entries = lru_fixture(6);
        assert_eq!(
            super::board_pick_evict(&entries, super::BOARD_MAX_WINDOWS, &[]),
            None,
            "6 块及以下不许淘汰"
        );
        /* 空表 / 一块都没有同样不淘汰（首块板不能自己被自己淘汰） */
        assert_eq!(super::board_pick_evict(&[], super::BOARD_MAX_WINDOWS, &[]), None);
    }

    /// 最旧的那块正是"当前聚焦"的 → 淘汰第二旧的。
    /// owner 要的是"关掉最久没用的"，但**用户正看着的那块不许关** —— 关了比超限更糟。
    #[test]
    fn board_lru_never_evicts_the_focused_window() {
        let entries = lru_fixture(7);
        let got = super::board_pick_evict(&entries, super::BOARD_MAX_WINDOWS, &["board-0"]);
        assert_eq!(
            got.as_deref(),
            Some("board-1"),
            "最旧的那块是当前聚焦 → 必须退而淘汰第二旧的"
        );
    }

    /// 候选被排除空了 → 不淘汰（宁可暂时多留一块，也不能关掉最后一块活板）。
    #[test]
    fn board_lru_keeps_a_board_when_every_candidate_is_protected() {
        let entries = lru_fixture(3);
        let got = super::board_pick_evict(
            &entries,
            2,
            &["board-0", "board-1", "board-2"],
        );
        assert_eq!(got, None, "全都受保护时不许淘汰任何一块");
    }

    /* ---------------- 贴图默认原尺寸（T3，owner 2026-12-11） ---------------- */

    /// 哨兵 `0.0` = 原尺寸：与"显式给出同一个长边"必须**逐值相等**。
    #[test]
    fn peek_sentinel_zero_means_original_size() {
        let a = super::peek_size_for(4000, 3000, 0.0);
        let b = super::peek_size_for(4000, 3000, 4000.0);
        assert_eq!(a, b, "哨兵 0 必须等价于「长边 = 图自己那条边」");
        assert_eq!(a, (4000.0, 3000.0), "scale=1 时逻辑尺寸就是图像素（1:1）");

        /* 超过 PEEK_MAX_EDGE 的原图**不许**被裁：4096 那道钳制只管用户滚轮缩放 */
        let big = super::peek_size_for(8000, 6000, 0.0);
        assert_eq!(big, (8000.0, 6000.0), "原尺寸那条不许被 PEEK_MAX_EDGE 裁掉");
        let user = super::peek_size_for(8000, 6000, 8000.0);
        assert_eq!(user.0, super::PEEK_MAX_EDGE, "用户给的超大值仍要按上限钳制");
    }

    /// **1:1 的单位换算**：窗口的**物理像素 = 图的像素**（各种 scale 都要成立）。
    ///
    /// 这是 T3 最容易错的一条：`inner_size` 收逻辑像素，`item.w/h` 是物理像素。
    /// 少除一次 scale → 200% 缩放下贴图正好 2 倍大；多除一次 → 一半大。
    #[test]
    fn peek_original_size_is_one_to_one_in_physical_pixels() {
        for scale in [1.0f64, 1.25, 1.5, 2.0] {
            let (lw, lh) = super::peek_target_size(4000, 3000, 0.0, scale);
            /* build_peek_window 的 `inner_size(lw, lh)` 是逻辑像素，物理 = 逻辑 × scale */
            let (pw, ph) = (lw * scale, lh * scale);
            assert!(
                (pw - 4000.0).abs() < 0.51 && (ph - 3000.0).abs() < 0.51,
                "scale={scale} 时窗口物理 {pw}×{ph} 必须等于图 4000×3000（1:1）"
            );
        }
        /* 用户缩放过的值是**逻辑**长边，原样交给 peek_size_for，不再乘 / 除 scale */
        assert_eq!(
            super::peek_target_size(4000, 3000, 500.0, 2.0),
            (500.0, 375.0),
            "用户值本来就是逻辑长边，不许再折一次"
        );
    }

    /// 旧存档迁移（R2）：342 → 0（原尺寸），用户自己调过的值、截图贴图都不许动。
    #[test]
    fn peek_legacy_long_edge_migrates_to_original() {
        let mut list = vec![
            /* 旧默认值：升级上来、从没被用户调过的那一类 */
            super::PeekRecall {
                label: "peek-1".into(),
                long_edge: super::PEEK_LEGACY_LONG_EDGE,
                ..Default::default()
            },
            /* 用户自己滚轮缩放过：必须保留 */
            super::PeekRecall {
                label: "peek-2".into(),
                long_edge: 500.0,
                ..Default::default()
            },
            /* 截图贴图（有 place）：走物理像素 1:1，不吃 long_edge，改它没意义 */
            super::PeekRecall {
                label: "peek-3".into(),
                long_edge: super::PEEK_LEGACY_LONG_EDGE,
                place: Some([1.0, 2.0, 3.0, 4.0]),
                ..Default::default()
            },
        ];

        /* 偏好 = 原尺寸（默认）时才迁移 */
        let n = super::peek_migrate_legacy_long_edge(&mut list, false);
        assert_eq!(n, 1, "只该迁移那一条'从没被调过'的记录（实际迁了 {n} 条）");
        assert_eq!(
            list[0].long_edge, 0.0,
            "342（旧默认）必须迁成哨兵 0 = 按原尺寸显示"
        );
        assert_eq!(list[1].long_edge, 500.0, "用户调过的值不许动");
        assert_eq!(
            list[2].long_edge, super::PEEK_LEGACY_LONG_EDGE,
            "有 place 的（截图贴图）不吃 long_edge，不该被改"
        );

        /* 幂等：迁完再跑一次必须是 0 —— 否则每次启动都会写一行日志 + 落一次盘 */
        assert_eq!(
            super::peek_migrate_legacy_long_edge(&mut list, false),
            0,
            "迁移必须幂等，否则每次开机都要多写一次存档"
        );
    }

    /// **S2 的耦合**：偏好在「固定尺寸」时，342 正是用户要的尺寸，**一条都不许迁**。
    #[test]
    fn peek_migration_is_skipped_when_pref_is_fixed() {
        let mut list = vec![super::PeekRecall {
            label: "peek-1".into(),
            long_edge: super::PEEK_LEGACY_LONG_EDGE,
            ..Default::default()
        }];
        assert_eq!(
            super::peek_migrate_legacy_long_edge(&mut list, true),
            0,
            "偏好是固定尺寸时不许迁移"
        );
        assert_eq!(
            list[0].long_edge, super::PEEK_LEGACY_LONG_EDGE,
            "342 就是「固定尺寸」要的值，迁走等于推翻用户的设置"
        );
    }

    /* ---------------- S2：贴图尺寸设置项（默认原尺寸） ---------------- */

    /// 偏好解析**只认 `"fixed"`**，其它一切落到 `"original"`（判错的代价不对称）。
    #[test]
    /// 「出不了缩略图的格式不许上灵感板」的门禁（owner 2026-12-11）。
    ///
    /// 用户原话：「当软件没法生成缩略图的文件后缀……这些文件都不能加入到灵感板中
    /// （无法加入是要告知用户，并且右键菜单中也不能有对应的按钮）」。
    /// `boardable_ext` 就是唯一判据，前端 `lib/thumbs.ts` 照抄同一张表（只决定菜单长什么样），
    /// 真正拦截在 `am_board_add_paths` / `am_board_mount` 两处。
    #[test]
    fn boardable_rejects_formats_without_preview() {
        /* 能出图（内置管线或系统缩略图提供者）→ 能上板 */
        for e in ["png", "jpg", "webp", "gif", "bmp", "psd", "psb", "pdf", "mp4", "mp3", "ai", "heic"] {
            assert!(super::boardable_ext(e), "{e} 能出图，应该允许上板");
        }
        /* 出不了图 → 不许上板（老版本会放上去，然后板上一块灰） */
        for e in ["txt", "json", "csv", "zip", "docx", "xlsx", "pptx", "xcf", "cdr", "ktx2", "zzz"] {
            assert!(!super::boardable_ext(e), "{e} 出不了图，不该允许上板");
        }
    }

    /// 热键分发的**语义匹配**（0.7.0 真机缺陷回归门）。
    ///
    /// 2026-12-12 实机日志：`hotkey control+KeyK -> 没有对应动作（表里没有）`。
    /// 原因：注册表存的是前端写的原样字符串（`Ctrl+K`），而插件分发时给的是
    /// 规范化字符串（`control+KeyK`），`eq_ignore_ascii_case` 永不相等 ——
    /// **所有带修饰键的热键全失效**（Ctrl+K / Alt+F3 / Shift+F3），
    /// 只有 `F1/F2/F3` 这种裸键能匹配，所以这个 bug 藏了很久没被报。
    ///
    /// 这条测试钉住"三种写法必须解析成同一个 Shortcut"，`dispatch_hotkey`
    /// 就是靠这个等价关系把两边对上的。
    #[test]
    fn hotkey_dispatch_picks_action_across_spellings() {
        /* 注册表是前端写的那一套（`Ctrl+K` / `Alt+F3` / `Shift+F3` 原样存的） */
        let slot: Vec<(String, String)> = [
            ("F1", "snip"),
            ("F2", "window_toggle"),
            ("F3", "clip_peek"),
            ("Alt+F3", "peek_board_together"),
            ("Shift+F3", "peek_board_swap"),
            ("Ctrl+K", "palette"),
        ]
        .iter()
        .map(|(a, b)| (a.to_string(), b.to_string()))
        .collect();

        /* 运行时传入的是插件规范化之后的字符串 —— 2026-12-12 真机就是这一串 */
        assert_eq!(
            super::pick_hotkey_action(&slot, "control+KeyK").as_deref(),
            Some("palette"),
            "Ctrl+K 必须能命中（修复前这里返回 None，全局面板永远打不开）"
        );
        /* 三个带修饰键的默认热键全部走同一条路，一个都不能漏 */
        assert_eq!(
            super::pick_hotkey_action(&slot, "alt+F3").as_deref(),
            Some("peek_board_together")
        );
        assert_eq!(
            super::pick_hotkey_action(&slot, "shift+F3").as_deref(),
            Some("peek_board_swap")
        );
        /* 裸键的快路径照旧成立 */
        assert_eq!(
            super::pick_hotkey_action(&slot, "F1").as_deref(),
            Some("snip")
        );
        assert_eq!(
            super::pick_hotkey_action(&slot, "f2").as_deref(),
            Some("window_toggle")
        );
        /* 表里没有的键 -> None（不是 panic，也不该误配到别的动作） */
        assert_eq!(super::pick_hotkey_action(&slot, "control+KeyJ"), None);
        /* 用户把同一个键写法和默认值不同（手改过设置）也要认 */
        let alt: Vec<(String, String)> = vec![("Control+K".into(), "palette".into())];
        assert_eq!(
            super::pick_hotkey_action(&alt, "control+KeyK").as_deref(),
            Some("palette")
        );
    }

    fn peek_size_pref_parses_conservatively() {
        let parse = |j: &str| {
            serde_json::from_str::<super::UiPrefs>(j)
                .expect("偏好 json 必须能解析")
                .peek_size
        };
        assert_eq!(parse(r#"{"peekSize":"fixed"}"#), "fixed");
        assert_eq!(parse(r#"{"peekSize":"FIXED"}"#), "fixed", "大小写不敏感");
        assert_eq!(parse(r#"{"peekSize":"original"}"#), "original");
        /* 脏值一律 original：不能因为一个手改的 json 把贴图变成巨窗 */
        for j in [
            r#"{"peekSize":""}"#,
            r#"{"peekSize":"junk"}"#,
            r#"{"peekSize":null}"#,
            r#"{"peekSize":123}"#,
            r#"{}"#,
        ] {
            assert_eq!(parse(j), "original", "输入 {j} 必须落到 original");
        }
        /* 别的偏好不许因为 peekSize 是脏值而整份失效（`deserialize_with` 的意义） */
        let p: super::UiPrefs =
            serde_json::from_str(r#"{"closeToTray":true,"peekSize":null}"#).expect("必须能解析");
        assert!(p.close_to_tray, "一个脏 peekSize 不该把 closeToTray 也拖回默认");
        assert_eq!(p.peek_size, "original");
    }

    /// S2：设置决定"新贴的默认尺寸"，但**不覆盖用户在这张图上调过的大小**。
    #[test]
    fn peek_size_pref_selects_original_or_fixed() {
        /* 没被调过（哨兵 0）：看设置 */
        assert_eq!(
            super::peek_effective_long_edge(0.0, false),
            0.0,
            "original → 哨兵 0（原尺寸 1:1）"
        );
        assert_eq!(
            super::peek_effective_long_edge(0.0, true),
            super::PEEK_LEGACY_LONG_EDGE,
            "fixed → 旧默认长边（和 0.7.0 之前一样）"
        );
        /* 用户滚轮缩过：两种偏好下都**以记录为准** */
        assert_eq!(super::peek_effective_long_edge(500.0, true), 500.0);
        assert_eq!(super::peek_effective_long_edge(500.0, false), 500.0);

        /* 落到最终尺寸上再验一遍（这才是用户看到的那扇窗） */
        let orig = super::peek_effective_long_edge(0.0, false);
        assert_eq!(
            super::peek_target_size(4000, 3000, orig, 1.0),
            (4000.0, 3000.0),
            "原尺寸偏好下 4000×3000 的图就是 4000×3000"
        );
        let fixed = super::peek_effective_long_edge(0.0, true);
        assert_eq!(
            super::peek_target_size(4000, 3000, fixed, 1.0),
            (342.0, 256.5),
            "固定尺寸偏好下长边是 342（比例保持）"
        );
    }

    /* ---------------- S1：绝不缩 ---------------- */

    /// 原尺寸路径**不许缩**：任何 scale 下，窗口「图」那块的物理像素都等于图像素。
    #[test]
    fn peek_original_size_never_shrinks() {
        for scale in [1.0f64, 1.25, 1.5, 2.0] {
            for (w, h) in [(4000u32, 3000u32), (8000, 6000), (1080, 11942)] {
                let (lw, lh) = super::peek_target_size(w, h, 0.0, scale);
                let (pw, ph) = (lw * scale, lh * scale);
                assert!(
                    (pw - w as f64).abs() < 0.51 && (ph - h as f64).abs() < 0.51,
                    "scale={scale} 时 {w}×{h} 的图被缩成了 {pw}×{ph}（S1：绝不缩）"
                );
                /* 也别被 `PEEK_MAX_EDGE` 裁掉 */
                assert!(pw <= w as f64 + 0.51, "{w}×{h} 的图比 PEEK_MAX_EDGE 大，也不许裁");
            }
        }
    }

    /// S1 的**接线锁**：`spawn_peek` / `place_peek_window` 里不许再出现夹屏调用。
    ///
    /// 为什么读源码：`peek_fit_box` / `peek_fit_in` 两个纯函数**故意留着**（有单测），
    /// 所以"没人调用"这件事没法靠类型系统保证 —— 有人顺手 `use` 回来加一句，
    /// 编译能过、单测全绿，而 owner 明令禁止的行为就回来了。这条测试就是那道门。
    #[test]
    fn peek_size_is_never_fitted_in_production() {
        let src = include_str!("main.rs");
        /* 按"签名起、到本行顶格的 `}` 止"切出函数体（rustfmt 风格下嵌套块都是缩进的） */
        let body = |sig: &str| -> &str {
            let i = src.find(sig).expect("找不到这个函数（改签名了？）");
            let tail = &src[i..];
            /* 行尾不敏感：这个仓库的工作区可能是 CRLF、也可能被某次编辑写成 LF，
               而 `include_str!` 读的是**工作区**那份。只认一种行尾会让这条门
               在"文件被谁改过行尾"时误报（0.7.0 就这么红了一次）。 */
            let j = tail
                .find("\n}\n")
                .or_else(|| tail.find("\n}\r\n"))
                .expect("函数体没闭合？");
            &src[i..i + j]
        };
        for sig in ["async fn spawn_peek(", "fn place_peek_window("] {
            let b = body(sig);
            for call in ["peek_fit_box(", "peek_fit_in(", "peek_fit_to_cursor("] {
                assert!(
                    !b.contains(call),
                    "{sig} 里又出现了 {call} —— owner 2026-12-11 明确「宁可超出屏幕也绝不缩」"
                );
            }
        }
    }

    /// 能直接画的格式一律给**原图**（`px=0`）；画不出来的才降 1600 档。
    #[test]
    fn peek_source_is_original_for_drawable_formats() {
        for ext in ["png", "jpg", "jpeg", "webp", "gif", "bmp", "avif"] {
            assert_eq!(super::peek_src_px(ext), 0, "{ext} 必须给原图");
        }
        for ext in ["psd", "ai", "raw", "heic", "tif"] {
            assert_eq!(
                super::peek_src_px(ext),
                1600,
                "{ext} 浏览器画不出来，只能给缩略图"
            );
        }
    }

    /// 板窗缩略图档位（2026-12-08）：一屏几十上百张时**必须降档**，否则每张解码
    /// 3.7 MB 位图去显示 100px，200 张的板就 740 MB、2000 张直接 OOM。
    /// 这条钉住分档边界，别有人图省事把 1024 写回去。
    #[test]
    fn board_thumb_tier_scales_with_count() {
        assert_eq!(super::board_px_for(0), 1024, "空板/单张仍是最高档");
        assert_eq!(super::board_px_for(24), 1024);
        assert_eq!(super::board_px_for(25), 512);
        assert_eq!(super::board_px_for(80), 512);
        assert_eq!(super::board_px_for(81), 384);
        assert_eq!(super::board_px_for(2000), 384);
    }

    /// `px=0` 是「要原图」的哨兵值，**不许**被档位钳位吃掉。
    /// 0.3.12 上线当天就栽在这：0 被夹成 64，长图在灯箱里反而比改之前更糊。
    #[test]
    fn px_zero_means_original() {
        assert_eq!(super::parse_query(Some("px=0&r=1&v=2")), 0);
        assert_eq!(super::parse_query(Some("px=384&r=1")), 384);
        assert_eq!(super::parse_query(Some("px=9999")), 2048, "上限仍是 2048");
        assert_eq!(super::parse_query(Some("px=8")), 64, "小档位仍按 64 兜底");
        assert_eq!(super::parse_query(None), 256, "没有参数时的默认档");
    }

    /// 贴图**内容盒**的比例必须等于图片比例：窗口 = 图 + 2×发光边（`spawn_peek` 里的
    /// `(iw + pad, ih + pad)`），去掉边之后的内容盒就是 `(iw, ih)`。
    ///
    /// 为什么值得一条测试：owner 2026-11-19 报「长图转贴图被压扁」。根因是 `.peek-img`
    /// 用了 `object-fit: fill` —— 窗口比例只要和图差一点点，图就被拉伸。CSS 已改成
    /// `contain`，但 contain 只有在「内容盒比例 == 图比例」时才**正好铺满**（否则四周留透明缝）。
    /// 这条测试钉的就是那个前提：别有人在 `spawn_peek` 里把 pad 只加一边、或者给内容盒
    /// 单独加最小宽 —— 那样长图立刻回到"要么变形要么留缝"的老路上。
    #[test]
    fn peek_box_keeps_image_aspect() {
        let pad = super::PEEK_GLOW * 2.0;
        for (w, h) in [
            (200u32, 1600u32), // 验证用的探针：1:8 竖长图
            (1844, 9797),      // owner 实测报"压扁"的那张
            (1920, 1080),      // 普通横图
            (1080, 1920),      // 普通竖图
            (800, 800),        // 方图
        ] {
            let (iw, ih) = super::peek_size_for(w, h, 342.0);
            let want = w as f64 / h as f64;
            let got = iw / ih;
            assert!(
                (got - want).abs() / want < 1e-9,
                "{w}×{h} 的内容盒 {iw:.2}×{ih:.2} 比例 {got:.6} ≠ 图 {want:.6}"
            );
            // 长边落在默认 342 上（没被 min/max 夹走），窗口正向尺寸也不为 0
            assert!(
                (iw.max(ih) - 342.0).abs() < 1e-9,
                "{w}×{h} 长边不是 342，实际 {iw:.2}×{ih:.2}"
            );
            assert!(iw + pad > 0.0 && ih + pad > 0.0);
        }
    }

    /// 极窄长图（短边会被 `_ .max(24)` 抬起来）：**只允许留透明缝，不允许变形**。
    /// 尺寸层已经尽力等比，剩下由 CSS `contain` 保证图本身不被拉伸。
    #[test]
    fn extreme_tall_peek_pads_not_stretches() {
        let (iw, ih) = super::peek_size_for(100, 20000, 342.0);
        assert_eq!(ih, 342.0, "长边仍是 342");
        assert_eq!(iw, 24.0, "短边按 24 兜底（再窄就没法拖了）");
        assert!(
            iw / ih > 100.0 / 20000.0,
            "兜底只会让盒子更宽（左右留透明缝），绝不会比图更窄"
        );
    }

    /// 长截图贴图**绝不许**按原尺寸建窗（owner 2026-12-03：拖长图会"弹回原位"）。
    ///
    /// 根因不是拖动逻辑，而是窗口本身：`place = [x, y, 907, 5000]` 照抄就是一张
    /// 5000px 高的窗口（1440p 屏上比屏幕高 3 倍多），Windows 对"比屏幕还大"的窗口
    /// 每挪一点就重排一次，鼠标一松就弹回。四档：
    /// ① 超长图 → 等比缩到屏内；② 小图 → **一个像素都不改**（1:1 原位卖点）；
    /// ③ 靠近屏幕右下角 → 位置被拉回屏内；④ 屏幕比窗还小 → 左上角贴住即可。
    #[test]
    fn peek_fit_keeps_window_on_screen() {
        let screen = (0.0, 0.0, 2560.0, 1440.0);

        // ① 907×5000 的长图：高缩到 1416（1440-24），宽等比 → 约 257
        let (x, y, w, h) = super::peek_fit_in((885.0, 285.0, 907.0, 5000.0), screen);
        assert!(h <= 1416.0, "高度必须缩到屏内，实际 {h}");
        assert!((w / h - 907.0 / 5000.0).abs() < 1e-3, "必须等比，实际 {w}×{h}");
        assert!(x >= 0.0 && x + w <= 2560.0 && y >= 0.0 && y + h <= 1440.0, "整窗在屏内");

        // ② 放得下的小图：逐值不变（这是"截图贴图 1:1 原位"的硬要求）
        assert_eq!(
            super::peek_fit_in((100.0, 120.0, 640.0, 480.0), screen),
            (100.0, 120.0, 640.0, 480.0)
        );

        // ③ 落点在屏幕右下角 → 位置被拉回屏内，尺寸不动
        let (x, y, w, h) = super::peek_fit_in((2400.0, 1300.0, 640.0, 480.0), screen);
        assert_eq!((w, h), (640.0, 480.0), "放得下就不许改尺寸");
        assert!(x + w <= 2560.0 && y + h <= 1440.0, "整窗在屏内，实际 {x},{y}");

        // ④ 屏幕比窗口还小（极端）：至少左上角在屏内，不许出负坐标
        let (x, y, _, _) = super::peek_fit_in((-200.0, -300.0, 6000.0, 6000.0), screen);
        assert!(x >= 0.0 && y >= 0.0, "极端情形下左上角也要贴住屏幕，实际 {x},{y}");
    }

    /* ---------------- AM-0042：插件中心面板的 5 个 ui-prefs 键 ---------------- */

    /// 坑 #191 的四条同步点全走一遍：struct 字段 / Default / 补丁分派 / 宽容反序列化。
    ///
    /// - 默认：`pluginCenterAutoUpdate` **必须 true**，其余 false / None / 0；
    /// - 老 json 缺这 5 个键 → 不回默认、不崩，且自动更新仍是 true；
    /// - 落盘 → 读回一致（`workshopPanelVersion` 落盘前 trim）；
    /// - 逐键补丁只带 `pluginCenterAutoUpdate` 时**不许冲掉**另外 4 个键；
    /// - 脏值（`workshopPanelVersion: 123`）不能让整份偏好回默认；
    /// - 坏值补丁必须 Err 且**磁盘保持原样**。
    #[test]
    fn ui_prefs_workshop_keys_roundtrip() {
        let dir = std::env::temp_dir().join(format!(
            "am0042-prefs-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);

        // ① 默认值
        let d = super::UiPrefs::default();
        assert!(d.plugin_center_auto_update, "面板自动更新默认必须开");
        assert!(!d.workshop_installed);
        assert_eq!(d.workshop_panel_version, None);
        assert_eq!(d.panel_update_checked_at, 0);
        assert!(!d.workshop_tour_done);

        // ② 老 json 缺这 5 个键：别的键照读，自动更新仍是 true
        let old: super::UiPrefs =
            serde_json::from_str(r#"{"closeToTray":true,"undoSteps":20}"#).expect("老 json 必须能解析");
        assert!(old.close_to_tray);
        assert_eq!(old.undo_steps, 20);
        assert!(old.plugin_center_auto_update, "缺键 → 默认 true（不是 false）");
        assert!(!old.workshop_installed);

        // ③ 写入 → 读回
        super::update_ui_prefs(&dir, |p| {
            p.workshop_installed = true;
            p.workshop_panel_version = Some(" 1.0.0 ".to_string());
            p.panel_update_checked_at = 1234;
            p.plugin_center_auto_update = false;
            p.workshop_tour_done = true;
            Ok(())
        })
        .unwrap();
        let got = super::read_ui_prefs_at(&dir);
        assert!(got.workshop_installed);
        assert_eq!(got.workshop_panel_version.as_deref(), Some("1.0.0"), "落盘前归一 trim");
        assert_eq!(got.panel_update_checked_at, 1234);
        assert!(!got.plugin_center_auto_update);
        assert!(got.workshop_tour_done);

        // json 键名与前端约定一致（camelCase）
        let text = std::fs::read_to_string(dir.join("ui-prefs.json")).unwrap();
        for key in [
            "workshopInstalled",
            "workshopPanelVersion",
            "panelUpdateCheckedAt",
            "pluginCenterAutoUpdate",
            "workshopTourDone",
        ] {
            assert!(text.contains(key), "落盘 json 缺键 {key}：{text}");
        }

        // ④ 逐键补丁：只带 pluginCenterAutoUpdate → 另外 4 个键必须原样保留
        let patch: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(r#"{"pluginCenterAutoUpdate":true}"#).unwrap();
        super::update_ui_prefs(&dir, |cur| super::apply_ui_prefs_patch(cur, &patch)).unwrap();
        let got2 = super::read_ui_prefs_at(&dir);
        assert!(got2.plugin_center_auto_update, "补丁要生效");
        assert!(got2.workshop_installed, "逐键补丁不能冲掉 workshopInstalled");
        assert_eq!(
            got2.workshop_panel_version.as_deref(),
            Some("1.0.0"),
            "逐键补丁不能冲掉 workshopPanelVersion"
        );
        assert_eq!(got2.panel_update_checked_at, 1234);
        assert!(got2.workshop_tour_done);

        // 补丁里显式 null → 置 None（面板卸载走的就是这条路）
        let null_patch: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(r#"{"workshopPanelVersion":null,"workshopInstalled":false}"#)
                .unwrap();
        super::update_ui_prefs(&dir, |cur| {
            super::apply_ui_prefs_patch(cur, &null_patch)
        })
        .unwrap();
        let got3 = super::read_ui_prefs_at(&dir);
        assert_eq!(got3.workshop_panel_version, None);
        assert!(!got3.workshop_installed);

        // ⑤ 坏值补丁 → Err 且磁盘不动
        let before = std::fs::read_to_string(dir.join("ui-prefs.json")).unwrap();
        let bad_patch: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(r#"{"workshopInstalled":"yes"}"#).unwrap();
        assert!(super::update_ui_prefs(&dir, |cur| super::apply_ui_prefs_patch(cur, &bad_patch)).is_err());
        assert_eq!(
            std::fs::read_to_string(dir.join("ui-prefs.json")).unwrap(),
            before,
            "坏值不许落盘（磁盘保持原样）"
        );

        // ⑥ 宽容反序列化：数字 / 数组填进 workshopPanelVersion 不能让整份偏好回默认
        let dirty: super::UiPrefs =
            serde_json::from_str(r#"{"workshopPanelVersion":123,"closeToTray":true}"#)
                .expect("脏值也不能整份失败");
        assert_eq!(dirty.workshop_panel_version, None);
        assert!(dirty.close_to_tray, "一个脏键不许把别的键也拖回默认");
        let blank: super::UiPrefs =
            serde_json::from_str(r#"{"workshopPanelVersion":"   "}"#).expect("空白也照收");
        assert_eq!(blank.workshop_panel_version, None);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
