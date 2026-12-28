//! 插件中心面板（AM-0042 · 插件系统 M3）。
//!
//! 管什么：
//! 1. 下载 / 校验 / 换装面板产物（`<data>/workshop/workshop.html` + `assets/`）；
//! 2. 打开面板窗口（`label = plugin-workshop-panel`，独立 webview 数据目录）；
//! 3. 面板用的回环 HTTP（**手写** `TcpListener`，零新依赖，只绑 `127.0.0.1` 随机端口）；
//! 4. 面板请求装 / 卸插件时，由 Rust 侧下载、校验、落盘（面板自己碰不到文件系统）；
//! 5. 面板自动更新（4 道闸 + 互斥）。
//!
//! M4（AM-0048）起另管上传相关的 8 条端点（全部先过 `x-workshop-key`）：
//! `GET /api/upload-token`、`GET /api/github/session`、`POST /api/github/device/{start,poll}`、
//! `POST /api/github/logout`、`POST /api/blur-guard`、`POST /api/pick-{folders,packages}`。
//! 上传本身（fork → blob → tree → commit → PR）由**面板**拿用户的 GitHub 令牌直接调
//! `api.github.com`（令牌只在登录成功那一刻由 Rust 写 DPAPI 文件，面板要用时凭会话 key 取一次）。
//!
//! 不做什么（写在这里防止后人加）：
//! - **不返回** `apiEnabled`（AC-42-12；这本是 M2 的开关，面板不提示用户去开一个不存在的开关）；
//! - **不做**老 ID 停旧起新（`plugins::LEGACY_ID_ALIASES` 为空）；
//! - **不做**下架 / 维护者直删的面板 UI（takedown 另卡；面板只有上传与「我的提交」）。
//!
//! 硬约束（踩过 / 设计给定）：
//! - 面板窗 label 必须是 `plugin-*` 前缀 → `ipc_guard::win_of` 归 `Win::Plugin` → 恒拒 IPC。
//! - 会话 key 必须是 **`Arc<Mutex<String>>` 的共享值**：守着 socket 的 `PanelState` 与
//!   `PANEL_SERVER` 里那份必须是同一个 Arc 的克隆，否则轮换只改了登记表、跑着的服务照样
//!   认旧 key（AC-42-9 会假过）。写成 `key: String` 就坏了。
//! - 「面板已安装」= `prefs.workshopInstalled` **且** `<data>/workshop/workshop.html` 真在（AC-42-1）。
//! - 换装必须**保留** `<data>/workshop/index-cache.json`（D-03），但 zip 白名单里**不含**它。
//! - sha256 是硬门槛：面板包（`verify_panel_bytes`）与社区件逐文件（`verify_payload`）都缺不得。
//! - 回环服务的 `/api/*` 一律**先鉴权、再校验**，走 `with_key` 这唯一一道门（AC-42-9 / 13）。

use std::io::{Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tauri::{AppHandle, Emitter, Manager};

use crate::plugins;

/* ───────────────────────────── 常量 ───────────────────────────── */

/// 面板元数据（版本 + sha256 + 体积）。
///
/// **走 release 资产、不走 raw 分支**：raw 前面有 CDN（`max-age=300`，查询参数绕不过），
/// 「zip 是新的、meta 是旧的」会让 sha256 硬门槛拒装。meta 与 zip 同在 release v1、同批发布。
pub const PANEL_META_URL: &str =
    "https://github.com/706972745/Manager-Workshop/releases/download/v1/panel-am-meta.json";
/// 面板发布包（GitHub release 资产直链，公开、免登录）。
pub const PANEL_RELEASE_URL: &str =
    "https://github.com/706972745/Manager-Workshop/releases/download/v1/panel-am.zip";

/// 插件中心允许访问的主机：raw（社区件）+ github release 资产链路。
///
/// `static` 而不是 `const`：重定向策略要求名单是 `'static`（闭包必须 `'static`）。
static WORKSHOP_HOSTS: [&str; 4] = [
    "raw.githubusercontent.com",
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
];

/// 面板窗 label：**必须命中 `ipc_guard` 的 `plugin-*` 规则**（→ `Win::Plugin` 恒拒）。
pub const PANEL_LABEL: &str = "plugin-workshop-panel";
/// 面板入口文件名（zip 白名单 + 静态路由 + 「已安装」双信号都用它）。
pub const PANEL_HTML: &str = "workshop.html";
/// 清单缓存文件名（住在 `<data>/workshop/` 里，换装时保留）。
const INDEX_CACHE_NAME: &str = "index-cache.json";
/// 换装用的 staging / 备份目录名（用 `with_file_name` 拼，别用 `with_extension`）。
const STAGING_NAME: &str = "workshop.staging";
const BACKUP_NAME: &str = "workshop.old";

/// 面板包体积上限（20MB）
const PANEL_MAX_BYTES: u64 = 20 * 1024 * 1024;
/// 面板窗尺寸（AC-42-14）
pub(crate) const PANEL_SIZE: (f64, f64) = (1040.0, 900.0);
/// 面板窗最小尺寸（AC-42-14）
pub(crate) const PANEL_MIN_SIZE: (f64, f64) = (760.0, 560.0);
/// 面板自动更新最多 6 小时查一次（文案也按 6h 写，D-09）
pub(crate) const PANEL_CHECK_TTL_SECS: u64 = 6 * 3600;

const INDEX_TIMEOUT: Duration = Duration::from_secs(20);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(180);
/// 清单缓存上限（4 MiB）
const INDEX_CACHE_MAX_BYTES: usize = 4 * 1024 * 1024;
/// `/api/index-cache` 之外的 POST 正文上限（64 KiB）
const POST_BODY_MAX: usize = 64 * 1024;
/// 请求头上限（8 KiB）
const HTTP_HEAD_MAX: usize = 8 * 1024;
/// 单连接读 / 写超时
const HTTP_IO_TIMEOUT: Duration = Duration::from_secs(5);
/// 同时在处理的连接上限
const HTTP_MAX_CONNS: usize = 8;
/// 同时处理的连接计数（`serve_conn` 退出时减回来）
static ACTIVE_CONNS: AtomicUsize = AtomicUsize::new(0);
/// 下载进度事件的最小间隔（≤4 帧/秒）
const PROGRESS_THROTTLE_MS: u64 = 250;
/// 社区件单文件 / 累计上限（防清单塞巨型文件）
const COMMUNITY_FILE_MAX_BYTES: u64 = 64 * 1024 * 1024;
const COMMUNITY_TOTAL_MAX_BYTES: u64 = 128 * 1024 * 1024;
/// 会话失效的统一文案（面板据此识别成「会话失效」，不把服务端原文显示给用户）
const SESSION_EXPIRED_MSG: &str = "面板会话已失效，请重新打开插件中心";

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/* ───────────────────────────── 面板自身 ───────────────────────────── */

/// 面板安装目录：`<data>/workshop`（跟数据根走，随 `am_set_data_root` 迁移）。
pub fn panel_dir_for(data: &Path) -> PathBuf {
    data.join("workshop")
}

/// 清单缓存：`<data>/workshop/index-cache.json`（AC-42-11 要求就在面板目录里）。
pub fn index_cache_path_for(data: &Path) -> PathBuf {
    panel_dir_for(data).join(INDEX_CACHE_NAME)
}

/// 面板状态（`am_workshop_panel_status` 的返回体，camelCase 与 `types.ts` 对齐）
#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
pub struct PanelStatus {
    pub installed: bool,
    pub version: Option<String>,
    pub dir: String,
}

/// 「已安装」双信号（纯函数，AC-42-1）：prefs 标记 **且** `workshop.html` 真在。
///
/// 只看 prefs 会出现「入口在、点开白屏」；只看文件会出现「prefs 没写但面板在」。
pub(crate) fn panel_installed(prefs_flag: bool, has_workshop_html: bool) -> bool {
    prefs_flag && has_workshop_html
}

/// 面板状态：读 prefs + 探文件（**不联网、不改盘**）。
pub fn panel_status_for(data: &Path) -> PanelStatus {
    let dir = panel_dir_for(data);
    let has_html = dir.join(PANEL_HTML).is_file();
    let prefs = crate::read_ui_prefs_at(data);
    PanelStatus {
        installed: panel_installed(prefs.workshop_installed, has_html),
        version: prefs.workshop_panel_version.clone(),
        dir: dir.to_string_lossy().to_string(),
    }
}

/* ───────────────────────────── 面板元数据与校验 ───────────────────────────── */

/// 面板元数据（`panel-am-meta.json`）
#[derive(Deserialize, Debug, Clone, Default)]
pub(crate) struct PanelMeta {
    #[serde(default)]
    pub(crate) version: Option<String>,
    #[serde(default)]
    pub(crate) sha256: Option<String>,
    #[serde(default)]
    pub(crate) size: Option<u64>,
}

/// 解析面板元数据（字节 → 结构）。非 JSON / 字段类型不对都给人话错误。
fn parse_panel_meta(bytes: &[u8]) -> Result<PanelMeta, String> {
    serde_json::from_slice::<PanelMeta>(bytes)
        .map_err(|e| format!("面板元数据（panel-am-meta.json）格式不对：{e}"))
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    format!("{:x}", h.finalize())
}

/// 面板包校验（纯函数，AC-42-2 / 3）：返回版本号。
///
/// 顺序：sha 形式（缺失 / 短 / 非 hex → 拒）→ 超 20MB → `meta.size` >0 且不符 → sha 不符
/// → version 非空。一个字节都不写、不碰 prefs。
pub(crate) fn verify_panel_bytes(meta: &PanelMeta, bytes: &[u8]) -> Result<String, String> {
    let want = meta
        .sha256
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    if want.len() != 64 || !want.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(
            "面板元数据（panel-am-meta.json）缺少有效的 sha256 —— 拒绝安装未经校验的面板包"
                .to_string(),
        );
    }
    let len = bytes.len() as u64;
    if len > PANEL_MAX_BYTES {
        return Err(format!(
            "面板包太大（{len} 字节，上限 {PANEL_MAX_BYTES} 字节）"
        ));
    }
    if let Some(size) = meta.size {
        if size > 0 && size != len {
            return Err(format!("面板包大小不符（期望 {size}，实际 {len}）"));
        }
    }
    let got = sha256_hex(bytes);
    if got != want {
        return Err(format!(
            "面板包 sha256 校验失败（期望 {want}，实际 {got}）"
        ));
    }
    let version = meta
        .version
        .as_deref()
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    if version.is_empty() {
        return Err("面板元数据缺少版本号（version）—— 装上去也不知道装的是哪一版".to_string());
    }
    Ok(version)
}

/* ───────────────────────────── 进度事件 ───────────────────────────── */

/// 下载进度事件载荷（`workshop:progress`，**只有**这三个字段：没有 FM 的 percent / error）
#[derive(Clone, Serialize, Debug)]
struct PanelProgress {
    phase: String,
    received: u64,
    total: u64,
}

/// 最后一帧（`done`）：`received === total === 实际字节数`（D-15 的口径，抽成纯函数便于单测）。
fn progress_last_frame(n: u64) -> PanelProgress {
    PanelProgress {
        phase: "done".to_string(),
        received: n,
        total: n,
    }
}

/// 发一帧进度；`app == None` 时**什么都不做**（单测走这条，不许 panic）。
fn emit_progress_frame(app: Option<&AppHandle>, p: &PanelProgress) {
    if let Some(a) = app {
        let _ = a.emit("workshop:progress", p.clone());
    }
}

fn emit_progress(app: Option<&AppHandle>, phase: &str, received: u64, total: u64) {
    emit_progress_frame(
        app,
        &PanelProgress {
            phase: phase.to_string(),
            received,
            total,
        },
    );
}

/* ───────────────────────────── 网络（阻塞客户端） ───────────────────────────── */

/// 白名单复检（唯一出处是 `plugins::check_host_in`，别在这儿再写一份）。
fn check_host(url: &str) -> Result<(), String> {
    plugins::check_host_in(url, &WORKSHOP_HOSTS)
}

/// 逐跳复检重定向落点的策略（`Policy::limited(n)` 只管跳几次、不管跳到哪去）。
fn redirect_policy() -> reqwest::redirect::Policy {
    plugins::redirect_policy_for(&WORKSHOP_HOSTS)
}

fn blocking_client(timeout: Duration) -> Result<reqwest::blocking::Client, String> {
    reqwest::blocking::Client::builder()
        .user_agent(crate::update::UA)
        .timeout(timeout)
        .redirect(redirect_policy())
        .build()
        .map_err(|e| format!("创建下载客户端失败：{e}"))
}

/// 取一个白名单地址的字节（先过 host 白名单，再看 HTTP 状态）。
fn get_bytes(url: &str, timeout: Duration) -> Result<Vec<u8>, String> {
    check_host(url)?;
    let client = blocking_client(timeout)?;
    let res = client
        .get(url)
        .send()
        .map_err(|e| format!("请求 {url} 失败：{e}"))?;
    if !res.status().is_success() {
        return Err(format!("{url} 返回 HTTP {}", res.status().as_u16()));
    }
    res.bytes()
        .map(|b| b.to_vec())
        .map_err(|e| format!("读取 {url} 的响应失败：{e}"))
}

fn fetch_panel_meta() -> Result<PanelMeta, String> {
    let bytes = get_bytes(PANEL_META_URL, INDEX_TIMEOUT)?;
    parse_panel_meta(&bytes)
}

/// 下载循环的「已下载 > 上限」判据（纯函数，AC-42-3）。
fn download_cap_check(received: u64, limit: u64) -> Result<(), String> {
    if received > limit {
        Err(format!("下载超过上限（{received} > {limit}）"))
    } else {
        Ok(())
    }
}

/// 流式下载面板包：边下边发进度（≥250ms 一帧），超 20MB 立即中止。
fn download_panel_bytes(
    url: &str,
    total_hint: u64,
    app: Option<&AppHandle>,
) -> Result<Vec<u8>, String> {
    check_host(url)?;
    let client = blocking_client(DOWNLOAD_TIMEOUT)?;
    let mut resp = client
        .get(url)
        .send()
        .and_then(|r| r.error_for_status())
        .map_err(|e| format!("下载面板包失败：{e}（检查网络后重试）"))?;
    // 服务端给的长度优先；拿不到就退回元数据里的 size
    let total = resp.content_length().unwrap_or(total_hint);
    let mut bytes: Vec<u8> = Vec::with_capacity(total.min(PANEL_MAX_BYTES) as usize);
    let mut received: u64 = 0;
    let mut last_emit = Instant::now();
    let mut buf = [0u8; 65536];
    loop {
        let n = resp.read(&mut buf).map_err(|e| format!("下载中断：{e}"))?;
        if n == 0 {
            break;
        }
        received += n as u64;
        download_cap_check(received, PANEL_MAX_BYTES).map_err(|_| {
            format!("面板包太大（已下载 {received} 字节，上限 {PANEL_MAX_BYTES} 字节）")
        })?;
        bytes.extend_from_slice(&buf[..n]);
        if last_emit.elapsed() >= Duration::from_millis(PROGRESS_THROTTLE_MS) {
            emit_progress(app, "download", received, total);
            last_emit = Instant::now();
        }
    }
    Ok(bytes)
}

/* ───────────────────────────── 面板安装 / 卸载 ───────────────────────────── */

/// 校验通过后的安装（「手动下载」与「自动更新」共用同一条校验路径）。
///
/// 顺序：校验 → 解包换装 → 写 prefs（`workshopInstalled` / `workshopPanelVersion`）→ 最后一帧。
/// 任何一步失败：**零落盘 / 不写 prefs**。
pub(crate) fn install_panel_from_bytes(
    app: Option<&AppHandle>,
    data: &Path,
    meta: &PanelMeta,
    bytes: &[u8],
) -> Result<String, String> {
    let version = verify_panel_bytes(meta, bytes)?;
    let n = bytes.len() as u64;
    emit_progress(app, "extract", 0, n);
    let dir = panel_dir_for(data);
    extract_panel_zip(bytes, &dir)?;
    crate::update_ui_prefs(data, |p| {
        p.workshop_installed = true;
        p.workshop_panel_version = Some(version.clone());
        Ok(())
    })?;
    emit_progress_frame(app, &progress_last_frame(n));
    crate::log_runtime_opt(&format!(
        "[workshop] 插件中心面板已安装：v{version} → {}",
        dir.display()
    ));
    Ok(version)
}

/// 下载并安装面板（**同步**，入口由 `spawn_blocking` 包）。
pub fn download_panel(app: &AppHandle, data: &Path) -> Result<String, String> {
    let meta = fetch_panel_meta()?;
    let total_hint = meta.size.unwrap_or(0);
    emit_progress(Some(app), "download", 0, total_hint);
    let bytes = download_panel_bytes(PANEL_RELEASE_URL, total_hint, Some(app))?;
    emit_progress(Some(app), "download", bytes.len() as u64, total_hint);
    install_panel_from_bytes(Some(app), data, &meta, &bytes)
}

/// 卸载面板（AC-42-6）：关窗 → 作废会话 key → 删 `<data>/workshop`（含缓存）→ 清 prefs。
pub fn uninstall_panel(app: &AppHandle, data: &Path) -> Result<PanelStatus, String> {
    if let Some(win) = app.get_webview_window(PANEL_LABEL) {
        let _ = win.close();
    }
    invalidate_session_key();
    uninstall_panel_files(data)
}

/// 卸载的「文件 + prefs」部分（抽出来给单测：`AppHandle` 在单测里造不出来）。
fn uninstall_panel_files(data: &Path) -> Result<PanelStatus, String> {
    let dir = panel_dir_for(data);
    if dir.exists() {
        std::fs::remove_dir_all(&dir).map_err(|e| format!("删除插件中心面板目录失败：{e}"))?;
    }
    crate::update_ui_prefs(data, |p| {
        p.workshop_installed = false;
        p.workshop_panel_version = None;
        // 重装后要重新导览（D-16）
        p.workshop_tour_done = false;
        Ok(())
    })?;
    crate::log_runtime_opt("[workshop] 已卸载插件中心面板");
    Ok(panel_status_for(data))
}

/* ───────────────────────────── 解包与换装 ───────────────────────────── */

/// 解包面板包：只允许 `workshop.html` 与 `assets/*`（其余一律拒，不静默跳过）。
///
/// 流程：解到 staging（任何一步失败先清 staging）→ 换装（旧目录挪备份 → 新目录上位 →
/// 删备份；rename 失败回滚旧目录）→ 成功后**恢复** `index-cache.json`（D-03）。
pub(crate) fn extract_panel_zip(bytes: &[u8], dir: &Path) -> Result<(), String> {
    let staging = dir.with_file_name(STAGING_NAME);
    let _ = std::fs::remove_dir_all(&staging);
    if let Err(e) = unpack_panel_zip_into(bytes, &staging) {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(e);
    }
    // 换装前把清单缓存读进内存（staging 里不会有它）
    let cache = std::fs::read(dir.join(INDEX_CACHE_NAME))
        .ok()
        .filter(|b| !b.is_empty() && b.len() <= INDEX_CACHE_MAX_BYTES);
    swap_panel_dirs(&staging, dir, cache.as_deref(), &|from, to| {
        std::fs::rename(from, to)
    })
}

/// 把 zip 解到 `staging`（白名单 + 体积 + 必须有 `workshop.html`）。
fn unpack_panel_zip_into(bytes: &[u8], staging: &Path) -> Result<(), String> {
    let cursor = std::io::Cursor::new(bytes);
    let mut z = zip::ZipArchive::new(cursor).map_err(|e| format!("面板包不是有效 zip：{e}"))?;
    std::fs::create_dir_all(staging).map_err(|e| format!("建解包临时目录失败：{e}"))?;
    let mut total: u64 = 0;
    for i in 0..z.len() {
        let mut entry = z.by_index(i).map_err(|e| format!("读面板包目录失败：{e}"))?;
        let name = entry.name().to_string();
        if entry.is_dir() {
            continue;
        }
        let allowed = name == PANEL_HTML || name.starts_with("assets/");
        if !allowed {
            return Err(format!("面板包里有不该有的文件：{name}"));
        }
        if !plugins::is_safe_rel_path(&name) {
            return Err(format!("面板包里有越界路径，已拒绝：{name}"));
        }
        total = total.saturating_add(entry.size());
        if total > PANEL_MAX_BYTES {
            return Err("面板包解压后超过体积上限".to_string());
        }
        let out = staging.join(&name);
        if let Some(p) = out.parent() {
            std::fs::create_dir_all(p).map_err(|e| format!("建目录失败：{e}"))?;
        }
        let mut buf: Vec<u8> = Vec::with_capacity((entry.size() as usize).min(8 * 1024 * 1024));
        entry
            .read_to_end(&mut buf)
            .map_err(|e| format!("读面板包条目失败：{e}"))?;
        std::fs::write(&out, &buf).map_err(|e| format!("写 {} 失败：{e}", out.display()))?;
    }
    if !staging.join(PANEL_HTML).is_file() {
        return Err("面板包里没有 workshop.html".to_string());
    }
    Ok(())
}

/// 换装本体（`rename` 注入，便于单测回滚分支）。
///
/// staging → 备份旧目录 → rename 上位 → 删备份；上位失败就回滚旧目录。
/// 成功后把 `cache` 写回新目录的 `index-cache.json`。
fn swap_panel_dirs(
    staging: &Path,
    dir: &Path,
    cache: Option<&[u8]>,
    rename: &dyn Fn(&Path, &Path) -> std::io::Result<()>,
) -> Result<(), String> {
    let backup = dir.with_file_name(BACKUP_NAME);
    let _ = std::fs::remove_dir_all(&backup);
    let had_old = dir.exists();
    if had_old {
        rename(dir, &backup).map_err(|e| format!("替换旧面板失败：{e}"))?;
    }
    if let Err(e) = rename(staging, dir) {
        // 回滚：把旧目录挪回来（旧面板必须还能打开）
        if had_old && backup.exists() {
            let _ = rename(&backup, dir);
        }
        let _ = std::fs::remove_dir_all(staging);
        return Err(format!("安装新面板失败：{e}"));
    }
    let _ = std::fs::remove_dir_all(&backup);
    if let Some(bytes) = cache {
        let cache_path = dir.join(INDEX_CACHE_NAME);
        if std::fs::write(&cache_path, bytes).is_err() {
            crate::log_runtime_opt("[workshop] 换装后写回清单缓存失败（下次打开重新拉一份）");
        }
    }
    Ok(())
}

