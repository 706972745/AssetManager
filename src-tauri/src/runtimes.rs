//! 插件运行时管理（AM-0045 · M5，对齐 FontManager「插件运行时」）。
//!
//! 管什么：托管在 `<data>/runtimes/<kind>/` 的 Python / Node.js 运行时 ——
//! 「看得见（版本 / 体积 / 系统里另有的解释器 / 被哪些插件用 / 几个在跑）、
//! 缺了一键下载补全、不用了删掉省空间」，决定权在用户。
//! 不做什么：解释器解析优先级（在 `plugins.rs::resolve_interpreter_uncached`）、
//! 插件启停、本地 API。
//!
//! 硬约束：
//! - 下载源只走 `RUNTIME_HOSTS`（逐跳复检，与插件中心同一套 `check_host_in` /
//!   `redirect_policy_for`），初始 URL 也要过闸；
//! - 解压只认 `{kind}-runtime/` 顶层前缀，剥一次后落 `<data>/runtimes/<kind>/`；
//!   zip-slip 双道闸（规则拦 + `starts_with` 结果验），先解到 staging 再换名；
//! - 有插件正在用这个运行时（运行中）时禁止删除 / 覆盖；
//! - 状态探测带 60 s 缓存（跑 `--version` 与递归算目录体积都慢），下载 / 删除后失效。

use std::collections::HashMap;
use std::io::{Read, Seek};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::{json, Value};
use tauri::{AppHandle, Emitter};

use crate::plugins;

/* ───────────────────────────── 常量 ───────────────────────────── */

/// 运行时 zip 允许的主机：自家 release 资产直链 + 302 落点（与 FM 同口径、更窄）。
///
/// 当前下载源复用 FontManager release 的运行时资产（`python-runtime.zip` /
/// `node-runtime.zip`，见 `runtime_zip_url`）；将来 AM 自己在 release 挂运行时资产时
/// 只换常量，主机白名单不变。
const RUNTIME_HOSTS: [&str; 3] = [
    "github.com",
    "release-assets.githubusercontent.com",
    "objects.githubusercontent.com",
];

/// 运行时版本清单（FM release 的 `runtime-meta.json`，形如 `{"python":"3.13.14","node":"22.23.4"}`）。
const RUNTIME_META_URL: &str =
    "https://github.com/706972745/FontManager/releases/latest/download/runtime-meta.json";

/// 状态探测缓存 TTL（探版本 + 算体积都是慢活）
const STATUS_TTL: Duration = Duration::from_secs(60);
/// 远端版本缓存 TTL
const REMOTE_TTL: Duration = Duration::from_secs(6 * 3600);
/// 探活超时
const PROBE_TIMEOUT: Duration = Duration::from_secs(3);

/* ───────────────────────────── 类型 ───────────────────────────── */

/// 单个运行时的状态（前端 `RuntimeStatus` 一一对应，camelCase）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeStatus {
    /// "python" | "node"
    pub kind: String,
    /// 界面显示名：`Python` / `Node.js`
    pub label: String,
    /// 托管目录（`<data>/runtimes/<kind>`，存在才有值）
    pub dir: Option<String>,
    /// 托管运行时的真实版本（跑一次 `--version` 探活），如 `Python 3.13.14`
    pub version: Option<String>,
    /// 托管运行时占用（MB，一位小数）
    pub size_mb: Option<f64>,
    /// 系统里另外探测到的解释器版本（托管目录不算），None = 没有
    pub system_version: Option<String>,
    /// 会用到这个解释器的插件名（不带自带运行时的）
    pub plugins_using: Vec<String>,
    /// 其中正在运行的数量 —— 删除 / 覆盖前要拦
    pub plugins_running: usize,
}

struct Facts {
    dir: Option<String>,
    version: Option<String>,
    size_mb: Option<f64>,
    system_version: Option<String>,
}

/* ───────────────────────────── 纯函数 / 探活 ───────────────────────────── */

pub(crate) fn valid_kind(kind: &str) -> bool {
    kind == "python" || kind == "node"
}

