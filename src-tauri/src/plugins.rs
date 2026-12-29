//! AssetManager 插件运行时（AM-0039 · 插件系统 M1）。
//!
//! 对谁负责：设置 → 插件 与素材右键「插件 ›」背后的全部后端逻辑 —— 扫插件目录、解析
//! `plugin.json`、从 zip 装插件、解析解释器、起/停子进程、按 stdin/stdout JSON 行协议
//! 收发、写 `plugin.log`、按 `open-url` 规则开窗口。
//! 不做什么：本地 HTTP API（M2）、插件中心 / 面板下载（M3+M5）、运行时下载与删除（M5）。
//! 协议契约以 `docs/plugins.md` §5–§7 为准（`init` 里没有 `apiBase` / `apiToken`）。
//!
//! 硬约束（踩过 / 设计给定）：
//! - **锁里只做 map 读写**：`runtimes()` / `crashed()` / `resolve_cache()` 的锁绝不包
//!   emit、写日志、探文件、建窗、kill；停用要**先把条目从表里摘掉再杀**，否则 stdout
//!   读线程会把「我们自己杀的」记成崩溃。
//! - `open-url` 建窗必须回到主线程（`run_on_main_thread`），且新窗要带上与
//!   `main.rs::cdp_win` 等价的 CDP 参数 —— `AM_CDP=1` 时不带会把建窗打回 `0x8007139F`。
//! - 坏 manifest / 坏 zip / 非法 stdout 行一律「跳过 + 记日志」，绝不 panic。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{mpsc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tauri::{AppHandle, Emitter, Manager};

/* ───────────────────────────── 常量 ───────────────────────────── */

/// 主程序支持的插件 API 级别（`plugin.json` 的 `apiLevel` 大于它就拒装 / 拒跑）
pub const API_LEVEL: u32 = 1;
/// 插件 id 的最大长度（`docs/plugins.md` §1：总长 ≤ 40）
pub const MAX_ID_CHARS: usize = 40;
/// 插件显示名的最大字符数（§3：≤ 25 字符）
pub const MAX_NAME_CHARS: usize = 25;
/// 安装 / 更新时**绝不覆盖**的插件自有数据文件（相对插件根）
pub const PLUGIN_DATA_FILES: [&str; 3] = ["config.json", "secret.bin", "state.json"];
/// 历史 id → 当前 id。当前没有历史包；表留着是给 M3 以后改 id 用（**只增不删**）。
pub const LEGACY_ID_ALIASES: &[(&str, &str)] = &[];
/// 入口文件允许的后缀（不带点），与 §3 一致
pub const ENTRY_EXTS: [&str; 5] = ["py", "js", "mjs", "cjs", "exe"];
/// 单个 zip 条目解压上限（防手工构造的 zip 撑爆内存）
const MAX_ZIP_ENTRY_BYTES: u64 = 64 * 1024 * 1024;
/// 一次安装解压的总字节上限
const MAX_ZIP_TOTAL_BYTES: u64 = 256 * 1024 * 1024;
/// 插件日志轮转阈值（与 `runtime.log` 同一档：2 MB）
pub const PLUGIN_LOG_MAX_BYTES: u64 = 2 * 1024 * 1024;
/// 摘「最后一条错误」时只读日志尾部这么多字节（日志能长到几十 MB）
const LOG_TAIL_BYTES: u64 = 64 * 1024;
/// 界面上那行错误最多显示这么多字符
const MAX_ERROR_CHARS: usize = 240;
/// 单行日志上限（stderr 里冒一行 10 MB 的堆栈不该把日志写爆）
const MAX_LOG_LINE_CHARS: usize = 2000;
/// 启动体检：1 秒后还在不在
const WATCHDOG_MS: u64 = 1000;
/// 停用时给子进程关 stdin 后自己退出的宽限
const STOP_GRACE_MS: u64 = 800;
/// 退出软件时的宽限（要快，`exit_app` 只留 3 秒兜底）
const QUIT_GRACE_MS: u64 = 300;

/* ───────────────────────────── 进程与全局状态 ───────────────────────────── */

static APP: OnceLock<AppHandle> = OnceLock::new();

/// 启动时记一次 `AppHandle`：`emit` 与建窗都要它，而读线程里拿不到 `State`。
pub fn set_app(handle: AppHandle) {
    let _ = APP.set(handle);
}

fn app() -> Option<&'static AppHandle> {
    APP.get()
}

/* ───────────────────────────── 下载安全 ───────────────────────────── */

/// 校验 URL：scheme 必须是 https，host 必须在 `allowed` 名单里。
///
/// **唯一出处**：插件中心（`workshop.rs`）的清单 / 元数据 / 面板包 / 社区件下载，
/// 以及 M5 的运行时下载，都调这一份（判据放低层才能被单测直接断言 —— reqwest 的
/// `Attempt` 字段是私有的，crate 里造不出来，所以「逐跳复检」的语义断言落在
/// `redirect_policy_for` 实际调用的这道闸上）。
pub(crate) fn check_host_in(url: &str, allowed: &[&str]) -> Result<(), String> {
    let parsed = reqwest::Url::parse(url).map_err(|e| e.to_string())?;
    if parsed.scheme() != "https" {
        return Err(format!("refusing non-https url: {url}"));
    }
    match parsed.host_str() {
        Some(h) if allowed.contains(&h) => Ok(()),
        Some(h) => Err(format!("host not allowed: {h}")),
        None => Err(format!("url has no host: {url}")),
    }
}

/// 重定向策略：**逐跳**校验落点的 host。
///
/// `Policy::limited(n)` 只管跳几次、**不管跳到哪去** —— 初始 URL 在白名单里，302 一下
/// 就能跑到别处（release 资产直链就会落到 `objects` / `release-assets`）。
/// `allowed` 要传 `'static` 名单：`Policy::custom` 的闭包必须是 `'static`。
pub(crate) fn redirect_policy_for(allowed: &'static [&'static str]) -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(move |attempt| {
        match check_host_in(attempt.url().as_str(), allowed) {
            Ok(()) => attempt.follow(),
            Err(e) => attempt.error(format!("重定向目标不在白名单里：{e}")),
        }
    })
}

/// 一个正在跑的插件进程：`stdin` 留着写 `invoke`，`child` 留着体检 / 停掉。
struct Runtime {
    child: Child,
    stdin: ChildStdin,
    /// 这次运行签发的插件受限令牌（AM-0046）；停用 / 自己退出 / 退出软件时要撤回
    token: Option<String>,
}

fn runtimes() -> &'static Mutex<HashMap<String, Runtime>> {
    static RT: OnceLock<Mutex<HashMap<String, Runtime>>> = OnceLock::new();
    RT.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 本次会话里「起来过、后来自己没了」的插件 —— 只用来把界面那句话写准。
fn crashed() -> &'static Mutex<HashSet<String>> {
    static SET: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    SET.get_or_init(|| Mutex::new(HashSet::new()))
}

fn resolve_cache() -> &'static Mutex<HashMap<String, Option<PathBuf>>> {
    static C: OnceLock<Mutex<HashMap<String, Option<PathBuf>>>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 挂起中的「查看窗口」请求：`requestId → (插件 id, 过期时刻 ms)`。
/// 只认有挂起请求的 `panel` 消息（防插件乱发面板顶掉窗口）；新建时顺手清过期项。
fn pending_panels() -> &'static Mutex<HashMap<String, (String, u64)>> {
    static P: OnceLock<Mutex<HashMap<String, (String, u64)>>> = OnceLock::new();
    P.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 挂起中的缩略图请求：`requestId → (插件 id, 回信通道)`。
/// stdout 读线程收到 `{"type":"thumb","requestId",...}` 时按它回信（不持锁等）。
fn thumb_waiters() -> &'static Mutex<HashMap<String, (String, mpsc::Sender<Result<(), String>>)>> {
    static T: OnceLock<Mutex<HashMap<String, (String, mpsc::Sender<Result<(), String>>)>>> =
        OnceLock::new();
    T.get_or_init(|| Mutex::new(HashMap::new()))
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 插件挂起请求的 id：只允许 `[A-Za-z0-9_-]{8,64}`（会进日志/Payload，别让控制字符混进来）。
pub fn validate_request_id(id: &str) -> Result<(), String> {
    if id.len() < 8 || id.len() > 64 {
        return Err("requestId 长度必须在 8..64".into());
    }
    if !id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err("requestId 只允许字母数字与 - _".into());
    }
    Ok(())
}

/// 插件进程没了：把挂在这个插件上的缩略图等待者全部叫醒（否则每个都要等到超时）。
fn fail_waiters_for(plugin_id: &str, msg: &str) {
    let mut map = thumb_waiters().lock().unwrap_or_else(|e| e.into_inner());
    let keys: Vec<String> = map
        .iter()
        .filter(|(_, (pid, _))| pid == plugin_id)
        .map(|(k, _)| k.clone())
        .collect();
    for k in keys {
        if let Some((_, tx)) = map.remove(&k) {
            let _ = tx.send(Err(msg.to_string()));
        }
    }
}

/* ───────────────────────────── manifest ───────────────────────────── */

/// 插件绑定宿主交互（AM-0055）。全部可选；老插件不写就是空表。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginBindings {
    /// 双击素材时由本插件在查看窗口打开：扩展名列表（不带点、小写）
    #[serde(default)]
    pub open: Vec<String>,
    /// 缩略图兼容插件：**只取第 1 个扩展名**（owner：一个后缀一个插件）
    #[serde(default)]
    pub thumb: Vec<String>,
    /// 主窗插件热键（不抢内置键）
    #[serde(default)]
    pub hotkeys: Vec<PluginHotkey>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginHotkey {
    #[serde(default)]
    pub key: String,
    #[serde(default)]
    pub action: String,
    #[serde(default)]
    pub label: Option<String>,
}

/// 归一化扩展名：小写、去前导点、只允许字母数字、长度 ≤16。
pub fn normalize_binding_ext(raw: &str) -> Option<String> {
    let e = raw.trim().trim_start_matches('.').to_ascii_lowercase();
    if e.is_empty() || e.len() > 16 || !e.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return None;
    }
    Some(e)
}

/// 归一化 `bindings`：扩展名去重；`thumb` 只留第 1 个；热键去空、action 兜底 `default`。
pub fn normalize_bindings(b: &PluginBindings) -> PluginBindings {
    let mut open: Vec<String> = Vec::new();
    for raw in &b.open {
        if let Some(e) = normalize_binding_ext(raw) {
            if !open.contains(&e) {
                open.push(e);
            }
        }
    }
    let mut thumb: Vec<String> = Vec::new();
    for raw in &b.thumb {
        if let Some(e) = normalize_binding_ext(raw) {
            if !thumb.contains(&e) {
                thumb.push(e);
            }
            break; // 一个后缀一个插件：多的直接忽略
        }
    }
    let mut hotkeys: Vec<PluginHotkey> = Vec::new();
    for h in &b.hotkeys {
        let key = h.key.trim().to_string();
        if key.is_empty() || key.chars().count() > 64 {
            continue;
        }
        let raw_action = h.action.trim();
        let action = if raw_action.is_empty() {
            "default".to_string()
        } else if raw_action.len() <= 32
            && raw_action
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
        {
            raw_action.to_string()
        } else {
            "default".to_string()
        };
        let label = h
            .label
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.chars().take(40).collect::<String>());
        hotkeys.push(PluginHotkey { key, action, label });
    }
    PluginBindings {
        open,
        thumb,
        hotkeys,
    }
}

/// 生效绑定表（给前端 `am_plugin_bindings`）：`open` / `thumb` 是 `扩展名 → 插件 id`。
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginBindingsMap {
    pub open: BTreeMap<String, String>,
    pub thumb: BTreeMap<String, String>,
    pub hotkeys: Vec<HotkeyBinding>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HotkeyBinding {
    pub plugin_id: String,
    pub key: String,
    pub action: String,
    pub label: Option<String>,
}

/// 缩略图绑定的查询结果（带上插件版本，供缓存 key 的 tag 使用）。
#[derive(Debug, Clone)]
pub struct PluginThumbBinding {
    pub id: String,
    pub version: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginManifest {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub version: String,
    #[serde(default = "default_api_level")]
    pub api_level: u32,
    pub entry: String,
    /// `python` / `node` / 留空（按 `entry` 后缀猜）
    #[serde(default)]
    pub interpreter: Option<String>,
    /// 插件**自带**的解释器：相对插件目录（如 `runtime/python.exe`）
    #[serde(default)]
    pub interpreter_path: Option<String>,
    #[serde(default)]
    pub permissions: Vec<String>,
    #[serde(default)]
    pub hooks: Vec<String>,
    #[serde(default)]
    pub menus: Vec<PluginMenu>,
    /// 设置面板声明。M1 不实现 `settings` 钩子（见 `docs/plugins.md` §13）；
    /// 字段照收是为了「未知字段容忍」与 M2 起能直接复用。
    #[serde(default)]
    pub settings: Option<PluginSettings>,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub requirements: Option<PluginRequirements>,
    /// AM-0055：绑定宿主交互（双击查看 / 缩略图 / 热键）
    #[serde(default)]
    pub bindings: PluginBindings,
}

fn default_api_level() -> u32 {
    API_LEVEL
}

/// 插件自述运行环境（技术名词，不做翻译；界面拿它拼句子与悬停提示）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginRequirements {
    #[serde(default)]
    pub runtime: Option<String>,
    #[serde(default)]
    pub libraries: Vec<String>,
    #[serde(default)]
    pub system: Vec<String>,
    #[serde(default)]
    pub platforms: Vec<String>,
    #[serde(default)]
    pub note: Option<String>,
}

fn default_settings_hook() -> String {
    "settings".into()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginSettings {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default = "default_settings_hook")]
    pub hook: String,
}

impl Default for PluginSettings {
    fn default() -> Self {
        Self {
            title: None,
            hook: default_settings_hook(),
        }
    }
}

fn default_menu_on() -> String {
    "asset".into()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginMenu {
    pub title: String,
    /// 挂在哪种对象上：`asset`（素材右键 → 插件 ›，默认）/ `plugin`（设置页里该插件那一行的右键）
    #[serde(default = "default_menu_on")]
    pub on: String,
}

/// 给前端的插件全量信息（`am_plugins_list` 的返回项，camelCase 与 `types.ts` 对齐）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginInfo {
    pub id: String,
    pub name: String,
    pub version: String,
    pub summary: Option<String>,
    pub description: Option<String>,
    /// 过完 `PERMS` 白名单之后的**实际生效**集合（M1 不签发令牌，只做展示）
    pub permissions: Vec<String>,
    pub hooks: Vec<String>,
    pub menus: Vec<PluginMenu>,
    pub settings: Option<PluginSettings>,
    /// AM-0055：归一化后的绑定声明（open / thumb / hotkeys）
    pub bindings: PluginBindings,
    pub dir: String,
    pub enabled: bool,
    pub running: bool,
    /// 为什么起不来（manifest 不兼容 / 缺解释器 / 上次崩溃）—— 人话
    pub error: Option<String>,
    /// 解析后的解释器类型：`python` / `node` / `exe` / `unknown`
    pub interpreter: String,
    /// 插件自带解释器（`plugin.json` 写了 `interpreterPath`）
    pub bundled: bool,
    /// 这台机器现在有没有能跑它的解释器（只探活路径，不启动进程）
    pub runtime_ready: bool,
    pub requirements: Option<PluginRequirements>,
    /// 崩溃 / 失败时，日志里最后一条像错误的行（设置页那行小字直接显示它）
    pub last_log: Option<String>,
}