/* ───────────────────────────── 自动更新 ───────────────────────────── */

/// 面板自动更新的结果。**失败也走 `Ok`**（`error` 带原因，前端静默）。
#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct PanelUpdateOutcome {
    /// 这次是否真的联网查了（开关关 / 没装 / 6h 内 / 有一次在跑 → false）
    pub checked: bool,
    pub updated: bool,
    pub from: Option<String>,
    pub to: Option<String>,
    /// 当前生效版本（未更新时等于 `from`）
    pub version: Option<String>,
    /// 失败原因（只写诊断，不弹窗）
    pub error: Option<String>,
}

/// 面板自动更新是否正在跑（in-flight 互斥）
static PANEL_UPDATE_BUSY: AtomicBool = AtomicBool::new(false);

/// 抢到锁之后的解铃人：任何 `return` 都会走 `Drop`，不会留下永远为 true 的锁。
struct PanelUpdateGuard;

impl Drop for PanelUpdateGuard {
    fn drop(&mut self) {
        PANEL_UPDATE_BUSY.store(false, Ordering::Release);
    }
}

/// 抢 in-flight 锁：抢到返回 guard（drop 即解锁），抢不到返回 `None`。
fn acquire_panel_update() -> Option<PanelUpdateGuard> {
    PANEL_UPDATE_BUSY
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .ok()
        .map(|_| PanelUpdateGuard)
}

/// 闸门①②③（纯函数，可单测）：开关开 **且** 面板已装 **且** 距上次检查 ≥ TTL。
pub(crate) fn autoupdate_should_check(
    auto: bool,
    installed: bool,
    last: u64,
    now: u64,
    ttl: u64,
) -> bool {
    auto && installed && now.saturating_sub(last) >= ttl
}

/// 版本比较（纯函数）：远端不解析 → false；本机缺失 / 解析不出 → true（宁可重装）。
pub(crate) fn panel_is_newer(remote: &str, local: Option<&str>) -> bool {
    match (
        crate::update::parse_version(remote),
        local.and_then(crate::update::parse_version),
    ) {
        (Some(r), Some(l)) => r > l,
        (Some(_), None) => true,
        _ => false,
    }
}

fn initial_outcome(current: Option<&str>) -> PanelUpdateOutcome {
    PanelUpdateOutcome {
        checked: false,
        updated: false,
        from: current.map(str::to_string),
        to: None,
        version: current.map(str::to_string),
        error: None,
    }
}

fn write_panel_checked_at(data: &Path, now: u64) -> Result<(), String> {
    crate::update_ui_prefs(data, |p| {
        p.panel_update_checked_at = now;
        Ok(())
    })
    .map(|_| ())
}

/// 面板自动更新：4 道闸 + 互斥（D-09）。
///
/// ① 开关关 → 不联网；② 面板没装 → 不联网；③ 6h 内查过 → 不联网；
/// ④ 互斥（抢不到 → `checked:false` 且**不写任何 prefs**，判断在所有写操作之前）。
/// 远端不更新 → 写检查时间；远端更大 → 装成功才写时间、并关掉旧面板窗口；
/// 装失败**不写**时间（下次启动再试）。
pub fn panel_autoupdate(app: &AppHandle, data: &Path) -> Result<PanelUpdateOutcome, String> {
    let prefs = crate::read_ui_prefs_at(data);
    let st = panel_status_for(data);
    let mut out = initial_outcome(st.version.as_deref());
    let now = unix_now();
    if !autoupdate_should_check(
        prefs.plugin_center_auto_update,
        st.installed,
        prefs.panel_update_checked_at,
        now,
        PANEL_CHECK_TTL_SECS,
    ) {
        return Ok(out);
    }
    let Some(_guard) = acquire_panel_update() else {
        return Ok(out);
    };
    out.checked = true;

    let meta = match fetch_panel_meta() {
        Ok(m) => m,
        Err(e) => {
            crate::log_runtime_opt(&format!("[workshop] 面板自动更新：取元数据失败 {e}"));
            out.error = Some(e);
            return Ok(out);
        }
    };
    let remote = meta.version.clone().unwrap_or_default();
    if !panel_is_newer(&remote, st.version.as_deref()) {
        let _ = write_panel_checked_at(data, now);
        return Ok(out);
    }

    let total_hint = meta.size.unwrap_or(0);
    emit_progress(Some(app), "download", 0, total_hint);
    let result = download_panel_bytes(PANEL_RELEASE_URL, total_hint, Some(app)).and_then(|bytes| {
        emit_progress(Some(app), "download", bytes.len() as u64, total_hint);
        install_panel_from_bytes(Some(app), data, &meta, &bytes)
    });
    match result {
        Ok(v) => {
            let _ = write_panel_checked_at(data, now);
            out.updated = true;
            out.to = Some(v.clone());
            out.version = Some(v.clone());
            // 面板窗口里跑的还是旧 JS（失焦即藏时它还在）→ 关掉，下次点入口重新加载新资产
            if let Some(win) = app.get_webview_window(PANEL_LABEL) {
                let _ = win.close();
            }
            crate::log_runtime_opt(&format!(
                "[workshop] 面板已自动更新：v{} → {v}",
                st.version.as_deref().unwrap_or("?")
            ));
            Ok(out)
        }
        Err(e) => {
            // 装失败不写 panelUpdateCheckedAt：下次启动再试一次
            crate::log_runtime_opt(&format!("[workshop] 面板自动更新失败：{e}"));
            out.error = Some(e);
            Ok(out)
        }
    }
}

/* ───────────────────────────── 插件安装（官方件 / 社区件） ───────────────────────────── */

/// 社区件的逐文件清单项（`/api/install` 的 `files[]`）
#[derive(Deserialize, Clone, Debug)]
pub struct WorkshopFile {
    pub path: String,
    pub sha256: String,
    pub url: String,
    #[serde(default)]
    pub size: u64,
}

/// 安装结果（面板与主窗共用一份形状）
#[derive(Serialize, Clone, Debug)]
pub struct InstallOutcome {
    pub id: String,
    pub name: String,
    pub version: String,
    pub files: usize,
    pub dir: String,
}

/// 面板发来的安装请求
#[derive(Deserialize)]
struct InstallBody {
    id: String,
    /// `official` = release zip 直链；`community` = 逐文件清单
    kind: String,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    dir: Option<String>,
    #[serde(default)]
    files: Vec<WorkshopFile>,
    #[serde(default)]
    permissions: Vec<String>,
}

/// registry 的目录名只当「名字」看：窄字符集、≤120、不以 `.` 开头。
fn safe_dir_name(dir: &str) -> bool {
    !dir.is_empty()
        && dir.len() <= 120
        && dir
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        && !dir.starts_with('.')
}

/// registry 的 `dir` 字段合法性（**只校验不采用**，见差异 A5）。
///
/// 任意一段含 `..` 或等于 `.` → 拒；含 `\` 或 `:` → 拒；末段必须过 `safe_dir_name`。
fn dir_name_of(dir: &str) -> Option<&str> {
    let trimmed = dir.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.contains('\\') || trimmed.contains(':') {
        return None;
    }
    for seg in trimmed.split('/') {
        if seg.contains("..") || seg == "." {
            return None;
        }
    }
    let last = trimmed.rsplit('/').next().unwrap_or("").trim();
    if last.is_empty() || !safe_dir_name(last) {
        return None;
    }
    Some(last)
}

/// 社区件单条的 sha256 硬门槛（纯函数，AC-42-17）。
fn verify_payload(f: &WorkshopFile, bytes: &[u8]) -> Result<(), String> {
    let want = f.sha256.trim().to_ascii_lowercase();
    if want.len() != 64 || !want.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(format!(
            "清单里的 {} 没有合法的 sha256（缺失或格式不对），已拒绝安装",
            f.path
        ));
    }
    let got = sha256_hex(bytes);
    if got != want {
        return Err(format!(
            "sha256 校验失败：{}（期望 {want}，实际 {got}）",
            f.path
        ));
    }
    if f.size > 0 && bytes.len() as u64 != f.size {
        return Err(format!(
            "大小不符：{}（期望 {}，实际 {}）",
            f.path,
            f.size,
            bytes.len()
        ));
    }
    Ok(())
}

/// 先全量校验、全过才写（all-or-nothing）；**跳过 `PLUGIN_DATA_FILES`**（AC-42-19）。
///
/// 第一遍：清单里每个文件都在 payloads 里且过 `verify_payload`；payloads 里不许有
/// 清单没声明的文件；所有路径必须安全。第二遍才落盘。
fn verify_and_write(
    target: &Path,
    files: &[WorkshopFile],
    payloads: &[(String, Vec<u8>)],
) -> Result<(), String> {
    for f in files {
        let bytes = payloads
            .iter()
            .find(|(p, _)| *p == f.path)
            .map(|(_, b)| b.as_slice())
            .ok_or_else(|| format!("清单与下载结果对不上：{}", f.path))?;
        verify_payload(f, bytes)?;
    }
    for (rel, _) in payloads {
        if !files.iter().any(|f| f.path == *rel) {
            return Err(format!(
                "下载结果里有清单没声明的文件，已拒绝安装：{rel}"
            ));
        }
        if !plugins::is_safe_rel_path(rel) {
            return Err(format!("越界路径，已拒绝安装：{rel}"));
        }
    }
    for (rel, data) in payloads {
        // 用户自己的数据文件：不写也不删（AC-42-19）
        if plugins::PLUGIN_DATA_FILES.contains(&rel.as_str()) {
            continue;
        }
        let out = target.join(rel);
        if let Some(p) = out.parent() {
            std::fs::create_dir_all(p).map_err(|e| format!("建目录失败：{e}"))?;
        }
        std::fs::write(&out, data).map_err(|e| format!("写 {} 失败：{e}", out.display()))?;
    }
    Ok(())
}

/// 写盘前的清单一致性硬闸（纯函数，AC-42-18）：失败**零字节落盘**。
///
/// ① 必须能解析成运行时清单；② `manifest.id` 必须等于请求 id；③ `apiLevel` ≤ 当前；
/// ④ `entry` 必须在包里；⑤ 声明的权限与清单实际申请一致（清单没写权限时跳过比对）。
fn validate_community_payload(
    id: &str,
    declared_perms: &[String],
    payloads: &[(String, Vec<u8>)],
) -> Result<(), String> {
    let bytes = payloads
        .iter()
        .find(|(p, _)| p == "plugin.json" || p.ends_with("/plugin.json"))
        .map(|(_, b)| b.as_slice())
        .ok_or_else(|| "插件包里没有 plugin.json".to_string())?;
    let m = plugins::parse_manifest_bytes(bytes)?;
    if m.id != id {
        return Err(format!(
            "插件包清单的 id 是「{}」，与要安装的「{id}」不一致，已拒绝安装",
            m.id
        ));
    }
    if m.api_level > plugins::API_LEVEL {
        return Err(format!(
            "这个插件要求 API 级别 {}，当前软件只支持 {}，请升级 AssetManager",
            m.api_level,
            plugins::API_LEVEL
        ));
    }
    if !payloads.iter().any(|(p, _)| p == &m.entry) {
        return Err(format!(
            "入口脚本「{}」不在插件包里，装了也跑不起来，已拒绝安装",
            m.entry
        ));
    }
    let norm = |v: &[String]| -> Vec<String> {
        let mut x: Vec<String> = v
            .iter()
            .filter(|s| !s.trim().is_empty())
            .cloned()
            .collect();
        x.sort();
        x.dedup();
        x
    };
    let want = norm(declared_perms);
    let got = norm(&m.permissions);
    if !want.is_empty() && want != got {
        return Err(format!(
            "清单声称的权限 {want:?} 与插件包实际申请的 {got:?} 不一致，已拒绝安装"
        ));
    }
    Ok(())
}

fn read_installed_identity(dir: &Path) -> (String, String) {
    let Ok(text) = std::fs::read_to_string(dir.join("plugin.json")) else {
        return (String::new(), String::new());
    };
    let Ok(v) = serde_json::from_str::<Value>(&text) else {
        return (String::new(), String::new());
    };
    (
        v.get("name")
            .and_then(|x| x.as_str())
            .unwrap_or_default()
            .to_string(),
        v.get("version")
            .and_then(|x| x.as_str())
            .unwrap_or_default()
            .to_string(),
    )
}

/// 官方件安装（网络）：**先过白名单**（非白名单直接 Err，一个请求都不发）→ 下载 → 落地。
fn install_official(data: &Path, url: &str) -> Result<InstallOutcome, String> {
    check_host(url).map_err(|e| format!("这个地址不在插件中心的白名单里：{e}"))?;
    let bytes = get_bytes(url, DOWNLOAD_TIMEOUT)?;
    install_official_from_bytes(data, &bytes)
}

/// 官方件落地（**不联网**，单测喂字节）：临时 zip → `plugins::install_zip_into` → 删临时文件。
///
/// **无论成败都删临时文件**；装完热重启在跑的实例（「装 ≠ 启」：不写 `pluginsEnabled`）。
pub(crate) fn install_official_from_bytes(
    data: &Path,
    bytes: &[u8],
) -> Result<InstallOutcome, String> {
    let tmp = std::env::temp_dir().join(format!(
        "assetmanager-plugin-{}-{}.zip",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let result = (|| -> Result<InstallOutcome, String> {
        std::fs::write(&tmp, bytes).map_err(|e| format!("写临时文件失败：{e}"))?;
        let out = plugins::install_zip_into(&tmp, &plugins::plugins_dir_for(data))?;
        Ok(InstallOutcome {
            id: out.id,
            name: out.name,
            version: out.version,
            files: 0,
            dir: out.dir,
        })
    })();
    let _ = std::fs::remove_file(&tmp);
    let outcome = result?;
    plugins::invalidate_resolve_cache();
    plugins::restart_if_running(data, &outcome.id);
    Ok(outcome)
}

/// 社区件安装（网络）：逐文件下载（单文件 ≤64MiB / 累计 ≤128MiB）→ 落地。
fn install_community(
    data: &Path,
    id: &str,
    dir: &str,
    files: Vec<WorkshopFile>,
    declared_perms: &[String],
) -> Result<InstallOutcome, String> {
    let id = plugins::sanitize_plugin_id(id)?;
    // registry 的 dir **只校验不采用**（落盘目录恒为 <data>/plugins/<id>，差异 A5）
    if dir_name_of(dir).is_none() {
        return Err(format!("registry 目录名不合法：{dir:?}"));
    }
    if files.is_empty() {
        return Err("清单里没有文件，拒绝安装".to_string());
    }
    if !files
        .iter()
        .any(|f| f.path == "plugin.json" || f.path.ends_with("/plugin.json"))
    {
        return Err("清单里没有 plugin.json —— 这不是完整的插件包".to_string());
    }
    let mut payloads: Vec<(String, Vec<u8>)> = Vec::with_capacity(files.len());
    let mut total: u64 = 0;
    for f in &files {
        if !plugins::is_safe_rel_path(&f.path) {
            return Err(format!("越界路径，已拒绝安装：{}", f.path));
        }
        let bytes = get_bytes(&f.url, DOWNLOAD_TIMEOUT)?;
        let len = bytes.len() as u64;
        if len > COMMUNITY_FILE_MAX_BYTES {
            return Err(format!(
                "文件太大，已拒绝安装：{}（{len} 字节，单文件上限 {COMMUNITY_FILE_MAX_BYTES}）",
                f.path
            ));
        }
        total = total.saturating_add(len);
        if total > COMMUNITY_TOTAL_MAX_BYTES {
            return Err("插件文件总大小超过上限（128 MB），已拒绝安装".to_string());
        }
        payloads.push((f.path.clone(), bytes));
    }
    install_community_payloads(data, &id, dir, &files, declared_perms, payloads)
}

/// 社区件校验 + 落盘（**不联网**，单测直接喂 payloads）。
///
/// 写入目录 = `plugins::install_dir_for(<data>/plugins, id)`（同 id 原地覆盖，不新建第二个）；
/// `verify_and_write` 跳过数据文件；**不写 `pluginsEnabled`、不 `enable`**（装 ≠ 启，AC-42-21）。
pub(crate) fn install_community_payloads(
    data: &Path,
    id: &str,
    dir: &str,
    files: &[WorkshopFile],
    declared_perms: &[String],
    payloads: Vec<(String, Vec<u8>)>,
) -> Result<InstallOutcome, String> {
    let id = plugins::sanitize_plugin_id(id)?;
    if dir_name_of(dir).is_none() {
        return Err(format!("registry 目录名不合法：{dir:?}"));
    }
    if files.is_empty() {
        return Err("清单里没有文件，拒绝安装".to_string());
    }
    if !files
        .iter()
        .any(|f| f.path == "plugin.json" || f.path.ends_with("/plugin.json"))
    {
        return Err("清单里没有 plugin.json —— 这不是完整的插件包".to_string());
    }
    // 清单硬闸（写盘之前判「这是不是能跑的插件包」）
    validate_community_payload(&id, declared_perms, &payloads)?;
    let base = plugins::plugins_dir_for(data);
    let target = plugins::install_dir_for(&base, &id);
    let count = payloads.len();
    verify_and_write(&target, files, &payloads)?;
    plugins::invalidate_resolve_cache();
    plugins::restart_if_running(data, &id);
    let (name, version) = read_installed_identity(&target);
    Ok(InstallOutcome {
        id,
        name,
        version,
        files: count,
        dir: target.to_string_lossy().to_string(),
    })
}

/* ───────────────────────────── 会话与回环服务 ───────────────────────────── */

/// 回环服务状态（会话 key 共享可变 → 轮换 = 改内层 String）。
pub(crate) struct PanelState {
    /// ⚠ 必须是**共享可变**：守着 socket 的这份与 `PANEL_SERVER` 里那份是同一个 Arc
    pub(crate) key: Arc<Mutex<String>>,
    /// 面板目录（静态文件根）
    pub(crate) dir: PathBuf,
    /// 数据目录（清单缓存 / 插件根 / prefs）
    pub(crate) data: PathBuf,
    /// 生产恒 `Some`；单测传 `None`（跳过 emit / open-url）
    pub(crate) app: Option<AppHandle>,
}

/// 一个跑着的面板服务的登记项（`key` 是同一个 Arc 的克隆，不是拷贝）
struct PanelServerInfo {
    port: u16,
    key: Arc<Mutex<String>>,
    stop: Arc<AtomicBool>,
    /// 这扇服务服务的是哪个面板目录：数据根换过（`am_set_data_root`）就得重起 ——
    /// 否则它会拿旧目录的 `workshop.html` 与旧数据目录答新会话（面板里看到的插件
    /// 清单和设置页对不上）。
    dir: PathBuf,
}

static PANEL_SERVER: OnceLock<Mutex<Option<PanelServerInfo>>> = OnceLock::new();

/// 换一个随机 key 写进共享 Arc 并返回新值
fn rotate_key_in(cell: &Mutex<String>) -> String {
    let fresh = random_hex32();
    *cell.lock().unwrap_or_else(|e| e.into_inner()) = fresh.clone();
    fresh
}

/// 轮换会话 key（**写共享 Arc**，跑着的服务立刻只认新 key）
fn rotate_session_key() -> Option<String> {
    let cell = PANEL_SERVER.get()?;
    let g = cell.lock().unwrap_or_else(|e| e.into_inner());
    let info = g.as_ref()?;
    Some(rotate_key_in(&info.key))
}

/// 作废当前会话 key（面板窗销毁时调；旧 key 立刻 401）。
pub(crate) fn invalidate_session_key() {
    let _ = rotate_session_key();
}

/// 面板窗被销毁：作废旧会话 key（AC-42-9）。
pub(crate) fn panel_window_destroyed() {
    invalidate_session_key();
}

/// 绑回环随机端口（**只 127.0.0.1**，端口由系统分配）。
fn bind_panel_listener() -> Result<TcpListener, String> {
    TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).map_err(|e| format!("绑定 127.0.0.1 失败：{e}"))
}

/// 起服务（只该在 `next_session` 里调）：bind → accept 线程 → 记 port/key。
fn spawn_panel_server(state: PanelState) -> Result<PanelServerInfo, String> {
    let listener = bind_panel_listener()?;
    let port = listener
        .local_addr()
        .map_err(|e| format!("读取监听地址失败：{e}"))?
        .port();
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("设置非阻塞监听失败：{e}"))?;
    let stop = Arc::new(AtomicBool::new(false));
    let key = Arc::clone(&state.key);
    let dir = state.dir.clone();
    let shared: Arc<PanelState> = Arc::new(state);
    let stop_for_thread = Arc::clone(&stop);
    let state_for_thread = Arc::clone(&shared);
    std::thread::Builder::new()
        .name("workshop-http".to_string())
        .spawn(move || accept_loop(listener, state_for_thread, stop_for_thread))
        .map_err(|e| format!("起面板服务线程失败：{e}"))?;
    crate::log_runtime_opt(&format!(
        "[workshop] 面板服务已监听 http://127.0.0.1:{port}/"
    ));
    Ok(PanelServerInfo {
        port,
        key,
        stop,
        dir,
    })
}