fn label_of(kind: &str) -> &'static str {
    if kind == "python" {
        "Python"
    } else {
        "Node.js"
    }
}

fn exe_name(kind: &str) -> &'static str {
    if kind == "python" {
        "python.exe"
    } else {
        "node.exe"
    }
}

/// 托管运行时的落点：`<data>/runtimes/<kind>`（与 `resolve_interpreter_uncached` 同口径）。
pub fn managed_dir_in(data: &Path, kind: &str) -> PathBuf {
    data.join("runtimes").join(kind)
}

pub fn runtime_zip_url(kind: &str) -> String {
    format!(
        "https://github.com/706972745/FontManager/releases/latest/download/{kind}-runtime.zip"
    )
}

fn dir_size_mb(dir: &Path) -> Option<f64> {
    fn walk(p: &Path, total: &mut u64) {
        let Ok(rd) = std::fs::read_dir(p) else { return };
        for e in rd.flatten() {
            let path = e.path();
            match e.file_type() {
                Ok(ft) if ft.is_dir() => walk(&path, total),
                Ok(ft) if ft.is_file() => {
                    if let Ok(m) = e.metadata() {
                        *total = total.saturating_add(m.len());
                    }
                }
                _ => {}
            }
        }
    }
    if !dir.is_dir() {
        return None;
    }
    let mut total = 0u64;
    walk(dir, &mut total);
    Some((total as f64 / 1_048_576.0 * 10.0).round() / 10.0)
}

/// 跑一次 `--version` 探活（3 秒超时、无窗口）。输出取第一行。
fn probe_runtime_version(exe: &Path) -> Option<String> {
    use std::process::Command;
    let mut c = Command::new(exe);
    c.arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        c.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = c.spawn().ok()?;
    let mut out = child.stdout.take()?;
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    std::thread::spawn(move || {
        let mut s = String::new();
        let _ = out.read_to_string(&mut s);
        let _ = tx.send(s);
    });
    let deadline = Instant::now() + PROBE_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(st)) => {
                let s = rx.recv_timeout(Duration::from_millis(500)).unwrap_or_default();
                if !st.success() {
                    return None;
                }
                let first = s.lines().next().unwrap_or("").trim().to_string();
                return if first.is_empty() { None } else { Some(first) };
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(30));
            }
            Err(_) => return None,
        }
    }
}

/// 用到这个运行时且**没带自带解释器**的插件：(显示名, 其中正在运行的数量)。
fn plugins_using_kind(data: &Path, kind: &str) -> (Vec<String>, usize) {
    let mut using = Vec::new();
    let mut running = 0usize;
    for p in plugins::list_in(data) {
        if p.interpreter != kind || p.bundled {
            continue;
        }
        if p.running {
            running += 1;
        }
        using.push(p.name);
    }
    (using, running)
}

/* ───────────────────────────── 状态快照（带缓存） ───────────────────────────── */

fn status_cache() -> &'static Mutex<HashMap<String, (Instant, Facts)>> {
    static C: OnceLock<Mutex<HashMap<String, (Instant, Facts)>>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(HashMap::new()))
}

fn facts_for(data: &Path, kind: &str) -> Facts {
    let key = format!("{}\u{1}{kind}", data.to_string_lossy());
    if let Ok(c) = status_cache().lock() {
        if let Some((at, f)) = c.get(&key) {
            if at.elapsed() < STATUS_TTL {
                return Facts {
                    dir: f.dir.clone(),
                    version: f.version.clone(),
                    size_mb: f.size_mb,
                    system_version: f.system_version.clone(),
                };
            }
        }
    }
    let dir = managed_dir_in(data, kind);
    let (dir_s, version, size_mb) = if dir.is_dir() {
        let exe = dir.join(exe_name(kind));
        (
            Some(dir.to_string_lossy().into_owned()),
            exe.is_file()
                .then(|| probe_runtime_version(&exe))
                .flatten(),
            dir_size_mb(&dir),
        )
    } else {
        (None, None, None)
    };
    let system_version = plugins::system_interpreter(kind).and_then(|p| probe_runtime_version(&p));
    let facts = Facts {
        dir: dir_s,
        version,
        size_mb,
        system_version,
    };
    if let Ok(mut c) = status_cache().lock() {
        c.insert(
            key,
            (
                Instant::now(),
                Facts {
                    dir: facts.dir.clone(),
                    version: facts.version.clone(),
                    size_mb: facts.size_mb,
                    system_version: facts.system_version.clone(),
                },
            ),
        );
    }
    facts
}

