//! 本地 HTTP API（AM-0045 · M2，对齐 FontManager「本地 API」：回环只监听 127.0.0.1、
//! 令牌鉴权、权限表复用 `perms.rs`、重大操作二道闸）。
//!
//! 管什么：
//! - `<data>/api.json`：**既是配置也是发现文件**（`enabled` / `requestedPort` / `token` /
//!   `dangerous` / `dangerousAllow` + 运行时字段 `port` / `pid` / `version` / `running`）；
//! - 手写回环 HTTP 服务（`std::net::TcpListener`，零新依赖）：只绑 `127.0.0.1`，
//!   请求带 `Authorization: Bearer <token>`；`Host` 必须是回环；逐路由 `perm_for` 权限表 +
//!   `DANGEROUS_PERMS` 二道闸（总开关 + 按客户端勾选）；
//! - 端点（M2 最小端集，按本仓能力裁剪）：`GET /health` `/routes` `/library` `/assets`
//!   `/assets/{id}` `/shelves` `/plugins` `/settings` `/system/paths`、
//!   `POST /plugins/{id}/enable`、`PUT /settings`。
//! - 两类令牌（AM-0046 补全插件令牌）：**主令牌**（`api.json.token`，`Scope::full("app")` 全权）
//!   与**插件受限令牌**（`plugin-<32hex>`，作用域 `plugin:<插件id>` + manifest 清洗后的权限；
//!   由 `plugins::enable_in` 在 API 正在监听时签发、停用/退出/API 关闭时回收）。
//!
//! 不做什么：上传（M4）；字体域端点（FM 专属）。
//!
//! 硬约束：
//! - `/settings` 只暴露白名单键（绝不含 token / 数据根 / 库路径），白名单与写入都走
//!   `main.rs` 的 `api_settings_*`（`update_ui_prefs` 仍是唯一写入口）；
//! - 鉴权顺序：回环 Host（403）→ 令牌（401）→ 路由（404）→ 权限（403）→ 危险二道闸（403）→ 处理；
//! - 危险二道闸的「客户端身份」：插件令牌只代表它自己（取 `plugin:<id>`，**忽略 `X-Am-Client`**）；
//!   主令牌按 `X-Am-Client` 归类；
//! - 服务线程只做阻塞 IO + 短临界区（`App` 的 `Mutex`）/只 emit 事件不建窗。

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use am_core::model::AssetQuery;
use am_core::App;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tauri::AppHandle;
use tauri::Emitter;

use crate::perms;
use crate::plugins;

/* ───────────────────────────── 常量 ───────────────────────────── */

/// 单次请求头上限（超过直接断）
const MAX_HEADER_BYTES: usize = 64 * 1024;
/// 请求体上限（PUT /settings 很小；POST enable 只有 {on:bool}）
const MAX_BODY_BYTES: usize = 1024 * 1024;
/// 连接读超时
const IO_TIMEOUT: Duration = Duration::from_secs(15);
/// 列表默认 / 最大条数
const LIST_DEFAULT_LIMIT: i64 = 50;
const LIST_MAX_LIMIT: i64 = 500;

/// API 版本：写进 `/health`，客户端据此判断宿主支持哪些能力（AM-0045 M2）。
pub const API_VERSION: &str = "1";

/// 令牌作用域（AM-0046）：主令牌 = `*` 全权；插件令牌 = manifest 清洗后的权限集合。
#[derive(Debug, Clone)]
pub struct Scope {
    /// `app` = 主令牌；`plugin:<插件id>` = 插件受限令牌
    pub name: String,
    pub perms: Vec<String>,
}

impl Scope {
    pub fn full(name: &str) -> Self {
        Scope {
            name: name.to_string(),
            perms: vec!["*".to_string()],
        }
    }
    /// 这枚令牌有没有 `need` 这项权限（`*` = 全权）
    pub fn allow(&self, need: &str) -> bool {
        self.perms.iter().any(|p| p == "*" || p == need)
    }
    /// 插件令牌 → 归属插件 id（小写）；主令牌 → None
    pub fn plugin_id(&self) -> Option<String> {
        self.name
            .strip_prefix("plugin:")
            .map(|s| s.to_ascii_lowercase())
    }
}

/// 重大操作权限（二道闸覆盖的权限名；与 FM 同口径：**写操作**才可能危险）。
pub const DANGEROUS_PERMS: &[&str] = &["write:plugins", "write:settings"];

/* ───────────────────────────── 路由表（唯一出处） ───────────────────────────── */

#[derive(Debug, Clone, Copy)]
pub struct Route {
    pub method: &'static str,
    /// 模式：`{id}` 匹配单段非空路径
    pub path: &'static str,
    /// `None` = 只要令牌有效（/health /routes）
    pub perm: Option<&'static str>,
    pub dangerous: bool,
    pub desc: &'static str,
}

/// 全部端点。**加路由 = 同时改这里 + `perm_for` 测试 + `/routes` 输出**（三者同源）。
pub const ROUTES: &[Route] = &[
    Route { method: "GET", path: "/health", perm: None, dangerous: false, desc: "令牌自检与版本" },
    Route { method: "GET", path: "/routes", perm: None, dangerous: false, desc: "接口目录" },
    Route { method: "GET", path: "/library", perm: Some("read:library"), dangerous: false, desc: "当前库 / 库根列表 / 统计" },
    Route { method: "GET", path: "/assets", perm: Some("read:assets"), dangerous: false, desc: "素材分页列表（dirId/recursive/kinds/text/sort/color/minRating/limit）" },
    Route { method: "GET", path: "/assets/{id}", perm: Some("read:assets"), dangerous: false, desc: "单素材详情" },
    Route { method: "GET", path: "/shelves", perm: Some("read:shelves"), dangerous: false, desc: "分组 / 快照 / 标签 / 自动标签货架列表（含成员数）" },
    Route { method: "GET", path: "/plugins", perm: Some("read:plugins"), dangerous: false, desc: "已装插件与运行状态" },
    Route { method: "POST", path: "/plugins/{id}/enable", perm: Some("write:plugins"), dangerous: true, desc: "启用 / 停用插件（body: {on:true|false}）" },
    Route { method: "GET", path: "/settings", perm: Some("read:settings"), dangerous: false, desc: "白名单界面偏好（不含令牌/路径）" },
    Route { method: "PUT", path: "/settings", perm: Some("write:settings"), dangerous: true, desc: "改白名单界面偏好（undoSteps/pluginCenterAutoUpdate/closeToTray/startMinimized）" },
    Route { method: "GET", path: "/system/paths", perm: Some("read:settings"), dangerous: false, desc: "数据目录 / 插件目录 / 运行时目录 / 面板目录" },
];

fn split_path(p: &str) -> Vec<&str> {
    p.split('/').filter(|s| !s.is_empty()).collect()
}

/// 路由匹配（`{id}` 段匹配任意非空单段）。不匹配 = None（404）。
pub fn route_of(method: &str, path: &str) -> Option<&'static Route> {
    let seg = split_path(path);
    for r in ROUTES {
        if r.method != method {
            continue;
        }
        let pat = split_path(r.path);
        if pat.len() != seg.len() {
            continue;
        }
        let mut ok = true;
        for (a, b) in pat.iter().zip(seg.iter()) {
            if a.starts_with('{') {
                if b.is_empty() {
                    ok = false;
                    break;
                }
            } else if a != b {
                ok = false;
                break;
            }
        }
        if ok {
            return Some(r);
        }
    }
    None
}

/// 路径里 `{id}` 段的值（`/assets/42` → `Some("42")`）。
fn path_param<'a>(pattern: &str, path: &'a str) -> Option<&'a str> {
    split_path(pattern)
        .iter()
        .zip(split_path(path).iter())
        .find(|(p, _)| p.starts_with('{'))
        .map(|(_, v)| *v)
}

pub fn is_dangerous(perm: &str) -> bool {
    DANGEROUS_PERMS.contains(&perm)
}

