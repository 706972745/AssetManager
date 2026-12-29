//! 逐命令的窗口守卫（SEC-01）。
//! 自定义命令不走 ACL，这里在 IPC 的唯一入口按「窗口 label」拦一道：
//! 主窗全放行；附属窗只放行它真正用到的命令；破坏性命令任何附属窗都不放行。
//! 白名单来源：`tools/ipc_allowlist.mjs`（扫前端调用点生成，可重跑对账）。
//! 关掉：环境变量 `AM_IPC_GUARD=off`；只记不拦：`AM_IPC_GUARD=log`；
//! 记录每个窗口调了什么（只记前 3 次/条）：`AM_IPC_AUDIT=1`。

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};
use tauri::ipc::{Invoke, InvokeError};
use tauri::Wry;

/// 窗口种类
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Win {
    Main,
    Peek,
    Board,
    Snip,
    Tray,
    Splash,
    Palette,
    /// 插件面板窗（AM-0039）：页面是插件自己回环服务上的外部网页，
    /// **一条命令都不放行**（空白名单 → 恒拒）。
    Plugin,
    Unknown,
}

pub fn win_of(label: &str) -> Win {
    match label {
        "main" => Win::Main,
        "peek" => Win::Peek,
        l if l.starts_with("peek-") => Win::Peek,
        "board" => Win::Board,
        l if l.starts_with("board-") => Win::Board,
        "snip" => Win::Snip,
        "tray-menu" => Win::Tray,
        "splash" => Win::Splash,
        /* Ctrl+K 命令面板（0.7.0）：一扇独立小窗，只做三件事 —— 拉候选、开板、回主窗 */
        "palette" => Win::Palette,
        /* 插件面板窗（AM-0039）：label 是 `plugin-<slug>-<hash>`（见 plugins.rs）。
           这里的页面来自插件自己的 127.0.0.1 服务，不是我们的前端 —— 绝不能让它
           顺着注入的 IPC 桥调到主窗那些命令（`am_delete` 之类全是任意路径）。 */
        l if l.starts_with("plugin-") => Win::Plugin,
        _ => Win::Unknown,
    }
}

/// 守卫结论（测试要用，pub）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Allow,
    Deny,
}