/// 状态失效（下载 / 删除后调）。
pub fn invalidate_status() {
    if let Ok(mut c) = status_cache().lock() {
        c.clear();
    }
    plugins::invalidate_resolve_cache();
}

pub fn runtime_status_in(data: &Path, kind: &str) -> RuntimeStatus {
    let f = facts_for(data, kind);
    let (plugins_using, plugins_running) = plugins_using_kind(data, kind);
    RuntimeStatus {
        kind: kind.to_string(),
        label: label_of(kind).to_string(),
        dir: f.dir,
        version: f.version,
        size_mb: f.size_mb,
        system_version: f.system_version,
        plugins_using,
        plugins_running,
    }
}

/// 两个运行时（Python / Node.js）的状态快照。
pub fn runtimes_status_in(data: &Path) -> Vec<RuntimeStatus> {
    vec![
        runtime_status_in(data, "python"),
        runtime_status_in(data, "node"),
    ]
}

/* ───────────────────────────── 删除 ───────────────────────────── */

/// 删除托管运行时。运行中的插件占用 exe（Windows 锁住可执行文件）→ 先拦并点名。
pub fn runtime_delete_in(data: &Path, kind: &str) -> Result<(), String> {
    if !valid_kind(kind) {
        return Err(format!("未知运行时：{kind}"));
    }
    let (using, running) = plugins_using_kind(data, kind);
    if running > 0 {
        return Err(format!(
            "有 {running} 个用到这个运行时的插件正在运行（{}），先关掉它们的开关再删",
            using.join("、")
        ));
    }
    let dir = managed_dir_in(data, kind);
    if !dir.is_dir() {
        return Err("本机没有托管运行时可删（可能已经删过了）".into());
    }
    std::fs::remove_dir_all(&dir).map_err(|e| {
        format!("删除失败：{e}。或有插件正在运行占着文件 —— 关掉插件开关后重试")
    })?;
    let _ = crate::log_runtime(
        data,
        &format!(
            "[runtime] 已删除 {kind} 运行时（{} 个插件依赖它，启用时会回退系统解释器或提示下载）",
            using.len()
        ),
    );
    invalidate_status();
    Ok(())
}

/* ───────────────────────────── 解压（可单测） ───────────────────────────── */