/* ───────────────────────────── 配置（api.json） ───────────────────────────── */

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApiConfig {
    /// 总开关（默认关；开了才起回环服务）
    #[serde(default)]
    pub enabled: bool,
    /// 期望端口：0 = 自动挑一个空闲端口
    #[serde(default)]
    pub requested_port: u16,
    /// 主令牌（32 位小写 hex；首次读取时生成；重置后旧令牌立即失效）
    #[serde(default)]
    pub token: String,
    /// 允许重大操作（总开关，默认关）
    #[serde(default)]
    pub dangerous: bool,
    /// 允许谁做重大操作：`api` / `mcp` / `api:名字` / `mcp:名字` / 插件 id（小写存）
    #[serde(default)]
    pub dangerous_allow: Vec<String>,
    /// 实际监听端口（0 = 没在跑）—— 运行时字段
    #[serde(default)]
    pub port: u16,
    /// 进程号 —— 运行时字段
    #[serde(default)]
    pub pid: u32,
    /// 版本 —— 运行时字段
    #[serde(default)]
    pub version: String,
    /// 正在监听 —— 运行时字段
    #[serde(default)]
    pub running: bool,
    /// 指定端口被占用、已退回随机端口 —— 运行时字段（界面据此提示一句）
    #[serde(default)]
    pub port_fallback: bool,
}

impl Default for ApiConfig {
    fn default() -> Self {
        ApiConfig {
            enabled: false,
            requested_port: 0,
            token: String::new(),
            dangerous: false,
            dangerous_allow: Vec::new(),
            port: 0,
            pid: 0,
            version: String::new(),
            running: false,
            port_fallback: false,
        }
    }
}

/// 客户端标识 / 允许名单条目的规范化：trim + 小写；只认 `api` / `mcp` 类别（可带 `:名字` 或 `:*`）
/// 与插件 id（`am-xxx-xxx` 形态）。不合法 → None（脏值不落盘）。
pub fn normalize_client(raw: &str) -> Option<String> {
    let s = raw.trim().to_ascii_lowercase();
    if s.is_empty() || s.len() > 64 {
        return None;
    }
    if s == "api" || s == "mcp" || s == "api:*" || s == "mcp:*" {
        return Some(s);
    }
    if let Some(rest) = s.strip_prefix("api:").or_else(|| s.strip_prefix("mcp:")) {
        if !rest.is_empty()
            && rest
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        {
            return Some(s);
        }
        return None;
    }
    // 插件 id：与 plugins 同一套形态（小写 `am-` 开头，字母数字段）
    if s.starts_with("am-") && plugins::sanitize_plugin_id(&s.to_ascii_uppercase()).is_ok() {
        return Some(s);
    }
    None
}

pub fn sanitize_allow(list: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for item in list {
        if let Some(n) = normalize_client(item) {
            if !out.contains(&n) {
                out.push(n);
            }
        }
    }
    out
}

fn clean_token(raw: &str) -> String {
    let t = raw.trim().to_ascii_lowercase();
    if t.len() == 32 && t.chars().all(|c| c.is_ascii_hexdigit()) {
        t
    } else {
        String::new()
    }
}

/// 加载 `<data>/api.json`：缺字段补默认、脏值归一、空令牌补生成，并立刻写回。
pub fn load_config(data: &Path) -> ApiConfig {
    let p = data.join("api.json");
    let mut c: ApiConfig = std::fs::read_to_string(&p)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    c.token = clean_token(&c.token);
    if c.token.is_empty() {
        c.token = crate::workshop::random_hex32();
    }
    c.dangerous_allow = sanitize_allow(&c.dangerous_allow);
    // 运行时字段一律以本次进程为准（旧的 pid/port 是上次会话的残留）
    c.port = 0;
    c.pid = 0;
    c.running = false;
    c.port_fallback = false;
    c.version = env!("CARGO_PKG_VERSION").to_string();
    let _ = save_config(data, &c);
    c
}

pub fn save_config(data: &Path, c: &ApiConfig) -> Result<(), String> {
    let _ = std::fs::create_dir_all(data);
    let tmp = data.join("api.json.tmp");
    let body = serde_json::to_string_pretty(c).map_err(|e| e.to_string())?;
    std::fs::write(&tmp, body).map_err(|e| format!("写 api.json 失败：{e}"))?;
    std::fs::rename(&tmp, data.join("api.json")).map_err(|e| format!("写 api.json 失败：{e}"))
}

pub fn client_allowed(cfg: &ApiConfig, who: &str) -> bool {
    let Some(who) = normalize_client(who) else {
        return false;
    };
    let cat = who.split(':').next().unwrap_or("");
    for e in &cfg.dangerous_allow {
        if e == &who {
            return true;
        }
        // 勾 api / mcp = 这一类全部允许（含带名字的）
        if e == cat || e == &format!("{cat}:*") {
            return true;
        }
    }
    false
}

fn header_of<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

fn client_name(headers: &[(String, String)]) -> String {
    header_of(headers, "x-am-client")
        .and_then(normalize_client)
        .unwrap_or_else(|| "api".to_string())
}

fn token_ok(expected: &str, got: Option<&str>) -> bool {
    let Some(got) = got else { return false };
    let a = expected.as_bytes();
    let b = got.trim().as_bytes();
    if a.is_empty() || a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for i in 0..a.len() {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

fn bearer(headers: &[(String, String)]) -> Option<&str> {
    let raw = header_of(headers, "authorization")?.trim();
    let (scheme, rest) = raw.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    Some(rest.trim())
}

/// `Host` 必须是回环地址（防 DNS rebinding）；带了端口就必须等于实际监听端口。
fn host_ok(headers: &[(String, String)], port: u16) -> bool {
    let Some(h) = header_of(headers, "host") else {
        return false;
    };
    let h = h.trim().to_ascii_lowercase();
    let (name, p) = match h.rsplit_once(':') {
        Some((n, p)) => (n.to_string(), p.parse::<u16>().ok()),
        None => (h.clone(), None),
    };
    if name != "127.0.0.1" && name != "localhost" {
        return false;
    }
    match p {
        Some(pp) => port == 0 || pp == port,
        None => true,
    }
}

/* ───────────────────────────── Hub ───────────────────────────── */

pub struct Hub {
    pub data: PathBuf,
    cfg: Mutex<ApiConfig>,
    state: Mutex<Option<Arc<Mutex<App>>>>,
    stop: Mutex<Option<Arc<AtomicBool>>>,
    port: AtomicU16,
    /// 插件受限令牌（AM-0046）：token → 作用域。只在内存，进程重启即清空。
    tokens: Mutex<HashMap<String, Scope>>,
    /// 主窗 AppHandle：API 写操作成功后广播前端刷新事件（`plugins:changed` / `ui-prefs:changed`）
    app: Mutex<Option<AppHandle>>,
}

static HUB: OnceLock<Arc<Hub>> = OnceLock::new();

impl Hub {
    fn new(data: PathBuf, cfg: ApiConfig) -> Arc<Hub> {
        Arc::new(Hub {
            data,
            cfg: Mutex::new(cfg),
            state: Mutex::new(None),
            stop: Mutex::new(None),
            port: AtomicU16::new(0),
            tokens: Mutex::new(HashMap::new()),
            app: Mutex::new(None),
        })
    }

    fn cfg(&self) -> ApiConfig {
        self.cfg.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// 主窗广播（拿不到 AppHandle —— 单测 / 还没 init 完 —— 就静默跳过）
    fn emit(&self, event: &str, payload: Value) {
        let app = self.app.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(a) = app {
            let _ = a.emit(event, payload);
        }
    }

    /// 把当前配置 + 运行时字段写进 `api.json`。
    fn persist(&self, c: &ApiConfig, running: bool, port: u16, fallback: bool) {
        let mut out = c.clone();
        out.port = if running { port } else { 0 };
        out.pid = if running { std::process::id() } else { 0 };
        out.running = running;
        out.port_fallback = fallback && running;
        out.version = env!("CARGO_PKG_VERSION").to_string();
        let _ = save_config(&self.data, &out);
    }

    fn with_app<T>(&self, f: impl FnOnce(&mut App) -> Result<T, String>) -> Result<T, String> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let Some(st) = st else {
            return Err("应用状态尚未就绪".into());
        };
        let mut app = st.lock().unwrap_or_else(|e| e.into_inner());
        f(&mut app)
    }
}

/// 启动时调用一次：读/建 api.json，记下共享的 `App`；开着就起服务。
pub fn init(app: AppHandle, data: PathBuf, state: Arc<Mutex<App>>) {
    let cfg = load_config(&data);
    let hub = Hub::new(data.clone(), cfg.clone());
    *hub.state.lock().unwrap_or_else(|e| e.into_inner()) = Some(state);
    *hub.app.lock().unwrap_or_else(|e| e.into_inner()) = Some(app);
    let _ = HUB.set(hub.clone());
    if cfg.enabled {
        match start_server(&hub) {
            Ok(port) => crate::log_runtime(
                &data,
                &format!("[api] 本地 API 已开启：http://127.0.0.1:{port}/api/v1"),
            ),
            Err(e) => crate::log_runtime(&data, &format!("[api] 本地 API 启动失败：{e}")),
        }
    }
}

fn start_server(hub: &Arc<Hub>) -> Result<u16, String> {
    let requested = hub.cfg.lock().unwrap_or_else(|e| e.into_inner()).requested_port;
    let (listener, fallback) = match TcpListener::bind((Ipv4Addr::LOCALHOST, requested)) {
        Ok(l) => (l, false),
        Err(e) if requested != 0 => {
            let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).map_err(|e2| {
                format!("绑定 127.0.0.1 失败：{e2}（指定端口 {requested} 不可用：{e}）")
            })?;
            (l, true)
        }
        Err(e) => return Err(format!("绑定 127.0.0.1 失败：{e}")),
    };
    let port = listener
        .local_addr()
        .map_err(|e| e.to_string())?
        .port();
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    let stop = Arc::new(AtomicBool::new(false));
    *hub.stop.lock().unwrap_or_else(|e| e.into_inner()) = Some(stop.clone());
    hub.port.store(port, Ordering::SeqCst);
    let cfg = hub.cfg();
    hub.persist(&cfg, true, port, fallback);
    let h = hub.clone();
    std::thread::Builder::new()
        .name("am-api".into())
        .spawn(move || accept_loop(listener, h, stop))
        .map_err(|e| format!("启动本地 API 线程失败：{e}"))?;
    Ok(port)
}

fn stop_server(hub: &Hub) {
    if let Some(flag) = hub.stop.lock().unwrap_or_else(|e| e.into_inner()).take() {
        flag.store(true, Ordering::SeqCst);
    }
    hub.port.store(0, Ordering::SeqCst);
    // 服务停了：插件令牌全部作废（重新开启时由 plugins 重启运行中的插件重新领取）
    if let Ok(mut map) = hub.tokens.lock() {
        map.clear();
    }
    let cfg = hub.cfg();
    hub.persist(&cfg, false, 0, false);
}

fn accept_loop(listener: TcpListener, hub: Arc<Hub>, stop: Arc<AtomicBool>) {
    while !stop.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, _peer)) => {
                let h = hub.clone();
                std::thread::spawn(move || {
                    let _ = handle_connection(stream, &h);
                });
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(15));
            }
            Err(_) => std::thread::sleep(Duration::from_millis(30)),
        }
    }
}