/// 停服务并清 `PANEL_SERVER`（只给退出 / 测试用，见 D-05）。
pub(crate) fn stop_panel_server() {
    let cell = PANEL_SERVER.get_or_init(|| Mutex::new(None));
    let mut g = cell.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(info) = g.take() {
        info.stop.store(true, Ordering::SeqCst);
    }
}

/// 取当前会话：没有就起服务（用 `state.key` 当前值）；有就**轮换** key（写共享 Arc）。
pub(crate) fn next_session(state: PanelState) -> Result<(u16, String), String> {
    let cell = PANEL_SERVER.get_or_init(|| Mutex::new(None));
    let mut guard = cell.lock().unwrap_or_else(|e| e.into_inner());
    match guard.as_ref().map(|i| i.dir == state.dir) {
        // 同一份面板目录 → 复用端口，只轮换 key
        Some(true) => {
            let info = guard.as_ref().expect("上面刚查过");
            let port = info.port;
            let key = rotate_key_in(&info.key);
            return Ok((port, key));
        }
        // 数据根换过 → 停掉旧服务，用新目录重起一扇（端口与 key 都会换）
        Some(false) => {
            if let Some(info) = guard.take() {
                info.stop.store(true, Ordering::SeqCst);
            }
        }
        None => {}
    }
    let info = spawn_panel_server(state)?;
    let port = info.port;
    let key = info
        .key
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    *guard = Some(info);
    Ok((port, key))
}

/// 32 位小写十六进制随机串（会话 key）。
///
/// Windows 走 `BCryptGenRandom`（`Cargo.toml` 没有 `rand`，见 D-06）；失败或非 Windows
/// 回退到「时间纳秒 + pid + 进程内计数 + 栈地址」的 sha256 前 16 字节。
pub(crate) fn random_hex32() -> String {
    #[cfg(windows)]
    {
        if let Some(s) = win_random_hex32() {
            return s;
        }
    }
    fallback_hex32()
}

#[cfg(windows)]
fn win_random_hex32() -> Option<String> {
    #[link(name = "bcrypt")]
    extern "system" {
        fn BCryptGenRandom(
            h: *mut core::ffi::c_void,
            buf: *mut u8,
            len: u32,
            flags: u32,
        ) -> i32;
    }
    const BCRYPT_USE_SYSTEM_PREFERRED_RNG: u32 = 0x0000_0002;
    let mut buf = [0u8; 16];
    let status = unsafe {
        BCryptGenRandom(
            std::ptr::null_mut(),
            buf.as_mut_ptr(),
            buf.len() as u32,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    };
    if status == 0 {
        Some(hex_bytes(&buf))
    } else {
        None
    }
}

fn hex_bytes(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn fallback_hex32() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let local = 0u8;
    let addr = &local as *const u8 as usize;
    let mut h = Sha256::new();
    h.update(nanos.to_le_bytes());
    h.update(std::process::id().to_le_bytes());
    h.update(n.to_le_bytes());
    h.update(addr.to_le_bytes());
    let digest = h.finalize();
    hex_bytes(&digest[..16])
}

/// 常数时间比较（逐字节异或累加；长度不等直接 false）
fn const_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff: u8 = 0;
    for i in 0..a.len() {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

/* ───────────────────────────── HTTP 请求 / 响应 ───────────────────────────── */

pub(crate) struct HttpRequest {
    pub(crate) method: String,
    /// 已 percent-decode 的路径（不含查询串）
    pub(crate) path: String,
    #[allow(dead_code)] // 设计 §6.1.5 的公开面（面板侧将来要用；现在路由都按路径匹配）
    pub(crate) query: String,
    /// name 已小写
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) body: Vec<u8>,
}

impl HttpRequest {
    #[allow(dead_code)] // 同上：设计要求的取值面，单测也用它
    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    pub(crate) fn json<T: serde::de::DeserializeOwned>(&self) -> Result<T, String> {
        serde_json::from_slice::<T>(&self.body).map_err(|e| format!("请求体不是合法 JSON：{e}"))
    }
}

pub(crate) struct HttpResponse {
    pub(crate) status: u16,
    pub(crate) content_type: &'static str,
    pub(crate) body: Vec<u8>,
}

impl HttpResponse {
    fn bytes(status: u16, content_type: &'static str, body: Vec<u8>) -> Self {
        Self {
            status,
            content_type,
            body,
        }
    }

    fn ok_json(v: Value) -> Self {
        let body = serde_json::to_vec(&v).unwrap_or_else(|_| b"{}".to_vec());
        Self::bytes(200, "application/json; charset=utf-8", body)
    }

    /// 错误应答体恒为 `{"error": <人话>}`
    fn err(status: u16, msg: impl Into<String>) -> Self {
        let body = serde_json::to_vec(&json!({ "error": msg.into() })).unwrap_or_else(|_| b"{}".to_vec());
        Self::bytes(status, "application/json; charset=utf-8", body)
    }
}

/// 头部解析（纯函数）：返回 `(method, target, headers, content_length)`。
///
/// 请求行 `METHOD SP target SP HTTP/1.x`；target 必须以 `/` 开头；头名小写化；
/// `Transfer-Encoding` 出现即拒（不支持 chunked）。
pub(crate) fn parse_http_head(
    head: &[u8],
) -> Result<(String, String, Vec<(String, String)>, usize), String> {
    let text = std::str::from_utf8(head).map_err(|_| "请求头不是合法 UTF-8".to_string())?;
    let mut lines = text.split("\r\n");
    let first = lines.next().ok_or_else(|| "缺少请求行".to_string())?;
    let mut parts = first.split(' ');
    let method = parts.next().unwrap_or("").trim().to_string();
    let target = parts.next().unwrap_or("").trim().to_string();
    let version = parts.next().unwrap_or("").trim().to_string();
    if method.is_empty() || target.is_empty() || parts.next().is_some() {
        return Err("请求行格式不对".to_string());
    }
    if !version.starts_with("HTTP/1.") {
        return Err("只支持 HTTP/1.x".to_string());
    }
    if !target.starts_with('/') {
        return Err("请求目标必须是以 / 开头的路径".to_string());
    }
    let mut headers: Vec<(String, String)> = Vec::new();
    let mut content_length: usize = 0;
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let Some((name, value)) = line.split_once(':') else {
            return Err("请求头格式不对".to_string());
        };
        let name_l = name.trim().to_ascii_lowercase();
        if name_l.is_empty() {
            return Err("请求头格式不对".to_string());
        }
        let value_t = value.trim().to_string();
        if name_l == "transfer-encoding" {
            return Err("不支持 Transfer-Encoding（只认 Content-Length）".to_string());
        }
        if name_l == "content-length" {
            content_length = value_t
                .parse::<usize>()
                .map_err(|_| "Content-Length 不合法".to_string())?;
        }
        headers.push((name_l, value_t));
    }
    Ok((method, target, headers, content_length))
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// 路径 percent-decode（纯函数）：`%XX` 还原；`+` **不当**空格；非法转义 → Err。
pub(crate) fn decode_path(raw: &str) -> Result<String, String> {
    let bytes = raw.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err("路径里有截断的百分号编码".to_string());
            }
            let hi = hex_val(bytes[i + 1]).ok_or_else(|| "路径里有非法百分号编码".to_string())?;
            let lo = hex_val(bytes[i + 2]).ok_or_else(|| "路径里有非法百分号编码".to_string())?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| "路径解码后不是合法 UTF-8".to_string())
}

/// 路由（只这 9 条 + 404 / 405）
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Route {
    Index,
    Asset(String),
    ApiPlugins,
    ApiInstall,
    ApiUninstall,
    ApiOpenUrl,
    ApiTourDone,
    /// `GET /api/tour-done`（读回导览状态；POST 那条之外补的读法）
    ApiTourDoneGet,
    ApiIndexCacheGet,
    ApiIndexCachePost,
    /* ── M4 上传（AM-0048）── */
    ApiUploadToken,
    ApiGithubSession,
    ApiGithubDeviceStart,
    ApiGithubDevicePoll,
    ApiGithubLogout,
    ApiBlurGuard,
    ApiPickFolders,
    ApiPickPackages,
    NotFound,
    MethodNotAllowed,
}

/// 路由匹配（纯函数）。方法只认 GET / POST，其余一律 405。
pub(crate) fn route_of(method: &str, path: &str) -> Route {
    let m = method.to_ascii_uppercase();
    if m != "GET" && m != "POST" {
        return Route::MethodNotAllowed;
    }
    match path {
        "/" | "/workshop.html" => {
            if m == "GET" {
                Route::Index
            } else {
                Route::MethodNotAllowed
            }
        }
        "/api/plugins" => {
            if m == "GET" {
                Route::ApiPlugins
            } else {
                Route::MethodNotAllowed
            }
        }
        "/api/install" => {
            if m == "POST" {
                Route::ApiInstall
            } else {
                Route::MethodNotAllowed
            }
        }
        "/api/uninstall" => {
            if m == "POST" {
                Route::ApiUninstall
            } else {
                Route::MethodNotAllowed
            }
        }
        "/api/open-url" => {
            if m == "POST" {
                Route::ApiOpenUrl
            } else {
                Route::MethodNotAllowed
            }
        }
        "/api/tour-done" => {
            if m == "POST" {
                Route::ApiTourDone
            } else {
                Route::ApiTourDoneGet
            }
        }
        "/api/index-cache" => {
            if m == "GET" {
                Route::ApiIndexCacheGet
            } else {
                Route::ApiIndexCachePost
            }
        }
        /* M4 上传（AM-0048）：读型 GET、动作型 POST，错方法一律 405 */
        "/api/upload-token" => {
            if m == "GET" {
                Route::ApiUploadToken
            } else {
                Route::MethodNotAllowed
            }
        }
        "/api/github/session" => {
            if m == "GET" {
                Route::ApiGithubSession
            } else {
                Route::MethodNotAllowed
            }
        }
        "/api/github/device/start" => {
            if m == "POST" {
                Route::ApiGithubDeviceStart
            } else {
                Route::MethodNotAllowed
            }
        }
        "/api/github/device/poll" => {
            if m == "POST" {
                Route::ApiGithubDevicePoll
            } else {
                Route::MethodNotAllowed
            }
        }
        "/api/github/logout" => {
            if m == "POST" {
                Route::ApiGithubLogout
            } else {
                Route::MethodNotAllowed
            }
        }
        "/api/blur-guard" => {
            if m == "POST" {
                Route::ApiBlurGuard
            } else {
                Route::MethodNotAllowed
            }
        }
        "/api/pick-folders" => {
            if m == "POST" {
                Route::ApiPickFolders
            } else {
                Route::MethodNotAllowed
            }
        }
        "/api/pick-packages" => {
            if m == "POST" {
                Route::ApiPickPackages
            } else {
                Route::MethodNotAllowed
            }
        }
        other => match other.strip_prefix("/assets/") {
            Some(rel) => {
                if m == "GET" {
                    Route::Asset(rel.to_string())
                } else {
                    Route::MethodNotAllowed
                }
            }
            None => Route::NotFound,
        },
    }
}

/* ───────────────────────────── 业务入口 ───────────────────────────── */

/// 先鉴权、再校验的唯一一道门（AC-42-9 / 13）。
fn with_key(state: &PanelState, req: &HttpRequest, f: impl FnOnce() -> HttpResponse) -> HttpResponse {
    if !key_ok(state, &req.headers) {
        return HttpResponse::err(401, SESSION_EXPIRED_MSG);
    }
    f()
}

/// 鉴权：`x-workshop-key` 必须与当前会话 key 完全一致（**头名已小写**）。
pub(crate) fn key_ok(state: &PanelState, headers: &[(String, String)]) -> bool {
    let want = state
        .key
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    match headers
        .iter()
        .find(|(k, _)| k == "x-workshop-key")
        .map(|(_, v)| v.as_str())
    {
        Some(v) => const_eq(v.as_bytes(), want.as_bytes()),
        None => false,
    }
}

/// 唯一业务入口（**不需要 socket** → 单测直接调）
pub(crate) fn handle_request(state: &PanelState, req: &HttpRequest) -> HttpResponse {
    match route_of(&req.method, &req.path) {
        Route::NotFound => HttpResponse::err(404, "没有这个接口"),
        Route::MethodNotAllowed => HttpResponse::err(405, "方法不支持"),
        Route::Index => panel_index(state),
        Route::Asset(rel) => panel_asset(state, &rel),
        Route::ApiPlugins => with_key(state, req, || api_plugins(state)),
        Route::ApiInstall => with_key(state, req, || api_install(state, req)),
        Route::ApiUninstall => with_key(state, req, || api_uninstall(state, req)),
        Route::ApiOpenUrl => with_key(state, req, || api_open_url(state, req)),
        Route::ApiTourDone => with_key(state, req, || api_tour_done(state)),
        Route::ApiTourDoneGet => with_key(state, req, || api_tour_done_get(state)),
        Route::ApiIndexCacheGet => with_key(state, req, || api_index_cache_get(state)),
        Route::ApiIndexCachePost => with_key(state, req, || api_index_cache_set(state, req)),
        /* M4 上传（AM-0048）：8 条全部先鉴权（with_key）再处理 */
        Route::ApiUploadToken => with_key(state, req, || api_upload_token(state)),
        Route::ApiGithubSession => with_key(state, req, || api_github_session(state)),
        Route::ApiGithubDeviceStart => with_key(state, req, || api_github_device_start()),
        Route::ApiGithubDevicePoll => with_key(state, req, || api_github_device_poll(state)),
        Route::ApiGithubLogout => with_key(state, req, || api_github_logout(state)),
        Route::ApiBlurGuard => with_key(state, req, || api_blur_guard(req)),
        Route::ApiPickFolders => with_key(state, req, || api_pick_folders()),
        Route::ApiPickPackages => with_key(state, req, || api_pick_packages()),
    }
}

fn panel_index(state: &PanelState) -> HttpResponse {
    let path = state.dir.join(PANEL_HTML);
    match std::fs::read(&path) {
        Ok(bytes) => HttpResponse::bytes(200, "text/html; charset=utf-8", bytes),
        Err(e) => HttpResponse::err(
            404,
            format!("面板文件不存在（{}）：{e}", path.display()),
        ),
    }
}

fn panel_asset(state: &PanelState, rel: &str) -> HttpResponse {
    if !plugins::is_safe_rel_path(rel) {
        return HttpResponse::err(400, "非法路径");
    }
    let full = state.dir.join("assets").join(rel);
    match std::fs::read(&full) {
        Ok(bytes) => HttpResponse::bytes(200, content_type_for(rel), bytes),
        Err(_) => HttpResponse::err(404, format!("找不到资源：{rel}")),
    }
}

/// 扩展名 → Content-Type（AC-42-10）
pub(crate) fn content_type_for(path: &str) -> &'static str {
    let ext = path
        .rsplit('/')
        .next()
        .and_then(|name| name.rsplit_once('.').map(|(_, e)| e))
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "html" => "text/html; charset=utf-8",
        "json" | "map" => "application/json; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "woff2" => "font/woff2",
        "woff" => "font/woff",
        "ttf" => "font/ttf",
        "ico" => "image/x-icon",
        _ => "application/octet-stream",
    }
}

fn api_plugins(state: &PanelState) -> HttpResponse {
    let list: Vec<Value> = plugins::list_in(&state.data)
        .into_iter()
        .map(|p| json!({ "id": p.id, "name": p.name, "version": p.version }))
        .collect();
    let prefs = crate::read_ui_prefs_at(&state.data);
    let python = plugins::runtime_available_in(&state.data, &prefs, "python");
    let node = plugins::runtime_available_in(&state.data, &prefs, "node");
    // **不返回 apiEnabled**（AC-42-12）：本轮没有本地 API，别让面板提示用户去开一个不存在的开关。
    HttpResponse::ok_json(json!({
        "plugins": list,
        "runtimes": { "python": python, "node": node },
        "appVersion": env!("CARGO_PKG_VERSION"),
        "tourDone": prefs.workshop_tour_done,
    }))
}

fn api_install(state: &PanelState, req: &HttpRequest) -> HttpResponse {
    let body: InstallBody = match req.json() {
        Ok(b) => b,
        Err(e) => return HttpResponse::err(400, e),
    };
    let result = match body.kind.as_str() {
        "official" => match body.url.as_deref() {
            Some(url) => install_official(&state.data, url),
            None => Err("官方件缺少下载地址".to_string()),
        },
        "community" => {
            let dir = body.dir.clone().unwrap_or_default();
            install_community(
                &state.data,
                &body.id,
                &dir,
                body.files.clone(),
                &body.permissions,
            )
        }
        other => Err(format!("不认识的安装类型：{other}")),
    };
    match result {
        Ok(outcome) => {
            if let Some(app) = &state.app {
                let _ = app.emit("plugins:changed", Value::Null);
            }
            crate::log_runtime_opt(&format!(
                "[workshop] 已安装插件：{} v{} → {}",
                outcome.id, outcome.version, outcome.dir
            ));
            HttpResponse::ok_json(serde_json::to_value(&outcome).unwrap_or_else(|_| json!({})))
        }
        Err(e) => HttpResponse::err(400, e),
    }
}

#[derive(Deserialize)]
struct IdBody {
    id: String,
}

fn api_uninstall(state: &PanelState, req: &HttpRequest) -> HttpResponse {
    let body: IdBody = match req.json() {
        Ok(b) => b,
        Err(e) => return HttpResponse::err(400, e),
    };
    // id 先过白名单：`插件未安装：{id}` 会把 id 回显给面板，别让控制字符混进错误信息
    let id = match plugins::sanitize_plugin_id(&body.id) {
        Ok(v) => v,
        Err(e) => return HttpResponse::err(400, e),
    };
    match plugins::uninstall_in(&state.data, &id) {
        Ok(()) => {
            if let Some(app) = &state.app {
                let _ = app.emit("plugins:changed", Value::Null);
            }
            crate::log_runtime_opt(&format!("[workshop] 已卸载插件：{id}"));
            HttpResponse::ok_json(json!({ "ok": true }))
        }
        Err(e) => HttpResponse::err(400, e),
    }
}

#[derive(Deserialize)]
struct UrlBody {
    url: String,
}

/// `/api/open-url` 的校验（纯函数）：只 http(s)、无空白/控制字符、host 在四主机白名单。
///
/// ⚠ host 判据用的是 `plugins::check_host_in`（scheme 必须 https）—— 所以 `http://github.com/x`
/// 也会被拒（比「仅 http/https」更严；面板里的外链本来就是 https）。
fn validate_open_url(raw: &str) -> Result<(), String> {
    if !raw.starts_with("http://") && !raw.starts_with("https://") {
        return Err("只允许打开 http/https 地址".to_string());
    }
    if raw.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err("地址里有空白或控制字符".to_string());
    }
    check_host(raw).map_err(|e| format!("这个地址不在插件中心的白名单里：{e}"))
}

fn api_open_url(state: &PanelState, req: &HttpRequest) -> HttpResponse {
    let body: UrlBody = match req.json() {
        Ok(b) => b,
        Err(e) => return HttpResponse::err(400, e),
    };
    if let Err(e) = validate_open_url(&body.url) {
        return HttpResponse::err(400, e);
    }
    if state.app.is_none() {
        return HttpResponse::err(500, "主程序句柄不可用");
    }
    match am_core::fsops::open_url(&body.url) {
        Ok(()) => HttpResponse::ok_json(json!({ "ok": true })),
        Err(e) => HttpResponse::err(400, format!("打开链接失败：{e}")),
    }
}

fn api_tour_done(state: &PanelState) -> HttpResponse {
    match crate::update_ui_prefs(&state.data, |p| {
        p.workshop_tour_done = true;
        Ok(())
    }) {
        Ok(_) => HttpResponse::ok_json(json!({ "ok": true })),
        Err(e) => HttpResponse::err(500, e),
    }
}

fn api_tour_done_get(state: &PanelState) -> HttpResponse {
    let prefs = crate::read_ui_prefs_at(&state.data);
    HttpResponse::ok_json(json!({ "ok": true, "tourDone": prefs.workshop_tour_done }))
}

fn api_index_cache_get(state: &PanelState) -> HttpResponse {
    let path = index_cache_path_for(&state.data);
    let cache: Option<Value> = match std::fs::read(&path) {
        Ok(bytes) if !bytes.is_empty() => serde_json::from_slice::<Value>(&bytes).ok(),
        _ => None,
    };
    HttpResponse::ok_json(json!({ "cache": cache }))
}

fn api_index_cache_set(state: &PanelState, req: &HttpRequest) -> HttpResponse {
    if req.body.len() > INDEX_CACHE_MAX_BYTES {
        return HttpResponse::err(413, "清单缓存过大，已拒绝写入");
    }
    if serde_json::from_slice::<Value>(&req.body).is_err() {
        return HttpResponse::err(400, "缓存内容不是合法 JSON");
    }
    let path = index_cache_path_for(&state.data);
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    // 先写临时文件再 rename：中途断电 / 崩溃不会留下半截 JSON
    let tmp = path.with_extension("json.tmp");
    if let Err(e) = std::fs::write(&tmp, &req.body) {
        return HttpResponse::err(500, format!("写清单缓存失败：{e}"));
    }
    if let Err(e) = std::fs::rename(&tmp, &path) {
        let _ = std::fs::remove_file(&tmp);
        return HttpResponse::err(500, format!("替换清单缓存失败：{e}"));
    }
    HttpResponse::ok_json(json!({ "ok": true }))
}

/* ───────────────────────────── M4 · 上传（GitHub 设备码登录 + 选插件 / 选 zip）───────────────────────────── */

/// GitHub OAuth App 的 `client_id`（Device Flow 没有 `client_secret`，可安全内置）。
///
/// 与 FontManager 用**同一个** OAuth App（同一个设备码端点、同一个 `public_repo` scope）。
/// 留空 = 未配置：面板显示「软件还没有配置 OAuth App」而不是让用户对着 400 猜。
pub const GITHUB_CLIENT_ID: &str = "Ov23lirUWCuWuZ2B8MGY";