/// 解运行时 zip：zip 顶层就是 `{kind}-runtime/…`，落点 `dest/…`（即 `<data>/runtimes/<kind>/…`）。
///
/// 顶层前缀只剥一次；剥完再按「规则 + 结果」两道闸拦绝对路径 / 盘符 / `..`。
fn extract_runtime_zip<R: Read + Seek>(reader: R, kind: &str, dest: &Path) -> Result<(), String> {
    let top = format!("{kind}-runtime/");
    let mut z = zip::ZipArchive::new(reader).map_err(|e| format!("运行时包损坏：{e}"))?;
    for i in 0..z.len() {
        let mut e = z.by_index(i).map_err(|e| e.to_string())?;
        let name = e.name().to_string();
        if !name.starts_with(&top) || name.ends_with('/') {
            continue;
        }
        let Some(safe_rel) = e.enclosed_name() else {
            return Err(format!("运行时包里有可疑路径：{name}"));
        };
        let rel = safe_rel.to_string_lossy().replace('\\', "/");
        if rel.split('/').any(|c| c == "..") {
            return Err(format!("运行时包里有可疑路径：{name}"));
        }
        let Some(stripped) = rel.strip_prefix(&top) else {
            return Err(format!("运行时包里有可疑路径：{name}"));
        };
        let stripped_path = Path::new(stripped);
        if stripped.is_empty()
            || stripped_path.is_absolute()
            || stripped_path.components().any(|c| {
                matches!(
                    c,
                    std::path::Component::Prefix(_) | std::path::Component::RootDir
                )
            })
            || stripped.contains(':')
            || stripped.split('/').any(|c| c.is_empty() || c == "." || c == "..")
        {
            return Err(format!("运行时包里有可疑路径：{name}"));
        }
        let out = dest.join(stripped);
        if !out.starts_with(dest) {
            return Err(format!("运行时包里有可疑路径：{name}"));
        }
        if let Some(p) = out.parent() {
            std::fs::create_dir_all(p).map_err(|e| e.to_string())?;
        }
        let mut w = std::fs::File::create(&out)
            .map_err(|e| format!("写入 {} 失败：{e}", out.display()))?;
        std::io::copy(&mut e, &mut w).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/* ───────────────────────────── 下载 ───────────────────────────── */

/// 下载单飞：同一运行时同时只允许一个下载。
static DOWNLOADING: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn emit_progress(app: &AppHandle, kind: &str, phase: &str, received: u64, total: u64, error: Option<&str>) {
    let _ = app.emit(
        "runtime:progress",
        json!({
            "kind": kind,
            "phase": phase,
            "received": received,
            "total": total,
            "percent": if total > 0 { (received * 100 / total) as u32 } else { 0 },
            "error": error,
        }),
    );
}

/// 启动下载线程（立即返回）。进度走 `runtime:progress`：`{kind, phase, received, total, percent, error}`。
pub fn runtime_download(app: &AppHandle, data: &Path, kind: &str) -> Result<(), String> {
    if !valid_kind(kind) {
        return Err(format!("未知运行时：{kind}"));
    }
    {
        let slots = DOWNLOADING.lock().map_err(|_| "锁不可用")?;
        if slots.iter().any(|k| k == kind) {
            return Err("这个运行时已经在下载了".into());
        }
    }
    // 已装且有插件在跑时不许覆盖（Windows 上 exe 被占，写了也是半截）
    if managed_dir_in(data, kind).is_dir() {
        let (_u, running) = plugins_using_kind(data, kind);
        if running > 0 {
            return Err("有插件正在使用这个运行时，先关掉插件开关再重新下载".into());
        }
    }
    {
        let mut slots = DOWNLOADING.lock().map_err(|_| "锁不可用")?;
        slots.push(kind.to_string());
    }
    let app = app.clone();
    let data = data.to_path_buf();
    let kind = kind.to_string();
    std::thread::spawn(move || {
        let kind2 = kind.clone();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            runtime_download_task(&app, &data, &kind2)
        }));
        let msg = match result {
            Ok(Ok(())) => None,
            Ok(Err(e)) => Some(e),
            Err(_) => Some("下载线程异常退出".into()),
        };
        {
            if let Ok(mut slots) = DOWNLOADING.lock() {
                slots.retain(|k| *k != kind);
            }
        }
        if let Some(e) = msg {
            emit_progress(&app, &kind, "error", 0, 0, Some(&e));
        }
    });
    Ok(())
}