/* ───────────────────────────── 路径 ───────────────────────────── */

fn data_dir() -> Option<PathBuf> {
    app().map(crate::data_dir_of)
}

/// `<data_dir>/plugins`（纯函数：测试可注入自己的根）。
pub fn plugins_dir_for(data: &Path) -> PathBuf {
    data.join("plugins")
}

pub fn plugin_log_path(data: &Path) -> PathBuf {
    data.join("plugin.log")
}

/* ───────────────────────────── 清单解析与校验 ───────────────────────────── */

/// 插件 id 规则：`^AM-[A-Za-z0-9]+-[A-Za-z0-9]+$`，总长 ≤ 40。
///
/// 不做 trim：首尾空白 / 换行一律判非法（否则 `evil\r\n` 修干净后会原样进日志，
/// 留一条伪造日志的口子）。`id` 要当目录名用，所以取值范围必须钉死。
pub fn validate_plugin_id(id: &str) -> Result<(), String> {
    let mut parts = id.split('-');
    let ok = matches!(
        (parts.next(), parts.next(), parts.next(), parts.next()),
        (Some("AM"), Some(a), Some(b), None)
            if !a.is_empty()
                && !b.is_empty()
                && a.chars().all(|c| c.is_ascii_alphanumeric())
                && b.chars().all(|c| c.is_ascii_alphanumeric())
    );
    if !ok {
        return Err(format!(
            "插件 id 不合规：{id:?}（必须是 AM-<两段字母数字>，例如 AM-DEMO-HELLO）"
        ));
    }
    if id.chars().count() > MAX_ID_CHARS {
        return Err(format!("插件 id 太长（>{MAX_ID_CHARS} 字符）：{id:?}"));
    }
    Ok(())
}

/// 面板 / 清单来的 id：只调 `validate_plugin_id`（**不 trim、不改写**）。
///
/// 静默纠正等于替上游把异常吞掉：`AM-A-B\n` 裁干净后看着没问题，但**原始**字符串
/// 会被写进日志与错误信息，等于留了一条伪造日志 / 注入错误文本的口子。
pub fn sanitize_plugin_id(id: &str) -> Result<String, String> {
    validate_plugin_id(id)?;
    Ok(id.to_string())
}

/// 路径必须是插件目录内的相对路径（拒绝 `..` / 绝对路径 / 盘符 / 反斜杠 / `.` 段）。
///
/// 唯一出处：`install_zip_into`（zip-slip 防护）、`workshop.rs` 的面板静态资源与
/// 社区件清单路径、`extract_panel_zip` 的白名单复检都调这一份。
pub(crate) fn is_safe_rel_path(rel: &str) -> bool {
    if rel.is_empty() || rel.contains('\\') || rel.contains(':') {
        return false;
    }
    let p = Path::new(rel);
    if p.is_absolute() {
        return false;
    }
    !p.components().any(|c| {
        matches!(
            c,
            Component::ParentDir
                | Component::RootDir
                | Component::Prefix(_)
                | Component::CurDir
        )
    })
}

fn validate_entry(entry: &str) -> Result<(), String> {
    let e = entry.trim();
    if e.is_empty() {
        return Err("plugin.json 缺 entry（入口文件）".into());
    }
    if !is_safe_rel_path(e) {
        return Err(format!("entry 必须是插件目录内的相对路径：{entry:?}"));
    }
    let ext = Path::new(e)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if !ENTRY_EXTS.contains(&ext.as_str()) {
        return Err(format!(
            "entry 后缀不支持（只认 .py / .js / .mjs / .cjs / .exe）：{entry:?}"
        ));
    }
    Ok(())
}

/// 解析 `plugin.json` 字节并校验（未知名段忽略；缺 `id`/`name`/`entry` 直接拒）。
pub fn parse_manifest_bytes(bytes: &[u8]) -> Result<PluginManifest, String> {
    let m: PluginManifest =
        serde_json::from_slice(bytes).map_err(|e| format!("plugin.json 格式不对：{e}"))?;
    validate_plugin_id(&m.id)?;
    let name = m.name.trim();
    if name.is_empty() {
        return Err("plugin.json 的 name 不能为空".into());
    }
    if name.chars().count() > MAX_NAME_CHARS {
        return Err(format!(
            "plugin.json 的 name 超过 {MAX_NAME_CHARS} 个字符：{name:?}"
        ));
    }
    validate_entry(&m.entry)?;
    let m = PluginManifest {
        bindings: normalize_bindings(&m.bindings),
        ..m
    };
    Ok(m)
}

fn read_manifest(dir: &Path) -> Result<PluginManifest, String> {
    let p = dir.join("plugin.json");
    let bytes = std::fs::read(&p).map_err(|e| format!("读不到 {}：{e}", p.display()))?;
    parse_manifest_bytes(&bytes)
}

fn dir_with_manifest_id(dirs: &[PathBuf], want: &str) -> Option<PathBuf> {
    dirs.iter()
        .find(|d| read_manifest(d).map(|m| m.id == want).unwrap_or(false))
        .cloned()
}

fn legacy_ids_for(id: &str) -> impl Iterator<Item = &'static str> + '_ {
    LEGACY_ID_ALIASES
        .iter()
        .filter(move |(_, new)| *new == id)
        .map(|(old, _)| *old)
}

/// 插件根目录里「manifest id 相同」的已装目录（目录名可能不等于 id，社区包是
/// `<id>__<作者>`）。找不到新的再按历史 id 找。
fn existing_dir_with_id(base: &Path, id: &str) -> Option<PathBuf> {
    let rd = std::fs::read_dir(base).ok()?;
    let mut dirs: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir() && p.join("plugin.json").is_file())
        .collect();
    dirs.sort();
    if let Some(hit) = dir_with_manifest_id(&dirs, id) {
        return Some(hit);
    }
    legacy_ids_for(id).find_map(|old| dir_with_manifest_id(&dirs, old))
}

fn find_dir_in(data: &Path, id: &str) -> Option<PathBuf> {
    existing_dir_with_id(&plugins_dir_for(data), id)
}

/// 安装目标目录：同 id 已装 → 原地（不新建第二个目录）；否则 `<base>/<id>`。
///
/// 与 `install_zip_into` 同一规则，也是 AM 与 FM 的差异点（AM 的社区件同样落
/// `<data>/plugins/<id>`，不用 `<id>__<author>`，见 design 差异 A5）。
pub fn install_dir_for(base: &Path, id: &str) -> PathBuf {
    existing_dir_with_id(base, id).unwrap_or_else(|| base.join(id))
}

/// 按 manifest id 反查已装目录（目录名可能与 id 不同）。找不到 → `Err("插件未安装：{id}")`。
pub(crate) fn dir_of_in(data: &Path, id: &str) -> Result<PathBuf, String> {
    existing_dir_with_id(&plugins_dir_for(data), id).ok_or_else(|| format!("插件未安装：{id}"))
}

/// 按 manifest id 反查已装目录（真实数据目录；插件中心卸载用）。
///
/// 设计 §6.2 定的 pub 面：本轮的调用方都走注入 `data` 的 `*_in` 变体（数据根可随
/// `am_set_data_root` 迁移、单测也要注入），它留给命令层 / M5 用。
#[allow(dead_code)]
pub fn dir_of(id: &str) -> Result<PathBuf, String> {
    let data = data_dir().ok_or_else(|| "应用还没准备好（拿不到数据目录）".to_string())?;
    dir_of_in(&data, id)
}

/// 卸载插件（真实数据目录）：停进程 → 清 `pluginsEnabled` → 删目录。
///
/// 同 `dir_of`：面板那条路走 `uninstall_in`（`data` 由调用方注入），这条留给命令层。
#[allow(dead_code)]
pub fn uninstall(id: &str) -> Result<(), String> {
    let data = data_dir().ok_or_else(|| "应用还没准备好（拿不到数据目录）".to_string())?;
    uninstall_in(&data, id)
}

/// 卸载插件（测试可注入 `data`）。
///
/// 目录**必须**来自 manifest 反查（不接受调用方给的路径），并且 canonicalize 之后要
/// 位于 `<data>/plugins` 之下且不等于它本身 —— 少这一步就是一条任意目录删除的口子。
/// 顺序：先 `Err("插件未安装")` 再 canonicalize（`base` 不存在时 canonicalize 会失败，
/// 那会把「未安装」误报成删除失败）。
pub(crate) fn uninstall_in(data: &Path, id: &str) -> Result<(), String> {
    let id = sanitize_plugin_id(id)?;
    let base = plugins_dir_for(data);
    let dir = existing_dir_with_id(&base, &id).ok_or_else(|| format!("插件未安装：{id}"))?;
    std::fs::create_dir_all(&base).map_err(|e| format!("插件目录不可用：{e}"))?;
    let root = std::fs::canonicalize(&base).map_err(|e| format!("插件目录不可用：{e}"))?;
    let target = std::fs::canonicalize(&dir).map_err(|e| format!("找不到插件目录：{e}"))?;
    if target == root || !target.starts_with(&root) {
        return Err(format!(
            "插件目录不在插件根目录下，已拒绝删除：{}",
            dir.display()
        ));
    }
    // 停进程（先把条目摘掉再杀，没在跑也不报错）
    disable_in(data, &id)?;
    remember(data, &id, false)?;
    std::fs::remove_dir_all(&target).map_err(|e| format!("删除插件目录失败：{e}"))?;
    log_line(data, &id, "已卸载");
    Ok(())
}

/* ───────────────────────────── 从 zip 安装 ───────────────────────────── */

/// 安装结果（`am_plugin_install_zip` 之后按 `id` 再查一次 `PluginInfo`）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstallOut {
    pub id: String,
    pub name: String,
    pub version: String,
    pub dir: String,
}

/// 在 zip 里找 `plugin.json`。返回 `(根前缀, manifest 文本)`。
///
/// 两种包都认：根级 `plugin.json`，或唯一顶层目录（`AM-DEMO-HELLO/plugin.json`）里的。
fn locate_manifest<R: Read + Seek>(
    z: &mut zip::ZipArchive<R>,
) -> Result<(String, String), String> {
    let names: Vec<String> = (0..z.len())
        .filter_map(|i| z.by_index(i).ok().map(|e| e.name().to_string()))
        .collect();
    if names.iter().any(|n| n == "plugin.json") {
        let mut f = z.by_name("plugin.json").map_err(|e| e.to_string())?;
        let mut s = String::new();
        f.read_to_string(&mut s).map_err(|e| e.to_string())?;
        return Ok((String::new(), s));
    }
    let mut tops: Vec<String> = names
        .iter()
        .filter_map(|n| n.split('/').next().map(str::to_string))
        .filter(|t| !t.is_empty())
        .collect();
    tops.sort();
    tops.dedup();
    if tops.len() == 1 {
        let candidate = format!("{}/plugin.json", tops[0]);
        if names.iter().any(|n| *n == candidate) {
            let mut f = z.by_name(&candidate).map_err(|e| e.to_string())?;
            let mut s = String::new();
            f.read_to_string(&mut s).map_err(|e| e.to_string())?;
            return Ok((format!("{}/", tops[0]), s));
        }
    }
    Err("zip 里没找到 plugin.json —— 这不是插件包（插件包里应有 plugin.json 与入口文件）".into())
}

/// 这一条（相对插件根的路径）是不是「用户数据文件」。数据文件永远不被包覆盖。
fn is_protected_data_file(rel: &str) -> bool {
    PLUGIN_DATA_FILES.contains(&rel)
}

/// 安装 zip 到指定插件根目录（测试可注入 `base`）。
///
/// 先整包校验（路径 / 体积 / apiLevel / 清单）再落盘 —— 校验失败时目标目录一个字节
/// 都不动。`config.json` / `secret.bin` / `state.json` 不写、不删。同 id 的已装目录
/// 原地覆盖（不新建第二个目录）。
pub fn install_zip_into(zip_path: &Path, base: &Path) -> Result<InstallOut, String> {
    let f = std::fs::File::open(zip_path).map_err(|e| format!("打不开这个 zip：{e}"))?;
    let mut z = zip::ZipArchive::new(f).map_err(|e| format!("不是有效的 zip：{e}"))?;
    let (root, text) = locate_manifest(&mut z)?;
    let m = parse_manifest_bytes(text.as_bytes())?;
    if m.api_level > API_LEVEL {
        return Err(format!(
            "插件要求 API 级别 {}，当前软件只支持到 {API_LEVEL} —— 先升级 AssetManager 再装",
            m.api_level
        ));
    }

    // 第一遍：只校验，挑出要写的条目（半份包绝不进用户目录）
    let mut plan: Vec<(usize, String)> = Vec::new();
    let mut total: u64 = 0;
    for i in 0..z.len() {
        let name = {
            let entry = z.by_index(i).map_err(|e| format!("读 zip 目录失败：{e}"))?;
            let name = entry.name().to_string();
            let Some(rel_raw) = name.strip_prefix(&root) else {
                continue; // 只装 manifest 所在的那一层
            };
            let rel = rel_raw.trim_end_matches('/');
            if rel.is_empty() || entry.is_dir() {
                continue;
            }
            if !is_safe_rel_path(rel) {
                return Err(format!("zip 里有越界路径，已拒绝安装：{name}"));
            }
            total = total.saturating_add(entry.size());
            if entry.size() > MAX_ZIP_ENTRY_BYTES || total > MAX_ZIP_TOTAL_BYTES {
                return Err(format!(
                    "zip 解压后太大（上限 {} MB），已拒绝安装",
                    MAX_ZIP_TOTAL_BYTES / 1_048_576
                ));
            }
            name.clone()
        };
        let rel = name.strip_prefix(&root).unwrap_or("").trim_end_matches('/');
        plan.push((i, rel.to_string()));
    }

    let id = m.id.clone();
    let target = existing_dir_with_id(base, &id).unwrap_or_else(|| base.join(&id));
    std::fs::create_dir_all(&target).map_err(|e| format!("建插件目录失败：{e}"))?;

    // 第二遍：落盘（数据文件跳过；单条按实际字节再限一次，防「声明 10 字节实际 4 GB」）
    for (idx, rel) in &plan {
        if is_protected_data_file(rel) {
            continue;
        }
        let entry = z.by_index(*idx).map_err(|e| format!("读 zip 条目失败：{e}"))?;
        let mut buf: Vec<u8> = Vec::with_capacity((entry.size() as usize).min(1 << 20));
        let mut limited = entry.take(MAX_ZIP_ENTRY_BYTES + 1);
        limited
            .read_to_end(&mut buf)
            .map_err(|e| format!("读 zip 条目失败：{e}"))?;
        if buf.len() as u64 > MAX_ZIP_ENTRY_BYTES {
            return Err("zip 里有条目解压后超过单文件上限，已拒绝安装".into());
        }
        let out = target.join(Path::new(rel));
        if let Some(p) = out.parent() {
            std::fs::create_dir_all(p).map_err(|e| format!("建目录失败：{e}"))?;
        }
        std::fs::write(&out, &buf).map_err(|e| format!("写 {} 失败：{e}", out.display()))?;
    }

    Ok(InstallOut {
        id,
        name: m.name,
        version: m.version,
        dir: target.to_string_lossy().to_string(),
    })
}