/// 破坏性 / 有副作用，只准主窗调。
const MAIN_ONLY: &[&str] = &[
    "am_delete",
    "am_move",
    "am_move_start",
    "am_rename",
    "am_rename_apply",
    "am_mkdir",
    /* AM-0025：删除子文件夹（整夹进系统回收站，不可撤销）—— 只准主窗调 */
    "am_delete_dir",
    /* AM-0023：重做（主窗专属，和 am_undo 一样） */
    "am_redo",
    "am_trash_purge",
    "am_trash_empty",
    "am_trash_restore",
    "am_rebuild_index",
    "am_remove_lib",
    "am_set_current_lib",
    "am_set_data_root",
    "am_update_install",
    "am_relaunch",
    "am_export_userdata",
    "am_export_package",
    "am_export_library_zip",
    "am_import_files",
    "am_pick_and_import",
    "am_import_userdata",
    "am_import_package",
    "am_open_import_file",
    /* 0.8：分类文件的导出 / 导入 / 合并（`am_snapshot_*` 一族已随旧模型删除）。
       四条都是"用户点了才会发生"I/O，只准主窗调。 */
    "am_shelf_export",
    "am_shelf_export_zip",
    "am_shelf_import",
    "am_shelf_combine",
    "am_shelf_import_path",
    "am_scan_start",
    "am_scan",
    "am_incremental",
    "am_cache_gc",
    "am_hotkeys_set",
    "am_set_autostart",
    "am_set_ui_scale",
    /* ---- 0.8 分类（shelves）：破坏性 / 有副作用的全部只准主窗调（施工图 §7.3.7） ----
       只读的那几条（list / items_page / stats / of_asset(s) / tag_tree / group_list /
       rules_for）在下面的 PEEK / BOARD 白名单里，**不许**出现在这里 ——
       `main_only_never_overlaps_attach_lists` 那条测试会直接拦住。 */
    "am_shelf_create",
    "am_shelf_rename",
    "am_shelf_delete",
    "am_shelf_set_color",
    "am_shelf_set_group",
    "am_shelf_set_rule",
    "am_shelf_copy",
    "am_shelf_group_new",
    "am_shelf_group_rename",
    "am_shelf_group_set_color",
    "am_shelf_group_delete",
    "am_shelf_items_add_from_shelf",
    "am_shelf_items_add_from_rule",
    "am_shelf_recount",
    "am_shelf_repair",
    "am_shelf_prune_empty",
    "am_shelf_prune_placeholders",
    "am_shelf_maintenance_reset",
    "am_shelf_restore_backup",
    "am_shelf_list_backups",
    /* 移库：摘成员、进回收站、删索引、写墓碑 —— 四条里没有一条能在附属窗里跑 */
    "am_lib_remove_plan",
    "am_lib_remove",
    /* 启动归档报告：只读，但它只服务设置页（主窗）。附属窗一个都不该问它，
       所以宁可放在"只准主窗"这一档里锁死。 */
    "am_data_report",
    /* ---- AM-0039 插件系统 M1：全部只准主窗调 ----
       插件面板窗（label `plugin-*`）是插件自己的外部网页，一条都不给；
       贴图 / 灵感板 / 命令面板 likewise 不该启停插件、更不该往插件 stdin 写 invoke。 */
    "am_plugins_list",
    "am_plugin_set_enabled",
    "am_plugin_pick_zip",
    "am_plugin_install_zip",
    "am_plugin_open_dir",
    "am_plugin_open_one_dir",
    "am_plugin_invoke",
    "am_plugin_open_log",
    /* AM-0055：宿主交互绑定（双击查看 / 缩略图 / 热键）—— 只准主窗调 */
    "am_plugin_bindings",
    "am_plugin_viewer_open",
    /* ---- AM-0042 插件中心面板：只准主窗 ----
       面板窗（label `plugin-workshop-panel`）本来就命中 `plugin-*` 规则 → 恒拒；
       这里再登记一遍是为了「任何附着窗（贴图 / 板窗 / 命令面板 / 托盘）也别想下载、
       卸载面板或开面板窗」。注意：`win_of` / `allowed` 的语义**不动**。 */
    "am_workshop_panel_status",
    "am_workshop_panel_download",
    "am_workshop_panel_uninstall",
    "am_workshop_panel_autoupdate",
    "am_workshop_open_panel",
    /* ---- AM-0045 M5 运行时管理 + M2 本地 API：只准主窗 ----
       下载/删除运行时、开关本地 API、重置令牌都是设置页专属操作；
       贴图 / 板窗 / 命令面板 / 托盘不该碰。 */
    "am_runtimes_status",
    "am_runtimes_remote_versions",
    "am_runtime_download",
    "am_runtime_delete",
    "am_api_get",
    "am_api_set_enabled",
    "am_api_set_port",
    "am_api_reset_token",
    "am_api_set_dangerous",
    "am_api_set_allowed_clients",
];

/// 贴图窗（label `peek-N`）
const PEEK: &[&str] = &[
    /* AM-0003：贴图右键「加到灵感板 ▸」的两条命令。
       为什么必须在这里：贴图窗是 WebView，二级列表和挂板都只能走 IPC；
       漏登记的话 ENFORCE 模式下**只记一行拒绝日志**，用户看到的是
       "右键里那个二级永远是空的"（静默失效，最难查的那种）。
       原生截图覆盖层不用这两条 —— 它直接在 Rust 里读 `board_tags()`。 */
    "am_board_mount",
    "am_clip_text",
    "am_deliver_targets",
    "am_ui_prefs_get",
    "am_peek_boot",
    "am_peek_close",
    "am_peek_copy_file",
    /* 贴图**自己拖动**（0.6.18）：系统拖动碰到屏幕顶边会被 Aero Snap 吸住，
       贴图必须能拖出屏幕边缘，所以位置由前端算、后端设（见 `am_peek_move`）。 */
    "am_peek_move",
    "am_peek_pos",
    "am_peek_opacity",
    "am_peek_perf",
    "am_peek_ratio",
    "am_peek_ready",
    "am_peek_save_lib",
    "am_peek_set_frame",
    "am_peek_top",
    "am_peek_track",
    "am_peek_zoom",
    "am_save_as",
    "am_snip_start",
];