/// 单次下载尝试：连上 → 流式写临时 zip（进度 ≥250 ms 一帧）。失败留给外层重试。
fn download_once(app: &AppHandle, kind: &str, url: &str, tmp: &Path) -> Result<(), String> {
    use std::io::Write as _;
    let client = reqwest::blocking::Client::builder()
        .user_agent(concat!("AssetManager/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(30))
        .timeout(Duration::from_secs(600))
        .redirect(plugins::redirect_policy_for(&RUNTIME_HOSTS))
        .build()
        .map_err(|e| e.to_string())?;
    let mut resp = client
        .get(url)
        .send()
        .and_then(|r| r.error_for_status())
        .map_err(|e| format!("{e}（检查网络后重试；也可到 release 页手动下载 {url}）"))?;
    let total = resp.content_length().unwrap_or(0);
    let mut f = std::fs::File::create(tmp).map_err(|e| format!("写临时文件失败：{e}"))?;
    let mut received: u64 = 0;
    let mut last_emit = Instant::now();
    let mut buf = [0u8; 65536];
    loop {
        let n = resp.read(&mut buf).map_err(|e| format!("下载中断：{e}"))?;
        if n == 0 {
            break;
        }
        f.write_all(&buf[..n]).map_err(|e| format!("写临时文件失败：{e}"))?;
        received += n as u64;
        if last_emit.elapsed() >= Duration::from_millis(250) {
            emit_progress(app, kind, "download", received, total, None);
            last_emit = Instant::now();
        }
    }
    f.flush().ok();
    emit_progress(app, kind, "download", total.max(1), total.max(1), None);
    Ok(())
}

fn runtime_download_task(app: &AppHandle, data: &Path, kind: &str) -> Result<(), String> {
    let url = runtime_zip_url(kind);
    plugins::check_host_in(&url, &RUNTIME_HOSTS)?;

    emit_progress(app, kind, "download", 0, 0, None);

    // 网络到 GitHub release 常慢/偶发中断（本机代理 502 症状）：自动重试 3 次，
    // 每次都从零重下（临时文件删掉重写），三次都失败才报错。
    let tmp = std::env::temp_dir().join(format!("am-{kind}-runtime.zip"));
    const DOWNLOAD_ATTEMPTS: u32 = 3;
    let mut last_err: Option<String> = None;
    for attempt in 1..=DOWNLOAD_ATTEMPTS {
        let _ = std::fs::remove_file(&tmp);
        match download_once(app, kind, &url, &tmp) {
            Ok(()) => {
                last_err = None;
                break;
            }
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                crate::log_runtime(
                    data,
                    &format!(
                        "[runtime] {kind} 运行时下载失败（第 {attempt}/{DOWNLOAD_ATTEMPTS} 次）：{e}"
                    ),
                );
                last_err = Some(e);
                if attempt < DOWNLOAD_ATTEMPTS {
                    std::thread::sleep(Duration::from_secs(2));
                }
            }
        }
    }
    if let Some(e) = last_err {
        return Err(e);
    }
    emit_progress(app, kind, "extract", 0, 0, None);

    let root = data.join("runtimes");
    std::fs::create_dir_all(&root).map_err(|e| format!("创建运行时目录失败：{e}"))?;
    let dest = managed_dir_in(data, kind);
    let staging = root.join(format!(".{kind}.staging"));
    let _ = std::fs::remove_dir_all(&staging);
    let extract_res = match std::fs::File::open(&tmp) {
        Ok(f) => extract_runtime_zip(f, kind, &staging),
        Err(e) => Err(e.to_string()),
    };
    let _ = std::fs::remove_file(&tmp);
    if let Err(e) = extract_res {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(e);
    }
    if dest.is_dir() {
        std::fs::remove_dir_all(&dest).map_err(|e| {
            let _ = std::fs::remove_dir_all(&staging);
            format!("替换旧运行时失败：{e}（可能仍有进程占着文件）")
        })?;
    }
    std::fs::rename(&staging, &dest).map_err(|e| {
        let _ = std::fs::remove_dir_all(&staging);
        format!("安装运行时失败：{e}")
    })?;
    let _ = crate::log_runtime(
        data,
        &format!(
            "[runtime] {kind} 运行时安装完成（{}）",
            dest.display()
        ),
    );
    invalidate_status();
    emit_progress(app, kind, "done", 1, 1, None);
    Ok(())
}

/* ───────────────────────────── 远端版本（只提示有新版） ───────────────────────────── */

fn remote_cache() -> &'static Mutex<Option<(Instant, HashMap<String, String>)>> {
    static C: OnceLock<Mutex<Option<(Instant, HashMap<String, String>)>>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(None))
}