/* ───────────────────────────── HTTP 解析 / 响应 ───────────────────────────── */

#[derive(Debug)]
struct HttpReq {
    method: String,
    path: String,
    query: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

#[derive(Debug)]
pub(crate) struct HttpResp {
    status: u16,
    body: String,
}

fn reason_of(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Payload Too Large",
        422 => "Unprocessable Entity",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "OK",
    }
}

fn ok_json(v: Value) -> HttpResp {
    HttpResp {
        status: 200,
        body: v.to_string(),
    }
}

fn err_json(status: u16, msg: impl Into<String>) -> HttpResp {
    HttpResp {
        status,
        body: json!({ "error": msg.into() }).to_string(),
    }
}

fn read_http_request(stream: &mut TcpStream) -> Result<HttpReq, String> {
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
    let mut buf: Vec<u8> = Vec::with_capacity(2048);
    let mut tmp = [0u8; 2048];
    let head_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        if buf.len() > MAX_HEADER_BYTES {
            return Err("请求头过大".into());
        }
        let n = stream.read(&mut tmp).map_err(|e| e.to_string())?;
        if n == 0 {
            return Err("连接已关闭".into());
        }
        buf.extend_from_slice(&tmp[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..head_end - 4]).to_string();
    let mut lines = head.split("\r\n");
    let first = lines.next().ok_or("空请求")?;
    let mut parts = first.split_whitespace();
    let method = parts.next().ok_or("缺方法")?.to_ascii_uppercase();
    let target = parts.next().ok_or("缺路径")?;
    let (raw_path, query) = match target.split_once('?') {
        Some((p, q)) => (p, q.to_string()),
        None => (target, String::new()),
    };
    let path = pct_decode(raw_path);
    let mut headers: Vec<(String, String)> = Vec::new();
    for l in lines {
        if let Some((k, v)) = l.split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    let clen: usize = header_of(&headers, "content-length")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(0);
    if clen > MAX_BODY_BYTES {
        return Err("请求体过大".into());
    }
    let mut body: Vec<u8> = buf[head_end..].to_vec();
    while body.len() < clen {
        let n = stream.read(&mut tmp).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&tmp[..n]);
    }
    body.truncate(clen);
    Ok(HttpReq {
        method,
        path,
        query,
        headers,
        body,
    })
}

fn write_http_response(stream: &mut TcpStream, resp: &HttpResp) {
    let body = resp.body.as_bytes();
    let head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\n\r\n",
        resp.status,
        reason_of(resp.status),
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
}

fn handle_connection(mut stream: TcpStream, hub: &Hub) -> Result<(), String> {
    let req = match read_http_request(&mut stream) {
        Ok(r) => r,
        Err(e) => {
            write_http_response(&mut stream, &err_json(400, e));
            return Ok(());
        }
    };
    let resp = dispatch(hub, &req.method, &req.path, &req.query, &req.headers, &req.body);
    write_http_response(&mut stream, &resp);
    Ok(())
}

fn pct_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' if i + 2 < b.len() => {
                let h = (b[i + 1] as char).to_digit(16);
                let l = (b[i + 2] as char).to_digit(16);
                if let (Some(h), Some(l)) = (h, l) {
                    out.push((h * 16 + l) as u8);
                    i += 3;
                    continue;
                }
                out.push(b[i]);
                i += 1;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_query(q: &str) -> HashMap<String, String> {
    let mut m = HashMap::new();
    for kv in q.split('&') {
        if kv.is_empty() {
            continue;
        }
        let (k, v) = match kv.split_once('=') {
            Some((k, v)) => (k, v),
            None => (kv, ""),
        };
        m.insert(pct_decode(k), pct_decode(v));
    }
    m
}

/* ───────────────────────────── 分发 ───────────────────────────── */