const GITHUB_DEVICE_CODE_URL: &str = "https://github.com/login/device/code";
const GITHUB_TOKEN_URL: &str = "https://github.com/login/oauth/access_token";
const GITHUB_USER_URL: &str = "https://api.github.com/user";
/// fork 自己的仓库 + 开 PR 只需要写自己的公开仓：`public_repo` 够用，碰不到私有仓。
/// **不加 `workflow`**（上游 main 有 `.github/workflows/*`，缺它时 merge-upstream 会被拒 → 走 Sync fork 引导）。
pub(crate) const GITHUB_SCOPE: &str = "public_repo";
const GITHUB_TIMEOUT: Duration = Duration::from_secs(20);

/// 上传令牌文件名（住在 `<data>/` 下；DPAPI 加密，别的账号 / 别的机器解不开）。
const UPLOAD_TOKEN_FILE: &str = "workshop-upload-token.bin";

fn upload_token_path(state: &PanelState) -> PathBuf {
    state.data.join(UPLOAD_TOKEN_FILE)
}

/// DPAPI 加解密（`encrypt=false` 为解密）。非 Windows 平台退回原样存 —— 本项目只发 Windows 包，
/// Linux 构建只为 CI 能过，不该因为缺 DPAPI 就编不过。
#[cfg(windows)]
fn dpapi(encrypt: bool, data: &[u8]) -> Result<Vec<u8>, String> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CryptProtectData, CryptUnprotectData, CRYPT_INTEGER_BLOB,
    };
    /// 不弹任何 UI：面板是后台窗口，弹框会让调用方一直等
    const CRYPTPROTECT_UI_FORBIDDEN: u32 = 0x1;

    let input = CRYPT_INTEGER_BLOB {
        cbData: data.len() as u32,
        pbData: data.as_ptr() as *mut u8,
    };
    let mut output = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: std::ptr::null_mut(),
    };
    let ok = unsafe {
        if encrypt {
            CryptProtectData(
                &input as *const CRYPT_INTEGER_BLOB,
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        } else {
            CryptUnprotectData(
                &input as *const CRYPT_INTEGER_BLOB,
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        }
    };
    if ok == 0 {
        return Err(format!("DPAPI 失败：{}", std::io::Error::last_os_error()));
    }
    // 出参的缓冲区是系统分配的，拷出来之后必须 LocalFree
    let out =
        unsafe { std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec() };
    unsafe {
        LocalFree(output.pbData as *mut core::ffi::c_void);
    }
    Ok(out)
}

#[cfg(not(windows))]
fn dpapi(encrypt: bool, data: &[u8]) -> Result<Vec<u8>, String> {
    let _ = encrypt;
    Ok(data.to_vec())
}

fn read_upload_token_at(path: &Path) -> Option<String> {
    let raw = std::fs::read(path).ok()?;
    let plain = dpapi(false, &raw).ok()?;
    let token = String::from_utf8(plain).ok()?.trim().to_string();
    if token.is_empty() {
        None
    } else {
        Some(token)
    }
}

fn write_upload_token_at(path: &Path, token: &str) -> Result<(), String> {
    let sealed = dpapi(true, token.as_bytes())?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("建目录失败：{e}"))?;
    }
    // 先写临时文件再 rename：中途失败也不会留下半截密文（解不开 = 令牌凭空丢了）
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, &sealed).map_err(|e| format!("写令牌失败：{e}"))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("落盘令牌失败：{e}"))?;
    Ok(())
}

/// 一轮设备码登录的中间状态。**只存 device_code，不存令牌** ——
/// 令牌只在拿到那一刻写进 DPAPI 文件，之后连进程内都不保留副本。
struct PendingDevice {
    device_code: String,
    /// 轮询间隔（秒）。GitHub 回 `slow_down` 时要往上加，见 [`apply_slow_down`]。
    interval: u64,
    expires_at: Instant,
}

static PENDING_DEVICE: OnceLock<Mutex<Option<PendingDevice>>> = OnceLock::new();
/// 当前登录名缓存：面板每次打开都会问一次会话，缓存住就不必每次都打 GitHub。
static SESSION_LOGIN: OnceLock<Mutex<Option<String>>> = OnceLock::new();
/// 失焦守位（AM 面板是普通窗口不隐藏，这里保留状态以便将来若加失焦即藏时少改一处）。
static BLUR_GUARD: AtomicBool = AtomicBool::new(false);

fn pending_device() -> &'static Mutex<Option<PendingDevice>> {
    PENDING_DEVICE.get_or_init(|| Mutex::new(None))
}

fn session_login() -> &'static Mutex<Option<String>> {
    SESSION_LOGIN.get_or_init(|| Mutex::new(None))
}

fn clear_pending() {
    if let Ok(mut g) = pending_device().lock() {
        *g = None;
    }
}

/// 认证专用客户端：与下载用的 `blocking_client` 分开（下载走白名单重定向策略，不含 api.github.com）。
fn github_client() -> Result<reqwest::blocking::Client, String> {
    reqwest::blocking::Client::builder()
        .user_agent(concat!("AssetManager/", env!("CARGO_PKG_VERSION")))
        .timeout(GITHUB_TIMEOUT)
        .build()
        .map_err(|e| e.to_string())
}

/// RFC 3986 percent-encoding（只放行 unreserved 集合）。表单与查询串共用一份。
fn pct(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        let keep = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~');
        if keep {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn form_encode(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| format!("{}={}", pct(k), pct(v)))
        .collect::<Vec<_>>()
        .join("&")
}

/// 一次轮询的结果。抽成纯函数是为了能单测 —— 这里每个分支都对应一句要给用户看的话。
#[derive(Debug, PartialEq)]
enum PollOutcome {
    Token(String),
    Pending,
    SlowDown,
    Expired,
    Denied,
    Failed(String),
}

fn parse_poll(v: &Value) -> PollOutcome {
    if let Some(tok) = v.get("access_token").and_then(Value::as_str) {
        if !tok.trim().is_empty() {
            return PollOutcome::Token(tok.trim().to_string());
        }
    }
    match v.get("error").and_then(Value::as_str).unwrap_or("") {
        "authorization_pending" => PollOutcome::Pending,
        "slow_down" => PollOutcome::SlowDown,
        "expired_token" => PollOutcome::Expired,
        "access_denied" => PollOutcome::Denied,
        // 剩下这些是配置问题，不是用户操作问题：原样带出去，别让用户以为再试一次就好
        "device_flow_disabled" => {
            PollOutcome::Failed("这个 OAuth App 没启用 Device Flow（GitHub 应用设置里勾上）".into())
        }
        "unauthorized_client" | "incorrect_client_credentials" => {
            PollOutcome::Failed("client_id 不对：填的是 OAuth App 的 client_id，不是 client_secret".into())
        }
        "" => PollOutcome::Failed(format!("GitHub 返回了看不懂的响应：{v}")),
        other => PollOutcome::Failed(
            v.get("error_description")
                .and_then(Value::as_str)
                .filter(|d| !d.is_empty())
                .map(|d| format!("{other}：{d}"))
                .unwrap_or_else(|| other.to_string()),
        ),
    }
}

/// `slow_down` 之后 GitHub 要求至少多等 5 秒。夹一个 60 秒上限，
/// 免得某个实现一直回 slow_down 把面板的轮询周期拖到分钟级。
fn apply_slow_down(interval: u64) -> u64 {
    (interval + 5).min(60)
}

fn github_whoami(token: &str) -> Result<String, String> {
    let res = github_client()?
        .get(GITHUB_USER_URL)
        .bearer_auth(token)
        .header("Accept", "application/vnd.github+json")
        .send()
        .map_err(|e| e.to_string())?;
    if !res.status().is_success() {
        return Err(format!("HTTP {}", res.status().as_u16()));
    }
    let v: Value = res.json().map_err(|e| e.to_string())?;
    v.get("login")
        .and_then(Value::as_str)
        .map(str::to_string)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "GitHub 没有返回登录名".to_string())
}

/// `GET /api/upload-token`：取回当前登录用户的令牌（没有就是 null）。
///
/// 把明文回给面板页面是没办法的事：调 api.github.com 的是页面里的 JS（Rust 侧代调等于
/// 再写一遍 fork/PR 那套）。能读到它的前提是拿到本次会话的一次性 key。
fn api_upload_token(state: &PanelState) -> HttpResponse {
    HttpResponse::ok_json(json!({ "token": read_upload_token_at(&upload_token_path(state)) }))
}

/// `GET /api/github/session`：当前会话：`configured=false` 表示软件还没配 client_id（不是用户没登录）。
fn api_github_session(state: &PanelState) -> HttpResponse {
    if GITHUB_CLIENT_ID.is_empty() {
        return HttpResponse::ok_json(json!({ "configured": false, "login": null }));
    }
    if let Some(login) = session_login().lock().ok().and_then(|g| g.clone()) {
        return HttpResponse::ok_json(json!({ "configured": true, "login": login }));
    }
    let Some(token) = read_upload_token_at(&upload_token_path(state)) else {
        return HttpResponse::ok_json(json!({ "configured": true, "login": null }));
    };
    // 网络抖动不该把用户踢下线：只报「没登录」，不删令牌
    match github_whoami(&token) {
        Ok(login) => {
            if let Ok(mut g) = session_login().lock() {
                *g = Some(login.clone());
            }
            HttpResponse::ok_json(json!({ "configured": true, "login": login }))
        }
        Err(_) => HttpResponse::ok_json(json!({ "configured": true, "login": null })),
    }
}

/// `POST /api/github/device/start`：向 GitHub 要 8 位设备码 + 授权地址。
fn api_github_device_start() -> HttpResponse {
    if GITHUB_CLIENT_ID.is_empty() {
        return HttpResponse::err(
            503,
            "软件还没有配置 OAuth App 的 client_id，暂时无法登录 GitHub",
        );
    }
    let client = match github_client() {
        Ok(c) => c,
        Err(e) => return HttpResponse::err(500, e),
    };
    let res = client
        .post(GITHUB_DEVICE_CODE_URL)
        .header("Accept", "application/json")
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(form_encode(&[
            ("client_id", GITHUB_CLIENT_ID),
            ("scope", GITHUB_SCOPE),
        ]))
        .send();
    let res = match res {
        Ok(r) => r,
        Err(e) => return HttpResponse::err(502, format!("连不上 GitHub：{e}")),
    };
    if !res.status().is_success() {
        return HttpResponse::err(
            502,
            format!("GitHub 拒绝发起登录（HTTP {}）", res.status().as_u16()),
        );
    }
    let v: Value = match res.json() {
        Ok(v) => v,
        Err(e) => return HttpResponse::err(502, format!("GitHub 回了非 JSON：{e}")),
    };
    let (Some(code), Some(user_code), Some(uri)) = (
        v.get("device_code").and_then(Value::as_str),
        v.get("user_code").and_then(Value::as_str),
        v.get("verification_uri").and_then(Value::as_str),
    ) else {
        return HttpResponse::err(
            502,
            "GitHub 的响应里缺 device_code / user_code / verification_uri",
        );
    };
    let expires_in = v.get("expires_in").and_then(Value::as_u64).unwrap_or(900);
    let interval = v.get("interval").and_then(Value::as_u64).unwrap_or(5).max(1);
    if let Ok(mut g) = pending_device().lock() {
        *g = Some(PendingDevice {
            device_code: code.to_string(),
            interval,
            expires_at: Instant::now() + Duration::from_secs(expires_in),
        });
    }
    // 「一按就进」的完整地址：把设备码带在查询串里，浏览器打开时 GitHub 会直接填好
    let uri_complete = format!("{uri}?user_code={}", pct(user_code));
    HttpResponse::ok_json(json!({
        "userCode": user_code,
        "verificationUri": uri,
        "verificationUriComplete": uri_complete,
        "expiresIn": expires_in,
        "interval": interval,
    }))
}

/// `POST /api/github/device/poll`：轮询一次（**由面板控制节奏**，用户关窗就停）。
fn api_github_device_poll(state: &PanelState) -> HttpResponse {
    let Some((code, interval, expired)) = pending_device().lock().ok().and_then(|g| {
        g.as_ref().map(|p| {
            (
                p.device_code.clone(),
                p.interval,
                Instant::now() >= p.expires_at,
            )
        })
    }) else {
        return HttpResponse::ok_json(json!({ "status": "none" }));
    };
    if expired {
        clear_pending();
        return HttpResponse::ok_json(json!({ "status": "expired" }));
    }
    let client = match github_client() {
        Ok(c) => c,
        Err(e) => return HttpResponse::err(500, e),
    };
    let res = client
        .post(GITHUB_TOKEN_URL)
        .header("Accept", "application/json")
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(form_encode(&[
            ("client_id", GITHUB_CLIENT_ID),
            ("device_code", code.as_str()),
            ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
        ]))
        .send();
    let v: Value = match res {
        Ok(r) => match r.json() {
            Ok(v) => v,
            Err(e) => return HttpResponse::err(502, format!("GitHub 回了非 JSON：{e}")),
        },
        Err(e) => return HttpResponse::err(502, format!("连不上 GitHub：{e}")),
    };
    match parse_poll(&v) {
        PollOutcome::Token(token) => {
            clear_pending();
            if let Err(e) = write_upload_token_at(&upload_token_path(state), &token) {
                return HttpResponse::err(500, e);
            }
            match github_whoami(&token) {
                Ok(login) => {
                    if let Ok(mut g) = session_login().lock() {
                        *g = Some(login.clone());
                    }
                    HttpResponse::ok_json(json!({ "status": "ok", "login": login }))
                }
                // 拿到了令牌却读不到登录名：令牌已经落盘，下一次问会话时还能救回来
                Err(e) => HttpResponse::ok_json(json!({ "status": "ok", "login": null, "warn": e })),
            }
        }
        PollOutcome::Pending => HttpResponse::ok_json(json!({ "status": "pending", "interval": interval })),
        PollOutcome::SlowDown => {
            let next = apply_slow_down(interval);
            if let Ok(mut g) = pending_device().lock() {
                if let Some(p) = g.as_mut() {
                    p.interval = next;
                }
            }
            HttpResponse::ok_json(json!({ "status": "slow_down", "interval": next }))
        }
        PollOutcome::Expired => {
            clear_pending();
            HttpResponse::ok_json(json!({ "status": "expired" }))
        }
        PollOutcome::Denied => {
            clear_pending();
            HttpResponse::ok_json(json!({ "status": "denied" }))
        }
        PollOutcome::Failed(msg) => {
            clear_pending();
            HttpResponse::ok_json(json!({ "status": "error", "message": msg }))
        }
    }
}

/// `POST /api/github/logout`：删掉本机的令牌文件 + 清掉会话缓存。
fn api_github_logout(state: &PanelState) -> HttpResponse {
    clear_pending();
    if let Ok(mut g) = session_login().lock() {
        *g = None;
    }
    match std::fs::remove_file(upload_token_path(state)) {
        Ok(()) => HttpResponse::ok_json(json!({ "ok": true })),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            HttpResponse::ok_json(json!({ "ok": true }))
        }
        Err(e) => HttpResponse::err(500, format!("删除令牌失败：{e}")),
    }
}

#[derive(Deserialize)]
struct BlurGuardBody {
    #[serde(default)]
    locked: bool,
}

fn api_blur_guard(req: &HttpRequest) -> HttpResponse {
    let body: BlurGuardBody = if req.body.is_empty() {
        BlurGuardBody { locked: false }
    } else {
        match req.json() {
            Ok(b) => b,
            Err(e) => return HttpResponse::err(400, e),
        }
    };
    BLUR_GUARD.store(body.locked, Ordering::Relaxed);
    HttpResponse::ok_json(json!({ "ok": true, "locked": body.locked }))
}

/* ── 选插件：选文件夹 / 选 zip（读回内容给面板做本地校验与上传） ── */

/// 与校验脚本同口径：单文件 >10MB 不读内容（前端按 size 报错），累计 >20MB 之后也停读。
const PICK_MAX_FILE: u64 = 10 * 1024 * 1024;
const PICK_MAX_TOTAL: u64 = 20 * 1024 * 1024;

#[derive(Serialize, Debug)]
struct PickedFileOut {
    path: String,
    size: u64,
    /// base64；超过上限的文件留空串（前端据此报「文件太大」）
    content: String,
}

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
struct PickedDirOut {
    dir_name: String,
    files: Vec<PickedFileOut>,
}

fn b64_encode(data: &[u8]) -> String {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    STANDARD.encode(data)
}

/// 递归列出目录下的普通文件（跳过隐藏项 —— `.git` / `.DS_Store` 之类 registry 也不收；
/// 符号链接一律不跟：registry 也不收，避免把盘外的东西带进包里）。
fn walk_plugin_dir(root: &Path, dir: &Path, out: &mut Vec<(String, u64)>) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('.') {
            continue;
        }
        let path = entry.path();
        let meta = entry.metadata()?;
        if meta.is_dir() {
            walk_plugin_dir(root, &path, out)?;
        } else if meta.is_file() {
            let rel = path
                .strip_prefix(root)
                .map(|p| p.to_string_lossy().replace('\\', "/"))
                .unwrap_or_default();
            if rel.is_empty() {
                continue;
            }
            out.push((rel, meta.len()));
        }
    }
    Ok(())
}

/// 读一个插件目录成 `PickedDirOut`（排序 + 限额读内容）。
fn read_dir_picked(dir: &Path) -> Result<PickedDirOut, String> {
    let mut listed: Vec<(String, u64)> = Vec::new();
    walk_plugin_dir(dir, dir, &mut listed).map_err(|e| format!("读取目录失败：{e}"))?;
    listed.sort_by(|a, b| a.0.cmp(&b.0));
    let mut files: Vec<PickedFileOut> = Vec::with_capacity(listed.len());
    let mut total: u64 = 0;
    for (rel, size) in listed {
        let read = size <= PICK_MAX_FILE && total + size <= PICK_MAX_TOTAL;
        let content = if read {
            match std::fs::read(dir.join(&rel)) {
                Ok(bytes) => {
                    total += bytes.len() as u64;
                    b64_encode(&bytes)
                }
                Err(_) => String::new(),
            }
        } else {
            String::new()
        };
        files.push(PickedFileOut {
            path: rel,
            size,
            content,
        });
    }
    let dir_name = dir
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    Ok(PickedDirOut { dir_name, files })
}

/// `POST /api/pick-folders`：系统目录对话框（**可多选**）→ 每个目录读成 `PickedDirOut`。
fn api_pick_folders() -> HttpResponse {
    let Some(paths) = rfd::FileDialog::new().pick_folders() else {
        // 用户取消：不是错误，前端据此什么也不做
        return HttpResponse::ok_json(json!({ "cancelled": true, "dirs": [] }));
    };
    let mut dirs: Vec<PickedDirOut> = Vec::new();
    for dir in paths {
        match read_dir_picked(&dir) {
            Ok(d) => dirs.push(d),
            Err(e) => return HttpResponse::err(400, e),
        }
    }
    HttpResponse::ok_json(json!({ "cancelled": false, "dirs": dirs }))
}

/// 解一个插件分发包（zip）成「一个插件目录」的形态，供 `/api/pick-packages` 用。
///
/// 三道线：
/// 1. 条目路径必须过 `plugins::is_safe_rel_path`（拒 `..` / 盘符 / 反斜杠 / 绝对路径）—— zip slip；
/// 2. 跳过 macOS 打包残留（`__MACOSX/`、`._*`）与点开头的垃圾文件；
/// 3. 体积口径与「选目录」一致：单文件 >10MB 不读内容，累计 >20MB 之后停读。
///
/// `dirName` 取「剥掉的那层顶层目录名」，没有顶层目录就取 zip 文件名（去后缀）。
fn read_zip_package(path: &Path) -> Result<PickedDirOut, String> {
    use std::io::Read as _;

    let file = std::fs::File::open(path).map_err(|e| format!("打不开这个压缩包：{e}"))?;
    let mut zip = zip::ZipArchive::new(file)
        .map_err(|e| format!("这不是有效的 zip（或使用了不支持的压缩算法）：{e}"))?;

    // 第一遍只收集名字与大小：读内容要可变借用 archive，不能边遍历边读
    let mut entries: Vec<(usize, String, u64)> = Vec::new();
    for i in 0..zip.len() {
        let e = match zip.by_index(i) {
            Ok(e) => e,
            Err(err) => return Err(format!("读取压缩包条目失败：{err}")),
        };
        if e.is_dir() {
            continue;
        }
        let name = e.name().replace('\\', "/");
        if name.is_empty() {
            continue;
        }
        // 顶层目录名本身也参与校验：恶意包常用一层 `..%2f` 之类的名字混过去（先于隐藏项跳过，
        // 否则 `../evil` 会因为以 `.` 开头被静默跳过，而不是明确报「不安全的路径」）
        if !plugins::is_safe_rel_path(&name) {
            return Err(format!("压缩包里有不安全的路径：{name}"));
        }
        // 跳过 macOS 打包残留（`__MACOSX/`、`._*`）与点开头的隐藏项 —— 与「选目录」的
        // `walk_plugin_dir` 同口径（`.DS_Store` / `.git/` 之类不该被当成插件文件传上去）
        if name.starts_with("__MACOSX/") || name.split('/').any(|s| s.starts_with('.')) {
            continue;
        }
        entries.push((i, name, e.size()));
    }
    if entries.is_empty() {
        return Err("压缩包里没有文件".into());
    }

    // 剥顶层目录：所有条目同属一个非根目录、且根级没有 plugin.json 时才剥。
    // 根级已经有 plugin.json 就说明用户是对的内容打包，别动它的结构。
    let has_root_manifest = entries.iter().any(|(_, n, _)| n == "plugin.json");
    let mut prefix: Option<String> = None;
    if !has_root_manifest {
        for (_, name, _) in &entries {
            let top = name.split('/').next().unwrap_or("");
            if !name.contains('/') || top.is_empty() {
                prefix = None;
                break;
            }
            match &prefix {
                None => prefix = Some(top.to_string()),
                Some(p) if p != top => {
                    prefix = None;
                    break;
                }
                _ => {}
            }
        }
    }
    let prefix = prefix.map(|p| p + "/");

    let mut files: Vec<PickedFileOut> = Vec::with_capacity(entries.len());
    let mut total: u64 = 0;
    for (index, name, size) in entries {
        let rel = match &prefix {
            Some(p) if name.starts_with(p) => name[p.len()..].to_string(),
            _ => name,
        };
        if rel.is_empty() {
            continue;
        }
        let read = size <= PICK_MAX_FILE && total + size <= PICK_MAX_TOTAL;
        let content = if read {
            let mut e = zip
                .by_index(index)
                .map_err(|err| format!("读取 {rel} 失败：{err}"))?;
            let mut buf = Vec::with_capacity((size as usize).min(8 * 1024 * 1024));
            e.read_to_end(&mut buf)
                .map_err(|err| format!("解压 {rel} 失败：{err}"))?;
            total += buf.len() as u64;
            b64_encode(&buf)
        } else {
            String::new()
        };
        files.push(PickedFileOut {
            path: rel,
            size,
            content,
        });
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));

    let dir_name = prefix
        .as_deref()
        .map(|p| p.trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            path.file_stem()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| "package".into())
        });
    Ok(PickedDirOut { dir_name, files })
}