/* ───────────────────────────── 解释器解析 ───────────────────────────── */

/// 与启动逻辑完全同一套推断：`py` → python、`js/mjs/cjs` → node、`exe` → exe。
/// 界面标注和真正启动必须同口径，否则「标着需要 Python 却按 exe 启动」会误导排障。
pub fn interpreter_kind(m: &PluginManifest) -> String {
    if let Some(k) = m
        .interpreter
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return k.to_ascii_lowercase();
    }
    let ext = Path::new(&m.entry)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "py" => "python".into(),
        "js" | "mjs" | "cjs" => "node".into(),
        "exe" => "exe".into(),
        _ => "unknown".into(),
    }
}

fn bundled_runtime(dir: &Path, m: &PluginManifest) -> Option<PathBuf> {
    m.interpreter_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|rel| dir.join(rel))
}

/// `%LOCALAPPDATA%\...\WindowsApps\python.exe` 是微软商店的占位桩：跑它只会弹商店。
/// 探到它不算「有 Python」，真实启动也会失败 —— 所以路径里带 `windowsapps` 的一律跳过。
fn is_windows_store_path(p: &Path) -> bool {
    p.to_string_lossy()
        .to_ascii_lowercase()
        .replace('/', "\\")
        .contains("\\windowsapps")
}

/// 在给定 PATH 字符串 + 额外目录里找解释器（**纯函数**：PATH 由调用方传入，测试可注入）。
pub(crate) fn find_in_path_dirs(
    kind: &str,
    path_env: Option<&str>,
    extra_dirs: &[PathBuf],
) -> Option<PathBuf> {
    let names: &[&str] = match kind {
        "python" => &["python.exe", "python3.exe", "py.exe"],
        "node" => &["node.exe"],
        _ => return None,
    };
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(p) = path_env {
        for part in p.split(';') {
            let t = part.trim().trim_matches('"');
            if !t.is_empty() {
                dirs.push(PathBuf::from(t));
            }
        }
    }
    dirs.extend(extra_dirs.iter().cloned());
    for d in dirs {
        if is_windows_store_path(&d) {
            continue;
        }
        for n in names {
            let cand = d.join(n);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

fn python_dirs_under(root: &Path) -> Vec<PathBuf> {
    let mut out = vec![root.to_path_buf()];
    if let Ok(rd) = std::fs::read_dir(root) {
        let mut subs: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        subs.sort();
        out.extend(subs);
    }
    out
}

/// 系统 PATH + 常见安装位置（只探活，不执行任何东西）。
fn find_installed(kind: &str) -> Option<PathBuf> {
    let path_env = std::env::var("PATH").ok();
    let var = |k: &str| std::env::var(k).ok().map(PathBuf::from);
    let mut extra: Vec<PathBuf> = Vec::new();
    match kind {
        "python" => {
            if let Some(la) = var("LOCALAPPDATA") {
                extra.extend(python_dirs_under(&la.join("Programs").join("Python")));
            }
            for root in [var("ProgramFiles"), var("ProgramFiles(x86)")].into_iter().flatten() {
                extra.extend(python_dirs_under(&root.join("Python")));
            }
        }
        "node" => {
            if let Some(pf) = var("ProgramFiles") {
                extra.push(pf.join("nodejs"));
            }
            if let Some(pf) = var("ProgramFiles(x86)") {
                extra.push(pf.join("nodejs"));
            }
            if let Some(la) = var("LOCALAPPDATA") {
                extra.push(la.join("Programs").join("nodejs"));
            }
        }
        _ => return None,
    }
    find_in_path_dirs(kind, path_env.as_deref(), &extra)
}

/// 解析顺序（AC-39-5）：`<data>/runtimes/{python,node}` → 设置里手动路径 → 系统 PATH +
/// 常见目录（跳过 WindowsApps 桩）。`interpreterPath`（自带）在调用方更早一步判掉。
pub(crate) fn resolve_interpreter_uncached(
    kind: &str,
    data: &Path,
    manual: Option<&str>,
) -> Option<PathBuf> {
    let exe_name = if kind == "python" {
        "python.exe"
    } else {
        "node.exe"
    };
    let managed = data.join("runtimes").join(kind).join(exe_name);
    if managed.is_file() {
        return Some(managed);
    }
    if let Some(p) = manual.map(str::trim).filter(|s| !s.is_empty()) {
        let pb = PathBuf::from(p);
        if pb.is_file() && !is_windows_store_path(&pb) {
            return Some(pb);
        }
    }
    find_installed(kind)
}

/// 系统里探测到的解释器（不含托管目录，也不看手动路径）—— 只给「运行时管理」报
/// 「系统：Python 3.13.x」用（AM-0045）；解释器解析顺序本身仍只在 `resolve_interpreter_uncached`。
pub(crate) fn system_interpreter(kind: &str) -> Option<PathBuf> {
    find_installed(kind)
}

fn resolve_interpreter(kind: &str, data: &Path, manual: Option<&str>) -> Option<PathBuf> {
    let key = format!("{kind}\u{1}{}\u{1}{}", data.to_string_lossy(), manual.unwrap_or(""));
    if let Some(Some(hit)) = resolve_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&key)
    {
        return Some(hit.clone());
    }
    let found = resolve_interpreter_uncached(kind, data, manual);
    // **只缓存找到的**：没找到绝不能缓存 —— 用户刚装上 Python 后点一次开关 / 重新扫描
    // 就该认到，不能逼他重启软件（负缓存是这类「装了却不认」的经典来源）。
    if found.is_some() {
        resolve_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key, found.clone());
    }
    found
}

/// 清空解释器探测缓存（用户在系统里刚装了 Python / 改了手动路径后由命令层调）。
pub fn invalidate_resolve_cache() {
    resolve_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
}

fn manual_override(prefs: &crate::UiPrefs, kind: &str) -> Option<String> {
    match kind {
        "python" => prefs.plugin_runtime.python.clone(),
        "node" => prefs.plugin_runtime.node.clone(),
        _ => None,
    }
}

pub(crate) fn missing_runtime_message(kind: &str, m: &PluginManifest) -> String {
    if let Some(rel) = m
        .interpreter_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return format!("插件自带的解释器不见了：{rel}（解压 / 拷贝时漏了文件？）");
    }
    match kind {
        "python" => "没找到可用的 Python 解释器 —— 装 Python 3.10+（安装时勾 Add python.exe to PATH），或把 python.exe 放进 <数据目录>/runtimes/python/ 后重新打开这个开关".into(),
        "node" => "没找到可用的 Node.js 解释器 —— 装 Node.js 18+，或把 node.exe 放进 <数据目录>/runtimes/node/ 后重新打开这个开关".into(),
        "unknown" => "入口文件后缀不支持（只认 .py / .js / .mjs / .cjs / .exe），检查 plugin.json 的 entry".into(),
        _ => String::new(),
    }
}

fn runtime_ready(
    dir: &Path,
    m: &PluginManifest,
    kind: &str,
    data: &Path,
    prefs: &crate::UiPrefs,
) -> bool {
    if let Some(b) = bundled_runtime(dir, m) {
        return b.is_file();
    }
    match kind {
        "python" | "node" => {
            let manual = manual_override(prefs, kind);
            resolve_interpreter(kind, data, manual.as_deref()).is_some()
        }
        "exe" => dir.join(&m.entry).is_file(),
        _ => false,
    }
}

/// 这台机器现在有没有能跑某种运行时的解释器（`/api/plugins` 的 `runtimes` 用它）。
///
/// 判据与启动完全同一套：`resolve_interpreter`（托管 `<data>/runtimes/{kind}` →
/// 设置里的手动路径 → 系统探测，WindowsApps 桩不算）。不启动任何进程。
///
/// 面板那条路走 `runtime_available_in`（`data` 注入）；这条按真实数据目录问，留给 M5。
#[allow(dead_code)]
pub fn runtime_available(kind: &str) -> bool {
    let Some(data) = data_dir() else {
        return false;
    };
    let prefs = crate::read_ui_prefs_at(&data);
    runtime_available_in(&data, &prefs, kind)
}

/// 同上，但 `data` / `prefs` 由调用方注入（面板 `/api/plugins` 与单测用）。
pub(crate) fn runtime_available_in(data: &Path, prefs: &crate::UiPrefs, kind: &str) -> bool {
    match kind {
        "python" | "node" => {
            let manual = manual_override(prefs, kind);
            resolve_interpreter(kind, data, manual.as_deref()).is_some()
        }
        _ => false,
    }
}

/* ───────────────────────────── 日志 ───────────────────────────── */

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn clamp_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let cut: String = s.chars().take(max.saturating_sub(1)).collect();
    format!("{cut}…")
}

/// 日志里的 id 只允许白名单字符：它可能来自一个不合规的目录名，别让人往日志里塞换行。
fn id_for_log(id: &str) -> String {
    let cleaned: String = id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '?'
            }
        })
        .take(MAX_ID_CHARS)
        .collect();
    if cleaned.is_empty() {
        "?".into()
    } else {
        cleaned
    }
}

fn rotate_plugin_log(path: &Path) {
    let Ok(m) = std::fs::metadata(path) else { return };
    if m.len() <= PLUGIN_LOG_MAX_BYTES {
        return;
    }
    let bak = path.with_file_name("plugin.log.1");
    // Windows 的 rename 不覆盖已存在的目标 —— 先删掉上一份
    let _ = std::fs::remove_file(&bak);
    let _ = std::fs::rename(path, &bak);
}

/// 往 `<data_dir>/plugin.log` 追加一行（前缀 `[plugin:<id>]`，换行压成空格）。
pub fn log_line(data: &Path, id: &str, msg: &str) {
    let _ = std::fs::create_dir_all(data);
    let path = plugin_log_path(data);
    rotate_plugin_log(&path);
    let flat = msg.replace(['\r', '\n'], " ");
    let line = format!(
        "[{}] [plugin:{}] {}",
        unix_now(),
        id_for_log(id),
        clamp_chars(&flat, MAX_LOG_LINE_CHARS)
    );
    let _ = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .and_then(|mut f| writeln!(f, "{line}"));
}

/// 这些行再「像错误」也不是原因（正常状态流水），摘错误时要跳过。
const LOG_NOISE: [&str; 5] = [
    "已启动（",
    "已停用",
    "toast: ",
    "已打开插件窗口",
    "用系统浏览器打开",
];

fn is_noise_line(body: &str) -> bool {
    LOG_NOISE.iter().any(|n| body.contains(n))
}

/// 粗判一行像不像错误：宁可多摘一行给人看，也别让「插件为什么挂了」只剩一句瞎猜。
fn is_error_line(body: &str) -> bool {
    [
        "Traceback",
        "Error",
        "error",
        "Exception",
        "panic",
        "失败",
        "不存在",
        "拒绝",
        "无法",
        "exit=",
        "退出了",
    ]
    .iter()
    .any(|k| body.contains(k))
}

/// 从日志尾部文本里摘「这个插件最后一条像错误的行」（纯函数，单测直接钉）。
pub(crate) fn extract_last_error(tail: &str, id: &str) -> Option<String> {
    let tag = format!("[plugin:{}]", id_for_log(id));
    let mut hit: Option<String> = None;
    for line in tail.lines() {
        let Some(at) = line.find(&tag) else { continue };
        let body = line[at + tag.len()..].trim();
        if body.is_empty() || is_noise_line(body) {
            continue;
        }
        if is_error_line(body) {
            hit = Some(clamp_chars(body, MAX_ERROR_CHARS));
        }
    }
    hit
}

fn read_tail(path: &Path, max_bytes: u64) -> Option<String> {
    let mut f = std::fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let truncated = len > max_bytes;
    if truncated {
        f.seek(SeekFrom::Start(len - max_bytes)).ok()?;
    }
    let mut buf: Vec<u8> = Vec::with_capacity(max_bytes.min(len) as usize);
    f.read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf).into_owned();
    if truncated {
        // 从中间切进去的第一行是半截，丢掉
        return Some(match text.find('\n') {
            Some(i) => text[i + 1..].to_string(),
            None => String::new(),
        });
    }
    Some(text)
}

fn last_error_for(data: &Path, id: &str) -> Option<String> {
    let tail = read_tail(&plugin_log_path(data), LOG_TAIL_BYTES)?;
    extract_last_error(&tail, id)
}

/* ───────────────────────────── 列表 ───────────────────────────── */

fn exit_text(st: &std::process::ExitStatus) -> String {
    match st.code() {
        Some(c) => format!("exit={c}"),
        None => "被系统结束".into(),
    }
}

fn info_for(
    data: &Path,
    dir: &Path,
    m: PluginManifest,
    enabled: bool,
    running: bool,
    prefs: &crate::UiPrefs,
) -> PluginInfo {
    let kind = interpreter_kind(&m);
    let bundled = bundled_runtime(dir, &m).is_some();
    let ready = runtime_ready(dir, &m, &kind, data, prefs);
    let (permissions, _dropped) = crate::perms::sanitize_plugin_perms(&m.permissions);
    let is_crashed = crashed()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(&m.id);

    let mut error: Option<String> = None;
    let mut last_log: Option<String> = None;
    if m.api_level > API_LEVEL {
        error = Some(format!(
            "插件要求 API 级别 {}，当前软件只支持到 {API_LEVEL} —— 升级 AssetManager 再试",
            m.api_level
        ));
    } else if running {
        // 活着就没有错可报（上一次的崩溃记录已被 enable 清掉）
    } else if is_crashed {
        error = Some("上次运行中退出了（崩溃或被结束）—— 把开关关掉再打开试试".into());
        last_log = last_error_for(data, &m.id);
    } else if !ready {
        let msg = missing_runtime_message(&kind, &m);
        error = Some(if msg.is_empty() {
            format!("入口文件不存在：{}", dir.join(&m.entry).display())
        } else {
            msg
        });
    }

    PluginInfo {
        id: m.id.clone(),
        name: m.name.clone(),
        version: m.version.clone(),
        summary: m.summary.clone(),
        description: m.description.clone(),
        permissions,
        hooks: m.hooks.clone(),
        menus: m.menus.clone(),
        settings: m.settings.clone(),
        bindings: m.bindings.clone(),
        dir: dir.to_string_lossy().to_string(),
        enabled,
        running,
        error,
        interpreter: kind,
        bundled,
        runtime_ready: ready,
        requirements: m.requirements.clone(),
        last_log,
    }
}