/// 灵感板（label `board-N`）
const BOARD: &[&str] = &[
    "am_board_add_paths",
    "am_board_ann",
    "am_board_ann_add",
    "am_board_ann_del",
    "am_board_ann_update",
    "am_board_close",
    "am_board_group",
    "am_board_hide",
    "am_board_is_top",
    "am_board_layout",
    /* AM-0014：关联线自定义颜色 + 图片旋转角（板窗自己发起的写） */
    "am_board_link_color",
    "am_board_link_del",
    "am_board_link_put",
    "am_board_links",
    "am_board_note_del",
    "am_board_note_put",
    "am_board_notes",
    "am_board_paste",
    "am_board_place",
    "am_board_rot_put",
    "am_board_top",
    /* 板上的 `Delete` = "把这张**从这块板移除**"（绝不删文件）：0.8 三种板的成员关系
       统一落在 `shelf_items`，只放行 `am_shelf_items_remove`（+ 撤销用 `am_shelf_items_add`），
       它们登记在下方 0.8 板窗写集里。旧的 `am_coll_add` / `am_snapshot_add` /
       `am_tag_assets` 一族随前端切断一起撤出白名单（命令实现体留到 W6 再删）。 */
    "am_open_path",
    "am_peek_copy_file",
    "am_peek_open",
    "am_reveal",
    "am_save_as",
    "am_system_fonts",
    "am_toggle_max",
    "am_ui_prefs_get",
    /* 板窗标题栏的「最大化 / 还原」按钮读当前状态用（`am_toggle_max` 本身早就在主窗用，
       但板窗要单独放行 —— 白名单是按窗口 label 分表的）。 */
    "am_win_maxed",
    /* ---- 0.8 分类：**板窗写集**（施工图 §7.3.7，按 B5 修正）----
       板窗只读的那一套（shelf_list / items_page / stats / of_asset(s) / tag_tree /
       group_list / rules_for / get_rule）本批 Board.tsx 不再调用（它只做摆位与成员增删），
       所以不再登记；真需要读分类时再加回来（`--check` 会提示缺哪条）。
       写集的四条**只有**这里允许：
         · `am_shelf_items_remove`  = 板上 `Delete`（从这块板移除，绝不删文件）；
         · `am_shelf_items_add`     = 撤销那一手（+ 从选中的图加进本板）；
         · `am_shelf_paste`         = 板上 Ctrl+V。
       漏登记不是"报错"，是整条删除 / 粘贴链路**静默失效**。 */
    "am_shelf_items_remove",
    "am_shelf_items_add",
    "am_shelf_paste",
];

/// 截图覆盖层（label `snip`）
const SNIP: &[&str] = &[
    "am_cursor_step",
    "am_snip_cancel",
    "am_snip_finish",
    "am_snip_full",
    "am_snip_ready",
    "am_snip_window_at",
];

/// 托盘菜单（label `tray-menu`）
const TRAY: &[&str] = &[
    "tray_check_update",
    "tray_menu_data",
    "tray_menu_hide",
    "tray_menu_sub",
    "tray_open_settings",
    "tray_quit",
    "tray_set_theme",
    "tray_show_main",
    "tray_switch_lib",
];

/// 闪屏（label `splash`）
const SPLASH: &[&str] = &["splash_state"];

/// 命令面板（label `palette`）：只允许"拉候选 / 开板 / 收起 / 回主窗"。
/// 0.8 起开板统一走 `am_shelf_open`（`am_coll_open` / `am_snapshot_open` 随前端切断撤出）；
/// `am_update_check` / `am_warm_start` 来自面板可达的公共 hook（版本检查 / 预热），
/// 与主窗同一套调用，一并放行。
const PALETTE: &[&str] = &[
    "am_palette_data",
    "am_palette_close",
    "am_palette_main",
    /* AM-0015：命令面板的自动标签候选（`source.autoTags()` 在 App.tsx 里被它间接可达 ——
       `ipc_allowlist --check` 报的就是这条）。**只放行计数，不放行 `am_auto_tags_for`**：
       面板不显示详情推导。 */
    "am_auto_tags",
    "am_shelf_open",
    "am_update_check",
    "am_warm_start",
];