/// `POST /api/pick-packages`：选 zip 分发包 → 内存解压 → 与「选文件夹」同形返回。
fn api_pick_packages() -> HttpResponse {
    let Some(paths) = rfd::FileDialog::new().add_filter("插件包", &["zip"]).pick_files() else {
        return HttpResponse::ok_json(json!({ "cancelled": true, "dirs": [] }));
    };
    let mut dirs: Vec<PickedDirOut> = Vec::new();
    for path in paths {
        match read_zip_package(&path) {
            Ok(d) => dirs.push(d),
            Err(e) => {
                return HttpResponse::err(
                    400,
                    format!(
                        "{}：{e}",
                        path.file_name()
                            .map(|n| n.to_string_lossy().to_string())
                            .unwrap_or_default()
                    ),
                )
            }
        }
    }
    HttpResponse::ok_json(json!({ "cancelled": false, "dirs": dirs }))
}

/* ───────────────────────────── 连接处理（唯一碰 socket 的地方） ───────────────────────────── */

/// accept 循环：50ms 轮询 `stop`（不用「连自己」的脏技巧），命中就退出并 drop listener。
fn accept_loop(listener: TcpListener, state: Arc<PanelState>, stop: Arc<AtomicBool>) {
    loop {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        match listener.accept() {
            Ok((stream, _addr)) => {
                if ACTIVE_CONNS.fetch_add(1, Ordering::SeqCst) >= HTTP_MAX_CONNS {
                    ACTIVE_CONNS.fetch_sub(1, Ordering::SeqCst);
                    let mut s = stream;
                    let _ = s.set_write_timeout(Some(HTTP_IO_TIMEOUT));
                    write_response(
                        &mut s,
                        &HttpResponse::err(503, "面板服务忙不过来，请稍后重试"),
                    );
                    continue;
                }
                let st = Arc::clone(&state);
                let spawned = std::thread::Builder::new()
                    .name("workshop-http-conn".to_string())
                    .spawn(move || {
                        // 连接线程 panic 绝不带崩 accept 线程
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            serve_conn(stream, st);
                        }));
                        ACTIVE_CONNS.fetch_sub(1, Ordering::SeqCst);
                    });
                if spawned.is_err() {
                    ACTIVE_CONNS.fetch_sub(1, Ordering::SeqCst);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(_) => {
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

fn find_head_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + 4)
}

/// 正文上限：`/api/index-cache` 4 MiB，其余 64 KiB。
fn body_limit_for(raw_path: &str) -> usize {
    if raw_path == "/api/index-cache" {
        INDEX_CACHE_MAX_BYTES
    } else {
        POST_BODY_MAX
    }
}

fn too_large_message(raw_path: &str) -> String {
    if raw_path == "/api/index-cache" {
        "清单缓存过大，已拒绝写入".to_string()
    } else {
        format!("请求体过大（上限 {POST_BODY_MAX} 字节）")
    }
}

/// 一个连接：读头（≤8KiB）→ 解析 → 按上限读正文 → `handle_request` → 写响应 → 关。
fn serve_conn(mut stream: TcpStream, state: Arc<PanelState>) {
    let _ = stream.set_read_timeout(Some(HTTP_IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(HTTP_IO_TIMEOUT));

    // 1. 读头（到 \r\n\r\n 为止，上限 HTTP_HEAD_MAX）
    let mut head_buf: Vec<u8> = Vec::with_capacity(1024);
    let mut tmp = [0u8; 1024];
    let head_end = loop {
        match stream.read(&mut tmp) {
            Ok(0) => return, // 对端直接关了
            Ok(n) => {
                head_buf.extend_from_slice(&tmp[..n]);
                if let Some(pos) = find_head_end(&head_buf) {
                    break pos;
                }
                if head_buf.len() > HTTP_HEAD_MAX {
                    let res = HttpResponse::err(400, "请求头过大");
                    write_response(&mut stream, &res);
                    return;
                }
            }
            Err(_) => return,
        }
    };

    // 2. 解析请求行 + 头
    let head = &head_buf[..head_end - 4];
    let (method, target, headers, content_length) = match parse_http_head(head) {
        Ok(v) => v,
        Err(e) => {
            let res = HttpResponse::err(400, e);
            write_response(&mut stream, &res);
            return;
        }
    };

    // 3. 正文（可能已经有半截跟着头一起读进来了）
    let (raw_target, query) = match target.split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (target.clone(), String::new()),
    };
    let limit = body_limit_for(&raw_target);
    if content_length > limit {
        // 不读正文，直接回包关闭
        let res = HttpResponse::err(413, too_large_message(&raw_target));
        write_response(&mut stream, &res);
        return;
    }
    let mut body: Vec<u8> = head_buf[head_end..].to_vec();
    if body.len() > content_length {
        body.truncate(content_length);
    }
    while body.len() < content_length {
        let want = (content_length - body.len()).min(tmp.len());
        match stream.read(&mut tmp[..want]) {
            Ok(0) => {
                let res = HttpResponse::err(400, "请求体不完整");
                write_response(&mut stream, &res);
                return;
            }
            Ok(n) => body.extend_from_slice(&tmp[..n]),
            Err(_) => {
                let res = HttpResponse::err(400, "请求体读取失败");
                write_response(&mut stream, &res);
                return;
            }
        }
    }

    // 4. percent-decode 路径（decode 之后再过 safe_rel_path）
    let path = match decode_path(&raw_target) {
        Ok(p) => p,
        Err(e) => {
            let res = HttpResponse::err(400, e);
            write_response(&mut stream, &res);
            return;
        }
    };
    let req = HttpRequest {
        method,
        path,
        query,
        headers,
        body,
    };
    let res = handle_request(&state, &req);
    write_response(&mut stream, &res);
}

fn reason_of(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Payload Too Large",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "OK",
    }
}

fn write_response(stream: &mut TcpStream, res: &HttpResponse) {
    let head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n",
        res.status,
        reason_of(res.status),
        res.content_type,
        res.body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(&res.body);
    let _ = stream.flush();
}

/* ───────────────────────────── 窗口 ───────────────────────────── */

/// 面板要用的主题串：`ui_theme()` 已经把「跟随系统」解析成 1（浅）/ 2（深），
/// 所以只会是 `light` / `dark`，不会出现 `system`（D-12）。
pub(crate) fn theme_str() -> &'static str {
    if crate::ui_theme() == 1 {
        "light"
    } else {
        "dark"
    }
}

/// 面板窗口标题（按界面语言）。**与面板字典的 `title` 同文案**（改一处必须改另一处）。
fn panel_window_title(lang: &str) -> &'static str {
    match lang {
        "zh-CN" | "zh-TW" => "插件中心",
        "en" => "Plugin Center",
        "de" => "Plugin-Center",
        "es" => "Centro de plugins",
        "fr" => "Centre de plugins",
        "ja" => "プラグインセンター",
        "pt-BR" => "Central de Plugins",
        "ru" => "Центр плагинов",
        _ => "Plugin Center",
    }
}