pub(crate) fn list_in(data: &Path) -> Vec<PluginInfo> {
    let base = plugins_dir_for(data);
    let prefs = crate::read_ui_prefs_at(data);
    let Ok(rd) = std::fs::read_dir(&base) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();
    let running: HashSet<String> = runtimes()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .keys()
        .cloned()
        .collect();
    let mut out = Vec::new();
    for dir in dirs {
        let dirname = dir
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        if dirname.starts_with('.') {
            continue; // 我们自己可能留下的临时目录 / 用户隐藏目录
        }
        let m = match read_manifest(&dir) {
            Ok(m) => m,
            Err(e) => {
                log_line(data, &dirname, &format!("跳过这个插件目录：{e}"));
                continue;
            }
        };
        let enabled = prefs.plugins_enabled.iter().any(|x| x == &m.id);
        let is_running = running.contains(&m.id);
        out.push(info_for(data, &dir, m, enabled, is_running, &prefs));
    }
    out
}

/// 扫插件目录，返回全部插件（坏 manifest 跳过并记日志；不启动任何进程）。
///
/// 每次都重探一次解释器（清缓存）：这也是「重新扫描」按钮背后的那条路 ——
/// 用户刚装上 Python / 刚删掉某个解释器，点一下刷新就该认到，不用重启软件。
pub fn list() -> Vec<PluginInfo> {
    match data_dir() {
        Some(d) => {
            invalidate_resolve_cache();
            list_in(&d)
        }
        None => Vec::new(),
    }
}

/* ───────────────────────────── 宿主交互绑定（AM-0055） ───────────────────────────── */

/// 当前可以接活（已启用 + 运行中 + 级别受支持）的插件，按 id 字典序 ——
/// 生效绑定表的唯一来源（不经过 `info_for`：不探解释器、不写日志，缩略图热路径也能用）。
fn active_plugins_in(data: &Path) -> Vec<(String, PluginManifest)> {
    let base = plugins_dir_for(data);
    let prefs = crate::read_ui_prefs_at(data);
    let Ok(rd) = std::fs::read_dir(&base) else {
        return Vec::new();
    };
    let running: HashSet<String> = runtimes()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .keys()
        .cloned()
        .collect();
    let mut out: Vec<(String, PluginManifest)> = Vec::new();
    for e in rd.flatten() {
        let dir = e.path();
        if !dir.is_dir() {
            continue;
        }
        let dirname = dir
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        if dirname.starts_with('.') {
            continue;
        }
        let Ok(m) = read_manifest(&dir) else {
            continue;
        };
        if m.api_level > API_LEVEL {
            continue;
        }
        if !prefs.plugins_enabled.iter().any(|x| x == &m.id) {
            continue;
        }
        if !running.contains(&m.id) {
            continue;
        }
        out.push((m.id.clone(), m));
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// 生效绑定表：同一扩展名被多个插件声明 → **插件 id 字典序靠前**的生效（先到先得）。
pub fn effective_bindings_in(data: &Path) -> PluginBindingsMap {
    let active: Vec<(String, PluginBindings)> = active_plugins_in(data)
        .into_iter()
        .map(|(id, m)| (id, m.bindings))
        .collect();
    compose_bindings(&active)
}

/// 纯函数：由「已按 id 排序的 (插件 id, 归一化 bindings)」合成生效表。
/// 拆出来是为了单测能直接钉「先到先得 / 热键动作兜底」，不依赖真实进程。
pub fn compose_bindings(active: &[(String, PluginBindings)]) -> PluginBindingsMap {
    let mut map = PluginBindingsMap::default();
    for (id, b) in active {
        for ext in &b.open {
            map.open.entry(ext.clone()).or_insert_with(|| id.clone());
        }
        for ext in &b.thumb {
            map.thumb.entry(ext.clone()).or_insert_with(|| id.clone());
        }
        for h in &b.hotkeys {
            map.hotkeys.push(HotkeyBinding {
                plugin_id: id.clone(),
                key: h.key.clone(),
                action: h.action.clone(),
                label: h.label.clone(),
            });
        }
    }
    map
}

/// 生效绑定表（主窗 `am_plugin_bindings` 的返回值）。
pub fn bindings() -> PluginBindingsMap {
    data_dir()
        .map(|d| effective_bindings_in(&d))
        .unwrap_or_default()
}

fn asset_ext(asset: &Value) -> String {
    if let Some(e) = asset.get("ext").and_then(Value::as_str) {
        if let Some(n) = normalize_binding_ext(e) {
            return n;
        }
    }
    let name = asset
        .get("name")
        .and_then(Value::as_str)
        .or_else(|| asset.get("path").and_then(Value::as_str))
        .and_then(|p| p.rsplit(['\\', '/']).next())
        .unwrap_or("");
    let ext = name.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
    normalize_binding_ext(ext).unwrap_or_default()
}

/// 缩略图绑定的查询：命中返回插件 id + 版本（版本进缓存 key 的 tag）。
pub fn thumb_binding_for(ext: &str) -> Option<PluginThumbBinding> {
    let data = data_dir()?;
    thumb_binding_in(&data, ext)
}

fn thumb_binding_in(data: &Path, ext: &str) -> Option<PluginThumbBinding> {
    let ext = normalize_binding_ext(ext)?;
    for (id, m) in active_plugins_in(data) {
        if m.bindings.thumb.iter().any(|e| e == &ext) {
            return Some(PluginThumbBinding {
                id,
                version: m.version.clone(),
            });
        }
    }
    None
}

/// 双击查看：按扩展名找 `open` 绑定的插件 → 挂起请求 → `invoke("open", {asset, requestId})`。
/// 成功返回插件 id；插件回 `panel` 后前端会收到 `plugin:panel` 事件（见 `handle_stdout_line`）。
pub fn viewer_open(asset: &Value, request_id: &str) -> Result<String, String> {
    validate_request_id(request_id)?;
    let data = data_dir().ok_or_else(|| "应用还没准备好（拿不到数据目录）".to_string())?;
    let ext = asset_ext(asset);
    if ext.is_empty() {
        return Err("这个素材没有扩展名，找不到绑定查看窗口的插件".into());
    }
    let active = active_plugins_in(&data);
    let Some((pid, name)) = active
        .iter()
        .find(|(_, m)| m.bindings.open.iter().any(|e| e == &ext))
        .map(|(id, m)| (id.clone(), m.name.clone()))
    else {
        return Err(format!("没有插件绑定 .{ext} 的查看窗口（到 设置 → 插件 里安装并启用它）"));
    };
    let mut payload = json!({
        "menu": name,
        "source": "viewer",
        "asset": asset,
        "requestId": request_id,
    });
    if let Some(id) = asset.get("id") {
        payload["selectedIds"] = json!([id]);
    }
    let now = now_ms();
    {
        let mut p = pending_panels().lock().unwrap_or_else(|e| e.into_inner());
        p.retain(|_, (_, exp)| *exp >= now);
        p.insert(request_id.to_string(), (pid.clone(), now + 30_000));
    }
    if let Err(e) = invoke(&pid, "open", payload) {
        pending_panels()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(request_id);
        return Err(e);
    }
    Ok(pid)
}

/// 处理插件发来的 `panel` 消息（查看窗口内嵌面板）：只认挂起请求 + 同插件 + 回环 http。
fn panel_request(data: &Path, id: &str, v: &Value) {
    let req = str_of(v, "requestId");
    let url = str_of(v, "url");
    let title = v
        .get("title")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let pending = {
        let mut p = pending_panels().lock().unwrap_or_else(|e| e.into_inner());
        p.remove(&req)
    };
    let Some((want_pid, _)) = pending else {
        log_line(
            data,
            id,
            &format!(
                "忽略 panel 消息：requestId 不对应任何挂起的查看请求（{}）",
                clamp_chars(&req, 64)
            ),
        );
        return;
    };
    if want_pid != id {
        log_line(data, id, "忽略 panel 消息：与挂起请求的插件不匹配");
        emit(
            "plugin:panel",
            json!({ "pluginId": id, "requestId": req, "error": "mismatch" }),
        );
        return;
    }
    // 插件自己报错（例如「不是文本文件」）：直接回给查看窗口立刻显示失败，不用等超时
    let plugin_err = str_of(v, "error");
    if !plugin_err.is_empty() {
        log_line(
            data,
            id,
            &format!("查看窗口面板失败：{}", clamp_chars(&plugin_err, MAX_ERROR_CHARS)),
        );
        emit(
            "plugin:panel",
            json!({ "pluginId": id, "requestId": req, "error": "plugin" }),
        );
        return;
    }
    match classify_open_url(&url) {
        UrlTarget::App => {
            log_line(data, id, &format!("查看窗口面板已就绪 {}", mask_query(&url)));
            emit(
                "plugin:panel",
                json!({ "pluginId": id, "requestId": req, "url": url, "title": title }),
            );
        }
        _ => {
            log_line(
                data,
                id,
                &format!(
                    "拒绝查看窗口面板链接（只接受回环 http）：{}",
                    clamp_chars(&url, 160)
                ),
            );
            emit(
                "plugin:panel",
                json!({ "pluginId": id, "requestId": req, "error": "bad-url" }),
            );
        }
    }
}

static THUMB_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// 缩略图插件请求：给插件一个临时 `out` 路径 → `invoke("thumb")` → 等 stdout
/// `{"type":"thumb","requestId","ok"}` 回信（12 秒超时）。返回读到的图片字节。
pub fn thumb_request(
    plugin_id: &str,
    asset: &Value,
    ext: &str,
    px: u32,
) -> Result<Vec<u8>, String> {
    let data = data_dir().ok_or_else(|| "应用还没准备好（拿不到数据目录）".to_string())?;
    let tmp_dir = data.join("plugin-thumbs-tmp");
    std::fs::create_dir_all(&tmp_dir).map_err(|e| format!("建缩略图临时目录失败：{e}"))?;
    let seq = THUMB_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let req = format!("t-{}-{}", now_ms(), seq);
    let out = tmp_dir.join(format!("{req}.png"));
    let (tx, rx) = mpsc::channel::<Result<(), String>>();
    thumb_waiters()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(req.clone(), (plugin_id.to_string(), tx));
    let payload = json!({
        "source": "thumb",
        "asset": asset,
        "ext": ext,
        "px": px,
        "out": out.to_string_lossy(),
        "requestId": req,
    });
    if let Err(e) = invoke(plugin_id, "thumb", payload) {
        thumb_waiters()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&req);
        return Err(e);
    }
    let reply = match rx.recv_timeout(Duration::from_secs(12)) {
        Ok(r) => r,
        Err(_) => Err("插件生成缩略图超时（12 秒）".to_string()),
    };
    thumb_waiters()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&req);
    let res = match reply {
        Ok(()) => match std::fs::metadata(&out) {
            Ok(m) if m.len() > 0 && m.len() <= 32 * 1024 * 1024 => {
                std::fs::read(&out).map_err(|e| format!("读插件缩略图失败：{e}"))
            }
            Ok(m) => Err(format!("插件缩略图文件大小不合法：{} 字节", m.len())),
            Err(_) => Err("插件没有写出缩略图文件".to_string()),
        },
        Err(e) => Err(e),
    };
    let _ = std::fs::remove_file(&out);
    res
}

/* ───────────────────────────── 进程 ───────────────────────────── */

fn apply_python_env(c: &mut Command, kind: &str) {
    if kind == "python" {
        // 中文 Windows 的 Python 默认按 cp936 写管道，主程序这边按 UTF-8 解析 ——
        // 不注入就会把 JSON 读坏（中文变成乱码、整行解析失败）
        c.env("PYTHONUTF8", "1").env("PYTHONIOENCODING", "utf-8");
    }
}

fn command_for(dir: &Path, m: &PluginManifest, data: &Path) -> Result<(Command, String), String> {
    let entry = dir.join(&m.entry);
    if !entry.is_file() {
        return Err(format!("入口文件不存在：{}", entry.display()));
    }
    let kind = interpreter_kind(m);
    let (mut cmd, how) = match kind.as_str() {
        "python" | "node" => {
            if let Some(bundled) = bundled_runtime(dir, m) {
                if !bundled.is_file() {
                    return Err(format!(
                        "plugin.json 的 interpreterPath 指向的文件不存在：{}",
                        bundled.display()
                    ));
                }
                let mut c = Command::new(&bundled);
                apply_python_env(&mut c, &kind);
                c.arg(&entry);
                (c, format!("{}（插件自带）", bundled.display()))
            } else {
                let prefs = crate::read_ui_prefs_at(data);
                let manual = manual_override(&prefs, &kind);
                let prog = resolve_interpreter(&kind, data, manual.as_deref())
                    .ok_or_else(|| missing_runtime_message(&kind, m))?;
                let mut c = Command::new(&prog);
                apply_python_env(&mut c, &kind);
                c.arg(&entry);
                (c, prog.display().to_string())
            }
        }
        "exe" => (Command::new(&entry), entry.display().to_string()),
        other => {
            return Err(format!(
                "入口文件类型不支持（interpreter={other}）—— 只认 .py / .js / .mjs / .cjs / .exe"
            ))
        }
    };
    cmd.current_dir(dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    Ok((cmd, how))
}

fn init_message(id: &str, api: Option<(u16, &str)>) -> Value {
    let mut v = json!({ "type": "init", "pluginId": id, "apiLevel": API_LEVEL });
    // AM-0046（M2 插件令牌）：本地 API 正在监听时才补 apiBase / apiToken；
    // 没开就只有上面三个字段（旧插件按 docs/plugins.md §5.1 用 .get() 兜底，不受影响）。
    if let Some((port, token)) = api {
        if let Some(o) = v.as_object_mut() {
            o.insert(
                "apiBase".into(),
                json!(format!("http://127.0.0.1:{port}/api/v1")),
            );
            o.insert("apiToken".into(), json!(token));
        }
    }
    v
}

fn invoke_message(hook: &str, payload: &Value) -> Value {
    json!({ "type": "invoke", "hook": hook, "payload": payload })
}

fn send_line(stdin: &mut ChildStdin, value: &Value) -> Result<(), String> {
    let mut line = serde_json::to_string(value).map_err(|e| e.to_string())?;
    line.push('\n');
    stdin
        .write_all(line.as_bytes())
        .map_err(|e| e.to_string())?;
    stdin.flush().map_err(|e| e.to_string())
}

/// 逐行读（按字节读到 `\n` 再 lossy 解码）：stdout/stderr 里出现非法 UTF-8 时
/// `BufRead::lines()` 会直接 Err 结束循环，插件就「哑」了 —— 这里不崩也不停。
fn pump_lines<R: Read>(r: R, mut handle: impl FnMut(&str)) {
    let mut br = BufReader::new(r);
    let mut buf: Vec<u8> = Vec::new();
    loop {
        buf.clear();
        match br.read_until(b'\n', &mut buf) {
            Ok(0) => break,
            Ok(_) => {
                while matches!(buf.last(), Some(b'\n') | Some(b'\r')) {
                    buf.pop();
                }
                let line = String::from_utf8_lossy(&buf).into_owned();
                handle(&line);
            }
            Err(_) => break,
        }
    }
}

fn emit(event: &str, payload: Value) {
    if let Some(a) = app() {
        let _ = a.emit(event, payload);
    }
}

fn str_of(v: &Value, key: &str) -> String {
    v.get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string()
}

fn handle_stdout_line(data: &Path, id: &str, line: &str) {
    let raw = line.trim();
    if raw.is_empty() {
        return;
    }
    let Ok(v) = serde_json::from_str::<Value>(raw) else {
        log_line(
            data,
            id,
            &format!(
                "忽略无法解析的 stdout 行（调试信息请写 stderr 或 log 消息）：{}",
                clamp_chars(raw, MAX_ERROR_CHARS)
            ),
        );
        return;
    };
    match v.get("type").and_then(Value::as_str).unwrap_or("") {
        "log" => log_line(data, id, &str_of(&v, "message")),
        "toast" => {
            let msg = str_of(&v, "message");
            if msg.is_empty() {
                return;
            }
            log_line(data, id, &format!("toast: {msg}"));
            emit("plugin:toast", json!({ "pluginId": id, "message": msg }));
        }
        "progress" => {
            let text = str_of(&v, "text");
            let percent = v
                .get("percent")
                .and_then(Value::as_f64)
                .map(|p| p.clamp(0.0, 100.0));
            let running = v.get("running").and_then(Value::as_bool).unwrap_or(false);
            emit(
                "plugin:progress",
                json!({ "pluginId": id, "text": text, "percent": percent, "running": running }),
            );
        }
        "open-url" => {
            let url = str_of(&v, "url");
            let title = v
                .get("title")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            open_url_request(data, id, &url, title);
        }
        /* AM-0055：查看窗口的内嵌面板（只认有挂起请求的插件回话） */
        "panel" => panel_request(data, id, &v),
        /* AM-0055：缩略图兼容插件的回信（按 requestId 叫醒等待者） */
        "thumb" => {
            let req = str_of(&v, "requestId");
            let ok = v.get("ok").and_then(Value::as_bool).unwrap_or(false);
            let msg = str_of(&v, "message");
            let waiter = thumb_waiters()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&req)
                .cloned();
            match waiter {
                Some((want_pid, tx)) if want_pid == id => {
                    if ok {
                        let _ = tx.send(Ok(()));
                    } else {
                        let _ = tx.send(Err(if msg.is_empty() {
                            "插件没能生成缩略图".to_string()
                        } else {
                            msg
                        }));
                    }
                }
                Some(_) => log_line(data, id, "忽略 thumb 消息：requestId 属于另一个插件"),
                None => log_line(
                    data,
                    id,
                    &format!(
                        "忽略 thumb 消息：没有对应的挂起请求（{}）",
                        clamp_chars(&req, 64)
                    ),
                ),
            }
        }
        other => log_line(
            data,
            id,
            &format!(
                "未知的 stdout 消息类型 {other:?}：{}",
                clamp_chars(raw, MAX_ERROR_CHARS)
            ),
        ),
    }
}