fn allowed(win: Win, cmd: &str) -> bool {
    let list = match win {
        Win::Peek => PEEK,
        Win::Board => BOARD,
        Win::Snip => SNIP,
        Win::Tray => TRAY,
        Win::Splash => SPLASH,
        Win::Palette => PALETTE,
        /* 插件面板窗：外部页面，恒拒（没有「白名单为空」这种中间态） */
        Win::Plugin => return false,
        Win::Main | Win::Unknown => return true,
    };
    list.contains(&cmd)
}

/// 纯函数：不碰 IO、不读环境变量，方便单测
pub fn verdict(label: &str, cmd: &str) -> Verdict {
    match win_of(label) {
        // 1. 主窗全放行
        Win::Main => Verdict::Allow,
        // 5. 未知窗口刻意 fail-open：宁可漏防新窗口，也不要它一上来全黑（启动会记一行）
        Win::Unknown => Verdict::Allow,
        win => {
            // 2. 破坏性命令任何附属窗都不放行（哪怕白名单误加了）
            if MAIN_ONLY.contains(&cmd) {
                return Verdict::Deny;
            }
            // 3. 该窗口白名单里有就放行；4. 其余一律拒绝
            if allowed(win, cmd) {
                Verdict::Allow
            } else {
                Verdict::Deny
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Enforce,
    Log,
    Off,
}

fn mode() -> Mode {
    static MODE: OnceLock<Mode> = OnceLock::new();
    *MODE.get_or_init(|| {
        let raw = std::env::var("AM_IPC_GUARD")
            .unwrap_or_default()
            .to_lowercase();
        match raw.as_str() {
            "off" | "false" | "0" => {
                crate::log_runtime_opt("[ipc-guard] 守卫已关闭（AM_IPC_GUARD=off）");
                Mode::Off
            }
            "log" | "audit" | "dry" => Mode::Log,
            _ => Mode::Enforce,
        }
    })
}

fn audit_on() -> bool {
    static AUDIT: OnceLock<bool> = OnceLock::new();
    *AUDIT.get_or_init(|| {
        matches!(
            std::env::var("AM_IPC_AUDIT").unwrap_or_default().as_str(),
            "1" | "true" | "on"
        )
    })
}

/// 同一个 (label, cmd) 只记前 3 次，之后每 100 次记一次，避免刷屏。
fn should_log(label: &str, cmd: &str) -> bool {
    static COUNTS: OnceLock<Mutex<HashMap<(String, String), u32>>> = OnceLock::new();
    let m = COUNTS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut g = m.lock().unwrap_or_else(|e| e.into_inner());
    let n = g
        .entry((label.to_string(), cmd.to_string()))
        .or_insert(0);
    *n += 1;
    *n <= 3 || *n % 100 == 0
}

fn log_deny(label: &str, cmd: &str) {
    if should_log(label, cmd) {
        crate::log_runtime_opt(&format!("[ipc-guard] 拒绝 label={label} cmd={cmd}"));
    }
}

/// 未知窗口每个 label 只警告一行。
fn warn_unknown_once(label: &str) {
    static SEEN: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    let m = SEEN.get_or_init(|| Mutex::new(HashSet::new()));
    let first = m
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(label.to_string());
    if first {
        crate::log_runtime_opt(&format!(
            "[ipc-guard] 未知窗口 label={label}，未加限制；补进 ipc_guard.rs"
        ));
    }
}

/// 把 generate_handler 的产物包一层
pub fn wrap<F>(inner: F) -> impl Fn(Invoke<Wry>) -> bool + Send + Sync + 'static
where
    F: Fn(Invoke<Wry>) -> bool + Send + Sync + 'static,
{
    move |invoke: Invoke<Wry>| {
        let cmd = invoke.message.command().to_string();
        let label = invoke.message.webview().label().to_string();
        let win = win_of(&label);

        if win == Win::Unknown {
            warn_unknown_once(&label);
        }

        let m = mode();
        if m == Mode::Off {
            return inner(invoke);
        }

        let v = verdict(&label, &cmd);
        /* 审计要**限流**：贴图窗拖一下窗口就是几十上百次 `am_peek_track`，
           不限流的话 `AM_IPC_AUDIT=1` 一开，runtime.log 一分钟几 MB。 */
        if win != Win::Main && audit_on() && should_log(&label, &format!("audit:{cmd}")) {
            crate::log_runtime_opt(&format!(
                "[ipc-guard] 审计 label={label} cmd={cmd} => {v:?}"
            ));
        }

        match (m, v) {
            // log 模式：只记不拦
            (Mode::Log, Verdict::Deny) => {
                log_deny(&label, &cmd);
                inner(invoke)
            }
            (_, Verdict::Allow) => inner(invoke),
            (Mode::Enforce, Verdict::Deny) => {
                log_deny(&label, &cmd);
                // 必须回包：否则前端 invoke 的 Promise 永远 pending
                invoke.resolver.respond::<serde_json::Value>(Err(InvokeError::from(
                    format!("该窗口（{label}）无权调用 {cmd}"),
                )));
                // true = 已处理，Tauri 不会再报 "Command not found"
                true
            }
            // Mode::Off 已在上面提前返回
            (Mode::Off, _) => inner(invoke),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn win_label_mapping() {
        assert_eq!(win_of("main"), Win::Main);
        assert_eq!(win_of("peek"), Win::Peek);
        assert_eq!(win_of("peek-12"), Win::Peek);
        assert_eq!(win_of("board-3"), Win::Board);
        assert_eq!(win_of("snip"), Win::Snip);
        assert_eq!(win_of("tray-menu"), Win::Tray);
        assert_eq!(win_of("splash"), Win::Splash);
        assert_eq!(win_of("palette"), Win::Palette);
        /* AM-0039：插件面板窗是插件自己的外部页面 */
        assert_eq!(win_of("plugin-am-demo-hello-1a2b3c4d"), Win::Plugin);
        assert_eq!(win_of("plugin-"), Win::Plugin);
        assert_eq!(win_of("whatever"), Win::Unknown);
    }

    /// AM-0039：插件面板窗**一条命令都不放行**（连只读的 `am_ui_prefs_get` 都不给）——
    /// 那个页面来自插件自己的回环服务，不是我们的前端。主窗照旧全放行。
    #[test]
    fn plugin_window_denies_every_command() {
        for cmd in [
            "am_plugins_list",
            "am_plugin_set_enabled",
            "am_plugin_invoke",
            "am_plugin_install_zip",
            "am_ui_prefs_get",
            "am_open_url",
            "am_delete",
            "am_list",
        ] {
            assert_eq!(
                verdict("plugin-am-demo-hello-1a2b3c4d", cmd),
                Verdict::Deny,
                "插件窗不该能调 {cmd}"
            );
            assert_eq!(verdict("main", cmd), Verdict::Allow, "主窗应放行 {cmd}");
        }
        // 插件那 8 条命令也不许任何附属窗碰
        for cmd in [
            "am_plugins_list",
            "am_plugin_set_enabled",
            "am_plugin_pick_zip",
            "am_plugin_install_zip",
            "am_plugin_open_dir",
            "am_plugin_open_one_dir",
            "am_plugin_invoke",
            "am_plugin_open_log",
        ] {
            assert!(
                MAIN_ONLY.contains(&cmd),
                "{cmd} 必须登记在 MAIN_ONLY（只准主窗）"
            );
            assert_eq!(verdict("peek-1", cmd), Verdict::Deny, "贴图窗不该能 {cmd}");
            assert_eq!(verdict("board-1", cmd), Verdict::Deny, "板窗不该能 {cmd}");
        }
    }

    /// AM-0042：插件中心面板窗（label `plugin-workshop-panel`）同样走 `plugin-*` 规则 →
    /// **一条都不放行**（AC-42-15）；5 条 `am_workshop_*` 只准主窗（登记在 MAIN_ONLY）。
    ///
    /// 这条钉子很重要：label 一旦离开 `plugin-` 前缀就会掉进 `Win::Unknown` 的 fail-open，
    /// 面板页（远程清单驱动的 HTML）就能调 `am_delete` 之类。
    #[test]
    fn workshop_panel_window_denies_and_main_allows() {
        assert_eq!(win_of("plugin-workshop-panel"), Win::Plugin);
        for cmd in [
            "am_workshop_panel_status",
            "am_workshop_panel_download",
            "am_workshop_panel_uninstall",
            "am_workshop_panel_autoupdate",
            "am_workshop_open_panel",
        ] {
            assert!(
                MAIN_ONLY.contains(&cmd),
                "{cmd} 必须登记在 MAIN_ONLY（只准主窗）"
            );
            assert_eq!(
                verdict("plugin-workshop-panel", cmd),
                Verdict::Deny,
                "插件中心面板窗不该能调 {cmd}"
            );
            assert_eq!(verdict("main", cmd), Verdict::Allow, "主窗应放行 {cmd}");
            assert_eq!(verdict("peek-1", cmd), Verdict::Deny, "贴图窗不该能 {cmd}");
            assert_eq!(verdict("board-1", cmd), Verdict::Deny, "板窗不该能 {cmd}");
            assert_eq!(verdict("palette", cmd), Verdict::Deny, "命令面板不该能 {cmd}");
        }
        for cmd in [
            "am_delete",
            "am_plugins_list",
            "am_workshop_panel_download",
            "am_workshop_open_panel",
            "am_ui_prefs_get",
        ] {
            assert_eq!(
                verdict("plugin-workshop-panel", cmd),
                Verdict::Deny,
                "插件中心面板窗恒拒 {cmd}"
            );
        }
    }

    #[test]
    fn main_allows_destructive() {
        for cmd in MAIN_ONLY {
            assert_eq!(verdict("main", cmd), Verdict::Allow, "main 应放行 {cmd}");
        }
    }

    #[test]
    fn attach_windows_allow_own_lists() {
        for cmd in PEEK {
            assert_eq!(verdict("peek-3", cmd), Verdict::Allow, "peek 应放行 {cmd}");
        }
        for cmd in BOARD {
            assert_eq!(
                verdict("board-1", cmd),
                Verdict::Allow,
                "board 应放行 {cmd}"
            );
        }
        for cmd in SNIP {
            assert_eq!(verdict("snip", cmd), Verdict::Allow, "snip 应放行 {cmd}");
        }
        for cmd in TRAY {
            assert_eq!(
                verdict("tray-menu", cmd),
                Verdict::Allow,
                "tray 应放行 {cmd}"
            );
        }
        for cmd in SPLASH {
            assert_eq!(verdict("splash", cmd), Verdict::Allow, "splash 应放行 {cmd}");
        }
        for cmd in PALETTE {
            assert_eq!(
                verdict("palette", cmd),
                Verdict::Allow,
                "palette 应放行 {cmd}"
            );
        }
    }

    /// 板上 `Delete` = "从这块板移除"。三条成员关系各一条命令，**漏一条就静默失效**
    /// （前端已经把图从画布摘掉、后端这一下被拒，重开板又回来）。这条测试只钉"放行"，
    /// 不钉具体实现 —— 换表也不该把这条路再堵上。
    #[test]
    fn board_can_take_a_tile_off_every_kind_of_board() {
        /* 0.8：三种板的成员关系统一落在 `shelf_items`，删除/撤销/粘贴三条即可覆盖 */
        for cmd in [
            "am_shelf_items_remove",
            "am_shelf_items_add",
            "am_shelf_paste",
        ] {
            assert_eq!(
                verdict("board-7", cmd),
                Verdict::Allow,
                "板窗被拒 {cmd} = 板上 Delete / 撤销 / 粘贴静默失效"
            );
        }
    }

    #[test]
    fn main_only_never_overlaps_attach_lists() {
        let attach: [(&str, &[&str]); 5] = [
            ("PEEK", PEEK),
            ("BOARD", BOARD),
            ("SNIP", SNIP),
            ("TRAY", TRAY),
            ("PALETTE", PALETTE),
        ];
        for (name, list) in attach {
            for cmd in list {
                assert!(
                    !MAIN_ONLY.contains(cmd),
                    "{name} 白名单里的 {cmd} 同时出现在 MAIN_ONLY（设计冲突）"
                );
            }
        }
        for cmd in SPLASH {
            assert!(!MAIN_ONLY.contains(cmd), "SPLASH 白名单里的 {cmd} 与 MAIN_ONLY 冲突");
        }
    }

    #[test]
    fn attach_windows_deny_destructive_and_foreign() {
        assert_eq!(verdict("peek-3", "am_delete"), Verdict::Deny);
        assert_eq!(verdict("snip", "am_delete"), Verdict::Deny);
        assert_eq!(verdict("tray-menu", "am_delete"), Verdict::Deny);
        assert_eq!(verdict("splash", "am_delete"), Verdict::Deny);

        assert_eq!(verdict("peek-3", "am_open_path"), Verdict::Deny);
        assert_eq!(verdict("snip", "am_open_path"), Verdict::Deny);
        assert_eq!(verdict("tray-menu", "am_open_path"), Verdict::Deny);
        assert_eq!(verdict("board-1", "am_open_path"), Verdict::Allow);

        assert_eq!(verdict("peek-3", "am_rebuild_index"), Verdict::Deny);
        assert_eq!(verdict("peek-3", "am_board_layout"), Verdict::Deny);
    }

    #[test]
    fn unknown_label_fails_open() {
        assert_eq!(verdict("whatever", "am_delete"), Verdict::Allow);
    }

    /// 0.8 分类：板窗写集只准板窗，破坏性的那批任何附属窗都不许。
    /// （板窗本批不再读分类，所以只读集不在白名单里 —— 真要读时 `--check` 会提示补登记。）
    #[test]
    fn shelf_commands_follow_the_sets() {
        // 板窗写集：**只**板窗（`am_shelf_open` 走主窗 / 命令面板，不在这里）
        for cmd in ["am_shelf_items_remove", "am_shelf_items_add", "am_shelf_paste"] {
            assert_eq!(verdict("board-1", cmd), Verdict::Allow, "板窗被拒 {cmd}");
            assert_eq!(
                verdict("peek-3", cmd),
                Verdict::Deny,
                "{cmd} 不该给贴图窗（贴图窗只读）"
            );
            assert_eq!(verdict("main", cmd), Verdict::Allow);
        }

        // 命令面板：开板走 `am_shelf_open`（不再走旧的 coll/snapshot_open）
        assert_eq!(verdict("palette", "am_shelf_open"), Verdict::Allow);
        assert_eq!(verdict("palette", "am_coll_open"), Verdict::Deny);
        assert_eq!(verdict("palette", "am_snapshot_open"), Verdict::Deny);

        // 破坏性：任何附属窗都不许（哪怕白名单里不小心加了，第 2 条也会拦）
        for cmd in [
            "am_shelf_delete",
            "am_shelf_maintenance_reset",
            "am_shelf_restore_backup",
            "am_shelf_prune_empty",
            "am_shelf_prune_placeholders",
            "am_shelf_recount",
            "am_shelf_repair",
            "am_lib_remove",
            "am_lib_remove_plan",
            "am_data_report",
        ] {
            assert!(
                MAIN_ONLY.contains(&cmd),
                "{cmd} 必须登记在 MAIN_ONLY 里（破坏性 / 只服务设置页）"
            );
            assert_eq!(verdict("board-1", cmd), Verdict::Deny, "板窗不该能 {cmd}");
            assert_eq!(verdict("peek-1", cmd), Verdict::Deny, "贴图窗不该能 {cmd}");
        }
    }
}