/// 极简 URL 编码（语言码只可能是 `zh-CN` / `pt-BR` 这类固定串，但仍要编码）
fn urlencoding(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for b in raw.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// 打开插件中心面板（同步命令：**建窗必须走「后台线程 → run_on_main_thread」**）。
///
/// 窗口已存在 → 只 show / unminimize / set_focus（**不轮换 key**，否则页面里的旧 key 立刻全 401）；
/// 不存在 → 起/复用服务并轮换 key → 建窗 → 挂 `Destroyed` → 作废 key（AC-42-9 / 14）。
pub fn open_panel(app: &AppHandle, lang: &str) -> Result<(), String> {
    let data = crate::data_dir_of(app);
    let status = panel_status_for(&data);
    if !status.installed {
        return Err("插件中心面板还没安装（设置 → 插件 → 插件中心）".to_string());
    }
    if let Some(win) = app.get_webview_window(PANEL_LABEL) {
        let _ = win.show();
        let _ = win.unminimize();
        let _ = win.set_focus();
        return Ok(());
    }
    let state = PanelState {
        key: Arc::new(Mutex::new(random_hex32())),
        dir: panel_dir_for(&data),
        data,
        app: Some(app.clone()),
    };
    let (port, key) = next_session(state)?;
    let url = format!(
        "http://127.0.0.1:{port}/{PANEL_HTML}?k={key}&lang={}&theme={}",
        urlencoding(lang),
        theme_str()
    );
    let masked = format!(
        "http://127.0.0.1:{port}/{PANEL_HTML}?k=***&lang={}&theme={}",
        urlencoding(lang),
        theme_str()
    );
    let title = panel_window_title(lang).to_string();
    let handle = app.clone();
    let spawned = std::thread::Builder::new()
        .name("workshop-panel-open".to_string())
        .spawn(move || {
            let app2 = handle.clone();
            let _ = handle.run_on_main_thread(move || {
                // 幂等：已经有窗口就只唤出（建窗是异步 post，连点两次会排两个任务）
                if let Some(win) = app2.get_webview_window(PANEL_LABEL) {
                    let _ = win.show();
                    let _ = win.unminimize();
                    let _ = win.set_focus();
                    return;
                }
                match plugins::open_panel_window_with_label(
                    &app2,
                    PANEL_LABEL,
                    &url,
                    &title,
                    PANEL_SIZE,
                    PANEL_MIN_SIZE,
                ) {
                    Ok(win) => {
                        win.on_window_event(|event| {
                            if let tauri::WindowEvent::Destroyed = event {
                                panel_window_destroyed();
                            }
                        });
                        crate::log_runtime_opt(&format!("[workshop] 面板窗口已创建：{masked}"));
                    }
                    Err(e) => {
                        crate::log_runtime_opt(&format!("[workshop] 面板窗口创建失败：{e}"))
                    }
                }
            });
        });
    if let Err(e) = spawned {
        return Err(format!("起后台线程去开面板窗口失败：{e}"));
    }
    Ok(())
}

/* ───────────────────────────── 单测 ───────────────────────────── */

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU32;

    static SEQ: AtomicU32 = AtomicU32::new(0);

    /// 每个测试一个独立临时目录（与 `plugins.rs` 同一套模板），结束自删。
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let n = SEQ.fetch_add(1, Ordering::SeqCst);
            let p = std::env::temp_dir().join(format!(
                "am0042-{tag}-{}-{}-{}",
                std::process::id(),
                unix_now(),
                n
            ));
            std::fs::create_dir_all(&p).expect("建临时目录");
            TempDir(p)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// 全局会话态（`PANEL_SERVER` / `ACTIVE_CONNS`）与自动更新互斥位的串行守卫。
    ///
    /// 坑 #169 同一条纪律：**获取时先复位**（上一个用例留下的 key / 服务 / 忙位
    /// 会污染下一个），socket 测试结束也要 `stop_panel_server()`。
    fn session_guard() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        stop_panel_server();
        PANEL_UPDATE_BUSY.store(false, Ordering::SeqCst);
        g
    }

    /// 临时 zip 文件是 `%TEMP%/assetmanager-plugin-<pid>-<nanos>.zip` —— 查「删没删」要串行。
    fn temp_file_guard() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn state_at(dir: &Path, data: &Path, key: &str) -> PanelState {
        PanelState {
            key: Arc::new(Mutex::new(key.to_string())),
            dir: dir.to_path_buf(),
            data: data.to_path_buf(),
            app: None,
        }
    }

    fn req(method: &str, path: &str, key: Option<&str>, body: Vec<u8>) -> HttpRequest {
        let mut headers: Vec<(String, String)> = Vec::new();
        if let Some(k) = key {
            headers.push(("x-workshop-key".to_string(), k.to_string()));
        }
        HttpRequest {
            method: method.to_string(),
            path: path.to_string(),
            query: String::new(),
            headers,
            body,
        }
    }

    fn body_json(res: &HttpResponse) -> Value {
        serde_json::from_slice(&res.body).unwrap_or(Value::Null)
    }

    fn good_meta(sha: &str, size: Option<u64>, version: Option<&str>) -> PanelMeta {
        PanelMeta {
            version: version.map(str::to_string),
            sha256: Some(sha.to_string()),
            size,
        }
    }

    fn make_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut buf: Vec<u8> = Vec::new();
        {
            let mut w = zip::ZipWriter::new(std::io::Cursor::new(&mut buf));
            let opts = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            for (name, body) in entries {
                w.start_file(*name, opts).unwrap();
                w.write_all(body).unwrap();
            }
            w.finish().unwrap();
        }
        buf
    }

    fn wfile(path: &str, bytes: &[u8]) -> WorkshopFile {
        WorkshopFile {
            path: path.to_string(),
            sha256: sha256_hex(bytes),
            url: "https://raw.githubusercontent.com/706972745/Manager-Workshop/main/x".to_string(),
            size: bytes.len() as u64,
        }
    }

    fn payloads_of(entries: &[(&str, &[u8])]) -> Vec<(String, Vec<u8>)> {
        entries
            .iter()
            .map(|(p, b)| (p.to_string(), b.to_vec()))
            .collect()
    }

    const MANIFEST_AM_ONE: &str = r#"{"id":"AM-GATE-ONE","name":"闸门示例","version":"1.2.3","apiLevel":1,"entry":"main.py","permissions":["read:assets"]}"#;
    const MANIFEST_AM_DEMO: &str = r#"{"id":"AM-DEMO-ONE","name":"示例插件","version":"1.0.0","apiLevel":1,"entry":"main.py","interpreter":"python"}"#;

    fn http_raw(port: u16, payload: &[u8]) -> String {
        let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).expect("连不上本地面板服务");
        let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
        let _ = s.set_write_timeout(Some(Duration::from_secs(5)));
        s.write_all(payload).expect("写请求失败");
        let mut buf: Vec<u8> = Vec::new();
        let _ = s.read_to_end(&mut buf);
        String::from_utf8_lossy(&buf).into_owned()
    }

    fn http_get(port: u16, path: &str, key: Option<&str>) -> String {
        let mut text = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n");
        if let Some(k) = key {
            text.push_str(&format!("x-workshop-key: {k}\r\n"));
        }
        text.push_str("\r\n");
        http_raw(port, text.as_bytes())
    }

    /* ---------------- AC-42-1：已安装双信号 ---------------- */

    #[test]
    fn panel_installed_requires_both_signals() {
        assert!(panel_installed(true, true));
        assert!(
            !panel_installed(true, false),
            "prefs 说装了但 workshop.html 没了 → 不算装了"
        );
        assert!(
            !panel_installed(false, true),
            "文件在但 prefs 没记 → 不算装了"
        );
        assert!(!panel_installed(false, false));
    }

    #[test]
    fn panel_status_reports_dir_and_version() {
        let tmp = TempDir::new("status");
        let data = tmp.path().join("data");
        // 没装：installed=false、dir 仍然是 <data>/workshop
        let st0 = panel_status_for(&data);
        assert!(!st0.installed);
        assert_eq!(st0.version, None);
        assert_eq!(Path::new(&st0.dir), panel_dir_for(&data).as_path());
        assert_eq!(panel_dir_for(&data), data.join("workshop"));

        let dir = panel_dir_for(&data);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(PANEL_HTML), b"<html></html>").unwrap();
        crate::update_ui_prefs(&data, |p| {
            p.workshop_installed = true;
            p.workshop_panel_version = Some("1.2.3".to_string());
            Ok(())
        })
        .unwrap();
        let st = panel_status_for(&data);
        assert!(st.installed, "prefs 标记 + 文件都在 → 已安装");
        assert_eq!(st.version.as_deref(), Some("1.2.3"), "version 取 prefs");
        assert_eq!(Path::new(&st.dir), dir.as_path(), "dir = <data>/workshop");

        // 手删 workshop.html → 立刻翻成未安装（AC-42-1 的实机判据的单测版）
        std::fs::remove_file(dir.join(PANEL_HTML)).unwrap();
        let st2 = panel_status_for(&data);
        assert!(!st2.installed, "文件没了就不是已安装");
        assert_eq!(
            st2.version.as_deref(),
            Some("1.2.3"),
            "version 仍取 prefs，不因为文件没了就丢"
        );
    }

    /* ---------------- AC-42-2 / 3：面板包校验 ---------------- */

    #[test]
    fn verify_panel_bytes_rejects_missing_sha() {
        let body = b"panel-bytes";
        let meta = PanelMeta {
            version: Some("1.0.0".to_string()),
            sha256: None,
            size: None,
        };
        let err = verify_panel_bytes(&meta, body).unwrap_err();
        assert!(err.contains("sha256"), "{err}");
        let meta = good_meta("   ", None, Some("1.0.0"));
        assert!(verify_panel_bytes(&meta, body).is_err(), "空白 sha 也算缺");
    }

    #[test]
    fn verify_panel_bytes_rejects_short_sha() {
        let body = b"panel-bytes";
        let meta = good_meta("abc123", None, Some("1.0.0"));
        let err = verify_panel_bytes(&meta, body).unwrap_err();
        assert!(err.contains("sha256"), "{err}");
    }

    #[test]
    fn verify_panel_bytes_rejects_non_hex_sha() {
        let body = b"panel-bytes";
        let meta = good_meta(&"g".repeat(64), None, Some("1.0.0"));
        assert!(verify_panel_bytes(&meta, body).is_err(), "非 hex 的 64 位也要拒");
    }

    #[test]
    fn verify_panel_bytes_rejects_sha_mismatch() {
        let body = b"panel-bytes";
        let meta = good_meta(&"0".repeat(64), None, Some("1.0.0"));
        let err = verify_panel_bytes(&meta, body).unwrap_err();
        assert!(err.contains("sha256 校验失败"), "{err}");
    }

    #[test]
    fn verify_panel_bytes_rejects_size_mismatch() {
        let body = b"panel-bytes";
        let sha = sha256_hex(body);
        let meta = good_meta(&sha, Some(body.len() as u64 + 1), Some("1.0.0"));
        let err = verify_panel_bytes(&meta, body).unwrap_err();
        assert!(err.contains("大小不符"), "{err}");
    }

    #[test]
    fn verify_panel_bytes_rejects_missing_version() {
        let body = b"panel-bytes";
        let sha = sha256_hex(body);
        for meta in [
            good_meta(&sha, None, None),
            good_meta(&sha, None, Some("  ")),
        ] {
            let err = verify_panel_bytes(&meta, body).unwrap_err();
            assert!(err.contains("版本"), "{err}");
        }
    }

    #[test]
    fn verify_panel_bytes_accepts_good_package() {
        let body = b"panel-bytes";
        let sha = sha256_hex(body);
        let meta = good_meta(&sha, Some(body.len() as u64), Some(" 1.0.0 "));
        assert_eq!(verify_panel_bytes(&meta, body).unwrap(), "1.0.0");
        // size 缺省 / 0 → 只看 sha256
        assert_eq!(
            verify_panel_bytes(&good_meta(&sha, None, Some("1.0.0")), body).unwrap(),
            "1.0.0"
        );
        assert_eq!(
            verify_panel_bytes(&good_meta(&sha, Some(0), Some("1.0.0")), body).unwrap(),
            "1.0.0"
        );
        // sha 大小写都认
        let upper = sha.to_uppercase();
        assert_eq!(
            verify_panel_bytes(&good_meta(&upper, None, Some("1.0.0")), body).unwrap(),
            "1.0.0"
        );
    }

    #[test]
    fn panel_size_limits() {
        assert_eq!(PANEL_MAX_BYTES, 20 * 1024 * 1024, "上限就是 20MB");
        // 20MB + 1 → 拒
        let big = vec![0u8; (PANEL_MAX_BYTES + 1) as usize];
        let sha = sha256_hex(&big);
        let err = verify_panel_bytes(&good_meta(&sha, Some(big.len() as u64), Some("1.0.0")), &big)
            .unwrap_err();
        assert!(err.contains("太大"), "{err}");
        // 正好 20MB → 过
        let ok = vec![0u8; PANEL_MAX_BYTES as usize];
        let sha = sha256_hex(&ok);
        assert!(verify_panel_bytes(&good_meta(&sha, Some(ok.len() as u64), Some("1.0.0")), &ok).is_ok());
        // 下载循环的「已下载 > 上限」判据（纯函数）
        assert!(download_cap_check(PANEL_MAX_BYTES, PANEL_MAX_BYTES).is_ok());
        assert!(download_cap_check(PANEL_MAX_BYTES + 1, PANEL_MAX_BYTES).is_err());
    }

    #[test]
    fn parse_panel_meta_gives_human_error_on_garbage() {
        assert!(parse_panel_meta(b"not json").unwrap_err().contains("panel-am-meta.json"));
        let ok = parse_panel_meta(br#"{"version":"1.0.0","sha256":"aa","size":3}"#).unwrap();
        assert_eq!(ok.version.as_deref(), Some("1.0.0"));
        assert_eq!(ok.size, Some(3));
    }

    /* ---------------- AC-42-4：解包白名单 / 换装 / 回滚 / 保留缓存 ---------------- */

    #[test]
    fn extract_panel_zip_whitelist_rejects_foreign_entries() {
        let tmp = TempDir::new("zipwl");
        let dir = tmp.path().join("workshop");
        for bad in [
            "../escape.html",
            "/abs.html",
            "assets\\x.js",
            "C:evil.js",
            "other.txt",
            "index-cache.json",
            "assets/../../x.js",
        ] {
            let bytes = make_zip(&[(PANEL_HTML, b"<html>"), (bad, b"x")]);
            let err = extract_panel_zip(&bytes, &dir).unwrap_err();
            assert!(
                err.contains("不该有") || err.contains("越界"),
                "非法条目 {bad} 必须被拒：{err}"
            );
            assert!(!dir.exists(), "拒了就不许换装");
            assert!(
                !dir.with_file_name(STAGING_NAME).exists(),
                "staging 必须清掉"
            );
            assert!(!tmp.path().join("escape.html").exists());
        }
    }

    #[test]
    fn extract_panel_zip_missing_html() {
        let tmp = TempDir::new("zipnohtml");
        let dir = tmp.path().join("workshop");
        let bytes = make_zip(&[("assets/index-x.js", b"1")]);
        let err = extract_panel_zip(&bytes, &dir).unwrap_err();
        assert!(err.contains(PANEL_HTML), "{err}");
        assert!(!dir.exists());
        assert!(!dir.with_file_name(STAGING_NAME).exists());
    }

    #[test]
    fn extract_panel_zip_preserves_index_cache() {
        let tmp = TempDir::new("zipcache");
        let data = tmp.path();
        let dir = panel_dir_for(data);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(PANEL_HTML), b"old").unwrap();
        std::fs::write(index_cache_path_for(data), b"{\"cached\":true}").unwrap();

        let bytes = make_zip(&[(PANEL_HTML, b"new"), ("assets/a.js", b"1")]);
        extract_panel_zip(&bytes, &dir).unwrap();
        assert_eq!(std::fs::read(dir.join(PANEL_HTML)).unwrap(), b"new");
        assert!(dir.join("assets").join("a.js").is_file());
        assert_eq!(
            std::fs::read(index_cache_path_for(data)).unwrap(),
            b"{\"cached\":true}",
            "换装必须保留清单缓存（D-03）"
        );
        assert!(
            !data.join(BACKUP_NAME).exists(),
            "备份目录要删掉"
        );
    }

    #[test]
    fn extract_panel_zip_rollback_keeps_old_panel() {
        let tmp = TempDir::new("ziprollback");
        let dir = tmp.path().join("workshop");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(PANEL_HTML), b"old").unwrap();
        let staging = dir.with_file_name(STAGING_NAME);
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::write(staging.join(PANEL_HTML), b"new").unwrap();

        // 注入：第 2 次 rename（staging → dir）失败 → 必须回滚旧面板
        let calls = std::cell::Cell::new(0usize);
        let rename = |from: &Path, to: &Path| -> std::io::Result<()> {
            calls.set(calls.get() + 1);
            if calls.get() == 2 {
                return Err(std::io::Error::other("注入的失败"));
            }
            std::fs::rename(from, to)
        };
        let err = swap_panel_dirs(&staging, &dir, None, &rename).unwrap_err();
        assert!(err.contains("安装新面板失败"), "{err}");
        assert_eq!(
            std::fs::read(dir.join(PANEL_HTML)).unwrap(),
            b"old",
            "回滚后旧面板必须还在（还能打开）"
        );
        assert!(!staging.exists(), "staging 要清掉");
    }

    /* ---------------- AC-42-5：进度载荷 ---------------- */

    #[test]
    fn progress_frames_shape_and_last_frame() {
        let v = serde_json::to_value(PanelProgress {
            phase: "download".to_string(),
            received: 3,
            total: 9,
        })
        .unwrap();
        let obj = v.as_object().expect("载荷必须是对象");
        assert_eq!(obj.len(), 3, "载荷只能有 phase/received/total：{v}");
        assert_eq!(v["phase"], "download");
        assert_eq!(v["received"], 3);
        assert_eq!(v["total"], 9);
        assert!(v.get("percent").is_none(), "不许带 FM 的 percent");
        // 节流阈值 = 250ms（≤4 帧/秒）
        assert_eq!(PROGRESS_THROTTLE_MS, 250);
        // 最后一帧：received === total === 实际字节数
        let last = progress_last_frame(7);
        assert_eq!(last.phase, "done");
        assert_eq!(last.received, 7);
        assert_eq!(last.total, 7, "total 未知时最后也要补成实际字节数");
        // app == None 时发帧不许 panic（单测走这条路）
        emit_progress(None, "download", 0, 0);
        emit_progress_frame(None, &last);
    }

    /* ---------------- AC-42-6：卸载面板 ---------------- */

    #[test]
    fn uninstall_panel_clears_dir_and_prefs() {
        let tmp = TempDir::new("unpanel");
        let data = tmp.path();
        let dir = panel_dir_for(data);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(PANEL_HTML), b"<html>").unwrap();
        std::fs::write(index_cache_path_for(data), b"{\"c\":1}").unwrap();
        crate::update_ui_prefs(data, |p| {
            p.workshop_installed = true;
            p.workshop_panel_version = Some("1.0.0".to_string());
            p.workshop_tour_done = true;
            Ok(())
        })
        .unwrap();
        assert!(panel_status_for(data).installed);

        let st = uninstall_panel_files(data).expect("卸载应成功");
        assert!(!st.installed);
        assert_eq!(st.version, None);
        assert!(!dir.exists(), "面板目录（含清单缓存）要删掉");
        let prefs = crate::read_ui_prefs_at(data);
        assert!(!prefs.workshop_installed);
        assert_eq!(prefs.workshop_panel_version, None);
        assert!(!prefs.workshop_tour_done, "卸载要复位首次导览");

        // 目录不在了再卸一次也不报错
        assert!(uninstall_panel_files(data).is_ok(), "没目录也要能卸");
    }

    #[test]
    fn uninstall_panel_makes_open_panel_refuse() {
        let tmp = TempDir::new("unopen");
        let data = tmp.path();
        assert!(!panel_status_for(data).installed);
        // open_panel 要 AppHandle（单测造不出来）→ 读源码钉住「第一道判断就是 installed」
        let src = include_str!("workshop.rs");
        let at = src.find("pub fn open_panel(").expect("找不到 open_panel");
        let body = &src[at..(at + 600).min(src.len())];
        assert!(
            body.contains("if !status.installed"),
            "open_panel 必须先判 installed（AC-42-6：未装要给「还没安装」而不是白屏）"
        );
        assert!(body.contains("还没安装"), "未装必须给「还没安装」人话错误");
    }

    /* ---------------- AC-42-7：自动更新 ---------------- */

    #[test]
    fn autoupdate_should_check_follows_the_gates() {
        let now = 1_700_000_000u64;
        let ttl = PANEL_CHECK_TTL_SECS;
        assert_eq!(ttl, 6 * 3600, "TTL 必须是 6 小时");
        assert!(
            autoupdate_should_check(true, true, 0, now, ttl),
            "开关开 + 已装 + 从没查过 → 该查"
        );
        assert!(
            autoupdate_should_check(true, true, now - ttl, now, ttl),
            "刚好满 6h → 该查"
        );
        assert!(
            !autoupdate_should_check(false, true, 0, now, ttl),
            "关了自动更新 → 一次都不查"
        );
        assert!(
            !autoupdate_should_check(true, false, 0, now, ttl),
            "面板没装 → 不查也不自动装"
        );
        assert!(
            !autoupdate_should_check(true, true, now - ttl + 1, now, ttl),
            "6h 内 → 跳过"
        );
        assert!(
            !autoupdate_should_check(true, true, now + 100, now, ttl),
            "时钟倒退也不能炸（saturating）"
        );
    }

    #[test]
    fn panel_is_newer_compares_versions() {
        assert!(panel_is_newer("1.0.1", Some("1.0.0")));
        assert!(panel_is_newer("v2.0.0", Some("1.9.9")), "v 前缀照认");
        assert!(!panel_is_newer("1.0.0", Some("1.0.0")), "相等 → 不更新");
        assert!(!panel_is_newer("0.9.0", Some("1.0.0")));
        assert!(
            panel_is_newer("1.0.0", None),
            "本机版本缺失 → 视为需要更新（宁可重装一次）"
        );
        assert!(
            panel_is_newer("1.0.0", Some("不是版本号")),
            "本机版本解析不出 → 视为需要更新"
        );
        assert!(
            !panel_is_newer("不是版本号", Some("1.0.0")),
            "远端解析不出 → 不更新"
        );
    }

    #[test]
    fn acquire_panel_update_is_mutually_exclusive() {
        let _g = session_guard();
        let first = acquire_panel_update().expect("第一次应抢到");
        assert!(acquire_panel_update().is_none(), "在跑时第二次必须抢不到");
        drop(first);
        assert!(acquire_panel_update().is_some(), "drop 之后应能再抢到");
    }

    #[test]
    fn autoupdate_early_return_reports_checked_false() {
        let out = initial_outcome(Some("1.0.0"));
        assert!(!out.checked);
        assert!(!out.updated);
        assert_eq!(out.from.as_deref(), Some("1.0.0"));
        assert_eq!(out.version.as_deref(), Some("1.0.0"));
        assert!(out.to.is_none());
        assert!(out.error.is_none());
        let v = serde_json::to_value(&out).unwrap();
        for k in ["checked", "updated", "from", "to", "version", "error"] {
            assert!(v.get(k).is_some(), "camelCase 键 {k} 必须存在：{v}");
        }
    }

    /* ---------------- AC-42-8 / 9：回环服务与会话 key ---------------- */

    #[test]
    fn random_hex32_shape() {
        let a = random_hex32();
        let b = random_hex32();
        assert_eq!(a.len(), 32, "会话 key 必须 32 位十六进制：{a}");
        assert!(
            a.chars().all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c)),
            "只准小写 hex：{a}"
        );
        assert_ne!(a, b, "两次随机必须不同");
    }

    #[test]
    fn key_ok_requires_exact_header() {
        let tmp = TempDir::new("keyok");
        let good = "abcdef0123456789abcdef0123456789";
        let st = state_at(tmp.path(), tmp.path(), good);
        assert!(key_ok(&st, &[("x-workshop-key".to_string(), good.to_string())]));
        assert!(!key_ok(&st, &[]), "缺头 → 拒");
        assert!(
            !key_ok(
                &st,
                &[("x-workshop-key".to_string(), good.to_uppercase())]
            ),
            "大小写不同 → 拒"
        );
        assert!(!key_ok(
            &st,
            &[("x-workshop-key".to_string(), "short".to_string())]
        ));
        assert!(!key_ok(
            &st,
            &[("x-workshop-key".to_string(), format!("{good}0"))]
        ));
        assert!(
            !key_ok(&st, &[("x-workshop-key ".to_string(), good.to_string())]),
            "头名带空格不认"
        );
        assert!(
            !key_ok(&st, &[("X-Workshop-Key".to_string(), good.to_string())]),
            "头名必须已小写（parse_http_head 负责小写化）"
        );
    }

    #[test]
    fn server_binds_loopback_only() {
        let l = bind_panel_listener().expect("应能绑 127.0.0.1:0");
        let addr = l.local_addr().expect("取监听地址");
        assert_eq!(addr.ip().to_string(), "127.0.0.1", "只准绑回环地址");
        assert_ne!(addr.port(), 0, "端口必须是系统分配的随机空闲端口");
        drop(l);
    }

    #[test]
    fn http_roundtrip_requires_session_key_and_rejects_old_key() {
        let _g = session_guard();
        let tmp = TempDir::new("http");
        let data = tmp.path().join("data");
        let dir = panel_dir_for(&data);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(PANEL_HTML), b"<html>panel</html>").unwrap();
        std::fs::create_dir_all(dir.join("assets")).unwrap();
        std::fs::write(dir.join("assets").join("index-abc.js"), b"console.log(1)").unwrap();

        let first_key = "0123456789abcdef0123456789abcdef";
        let (port, key1) = next_session(state_at(&dir, &data, first_key)).expect("应起得来服务");
        assert_eq!(key1, first_key, "第一次会话用传进来的 key");
        assert_ne!(port, 0);

        // 静态资源免 key（AC-42-8）
        let r = http_get(port, "/workshop.html", None);
        assert!(r.starts_with("HTTP/1.1 200"), "{r}");
        assert!(r.contains("text/html; charset=utf-8"), "{r}");
        assert!(r.contains("X-Content-Type-Options: nosniff"), "{r}");
        assert!(r.contains("Cache-Control: no-store"), "{r}");
        let r = http_get(port, "/assets/index-abc.js", None);
        assert!(r.starts_with("HTTP/1.1 200"), "{r}");
        assert!(r.contains("text/javascript; charset=utf-8"), "{r}");
        // 根路径也给面板页
        let r = http_get(port, "/", None);
        assert!(r.starts_with("HTTP/1.1 200"), "{r}");

        // /api/* 缺 key / 错 key → 401（且 401 体带「会话已失效」）
        let r = http_get(port, "/api/plugins", None);
        assert!(r.starts_with("HTTP/1.1 401"), "{r}");
        assert!(r.contains("会话已失效"), "{r}");
        let r = http_get(port, "/api/plugins", Some("00000000000000000000000000000000"));
        assert!(r.starts_with("HTTP/1.1 401"), "{r}");
        // 对 key → 200
        let r = http_get(port, "/api/plugins", Some(first_key));
        assert!(r.starts_with("HTTP/1.1 200"), "{r}");

        // 轮换（下次开会话）→ key 变了
        let (port2, key2) = next_session(state_at(&dir, &data, "ffffffffffffffffffffffffffffffff"))
            .expect("第二次会话应复用同一个服务");
        assert_eq!(port2, port, "端口保持不变（只换 key）");
        assert_ne!(key2, key1, "每次会话都要换 key");
        // 旧 key 立刻 401
        let r = http_get(port, "/api/plugins", Some(first_key));
        assert!(r.starts_with("HTTP/1.1 401"), "旧 key 必须 401：{r}");
        let r = http_get(port, "/api/plugins", Some(&key2));
        assert!(r.starts_with("HTTP/1.1 200"), "{r}");

        // 关窗（销毁）→ 作废 key
        invalidate_session_key();
        let r = http_get(port, "/api/plugins", Some(&key2));
        assert!(r.starts_with("HTTP/1.1 401"), "窗销毁后旧 key 也必须 401：{r}");

        // 未知路径 → 404；错方法 → 405
        let r = http_get(port, "/api/nope", None);
        assert!(r.starts_with("HTTP/1.1 404"), "{r}");
        let bad = format!("POST /api/plugins HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: 0\r\n\r\n");
        let r = http_raw(port, bad.as_bytes());
        assert!(r.starts_with("HTTP/1.1 405"), "{r}");

        stop_panel_server();
    }

    #[test]
    fn next_session_restarts_server_when_panel_dir_changes() {
        let _g = session_guard();
        let tmp = TempDir::new("dirswitch");
        let data = tmp.path();
        let dir_a = panel_dir_for(data);
        let dir_b = tmp.path().join("workshop2");
        std::fs::create_dir_all(&dir_a).unwrap();
        std::fs::write(dir_a.join(PANEL_HTML), b"<html>A</html>").unwrap();
        std::fs::create_dir_all(&dir_b).unwrap();
        std::fs::write(dir_b.join(PANEL_HTML), b"<html>B</html>").unwrap();

        let key_a = "11111111111111111111111111111111";
        let (port_a, got_a) = next_session(state_at(&dir_a, data, key_a)).unwrap();
        assert_eq!(got_a, key_a);
        let r = http_get(port_a, "/workshop.html", None);
        assert!(r.contains("<html>A</html>"), "{r}");

        // 数据根 / 面板目录换了（am_set_data_root）→ 必须重起一扇，不能拿旧目录糊弄新会话
        let key_b = "22222222222222222222222222222222";
        let (port_b, got_b) = next_session(state_at(&dir_b, data, key_b)).unwrap();
        assert_eq!(got_b, key_b, "新服务用新的 key");
        let r = http_get(port_b, "/workshop.html", None);
        assert!(r.contains("<html>B</html>"), "新目录的文件：{r}");
        let r = http_get(port_b, "/api/plugins", Some(key_a));
        assert!(r.starts_with("HTTP/1.1 401"), "旧 key 在新服务上不认：{r}");

        stop_panel_server();
    }

    #[test]
    fn socket_rejects_oversize_body_without_reading_it() {
        let _g = session_guard();
        let tmp = TempDir::new("oversize");
        let data = tmp.path().join("data");
        let dir = panel_dir_for(&data);
        std::fs::create_dir_all(&dir).unwrap();
        let key = "aaaaaaaabbbbbbbbccccccccdddddddd";
        let (port, _) = next_session(state_at(&dir, &data, key)).unwrap();
        // Content-Length 超过 64KiB → 413，服务端不读正文
        let head = format!(
            "POST /api/install HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nx-workshop-key: {key}\r\nContent-Length: {}\r\n\r\n",
            POST_BODY_MAX + 1
        );
        let r = http_raw(port, head.as_bytes());
        assert!(r.starts_with("HTTP/1.1 413"), "{r}");
        stop_panel_server();
    }

    /* ---------------- AC-42-10：静态资源 ---------------- */

    #[test]
    fn assets_path_traversal_rejected() {
        let tmp = TempDir::new("traversal");
        let data = tmp.path();
        let dir = panel_dir_for(data);
        std::fs::create_dir_all(dir.join("assets")).unwrap();
        std::fs::write(dir.join("assets").join("ok.js"), b"ok").unwrap();
        std::fs::write(data.join("secret.txt"), b"TOPSECRET").unwrap();
        let st = state_at(&dir, data, "k");

        for bad in [
            "../secret.txt",
            "..",
            "/abs.js",
            "a\\b.js",
            "C:evil.js",
            "sub/../../secret.txt",
            "",
        ] {
            let res = handle_request(&st, &req("GET", &format!("/assets/{bad}"), None, vec![]));
            assert!(
                res.status == 400 || res.status == 404,
                "非法路径 {bad:?} 必须是 400/404，实际 {}",
                res.status
            );
            let text = String::from_utf8_lossy(&res.body).into_owned();
            assert!(!text.contains("TOPSECRET"), "不许把目录外文件读出来：{text}");
        }
        // 编码过的穿越：decode 之后再过 safe_rel_path
        let decoded = decode_path("/assets/%2e%2e/secret.txt").unwrap();
        assert_eq!(decoded, "/assets/../secret.txt");
        let res = handle_request(&st, &req("GET", &decoded, None, vec![]));
        assert_eq!(res.status, 400);
        // 正常资源 200
        let res = handle_request(&st, &req("GET", "/assets/ok.js", None, vec![]));
        assert_eq!(res.status, 200);
        assert_eq!(res.content_type, "text/javascript; charset=utf-8");
        // 不存在 → 404 人话
        let res = handle_request(&st, &req("GET", "/assets/nope.js", None, vec![]));
        assert_eq!(res.status, 404);
        assert!(body_json(&res)["error"].as_str().unwrap().contains("找不到资源"));
    }

    #[test]
    fn content_type_table() {
        assert_eq!(content_type_for("assets/a.js"), "text/javascript; charset=utf-8");
        assert_eq!(content_type_for("a.mjs"), "text/javascript; charset=utf-8");
        assert_eq!(content_type_for("a.css"), "text/css; charset=utf-8");
        assert_eq!(content_type_for("workshop.html"), "text/html; charset=utf-8");
        assert_eq!(content_type_for("a.json"), "application/json; charset=utf-8");
        assert_eq!(content_type_for("a.map"), "application/json; charset=utf-8");
        assert_eq!(content_type_for("a.svg"), "image/svg+xml");
        assert_eq!(content_type_for("a.png"), "image/png");
        assert_eq!(content_type_for("a.jpg"), "image/jpeg");
        assert_eq!(content_type_for("a.jpeg"), "image/jpeg");
        assert_eq!(content_type_for("a.woff2"), "font/woff2");
        assert_eq!(content_type_for("a.woff"), "font/woff");
        assert_eq!(content_type_for("a.ttf"), "font/ttf");
        assert_eq!(content_type_for("a.ico"), "image/x-icon");
        assert_eq!(content_type_for("a.bin"), "application/octet-stream");
        assert_eq!(content_type_for("noext"), "application/octet-stream");
        assert_eq!(content_type_for("assets/dir/a.JS"), "text/javascript; charset=utf-8");
    }

    /* ---------------- AC-42-11：清单缓存 ---------------- */

    #[test]
    fn index_cache_roundtrip() {
        let tmp = TempDir::new("idxcache");
        let data = tmp.path();
        let key = "0123456789abcdef0123456789abcdef";
        let st = state_at(&panel_dir_for(data), data, key);
        // 无缓存 → {"cache": null}
        let res = handle_request(&st, &req("GET", "/api/index-cache", Some(key), vec![]));
        assert_eq!(res.status, 200);
        assert_eq!(body_json(&res), json!({ "cache": Value::Null }));
        // POST 后 GET 读回同内容
        let body = br#"{"fetchedAt":123,"entries":[{"id":"AM-A-B"}]}"#.to_vec();
        let res = handle_request(&st, &req("POST", "/api/index-cache", Some(key), body));
        assert_eq!(res.status, 200, "{}", String::from_utf8_lossy(&res.body));
        assert_eq!(body_json(&res), json!({ "ok": true }));
        let res = handle_request(&st, &req("GET", "/api/index-cache", Some(key), vec![]));
        let v = body_json(&res);
        assert_eq!(v["cache"]["fetchedAt"], 123);
        assert_eq!(v["cache"]["entries"][0]["id"], "AM-A-B");
        // 缓存就在 <data>/workshop/ 下
        assert!(index_cache_path_for(data).is_file());
        assert_eq!(
            index_cache_path_for(data),
            data.join("workshop").join("index-cache.json")
        );
        // 缺 key → 401
        let res = handle_request(&st, &req("GET", "/api/index-cache", None, vec![]));
        assert_eq!(res.status, 401);
    }

    #[test]
    fn index_cache_rejects_oversize_and_bad_json() {
        let tmp = TempDir::new("idxbad");
        let data = tmp.path();
        let key = "0123456789abcdef0123456789abcdef";
        let st = state_at(&panel_dir_for(data), data, key);
        // 先写一份好的
        let res = handle_request(
            &st,
            &req("POST", "/api/index-cache", Some(key), br#"{"ok":1}"#.to_vec()),
        );
        assert_eq!(res.status, 200);
        let before = std::fs::read(index_cache_path_for(data)).unwrap();
        // 超 4MiB → 413，文件字节不变
        let big = vec![b'x'; INDEX_CACHE_MAX_BYTES + 1];
        let res = handle_request(&st, &req("POST", "/api/index-cache", Some(key), big));
        assert_eq!(res.status, 413);
        assert!(
            body_json(&res)["error"].as_str().unwrap().contains("清单缓存过大"),
            "{:?}",
            body_json(&res)
        );
        assert_eq!(std::fs::read(index_cache_path_for(data)).unwrap(), before);
        // 坏 JSON → 400
        let res = handle_request(
            &st,
            &req("POST", "/api/index-cache", Some(key), b"not json".to_vec()),
        );
        assert_eq!(res.status, 400);
        assert!(body_json(&res)["error"].as_str().unwrap().contains("合法 JSON"));
        assert_eq!(std::fs::read(index_cache_path_for(data)).unwrap(), before);
        // 手写垃圾进文件 → GET 当无缓存
        std::fs::write(index_cache_path_for(data), b"{{{").unwrap();
        let res = handle_request(&st, &req("GET", "/api/index-cache", Some(key), vec![]));
        assert_eq!(body_json(&res), json!({ "cache": Value::Null }));
    }

    /* ---------------- AC-42-12：/api/plugins 载荷 ---------------- */

    #[test]
    fn api_plugins_payload_shape() {
        let tmp = TempDir::new("apiplugins");
        let data = tmp.path();
        // 放一个已装插件，清单里要能看出来
        let pdir = data.join("plugins").join("AM-DEMO-ONE");
        std::fs::create_dir_all(&pdir).unwrap();
        std::fs::write(pdir.join("plugin.json"), MANIFEST_AM_DEMO).unwrap();
        std::fs::write(pdir.join("main.py"), b"print(1)").unwrap();

        let key = "0123456789abcdef0123456789abcdef";
        let st = state_at(&panel_dir_for(data), data, key);
        let res = handle_request(&st, &req("GET", "/api/plugins", Some(key), vec![]));
        assert_eq!(res.status, 200, "{}", String::from_utf8_lossy(&res.body));
        let v = body_json(&res);
        let obj = v.as_object().expect("必须是对象");
        let mut keys: Vec<&str> = obj.keys().map(String::as_str).collect();
        keys.sort();
        assert_eq!(
            keys,
            vec!["appVersion", "plugins", "runtimes", "tourDone"],
            "键集合必须正好这四个"
        );
        assert!(obj.get("apiEnabled").is_none(), "不许返回 apiEnabled（AC-42-12）");
        assert_eq!(v["appVersion"], env!("CARGO_PKG_VERSION"));
        assert_eq!(v["tourDone"], false);
        assert!(v["runtimes"]["python"].is_boolean());
        assert!(v["runtimes"]["node"].is_boolean());
        // runtimes 与现有解释器探测同判据
        let prefs = crate::UiPrefs::default();
        assert_eq!(
            v["runtimes"]["python"].as_bool().unwrap(),
            plugins::runtime_available_in(data, &prefs, "python")
        );
        assert_eq!(
            v["runtimes"]["node"].as_bool().unwrap(),
            plugins::runtime_available_in(data, &prefs, "node")
        );
        // 已装插件简表只有 id / name / version
        let list = v["plugins"].as_array().expect("plugins 必须是数组");
        assert_eq!(list.len(), 1);
        let p = list[0].as_object().unwrap();
        let mut pkeys: Vec<&str> = p.keys().map(String::as_str).collect();
        pkeys.sort();
        assert_eq!(pkeys, vec!["id", "name", "version"]);
        assert_eq!(v["plugins"][0]["id"], "AM-DEMO-ONE");
        assert_eq!(v["plugins"][0]["version"], "1.0.0");

        // tourDone 跟着 prefs 走
        crate::update_ui_prefs(data, |p| {
            p.workshop_tour_done = true;
            Ok(())
        })
        .unwrap();
        let res = handle_request(&st, &req("GET", "/api/plugins", Some(key), vec![]));
        assert_eq!(body_json(&res)["tourDone"], true);

        // /api/tour-done：POST 置 true、GET 读回
        crate::update_ui_prefs(data, |p| {
            p.workshop_tour_done = false;
            Ok(())
        })
        .unwrap();
        let res = handle_request(&st, &req("POST", "/api/tour-done", Some(key), b"{}".to_vec()));
        assert_eq!(res.status, 200);
        assert_eq!(body_json(&res), json!({ "ok": true }));
        let res = handle_request(&st, &req("GET", "/api/tour-done", Some(key), vec![]));
        assert_eq!(body_json(&res)["tourDone"], true);
        assert!(crate::read_ui_prefs_at(data).workshop_tour_done);
    }

    /* ---------------- AC-42-13：open-url ---------------- */

    #[test]
    fn open_url_rejects_non_http_and_unsafe_urls() {
        for bad in [
            "file:///C:/Windows/win.ini",
            "javascript:alert(1)",
            "mailto:a@b.c",
            "ftp://github.com/x",
            "https://example.com/x",
            "https://github.com/a b",
            "https://github.com/a\nb",
            "https://github.com/a\u{0007}b",
            "http://github.com/x",
            "",
            " ",
        ] {
            assert!(validate_open_url(bad).is_err(), "应拒绝：{bad:?}");
        }
        for ok in [
            "https://github.com/706972745/Manager-Workshop",
            "https://raw.githubusercontent.com/706972745/Manager-Workshop/main/by-app/am.json",
            "https://objects.githubusercontent.com/x",
            "https://release-assets.githubusercontent.com/x",
        ] {
            assert!(validate_open_url(ok).is_ok(), "应放行：{ok}");
        }
    }

    #[test]
    fn open_url_requires_key_before_validation() {
        let tmp = TempDir::new("openurl");
        let data = tmp.path();
        let key = "kkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkk";
        let st = state_at(&panel_dir_for(data), data, key);
        let bad = json!({"url": "file:///C:/Windows/win.ini"})
            .to_string()
            .into_bytes();
        // 缺 key → 401（先鉴权、再校验）
        let res = handle_request(&st, &req("POST", "/api/open-url", None, bad.clone()));
        assert_eq!(res.status, 401);
        // 带对 key 但地址非法 → 400
        let res = handle_request(&st, &req("POST", "/api/open-url", Some(key), bad));
        assert_eq!(res.status, 400);
        // 合法地址但单测里没有 app 句柄 → 500（生产恒有句柄，见 §6.3）
        let ok = json!({"url": "https://github.com/706972745/Manager-Workshop"})
            .to_string()
            .into_bytes();
        let res = handle_request(&st, &req("POST", "/api/open-url", Some(key), ok));
        assert_eq!(res.status, 500);
    }

    #[test]
    fn host_whitelist_cases_for_workshop() {
        assert!(check_host("https://github.com/706972745/Manager-Workshop").is_ok());
        assert!(check_host("https://raw.githubusercontent.com/a/b/c.json").is_ok());
        assert!(check_host("https://objects.githubusercontent.com/x").is_ok());
        assert!(check_host("https://release-assets.githubusercontent.com/x").is_ok());
        // URL 归一后 host 都是小写，大小写两种写法都放行
        assert!(check_host("https://GITHUB.com/a").is_ok());
        // 非 https / 表外 host / 没 host / 不是 URL
        assert!(check_host("http://github.com/a").is_err());
        assert!(check_host("https://github.com.evil.example/a").is_err());
        assert!(check_host("https://evil.example/a").is_err());
        assert!(check_host("https:///nohost").is_err());
        assert!(check_host("not a url").is_err());
    }

    /* ---------------- AC-42-16：官方件 ---------------- */

    #[test]
    fn install_official_rejects_non_whitelisted_url_without_network() {
        let tmp = TempDir::new("offhost");
        let data = tmp.path();
        let st = state_at(&panel_dir_for(data), data, "kkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkk");
        let body = json!({"id":"AM-DEMO-ONE","kind":"official","url":"https://evil.example/AM-DEMO-ONE.zip"})
            .to_string()
            .into_bytes();
        let res = handle_request(&st, &req("POST", "/api/install", Some("kkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkk"), body));
        assert_eq!(res.status, 400, "非白名单地址必须 400 且不发请求");
        assert!(body_json(&res)["error"].as_str().unwrap().contains("白名单"));
        assert!(!data.join("plugins").join("AM-DEMO-ONE").exists());
    }

    fn no_plugin_temp_files() -> bool {
        let prefix = format!("assetmanager-plugin-{}-", std::process::id());
        let Ok(rd) = std::fs::read_dir(std::env::temp_dir()) else {
            return true;
        };
        !rd.flatten()
            .any(|e| e.file_name().to_string_lossy().starts_with(&prefix))
    }

    #[test]
    fn install_official_from_bytes_installs_and_removes_temp_file() {
        let _tg = temp_file_guard();
        let tmp = TempDir::new("offok");
        let data = tmp.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        let bytes = make_zip(&[
            ("AM-DEMO-ONE/plugin.json", MANIFEST_AM_DEMO.as_bytes()),
            ("AM-DEMO-ONE/main.py", b"print('hi')"),
        ]);
        let out = install_official_from_bytes(&data, &bytes).expect("应装成功");
        assert_eq!(out.id, "AM-DEMO-ONE");
        assert_eq!(out.name, "示例插件");
        assert_eq!(out.version, "1.0.0");
        assert_eq!(out.files, 0, "官方件不算文件数（与 FM 同口径）");
        let target = data.join("plugins").join("AM-DEMO-ONE");
        assert_eq!(Path::new(&out.dir), target.as_path());
        assert!(target.join("plugin.json").is_file());
        assert!(target.join("main.py").is_file());
        assert!(no_plugin_temp_files(), "临时 zip 必须删干净");
        // 装 ≠ 启（AC-42-21）
        assert!(crate::read_ui_prefs_at(&data).plugins_enabled.is_empty());
    }

    #[test]
    fn install_official_from_bytes_bad_zip_also_removes_temp_file() {
        let _tg = temp_file_guard();
        let tmp = TempDir::new("offbad");
        let data = tmp.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        let err = install_official_from_bytes(&data, b"not a zip").unwrap_err();
        assert!(err.contains("zip"), "{err}");
        assert!(!data.join("plugins").join("AM-DEMO-ONE").exists(), "失败不许落盘");
        assert!(no_plugin_temp_files(), "失败路径也要删临时文件");
    }

    /* ---------------- AC-42-17 / 18 / 19 / 20 / 21：社区件 ---------------- */

    #[test]
    fn verify_payload_rejects_missing_sha() {
        let body = b"code";
        let mut f = wfile("main.py", body);
        f.sha256 = String::new();
        assert!(verify_payload(&f, body).unwrap_err().contains("sha256"));
        f.sha256 = "   ".to_string();
        assert!(verify_payload(&f, body).is_err());
    }

    #[test]
    fn verify_payload_rejects_non_64_hex_sha() {
        let body = b"code";
        let mut f = wfile("main.py", body);
        f.sha256 = "abc123".to_string();
        let err = verify_payload(&f, body).unwrap_err();
        assert!(err.contains("sha256"), "{err}");
        f.sha256 = "g".repeat(64);
        assert!(verify_payload(&f, body).is_err());
    }

    #[test]
    fn verify_payload_rejects_sha_mismatch() {
        let f = wfile("main.py", b"code");
        let err = verify_payload(&f, b"other").unwrap_err();
        assert!(err.contains("sha256 校验失败"), "{err}");
    }

    #[test]
    fn verify_payload_rejects_size_mismatch() {
        let body = b"code";
        let mut f = wfile("main.py", body);
        f.size = 99;
        let err = verify_payload(&f, body).unwrap_err();
        assert!(err.contains("大小不符"), "{err}");
        // size = 0 → 跳过大小复核
        f.size = 0;
        assert!(verify_payload(&f, body).is_ok());
    }

    #[test]
    fn community_gate_bad_or_missing_manifest() {
        let payloads = payloads_of(&[("plugin.json", b"{ not json"), ("main.py", b"1")]);
        let err = validate_community_payload("AM-GATE-ONE", &[], &payloads).unwrap_err();
        assert!(err.contains("plugin.json"), "{err}");
        let payloads = payloads_of(&[("main.py", b"1")]);
        let err = validate_community_payload("AM-GATE-ONE", &[], &payloads).unwrap_err();
        assert!(err.contains("plugin.json"), "{err}");
    }

    #[test]
    fn community_gate_id_mismatch() {
        let payloads = payloads_of(&[
            ("plugin.json", MANIFEST_AM_ONE.as_bytes()),
            ("main.py", b"1"),
        ]);
        let err = validate_community_payload("AM-GATE-TWO", &[], &payloads).unwrap_err();
        assert!(err.contains("不一致"), "{err}");
        // id 一致 → 过
        assert!(validate_community_payload("AM-GATE-ONE", &[], &payloads).is_ok());
    }

    #[test]
    fn community_gate_api_level_too_high() {
        let m = MANIFEST_AM_ONE.replace("\"apiLevel\":1", "\"apiLevel\":2");
        let payloads = payloads_of(&[("plugin.json", m.as_bytes()), ("main.py", b"1")]);
        let err = validate_community_payload("AM-GATE-ONE", &[], &payloads).unwrap_err();
        assert!(err.contains("API 级别"), "{err}");
    }

    #[test]
    fn community_gate_missing_entry() {
        let payloads = payloads_of(&[("plugin.json", MANIFEST_AM_ONE.as_bytes())]);
        let err = validate_community_payload("AM-GATE-ONE", &[], &payloads).unwrap_err();
        assert!(err.contains("入口脚本"), "{err}");
    }

    #[test]
    fn community_gate_permissions_mismatch() {
        let payloads = payloads_of(&[
            ("plugin.json", MANIFEST_AM_ONE.as_bytes()),
            ("main.py", b"1"),
        ]);
        let declared = vec!["read:assets".to_string(), "write:curation".to_string()];
        let err = validate_community_payload("AM-GATE-ONE", &declared, &payloads).unwrap_err();
        assert!(err.contains("权限"), "{err}");
        // 排序去重后比：重复项不算不一致
        let dup = vec!["read:assets".to_string(), "read:assets".to_string()];
        assert!(validate_community_payload("AM-GATE-ONE", &dup, &payloads).is_ok());
        // 清单没写权限 → 跳过比对
        assert!(validate_community_payload("AM-GATE-ONE", &[], &payloads).is_ok());
        let exact = vec!["read:assets".to_string()];
        assert!(validate_community_payload("AM-GATE-ONE", &exact, &payloads).is_ok());
    }

    #[test]
    fn community_gate_accepts_consistent_package() {
        let payloads = payloads_of(&[
            ("plugin.json", MANIFEST_AM_ONE.as_bytes()),
            ("main.py", b"1"),
        ]);
        assert!(validate_community_payload("AM-GATE-ONE", &["read:assets".to_string()], &payloads).is_ok());
    }

    #[test]
    fn install_community_payloads_writes_nothing_when_a_file_fails_sha() {
        let tmp = TempDir::new("comfail");
        let data = tmp.path();
        let files = vec![
            wfile("plugin.json", MANIFEST_AM_ONE.as_bytes()),
            wfile("main.py", b"print('hi')"),
            wfile("README.md", b"hello"),
        ];
        // 第 3 个 payload 与清单 sha 不符
        let payloads = payloads_of(&[
            ("plugin.json", MANIFEST_AM_ONE.as_bytes()),
            ("main.py", b"print('hi')"),
            ("README.md", b"TAMPERED"),
        ]);
        let err = install_community_payloads(
            data,
            "AM-GATE-ONE",
            "plugins/am-gate-one",
            &files,
            &["read:assets".to_string()],
            payloads,
        )
        .unwrap_err();
        assert!(err.contains("sha256 校验失败"), "{err}");
        assert!(
            !data.join("plugins").join("AM-GATE-ONE").exists(),
            "校验失败零字节落盘"
        );
    }

    #[test]
    fn install_community_payloads_keeps_data_files_and_lands_in_id_dir() {
        let tmp = TempDir::new("comok");
        let data = tmp.path();
        let target = data.join("plugins").join("AM-GATE-ONE");
        std::fs::create_dir_all(&target).unwrap();
        // 预置用户数据文件 + 一个旧文件
        std::fs::write(target.join("config.json"), b"{\"mine\":true}").unwrap();
        std::fs::write(target.join("secret.bin"), b"my-secret").unwrap();
        std::fs::write(target.join("state.json"), b"{\"state\":1}").unwrap();
        std::fs::write(target.join("old.txt"), b"keep").unwrap();

        let entries: Vec<(&str, &[u8])> = vec![
            ("plugin.json", MANIFEST_AM_ONE.as_bytes()),
            ("main.py", b"print('new')"),
            ("config.json", b"{\"theirs\":true}"),
            ("secret.bin", b"their-secret"),
            ("state.json", b"{\"theirs\":1}"),
        ];
        let files: Vec<WorkshopFile> = entries.iter().map(|&(p, b)| wfile(p, b)).collect();
        let payloads = payloads_of(&entries);
        let out = install_community_payloads(
            data,
            "AM-GATE-ONE",
            "plugins/am-gate-one",
            &files,
            &["read:assets".to_string()],
            payloads,
        )
        .expect("应装成功");
        assert_eq!(out.id, "AM-GATE-ONE");
        assert_eq!(out.name, "闸门示例");
        assert_eq!(out.version, "1.2.3");
        assert_eq!(out.files, 5);
        assert_eq!(
            Path::new(&out.dir),
            target.as_path(),
            "落盘目录必须是 <data>/plugins/<id>（差异 A5）"
        );
        // 数据文件三件套：字节不变
        assert_eq!(
            std::fs::read_to_string(target.join("config.json")).unwrap(),
            "{\"mine\":true}"
        );
        assert_eq!(
            std::fs::read_to_string(target.join("secret.bin")).unwrap(),
            "my-secret"
        );
        assert_eq!(
            std::fs::read_to_string(target.join("state.json")).unwrap(),
            "{\"state\":1}"
        );
        // 其余文件照常更新；旧文件留着（原地覆盖不删用户的别的东西）
        assert_eq!(
            std::fs::read_to_string(target.join("main.py")).unwrap(),
            "print('new')"
        );
        assert!(target.join("old.txt").is_file());
        // 只有这一个插件目录（同 id 原地覆盖）
        let mut dirs: Vec<String> = std::fs::read_dir(data.join("plugins"))
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        dirs.sort();
        assert_eq!(dirs, vec!["AM-GATE-ONE".to_string()], "不许并排出第二个目录");
        // 装 ≠ 启
        assert!(
            crate::read_ui_prefs_at(data).plugins_enabled.is_empty(),
            "安装路径不写 pluginsEnabled"
        );
        assert!(!plugins::is_running("AM-GATE-ONE"), "安装路径不启动进程");
    }

    #[test]
    fn install_community_payloads_rejects_bad_dir_and_bad_id() {
        let tmp = TempDir::new("combad");
        let data = tmp.path();
        let files = vec![wfile("plugin.json", MANIFEST_AM_ONE.as_bytes())];
        let payloads = payloads_of(&[("plugin.json", MANIFEST_AM_ONE.as_bytes())]);
        let err = install_community_payloads(
            data,
            "AM-GATE-ONE",
            "plugins/../evil",
            &files,
            &[],
            payloads,
        )
        .unwrap_err();
        assert!(err.contains("目录名"), "{err}");
        let payloads = payloads_of(&[("plugin.json", MANIFEST_AM_ONE.as_bytes())]);
        let err =
            install_community_payloads(data, "FM-GATE-ONE", "plugins/ok", &files, &[], payloads)
                .unwrap_err();
        assert!(err.contains("id"), "{err}");
    }

    #[test]
    fn registry_dir_only_accepts_plain_last_segment() {
        assert_eq!(dir_name_of("plugins/am-pack__alice"), Some("am-pack__alice"));
        assert_eq!(dir_name_of("am-pack__alice"), Some("am-pack__alice"));
        assert_eq!(dir_name_of(" plugins/am-pack__alice "), Some("am-pack__alice"));
        for bad in [
            "",
            "   ",
            "plugins/../evil",
            ".",
            "./x",
            "plugins/.hidden",
            "plugins/a\\b",
            "C:plugins/x",
            "plugins/a:b",
            "plugins/",
            "plugins//x/y/../z",
        ] {
            assert!(dir_name_of(bad).is_none(), "应拒绝：{bad:?}");
        }
    }

    /* ---------------- HTTP 解析 / 路由 ---------------- */

    #[test]
    fn parse_http_head_reads_request_line_and_headers() {
        let head = b"GET /api/plugins?x=1 HTTP/1.1\r\nHost: 127.0.0.1:1234\r\nX-Workshop-Key: ABC\r\n\r\n";
        let (method, target, headers, cl) = parse_http_head(head).unwrap();
        assert_eq!(method, "GET");
        assert_eq!(target, "/api/plugins?x=1");
        assert_eq!(cl, 0);
        assert!(
            headers
                .iter()
                .any(|(k, v)| k == "x-workshop-key" && v == "ABC"),
            "头名要小写化"
        );
        let head = b"POST /api/install HTTP/1.1\r\nContent-Length: 12\r\n\r\n";
        let (_, _, _, cl) = parse_http_head(head).unwrap();
        assert_eq!(cl, 12);
        // 不支持 chunked
        assert!(
            parse_http_head(b"POST /x HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n").is_err()
        );
        // 请求目标必须 / 开头（绝对形式拒绝）
        assert!(parse_http_head(b"GET http://evil/x HTTP/1.1\r\n\r\n").is_err());
        // 非 HTTP/1.x
        assert!(parse_http_head(b"GET / HTTP/2.0\r\n\r\n").is_err());
        // Content-Length 坏值
        assert!(parse_http_head(b"POST /x HTTP/1.1\r\nContent-Length: abc\r\n\r\n").is_err());
        // 头里没有冒号
        assert!(parse_http_head(b"GET / HTTP/1.1\r\nbroken header\r\n\r\n").is_err());
    }

    #[test]
    fn decode_path_handles_percent_escapes_and_rejects_garbage() {
        assert_eq!(decode_path("/assets/index-a.js").unwrap(), "/assets/index-a.js");
        assert_eq!(
            decode_path("/assets/%2e%2e/secret").unwrap(),
            "/assets/../secret"
        );
        assert_eq!(decode_path("/assets/a%20b.js").unwrap(), "/assets/a b.js");
        assert_eq!(decode_path("/a+b").unwrap(), "/a+b", "+ 不当空格");
        assert!(decode_path("/assets/%zz").is_err());
        assert!(decode_path("/assets/%2").is_err(), "截断的转义也要拒");
        assert!(decode_path("/%FF").is_err(), "非法 UTF-8 → 拒");
    }

    #[test]
    fn route_table_matches_design() {
        assert_eq!(route_of("GET", "/"), Route::Index);
        assert_eq!(route_of("GET", "/workshop.html"), Route::Index);
        assert_eq!(
            route_of("GET", "/assets/index-a.js"),
            Route::Asset("index-a.js".to_string())
        );
        assert_eq!(route_of("GET", "/api/plugins"), Route::ApiPlugins);
        assert_eq!(route_of("POST", "/api/install"), Route::ApiInstall);
        assert_eq!(route_of("POST", "/api/uninstall"), Route::ApiUninstall);
        assert_eq!(route_of("POST", "/api/open-url"), Route::ApiOpenUrl);
        assert_eq!(route_of("POST", "/api/tour-done"), Route::ApiTourDone);
        assert_eq!(route_of("GET", "/api/tour-done"), Route::ApiTourDoneGet);
        assert_eq!(route_of("GET", "/api/index-cache"), Route::ApiIndexCacheGet);
        assert_eq!(route_of("POST", "/api/index-cache"), Route::ApiIndexCachePost);
        // 错方法 → 405
        assert_eq!(route_of("POST", "/api/plugins"), Route::MethodNotAllowed);
        assert_eq!(route_of("GET", "/api/install"), Route::MethodNotAllowed);
        assert_eq!(route_of("POST", "/workshop.html"), Route::MethodNotAllowed);
        assert_eq!(
            route_of("DELETE", "/api/plugins"),
            Route::MethodNotAllowed,
            "其它方法一律 405"
        );
        assert_eq!(route_of("GET", "/nope"), Route::NotFound);
    }

    #[test]
    fn route_table_m4_upload_endpoints() {
        // AM-0048 新增 8 条（M4）：读型 GET、动作型 POST
        assert_eq!(route_of("GET", "/api/upload-token"), Route::ApiUploadToken);
        assert_eq!(route_of("GET", "/api/github/session"), Route::ApiGithubSession);
        assert_eq!(route_of("POST", "/api/github/device/start"), Route::ApiGithubDeviceStart);
        assert_eq!(route_of("POST", "/api/github/device/poll"), Route::ApiGithubDevicePoll);
        assert_eq!(route_of("POST", "/api/github/logout"), Route::ApiGithubLogout);
        assert_eq!(route_of("POST", "/api/blur-guard"), Route::ApiBlurGuard);
        assert_eq!(route_of("POST", "/api/pick-folders"), Route::ApiPickFolders);
        assert_eq!(route_of("POST", "/api/pick-packages"), Route::ApiPickPackages);
        // 错方法 → 405
        assert_eq!(route_of("POST", "/api/upload-token"), Route::MethodNotAllowed);
        assert_eq!(route_of("GET", "/api/github/device/start"), Route::MethodNotAllowed);
        assert_eq!(route_of("GET", "/api/github/device/poll"), Route::MethodNotAllowed);
        assert_eq!(route_of("GET", "/api/github/logout"), Route::MethodNotAllowed);
        assert_eq!(route_of("GET", "/api/blur-guard"), Route::MethodNotAllowed);
        assert_eq!(route_of("GET", "/api/pick-folders"), Route::MethodNotAllowed);
        assert_eq!(route_of("GET", "/api/pick-packages"), Route::MethodNotAllowed);
        // 前缀相近的路径不能被误匹配
        assert_eq!(route_of("GET", "/api/github/device"), Route::NotFound);
        assert_eq!(route_of("GET", "/api/pick"), Route::NotFound);
    }

    #[test]
    fn m4_endpoints_require_session_key() {
        let tmp = TempDir::new("m4key");
        let data = tmp.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        let st = state_at(tmp.path(), &data, "k-m4");
        for (method, path) in [
            ("GET", "/api/upload-token"),
            ("GET", "/api/github/session"),
            ("POST", "/api/github/device/start"),
            ("POST", "/api/github/device/poll"),
            ("POST", "/api/github/logout"),
            ("POST", "/api/blur-guard"),
            ("POST", "/api/pick-folders"),
            ("POST", "/api/pick-packages"),
        ] {
            // 无 key
            let res = handle_request(&st, &req(method, path, None, b"{}".to_vec()));
            assert_eq!(res.status, 401, "{method} {path} 无 key 应 401");
            let b = body_json(&res);
            assert_eq!(b["error"], SESSION_EXPIRED_MSG, "{method} {path}");
            // 错 key
            let res = handle_request(&st, &req(method, path, Some("wrong"), b"{}".to_vec()));
            assert_eq!(res.status, 401, "{method} {path} 错 key 应 401");
        }
    }

    #[test]
    fn m4_blur_guard_roundtrip() {
        let tmp = TempDir::new("m4blur");
        let st = state_at(tmp.path(), tmp.path(), "k");
        let res = handle_request(
            &st,
            &req("POST", "/api/blur-guard", Some("k"), br#"{"locked":true}"#.to_vec()),
        );
        assert_eq!(res.status, 200);
        let b = body_json(&res);
        assert_eq!(b["locked"], true);
        assert!(BLUR_GUARD.load(Ordering::Relaxed));
        // 空 body = 解锁
        let res = handle_request(&st, &req("POST", "/api/blur-guard", Some("k"), Vec::new()));
        assert_eq!(res.status, 200);
        assert!(!BLUR_GUARD.load(Ordering::Relaxed));
        // 非法 JSON → 400
        let res = handle_request(
            &st,
            &req("POST", "/api/blur-guard", Some("k"), b"{".to_vec()),
        );
        assert_eq!(res.status, 400);
    }

    #[test]
    fn m4_upload_token_roundtrip_and_logout() {
        let tmp = TempDir::new("m4tok");
        let st = state_at(tmp.path(), tmp.path(), "k");
        // 初始：null
        let res = handle_request(&st, &req("GET", "/api/upload-token", Some("k"), Vec::new()));
        assert_eq!(res.status, 200);
        assert!(body_json(&res)["token"].is_null(), "没有令牌文件 → null");
        // 写入令牌（DPAPI 往返）
        let path = upload_token_path(&st);
        write_upload_token_at(&path, "gho_test_token_123").unwrap();
        let raw = std::fs::read(&path).unwrap();
        #[cfg(windows)]
        assert_ne!(raw, b"gho_test_token_123", "密文不能等于明文");
        assert_eq!(read_upload_token_at(&path).as_deref(), Some("gho_test_token_123"));
        let res = handle_request(&st, &req("GET", "/api/upload-token", Some("k"), Vec::new()));
        assert_eq!(body_json(&res)["token"], "gho_test_token_123");
        // logout 删文件 + 清缓存；再次 logout 仍 200
        let res = handle_request(&st, &req("POST", "/api/github/logout", Some("k"), b"{}".to_vec()));
        assert_eq!(res.status, 200);
        assert!(!path.exists(), "logout 后令牌文件应被删");
        let res = handle_request(&st, &req("POST", "/api/github/logout", Some("k"), b"{}".to_vec()));
        assert_eq!(res.status, 200);
        let res = handle_request(&st, &req("GET", "/api/upload-token", Some("k"), Vec::new()));
        assert!(body_json(&res)["token"].is_null());
        // 损坏的密文 → None（不 panic）
        std::fs::write(&path, b"not-a-valid-dpapi-blob").unwrap();
        assert!(read_upload_token_at(&path).is_none());
        // 空白令牌 → None
        write_upload_token_at(&path, "   ").unwrap();
        assert!(read_upload_token_at(&path).is_none());
    }

    #[test]
    fn m4_parse_poll_cases() {
        assert_eq!(
            parse_poll(&json!({ "access_token": "gho_abc" })),
            PollOutcome::Token("gho_abc".into())
        );
        assert_eq!(
            parse_poll(&json!({ "access_token": "  gho_trim  " })),
            PollOutcome::Token("gho_trim".into())
        );
        assert_eq!(
            parse_poll(&json!({ "error": "authorization_pending" })),
            PollOutcome::Pending
        );
        assert_eq!(parse_poll(&json!({ "error": "slow_down" })), PollOutcome::SlowDown);
        assert_eq!(parse_poll(&json!({ "error": "expired_token" })), PollOutcome::Expired);
        assert_eq!(parse_poll(&json!({ "error": "access_denied" })), PollOutcome::Denied);
        match parse_poll(&json!({ "error": "device_flow_disabled" })) {
            PollOutcome::Failed(m) => assert!(m.contains("Device Flow"), "{m}"),
            other => panic!("{other:?}"),
        }
        match parse_poll(&json!({ "error": "unauthorized_client" })) {
            PollOutcome::Failed(m) => assert!(m.contains("client_id"), "{m}"),
            other => panic!("{other:?}"),
        }
        match parse_poll(&json!({})) {
            PollOutcome::Failed(m) => assert!(m.contains("看不懂"), "{m}"),
            other => panic!("{other:?}"),
        }
        // slow_down 带不带 error_description 都按 SlowDown（面板按服务端调大后的间隔再等）
        assert_eq!(
            parse_poll(&json!({ "error": "slow_down", "error_description": "wait 5s" })),
            PollOutcome::SlowDown
        );
        match parse_poll(&json!({ "error": "weird_thing", "error_description": "bad" })) {
            PollOutcome::Failed(m) => assert!(m.contains("weird_thing") && m.contains("bad"), "{m}"),
            other => panic!("{other:?}"),
        }
        // 空 access_token 不算令牌
        assert_eq!(
            parse_poll(&json!({ "access_token": "   ", "error": "authorization_pending" })),
            PollOutcome::Pending
        );
    }

    #[test]
    fn m4_form_encode_escapes_colon_and_slash() {
        // grant_type 的值带 `:` 和 `/`，必须被编码
        let body = form_encode(&[("grant_type", "urn:ietf:params:oauth:grant-type:device_code")]);
        assert_eq!(
            body,
            "grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Adevice_code"
        );
        assert_eq!(form_encode(&[("a b", "x/y")]), "a%20b=x%2Fy");
        assert_eq!(form_encode(&[("client_id", GITHUB_CLIENT_ID), ("scope", GITHUB_SCOPE)]),
            format!("client_id={GITHUB_CLIENT_ID}&scope={GITHUB_SCOPE}"));
        assert_eq!(pct("A-z_0.~"), "A-z_0.~");
        assert_eq!(pct("+"), "%2B");
    }

    #[test]
    fn m4_apply_slow_down_caps_at_60() {
        assert_eq!(apply_slow_down(5), 10);
        assert_eq!(apply_slow_down(55), 60);
        assert_eq!(apply_slow_down(60), 60);
        assert_eq!(apply_slow_down(999), 60);
    }

    #[test]
    fn m4_github_session_not_configured_branch() {
        // client_id 已配置（与 FontManager 同一个 App）：configured=true、无令牌 → login=null
        assert!(!GITHUB_CLIENT_ID.is_empty());
        assert_eq!(GITHUB_SCOPE, "public_repo");
        let tmp = TempDir::new("m4sess");
        let st = state_at(tmp.path(), tmp.path(), "k");
        // 清缓存，避免别的用例污染
        if let Ok(mut g) = session_login().lock() {
            *g = None;
        }
        let res = handle_request(&st, &req("GET", "/api/github/session", Some("k"), Vec::new()));
        assert_eq!(res.status, 200);
        let b = body_json(&res);
        assert_eq!(b["configured"], true);
        assert!(b["login"].is_null());
        // 没有 pending 时 poll 回 none（不打网络）
        let res = handle_request(
            &st,
            &req("POST", "/api/github/device/poll", Some("k"), b"{}".to_vec()),
        );
        assert_eq!(res.status, 200);
        assert_eq!(body_json(&res)["status"], "none");
    }

    #[test]
    fn m4_read_zip_package_strips_top_dir() {
        let tmp = TempDir::new("m4zip");
        let zp = tmp.path().join("MyPlugin-1.2.3.zip");
        std::fs::write(
            &zp,
            make_zip(&[
                ("MyPlugin-1.2.3/plugin.json", br#"{"id":"AM-X-Y"}"#),
                ("MyPlugin-1.2.3/main.py", b"print(1)"),
                ("MyPlugin-1.2.3/sub/readme.txt", b"hi"),
                ("__MACOSX/MyPlugin-1.2.3/._main.py", b"junk"),
                ("MyPlugin-1.2.3/.DS_Store", b"junk"),
            ]),
        )
        .unwrap();
        let d = read_zip_package(&zp).unwrap();
        assert_eq!(d.dir_name, "MyPlugin-1.2.3", "dirName = 剥掉的顶层目录名");
        let paths: Vec<&str> = d.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, vec!["main.py", "plugin.json", "sub/readme.txt"]);
        let mf = d.files.iter().find(|f| f.path == "plugin.json").unwrap();
        assert_eq!(b64_decode(&mf.content), br#"{"id":"AM-X-Y"}"#);
        assert_eq!(mf.size, 15);
    }

    #[test]
    fn m4_read_zip_package_keeps_root_manifest_and_falls_back_to_stem() {
        let tmp = TempDir::new("m4zip2");
        let zp = tmp.path().join("flat-pack.zip");
        std::fs::write(
            &zp,
            make_zip(&[("plugin.json", b"{}"), ("main.py", b"x"), ("lib/a.py", b"y")]),
        )
        .unwrap();
        let d = read_zip_package(&zp).unwrap();
        assert_eq!(d.dir_name, "flat-pack", "根级已有 plugin.json → 不剥，dirName 用文件名");
        let paths: Vec<&str> = d.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, vec!["lib/a.py", "main.py", "plugin.json"]);
    }

    #[test]
    fn m4_read_zip_package_rejects_unsafe_and_empty() {
        let tmp = TempDir::new("m4zip3");
        let bad = tmp.path().join("bad.zip");
        std::fs::write(&bad, make_zip(&[("../evil.txt", b"x")])).unwrap();
        let err = read_zip_package(&bad).unwrap_err();
        assert!(err.contains("不安全") || err.contains("不合法") || err.contains("路径"), "{err}");

        let bad2 = tmp.path().join("bad2.zip");
        std::fs::write(&bad2, make_zip(&[("C:/abs/x.txt", b"x")])).unwrap();
        assert!(read_zip_package(&bad2).is_err(), "盘符路径要拒");

        let empty = tmp.path().join("empty.zip");
        std::fs::write(&empty, make_zip(&[("__MACOSX/._a", b"x")])).unwrap();
        assert!(read_zip_package(&empty).unwrap_err().contains("没有文件"));

        let notzip = tmp.path().join("notzip.zip");
        std::fs::write(&notzip, b"not a zip").unwrap();
        assert!(read_zip_package(&notzip).is_err());
    }

    #[test]
    fn m4_read_zip_package_oversize_file_content_is_empty() {
        let tmp = TempDir::new("m4zip4");
        let zp = tmp.path().join("big.zip");
        // 10MB+1 的单文件：不读内容（content 空串），size 照报
        let big = vec![b'a'; (PICK_MAX_FILE as usize) + 1];
        std::fs::write(
            &zp,
            make_zip(&[("P/plugin.json", b"{}"), ("P/big.bin", &big)]),
        )
        .unwrap();
        let d = read_zip_package(&zp).unwrap();
        let bf = d.files.iter().find(|f| f.path == "big.bin").unwrap();
        assert_eq!(bf.size, PICK_MAX_FILE + 1);
        assert!(bf.content.is_empty(), "超上限不读内容");
        let mf = d.files.iter().find(|f| f.path == "plugin.json").unwrap();
        assert!(!mf.content.is_empty(), "小文件照读");
    }

    #[test]
    fn m4_read_dir_picked_skips_hidden_and_sorts() {
        let tmp = TempDir::new("m4dir");
        let dir = tmp.path().join("AM-TEST-PLUG");
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::write(dir.join("plugin.json"), b"{}").unwrap();
        std::fs::write(dir.join("main.py"), b"print(1)").unwrap();
        std::fs::write(dir.join("sub").join("a.txt"), b"hi").unwrap();
        std::fs::write(dir.join(".hidden"), b"x").unwrap();
        std::fs::write(dir.join(".git").join("config"), b"x").unwrap();
        std::fs::write(dir.join(".DS_Store"), b"x").unwrap();
        let d = read_dir_picked(&dir).unwrap();
        assert_eq!(d.dir_name, "AM-TEST-PLUG");
        let paths: Vec<&str> = d.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, vec!["main.py", "plugin.json", "sub/a.txt"]);
        let mp = d.files.iter().find(|f| f.path == "main.py").unwrap();
        assert_eq!(b64_decode(&mp.content), b"print(1)");
    }

    #[test]
    fn m4_b64_encode_roundtrip() {
        for raw in [&b""[..], b"f", b"fo", b"foo", b"hello world \x00\xff"] {
            let enc = b64_encode(raw);
            assert_eq!(b64_decode(&enc), raw, "{raw:?}");
        }
        assert_eq!(b64_encode(b"foo"), "Zm9v");
    }

    fn b64_decode(s: &str) -> Vec<u8> {
        use base64::{engine::general_purpose::STANDARD, Engine as _};
        STANDARD.decode(s).unwrap_or_default()
    }

    #[test]
    fn head_end_marker_and_body_limits() {
        assert_eq!(find_head_end(b"GET / HTTP/1.1\r\n\r\nBODY"), Some(18));
        assert_eq!(find_head_end(b"GET / HTTP/1.1\r\n"), None);
        assert_eq!(body_limit_for("/api/index-cache"), INDEX_CACHE_MAX_BYTES);
        assert_eq!(body_limit_for("/api/install"), POST_BODY_MAX);
        assert!(too_large_message("/api/index-cache").contains("清单缓存过大"));
        assert!(too_large_message("/api/install").contains("请求体过大"));
    }

    /* ---------------- AC-42-14 / 15：窗口 label / 尺寸 / 标题 ---------------- */

    #[test]
    fn panel_window_label_is_plugin_prefixed() {
        assert!(
            PANEL_LABEL.starts_with("plugin-"),
            "label 必须命中 ipc_guard 的 plugin-* 规则（否则掉进 Win::Unknown 的 fail-open）"
        );
        assert_eq!(PANEL_LABEL, "plugin-workshop-panel");
        assert_eq!(
            crate::ipc_guard::win_of(PANEL_LABEL),
            crate::ipc_guard::Win::Plugin
        );
        assert_eq!(PANEL_SIZE, (1040.0, 900.0), "面板窗 inner_size");
        assert_eq!(PANEL_MIN_SIZE, (760.0, 560.0), "面板窗 min_inner_size");
        assert!(matches!(theme_str(), "light" | "dark"), "主题只会是 light/dark");
    }

    #[test]
    fn panel_window_title_covers_nine_languages() {
        for (lang, want) in [
            ("zh-CN", "插件中心"),
            ("zh-TW", "插件中心"),
            ("en", "Plugin Center"),
            ("de", "Plugin-Center"),
            ("es", "Centro de plugins"),
            ("fr", "Centre de plugins"),
            ("ja", "プラグインセンター"),
            ("pt-BR", "Central de Plugins"),
            ("ru", "Центр плагинов"),
        ] {
            assert_eq!(panel_window_title(lang), want, "标题表 {lang}");
        }
        assert_eq!(panel_window_title(""), "Plugin Center", "未知语言回落英文");
        assert_eq!(panel_window_title("ko"), "Plugin Center");
    }

    #[test]
    fn urlencoding_escapes_non_unreserved_bytes() {
        assert_eq!(urlencoding("zh-CN"), "zh-CN");
        assert_eq!(urlencoding("a&b=c"), "a%26b%3Dc");
        assert_eq!(urlencoding("pt-BR"), "pt-BR");
    }
}