fn spawn_stdout_reader(data: PathBuf, id: String, out: impl Read + Send + 'static) {
    std::thread::spawn(move || {
        pump_lines(out, |line| handle_stdout_line(&data, &id, line));
        // stdout 关了 = 子进程没了。还在运行表里就说明是它自己没的（崩溃 / 被结束），
        // 不是我们停的（停用会先把它从表里摘掉再动手）。
        retire_if_present(&data, &id, "插件进程退出了");
    });
}

fn spawn_stderr_reader(data: PathBuf, id: String, err: impl Read + Send + 'static) {
    std::thread::spawn(move || {
        pump_lines(err, |line| {
            if !line.trim().is_empty() {
                log_line(&data, &id, &format!("stderr: {line}"));
            }
        });
    });
}

/// 把「自己在表里但已经退出」的插件从运行表摘掉、记一行原因、广播刷新。
/// 还活着的（体检时没事 / stdout 只是关掉了）什么都不做。
fn retire_if_present(data: &Path, id: &str, reason: &str) {
    let mut how: Option<String> = None;
    let mut taken: Option<Runtime> = None;
    {
        let mut map = runtimes().lock().unwrap_or_else(|e| e.into_inner());
        let mut dead = false;
        if let Some(rt) = map.get_mut(id) {
            match rt.child.try_wait() {
                Ok(None) => {}
                Ok(Some(st)) => {
                    how = Some(exit_text(&st));
                    dead = true;
                }
                Err(_) => {
                    how = Some(String::new());
                    dead = true;
                }
            }
        }
        if dead {
            taken = map.remove(id);
        }
    }
    let Some(mut rt) = taken else { return };
    let _ = rt.child.wait();
    fail_waiters_for(id, "插件进程已退出");
    if let Some(t) = rt.token.as_deref() {
        crate::api::revoke_token(t);
    }
    let detail = match how {
        Some(h) if !h.is_empty() => format!("（{h}）"),
        _ => String::new(),
    };
    log_line(data, id, &format!("{reason}{detail}"));
    crashed()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(id.to_string());
    emit("plugins:changed", Value::Null);
}

fn spawn_watchdog(data: PathBuf, id: String) {
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(WATCHDOG_MS));
        retire_if_present(&data, &id, "启动 1 秒内就退出了");
    });
}

fn enable_in(data: &Path, id: &str) -> Result<(), String> {
    if is_running(id) {
        return Err("这个插件已经在运行了".into());
    }
    let dir = find_dir_in(data, id).ok_or_else(|| {
        format!(
            "没找到插件「{id}」—— 点「重新扫描」试试；插件目录：{}",
            plugins_dir_for(data).display()
        )
    })?;
    let m = read_manifest(&dir)?;
    if m.api_level > API_LEVEL {
        return Err(format!(
            "插件要求 API 级别 {}，当前软件只支持 {API_LEVEL}",
            m.api_level
        ));
    }
    // 权限清洗（AC-39-2）：`*` 与未知权限丢进日志；清洗结果就是这枚插件令牌的作用域
    // （AM-0046 M2 补全：本地 API 正在监听时按它签发插件受限令牌）。
    let (eff_perms, dropped) = crate::perms::sanitize_plugin_perms(&m.permissions);
    if !dropped.is_empty() {
        log_line(
            data,
            &m.id,
            &format!(
                "申报了不受支持的权限 {dropped:?}，已忽略（可用权限见 docs/plugins.md 第 8 节）"
            ),
        );
    }
    // 本地 API 正在监听才发令牌（地址/端口/令牌都在 `init` 里给）；没开就不发、只记一行提示。
    let api_port = crate::api::listening_port();
    let token = api_port.and_then(|_| crate::api::issue_plugin_token(&m.id, &eff_perms));
    match (&token, api_port) {
        (Some(_), Some(_)) => log_line(
            data,
            &m.id,
            &format!(
                "已签发受限令牌（{} 项权限：{}）",
                eff_perms.len(),
                if eff_perms.is_empty() {
                    "无".to_string()
                } else {
                    eff_perms.join(", ")
                }
            ),
        ),
        _ if api_port.is_none() => log_line(
            data,
            &m.id,
            "本地 API 未开启：本次启动不签发令牌（到 设置 → 插件与集成 → 本地 API 打开后重启插件即可）",
        ),
        _ => {}
    }

    let (mut cmd, how) = command_for(&dir, &m, data)?;
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("启动插件进程失败（{how}）：{e}"))?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| "插件进程没有 stdin —— 启动方式不对".to_string())?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    // 先握手再入表：init 写不出去就别让界面显示「运行中」
    if let Err(e) = send_line(&mut stdin, &init_message(&m.id, api_port.zip(token.as_deref()))) {
        if let Some(t) = token.as_deref() {
            crate::api::revoke_token(t);
        }
        let _ = child.kill();
        let _ = child.wait();
        return Err(format!("给插件进程发 init 失败：{e}"));
    }
    crashed()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&m.id);
    runtimes()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(m.id.clone(), Runtime { child, stdin, token });
    log_line(data, &m.id, &format!("已启动（{how}）"));
    if let Some(out) = stdout {
        spawn_stdout_reader(data.to_path_buf(), m.id.clone(), out);
    }
    if let Some(err) = stderr {
        spawn_stderr_reader(data.to_path_buf(), m.id.clone(), err);
    }
    spawn_watchdog(data.to_path_buf(), m.id.clone());
    Ok(())
}

fn stop_one(rt: Runtime, grace_ms: u64) -> bool {
    let Runtime {
        mut child,
        stdin,
        token,
    } = rt;
    // 停了就撤回这枚受限令牌（AM-0046）：留着的话旧进程/抄走的令牌还能继续调 API
    if let Some(t) = token.as_deref() {
        crate::api::revoke_token(t);
    }
    // 先断开 stdin：插件读到 EOF 会自己退；读不动的再 kill
    drop(stdin);
    let mut waited = 0u64;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => {
                let _ = child.wait();
                return true;
            }
            Ok(None) if waited < grace_ms => {
                std::thread::sleep(Duration::from_millis(50));
                waited += 50;
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

fn disable_in(data: &Path, id: &str) -> Result<(), String> {
    // 先把条目摘掉（并清崩溃标记）再杀进程 —— 顺序反了 stdout 读线程会记成「崩溃」
    let rt = runtimes()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(id);
    crashed()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(id);
    let Some(rt) = rt else { return Ok(()) }; // 没在跑：关开关本身不算错
    fail_waiters_for(id, "插件已停用");
    let clean = stop_one(rt, STOP_GRACE_MS);
    log_line(
        data,
        id,
        if clean {
            "已停用"
        } else {
            "已停用（进程不响应 EOF，已强制结束）"
        },
    );
    Ok(())
}

pub fn is_running(id: &str) -> bool {
    runtimes()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains_key(id)
}

/// 退出软件 / 托盘退出时统一停掉所有插件进程（由 `exit_app` 调）。
pub fn stop_all() {
    let data = data_dir();
    let all: Vec<(String, Runtime)> = {
        let mut m = runtimes().lock().unwrap_or_else(|e| e.into_inner());
        m.drain().collect()
    };
    for (id, rt) in all {
        fail_waiters_for(&id, "软件正在退出");
        let _ = stop_one(rt, QUIT_GRACE_MS);
        if let Some(d) = data.as_deref() {
            log_line(d, &id, "软件退出：已停用插件");
        }
    }
}

/// 本地 API 刚开启 / 换了端口：重启正在运行的插件，让它们重新领取受限令牌（AM-0046）。
///
/// 为什么必须重发：API 关闭或重启时旧令牌全部作废、`apiBase` 端口也可能变了 ——
/// 不重启的话插件手里是一枚死令牌（或指向旧端口的地址，照样调不通）。
/// 只动正在运行的插件；重启失败只记日志，不拦 API 开启。返回重启的个数。
pub fn refresh_api_tokens(data: &Path) -> usize {
    let ids: Vec<String> = runtimes()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .keys()
        .cloned()
        .collect();
    for id in &ids {
        let _ = disable_in(data, id);
        if let Err(e) = enable_in(data, id) {
            log_line(
                data,
                id,
                &format!("领取令牌时重启失败（开关仍是关的，手动打开即可）：{e}"),
            );
        }
    }
    ids.len()
}

/// 插件重装后，正在跑的那一份自动重启（停 → 起）。
pub fn restart_if_running(data: &Path, id: &str) -> bool {
    if !is_running(id) {
        return false;
    }
    let _ = disable_in(data, id);
    if let Err(e) = enable_in(data, id) {
        log_line(data, id, &format!("重启失败：{e}"));
    }
    true
}

/* ───────────────────────────── 启用偏好（ui-prefs.json） ───────────────────────────── */

fn remember(data: &Path, id: &str, on: bool) -> Result<(), String> {
    crate::update_ui_prefs(data, |p| {
        p.plugins_enabled.retain(|x| x != id);
        if on {
            p.plugins_enabled.push(id.to_string());
        }
        Ok(())
    })
    .map(|_| ())
}

/// 打开 / 关掉某个插件并落盘偏好，返回最新的 `PluginInfo`。
pub fn set_enabled(id: &str, on: bool) -> Result<PluginInfo, String> {
    let data = data_dir().ok_or_else(|| "应用还没准备好（拿不到数据目录）".to_string())?;
    set_enabled_in(&data, id, on)
}

/// 与 `set_enabled` 同一套逻辑，但数据目录显式传入（本地 API 的 `/plugins/{id}/enable`
/// 与单测走这条，不依赖全局 AppHandle —— AM-0045 M2）。
pub(crate) fn set_enabled_in(data: &Path, id: &str, on: bool) -> Result<PluginInfo, String> {
    if on {
        enable_in(data, id)?; // 起不来就别落盘（否则下次启动会再试一遍还报同样的错）
        remember(data, id, true)?;
    } else {
        disable_in(data, id)?;
        remember(data, id, false)?;
    }
    list_in(data)
        .into_iter()
        .find(|p| p.id == id)
        .ok_or_else(|| format!("插件「{id}」不见了 —— 点「重新扫描」看看"))
}

/// 启动时恢复上次启用的插件（setup 里放后台线程调；不挡首屏）。
pub fn start_enabled() {
    let Some(data) = data_dir() else { return };
    let ids = crate::read_ui_prefs_at(&data).plugins_enabled;
    if ids.is_empty() {
        return;
    }
    for id in &ids {
        if is_running(id) {
            continue;
        }
        if let Err(e) = enable_in(&data, id) {
            log_line(&data, id, &format!("启动时恢复启用失败：{e}"));
        }
    }
    emit("plugins:changed", Value::Null);
}

/// 往前端插件的 stdin 写一行 `invoke`。
pub fn invoke(id: &str, hook: &str, payload: Value) -> Result<(), String> {
    let mut map = runtimes().lock().unwrap_or_else(|e| e.into_inner());
    let Some(rt) = map.get_mut(id) else {
        return Err(format!(
            "插件「{id}」没有在运行 —— 到 设置 → 插件 里打开它的开关再试"
        ));
    };
    send_line(&mut rt.stdin, &invoke_message(hook, &payload)).map_err(|e| {
        format!("插件「{id}」没有响应（写 stdin 失败）：{e} —— 把它的开关关掉再打开一次试试")
    })
}

/* ───────────────────────────── 安装 / 打开目录 / 打开日志 ───────────────────────────── */

/// 从 zip 装插件（真实数据目录）。装完若它在运行就重启它。
pub fn install_zip(path: &Path) -> Result<PluginInfo, String> {
    let data = data_dir().ok_or_else(|| "应用还没准备好（拿不到数据目录）".to_string())?;
    let out = install_zip_into(path, &plugins_dir_for(&data))?;
    invalidate_resolve_cache();
    restart_if_running(&data, &out.id);
    list_in(&data)
        .into_iter()
        .find(|p| p.id == out.id)
        .ok_or_else(|| format!("装完了但清单里找不到「{}」—— 点「重新扫描」看看", out.id))
}

/// 打开 `<data_dir>/plugins`（不存在就先建）。
pub fn open_dir(app: &AppHandle) -> Result<(), String> {
    let data = crate::data_dir_of(app);
    let base = plugins_dir_for(&data);
    std::fs::create_dir_all(&base).map_err(|e| format!("建插件目录失败：{e}"))?;
    am_core::fsops::reveal_in_explorer(&base).map_err(|e| format!("打开插件目录失败：{e}"))
}

/// 打开某个插件的目录（资源管理器里定位）。
pub fn open_one_dir(app: &AppHandle, id: &str) -> Result<(), String> {
    let data = crate::data_dir_of(app);
    let dir = find_dir_in(&data, id).ok_or_else(|| format!("没找到插件「{id}」的目录"))?;
    am_core::fsops::reveal_in_explorer(&dir).map_err(|e| format!("打开插件目录失败：{e}"))
}

/// 用系统默认程序打开 `<data_dir>/plugin.log`（还没有日志就如实说）。
pub fn open_log(app: &AppHandle, _id: &str) -> Result<(), String> {
    let data = crate::data_dir_of(app);
    let path = plugin_log_path(&data);
    if !path.is_file() {
        return Err("还没有插件日志 —— 插件还没启动过".into());
    }
    am_core::fsops::open_with_default(&path).map_err(|e| format!("打开插件日志失败：{e}"))
}

/* ───────────────────────────── open-url ───────────────────────────── */

/// `open-url` 的三种去向（`docs/plugins.md` §7）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UrlTarget {
    /// 回环 http → 应用内 WebView 窗口
    App,
    /// https → 系统默认浏览器
    Browser,
    /// 其余一律拒绝
    Reject,
}

/// 纯函数：只认「回环 http」与「https」，其余拒绝（不猜、不纠正）。
pub fn classify_open_url(raw: &str) -> UrlTarget {
    let s = raw.trim();
    if s.is_empty() || s.len() > 2048 {
        return UrlTarget::Reject;
    }
    // 控制字符 / 空白：`javascript:` 混杂换行、CRLF 注入这类直接拒
    if s.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return UrlTarget::Reject;
    }
    let Ok(parsed) = tauri::Url::parse(s) else {
        return UrlTarget::Reject;
    };
    let loopback = matches!(parsed.host_str(), Some("127.0.0.1") | Some("localhost"));
    match parsed.scheme() {
        "http" if loopback => UrlTarget::App,
        "https" => UrlTarget::Browser,
        _ => UrlTarget::Reject,
    }
}