/// 解析 `runtime-meta.json`（`{"python":"3.13.14","node":"22.23.4",...}`）→ 只留两键、去 `v` 前缀。
fn parse_runtime_meta(bytes: &[u8]) -> HashMap<String, String> {
    let Ok(value) = serde_json::from_slice::<Value>(bytes) else {
        return HashMap::new();
    };
    let mut out = HashMap::new();
    for kind in ["python", "node"] {
        if let Some(v) = value.get(kind).and_then(|v| v.as_str()) {
            let v = v.trim().trim_start_matches('v');
            if !v.is_empty() {
                out.insert(kind.to_string(), v.to_string());
            }
        }
    }
    out
}

/// 最新 release 里的两个运行时版本；断网 / 资产缺失 → 空表（提示信息，不当错误）。
pub fn runtimes_remote_versions() -> HashMap<String, String> {
    if let Ok(c) = remote_cache().lock() {
        if let Some((at, v)) = c.as_ref() {
            if at.elapsed() < REMOTE_TTL {
                return v.clone();
            }
        }
    }
    let bytes = (|| -> Result<Vec<u8>, String> {
        plugins::check_host_in(RUNTIME_META_URL, &RUNTIME_HOSTS)?;
        let client = reqwest::blocking::Client::builder()
            .user_agent(concat!("AssetManager/", env!("CARGO_PKG_VERSION")))
            .timeout(Duration::from_secs(12))
            .redirect(plugins::redirect_policy_for(&RUNTIME_HOSTS))
            .build()
            .map_err(|e| e.to_string())?;
        let mut resp = client
            .get(RUNTIME_META_URL)
            .send()
            .and_then(|r| r.error_for_status())
            .map_err(|e| e.to_string())?;
        let mut b = Vec::new();
        resp.read_to_end(&mut b).map_err(|e| e.to_string())?;
        Ok(b)
    })();
    let out = match bytes {
        Ok(b) => parse_runtime_meta(&b),
        Err(_) => return HashMap::new(),
    };
    if let Ok(mut c) = remote_cache().lock() {
        *c = Some((Instant::now(), out.clone()));
    }
    out
}