/// 鉴权 + 路由 + 危险二道闸 + 处理。供真实服务与单测共用（单测可直接构造 `Hub`）。
pub(crate) fn dispatch(
    hub: &Hub,
    method: &str,
    path: &str,
    query: &str,
    headers: &[(String, String)],
    body: &[u8],
) -> HttpResp {
    // 统一入口前缀：`/api/v1/health` 与 `/health` 等价（对外文档给的是 `/api/v1` 前缀）
    let path = match path.strip_prefix("/api/v1") {
        Some(rest) if rest.is_empty() => "/",
        Some(rest) if rest.starts_with('/') => rest,
        _ => path,
    };
    let cfg = hub.cfg();
    let port = hub.port.load(Ordering::SeqCst);
    if !host_ok(headers, port) {
        return err_json(403, "Host 不被允许：本地 API 只接受回环地址（127.0.0.1 / localhost）");
    }
    // 令牌 → 作用域（AM-0046）：主令牌 = 全权；插件令牌 = 内存表里注册的受限作用域。
    let scope = match bearer(headers) {
        Some(t) if token_ok(&cfg.token, Some(t)) => Scope::full("app"),
        Some(t) => match hub.tokens.lock().ok().and_then(|m| m.get(t).cloned()) {
            Some(s) => s,
            None => {
                return err_json(401, "未授权：缺少或错误的访问令牌（Authorization: Bearer <token>）")
            }
        },
        None => return err_json(401, "未授权：缺少或错误的访问令牌（Authorization: Bearer <token>）"),
    };
    let Some(route) = route_of(method, path) else {
        return err_json(404, format!("未知接口：{method} {path}"));
    };
    if let Some(perm) = route.perm {
        if !perms::is_known_perm(perm) {
            return err_json(500, format!("路由权限未登记：{perm}"));
        }
        if !scope.allow(perm) {
            return err_json(
                403,
                format!(
                    "令牌「{}」没有权限 {perm}（插件需在 plugin.json 的 permissions 里申报）",
                    scope.name
                ),
            );
        }
    }
    if route.dangerous && route.perm.map(is_dangerous).unwrap_or(false) {
        if !cfg.dangerous {
            return err_json(
                403,
                "重大操作未开启：请到 设置 → 插件与集成 → 本地 API 打开「允许危险操作」",
            );
        }
        // 插件令牌只代表它自己（忽略 X-Am-Client，防冒名）；主令牌仍按请求头归类。
        let who = scope.plugin_id().unwrap_or_else(|| client_name(headers));
        if !client_allowed(&cfg, &who) {
            return err_json(
                403,
                format!("客户端「{who}」未被允许执行重大操作：请到 设置 → 插件与集成 → 本地 API 勾选它"),
            );
        }
    }
    handle_route(hub, &cfg, &scope, route, path, query, body)
}

fn handle_route(
    hub: &Hub,
    cfg: &ApiConfig,
    scope: &Scope,
    route: &Route,
    path: &str,
    query: &str,
    body: &[u8],
) -> HttpResp {
    let target = format!("{} {}", route.method, route.path);
    match target.as_str() {
        "GET /health" => ok_json(json!({
            "ok": true,
            "app": "AssetManager",
            "version": env!("CARGO_PKG_VERSION"),
            "apiVersion": API_VERSION,
            "routes": ROUTES.len(),
            "port": hub.port.load(Ordering::SeqCst),
            "dangerous": cfg.dangerous,
            // 本枚令牌自己的身份与权限（不是全局清单）：插件据此知道自己能调什么
            "tokenName": scope.name,
            "permissions": scope.perms,
        })),
        "GET /routes" => ok_json(json!({
            "routes": ROUTES.iter().map(|r| json!({
                "method": r.method,
                "path": r.path,
                "perm": r.perm,
                "dangerous": r.dangerous,
                "desc": r.desc,
            })).collect::<Vec<_>>()
        })),
        "GET /library" => match hub.with_app(|app| {
            let mut libs = Vec::new();
            for id in app.lib_ids() {
                libs.push(json!({
                    "id": id,
                    "root": app.lib_root(id).unwrap_or_default(),
                    "label": app.lib_label(id).unwrap_or_default(),
                }));
            }
            Ok(json!({
                "currentLib": app.current_lib_id(),
                "libs": libs,
                "total": app.total().unwrap_or(0),
            }))
        }) {
            Ok(v) => ok_json(v),
            Err(e) => err_json(500, e),
        },
        "GET /assets" => {
            let qs = parse_query(query);
            let int_of = |k: &str| qs.get(k).and_then(|s| s.parse::<i64>().ok());
            let bool_of = |k: &str| matches!(qs.get(k).map(String::as_str), Some("1") | Some("true"));
            let limit = int_of("limit").unwrap_or(LIST_DEFAULT_LIMIT).clamp(1, LIST_MAX_LIMIT);
            let kinds = qs.get("kinds").map(|s| {
                s.split(',')
                    .filter_map(|x| x.trim().parse::<i32>().ok())
                    .collect::<Vec<_>>()
            });
            let q = AssetQuery {
                dir_id: int_of("dirId"),
                recursive: bool_of("recursive"),
                kinds: kinds.filter(|v| !v.is_empty()),
                text: qs.get("text").cloned().filter(|s| !s.is_empty()),
                sort: qs.get("sort").cloned().filter(|s| !s.is_empty()),
                color: qs.get("color").cloned().filter(|s| !s.is_empty()),
                min_rating: int_of("minRating").map(|v| v as i32),
                limit: Some(limit),
                ..Default::default()
            };
            match hub.with_app(|app| app.list(&q)) {
                Ok(items) => {
                    let n = items.len();
                    ok_json(json!({ "items": items, "count": n, "limit": limit }))
                }
                Err(e) => err_json(500, e),
            }
        }
        "GET /assets/{id}" => {
            let Some(raw) = path_param("/assets/{id}", path) else {
                return err_json(404, "缺少素材 id");
            };
            match raw.parse::<i64>() {
                Ok(id) => match hub.with_app(|app| app.asset(id)) {
                    Ok(Some(a)) => ok_json(json!(a)),
                    Ok(None) => err_json(404, format!("素材不存在：{id}")),
                    Err(e) => err_json(500, e),
                },
                Err(_) => err_json(400, format!("素材 id 必须是整数：{raw}")),
            }
        }
        "GET /shelves" => {
            let qs = parse_query(query);
            let kind = qs.get("kind").cloned().filter(|s| !s.is_empty());
            match hub.with_app(|app| list_shelves(app, kind.as_deref())) {
                Ok(v) => ok_json(json!({ "shelves": v })),
                Err(e) => err_json(500, e),
            }
        }
        "GET /plugins" => {
            let list = plugins::list_in(&hub.data);
            let items: Vec<Value> = list
                .into_iter()
                .map(|p| {
                    json!({
                        "id": p.id,
                        "name": p.name,
                        "version": p.version,
                        "summary": p.summary,
                        "enabled": p.enabled,
                        "running": p.running,
                        "error": p.error,
                        "interpreter": p.interpreter,
                        "runtimeReady": p.runtime_ready,
                    })
                })
                .collect();
            ok_json(json!({ "plugins": items }))
        }
        "POST /plugins/{id}/enable" => {
            let Some(raw_id) = path_param("/plugins/{id}/enable", path) else {
                return err_json(404, "缺少插件 id");
            };
            let Ok(body_v) = serde_json::from_slice::<Value>(body) else {
                return err_json(400, "请求体必须是 JSON：{\"on\": true|false}");
            };
            let Some(on) = body_v.get("on").and_then(Value::as_bool) else {
                return err_json(422, "请求体缺少布尔字段 on");
            };
            match plugins::set_enabled_in(&hub.data, raw_id, on) {
                Ok(p) => {
                    // 主窗据此刷新：设置→插件行（PluginsCard）、素材右键「插件 ›」（App.tsx）
                    hub.emit("plugins:changed", Value::Null);
                    ok_json(json!({
                        "id": p.id, "name": p.name, "enabled": p.enabled, "running": p.running, "error": p.error,
                    }))
                }
                Err(e) => err_json(400, e),
            }
        }
        "GET /settings" => ok_json(crate::api_read_settings(&hub.data)),
        "PUT /settings" => {
            let Ok(body_v) = serde_json::from_slice::<Value>(body) else {
                return err_json(400, "请求体必须是 JSON 对象");
            };
            let Some(map) = body_v.as_object() else {
                return err_json(400, "请求体必须是 JSON 对象");
            };
            match crate::api_patch_settings(&hub.data, map) {
                Ok(v) => {
                    // 主窗据此刷新：PluginCenterCard 的「自动更新」开关等（ui-prefs:changed）
                    hub.emit("ui-prefs:changed", Value::Null);
                    ok_json(v)
                }
                Err(e) => err_json(400, e),
            }
        }
        "GET /system/paths" => ok_json(json!({
            "dataDir": hub.data.to_string_lossy(),
            "pluginsDir": plugins::plugins_dir_for(&hub.data).to_string_lossy(),
            "runtimesDir": hub.data.join("runtimes").to_string_lossy(),
            "workshopDir": hub.data.join("workshop").to_string_lossy(),
        })),
        _ => err_json(404, format!("未知接口：{} {path}", route.method)),
    }
}