/// 日志里别把查询串写出来（插件的回环链接里通常带着一次性 token）。
fn mask_query(url: &str) -> String {
    match url.split_once('?') {
        Some((head, _)) => format!("{head}?…"),
        None => url.to_string(),
    }
}

/// 插件用的窗口 label：`plugin-<slug>-<fnv8>`。
///
/// 为什么要派生而不是直接用插件 id：label 会拼进 WebView2 的数据目录名，
/// 原始 id 是外部输入（虽然 `AM-*` 已经限定字符集，但「不同 id 归一后撞名」和
/// 「超长 id 截断后撞名」都得防）。slug 只是给日志一眼看出是谁，哈希才是唯一性。
pub fn plugin_window_label(plugin_id: &str) -> String {
    let mut slug = String::with_capacity(plugin_id.len());
    for ch in plugin_id.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
        } else if !slug.ends_with('-') {
            slug.push('-');
        }
    }
    let slug = slug.trim_matches('-');
    let head: String = slug.chars().take(40).collect();
    // FNV-1a 64：稳定、无依赖，同一个 id 每次算出来都一样（跨启动、跨机器）
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in plugin_id.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    let tag = format!("{:08x}", (h >> 32) as u32);
    if head.is_empty() {
        format!("plugin-{tag}")
    } else {
        format!("plugin-{head}-{tag}")
    }
}

/// 开（或唤起）插件面板窗口。**必须在主线程调**（调用方用 `run_on_main_thread`）。
fn open_plugin_window(
    app: &AppHandle,
    plugin_id: &str,
    raw_url: &str,
    title: Option<&str>,
) -> Result<(), String> {
    let label = plugin_window_label(plugin_id);
    let title = title
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("插件");
    open_panel_window_with_label(
        app,
        &label,
        raw_url,
        title,
        (1040.0, 860.0),
        (720.0, 560.0),
    )
    .map(|_| ())
}

/// 开（或唤起）一扇回环面板窗口 —— 插件面板与插件中心面板共用这一条路。
///
/// 已存在 → show + unminimize + set_focus（URL 不同才 navigate）；不存在 → 建窗。
/// 独立 `user data folder`（`<data>/webview-<label>/`）：面板页来自回环 HTTP，
/// 跟主窗那个 App 资源分区不该共用。新目录 = 新 WebView2 environment —— 所以
/// `AM_CDP=1` 时参数要显式带上（与主窗 `cdp_win` 等价，否则建窗会撞 `0x8007139F`）。
///
/// 返回新建 / 既有的窗口句柄（插件中心面板要在它上面挂 `Destroyed` 作废会话 key）。
pub(crate) fn open_panel_window_with_label(
    app: &AppHandle,
    label: &str,
    raw_url: &str,
    title: &str,
    size: (f64, f64),
    min_size: (f64, f64),
) -> Result<tauri::WebviewWindow, String> {
    let url = tauri::Url::parse(raw_url).map_err(|e| format!("链接格式不对：{e}"))?;
    if let Some(w) = app.get_webview_window(label) {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
        // 同一扇窗又发来新链接（换了文件 / 换了 key）→ 让窗口跟过去
        if w.url().map(|u| u.as_str() != url.as_str()).unwrap_or(true) {
            let _ = w.navigate(url);
        }
        return Ok(w);
    }
    let data = crate::data_dir_of(app);
    let dir = data.join(format!("webview-{label}"));
    if let Err(e) = std::fs::create_dir_all(&dir) {
        return Err(format!("建插件窗口数据目录失败：{e}"));
    }
    let mut b = tauri::WebviewWindowBuilder::new(app, label, tauri::WebviewUrl::External(url))
        .title(title)
        .inner_size(size.0, size.1)
        .min_inner_size(min_size.0, min_size.1)
        .data_directory(dir);
    if std::env::var("AM_CDP").as_deref() == Ok("1") {
        b = b.additional_browser_args(crate::CDP_ARGS);
    }
    b.build().map_err(|e| format!("建插件窗口失败：{e}"))
}


/// 处理插件发来的 `open-url`（在读线程上调；建窗回到主线程）。
fn open_url_request(data: &Path, id: &str, raw: &str, title: Option<String>) {
    match classify_open_url(raw) {
        UrlTarget::Reject => log_line(
            data,
            id,
            &format!(
                "拒绝打开链接（只接受回环 http 与 https）：{}",
                clamp_chars(raw, 160)
            ),
        ),
        UrlTarget::Browser => {
            log_line(data, id, &format!("用系统浏览器打开 {}", mask_query(raw)));
            if let Err(e) = am_core::fsops::open_url(raw) {
                log_line(data, id, &format!("唤起浏览器失败：{e}"));
            }
        }
        UrlTarget::App => {
            let Some(a) = app() else {
                log_line(data, id, "应用还没准备好，打不开插件窗口");
                return;
            };
            let handle = a.clone();
            let for_err = data.to_path_buf();
            let d = data.to_path_buf();
            let pid = id.to_string();
            let url = raw.to_string();
            let res = handle.clone().run_on_main_thread(move || {
                match open_plugin_window(&handle, &pid, &url, title.as_deref()) {
                    Ok(()) => log_line(&d, &pid, &format!("已打开插件窗口 {}", mask_query(&url))),
                    Err(e) => log_line(&d, &pid, &format!("打开插件窗口失败：{e}")),
                }
            });
            if let Err(e) = res {
                log_line(&for_err, id, &format!("排不上主线程去建插件窗口：{e}"));
            }
        }
    }
}