/* ───────────────────────────── 单测 ───────────────────────────── */

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            let p = std::env::temp_dir().join(format!(
                "am-rt-{tag}-{}-{}",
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

    fn zip_with(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut cur = std::io::Cursor::new(Vec::new());
        {
            let mut z = zip::ZipWriter::new(&mut cur);
            let opts: zip::write::SimpleFileOptions = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            for (name, data) in entries {
                z.start_file(*name, opts).unwrap();
                z.write_all(data).unwrap();
            }
            z.finish().unwrap();
        }
        cur.into_inner()
    }

    #[test]
    fn extract_runtime_zip_strips_top_prefix_once() {
        let tmp = TempDir::new("exok");
        let dest = tmp.path().join("python");
        let bytes = zip_with(&[
            ("python-runtime/python.exe", b"MZ fake exe"),
            ("python-runtime/Lib/site.py", b"print(1)"),
            ("other/ignored.txt", b"x"),
        ]);
        extract_runtime_zip(std::io::Cursor::new(bytes), "python", &dest).unwrap();
        assert!(dest.join("python.exe").is_file());
        assert!(dest.join("Lib").join("site.py").is_file());
        assert!(!dest.join("python-runtime").exists(), "顶层前缀不能拼两次");
        assert!(!dest.join("other").exists(), "非本前缀条目跳过");
    }

    #[test]
    fn extract_runtime_zip_rejects_traversal_and_absolute() {
        let tmp = TempDir::new("exbad");
        for bad in [
            "python-runtime/../../evil.exe",
            "python-runtime/../evil.exe",
            "python-runtime/C:/evil.exe",
            "python-runtime//evil.exe",
            "python-runtime/./evil.exe",
        ] {
            let bytes = zip_with(&[(bad, b"evil")]);
            let dest = tmp.path().join("python");
            let err = extract_runtime_zip(std::io::Cursor::new(bytes), "python", &dest);
            assert!(err.is_err(), "应拒绝：{bad}");
        }
    }

    #[test]
    fn status_reports_missing_and_managed_dir() {
        let tmp = TempDir::new("status");
        let data = tmp.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        invalidate_status();
        let st = runtimes_status_in(&data);
        assert_eq!(st.len(), 2);
        assert_eq!(st[0].kind, "python");
        assert_eq!(st[0].label, "Python");
        assert!(st[0].dir.is_none());
        assert!(st[1].dir.is_none());

        // 放一个假的托管目录（文本 exe 探活失败 → version None，但 dir/size 有值、口径一致）
        let managed = managed_dir_in(&data, "python");
        std::fs::create_dir_all(managed.join("Lib")).unwrap();
        std::fs::write(managed.join("python.exe"), b"not a real exe").unwrap();
        std::fs::write(managed.join("Lib").join("a.py"), vec![0u8; 1_048_576]).unwrap();
        invalidate_status();
        let st = runtime_status_in(&data, "python");
        assert_eq!(
            st.dir.as_deref(),
            Some(managed.to_string_lossy().as_ref())
        );
        assert!(st.version.is_none(), "假 exe 探不出真实版本（不能糊弄成已装版本）");
        assert!(st.size_mb.unwrap() > 0.9, "size_mb = {}", st.size_mb.unwrap());
    }

    #[test]
    fn plugins_using_lists_python_plugins() {
        let tmp = TempDir::new("using");
        let data = tmp.path().join("data");
        let pdir = plugins::plugins_dir_for(&data).join("AM-RT-USE");
        std::fs::create_dir_all(&pdir).unwrap();
        std::fs::write(
            pdir.join("plugin.json"),
            r#"{"id":"AM-RT-USE","name":"运行时占用","version":"1.0.0","apiLevel":1,"entry":"main.py","interpreter":"python"}"#,
        )
        .unwrap();
        std::fs::write(pdir.join("main.py"), b"print(1)").unwrap();
        let (using, running) = plugins_using_kind(&data, "python");
        assert_eq!(using, vec!["运行时占用".to_string()]);
        assert_eq!(running, 0);
        let (using_node, _) = plugins_using_kind(&data, "node");
        assert!(using_node.is_empty());
    }

    #[test]
    fn delete_removes_managed_dir_and_rejects_bad_kind_or_missing() {
        let tmp = TempDir::new("del");
        let data = tmp.path().join("data");
        let managed = managed_dir_in(&data, "node");
        std::fs::create_dir_all(&managed).unwrap();
        std::fs::write(managed.join("node.exe"), b"x").unwrap();
        assert!(runtime_delete_in(&data, "ruby").is_err());
        runtime_delete_in(&data, "node").unwrap();
        assert!(!managed.exists());
        assert!(runtime_delete_in(&data, "node").is_err(), "删过再删要报人话");
    }

    #[test]
    fn runtime_urls_pass_host_gate() {
        for kind in ["python", "node"] {
            let u = runtime_zip_url(kind);
            assert!(plugins::check_host_in(&u, &RUNTIME_HOSTS).is_ok(), "{u}");
        }
        assert!(plugins::check_host_in(RUNTIME_META_URL, &RUNTIME_HOSTS).is_ok());
        assert!(plugins::check_host_in("https://evil.example/python-runtime.zip", &RUNTIME_HOSTS).is_err());
        assert!(plugins::check_host_in("http://github.com/python-runtime.zip", &RUNTIME_HOSTS).is_err(), "只认 https");
    }

    #[test]
    fn parse_meta_keeps_two_kinds_only() {
        let m = parse_runtime_meta(br#"{"python":"3.13.14","node":"v22.23.4","source":"x"}"#);
        assert_eq!(m.get("python").map(String::as_str), Some("3.13.14"));
        assert_eq!(m.get("node").map(String::as_str), Some("22.23.4"));
        assert!(!m.contains_key("source"));
        assert!(parse_runtime_meta(b"not json").is_empty());
        assert!(parse_runtime_meta(b"{}").is_empty());
    }
}