fn list_shelves(app: &mut App, kind: Option<&str>) -> Result<Vec<Value>, String> {
    let conn = app.shelf_db();
    let sql = "SELECT s.id, s.kind, s.name, s.color, s.grp, s.sort, \
               (SELECT COUNT(*) FROM shelf_items i WHERE i.shelf_id = s.id) \
               FROM shelves s WHERE (?1 IS NULL OR s.kind = ?1) ORDER BY s.sort, s.id";
    let mut st = conn.prepare(sql).map_err(|e| e.to_string())?;
    let rows = st
        .query_map([kind], |r| {
            Ok(json!({
                "id": r.get::<_, i64>(0)?,
                "kind": r.get::<_, String>(1)?,
                "name": r.get::<_, String>(2)?,
                "color": r.get::<_, Option<String>>(3)?,
                "groupId": r.get::<_, Option<i64>>(4)?,
                "sort": r.get::<_, i64>(5)?,
                "count": r.get::<_, i64>(6)?,
            }))
        })
        .map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r.map_err(|e| e.to_string())?);
    }
    Ok(out)
}

/* ───────────────────────────── 命令层（给 main.rs 调用） ───────────────────────────── */

fn hub_ref() -> Result<Arc<Hub>, String> {
    HUB.get().cloned().ok_or_else(|| "本地 API 尚未初始化".to_string())
}

/// 本地 API 是否正在监听（服务端口非 0 才有；插件签令牌前先问这个）。
pub fn listening_port() -> Option<u16> {
    let hub = HUB.get()?;
    let p = hub.port.load(Ordering::SeqCst);
    (p != 0).then_some(p)
}

/// 给插件签发受限令牌（AM-0046）：`perms` 由调用方按 manifest 清洗后传入
/// （`perms::sanitize_plugin_perms` —— `*` 与未知权限已经被丢掉）。
/// 本地 API 没在监听 → `None`（不发令牌；插件也就调不了 API）。
pub fn issue_plugin_token(plugin_id: &str, perms: &[String]) -> Option<String> {
    let hub = HUB.get()?;
    if hub.port.load(Ordering::SeqCst) == 0 {
        return None;
    }
    let token = format!("plugin-{}", crate::workshop::random_hex32());
    let mut map = hub.tokens.lock().ok()?;
    map.insert(
        token.clone(),
        Scope {
            name: format!("plugin:{plugin_id}"),
            perms: perms.to_vec(),
        },
    );
    Some(token)
}

/// 撤销一枚插件令牌（停用 / 进程自己退出 / 退出软件时调）。
pub fn revoke_token(token: &str) {
    if let Some(hub) = HUB.get() {
        if let Ok(mut map) = hub.tokens.lock() {
            map.remove(token);
        }
    }
}

/// 当前在册的插件令牌数（日志 / 单测用）。
pub fn plugin_token_count() -> usize {
    HUB.get()
        .and_then(|h| h.tokens.lock().ok().map(|m| m.len()))
        .unwrap_or(0)
}

/// 界面读的当前配置快照（含运行时字段）。
pub fn snapshot() -> Result<ApiConfig, String> {
    let hub = hub_ref()?;
    let mut c = hub.cfg();
    let port = hub.port.load(Ordering::SeqCst);
    c.port = port;
    c.running = port != 0;
    c.pid = if c.running { std::process::id() } else { 0 };
    c.version = env!("CARGO_PKG_VERSION").to_string();
    Ok(c)
}

fn mutate(f: impl FnOnce(&mut ApiConfig) -> Result<(), String>) -> Result<ApiConfig, String> {
    let hub = hub_ref()?;
    {
        let mut c = hub.cfg.lock().unwrap_or_else(|e| e.into_inner());
        f(&mut c)?;
        let snap = c.clone();
        drop(c);
        hub.persist(&snap, hub.port.load(Ordering::SeqCst) != 0, hub.port.load(Ordering::SeqCst), false);
    }
    snapshot()
}

pub fn set_enabled(enabled: bool) -> Result<ApiConfig, String> {
    let hub = hub_ref()?;
    {
        let mut c = hub.cfg.lock().unwrap_or_else(|e| e.into_inner());
        c.enabled = enabled;
    }
    stop_server(&hub);
    if enabled {
        let port = start_server(&hub).map_err(|e| {
            // 起不来：回滚开关，别让界面显示「已开启」却没有服务
            if let Ok(mut c) = hub.cfg.lock() {
                c.enabled = false;
            }
            hub.persist(&hub.cfg(), false, 0, false);
            e
        })?;
        crate::log_runtime(
            &hub.data,
            &format!("[api] 本地 API 已开启：http://127.0.0.1:{port}/api/v1"),
        );
        refresh_plugin_tokens(&hub);
    } else {
        crate::log_runtime(&hub.data, "[api] 本地 API 已关闭");
    }
    snapshot()
}

/// 本地 API 刚开 / 换了端口：让正在运行的插件重启一次、重新领取受限令牌（AM-0046）。
/// API 关闭或重启时旧令牌已经作废（`stop_server` 清表），端口也可能变了 —— 不重发的话
/// 插件手里是一枚死令牌 / 指向旧端口的 `apiBase`。只动运行中的插件，失败只记日志。
fn refresh_plugin_tokens(hub: &Hub) {
    let n = crate::plugins::refresh_api_tokens(&hub.data);
    if n > 0 {
        crate::log_runtime(
            &hub.data,
            &format!(
                "[api] 已重启 {n} 个运行中的插件并重新签发受限令牌（在册 {} 枚）",
                plugin_token_count()
            ),
        );
    }
}

pub fn set_port(port: u16) -> Result<ApiConfig, String> {
    if port != 0 && port < 1024 {
        return Err("端口要大于 1023、小于 65536（0 = 自动）".into());
    }
    let hub = hub_ref()?;
    {
        let mut c = hub.cfg.lock().unwrap_or_else(|e| e.into_inner());
        c.requested_port = port;
    }
    let enabled = hub.cfg().enabled;
    stop_server(&hub);
    if enabled {
        start_server(&hub)?;
        refresh_plugin_tokens(&hub);
    }
    snapshot()
}

pub fn reset_token() -> Result<ApiConfig, String> {
    let token = crate::workshop::random_hex32();
    mutate(|c| {
        c.token = token;
        Ok(())
    })
}

pub fn set_dangerous(on: bool) -> Result<ApiConfig, String> {
    mutate(|c| {
        c.dangerous = on;
        Ok(())
    })
}

pub fn set_allowed_clients(clients: Vec<String>) -> Result<ApiConfig, String> {
    let clean = sanitize_allow(&clients);
    mutate(|c| {
        c.dangerous_allow = clean;
        Ok(())
    })
}

/* ───────────────────────────── 单测 ───────────────────────────── */

#[cfg(test)]
mod tests {
    use super::*;

    fn hub_in(dir: &Path) -> Arc<Hub> {
        let cfg = load_config(dir);
        Hub::new(dir.to_path_buf(), cfg)
    }