/* ───────────────────────────── 单测 ───────────────────────────── */

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    static SEQ: AtomicU32 = AtomicU32::new(0);

    /// 每个测试一个独立临时目录（`target/` 之外没人碰），结束自己删掉。
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let n = SEQ.fetch_add(1, Ordering::SeqCst);
            let p = std::env::temp_dir().join(format!(
                "am0039-{tag}-{}-{}-{}",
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

    const GOOD_MANIFEST: &str = r#"{
        "id": "AM-DEMO-HELLO",
        "name": "示例：打个招呼",
        "version": "1.0.0",
        "apiLevel": 1,
        "entry": "main.py",
        "interpreter": "python",
        "summary": "右键任意素材，弹一条 toast",
        "permissions": [],
        "hooks": ["init", "context-menu"],
        "menus": [
            { "title": "打个招呼", "on": "asset" },
            { "title": "插件统计（模板演示）", "on": "plugin" }
        ]
    }"#;

    /* ---------------- manifest ---------------- */

    /// 正常清单：字段都解析出来，`menus[].on` 保持原样。
    #[test]
    fn manifest_parses_and_menus_keep_on() {
        let m = parse_manifest_bytes(GOOD_MANIFEST.as_bytes()).expect("好清单必须解析通过");
        assert_eq!(m.id, "AM-DEMO-HELLO");
        assert_eq!(m.name, "示例：打个招呼");
        assert_eq!(m.version, "1.0.0");
        assert_eq!(m.api_level, 1);
        assert_eq!(m.entry, "main.py");
        assert_eq!(m.menus.len(), 2);
        assert_eq!(m.menus[0].on, "asset");
        assert_eq!(m.menus[1].on, "plugin");
    }

    /// `menus[].on` 省略时按 `asset`（docs §3）。`apiLevel` 省略默认 1。
    #[test]
    fn menu_on_defaults_to_asset_and_api_level_defaults_to_1() {
        let raw = r#"{"id":"AM-A-B","name":"X","entry":"main.exe","menus":[{"title":"t"}]}"#;
        let m = parse_manifest_bytes(raw.as_bytes()).unwrap();
        assert_eq!(m.menus[0].on, "asset", "on 省略必须是 asset（FM 的 family 不能照抄）");
        assert_eq!(m.api_level, 1);
        assert_eq!(m.version, "", "version 缺省为空串，不是解析失败");
    }

    /// 未知字段必须被忽略（插件中心字段 / 将来新字段不能把老运行时噎死）。
    #[test]
    fn unknown_fields_are_ignored() {
        let raw = r#"{
            "id":"AM-A-B","name":"X","entry":"main.exe",
            "author":"someone","brief":"b","detail":"d","files":["a"],
            "somethingNew":{"x":1}
        }"#;
        let m = parse_manifest_bytes(raw.as_bytes()).expect("未知字段不该让解析失败");
        assert_eq!(m.id, "AM-A-B");
    }

    /// 缺必填（id / name / entry）必须返回人话错误，不能 panic。
    #[test]
    fn missing_required_fields_are_errors() {
        let no_id = r#"{"name":"X","entry":"main.exe"}"#;
        assert!(parse_manifest_bytes(no_id.as_bytes()).unwrap_err().contains("id"));
        let no_name = r#"{"id":"AM-A-B","entry":"main.exe"}"#;
        assert!(parse_manifest_bytes(no_name.as_bytes()).unwrap_err().contains("name"));
        let no_entry = r#"{"id":"AM-A-B","name":"X"}"#;
        assert!(parse_manifest_bytes(no_entry.as_bytes()).unwrap_err().contains("entry"));
        assert!(parse_manifest_bytes(b"{ not json").is_err());
    }

    /// id 规则（docs §1：`^AM-[A-Za-z0-9]+-[A-Za-z0-9]+$`、≤40）。
    #[test]
    fn plugin_id_rules() {
        for ok in ["AM-DEMO-HELLO", "AM-MD-EDITOR", "AM-A-B1", "AM-9-9"] {
            assert!(validate_plugin_id(ok).is_ok(), "应通过：{ok}");
        }
        for bad in [
            "",
            "FM-DEMO-HELLO",   // 前缀不是 AM-
            "am-demo-hello",   // 必须大写 AM
            "AM-DEMO",         // 少一段
            "AM-DEMO-HELLO-X", // 多一段
            "AM-DEMO_HELLO",   // 下划线
            "AM--HELLO",       // 空段
            "AM-DEMO-HELLO ",  // 尾空白不 trim
            " AM-DEMO-HELLO",
            "AM-DEMO-HELLO\n",
        ] {
            assert!(validate_plugin_id(bad).is_err(), "应拒绝：{bad:?}");
        }
        let long = format!("AM-{}-{}", "A".repeat(20), "B".repeat(20));
        assert!(long.chars().count() > MAX_ID_CHARS);
        assert!(validate_plugin_id(&long).is_err(), "超过 40 字符要拒");
    }

    /// name 上限 25 字符（中英文都按字符数算）。
    #[test]
    fn name_over_25_chars_is_rejected() {
        let name25: String = "字".repeat(25);
        let ok = format!(r#"{{"id":"AM-A-B","name":"{name25}","entry":"main.py"}}"#);
        assert!(parse_manifest_bytes(ok.as_bytes()).is_ok());
        let name26: String = "字".repeat(26);
        let bad = format!(r#"{{"id":"AM-A-B","name":"{name26}","entry":"main.py"}}"#);
        assert!(parse_manifest_bytes(bad.as_bytes()).unwrap_err().contains("25"));
    }

    /// entry 只认 .py/.js/.mjs/.cjs/.exe，且不许越出插件目录。
    #[test]
    fn entry_rules() {
        for ok in ["main.py", "sub/main.js", "index.mjs", "x.cjs", "tool.exe"] {
            assert!(validate_entry(ok).is_ok(), "应通过：{ok}");
        }
        for bad in [
            "",
            "main.txt",
            "main.pyw",
            "../evil.py",
            "C:/evil.py",
            "sub\\main.py",
            "/abs/main.py",
        ] {
            assert!(validate_entry(bad).is_err(), "应拒绝：{bad:?}");
        }
    }

    /* ---------------- 解释器 ---------------- */

    /// 没有 `interpreter` 字段时按 entry 后缀推断（界面标注与启动必须同口径）。
    #[test]
    fn interpreter_kind_follows_entry_suffix() {
        let m = |entry: &str| PluginManifest {
            id: "AM-A-B".into(),
            name: "X".into(),
            version: "1".into(),
            api_level: 1,
            entry: entry.into(),
            interpreter: None,
            interpreter_path: None,
            permissions: vec![],
            hooks: vec![],
            menus: vec![],
            settings: None,
            summary: None,
            description: None,
            requirements: None,
            bindings: PluginBindings::default(),
        };
        assert_eq!(interpreter_kind(&m("main.py")), "python");
        assert_eq!(interpreter_kind(&m("a.js")), "node");
        assert_eq!(interpreter_kind(&m("a.mjs")), "node");
        assert_eq!(interpreter_kind(&m("a.cjs")), "node");
        assert_eq!(interpreter_kind(&m("a.exe")), "exe");
    }

    /// PATH 探测：跳过 WindowsApps 桩、按 PATH 顺序拿第一个真实存在的。
    #[test]
    fn find_in_path_skips_windows_store_stub() {
        let tmp = TempDir::new("path");
        let store = tmp.path().join("Microsoft").join("WindowsApps");
        let real = tmp.path().join("Python311");
        std::fs::create_dir_all(&store).unwrap();
        std::fs::create_dir_all(&real).unwrap();
        std::fs::write(store.join("python.exe"), b"stub").unwrap();
        std::fs::write(real.join("python.exe"), b"real").unwrap();
        let path_env = format!(
            "{};{}",
            store.to_string_lossy(),
            real.to_string_lossy()
        );
        let got = find_in_path_dirs("python", Some(&path_env), &[]).expect("应找到真实解释器");
        assert_eq!(got, real.join("python.exe"), "WindowsApps 里的桩必须跳过");
    }

    /// 解释器优先级（AC-39-5）：`<data>/runtimes/{kind}` 赢过设置里的手动路径。
    #[test]
    fn managed_runtime_wins_over_manual_path() {
        let tmp = TempDir::new("rt");
        let data = tmp.path().join("data");
        let managed_dir = data.join("runtimes").join("python");
        std::fs::create_dir_all(&managed_dir).unwrap();
        let managed = managed_dir.join("python.exe");
        std::fs::write(&managed, b"m").unwrap();
        let manual = tmp.path().join("manual-python.exe");
        std::fs::write(&manual, b"x").unwrap();

        let got = resolve_interpreter_uncached("python", &data, Some(&manual.to_string_lossy()))
            .expect("应解析到托管运行时");
        assert_eq!(got, managed, "托管运行时优先级高于手动路径");
    }

    /// 没有托管运行时 → 用手动路径（手动路径不存在时才落到系统探测）。
    #[test]
    fn manual_path_is_used_when_no_managed_runtime() {
        let tmp = TempDir::new("manual");
        let data = tmp.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        let manual = tmp.path().join("my-python.exe");
        std::fs::write(&manual, b"x").unwrap();
        let got = resolve_interpreter_uncached("python", &data, Some(&manual.to_string_lossy()))
            .expect("应解析到手动路径");
        assert_eq!(got, manual);
    }

    /// `interpreterPath`（插件自带）指向的文件在不在，决定 runtime_ready。
    #[test]
    fn bundled_runtime_must_exist_or_manual_is_ignored() {
        let tmp = TempDir::new("bundled");
        let dir = tmp.path().join("AM-A-B");
        std::fs::create_dir_all(dir.join("runtime")).unwrap();
        std::fs::write(dir.join("main.py"), b"print(1)").unwrap();
        let mut m = parse_manifest_bytes(
            br#"{"id":"AM-A-B","name":"X","entry":"main.py","interpreterPath":"runtime/python.exe"}"#,
        )
        .unwrap();
        let prefs = crate::UiPrefs::default();
        let data = tmp.path().join("data");
        assert!(
            !runtime_ready(&dir, &m, "python", &data, &prefs),
            "自带解释器文件不存在 → 不算 ready"
        );
        std::fs::write(dir.join("runtime").join("python.exe"), b"x").unwrap();
        assert!(runtime_ready(&dir, &m, "python", &data, &prefs));
        m.interpreter_path = None;
        // 去掉自带之后：这台机器上有没有系统 Python 是环境相关的，不断言结果
    }

    /* ---------------- 日志摘错 ---------------- */

    /// 摘「这个插件最后一条像错误的行」：只看自己的行、跳过噪声、截断 240。
    #[test]
    fn extract_last_error_picks_own_last_error_line() {
        let long_err = format!("Traceback (most recent call last): {}", "x".repeat(400));
        let tail = format!(
            "[1] [plugin:AM-A-B] 已启动（C:\\Python311\\python.exe）\n\
             [2] [plugin:AM-A-B] toast: hello\n\
             [3] [plugin:AM-OTHER] ModuleNotFoundError: 别人的错\n\
             [4] [plugin:AM-A-B] stderr: ValueError: bad value\n\
             [5] [plugin:AM-A-B] {long_err}\n"
        );
        let hit = extract_last_error(&tail, "AM-A-B").expect("应摘到错误");
        assert!(hit.starts_with("Traceback"), "取最后一条：{hit}");
        assert!(
            hit.chars().count() <= MAX_ERROR_CHARS,
            "要截断到 {MAX_ERROR_CHARS} 字符以内"
        );
        assert!(!hit.contains('\n'));
    }

    /// 只有噪声行时返回 None（不能把「已启动」当错误挂在界面上）。
    #[test]
    fn extract_last_error_returns_none_when_all_noise() {
        let tail = "[1] [plugin:AM-A-B] 已启动（python.exe）\n[2] [plugin:AM-A-B] toast: hi\n";
        assert!(extract_last_error(tail, "AM-A-B").is_none());
    }

    /// 日志行带 `[plugin:<id>]` 前缀，换行压平，写完能读回。
    #[test]
    fn log_line_writes_prefixed_flat_line() {
        let tmp = TempDir::new("log");
        log_line(tmp.path(), "AM-A-B", "第一行\n第二行");
        let body = std::fs::read_to_string(plugin_log_path(tmp.path())).unwrap();
        assert!(body.contains("[plugin:AM-A-B]"), "前缀必须有：{body}");
        assert!(
            body.lines().count() == 1,
            "一条日志只能占一行（消息里的换行要压平）：{body}"
        );
        assert!(body.contains("第一行 第二行"));
    }

    /* ---------------- zip 安装 ---------------- */

    fn write_zip(tag: &str, files: &[( &str, &[u8] )]) -> TempDir {
        let tmp = TempDir::new(tag);
        let path = tmp.path().join("plugin.zip");
        let f = std::fs::File::create(&path).unwrap();
        let mut w = zip::ZipWriter::new(f);
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        for (name, body) in files {
            w.start_file(*name, opts).unwrap();
            w.write_all(body).unwrap();
        }
        w.finish().unwrap();
        tmp
    }

    /// 正常包：解到 `<base>/AM-DEMO-HELLO/`，顶层目录前缀被剥掉，清单与入口都在。
    #[test]
    fn install_zip_strips_top_dir_and_writes_files() {
        let tmp = TempDir::new("inst");
        let base = tmp.path().join("plugins");
        let zipdir = write_zip(
            "zipok",
            &[
                ("AM-DEMO-HELLO/plugin.json", GOOD_MANIFEST.as_bytes()),
                ("AM-DEMO-HELLO/main.py", b"print('hi')"),
            ],
        );
        let out = install_zip_into(&zipdir.path().join("plugin.zip"), &base).expect("应装成功");
        assert_eq!(out.id, "AM-DEMO-HELLO");
        let target = base.join("AM-DEMO-HELLO");
        assert!(target.join("plugin.json").is_file());
        assert!(target.join("main.py").is_file());
        assert!(!target.join("AM-DEMO-HELLO").exists(), "顶层目录前缀要被剥掉");
    }

    /// zip-slip：带 `..` 的路径整包拒，且目标目录不落任何文件。
    #[test]
    fn install_rejects_zip_slip_without_writing() {
        let tmp = TempDir::new("slip");
        let base = tmp.path().join("plugins");
        let zipdir = write_zip(
            "zipslip",
            &[
                ("AM-DEMO-HELLO/plugin.json", GOOD_MANIFEST.as_bytes()),
                ("AM-DEMO-HELLO/../../evil.txt", b"pwn"),
            ],
        );
        let err = install_zip_into(&zipdir.path().join("plugin.zip"), &base).unwrap_err();
        assert!(err.contains("越界"), "错误要说人话：{err}");
        assert!(!base.join("AM-DEMO-HELLO").exists(), "校验失败不许落盘");
        assert!(!tmp.path().join("evil.txt").exists());
    }

    /// 数据文件永不被包覆盖：已有的 config.json 保持原样，其余文件照常更新。
    #[test]
    fn install_keeps_existing_data_files() {
        let tmp = TempDir::new("data");
        let base = tmp.path().join("plugins");
        let target = base.join("AM-DEMO-HELLO");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("config.json"), b"{\"mine\":true}").unwrap();
        std::fs::write(target.join("main.py"), b"old").unwrap();
        let zipdir = write_zip(
            "zipdata",
            &[
                ("AM-DEMO-HELLO/plugin.json", GOOD_MANIFEST.as_bytes()),
                ("AM-DEMO-HELLO/main.py", b"new"),
                ("AM-DEMO-HELLO/config.json", b"{\"theirs\":true}"),
                ("AM-DEMO-HELLO/secret.bin", b"their-secret"),
                ("AM-DEMO-HELLO/state.json", b"{\"their\":1}"),
            ],
        );
        install_zip_into(&zipdir.path().join("plugin.zip"), &base).unwrap();
        assert_eq!(
            std::fs::read_to_string(target.join("config.json")).unwrap(),
            "{\"mine\":true}",
            "用户自己的 config.json 不许被包覆盖"
        );
        assert!(!target.join("secret.bin").exists(), "包里的 secret.bin 不许落盘");
        assert!(!target.join("state.json").exists());
        assert_eq!(std::fs::read_to_string(target.join("main.py")).unwrap(), "new");
    }

    /// apiLevel 高于主程序 → 拒装，且不留目录。
    #[test]
    fn install_rejects_higher_api_level() {
        let tmp = TempDir::new("api");
        let base = tmp.path().join("plugins");
        let manifest = br#"{"id":"AM-A-B","name":"X","apiLevel":99,"entry":"main.py"}"#;
        let zipdir = write_zip("zipapi", &[("AM-A-B/plugin.json", manifest.as_slice())]);
        let err = install_zip_into(&zipdir.path().join("plugin.zip"), &base).unwrap_err();
        assert!(err.contains("API 级别"), "{err}");
        assert!(!base.join("AM-A-B").exists());
    }

    /// 同 id 原地覆盖：已装目录名与 id 不同（老包 / 社区包）也认得出，不新开第二个目录。
    #[test]
    fn install_overwrites_same_id_in_place_even_if_dir_name_differs() {
        let tmp = TempDir::new("sameid");
        let base = tmp.path().join("plugins");
        let old = base.join("AM-DEMO-HELLO__someone");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(old.join("plugin.json"), GOOD_MANIFEST).unwrap();
        std::fs::write(old.join("keep.txt"), b"keep me").unwrap();
        let zipdir = write_zip(
            "zipsame",
            &[
                ("AM-DEMO-HELLO/plugin.json", GOOD_MANIFEST.as_bytes()),
                ("AM-DEMO-HELLO/main.py", b"new"),
            ],
        );
        install_zip_into(&zipdir.path().join("plugin.zip"), &base).unwrap();
        assert!(old.join("main.py").is_file(), "应装进已有同 id 目录");
        assert!(
            !base.join("AM-DEMO-HELLO").exists(),
            "不许并排出第二个同 id 目录"
        );
    }

    /// 坏 zip / 不是插件包 → 人话错误（不 panic）。
    #[test]
    fn install_rejects_garbage_and_non_plugin_zip() {
        let tmp = TempDir::new("badzip");
        let base = tmp.path().join("plugins");
        let garbage = tmp.path().join("garbage.zip");
        std::fs::write(&garbage, b"not a zip at all").unwrap();
        let err = install_zip_into(&garbage, &base).unwrap_err();
        assert!(err.contains("zip"), "{err}");

        let zipdir = write_zip("notplugin", &[("readme.txt", b"hello")]);
        let err = install_zip_into(&zipdir.path().join("plugin.zip"), &base).unwrap_err();
        assert!(err.contains("plugin.json"), "{err}");
    }

    /* ---------------- open-url / 窗口 label / 协议消息 ---------------- */

    /// open-url 只认回环 http 与 https，其余拒绝。
    #[test]
    fn open_url_classification() {
        use UrlTarget::*;
        assert_eq!(classify_open_url("http://127.0.0.1:51234/?token=a"), App);
        assert_eq!(classify_open_url("http://localhost:8080/x"), App);
        assert_eq!(classify_open_url("https://github.com/706972745/Manager-Plugin"), Browser);
        assert_eq!(classify_open_url("http://example.com/x"), Reject, "非回环 http 拒绝");
        assert_eq!(classify_open_url("file:///C:/Windows/win.ini"), Reject);
        assert_eq!(classify_open_url("javascript:alert(1)"), Reject);
        assert_eq!(classify_open_url("data:text/html,<h1>x</h1>"), Reject);
        assert_eq!(classify_open_url("mailto:a@b.c"), Reject);
        assert_eq!(classify_open_url("http://127.0.0.1:1/a\nb"), Reject, "控制字符拒绝");
        assert_eq!(classify_open_url(""), Reject);
    }

    /// 窗口 label：`plugin-` 前缀 + slug + 8 位哈希；不同 id 不撞名；字符集安全。
    #[test]
    fn plugin_window_label_is_safe_and_unique() {
        let a = plugin_window_label("AM-DEMO-HELLO");
        assert!(a.starts_with("plugin-am-demo-hello-"), "{a}");
        assert!(
            a.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'),
            "label 只能有字母数字与 -：{a}"
        );
        assert_eq!(a, plugin_window_label("AM-DEMO-HELLO"), "同一 id 必须稳定");
        assert_ne!(
            plugin_window_label("AM-A.B"),
            plugin_window_label("AM-A-B"),
            "归一后相同 slug 的 id 靠哈希区分"
        );
    }

    /// 本地 API 没开：`init` 里**没有** apiBase / apiToken（旧插件不受影响）。
    #[test]
    fn init_message_has_no_api_fields() {
        let v = init_message("AM-A-B", None);
        assert_eq!(v["type"], "init");
        assert_eq!(v["pluginId"], "AM-A-B");
        assert_eq!(v["apiLevel"], 1);
        assert!(v.get("apiBase").is_none(), "API 没开不许发 apiBase");
        assert!(v.get("apiToken").is_none(), "API 没开不许发 apiToken");
    }

    /// 本地 API 开着：`init` 带 apiBase（`/api/v1`）与 apiToken（AM-0046 插件受限令牌）。
    #[test]
    fn init_message_with_api_fields() {
        let v = init_message("AM-API-PROBE", Some((52332, "plugin-abc")));
        assert_eq!(v["type"], "init");
        assert_eq!(v["pluginId"], "AM-API-PROBE");
        assert_eq!(v["apiLevel"], 1);
        assert_eq!(v["apiBase"], "http://127.0.0.1:52332/api/v1");
        assert_eq!(v["apiToken"], "plugin-abc");
    }

    /// `invoke` 行的形状：`{type, hook, payload}`（hook 与 payload 原样带过去）。
    #[test]
    fn invoke_message_shape() {
        let payload = json!({
            "menu": "打个招呼",
            "source": "asset",
            "asset": { "id": 1, "name": "a.png", "path": "E:\\lib\\a.png" },
            "selectedIds": [1]
        });
        let v = invoke_message("context-menu", &payload);
        assert_eq!(v["type"], "invoke");
        assert_eq!(v["hook"], "context-menu");
        assert_eq!(v["payload"]["menu"], "打个招呼");
        assert_eq!(v["payload"]["asset"]["name"], "a.png");
        assert_eq!(v["payload"]["selectedIds"][0], 1);
    }

    /// 插件行右键的 payload 只有 menu + source，不带 asset（docs §6.3）。
    #[test]
    fn plugin_row_invoke_payload_has_no_asset() {
        let payload = json!({ "menu": "插件统计（模板演示）", "source": "plugin-row" });
        let v = invoke_message("context-menu", &payload);
        assert_eq!(v["payload"]["source"], "plugin-row");
        assert!(v["payload"].get("asset").is_none());
    }

    /* ---------------- stdout 协议 ---------------- */

    /// 非 JSON 行不崩、记一行日志；未知类型也不崩。
    #[test]
    fn non_json_and_unknown_stdout_lines_are_logged_not_fatal() {
        let tmp = TempDir::new("stdout");
        handle_stdout_line(tmp.path(), "AM-A-B", "print 出来的脏行");
        handle_stdout_line(tmp.path(), "AM-A-B", r#"{"type":"whatever","x":1}"#);
        let body = std::fs::read_to_string(plugin_log_path(tmp.path())).unwrap();
        assert!(body.contains("无法解析的 stdout 行"), "{body}");
        assert!(body.contains("未知的 stdout 消息类型"), "{body}");
    }

    /// `log` 消息进日志（带前缀），且不产生任何界面事件副作用（没有 AppHandle 也不崩）。
    #[test]
    fn log_message_goes_to_plugin_log() {
        let tmp = TempDir::new("msg");
        handle_stdout_line(tmp.path(), "AM-A-B", r#"{"type":"log","message":"已就绪"}"#);
        let body = std::fs::read_to_string(plugin_log_path(tmp.path())).unwrap();
        assert!(body.contains("[plugin:AM-A-B] 已就绪"), "{body}");
    }

    /// 读线程：非法 UTF-8 不 panic、不提前结束（后面的好行照样读出来）。
    #[test]
    fn pump_lines_survives_invalid_utf8() {
        let mut got: Vec<String> = Vec::new();
        let bytes: Vec<u8> = b"a\xFF\xFEb\nsecond\n".to_vec();
        pump_lines(bytes.as_slice(), |l| got.push(l.to_string()));
        assert_eq!(got.len(), 2, "两行都要读出来：{got:?}");
        assert!(got[1] == "second");
    }

    /* ---------------- AM-0042：下载安全（唯一出处） ---------------- */

    /// host 白名单：只认 https + 表内 host（URL 归一后 host 是小写）。
    #[test]
    fn host_whitelist_requires_https_and_known_host() {
        let allowed = ["github.com", "raw.githubusercontent.com"];
        assert!(check_host_in("https://github.com/a/b", &allowed).is_ok());
        assert!(check_host_in("https://raw.githubusercontent.com/a/b/c.json", &allowed).is_ok());
        assert!(
            check_host_in("https://GITHUB.com/a", &allowed).is_ok(),
            "URL 归一后 host 是小写，同一个主机不该被误拒"
        );
        assert!(
            check_host_in("http://github.com/a", &allowed).is_err(),
            "非 https 一律拒"
        );
        assert!(
            check_host_in("https://evil.example/a", &allowed).is_err(),
            "表外 host 拒"
        );
        assert!(
            check_host_in("https://github.com.evil.example/a", &allowed).is_err(),
            "后缀伪造不算命中"
        );
        assert!(check_host_in("not a url", &allowed).is_err());
        assert!(check_host_in("file:///C:/x", &allowed).is_err());
        assert!(check_host_in("https:///nohost", &allowed).is_err());
    }

    /// 逐跳重定向策略能建起来（`Attempt` 字段私有，语义断言落在 `check_host_in` 上）。
    #[test]
    fn redirect_policy_for_uses_the_same_host_gate() {
        static HOSTS: [&str; 1] = ["github.com"];
        let _policy = redirect_policy_for(&HOSTS);
        assert!(check_host_in("https://github.com/x", &HOSTS).is_ok());
        assert!(check_host_in("https://objects.githubusercontent.com/x", &HOSTS).is_err());
    }

    /// 相对路径白名单：`..` / 绝对路径 / 反斜杠 / 盘符 / `.` 段 / 空串一律拒。
    #[test]
    fn safe_rel_path_rejects_all_escape_forms() {
        for ok in ["a", "a/b.js", "assets/index-abc.js", "sub/dir/file.css"] {
            assert!(is_safe_rel_path(ok), "应通过：{ok}");
        }
        for bad in [
            "",
            ".",
            "./a",
            "../a",
            "a/../b",
            "/abs",
            "a\\b",
            "C:a",
            "C:/a",
            "..",
        ] {
            assert!(!is_safe_rel_path(bad), "应拒绝：{bad:?}");
        }
    }

    /// 面板来的 id：只走 `validate_plugin_id`，**不 trim、不改写**，错误里不回显原始控制字符。
    #[test]
    fn sanitize_plugin_id_accepts_only_the_am_rule() {
        assert_eq!(sanitize_plugin_id("AM-DEMO-HELLO").unwrap(), "AM-DEMO-HELLO");
        assert_eq!(sanitize_plugin_id("AM-A-B1").unwrap(), "AM-A-B1");
        assert!(sanitize_plugin_id("AM-DEMO-HELLO ").is_err(), "不 trim");
        assert!(sanitize_plugin_id(" AM-DEMO-HELLO").is_err());
        assert!(sanitize_plugin_id("FM-DEMO-HELLO").is_err(), "AM 前缀");
        assert!(sanitize_plugin_id("AM-DEMO").is_err());
        assert!(sanitize_plugin_id("").is_err());
        let err = sanitize_plugin_id("AM-X-Y\r\n").unwrap_err();
        assert!(!err.contains('\r') && !err.contains('\n'), "错误里不许有裸换行：{err:?}");
    }

    /* ---------------- AM-0042：卸载（AC-42-20） ---------------- */

    /// 建一个已装插件目录（manifest id 与目录名一致）。
    fn make_installed(data: &Path, dir_name: &str, manifest: &str, extra: &[(&str, &str)]) -> PathBuf {
        let dir = plugins_dir_for(data).join(dir_name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("plugin.json"), manifest).unwrap();
        for (name, body) in extra {
            std::fs::write(dir.join(name), body).unwrap();
        }
        dir
    }

    #[test]
    fn uninstall_missing_plugin_is_an_error() {
        let tmp = TempDir::new("unmiss");
        let data = tmp.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        let err = uninstall_in(&data, "AM-NOPE-NONE").unwrap_err();
        assert!(err.contains("插件未安装"), "{err}");
        assert_eq!(dir_of_in(&data, "AM-NOPE-NONE").unwrap_err(), err);
    }

    #[test]
    fn uninstall_rejects_bad_id_without_echoing_controls() {
        let tmp = TempDir::new("unbadid");
        let data = tmp.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        let err = uninstall_in(&data, "AM-A-B\n").unwrap_err();
        assert!(!err.contains('\n'), "错误里不许有裸换行：{err:?}");
    }

    #[test]
    fn uninstall_removes_dir_and_prefs_but_keeps_others() {
        let tmp = TempDir::new("unok");
        let data = tmp.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        // 用独立 ID（不复用 AM-DEMO-HELLO）：全局运行表会被并行测试（uninstall_stops_running_plugin）占用，
        // 共用同一 ID 在 CI 多线程下会互相污染（AM-0043 发布轮首次暴露）。
        let target = make_installed(
            &data,
            "AM-UNIN-ONE",
            r#"{"id":"AM-UNIN-ONE","name":"卸载目标","entry":"main.py"}"#,
            &[("main.py", "print(1)")],
        );
        let other = make_installed(
            &data,
            "AM-UNIN-TWO",
            r#"{"id":"AM-UNIN-TWO","name":"别人","entry":"main.py"}"#,
            &[("main.py", "print(2)")],
        );
        std::fs::write(data.join("keep.txt"), b"keep").unwrap();
        // 启用列表里有它
        crate::update_ui_prefs(&data, |p| {
            p.plugins_enabled = vec!["AM-UNIN-ONE".into(), "AM-UNIN-TWO".into()];
            Ok(())
        })
        .unwrap();

        uninstall_in(&data, "AM-UNIN-ONE").expect("卸载应成功");
        assert!(!target.exists(), "目标插件目录要删掉");
        assert!(other.join("plugin.json").is_file(), "别的插件目录不许动");
        assert!(data.join("keep.txt").is_file(), "数据目录里别的文件不许动");
        let prefs = crate::read_ui_prefs_at(&data);
        assert!(!prefs.plugins_enabled.contains(&"AM-UNIN-ONE".to_string()));
        assert!(prefs.plugins_enabled.contains(&"AM-UNIN-TWO".to_string()));
        assert!(!is_running("AM-UNIN-ONE"));
    }

    /// 运行中的插件被卸载：进程要停掉（用 `cmd /C ping` 造一个假运行时）。
    #[cfg(windows)]
    #[test]
    fn uninstall_stops_running_plugin() {
        let tmp = TempDir::new("unrun");
        let data = tmp.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        let target = make_installed(
            &data,
            "AM-UNRUN-ONE",
            r#"{"id":"AM-UNRUN-ONE","name":"运行中卸载","entry":"main.py"}"#,
            &[("main.py", "print(1)")],
        );
        // 假运行时：ping 自己 30 次（约 30 秒），足够活着被我们 kill
        let mut child = Command::new("cmd")
            .args(["/C", "ping", "-n", "30", "127.0.0.1"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("起假插件进程");
        let stdin = child.stdin.take().expect("假进程应有 stdin");
        runtimes()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert("AM-UNRUN-ONE".to_string(), Runtime { child, stdin, token: None });
        assert!(is_running("AM-UNRUN-ONE"));

        uninstall_in(&data, "AM-UNRUN-ONE").expect("卸载运行中的插件应成功");
        assert!(!is_running("AM-UNRUN-ONE"), "卸载后运行表里不能再有它");
        assert!(!target.exists(), "目录要删掉");
        assert!(
            !crate::read_ui_prefs_at(&data)
                .plugins_enabled
                .contains(&"AM-UNRUN-ONE".to_string()),
            "pluginsEnabled 要摘掉"
        );
    }

    /* ---------------- AM-0042：runtimes 探活 ---------------- */

    #[test]
    fn runtime_available_matches_resolve_interpreter() {
        let tmp = TempDir::new("rtavail");
        let data = tmp.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        let prefs = crate::UiPrefs::default();
        for kind in ["python", "node"] {
            assert_eq!(
                runtime_available_in(&data, &prefs, kind),
                resolve_interpreter_uncached(kind, &data, None).is_some(),
                "{kind} 的探活口径必须与启动同一套"
            );
        }
        // 非运行时类型恒 false（不猜）
        assert!(!runtime_available_in(&data, &prefs, "exe"));
        assert!(!runtime_available_in(&data, &prefs, "unknown"));
    }

    /// 托管运行时（`<data>/runtimes/python/python.exe`）存在 → 一定探到 true。
    #[test]
    fn runtime_available_sees_managed_runtime() {
        let tmp = TempDir::new("rtmanaged");
        let data = tmp.path().join("data");
        let managed = data.join("runtimes").join("python");
        std::fs::create_dir_all(&managed).unwrap();
        std::fs::write(managed.join("python.exe"), b"m").unwrap();
        let prefs = crate::UiPrefs::default();
        assert!(runtime_available_in(&data, &prefs, "python"));
    }

    /* ---------------- AM-0055：宿主交互绑定 ---------------- */

    #[test]
    fn bindings_manifest_parse_and_normalize() {
        let raw = r#"{
            "id":"AM-BIND-TEST","name":"绑定测试","entry":"main.py",
            "hooks":["init","open","thumb","hotkey"],
            "bindings":{
                "open":["TXT",".MD","md","bad ext",""],
                "thumb":["CDR","STP"],
                "hotkeys":[
                    {"key":" Ctrl+Alt+E "},
                    {"key":"","action":"x"},
                    {"key":"Ctrl+Shift+1","action":"bad action!","label":"  打开文本  "}
                ]
            }
        }"#;
        let m = parse_manifest_bytes(raw.as_bytes()).expect("清单应解析通过");
        assert_eq!(m.bindings.open, vec!["txt", "md"], "小写/去点/去重/坏值丢弃");
        assert_eq!(m.bindings.thumb, vec!["cdr"], "一个后缀一个插件：只保留第 1 个");
        assert_eq!(m.bindings.hotkeys.len(), 2, "空 key 丢弃");
        assert_eq!(m.bindings.hotkeys[0].key, "Ctrl+Alt+E");
        assert_eq!(m.bindings.hotkeys[0].action, "default", "action 缺省兜底");
        assert_eq!(m.bindings.hotkeys[1].action, "default", "非法 action 兜底");
        assert_eq!(m.bindings.hotkeys[1].label.as_deref(), Some("打开文本"));
    }

    #[test]
    fn bindings_ext_rules_and_request_id() {
        assert_eq!(normalize_binding_ext(" .CDR ").as_deref(), Some("cdr"));
        assert_eq!(normalize_binding_ext("txt"), Some("txt".into()));
        assert_eq!(normalize_binding_ext("c dr"), None);
        assert_eq!(normalize_binding_ext(""), None);
        assert_eq!(normalize_binding_ext(".hidden").as_deref(), Some("hidden"));
        assert_eq!(normalize_binding_ext(&"a".repeat(17)), None);
        assert!(validate_request_id("view-12345678").is_ok());
        assert!(validate_request_id("short").is_err());
        assert!(validate_request_id("has space 123").is_err());
        assert!(validate_request_id("路径不该允许123").is_err());
    }

    #[test]
    fn bindings_compose_first_wins_by_id() {
        let active = vec![
            (
                "AM-A-FIRST".to_string(),
                PluginBindings {
                    open: vec!["txt".into()],
                    thumb: vec!["cdr".into()],
                    hotkeys: vec![PluginHotkey {
                        key: "Ctrl+Alt+E".into(),
                        action: "open".into(),
                        label: None,
                    }],
                },
            ),
            (
                "AM-B-SECOND".to_string(),
                PluginBindings {
                    open: vec!["txt".into(), "md".into()],
                    thumb: vec!["cdr".into(), "stp".into()],
                    hotkeys: vec![PluginHotkey {
                        key: "Ctrl+Alt+T".into(),
                        action: "default".into(),
                        label: Some("T".into()),
                    }],
                },
            ),
        ];
        let map = compose_bindings(&active);
        assert_eq!(map.open.get("txt").map(String::as_str), Some("AM-A-FIRST"));
        assert_eq!(map.open.get("md").map(String::as_str), Some("AM-B-SECOND"));
        assert_eq!(map.thumb.get("cdr").map(String::as_str), Some("AM-A-FIRST"));
        assert_eq!(map.thumb.get("stp").map(String::as_str), Some("AM-B-SECOND"));
        assert_eq!(map.hotkeys.len(), 2);
        assert_eq!(map.hotkeys[0].plugin_id, "AM-A-FIRST");
        assert_eq!(map.hotkeys[1].action, "default");
    }
}