    fn hdr(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn auth_headers(token: &str) -> Vec<(String, String)> {
        hdr(&[
            ("Host", "127.0.0.1"),
            ("Authorization", &format!("Bearer {token}")),
        ])
    }

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            let p = std::env::temp_dir().join(format!(
                "am-api-{tag}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&p).unwrap();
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

    /* ---- 契约测试（照 FM 五条口径） ---- */

    #[test]
    fn every_route_has_known_perm_and_valid_shape() {
        let mut seen = std::collections::HashSet::new();
        for r in ROUTES {
            assert!(
                ["GET", "POST", "PUT", "DELETE", "PATCH"].contains(&r.method),
                "非法方法：{} {}",
                r.method,
                r.path
            );
            assert!(r.path.starts_with('/'), "路径要以 / 开头：{}", r.path);
            assert!(!r.desc.trim().is_empty(), "每条路由要有说明：{}", r.path);
            if let Some(p) = r.perm {
                assert!(perms::is_known_perm(p), "权限不在 perms 表里：{p}");
                assert_eq!(is_dangerous(p), r.dangerous, "危险标记与 DANGEROUS_PERMS 不一致：{p}");
            } else {
                assert!(!r.dangerous, "无权限路由不能标危险：{}", r.path);
            }
            assert!(
                seen.insert((r.method, r.path)),
                "路由重复：{} {}",
                r.method,
                r.path
            );
            assert!(
                route_of(r.method, &r.path.replace("{id}", "1")).is_some(),
                "route_of 匹配不到：{} {}",
                r.method,
                r.path
            );
        }
    }

    #[test]
    fn new_route_perms_are_precise() {
        let cases = [
            ("GET", "/health", None, false),
            ("GET", "/routes", None, false),
            ("GET", "/library", Some("read:library"), false),
            ("GET", "/assets", Some("read:assets"), false),
            ("GET", "/assets/42", Some("read:assets"), false),
            ("GET", "/shelves", Some("read:shelves"), false),
            ("GET", "/plugins", Some("read:plugins"), false),
            ("POST", "/plugins/AM-X/1/enable", None, false), // 段数不对 → 404
            ("POST", "/plugins/AM-MD-EDITOR/enable", Some("write:plugins"), true),
            ("GET", "/settings", Some("read:settings"), false),
            ("PUT", "/settings", Some("write:settings"), true),
            ("GET", "/system/paths", Some("read:settings"), false),
            ("GET", "/nope", None, false),
        ];
        for (m, p, want_perm, want_danger) in cases {
            match (route_of(m, p), want_perm) {
                (None, None) => continue,
                (Some(r), Some(want)) => {
                    assert_eq!(r.perm, Some(want), "{m} {p}");
                    assert_eq!(r.dangerous, want_danger, "{m} {p}");
                }
                (Some(r), None) => {
                    assert_eq!(r.perm, None, "{m} {p}");
                    assert_eq!(r.dangerous, want_danger, "{m} {p}");
                }
                (None, Some(w)) => panic!("{m} {p}: 应命中 {w} 但 404 了"),
            }
        }
    }

    #[test]
    fn dangerous_perms_include_new_writes_and_no_reads() {
        assert!(is_dangerous("write:plugins"));
        assert!(is_dangerous("write:settings"));
        assert!(!is_dangerous("read:plugins"));
        assert!(!is_dangerous("read:settings"));
        assert!(!is_dangerous("write:shelves"), "写货架未列危险（M2 不做货架写）");
        for r in ROUTES {
            if let Some(p) = r.perm {
                if r.dangerous {
                    assert!(is_dangerous(p), "{p} 标了 dangerous 但不在 DANGEROUS_PERMS");
                }
                assert!(
                    !(r.dangerous && p.starts_with("read:")),
                    "读接口不该标危险：{p}"
                );
            }
        }
    }

    #[test]
    fn route_docs_cover_every_route_and_routes_endpoint_matches_gate_table() {
        let tmp = TempDir::new("routes");
        let hub = hub_in(tmp.path());
        let tok = hub.cfg().token.clone();
        let resp = dispatch(&hub, "GET", "/routes", "", &auth_headers(&tok), b"");
        assert_eq!(resp.status, 200);
        let v: Value = serde_json::from_str(&resp.body).unwrap();
        let arr = v["routes"].as_array().unwrap();
        assert_eq!(arr.len(), ROUTES.len(), "/routes 必须与 ROUTES 同长");
        for (got, want) in arr.iter().zip(ROUTES.iter()) {
            assert_eq!(got["method"], want.method);
            assert_eq!(got["path"], want.path);
            assert_eq!(got["perm"], json!(want.perm));
            assert_eq!(got["dangerous"], want.dangerous);
            assert!(!got["desc"].as_str().unwrap().is_empty());
        }
    }

    /* ---- 鉴权 / 危险二道闸 ---- */

    #[test]
    fn dispatch_requires_token_and_loopback_host() {
        let tmp = TempDir::new("auth");
        let hub = hub_in(tmp.path());
        let tok = hub.cfg().token.clone();
        assert_eq!(tok.len(), 32);
        // 无令牌
        let r = dispatch(&hub, "GET", "/health", "", &hdr(&[("Host", "127.0.0.1")]), b"");
        assert_eq!(r.status, 401);
        assert!(r.body.contains("未授权"));
        // 错令牌
        let r = dispatch(&hub, "GET", "/health", "", &hdr(&[("Host", "localhost"), ("Authorization", "Bearer deadbeef")]), b"");
        assert_eq!(r.status, 401);
        // 非回环 Host（DNS rebinding）
        let r = dispatch(&hub, "GET", "/health", "", &hdr(&[("Host", "evil.example"), ("Authorization", &format!("Bearer {tok}"))]), b"");
        assert_eq!(r.status, 403);
        // 正常
        let r = dispatch(&hub, "GET", "/health", "", &auth_headers(&tok), b"");
        assert_eq!(r.status, 200);
        assert!(r.body.contains("\"ok\":true"));
        // `/api/v1` 前缀与裸路径等价
        let r = dispatch(&hub, "GET", "/api/v1/health", "", &auth_headers(&tok), b"");
        assert_eq!(r.status, 200, "{}", r.body);
        let r = dispatch(&hub, "GET", "/api/v1/routes", "", &auth_headers(&tok), b"");
        assert_eq!(r.status, 200);
        // 未知接口 → 404（先过鉴权）
        let r = dispatch(&hub, "GET", "/nope", "", &auth_headers(&tok), b"");
        assert_eq!(r.status, 404);
        let r = dispatch(&hub, "GET", "/nope", "", &hdr(&[("Host", "127.0.0.1")]), b"");
        assert_eq!(r.status, 401, "未知接口无令牌也必须先 401");
    }

    #[test]
    fn dangerous_gate_needs_switch_and_allowlist() {
        let tmp = TempDir::new("gate");
        let hub = hub_in(tmp.path());
        let tok = hub.cfg().token.clone();
        // 总开关关 → 403（即使名单里有 api）
        {
            let mut c = hub.cfg.lock().unwrap();
            c.dangerous = false;
            c.dangerous_allow = vec!["api".into()];
        }
        let body = br#"{"undoSteps":12}"#;
        let r = dispatch(&hub, "PUT", "/settings", "", &auth_headers(&tok), body);
        assert_eq!(r.status, 403);
        assert!(r.body.contains("允许危险操作"));
        // 总开关开，但客户端没勾 → 403
        {
            let mut c = hub.cfg.lock().unwrap();
            c.dangerous = true;
            c.dangerous_allow = vec!["mcp".into()];
        }
        let r = dispatch(&hub, "PUT", "/settings", "", &auth_headers(&tok), body);
        assert_eq!(r.status, 403);
        assert!(r.body.contains("未被允许"));
        // 勾上 api → 200 且真的写进 ui-prefs.json
        {
            let mut c = hub.cfg.lock().unwrap();
            c.dangerous_allow = vec!["api".into()];
        }
        let r = dispatch(&hub, "PUT", "/settings", "", &auth_headers(&tok), body);
        assert_eq!(r.status, 200, "{}", r.body);
        let v: Value = serde_json::from_str(&r.body).unwrap();
        assert_eq!(v["undoSteps"], 12);
        let prefs_v = crate::api_read_settings(tmp.path());
        assert_eq!(prefs_v["undoSteps"], 12);
        // 具名客户端 mcp:claude：勾 mcp 类别即放行；只勾 api:backup 不放行
        {
            let mut c = hub.cfg.lock().unwrap();
            c.dangerous_allow = vec!["api:backup".into()];
        }
        let hh = hdr(&[
            ("Host", "127.0.0.1"),
            ("Authorization", &format!("Bearer {tok}")),
            ("X-Am-Client", "mcp:claude"),
        ]);
        let r = dispatch(&hub, "PUT", "/settings", "", &hh, body);
        assert_eq!(r.status, 403);
        {
            let mut c = hub.cfg.lock().unwrap();
            c.dangerous_allow = vec!["mcp".into()];
        }
        let r = dispatch(&hub, "PUT", "/settings", "", &hh, body);
        assert_eq!(r.status, 200, "{}", r.body);
        // 未知客户端名（不合法形态）回退成 "api"，不会因乱写头就绕过
        let bad = hdr(&[
            ("Host", "127.0.0.1"),
            ("Authorization", &format!("Bearer {tok}")),
            ("X-Am-Client", "!!!not-valid!!!"),
        ]);
        {
            let mut c = hub.cfg.lock().unwrap();
            c.dangerous_allow = vec!["mcp".into()];
        }
        let r = dispatch(&hub, "PUT", "/settings", "", &bad, body);
        assert_eq!(r.status, 403);
    }

    #[test]
    fn dangerous_enable_plugin_validates_body_and_gate() {
        let tmp = TempDir::new("enable");
        let hub = hub_in(tmp.path());
        let tok = hub.cfg().token.clone();
        let r = dispatch(&hub, "POST", "/plugins/AM-NOPE-NOPE/enable", "", &auth_headers(&tok), b"{}");
        assert_eq!(r.status, 403, "危险总开关默认关 → 先 403（还没到 body 校验）");
        {
            let mut c = hub.cfg.lock().unwrap();
            c.dangerous = true;
            c.dangerous_allow = vec!["api".into()];
        }
        let r = dispatch(&hub, "POST", "/plugins/AM-NOPE-NOPE/enable", "", &auth_headers(&tok), b"not json");
        assert_eq!(r.status, 400);
        let r = dispatch(&hub, "POST", "/plugins/AM-NOPE-NOPE/enable", "", &auth_headers(&tok), b"{}");
        assert_eq!(r.status, 422, "缺 on 字段 → 422");
        let r = dispatch(&hub, "POST", "/plugins/AM-NOPE-NOPE/enable", "", &auth_headers(&tok), b"{\"on\":true}");
        assert_eq!(r.status, 400, "插件不存在 → 400 人话：{}", r.body);
        assert!(r.body.contains("没找到插件"));
    }

    #[test]
    fn client_name_and_allow_rules() {
        let cfg = ApiConfig {
            dangerous_allow: vec!["api".into(), "mcp".into(), "am-demo-hello".into()],
            ..ApiConfig::default()
        };
        assert!(client_allowed(&cfg, "api"));
        assert!(client_allowed(&cfg, "api:backup"), "勾 api = 这一类全部允许");
        assert!(client_allowed(&cfg, "mcp:claude"));
        assert!(client_allowed(&cfg, "AM-DEMO-HELLO"), "插件 id 大小写不敏感匹配");
        assert!(!client_allowed(&cfg, "mcp2"));
        assert!(!client_allowed(&cfg, "am-other-plugin"));
        let only = ApiConfig {
            dangerous_allow: vec!["mcp:claude".into()],
            ..ApiConfig::default()
        };
        assert!(client_allowed(&only, "mcp:claude"));
        assert!(!client_allowed(&only, "mcp:other"));
        assert!(!client_allowed(&only, "mcp"));
        assert_eq!(normalize_client(" MCP:Claude "), Some("mcp:claude".into()));
        assert_eq!(normalize_client("api:*"), Some("api:*".into()));
        assert_eq!(normalize_client("api:有空格"), None);
        assert_eq!(normalize_client("evil"), None);
        assert_eq!(client_name(&hdr(&[("X-Am-Client", "mcp:claude")])), "mcp:claude");
        assert_eq!(client_name(&hdr(&[("X-Am-Client", "junk name")])), "api");
        assert_eq!(client_name(&[]), "api");
    }

    #[test]
    fn config_roundtrip_sanitizes_and_generates_token() {
        let tmp = TempDir::new("cfg");
        let dir = tmp.path();
        let c = load_config(dir);
        assert!(!c.enabled, "默认关");
        assert_eq!(c.token.len(), 32);
        assert!(c.token.chars().all(|ch| ch.is_ascii_hexdigit()));
        // 坏文件 → 默认 + 新令牌
        std::fs::write(dir.join("api.json"), b"{not json").unwrap();
        let c2 = load_config(dir);
        assert_eq!(c2.token.len(), 32);
        // 脏 allow 值清洗 + 令牌大小写归一小写
        let dirty = json!({
            "enabled": true,
            "requestedPort": 8765,
            "token": c.token.to_ascii_uppercase(),
            "dangerous": true,
            "dangerousAllow": [" API ", "mcp:*", "mcp:claude", "junk entry", "api", "mcp:"],
            "port": 9999,
            "pid": 12345
        });
        std::fs::write(dir.join("api.json"), dirty.to_string()).unwrap();
        let c3 = load_config(dir);
        assert!(c3.enabled);
        assert_eq!(c3.requested_port, 8765);
        assert_eq!(c3.token, c.token.to_ascii_lowercase());
        assert_eq!(c3.dangerous_allow, vec!["api".to_string(), "mcp:*".to_string(), "mcp:claude".to_string()]);
        assert_eq!(c3.port, 0, "上一次会话的运行时字段必须清零");
        assert_eq!(c3.pid, 0);
        assert!(!c3.running);
    }

    #[test]
    fn server_binds_loopback_only_and_serves_health() {
        let tmp = TempDir::new("srv");
        let hub = hub_in(tmp.path());
        let tok = hub.cfg().token.clone();
        let port = start_server(&hub).expect("绑定回环端口应成功");
        assert!(port != 0);
        // 只应绑在 127.0.0.1：非回环地址不可达（本机若无相应网卡则不可 bind，跳过该断言）
        use std::net::TcpStream as S;
        let mut s = S::connect(("127.0.0.1", port)).expect("回环应可连");
        let req = format!(
            "GET /health HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {tok}\r\nConnection: close\r\n\r\n"
        );
        s.write_all(req.as_bytes()).unwrap();
        let mut resp = String::new();
        s.read_to_string(&mut resp).unwrap();
        assert!(resp.starts_with("HTTP/1.1 200 OK"), "{resp}");
        assert!(resp.contains("\"ok\":true"), "{resp}");
        // 无令牌 → 401
        let mut s2 = S::connect(("127.0.0.1", port)).expect("回环应可连");
        let req = format!("GET /health HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
        s2.write_all(req.as_bytes()).unwrap();
        let mut resp2 = String::new();
        s2.read_to_string(&mut resp2).unwrap();
        assert!(resp2.starts_with("HTTP/1.1 401 Unauthorized"), "{resp2}");
        stop_server(&hub);
        assert_eq!(hub.port.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn settings_whitelist_never_leaks_paths_or_token() {
        let tmp = TempDir::new("set");
        let hub = hub_in(tmp.path());
        let tok = hub.cfg().token.clone();
        let r = dispatch(&hub, "GET", "/settings", "", &auth_headers(&tok), b"");
        assert_eq!(r.status, 200);
        let v: Value = serde_json::from_str(&r.body).unwrap();
        let keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
        for k in ["undoSteps", "pluginCenterAutoUpdate", "closeToTray", "startMinimized"] {
            assert!(keys.contains(&k), "缺白名单键 {k}：{keys:?}");
        }
        assert!(!keys.iter().any(|k| k.contains("token") || k.contains("Path") || k.contains("Dir")));
        assert!(!r.body.contains(&tok), "响应里绝不能出现令牌");
        // 试图写非白名单键 → 400，不落盘
        {
            let mut c = hub.cfg.lock().unwrap();
            c.dangerous = true;
            c.dangerous_allow = vec!["api".into()];
        }
        let r = dispatch(&hub, "PUT", "/settings", "", &auth_headers(&tok), br#"{"dataDir":"C:/evil"}"#);
        assert_eq!(r.status, 400);
    }

    #[test]
    fn token_reset_invalidates_old_token() {
        let tmp = TempDir::new("reset");
        let hub = hub_in(tmp.path());
        let old = hub.cfg().token.clone();
        {
            let mut c = hub.cfg.lock().unwrap();
            c.token = crate::workshop::random_hex32();
        }
        assert_ne!(hub.cfg().token, old);
        let r = dispatch(&hub, "GET", "/health", "", &auth_headers(&old), b"");
        assert_eq!(r.status, 401, "旧令牌立即失效");
    }

    /* ---- AM-0046：插件受限令牌 ---- */

    fn register_token(hub: &Hub, token: &str, plugin_id: &str, perms: &[&str]) {
        let mut map = hub.tokens.lock().unwrap();
        map.insert(
            token.to_string(),
            Scope {
                name: format!("plugin:{plugin_id}"),
                perms: perms.iter().map(|x| x.to_string()).collect(),
            },
        );
    }

    #[test]
    fn health_reports_token_scope_and_version() {
        let tmp = TempDir::new("health");
        let hub = hub_in(tmp.path());
        let tok = hub.cfg().token.clone();
        // 主令牌：name=app、perms=["*"]
        let r = dispatch(&hub, "GET", "/health", "", &auth_headers(&tok), b"");
        assert_eq!(r.status, 200);
        let v: Value = serde_json::from_str(&r.body).unwrap();
        assert_eq!(v["apiVersion"], "1");
        assert_eq!(v["tokenName"], "app");
        assert_eq!(v["permissions"], json!(["*"]));
        assert_eq!(v["ok"], true);
        // 插件令牌：只报它自己的权限
        register_token(&hub, "plugin-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "AM-API-PROBE", &["read:assets"]);
        let r = dispatch(
            &hub,
            "GET",
            "/health",
            "",
            &auth_headers("plugin-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
            b"",
        );
        assert_eq!(r.status, 200);
        let v: Value = serde_json::from_str(&r.body).unwrap();
        assert_eq!(v["tokenName"], "plugin:AM-API-PROBE");
        assert_eq!(v["permissions"], json!(["read:assets"]));
    }

    #[test]
    fn plugin_token_grants_only_manifest_perms() {
        let tmp = TempDir::new("scope");
        let hub = hub_in(tmp.path());
        let tok = "plugin-bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        register_token(&hub, tok, "AM-API-PROBE", &["read:plugins"]);
        // 有权限 → 200（/plugins 只读目录，不依赖 App 状态）
        let r = dispatch(&hub, "GET", "/plugins", "", &auth_headers(tok), b"");
        assert_eq!(r.status, 200, "{}", r.body);
        // 无权限 → 403（而不是主令牌那样的全过）；正文点名令牌与缺的权限
        let r = dispatch(&hub, "GET", "/library", "", &auth_headers(tok), b"");
        assert_eq!(r.status, 403, "{}", r.body);
        assert!(r.body.contains("没有权限 read:library"), "{}", r.body);
        assert!(r.body.contains("plugin:AM-API-PROBE"), "{}", r.body);
        let r = dispatch(&hub, "GET", "/settings", "", &auth_headers(tok), b"");
        assert_eq!(r.status, 403);
        let r = dispatch(&hub, "GET", "/assets", "", &auth_headers(tok), b"");
        assert_eq!(r.status, 403);
        // /health /routes 只要令牌有效
        let r = dispatch(&hub, "GET", "/routes", "", &auth_headers(tok), b"");
        assert_eq!(r.status, 200);
        // 另一个权限集合：只有 read:settings → /system/paths 200，/plugins 403
        register_token(&hub, "plugin-cccccccccccccccccccccccccccccccc", "AM-MD-EDITOR", &["read:settings"]);
        let t2 = "plugin-cccccccccccccccccccccccccccccccc";
        assert_eq!(dispatch(&hub, "GET", "/health", "", &auth_headers(t2), b"").status, 200);
        assert_eq!(dispatch(&hub, "GET", "/system/paths", "", &auth_headers(t2), b"").status, 200);
        assert_eq!(dispatch(&hub, "GET", "/plugins", "", &auth_headers(t2), b"").status, 403);
        // 空权限的插件令牌：只能 /health /routes
        register_token(&hub, "plugin-cccccccccccccccccccccccccccccccd", "AM-MD-EDITOR", &[]);
        let t3 = "plugin-cccccccccccccccccccccccccccccccd";
        assert_eq!(dispatch(&hub, "GET", "/health", "", &auth_headers(t3), b"").status, 200);
        assert_eq!(dispatch(&hub, "GET", "/plugins", "", &auth_headers(t3), b"").status, 403);
        // 权限不足先于参数校验：无 read:assets 的令牌调 /assets/abc 也是 403（不是 400）
        assert_eq!(dispatch(&hub, "GET", "/assets/abc", "", &auth_headers(t3), b"").status, 403);
        // 主令牌不受影响（全过：/library 进到处理器才因无 App 状态 500，不是 403）
        let master = hub.cfg().token.clone();
        assert_eq!(dispatch(&hub, "GET", "/library", "", &auth_headers(&master), b"").status, 500);
    }

    #[test]
    fn plugin_token_cannot_impersonate_client_for_dangerous() {
        let tmp = TempDir::new("imp");
        let hub = hub_in(tmp.path());
        let tok = "plugin-dddddddddddddddddddddddddddddddd";
        register_token(&hub, tok, "AM-API-PROBE", &["write:plugins", "write:settings"]);
        let body = br#"{"on":true}"#;
        // 总开关开，名单只有 api：插件令牌带 X-Am-Client: api 也不该放行
        {
            let mut c = hub.cfg.lock().unwrap();
            c.dangerous = true;
            c.dangerous_allow = vec!["api".into()];
        }
        let hh = hdr(&[
            ("Host", "127.0.0.1"),
            ("Authorization", &format!("Bearer {tok}")),
            ("X-Am-Client", "api"),
        ]);
        let r = dispatch(&hub, "POST", "/plugins/AM-NOPE-NOPE/enable", "", &hh, body);
        assert_eq!(r.status, 403, "{}", r.body);
        assert!(r.body.contains("am-api-probe"), "身份应为插件 id：{}", r.body);
        // 总开关关 → 403（先撞总开关）
        {
            let mut c = hub.cfg.lock().unwrap();
            c.dangerous = false;
            c.dangerous_allow = vec!["am-api-probe".into()];
        }
        let r = dispatch(&hub, "POST", "/plugins/AM-NOPE-NOPE/enable", "", &hh, body);
        assert_eq!(r.status, 403);
        assert!(r.body.contains("允许危险操作"), "{}", r.body);
        // 名单里有插件 id（小写）→ 二道闸放行，进处理器（插件不存在 → 400）
        {
            let mut c = hub.cfg.lock().unwrap();
            c.dangerous = true;
            c.dangerous_allow = vec!["am-api-probe".into()];
        }
        let r = dispatch(&hub, "POST", "/plugins/AM-NOPE-NOPE/enable", "", &hh, body);
        assert_eq!(r.status, 400, "{}", r.body);
        assert!(r.body.contains("没找到插件"), "{}", r.body);
        // 没有 write:plugins 的插件令牌：先撞权限（403 没有权限），连二道闸都不到
        register_token(&hub, "plugin-eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee", "AM-MD-EDITOR", &["read:assets"]);
        let r = dispatch(
            &hub,
            "POST",
            "/plugins/AM-NOPE-NOPE/enable",
            "",
            &auth_headers("plugin-eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee"),
            body,
        );
        assert_eq!(r.status, 403);
        assert!(r.body.contains("没有权限 write:plugins"), "{}", r.body);
    }

    #[test]
    fn revoke_token_rejects_immediately() {
        let tmp = TempDir::new("revoke");
        let hub = hub_in(tmp.path());
        let tok = "plugin-ffffffffffffffffffffffffffffffff";
        register_token(&hub, tok, "AM-API-PROBE", &["read:plugins"]);
        assert_eq!(dispatch(&hub, "GET", "/plugins", "", &auth_headers(tok), b"").status, 200);
        {
            let mut map = hub.tokens.lock().unwrap();
            map.remove(tok);
        }
        let r = dispatch(&hub, "GET", "/plugins", "", &auth_headers(tok), b"");
        assert_eq!(r.status, 401, "撤销后立即 401");
        let r = dispatch(&hub, "GET", "/health", "", &auth_headers(tok), b"");
        assert_eq!(r.status, 401);
        // 不认识的 plugin- 令牌同样 401
        let r = dispatch(
            &hub,
            "GET",
            "/health",
            "",
            &auth_headers("plugin-00000000000000000000000000000000"),
            b"",
        );
        assert_eq!(r.status, 401);
        // stop_server 清空在册插件令牌
        register_token(&hub, tok, "AM-API-PROBE", &["read:plugins"]);
        assert_eq!(hub.tokens.lock().unwrap().len(), 1);
        stop_server(&hub);
        assert_eq!(hub.tokens.lock().unwrap().len(), 0);
    }
}
